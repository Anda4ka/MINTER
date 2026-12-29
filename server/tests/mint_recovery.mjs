import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const app = readFileSync(new URL("../ui/app.js", import.meta.url), "utf8");
function section(start, end) {
  const from = app.indexOf(start);
  const to = app.indexOf(end, from);
  assert.ok(from >= 0 && to > from);
  return app.slice(from, to);
}

function setup() {
  const calls = [];
  const log = [];
  const rows = new Map();
  const response = {};
  const elements = new Map();
  const $ = (id) => {
    if (!elements.has(id)) elements.set(id, { classList: { contains: () => false }, dataset: {} });
    return elements.get(id);
  };
  const task = { id: "task-1", status: "ready" };
  let phase;
  let summary;
  let onEvent;
  const context = {
    $, console,
    window: {
      __MINTER_STREAM_STATUS__: "live",
      __TAURI__: { event: { listen(_event, callback) {
        onEvent = callback;
        return Promise.resolve(() => {});
      } } },
    },
    invokeSafe: async (cmd) => {
      calls.push(cmd);
      return response[cmd] ?? null;
    },
    t: (key) => key,
    getLang: () => "en",
    nowMs: () => 1000,
    findAnyTask: (id) => id === task.id ? task : null,
    isScatterTask: () => false,
    calUpcomingStart: (drop) => drop.stages[0].startTime,
    calDropSoldOut: () => false,
    activeTaskId: null,
    mintStopping: false,
    rawLocalRun: false,
    mintRows: rows,
    setMintPhaseBanner: (...args) => { phase = args; },
    clearMintLog: () => { log.length = 0; },
    appendMintLog: (line) => log.push(line),
    ensureMintRow: (address) => {
      if (!rows.has(address)) rows.set(address, {});
      return rows.get(address);
    },
    onMintEvent: (ev) => log.push(ev.payload.message),
    applyMintSummary: (value) => { summary = value; },
    persistFor() {}, setMintUiRunning() {}, reconcileTaskRunState() {}, updateTaskGroupStats() {},
    updateMintLogHiddenNote() {}, scheduleMcStats() {}, scheduleMintTableRender() {},
  };
  const entry = runInNewContext(
    section("let mintListener = null;", "function startMintRunWatch()") +
    section("let homeNowRequest = 0;", "function showMain()") +
    "\n({ mintRunWatch, refreshHomeNow })", context,
  );
  return { ...entry, $, response, calls, rows, log, task,
    phase: () => phase, summary: () => summary, emit: (payload) => onEvent({ payload }) };
}

const running = {
  runId: 7, running: true, kind: "mint", taskId: "task-1", stage: "confirm", phaseLabel: "Waiting for receipts",
  revision: 600,
  wallets: { "0xabc": { address: "0xabc", status: "SENT", txHash: "0xtest" } },
  logs: [{ message: "sent before reload" }],
};

test("a reload restores wallet state and a later poll restores the final result", async () => {
  const ui = setup();
  ui.response.mint_status = running;
  ui.response.mint_snapshot = running;
  await ui.mintRunWatch();
  assert.equal(ui.task.status, "running");
  assert.deepEqual(ui.phase(), ["confirm", "Waiting for receipts"]);
  assert.equal(ui.rows.get("0xabc").tx, "0xtest");
  ui.emit({ runId: 7, revision: 600, message: "stale replay" });
  ui.emit({ runId: 7, revision: 601, message: "new confirmation" });
  assert.deepEqual(ui.log, ["sent before reload", "new confirmation"]);
  const summary = { confirmed: 1 };
  ui.response.mint_status = { running: false };
  ui.response.mint_snapshot = { ...running, running: false, summary, stage: "done" };
  await ui.mintRunWatch();
  assert.equal(ui.task.status, "done");
  assert.equal(ui.summary(), summary);
});

test("a reconnect replaces missed data; an empty or failed run renders safely", async () => {
  const ui = setup();
  await ui.mintRunWatch();
  assert.equal(ui.phase(), undefined);
  ui.response.mint_status = running;
  ui.response.mint_snapshot = running;
  await ui.mintRunWatch();
  ui.response.mint_snapshot = { ...running, stage: "fire", phaseLabel: "Retrying", logs: [{ message: "missed" }] };
  await ui.mintRunWatch(true);
  assert.deepEqual(ui.log, ["missed"]);
  ui.response.mint_status = { running: false };
  ui.response.mint_snapshot = { ...running, running: false, error: "No wallets unlocked", stage: "error" };
  await ui.mintRunWatch();
  assert.equal(ui.task.status, "error");
  assert.equal(ui.$("mint-summary").textContent, "No wallets unlocked");
});

test("Home Now uses quiet empty, active, and scan failure values", async () => {
  const ui = setup();
  await ui.refreshHomeNow();
  assert.equal(ui.$("home-now-mint-value").textContent, "home.nowIdle");
  assert.equal(ui.$("home-now-copy-value").textContent, "—");
  ui.response.mint_snapshot = { ...running, kind: "raw", slug: "contract" };
  ui.response.copy_mint_status = { running: true, config: { watch: ["a", "b"] } };
  ui.response.calendar_get_feed = { drops: [
    { name: "Later", stages: [{ startTime: 60 }] },
    { name: "Next", stages: [{ startTime: 30 }] },
  ] };
  ui.response.calendar_snapshot = { entries: [{ name: "Drop", scannedAt: 5, eligibleWallets: 1, wallets: 4 }] };
  await ui.refreshHomeNow();
  assert.equal(ui.$("home-now-mint").dataset.goto, "raw");
  assert.match(ui.$("home-now-drop-value").textContent, /^Next ·/);
  assert.match(ui.$("home-now-wl-value").textContent, /^Drop ·/);
  ui.response.calendar_scan_status = { lastError: "error", lastFinishedAt: 6 };
  await ui.refreshHomeNow();
  assert.equal(ui.$("home-now-wl-value").textContent, "home.nowScanError");
});
