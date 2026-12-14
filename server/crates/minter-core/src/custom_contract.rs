//! Custom Contract decode/adapt (Phase 3A).
//!
//! A read/build flow over an explicitly chosen chain: fetch a source
//! transaction + receipt by hash, validate it is a successful call to a
//! contract, and extract ONLY the original `to`, `value` and `input`.
//! Everything wallet- or session-bound (`from`, nonce, gas, fees, signature,
//! access list, source chain id) is dropped and shown in a structured diff
//! (prompt §4).
//!
//! If the calldata may embed wallet-bound material (source recipient, merkle
//! proof, signed authorization, permit, deadline) and we cannot rebuild it
//! per wallet, execution fails closed with a typed
//! [`UnsupportedWalletBoundCalldata`] BEFORE any signature.

use alloy_primitives::{Address, Bytes, B256, U256, keccak256};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::rpc::RpcClient;

// ---------------------------------------------------------------------------
// Thirdweb detector/gate (Phase 3B, fixture-gated)
// ---------------------------------------------------------------------------

/// Thirdweb LIVE execution stays OFF until a VERIFIED fixture exists
/// (prompt §5: verified ABI subset/bytecode hash + claim-condition reads +
/// redacted successful tx/receipt + parity test + failure fixture).
pub const THIRDWEB_LIVE_ENABLED: bool = false;

/// Typed LIVE blocker for every Thirdweb money path.
pub const THIRDWEB_BLOCKER: &str =
    "MissingVerifiedFixture: Thirdweb LIVE is disabled until a verified fixture (ABI subset + claim-condition reads + redacted successful tx/receipt + parity + failure case) is provided";

/// Deterministic local fixture (see tests/fixtures/thirdweb/README.md).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThirdwebFixture {
    pub name: String,
    /// erc721 | erc1155 | erc20.
    pub kind: String,
    pub claim_signature: String,
    pub claim_selector_hex: String,
    /// PUSH4 selector set a matching contract must embed.
    pub bytecode_selectors_hex: Vec<String>,
    pub claim_condition: ThirdwebConditionFixture,
    /// none | merkle.
    pub allowlist: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThirdwebConditionFixture {
    pub price_wei: String,
    pub currency_zero: bool,
    pub quantity_limit_per_wallet: String,
    /// none | merkle — proof shape the condition implies.
    pub merkle_root_kind: String,
    pub active_claim_condition_id: String,
}

/// Load the deterministic local fixture table (compiled in; no network).
pub fn load_thirdweb_fixtures() -> Result<Vec<ThirdwebFixture>> {
    let erc721 = include_str!("../tests/fixtures/thirdweb/drop_erc721_local.json");
    let erc1155 = include_str!("../tests/fixtures/thirdweb/drop_erc1155_local.json");
    Ok(vec![
        serde_json::from_str(erc721)?,
        serde_json::from_str(erc1155)?,
    ])
}

/// One fixture match: what the detector believes about the contract.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThirdwebMatch {
    pub fixture_name: String,
    pub kind: String,
    pub claim_signature: String,
    pub claim_selector_hex: String,
    pub price_wei: String,
    pub currency_zero: bool,
    pub quantity_limit_per_wallet: String,
    pub allowlist: String,
    /// True when the claim needs per-wallet proof material we cannot build.
    pub wallet_bound: bool,
}

/// Read-only inspection result (Phase 3B). `live_enabled` is false until
/// the fixture gate is passed; money paths must refuse on the blocker.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThirdwebInspection {
    pub contract: Address,
    pub detected: bool,
    pub matches: Vec<ThirdwebMatch>,
    pub live_enabled: bool,
    pub blocker: String,
}

