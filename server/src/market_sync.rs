//! MARKET sync engine: the bridge between OpenSea and the local SQLite
//! history. One background task per server, driven by the "active
//! collection" the UI last looked at.
//!
//! Flow (per spec §24, §79): fetch → validate → dedupe-write to SQLite →
//! update in-memory current book → the UI reads `market_chart_data`.
//! The UI never talks to OpenSea for history repaints.
//!
//! Network priority is enforced structurally: buys use their own semaphore
//! (`buy_limit`) and this daemon *pauses* whenever that semaphore is fully
//! occupied, so backfill can never starve a purchase (§72). All fetches go
//! through `os_get`'s process-wide 429 gate, so a `Retry-After` naturally
//! throttles live polls and backfill alike.
//!
//! Gap model (§8–§9): coverage is "we polled successfully up to
//! `coverage_horizon`". Offline stretches become a tail gap
//! `[horizon, now]`; new collections get a leading gap down to the 7-day
//! window floor. Interior holes (app down mid-window) are detected from the
//! per-hour coverage map and repaired newest-first, 24 h holes before older
//! ones, one bounded fetch per tick.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use minter_core::os_market::{
    fetch_collection_activity_since, fetch_collection_ask_depth, fetch_collection_dashboard,
    fetch_collection_depth_bids, fetch_collection_events_backfill, fetch_collection_info,
    OsActivityRow, OsCollectionDashboard,
};
use parking_lot::Mutex;
use rusqlite::params;

use crate::market_agg::{aggregate_levels, aggregate_levels_weighted, BookLevel};
use crate::market_db::{CoverageBucket, MarketDb, MarketEventRow, BACKFILL_MAX_DAYS};
use crate::state::{now_unix, AppState};

/// Live cadence (seconds) — deliberately slower than the OS Buy book poll;
/// this is the analytics feed, not the execution feed.
const LIVE_EVENTS_SECS: i64 = 15;
/// Page budget for one live-sync pass (audit B3): 6 pages × 100 events per
/// tick, newest→oldest, until the previous cursor is reached. A burst bigger
/// than the budget leaves an honestly-open stretch that the next tick chews
/// further into — never an unbounded loop, never a silently-truncated fetch.
const LIVE_SYNC_MAX_PAGES: usize = 6;
const DASHBOARD_SECS: i64 = 60;
const BIDS_SECS: i64 = 30;
const ASKS_SECS: i64 = 45;
/// Reconnect overlap for the live events fetch (§80).
const LIVE_OVERLAP_SECS: i64 = 120;
/// A tail older than this counts as "we were offline", not "quiet minute".
const OFFLINE_TAIL_SECS: i64 = 20 * 60;
/// Interior holes shorter than this are treated as legitimately quiet hours.
const MIN_INTERIOR_GAP_SECS: i64 = 3 * 3600;
/// Poll-coverage granularity for the last 24 h (P1-6).
pub const FINE_BUCKET_SECS: i64 = 15 * 60;
/// One missing 15-minute mark bucket already counts as an offline stretch
/// (bucket-start distance 900 s): the poller fires every ~15 s, so an
/// unmarked bucket means the app was genuinely not polling for ≥15 min —
/// the common 15 m–2 h offline case the 3-hour hourly heuristic cannot see.
pub const MIN_FINE_GAP_SECS: i64 = 900;
/// Give up on a gap after this many no-progress attempts (it stays visible
/// as partial coverage; we never invent data for it).
const MAX_GAP_ATTEMPTS: u32 = 4;
const RETENTION_PERIOD_SECS: i64 = 24 * 3600;

/// A missing range to repair. `high_priority` = touches the last 24 h.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gap {
    pub start: i64,
    pub end: i64,
    pub high_priority: bool,
}

/// Pure gap detection over the coverage map.
///
/// Coverage here means **event** coverage — the floor series is dense (one
/// fetch covers 7 days) and would mask real event holes. `horizon` is the
/// sync-state "we polled successfully up to here" mark; it rescues quiet
/// collections from phantom gaps (no sales ≠ missing data while we polled).
///
/// * interior holes: event-empty runs ≥ 3 h strictly between event-covered
///   buckets — includes offline stretches bounded by newer data (§8);
/// * tail gap: `[coverage_horizon, now]` when the last successful poll is
///   older than [`OFFLINE_TAIL_SECS`] (§89);
/// * leading gap: from the 7-day window floor up to the first event-covered
///   bucket — the initial-backfill frontier of a new collection.
///
/// Sorted 24 h-first, then newest-first, so the repair order matches §7.
///
/// `min_gap_secs` adapts the hole threshold to the bucket granularity:
/// hourly event coverage uses [`MIN_INTERIOR_GAP_SECS`] (3 h — quiet hours
/// are not holes), the 15-minute poll-coverage pass uses
/// [`MIN_FINE_GAP_SECS`] (a missing mark bucket means the poller was
/// genuinely absent; a quiet-but-polled collection stays covered).
///
/// `bucket_secs` is the granularity of `buckets` (3600 hourly, 900 fine):
/// the offline-tail anchor extends by exactly one bucket past the last
/// covered one — a hardcoded hour on the fine pass could mask up to 45
/// minutes of offline tail.
pub fn detect_gaps(buckets: &[CoverageBucket], horizon: i64, now: i64) -> Vec<Gap> {
    detect_gaps_with(buckets, horizon, now, MIN_INTERIOR_GAP_SECS, 3600)
}

pub fn detect_gaps_with(
    buckets: &[CoverageBucket],
    horizon: i64,
    now: i64,
    min_gap_secs: i64,
    bucket_secs: i64,
) -> Vec<Gap> {
    let mut gaps: Vec<Gap> = Vec::new();
    let hi = |end: i64| end > now - 24 * 3600;
    // The window floor is the FIRST bucket handed in: the hourly pass
    // spans the 7-day floor, the fine pass only the last 24 h — a missing
    // mark before the fine window belongs to the hourly view, not a "gap".
    let window_start = buckets
        .first()
        .map(|b| b.hour)
        .unwrap_or(now - BACKFILL_MAX_DAYS * 86_400);
    // Covered = events OR a poll heartbeat mark: a verified-quiet or
    // verified-empty bucket is not a hole.
    let covered = |b: &CoverageBucket| b.events > 0 || b.marks > 0;

    // Interior holes between the first and last covered bucket.
    let covered_list: Vec<&CoverageBucket> = buckets.iter().filter(|b| covered(b)).collect();
    if covered_list.len() >= 2 {
        let first = covered_list[0];
        let last = covered_list[covered_list.len() - 1];
        let mut run_start: Option<i64> = None;
        for b in buckets {
            if b.hour < first.hour || b.hour > last.hour {
                continue;
            }
            if covered(b) {
                if let Some(start) = run_start.take() {
                    if b.hour - start >= min_gap_secs {
                        gaps.push(Gap {
                            start,
                            end: b.hour,
                            high_priority: hi(b.hour),
                        });
                    }
                }
            } else if run_start.is_none() {
                run_start = Some(b.hour);
            }
        }
    }

    // Leading frontier: no coverage until well into the window.
    if let Some(first) = covered_list.first() {
        if first.hour - window_start >= min_gap_secs {
            gaps.push(Gap {
                start: window_start,
                end: first.hour,
                high_priority: hi(first.hour),
            });
        }
    }

    // Offline tail from the sync horizon.
    let tail_anchor = covered_list
        .last()
        .map(|b| b.hour + bucket_secs)
        .unwrap_or(horizon)
        .max(horizon);
    if tail_anchor > 0 && now - tail_anchor > OFFLINE_TAIL_SECS {
        gaps.push(Gap {
            start: (tail_anchor - LIVE_OVERLAP_SECS).max(window_start),
            end: now,
            high_priority: true,
        });
    }

    gaps.sort_by(|a, b| {
        b.high_priority
            .cmp(&a.high_priority)
            .then(b.end.cmp(&a.end))
    });
    gaps
}

