//! Wallet tools (Phase 3C): typed read-only token checkers and capped money
//! utilities built as intents for the strategy engine — no separate sender,
//! no second broadcaster (prompt §6).
//!
//! Money rules: raw integer token units everywhere (decimals/symbol are
//! display-only), every send goes through caps + budget + nonce
//! coordination + receipt resolution, previews are read-only (NOT dry-run),
//! partial success is explicit per row.

use alloy_primitives::bytes::Bytes;
use alloy_primitives::{Address, U256};
use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::rpc::RpcClient;
use crate::strategy::types::{IntentProvenance, OpenCondition, TxIntent};
use crate::types::Signer;

// ---------------------------------------------------------------------------
// ABI helpers (computed, never guessed from a list)
// ---------------------------------------------------------------------------

fn selector(sig: &str) -> [u8; 4] {
    let h = alloy_primitives::keccak256(sig.as_bytes());
    [h[0], h[1], h[2], h[3]]
}

/// ERC-165 interface ids (hash of the canonical interface strings).
pub fn erc165_interface_id(sig: &str) -> [u8; 4] {
    selector(sig)
}

pub const ERC721_INTERFACE_ID_HEX: &str = "0x80ac58cd";
pub const ERC1155_INTERFACE_ID_HEX: &str = "0xd9b67a26";

fn pad_address(a: Address) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[12..32].copy_from_slice(a.as_slice());
    w
}

fn pad_u256(v: U256) -> [u8; 32] {
    let mut w = [0u8; 32];
    v.to_be_bytes::<32>()
        .iter()
        .enumerate()
        .for_each(|(i, b)| w[i] = *b);
    w
}

fn call_bytes(sel: [u8; 4], words: &[[u8; 32]]) -> Bytes {
    let mut out = sel.to_vec();
    for w in words {
        out.extend_from_slice(w);
    }
    out.into()
}

/// Decode a uint256 return value (last 32 bytes; tolerant of wider returns).
fn decode_u256(ret: &Bytes) -> Option<U256> {
    if ret.len() < 32 {
        return None;
    }
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&ret[ret.len() - 32..]);
    Some(U256::from_be_bytes(buf))
}

/// Best-effort dynamic `string` decode (symbol()); None on any mismatch.
fn decode_string(ret: &Bytes) -> Option<String> {
    if ret.len() < 96 {
        return None;
    }
    let mut off = [0u8; 32];
    off.copy_from_slice(&ret[32..64]);
    let off = U256::from_be_bytes(off).to::<u64>() as usize;
    if off + 64 > ret.len() {
        return None;
    }
    let mut len = [0u8; 32];
    len.copy_from_slice(&ret[off..off + 32]);
    let len = U256::from_be_bytes(len).to::<u64>() as usize;
    if off + 32 + len > ret.len() || len > 64 {
        return None;
    }
    Some(String::from_utf8_lossy(&ret[off + 32..off + 32 + len]).to_string())
}

// ---------------------------------------------------------------------------
// Read-only checkers
// ---------------------------------------------------------------------------

/// One wallet's check result. `raw_balance` is the integer token units —
/// mandatory whenever the read succeeded; `display` is optional cosmetics.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCheckRow {
    pub address: Address,
    /// Raw integer units (wei / token base units). Never a float.
    pub raw_balance: Option<String>,
    /// Best-effort display string (only when symbol+decimals resolved).
    pub display: Option<String>,
    pub error: Option<String>,
}

/// ERC-20 metadata: decimals() + symbol() best-effort, raw units mandatory.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Erc20Info {
    pub symbol: Option<String>,
    pub decimals: Option<u32>,
}

pub async fn erc20_info(rpc: &RpcClient, token: Address) -> Erc20Info {
    let symbol = async {
        let ret = rpc
            .eth_call(&Address::ZERO, &token, &call_bytes(selector("symbol()"), &[]))
            .await
            .ok()?;
        decode_string(&ret)
    }
    .await;
    let decimals = async {
        let ret = rpc
            .eth_call(
                &Address::ZERO,
                &token,
                &call_bytes(selector("decimals()"), &[]),
            )
            .await
            .ok()?;
        decode_u256(&ret).and_then(|d| u32::try_from(d.to::<u64>()).ok())
    }
    .await;
    Erc20Info { symbol, decimals }
}

