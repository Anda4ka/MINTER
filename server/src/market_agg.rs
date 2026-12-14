//! Pure market aggregation: buckets, candles, volume, RSI, outlier flags,
//! the derived Mid series and order-book level aggregation.
//!
//! Everything here is a pure function over already-normalized rows so it can
//! be unit-tested without network and shared by the chart payload builder.
//! No fake data: empty buckets produce no candles, sparse series produce
//! empty indicators, nothing is interpolated into fact.

use crate::market_db::MarketEventRow;

/// One execution (sale/buy/fill) with its derived `side` and full sale
/// identity (P0-3): the payload carries these to the frontend so same-
/// second trades stay distinct and My Trades can match on buyer/seller.
#[derive(Debug, Clone)]
pub struct SalePoint {
    pub t: i64,
    pub price: f64,
    /// buy = listing-side execution, sell = accepted offer.
    pub side: Side,
    pub outlier: bool,
    /// Deterministic identity from the DB's UNIQUE column.
    pub key: String,
    pub token_id: String,
    pub tx: String,
    pub buyer: String,
    pub seller: String,
    pub currency: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
    Unknown,
}

impl Side {
    pub fn from_str(s: &str) -> Side {
        match s {
            "buy" => Side::Buy,
            "sell" => Side::Sell,
            _ => Side::Unknown,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Side::Buy => "buy",
            Side::Sell => "sell",
            Side::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Candle {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: f64,
    /// Executions counted into this candle.
    pub n: i64,
}

/// Execution kinds that count as trades (successful executions).
pub const SALE_TYPES: &[&str] = &["sale", "buy", "fill"];

pub fn bucket_start(t: i64, bucket_secs: i64) -> i64 {
    t - t.rem_euclid(bucket_secs)
}

/// Currency rule for every derived price series (audit B6): OHLC, volume,
/// Mid and outlier flags are computed ONLY over executions priced in the
/// chart's currency. Compatibility is case-insensitive and accepts the
/// wrapped form of the same asset (ETH/WETH, WUSDG/USDG); an empty currency
/// (legacy rows, native-gas feeds that omit the symbol) is treated as the
/// chart currency — the feed default is the chain's gas token, which is the
/// chart base in practice. Anything else stays on the scatter with its own
/// label: never converted with an invented rate, never summed into one
/// number with a different unit.
pub fn currency_compatible(chart: &str, cur: &str) -> bool {
    let norm = |s: &str| s.trim().to_ascii_uppercase();
    let c = norm(cur);
    let m = norm(chart);
    c.is_empty() || m.is_empty() || c == m || c == format!("W{m}") || m == format!("W{c}")
}

/// Extract sale points from stored events (any event order).
pub fn sale_points(events: &[MarketEventRow]) -> Vec<SalePoint> {
    let mut pts: Vec<SalePoint> = events
        .iter()
        .filter(|e| SALE_TYPES.contains(&e.event_type.as_str()))
        .filter_map(|e| {
            e.price.map(|p| SalePoint {
                t: e.event_time,
                price: p,
                side: Side::from_str(&e.side),
                outlier: false,
                key: e.event_key.clone(),
                token_id: e.token_id.clone(),
                tx: e.tx_hash.clone(),
                buyer: e.buyer.clone(),
                seller: e.seller.clone(),
                currency: e.currency.clone(),
            })
        })
        .collect();
    pts.sort_by_key(|p| p.t);
    mark_outliers(&mut pts);
    pts
}

/// Rolling-median outlier flags over ±`window` neighbours (FlipFlop-style
/// reference: ~30 trades). A price further than `hi`×/`lo`× from the local
/// median is a *strong* outlier: it stays visible on the scatter but is
/// excluded from derived midpoint and autoscale pools.
///
/// Neighbourhoods are per-currency (audit B6): a 1500 USDC sale among 1 ETH
/// medians is a different unit, not a 1500× outlier — flagging it would both
/// hide a legitimate point from the Mid pool and let a genuine ETH outlier
/// hide behind the scaled-up median.
pub fn mark_outliers(pts: &mut [SalePoint]) {
    const WINDOW: usize = 30;
    const LO: f64 = 0.6;
    const HI: f64 = 1.4;
    let n = pts.len();
    if n < 5 {
        return;
    }
    let mut flags = vec![false; n];
    // Time order within each currency group (pts arrive time-sorted).
    let mut by_cur: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    for (i, p) in pts.iter().enumerate() {
        by_cur.entry(p.currency.as_str()).or_default().push(i);
    }
    let mut neighbourhood: Vec<f64> = Vec::with_capacity(2 * WINDOW + 1);
    for idxs in by_cur.values() {
        if idxs.len() < 5 {
            continue;
        }
        for (rank, &i) in idxs.iter().enumerate() {
            let lo = rank.saturating_sub(WINDOW);
            let hi = (rank + WINDOW + 1).min(idxs.len());
            neighbourhood.clear();
            neighbourhood.extend(idxs[lo..hi].iter().map(|&j| pts[j].price));
            neighbourhood.sort_by(|a, b| a.total_cmp(b));
            let med = neighbourhood[neighbourhood.len() / 2];
            if med > 0.0 && (pts[i].price > HI * med || pts[i].price < LO * med) {
                flags[i] = true;
            }
        }
    }
    for (p, f) in pts.iter_mut().zip(flags) {
        p.outlier = f;
    }
}

/// OHLC candles from REAL executions only; buckets without trades produce no
/// candle. Only executions priced in `volume_symbol` (see
/// [`currency_compatible`]) enter the candle and its volume — mixing ETH,
/// WETH and USDC into one number was the audit B6 finding. Other-currency
/// trades still show on the scatter.
pub fn build_candles(pts: &[SalePoint], bucket_secs: i64, volume_symbol: &str) -> Vec<Candle> {
    let mut out: Vec<Candle> = Vec::new();
    let mut cur: Option<Candle> = None;
    let mut cur_events: Vec<f64> = Vec::new();
    for p in pts
        .iter()
        .filter(|p| !p.outlier && currency_compatible(volume_symbol, &p.currency))
    {
        let b = bucket_start(p.t, bucket_secs);
        match &mut cur {
            Some(c) if c.t == b => {
                c.h = c.h.max(p.price);
                c.l = c.l.min(p.price);
                c.c = p.price;
                c.n += 1;
            }
            _ => {
                if let Some(mut c) = cur.take() {
                    c.v = cur_events.iter().sum();
                    out.push(c);
                }
                cur_events.clear();
                cur = Some(Candle {
                    t: b,
                    o: p.price,
                    h: p.price,
                    l: p.price,
                    c: p.price,
                    v: 0.0,
                    n: 1,
                });
            }
        }
        cur_events.push(p.price);
    }
    if let Some(mut c) = cur {
        c.v = cur_events.iter().sum();
        out.push(c);
    }
    out
}

/// Wilder's RSI over a close series. Fewer than `period + 1` meaningful
/// points → empty (the UI shows "—", never an invented value).
pub fn wilder_rsi(closes: &[(i64, f64)], period: usize) -> Vec<(i64, f64)> {
    if closes.len() < period + 1 || period == 0 {
        return Vec::new();
    }
    let mut gains = 0.0;
    let mut losses = 0.0;
    for i in 1..=period {
        let d = closes[i].1 - closes[i - 1].1;
        if d >= 0.0 {
            gains += d;
        } else {
            losses -= d;
        }
    }
    let mut avg_gain = gains / period as f64;
    let mut avg_loss = losses / period as f64;
    let mut out = Vec::with_capacity(closes.len() - period);
    let rsi = |g: f64, l: f64| -> f64 {
        if l <= f64::EPSILON {
            if g <= f64::EPSILON {
                50.0 // perfectly flat market: neutral, not invented
            } else {
                100.0
            }
        } else {
            100.0 - 100.0 / (1.0 + g / l)
        }
    };
    out.push((closes[period].0, rsi(avg_gain, avg_loss)));
    for i in (period + 1)..closes.len() {
        let d = closes[i].1 - closes[i - 1].1;
        let (g, l) = if d >= 0.0 { (d, 0.0) } else { (0.0, -d) };
        avg_gain = (avg_gain * (period as f64 - 1.0) + g) / period as f64;
        avg_loss = (avg_loss * (period as f64 - 1.0) + l) / period as f64;
        out.push((closes[i].0, rsi(avg_gain, avg_loss)));
    }
    out
}

/// Derived market midpoint ("Mid" mode): per-bucket median of clean (non-
/// outlier) executions, then EMA-smoothed (default 25). Returns bucket→price
/// samples; honest empty when there is not enough trade data yet.
///
/// Only chart-currency executions participate (audit B6, same rule as
/// [`build_candles`]) — a median across mixed units is not a midpoint.
pub fn mid_series(
    pts: &[SalePoint],
    bucket_secs: i64,
    ema_period: usize,
    chart_currency: &str,
) -> Vec<(i64, f64)> {
    let clean: Vec<&SalePoint> = pts
        .iter()
        .filter(|p| !p.outlier && currency_compatible(chart_currency, &p.currency))
        .collect();
    if clean.is_empty() || ema_period == 0 {
        return Vec::new();
    }
    // Bucket → prices.
    let mut buckets: Vec<(i64, Vec<f64>)> = Vec::new();
    for p in clean {
        let b = bucket_start(p.t, bucket_secs);
        match buckets.last_mut() {
            Some((tb, v)) if *tb == b => v.push(p.price),
            _ => buckets.push((b, vec![p.price])),
        }
    }
    let medians: Vec<(i64, f64)> = buckets
        .into_iter()
        .map(|(t, mut v)| {
            v.sort_by(|a, b| a.total_cmp(b));
            (t, v[v.len() / 2])
        })
        .collect();
    if medians.len() < 3 {
        return Vec::new();
    }
    // Fill small holes (≤ 4 buckets) by carrying the last median forward so
    // the EMA does not snap; only inside the traded range, never beyond it.
    let mut filled: Vec<(i64, f64)> = Vec::with_capacity(medians.len());
    filled.push(medians[0]);
    for w in medians.windows(2) {
        let (t0, p0) = w[0];
        let (t1, _) = w[1];
        let mut t = t0 + bucket_secs;
        let mut holes = 0;
        while t < t1 && holes < 4 {
            filled.push((t, p0));
            t += bucket_secs;
            holes += 1;
        }
        filled.push(w[1]);
    }
    let k = 2.0 / (ema_period as f64 + 1.0);
    let mut ema = filled[0].1;
    let mut out = vec![filled[0]];
    for &(t, p) in &filled[1..] {
        ema += (p - ema) * k;
        out.push((t, ema));
    }
    out
}

/// One aggregated order-book level.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BookLevel {
    pub price: f64,
    pub count: i64,
    pub volume: f64,
    pub currency: String,
    pub side: &'static str,
}

/// Aggregate raw prices into per-price levels (asks from listings, bids from
/// offers). `tick` collapses floating noise (e.g. 0.0001) so equal prices
/// land in one level.
pub fn aggregate_levels(
    prices: &[f64],
    currency: &str,
    side: &'static str,
    tick: f64,
) -> Vec<BookLevel> {
    if prices.is_empty() || tick <= 0.0 {
        return Vec::new();
    }
    let mut map: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
    for &p in prices {
        if p.is_finite() && p > 0.0 {
            *map.entry((p / tick).round() as i64).or_insert(0) += 1;
        }
    }
    map.into_iter()
        .map(|(k, count)| {
            let price = k as f64 * tick;
            BookLevel {
                price,
                count,
                volume: price * count as f64,
                currency: currency.to_string(),
                side,
            }
        })
        .collect()
}

/// Quantity-weighted aggregation for standing offers (P2-7): an offer
/// with `quantity = 10` contributes TEN units of bid support at its price —
/// count += quantity, volume += price * quantity — not one.
pub fn aggregate_levels_weighted(
    entries: &[(f64, i64)],
    currency: &str,
    side: &'static str,
    tick: f64,
) -> Vec<BookLevel> {
    if entries.is_empty() || tick <= 0.0 {
        return Vec::new();
    }
    let mut map: std::collections::BTreeMap<i64, (i64, f64)> = std::collections::BTreeMap::new();
    for &(p, q) in entries {
        if p.is_finite() && p > 0.0 && q > 0 {
            let e = map.entry((p / tick).round() as i64).or_insert((0, 0.0));
            e.0 += q;
            e.1 += p * q as f64;
        }
    }
    map.into_iter()
        .map(|(k, (count, volume))| BookLevel {
            price: k as f64 * tick,
            count,
            volume,
            currency: currency.to_string(),
            side,
        })
        .collect()
}

/// Cumulative depth profile: asks ascending, bids descending.
pub fn cumulative(levels: &[BookLevel], bids: bool) -> Vec<(f64, f64)> {
    let mut sorted = levels.to_vec();
    if bids {
        sorted.sort_by(|a, b| b.price.total_cmp(&a.price));
    } else {
        sorted.sort_by(|a, b| a.price.total_cmp(&b.price));
    }
    let mut run = 0.0;
    sorted
        .into_iter()
        .map(|l| {
            run += l.count as f64;
            (l.price, run)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(t: i64, price: f64) -> SalePoint {
        SalePoint {
            t,
            price,
            side: Side::Buy,
            outlier: false,
            key: String::new(),
            token_id: String::new(),
            tx: String::new(),
            buyer: String::new(),
            seller: String::new(),
            currency: String::new(),
        }
    }

    fn rows(v: &[(i64, f64)]) -> Vec<MarketEventRow> {
        v.iter()
            .map(|&(t, p)| MarketEventRow {
                event_type: "sale".into(),
                token_id: format!("t{t}"),
                price: Some(p),
                event_time: t,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn sale_points_skip_non_sales_and_mark_outliers() {
        let mut base: Vec<(i64, f64)> = (0..12)
            .map(|i| (i * 60, 1.0 + (i % 3) as f64 * 0.05))
            .collect();
        base.push((12 * 60, 110.0)); // a wild 100x sale
        base.push((13 * 60, 1.05));
        let mut v = rows(&base);
        v.push(MarketEventRow {
            event_type: "listing".into(),
            token_id: "x".into(),
            price: Some(9.9),
            event_time: 14 * 60,
            ..Default::default()
        });
        let pts = sale_points(&v);
        assert_eq!(pts.len(), 14, "the listing is not an execution");
        let flagged: Vec<usize> = pts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.outlier)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(flagged, vec![12], "only the 110 sale is flagged");
    }

    #[test]
    fn candles_skip_empty_buckets_and_keep_ohlc_order() {
        let pts = vec![
            sp(10, 1.0),
            sp(20, 3.0),          // h=3 l=1 o=1 c=3
            sp(60 * 5 + 10, 2.0), // gap: buckets 1..4 empty — no fake candles
        ];
        let candles = build_candles(&pts, 60, "ETH");
        assert_eq!(candles.len(), 2);
        assert_eq!(candles[0].t, 0);
        assert_eq!(
            (candles[0].o, candles[0].h, candles[0].l, candles[0].c),
            (1.0, 3.0, 1.0, 3.0)
        );
        assert_eq!(candles[0].v, 4.0);
        assert_eq!(candles[0].n, 2);
        assert_eq!(candles[1].t, 300);
    }

    #[test]
    fn rsi_needs_enough_points_and_matches_wilder() {
        // Flat series → no losses, no gains → neutral 50.
        let flat: Vec<(i64, f64)> = (0..20).map(|i| (i * 60, 1.0)).collect();
        let r = wilder_rsi(&flat, 14);
        assert_eq!(r.len(), 6);
        assert!(r.iter().all(|(_, v)| (*v - 50.0).abs() < 1e-9));
        // Short series → empty, not invented.
        assert!(wilder_rsi(&flat[..10], 14).is_empty());
        // Monotonic up: gains only → 100. Monotonic down: losses only → 0.
        let up: Vec<(i64, f64)> = (0..20).map(|i| (i * 60, 1.0 + i as f64)).collect();
        assert!(wilder_rsi(&up, 14)
            .iter()
            .all(|(_, v)| (*v - 100.0).abs() < 1e-9));
        let down: Vec<(i64, f64)> = (0..20).map(|i| (i * 60, 100.0 - i as f64)).collect();
        assert!(wilder_rsi(&down, 14).iter().all(|(_, v)| v.abs() < 1e-9));
    }

    #[test]
    fn mid_series_is_ema_of_bucket_medians_without_outliers() {
        let mut pts: Vec<SalePoint> = Vec::new();
        // Two trades per bucket, plus one outlier bucket ignored by the median.
        for b in 0..30 {
            let t = b * 300;
            pts.push(sp(t + 10, 1.0 + b as f64 * 0.1));
            pts.push(sp(t + 20, 1.0 + b as f64 * 0.1));
        }
        pts.push(sp(15 * 300 + 30, 500.0)); // outlier
        let mut all = pts;
        mark_outliers(&mut all);
        let mid = mid_series(&all, 300, 25, "ETH");
        assert!(!mid.is_empty());
        assert!(
            mid[0].1 < mid[mid.len() - 1].1,
            "upward market ⇒ upward mid"
        );
        // The 500 outlier must not drag the mid above its neighbours' trend.
        let max = mid.iter().map(|(_, p)| *p).fold(f64::MIN, f64::max);
        assert!(max < 10.0, "outlier excluded from mid, got {max}");
    }

    #[test]
    fn mid_series_empty_when_no_trades() {
        assert!(mid_series(&[], 300, 25, "ETH").is_empty());
        let sparse = vec![sp(0, 1.0)];
        assert!(mid_series(&sparse, 300, 25, "ETH").is_empty());
    }

    #[test]
    fn levels_aggregate_count_and_volume() {
        let asks = aggregate_levels(&[1.0, 1.0, 1.0, 2.5], "USDG", "listing", 0.001);
        assert_eq!(asks.len(), 2);
        assert_eq!(asks[0].price, 1.0);
        assert_eq!(asks[0].count, 3);
        assert_eq!(asks[0].volume, 3.0);
        assert_eq!(asks[0].side, "listing");
        assert_eq!(asks[1].price, 2.5);
    }

    #[test]
    fn weighted_bid_aggregation_counts_quantity() {
        // P2-7: a quantity=10 offer is TEN units of bid support at its
        // price — count += quantity, volume += price * quantity — not one.
        let bids =
            aggregate_levels_weighted(&[(5.0, 10), (5.0, 2), (4.0, 1)], "USDG", "offer", 0.001);
        assert_eq!(bids.len(), 2);
        assert_eq!(bids[0].price, 4.0);
        assert_eq!(bids[0].count, 1);
        assert_eq!(bids[0].volume, 4.0);
        assert_eq!(bids[1].price, 5.0);
        assert_eq!(bids[1].count, 12, "10 + 2 quantity at the same price");
        assert_eq!(bids[1].volume, 60.0, "5 × (10 + 2)");
        assert_eq!(bids[1].side, "offer");
        // Non-positive quantities contribute nothing (never negative depth).
        assert!(
            aggregate_levels_weighted(&[(5.0, 0), (5.0, -3)], "USDG", "offer", 0.001).is_empty()
        );
    }

    #[test]
    fn cumulative_depth_is_sorted_per_side() {
        let asks = aggregate_levels(&[1.0, 2.0, 3.0], "USDG", "listing", 0.001);
        let bids = aggregate_levels(&[0.9, 0.8], "USDG", "offer", 0.001);
        let ca = cumulative(&asks, false);
        let cb = cumulative(&bids, true);
        assert_eq!(ca, vec![(1.0, 1.0), (2.0, 2.0), (3.0, 3.0)]);
        assert_eq!(cb, vec![(0.9, 1.0), (0.8, 2.0)]);
    }

    #[test]
    fn bucket_start_aligns() {
        assert_eq!(bucket_start(3599, 3600), 0);
        assert_eq!(bucket_start(3600, 3600), 3600);
        assert_eq!(bucket_start(-1, 60), -60);
    }

    // ---- audit B6: one currency per derived series -------------------------

    #[test]
    fn currency_compatibility_accepts_wrapped_and_case_forms() {
        assert!(currency_compatible("ETH", "ETH"));
        assert!(currency_compatible("ETH", "weth"));
        assert!(currency_compatible("WETH", "eth"));
        assert!(currency_compatible("USDG", "WUSDG"));
        assert!(currency_compatible("usdg", "USDG"));
        // Empty side = legacy/native rows: treated as the chart currency.
        assert!(currency_compatible("ETH", ""));
        assert!(currency_compatible("", "USDC"));
        // Different assets are NOT compatible — no invented conversion.
        assert!(!currency_compatible("ETH", "USDC"));
        assert!(!currency_compatible("USDG", "ETH"));
        assert!(!currency_compatible("USDC", "WETH"));
    }

    #[test]
    fn candles_exclude_other_currency_executions() {
        let mut pts = vec![
            sp(10, 1.0),
            sp(20, 3.0),
            sp(30, 1500.0), // a USDC sale in an ETH chart
        ];
        for (i, p) in pts.iter_mut().enumerate() {
            p.currency = if i == 2 { "USDC".into() } else { "ETH".into() };
        }
        let candles = build_candles(&pts, 60, "ETH");
        assert_eq!(candles.len(), 1);
        assert_eq!(candles[0].n, 2, "only ETH trades counted");
        assert_eq!(candles[0].v, 4.0, "no ETH+USDC sum");
        assert_eq!(candles[0].h, 3.0, "1500 must not be the high");
        // The wrapped form joins the base currency.
        pts[2].currency = "WETH".into();
        pts[2].price = 5.0;
        let candles = build_candles(&pts, 60, "ETH");
        assert_eq!(candles[0].n, 3);
        assert_eq!(candles[0].v, 9.0);
    }

    #[test]
    fn outliers_are_flagged_per_currency_not_across_units() {
        // 12 ETH trades ~1.0 plus one 1500 USDC sale plus one 100 ETH dump.
        let mut pts: Vec<SalePoint> = (0..12)
            .map(|i| {
                let mut p = sp(i * 60, 1.0 + (i % 3) as f64 * 0.05);
                p.currency = "ETH".into();
                p
            })
            .collect();
        let mut usdc = sp(12 * 60, 1500.0);
        usdc.currency = "USDC".into();
        pts.push(usdc);
        let mut dump = sp(13 * 60, 100.0);
        dump.currency = "ETH".into();
        pts.push(dump);
        let mut all = pts;
        mark_outliers(&mut all);
        let usdc_flag = all[12].outlier;
        let dump_flag = all[13].outlier;
        assert!(
            !usdc_flag,
            "a different unit is not a 1500x outlier (and must reach the Mid pool)"
        );
        assert!(dump_flag, "the real 100x ETH dump is still flagged");
    }

    #[test]
    fn mid_series_ignores_other_currency_trades() {
        let mut pts: Vec<SalePoint> = Vec::new();
        for b in 0..30 {
            let t = b * 300;
            let mut a = sp(t + 10, 1.0 + b as f64 * 0.1);
            a.currency = "ETH".into();
            let mut c = sp(t + 20, 1.0 + b as f64 * 0.1);
            c.currency = "ETH".into();
            pts.push(a);
            pts.push(c);
            let mut u = sp(t + 30, 2000.0 + b as f64);
            u.currency = "USDC".into();
            pts.push(u);
        }
        let mid = mid_series(&pts, 300, 25, "ETH");
        assert!(!mid.is_empty());
        let max = mid.iter().map(|(_, p)| *p).fold(f64::MIN, f64::max);
        assert!(max < 10.0, "USDC medians must not enter the Mid, got {max}");
    }
}
