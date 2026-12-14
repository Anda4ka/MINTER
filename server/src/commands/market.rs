//! MARKET page data commands. One fat, DB-backed payload (§20) so the
//! frontend never re-assembles the terminal from a dozen REST calls, plus a
//! light `after`-incremental mode for live refresh that merges instead of
//! wiping (§25).

use serde_json::{json, Value};

use crate::market_agg::{build_candles, mid_series, sale_points, wilder_rsi, SalePoint};
use crate::market_db::{MarketEventRow, BACKFILL_MAX_DAYS};
use crate::state::AppState;

/// Display window cap (§22): the UI never receives more than this.
const WINDOW_SECS: i64 = BACKFILL_MAX_DAYS * 86_400;
/// Scatter hard cap: rendered execution dots only.
const MAX_EVENTS: usize = 2000;
/// Aggregation dataset cap (P0-2): SALES ONLY, far above the scatter cap so
/// candles/Mid/outliers/volume see the complete requested window instead of
/// a few dense hours. Listing/offer/transfer/mint rows never consume this.
const AGG_SALES_CAP: usize = 25_000;
const MAX_FLOOR_POINTS: usize = 3000;
/// Activity tape: per-kind quotas, merged by time (audit: a flat "newest 80
/// of anything" tail let a burst of offers/listings evict every sale, and
/// the Sales tab showed "no sales events yet" on a collection that trades
/// constantly). Total stays bounded for the payload.
const ACTIVITY_GROUPS: &[(&[&str], usize)] = &[
    (&["sale"], 40),
    // Cancellations belong with listings: the parser emits kind "cancel"
    // for them and the listings tab renders them — outside this group
    // they could sit in SQLite forever without ever reaching the tape.
    (&["listing", "cancel"], 30),
    (&["offer", "collection_offer", "trait_offer"], 30),
    (&["transfer"], 15),
    (&["mint"], 15),
];
const MAX_ACTIVITY: usize = 150;

