//! Scatter.art launchpad: collection + mint-list API and public `mint` calldata.
//!
//! Public lists (`root` is a tiny integer key, empty merkle) can be encoded
//! locally — no Scatter HTTP on the fire path. Private / signed lists still
//! need `POST /v1/mint`.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::types::ChainId;

const API_BASE: &str = "https://api.scatter.art/v1";

/// `mint((bytes32,bytes32[]),uint256,address,bytes)`
pub fn mint_selector() -> [u8; 4] {
    let h = keccak256(b"mint((bytes32,bytes32[]),uint256,address,bytes)");
    [h[0], h[1], h[2], h[3]]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScatterCollection {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub address: Address,
    pub chain_id: u64,
    pub chain: String,
    pub max_items: u64,
    pub num_items: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScatterMintList {
    pub id: String,
    pub name: String,
    pub root: B256,
    pub address: Address,
    pub token_price: String,
    pub currency_address: Address,
    pub currency_symbol: String,
    pub decimals: u32,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
    pub wallet_limit: u64,
    pub list_limit: u64,
    pub unit_size: u64,
    /// True when calldata can be built without Scatter (empty merkle).
    pub public: bool,
}

impl ScatterMintList {
    pub fn price_wei(&self) -> Result<U256> {
        if self.token_price.trim().is_empty() || self.token_price == "0" {
            return Ok(U256::ZERO);
        }
        crate::amount::eth_to_wei(&self.token_price)
            .with_context(|| format!("invalid Scatter list price {}", self.token_price))
    }

    pub fn is_native(&self) -> bool {
        self.currency_address == Address::ZERO
    }
}

/// Slug from `https://www.scatter.art/c/ukiyo` or a bare slug.
pub fn parse_scatter_slug(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches('/');
    for marker in ["scatter.art/c/", "scatter.art/"] {
        if let Some(idx) = raw.find(marker) {
            let after = &raw[idx + marker.len()..];
            let slug = after
                .split('/')
                .next()
                .unwrap_or(after)
                .split('?')
                .next()
                .unwrap_or(after)
                .trim();
            if !slug.is_empty() && slug != "c" {
                return slug.to_string();
            }
        }
    }
    raw.trim_start_matches('/').to_string()
}

/// Public lists on Scatter use incrementing keys (`0x0`, `0x1`, …), not a merkle root.
pub fn is_public_list_root(root: B256) -> bool {
    root[..28].iter().all(|&b| b == 0)
}

pub fn chain_name_from_id(id: u64) -> String {
    ChainId::from_id(id)
        .map(|c| c.name().to_string())
        .unwrap_or_else(|| format!("chain-{id}"))
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("minter/scatter")
        .build()
        .context("scatter http client")
}

#[derive(Debug, Deserialize)]
struct CollectionApi {
    id: String,
    name: String,
    address: String,
    chain_id: u64,
    #[serde(default)]
    max_items: u64,
    #[serde(default)]
    num_items: u64,
}

#[derive(Debug, Deserialize)]
struct ListApi {
    id: String,
    #[serde(default)]
    name: String,
    root: String,
    #[serde(default)]
    address: String,
    #[serde(default)]
    token_price: String,
    #[serde(default)]
    currency_address: String,
    #[serde(default)]
    currency_symbol: String,
    #[serde(default)]
    decimals: u32,
    start_time: Option<String>,
    end_time: Option<String>,
    #[serde(default)]
    wallet_limit: u64,
    #[serde(default)]
    list_limit: u64,
    #[serde(default)]
    unit_size: u64,
}

fn parse_addr(s: &str) -> Result<Address> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(Address::ZERO);
    }
    t.parse().with_context(|| format!("bad address {t}"))
}

fn parse_b256(s: &str) -> Result<B256> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(B256::ZERO);
    }
    t.parse().with_context(|| format!("bad bytes32 {t}"))
}