/// The in-memory *current* order book + freshest stats per collection.
/// Historical series live in SQLite; only "now" lives here (§75).
#[derive(Debug, Clone, Default)]
pub struct CurrentBook {
    pub asks: Vec<BookLevel>,
    pub bids: Vec<BookLevel>,
    pub listed_count: i64,
    pub floor: Option<f64>,
    pub floor_symbol: String,
    pub volume_symbol: String,
    pub stats: Option<OsCollectionDashboard>,
    pub stats_at: i64,
    pub asks_at: i64,
    pub bids_at: i64,
    pub events_at: i64,
    /// Last error from each stream, for the STALE badge (never wipes data).
    pub last_error: Option<String>,
}

/// Backfill bookkeeping per gap: how many no-progress attempts, and the
/// oldest event time any fetch has paged back to (the frontier). The
/// frontier only moves toward the gap's start — that is what "progress"
/// means for a bounded backward pager.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GapAttempt {
    pub attempts: u32,
    pub frontier: i64,
}

type GapAttempts = HashMap<(i64, i64), GapAttempt>;

pub struct MarketCtx {
    db_cell: Mutex<Option<Arc<MarketDb>>>,
    /// Why the DB is unavailable, when it is (UI shows it; app keeps working).
    pub db_error: Mutex<Option<String>>,
    pub active: Mutex<Option<String>>,
    pub books: Mutex<HashMap<String, CurrentBook>>,
    pub gap_attempts: Mutex<HashMap<String, GapAttempts>>,
    pub last_retention: AtomicI64,
}

impl MarketCtx {
    pub fn new() -> Self {
        Self {
            db_cell: Mutex::new(None),
            db_error: Mutex::new(None),
            active: Mutex::new(None),
            books: Mutex::new(HashMap::new()),
            gap_attempts: Mutex::new(HashMap::new()),
            last_retention: AtomicI64::new(0),
        }
    }

    /// Clone of the DB handle, if it opened.
    pub fn db(&self) -> Option<Arc<MarketDb>> {
        self.db_cell.lock().clone()
    }

    /// Open `minter.db` next to the executable (§4). Failure degrades the
    /// market page but never the app (§70).
    pub fn attach_db(&self, path: &std::path::Path) {
        match MarketDb::open(path) {
            Ok(db) => {
                eprintln!(
                    "market db: {} (schema v{})",
                    db.path().display(),
                    crate::market_db::SCHEMA_VERSION
                );
                *self.db_cell.lock() = Some(Arc::new(db));
            }
            Err(e) => {
                let msg = format!("market db unavailable: {e}");
                eprintln!("{msg}");
                *self.db_error.lock() = Some(msg);
            }
        }
    }

    pub fn watch(&self, slug: &str) {
        let slug = slug.trim().trim_end_matches('/').to_string();
        if slug.is_empty() {
            return;
        }
        let mut active = self.active.lock();
        if active.as_deref() != Some(&slug) {
            *active = Some(slug.clone());
            self.books.lock().entry(slug).or_default();
        }
    }
}

/// Normalize an OpenSea activity row into a stored market event.
/// Execution side comes from the already-computed `kind`
/// (buy = listing taken, fill = accepted offer) — never from UI colors (§32).
pub fn activity_to_event(r: &OsActivityRow) -> MarketEventRow {
    let (event_type, side) = match r.kind.as_str() {
        "buy" => ("sale", "buy"),
        "fill" => ("sale", "sell"),
        "sale" => ("sale", ""),
        k => (k, ""),
    };
    MarketEventRow {
        event_type: event_type.to_string(),
        token_id: r.token_id.to_string(),
        price: if r.price > 0.0 { Some(r.price) } else { None },
        currency: r.symbol.clone(),
        buyer: r.buyer.clone(),
        seller: r.seller.clone(),
        maker: r.from.clone(),
        taker: r.to.clone(),
        tx_hash: r.tx.clone(),
        order_hash: String::new(),
        external_event_id: String::new(),
        side: side.to_string(),
        event_time: r.at,
        received_at: now_unix() as i64,
        event_key: String::new(),
    }
}

/// Level tick for depth aggregation: enough precision for any realistic
/// listing price, coarse enough to collapse float noise.
fn depth_tick(floor: Option<f64>) -> f64 {
    let f = floor.unwrap_or(1.0);
    if f >= 100.0 {
        1.0
    } else if f >= 1.0 {
        0.01
    } else {
        0.001
    }
}

pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        // A breath for the server to bind; retention waits for the first tick.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let mut tick: u64 = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            // §72: a buy in flight owns the network — telemetry stands down.
            if state.buy_limit.available_permits() == 0 {
                continue;
            }
            let now = now_unix() as i64;
            run_retention_once(&state, now);
            let Some(slug) = state.market.active.lock().clone() else {
                continue;
            };
            step(&state, &slug, now, tick).await;
            tick += 1;
        }
    });
}

fn run_retention_once(state: &AppState, now: i64) {
    let Some(db) = state.market.db() else { return };
    let last = state.market.last_retention.load(Ordering::Relaxed);
    if last != 0 && now - last < RETENTION_PERIOD_SECS {
        return;
    }
    state.market.last_retention.store(now, Ordering::Relaxed);
    match db.prune_retention(now) {
        Ok(0) => {}
        Ok(n) => eprintln!(
            "market db: retention pruned {n} rows older than {} days",
            crate::market_db::RETENTION_DAYS
        ),
        Err(e) => eprintln!("market db: retention failed: {e}"),
    }
}