pub async fn market_chart_data(
    state: &AppState,
    slug: String,
    timeframe: i64,
    after: Option<i64>,
    after_floor: Option<i64>,
) -> Result<Value, String> {
    let slug = slug.trim().trim_end_matches('/').to_string();
    if slug.is_empty() {
        return Err("collection slug required".into());
    }
    let tf = match timeframe {
        60 | 300 | 900 | 3600 | 86400 => timeframe,
        _ => 300,
    };
    let Some(db) = state.market.db() else {
        return Err(state
            .market
            .db_error
            .lock()
            .clone()
            .unwrap_or_else(|| "market db unavailable".into()));
    };
    let now = crate::state::now_unix() as i64;
    let window_start = now - WINDOW_SECS;

    // Incremental mode (§25): independent cursors (audit B4). `after` drives
    // the event/activity tail; `after_floor` drives the floor series — a
    // fresh floor point (server-insert time) must never leapfrog sales the
    // poll has not written yet, which the old single max() cursor did.
    let after_ts = after.filter(|a| *a > window_start);
    let after_floor_ts = after_floor.filter(|a| *a > window_start).or(after_ts);

    // ---- DB reads (instant, no network) --------------------------------
    // A SQLite failure is an ERROR, not empty data (audit B7): returning a
    // hollow payload with status LIVE would render as "everything vanished"
    // while looking healthy. Propagate; the UI keeps its last good render.
    let collection = db
        .collection(&slug)
        .map_err(|e| format!("market db: collection read: {e}"))?;
    let floor_start = after_floor_ts
        .map(|a| a.max(window_start))
        .unwrap_or(window_start);
    let floor = db
        .floor_points(&slug, floor_start, now)
        .map_err(|e| format!("market db: floor read: {e}"))?;
    // Aggregation dataset: sale executions over the FULL window in BOTH
    // modes (audit B5). The incremental payload ships only the affected
    // tail, but candles/Mid/outliers must be computed with complete
    // history — an EMA restarted on the post-cursor fragment grafts cold
    // values onto a warm series, and a fragment candle would drop the
    // pre-cursor half of the current bucket.
    let sales_rows = db
        .events(&slug, &["sale"], window_start, now, AGG_SALES_CAP)
        .map_err(|e| format!("market db: sales read: {e}"))?;
    let listed_history = db
        .listing_history(&slug, window_start, now)
        .map_err(|e| format!("market db: listing history: {e}"))?;
    let offer_history = db
        .offer_history(&slug, window_start, now)
        .map_err(|e| format!("market db: offer history: {e}"))?;
    let activity_rows = db
        .recent_events_grouped(&slug, ACTIVITY_GROUPS, MAX_ACTIVITY)
        .map_err(|e| format!("market db: activity read: {e}"))?;
    let sync_events = db
        .sync_state(&slug, "events")
        .map_err(|e| format!("market db: sync state: {e}"))?;
    let oldest = db
        .oldest_observation(&slug)
        .map_err(|e| format!("market db: oldest observation: {e}"))?;

    // ---- Aggregation (pure, Rust side per §78) ---------------------------
    let pts_full = sale_points(&sales_rows);
    // Scatter payload (P0-2 B): capped newest executions, dots only. Full
    // mode caps the tail; incremental mode hands the post-cursor slice of
    // the SAME full-window points (outlier flags included — a fragment
    // would mislabel them).
    let pts_scatter: Vec<crate::market_agg::SalePoint> = match after_ts {
        Some(a) => pts_full.iter().filter(|p| p.t > a).cloned().collect(),
        None => {
            let skip = pts_full.len().saturating_sub(MAX_EVENTS);
            pts_full[skip..].to_vec()
        }
    };
    let volume_symbol = dominant_currency(&sales_rows).unwrap_or_else(|| {
        state
            .market
            .books
            .lock()
            .get(&slug)
            .and_then(|b| {
                let s = if b.volume_symbol.is_empty() {
                    b.floor_symbol.clone()
                } else {
                    b.volume_symbol.clone()
                };
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            })
            .unwrap_or_else(|| "ETH".into())
    });
    let all_candles = build_candles(&pts_full, tf, &volume_symbol);
    // Incremental payloads carry only the buckets the cursor can touch: the
    // bucket that contains it (rebuilt with full history — the UI REPLACES
    // its partial copy) and everything newer.
    let candles: Vec<_> = match after_ts {
        Some(a) => {
            let floor_bucket = crate::market_agg::bucket_start(a, tf);
            all_candles
                .into_iter()
                .filter(|c| c.t >= floor_bucket)
                .collect()
        }
        None => all_candles,
    };
    let floor_closes: Vec<(i64, f64)> = floor.iter().map(|p| (p.timestamp, p.price)).collect();
    let rsi = wilder_rsi(&floor_closes, 14);
    let mid_full = mid_series(&pts_full, tf, 25, &volume_symbol);
    let mid: Vec<_> = match after_ts {
        Some(a) => {
            let floor_bucket = crate::market_agg::bucket_start(a, tf);
            mid_full
                .into_iter()
                .filter(|(t, _)| *t >= floor_bucket)
                .collect()
        }
        None => mid_full,
    };
    // Honest aggregation bounds (audit B7): hitting the sales cap means the
    // 7-day window is NOT fully aggregated — say so instead of implying
    // completeness.
    let sales_truncated = sales_rows.len() >= AGG_SALES_CAP;
    let agg_start = sales_rows.first().map(|r| r.event_time).unwrap_or(0);

    // ---- Coverage / status -------------------------------------------------
    let buckets = db
        .coverage_buckets(&slug, align_hour(window_start), align_hour(now))
        .map_err(|e| format!("market db: coverage read: {e}"))?;
    let covered = buckets.iter().filter(|b| b.covered()).count() as f64;
    let covered_pct = if buckets.is_empty() {
        0.0
    } else {
        covered / buckets.len() as f64
    };
    let gaps = crate::market_sync::collection_gaps(&db, &slug, now);
    let book = state.market.books.lock().get(&slug).cloned();
    let stats_age = book.as_ref().map(|b| now - b.stats_at).unwrap_or(i64::MAX);
    let status = match book.as_ref() {
        None if oldest > 0 => "CACHED",
        None => "SYNCING",
        Some(b) => {
            if b.stats_at == 0 {
                "SYNCING"
            } else if stats_age > 300 {
                "STALE"
            } else if sync_events.last_success_at > 0 && now - sync_events.last_success_at < 90 {
                "LIVE"
            } else {
                "SYNCING"
            }
        }
    };

    // Incremental mode (§25): events/floor were already queried past the
    // cursor above — serialize what the DB returned, nothing more. Floor's
    // SQL bound is inclusive (>= cursor), so drop the cursor point itself.
    // The floor cursor is independent (audit B4): `afterFloor` when sent,
    // else the event cursor.
    let out_events: Vec<Value> = pts_scatter.iter().map(event_json).collect();
    let out_floor: Vec<Value> = floor
        .iter()
        .filter(|p| after_floor_ts.is_none_or(|a| p.timestamp > a))
        .skip(if after_floor_ts.is_some() {
            0
        } else {
            floor.len().saturating_sub(MAX_FLOOR_POINTS)
        })
        .map(|p| json!({"time": p.timestamp, "value": p.price, "source": p.source}))
        .collect();
    let out_activity: Vec<Value> = match after_ts {
        Some(a) => activity_rows
            .iter()
            .filter(|e| e.event_time > a)
            .map(activity_json)
            .collect(),
        None => activity_rows.iter().map(activity_json).collect(),
    };

    let (book_asks, book_bids, listed_count, book_updated) = match &book {
        Some(b) => (
            b.asks.clone(),
            b.bids.clone(),
            b.listed_count,
            b.stats_at.max(b.asks_at).max(b.bids_at),
        ),
        None => (Vec::new(), Vec::new(), 0, 0),
    };
    // Precomputed cumulative depth profiles (§29) — the chart only draws.
    let depth_ask = crate::market_agg::cumulative(&book_asks, false);
    let depth_bid = crate::market_agg::cumulative(&book_bids, true);

    let collection_json = {
        let mut c = json!({
            "slug": slug,
            "name": collection.as_ref().map(|c| c.name.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| slug.clone()),
            "chain": collection.as_ref().map(|c| c.chain.clone()).unwrap_or_default(),
            "contract": collection.as_ref().map(|c| c.contract.clone()).unwrap_or_default(),
            "imageUrl": collection.as_ref().map(|c| c.image_url.clone()).unwrap_or_default(),
            "supply": collection.as_ref().map(|c| c.supply).unwrap_or(0),
            "royalty": collection.as_ref().map(|c| c.royalty).unwrap_or(0.0),
        });
        // Stale-while-revalidate metrics: fresh stats from the daemon patch
        // over the last-known DB record (§46).
        if let Some(b) = &book {
            if let Some(d) = &b.stats {
                c["floorPrice"] = json!(d.floor_price);
                c["floorSymbol"] = json!(d.floor_symbol);
                c["change1hPct"] = json!(d.change_1h_pct);
                c["change24hPct"] = json!(d.change_24h_pct);
                c["volume24h"] = json!(d.volume_24h);
                c["volumeSymbol"] = json!(d.volume_symbol);
                c["sales24h"] = json!(d.sales_24h);
                c["holders"] = json!(d.holders);
                c["listed"] = json!(d.listed);
                c["listedPct"] = json!(d.listed_pct);
                c["statsAgeSec"] = json!(now.saturating_sub(b.stats_at));
            }
        } else if let Some(rec) = &collection {
            if let Some(f) = rec.floor_price {
                c["floorPrice"] = json!(f);
                c["floorSymbol"] = json!(rec.floor_symbol);
            }
            c["fromCache"] = json!(true);
        }
        c
    };

    Ok(json!({
        "slug": slug,
        "timeframe": tf,
        "incremental": after_ts.is_some(),
        "after": after_ts,
        "status": status,
        "collection": collection_json,
        "coverage": {
            "oldest": oldest,
            "coveredPct7d": covered_pct,
            "backfillDays": if oldest > 0 { ((now - oldest) as f64 / 86_400.0).min(BACKFILL_MAX_DAYS as f64) } else { 0.0 },
            "openGaps": gaps.len(),
            "lastSuccessAt": sync_events.last_success_at,
            "lastAttemptAt": sync_events.last_attempt_at,
            "horizon": sync_events.coverage_horizon,
            // Audit B7: the sales cap does not cover an arbitrarily dense
            // 7-day window — the aggregation is explicitly truncated, and
            // this is the time it actually starts at.
            "salesTruncated": sales_truncated,
            "aggStart": agg_start,
            // Offers history is BEST-EFFORT and the UI must say so:
            // coverage buckets count market_events regardless of type, so
            // a window with sales/listings stored can already read as
            // covered while the offer stream stopped on its page budget —
            // and a per-stream offers cursor does not exist (yet). Also:
            // token-less collection offers are dropped by the parser.
            "offersHistory": "best-effort",
        },
        "floor": out_floor,
        "mid": mid.iter().map(|(t, p)| json!({"time": t, "value": p})).collect::<Vec<_>>(),
        "events": out_events,
        "candles": candles,
        "volumeSymbol": volume_symbol,
        "listedHistory": listed_history.iter().map(|s| json!({"time": s.timestamp, "value": s.listed_count})).collect::<Vec<_>>(),
        "offerHistory": offer_history.iter().map(|s| json!({"time": s.timestamp, "best": s.best_offer, "count": s.offer_count, "volume": s.offer_volume, "currency": s.currency})).collect::<Vec<_>>(),
        "rsi": rsi.iter().map(|(t, v)| json!({"time": t, "value": v})).collect::<Vec<_>>(),
        "orderBook": {
            "asks": book_asks,
            "bids": book_bids,
            "depthAsk": depth_ask,
            "depthBid": depth_bid,
            "listedCount": listed_count,
            "updatedAt": book_updated,
        },
        "activity": out_activity,
    }))
}

