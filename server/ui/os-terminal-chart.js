// MARKET terminal chart: 3 synced lightweight-charts panes (market /
// listings / RSI) plus canvas overlays for the event scatter, the
// Orders/Depth liquidity profile and user drawings. Data flows in from
// app.js through the small public API at the bottom — the module never
// talks to the backend itself, so it adds zero API pressure and cannot
// interfere with the buy path.
//
// Public surface (window.OsTerminalChart):
//   ensure()                      build charts once the page is visible
//   setSlug(slug)                 swap the dataset on collection change
//   setWallet(addr)               pinned wallet for own-trade triangles
//   setUsdRate(rate)              ETH/USD quote for the $ toolbar toggle
//   ingestMarket(payload,{full})  DB-backed market payload (full or merge)
//   onBookReport({...})           live book feed (OS Buy page open)
//   onSales(rows)                 confirmed sales (kind buy/fill/sale)
//   onDashboard({floorHistory})   authoritative floor_prices series
//   ingestHistory({sales, listings}) legacy REST bootstrap
//   cycleDepth()                  Orders → Depth → Off, returns new mode
//   currentTf()                   active bucket size in seconds
//   status(text)                  toolbar status line
(function () {
  "use strict";

  var LC = window.LightweightCharts;
  if (!LC) return;

  // Reference palette (navy trading terminal).
  var C = {
    floor: "#B9FF3F",
    floorDim: "rgba(185,255,63,0.10)",
    listings: "#8299FF",
    rsi: "#A98AF7",
    grid: "rgba(255,255,255,0.045)",
    text: "#929BAD",
    axis: "rgba(255,255,255,0.08)",
    // Execution semantics (§31): listing-side take = GREEN, accepted offer =
    // salmon RED, unknown = neutral grey. Own trades add triangle shapes.
    saleBuy: "#4FC47F",
    saleSell: "#E8705F",
    saleUnknown: "#8B93A5",
    sale: "#4FC47F",
    saleAlt: "#8B93A5",
    listing: "rgba(92,143,119,0.60)",
    fill: "#E8705F",
    mid: "#6FB3FF",
    offer: "#C792EA",
    sma: "#F5C97B",
    ema: "#7BD1F5",
    bb: "rgba(125,211,255,0.55)",
    ownBuy: "#3FE08C",
    ownSell: "#FF5C62",
    volUp: "rgba(85,199,133,0.34)",
    volDown: "rgba(228,93,90,0.30)",
    depthAsk: "rgba(228,93,90,0.34)",
    depthBid: "rgba(85,199,133,0.42)",
    draw: "#B9FF3F",
  };

  var MAX_SAMPLES = 4000;
  var MAX_EVENTS = 4000;
  var PERSIST_THROTTLE_MS = 30_000;
  var TFS = [60, 300, 900, 3600, 86400];
  /** Chart bucket size -> `/floor_prices` timeframe for the history fetch.
   *  Header metrics (1H/24H) are computed server-side from a one_day series
   *  and are independent of this mapping. */
  var TF_TO_TIMEFRAME = { 60: "one_hour", 300: "one_day", 900: "one_day", 3600: "seven_days", 86400: "thirty_days" };

  var state = {
    slug: "",
    tf: 300,
    ready: false,
    wallet: "",
    usd: 0,
    cur: "eth",
    currency: "",
    wantFloor: true,
    wantMid: false,
    wantSales: true,
    wantVol: true,
    candles: false,
    tradesMode: "all",
    depthMode: 0, // 0 Orders · 1 Depth · 2 Off (§27)
    liveFloor: [], // [{t,v}] book-poll samples, ascending
    authFloor: [], // [{at,price}] floor_prices history, ascending
    mid: [],       // [{t,v}] derived market mid (clean sale medians, EMA-25)
    // Server-built OHLC over the FULL aggregation window (audit B5): the
    // single source for the candle + volume panes. Never rebuilt here from
    // state.events — that array is the capped scatter tail.
    srvCandles: [], // [{t,o,h,l,c,v,n}] ascending
    offerHist: [], // [{t,v}] best-offer history from offer_snapshots
    listed: [],    // [{t,v}] live listed-count samples, ascending
    events: [],    // [{t,price,kind,side,outlier,tokenId,tx,buyer,seller}] ascending
    drawings: [],
    seenEvt: {},
    evtCount: 0,
    bootstrapped: {},
    persistAt: 0,
    drawAt: 0,
    tool: "cursor",
    pending: null, // in-progress drawing
  };
  try {
    var dm = localStorage.getItem("oschart_depth_mode");
    if (dm === "1") state.depthMode = 1;
    else if (dm === "2") state.depthMode = 2;
  } catch (e) { /* ignore */ }

  var mainChart = null, mainEl = null;
  var listChart = null, listEl = null;
  var rsiChart = null, rsiEl = null;
  var floorSeries = null, candleSeries = null, volSeries = null, listSeries = null, rsiSeries = null;
  var midSeries = null, offerSeries = null, smaSeries = null, emaSeries = null, bbUpper = null, bbLower = null;
  var scatterCv = null, depthCv = null, legendEl = null;
  var rafPending = false;
  var resizeObs = null;
  // Cached visible event prices (time-sorted slice) for robust autoscale.
  var visRange = null;

  function $(id) { return document.getElementById(id); }

  function status(text) {
    var el = $("os-chart-status");
    if (el) el.textContent = text || "";
  }

  function bucket(t) { return Math.floor(t / state.tf) * state.tf; }

  // ----- persistence ------------------------------------------------------

  function floorKey(slug) { return "oschart_floor_v2_" + (slug || ""); }
  function listedKey(slug) { return "oschart_listed_v2_" + (slug || ""); }
  function drawKey(slug) { return "oschart_draw_v2_" + (slug || ""); }

  function loadPersisted() {
    if (!state.slug) return;
    try {
      var raw = localStorage.getItem(floorKey(state.slug));
      var pts = [];
      if (raw) {
        var o = JSON.parse(raw);
        var arr = o && o.v === 2 && Array.isArray(o.pts) ? o.pts : (Array.isArray(o) ? o : null);
        if (arr) {
          for (var i = 0; i < arr.length; i++) {
            var p = Array.isArray(arr[i]) ? { t: +arr[i][0], v: +arr[i][1] } : { t: +arr[i].t, v: +arr[i].v };
            if (p.t > 0 && p.v > 0) pts.push(p);
          }
        }
      }
      pts.sort(function (a, b) { return a.t - b.t; });
      state.liveFloor = pts.slice(-MAX_SAMPLES);
    } catch (e) { /* ignore */ }
    try {
      var rawL = localStorage.getItem(listedKey(state.slug));
      if (rawL) {
        var oL = JSON.parse(rawL);
        var arrL = oL && oL.v === 2 && Array.isArray(oL.pts) ? oL.pts : null;
        var lp = [];
        if (arrL) {
          for (var j = 0; j < arrL.length; j++) {
            var q = arrL[j];
            if (+q[0] > 0) lp.push({ t: +q[0], v: +q[1] });
          }
        }
        lp.sort(function (a, b) { return a.t - b.t; });
        state.listed = lp.slice(-MAX_SAMPLES);
      }
    } catch (e) { /* ignore */ }
    try {
      var rawD = localStorage.getItem(drawKey(state.slug));
      if (rawD) {
        var ds = JSON.parse(rawD);
        if (Array.isArray(ds)) state.drawings = ds.filter(function (d) { return d && d.type; });
      }
    } catch (e) { /* ignore */ }
  }

  function persist(force) {
    if (!state.slug) return;
    var now = Date.now();
    if (!force && now - state.persistAt < PERSIST_THROTTLE_MS) return;
    state.persistAt = now;
    try {
      var tail = state.liveFloor.slice(-2000).map(function (p) { return [p.t, p.v]; });
      localStorage.setItem(floorKey(state.slug), JSON.stringify({ v: 2, pts: tail }));
      var ltail = state.listed.slice(-2000).map(function (p) { return [Math.round(p.t), p.v]; });
      localStorage.setItem(listedKey(state.slug), JSON.stringify({ v: 2, pts: ltail }));
    } catch (e) { /* quota */ }
  }

  function persistDrawings() {
    if (!state.slug) return;
    try {
      localStorage.setItem(drawKey(state.slug), JSON.stringify(state.drawings));
    } catch (e) { /* ignore */ }
  }

  // ----- data ingestion ---------------------------------------------------

  function pushFloorSample(t, v) {
    if (!(t > 0) || !(v > 0) || !state.slug) return;
    var last = state.liveFloor[state.liveFloor.length - 1];
    if (last && t <= last.t) {
      if (v < last.v) last.v = v;
      return;
    }
    state.liveFloor.push({ t: t, v: v });
    invalidateFloor();
    if (state.liveFloor.length > MAX_SAMPLES) state.liveFloor.splice(0, state.liveFloor.length - MAX_SAMPLES);
    persist();
    renderFloorSoon();
  }

  function pushListedSample(t, v) {
    if (!(t > 0) || !(v >= 0) || !state.slug) return;
    var last = state.listed[state.listed.length - 1];
    if (last && t <= last.t) { last.v = v; return; }
    state.listed.push({ t: t, v: v });
    if (state.listed.length > MAX_SAMPLES) state.listed.splice(0, state.listed.length - MAX_SAMPLES);
    persist();
    renderSubsSoon();
  }

  /** Dedupe identity. DB-backed executions carry the server's deterministic
   *  eventKey (the SQLite UNIQUE column) — two same-second trades with
   *  different tx/token stay two points. Live-feed rows fall back to the
   *  composite (P0-3). */
  function evtKey(e) {
    if (e.key) return e.key;
    return (e.tx || "x") + ":" + e.tokenId + ":" + e.t + ":" + e.kind;
  }

  function pushEvent(e) {
    if (!(e.t > 0) || !(e.price > 0)) return;
    var k = evtKey(e);
    if (state.seenEvt[k]) return;
    state.seenEvt[k] = 1;
    state.evtCount++;
    if (state.evtCount > 12000) { state.seenEvt = {}; state.evtCount = 0; }
    state.events.push(e);
    if (state.events.length > MAX_EVENTS) state.events.splice(0, state.events.length - MAX_EVENTS);
  }

  function onSales(rows) {
    var added = false;
    for (var i = 0; i < (rows || []).length; i++) {
      var s = rows[i];
      var k = String(s.kind || "").toLowerCase();
      if (k !== "buy" && k !== "fill" && k !== "sale") continue;
      var before = state.events.length;
      pushEvent({
        t: +s.at || 0,
        price: +s.priceEth || 0,
        kind: k === "fill" ? "fill" : "sale",
        tokenId: s.tokenId,
        tx: s.tx,
        buyer: s.buyer || "",
        seller: s.seller || "",
      });
      if (state.events.length !== before) added = true;
    }
    if (added) { renderFloorSoon(); renderSubsSoon(); }
  }

  function onBookReport(o) {
    o = o || {};
    if (o.cheapest > 0) pushFloorSample(Math.floor(Date.now() / 1000), o.cheapest);
    if (o.listedTotal > 0) pushListedSample(Math.floor(Date.now() / 1000), o.listedTotal);
    var added = false;
    for (var i = 0; i < (o.freshListings || []).length; i++) {
      var l = o.freshListings[i];
      var before = state.events.length;
      pushEvent({ t: +l.t || 0, price: +l.price || 0, kind: "listing", tokenId: l.tokenId, tx: "", buyer: "", seller: "" });
      if (state.events.length !== before) added = true;
    }
    if (added) renderFloorSoon();
    if (o.depthPrices) setAsksFromPrices(o.depthPrices);
    scheduleDraw();
  }

  function ingestHistory(r) {
    if (!r) return;
    for (var i = (r.sales || []).length - 1; i >= 0; i--) {
      var s = r.sales[i];
      var k = String(s.kind || "").toLowerCase();
      if (k !== "buy" && k !== "fill" && k !== "sale") continue;
      pushEvent({
        t: +s.at || 0,
        price: +s.priceEth || 0,
        kind: k === "fill" ? "fill" : "sale",
        tokenId: s.tokenId,
        tx: s.tx,
        buyer: s.buyer || "",
        seller: s.seller || "",
      });
    }
    var seeded = new Map();
    for (var j = (r.listings || []).length - 1; j >= 0; j--) {
      var l = r.listings[j];
      var t = bucket(+l.at || 0);
      var p = +l.priceEth || 0;
      pushEvent({ t: +l.at || 0, price: p, kind: "listing", tokenId: l.tokenId, tx: "", buyer: "", seller: "" });
      if (p > 0 && (!seeded.get(t) || p < seeded.get(t))) seeded.set(t, p);
    }
    var evs = state.events.slice().sort(function (a, b) { return a.t - b.t; });
    for (var m = 0; m < evs.length; m++) {
      var bt = bucket(evs[m].t);
      if ((evs[m].kind === "sale" || evs[m].kind === "fill") && !seeded.get(bt)) seeded.set(bt, evs[m].price);
    }
    var merged = false;
    seeded.forEach(function (p, t) {
      var hasLive = state.liveFloor.some(function (s) { return bucket(s.t) === t; });
      var hasAuth = state.authFloor.some(function (s) { return bucket(s.at) === t; });
      if (!hasLive && !hasAuth) { state.liveFloor.push({ t: t, v: p }); merged = true; }
    });
    if (merged) state.liveFloor.sort(function (a, b) { return a.t - b.t; });
    invalidateFloor();
    renderAll();
    state.bootstrapped[state.slug] = Date.now();
  }

  function onDashboard(d) {
    d = d || {};
    var pts = [];
    var hist = d.floorHistory || [];
    for (var i = 0; i < hist.length; i++) {
      var p = hist[i];
      if (+p.at > 0 && +p.price > 0) pts.push({ at: +p.at, price: +p.price });
    }
    pts.sort(function (a, b) { return a.at - b.at; });
    if (pts.length > 1500) pts = pts.slice(-1500);
    // Transient hole (server restart + one failed OpenSea call): an empty
    // payload must not wipe history the chart is already rendering. The
    // backend serves stale data on API errors, so this only guards the window
    // where its cache was cold; a genuinely empty collection stays empty.
    if (!pts.length && state.authFloor.length) return;
    state.authFloor = pts;
    invalidateFloor();
    renderFloorSoon();
    renderSubsSoon();
  }

  /** DB-backed market payload (market_chart_data). Full mode replaces the
   *  authoritative series; incremental mode MERGES (§25) — a slightly stale
   *  answer can never wipe newer live state. Sale points carry their
   *  execution side + outlier flag straight from the Rust aggregator. */
  function ingestMarket(r, opts) {
    if (!r) return;
    var full = !!(opts && opts.full);
    var i, p;
    // Floor: authoritative series (os_series) + stats points, already
    // source-merged and timestamp-deduped by SQLite.
    var floor = [];
    for (i = 0; i < (r.floor || []).length; i++) {
      p = r.floor[i];
      if (+p.time > 0 && +p.value > 0) floor.push({ at: +p.time, price: +p.value });
    }
    floor.sort(function (a, b) { return a.at - b.at; });
    if (floor.length) {
      if (full) {
        state.authFloor = floor.slice(-2500);
      } else {
        var lastAt = state.authFloor.length ? state.authFloor[state.authFloor.length - 1].at : 0;
        for (i = 0; i < floor.length; i++) {
          if (floor[i].at > lastAt) state.authFloor.push(floor[i]);
        }
        state.authFloor.sort(function (a, b) { return a.at - b.at; });
      }
    } else if (full && state.authFloor.length) {
      // Transient hole: an empty incremental window is normal (no new
      // points); an empty FULL window with existing data is an API hiccup —
      // keep the rendered history (§69).
    }
    // Events: executions with side semantics + full sale identity (P0-3).
    // The payload is ascending — iterate FORWARD so state.events keeps its
    // single invariant oldest -> newest (P1-4): the MAX_EVENTS overflow
    // splice(0, …) then always drops OLD data, never new data.
    var addedEvt = false;
    for (i = 0; i < (r.events || []).length; i++) {
      p = r.events[i];
      var side = String(p.side || "");
      var kind = side === "sell" ? "fill" : "sale";
      var before = state.events.length;
      pushEvent({
        t: +p.time || 0,
        price: +p.price || 0,
        kind: kind,
        side: side,
        outlier: !!p.outlier,
        key: p.eventKey || "",
        tokenId: String(p.tokenId || ""),
        tx: String(p.tx || ""),
        buyer: String(p.buyer || ""),
        seller: String(p.seller || ""),
        currency: String(p.currency || ""),
      });
      if (state.events.length !== before) addedEvt = true;
    }
    // Invariant guard for long-running incremental merges: if any source
    // ever hands us out-of-order data, sort once instead of letting the
    // overflow splice eat the wrong end (P1-4).
    for (var o = 1; o < state.events.length; o++) {
      if (state.events[o].t < state.events[o - 1].t) {
        state.events.sort(function (a, b) { return a.t - b.t; });
        break;
      }
    }
    // Mid series (derived, Rust-side EMA of clean bucket medians over the
    // FULL window — the incremental tail is a warm continuation, so it may
    // REPLACE the current bucket's point, never graft a cold EMA).
    if (r.mid && r.mid.length) {
      var mid = r.mid.map(function (m) { return { t: +m.time, v: +m.value }; })
        .filter(function (m) { return m.t > 0 && m.v > 0; });
      if (full) state.mid = mid;
      else {
        for (i = 0; i < mid.length; i++) {
          var lastMid = state.mid[state.mid.length - 1];
          if (lastMid && mid[i].t === lastMid.t) state.mid[state.mid.length - 1] = mid[i];
          else if (!lastMid || mid[i].t > lastMid.t) state.mid.push(mid[i]);
        }
      }
    }
    // Server candles (audit B5): single source for the OHLC/volume panes.
    // Incremental payloads carry the buckets the cursor touches, rebuilt
    // server-side from complete history — replace the same bucket, append
    // newer ones; never rebuild from the scatter tail.
    if (r.candles && r.candles.length) {
      var cds = r.candles.map(function (c) {
        return { t: +c.t, o: +c.o, h: +c.h, l: +c.l, c: +c.c, v: +c.v, n: +c.n };
      }).filter(function (c) { return c.t > 0 && c.o > 0; });
      if (full) {
        state.srvCandles = cds;
      } else {
        for (i = 0; i < cds.length; i++) {
          var lastCd = state.srvCandles[state.srvCandles.length - 1];
          if (lastCd && cds[i].t === lastCd.t) state.srvCandles[state.srvCandles.length - 1] = cds[i];
          else if (!lastCd || cds[i].t > lastCd.t) state.srvCandles.push(cds[i]);
        }
      }
    }
    // Best-offer history overlay.
    if (r.offerHistory && r.offerHistory.length) {
      var of = [];
      for (i = 0; i < r.offerHistory.length; i++) {
        var q = r.offerHistory[i];
        if (+q.time > 0 && q.best != null && +q.best > 0) of.push({ t: +q.time, v: +q.best });
      }
      if (of.length) state.offerHist = of;
    }
    // Listings count history (listing_snapshots).
    var addedListed = false;
    for (i = 0; i < (r.listedHistory || []).length; i++) {
      var lh = r.listedHistory[i];
      var last = state.listed[state.listed.length - 1];
      if (last && +lh.time <= last.t) continue;
      state.listed.push({ t: +lh.time, v: +lh.value });
      addedListed = true;
    }
    // Current order book (snapshot; keep the NEWER of the two, §25).
    if (r.volumeSymbol) state.currency = String(r.volumeSymbol).toUpperCase();
    var ob = r.orderBook;
    if (ob && (!book.updatedAt || !ob.updatedAt || +ob.updatedAt >= book.updatedAt)) {
      book.asks = (ob.asks || []).map(function (l) {
        return { price: +l.price, count: +l.count || 1, volume: +l.volume || 0, currency: l.currency || "" };
      }).filter(function (l) { return l.price > 0; }).sort(function (a, b) { return a.price - b.price; });
      book.bids = (ob.bids || []).map(function (l) {
        return { price: +l.price, count: +l.count || 1, volume: +l.volume || 0, currency: l.currency || "" };
      }).filter(function (l) { return l.price > 0; }).sort(function (a, b) { return b.price - a.price; });
      book.updatedAt = +ob.updatedAt || Date.now() / 1000;
      lastDepth = null;
    }
    invalidateFloor();
    if (full) {
      renderAll();
      state.bootstrapped[state.slug] = Date.now();
    } else {
      if (addedEvt) renderFloorSoon();
      if (addedListed) renderSubsSoon();
      else renderSubsSoon();
      scheduleDraw();
    }
  }

  // ----- series data builders ---------------------------------------------

  var floorPtsCache = null;
  var floorTimesCache = null;

  function invalidateFloor() {
    floorPtsCache = null;
    floorTimesCache = null;
  }

  /** Merged floor: authoritative history + live tail beyond it, bucketed to
   *  min-per-bucket with small gaps forward-filled from the LAST KNOWN
   *  price (audit B6: the old fill seeded gap buckets with the NEXT known
   *  price — a lookahead that drew the future into the past). Cached — the
   *  autoscale provider calls this every pan frame. */
  function floorPoints() {
    if (floorPtsCache) return floorPtsCache;
    var by = new Map();
    var i, b;
    for (i = 0; i < state.authFloor.length; i++) {
      var a = state.authFloor[i];
      b = bucket(a.at);
      if (!by.has(b) || a.price < by.get(b)) by.set(b, a.price);
    }
    var authEnd = state.authFloor.length ? state.authFloor[state.authFloor.length - 1].at : 0;
    for (i = 0; i < state.liveFloor.length; i++) {
      var s = state.liveFloor[i];
      if (s.t <= authEnd) continue; // authoritative wins over the live book
      b = bucket(s.t);
      if (!by.has(b) || s.v < by.get(b)) by.set(b, s.v);
    }
    var keys = Array.from(by.keys()).sort(function (x, y) { return x - y; });
    var pts = [];
    var prev = 0;
    var prevV = 0;
    for (i = 0; i < keys.length; i++) {
      var t = keys[i];
      var v = by.get(t);
      if (prev && t - prev > state.tf && t - prev <= state.tf * 4) {
        for (var g = prev + state.tf; g < t; g += state.tf) pts.push({ time: g, value: prevV });
      }
      pts.push({ time: t, value: v });
      prev = t;
      prevV = v;
    }
    floorPtsCache = pts;
    return pts;
  }

  function saleEvents() {
    return state.events.filter(function (e) { return e.kind === "sale" || e.kind === "fill"; });
  }

  /** Currency rule for local sums (audit B6 — mirrors the Rust side's
   *  `currency_compatible`): a trade joins chart-currency aggregations when
   *  it matches the chart currency case-insensitively, is the wrapped form
   *  (ETH/WETH), or carries no symbol (legacy/native rows). Different
   *  assets are never converted or summed together. */
  function curAccepts(sym) {
    var s = String(sym || "").trim().toUpperCase();
    if (!s) return true;
    var cur = String(state.currency || "").trim().toUpperCase();
    if (!cur) return true;
    return s === cur || s === "W" + cur || cur === "W" + s;
  }

  /** Volume histogram — the server candles' `v` (chart-currency sales only,
   *  audit B5/B6). One source with the OHLC pane; a local re-sum over the
   *  scatter events mixed currencies and re-derived history from a capped
   *  tail. Color follows the candle's direction. */
  function volumePoints() {
    return state.srvCandles.map(function (c) {
      return {
        time: c.t,
        value: +c.v.toFixed(4),
        color: c.c >= c.o ? C.volUp : C.volDown,
      };
    });
  }

  /** Candle series — server-built OHLC over the full aggregation window
   *  (audit B5). The scatter tail is deliberately NOT the source: it is
   *  capped, so rebuilding from it truncated history. */
  function candlePoints() {
    return state.srvCandles.map(function (c) {
      return { time: c.t, open: c.o, high: c.h, low: c.l, close: c.c };
    });
  }

  function listedPoints() {
    var by = new Map();
    for (var i = 0; i < state.listed.length; i++) {
      var s = state.listed[i];
      by.set(bucket(s.t), s.v); // last sample in the bucket wins
    }
    return Array.from(by.entries())
      .sort(function (a, b) { return a[0] - b[0]; })
      .map(function (kv) { return { time: kv[0], value: kv[1] }; });
  }

  /** Wilder RSI(14) over the bucketed floor closes. Returns [] when fewer
   *  than 15 meaningful points — an honest empty, never a fake 50. */
  function rsiPoints() {
    var pts = floorPoints();
    if (pts.length < 15) return [];
    var period = 14;
    var out = [];
    var avgGain = 0, avgLoss = 0;
    for (var i = 1; i < pts.length; i++) {
      var delta = pts[i].value - pts[i - 1].value;
      var gain = Math.max(delta, 0);
      var loss = Math.max(-delta, 0);
      if (i <= period) {
        avgGain += gain;
        avgLoss += loss;
        if (i === period) {
          avgGain /= period;
          avgLoss /= period;
          var rs0 = avgLoss === 0 ? Infinity : avgGain / avgLoss;
          out.push({ time: pts[i].time, value: avgLoss === 0 ? 100 : 100 - 100 / (1 + rs0) });
        }
      } else {
        avgGain = (avgGain * (period - 1) + gain) / period;
        avgLoss = (avgLoss * (period - 1) + loss) / period;
        var rs = avgLoss === 0 ? Infinity : avgGain / avgLoss;
        out.push({ time: pts[i].time, value: avgLoss === 0 ? 100 : 100 - 100 / (1 + rs) });
      }
    }
    return out;
  }

  // ----- robust autoscale --------------------------------------------------

  function quantile(sorted, q) {
    if (!sorted.length) return null;
    var idx = Math.min(sorted.length - 1, Math.max(0, Math.round(q * (sorted.length - 1))));
    return sorted[idx];
  }

  /** Robust price range for the visible window: visible FLOOR values and
   *  visible EVENT prices pooled together, then quantile-clipped (2/98) so a
   *  historical floor spike (or one 100x sale) cannot flatten the market
   *  region into a sliver. The CURRENT floor is always inside the range, the
   *  floor never dips below zero, and clipped outliers stay drawn — the axis
   *  simply refuses to worship them (zoom out to see them). */
  function robustRange() {
    var pts = floorPoints();
    if (!pts.length) return null;
    var from = visRange ? visRange.from : pts[0].time;
    var to = visRange ? visRange.to : pts[pts.length - 1].time;
    var floorNow = pts[pts.length - 1].value;
    var lo = Infinity, hi = -Infinity;
    var pool = [];
    for (var i = 0; i < pts.length; i++) {
      if (pts[i].time >= from - state.tf && pts[i].time <= to + state.tf) pool.push(pts[i].value);
    }
    var evs = state.events;
    for (var j = 0; j < evs.length; j++) {
      // Strong outliers (rolling-median flagged, Rust side) stay DRAWN but
      // are excluded from the autoscale pool — one 5×-floor sweep cannot
      // flatten the market region (§34, §35).
      if (evs[j].outlier) continue;
      if (evs[j].t >= from - state.tf && evs[j].t <= to + state.tf && evs[j].price > 0) {
        pool.push(evs[j].price);
      }
    }
    if (pool.length >= 8) {
      pool.sort(function (a, b) { return a - b; });
      var loQ = quantile(pool, 0.02);
      var hiQ = quantile(pool, 0.98);
      lo = Math.min(loQ, floorNow);
      // Relative cap: quantiles alone cannot clip a spike that occupies ≥2 %
      // of the pooled points, and a 6× historical peak still flattens the
      // live market into a sliver. The normal region is ~2.2× around the
      // CURRENT floor; anything above stays drawn but off-axis (zoom out).
      var cap = floorNow > 0 ? floorNow * 2.2 : hiQ;
      hi = Math.min(hiQ, cap);
      hi = Math.max(hi, floorNow);
    } else {
      for (var m = 0; m < pool.length; m++) {
        if (pool[m] < lo) lo = pool[m];
        if (pool[m] > hi) hi = pool[m];
      }
    }
    if (!isFinite(lo) || !isFinite(hi) || hi <= lo) return null;
    if (hi < lo * 1.02) hi = lo * 1.02; // degenerate flat series still needs a band
    var pad = (hi - lo) * 0.05 || hi * 0.05;
    return { minValue: Math.max(0, lo - pad), maxValue: hi + pad };
  }

  // ----- rendering ---------------------------------------------------------

  function fmtDepthV(v) {
    v = +v || 0;
    if (v >= 1000) return Math.round(v).toLocaleString();
    return v.toLocaleString(undefined, { maximumFractionDigits: 2 });
  }

  function fmtPrice(p) {
    if (state.cur === "usd" && state.usd > 0) return "$" + (p * state.usd).toFixed(2);
    return p >= 1 ? p.toFixed(4) : p.toFixed(5);
  }


  function renderFloor() {
    if (!floorSeries || !state.ready) return;
    var pts = floorPoints();
    floorSeries.setData(state.wantFloor && !state.candles ? pts : []);
    if (candleSeries) candleSeries.setData(state.candles ? candlePoints() : []);
    if (volSeries) volSeries.setData(state.wantVol ? volumePoints() : []);
    if (midSeries) {
      var midPts = state.wantMid ? state.mid.filter(function (m) { return m.v > 0; }) : [];
      midSeries.setData(midPts);
    }
    if (offerSeries) {
      var ofOn = false;
      try { ofOn = !!($("os-ind-offer") && $("os-ind-offer").checked); } catch (e) { /* ignore */ }
      offerSeries.setData(ofOn ? state.offerHist : []);
    }
    renderOverlayIndicators(pts);
    updateBadges();
  }

  /** SMA / EMA / Bollinger over the active base series. Computed ONLY on
   *  data change (renderFloor), never per mousemove/pan (§43) — LWC caches
   *  series data and the autoscale provider reads cached points. */
  function renderOverlayIndicators(basePts) {
    if (smaSeries) {
      var on = false, period = 20;
      try {
        var cb = $("os-ind-sma"), pi = $("os-ind-sma-p");
        on = !!(cb && cb.checked);
        period = Math.max(2, Math.min(500, parseInt(pi && pi.value, 10) || 20));
      } catch (e) { /* ignore */ }
      smaSeries.setData(on ? movingAverage(basePts, period) : []);
    }
    if (emaSeries) {
      var onE = false, periodE = 20;
      try {
        var cbE = $("os-ind-ema"), piE = $("os-ind-ema-p");
        onE = !!(cbE && cbE.checked);
        periodE = Math.max(2, Math.min(500, parseInt(piE && piE.value, 10) || 20));
      } catch (e) { /* ignore */ }
      emaSeries.setData(onE ? expMovingAverage(basePts, periodE) : []);
    }
    if (bbUpper && bbLower) {
      var onB = false, periodB = 20, dev = 2;
      try {
        var cbB = $("os-ind-bb"), piB = $("os-ind-bb-p"), pdB = $("os-ind-bb-d");
        onB = !!(cbB && cbB.checked);
        periodB = Math.max(2, Math.min(500, parseInt(piB && piB.value, 10) || 20));
        dev = Math.max(0.5, Math.min(5, parseFloat(pdB && pdB.value) || 2));
      } catch (e) { /* ignore */ }
      if (onB) {
        var bb = bollinger(basePts, periodB, dev);
        bbUpper.setData(bb.upper);
        bbLower.setData(bb.lower);
      } else {
        bbUpper.setData([]);
        bbLower.setData([]);
      }
    }
  }

  function movingAverage(pts, period) {
    var out = [];
    var sum = 0;
    for (var i = 0; i < pts.length; i++) {
      sum += pts[i].value;
      if (i >= period) sum -= pts[i - period].value;
      if (i >= period - 1) out.push({ time: pts[i].time, value: sum / period });
    }
    return out;
  }

  function expMovingAverage(pts, period) {
    var out = [];
    if (pts.length < period) return out;
    var k = 2 / (period + 1);
    var ema = pts[0].value;
    for (var i = 1; i < pts.length; i++) {
      ema += (pts[i].value - ema) * k;
      if (i >= period - 1) out.push({ time: pts[i].time, value: ema });
    }
    return out;
  }

  function bollinger(pts, period, dev) {
    var upper = [], lower = [];
    for (var i = period - 1; i < pts.length; i++) {
      var mean = 0;
      for (var j = i - period + 1; j <= i; j++) mean += pts[j].value;
      mean /= period;
      var sq = 0;
      for (var j2 = i - period + 1; j2 <= i; j2++) sq += (pts[j2].value - mean) * (pts[j2].value - mean);
      var sd = Math.sqrt(sq / period);
      upper.push({ time: pts[i].time, value: mean + dev * sd });
      lower.push({ time: pts[i].time, value: mean - dev * sd });
    }
    return { upper: upper, lower: lower };
  }

  function renderSubs() {
    if (listSeries) {
      var lp = listedPoints();
      listSeries.setData(lp);
      // Honest collecting state: fewer than 2 meaningful samples is not yet
      // history — say so instead of leaving an unexplained blank pane.
      var note = $("os-listings-note");
      if (note) note.classList.toggle("hidden", lp.length >= 2);
    }
    if (rsiSeries) {
      var r = rsiPoints();
      rsiSeries.setData(r);
      var el = $("os-rsi-val");
      if (el) el.textContent = r.length ? r[r.length - 1].value.toFixed(1) : "—";
    }
    updateBadges();
  }

  function updateBadges() {
    var el = $("os-listings-val");
    if (el) {
      var pts = state.listed;
      el.textContent = pts.length ? String(pts[pts.length - 1].v) : "—";
    }
  }

  var floorRaf = false;
  function renderFloorSoon() {
    if (floorRaf) return;
    floorRaf = true;
    requestAnimationFrame(function () {
      floorRaf = false;
      renderFloor();
      scheduleDraw();
    });
  }
  var subsRaf = false;
  function renderSubsSoon() {
    if (subsRaf) return;
    subsRaf = true;
    requestAnimationFrame(function () {
      subsRaf = false;
      renderSubs();
    });
  }

  function renderAll() {
    if (!state.ready) return;
    renderFloor();
    renderSubs();
    scheduleDraw();
    mainChart && mainChart.timeScale().fitContent();
    syncSubRangesFromMain(mainChart ? mainChart.timeScale().getVisibleRange() : null);
    if (state.slug) {
      var n = saleEvents().length;
      status(
        floorPoints().length + " floor pts · " + n + " sales · " +
        (state.tf >= 3600 ? state.tf / 3600 + "h" : state.tf / 60 + "m") + " buckets"
      );
    }
  }

  // ----- current order book + Orders/Depth/Off modes (§26–§30) -------------
  //
  // ASKS = live listings (red), BIDS = standing offers (green). Levels are
  // per-price aggregates [{price, count, volume, currency}] from either the
  // market payload (Rust-aggregated) or the OS Buy book feed. The book is a
  // CURRENT snapshot — never persisted as history (§75), and never faked:
  // an empty side simply draws nothing.

  var book = { asks: [], bids: [], updatedAt: 0 };
  /** Last computed depth buckets, kept for the crosshair tooltip. */
  var lastDepth = null;

  function setAsksFromPrices(prices) {
    var by = new Map();
    for (var i = 0; i < (prices || []).length; i++) {
      var p = +prices[i];
      if (!(p > 0)) continue;
      by.set(p, (by.get(p) || 0) + 1);
    }
    book.asks = Array.from(by.entries())
      .sort(function (a, b) { return a[0] - b[0]; })
      .map(function (kv) { return { price: kv[0], count: kv[1], volume: kv[0] * kv[1] }; });
  }

  function setDepthBids(rows) {
    var by = new Map();
    // Currency-aware: keep bids denominated in the chart's pricing currency
    // (e.g. USDG on Robinhood-chain collections) or the legacy ETH/WETH
    // pair. Never assume the chart is in ETH — a USDG collection's standing
    // offers must not be silently dropped when the OS Buy feed drives this.
    var cur = String(state.currency || "").toUpperCase();
    var accepts = function (sym) {
      if (sym === "ETH" || sym === "WETH") return true; // legacy pair
      if (!cur) return true; // chart currency unknown yet: trust the feed
      return sym === cur || sym === "W" + cur; // chart's currency (± wrapped form)
    };
    for (var i = 0; i < (rows || []).length; i++) {
      var r = rows[i];
      var sym = String(r.symbol || "WETH").toUpperCase();
      if (!accepts(sym)) continue;
      var p = +r.price;
      var q = +r.quantity || 1;
      if (!(p > 0)) continue;
      var e = by.get(p) || { price: p, count: 0, volume: 0 };
      e.count += q > 1 ? q : 1; // offer quantity ≈ NFTs bid at this price
      e.volume += p * q;
      by.set(p, e);
    }
    book.bids = Array.from(by.values()).sort(function (a, b) { return b.price - a.price; });
    if (!cur && book.bids.length) {
      // Legacy path before any market payload arrived: adopt the bids' own
      // currency so the depth tooltip stays honest.
      var s0 = String(((rows || [])[0] || {}).symbol || "").toUpperCase();
      if (s0) state.currency = s0;
    }
    lastDepth = null;
    scheduleDraw();
  }

  /** Orders → Depth → Off (§27). Persists; returns the new mode index. */
  function cycleDepth() {
    state.depthMode = (state.depthMode + 1) % 3;
    try { localStorage.setItem("oschart_depth_mode", String(state.depthMode)); } catch (e) { /* ignore */ }
    scheduleDraw();
    return state.depthMode;
  }

  /** LWC's timeToCoordinate is strict: it returns null for any time that is
   *  not an exact data point, so events landing between floor buckets were
   *  silently dropped and the scatter rendered ~2 stray dots instead of the
   *  market cloud (measured on real data: 0 of 75 events rendered). This
   *  maps an arbitrary timestamp to pixels against the cached floor points:
   *  exact-bucket events get the bucket coordinate plus the intra-bucket
   *  fraction of one bar spacing; events inside a data hole interpolate
   *  between the two surrounding anchors (LWC's index spacing makes that
   *  the honest pixel position). */
  function floorTimes() {
    if (!floorTimesCache) {
      floorTimesCache = floorPoints().map(function (p) { return p.time; });
    }
    return floorTimesCache;
  }

  function timeToX(ts, t) {
    var times = floorTimes();
    if (!times.length) return null;
    var bs = 8;
    try {
      var o = ts.options();
      if (o && o.barSpacing > 0) bs = o.barSpacing;
    } catch (e) { /* keep the 8px fallback */ }
    var bt = bucket(t);
    var x0 = ts.timeToCoordinate(bt);
    if (x0 != null) {
      var frac = (t - bt) / state.tf;
      return frac > 0 ? x0 + frac * bs : x0;
    }
    // Hole or edge: binary-search the greatest anchor <= t.
    var lo = 0, hi = times.length - 1, i = -1;
    while (lo <= hi) {
      var mid = (lo + hi) >> 1;
      if (times[mid] <= t) { i = mid; lo = mid + 1; } else { hi = mid - 1; }
    }
    if (i < 0) return ts.timeToCoordinate(times[0]); // before data start: left clamp
    var xi = ts.timeToCoordinate(times[i]);
    if (xi == null) return null;
    if (i === times.length - 1) {
      // Past the last anchor: extend by virtual bar spacings (rightOffset zone).
      return xi + ((t - times[i]) / state.tf) * bs;
    }
    var xn = ts.timeToCoordinate(times[i + 1]);
    if (xn == null) return xi;
    var f = (t - times[i]) / (times[i + 1] - times[i]);
    return xi + f * (xn - xi);
  }

  function fitCanvas(cv) {
    var host = mainEl;
    if (!cv || !host) return null;
    var dpr = Math.max(1, window.devicePixelRatio || 1);
    var w = host.clientWidth, h = host.clientHeight;
    if (cv.width !== Math.round(w * dpr) || cv.height !== Math.round(h * dpr)) {
      cv.width = Math.round(w * dpr);
      cv.height = Math.round(h * dpr);
    }
    cv.style.width = w + "px";
    cv.style.height = h + "px";
    var ctx = cv.getContext("2d");
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    return ctx;
  }

  function drawScatter() {
    var ctx = fitCanvas(scatterCv);
    if (!ctx || !mainChart || !floorSeries) return;
    ctx.clearRect(0, 0, mainEl.clientWidth, mainEl.clientHeight);
    var ts = mainChart.timeScale();
    var vr = ts.getVisibleRange();
    if (!vr) return;
    var n = 0;
    var own = (state.wallet || "").toLowerCase();
    var tradesOnly = state.tradesMode === "own";
    // Global alpha by density: dense scenes read better slightly transparent.
    var density = state.events.length;
    var alpha = density > 1200 ? 0.45 : density > 500 ? 0.65 : 0.85;
    for (var i = 0; i < state.events.length; i++) {
      var e = state.events[i];
      if (e.t < vr.from - state.tf || e.t > vr.to + state.tf) continue;
      if (tradesOnly && !own) break;
      var isOwnBuy = own && e.buyer && e.buyer.toLowerCase() === own;
      var isOwnSell = own && e.seller && e.seller.toLowerCase() === own;
      if (tradesOnly && !isOwnBuy && !isOwnSell) continue;
      var x = timeToX(ts, e.t);
      var y = floorSeries.priceToCoordinate(e.price);
      if (x == null || y == null) continue;
      if (!state.wantSales && !isOwnBuy && !isOwnSell) continue;
      n++;
      if (isOwnBuy || isOwnSell) {
        // Own trades: triangles — shape carries the meaning, color reinforces.
        ctx.globalAlpha = 0.95;
        ctx.beginPath();
        var r = 7;
        if (isOwnBuy) {
          ctx.moveTo(x, y - r);
          ctx.lineTo(x - r * 0.9, y + r * 0.7);
          ctx.lineTo(x + r * 0.9, y + r * 0.7);
          ctx.closePath();
          ctx.fillStyle = C.ownBuy;
        } else {
          ctx.moveTo(x, y + r);
          ctx.lineTo(x - r * 0.9, y - r * 0.7);
          ctx.lineTo(x + r * 0.9, y - r * 0.7);
          ctx.closePath();
          ctx.fillStyle = C.ownSell;
        }
        ctx.fill();
        continue;
      }
      // Execution semantics (§31–§32): the SERVER-derived side picks the
      // color — buy (listing taken) GREEN, sell (offer accepted) salmon,
      // unknown neutral. Never a UI-side guess.
      var color;
      if (e.kind === "listing") color = C.listing;
      else if (e.side === "buy") color = C.saleBuy;
      else if (e.side === "sell") color = C.saleSell;
      else color = e.kind === "fill" ? C.saleSell : C.saleUnknown;
      ctx.globalAlpha = e.kind === "listing" ? alpha * 0.8 : alpha;
      ctx.beginPath();
      ctx.arc(x, y, e.kind === "sale" || e.kind === "fill" ? 3.4 : 2.6, 0, Math.PI * 2);
      ctx.fillStyle = color;
      ctx.fill();
    }
    ctx.globalAlpha = 1;

    drawDrawings(ctx, ts);
  }

  /** Orders/Depth liquidity profile along the right price scale (§27–§30).
   *
   *  ORDERS mode: horizontal bars per price level — red asks, green bids.
   *  Width uses LOG normalization, log(1+count)/log(1+maxCount), so 1 order
   *  next to 50 orders still reads as much smaller, not invisible; the max
   *  width is ~26% of the chart (capped), mirroring the reference layout.
   *
   *  DEPTH mode: cumulative step profile — asks summed ascending, bids
   *  summed descending, drawn as filled step areas from the price scale
   *  leftward. Real counts only: an empty side draws nothing.
   *
   *  Levels come from the CURRENT book (per-price aggregates), re-bucketed
   *  adaptively into the visible axis window so the profile follows pan/
   *  zoom. `lastDepth` keeps the buckets for the crosshair tooltip. */
  function drawDepth() {
    var ctx = fitCanvas(depthCv);
    if (!ctx || !mainChart || !floorSeries) return;
    var w = mainEl.clientWidth, h = mainEl.clientHeight;
    ctx.clearRect(0, 0, w, h);
    if (state.depthMode === 2) {
      lastDepth = null;
      return;
    }
    var range = robustRange();
    if (!range) {
      lastDepth = null;
      return;
    }
    var asks = book.asks, bids = book.bids;
    if (!asks.length && !bids.length) {
      lastDepth = null;
      return;
    }
    var scaleW = 0;
    try { scaleW = mainChart.priceScale("right").width(); } catch (e) { scaleW = 60; }
    // §28: max width ≈ 420px, at least 150px, ~26% of the chart.
    var maxW = Math.min(420, Math.max(150, (w - scaleW) * 0.26));
    var x1 = w - scaleW - 4; // bars grow left from the price scale
    var lo = range.minValue;
    var hi = range.maxValue;

    // Adaptive bucketing of the pooled level distribution into `levels`
    // rows, each row summing count/volume of the levels inside it.
    var levels = 16;
    var pool = [];
    var i, p;
    for (i = 0; i < asks.length; i++) {
      if (asks[i].price >= lo && asks[i].price < hi) pool.push(asks[i].price);
    }
    for (i = 0; i < bids.length; i++) {
      if (bids[i].price >= lo && bids[i].price < hi) pool.push(bids[i].price);
    }
    if (!pool.length) {
      lastDepth = null;
      return;
    }
    pool.sort(function (a, b) { return a - b; });
    var dLo = Math.max(quantile(pool, 0.02), lo);
    var dHi = Math.min(quantile(pool, 0.98), hi);
    if (dHi - dLo < (hi - lo) / levels) {
      dLo = lo;
      dHi = hi; // sparse book: fall back to the axis window
    }
    var step = Math.max((dHi - dLo) / levels, 1e-12);
    var aN = new Array(levels).fill(0), aV = new Array(levels).fill(0);
    var bN = new Array(levels).fill(0), bV = new Array(levels).fill(0);
    var bucketOf = function (price) {
      return Math.min(levels - 1, Math.floor((price - dLo) / step));
    };
    for (i = 0; i < asks.length; i++) {
      p = asks[i].price;
      if (p < dLo || p >= dHi) continue; // off-scale listings stay off-axis
      var ai = bucketOf(p);
      aN[ai] += asks[i].count || 1;
      aV[ai] += asks[i].volume || asks[i].price * (asks[i].count || 1);
    }
    for (i = 0; i < bids.length; i++) {
      p = bids[i].price;
      if (p < dLo || p >= dHi) continue;
      var bi = bucketOf(p);
      bN[bi] += bids[i].count || 1;
      bV[bi] += bids[i].volume || bids[i].price * (bids[i].count || 1);
    }
    lastDepth = { lo: dLo, step: step, aN: aN, aV: aV, bN: bN, bV: bV };

    var cur = state.usd > 0 && state.cur === "usd" ? state.usd : 0;
    var fmtV = function (v) {
      return cur > 0 ? "$" + Math.round(v * cur).toLocaleString() : v.toLocaleString(undefined, { maximumFractionDigits: 2 });
    };

    if (state.depthMode === 0) {
      // ORDERS: log-normalized horizontal bars, one shared scale (§28).
      var maxN = 1;
      for (var k = 0; k < levels; k++) {
        if (aN[k] > maxN) maxN = aN[k];
        if (bN[k] > maxN) maxN = bN[k];
      }
      var logMax = Math.log(1 + maxN);
      for (var b = 0; b < levels; b++) {
        if (!aN[b] && !bN[b]) continue;
        var priceMid = dLo + (b + 0.5) * step;
        var y = floorSeries.priceToCoordinate(priceMid);
        if (y == null || y < 4 || y > h - 4) continue;
        if (aN[b]) {
          var aw = Math.max(2, Math.round((Math.log(1 + aN[b]) / logMax) * maxW));
          ctx.fillStyle = C.depthAsk;
          ctx.fillRect(x1 - aw, y - 4, aw, 7);
        }
        if (bN[b]) {
          var bw = Math.max(2, Math.round((Math.log(1 + bN[b]) / logMax) * maxW));
          ctx.fillStyle = C.depthBid;
          // Bids sit a hair lower in the same slot so overlapping levels
          // read as pressure, not as one thick bar.
          ctx.fillRect(x1 - bw, y + 4, bw, 5);
        }
      }
      return;
    }

    // DEPTH: cumulative step profile (§29). Asks accumulate ascending from
    // the cheapest, bids descend from the priciest — classic depth walls,
    // drawn as per-bucket rects whose width is the running total.
    var cumMaxA = 0, cumMaxB = 0;
    for (var c = 0; c < levels; c++) {
      cumMaxA += aN[c];
      cumMaxB += bN[c];
    }
    var cumMax = Math.max(cumMaxA, cumMaxB, 1);
    var runA = 0, runB = 0;
    for (var m = 0; m < levels; m++) {
      var yTop = floorSeries.priceToCoordinate(dLo + (m + 1) * step);
      var yBot = floorSeries.priceToCoordinate(dLo + m * step);
      if (yTop == null || yBot == null || yBot < 0 || yTop > h) continue;
      var bandH = Math.max(1, yBot - yTop);
      runA += aN[m];
      if (aN[m] || runA) {
        var wA = (runA / cumMax) * maxW;
        if (wA > 0.5) {
          ctx.fillStyle = C.depthAsk;
          ctx.fillRect(x1 - wA, yTop, wA, bandH);
        }
      }
      runB += bN[levels - 1 - m];
      if (bN[levels - 1 - m] || runB) {
        var wB = (runB / cumMax) * maxW;
        if (wB > 0.5) {
          ctx.fillStyle = C.depthBid;
          ctx.fillRect(x1 - wB, yTop + 1, wB, Math.max(1, bandH - 2));
        }
      }
    }
  }

  // ----- drawings ----------------------------------------------------------

  function drawDrawings(ctx, ts) {
    if (!floorSeries) return;
    var all = state.drawings.slice();
    if (state.pending) all.push(state.pending);
    ctx.lineWidth = 1.4;
    ctx.strokeStyle = C.draw;
    ctx.fillStyle = "rgba(185,255,63,0.08)";
    ctx.font = "11px Inter, system-ui, sans-serif";
    ctx.textAlign = "left";
    for (var i = 0; i < all.length; i++) {
      var d = all[i];
      if (d.slug !== state.slug || d.tf !== state.tf) continue;
      if (d.type === "hline") {
        var y = floorSeries.priceToCoordinate(d.p1);
        if (y == null) continue;
        ctx.beginPath();
        ctx.moveTo(0, y);
        ctx.lineTo(mainEl.clientWidth, y);
        ctx.stroke();
      } else if (d.type === "trend" || d.type === "rect") {
        var x1 = timeToX(ts, d.t1), y1 = floorSeries.priceToCoordinate(d.p1);
        var x2 = timeToX(ts, d.t2), y2 = floorSeries.priceToCoordinate(d.p2);
        if (x1 == null || y1 == null || x2 == null || y2 == null) continue;
        ctx.beginPath();
        if (d.type === "trend") {
          ctx.moveTo(x1, y1);
          ctx.lineTo(x2, y2);
          ctx.stroke();
        } else {
          ctx.rect(Math.min(x1, x2), Math.min(y1, y2), Math.abs(x2 - x1), Math.abs(y2 - y1));
          ctx.fill();
          ctx.stroke();
        }
      } else if (d.type === "text") {
        var tx = timeToX(ts, d.t1), ty = floorSeries.priceToCoordinate(d.p1);
        if (tx == null || ty == null) continue;
        ctx.fillStyle = C.draw;
        ctx.fillText(d.text || "", tx + 4, ty - 4);
      }
    }
  }

  var drawUnbind = null;

  function bindDrawTool() {
    var pane = $("os-pane-main");
    if (!pane) return;
    if (drawUnbind) drawUnbind();
    var toData = function (ev) {
      var rect = pane.getBoundingClientRect();
      var x = ev.clientX - rect.left;
      var y = ev.clientY - rect.top;
      var ts = mainChart && mainChart.timeScale();
      if (!ts || !floorSeries) return null;
      var t = ts.coordinateToTime(x);
      var p = floorSeries.coordinateToPrice(y);
      if (t == null || p == null) return null;
      return { t: t, p: p };
    };
    var onDown = function (ev) {
      if (state.tool === "cursor") return;
      var d = toData(ev);
      if (!d) return;
      if (state.tool === "clear") {
        state.drawings = [];
        persistDrawings();
        scheduleDraw();
        return;
      }
      if (state.tool === "hline") {
        state.drawings.push({ type: "hline", t1: d.t, p1: d.p, slug: state.slug, tf: state.tf });
        persistDrawings();
        scheduleDraw();
        return;
      }
      if (state.tool === "text") {
        var txt = window.prompt("Note text (shown on the chart):");
        if (txt) {
          state.drawings.push({ type: "text", t1: d.t, p1: d.p, text: txt.slice(0, 60), slug: state.slug, tf: state.tf });
          persistDrawings();
          scheduleDraw();
        }
        return;
      }
      state.pending = { type: state.tool, t1: d.t, p1: d.p, t2: d.t, p2: d.p, slug: state.slug, tf: state.tf };
    };
    var onMove = function (ev) {
      if (!state.pending) return;
      var d = toData(ev);
      if (!d) return;
      state.pending.t2 = d.t;
      state.pending.p2 = d.p;
      scheduleDraw();
    };
    var onUp = function () {
      if (!state.pending) return;
      var d = state.pending;
      state.pending = null;
      if (d.t1 !== d.t2 || d.p1 !== d.p2) {
        state.drawings.push(d);
        persistDrawings();
      }
      scheduleDraw();
    };
    pane.addEventListener("mousedown", onDown);
    pane.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    drawUnbind = function () {
      pane.removeEventListener("mousedown", onDown);
      pane.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      drawUnbind = null;
    };
  }

  if (typeof window.addEventListener === "function") {
    window.addEventListener(
      "pagehide",
      function (e) {
        if (!e.persisted && drawUnbind) drawUnbind();
      },
      { once: true }
    );
  }

  // ----- crosshair legend --------------------------------------------------

  function esc(s) {
    return String(s == null ? "" : s).replace(/[&<>"]/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c];
    });
  }

  function bindLegend() {
    if (!mainChart) return;
    mainChart.subscribeCrosshairMove(function (param) {
      if (!legendEl) return;
      if (!param || !param.time) {
        legendEl.classList.add("hidden");
        return;
      }
      var t = Number(param.time);
      var fp = floorPoints();
      var byBucket = new Map();
      for (var i = 0; i < fp.length; i++) byBucket.set(fp[i].time, fp[i].value);
      var floor = byBucket.has(t) ? byBucket.get(t) : null;
      var vol = 0;
      var evs = state.events;
      var inBucket = [];
      for (var j = 0; j < evs.length; j++) {
        if (bucket(evs[j].t) === t) {
          // Chart-currency trades only (audit B6): same rule as the volume
          // pane — mixed units are not one number.
          if ((evs[j].kind === "sale" || evs[j].kind === "fill") && curAccepts(evs[j].currency)) {
            vol += evs[j].price;
          }
          inBucket.push(evs[j]);
        }
      }
      var hhmm = new Date(t * 1000).toISOString().slice(11, 16);
      var parts = ["<b>" + hhmm + "</b>"];
      var cur = state.currency || "ETH";
      parts.push(floor != null
        ? '<span class="lg-floor">F ' + floor.toFixed(5) + " " + esc(cur) + "</span>"
        : '<span class="lg-muted">—</span>');
      if (vol > 0) parts.push('<span class="lg-vol">Vol ' + vol.toFixed(4) + " " + esc(cur) + "</span>");
      if (inBucket.length) {
        var top = inBucket.slice().sort(function (a, b) { return b.price - a.price; })[0];
        var label = top.kind === "listing" ? "L" : top.kind === "fill" ? "S" : "B";
        parts.push('<span class="lg-sale">' + esc(label) + " #" + esc(top.tokenId) + " @ " + top.price.toFixed(5) + "</span>");
        if (inBucket.length > 1) parts.push('<span class="lg-muted">+' + (inBucket.length - 1) + " more</span>");
      }
      // Depth at the hovered price level (§30): Listings 6 orders · 540
      // total / Bids 20 orders · 1000 total — only what really sits there.
      if (lastDepth && floor != null) {
        var di = Math.floor((floor - lastDepth.lo) / lastDepth.step);
        if (di >= 0 && di < lastDepth.aN.length) {
          var a = lastDepth.aN[di], av = lastDepth.aV[di];
          var bd = lastDepth.bN[di], bv = lastDepth.bV[di];
          var sym = book.asks[0] && book.asks[0].currency ? " " + esc(book.asks[0].currency) : "";
          if (a || bd) {
            parts.push(
              '<span class="lg-depth">' +
              (a ? 'Listings <i class="a">' + a + " order" + (a === 1 ? "" : "s") + " · " + fmtDepthV(av) + sym + " total</i>" : "") +
              (a && bd ? " / " : "") +
              (bd ? 'Bids <i class="b">' + bd + " order" + (bd === 1 ? "" : "s") + " · " + fmtDepthV(bv) + sym + " total</i>" : "") +
              "</span>"
            );
          }
        }
      }
      legendEl.innerHTML = parts.join("  ");
      legendEl.classList.remove("hidden");
    });
  }

  // ----- pane sync ---------------------------------------------------------

  var rangeSyncRaf = 0;

  /** Master-slave sync: the MAIN chart is the single authority. Listings and
   *  RSI are passive indicator panes — they RECEIVE the main's range and
   *  never push back. The previous symmetric sync let the three charts fight
   *  during a drag: LWC normalizes/clamps a requested range per its own data
   *  extent, each programmatic push emitted another range event AFTER the
   *  guard flag had been released, and the loop read as visible jitter.
   *  Coalesced into one rAF per frame. */
  function syncSubRangesFromMain(range) {
    if (!range) return;
    if (rangeSyncRaf) cancelAnimationFrame(rangeSyncRaf);
    rangeSyncRaf = requestAnimationFrame(function () {
      rangeSyncRaf = 0;
      try {
        listChart && listChart.timeScale().setVisibleRange(range);
      } catch (e) {
        /* empty sub chart — nothing to align yet */
      }
      try {
        rsiChart && rsiChart.timeScale().setVisibleRange(range);
      } catch (e) {
        /* empty sub chart — nothing to align yet */
      }
      scheduleDraw();
    });
  }

  function bindSync() {
    // The ONLY range subscription: main → subs. No reverse path exists, so
    // no feedback loop is possible regardless of how LWC clamps sub ranges.
    mainChart.timeScale().subscribeVisibleTimeRangeChange(function (range) {
      visRange = range || null;
      syncSubRangesFromMain(range);
      scheduleDraw();
    });
  }

  /** Indicator panes are not independent charts: lock their horizontal
   *  interaction so a stray drag on Listings/RSI cannot desync (or fight)
   *  the master scale. Crosshair stays. */
  function lockSubChartInteraction(ch) {
    ch.applyOptions({
      handleScroll: {
        mouseWheel: false,
        pressedMouseMove: false,
        horzTouchDrag: false,
        vertTouchDrag: false,
      },
      handleScale: {
        axisPressedMouseMove: { time: false, price: true },
        mouseWheel: false,
        pinch: false,
      },
    });
  }

  function scheduleDraw() {
    if (rafPending) return;
    rafPending = true;
    requestAnimationFrame(function () {
      rafPending = false;
      drawScatter();
      drawDepth();
    });
  }

  // ----- construction ------------------------------------------------------

  function baseOptions(showTimeAxis, attribution) {
    if (attribution === undefined) attribution = true;
    // LWC v4+ reads attributionLogo from `layout` — a root-level key is
    // silently ignored and every pane grows its own TradingView mark.
    return {
      layout: {
        background: { type: "solid", color: "transparent" },
        textColor: C.text,
        fontFamily: "Inter, ui-sans-serif, system-ui, -apple-system, 'Segoe UI', sans-serif",
        fontSize: 11,
        attributionLogo: attribution,
      },
      grid: {
        vertLines: { color: C.grid },
        horzLines: { color: C.grid },
      },
      rightPriceScale: {
        borderColor: C.axis,
        autoScale: true,
        scaleMargins: { top: 0.06, bottom: 0.06 },
      },
      timeScale: {
        visible: !!showTimeAxis,
        borderColor: C.axis,
        timeVisible: true,
        secondsVisible: false,
        barSpacing: 8,
        minBarSpacing: 4,
        rightOffset: 5,
      },
      crosshair: {
        mode: LC.CrosshairMode.Normal,
        vertLine: { color: "rgba(146,155,173,0.5)", width: 1, style: 3, labelBackgroundColor: "#272E3B" },
        horzLine: { color: "rgba(146,155,173,0.5)", width: 1, style: 3, labelBackgroundColor: "#272E3B" },
      },
      localization: {
        priceFormatter: function (p) { return fmtPrice(p); },
      },
      handleScale: { axisPressedMouseMove: { time: true, price: true } },
    };
  }

  function buildMain() {
    mainChart = LC.createChart(mainEl, baseOptions(false));
    floorSeries = mainChart.addLineSeries({
      color: C.floor,
      lineWidth: 2,
      priceLineColor: C.floor,
      lastValueVisible: true,
      priceLineVisible: true,
      crosshairMarkerBorderColor: C.floor,
      crosshairMarkerBackgroundColor: "#0E1119",
      autoscaleInfoProvider: function (base) {
        var res = base();
        var range = robustRange();
        if (!range) return res;
        return { priceRange: range, margins: res && res.margins };
      },
    });
    candleSeries = mainChart.addCandlestickSeries({
      upColor: "#44C987",
      downColor: "#E45D5A",
      borderUpColor: "#44C987",
      borderDownColor: "#E45D5A",
      wickUpColor: "#44C987",
      wickDownColor: "#E45D5A",
      visible: false,
      autoscaleInfoProvider: function (base) {
        var res = base();
        var range = robustRange();
        if (!range) return res;
        return { priceRange: range, margins: res && res.margins };
      },
    });
    volSeries = mainChart.addHistogramSeries({
      priceScaleId: "ostvol",
      priceFormat: { type: "volume" },
      priceLineVisible: false,
      lastValueVisible: false,
      color: C.volUp,
    });
    mainChart.priceScale("ostvol").applyOptions({
      scaleMargins: { top: 0.8, bottom: 0 },
    });
    midSeries = mainChart.addLineSeries({
      color: C.mid,
      lineWidth: 1.6,
      lineStyle: 2,
      priceLineVisible: false,
      lastValueVisible: false,
      crosshairMarkerVisible: false,
      title: "MID",
    });
    offerSeries = mainChart.addLineSeries({
      color: C.offer,
      lineWidth: 1.4,
      lineStyle: 3,
      priceLineVisible: false,
      lastValueVisible: false,
      crosshairMarkerVisible: false,
      title: "OFFER",
    });
    smaSeries = mainChart.addLineSeries({
      color: C.sma,
      lineWidth: 1.3,
      priceLineVisible: false,
      lastValueVisible: false,
      crosshairMarkerVisible: false,
      title: "SMA",
    });
    emaSeries = mainChart.addLineSeries({
      color: C.ema,
      lineWidth: 1.3,
      priceLineVisible: false,
      lastValueVisible: false,
      crosshairMarkerVisible: false,
      title: "EMA",
    });
    bbUpper = mainChart.addLineSeries({
      color: C.bb,
      lineWidth: 1,
      priceLineVisible: false,
      lastValueVisible: false,
      crosshairMarkerVisible: false,
      title: "BB+",
    });
    bbLower = mainChart.addLineSeries({
      color: C.bb,
      lineWidth: 1,
      priceLineVisible: false,
      lastValueVisible: false,
      crosshairMarkerVisible: false,
      title: "BB-",
    });
  }

  function buildList() {
    // Sub panes drop the duplicated TradingView mark; the main chart keeps
    // the attribution, so the library is still credited in the UI.
    listChart = LC.createChart(listEl, baseOptions(false, false));
    lockSubChartInteraction(listChart);
    listSeries = listChart.addLineSeries({
      color: C.listings,
      lineWidth: 1.6,
      priceLineColor: C.listings,
      lastValueVisible: true,
      priceLineVisible: false,
      crosshairMarkerVisible: false,
      // Listed count is a discrete step function (183 → 180 → 175), not a
      // smooth diagonal; LWC v4 supports stepped lines.
      lineType: LC.LineType ? LC.LineType.WithSteps : undefined,
    });
    listChart.priceScale("right").applyOptions({ scaleMargins: { top: 0.22, bottom: 0.1 } });
  }

  function buildRsi() {
    rsiChart = LC.createChart(rsiEl, baseOptions(true, false));
    lockSubChartInteraction(rsiChart);
    rsiSeries = rsiChart.addLineSeries({
      color: C.rsi,
      lineWidth: 1.6,
      priceLineVisible: false,
      lastValueVisible: true,
      priceFormat: { type: "price", precision: 1, minMove: 0.1 },
      autoscaleInfoProvider: function () {
        return { priceRange: { minValue: 0, maxValue: 100 } };
      },
    });
    [30, 50, 70].forEach(function (lvl) {
      rsiSeries.createPriceLine({
        price: lvl,
        color: lvl === 50 ? "rgba(255,255,255,0.10)" : "rgba(169,138,247,0.25)",
        lineWidth: 1,
        lineStyle: 3,
        axisLabelVisible: false,
        title: "",
      });
    });
  }

  var resizeRaf = 0;

  /** Resize coalesced into one rAF: the observer watches three containers,
   *  so a single layout change used to run the full resize pass up to three
   *  times back-to-back. applyOptions({width,height}) with unchanged
   *  clientWidth/Height is idempotent and never feeds back into layout —
   *  panning cannot resize the absolutely-positioned chart hosts at all. */
  function resizeAll() {
    if (resizeRaf) return;
    resizeRaf = requestAnimationFrame(function () {
      resizeRaf = 0;
      if (mainChart && mainEl) mainChart.applyOptions({ width: mainEl.clientWidth, height: mainEl.clientHeight });
      if (listChart && listEl) listChart.applyOptions({ width: listEl.clientWidth, height: listEl.clientHeight });
      if (rsiChart && rsiEl) rsiChart.applyOptions({ width: rsiEl.clientWidth, height: rsiEl.clientHeight });
      scheduleDraw();
    });
  }

  // ----- toolbar -----------------------------------------------------------

  function bindToolbar() {
    var tfGroup = $("os-tf-group");
    if (tfGroup && !tfGroup._ost) {
      tfGroup._ost = true;
      tfGroup.querySelectorAll(".ost-tf").forEach(function (btn) {
        btn.addEventListener("click", function () {
          var tf = Number(btn.dataset.tf) || 300;
          if (tf === state.tf) return;
          state.tf = tf;
          invalidateFloor();
          // The dashboard's floor-history duration follows the timeframe —
          // let the page re-request it instead of waiting for the 45s tick.
          try { document.dispatchEvent(new CustomEvent("os-tf-change", { detail: { tf } })); } catch (e) { /* ignore */ }
          tfGroup.querySelectorAll(".ost-tf").forEach(function (b) { b.classList.toggle("is-on", b === btn); });
          renderAll();
        });
      });
    }
    var eth = $("os-cur-eth"), usd = $("os-cur-usd");
    if (eth && !eth._ost) {
      eth._ost = true;
      eth.addEventListener("click", function () { setCur("eth"); });
      usd && usd.addEventListener("click", function () {
        if (!(state.usd > 0)) return;
        setCur("usd");
      });
    }
    var indBtn = $("btn-os-indicators");
    if (indBtn && !indBtn._ost) {
      indBtn._ost = true;
      indBtn.addEventListener("click", function (e) {
        e.stopPropagation();
        $("os-indicators-menu") && $("os-indicators-menu").classList.toggle("hidden");
        $("os-mytrades-menu") && $("os-mytrades-menu").classList.add("hidden");
      });
    }
    var mtBtn = $("btn-os-mytrades");
    if (mtBtn && !mtBtn._ost) {
      mtBtn._ost = true;
      mtBtn.addEventListener("click", function (e) {
        e.stopPropagation();
        $("os-mytrades-menu") && $("os-mytrades-menu").classList.toggle("hidden");
        $("os-indicators-menu") && $("os-indicators-menu").classList.add("hidden");
      });
    }
    document.addEventListener("click", function () {
      $("os-indicators-menu") && $("os-indicators-menu").classList.add("hidden");
      $("os-mytrades-menu") && $("os-mytrades-menu").classList.add("hidden");
    });
    bindIndToggle("os-ind-listings", "os-pane-listings", function (on) {
      if (listChart && listEl) listChart.applyOptions({ width: on ? listEl.clientWidth : 0 });
      renderSubsSoon();
    });
    bindIndToggle("os-ind-rsi", "os-pane-rsi", function (on) {
      if (rsiChart && rsiEl) rsiChart.applyOptions({ width: on ? rsiEl.clientWidth : 0 });
      renderSubsSoon();
    });
    var volCb = $("os-ind-vol");
    if (volCb && !volCb._ost) {
      volCb._ost = true;
      volCb.addEventListener("change", function () {
        state.wantVol = !!volCb.checked;
        renderFloorSoon();
      });
    }
    // Overlay indicators: checkbox toggles + period/dev params recompute on
    // change — still data-change driven, never per pointer event (§42-§43).
    ["os-ind-sma", "os-ind-ema", "os-ind-bb", "os-ind-offer"].forEach(function (id) {
      var cb = $(id);
      if (cb && !cb._ost) {
        cb._ost = true;
        cb.addEventListener("change", function () { renderFloorSoon(); });
      }
    });
    ["os-ind-sma-p", "os-ind-ema-p", "os-ind-bb-p", "os-ind-bb-d"].forEach(function (id) {
      var inp = $(id);
      if (inp && !inp._ost) {
        inp._ost = true;
        inp.addEventListener("change", function () { renderFloorSoon(); });
      }
    }
    );
    // Sync the Orders/Depth/Off toolbar label with the persisted mode.
    var ordersBtn = $("btn-os-orders");
    if (ordersBtn) {
      var labels = ["Orders", "Depth", "Off"];
      ordersBtn.textContent = labels[state.depthMode];
      ordersBtn.classList.toggle("is-on", state.depthMode !== 2);
      ordersBtn.setAttribute("aria-pressed", state.depthMode !== 2 ? "true" : "false");
    }
    var candlesBtn = $("btn-os-candles");
    if (candlesBtn && !candlesBtn._ost) {
      candlesBtn._ost = true;
      candlesBtn.addEventListener("click", function () {
        state.candles = !state.candles;
        candlesBtn.classList.toggle("is-on", state.candles);
        candlesBtn.setAttribute("aria-pressed", String(state.candles));
        candlesBtn.title = state.candles
          ? "Server-built OHLC from chart-currency sale events per bucket"
          : "Build OHLC from chart-currency sale events per bucket (server-side)";
        renderFloor();
        scheduleDraw();
      });
      candlesBtn.title = "Build OHLC from chart-currency sale events per bucket (server-side)";
    }
    var fl = $("os-tgl-floor"), ml = $("os-tgl-mid"), sl = $("os-tgl-sales");
    if (fl && !fl._ost) {
      fl._ost = true;
      fl.addEventListener("click", function () {
        state.wantFloor = !state.wantFloor;
        fl.classList.toggle("is-on", state.wantFloor);
        fl.setAttribute("aria-pressed", String(state.wantFloor));
        renderFloor();
      });
    }
    if (ml && !ml._ost) {
      ml._ost = true;
      ml.addEventListener("click", function () {
        state.wantMid = !state.wantMid;
        ml.classList.toggle("is-on", state.wantMid);
        ml.setAttribute("aria-pressed", String(state.wantMid));
        renderFloor();
      });
    }
    if (sl && !sl._ost) {
      sl._ost = true;
      sl.addEventListener("click", function () {
        state.wantSales = !state.wantSales;
        sl.classList.toggle("is-on", state.wantSales);
        sl.setAttribute("aria-pressed", String(state.wantSales));
        scheduleDraw();
      });
    }
    var mtMenu = $("os-mytrades-menu");
    if (mtMenu && !mtMenu._ost) {
      mtMenu._ost = true;
      mtMenu.querySelectorAll("input[name=os-mytrades-mode]").forEach(function (radio) {
        radio.addEventListener("change", function () {
          state.tradesMode = radio.value;
          scheduleDraw();
        });
      });
    }
    var resetBtn = $("os-chart-reset");
    if (resetBtn && !resetBtn._ost) {
      resetBtn._ost = true;
      resetBtn.addEventListener("click", function () {
        mainChart && mainChart.timeScale().fitContent();
        syncSubRangesFromMain(mainChart ? mainChart.timeScale().getVisibleRange() : null);
      });
    }
    if (mainEl && !mainEl._ostDbl) {
      mainEl._ostDbl = true;
      mainEl.addEventListener("dblclick", function () {
        mainChart && mainChart.timeScale().fitContent();
      });
    }
    document.querySelectorAll(".ost-dtool").forEach(function (btn) {
      if (btn._ost) return;
      btn._ost = true;
      btn.addEventListener("click", function () {
        if (btn.disabled) return;
        var tool = btn.dataset.osTool || "cursor";
        if (tool === "clear") {
          state.drawings = [];
          persistDrawings();
          scheduleDraw();
          return;
        }
        state.tool = tool;
        state.pending = null;
        document.querySelectorAll(".ost-dtool").forEach(function (b) {
          b.classList.toggle("is-on", b === btn && tool !== "clear");
        });
        mainEl && (mainEl.style.cursor = tool === "cursor" ? "" : "crosshair");
      });
    });
    bindDrawTool();
  }

  function bindIndToggle(cbId, paneId, after) {
    var cb = $(cbId);
    if (!cb || cb._ost) return;
    cb._ost = true;
    var apply = function () {
      var pane = $(paneId);
      if (pane) pane.classList.toggle("hidden", !cb.checked);
      try { localStorage.setItem("osind_" + cbId, cb.checked ? "1" : "0"); } catch (e) { /* ignore */ }
      after && after(cb.checked);
      setTimeout(resizeAll, 30);
    };
    cb.addEventListener("change", apply);
    try {
      var saved = localStorage.getItem("osind_" + cbId);
      if (saved === "0" && cb.checked) { cb.checked = false; apply(); }
    } catch (e) { /* ignore */ }
  }

  function setCur(cur) {
    state.cur = cur === "usd" && state.usd > 0 ? "usd" : "eth";
    var eth = $("os-cur-eth"), usd = $("os-cur-usd");
    if (eth) eth.classList.toggle("is-on", state.cur === "eth");
    if (usd) usd.classList.toggle("is-on", state.cur === "usd");
    if (mainChart) mainChart.applyOptions({ localization: { priceFormatter: function (p) { return fmtPrice(p); } } });
  }

  // ----- public API --------------------------------------------------------

  function ensure() {
    mainEl = $("os-chart-canvas");
    listEl = $("os-listings-chart");
    rsiEl = $("os-rsi-chart");
    scatterCv = $("os-market-scatter");
    depthCv = $("os-depth-overlay");
    legendEl = $("os-chart-legend");
    if (!mainEl || !listEl || !rsiEl) return;
    if (state.ready) {
      resizeAll();
      renderAll();
      return;
    }
    buildMain();
    buildList();
    buildRsi();
    bindSync();
    bindLegend();
    bindToolbar();
    state.ready = true;
    resizeObs = new ResizeObserver(resizeAll);
    resizeObs.observe(mainEl);
    resizeObs.observe(listEl);
    resizeObs.observe(rsiEl);
    resizeAll();
    renderAll();
  }

  function setSlug(slug) {
    if (!slug || slug === state.slug) return state.slug;
    state.slug = slug;
    state.events = [];
    state.seenEvt = {};
    state.evtCount = 0;
    state.liveFloor = [];
    state.authFloor = [];
    state.srvCandles = [];
    invalidateFloor();
    state.listed = [];
    state.mid = [];
    state.offerHist = [];
    state.drawings = [];
    state.pending = null;
    book = { asks: [], bids: [], updatedAt: 0 };
    lastDepth = null;
    loadPersisted();
    if (state.ready) renderAll();
    return state.slug;
  }

  window.OsTerminalChart = {
    ensure: ensure,
    setSlug: setSlug,
    setWallet: function (addr) { state.wallet = String(addr || "").toLowerCase(); scheduleDraw(); },
    setUsdRate: function (rate) {
      state.usd = +rate > 0 ? +rate : 0;
      var usd = $("os-cur-usd");
      if (usd) {
        usd.disabled = !(state.usd > 0);
        usd.title = state.usd > 0 ? "Show USD (ETH ≈ $" + state.usd.toFixed(0) + ")" : "USD needs an ETH/USD quote";
      }
      if (state.cur === "usd" && !(state.usd > 0)) setCur("eth");
    },
    onBookReport: onBookReport,
    onSales: onSales,
    onDashboard: onDashboard,
    setDepthBids: setDepthBids,
    ingestHistory: ingestHistory,
    ingestMarket: ingestMarket,
    cycleDepth: cycleDepth,
    status: status,
    refresh: function () { renderAll(); },
    currentSlug: function () { return state.slug; },
    currentTf: function () { return state.tf; },
    chartTimeframe: function () { return TF_TO_TIMEFRAME[state.tf] || "one_day"; },
    needsBootstrap: function () { return !state.bootstrapped[state.slug]; },
    suspend: function () { /* ResizeObserver survives hidden sizing */ },
    // Internal hooks for the headless ingestion contract test
    // (tests/chart_ingest.mjs). Not a public API — do not call from the UI.
    _test: {
      evtKey: evtKey,
      state: function () { return state; },
      ingestMarket: ingestMarket,
      floorPoints: floorPoints,
      candlePoints: candlePoints,
      volumePoints: volumePoints,
      reset: function () {
        state.events = [];
        state.seenEvt = {};
        state.evtCount = 0;
        state.srvCandles = [];
        state.mid = [];
        state.liveFloor = [];
        state.authFloor = [];
        state.tf = 300;
        state.currency = "";
        invalidateFloor();
        state.slug = "test";
      },
    },
  };
})();
