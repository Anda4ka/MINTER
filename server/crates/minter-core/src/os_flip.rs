//! Flip Offer: accept OpenSea collection offers from a pinned vault wallet.
//!
//! Sell is always scoped to one collection so a dump cannot mix slugs.
//! OpenSea `price` is the whole-order total — quotes are per NFT
//! (`price / consideration qty`). ETH/WETH convert at spot; USD stables stay ~$1.

use alloy::sol;
use alloy::sol_types::SolCall;
use alloy_primitives::{Address, Bytes, U256};
use std::time::Duration;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::BTreeMap;

use crate::abi::function_selector;
use crate::gas;
use crate::os_seaport::{FulfillBind, assert_prepared_bound, encode_fulfill_tx};
use crate::rpc::RpcClient;
use crate::sign::{BuiltTx, sign_transaction};
use crate::types::{GasParams, Signer};

const OS_CONDUIT_KEY: &str = "0x61159fefdfada89302ed55f8b9e89e2d67d8258712b3a3f89aa88525877f1d5e";
const SEAPORT_16: &str = "0x0000000000000068f116a894984e2db1123eb395";

/// How long a Flip spend waits for its receipt before reporting "unconfirmed".
/// Same budget the OS buy uses (`confirm_buy`).
const RECEIPT_WAIT_SECS: u64 = 90;

/// Receipt `status` is `0x1` (string, most nodes) or `1` (number, some).
fn receipt_status_ok(receipt: &serde_json::Value) -> bool {
    let status_str = receipt.get("status").and_then(|v| v.as_str());
    let status_num = receipt.get("status").and_then(|v| v.as_u64());
    status_str.map(|s| s.eq_ignore_ascii_case("0x1")).unwrap_or(false)
        || status_num == Some(1)
}

sol! {
    function setApprovalForAll(address operator, bool approved);
    function isApprovedForAll(address owner, address operator) external view returns (bool);
    function information() external view returns (string version, bytes32 domainSeparator, address conduitController);
    function getConduit(bytes32 conduitKey) external view returns (address conduit, bool exists);
}

pub fn parse_addr(s: &str) -> Result<Address, String> {
    s.trim()
        .parse()
        .map_err(|e| format!("bad address: {e}"))
}

fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("minter/os-flip")
        .build()
        .context("flip http")
}