/// One daemon step: at most one *bundle* of fetches per tick, live streams
/// before gap repair. Each sub-step is individually rate-gated by `os_get`.
async fn step(state: &AppState, slug: &str, now: i64, tick: u64) {
    let Some(db) = state.market.db() else { return };
    let rest = {
        let session = state.session.lock();
        session.os_rest()
    };
    let rest = match rest {
        Ok(r) => r,
        Err(_) => return,
    };

    // Resolve/refresh collection identity. Self-heal: rows written by the
    // old stats-wipe bug (or a partial resolve) carry an empty chain or
    // contract — re-resolve those too, not just missing rows (throttled to
    // ~once a minute so a stubbornly-empty API answer cannot hammer it).
    let existing = db.collection(slug).ok().flatten();
    let identity_broken = existing
        .as_ref()
        .is_some_and(|c| c.chain.is_empty() || c.contract.is_empty());
    if existing.is_none() || (identity_broken && tick.is_multiple_of(30)) {
        match fetch_collection_info(&rest, slug).await {
            Ok(info) => {
                let _ = db.upsert_collection(&crate::market_db::CollectionRecord {
                    slug: slug.to_string(),
                    chain: info.chain.clone(),
                    contract: info.contract.clone(),
                    name: info.name.clone(),
                    image_url: info.image_url.clone().unwrap_or_default(),
                    symbol: String::new(),
                    supply: info.total_supply.unwrap_or(0) as i64,
                    royalty: info.royalty_pct,
                    floor_price: None,
                    floor_symbol: String::new(),
                    updated_at: now,
                });
            }
            Err(e) => note_book_error(state, slug, &format!("collection resolve: {e:#}")),
        }
    }

    let mut book = state
        .market
        .books
        .lock()
        .get(slug)
        .cloned()
        .unwrap_or_default();
    let mut fetched = false;

    // 1) Dashboard: stats (60 s TTL here) + authoritative floor series (6 min).
    if book.stats_at < now - DASHBOARD_SECS {
        fetched = true;
        match fetch_collection_dashboard(&rest, slug, Some("seven_days")).await {
            Ok(d) => {
                apply_dashboard(state, &db, slug, &d, now, &mut book);
            }
            Err(e) => {
                // Keep stale stats (§46) — only flag.
                book.last_error = Some(format!("dashboard: {e:#}"));
            }
        }
    }

    // 2) Live events: paginated backwards to the previous cursor (audit B3).
    if book.events_at < now - LIVE_EVENTS_SECS {
        fetched = true;
        let horizon = db
            .sync_state(slug, "events")
            .map(|s| s.coverage_horizon)
            .unwrap_or(0);
        let after = live_after(now, horizon);
        match fetch_collection_activity_since(&rest, slug, after, LIVE_SYNC_MAX_PAGES).await {
            Ok(report) => {
                match store_live_events(&db, slug, now, after, horizon, &report) {
                    Ok(()) => {
                        book.events_at = now;
                        book.last_error = None;
                    }
                    Err(e) => {
                        // Вставка не удалась — горизонт и метка покрытия не сдвигаются,
                        // сегмент остаётся Open, следующий тик повторит fetch.
                        book.last_error = Some(format!("events: {e:#}"));
                    }
                }
            }
            Err(e) => {
                let _ = db.note_sync_attempt(slug, "events", now);
                book.last_error = Some(format!("events: {e:#}"));
            }
        }
    }

    // 3) Bid side of the book (standing offers).
    if book.bids_at < now - BIDS_SECS {
        fetched = true;
        match fetch_collection_depth_bids(&rest, slug).await {
            Ok(levels) => {
                let currency = levels.first().map(|l| l.symbol.clone()).unwrap_or_default();
                let best = levels.first().map(|l| l.price);
                let count = levels.len() as i64;
                let volume: f64 = levels.iter().map(|l| l.price * l.quantity as f64).sum();
                // Quantity-weighted (P2-7): a quantity=10 offer is ten
                // units of bid support at that price, not one.
                let entries: Vec<(f64, i64)> = levels
                    .iter()
                    .map(|l| (l.price, l.quantity as i64))
                    .collect();
                let bids = aggregate_levels_weighted(
                    &entries,
                    &currency,
                    "offer",
                    depth_tick(best.or(book.floor)),
                );
                book.bids = bids;
                book.bids_at = now;
                let _ = db.insert_offer_snapshot(
                    slug,
                    &crate::market_db::OfferSnapshotRow {
                        timestamp: now,
                        best_offer: best,
                        offer_count: count,
                        offer_volume: if volume > 0.0 { Some(volume) } else { None },
                        currency,
                    },
                );
                let _ = db.set_sync_state(slug, "offers", now, now);
            }
            Err(e) => book.last_error = Some(format!("bids: {e:#}")),
        }
    }

    // 4) Ask side of the book (cheapest listings page).
    if book.asks_at < now - ASKS_SECS {
        fetched = true;
        match fetch_collection_ask_depth(&rest, slug).await {
            Ok(rows) => {
                let currency = if book.floor_symbol.is_empty() {
                    "ETH".to_string()
                } else {
                    book.floor_symbol.clone()
                };
                let asks = aggregate_levels(
                    &rows.iter().map(|r| r.price_eth).collect::<Vec<_>>(),
                    &currency,
                    "listing",
                    depth_tick(book.floor),
                );
                book.asks = asks;
                book.asks_at = now;
                let _ = db.set_sync_state(slug, "orderbook", now, now);
            }
            Err(e) => book.last_error = Some(format!("asks: {e:#}")),
        }
    }

    // 5) Gap repair — only when nothing above hit the network this tick, so
    // live data always wins (§72).
    if !fetched && tick.is_multiple_of(2) {
        repair_one_gap(state, &db, &rest, slug, now).await;
    }

    state.market.books.lock().insert(slug.to_string(), book);
}

fn apply_dashboard(
    state: &AppState,
    db: &Arc<MarketDb>,
    slug: &str,
    d: &OsCollectionDashboard,
    now: i64,
    book: &mut CurrentBook,
) {
    // Authoritative floor series → SQLite (dedupe by timestamp+source).
    if !d.floor_history.is_empty() {
        let symbol = d.floor_symbol.clone().unwrap_or_default();
        let pts: Vec<crate::market_db::FloorPointRow> = d
            .floor_history
            .iter()
            .map(|p| crate::market_db::FloorPointRow {
                timestamp: p.at,
                price: p.price,
                currency: symbol.clone(),
                source: "os_series".into(),
                quality: "raw".into(),
            })
            .collect();
        let _ = db.insert_floor_points(slug, &pts);
        let _ = db.set_sync_state(slug, "floor", now, now);
    }
    // Live stats floor point (throttled by the 60 s cadence up top).
    if let Some(fp) = d.floor_price.filter(|f| *f > 0.0) {
        let _ = db.insert_floor_points(
            slug,
            &[crate::market_db::FloorPointRow {
                timestamp: now,
                price: fp,
                currency: d.floor_symbol.clone().unwrap_or_default(),
                source: "stats".into(),
                quality: "raw".into(),
            }],
        );
    }
    // Listing snapshot: only when the count moved or ≥30 s since the last
    // one. `None` means "OpenSea did not report the count" — it is NOT a
    // real 0 and must never reach SQLite as a fact (audit: fake zeros
    // dropped the Listings pane to 0 while the header showed 183).
    if let Some(count) = d.listed {
        let snap = crate::market_db::ListingSnapshotRow {
            timestamp: now,
            listed_count: count as i64,
            floor: d.floor_price.filter(|f| *f > 0.0),
        };
        let last = db.last_listing_snapshot(slug).ok().flatten();
        let due = match &last {
            Some(l) => l.listed_count != snap.listed_count || now - l.timestamp >= 30,
            None => true,
        };
        if due {
            let _ = db.insert_listing_snapshot(slug, &snap);
            let _ = db.set_sync_state(slug, "listings", now, now);
        }
    }
    // Patch ONLY the market stats — a full upsert here used to wipe the
    // resolved chain/contract/royalty with empty defaults (P0-1).
    let _ = db.update_collection_market_stats(
        slug,
        d.floor_price.filter(|f| *f > 0.0),
        d.floor_symbol.as_deref().unwrap_or(""),
        now,
    );
    book.stats = Some(d.clone());
    book.stats_at = now;
    // Missing count is not a fact: keep the last known value.
    if let Some(count) = d.listed {
        book.listed_count = count as i64;
    }
    book.floor = d.floor_price.filter(|f| *f > 0.0).or(book.floor);
    if let Some(sym) = d.floor_symbol.as_deref().filter(|s| !s.is_empty()) {
        book.floor_symbol = sym.to_string();
    }
    if let Some(sym) = d.volume_symbol.as_deref().filter(|s| !s.is_empty()) {
        book.volume_symbol = sym.to_string();
    }
    state
        .market
        .books
        .lock()
        .entry(slug.to_string())
        .or_default()
        .merge_freshness(book);
}

fn note_book_error(state: &AppState, slug: &str, msg: &str) {
    state
        .market
        .books
        .lock()
        .entry(slug.to_string())
        .or_default()
        .last_error = Some(msg.to_string());
}

