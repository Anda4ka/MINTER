//! Mint Calendar: OpenSea drops feed (`GET /api/v2/drops`) and the WL scan
//! snapshot (`results/calendar/snapshot.json`).
//!
//! Feed fetching needs only the REST API key from Settings — no SIWE, no
//! unlocked vault. Eligibility stays where it already lives
//! (`Session::check_eligibility_wallets_streaming`); this module only picks
//! which drops deserve a scan and aggregates the report into a per-stage
//! ELIGIBLE / NOT / ? picture that survives a page reload.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Pages of the list endpoint one refresh walks per drop type.
const MAX_LIST_PAGES: usize = 5;
/// Detail fetches per refresh. Each is one API call, run four at a time;
/// beyond this the entry keeps whatever the list endpoint knew.
const MAX_DETAIL_SLUGS: usize = 150;
/// Concurrent detail fetches (bounded so a refresh cannot 429 itself).
const DETAIL_CONCURRENCY: usize = 4;
/// Drop types the feed subscribes to. `recently_minted` is where the volume
/// lives (~100 live/just-launched drops vs the curated 7+6 of the other two)
/// — that is the board the competitor shows, available from the same API.
const FEED_TYPES: [&str; 3] = ["upcoming", "featured", "recently_minted"];

// ---------------------------------------------------------------------------
// Feed types
// ---------------------------------------------------------------------------

/// One mint stage inside a drop (REST `DropStageResponse`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CalendarStage {
    pub stage_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Unix seconds. `None` = unknown / already open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
    /// Mint price, wei decimal string, as OpenSea reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_wei: Option<String>,
    /// ETH (native token) price. `None` for non-native currencies — showing a
    /// USDG amount as ETH would be a lie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_eth: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_wallet: Option<u64>,
    /// Wallets on the allowlist when OS last synced it. `None` = no synced
    /// allowlist (includes every public sale stage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist_wallet_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
}

impl CalendarStage {
    /// PUBLIC_SALE (any case) is never a WL stage.
    pub fn is_public(&self) -> bool {
        crate::api::is_public_sale_stage_type(&self.stage_type)
    }

    /// Started and not yet ended at `now`.
    pub fn is_live(&self, now: i64) -> bool {
        let started = self.start_time.map(|t| t <= now).unwrap_or(true);
        let ended = self.end_time.map(|t| t <= now).unwrap_or(false);
        started && !ended
    }
}

/// One upcoming/live drop (REST `DropResponse` / `DropDetailedResponse`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CalendarDrop {
    pub slug: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub chain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opensea_url: Option<String>,
    #[serde(default)]
    pub is_minting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_supply: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_supply: Option<u64>,
    /// All stages when the detail endpoint was reached; otherwise the
    /// active/next stage the list endpoint reported.
    #[serde(default)]
    pub stages: Vec<CalendarStage>,
}

/// Discovery state per chain (lives in `calendar_feed.json`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ChainIndexState {
    /// Last block whose logs were scanned.
    pub last_block: u64,
    /// Recently seen token addresses, newest first, bounded.
    pub tokens: Vec<String>,
}

/// Cached feed (`calendar_feed.json`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CalendarFeed {
    /// Unix seconds of the last successful fetch.
    pub fetched_at: i64,
    pub drops: Vec<CalendarDrop>,
    /// On-chain discovery cursors per chain.
    #[serde(default)]
    pub chain_index: std::collections::BTreeMap<String, ChainIndexState>,
}

/// True when the drop has a gated (allowlist) stage worth a WL scan: live
/// gated stage now, or one starting within `horizon_hours`.
pub fn drop_needs_scan(drop: &CalendarDrop, now: i64, horizon_hours: u64) -> bool {
    let horizon = horizon_hours as i64 * 3600;
    drop.stages.iter().any(|s| {
        !s.is_public()
            && (s.is_live(now) || s.start_time.map(|t| t > now && t - now <= horizon).unwrap_or(false))
    })
}

/// Sold out: supply known and exhausted. (max_supply=0 is OpenSea's
/// "unbounded" marker, not "zero tokens".)
pub fn drop_sold_out(drop: &CalendarDrop) -> bool {
    match (drop.max_supply, drop.total_supply) {
        (Some(max), Some(total)) if max > 0 => total >= max,
        _ => false,
    }
}

/// How long an open-ended stage (no `end_time`) with unknown supply counts
/// as alive. Without this, January drops whose public stage never got an
/// end date stay on the board forever when the detail fetch failed to load
/// supply numbers.
const OPEN_ENDED_WINDOW_SECS: i64 = 7 * 24 * 3600;

/// True when the drop is worth board space: live and not sold out, or a
/// stage still ahead. Everything else — minted out in January with an
/// open-ended public stage, or a list entry whose detail never loaded — is
/// noise and must not reach the board.
pub fn drop_is_actionable(drop: &CalendarDrop, now: i64) -> bool {
    if drop_sold_out(drop) {
        return false;
    }
    if drop.is_minting {
        return true;
    }
    drop.stages.iter().any(|s| {
        if s.start_time.map(|t| t > now).unwrap_or(false) {
            return true;
        }
        if !s.is_live(now) {
            return false;
        }
        // Live, but an open-ended stage with unknown supply is only
        // trustworthy inside the freshness window.
        if s.end_time.is_none() && supply_unknown(drop) {
            return s
                .start_time
                .map(|t| now - t <= OPEN_ENDED_WINDOW_SECS)
                .unwrap_or(false);
        }
        true
    })
}

fn supply_unknown(drop: &CalendarDrop) -> bool {
    drop.max_supply.is_none() || drop.total_supply.is_none()
}

// ---------------------------------------------------------------------------
// Feed fetching
// ---------------------------------------------------------------------------

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("minter/calendar")
        .build()
        .context("calendar http")
}