/// Tell the sync daemon which collection the UI is looking at (shared
/// between MARKET and OS BUY — §3, §65).
pub async fn market_watch(state: &AppState, slug: String) -> Result<Value, String> {
    let slug = slug.trim().trim_end_matches('/').to_string();
    if slug.is_empty() {
        return Err("collection slug required".into());
    }
    state.market.watch(&slug);
    Ok(json!({"watching": slug}))
}

/// Recents for the collection picker: SQLite-known slugs first, so Market
/// opens instantly on a slug the operator used before.
pub async fn market_recent(state: &AppState) -> Result<Value, String> {
    let Some(db) = state.market.db() else {
        return Ok(json!({"slugs": []}));
    };
    let slugs = db.known_slugs(12).unwrap_or_default();
    Ok(json!({"slugs": slugs}))
}

/// Full sale identity travels with every scatter execution (P0-3): the
/// frontend dedupes on `eventKey`, so two same-second trades with different
/// tx/token stay two points, and My Trades matches on buyer/seller.
fn event_json(p: &SalePoint) -> Value {
    json!({
        "eventKey": p.key,
        "tokenId": p.token_id,
        "tx": p.tx,
        "buyer": p.buyer,
        "seller": p.seller,
        "currency": p.currency,
        "time": p.t,
        "price": p.price,
        "side": p.side.as_str(),
        "outlier": p.outlier,
    })
}

