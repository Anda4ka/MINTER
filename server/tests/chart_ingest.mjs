// Headless ingestion contract test for the MARKET chart module
// (P0-3 identity, P1-4 ascending invariant). Runs the REAL
// ui/os-terminal-chart.js in a stubbed browser environment — no DOM
// rendering happens (ensure() is never called), only the data path.
//
// Run: node tests/chart_ingest.mjs   (Node >= 18)

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

// ---- minimal browser stubs --------------------------------------------------
globalThis.window = { LightweightCharts: {} };
globalThis.document = {
  getElementById: () => null,
  addEventListener: () => {},
  querySelectorAll: () => [],
};
globalThis.localStorage = {
  _m: new Map(),
  getItem(k) { return this._m.has(k) ? this._m.get(k) : null; },
  setItem(k, v) { this._m.set(k, String(v)); },
  removeItem(k) { this._m.delete(k); },
};
globalThis.requestAnimationFrame = () => 0;
globalThis.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} };

const code = readFileSync(path.join(root, "ui", "os-terminal-chart.js"), "utf8");
(0, eval)(code);

const OST = globalThis.window.OsTerminalChart;
if (!OST) {
  console.error("FATAL: OsTerminalChart did not load");
  process.exit(1);
}
const t = OST._test;

let pass = 0, fail = 0;
function check(name, cond) {
  if (cond) { pass++; console.log(`PASS  ${name}`); }
  else { fail++; console.log(`FAIL  ${name}`); }
}

// ---- P0-3: two same-second BUYs with different tx/token both survive ------
t.reset();
const sameSecond = 1_700_000_000;
t.ingestMarket(
  {
    floor: [],
    events: [
      { time: sameSecond, price: 1.0, side: "buy", outlier: false,
        eventKey: "sale:0xtx1:11", tokenId: "11", tx: "0xtx1",
        buyer: "0xb1", seller: "0xs1", currency: "USDG" },
      { time: sameSecond, price: 1.1, side: "buy", outlier: false,
        eventKey: "sale:0xtx2:12", tokenId: "12", tx: "0xtx2",
        buyer: "0xb2", seller: "0xs2", currency: "USDG" },
    ],
  },
  { full: true }
);
let evs = t.state().events;
check("same-second trades: both survive payload ingestion", evs.length === 2);
check(
  "same-second trades: distinct identities (token/tx/buyer/seller kept)",
  evs[0].tokenId === "11" && evs[0].tx === "0xtx1" && evs[0].buyer === "0xb1" &&
  evs[1].tokenId === "12" && evs[1].tx === "0xtx2" && evs[1].buyer === "0xb2"
);

// Re-ingesting the same payload (reconnect overlap) dedupes by eventKey.
t.ingestMarket(
  {
    floor: [],
    events: [
      { time: sameSecond, price: 1.0, side: "buy", outlier: false,
        eventKey: "sale:0xtx1:11", tokenId: "11", tx: "0xtx1" },
    ],
  },
  {}
);
evs = t.state().events;
check("eventKey dedupe: overlap re-ingest adds nothing", evs.length === 2);

// Legacy fallback key still distinguishes tx-less rows by time+kind.
check(
  "evtKey fallback for feed rows without eventKey",
  t.evtKey({ t: 5, tokenId: "1", kind: "listing" }) !==
  t.evtKey({ t: 5, tokenId: "2", kind: "listing" })
);

// ---- P1-4: ascending invariant across long-running incremental merges ------
t.reset();
let ok = true;
let clock = 1_700_100_000;
// Full load, then 40 incremental waves of 50 events each, plus a
// deliberately stale overlapping wave — the state must stay ascending.
const full = [];
for (let i = 0; i < 500; i++) full.push(mk(clock - 500 + i));
t.ingestMarket({ floor: [], events: full }, { full: true });
for (let wave = 0; wave < 40; wave++) {
  clock += 50;
  const batch = [];
  for (let i = 0; i < 50; i++) batch.push(mk(clock - 50 + i));
  // Every 7th wave repeats the previous one (reconnect overlap).
  t.ingestMarket({ floor: [], events: wave % 7 === 0 ? batch.slice(25) : batch }, {});
  const st = t.state().events;
  for (let i = 1; i < st.length; i++) if (st[i].t < st[i - 1].t) { ok = false; break; }
  if (!ok) break;
}
evs = t.state().events;
check("ascending invariant oldest -> newest across incremental merges", ok);
check("newest data survived (no splice of the wrong end)", evs.length > 0 && evs[evs.length - 1].t === clock - 1);
check("no duplicates after overlaps", new Set(evs.map((e) => t.evtKey(e))).size === evs.length);

