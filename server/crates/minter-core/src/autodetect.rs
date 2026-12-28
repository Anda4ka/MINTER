//! Raw Mint auto-detect: from a contract address (or a mint site URL) work out
//! which call mints, what it costs and which stages exist. Read-only: nothing
//! here signs or broadcasts.

use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;

use alloy_primitives::{Address, B256, U256, address};
use anyhow::{Context, Result, bail};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Serialize;
use serde_json::{Value, json};

use crate::abi::{
    EIP1967_IMPLEMENTATION_SLOT, build_calldata, extract_selectors, function_selector,
    parse_eip1167_implementation, parse_function_signature,
};
use crate::amount::wei_to_eth_string;
use crate::rpc::RpcClient;

pub const SEADROP: Address = address!("00005EA00Ac477B1030CE78506496e8C2dE24bf5");
const OPENSEA_FEE_RECIPIENT: Address = address!("0000a26b00c1F0DF003000390027140000fAa719");
const NATIVE_TOKEN: Address = address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");
/// Caller of the simulations when no vault wallet is given.
const PROBE_ADDRESS: Address = address!("1234567890AbcdEF1234567890aBcdef12345678");
/// Replaced by each signing wallet's address at mint time.
pub const WALLET_PLACEHOLDER: &str = "{wallet}";

/// JSON-RPC transport, so tests can replay recorded chain data.
pub trait ChainReader: Sync {
    fn request(&self, method: &str, params: Value) -> impl Future<Output = Result<Value>> + Send;
}

impl ChainReader for RpcClient {
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.call(method, params).await
    }
}

/// The call to put into the Raw Mint form.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MintPlan {
    /// Address that receives the transaction (SeaDrop for OpenSea drops).
    pub target: String,
    pub function: String,
    pub params: Vec<String>,
    /// Total value per wallet for `quantity`.
    pub value_wei: String,
    pub value_eth: String,
    pub quantity: u64,
    /// `ok`, `reverted: …` or `not checked` — result of the `eth_call` dry run.
    pub check: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MintStage {
    pub name: String,
    /// `live`, `upcoming`, `ended`, `paused` or `unknown`.
    pub status: String,
    pub start_time: Option<u64>,
    pub end_time: Option<u64>,
    /// Price of one NFT, `None` when the contract does not expose it.
    pub price_eth: Option<String>,
    /// ERC-20 payment token; `None` for the native coin.
    pub currency: Option<String>,
    pub per_wallet_limit: Option<u64>,
    pub allowlist: bool,
    pub note: String,
    /// `None` when Raw Mint cannot execute this stage.
    pub plan: Option<MintPlan>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DetectReport {
    pub contract: String,
    /// `seadrop`, `thirdweb-erc721`, `thirdweb-erc1155`, `generic` or `unknown`.
    pub kind: String,
    pub implementation: Option<String>,
    pub stages: Vec<MintStage>,
    pub other_functions: Vec<String>,
    /// Other mintable contracts found on the mint site.
    pub other_contracts: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct DetectOptions {
    pub quantity: u64,
    pub now: u64,
    pub from: Option<Address>,
}

// ─── Chain reads ────────────────────────────────────────────────────────────

fn hex_bytes(v: &Value) -> Result<Vec<u8>> {
    let s = v.as_str().context("RPC result is not a string")?;
    hex::decode(s.strip_prefix("0x").unwrap_or(s)).context("RPC result is not hex")
}

fn word(data: &[u8], i: usize) -> Option<U256> {
    data.get(i * 32..i * 32 + 32).map(U256::from_be_slice)
}

fn word_u64(data: &[u8], i: usize) -> Option<u64> {
    word(data, i).map(|w| w.saturating_to::<u64>())
}

fn word_address(data: &[u8], i: usize) -> Option<Address> {
    data.get(i * 32 + 12..i * 32 + 32).map(Address::from_slice)
}

fn address_array(data: &[u8]) -> Vec<Address> {
    let len = word_u64(data, 1).unwrap_or(0).min(32) as usize;
    (0..len).filter_map(|i| word_address(data, 2 + i)).collect()
}

struct Contract<'a, R> {
    rpc: &'a R,
    selectors: Vec<[u8; 4]>,
}

impl<R: ChainReader> Contract<'_, R> {
    fn has(&self, signature: &str) -> bool {
        self.selectors.contains(&function_selector(signature))
    }
}

async fn get_code<R: ChainReader>(rpc: &R, at: Address) -> Result<Vec<u8>> {
    hex_bytes(&rpc.request("eth_getCode", json!([at, "latest"])).await?)
}

async fn view<R: ChainReader>(rpc: &R, to: Address, sig: &str, args: &[String]) -> Result<Vec<u8>> {
    let data = build_calldata(sig, args)?;
    let out = rpc
        .request("eth_call", json!([{ "to": to, "data": data }, "latest"]))
        .await?;
    hex_bytes(&out)
}