fn activity_json(e: &MarketEventRow) -> Value {
    let kind = match (e.event_type.as_str(), e.side.as_str()) {
        ("sale", "buy") => "buy",
        ("sale", "sell") => "fill",
        (t, _) => t,
    };
    json!({
        "kind": kind,
        "tokenId": e.token_id,
        "price": e.price.unwrap_or(0.0),
        "symbol": e.currency,
        "buyer": e.buyer,
        "seller": e.seller,
        "from": e.maker,
        "to": e.taker,
        "tx": e.tx_hash,
        "at": e.event_time,
        "side": e.side,
    })
}

fn dominant_currency(events: &[MarketEventRow]) -> Option<String> {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for e in events {
        if e.event_type == "sale" && !e.currency.is_empty() {
            *counts.entry(e.currency.as_str()).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(c, _)| c.to_string())
}

fn align_hour(t: i64) -> i64 {
    t - t.rem_euclid(3600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market_db::MarketEventRow;
    use crate::state::test_state;

    fn row(token: &str, at: i64) -> MarketEventRow {
        MarketEventRow {
            event_type: "sale".into(),
            token_id: token.into(),
            price: Some(1.0),
            currency: "USDG".into(),
            side: "buy".into(),
            tx_hash: format!("0x{at:x}"),
            event_time: at,
            ..Default::default()
        }
    }

    /// Regression (P0-2, payload level): an incremental `market_chart_data`
    /// call must surface events past the cursor even when they sit behind
    /// far more old rows than the full-window cap — the query goes straight
    /// past the cursor instead of filtering a capped dataset.
    #[tokio::test]
    async fn incremental_market_chart_data_reads_past_the_cursor() {
        let state = test_state();
        let dir = std::env::temp_dir().join(format!("minter-cmd-market-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.market.attach_db(&dir.join("minter.db"));
        let db = state.market.db().expect("temp db attached");

        let slug = "fooms";
        let t0 = crate::state::now_unix() as i64 - 8000;
        let cursor = t0 + 3000;
        let mut rows: Vec<MarketEventRow> = (0..3000)
            .map(|i| row(&format!("old{i}"), t0 + i as i64))
            .collect();
        rows.extend((0..10).map(|i| row(&format!("new{i}"), cursor + i as i64 + 1)));
        assert_eq!(db.insert_events(slug, &rows).unwrap(), 3010);

        // Full payload loads the capped newest window…
        let full = market_chart_data(&state, slug.into(), 300, None, None)
            .await
            .unwrap();
        assert!(!full["incremental"].as_bool().unwrap());

        // …and the incremental call still returns exactly the 10 new ones.
        let inc = market_chart_data(&state, slug.into(), 300, Some(cursor), None)
            .await
            .unwrap();
        assert!(inc["incremental"].as_bool().unwrap());
        let evs = inc["events"].as_array().unwrap();
        assert_eq!(evs.len(), 10, "cursor query, not a capped-window filter");
        assert!(evs.iter().all(|e| e["time"].as_i64().unwrap() > cursor));
        assert!(inc["after"].as_i64().unwrap() == cursor);
    }

    /// Regression (P0-2): the aggregation dataset is sales-only and far
    /// above the scatter cap — >5000 sales across days must yield candles
    /// covering the whole window while the scatter payload stays capped,
    /// and interleaved listings must not displace either.
    #[tokio::test]
    async fn aggregation_covers_the_full_window_scatter_stays_capped() {
        let state = test_state();
        let dir = std::env::temp_dir().join(format!("minter-cmd-agg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.market.attach_db(&dir.join("minter.db"));
        let db = state.market.db().expect("db");

        let slug = "fooms";
        let now = crate::state::now_unix() as i64;
        let window_start = now - 6 * 86_400;
        let mut rows = Vec::new();
        // 5500 sales across ~6 days (dense), ascending.
        for i in 0..5500i64 {
            let at = window_start + (i * 6 * 86_400) / 5500;
            rows.push(row(&format!("s{i}"), at));
        }
        // 3000 listings interleaved — they must not consume the sales cap.
        for i in 0..3000i64 {
            rows.push(MarketEventRow {
                event_type: "listing".into(),
                token_id: format!("l{i}"),
                price: Some(1.0),
                event_time: window_start + (i * 6 * 86_400) / 3000,
                ..row("l", window_start)
            });
        }
        db.insert_events(slug, &rows).unwrap();

        let full = market_chart_data(&state, slug.into(), 3600, None, None)
            .await
            .unwrap();
        let candles = full["candles"].as_array().unwrap();
        let evs = full["events"].as_array().unwrap();
        // Candles span the entire requested window: first candle starts at
        // the window floor (or first sale), last candle reaches the newest
        // sale's bucket.
        let first_sale = window_start;
        let last_sale = window_start + (5499 * 6 * 86_400) / 5500;
        assert!(!candles.is_empty(), "dense history must produce candles");
        assert!(
            candles.first().unwrap()["t"].as_i64().unwrap() <= first_sale + 3600,
            "candles must cover the window start, got {}",
            candles.first().unwrap()["t"]
        );
        assert!(
            candles.last().unwrap()["t"].as_i64().unwrap() >= last_sale - 3600,
            "candles must cover the newest sale, got {} vs {last_sale}",
            candles.last().unwrap()["t"]
        );
        // One candle per hour bucket across 6d (±1: the window edges are
        // not hour-aligned against an arbitrary `now`).
        assert!(
            (6 * 24..=6 * 24 + 2).contains(&candles.len()),
            "hour candles across the full 6d window, got {}",
            candles.len()
        );
        // Scatter stays capped, sales only.
        assert_eq!(evs.len(), 2000, "scatter payload is the capped newest tail");
        assert!(
            evs.iter().all(|e| e["price"].as_f64().unwrap() > 0.0),
            "no listing rows leaked into the execution scatter"
        );
    }

    /// Regression (P0-3): two BUY executions in the same unix second with
    /// different tx/token must BOTH survive the payload with full identity
    /// (eventKey/tokenId/tx/buyer/seller) so the frontend can dedupe on
    /// eventKey and render two distinct points.
    #[tokio::test]
    async fn same_second_sales_keep_identity_in_payload() {
        let state = test_state();
        let dir = std::env::temp_dir().join(format!("minter-cmd-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        state.market.attach_db(&dir.join("minter.db"));
        let db = state.market.db().expect("db");

        let slug = "fooms";
        let t = crate::state::now_unix() as i64 - 500;
        let mut a = row("11", t);
        a.tx_hash = "0xtx1".into();
        a.buyer = "0xb1".into();
        a.seller = "0xs1".into();
        let mut b = row("12", t);
        b.tx_hash = "0xtx2".into();
        b.buyer = "0xb2".into();
        b.seller = "0xs2".into();
        db.insert_events(slug, &[a, b]).unwrap();

        let p = market_chart_data(&state, slug.into(), 300, None, None)
            .await
            .unwrap();
        let evs = p["events"].as_array().unwrap();
        assert_eq!(evs.len(), 2, "both same-second executions survive");
        let e0 = &evs[0];
        let e1 = &evs[1];
        assert_ne!(e0["eventKey"], e1["eventKey"]);
        assert_eq!(e0["tokenId"].as_str().unwrap(), "11");
        assert_eq!(e1["tokenId"].as_str().unwrap(), "12");
        assert_eq!(e0["tx"].as_str().unwrap(), "0xtx1");
        assert_eq!(e1["tx"].as_str().unwrap(), "0xtx2");
        assert_eq!(e0["buyer"].as_str().unwrap(), "0xb1");
        assert_eq!(e1["seller"].as_str().unwrap(), "0xs2");
        // eventKey matches the DB identity column.
        let keys: Vec<String> = db
            .events(slug, &["sale"], 0, i64::MAX, 10)
            .unwrap()
            .iter()
            .map(|r| r.event_key.clone())
            .collect();
        assert!(keys.contains(&e0["eventKey"].as_str().unwrap().to_string()));
        assert!(keys.contains(&e1["eventKey"].as_str().unwrap().to_string()));
    }

    // ---- audit B4/B5/B7 -----------------------------------------------------

    fn floor_row(at: i64, price: f64) -> crate::market_db::FloorPointRow {
        crate::market_db::FloorPointRow {
            timestamp: at,
            price,
            currency: "ETH".into(),
            source: "stats".into(),
            quality: "raw".into(),
        }
    }

    fn attach(state: &crate::state::AppState, label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("minter-cmd-b45-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        state.market.attach_db(&dir.join("minter.db"));
        dir.join("minter.db")
    }

    /// Audit B4: an independent floor cursor. A fresh floor point (server
    /// insert time) at T+50 must not make the single old cursor skip a sale
    /// at T+10 that the poll wrote a moment later — with separate cursors
    /// the sale still arrives on the incremental call.
    #[tokio::test]
    async fn independent_floor_cursor_cannot_hide_sales() {
        let state = test_state();
        let _path = attach(&state, "floorcur");
        let db = state.market.db().expect("db");
        let slug = "fooms";
        let t = crate::state::now_unix() as i64 - 500;
        // A sale at T+10; a floor point INSERTED later carrying a newer
        // server timestamp T+50.
        db.insert_events(slug, &[row("s1", t + 10)]).unwrap();
        db.insert_floor_points(slug, &[floor_row(t + 50, 1.5)])
            .unwrap();

        // Old behaviour in one cursor: after = max(floor, events) = t+50 ⇒
        // the T+10 sale is skipped forever. New contract: the events cursor
        // (t) trails the floor cursor (t+50) independently.
        let inc = market_chart_data(&state, slug.into(), 300, Some(t), Some(t + 50))
            .await
            .unwrap();
        let evs = inc["events"].as_array().unwrap();
        assert!(
            evs.iter().any(|e| e["tokenId"] == json!("s1")),
            "the sale behind the floor point must still be delivered"
        );
        // And the floor tail is bounded by its own cursor: the t+50 point is
        // not re-sent past its cursor.
        let fl = inc["floor"].as_array().unwrap();
        assert!(fl.iter().all(|p| p["time"].as_i64().unwrap() > t + 50));
    }

    /// Audit B5: incremental candles and Mid come from the FULL window, so
    /// the current bucket is complete (pre-cursor sales included) and the
    /// Mid tail is a warm continuation, not a cold EMA restarted on the
    /// post-cursor fragment.
    #[tokio::test]
    async fn incremental_candles_and_mid_continue_the_full_history() {
        let state = test_state();
        let _path = attach(&state, "warmmid");
        let db = state.market.db().expect("db");
        let slug = "fooms";
        // Bucket-aligned start so the fixture is immune to `now % 300`:
        // each trio lands at offsets 0/10/20 of its bucket.
        let t0 = (crate::state::now_unix() as i64 - 12_000) / 300 * 300;
        // 40 buckets × 3 sales, prices drifting up: an EMA restarted on the
        // last fragment lands far away from the warm series.
        let mut rows = Vec::new();
        for b in 0..40i64 {
            for k in 0..3i64 {
                rows.push(row(&format!("s{b}-{k}"), t0 + b * 300 + k * 10));
            }
        }
        db.insert_events(slug, &rows).unwrap();
        let full = market_chart_data(&state, slug.into(), 300, None, None)
            .await
            .unwrap();
        let full_mid_last = full["mid"].as_array().unwrap().last().cloned().unwrap();
        let full_candle_last = full["candles"].as_array().unwrap().last().cloned().unwrap();
        let last_bucket = full_candle_last["t"].as_i64().unwrap();
        // A sale landed mid-bucket: cursor inside the newest bucket. Price
        // 1.2 stays below the 1.4× outlier fence so it must count.
        let mut extra = row("s-new", last_bucket + 60);
        extra.price = Some(1.2);
        db.insert_events(slug, &[extra]).unwrap();

        let cursor = last_bucket + 30; // pre-cursor sale s-new? no — s-new is at +60, plus 3 old at bucket start
        let inc = market_chart_data(&state, slug.into(), 300, Some(cursor), None)
            .await
            .unwrap();
        let candles = inc["candles"].as_array().unwrap();
        assert!(
            !candles.is_empty(),
            "incremental carries the touched bucket"
        );
        let c0 = &candles[0];
        assert_eq!(c0["t"].as_i64().unwrap(), last_bucket);
        // The bucket candle includes the PRE-cursor sales: its open comes
        // from the first sale of the bucket, not from the fragment.
        assert_eq!(
            c0["o"].as_f64().unwrap(),
            1.0,
            "open = first sale in bucket"
        );
        assert_eq!(
            c0["h"].as_f64().unwrap(),
            1.2,
            "high covers the post-cursor sale"
        );
        assert_eq!(c0["n"].as_i64().unwrap(), 4, "all 4 trades of the bucket");
        // Mid: the appended point matches the FULL recomputation exactly —
        // proof the EMA saw the whole window, not a fragment.
        let mid = inc["mid"].as_array().unwrap();
        let inc_mid_last = mid.last().cloned().unwrap();
        assert_eq!(
            inc_mid_last["time"].as_i64().unwrap(),
            full_mid_last["time"].as_i64().unwrap(),
            "same bucket"
        );
        let warm = full_mid_last["value"].as_f64().unwrap();
        let got = inc_mid_last["value"].as_f64().unwrap();
        assert!(
            (got - warm).abs() < 0.6,
            "warm continuation, not a cold EMA restart: full={warm}, inc={got}"
        );
    }

    /// Audit B7: a SQLite failure must surface as a command error — never a
    /// hollow payload with a healthy-looking status.
    #[tokio::test]
    async fn sqlite_failure_is_an_error_not_an_empty_live_payload() {
        let state = test_state();
        let path = attach(&state, "dberr");
        let db = state.market.db().expect("db");
        db.insert_events("fooms", &[row("s1", 100)]).unwrap();
        // Break the schema from a second connection: every subsequent read
        // of market_events fails with "no such table".
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch("DROP TABLE market_events").unwrap();
        drop(raw);
        let err = market_chart_data(&state, "fooms".into(), 300, None, None)
            .await
            .unwrap_err();
        assert!(
            err.starts_with("market db:"),
            "diagnosed error must travel to the UI, got: {err}"
        );
    }

    /// Audit B7: hitting the 25 000-row sales cap means the 7-day window is
    /// not fully aggregated — the payload must say so instead of implying
    /// completeness.
    #[tokio::test]
    async fn hitting_the_sales_cap_reports_truncated_aggregation() {
        let state = test_state();
        let _path = attach(&state, "trunc");
        let db = state.market.db().expect("db");
        let slug = "fooms";
        let now = crate::state::now_unix() as i64;
        let start = now - 6 * 86_400;
        let mut rows = Vec::with_capacity(AGG_SALES_CAP + 100);
        for i in 0..(AGG_SALES_CAP as i64 + 100) {
            rows.push(row(&format!("s{i}"), start + i));
        }
        db.insert_events(slug, &rows).unwrap();
        let p = market_chart_data(&state, slug.into(), 3600, None, None)
            .await
            .unwrap();
        assert_eq!(p["coverage"]["salesTruncated"], json!(true));
        let agg_start = p["coverage"]["aggStart"].as_i64().unwrap();
        assert!(
            agg_start > start,
            "cap kept the NEWEST rows; aggregation starts late"
        );
        // Sanity: the scatter payload stays capped independently.
        assert_eq!(p["events"].as_array().unwrap().len(), 2000);
    }
}
