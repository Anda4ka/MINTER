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
  const snapshots = new Map();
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
    invokeSafe: async (cmd, args, opts) => {
      calls.push(cmd);
      if (args?.runId != null) return snapshots.get(args.runId) ?? null;
      if (response[cmd] instanceof Error) return opts.fallback;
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
    lastMintChain: "ethereum",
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
    renderTaskLists() {},
    updateMintLogHiddenNote() {}, scheduleMcStats() {}, scheduleMintTableRender() {},
  };
  const entry = runInNewContext(
    section("let mintListener = null;", "function startMintRunWatch()") +
    section("let homeNowRequest = 0;", "function showMain()") +
    section("function explorerTxUrlLocal", "/** Virtualized tbody") +
    "\n({ mintRunWatch, refreshHomeNow, mintCancelArgs, explorer: (hash) => explorerTxUrlLocal(lastMintChain, hash) })", context,
  );
  return { ...entry, $, response, snapshots, calls, rows, log, task,
    phase: () => phase, summary: () => summary, emit: (payload) => onEvent({ payload }) };
}

const running = {
  runId: 7, running: true, kind: "mint", taskId: "task-1", stage: "confirm", phaseLabel: "Waiting for receipts",
  revision: 600, startedAt: 100,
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

test("a first poll restores a completed, failed, or cancelled task status", async () => {
  for (const [result, status] of [
    [{ summary: { confirmed: 1 } }, "done"],
    [{ error: "No wallets unlocked" }, "error"],
    [{ error: "Cancelled by operator" }, "ready"],
  ]) {
    const ui = setup();
    ui.response.mint_status = { running: false };
    ui.response.mint_snapshot = { ...running, running: false, ...result };
    await ui.mintRunWatch();
    assert.equal(ui.task.status, status);
  }
});

test("a replacement run restores the adopted run's result before adopting the new run", async () => {
  const ui = setup();
  ui.response.mint_status = ui.response.mint_snapshot = running;
  await ui.mintRunWatch();
  assert.equal(ui.mintCancelArgs(false).runId, 7);
  assert.equal(ui.mintCancelArgs(true), undefined);
  const summary = { confirmed: 1 };
  ui.snapshots.set(7, { ...running, running: false, summary });
  ui.response.mint_status = ui.response.mint_snapshot = {
    ...running, runId: 8, kind: "scatter", taskId: "other", stage: "prep", phaseLabel: "Starting",
  };
  await ui.mintRunWatch();
  assert.equal(ui.task.status, "done");
  assert.equal(ui.summary(), summary);
  assert.equal(ui.mintCancelArgs(false).runId, 8);
  assert.deepEqual(ui.phase(), ["prep", "Starting"]);
});

test("a run reusing the last completed ID and timestamp replaces the finished banner", async () => {
  const ui = setup();
  ui.response.mint_status = { running: false };
  ui.response.mint_snapshot = { ...running, running: false, stage: "done", summary: { confirmed: 1 } };
  await ui.mintRunWatch();
  assert.deepEqual(ui.phase(), ["done", "mint.recoveryDone"]);
  ui.response.mint_status = ui.response.mint_snapshot = running;
  await ui.mintRunWatch();
  assert.equal(ui.task.status, "running");
  assert.deepEqual(ui.phase(), ["confirm", "Waiting for receipts"]);
});

test("recovered and live chain metadata selects the explorer before completion", async () => {
  const ui = setup();
  ui.response.mint_status = ui.response.mint_snapshot = { ...running, kind: "scatter", chain: "base" };
  await ui.mintRunWatch();
  assert.equal(ui.explorer("0xtest"), "https://basescan.org/tx/0xtest");
  ui.emit({ runId: 7, kind: "scatter", revision: 601, chain: "137" });
  assert.equal(ui.explorer("0xtest"), "https://polygonscan.com/tx/0xtest");
});

test("Home Now distinguishes an unavailable mint status and links to Scatter", async () => {
  const ui = setup();
  ui.response.mint_snapshot = new Error("offline");
  await ui.refreshHomeNow();
  assert.equal(ui.$("home-now-mint-value").textContent, "home.nowUnavailable");
  ui.response.mint_snapshot = { ...running, kind: "scatter" };
  await ui.refreshHomeNow();
  assert.equal(ui.$("home-now-mint").dataset.goto, "scatter");
  ui.response.mint_snapshot = null;
  await ui.refreshHomeNow();
  assert.equal(ui.$("home-now-mint-value").textContent, "home.nowIdle");
  assert.equal(ui.$("home-now-mint").dataset.goto, "tasks");
});

test("the mobile drawer wraps focus with Tab and restores it on close", () => {
  const listeners = new Map();
  const document = {
    addEventListener: (name, cb) => listeners.set(name, cb),
    removeEventListener: (name) => listeners.delete(name),
    contains: () => true,
  };
  class HTMLElement {
    offsetParent = {};
    focus() { document.activeElement = this; }
  }
  const toggle = new HTMLElement();
  toggle.setAttribute = () => {};
  const first = new HTMLElement();
  const last = new HTMLElement();
  let open = false;
  const sidebar = {
    classList: { contains: () => open, toggle: (_, next) => { open = next; } },
    querySelector: () => first,
    querySelectorAll: () => [first, last],
    contains: (el) => el === first || el === last,
  };
  const elements = { "main-sidebar": sidebar, "mobile-nav-toggle": toggle, "nav-backdrop": {} };
  const mobileNav = { matches: true };
  const setMobileNav = runInNewContext(
    section("const focusTraps = ", "addPageCleanup(() => {\n  for (const overlay") +
    section("function setMobileNav(", '$("mobile-nav-toggle").addEventListener') +
    "\nsetMobileNav", { document, HTMLElement, mobileNav, $: (id) => elements[id] },
  );

  toggle.focus();
  setMobileNav(true);
  assert.equal(document.activeElement, first);
  let prevented = false;
  last.focus();
  listeners.get("keydown")({ key: "Tab", preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(document.activeElement, first);
  setMobileNav(false);
  assert.equal(listeners.has("keydown"), false);
  assert.equal(document.activeElement, toggle);
  assert.equal(sidebar.inert, true);

  setMobileNav(true);
  mobileNav.matches = false;
  setMobileNav(false);
  assert.equal(listeners.has("keydown"), false);
  assert.equal(sidebar.inert, false);
});