fn parse_rfc3339(s: Option<&str>) -> Option<i64> {
    let s = s?.trim();
    if s.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp())
}

fn map_list(raw: ListApi, fallback_addr: Address) -> Result<ScatterMintList> {
    let root = parse_b256(&raw.root)?;
    let address = if raw.address.trim().is_empty() {
        fallback_addr
    } else {
        parse_addr(&raw.address)?
    };
    Ok(ScatterMintList {
        id: raw.id,
        name: if raw.name.is_empty() {
            "list".into()
        } else {
            raw.name
        },
        root,
        address,
        token_price: if raw.token_price.is_empty() {
            "0".into()
        } else {
            raw.token_price
        },
        currency_address: parse_addr(&raw.currency_address).unwrap_or(Address::ZERO),
        currency_symbol: if raw.currency_symbol.is_empty() {
            "ETH".into()
        } else {
            raw.currency_symbol
        },
        decimals: if raw.decimals == 0 { 18 } else { raw.decimals },
        start_time: parse_rfc3339(raw.start_time.as_deref()),
        end_time: parse_rfc3339(raw.end_time.as_deref()),
        wallet_limit: raw.wallet_limit,
        list_limit: raw.list_limit,
        unit_size: raw.unit_size.max(1),
        public: is_public_list_root(root),
    })
}

pub async fn fetch_collection(slug: &str) -> Result<ScatterCollection> {
    let slug = parse_scatter_slug(slug);
    if slug.is_empty() {
        bail!("Scatter slug required");
    }
    let url = format!("{API_BASE}/collection/{slug}");
    let resp = http_client()?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "Scatter collection `{slug}`: HTTP {status} {}",
            crate::safe_truncate(&text, 240)
        );
    }
    let raw: CollectionApi =
        serde_json::from_str(&text).with_context(|| format!("decode collection `{slug}`"))?;
    Ok(ScatterCollection {
        id: raw.id,
        name: raw.name,
        slug,
        address: parse_addr(&raw.address)?,
        chain_id: raw.chain_id,
        chain: chain_name_from_id(raw.chain_id),
        max_items: raw.max_items,
        num_items: raw.num_items,
    })
}

pub async fn fetch_lists(slug: &str) -> Result<Vec<ScatterMintList>> {
    let slug = parse_scatter_slug(slug);
    let col = fetch_collection(&slug).await?;
    let url = format!("{API_BASE}/collection/{slug}/eligible-invite-lists");
    let resp = http_client()?
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "Scatter lists `{slug}`: HTTP {status} {}",
            crate::safe_truncate(&text, 240)
        );
    }
    let raw: Vec<ListApi> =
        serde_json::from_str(&text).with_context(|| format!("decode lists `{slug}`"))?;
    raw.into_iter()
        .map(|l| map_list(l, col.address))
        .collect()
}

#[derive(Debug, Clone)]
pub struct ScatterMintTx {
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
}

#[derive(Debug, Deserialize)]
struct MintApiResp {
    #[serde(rename = "mintTransaction")]
    mint_transaction: MintApiTx,
}

#[derive(Debug, Deserialize)]
struct MintApiTx {
    to: String,
    value: String,
    data: String,
}

/// Ask Scatter to build calldata (needed for WL / signed / shill lists).
pub async fn fetch_mint_transaction(
    collection: Address,
    chain_id: u64,
    minter: Address,
    list_id: &str,
    quantity: u32,
) -> Result<ScatterMintTx> {
    let body = serde_json::json!({
        "collectionAddress": format!("{collection:?}"),
        "chainId": chain_id,
        "minterAddress": format!("{minter:?}"),
        "lists": [{ "id": list_id, "quantity": quantity.max(1) }],
    });
    let resp = http_client()?
        .post(format!("{API_BASE}/mint"))
        .json(&body)
        .send()
        .await
        .context("POST /v1/mint")?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "Scatter mint API HTTP {status}: {}",
            crate::safe_truncate(&text, 300)
        );
    }
    let parsed: MintApiResp =
        serde_json::from_str(&text).context("decode Scatter mintTransaction")?;
    let to: Address = parsed
        .mint_transaction
        .to
        .parse()
        .context("mintTransaction.to")?;
    let value = parse_int_word(&parsed.mint_transaction.value)?;
    let data = parse_hex_bytes(&parsed.mint_transaction.data)?;
    Ok(ScatterMintTx { to, value, data })
}