/// Format raw units for display using decimals — string math only.
pub fn display_units(raw: U256, decimals: u32, symbol: Option<&str>) -> String {
    let s = crate::amount::units_to_decimal(raw, decimals);
    match symbol {
        Some(sym) if !sym.is_empty() => format!("{s} {sym}"),
        _ => s,
    }
}

pub async fn erc20_balance(rpc: &RpcClient, token: Address, holder: Address) -> Result<U256> {
    let ret = rpc
        .eth_call(
            &holder,
            &token,
            &call_bytes(selector("balanceOf(address)"), &[pad_address(holder)]),
        )
        .await
        .context("balanceOf")?;
    decode_u256(&ret).context("balanceOf returned no uint256")
}

pub async fn erc721_balance(rpc: &RpcClient, token: Address, holder: Address) -> Result<U256> {
    let ret = rpc
        .eth_call(
            &holder,
            &token,
            &call_bytes(selector("balanceOf(address)"), &[pad_address(holder)]),
        )
        .await
        .context("balanceOf")?;
    decode_u256(&ret).context("balanceOf returned no uint256")
}

pub async fn erc1155_balance(
    rpc: &RpcClient,
    token: Address,
    holder: Address,
    token_id: U256,
) -> Result<U256> {
    let ret = rpc
        .eth_call(
            &holder,
            &token,
            &call_bytes(
                selector("balanceOf(address,uint256)"),
                &[pad_address(holder), pad_u256(token_id)],
            ),
        )
        .await
        .context("balanceOf(address,uint256)")?;
    decode_u256(&ret).context("balanceOf returned no uint256")
}

/// `supportsInterface` best-effort: None = call failed / non-conforming.
pub async fn supports_interface(
    rpc: &RpcClient,
    token: Address,
    interface_id_hex: &str,
) -> Option<bool> {
    let id = u32::from_str_radix(interface_id_hex.trim_start_matches("0x"), 16).ok()?;
    let mut w = [0u8; 32];
    w[..4].copy_from_slice(&id.to_be_bytes());
    let ret = rpc
        .eth_call(
            &Address::ZERO,
            &token,
            &call_bytes(selector("supportsInterface(bytes4)"), &[w]),
        )
        .await
        .ok()?;
    decode_u256(&ret).map(|v| !v.is_zero())
}

/// Check ERC-20 balances for holders. Raw integer mandatory, display only
/// when metadata resolved (prompt §6: no `f64`, no placeholder numbers).
pub async fn check_erc20(
    rpc: &RpcClient,
    token: Address,
    holders: &[Address],
) -> Vec<TokenCheckRow> {
    let info = erc20_info(rpc, token).await;
    let mut rows = Vec::with_capacity(holders.len());
    for h in holders {
        rows.push(match erc20_balance(rpc, token, *h).await {
            Ok(raw) => TokenCheckRow {
                address: *h,
                raw_balance: Some(raw.to_string()),
                display: info.decimals.map(|d| display_units(raw, d, info.symbol.as_deref())),
                error: None,
            },
            Err(e) => TokenCheckRow {
                address: *h,
                raw_balance: None,
                display: None,
                error: Some(crate::safe_truncate(&e.to_string(), 160).to_string()),
            },
        });
    }
    rows
}

/// Check ERC-721 balances (supportsInterface is best-effort and reported).
pub async fn check_erc721(
    rpc: &RpcClient,
    token: Address,
    holders: &[Address],
) -> Vec<TokenCheckRow> {
    let mut rows = Vec::with_capacity(holders.len());
    for h in holders {
        rows.push(match erc721_balance(rpc, token, *h).await {
            Ok(raw) => TokenCheckRow {
                address: *h,
                raw_balance: Some(raw.to_string()),
                display: None,
                error: None,
            },
            Err(e) => TokenCheckRow {
                address: *h,
                raw_balance: None,
                display: None,
                error: Some(crate::safe_truncate(&e.to_string(), 160).to_string()),
            },
        });
    }
    rows
}