/// GET via the rate-aware router (Phase 4: x-api-key is injected only there).
async fn get_json(rest: &crate::os_router::OsRest, path_and_query: &str) -> Result<serde_json::Value> {
    rest.get(path_and_query, crate::os_router::Priority::Background)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

fn parse_iso_unix(v: &serde_json::Value, field: &str) -> Option<i64> {
    let raw = v.get(field)?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Wei decimal string → ETH f64 (display precision only).
fn wei_to_eth_f64(wei: &str) -> Option<f64> {
    let clean: String = wei.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
    let v: f64 = clean.parse().ok()?;
    Some(v / 1e18)
}

fn parse_stage(v: &serde_json::Value) -> Option<CalendarStage> {
    let stage_type = v.get("stage_type")?.as_str()?.to_string();
    let price_wei = v.get("price").and_then(|p| p.as_str()).map(String::from);
    // Native-token price only: the zero address (or absent currency) means
    // the drop's own chain token. Anything else (USDG, USDC, …) stays wei.
    let native = v
        .get("price_currency_address")
        .and_then(|c| c.as_str())
        .map(|c| {
            let hex = c.strip_prefix("0x").unwrap_or(c);
            hex.chars().all(|ch| ch == '0') || hex.is_empty()
        })
        .unwrap_or(true);
    let price_eth = match (&price_wei, native) {
        (Some(w), true) => wei_to_eth_f64(w),
        _ => None,
    };
    Some(CalendarStage {
        stage_type,
        label: v.get("label").and_then(|l| l.as_str()).map(String::from),
        start_time: parse_iso_unix(v, "start_time"),
        end_time: parse_iso_unix(v, "end_time"),
        price_wei,
        price_eth,
        max_per_wallet: v
            .get("max_per_wallet")
            .and_then(|m| m.as_str())
            .and_then(|m| m.parse().ok()),
        allowlist_wallet_count: v
            .get("allowlist_wallet_count")
            .and_then(|a| a.as_i64()),
        uuid: v.get("uuid").and_then(|u| u.as_str()).map(String::from),
    })
}

/// Partial drop from a list-endpoint item: stages = active + next (whatever
/// is present).
fn parse_list_drop(v: &serde_json::Value) -> Option<CalendarDrop> {
    let slug = v.get("collection_slug")?.as_str()?.to_string();
    let mut stages = Vec::new();
    for key in ["active_stage", "next_stage"] {
        if let Some(s) = v.get(key).and_then(parse_stage) {
            stages.push(s);
        }
    }
    Some(CalendarDrop {
        slug,
        name: v
            .get("collection_name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string(),
        chain: v
            .get("chain")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string(),
        contract: v
            .get("contract_address")
            .and_then(|c| c.as_str())
            .map(String::from),
        image_url: v
            .get("image_url")
            .and_then(|i| i.as_str())
            .map(String::from),
        opensea_url: v
            .get("opensea_url")
            .and_then(|u| u.as_str())
            .map(String::from),
        is_minting: v.get("is_minting").and_then(|m| m.as_bool()).unwrap_or(false),
        drop_type: v
            .get("drop_type")
            .and_then(|d| d.as_str())
            .map(String::from),
        max_supply: None,
        total_supply: None,
        stages,
    })
}

/// Full drop from `GET /drops/{slug}` (stages + supply).
fn parse_detail_drop(v: &serde_json::Value) -> Option<CalendarDrop> {
    let mut d = parse_list_drop(v)?;
    d.max_supply = v
        .get("max_supply")
        .and_then(|s| s.as_str())
        .and_then(|s| s.parse().ok());
    d.total_supply = v
        .get("total_supply")
        .and_then(|s| s.as_str())
        .and_then(|s| s.parse().ok());
    if let Some(arr) = v.get("stages").and_then(|s| s.as_array()) {
        let stages: Vec<CalendarStage> = arr.iter().filter_map(parse_stage).collect();
        if !stages.is_empty() {
            d.stages = stages;
        }
    }
    Some(d)
}

/// Walk one `type` of the list endpoint to exhaustion (or the page cap).
async fn fetch_list_slugs(
    rest: &crate::os_router::OsRest,
    drop_type: &str,
    chains: &[String],
    out: &mut Vec<serde_json::Value>,
) -> Result<()> {
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_LIST_PAGES {
        let mut url = format!("/drops?type={drop_type}&limit=100");
        if !chains.is_empty() {
            let joined = chains
                .iter()
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            if !joined.is_empty() {
                url.push_str(&format!("&chains={joined}"));
            }
        }
        if let Some(c) = &cursor {
            url.push_str(&format!("&cursor={}", urlencode(c)));
        }
        let page = get_json(rest, &url).await?;
        if let Some(arr) = page.get("drops").and_then(|d| d.as_array()) {
            out.extend(arr.iter().cloned());
        }
        cursor = page
            .get("next")
            .and_then(|n| n.as_str())
            .filter(|n| !n.trim().is_empty())
            .map(String::from);
        if cursor.is_none() {
            break;
        }
    }
    Ok(())
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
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

/// Discover drops the curated lists miss: the newest collections per chain,
/// sorted by creation date, probed with the drop-detail endpoint. This is
/// where tonight's micro-launches live — a drop whose public stage starts in
/// an hour appears here hours before OpenSea's `upcoming` list notices it.
/// Hit rate is ~50% on robinhood, ~15-30% elsewhere, so the probe budget is
/// one page of 50 per chain, concurrency-bounded.
pub async fn fetch_new_drop_collections(
    rest: &crate::os_router::OsRest,
    chains: &[String],
    known: &HashSet<String>,
) -> Result<Vec<CalendarDrop>> {
    if chains.is_empty() {
        return Ok(Vec::new());
    }
    let mut candidates: Vec<(String, String)> = Vec::new(); // (chain, slug)
    for chain in chains {
        let chain = chain.trim().to_ascii_lowercase();
        if chain.is_empty() {
            continue;
        }
        let url = format!(
            "/collections?chain={chain}&order_by=created_date&order_direction=desc&limit=50"
        );
        let page = match get_json(rest, &url).await {
            Ok(p) => p,
            Err(_) => continue,
        };
        if let Some(arr) = page.get("collections").and_then(|c| c.as_array()) {
            for c in arr {
                let Some(slug) = c.get("collection").and_then(|s| s.as_str()) else {
                    continue;
                };
                if !known.contains(slug) {
                    candidates.push((chain.clone(), slug.to_string()));
                }
            }
        }
    }

    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(DETAIL_CONCURRENCY * 2));
    let mut set: tokio::task::JoinSet<Option<CalendarDrop>> = tokio::task::JoinSet::new();
    for (chain, slug) in candidates {
        let rest_task = rest.clone();
        let sem = sem.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let detail = get_json(&rest_task, &format!("/drops/{}", urlencode(&slug))).await.ok()?;
            let mut d = parse_detail_drop(&detail)?;
            if d.chain.is_empty() {
                d.chain = chain;
            }
            // Creation-fresh does not mean alive: most new collections are
            // not drops at all (404 → None) or already minted out.
            if !drop_is_actionable(&d, chrono::Utc::now().timestamp()) {
                return None;
            }
            Some(d)
        });
    }
    let mut out = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(Some(d)) = joined {
            out.push(d);
        }
    }
    Ok(out)
}