fn parse_int_word(s: &str) -> Result<U256> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(U256::ZERO);
    }
    if let Some(hex) = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
    {
        return U256::from_str_radix(hex, 16).context("mint value hex");
    }
    t.parse::<u128>()
        .map(U256::from)
        .or_else(|_| crate::amount::eth_to_wei(t))
        .context("mint value")
}

fn parse_hex_bytes(s: &str) -> Result<Bytes> {
    let t = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    let bytes = hex::decode(t).context("mint data hex")?;
    Ok(Bytes::from(bytes))
}

/// ABI-encode `mint((key, proof), quantity, affiliate, signature)`.
pub fn encode_mint(
    key: B256,
    proof: &[B256],
    quantity: u64,
    affiliate: Address,
    signature: &[u8],
) -> Bytes {
    let mut out = Vec::with_capacity(4 + 8 * 32);
    out.extend_from_slice(&mint_selector());

    // head: auth offset, qty, affiliate, signature offset
    // auth starts at 0x80 (4 words)
    push_u256(&mut out, U256::from(0x80u64));
    push_u256(&mut out, U256::from(quantity));
    push_addr(&mut out, affiliate);
    // signature offset = 0x80 + 2 words (key, proof-offset) + proof tail
    let proof_tail = 32 + proof.len() * 32; // length + items
    let sig_off = 0x80 + 64 + proof_tail;
    push_u256(&mut out, U256::from(sig_off as u64));

    // auth tuple
    out.extend_from_slice(key.as_slice());
    push_u256(&mut out, U256::from(0x40u64)); // proof relative offset
    push_u256(&mut out, U256::from(proof.len() as u64));
    for p in proof {
        out.extend_from_slice(p.as_slice());
    }

    // signature bytes
    push_u256(&mut out, U256::from(signature.len() as u64));
    if !signature.is_empty() {
        out.extend_from_slice(signature);
        let pad = (32 - (signature.len() % 32)) % 32;
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    Bytes::from(out)
}

pub fn encode_public_mint(key: B256, quantity: u64) -> Bytes {
    encode_mint(key, &[], quantity, Address::ZERO, &[])
}

/// `invites(bytes32)` — word 3 is `start` (unix seconds).
pub fn invites_calldata(key: B256) -> Bytes {
    let h = keccak256(b"invites(bytes32)");
    let mut out = Vec::with_capacity(36);
    out.extend_from_slice(&h[..4]);
    out.extend_from_slice(key.as_slice());
    Bytes::from(out)
}

/// Decode `invites(key).start`. `0` / missing = unknown.
pub fn decode_invite_start(data: &[u8]) -> Option<u64> {
    if data.len() < 4 * 32 {
        return None;
    }
    let word = &data[3 * 32..4 * 32];
    let v = U256::from_be_slice(word);
    u64::try_from(v).ok().filter(|&t| t > 0)
}

pub fn total_supply_calldata() -> Bytes {
    // totalSupply()
    Bytes::from(hex::decode("18160ddd").unwrap_or_default())
}

pub fn minted_calldata(minter: Address, key: B256) -> Bytes {
    let h = keccak256(b"minted(address,bytes32)");
    let mut out = Vec::with_capacity(4 + 64);
    out.extend_from_slice(&h[..4]);
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(minter.as_slice());
    out.extend_from_slice(&word);
    out.extend_from_slice(key.as_slice());
    Bytes::from(out)
}

pub fn decode_u256_word(data: &[u8]) -> Option<U256> {
    if data.len() < 32 {
        return None;
    }
    Some(U256::from_be_slice(&data[..32]))
}

fn push_u256(out: &mut Vec<u8>, v: U256) {
    out.extend_from_slice(&v.to_be_bytes::<32>());
}

fn push_addr(out: &mut Vec<u8>, a: Address) {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(a.as_slice());
    out.extend_from_slice(&word);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_from_url_and_bare() {
        assert_eq!(parse_scatter_slug("https://www.scatter.art/c/ukiyo"), "ukiyo");
        assert_eq!(parse_scatter_slug("https://scatter.art/c/ukiyo/"), "ukiyo");
        assert_eq!(parse_scatter_slug("ukiyo"), "ukiyo");
        assert_eq!(
            parse_scatter_slug("https://www.scatter.art/c/wojak-on-robinhood?x=1"),
            "wojak-on-robinhood"
        );
    }

    #[test]
    fn public_root_heuristic() {
        assert!(is_public_list_root(B256::ZERO));
        let mut one = [0u8; 32];
        one[31] = 1;
        assert!(is_public_list_root(B256::from(one)));
        let mut real = [0u8; 32];
        real[0] = 0xc0;
        real[31] = 0x05;
        assert!(!is_public_list_root(B256::from(real)));
    }

    #[test]
    fn selector_matches_live_scatter() {
        assert_eq!(mint_selector(), [0x4a, 0x21, 0xa2, 0xdf]);
    }

    #[test]
    fn public_qty1_matches_live_gloopies() {
        // Captured from POST /v1/mint for Gloopies public list, qty=1, key=0x0.
        let live = hex::decode(
            "4a21a2df\
0000000000000000000000000000000000000000000000000000000000000080\
0000000000000000000000000000000000000000000000000000000000000001\
0000000000000000000000000000000000000000000000000000000000000000\
00000000000000000000000000000000000000000000000000000000000000e0\
0000000000000000000000000000000000000000000000000000000000000000\
0000000000000000000000000000000000000000000000000000000000000040\
0000000000000000000000000000000000000000000000000000000000000000\
0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        assert_eq!(encode_public_mint(B256::ZERO, 1).as_ref(), live);
    }

    #[test]
    fn qty_word_updates() {
        let data = encode_public_mint(B256::ZERO, 5);
        assert_eq!(&data[4 + 32 + 31..4 + 32 + 32], &[5]);
    }

    #[test]
    fn invite_start_word() {
        // ukiyo public: start = 1786996800 = 2026-08-17T20:00:00Z
        let hex = "\
000000000000000000000000000000000000000000000000000bb9551fc24000\
0000000000000000000000000000000000000000000000000000000000000000\
0000000000000000000000000000000000000000000000000000000000000000\
000000000000000000000000000000000000000000000000000000006a836840\
00000000000000000000000000000000000000000000000000000000ffffffff\
0000000000000000000000000000000000000000000000000000000000000005\
00000000000000000000000000000000000000000000000000000000ffffffff\
0000000000000000000000000000000000000000000000000000000000000000\
0000000000000000000000000000000000000000000000000000000000000001\
0000000000000000000000000000000000000000000000000000000000000000\
0000000000000000000000000000000000000000000000000000000000000000";
        let data = hex::decode(hex).unwrap();
        assert_eq!(decode_invite_start(&data), Some(1_786_996_800));
        assert_eq!(invites_calldata(B256::ZERO).len(), 36);
        let minted = minted_calldata(Address::ZERO, B256::ZERO);
        assert_eq!(minted.len(), 68);
        assert_eq!(&minted[..4], &keccak256(b"minted(address,bytes32)")[..4]);
    }

    #[test]
    fn robinhood_chain_name() {
        assert_eq!(chain_name_from_id(4663), "robinhood");
        assert_eq!(chain_name_from_id(1), "ethereum");
    }
}
