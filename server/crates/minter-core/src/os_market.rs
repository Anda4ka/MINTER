//! OpenSea marketplace: collection listings + Seaport fulfill (buy).
//!
//! Phase 4: all official REST traffic goes through the rate-aware router
//! (crate::os_router) — x-api-key is injected only there.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use alloy_primitives::{Address, U256};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::gas;
use crate::rpc::RpcClient;
use crate::sign::{BuiltTx, sign_transaction};
use crate::types::{GasParams, Signer, chain_id_map};

use crate::os_seaport::{
    FulfillBind, assert_prepared_bound, encode_fulfill_tx, function_name, offered_nfts,
};


#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsListingRow {
    pub token_id: u64,
    pub price_eth: f64,
    pub price_wei: String,
    pub order_hash: String,
    pub protocol: String,
    pub chain: String,
    /// NFT contract the listing offers. Required before we sign a fulfill.
    #[serde(default)]
    pub contract: String,
    pub tags: Vec<String>,
    pub is_leg: bool,
    /// OpenRarity rank (1 = rarest). None if OS has not scored it yet.
    pub rarity_rank: Option<u64>,
    pub rarity_of: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsListingsReport {
    pub slug: String,
    pub floor_eth: Option<f64>,
    pub listings: Vec<OsListingRow>,
    pub legs: Vec<OsListingRow>,
    /// Unique tokens in `listings`.
    #[serde(default)]
    pub listed: u64,
    /// True ONLY when `listed` is the exact collection-wide count — the
    /// book was paged to feed exhaustion. False = partial window
    /// (`/best` page, page-budget cap, deadline or an error): `listed` is
    /// then "rows this report holds", a lower bound that must NEVER be
    /// treated as the collection total.
    #[serde(default)]
    pub listed_exact: bool,
    /// True when this is NOT the full book: a cheap `/best` window, or a
    /// full-book walk that stopped on its page/row budget, deadline or an
    /// error — the UI merges instead of replacing.
    #[serde(default)]
    pub partial: bool,
}