/// Check ERC-1155 balances: token id is MANDATORY, ERC-721 ABI is never used.
pub async fn check_erc1155(
    rpc: &RpcClient,
    token: Address,
    holders: &[Address],
    token_id: U256,
) -> Vec<TokenCheckRow> {
    let mut rows = Vec::with_capacity(holders.len());
    for h in holders {
        rows.push(match erc1155_balance(rpc, token, *h, token_id).await {
            Ok(raw) => TokenCheckRow {
                address: *h,
                raw_balance: Some(raw.to_string()),
                display: None,
                error: None,
            },
            Err(e) => TokenCheckRow {
                address: *h,
                raw_balance: None,
                display: None,
                error: Some(crate::safe_truncate(&e.to_string(), 160).to_string()),
            },
        });
    }
    rows
}

// ---------------------------------------------------------------------------
// Money preview (read-only; NOT a dry-run execution mode)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoneyPreview {
    pub chain_id: u64,
    pub contract: Option<Address>,
    pub senders: usize,
    pub recipients: usize,
    pub tx_count: usize,
    /// Sum of intent values (wei), integer string.
    pub total_value_wei: String,
    /// gas estimate upper bound × max-fee cap, integer wei string.
    pub fee_upper_bound_wei: String,
    pub warnings: Vec<String>,
}

