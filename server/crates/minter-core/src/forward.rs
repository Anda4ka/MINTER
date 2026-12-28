//! Forward freshly minted ERC-721s off the burner the instant the mint confirms.
//!
//! Token IDs come from the mint receipt's `Transfer` logs (`from == 0x0`). That
//! is the only source that is available in the same second as confirm — Alchemy
//! and `tokenOfOwnerByIndex` lag. Gas is a fixed limit (no `eth_estimateGas`)
//! so this never sits on the mint hot path.

use alloy_primitives::{Address, B256, Bytes, U256};
use anyhow::{Context, Result, bail};

use crate::abi::function_selector;
use crate::progress::{MintEvent, MintReporter};
use crate::rpc::RpcClient;
use crate::sign::{self, BuiltTx};
use crate::types::Signer;

/// Typical ERC-721 `safeTransferFrom` lands well under 80k. 120k is the same
/// kind of LIVE_FIXED cushion the mint path already uses — no estimate RPC.
pub const FORWARD_GAS_LIMIT: u64 = 120_000;

/// Receipt poll after the transfer send. Mint is already confirmed; this is
/// only so the log says "forwarded" vs "sent".
const FORWARD_RECEIPT_SECS: u64 = 45;

/// `Transfer(address,address,uint256)` topic0.
/// keccak256 of that signature: ddf252ad1be2c8**9b**… — a previous typo
/// (`…c889…`) made every live receipt look like it had no mint logs.
const TRANSFER_EVENT_TOPIC: B256 = B256::new([
    0xdd, 0xf2, 0x52, 0xad, 0x1b, 0xe2, 0xc8, 0x9b, 0x69, 0xc2, 0xb0, 0x68, 0xfc, 0x37, 0x8d, 0xaa,
    0x95, 0x2b, 0xa7, 0xf1, 0x63, 0xc4, 0xa1, 0x16, 0x28, 0xf5, 0x5a, 0x4d, 0xf5, 0x23, 0xb3, 0xef,
]);

#[derive(Debug, Clone, Default)]
pub struct ForwardReport {
    pub token_ids: Vec<U256>,
    pub tx_hashes: Vec<B256>,
    /// Set when some (or all) transfers failed. Mint itself stays Confirmed.
    pub error: Option<String>,
}

impl ForwardReport {
    pub fn summary(&self) -> String {
        if self.token_ids.is_empty() {
            return "no ERC721 mint transfers in receipt".into();
        }
        let ids: Vec<String> = self.token_ids.iter().map(|id| id.to_string()).collect();
        let n_ok = self.tx_hashes.len();
        match &self.error {
            None if n_ok > 0 => format!("fwd {} token(s) [{}]", n_ok, ids.join(",")),
            None => format!("fwd dry token(s) [{}]", ids.join(",")),
            Some(e) => format!("fwd fail ({e}); NFT still on burner [{}]", ids.join(",")),
        }
    }
}

/// Parse and reject the zero address. Empty string is "not configured".
pub fn parse_destination(raw: &str) -> Result<Address> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("forward destination required");
    }
    let addr: Address = s.parse().context("invalid forward destination address")?;
    if addr == Address::ZERO {
        bail!("destination is the zero address (0x0) — refusing to burn NFTs");
    }
    Ok(addr)
}

/// True when the receipt has no `logs` array or it is empty.
///
/// Some L2 nodes (Robinhood / Orbit included) answer `eth_getTransactionReceipt`
/// with `status=0x1` and `logs: []` for a few hundred milliseconds after the
/// block is visible. Treating that as "no mint" skips the forward.
pub fn receipt_logs_empty(receipt: &serde_json::Value) -> bool {
    receipt
        .get("logs")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true)
}