async fn view_word<R: ChainReader>(c: &Contract<'_, R>, to: Address, sig: &str) -> Option<U256> {
    if !c.has(sig) {
        return None;
    }
    word(&view(c.rpc, to, sig, &[]).await.ok()?, 0)
}

async fn first_word<R: ChainReader>(
    c: &Contract<'_, R>,
    to: Address,
    sigs: &[&'static str],
) -> Option<(&'static str, U256)> {
    for sig in sigs {
        if let Some(v) = view_word(c, to, sig).await {
            return Some((sig, v));
        }
    }
    None
}

/// Run the planned call as `eth_call`, funding the caller with a state
/// override where the node supports it.
async fn simulate<R: ChainReader>(rpc: &R, plan: &MintPlan, from: Address) -> Result<()> {
    let params: Vec<String> = plan
        .params
        .iter()
        .map(|p| {
            if p == WALLET_PLACEHOLDER {
                format!("{from:?}")
            } else {
                p.clone()
            }
        })
        .collect();
    let data = build_calldata(&plan.function, &params)?;
    let value: U256 = plan.value_wei.parse()?;
    let tx = json!({
        "from": from,
        "to": plan.target,
        "value": format!("0x{value:x}"),
        "data": data,
    });
    let mut funded = serde_json::Map::new();
    funded.insert(
        format!("{from:?}"),
        json!({ "balance": "0x3635c9adc5dea0000000" }),
    );
    let first = rpc.request("eth_call", json!([tx, "latest", funded])).await;
    match first {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().to_ascii_lowercase().contains("revert") => Err(e),
        Err(_) => rpc
            .request("eth_call", json!([tx, "latest"]))
            .await
            .map(|_| ()),
    }
}

async fn check<R: ChainReader>(rpc: &R, mut plan: MintPlan, from: Address) -> MintPlan {
    plan.check = match simulate(rpc, &plan, from).await {
        Ok(()) => "ok".into(),
        Err(e) => {
            let full = e.to_string();
            // The node's own error follows the transport wrapping.
            let reason = full.rsplit(" error: ").next().unwrap_or(&full);
            let msg: String = reason.chars().take(160).collect();
            if full.to_ascii_lowercase().contains("revert") {
                format!("reverted: {msg}")
            } else {
                format!("not checked: {msg}")
            }
        }
    };
    plan
}

fn plan(target: Address, function: &str, params: Vec<String>, price: U256, qty: u64) -> MintPlan {
    let value = price.saturating_mul(U256::from(qty));
    MintPlan {
        target: target.to_checksum(None),
        function: function.to_string(),
        params,
        value_wei: value.to_string(),
        value_eth: wei_to_eth_string(value),
        quantity: qty,
        check: "not checked".into(),
    }
}

fn window_status(now: u64, start: Option<u64>, end: Option<u64>) -> &'static str {
    match (start, end) {
        (Some(s), _) if s > now => "upcoming",
        (_, Some(e)) if e != 0 && e <= now => "ended",
        _ => "live",
    }
}

fn stage(name: &str, now: u64, start: Option<u64>, end: Option<u64>) -> MintStage {
    MintStage {
        name: name.to_string(),
        status: window_status(now, start, end).to_string(),
        start_time: start.filter(|&s| s > 0),
        // Far-future sentinels mean "no end".
        end_time: end.filter(|&e| e > 0 && e < 100_000_000_000),
        ..Default::default()
    }
}

// ─── OpenSea SeaDrop ────────────────────────────────────────────────────────