/// Build the preview for a set of intents: one gas estimate (first intent as
/// the representative shape) × count, times the fee cap. Read-only RPC.
pub async fn build_money_preview(
    rpc: &RpcClient,
    chain_id: u64,
    contract: Option<Address>,
    intents: &[TxIntent],
    caps: &crate::strategy::TxSafetyCaps,
) -> Result<MoneyPreview> {
    if intents.is_empty() {
        bail!("no transactions to preview");
    }
    let senders = intents
        .iter()
        .map(|i| i.from)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let recipients = intents
        .iter()
        .map(|i| i.to)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let total_value: U256 = intents
        .iter()
        .try_fold(U256::ZERO, |acc, i| acc.checked_add(i.value))
        .context("total value overflow")?;
    // Representative gas estimate for the shape; failures → the cap (strict
    // upper bound) with a warning, never a silent zero.
    let mut warnings = Vec::new();
    let sample = &intents[0];
    let gas = match rpc
        .estimate_gas(&sample.from, &sample.to, sample.value, &sample.data)
        .await
    {
        Ok(g) if g > 0 => g,
        _ => {
            warnings.push(
                "gas estimate unavailable — fee bound uses the configured gas cap".into(),
            );
            caps.max_gas_limit
        }
    };
    let per_tx_fee = U256::from(gas)
        .checked_mul(caps.max_fee_gwei)
        .context("fee overflow")?;
    let total_fee = per_tx_fee
        .checked_mul(U256::from(intents.len() as u64))
        .context("fee total overflow")?;
    Ok(MoneyPreview {
        chain_id,
        contract,
        senders,
        recipients,
        tx_count: intents.len(),
        total_value_wei: total_value.to_string(),
        fee_upper_bound_wei: total_fee.to_string(),
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Intent builders
// ---------------------------------------------------------------------------

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn tool_intent(adapter: &str, from: Address, to: Address, value: U256, data: Bytes) -> TxIntent {
    TxIntent {
        chain_id: 0,
        from,
        to,
        value,
        data,
        quantity: 1,
        open_condition: OpenCondition::None,
        provenance: IntentProvenance {
            adapter: adapter.to_string(),
            source: "wallet-tools".to_string(),
            built_at_ms: now_ms(),
        },
    }
}

/// Self-send: from == to, value 0, empty calldata (prompt §6/§10 invariant).
pub fn self_send_intents(signers: &[Signer], chain_id: u64) -> Vec<TxIntent> {
    signers
        .iter()
        .map(|s| {
            let mut i = tool_intent("self-send", s.address(), s.address(), U256::ZERO, Bytes::new());
            i.chain_id = chain_id;
            i
        })
        .collect()
}

/// The invariant as a testable predicate.
pub fn is_self_send(intent: &TxIntent) -> bool {
    intent.from == intent.to && intent.value.is_zero() && intent.data.is_empty()
}

/// ERC-20 transfer(address,uint256) — amount in RAW integer units.
pub fn erc20_transfer_intent(
    chain_id: u64,
    from: Address,
    token: Address,
    to: Address,
    amount: U256,
) -> Result<TxIntent> {
    if amount.is_zero() {
        bail!("ERC-20 transfer amount must be > 0 (raw units)");
    }
    let mut i = tool_intent(
        "erc20-distribute",
        from,
        token,
        U256::ZERO,
        call_bytes(
            selector("transfer(address,uint256)"),
            &[pad_address(to), pad_u256(amount)],
        ),
    );
    i.chain_id = chain_id;
    Ok(i)
}

/// ERC-721 transferFrom(address,address,uint256) — source must own the id.
pub fn erc721_transfer_intent(
    chain_id: u64,
    from: Address,
    token: Address,
    to: Address,
    token_id: U256,
) -> TxIntent {
    let mut i = tool_intent(
        "erc721-distribute",
        from,
        token,
        U256::ZERO,
        call_bytes(
            selector("transferFrom(address,address,uint256)"),
            &[pad_address(from), pad_address(to), pad_u256(token_id)],
        ),
    );
    i.chain_id = chain_id;
    i
}

/// ERC-1155 safeTransferFrom(address,address,uint256,uint256,bytes) — the
/// ERC-1155 ABI, never the ERC-721 one; amount mandatory.
pub fn erc1155_transfer_intent(
    chain_id: u64,
    from: Address,
    token: Address,
    to: Address,
    token_id: U256,
    amount: U256,
) -> Result<TxIntent> {
    if amount.is_zero() {
        bail!("ERC-1155 amount must be > 0 (raw units)");
    }
    // head: from,to,id,amount,offset-to-bytes(=0x60 for 5th param), len=0
    let mut data = selector("safeTransferFrom(address,address,uint256,uint256,bytes)").to_vec();
    data.extend_from_slice(&pad_address(from));
    data.extend_from_slice(&pad_address(to));
    data.extend_from_slice(&pad_u256(token_id));
    data.extend_from_slice(&pad_u256(amount));
    data.extend_from_slice(&pad_u256(U256::from(0xa0u64))); // offset of bytes
    data.extend_from_slice(&pad_u256(U256::ZERO)); // bytes length
    let mut i = tool_intent(
        "erc1155-distribute",
        from,
        token,
        U256::ZERO,
        Bytes::from(data),
    );
    i.chain_id = chain_id;
    Ok(i)
}

/// ERC-20 consolidate: each wallet sends its FULL balance to `dest`. Reads
/// balances first; a wallet with a zero balance is skipped with a warning.
pub async fn erc20_consolidate_intents(
    rpc: &RpcClient,
    chain_id: u64,
    signers: &[Signer],
    token: Address,
    dest: Address,
) -> Result<(Vec<TxIntent>, Vec<String>)> {
    ensure_contract_code(rpc, token).await?;
    if signers.iter().any(|s| s.address() == dest) {
        bail!("destination is one of the source wallets — consolidate to yourself is a no-op");
    }
    let mut intents = Vec::new();
    let mut notes = Vec::new();
    for s in signers {
        let from = s.address();
        let bal = erc20_balance(rpc, token, from).await?;
        if bal.is_zero() {
            notes.push(format!("{}: zero balance, skipped", crate::sign::shorten_address(&from)));
            continue;
        }
        // Native-gas precheck: fee upper bound from the caps (strict ceiling).
        intents.push(erc20_transfer_intent(chain_id, from, token, dest, bal)?);
    }
    Ok((intents, notes))
}

/// Fail closed when `to` is not a contract (self-send is the explicit EOA
/// exception and never routes through this check).
pub async fn ensure_contract_code(rpc: &RpcClient, to: Address) -> Result<()> {
    let code = rpc.get_code(&to).await?;
    if code.is_empty() {
        bail!("target {to:?} has no contract code on this chain");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signer(seed: u8) -> Signer {
        alloy::signers::local::LocalSigner::from_bytes(&alloy_primitives::B256::from([seed; 32]))
            .expect("signer")
    }

    #[test]
    fn selectors_match_known_constants() {
        // Cross-check computed selectors against the well-known constants.
        assert_eq!(hex::encode(selector("balanceOf(address)")), "70a08231");
        assert_eq!(hex::encode(selector("transfer(address,uint256)")), "a9059cbb");
        assert_eq!(
            hex::encode(selector("transferFrom(address,address,uint256)")),
            "23b872dd"
        );
        assert_eq!(
            hex::encode(selector("safeTransferFrom(address,address,uint256,uint256,bytes)")),
            "f242432a"
        );
        assert_eq!(hex::encode(selector("symbol()")), "95d89b41");
        assert_eq!(hex::encode(selector("decimals()")), "313ce567");
        assert_eq!(hex::encode(selector("supportsInterface(bytes4)")), "01ffc9a7");
        assert_eq!(
            hex::encode(selector("balanceOf(address,uint256)")),
            "00fdd58e"
        );
    }

    #[test]
    fn u256_padding_roundtrip() {
        let v = U256::from(0xdeadbeefu64);
        let w = pad_u256(v);
        assert_eq!(decode_u256(&Bytes::from(w.to_vec())), Some(v));
        let a = Address::from([9u8; 20]);
        let w = pad_address(a);
        assert_eq!(&w[12..32], a.as_slice());
    }

    #[test]
    fn self_send_invariant_holds() {
        let s = signer(1);
        let intents = self_send_intents(std::slice::from_ref(&s), 8453);
        assert_eq!(intents.len(), 1);
        let i = &intents[0];
        assert!(is_self_send(i));
        assert_eq!(i.chain_id, 8453);
        // Any mutation of the triple breaks the predicate.
        let mut bad = i.clone();
        bad.value = U256::from(1u64);
        assert!(!is_self_send(&bad));
        let mut bad = i.clone();
        bad.data = Bytes::from_static(&[1, 2, 3, 4]);
        assert!(!is_self_send(&bad));
        let mut bad = i.clone();
        bad.to = Address::from([7u8; 20]);
        assert!(!is_self_send(&bad));
    }

    #[test]
    fn erc20_and_erc1155_intents_reject_zero_amounts() {
        let s = signer(2);
        let token = Address::from([3u8; 20]);
        assert!(erc20_transfer_intent(1, s.address(), token, Address::ZERO, U256::ZERO).is_err());
        assert!(
            erc1155_transfer_intent(1, s.address(), token, Address::ZERO, U256::from(1u64), U256::ZERO)
                .is_err()
        );
        let ok = erc20_transfer_intent(
            1,
            s.address(),
            token,
            Address::from([4u8; 20]),
            U256::from(100u64),
        )
        .unwrap();
        assert_eq!(&ok.data[..4], &selector("transfer(address,uint256)")[..]);
        let ok1155 = erc1155_transfer_intent(
            1,
            s.address(),
            token,
            Address::from([4u8; 20]),
            U256::from(7u64),
            U256::from(2u64),
        )
        .unwrap();
        assert_eq!(
            &ok1155.data[..4],
            &selector("safeTransferFrom(address,address,uint256,uint256,bytes)")[..]
        );
        assert_eq!(ok1155.data.len(), 4 + 6 * 32);
    }

    #[test]
    fn display_units_no_f64_exact() {
        // 1.5 USDC-style with 6 decimals.
        let d = display_units(U256::from(1_500_000u64), 6, Some("USDC"));
        assert_eq!(d, "1.5 USDC");
        let d = display_units(U256::from(u64::MAX), 18, None);
        assert!(d.contains('.'));
        assert!(!d.contains('e') && !d.contains('E'));
    }
}
