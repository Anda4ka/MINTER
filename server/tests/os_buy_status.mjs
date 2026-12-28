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
  section("function parseOsCollectionSlug", '/** @type {null | "filter" | "rule"} */'),
  section("function fillOsRowEl(", "function renderOsListings("),
  section("async function buyOsListingRow(", '$("btn-os-switch")'),
].join("\n");

const txA = "0x" + "a".repeat(64);
const txB = "0x" + "b".repeat(64);
const row = { tokenId: 42, priceEth: 1, chain: "robinhood", orderHash: "first" };
const a = { ...row, contract: "0x" + "a".repeat(40) };
const b = { ...row, contract: "0x" + "b".repeat(40) };

function setup() {
  const els = new Map();
  const buys = [];
  const timers = [];
  const input = { value: "" };
  let buy = null;
  let activeRow = null;
  let scan;
  let reply = "";
  let results = [];
  const ctx = {
    buyerWallet: "buyer",
    document: {
      hidden: false,
      getElementById: (id) => els.get(id),
      createElement: () => ({
        addEventListener(event, handler) { this[event] = handler; },
      }),
    },
    window: {
      __TAURI__: { core: { invoke: async (cmd, args) => {
        if (cmd === "os_buy_results") return results;
        assert.equal(cmd, "buy_os_listing");
        buys.push(args.input);
        if (reply instanceof Error) throw reply;
        return reply;
      } } },
    },
    localStorage: { getItem: () => null, setItem() {} },
    setInterval() {},
    setTimeout: (fn) => timers.push(fn),
    ensureMintAudio() {},
    loadOsFilterState() {},
    clearOsRowEls() { buy = null; },
    setOsFilterMode() {},
    renderOsSession() {},
    async scanOsListings() { if (scan) scan(); },
    osGlobalMax: () => null,
    osPinnedBuyerInfo: () => null,
    osActiveFloor: () => 1,
    osVsFloor: () => ({ kind: "is-floor", text: "FLOOR" }),
    osKeyTrait: () => "",
    osHotFlags: () => [],
    osListingBorn: () => Date.now(),
    osListedAge: () => ({ text: "now" }),
    escapeHtml: String,
    osErrFatal: (msg) => /reverted on chain/i.test(msg),
    renderOsSniperState() {},
    async refreshOsBuyerBalance() {},
    showToast() {},
    osActSig: "",
    renderOsListings() {
      if (!activeRow) return;
      ui.fillOsRowEl({
        _osRow: activeRow,
        querySelector: () => ({ appendChild: (el) => { buy = el; } }),
      }, activeRow, Date.now(), 1);
    },
  };
  els.set("os-snipe-slug", input);
  els.set("btn-os-scan", { addEventListener(_, fn) { this.click = fn; } });
  const ui = runInNewContext(source + `
    ({ buyOsListingRow, checkOsBuyResults, fillOsRowEl,
       show(slug, row) { osLastSlug = slug; lastOsListings = [row]; },
       hidden(row) { return osHidden.has(osBuyOrderKey(row)); } })
  `, ctx);
  return {
    buys,
    timers,
    button: () => buy,
    hidden: ui.hidden,
    switchTo(slug, row) {
      input.value = slug;
      scan = () => {
        activeRow = row;
        ui.show(slug, row);
        ctx.renderOsListings();
      };
      els.get("btn-os-scan").click();
      scan = null;
    },
    async buy(row, response) {
      reply = response;
      await ui.buyOsListingRow(row);
    },
    confirm(rows) {
      results = rows;
      return ui.checkOsBuyResults();
    },
  };
}

const broadcast = (hash) => `fulfillBasicOrder ${hash} broadcast — confirming on chain…`;
const receipt = (txHash, ok = true, chain = "robinhood") => ({
  txHash, ok, chain, tokenId: 42, at: Date.now(),
  message: ok ? "bought" : "reverted on chain",
});

test("buying #42 in one collection does not disable buying #42 in another", async () => {
  const ui = setup();
  ui.switchTo("collection-a", a);
  await ui.buy(a, broadcast(txA));
  await ui.confirm([receipt(txA)]);
  assert.equal(ui.button().textContent, "BOUGHT");
  assert.equal(ui.button().disabled, true);

  ui.switchTo("collection-b", b);
  assert.match(ui.button().textContent, /^BUY ·/);
  assert.equal(ui.button().disabled, false);
  await ui.buy(b, broadcast(txB));
  assert.deepEqual(ui.buys.map(({ contract }) => contract), [a.contract, b.contract]);
  assert.equal(ui.button().textContent, "SENDING");

  await ui.confirm([receipt(txA), receipt(txB, true, "ethereum")]);
  assert.equal(ui.button().textContent, "SENDING");
  await ui.confirm([receipt(txB)]);
  assert.equal(ui.button().textContent, "BOUGHT");

  ui.switchTo("collection-a", { ...a, contract: a.contract.toUpperCase() });
  assert.equal(ui.button().textContent, "BOUGHT");
  await ui.buy(a, broadcast(txA));
  assert.equal(ui.buys.length, 2);
});

test("an off-screen confirmation updates only its transaction and order", async () => {
  const ui = setup();
  ui.switchTo("collection-a", a);
  await ui.buy(a, broadcast(txA));
  ui.switchTo("collection-b", b);
  await ui.buy(b, broadcast(txB));
  await ui.confirm([]);
  assert.equal(ui.button().textContent, "SENDING");
  await ui.confirm([receipt(txA, false)]);
  assert.equal(ui.button().textContent, "SENDING");
  ui.switchTo("collection-a", a);
  assert.equal(ui.button().textContent, "FAILED ⓘ");
  ui.switchTo("collection-a", { ...a, orderHash: "relisted" });
  assert.match(ui.button().textContent, /^BUY ·/);
});

test("delayed hiding after a buy error cannot hide another collection's #42", async () => {
  const ui = setup();
  ui.switchTo("collection-a", a);
  await ui.buy(a, new Error("reverted on chain"));
  ui.switchTo("collection-b", b);
  assert.equal(ui.timers.length, 1);
  ui.timers[0]();
  assert.equal(ui.hidden(b), false);
  assert.match(ui.button().textContent, /^BUY ·/);
});