async fn detect_seadrop<R: ChainReader>(
    c: &Contract<'_, R>,
    nft: Address,
    opts: &DetectOptions,
    report: &mut DetectReport,
) -> Result<()> {
    let rpc = c.rpc;
    let from = opts.from.unwrap_or(PROBE_ADDRESS);
    let arg = [format!("{nft:?}")];
    let public = view(rpc, SEADROP, "getPublicDrop(address)", &arg)
        .await
        .context("SeaDrop getPublicDrop failed")?;
    let price = word(&public, 0).context("short getPublicDrop reply")?;
    let start = word_u64(&public, 1).context("short getPublicDrop reply")?;
    let end = word_u64(&public, 2).context("short getPublicDrop reply")?;
    let limit = word_u64(&public, 3).context("short getPublicDrop reply")?;
    let restricted = word_u64(&public, 5).unwrap_or(0) != 0;

    if start != 0 || end != 0 {
        let mut s = stage("public", opts.now, Some(start), Some(end));
        s.price_eth = Some(wei_to_eth_string(price));
        s.per_wallet_limit = Some(limit).filter(|&l| l > 0);
        let allowed = view(rpc, SEADROP, "getAllowedFeeRecipients(address)", &arg)
            .await
            .map(|d| address_array(&d))
            .unwrap_or_default();
        let fee = allowed
            .first()
            .copied()
            .or((!restricted).then_some(OPENSEA_FEE_RECIPIENT));
        match fee {
            Some(fee) => {
                let p = plan(
                    SEADROP,
                    "mintPublic(address,address,address,uint256)",
                    vec![
                        format!("{nft:?}"),
                        format!("{fee:?}"),
                        format!("{:?}", Address::ZERO),
                        opts.quantity.to_string(),
                    ],
                    price,
                    opts.quantity,
                );
                // Only the running stage can be simulated.
                s.plan = Some(if s.status == "live" {
                    check(rpc, p, from).await
                } else {
                    p
                });
            }
            None => s.note = "no allowed fee recipient is configured".into(),
        }
        report.stages.push(s);
    }

    let gated = |name: &str, note: &str| MintStage {
        name: name.into(),
        status: "unknown".into(),
        allowlist: true,
        note: note.into(),
        ..Default::default()
    };
    if let Ok(root) = view(rpc, SEADROP, "getAllowListMerkleRoot(address)", &arg).await {
        if word(&root, 0).is_some_and(|r| !r.is_zero()) {
            report.stages.push(gated(
                "allowlist",
                "price, time and proof are off-chain; mint it from the OpenSea tab",
            ));
        }
    }
    if let Ok(data) = view(rpc, SEADROP, "getSigners(address)", &arg).await {
        if !address_array(&data).is_empty() {
            report.stages.push(gated(
                "signed",
                "needs a server signature; mint it from the OpenSea tab",
            ));
        }
    }
    if let Ok(data) = view(rpc, SEADROP, "getTokenGatedAllowedTokens(address)", &arg).await {
        for token in address_array(&data).into_iter().take(5) {
            let args = [format!("{nft:?}"), format!("{token:?}")];
            let Ok(d) = view(rpc, SEADROP, "getTokenGatedDrop(address,address)", &args).await
            else {
                continue;
            };
            let mut s = stage("token-gated", opts.now, word_u64(&d, 2), word_u64(&d, 3));
            s.price_eth = word(&d, 0).map(wei_to_eth_string);
            s.per_wallet_limit = word_u64(&d, 1).filter(|&l| l > 0);
            s.allowlist = true;
            s.note = format!("holders of {token:?}; not supported by Raw Mint");
            report.stages.push(s);
        }
    }
    Ok(())
}

// ─── Thirdweb Drop ──────────────────────────────────────────────────────────

const CLAIM_721: &str =
    "claim(address,uint256,address,uint256,(bytes32[],uint256,uint256,address),bytes)";
const CLAIM_1155: &str =
    "claim(address,uint256,uint256,address,uint256,(bytes32[],uint256,uint256,address),bytes)";

struct Condition {
    start: u64,
    max_supply: U256,
    claimed: U256,
    limit: U256,
    merkle: bool,
    price: U256,
    currency: Address,
}

/// The struct ends in a `string`, so the reply is an offset word followed by
/// the struct head.
fn decode_condition(data: &[u8]) -> Option<Condition> {
    let body = data.get(word_u64(data, 0)? as usize..)?;
    Some(Condition {
        start: word_u64(body, 0)?,
        max_supply: word(body, 1)?,
        claimed: word(body, 2)?,
        limit: word(body, 3)?,
        merkle: !word(body, 4)?.is_zero(),
        price: word(body, 5)?,
        currency: word_address(body, 6)?,
    })
}