pub(crate) fn collect_mint_ids(
    receipt: &serde_json::Value,
    recipient: &Address,
    only_contract: Option<&Address>,
) -> Vec<U256> {
    let Some(logs) = receipt.get("logs").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for log in logs {
        if let Some(want) = only_contract {
            let Some(addr) = log_address(log) else {
                continue;
            };
            if addr != *want {
                continue;
            }
        }
        let Some(topics) = log.get("topics").and_then(|v| v.as_array()) else {
            continue;
        };
        if topics.len() < 4 {
            continue;
        }
        let Some(topic0) = topic_b256(topics[0].as_str()) else {
            continue;
        };
        if topic0 != TRANSFER_EVENT_TOPIC {
            continue;
        }
        let Some(from) = topic_address(topics[1].as_str()) else {
            continue;
        };
        if from != Address::ZERO {
            continue;
        }
        let Some(to) = topic_address(topics[2].as_str()) else {
            continue;
        };
        if to != *recipient {
            continue;
        }
        if let Some(id) = topic_u256(topics[3].as_str()) {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// ERC-721 mint transfers in `receipt`: `Transfer` from 0x0 to `recipient`
/// emitted by `nft_contract`. If that filter finds nothing, accept the same
/// shape from any address — SeaDrop mints from the NFT contract, but a
/// mismatched collection address in the task must not leave the token parked.
pub fn minted_token_ids_from_receipt(
    receipt: &serde_json::Value,
    nft_contract: &Address,
    recipient: &Address,
) -> Vec<U256> {
    let ids = collect_mint_ids(receipt, recipient, Some(nft_contract));
    if !ids.is_empty() {
        return ids;
    }
    collect_mint_ids(receipt, recipient, None)
}

const RECEIPT_LOG_RETRIES: u32 = 6;
const RECEIPT_LOG_RETRY_MS: u64 = 80;

fn receipt_tx_hash(receipt: &serde_json::Value) -> Option<B256> {
    let s = receipt.get("transactionHash").and_then(|v| v.as_str())?;
    topic_b256(Some(s))
}

/// Re-fetch a success receipt that arrived without logs. First node to answer
/// `eth_getTransactionReceipt` sometimes wins with `logs: []`.
async fn refresh_receipt_until_logs(
    rpc: &RpcClient,
    receipt: &serde_json::Value,
) -> serde_json::Value {
    let Some(hash) = receipt_tx_hash(receipt) else {
        return receipt.clone();
    };
    let mut last = receipt.clone();
    for _ in 0..RECEIPT_LOG_RETRIES {
        tokio::time::sleep(std::time::Duration::from_millis(RECEIPT_LOG_RETRY_MS)).await;
        if let Ok(Some(next)) = rpc.transaction_receipt(&hash).await {
            last = next;
            if !receipt_logs_empty(&last) {
                return last;
            }
        }
    }
    last
}

/// Transfer `token_ids` (or those parsed from `receipt`) to `dest` with fixed gas.
pub async fn forward_minted_from_receipt(
    rpc: &RpcClient,
    signer: &Signer,
    nft_contract: &Address,
    dest: Address,
    receipt: &serde_json::Value,
    chain_id: u64,
    max_fee: U256,
    max_priority_fee: U256,
    dry_run: bool,
    reporter: Option<&dyn MintReporter>,
) -> Result<ForwardReport> {
    let from = signer.address();
    if dest == Address::ZERO {
        bail!("destination is the zero address (0x0) — refusing to burn NFTs");
    }
    if dest == from {
        return Ok(ForwardReport {
            error: Some("dest is this burner — skip".into()),
            ..ForwardReport::default()
        });
    }

    let receipt_owned;
    let receipt = if receipt_logs_empty(receipt) {
        receipt_owned = refresh_receipt_until_logs(rpc, receipt).await;
        &receipt_owned
    } else {
        receipt
    };

    let token_ids = minted_token_ids_from_receipt(receipt, nft_contract, &from);
    if token_ids.is_empty() {
        let msg = if receipt_logs_empty(receipt) {
            "receipt has no logs (RPC returned an empty log set)"
        } else {
            "no ERC721 mint transfers in receipt"
        };
        if let Some(r) = reporter {
            r.report(MintEvent::message(format!(
                "[{}] FORWARD skip: {msg}",
                crate::sign::shorten_address(&from)
            )));
        }
        return Ok(ForwardReport {
            error: Some(msg.into()),
            ..ForwardReport::default()
        });
    }

    if dry_run {
        if let Some(r) = reporter {
            r.report(MintEvent::message(format!(
                "[{}] FORWARD dry-run would send {} token(s) → {:?}",
                crate::sign::shorten_address(&from),
                token_ids.len(),
                dest
            )));
        }
        return Ok(ForwardReport {
            token_ids,
            ..ForwardReport::default()
        });
    }

    let mut nonce = rpc
        .nonce(&from)
        .await
        .context("forward: nonce after mint")?;

    let mut report = ForwardReport {
        token_ids: token_ids.clone(),
        ..ForwardReport::default()
    };
    let mut errors: Vec<String> = Vec::new();

    for token_id in &token_ids {
        let calldata = build_safe_transfer_calldata(&from, &dest, *token_id);
        let tx = BuiltTx {
            chain_id,
            nonce,
            to: *nft_contract,
            value: U256::ZERO,
            data: calldata,
            gas_limit: FORWARD_GAS_LIMIT,
            max_fee,
            max_priority_fee,
        };
        let (raw, _) = match sign::sign_transaction(signer, &tx) {
            Ok(v) => v,
            Err(e) => {
                errors.push(format!("sign tokenId={token_id}: {e}"));
                continue;
            }
        };
        match rpc.race_send(&raw).await {
            Ok(hash) => {
                if let Some(r) = reporter {
                    r.report(MintEvent::message(format!(
                        "[{}] FORWARD sent tokenId={token_id} tx={}",
                        crate::sign::shorten_address(&from),
                        crate::sign::shorten_hash(&hash)
                    )));
                }
                match rpc.wait_for_receipt(&hash, FORWARD_RECEIPT_SECS).await {
                    Ok(fwd_receipt) => {
                        let info = crate::rpc::parse_receipt(&fwd_receipt);
                        if info.success {
                            report.tx_hashes.push(hash);
                            nonce += 1;
                        } else {
                            errors.push(format!("tokenId={token_id} transfer reverted"));
                            // Replacement may have consumed the nonce.
                            nonce = rpc.nonce(&from).await.unwrap_or(nonce + 1);
                        }
                    }
                    Err(e) => {
                        // Broadcast happened; do not stall the rest of the run.
                        report.tx_hashes.push(hash);
                        errors.push(format!("tokenId={token_id} receipt: {e}"));
                        nonce = rpc.nonce(&from).await.unwrap_or(nonce + 1);
                    }
                }
            }
            Err(e) => {
                errors.push(format!("send tokenId={token_id}: {e}"));
            }
        }
    }

    if !errors.is_empty() {
        report.error = Some(errors.join("; "));
        if let Some(r) = reporter {
            r.report(MintEvent::message(format!(
                "[{}] FORWARD fail: {} (NFT still on burner)",
                crate::sign::shorten_address(&from),
                errors.join("; ")
            )));
        }
    } else if let Some(r) = reporter {
        r.report(MintEvent::message(format!(
            "[{}] FORWARD ok {} token(s) → {:?}",
            crate::sign::shorten_address(&from),
            report.tx_hashes.len(),
            dest
        )));
    }
    Ok(report)
}

fn build_safe_transfer_calldata(from: &Address, to: &Address, token_id: U256) -> Bytes {
    let mut data = function_selector("safeTransferFrom(address,address,uint256)").to_vec();
    data.extend(encode_address(from));
    data.extend(encode_address(to));
    data.extend(token_id.to_be_bytes::<32>());
    Bytes::from(data)
}

fn encode_address(addr: &Address) -> Vec<u8> {
    let mut buf = vec![0u8; 32];
    buf[12..].copy_from_slice(addr.as_slice());
    buf
}

fn log_address(log: &serde_json::Value) -> Option<Address> {
    log.get("address")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
}

fn topic_b256(s: Option<&str>) -> Option<B256> {
    let raw = s?.strip_prefix("0x").unwrap_or(s?);
    let bytes = hex::decode(raw).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&bytes);
    Some(B256::from(buf))
}

fn topic_address(s: Option<&str>) -> Option<Address> {
    let raw = s?.strip_prefix("0x").unwrap_or(s?);
    let bytes = hex::decode(raw).ok()?;
    if bytes.len() < 20 {
        return None;
    }
    Some(Address::from_slice(&bytes[bytes.len() - 20..]))
}

fn topic_u256(s: Option<&str>) -> Option<U256> {
    let raw = s?.strip_prefix("0x").unwrap_or(s?);
    let bytes = hex::decode(raw).ok()?;
    if bytes.len() > 32 {
        return None;
    }
    let mut buf = [0u8; 32];
    buf[32 - bytes.len()..].copy_from_slice(&bytes);
    Some(U256::from_be_bytes(buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn addr(s: &str) -> Address {
        s.parse().unwrap()
    }

    fn topic_addr(a: Address) -> String {
        format!("0x{:0>64}", hex::encode(a.as_slice()))
    }

    fn topic_id(id: u64) -> String {
        format!("0x{:064x}", id)
    }

    fn transfer_topic0() -> String {
        format!("0x{}", hex::encode(TRANSFER_EVENT_TOPIC.as_slice()))
    }

    fn receipt(logs: Vec<serde_json::Value>) -> serde_json::Value {
        json!({ "status": "0x1", "logs": logs })
    }

    fn mint_log(contract: Address, to: Address, token_id: u64) -> serde_json::Value {
        json!({
            "address": format!("{contract:?}"),
            "topics": [
                transfer_topic0(),
                topic_addr(Address::ZERO),
                topic_addr(to),
                topic_id(token_id),
            ],
            "data": "0x"
        })
    }

    #[test]
    fn parse_single_mint_transfer() {
        let nft = addr("0x1111111111111111111111111111111111111111");
        let minter = addr("0x2222222222222222222222222222222222222222");
        let ids =
            minted_token_ids_from_receipt(&receipt(vec![mint_log(nft, minter, 7)]), &nft, &minter);
        assert_eq!(ids, vec![U256::from(7u64)]);
    }

    #[test]
    fn parse_multiple_mint_transfers() {
        let nft = addr("0x1111111111111111111111111111111111111111");
        let minter = addr("0x2222222222222222222222222222222222222222");
        let ids = minted_token_ids_from_receipt(
            &receipt(vec![mint_log(nft, minter, 1), mint_log(nft, minter, 2)]),
            &nft,
            &minter,
        );
        assert_eq!(ids, vec![U256::from(1u64), U256::from(2u64)]);
    }

    #[test]
    fn prefers_named_contract_over_other_mints() {
        let nft = addr("0x1111111111111111111111111111111111111111");
        let other = addr("0x3333333333333333333333333333333333333333");
        let minter = addr("0x2222222222222222222222222222222222222222");
        let ids = minted_token_ids_from_receipt(
            &receipt(vec![mint_log(other, minter, 9), mint_log(nft, minter, 2)]),
            &nft,
            &minter,
        );
        assert_eq!(ids, vec![U256::from(2u64)]);
    }

    #[test]
    fn ignores_non_mint_transfer() {
        let nft = addr("0x1111111111111111111111111111111111111111");
        let minter = addr("0x2222222222222222222222222222222222222222");
        let prev = addr("0x4444444444444444444444444444444444444444");
        let log = json!({
            "address": format!("{nft:?}"),
            "topics": [
                transfer_topic0(),
                topic_addr(prev),
                topic_addr(minter),
                topic_id(3),
            ],
            "data": "0x"
        });
        let ids = minted_token_ids_from_receipt(&receipt(vec![log]), &nft, &minter);
        assert!(ids.is_empty());
    }

    #[test]
    fn parse_destination_rejects_zero_and_empty() {
        assert!(parse_destination("").is_err());
        assert!(parse_destination("0x0000000000000000000000000000000000000000").is_err());
        assert!(parse_destination("not-an-address").is_err());
        let ok = parse_destination("0x2222222222222222222222222222222222222222").unwrap();
        assert_eq!(ok, addr("0x2222222222222222222222222222222222222222"));
    }

    #[test]
    fn empty_logs_are_detected() {
        assert!(receipt_logs_empty(&json!({ "status": "0x1" })));
        assert!(receipt_logs_empty(&json!({ "status": "0x1", "logs": [] })));
        assert!(!receipt_logs_empty(&receipt(vec![json!({"address":"0x1"})])));
    }

    #[test]
    fn falls_back_when_contract_address_mismatches() {
        let nft = addr("0x1111111111111111111111111111111111111111");
        let other = addr("0x3333333333333333333333333333333333333333");
        let minter = addr("0x2222222222222222222222222222222222222222");
        // Real SeaDrop receipt: Transfer is on the NFT, but a stale collection
        // address in the task used to skip the forward entirely.
        let ids = minted_token_ids_from_receipt(
            &receipt(vec![mint_log(other, minter, 2853)]),
            &nft,
            &minter,
        );
        assert_eq!(ids, vec![U256::from(2853u64)]);
    }

    #[test]
    fn parses_omrevo_seadrop_receipt_shape() {
        let nft = addr("0x8761d975bc4eccaf48cb650fb0871e066058ea61");
        let minter = addr("0xbb8c536adc9361bd33786b090346a31ce291861f");
        let rec = json!({
            "status": "0x1",
            "transactionHash": "0x24cc123c4086ddffe5412eb7fbd2f004d21218f882fdeb99357801b04d8111fb",
            "logs": [{
                "address": "0x8761d975bc4eccaf48cb650fb0871e066058ea61",
                "topics": [
                    "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
                    "0x0000000000000000000000000000000000000000000000000000000000000000",
                    "0x000000000000000000000000bb8c536adc9361bd33786b090346a31ce291861f",
                    "0x0000000000000000000000000000000000000000000000000000000000000b25"
                ],
                "data": "0x"
            }]
        });
        let ids = minted_token_ids_from_receipt(&rec, &nft, &minter);
        assert_eq!(ids, vec![U256::from(2853u64)]);
    }

    #[test]
    fn topic_address_reads_last_20_bytes() {
        let a = addr("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(topic_address(Some(&topic_addr(a))), Some(a));
        assert_eq!(
            topic_address(Some(
                "0x0000000000000000000000000000000000000000000000000000000000000000"
            )),
            Some(Address::ZERO)
        );
    }
}