/// Fetch the whole board — upcoming + featured (curated) and recently_minted
/// (the live firehose, ~100 drops) — enrich unique slugs with the detail
/// endpoint (stages, supply), and scan the newest collections on
/// `discover_chains` for launches the curated lists have not noticed yet.
/// Works with a locked vault: only the API key is needed.
pub async fn fetch_drop_feed(
    rest: &crate::os_router::OsRest,
    list_chains: &[String],
    discover_chains: &[String],
    chain_rpcs: &[(String, String)],
    mut prev_chain_index: std::collections::BTreeMap<String, ChainIndexState>,
) -> Result<CalendarFeed> {
    let mut items = Vec::new();
    for dt in FEED_TYPES {
        fetch_list_slugs(rest, dt, list_chains, &mut items).await?;
    }

    // Dedupe by slug, first occurrence wins (upcoming/featured before the
    // recently-minted firehose).
    let mut seen: HashSet<String> = HashSet::new();
    let mut drops: Vec<CalendarDrop> = Vec::new();
    for v in &items {
        let Some(slug) = v.get("collection_slug").and_then(|s| s.as_str()) else {
            continue;
        };
        if !seen.insert(slug.to_string()) {
            continue;
        }
        if let Some(d) = parse_list_drop(v) {
            drops.push(d);
        }
    }
    // Detail budget goes to what the operator can still act on: live and
    // future drops first, then the already-ended tail.
    let now = chrono::Utc::now().timestamp();
    let mut idx: Vec<usize> = (0..drops.len()).collect();
    idx.sort_by_key(|&i| {
        let d = &drops[i];
        let alive = d.is_minting
            || d.stages.iter().any(|s| s.is_live(now) || s.start_time.map(|t| t > now).unwrap_or(false));
        (!alive, i)
    });
    let slugs: Vec<String> = idx
        .iter()
        .take(MAX_DETAIL_SLUGS)
        .map(|&i| drops[i].slug.clone())
        .collect();

    // Detail pass: fill real stages + supply, a few in flight at a time so a
    // ~100-slug refresh finishes in seconds instead of minutes. A failing
    // detail keeps the list entry (active/next stage) rather than dropping
    // the drop from the board.
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(DETAIL_CONCURRENCY));
    let mut set: tokio::task::JoinSet<Option<(String, CalendarDrop)>> = tokio::task::JoinSet::new();
    for slug in slugs {
        let rest_task = rest.clone();
        let sem = sem.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let detail = get_json(&rest_task, &format!("/drops/{}", urlencode(&slug))).await.ok()?;
            parse_detail_drop(&detail).map(|d| (slug, d))
        });
    }
    while let Some(joined) = set.join_next().await {
        if let Ok(Some((slug, full))) = joined {
            if let Some(slot) = drops.iter_mut().find(|d| d.slug == slug) {
                *slot = full;
            }
        }
    }

    // Board hygiene: keep only what the operator can still act on. The
    // recently-minted firehose is mostly January drops with open-ended
    // public stages and sold-out collections.
    let now = chrono::Utc::now().timestamp();
    drops.retain(|d| drop_is_actionable(d, now));

    // Newest-collection discovery: tonight's launches, found by creation
    // date on the operator's chains before any curated list picks them up.
    let mut known: HashSet<String> = drops.iter().map(|d| d.slug.clone()).collect();
    let mut discovered = fetch_new_drop_collections(rest, discover_chains, &known)
        .await
        .unwrap_or_default();
    for d in &discovered {
        known.insert(d.slug.clone());
    }
    drops.append(&mut discovered);

    // On-chain discovery: SeaDrop mint logs surface a token when its
    // presale mints — hours before the public stage any curated list
    // tracks. Fresh token addresses → collection slug → drop detail.
    let mut chain_index = std::mem::take(&mut prev_chain_index);
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(DETAIL_CONCURRENCY * 2));
    for (chain, rpc) in chain_rpcs {
        let latest = match rpc_block_number(rpc).await {
            Ok(b) if b > 0 => b,
            _ => continue,
        };
        let mut st = chain_index.remove(chain).unwrap_or_default();
        let from = if st.last_block == 0 {
            latest.saturating_sub(BACKFILL_BLOCKS)
        } else {
            st.last_block + 1
        };
        let mut fresh: Vec<String> = Vec::new();
        if from <= latest {
            let memo: HashSet<String> = st.tokens.iter().cloned().collect();
            let (tokens, scanned_upto) = discover_seadrop_tokens(rpc, from, latest).await;
            for addr in tokens {
                if !memo.contains(&addr) {
                    fresh.push(addr);
                }
            }
            let mut new_tokens = fresh.clone();
            new_tokens.extend(st.tokens.iter().cloned());
            new_tokens.truncate(TOKENS_MEMO);
            st.tokens = new_tokens;
            // Advance only over fully scanned blocks: a failed chunk leaves
            // the cursor behind so the next refresh rescans that range.
            st.last_block = scanned_upto;
        } else {
            st.last_block = latest;
        }
        // Resolve + fetch drops for the fresh tokens, a few at a time.
        let mut set: tokio::task::JoinSet<Option<CalendarDrop>> = tokio::task::JoinSet::new();
        for addr in fresh {
            let rest_task = rest.clone();
            let chain = chain.to_string();
            let known = known.clone();
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await.ok()?;
                let slug = resolve_contract_slug(&rest_task, &chain, &addr).await?;
                if known.contains(&slug) {
                    return None;
                }
                let detail = get_json(&rest_task, &format!("/drops/{}", urlencode(&slug)))
                    .await
                    .ok()?;
                let mut d = parse_detail_drop(&detail)?;
                if d.chain.is_empty() {
                    d.chain = chain;
                }
                if !drop_is_actionable(&d, chrono::Utc::now().timestamp()) {
                    return None;
                }
                Some(d)
            });
        }
        while let Some(joined) = set.join_next().await {
            if let Ok(Some(d)) = joined {
                known.insert(d.slug.clone());
                drops.push(d);
            }
        }
        chain_index.insert(chain.to_string(), st);
    }

    drops.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(CalendarFeed {
        fetched_at: chrono::Utc::now().timestamp(),
        drops,
        chain_index,
    })
}