/// Detect Thirdweb drop shapes by matching the fixture selector tables
/// against the contract's embedded PUSH4 selector set (no invented
/// endpoints; detection is bytecode + fixture based).
pub fn detect_thirdweb_in_bytecode(
    fixtures: &[ThirdwebFixture],
    bytecode: &[u8],
) -> Vec<ThirdwebMatch> {
    let embedded = crate::abi::extract_selectors(bytecode);
    let mut out = Vec::new();
    for f in fixtures {
        let selectors: Vec<[u8; 4]> = f
            .bytecode_selectors_hex
            .iter()
            .filter_map(|h| {
                let hex_s = h.trim_start_matches("0x");
                let bytes = hex::decode(hex_s).ok()?;
                let mut s = [0u8; 4];
                if bytes.len() == 4 {
                    s.copy_from_slice(&bytes);
                    Some(s)
                } else {
                    None
                }
            })
            .collect();
        // Every fixture selector must be embedded (the claim selector plus
        // the shared condition reads).
        let all = !selectors.is_empty()
            && selectors
                .iter()
                .all(|s| embedded.iter().any(|e| e == s));
        if all {
            out.push(ThirdwebMatch {
                fixture_name: f.name.clone(),
                kind: f.kind.clone(),
                claim_signature: f.claim_signature.clone(),
                claim_selector_hex: f.claim_selector_hex.clone(),
                price_wei: f.claim_condition.price_wei.clone(),
                currency_zero: f.claim_condition.currency_zero,
                quantity_limit_per_wallet: f.claim_condition.quantity_limit_per_wallet.clone(),
                allowlist: f.allowlist.clone(),
                wallet_bound: f.allowlist.eq_ignore_ascii_case("merkle")
                    || f.claim_condition.merkle_root_kind.eq_ignore_ascii_case("merkle"),
            });
        }
    }
    out
}

/// Read-only Thirdweb inspection of a contract on the selected chain.
pub async fn thirdweb_inspect(rpc: &RpcClient, contract: Address) -> Result<ThirdwebInspection> {
    let code = rpc.get_code(&contract).await?;
    let fixtures = load_thirdweb_fixtures()?;
    let matches = detect_thirdweb_in_bytecode(&fixtures, &code);
    Ok(ThirdwebInspection {
        contract,
        detected: !matches.is_empty(),
        matches,
        live_enabled: THIRDWEB_LIVE_ENABLED,
        blocker: THIRDWEB_BLOCKER.to_string(),
    })
}

/// Typed refusal for any Thirdweb LIVE attempt before a signature.
pub fn refuse_thirdweb_live() -> anyhow::Error {
    anyhow::Error::msg(THIRDWEB_BLOCKER)
}


/// Typed refusal: the source calldata embeds wallet-bound material we cannot
/// safely rebuild for another wallet.
#[derive(Debug, Clone)]
pub struct UnsupportedWalletBoundCalldata {
    pub reasons: Vec<String>,
}

impl std::fmt::Display for UnsupportedWalletBoundCalldata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "wallet-bound calldata: {}", self.reasons.join("; "))
    }
}

impl std::error::Error for UnsupportedWalletBoundCalldata {}

/// One wallet-bound suspicion with a human explanation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WalletBoundReason {
    /// A decoded address argument equals the source `from` (or source
    /// recipient) — replaying it sends the mint/claim to the OLD wallet.
    SourceRecipientParam { index: usize },
    /// A bytes/bytes32[] parameter on a claim/mint-like function — likely a
    /// merkle proof or wallet-bound signature blob.
    PotentialProofParam { index: usize, ty: String },
    /// Known permit-family selector: replay would re-use a spent approval.
    PermitSelector { signature: String },
    /// Function name suggests signed authorization handling.
    SignatureParam { index: usize, ty: String },
    /// No verified signature could be resolved for the selector: params are
    /// opaque, so nothing can be proven safe.
    UnknownAbi,
}

impl WalletBoundReason {
    pub fn explain(&self) -> String {
        match self {
            Self::SourceRecipientParam { index } => {
                format!("argument #{index} is the source wallet address (recipient)")
            }
            Self::PotentialProofParam { index, ty } => {
                format!("argument #{index} ({ty}) looks like a merkle proof / signature blob")
            }
            Self::PermitSelector { signature } => {
                format!("selector is a permit-family call ({signature})")
            }
            Self::SignatureParam { index, ty } => {
                format!("argument #{index} ({ty}) looks like a signed authorization")
            }
            Self::UnknownAbi => "selector is not in any known ABI — parameters are opaque"
                .to_string(),
        }
    }
}