impl CurrentBook {
    fn merge_freshness(&mut self, other: &CurrentBook) {
        self.stats = other.stats.clone();
        self.stats_at = other.stats_at;
        self.listed_count = other.listed_count;
        self.floor = other.floor;
        if !other.floor_symbol.is_empty() {
            self.floor_symbol = other.floor_symbol.clone();
        }
        if !other.volume_symbol.is_empty() {
            self.volume_symbol = other.volume_symbol.clone();
        }
    }
}

/// Combined gap view for a collection: the last 24 h at 15-minute
/// poll-coverage granularity (a quiet-but-polled market is covered, a
/// 15 m–2 h offline stretch is a gap), plus the 7-day hourly event view for
/// everything older. High-priority (≤24 h) first, then newest-first.
pub fn collection_gaps(db: &Arc<MarketDb>, slug: &str, now: i64) -> Vec<Gap> {
    let mut gaps: Vec<Gap> = Vec::new();
    let horizon = db
        .sync_state(slug, "events")
        .map(|s| s.coverage_horizon)
        .unwrap_or(0);

    // Fine pass: last 24 h of 15-minute buckets, covered = poll mark OR an
    // event INSIDE that exact 15-minute bucket. The old pass smeared hourly
    // event coverage across all four fine buckets of the hour — one sale at
    // 20:05 "covered" 20:15–20:45 and masked a real offline stretch.
    let fine_start = align_fine(now - 24 * 3600);
    if let Ok(marks) = db.coverage_marks(slug, fine_start, now) {
        let mark_set: std::collections::HashSet<i64> = marks.into_iter().collect();
        let ev_counts = db
            .event_buckets(slug, fine_start, now, FINE_BUCKET_SECS)
            .unwrap_or_default();
        let mut buckets: Vec<CoverageBucket> = Vec::new();
        let mut t = fine_start;
        let mut idx = 0usize;
        while t <= now {
            buckets.push(CoverageBucket {
                hour: t,
                events: ev_counts.get(idx).copied().unwrap_or(0),
                marks: mark_set.contains(&t) as i64,
            });
            t += FINE_BUCKET_SECS;
            idx += 1;
        }
        gaps.extend(detect_gaps_with(
            &buckets,
            horizon,
            now,
            MIN_FINE_GAP_SECS,
            FINE_BUCKET_SECS,
        ));
    }

    // Hourly pass: full 7-day window; keep only gaps that end before the
    // fine window starts (the fine pass owns the last 24 h).
    let window_start = now - BACKFILL_MAX_DAYS * 86_400;
    if let Ok(hb) = db.coverage_buckets(slug, align_hour(window_start), align_hour(now)) {
        gaps.extend(
            detect_gaps(&hb, horizon, now)
                .into_iter()
                .filter(|g| g.end <= fine_start),
        );
    }

    gaps.sort_by(|a, b| {
        b.high_priority
            .cmp(&a.high_priority)
            .then(b.end.cmp(&a.end))
    });
    gaps
}

fn align_fine(t: i64) -> i64 {
    t - t.rem_euclid(FINE_BUCKET_SECS)
}

/// Pure window computation for a targeted gap fetch (P1-5): page ONLY the
/// historical interval `[gap.start - overlap, gap.end + overlap]`, never
/// from an old gap all the way to now.
pub fn gap_fetch_window(gap: &Gap, now: i64) -> (i64, i64) {
    let window_start = now - BACKFILL_MAX_DAYS * 86_400;
    let after = (gap.start - LIVE_OVERLAP_SECS).max(window_start);
    let before = gap.end.saturating_add(LIVE_OVERLAP_SECS).min(now);
    (after, before.max(after))
}

/// Attempt to repair the highest-priority gap with one bounded fetch.
async fn repair_one_gap(
    state: &AppState,
    db: &Arc<MarketDb>,
    rest: &minter_core::os_router::OsRest,
    slug: &str,
    now: i64,
) {
    let gaps = collection_gaps(db, slug, now);
    let Some(gap) = gaps.into_iter().next() else {
        return;
    };

    let key = (gap.start, gap.end);
    let prev = state
        .market
        .gap_attempts
        .lock()
        .entry(slug.to_string())
        .or_default()
        .get(&key)
        .copied()
        .unwrap_or_default();
    if prev.attempts >= MAX_GAP_ATTEMPTS {
        return;
    }

    // Targeted window (P1-5): page only [start-overlap, end+overlap], not
    // from the gap all the way to now.
    let (after, before) = gap_fetch_window(&gap, now);
    match fetch_collection_events_backfill(rest, slug, after, Some(before)).await {
        Ok(report) => {
            let mut rows: Vec<MarketEventRow> = report
                .sales
                .iter()
                .map(|s| MarketEventRow {
                    event_type: "sale".into(),
                    token_id: s.token_id.to_string(),
                    price: Some(s.price_eth),
                    currency: s.symbol.clone(),
                    buyer: s.buyer.clone(),
                    seller: s.seller.clone(),
                    tx_hash: s.tx.clone(),
                    side: match s.kind.as_str() {
                        "buy" => "buy".into(),
                        "fill" => "sell".into(),
                        _ => String::new(),
                    },
                    event_time: s.at,
                    received_at: now,
                    ..Default::default()
                })
                .collect();
            rows.extend(report.listings.iter().map(|l| MarketEventRow {
                event_type: "listing".into(),
                token_id: l.token_id.to_string(),
                price: Some(l.price_eth),
                event_time: l.at,
                received_at: now,
                ..Default::default()
            }));
            // Offers are part of the tape: a gap repaired without them
            // would keep a permanent hole in offer history (the live feed
            // only covers the window it witnessed). BEST-EFFORT: coverage
            // buckets are type-agnostic, so once sales/listings land in
            // this window the gap disappears even if offers hit their
            // budget — nothing re-triggers an offers-only fetch. Token-less
            // collection offers are skipped by the parser, same as every
            // other feed.
            rows.extend(report.offers.iter().map(|o| MarketEventRow {
                event_type: "offer".into(),
                token_id: o.token_id.to_string(),
                price: if o.price_eth > 0.0 {
                    Some(o.price_eth)
                } else {
                    None
                },
                currency: o.symbol.clone(),
                // Offer maker parses into `buyer` (they bid to buy).
                maker: o.buyer.clone(),
                event_time: o.at,
                received_at: now,
                ..Default::default()
            }));
            let _ = db.insert_events(slug, &rows);
            // Progress only counts when the fetch actually worked on THIS
            // gap (see is_gap_progress) — unrelated newer inserts never
            // reset the attempt counter.
            let fetched_times: Vec<i64> = rows.iter().map(|r| r.event_time).collect();
            let stored_in_gap = count_events_in_range(db, slug, gap.start, gap.end).unwrap_or(0);
            let in_fetched = fetched_times
                .iter()
                .any(|&t| t >= gap.start && t <= gap.end);
            if report.complete && stored_in_gap == 0 && !in_fetched {
                // Verified-empty gap: pagination walked the whole window and
                // found NOTHING inside — the interval is provably quiet, not
                // a hole. Mark it covered so it stops being retried (the
                // old heuristic could never distinguish "empty" from
                // "failed" and bumped the attempt counter forever).
                let _ = db.mark_coverage_range(slug, gap.start, gap.end);
                record_gap_progress(&state.market, slug, key, gap.start);
                return;
            }
            let oldest_fetched = fetched_times.iter().copied().min().unwrap_or(0);
            if is_gap_progress(&gap, &fetched_times, stored_in_gap, prev.frontier) {
                record_gap_progress(&state.market, slug, key, oldest_fetched);
            } else {
                bump_gap_attempt(&state.market, slug, key);
            }
        }
        Err(_) => {
            let _ = db.note_sync_attempt(slug, "events", now);
            bump_gap_attempt(&state.market, slug, key);
        }
    }
}