impl CalendarFeed {
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let raw = serde_json::to_string_pretty(self)? + "\n";
        crate::settings::Settings::atomic_write_bytes(path, raw.as_bytes())
    }

    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }
}

// ---------------------------------------------------------------------------
// On-chain discovery (SeaDrop mint logs)
// ---------------------------------------------------------------------------

/// SeaDrop 1.0 implementation — every OpenSea drop mint routes through it.
pub const SEADROP_IMPL: &str = "0x00005EA00Ac477B1030CE78506496e8C2dE24bf5";
/// Mint and stage-config event topics on the SeaDrop impl; `topics[1]` is
/// the token. Config events fire when a creator publishes stages — before
/// the first mint — which is the only pre-launch signal the chain offers.
const MINT_TOPICS: [&str; 7] = [
    // mint family
    "0xe90cf9cc0a552cf52ea6ff74ece0f1c8ae8cc9ad630d3181f55ac43ca076b7d6",
    "0x6486c31f9d664e241acf94ec2541d328f6b9e97257ae16a1d887f296f879719f",
    // stage-config family (verified empirically: same token sets, ~25 new
    // tokens per 11h on robinhood, data carries price/timestamps)
    "0x3e30d8e1f739ea4795c481b21c23f905e938b80339305f3508e43c558e5dead3",
    "0x0c69f21751e800ea5960436c9a94370c7adbf54c733a20a025293fbbe8f16252",
    "0xcaeb4009c05208df426d15ff50b608287b05d21dee1f790552ea451a540a7be0",
    "0xa0295608d25b3033c2e2c41cbac8746c2d08767bcfde6d47fae1ed7ba1d32150",
    // allowlist/stage-publish variant (spectrz, mumoo surfaced only here)
    "0x55a5cfa4bc68ffb9d833b75bf93f6d9c9aadc558dbfa587a9b5bb0ea7d5c38a3",
];
/// eth_getLogs block chunk (public RPCs cap ranges; 10k is widely accepted).
const GETLOGS_CHUNK: u64 = 10_000;
/// First-run backfill depth, assuming ~2s blocks (robinhood/base). Drops
/// are routinely configured days before their stages open — 4 days catches
/// the near horizon without a huge first-run getLogs bill.
const BACKFILL_BLOCKS: u64 = 4 * 24 * 3600 / 2;
/// Token memo cap per chain.
const TOKENS_MEMO: usize = 500;

async fn rpc_call(rpc: &str, method: &str, params: &serde_json::Value) -> Result<serde_json::Value> {
    let resp = client()?
        .post(rpc)
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .send()
        .await
        .with_context(|| format!("rpc {method}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("rpc {method}: HTTP {status} {}", crate::safe_truncate(&text, 160));
    }
    let v: serde_json::Value = serde_json::from_str(&text).context("decode rpc response")?;
    if let Some(err) = v.get("error") {
        bail!("rpc {method}: {}", crate::safe_truncate(&err.to_string(), 160));
    }
    Ok(v["result"].clone())
}

pub async fn rpc_block_number(rpc: &str) -> Result<u64> {
    let r = rpc_call(rpc, "eth_blockNumber", &serde_json::json!([])).await?;
    Ok(u64::from_str_radix(r.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0))
}

/// Distinct token addresses that minted/configured through SeaDrop in
/// `[from, to]`. A drop's presale/team stage mints before the public stage
/// opens, so the token shows up here hours before any curated OpenSea list
/// notices it.
///
/// Returns `(tokens, scanned_upto)`: `scanned_upto` is the last block whose
/// chunk was fully processed. On an RPC error mid-way the cursor stays
/// there, so the next call rescans the failed range instead of silently
/// skipping it forever.
pub async fn discover_seadrop_tokens(rpc: &str, from: u64, to: u64) -> (Vec<String>, u64) {
    let mut seen = std::collections::BTreeSet::new();
    let mut block = from;
    let mut scanned_upto = from.saturating_sub(1);
    while block <= to {
        let end = (block + GETLOGS_CHUNK - 1).min(to);
        let params = serde_json::json!([{
            "address": SEADROP_IMPL,
            "fromBlock": format!("0x{block:x}"),
            "toBlock": format!("0x{end:x}"),
            "topics": [MINT_TOPICS.to_vec()],
        }]);
        match rpc_call(rpc, "eth_getLogs", &params).await {
            Ok(logs) => {
                if let Some(arr) = logs.as_array() {
                    for l in arr {
                        if let Some(tok) = l.get("topics").and_then(|t| t.get(1)).and_then(|t| t.as_str())
                        {
                            // 32-byte topic → 20-byte address
                            if tok.len() == 66 {
                                seen.insert(format!("0x{}", &tok[26..]));
                            }
                        }
                    }
                }
                scanned_upto = end;
            }
            Err(_) => break, // range too big / node limit: retry same range next time
        }
        block = end + 1;
    }
    (seen.into_iter().collect(), scanned_upto)
}

/// Resolve a token contract to its OpenSea collection slug.
pub async fn resolve_contract_slug(rest: &crate::os_router::OsRest, chain: &str, address: &str) -> Option<String> {
    let url = format!("/chain/{chain}/contract/{}", urlencode(address));
    let v = get_json(rest, &url).await.ok()?;
    v.get("collection").and_then(|c| c.as_str()).map(String::from)
}

// ---------------------------------------------------------------------------
// Snapshot (WL scan results)
// ---------------------------------------------------------------------------

/// One wallet's last verdict for a drop, so re-scans only pay for unknowns.
///
/// `stages` keys are the stage label (or type when unlabelled) for every
/// non-public stage the wallet was checked against; the value is the
/// per-stage eligible flag. `ok=false` means the check itself failed —
/// silence, not "not eligible".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WalletVerdict {
    pub ok: bool,
    /// Any non-public stage eligible for this wallet.
    pub eligible: bool,
    #[serde(default)]
    pub stages: std::collections::BTreeMap<String, bool>,
    /// Unix seconds of the check.
    pub at: i64,
}