/// Process-wide rate-limit cooldown. One 429 from OpenSea means the API key
/// is saturated — every component (listings poll, sales, offers, traits,
/// classify lookups) shares that key, so they must ALL stop, not just the
/// request that happened to trip the limit. Without the gate each component
/// kept its own retry cadence and the 429s never recovered (observed: feed
/// lag climbing to 280s+ while deep scans were retried at full volume).
async fn os_get(
    rest: &crate::os_router::OsRest,
    path: &str,
) -> Result<serde_json::Value> {
    // Phase 4: all reads go through the rate-aware router; unknown routes
    // fail closed there and the quota/cooldown gates live in the router.
    rest.get(path, crate::os_router::Priority::Background)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn os_post_fulfillment_data(
    rest: &crate::os_router::OsRest,
    path: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    // Fulfillment data: POST but money-path class; at most one identical
    // retry; an HTTP retry never repeats an on-chain transaction.
    rest.post_fulfillment(path, body)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}
fn parse_price_eth(listing: &serde_json::Value) -> (f64, U256) {
    let cur = listing
        .pointer("/price/current")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let raw = cur.get("value").and_then(|v| v.as_str()).unwrap_or("0");
    let dec = cur.get("decimals").and_then(|v| v.as_u64()).unwrap_or(18) as u32;
    let wei = raw.parse::<U256>().unwrap_or(U256::ZERO);
    let scale = U256::from(10u64).pow(U256::from(dec));
    let eth = if scale.is_zero() {
        0.0
    } else {
        let whole = (wei / scale).to::<u128>() as f64;
        let frac = (wei % scale).to::<u128>() as f64 / 10f64.powi(dec as i32);
        whole + frac
    };
    (eth, wei)
}

fn listing_token_id(listing: &serde_json::Value) -> Option<u64> {
    listing
        .pointer("/protocol_data/parameters/offer/0/identifierOrCriteria")
        .and_then(json_id)
        .or_else(|| listing.pointer("/asset/identifier").and_then(json_id))
        .or_else(|| listing.pointer("/nft/identifier").and_then(json_id))
}

/// One selected trait value. AND across types, OR within a type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OsTraitFilter {
    pub trait_type: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsTraitValue {
    pub value: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsTraitCategory {
    pub trait_type: String,
    pub values: Vec<OsTraitValue>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsCollectionTraits {
    pub slug: String,
    pub categories: Vec<OsTraitCategory>,
}

/// No collection-specific "leg" rules. Rarity-near-floor is handled in the UI.
pub fn is_leg(_tags: &[String]) -> bool {
    false
}

fn attr_text(v: &serde_json::Value) -> String {
    v.as_str()
        .map(|s| s.to_string())
        .or_else(|| v.as_i64().map(|n| n.to_string()))
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .or_else(|| v.as_f64().map(|n| n.to_string()))
        .unwrap_or_else(|| v.to_string().trim_matches('"').to_string())
}

/// `type=value` tags, type lowercased so `is_leg` and the UI filter stay stable.
fn tags_from_attrs(attrs: &[serde_json::Value]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for a in attrs {
        let raw_type = a
            .get("trait_type")
            .or_else(|| a.get("traitType"))
            .or_else(|| a.get("name"))
            .or_else(|| a.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let t = if raw_type.eq_ignore_ascii_case("string")
            || raw_type.eq_ignore_ascii_case("number")
            || raw_type.eq_ignore_ascii_case("numeric")
        {
            a.get("name").and_then(|v| v.as_str()).unwrap_or("").trim()
        } else {
            raw_type
        };
        if t.is_empty() {
            continue;
        }
        let v = a.get("value").map(attr_text).unwrap_or_default();
        if v.is_empty() {
            continue;
        }
        let tag = format!("{}={v}", t.to_ascii_lowercase());
        if seen.insert(tag.clone()) {
            out.push(tag);
        }
        if t.eq_ignore_ascii_case("legendary") {
            let alias = format!("1/1={v}");
            if seen.insert(alias.clone()) {
                out.push(alias);
            }
        }
    }
    out
}

fn tag_key(typ: &str, value: &str) -> String {
    format!(
        "{}={}",
        typ.trim().to_ascii_lowercase(),
        value.trim().to_ascii_lowercase()
    )
}

/// AND across trait types, OR within a type. Empty filter matches everything.
pub fn listing_matches_traits(tags: &[String], filters: &[OsTraitFilter]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let have: HashSet<String> = tags.iter().map(|t| t.trim().to_ascii_lowercase()).collect();
    let mut by_type: HashMap<String, Vec<String>> = HashMap::new();
    for f in filters {
        by_type
            .entry(f.trait_type.trim().to_ascii_lowercase())
            .or_default()
            .push(f.value.clone());
    }
    by_type
        .iter()
        .all(|(typ, vals)| vals.iter().any(|v| have.contains(&tag_key(typ, v))))
}

/// Cartesian of OR-groups, capped so a live tick cannot fan out.
pub fn expand_trait_combos(filters: &[OsTraitFilter], cap: usize) -> Vec<Vec<OsTraitFilter>> {
    if filters.is_empty() || cap == 0 {
        return Vec::new();
    }
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for f in filters {
        let typ = f.trait_type.trim();
        let val = f.value.trim();
        if typ.is_empty() || val.is_empty() {
            continue;
        }
        if let Some((_, vals)) = groups.iter_mut().find(|(t, _)| t.eq_ignore_ascii_case(typ)) {
            if !vals.iter().any(|v| v.eq_ignore_ascii_case(val)) {
                vals.push(val.to_string());
            }
        } else {
            groups.push((typ.to_string(), vec![val.to_string()]));
        }
    }
    if groups.is_empty() {
        return Vec::new();
    }
    let mut combos: Vec<Vec<OsTraitFilter>> = vec![Vec::new()];
    for (typ, vals) in groups {
        let mut next = Vec::new();
        for combo in &combos {
            for v in &vals {
                if next.len() >= cap {
                    break;
                }
                let mut row = combo.clone();
                row.push(OsTraitFilter {
                    trait_type: typ.clone(),
                    value: v.clone(),
                });
                next.push(row);
            }
        }
        if next.is_empty() {
            break;
        }
        combos = next;
        if combos.len() >= cap {
            combos.truncate(cap);
            break;
        }
    }
    combos
}

fn traits_query(filters: &[OsTraitFilter]) -> String {
    if filters.is_empty() {
        return String::new();
    }
    let payload: Vec<serde_json::Value> = filters
        .iter()
        .map(|f| {
            serde_json::json!({
                "traitType": f.trait_type,
                "value": f.value,
            })
        })
        .collect();
    let raw = serde_json::to_string(&payload).unwrap_or_else(|_| "[]".into());
    format!("&traits={}", urlencoding_lite(&raw))
}

fn ingest_value_map(
    cats: &mut HashMap<String, HashMap<String, u64>>,
    trait_type: &str,
    val: &serde_json::Value,
) {
    let typ = trait_type.trim();
    if typ.is_empty() {
        return;
    }
    if let Some(obj) = val.as_object() {
        // `{ "mask": 12 }` or `{ "value": "mask", "count": 12 }`
        if let Some(value) = obj.get("value").map(attr_text).filter(|s| !s.is_empty()) {
            let count = obj.get("count").and_then(|x| x.as_u64()).unwrap_or(0);
            cats.entry(typ.to_string())
                .or_default()
                .insert(value, count);
            return;
        }
        let looks_nested = obj.values().any(|x| x.is_object() || x.is_array());
        if looks_nested {
            for (k, inner) in obj {
                ingest_value_map(cats, k, inner);
            }
            return;
        }
        for (value, count) in obj {
            let n = count
                .as_u64()
                .or_else(|| count.as_f64().map(|f| f as u64))
                .unwrap_or(0);
            cats.entry(typ.to_string())
                .or_default()
                .insert(value.clone(), n);
        }
        return;
    }
    if let Some(arr) = val.as_array() {
        for item in arr {
            ingest_value_map(cats, typ, item);
        }
    }
}

pub fn parse_traits_payload(v: &serde_json::Value) -> Vec<OsTraitCategory> {
    let mut cats: HashMap<String, HashMap<String, u64>> = HashMap::new();
    // Current OpenSea: { "categories": { "Hat": "string" }, "counts": { "Hat": { "mask": 12 } } }
    if let Some(obj) = v.get("counts").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            ingest_value_map(&mut cats, k, val);
        }
    }
    if let Some(obj) = v.get("categories").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if val.is_string() {
                continue;
            }
            ingest_value_map(&mut cats, k, val);
        }
    }
    if let Some(obj) = v.get("traits").and_then(|x| x.as_object()) {
        for (k, val) in obj {
            if val.is_string() {
                continue;
            }
            ingest_value_map(&mut cats, k, val);
        }
    }
    if let Some(arr) = v.get("traits").and_then(|x| x.as_array()) {
        for item in arr {
            let t = item
                .get("trait_type")
                .or_else(|| item.get("traitType"))
                .or_else(|| item.get("type"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let value = item.get("value").map(attr_text).unwrap_or_default();
            if t.is_empty() || value.is_empty() {
                continue;
            }
            let count = item.get("count").and_then(|x| x.as_u64()).unwrap_or(0);
            cats.entry(t.to_string()).or_default().insert(value, count);
        }
    }
    let mut out: Vec<OsTraitCategory> = cats
        .into_iter()
        .filter(|(k, _)| {
            let l = k.to_ascii_lowercase();
            l != "string" && l != "number" && l != "numeric"
        })
        .map(|(trait_type, values)| {
            let mut values: Vec<OsTraitValue> = values
                .into_iter()
                .map(|(value, count)| OsTraitValue { value, count })
                .collect();
            values.sort_by(|a, b| {
                b.count.cmp(&a.count).then_with(|| {
                    a.value
                        .to_ascii_lowercase()
                        .cmp(&b.value.to_ascii_lowercase())
                })
            });
            OsTraitCategory { trait_type, values }
        })
        .filter(|c| !c.values.is_empty())
        .collect();
    out.sort_by(|a, b| {
        a.trait_type
            .to_ascii_lowercase()
            .cmp(&b.trait_type.to_ascii_lowercase())
    });
    out
}

pub async fn fetch_collection_traits(rest: &crate::os_router::OsRest, slug: &str) -> Result<OsCollectionTraits> {
    let slug = require_key_slug(slug)?;
    let v = match os_get(rest, &format!("/traits/{slug}")).await {
        Ok(v) => v,
        Err(_) => os_get(rest, &format!("/collections/{slug}/traits")).await?,
    };
    Ok(OsCollectionTraits {
        categories: parse_traits_payload(&v),
        slug,
    })
}

#[derive(Clone, Default)]
struct NftLook {
    tags: Vec<String>,
    rank: Option<u64>,
    rank_of: Option<u64>,
    image: Option<String>,
}

fn look_cache() -> &'static Mutex<HashMap<(String, String, u64), (NftLook, Instant)>> {
    static C: OnceLock<Mutex<HashMap<(String, String, u64), (NftLook, Instant)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn nft_look_cached(rest: &crate::os_router::OsRest, chain: &str, contract: &str, token_id: u64) -> NftLook {
    let ck = (chain.to_string(), contract.to_ascii_lowercase(), token_id);
    let mut stale = None;
    if let Ok(cache) = look_cache().lock() {
        if let Some((look, at)) = cache.get(&ck) {
            if at.elapsed() < Duration::from_secs(10 * 60) {
                return look.clone();
            }
            stale = Some(look.clone());
        }
    }
    match nft_look(rest, chain, contract, token_id).await {
        Some(look) => {
            if let Ok(mut cache) = look_cache().lock() {
                cache.insert(ck, (look.clone(), Instant::now()));
                if cache.len() > 4000 {
                    cache.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(10 * 60));
                }
            }
            look
        }
        None => stale.unwrap_or_default(),
    }
}

async fn nft_look(rest: &crate::os_router::OsRest, chain: &str, contract: &str, token_id: u64) -> Option<NftLook> {
    let path = format!("/chain/{chain}/contract/{contract}/nfts/{token_id}");
    let v = os_get(rest, &path).await.ok()?;
    let attrs = v
        .pointer("/nft/traits")
        .or_else(|| v.pointer("/nft/attributes"))
        .or_else(|| v.get("traits"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let mut rank = v.pointer("/nft/rarity/rank").and_then(|x| x.as_u64());
    let rank_of = v
        .pointer("/nft/rarity/max_rank")
        .or_else(|| v.pointer("/nft/rarity/tokens_scored"))
        .and_then(|x| x.as_u64());
    // Unscored / single-token OpenRarity often comes back as rank=1.
    // That is not a collection rank — drop it so the book does not show #1 on every Epic.
    if rank == Some(1) && rank_of.unwrap_or(1) <= 1 {
        rank = None;
    }
    let image = v
        .pointer("/nft/display_image_url")
        .or_else(|| v.pointer("/nft/image_url"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    Some(NftLook {
        tags: tags_from_attrs(&attrs),
        rank,
        rank_of,
        image,
    })
}

pub async fn fetch_collection_listings(
    rest: &crate::os_router::OsRest,
    slug: &str,
    classify: bool,
) -> Result<OsListingsReport> {
    let slug = slug.trim().trim_end_matches('/');
    if slug.is_empty() {
        bail!("OpenSea collection slug required");
    }

    let stats = os_get(rest, &format!("/collections/{slug}/stats"))
        .await
        .ok();
    let floor_eth = stats
        .as_ref()
        .and_then(|s| s.pointer("/total/floor_price"))
        .and_then(|v| v.as_f64());

    // Row-capped full-book pagination: the cap keeps one call bounded;
    // only feed exhaustion is the complete book (see paginate_rows_until).
    let fetcher = |path: String| async move { os_get(rest, &path).await };
    let (listings, exhausted) = match paginate_rows_until(fetcher, slug, 1200).await {
        Ok(v) => v,
        Err(e) => return Err(e),
    };

    let mut rows = Vec::new();
    let mut seen_ids = HashSet::new();
    for listing in &listings {
        let Some(tid) = listing_token_id(listing) else {
            continue;
        };
        if !seen_ids.insert(tid) {
            continue; // keep cheapest (list is roughly price-sorted)
        }
        let (eth, wei) = parse_price_eth(listing);
        let hash = listing
            .get("order_hash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let protocol = listing
            .get("protocol_address")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let chain = listing
            .get("chain")
            .and_then(|v| v.as_str())
            .unwrap_or("robinhood")
            .to_string();
        let contract = listing
            .pointer("/protocol_data/parameters/offer/0/token")
            .or_else(|| listing.pointer("/asset/contract"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        rows.push(OsListingRow {
            token_id: tid,
            price_eth: eth,
            price_wei: wei.to_string(),
            order_hash: hash,
            protocol,
            chain,
            contract,
            tags: Vec::new(),
            is_leg: false,
            rarity_rank: None,
            rarity_of: None,
            image_url: listing_image_url(listing),
            created_at: listing_created_at(listing),
        });
    }
    rows.sort_by(|a, b| {
        a.price_eth
            .partial_cmp(&b.price_eth)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if classify {
        classify_rows(rest, &mut rows, 40).await;
    }
    let listed = rows.len() as u64;
    let legs: Vec<OsListingRow> = rows.iter().filter(|r| r.is_leg).cloned().collect();
    Ok(OsListingsReport {
        slug: slug.to_string(),
        floor_eth,
        listings: rows,
        legs,
        listed,
        listed_exact: exhausted,
        // The row cap makes this a partial book exactly like a /best
        // window: the UI must merge, not replace.
        partial: !exhausted,
    })
}

fn listing_created_at(listing: &serde_json::Value) -> Option<i64> {
    listing
        .get("order_created_at")
        .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|n| n as i64)))
        .or_else(|| {
            listing
                .get("order_created_at")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
        })
}

fn require_key_slug(slug: &str) -> Result<String> {
    let slug = slug.trim().trim_end_matches('/').to_string();
    if slug.is_empty() {
        bail!("OpenSea collection slug required");
    }
    Ok(slug)
}

fn floor_cache() -> &'static Mutex<HashMap<String, (f64, Instant)>> {
    static C: OnceLock<Mutex<HashMap<String, (f64, Instant)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn floor_eth_cached(rest: &crate::os_router::OsRest, slug: &str) -> Option<f64> {
    if let Ok(c) = floor_cache().lock() {
        if let Some((f, at)) = c.get(slug) {
            // 60s: the floor barely moves, and a stats call per live tick was
            // a third of the steady request volume against the API key.
            if at.elapsed() < Duration::from_secs(60) {
                return Some(*f);
            }
        }
    }
    let stats = os_get(rest, &format!("/collections/{slug}/stats"))
        .await
        .ok()?;
    let floor = stats
        .pointer("/total/floor_price")
        .and_then(|v| v.as_f64())?;
    if let Ok(mut c) = floor_cache().lock() {
        c.insert(slug.to_string(), (floor, Instant::now()));
    }
    Some(floor)
}

fn parse_listing_row(listing: &serde_json::Value) -> Option<OsListingRow> {
    let tid = listing_token_id(listing)?;
    let (eth, wei) = parse_price_eth(listing);
    let hash = listing
        .get("order_hash")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let protocol = listing
        .get("protocol_address")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let chain = listing
        .get("chain")
        .and_then(|v| v.as_str())
        .unwrap_or("robinhood")
        .to_string();
    let contract = listing
        .pointer("/protocol_data/parameters/offer/0/token")
        .or_else(|| listing.pointer("/asset/contract"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let image_url = listing_image_url(listing);
    Some(OsListingRow {
        token_id: tid,
        price_eth: eth,
        price_wei: wei.to_string(),
        order_hash: hash,
        protocol,
        chain,
        contract,
        tags: Vec::new(),
        is_leg: false,
        rarity_rank: None,
        rarity_of: None,
        image_url,
        created_at: listing_created_at(listing),
    })
}

fn listing_image_url(listing: &serde_json::Value) -> Option<String> {
    const PATHS: &[&str] = &[
        "/asset/display_image_url",
        "/asset/image_url",
        "/nft/display_image_url",
        "/nft/image_url",
        "/display_image_url",
        "/image_url",
    ];
    for p in PATHS {
        if let Some(s) = listing
            .pointer(p)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

fn merge_listing_row(rows: &mut Vec<OsListingRow>, seen: &mut HashSet<u64>, row: OsListingRow) {
    if seen.insert(row.token_id) {
        rows.push(row);
        return;
    }
    if let Some(exist) = rows.iter_mut().find(|r| r.token_id == row.token_id) {
        if row.price_eth < exist.price_eth {
            let tags = exist.tags.clone();
            let is_leg = exist.is_leg;
            let rank = exist.rarity_rank;
            let rank_of = exist.rarity_of;
            let image = exist.image_url.clone();
            *exist = row;
            if exist.tags.is_empty() {
                exist.tags = tags;
                exist.is_leg = is_leg;
                exist.rarity_rank = rank;
                exist.rarity_of = rank_of;
                exist.image_url = exist.image_url.take().or(image);
            }
        } else if exist.tags.is_empty() && !row.tags.is_empty() {
            exist.tags = row.tags;
            exist.is_leg = row.is_leg;
            exist.rarity_rank = row.rarity_rank.or(exist.rarity_rank);
            exist.rarity_of = row.rarity_of.or(exist.rarity_of);
            exist.image_url = exist.image_url.take().or(row.image_url);
        }
    }
}

fn cached_look(chain: &str, contract: &str, token_id: u64) -> Option<NftLook> {
    let ck = (chain.to_string(), contract.to_ascii_lowercase(), token_id);
    look_cache().lock().ok().and_then(|c| {
        c.get(&ck)
            .and_then(|(l, at)| (at.elapsed() < Duration::from_secs(10 * 60)).then(|| l.clone()))
    })
}

async fn classify_rows(rest: &crate::os_router::OsRest, rows: &mut [OsListingRow], classify_new: u32) {
    if classify_new == 0 {
        for row in rows.iter_mut() {
            if row.contract.is_empty() {
                continue;
            }
            if let Some(look) = cached_look(&row.chain, &row.contract, row.token_id) {
                apply_nft_look(row, look);
            }
        }
        return;
    }
    let mut need = Vec::new();
    for (i, row) in rows.iter_mut().enumerate() {
        if row.contract.is_empty() {
            continue;
        }
        if let Some(look) = cached_look(&row.chain, &row.contract, row.token_id) {
            apply_nft_look(row, look);
            continue;
        }
        if need.len() < classify_new as usize {
            need.push(i);
        }
    }
    if need.is_empty() {
        return;
    }
    let rest_for_tasks = rest.clone();
    // Cap concurrent NFT lookups: an uncapped JoinSet fired 24 simultaneous
    // requests at OpenSea on every fresh scan, which is exactly how a 429
    // storm starts.
    let limiter = Arc::new(tokio::sync::Semaphore::new(6));
    let mut set = tokio::task::JoinSet::new();
    for i in need {
        let rest_for_tasks = rest_for_tasks.clone();
        let chain = rows[i].chain.clone();
        let contract = rows[i].contract.clone();
        let tid = rows[i].token_id;
        let limiter = limiter.clone();
        set.spawn(async move {
            let _permit = limiter.acquire_owned().await;
            let look = nft_look_cached(&rest_for_tasks, &chain, &contract, tid).await;
            (i, look)
        });
    }
    while let Some(joined) = set.join_next().await {
        if let Ok((i, look)) = joined {
            if let Some(row) = rows.get_mut(i) {
                apply_nft_look(row, look);
            }
        }
    }
}

fn apply_nft_look(row: &mut OsListingRow, look: NftLook) {
    if !look.tags.is_empty() {
        row.tags = look.tags;
    }
    row.rarity_rank = look.rank.or(row.rarity_rank);
    row.rarity_of = look.rank_of.or(row.rarity_of);
    row.image_url = look.image.or(row.image_url.take());
    row.is_leg = row.rarity_rank.is_some_and(|r| r <= 15);
}

fn stamp_filter_tags(row: &mut OsListingRow, combo: &[OsTraitFilter]) {
    if !row.tags.is_empty() || combo.is_empty() {
        return;
    }
    row.tags = combo
        .iter()
        .map(|f| {
            format!(
                "{}={}",
                f.trait_type.trim().to_ascii_lowercase(),
                f.value.trim()
            )
        })
        .collect();
}

const LISTING_PAGE: u32 = 200;
const DEEP_PAGES: u32 = 4;
/// Hard wall-clock budget for one poll's page fetches. The caller holds a net
/// slot for the whole poll; without a deadline a trait-filtered deep scan (up
/// to 4 combos × several pages × 10 s timeout each) could pin a slot for
/// minutes and starve every other command.
const POLL_PAGE_BUDGET: Duration = Duration::from_secs(20);

/// Outcome of a page sequence: rows fetched so far, whether it ended early
/// (deadline or a page error), and the error that stopped it.
struct PagesOutcome {
    rows: Vec<serde_json::Value>,
    truncated: bool,
    err: Option<anyhow::Error>,
}

async fn fetch_listing_pages(
    rest: &crate::os_router::OsRest,
    slug: &str,
    kind: &str,
    combo: &[OsTraitFilter],
    max_pages: u32,
    deadline: Instant,
) -> PagesOutcome {
    // Thin HTTP wrapper: the cursor/budget semantics live in the generic
    // core so they are unit-testable without a live API.
    paginate_listing_pages(
        move |path: String| async move { os_get(rest, &path).await },
        slug,
        kind,
        combo,
        max_pages,
        deadline,
    )
    .await
}

/// Listing pagination core, generic over the page fetcher.
///
/// Truncation rules — `truncated` MUST be true whenever the full listing
/// set was NOT reached:
/// * deadline hit or a page errored → truncated (keep pages fetched);
/// * the page budget ran out with a `next` cursor still in hand →
///   truncated (a capped deep scan is not the complete book);
/// * only an empty batch or an exhausted cursor means the full set.
async fn paginate_listing_pages<Fetch, Fut>(
    fetch: Fetch,
    slug: &str,
    kind: &str,
    combo: &[OsTraitFilter],
    max_pages: u32,
    deadline: Instant,
) -> PagesOutcome
where
    Fetch: Fn(String) -> Fut,
    Fut: Future<Output = Result<serde_json::Value, anyhow::Error>>,
{
    let mut out = Vec::new();
    let mut next: Option<String> = None;
    for _ in 0..max_pages.max(1) {
        if Instant::now() >= deadline {
            return PagesOutcome {
                rows: out,
                truncated: true,
                err: None,
            };
        }
        let q = traits_query(combo);
        let nxt = next
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|n| format!("&next={}", urlencoding_lite(n)))
            .unwrap_or_default();
        let path = format!("/listings/collection/{slug}/{kind}?limit={LISTING_PAGE}{q}{nxt}");
        let page = match fetch(path).await {
            Ok(p) => p,
            // Keep the pages already fetched: a partial book beats no book,
            // and the caller marks the report partial so the UI merges
            // instead of wiping rows the scan did not reach.
            Err(e) => {
                return PagesOutcome {
                    rows: out,
                    truncated: true,
                    err: Some(e),
                };
            }
        };
        let batch = page
            .get("listings")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if batch.is_empty() {
            // The feed ran dry: the cursor we still hold is spent, and the
            // listing set IS complete. Do not let the stale cursor turn
            // into a phantom truncation below.
            next = None;
            break;
        }
        out.extend(batch);
        next = page
            .get("next")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if next.is_none() {
            break;
        }
    }
    // Exiting the loop with a live cursor means the page budget ran out
    // before the feed did: capped ≠ complete.
    let truncated = next.is_some();
    PagesOutcome {
        rows: out,
        truncated,
        err: None,
    }
}

/// Row-capped full-book pagination (`/all`): pages until the feed runs
/// dry or `max_rows` rows are held. Returns the rows and whether the feed
/// was EXHAUSTED — `false` means the row cap stopped the walk with a live
/// cursor: a partial book whose count is a lower bound, never the exact
/// collection total.
async fn paginate_rows_until<Fetch, Fut>(
    fetch: Fetch,
    slug: &str,
    max_rows: usize,
) -> Result<(Vec<serde_json::Value>, bool), anyhow::Error>
where
    Fetch: Fn(String) -> Fut,
    Fut: Future<Output = Result<serde_json::Value, anyhow::Error>>,
{
    let mut out = Vec::new();
    let mut next: Option<String> = None;
    loop {
        let nxt = next
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|n| format!("&next={}", urlencoding_lite(n)))
            .unwrap_or_default();
        let path = format!("/listings/collection/{slug}/all?limit={LISTING_PAGE}{nxt}");
        let page = fetch(path).await?;
        let batch = page
            .get("listings")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if batch.is_empty() {
            return Ok((out, true)); // feed ran dry: the full set
        }
        out.extend(batch);
        next = page
            .get("next")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if next.is_none() {
            return Ok((out, true)); // no further cursor: the full set
        }
        if out.len() >= max_rows {
            return Ok((out, false)); // row cap: partial, NOT the full set
        }
    }
}

/// Live tick = one `/best` page. Go / periodic deep = paginated `/all` (or
/// `/best` when a trait filter is on, since `/all` has no trait query).
pub async fn poll_collection_listings(
    rest: &crate::os_router::OsRest,
    slug: &str,
    classify_new: u32,
    traits: &[OsTraitFilter],
    deep: bool,
) -> Result<OsListingsReport> {
    let t_start = Instant::now();
    let slug = require_key_slug(slug)?;
    let floor_eth = floor_eth_cached(rest, &slug).await;
    let t_floor = t_start.elapsed();
    let combos = expand_trait_combos(traits, 4);
    // Total page budget stays flat when traits fan out: 4 combos × 2 pages
    // costs the same wall time as one unfiltered deep scan of 4 pages.
    let pages = if deep {
        if combos.is_empty() { DEEP_PAGES } else { 2 }
    } else {
        1
    };
    let deadline = t_start + POLL_PAGE_BUDGET;
    let kind = if deep && combos.is_empty() {
        "all"
    } else {
        "best"
    };
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    let mut truncated = false;
    let mut last_err: Option<anyhow::Error> = None;
    if combos.is_empty() {
        let out = fetch_listing_pages(rest, &slug, kind, &[], pages, deadline).await;
        truncated = out.truncated;
        last_err = out.err;
        for listing in out.rows {
            let Some(row) = parse_listing_row(&listing) else {
                continue;
            };
            merge_listing_row(&mut rows, &mut seen, row);
        }
        // A failed deep scan with nothing to show degrades to one cheap
        // `/best` page — a live partial book instead of a dead feed.
        if rows.is_empty() {
            if let Some(e) = &last_err {
                crate::rlog!("os poll deep failed ({e:#}) — falling back to /best");
            }
            let out = fetch_listing_pages(rest, &slug, "best", &[], 1, deadline).await;
            truncated = truncated || out.truncated;
            last_err = last_err.or(out.err);
            for listing in out.rows {
                let Some(row) = parse_listing_row(&listing) else {
                    continue;
                };
                merge_listing_row(&mut rows, &mut seen, row);
            }
        }
    } else {
        for combo in &combos {
            let out = fetch_listing_pages(rest, &slug, "best", combo, pages, deadline).await;
            truncated = truncated || out.truncated;
            if last_err.is_none() {
                last_err = out.err;
            }
            for listing in out.rows {
                let Some(mut row) = parse_listing_row(&listing) else {
                    continue;
                };
                stamp_filter_tags(&mut row, combo);
                merge_listing_row(&mut rows, &mut seen, row);
            }
        }
    }
    if rows.is_empty() {
        if let Some(e) = last_err {
            return Err(e);
        }
    }
    let t_pages = t_start.elapsed();
    rows.sort_by(|a, b| {
        a.price_eth
            .partial_cmp(&b.price_eth)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    classify_rows(rest, &mut rows, classify_new).await;
    let t_all = t_start.elapsed();
    if t_all > Duration::from_secs(2) {
        crate::rlog!(
            "os poll slow: total {}ms (floor {}ms, pages {}ms, classify {}ms, {} rows, deep={})",
            t_all.as_millis(),
            t_floor.as_millis(),
            (t_pages - t_floor).as_millis(),
            (t_all - t_pages).as_millis(),
            rows.len(),
            deep
        );
    }
    let listed = rows.len() as u64;
    let legs: Vec<OsListingRow> = rows.iter().filter(|r| r.is_leg).cloned().collect();
    // Exact only for an unfiltered deep scan that paged to feed
    // exhaustion: /best windows, trait-fanout scans, deadline stops and
    // page-budget caps are all lower bounds on the collection total.
    let listed_exact = deep && combos.is_empty() && !truncated;
    Ok(OsListingsReport {
        slug,
        floor_eth,
        listings: rows,
        legs,
        listed,
        listed_exact,
        // A truncated deep scan must merge, not replace: the UI would
        // otherwise drop every row past the page the error landed on.
        partial: !deep || truncated,
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsCollectionInfo {
    pub slug: String,
    pub name: String,
    pub image_url: Option<String>,
    pub total_supply: Option<u64>,
    pub royalty_pct: f64,
    pub os_fee_pct: f64,
    pub chain: String,
    pub contract: String,
    pub opensea_url: String,
}

pub async fn fetch_collection_info(rest: &crate::os_router::OsRest, slug: &str) -> Result<OsCollectionInfo> {
    let slug = require_key_slug(slug)?;
    let v = os_get(rest, &format!("/collections/{slug}")).await?;
    let fees = v
        .get("fees")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let mut royalty_pct = 0.0;
    let mut os_fee_pct = 0.0;
    for f in &fees {
        let pct = f.get("fee").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let recip = f.get("recipient").and_then(|x| x.as_str()).unwrap_or("");
        let required = f.get("required").and_then(|x| x.as_bool()).unwrap_or(false);
        if required || recip.to_ascii_lowercase().contains("0000a26b00c1f0df") {
            os_fee_pct += pct;
        } else {
            royalty_pct += pct;
        }
    }
    let contract = v
        .pointer("/contracts/0/address")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let chain = v
        .pointer("/contracts/0/chain")
        .and_then(|x| x.as_str())
        .unwrap_or("robinhood")
        .to_string();
    Ok(OsCollectionInfo {
        name: v
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or(&slug)
            .to_string(),
        image_url: v
            .get("image_url")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        total_supply: v.get("total_supply").and_then(|x| x.as_u64()),
        royalty_pct,
        os_fee_pct,
        chain,
        contract,
        opensea_url: v
            .get("opensea_url")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        slug,
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsSaleRow {
    pub kind: String,
    pub token_id: u64,
    pub name: String,
    pub price_eth: f64,
    pub symbol: String,
    pub buyer: String,
    pub seller: String,
    pub tx: String,
    pub at: i64,
    pub image_url: Option<String>,
    pub chain: String,
    pub rarity_rank: Option<u64>,
    pub rarity_of: Option<u64>,
}

fn json_id(v: &serde_json::Value) -> Option<u64> {
    v.as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| v.as_u64())
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
}

fn event_kind(e: &serde_json::Value) -> String {
    let et = e.get("event_type").and_then(|x| x.as_str()).unwrap_or("");
    let ot = e.get("order_type").and_then(|x| x.as_str()).unwrap_or("");
    match (et, ot) {
        ("sale", _) => sale_via(e).into(),
        ("transfer", _) => "transfer".into(),
        ("cancel", _) | ("order", "cancel" | "cancelled") => "cancel".into(),
        ("order", ot) if ot.contains("offer") || ot.contains("bid") => "offer".into(),
        ("order", ot) if ot.contains("listing") || ot == "item" => "listing".into(),
        ("order", _) => "listing".into(),
        (other, _) if !other.is_empty() => other.to_string(),
        _ => "event".into(),
    }
}

/// Listing take (native gas token) vs accepted bid (wrapped / ERC-20 offer).
/// Same `event_type=sale` on OS.
///
/// `order_type` is authoritative when present. The payment-symbol fallback
/// is chain-aware: the NATIVE gas token buys listings (ETH on most chains,
/// USDG on Robinhood chain); wrapped/ERC-20 payment means an offer was
/// accepted. Never a UI-side guess — the side travels with the event.
fn sale_via(e: &serde_json::Value) -> &'static str {
    let ot = e
        .get("order_type")
        .or_else(|| e.get("orderType"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ot.contains("offer")
        || ot.contains("bid")
        || ot.contains("collection")
        || ot.contains("trait")
        || ot.contains("item_offer")
    {
        return "fill";
    }
    if ot.contains("listing") || ot == "item" || ot.contains("ask") {
        return "buy";
    }
    let sym = e
        .pointer("/payment/symbol")
        .or_else(|| e.pointer("/payment/token/symbol"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    if !sym.is_empty() {
        let chain = e
            .get("chain")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let native = match chain.as_str() {
            "robinhood" | "robinhood_chain" | "4663" => sym == "USDG",
            _ => sym == "ETH",
        };
        if !native {
            return "fill";
        }
    }
    "buy"
}

fn event_nft(e: &serde_json::Value) -> &serde_json::Value {
    if e.get("nft").and_then(|x| x.get("identifier")).is_some() {
        return e.get("nft").unwrap();
    }
    if e.get("asset").and_then(|x| x.get("identifier")).is_some() {
        return e.get("asset").unwrap();
    }
    e
}

fn cached_rarity(chain: &str, contract: &str, token_id: u64) -> (Option<u64>, Option<u64>) {
    let ck = (chain.to_string(), contract.to_ascii_lowercase(), token_id);
    look_cache()
        .lock()
        .ok()
        .and_then(|c| c.get(&ck).map(|(l, _)| (l.rank, l.rank_of)))
        .unwrap_or((None, None))
}

fn parse_activity_event(e: &serde_json::Value) -> Option<OsSaleRow> {
    let nft = event_nft(e);
    let tid = nft
        .get("identifier")
        .and_then(json_id)
        .or_else(|| e.pointer("/nft/identifier").and_then(json_id))?;
    let pay = e.get("payment").cloned().unwrap_or(serde_json::Value::Null);
    let raw = pay.get("quantity").and_then(|x| x.as_str()).unwrap_or("0");
    let dec = pay.get("decimals").and_then(|x| x.as_u64()).unwrap_or(18) as i32;
    let wei = raw.parse::<U256>().unwrap_or(U256::ZERO);
    let scale = U256::from(10u64).pow(U256::from(dec.max(0) as u64));
    let eth = if scale.is_zero() {
        0.0
    } else {
        let whole = (wei / scale).to::<u128>() as f64;
        let frac = (wei % scale).to::<u128>() as f64 / 10f64.powi(dec);
        whole + frac
    };
    let at = e
        .get("event_timestamp")
        .and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|n| n as i64)))
        .or_else(|| e.get("start_date").and_then(|x| x.as_i64()))
        .unwrap_or(0);
    let chain = e
        .get("chain")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let contract = nft.get("contract").and_then(|x| x.as_str()).unwrap_or("");
    let (rarity_rank, rarity_of) = cached_rarity(&chain, contract, tid);
    let maker = e.get("maker").and_then(|x| x.as_str()).unwrap_or("");
    Some(OsSaleRow {
        kind: event_kind(e),
        token_id: tid,
        name: nft
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        price_eth: eth,
        symbol: pay
            .get("symbol")
            .and_then(|x| x.as_str())
            .unwrap_or("ETH")
            .to_string(),
        buyer: e
            .get("buyer")
            .and_then(|x| x.as_str())
            .or(if maker.is_empty() { None } else { Some(maker) })
            .unwrap_or("")
            .to_string(),
        seller: e
            .get("seller")
            .and_then(|x| x.as_str())
            .or_else(|| e.get("taker").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string(),
        tx: e
            .get("transaction")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        at,
        image_url: nft
            .get("display_image_url")
            .or_else(|| nft.get("image_url"))
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        chain,
        rarity_rank,
        rarity_of,
    })
}

fn collect_events(v: serde_json::Value) -> Vec<serde_json::Value> {
    v.get("asset_events")
        .or_else(|| v.get("events"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default()
}

pub async fn fetch_collection_sales(rest: &crate::os_router::OsRest, slug: &str) -> Result<Vec<OsSaleRow>> {
    let slug = require_key_slug(slug)?;
    let path_sales = format!("/events/collection/{slug}?event_type=sale&limit=30");
    let path_offers = format!("/events/collection/{slug}?event_type=offer&limit=30");
    let (sales, offers) = tokio::join!(os_get(rest, &path_sales), os_get(rest, &path_offers));
    let mut raw = Vec::new();
    if let Ok(v) = sales {
        raw.extend(collect_events(v));
    }
    if let Ok(v) = offers {
        raw.extend(collect_events(v));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for e in raw {
        let Some(row) = parse_activity_event(&e) else {
            continue;
        };
        if row.kind != "buy" && row.kind != "fill" && row.kind != "sale" && row.kind != "offer" {
            continue;
        }
        let key = format!("{}:{}:{}:{}", row.kind, row.token_id, row.at, row.tx);
        if !seen.insert(key) {
            continue;
        }
        out.push(row);
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.at));
    out.truncate(60);
    Ok(out)
}

/// One listing event for the chart's live feed / floor backfill.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsListingEventRow {
    pub token_id: u64,
    pub price_eth: f64,
    pub at: i64,
    pub image_url: Option<String>,
}

/// Bootstrap payload for the chart terminal: recent sales + listings in a
/// lookback window. Sales feed the scatter markers and volume; listing prices
/// seed a floor approximation for buckets the live sampler has not seen.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsChartEventsReport {
    pub slug: String,
    pub sales: Vec<OsSaleRow>,
    pub listings: Vec<OsListingEventRow>,
    /// Standing offers found in the window (backfill only; the bootstrap
    /// terminal chart does not poll the offer stream). Feeds the offer
    /// history pane the same way sales feed the chart.
    ///
    /// BEST-EFFORT, not a completeness claim: `complete` gates on this
    /// stream's exhaustion, but the sync daemon's coverage buckets count
    /// market_events regardless of type — a window whose sales/listings
    /// landed can stop looking like a gap while offers were budget-limited.
    /// There is no per-stream offers cursor to re-trigger that fetch.
    /// Token-less collection offers are dropped by the parser's token
    /// requirement (a separate collection-offer row model would be needed).
    pub offers: Vec<OsSaleRow>,
    /// Lookback start actually used (unix seconds).
    pub after: i64,
    /// True when EVERY paged stream (sales, listings, offers) ran dry
    /// inside the requested window without hitting its page/event budget.
    /// A complete report with zero events in a gap PROVES the gap was
    /// quiet — the sync daemon marks it covered instead of retrying
    /// forever. False = budget-limited on at least one stream: there may
    /// be more events unseen. Never derive this from one stream's parsed
    /// rows: a sales-side boundary hit says nothing about the others.
    pub complete: bool,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Bounded backward pagination over `/events/collection` with an explicit
/// page budget — the bootstrap and the market backfill walk history in
/// bounded chunks, never unbounded exports.
///
/// Returns `(events, exhausted)`: `exhausted = true` when the feed ran dry
/// inside the window (empty page or no further `next` cursor) — the caller
/// can distinguish "we saw everything" from "the page budget ran out".
async fn fetch_events_pages_bounded(
    rest: &crate::os_router::OsRest,
    slug: &str,
    event_type: &str,
    after: i64,
    before: Option<i64>,
    max_events: usize,
    max_pages: usize,
) -> Result<(Vec<serde_json::Value>, bool)> {
    let mut out = Vec::new();
    let mut next: Option<String> = None;
    let before_q = before.map(|b| format!("&before={b}")).unwrap_or_default();
    let mut exhausted = false;
    // Bounded pages: the bootstrap is best-effort history, not an export.
    for _ in 0..max_pages {
        let nxt = next
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|n| format!("&next={}", urlencoding_lite(n)))
            .unwrap_or_default();
        let path = format!(
            "/events/collection/{slug}?event_type={event_type}&after={after}{before_q}&limit=100{nxt}"
        );
        let page = os_get(rest, &path).await?;
        let batch = collect_events(page.clone());
        if batch.is_empty() {
            exhausted = true; // nothing in the window (or past this depth)
            break;
        }
        out.extend(batch);
        next = page
            .get("next")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match next {
            None => {
                exhausted = true; // feed ran dry inside the window
                break;
            }
            Some(_) if out.len() >= max_events => break, // budget — incomplete
            Some(_) => {}
        }
    }
    Ok((out, exhausted))
}

pub async fn fetch_collection_chart_events(
    rest: &crate::os_router::OsRest,
    slug: &str,
    after: i64,
) -> Result<OsChartEventsReport> {
    let slug = require_key_slug(slug)?;
    let now = unix_now();
    let lookback = 24 * 3600;
    let after = if after <= 0 || now.saturating_sub(after) > lookback {
        now - lookback
    } else {
        after
    };

    let (sales_raw, listings_raw) = tokio::join!(
        fetch_events_pages_bounded(rest, &slug, "sale", after, None, 400, 5),
        fetch_events_pages_bounded(rest, &slug, "listing", after, None, 200, 5),
    );

    let mut sales = Vec::new();
    let mut seen = HashSet::new();
    if let Ok((ref raw, _)) = sales_raw {
        for e in raw {
            let Some(row) = parse_activity_event(e) else {
                continue;
            };
            if row.kind != "buy" && row.kind != "fill" && row.kind != "sale" {
                continue;
            }
            let key = format!("{}:{}:{}:{}", row.kind, row.token_id, row.at, row.tx);
            if !seen.insert(key) {
                continue;
            }
            sales.push(row);
        }
    }
    sales.sort_by_key(|b| std::cmp::Reverse(b.at));
    sales.truncate(400);

    let mut listings = Vec::new();
    if let Ok((ref raw, _)) = listings_raw {
        for e in raw.iter() {
            let Some(row) = parse_activity_event(e) else {
                continue;
            };
            if row.kind != "listing" {
                continue;
            }
            listings.push(OsListingEventRow {
                token_id: row.token_id,
                price_eth: row.price_eth,
                at: row.at,
                image_url: row.image_url.clone(),
            });
        }
    }
    listings.sort_by_key(|b| std::cmp::Reverse(b.at));
    listings.truncate(200);

    // Propagate the harder error (e.g. rate gate) only when both failed and
    // we have nothing to show at all.
    if sales.is_empty() && listings.is_empty() {
        if let Err(e) = &listings_raw {
            return Err(anyhow::anyhow!("{e:#}"));
        }
    }
    // Complete only when EVERY stream ran dry inside the window. The old
    // `|| sales.min() <= after` shortcut let a sales-side boundary hit
    // claim completeness while listings had stopped on their budget —
    // verified-empty marking must never trust a partial sibling stream.
    let complete = matches!(&sales_raw, Ok((_, true)))
        && matches!(&listings_raw, Ok((_, true)));
    Ok(OsChartEventsReport {
        slug,
        sales,
        listings,
        offers: Vec::new(),
        after,
        complete,
    })
}

/// Gap-fill / initial backfill fetch: same shape as
/// [`fetch_collection_chart_events`] but with a 7-day lookback clamp and a
/// bigger bounded page budget, so the market sync daemon can chew through
/// older windows gradually without ever hammering the API.
///
/// The offers stream here is best-effort history repair: it participates
/// in `complete`, but the daemon's coverage buckets are type-agnostic, so
/// a window repaired for sales/listings can stop being a gap even when
/// offers hit their budget — nothing re-triggers the offers-only fetch
/// afterwards (a per-stream cursor would; it does not exist yet).
pub async fn fetch_collection_events_backfill(
    rest: &crate::os_router::OsRest,
    slug: &str,
    after: i64,
    before: Option<i64>,
) -> Result<OsChartEventsReport> {
    let slug = require_key_slug(slug)?;
    let now = unix_now();
    let lookback = 7 * 24 * 3600;
    let after = if after <= 0 || now.saturating_sub(after) > lookback {
        now - lookback
    } else {
        after
    };
    // Targeted window (P1-5): with `before` set, only the historical
    // interval [after, before) is paginated — never from an old gap all the
    // way to now.
    let before = before.filter(|b| *b > after);

    let (sales_raw, listings_raw, offers_raw) = tokio::join!(
        fetch_events_pages_bounded(rest, &slug, "sale", after, before, 1500, 10),
        fetch_events_pages_bounded(rest, &slug, "listing", after, before, 800, 6),
        // Offers complete the market tape: without them a "verified-empty"
        // gap would still be missing offer history forever (the live feed
        // only covers the window it witnessed). Smaller budget — offers
        // are numerous on active collections and matter less than sales.
        fetch_events_pages_bounded(rest, &slug, "offer", after, before, 600, 5),
    );

    let mut sales = Vec::new();
    let mut seen = HashSet::new();
    if let Ok((ref raw, _)) = sales_raw {
        for e in raw {
            let Some(row) = parse_activity_event(e) else {
                continue;
            };
            if row.kind != "buy" && row.kind != "fill" && row.kind != "sale" {
                continue;
            }
            let key = format!("{}:{}:{}:{}", row.kind, row.token_id, row.at, row.tx);
            if !seen.insert(key) {
                continue;
            }
            sales.push(row);
        }
    }
    sales.sort_by_key(|b| std::cmp::Reverse(b.at));
    sales.truncate(1500);

    let mut listings = Vec::new();
    if let Ok((ref raw, _)) = listings_raw {
        for e in raw.iter() {
            let Some(row) = parse_activity_event(e) else {
                continue;
            };
            if row.kind != "listing" {
                continue;
            }
            listings.push(OsListingEventRow {
                token_id: row.token_id,
                price_eth: row.price_eth,
                at: row.at,
                image_url: row.image_url.clone(),
            });
        }
    }
    listings.sort_by_key(|b| std::cmp::Reverse(b.at));
    listings.truncate(800);

    // Offers: same row model as sales (token-less collection offers are
    // dropped by the parser's token requirement, like every other feed).
    let mut offers = Vec::new();
    if let Ok((ref raw, _)) = offers_raw {
        for e in raw.iter() {
            let Some(row) = parse_activity_event(e) else {
                continue;
            };
            if row.kind != "offer" {
                continue;
            }
            offers.push(row);
        }
    }
    offers.sort_by_key(|b| std::cmp::Reverse(b.at));
    offers.truncate(600);

    if sales.is_empty() && listings.is_empty() {
        if let Err(e) = &listings_raw {
            return Err(anyhow::anyhow!("{e:#}"));
        }
    }
    // The window is completely paged only when EVERY stream ran dry inside
    // it — a budget stop on any one of them keeps it honestly incomplete
    // (there may be more events unseen). Never shortcut this from parsed
    // sales rows: reaching the `after` boundary on one stream says nothing
    // about the others.
    let complete = matches!(&sales_raw, Ok((_, true)))
        && matches!(&listings_raw, Ok((_, true)))
        && matches!(&offers_raw, Ok((_, true)));
    Ok(OsChartEventsReport {
        slug,
        sales,
        listings,
        offers,
        after,
        complete,
    })
}

/// One cheap page of the cheapest listings (`/best`) — enough to build the
/// ask side of the market depth profile near the floor without touching the
/// execution book poll.
pub async fn fetch_collection_ask_depth(rest: &crate::os_router::OsRest, slug: &str) -> Result<Vec<OsListingRow>> {
    let slug = require_key_slug(slug)?;
    let path = format!("/listings/collection/{slug}/best?limit=100");
    let page = os_get(rest, &path).await?;
    let listings = page
        .get("listings")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut rows = Vec::new();
    for l in listings {
        if let Some(row) = parse_listing_row(&l) {
            rows.push(row);
        }
    }
    Ok(rows)
}

// ===== Collection dashboard: stats + authoritative floor history ============
//
// Additive read-only market data for the OS Buy terminal header and chart.
// Two separate caches with different TTLs: stats are cheap and slow-moving
// (45 s), floor history is heavier (90 s). Neither ever sits on the ~2 s
// listings poll — the UI asks for a dashboard refresh on its own cadence.

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OsFloorPoint {
    /// Unix seconds.
    pub at: i64,
    pub price: f64,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OsCollectionDashboard {
    pub slug: String,
    pub floor_price: Option<f64>,
    pub floor_symbol: Option<String>,
    pub change_1h_pct: Option<f64>,
    pub change_24h_pct: Option<f64>,
    pub volume_24h: Option<f64>,
    pub volume_symbol: Option<String>,
    pub sales_24h: Option<u64>,
    pub holders: Option<u64>,
    pub listed: Option<u64>,
    pub listed_pct: Option<f64>,
    pub floor_history: Vec<OsFloorPoint>,
}

/// What `/collections/{slug}/stats` contributes to the dashboard.
#[derive(Debug, Default, Clone)]
struct OsStatsTotals {
    floor_price: Option<f64>,
    floor_symbol: Option<String>,
    volume_24h: Option<f64>,
    volume_symbol: Option<String>,
    holders: Option<u64>,
    sales_24h: Option<u64>,
}

/// `/collections/{slug}/stats` — current contract keys the periodic values off
/// `intervals` (`interval: "one_day"` → `volume`, `sales`) and names the
/// currency fields `floor_price_symbol` / `volume_symbol`; older revs used
/// `total.24h_*` and `*_payment_symbol`. All variants are accepted — a stats
/// miss must degrade to "—", never to a wrong number. Deprecated
/// `*_change` percentages are deliberately ignored (computed from real floor
/// history instead, see `pct_change`).
fn parse_stats_payload(v: &serde_json::Value) -> OsStatsTotals {
    let total = v.get("total").cloned().unwrap_or(serde_json::Value::Null);
    let num = |k: &str| total.get(k).and_then(|x| x.as_f64());
    let uint = |k: &str| {
        total.get(k).and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
    };
    let sym = |total: &serde_json::Value, k: &str| {
        total
            .get(k)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    // 24h volume/sales: `intervals` is authoritative when present. It arrives
    // either as an array tagged with `interval` or as an object keyed by it.
    let intervals = v
        .get("intervals")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let one_day: Option<serde_json::Value> = intervals
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|r| r.get("interval").and_then(|x| x.as_str()) == Some("one_day"))
                .cloned()
        })
        .or_else(|| intervals.get("one_day").cloned());
    // Currency: `floor_price_symbol`/`volume_symbol` (current contract),
    // then the `*_payment_symbol` and nested-currency shapes seen on revs.
    let floor_symbol = sym(&total, "floor_price_symbol")
        .or_else(|| sym(&total, "floor_payment_symbol"))
        .or_else(|| {
            total
                .pointer("/floor_price_currency/symbol")
                .and_then(|x| x.as_str())
                .map(str::to_string)
        });
    // The volume SYMBOL must come from the same object as the volume VALUE:
    // intervals carry their own `volume_symbol`, and mixing currencies
    // between `total` and `intervals.one_day` mislabels the 24h metric.
    let interval_sym = |k: &str| one_day.as_ref().and_then(|d| sym(d, k));
    let volume_symbol = interval_sym("volume_symbol")
        .or_else(|| interval_sym("volume_payment_symbol"))
        .or_else(|| sym(&total, "volume_symbol"))
        .or_else(|| sym(&total, "volume_payment_symbol"))
        .or_else(|| {
            total
                .pointer("/volume_currency/symbol")
                .and_then(|x| x.as_str())
                .map(str::to_string)
        });
    let interval_num = |k: &str| {
        one_day
            .as_ref()
            .and_then(|d| d.get(k))
            .and_then(|x| x.as_f64())
    };
    let interval_sales = || {
        one_day.as_ref().and_then(|d| {
            d.get("sales").and_then(|x| {
                x.as_u64()
                    .or_else(|| x.as_f64().map(|f| f.round() as u64))
                    .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
            })
        })
    };
    OsStatsTotals {
        floor_price: num("floor_price"),
        floor_symbol,
        volume_24h: interval_num("volume").or_else(|| num("24h_volume")),
        volume_symbol,
        holders: uint("num_owners"),
        sales_24h: interval_sales().or_else(|| uint("24h_sales")),
    }
}

/// `/collections/{slug}/floor_prices` — the shape differs between API revs, so
/// the parser accepts any top-level array of points (or an array nested under
/// the usual keys) and reads time/price from the common field names.
fn parse_floor_history_payload(v: &serde_json::Value, max_points: usize) -> Vec<OsFloorPoint> {
    let arr: Vec<serde_json::Value> = v
        .as_array()
        .cloned()
        .or_else(|| {
            ["floor_prices", "points", "data", "history", "results"]
                .iter()
                .find_map(|k| v.get(*k).and_then(|x| x.as_array()).cloned())
        })
        .unwrap_or_default();
    let mut out = Vec::with_capacity(arr.len());
    for p in arr {
        // Time comes as unix seconds — int OR float (`"time": 1790188813.6`
        // is the live contract), numeric strings and ISO strings also appear.
        let at = ["timestamp", "time", "at", "created_at", "event_timestamp"]
            .iter()
            .find_map(|k| p.get(*k))
            .and_then(|x| {
                x.as_i64()
                    .or_else(|| x.as_u64().map(|n| n as i64))
                    .or_else(|| x.as_f64().map(|n| n as i64))
                    .or_else(|| {
                        x.as_str()
                            .and_then(|s| s.parse::<f64>().ok())
                            .map(|n| n as i64)
                    })
            });
        // Some revs use ISO strings for time; parse to unix via the same lenient
        // helper used elsewhere in the crate when available.
        let at = match at {
            Some(a) if a > 0 => Some(a),
            _ => p
                .get("timestamp")
                .or_else(|| p.get("time"))
                .or_else(|| p.get("at"))
                .and_then(|x| x.as_str())
                .and_then(parse_iso_to_unix),
        };
        // `token_unit` is the live contract; the others cover older revs.
        let price = ["token_unit", "floor_price", "price", "value", "floor"]
            .iter()
            .find_map(|k| p.get(*k))
            .and_then(|x| {
                x.as_f64()
                    .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
            });
        match (at, price) {
            (Some(a), Some(pr)) if a > 0 && pr > 0.0 => out.push(OsFloorPoint { at: a, price: pr }),
            _ => continue,
        }
    }
    out.sort_by_key(|p| p.at);
    if out.len() > max_points {
        out.drain(0..out.len() - max_points);
    }
    out
}

/// Lenient ISO-8601 → unix seconds. Only the shapes OpenSea emits are
/// handled; anything else is simply not a point we can plot.
fn parse_iso_to_unix(s: &str) -> Option<i64> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let mo: i64 = s.get(5..7)?.parse().ok()?;
    let d: i64 = s.get(8..10)?.parse().ok()?;
    let h: i64 = s.get(11..13)?.parse().ok()?;
    let mi: i64 = s.get(14..16)?.parse().ok()?;
    let se: i64 = s.get(17..19)?.parse().ok()?;
    // Days since epoch via civil-from-days (Howard Hinnant's algorithm).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3_600 + mi * 60 + se)
}

/// Percent change of the series over `period_secs`, measured from the point
/// closest to (now - period) — not the first point the array happens to start
/// with. `None` when the baseline is unusable (<= 0, empty, or no point near
/// the requested edge), so the UI can render an honest "—" instead of a fake 0.
fn pct_change(points: &[OsFloorPoint], now: i64, period_secs: i64) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let target = now - period_secs;
    // Points are sorted ascending; find the one with min |t - target|.
    let mut best: Option<(&OsFloorPoint, i64)> = None; // (point, |dt|)
    for p in points {
        let dt = (p.at - target).abs();
        match best {
            Some((_, bd)) if dt >= bd => {}
            _ => best = Some((p, dt)),
        }
    }
    let (base_point, dt) = best?;
    // The baseline must actually sit near the period edge (±25 % slack) — a
    // series that never reaches back that far has no honest answer.
    if dt > (period_secs / 4).max(1) {
        return None;
    }
    if !base_point.price.is_finite() || base_point.price <= 0.0 {
        return None;
    }
    let latest = points[points.len() - 1].price;
    if !latest.is_finite() || latest <= 0.0 {
        return None;
    }
    Some((latest - base_point.price) / base_point.price * 100.0)
}

fn dashboard_stats_cache() -> &'static Mutex<HashMap<String, (OsCollectionDashboard, Instant)>> {
    static C: OnceLock<Mutex<HashMap<String, (OsCollectionDashboard, Instant)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Floor history cache keyed by `slug|timeframe` — several timeframes of the
/// same collection stay cached side by side, so flipping 1d → 5m → 1d does
/// not evict and re-fetch each leg.
fn dashboard_floor_cache() -> &'static Mutex<HashMap<String, (Vec<OsFloorPoint>, Instant)>> {
    static C: OnceLock<Mutex<HashMap<String, (Vec<OsFloorPoint>, Instant)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

const DASHBOARD_STATS_TTL: Duration = Duration::from_secs(45);
const DASHBOARD_FLOOR_TTL: Duration = Duration::from_secs(90);
/// How long an expired floor-history entry may still be served as stale data
/// when OpenSea is failing. Bounded so a long outage cannot resurrect
/// hours-old prices, and doubles as the cache's self-clean horizon.
const DASHBOARD_FLOOR_STALE_MAX: Duration = Duration::from_secs(30 * 60);
const DASHBOARD_MAX_FLOOR_POINTS: usize = 1500;
/// Header metrics (1H/24H change) always read from a one-day series — they
/// must NOT depend on the chart timeframe (a 1m chart used to starve 24H).
const DASHBOARD_METRICS_TIMEFRAME: &str = "one_day";

/// `/collections/{slug}/floor_prices` takes `timeframe` (one_minute …
/// all_time); `resolution` is optional and left to the API default.
fn floor_history_path(slug: &str, timeframe: &str) -> String {
    format!("/collections/{slug}/floor_prices?timeframe={timeframe}")
}

/// Stale-while-revalidate lookup: the entry past its TTL (but not past
/// STALE_MAX) that a FAILED fetch falls back to, so one 429/timeout cannot
/// wipe an already-rendered chart. Pure — unit-testable without network.
fn stale_floor_history(key: &str) -> Option<Vec<OsFloorPoint>> {
    let guard = dashboard_floor_cache().lock();
    let c = match guard {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let (pts, at) = c.get(key)?;
    if at.elapsed() < DASHBOARD_FLOOR_STALE_MAX {
        return Some(pts.clone());
    }
    None
}

/// Floor history with a per-timeframe stale-while-revalidate cache:
///
///   fresh cache            → serve fresh
///   OpenSea ok + non-empty → update cache, serve
///   OpenSea FAILED         → serve last stale entry (bounded by STALE_MAX)
///   nothing ever cached    → [] (the UI's honest "no history")
///
/// A failed or EMPTY fetch is never WRITTEN to the cache — an empty series
/// cached for 90 s would mask a transient API error as "no history exists".
/// The next dashboard poll re-attempts (the page asks every ~45 s; this is a
/// plain retry, not a backoff mechanism — the shared 429 rate gate already
/// paces the API globally).
async fn fetch_floor_history_cached(
    rest: &crate::os_router::OsRest,
    slug: &str,
    timeframe: &str,
) -> Vec<OsFloorPoint> {
    let key = format!("{slug}|{timeframe}");
    if let Ok(c) = dashboard_floor_cache().lock() {
        if let Some((p, at)) = c.get(&key) {
            if at.elapsed() < DASHBOARD_FLOOR_TTL {
                return p.clone();
            }
        }
    }
    let pts = match os_get(rest, &floor_history_path(slug, timeframe)).await {
        Ok(v) => parse_floor_history_payload(&v, DASHBOARD_MAX_FLOOR_POINTS),
        Err(_) => {
            if let Some(stale) = stale_floor_history(&key) {
                return stale;
            }
            return Vec::new();
        }
    };
    if !pts.is_empty() {
        if let Ok(mut c) = dashboard_floor_cache().lock() {
            // Self-clean: entries nobody asked about for longer than the
            // stale horizon are dead weight — drop them on every write.
            c.retain(|_, (_, at)| at.elapsed() < DASHBOARD_FLOOR_STALE_MAX);
            c.insert(key, (pts.clone(), Instant::now()));
        }
    }
    pts
}

pub async fn fetch_collection_dashboard(
    rest: &crate::os_router::OsRest,
    slug: &str,
    chart_timeframe: Option<&str>,
) -> Result<OsCollectionDashboard> {
    let slug = require_key_slug(slug)?;
    let chart_tf = chart_timeframe
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DASHBOARD_METRICS_TIMEFRAME);
    let now = unix_now();

    // Fresh-enough stats from cache?
    let cached_stats = dashboard_stats_cache()
        .lock()
        .ok()
        .and_then(|c| c.get(&slug).map(|(d, at)| (d.clone(), *at)));
    let mut dash = match cached_stats {
        Some((d, at)) if at.elapsed() < DASHBOARD_STATS_TTL => d,
        _ => {
            let mut d = OsCollectionDashboard {
                slug: slug.clone(),
                ..Default::default()
            };
            if let Ok(v) = os_get(rest, &format!("/collections/{slug}/stats")).await {
                let s = parse_stats_payload(&v);
                d.floor_price = s.floor_price;
                d.floor_symbol = s.floor_symbol;
                d.volume_24h = s.volume_24h;
                d.volume_symbol = s.volume_symbol;
                d.holders = s.holders;
                d.sales_24h = s.sales_24h;
                if let Ok(mut c) = dashboard_stats_cache().lock() {
                    c.insert(slug.clone(), (d.clone(), Instant::now()));
                }
            }
            d
        }
    };

    // Metrics series is ALWAYS one_day so 1H/24H answers survive any chart
    // timeframe; the chart gets its own requested granularity.
    let metrics_history =
        fetch_floor_history_cached(rest, &slug, DASHBOARD_METRICS_TIMEFRAME).await;
    dash.change_1h_pct = pct_change(&metrics_history, now, 3600);
    dash.change_24h_pct = pct_change(&metrics_history, now, 24 * 3600);
    // The freshest history point IS the floor when stats lag behind.
    if let Some(last) = metrics_history.last() {
        if dash.floor_price.map(|f| f <= 0.0).unwrap_or(true) {
            dash.floor_price = Some(last.price);
        }
    }
    dash.floor_history = if chart_tf == DASHBOARD_METRICS_TIMEFRAME {
        metrics_history
    } else {
        fetch_floor_history_cached(rest, &slug, chart_tf).await
    };
    Ok(dash)
}

/// Update only the listed count (and derived %) on the cached dashboard — the
/// live book poll knows it far better than the 45 s stats snapshot does, and
/// rewriting the whole cache entry would refresh its TTL for free data.
pub fn note_dashboard_listed(slug: &str, listed: u64, supply: Option<u64>) {
    if let Ok(mut c) = dashboard_stats_cache().lock() {
        if let Some((d, _)) = c.get_mut(slug) {
            d.listed = Some(listed);
            if let Some(s) = supply.filter(|s| *s > 0) {
                d.listed_pct = Some(listed as f64 * 100.0 / s as f64);
            }
        }
    }
}

// ===== Universal collection activity feed ====================================
//
// The tape needs guaranteed rows per tab, and the unfiltered events call
// returns whatever dominated the last 100 events (observed: an entire page
// of `offer`s while the Sales tab sat empty). The v2 API ignores comma-lists
// in `event_type` (silently returns `order`s), so the feed is built from
// three parallel single-page calls: explicit `sale` and `listing` (the two
// tabs the market reads first) plus one unfiltered mixed page covering
// offer/transfer/mint. One round-trip of latency, three pages of coverage.

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsActivityRow {
    pub kind: String,
    pub token_id: u64,
    pub price: f64,
    pub symbol: String,
    pub buyer: String,
    pub seller: String,
    pub from: String,
    pub to: String,
    pub tx: String,
    pub at: i64,
    pub image_url: Option<String>,
    pub chain: String,
}

/// Mint/transfer rows have no payment; everyone else reuses the sale parser's
/// quantity decoding.
fn event_payment(e: &serde_json::Value) -> (f64, String) {
    let pay = e.get("payment").cloned().unwrap_or(serde_json::Value::Null);
    let raw = pay.get("quantity").and_then(|x| x.as_str()).unwrap_or("0");
    let dec = pay.get("decimals").and_then(|x| x.as_u64()).unwrap_or(18) as i32;
    let wei = raw.parse::<U256>().unwrap_or(U256::ZERO);
    let scale = U256::from(10u64).pow(U256::from(dec.max(0) as u64));
    let eth = if scale.is_zero() {
        0.0
    } else {
        let whole = (wei / scale).to::<u128>() as f64;
        let frac = (wei % scale).to::<u128>() as f64 / 10f64.powi(dec);
        whole + frac
    };
    let sym = pay
        .get("symbol")
        .and_then(|x| x.as_str())
        .unwrap_or("ETH")
        .to_string();
    (eth, sym)
}

fn parse_activity_row(e: &serde_json::Value) -> Option<OsActivityRow> {
    let nft = event_nft(e);
    let tid = nft
        .get("identifier")
        .and_then(json_id)
        .or_else(|| e.pointer("/nft/identifier").and_then(json_id))?;
    let (price, symbol) = event_payment(e);
    let at = e
        .get("event_timestamp")
        .and_then(|x| x.as_i64().or_else(|| x.as_u64().map(|n| n as i64)))
        .or_else(|| e.get("start_date").and_then(|x| x.as_i64()))
        .unwrap_or(0);
    let chain = e
        .get("chain")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let addr = |k: &str| e.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let maker = addr("maker");
    let buyer = addr("buyer");
    let seller = addr("seller");
    let taker = addr("taker");
    let to = addr("to");
    let from_field = addr("from");
    // Transfers carry from/to; trades carry buyer/seller or maker/taker.
    let from = if !from_field.is_empty() {
        from_field
    } else if !buyer.is_empty() {
        buyer.clone()
    } else {
        maker
    };
    let to = if !to.is_empty() { to } else { taker };
    Some(OsActivityRow {
        kind: event_kind(e),
        token_id: tid,
        price,
        symbol,
        buyer,
        seller,
        from,
        to,
        tx: e
            .get("transaction")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        at,
        image_url: nft
            .get("display_image_url")
            .or_else(|| nft.get("image_url"))
            .and_then(|x| x.as_str())
            .map(str::to_string),
        chain,
    })
}

/// One page of collection events, optionally narrowed to a single type.
/// `None` = the unfiltered mixed feed.
async fn fetch_one_events_page(
    rest: &crate::os_router::OsRest,
    slug: &str,
    event_type: Option<&str>,
    limit: u32,
) -> Result<Vec<serde_json::Value>> {
    let path = match event_type {
        Some(t) => format!("/events/collection/{slug}?event_type={t}&limit={limit}"),
        None => format!("/events/collection/{slug}?limit={limit}"),
    };
    Ok(collect_events(os_get(rest, &path).await?))
}

/// Bounded incremental sync fetch (audit B3): page the mixed collection
/// feed backwards from `now` until the previous cursor is reached.
///
/// Unlike [`fetch_collection_activity`] (fixed first pages, no cursor), this
/// walks OpenSea's `next` pagination with `after` in the query, so a burst
/// of sales between two polls cannot be silently truncated to the first
/// page. The caller learns whether the interval was fully paged:
///
/// * `complete: true` — the feed was exhausted, or pages reached back to
///   `after`: `[after, now]` may be marked covered.
/// * `complete: false` — the page budget ran out, or a mid-pagination page
///   failed after partial data was already collected: coverage must only
///   advance to `oldest`, leaving the rest recoverable.
///
/// A failure on the *first* page is a hard error (nothing was fetched);
/// later page failures keep the partial tape (a partial tape beats no tape).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsActivitySyncReport {
    pub rows: Vec<OsActivityRow>,
    /// Oldest event time actually paged (`None` = nothing came back).
    pub oldest: Option<i64>,
    pub complete: bool,
}

pub async fn fetch_collection_activity_since(
    rest: &crate::os_router::OsRest,
    slug: &str,
    after: i64,
    max_pages: usize,
) -> Result<OsActivitySyncReport> {
    let slug = require_key_slug(slug)?;
    let mut rows: Vec<OsActivityRow> = Vec::new();
    let mut seen = HashSet::new();
    let mut next = String::new();
    let mut complete = false;
    let mut pages = 0usize;
    const MAX_EVENTS: usize = 600;
    loop {
        if pages >= max_pages || rows.len() >= MAX_EVENTS {
            break; // budget exhausted — incomplete by construction
        }
        pages += 1;
        let nq = if next.is_empty() {
            String::new()
        } else {
            format!("&next={}", urlencoding_lite(&next))
        };
        let path = format!("/events/collection/{slug}?limit=100&after={after}{nq}");
        let page = match os_get(rest, &path).await {
            Ok(p) => p,
            Err(e) => {
                if pages == 1 {
                    return Err(e);
                }
                // Mid-pagination failure: keep what we have, flag the gap.
                break;
            }
        };
        let batch = collect_events(page.clone());
        if batch.is_empty() {
            // Nothing in [after, now] (or past this depth): exhausted.
            complete = true;
            break;
        }
        let mut page_oldest: Option<i64> = None;
        for e in batch {
            let Some(row) = parse_activity_row(&e) else {
                continue;
            };
            let key = format!("{}:{}:{}:{}", row.kind, row.token_id, row.at, row.tx);
            if !seen.insert(key) {
                continue;
            }
            if row.at > 0 {
                page_oldest = Some(page_oldest.map_or(row.at, |o: i64| o.min(row.at)));
            }
            rows.push(row);
        }
        // Reached (or paged past) the requested cursor.
        if page_oldest.is_some_and(|o| o <= after) {
            complete = true;
            break;
        }
        next = page
            .get("next")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_default();
        if next.is_empty() {
            complete = true; // feed exhausted within the window
            break;
        }
    }
    let oldest = rows
        .iter()
        .filter(|r| r.at > 0)
        .map(|r| r.at)
        .min()
        .filter(|_| !rows.is_empty());
    Ok(OsActivitySyncReport {
        rows,
        oldest,
        complete,
    })
}

pub async fn fetch_collection_activity(rest: &crate::os_router::OsRest, slug: &str) -> Result<Vec<OsActivityRow>> {
    let slug = require_key_slug(slug)?;
    let (sales_raw, listings_raw, mixed_raw) = tokio::join!(
        fetch_one_events_page(rest, &slug, Some("sale"), 50),
        fetch_one_events_page(rest, &slug, Some("listing"), 30),
        fetch_one_events_page(rest, &slug, None, 100),
    );
    let mut raw = Vec::new();
    let mut ok_pages = 0usize;
    for page in [sales_raw, listings_raw, mixed_raw] {
        match page {
            Ok(events) => {
                ok_pages += 1;
                raw.extend(events);
            }
            Err(_) => continue, // a partial tape beats no tape
        }
    }
    if ok_pages == 0 {
        // All three failed — surface the shared cause (usually the rate gate).
        return Err(anyhow::anyhow!(
            "OpenSea activity feed unavailable (rate limit or network)"
        ));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for e in raw {
        let Some(row) = parse_activity_row(&e) else {
            continue;
        };
        let key = format!("{}:{}:{}:{}", row.kind, row.token_id, row.at, row.tx);
        if !seen.insert(key) {
            continue;
        }
        out.push(row);
    }
    // Per-kind quotas: without them one hyperactive class (observed: a wall
    // of offers newer than every sale) squeezes the other tabs out of the
    // final time-sorted cut, and the Sales tape renders empty despite the
    // sale page fetching fine.
    const KIND_CAPS: [(&str, usize); 6] = [
        ("sale", 40),
        ("buy", 40),
        ("fill", 40),
        ("listing", 30),
        ("offer", 30),
        ("transfer", 15),
    ];
    let kind_cap = |k: &str| -> usize {
        KIND_CAPS
            .iter()
            .find(|(name, _)| *name == k)
            .map(|(_, cap)| *cap)
            .unwrap_or(10)
    };
    let mut per_kind: HashMap<String, usize> = HashMap::new();
    out.sort_by_key(|b| std::cmp::Reverse(b.at));
    out.retain(|row| {
        let used = per_kind.entry(row.kind.clone()).or_insert(0);
        if *used >= kind_cap(&row.kind) {
            return false;
        }
        *used += 1;
        true
    });
    out.truncate(200);
    Ok(out)
}

fn urlencoding_lite(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ===== Depth bid side: standing collection / trait offers ===================
//
// The ask side of the depth profile is the live book (listings). The bid side
// comes from OpenSea's standing offers — the same `/offers/collection/{slug}`
// page the Flip Offer path already reads — aggregated into per-NFT price
// levels. If there are no active offers, the UI gets an empty list and draws
// no green bars: bid support is never faked.

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OsBidLevel {
    /// Per-NFT price in the offer's currency (chart buckets ETH/WETH only).
    pub price: f64,
    /// NFTs the bid is still willing to buy.
    pub quantity: u64,
    pub symbol: String,
}

fn bids_cache() -> &'static Mutex<HashMap<String, (Vec<OsBidLevel>, Instant)>> {
    static C: OnceLock<Mutex<HashMap<String, (Vec<OsBidLevel>, Instant)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

const BIDS_TTL: Duration = Duration::from_secs(30);

fn parse_bid_level(o: &serde_json::Value) -> Option<OsBidLevel> {
    if o.get("status").and_then(|v| v.as_str()).unwrap_or("ACTIVE") != "ACTIVE" {
        return None;
    }
    let remaining = o
        .get("remaining_quantity")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if remaining == 0 {
        return None;
    }
    let price = o.get("price").cloned().unwrap_or(serde_json::Value::Null);
    let raw = price.get("value").and_then(|v| v.as_str()).unwrap_or("0");
    let dec = price.get("decimals").and_then(|v| v.as_u64()).unwrap_or(18) as i32;
    let wei = raw.parse::<U256>().ok()?;
    if wei.is_zero() {
        return None;
    }
    let scale = U256::from(10u64).pow(U256::from(dec.max(0) as u64));
    let total = if scale.is_zero() {
        0.0
    } else {
        let whole = (wei / scale).to::<u128>() as f64;
        let frac = (wei % scale).to::<u128>() as f64 / 10f64.powi(dec);
        whole + frac
    };
    // Offers may seek several NFTs per order — the y-coordinate of the depth
    // level is the PER-NFT price, exactly like the Flip Offer path computes.
    let qty = crate::os_flip::consideration_nft_qty(o);
    let per = total / qty as f64;
    if !per.is_finite() || per <= 0.0 {
        return None;
    }
    let symbol = price
        .get("currency")
        .and_then(|v| v.as_str())
        .unwrap_or("WETH")
        .to_string();
    Some(OsBidLevel {
        price: per,
        quantity: remaining,
        symbol,
    })
}

pub async fn fetch_collection_depth_bids(rest: &crate::os_router::OsRest, slug: &str) -> Result<Vec<OsBidLevel>> {
    let slug = require_key_slug(slug)?;
    if let Ok(c) = bids_cache().lock() {
        if let Some((levels, at)) = c.get(&slug) {
            if at.elapsed() < BIDS_TTL {
                return Ok(levels.clone());
            }
        }
    }
    let page = os_get(rest, &format!("/offers/collection/{slug}?limit=50")).await?;
    let mut out = Vec::new();
    for o in page
        .get("offers")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        if let Some(level) = parse_bid_level(&o) {
            out.push(level);
        }
    }
    out.sort_by(|a, b| {
        b.price
            .partial_cmp(&a.price)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if let Ok(mut c) = bids_cache().lock() {
        c.insert(slug.clone(), (out.clone(), Instant::now()));
    }
    Ok(out)
}

/// Broadcast succeeded; the receipt is not yet confirmed.
#[derive(Debug)]
pub struct BuySent {
    pub hash: alloy_primitives::B256,
    pub fun: String,
}

#[derive(Debug)]
pub enum BuyOutcome {
    DryRun(String),
    Sent(BuySent),
}

/// What the chain said about a broadcast buy.
///
/// A broadcast is not a purchase: the fulfillment can revert because the
/// order was filled or cancelled between the quote and the send. `Unconfirmed`
/// is its own case — the tx may still land, so the operator must look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuyConfirm {
    Bought(String),
    Reverted(String),
    Unconfirmed(String),
}

impl BuyConfirm {
    /// True only for a receipt with `status == 1`. Never for `Unconfirmed`.
    pub fn is_success(&self) -> bool {
        matches!(self, BuyConfirm::Bought(_))
    }

    pub fn message(&self) -> &str {
        match self {
            BuyConfirm::Bought(m) | BuyConfirm::Reverted(m) | BuyConfirm::Unconfirmed(m) => m,
        }
    }
}

/// Wait for the buy receipt and classify the outcome. Runs **after** the
/// network slot is released: a 90 s wait must not starve listing scans.
///
/// Typed on purpose. The caller used to decide success by searching the
/// message for "REVERTED"/"unconfirmed", which meant any wording change could
/// turn a reverted buy into a green row. [`BuyConfirm`] cannot be misread.
pub async fn confirm_buy(
    rpc: &RpcClient,
    sent: &BuySent,
    timeout_secs: u64,
) -> Result<BuyConfirm> {
    match rpc.wait_for_receipt(&sent.hash, timeout_secs).await {
        Ok(receipt) => {
            if receipt_status_ok(&receipt) {
                let block = receipt
                    .get("blockNumber")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                Ok(BuyConfirm::Bought(format!(
                    "{} {:?} bought · block {}",
                    sent.fun, sent.hash, block
                )))
            } else {
                let shown = receipt
                    .get("status")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "?".into());
                Ok(BuyConfirm::Reverted(format!(
                    "tx {:?} REVERTED on chain (status {shown}) — order likely \
                     filled by someone else or cancelled",
                    sent.hash
                )))
            }
        }
        Err(e) => Ok(BuyConfirm::Unconfirmed(format!(
            "sent {:?} but unconfirmed: {e} — check the explorer before retrying",
            sent.hash
        ))),
    }
}

/// Receipt `status` is `0x1` (string, most nodes) or `1` (number, some).
fn receipt_status_ok(receipt: &serde_json::Value) -> bool {
    let status_str = receipt.get("status").and_then(|v| v.as_str());
    let status_num = receipt.get("status").and_then(|v| v.as_u64());
    status_str.map(|s| s.eq_ignore_ascii_case("0x1")).unwrap_or(false)
        || status_num == Some(1)
}

pub async fn buy_listing(
    rest: &crate::os_router::OsRest,
    listing: &OsListingRow,
    signer: &Signer,
    rpc: &RpcClient,
    gas: &GasParams,
    gas_limit: u64,
    dry_run: bool,
) -> Result<BuyOutcome> {
    let price_wei = listing.price_wei.trim();
    if price_wei.is_empty() || !price_wei.bytes().all(|b| b.is_ascii_digit()) {
        bail!("Missing listing priceWei (integer) for prepare");
    }
    let max_value: U256 = price_wei.parse().context("priceWei")?;
    // `priceEth` is what the operator saw and what the sniper rules were
    // written against; `priceWei` is what actually gets spent. They are two
    // independent fields on the wire, so a stale or tampered row could show
    // 0.01 and send 1.0. Refuse anything that disagrees by more than the
    // display rounding of `priceEth` (6 decimals) plus float slack.
    if listing.price_eth.is_finite() && listing.price_eth > 0.0 {
        let shown = U256::from((listing.price_eth * 1e6).round().max(0.0) as u128);
        let wei_micro = max_value / U256::from(1_000_000_000_000u64); // wei → µETH
        let diff = if wei_micro > shown {
            wei_micro - shown
        } else {
            shown - wei_micro
        };
        if diff > U256::from(2u64) {
            bail!(
                "price mismatch: row shows {} ETH but priceWei is {} wei — refusing",
                listing.price_eth,
                max_value
            );
        }
    } else {
        bail!("Missing listing priceEth for prepare");
    }
    let expected_chain = *chain_id_map()
        .get(listing.chain.trim().to_ascii_lowercase().as_str())
        .context("unknown listing chain")?;
    let protocol: Option<Address> = listing.protocol.trim().parse().ok();

    let body = serde_json::json!({
        "listing": {
            "hash": listing.order_hash,
            "chain": listing.chain,
            "protocol_address": listing.protocol,
        },
        "fulfiller": { "address": format!("{:?}", signer.address()) },
        "include_optional_creator_fees": false,
    });
    let resp = os_post_fulfillment_data(rest, "/listings/fulfillment_data", &body).await?;
    if let Some(errs) = resp.get("errors").and_then(|v| v.as_array()) {
        if !errs.is_empty() {
            bail!(
                "fulfill: {}",
                errs.iter()
                    .filter_map(|e| e.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }
    }
    let tx = resp
        .pointer("/fulfillment_data/transaction")
        .context("no fulfillment transaction")?;
    let want_id = U256::from(listing.token_id);
    let expected_contract: Address = if let Ok(c) = listing.contract.trim().parse::<Address>() {
        if !c.is_zero() {
            c
        } else {
            bail!("Missing NFT contract/tokenId for prepare");
        }
    } else {
        // Stale UI rows have no contract. Take it from the OS fulfill payload
        // and still bind tokenId so we cannot buy a different NFT.
        offered_nfts(tx, resp.pointer("/fulfillment_data/orders"))
            .into_iter()
            .find(|(_, id)| *id == want_id)
            .map(|(c, _)| c)
            .context("Missing NFT contract/tokenId for prepare")?
    };
    let bind = FulfillBind {
        contract: expected_contract,
        token_id: want_id,
        chain_id: expected_chain,
        max_value,
        protocol,
    };
    assert_prepared_bound(tx, resp.pointer("/fulfillment_data/orders"), &bind)?;
    let fn_name = function_name(tx);
    let (to, value, data) = encode_fulfill_tx(tx)?;
    // Prefetch in parallel: three sequential round trips before signing added
    // a full second (or three) of latency to every buy.
    let signer_addr = signer.address();
    let (chain_id_res, nonce_res, fee_res) =
        tokio::join!(rpc.chain_id(), rpc.nonce(&signer_addr), rpc.fee_history());
    let chain_id = chain_id_res.context("chain id")?;
    if chain_id != expected_chain {
        bail!("RPC chain {chain_id} != expected {expected_chain}");
    }
    let nonce = nonce_res.context("nonce")?;
    let (base, prio) =
        fee_res.unwrap_or((U256::from(1_000_000_000u64), U256::from(1_000_000_000u64)));
    let (max_fee, max_priority_fee) = gas::calculate_fees(gas, base, prio)?;
    let built = BuiltTx {
        chain_id,
        nonce,
        to,
        value,
        data,
        // 450k floor: fulfillAdvancedOrder/matchOrders with tips can exceed
        // the old 350k and revert on-chain.
        gas_limit: gas_limit.max(450_000),
        max_fee,
        max_priority_fee,
    };
    let (raw, hash) = sign_transaction(signer, &built)?;
    if dry_run {
        // The signature is discarded, never broadcast. Say so plainly: the
        // caller used to render this as a normal success line, so a dry run
        // looked like a purchase that had gone through.
        return Ok(BuyOutcome::DryRun(format!(
            "dry-run: would {fn_name} #{want_id} for {value} wei \
             (gas limit {}, signed {hash}, NOT broadcast)",
            built.gas_limit
        )));
    }
    // Multi-wave send (same policy as mint): a single 800 ms race bounced
    // valid buys whenever every configured node was briefly slower than that.
    let report = rpc
        .send_raw_transaction_until(&raw, Duration::from_secs(6))
        .await
        .context("send buy")?;
    Ok(BuyOutcome::Sent(BuySent {
        hash: report.hash,
        fun: fn_name.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake 5-page listing feed: page `i` carries one row and a cursor to
    /// page `i+1`; the last page has no cursor (feed exhausted).
    async fn fake_five_page_feed(path: String) -> Result<serde_json::Value, anyhow::Error> {
        let idx = match path.split("next=").nth(1) {
            Some(c) => c.split('&').next().unwrap_or("").parse::<usize>().unwrap_or(0),
            None => 0,
        };
        let next = if idx < 4 { idx + 1 } else { usize::MAX };
        let next_str = if next == usize::MAX {
            String::new()
        } else {
            next.to_string()
        };
        Ok(serde_json::json!({
            "listings": [{"identifier": idx}],
            "next": next_str,
        }))
    }

    #[tokio::test]
    async fn listing_pages_budget_exhaustion_is_truncated() {
        // Regression: the loop used to return truncated=false after
        // max_pages ran out while a cursor was still in hand — a capped
        // deep scan masqueraded as the complete book (and its row count
        // as the exact collection total).
        let out = paginate_listing_pages(
            |path: String| fake_five_page_feed(path),
            "fooms",
            "all",
            &[],
            4, // 5 pages exist
            std::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await;
        assert!(out.truncated, "budget stop with a live cursor is truncated");
        assert_eq!(out.rows.len(), 4);
        assert!(out.err.is_none());
    }

    #[tokio::test]
    async fn listing_pages_feed_exhaustion_is_complete() {
        // Budget ≥ feed depth: the last page answers without a cursor —
        // the full listing set was reached, NOT truncated.
        let out = paginate_listing_pages(
            |path: String| fake_five_page_feed(path),
            "fooms",
            "all",
            &[],
            6,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await;
        assert!(!out.truncated, "dry feed with budget left is complete");
        assert_eq!(out.rows.len(), 5);
    }

    #[tokio::test]
    async fn listing_pages_empty_batch_is_not_phantom_truncated() {
        // The previous page left a cursor; the next page comes back EMPTY
        // (feed ran dry past that cursor). The stale cursor must not turn
        // this into a truncation.
        let pages = serde_json::json!({"listings": [], "next": ""});
        let out = paginate_listing_pages(
            move |_path: String| {
                let pages = pages.clone();
                async move { Ok(pages) }
            },
            "fooms",
            "all",
            &[],
            3,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await;
        assert!(!out.truncated);
        assert!(out.rows.is_empty());
    }

    #[tokio::test]
    async fn row_capped_book_walk_is_partial() {
        // Regression: 5 pages exist, the row cap bites after 4 rows →
        // NOT exhausted — upstream that book must report listed_exact=
        // false AND partial=true (it used to claim a complete book).
        let (rows, exhausted) = paginate_rows_until(
            |path: String| fake_five_page_feed(path),
            "fooms",
            4,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 4);
        assert!(!exhausted, "row cap stops the walk → partial book");
    }

    #[tokio::test]
    async fn row_capped_book_walk_exhaustion_is_complete() {
        // Cap above the feed depth: pages to the dry cursor → complete.
        let (rows, exhausted) = paginate_rows_until(
            |path: String| fake_five_page_feed(path),
            "fooms",
            10,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 5);
        assert!(exhausted);
    }

    #[test]
    fn no_collection_specific_legs() {
        assert!(!is_leg(&["1/1=boldiyo".into()]));
        assert!(!is_leg(&["hat=mask".into()]));
        assert!(!is_leg(&["hat=alien hat".into()]));
    }

    #[test]
    fn tags_extract_every_trait() {
        let attrs = vec![
            serde_json::json!({"trait_type":"Hat","value":"mask"}),
            serde_json::json!({"traitType":"Background","value":"Red"}),
            serde_json::json!({"trait_type":"Legendary","value":"gold"}),
        ];
        let tags = tags_from_attrs(&attrs);
        assert!(tags.contains(&"hat=mask".into()));
        assert!(tags.contains(&"background=Red".into()));
        assert!(tags.contains(&"legendary=gold".into()));
        assert!(tags.contains(&"1/1=gold".into()));
    }

    #[test]
    fn trait_filter_and_or() {
        let tags = vec!["hat=mask".into(), "background=red".into()];
        assert!(listing_matches_traits(
            &tags,
            &[OsTraitFilter {
                trait_type: "Hat".into(),
                value: "mask".into()
            }]
        ));
        assert!(listing_matches_traits(
            &tags,
            &[
                OsTraitFilter {
                    trait_type: "Hat".into(),
                    value: "mask".into()
                },
                OsTraitFilter {
                    trait_type: "Hat".into(),
                    value: "alien hat".into()
                },
            ]
        ));
        assert!(!listing_matches_traits(
            &tags,
            &[OsTraitFilter {
                trait_type: "Hat".into(),
                value: "flower".into()
            }]
        ));
        assert!(!listing_matches_traits(
            &tags,
            &[
                OsTraitFilter {
                    trait_type: "Hat".into(),
                    value: "mask".into()
                },
                OsTraitFilter {
                    trait_type: "Background".into(),
                    value: "Blue".into()
                },
            ]
        ));
    }

    #[test]
    fn expand_or_within_type() {
        let combos = expand_trait_combos(
            &[
                OsTraitFilter {
                    trait_type: "Hat".into(),
                    value: "mask".into(),
                },
                OsTraitFilter {
                    trait_type: "Hat".into(),
                    value: "alien hat".into(),
                },
                OsTraitFilter {
                    trait_type: "Background".into(),
                    value: "Red".into(),
                },
            ],
            4,
        );
        assert_eq!(combos.len(), 2);
        assert!(combos.iter().all(|c| c.len() == 2));
    }

    #[test]
    fn parse_categories_object() {
        let v = serde_json::json!({
            "categories": {
                "Hat": { "mask": 12, "alien hat": 3 },
                "Background": { "Red": 80 }
            }
        });
        let cats = parse_traits_payload(&v);
        assert_eq!(cats.len(), 2);
        let hat = cats.iter().find(|c| c.trait_type == "Hat").unwrap();
        assert_eq!(hat.values[0].value, "mask");
        assert_eq!(hat.values[0].count, 12);
    }

    #[test]
    fn parse_opensea_counts_format() {
        let v = serde_json::json!({
            "categories": { "hat": "string", "background": "string" },
            "counts": {
                "hat": { "mask": 12, "alien hat": 3 },
                "background": { "Red": 80 }
            }
        });
        let cats = parse_traits_payload(&v);
        assert_eq!(cats.len(), 2);
        let hat = cats.iter().find(|c| c.trait_type == "hat").unwrap();
        assert_eq!(hat.values[0].value, "mask");
        assert_eq!(hat.values[0].count, 12);
        assert!(cats.iter().all(|c| c.trait_type != "string"));
    }

    #[test]
    fn traits_query_encodes_json() {
        let q = traits_query(&[OsTraitFilter {
            trait_type: "Hat".into(),
            value: "mask".into(),
        }]);
        assert!(q.starts_with("&traits="));
        assert!(q.contains("traitType"));
        assert!(q.contains("mask"));
    }

    #[test]
    fn listing_token_id_string_or_number() {
        let s = serde_json::json!({
            "protocol_data": { "parameters": { "offer": [{ "identifierOrCriteria": "8077" }] } }
        });
        let n = serde_json::json!({
            "asset": { "identifier": 6328 }
        });
        assert_eq!(listing_token_id(&s), Some(8077));
        assert_eq!(listing_token_id(&n), Some(6328));
    }

    #[test]
    fn sale_via_eth_listing_vs_weth_offer() {
        let buy = serde_json::json!({
            "event_type": "sale",
            "order_type": "item",
            "payment": { "symbol": "ETH" }
        });
        let fill = serde_json::json!({
            "event_type": "sale",
            "order_type": "collection",
            "payment": { "symbol": "WETH" }
        });
        let fill_sym = serde_json::json!({
            "event_type": "sale",
            "payment": { "symbol": "WETH" }
        });
        assert_eq!(event_kind(&buy), "buy");
        assert_eq!(event_kind(&fill), "fill");
        assert_eq!(event_kind(&fill_sym), "fill");
    }

    #[test]
    fn sale_via_native_gas_token_is_listing_side() {
        // USDG is the NATIVE gas token on Robinhood chain — a sale paid in
        // it took a listing (buy), not an accepted offer.
        let robinhood = serde_json::json!({
            "event_type": "sale",
            "chain": "robinhood",
            "payment": { "symbol": "USDG" }
        });
        assert_eq!(sale_via(&robinhood), "buy");
        // Same symbol on a non-USDG-native chain is an ERC-20 payment ⇒ fill.
        let ink = serde_json::json!({
            "event_type": "sale",
            "chain": "ink",
            "payment": { "symbol": "USDG" }
        });
        assert_eq!(sale_via(&ink), "fill");
        // ETH stays native everywhere else.
        let eth = serde_json::json!({
            "event_type": "sale",
            "chain": "ink",
            "payment": { "symbol": "ETH" }
        });
        assert_eq!(sale_via(&eth), "buy");
    }

    // ===== dashboard / activity parsing ==================================

    fn pts(pairs: &[(i64, f64)]) -> Vec<OsFloorPoint> {
        pairs
            .iter()
            .map(|&(at, price)| OsFloorPoint { at, price })
            .collect()
    }

    #[test]
    fn stats_payload_extracts_total_block() {
        let v = serde_json::json!({
            "total": {
                "floor_price": 0.0069,
                "24h_volume": 31.8928,
                "num_owners": 696,
                "24h_sales": 148,
                "floor_payment_symbol": "ETH"
            }
        });
        let s = parse_stats_payload(&v);
        assert_eq!(s.floor_price, Some(0.0069));
        assert_eq!(s.floor_symbol.as_deref(), Some("ETH"));
        assert_eq!(s.volume_24h, Some(31.8928));
        assert_eq!(s.volume_symbol, None);
        assert_eq!(s.holders, Some(696));
        assert_eq!(s.sales_24h, Some(148));
    }

    #[test]
    fn stats_payload_current_contract_symbols_and_intervals() {
        // Current OpenSea contract: floor_price_symbol / volume_symbol live in
        // `total`, periodic values in `intervals` tagged with `interval`.
        let v = serde_json::json!({
            "total": {
                "floor_price": 6.88,
                "volume": 9000.5,
                "num_owners": 5596,
                "floor_price_symbol": "ETH",
                "volume_symbol": "ETH"
            },
            "intervals": [
                { "interval": "one_hour", "volume": 12.5, "sales": 3 },
                { "interval": "one_day", "volume": 31.8928, "sales": 148 }
            ]
        });
        let s = parse_stats_payload(&v);
        assert_eq!(s.floor_price, Some(6.88));
        assert_eq!(s.floor_symbol.as_deref(), Some("ETH"));
        assert_eq!(s.volume_symbol.as_deref(), Some("ETH"));
        assert_eq!(s.volume_24h, Some(31.8928), "one_day interval wins");
        assert_eq!(s.sales_24h, Some(148));
        assert_eq!(s.holders, Some(5596));
    }

    #[test]
    fn stats_payload_intervals_object_form_and_float_sales() {
        // Some revs key `intervals` by name instead of tagging an array, and
        // counters may arrive as floats.
        let v = serde_json::json!({
            "total": { "floor_price": 1.0, "num_owners": 10 },
            "intervals": { "one_day": { "volume": 5.5, "sales": 42.0 } }
        });
        let s = parse_stats_payload(&v);
        assert_eq!(s.volume_24h, Some(5.5));
        assert_eq!(s.sales_24h, Some(42));
    }

    #[test]
    fn stats_volume_symbol_follows_the_interval_value() {
        // The symbol must come from the same object as the value: the one_day
        // interval's own currency wins over `total.volume_symbol`, or a
        // collection traded in WETH gets mislabeled as ETH.
        let v = serde_json::json!({
            "total": { "volume_symbol": "ETH" },
            "intervals": [
                { "interval": "one_day", "volume": 12.5, "volume_symbol": "WETH" }
            ]
        });
        let s = parse_stats_payload(&v);
        assert_eq!(s.volume_24h, Some(12.5));
        assert_eq!(s.volume_symbol.as_deref(), Some("WETH"));
        // No interval symbol → falls back to total's.
        let v2 = serde_json::json!({
            "total": { "volume_symbol": "ETH" },
            "intervals": [{ "interval": "one_day", "volume": 3.0 }]
        });
        let s2 = parse_stats_payload(&v2);
        assert_eq!(s2.volume_24h, Some(3.0));
        assert_eq!(s2.volume_symbol.as_deref(), Some("ETH"));
    }

    #[test]
    fn stale_floor_history_serves_expired_cache_and_drops_ancient() {
        let key = "swr-test-slug|one_day";
        {
            let mut c = dashboard_floor_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Fresh entry is served by the TTL path, not the stale path —
            // clear leftovers so this test owns the key's state.
            c.remove(key);
            // Expired 90s TTL… but within STALE_MAX: a failed fetch must
            // keep serving it instead of wiping the rendered chart.
            c.insert(
                key.to_string(),
                (
                    pts(&[(100, 1.5), (200, 1.6)]),
                    Instant::now() - Duration::from_secs(300),
                ),
            );
        }
        let stale = stale_floor_history(key).expect("expired-but-recent entry serves");
        assert_eq!(stale.len(), 2);
        assert_eq!(stale[1].price, 1.6);
        // Ancient entry: past STALE_MAX, nothing to fall back to.
        {
            let mut c = dashboard_floor_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            c.insert(
                key.to_string(),
                (pts(&[(1, 9.9)]), Instant::now() - Duration::from_secs(3600)),
            );
        }
        assert!(
            stale_floor_history(key).is_none(),
            "ancient entry is not served"
        );
        // Unknown key: no stale fallback at all.
        assert!(stale_floor_history("never-seen|one_hour").is_none());
        // Cleanup so other tests cannot observe this key.
        dashboard_floor_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
    }

    #[test]
    fn stats_payload_empty_symbols_fall_through() {
        // An empty-string symbol must not shadow a real one on the fallback.
        let v = serde_json::json!({
            "total": { "floor_price_symbol": "", "floor_payment_symbol": "WETH" }
        });
        let s = parse_stats_payload(&v);
        assert_eq!(s.floor_symbol.as_deref(), Some("WETH"));
    }

    #[test]
    fn floor_history_path_uses_timeframe_query() {
        assert_eq!(
            floor_history_path("boredapeyachtclub", "one_day"),
            "/collections/boredapeyachtclub/floor_prices?timeframe=one_day"
        );
    }

    #[test]
    fn bid_level_parses_active_offer_per_nft() {
        let o = serde_json::json!({
            "status": "ACTIVE",
            "remaining_quantity": 3,
            "price": { "value": "15000000000000000", "decimals": 18, "currency": "WETH" },
            "protocol_data": { "parameters": { "consideration": [
                { "itemType": 2, "startAmount": "2" }
            ] }}
        });
        let l = parse_bid_level(&o).unwrap();
        assert!((l.price - 0.0075).abs() < 1e-12, "per-NFT price 0.015 / 2");
        assert_eq!(l.quantity, 3);
        assert_eq!(l.symbol, "WETH");
    }

    #[test]
    fn bid_level_drops_dead_and_malformed_offers() {
        // Cancelled / zero-remaining / zero-price offers are not liquidity.
        let cancelled = serde_json::json!({
            "status": "CANCELLED",
            "remaining_quantity": 5,
            "price": { "value": "1", "decimals": 18, "currency": "WETH" }
        });
        let drained = serde_json::json!({
            "status": "ACTIVE",
            "remaining_quantity": 0,
            "price": { "value": "1", "decimals": 18, "currency": "WETH" }
        });
        let zeropx = serde_json::json!({
            "status": "ACTIVE",
            "remaining_quantity": 5,
            "price": { "value": "0", "decimals": 18, "currency": "WETH" }
        });
        assert!(parse_bid_level(&cancelled).is_none());
        assert!(parse_bid_level(&drained).is_none());
        assert!(parse_bid_level(&zeropx).is_none());
        // No consideration block → qty defaults to 1, price stays whole.
        let solo = serde_json::json!({
            "status": "ACTIVE",
            "remaining_quantity": 1,
            "price": { "value": "6900000000000000", "decimals": 18, "currency": "ETH" }
        });
        let l = parse_bid_level(&solo).unwrap();
        assert!((l.price - 0.0069).abs() < 1e-12);
    }

    #[test]
    fn stats_payload_missing_fields_stay_none() {
        let v = serde_json::json!({ "total": {} });
        let s = parse_stats_payload(&v);
        assert!(s.floor_price.is_none() && s.floor_symbol.is_none());
        assert!(s.volume_24h.is_none() && s.volume_symbol.is_none());
        assert!(s.holders.is_none() && s.sales_24h.is_none());
        // A payload with no total block at all must not panic either.
        let s2 = parse_stats_payload(&serde_json::json!({"error": "x"}));
        assert!(s2.floor_price.is_none());
    }

    #[test]
    fn floor_history_parses_nested_points_and_sorts() {
        let v = serde_json::json!({
            "floor_prices": [
                { "timestamp": 200, "floor_price": "0.0080" },
                { "timestamp": 100, "floor_price": 0.0075 },
                { "timestamp": 150, "price": 0.0077 },
                { "timestamp": 180, "floor_price": 0.0 },
                { "garbage": true }
            ]
        });
        let out = parse_floor_history_payload(&v, 100);
        assert_eq!(out.len(), 3, "zero price and malformed points drop");
        assert!(out.windows(2).all(|w| w[0].at <= w[1].at), "ascending");
        assert_eq!(out[0].price, 0.0075);
        assert_eq!(out[2].price, 0.0080);
    }

    #[test]
    fn floor_history_parses_live_contract_shape() {
        // Verbatim shape of GET /collections/{slug}/floor_prices (verified
        // 2026-09): float `time` seconds + `token_unit` price + null symbol.
        let v = serde_json::json!({
            "floor_prices": [
                { "time": 1790188813.6, "usd_price": "18224.85632", "token_unit": 6.848, "symbol": null, "chain": "ethereum" },
                { "time": 1790188910.903, "usd_price": "18096.845866", "token_unit": 6.7999, "symbol": null, "chain": "ethereum" },
                { "time": 1790196470.799, "usd_price": "18318.33152", "token_unit": 6.848, "symbol": null, "chain": "ethereum" }
            ]
        });
        let out = parse_floor_history_payload(&v, 100);
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0].at, 1790188813,
            "float time truncates to unix seconds"
        );
        assert!(
            (out[1].price - 6.7999).abs() < 1e-9,
            "token_unit is the price"
        );
        assert!(out.windows(2).all(|w| w[0].at <= w[1].at));
    }

    #[test]
    fn floor_history_empty_payload_is_empty() {
        assert!(parse_floor_history_payload(&serde_json::json!({}), 10).is_empty());
        assert!(parse_floor_history_payload(&serde_json::json!([]), 10).is_empty());
        assert!(
            parse_floor_history_payload(&serde_json::json!({"floor_prices": []}), 10).is_empty()
        );
    }

    #[test]
    fn floor_history_caps_points_keeping_latest() {
        let v = serde_json::json!({
            "points": (0..50).map(|i| serde_json::json!({
                "time": i, "value": 0.001
            })).collect::<Vec<_>>()
        });
        let out = parse_floor_history_payload(&v, 10);
        assert_eq!(out.len(), 10);
        assert_eq!(out[0].at, 40, "the newest tail survives the cap");
    }

    #[test]
    fn floor_history_iso_timestamps() {
        let v = serde_json::json!([
            { "timestamp": "2026-09-24T00:00:00Z", "floor_price": 0.0069 },
            { "timestamp": "2026-09-24T01:00:00Z", "floor_price": 0.0070 }
        ]);
        let out = parse_floor_history_payload(&v, 10);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].at - out[0].at, 3600);
        assert_eq!(parse_iso_to_unix("not a date"), None);
    }

    #[test]
    fn pct_change_uses_point_closest_to_period_edge() {
        let now = 10_000;
        // 0.0060 an hour ago, 0.0069 now => +15%.
        let p = pts(&[(now - 3600, 0.0060), (now - 60, 0.0069)]);
        let ch = pct_change(&p, now, 3600).unwrap();
        assert!((ch - 15.0).abs() < 1e-9, "{ch}");
        // Negative direction works: 0.0080 -> 0.0072 => -10%.
        let p2 = pts(&[(now - 3600, 0.0080), (now - 60, 0.0072)]);
        let ch2 = pct_change(&p2, now, 3600).unwrap();
        assert!((ch2 + 10.0).abs() < 1e-9, "{ch2}");
    }

    #[test]
    fn pct_change_guards() {
        let now = 10_000;
        // Baseline <= 0 => None.
        assert!(pct_change(&pts(&[(now - 3600, 0.0), (now, 1.0)]), now, 3600).is_none());
        // Fewer than 2 points => None.
        assert!(pct_change(&pts(&[(now, 1.0)]), now, 3600).is_none());
        assert!(pct_change(&[], now, 3600).is_none());
        // Series that never reaches back near the period edge => None, even
        // though a naive "first vs last" would happily return a number.
        let short = pts(&[(now - 600, 0.0060), (now - 60, 0.0069)]);
        assert!(pct_change(&short, now, 3600).is_none());
    }

    #[test]
    fn activity_row_sale_listing_mint_transfer_offer() {
        let sale = serde_json::json!({
            "event_type": "sale",
            "payment": { "quantity": "6900000000000000", "decimals": 18, "symbol": "ETH" },
            "nft": { "identifier": "454", "display_image_url": "https://x/1.png" },
            "buyer": "0xb", "seller": "0xs", "transaction": "0xt",
            "event_timestamp": 1700000000, "chain": "ethereum"
        });
        let r = parse_activity_row(&sale).unwrap();
        assert_eq!(r.kind, "buy");
        assert_eq!(r.token_id, 454);
        assert!((r.price - 0.0069).abs() < 1e-12);
        assert_eq!(r.symbol, "ETH");
        assert_eq!(r.buyer, "0xb");
        assert_eq!(r.seller, "0xs");
        assert_eq!(r.tx, "0xt");
        assert_eq!(r.image_url.as_deref(), Some("https://x/1.png"));

        let mint = serde_json::json!({
            "event_type": "mint",
            "nft": { "identifier": 12 },
            "from": "0xzero", "to": "0xrecv",
            "event_timestamp": 1700000001
        });
        let r = parse_activity_row(&mint).unwrap();
        assert_eq!(r.kind, "mint");
        assert_eq!(r.price, 0.0);
        assert_eq!(r.from, "0xzero");
        assert_eq!(r.to, "0xrecv");

        let transfer = serde_json::json!({
            "event_type": "transfer",
            "nft": { "identifier": 13 },
            "from": "0xa", "to": "0xb"
        });
        assert_eq!(parse_activity_row(&transfer).unwrap().kind, "transfer");

        let listing = serde_json::json!({
            "event_type": "order", "order_type": "listing",
            "payment": { "quantity": "10000000000000000", "decimals": 18, "symbol": "ETH" },
            "nft": { "identifier": 14 }, "maker": "0xm"
        });
        let r = parse_activity_row(&listing).unwrap();
        assert_eq!(r.kind, "listing");
        assert!((r.price - 0.01).abs() < 1e-12);

        let offer = serde_json::json!({
            "event_type": "order", "order_type": "offer",
            "payment": { "quantity": "5000000000000000", "decimals": 18, "symbol": "WETH" },
            "nft": { "identifier": 15 }, "maker": "0xm"
        });
        let r = parse_activity_row(&offer).unwrap();
        assert_eq!(r.kind, "offer");
        assert_eq!(r.symbol, "WETH");
    }

    #[test]
    fn activity_row_malformed_events_drop() {
        // No token identifier at all.
        assert!(
            parse_activity_row(&serde_json::json!({
                "event_type": "sale",
                "payment": { "quantity": "1", "symbol": "ETH" }
            }))
            .is_none()
        );
        // Non-numeric identifier that still exists must drop, not panic.
        assert!(
            parse_activity_row(&serde_json::json!({
                "event_type": "sale",
                "nft": { "identifier": "not-a-number" }
            }))
            .is_none()
        );
    }

    #[test]
    fn activity_row_stable_currency_decoding() {
        // 6 decimals (USDC-style): 2500000 => 2.5.
        let e = serde_json::json!({
            "event_type": "sale",
            "payment": { "quantity": "2500000", "decimals": 6, "symbol": "USDC" },
            "nft": { "identifier": 1 }
        });
        let r = parse_activity_row(&e).unwrap();
        assert_eq!(r.symbol, "USDC");
        assert!((r.price - 2.5).abs() < 1e-9);
        // Defaults when payment block is absent entirely.
        let e2 = serde_json::json!({ "event_type": "mint", "nft": { "identifier": 2 } });
        let r2 = parse_activity_row(&e2).unwrap();
        assert_eq!(r2.price, 0.0);
        assert_eq!(r2.symbol, "ETH");
    }
}

#[cfg(test)]
mod buy_guard_tests {
    use super::*;

    fn test_signer() -> crate::types::Signer {
        alloy::signers::local::LocalSigner::from_bytes(&alloy_primitives::B256::from([0x11; 32]))
            .expect("signer")
    }

    /// The two price fields are independent on the wire. `priceWei` is what
    /// gets spent, `priceEth` is what the operator saw. A row where they
    /// disagree must never reach the network.
    #[test]
    fn price_mismatch_is_refused_before_any_network_call() {
        let mut row = OsListingRow {
            token_id: 1,
            price_eth: 0.01,
            price_wei: "1000000000000000000".into(), // 1.0 ETH
            order_hash: "0xoh".into(),
            protocol: "0x0000000000000068f116a894984e2db1123eb395".into(),
            chain: "robinhood".into(),
            contract: "0x0000000000000000000000000000000000000001".into(),
            tags: Vec::new(),
            is_leg: false,
            rarity_rank: None,
            rarity_of: None,
            image_url: None,
            created_at: None,
        };
        let signer = test_signer();
        let rpc = RpcClient::new(vec!["http://127.0.0.1:1".into()]);
        let rest = crate::os_router::OsRest::new(String::new(), None, None)
            .with_base_url("http://127.0.0.1:1");
        let err = futures_block_on(buy_listing(
            &rest,
            &row,
            &signer,
            &rpc,
            &GasParams::default(),
            450_000,
            true,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("price mismatch"), "got: {err}");

        // A row that agrees (0.01 ETH == 1e16 wei) gets past the check and
        // fails later on the network, which is what this test is proving.
        row.price_wei = "10000000000000000".into();
        let err = futures_block_on(buy_listing(
            &rest,
            &row,
            &signer,
            &rpc,
            &GasParams::default(),
            450_000,
            true,
        ))
        .unwrap_err()
        .to_string();
        assert!(!err.contains("price mismatch"), "got: {err}");
    }

    /// A missing `priceEth` used to mean "no check" — a row with no display
    /// price would spend whatever `priceWei` said. It is now refused.
    #[test]
    fn missing_price_eth_is_refused() {
        let row = OsListingRow {
            token_id: 1,
            price_eth: 0.0,
            price_wei: "10000000000000000".into(),
            order_hash: "0xoh".into(),
            protocol: "0x0000000000000068f116a894984e2db1123eb395".into(),
            chain: "robinhood".into(),
            contract: "0x0000000000000000000000000000000000000001".into(),
            tags: Vec::new(),
            is_leg: false,
            rarity_rank: None,
            rarity_of: None,
            image_url: None,
            created_at: None,
        };
        let signer = test_signer();
        let rpc = RpcClient::new(vec!["http://127.0.0.1:1".into()]);
        let rest = crate::os_router::OsRest::new(String::new(), None, None)
            .with_base_url("http://127.0.0.1:1");
        let err = futures_block_on(buy_listing(
            &rest,
            &row,
            &signer,
            &rpc,
            &GasParams::default(),
            450_000,
            true,
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("Missing listing priceEth"), "got: {err}");
    }

    /// `is_success` is the only thing the UI trusts for a green row. Only a
    /// real receipt with status 1 may produce it.
    #[test]
    fn only_a_mined_success_is_success() {
        assert!(BuyConfirm::Bought("bought".into()).is_success());
        assert!(!BuyConfirm::Reverted("reverted".into()).is_success());
        assert!(
            !BuyConfirm::Unconfirmed("unconfirmed".into()).is_success(),
            "a tx we could not observe must never be painted as bought"
        );
    }

    fn futures_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }
}
