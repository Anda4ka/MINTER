import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const app = readFileSync(new URL("../ui/app.js", import.meta.url), "utf8");

function section(start, end) {
  const from = app.indexOf(start);
  const to = app.indexOf(end, from);
  assert.ok(from >= 0 && to > from, `missing app.js section: ${start}`);
  return app.slice(from, to);
}

const source = [
  section("function invoke(cmd", "/**\n * `invoke` that"),
  section("function rawSelectedChain()", "/** @type"),
  section("function clearRawResults()", "async function runRawProbe()"),
  section("function applyRawTemplate(", 'const RAW_DROPS_KEY'),
  section("function rawFnArgTypes(", '$("btn-raw-discover")'),
  section("function rawPreset()", "function setRawNavLive("),
  section("let rawWalletParams", "function formatProofArray("),
  section("function updateRawWalletSummary(", '$("raw-proofs-file")?.addEventListener'),
  section("function rawAtTimeUnix()", 'document.querySelectorAll(".raw-mode-chip").forEach((btn) => {\n  btn.addEventListener'),
  section("function startLocalRawRun(", "function ethStrToWei("),
  section("function ethStrToWei(", '$("btn-raw-stop")?.addEventListener'),
  section('$("raw-chain")?.addEventListener("change"', '$("raw-qty")?.addEventListener("change", scheduleRawProbe)'),
].join("\n");

const collection = "0x" + "a".repeat(40);
const seaDrop = "0x00005ea00ac477b1030ce78506496e8c2de24bf5";
const wallet = "0x" + "b".repeat(40);
const site = "https://example.com/drop";
const report = {
  kind: "seadrop",
  contract: collection,
  stages: [{
    name: "Public",
    status: "upcoming",
    startTime: 2000000000,
    plan: {
      target: seaDrop,
      function: "mintPublic(address,address,address,uint256)",
      params: [collection, wallet, wallet, "2"],
      valueEth: "0.02",
      quantity: 2,
      check: "ok",
    },
  }],
  otherFunctions: [],
  otherContracts: [],
  warnings: [],
};

class Element {
  value = "";
  checked = false;
  disabled = false;
  children = [];
  classList = { add() {}, remove() {}, toggle() {} };
  listeners = new Map();
  #text = "";