/// Per-stage wallet counts for one scanned drop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CalendarStageStatus {
    pub stage_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    pub eligible: usize,
    pub not_eligible: usize,
    pub unknown: usize,
    /// At least one vault wallet is ELIGIBLE on this stage.
    pub hit: bool,
}

/// One drop's scan result inside the snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CalendarSnapshotEntry {
    pub slug: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub chain: String,
    /// Unix seconds.
    pub scanned_at: i64,
    pub wallets: usize,
    /// Wallets eligible on at least one gated stage.
    pub eligible_wallets: usize,
    /// Wallets whose check errored (unknown, not "not eligible").
    pub error_wallets: usize,
    #[serde(default)]
    pub stages: Vec<CalendarStageStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
    /// True when sample mode stopped after the probe batch found no
    /// eligible wallet — most of the vault was deliberately not checked.
    #[serde(default)]
    pub sampled: bool,
    /// address(lower) → last verdict. Fresh entries are reused by re-scans
    /// (see `fresh_verdicts`); the map is compact enough for hundreds of
    /// wallets × dozens of drops.
    #[serde(default)]
    pub wallet_verdicts: std::collections::BTreeMap<String, WalletVerdict>,
}

/// `results/calendar/snapshot.json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CalendarSnapshot {
    /// Unix seconds of the last completed scan pass.
    pub last_scan_at: i64,
    #[serde(default)]
    pub interval_hours: u32,
    pub entries: Vec<CalendarSnapshotEntry>,
}

impl CalendarSnapshot {
    /// Replace the entry for `slug` (or append), keeping other slugs' results.
    pub fn upsert(&mut self, entry: CalendarSnapshotEntry) {
        match self.entries.iter_mut().find(|e| e.slug == entry.slug) {
            Some(slot) => *slot = entry,
            None => self.entries.push(entry),
        }
        self.entries.sort_by(|a, b| a.slug.cmp(&b.slug));
    }

    pub fn get(&self, slug: &str) -> Option<&CalendarSnapshotEntry> {
        self.entries.iter().find(|e| e.slug == slug)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = serde_json::to_string_pretty(self)? + "\n";
        crate::settings::Settings::atomic_write_bytes(path, raw.as_bytes())
    }

    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }
}