async fn thirdweb_stages<R: ChainReader>(
    c: &Contract<'_, R>,
    nft: Address,
    token_id: Option<u64>,
    opts: &DetectOptions,
) -> Vec<MintStage> {
    let rpc = c.rpc;
    let from = opts.from.unwrap_or(PROBE_ADDRESS);
    let prefix: Vec<String> = token_id.iter().map(u64::to_string).collect();
    let (list_sig, get_sig) = match token_id {
        Some(_) => (
            "claimCondition(uint256)",
            "getClaimConditionById(uint256,uint256)",
        ),
        None => ("claimCondition()", "getClaimConditionById(uint256)"),
    };
    let Ok(list) = view(rpc, nft, list_sig, &prefix).await else {
        return Vec::new();
    };
    let first = word_u64(&list, 0).unwrap_or(0);
    let count = word_u64(&list, 1).unwrap_or(0).min(20);
    let mut conditions = Vec::new();
    for id in first..first.saturating_add(count) {
        let mut args = prefix.clone();
        args.push(id.to_string());
        if let Some(cond) = view(rpc, nft, get_sig, &args)
            .await
            .ok()
            .and_then(|d| decode_condition(&d))
        {
            conditions.push(cond);
        }
    }

    let mut out = Vec::new();
    for (i, cond) in conditions.iter().enumerate() {
        // A phase runs until the next one starts.
        let end = conditions.get(i + 1).map(|n| n.start);
        let name = match token_id {
            Some(t) => format!("token {t} · phase {}", i + 1),
            None => format!("phase {}", i + 1),
        };
        let mut s = stage(&name, opts.now, Some(cond.start), end);
        let native = cond.currency == NATIVE_TOKEN || cond.currency == Address::ZERO;
        s.price_eth = native.then(|| wei_to_eth_string(cond.price));
        s.currency = (!native).then(|| cond.currency.to_checksum(None));
        s.per_wallet_limit = (cond.limit < U256::from(u64::MAX) && !cond.limit.is_zero())
            .then(|| cond.limit.to::<u64>());
        s.allowlist = cond.merkle;
        let sold_out = cond.claimed >= cond.max_supply;
        if sold_out {
            s.note = "phase supply is exhausted".into();
        } else if !native {
            s.note = format!(
                "paid in ERC-20 ({} base units each); not supported by Raw Mint",
                cond.price
            );
        } else if cond.limit.is_zero() {
            s.note = "allowlist only; needs a merkle proof".into();
        } else {
            if cond.merkle {
                s.note = "public limit and price; allowlisted wallets may get better ones".into();
            }
            let mut params = vec![WALLET_PLACEHOLDER.to_string()];
            params.extend(prefix.clone());
            params.extend([
                opts.quantity.to_string(),
                format!("{:?}", cond.currency),
                cond.price.to_string(),
                format!("([],0,{},{:?})", U256::MAX, Address::ZERO),
                "0x".to_string(),
            ]);
            let sig = if token_id.is_some() {
                CLAIM_1155
            } else {
                CLAIM_721
            };
            let p = plan(nft, sig, params, cond.price, opts.quantity);
            // Only the running phase can be simulated.
            s.plan = Some(if s.status == "live" {
                check(rpc, p, from).await
            } else {
                p
            });
        }
        out.push(s);
    }
    out
}

// ─── Plain mint contracts ───────────────────────────────────────────────────

const PRICE_GETTERS: &[&str] = &[
    "mintPrice()",
    "publicPrice()",
    "publicMintPrice()",
    "publicSalePrice()",
    "PUBLIC_PRICE()",
    "PUBLIC_MINT_PRICE()",
    "MINT_PRICE()",
    "price()",
    "PRICE()",
    "cost()",
    "publicCost()",
    "getPrice()",
    "getMintPrice()",
    "mintFee()",
    "tokenPrice()",
    "salePrice()",
];
const ALLOWLIST_PRICE_GETTERS: &[&str] = &[
    "allowlistPrice()",
    "whitelistPrice()",
    "presalePrice()",
    "wlPrice()",
    "whitelistMintPrice()",
    "allowListPrice()",
];
const PUBLIC_FLAGS: &[&str] = &[
    "publicSaleActive()",
    "isPublicSaleActive()",
    "publicSaleIsActive()",
    "publicMintActive()",
    "publicMintOpen()",
    "publicSaleOpen()",
    "publicSale()",
    "saleIsActive()",
    "isSaleActive()",
    "saleActive()",
    "mintActive()",
    "isMintActive()",
    "mintEnabled()",
    "publicEnabled()",
];
const START_GETTERS: &[&str] = &[
    "publicSaleStartTime()",
    "publicStartTime()",
    "publicMintStartTime()",
    "publicSaleStart()",
    "saleStartTime()",
    "mintStartTime()",
    "startTime()",
];
const END_GETTERS: &[&str] = &[
    "publicSaleEndTime()",
    "publicEndTime()",
    "saleEndTime()",
    "mintEndTime()",
    "endTime()",
];
const LIMIT_GETTERS: &[&str] = &[
    "maxPerWallet()",
    "MAX_PER_WALLET()",
    "maxMintPerWallet()",
    "MAX_MINT_PER_WALLET()",
    "maxPerAddress()",
    "MAX_PER_ADDRESS()",
    "walletLimit()",
];
/// Ordered by how likely the name is the public mint.
const PUBLIC_MINTS: &[&str] = &[
    "publicMint(uint256)",
    "mintPublic(uint256)",
    "publicSaleMint(uint256)",
    "mint(uint256)",
    "purchase(uint256)",
    "mintNFT(uint256)",
    "claim(uint256)",
    "buy(uint256)",
    "publicMint(address,uint256)",
    "mint(address,uint256)",
    "mintTo(address,uint256)",
    "publicMint()",
    "mint()",
    "claim()",
    "mint(address)",
    "freeMint(uint256)",
    "freeMint()",
];
const ALLOWLIST_MINTS: &[&str] = &[
    "allowlistMint(uint256,bytes32[])",
    "whitelistMint(uint256,bytes32[])",
    "presaleMint(uint256,bytes32[])",
    "mint(uint256,bytes32[])",
    "mint(uint8,uint256,bytes32[])",
    "whitelistMint(bytes32[])",
];