/// Pure gap-progress decision. A fetch counts as progress on `[start, end]`
/// only when:
///
/// * returned **or** stored events actually intersect the gap, or
/// * the fetch paged back at least to the gap's covered edge (`end`) AND
///   its oldest event moved the stored frontier meaningfully toward
///   `start` (> 60 s further than any previous attempt).
///
/// A dense collection where the bounded pages only ever return events NEWER
/// than the gap therefore makes no progress — the attempt counter climbs
/// and the gap is left honestly open instead of being retried forever.
fn is_gap_progress(gap: &Gap, fetched: &[i64], stored_in_gap: i64, prev_frontier: i64) -> bool {
    if stored_in_gap > 0 {
        return true;
    }
    if fetched.iter().any(|&t| t >= gap.start && t <= gap.end) {
        return true;
    }
    match fetched.iter().copied().min() {
        Some(oldest) => oldest <= gap.end && (prev_frontier == 0 || oldest < prev_frontier - 60),
        None => false,
    }
}

fn count_events_in_range(
    db: &Arc<MarketDb>,
    slug: &str,
    start: i64,
    end: i64,
) -> rusqlite::Result<i64> {
    let conn = db.conn_lock();
    conn.query_row(
        "SELECT COUNT(*) FROM market_events WHERE collection_key=?1 AND event_time>=?2 AND event_time<=?3",
        params![slug, start, end],
        |r| r.get(0),
    )
}

fn bump_gap_attempt(ctx: &MarketCtx, slug: &str, key: (i64, i64)) {
    ctx.gap_attempts
        .lock()
        .entry(slug.to_string())
        .or_default()
        .entry(key)
        .and_modify(|a| a.attempts += 1)
        .or_insert(GapAttempt {
            attempts: 1,
            frontier: 0,
        });
}

fn record_gap_progress(ctx: &MarketCtx, slug: &str, key: (i64, i64), oldest_fetched: i64) {
    ctx.gap_attempts
        .lock()
        .entry(slug.to_string())
        .or_default()
        .entry(key)
        .and_modify(|a| {
            a.attempts = 0;
            if a.frontier == 0 || (oldest_fetched > 0 && oldest_fetched < a.frontier) {
                a.frontier = oldest_fetched;
            }
        })
        .or_insert(GapAttempt {
            attempts: 0,
            frontier: if oldest_fetched > 0 {
                oldest_fetched
            } else {
                0
            },
        });
}

/// Live cursor for the events fetch (§80): reconnect overlap behind the
/// coverage horizon, bounded to a 15-minute live window and the 7-day
/// backfill floor.
pub fn live_after(now: i64, horizon: i64) -> i64 {
    let base = if horizon > 0 {
        horizon - LIVE_OVERLAP_SECS
    } else {
        now - 900
    };
    base.min(now - 900)
        .max(now - BACKFILL_MAX_DAYS * 86_400)
        .max(0)
}

/// How far event coverage may advance after a live fetch (audit B3).
///
/// The paged range is `[oldest, now]`. It merges with the previous coverage
/// `[.., horizon]` into a complete `[.., now]` only when the fetch reached
/// the cursor (`oldest <= after`), paged past the previous horizon, or the
/// feed was exhausted (nothing left in `[after, now]`). Otherwise — page
/// budget exhausted or a mid-pagination failure — coverage advances only to
/// the oldest event actually paged: the un-fetched stretch `[after, oldest]`
/// stays honestly open and the next tick pages deeper into it.
pub fn live_coverage_horizon(
    after: i64,
    prev_horizon: i64,
    oldest_paged: Option<i64>,
    exhausted: bool,
    now: i64,
) -> i64 {
    if exhausted {
        return now;
    }
    match oldest_paged {
        // Quiet window: we asked the API and it had nothing — covered.
        None => now,
        Some(oldest) => {
            if oldest <= after || (prev_horizon > 0 && oldest <= prev_horizon) {
                now
            } else {
                oldest
            }
        }
    }
}

/// Persist one live-sync report and advance coverage honestly. Split from
/// the network step so the bookkeeping is testable without OpenSea.
fn store_live_events(
    db: &Arc<MarketDb>,
    slug: &str,
    now: i64,
    after: i64,
    prev_horizon: i64,
    report: &minter_core::os_market::OsActivitySyncReport,
) -> rusqlite::Result<()> {
    let events: Vec<MarketEventRow> = report.rows.iter().map(activity_to_event).collect();
    db.insert_events(slug, &events)?;

    let new_horizon =
        live_coverage_horizon(after, prev_horizon, report.oldest, report.complete, now);
    let _ = db.set_sync_state(slug, "events", now, new_horizon);
    // Successful-poll heartbeat (P1-6): a quiet collection with zero sales
    // still counts as covered from this moment on. Data completeness is the
    // horizon's job — the mark only says the poller is alive.
    let _ = db.mark_coverage(slug, now);
    Ok(())
}