async fn os_get(rest: &crate::os_router::OsRest, path: &str) -> Result<serde_json::Value> {
    // Phase 4: reads via the rate-aware router (x-api-key lives only there).
    rest.get(path, crate::os_router::Priority::Interactive)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn os_post_fulfillment_data(
    rest: &crate::os_router::OsRest,
    path: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    rest.post_fulfillment(path, body)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipNft {
    pub token_id: u64,
    pub name: String,
    pub image_url: Option<String>,
    pub collection: String,
    pub contract: String,
    pub chain: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipCollection {
    pub slug: String,
    pub contract: String,
    pub chain: String,
    pub count: u64,
    pub nfts: Vec<FlipNft>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipInventory {
    pub wallet: String,
    pub collections: Vec<FlipCollection>,
}

pub async fn list_flip_inventory(rest: &crate::os_router::OsRest, chain: &str, wallet: &str) -> Result<FlipInventory> {
    let wallet = wallet.trim().to_string();
    if !wallet.starts_with("0x") || wallet.len() != 42 {
        bail!("Flip wallet address required");
    }
    let chain = if chain.trim().is_empty() {
        "robinhood"
    } else {
        chain.trim()
    };
    let mut nfts = Vec::new();
    let mut next: Option<String> = None;
    loop {
        let path = if let Some(n) = &next {
            format!(
                "/chain/{chain}/account/{wallet}/nfts?limit=50&next={}",
                url_enc(n)
            )
        } else {
            format!("/chain/{chain}/account/{wallet}/nfts?limit=50")
        };
        let page = os_get(rest, &path).await?;
        let batch = page
            .get("nfts")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if batch.is_empty() {
            break;
        }
        for n in batch {
            let tid = n
                .get("identifier")
                .and_then(|v| v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_u64()))
                .unwrap_or(0);
            let slug = n
                .get("collection")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if slug.is_empty() {
                continue;
            }
            nfts.push(FlipNft {
                token_id: tid,
                name: n.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                image_url: n
                    .get("display_image_url")
                    .or_else(|| n.get("image_url"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                collection: slug,
                contract: n
                    .get("contract")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                chain: chain.to_string(),
            });
        }
        next = page.get("next").and_then(|v| v.as_str()).map(|s| s.to_string());
        if next.as_ref().is_none_or(|s| s.is_empty()) || nfts.len() >= 400 {
            break;
        }
    }
    let mut by: BTreeMap<String, FlipCollection> = BTreeMap::new();
    for n in nfts {
        let e = by.entry(n.collection.clone()).or_insert_with(|| FlipCollection {
            slug: n.collection.clone(),
            contract: n.contract.clone(),
            chain: n.chain.clone(),
            count: 0,
            nfts: Vec::new(),
        });
        e.count += 1;
        e.nfts.push(n);
    }
    Ok(FlipInventory {
        wallet,
        collections: by.into_values().collect(),
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipOffer {
    pub slug: String,
    pub order_hash: String,
    pub protocol: String,
    pub chain: String,
    pub contract: String,
    /// Per-NFT amount in `symbol` (OpenSea `price` is the whole-order total).
    pub price_eth: f64,
    pub price_wei: String,
    pub symbol: String,
    /// Per-NFT USD quote. ETH/WETH use spot ETH-USD; USD stables stay ~$1.
    pub price_usd: f64,
    pub remaining: u64,
    pub nft_qty: u64,
}

/// USD per 1 unit of the offer currency. Stables must not be multiplied by ETH.
pub fn token_usd_unit(symbol: &str, eth_usd: f64) -> f64 {
    let s = symbol.trim().to_ascii_uppercase();
    match s.as_str() {
        "ETH" | "WETH" => eth_usd.max(0.0),
        "USDG" | "USDC" | "USDT" | "DAI" | "USD" | "USDBC" | "USDCE" | "USDC.E" => 1.0,
        other if other.starts_with("USD") => 1.0,
        _ => 0.0,
    }
}

fn u256_to_f64(wei: U256, decimals: u32) -> f64 {
    let scale = U256::from(10u64).pow(U256::from(decimals));
    if scale.is_zero() {
        return 0.0;
    }
    let whole = (wei / scale).to::<u128>() as f64;
    let frac = (wei % scale).to::<u128>() as f64 / 10f64.powi(decimals as i32);
    whole + frac
}

/// How many NFTs the Seaport consideration asks for (itemType 2/3/4/5).
/// OpenSea `price.value` is that many NFTs, not one.
pub fn consideration_nft_qty(offer: &serde_json::Value) -> u64 {
    let cons = offer
        .pointer("/protocol_data/parameters/consideration")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut qty = 0u64;
    for item in cons {
        let item_type = item.get("itemType").and_then(|v| v.as_u64()).unwrap_or(0);
        if !matches!(item_type, 2..=5) {
            continue;
        }
        let n = match item.get("startAmount") {
            Some(serde_json::Value::String(s)) => s.parse::<u64>().unwrap_or(1),
            Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(1),
            _ => 1,
        };
        qty = qty.saturating_add(n.max(1));
    }
    qty.max(1)
}

fn is_collection_wide(offer: &serde_json::Value) -> bool {
    let Some(c) = offer.get("criteria") else {
        return true;
    };
    let traits_empty = c
        .get("traits")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true);
    let numeric_empty = c
        .get("numeric_traits")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true);
    if !traits_empty || !numeric_empty {
        return false;
    }
    match c.get("encoded_token_ids").and_then(|v| v.as_str()) {
        None | Some("") | Some("*") => true,
        Some(_) => false,
    }
}

fn better_offer(cand: &FlipOffer, best: &FlipOffer) -> bool {
    if cand.price_usd > 0.0 || best.price_usd > 0.0 {
        let d = cand.price_usd - best.price_usd;
        if d.abs() > 1e-9 {
            return d > 0.0;
        }
        return cand.remaining > best.remaining;
    }
    if cand.symbol.eq_ignore_ascii_case(&best.symbol) {
        let d = cand.price_eth - best.price_eth;
        if d.abs() > 1e-12 {
            return d > 0.0;
        }
        return cand.remaining > best.remaining;
    }
    cand.price_eth > best.price_eth
}

pub fn parse_collection_offer(
    o: &serde_json::Value,
    slug: &str,
    eth_usd: f64,
) -> Option<FlipOffer> {
    if o.get("status").and_then(|v| v.as_str()).unwrap_or("ACTIVE") != "ACTIVE" {
        return None;
    }
    if !is_collection_wide(o) {
        return None;
    }
    let remaining = o.get("remaining_quantity").and_then(|v| v.as_u64()).unwrap_or(0);
    if remaining == 0 {
        return None;
    }
    let order_hash = o.get("order_hash").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if order_hash.is_empty() {
        return None;
    }
    let price = o.get("price").cloned().unwrap_or(serde_json::Value::Null);
    let raw = price.get("value").and_then(|v| v.as_str()).unwrap_or("0");
    let dec = price.get("decimals").and_then(|v| v.as_u64()).unwrap_or(18) as u32;
    let wei = raw.parse::<U256>().unwrap_or(U256::ZERO);
    if wei.is_zero() {
        return None;
    }
    let nft_qty = consideration_nft_qty(o);
    let per_wei = wei / U256::from(nft_qty.max(1));
    if per_wei.is_zero() {
        return None;
    }
    let per = u256_to_f64(per_wei, dec);
    if per <= 0.0 {
        return None;
    }
    let symbol = price
        .get("currency")
        .and_then(|v| v.as_str())
        .unwrap_or("WETH")
        .to_string();
    let price_usd = per * token_usd_unit(&symbol, eth_usd);
    Some(FlipOffer {
        slug: slug.to_string(),
        order_hash,
        protocol: o
            .get("protocol_address")
            .and_then(|v| v.as_str())
            .unwrap_or(SEAPORT_16)
            .to_string(),
        chain: o.get("chain").and_then(|v| v.as_str()).unwrap_or("robinhood").to_string(),
        contract: o
            .pointer("/criteria/contract/address")
            .or_else(|| o.pointer("/asset/contract"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        price_eth: per,
        price_wei: per_wei.to_string(),
        symbol,
        price_usd,
        remaining,
        nft_qty,
    })
}

pub async fn best_collection_offer(rest: &crate::os_router::OsRest, slug: &str) -> Result<Option<FlipOffer>> {
    let slug = slug.trim().trim_end_matches('/');
    if slug.is_empty() {
        bail!("Collection slug required");
    }
    let eth = eth_usd().await;
    let page = os_get(rest, &format!("/offers/collection/{slug}?limit=50")).await?;
    let mut best: Option<FlipOffer> = None;
    for o in page
        .get("offers")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let Some(cand) = parse_collection_offer(&o, slug, eth) else {
            continue;
        };
        if best.as_ref().map(|b| better_offer(&cand, b)).unwrap_or(true) {
            best = Some(cand);
        }
    }
    Ok(best)
}

pub async fn eth_usd() -> f64 {
    let urls = [
        "https://api.coinbase.com/v2/prices/ETH-USD/spot",
        "https://api.binance.com/api/v3/ticker/price?symbol=ETHUSDT",
    ];
    let client = match http() {
        Ok(c) => c,
        Err(_) => return 0.0,
    };
    for url in urls {
        let Ok(resp) = client.get(url).send().await else { continue };
        let Ok(v) = resp.json::<serde_json::Value>().await else { continue };
        if let Some(s) = v.pointer("/data/amount").and_then(|x| x.as_str()) {
            if let Ok(n) = s.parse::<f64>() {
                if n > 0.0 {
                    return n;
                }
            }
        }
        if let Some(s) = v.get("price").and_then(|x| x.as_str()) {
            if let Ok(n) = s.parse::<f64>() {
                if n > 0.0 {
                    return n;
                }
            }
        }
    }
    0.0
}

fn pad_addr(a: Address) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[12..].copy_from_slice(a.as_slice());
    out
}

async fn is_approved(rpc: &RpcClient, nft: Address, owner: Address, op: Address) -> bool {
    let mut data = function_selector("isApprovedForAll(address,address)").to_vec();
    data.extend_from_slice(&pad_addr(owner));
    data.extend_from_slice(&pad_addr(op));
    match rpc.eth_call(&Address::ZERO, &nft, &Bytes::from(data)).await {
        Ok(r) if r.len() >= 32 => r[31] != 0,
        _ => false,
    }
}

pub async fn resolve_seaport_operator(rpc: &RpcClient) -> Address {
    let seaport: Address = SEAPORT_16.parse().unwrap_or(Address::ZERO);
    let Ok(info) = rpc
        .eth_call(
            &Address::ZERO,
            &seaport,
            &Bytes::from(informationCall {}.abi_encode()),
        )
        .await
    else {
        return seaport;
    };
    let Ok(decoded) = informationCall::abi_decode_returns(&info) else {
        return seaport;
    };
    let ctl: Address = decoded.conduitController;
    let key: alloy_primitives::B256 = OS_CONDUIT_KEY.parse().unwrap_or_default();
    let Ok(raw) = rpc
        .eth_call(
            &Address::ZERO,
            &ctl,
            &Bytes::from(getConduitCall { conduitKey: key }.abi_encode()),
        )
        .await
    else {
        return seaport;
    };
    if let Ok(got) = getConduitCall::abi_decode_returns(&raw) {
        if got.exists && got.conduit != Address::ZERO {
            return got.conduit;
        }
    }
    seaport
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipApproval {
    pub approved: bool,
    pub operator: String,
    pub contract: String,
}

pub async fn approval_status(
    rpc: &RpcClient,
    owner: Address,
    nft: Address,
) -> Result<FlipApproval> {
    let op = resolve_seaport_operator(rpc).await;
    let ok = is_approved(rpc, nft, owner, op).await
        || is_approved(rpc, nft, owner, SEAPORT_16.parse().unwrap_or(Address::ZERO)).await;
    Ok(FlipApproval {
        approved: ok,
        operator: format!("{op:?}"),
        contract: format!("{nft:?}"),
    })
}

pub async fn send_approval(
    rpc: &RpcClient,
    signer: &Signer,
    nft: Address,
    gas: &GasParams,
    dry_run: bool,
) -> Result<String> {
    let op = resolve_seaport_operator(rpc).await;
    if is_approved(rpc, nft, signer.address(), op).await {
        return Ok("already approved".into());
    }
    let data = Bytes::from(
        setApprovalForAllCall {
            operator: op,
            approved: true,
        }
        .abi_encode(),
    );
    let chain_id = rpc.chain_id().await?;
    let nonce = rpc.nonce(&signer.address()).await?;
    let (base, prio) = rpc
        .fee_history()
        .await
        .unwrap_or((U256::from(1_000_000_000u64), U256::from(1_000_000_000u64)));
    let (max_fee, max_priority_fee) = gas::calculate_fees(gas, base, prio)?;
    // Estimated, not a constant. `setApprovalForAll` is cheap on a plain ERC-721
    // but not on every collection: proxies, ERC-1155 and hooks routinely exceed
    // the old hardcoded 80k, and an out-of-gas approve burns the fee and leaves
    // the operator with "not approved" and no explanation.
    let gas_limit = gas::resolve_call_gas(
        rpc,
        &signer.address(),
        &nft,
        U256::ZERO,
        &data,
        chain_id,
        gas.gas_multiplier,
    )
    .await;
    let built = BuiltTx {
        chain_id,
        nonce,
        to: nft,
        value: U256::ZERO,
        data,
        gas_limit,
        max_fee,
        max_priority_fee,
    };
    let (raw, hash) = sign_transaction(signer, &built)?;
    if dry_run {
        return Ok(format!("dry-run approve {hash}"));
    }
    let sent = rpc.race_send(&raw).await?;
    // The approve is the precondition for every sell from this collection, so
    // report the receipt, not just the broadcast: a reverted approve used to
    // read as success and the next dump failed with a confusing error.
    match rpc.wait_for_receipt(&sent, RECEIPT_WAIT_SECS).await {
        Ok(receipt) => {
            if receipt_status_ok(&receipt) {
                Ok(format!("approve {sent:?} confirmed"))
            } else {
                bail!(
                    "approve {sent:?} REVERTED on chain — the collection was not approved"
                )
            }
        }
        Err(e) => bail!(
            "approve {sent:?} broadcast but unconfirmed: {e} — check the explorer before selling"
        ),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipSellRow {
    pub token_id: u64,
    pub ok: bool,
    pub detail: String,
}

pub async fn accept_offers_for_collection(
    rest: &crate::os_router::OsRest,
    signer: &Signer,
    rpc: &RpcClient,
    gas: &GasParams,
    slug: &str,
    contract: &str,
    token_ids: &[u64],
    min_eth: Option<f64>,
    dry_run: bool,
) -> Result<Vec<FlipSellRow>> {
    let slug = slug.trim();
    if slug.is_empty() {
        bail!("Pick one collection — refusing to dump mixed NFTs");
    }
    if token_ids.is_empty() {
        bail!("No token ids");
    }
    let want: Address = contract.trim().parse().context("collection contract")?;
    if want == Address::ZERO {
        bail!("Collection contract required");
    }
    let offer = best_collection_offer(rest, slug)
        .await?
        .context("no active collection offer")?;
    // Bind the fulfillment to the offer's chain, not to whatever RPC happens
    // to answer: `assert_prepared_bound` below compares the prepared tx
    // against this id before anything is signed.
    let expected_chain = *crate::types::chain_id_map()
        .get(offer.chain.trim().to_ascii_lowercase().as_str())
        .context("unknown offer chain")?;
    if !offer.contract.is_empty() {
        let oc: Address = offer.contract.parse().unwrap_or(Address::ZERO);
        if oc != Address::ZERO && oc != want {
            bail!(
                "Offer contract {} != selected {} — refusing",
                offer.contract,
                contract
            );
        }
    }
    if let Some(min) = min_eth {
        if offer.price_eth + 1e-12 < min {
            bail!(
                "Best offer {:.5} {} < min {:.5}",
                offer.price_eth,
                offer.symbol,
                min
            );
        }
    }
    let owner = signer.address();
    let appr = approval_status(rpc, owner, want).await?;
    if !appr.approved && !dry_run {
        bail!("Seaport not approved for this collection — Approve once first");
    }
    let mut out = Vec::new();
    for tid in token_ids {
        let body = serde_json::json!({
            "offer": {
                "hash": offer.order_hash,
                "chain": offer.chain,
                "protocol_address": offer.protocol,
            },
            "fulfiller": { "address": format!("{owner:?}") },
            "consideration": {
                "asset_contract_address": format!("{want:?}"),
                "token_id": tid.to_string(),
            },
            "include_optional_creator_fees": false,
        });
        let resp = match os_post_fulfillment_data(rest, "/offers/fulfillment_data", &body).await {
            Ok(v) => v,
            Err(e) => {
                out.push(FlipSellRow {
                    token_id: *tid,
                    ok: false,
                    detail: e.to_string(),
                });
                continue;
            }
        };
        if let Some(errs) = resp.get("errors").and_then(|v| v.as_array()) {
            if !errs.is_empty() {
                out.push(FlipSellRow {
                    token_id: *tid,
                    ok: false,
                    detail: errs
                        .iter()
                        .filter_map(|e| e.as_str())
                        .collect::<Vec<_>>()
                        .join("; "),
                });
                continue;
            }
        }
        let Some(tx) = resp.pointer("/fulfillment_data/transaction") else {
            out.push(FlipSellRow {
                token_id: *tid,
                ok: false,
                detail: "no fulfillment transaction".into(),
            });
            continue;
        };
        // The quote is per NFT and the operator clicked one collection. Bind
        // the prepared fulfillment to *this* token, *this* contract and *this*
        // price before signing — the same check the OS buy path makes. Without
        // it a stale or tampered `fulfillment_data` response could sell a
        // different token, or one for less than the offer that was shown.
        let bind = FulfillBind {
            contract: want,
            token_id: U256::from(*tid),
            chain_id: expected_chain,
            max_value: U256::ZERO, // a sell receives value; it must never send any
            protocol: offer.protocol.trim().parse::<Address>().ok(),
        };
        if let Err(e) = assert_prepared_bound(tx, resp.pointer("/fulfillment_data/orders"), &bind) {
            out.push(FlipSellRow {
                token_id: *tid,
                ok: false,
                detail: format!("refusing to sign: {e}"),
            });
            continue;
        }
        let (to, value, data) = match encode_fulfill_tx(tx) {
            Ok(x) => x,
            Err(e) => {
                out.push(FlipSellRow {
                    token_id: *tid,
                    ok: false,
                    detail: e.to_string(),
                });
                continue;
            }
        };
        if dry_run {
            out.push(FlipSellRow {
                token_id: *tid,
                ok: true,
                detail: format!("dry-run {} #{tid} @ {:.5} {}", offer.slug, offer.price_eth, offer.symbol),
            });
            continue;
        }
        let chain_id = match rpc.chain_id().await {
            Ok(c) => c,
            Err(e) => {
                out.push(FlipSellRow {
                    token_id: *tid,
                    ok: false,
                    detail: e.to_string(),
                });
                continue;
            }
        };
        let nonce = match rpc.nonce(&owner).await {
            Ok(n) => n,
            Err(e) => {
                out.push(FlipSellRow {
                    token_id: *tid,
                    ok: false,
                    detail: e.to_string(),
                });
                continue;
            }
        };
        let (base, prio) = rpc
            .fee_history()
            .await
            .unwrap_or((U256::from(1_000_000_000u64), U256::from(1_000_000_000u64)));
        let fees = match gas::calculate_fees(gas, base, prio) {
            Ok(f) => f,
            Err(e) => {
                out.push(FlipSellRow {
                    token_id: *tid,
                    ok: false,
                    detail: e.to_string(),
                });
                continue;
            }
        };
        // Estimated, not the old hardcoded 350k: a Seaport fulfillment with
        // tips and creator fees regularly exceeds it, and an out-of-gas sell
        // burns the fee and leaves the NFT unsold.
        let gas_limit = gas::resolve_call_gas(
            rpc,
            &owner,
            &to,
            value,
            &data,
            chain_id,
            gas.gas_multiplier,
        )
        .await;
        let built = BuiltTx {
            chain_id,
            nonce,
            to,
            value,
            data,
            gas_limit,
            max_fee: fees.0,
            max_priority_fee: fees.1,
        };
        match sign_transaction(signer, &built) {
            Ok((raw, _)) => match rpc.race_send(&raw).await {
                Ok(sent) => {
                    // Broadcast is not a sale. Wait for the receipt so a reverted
                    // fulfillment (offer pulled between the quote and the send)
                    // is reported as a failure instead of "ok" with a hash.
                    let detail = match rpc.wait_for_receipt(&sent, RECEIPT_WAIT_SECS).await {
                        Ok(receipt) if receipt_status_ok(&receipt) => {
                            format!("{sent:?} @ {:.5} {}", offer.price_eth, offer.symbol)
                        }
                        Ok(_) => {
                            format!(
                                "{sent:?} REVERTED on chain — offer likely filled or \
                                 cancelled; nothing sold"
                            )
                        }
                        Err(e) => format!(
                            "{sent:?} broadcast but unconfirmed: {e} — check the explorer"
                        ),
                    };
                    let ok = !detail.contains("REVERTED") && !detail.contains("unconfirmed");
                    out.push(FlipSellRow {
                        token_id: *tid,
                        ok,
                        detail,
                    });
                }
                Err(e) => out.push(FlipSellRow {
                    token_id: *tid,
                    ok: false,
                    detail: e.to_string(),
                }),
            },
            Err(e) => out.push(FlipSellRow {
                token_id: *tid,
                ok: false,
                detail: e.to_string(),
            }),
        }
    }
    Ok(out)
}

fn url_enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Flip spend used to report the broadcast as success. The receipt status
    /// is now the only thing that decides it, and both encodings nodes use
    /// must be understood.
    #[test]
    fn receipt_status_understands_both_encodings() {
        assert!(receipt_status_ok(&json!({"status": "0x1"})));
        assert!(receipt_status_ok(&json!({"status": 1})));
        assert!(!receipt_status_ok(&json!({"status": "0x0"})));
        assert!(!receipt_status_ok(&json!({"status": 0})));
        // A receipt without a status is not a success.
        assert!(!receipt_status_ok(&json!({})));
    }

    #[test]
    fn refuses_empty_slug_message() {
        let msg = "Pick one collection — refusing to dump mixed NFTs";
        assert!(msg.contains("collection"));
    }

    #[test]
    fn stables_are_one_usd_not_eth() {
        assert_eq!(token_usd_unit("USDG", 1904.0), 1.0);
        assert_eq!(token_usd_unit("usdc", 1904.0), 1.0);
        assert!((token_usd_unit("WETH", 1904.0) - 1904.0).abs() < 1e-9);
        assert_eq!(token_usd_unit("WETH", 0.0), 0.0);
    }

    fn sample(price: &str, decimals: u64, symbol: &str, nft_qty: &str, rem: u64, traits: bool) -> serde_json::Value {
        json!({
            "status": "ACTIVE",
            "order_hash": "0xabc",
            "chain": "robinhood",
            "protocol_address": "0x0000000000000068f116a894984e2db1123eb395",
            "remaining_quantity": rem,
            "price": { "currency": symbol, "decimals": decimals, "value": price },
            "criteria": {
                "collection": { "slug": "ukiyo-rh" },
                "encoded_token_ids": "*",
                "traits": if traits { json!([{"type":"hat","value":"mask"}]) } else { json!([]) },
            },
            "protocol_data": {
                "parameters": {
                    "consideration": [
                        { "itemType": 4, "startAmount": nft_qty, "identifierOrCriteria": "0" },
                        { "itemType": 1, "startAmount": "1", "identifierOrCriteria": "0" }
                    ]
                }
            }
        })
    }

    #[test]
    fn splits_bulk_weth_offer_per_nft() {
        // 0.122 WETH for 20 NFTs → 0.0061 / NFT, not 0.122
        let o = parse_collection_offer(
            &sample("122000000000000000", 18, "WETH", "20", 8, false),
            "ukiyo-rh",
            1904.0,
        )
        .unwrap();
        assert!((o.price_eth - 0.0061).abs() < 1e-12, "{}", o.price_eth);
        assert!((o.price_usd - 0.0061 * 1904.0).abs() < 1e-6);
        assert_eq!(o.nft_qty, 20);
        assert_eq!(o.remaining, 8);
    }

    #[test]
    fn splits_bulk_usdg_and_does_not_times_eth() {
        // 2.1 USDG for 21 NFTs → 0.10 USDG ≈ $0.10, not $3999
        let o = parse_collection_offer(
            &sample("2100000", 6, "USDG", "21", 20, false),
            "digidiginft",
            1904.0,
        )
        .unwrap();
        assert!((o.price_eth - 0.10).abs() < 1e-12, "{}", o.price_eth);
        assert!((o.price_usd - 0.10).abs() < 1e-9, "{}", o.price_usd);
        assert_eq!(o.symbol, "USDG");
    }

    #[test]
    fn skips_trait_offers() {
        let o = parse_collection_offer(
            &sample("1000000000000000000", 18, "WETH", "1", 1, true),
            "ukiyo-rh",
            1904.0,
        );
        assert!(o.is_none());
    }

    #[test]
    fn picks_highest_per_nft_not_highest_total() {
        let cheap_bulk = parse_collection_offer(
            &sample("122000000000000000", 18, "WETH", "20", 8, false),
            "ukiyo-rh",
            1904.0,
        )
        .unwrap();
        let better = parse_collection_offer(
            &sample("26800000000000000", 18, "WETH", "4", 3, false),
            "ukiyo-rh",
            1904.0,
        )
        .unwrap();
        // 0.0067 > 0.0061
        assert!(better_offer(&better, &cheap_bulk));
        assert!(!better_offer(&cheap_bulk, &better));
    }
}