/// The extracted source: only the fields a replay may reuse.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodedSource {
    pub source_tx_hash: B256,
    /// Source sender — DETECTION ONLY (recipient-binding checks); it is
    /// never copied into the adapted intent.
    pub source_from: Address,
    pub to: Address,
    pub value: U256,
    pub input: Bytes,
    /// First 4 bytes of `input`, when present.
    pub selector: Option<[u8; 4]>,
    /// Best-effort resolved signature (explorer/4byte), None if unresolved.
    pub signature: Option<String>,
}

/// Structured preview of the adapted intent (prompt §4.5).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdaptPreview {
    /// What the source call was.
    pub source: SourceSummary,
    /// What the adapted run will reuse (immutable by default).
    pub reuse: ReuseSummary,
    /// What is deliberately dropped and rebuilt per wallet.
    pub dropped: Vec<&'static str>,
    /// Wallet-bound suspicions; non-empty (or unknown ABI) blocks execution.
    pub wallet_bound: Vec<WalletBoundReason>,
    /// False when execution must fail closed.
    pub executable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSummary {
    pub tx_hash: B256,
    pub selector_hex: String,
    pub to: Address,
    pub value_wei: String,
    pub signature: Option<String>,
    /// Source chain label as validated (explicit chain selection).
    pub chain_id: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReuseSummary {
    pub to: Address,
    /// Value the run will send: the observed source value, optionally
    /// overridden by the user (never auto-raised).
    pub value_wei: String,
    pub selector_hex: String,
    pub data_len: usize,
}

/// Known permit-family signatures whose selectors are always wallet-bound.
const PERMIT_SIGNATURES: &[&str] = &[
    // ERC-20 EIP-2612
    "permit(address,address,uint256,uint256,uint8,bytes32,bytes32)",
    // DAI-style
    "permit(address,uint256,uint256,uint8,bytes32,bytes32)",
    // ERC-721 EIP-4494
    "permit(address,uint256,uint256,uint8,bytes32,bytes32)",
    "permit(address,address,uint256,uint256,bytes)",
];

fn selector_of(signature: &str) -> [u8; 4] {
    let hash = keccak256(signature.as_bytes());
    [hash[0], hash[1], hash[2], hash[3]]
}

/// Split a resolved signature into (name, param types). Tolerates simple
/// nested parens (tuples) because the detector only needs top-level types.
pub fn split_signature(signature: &str) -> Option<(String, Vec<String>)> {
    let (name, rest) = signature.split_once('(')?;
    if name.is_empty() {
        return None;
    }
    // Strip exactly ONE closing paren (tuples keep their own).
    let rest = rest.strip_suffix(')').unwrap_or(rest);
    let mut depth = 0usize;
    let mut params = Vec::new();
    let mut current = String::new();
    for ch in rest.chars() {
        match ch {
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => {
                params.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        params.push(current.trim().to_string());
    }
    params.retain(|p| !p.is_empty());
    Some((name.to_string(), params))
}

/// Analyze resolved signature + calldata against the source `from` for
/// wallet-bound material. Pure and offline — the async wrapper only fetches
/// candidate signatures.
///
/// `source_from` is used for DETECTION ONLY; it is never copied into the
/// adapted intent.
pub fn analyze_wallet_bound(
    signature: Option<&str>,
    selector: Option<[u8; 4]>,
    input: &[u8],
    source_from: Address,
) -> Vec<WalletBoundReason> {
    let mut reasons = Vec::new();
    let Some(sel) = selector else {
        // Empty input = plain value transfer; nothing wallet-bound in it.
        return reasons;
    };
    if let Some(sig) = signature {
        if PERMIT_SIGNATURES.iter().any(|p| selector_of(p) == sel) {
            reasons.push(WalletBoundReason::PermitSelector {
                signature: sig.to_string(),
            });
        }
        if let Some((name, params)) = split_signature(sig) {
            let lower = name.to_ascii_lowercase();
            let proof_like_fn = ["claim", "mint", "redeem", "allowlist", "merkle"]
                .iter()
                .any(|k| lower.contains(k));
            for (index, ty) in params.iter().enumerate() {
                let ty_lower = ty.to_ascii_lowercase();
                let word = param_word(input, index);
                // Address param equal to the source wallet → recipient-bound.
                if ty_lower == "address" {
                    if let Some(word) = word {
                        let mut raw = [0u8; 20];
                        raw.copy_from_slice(&word[12..32]);
                        let decoded = Address::from(raw);
                        if decoded == source_from {
                            reasons.push(WalletBoundReason::SourceRecipientParam { index });
                        }
                    }
                }
                let is_blob = ty_lower.starts_with("bytes");
                let looks_like_proof = ty_lower.contains("[]") || ty_lower == "bytes";
                if is_blob
                    && (proof_like_fn || looks_like_proof)
                    && (ty_lower.contains("32") || ty_lower.contains("[]") || ty_lower == "bytes")
                {
                    reasons.push(WalletBoundReason::PotentialProofParam {
                        index,
                        ty: ty.clone(),
                    });
                }
                if ty_lower.contains("signature")
                    || (is_blob && lower.contains("sign"))
                    || (is_blob && lower.contains("authorize"))
                {
                    reasons.push(WalletBoundReason::SignatureParam {
                        index,
                        ty: ty.clone(),
                    });
                }
            }
            return reasons;
        }
    }
    // No resolved signature → parameters are opaque: fail closed.
    reasons.push(WalletBoundReason::UnknownAbi);
    reasons
}

/// The raw 32-byte word of argument `index` in ABI-encoded `input`, if it
/// fits (static layout only — dynamic params beyond the head are skipped).
fn param_word(input: &[u8], index: usize) -> Option<[u8; 32]> {
    if input.len() < 4 + (index + 1) * 32 {
        return None;
    }
    let start = 4 + index * 32;
    let mut word = [0u8; 32];
    word.copy_from_slice(&input[start..start + 32]);
    // Dynamic params store an offset, not data — values with a high nibble
    // look like offsets; skip them to avoid false address matches.
    if word[0] != 0 {
        return None;
    }
    Some(word)
}

/// Decode + validate a source transaction on the explicitly chosen chain
/// (prompt §4.1–4.2). Read-only: no signing, no broadcast.
pub async fn decode_source_transaction(
    rpc: &RpcClient,
    expected_chain_id: Option<u64>,
    tx_hash: B256,
) -> Result<DecodedSource> {
    let chain_id = rpc.chain_id().await?;
    if chain_id == 0 {
        bail!("RPC returned invalid chain id 0");
    }
    if let Some(expected) = expected_chain_id {
        if chain_id != expected {
            bail!(
                "RPC chain {chain_id} does not match the explicitly selected chain {expected}"
            );
        }
    }
    let tx = rpc
        .transaction_by_hash(&tx_hash)
        .await?
        .ok_or_else(|| anyhow::anyhow!("transaction {tx_hash:?} not found on chain {chain_id}"))?;
    let receipt = rpc
        .transaction_receipt_from(&tx_hash, 0)
        .await?
        .ok_or_else(|| anyhow::anyhow!("receipt for {tx_hash:?} not found"))?;
    let status = receipt.get("status").and_then(|v| v.as_str()).unwrap_or("");
    if !status.eq_ignore_ascii_case("0x1") {
        bail!("source transaction did not succeed (status {status}) — refusing to adapt a reverted/failed call");
    }
    let to = tx
        .get("to")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("source transaction has no `to` (contract creation) — nothing to adapt"))?;
    let to: Address = to
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid source `to`: {e}"))?;
    let code = rpc.get_code(&to).await?;
    if code.is_empty() {
        bail!("target {to:?} has no contract code on chain {chain_id}");
    }
    let value = tx
        .get("value")
        .and_then(|v| v.as_str())
        .and_then(parse_hex_or_dec_u256)
        .ok_or_else(|| anyhow::anyhow!("source transaction has no readable `value`"))?;
    // Detection-only: used to flag recipient-bound params, never copied.
    let source_from = tx
        .get("from")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<Address>().ok())
        .unwrap_or(Address::ZERO);
    let input_hex = tx.get("input").and_then(|v| v.as_str()).unwrap_or("0x");
    let input: Bytes = hex::decode(input_hex.trim_start_matches("0x"))
        .map_err(|e| anyhow::anyhow!("invalid source input hex: {e}"))?
        .into();
    let selector = (input.len() >= 4).then(|| {
        let mut s = [0u8; 4];
        s.copy_from_slice(&input[..4]);
        s
    });
    // Best-effort signature resolution: offline known set first, then 4byte.
    let signature = selector.and_then(|sel| {
        crate::abi::KNOWN_MINT_SELECTORS
            .iter()
            .find(|(known, _)| known.len() == 4 && known[..] == sel[..])
            .map(|(_, sig)| sig.to_string())
    });
    Ok(DecodedSource {
        source_tx_hash: tx_hash,
        source_from,
        to,
        value,
        input,
        selector,
        signature,
    })
}

fn parse_hex_or_dec_u256(s: &str) -> Option<U256> {
    let t = s.trim();
    if let Some(hex_part) = t.strip_prefix("0x") {
        if hex_part.is_empty() {
            return Some(U256::ZERO);
        }
        U256::from_str_radix(hex_part, 16).ok()
    } else {
        U256::from_str_radix(t, 10).ok()
    }
}

/// Build the structured preview. `value_override_eth` is a user-supplied
/// decimal string; it is NEVER auto-raised above the source value.
pub fn build_preview(
    decoded: &DecodedSource,
    chain_id: u64,
    source_from: Address,
    signature_hint: Option<&str>,
    value_override_eth: Option<&str>,
) -> Result<AdaptPreview> {
    let signature = decoded
        .signature
        .as_deref()
        .or(signature_hint)
        .map(str::to_string);
    let wallet_bound = analyze_wallet_bound(
        signature.as_deref(),
        decoded.selector,
        &decoded.input,
        source_from,
    );
    let value = match value_override_eth {
        None => decoded.value,
        Some(v) => crate::amount::eth_to_wei(v.trim())?,
    };
    let selector_hex = decoded
        .selector
        .map(|s| format!("0x{}", hex::encode(s)))
        .unwrap_or_else(|| "0x".to_string());
    let executable = wallet_bound.is_empty();
    Ok(AdaptPreview {
        source: SourceSummary {
            tx_hash: decoded.source_tx_hash,
            selector_hex: selector_hex.clone(),
            to: decoded.to,
            value_wei: decoded.value.to_string(),
            signature: signature.clone(),
            chain_id,
        },
        reuse: ReuseSummary {
            to: decoded.to,
            value_wei: value.to_string(),
            selector_hex,
            data_len: decoded.input.len(),
        },
        dropped: vec![
            "from",
            "nonce",
            "gasLimit",
            "gasPrice",
            "maxFeePerGas",
            "maxPriorityFeePerGas",
            "signature (v/r/s)",
            "source chainId",
            "accessList",
        ],
        wallet_bound: wallet_bound.clone(),
        executable,
    })
}

/// Turn a decoded + analyzed source into per-wallet intents for execution.
/// Fails closed on any wallet-bound suspicion (prompt §4.8).
pub fn adapt_intents(
    decoded: &DecodedSource,
    preview: &AdaptPreview,
    signers: &[crate::types::Signer],
    value: U256,
) -> Result<Vec<crate::strategy::TxIntent>> {
    if !preview.executable {
        let reasons: Vec<String> = preview
            .wallet_bound
            .iter()
            .map(|r| r.explain())
            .collect();
        return Err(UnsupportedWalletBoundCalldata { reasons }.into());
    }
    let built_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Ok(signers
        .iter()
        .map(|s| crate::strategy::TxIntent {
            chain_id: preview.source.chain_id,
            from: s.address(),
            to: decoded.to,
            value,
            data: decoded.input.clone().into(),
            quantity: 1,
            open_condition: crate::strategy::types::OpenCondition::None,
            provenance: crate::strategy::types::IntentProvenance {
                adapter: "custom".to_string(),
                source: format!("decoded {:?}", decoded.source_tx_hash),
                built_at_ms,
            },
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(sig: &str) -> [u8; 4] {
        selector_of(sig)
    }

    fn addr_word(a: Address) -> [u8; 32] {
        let mut w = [0u8; 32];
        w[12..32].copy_from_slice(a.as_slice());
        w
    }

    fn calldata(sel: [u8; 4], words: &[[u8; 32]]) -> Vec<u8> {
        let mut out = sel.to_vec();
        for w in words {
            out.extend_from_slice(w);
        }
        out
    }

    #[test]
    fn splits_signatures_with_tuples() {
        let (name, params) =
            split_signature("mint(uint256,(address,bytes32))").unwrap();
        assert_eq!(name, "mint");
        assert_eq!(params, vec!["uint256".to_string(), "(address,bytes32)".to_string()]);
    }

    #[test]
    fn source_recipient_param_is_detected() {
        let from = Address::from([7u8; 20]);
        // mint(address recipient, uint256 qty) with recipient == source from
        let data = calldata(sel("mint(address,uint256)"), &[addr_word(from), [0u8; 32]]);
        let reasons = analyze_wallet_bound(
            Some("mint(address,uint256)"),
            Some(sel("mint(address,uint256)")),
            &data,
            from,
        );
        assert!(reasons
            .iter()
            .any(|r| matches!(r, WalletBoundReason::SourceRecipientParam { index: 0 })));
    }

    #[test]
    fn proof_param_on_claim_fn_is_detected() {
        let data = calldata(sel("claim(uint256,bytes32[])"), &[[0u8; 32], [0u8; 32]]);
        let reasons = analyze_wallet_bound(
            Some("claim(uint256,bytes32[])"),
            Some(sel("claim(uint256,bytes32[])")),
            &data,
            Address::from([1u8; 20]),
        );
        assert!(reasons
            .iter()
            .any(|r| matches!(r, WalletBoundReason::PotentialProofParam { .. })));
    }

    #[test]
    fn permit_selector_always_fails_closed() {
        let sig = PERMIT_SIGNATURES[0];
        let data = calldata(sel(sig), &[[0u8; 32]; 7]);
        let reasons =
            analyze_wallet_bound(Some(sig), Some(sel(sig)), &data, Address::from([2u8; 20]));
        assert!(reasons
            .iter()
            .any(|r| matches!(r, WalletBoundReason::PermitSelector { .. })));
    }

    #[test]
    fn unknown_abi_fails_closed_but_plain_transfer_does_not() {
        // Unknown selector + data → UnknownAbi.
        let reasons =
            analyze_wallet_bound(None, Some([0xde, 0xad, 0xbe, 0xef]), &[1u8; 40], Address::ZERO);
        assert!(reasons
            .iter()
            .any(|r| matches!(r, WalletBoundReason::UnknownAbi)));
        // No selector (plain value transfer) → nothing wallet-bound.
        let reasons = analyze_wallet_bound(None, None, &[], Address::ZERO);
        assert!(reasons.is_empty());
    }

    #[test]
    fn clean_simple_mint_is_executable() {
        let from = Address::from([9u8; 20]);
        let other = Address::from([8u8; 20]);
        // mint(uint256) with qty — recipient is NOT the source from.
        let data = calldata(sel("mint(uint256)"), &[[0u8; 32]]);
        let reasons = analyze_wallet_bound(
            Some("mint(uint256)"),
            Some(sel("mint(uint256)")),
            &data,
            from,
        );
        assert!(reasons.is_empty(), "{reasons:?}");
        // Value-override preview parses without f64.
        let decoded = DecodedSource {
            source_tx_hash: B256::from([1; 32]),
            source_from: from,
            to: other,
            value: U256::from(1_000_000_000_000_000_000u64),
            input: data.into(),
            selector: Some(sel("mint(uint256)")),
            signature: Some("mint(uint256)".into()),
        };
        let preview =
            build_preview(&decoded, 8453, from, None, Some("0.5")).unwrap();
        assert!(preview.executable);
        assert_eq!(preview.reuse.value_wei, "500000000000000000");
        assert_eq!(preview.dropped.len(), 9);
        let _ = other;
    }

    #[test]
    fn adapt_intents_fail_closed_typed() {
        let from = Address::from([7u8; 20]);
        let data = calldata(sel("mint(address,uint256)"), &[addr_word(from), [0u8; 32]]);
        let decoded = DecodedSource {
            source_tx_hash: B256::from([1; 32]),
            source_from: from,
            to: Address::from([3u8; 20]),
            value: U256::ZERO,
            input: data.into(),
            selector: Some(sel("mint(address,uint256)")),
            signature: Some("mint(address,uint256)".into()),
        };
        let preview = build_preview(&decoded, 1, from, None, None).unwrap();
        assert!(!preview.executable);
        let err = adapt_intents(&decoded, &preview, &[], U256::ZERO)
            .expect_err("must fail closed");
        let typed = err
            .downcast_ref::<UnsupportedWalletBoundCalldata>()
            .expect("typed error");
        assert!(typed.reasons[0].contains("source wallet address"));
    }

    // ---- Thirdweb fixture gate (Phase 3B) -------------------------------

    /// PUSH4-emitting fake bytecode for the fixture selector set.
    fn fake_bytecode_with(selectors: &[[u8; 4]]) -> Vec<u8> {
        let mut code = vec![0x60, 0x00, 0x60, 0x40]; // preamble noise
        for s in selectors {
            code.extend_from_slice(&[0x63]); // PUSH4
            code.extend_from_slice(s);
        }
        code
    }

    #[test]
    fn thirdweb_fixtures_load_and_selectors_are_consistent() {
        let fixtures = load_thirdweb_fixtures().unwrap();
        assert!(fixtures.len() >= 2);
        for f in &fixtures {
            assert!(!f.claim_signature.is_empty());
            // The claim selector hex must actually be keccak-derived.
            let h = alloy_primitives::keccak256(f.claim_signature.as_bytes());
            let expected = format!("0x{}", hex::encode(&h[..4]));
            assert_eq!(f.claim_selector_hex, expected, "{}", f.name);
        }
    }

    #[test]
    fn thirdweb_detection_matches_and_fails_closed() {
        let fixtures = load_thirdweb_fixtures().unwrap();
        let erc721 = fixtures.iter().find(|f| f.kind == "erc721").unwrap();
        let selectors: Vec<[u8; 4]> = erc721
            .bytecode_selectors_hex
            .iter()
            .map(|h| {
                let b = hex::decode(h.trim_start_matches("0x")).unwrap();
                let mut s = [0u8; 4];
                s.copy_from_slice(&b);
                s
            })
            .collect();
        let matches = detect_thirdweb_in_bytecode(&fixtures, &fake_bytecode_with(&selectors));
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].fixture_name, erc721.name);
        assert!(!matches[0].wallet_bound, "none-allowlist fixture");

        // A missing selector → no match (fail closed, no partial credit).
        let partial = &selectors[..selectors.len() - 1];
        assert!(detect_thirdweb_in_bytecode(&fixtures, &fake_bytecode_with(partial)).is_empty());
        // Random bytecode → no match.
        assert!(detect_thirdweb_in_bytecode(&fixtures, &fake_bytecode_with(&[[9, 9, 9, 9]])).is_empty());
    }

    #[test]
    fn thirdweb_merkel_fixture_is_wallet_bound_and_live_blocked() {
        let fixtures = load_thirdweb_fixtures().unwrap();
        let erc1155 = fixtures.iter().find(|f| f.kind == "erc1155").unwrap();
        assert!(erc1155.allowlist.eq_ignore_ascii_case("merkle"));
        let selectors: Vec<[u8; 4]> = erc1155
            .bytecode_selectors_hex
            .iter()
            .map(|h| {
                let b = hex::decode(h.trim_start_matches("0x")).unwrap();
                let mut s = [0u8; 4];
                s.copy_from_slice(&b);
                s
            })
            .collect();
        let matches = detect_thirdweb_in_bytecode(&fixtures, &fake_bytecode_with(&selectors));
        assert!(matches[0].wallet_bound);
        // LIVE gate is compile-time off with the typed blocker.
        assert!(THIRDWEB_BLOCKER.contains("MissingVerifiedFixture"));
        let _ = refuse_thirdweb_live();
        // (compile-time: THIRDWEB_LIVE_ENABLED is `false` by construction)
    }
}