/// Verified-ABI names that look like a user mint but are not in the tables.
fn abi_mint_candidate(signature: &str) -> bool {
    let Ok((name, types)) = parse_function_signature(signature) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let user_prefix = ["mint", "public", "claim", "purchase", "buy", "freemint"]
        .iter()
        .any(|p| name.starts_with(p));
    let not_a_mint = [
        "owner", "reserve", "admin", "dev", "team", "airdrop", "gift", "price", "active", "count",
        "limit", "supply", "time", "enabled", "open",
    ]
    .iter()
    .any(|w| name.contains(w));
    user_prefix && !not_a_mint && types.len() <= 2 && types.iter().all(|t| is_fillable(t))
}

fn is_fillable(ty: &str) -> bool {
    ty == "address" || ty.starts_with("uint")
}

fn fill_params(signature: &str, qty: u64) -> Option<Vec<String>> {
    let (_, types) = parse_function_signature(signature).ok()?;
    if types.iter().filter(|t| t.starts_with("uint")).count() > 1 {
        return None;
    }
    types
        .iter()
        .map(|t| match t.as_str() {
            "address" => Some(WALLET_PLACEHOLDER.to_string()),
            t if t.starts_with("uint") => Some(qty.to_string()),
            _ => None,
        })
        .collect()
}

async fn detect_generic<R: ChainReader>(
    c: &Contract<'_, R>,
    nft: Address,
    abi: &[String],
    opts: &DetectOptions,
    report: &mut DetectReport,
) {
    let rpc = c.rpc;
    let from = opts.from.unwrap_or(PROBE_ADDRESS);

    let mut candidates: Vec<String> = PUBLIC_MINTS
        .iter()
        .filter(|s| c.has(s))
        .map(|s| s.to_string())
        .collect();
    for sig in abi {
        if c.has(sig) && abi_mint_candidate(sig) && !candidates.contains(sig) {
            candidates.push(sig.clone());
        }
    }
    let allowlist_fn = ALLOWLIST_MINTS.iter().find(|s| c.has(s));
    if candidates.is_empty() && allowlist_fn.is_none() {
        return;
    }

    let price = first_word(c, nft, PRICE_GETTERS).await;
    let paused = view_word(c, nft, "paused()")
        .await
        .is_some_and(|v| !v.is_zero());
    let flag = first_word(c, nft, PUBLIC_FLAGS).await;
    let start = first_word(c, nft, START_GETTERS)
        .await
        .map(|(_, v)| v.saturating_to::<u64>());
    let end = first_word(c, nft, END_GETTERS)
        .await
        .map(|(_, v)| v.saturating_to::<u64>());
    let limit = first_word(c, nft, LIMIT_GETTERS)
        .await
        .map(|(_, v)| v.saturating_to::<u64>());

    if !candidates.is_empty() {
        let mut s = stage("public", opts.now, start, end);
        s.price_eth = price.map(|(_, p)| wei_to_eth_string(p));
        s.per_wallet_limit = limit.filter(|&l| l > 0);

        let mut chosen: Option<MintPlan> = None;
        let mut others = Vec::new();
        for sig in &candidates {
            let free = sig.starts_with("freeMint");
            let qty = if fill_params(sig, 2) == fill_params(sig, 3) {
                1
            } else {
                opts.quantity
            };
            let Some(params) = fill_params(sig, qty) else {
                continue;
            };
            let unit = if free {
                U256::ZERO
            } else {
                price.map(|(_, p)| p).unwrap_or(U256::ZERO)
            };
            if chosen.as_ref().is_some_and(|p| p.check == "ok") {
                others.push(sig.clone());
                continue;
            }
            let p = check(rpc, plan(nft, sig, params, unit, qty), from).await;
            match &chosen {
                None => chosen = Some(p),
                Some(prev) if p.check == "ok" => {
                    others.push(prev.function.clone());
                    chosen = Some(p);
                }
                Some(_) => others.push(sig.clone()),
            }
        }
        let verified = chosen.as_ref().is_some_and(|p| p.check == "ok");
        if price.is_none() {
            if verified {
                report.warnings.push(
                    "no price getter found; the call succeeds with value 0 — confirm it is free"
                        .into(),
                );
                s.price_eth = Some("0".into());
            } else {
                s.note = "price not found on-chain — enter the value yourself".into();
            }
        }
        if paused {
            s.status = "paused".into();
        } else if flag.is_some_and(|(_, v)| v.is_zero()) && s.status == "live" {
            s.status = "upcoming".into();
            s.note = format!("{} is false", flag.map(|(n, _)| n).unwrap_or_default());
        } else if flag.is_none() && start.is_none() && !verified {
            s.status = "unknown".into();
        }
        if let Some(p) = &chosen {
            if p.check != "ok" && !matches!(s.status.as_str(), "upcoming" | "paused") {
                report.warnings.push(format!(
                    "{} did not pass the dry run — check function and price",
                    p.function
                ));
            }
        }
        s.plan = chosen;
        report.stages.push(s);
        report.other_functions = others;
    }

    if let Some(sig) = allowlist_fn {
        let wl_price = first_word(c, nft, ALLOWLIST_PRICE_GETTERS).await;
        report.stages.push(MintStage {
            name: "allowlist".into(),
            status: "unknown".into(),
            price_eth: wl_price.map(|(_, p)| wei_to_eth_string(p)),
            allowlist: true,
            note: format!("{sig} needs a proof — use Custom with a Proofs JSON"),
            ..Default::default()
        });
    }
}