function mk(t) {
  return {
    time: t,
    price: 1 + (t % 97) / 100,
    side: t % 3 === 0 ? "sell" : "buy",
    outlier: false,
    eventKey: "sale:0x" + t.toString(16) + ":" + t,
    tokenId: String(t % 1000),
    tx: "0x" + t.toString(16),
    buyer: "0xb" + (t % 7),
    seller: "0xs" + (t % 11),
    currency: "USDG",
  };
}

// ---- audit B5: candles + volume come from the server's full-window set ----
t.reset();
t.ingestMarket(
  {
    floor: [],
    events: [mk(1_700_200_010), mk(1_700_200_020)],
    // Server candles with a DIFFERENT open than the scatter fragment would
    // produce — proves the pane draws the server series, not a local rebuild.
    candles: [
      { t: 1_700_200_000, o: 0.5, h: 1.5, l: 0.4, c: 1.2, v: 7.7, n: 9 },
    ],
    volumeSymbol: "USDG",
  },
  { full: true }
);
let cd = t.candlePoints();
check("candles: pane renders the server series", cd.length === 1 && cd[0].open === 0.5 && cd[0].high === 1.5);
let vp = t.volumePoints();
check("volume: histogram uses server candle volumes", vp.length === 1 && vp[0].value === 7.7);

// Incremental: the touched bucket arrives REBUILT with full history —
// replace same-t, append newer; never rebuild from the events tail.
t.ingestMarket(
  {
    floor: [],
    events: [mk(1_700_200_500)],
    candles: [
      { t: 1_700_200_000, o: 0.6, h: 1.6, l: 0.5, c: 1.3, v: 9.1, n: 11 },
      { t: 1_700_200_300, o: 1.1, h: 1.4, l: 1.0, c: 1.2, v: 3.3, n: 3 },
    ],
  },
  {}
);
cd = t.candlePoints();
check(
  "candles: incremental replaces the same bucket and appends newer",
  cd.length === 2 &&
    cd[0].time === 1_700_200_000 && cd[0].open === 0.6 && cd[0].high === 1.6 &&
    cd[1].time === 1_700_200_300 && cd[1].open === 1.1
);

// ---- audit B5: incremental Mid replaces the current bucket, stays warm ----
t.reset();
t.ingestMarket(
  {
    floor: [],
    events: [],
    mid: [
      { time: 1_700_300_000, value: 2.0 },
      { time: 1_700_300_300, value: 2.1 },
    ],
  },
  { full: true }
);
t.ingestMarket({ floor: [], events: [], mid: [{ time: 1_700_300_300, value: 2.05 }] }, {});
let midArr = t.state().mid;
check(
  "mid: incremental revises the current bucket instead of duplicating it",
  midArr.length === 2 && midArr[1].t === 1_700_300_300 && midArr[1].v === 2.05
);
t.ingestMarket({ floor: [], events: [], mid: [{ time: 1_700_300_600, value: 2.2 }] }, {});
midArr = t.state().mid;
check("mid: newer buckets append after the revised one", midArr.length === 3 && midArr[2].v === 2.2);

// ---- audit B6: floor gap fill carries the LAST price forward, no lookahead --
t.reset();
t.ingestMarket(
  {
    // Points bucketing to 900 (2.0) and 2100 (3.0) with tf=300: buckets
    // 1200/1500/1800 are gaps (3 ≤ the ≤4 fill limit). They must read 2.0
    // (the previous price), never 3.0 (the next known one — lookahead).
    floor: [
      { time: 1000, value: 2.0 },
      { time: 2100, value: 3.0 },
    ],
    events: [],
  },
  { full: true }
);
let fp = t.floorPoints();
const gapVals = fp.filter((p) => p.time > 900 && p.time < 2100).map((p) => p.value);
check(
  "floor gap fill carries the previous price (no lookahead)",
  gapVals.length === 3 && gapVals.every((v) => v === 2.0),
  "gap buckets: " + JSON.stringify(gapVals)
);
check("floor: real points keep their own values", fp[fp.length - 1].value === 3.0);

console.log(`\n${pass + fail} checks: ${pass} passed, ${fail} failed`);
process.exit(fail ? 1 : 0);