/// Aggregate a multi-wallet eligibility report into a snapshot entry.
///
/// PUBLIC_SALE rows never count as WL. A wallet whose check errored counts
/// into `error_wallets` and nowhere else — silence is not "not eligible".
pub fn snapshot_entry_from_report(
    name: &str,
    chain: &str,
    report: &crate::api::WalletEligibilityReport,
    scanned_at: i64,
    cancelled: bool,
) -> CalendarSnapshotEntry {
    use crate::api::{StageRow, WalletEligibilityRow, is_wl_eligible_stage_row};

    fn stage_key(s: &StageRow) -> String {
        let label = s.label.trim();
        if label.is_empty() {
            s.stage_type.clone()
        } else {
            label.to_string()
        }
    }

    let mut order: Vec<String> = Vec::new();
    let mut eligible: std::collections::HashMap<String, usize> = Default::default();
    let mut not: std::collections::HashMap<String, usize> = Default::default();
    let mut unknown: std::collections::HashMap<String, usize> = Default::default();
    let mut starts: std::collections::HashMap<String, Option<i64>> = Default::default();
    let mut types: std::collections::HashMap<String, String> = Default::default();
    let mut hit: std::collections::HashMap<String, bool> = Default::default();

    let mut wallets = 0usize;
    let mut eligible_wallets = 0usize;
    let mut error_wallets = 0usize;

    let mut touch = |w: &WalletEligibilityRow| {
        for s in &w.stages {
            if crate::api::is_public_sale_stage_type(&s.stage_type) {
                continue;
            }
            let key = stage_key(s);
            if !order.contains(&key) {
                order.push(key.clone());
                types.insert(key.clone(), s.stage_type.clone());
                starts.insert(key.clone(), s.start_time.filter(|t| *t > 0));
            }
            if is_wl_eligible_stage_row(s) {
                *eligible.entry(key.clone()).or_insert(0) += 1;
                hit.insert(key.clone(), true);
            } else if w.ok {
                let e = s.eligible.to_ascii_lowercase();
                if e.contains("not") || e.contains("public") || e.contains("ineligible") {
                    *not.entry(key.clone()).or_insert(0) += 1;
                } else {
                    *unknown.entry(key.clone()).or_insert(0) += 1;
                }
            }
        }
    };

    for w in &report.wallets {
        wallets += 1;
        if !w.ok {
            error_wallets += 1;
            continue;
        }
        if !w.eligible_labels.is_empty() {
            eligible_wallets += 1;
        }
        touch(w);
    }

    let stages = order
        .into_iter()
        .map(|key| CalendarStageStatus {
            stage_type: types.remove(&key).unwrap_or_default(),
            label: if key.is_empty() { None } else { Some(key.clone()) },
            start_time: starts.remove(&key).flatten(),
            eligible: eligible.remove(&key).unwrap_or(0),
            not_eligible: not.remove(&key).unwrap_or(0),
            unknown: unknown.remove(&key).unwrap_or(0),
            hit: hit.remove(&key).unwrap_or(false),
        })
        .collect();

    CalendarSnapshotEntry {
        slug: report.slug.clone(),
        name: name.to_string(),
        chain: chain.to_string(),
        scanned_at,
        wallets,
        eligible_wallets,
        error_wallets,
        stages,
        error: None,
        cancelled,
        sampled: false,
        wallet_verdicts: Default::default(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{StageRow, WalletEligibilityReport, WalletEligibilityRow};

    const LIST_PAGE: &str = r#"{
        "drops": [
            {
                "chain": "ethereum",
                "collection_name": "Cool Cats",
                "collection_slug": "cool-cats",
                "contract_address": "0xabc",
                "drop_type": "seadrop_v1_erc721",
                "is_minting": false,
                "opensea_url": "https://opensea.io/collection/cool-cats",
                "image_url": "https://i.seadn.io/s/abc.png",
                "next_stage": {
                    "allowlist_wallet_count": 1200,
                    "end_time": "2026-09-12T12:00:00Z",
                    "label": "Allowlist",
                    "max_per_wallet": "2",
                    "price": "100000000000000000",
                    "price_currency_address": "0x0000000000000000000000000000000000000000",
                    "stage_type": "allowlist_sale",
                    "start_time": "2026-09-10T12:00:00Z",
                    "uuid": "u1"
                }
            },
            {
                "chain": "base",
                "collection_slug": "plain-drop",
                "contract_address": "0xdef",
                "drop_type": "seadrop_v1_erc721",
                "is_minting": true,
                "opensea_url": "https://opensea.io/collection/plain-drop",
                "active_stage": {
                    "end_time": "2026-09-09T12:00:00Z",
                    "max_per_wallet": "5",
                    "price": "5000000000000000",
                    "price_currency_address": "0x0000000000000000000000000000000000000000",
                    "stage_type": "public_sale",
                    "start_time": "2026-09-08T12:00:00Z",
                    "uuid": "u2"
                }
            }
        ],
        "next": null
    }"#;

    const DETAIL: &str = r#"{
        "chain": "ethereum",
        "collection_name": "Cool Cats",
        "collection_slug": "cool-cats",
        "contract_address": "0xabc",
        "drop_type": "seadrop_v1_erc721",
        "is_minting": false,
        "opensea_url": "https://opensea.io/collection/cool-cats",
        "max_supply": "10000",
        "total_supply": "1200",
        "stages": [
            {
                "allowlist_wallet_count": 1200,
                "end_time": "2026-09-12T12:00:00Z",
                "label": "Allowlist",
                "max_per_wallet": "2",
                "price": "100000000000000000",
                "price_currency_address": "0x0000000000000000000000000000000000000000",
                "stage_type": "allowlist_sale",
                "start_time": "2026-09-10T12:00:00Z",
                "uuid": "u1"
            },
            {
                "end_time": "2026-09-20T12:00:00Z",
                "max_per_wallet": "5",
                "price": "1500000000000000000",
                "price_currency_address": "0x0000000000000000000000000000000000000000",
                "stage_type": "PUBLIC_SALE",
                "start_time": "2026-09-12T12:00:00Z",
                "uuid": "u2"
            },
            {
                "end_time": "2026-09-22T12:00:00Z",
                "label": "USDG Phase",
                "max_per_wallet": "3",
                "price": "1000000",
                "price_currency_address": "0x70a0F8c0Bd0a792Eea71a3e0e9e0Bd6A7f21c0db",
                "stage_type": "allowlist_sale",
                "start_time": "2026-09-21T12:00:00Z",
                "uuid": "u3"
            }
        ]
    }"#;

    #[test]
    fn list_page_parses_stages_and_prices() {
        let v: serde_json::Value = serde_json::from_str(LIST_PAGE).unwrap();
        let drops: Vec<CalendarDrop> = v["drops"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(parse_list_drop)
            .collect();
        assert_eq!(drops.len(), 2);

        let cc = &drops[0];
        assert_eq!(cc.slug, "cool-cats");
        assert_eq!(cc.chain, "ethereum");
        assert_eq!(cc.stages.len(), 1);
        let s = &cc.stages[0];
        assert!(!s.is_public());
        assert_eq!(s.price_eth, Some(0.1));
        assert_eq!(s.max_per_wallet, Some(2));
        assert_eq!(s.allowlist_wallet_count, Some(1200));
        // 2026-09-10T12:00:00Z
        assert_eq!(s.start_time, Some(1_789_041_600));

        let plain = &drops[1];
        assert!(plain.is_minting);
        assert!(plain.stages[0].is_public());
    }

    #[test]
    fn detail_fills_stages_and_supply() {
        let v: serde_json::Value = serde_json::from_str(DETAIL).unwrap();
        let d = parse_detail_drop(&v).unwrap();
        assert_eq!(d.max_supply, Some(10_000));
        assert_eq!(d.total_supply, Some(1_200));
        assert_eq!(d.stages.len(), 3);
        // Mixed-case PUBLIC_SALE from the detail endpoint still reads public.
        assert!(d.stages[1].is_public());
        // Non-native currency: wei kept, no misleading ETH conversion.
        let usdg = &d.stages[2];
        assert_eq!(usdg.price_wei.as_deref(), Some("1000000"));
        assert_eq!(usdg.price_eth, None);
    }

    #[test]
    fn zero_currency_address_is_native() {
        let v: serde_json::Value = serde_json::from_str(DETAIL).unwrap();
        let d = parse_detail_drop(&v).unwrap();
        assert_eq!(d.stages[0].price_eth, Some(0.1));
    }

    fn row(address: &str, ok: bool, stages: Vec<StageRow>) -> WalletEligibilityRow {
        WalletEligibilityRow {
            address: address.into(),
            ok,
            proxy: String::new(),
            latency_ms: 0,
            error: if ok { None } else { Some("429".into()) },
            stages,
            eligible_labels: Vec::new(),
            not_eligible_labels: Vec::new(),
        }
    }

    fn stage_row(label: &str, stage_type: &str, eligible: &str) -> StageRow {
        StageRow {
            index: 0,
            label: label.into(),
            stage_type: stage_type.into(),
            eligible: eligible.into(),
            price_eth: None,
            max_mintable: None,
            stage_index: None,
            recommended: false,
            start_time: None,
        }
    }

    #[test]
    fn snapshot_counts_eligible_not_and_errors() {
        let report = WalletEligibilityReport {
            slug: "cool-cats".into(),
            chain_id: 1,
            wallets: vec![
                row(
                    "0x1",
                    true,
                    vec![
                        stage_row("Allowlist", "ALLOWLIST_SALE", "eligible"),
                        stage_row("", "PUBLIC_SALE", "eligible"),
                    ],
                ),
                row("0x2", true, vec![stage_row("Allowlist", "ALLOWLIST_SALE", "not eligible")]),
                row("0x3", false, vec![]),
            ],
            export_dir: None,
            export_csv: None,
            export_not_eligible: None,
        };
        // eligible_labels drive eligible_wallets in production; mirror that.
        let mut report = report;
        report.wallets[0].eligible_labels = vec!["Allowlist".into()];
        report.wallets[1].not_eligible_labels = vec!["Allowlist".into()];

        let e = snapshot_entry_from_report("Cool Cats", "ethereum", &report, 42, false);
        assert_eq!(e.slug, "cool-cats");
        assert_eq!(e.wallets, 3);
        assert_eq!(e.eligible_wallets, 1);
        assert_eq!(e.error_wallets, 1);
        // PUBLIC_SALE stage is not part of the WL picture at all.
        assert_eq!(e.stages.len(), 1);
        let s = &e.stages[0];
        assert_eq!(s.label.as_deref(), Some("Allowlist"));
        assert_eq!(s.eligible, 1);
        assert_eq!(s.not_eligible, 1);
        assert_eq!(s.unknown, 0);
        assert!(s.hit);
    }

    #[test]
    fn snapshot_upsert_replaces_only_that_slug() {
        let mut snap = CalendarSnapshot::default();
        snap.upsert(CalendarSnapshotEntry {
            slug: "a".into(),
            name: String::new(),
            chain: String::new(),
            scanned_at: 1,
            wallets: 1,
            eligible_wallets: 0,
            error_wallets: 0,
            stages: vec![],
            error: None,
            cancelled: false,
            sampled: false,
            wallet_verdicts: Default::default(),
        });
        snap.upsert(CalendarSnapshotEntry {
            slug: "b".into(),
            name: String::new(),
            chain: String::new(),
            scanned_at: 2,
            wallets: 2,
            eligible_wallets: 0,
            error_wallets: 0,
            stages: vec![],
            error: None,
            cancelled: false,
            sampled: false,
            wallet_verdicts: Default::default(),
        });
        // Re-scan of "a": b's entry must survive untouched.
        snap.upsert(CalendarSnapshotEntry {
            slug: "a".into(),
            name: String::new(),
            chain: String::new(),
            scanned_at: 3,
            wallets: 9,
            eligible_wallets: 0,
            error_wallets: 0,
            stages: vec![],
            error: None,
            cancelled: false,
            sampled: false,
            wallet_verdicts: Default::default(),
        });
        assert_eq!(snap.entries.len(), 2);
        assert_eq!(snap.get("a").unwrap().scanned_at, 3);
        assert_eq!(snap.get("b").unwrap().scanned_at, 2);
    }

    #[test]
    fn scan_selection_requires_gated_stage_within_horizon() {
        let now = 1_000_000_i64;
        let gated_future = CalendarStage {
            stage_type: "allowlist_sale".into(),
            label: None,
            start_time: Some(now + 3 * 3600),
            end_time: Some(now + 10 * 3600),
            price_wei: None,
            price_eth: None,
            max_per_wallet: None,
            allowlist_wallet_count: Some(10),
            uuid: None,
        };
        let gated_far = CalendarStage {
            start_time: Some(now + 30 * 24 * 3600),
            ..gated_future.clone()
        };
        let gated_live = CalendarStage {
            start_time: Some(now - 3600),
            end_time: Some(now + 3600),
            ..gated_future.clone()
        };
        let public_only = CalendarStage {
            stage_type: "PUBLIC_SALE".into(),
            ..gated_future.clone()
        };

        let mk = |stages| CalendarDrop {
            slug: "s".into(),
            name: String::new(),
            chain: String::new(),
            contract: None,
            image_url: None,
            opensea_url: None,
            is_minting: false,
            drop_type: None,
            max_supply: None,
            total_supply: None,
            stages,
        };

        assert!(drop_needs_scan(&mk(vec![gated_future]), now, 168));
        assert!(drop_needs_scan(&mk(vec![gated_live]), now, 168));
        assert!(!drop_needs_scan(&mk(vec![gated_far]), now, 168));
        assert!(!drop_needs_scan(&mk(vec![public_only.clone()]), now, 168));
        // No stage info but minting live: worth a look.
        assert!(!drop_needs_scan(&mk(vec![]), now, 168));
        let mut minting = mk(vec![public_only]);
        minting.is_minting = true;
        // Public-only live drop stays out of WL scans (spec: PUBLIC_SALE ≠ WL).
        assert!(!drop_needs_scan(&minting, now, 168));
    }

    #[test]
    fn feed_roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!("minter-cal-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("calendar_feed.json");
        let feed = CalendarFeed {
            fetched_at: 17,
            chain_index: Default::default(),
            drops: vec![CalendarDrop {
                slug: "x".into(),
                name: "X".into(),
                chain: "base".into(),
                contract: None,
                image_url: None,
                opensea_url: None,
                is_minting: true,
                drop_type: None,
                max_supply: None,
                total_supply: None,
                stages: vec![],
            }],
        };
        feed.save(&path).unwrap();
        let back = CalendarFeed::load(&path).unwrap();
        assert_eq!(back.fetched_at, 17);
        assert_eq!(back.drops.len(), 1);
        assert_eq!(back.drops[0].slug, "x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!("minter-calsnap-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("results/calendar/snapshot.json");
        let mut snap = CalendarSnapshot {
            last_scan_at: 5,
            interval_hours: 6,
            entries: vec![],
        };
        snap.upsert(CalendarSnapshotEntry {
            slug: "z".into(),
            name: "Z".into(),
            chain: "ethereum".into(),
            scanned_at: 5,
            wallets: 2,
            eligible_wallets: 1,
            error_wallets: 0,
            stages: vec![CalendarStageStatus {
                stage_type: "allowlist_sale".into(),
                label: Some("AL".into()),
                start_time: Some(9),
                eligible: 1,
                not_eligible: 1,
                unknown: 0,
                hit: true,
            }],
            error: None,
            cancelled: false,
            sampled: false,
            wallet_verdicts: Default::default(),
        });
        snap.save(&path).unwrap();
        let back = CalendarSnapshot::load(&path).unwrap();
        assert_eq!(back.interval_hours, 6);
        assert_eq!(back.entries[0].slug, "z");
        assert_eq!(back.entries[0].stages[0].eligible, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn actionable_board_excludes_sold_out_and_ended() {
        let now = 1_000_000_i64;
        let live = CalendarStage {
            stage_type: "public_sale".into(),
            label: None,
            start_time: Some(now - 3600),
            end_time: Some(now + 3600),
            price_wei: None,
            price_eth: None,
            max_per_wallet: None,
            allowlist_wallet_count: None,
            uuid: None,
        };
        let ended = CalendarStage {
            start_time: Some(now - 10 * 3600),
            end_time: Some(now - 3600),
            ..live.clone()
        };
        let future = CalendarStage {
            start_time: Some(now + 3600),
            end_time: Some(now + 2 * 3600),
            ..live.clone()
        };
        // January drop: public stage with no end ever set.
        let open_ended = CalendarStage {
            end_time: None,
            ..live.clone()
        };
        let mk = |stages, minting, max, total| CalendarDrop {
            slug: "s".into(),
            name: String::new(),
            chain: String::new(),
            contract: None,
            image_url: None,
            opensea_url: None,
            is_minting: minting,
            drop_type: None,
            max_supply: max,
            total_supply: total,
            stages,
        };
        assert!(drop_is_actionable(&mk(vec![live.clone()], false, None, None), now));
        assert!(drop_is_actionable(&mk(vec![future.clone()], false, None, None), now));
        assert!(drop_is_actionable(&mk(vec![], true, None, None), now));
        assert!(!drop_is_actionable(&mk(vec![ended.clone()], false, None, None), now));
        // Open-ended stage: alive only while supply lasts.
        assert!(drop_is_actionable(&mk(vec![open_ended.clone()], false, Some(100), Some(10)), now));
        assert!(
            !drop_is_actionable(&mk(vec![open_ended], false, Some(100), Some(100)), now),
            "sold out with an open-ended stage is still noise"
        );
        // No stages, not minting, unknown supply: a detail that never loaded — drop it.
        assert!(!drop_is_actionable(&mk(vec![], false, None, None), now));
        // max_supply = 0 means unbounded, not sold out at 0.
        assert!(!drop_sold_out(&mk(vec![], false, Some(0), Some(0))));
        // Open-ended stage with unknown supply (detail never loaded): alive
        // only inside the freshness window.
        let stale = CalendarStage {
            start_time: Some(now - 90 * 24 * 3600),
            end_time: None,
            ..live.clone()
        };
        let fresh_open = CalendarStage {
            start_time: Some(now - 24 * 3600),
            end_time: None,
            ..live.clone()
        };
        let no_start = CalendarStage {
            start_time: None,
            end_time: None,
            ..live.clone()
        };
        assert!(!drop_is_actionable(&mk(vec![stale], false, None, None), now));
        assert!(drop_is_actionable(&mk(vec![fresh_open], false, None, None), now));
        assert!(!drop_is_actionable(&mk(vec![no_start], false, None, None), now));
        // Same stages, supply known: window does not apply, live check rules.
        let old_open = CalendarStage {
            start_time: Some(now - 90 * 24 * 3600),
            end_time: None,
            ..live.clone()
        };
        assert!(drop_is_actionable(&mk(vec![old_open], false, Some(100), Some(10)), now));
    }

    #[test]
    fn urlencode_keeps_cursor_safe() {
        assert_eq!(urlencode("abcXYZ09-_.~"), "abcXYZ09-_.~");
        assert_eq!(urlencode("a b/c"), "a%20b%2Fc");
    }
}