/// Solady "PUSH0-less" minimal proxy, used by newer Thirdweb clones.
fn parse_push0_clone(code: &[u8]) -> Option<Address> {
    let rest = code.strip_prefix(&[
        0x3d, 0x3d, 0x3d, 0x3d, 0x36, 0x3d, 0x3d, 0x37, 0x36, 0x3d, 0x73,
    ])?;
    rest.get(..20).map(Address::from_slice)
}

// ─── Entry point ────────────────────────────────────────────────────────────

/// Detect how to mint `nft`. `abi` is the verified explorer ABI, if any.
pub async fn detect<R: ChainReader>(
    rpc: &R,
    nft: Address,
    abi: &[String],
    opts: DetectOptions,
) -> Result<DetectReport> {
    let opts = DetectOptions {
        quantity: opts.quantity.max(1),
        ..opts
    };
    if nft == SEADROP {
        bail!("This is the shared SeaDrop contract — paste the NFT contract address");
    }
    let code = get_code(rpc, nft).await?;
    if code.is_empty() {
        bail!("No contract at this address on the selected network");
    }
    let mut report = DetectReport {
        contract: nft.to_checksum(None),
        ..Default::default()
    };

    let mut implementation = parse_eip1167_implementation(&code)
        .or_else(|| parse_push0_clone(&code))
        .filter(|a| *a != Address::ZERO && *a != nft);
    if implementation.is_none() {
        let slot = B256::from(EIP1967_IMPLEMENTATION_SLOT);
        if let Ok(v) = rpc
            .request("eth_getStorageAt", json!([nft, slot, "latest"]))
            .await
        {
            implementation = hex_bytes(&v)
                .ok()
                .and_then(|b| word_address(&b, 0))
                .filter(|a| *a != Address::ZERO && *a != nft);
        }
    }
    let mut selectors = extract_selectors(&code);
    if let Some(i) = implementation {
        selectors.extend(extract_selectors(&get_code(rpc, i).await?));
        report.implementation = Some(i.to_checksum(None));
    }
    let c = Contract { rpc, selectors };

    if c.has("mintSeaDrop(address,uint256)") {
        report.kind = "seadrop".into();
        detect_seadrop(&c, nft, &opts, &mut report).await?;
    } else if c.has(CLAIM_721) && c.has("decimals()") {
        report.kind = "unknown".into();
        report
            .warnings
            .push("this is an ERC-20 token drop, not an NFT — not supported".into());
    } else if c.has(CLAIM_721) {
        report.kind = "thirdweb-erc721".into();
        report.stages = thirdweb_stages(&c, nft, None, &opts).await;
    } else if c.has(CLAIM_1155) {
        report.kind = "thirdweb-erc1155".into();
        let ids = view_word(&c, nft, "nextTokenIdToMint()")
            .await
            .map(|v| v.saturating_to::<u64>())
            .unwrap_or(1);
        for id in 0..ids.min(10) {
            report
                .stages
                .extend(thirdweb_stages(&c, nft, Some(id), &opts).await);
        }
        if ids > 10 {
            report
                .warnings
                .push(format!("only the first 10 of {ids} token ids were read"));
        }
    } else {
        report.kind = "generic".into();
        detect_generic(&c, nft, abi, &opts, &mut report).await;
    }

    if report.stages.is_empty() && report.warnings.is_empty() {
        if report.kind == "generic" {
            report.kind = "unknown".into();
        }
        report
            .warnings
            .push("no mint stage found — use Discover functions and fill the form by hand".into());
    }
    Ok(report)
}