  get textContent() { return this.#text; }
  set textContent(text) {
    this.#text = text;
    this.children = [];
  }
  appendChild(child) { this.children.push(child); }
  addEventListener(event, handler) {
    if (!this.listeners.has(event)) this.listeners.set(event, []);
    this.listeners.get(event).push(handler);
  }
  async dispatch(event) {
    await Promise.all((this.listeners.get(event) || []).map((handler) => handler()));
  }
}

function setup() {
  const elements = new Map();
  const calls = [];
  const requests = [];
  const el = (id) => {
    if (!elements.has(id)) elements.set(id, new Element());
    return elements.get(id);
  };
  el("raw-chain").value = "base";
  el("raw-contract").value = collection;
  el("raw-qty").value = "2";
  el("raw-auto-url").value = site;
  el("raw-dry").checked = true;
  const applyRawTemplate = runInNewContext(source + "\napplyRawTemplate", {
    document: {
      getElementById: el,
      querySelectorAll: () => [],
      createElement: () => new Element(),
    },
    window: {
      __TAURI__: { core: { invoke(cmd, args) {
        calls.push({ cmd, args });
        if (cmd !== "detect_raw_mint") return Promise.resolve([]);
        return new Promise((resolve, reject) => requests.push({ resolve, reject }));
      } } },
    },
    t: (key) => key,
    selectedRawWallets: () => [wallet],
    ensureLiveConfirm: async ({ dryRun }) => ({ ok: true, confirm: dryRun ? null : "LIVE" }),
    scheduleRawProbe() {},
    setupMintListener: async () => {},
    addrKey: (address) => address.toLowerCase(),
    escapeHtml: (value) => value,
    shortAddr: (value) => value,
    localMintVersion: 0,
    localMintRunId: null,
    rawLocalRun: false,
    rawResultMap: new Map(),
    rawResultChain: null,
    appendRawLog() {},
    formatSweepRows: () => "",
    setRawNavLive() {},
  });
  return {
    el, calls, requests, applyRawTemplate,
    runDetect: () => el("btn-raw-auto").dispatch("click"),
    use: () => el("raw-auto-result").children.find((child) => child.type === "button"),
    change: async (id, value, event = "change") => {
      el(id).value = value;
      await el(id).dispatch(event);
    },
  };
}

async function detect(ui) {
  const run = ui.runDetect();
  ui.requests.at(-1).resolve(report);
  await run;
  const use = ui.use();
  assert.ok(use);
  return use;
}

test("an in-flight Base detection is discarded when switching to Ethereum", async () => {
  const ui = setup();
  const old = ui.runDetect();
  assert.equal(ui.calls[0].args.chain, "base");
  await ui.change("raw-chain", "ethereum");
  assert.equal(ui.el("raw-auto-result").textContent, "");
  assert.equal(ui.el("btn-raw-auto").disabled, false);

  const current = ui.runDetect();
  assert.equal(ui.calls[1].args.chain, "ethereum");
  ui.requests[0].resolve(report);
  await old;
  assert.equal(ui.use(), undefined);
  assert.equal(ui.el("btn-raw-auto").disabled, true);

  ui.requests[1].resolve(report);
  await current;
  assert.ok(ui.use());
});

test("switching chains discards the old result and any applied plan", async () => {
  const ui = setup();
  const oldUse = await detect(ui);
  await oldUse.dispatch("click");
  assert.equal(ui.el("raw-contract").value, seaDrop);
  assert.equal(ui.el("raw-at-ts").value, "2000000000");

  await ui.change("raw-chain", "ethereum");
  assert.equal(ui.use(), undefined);
  await oldUse.dispatch("click");
  for (const id of ["raw-contract", "raw-fn", "raw-params", "raw-value", "raw-at-ts"]) {
    assert.equal(ui.el(id).value, "", id);
  }
  await ui.el("btn-raw-mint").dispatch("click");
  ui.el("raw-dry").checked = false;
  await ui.el("btn-raw-mint").dispatch("click");
  await ui.el("btn-raw-sniper").dispatch("click");
  assert.deepEqual(ui.calls.map(({ cmd }) => cmd), ["detect_raw_mint"]);
});

test("a network change via a template cannot carry the detected custom call", async () => {
  const ui = setup();
  await (await detect(ui)).dispatch("click");
  ui.applyRawTemplate({ chain: "ethereum", contract: collection, preset: "custom" });
  assert.equal(ui.use(), undefined);
  await ui.el("btn-raw-mint").dispatch("click");
  assert.equal(ui.el("raw-fn").value, "");
  assert.deepEqual(ui.calls.map(({ cmd }) => cmd), ["detect_raw_mint"]);
});

test("the same-network plan applies and dry-runs with its exact call data", async () => {
  const ui = setup();
  await (await detect(ui)).dispatch("click");
  await ui.el("btn-raw-mint").dispatch("click");
  const { cmd, args: { input } } = ui.calls[1];
  assert.equal(cmd, "raw_mint");
  assert.equal(input.chain, "base");
  assert.equal(input.dryRun, true);
  assert.equal(input.contract, seaDrop);
  assert.equal(input.function, report.stages[0].plan.function);
  assert.deepEqual(Array.from(input.params), report.stages[0].plan.params);
  assert.equal(input.valueEth, "0.02");

  await detect(ui);
  assert.equal(ui.calls[2].args.contract, collection);
});

test("changing the contract, URL or quantity invalidates detection even if restored", async () => {
  for (const [id, changed] of [
    ["raw-contract", wallet],
    ["raw-auto-url", "https://example.com/other"],
    ["raw-qty", "3"],
  ]) {
    const ui = setup();
    const original = ui.el(id).value;
    const pending = ui.runDetect();
    await ui.change(id, changed, "input");
    await ui.change(id, original, "input");
    ui.requests[0].resolve(report);
    await pending;
    assert.equal(ui.use(), undefined, id);

    const oldUse = await detect(ui);
    ui.el(id).value = changed;
    await oldUse.dispatch("click");
    assert.equal(ui.el("raw-fn").value, "", id);
    assert.equal(ui.use(), undefined, id);
  }
});

test("empty input and errors on the current request remain visible", async () => {
  const ui = setup();
  ui.el("raw-contract").value = "";
  ui.el("raw-auto-url").value = "";
  await ui.runDetect();
  assert.equal(ui.el("raw-auto-result").textContent, "raw.auto.need");
  assert.deepEqual(ui.calls, []);

  ui.el("raw-auto-url").value = site;
  const pending = ui.runDetect();
  ui.requests[0].reject(new Error("detection failed"));
  await pending;
  assert.equal(ui.el("raw-auto-result").textContent, "Error: detection failed");
  assert.equal(ui.el("btn-raw-auto").disabled, false);
});