fn align_hour(t: i64) -> i64 {
    t - t.rem_euclid(3600)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket(hour: i64, events: i64) -> CoverageBucket {
        CoverageBucket {
            hour,
            events,
            marks: 0,
        }
    }

    fn h(n: i64) -> i64 {
        n * 3600
    }

    /// Full 7-day window of buckets with a coverage function.
    fn window(now: i64, covered: impl Fn(i64) -> bool) -> Vec<CoverageBucket> {
        let start = align_hour(now - BACKFILL_MAX_DAYS * 86_400);
        let mut v = Vec::new();
        let mut t = start;
        while t <= now {
            v.push(bucket(t, covered(t) as i64));
            t += 3600;
        }
        v
    }

    #[test]
    fn continuous_data_has_no_gaps() {
        let now = h(10_000);
        let buckets = window(now, |_| true);
        assert!(detect_gaps(&buckets, now, now).is_empty());
    }

    #[test]
    fn three_hour_offline_gap_is_detected() {
        let now = h(10_000);
        let buckets = window(now, |t| !(h(9_990)..h(9_993)).contains(&t));
        let gaps = detect_gaps(&buckets, now, now);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, h(9_990));
        assert_eq!(gaps[0].end, h(9_993));
        assert!(gaps[0].high_priority, "touches the last 24 h");
    }

    #[test]
    fn multiple_gaps_sorted_24h_first() {
        let now = h(10_000);
        let buckets = window(now, |t| {
            !(h(9_900)..h(9_904)).contains(&t) && !(h(9_990)..h(9_994)).contains(&t)
        });
        let gaps = detect_gaps(&buckets, now, now);
        assert_eq!(gaps.len(), 2, "two interior gaps");
        assert!(gaps[0].high_priority);
        assert!(!gaps[1].high_priority);
        assert!(gaps[0].end > gaps[1].end, "newer gap repaired first");
    }

    #[test]
    fn gap_older_than_window_cannot_exist() {
        let now = h(10_000);
        // One interior hole 3 days back; anything older is outside the
        // window by construction — every detected gap must respect it.
        let buckets = window(now, |t| !(h(9_900)..h(9_904)).contains(&t));
        let gaps = detect_gaps(&buckets, now, now);
        assert_eq!(gaps.len(), 1);
        assert!(gaps[0].start >= now - BACKFILL_MAX_DAYS * 86_400);
        assert!(!gaps[0].high_priority, "~4 days old is background priority");
    }

    #[test]
    fn offline_tail_gap_uses_sync_horizon() {
        let now = h(10_000);
        // Events up to h(9_985), then the app went OFF; just restarted at
        // `now` with no post-restart coverage yet.
        let buckets = window(now, |t| t < h(9_985));
        let horizon = h(9_985);
        let gaps = detect_gaps(&buckets, horizon, now);
        assert_eq!(gaps.len(), 1);
        assert!(gaps[0].high_priority);
        assert!(gaps[0].start <= horizon, "repair overlaps the horizon");
        assert_eq!(gaps[0].end, now);
    }

    #[test]
    fn offline_stretch_bounded_by_newer_data_is_interior_gap() {
        // Off 20:15→20:27-style, already restarted and live again: the
        // missing stretch sits between older and newer coverage.
        let now = h(10_000);
        let buckets = window(now, |t| {
            let hole = h(9_980)..h(9_985);
            !hole.contains(&t)
        });
        let gaps = detect_gaps(&buckets, now, now);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start, h(9_980));
        assert_eq!(gaps[0].end, h(9_985));
    }

    #[test]
    fn short_quiet_hours_are_not_gaps() {
        let now = h(10_000);
        let buckets = window(now, |t| (t / 3600) % 5 != 0);
        assert!(detect_gaps(&buckets, now, now).is_empty());
    }

    #[test]
    fn dense_floor_coverage_does_not_mask_event_holes() {
        let now = h(10_000);
        // Floor series everywhere, but a 4 h event hole remains.
        let buckets = window(now, |_| true)
            .into_iter()
            .map(|mut b| {
                if (h(9_900)..h(9_904)).contains(&b.hour) {
                    b.events = 0;
                }
                b
            })
            .collect::<Vec<_>>();
        let gaps = detect_gaps(&buckets, now, now);
        assert_eq!(gaps.len(), 1, "event hole detected despite floor coverage");
    }

    #[test]
    fn new_collection_leading_gap_is_background_priority() {
        let now = h(10_000);
        // First event coverage 2 days in; the 7-day window floor is a
        // leading gap.
        let buckets = window(now, |t| t >= now - 48 * 3600);
        let gaps = detect_gaps(&buckets, now, now);
        assert_eq!(gaps.len(), 1);
        assert!(!gaps[0].high_priority);
        assert_eq!(gaps[0].end, align_hour(now - 48 * 3600));
    }

    #[test]
    fn gap_fetch_window_targets_only_the_gap_interval() {
        // P1-5: a several-hours-old gap must page ONLY
        // [start-overlap, end+overlap] — never from the gap to now.
        let now = h(10_000);
        let gap = Gap {
            start: h(9_900),
            end: h(9_904),
            high_priority: false,
        };
        let (after, before) = gap_fetch_window(&gap, now);
        assert_eq!(
            after,
            h(9_900) - LIVE_OVERLAP_SECS,
            "fetch starts just before the gap"
        );
        assert_eq!(
            before,
            h(9_904) + LIVE_OVERLAP_SECS,
            "fetch stops just after the gap"
        );
        assert!(before < now, "never pages all the way to now");
        // Clamped to the 7-day window floor.
        let old = Gap {
            start: now - 10 * 24 * 3600,
            end: now - 9 * 24 * 3600,
            high_priority: false,
        };
        let (a, b) = gap_fetch_window(&old, now);
        assert_eq!(a, now - BACKFILL_MAX_DAYS * 86_400);
        assert!(b <= now);
    }

    #[test]
    fn short_offline_gap_detected_via_poll_coverage_marks() {
        // P1-6 acceptance: covered until 20:15, offline, resumed 20:45 ⇒ the
        // missing 30-minute interval is detected and high-priority. The
        // collection is QUIET (zero sales) — marks alone prove coverage.
        let dir = std::env::temp_dir().join(format!("minter-sync-marks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = MarketDb::open(&dir.join("minter.db")).unwrap();
        let slug = "fooms";
        let day = 1_700_000_000i64 - 1_700_000_000i64 % 900;
        let t_2015 = day + 20 * 3600 + 15 * 60;
        let t_2045 = day + 20 * 3600 + 45 * 60;
        let now = t_2045 + 15 * 60;
        // Marks every 5 min until 20:15, NOTHING 20:15→20:45, then marks
        // again from 20:45.
        let mut t = now - 12 * 3600;
        while t <= now {
            if t >= t_2045 || t < t_2015 - 60 {
                db.mark_coverage(slug, t).unwrap();
            }
            t += 5 * 60;
        }
        // No events at all: quiet collection.
        let gaps = collection_gaps(&Arc::new(db), slug, now);
        let short: Vec<&Gap> = gaps.iter().filter(|g| g.start >= t_2015 - 3600).collect();
        assert_eq!(
            short.len(),
            1,
            "the 20:15→20:45 offline stretch is detected: {gaps:?}"
        );
        assert!(short[0].high_priority, "<24h gap is high priority");
        assert!(
            short[0].start <= t_2015,
            "repair overlaps the last covered mark"
        );
        assert!(short[0].end >= t_2045, "repair reaches the resumed mark");
    }

    #[test]
    fn quiet_polled_collection_has_no_gaps() {
        // Marks continuous for the whole 7-day window, zero sales ⇒ no gaps
        // anywhere: the fine pass sees the last 24 h, and the hourly pass
        // counts marks as coverage too (a shorter mark history would leave
        // an honest leading backfill gap for the unmarked days).
        let dir = std::env::temp_dir().join(format!("minter-sync-quiet-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = MarketDb::open(&dir.join("minter.db")).unwrap();
        let slug = "fooms";
        let now = 1_700_000_000i64 - 1_700_000_000i64 % 900;
        let mut t = now - 7 * 86_400 - 3600;
        while t <= now {
            db.mark_coverage(slug, t).unwrap();
            t += 5 * 60;
        }
        let gaps = collection_gaps(&Arc::new(db), slug, now);
        assert!(gaps.is_empty(), "polled-and-quiet is covered: {gaps:?}");
    }

    #[test]
    fn hourly_event_does_not_mask_missing_fine_marks() {
        // The P0 regression this pass fixes: a sale at 20:05 used to cover
        // the WHOLE 20:00 hour in the fine view, hiding an offline stretch
        // 20:15→20:45. Now the event covers only its own 15-minute bucket.
        let dir =
            std::env::temp_dir().join(format!("minter-sync-fineev-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = MarketDb::open(&dir.join("minter.db")).unwrap();
        let slug = "fooms";
        let day = 1_700_000_000i64 - 1_700_000_000i64 % 900;
        let sale_at = day + 20 * 3600 + 5 * 60; // 20:05
        let t_2045 = day + 20 * 3600 + 45 * 60; // 20:45, resumed
        let now = t_2045 + 15 * 60;
        // Marks everywhere EXCEPT the offline stretch 20:15→20:45.
        let mut t = now - 12 * 3600;
        while t <= now {
            if t >= t_2045 || t < day + 20 * 3600 + 15 * 60 - 60 {
                db.mark_coverage(slug, t).unwrap();
            }
            t += 5 * 60;
        }
        // One sale inside the same hour as the offline stretch.
        db.insert_events(
            slug,
            &[MarketEventRow {
                event_type: "sale".into(),
                token_id: "1".into(),
                price: Some(1.0),
                tx_hash: format!("0x{sale_at:x}"),
                event_time: sale_at,
                ..Default::default()
            }],
        )
        .unwrap();
        let gaps = collection_gaps(&Arc::new(db), slug, now);
        let short: Vec<&Gap> = gaps
            .iter()
            .filter(|g| g.start >= day + 20 * 3600 - 3600 && g.end <= day + 21 * 3600)
            .collect();
        assert_eq!(
            short.len(),
            1,
            "the 20:15→20:45 offline stretch must surface despite the 20:05 sale: {gaps:?}"
        );
        assert!(short[0].high_priority);
        assert!(short[0].start >= day + 20 * 3600 + 15 * 60 - 900);
        assert!(short[0].end >= t_2045);
    }

    #[test]
    fn activity_rows_normalize_with_sides_and_dedupe_keys() {
        let row = OsActivityRow {
            kind: "buy".into(),
            token_id: 7,
            price: 1.25,
            symbol: "USDG".into(),
            buyer: "0xb".into(),
            seller: "0xs".into(),
            from: String::new(),
            to: String::new(),
            tx: "0xtx".into(),
            at: 100,
            image_url: None,
            chain: "robinhood".into(),
        };
        let ev = activity_to_event(&row);
        assert_eq!(ev.event_type, "sale");
        assert_eq!(ev.side, "buy");
        assert_eq!(ev.price, Some(1.25));
        assert_eq!(ev.currency, "USDG");
        assert_eq!(ev.tx_hash, "0xtx");
        assert_eq!(
            ev.compute_event_key("fooms"),
            activity_to_event(&row).compute_event_key("fooms")
        );

        let mut offer = row.clone();
        offer.kind = "fill".into();
        offer.price = 0.0;
        let ev2 = activity_to_event(&offer);
        assert_eq!(ev2.side, "sell");
        assert_eq!(ev2.price, None, "zero price is not a fact");
        assert_eq!(ev2.event_type, "sale");
    }

    #[test]
    fn missing_listed_count_is_not_a_zero_snapshot() {
        // Regression: `listed.unwrap_or(0)` wrote OpenSea's "count not
        // reported" as a REAL 0 into listing_snapshots and the live book —
        // the Listings pane crashed to the axis while the header kept the
        // true count. None must keep the previous value and write nothing.
        let state = crate::state::test_state();
        let dir =
            std::env::temp_dir().join(format!("minter-sync-listed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        state.market.attach_db(&dir.join("minter.db"));
        let db = state.market.db().expect("db");
        let now = 1_700_000_000i64;
        let slug = "fooms";

        let mut book = CurrentBook {
            listed_count: 183,
            ..Default::default()
        };
        let d = OsCollectionDashboard {
            slug: slug.into(),
            listed: None,
            ..Default::default()
        };
        apply_dashboard(&state, &db, slug, &d, now, &mut book);
        assert_eq!(book.listed_count, 183, "None keeps the last known count");
        assert!(
            db.last_listing_snapshot(slug).unwrap().is_none(),
            "None must not be written as a 0 fact"
        );

        let mut d2 = d.clone();
        d2.listed = Some(42);
        apply_dashboard(&state, &db, slug, &d2, now + 60, &mut book);
        assert_eq!(book.listed_count, 42);
        assert_eq!(
            db.last_listing_snapshot(slug).unwrap().unwrap().listed_count,
            42
        );
    }

    #[test]
    fn gap_attempts_stop_after_max() {
        let ctx = MarketCtx::new();
        let key = (0, 100);
        for _ in 0..MAX_GAP_ATTEMPTS {
            bump_gap_attempt(&ctx, "fooms", key);
        }
        assert_eq!(
            ctx.gap_attempts.lock().get("fooms").unwrap().get(&key),
            Some(&GapAttempt {
                attempts: MAX_GAP_ATTEMPTS,
                frontier: 0
            })
        );
    }

    #[test]
    fn dense_collection_newer_events_are_not_gap_progress() {
        // Regression (P0-3): a dense collection where the bounded backward
        // pager only ever returns events NEWER than the target gap. The old
        // logic saw "inserted > 0" and reset the attempt counter forever.
        let now = h(10_000);
        // Gap several hours old: [h(9_900), h(9_904)].
        let gap = Gap {
            start: h(9_900),
            end: h(9_904),
            high_priority: true,
        };
        // The API batch: 100 fresh events, ALL strictly newer than the gap.
        let fetched: Vec<i64> = (0..100).map(|i| now - i * 60).collect();
        assert!(fetched.iter().all(|&t| t > gap.end));
        // Nothing stored inside the gap, no frontier yet ⇒ NOT progress.
        assert!(!is_gap_progress(&gap, &fetched, 0, 0));
        // Inserting them changes nothing here: stored intersection counts
        // only events INSIDE [start, end], and these are all outside.
        assert!(!is_gap_progress(&gap, &fetched, 0, 0));
        // Repeating the same no-progress fetch with a recorded frontier at
        // the batch's oldest point must not count either: the frontier did
        // not move toward gap.start.
        let frontier = *fetched.iter().min().unwrap();
        assert!(!is_gap_progress(&gap, &fetched, 0, frontier));
    }

    #[test]
    fn gap_progress_counts_intersection_and_frontier_reach() {
        let gap = Gap {
            start: h(100),
            end: h(104),
            high_priority: false,
        };
        // (a) Events landing INSIDE the gap are progress.
        let hit = vec![h(101), h(150), h(200)];
        assert!(is_gap_progress(&gap, &hit, 0, 0));
        // Stored intersection counts too.
        assert!(is_gap_progress(&gap, &[], 1, 0));
        // (b) Quiet gap: paged PAST the whole gap (oldest < start), first
        // time ⇒ progress via frontier reach.
        let paged_past = vec![h(200), h(99), h(160)];
        assert!(is_gap_progress(&gap, &paged_past, 0, 0));
        // (c) Frontier moved meaningfully deeper toward start ⇒ progress.
        assert!(is_gap_progress(&gap, &paged_past, 0, h(103)));
        // (d) Frontier barely moved (<60 s deeper) ⇒ not progress.
        assert!(!is_gap_progress(&gap, &paged_past, 0, h(99)));
        // (e) Oldest fetched still newer than the gap end ⇒ not progress.
        let short = vec![h(200), h(160)];
        assert!(!is_gap_progress(&gap, &short, 0, 0));
        // (f) Empty batch ⇒ not progress.
        assert!(!is_gap_progress(&gap, &[], 0, 0));
        // (g) record_gap_progress keeps the deeper frontier and resets count.
        let ctx = MarketCtx::new();
        let key = (gap.start, gap.end);
        bump_gap_attempt(&ctx, "fooms", key);
        bump_gap_attempt(&ctx, "fooms", key);
        record_gap_progress(&ctx, "fooms", key, h(99));
        let a = *ctx
            .gap_attempts
            .lock()
            .get("fooms")
            .unwrap()
            .get(&key)
            .unwrap();
        assert_eq!(a.attempts, 0);
        assert_eq!(a.frontier, h(99));
    }

    // ---- audit B3: bounded live pagination to the previous cursor ----------

    fn sync_db(name: &str) -> Arc<MarketDb> {
        let dir =
            std::env::temp_dir().join(format!("minter-sync-live-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(MarketDb::open(&dir.join("minter.db")).unwrap())
    }

    /// The live cursor keeps the reconnect overlap, is bounded to a 15-minute
    /// live window and never precedes the 7-day backfill floor.
    #[test]
    fn live_after_overlaps_the_horizon_and_stays_bounded() {
        let now = 1_700_000_000i64;
        assert_eq!(
            live_after(now, 0),
            now - 900,
            "no horizon: 15-min bootstrap"
        );
        assert_eq!(
            live_after(now, now - 60),
            now - 900,
            "fresh horizon: still the 15-min live window"
        );
        assert_eq!(
            live_after(now, now - 3_600),
            now - 3_600 - LIVE_OVERLAP_SECS,
            "stale horizon: overlap behind it"
        );
        let floor = now - BACKFILL_MAX_DAYS * 86_400;
        assert_eq!(live_after(now, floor - 100_000), floor);
        assert!(live_after(now, -5) >= 0);
    }

    /// Audit B3: a completed fetch (feed exhausted or cursor reached) marks
    /// the whole interval covered.
    #[test]
    fn complete_fetch_advances_coverage_to_now() {
        let now = 1_700_000_000i64;
        assert_eq!(live_coverage_horizon(now - 900, 0, None, true, now), now);
        assert_eq!(
            live_coverage_horizon(now - 900, now - 3_600, Some(now - 3_700), true, now),
            now
        );
        // Quiet window: nothing came back, but we asked — covered.
        assert_eq!(
            live_coverage_horizon(now - 900, now - 3_600, None, false, now),
            now
        );
    }

    /// Audit B3: >50 sales between two polls exceed a small page budget —
    /// the interval must NOT be marked fully covered. Coverage advances only
    /// to the oldest event actually paged, so the next poll resumes there.
    #[test]
    fn burst_larger_than_the_page_budget_leaves_the_interval_open() {
        let now = 1_700_000_000i64;
        let horizon = now - 900;
        let after = horizon - LIVE_OVERLAP_SECS;
        // 60 sales in 5 minutes; the pager only got through the newest 40.
        let oldest_paged = now - 200;
        assert!(oldest_paged > after, "fixture: budget really ran out");
        let new_horizon = live_coverage_horizon(after, horizon, Some(oldest_paged), false, now);
        assert_eq!(new_horizon, oldest_paged, "frontier, not `now`");
        // The next tick's cursor resumes from the frontier — progress is
        // guaranteed because after' = frontier - overlap < frontier.
        let next_after = live_after(now + 15, new_horizon);
        assert!(
            next_after < new_horizon,
            "next pass pages deeper, not in place"
        );
    }

    /// Fresh-horizon subtlety: the live window is 15 minutes but the horizon
    /// is seconds old. A budget-limited page that reaches back past the old
    /// horizon has still covered everything that was missing.
    #[test]
    fn budget_stop_that_reaches_the_old_horizon_is_complete() {
        let now = 1_700_000_000i64;
        let horizon = now - 30;
        let after = now - 900; // fresh horizon ⇒ 15-minute window
        let oldest_paged = now - 400; // did not reach `after`…
        assert!(oldest_paged > after);
        assert!(
            oldest_paged <= horizon,
            "…but did page past the old horizon"
        );
        assert_eq!(
            live_coverage_horizon(after, horizon, Some(oldest_paged), false, now),
            now
        );
    }

    /// End-to-end bookkeeping over a real temp DB (no network): a partial
    /// report (mid-pagination API failure) must insert what it got, refuse to
    /// advance coverage to `now`, and leave the sync state recoverable.
    #[test]
    fn partial_api_failure_inserts_rows_but_not_full_coverage() {
        let db = sync_db("partial-api");
        let slug = "fooms";
        let now = 1_700_000_000i64;
        let horizon = now - 900;
        let after = horizon - LIVE_OVERLAP_SECS;

        let mk = |i: i64| OsActivityRow {
            kind: "buy".into(),
            token_id: i as u64,
            price: 1.0,
            symbol: "ETH".into(),
            buyer: String::new(),
            seller: String::new(),
            from: String::new(),
            to: String::new(),
            tx: format!("0x{i:x}"),
            at: now - 600 + i * 5,
            image_url: None,
            chain: "robinhood".into(),
        };
        // Page 2 of 2 died: 60 sales happened, only the newest 45 arrived.
        let rows: Vec<_> = (0..45).map(mk).collect();
        let oldest = rows.iter().map(|r| r.at).min();
        let report = minter_core::os_market::OsActivitySyncReport {
            rows,
            oldest,
            complete: false,
        };
        let _ = store_live_events(&db, slug, now, after, horizon, &report);

        let stored = db.events(slug, &["sale"], 0, i64::MAX, 1000).unwrap();
        assert_eq!(stored.len(), 45, "the partial tape is kept");
        let s = db.sync_state(slug, "events").unwrap();
        assert_eq!(
            s.coverage_horizon,
            oldest.unwrap(),
            "coverage frontier = oldest paged, NOT now"
        );
        assert_eq!(s.last_success_at, now);
        // And the full-fetch contrast: complete ⇒ horizon = now.
        let _ = store_live_events(
            &db,
            slug,
            now + 15,
            live_after(now + 15, oldest.unwrap()),
            oldest.unwrap(),
            &minter_core::os_market::OsActivitySyncReport {
                rows: vec![mk(100)],
                oldest: Some(mk(100).at),
                complete: true,
            },
        );
        let s2 = db.sync_state(slug, "events").unwrap();
        assert_eq!(s2.coverage_horizon, now + 15);
        assert!(!db.coverage_marks(slug, now - 900, now + 15).unwrap().is_empty());
    }

    /// Audit B3 end-to-end: 120 sales between polls (bigger than 1 page)
    /// with the real budget — store_live_events advances the frontier per
    /// pass and converges to `now` once a pass reaches the cursor.
    #[test]
    fn many_sales_between_polls_converge_over_passes() {
        let db = sync_db("burst");
        let slug = "fooms";
        let t0 = 1_700_000_000i64;
        // 120 sales spread over 10 minutes; page size is 100, so the first
        // pass (budget 6 pages) sees them all and completes. The interesting
        // part is the frontier discipline: simulate a 1-page budget by
        // calling the pure decision the daemon uses.
        let mut rows = Vec::new();
        for i in 0..120i64 {
            rows.push(OsActivityRow {
                kind: "sale".into(),
                token_id: i as u64,
                price: 2.0,
                symbol: "ETH".into(),
                buyer: String::new(),
                seller: String::new(),
                from: String::new(),
                to: String::new(),
                tx: format!("0x{i:x}"),
                at: t0 + i * 5,
                image_url: None,
                chain: "robinhood".into(),
            });
        }
        let now = t0 + 600;
        // Poll caught the burst from the very start: previous coverage ends
        // just before the first sale (a consistent horizon — everything
        // older was already fetched).
        db.insert_events(
            slug,
            &rows[..40]
                .iter()
                .map(activity_to_event)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let horizon0 = t0 - 10;
        db.set_sync_state(slug, "events", horizon0, horizon0)
            .unwrap();

        // Pass 1: only the newest 100 arrived (one page of 100 < 120 sales).
        let after = live_after(now, horizon0);
        let got: Vec<OsActivityRow> = rows[20..].to_vec();
        let oldest = got.iter().map(|r| r.at).min();
        let _ = store_live_events(
            &db,
            slug,
            now,
            after,
            horizon0,
            &minter_core::os_market::OsActivitySyncReport {
                rows: got,
                oldest,
                complete: false,
            },
        );
        let h1 = db.sync_state(slug, "events").unwrap().coverage_horizon;
        assert_eq!(h1, rows[20].at, "frontier at the oldest event paged");
        assert_eq!(
            db.events(slug, &["sale"], 0, i64::MAX, 1000).unwrap().len(),
            120,
            "dedupe keeps the union, no doubles"
        );

        // Pass 2 pages from the frontier and reaches the cursor ⇒ complete.
        let after2 = live_after(now + 15, h1);
        let remaining: Vec<OsActivityRow> = rows[..20].to_vec();
        let _ = store_live_events(
            &db,
            slug,
            now + 15,
            after2,
            h1,
            &minter_core::os_market::OsActivitySyncReport {
                rows: remaining,
                oldest: Some(rows[0].at),
                complete: true,
            },
        );
        assert_eq!(
            db.sync_state(slug, "events").unwrap().coverage_horizon,
            now + 15,
            "converged to now once the cursor was reached"
        );
    }
}