/// Run [`detect`] over mint-site candidates and keep the best one.
pub async fn detect_best<R: ChainReader>(
    rpc: &R,
    chain: &str,
    candidates: &[Address],
    opts: DetectOptions,
    use_explorer: bool,
) -> Result<DetectReport> {
    let mut found: Vec<DetectReport> = Vec::new();
    let mut last_error = None;
    for &nft in candidates.iter().take(8) {
        let abi = if use_explorer {
            crate::raw_mint::explorer_abi(chain, &nft).await
        } else {
            Vec::new()
        };
        let mut result = detect(rpc, nft, &abi, opts).await;
        // A proxy's verified ABI usually lives on its implementation.
        if let Ok(r) = &result
            && use_explorer
            && matches!(r.kind.as_str(), "generic" | "unknown")
            && r.stages.iter().all(|s| s.plan.is_none())
            && let Some(implementation) = r.implementation.as_ref().and_then(|a| a.parse().ok())
        {
            let abi = crate::raw_mint::explorer_abi(chain, &implementation).await;
            if !abi.is_empty() {
                result = detect(rpc, nft, &abi, opts).await;
            }
        }
        match result {
            Ok(r) => found.push(r),
            Err(e) => last_error = Some(e),
        }
    }
    // Stable sort: ties keep the mint site's ranking.
    found.sort_by_key(|r| {
        std::cmp::Reverse((
            r.stages.iter().any(|s| s.plan.is_some()),
            !r.stages.is_empty(),
        ))
    });
    let mut found = found.into_iter();
    let Some(mut best) = found.next() else {
        return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("No contract address found")));
    };
    best.other_contracts = found
        .filter(|r| !r.stages.is_empty())
        .map(|r| r.contract)
        .collect();
    Ok(best)
}

// ─── Mint site URL ──────────────────────────────────────────────────────────

/// Shared infrastructure that mint sites embed next to the collection.
const NOT_COLLECTIONS: &[Address] = &[
    Address::ZERO,
    SEADROP,
    OPENSEA_FEE_RECIPIENT,
    NATIVE_TOKEN,
    address!("cA11bde05977b3631167028862bE2a173976CA11"),
    address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
    address!("4200000000000000000000000000000000000006"),
    address!("0000000000000068F116a894984e2DB1123eB395"),
    address!("000000000022D473030F116dDEE9F6B43aC78BA3"),
    address!("5FF137D4b0FDCD49DcA30c7CF57E578a026d2789"),
    address!("0000000071727De22E5E9d8BAf0edAc6f37da032"),
    address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
    address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
];

/// Addresses in `text`, with whether a mint/contract word precedes each.
fn scan_addresses(text: &str) -> Vec<(Address, bool)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 42 <= b.len() {
        let hex40 = b[i] == b'0'
            && b[i + 1] == b'x'
            && b[i + 2..i + 42].iter().all(u8::is_ascii_hexdigit)
            && b.get(i + 42).is_none_or(|c| !c.is_ascii_hexdigit());
        if !hex40 {
            i += 1;
            continue;
        }
        if let Ok(a) = text[i..i + 42].parse::<Address>() {
            let before = String::from_utf8_lossy(&b[i.saturating_sub(60)..i]).to_ascii_lowercase();
            let hinted = ["contract", "nft", "mint", "collection", "drop"]
                .iter()
                .any(|w| before.contains(w));
            if !NOT_COLLECTIONS.contains(&a) {
                out.push((a, hinted));
            }
        }
        i += 42;
    }
    out
}

fn rank_addresses(hits: Vec<(Address, bool)>) -> Vec<Address> {
    let mut ranked: Vec<(Address, usize)> = Vec::new();
    for (a, hinted) in hits {
        let score = if hinted { 10 } else { 1 };
        match ranked.iter_mut().find(|(x, _)| *x == a) {
            Some(e) => e.1 += score,
            None => ranked.push((a, score)),
        }
    }
    ranked.sort_by_key(|e| std::cmp::Reverse(e.1));
    ranked.into_iter().map(|e| e.0).collect()
}

/// `opensea.io/collection/<slug>[/…]` → slug.
pub fn opensea_slug(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url.trim()).ok()?;
    if !matches!(url.host_str()?, "opensea.io" | "www.opensea.io") {
        return None;
    }
    let mut segments = url.path_segments()?;
    if !matches!(segments.next()?, "collection" | "drops") {
        return None;
    }
    let slug = segments.next()?;
    (!slug.is_empty()).then(|| slug.to_string())
}

/// Contracts of an OpenSea collection on `chain` (public GraphQL, no key).
fn slug_contracts(reply: &Value, chain: &str) -> Vec<Address> {
    let canon = |c: &str| match c.to_ascii_lowercase().as_str() {
        "matic" => "polygon".to_string(),
        "mainnet" | "eth" => "ethereum".to_string(),
        "ape_chain" => "apechain".to_string(),
        other => other.to_string(),
    };
    reply
        .pointer("/data/collectionBySlug/contracts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| {
            c.pointer("/chain/identifier")
                .and_then(Value::as_str)
                .is_some_and(|id| canon(id) == canon(chain))
        })
        .filter_map(|c| c["contractAddress"].as_str()?.parse().ok())
        .collect()
}

async fn opensea_contracts(slug: &str, chain: &str) -> Result<Vec<Address>> {
    let query = "query($slug:String!){collectionBySlug(slug:$slug){... on Collection{contracts{contractAddress chain{identifier}}}}}";
    let reply: Value = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent("Mozilla/5.0 (compatible; MINTER)")
        .build()?
        .post("https://gql.opensea.io/graphql")
        .header("x-app-id", "os2-web")
        .json(&json!({ "query": query, "variables": { "slug": slug } }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("OpenSea collection lookup failed — paste the contract address instead")?;
    let found = slug_contracts(&reply, chain);
    if found.is_empty() {
        bail!("OpenSea collection '{slug}' has no contract on {chain}");
    }
    Ok(found)
}

/// UI entry point: an explicit contract wins over the mint site URL.
pub async fn detect_input<R: ChainReader>(
    rpc: &R,
    chain: &str,
    contract: &str,
    url: &str,
    opts: DetectOptions,
) -> Result<DetectReport> {
    let (contract, url) = (contract.trim(), url.trim());
    let candidates = if !contract.is_empty() {
        vec![contract.parse().context("invalid contract address")?]
    } else if let Some(slug) = opensea_slug(url) {
        opensea_contracts(&slug, chain).await?
    } else if !url.is_empty() {
        candidates_from_url(url).await?
    } else {
        bail!("Enter a contract address or a mint site URL");
    };
    detect_best(rpc, chain, &candidates, opts, true).await
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || matches!(
                    (a, b, c),
                    (0 | 240..=255, _, _)
                        | (100, 64..=127, _)
                        | (192, 0, 0 | 2)
                        | (192, 88, 99)
                        | (198, 18 | 19, _)
                        | (198, 51, 100)
                        | (203, 0, 113)
                ))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            // Only global unicast, excluding special-purpose, 6to4 and documentation ranges.
            matches!(a, 0x2000..=0x3fff)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

fn is_public_web_url(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    match host.trim_start_matches('[').trim_end_matches(']').parse() {
        Ok(ip) => is_public_ip(ip),
        Err(_) => {
            let host = host.trim_end_matches('.');
            !(host == "localhost" || host.ends_with(".localhost"))
        }
    }
}

struct SystemDns;

impl Resolve for SystemDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .collect::<Vec<_>>();
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

struct PublicDns<R>(R);

impl<R: Resolve> Resolve for PublicDns<R> {
    fn resolve(&self, name: Name) -> Resolving {
        let resolving = self.0.resolve(name);
        Box::pin(async move {
            let addrs: Vec<_> = resolving.await?.collect();
            if addrs.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "mint site DNS returned no addresses",
                )
                .into());
            }
            if addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "mint site DNS returned a non-public address",
                )
                .into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn mint_site_client(resolver: impl Resolve + 'static) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent("Mozilla/5.0 (compatible; MINTER)")
        // A proxy could resolve the hostname itself, bypassing our resolver.
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns(resolver)))
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if !is_public_web_url(a.url()) {
                a.error("mint site redirect must target a public http(s) address")
            } else if a.previous().len() < 5 {
                a.follow()
            } else {
                a.stop()
            }
        }))
}

async fn fetch_text(client: &reqwest::Client, url: reqwest::Url) -> Result<(reqwest::Url, String)> {
    const MAX: usize = 4 * 1024 * 1024;
    let mut resp = client.get(url).send().await?.error_for_status()?;
    let final_url = resp.url().clone();
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() >= MAX {
            break;
        }
    }
    Ok((final_url, String::from_utf8_lossy(&body).into_owned()))
}

fn script_sources(html: &str, base: &reqwest::Url) -> Vec<reqwest::Url> {
    let mut out = Vec::new();
    for part in html.split("src=\"").skip(1) {
        let Some(src) = part.split('"').next() else {
            continue;
        };
        if let Ok(u) = base.join(src) {
            if u.path().ends_with(".js") && u.origin() == base.origin() && !out.contains(&u) {
                out.push(u);
            }
        }
    }
    // App code is usually emitted after the vendor chunks.
    out.reverse();
    out.truncate(12);
    out
}

/// Candidate collection contracts for a mint site, best first.
pub async fn candidates_from_url(url: &str) -> Result<Vec<Address>> {
    let parsed = reqwest::Url::parse(url.trim()).context("invalid mint site URL")?;
    if !is_public_web_url(&parsed) {
        bail!("Mint site URL must be a public http(s) address");
    }
    let in_url = rank_addresses(scan_addresses(parsed.as_str()));
    if !in_url.is_empty() {
        return Ok(in_url);
    }
    let client = mint_site_client(SystemDns).build()?;
    let (base, html) = fetch_text(&client, parsed).await.context(
        "could not read the mint site (it may block bots) — paste the contract address instead",
    )?;
    let mut hits = scan_addresses(&html);
    for script in script_sources(&html, &base) {
        if let Ok((_, js)) = fetch_text(&client, script).await {
            hits.extend(scan_addresses(&js));
        }
    }
    let ranked = rank_addresses(hits);
    if ranked.is_empty() {
        bail!("No contract address found on the mint site — paste it instead");
    }
    Ok(ranked)
}

#[cfg(test)]
#[path = "autodetect_tests.rs"]
mod tests;
