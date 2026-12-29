import { applyI18n, getLang, setLang, t } from "./i18n.js";

function invoke(cmd, args) {
  const fn = window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke;
  if (!fn) {
    return Promise.reject(
      new Error("UI bridge not ready — hard-refresh the page (Ctrl+Shift+R)")
    );
  }
  return fn(cmd, args);
}

const $ = (id) => document.getElementById(id);

/**
 * `invoke` that never produces an unhandled rejection.
 *
 * Every Rust command can fail (locked vault, bad RPC, cancelled native dialog),
 * and ~half the call sites had no `.catch`, so failures surfaced only as console
 * noise while the UI silently did nothing. Use this for fire-and-forget calls
 * and anywhere the caller has no better recovery than telling the operator.
 *
 * Returns `fallback` (default `null`) on failure. `opts.quiet` suppresses the
 * toast for calls that are expected to fail (e.g. polling while locked).
 */
async function invokeSafe(cmd, args, opts = {}) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    const msg = String(e && e.message ? e.message : e);
    if (!opts.quiet) {
      // "Cancelled" is the operator declining a native confirm — not an error.
      if (!/^cancelled\b/i.test(msg.trim())) {
        showToast(msg, "warn");
      }
    }
    console.warn(`invoke(${cmd}) failed:`, e);
    return Object.prototype.hasOwnProperty.call(opts, "fallback")
      ? opts.fallback
      : null;
  }
}

/** Open http(s) links in system browser (Tauri shell plugin). */
async function openExternalUrl(url) {
  // Enforce the http(s)-only contract this function documents, at the call site.
  //
  // The Rust shell plugin already applies a default validator regex that rejects
  // file:// / javascript: / custom schemes, so this is defense in depth rather
  // than the only guard — but it keeps the rejection explicit and local, and it
  // still holds if that plugin scope is ever widened in tauri.conf.json.
  let parsed;
  try {
    parsed = new URL(String(url));
  } catch {
    console.warn("refusing to open malformed URL");
    return;
  }
  if (parsed.protocol !== "https:" && parsed.protocol !== "http:") {
    console.warn(`refusing to open non-http(s) URL scheme: ${parsed.protocol}`);
    return;
  }
  url = parsed.href;
  try {
    const { open } = window.__TAURI__.shell || {};
    if (open) {
      await open(url);
      return;
    }
  } catch {
    /* fall through */
  }
  try {
    await invoke("plugin:shell|open", { path: url });
  } catch {
    window.open(url, "_blank", "noopener,noreferrer");
  }
}

/** Document-lifetime listeners; removed on real unload (kept for bfcache). */
const pageCleanups = new Set();
function addPageCleanup(fn) {
  pageCleanups.add(fn);
}
if (typeof window.addEventListener === "function") {
  window.addEventListener(
    "pagehide",
    (e) => {
      if (e.persisted) return;
      for (const fn of [...pageCleanups]) {
        pageCleanups.delete(fn);
        try {
          fn();
        } catch (_) {
          /* best-effort teardown */
        }
      }
    }
  );
}

// Creator / social links → system browser
function onCreatorLinkClick(e) {
  const a = e.target.closest("a.creator-link");
  if (!a || !a.href) return;
  e.preventDefault();
  openExternalUrl(a.href).catch(console.warn);
}
document.addEventListener("click", onCreatorLinkClick);
addPageCleanup(() => document.removeEventListener("click", onCreatorLinkClick));

const ROW_H = 36;
const OVERSCAN = 8;
const TASK_WALLET_ROW_H = 32;

let lastMintSummary = null;
/** @type {object[]} mint run history (newest first) — persisted in runs_history.json */
let mintRunHistory = [];
let runsHistoryLoaded = false;
let runsHistorySaveTimer = null;
let walletSelection = new Set();
let walletData = [];
let modalResolve = null;
let mintRenderScheduled = false;
let lastMintChain = "ethereum";
let mintStopping = false;
let appVersionStr = "0.1.0";

/**
 * Idle auto-lock.
 *
 * The timer itself now lives in Rust (`spawn_idle_lock_watchdog`): a security
 * control implemented here could be disabled by simply not running, which left
 * the vault password resident in RAM indefinitely. This side only
 *   1. reports that the operator is present (`note_activity`), and
 *   2. notices that the backend locked us out and shows the unlock screen.
 */
let idleLockPollTimer = null;
let lastActivitySentMs = 0;

/** Tell Rust the operator is active. Coalesced to at most once per 5s. */
function resetIdleLockTimer() {
  const now = Date.now();
  if (now - lastActivitySentMs < 5000) return;
  lastActivitySentMs = now;
  invoke("note_activity").catch(() => {});
}

/**
 * Detect a backend-initiated lock (idle watchdog) and drop to the unlock view.
 * Polls rather than listening so it also covers a lock from any other path.
 */
function armIdleLockPoll() {
  if (idleLockPollTimer) clearInterval(idleLockPollTimer);
  idleLockPollTimer = setInterval(async () => {
    try {
      const main = $("view-main");
      if (!main || main.classList.contains("hidden")) return;
      const s = await invoke("get_status");
      if (s && s.unlocked === false) {
        showUnlockView();
        showToast(
          t("vault.idleLocked") || "Vault locked (idle) — unlock to continue",
          "warn",
        );
      }
    } catch (_) {
      /* transient — next tick retries */
    }
  }, 20000);
}

/** Return to password screen after vault lock (idle / manual). */
function showUnlockView() {
  setMobileNav(false);
  hide($("view-main"));
  show($("view-unlock"));
  const pw = $("unlock-password");
  if (pw) {
    pw.value = "";
    try {
      pw.focus();
    } catch (_) {}
  }
  const err = $("unlock-error");
  if (err) err.textContent = "";
}

function armIdleLockListeners() {
  const bump = () => resetIdleLockTimer();
  ["pointerdown", "keydown", "click", "mousemove"].forEach((ev) => {
    document.addEventListener(ev, bump, { passive: true });
  });
  resetIdleLockTimer();
  armIdleLockPoll();
}

function showToast(msg, kind = "") {
  const host = $("toast-host");
  if (!host) {
    console.log("[toast]", msg);
    return;
  }
  const el = document.createElement("div");
  el.className = "toast" + (kind ? " " + kind : "");
  el.textContent = msg;
  host.appendChild(el);
  setTimeout(() => {
    el.remove();
  }, 4200);
}

/** Shared AudioContext — must be resumed after a user gesture (Start click). */
let mintAudioCtx = null;

function ensureMintAudio() {
  try {
    const Ctx = window.AudioContext || window.webkitAudioContext;
    if (!Ctx) return null;
    if (!mintAudioCtx || mintAudioCtx.state === "closed") {
      mintAudioCtx = new Ctx();
    }
    if (mintAudioCtx.state === "suspended") {
      mintAudioCtx.resume().catch(() => {});
    }
    return mintAudioCtx;
  } catch {
    return null;
  }
}

/** Unlock WebAudio on any click/keydown so later confirm can play. */
function armMintAudioOnGesture() {
  const arm = () => {
    ensureMintAudio();
  };
  document.addEventListener("pointerdown", arm, { once: true, capture: true });
  document.addEventListener("keydown", arm, { once: true, capture: true });
}

/**
 * Two-tone chime in the webview (secondary to Windows system Beep).
 */
function playConfirmChime() {
  try {
    const ctx = ensureMintAudio();
    if (!ctx) return;
    const playTone = (freq, when, dur, gain) => {
      const o = ctx.createOscillator();
      const g = ctx.createGain();
      o.type = "sine";
      o.frequency.value = freq;
      g.gain.setValueAtTime(0.0001, when);
      g.gain.exponentialRampToValueAtTime(gain, when + 0.02);
      g.gain.exponentialRampToValueAtTime(0.0001, when + dur);
      o.connect(g);
      g.connect(ctx.destination);
      o.start(when);
      o.stop(when + dur + 0.02);
    };
    const t0 = ctx.currentTime;
    playTone(880, t0, 0.14, 0.22);
    playTone(1175, t0 + 0.14, 0.2, 0.2);
  } catch {
    /* ignore */
  }
}

/**
 * First on-chain confirm UI. Sound when Settings.beep is true
 * (payload.beep from Rust snapshot). OS also beeps from Rust on Windows.
 * @param {{ beep?: boolean } | null} payload
 */
function flashConfirmBadge(payload) {
  const b = $("confirm-badge");
  if (b) {
    b.classList.remove("hidden");
    setTimeout(() => b.classList.add("hidden"), 3500);
  }
  const allowBeep = payload && payload.beep === true;
  if (allowBeep) {
    playConfirmChime();
  }
}

async function loadAppVersion() {
  try {
    appVersionStr = await invoke("app_version");
  } catch {
    appVersionStr = "0.1.0";
  }
  const el = $("app-version");
  if (el) el.textContent = "v" + appVersionStr;
}

/** Pure: explorer URL (mirrors core mint_ops for offline UI). */
function explorerTxUrlLocal(chain, txHash) {
  const h = String(txHash || "").startsWith("0x")
    ? String(txHash)
    : "0x" + String(txHash || "");
  const c = String(chain || "ethereum").toLowerCase();
  const map = {
    ethereum: "https://etherscan.io/tx/",
    eth: "https://etherscan.io/tx/",
    "1": "https://etherscan.io/tx/",
    base: "https://basescan.org/tx/",
    "8453": "https://basescan.org/tx/",
    polygon: "https://polygonscan.com/tx/",
    "137": "https://polygonscan.com/tx/",
    arbitrum: "https://arbiscan.io/tx/",
    "42161": "https://arbiscan.io/tx/",
    optimism: "https://optimistic.etherscan.io/tx/",
    "10": "https://optimistic.etherscan.io/tx/",
    bsc: "https://bscscan.com/tx/",
    "56": "https://bscscan.com/tx/",
    avalanche: "https://snowtrace.io/tx/",
    "43114": "https://snowtrace.io/tx/",
    blast: "https://blastscan.io/tx/",
    "81457": "https://blastscan.io/tx/",
    zora: "https://explorer.zora.energy/tx/",
    "7777777": "https://explorer.zora.energy/tx/",
    monad: "https://monadscan.com/tx/",
    "143": "https://monadscan.com/tx/",
    megaeth: "https://mega.etherscan.io/tx/",
    "4326": "https://mega.etherscan.io/tx/",
    robinhood: "https://robinhoodchain.blockscout.com/tx/",
    "robinhood_chain": "https://robinhoodchain.blockscout.com/tx/",
    "4663": "https://robinhoodchain.blockscout.com/tx/",
    ink: "https://explorer.inkonchain.com/tx/",
    "ink_chain": "https://explorer.inkonchain.com/tx/",
    "57073": "https://explorer.inkonchain.com/tx/",
    apechain: "https://apescan.io/tx/",
    "33139": "https://apescan.io/tx/",
    shape: "https://shapescan.xyz/tx/",
    "360": "https://shapescan.xyz/tx/",
    arc: "https://explorer.arc.io/tx/",
    arc_chain: "https://explorer.arc.io/tx/",
    "arc-chain": "https://explorer.arc.io/tx/",
    "5042": "https://explorer.arc.io/tx/",
    unichain: "https://uniscan.xyz/tx/",
    unichain_chain: "https://uniscan.xyz/tx/",
    "130": "https://uniscan.xyz/tx/",
  };
  return (map[c] || "https://etherscan.io/tx/") + h;
}

/** Virtualized tbody: pad rows + only paint visible window. */
function paintVirtualTbody(wrap, tbody, count, paintRow) {
  if (!wrap || !tbody) return;
  if (count === 0) {
    tbody.innerHTML = "";
    return;
  }
  const scrollTop = wrap.scrollTop;
  const viewH = wrap.clientHeight || 320;
  let start = Math.floor(scrollTop / ROW_H) - OVERSCAN;
  if (start < 0) start = 0;
  let end = Math.ceil((scrollTop + viewH) / ROW_H) + OVERSCAN;
  if (end > count) end = count;
  const topPad = start * ROW_H;
  const botPad = (count - end) * ROW_H;
  const frag = document.createDocumentFragment();
  if (topPad > 0) {
    const tr = document.createElement("tr");
    tr.className = "vtable-pad";
    tr.innerHTML = `<td colspan="16" style="height:${topPad}px"></td>`;
    frag.appendChild(tr);
  }
  for (let i = start; i < end; i++) {
    frag.appendChild(paintRow(i));
  }
  if (botPad > 0) {
    const tr = document.createElement("tr");
    tr.className = "vtable-pad";
    tr.innerHTML = `<td colspan="16" style="height:${botPad}px"></td>`;
    frag.appendChild(tr);
  }
  tbody.replaceChildren(frag);
}

function bindVirtualScroll(wrapId, onScroll) {
  const wrap = $(wrapId);
  if (!wrap) return;
  if (wrap._vunbind) wrap._vunbind();
  wrap.dataset.vbound = "1";
  let ticking = false;
  const tick = () => {
    if (ticking) return;
    ticking = true;
    requestAnimationFrame(() => {
      ticking = false;
      onScroll();
    });
  };
  wrap.addEventListener("scroll", tick);
  // These wrappers are vh-sized and (for the mint table) user-resizable, so a
  // height change alone can expose rows the last paint never filled in.
  let ro = null;
  if (typeof ResizeObserver !== "undefined") {
    ro = new ResizeObserver(tick);
    ro.observe(wrap);
  }
  const unbind = () => {
    wrap.removeEventListener("scroll", tick);
    if (ro) ro.disconnect();
    delete wrap.dataset.vbound;
    if (wrap._vunbind === unbind) wrap._vunbind = null;
    pageCleanups.delete(unbind);
  };
  wrap._vunbind = unbind;
  addPageCleanup(unbind);
}


// —— Shared wallet picker ———————————————————————————————————
// Five pages have to answer "which wallets?", and each used to hand-roll it.
// Three of them painted one DOM row per wallet: on a 1700-wallet vault that is
// 1700 nodes rebuilt on every repaint, and every one of them started ticked.
// This is one virtualized picker with one search grammar, wired into all of
// them. `walletSelection` on the Wallets page stays separate — it is a table,
// not a list, and it carries proxy and balance editing.

/**
 * Above this many wallets a money-spending page opens with nothing selected.
 * Below it, "all" is still the useful default — a 12-wallet vault is a set you
 * mint with, a 1700-wallet one is a warehouse you pick from.
 */
const PICK_SAFE_ALL = 50;

/** Row height, in step with `.task-wallet-row` padding in styles.css. */
const PICK_ROW_H = 32;
/** Rows painted above and below the viewport so a fast scroll shows content. */
const PICK_OVERSCAN = 6;

/**
 * What the operator typed, turned into a filter.
 *
 * The grammar earns its keep at 1700 wallets, where scrolling is not a way to
 * find anything:
 *   `12`          → wallet #12 (index prefix, not "any address containing 12")
 *   `100-300`     → wallets #100 through #300
 *   `0xab`        → address substring
 *   pasted list   → exactly those addresses, in any separator
 *
 * @param {string} raw
 * @returns {{kind:string, prefix?:string, from?:number, to?:number, set?:Set<string>, text?:string}}
 */
function parseWalletQuery(raw) {
  const q = String(raw || "").trim().toLowerCase();
  if (!q) return { kind: "none" };
  const range = /^(\d+)\s*[-–]\s*(\d+)$/.exec(q);
  if (range) {
    const a = Number(range[1]);
    const b = Number(range[2]);
    return { kind: "range", from: Math.min(a, b), to: Math.max(a, b) };
  }
  if (/^\d+$/.test(q)) return { kind: "index", prefix: q };
  // Two or more 0x-addresses means a pasted list — commas, spaces, newlines and
  // quotes all separate. One address stays a substring search so typing a
  // prefix still narrows as you go.
  const addrs = q.match(/0x[0-9a-f]{40}/g);
  if (addrs && addrs.length > 1) return { kind: "addrs", set: new Set(addrs) };
  return { kind: "sub", text: q };
}

/**
 * @param {{kind:string, prefix?:string, from?:number, to?:number, set?:Set<string>, text?:string}} q
 * @param {{address:string, index:number}} w
 */
function walletMatchesQuery(q, w) {
  switch (q.kind) {
    case "none":
      return true;
    case "index":
      return String(w.index).startsWith(q.prefix);
    case "range":
      return w.index >= q.from && w.index <= q.to;
    case "addrs":
      return q.set.has(String(w.address).toLowerCase());
    default:
      return String(w.address).toLowerCase().includes(q.text);
  }
}

/**
 * Build a picker over an existing `.task-wallet-list` container.
 *
 * @param {{
 *   boxId: string,
 *   allCbId?: string,
 *   spends?: boolean,
 *   extra?: (w: any) => string,
 *   onChange?: () => void,
 * }} opts
 *   `spends` decides the opening selection. A page that moves money (mint,
 *   raw mint, disperse) opens with nothing ticked once the vault is bigger than
 *   PICK_SAFE_ALL — "select all" on 1700 funded wallets is one click away from
 *   a run nobody asked for. A read-only page (WL check) still opens ticked.
 */
function createWalletPicker(opts) {
  const st = {
    all: [],
    view: [],
    sel: new Set(),
    query: "",
    card: "all",
    seeded: false,
    bound: false,
  };
  let barEl = null;

  const box = () => $(opts.boxId);
  const key = (a) => String(a).toLowerCase();

  function fireChange() {
    syncAllCb();
    paintCount();
    opts.onChange?.();
  }

  function syncAllCb() {
    const cb = opts.allCbId ? $(opts.allCbId) : null;
    if (!cb) return;
    // The header checkbox is global: it mirrors the whole selection, not the
    // filtered view. Checked = every wallet, indeterminate = some.
    cb.checked = st.all.length > 0 && st.sel.size >= st.all.length;
    cb.indeterminate = st.sel.size > 0 && st.sel.size < st.all.length;
  }

  function paintCount() {
    if (!barEl) return;
    const cnt = barEl.querySelector(".wpick-count");
    if (!cnt) return;
    const hidden = st.sel.size - st.view.reduce((n, w) => n + (st.sel.has(key(w.address)) ? 1 : 0), 0);
    // The hidden part matters: every consumer of this picker acts on the whole
    // selection, not on what the filter happens to show.
    cnt.textContent =
      t("pick.count", { sel: st.sel.size, shown: st.view.length, total: st.all.length }) ||
      `${st.sel.size} selected · ${st.view.length}/${st.all.length} shown`;
    const hid = barEl.querySelector(".wpick-hidden");
    if (hid) {
      hid.textContent = hidden > 0 ? t("pick.hidden", { n: hidden }) || `${hidden} hidden` : "";
      hid.classList.toggle("hidden", hidden <= 0);
    }
  }

  /** Cards are user data and change under us, so the options are rebuilt. */
  function paintCardOptions() {
    const sel = barEl?.querySelector(".wpick-card");
    if (!sel) return;
    const names = Object.keys(walletCards || {}).sort((a, b) => a.localeCompare(b));
    const prev = st.card;
    sel.innerHTML =
      `<option value="all">${escapeHtml(t("pick.allCards") || "All cards")}</option>` +
      names
        .map((n) => `<option value="${escapeHtml(n)}">${escapeHtml(n)}</option>`)
        .join("");
    sel.value = names.includes(prev) ? prev : "all";
    st.card = sel.value;
  }

  function buildBar() {
    const b = box();
    if (!b || barEl) return;
    barEl = document.createElement("div");
    barEl.className = "wpick-bar";
    barEl.innerHTML = `
      <input type="text" class="wpick-q" spellcheck="false" autocomplete="off"
             placeholder="${escapeHtml(t("pick.searchPh") || "#12 · 100-300 · 0xab… · paste a list")}" />
      <select class="wpick-card"></select>
      <button type="button" class="chip wpick-act" data-act="view">${escapeHtml(t("pick.selView") || "Select shown")}</button>
      <button type="button" class="chip wpick-act" data-act="none">${escapeHtml(t("pick.selNone") || "Clear")}</button>
      <button type="button" class="chip wpick-act" data-act="invert">${escapeHtml(t("pick.selInvert") || "Invert")}</button>
      <span class="wpick-first">
        <button type="button" class="chip wpick-act" data-act="firstn">${escapeHtml(t("pick.firstN") || "First")}</button>
        <input type="number" class="wpick-n" min="1" step="1" value="10" aria-label="N" />
      </span>
      <span class="wpick-count muted small"></span>
      <span class="wpick-hidden muted small hidden"></span>`;
    b.parentNode.insertBefore(barEl, b);

    const qIn = barEl.querySelector(".wpick-q");
    qIn.addEventListener("input", () => {
      st.query = qIn.value;
      applyView();
    });
    barEl.querySelector(".wpick-card").addEventListener("change", (e) => {
      st.card = e.target.value || "all";
      applyView();
    });
    barEl.addEventListener("click", (e) => {
      const btn = e.target.closest(".wpick-act");
      if (!btn) return;
      const act = btn.dataset.act;
      if (act === "view") for (const w of st.view) st.sel.add(key(w.address));
      else if (act === "none") st.sel.clear();
      else if (act === "invert") {
        for (const w of st.view) {
          const k = key(w.address);
          if (st.sel.has(k)) st.sel.delete(k);
          else st.sel.add(k);
        }
      } else if (act === "firstn") {
        const n = Math.max(1, Number(barEl.querySelector(".wpick-n")?.value) || 1);
        // Replaces the selection rather than adding to it: "first 84" is an
        // answer to "how many do I mint with", not an increment.
        st.sel.clear();
        for (const w of st.view.slice(0, n)) st.sel.add(key(w.address));
      }
      render();
      fireChange();
    });
  }

  function applyView() {
    const q = parseWalletQuery(st.query);
    st.view = (st.all || []).filter((w) => {
      if (st.card !== "all" && !walletInGroup(w.address, st.card)) return false;
      return walletMatchesQuery(q, w);
    });
    render();
    fireChange();
  }

  function rowEl(w, top) {
    const row = document.createElement("label");
    row.className = "task-wallet-row";
    row.style.position = "absolute";
    row.style.left = "0";
    row.style.right = "0";
    row.style.top = top + "px";
    row.style.height = PICK_ROW_H + "px";
    row.style.padding = "4px 8px";
    const k = key(w.address);
    const gList = walletGroupsOf(w.address);
    const gPill = gList.length
      ? ` <span class="wallet-group-pill" style="background:${groupColor(gList[0])}" title="${escapeHtml(
          gList.join(", ")
        )}">${escapeHtml(groupBadgeText(gList))}</span>`
      : "";
    row.innerHTML = `<input type="checkbox" class="wpick-cb" value="${escapeHtml(w.address)}" ${
      st.sel.has(k) ? "checked" : ""
    } />
      <span>${w.index}. ${escapeHtml(shortAddr(w.address))}${gPill}${opts.extra ? opts.extra(w) : ""}</span>`;
    row.querySelector("input").addEventListener("change", (e) => {
      if (e.target.checked) st.sel.add(k);
      else st.sel.delete(k);
      fireChange();
    });
    return row;
  }

  function render() {
    const b = box();
    if (!b) return;
    buildBar();
    if (!st.all.length) {
      b.classList.remove("virtual");
      b.innerHTML = `<div class="muted" style="padding:8px">${escapeHtml(t("wallets.empty"))}</div>`;
      return;
    }
    b.classList.add("virtual");
    let inner = b.querySelector(".task-wallet-virt-inner");
    if (!inner) {
      b.innerHTML = `<div class="task-wallet-virt-inner"></div>`;
      inner = b.querySelector(".task-wallet-virt-inner");
    }
    if (!st.view.length) {
      inner.style.height = "auto";
      inner.innerHTML = `<div class="muted" style="padding:8px">${escapeHtml(
        t("wallets.noMatch") || "No wallets match the filter"
      )}</div>`;
      return;
    }
    inner.style.height = st.view.length * PICK_ROW_H + "px";
    const scrollTop = b.scrollTop;
    let start = Math.floor(scrollTop / PICK_ROW_H) - PICK_OVERSCAN;
    if (start < 0) start = 0;
    let end = Math.ceil((scrollTop + (b.clientHeight || 220)) / PICK_ROW_H) + PICK_OVERSCAN;
    if (end > st.view.length) end = st.view.length;
    const frag = document.createDocumentFragment();
    for (let i = start; i < end; i++) frag.appendChild(rowEl(st.view[i], i * PICK_ROW_H));
    inner.replaceChildren(frag);

    if (!st.bound) {
      st.bound = true;
      let ticking = false;
      b.addEventListener("scroll", () => {
        if (ticking) return;
        ticking = true;
        requestAnimationFrame(() => {
          ticking = false;
          render();
        });
      });
    }
  }

  return {
    /**
     * @param {any[]} list wallets from `list_wallets`
     * @param {{preselect?: string[]|null, reseed?: boolean}} [o]
     *   `reseed` re-runs the opening selection (a modal being reopened);
     *   without it a reload keeps whatever the operator had ticked.
     */
    setWallets(list, o = {}) {
      st.all = list || [];
      const present = new Set(st.all.map((w) => key(w.address)));
      for (const k of [...st.sel]) if (!present.has(k)) st.sel.delete(k);
      if (o.reseed) st.seeded = false;
      if (!st.seeded) {
        st.seeded = true;
        st.sel.clear();
        if (o.preselect) {
          for (const a of o.preselect) if (present.has(key(a))) st.sel.add(key(a));
        } else if (!opts.spends || st.all.length <= PICK_SAFE_ALL) {
          for (const w of st.all) st.sel.add(key(w.address));
        }
      }
      buildBar();
      paintCardOptions();
      applyView();
    },
    /** Original-cased addresses, in vault order. */
    selected() {
      return (st.all || [])
        .filter((w) => st.sel.has(key(w.address)))
        .map((w) => w.address);
    },
    count() {
      return st.sel.size;
    },
    /** Every address the picker holds, filtered or not. */
    all() {
      return (st.all || []).map((w) => w.address);
    },
    total() {
      return (st.all || []).length;
    },
    setSelected(addrs) {
      st.seeded = true;
      st.sel = new Set((addrs || []).map(key));
      render();
      fireChange();
    },
    /** Narrow the visible set from outside (WL-only, card hand-off). */
    setCard(name) {
      st.card = name || "all";
      const sel = barEl?.querySelector(".wpick-card");
      if (sel) sel.value = st.card;
      applyView();
    },
    selectAllInView(on) {
      for (const w of st.view) {
        if (on) st.sel.add(key(w.address));
        else st.sel.delete(key(w.address));
      }
      render();
      fireChange();
    },
    /** Global select-all: the whole vault, regardless of filters. */
    selectAll(on) {
      st.sel.clear();
      if (on) for (const w of st.all) st.sel.add(key(w.address));
      render();
      fireChange();
    },
    /**
     * A card/group button means "run with these wallets": replace the
     * selection with the group ("all" = every wallet) instead of silently
     * adding to whatever was ticked before.
     */
    setCardSelection(name) {
      st.card = name || "all";
      const sel = barEl?.querySelector(".wpick-card");
      if (sel) sel.value = st.card;
      st.sel.clear();
      const src = name && name !== "all"
        ? st.all.filter((w) => walletInGroup(w.address, name))
        : st.all;
      for (const w of src) st.sel.add(key(w.address));
      applyView();
    },
    card() {
      return st.card;
    },
    render,
    refresh: applyView,
  };
}


// —— Single-wallet <select>: a filter in front of it ————————————
// Three places pick one wallet out of the vault (disperse source, flip wallet,
// OS Buy buyer). A native select can only be searched by typing the start of
// the option label, which here is "★ 12. 0x…" — so at 1700 wallets it cannot be
// searched at all. This puts a text box in front and rebuilds the options.

/** Query per select id, read back by `walletSelectFiltered`. */
const walletSelectQuery = {};

/**
 * @param {string} selectId
 * @param {() => void} refill the site's own option builder
 */
function attachWalletSelectSearch(selectId, refill) {
  const sel = $(selectId);
  if (!sel || sel.dataset.qbound === "1") return;
  sel.dataset.qbound = "1";
  const q = document.createElement("input");
  q.type = "text";
  q.className = "wsel-q";
  q.spellcheck = false;
  q.autocomplete = "off";
  q.setAttribute("aria-label", t("pick.selPh") || "Filter wallets");
  q.placeholder = t("pick.selPh") || "filter · #12 · 100-300 · 0xab…";
  q.addEventListener("input", () => {
    walletSelectQuery[selectId] = q.value;
    refill();
  });
  sel.parentNode.insertBefore(q, sel);
}

/**
 * The list that select should show. `keep` is the address currently chosen: it
 * stays in the list even when the filter excludes it, because dropping it would
 * silently move the selection to another wallet — and these three selects
 * decide who spends.
 */
function walletSelectFiltered(selectId, list, keep) {
  const q = parseWalletQuery(walletSelectQuery[selectId] || "");
  if (q.kind === "none") return list || [];
  const keepKey = keep ? String(keep).toLowerCase() : null;
  return (list || []).filter(
    (w) => walletMatchesQuery(q, w) || (keepKey && String(w.address).toLowerCase() === keepKey)
  );
}

function show(el) {
  if (el) el.classList.remove("hidden");
}
function hide(el) {
  if (el) el.classList.add("hidden");
}

/**
 * Unified confirm modal.
 * @param {{ title: string, body?: string, lines?: string[], requireWord?: string|null, okLabel?: string }} opts
 * @returns {Promise<boolean>}
 */
/**
 * Keyboard focus containment for overlays.
 *
 * Without this, Tab from inside a modal walked into the ~1000 background
 * elements — including from the LIVE-confirm dialog, where a keyboard user
 * could reach the still-live page behind the scrim. `aria-modal` tells screen
 * readers to constrain but does nothing for sighted keyboard users.
 *
 * Also restores focus to whatever was focused before the overlay opened.
 */
const focusTraps = new WeakMap();
const activeFocusTraps = new Set();

const FOCUSABLE_SEL =
  'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

function trapFocus(overlay) {
  if (!overlay || focusTraps.has(overlay)) return;
  const restoreTo =
    document.activeElement instanceof HTMLElement ? document.activeElement : null;

  const onKeydown = (e) => {
    if (e.key !== "Tab") return;
    const items = [...overlay.querySelectorAll(FOCUSABLE_SEL)].filter(
      (el) => el.offsetParent !== null || el === document.activeElement,
    );
    if (!items.length) return;
    const first = items[0];
    const last = items[items.length - 1];
    // Focus outside the overlay (or at an edge) wraps back inside.
    if (!overlay.contains(document.activeElement)) {
      e.preventDefault();
      first.focus();
      return;
    }
    if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    } else if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    }
  };

  document.addEventListener("keydown", onKeydown, true);
  focusTraps.set(overlay, { onKeydown, restoreTo });
  activeFocusTraps.add(overlay);
}

function releaseFocus(overlay) {
  const entry = overlay && focusTraps.get(overlay);
  if (!entry) return;
  focusTraps.delete(overlay);
  activeFocusTraps.delete(overlay);
  document.removeEventListener("keydown", entry.onKeydown, true);
  if (entry.restoreTo && document.contains(entry.restoreTo)) {
    try {
      entry.restoreTo.focus();
    } catch (_) {
      /* element may have become unfocusable */
    }
  }
}

addPageCleanup(() => {
  for (const overlay of [...activeFocusTraps]) {
    const entry = focusTraps.get(overlay);
    if (entry) document.removeEventListener("keydown", entry.onKeydown, true);
    focusTraps.delete(overlay);
    activeFocusTraps.delete(overlay);
  }
});

function openConfirmModal(opts) {
  const {
    title,
    body = "",
    lines = [],
    requireWord = null,
    okLabel = "Continue",
  } = opts;
  return new Promise((resolve) => {
    // Only one modal can be open at a time. Overwriting a pending resolver left
    // the earlier caller awaiting a promise that could never settle, stranding
    // that flow forever — reject it (as "declined") before taking over.
    if (modalResolve) {
      const prev = modalResolve;
      modalResolve = null;
      prev(false);
    }
    modalResolve = resolve;
    modalFreeText = false;
    show($("modal-confirm-lead"));
    $("modal-title").textContent = title;
    $("modal-body").textContent = body;
    $("modal-error").textContent = "";
    const list = $("modal-list");
    list.innerHTML = "";
    for (const line of lines) {
      const li = document.createElement("li");
      li.textContent = line;
      list.appendChild(li);
    }
    const wrap = $("modal-confirm-wrap");
    const input = $("modal-confirm-input");
    if (requireWord) {
      show(wrap);
      $("modal-confirm-word").textContent = requireWord;
      input.value = "";
      input.placeholder = requireWord;
      setTimeout(() => input.focus(), 50);
    } else {
      hide(wrap);
      input.value = "";
    }
    $("modal-ok").textContent = okLabel;
    show($("modal-overlay"));
    trapFocus($("modal-overlay"));
    // No typed word → focus the primary action so Enter/Space works at once.
    if (!requireWord) setTimeout(() => $("modal-ok")?.focus(), 50);
  });
}

/**
 * Fail-closed LIVE gate for money-moving actions.
 * Returns { ok, confirm } — confirm is "LIVE" when the word was accepted.
 * On IPC/modal failure: ok=false (never proceed live without a clean gate).
 * @param {{ dryRun: boolean, title?: string, body?: string, lines?: string[], okLabel?: string }} opts
 * @returns {Promise<{ ok: boolean, confirm: string }>}
 */
async function ensureLiveConfirm(opts) {
  const dryRun = !!opts.dryRun;
  if (dryRun) {
    return { ok: true, confirm: "" };
  }
  return { ok: true, confirm: "LIVE" };
}

/**
 * Free-text mode for the shared modal: the confirm input becomes an ordinary
 * text field and the promise resolves its value (or null on cancel) instead of
 * a boolean. Tauri's webview has no usable `window.prompt`.
 */
let modalFreeText = false;

function openInputModal(opts) {
  const { title, body = "", value = "", placeholder = "", okLabel = "OK" } = opts;
  return new Promise((resolve) => {
    if (modalResolve) {
      const prev = modalResolve;
      modalResolve = null;
      prev(null);
    }
    modalResolve = resolve;
    modalFreeText = true;
    $("modal-title").textContent = title;
    $("modal-body").textContent = body;
    $("modal-error").textContent = "";
    $("modal-list").innerHTML = "";
    show($("modal-confirm-wrap"));
    // "Type CONFIRM" makes no sense in front of a name field.
    hide($("modal-confirm-lead"));
    const input = $("modal-confirm-input");
    input.value = value;
    input.placeholder = placeholder;
    $("modal-ok").textContent = okLabel;
    show($("modal-overlay"));
    trapFocus($("modal-overlay"));
    setTimeout(() => {
      input.focus();
      input.select();
    }, 50);
  });
}

function closeModal(ok) {
  hide($("modal-overlay"));
  releaseFocus($("modal-overlay"));
  const r = modalResolve;
  const free = modalFreeText;
  modalResolve = null;
  modalFreeText = false;
  if (!r) return;
  if (free) r(ok ? String($("modal-confirm-input").value || "").trim() : null);
  else r(!!ok);
}

$("modal-cancel")?.addEventListener("click", () => closeModal(false));
$("modal-overlay")?.addEventListener("click", (e) => {
  if (e.target === $("modal-overlay")) closeModal(false);
});
$("modal-ok")?.addEventListener("click", () => {
  const wrap = $("modal-confirm-wrap");
  if (!modalFreeText && !wrap.classList.contains("hidden")) {
    const need = $("modal-confirm-word").textContent.trim();
    const got = $("modal-confirm-input").value.trim();
    if (got.toLowerCase() !== need.toLowerCase()) {
      $("modal-error").textContent = `Type ${need} to continue`;
      return;
    }
  }
  closeModal(true);
});
$("modal-confirm-input")?.addEventListener("keydown", (e) => {
  if (e.key === "Enter") $("modal-ok").click();
  if (e.key === "Escape") closeModal(false);
});

function escapeHtml(t) {
  return String(t)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    // Also escape `'`: every attribute in this file happens to use double
    // quotes today, so omitting it was latent rather than live — but one
    // future `title='${escapeHtml(x)}'` would become attribute injection.
    .replace(/'/g, "&#39;");
}

function shortAddr(a) {
  if (!a) return "-";
  const s = String(a);
  return s.length > 14 ? s.slice(0, 6) + ".." + s.slice(-4) : s;
}

function renderHomeStatusStrip(s) {
  const strip = $("home-status-strip");
  if (!strip || !s) return;
  const vaultCls = s.unlocked ? "ok" : "warn";
  const rpcCls = s.rpc_ok ? "ok" : "warn";
  strip.innerHTML = `
    <div class="home-st-item"><span class="k">Vault</span><span class="v ${vaultCls}">${escapeHtml(s.vault_label)}</span></div>
    <div class="home-st-item"><span class="k">Wallets</span><span class="v ok">${s.wallet_count}</span></div>
    <div class="home-st-item"><span class="k">Network</span><span class="v ${rpcCls}">${escapeHtml(s.network || "—")}</span></div>
    <div class="home-st-item"><span class="k">RPC</span><span class="v ${rpcCls}">${escapeHtml(s.rpc || "—")}</span></div>
    <div class="home-st-item"><span class="k">Mode</span><span class="v ${s.dry_run ? "ok" : "warn"}">${s.dry_run ? "Dry" : "LIVE"}</span></div>
  `;
}

function renderHomeHistory() {
  const hist = $("home-history");
  const pre = $("home-last-mint");
  if (!hist) return;
  hist.innerHTML = "";
  const runs = mintRunHistory || [];
  if (!runs.length) {
    if (pre) {
      pre.classList.remove("hidden");
      if (pre.dataset.hasRun !== "1") {
        pre.textContent = t("home.noMint") || "No mint run yet.";
      }
    }
    return;
  }
  if (pre) {
    // keep detailed last run in pre if session filled it; else use history[0]
    if (pre.dataset.hasRun !== "1") {
      const r = runs[0];
      pre.dataset.hasRun = "1";
      pre.textContent = [
        `${r.slug || "run"} · ${r.phase || "—"} · ${r.chain || "—"}`,
        `ok=${r.confirmed ?? 0} fail=${r.failed ?? 0} dry=${!!r.dryRun} ${r.elapsedMs ?? "—"}ms`,
      ].join("\n");
    }
    pre.classList.remove("hidden");
  }
  // up to 3 short rows
  for (const r of runs.slice(0, 3)) {
    const row = document.createElement("div");
    row.className = "home-history-row";
    row.innerHTML = `
      <span class="hh-main">${escapeHtml(r.slug || "mint")}${r.phase ? " · " + escapeHtml(r.phase) : ""}</span>
      <span class="hh-meta">${escapeHtml(r.chain || "—")} · ok ${r.confirmed ?? 0}/${(r.confirmed ?? 0) + (r.failed ?? 0)}${r.dryRun ? " · dry" : ""}</span>
    `;
    row.addEventListener("click", () => navigate("nfts"));
    hist.appendChild(row);
  }
}

async function refreshStatus() {
  // Called from navigate() and ~10 other places. An unguarded rejection here
  // (e.g. vault locked) aborted the caller mid-way, leaving a half-rendered page.
  const s = await invokeSafe("get_status", undefined, { quiet: true });
  if (!s) return;
  lastUiStatus = s;
  const rpcCls = s.rpc_ok ? "ok" : "warn";
  // Labelled cells instead of one run-on grey line. "Vault unlocked" is dropped
  // (the operator just typed the password) and so is the dry/live chip — it
  // reported a session mode the tool screens don't actually read.
  // rpc_status is either a URL count ("5") before any probe or "OK 42ms" after.
  // A bare number read as a latency, so label it explicitly.
  const rawRpc = String(s.rpc || "").trim();
  const rpcTxt = escapeHtml(
    /^\d+$/.test(rawRpc)
      ? `${rawRpc} ${t("status.nodes") || "nodes"}`
      : rawRpc.replace(/^OK\s+/i, "") || "—"
  );
  const proxyCount = s.proxy_count ?? 0;
  const proxyCls = proxyCount > 0 ? "" : "warn";
  $("status-bar").innerHTML = `
    <span class="sb-cell"><span class="sb-k">${escapeHtml(t("status.wallets") || "Wallets")}</span><span class="sb-v">${s.wallet_count}</span></span>
    <span class="sb-cell"><span class="sb-k">${escapeHtml(t("status.network") || "Network")}</span><span class="sb-v ${rpcCls}">${escapeHtml(s.network || "—")}</span></span>
    <span class="sb-cell"><span class="sb-k">RPC</span><span class="sb-v ${rpcCls}">${rpcTxt}</span></span>
    <span class="sb-cell"><span class="sb-k">${escapeHtml(t("status.proxies") || "Proxies")}</span><span class="sb-v ${proxyCls}">${proxyCount}</span></span>
  `;
  const hint = $("hint");
  if (hint && !hint.classList.contains("hidden")) {
    hint.innerHTML = `<strong>${escapeHtml(s.hint_title)}</strong><p>${escapeHtml(s.hint_body)}</p>`;
  }
  renderHomeStatusStrip(s);
  renderHomeHistory();
  // Refresh vault address set for task readiness (best-effort).
  if (s.unlocked) {
    try {
      const list = await invoke("list_wallets");
      vaultAddrSet = new Set(list.map((w) => String(w.address).toLowerCase()));
    } catch {
      /* ignore */
    }
  } else {
    vaultAddrSet = new Set();
  }
  if (tasksLoaded) renderTaskList();
  if (scatterTasksLoaded) renderScatterTaskList();
  return s;
}

function showPage(name) {
  setMobileNav(false);
  document.querySelectorAll(".page").forEach((p) => p.classList.add("hidden"));
  const page = $("page-" + name);
  if (page) page.classList.remove("hidden");
  document.querySelectorAll(".nav-item").forEach((b) => {
    b.classList.toggle("active", b.dataset.page === name);
  });
  const title = $("page-title");
  if (title) title.textContent = t("page." + name) || name;
}

async function navigate(name) {
  showPage(name);
  if (name === "copy-mint") await loadCopyMint();
  if (name === "home") await Promise.all([refreshStatus(), refreshHomeNow()]);
  if (name === "wallets") {
    // Always land on the grid: coming back into a card you left days ago hides
    // the rest of the vault behind a screen you didn't ask for.
    showCardView(null);
    await loadWallets();
  }
  if (name === "settings") await loadSettings();
  if (name === "proxies") await loadProxiesPage();
  if (name === "nfts") renderNftsPage();
  if (name === "tasks") {
    await refreshStatus();
    renderTaskList();
  }
  if (name === "scatter") {
    await refreshStatus();
    renderScatterTaskList();
  }
  if (name === "flip") {
    await refreshStatus();
    await loadFlipWallets();
    if (flipWallet) refreshFlipInventory().catch(() => {});
  }
  if (name === "market") {
    await refreshStatus();
    renderOsSession();
    renderOsActivity();
    osChartEnsure();
    osChartSyncSlug();
    marketEnsureLoop();
    pollOsUsd().catch(() => {});
    if (osLastSlug) marketRefresh({ force: true }).catch(() => {});
    stopOsLiveTimer();
  }
  if (name === "osbuy") {
    await refreshStatus();
    await loadOsBuyWallets();
    if (!($("os-snipe-slug")?.value || "").trim()) {
      try {
        const saved = localStorage.getItem("osbuy_slug") || "";
        if (saved && $("os-snipe-slug")) $("os-snipe-slug").value = saved;
      } catch {
        /* ignore */
      }
    }
    const slug = parseOsCollectionSlug($("os-snipe-slug")?.value || osLastSlug || "");
    if (slug) loadOsFilterState(slug);
    setOsFilterMode(osFilterMode);
    renderOsSession();
    renderOsListings();
    renderOsActivity();
    syncOsSniperBtn();
    renderOsSniperState();
    if (osLiveWanted && osLastSlug) {
      scanOsListings({ classify: false, silent: true }).catch(() => {});
    }
  } else if (name !== "market") {
    stopOsLiveTimer();
  }
  if (name === "wl") {
    await refreshStatus();
    await loadWlWallets();
  }
  if (name === "calendar") {
    await refreshStatus();
    await loadCalendarPage();
  }
  if (name === "raw") {
    await refreshStatus();
    await loadRawWallets();
  }
  if (name === "disperse") {
    await refreshStatus();
    await loadDisperseWallets();
  }
}

let homeNowRequest = 0;

async function refreshHomeNow() {
  const request = ++homeNowRequest;
  const [mint, copy, feed, scans, scanStatus] = await Promise.all([
    invokeSafe("mint_snapshot", undefined, { quiet: true, fallback: undefined }),
    ...["copy_mint_status", "calendar_get_feed", "calendar_snapshot", "calendar_scan_status"]
      .map((cmd) => invokeSafe(cmd, undefined, { quiet: true })),
  ]);
  if (request !== homeNowRequest) return;
  const mintPage = mint?.kind === "raw" ? "raw" : mint?.kind === "scatter" ? "scatter" : "tasks";
  $("home-now-mint").dataset.goto = mint?.running ? mintPage : "tasks";
  $("home-now-mint-value").textContent = mint === undefined
    ? t("home.nowUnavailable")
    : mint?.running
      ? [mint.slug, mint.phaseLabel || mint.stage].filter(Boolean).join(" · ")
      : t("home.nowIdle");

  const copyState = t(copy?.running ? "home.nowRunning" : "home.nowStopped");
  const watched = t("home.nowWatched").replace("{count}", copy?.config?.watch?.length ?? 0);
  $("home-now-copy-value").textContent = copy ? `${copyState} · ${watched}` : "—";

  const next = (feed?.drops || []).filter((drop) => !calDropSoldOut(drop))
    .map((drop) => ({ drop, at: calUpcomingStart(drop) }))
    .filter(({ at }) => at > 0)
    .sort((a, b) => a.at - b.at)[0];
  $("home-now-drop-value").textContent = next
    ? `${next.drop.name || next.drop.slug} · ${new Date(next.at * 1000).toLocaleString(getLang() === "ru" ? "ru" : undefined)}`
    : "—";

  const latest = (scans?.entries || []).reduce((last, entry) => !last || entry.scannedAt > last.scannedAt ? entry : last, null);
  const verdict = latest?.cancelled ? t("home.nowScanCancelled") : latest?.error ? t("home.nowScanError")
    : t("home.nowEligible").replace("{eligible}", latest?.eligibleWallets ?? 0).replace("{total}", latest?.wallets ?? 0);
  $("home-now-wl-value").textContent = scanStatus?.lastError && scanStatus.lastFinishedAt >= (latest?.scannedAt ?? 0)
    ? t("home.nowScanError") : latest ? `${latest.name || latest.slug} · ${verdict}` : "—";
}

function homeNowVisible() {
  return !$("view-main").classList.contains("hidden") && !$("page-home").classList.contains("hidden");
}

function showMain() {
  hide($("view-unlock"));
  show($("view-main"));
  loadAppVersion().catch(console.error);
  setupMintSideListeners().catch(console.error);
  armMintAudioOnGesture();
  Promise.all([loadTasksFromDisk(), loadScatterTasksFromDisk(), loadRunsHistoryFromDisk()])
    .then(() => {
      startMintRunWatch();
      return navigate("home");
    })
    .then(() => maybeOnboard())
    .catch(console.error);
}

async function loadRunsHistoryFromDisk() {
  try {
    const file = await invoke("load_runs_history");
    const runs = Array.isArray(file?.runs) ? file.runs : [];
    mintRunHistory = runs
      .map((r) => ({
        at: r.at || r.startedAt || null,
        slug: r.slug || "",
        phase: r.phase || "",
        chain: r.chain || "",
        confirmed: r.confirmed ?? 0,
        failed: r.failed ?? 0,
        elapsedMs: r.elapsedMs ?? r.elapsed_ms ?? null,
        dryRun: !!(r.dryRun ?? r.dry_run),
        exportJson: r.exportJson || r.export_json || null,
        exportCsv: r.exportCsv || r.export_csv || null,
      }))
      .filter((r) => r.slug || r.at);
    if (mintRunHistory.length > 100) mintRunHistory.length = 100;
    runsHistoryLoaded = true;
    // Restore home "last mint" from newest run if empty
    const home = $("home-last-mint");
    if (home && mintRunHistory.length && home.dataset.hasRun !== "1") {
      const r = mintRunHistory[0];
      home.dataset.hasRun = "1";
      home.textContent = [
        `${r.slug} · ${r.phase} · ${r.chain}`,
        `ok=${r.confirmed} fail=${r.failed} dry=${r.dryRun} ${r.elapsedMs ?? "—"}ms`,
        r.exportJson || "",
        r.exportCsv || "",
      ]
        .filter(Boolean)
        .join("\n");
    }
  } catch (e) {
    console.warn("load_runs_history", e);
    runsHistoryLoaded = true;
  }
}

function scheduleSaveRunsHistory() {
  if (runsHistorySaveTimer) clearTimeout(runsHistorySaveTimer);
  runsHistorySaveTimer = setTimeout(() => {
    // A failed save used to be console-only, so the operator believed history
    // was persisted when it was not. The backend now reports real write errors
    // (fsync/rename) instead of silently falling back, so surface them.
    saveRunsHistoryToDisk().catch((e) => {
      console.warn("save runs history", e);
      showToast(`Could not save run history: ${e}`, "warn");
    });
  }, 300);
}

async function saveRunsHistoryToDisk() {
  await invoke("save_runs_history", {
    file: {
      version: 1,
      runs: mintRunHistory.slice(0, 100).map((r) => ({
        at: r.at,
        slug: r.slug,
        phase: r.phase,
        chain: r.chain,
        confirmed: r.confirmed,
        failed: r.failed,
        elapsedMs: r.elapsedMs,
        dryRun: r.dryRun,
        exportJson: r.exportJson || null,
        exportCsv: r.exportCsv || null,
      })),
    },
  });
}

let sideListenersArmed = false;

async function setupMintSideListeners() {
  // `showMain()` runs after *every* unlock (including each idle-lock → unlock
  // cycle) and the unlisten handles were discarded, so after N unlocks a single
  // confirm event fired N chimes and one 401 raised N toasts.
  if (sideListenersArmed) return;
  sideListenersArmed = true;
  try {
    const { listen } = window.__TAURI__.event;
    await listen("mint-first-confirm", (ev) => {
      flashConfirmBadge(ev.payload || { beep: false });
    });
    await listen("mint-reauth", (ev) => {
      const d = ev.payload?.detail || ev.payload?.message || "re-auth";
      showToast(String(d), "warn");
    });
  } catch (e) {
    console.warn("side listeners", e);
  }
}

// —— First-run onboarding ——
const ONBOARD_KEY = "minter_onboard_v1_done";

async function maybeOnboard() {
  try {
    if (localStorage.getItem(ONBOARD_KEY) === "1") return;
    const s = await invoke("get_status");
    const steps = [];
    if (!s.wallet_count) steps.push("Import or add burner wallets (Wallets)");
    if (!s.rpc_ok) steps.push("Set Alchemy or RPC URLs (Settings) and Probe (RPCs)");
    steps.push("Open Tasks → create task → Start → sim → tx → wait for confirm");
    steps.push("Only switch to LIVE when you are sure (top-right chip)");
    $("onboard-title").textContent = "Setup checklist";
    $("onboard-body").textContent =
      s.wallet_count && s.rpc_ok
        ? "Vault is ready. Quick path:"
        : "Complete these steps before a live drop:";
    const ol = $("onboard-steps");
    ol.innerHTML = "";
    for (const t of steps) {
      const li = document.createElement("li");
      li.textContent = t;
      ol.appendChild(li);
    }
    show($("onboard-overlay"));
    trapFocus($("onboard-overlay"));
  } catch (e) {
    console.warn("onboard", e);
  }
}

/** Dismiss onboarding (Skip / Next / Escape) and mark it seen. */
function dismissOnboarding() {
  localStorage.setItem(ONBOARD_KEY, "1");
  hide($("onboard-overlay"));
  releaseFocus($("onboard-overlay"));
}

$("onboard-skip")?.addEventListener("click", dismissOnboarding);
$("onboard-next")?.addEventListener("click", async () => {
  dismissOnboarding();
  const s = await invoke("get_status").catch(() => null);
  if (s && !s.wallet_count) navigate("wallets");
  else if (s && !s.rpc_ok) navigate("settings");
  else navigate("tasks");
});

// Unlock click / Enter live in unlock-gate.js (classic script) so a module
// load failure cannot leave the button disabled. After a successful unlock
// the gate calls this hook so the rest of the app boots.
window.__minterOnUnlocked = function (n) {
  showMain();
  if ($("wallet-msg")) {
    $("wallet-msg").textContent =
      n === 0 ? "Vault unlocked (empty — import burners)" : `Unlocked ${n} wallet(s)`;
  }
};

// Refresh while the vault is still unlocked: don't leave the operator on a
// password wall they already passed (looks like every button is dead).
invokeSafe("get_status", undefined, { quiet: true }).then((s) => {
  const main = $("view-main");
  if (s && s.unlocked && main && main.classList.contains("hidden")) {
    showMain();
  }
});

// Sidebar nav
let copyDirty = false;
let copyPending = false;
let copyVersion = 0;

function renderCopyMint(state) {
  const active = state.running || state.inFlight;
  $("copy-fields").disabled = active || copyPending;
  $("copy-save").disabled = active || copyPending;
  $("copy-start").disabled = active || copyPending || copyDirty;
  $("copy-stop").disabled = !state.running || copyPending;
  const status = state.issue || (state.inFlight ? "inFlight" : state.running ? "running" : "stopped");
  $("copy-status").textContent = t("copy." + status) + " · " + state.used + "/" + state.config.totalCap;
  $("copy-events").replaceChildren(...state.events.map((event) => {
    const li = document.createElement("li");
    const details = event.results.map((row) =>
      [row.address, row.status, row.txHash, row.gasUsed == null ? "" : row.gasUsed + " gas"].filter(Boolean).join(" ")
    ).join("; ");
    li.textContent = [new Date(event.at * 1000).toLocaleTimeString(), event.dryRun ? t("copy.dry") : "LIVE",
      t("copy." + event.status), "×" + event.quantity, event.contract, event.sourceTx, details].filter(Boolean).join(" · ");
    return li;
  }));
}

function fillCopyMint(config, wallets) {
  const chain = $("copy-chain");
  chain.replaceChildren(...Array.from($("raw-chain").options).filter((o) => o.value).map((o) => o.cloneNode(true)));
  if (!Array.from(chain.options).some((o) => o.value === config.chain)) chain.add(new Option(config.chain, config.chain));
  chain.value = config.chain;
  $("copy-wallets").replaceChildren(...[...new Set(wallets.map((w) => w.address.toLowerCase()).concat(config.wallets.map((w) => w.toLowerCase())))]
    .map((address) => new Option(address, address, false, config.wallets.some((w) => w.toLowerCase() === address))));
  for (const [id, value] of Object.entries({
    watch: config.watch.join("\n"), allow: config.allow.join("\n"), deny: config.deny.join("\n"),
    price: config.maxValue, "wallet-cap": config.perWalletCap, "total-cap": config.totalCap, cooldown: config.cooldownSec
  })) $("copy-" + id).value = value;
  $("copy-dry").checked = config.dryRun;
}

async function loadCopyMint() {
  if (copyPending) return;
  copyVersion++;
  copyPending = true;
  $("copy-fields").disabled = true;
  $("copy-save").disabled = $("copy-start").disabled = $("copy-stop").disabled = true;
  try {
    const [state, wallets] = await Promise.all([invoke("copy_mint_status"), invoke("list_wallets")]);
    fillCopyMint(state.config, wallets);
    copyDirty = false;
    copyPending = false;
    renderCopyMint(state);
  } catch (e) {
    $("copy-status").textContent = String(e);
  } finally {
    copyPending = false;
  }
}

async function copyMintAction(cmd, args) {
  if (copyPending) return;
  copyVersion++;
  copyPending = true;
  $("copy-fields").disabled = true;
  $("copy-save").disabled = $("copy-start").disabled = $("copy-stop").disabled = true;
  try {
    const state = await invoke(cmd, args);
    if (cmd === "copy_mint_save") copyDirty = false;
    copyPending = false;
    renderCopyMint(state);
  } catch (e) {
    const message = e?.message ?? String(e);
    showToast(message === "copy.liveConfirmRequired" ? t(message) : message, "warn");
    copyPending = false;
    await refreshCopyMint();
  }
}

async function refreshCopyMint() {
  if (copyPending || $("page-copy-mint").classList.contains("hidden")) return;
  const version = copyVersion;
  const state = await invokeSafe("copy_mint_status", undefined, { quiet: true });
  if (state && !copyPending && version === copyVersion) renderCopyMint(state);
}

$("copy-form").addEventListener("input", () => {
  copyDirty = true;
  $("copy-start").disabled = true;
});
$("copy-form").addEventListener("submit", (event) => {
  event.preventDefault();
  const addresses = (id) => $("copy-" + id).value.split(/[\s,]+/).filter(Boolean);
  copyMintAction("copy_mint_save", { input: {
    chain: $("copy-chain").value,
    watch: addresses("watch"), allow: addresses("allow"), deny: addresses("deny"),
    wallets: Array.from($("copy-wallets").selectedOptions, (o) => o.value),
    maxValue: $("copy-price").value,
    perWalletCap: Number($("copy-wallet-cap").value),
    totalCap: Number($("copy-total-cap").value),
    cooldownSec: Number($("copy-cooldown").value),
    dryRun: $("copy-dry").checked
  } });
});
$("copy-start").addEventListener("click", () => {
  if (copyDirty) return;
  const confirm = $("copy-dry").checked ? "" : window.prompt(t("copy.confirm"));
  if (confirm !== null) copyMintAction("copy_mint_start", { confirm });
});
$("copy-stop").addEventListener("click", () => copyMintAction("copy_mint_stop"));
setInterval(refreshCopyMint, 3000);

const mobileNav = window.matchMedia("(max-width: 900px)");
function setMobileNav(open) {
  const sidebar = $("main-sidebar");
  const toggle = $("mobile-nav-toggle");
  const wasOpen = sidebar.classList.contains("nav-open");
  open = open && mobileNav.matches;
  sidebar.classList.toggle("nav-open", open);
  sidebar.inert = mobileNav.matches && !open;
  toggle.setAttribute("aria-expanded", String(open));
  $("nav-backdrop").hidden = !open;
  if (open && !wasOpen) {
    trapFocus(sidebar);
    (sidebar.querySelector(".nav-item.active") || sidebar.querySelector(".nav-item"))?.focus();
  } else if (wasOpen && !open) {
    releaseFocus(sidebar);
    if (mobileNav.matches) toggle.focus();
  }
}

$("mobile-nav-toggle").addEventListener("click", (ev) => setMobileNav(ev.currentTarget.getAttribute("aria-expanded") !== "true"));
$("mobile-nav-close").addEventListener("click", () => setMobileNav(false));
$("nav-backdrop").addEventListener("click", () => setMobileNav(false));
mobileNav.addEventListener("change", () => setMobileNav(false));
document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape" && $("main-sidebar").classList.contains("nav-open")) {
    setMobileNav(false);
  }
});
setMobileNav(false);
setInterval(() => { if (homeNowVisible()) refreshHomeNow().catch(console.warn); }, 15000);

document.querySelectorAll(".nav-item[data-page]").forEach((btn) => {
  btn.addEventListener("click", () => navigate(btn.dataset.page));
});
document.querySelectorAll("[data-goto]").forEach((btn) => {
  btn.addEventListener("click", () => navigate(btn.dataset.goto));
});

// Language EN/RU
applyI18n();
armIdleLockListeners();
$("lang-chip")?.addEventListener("click", () => {
  setLang(getLang() === "en" ? "ru" : "en");
  applyI18n();
  paintStreamStatus();
  if (homeNowVisible()) refreshHomeNow().catch(console.warn);
  const title = $("page-title");
  const active = document.querySelector(".nav-item.active");
  if (title && active?.dataset.page) {
    title.textContent = t("page." + active.dataset.page);
  }
  renderWalletsVirtual();
  // Card tiles are built with t() rather than data-i18n, so applyI18n alone
  // leaves them in the previous language.
  renderWalletCards();
  scheduleMintTableRender();
  if (tasksLoaded) renderTaskList();
  if (scatterTasksLoaded) renderScatterTaskList();
  renderOsSession();
  renderOsMarketHead();
  osActSig = "";
  clearOsRowEls();
  renderOsListings();
  syncOsFilterChips();
  renderOsTraitPanel();
  syncOsBuyerUi();
  syncOsLiveChip();
  paintWlPage();
  renderCalendar();
});

// Dry/Live is per-screen now (each tool has its own checkbox); the topbar
// chip was removed because it reported a session mode the tools never read.

// —— Wallets: card grid → one card at a time ——————————————————
// A card is a named subset of the single vault, never a separate key store.
// Every wallet action happens inside a card, so no filter can hide rows that a
// destructive button is about to act on.
/** address(lower) → list of card names the wallet belongs to */
let walletGroups = {};
/**
 * The wallet the operator disperses *from*, remembered across sessions.
 *
 * It is one address among hundreds, belongs to no card, and is the same one
 * nearly every time — so hunting for it in a 206-entry dropdown was the whole
 * friction. Stored in wallet_meta.json next to the cards.
 */
let fundingWallet = "";
/** The only vault wallet allowed to buy on OS Buy. Same file as fundingWallet. */
let buyerWallet = "";
let flipWallet = "";
/** card name → { createdAt, collection, phase } — holds cards with no wallets */
let walletCards = {};
/** Sentinel for the vault-wide card; `isValidCardName` refuses it as a name. */
const ALL_CARD = "*all-wallets*";
/** null = looking at the grid; otherwise the open card. */
let activeCard = null;
/** address(lower) → proxy list index */
let walletProxyMap = {};
/** @type {{index:number,label:string}[]} */
let proxyListItems = [];
let walletMetaLoaded = false;
let walletMetaTimer = null;

function addrKey(a) {
  return String(a || "").trim().toLowerCase();
}

function scheduleSaveWalletMeta() {
  if (walletMetaTimer) clearTimeout(walletMetaTimer);
  walletMetaTimer = setTimeout(() => {
    // Group / proxy assignments are operator work — a lost save must not be
    // console-only.
    saveWalletMeta().catch((e) => {
      console.warn("wallet_meta", e);
      showToast(`Could not save wallet groups: ${e}`, "warn");
    });
  }, 250);
}

async function loadWalletMeta() {
  try {
    const f = await invoke("load_wallet_meta");
    walletProxyMap = f.proxyMap || {};
    // Normalize keys, and lift any v1 string into a one-element list so the
    // rest of the UI only ever sees arrays.
    const g = {};
    for (const [k, v] of Object.entries(f.groups || {})) {
      const list = (Array.isArray(v) ? v : [v])
        .map((x) => String(x || "").trim())
        .filter(Boolean);
      if (list.length) g[addrKey(k)] = [...new Set(list)];
    }
    walletGroups = g;
    walletCards = {};
    for (const [name, meta] of Object.entries(f.cards || {})) {
      if (!String(name).trim()) continue;
      walletCards[name] = {
        createdAt: Number(meta?.createdAt) || 0,
        collection: meta?.collection || null,
        phase: meta?.phase || null,
      };
    }
    // Rust backfills this too, but a card referenced by a membership must exist
    // even if this build read a file some other tool wrote.
    for (const list of Object.values(walletGroups)) {
      for (const name of list) {
        if (!walletCards[name]) walletCards[name] = { createdAt: 0, collection: null, phase: null };
      }
    }
    const p = {};
    for (const [k, v] of Object.entries(walletProxyMap)) p[addrKey(k)] = Number(v);
    walletProxyMap = p;
    fundingWallet = f.fundingWallet ? addrKey(f.fundingWallet) : "";
    buyerWallet = f.buyerWallet ? addrKey(f.buyerWallet) : "";
    flipWallet = f.flipWallet ? addrKey(f.flipWallet) : "";
    walletMetaLoaded = true;
    try { renderWalletCards(); } catch (e) { console.warn("renderWalletCards", e); }
    try { renderTaskGroupButtons(); } catch (e) { console.warn("renderTaskGroupButtons", e); }
    try { renderWlGroupButtons(); } catch (e) { console.warn("renderWlGroupButtons", e); }
  } catch (e) {
    console.warn("load_wallet_meta", e);
    walletMetaLoaded = true;
  }
}

async function saveWalletMeta() {
  await invoke("save_wallet_meta", {
    // v2: address → list of groups. Rust re-normalizes whatever arrives and
    // always writes v2, so the version here is a statement of intent, not a
    // switch.
    file: {
      version: 2,
      groups: walletGroups,
      proxyMap: walletProxyMap,
      cards: walletCards,
      fundingWallet: fundingWallet || null,
      buyerWallet: buyerWallet || null,
      flipWallet: flipWallet || null,
    },
  });
}

/**
 * Every group the wallet belongs to. A wallet whitelisted for two drop phases
 * belongs to both cards, so this is always a list (schema v2).
 * @returns {string[]}
 */
function walletGroupsOf(address) {
  const v = walletGroups[addrKey(address)];
  if (Array.isArray(v)) return v;
  // Defensive: a v1 value that slipped past the migration.
  return v ? [String(v)] : [];
}

/** First group, for the places that can only show one. "" when ungrouped. */
function walletGroupOf(address) {
  return walletGroupsOf(address)[0] || "";
}

/**
 * Label for a one-line group cell: the first name, plus "+N" when the wallet
 * belongs to more. The full list goes in the title — widening the column to fit
 * three phase names would cost more than it's worth.
 */
function groupBadgeText(list) {
  if (!list.length) return "—";
  return list.length === 1 ? list[0] : `${list[0]} +${list.length - 1}`;
}

function walletInGroup(address, group) {
  return walletGroupsOf(address).includes(group);
}

/** Add `group` to a wallet, keeping the list unique and order stable. */
function addWalletToGroup(address, group) {
  const g = String(group || "").trim();
  if (!g) return false;
  const k = addrKey(address);
  const list = walletGroupsOf(k).slice();
  if (list.includes(g)) return false;
  list.push(g);
  walletGroups[k] = list;
  return true;
}

/** Remove `group` from a wallet; drops the key entirely when nothing is left. */
function removeWalletFromGroup(address, group) {
  const k = addrKey(address);
  const list = walletGroupsOf(k).filter((x) => x !== group);
  if (list.length) walletGroups[k] = list;
  else delete walletGroups[k];
}

/**
 * group name → number of wallets currently in the vault carrying it.
 * Counted from `walletData`, not from `walletGroups`, so an assignment left
 * behind by a deleted wallet doesn't inflate the count (or keep a dead chip
 * on screen).
 */
function groupCounts() {
  const m = new Map();
  // Before the wallet list has loaded (e.g. straight onto the WL page), fall
  // back to the raw assignments so the counts aren't all zero.
  const src =
    walletData && walletData.length
      ? walletData.map((w) => walletGroupsOf(w.address))
      : Object.values(walletGroups);
  // One wallet can add to several counts — that is the point of v2.
  for (const list of src) {
    for (const g of Array.isArray(list) ? list : [list]) {
      if (g) m.set(g, (m.get(g) || 0) + 1);
    }
  }
  return m;
}

/**
 * Every card that exists — including ones with no wallets yet, which is how a
 * freshly created card survives a reload. Newest first: with several drops in
 * flight the one you just made is the one you want.
 */
function getUniqueGroups() {
  return Object.keys(walletCards).sort((a, b) => {
    const ca = walletCards[a]?.createdAt || 0;
    const cb = walletCards[b]?.createdAt || 0;
    if (ca !== cb) return cb - ca;
    return a.localeCompare(b, undefined, { numeric: true });
  });
}

/** A card name must be typeable, trimmed, and never the "all wallets" sentinel. */
function isValidCardName(name) {
  const n = String(name || "").trim();
  return !!n && n !== ALL_CARD;
}

/** One entry point after anything changes card membership or the card list. */
function refreshGroupsUi() {
  renderWalletCards();
  renderTaskGroupButtons();
  renderWlGroupButtons();
  applyWalletView();
}

/** Deterministic color for an arbitrary group name (hash → HSL). */
function groupColor(name) {
  if (!name) return "";
  let hash = 0;
  for (let i = 0; i < name.length; i++) {
    hash = (hash * 31 + name.charCodeAt(i)) | 0;
  }
  const hue = Math.abs(hash) % 360;
  return `hsl(${hue}, 45%, 28%)`;
}

/** Paint the card grid. "All wallets" is the vault itself and always leads. */
function renderWalletCards() {
  const grid = $("wallet-cards-grid");
  if (!grid) return;
  const counts = groupCounts();
  const names = getUniqueGroups();
  const total = (walletData || []).length;

  const tile = (name, label, count, sub, isAll) => {
    const el = document.createElement("div");
    el.className = "wcard" + (isAll ? " is-all" : "");
    el.tabIndex = 0;
    el.dataset.card = name;
    el.innerHTML =
      `<div class="wcard-name">${escapeHtml(label)}</div>` +
      `<div class="wcard-count${count ? "" : " is-empty"}">${count}</div>` +
      `<div class="wcard-sub">${escapeHtml(sub)}</div>`;
    if (!isAll) {
      const acts = document.createElement("div");
      acts.className = "wcard-actions";
      acts.innerHTML =
        `<button type="button" class="btn-group wcard-act" data-act="rename">${escapeHtml(t("cards.rename"))}</button>` +
        `<button type="button" class="btn-group wcard-act" data-act="dissolve" title="${escapeHtml(
          t("cards.dissolveTitle")
        )}">${escapeHtml(t("cards.dissolve"))}</button>`;
      el.appendChild(acts);
    }
    // The tile opens the card; the corner buttons must not.
    el.addEventListener("click", (e) => {
      const act = e.target.closest("[data-act]");
      if (act) {
        e.stopPropagation();
        if (act.dataset.act === "rename") renameCardPrompt(name);
        else dissolveCard(name);
        return;
      }
      openCard(name);
    });
    el.addEventListener("keydown", (e) => {
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        openCard(name);
      }
    });
    return el;
  };

  grid.innerHTML = "";
  grid.appendChild(tile(ALL_CARD, t("cards.all"), total, t("cards.allHint"), true));
  for (const name of names) {
    const n = counts.get(name) || 0;
    const meta = walletCards[name] || {};
    const sub = n === 0 ? t("cards.empty") : meta.collection || meta.phase || "";
    grid.appendChild(tile(name, name, n, sub, false));
  }
  if (!names.length) {
    const empty = document.createElement("div");
    empty.className = "cards-empty";
    empty.textContent = t("cards.none");
    grid.appendChild(empty);
  }

  const summary = $("wallet-cards-summary");
  if (summary) {
    summary.textContent = t("cards.summary", { cards: names.length, n: total });
  }
  const dl = $("wallet-card-datalist");
  if (dl) dl.innerHTML = names.map((g) => `<option value="${escapeHtml(g)}">`).join("");
}

/** Switch between the grid and one card. `null` goes back to the grid. */
function showCardView(name) {
  activeCard = name;
  const grid = $("wallet-cards-panel");
  const card = $("wallet-card-panel");
  if (grid) grid.classList.toggle("hidden", name != null);
  if (card) card.classList.toggle("hidden", name == null);
}

function openCard(name) {
  if (name !== ALL_CARD && !walletCards[name]) return;
  showCardView(name);
  // A selection made in another card would act on wallets not on screen.
  walletSelection.clear();
  walletQuery = "";
  const inp = $("wallet-search");
  if (inp) inp.value = "";
  $("wallet-search-bar")?.classList.add("hidden");
  const isAll = name === ALL_CARD;
  const title = $("wallet-card-title");
  if (title) title.textContent = isAll ? t("cards.all") : name;
  const src = $("wallet-card-source");
  if (src) {
    const meta = walletCards[name] || {};
    src.textContent = isAll ? "" : [meta.collection, meta.phase].filter(Boolean).join(" · ");
  }
  // Removing a membership only makes sense inside a real card.
  $("btn-wallets-remove-from-card")?.classList.toggle("hidden", isAll);
  const hint = $("wallet-drop-hint");
  if (hint) hint.textContent = isAll ? t("wallets.drop") : t("cards.dropHere", { name });
  const wrap = $("wallet-table-wrap");
  if (wrap) wrap.scrollTop = 0;
  updateWalletBulk();
  applyWalletView();
}

function closeCard() {
  showCardView(null);
  walletSelection.clear();
  updateWalletBulk();
  renderWalletCards();
}

$("btn-card-back")?.addEventListener("click", closeCard);

function cardsMsg(text) {
  const el = $("wallet-cards-msg");
  if (el) el.textContent = text;
}

$("btn-card-new")?.addEventListener("click", async () => {
  const name = await openInputModal({
    title: t("cards.newPrompt"),
    placeholder: t("cards.namePh"),
    okLabel: t("cards.new"),
  });
  if (name == null) return;
  if (!isValidCardName(name)) {
    cardsMsg(t("cards.namePh"));
    return;
  }
  if (walletCards[name]) {
    cardsMsg(t("cards.exists", { name }));
    return;
  }
  // Stored even though it holds nothing yet — membership alone would forget it
  // on the next reload.
  walletCards[name] = { createdAt: nowMs(), collection: null, phase: null };
  scheduleSaveWalletMeta();
  cardsMsg(t("cards.created", { name }));
  refreshGroupsUi();
  openCard(name);
});

async function renameCardPrompt(from) {
  const to = await openInputModal({
    title: t("cards.rename"),
    body: from,
    value: from,
    placeholder: t("cards.namePh"),
    okLabel: t("cards.rename"),
  });
  if (to == null || to === from) return;
  if (!isValidCardName(to)) return;
  if (walletCards[to]) {
    cardsMsg(t("cards.exists", { name: to }));
    return;
  }
  walletCards[to] = walletCards[from] || { createdAt: nowMs(), collection: null, phase: null };
  delete walletCards[from];
  for (const [k, list] of Object.entries(walletGroups)) {
    if (!list.includes(from)) continue;
    // Dedupe: a wallet in both names must not end up holding one twice.
    walletGroups[k] = [...new Set(list.map((g) => (g === from ? to : g)))];
  }
  scheduleSaveWalletMeta();
  if (activeCard === from) openCard(to);
  refreshGroupsUi();
}

/**
 * Delete the card, keep every wallet. This is the operation that must never
 * touch keys: a wallet in two phase cards would otherwise vanish from the vault
 * when the first one is cleaned up after a mint.
 */
async function dissolveCard(name) {
  const n = groupCounts().get(name) || 0;
  const ok = await openConfirmModal({
    title: t("cards.dissolve"),
    body: `“${name}” — ${t("cards.wallets", { n })}. ${
      getLang() === "ru"
        ? "Карточка исчезнет, кошельки и ключи останутся в «Все кошельки»."
        : "The card goes away; the wallets and their keys stay in “All wallets”."
    }`,
    requireWord: null,
    okLabel: t("cards.dissolve"),
  });
  if (!ok) return;
  for (const k of Object.keys(walletGroups)) removeWalletFromGroup(k, name);
  delete walletCards[name];
  scheduleSaveWalletMeta();
  if (activeCard === name) closeCard();
  refreshGroupsUi();
}

/** Render dynamic group filter buttons in the task modal. */
function renderTaskGroupButtons() {
  const container = $("task-group-filter");
  if (!container) return;
  // Remove old dynamic buttons (keep "All" and "Select all")
  container.querySelectorAll(".btn-group-filter.dyn").forEach((b) => b.remove());
  const groups = getUniqueGroups();
  const counts = groupCounts();
  const allBtn = container.querySelector('.btn-group-filter[data-group-filter="all"]');
  if (!allBtn) return;
  for (const g of groups) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "btn-group-filter dyn";
    btn.dataset.groupFilter = g;
    btn.innerHTML = `${escapeHtml(g)} <span class="chip-n">${counts.get(g) || 0}</span>`;
    btn.addEventListener("click", () => {
      taskGroupFilter = g;
      container
        .querySelectorAll(".btn-group-filter")
        .forEach((b) => b.classList.remove("is-active"));
      btn.classList.add("is-active");
      // A card button means "mint with exactly these": the selection is
      // replaced, never silently merged with what was ticked before.
      taskPicker.setCardSelection(g);
    });
    allBtn.after(btn);
  }
}

/**
 * Check exactly the wallets of `group` on the WL page ("all" = every wallet).
 * Same idea as the task modal: pick a group, not 600 checkboxes.
 */
function setWlGroupSelection(group) {
  // A card button means "check exactly these" — it replaces the selection
  // ("all" = every wallet) instead of silently adding to it.
  wlPicker.setCardSelection(group);
  const container = $("wl-group-filter");
  if (container) {
    container.querySelectorAll(".btn-group-filter").forEach((b) => {
      b.classList.toggle("is-active", (b.dataset.groupFilter || "all") === group);
    });
  }
}

/** Render dynamic group buttons on the WL check page. */
function renderWlGroupButtons() {
  const container = $("wl-group-filter");
  if (!container) return;
  container.querySelectorAll(".btn-group-filter.dyn").forEach((b) => b.remove());
  const allBtn = container.querySelector('.btn-group-filter[data-group-filter="all"]');
  if (!allBtn) return;
  const counts = groupCounts();
  const markActive = (btn) => {
    container.querySelectorAll(".btn-group-filter").forEach((b) => b.classList.remove("is-active"));
    btn.classList.add("is-active");
  };
  if (!allBtn.dataset.bound) {
    allBtn.dataset.bound = "1";
    allBtn.addEventListener("click", () => {
      setWlGroupSelection("all");
      markActive(allBtn);
    });
  }
  for (const g of getUniqueGroups()) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "btn-group-filter dyn";
    btn.dataset.groupFilter = g;
    btn.innerHTML = `${escapeHtml(g)} <span class="chip-n">${counts.get(g) || 0}</span>`;
    btn.addEventListener("click", () => {
      setWlGroupSelection(g);
      markActive(btn);
    });
    allBtn.after(btn);
  }
  paintWlCardSelect();
}

function walletProxyIdxOf(w) {
  const k = addrKey(w.address);
  if (walletProxyMap[k] != null && Number.isFinite(Number(walletProxyMap[k]))) {
    return Number(walletProxyMap[k]);
  }
  return w.proxyIndex != null ? Number(w.proxyIndex) : null;
}

function walletProxyLabel(w) {
  const idx = walletProxyIdxOf(w);
  if (idx == null || !proxyListItems.length) return w.proxy || "direct";
  const item = proxyListItems.find((p) => p.index === idx);
  return item ? item.label : w.proxy || `p${idx}`;
}

function paintWalletRow(i) {
  const w = walletView[i];
  if (!w) return document.createElement("tr");
  const tr = document.createElement("tr");
  tr.dataset.address = w.address;
  const sel = walletSelection.has(w.address);
  if (sel) tr.classList.add("selected");
  tr.style.height = ROW_H + "px";
  const gList = walletGroupsOf(w.address);
  const g = gList[0] || "";
  const gStyle = g ? ` style="background:${groupColor(g)}"` : "";
  const pidx = walletProxyIdxOf(w);
  let proxyOpts = `<option value="">auto</option>`;
  if (proxyListItems.length) {
    proxyOpts += proxyListItems
      .map(
        (p) =>
          `<option value="${p.index}" ${pidx === p.index ? "selected" : ""}>${escapeHtml(
            `#${p.index} ${p.label}`
          )}</option>`
      )
      .join("");
  } else {
    proxyOpts = `<option value="">${escapeHtml(w.proxy || "direct")}</option>`;
  }
  // Three states, not two: a number, "could not read" (with the reason), and
  // "not checked yet". Collapsing the middle one into a dash is what made an
  // unreachable node look like an empty wallet.
  let bal;
  if (w.balanceEth != null) {
    const chainNote = w.balanceChain ? ` (${w.balanceChain})` : "";
    bal = `<span class="${w.balanceOk ? "ok" : "warn"}" title="${escapeHtml(
      String(w.balanceEth) + chainNote
    )}">${escapeHtml(w.balanceEth)}</span>`;
  } else if (w.balanceErr) {
    bal = `<span class="warn" title="${escapeHtml(w.balanceErr)}">?</span>`;
  } else {
    bal = `<span class="muted">—</span>`;
  }
  tr.innerHTML = `
    <td><input type="checkbox" class="wallet-cb" data-addr="${escapeHtml(w.address)}" ${sel ? "checked" : ""} /></td>
    <td class="muted">${w.index}</td>
    <td class="mono addr-copy" data-addr="${escapeHtml(w.address)}" title="${escapeHtml(w.address)} — ${escapeHtml(t("wallets.clickCopy") || "click to copy")}">${escapeHtml(shortAddr(w.address))}</td>
    <td><span class="wallet-group-pill"${gStyle} title="${escapeHtml(gList.join(", "))}">${escapeHtml(groupBadgeText(gList))}</span></td>
    <td><select class="wallet-proxy-sel" data-addr="${escapeHtml(w.address)}">${proxyOpts}</select></td>
    <td class="mono">${bal}</td>`;
  const cb = tr.querySelector(".wallet-cb");
  cb.addEventListener("change", () => {
    const a = cb.dataset.addr;
    if (cb.checked) walletSelection.add(a);
    else walletSelection.delete(a);
    tr.classList.toggle("selected", cb.checked);
    updateWalletBulk();
  });
  // Full address only fits truncated, so make the cell the copy affordance.
  const addrCell = tr.querySelector(".addr-copy");
  addrCell?.addEventListener("click", async () => {
    const full = addrCell.dataset.addr || "";
    try {
      await navigator.clipboard.writeText(full);
      showToast(`${shortAddr(full)} ${t("wallets.copied") || "copied"}`, "ok");
    } catch {
      showToast(t("wallets.copyFail") || "Copy failed", "warn");
    }
  });
  const selEl = tr.querySelector(".wallet-proxy-sel");
  selEl?.addEventListener("change", () => {
    const a = addrKey(selEl.dataset.addr);
    const v = selEl.value;
    if (v === "" || v == null) delete walletProxyMap[a];
    else walletProxyMap[a] = Number(v);
    scheduleSaveWalletMeta();
  });
  return tr;
}

function renderWalletsVirtual() {
  const wrap = $("wallet-table-wrap");
  const tb = $("wallet-tbody");
  if (!tb) return;
  if (!walletView.length) {
    const msg = walletData.length
      ? t("wallets.noMatch") || "No wallets match the filter"
      : t("wallets.empty");
    tb.innerHTML = `<tr><td colspan="6" class="muted">${escapeHtml(msg)}</td></tr>`;
    return;
  }
  paintVirtualTbody(wrap, tb, walletView.length, paintWalletRow);
}

async function loadWallets() {
  if (!walletMetaLoaded) await loadWalletMeta();
  try {
    proxyListItems = (await invoke("list_proxies")) || [];
  } catch {
    proxyListItems = [];
  }
  const list = await invokeSafe("list_wallets", undefined, { fallback: [] });
  // Preserve the balance cache by address — including which chain it came from
  // and why it failed, or a reload would strip the context off the number and
  // leave the column unlabelled again.
  const balMap = new Map(
    walletData
      .filter((w) => w.balanceEth != null || w.balanceErr)
      .map((w) => [
        addrKey(w.address),
        {
          balanceEth: w.balanceEth,
          balanceOk: w.balanceOk,
          balanceErr: w.balanceErr,
          balanceChain: w.balanceChain,
        },
      ])
  );
  walletData = (list || []).map((w) => {
    const b = balMap.get(addrKey(w.address));
    return {
      ...w,
      group: walletGroupOf(w.address),
      balanceEth: b?.balanceEth ?? null,
      balanceOk: b?.balanceOk,
      balanceErr: b?.balanceErr ?? null,
      balanceChain: b?.balanceChain ?? null,
    };
  });
  // keep selection only for still-present addresses
  const present = new Set(walletData.map((w) => w.address));
  for (const a of [...walletSelection]) {
    if (!present.has(a)) walletSelection.delete(a);
  }
  updateWalletBulk();
  renderWalletCards();
  renderTaskGroupButtons();
  renderWalletProxyBulk();
  bindVirtualScroll("wallet-table-wrap", renderWalletsVirtual);
  applyWalletView();
}

// —— The open card's view ——————————————————————————————————
// `walletView` is what the table renders; `walletData` stays the full set.
let walletQuery = "";
let walletView = [];
/** Optional "only wallets with a positive balance" narrowing, inside a card. */
let walletFundedOnly = false;

/** Recompute the open card's rows and repaint. */
function applyWalletView() {
  // A card dissolved from elsewhere would leave the table empty with no way
  // back — return to the grid instead.
  if (activeCard && activeCard !== ALL_CARD && !walletCards[activeCard]) {
    closeCard();
    return;
  }
  const card = activeCard;
  const q = walletQuery.trim().toLowerCase();
  walletView = (walletData || []).filter((w) => {
    if (card && card !== ALL_CARD && !walletInGroup(w.address, card)) return false;
    if (walletFundedOnly) {
      // Unknown balance is kept: absence of data isn't evidence of zero. The
      // backend sends null (not a dash) when the node couldn't be reached, and
      // anything unparseable is treated as unknown for the same reason.
      const v = w.balanceEth == null ? null : parseFloat(w.balanceEth);
      if (v != null && Number.isFinite(v) && !(v > 0)) return false;
    }
    if (q) {
      // A digits-only query means "wallet #N" — match the index, not any address
      // that happens to contain those digits (searching "6" otherwise matched
      // almost every wallet). Anything else is an address substring search.
      if (/^\d+$/.test(q)) {
        if (!String(w.index).startsWith(q)) return false;
      } else if (!String(w.address).toLowerCase().includes(q)) {
        return false;
      }
    }
    return true;
  });
  const scope =
    activeCard && activeCard !== ALL_CARD
      ? (walletData || []).filter((w) => walletInGroup(w.address, activeCard))
      : walletData || [];
  const cnt = $("wallet-search-count");
  if (cnt) cnt.textContent = walletQuery ? `${walletView.length} / ${scope.length}` : "";
  const countEl = $("wallet-card-count");
  if (countEl) countEl.textContent = t("cards.wallets", { n: scope.length });
  // The bulk bar reports "selected" against the view, so it has to be
  // recomputed here — `loadWallets` calls it while `walletView` is still the
  // previous render's set.
  updateWalletBulk();
  // Counted over the open card, and refreshed right after a balance check.
  // Unknown balances parse to NaN and don't count.
  const fundedEl = $("wallet-funded-count");
  if (fundedEl) {
    fundedEl.textContent = String(scope.filter((w) => parseFloat(w.balanceEth) > 0).length);
  }
  renderWalletsVirtual();
}

$("wallet-funded-only")?.addEventListener("change", (e) => {
  walletFundedOnly = !!e.target.checked;
  applyWalletView();
});

function openWalletSearch() {
  const bar = $("wallet-search-bar");
  if (!bar) return;
  bar.classList.remove("hidden");
  const inp = $("wallet-search");
  inp?.focus();
  inp?.select();
}

function closeWalletSearch() {
  const bar = $("wallet-search-bar");
  if (!bar) return;
  bar.classList.add("hidden");
  walletQuery = "";
  const inp = $("wallet-search");
  if (inp) inp.value = "";
  applyWalletView();
}

$("btn-wallet-search-open")?.addEventListener("click", openWalletSearch);
$("wallet-search-close")?.addEventListener("click", closeWalletSearch);
$("wallet-search")?.addEventListener("input", (e) => {
  walletQuery = e.target.value || "";
  applyWalletView();
});
$("wallet-search")?.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    e.preventDefault();
    e.stopPropagation();
    closeWalletSearch();
  }
});

function updateWalletBulk() {
  const n = walletSelection.size;
  const el = $("wallet-selected-count");
  if (el) el.textContent = String(n);
  // Part of the selection can sit behind the search. Delete acts on all of it,
  // so the count alone is not enough — say how much of it you cannot see.
  const view = walletView || [];
  const inView = view.reduce((acc, w) => acc + (walletSelection.has(w.address) ? 1 : 0), 0);
  const hidden = n - inView;
  const note = $("wallet-selected-hidden");
  if (note) {
    note.textContent = hidden > 0 ? t("wallets.selHidden", { n: hidden }) : "";
    note.classList.toggle("hidden", hidden <= 0);
  }
  // Only show the bar when it has something to act on. It used to sit there
  // permanently reading "0 Selected" while covering the inputs below it.
  const bar = $("wallet-bulk-bar");
  if (bar) bar.classList.toggle("hidden", n === 0);
  for (const id of [
    "btn-wallets-copy",
    "btn-wallets-remove-sel",
    "btn-wallets-to-task",
    "btn-wallets-to-card",
    "btn-wallets-remove-from-card",
  ]) {
    const b = $(id);
    if (b) b.disabled = n === 0;
  }
  // The header checkbox reports the VIEW, not the vault: with a search on it
  // used to sit permanently indeterminate even when every visible row was
  // ticked.
  const all = $("wallets-select-all");
  if (all) {
    all.checked = inView > 0 && inView === view.length;
    all.indeterminate = inView > 0 && inView < view.length;
  }
}

// —— Bulk actions inside the open card ——————————————————————

/** Put the selected wallets into a card, creating it if the name is new. */
$("btn-wallets-to-card")?.addEventListener("click", () => {
  const input = $("wallet-to-card");
  const name = (input?.value || "").trim();
  if (!walletSelection.size) return;
  if (!isValidCardName(name)) {
    if ($("wallet-msg")) $("wallet-msg").textContent = t("cards.namePh");
    input?.focus();
    return;
  }
  if (!walletCards[name]) {
    walletCards[name] = { createdAt: nowMs(), collection: null, phase: null };
  }
  let n = 0;
  // Adds a membership — a wallet stays in every other card it is in.
  for (const a of walletSelection) {
    if (addWalletToGroup(a, name)) n++;
  }
  scheduleSaveWalletMeta();
  if (input) input.value = "";
  if ($("wallet-msg")) $("wallet-msg").textContent = `+${n} → “${name}”`;
  refreshGroupsUi();
});

$("wallet-to-card")?.addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    $("btn-wallets-to-card")?.click();
  }
});

/** Drop the selected wallets out of the open card. Keys are untouched. */
$("btn-wallets-remove-from-card")?.addEventListener("click", () => {
  const card = activeCard;
  if (!card || card === ALL_CARD || !walletSelection.size) return;
  const n = walletSelection.size;
  for (const a of walletSelection) removeWalletFromGroup(a, card);
  scheduleSaveWalletMeta();
  walletSelection.clear();
  if ($("wallet-msg")) $("wallet-msg").textContent = `−${n} ← “${card}”`;
  refreshGroupsUi();
});

$("wallets-select-all")?.addEventListener("change", (e) => {
  const on = e.target.checked;
  // Acts on the VIEW. Ticking this while the search narrowed the table used to
  // select every wallet in the vault, and the next button along deletes keys.
  for (const w of walletView) {
    if (on) walletSelection.add(w.address);
    else walletSelection.delete(w.address);
  }
  updateWalletBulk();
  renderWalletsVirtual();
});

$("btn-wallets-copy")?.addEventListener("click", async () => {
  const text = [...walletSelection].join("\n");
  try {
    await navigator.clipboard.writeText(text);
    $("wallet-msg").textContent = `Copied ${walletSelection.size} address(es)`;
  } catch {
    $("wallet-msg").textContent = text;
  }
});

/**
 * Fill the bulk proxy dropdown. Rebuilt on every wallet load because the proxy
 * file is edited outside this page.
 */
function renderWalletProxyBulk() {
  const sel = $("wallet-proxy-bulk");
  if (!sel) return;
  const prev = sel.value;
  const fixed = [
    `<option value="rr">${escapeHtml(t("wallets.proxyRr"))}</option>`,
    `<option value="">${escapeHtml(t("wallets.proxyAuto"))}</option>`,
  ];
  const items = proxyListItems.map(
    (pr) => `<option value="${pr.index}">${escapeHtml(`#${pr.index} ${pr.label}`)}</option>`
  );
  sel.innerHTML = fixed.concat(items).join("");
  if ([...sel.options].some((o) => o.value === prev)) sel.value = prev;
}

/**
 * Assign proxies to the selection in one go.
 *
 * Doing this per row is 1700 dropdowns, which is why the mapping used to be
 * left to whatever the auth step picked. "Spread evenly" walks the proxy list
 * round-robin in vault order, so a run's load lands on as many exit IPs as
 * there are — the reason proxies are here at all since the 15 Aug throttling.
 */
$("btn-wallets-proxy")?.addEventListener("click", () => {
  const sel = $("wallet-proxy-bulk");
  if (!sel || !walletSelection.size) return;
  const mode = sel.value;
  // Vault order, not click order: a stable spread is reproducible between runs.
  const targets = (walletData || [])
    .filter((w) => walletSelection.has(w.address))
    .map((w) => w.address);
  if (mode === "rr" && !proxyListItems.length) {
    if ($("wallet-msg")) $("wallet-msg").textContent = t("wallets.proxyNone");
    return;
  }
  targets.forEach((a, i) => {
    const k = addrKey(a);
    if (mode === "") delete walletProxyMap[k];
    else if (mode === "rr") {
      walletProxyMap[k] = Number(proxyListItems[i % proxyListItems.length].index);
    } else {
      walletProxyMap[k] = Number(mode);
    }
  });
  scheduleSaveWalletMeta();
  applyWalletView();
  const label =
    mode === "rr"
      ? t("wallets.proxySpread", { n: targets.length, p: proxyListItems.length })
      : mode === ""
        ? t("wallets.proxyCleared", { n: targets.length })
        : t("wallets.proxyPinned", { n: targets.length, p: mode });
  if ($("wallet-msg")) $("wallet-msg").textContent = label;
  showToast(label, "ok");
});

$("btn-wallets-remove-sel")?.addEventListener("click", async () => {
  if (!walletSelection.size) return;
  const targets = [...walletSelection];
  const visible = new Set((walletView || []).map((w) => w.address));
  const hidden = targets.filter((a) => !visible.has(a)).length;
  const ok = await openConfirmModal({
    title: "Delete keys",
    body:
      `Permanently delete ${targets.length} wallet(s) and their private keys from the vault? ` +
      `This is not the same as removing them from a card — the keys are gone.` +
      // Deleting keys you cannot see is the one mistake here that can't be
      // undone, so spell it out instead of listing 8 of 600 addresses.
      (hidden > 0 ? ` ${hidden} of them are hidden by the current search.` : ""),
    lines: targets.slice(0, 8).map(shortAddr),
    requireWord: hidden > 0 ? "DELETE" : null,
    okLabel: "Delete",
  });
  if (!ok) return;
  const failed = [];
  for (const address of targets) {
    try {
      await invoke("remove_wallet", { address });
      delete walletGroups[addrKey(address)];
      delete walletProxyMap[addrKey(address)];
    } catch (e) {
      // One failure used to abort the loop before the reload, leaving already
      // deleted wallets on screen. Keep going and report at the end.
      failed.push(`${shortAddr(address)}: ${e}`);
    }
  }
  scheduleSaveWalletMeta();
  await loadWallets();
  await refreshStatus();
  $("wallet-msg").textContent = failed.length
    ? `Removed ${targets.length - failed.length}/${targets.length} — failed: ${failed.join("; ")}`
    : `Removed ${targets.length} wallet(s)`;
});

$("btn-wallets-balances")?.addEventListener("click", async () => {
  const chain = ($("wallet-balance-chain")?.value || "").trim() || null;
  const chainLabel = chain || "default";
  if ($("wallet-msg"))
    $("wallet-msg").textContent = `Checking balances (${chainLabel})…`;
  $("btn-wallets-balances").disabled = true;
  try {
    // Selection first, otherwise the open card — checking all 600 while you are
    // standing in a card of 20 is slow and burns the node's budget.
    const scope = walletSelection.size
      ? [...walletSelection]
      : (walletView.length ? walletView : walletData).map((w) => w.address);
    const rows = await invoke("wallet_balances", {
      input: { walletAddresses: scope, chain },
    });
    const map = new Map(rows.map((r) => [addrKey(r.address), r]));
    for (const w of walletData) {
      const r = map.get(addrKey(w.address));
      if (r) {
        w.balanceEth = r.balanceEth ?? null;
        w.balanceOk = r.ok;
        w.balanceErr = r.error || null;
        w.balanceChain = r.chain || chain;
      } else if (w.balanceChain && chain && String(w.balanceChain).toLowerCase() !== chain.toLowerCase()) {
        // One cache slot per wallet: a wallet left out of this run would keep
        // showing the previous network's number in the same column, with
        // nothing to tell the two apart. Drop it instead of mixing chains.
        w.balanceEth = null;
        w.balanceOk = false;
        w.balanceErr = null;
        w.balanceChain = null;
      }
    }
    // The Funded filter reads these values, so re-derive the view — repainting
    // alone left it filtered on the previous round of data.
    applyWalletView();
    const okN = rows.filter((r) => r.ok).length;
    const errN = rows.filter((r) => r.error).length;
    if ($("wallet-msg")) {
      $("wallet-msg").textContent =
        `Balances (${chainLabel}): ${okN}/${rows.length} funded` +
        (errN ? ` · ${errN} unreadable` : "");
    }
  } catch (e) {
    if ($("wallet-msg")) $("wallet-msg").textContent = String(e);
  } finally {
    $("btn-wallets-balances").disabled = false;
  }
});

/**
 * What the Disperse page should tick as soon as it renders its recipient list.
 *
 * Funding a card meant hand-picking its wallets out of all 206 on the Disperse
 * page, which is unusable past a handful. The card already knows who is in it,
 * so it hands that list over instead. Cleared on use.
 * @type {{addrs: string[], card: string, fromSelection: boolean}|null}
 */
let pendingDisperseTo = null;

$("btn-wallets-to-fund")?.addEventListener("click", () => {
  // A selection wins; with none, the card as currently listed. Both are what
  // the operator can see on screen, so nothing is funded silently.
  const fromSelection = walletSelection.size > 0;
  const addrs = fromSelection
    ? [...walletSelection]
    : (walletView || []).map((w) => w.address);
  if (!addrs.length) return;
  pendingDisperseTo = {
    addrs,
    card: activeCard && activeCard !== ALL_CARD ? activeCard : "",
    fromSelection,
  };
  navigate("disperse");
});

$("btn-wallets-to-task")?.addEventListener("click", () => {
  if (!walletSelection.size) return;
  openTaskModal({
    mode: "create",
    template: {
      name: `group-${Date.now().toString(36).slice(-4)}`,
      wallets: [...walletSelection],
    },
  });
  navigate("tasks");
});

/**
 * Run an import; whatever it adds joins the card you are standing in. That is
 * the workflow the cards exist for — import the wallets for this drop straight
 * into their card instead of importing 600 and hand-picking rows.
 *
 * The import commands report every address in the input, not just the new
 * ones, so pasting keys the vault already holds still files them under the
 * open card — which is the whole point of importing into a card.
 *
 * @param {() => Promise<{msg:string, addresses:string[]}>} run performs the import
 * @returns {Promise<{msg:string, group:string, added:number}>}
 */
async function importWithGroup(run) {
  // Whatever is imported lands in the card you are standing in. "All wallets"
  // is the vault itself, so importing there adds no membership.
  const group = activeCard && activeCard !== ALL_CARD ? activeCard : "";
  const r = await run();
  await loadWallets();
  let added = 0;
  if (group) {
    for (const a of r.addresses || []) {
      if (addWalletToGroup(a, group)) added++;
    }
    if (added) {
      scheduleSaveWalletMeta();
      refreshGroupsUi();
    }
  }
  await refreshStatus();
  return { msg: r.msg, group, added };
}

/** Append " → group "x" (n)" to an import message when a group was applied. */
function importMsg(r) {
  return r.group && r.added ? `${r.msg} → group "${r.group}" (${r.added})` : r.msg;
}

$("btn-add-key").addEventListener("click", async () => {
  try {
    // Accept a single key OR many pasted one-per-line (also tolerate comma /
    // whitespace separation). One key keeps the fast add_key path; several
    // reuse the bulk import_keys_text command already used by drag-and-drop —
    // so a user can paste 10 keys at once without making a file.
    const raw = $("add-key").value || "";
    const keys = raw
      .split(/[\r\n,\s]+/)
      .map((k) => k.trim())
      .filter(Boolean);
    if (!keys.length) {
      $("wallet-msg").textContent = "Enter at least one private key";
      return;
    }
    const r = await importWithGroup(async () => {
      if (keys.length === 1) {
        const addr = await invoke("add_key", { privateKey: keys[0] });
        return { msg: `Added ${addr}`, addresses: [addr] };
      }
      const out = await invoke("import_keys_text", { text: keys.join("\n") });
      return { msg: `Added ${out.added} key(s)`, addresses: out.addresses };
    });
    $("add-key").value = "";
    autoGrowAddKey();
    $("wallet-msg").textContent = importMsg(r);
  } catch (e) {
    $("wallet-msg").textContent = String(e);
  }
});

/** Grow the add-key textarea to fit pasted keys (1–~6 lines, then scroll). */
function autoGrowAddKey() {
  const el = $("add-key");
  if (!el || el.tagName !== "TEXTAREA") return;
  el.style.height = "auto";
  el.style.height = Math.min(el.scrollHeight, 150) + "px";
}
$("add-key")?.addEventListener("input", autoGrowAddKey);

/**
 * Token for the path currently shown in #import-path, when it came from the
 * native picker. Prefer it over the text: the backend trusts a token it minted
 * itself, whereas a typed path must go through extra validation.
 */
let importPickedToken = null;

$("btn-pick-keys")?.addEventListener("click", async () => {
  try {
    const picked = await invoke("pick_file", {
      title: "Import private keys",
      filters: ["txt", "csv", "*"],
    });
    if (picked?.path) {
      $("import-path").value = picked.path;
      importPickedToken = picked.token;
    }
  } catch (e) {
    $("wallet-msg").textContent = String(e);
  }
});

// Editing the path by hand invalidates the picker token.
$("import-path")?.addEventListener("input", () => {
  importPickedToken = null;
});

$("btn-pick-keys-multi")?.addEventListener("click", async () => {
  try {
    const picked = await invoke("pick_files", {
      title: "Import private key files",
      filters: ["txt", "csv", "*"],
    });
    if (!picked?.length) return;
    const tokens = picked.map((p) => p.token);
    const r = await importWithGroup(async () => {
      const out = await invoke("import_files", { tokens });
      return {
        msg: `Imported ${out.added} key(s) from ${tokens.length} file(s)`,
        addresses: out.addresses,
      };
    });
    $("wallet-msg").textContent = importMsg(r);
  } catch (e) {
    $("wallet-msg").textContent = String(e);
  }
});

$("btn-import").addEventListener("click", async () => {
  try {
    let path = $("import-path").value.trim();
    let token = importPickedToken;
    if (!path) {
      const picked = await invoke("pick_file", {
        title: "Import private keys",
        filters: ["txt", "csv", "*"],
      });
      if (!picked?.path) return;
      path = picked.path;
      token = picked.token;
      importPickedToken = token;
      $("import-path").value = path;
    }
    // Token when the picker supplied it, otherwise the typed path (validated
    // in Rust: no UNC, canonicalized, regular file, size-capped).
    const r = await importWithGroup(async () => {
      const out = await invoke("import_file", token ? { token } : { path });
      return { msg: `Imported ${out.added} key(s)`, addresses: out.addresses };
    });
    $("wallet-msg").textContent = importMsg(r);
  } catch (e) {
    $("wallet-msg").textContent = String(e);
  }
});

// Drag-drop key files onto dropzone (reads file contents via browser File API)
const dropzone = $("wallet-dropzone");
if (dropzone) {
  ["dragenter", "dragover"].forEach((ev) => {
    dropzone.addEventListener(ev, (e) => {
      e.preventDefault();
      e.stopPropagation();
      dropzone.classList.add("is-dragover");
    });
  });
  ["dragleave", "drop"].forEach((ev) => {
    dropzone.addEventListener(ev, (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (ev === "dragleave") dropzone.classList.remove("is-dragover");
    });
  });
  dropzone.addEventListener("drop", async (e) => {
    dropzone.classList.remove("is-dragover");
    const files = [...(e.dataTransfer?.files || [])];
    if (!files.length) return;
    $("wallet-msg").textContent = `Reading ${files.length} file(s)…`;
    try {
      const texts = await Promise.all(
        files.map(
          (f) =>
            new Promise((resolve, reject) => {
              const r = new FileReader();
              r.onload = () => resolve(String(r.result || ""));
              r.onerror = () => reject(r.error);
              r.readAsText(f);
            })
        )
      );
      const merged = texts.join("\n");
      const r = await importWithGroup(async () => {
        const out = await invoke("import_keys_text", { text: merged });
        return {
          msg: `Imported ${out.added} key(s) from drop (${files.length} file(s))`,
          addresses: out.addresses,
        };
      });
      $("wallet-msg").textContent = importMsg(r);
    } catch (err) {
      $("wallet-msg").textContent = String(err);
    }
  });
}

// The "type an address to remove" box is gone: deleting keys now happens only
// through the selection inside a card, where you can see what you picked and
// the confirmation names it.

// —— RPCs ——
const RPC_CHAIN_COLORS = {
  ethereum: "#627eea", base: "#0052ff", polygon: "#8247e5", arbitrum: "#28a0f0",
  optimism: "#ff0420", robinhood: "#00c805", blast: "#f5c84c", zora: "#9aa3b5",
  apechain: "#0054fa", shape: "#2ee6c7", monad: "#8b7bff", megaeth: "#5b8def",
  ink: "#7b7bff", arc: "#00c2ff",
  bsc: "#f0b90b", avalanche: "#e84142",
};
function rpcChainColor(name) {
  return RPC_CHAIN_COLORS[String(name || "").toLowerCase()] || "var(--muted-2)";
}
/** latency (ms) → semantic class: green < 110, amber < 200, red otherwise */
function rpcLatClass(ms) {
  if (ms == null) return "";
  return ms < 110 ? "lat-good" : ms < 200 ? "lat-mid" : "lat-bad";
}
function renderNetworkProbeRows(rows) {
  const tb = $("rpc-net-tbody");
  if (!tb) return;
  if (!rows || !rows.length) {
    tb.innerHTML = `<tr><td colspan="6" class="rpc-empty-cell">${escapeHtml(
      t("rpc.empty") || "No probe yet — Ping networks."
    )}</td></tr>`;
    return;
  }
  tb.innerHTML = "";
  for (const r of rows) {
    const tr = document.createElement("tr");
    const lat = r.latencyMs ?? r.latency_ms;
    const cid = r.chainId ?? r.chain_id;
    const short = r.urlShort || r.url_short || "—";
    const path = r.viaProxy
      ? `proxy ${r.proxyLabel || r.proxy_label || ""}`.trim()
      : "direct";
    const mintFirst = !!(r.preferred);
    const mintBadge = mintFirst
      ? `<span class="rpc-tag mint" title="${escapeHtml(
          t("rpc.mintFirstHint") || "Mint tries this URL first"
        )}">${escapeHtml(t("rpc.mintFirst") || "mint")}</span>`
      : "";
    let ping;
    if (r.ok) {
      const cls = rpcLatClass(lat);
      const barW = lat != null ? Math.max(8, Math.min(100, 100 - lat / 3)) : 100;
      ping = `<span class="rpc-ping"><span class="ms ${cls}">${
        lat != null ? escapeHtml(lat + " ms") : "OK"
      }</span><span class="rpc-bar"><i class="${cls}" style="width:${barW}%"></i></span></span>`;
    } else {
      ping = `<span class="rpc-fail">FAIL</span>`;
    }
    const err = r.error ? ` title="${escapeHtml(r.error)}"` : "";
    const tagCls = r.viaProxy ? "proxy" : "direct";
    tr.innerHTML = `<td><span class="rpc-chain-cell"><span class="rpc-dot" style="--c:${rpcChainColor(
      r.chain
    )}"></span>${escapeHtml(r.chain || "—")}</span></td>
      <td${err}>${ping}</td>
      <td class="mono muted">${cid != null ? escapeHtml(String(cid)) : "—"}</td>
      <td><span class="rpc-tag ${tagCls}">${escapeHtml(path)}</span>${mintBadge}</td>
      <td class="mono cell-clip" title="${escapeHtml(short)}">${escapeHtml(short)}</td>
      <td class="error cell-clip small" title="${escapeHtml(r.error || "")}">${r.ok ? "" : escapeHtml(r.error || "")}</td>`;
    tb.appendChild(tr);
  }
}

$("btn-probe-networks")?.addEventListener("click", async () => {
  const btn = $("btn-probe-networks");
  const viaProxy = !!$("rpc-via-proxy")?.checked;
  const tb = $("rpc-net-tbody");
  if (tb)
    tb.innerHTML = `<tr><td colspan="6" class="muted">Pinging networks${
      viaProxy ? " via proxy" : ""
    }…</td></tr>`;
  if (btn) btn.disabled = true;
  try {
    const rows = await invoke("probe_networks", {
      input: { viaProxy, chains: selectedRpcChains() },
    });
    renderNetworkProbeRows(rows);
    await refreshStatus();
  } catch (e) {
    if (tb)
      tb.innerHTML = `<tr><td colspan="6" class="error">${escapeHtml(
        String(e)
      )}</td></tr>`;
  } finally {
    if (btn) btn.disabled = false;
  }
});

$("btn-probe").addEventListener("click", async () => {
  const ul = $("probe-list");
  ul.innerHTML = "<li>Probing…</li>";
  try {
    const rows = await invoke("probe_rpc");
    ul.innerHTML = "";
    for (const r of rows) {
      const li = document.createElement("li");
      li.className = "rpc-url-row " + (r.ok ? "rpc-url-ok" : "rpc-url-bad");
      const lat = r.latencyMs ?? r.latency_ms;
      const chain = r.chainId ?? r.chain_id;
      const short = r.urlShort || r.url_short;
      const txt = r.ok
        ? `OK ${lat}ms chainId=${chain}  ${short}`
        : `FAIL ${short} — ${r.error}`;
      li.innerHTML = `<span class="rpc-url-st"></span><span class="rpc-url-txt">${escapeHtml(txt)}</span>`;
      ul.appendChild(li);
    }
    await refreshStatus();
  } catch (e) {
    ul.innerHTML = `<li class="error">${escapeHtml(String(e))}</li>`;
  }
});

function formatLatency(r) {
  const lines = ["=== RPC ==="];
  for (const row of r.rpc || []) {
    if (!row.ok) {
      lines.push("FAIL " + (row.urlShort || "") + " — " + (row.error || ""));
      continue;
    }
    lines.push(
      "OK " +
        row.urlShort +
        " chainId=" +
        row.chainId +
        " (" +
        row.chainIdMs +
        "ms)" +
        (row.blockNumber != null ? " block=" + row.blockNumber + " (" + row.blockMs + "ms)" : "") +
        (row.baseFeeGwei != null
          ? " fees=" + row.baseFeeGwei + "/" + row.priorityGwei + "gwei (" + row.feesMs + "ms)"
          : "") +
        (row.nonce != null ? " nonce=" + row.nonce + " (" + row.nonceMs + "ms)" : "")
    );
  }
  lines.push("", "=== Proxies ===");
  if (!(r.proxies || []).length) lines.push("(none)");
  else {
    for (const p of r.proxies) {
      lines.push((p.ok ? "OK" : "DOWN") + " " + p.label + " " + (p.status || ""));
    }
  }
  return lines.join("\n");
}

$("btn-latency").addEventListener("click", async () => {
  $("latency-out").textContent = "Measuring…";
  $("btn-latency").disabled = true;
  try {
    const r = await invoke("measure_latency");
    $("latency-out").textContent = formatLatency(r);
    await refreshStatus();
  } catch (e) {
    $("latency-out").textContent = String(e);
  } finally {
    $("btn-latency").disabled = false;
  }
});

// —— Proxies page ——
async function loadProxiesPage() {
  // Was an unguarded `invoke` awaited straight from navigate(): a failure here
  // rejected navigation with nobody listening and the page rendered blank.
  const s = await invokeSafe("get_settings");
  if (!s) return;
  $("set-proxy").value = s.proxyUrl || "";
  // Proxy credentials are masked by default; wire the reveal toggle once (audit L4).
  const proxyRevealTgl = document.getElementById("proxy-reveal-tgl");
  if (proxyRevealTgl && !proxyRevealTgl.dataset.wired) {
    proxyRevealTgl.dataset.wired = "1";
    proxyRevealTgl.addEventListener("change", (e) => {
      const ta = document.getElementById("set-proxy");
      if (ta) ta.style.webkitTextSecurity = e.target.checked ? "none" : "disc";
    });
  }
  const proxyLines = (s.proxyUrl || "")
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith("#"));
  $("proxy-count-hint").textContent = proxyLines.length
    ? `${proxyLines.length} line(s)`
    : "No proxies";
}

$("btn-pick-proxies")?.addEventListener("click", async () => {
  try {
    const picked = await invoke("pick_file", {
      title: "Import proxies list",
      filters: ["txt", "*"],
    });
    if (!picked?.token) return;
    // Opaque token, not a path: the backend only reads files the operator
    // actually chose in the native dialog.
    const text = await invoke("read_text_file", { token: picked.token });
    const cur = $("set-proxy").value.trim();
    $("set-proxy").value = cur ? cur + "\n" + text : text;
    $("proxy-msg").textContent = "Loaded into editor — click Save proxies";
  } catch (e) {
    $("proxy-msg").textContent = String(e);
  }
});

$("btn-save-proxies")?.addEventListener("click", async () => {
  $("proxy-msg").textContent = "Saving…";
  try {
    const cur = await invoke("get_settings");
    const msg = await invoke("save_settings", {
      input: {
        proxyUrl: $("set-proxy").value,
        dryRun: cur.dryRun,
      },
    });
    $("proxy-msg").textContent = msg || "Saved";
    await loadProxiesPage();
    await refreshStatus();
  } catch (e) {
    $("proxy-msg").textContent = String(e);
  }
});

$("btn-proxy-health")?.addEventListener("click", async () => {
  $("proxy-health-out").textContent = "Probing…";
  try {
    const r = await invoke("measure_latency");
    const lines = (r.proxies || []).map(
      (p) => (p.ok ? "OK" : "DOWN") + "  " + p.label + "  " + (p.status || "")
    );
    $("proxy-health-out").textContent = lines.length ? lines.join("\n") : "(no proxies — direct only)";
  } catch (e) {
    $("proxy-health-out").textContent = String(e);
  }
});

// —— Settings ——
async function loadSettings() {
  const s = await invokeSafe("get_settings");
  if (!s) return;
  $("settings-path").textContent = s.configPath ? `File: ${s.configPath}` : "";
  $("set-alchemy").value = "";
  $("set-alchemy").placeholder = s.alchemyMasked
    ? `Stored ${s.alchemyMasked} — leave blank to keep`
    : "Paste Alchemy API key";
  $("alchemy-hint").textContent = s.alchemyMasked
    ? `Key on disk: ${s.alchemyMasked}`
    : "No Alchemy key yet — set one or use custom RPCs.";
  if ($("set-opensea")) {
    $("set-opensea").value = "";
    $("set-opensea").placeholder = s.openseaMasked
      ? `Stored ${s.openseaMasked} — leave blank to keep`
      : "OpenSea API key";
  }
  if ($("opensea-hint")) {
    $("opensea-hint").textContent = s.openseaMasked
      ? `Key on disk: ${s.openseaMasked}`
      : "No OpenSea key stored";
  }
  $("set-rpc-urls").value = s.rpcUrls || "";
  $("set-rpc-eth").value = s.rpcUrlEthereum || "";
  $("set-rpc-base").value = s.rpcUrlBase || "";
  $("set-rpc-polygon").value = s.rpcUrlPolygon || "";
  if ($("set-fb-relay")) {
    $("set-fb-relay").value = s.flashbotsRelayUrl || "";
    $("set-fb-relay").placeholder = "https://relay.flashbots.net";
  }
  if ($("set-fb-blocks")) $("set-fb-blocks").value = s.flashbotsMaxBlocks || 3;
  if ($("set-fb-resubmit")) $("set-fb-resubmit").value = s.flashbotsResubmitMs || 1200;
  // proxies live on Proxies page; keep value if element shared
  if ($("set-proxy") && document.getElementById("page-proxies")?.classList.contains("hidden") === false) {
    /* loaded by loadProxiesPage */
  } else if ($("set-proxy") && !$("set-proxy").value) {
    $("set-proxy").value = s.proxyUrl || "";
  }
  $("set-gas").value = s.gasLimit;
  $("set-prio").value = s.priorityFeeGwei || "auto";
  $("set-base-mult").value = s.baseFeeMultiplier || "2.0";
  $("set-gas-mult").value = s.gasMultiplier || "1.15";
  $("set-retries").value = s.maxRetries ?? 20;
  $("set-gql").checked = !!s.useGql;
  $("set-dry").checked = s.dryRun;
  if ($("set-idle-lock")) {
    $("set-idle-lock").value =
      s.idleLockMinutes != null ? s.idleLockMinutes : 30;
  }
  // No local copy of idleLockMinutes: Rust owns the timer and reads the value
  // straight from settings, so a stale JS cache can no longer disagree with it.
  if ($("set-fee-refresh")) {
    $("set-fee-refresh").value = s.feeRefreshAtFire || "mainnetOnly";
  }
  if ($("set-tg-token")) {
    $("set-tg-token").value = "";
    $("set-tg-token").placeholder = s.telegramMasked
      ? `Stored ${s.telegramMasked} — leave blank to keep`
      : "123456:ABC-…";
  }
  if ($("tg-token-hint")) {
    $("tg-token-hint").textContent = s.telegramMasked
      ? `Token on disk: ${s.telegramMasked}`
      : "No bot token yet";
  }
  if ($("set-tg-chat")) $("set-tg-chat").value = s.telegramChatId || "";
  const tg = s.telegramAlerts || {};
  if ($("set-tg-wlhit")) $("set-tg-wlhit").checked = tg.wl_hit !== false;
  if ($("set-tg-scanerr")) $("set-tg-scanerr").checked = tg.scan_error !== false;
  if ($("set-tg-mintsoon")) $("set-tg-mintsoon").checked = tg.mint_soon !== false;
  if ($("set-tg-stageopen")) $("set-tg-stageopen").checked = tg.stage_open !== false;
  if ($("set-tg-vaultlock")) $("set-tg-vaultlock").checked = tg.vault_locked !== false;
  if ($("set-cal-enabled")) $("set-cal-enabled").checked = s.calendarEnabled !== false;
  if ($("set-cal-interval"))
    $("set-cal-interval").value = String(s.calendarScanIntervalHours || 6);
  if ($("set-cal-premint")) $("set-cal-premint").checked = !!s.calendarPreMintScan;
  if ($("tg-test-msg")) $("tg-test-msg").textContent = "";
  $("set-quiet").checked = s.quiet;
  $("set-beep").checked = s.beep;
  $("set-export").checked = s.exportResults !== false;
  resetIdleLockTimer();
}

$("btn-save-settings").addEventListener("click", async () => {
  $("settings-msg").textContent = "Saving…";
  try {
    // Preserve proxies from current settings if not on proxies form
    const cur = await invoke("get_settings");
    const proxyUrl = $("set-proxy")?.value ?? cur.proxyUrl ?? "";
    const msg = await invoke("save_settings", {
      input: {
        alchemyApiKey: $("set-alchemy").value,
        // Secrets are never cleared by a plain Save — only the explicit
        // danger buttons send the clear* flags.
        clearAlchemy: false,
        openseaApiKey: $("set-opensea")?.value || "",
        clearOpensea: false,
        rpcUrls: $("set-rpc-urls").value,
        rpcUrlEthereum: $("set-rpc-eth").value,
        rpcUrlBase: $("set-rpc-base").value,
        rpcUrlPolygon: $("set-rpc-polygon").value,
        proxyUrl,
        gasLimit: Number($("set-gas").value) || 0,
        useGql: $("set-gql").checked,
        priorityFeeGwei: $("set-prio").value || "auto",
        baseFeeMultiplier: $("set-base-mult").value || "2.0",
        gasMultiplier: $("set-gas-mult").value || "1.15",
        maxRetries: Number($("set-retries").value) || 20,
        quiet: $("set-quiet").checked,
        // #set-skip / #set-live-confirm were dead hidden toggles (removed
        // from markup): preserve the stored values instead of hardcoding.
        skipPreflight: cur.skipPreflight ?? true,
        beep: $("set-beep").checked,
        exportResults: $("set-export").checked,
        dryRun: $("set-dry").checked,
        requireLiveConfirm: cur.requireLiveConfirm ?? true,
        idleLockMinutes: Number($("set-idle-lock")?.value) || 0,
        feeRefreshAtFire: $("set-fee-refresh")?.value || "mainnetOnly",
        flashbotsRelayUrl: $("set-fb-relay")?.value || "",
        flashbotsMaxBlocks: Number($("set-fb-blocks")?.value) || 3,
        flashbotsResubmitMs: Number($("set-fb-resubmit")?.value) || 1200,
        telegramBotToken: $("set-tg-token")?.value || "",
        clearTelegram: false,
        telegramChatId: $("set-tg-chat")?.value || "",
        telegramAlerts: {
          wl_hit: $("set-tg-wlhit")?.checked !== false,
          scan_error: $("set-tg-scanerr")?.checked !== false,
          mint_soon: $("set-tg-mintsoon")?.checked !== false,
          stage_open: $("set-tg-stageopen")?.checked !== false,
          vault_locked: $("set-tg-vaultlock")?.checked !== false,
        },
        calendarEnabled: $("set-cal-enabled")?.checked !== false,
        calendarScanIntervalHours: Number($("set-cal-interval")?.value) || 6,
        calendarPreMintScan: $("set-cal-premint")?.checked || false,
      },
    });
    $("settings-msg").textContent = msg || "Saved";
    await loadSettings();
    await refreshStatus();
  } catch (e) {
    $("settings-msg").textContent = String(e);
  }
});

// —— Destructive key clears: explicit buttons, not "on save" toggles ————
// The old toggles were silently re-unchecked by loadSettings() on every
// refresh (e.g. after "Send test message"), dropping the operator's clear
// intent without feedback. A button acts immediately, with a confirm.
// Minimal payload on purpose: save_settings treats absent fields as "no
// change", so this clears ONLY the named secret.
function bindClearSecretKey(btnId, flag, what) {
  $(btnId)?.addEventListener("click", async () => {
    if (!window.confirm(`Clear the stored ${what}? It is removed from disk immediately — you will have to re-enter it to use it again.`)) {
      return;
    }
    $("settings-msg").textContent = "Clearing…";
    try {
      await invoke("save_settings", { input: { [flag]: true } });
      $("settings-msg").textContent = `${what} cleared`;
      await loadSettings();
      await refreshStatus();
    } catch (e) {
      $("settings-msg").textContent = String(e);
    }
  });
}
bindClearSecretKey("btn-clear-alchemy", "clearAlchemy", "Alchemy API key");
bindClearSecretKey("btn-clear-opensea", "clearOpensea", "OpenSea API key");
bindClearSecretKey("btn-clear-tg", "clearTelegram", "Telegram bot token");

$("btn-tg-test")?.addEventListener("click", async () => {
  const msg = $("tg-test-msg");
  if (msg) msg.textContent = "Sending…";
  try {
    // Save first so the test goes through the token just typed, not the one
    // from the last save — otherwise "test" lies about what was stored.
    await invoke("save_settings", {
      input: {
        telegramBotToken: $("set-tg-token")?.value || "",
        clearTelegram: false,
        telegramChatId: $("set-tg-chat")?.value || "",
      },
    });
    const out = await invoke("telegram_test");
    if (msg) msg.textContent = out || "Sent";
    await loadSettings();
  } catch (e) {
    if (msg) msg.textContent = String(e);
  }
});

// —— Advanced (under Tasks) ——
$("btn-security").addEventListener("click", async () => {
  const s = await invokeSafe("security_status");
  if (!s) return;
  $("security-out").textContent = JSON.stringify(s, null, 2);
});


/** Render sweep results as a table (was a padded monospace dump).
 *  `kind` is "eth" or "nft"; both panes share the layout. */
function renderSweepResults(kind, rows, chain) {
  const tb = $(`sweep-${kind}-tbody`);
  const box = $(`sweep-${kind}-results`);
  const stats = $(`sweep-${kind}-stats`);
  if (!tb || !box) return;
  const list = rows || [];
  if (!list.length) {
    box.classList.add("hidden");
    return;
  }
  box.classList.remove("hidden");
  tb.innerHTML = "";
  let ok = 0;
  let fail = 0;
  for (const r of list) {
    const st = String(r.status || "");
    const up = st.toUpperCase();
    const good = up.includes("CONFIRM") || up.includes("DRY_RUN_OK") || up.includes("SENT");
    if (good) ok++;
    else fail++;
    const tx = r.txHash || r.tx_hash || "";
    const url = tx ? explorerTxUrlLocal(chain, tx) : "";
    const pill = good
      ? `<span class="status-pill status-ok">${escapeHtml(st || "OK")}</span>`
      : `<span class="status-pill status-fail">${escapeHtml(st || "FAIL")}</span>`;
    const detail = r.error
      ? `<span class="error cell-clip" title="${escapeHtml(r.error)}">${escapeHtml(String(r.error).slice(0, 46))}</span>`
      : "";
    const amount = r.gasUsed != null || r.gas_used != null ? "" : "";
    const tr = document.createElement("tr");
    tr.innerHTML = `
      <td class="mono" title="${escapeHtml(r.address || "")}">${escapeHtml(shortAddr(r.address || "—"))}</td>
      <td class="mono muted">${escapeHtml(r.amountEth || r.amount_eth || amount || "—")}</td>
      <td>${pill}</td>
      <td class="mono">${
        url
          ? `<a href="${escapeHtml(url)}" target="_blank" rel="noopener noreferrer">${escapeHtml(shortenHashLocal(tx))}</a>`
          : detail || "—"
      }</td>`;
    tb.appendChild(tr);
  }
  if (stats) {
    stats.textContent = `${ok} ok · ${fail} fail · ${list.length} total`;
  }
}

/** Short tx hash for table cells. */
function shortenHashLocal(h) {
  const s = String(h || "");
  return s.length > 14 ? `${s.slice(0, 8)}…${s.slice(-4)}` : s;
}

function formatSweepRows(rows) {
  if (!rows || !rows.length) return "(no transfers / empty balances)";
  return rows
    .map((r) => {
      const tx = r.txHash || r.tx_hash || "—";
      const err = r.error ? `  ${r.error}` : "";
      const st = String(r.status || "");
      // Surface Flashbots lifecycle tokens clearly
      let phase = "";
      const e = String(r.error || "").toLowerCase();
      if (e.includes("sim ok")) phase = "[sim OK] ";
      else if (e.includes("sim fail")) phase = "[sim FAIL] ";
      else if (e.includes("submit fail")) phase = "[submit FAIL] ";
      else if (e.includes("not included")) phase = "[not included] ";
      else if (e.includes("submitted") || e.includes("waiting inclusion"))
        phase = "[submitted] ";
      else if (e.includes("confirmed") || st.toUpperCase().includes("CONFIRM"))
        phase = "[confirmed] ";
      return `${phase}${st.padEnd(12)} ${r.address}  tx=${tx}${err}`;
    })
    .join("\n");
}


// —— Sweep ETH/NFT toggle (one form, two modes) ——
function setSweepTab(kind) {
  const isEth = kind === "eth";
  $("sweep-tab-eth")?.classList.toggle("is-active", isEth);
  $("sweep-tab-nft")?.classList.toggle("is-active", !isEth);
  $("sweep-tab-eth")?.setAttribute("aria-selected", String(isEth));
  $("sweep-tab-nft")?.setAttribute("aria-selected", String(!isEth));
  $("sweep-pane-eth")?.classList.toggle("hidden", !isEth);
  $("sweep-pane-nft")?.classList.toggle("hidden", isEth);
}
$("sweep-tab-eth")?.addEventListener("click", () => setSweepTab("eth"));
$("sweep-tab-nft")?.addEventListener("click", () => setSweepTab("nft"));

$("btn-sweep-eth")?.addEventListener("click", async () => {
  const dry = $("sweep-eth-dry")?.checked;
  const chain = ($("sweep-eth-chain")?.value || "").trim();
  const to = ($("sweep-eth-to")?.value || "").trim();
  if (!chain) {
    $("sweep-eth-out").textContent = t("sweep.needChain") || "Select network first";
    return;
  }
  if (!to) {
    $("sweep-eth-out").textContent = t("sweep.needDest") || "Destination required";
    return;
  }
  const liveGate = await ensureLiveConfirm({
    dryRun: !!dry,
    title: t("tasks.liveTitle") || "LIVE Sweep ETH",
    body: t("tasks.liveBody") || "Type LIVE to sweep ETH.",
    lines: [`Chain: ${chain}`, `To: ${to}`],
  });
  if (!liveGate.ok) {
    $("sweep-eth-out").textContent = "Cancelled";
    return;
  }
  $("sweep-eth-out").textContent = dry
    ? `Dry-run Sweep ETH (${chain})…`
    : `LIVE Sweep ETH (${chain})…`;
  $("btn-sweep-eth").disabled = true;
  try {
    const rows = await invoke("sweep_eth", {
      input: {
        chain,
        destination: to,
        dryRun: !!dry,
        confirm: liveGate.confirm,
      },
    });
    renderSweepResults("eth", rows, chain);
    $("sweep-eth-out").textContent = formatSweepRows(rows);
  } catch (e) {
    $("sweep-eth-out").textContent = String(e);
  } finally {
    $("btn-sweep-eth").disabled = false;
  }
});

$("btn-sweep-nft")?.addEventListener("click", async () => {
  const dry = $("sweep-nft-dry")?.checked;
  const chain = ($("sweep-nft-chain")?.value || "").trim();
  const contract = ($("sweep-nft-contract")?.value || "").trim();
  const to = ($("sweep-nft-to")?.value || "").trim();
  if (!chain) {
    $("sweep-nft-out").textContent = t("sweep.needChain") || "Select network first";
    return;
  }
  if (!contract || !to) {
    $("sweep-nft-out").textContent = t("sweep.needContractDest") || "Contract + destination required";
    return;
  }
  const liveGate = await ensureLiveConfirm({
    dryRun: !!dry,
    title: t("tasks.liveTitle") || "LIVE Sweep NFTs",
    body: t("tasks.liveBody") || "Type LIVE to sweep NFTs.",
    lines: [`Chain: ${chain}`, `Contract: ${contract}`, `To: ${to}`],
  });
  if (!liveGate.ok) {
    $("sweep-nft-out").textContent = "Cancelled";
    return;
  }
  $("sweep-nft-out").textContent = dry
    ? `Dry-run Sweep NFTs (${chain})…`
    : `LIVE Sweep NFTs (${chain})…`;
  $("btn-sweep-nft").disabled = true;
  try {
    const rows = await invoke("sweep_nfts", {
      input: {
        chain,
        contract,
        destination: to,
        dryRun: !!dry,
        confirm: liveGate.confirm,
      },
    });
    renderSweepResults("nft", rows, chain);
    $("sweep-nft-out").textContent = formatSweepRows(rows);
  } catch (e) {
    $("sweep-nft-out").textContent = String(e);
  } finally {
    $("btn-sweep-nft").disabled = false;
  }
});

$("btn-clear-auth").addEventListener("click", async () => {
  try {
    $("security-out").textContent = await invoke("clear_auth_cache");
  } catch (e) {
    $("security-out").textContent = String(e);
  }
});

// —— WL Check page (multi-wallet eligibility + proxies) ——
/**
 * WL check reads only — it costs OpenSea requests, not money — so it still
 * opens with everything ticked, however large the vault.
 *
 * Screen hierarchy: Collection → Wallets → Check → Eligible phases → Create
 * cards. The wallet table is evidence, not the answer.
 */
const WL_THREADS_KEY = "minter_wl_threads";
const WL_SLUG_KEY = "minter_wl_slug";

const wlPicker = createWalletPicker({
  boxId: "wl-wallet-list",
  allCbId: "wl-wallets-all",
  onChange: () => paintWlWalletSummary(),
});

/** Last rendered report, so phase actions act on exactly what's on screen. */
let wlLastReport = null;
/** Streaming + final rows for the secondary table. */
let wlLiveWallets = [];
/** Card names created/updated from the current report. */
const wlCreatedNames = new Set();
/** name → "created" | "updated" for the current report. */
const wlCreatedKind = new Map();
let wlRun = {
  state: "idle",
  started: 0,
  total: 0,
  done: 0,
  elig: 0,
  no: 0,
  fail: 0,
};
let wlTableFilter = "all";
let wlTablePhase = null;
let wlTableQuery = "";
/** @type {{slug:string,name:string,imageUrl:string,verified:boolean}|null} */
let wlResolved = null;
let wlResolveGen = 0;
let wlBatchUnlisten = null;
let wlCreating = false;
let wlCancelled = false;

async function loadWlWallets() {
  const box = $("wl-wallet-list");
  if (!box) return;
  if (!walletMetaLoaded) await loadWalletMeta();
  try {
    const list = await invoke("list_wallets");
    wlPicker.setWallets(list || []);
    renderWlGroupButtons();
    paintWlWalletSummary();
    restoreWlSlug();
  } catch (e) {
    box.textContent = String(e);
  }
}

function selectedWlWallets() {
  return wlPicker.selected();
}

function wlClassify(w) {
  if (!w.ok) return "err";
  if ((w.eligibleLabels || []).length) return "elig";
  return "no";
}

function parseWlPhase(raw) {
  const s = String(raw || "").replace(/\s*\([^)]*\)\s*$/, "").trim();
  const m = s.match(/^([A-Z][A-Z0-9_]*)#(\d+)$/i);
  if (m) return { kind: m[1].toUpperCase(), n: m[2], raw: s };
  return { kind: s, n: null, raw: s };
}

function prettyWlKind(kind) {
  const map = {
    SIGNED_PRESALE: "Presale",
    PRESALE: "Presale",
    ALLOWLIST: "Allowlist",
    ALLOW_LIST: "Allowlist",
    PUBLIC_SALE: "Public sale",
    PUBLIC: "Public sale",
  };
  if (map[kind]) return map[kind];
  return String(kind || "")
    .replace(/_/g, " ")
    .toLowerCase()
    .replace(/\b\w/g, (c) => c.toUpperCase());
}

function prettyWlPhase(raw) {
  const p = parseWlPhase(raw);
  const kind = prettyWlKind(p.kind);
  return p.n != null ? `${kind} #${p.n}` : kind || String(raw || "");
}

function compactWlPhases(labels) {
  const list = labels || [];
  if (!list.length) return { text: "—", title: "" };
  const groups = new Map();
  for (const lab of list) {
    const p = parseWlPhase(lab);
    const k = prettyWlKind(p.kind);
    if (!groups.has(k)) groups.set(k, []);
    if (p.n != null) groups.get(k).push(p.n);
  }
  const parts = [];
  for (const [k, nums] of groups) {
    parts.push(nums.length ? `${k} #${nums.join(" · #")}` : k);
  }
  return { text: parts.join(" · "), title: list.map(prettyWlPhase).join(", ") };
}

function isPublicWlLabel(lab) {
  return /PUBLIC_SALE|public — not WL|public sale/i.test(String(lab || ""));
}

function shortWlProxy(p) {
  const s = String(p || "direct");
  if (!s || s === "direct") return "direct";
  const hostPort = s.includes("@") ? s.split("@").pop() : s;
  const colon = hostPort.lastIndexOf(":");
  if (colon > 0) {
    const host = hostPort.slice(0, colon);
    const port = hostPort.slice(colon + 1);
    const short = host.length > 8 ? `${host.slice(0, 3)}…` : host;
    return `${short}:${port}`;
  }
  return s.length > 16 ? `${s.slice(0, 6)}…${s.slice(-5)}` : s;
}

function formatWlDuration(sec) {
  const n = Math.max(0, Math.floor(Number(sec) || 0));
  if (n < 60) return `${n}s`;
  const m = Math.floor(n / 60);
  const s = n % 60;
  return `${m}m ${s}s`;
}

function paintWlHeadMeta() {
  const el = $("wl-head-meta");
  if (!el) return;
  const n = wlPicker.count();
  const st = lastUiStatus || {};
  const rawRpc = String(st.rpc || "").trim();
  const rpc = /^\d+$/.test(rawRpc)
    ? rawRpc
    : rawRpc.match(/(\d+)\s*$/)?.[1] || rawRpc.match(/^(\d+)/)?.[1] || "—";
  const proxies = st.proxy_count ?? 0;
  el.textContent = t("wl.headMeta", { n, rpc, proxies });
}

function paintWlWalletSummary() {
  const el = $("wl-sel-count");
  if (el) el.textContent = t("wl.selected", { n: wlPicker.count() });
  paintWlHeadMeta();
  paintWlCardSelect();
}

function paintWlCardSelect() {
  const sel = $("wl-card-select");
  if (!sel) return;
  const counts = groupCounts();
  const names = getUniqueGroups();
  const prev = wlPicker.card ? wlPicker.card() : sel.value || "all";
  const allN = wlPicker.total();
  sel.innerHTML =
    `<option value="all">${escapeHtml(t("pick.allCards") || "All cards")} (${allN})</option>` +
    names
      .map(
        (n) =>
          `<option value="${escapeHtml(n)}">${escapeHtml(n)} (${counts.get(n) || 0})</option>`
      )
      .join("");
  sel.value = names.includes(prev) || prev === "all" ? prev : "all";
}

function paintWlPage() {
  paintWlWalletSummary();
  paintWlCollectionChip();
  paintWlExec();
  paintWlFilterChips();
  if (wlLastReport || wlLiveWallets.length) {
    paintWlPhases(wlRun.state === "done" || wlRun.state === "stopped");
    paintWlTable();
  }
}

function currentWlSlug() {
  if (wlResolved?.slug) return wlResolved.slug;
  return parseOsCollectionSlug($("wl-slug")?.value || "");
}

function showWlColInput() {
  show($("wl-col-input-wrap"));
  hide($("wl-col-chip"));
}

function paintWlCollectionChip() {
  if (!wlResolved) {
    showWlColInput();
    return;
  }
  hide($("wl-col-input-wrap"));
  show($("wl-col-chip"));
  if ($("wl-col-name")) $("wl-col-name").textContent = wlResolved.name;
  if ($("wl-col-slug")) $("wl-col-slug").textContent = wlResolved.slug;
  const img = $("wl-col-img");
  if (img) {
    if (wlResolved.imageUrl) {
      img.src = wlResolved.imageUrl;
      img.classList.remove("hidden");
    } else {
      img.removeAttribute("src");
      img.classList.add("hidden");
    }
  }
  const src = $("wl-col-src");
  if (src) {
    src.textContent = wlResolved.verified ? "OpenSea ✓" : "OpenSea";
    src.classList.toggle("is-plain", !wlResolved.verified);
  }
  if ($("wl-slug")) $("wl-slug").value = wlResolved.slug;
}

function editWlCollection() {
  const slug = wlResolved?.slug || $("wl-slug")?.value || "";
  wlResolved = null;
  showWlColInput();
  const input = $("wl-slug");
  if (input) {
    input.value = slug;
    input.focus();
    input.select();
  }
}

async function resolveWlCollection(raw) {
  const slug = parseOsCollectionSlug(raw);
  if (!slug) return;
  const gen = ++wlResolveGen;
  const hint = $("wl-col-hint");
  if (hint) {
    hint.textContent = t("wl.lookingUp");
    hint.classList.remove("hidden");
  }
  let info = null;
  try {
    info = await invoke("os_collection_info", { slug });
  } catch (_) {
    info = null;
  }
  if (gen !== wlResolveGen) return;
  if (hint) {
    hint.textContent = "";
    hint.classList.add("hidden");
  }
  wlResolved = {
    slug,
    name: info?.name || slug,
    imageUrl: info?.imageUrl || "",
    verified: !!(info && info.name),
  };
  try {
    localStorage.setItem(WL_SLUG_KEY, slug);
  } catch {
    /* ignore */
  }
  paintWlCollectionChip();
}

function restoreWlSlug() {
  if (wlResolved) {
    paintWlCollectionChip();
    return;
  }
  const cur = ($("wl-slug")?.value || "").trim();
  if (cur) {
    resolveWlCollection(cur);
    return;
  }
  try {
    const saved = localStorage.getItem(WL_SLUG_KEY) || "";
    if (saved) resolveWlCollection(saved);
  } catch {
    /* ignore */
  }
}

function openWlManage() {
  const ov = $("wl-manage-overlay");
  if (!ov) return;
  show(ov);
  trapFocus(ov);
  wlPicker.render();
  $("btn-wl-manage-done")?.focus();
}

function closeWlManage() {
  const ov = $("wl-manage-overlay");
  if (!ov || ov.classList.contains("hidden")) return;
  hide(ov);
  releaseFocus(ov);
  paintWlWalletSummary();
}

function paintWlExec() {
  const box = $("wl-exec");
  if (!box) return;
  if (wlRun.state === "idle") {
    hide(box);
    return;
  }
  show(box);
  box.classList.toggle("is-running", wlRun.state === "running");
  box.classList.toggle("is-done", wlRun.state === "done");
  box.classList.toggle("is-stopped", wlRun.state === "stopped");
  box.classList.toggle("is-error", wlRun.state === "error");
  const title = {
    running: t("wl.checkingTitle"),
    done: t("wl.completeTitle"),
    stopped: t("wl.stoppedTitle"),
    error: t("wl.errorTitle"),
  }[wlRun.state] || t("wl.checkingTitle");
  if ($("wl-exec-title")) $("wl-exec-title").textContent = title;
  const elapsed = wlRun.started
    ? Math.floor((Date.now() - wlRun.started) / 1000)
    : 0;
  const total = wlRun.total || 0;
  const done = wlRun.done || 0;
  const pct = total ? Math.min(100, (done / total) * 100) : 0;
  if ($("wl-progress-frac")) $("wl-progress-frac").textContent = `${done} / ${total}`;
  if ($("wl-progress-pct")) $("wl-progress-pct").textContent = `${pct.toFixed(1)}%`;
  if ($("wl-progress-bar")) $("wl-progress-bar").style.width = `${pct}%`;
  if ($("wl-stat-elig")) $("wl-stat-elig").textContent = String(wlRun.elig);
  if ($("wl-stat-no")) $("wl-stat-no").textContent = String(wlRun.no);
  if ($("wl-stat-err")) $("wl-stat-err").textContent = String(wlRun.fail);
  $("wl-stat-err")?.parentElement?.classList.toggle("is-zero", wlRun.fail === 0);
  if ($("wl-stat-time")) $("wl-stat-time").textContent = formatWlDuration(elapsed);
  const rateEl = $("wl-exec-rate");
  if (rateEl) {
    const bits = [];
    if (elapsed > 0 && done > 0) {
      const rate = done / elapsed;
      bits.push(t("wl.rate", { rate: rate.toFixed(1) }));
      const left = total - done;
      if (wlRun.state === "running" && left > 0 && rate > 0) {
        bits.push(t("wl.eta", { t: formatWlDuration(Math.ceil(left / rate)) }));
      }
    }
    rateEl.textContent = bits.join(" · ");
  }
  const meta = $("wl-exec-meta");
  if (meta) {
    if (wlRun.state === "done" || wlRun.state === "stopped") {
      meta.textContent = `${total} · ${formatWlDuration(elapsed)}`;
    } else {
      meta.textContent = "";
    }
  }
}

function recountWlRun(wallets, total) {
  let elig = 0;
  let no = 0;
  let fail = 0;
  for (const w of wallets) {
    const k = wlClassify(w);
    if (k === "elig") elig++;
    else if (k === "err") fail++;
    else no++;
  }
  wlRun.done = wallets.length;
  wlRun.total = total || wallets.length;
  wlRun.elig = elig;
  wlRun.no = no;
  wlRun.fail = fail;
}

function wlRowElement(w) {
  const tr = document.createElement("tr");
  const kind = wlClassify(w);
  const phases = compactWlPhases(w.eligibleLabels);
  const empty = !phases.title;
  const st =
    kind === "elig"
      ? `<span class="status-pill status-ok">WL</span>`
      : kind === "err"
        ? `<span class="status-pill status-fail">FAIL</span>`
        : `<span class="status-pill pill-idle">${escapeHtml(t("wl.statusNone"))}</span>`;
  const meta = w.error
    ? `<span class="error cell-clip" title="${escapeHtml(w.error)}">${escapeHtml(String(w.error).slice(0, 36))}</span>`
    : `<span class="muted">${escapeHtml(String(w.latencyMs || 0))}ms</span>`;
  tr.innerHTML = `
    <td class="mono" title="${escapeHtml(w.address)}">${escapeHtml(shortAddr(w.address))}</td>
    <td><span class="wl-phases-compact${empty ? " is-empty" : ""}" title="${escapeHtml(phases.title)}">${escapeHtml(phases.text)}</span></td>
    <td class="mono muted" title="${escapeHtml(w.proxy || "direct")}">${escapeHtml(shortWlProxy(w.proxy))}</td>
    <td><div class="wl-status-cell">${st}${meta}</div></td>`;
  return tr;
}

function wlDetailLines(w) {
  const out = [
    `—— ${w.address} · proxy=${w.proxy || "direct"} · ${w.latencyMs || 0}ms ——`,
  ];
  if (w.error) {
    out.push(`  ERROR: ${w.error}`);
  } else if (!(w.stages || []).length) {
    out.push("  (no stages)");
  } else {
    for (const s of w.stages) {
      out.push(
        `  ${s.label} | ${s.stageType} | ${s.eligible}` +
          (s.priceEth ? ` | ${s.priceEth} ETH` : "") +
          (s.maxMintable != null ? ` | max=${s.maxMintable}` : "")
      );
    }
  }
  out.push("");
  return out;
}

function paintWlFilterChips() {
  const wallets = wlLiveWallets;
  const n = wallets.length;
  const elig = wallets.filter((w) => wlClassify(w) === "elig").length;
  const no = wallets.filter((w) => wlClassify(w) === "no").length;
  const err = wallets.filter((w) => wlClassify(w) === "err").length;
  const labels = {
    all: t("wl.filter.all", { n }),
    elig: t("wl.filter.elig", { n: elig }),
    no: t("wl.filter.no", { n: no }),
    err: t("wl.filter.err", { n: err }),
  };
  document.querySelectorAll("#wl-filter-chips [data-wl-filter]").forEach((btn) => {
    const key = btn.dataset.wlFilter;
    if (labels[key]) btn.textContent = labels[key];
    btn.classList.toggle("is-active", !wlTablePhase && wlTableFilter === key);
  });
}

function wlTableMatches(w) {
  const kind = wlClassify(w);
  if (wlTablePhase) {
    return (w.eligibleLabels || []).includes(wlTablePhase);
  }
  if (wlTableFilter === "elig" && kind !== "elig") return false;
  if (wlTableFilter === "no" && kind !== "no") return false;
  if (wlTableFilter === "err" && kind !== "err") return false;
  const q = wlTableQuery.trim().toLowerCase();
  if (q && !String(w.address || "").toLowerCase().includes(q)) return false;
  return true;
}

function paintWlTable() {
  const tb = $("wl-tbody");
  if (!tb) return;
  const wallets = wlLiveWallets.filter(wlTableMatches);
  if (!wlLiveWallets.length) {
    tb.innerHTML = `<tr><td colspan="4" class="muted">${escapeHtml(t("wl.empty"))}</td></tr>`;
  } else if (!wallets.length) {
    tb.innerHTML = `<tr><td colspan="4" class="muted">${escapeHtml(t("wallets.noMatch"))}</td></tr>`;
  } else {
    const frag = document.createDocumentFragment();
    for (const w of wallets) frag.appendChild(wlRowElement(w));
    tb.replaceChildren(frag);
  }
  if ($("wl-results-n")) {
    $("wl-results-n").textContent = String(wlLiveWallets.length);
  }
  paintWlFilterChips();
}

function rebuildWlDetail(report) {
  const detail = $("wl-detail");
  if (!detail) return;
  const wallets = report?.wallets || wlLiveWallets;
  const lines = [];
  if (report) {
    lines.push(`Slug: ${report.slug}`);
    if (report.chainId) lines.push(`ChainId: ${report.chainId}`);
    lines.push(`Wallets: ${wallets.length}`, "");
  }
  for (const w of wallets) lines.push(...wlDetailLines(w));
  if (report?.exportDir) {
    lines.push("—— Export (no PUBLIC_SALE as eligible) ——");
    lines.push(`  dir: ${report.exportDir}`);
    if (report.exportCsv) lines.push(`  csv: ${report.exportCsv}`);
    if (report.exportNotEligible) lines.push(`  not_eligible: ${report.exportNotEligible}`);
  }
  detail.textContent = lines.join("\n");
}

function renderWlReport(report, state = "done") {
  wlLastReport = report;
  wlLiveWallets = report?.wallets || [];
  recountWlRun(wlLiveWallets, wlLiveWallets.length);
  wlRun.state = state;
  wlCreatedNames.clear();
  wlCreatedKind.clear();
  wlTableFilter = "all";
  wlTablePhase = null;
  paintWlExec();
  show($("wl-phases"));
  show($("wl-results"));
  paintWlPhases(state === "done" || state === "stopped");
  paintWlTable();
  rebuildWlDetail(report);
}

function kebabName(s) {
  return String(s || "")
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
}

/**
 * Card name for one drop phase: `<slug>-<phase>`, e.g. `fleurhoodart-phase-2`.
 * A label with no latin characters (or none at all) falls back to its position
 * so two phases can never collapse onto one card.
 */
function cardNameForPhase(slug, label, idx) {
  const s = kebabName(slug) || "drop";
  const p = kebabName(label) || `phase-${idx + 1}`;
  return `${s}-${p}`;
}

/**
 * Group a WL report into card name → { addresses, phase }.
 * Only wallets whose check succeeded contribute; PUBLIC_SALE never appears
 * because the backend keeps it out of `eligibleLabels`.
 */
function wlPhaseCards(report) {
  const slug = report?.slug || "";
  const map = new Map();
  for (const w of report?.wallets || []) {
    if (!w.ok) continue;
    (w.eligibleLabels || []).forEach((label, i) => {
      const name = cardNameForPhase(slug, label, i);
      if (!map.has(name)) map.set(name, { phase: label, addresses: [] });
      map.get(name).addresses.push(w.address);
    });
  }
  return map;
}

function wlPublicSeen(wallets) {
  return (wallets || []).some(
    (w) =>
      (w.notEligibleLabels || []).some(isPublicWlLabel) ||
      (w.stages || []).some((s) => /PUBLIC_SALE/i.test(s.stageType || s.label || ""))
  );
}

function paintWlPhases(ready) {
  const list = $("wl-phase-list");
  const other = $("wl-other-phases");
  const createAll = $("btn-wl-create-all");
  if (!list) return;
  const report = wlLastReport || { slug: currentWlSlug(), wallets: wlLiveWallets };
  const cards = wlPhaseCards(report);
  if (!cards.size) {
    list.innerHTML = `<div class="wl-phase-empty">${escapeHtml(t("wl.noPhases"))}</div>`;
    if (createAll) createAll.classList.add("hidden");
  } else {
    list.replaceChildren();
    for (const [name, info] of cards) {
      const card = document.createElement("div");
      const created = wlCreatedNames.has(name);
      const exists = !!walletCards[name];
      const kind = wlCreatedKind.get(name);
      card.className = "wl-phase-card" + (created ? " is-created" : "");
      card.dataset.card = name;
      card.dataset.phase = info.phase;
      if (wlTablePhase === info.phase) card.classList.add("is-active");
      const doneLabel = kind === "updated" ? t("wl.cardUpdated") : t("wl.cardCreated");
      const actions = created
        ? `<span class="wl-phase-done">✓ ${escapeHtml(doneLabel)}</span>
           <button type="button" data-act="open">${escapeHtml(t("wl.openCard"))}</button>`
        : `<button type="button" class="btn-ghost" data-act="view">${escapeHtml(t("wl.viewWallets"))}</button>
           <button type="button" class="primary" data-act="create" ${ready && !wlCreating ? "" : "disabled"}>${escapeHtml(
             exists ? t("wl.updateCard") : t("wl.createCard")
           )}</button>`;
      card.innerHTML = `
        <div class="wl-phase-main">
          <div class="wl-phase-name">${escapeHtml(prettyWlPhase(info.phase))}</div>
          <div class="wl-phase-count">${escapeHtml(t("wl.phaseWallets", { n: info.addresses.length }))}</div>
        </div>
        <div class="wl-phase-actions">${actions}</div>`;
      list.appendChild(card);
    }
    const pending = [...cards.keys()].filter((n) => !wlCreatedNames.has(n)).length;
    if (createAll) {
      createAll.classList.toggle("hidden", !ready || pending < 2);
      createAll.disabled = wlCreating || !ready;
      createAll.textContent = t("wl.createAll", { n: pending });
    }
  }
  if (other) {
    if (wlPublicSeen(report.wallets || [])) {
      other.innerHTML = `<span class="k">${escapeHtml(t("wl.otherPhases"))}</span>${escapeHtml(t("wl.publicSaleNote"))}`;
      other.classList.remove("hidden");
    } else {
      other.classList.add("hidden");
      other.textContent = "";
    }
  }
}

function applyWlCards(cards) {
  const slug = wlLastReport?.slug || currentWlSlug() || "";
  const checked = new Set(
    (wlLastReport?.wallets || wlLiveWallets).filter((w) => w.ok).map((w) => addrKey(w.address))
  );
  for (const [name, info] of cards) {
    const keep = new Set((info.addresses || []).map(addrKey));
    for (const addr of Object.keys(walletGroups)) {
      if (checked.has(addr) && !keep.has(addr)) removeWalletFromGroup(addr, name);
    }
    const prev = walletCards[name];
    const existed = !!prev;
    walletCards[name] = {
      createdAt: prev?.createdAt || nowMs(),
      collection: slug,
      phase: info.phase,
    };
    for (const a of info.addresses) addWalletToGroup(a, name);
    wlCreatedNames.add(name);
    wlCreatedKind.set(name, existed ? "updated" : "created");
  }
  scheduleSaveWalletMeta();
  refreshGroupsUi();
}

async function createWlPhaseCards(onlyName) {
  if (!wlLastReport && !wlLiveWallets.length) return;
  const report = wlLastReport || { slug: currentWlSlug(), wallets: wlLiveWallets };
  const all = wlPhaseCards(report);
  const cards = new Map();
  if (onlyName) {
    if (all.has(onlyName)) cards.set(onlyName, all.get(onlyName));
  } else {
    for (const [name, info] of all) {
      if (!wlCreatedNames.has(name)) cards.set(name, info);
    }
    // A full create also drops checked wallets from older cards of this
    // collection that this run no longer lists — same as the old modal.
    const slug = report.slug || currentWlSlug() || "";
    const checked = new Set(
      (report.wallets || []).filter((w) => w.ok).map((w) => addrKey(w.address))
    );
    for (const name of Object.keys(walletCards)) {
      if (walletCards[name]?.collection !== slug || all.has(name)) continue;
      for (const addr of Object.keys(walletGroups)) {
        if (checked.has(addr)) removeWalletFromGroup(addr, name);
      }
    }
  }
  if (!cards.size) return;
  wlCreating = true;
  paintWlPhases(true);
  try {
    applyWlCards(cards);
    showToast(t("wl.toCardsDone", { n: cards.size }), "ok");
  } finally {
    wlCreating = false;
    paintWlPhases(true);
  }
}

async function openWlCreatedCard(name) {
  closeWlManage();
  await navigate("wallets");
  openCard(name);
}

function viewWlPhase(label) {
  wlTablePhase = label;
  wlTableFilter = "all";
  show($("wl-results"));
  paintWlPhases(wlRun.state === "done" || wlRun.state === "stopped");
  paintWlTable();
  $("wl-results")?.scrollIntoView({ behavior: "smooth", block: "start" });
}

$("wl-wallets-all")?.addEventListener("change", (e) => {
  wlPicker.selectAll(!!e.target.checked);
});

$("wl-card-select")?.addEventListener("change", (e) => {
  setWlGroupSelection(e.target.value || "all");
});

$("btn-wl-manage")?.addEventListener("click", openWlManage);
$("btn-wl-manage-done")?.addEventListener("click", closeWlManage);
$("wl-manage-overlay")?.addEventListener("click", (e) => {
  if (e.target === $("wl-manage-overlay")) closeWlManage();
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") closeWlManage();
});

$("btn-wl-col-edit")?.addEventListener("click", editWlCollection);

$("wl-slug")?.addEventListener("paste", () => {
  setTimeout(() => {
    const v = $("wl-slug")?.value || "";
    if (/opensea\.io\/collection\//i.test(v)) resolveWlCollection(v);
  }, 0);
});
$("wl-slug")?.addEventListener("keydown", (e) => {
  if (e.key !== "Enter") return;
  e.preventDefault();
  resolveWlCollection($("wl-slug")?.value || "");
});
$("wl-slug")?.addEventListener("blur", () => {
  const v = ($("wl-slug")?.value || "").trim();
  if (v) resolveWlCollection(v);
});

$("wl-filter-chips")?.addEventListener("click", (e) => {
  const btn = e.target.closest("[data-wl-filter]");
  if (!btn) return;
  wlTableFilter = btn.dataset.wlFilter || "all";
  wlTablePhase = null;
  paintWlPhases(wlRun.state === "done" || wlRun.state === "stopped");
  paintWlTable();
});

$("wl-result-q")?.addEventListener("input", (e) => {
  wlTableQuery = e.target.value || "";
  paintWlTable();
});

$("wl-phase-list")?.addEventListener("click", async (e) => {
  const btn = e.target.closest("[data-act]");
  if (!btn) return;
  const card = btn.closest(".wl-phase-card");
  if (!card) return;
  const act = btn.dataset.act;
  if (act === "view") viewWlPhase(card.dataset.phase);
  else if (act === "create") await createWlPhaseCards(card.dataset.card);
  else if (act === "open") await openWlCreatedCard(card.dataset.card);
});

$("btn-wl-create-all")?.addEventListener("click", () => createWlPhaseCards(null));

/** Worker count from the UI field, clamped to what the backend accepts. */
function wlThreadCount() {
  const raw = parseInt($("wl-threads")?.value || "4", 10);
  const n = Number.isFinite(raw) ? raw : 4;
  return Math.min(32, Math.max(1, n));
}

(() => {
  const el = $("wl-threads");
  if (!el) return;
  const saved = parseInt(localStorage.getItem(WL_THREADS_KEY) || "", 10);
  if (Number.isFinite(saved) && saved >= 1 && saved <= 16) el.value = String(saved);
  el.addEventListener("change", () => {
    el.value = String(wlThreadCount());
    localStorage.setItem(WL_THREADS_KEY, el.value);
  });
})();

$("btn-wl-stop")?.addEventListener("click", async () => {
  wlCancelled = true;
  try {
    await invoke("cancel_batch");
  } catch (e) {
    console.warn("cancel_batch", e);
  }
  if ($("btn-wl-stop")) $("btn-wl-stop").disabled = true;
});

$("btn-wl-check")?.addEventListener("click", async () => {
  const slug = currentWlSlug();
  const wallets = selectedWlWallets();
  const msg = $("wl-msg");
  const tb = $("wl-tbody");
  const detail = $("wl-detail");
  if (msg) {
    msg.textContent = "";
    msg.classList.remove("error");
  }
  if (!slug) {
    if (msg) {
      msg.textContent = t("wl.slugRequired");
      msg.classList.add("error");
    }
    return;
  }
  if (!wallets.length) {
    if (msg) {
      msg.textContent = t("wl.needWallets");
      msg.classList.add("error");
    }
    return;
  }

  const threads = wlThreadCount();
  wlCancelled = false;
  wlCreatedNames.clear();
  wlCreatedKind.clear();
  wlLiveWallets = [];
  wlLastReport = null;
  wlTableFilter = "all";
  wlTablePhase = null;
  wlTableQuery = "";
  if ($("wl-result-q")) $("wl-result-q").value = "";
  wlRun = {
    state: "running",
    started: Date.now(),
    total: wallets.length,
    done: 0,
    elig: 0,
    no: 0,
    fail: 0,
  };
  if (tb) tb.innerHTML = "";
  if (detail) detail.textContent = "";
  show($("wl-exec"));
  show($("wl-results"));
  show($("wl-phases"));
  paintWlExec();
  paintWlFilterChips();

  const status = () => {
    recountWlRun(wlLiveWallets, wallets.length);
    paintWlExec();
    paintWlFilterChips();
    if ($("wl-results-n")) $("wl-results-n").textContent = String(wlLiveWallets.length);
  };
  const tickPhases = () => {
    status();
    wlLastReport = { slug, chainId: 0, wallets: wlLiveWallets };
    paintWlPhases(false);
  };
  status();
  const timer = setInterval(tickPhases, 1000);

  try {
    const { listen } = window.__TAURI__.event;
    if (wlBatchUnlisten) {
      wlBatchUnlisten();
      wlBatchUnlisten = null;
    }
    wlBatchUnlisten = await listen("batch-event", (ev) => {
      const p = ev.payload || {};
      if (p.kind !== "wlCheck") return;
      if (p.row) {
        const w = p.row;
        wlLiveWallets.push(w);
        if (tb && !wlTablePhase && wlTableFilter === "all" && !wlTableQuery) {
          tb.appendChild(wlRowElement(w));
        }
        if (detail) detail.textContent += wlDetailLines(w).join("\n");
        status();
      } else if (p.cancelled) {
        wlCancelled = true;
      }
    });
  } catch (_) {
    /* non-tauri / no event bridge: fall back to the final render only */
  }

  if ($("btn-wl-check")) $("btn-wl-check").disabled = true;
  if ($("btn-wl-stop")) $("btn-wl-stop").disabled = false;
  if ($("wl-threads")) $("wl-threads").disabled = true;
  try {
    const report = await invoke("check_eligibility_wallets", {
      input: { slug, walletAddresses: wallets, concurrency: threads },
    });
    renderWlReport(report, wlCancelled ? "stopped" : "done");
    if (msg) {
      msg.textContent = "";
      msg.classList.remove("error");
    }
  } catch (e) {
    const err = String(e);
    if (wlLiveWallets.length) {
      renderWlReport(
        { slug, chainId: 0, wallets: wlLiveWallets },
        wlCancelled ? "stopped" : "error"
      );
    } else {
      wlRun.state = wlCancelled ? "stopped" : "error";
      paintWlExec();
      if (detail && !detail.textContent) detail.textContent = err;
    }
    if (msg) {
      msg.textContent = wlCancelled ? t("wl.stopped") : err;
      msg.classList.toggle("error", !wlCancelled);
    }
  } finally {
    clearInterval(timer);
    if (wlBatchUnlisten) {
      wlBatchUnlisten();
      wlBatchUnlisten = null;
    }
    if ($("btn-wl-check")) $("btn-wl-check").disabled = false;
    if ($("btn-wl-stop")) $("btn-wl-stop").disabled = true;
    if ($("wl-threads")) $("wl-threads").disabled = false;
  }
});

$("btn-test-auth")?.addEventListener("click", async () => {
  $("auth-out").textContent = "Auth…";
  $("btn-test-auth").disabled = true;
  try {
    const rows = await invoke("test_auth", { allWallets: $("auth-all").checked });
    $("auth-out").textContent = rows
      .map((r) =>
        r.ok
          ? `OK ${r.address} ${r.latencyMs}ms chain=${r.chainId} proxy=${r.proxy} token=${r.tokenMasked || ""}`
          : `FAIL ${r.address} ${r.latencyMs}ms — ${r.error || ""}`
      )
      .join("\n");
  } catch (e) {
    $("auth-out").textContent = String(e);
  } finally {
    $("btn-test-auth").disabled = false;
  }
});

function rawSelectedChain() {
  return ($("raw-chain")?.value || "").trim();
}

/** @type {Map<string, {eth:string, ok:boolean}>} */
let rawBalanceMap = new Map();
/** @type {object|null} */
let rawLastProbe = null;
let rawProbeTimer = null;
/** @type {Map<string, {status:string, tx?:string, error?:string}>} */
let rawResultMap = new Map();
let rawResultChain = null;
let rawLocalRun = false;

const RAW_RECENT_KEY = "rawRecentContracts";

function loadRawRecent() {
  try {
    const a = JSON.parse(localStorage.getItem(RAW_RECENT_KEY) || "[]");
    return Array.isArray(a) ? a : [];
  } catch {
    return [];
  }
}

function pushRawRecent(entry) {
  try {
    const list = loadRawRecent().filter(
      (x) =>
        String(x.contract || "").toLowerCase() !==
        String(entry.contract || "").toLowerCase()
    );
    list.unshift({
      contract: entry.contract,
      chain: entry.chain,
      preset: entry.preset === "mintBayPublic" ? "simpleMintUint" : entry.preset || "simpleMintUint",
      qty: entry.qty || 1,
      at: Date.now(),
    });
    localStorage.setItem(RAW_RECENT_KEY, JSON.stringify(list.slice(0, 8)));
  } catch (_) {}
}

function applyRawTemplate(tpl) {
  if (!tpl) return;
  if (tpl.chain && $("raw-chain")) {
    $("raw-chain").value = tpl.chain;
    clearRawAutoOnChainChange();
  }
  if (tpl.preset) setRawPreset(tpl.preset);
  if (tpl.qty != null && $("raw-qty")) $("raw-qty").value = tpl.qty;
  if (tpl.contract != null && $("raw-contract")) {
    $("raw-contract").value = tpl.contract;
  }
  // Drop presets carry the whole form; "Last" recent-contract entries carry
  // only the four fields above, so every extra field stays opt-in via != null.
  if (tpl.valueEth != null && $("raw-value")) $("raw-value").value = tpl.valueEth;
  if (tpl.atTime != null) {
    const ts = String(tpl.atTime).trim();
    if ($("raw-at-ts")) $("raw-at-ts").value = ts;
    if ($("raw-at")) $("raw-at").value = ts;
    syncRawAtPreview();
  }
  if (tpl.timeoutMin != null && $("raw-timeout-min")) {
    $("raw-timeout-min").value = String(tpl.timeoutMin);
    syncRawTimeoutHidden();
  }
  if (tpl.prio != null && $("raw-prio")) $("raw-prio").value = tpl.prio;
  if (tpl.maxFee != null && $("raw-max-fee")) $("raw-max-fee").value = tpl.maxFee;
  if (tpl.gasLimit != null && $("raw-gas-limit")) $("raw-gas-limit").value = tpl.gasLimit;
  if (tpl.gasMult != null && $("raw-gas-mult")) $("raw-gas-mult").value = tpl.gasMult;
  // setRawPreset() already forced mint(uint256) for Simple — only a Custom
  // preset's own signature may override it.
  if (tpl.fn && $("raw-fn")) $("raw-fn").value = tpl.fn;
  if (tpl.params != null && $("raw-params")) $("raw-params").value = tpl.params;
  if (tpl.feeRefreshL2 != null && $("raw-fee-refresh-l2")) {
    $("raw-fee-refresh-l2").checked = !!tpl.feeRefreshL2;
  }
  if (tpl.openCheck != null && $("raw-open-check")) {
    $("raw-open-check").value = tpl.openCheck;
  }
  if (tpl.openPollMs != null && $("raw-open-poll-ms")) {
    $("raw-open-poll-ms").value = String(tpl.openPollMs);
  }
  invalidateRawAuto();
  scheduleRawProbe();
  if (tpl.proofsUrl) {
    loadRawProofsFromUrl(tpl.proofsUrl);
  } else if (tpl.proofs) {
    applyRawProofs(tpl.proofs, tpl.stageId, tpl.qty);
  }
}

// —— Drop presets ——————————————————————————————————————————————
// A drop = one saved Raw Mint form. Built-ins ship with the app; anything the
// user saves lives in localStorage, so adding a drop never needs a rebuild.
const RAW_DROPS_KEY = "rawDrops";

/** Drop presets shipped with the app. Users save their own to localStorage. */
const BUILTIN_DROPS = [];

function loadUserDrops() {
  try {
    const a = JSON.parse(localStorage.getItem(RAW_DROPS_KEY) || "[]");
    return Array.isArray(a) ? a.filter((d) => d && d.id) : [];
  } catch {
    return [];
  }
}

function saveUserDrops(list) {
  try {
    localStorage.setItem(RAW_DROPS_KEY, JSON.stringify(list));
  } catch (_) {}
}

function dropIdFromName(name) {
  return String(name).trim().toLowerCase().replace(/\s+/g, "-");
}

function dropNameKey(name) {
  return String(name || "").trim().toLowerCase();
}

/** Built-ins first, then user drops; a user drop reusing an id replaces it. */
function allDrops() {
  const user = loadUserDrops();
  const builtinNames = new Set(BUILTIN_DROPS.map((d) => dropNameKey(d.name)));
  // A Save under a built-in *name* used to mint a different id and the same
  // label appeared twice. Drop those copies — they are stale duplicates.
  const kept = user.filter(
    (d) => !builtinNames.has(dropNameKey(d.name)) || BUILTIN_DROPS.some((b) => b.id === d.id)
  );
  if (kept.length !== user.length) saveUserDrops(kept);
  const overridden = new Set(kept.map((d) => d.id));
  return [...BUILTIN_DROPS.filter((d) => !overridden.has(d.id)), ...kept];
}

function rawFormAsDrop(id, name) {
  return {
    id,
    name,
    chain: rawSelectedChain(),
    contract: ($("raw-contract")?.value || "").trim(),
    preset: rawPreset(),
    qty: parseInt($("raw-qty")?.value || "1", 10) || 1,
    valueEth: $("raw-value")?.value || "0",
    atTime: ($("raw-at-ts")?.value || "").trim(),
    timeoutMin: $("raw-timeout-min")?.value || "30",
    prio: $("raw-prio")?.value || "",
    maxFee: $("raw-max-fee")?.value || "",
    gasLimit: $("raw-gas-limit")?.value || "",
    gasMult: $("raw-gas-mult")?.value || "",
    fn: $("raw-fn")?.value || "",
    params: $("raw-params")?.value || "",
    feeRefreshL2: !!$("raw-fee-refresh-l2")?.checked,
    openCheck: $("raw-open-check")?.value || "",
    openPollMs: ($("raw-open-poll-ms")?.value || "").trim() || "50",
  };
}

function renderRawDropSelect(selectedId) {
  const sel = $("raw-drop-select");
  if (!sel) return;
  const keep = selectedId != null ? selectedId : sel.value;
  const drops = allDrops();
  sel.innerHTML = "";
  const head = document.createElement("option");
  head.value = "";
  head.textContent = t("raw.dropPick") || "— drop preset —";
  // Language switching re-runs applyI18n() in place, without a reload.
  head.setAttribute("data-i18n", "raw.dropPick");
  sel.appendChild(head);
  for (const d of drops) {
    const o = document.createElement("option");
    o.value = d.id;
    o.textContent = d.name || d.id;
    sel.appendChild(o);
  }
  if (keep && drops.some((d) => d.id === keep)) sel.value = keep;
}

function clearRawResults() {
  rawResultMap = new Map();
  rawResultChain = null;
  const wrap = $("raw-results-wrap");
  const body = $("raw-results-body");
  const sum = $("raw-results-summary");
  if (body) body.innerHTML = "";
  if (sum) sum.textContent = "";
  if (wrap) wrap.classList.add("hidden");
}

function upsertRawResult(address, patch) {
  const k = addrKey(address);
  const prev = rawResultMap.get(k) || { status: "WAIT" };
  rawResultMap.set(k, { ...prev, ...patch });
  renderRawResults();
}

function renderRawResults() {
  const wrap = $("raw-results-wrap");
  const body = $("raw-results-body");
  const sum = $("raw-results-summary");
  if (!body || !wrap) return;
  if (!rawResultMap.size) {
    wrap.classList.add("hidden");
    return;
  }
  wrap.classList.remove("hidden");
  const chain = rawResultChain || rawSelectedChain();
  const rows = [...rawResultMap.entries()];
  let ok = 0,
    fail = 0,
    sent = 0;
  body.innerHTML = "";
  for (const [addr, r] of rows) {
    const st = String(r.status || "").toUpperCase();
    if (st.includes("CONFIRM") || st.includes("DRY")) ok++;
    else if (st.includes("FAIL") || st.includes("REVERT")) fail++;
    else if (st.includes("SENT")) sent++;
    const tr = document.createElement("tr");
    let stClass = "raw-st-wait";
    if (st.includes("CONFIRM") || st.includes("DRY")) stClass = "raw-st-ok";
    else if (st.includes("FAIL") || st.includes("REVERT")) stClass = "raw-st-fail";
    else if (st.includes("SENT")) stClass = "raw-st-sent";
    let txCell = "—";
    if (r.tx) {
      const url = explorerTxUrlLocal(chain, r.tx);
      txCell = `<a href="${escapeHtml(url)}" target="_blank" rel="noreferrer">${escapeHtml(shortAddr(r.tx))}</a>`;
    }
    tr.innerHTML = `<td title="${escapeHtml(addr)}">${escapeHtml(shortAddr(addr))}</td>
      <td class="${stClass}">${escapeHtml(r.status || "—")}${r.error ? ` <span class="muted" title="${escapeHtml(r.error)}">!</span>` : ""}</td>
      <td>${txCell}</td>`;
    body.appendChild(tr);
  }
  if (sum) sum.textContent = `ok ${ok} · sent ${sent} · fail ${fail} · ${rows.length}`;
}

function seedRawResultsFromWallets(wallets) {
  clearRawResults();
  for (const a of wallets) {
    upsertRawResult(a, { status: "WAIT" });
  }
}

function applySweepRowsToResults(rows) {
  if (!rows || !rows.length) return;
  for (const r of rows) {
    upsertRawResult(r.address, {
      status: r.status || "—",
      tx: r.txHash || r.tx_hash || null,
      error: r.error || null,
    });
  }
}

async function runRawProbe() {
  const chain = rawSelectedChain();
  const contract = ($("raw-contract")?.value || "").trim();
  const qty = Math.max(1, parseInt($("raw-qty")?.value || "1", 10) || 1);
  const preset = rawPreset();
  if (!chain || !contract || contract.length < 10) {
    rawLastProbe = null;
    return null;
  }
  setRawStatus(t("raw.probing") || "Probing…", "is-run");
  try {
    const row = await invoke("probe_raw", {
      input: { chain, contract, quantity: qty, preset },
    });
    rawLastProbe = row;
    const meta = $("raw-probe-meta");
    if (meta) {
      if (row.ok && (row.valueEth || row.totalMinted != null)) {
        const bits = [];
        if (row.phaseType) bits.push(row.phaseType);
        if (row.valueEth) bits.push(`~${row.valueEth} ETH`);
        if (row.totalMinted != null && row.maxSupply)
          bits.push(`${row.totalMinted}/${row.maxSupply}`);
        if (row.collectorFeeEth) bits.push(`fee ${row.collectorFeeEth}`);
        meta.textContent = bits.join(" · ");
      } else {
        meta.textContent = row.error || "";
      }
    }
    if (row.ok) {
      setRawStatus(row.summary || "OK", row.open ? "is-fire" : "is-wait");
      // probe may return MintBay value if contract supports getMintStatus — only hint
    } else {
      setRawStatus(row.summary || row.error || "Probe failed", "is-error");
    }
    return row;
  } catch (e) {
    rawLastProbe = null;
    setRawStatus(String(e), "is-error");
    return null;
  }
}

function scheduleRawProbe() {
  if (rawProbeTimer) clearTimeout(rawProbeTimer);
  rawProbeTimer = setTimeout(() => {
    runRawProbe();
  }, 450);
}

async function filterRawWalletsByBalance(wallets) {
  const chain = rawSelectedChain();
  if (!chain || !wallets.length) return wallets;
  try {
    setRawStatus(t("raw.balChecking") || "Checking balances…", "is-run");
    const rows = await invoke("wallet_balances", {
      input: { walletAddresses: wallets, chain },
    });
    rawBalanceMap = new Map(
      rows.map((r) => [
        addrKey(r.address),
        { eth: r.balanceEth ?? null, ok: !!r.ok, err: r.error || null },
      ])
    );
    // The rows read `rawBalanceMap` as they paint, so a repaint is the update.
    rawPicker.render();
    const funded = new Set(rows.filter((r) => r.ok).map((r) => addrKey(r.address)));
    const okN = funded.size;
    setRawStatus(
      (t("raw.balDone") || "Funded: {ok}/{n}")
        .replace("{ok}", String(okN))
        .replace("{n}", String(rows.length)),
      okN ? "is-fire" : "is-error"
    );
    // Uncheck empty wallets — but not the ones whose balance simply couldn't
    // be read, which are unknown rather than known-empty.
    const unreadable = new Set(
      rows.filter((r) => !r.ok && r.error).map((r) => addrKey(r.address))
    );
    rawPicker.setSelected(
      rawPicker.selected().filter((a) => {
        const k = addrKey(a);
        return funded.has(k) || unreadable.has(k);
      })
    );
    const selected = selectedRawWallets();
    return selected;
  } catch (e) {
    appendRawLog("Balance filter: " + e);
    return wallets;
  }
}

/**
 * Raw sniper wallets. Spends, so on a large vault it opens with nothing ticked
 * — the balance check below is the intended way to pick, not "all of them".
 */
const rawPicker = createWalletPicker({
  boxId: "raw-wallet-list",
  allCbId: "raw-wallets-all",
  spends: true,
  extra: (w) => {
    const bal = rawBalanceMap.get(addrKey(w.address));
    if (!bal) return "";
    // `eth` is null when the node could not be read — not "0 ETH".
    const txt = bal.eth != null ? `${bal.eth} ETH` : "?";
    const title = bal.eth != null ? "" : bal.err || "balance unavailable";
    return ` <span class="raw-bal ${bal.ok ? "ok" : "low"}" title="${escapeHtml(title)}">${escapeHtml(txt)}</span>`;
  },
  onChange: () => updateRawWalletSummary(),
});

async function loadRawWallets() {
  const box = $("raw-wallet-list");
  if (!box) return;
  try {
    const list = await invoke("list_wallets");
    rawPicker.setWallets(list || []);
    // Proofs may already be loaded: the drop preset fetches them while the
    // vault list is still in flight. Re-apply the "only wallets that have a
    // proof" selection, or the picker keeps its own default and the run is
    // blocked by the missing-proof guard.
    selectRawWalletsWithProofs();
  } catch (e) {
    box.textContent = String(e);
  }
}

function selectedRawWallets() {
  return rawPicker.selected();
}

$("raw-wallets-all")?.addEventListener("change", (e) => {
  rawPicker.selectAll(!!e.target.checked);
});

/** Parse ABI arg types from `name(type1,type2)` (no nested tuples depth tracking beyond parens). */
function rawFnArgTypes(sig) {
  const s = String(sig || "").trim();
  const open = s.indexOf("(");
  const close = s.lastIndexOf(")");
  if (open < 0 || close <= open) return null;
  const inner = s.slice(open + 1, close).trim();
  if (!inner) return [];
  const types = [];
  let depth = 0;
  let cur = "";
  for (const ch of inner) {
    if (ch === "(") {
      depth++;
      cur += ch;
    } else if (ch === ")") {
      depth--;
      cur += ch;
    } else if (ch === "," && depth === 0) {
      if (cur.trim()) types.push(cur.trim());
      cur = "";
    } else {
      cur += ch;
    }
  }
  if (cur.trim()) types.push(cur.trim());
  return types;
}

/** Split a params *value* string on top-level commas, respecting () and []
 *  nesting. Mirrors the Rust `split_top_level` (abi.rs) so tuple/array values
 *  stay intact � e.g. the Thirdweb AllowlistProof `(bytes32[],uint256,uint256,address)`
 *  must reach the encoder as ONE param, not be shattered into four. */
function splitTopLevelParams(str) {
  const s = String(str == null ? "" : str);
  const out = [];
  let depth = 0;
  let cur = "";
  for (const ch of s) {
    if (ch === "(" || ch === "[") {
      depth++;
      cur += ch;
    } else if (ch === ")" || ch === "]") {
      depth--;
      cur += ch;
    } else if (ch === "," && depth === 0) {
      const t = cur.trim();
      if (t) out.push(t);
      cur = "";
    } else {
      cur += ch;
    }
  }
  const last = cur.trim();
  if (last) out.push(last);
  return out;
}

function updateRawFnHint() {
  const hint = $("raw-fn-hint");
  const paramsEl = $("raw-params");
  if (!hint) return;
  const types = rawFnArgTypes($("raw-fn")?.value);
  if (types === null) {
    hint.textContent = "";
    return;
  }
  if (types.length === 0) {
    hint.textContent =
      t("raw.fnHint0") ||
      "This function has 0 args → leave Params empty (do not put quantity here).";
    if (paramsEl) paramsEl.placeholder = t("raw.paramsEmpty") || "leave empty";
  } else {
    hint.textContent =
      (t("raw.fnHintN") || "Expected {n} param(s): {types}")
        .replace("{n}", String(types.length))
        .replace("{types}", types.join(", "));
    if (paramsEl) paramsEl.placeholder = types.join(", ");
  }
}

// ── Raw Mint auto-detect ──
const SEADROP_ADDRESS = "0x00005ea00ac477b1030ce78506496e8c2de24bf5";
let rawAutoRequest = null;
let rawAutoApplied = null;

function rawAutoSource() {
  return {
    chain: rawSelectedChain(),
    url: $("raw-auto-url").value.trim(),
    contract: $("raw-contract").value.trim(),
    quantity: Math.max(1, parseInt($("raw-qty").value || "1", 10) || 1),
  };
}

function isCurrentRawAuto(request) {
  if (rawAutoRequest !== request) return false;
  const { chain, url, contract, quantity } = rawAutoSource();
  const source = request.source;
  return chain === source.chain && url === source.url &&
    contract === source.contract && quantity === source.quantity;
}

function clearRawAuto() {
  rawAutoRequest = null;
  $("raw-auto-result").textContent = "";
  $("btn-raw-auto").disabled = false;
}

function invalidateRawAuto() {
  if (rawAutoRequest && !isCurrentRawAuto(rawAutoRequest)) clearRawAuto();
}

function clearRawAutoOnChainChange() {
  invalidateRawAuto();
  if (!rawAutoApplied || rawAutoApplied.chain === rawSelectedChain()) return;
  rawAutoApplied = null;
  for (const id of ["raw-contract", "raw-fn-select", "raw-fn", "raw-params", "raw-value",
    "raw-at-ts", "raw-at", "raw-proofs-file"]) {
    $(id).value = "";
  }
  rawWalletParams = null;
  $("raw-proofs-status").textContent = "";
  updateRawFnHint();
  syncRawAtPreview();
  updateRawWalletSummary();
  setRawStatus("", null);
}

function rawAutoRunIsCurrent(applied) {
  return !applied || (applied === rawAutoApplied && applied.chain === rawSelectedChain());
}

function rawAutoStageLine(s) {
  const parts = [`${s.name} · ${t("raw.auto." + s.status)}`];
  if (s.priceEth != null) parts.push(`${s.priceEth} ETH`);
  if (s.currency) parts.push(`ERC-20 ${s.currency}`);
  if (s.startTime) parts.push(`${t("raw.auto.from")} ${new Date(s.startTime * 1000).toLocaleString()}`);
  if (s.endTime) parts.push(`${t("raw.auto.until")} ${new Date(s.endTime * 1000).toLocaleString()}`);
  if (s.perWalletLimit) parts.push(`${t("raw.auto.limit")} ${s.perWalletLimit}`);
  if (s.allowlist) parts.push(t("raw.auto.allowlist"));
  return parts.join(" · ");
}

function renderRawAuto(request, report) {
  const box = $("raw-auto-result");
  box.textContent = "";
  const line = (text, cls) => {
    const p = document.createElement("p");
    p.className = cls || "muted small";
    p.textContent = text;
    box.appendChild(p);
    return p;
  };
  line(`${report.kind} · ${report.contract}`);
  for (const s of report.stages) {
    line(rawAutoStageLine(s), "small");
    if (s.note) line(s.note);
    if (!s.plan) continue;
    line(
      `${s.plan.function} · ${t("raw.auto.total")} ${s.plan.valueEth} ETH (×${s.plan.quantity}) · ${t("raw.auto.check")}: ${s.plan.check}`
    );
    if (s.status === "ended") continue;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "ghost-btn";
    btn.textContent = `${t("raw.auto.use")}: ${s.name}`;
    btn.addEventListener("click", () => applyRawAuto(request, report, s));
    box.appendChild(btn);
  }
  if (report.otherFunctions.length) {
    line(`${t("raw.auto.otherFns")}: ${report.otherFunctions.join(", ")}`);
  }
  if (report.otherContracts.length) {
    line(`${t("raw.auto.otherContracts")}: ${report.otherContracts.join(", ")}`);
  }
  for (const w of report.warnings) line(w);
}

function applyRawAuto(request, report, stage) {
  if (!isCurrentRawAuto(request)) {
    invalidateRawAuto();
    return;
  }
  const plan = stage.plan;
  setRawPreset("custom");
  $("raw-contract").value = plan.target;
  $("raw-fn-select").value = "";
  $("raw-fn").value = plan.function;
  $("raw-params").value = plan.params.join(", ");
  $("raw-value").value = plan.valueEth;
  $("raw-at-ts").value = stage.status === "upcoming" && stage.startTime ? String(stage.startTime) : "";
  request.source.contract = $("raw-contract").value.trim();
  rawAutoApplied = { chain: request.source.chain, url: request.source.url, nft: report.contract };
  // Proofs left over from another drop would override the detected params.
  rawWalletParams = null;
  $("raw-proofs-file").value = "";
  $("raw-proofs-status").textContent = "";
  const thirdweb = report.kind.startsWith("thirdweb");
  if (thirdweb) $("raw-dry").checked = true;
  updateRawFnHint();
  syncRawAtPreview();
  updateRawWalletSummary();
  setRawStatus(t(thirdweb ? "raw.auto.appliedDry" : "raw.auto.applied"), "");
}

$("btn-raw-auto").addEventListener("click", async () => {
  clearRawAutoOnChainChange();
  const box = $("raw-auto-result");
  const source = rawAutoSource();
  const { chain, url, quantity } = source;
  let contract = source.contract;
  // After "use" the field holds SeaDrop, not the collection.
  if (contract.toLowerCase() === SEADROP_ADDRESS) {
    contract = rawAutoApplied?.url === url ? rawAutoApplied.nft : "";
  }
  clearRawAuto();
  if (!chain) {
    box.textContent = t("raw.needChain") || "Select network first";
    return;
  }
  if (!contract && !url) {
    box.textContent = t("raw.auto.need");
    return;
  }
  const request = { source };
  rawAutoRequest = request;
  box.textContent = t("raw.auto.busy");
  $("btn-raw-auto").disabled = true;
  try {
    const report = await invoke("detect_raw_mint", { chain, contract, url, quantity });
    if (isCurrentRawAuto(request)) renderRawAuto(request, report);
  } catch (e) {
    if (isCurrentRawAuto(request)) box.textContent = String(e);
  } finally {
    if (rawAutoRequest === request) {
      if (isCurrentRawAuto(request)) $("btn-raw-auto").disabled = false;
      else clearRawAuto();
    }
  }
});

for (const id of ["raw-contract", "raw-auto-url", "raw-qty"]) {
  $(id).addEventListener("input", invalidateRawAuto);
  $(id).addEventListener("change", invalidateRawAuto);
}

$("btn-raw-discover").addEventListener("click", async () => {
  const chain = rawSelectedChain();
  const contract = $("raw-contract").value.trim();
  if (!chain) {
    $("raw-out").textContent = t("raw.needChain") || "Select network first";
    return;
  }
  if (!contract) {
    $("raw-out").textContent = "Contract required";
    return;
  }
  $("raw-out").textContent = "Scanning…";
  $("btn-raw-discover").disabled = true;
  try {
    const fns = await invoke("discover_raw_functions", { contract, chain });
    const sel = $("raw-fn-select");
    sel.innerHTML = '<option value="">— select —</option>';
    for (const f of fns) {
      const opt = document.createElement("option");
      opt.value = f.signature;
      opt.textContent = f.signature + " (" + f.source + ")";
      sel.appendChild(opt);
    }
    if (fns.length) {
      $("raw-fn").value = fns[0].signature;
      sel.value = fns[0].signature;
    }
    updateRawFnHint();
    const mintish = fns.filter((f) =>
      /mint|claim|purchase|buy|public|allowlist|whitelist/i.test(f.signature)
    ).length;
    $("raw-out").textContent = fns.length
      ? `Found ${fns.length} function(s)${
          mintish ? ` · ${mintish} mint-like first` : ""
        }${fns[0]?.source ? ` · e.g. ${fns[0].source}` : ""}`
      : "No functions discovered — paste signature manually";
  } catch (e) {
    $("raw-out").textContent = String(e);
  } finally {
    $("btn-raw-discover").disabled = false;
  }
});

$("raw-fn-select").addEventListener("change", () => {
  if ($("raw-fn-select").value) $("raw-fn").value = $("raw-fn-select").value;
  updateRawFnHint();
});
$("raw-fn")?.addEventListener("input", updateRawFnHint);
$("raw-fn")?.addEventListener("change", updateRawFnHint);

function rawPreset() {
  let p = ($("raw-preset")?.value || "simpleMintUint").trim();
  // MintBay tab removed — map legacy saves
  if (p === "mintBayPublic" || p === "mintbay" || p === "mintBay") {
    p = "simpleMintUint";
    if ($("raw-preset")) $("raw-preset").value = p;
  }
  return p;
}

function setRawStatus(text, kind) {
  const el = $("raw-status");
  const card = $("raw-probe-card");
  const pill = $("raw-status-pill");
  if (el) el.textContent = text || "";
  if (card) {
    card.classList.remove("is-wait", "is-fire", "is-error", "is-run");
    if (kind) card.classList.add(kind);
  }
  if (pill) {
    pill.className = "status-pill";
    const map = {
      "is-wait": ["pill-wait", "WAIT"],
      "is-fire": ["pill-open", "OPEN"],
      "is-error": ["pill-err", "ERR"],
      "is-run": ["pill-live", "LIVE"],
    };
    const m = kind && map[kind];
    if (m) {
      pill.classList.add(m[0]);
      pill.textContent = m[1];
    } else {
      pill.classList.add("pill-idle");
      pill.textContent = "IDLE";
    }
  }
}

function setRawNavLive(on) {
  const nav = $("nav-raw");
  if (nav) nav.classList.toggle("is-live", !!on);
}

/** @type {Record<string, string[]> | null} lowercase 0x → full params */
let rawWalletParams = null;

function formatProofArray(proof) {
  if (!Array.isArray(proof)) return "[]";
  return `[${proof.map((h) => String(h).trim()).filter(Boolean).join(",")}]`;
}

function applyRawProofs(proofs, stageId, qty) {
  const fromParams = splitTopLevelParams($("raw-params")?.value || "");
  const stage = String(stageId ?? fromParams[0] ?? "2");
  const q = String(qty ?? fromParams[1] ?? "1");
  const map = {};
  let n = 0;
  if (proofs && typeof proofs === "object") {
    for (const [addr, proof] of Object.entries(proofs)) {
      const k = String(addr).trim().toLowerCase();
      if (!k.startsWith("0x") || k.length < 10) continue;
      map[k] = [stage, q, formatProofArray(proof)];
      n += 1;
    }
  }
  rawWalletParams = n ? map : null;
  const st = $("raw-proofs-status");
  if (st) {
    st.textContent = n
      ? (t("raw.proofsLoaded") || "{n} proofs loaded — no file needed").replace("{n}", String(n))
      : t("raw.proofsNone") || "no proofs";
    st.classList.toggle("ok", n > 0);
  }
  const fileLab = document.querySelector("#raw-proofs-row .file-lab");
  if (fileLab) fileLab.classList.toggle("hidden", n > 0);
  selectRawWalletsWithProofs();
  updateRawWalletSummary();
  return n;
}

/**
 * Tick exactly the loaded wallets that carry a proof, and nothing else.
 *
 * A wallet without a proof reverts on chain, and `rawWalletParamsFor` refuses
 * to send at all while one is selected — so leaving them ticked means picking
 * the right 43 out of a 1700-wallet vault by hand, minutes before the phase.
 * No-op until proofs are loaded: the operator's own selection is not touched.
 */
function selectRawWalletsWithProofs() {
  if (!rawWalletParams) return;
  rawPicker.setSelected(
    rawPicker
      .all()
      .filter((a) => rawWalletParams[String(a).toLowerCase()])
  );
}

function ingestRawProofsJson(obj, src) {
  if (!obj || typeof obj !== "object") throw new Error("proofs JSON is not an object");
  const proofs = obj.proofs && typeof obj.proofs === "object" ? obj.proofs : obj;
  const stageId = obj.stageId ?? obj.stage ?? 2;
  const qty = obj.quantity ?? obj.qty ?? 1;
  const n = applyRawProofs(proofs, stageId, qty);
  if ($("raw-params") && (!$("raw-params").value || $("raw-params").value.includes("{proof}"))) {
    $("raw-params").value = `${stageId}, ${qty}, {proof}`;
  }
  appendRawLog(`Proofs ${src || ""}: ${n} wallet(s)`.trim());
  return n;
}

async function loadRawProofsFromUrl(url) {
  try {
    const r = await fetch(url, { cache: "no-store" });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    const obj = await r.json();
    ingestRawProofsJson(obj, url);
  } catch (e) {
    rawWalletParams = null;
    const st = $("raw-proofs-status");
    if (st) st.textContent = String(e);
    appendRawLog("Proofs load failed: " + e);
    setRawStatus("Proofs JSON: " + e, "is-error");
  }
}

function updateRawWalletSummary() {
  const n = selectedRawWallets().length;
  const el = $("raw-wallet-summary");
  if (!el) return;
  let txt = (t("raw.walletsN") || "{n} wallet(s)").replace("{n}", String(n));
  if (rawWalletParams) {
    const have = selectedRawWallets().filter((a) => rawWalletParams[String(a).toLowerCase()]).length;
    txt += ` · ${have}/${Object.keys(rawWalletParams).length} proofs`;
  }
  el.textContent = txt;
}

/** Build the walletParams map for invoke, or {error} if proofs are required but missing. */
function rawWalletParamsFor(wallets, params) {
  const needsProof = (params || []).some((p) => String(p).trim() === "{proof}");
  if (!needsProof && !rawWalletParams) return null;
  if (needsProof && !rawWalletParams) {
    return { error: t("raw.needProofs") || "Load Proofs JSON — {proof} in params" };
  }
  const out = {};
  const missing = [];
  for (const w of wallets) {
    const row = rawWalletParams[String(w).toLowerCase()];
    if (!row) missing.push(w);
    else out[String(w).toLowerCase()] = row;
  }
  if (missing.length) {
    return {
      error: (t("raw.proofsMissing") || "No proof for {n} selected wallet(s)")
        .replace("{n}", String(missing.length)),
    };
  }
  return out;
}

$("raw-proofs-file")?.addEventListener("change", async (ev) => {
  const file = ev.target?.files?.[0];
  if (!file) return;
  try {
    const obj = JSON.parse(await file.text());
    ingestRawProofsJson(obj, file.name);
  } catch (e) {
    rawWalletParams = null;
    const st = $("raw-proofs-status");
    if (st) st.textContent = String(e);
    setRawStatus("Proofs JSON: " + e, "is-error");
  }
});

/** Fire time: unix seconds (preferred) for second-level precision. */
function rawAtTimeUnix() {
  const raw = ($("raw-at-ts")?.value || "").trim();
  if (!raw) return null;
  // allow plain integer or float string
  const n = Number(String(raw).replace(/[_\s,]/g, ""));
  if (!Number.isFinite(n) || n <= 0) return null;
  // ms → sec
  const sec = n > 1e12 ? Math.floor(n / 1000) : Math.floor(n);
  return String(sec);
}

function formatUnixLocal(sec) {
  if (sec == null || sec === "") return "";
  const n = Number(sec);
  if (!Number.isFinite(n) || n <= 0) return "";
  const d = new Date(n * 1000);
  if (Number.isNaN(d.getTime())) return "";
  try {
    return d.toLocaleString(undefined, {
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
      hour12: false,
    });
  } catch (_) {
    return d.toISOString();
  }
}

function syncRawAtPreview() {
  const prev = $("raw-at-preview");
  if (!prev) return;
  const ts = rawAtTimeUnix();
  if (!ts) {
    prev.textContent = t("raw.atEmpty") || "empty → fire immediately after pre-sign";
    prev.classList.add("is-empty");
    return;
  }
  prev.classList.remove("is-empty");
  const local = formatUnixLocal(ts);
  const now = Math.floor(Date.now() / 1000);
  const delta = Number(ts) - now;
  let rel = "";
  if (Number.isFinite(delta)) {
    if (delta > 0) {
      const m = Math.floor(delta / 60);
      const s = delta % 60;
      rel = m >= 60 ? `in ~${Math.floor(m / 60)}h ${m % 60}m` : m > 0 ? `in ${m}m ${s}s` : `in ${s}s`;
    } else {
      rel = `past ${Math.abs(delta)}s — fire ASAP`;
    }
  }
  prev.textContent = local ? `${local} · ${rel}` : rel;
}

/** @deprecated name kept for call sites — returns unix string */
function rawAtTimeFromLocal() {
  return rawAtTimeUnix();
}

/** ISO/unix → unix seconds string for #raw-at-ts */
function isoToUnixTs(isoOrUnix) {
  if (!isoOrUnix) return "";
  const s = String(isoOrUnix).trim();
  if (/^\d+$/.test(s)) {
    let n = Number(s);
    if (n > 1e12) n = Math.floor(n / 1000);
    return String(n);
  }
  const d = new Date(s);
  if (Number.isNaN(d.getTime())) return "";
  return String(Math.floor(d.getTime() / 1000));
}

/** ISO/unix → datetime-local value (legacy restore only) */
function isoToDatetimeLocal(isoOrUnix) {
  if (!isoOrUnix) return "";
  let d;
  if (/^\d+$/.test(String(isoOrUnix).trim())) {
    let n = Number(isoOrUnix);
    if (n > 1e12) n = Math.floor(n / 1000);
    d = new Date(n * 1000);
  } else {
    d = new Date(isoOrUnix);
  }
  if (Number.isNaN(d.getTime())) return "";
  const pad = (x) => String(x).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

function syncRawTimeoutHidden() {
  const minSel = $("raw-timeout-min");
  const hidden = $("raw-timeout");
  if (!minSel || !hidden) return;
  const m = parseInt(minSel.value, 10);
  // 0 = until Stop → very long window (7 days)
  if (!Number.isFinite(m) || m <= 0) {
    hidden.value = String(7 * 24 * 3600);
  } else {
    hidden.value = String(m * 60);
  }
}

function setRawPreset(preset) {
  let p = preset || "simpleMintUint";
  if (p === "mintBayPublic" || p === "mintbay" || p === "mintBay") p = "simpleMintUint";
  if ($("raw-preset")) $("raw-preset").value = p;
  document.querySelectorAll(".raw-mode-chip").forEach((btn) => {
    btn.classList.toggle("active", btn.dataset.preset === p);
  });
  updateRawPresetUi();
}

function updateRawPresetUi() {
  const p = rawPreset();
  const custom = $("raw-custom-call");
  const qtyWrap = $("raw-qty-wrap");
  const fixedWrap = $("raw-value-fixed-wrap");
  const valueLabel = $("raw-value-label");
  const valueMode = $("raw-value-mode");
  const modeHint = $("raw-mode-hint");
  const priceLab = $("raw-price-label");

  // Simple = mint(uint256) + qty; Custom = any function + params (top of Target)
  if (custom) custom.classList.toggle("hidden", p !== "custom");
  if (qtyWrap) qtyWrap.classList.toggle("hidden", p === "custom");

  if (valueMode) valueMode.value = "fixed";
  if (fixedWrap) fixedWrap.classList.remove("hidden");
  if (valueLabel) valueLabel.classList.add("hidden");

  if (p === "simpleMintUint") {
    if ($("raw-fn")) $("raw-fn").value = "mint(uint256)";
    if (modeHint) {
      modeHint.textContent =
        t("raw.modeHintSimple") || "mint(uint256) · qty from field · fixed ETH";
    }
    if (priceLab) priceLab.textContent = t("raw.pricePer") || "ETH / NFT";
  } else {
    if (modeHint) {
      modeHint.textContent =
        t("raw.modeHintCustom") || "any signature · params manual · value = total ETH";
    }
    if (priceLab) priceLab.textContent = t("raw.priceTotal") || "Total ETH";
  }

  syncRawTimeoutHidden();
  syncRawAtPreview();
  updateRawFnHint();
  updateRawWalletSummary();
}

document.querySelectorAll(".raw-mode-chip").forEach((btn) => {
  btn.addEventListener("click", () => setRawPreset(btn.dataset.preset));
});

$("raw-timeout-min")?.addEventListener("change", syncRawTimeoutHidden);
$("raw-at-ts")?.addEventListener("input", () => {
  const ts = rawAtTimeUnix();
  if ($("raw-at")) $("raw-at").value = ts || "";
  syncRawAtPreview();
});
$("raw-at-ts")?.addEventListener("change", () => {
  const ts = rawAtTimeUnix();
  if ($("raw-at")) $("raw-at").value = ts || "";
  syncRawAtPreview();
});

// The picker reports every selection change through its onChange, so the old
// MutationObserver over the row DOM is gone — with virtual rows it fired on
// scroll, not on selection.

function appendRawLog(line) {
  const el = $("raw-out");
  if (!el) return;
  const prev = el.textContent || "";
  const next = prev && !prev.endsWith("\n") ? prev + "\n" + line : prev + line;
  el.textContent = next;
  el.scrollTop = el.scrollHeight;
  // open log on activity
  const acc = $("raw-log-acc");
  if (acc && !acc.open) acc.open = true;
}

function rawPhaseStyle(phase) {
  if (phase === "wait") return "is-wait";
  if (phase === "fire" || phase === "done") return "is-fire";
  if (phase === "error") return "is-error";
  return "is-run";
}

function onRawMintEvent(ev) {
  const e = ev.payload || {};
  if (e.phase && e.phaseLabel) {
    appendRawLog(`[${e.phase}] ${e.phaseLabel}`);
    setRawStatus(e.phaseLabel, rawPhaseStyle(e.phase));
  }
  if (e.message) {
    appendRawLog(e.message);
    const m = String(e.message);
    if (m.startsWith("poll:") || m.includes("OPEN") || m.includes("Fan-out")) {
      setRawStatus(m.length > 120 ? m.slice(0, 120) + "…" : m, "is-wait");
    }
  }
  if (e.address) {
    appendRawLog(
      `  ${e.status || ""} ${e.address} ${e.detail || ""} ${e.txHash || ""} ${e.error || ""}`.trim()
    );
    const patch = {};
    if (e.status) patch.status = e.status;
    if (e.txHash) patch.tx = e.txHash;
    if (e.error) patch.error = e.error;
    upsertRawResult(e.address, patch);
  }
}

function startLocalRawRun(chain) {
  localMintVersion++;
  localMintRunId = null;
  rawLocalRun = true;
  rawResultChain = chain;
}

function finishLocalRawRun() {
  localMintVersion++;
  rawLocalRun = false;
  if (localMintRunId != null) renderedMintRunId = localMintRunId;
}

/** ETH decimal string → wei (BigInt). Throws on malformed input. */
function ethStrToWei(s) {
  const t = String(s ?? "").trim().replace(",", ".");
  if (!t || !/^\d*\.?\d*$/.test(t)) throw new Error("invalid amount");
  const [i, f = ""] = t.split(".");
  return BigInt(i || "0") * 10n ** 18n + BigInt(((f + "0".repeat(18)).slice(0, 18)) || "0");
}

/** wei (BigInt) → ETH decimal string, no trailing zeros. */
function weiToEthStr(w) {
  const s = w.toString().padStart(19, "0");
  const out = (s.slice(0, -18) + "." + s.slice(-18)).replace(/0+$/, "").replace(/\.$/, "");
  return out || "0";
}

function rawEffectiveValueEth() {
  const p = rawPreset();
  // Exact integer (wei) math — never floats. A wei value cannot be represented
  // in an f64, so parseFloat + toFixed(8) silently rounded the price (and
  // zeroed anything below 1e-8 ETH), producing a msg.value the contract's
  // `require(msg.value == price * qty)` rejects.
  let wei;
  try {
    wei = ethStrToWei($("raw-value")?.value || "0");
  } catch (_) {
    return "0";
  }
  if (wei <= 0n) return "0";
  // Simple: field is ETH per NFT → total = per × qty
  // Custom: field is total ETH sent with the call
  if (p === "custom") return weiToEthStr(wei);
  const qty = BigInt(Math.max(1, parseInt($("raw-qty")?.value || "1", 10) || 1));
  return weiToEthStr(wei * qty);
}

/** Gas fields from Raw UI (empty / auto → omit, use Settings). */
/** Open-flag poll interval. Empty / auto → 50ms; clamped to 50..=60000. */
function rawOpenPollMs() {
  const raw = ($("raw-open-poll-ms")?.value || "").trim();
  if (!raw || /^auto$/i.test(raw)) return 50;
  const n = parseInt(raw.replace(/[_\s,]/g, ""), 10);
  if (!Number.isFinite(n) || n <= 0) return 50;
  return Math.min(60_000, Math.max(50, n));
}

function rawGasInput() {
  const prio = ($("raw-prio")?.value || "").trim();
  const maxFee = ($("raw-max-fee")?.value || "").trim();
  const mult = ($("raw-gas-mult")?.value || "").trim();
  const limRaw = ($("raw-gas-limit")?.value || "").trim();
  let gasLimit = null;
  if (limRaw && !/^auto$/i.test(limRaw)) {
    const n = parseInt(limRaw.replace(/[_\s,]/g, ""), 10);
    if (Number.isFinite(n) && n >= 21000) gasLimit = n;
  }
  return {
    priorityFeeGwei: prio && !/^auto$/i.test(prio) ? prio : null,
    maxFeeGwei: maxFee && !/^auto$/i.test(maxFee) ? maxFee : null,
    gasMultiplier: mult && !/^auto$/i.test(mult) ? mult : null,
    gasLimit,
  };
}

$("btn-raw-mint")?.addEventListener("click", async () => {
  // Claim the button before ANY await. The disable used to happen only after
  // the LIVE-confirm round-trip, so two fast clicks could fire two `raw_mint`
  // calls with the same wallet set — duplicate live transactions.
  const btn = $("btn-raw-mint");
  if (btn.disabled) return;
  btn.disabled = true;
  try {
    await runRawMintOnce();
  } finally {
    btn.disabled = false;
  }
});

async function runRawMintOnce() {
  clearRawAutoOnChainChange();
  const applied = rawAutoApplied;
  const chain = rawSelectedChain();
  const contract = $("raw-contract").value.trim();
  const preset = rawPreset();
  let fn = ($("raw-fn")?.value || "").trim();
  if (preset === "simpleMintUint") {
    fn = "mint(uint256)";
  }
  const dry = $("raw-dry")?.checked;
  const wallets = selectedRawWallets();
  if (!chain || !contract || !fn) {
    setRawStatus(t("raw.needContractFn") || "Network + contract required", "is-error");
    return;
  }
  if (!wallets.length) {
    setRawStatus(t("raw.needWallets") || "Select wallets", "is-error");
    return;
  }
  const types = rawFnArgTypes(fn);
  let params = splitTopLevelParams($("raw-params")?.value || "");
  if (preset === "simpleMintUint" || (fn.replace(/\s/g, "") === "mint(uint256)" && !params.length)) {
    params = [String(Math.max(1, parseInt($("raw-qty")?.value || "1", 10) || 1))];
  }
  const walletParams = rawWalletParamsFor(wallets, params);
  if (walletParams && walletParams.error) {
    setRawStatus(walletParams.error, "is-error");
    return;
  }
  if (types && types.length !== params.length) {
    setRawStatus(
      (t("raw.paramMismatch") || "Params mismatch")
        .replace("{fn}", fn)
        .replace("{exp}", String(types.length))
        .replace("{got}", String(params.length)),
      "is-error"
    );
    return;
  }
  const useFlashbots = !!$("raw-flashbots")?.checked;
  if (useFlashbots && chain !== "ethereum" && chain !== "mainnet" && chain !== "eth") {
    setRawStatus(t("raw.fbEthOnly") || "Flashbots: Ethereum only", "is-error");
    return;
  }
  const valueEth = rawEffectiveValueEth();
  const gas = rawGasInput();
  const liveGate = await ensureLiveConfirm({
    dryRun: !!dry,
    title: t("tasks.liveTitle") || "LIVE Raw Mint",
    body: t("tasks.liveBody") || "Type LIVE to broadcast.",
    lines: [
      `${chain} · ${wallets.length} wallet(s)`,
      contract,
      `${fn} · ${valueEth} ETH`,
    ],
  });
  if (!rawAutoRunIsCurrent(applied)) return;
  if (!liveGate.ok) {
    setRawStatus("Cancelled", null);
    return;
  }
  setRawStatus(
    dry ? `Dry-run ×${wallets.length}…` : `LIVE once ×${wallets.length}…`,
    "is-run"
  );
  appendRawLog(dry ? "Dry-run once…" : "LIVE once…");
  await setupMintListener();
  if (!rawAutoRunIsCurrent(applied)) return;
  seedRawResultsFromWallets(wallets);
  startLocalRawRun(chain);
  try {
    const rows = await invoke("raw_mint", {
      input: {
        chain,
        contract,
        function: fn,
        params,
        valueEth,
        dryRun: !!dry,
        confirm: liveGate.confirm,
        walletAddresses: wallets,
        useFlashbots,
        priorityFeeGwei: gas.priorityFeeGwei,
        maxFeeGwei: gas.maxFeeGwei,
        gasMultiplier: gas.gasMultiplier,
        gasLimit: gas.gasLimit,
        walletParams: walletParams || undefined,
      },
    });
    appendRawLog(formatSweepRows(rows));
    applySweepRowsToResults(rows);
    setRawStatus("Done (once)", "is-fire");
  } catch (e) {
    appendRawLog(String(e));
    setRawStatus(String(e), "is-error");
  } finally {
    finishLocalRawRun();
  }
}

$("btn-raw-sniper")?.addEventListener("click", async () => {
  // Claim before any await: this handler awaits a balance filter AND a network
  // probe AND the LIVE gate before it used to disable the button, leaving a
  // wide window in which a second click armed a second pre-sign race.
  const btn = $("btn-raw-sniper");
  if (btn.disabled) return;
  btn.disabled = true;
  if ($("btn-raw-mint")) $("btn-raw-mint").disabled = true;
  try {
    await runRawSniperOnce();
  } finally {
    btn.disabled = false;
    if ($("btn-raw-mint")) $("btn-raw-mint").disabled = false;
    if ($("btn-raw-stop")) $("btn-raw-stop").disabled = true;
    setRawNavLive(false);
  }
});

async function runRawSniperOnce() {
  clearRawAutoOnChainChange();
  const applied = rawAutoApplied;
  const chain = rawSelectedChain();
  const contract = ($("raw-contract")?.value || "").trim();
  const preset = rawPreset();
  let fn = ($("raw-fn")?.value || "").trim();
  if (preset === "simpleMintUint") {
    fn = "mint(uint256)";
  }
  let wallets = selectedRawWallets();
  if (!chain) {
    setRawStatus(t("raw.needChain") || "Select network", "is-error");
    return;
  }
  if (!contract) {
    setRawStatus(t("raw.needContractFn") || "Contract required", "is-error");
    return;
  }
  if (preset === "custom" && !fn) {
    setRawStatus(t("raw.needFn") || "Function required (Custom)", "is-error");
    return;
  }
  if (!wallets.length) {
    setRawStatus(t("raw.needWallets") || "Select wallets", "is-error");
    return;
  }

  // Balance filter
  if ($("raw-filter-balance")?.checked) {
    wallets = await filterRawWalletsByBalance(wallets);
    if (!rawAutoRunIsCurrent(applied)) return;
    if (!wallets.length) {
      setRawStatus(t("raw.balNone") || "No funded wallets", "is-error");
      return;
    }
  }

  let qty = Math.max(1, parseInt($("raw-qty")?.value || "1", 10) || 1);
  // Custom: mint(uint8 stage, uint256 qty, …) — qty is the second word, not stageId.
  if (preset === "custom") {
    const ps = splitTopLevelParams($("raw-params")?.value || "");
    const fn = ($("raw-fn")?.value || "").replace(/\s/g, "");
    const qi = fn.startsWith("mint(uint8,") ? 1 : 0;
    const q0 = parseInt(ps[qi] || "", 10);
    if (Number.isFinite(q0) && q0 > 0) qty = q0;
  }
  syncRawTimeoutHidden();
  let timeoutSecs = parseInt($("raw-timeout")?.value || "1800", 10);
  if (!Number.isFinite(timeoutSecs) || timeoutSecs < 30) timeoutSecs = 1800;
  let atTime = rawAtTimeUnix();
  if ($("raw-at")) $("raw-at").value = atTime || "";

  const valueMode = "fixed";
  const valueEth = rawEffectiveValueEth();
  const dry = !!$("raw-dry")?.checked;
  const gas = rawGasInput();
  // Hard gas limit for race (default 650k)
  const gasLimit = gas.gasLimit || 650000;

  let params = splitTopLevelParams($("raw-params")?.value || "");
  if (preset === "simpleMintUint") {
    params = []; // core fills qty into mint(uint256)
  }
  const walletParams = rawWalletParamsFor(wallets, params);
  if (walletParams && walletParams.error) {
    setRawStatus(walletParams.error, "is-error");
    return;
  }

  let payHint = `~${valueEth} ETH`;
  if (!rawLastProbe || rawLastProbe.error) {
    await runRawProbe();
  }
  const gasHint = [
    gas.priorityFeeGwei ? `prio ${gas.priorityFeeGwei} gwei` : "prio auto",
    gas.maxFeeGwei ? `max ${gas.maxFeeGwei} gwei` : null,
    `limit ${gasLimit}`,
  ]
    .filter(Boolean)
    .join(" · ");

  const fireLabel = atTime
    ? `fire unix ${atTime} (${formatUnixLocal(atTime)}) · T−5s pre-sign`
    : "NO timestamp → pre-sign now & blast immediately";

  const liveGate = await ensureLiveConfirm({
    dryRun: !!dry,
    title: t("raw.confirmTitle") || "Start pre-sign race?",
    body: t("tasks.liveBody") || "Type LIVE to arm the live race.",
    lines: [
      `PRE-SIGN RACE · ${chain} · ${wallets.length} wallets · ${preset === "custom" ? fn : "mint(uint256)"} ×${qty}`,
      `pay ${payHint}`,
      gasHint,
      contract,
      fireLabel,
    ],
    okLabel: t("raw.confirmGo") || "Arm LIVE",
  });
  if (!rawAutoRunIsCurrent(applied)) return;
  if (!liveGate.ok) {
    setRawStatus(t("raw.statusIdle") || "Cancelled", null);
    return;
  }

  await setupMintListener();
  if (!rawAutoRunIsCurrent(applied)) return;
  seedRawResultsFromWallets(wallets);
  setRawStatus(
    (t("raw.sniperRunning") || "Armed…") + ` · ${wallets.length} w · qty ${qty}`,
    "is-run"
  );
  if ($("raw-out")) $("raw-out").textContent = "";
  appendRawLog(
    `PRE-SIGN RACE · ${chain} · ${preset} · qty=${qty} · wallets=${wallets.length} · gas=${gasLimit}` +
      (atTime ? ` · fire ${atTime}` : " · fire NOW")
  );
  if ($("btn-raw-stop")) $("btn-raw-stop").disabled = false;
  setRawNavLive(true);

  pushRawRecent({ contract, chain, preset, qty });
  try {
    localStorage.setItem(
      "rawSniperForm",
      JSON.stringify({
        chain,
        contract,
        preset,
        qty,
        atTime,
        timeoutMin: $("raw-timeout-min")?.value || "30",
        timeoutSecs,
        valueMode,
        valueEth: $("raw-value")?.value || "0",
        fn,
        params: $("raw-params")?.value || "",
        filterBalance: !!$("raw-filter-balance")?.checked,
        prio: $("raw-prio")?.value || "",
        maxFee: $("raw-max-fee")?.value || "",
        gasMult: $("raw-gas-mult")?.value || "",
        gasLimit: $("raw-gas-limit")?.value || "",
        feeRefreshL2: !!$("raw-fee-refresh-l2")?.checked,
        openCheck: $("raw-open-check")?.value || "",
        openPollMs: ($("raw-open-poll-ms")?.value || "").trim() || "50",
      })
    );
  } catch (_) {}

  // Fee refresh: checkbox forces Always (L2+L1); else settings / mainnetOnly default.
  let feeRefreshAtFire = null;
  if ($("raw-fee-refresh-l2")?.checked) {
    feeRefreshAtFire = "always";
  }

  startLocalRawRun(chain);
  try {
    const rows = await invoke("raw_sniper", {
      input: {
        chain,
        contract,
        preset,
        function: fn || "mint(uint256)",
        params,
        quantity: qty,
        valueMode,
        valueEth,
        dryRun: dry,
        confirm: liveGate.confirm,
        atTime,
        timeoutSecs,
        walletAddresses: wallets,
        concurrency: 64,
        priorityFeeGwei: gas.priorityFeeGwei,
        maxFeeGwei: gas.maxFeeGwei,
        gasMultiplier: null,
        gasLimit,
        feeRefreshAtFire,
        openCheckFn: ($("raw-open-check")?.value || "").trim() || null,
        openCheckPollMs: rawOpenPollMs(),
        walletParams: walletParams || undefined,
      },
    });
    appendRawLog("\n" + formatSweepRows(rows));
    applySweepRowsToResults(rows);
    setRawStatus("Finished", "is-fire");
  } catch (e) {
    appendRawLog("\nERROR: " + String(e));
    setRawStatus(String(e), "is-error");
  } finally {
    finishLocalRawRun();
  }
}

$("btn-raw-stop")?.addEventListener("click", async () => {
  try {
    const msg = await invoke("cancel_mint", mintCancelArgs(true));
    appendRawLog(String(msg || "Stopping…"));
    setRawStatus(String(msg || "Stopping…"), "is-wait");
  } catch (e) {
    appendRawLog(String(e));
    setRawStatus(String(e), "is-error");
    mintRunWatch(true).catch(console.warn);
  }
});

// restore form
try {
  const saved = JSON.parse(localStorage.getItem("rawSniperForm") || "null");
  if (saved && typeof saved === "object") {
    if (saved.chain && $("raw-chain")) $("raw-chain").value = saved.chain;
    if (saved.contract && $("raw-contract")) $("raw-contract").value = saved.contract;
    if (saved.preset) setRawPreset(saved.preset);
    else setRawPreset("simpleMintUint");
    if (saved.qty != null && $("raw-qty")) $("raw-qty").value = saved.qty;
    if (saved.atTime) {
      const ts = isoToUnixTs(saved.atTime);
      if ($("raw-at")) $("raw-at").value = ts || saved.atTime;
      if ($("raw-at-ts") && ts) $("raw-at-ts").value = ts;
      if ($("raw-at-local")) $("raw-at-local").value = isoToDatetimeLocal(saved.atTime);
      syncRawAtPreview();
    }
    if (saved.timeoutMin && $("raw-timeout-min")) {
      $("raw-timeout-min").value = String(saved.timeoutMin);
    } else if (saved.timeoutSecs && $("raw-timeout-min")) {
      const m = Math.round(Number(saved.timeoutSecs) / 60);
      if (m >= 120) $("raw-timeout-min").value = "120";
      else if (m >= 30) $("raw-timeout-min").value = "30";
      else if (m <= 0 || m > 10000) $("raw-timeout-min").value = "0";
      else $("raw-timeout-min").value = "5";
    }
    if (saved.valueEth != null && $("raw-value")) $("raw-value").value = saved.valueEth;
    if (saved.prio != null && $("raw-prio")) $("raw-prio").value = saved.prio;
    if (saved.maxFee != null && $("raw-max-fee")) $("raw-max-fee").value = saved.maxFee;
    if (saved.gasMult != null && $("raw-gas-mult")) $("raw-gas-mult").value = saved.gasMult;
    if (saved.gasLimit != null && $("raw-gas-limit")) $("raw-gas-limit").value = saved.gasLimit;
    if (saved.fn && $("raw-fn") && rawPreset() === "custom") $("raw-fn").value = saved.fn;
    if (saved.params && $("raw-params")) $("raw-params").value = saved.params;
    if (saved.openCheck != null && $("raw-open-check")) {
      $("raw-open-check").value = saved.openCheck;
    }
    if (saved.openPollMs != null && $("raw-open-poll-ms")) {
      $("raw-open-poll-ms").value = String(saved.openPollMs);
    }
  }
} catch (_) {}
syncRawAtPreview();
// Drop presets
$("raw-drop-select")?.addEventListener("change", () => {
  const id = $("raw-drop-select")?.value || "";
  if (!id) return;
  const drop = allDrops().find((d) => d.id === id);
  if (!drop) return;
  applyRawTemplate(drop);
  if ($("raw-drop-name")) $("raw-drop-name").value = drop.name || "";
  setRawStatus(`${t("raw.dropLoaded") || "Drop"}: ${drop.name || drop.id}`, "is-fire");
});

$("btn-raw-drop-save")?.addEventListener("click", () => {
  const contract = ($("raw-contract")?.value || "").trim();
  if (!contract) {
    setRawStatus(t("raw.dropNeedContract") || "Set a contract first", "is-error");
    return;
  }
  const typed = ($("raw-drop-name")?.value || "").trim();
  const name = typed || `${rawSelectedChain()} ${shortAddr(contract)}`;
  // Id is derived from the name, so re-saving under the same name overwrites
  // rather than piling up duplicates.
  const builtin = BUILTIN_DROPS.find((d) => dropNameKey(d.name) === dropNameKey(name));
  const id = builtin ? builtin.id : dropIdFromName(name);
  const list = loadUserDrops().filter((d) => d.id !== id);
  list.push(rawFormAsDrop(id, name));
  saveUserDrops(list);
  renderRawDropSelect(id);
  if ($("raw-drop-name")) $("raw-drop-name").value = name;
  setRawStatus(`${t("raw.dropSaved") || "Saved"}: ${name}`, "is-fire");
});

$("btn-raw-drop-del")?.addEventListener("click", () => {
  const id = $("raw-drop-select")?.value || "";
  if (!id) return;
  // Only saved drops are deletable; a built-in shadowed by a saved copy is
  // deletable in the sense that removing the copy restores the original.
  if (!loadUserDrops().some((d) => d.id === id)) {
    setRawStatus(t("raw.dropBuiltin") || "Built-in drop — cannot delete", "is-error");
    return;
  }
  saveUserDrops(loadUserDrops().filter((d) => d.id !== id));
  renderRawDropSelect("");
  if ($("raw-drop-name")) $("raw-drop-name").value = "";
  setRawStatus(t("raw.dropDeleted") || "Deleted", "is-wait");
});

// Templates / probe / balance UI
$("raw-tpl-recent")?.addEventListener("click", () => {
  const rec = loadRawRecent()[0];
  if (!rec) {
    setRawStatus(t("raw.noRecent") || "No recent", "is-wait");
    return;
  }
  applyRawTemplate(rec);
  setRawStatus(`${t("raw.tplRecent") || "Last"}: ${shortAddr(rec.contract)}`, "is-fire");
});
$("raw-tpl-paste")?.addEventListener("click", async () => {
  try {
    let text = "";
    if (navigator.clipboard?.readText) {
      text = await navigator.clipboard.readText();
    }
    const m = String(text).match(/0x[a-fA-F0-9]{40}/);
    if (!m) {
      setRawStatus(t("raw.pasteFail") || "No 0x in clipboard", "is-error");
      return;
    }
    if ($("raw-contract")) $("raw-contract").value = m[0];
    invalidateRawAuto();
    setRawStatus((t("raw.pasteOk") || "Pasted") + ": " + shortAddr(m[0]), "is-fire");
    scheduleRawProbe();
  } catch (e) {
    setRawStatus(t("raw.pasteFail") || String(e), "is-error");
  }
});
$("btn-raw-probe")?.addEventListener("click", () => runRawProbe());
$("raw-contract")?.addEventListener("input", scheduleRawProbe);
$("raw-contract")?.addEventListener("change", scheduleRawProbe);
$("raw-chain")?.addEventListener("change", () => {
  clearRawAutoOnChainChange();
  rawBalanceMap = new Map();
  scheduleRawProbe();
});
$("raw-qty")?.addEventListener("change", scheduleRawProbe);
$("btn-raw-balances")?.addEventListener("click", async () => {
  const picked = selectedRawWallets();
  // Nothing ticked means "read the whole vault" — and then the check doubles
  // as the selection: whatever came back funded ends up picked.
  const scope = picked.length ? picked : rawPicker.all();
  if (!scope.length) return;
  await filterRawWalletsByBalance(scope);
  if (!picked.length) {
    rawPicker.setSelected(scope.filter((a) => rawBalanceMap.get(addrKey(a))?.ok));
  }
});

setTimeout(() => {
  setRawPreset(rawPreset());
  syncRawTimeoutHidden();
  updateRawWalletSummary();
  renderRawDropSelect();
  scheduleRawProbe();
  try {
    const saved = JSON.parse(localStorage.getItem("rawSniperForm") || "null");
    if (saved && saved.filterBalance != null && $("raw-filter-balance")) {
      $("raw-filter-balance").checked = !!saved.filterBalance;
    }
  } catch (_) {}
}, 0);

// —— Disperse (1 wallet → many, fixed amount each) ——
/** @type {Array<{address:string,index:number}>} */
let disperseWalletCache = [];

/**
 * Cost of ONE transfer, straight from the backend, keyed by the inputs that
 * change it. The card used to hardcode `21_000 × 30 gwei` for every network,
 * which on an L2 is wrong in both terms at once — Robinhood Chain runs a base
 * fee around 0.05 gwei while `apply_gas_limit` floors the limit at 150k — so
 * the "Gas (estimate)" line showed roughly 90× the real cost and could paint
 * the total red on a wallet that had plenty.
 * @type {{key:string, wei:bigint|null, gasLimit:number, error:string}}
 */
let disperseFee = { key: "", wei: null, gasLimit: 0, error: "", oneTx: false };
let disperseFeeTimer = null;

function disperseFeeKey(chain, from, to0, weiEach, oneTx, count) {
  // The batch estimate depends on how many recipients there are; the per-wallet
  // one does not. Both live in the same slot, so the key has to say which.
  return `${oneTx ? "batch" : "each"}|${chain}|${addrKey(from)}|${addrKey(to0)}|${weiEach}|${oneTx ? count : 1}`;
}

/**
 * Fetch the per-transfer fee for the current inputs, debounced — it costs an
 * `eth_feeHistory` + `eth_estimateGas` round trip and the amount field changes
 * on every keystroke.
 */
function scheduleDisperseFee(chain, from, to0, weiEach, oneTx, recipients) {
  const key = disperseFeeKey(chain, from, to0, weiEach, oneTx, recipients.length);
  if (key === disperseFee.key) return;
  disperseFee = { key, wei: null, gasLimit: 0, error: "", oneTx };
  if (disperseFeeTimer) clearTimeout(disperseFeeTimer);
  disperseFeeTimer = setTimeout(async () => {
    try {
      const r = oneTx
        ? await invoke("estimate_disperse_one_tx_fee", {
            input: {
              chain,
              fromAddress: from,
              toAddresses: recipients,
              amountEth: weiToEthStr(weiEach),
            },
          })
        : await invoke("estimate_disperse_fee", {
            input: {
              chain,
              fromAddress: from,
              toAddress: to0,
              amountEth: weiToEthStr(weiEach),
            },
          });
      if (disperseFee.key !== key) return; // inputs moved on while we waited
      disperseFee.wei = BigInt(r.gasCostOneWei);
      disperseFee.gasLimit = Number(r.gasLimit) || 0;
    } catch (e) {
      if (disperseFee.key !== key) return;
      disperseFee.error = String(e);
    }
    updateDisperseSummary();
  }, 400);
}

function updateDisperseSummary() {
  const el = $("disp-summary");
  const to = selectedDisperseTo();
  const raw = ($("disp-amount")?.value || "").trim().replace(",", ".");

  // Live recipient count next to the section heading.
  const cnt = $("disp-to-count");
  if (cnt) cnt.textContent = to.length ? `· ${to.length}` : "";

  // Step rail reflects what's actually filled in.
  const hasFrom = !!($("disp-chain")?.value && $("disp-from")?.value);
  setStepState("flow-steps", [hasFrom, to.length > 0, !!raw]);

  // Exact wei math — never floats. A 0.001 × 199 total must not drift.
  const card = $("disp-total");
  let wei = 0n;
  try {
    wei = ethStrToWei(raw);
  } catch (_) {
    wei = 0n;
  }
  if (!to.length || wei <= 0n) {
    if (card) card.classList.add("hidden");
    if (el) el.textContent = "";
    return;
  }
  const n = BigInt(to.length);
  const total = wei * n;
  // The fee comes from the backend (live fee_history + eth_estimateGas on the
  // selected network), never from a constant. Until it arrives the line says
  // so — an invented number here is exactly what made this card lie on L2s.
  const chain = ($("disp-chain")?.value || "").trim();
  const from = ($("disp-from")?.value || "").trim();
  const oneTx = $("disp-one-tx")?.checked ?? false;
  if (chain && from && to.length) scheduleDisperseFee(chain, from, to[0], wei, oneTx, to);
  // In batch mode the estimate already covers every recipient — multiplying it
  // by the count is what made the card read 29x the fee actually paid.
  const gas =
    chain && from && disperseFee.wei != null && disperseFee.oneTx === oneTx
      ? oneTx
        ? disperseFee.wei
        : disperseFee.wei * n
      : null;
  if (card) {
    card.classList.remove("hidden");
    const line = $("disp-total-line");
    if (line) line.textContent = `${to.length} × ${weiToEthStr(wei)} ETH`;
    const amtEl = $("disp-total-amt");
    if (amtEl) amtEl.textContent = `${weiToEthStr(total)} ETH`;
    const gasEl = $("disp-total-gas");
    if (gasEl) {
      if (gas != null) {
        gasEl.textContent = `~${weiToEthStr(gas)} ETH`;
        gasEl.title = oneTx
          ? `${disperseFee.gasLimit} gas · 1 tx for ${to.length} wallet(s)`
          : `${disperseFee.gasLimit} gas × ${to.length} tx`;
      } else if (disperseFee.error) {
        gasEl.textContent = t("disperse.gasUnknown");
        gasEl.title = disperseFee.error;
      } else {
        gasEl.textContent = "…";
        gasEl.title = "";
      }
    }
    const sumEl = $("disp-total-sum");
    if (sumEl) {
      sumEl.textContent =
        gas != null ? `${weiToEthStr(total + gas)} ETH` : `${weiToEthStr(total)} ETH + gas`;
    }
    // Colour the total against the source wallet's cached balance when known.
    const row = sumEl?.closest(".cost-row");
    if (row) {
      row.classList.remove("is-ok", "is-short");
      const bal = disperseFromBalanceWei(chain);
      if (bal != null && gas != null) {
        row.classList.add(bal >= total + gas ? "is-ok" : "is-short");
      }
    }
  }
  if (el) el.textContent = "";
}

/** Cached balance of the selected source wallet, in wei, or null if unknown. */
function disperseFromBalanceWei(chain) {
  const addr = $("disp-from")?.value;
  if (!addr) return null;
  const w = (walletData || []).find((x) => addrKey(x.address) === addrKey(addr));
  if (!w || w.balanceEth == null) return null;
  // The Wallets page caches one balance per wallet — for whatever network was
  // selected there. Judging a Robinhood total against an Ethereum balance is
  // worse than saying nothing, so only compare when the chains match.
  if (chain && w.balanceChain && String(w.balanceChain).toLowerCase() !== chain.toLowerCase()) {
    return null;
  }
  try {
    return ethStrToWei(String(w.balanceEth));
  } catch (_) {
    return null;
  }
}

/** Mark the first N steps of a `.flow-steps` rail as done. */
function setStepState(containerId, doneFlags) {
  const box = $(containerId);
  if (!box) return;
  const steps = [...box.querySelectorAll(".flow-step")];
  steps.forEach((el, i) => el.classList.toggle("is-done", !!doneFlags[i]));
}

async function loadDisperseWallets() {
  const fromSel = $("disp-from");
  const toBox = $("disp-to-list");
  if (!fromSel || !toBox) return;
  try {
    const list = await invoke("list_wallets");
    disperseWalletCache = list || [];
    const prevFrom = fromSel.value;
    fromSel.innerHTML = `<option value="">${escapeHtml(t("disperse.fromPick") || "— select source —")}</option>`;
    // The saved funding wallet goes first and is starred. It belongs to no card
    // and sits at some arbitrary index, so in file order it is unfindable.
    const pinnedFirst = fundingWallet
      ? [...list].sort(
          (a, b) =>
            (addrKey(b.address) === fundingWallet ? 1 : 0) -
            (addrKey(a.address) === fundingWallet ? 1 : 0)
        )
      : list;
    attachWalletSelectSearch("disp-from", loadDisperseWallets);
    for (const w of walletSelectFiltered("disp-from", pinnedFirst, prevFrom)) {
      const opt = document.createElement("option");
      opt.value = w.address;
      const star = addrKey(w.address) === fundingWallet ? "★ " : "";
      opt.textContent = `${star}${w.index}. ${shortAddr(w.address)}`;
      fromSel.appendChild(opt);
    }
    const saved = fundingWallet
      ? list.find((w) => addrKey(w.address) === fundingWallet)?.address
      : null;
    if (prevFrom && [...fromSel.options].some((o) => o.value === prevFrom)) {
      fromSel.value = prevFrom;
    } else if (saved) {
      fromSel.value = saved;
    } else if (list.length) {
      fromSel.value = list[0].address;
    }
    syncDispersePin();
    renderDisperseToList();
    updateDisperseSummary();
    // The chain may already be set from a previous visit; say straight away
    // whether a one-transaction send is possible on it.
    refreshDisperseContract().catch(console.warn);
  } catch (e) {
    toBox.textContent = String(e);
  }
}

/**
 * Recipients. Built on the shared picker, so a 1700-wallet vault is searchable
 * and does not open with every address ticked.
 */
const disperseToPicker = createWalletPicker({
  boxId: "disp-to-list",
  allCbId: "disp-to-all",
  spends: true,
  onChange: () => {
    // The note describes one hand-off from a card; any later edit invalidates
    // it, so it is cleared rather than left claiming a stale count.
    const note = $("disp-to-note");
    if (note && !pendingDisperseTo) note.textContent = "";
    updateDisperseSummary();
  },
});

function renderDisperseToList() {
  const toBox = $("disp-to-list");
  if (!toBox) return;
  const from = ($("disp-from")?.value || "").toLowerCase();
  // The source is never a recipient of its own send.
  const list = (disperseWalletCache || []).filter(
    (w) => String(w.address).toLowerCase() !== from
  );
  // A hand-off from a wallet card decides the ticks for this one render, over
  // both "keep what was ticked" and the default.
  const prefill = pendingDisperseTo ? pendingDisperseTo.addrs : null;
  disperseToPicker.setWallets(list, prefill ? { preselect: prefill, reseed: true } : {});
  const note = $("disp-to-note");
  if (prefill) {
    // Count what got ticked, not what was asked for: the source wallet is not
    // in this list, so funding a card the source belongs to ticks one fewer.
    const n = disperseToPicker.count();
    if (note) {
      note.textContent = pendingDisperseTo.card
        ? t("disperse.fromCard", { n, card: pendingDisperseTo.card })
        : t("disperse.fromSelection", { n });
    }
    pendingDisperseTo = null;
  } else if (note) {
    note.textContent = "";
  }
  updateDisperseSummary();
}

function selectedDisperseTo() {
  return disperseToPicker.selected();
}

/** Paint the pin to match whether the wallet in the picker is the saved one. */
function syncDispersePin() {
  const btn = $("btn-disp-pin");
  if (!btn) return;
  const cur = addrKey(($("disp-from")?.value || "").trim());
  const on = !!cur && cur === fundingWallet;
  btn.textContent = on ? "★" : "☆";
  btn.classList.toggle("is-active", on);
}

$("btn-disp-pin")?.addEventListener("click", async () => {
  const cur = ($("disp-from")?.value || "").trim();
  if (!cur) return;
  if (!walletMetaLoaded) await loadWalletMeta();
  // Second click on the saved wallet forgets it, so this is never a trap.
  fundingWallet = addrKey(cur) === fundingWallet ? "" : addrKey(cur);
  try {
    await saveWalletMeta();
    showToast(
      fundingWallet
        ? t("disperse.pinned", { addr: shortAddr(cur) })
        : t("disperse.unpinned"),
      "ok"
    );
  } catch (e) {
    showToast(String(e), "err");
  }
  await loadDisperseWallets();
});

// ——————————————————————————————— one-transaction disperse ——————————————————
// The contract pays everyone inside a single transaction, but it only exists on
// the networks it was deployed to. Ask the server per chain, and never let the
// box stay ticked on a chain that cannot honour it.

/** @type {{chain:string, state:string, address:string}|null} */
let disperseContract = null;

async function refreshDisperseContract() {
  const chain = ($("disp-chain")?.value || "").trim();
  const line = $("disp-contract");
  const box = $("disp-one-tx");
  disperseContract = null;
  if (!line) return;
  if (!chain) {
    line.textContent = "";
    return;
  }
  let st;
  try {
    st = await invoke("disperse_contract_status", { chain });
  } catch (e) {
    line.textContent = String(e);
    return;
  }
  if (chain !== ($("disp-chain")?.value || "").trim()) return; // moved on
  disperseContract = { chain, state: st.state, address: st.address };
  line.innerHTML = "";
  const say = document.createElement("span");
  if (st.state === "ready") {
    // Say plainly whose contract this is: disperse.app's, or the copy we
    // published here. Both are verified against the same bytecode.
    say.textContent = t(
      st.canonical === false ? "disperse.ctrReadyOwn" : "disperse.ctrReady",
      { addr: shortAddr(st.address) }
    );
  } else if (st.state === "mismatch") {
    say.textContent = t("disperse.ctrMismatch", { addr: shortAddr(st.address) });
  } else {
    say.textContent = t("disperse.ctrMissing");
  }
  line.appendChild(say);
  if (st.state !== "ready" && box?.checked) {
    // Unticking beats letting the send fail: the server would refuse anyway.
    box.checked = false;
  }
  if (st.state === "missing") {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "chip";
    btn.style.marginLeft = "8px";
    btn.textContent = t("disperse.ctrDeploy");
    btn.addEventListener("click", () => deployDisperseContract(btn));
    line.appendChild(btn);
  }
  updateDisperseSummary();
}

async function deployDisperseContract(btn) {
  const chain = ($("disp-chain")?.value || "").trim();
  const from = ($("disp-from")?.value || "").trim();
  const out = $("disp-out");
  if (!chain || !from) {
    if (out) out.textContent = t("disperse.needFrom") || "Select network and source wallet";
    return;
  }
  btn.disabled = true;
  btn.textContent = t("disperse.ctrDeploying");
  try {
    // A real transaction paid by `from`. `dryRun: false` is explicit on
    // purpose: the server defaults every fund-moving command to dry-run, so a
    // client that forgets the flag must not spend — this button is the client
    // that means it.
    const addr = await invoke("deploy_disperse_contract", {
      input: { chain, fromAddress: from, dryRun: false, confirm: "LIVE" },
    });
    if (!addr) {
      // Dry-run reply: priced, not deployed.
      if (out) out.textContent = t("disperse.ctrDryRun") || "dry-run: priced, not deployed";
      showToast(t("disperse.ctrDryRun") || "dry-run: priced, not deployed", "warn");
      return;
    }
    if (out) out.textContent = t("disperse.ctrDeployed", { addr });
    showToast(t("disperse.ctrDeployed", { addr }), "ok");
  } catch (e) {
    if (out) out.textContent = String(e);
    showToast(String(e), "err");
  } finally {
    await refreshDisperseContract();
  }
}

$("disp-from")?.addEventListener("change", () => {
  renderDisperseToList();
  syncDispersePin();
});

$("disp-to-all")?.addEventListener("change", (e) => {
  // Global: ticks every destination in the vault; use "Select shown" in the
  // bar to limit the batch to what the current filter shows.
  disperseToPicker.selectAll(!!e.target.checked);
});

$("disp-amount")?.addEventListener("input", updateDisperseSummary);
// Network/source also drive the step rail and the balance check.
$("disp-chain")?.addEventListener("change", () => {
  updateDisperseSummary();
  refreshDisperseContract().catch(console.warn);
});
$("disp-one-tx")?.addEventListener("change", (e) => {
  // Ticking it on a network without the contract would only fail at send time.
  if (e.target.checked && disperseContract && disperseContract.state !== "ready") {
    e.target.checked = false;
    showToast(t("disperse.ctrMissing"), "warn");
  }
  updateDisperseSummary();
});

$("btn-disperse")?.addEventListener("click", async () => {
  const chain = ($("disp-chain")?.value || "").trim();
  const from = ($("disp-from")?.value || "").trim();
  const to = selectedDisperseTo();
  // Normalize the decimal separator once, and send the *normalized* string.
  // Validation below already ran on a comma-normalized copy, so an RU-locale
  // "0,5" passed the UI check and then failed in the backend parser.
  const amountEth = ($("disp-amount")?.value || "").trim().replace(",", ".");
  const dry = $("disp-dry")?.checked ?? true;
  const oneTx = $("disp-one-tx")?.checked ?? false;
  const out = $("disp-out");
  if (!chain) {
    if (out) out.textContent = t("disperse.needChain") || "Select network first";
    return;
  }
  if (!from) {
    if (out) out.textContent = t("disperse.needFrom") || "Select source wallet";
    return;
  }
  if (!to.length) {
    if (out) out.textContent = t("disperse.needTo") || "Select at least one destination";
    return;
  }
  // Validate with the SAME exact parser the cost preview and Rust use.
  // `parseFloat` was lenient enough to accept "0.5abc", "0.1.2", "1e18" and
  // "1e-19": the gate passed, the preview card stayed blank because
  // `ethStrToWei` threw, and the malformed string was still sent to Rust.
  let amtWei;
  try {
    amtWei = ethStrToWei(amountEth);
  } catch {
    if (out) out.textContent = t("disperse.needAmount") || "Enter amount > 0";
    return;
  }
  if (amtWei <= 0n) {
    if (out) out.textContent = t("disperse.needAmount") || "Enter amount > 0";
    return;
  }
  const liveGate = await ensureLiveConfirm({
    dryRun: !!dry,
    title: t("tasks.liveTitle") || "LIVE Disperse",
    body: t("tasks.liveBody") || "Type LIVE to send ETH.",
    lines: [
      `Chain: ${chain}`,
      `From: ${from}`,
      `${to.length} destination(s) × ${amountEth} ETH`,
    ],
  });
  if (!liveGate.ok) {
    if (out) out.textContent = "Cancelled";
    return;
  }
  if (out) {
    out.textContent = dry
      ? `Dry-run disperse: ${from.slice(0, 10)}… → ${to.length} wallet(s) × ${amountEth} ETH…`
      : `LIVE disperse: ${from.slice(0, 10)}… → ${to.length} wallet(s) × ${amountEth} ETH…`;
  }
  if ($("btn-disperse")) $("btn-disperse").disabled = true;
  try {
    const rows = await invoke("disperse", {
      input: {
        chain,
        fromAddress: from,
        toAddresses: to,
        amountEth,
        dryRun: dry,
        confirm: liveGate.confirm,
        oneTx,
      },
    });
    if (out) out.textContent = formatSweepRows(rows);
  } catch (e) {
    if (out) out.textContent = String(e);
  } finally {
    if ($("btn-disperse")) $("btn-disperse").disabled = false;
  }
});
// —— Mint tasks (persist + edit/dup + ready/queue + countdown) ——
/** @type {import('./task-types').Task[]} */
let mintTasks = [];
/** @type {import('./task-types').Task[]} */
let scatterTasks = [];
let scatterTasksLoaded = false;
/** "os" | "scatter" — which list the create/edit modal writes to */
let taskModalKind = "os";
let activeTaskId = null;
/**
 * Synchronous single-flight latch for task start.
 *
 * `activeTaskId` is only assigned after several awaits (balance filter, settings
 * fetch, confirm modal), leaving a multi-second window in which a second click
 * entered `startMintTask` concurrently. Both would reach `run_mint`; the backend
 * busy-guard rejected the loser, but the loser's `finally` then cleared the UI
 * run state while the winner's LIVE mint was still going.
 */
let taskStartInFlight = false;
let taskIdSeq = 1;
/** @type {"create"|"edit"|"duplicate"} */
let taskModalMode = "create";
let taskModalEditId = null;
/** last loaded phases for startTime capture */
let lastLoadedPhases = null;
/** vault addresses lowercase set for readiness */
let vaultAddrSet = new Set();
/** @type {any} */
let lastUiStatus = null;
/** FIFO queue of task ids waiting to run */
let taskQueue = [];
let tasksLoaded = false;
let persistTimer = null;
let countdownTimer = null;
let queueProcessing = false;

const TASK_TEMPLATES = {
  // "sniper" key kept for old saved UI state; product name is Standard mint
  sniper: {
    name: "Mint",
    quantity: 1,
    gasMode: "auto",
    gasLimit: null,
    phaseIndex: null,
    chainOverride: "auto",
    skipEstimateOnOpen: false,
  },
  standard: {
    name: "Mint",
    quantity: 1,
    gasMode: "auto",
    gasLimit: null,
    phaseIndex: null,
    chainOverride: "auto",
    skipEstimateOnOpen: false,
  },
  manualGas: {
    name: "Manual gas",
    quantity: 1,
    gasMode: "manual",
    gasLimit: 250000,
    phaseIndex: null,
    chainOverride: "auto",
    skipEstimateOnOpen: false,
  },
  multi: {
    name: "Multi qty",
    quantity: 3,
    gasMode: "auto",
    gasLimit: null,
    phaseIndex: null,
    chainOverride: "auto",
    skipEstimateOnOpen: false,
  },
};

function nowMs() {
  return Date.now();
}

function isEthAddress(s) {
  return /^0x[a-fA-F0-9]{40}$/.test(String(s || "").trim());
}

function isZeroAddress(s) {
  return /^0x0{40}$/i.test(String(s || "").trim());
}

function syncTaskForwardUi() {
  const on = !!$("task-auto-forward")?.checked;
  const wrap = $("task-forward-to-wrap");
  if (!wrap) return;
  if (on) show(wrap);
  else hide(wrap);
}

function newTaskId() {
  return `t${taskIdSeq++}_${nowMs().toString(36)}`;
}

function normalizeTask(raw) {
  const t0 = raw || {};
  let status = t0.status || "ready";
  // Never restore running/queued after restart
  if (status === "running" || status === "queued" || status === "blocked") {
    status = "ready";
  }
  const gasMode = t0.gasMode === "manual" ? "manual" : "auto";
  return {
    id: String(t0.id || newTaskId()),
    name: String(t0.name || t0.slug || "task").slice(0, 64),
    slug: String(t0.slug || "").trim(),
    wallets: Array.isArray(t0.wallets)
      ? t0.wallets.map((a) => String(a).trim()).filter(Boolean)
      : [],
    phaseIndex:
      t0.phaseIndex == null || t0.phaseIndex === ""
        ? null
        : Number.isFinite(Number(t0.phaseIndex))
          ? Number(t0.phaseIndex)
          : null,
    quantity: Math.max(1, Number(t0.quantity) || 1),
    gasMode,
    gasLimit:
      gasMode === "manual"
        ? Math.max(21000, Number(t0.gasLimit) || 250000)
        : null,
    chainOverride: t0.chainOverride || "auto",
    useFlashbots: !!(t0.useFlashbots || t0.sendMode === "flashbots"),
    phaseStartAt:
      t0.phaseStartAt != null && Number.isFinite(Number(t0.phaseStartAt))
        ? Number(t0.phaseStartAt)
        : null,
    phaseLabel: t0.phaseLabel || null,
    filterBalance: t0.filterBalance !== false,
    priorityFeeGwei: t0.priorityFeeGwei || t0.priority_fee_gwei || "",
    atTime: t0.atTime || t0.at_time || "",
    walletQuantities:
      t0.walletQuantities && typeof t0.walletQuantities === "object"
        ? t0.walletQuantities
        : null,
    // Old tasks were silently saved with bypass enabled. Require explicit opt-in.
    explicitGasMode: true,
    skipEstimateOnOpen: t0.source === "scatter"
      ? t0.skipEstimateOnOpen !== false
      : t0.explicitGasMode === true && t0.skipEstimateOnOpen === true,
    source: t0.source === "scatter" ? "scatter" : "os",
    autoForward: !!t0.autoForward,
    forwardTo: String(t0.forwardTo || "").trim(),
    lastNftContract: String(t0.lastNftContract || "").trim(),
    lastMintChain: String(t0.lastMintChain || "").trim(),
    status,
    createdAt: Number(t0.createdAt) || nowMs(),
    updatedAt: Number(t0.updatedAt) || nowMs(),
  };
}

function taskToPersist(task) {
  return {
    id: task.id,
    name: task.name,
    slug: task.slug,
    wallets: task.wallets,
    phaseIndex: task.phaseIndex,
    quantity: task.quantity,
    gasMode: task.gasMode,
    gasLimit: task.gasLimit,
    chainOverride: task.chainOverride,
    phaseStartAt: task.phaseStartAt,
    phaseLabel: task.phaseLabel,
    filterBalance: task.filterBalance !== false,
    priorityFeeGwei: task.priorityFeeGwei || "",
    atTime: task.atTime || "",
    walletQuantities: task.walletQuantities || null,
    explicitGasMode: true,
    skipEstimateOnOpen: !!task.skipEstimateOnOpen,
    source: task.source === "scatter" ? "scatter" : "os",
    // `normalizeTask` reads this back, but it was never written — so a task
    // configured for Flashbots silently reverted to the public (frontrunnable)
    // mempool after a restart, with no UI indication the setting was lost.
    useFlashbots: !!task.useFlashbots,
    autoForward: !!task.autoForward,
    forwardTo: task.forwardTo || "",
    lastNftContract: task.lastNftContract || "",
    lastMintChain: task.lastMintChain || "",
    // runtime statuses not persisted as running/queued
    status:
      task.status === "running" || task.status === "queued"
        ? "ready"
        : task.status === "blocked"
          ? "ready"
          : task.status || "ready",
    createdAt: task.createdAt,
    updatedAt: task.updatedAt,
  };
}

function schedulePersistTasks() {
  if (persistTimer) clearTimeout(persistTimer);
  persistTimer = setTimeout(() => {
    // Tasks are the operator's configured drops; a silent loss here is the
    // worst of the three, since it is only noticed after a restart.
    persistTasks().catch((e) => {
      console.warn("persist tasks", e);
      showToast(`Could not save tasks: ${e}`, "warn");
    });
  }, 300);
}

async function persistTasks() {
  const file = {
    version: 1,
    tasks: mintTasks.map(taskToPersist),
  };
  await invoke("save_tasks", { file });
}

function findAnyTask(id) {
  return (
    mintTasks.find((x) => x.id === id) ||
    scatterTasks.find((x) => x.id === id) ||
    null
  );
}

function isScatterTask(task) {
  return !!task && task.source === "scatter";
}

function persistFor(task) {
  if (isScatterTask(task)) schedulePersistScatterTasks();
  else schedulePersistTasks();
}

function renderTaskLists() {
  renderTaskList();
  renderScatterTaskList();
}

let persistScatterTimer = null;
function schedulePersistScatterTasks() {
  if (persistScatterTimer) clearTimeout(persistScatterTimer);
  persistScatterTimer = setTimeout(() => {
    persistScatterTasks().catch((e) => {
      console.warn("persist scatter tasks", e);
      showToast(`Could not save Scatter tasks: ${e}`, "warn");
    });
  }, 300);
}

async function persistScatterTasks() {
  const file = {
    version: 1,
    tasks: scatterTasks.map(taskToPersist),
  };
  await invoke("save_scatter_tasks", { file });
}

async function loadScatterTasksFromDisk() {
  try {
    const file = await invoke("load_scatter_tasks");
    const list = Array.isArray(file?.tasks) ? file.tasks : [];
    scatterTasks = list.map((raw) =>
      normalizeTask({ ...raw, source: "scatter" })
    );
    scatterTasksLoaded = true;
    renderScatterTaskList();
  } catch (e) {
    console.warn("load_scatter_tasks", e);
    scatterTasks = [];
    scatterTasksLoaded = true;
    renderScatterTaskList();
  }
}

function applyScatterModalChrome() {
  const scatter = taskModalKind === "scatter";
  const title = $("task-modal-title");
  if (title) {
    title.textContent = scatter
      ? t("scatter.createTitle") || "Create Scatter task"
      : t("tasks.create") || "Create task";
  }
  const slugLabel = $("task-slug-label");
  if (slugLabel) {
    slugLabel.textContent = scatter
      ? t("scatter.slug") || "Collection slug or Scatter URL"
      : t("tasks.slug") || "Collection slug or OpenSea URL";
  }
  const slugInput = $("wizard-slug");
  if (slugInput) {
    slugInput.placeholder = scatter ? "ukiyo or scatter.art/c/ukiyo" : "my-collection";
  }
  const loadBtn = $("btn-load-phases");
  if (loadBtn) {
    loadBtn.textContent = scatter
      ? t("scatter.loadLists") || "Load lists"
      : t("tasks.loadPhases") || "Load phases";
  }
  const phaseLabel = $("task-phase-label");
  if (phaseLabel) {
    phaseLabel.textContent = scatter
      ? t("scatter.list") || "Mint list"
      : t("tasks.phase") || "Phase";
  }
  const sendWrap = $("task-send-mode-wrap");
  const fbHint = $("task-fb-hint");
  if (sendWrap) sendWrap.classList.toggle("hidden", scatter);
  if (fbHint) fbHint.classList.toggle("hidden", scatter);
}

async function loadTasksFromDisk() {
  try {
    const file = await invoke("load_tasks");
    const list = Array.isArray(file?.tasks) ? file.tasks : [];
    mintTasks = list.map(normalizeTask);
    // bump seq past existing numeric ids
    for (const t of mintTasks) {
      const m = String(t.id).match(/^t(\d+)/);
      if (m) taskIdSeq = Math.max(taskIdSeq, Number(m[1]) + 1);
    }
    tasksLoaded = true;
    renderTaskList();
    ensureCountdownTimer();
  } catch (e) {
    console.warn("load_tasks", e);
    tasksLoaded = true;
  }
}

function computeBlockReasons(task) {
  const reasons = [];
  if (!task.slug || !String(task.slug).trim()) {
    reasons.push(t("tasks.block.slug") || "No collection slug");
  }
  if (!task.wallets || !task.wallets.length) {
    reasons.push(t("tasks.block.wallets") || "No wallets selected");
  }
  if (!lastUiStatus || !lastUiStatus.unlocked) {
    reasons.push(t("tasks.block.locked") || "Vault locked");
  } else if (!lastUiStatus.wallet_count) {
    reasons.push(t("tasks.block.noKeys") || "No keys in vault");
  } else if (task.wallets?.length && vaultAddrSet.size) {
    const missing = task.wallets.filter(
      (a) => !vaultAddrSet.has(String(a).toLowerCase())
    );
    if (missing.length) {
      reasons.push(
        (t("tasks.block.missingWallets") || "{n} wallet(s) not in vault").replace(
          "{n}",
          String(missing.length)
        )
      );
    }
  }
  if (lastUiStatus && !lastUiStatus.rpc_ok) {
    reasons.push(t("tasks.block.rpc") || "RPC not configured");
  }
  if (task.useFlashbots) {
    const ch = String(task.chainOverride || "auto").toLowerCase();
    // auto = collection chain — may not be ETH; force explicit ethereum for FB
    if (ch === "auto" || ch === "") {
      reasons.push(
        t("tasks.block.fbAuto") ||
          "Flashbots requires Network = Ethereum (not Auto)"
      );
    } else if (ch !== "ethereum" && ch !== "mainnet" && ch !== "eth") {
      reasons.push(
        (t("tasks.block.fbChain") || "Flashbots only on Ethereum (now: {c})").replace(
          "{c}",
          ch
        )
      );
    }
  }
  if (task.status === "running") {
    reasons.push(t("tasks.block.running") || "Already running");
  }
  if (task.autoForward) {
    const dest = String(task.forwardTo || "").trim();
    if (!isEthAddress(dest)) {
      reasons.push(
        t("tasks.block.forwardTo") ||
          "Forward is on but destination is missing or invalid"
      );
    } else if (isZeroAddress(dest)) {
      reasons.push(
        t("tasks.block.forwardZero") || "Forward destination cannot be 0x0"
      );
    }
  }
  return reasons;
}

function taskDisplayStatus(task) {
  if (task.status === "running") return "running";
  if (task.status === "queued") return "queued";
  if (task.status === "done") return "done";
  if (task.status === "error") return "error";
  const blocked = computeBlockReasons(task);
  if (blocked.length) return "blocked";
  return "ready";
}

function formatCountdown(phaseStartAt) {
  if (phaseStartAt == null || !Number.isFinite(phaseStartAt)) return "—";
  const now = Math.floor(Date.now() / 1000);
  const diff = phaseStartAt - now;
  if (diff <= 0) return t("tasks.open") || "OPEN";
  const h = Math.floor(diff / 3600);
  const m = Math.floor((diff % 3600) / 60);
  const s = diff % 60;
  const pad = (n) => String(n).padStart(2, "0");
  if (h > 0) return `T-${pad(h)}:${pad(m)}:${pad(s)}`;
  return `T-${pad(m)}:${pad(s)}`;
}

function ensureCountdownTimer() {
  const need = mintTasks.some(
    (tk) =>
      tk.phaseStartAt != null &&
      tk.phaseStartAt > Math.floor(Date.now() / 1000)
  );
  if (need && !countdownTimer) {
    countdownTimer = setInterval(tickCountdowns, 1000);
  } else if (!need && countdownTimer) {
    clearInterval(countdownTimer);
    countdownTimer = null;
  }
}

function tickCountdowns() {
  document.querySelectorAll(".task-countdown[data-start]").forEach((el) => {
    const start = Number(el.dataset.start);
    el.textContent = formatCountdown(Number.isFinite(start) ? start : null);
  });
  ensureCountdownTimer();
}

function syncTaskGasUi() {
  const mode = $("task-gas-mode")?.value || "auto";
  const wrap = $("task-gas-limit-wrap");
  if (wrap) {
    if (mode === "manual") show(wrap);
    else hide(wrap);
  }
}

function setModalTitle(mode) {
  const h = $("task-modal-title");
  if (!h) return;
  if (mode === "edit") h.textContent = t("tasks.edit") || "Edit task";
  else if (mode === "duplicate") h.textContent = t("tasks.duplicate") || "Duplicate task";
  else h.textContent = t("tasks.create") || "Create task";
}

function fillPhaseSelect(stages, recommendedIndex, selectedIndex) {
  const sel = $("wizard-phase");
  if (!sel) return;
  const rec = recommendedIndex ?? 0;
  sel.innerHTML = `<option value="">— auto #${rec + 1} —</option>`;
  for (const s of stages || []) {
    const opt = document.createElement("option");
    opt.value = String(s.index);
    const price = s.priceEth ? ` · ${s.priceEth} ETH` : "";
    const star = s.recommended ? " ★" : "";
    opt.textContent = `#${s.index + 1} ${s.label} (${s.stageType}) ${s.eligible}${price}${star}`;
    sel.appendChild(opt);
  }
  if (selectedIndex == null || selectedIndex === "") sel.value = "";
  else sel.value = String(selectedIndex);
}

function phaseMetaFromSelection() {
  const phaseRaw = $("wizard-phase")?.value;
  const phaseIndex =
    phaseRaw === "" || phaseRaw == null ? null : Number(phaseRaw);
  let phaseStartAt = null;
  let phaseLabel = null;
  if (lastLoadedPhases?.stages?.length) {
    const idx =
      phaseIndex != null && Number.isFinite(phaseIndex)
        ? phaseIndex
        : lastLoadedPhases.recommendedIndex ?? 0;
    const st = lastLoadedPhases.stages.find((s) => s.index === idx);
    if (st) {
      phaseStartAt =
        st.startTime != null && Number(st.startTime) > 0
          ? Number(st.startTime)
          : null;
      phaseLabel = st.label || `#${idx + 1}`;
    }
  }
  return {
    phaseIndex: Number.isFinite(phaseIndex) ? phaseIndex : null,
    phaseStartAt,
    phaseLabel,
  };
}

/**
 * @param {{ mode?: string, taskId?: string, template?: object }} opts
 */
/** Task modal wallet list cache + group filter */
let taskModalWalletCache = [];
let taskModalPreselect = null;
let taskGroupFilter = "all";

async function openTaskModal(opts = {}) {
  const mode = opts.mode || "create";
  taskModalMode = mode;
  taskModalEditId = opts.taskId || null;
  if (opts.kind === "scatter" || opts.kind === "os") {
    taskModalKind = opts.kind;
  } else if (opts.taskId) {
    const existing = findAnyTask(opts.taskId);
    taskModalKind = isScatterTask(existing) ? "scatter" : "os";
  } else {
    taskModalKind = "os";
  }
  setModalTitle(mode);
  applyScatterModalChrome();
  $("wizard-msg").textContent = "";
  lastLoadedPhases = null;
  taskGroupFilter = "all";
  taskWlAddresses = null;
  taskWlFilterActive = false;

  let pref = {
    name: "",
    slug: "",
    quantity: 1,
    gasMode: "auto",
    gasLimit: 250000,
    phaseIndex: null,
    chainOverride: "auto",
    wallets: null,
    filterBalance: true,
  };

  if (opts.template) {
    pref = { ...pref, ...opts.template };
  }

  if ((mode === "edit" || mode === "duplicate") && opts.taskId) {
    const src = findAnyTask(opts.taskId);
    if (src) {
      pref = {
        name: mode === "duplicate" ? `Copy of ${src.name}`.slice(0, 64) : src.name,
        slug: src.slug,
        quantity: src.quantity,
        gasMode: src.gasMode || "auto",
        gasLimit: src.gasLimit || 250000,
        phaseIndex: src.phaseIndex,
        chainOverride: src.chainOverride || "auto",
        useFlashbots: !!src.useFlashbots,
        wallets: [...(src.wallets || [])],
        phaseStartAt: src.phaseStartAt,
        phaseLabel: src.phaseLabel,
        filterBalance: src.filterBalance !== false,
        // preserve mint fields 13/14/16 on edit (do not wipe)
        priorityFeeGwei: src.priorityFeeGwei || "",
        atTime: src.atTime || "",
        walletQuantities: src.walletQuantities
          ? { ...src.walletQuantities }
          : null,
        skipEstimateOnOpen: !!src.skipEstimateOnOpen,
        autoForward: !!src.autoForward,
        forwardTo: src.forwardTo || "",
      };
    }
  }

  if ($("task-name")) $("task-name").value = pref.name || "";
  if ($("wizard-slug")) $("wizard-slug").value = pref.slug || "";
  if ($("wizard-qty")) $("wizard-qty").value = String(pref.quantity || 1);
  if ($("task-gas-mode")) $("task-gas-mode").value = pref.gasMode || "auto";
  if ($("task-gas-limit")) $("task-gas-limit").value = String(pref.gasLimit || 250000);
  if ($("task-chain")) $("task-chain").value = pref.chainOverride || "auto";
  if ($("task-send-mode"))
    $("task-send-mode").value = pref.useFlashbots ? "flashbots" : "public";
  if ($("task-filter-balance")) $("task-filter-balance").checked = pref.filterBalance !== false;
  if ($("task-skip-est")) {
    $("task-skip-est").closest("label").hidden = taskModalKind === "scatter";
    $("task-skip-est").checked = taskModalKind === "scatter" || !!pref.skipEstimateOnOpen;
  }
  if ($("task-prio")) $("task-prio").value = pref.priorityFeeGwei || "";
  if ($("task-at")) $("task-at").value = pref.atTime || "";
  if ($("task-auto-forward")) $("task-auto-forward").checked = !!pref.autoForward;
  if ($("task-forward-to")) $("task-forward-to").value = pref.forwardTo || "";
  syncTaskForwardUi();
  if ($("task-per-wallet-qty")) {
    $("task-per-wallet-qty").checked = !!(pref.walletQuantities && Object.keys(pref.walletQuantities).length);
    syncTaskPerWalletQtyUi();
  }
  window.__taskQtyPref = pref.walletQuantities || null;
  if ($("wizard-phase")) {
    $("wizard-phase").innerHTML = `<option value="">— auto (recommended) —</option>`;
    if (pref.phaseIndex != null) {
      const opt = document.createElement("option");
      opt.value = String(pref.phaseIndex);
      opt.textContent = `#${pref.phaseIndex + 1}`;
      $("wizard-phase").appendChild(opt);
      $("wizard-phase").value = String(pref.phaseIndex);
    }
  }
  if ($("phase-hint")) $("phase-hint").textContent = "";
  syncTaskGasUi();
  show($("task-modal"));
  trapFocus($("task-modal"));
  if (!walletMetaLoaded) await loadWalletMeta();
  renderTaskGroupButtons();
  await loadTaskModalWallets(pref.wallets);
}

function closeTaskModal() {
  hide($("task-modal"));
  releaseFocus($("task-modal"));
  taskModalMode = "create";
  taskModalEditId = null;
}

async function loadTaskModalWallets(preselect) {
  const box = $("task-wallet-list");
  if (!box) return;
  try {
    const list = await invoke("list_wallets");
    taskModalWalletCache = list || [];
    vaultAddrSet = new Set(list.map((w) => String(w.address).toLowerCase()));
    taskModalPreselect = preselect;
    taskModalSeeded = false; // fresh modal load → allow one seed
    renderTaskModalWalletList();
    // After loading wallets, try auto-loading WL for the current slug.
    autoLoadWlForSlug();
  } catch (e) {
    box.textContent = String(e);
  }
}

/** Debounced slug → WL auto-load. When the user enters a collection slug that
 *  has saved WL check results, marks WL-eligible wallets with a [WL] tag and
 *  pre-selects them. Does NOT hide non-WL wallets by default — click the badge
 *  to toggle WL-only filtering. */
let wlDebounce = null;
function autoLoadWlForSlug() {
  const slug = ($("wizard-slug")?.value || "").trim();
  if (!slug) {
    taskWlAddresses = null;
    taskWlFilterActive = false;
    updateWlBadge(0);
    return;
  }
  clearTimeout(wlDebounce);
  wlDebounce = setTimeout(async () => {
    try {
      const addrs = await invoke("load_wl_for_slug", { slug });
      if (addrs && addrs.length > 0) {
        taskWlAddresses = new Set(addrs.map((a) => a.toLowerCase()));
        taskWlFilterActive = false; // default: show all wallets, just tag WL ones
        taskModalSeeded = false; // force re-seed: pre-select only WL
        taskGroupFilter = "all";
        $("task-group-filter")
          ?.querySelectorAll(".btn-group-filter")
          .forEach((b) => {
            b.classList.toggle("is-active", b.dataset.groupFilter === "all");
          });
        taskPicker.setCard("all");
        renderTaskModalWalletList();
        updateWlBadge(addrs.length);
      } else {
        taskWlAddresses = null;
        taskWlFilterActive = false;
        updateWlBadge(0);
      }
    } catch (e) {
      console.warn("WL auto-load failed", e);
    }
  }, 500);
}

/** Update the WL badge: shows count + toggles WL-only filter on click. */
function updateWlBadge(count) {
  const badge = $("task-wl-badge");
  if (!badge) return;
  if (count > 0) {
    badge.textContent = taskWlFilterActive
      ? `WL: ${count} (click to show all)`
      : `WL: ${count} (click for WL only)`;
    badge.classList.remove("hidden");
    badge.style.cursor = "pointer";
  } else {
    badge.classList.add("hidden");
  }
}

$("task-wl-badge")?.addEventListener("click", () => {
  if (!taskWlAddresses || taskWlAddresses.size === 0) return;
  taskWlFilterActive = !taskWlFilterActive;
  // Switching to WL-only re-seeds: the selection becomes exactly the eligible
  // wallets, which is the whole point of the toggle.
  if (taskWlFilterActive) taskModalSeeded = false;
  renderTaskModalWalletList();
  updateWlBadge(taskWlAddresses.size);
});

$("wizard-slug")?.addEventListener("input", () => {
  // Only auto-load if wallets are already cached (modal is open)
  if (taskModalWalletCache.length) autoLoadWlForSlug();
});

/** True once the modal's initial selection has been seeded, so an intentional
 * "deselect all" is NOT re-seeded back to all on the next render. */
let taskModalSeeded = false;
/** Set of WL-eligible addresses (lowercase) loaded from saved WL check results
 * for the current slug. When non-null, the wallet list is filtered to show only
 * these addresses and they are pre-selected. */
let taskWlAddresses = null;
/** When true, only WL-eligible wallets are shown in the task modal list.
 *  Toggled by clicking the WL badge. Default false so public mints can select all. */
let taskWlFilterActive = false;

function syncTaskPerWalletQtyUi() {
  const on = $("task-per-wallet-qty")?.checked;
  const wrap = $("task-qty-map-wrap");
  if (!wrap) return;
  if (on) {
    show(wrap);
    renderTaskQtyMap();
  } else hide(wrap);
}

function renderTaskQtyMap() {
  const box = $("task-qty-map");
  if (!box) return;
  const defQty = Math.max(1, Number($("wizard-qty")?.value) || 1);
  const pref = window.__taskQtyPref || {};
  const wallets = selectedTaskWallets();
  box.innerHTML = "";
  for (const a of wallets) {
    const row = document.createElement("div");
    row.className = "task-qty-map-row";
    const k = addrKey(a);
    const val = pref[k] ?? pref[a] ?? defQty;
    row.innerHTML = `<span class="mono">${escapeHtml(shortAddr(a))}</span>
      <input type="number" min="1" max="50" class="task-qty-input" data-addr="${escapeHtml(a)}" value="${val}" />`;
    box.appendChild(row);
  }
}

function collectTaskWalletQuantities() {
  if (!$("task-per-wallet-qty")?.checked) return null;
  const defQty = Math.max(1, Number($("wizard-qty")?.value) || 1);
  const m = {};
  document.querySelectorAll(".task-qty-input").forEach((inp) => {
    const a = inp.dataset.addr;
    const q = Math.max(1, Number(inp.value) || defQty);
    m[addrKey(a)] = q;
  });
  return Object.keys(m).length ? m : null;
}

/**
 * The mint wizard's wallet list. Spends, so on a large vault it opens with
 * nothing ticked; a hand-off from the Wallets page or a WL result seeds it.
 */
const taskPicker = createWalletPicker({
  boxId: "task-wallet-list",
  allCbId: "task-wallets-all",
  spends: true,
  extra: (w) =>
    taskWlAddresses && taskWlAddresses.has(addrKey(w.address))
      ? ` <span class="wl-tag" title="WL eligible">WL</span>`
      : "",
  onChange: () => {
    if ($("task-per-wallet-qty")?.checked) renderTaskQtyMap();
  },
});

function renderTaskModalWalletList() {
  // WL-only is a third axis on top of the picker's card and search filters, so
  // it narrows the list handed in rather than fighting them.
  const list = (taskModalWalletCache || []).filter(
    (w) =>
      !taskWlFilterActive ||
      !taskWlAddresses ||
      taskWlAddresses.has(addrKey(w.address))
  );
  const o = {};
  // Seeded exactly once per modal open (or per WL result). Re-seeding on every
  // render is what made "deselect all" bounce straight back to all.
  if (!taskModalSeeded) {
    taskModalSeeded = true;
    o.reseed = true;
    if (taskWlAddresses && taskWlAddresses.size > 0) {
      o.preselect = list
        .filter((w) => taskWlAddresses.has(addrKey(w.address)))
        .map((w) => w.address);
    } else if (taskModalPreselect != null) {
      o.preselect = taskModalPreselect;
    }
  }
  taskPicker.setWallets(list, o);
  if ($("task-per-wallet-qty")?.checked) renderTaskQtyMap();
}

$("task-per-wallet-qty")?.addEventListener("change", syncTaskPerWalletQtyUi);

// Scoped to the modal's own row of buttons: the WL page has an identical row,
// and a document-wide binder made each page's "All" clear the other's.
$("task-group-filter")
  ?.querySelectorAll(".btn-group-filter")
  .forEach((btn) => {
    btn.addEventListener("click", () => {
      taskGroupFilter = btn.dataset.groupFilter || "all";
      $("task-group-filter")
        .querySelectorAll(".btn-group-filter")
        .forEach((b) => b.classList.toggle("is-active", b === btn));
      // Any group button (including "All") means "run with exactly these":
      // the selection is replaced, never silently merged.
      taskPicker.setCardSelection(taskGroupFilter);
    });
  });

function selectedTaskWallets() {
  return taskPicker.selected();
}

function statusPillClass(disp) {
  if (disp === "running") return "auth";
  if (disp === "queued") return "sent";
  if (disp === "done") return "ok";
  if (disp === "error") return "fail";
  if (disp === "blocked") return "fail";
  return "ok";
}

/** Unstick task cards after run ends (zombie running / mintStopping). */
function reconcileTaskRunState() {
  let dirtyOs = false;
  let dirtySc = false;
  for (const tk of mintTasks) {
    if (tk.status === "running" && tk.id !== activeTaskId) {
      tk.status = "ready";
      tk.updatedAt = nowMs();
      dirtyOs = true;
    }
  }
  for (const tk of scatterTasks) {
    if (tk.status === "running" && tk.id !== activeTaskId) {
      tk.status = "ready";
      tk.updatedAt = nowMs();
      dirtySc = true;
    }
  }
  if (activeTaskId && !findAnyTask(activeTaskId)) {
    activeTaskId = null;
    dirtyOs = true;
  }
  if (mintStopping && !activeTaskId) {
    mintStopping = false;
    dirtyOs = true;
  }
  if (dirtyOs) schedulePersistTasks();
  if (dirtySc) schedulePersistScatterTasks();
}

function removeTaskById(id) {
  const beforeOs = mintTasks.length;
  mintTasks = mintTasks.filter((x) => x.id !== id);
  scatterTasks = scatterTasks.filter((x) => x.id !== id);
  taskQueue = taskQueue.filter((q) => q !== id);
  if (mintTasks.length !== beforeOs) schedulePersistTasks();
  else schedulePersistScatterTasks();
}

function renderTaskList() {
  paintTaskList("task-list", mintTasks, t("tasks.empty") || "No tasks yet — create one.");
}

function renderScatterTaskList() {
  paintTaskList(
    "scatter-task-list",
    scatterTasks,
    t("scatter.empty") || "No Scatter tasks yet — create one."
  );
}

function paintTaskList(listId, tasks, emptyText) {
  const list = $(listId);
  if (!list) return;
  reconcileTaskRunState();
  list.innerHTML = "";
  updateQueueBar();
  if (!tasks.length) {
    list.innerHTML = `<div class="empty-tasks muted">${escapeHtml(emptyText)}</div>`;
    ensureCountdownTimer();
    return;
  }
  for (const task of tasks) {
    const card = document.createElement("div");
    const disp = taskDisplayStatus(task);
    const reasons = computeBlockReasons(task);
    const isActiveRun = task.id === activeTaskId;
    const canStart =
      !isActiveRun &&
      disp !== "running" &&
      disp !== "queued" &&
      disp !== "blocked" &&
      task.status !== "running";
    // Only lock edit/delete while THIS task is the live run or queued — not zombie "running"
    const busy = isActiveRun || task.status === "queued";
    card.className =
      "task-card" +
      (isActiveRun ? " is-running" : "") +
      (disp === "blocked" ? " is-blocked" : "") +
      (disp === "queued" ? " is-queued" : "");
    card.dataset.taskId = task.id;
    const phase =
      task.phaseIndex == null ? "auto" : `#${task.phaseIndex + 1}`;
    const chain = task.chainOverride || "auto";
    const gasLabel =
      task.gasMode === "manual" && task.gasLimit
        ? `gas ${task.gasLimit}`
        : "gas auto";
    const prioLab = task.priorityFeeGwei
      ? `prio ${task.priorityFeeGwei}`
      : "prio auto";
    const fbLab = task.useFlashbots ? "FB" : "";
    const atLab = task.atTime ? `at ${String(task.atTime).slice(0, 16)}` : "";
    const cd = formatCountdown(task.phaseStartAt);
    const qPos = taskQueue.indexOf(task.id);
    const qBadge =
      qPos >= 0
        ? `<span class="badge accent-badge">Q${qPos + 1}</span>`
        : "";
    const blockLine =
      disp === "blocked" && reasons.length
        ? `<div class="task-card-block">${escapeHtml(reasons[0])}</div>`
        : "";
    card.innerHTML = `
      <div class="task-card-main">
        <div class="task-card-title">
          <span>${escapeHtml(task.name)}</span>
          <span class="status-pill status-${statusPillClass(disp)}">${escapeHtml(
            disp
          )}</span>
          ${qBadge}
          <span class="badge muted-badge task-countdown" data-start="${
            task.phaseStartAt != null ? task.phaseStartAt : ""
          }">${escapeHtml(cd)}</span>
          <span class="badge muted-badge">${escapeHtml(gasLabel)}</span>
          <span class="badge muted-badge">${escapeHtml(prioLab)}</span>
          ${fbLab ? `<span class="badge accent-badge" title="Flashbots bundle">${escapeHtml(fbLab)}</span>` : ""}
          ${atLab ? `<span class="badge muted-badge">${escapeHtml(atLab)}</span>` : ""}
        </div>
        <div class="task-card-meta">
          ${escapeHtml(task.slug)} · ${task.wallets.length} wallet(s) · phase ${phase}${
            task.phaseLabel ? ` (${escapeHtml(task.phaseLabel)})` : ""
          } · chain ${escapeHtml(chain)} · qty ${task.quantity}${
            task.walletQuantities ? " · per-wallet qty" : ""
          }${task.useFlashbots ? " · Flashbots" : ""}${
            task.autoForward && isEthAddress(task.forwardTo)
              ? ` · → ${escapeHtml(shortAddr(task.forwardTo))}`
              : ""
          }
        </div>
        ${blockLine}
      </div>
      <div class="task-card-actions">
        <button type="button" class="primary btn-task-start" data-id="${escapeHtml(task.id)}" ${
          canStart ? "" : "disabled"
        } title="${escapeHtml(reasons[0] || "")}">${escapeHtml(t("tasks.start"))}</button>
        <button type="button" class="btn-task-remaining" data-id="${escapeHtml(task.id)}" ${
          canStart ? "" : "disabled"
        }>${escapeHtml(t("tasks.mintRemaining") || "Mint remaining")}</button>
        <button type="button" class="btn-task-forward" data-id="${escapeHtml(task.id)}" ${
          busy || !isEthAddress(task.forwardTo) ? "disabled" : ""
        }>${escapeHtml(t("tasks.forwardNow") || "Forward now")}</button>
        <button type="button" class="btn-task-edit" data-id="${escapeHtml(task.id)}" ${
          busy ? "disabled" : ""
        }>${escapeHtml(t("tasks.edit") || "Edit")}</button>
        <button type="button" class="btn-task-dup" data-id="${escapeHtml(task.id)}" ${
          busy ? "disabled" : ""
        }>${escapeHtml(t("tasks.duplicate") || "Dup")}</button>
        <button type="button" class="danger-btn btn-task-del" data-id="${escapeHtml(task.id)}" ${
          busy ? "disabled" : ""
        }>${escapeHtml(t("tasks.delete") || "Delete")}</button>
      </div>`;
    list.appendChild(card);
  }
  list.querySelectorAll(".btn-task-start").forEach((btn) => {
    btn.addEventListener("click", () => requestStartTask(btn.dataset.id));
  });
  list.querySelectorAll(".btn-task-remaining").forEach((btn) => {
    btn.addEventListener("click", () => requestMintRemaining(btn.dataset.id));
  });
  list.querySelectorAll(".btn-task-forward").forEach((btn) => {
    btn.addEventListener("click", () => requestForwardNow(btn.dataset.id));
  });
  list.querySelectorAll(".btn-task-edit").forEach((btn) => {
    btn.addEventListener("click", () =>
      openTaskModal({ mode: "edit", taskId: btn.dataset.id })
    );
  });
  list.querySelectorAll(".btn-task-dup").forEach((btn) => {
    btn.addEventListener("click", () =>
      openTaskModal({ mode: "duplicate", taskId: btn.dataset.id })
    );
  });
  list.querySelectorAll(".btn-task-del").forEach((btn) => {
    btn.addEventListener("click", () => {
      const id = btn.dataset.id;
      if (id === activeTaskId) {
        showToast(
          t("tasks.delWhileRun") || "Stop the running mint first, then delete",
          "warn"
        );
        return;
      }
      const tk = findAnyTask(id);
      // Unstick zombie running before remove
      if (tk && tk.status === "running") tk.status = "ready";
      removeTaskById(id);
      renderTaskLists();
    });
  });
  ensureCountdownTimer();
  syncMissionControlActions();
}

function updateQueueBar() {
  const bar = $("task-queue-bar");
  const lab = $("task-queue-label");
  if (!bar || !lab) return;
  if (!taskQueue.length && !activeTaskId) {
    hide(bar);
    return;
  }
  show(bar);
  const parts = [];
  if (activeTaskId) {
    const a = findAnyTask( activeTaskId);
    parts.push(`${t("tasks.running") || "Running"}: ${a?.name || activeTaskId}`);
  }
  if (taskQueue.length) {
    parts.push(`${t("tasks.queued") || "Queued"}: ${taskQueue.length}`);
  }
  lab.textContent = parts.join(" · ");
}

$("btn-create-task")?.addEventListener("click", () =>
  openTaskModal({ mode: "create", kind: "os" })
);
$("btn-create-scatter-task")?.addEventListener("click", () =>
  openTaskModal({ mode: "create", kind: "scatter" })
);
$("btn-scatter-stop")?.addEventListener("click", () => $("btn-mint-stop")?.click());
$("task-modal-cancel")?.addEventListener("click", closeTaskModal);
$("task-modal")?.addEventListener("click", (e) => {
  if (e.target === $("task-modal")) closeTaskModal();
});
$("task-gas-mode")?.addEventListener("change", syncTaskGasUi);
$("task-wallets-all")?.addEventListener("change", (e) => {
  taskPicker.selectAll(!!e.target.checked);
});
$("btn-clear-queue")?.addEventListener("click", () => {
  for (const id of taskQueue) {
    const tk = findAnyTask( id);
    if (tk && tk.status === "queued") tk.status = "ready";
  }
  taskQueue = [];
  renderTaskList();
  appendMintLog(t("tasks.queueCleared") || "Queue cleared");
});

$("task-template")?.addEventListener("change", (e) => {
  const key = e.target.value;
  e.target.value = "";
  if (!key || !TASK_TEMPLATES[key]) return;
  openTaskModal({ mode: "create", template: { ...TASK_TEMPLATES[key] } });
});

$("task-auto-forward")?.addEventListener("change", syncTaskForwardUi);

$("task-modal-save")?.addEventListener("click", () => {
  const slug = $("wizard-slug").value.trim();
  const name = ($("task-name").value.trim() || slug || `task-${taskIdSeq}`).slice(0, 64);
  const wallets = selectedTaskWallets();
  if (!slug) {
    $("wizard-msg").textContent = "Slug required";
    return;
  }
  if (!wallets.length) {
    $("wizard-msg").textContent = "Select at least one wallet";
    return;
  }
  const gasMode = $("task-gas-mode")?.value === "manual" ? "manual" : "auto";
  let gasLimit = null;
  if (gasMode === "manual") {
    gasLimit = Math.max(21000, Number($("task-gas-limit")?.value) || 250000);
  }
  const { phaseIndex, phaseStartAt, phaseLabel } = phaseMetaFromSelection();
  const base = {
    name,
    slug,
    source: taskModalKind === "scatter" ? "scatter" : "os",
    wallets,
    phaseIndex,
    quantity: Math.max(1, Number($("wizard-qty").value) || 1),
    gasMode,
    gasLimit,
    chainOverride: $("task-chain").value || "auto",
    useFlashbots: $("task-send-mode")?.value === "flashbots",
    phaseStartAt,
    phaseLabel,
    filterBalance: $("task-filter-balance")?.checked !== false,
    explicitGasMode: true,
    skipEstimateOnOpen: !!$("task-skip-est")?.checked,
    priorityFeeGwei: ($("task-prio")?.value || "").trim(),
    atTime: ($("task-at")?.value || "").trim(),
    walletQuantities: collectTaskWalletQuantities(),
    autoForward: !!$("task-auto-forward")?.checked,
    forwardTo: ($("task-forward-to")?.value || "").trim(),
    updatedAt: nowMs(),
  };

  const targetList = taskModalKind === "scatter" ? scatterTasks : mintTasks;
  if (taskModalMode === "edit" && taskModalEditId) {
    const idx = targetList.findIndex((x) => x.id === taskModalEditId);
    if (idx >= 0) {
      const prev = targetList[idx];
      if (prev.status === "running" || prev.status === "queued") {
        $("wizard-msg").textContent = "Cannot edit while running/queued";
        return;
      }
      targetList[idx] = normalizeTask({
        ...prev,
        ...base,
        id: prev.id,
        createdAt: prev.createdAt,
        status: prev.status === "done" || prev.status === "error" ? "ready" : prev.status,
      });
    }
  } else {
    targetList.unshift(
      normalizeTask({
        ...base,
        id: newTaskId(),
        status: "ready",
        createdAt: nowMs(),
      })
    );
  }
  if (taskModalKind === "scatter") schedulePersistScatterTasks();
  else schedulePersistTasks();
  closeTaskModal();
  renderTaskLists();
  $("wizard-msg").textContent = "";
});

// —— Mint phases picker (in create-task modal) ——
$("btn-load-phases")?.addEventListener("click", async () => {
  const slug = $("wizard-slug").value.trim();
  if (!slug) {
    $("wizard-msg").textContent = "Enter collection slug first";
    return;
  }
  $("btn-load-phases").disabled = true;
  $("phase-hint").textContent = "Loading phases…";
  try {
    const cmd = taskModalKind === "scatter" ? "list_scatter_lists" : "list_drop_phases";
    const r = await invoke(cmd, { slug });
    lastLoadedPhases = r;
    const prev = $("wizard-phase")?.value;
    fillPhaseSelect(r.stages, r.recommendedIndex, prev === "" ? null : prev);
    const n = r.stages?.length || 0;
    $("phase-hint").textContent = `${r.name} · ${r.chain} · ${n} ${
      taskModalKind === "scatter" ? "list(s)" : "phase(s)"
    } · recommended #${(r.recommendedIndex ?? 0) + 1}`;
    if (!$("task-name").value.trim()) $("task-name").value = r.slug || slug;
    if (taskModalKind === "scatter" && r.chain) {
      if ($("task-chain")) $("task-chain").value = r.chain;
      $("phase-hint").textContent += ` · contract ${r.address || ""}`;
      const rec =
        r.stages?.find((s) => s.recommended) ||
        r.stages?.[r.recommendedIndex ?? 0];
      const start = rec?.startTime != null ? Number(rec.startTime) : 0;
      if (start > 0) {
        const iso = new Date(start * 1000).toISOString();
        if ($("task-at") && !$("task-at").value.trim()) $("task-at").value = iso;
        const left = start - Math.floor(Date.now() / 1000);
        if (left > 0) {
          const h = Math.floor(left / 3600);
          const m = Math.floor((left % 3600) / 60);
          $("phase-hint").textContent += ` · unlocks in ${h}h ${String(m).padStart(2, "0")}m (${iso})`;
        } else {
          $("phase-hint").textContent += ` · already open (${iso})`;
        }
      }
    }
    $("wizard-msg").textContent =
      taskModalKind === "scatter" ? "Lists loaded" : "Phases loaded";
  } catch (e) {
    $("phase-hint").textContent = "";
    $("wizard-msg").textContent = String(e);
  } finally {
    $("btn-load-phases").disabled = false;
  }
});

// —— Mint Wizard (Tasks) — virtualized rows ——
const mintRows = new Map();
let mintRowOrder = [];
/** Active status filter: all | ok | fail | sent | wait */
let mintFilter = "all";
/** `mintRowOrder` narrowed by `mintFilter` — this is what the table renders. */
let mintViewOrder = [];

/**
 * Bucket a wallet status for the filter chips and the run counters.
 * One definition, so "STOP is not a failure" can't drift between the two.
 */
function mintStatusBucket(status) {
  const st = String(status || "WAIT").toUpperCase();
  if (st.includes("CONFIRM") || st === "OK") return "ok";
  // A stopped wallet is an operator action — it counts with the unfinished.
  if (st.includes("CANCEL")) return "wait";
  if (st.includes("FAIL")) return "fail";
  if (st.includes("SENT") || st.includes("PEND")) return "sent";
  return "wait";
}

function ensureMintRow(addr) {
  const key = addr || "_";
  if (mintRows.has(key)) return mintRows.get(key);
  const row = { address: addr || "-", status: "WAIT", detail: "", tx: "", error: "" };
  mintRows.set(key, row);
  mintRowOrder.push(key);
  return row;
}

/** Map wallet status → pill badge class + short label (ref-style chips). */
function statusBadge(status) {
  const raw = String(status || "WAIT");
  const st = raw.toUpperCase();
  let kind = "wait";
  let label = raw;
  if (st.includes("CONFIRM") || st === "OK") {
    kind = "ok";
    label = "OK";
  } else if (st.includes("DRY")) {
    kind = "dry";
    label = "DRY";
  } else if (st.includes("CANCEL") || st === "STOP" || st === "STOPPED") {
    // Stop is an operator action, not a failure — never paint it as FAILED.
    kind = "stop";
    label = "STOP";
  } else if (st.includes("FAIL")) {
    kind = "fail";
    label = "FAIL";
  } else if (st.includes("SENT") || st.includes("PEND")) {
    kind = "sent";
    label = "SENT";
  } else if (st.includes("CHECK_PHASE")) {
    kind = "check";
    label = "PHASE";
  } else if (st.includes("CHECK_NONCE")) {
    kind = "check";
    label = "NONCE";
  } else if (st.includes("CHECK_BALANCE")) {
    kind = "check";
    label = "BAL";
  } else if (st.includes("AUTH")) {
    kind = "auth";
    label = "AUTH";
  } else if (st.includes("CALL") || st.includes("DATA") || st.includes("SIM")) {
    kind = "data";
    label = st.includes("SIM") ? "SIM" : "DATA";
  } else if (st.includes("WAIT")) {
    kind = "wait";
    label = "WAIT";
  }
  return { kind, label };
}

function paintMintRow(i) {
  const key = mintViewOrder[i];
  const row = mintRows.get(key);
  const tr = document.createElement("tr");
  tr.style.height = ROW_H + "px";
  if (!row) return tr;
  const badge = statusBadge(row.status);
  let txCell = "—";
  if (row.tx) {
    const url = explorerTxUrlLocal(lastMintChain, row.tx);
    txCell = `<a class="mono" href="${escapeHtml(url)}" target="_blank" rel="noopener">${escapeHtml(shortAddr(row.tx))}</a>`;
  }
  // Rows are single-line by contract (the virtual scroller assumes ROW_H), so
  // long text lives in `title` and one click copies it in full.
  tr.innerHTML = `<td class="mono addr-copy" data-copy="${escapeHtml(row.address)}" title="${escapeHtml(row.address)} — ${escapeHtml(t("wallets.clickCopy"))}">${escapeHtml(shortAddr(row.address))}</td>
    <td><span class="status-pill status-${badge.kind}">${escapeHtml(badge.label)}</span></td>
    <td class="muted cell-clip" title="${escapeHtml(row.detail || "")}">${escapeHtml(row.detail || "")}</td>
    <td>${txCell}</td>
    <td class="error cell-clip" data-copy="${escapeHtml(row.error || "")}" title="${escapeHtml(row.error || "")}">${escapeHtml(row.error || "")}</td>`;
  return tr;
}

/** Recompute `mintViewOrder` from the active filter. */
function applyMintView() {
  mintViewOrder =
    mintFilter === "all"
      ? mintRowOrder
      : mintRowOrder.filter((k) => {
          const r = mintRows.get(k);
          return r && mintStatusBucket(r.status) === mintFilter;
        });
}

/** Refresh the counts + pressed state on the mint filter chips. */
function renderMintFilterChips() {
  const box = $("mint-filters");
  if (!box) return;
  const c = countMintStatuses();
  // Nothing to filter before the first run — don't park five zeroes on screen.
  box.classList.toggle("hidden", c.total === 0);
  const counts = { all: c.total, ok: c.ok, fail: c.fail, sent: c.sent, wait: c.wait };
  box.querySelectorAll(".mint-chip").forEach((btn) => {
    const k = btn.dataset.mintFilter || "all";
    const n = counts[k] ?? 0;
    const el = btn.querySelector(".chip-n");
    if (el) el.textContent = String(n);
    btn.classList.toggle("is-empty", n === 0 && k !== "all");
    const on = k === mintFilter;
    btn.classList.toggle("is-on", on);
    btn.setAttribute("aria-pressed", String(on));
  });
}

function renderMintTable() {
  const wrap = $("mint-table-wrap");
  const tb = $("mint-tbody");
  if (!tb) return;
  bindVirtualScroll("mint-table-wrap", scheduleMintTableRender);
  applyMintView();
  renderMintFilterChips();
  if (!mintRowOrder.length) {
    tb.innerHTML = "";
    return;
  }
  if (!mintViewOrder.length) {
    tb.innerHTML = `<tr><td colspan="5" class="muted">${escapeHtml(t("mint.noMatch"))}</td></tr>`;
    return;
  }
  paintVirtualTbody(wrap, tb, mintViewOrder.length, paintMintRow);
}

// Finding the 3 failures among 200 confirmed rows was a scroll hunt in an
// 11-row window; the chips make it one click.
document.querySelectorAll("#mint-filters .mint-chip").forEach((btn) => {
  btn.addEventListener("click", () => {
    mintFilter = btn.dataset.mintFilter || "all";
    // The row set changed under the viewport — start from the top.
    const wrap = $("mint-table-wrap");
    if (wrap) wrap.scrollTop = 0;
    renderMintTable();
    renderMcTable();
  });
});

/** One delegated handler: click an address or an error cell → copy it whole. */
async function copyCellClick(e) {
  const cell = e.target.closest("td[data-copy]");
  if (!cell) return;
  const text = cell.dataset.copy || "";
  if (!text.trim()) return;
  const label = /^0x[0-9a-fA-F]{40}$/.test(text.trim())
    ? shortAddr(text)
    : text.length > 40
      ? text.slice(0, 40) + "…"
      : text;
  try {
    await navigator.clipboard.writeText(text);
    showToast(`${label} ${t("wallets.copied")}`, "ok");
  } catch {
    showToast(t("wallets.copyFail"), "warn");
  }
}
$("mint-table-wrap")?.addEventListener("click", copyCellClick);
$("mc-table-wrap")?.addEventListener("click", copyCellClick);

// Clicking the "filter: fail" note in Mission Control clears the filter.
$("mc-table-wrap")?.addEventListener("click", (e) => {
  if (!e.target.closest(".mc-filter-note")) return;
  mintFilter = "all";
  renderMintTable();
  renderMcTable();
});

function scheduleMintTableRender() {
  if (mintRenderScheduled) return;
  mintRenderScheduled = true;
  requestAnimationFrame(() => {
    mintRenderScheduled = false;
    renderMintTable();
  });
}

/**
 * Classify mint log line → { kind, emoji } for color + scanability.
 * Kinds: start|auth|ok|fail|wait|phase|gas|proxy|sim|send|info|warn|export
 */
function classifyMintLogLine(text) {
  const s = String(text || "");
  const l = s.toLowerCase();

  // Success summaries first — "0 fail" must NOT look like an error
  if (
    /^\[?done\]?/i.test(l.trim()) ||
    l.includes("done:") ||
    l.includes("task «") && l.includes("finished") ||
    l.includes("task \"") && l.includes("finished") ||
    /\b\d+\s*ok\b/.test(l) && /\b0\s*fail/.test(l)
  ) {
    // real failure summary: "0 ok · 5 fail" or "Done: 0 ok"
    if (/\b0\s*ok\b/.test(l) && /\b[1-9]\d*\s*fail/.test(l)) {
      return { kind: "fail", emoji: "❌" };
    }
    if (/\b[1-9]\d*\s*ok\b/.test(l) || l.includes("finished") || l.includes("0 fail")) {
      return { kind: "ok", emoji: "✅" };
    }
  }

  if (
    l.includes("error:") ||
    l.includes(" error") ||
    l.startsWith("error") ||
    l.includes("failed to") ||
    l.includes("pre-flight fail") ||
    l.includes("preflight fail") ||
    l.includes("low balance") ||
    l.includes("insufficient") ||
    l.includes("abort") ||
    l.includes("cannot start") ||
    l.includes("blocked") ||
    // "fail" only if not a zero-fail summary
    (/\bfail(ed|ure)?\b/.test(l) && !/\b0\s*fail/.test(l) && !/\bok\b.*\bfail/.test(l))
  ) {
    return { kind: "fail", emoji: "❌" };
  }
  if (
    l.includes("warn") ||
    l.includes("retry") ||
    l.includes("re-auth") ||
    // Word-bounded: plain `includes("401")` matched the countdown line
    // "199401s until phase open" and painted it as a warning.
    /\b401\b/.test(l) ||
    l.includes("down") ||
    l.includes("stop") ||
    l.includes("cancel") ||
    l.includes("queued")
  ) {
    return { kind: "warn", emoji: "⚠️" };
  }
  if (
    l.includes("waiting for phase") ||
    l.includes("until phase open") ||
    l.includes("scheduled mint")
  ) {
    return { kind: "wait", emoji: "⏳" };
  }
  if (
    l.includes("authenticat") ||
    l.includes("auth:") ||
    l.includes("siwe") ||
    l.includes("cached ok") ||
    (/\bok\s*\(\d+\s*ms\)/i.test(s) && (l.includes("0x") || l.includes("via ")))
  ) {
    // wallet auth success lines → green check; "Authenticating..." stays key
    if (/\bok\b/i.test(s) && !l.includes("authenticating")) {
      return { kind: "ok", emoji: "✅" };
    }
    return { kind: "auth", emoji: "🔑" };
  }
  if (
    l.includes("pre-flight ok") ||
    l.includes("preflight ok") ||
    l.includes("estimate_gas ok") ||
    l.includes("sim ") ||
    l.includes("pre-flight") ||
    l.includes("est gas")
  ) {
    return { kind: "sim", emoji: "🧪" };
  }
  if (
    l.includes("tx") &&
    (l.includes("sent") || l.includes("hash") || l.includes("0x")) &&
    !l.includes("failed")
  ) {
    // only if looks like send path
    if (l.includes("sent") || l.includes("broadcast") || l.includes("confirm")) {
      return { kind: "send", emoji: "🚀" };
    }
  }
  if (l.includes("--- checklist") || l.trim().startsWith("✓") || l.trim().startsWith("!")) {
    return l.trim().startsWith("!")
      ? { kind: "warn", emoji: "⚠️" }
      : { kind: "ok", emoji: "✅" };
  }
  if (
    l.includes("confirm") ||
    l.includes("finished") ||
    (l.includes("auth:") && l.includes("ok"))
  ) {
    return { kind: "ok", emoji: "✅" };
  }
  if (
    l.includes("proxy") ||
    l.includes("probing proxies")
  ) {
    return { kind: "proxy", emoji: "🌐" };
  }
  if (
    l.includes("balance") ||
    l.includes("nonce") ||
    l.includes("gas:") ||
    l.includes("priority") ||
    l.includes("fee")
  ) {
    return { kind: "gas", emoji: "⛽" };
  }
  if (
    l.includes("phase") ||
    l.includes("collection") ||
    l.includes("drop type") ||
    l.includes("nft contract") ||
    l.includes("recommended") ||
    l.includes("selected:") ||
    l.includes("mint quantity") ||
    l.includes("fetching collection") ||
    l.includes("re-fetching")
  ) {
    return { kind: "phase", emoji: "📦" };
  }
  if (l.includes("exported") || l.includes("export")) {
    return { kind: "export", emoji: "💾" };
  }
  if (
    l.includes("starting task") ||
    l.includes("task wallets") ||
    l.includes("live (sim")
  ) {
    return { kind: "start", emoji: "▶️" };
  }
  if (l.includes(" ok") || l.includes(") ok") || l.endsWith(" ok") || l.includes(" ok (")) {
    return { kind: "ok", emoji: "✅" };
  }
  return { kind: "info", emoji: "ℹ️" };
}

/** Detailed level: show the per-wallet chatter the wallet table already covers. */
let mintLogVerbose = false;
/** How many detail lines were withheld this run — shown next to the toggle. */
let mintLogHidden = 0;

const MINT_LOG_VERBOSE_KEY = "minter_mint_log_verbose";
(function restoreMintLogLevel() {
  const el = $("mint-log-verbose");
  if (!el) return;
  try {
    mintLogVerbose = localStorage.getItem(MINT_LOG_VERBOSE_KEY) === "1";
  } catch (_) {}
  el.checked = mintLogVerbose;
  el.addEventListener("change", () => {
    mintLogVerbose = !!el.checked;
    try {
      localStorage.setItem(MINT_LOG_VERBOSE_KEY, mintLogVerbose ? "1" : "0");
    } catch (_) {}
    updateMintLogHiddenNote();
  });
})();

function updateMintLogHiddenNote() {
  const note = $("mint-log-hidden");
  if (!note) return;
  note.textContent =
    !mintLogVerbose && mintLogHidden > 0 ? t("tasks.logHidden", { n: mintLogHidden }) : "";
}

// —— Repeat collapsing (journalctl style) ——————————————————————
// Strictly-consecutive folding would barely help: the three per-wallet lines
// interleave across 83 wallets, so runs are 2-3 long. Instead the last few
// distinct shapes stay foldable, which turns the whole preparation phase into
// three rows with counters.
const LOG_FOLD_SLOTS = 8;
/** @type {{shape:string, kind:string, verbose:boolean, count:number, text:string, main:HTMLElement|null, mc:HTMLElement|null}[]} */
let recentLogRows = [];

/**
 * Reduce a line to its shape, so lines that differ only by wallet, timing or
 * amount collapse into one row with a counter instead of eighty-three rows
 * saying the same thing.
 */
function mintLogShape(text) {
  return String(text)
    .replace(/0x[0-9a-fA-F]+/g, "0x*")
    // Shortened addresses: 1321d0...4393
    .replace(/[0-9a-fA-F]{4,}\.{2,3}[0-9a-fA-F]{4,}/g, "*")
    .replace(/\d+([.,]\d+)?/g, "#")
    .trim();
}

/**
 * Only per-wallet chatter folds.
 *
 * Errors and warnings never do — two wallets failing the same way is two facts,
 * and folding them hides which wallets they were. Milestones and the countdown
 * never do either: in the last ten seconds the operator wants to watch it tick,
 * not read "Phase opens in 10s ×7".
 */
function mintLogCollapsible(kind, verbose) {
  return !!verbose && kind !== "fail" && kind !== "warn";
}

/**
 * @param {string} line
 * @param {{verbose?: boolean}} [opts] verbose lines are per-wallet chatter; the
 *   log file keeps them regardless, the UI shows them only at the detailed level
 */
function appendMintLog(line, opts = {}) {
  if (opts.verbose && !mintLogVerbose) {
    mintLogHidden++;
    updateMintLogHiddenNote();
    return;
  }
  const el = $("mint-log");
  const ts = new Date().toLocaleTimeString();
  const text = String(line ?? "");
  const { kind, emoji } = classifyMintLogLine(text);
  const shape = mintLogShape(text);

  // Known shape still on screen → bump its counter instead of adding a row.
  // The "still on screen" test matters: the 800-line trim can evict the row,
  // and then a fresh row is the honest thing to draw.
  if (mintLogCollapsible(kind, opts.verbose)) {
    recentLogRows = recentLogRows.filter((r) => r.main?.isConnected || r.mc?.isConnected);
    const hit = recentLogRows.find(
      (r) => r.shape === shape && r.kind === kind && r.verbose === !!opts.verbose
    );
    if (hit) {
      hit.count++;
      for (const row of [hit.main, hit.mc]) {
        if (!row || !row.isConnected) continue;
        const msg = row.querySelector(".mint-log-msg");
        // Keep the first line's text — it doesn't flicker as the address changes.
        if (msg) msg.textContent = `${hit.text} ×${hit.count}`;
      }
      return;
    }
  }

  const html = `<span class="mint-log-ts">[${escapeHtml(ts)}]</span> <span class="mint-log-emoji">${emoji}</span> <span class="mint-log-msg">${escapeHtml(text)}</span>`;
  let mainRow = null;
  let mcRow = null;
  if (el) {
    mainRow = document.createElement("div");
    mainRow.className = "mint-log-line mint-log-" + kind;
    mainRow.innerHTML = html;
    el.appendChild(mainRow);
    // keep last ~800 lines for memory
    while (el.childElementCount > 800) {
      el.removeChild(el.firstChild);
    }
    el.scrollTop = el.scrollHeight;
  }
  // Mirror into Mission Control log (last ~120 lines)
  const mcLog = $("mc-log");
  if (mcLog) {
    mcRow = document.createElement("div");
    mcRow.className = "mint-log-line mint-log-" + kind;
    mcRow.innerHTML = html;
    mcLog.appendChild(mcRow);
    while (mcLog.childElementCount > 120) {
      mcLog.removeChild(mcLog.firstChild);
    }
    mcLog.scrollTop = mcLog.scrollHeight;
  }
  if (mintLogCollapsible(kind, opts.verbose)) {
    recentLogRows.push({
      shape,
      kind,
      verbose: !!opts.verbose,
      count: 1,
      text,
      main: mainRow,
      mc: mcRow,
    });
    // Bounded: an unbounded map would hold a reference to every log row ever
    // drawn and defeat the trim above.
    while (recentLogRows.length > LOG_FOLD_SLOTS) recentLogRows.shift();
  }
}

function clearMintLog() {
  const el = $("mint-log");
  if (el) el.innerHTML = "";
  const mcLog = $("mc-log");
  if (mcLog) mcLog.innerHTML = "";
  recentLogRows = [];
}

// —— Mission Control overlay (live mint HUD) ——
let mcMinimized = false;
let mcStatsScheduled = false;
/** Last title Mission Control was opened with, so a hotkey can reopen it. */
let lastMcTitle = null;

function openMissionControl(title) {
  const root = $("mission-control");
  if (!root) return;
  if (title) lastMcTitle = title;
  root.classList.remove("hidden", "mc-collapsed");
  mcMinimized = false;
  const tEl = $("mc-title");
  if (tEl) tEl.textContent = title || lastMcTitle || "MISSION CONTROL";
  const minBtn = $("mc-minimize");
  if (minBtn) minBtn.textContent = "▾";
  updateMcStats();
  renderMcTable();
  syncMissionControlActions();
}

function closeMissionControl() {
  const root = $("mission-control");
  if (root) root.classList.add("hidden");
}

/** Stop enabled while run active; Close always dismisses HUD when idle. */
function syncMissionControlActions() {
  const stop = $("mc-stop");
  const close = $("mc-close");
  const live = !!activeTaskId || mintStopping;
  if (stop) {
    stop.disabled = !live;
    stop.textContent = mintStopping
      ? t("tasks.stopping") || "Stopping…"
      : t("tasks.stop") || "Stop";
  }
  if (close) {
    // Always allow hide after done / when idle; during run only minimize (stop cancels)
    close.disabled = false;
    close.title = live
      ? t("tasks.mcHideHint") || "Hide HUD (mint keeps running)"
      : t("tasks.mcClose") || "Close";
  }
}

/** Shared cancel path for Tasks Stop + Mission Control Stop. */
async function requestCancelMint() {
  const args = mintCancelArgs(false);
  try {
    let engineBusy = !!activeTaskId;
    try {
      engineBusy = !!(await invoke("mint_running")) || !!activeTaskId;
    } catch (_) {
      /* ignore */
    }
    if (!engineBusy) {
      // Post-run / stuck UI: release locks so Delete/Start work again
      mintStopping = false;
      if (activeTaskId) {
        const tk = findAnyTask( activeTaskId);
        if (tk && tk.status === "running") {
          tk.status = "ready";
          tk.updatedAt = nowMs();
        }
        activeTaskId = null;
      }
      reconcileTaskRunState();
      setMintUiRunning(false);
      schedulePersistTasks();
      showToast(t("tasks.noMintRunning") || "No mint running", "ok");
      return;
    }
    mintStopping = true;
    setMintUiRunning(true);
    setMintPhaseBanner("error", t("tasks.stopping") || "Stopping…");
    const msg = await invoke("cancel_mint", args);
    appendMintLog(msg);
    showToast(msg || "Stopping…", "warn");
    const lower = String(msg || "").toLowerCase();
    if (lower.includes("no mint")) {
      mintStopping = false;
      if (activeTaskId) {
        const tk = findAnyTask( activeTaskId);
        if (tk && tk.status === "running") {
          tk.status = "ready";
          tk.updatedAt = nowMs();
        }
        activeTaskId = null;
      }
      reconcileTaskRunState();
      setMintUiRunning(false);
      schedulePersistTasks();
    }
  } catch (e) {
    appendMintLog("Stop failed: " + e);
    showToast(String(e), "err");
    mintStopping = false;
    setMintUiRunning(!!activeTaskId);
    mintRunWatch(true).catch(console.warn);
  }
}

function toggleMcMinimize() {
  const root = $("mission-control");
  if (!root || root.classList.contains("hidden")) return;
  mcMinimized = !mcMinimized;
  root.classList.toggle("mc-collapsed", mcMinimized);
  const minBtn = $("mc-minimize");
  if (minBtn) minBtn.textContent = mcMinimized ? "▴" : "▾";
}

function countMintStatuses() {
  const c = { ok: 0, fail: 0, sent: 0, wait: 0 };
  for (const key of mintRowOrder) {
    const row = mintRows.get(key);
    if (!row) continue;
    c[mintStatusBucket(row.status)]++;
  }
  return { ...c, total: mintRowOrder.length };
}

function updateMcStats() {
  const c = countMintStatuses();
  const set = (id, v) => {
    const el = $(id);
    if (el) el.textContent = String(v);
  };
  set("mc-ok", c.ok);
  set("mc-fail", c.fail);
  set("mc-sent", c.sent);
  set("mc-wait", c.wait);
  set("mc-total", c.total);
}

function scheduleMcStats() {
  if (mcStatsScheduled) return;
  mcStatsScheduled = true;
  requestAnimationFrame(() => {
    mcStatsScheduled = false;
    updateMcStats();
    renderMcTable();
  });
}

function renderMcTable() {
  const tb = $("mc-tbody");
  if (!tb) return;
  if (!mintRowOrder.length) {
    tb.innerHTML = "";
    return;
  }
  // The overlay follows the same status filter as the Tasks table, so
  // narrowing to FAIL narrows here too. This table is rebuilt wholesale on
  // every animation frame (it is not virtualized), so the row count is still
  // capped — but at a number that shows a real run, not 80 of 600.
  applyMintView();
  const max = 250;
  const source = mintViewOrder;
  const keys = source.length > max ? source.slice(0, max) : source;
  const parts = [];
  for (const key of keys) {
    const row = mintRows.get(key);
    if (!row) continue;
    const badge = statusBadge(row.status);
    const detail = row.error || row.detail || "";
    let txCell = "—";
    if (row.tx) {
      const url = explorerTxUrlLocal(lastMintChain, row.tx);
      txCell = `<a class="mono" href="${escapeHtml(url)}" target="_blank" rel="noopener">${escapeHtml(shortAddr(row.tx))}</a>`;
    }
    parts.push(
      `<tr><td class="mono addr-copy" data-copy="${escapeHtml(row.address)}" title="${escapeHtml(row.address)}">${escapeHtml(shortAddr(row.address))}</td>` +
        `<td><span class="status-pill status-${badge.kind}">${escapeHtml(badge.label)}</span></td>` +
        `<td class="muted cell-clip" title="${escapeHtml(detail)}">${escapeHtml(detail)}</td>` +
        `<td>${txCell}</td></tr>`
    );
  }
  if (mintFilter !== "all") {
    // The overlay has no chips of its own, so say why rows are missing — and
    // make the note the way back to the full list.
    parts.unshift(
      `<tr><td colspan="4" class="muted small mc-filter-note">${escapeHtml(
        t(`mint.filter.${mintFilter}`)
      )} — ${escapeHtml(t("mint.filter.clear"))}</td></tr>`
    );
  }
  if (!source.length) {
    parts.push(`<tr><td colspan="4" class="muted small">${escapeHtml(t("mint.noMatch"))}</td></tr>`);
  } else if (source.length > max) {
    parts.push(
      `<tr><td colspan="4" class="muted small">+${source.length - max} more — filter or open the Tasks page</td></tr>`
    );
  }
  tb.innerHTML = parts.join("");
}

function setMintPhaseBanner(phase, label) {
  const banner = $("mint-phase-banner");
  const emojiEl = $("mint-phase-emoji");
  const textEl = $("mint-phase-text");
  const p = String(phase || "idle").toLowerCase();
  const map = {
    idle: "⏸️",
    prep: "🔧",
    auth: "🔑",
    wait: "⏳",
    fire: "🚀",
    confirm: "📡",
    done: "✅",
    error: "❌",
  };
  if (banner && textEl) {
    banner.className = "mint-phase-banner mint-phase-" + (map[p] ? p : "idle");
    if (emojiEl) emojiEl.textContent = map[p] || "ℹ️";
    textEl.textContent = label || t("tasks.phaseIdle") || "Ready";
  }
  // Mission Control phase strip
  const mcLabel = $("mc-phase-label");
  const mcDetail = $("mc-phase-detail");
  if (mcLabel) {
    const emoji = map[p] || "ℹ️";
    mcLabel.textContent = `${emoji} ${String(phase || "idle").toUpperCase()}`;
  }
  if (mcDetail) mcDetail.textContent = label || "";
  const root = $("mission-control");
  if (root && !root.classList.contains("hidden")) {
    root.dataset.phase = p;
  }
}

function onMintEvent(ev) {
  const p = ev.payload || {};
  if (p.phase || p.phaseLabel) {
    setMintPhaseBanner(p.phase, p.phaseLabel || p.message || "");
    // phase events may also carry a mirrored log message
    if (p.message) appendMintLog(p.message);
    scheduleMcStats();
    return;
  }
  if (p.message) {
    appendMintLog(p.message, { verbose: !!p.verbose });
    // Heuristic banner if core didn't send phase (older paths)
    const l = String(p.message).toLowerCase();
    if (l.includes("waiting for phase") || l.includes("until phase open")) {
      setMintPhaseBanner("wait", p.message);
    } else if (l.includes("phase open") || l.includes("send ok") || l.includes("sent t+")) {
      setMintPhaseBanner("fire", p.message);
    } else if (l.includes("confirmed") || l.includes("done:")) {
      setMintPhaseBanner(
        l.includes("done:") ? "done" : "confirm",
        p.message
      );
    }
    scheduleMcStats();
    return;
  }
  if (p.address) {
    const row = ensureMintRow(p.address);
    if (p.status) row.status = p.status;
    if (p.detail != null) row.detail = p.detail;
    if (p.txHash) row.tx = p.txHash;
    if (p.error != null) row.error = p.error;
    scheduleMintTableRender();
    scheduleMcStats();
    const st = String(p.status || "").toUpperCase();
    if (st.includes("CONFIRM")) {
      setMintPhaseBanner("confirm", "Confirmations coming in…");
    } else if (st.includes("SENT")) {
      setMintPhaseBanner("fire", "Tx sent — waiting for block…");
    }
  }
}

$("mc-minimize")?.addEventListener("click", () => toggleMcMinimize());
$("mc-stop")?.addEventListener("click", () => requestCancelMint());
$("mc-close")?.addEventListener("click", () => {
  // Hide HUD always — does not cancel mint (use Stop for that)
  closeMissionControl();
});

let mintListener = null;
let recoveredRun = null;
let adoptedRun = null;
let mintRunWatchTimer = null;
let mintWatchPending = false;
let mintWatchAgain = false;
let mintRecoveryNeeded = true;
let pendingMintFrames = null;
let localMintVersion = 0;
let localMintRunId = null;
let renderedMintRunId = null;

function mintCancelArgs(raw) {
  const runId = adoptedRun && (adoptedRun.kind === "raw") === raw
    ? adoptedRun.runId
    : (raw ? rawLocalRun : activeTaskId && !adoptedRun) ? localMintRunId : null;
  return runId != null ? { runId } : undefined;
}

function setupMintListener() {
  mintListener ||= window.__TAURI__.event.listen("mint-event", (ev) => {
    if (pendingMintFrames) {
      pendingMintFrames.push(ev);
      if (pendingMintFrames.length > 512) pendingMintFrames.shift();
    } else {
      renderTrackedMintEvent(ev);
    }
  }).catch((e) => {
    mintListener = null;
    console.warn("mint listen failed", e);
  });
  return mintListener;
}

function renderTrackedMintEvent(ev) {
  const { runId, kind, revision, chain } = ev.payload || {};
  if (!Number.isSafeInteger(runId) || runId <= (renderedMintRunId || 0) || runId < (recoveredRun?.runId || 0)) return;
  if (runId === recoveredRun?.runId && (!recoveredRun.running || revision <= recoveredRun.revision)) return;
  const local = kind === "raw" ? rawLocalRun : activeTaskId && !adoptedRun;
  if (local) localMintRunId = runId;
  if (!local && runId !== adoptedRun?.runId) return;
  if (chain && kind !== "raw") lastMintChain = chain;
  if (kind === "raw") onRawMintEvent(ev);
  else onMintEvent(ev);
}

function adoptRunningMint(snap) {
  const task = snap.taskId ? findAnyTask(snap.taskId) : null;
  adoptedRun = snap;
  mintStopping = false;
  if (snap.kind === "raw") {
    $("btn-raw-mint").disabled = true;
    $("btn-raw-sniper").disabled = true;
    $("btn-raw-stop").disabled = !snap.cancellable;
    setRawNavLive(true);
    return;
  }
  if (task) {
    activeTaskId = task.id;
    task.status = "running";
    task.updatedAt = nowMs();
    persistFor(task);
  }
  setMintUiRunning(true);
}

function updateRecoveredTaskStatus(taskId, snap) {
  const task = findAnyTask(taskId);
  if (!task) return;
  task.status = snap?.summary ? "done" : snap?.error && !/cancel/i.test(snap.error) ? "error" : "ready";
  task.updatedAt = nowMs();
  persistFor(task);
}

function releaseAdoptedRun(snap) {
  const run = adoptedRun;
  adoptedRun = null;
  if (run.kind === "raw") {
    $("btn-raw-mint").disabled = false;
    $("btn-raw-sniper").disabled = false;
    $("btn-raw-stop").disabled = true;
    setRawNavLive(false);
    return;
  }
  mintStopping = false;
  updateRecoveredTaskStatus(run.taskId, snap);
  activeTaskId = null;
  reconcileTaskRunState();
  setMintUiRunning(false);
}

function renderMintSnapshot(snap, local) {
  const rows = Object.values(snap.wallets || {});
  const label = snap.phaseLabel || snap.message || snap.taskName || snap.slug;
  if (snap.kind === "raw") {
    clearRawResults();
    rawResultChain = snap.chain || null;
    applySweepRowsToResults(snap.summary || rows);
    $("raw-out").textContent = "";
    for (const entry of snap.logs || []) {
      if (entry.phaseLabel) appendRawLog(`[${entry.phase}] ${entry.phaseLabel}`);
      if (entry.message) appendRawLog(entry.message);
    }
    if (snap.error) appendRawLog(snap.error);
    setRawStatus(snap.error || (!snap.running ? t("mint.recoveryDone") : label), snap.error ? "is-error" : rawPhaseStyle(snap.stage));
    return;
  }
  if (snap.chain) lastMintChain = snap.chain;
  mintRows.clear();
  mintRowOrder = [];
  mintViewOrder = [];
  if (recoveredRun?.runId !== snap.runId) mintFilter = "all";
  clearMintLog();
  mintLogHidden = 0;
  updateMintLogHiddenNote();
  $("mint-summary").textContent = snap.error || "";
  setMintPhaseBanner(snap.stage, !snap.running && snap.summary ? t("mint.recoveryDone") : label);
  for (const entry of snap.logs || []) {
    if (entry.message || entry.phaseLabel) appendMintLog(entry.message || entry.phaseLabel, { verbose: entry.verbose });
  }
  for (const w of rows) {
    const row = ensureMintRow(w.address);
    row.status = w.status || row.status;
    row.detail = w.detail || "";
    row.error = w.error || "";
    row.tx = w.txHash || "";
  }
  if (snap.summary) applyMintSummary(snap.summary, snap.taskId, !local);
  else updateTaskGroupStats(0, 0, rows.length, snap.taskName || snap.slug);
  scheduleMintTableRender();
  scheduleMcStats();
}

async function mintRunWatch(force = false) {
  if (force) mintRecoveryNeeded = true;
  if ($("view-main").classList.contains("hidden")) return;
  if (mintWatchPending) {
    if (force) mintWatchAgain = true;
    return;
  }
  mintWatchPending = true;
  const recover = mintRecoveryNeeded;
  mintRecoveryNeeded = false;
  const version = localMintVersion;
  try {
    await setupMintListener();
    const st = await invokeSafe("mint_status", undefined, { quiet: true });
    if (!st) {
      mintRecoveryNeeded ||= recover;
      return;
    }
    const running = st.running && ["mint", "scatter", "raw"].includes(st.kind);
    const changed = running
      ? !recoveredRun?.running || st.runId !== recoveredRun.runId || st.startedAt !== recoveredRun.startedAt
      : recoveredRun?.running;
    if (!recover && !changed && !(running && window.__MINTER_STREAM_STATUS__ === "stale")) return;
    pendingMintFrames = [];
    const snap = await invokeSafe("mint_snapshot", undefined, { quiet: true, fallback: undefined });
    if (version !== localMintVersion) {
      mintRecoveryNeeded ||= recover;
      return;
    }
    if (snap === undefined || (running && !snap)) {
      mintRecoveryNeeded = true;
      return;
    }
    if ($("view-main").classList.contains("hidden")) {
      mintRecoveryNeeded = true;
      return;
    }
    if (!snap) {
      if (adoptedRun) releaseAdoptedRun(null);
      recoveredRun = null;
      renderedMintRunId = null;
      return;
    }
    if (recoveredRun && snap.runId <= recoveredRun.runId &&
        (snap.startedAt > recoveredRun.startedAt || (snap.running && !recoveredRun.running))) {
      if (adoptedRun) releaseAdoptedRun(null);
      recoveredRun = null;
      renderedMintRunId = null;
    }
    let finishedAdopted = null;
    if (adoptedRun && (adoptedRun.runId !== snap.runId || !snap.running)) {
      const previous = adoptedRun;
      if (previous.runId === snap.runId) {
        finishedAdopted = snap;
      } else {
        const prior = await invokeSafe("mint_snapshot", { runId: previous.runId }, { quiet: true, fallback: undefined });
        if (version !== localMintVersion || $("view-main").classList.contains("hidden") || prior === undefined) {
          mintRecoveryNeeded = true;
          return;
        }
        if (prior && !prior.running && prior.startedAt === previous.startedAt) {
          finishedAdopted = prior;
          renderMintSnapshot(prior, false);
        }
      }
      releaseAdoptedRun(finishedAdopted);
    }
    const local = snap.kind === "raw" ? rawLocalRun : activeTaskId && !adoptedRun;
    if (local && !snap.running && snap.runId !== localMintRunId) return;
    if (local && snap.running) localMintRunId = snap.runId;
    if (snap.running && !local && !adoptedRun) adoptRunningMint(snap);
    if (snap.runId !== renderedMintRunId) {
      renderMintSnapshot(snap, local);
      if (!snap.running && !local) {
        if (snap.kind !== "raw" && finishedAdopted !== snap) {
          updateRecoveredTaskStatus(snap.taskId, snap);
          renderTaskLists();
        }
        renderedMintRunId = snap.runId;
      }
    }
    recoveredRun = snap;
  } finally {
    const frames = pendingMintFrames;
    pendingMintFrames = null;
    frames?.forEach(renderTrackedMintEvent);
    mintWatchPending = false;
    if (mintWatchAgain) {
      mintWatchAgain = false;
      mintRunWatch().catch(console.warn);
    }
  }
}

function startMintRunWatch() {
  mintRunWatch(true).catch(console.warn);
  if (mintRunWatchTimer) return;
  mintRunWatchTimer = setInterval(() => mintRunWatch().catch(console.warn), 5000);
}

function paintStreamStatus(status = window.__MINTER_STREAM_STATUS__ || "stale") {
  const pill = $("stream-status");
  if (!pill) return;
  pill.dataset.status = status;
  pill.textContent = t("stream." + status);
}

window.addEventListener("minter-stream-status", ({ detail }) => {
  paintStreamStatus(detail.status);
  if (detail.status === "live" && mintRunWatchTimer) mintRunWatch(true).catch(console.warn);
  if (detail.status === "live" && homeNowVisible()) refreshHomeNow().catch(console.warn);
});
paintStreamStatus();

function updateTaskGroupStats(ok, fail, total, label) {
  const elT = $("task-stat-total");
  const elO = $("task-stat-ok");
  const elF = $("task-stat-fail");
  if (elT) elT.textContent = total != null ? String(total) : "—";
  if (elO) elO.textContent = String(ok ?? 0);
  if (elF) elF.textContent = String(fail ?? 0);
  const name = $("task-group-name");
  if (name && label) name.textContent = label;
}

function applyMintSummary(summary, taskId = activeTaskId, remember = true) {
  lastMintSummary = summary;
  lastMintChain = summary.chain || lastMintChain;
  const owner = findAnyTask(taskId);
  if (owner) {
    if (summary.nftContract) owner.lastNftContract = summary.nftContract;
    if (summary.chain) owner.lastMintChain = summary.chain;
    persistFor(owner);
  }
  if (summary.wallets) {
    for (const w of summary.wallets) {
      const row = ensureMintRow(w.address);
      row.status = w.status || row.status;
      row.tx = w.txHash || w.tx_hash || row.tx;
      row.error = w.error || "";
      row.detail = w.gasUsed != null ? `gas=${w.gasUsed}` : row.detail;
    }
    scheduleMintTableRender();
  }
  const ok = summary.confirmed ?? 0;
  const fail = summary.failed ?? 0;
  const total = summary.wallets?.length ?? ok + fail;
  updateTaskGroupStats(ok, fail, total);
  $("mint-summary").textContent = `Done: ${ok} ok · ${fail} failed · ${summary.elapsedMs}ms · ${summary.phase} · ${summary.chain}`;
  const runStats = $("mint-run-stats");
  if (runStats) {
    runStats.innerHTML = `<span class="ok">${ok} ok</span> · <span class="fail">${fail} fail</span>`;
  }
  if (summary.exportJson) appendMintLog("Exported: " + summary.exportJson);
  if (remember && !(summary.exportJson && mintRunHistory.some((run) => run.exportJson === summary.exportJson))) {
    mintRunHistory.unshift({
      at: new Date().toISOString(),
      slug: summary.slug,
      phase: summary.phase,
      chain: summary.chain,
      confirmed: ok,
      failed: fail,
      elapsedMs: summary.elapsedMs,
      dryRun: summary.dryRun,
      exportJson: summary.exportJson,
      exportCsv: summary.exportCsv,
    });
    if (mintRunHistory.length > 100) mintRunHistory.length = 100;
    scheduleSaveRunsHistory();
    renderNftsPage();
  }
  const home = $("home-last-mint");
  if (home) {
    home.dataset.hasRun = "1";
    home.textContent = [
      `${summary.slug} · ${summary.phase} · ${summary.chain}`,
      `ok=${ok} fail=${fail} dry=${summary.dryRun} ${summary.elapsedMs}ms`,
      summary.exportJson || "",
      summary.exportCsv || "",
    ]
      .filter(Boolean)
      .join("\n");
  }
}

function renderNftsPage() {
  // History as cards: one run per card with the numbers that matter, instead of
  // a 6-column table where every value competed for attention.
  const cards = $("run-history-cards");
  if (cards) {
    if (!mintRunHistory.length) {
      cards.innerHTML = `<p class="muted">${escapeHtml(
        t("history.empty") || "No runs yet."
      )}</p>`;
    } else {
      cards.innerHTML = "";
      for (const r of mintRunHistory) {
        const ok = r.confirmed ?? 0;
        const fail = r.failed ?? 0;
        const total = ok + fail;
        const when = r.at ? new Date(r.at).toLocaleString() : "—";
        const secs = r.elapsedMs != null ? (r.elapsedMs / 1000).toFixed(1) + "s" : "—";
        const pillCls = fail === 0 && ok > 0 ? "status-ok" : ok > 0 ? "status-wait" : "status-fail";
        const el = document.createElement("div");
        el.className = "run-card";
        el.innerHTML = `
          <div class="rc-top">
            <div class="rc-title">
              <span class="rc-slug">${escapeHtml(r.slug || "—")}</span>
              <span class="rc-meta">${escapeHtml(when)} · ${escapeHtml(r.chain || "—")}${
          r.dryRun ? " · dry" : ""
        }</span>
            </div>
            <span class="status-pill ${pillCls}">${ok} / ${total}</span>
          </div>
          <div class="rc-stats">
            <div class="rc-stat"><span class="rc-k">${escapeHtml(t("history.phase") || "Phase")}</span><span class="rc-v">${escapeHtml(
          r.phase || "—"
        )}</span></div>
            <div class="rc-stat"><span class="rc-k">${escapeHtml(t("history.failed") || "Failed")}</span><span class="rc-v${
          fail ? " is-bad" : ""
        }">${fail}</span></div>
            <div class="rc-stat"><span class="rc-k">${escapeHtml(t("history.time") || "Time")}</span><span class="rc-v">${escapeHtml(
          secs
        )}</span></div>
          </div>`;
        cards.appendChild(el);
      }
    }
  }
  const tb = $("nfts-tbody");
  const exp = $("nfts-export");
  if (!tb) return;
  if (!lastMintSummary || !(lastMintSummary.wallets || []).length) {
    tb.innerHTML = `<tr><td colspan="5" class="muted">No results yet — run a mint from Tasks.</td></tr>`;
    if (exp) exp.textContent = "Export paths appear after a mint with export enabled.";
    return;
  }
  tb.innerHTML = "";
  const chain = lastMintSummary.chain || lastMintChain;
  for (const w of lastMintSummary.wallets) {
    const tr = document.createElement("tr");
    const st = String(w.status || "");
    const cls =
      st.includes("OK") || st.includes("CONFIRM") || st.includes("DRY")
        ? "ok"
        : st.includes("FAIL")
          ? "error"
          : "";
    const tx = w.txHash || w.tx_hash || "";
    let txCell = "—";
    if (tx) {
      const url = explorerTxUrlLocal(chain, tx);
      txCell = `<a class="mono" href="${escapeHtml(url)}" target="_blank" rel="noopener">${escapeHtml(shortAddr(tx))}</a>`;
    }
    tr.innerHTML = `
      <td class="mono">${escapeHtml(shortAddr(w.address))}</td>
      <td class="${cls}">${escapeHtml(st)}</td>
      <td>${txCell}</td>
      <td>${escapeHtml(String(w.gasUsed ?? w.gas_used ?? "—"))}</td>
      <td class="error">${escapeHtml(w.error || "")}</td>`;
    tb.appendChild(tr);
  }
  if (exp) {
    const parts = [];
    if (lastMintSummary.exportJson) parts.push(lastMintSummary.exportJson);
    if (lastMintSummary.exportCsv) parts.push(lastMintSummary.exportCsv);
    exp.textContent = parts.length ? parts.join("\n") : "No export paths (enable Export in Settings).";
  }
}

$("btn-open-results")?.addEventListener("click", async () => {
  try {
    const p = await invoke("open_results_folder");
    showToast("Opened " + p, "ok");
  } catch (e) {
    showToast(String(e), "err");
  }
});

$("btn-open-logs")?.addEventListener("click", async () => {
  try {
    const p = await invoke("open_logs_folder");
    showToast("Opened " + p, "ok");
  } catch (e) {
    showToast(String(e), "err");
  }
});

function setMintUiRunning(running) {
  const stop = $("btn-mint-stop");
  const scStop = $("btn-scatter-stop");
  const applyStop = (el) => {
    if (!el) return;
    el.disabled = !running && !mintStopping;
    el.textContent = mintStopping
      ? t("tasks.stopping") || "Stopping…"
      : t("tasks.stop") || "Stop";
  };
  applyStop(stop);
  applyStop(scStop);
  const lab = $("tasks-selected-label");
  if (lab) {
    lab.textContent = mintStopping
      ? t("tasks.stopping") || "Stopping…"
      : running
        ? t("tasks.running")
        : t("tasks.ready");
    lab.classList.toggle("is-running", running || mintStopping);
  }
  syncMissionControlActions();
  updateQueueBar();
  renderTaskLists();
}

$("btn-mint-stop")?.addEventListener("click", () => requestCancelMint());

$("btn-warm-auth")?.addEventListener("click", async () => {
  if (activeTaskId) {
    showToast(t("tasks.busy") || "Mint running", "warn");
    return;
  }
  const btn = $("btn-warm-auth");
  if (btn) btn.disabled = true;
  setMintPhaseBanner("auth", "Warm auth — OpenSea SIWE…");
  appendMintLog("Warm auth starting…");
  try {
    // Prefer wallets from active/selected tasks if any ready; else all
    let addrs = null;
    const ready = mintTasks.find((t) => t.status === "ready" || t.status === "done");
    if (ready?.wallets?.length) addrs = ready.wallets;
    // Same manual wallet→proxy map the mint sends: the SIWE token warmed here
    // is cached and spent at phase open, so it has to be issued through the
    // proxy the mint will use.
    if (!walletMetaLoaded) await loadWalletMeta();
    const warmOverrides = {};
    for (const a of addrs || []) {
      const k = addrKey(a);
      if (walletProxyMap[k] != null) warmOverrides[a] = Number(walletProxyMap[k]);
    }
    const rows = await invoke("warm_auth", {
      input: {
        walletAddresses: addrs,
        proxyOverrides: Object.keys(warmOverrides).length ? warmOverrides : null,
      },
    });
    const ok = (rows || []).filter((r) => r.ok).length;
    const n = (rows || []).length;
    for (const r of rows || []) {
      appendMintLog(
        r.ok
          ? `Warm OK ${shortAddr(r.address)} ${r.latencyMs}ms via ${r.proxy}`
          : `Warm FAIL ${shortAddr(r.address)}: ${r.error || "?"}`
      );
    }
    const msg = (t("tasks.warmAuthOk") || "Warm auth: {ok}/{n} OK")
      .replace("{ok}", String(ok))
      .replace("{n}", String(n));
    setMintPhaseBanner(ok === n ? "done" : "error", msg);
    showToast(msg, ok === n ? "ok" : "warn");
    appendMintLog(msg);
  } catch (e) {
    appendMintLog("Warm auth ERROR: " + e);
    setMintPhaseBanner("error", String(e));
    showToast(String(e), "err");
  } finally {
    if (btn) btn.disabled = false;
  }
});

/** Enqueue if busy, else start (LIVE path may require type-LIVE confirm). */
function requestStartTask(taskId) {
  const task = findAnyTask( taskId);
  if (!task) return;
  // These used to return in silence, so a task left "queued" by an earlier
  // Stop made the Start button look dead — no toast, no log, nothing.
  if (task.status === "running") {
    showToast(t("tasks.alreadyRunning") || "This task is already running", "warn");
    return;
  }
  if (task.status === "queued") {
    showToast(t("tasks.alreadyQueued") || "Already in the queue — use Clear queue to reset", "warn");
    return;
  }
  // A start is already being set up (pre-flight awaits) — ignore the extra click.
  if (taskStartInFlight) {
    showToast(t("tasks.busy") || "Mint already starting — wait or Stop first", "warn");
    return;
  }
  const reasons = computeBlockReasons({ ...task, status: "ready" });
  if (reasons.length) {
    appendMintLog(`Blocked «${task.name}»: ${reasons[0]}`);
    showToast(reasons[0], "warn");
    renderTaskList();
    return;
  }
  if (activeTaskId || queueProcessing || mintStopping) {
    if (taskQueue.includes(taskId)) {
      showToast(t("tasks.alreadyQueued") || "Already in the queue — use Clear queue to reset", "warn");
      return;
    }
    // Prefer toast when engine busy (single-flight)
    if (activeTaskId || mintStopping) {
      showToast(t("tasks.busy") || "Mint already running — wait or Stop first", "warn");
    }
    task.status = "queued";
    taskQueue.push(taskId);
    appendMintLog(`Queued «${task.name}» (position ${taskQueue.length})`);
    renderTaskList();
    return;
  }
  startMintTask(taskId, { fromQueue: false });
}

async function requestForwardNow(taskId) {
  const task = findAnyTask( taskId);
  if (!task) return;
  if (taskStartInFlight || activeTaskId || mintStopping) {
    showToast(t("tasks.busy") || "Mint already running — wait or Stop first", "warn");
    return;
  }
  const dest = String(task.forwardTo || "").trim();
  if (!isEthAddress(dest) || isZeroAddress(dest)) {
    showToast(t("tasks.forwardNeedDest") || "Set a destination address first", "warn");
    return;
  }
  const contract = String(task.lastNftContract || "").trim();
  if (!isEthAddress(contract)) {
    showToast(
      t("tasks.forwardNeedContract") ||
        "No collection contract yet — run a mint first",
      "warn"
    );
    return;
  }
  const chain =
    (task.lastMintChain || "").trim() ||
    (task.chainOverride && task.chainOverride !== "auto"
      ? task.chainOverride
      : "");
  if (!chain) {
    showToast(t("sweep.needChain") || "Select network first", "warn");
    return;
  }
  const okWallets = [];
  if (lastMintSummary && Array.isArray(lastMintSummary.wallets)) {
    for (const w of lastMintSummary.wallets) {
      const st = String(w.status || "").toLowerCase();
      if (st.includes("confirm") || st.includes("ok")) {
        if (w.address) okWallets.push(w.address);
      }
    }
  }
  const wallets = okWallets.length ? okWallets : [...(task.wallets || [])];
  const liveGate = await ensureLiveConfirm({
    title: t("tasks.liveTitle") || "LIVE",
    body: t("tasks.liveBody") || "Type LIVE to transfer NFTs.",
    lines: [`Chain: ${chain}`, `Contract: ${contract}`, `To: ${dest}`],
  });
  if (!liveGate.ok) return;
  appendMintLog(t("tasks.forwarding") || "Forwarding minted NFTs…");
  try {
    const rows = await invoke("forward_minted", {
      input: {
        chain,
        contract,
        destination: dest,
        walletAddresses: wallets,
        dryRun: false,
        confirm: liveGate.confirm || "LIVE",
      },
    });
    const line = Array.isArray(rows)
      ? rows
          .map((r) => `${shortAddr(r.address)} ${r.status || ""}${r.error ? ` ${r.error}` : ""}`)
          .join(" · ")
      : String(rows);
    appendMintLog(line || "Forward done");
    showToast(t("tasks.forwardNow") || "Forward now", "ok");
  } catch (e) {
    appendMintLog(String(e));
    showToast(String(e), "err");
  }
}

function requestMintRemaining(taskId) {
  const task = findAnyTask( taskId);
  if (!task || taskStartInFlight || activeTaskId || queueProcessing || mintStopping) {
    showToast(t("tasks.busy") || "Mint already running - wait or Stop first", "warn");
    return;
  }
  startMintTask(taskId, { fromQueue: false, quantityOverride: 1_000_000 });
}

/** OpenSea clamps the sentinel above to each wallet's actual remaining phase limit. */
async function processQueue() {
  if (queueProcessing || activeTaskId) return;
  if (!taskQueue.length) {
    renderTaskList();
    return;
  }
  queueProcessing = true;
  try {
    while (taskQueue.length) {
      const nextId = taskQueue.shift();
      const task = findAnyTask( nextId);
      if (!task) continue;
      task.status = "ready";
      // Do not re-enter processQueue from startMintTask
      await startMintTask(nextId, { fromQueue: true });
    }
  } finally {
    queueProcessing = false;
    renderTaskList();
  }
}

/**
 * Single-flight wrapper around {@link startMintTaskInner}.
 *
 * Claims the start slot synchronously (before any await) and always releases it,
 * so a throw in a pre-flight step can't leave the latch stuck and block every
 * future start.
 *
 * @param {string} taskId
 * @param {{ fromQueue?: boolean }} opts
 */
async function startMintTask(taskId, opts = {}) {
  if (taskStartInFlight) return;
  taskStartInFlight = true;
  try {
    await startMintTaskInner(taskId, opts);
  } finally {
    taskStartInFlight = false;
  }
}

/**
 * @param {string} taskId
 * @param {{ fromQueue?: boolean }} opts
 */
async function startMintTaskInner(taskId, opts = {}) {
  const fromQueue = !!opts.fromQueue;
  const task = findAnyTask( taskId);
  if (!task) return;
  const runQuantity = Math.max(1, Number(opts.quantityOverride || task.quantity) || 1);
  if (activeTaskId) {
    if (!fromQueue) requestStartTask(taskId);
    return;
  }
  const reasons = computeBlockReasons({ ...task, status: "ready" });
  if (reasons.length) {
    appendMintLog(`Blocked «${task.name}»: ${reasons[0]}`);
    task.status = "ready";
    renderTaskList();
    return;
  }

  // Optional: drop low-balance wallets before Start
  let runWallets = [...(task.wallets || [])];
  if (task.filterBalance !== false && runWallets.length) {
    try {
      const balChain =
        task.chainOverride && task.chainOverride !== "auto"
          ? task.chainOverride
          : null;
      appendMintLog(
        "Balance filter: checking" + (balChain ? ` (${balChain})` : "") + "…"
      );
      const rows = await invoke("wallet_balances", {
        input: { walletAddresses: runWallets, chain: balChain },
      });
      const funded = new Set(
        rows.filter((r) => r.ok).map((r) => addrKey(r.address))
      );
      // `ok` is false both for "empty" and for "the node didn't answer".
      // Dropping the second kind silently removed funded wallets from a live
      // run — keep them and let the mint's own CHECK_BALANCE stage decide.
      const unknown = new Set(
        rows.filter((r) => !r.ok && r.error).map((r) => addrKey(r.address))
      );
      const before = runWallets.length;
      runWallets = runWallets.filter(
        (a) => funded.has(addrKey(a)) || unknown.has(addrKey(a))
      );
      const skipped = before - runWallets.length;
      if (unknown.size) {
        appendMintLog(
          `Balance filter: ${unknown.size} wallet(s) unreadable — kept (not treated as empty)`
        );
      }
      if (skipped > 0) {
        appendMintLog(
          `Balance filter: ${runWallets.length}/${before} kept (skipped ${skipped} empty)`
        );
      } else {
        appendMintLog(`Balance filter: all ${before} funded`);
      }
      if (!runWallets.length) {
        appendMintLog("No funded wallets — abort start");
        task.status = "error";
        renderTaskList();
        if (!fromQueue) setTimeout(() => processQueue(), 0);
        return;
      }
    } catch (e) {
      appendMintLog("Balance filter failed (continuing all): " + e);
    }
  }

  // Tasks Start is LIVE (sim → tx). Optional type-LIVE gate from Settings.
  const gasLabel =
    task.gasMode === "manual" && task.gasLimit
      ? `manual ${task.gasLimit}`
      : "auto";
  const prio = (task.priorityFeeGwei || "").trim() || "auto";
  const gasLimit = task.gasMode === "manual" ? task.gasLimit || 250000 : null;

  // Build proxy overrides for selected wallets from wallet_meta
  if (!walletMetaLoaded) await loadWalletMeta();
  const proxyOverrides = {};
  for (const a of runWallets) {
    const k = addrKey(a);
    if (walletProxyMap[k] != null) proxyOverrides[a] = Number(walletProxyMap[k]);
  }

  // M2: multi-wallet without proxies → explicit continue
  try {
    const proxyCount = Object.keys(proxyOverrides).length
      ? Object.keys(proxyOverrides).length
      : (await invoke("get_settings")).proxyUrl
          ?.split("\n")
          .map((l) => l.trim())
          .filter((l) => l && !l.startsWith("#")).length || 0;
    const warn = await invoke("should_warn_no_proxy", {
      walletCount: runWallets.length,
      proxyCount,
    });
    if (warn) {
      const body = await invoke("no_proxy_warn_message", {
        walletCount: runWallets.length,
      });
      const cont = await openConfirmModal({
        title: t("tasks.noProxyTitle") || "No proxies — rate limit risk",
        body,
        lines: [
          t("tasks.noProxyLine") ||
            "OpenSea often returns 429 on multi-wallet direct IP.",
        ],
        requireWord: null,
        okLabel: t("tasks.continueAnyway") || "Continue anyway",
      });
      if (!cont) {
        task.status = "ready";
        renderTaskList();
        if (!fromQueue) setTimeout(() => processQueue(), 0);
        return;
      }
    }
  } catch (e) {
    console.warn("proxy warn check failed", e);
  }

  if (task.autoForward && isEthAddress(task.forwardTo)) {
    const gate = await ensureLiveConfirm({
      title: t("tasks.liveTitle") || "LIVE mint",
      body: t("tasks.liveBody") || "This spends real gas / mint price. Type LIVE to start.",
      lines: [
        (t("tasks.forwardLine") || "After mint: transfer NFTs to {addr}").replace(
          "{addr}",
          task.forwardTo.trim()
        ),
      ],
    });
    if (!gate.ok) {
      task.status = "ready";
      renderTaskList();
      if (!fromQueue) setTimeout(() => processQueue(), 0);
      return;
    }
  }

  localMintVersion++;
  localMintRunId = null;
  activeTaskId = task.id;
  task.status = "running";
  task.updatedAt = nowMs();
  mintStopping = false;
  mintRows.clear();
  mintRowOrder = [];
  // A filter left over from the previous run would hide the new one's rows.
  mintFilter = "all";
  mintViewOrder = [];
  mintLogHidden = 0;
  updateMintLogHiddenNote();
  clearMintLog();
  $("mint-summary").textContent = "";
  setMintPhaseBanner("prep", `Starting «${task.name}»…`);
  updateTaskGroupStats(0, 0, runWallets.length, task.name);
  scheduleMintTableRender();
  openMissionControl(
    `${task.name} · ${task.slug || ""}`.trim()
  );
  // seed WAIT rows so MC table shows wallets immediately
  for (const a of runWallets) ensureMintRow(a);
  scheduleMintTableRender();
  scheduleMcStats();
  // Per-run dry-run opt-in for the OpenSea/Scatter task card (default off =
  // LIVE unchanged). Covers Start, Mint remaining and the queue: they all
  // funnel through here.
  const dryRunNext = !!($("task-dry-run")?.checked);
  appendMintLog(
    `Starting task «${task.name}» ${dryRunNext ? "DRY-RUN (stops before sign)" : "LIVE"} (sim → tx if OK, gas=${gasLabel}, prio=${prio}${
      task.useFlashbots ? ", Flashbots bundle" : ""
    }${task.autoForward && task.forwardTo ? `, forward → ${shortAddr(task.forwardTo)}` : ""})`
  );
  setMintUiRunning(true);
  // User gesture path — unlock WebAudio so first confirm can chime in UI too.
  ensureMintAudio();
  await setupMintListener();
  try {
    const cmd = isScatterTask(task) ? "run_scatter_mint" : "run_mint";
    const summary = await invoke(cmd, {
      input: {
        slug: task.slug,
        quantity: runQuantity,
        dryRun: dryRunNext,
        phaseIndex: task.phaseIndex,
        confirm: dryRunNext ? null : "LIVE",
        walletAddresses: runWallets,
        chainOverride: task.chainOverride === "auto" ? null : task.chainOverride,
        gasLimit,
        priorityFeeGwei: (task.priorityFeeGwei || "").trim() || null,
        atTime: (task.atTime || "").trim() || null,
        walletQuantities: opts.quantityOverride ? null : task.walletQuantities || null,
        skipEstimateOnOpen: !!task.skipEstimateOnOpen,
        useFlashbots: !!task.useFlashbots,
        autoForward: !!task.autoForward,
        forwardTo: task.autoForward ? (task.forwardTo || "").trim() : null,
        proxyOverrides:
          Object.keys(proxyOverrides).length > 0 ? proxyOverrides : null,
        // Tells the server which card owns this run, so a page that reloads
        // mid-mint can adopt it instead of showing the task as idle.
        taskId: task.id,
        taskName: task.name,
      },
    });
    applyMintSummary(summary);
    updateTaskGroupStats(
      summary.confirmed,
      summary.failed,
      summary.wallets?.length,
      task.name
    );
    scheduleMcStats();
    task.status = "done";
    task.updatedAt = nowMs();
    setMintPhaseBanner(
      "done",
      `Done: ${summary.confirmed ?? 0} ok · ${summary.failed ?? 0} fail`
    );
    appendMintLog(`Task «${task.name}» finished`);
  } catch (e) {
    const es = String(e);
    // Stop is an operator action, not a failure. The engine reports it as an
    // Err because the run produced nothing, but painting it red — and parking
    // the task in "error" — made a deliberate Stop look like a crash.
    const stopped = /cancel/i.test(es);
    task.status = stopped ? "ready" : "error";
    task.updatedAt = nowMs();
    if (stopped) {
      appendMintLog(t("tasks.stoppedByYou") || "Stopped by operator");
      setMintPhaseBanner("idle", t("tasks.stoppedByYou") || "Stopped by operator");
      $("mint-summary").textContent = "";
      showToast(t("tasks.stoppedByYou") || "Stopped by operator", "ok");
      return;
    }
    appendMintLog("ERROR: " + es);
    setMintPhaseBanner("error", es.slice(0, 120));
    $("mint-summary").textContent = es;
    if (es.toLowerCase().includes("settings") || es.toLowerCase().includes("chain mismatch")) {
      showToast(es, "err");
      const open = await openConfirmModal({
        title: "RPC / chain",
        body: es,
        lines: ["Open Settings to fix Connection?"],
        requireWord: null,
        okLabel: "Open Settings",
      });
      if (open) navigate("settings");
    } else if (es.toLowerCase().includes("401") || es.toLowerCase().includes("re-auth")) {
      showToast(es, "warn");
    } else {
      showToast(es, "err");
    }
  } finally {
    // Always unlock task card (Delete/Edit/Start) even if status path was odd
    localMintVersion++;
    if (localMintRunId != null) renderedMintRunId = localMintRunId;
    if (task && task.status === "running") {
      task.status = "ready";
      task.updatedAt = nowMs();
    }
    activeTaskId = null;
    mintStopping = false;
    persistFor(task);
    setMintUiRunning(false);
    syncMissionControlActions();
    scheduleMcStats();
    renderTaskLists();
    if (!fromQueue) setTimeout(() => processQueue(), 50);
  }
}

// ——————————————————————————————————————————————————————————————
// UI polish: persisted network selectors, command palette, hotkeys
// ——————————————————————————————————————————————————————————————

// —— Persist last-used balance network (Wallets) ——
const BAL_CHAIN_KEY = "minter_balance_chain";
(function restoreBalanceChain() {
  const sel = $("wallet-balance-chain");
  if (!sel) return;
  try {
    const saved = localStorage.getItem(BAL_CHAIN_KEY);
    if (saved && [...sel.options].some((o) => o.value === saved)) sel.value = saved;
  } catch (_) {}
  sel.addEventListener("change", () => {
    try {
      localStorage.setItem(BAL_CHAIN_KEY, sel.value);
    } catch (_) {}
  });
})();

// —— Persist RPC per-network ping selection ——
const RPC_CHAINS_KEY = "minter_rpc_ping_chains";
(function restoreRpcChains() {
  const boxes = [...document.querySelectorAll(".rpc-chain-cb")];
  if (!boxes.length) return;
  try {
    const saved = JSON.parse(localStorage.getItem(RPC_CHAINS_KEY) || "null");
    if (Array.isArray(saved)) {
      const set = new Set(saved);
      boxes.forEach((b) => (b.checked = set.has(b.value)));
    }
  } catch (_) {}
  boxes.forEach((b) =>
    b.addEventListener("change", () => {
      try {
        const on = boxes.filter((x) => x.checked).map((x) => x.value);
        localStorage.setItem(RPC_CHAINS_KEY, JSON.stringify(on));
      } catch (_) {}
    })
  );
})();

/** Chains selected for RPC ping, or null to let the backend use its defaults. */
function selectedRpcChains() {
  const on = [...document.querySelectorAll(".rpc-chain-cb:checked")].map((b) => b.value);
  return on.length ? on : null;
}
$("rpc-sel-all")?.addEventListener("click", () => {
  document.querySelectorAll(".rpc-chain-cb").forEach((b) => {
    if (!b.checked) { b.checked = true; b.dispatchEvent(new Event("change")); }
  });
});
$("rpc-sel-none")?.addEventListener("click", () => {
  document.querySelectorAll(".rpc-chain-cb").forEach((b) => {
    if (b.checked) { b.checked = false; b.dispatchEvent(new Event("change")); }
  });
});

// —— Command palette (Ctrl/Cmd+K) ——
const cmdState = { items: [], filtered: [], active: 0 };

function cmdIsOpen() {
  const p = $("cmd-palette");
  return p && !p.classList.contains("hidden");
}

function buildCmdItems() {
  const items = [];
  document.querySelectorAll(".nav-item[data-page]").forEach((btn) => {
    const page = btn.dataset.page;
    const label = (btn.textContent || page).trim();
    const icoEl = btn.querySelector(".nav-ico");
    items.push({
      label,
      sub: t("cmd.navGroup"),
      icon: icoEl ? icoEl.innerHTML : "",
      run: () => navigate(page),
    });
  });
  items.push({
    label: t("cmd.reopenMc"),
    sub: t("cmd.actionGroup"),
    icon: "",
    run: () => openMissionControl(lastMcTitle),
  });
  items.push({
    label: t("cmd.toggleLang"),
    sub: t("cmd.actionGroup"),
    icon: "",
    run: () => $("lang-chip")?.click(),
  });
  return items;
}

function renderCmdList() {
  const list = $("cmd-list");
  if (!list) return;
  list.innerHTML = "";
  if (!cmdState.filtered.length) {
    const li = document.createElement("li");
    li.className = "cmd-empty";
    li.textContent = t("cmd.empty");
    list.appendChild(li);
    return;
  }
  cmdState.filtered.forEach((it, i) => {
    const li = document.createElement("li");
    li.className = "cmd-item" + (i === cmdState.active ? " active" : "");
    li.setAttribute("role", "option");
    li.innerHTML =
      `<span class="cmd-ico">${it.icon || ""}</span>` +
      `<span class="cmd-label"></span>` +
      `<span class="cmd-sub"></span>`;
    li.querySelector(".cmd-label").textContent = it.label;
    li.querySelector(".cmd-sub").textContent = it.sub || "";
    li.addEventListener("mouseenter", () => {
      cmdState.active = i;
      highlightCmd();
    });
    li.addEventListener("click", () => runCmd(i));
    list.appendChild(li);
  });
}

function highlightCmd() {
  const list = $("cmd-list");
  if (!list) return;
  [...list.querySelectorAll(".cmd-item")].forEach((el, i) =>
    el.classList.toggle("active", i === cmdState.active)
  );
  const el = list.querySelector(".cmd-item.active");
  if (el) el.scrollIntoView({ block: "nearest" });
}

function filterCmd(q) {
  const query = (q || "").trim().toLowerCase();
  cmdState.filtered = query
    ? cmdState.items.filter((it) => it.label.toLowerCase().includes(query))
    : cmdState.items.slice();
  cmdState.active = 0;
  renderCmdList();
}

function openCmdPalette() {
  const p = $("cmd-palette");
  const input = $("cmd-input");
  if (!p || !input) return;
  cmdState.items = buildCmdItems();
  input.value = "";
  filterCmd("");
  show(p);
  trapFocus(p);
  input.focus();
}

function closeCmdPalette() {
  const p = $("cmd-palette");
  if (p) {
    hide(p);
    releaseFocus(p);
  }
}

function runCmd(i) {
  const it = cmdState.filtered[i];
  closeCmdPalette();
  if (it && typeof it.run === "function") {
    try {
      it.run();
    } catch (e) {
      console.warn("cmd run", e);
    }
  }
}

$("cmd-input")?.addEventListener("input", (e) => filterCmd(e.target.value));
$("cmd-palette")?.addEventListener("mousedown", (e) => {
  if (e.target === $("cmd-palette")) closeCmdPalette();
});
$("cmd-input")?.addEventListener("keydown", (e) => {
  if (e.key === "ArrowDown") {
    e.preventDefault();
    cmdState.active = Math.min(cmdState.active + 1, cmdState.filtered.length - 1);
    highlightCmd();
  } else if (e.key === "ArrowUp") {
    e.preventDefault();
    cmdState.active = Math.max(cmdState.active - 1, 0);
    highlightCmd();
  } else if (e.key === "Enter") {
    e.preventDefault();
    runCmd(cmdState.active);
  } else if (e.key === "Escape") {
    e.preventDefault();
    closeCmdPalette();
  }
});

// Enter-to-unlock is wired in unlock-gate.js so it works without this module.

// —— Global hotkeys ——
document.addEventListener("keydown", (e) => {
  const mod = e.ctrlKey || e.metaKey;
  // Ctrl/Cmd+K → command palette
  if (mod && (e.key === "k" || e.key === "K")) {
    e.preventDefault();
    if (cmdIsOpen()) closeCmdPalette();
    else openCmdPalette();
    return;
  }
  // Ctrl/Cmd+F → wallet search (only where a wallet table exists)
  if (mod && (e.key === "f" || e.key === "F")) {
    const page = $("page-wallets");
    if (page && !page.classList.contains("hidden")) {
      e.preventDefault();
      openWalletSearch();
      return;
    }
  }
  // Ctrl/Cmd+M → reopen / toggle Mission Control
  if (mod && (e.key === "m" || e.key === "M")) {
    const mc = $("mission-control");
    if (!mc) return;
    e.preventDefault();
    if (mc.classList.contains("hidden")) openMissionControl(lastMcTitle);
    else toggleMcMinimize();
    return;
  }
  // Esc → close whatever is open: modal first, then Mission Control.
  if (e.key === "Escape") {
    if (cmdIsOpen()) return; // palette input handles its own Escape
    // Esc used to be swallowed whenever a modal was open, so modals could only
    // be dismissed with the mouse. Treat Esc as "decline" instead.
    const confirmOverlay = $("modal-overlay");
    if (confirmOverlay && !confirmOverlay.classList.contains("hidden")) {
      e.preventDefault();
      closeModal(false);
      return;
    }
    const taskModal = $("task-modal");
    if (taskModal && !taskModal.classList.contains("hidden")) {
      e.preventDefault();
      closeTaskModal();
      return;
    }
    // Onboarding used to be explicitly exempt from Escape, so the first screen
    // a new user sees could only be dismissed with the mouse.
    const onboard = $("onboard-overlay");
    if (onboard && !onboard.classList.contains("hidden")) {
      e.preventDefault();
      dismissOnboarding();
      return;
    }
    const mc = $("mission-control");
    if (mc && !mc.classList.contains("hidden") && !mc.classList.contains("mc-collapsed")) {
      toggleMcMinimize();
    }
  }
});

function parseOsCollectionSlug(raw) {
  const s = String(raw || "").trim();
  const m = s.match(/opensea\.io\/collection\/([^/?#]+)/i);
  return (m ? m[1] : s).replace(/\/+$/, "");
}

/** @type {{index:number,address:string}[]} */
let osBuyWalletCache = [];
let lastOsListings = [];
let osFloorEth = null;
let osLastSlug = "";
let osLastScanAt = 0;
let osScanBusy = false;
/** True while the last listings poll failed: suppresses deep scans (the
 *  heaviest request shape) until a light tick succeeds again — retrying a
 *  429ing `/all` deep scan at full volume was the feed-lag death spiral. */
let osLastPollFailed = false;
let osLiveWanted = false;
let osLiveTimer = null;
let osLiveBackoffMs = 8000;
let osOfferAt = 0;
let osBuyingId = null;

const OS_LIVE_MS = 2000;
const OS_SALES_MS = 10000;
const OS_DEEP_MS = 45000;
const OS_OFFER_MS = 15000;
/** Rare @ ≤ floor × this glows and beeps. Generic, not collection-specific. */
const OS_FLOOR_SLACK = 1.2;
const OS_NEW_MS = 5000;
const OS_FLASH_MS = 2500;
const OS_SOLD_MS = 10000;
const OS_RARE_RANK = 1000;
/** @type {"all" | "traits"} */
let osFilterMode = "all";
/** @type {Map<string, Set<string>>} trait type → selected values */
const osTraitSel = new Map();
/** @type {{traitType:string, values:{value:string,count:number}[]}[]} */
let osTraitCats = [];
let osTraitSlug = "";
let osTraitBusy = false;
let osTraitErr = "";
const osTraitOpen = new Set();
const osAlerted = new Set();
/** @type {Map<string, number>} */
const osSeenAt = new Map();
/** @type {Map<string, {row: object, goneAt: number}>} */
const osSoldMap = new Map();
const osHidden = new Set();
/** @type {object[]} */
let osSales = [];
let osColInfo = null;
let osSalesTimer = 0;
let osLastErr = "";
let osTickMs = 0;
/** tokenId -> last seen listing price/hash for CHANGE */
const osLastPx = new Map();
const osChangedAt = new Map();
let osLastActKey = "";
let osSalesAt = 0;
let osSalesBusy = false;
/** @type {Map<string, HTMLElement>} */
const osRowEls = new Map();
/** @type {?number} Listed count from the last full book poll. null =
 * unknown (never guessed); 0 = the collection genuinely has zero listings
 * and must not be overwritten by stale dashboard data. */
let osListedTotal = null;
let osDeepAt = 0;
let osBestOffer = null;
let osSort = "price";
let osTab = "listings";
let osSelIdx = 0;
let osSniperOn = false;
/** @type {"eth" | "pct"} */
let osMaxMode = "eth";
/** @type {{id:string,traitType:string,value:string,maxEth:number|null,rankMax:number,qty:number,bought:number,on:boolean}[]} */
let osRules = [];
/** @type {Map<string, {state:string, msg:string, at:number}>} */
const osBuySt = new Map();
const osSniped = new Set();
/** Orders confirmed dead (filled elsewhere / cancelled / reverted):
 *  the sniper must not spend ticks on them and the book greys them out. */
const osDeadOrders = new Set();

function osBuyChain(chain) {
  return String(chain || "").trim().toLowerCase() || "robinhood";
}

function osBuyKey(row) {
  const contract = String(row.contract || "").trim().toLowerCase();
  const scope = contract
    ? ["contract", contract]
    : ["collection", osLastSlug, osBuyOrderHash(row)];
  return JSON.stringify([osBuyChain(row.chain), scope, String(row.tokenId)]);
}

function osBuyOrderHash(row) {
  return String(row.orderHash || "").toLowerCase();
}

function osBuyOrderKey(row, key = osBuyKey(row)) {
  return JSON.stringify([key, osBuyOrderHash(row)]);
}

function osBuyStatus(row) {
  const key = osBuyKey(row);
  return osBuySt.get(key) || osBuySt.get(osBuyOrderKey(row, key));
}
let osBuyerBal = "";
let osGasGwei = "";
let osTraitBrowse = false;
let osSelArmed = false;
/** @type {null | "filter" | "rule"} */
let osEditor = null;
let osRuleDraft = { traitType: "", value: "", rankMax: 0, qty: 1, maxEth: null };

function osIsRare(row) {
  const r = Number(row?.rarityRank);
  if (Number.isFinite(r) && r > 0 && r <= 15) return true;
  const of = Number(row?.rarityOf);
  return Number.isFinite(r) && Number.isFinite(of) && of > 0 && r / of <= 0.05;
}

function osRarityPct(row) {
  const r = Number(row?.rarityRank);
  const of = Number(row?.rarityOf);
  if (!Number.isFinite(r) || r <= 0 || !Number.isFinite(of) || of <= 0) return null;
  return Math.max(1, Math.round((r / of) * 100));
}

function osTraitFloor() {
  if (!osTraitSelCount()) return null;
  let min = Infinity;
  for (const row of lastOsListings) {
    if (!osRowMatchesTraits(row)) continue;
    const px = Number(row.priceEth);
    if (px > 0 && px < min) min = px;
  }
  return Number.isFinite(min) ? min : null;
}

function osActiveFloor() {
  return osTraitSelCount() ? osTraitFloor() : osFloorEth;
}

function osVsFloor(price, floor) {
  if (!Number.isFinite(floor) || floor <= 0 || !Number.isFinite(price)) {
    return { text: "—", kind: "", pct: null };
  }
  const pct = ((price - floor) / floor) * 100;
  if (Math.abs(pct) < 0.35) return { text: "FLOOR", kind: "is-floor", pct: 0 };
  const sign = pct > 0 ? "+" : "";
  return {
    text: `${sign}${pct.toFixed(1)}%`,
    kind: pct < 0 ? "is-under" : "is-over",
    pct,
  };
}

function osLastSaleMap() {
  const m = new Map();
  for (const s of osSales || []) {
    if (String(s.kind || "").toLowerCase() !== "sale") continue;
    const id = String(s.tokenId || "");
    const px = Number(s.priceEth);
    if (!id || !(px > 0)) continue;
    const at = Number(s.at || 0);
    const prev = m.get(id);
    if (!prev || at >= prev.at) m.set(id, { px, at });
  }
  return m;
}

function osRanksAreReal(rows) {
  const ranks = (rows || [])
    .map((r) => Number(r.rarityRank))
    .filter((n) => Number.isFinite(n) && n > 0);
  if (ranks.length < 3) return ranks.some((n) => n > 1);
  const uniq = new Set(ranks);
  if (uniq.size === 1) return false;
  if (uniq.size <= 2 && ranks.length >= 8) return false;
  return true;
}

function osKeyTrait(row) {
  const tags = row?.tags || [];
  for (const rule of osRules) {
    if (!rule.on) continue;
    const want = `${osTraitKey(rule.traitType)}=${String(rule.value).toLowerCase()}`;
    const hit = tags.find((t) => String(t).toLowerCase() === want);
    if (hit) return hit;
  }
  const q = osTraitQuery();
  for (const f of q) {
    const want = `${osTraitKey(f.traitType)}=${String(f.value).toLowerCase()}`;
    const hit = tags.find((t) => String(t).toLowerCase() === want);
    if (hit) return hit;
  }
  return tags[0] || "";
}

function osGlobalMax() {
  const raw = parseFloat($("os-snipe-max")?.value || "");
  if (!Number.isFinite(raw)) return null;
  if (osMaxMode === "pct") {
    const fl = osActiveFloor();
    if (!(fl > 0)) return null;
    return fl * (1 + raw / 100);
  }
  return raw > 0 ? raw : null;
}

function osRuleMax(rule) {
  if (rule && Number(rule.maxEth) > 0) return Number(rule.maxEth);
  return osGlobalMax();
}

function osSniperCanArm() {
  const live = osRules.filter((r) => r.on);
  if (!live.length) return false;
  if (osGlobalMax() > 0) return true;
  return live.some((r) => Number(r.maxEth) > 0);
}

function osExecReady() {
  // 1500ms, not 400ms: at the 2s OS cadence a sub-400ms tick was rare enough
  // that EXEC READY (and with it the armed sniper's credibility) was fiction.
  return !!(buyerWallet && osGlobalMax() > 0 && osTickMs && osTickMs < 1500);
}

function osListingBorn(row) {
  const created = Number(row?.createdAt);
  if (created > 1e9) return created * 1000;
  if (created > 1e12) return created;
  return osSeenAt.get(String(row.tokenId)) || Date.now();
}

function osListedAge(row, now) {
  const ms = Math.max(0, now - osListingBorn(row));
  if (ms < 10000) return { text: `${(ms / 1000).toFixed(1)}s`, fresh: ms < 5000 };
  if (ms < 60000) return { text: `${Math.round(ms / 1000)}s`, fresh: false };
  if (ms < 3600000) return { text: `${Math.floor(ms / 60000)}m`, fresh: false };
  return { text: `${Math.floor(ms / 3600000)}h`, fresh: false };
}

function osRuleTouches(row, rule) {
  if (!rule) return false;
  if (!rule.traitType || !rule.value) return true;
  const want = `${osTraitKey(rule.traitType)}=${String(rule.value).toLowerCase()}`;
  return (row?.tags || []).some((t) => String(t).toLowerCase() === want);
}

/** Error means the order itself is gone or the wallet can never buy: retrying
 *  the same token is pointless. Everything else (timeouts, 429, network) is
 *  transient and worth a manual RETRY. */
function osErrFatal(msg) {
  return /order not valid|already (fulfilled|filled)|order expired|no longer valid|reverted on chain|insufficient (funds|balance)/i.test(
    String(msg || "")
  );
}

function osSniperVerdict(row) {
  const live = osRules.filter((r) => r.on);
  if (!live.length) return { kind: "", text: "" };
  if (osDeadOrders.has(osBuyOrderKey(row)))
    return { kind: "skip", text: "FAILED (Ignored) · DEAD / EXPIRED" };
  const tagged = (row?.tags || []).length > 0;
  const relevant = live.filter((r) => osRuleTouches(row, r));
  if (!relevant.length) {
    const needsTrait = live.some((r) => r.traitType && r.value);
    if (needsTrait && !tagged) return { kind: "skip", text: "no traits yet" };
    if (needsTrait) return { kind: "skip", text: "trait miss" };
    return { kind: "", text: "" };
  }
  const st = osBuyStatus(row);
  if (st?.state === "send") return { kind: "queued", text: "SENT" };
  if (st?.state === "ok") return { kind: "ok", text: "BOUGHT" };
  const px = Number(row.priceEth);
  let skip = "";
  for (const rule of relevant) {
    const num = osRules.indexOf(rule) + 1;
    if ((rule.bought || 0) >= (rule.qty || 1)) {
      skip = skip || "qty reached";
      continue;
    }
    // Rank filter only if OpenSea actually scored this token.
    // Unknown rank used to fail closed ("SKIP: rank —") and arm a dead sniper.
    if (rule.rankMax > 0) {
      const r = Number(row.rarityRank);
      if (Number.isFinite(r) && r > 0 && r > rule.rankMax) {
        skip = skip || `rank ${r} > ${rule.rankMax}`;
        continue;
      }
    }
    const cap = osRuleMax(rule);
    if (!(cap > 0)) {
      skip = skip || "no max set";
      continue;
    }
    if (px > cap + 1e-12) {
      skip = skip || `> Max (${px.toFixed(4)} > ${cap.toFixed(4)})`;
      continue;
    }
    return { kind: "match", text: `Rule #${num}`, ruleNum: num };
  }
  return skip ? { kind: "skip", text: skip } : { kind: "", text: "" };
}

function osMatchesRule(row, rule) {
  if (!rule?.on) return false;
  return osSniperVerdict(row).kind === "match" && osRuleTouches(row, rule);
}

function osMatchesAnyRule(row) {
  return osSniperVerdict(row).kind === "match";
}

function osTraitSelCount() {
  let n = 0;
  for (const vals of osTraitSel.values()) n += vals.size;
  return n;
}

function osTraitQuery() {
  if (osFilterMode !== "traits" || !osTraitSel.size) return [];
  const out = [];
  for (const [typ, vals] of osTraitSel) {
    for (const v of vals) out.push({ traitType: typ, value: v });
  }
  return out;
}

function osLiveInterval() {
  return OS_LIVE_MS;
}

function osTraitKey(typ) {
  return String(typ || "").trim().toLowerCase();
}

function osRowMatchesTraits(row, query) {
  const q = query || osTraitQuery();
  if (!q.length) return true;
  const tags = (row?.tags || []).map((x) => String(x).trim().toLowerCase());
  const byType = new Map();
  for (const f of q) {
    const typ = osTraitKey(f.traitType);
    if (!byType.has(typ)) byType.set(typ, []);
    byType.get(typ).push(String(f.value || "").trim().toLowerCase());
  }
  for (const [typ, vals] of byType) {
    const hit = vals.some((v) => tags.includes(`${typ}=${v}`));
    if (!hit) return false;
  }
  return true;
}

function osRowVisible(row) {
  if (osFilterMode === "traits" && osTraitSelCount()) return osRowMatchesTraits(row);
  return true;
}

function osFilterStorageKey(slug) {
  return `osbuy_filter_${slug || ""}`;
}

function saveOsFilterState(slug) {
  const s = slug || osLastSlug || parseOsCollectionSlug($("os-snipe-slug")?.value || "");
  if (!s) return;
  const sel = {};
  for (const [typ, vals] of osTraitSel) sel[typ] = [...vals];
  try {
    localStorage.setItem(
      osFilterStorageKey(s),
      JSON.stringify({ mode: osFilterMode, sel })
    );
  } catch {
    /* ignore */
  }
}

function loadOsFilterState(slug) {
  osTraitSel.clear();
  osFilterMode = "all";
  if (!slug) return;
  try {
    const raw = localStorage.getItem(osFilterStorageKey(slug));
    if (!raw) return;
    const o = JSON.parse(raw);
    if (o?.mode === "traits" || o?.mode === "all") {
      osFilterMode = o.mode;
    }
    if (o?.sel && typeof o.sel === "object") {
      for (const [typ, vals] of Object.entries(o.sel)) {
        if (!typ || !Array.isArray(vals) || !vals.length) continue;
        osTraitSel.set(typ, new Set(vals.map(String)));
      }
    }
    if (osFilterMode === "traits" && !osTraitSel.size) osFilterMode = "all";
  } catch {
    /* ignore */
  }
}

function syncOsFilterChips() {
  document.querySelectorAll(".os-fchip").forEach((btn) => {
    const on = btn.dataset.osFilter === osFilterMode;
    btn.classList.toggle("is-on", on);
    btn.setAttribute("aria-pressed", on ? "true" : "false");
    if (btn.dataset.osFilter === "traits") {
      const n = osTraitSelCount();
      btn.textContent = n
        ? `${t("osbuy.filterTraits")} · ${n}`
        : t("osbuy.filterTraits");
    }
  });
}

function openOsEditor(mode) {
  osEditor = mode;
  osTraitBrowse = true;
  if (mode === "filter") osFilterMode = "traits";
  const slug = osLastSlug || parseOsCollectionSlug($("os-snipe-slug")?.value || "");
  if (slug) loadOsTraits(slug).catch(() => {});
  const rank = $("os-rule-rank");
  const qty = $("os-rule-qty");
  const maxSel = $("os-rule-max");
  if (rank) rank.value = osRuleDraft.rankMax > 0 ? String(osRuleDraft.rankMax) : "";
  if (qty) qty.value = String(osRuleDraft.qty || 1);
  if (maxSel) maxSel.value = osRuleDraft.maxEth > 0 ? "custom" : "global";
  $("os-rule-max-eth")?.classList.toggle("hidden", !(osRuleDraft.maxEth > 0));
  renderOsTraitPanel();
}

function closeOsEditor() {
  osEditor = null;
  osTraitBrowse = false;
  renderOsTraitPanel();
}

function setOsFilterMode(mode) {
  const next = mode === "traits" ? "traits" : "all";
  osFilterMode = next;
  if (next === "traits") openOsEditor("filter");
  else closeOsEditor();
  syncOsFilterChips();
  saveOsFilterState();
  renderOsListings();
}

function toggleOsTrait(typ, value) {
  const tname = String(typ || "").trim();
  const v = String(value || "").trim();
  if (!tname || !v) return;
  if (osEditor === "rule") {
    if (osRuleDraft.traitType === tname && osRuleDraft.value === v) {
      osRuleDraft.traitType = "";
      osRuleDraft.value = "";
    } else {
      osRuleDraft.traitType = tname;
      osRuleDraft.value = v;
    }
    renderOsTraitPanel();
    return;
  }
  const cur = osTraitSel.get(tname) || new Set();
  if (cur.has(v)) {
    cur.delete(v);
    if (!cur.size) osTraitSel.delete(tname);
    else osTraitSel.set(tname, cur);
  } else {
    cur.add(v);
    osTraitSel.set(tname, cur);
  }
  if (osTraitSel.size && osFilterMode !== "traits") osFilterMode = "traits";
  saveOsFilterState();
  syncOsFilterChips();
  renderOsTraitPanel();
  renderOsListings();
  if (osLastSlug) {
    scanOsListings({ classify: true, silent: true }).catch(() => {});
  }
}

function clearOsTraits() {
  osTraitSel.clear();
  saveOsFilterState();
  syncOsFilterChips();
  renderOsTraitPanel();
  renderOsListings();
  if (osLastSlug) scanOsListings({ classify: false, silent: true }).catch(() => {});
}

function osTraitCatsFromListings() {
  const map = new Map();
  for (const row of lastOsListings) {
    for (const raw of row.tags || []) {
      const s = String(raw);
      const i = s.indexOf("=");
      if (i < 1) continue;
      const typ = s.slice(0, i);
      const val = s.slice(i + 1);
      if (!typ || !val) continue;
      if (!map.has(typ)) map.set(typ, new Map());
      const vals = map.get(typ);
      vals.set(val, (vals.get(val) || 0) + 1);
    }
  }
  return [...map.entries()]
    .map(([traitType, vals]) => ({
      traitType,
      values: [...vals.entries()]
        .map(([value, count]) => ({ value, count }))
        .sort((a, b) => b.count - a.count || a.value.localeCompare(b.value)),
    }))
    .sort((a, b) => a.traitType.localeCompare(b.traitType));
}

function mergedOsTraitCats() {
  return osTraitCats.length ? osTraitCats : osTraitCatsFromListings();
}

async function loadOsTraits(slug) {
  const s = parseOsCollectionSlug(slug || "");
  if (!s) {
    osTraitCats = [];
    osTraitSlug = "";
    osTraitErr = "";
    renderOsTraitPanel();
    return;
  }
  if (osTraitSlug === s && osTraitCats.length) {
    renderOsTraitPanel();
    return;
  }
  if (osTraitBusy) return;
  osTraitBusy = true;
  osTraitErr = "";
  renderOsTraitPanel();
  try {
    const r = await invoke("os_collection_traits", { slug: s });
    osTraitCats = r?.categories || [];
    osTraitSlug = s;
    osTraitErr = osTraitCats.length ? "" : "";
    if (!osTraitOpen.size) {
      for (const c of osTraitCats.slice(0, 4)) osTraitOpen.add(c.traitType);
    }
  } catch (e) {
    osTraitErr = String(e).slice(0, 160);
    osLastErr = osTraitErr.slice(0, 80);
    if (!osTraitCats.length) osTraitCats = [];
  } finally {
    osTraitBusy = false;
    renderOsTraitPanel();
  }
}

function renderOsTraitBar() {
  const bar = $("os-filter-bar") || $("os-trait-bar");
  if (!bar) return;
  bar.innerHTML = "";
  if (osEditor === "rule") {
    const inner = $("os-trait-bar");
    if (inner && inner !== bar) {
      inner.innerHTML = osRuleDraft.traitType && osRuleDraft.value
        ? ""
        : `<span class="os-trait-hint">Trait: Any</span>`;
      if (osRuleDraft.traitType && osRuleDraft.value) {
        const chip = document.createElement("span");
        chip.className = "os-trait-chip";
        chip.innerHTML = `<b>${escapeHtml(osRuleDraft.traitType)}</b> ${escapeHtml(osRuleDraft.value)}`;
        inner.appendChild(chip);
      }
    }
  }
  for (const [typ, vals] of osTraitSel) {
    for (const v of vals) {
      const chip = document.createElement("span");
      chip.className = "os-trait-chip";
      chip.innerHTML = `<b>${escapeHtml(typ)}</b> ${escapeHtml(v)}`;
      const x = document.createElement("button");
      x.type = "button";
      x.textContent = "×";
      x.addEventListener("click", () => toggleOsTrait(typ, v));
      chip.appendChild(x);
      bar.appendChild(chip);
    }
  }
}

function renderOsTraitPanel() {
  renderOsTraitBar();
  const panel = $("os-trait-panel");
  const selHost = $("os-trait-sel");
  const catsHost = $("os-trait-cats");
  const clearBtn = $("btn-os-traits-clear");
  const qEl = $("os-trait-q");
  if (!panel || !selHost || !catsHost) return;
  const open = !!osEditor;
  panel.classList.toggle("hidden", !open);
  const title = $("os-editor-title");
  if (title) {
    title.textContent =
      osEditor === "rule" ? "CREATE AUTO-BUY RULE" : "Filter listings";
  }
  const fields = $("os-rule-fields");
  if (fields) fields.classList.toggle("hidden", osEditor !== "rule");
  if (selHost) selHost.innerHTML = "";
  const n = osTraitSelCount();
  if (clearBtn) clearBtn.classList.toggle("hidden", !n || osEditor === "rule");
  const q = String(qEl?.value || "").trim().toLowerCase();
  catsHost.innerHTML = "";
  const cats = mergedOsTraitCats();
  if (osTraitBusy && !cats.length) {
    catsHost.innerHTML = `<div class="os-trait-hint">${escapeHtml(t("osbuy.traitsLoad"))}</div>`;
    return;
  }
  if (!osLastSlug && !osTraitSlug) {
    catsHost.innerHTML = `<div class="os-trait-hint">${escapeHtml(t("osbuy.traitsEmpty"))}</div>`;
    return;
  }
  if (!cats.length) {
    catsHost.innerHTML = `<div class="os-trait-hint">${escapeHtml(
      osTraitErr || t("osbuy.traitsNone")
    )}</div>`;
    return;
  }
  for (const cat of cats) {
    const vals = (cat.values || []).filter((x) => {
      if (!q) return true;
      const typ = String(cat.traitType || "").toLowerCase();
      const val = String(x.value || "").toLowerCase();
      return typ.includes(q) || val.includes(q);
    });
    if (q && !vals.length) continue;
    const open = q || osTraitOpen.has(cat.traitType);
    const box = document.createElement("div");
    box.className = "os-trait-cat";
    const h = document.createElement("button");
    h.type = "button";
    h.className = "os-trait-cat-h";
    const picked =
      osEditor === "rule"
        ? osRuleDraft.traitType === cat.traitType
          ? 1
          : 0
        : osTraitSel.get(cat.traitType)?.size || 0;
    h.innerHTML = `<span>${escapeHtml(cat.traitType)}${picked ? ` · ${picked}` : ""}</span><span class="n">${vals.length}</span>`;
    h.addEventListener("click", () => {
      if (osTraitOpen.has(cat.traitType)) osTraitOpen.delete(cat.traitType);
      else osTraitOpen.add(cat.traitType);
      renderOsTraitPanel();
    });
    box.appendChild(h);
    if (open) {
      const wrap = document.createElement("div");
      wrap.className = "os-trait-vals";
      for (const item of vals) {
        const btn = document.createElement("button");
        btn.type = "button";
        const on =
          osEditor === "rule"
            ? osRuleDraft.traitType === cat.traitType && osRuleDraft.value === item.value
            : !!osTraitSel.get(cat.traitType)?.has(item.value);
        btn.className = "os-trait-val" + (on ? " is-on" : "");
        const cnt = Number(item.count) > 0 ? `<span class="n">${Number(item.count)}</span>` : "";
        btn.innerHTML = `${escapeHtml(item.value)}${cnt}`;
        btn.addEventListener("click", () => toggleOsTrait(cat.traitType, item.value));
        wrap.appendChild(btn);
      }
      box.appendChild(wrap);
    }
    catsHost.appendChild(box);
  }
  if (!catsHost.childElementCount) {
    catsHost.innerHTML = `<div class="os-trait-hint">${escapeHtml(t("osbuy.traitsNone"))}</div>`;
  }
}

function osAtFloor(row, floor) {
  if (!osIsRare(row) || !Number.isFinite(floor) || floor <= 0) return false;
  return Number(row.priceEth) <= floor * OS_FLOOR_SLACK + 1e-12;
}

function playOsRareAlert() {
  try {
    const ctx = ensureMintAudio();
    if (!ctx) return;
    const tone = (freq, when, dur, gain) => {
      const o = ctx.createOscillator();
      const g = ctx.createGain();
      o.type = "square";
      o.frequency.value = freq;
      g.gain.setValueAtTime(0.0001, when);
      g.gain.exponentialRampToValueAtTime(gain, when + 0.015);
      g.gain.exponentialRampToValueAtTime(0.0001, when + dur);
      o.connect(g);
      g.connect(ctx.destination);
      o.start(when);
      o.stop(when + dur + 0.02);
    };
    const t0 = ctx.currentTime;
    tone(740, t0, 0.09, 0.16);
    tone(988, t0 + 0.1, 0.11, 0.18);
    tone(1480, t0 + 0.22, 0.16, 0.2);
  } catch {
    /* ignore */
  }
}

function maybeAlertRareNearFloor(rows, floor) {
  let n = 0;
  for (const row of rows || []) {
    if (!osAtFloor(row, floor)) continue;
    const key = `${row.tokenId}:${row.orderHash || ""}:${Number(row.priceEth).toFixed(5)}`;
    if (osAlerted.has(key)) continue;
    osAlerted.add(key);
    n += 1;
  }
  if (n) playOsRareAlert();
}

function orderedOsListings(listings) {
  const floor = osActiveFloor();
  return [...(listings || [])].sort((a, b) => {
    if (osSort === "new") {
      return (osSeenAt.get(String(b.tokenId)) || 0) - (osSeenAt.get(String(a.tokenId)) || 0);
    }
    if (osSort === "rank") {
      const ra = Number(a.rarityRank) || 9e15;
      const rb = Number(b.rarityRank) || 9e15;
      if (ra !== rb) return ra - rb;
    }
    if (osSort === "under") {
      const va = osVsFloor(Number(a.priceEth), floor).pct;
      const vb = osVsFloor(Number(b.priceEth), floor).pct;
      const na = va == null ? 9e9 : va;
      const nb = vb == null ? 9e9 : vb;
      if (na !== nb) return na - nb;
    }
    return (Number(a.priceEth) || 0) - (Number(b.priceEth) || 0);
  });
}

function mergeOsClassify(fresh, prev) {
  const byId = new Map((prev || []).map((r) => [String(r.tokenId), r]));
  return (fresh || []).map((row) => {
    const old = byId.get(String(row.tokenId));
    if (!old) return row;
    const hasNew =
      row.isLeg || row.rarityRank != null || (row.tags && row.tags.length);
    if (hasNew) return row;
    return {
      ...row,
      tags: old.tags || [],
      isLeg: old.isLeg,
      rarityRank: old.rarityRank,
      rarityOf: old.rarityOf,
      imageUrl: row.imageUrl || old.imageUrl,
      contract: row.contract || old.contract,
    };
  });
}

function osPinnedBuyerInfo() {
  if (!buyerWallet) return null;
  const w = osBuyWalletCache.find((x) => addrKey(x.address) === buyerWallet);
  const addr = w?.address || buyerWallet;
  const idx = w?.index != null ? `#${w.index}` : "";
  return { address: addr, index: w?.index, label: `${idx} ${shortAddr(addr)}`.trim() };
}

function vsFloorText(price, floor) {
  if (!Number.isFinite(floor) || floor <= 0) return { text: "—", kind: "" };
  const d = Number(price) - floor;
  if (Math.abs(d) < Math.max(floor * 0.005, 0.00005)) {
    return { text: t("osbuy.atFloor"), kind: "is-floor" };
  }
  const sign = d > 0 ? "+" : "";
  return { text: `${sign}${d.toFixed(4)}`, kind: d > 0 ? "is-above" : "is-floor" };
}

function osNavPage() {
  return document.querySelector(".nav-item.active")?.dataset.page || "";
}

function osPageOpen() {
  const p = osNavPage();
  return p === "osbuy" || p === "market";
}

/** The execution page: book poll, sniper hotkeys, buy rows. */
function osBuyPageOpen() {
  return osNavPage() === "osbuy";
}

/** The analytics page: DB-backed chart + activity tape. */
function osMarketPageOpen() {
  return osNavPage() === "market";
}

function stopOsLiveTimer() {
  if (osLiveTimer) {
    clearTimeout(osLiveTimer);
    osLiveTimer = null;
  }
}

function startOsLive() {
  osLiveWanted = true;
  syncOsLiveChip();
  renderOsSession();
  stopOsLiveTimer();
  osLiveTimer = setTimeout(() => {
    scanOsListings({ classify: false, silent: true }).catch(() => {});
  }, osLiveBackoffMs);
}

function setOsLive(on) {
  osLiveWanted = !!on;
  if (osLiveWanted && osLastSlug) startOsLive();
  else {
    stopOsLiveTimer();
    syncOsLiveChip();
    renderOsSession();
  }
}

function syncOsLiveChip() {
  const on = osMarketPageOpen() ? osMktLive : osLiveWanted;
  const btn = $("btn-os-live");
  if (btn) {
    btn.classList.toggle("is-on", on);
    btn.textContent = on ? t("osbuy.liveOn") : t("osbuy.liveOff");
  }
  // Single live indicator in the tape header: "LIVE ACTIVITY ●". The pill
  // elements stay in the DOM (hidden) so older references keep working.
  const dot = $("os-act-live-dot");
  if (dot) {
    dot.classList.toggle("is-on", on);
    dot.title = on ? "Live feed on" : "Live feed off";
  }
  const label = on ? "LIVE" : "off";
  for (const id of ["os-live-pill", "os-act-live"]) {
    const el = $(id);
    if (!el) continue;
    el.textContent = label;
    el.classList.toggle("is-on", on);
  }
}

function osAgeText(ms) {
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  return `${Math.floor(s / 3600)}h ago`;
}

function osExplorerTx(chain, hash) {
  if (!hash) return "";
  const map = {
    robinhood: "https://robinhoodchain.blockscout.com/tx/",
    robinhood_chain: "https://robinhoodchain.blockscout.com/tx/",
    ink: "https://explorer.inkonchain.com/tx/",
    ink_chain: "https://explorer.inkonchain.com/tx/",
    "57073": "https://explorer.inkonchain.com/tx/",
    arc: "https://explorer.arc.io/tx/",
    arc_chain: "https://explorer.arc.io/tx/",
    "5042": "https://explorer.arc.io/tx/",
    unichain: "https://uniscan.xyz/tx/",
    unichain_chain: "https://uniscan.xyz/tx/",
    "130": "https://uniscan.xyz/tx/",
  };
  const base = map[String(chain || "robinhood").toLowerCase()] || map.robinhood;
  return base + hash;
}

function shortContract(c) {
  const s = String(c || "").trim();
  return s.length > 12 ? `${s.slice(0, 6)}…${s.slice(-4)}` : s || "—";
}

function renderOsSession() {
  syncOsLiveChip();
  const nameEl = $("os-col-name");
  const img = $("os-col-img");
  const chainEl = $("os-col-chain");
  const contractEl = $("os-col-contract");
  const meta = $("os-col-meta");
  const info = osColInfo;
  if (nameEl) {
    // The app chrome already says "OS Buy" — the header title is the
    // COLLECTION's name (slug while metadata loads, blank before that),
    // never a second generic title.
    nameEl.textContent = info?.name || osLastSlug || "";
    nameEl.title = info?.name || osLastSlug || "";
  }
  if (chainEl) chainEl.textContent = info?.chain || "—";
  const bName = $("osb-col-name");
  if (bName) {
    bName.textContent = info?.name || osLastSlug || "OS Buy";
    bName.title = info?.name || osLastSlug || "";
  }
  const bChain = $("osb-col-chain");
  if (bChain) bChain.textContent = info?.chain || "—";
  const bImg = $("osb-col-img");
  if (bImg) {
    if (info?.imageUrl) {
      bImg.src = info.imageUrl;
      bImg.classList.remove("hidden");
    } else bImg.classList.add("hidden");
  }
  const bContract = $("osb-col-contract");
  if (bContract) {
    const bc = info?.contract || "";
    bContract.textContent = bc ? shortContract(bc) : osLastSlug ? osLastSlug : "—";
    bContract.title = bc || "collection contract unknown";
  }
  if (img) {
    if (info?.imageUrl) {
      img.src = info.imageUrl;
      img.classList.remove("hidden");
    } else img.classList.add("hidden");
  }
  if (contractEl) {
    const c = info?.contract || "";
    contractEl.textContent = c ? shortContract(c) : (osLastSlug ? osLastSlug : "—");
    contractEl.title = c || "collection contract unknown";
  }
  // OpenSea deep link: only when the API actually provided one.
  const osBtn = $("btn-os-os");
  if (osBtn) {
    const url = info?.openseaUrl || (osLastSlug ? `https://opensea.io/collection/${osLastSlug}` : "");
    if (url) {
      osBtn.disabled = false;
      osBtn.title = "Open on OpenSea";
      osBtn.onclick = () => window.open(url, "_blank", "noopener");
    } else {
      osBtn.disabled = true;
      osBtn.title = "No OpenSea URL yet";
      osBtn.onclick = null;
    }
  }
  if (meta) {
    if (!osLastSlug) {
      meta.textContent = t("osbuy.boardEmpty");
    } else {
      const supply = info?.totalSupply != null ? Number(info.totalSupply).toLocaleString() : "—";
      const roy = info ? `${Number(info.royaltyPct || 0).toFixed(0)}%` : "—";
      meta.textContent = `supply ${supply} · royalty ${roy} · ${info?.chain || "—"}`;
    }
  }
  syncOsFavBtn();
  renderOsHeaderMetrics();
  renderOsMarketStrip();
  renderOsDiag();
  window.OsTerminalChart?.setWallet?.(buyerWallet || "");
}

function osSalesWindow(sec) {
  const cut = Date.now() / 1000 - sec;
  const sales = (osSales || []).filter(
    (s) => {
      const k = String(s.kind || "").toLowerCase();
      return (k === "sale" || k === "buy" || k === "fill") && Number(s.at || 0) >= cut;
    }
  );
  const vol = sales.reduce((a, s) => a + (Number(s.priceEth) || 0), 0);
  return { n: sales.length, vol };
}

function renderOsMarketStrip() {
  const mkt = $("os-mkt");
  if (!mkt) return;
  const w5 = osSalesWindow(300);
  const floor = osFloorEth != null ? osFloorEth.toFixed(4) : "—";
  const tf = osTraitFloor();
  const traitLabel = [...osTraitSel.entries()]
    .map(([k, v]) => `${k}=${[...v][0]}`)
    .filter(Boolean)[0];
  const offer = osBestOffer
    ? `${Number(osBestOffer.priceEth).toFixed(4)} ${osBestOffer.symbol || "WETH"}`
    : "—";
  // Exact total only from a full-book count (osListedTotal); a loaded
  // row count is a lower bound and must read as one, not as the total.
  const listed =
    osListedTotal != null
      ? osListedTotal
      : lastOsListings.length
        ? `≥${lastOsListings.length}`
        : "—";
  const kv = (k, v, cls) =>
    `<span class="osx-kv"><span class="k">${k}</span><span class="v${cls ? " " + cls : ""}">${v}</span></span>`;
  let html = kv("Floor", floor, "hot");
  if (tf != null && traitLabel) {
    html += kv(`${traitLabel} floor`, tf.toFixed(4), "ok");
  }
  html +=
    kv("Best offer", escapeHtml(offer)) +
    kv("Listed", String(listed)) +
    kv("Sales 5m", String(w5.n)) +
    kv("Vol 5m", `${w5.vol.toFixed(2)} Ξ`);
  mkt.innerHTML = html;
  const exec = $("os-exec-line");
  if (exec) {
    const pin = osPinnedBuyerInfo();
    const live = osLiveWanted ? "● LIVE" : "○ off";
    const rpcMs = osTickMs || 0;
    const rpcCls = !rpcMs ? "" : rpcMs > 1500 ? "bad" : rpcMs > 400 ? "warn" : rpcMs >= 150 ? "" : "ok";
    const rpcMark = rpcMs > 1500 ? " ⚠⚠" : rpcMs > 400 ? " ⚠" : "";
    const feed = osLastScanAt ? `${Math.max(0, Date.now() - osLastScanAt)}ms` : "—";
    const ready = osExecReady();
    exec.innerHTML = [
      pin ? `Wallet ${escapeHtml(pin.label)}` : t("osbuy.pinFirst"),
      osBuyerBal || "",
      `<span class="osx-kv"><span class="k">FEED</span><span class="v ${rpcCls}">${rpcMs ? rpcMs + "ms" + rpcMark : "—"}</span></span>`,
      `<span class="osx-kv"><span class="k">Feed</span><span class="v">${feed}</span></span>`,
      ready
        ? `<span class="osx-kv"><span class="v ok">● EXEC READY</span></span>`
        : `<span class="osx-kv"><span class="v">${live}</span></span>`,
    ]
      .filter(Boolean)
      .join("  ");
  }
  const oc = $("os-1click-badge");
  if (oc) oc.classList.toggle("hidden", !buyerWallet);
  renderOsBadges();
  const page = $("page-osbuy");
  if (page) page.classList.toggle("os-ready", !!osLastSlug);
  const vsH = $("os-col-vs");
  if (vsH) vsH.textContent = osTraitSelCount() ? "vs trait floor" : "vs floor";
  const rarH = $("os-col-rar");
  if (rarH) rarH.textContent = "Listed";
  const unit = $("os-max-unit");
  if (unit) unit.textContent = osMaxMode === "pct" ? "%" : "Ξ";
  const traitsBtn = $("btn-os-traits");
  if (traitsBtn) {
    const n = osTraitSelCount();
    traitsBtn.textContent = n ? `Traits · ${n}` : t("osbuy.filterTraits");
    traitsBtn.classList.toggle("is-on", osEditor === "filter" || n > 0);
  }
}

function renderOsMarketHead() {
  renderOsSession();
}

function renderOsDiag() {
  const el = $("os-diag-body");
  if (!el) return;
  const lag = osLastScanAt ? `${Math.round((Date.now() - osLastScanAt) / 100) / 10}s` : "—";
  el.textContent = [
    `poll ${osTickMs || "—"}ms  lag ${lag}`,
    `listings ${lastOsListings.length}  sales ${osSales.length}  ${osLiveWanted ? "rec" : "idle"}`,
    osLastErr ? `err ${osLastErr}` : "stream ok",
  ].join("\n");
}

function noteConfirmedSale(sale) {
  const sk = String(sale.kind || "sale").toLowerCase();
  if (sk !== "sale" && sk !== "buy" && sk !== "fill") return;
  const id = String(sale.tokenId || "");
  if (!id) return;
  // Still in the book = not sold. A dropout without a sale is also not sold.
  if (lastOsListings.some((r) => String(r.tokenId) === id)) return;
  if (!osSeenAt.has(id) && !osLastPx.has(id)) return;
  const px = Number(sale.priceEth || 0);
  if (!(px > 0)) return;
  const at = Number(sale.at || 0);
  if (at && at < Date.now() / 1000 - 20) return;
  osSoldMap.set(id, {
    row: {
      tokenId: sale.tokenId,
      priceEth: px,
      rarityRank: sale.rarityRank,
      rarityOf: sale.rarityOf,
      imageUrl: sale.imageUrl,
      tags: sale.tags || [],
    },
    goneAt: Date.now(),
  });
}

function clearOsRowEls() {
  for (const el of osRowEls.values()) el.remove();
  osRowEls.clear();
  const empty = $("os-stream")?.querySelector(".os-empty");
  if (empty) empty.remove();
}

function osRowKey(row) {
  return `${row._sold ? "s" : "l"}:${row.tokenId}`;
}

function osRowBadge(row, now, floor) {
  const id = String(row.tokenId);
  const ageMs = row._sold ? row._goneAt : osSeenAt.get(id) || now;
  const isNew = !row._sold && now - ageMs < OS_NEW_MS;
  const near = !row._sold && osAtFloor(row, floor);
  const changed = !row._sold && osChangedAt.has(id) && now - osChangedAt.get(id) < OS_NEW_MS;
  if (row._sold) return { kind: "sold", text: t("osbuy.sold"), cls: "is-sold", ageMs };
  if (near) return { kind: "hot", text: t("osbuy.nearFloor"), cls: "is-hot", ageMs };
  if (changed) return { kind: "chg", text: t("osbuy.chg"), cls: "", ageMs };
  if (isNew) return { kind: "new", text: t("osbuy.new"), cls: "is-new", ageMs };
  return { kind: "", text: "", cls: "", ageMs };
}

function osRowSig(row, now, floor) {
  const b = osRowBadge(row, now, floor);
  const orderKey = osBuyOrderKey(row);
  // NOTE: deliberately excludes the "listed 5s ago" age text — it changes
  // every second, which turned the signature comparison into "always
  // different" and forced a full innerHTML rebuild of every row on every
  // poll. Age is refreshed by the lightweight `updateOsAges` ticker instead.
  return [
    b.kind,
    Number(row.priceEth || 0).toFixed(6),
    row.rarityRank || "",
    (row.tags || []).join(","),
    row.imageUrl || "",
    osBuyingId != null ? "1" : "0",
    buyerWallet ? "1" : "0",
    osSniperOn ? osSniperVerdict(row).text : "",
    orderKey,
    osDeadOrders.has(orderKey) ? "1" : "0",
    osBuyStatus(row)?.state || "",
  ].join("|");
}

function osTagHtml(row) {
  const qKeys = new Set(
    osTraitQuery().map(
      (f) => `${osTraitKey(f.traitType)}=${String(f.value).toLowerCase()}`
    )
  );
  return (row.tags || []).slice(0, 3).map((raw) => {
    const s = String(raw);
    return qKeys.has(s.toLowerCase())
      ? `<span class="hit">${escapeHtml(s)}</span>`
      : escapeHtml(s);
  });
}

/** Cheapest live price + its token id, computed once per render pass. The old
 *  per-row filter+reduce made every render O(n²) — with a 1000+-row deep book
 *  that alone froze the page at a 1s tick cadence. */
let osFlagStats = { cheapest: Infinity, lowestId: null };

function computeOsFlagStats() {
  let cheapest = Infinity;
  let lowestId = null;
  for (const r of lastOsListings) {
    if (r._sold) continue;
    const p = Number(r.priceEth);
    if (p > 0 && p < cheapest) {
      cheapest = p;
      lowestId = String(r.tokenId);
    }
  }
  osFlagStats = { cheapest, lowestId };
}

function osHotFlags(row, now, floor, rows) {
  const flags = [];
  const age = osListedAge(row, now);
  if (!row._sold && age.fresh) flags.push("NEW");
  const vs = osVsFloor(Number(row.priceEth), floor);
  if (!row._sold && vs.kind === "is-under") flags.push("UNDER FLOOR");
  if (!row._sold && String(row.tokenId) === osFlagStats.lowestId) flags.push("LOWEST");
  const v = osSniperVerdict(row);
  if (v.kind === "match") flags.push("AUTO MATCH");
  return flags;
}

function fillOsRowEl(div, row, now, floor) {
  const id = String(row.tokenId);
  const bookFloor = osActiveFloor();
  const vs = osVsFloor(Number(row.priceEth), bookFloor);
  const trait = osKeyTrait(row);
  const flags = osHotFlags(row, now, bookFloor);
  const verdict = osSniperOn ? osSniperVerdict(row) : { kind: "", text: "" };
  const showFlags = flags.filter((f) => f !== "AUTO MATCH" || verdict.kind !== "match");
  const flagHtml = showFlags
    .map((f) => `<span class="osx-hot ${f.toLowerCase().replace(/\s+/g, "-")}">${f}</span>`)
    .join("");
  const img = row.imageUrl
    ? `<img class="os-thumb" src="${escapeHtml(row.imageUrl)}" loading="lazy" decoding="async" alt="" />`
    : `<div class="os-thumb ph">#</div>`;
  const st = osBuyStatus(row);
  const dead = osDeadOrders.has(osBuyOrderKey(row));
  const flash = !row._sold && now - osListingBorn(row) < OS_FLASH_MS;
  let cls = "os-row osx-row";
  if (row._sold) cls += " is-sold";
  else if (flash) cls += " is-new";
  if (flags.includes("UNDER FLOOR") || flags.includes("LOWEST")) cls += " is-low";
  if (verdict.kind === "match") cls += " is-trait";
  if (dead && !row._sold) cls += " is-dead";
  if (osSelArmed && div._osIdx === osSelIdx) cls += " is-sel";
  div.className = cls;
  const age = osListedAge(row, now);
  const vsText = vs.kind === "is-floor" ? "FLOOR" : vs.text;
  const px = Number(row.priceEth || 0).toFixed(4);
  const buyLabel = st
    ? st.state === "send"
      ? "SENDING"
      : st.state === "ok"
        ? "BOUGHT"
        : st.state === "err"
          ? dead
            ? "FAILED ⓘ"
            : "↻ RETRY"
          : `BUY · ${px}`
    : `BUY · ${px}`;
  let verdictHtml = "";
  if (dead && !row._sold) {
    verdictHtml = `<span class="osx-verdict is-dead">DEAD / EXPIRED</span>`;
  } else if (verdict.kind === "match") {
    verdictHtml = `<span class="osx-verdict is-match">AUTO MATCH (${escapeHtml(verdict.text)})</span>`;
  } else if (verdict.kind === "skip") {
    verdictHtml = `<span class="osx-verdict is-skip">SKIP: ${escapeHtml(verdict.text)}</span>`;
  } else if (verdict.kind === "ok") {
    verdictHtml = `<span class="osx-verdict is-match">BOUGHT</span>`;
  }
  const rankTxt = Number(row.rarityRank) > 0 ? `#${Number(row.rarityRank)}` : "—";
  div.innerHTML = `
    <div class="osx-idline">
      ${img}
      <div class="osx-meta">
        <div class="osx-token">#${escapeHtml(id)}${flagHtml}</div>
        <div class="osx-trait">${escapeHtml(trait || "—")}</div>
      </div>
    </div>
    <div class="osb-cell osb-token">#${escapeHtml(id)}</div>
    <div class="osb-cell os-px">${px}</div>
    <div class="osb-cell osx-vs ${vs.kind}">${escapeHtml(vsText)}</div>
    <div class="osb-cell osb-rank">${escapeHtml(rankTxt)}</div>
    <div class="osb-cell os-rar osx-age${age.fresh ? " is-fresh" : ""}">${escapeHtml(age.text)}</div>
    <div class="osb-cell osx-verdict-cell">${verdictHtml}</div>
    <div class="osb-cell os-row-actions"></div>
  `;
  const actions = div.querySelector(".os-row-actions");
  if (!row._sold && !dead) {
    const buy = document.createElement("button");
    buy.type = "button";
    buy.className =
      "os-buy-btn osx-buy primary" +
      (st?.state === "send" ? " is-send" : st?.state === "ok" ? " is-ok" : st?.state === "err" ? " is-err" : "");
    buy.textContent = buyLabel;
    const busy = !buyerWallet || osBuyingId != null || st?.state === "send" || st?.state === "ok";
    buy.disabled = st?.state === "err" ? false : busy;
    buy.title = st?.state === "err" && st.msg ? st.msg.slice(0, 160) : buyerWallet ? "Enter / 1–9" : t("osbuy.pinFirst");
    buy.addEventListener("click", () => {
      const current = div._osRow;
      const now = osBuyStatus(current);
      if (now?.state === "err") {
        if (osErrFatal(now.msg)) {
          showOsErrPop(current);
          return;
        }
        // transient failure — RETRY clears the stuck error state
        osBuySt.delete(osBuyOrderKey(current));
      }
      if (now?.state === "send" || now?.state === "ok") return;
      buyOsListingRow(current);
    });
    actions.appendChild(buy);
  } else if (!row._sold && dead) {
    const info = document.createElement("button");
    info.type = "button";
    info.className = "os-buy-btn osx-buy is-err";
    info.textContent = "FAILED ⓘ";
    info.title = st?.msg ? st.msg.slice(0, 160) : "order dead";
    info.addEventListener("click", () => showOsErrPop(div._osRow));
    actions.appendChild(info);
  }
}

function renderOsListings() {
  const host = $("os-stream");
  if (!host) return;
  const now = Date.now();
  const floor = osFloorEth;
  computeOsFlagStats();
  for (const [id, rec] of [...osSoldMap]) {
    if (now - rec.goneAt > OS_SOLD_MS) osSoldMap.delete(id);
  }
  const live = lastOsListings.filter(
    (r) => !osHidden.has(osBuyOrderKey(r)) && !osSoldMap.has(String(r.tokenId))
  );
  const visible = live.filter(osRowVisible);
  const show = orderedOsListings(visible);
  const soldRows = [...osSoldMap.values()]
    .filter(
      (s) =>
        Number(s.row?.priceEth) > 0 &&
        osRowVisible(s.row)
    )
    .sort((a, b) => b.goneAt - a.goneAt)
    .map((s) => ({ ...s.row, _sold: true, _goneAt: s.goneAt }));
  const rows = [...soldRows, ...show];
  const nEl = $("os-list-count");
  if (nEl) {
    const fl = osFloorEth != null ? ` · floor ${osFloorEth.toFixed(4)}` : "";
    const total = Math.max(osListedTotal ?? 0, live.length);
    nEl.textContent =
      total > show.length
        ? `${show.length} / ${total}${fl}`
        : `${show.length}${fl}`;
  }
  const note = $("os-floor-note");
  if (note) {
    const tf = osActiveFloor();
    if (tf > 0) {
      const at = show.filter((r) => Math.abs(Number(r.priceEth) - tf) < 1e-9).length;
      const lab = osTraitSelCount()
        ? `${[...osTraitSel.entries()].map(([k, v]) => [...v][0] || k)[0] || "Trait"} floor`
        : "Floor";
      note.textContent = at
        ? `${lab} ${tf.toFixed(4)} Ξ · ${at} listing${at === 1 ? "" : "s"} at floor`
        : "";
    } else note.textContent = "";
  }
  const emptyNeed =
    !rows.length && osFilterMode === "traits" && osTraitSelCount();
  let empty = host.querySelector(".os-empty");
  if (emptyNeed) {
    if (!empty) {
      empty = document.createElement("div");
      empty.className = "os-trait-hint os-empty";
      empty.style.padding = "14px 12px";
      host.appendChild(empty);
    }
    empty.textContent = t("osbuy.noTraitMatch");
  } else if (empty) {
    empty.remove();
  }
  if (osSelIdx >= rows.length) osSelIdx = rows.length - 1;
  const keep = new Set();
  const want = [];
  let idx = 0;
  for (const row of rows) {
    const id = String(row.tokenId);
    if (!osSeenAt.has(id) && !row._sold) osSeenAt.set(id, now);
    const key = osRowKey(row);
    keep.add(key);
    let el = osRowEls.get(key);
    const rowIdx = idx++;
    const sig = osRowSig(row, now, floor) + `|${rowIdx === osSelIdx ? 1 : 0}`;
    if (!el) {
      el = document.createElement("div");
      el._osRow = row;
      el._osIdx = rowIdx;
      el.addEventListener("click", (e) => {
        if (e.target.closest("button")) return;
        osSelArmed = true;
        osSelIdx = el._osIdx || 0;
        renderOsListings();
      });
      fillOsRowEl(el, row, now, floor);
      el.dataset.sig = sig;
      osRowEls.set(key, el);
    } else if (el.dataset.sig !== sig) {
      el._osRow = row;
      el._osIdx = rowIdx;
      fillOsRowEl(el, row, now, floor);
      el.dataset.sig = sig;
    } else {
      el._osRow = row;
      el._osIdx = rowIdx;
      const age = el.querySelector(".osx-age");
      if (age) {
        const ageMs = row._sold ? row._goneAt : osSeenAt.get(id) || now;
        age.textContent = osListedAge(row, now).text;
      }
    }
    want.push(el);
  }
  for (const [k, el] of osRowEls) {
    if (!keep.has(k)) {
      el.remove();
      osRowEls.delete(k);
    }
  }
  let prev = null;
  for (const el of want) {
    if (prev ? prev.nextSibling !== el : host.firstChild !== el) {
      host.insertBefore(el, prev ? prev.nextSibling : host.firstChild);
    }
    prev = el;
  }
}

function osActKindLabel(kind) {
  const k = String(kind || "").toLowerCase();
  if (k === "buy" || k === "sale") return t("osbuy.buyEvt");
  if (k === "fill") return t("osbuy.fillEvt");
  if (k === "listing") return t("osbuy.listedEvt");
  if (k === "offer") return t("osbuy.offerEvt");
  if (k === "cancel") return t("osbuy.cancelEvt");
  if (k === "transfer") return t("osbuy.xferEvt");
  return k || t("osbuy.buyEvt");
}

// The tape itself is rendered by renderOsActivity() in the terminal section
// below — this stub keeps the i18n label helper above reachable.

function syncOsPinBtn() {
  const btn = $("btn-os-pin");
  if (!btn) return;
  const cur = addrKey(($("os-snipe-wallet")?.value || "").trim());
  const on = !!cur && cur === buyerWallet;
  btn.textContent = on ? "★" : "☆";
  btn.classList.toggle("is-active", on);
}

function syncOsBuyerUi() {
  const pick = $("os-buyer-pick");
  const card = $("os-buyer-card");
  const pinned = osPinnedBuyerInfo();
  if (pick) pick.classList.toggle("hidden", !!pinned);
  if (card) card.classList.toggle("hidden", !pinned);
  if (pinned) {
    const addrEl = $("os-buyer-addr");
    if (addrEl) addrEl.textContent = pinned.label;
  }
  syncOsPinBtn();
  renderOsSession();
  renderOsListings();
}

async function refreshOsBuyerBalance() {
  const bal = $("os-buyer-bal");
  const info = osPinnedBuyerInfo();
  if (!bal || !info) {
    if (bal) bal.textContent = "";
    return;
  }
  osBuyerBal = "";
  bal.textContent = t("osbuy.balWait");
  const chain =
    lastOsListings.find((r) => r.chain)?.chain || "robinhood";
  try {
    const rows = await invoke("wallet_balances", {
      input: { walletAddresses: [info.address], chain },
    });
    const r = rows?.[0];
    if (r?.balanceEth != null) {
      osBuyerBal = `${Number(r.balanceEth).toFixed(4)} Ξ`;
      bal.textContent = t("osbuy.bal", { eth: Number(r.balanceEth).toFixed(4) });
      renderOsMarketStrip();
    } else {
      bal.textContent = r?.error || "—";
    }
  } catch {
    bal.textContent = "—";
  }
}

async function loadOsBuyWallets() {
  const sel = $("os-snipe-wallet");
  if (!sel) return;
  if (!walletMetaLoaded) await loadWalletMeta();
  const prev = sel.value;
  sel.innerHTML = "";
  try {
    const list = await invoke("list_wallets");
    osBuyWalletCache = list || [];
    if (!list?.length) {
      sel.innerHTML = `<option value="">${escapeHtml(t("osbuy.needVault"))}</option>`;
      syncOsBuyerUi();
      return;
    }
    const pinnedFirst = buyerWallet
      ? [...list].sort(
          (a, b) =>
            (addrKey(b.address) === buyerWallet ? 1 : 0) -
            (addrKey(a.address) === buyerWallet ? 1 : 0)
        )
      : list;
    attachWalletSelectSearch("os-snipe-wallet", loadOsBuyWallets);
    for (const w of walletSelectFiltered("os-snipe-wallet", pinnedFirst, prev)) {
      const opt = document.createElement("option");
      opt.value = w.address;
      const star = addrKey(w.address) === buyerWallet ? "★ " : "";
      opt.textContent = `${star}${w.index}. ${shortAddr(w.address)}`;
      sel.appendChild(opt);
    }
    const saved = buyerWallet
      ? list.find((w) => addrKey(w.address) === buyerWallet)?.address
      : null;
    if (prev && [...sel.options].some((o) => o.value === prev)) {
      sel.value = prev;
    } else if (saved) {
      sel.value = saved;
    } else if (list.length) {
      sel.value = list[0].address;
    }
  } catch {
    osBuyWalletCache = [];
    sel.innerHTML = `<option value="">${escapeHtml(t("osbuy.needVault"))}</option>`;
  }
  syncOsBuyerUi();
  refreshOsBuyerBalance().catch(() => {});
}

function mergeOsWindow(fresh, prev) {
  const byId = new Map((prev || []).map((r) => [String(r.tokenId), r]));
  const freshIds = new Set((fresh || []).map((r) => String(r.tokenId)));
  let freshMax = 0;
  for (const row of fresh || []) {
    const p = Number(row.priceEth) || 0;
    if (p > freshMax) freshMax = p;
    const id = String(row.tokenId);
    const old = byId.get(id);
    byId.set(
      id,
      old
        ? {
            ...row,
            tags: row.tags && row.tags.length ? row.tags : old.tags || [],
            isLeg: row.isLeg || old.isLeg,
            rarityRank: row.rarityRank ?? old.rarityRank,
            rarityOf: row.rarityOf ?? old.rarityOf,
            imageUrl: row.imageUrl || old.imageUrl,
            contract: row.contract || old.contract,
          }
        : row
    );
  }
  const out = [];
  for (const row of byId.values()) {
    if (freshIds.has(String(row.tokenId))) {
      row._miss = 0;
      out.push(row);
      continue;
    }
    row._miss = (row._miss || 0) + 1;
    // Prune only tokens the /best window actually covers: anything priced at
    // or below the page's most expensive row MUST have appeared if it were
    // still listed, so two misses mean it sold or was cancelled. Tokens above
    // the ceiling may simply be off-page — keep those until the next deep.
    const covered = freshMax > 0 && Number(row.priceEth) <= freshMax + 1e-12;
    if (covered && row._miss >= 2) continue;
    out.push(row);
  }
  return out;
}

function applyOsReport(r, { merge } = {}) {
  if (r.slug && osLastSlug && r.slug !== osLastSlug) {
    lastOsListings = [];
    merge = false;
    osListedTotal = null;
  }
  osLastSlug = r.slug || osLastSlug;
  osFloorEth = r.floorEth != null ? Number(r.floorEth) : osFloorEth;
  osLastScanAt = Date.now();
  const fresh = r.listings || [];
  const next =
    merge && r.partial && lastOsListings.length
      ? mergeOsWindow(fresh, lastOsListings)
      : merge
        ? mergeOsClassify(fresh, lastOsListings)
        : fresh;
  const now = Date.now();
  lastOsListings = next;
  // Only an EXACT full-book count (paged to feed exhaustion, listedExact)
  // is authoritative. A partial poll (/best window, page-budget cap,
  // deadline stop) is a lower bound: it must never become the collection
  // total — keep the previous exact value instead; unknown stays null.
  // A fully exhausted empty book is an exact 0.
  if (r.listedExact) osListedTotal = Number(r.listed) || 0;
  const imgById = new Map();
  for (const s of osSales) {
    if (s?.imageUrl) imgById.set(String(s.tokenId), s.imageUrl);
  }
  for (const row of lastOsListings) {
    const id = String(row.tokenId);
    if (!osSeenAt.has(id)) osSeenAt.set(id, now);
    osSoldMap.delete(id);
    if (!row.imageUrl && imgById.has(id)) row.imageUrl = imgById.get(id);
    const prev = osLastPx.get(id);
    const sig = `${row.orderHash || ""}:${Number(row.priceEth).toFixed(6)}`;
    if (prev && prev !== sig) osChangedAt.set(id, now);
    osLastPx.set(id, sig);
  }
  maybeAlertRareNearFloor(lastOsListings, osFloorEth);
  // Bounded bookkeeping: these Maps grew forever over a long sniping session
  // (one entry per token ever seen), slowly degrading every lookup.
  if (osSeenAt.size > 3000 || osLastPx.size > 3000 || osChangedAt.size > 3000) {
    const alive = new Set(lastOsListings.map((r) => String(r.tokenId)));
    for (const m of [osSeenAt, osLastPx, osChangedAt]) {
      for (const k of m.keys()) if (!alive.has(k)) m.delete(k);
    }
  }
  if (osAlerted.size > 2000) osAlerted.clear();
  const msg = $("os-snipe-msg");
  if (msg) {
    const floor = osFloorEth != null ? osFloorEth.toFixed(4) : "—";
    const qn = osTraitSelCount();
    const extra =
      osFilterMode === "traits" && qn
        ? ` · ${t("osbuy.traitsN", { n: qn })}`
        : "";
    msg.textContent = `${lastOsListings.length} listings · floor ${floor}${extra}`;
  }
  renderOsSession();
  renderOsListings();
  osChartFeed({
    cheapest: osFlagStats.cheapest < Infinity ? osFlagStats.cheapest : 0,
    listedTotal: osListedTotal,
    depthPrices: lastOsListings.map((r) => Number(r.priceEth)).filter((p) => p > 0),
  });
  if (osFilterMode === "traits") renderOsTraitPanel();
  fireOsSniper();
}

async function loadOsCollectionInfo(slug) {
  try {
    osColInfo = await invoke("os_collection_info", { slug });
    renderOsSession();
  } catch (e) {
    osLastErr = String(e).slice(0, 80);
  }
}

async function loadOsSales(slug) {
  if (osSalesBusy) return;
  osSalesBusy = true;
  try {
    osSales = (await invoke("os_collection_sales", { slug })) || [];
    osSalesAt = Date.now();
    const cutoff = Date.now() / 1000 - 20;
    let sold = false;
    for (const s of osSales) {
      if (s.at && s.at >= cutoff) {
        const before = osSoldMap.size;
        noteConfirmedSale(s);
        if (osSoldMap.size !== before) sold = true;
      }
    }
    renderOsActivity();
    if (sold) renderOsListings();
    osChartOnSales(osSales);
  } catch (e) {
    osLastErr = String(e).slice(0, 80);
  } finally {
    osSalesBusy = false;
  }
}

async function scanOsListings({ classify = false, silent = false } = {}) {
  const slug = parseOsCollectionSlug($("os-snipe-slug")?.value || osLastSlug || "");
  const msg = $("os-snipe-msg");
  if (!slug) {
    if (!silent && msg) msg.textContent = t("osbuy.boardEmpty");
    return;
  }
  if (osScanBusy) return;
  osScanBusy = true;
  if ($("os-snipe-slug")) $("os-snipe-slug").value = slug;
  try {
    localStorage.setItem("osbuy_slug", slug);
  } catch {
    /* ignore */
  }
  if (!silent && msg) msg.textContent = "OpenSea…";
  const t0 = Date.now();
  try {
    const traits = osTraitQuery();
    const missing = lastOsListings.filter(
      (x) => !(x.tags && x.tags.length) || !x.imageUrl
    ).length;
    const classifyNew = classify ? 24 : Math.min(3, missing || 0);
    const deep =
      classify ||
      !lastOsListings.length ||
      (!osLastPollFailed && Date.now() - osDeepAt >= OS_DEEP_MS);
    const r = await invoke("poll_os_listings", {
      slug,
      classifyNew,
      traits,
      deep,
    });
    if (deep) osDeepAt = Date.now();
    osTickMs = Date.now() - t0;
    osLastErr = "";
    osLastPollFailed = false;
    applyOsReport(r, { merge: true });
    osLiveBackoffMs = osLiveInterval();
    if (!osLiveWanted && !silent) setOsLive(true);
    if (!osColInfo || osColInfo.slug !== slug) loadOsCollectionInfo(slug).catch(() => {});
    if (!osTraitCats.length || osTraitSlug !== slug) {
      loadOsTraits(slug).catch(() => {});
    }
    // Best offer is slow-moving metadata — one call per OS_OFFER_MS, not per tick.
    if (Date.now() - osOfferAt >= OS_OFFER_MS) {
      osOfferAt = Date.now();
      loadOsBestOffer(slug).catch(() => {});
    }
    if (!silent || Date.now() - osSalesAt >= OS_SALES_MS) {
      loadOsSales(slug).catch(() => {});
    }
  } catch (e) {
    osTickMs = Date.now() - t0;
    osLastErr = String(e).slice(0, 120);
    osLastPollFailed = true;
    if (msg) msg.textContent = String(e);
    if (!silent) showToast(String(e), "err");
    // Exponential backoff: hammering a struggling API at the base interval
    // only produced an error loop (and 429s that never recovered). One 429
    // jumps straight to 8s; other errors double up to the 15s cap.
    const hitLimit = /429|rate/i.test(String(e));
    osLiveBackoffMs = Math.min(
      15000,
      Math.max(hitLimit ? 8000 : OS_LIVE_MS * 2, osLiveBackoffMs * 2)
    );
    renderOsDiag();
  } finally {
    osScanBusy = false;
    if (osLiveWanted && osBuyPageOpen() && !document.hidden) startOsLive();
    else stopOsLiveTimer();
  }
}

async function buyOsListingRow(row, { ruleNum = 0 } = {}) {
  const cap = osGlobalMax();
  if (cap != null && Number(row.priceEth) > cap + 1e-12) {
    showToast(`#${row.tokenId} ${row.priceEth} Ξ > max ${cap.toFixed(4)}`, "warn");
    return;
  }
  if (ruleNum) {
    osSniperLastMatch = { tokenId: String(row.tokenId), priceEth: Number(row.priceEth), at: Date.now() };
    renderOsSniperState();
  }
  if (!buyerWallet) {
    showToast(t("osbuy.pinFirst"), "warn");
    return;
  }
  const key = osBuyKey(row);
  const orderKey = osBuyOrderKey(row, key);
  if (osBuySt.has(key)) return;
  const info = osPinnedBuyerInfo();
  const w = info?.address || buyerWallet;
  const msg = $("os-snipe-msg");
  if (msg) msg.textContent = `BUY #${row.tokenId} @ ${row.priceEth} Ξ`;
  osBuyingId = row.tokenId;
  const pending = {
    state: "send", msg: "SENDING", at: Date.now(), ruleNum, orderKey, chain: osBuyChain(row.chain),
  };
  osBuySt.delete(orderKey);
  osBuySt.set(key, pending);
  renderOsListings();
  try {
    const out = await invoke("buy_os_listing", {
      input: {
        tokenId: row.tokenId,
        priceEth: row.priceEth,
        priceWei: row.priceWei,
        orderHash: row.orderHash,
        protocol: row.protocol,
        chain: row.chain,
        contract:
          row.contract ||
          lastOsListings.find((x) => x.contract)?.contract ||
          "",
        tags: row.tags,
        isLeg: row.isLeg,
        wallet: w,
        dryRun: false,
      },
    });
    const msgStr = String(out);
    // The server replies as soon as the tx is broadcast; the receipt is
    // confirmed in the background and arrives via `os_buy_results`. (An older
    // backend that waits for the receipt returns the final line here — treat
    // anything without the broadcast marker as already confirmed.)
    const confirming = /broadcast — confirming/i.test(msgStr);
    const hm = msgStr.match(/0x[0-9a-fA-F]{64}/);
    osBuySt.set(key, {
      ...pending,
      state: confirming ? "send" : "ok",
      msg: msgStr,
      hash: hm?.[0].toLowerCase() || "",
    });
    if (msg) msg.textContent = msgStr;
    if (!confirming) {
      // Legacy path (receipt already waited for server-side).
      if (ruleNum) {
        const rule = osRules[ruleNum - 1];
        if (rule && (rule.bought || 0) < (rule.qty || 1)) {
          rule.bought = (rule.bought || 0) + 1;
          saveOsRules();
          renderOsRules();
        }
      }
      refreshOsBuyerBalance().catch(() => {});
      scanOsListings({ classify: false, silent: true }).catch(() => {});
    }
  } catch (e) {
    const errText = String(e);
    osBuySt.delete(key);
    osBuySt.set(orderKey, { state: "err", msg: errText, at: Date.now() });
    if (osErrFatal(errText)) {
      // Order is dead (frontrun / cancelled / reverted) or the wallet can
      // never fill it. Blacklist for the sniper, grey the row, then prune it
      // from the book so dead orders do not pile up.
      osDeadOrders.add(orderKey);
      renderOsListings();
      setTimeout(() => {
        osHidden.add(orderKey);
        renderOsListings();
      }, 2500);
    } else {
      showToast(errText, "err");
    }
    if (msg) msg.textContent = errText;
  } finally {
    osBuyingId = null;
    renderOsListings();
  }
}

/** Poll server-side buy confirmations and resolve SENDING rows. The receipt
 *  wait no longer blocks the buy request (that froze every button and the
 *  sniper behind one pending tx) — it lands here instead. */
async function checkOsBuyResults() {
  if (document.hidden) return;
  const hasPending = [...osBuySt.values()].some((st) => st?.state === "send");
  if (!hasPending) return;
  let rows;
  try {
    rows = await invoke("os_buy_results");
  } catch {
    // Older backend without the command: keep the SENDING state visible.
    return;
  }
  let changed = false;
  const results = new Map((rows || []).filter((r) => r?.txHash).map((r) => [
    `${osBuyChain(r.chain)}:${String(r.txHash).toLowerCase()}`, r,
  ]));
  for (const [key, st] of osBuySt) {
    if (st.state !== "send" || !st.hash) continue;
    const r = results.get(`${st.chain}:${st.hash}`);
    if (!r) continue;
    if (r.ok) {
      osBuySt.set(key, { state: "ok", msg: String(r.message || "bought"), at: Date.now() });
      if (st.ruleNum) {
        const rule = osRules[st.ruleNum - 1];
        if (rule && (rule.bought || 0) < (rule.qty || 1)) {
          rule.bought = (rule.bought || 0) + 1;
          saveOsRules();
          renderOsRules();
        }
      }
      refreshOsBuyerBalance().catch(() => {});
      scanOsListings({ classify: false, silent: true }).catch(() => {});
    } else {
      osBuySt.delete(key);
      osBuySt.set(st.orderKey, { state: "err", msg: String(r.message || "failed"), at: Date.now() });
      if (osErrFatal(r.message)) osDeadOrders.add(st.orderKey);
      osSniperLastError = String(r.message || "buy failed").slice(0, 140);
      showToast(String(r.message || "buy failed"), "err");
    }
    changed = true;
  }
  if (changed) {
    renderOsListings();
    renderOsSniperState();
  }
}
setInterval(() => {
  checkOsBuyResults().catch(() => {});
}, 2500);

$("btn-os-scan")?.addEventListener("click", () => {
  ensureMintAudio();
  const slug = parseOsCollectionSlug($("os-snipe-slug")?.value || "");
  osTraitCats = [];
  osTraitSlug = "";
  osTraitErr = "";
  osTraitOpen.clear();
  if (slug && slug !== osLastSlug) {
    loadOsFilterState(slug);
  }
  osColInfo = null;
  lastOsListings = [];
  osSales = [];
  osSeenAt.clear();
  osSoldMap.clear();
  osHidden.clear();
  osAlerted.clear();
  osLastPx.clear();
  osChangedAt.clear();
  osActSig = "";
  osListedTotal = null;
  osDeepAt = 0;
  osSniped.clear();
  // Terminal: no data from the previous collection may survive the switch.
  if (slug && slug !== osLastSlug) {
    osDash = null;
    osDashAt = 0;
    osActRows = [];
    osActErr = "";
    window.OsTerminalChart?.setSlug?.(slug);
    try {
      const recent = [
        slug,
        ...JSON.parse(localStorage.getItem("os_recent_slugs") || "[]").filter((s) => s !== slug),
      ].slice(0, 8);
      localStorage.setItem("os_recent_slugs", JSON.stringify(recent));
    } catch {
      /* ignore */
    }
  }
  $("page-osbuy")?.classList.remove("os-switch");
  clearOsRowEls();
  setOsFilterMode(osFilterMode);
  renderOsSession();
  scanOsListings({ classify: true, silent: false });
});

$("btn-os-switch")?.addEventListener("click", () => {
  $("page-osbuy")?.classList.add("os-switch");
  $("os-snipe-slug")?.focus();
});

$("btn-os-traits-clear")?.addEventListener("click", () => clearOsTraits());

$("os-trait-q")?.addEventListener("input", () => renderOsTraitPanel());

document.querySelectorAll(".osx-sort").forEach((btn) => {
  btn.addEventListener("click", () => {
    osSort = btn.dataset.osSort || "price";
    document.querySelectorAll(".osx-sort").forEach((b) => {
      b.classList.toggle("is-on", b === btn);
    });
    renderOsListings();
  });
});

document.querySelectorAll(".osx-tab").forEach((btn) => {
  btn.addEventListener("click", () => setOsTab(btn.dataset.osTab || "listings"));
});

$("btn-os-sniper")?.addEventListener("click", () => {
  if (osSniperOn) {
    // Stop: instantly stops new attempts — in-flight confirmations still
    // resolve through checkOsBuyResults.
    osSniperOn = false;
    syncOsSniperBtn();
    saveOsRules();
    renderOsListings();
    renderOsSniperState();
    showToast("Sniper stopped", "ok");
    return;
  }
  const rdy = osSniperReadiness();
  if (!rdy.buyer) {
    flashOsBadge("os-badge-buyer");
    showToast(t("osbuy.pinFirst"), "warn");
    return;
  }
  if (!rdy.rules) {
    flashOsBadge("os-badge-rules");
    showToast("Add at least one ON rule before starting the sniper", "warn");
    return;
  }
  if (!rdy.max) {
    flashOsBadge("os-badge-max");
    showToast("Set a max price (global fallback or per-rule) before starting", "warn");
    $("os-snipe-max")?.focus();
    return;
  }
  osSniperOn = true;
  syncOsSniperBtn();
  saveOsRules();
  renderOsListings();
  renderOsSniperState();
  fireOsSniper();
  showToast("Sniper running", "ok");
});

document.querySelectorAll(".osx-max-m").forEach((btn) => {
  btn.addEventListener("click", () => {
    osMaxMode = btn.dataset.osMax === "pct" ? "pct" : "eth";
    document.querySelectorAll(".osx-max-m").forEach((b) => {
      b.classList.toggle("is-on", b === btn);
    });
    try {
      localStorage.setItem("osbuy_max_mode", osMaxMode);
    } catch {
      /* ignore */
    }
    renderOsSession();
    renderOsListings();
  });
});

$("btn-os-rule-add")?.addEventListener("click", () => addOsRuleFromPicker());
$("btn-os-rule-modal-x")?.addEventListener("click", () => closeOsRuleModal());
$("btn-os-mr-cancel")?.addEventListener("click", () => closeOsRuleModal());
$("btn-os-mr-save")?.addEventListener("click", () => saveOsRuleModal());
$("os-rule-modal")?.addEventListener("click", (e) => {
  if (e.target === e.currentTarget) closeOsRuleModal();
});
$("os-mr-rank-on")?.addEventListener("change", () => {
  const rank = $("os-mr-rank");
  if (rank) rank.disabled = !$("os-mr-rank-on")?.checked;
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !$("os-rule-modal")?.classList.contains("hidden")) closeOsRuleModal();
});
function setOsActivity(on) {
  const body = document.querySelector(".ost-body");
  if (body) body.classList.toggle("is-act-off", !on);
  const btn = $("btn-os-activity");
  if (btn) {
    btn.classList.toggle("is-on", on);
    btn.setAttribute("aria-pressed", on ? "true" : "false");
    btn.textContent = on ? "◧ Activity" : "◨ Show Activity";
  }
  $("os-activity-restore")?.classList.toggle("hidden", on);
  try {
    localStorage.setItem("os_show_activity", on ? "1" : "0");
  } catch {
    /* ignore */
  }
  // Wider chart: give the terminal a frame to relayout its canvases.
  setTimeout(() => window.OsTerminalChart?.refresh?.(), 50);
}
$("os-activity-restore")?.addEventListener("click", () => setOsActivity(true));
$("btn-os-activity")?.addEventListener("click", () => {
  setOsActivity(document.querySelector(".ost-body")?.classList.contains("is-act-off"));
});
try {
  if (localStorage.getItem("os_show_activity") === "0") setOsActivity(false);
} catch {
  /* ignore */
}
$("btn-os-tape-collapse")?.addEventListener("click", () => setOsActivity(false));
$("btn-os-refresh")?.addEventListener("click", () => {
  // Clear stuck rows: SENDING older than 120s (the confirm poll normally
  // resolves them inside the 90s server-side receipt wait) and RETRY-able errors.
  const now = Date.now();
  for (const [k, st] of osBuySt) {
    if ((st.state === "send" && now - st.at > 120_000) || st.state === "err") {
      if (!osDeadOrders.has(k)) osBuySt.delete(k);
    }
  }
  if (osLastSlug) scanOsListings({ classify: true, silent: false }).catch(() => {});
});
function updateOsLag() {
  const el = $("os-feed-lag");
  if (!el) return;
  const age = osLastScanAt ? (Date.now() - osLastScanAt) / 1000 : 0;
  // 8s ≈ several missed ticks at the 2s cadence (or one deep scan in flight).
  if (osLastScanAt && age > 8) {
    el.textContent = `⚠ Feed lagging (${age.toFixed(0)}s) — data may be stale${
      osLastErr ? ` · last error: ${osLastErr}` : ""
    }`;
    el.classList.remove("hidden");
  } else {
    el.classList.add("hidden");
  }
}
setInterval(() => {
  if (osBuyPageOpen() && !document.hidden) updateOsLag();
}, 1000);
/** Lightweight 1s ticker: refreshes the "listed 3s ago" cells without a full
 *  row re-render (rows are no longer rebuilt just because the age text
 *  changed — see osRowSig). */
function updateOsAges() {
  const now = Date.now();
  for (const el of osRowEls.values()) {
    const row = el._osRow;
    if (!row) continue;
    const cell = el.querySelector(".osx-age");
    if (cell) cell.textContent = osListedAge(row, now).text;
  }
}
setInterval(() => {
  if (osBuyPageOpen() && !document.hidden) updateOsAges();
}, 1000);
function showOsErrPop(row) {
  const st = osBuyStatus(row);
  const body = $("os-err-pop-body");
  if (!st || !body) return;
  body.textContent = st.msg || "unknown error";
  const pop = $("os-err-pop");
  pop?.classList.remove("hidden");
}
$("btn-os-err-pop-x")?.addEventListener("click", () => {
  $("os-err-pop")?.classList.add("hidden");
});
$("btn-os-traits")?.addEventListener("click", () => {
  if (osEditor === "filter") closeOsEditor();
  else openOsEditor("filter");
});
$("btn-os-editor-close")?.addEventListener("click", () => closeOsEditor());

function setOsTab(tab) {
  osTab = tab;
  document.querySelectorAll(".osx-tab").forEach((b) => {
    b.classList.toggle("is-on", b.dataset.osTab === tab);
  });
  const book = $("os-stream");
  const offers = $("os-offers-pane");
  const cols = document.querySelector(".osx-cols");
  const isList = tab === "listings";
  if (book) book.classList.toggle("hidden", !isList);
  if (cols) cols.classList.toggle("hidden", !isList);
  if (!isList && offers) {
    offers.classList.remove("hidden");
    renderOsOffersTab();
  } else if (offers) {
    offers.classList.add("hidden");
  }
  // The market chart is the always-visible workspace — no chart tab anymore.
}

// ===== Trading terminal chart (window.OsTerminalChart) ======================
// The heavy chart code lives in ui/os-terminal-chart.js: 3 synced panes
// (market / listings / RSI), canvas scatter + depth overlays, drawings.
// These thin wrappers keep the existing call sites in the feeds untouched.
function osChartMod() {
  return window.OsTerminalChart || null;
}

function osChartStatus(text) {
  osChartMod()?.status(text);
}

function osChartEnsure() {
  const m = osChartMod();
  if (!m) {
    osChartStatus("os-terminal-chart.js failed to load");
    return;
  }
  m.ensure();
}

function osChartSuspend() {
  /* nothing to tear down — the module owns its lifecycle */
}

function osChartSyncSlug() {
  const slug = osLastSlug || parseOsCollectionSlug($("os-snipe-slug")?.value || "");
  if (!slug) return;
  // One logical collection for MARKET and OS BUY: the sync daemon watches it
  // the moment either page names it.
  invoke("market_watch", { slug }).catch(() => {});
  const m = osChartMod();
  if (!m) return;
  const cur = m.currentSlug();
  if (slug !== cur) {
    m.setSlug(slug);
    m.refresh();
    osMktAfter = 0;
    osMktFloorAfter = 0;
    osMktFullAt = 0;
    marketRefresh({ force: true }).catch(() => {});
  }
}

// ===== MARKET: DB-backed chart payload (market_chart_data) ================
// SQLite → instant cached chart → the daemon fills gaps in the background.
// Incremental refreshes MERGE (§25): a stale REST answer never wipes live
// state, sales dedupe by event identity, the book keeps the newer snapshot.

let osMktLive = true;
try {
  osMktLive = localStorage.getItem("os_mkt_live") !== "0";
} catch {
  /* ignore */
}

let osMktPayload = null;
let osMktAfter = 0;
// Independent floor cursor (audit B4): the old single max(floor, events)
// cursor let a fresh floor point (server insert time) leapfrog sales the
// poll had not written yet — they were skipped by `event_time > after`
// forever. Floor and events now advance separately.
let osMktFloorAfter = 0;
// Reconnect overlap for the events cursor (audit B4): several trades can
// share one unix second, and the server reads `event_time > after`
// strictly. Re-fetching a small window and deduping by eventKey (the
// DB UNIQUE column) keeps same-second siblings instead of losing them.
const OS_MKT_EVT_OVERLAP_S = 120;
let osMktFullAt = 0;
let osMktBusy = false;
let osMktLoop = null;
let osMktErr = "";
const OS_MKT_REFRESH_MS = 8_000;
const OS_MKT_FULL_MS = 90_000;

function marketEnsureLoop() {
  if (osMktLoop) return;
  osMktLoop = setInterval(() => {
    if (!osMarketPageOpen() || document.hidden || !osLastSlug || !osMktLive) return;
    marketRefresh().catch(() => {});
  }, OS_MKT_REFRESH_MS);
}

/** Full or incremental market payload → chart + header + tape. */
async function marketRefresh({ force = false } = {}) {
  const m = osChartMod();
  const slug = osLastSlug || m?.currentSlug();
  if (!m || !slug || osMktBusy) return;
  const full = force || !osMktPayload || Date.now() - osMktFullAt > OS_MKT_FULL_MS;
  osMktBusy = true;
  try {
    const args = { slug, timeframe: m.currentTf?.() || 300 };
    if (!full && osMktAfter > 0) {
      // Overlap + eventKey dedupe: refetching 2 minutes tolerates several
      // trades in one second (strict `>` on the server would eat them).
      args.after = Math.max(0, osMktAfter - OS_MKT_EVT_OVERLAP_S);
      args.afterFloor = osMktFloorAfter;
    }
    const r = await invoke("market_chart_data", args);
    if (!r || slug !== (osLastSlug || m.currentSlug())) return;
    osMktPayload = full ? r : osMktPayload ? { ...osMktPayload, ...r } : r;
    osMktFullAt = full ? Date.now() : osMktFullAt;
    osMktErr = "";
    m.ingestMarket(r, { full });
    marketApplyHeader(r);
    marketApplyActivity(r, { full });
    marketApplySyncState(r);
    // Separate cursors (audit B4): events advance on event times only, so a
    // newer floor point can never push the sales cursor past unseen sales.
    const newestEvt = Number(r.events?.[r.events.length - 1]?.time) || 0;
    const newestFloor = Number(r.floor?.[r.floor.length - 1]?.time) || 0;
    if (newestEvt > osMktAfter) osMktAfter = newestEvt;
    if (newestFloor > osMktFloorAfter) osMktFloorAfter = newestFloor;
  } catch (e) {
    // Transient failure: keep the last rendered data, flag it (§69).
    osMktErr = String(e).slice(0, 120);
    marketApplySyncState(null);
  } finally {
    osMktBusy = false;
  }
}

function marketApplyHeader(r) {
  const c = r?.collection;
  if (!c) return;
  // Stale-while-revalidate: fresh daemon stats patch over the last-known
  // numbers; a missing field keeps the previous value (§46).
  osDash = {
    ...(osDash || {}),
    ...(c.floorPrice != null ? { floorPrice: c.floorPrice } : {}),
    ...(c.floorSymbol != null ? { floorSymbol: c.floorSymbol } : {}),
    ...(c.change1hPct != null ? { change1hPct: c.change1hPct } : {}),
    ...(c.change24hPct != null ? { change24hPct: c.change24hPct } : {}),
    ...(c.volume24h != null ? { volume24h: c.volume24h } : {}),
    ...(c.volumeSymbol != null ? { volumeSymbol: c.volumeSymbol } : {}),
    ...(c.holders != null ? { holders: c.holders } : {}),
    ...(c.listed != null ? { listed: c.listed } : {}),
    ...(c.listedPct != null ? { listedPct: c.listedPct } : {}),
  };
  osDashStale = false;
  if (!osColInfo && c.name) {
    osColInfo = {
      name: c.name,
      chain: c.chain || "",
      contract: c.contract || "",
      imageUrl: c.imageUrl || null,
      totalSupply: c.supply || null,
      royaltyPct: c.royalty != null ? c.royalty : null,
      openseaUrl: `https://opensea.io/collection/${r.slug}`,
    };
    renderOsSession();
  }
  renderOsHeaderMetrics();
}

function marketApplyActivity(r, { full = false } = {}) {
  const rows = r?.activity || [];
  if (!rows.length) {
    if (full && !osActRows.length) renderOsActivity();
    return;
  }
  if (full) {
    osActRows = rows;
  } else {
    const seen = new Set(osActRows.map((x) => `${x.kind}:${x.tokenId}:${x.at}:${x.tx}`));
    const fresh = rows.filter((x) => !seen.has(`${x.kind}:${x.tokenId}:${x.at}:${x.tx}`));
    if (!fresh.length) return;
    osActRows = [...fresh, ...osActRows].slice(0, 200);
  }
  osActErr = "";
  renderOsActivity();
}

function marketApplySyncState(r) {
  const el = $("os-sync-state");
  if (!el) return;
  let st = "CACHED";
  let cls = "is-cached";
  if (osMktErr) {
    st = "STALE";
    cls = "is-stale";
    el.title = osMktErr;
  } else if (r?.status === "LIVE") {
    st = "LIVE";
    cls = "is-live";
  } else if (r?.status === "STALE") {
    st = "STALE";
    cls = "is-stale";
  } else if (r?.status === "SYNCING") {
    st = "SYNCING";
    cls = "is-syncing";
  }
  el.textContent = st;
  el.className = "ost-sync-state " + cls;
  if (r?.coverage && !osMktErr) {
    const cov = r.coverage;
    const days = Number(cov.backfillDays) || 0;
    const pct = Math.round((Number(cov.coveredPct7d) || 0) * 100);
    const gaps = Number(cov.openGaps) || 0;
    // "Ready" is a three-factor claim: the 7d span reached AND coverage
    // essentially complete AND nothing left to repair. Backfill days alone
    // proved nothing — floor history can span 7 days while event gaps are
    // still being repaired.
    const ready = days >= 6.9 && pct >= 99 && gaps === 0;
    const gapsNote = gaps ? ` · ${gaps} gap(s) repairing` : "";
    el.title = ready
      ? `history: 7d ready (${pct}% coverage)`
      : days >= 6.9
        ? `history: 7d span reached · ${pct}% coverage${gapsNote}`
        : `history: ${days.toFixed(1)}/7 days backfilled · ${pct}% coverage${gapsNote}`;
    // Offers history is best-effort: bucket coverage is type-agnostic, so
    // a window with sales/listings stored can look covered while the
    // offer stream was budget-limited. Never imply it is complete.
    el.title += " · offers history best-effort";
    // Audit B7: the 25k sales cap means the 7-day aggregation is partial —
    // say so instead of implying the window is complete.
    if (cov.salesTruncated) {
      const from = Number(cov.aggStart)
        ? new Date(Number(cov.aggStart) * 1000).toISOString().slice(0, 16).replace("T", " ")
        : "?";
      el.title += ` · aggregation truncated at 25 000 sales (covers from ${from})`;
    }
  }
}

/** Feed the terminal from the live book poll: floor sample, fresh listing
 *  events, listed-count history, depth profile. Called by applyOsReport. */
let osNotedListedAt = 0;
function osChartFeed({ cheapest, listedTotal, depthPrices }) {
  const m = osChartMod();
  if (!m || !osLastSlug) return;
  if (osChartSyncSlug(), m.currentSlug() !== osLastSlug) return;
  const freshListings = [];
  const freshCut = Date.now() / 1000 - 150;
  for (const row of lastOsListings) {
    const born = Number(row.createdAt) || 0;
    if (born >= freshCut) {
      freshListings.push({ t: born, price: Number(row.priceEth), tokenId: row.tokenId });
    }
  }
  m.onBookReport({ cheapest, freshListings, listedTotal, depthPrices });
  // The dashboard cache should know the real listed count (server-side
  // aggregation for the next header refresh). Throttled, fire and forget.
  // Never send a guessed 0: unknown must stay unknown (None) in the cache,
  // a real 0 is a fact from the book poll.
  const listedKnown = osListedTotal != null
    ? osListedTotal
    : typeof listedTotal === "number" && listedTotal > 0
      ? listedTotal
      : null;
  if (listedKnown != null && Date.now() - osNotedListedAt > 30_000) {
    osNotedListedAt = Date.now();
    invoke("os_dashboard_note_listed", {
      slug: osLastSlug,
      listed: listedKnown,
      supply: osColInfo?.totalSupply ?? null,
    }).catch(() => {});
  }
  renderOsHeaderMetrics();
}

/** Called from loadOsSales: every confirmed sale becomes a scatter point. */
function osChartOnSales(rows) {
  osChartMod()?.onSales(rows);
}

document.addEventListener("visibilitychange", () => {
  if (!document.hidden) {
    osChartEnsure();
    if (osLastSlug && osMarketPageOpen()) marketRefresh({ force: true }).catch(() => {});
  }
});

// ===== Dashboard: header metrics + authoritative floor history ==============

let osDash = null;
let osDashAt = 0;
let osDashStale = false;
const OS_DASH_MS = 45_000;

async function loadOsDashboard(slug) {
  if (!slug || slug !== osLastSlug) return;
  if (Date.now() - osDashAt < OS_DASH_MS) return;
  osDashAt = Date.now();
  try {
    const r = await invoke("os_collection_dashboard", {
      slug,
      timeframe: osChartMod()?.chartTimeframe?.() || "one_day",
    });
    if (!r || slug !== osLastSlug) return;
    osDash = r;
    osDashStale = false;
    renderOsHeaderMetrics();
    osChartMod()?.onDashboard(r);
  } catch {
    // Rate limit / network: keep the last good numbers, mark them stale.
    osDashStale = true;
    renderOsHeaderMetrics();
  }
}

function osPctHtml(v) {
  if (v == null || !Number.isFinite(v)) return "—";
  const cls = v > 0.005 ? "pos" : v < -0.005 ? "neg" : "";
  const sign = v > 0 ? "+" : "";
  return `<span class="chg ${cls}">${sign}${v.toFixed(2)}%</span>`;
}

function osFmtNum(n) {
  return n == null ? "—" : Number(n).toLocaleString(undefined, { maximumFractionDigits: 4 });
}

function renderOsHeaderMetrics() {
  const host = $("os-metrics");
  if (!host) return;
  const d = osDash;
  const liveFloor = osFloorEth > 0 ? osFloorEth : null;
  const floorSrc = d?.floorPrice > 0 ? d.floorPrice : liveFloor;
  const floorSym = (d?.floorSymbol || "ETH").toUpperCase();
  const set = (id, html, title) => {
    const el = $(id);
    if (el) {
      el.innerHTML = html;
      if (title) el.title = title;
    }
  };
  set("os-m-floor", floorSrc != null ? `${Number(floorSrc).toFixed(4)} <span class="unit">${escapeHtml(floorSym)}</span>` : "—");
  set("os-m-1h", osPctHtml(d?.change1hPct));
  set("os-m-24h", osPctHtml(d?.change24hPct));
  const volSym = (d?.volumeSymbol || floorSym).toUpperCase();
  set("os-m-vol", d?.volume24h != null ? `${Number(d.volume24h).toFixed(4)} <span class="unit">${escapeHtml(volSym)}</span>` : "—");
  set("os-m-royalty", osColInfo?.royaltyPct != null ? `${Number(osColInfo.royaltyPct).toFixed(1)}%` : "—");
  set("os-m-supply", osFmtNum(osColInfo?.totalSupply));
  set("os-m-holders", osFmtNum(d?.holders));
  const listed = osListedTotal != null ? osListedTotal : (d?.listed ?? null);
  if (listed != null) {
    const pct = d?.listedPct != null ? `<span class="sub">${Number(d.listedPct).toFixed(1)}%</span>` : "";
    set("os-m-listed", `${osFmtNum(listed)} ${pct}`);
  } else set("os-m-listed", "—");
  if (osDashStale && d) host.classList.add("is-stale");
  else host.classList.remove("is-stale");
}

// ===== ETH/USD quote (reuse the Flip Offer source) ==========================

let osUsd = 0;
let osUsdAt = 0;
async function pollOsUsd() {
  if (Date.now() - osUsdAt < 60_000) return;
  osUsdAt = Date.now();
  try {
    const r = await invoke("flip_eth_usd");
    if (Number(r) > 0) {
      osUsd = Number(r);
      osChartMod()?.setUsdRate(osUsd);
    }
  } catch {
    /* conversion just stays disabled */
  }
}

// ===== Live Activity: universal market tape ==================================

let osActRows = [];
let osActTab = "sales";
let osActSig = "";
let osActAt = 0;
let osActErr = "";
let osActBusy = false;
const OS_ACT_MS = 4_000;

function osActTabMatches(tab, kind) {
  const k = String(kind || "").toLowerCase();
  switch (tab) {
    case "sales":
      return k === "buy" || k === "sale" || k === "fill";
    case "mints":
      return k === "mint";
    case "listings":
      return k === "listing" || k === "cancel";
    case "transfers":
      return k === "transfer";
    case "offers":
      return k === "offer" || k === "collection_offer" || k === "trait_offer";
    default:
      return false;
  }
}

async function loadOsActivity(slug, { force = false } = {}) {
  if (!slug || slug !== osLastSlug || osActBusy) return;
  if (!force && Date.now() - osActAt < OS_ACT_MS) return;
  osActBusy = true;
  osActAt = Date.now();
  try {
    const rows = (await invoke("os_collection_activity", { slug })) || [];
    if (slug !== osLastSlug) return;
    osActRows = rows;
    osActErr = "";
    // Feed own-trade detection: the pinned wallet's fills light up on chart.
    renderOsActivity();
  } catch (e) {
    // Keep the last rows on the tape; show a subtle stale warning instead.
    osActErr = String(e).slice(0, 90);
    renderOsActivity();
  } finally {
    osActBusy = false;
  }
}

function osActLabel(kind) {
  const k = String(kind || "").toLowerCase();
  if (k === "buy" || k === "sale") return "SALE";
  if (k === "fill") return "SELL";
  if (k === "mint") return "MINT";
  if (k === "listing") return "LIST";
  if (k === "cancel") return "CXL";
  if (k === "offer") return "BID";
  if (k === "collection_offer") return "COL";
  if (k === "trait_offer") return "TRAIT";
  if (k === "transfer") return "XFER";
  return k.toUpperCase() || "EVT";
}

function renderOsActivity() {
  const host = $("os-activity");
  if (!host) return;
  const me = buyerWallet ? addrKey(buyerWallet) : "";
  const rows = osActRows.filter((x) => osActTabMatches(osActTab, x.kind));
  if (osActErr && !rows.length) {
    host.innerHTML = `<div class="os-act-empty">activity feed error: ${escapeHtml(osActErr)}</div>`;
    return;
  }
  if (!rows.length) {
    // Honest empty state with real counts — if the tape is blank, the
    // numbers say WHERE it is blank (nothing fetched vs. nothing in tab).
    const salesTotal = osActRows.filter((x) => osActTabMatches("sales", x.kind)).length;
    host.innerHTML = `<div class="os-act-empty">${
      osActRows.length
        ? `no ${osActTab} events yet — fetched ${osActRows.length} (sales ${salesTotal})`
        : "waiting for the market tape… (fetched 0)"
    }</div>`;
    return;
  }
  const sig = osActTab + ":" + (osActErr ? "err:" + osActErr : "") + ":" + rows
    .slice(0, 60)
    .map((s) => `${s.kind}:${s.tokenId}:${s.at}:${s.tx}`)
    .join("|");
  if (sig === osActSig && host.childElementCount) return;
  osActSig = sig;
  const frag = document.createDocumentFragment();
  const colName = (osColInfo?.name || osLastSlug || "").slice(0, 14);
  for (const s of rows.slice(0, 80)) {
    const kind = String(s.kind || "").toLowerCase();
    const px = Number(s.price) || 0;
    const mine = me && (addrKey(s.buyer || "") === me || addrKey(s.seller || "") === me);
    const div = document.createElement("div");
    div.className = "ost-act-row" + (kind === "fill" ? " is-fill" : "") + (mine ? " is-mine" : "");
    const age = s.at ? osAgeText(s.at * 1000).replace(" ago", "") : "";
    const sym = String(s.symbol || "ETH").toUpperCase();
    div.innerHTML = `
      <span class="ost-act-kind k-${escapeHtml(kind)}">${escapeHtml(osActLabel(kind))}</span>
      <span class="ost-act-token">${escapeHtml(colName)} <b>#${escapeHtml(String(s.tokenId ?? "—"))}</b></span>
      <span class="ost-act-px">${px > 0 ? px.toFixed(4) : "—"} <span class="ost-act-sym">${escapeHtml(sym)}</span></span>
      <span class="ost-act-age">${escapeHtml(age)}</span>
    `;
    if (s.tx) {
      div.title = `${osActLabel(kind)} #${s.tokenId} · ${px} ${sym}`;
      div.addEventListener("click", () => {
        const url = osExplorerTx(s.chain, s.tx);
        if (url) window.open(url, "_blank", "noopener");
      });
    }
    div._ostActAtMs = Number(s.at) > 0 ? Number(s.at) * 1000 : 0;
    frag.appendChild(div);
  }
  if (osActErr) {
    const warn = document.createElement("div");
    warn.className = "os-act-empty is-warn";
    warn.textContent = `⚠ feed stale — ${osActErr}`;
    frag.appendChild(warn);
  }
  host.innerHTML = "";
  host.appendChild(frag);
}

function setOsActTab(tab) {
  osActTab = tab;
  document.querySelectorAll(".ost-act-tab").forEach((b) => {
    b.classList.toggle("is-on", b.dataset.osActTab === tab);
  });
  osActSig = "";
  renderOsActivity();
  try {
    localStorage.setItem("os_act_tab", tab);
  } catch {
    /* ignore */
  }
}

document.querySelectorAll(".ost-act-tab").forEach((btn) => {
  btn.addEventListener("click", () => setOsActTab(btn.dataset.osActTab || "sales"));
});
try {
  const savedActTab = localStorage.getItem("os_act_tab");
  if (savedActTab && document.querySelector(`.ost-act-tab[data-os-act-tab="${savedActTab}"]`)) {
    setOsActTab(savedActTab);
  }
} catch {
  /* ignore */
}

// ===== Header icon buttons + drawers ========================================

function osFavSlugs() {
  try {
    const a = JSON.parse(localStorage.getItem("os_fav_slugs") || "[]");
    return Array.isArray(a) ? a.filter((s) => typeof s === "string").slice(0, 12) : [];
  } catch {
    return [];
  }
}

function syncOsFavBtn() {
  const btn = $("btn-os-fav");
  if (!btn) return;
  const on = osLastSlug && osFavSlugs().includes(osLastSlug);
  btn.textContent = on ? "★" : "☆";
  btn.title = on ? `Remove ${osLastSlug} from watchlist` : `Add ${osLastSlug || "collection"} to watchlist`;
}

$("btn-os-fav")?.addEventListener("click", () => {
  if (!osLastSlug) return;
  let favs = osFavSlugs();
  if (favs.includes(osLastSlug)) favs = favs.filter((s) => s !== osLastSlug);
  else favs.unshift(osLastSlug);
  try {
    localStorage.setItem("os_fav_slugs", JSON.stringify(favs.slice(0, 12)));
  } catch {
    /* ignore */
  }
  syncOsFavBtn();
  renderOsCollectionsRecent();
});

$("btn-os-share")?.addEventListener("click", () => {
  const url = osColInfo?.openseaUrl || (osLastSlug ? `https://opensea.io/collection/${osLastSlug}` : "");
  const text = url || window.location.href;
  navigator.clipboard?.writeText(text).then(
    () => showToast("Link copied", "ok"),
    () => showToast(text, "ok")
  );
});

$("os-col-contract")?.addEventListener("click", () => {
  const c = osColInfo?.contract || "";
  if (!c) return;
  navigator.clipboard?.writeText(c).then(
    () => showToast("Contract copied", "ok"),
    () => showToast(c, "ok")
  );
});

function openOsDrawer(id) {
  $(id)?.classList.remove("hidden");
}
function closeOsDrawer(id) {
  $(id)?.classList.add("hidden");
}

document.querySelectorAll("[data-os-drawer-close]").forEach((btn) => {
  btn.addEventListener("click", () => closeOsDrawer(btn.dataset.osDrawerClose));
});

// Orders → Depth → Off: the liquidity profile modes at the price scale (§27).
$("btn-os-orders")?.addEventListener("click", (e) => {
  e.stopPropagation();
  const mode = osChartMod()?.cycleDepth?.();
  const btn = $("btn-os-orders");
  if (btn) {
    const labels = ["Orders", "Depth", "Off"];
    const idx = mode == null ? 2 : mode;
    btn.textContent = labels[idx];
    btn.classList.toggle("is-on", idx !== 2);
    btn.setAttribute("aria-pressed", idx !== 2 ? "true" : "false");
  }
});

function renderOsCollectionsRecent() {
  const host = $("os-collections-recent");
  if (!host) return;
  const favs = osFavSlugs();
  const recent = (() => {
    try {
      const a = JSON.parse(localStorage.getItem("os_recent_slugs") || "[]");
      return Array.isArray(a) ? a.filter((s) => typeof s === "string").slice(0, 8) : [];
    } catch {
      return [];
    }
  })();
  const seen = new Set();
  const items = [...favs, ...recent].filter((s) => s && !seen.has(s) && seen.add(s));
  if (!items.length) {
    host.innerHTML = `<p class="muted small">No collections yet — open one by slug above.</p>`;
    return;
  }
  host.innerHTML = "";
  for (const slug of items) {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "ost-col-recent" + (slug === osLastSlug ? " is-on" : "");
    row.innerHTML = `<span>${escapeHtml(slug)}</span><span class="ost-col-mark">${
      osFavSlugs().includes(slug) ? "★" : slug === osLastSlug ? "● live" : ""
    }</span>`;
    row.addEventListener("click", () => {
      const input = $("os-snipe-slug");
      if (input) input.value = slug;
      closeOsDrawer("os-collections-drawer");
      $("btn-os-scan")?.click();
    });
    host.appendChild(row);
  }
}

function openOsCollectionsDrawer(e) {
  e?.stopPropagation?.();
  openOsDrawer("os-collections-drawer");
  renderOsCollectionsRecent();
  const input = $("os-collections-slug");
  if (input) {
    input.value = $("os-snipe-slug")?.value || osLastSlug || "";
    input.focus();
  }
}

$("os-collections-tab")?.addEventListener("click", openOsCollectionsDrawer);
document.querySelectorAll("[data-os-collections]").forEach((btn) => {
  btn.addEventListener("click", openOsCollectionsDrawer);
});
$("btn-os-to-market")?.addEventListener("click", () => navigate("market"));
$("osb-col-contract")?.addEventListener("click", () => {
  const c = osColInfo?.contract || "";
  if (!c) return;
  navigator.clipboard?.writeText(c).then(
    () => showToast("Contract copied", "ok"),
    () => showToast(c, "ok")
  );
});

$("os-collections-slug")?.addEventListener("keydown", (e) => {
  if (e.key === "Enter") $("btn-os-collections-go")?.click();
});

$("btn-os-collections-go")?.addEventListener("click", () => {
  const v = ($("os-collections-slug")?.value || "").trim();
  const slug = parseOsCollectionSlug(v);
  if (!slug) {
    showToast("Paste a collection slug or URL", "warn");
    return;
  }
  const input = $("os-snipe-slug");
  if (input) input.value = slug;
  closeOsDrawer("os-collections-drawer");
  $("btn-os-scan")?.click();
});

document.addEventListener("click", (e) => {
  const drawer = $("os-collections-drawer");
  if (!drawer || drawer.classList.contains("hidden")) return;
  if (e.target.closest("#os-collections-drawer") || e.target.closest("[data-os-collections]") || e.target.closest("#os-collections-tab")) return;
  closeOsDrawer("os-collections-drawer");
});

// ===== Depth bid side: standing offers for the green half of the profile ====

let osBidsAt = 0;
const OS_BIDS_MS = 30_000;

async function loadOsDepthBids(slug) {
  if (!slug || slug !== osLastSlug) return;
  if (Date.now() - osBidsAt < OS_BIDS_MS) return;
  osBidsAt = Date.now();
  try {
    const rows = (await invoke("os_depth_bids", { slug })) || [];
    if (slug !== osLastSlug) return;
    // No active offers → no green bars. Bid support is never faked.
    window.OsTerminalChart?.setDepthBids?.(rows);
  } catch {
    /* bids simply stay absent until the next 30s tick */
  }
}

// The MARKET loop (marketEnsureLoop) drives tape/dashboard/bids cadence via
// the DB-backed payload; this light ticker only keeps the USD quote fresh.
setInterval(() => {
  if (!osPageOpen() || document.hidden) return;
  pollOsUsd().catch(() => {});
}, 15_000);

// A timeframe switch changes the floor-history duration the dashboard should
// carry — bypass the 45s cache once so the chart gets matching granularity.
document.addEventListener("os-tf-change", () => {
  osDashAt = 0;
  osMktFullAt = 0;
  if (osLastSlug && osMarketPageOpen()) marketRefresh({ force: true }).catch(() => {});
});

// Age refresh for the tape (cheap text swap, no DOM rebuild).
setInterval(() => {
  if (!osPageOpen() || document.hidden) return;
  for (const el of ($("os-activity")?.children || [])) {
    if (el._ostActAtMs) {
      const ageEl = el.querySelector(".ost-act-age");
      if (ageEl) ageEl.textContent = osAgeText(el._ostActAtMs).replace(" ago", "");
    }
  }
}, 15_000);

async function loadOsBestOffer(slug) {
  try {
    osBestOffer = await invoke("flip_best_offer", { slug });
  } catch {
    osBestOffer = null;
  }
  renderOsMarketStrip();
}

function renderOsOffersTab() {
  const host = $("os-offers-pane");
  if (!host) return;
  if (osTab === "col-offers") {
    const px = osBestOffer
      ? `${Number(osBestOffer.priceEth).toFixed(4)} ${osBestOffer.symbol || "WETH"} · rem ${osBestOffer.remaining}`
      : t("osbuy.noColOffer");
    host.innerHTML = `<div class="osx-offer-px">${escapeHtml(px)}</div>
      <p class="muted small">${escapeHtml(t("osbuy.offerHint"))}</p>`;
    return;
  }
  if (osTab === "trait-offers") {
    host.innerHTML = `<p class="muted">${escapeHtml(t("osbuy.traitOfferHint"))}</p>`;
    return;
  }
  host.innerHTML = `<p class="muted">${escapeHtml(t("osbuy.myBidsHint"))}</p>`;
}

function osSniperReadiness() {
  const live = osRules.filter((r) => r.on);
  return {
    buyer: !!buyerWallet,
    rules: live.length,
    max: osGlobalMax() != null || live.some((r) => Number(r.maxEth) > 0),
  };
}

function flashOsBadge(id) {
  const el = $(id);
  if (!el) return;
  el.classList.remove("is-flash");
  void el.offsetWidth;
  el.classList.add("is-flash");
}

function renderOsBadges() {
  const rdy = osSniperReadiness();
  const b = $("os-badge-buyer");
  if (b) {
    b.textContent = rdy.buyer ? "✓ Buyer ★" : "✕ No Buyer";
    b.classList.toggle("is-ok", rdy.buyer);
    b.classList.toggle("is-bad", !rdy.buyer);
  }
  const r = $("os-badge-rules");
  if (r) {
    r.textContent = rdy.rules ? `✓ Rules: ${rdy.rules}` : "✕ 0 Rules";
    r.classList.toggle("is-ok", rdy.rules > 0);
    r.classList.toggle("is-bad", !rdy.rules);
  }
  const m = $("os-badge-max");
  if (m) {
    m.textContent = rdy.max ? "✓ Max Set" : "✕ Set Max";
    m.classList.toggle("is-ok", rdy.max);
    m.classList.toggle("is-bad", !rdy.max);
  }
}

// ===== Sniper states: OFF / READY / RUNNING / MATCHED / BUYING / PAUSED ====
let osSniperLastMatch = null;
let osSniperLastError = null;

function renderOsSniperState() {
  const el = $("os-sniper-state");
  const line = $("os-sniper-status-line");
  let st = "OFF";
  let cls = "is-off";
  let txt = "Idle — pin a buyer, add rules and set a max price.";
  if (osBuyingId != null) {
    st = "BUYING";
    cls = "is-buying";
    txt = `Buying #${osBuyingId}…`;
  } else if (osSniperOn && osTickMs > 6000) {
    st = "PAUSED";
    cls = "is-paused";
    txt = `Feed latency ${osTickMs}ms — sniper holds fire.`;
  } else if (osSniperOn && osSniperLastMatch && Date.now() - osSniperLastMatch.at < 30_000) {
    st = "MATCHED";
    cls = "is-matched";
    txt = `Matched #${osSniperLastMatch.tokenId} @ ${Number(osSniperLastMatch.priceEth || 0).toFixed(4)}.`;
  } else if (osSniperOn) {
    st = "RUNNING";
    cls = "is-running";
    txt = osExecReady()
      ? `Scanning the live book (${osTickMs || "—"}ms feed).`
      : "Scanning — feed slower than 1.5s.";
  } else if (osSniperCanArm()) {
    st = "READY";
    cls = "is-ready";
    txt = "Ready — buyer, rules and max are set.";
  }
  if (el) {
    el.textContent = st;
    el.className = "osb-sn-state " + cls;
  }
  if (line) line.textContent = txt;
  const last = $("os-sniper-last");
  if (last) {
    if (osSniperLastMatch) {
      last.textContent = `Last matched: #${osSniperLastMatch.tokenId} · ${Number(osSniperLastMatch.priceEth || 0).toFixed(4)} Ξ`;
      last.classList.remove("hidden");
    } else last.classList.add("hidden");
  }
  const err = $("os-sniper-err");
  if (err) {
    if (osSniperLastError) {
      err.textContent = `Last error: ${osSniperLastError}`;
      err.classList.remove("hidden");
    } else err.classList.add("hidden");
  }
}

/** Human-readable rule list for the sniper panel (§61). */
function renderOsSniperRules() {
  const host = $("os-snipe-rules-readout");
  if (!host) return;
  const live = osRules.filter((r) => r.on);
  if (!live.length) {
    host.innerHTML = osRules.length
      ? "All rules are OFF."
      : "No rules yet — a rule says WHICH NFTs to buy.";
    return;
  }
  host.innerHTML = live
    .map((r) => {
      const i = osRules.indexOf(r) + 1;
      const mx = osRuleMax(r);
      return `#${i} ${escapeHtml(r.value ? `${r.traitType}: ${r.value}` : "any trait")}` +
        (r.rankMax > 0 ? ` · rank ≤ ${r.rankMax}` : "") +
        ` · qty ${r.bought || 0}/${r.qty || 1}` +
        (mx ? ` · max ${mx.toFixed(4)} Ξ` : " · max: global");
    })
    .join("<br>");
}

setInterval(() => {
  if (osBuyPageOpen() && !document.hidden) renderOsSniperState();
}, 2000);

function syncOsSniperBtn() {
  const btn = $("btn-os-sniper");
  if (!btn) return;
  const rdy = osSniperReadiness();
  const allReady = rdy.buyer && rdy.rules > 0 && rdy.max;
  btn.classList.toggle("is-armed", osSniperOn);
  btn.classList.toggle("is-ready", !osSniperOn && rdy.rules > 0 && rdy.max && rdy.buyer);
  btn.setAttribute("aria-pressed", osSniperOn ? "true" : "false");
  btn.textContent = osSniperOn ? "■ STOP SNIPER" : "▶ START SNIPER";
  btn.title = osSniperOn
    ? "Stop the sniper — no new buy attempts"
    : allReady
      ? "Start scanning the live book"
      : "Fix the red badges first";
  renderOsBadges();
  renderOsSniperState();
  renderOsSniperRules();
}

function saveOsRules() {
  try {
    localStorage.setItem(
      "osbuy_rules",
      JSON.stringify({ on: osSniperOn, rules: osRules, maxMode: osMaxMode })
    );
  } catch {
    /* ignore */
  }
}

function loadOsRules() {
  try {
    const o = JSON.parse(localStorage.getItem("osbuy_rules") || "null");
    if (o?.rules) {
      osRules = o.rules.map((r) => ({
        ...r,
        maxEth: Number(r.maxEth) > 0 ? Number(r.maxEth) : null,
      }));
    }
    osSniperOn = !!o?.on && osSniperCanArm();
    if (o?.maxMode === "pct" || o?.maxMode === "eth") osMaxMode = o.maxMode;
  } catch {
    osRules = [];
  }
  try {
    const m = localStorage.getItem("osbuy_max_mode");
    if (m === "pct" || m === "eth") osMaxMode = m;
  } catch {
    /* ignore */
  }
  document.querySelectorAll(".osx-max-m").forEach((b) => {
    b.classList.toggle("is-on", b.dataset.osMax === osMaxMode);
  });
  syncOsSniperBtn();
  renderOsRules();
}

function renderOsRules() {
  const host = $("os-snipe-rules");
  if (!host) return;
  host.innerHTML = "";
  osRules.forEach((rule, i) => {
    const done = (rule.bought || 0) >= (rule.qty || 1);
    const row = document.createElement("div");
    row.className = "osx-rule" + (rule.on ? "" : " is-off") + (done ? " is-done" : "");
    const gmax = osGlobalMax();
    const maxTxt = Number(rule.maxEth) > 0
      ? `<span class="osx-rc max-custom">Max: ${Number(rule.maxEth).toFixed(4)} Ξ (Custom)</span>`
      : `<span class="osx-rc max-global">Max: Global${gmax ? ` (${gmax.toFixed(4)} Ξ)` : ""}</span>`;
    row.innerHTML = `
      <span class="osx-rule-num">#${i + 1}</span>
      <span class="osx-rc">${escapeHtml(rule.value ? `${rule.traitType}: ${rule.value}` : "All traits")}</span>
      ${rule.rankMax > 0 ? `<span class="osx-rc">Rank ≤ ${rule.rankMax}</span>` : ""}
      <span class="osx-rc">Qty: ${rule.bought || 0}/${rule.qty || 1}</span>
      ${maxTxt}
      ${done ? `<span class="osx-rc done">DONE / QTY REACHED</span>` : ""}
      <span class="osx-rule-actions"></span>`;
    const actions = row.querySelector(".osx-rule-actions");
    const tog = document.createElement("button");
    tog.type = "button";
    tog.className = "chip";
    tog.textContent = rule.on ? "ON" : "OFF";
    tog.addEventListener("click", () => {
      rule.on = !rule.on;
      if (osSniperOn && !osSniperCanArm()) osSniperOn = false;
      saveOsRules();
      syncOsSniperBtn();
      renderOsRules();
      renderOsListings();
    });
    const edit = document.createElement("button");
    edit.type = "button";
    edit.className = "ghost-btn";
    edit.title = "Edit rule";
    edit.textContent = "✎";
    edit.addEventListener("click", () => openOsRuleModal(rule));
    const del = document.createElement("button");
    del.type = "button";
    del.className = "ghost-btn";
    del.title = "Delete rule";
    del.textContent = "✕";
    del.addEventListener("click", () => {
      osRules = osRules.filter((r) => r.id !== rule.id);
      if (osSniperOn && !osSniperCanArm()) osSniperOn = false;
      saveOsRules();
      syncOsSniperBtn();
      renderOsRules();
      renderOsListings();
    });
    actions.appendChild(tog);
    actions.appendChild(edit);
    actions.appendChild(del);
    host.appendChild(row);
  });
}

let osEditRuleId = null;

function openOsRuleModal(rule) {
  osEditRuleId = rule?.id || null;
  const title = $("os-rule-modal-title");
  if (title) title.textContent = rule ? `Edit Rule #${osRules.indexOf(rule) + 1}` : "Add Rule";
  const cats = mergedOsTraitCats();
  const catSel = $("os-mr-cat");
  const valSel = $("os-mr-val");
  if (catSel) {
    catSel.innerHTML =
      `<option value="">All traits</option>` +
      cats
        .map((c) => `<option value="${escapeHtml(c.traitType)}">${escapeHtml(c.traitType)}</option>`)
        .join("");
    catSel.value = rule?.traitType || "";
  }
  const fillVals = (cat, keep) => {
    if (!valSel) return;
    const list = (cats.find((c) => c.traitType === cat)?.values || [])
      .slice(0, 300)
      .map((v) => ({ value: v.value, label: `${v.value} (${v.count})` }));
    valSel.innerHTML =
      `<option value="">— any —</option>` +
      list.map((v) => `<option value="${escapeHtml(v.value)}">${escapeHtml(v.label)}</option>`).join("");
    valSel.value = keep && list.some((v) => v.value === keep) ? keep : "";
  };
  fillVals(rule?.traitType || "", rule?.value || "");
  catSel?.removeEventListener("change", catSel._mrFill);
  if (catSel) {
    catSel._mrFill = () => fillVals(catSel.value, "");
    catSel.addEventListener("change", catSel._mrFill);
  }
  const rankOn = $("os-mr-rank-on");
  const rank = $("os-mr-rank");
  const qty = $("os-mr-qty");
  const max = $("os-mr-max");
  if (rankOn) rankOn.checked = Number(rule?.rankMax) > 0;
  if (rank) {
    rank.value = Number(rule?.rankMax) > 0 ? String(rule.rankMax) : "";
    rank.disabled = !rankOn?.checked;
  }
  if (qty) qty.value = String(rule?.qty || 1);
  if (max) max.value = Number(rule?.maxEth) > 0 ? String(rule.maxEth) : "";
  $("os-rule-modal")?.classList.remove("hidden");
}

function closeOsRuleModal() {
  osEditRuleId = null;
  $("os-rule-modal")?.classList.add("hidden");
}

function saveOsRuleModal() {
  const traitType = $("os-mr-cat")?.value || "";
  const value = $("os-mr-val")?.value || "";
  const rankOn = $("os-mr-rank-on")?.checked;
  const rank = rankOn ? parseInt($("os-mr-rank")?.value || "", 10) : 0;
  const qty = parseInt($("os-mr-qty")?.value || "1", 10);
  const maxEth = parseFloat($("os-mr-max")?.value || "");
  const draft = {
    traitType: traitType && value ? traitType : "",
    value: traitType && value ? value : "",
    maxEth: Number.isFinite(maxEth) && maxEth > 0 ? maxEth : null,
    rankMax: Number.isFinite(rank) && rank > 0 ? rank : 0,
    qty: Number.isFinite(qty) && qty > 0 ? qty : 1,
  };
  const existing = osRules.find((r) => r.id === osEditRuleId);
  if (existing) Object.assign(existing, draft);
  else
    osRules.push({
      id: `${Date.now()}`,
      ...draft,
      bought: 0,
      on: true,
    });
  saveOsRules();
  closeOsRuleModal();
  syncOsSniperBtn();
  renderOsRules();
  renderOsListings();
}

function addOsRuleFromPicker() {
  const slug = osLastSlug || parseOsCollectionSlug($("os-snipe-slug")?.value || "");
  if (slug) loadOsTraits(slug).catch(() => {});
  openOsRuleModal(null);
}

function fireOsSniper() {
  if (!osSniperOn || !buyerWallet || osBuyingId != null) return;
  if (!osSniperCanArm()) {
    osSniperOn = false;
    syncOsSniperBtn();
    return;
  }
  // High feed latency = every shot is a lost race. Skip the tick (stay armed)
  // instead of burning OS API budget and gas on frontrun reverts.
  if (osTickMs > 6000) {
    const msg = $("os-snipe-msg");
    if (msg && !msg.textContent) {
      msg.textContent = `sniper paused — feed latency ${osTickMs}ms (High Latency)`;
    }
    return;
  }
  for (const rule of osRules) {
    if (!rule.on || (rule.bought || 0) >= (rule.qty || 1)) continue;
    const hit = lastOsListings.find((row) => {
      if (osSniped.has(osBuyOrderKey(row)) || osBuyStatus(row)?.state === "ok") return false;
      return osRuleTouches(row, rule) && osSniperVerdict(row).kind === "match";
    });
    if (!hit) continue;
    const key = osBuyKey(hit);
    osSniped.add(osBuyOrderKey(hit, key));
    buyOsListingRow(hit, { ruleNum: osRules.indexOf(rule) + 1 })
      .then(() => {
        if (osBuySt.get(key)?.state === "ok") {
          rule.bought = (rule.bought || 0) + 1;
          saveOsRules();
          renderOsRules();
        }
      })
      .catch(() => {});
    return;
  }
  const msg = $("os-snipe-msg");
  if (msg && !msg.textContent) {
    const sample = lastOsListings.slice(0, 20).map(osSniperVerdict).find((v) => v.text);
    if (sample) msg.textContent = `sniper idle · ${sample.text}`;
  }
}

function osTyping() {
  const a = document.activeElement;
  if (!a) return false;
  const tag = (a.tagName || "").toLowerCase();
  return tag === "input" || tag === "textarea" || tag === "select" || a.isContentEditable;
}

document.addEventListener("keydown", (e) => {
  if (!osBuyPageOpen() || osTyping()) return;
  const vis = orderedOsListings(
    lastOsListings.filter((r) => !osHidden.has(osBuyOrderKey(r)) && !osSoldMap.has(String(r.tokenId)) && osRowVisible(r))
  );
  if (e.key >= "1" && e.key <= "9") {
    const row = vis[Number(e.key) - 1];
    if (row) {
      e.preventDefault();
      buyOsListingRow(row);
    }
    return;
  }
  if (e.key === "ArrowDown") {
    e.preventDefault();
    osSelArmed = true;
    osSelIdx = Math.min(vis.length - 1, (osSelIdx < 0 ? -1 : osSelIdx) + 1);
    renderOsListings();
    const el = [...osRowEls.values()].find((n) => n._osIdx === osSelIdx);
    el?.scrollIntoView({ block: "nearest" });
    return;
  }
  if (e.key === "ArrowUp") {
    e.preventDefault();
    osSelArmed = true;
    osSelIdx = Math.max(0, osSelIdx - 1);
    renderOsListings();
    const el = [...osRowEls.values()].find((n) => n._osIdx === osSelIdx);
    el?.scrollIntoView({ block: "nearest" });
    return;
  }
  if (e.key === "Escape") {
    e.preventDefault();
    osSelArmed = false;
    osSelIdx = -1;
    renderOsListings();
    return;
  }
  if (e.key === "Enter" || e.key === " " || e.code === "Space") {
    e.preventDefault();
    const row = vis[osSelArmed ? osSelIdx : 0];
    if (row) buyOsListingRow(row);
  }
});

loadOsRules();

$("os-snipe-slug")?.addEventListener("keydown", (e) => {
  if (e.key === "Enter") $("btn-os-scan")?.click();
});

$("btn-os-live")?.addEventListener("click", () => {
  ensureMintAudio();
  if (osMarketPageOpen()) {
    osMktLive = !osMktLive;
    try {
      localStorage.setItem("os_mkt_live", osMktLive ? "1" : "0");
    } catch {
      /* ignore */
    }
    syncOsLiveChip();
    if (osMktLive && osLastSlug) marketRefresh({ force: true }).catch(() => {});
    return;
  }
  if (!osLiveWanted && !osLastSlug && !parseOsCollectionSlug($("os-snipe-slug")?.value || "")) {
    showToast(t("osbuy.boardEmpty"), "warn");
    return;
  }
  setOsLive(!osLiveWanted);
  if (osLiveWanted && osLastSlug) {
    scanOsListings({ classify: false, silent: true }).catch(() => {});
  }
});

$("os-snipe-wallet")?.addEventListener("change", syncOsPinBtn);

$("os-snipe-max")?.addEventListener("input", () => {
  if (osSniperOn && !osSniperCanArm()) {
    osSniperOn = false;
    syncOsSniperBtn();
    saveOsRules();
    showToast("Sniper disarmed — Max buy required", "warn");
  }
  renderOsSession();
  renderOsListings();
});

$("btn-os-pin")?.addEventListener("click", async () => {
  const cur = ($("os-snipe-wallet")?.value || "").trim();
  if (!cur) return;
  if (!walletMetaLoaded) await loadWalletMeta();
  buyerWallet = addrKey(cur) === buyerWallet ? "" : addrKey(cur);
  try {
    await saveWalletMeta();
    showToast(
      buyerWallet ? t("osbuy.pinned", { addr: shortAddr(cur) }) : t("osbuy.unpinned"),
      "ok"
    );
  } catch (e) {
    showToast(String(e), "err");
  }
  await loadOsBuyWallets();
});

$("btn-os-buyer-change")?.addEventListener("click", async () => {
  buyerWallet = "";
  try {
    await saveWalletMeta();
    showToast(t("osbuy.unpinned"), "ok");
  } catch (e) {
    showToast(String(e), "err");
  }
  await loadOsBuyWallets();
});

document.addEventListener("visibilitychange", () => {
  if (document.hidden) stopOsLiveTimer();
  else if (osLiveWanted && osBuyPageOpen() && osLastSlug) startOsLive();
});

let flipInv = null;
let flipSelSlug = "";
let flipOffer = null;
let flipUsd = 0;
let flipApproved = false;
let flipWalletCache = [];
let flipSelIds = new Set();

function flipPinnedInfo() {
  if (!flipWallet) return null;
  const w = flipWalletCache.find((x) => addrKey(x.address) === flipWallet);
  const addr = w?.address || flipWallet;
  return { address: addr, label: `${w?.index != null ? "#" + w.index + " " : ""}${shortAddr(addr)}` };
}

function selectedFlipCol() {
  if (!flipInv || !flipSelSlug) return null;
  return (flipInv.collections || []).find((c) => c.slug === flipSelSlug) || null;
}

function syncFlipPin() {
  const btn = $("btn-flip-pin");
  if (!btn) return;
  const cur = addrKey(($("flip-wallet")?.value || "").trim());
  const on = !!cur && cur === flipWallet;
  btn.textContent = on ? "★" : "☆";
  btn.classList.toggle("is-active", on);
}

function syncFlipWalletUi() {
  const pick = $("flip-wallet-pick");
  const card = $("flip-wallet-card");
  const pinned = flipPinnedInfo();
  if (pick) pick.classList.toggle("hidden", !!pinned);
  if (card) card.classList.toggle("hidden", !pinned);
  if (pinned && $("flip-wallet-addr")) $("flip-wallet-addr").textContent = pinned.label;
  syncFlipPin();
}

async function loadFlipWallets() {
  const sel = $("flip-wallet");
  if (!sel) return;
  if (!walletMetaLoaded) await loadWalletMeta();
  const prev = sel.value;
  sel.innerHTML = "";
  try {
    const list = await invoke("list_wallets");
    flipWalletCache = list || [];
    if (!list?.length) {
      sel.innerHTML = `<option value="">${escapeHtml(t("osbuy.needVault"))}</option>`;
      syncFlipWalletUi();
      return;
    }
    const sorted = flipWallet
      ? [...list].sort(
          (a, b) =>
            (addrKey(b.address) === flipWallet ? 1 : 0) -
            (addrKey(a.address) === flipWallet ? 1 : 0)
        )
      : list;
    attachWalletSelectSearch("flip-wallet", loadFlipWallets);
    for (const w of walletSelectFiltered("flip-wallet", sorted, prev)) {
      const opt = document.createElement("option");
      opt.value = w.address;
      opt.textContent = `${addrKey(w.address) === flipWallet ? "★ " : ""}${w.index}. ${shortAddr(w.address)}`;
      sel.appendChild(opt);
    }
    const saved = flipWallet
      ? list.find((w) => addrKey(w.address) === flipWallet)?.address
      : null;
    if (prev && [...sel.options].some((o) => o.value === prev)) sel.value = prev;
    else if (saved) sel.value = saved;
    else if (list.length) sel.value = list[0].address;
  } catch {
    flipWalletCache = [];
    sel.innerHTML = `<option value="">${escapeHtml(t("osbuy.needVault"))}</option>`;
  }
  syncFlipWalletUi();
}

function flipSortedNfts(col) {
  return [...(col?.nfts || [])].sort((a, b) => Number(a.tokenId) - Number(b.tokenId));
}

function selectedFlipNfts() {
  const col = selectedFlipCol();
  if (!col) return [];
  return flipSortedNfts(col).filter((n) => flipSelIds.has(Number(n.tokenId)));
}

function flipUsdPerToken(sym) {
  const s = String(sym || "WETH").toUpperCase();
  if (s === "ETH" || s === "WETH") return flipUsd > 0 ? flipUsd : 0;
  if (s === "USDG" || s === "USDC" || s === "USDT" || s === "DAI" || s.startsWith("USD")) return 1;
  return 0;
}

function renderFlipQuote() {
  const q = $("flip-quote");
  const btn = $("btn-flip-sell");
  const col = selectedFlipCol();
  const picked = selectedFlipNfts();
  const qty = picked.length;
  if ($("flip-qty") && col) {
    $("flip-qty").max = String(col.count);
    if (document.activeElement !== $("flip-qty")) {
      $("flip-qty").value = String(qty || "");
    }
  }
  if (!col) {
    if (q) q.textContent = t("flip.needCol");
    if (btn) btn.disabled = true;
    return;
  }
  if (!flipOffer) {
    if (q) q.textContent = t("flip.noOffer");
    if (btn) btn.disabled = true;
    return;
  }
  if (qty < 1) {
    if (q) q.textContent = t("flip.pickNfts");
    if (btn) {
      btn.disabled = true;
      btn.textContent = t("flip.sell");
    }
    return;
  }
  const unit = Number(flipOffer.priceEth || 0);
  const total = qty * unit;
  const backendUsd = Number(flipOffer.priceUsd || 0);
  const unitUsd = backendUsd > 0 ? backendUsd : flipUsdPerToken(flipOffer.symbol);
  const usd = unitUsd > 0 ? (qty * unitUsd).toFixed(2) : "—";
  if (q) {
    q.textContent = t("flip.quote", {
      n: qty,
      px: unit.toFixed(4),
      sym: flipOffer.symbol || "WETH",
      eth: total.toFixed(4),
      usd,
    });
  }
  if (btn) {
    btn.disabled = !flipWallet || !flipApproved || qty < 1;
    btn.textContent = `${t("flip.sell")} ${qty} ${col.slug}`;
  }
}

function renderFlipDesk() {
  const cols = $("flip-cols");
  const desk = $("flip-desk");
  if (cols) {
    cols.innerHTML = "";
    for (const c of flipInv?.collections || []) {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "flip-col-btn" + (c.slug === flipSelSlug ? " is-on" : "");
      b.innerHTML = `<span>${escapeHtml(c.slug)}</span><span class="n">${c.count}</span>`;
      b.addEventListener("click", () => selectFlipCollection(c.slug));
      cols.appendChild(b);
    }
  }
  const col = selectedFlipCol();
  if (desk) desk.classList.toggle("hidden", !col);
  if (!col) return;
  const live = new Set(flipSortedNfts(col).map((n) => Number(n.tokenId)));
  flipSelIds = new Set([...flipSelIds].filter((id) => live.has(id)));
  if ($("flip-col-name")) $("flip-col-name").textContent = `${col.slug} · ${col.count}`;
  const line = $("flip-offer-line");
  if (line) {
    if (flipOffer) {
      const unit = Number(flipOffer.priceEth || 0);
      const usdUnit = Number(flipOffer.priceUsd || 0) || flipUsdPerToken(flipOffer.symbol);
      const usdBit = usdUnit > 0 ? ` ≈ $${usdUnit.toFixed(2)}` : "";
      line.textContent = `${unit.toFixed(4)} ${flipOffer.symbol} / NFT${usdBit} · ${flipOffer.remaining} left`;
    } else {
      line.textContent = t("flip.noOffer");
    }
  }
  if ($("flip-appr")) {
    $("flip-appr").textContent = flipApproved ? t("flip.approved") : t("flip.needAppr");
  }
  const box = $("flip-nfts");
  if (box) {
    box.innerHTML = "";
    flipSortedNfts(col).forEach((n) => {
      const id = Number(n.tokenId);
      const d = document.createElement("button");
      d.type = "button";
      d.className = "flip-nft" + (flipSelIds.has(id) ? " is-on" : "");
      d.title = `#${id}`;
      d.innerHTML = n.imageUrl
        ? `<img src="${escapeHtml(n.imageUrl)}" alt="" /><div class="id">#${id}</div>`
        : `<div class="ph"></div><div class="id">#${id}</div>`;
      d.addEventListener("click", () => {
        if (flipSelIds.has(id)) flipSelIds.delete(id);
        else flipSelIds.add(id);
        renderFlipDesk();
      });
      box.appendChild(d);
    });
  }
  renderFlipQuote();
}

async function selectFlipCollection(slug) {
  flipSelSlug = slug;
  flipOffer = null;
  flipApproved = false;
  flipSelIds = new Set();
  const col = selectedFlipCol();
  renderFlipDesk();
  if (!col) return;
  try {
    flipOffer = await invoke("flip_best_offer", { slug: col.slug });
  } catch (e) {
    if ($("flip-log")) $("flip-log").textContent = String(e);
  }
  if (!flipUsd) {
    try {
      flipUsd = Number(await invoke("flip_eth_usd")) || 0;
    } catch {
      flipUsd = 0;
    }
  }
  const info = flipPinnedInfo();
  if (info && col.contract) {
    try {
      const st = await invoke("flip_approval_status", {
        input: {
          wallet: info.address,
          contract: col.contract,
          chain: col.chain || $("flip-chain")?.value || "robinhood",
        },
      });
      flipApproved = !!st.approved;
    } catch {
      flipApproved = false;
    }
  }
  renderFlipDesk();
}

async function refreshFlipInventory() {
  const info = flipPinnedInfo();
  const log = $("flip-log");
  if (!info) {
    if (log) log.textContent = t("flip.needPin");
    return;
  }
  if (log) log.textContent = "…";
  try {
    flipInv = await invoke("flip_inventory", {
      wallet: info.address,
      chain: $("flip-chain")?.value || "robinhood",
    });
    if (log) log.textContent = `${(flipInv.collections || []).length} collections`;
    if (flipSelSlug && !(flipInv.collections || []).some((c) => c.slug === flipSelSlug)) {
      flipSelSlug = "";
    }
    if (!flipSelSlug && flipInv.collections?.length === 1) {
      await selectFlipCollection(flipInv.collections[0].slug);
    } else renderFlipDesk();
  } catch (e) {
    if (log) log.textContent = String(e);
  }
}

$("btn-flip-pin")?.addEventListener("click", async () => {
  const cur = ($("flip-wallet")?.value || "").trim();
  if (!cur) return;
  if (!walletMetaLoaded) await loadWalletMeta();
  flipWallet = addrKey(cur) === flipWallet ? "" : addrKey(cur);
  try {
    await saveWalletMeta();
    showToast(flipWallet ? `Flip ★ ${shortAddr(cur)}` : t("flip.needPin"), "ok");
  } catch (e) {
    showToast(String(e), "err");
  }
  await loadFlipWallets();
});

$("btn-flip-change")?.addEventListener("click", async () => {
  flipWallet = "";
  try {
    await saveWalletMeta();
  } catch (e) {
    showToast(String(e), "err");
  }
  await loadFlipWallets();
});

$("btn-flip-refresh")?.addEventListener("click", () => refreshFlipInventory());
$("flip-qty")?.addEventListener("input", () => {
  const col = selectedFlipCol();
  if (!col) return;
  const nfts = flipSortedNfts(col);
  const qty = Math.max(0, Math.min(Number($("flip-qty")?.value || 0), nfts.length));
  flipSelIds = new Set(nfts.slice(0, qty).map((n) => Number(n.tokenId)));
  renderFlipDesk();
});

$("btn-flip-approve")?.addEventListener("click", async () => {
  const info = flipPinnedInfo();
  const col = selectedFlipCol();
  if (!info || !col) return showToast(t("flip.needCol"), "warn");
  try {
    const out = await invoke("flip_approve", {
      input: { wallet: info.address, contract: col.contract, chain: col.chain },
    });
    showToast(String(out), "ok");
    await selectFlipCollection(col.slug);
  } catch (e) {
    showToast(String(e), "err");
  }
});

$("btn-flip-sell")?.addEventListener("click", async () => {
  const info = flipPinnedInfo();
  const col = selectedFlipCol();
  if (!info) return showToast(t("flip.needPin"), "warn");
  if (!col || !flipOffer) return showToast(t("flip.needCol"), "warn");
  const picked = selectedFlipNfts();
  const ids = picked.map((n) => Number(n.tokenId));
  if (!ids.length) return showToast(t("flip.needPick"), "warn");
  const qty = ids.length;
  const unit = Number(flipOffer.priceEth || 0);
  const total = (qty * unit).toFixed(4);
  if (!confirm(`Sell ${qty} ${col.slug} (#${ids.join(", #")}) @ ${unit.toFixed(4)} ${flipOffer.symbol} = ${total}?`)) {
    return;
  }
  const log = $("flip-log");
  if (log) log.textContent = `selling ${qty} ${col.slug}…`;
  try {
    const rows = await invoke("flip_sell", {
      input: {
        wallet: info.address,
        slug: col.slug,
        contract: col.contract,
        chain: col.chain,
        tokenIds: ids,
        // Explicit on purpose: the server defaults every fund-moving command
        // to dry-run, and this button is the client that means it.
        dryRun: false,
      },
    });
    const ok = (rows || []).filter((r) => r.ok).length;
    if (log) {
      log.textContent = (rows || [])
        .map((r) => `#${r.tokenId} ${r.ok ? "ok" : "fail"} ${r.detail}`)
        .join(" · ");
    }
    showToast(`${ok}/${ids.length} sold ${col.slug}`, ok ? "ok" : "err");
    await refreshFlipInventory();
    if (flipSelSlug) await selectFlipCollection(flipSelSlug);
  } catch (e) {
    if (log) log.textContent = String(e);
    showToast(String(e), "err");
  }
});

// —— Calendar: upcoming OpenSea drops + manual WL scan ——————————————————————
// Phase 1 of deploy/CALENDAR.ru.md: feed + board + Recheck. The scheduled
// daemon (auto feed 90s, scan 3–6h, Telegram alerts) is phase 2.
let calFeed = null;
let calSnapshot = null;
let calFilter = "all";
let calChain = "";
let calScanning = false;
let calUnlisten = null;
let calTickTimer = null;

function calNow() {
  return Math.floor(Date.now() / 1000);
}

function calVisible() {
  const p = $("page-calendar");
  return !!p && !p.classList.contains("hidden");
}

function calEntryFor(slug) {
  const entries = (calSnapshot && calSnapshot.entries) || [];
  return entries.find((e) => e.slug === slug) || null;
}

function calStagePublic(stage) {
  return String(stage.stageType || "").toUpperCase() === "PUBLIC_SALE";
}

function calStageLive(stage, now) {
  const started = !stage.startTime || stage.startTime <= now;
  const ended = !!stage.endTime && stage.endTime <= now;
  return started && !ended;
}

function calUpcomingStart(drop) {
  const now = calNow();
  const starts = (drop.stages || [])
    .map((s) => s.startTime || 0)
    .filter((ts) => ts > now);
  return starts.length ? Math.min(...starts) : 0;
}

function calDropLive(drop) {
  const now = calNow();
  return (
    !!drop.isMinting || (drop.stages || []).some((s) => calStageLive(s, now))
  );
}

function calDropSoldOut(drop) {
  const max = drop.maxSupply;
  const total = drop.totalSupply;
  return max != null && total != null && max > 0 && total >= max;
}

/** Mirror of the backend `drop_is_actionable`: live+not sold out, or a
 * stage still ahead. Old minted-out drops with open-ended stages must not
 * reach the board even if the cached feed predates the server filter. */
function calDropActionable(drop) {
  if (calDropSoldOut(drop)) return false;
  if (drop.isMinting) return true;
  const now = calNow();
  return (drop.stages || []).some(
    (s) => (s.startTime && s.startTime > now) || calStageLive(s, now)
  );
}

function calFmtCountdown(sec) {
  if (sec <= 0) return "0m";
  const d = Math.floor(sec / 86400);
  const h = Math.floor((sec % 86400) / 3600);
  const m = Math.floor((sec % 3600) / 60);
  if (d > 0) return `${d}d ${h}h`;
  if (h > 0) return `${h}h ${m}m`;
  return `${m}m`;
}

function calDayKey(ts) {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`;
}

function calDayLabel(ts) {
  const d = new Date(ts * 1000);
  const today = new Date();
  const sameDay =
    d.getFullYear() === today.getFullYear() &&
    d.getMonth() === today.getMonth() &&
    d.getDate() === today.getDate();
  if (sameDay) return t("cal.today") || "Today";
  return d.toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" });
}

function calFmtEth(v) {
  if (v == null) return "—";
  if (v >= 1) return String(Math.round(v * 1000) / 1000);
  return String(Math.round(v * 10000) / 10000);
}

function paintCalStatus(extra) {
  const el = $("cal-status");
  if (!el) return;
  const bits = [];
  if (calFeed && calFeed.fetchedAt) {
    bits.push(
      `${t("cal.lastFeed") || "feed"}: ${new Date(calFeed.fetchedAt * 1000).toLocaleTimeString()}`
    );
  }
  if (calSnapshot && calSnapshot.lastScanAt) {
    bits.push(
      `${t("cal.lastScan") || "scan"}: ${new Date(calSnapshot.lastScanAt * 1000).toLocaleTimeString()}`
    );
  }
  if (extra) bits.push(extra);
  el.textContent = bits.join(" · ");
}

function calStageChip(entry, stage) {
  const key = (stage.label || "").trim() || stage.stageType || "";
  const st = entry && (entry.stages || []).find((s) => (s.label || "").trim() === key);
  const chip = document.createElement("span");
  chip.className = "cal-wl-chip";
  if (!st) {
    chip.classList.add("cal-wl-none");
    chip.textContent = "—";
    chip.title = t("cal.never") || "not scanned";
    return chip;
  }
  if (st.hit) {
    chip.classList.add("cal-wl-hit");
    chip.textContent = `${t("cal.eligible") || "ELIGIBLE"} ${st.eligible}`;
  } else if (st.notEligible > 0 && st.unknown === 0) {
    chip.classList.add("cal-wl-no");
    chip.textContent = `${t("cal.notEligible") || "NOT"} ${st.notEligible}`;
  } else {
    chip.classList.add("cal-wl-unknown");
    chip.textContent = `${t("cal.unknown") || "?"} ${st.unknown || ""}`.trim();
  }
  chip.title = `✓${st.eligible} ✗${st.notEligible} ?${st.unknown} / ${entry.wallets}`;
  return chip;
}

function calStageRow(drop, stage) {
  const now = calNow();
  const li = document.createElement("div");
  li.className = "cal-stage" + (calStageLive(stage, now) ? " cal-stage-live" : "");
  const name = document.createElement("span");
  name.className = "cal-stage-name";
  name.textContent = (stage.label || "").trim() || stage.stageType || "?";
  li.appendChild(name);

  const price = document.createElement("span");
  price.className = "cal-stage-price";
  price.textContent = stage.priceEth != null ? `${calFmtEth(stage.priceEth)} Ξ` : "—";
  li.appendChild(price);

  if (stage.maxPerWallet != null) {
    const max = document.createElement("span");
    max.className = "cal-stage-max";
    max.textContent = `max ${stage.maxPerWallet}`;
    li.appendChild(max);
  }

  const time = document.createElement("span");
  time.className = "cal-stage-time";
  // Absolute local time first — "22:00 · in 13m" reads on one glance; a bare
  // countdown forces mental arithmetic against the current clock.
  const hhmm = (ts) =>
    ts
      ? new Date(ts * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
      : "";
  if (calStageLive(stage, now)) {
    time.textContent = t("cal.live") || "LIVE";
  } else if (stage.startTime && stage.startTime > now) {
    time.textContent = `${hhmm(stage.startTime)} · in ${calFmtCountdown(stage.startTime - now)}`;
  } else if (stage.startTime) {
    time.textContent = `${new Date(stage.startTime * 1000).toLocaleDateString()} ${hhmm(stage.startTime)}`;
  } else {
    time.textContent = "—";
  }
  li.appendChild(time);

  if (!calStagePublic(stage)) {
    li.appendChild(calStageChip(calEntryFor(drop.slug), stage));
  } else {
    const pub = document.createElement("span");
    pub.className = "cal-wl-chip cal-wl-public";
    pub.textContent = "public";
    li.appendChild(pub);
  }
  return li;
}

function calDropCard(drop) {
  const entry = calEntryFor(drop.slug);
  const card = document.createElement("div");
  card.className = "cal-card" + (calDropLive(drop) ? " cal-card-live" : "");

  if (drop.imageUrl) {
    const img = document.createElement("img");
    img.className = "cal-card-img";
    img.src = drop.imageUrl;
    img.alt = "";
    img.loading = "lazy";
    card.appendChild(img);
  }

  const body = document.createElement("div");
  body.className = "cal-card-body";

  const head = document.createElement("div");
  head.className = "cal-card-head";
  const name = document.createElement("span");
  name.className = "cal-card-name";
  name.textContent = drop.name || drop.slug;
  head.appendChild(name);
  const chain = document.createElement("span");
  chain.className = "cal-card-chain";
  chain.textContent = drop.chain || "";
  head.appendChild(chain);
  if (calDropLive(drop)) {
    const live = document.createElement("span");
    live.className = "cal-live-badge";
    live.textContent = t("cal.live") || "LIVE";
    head.appendChild(live);
  }
  body.appendChild(head);

  const slugEl = document.createElement("div");
  slugEl.className = "cal-card-slug muted small";
  slugEl.textContent = drop.slug;
  body.appendChild(slugEl);

  if (drop.maxSupply != null || drop.totalSupply != null) {
    const sup = document.createElement("div");
    sup.className = "cal-card-supply muted small";
    sup.textContent = `${drop.totalSupply ?? "?"} / ${drop.maxSupply ?? "?"}`;
    body.appendChild(sup);
  }

  const stages = document.createElement("div");
  stages.className = "cal-stages";
  for (const s of drop.stages || []) {
    stages.appendChild(calStageRow(drop, s));
  }
  body.appendChild(stages);

  if (entry && entry.error) {
    const err = document.createElement("div");
    err.className = "cal-entry-error";
    err.textContent = entry.error;
    body.appendChild(err);
  }

  const actions = document.createElement("div");
  actions.className = "cal-card-actions";
  const recheck = document.createElement("button");
  recheck.type = "button";
  recheck.textContent = t("cal.recheck") || "Recheck";
  recheck.disabled = calScanning;
  recheck.addEventListener("click", () => calendarScan(drop.slug));
  actions.appendChild(recheck);
  const mint = document.createElement("button");
  mint.type = "button";
  mint.className = "primary";
  mint.textContent = t("cal.mint") || "Mint";
  mint.addEventListener("click", () => {
    const inp = $("wizard-slug");
    if (inp) inp.value = drop.slug;
    navigate("tasks");
  });
  actions.appendChild(mint);
  if (drop.openseaUrl && /^https:\/\/opensea\.io\//.test(drop.openseaUrl)) {
    const a = document.createElement("a");
    a.className = "cal-os-link";
    a.href = drop.openseaUrl;
    a.target = "_blank";
    a.rel = "noopener noreferrer";
    a.textContent = "↗ OpenSea";
    actions.appendChild(a);
  }
  body.appendChild(actions);

  card.appendChild(body);
  return card;
}

function calSyncChainOptions() {
  const sel = $("cal-chain");
  if (!sel || !calFeed) return;
  const chains = [...new Set(calFeed.drops.map((d) => d.chain).filter(Boolean))].sort();
  const cur = calChain;
  sel.innerHTML = "";
  const all = document.createElement("option");
  all.value = "";
  all.textContent = t("cal.allChains") || "all chains";
  sel.appendChild(all);
  for (const c of chains) {
    const o = document.createElement("option");
    o.value = c;
    o.textContent = c;
    sel.appendChild(o);
  }
  sel.value = chains.includes(cur) ? cur : "";
  calChain = sel.value;
}

function renderCalendar() {
  const list = $("cal-list");
  if (!list) return;
  list.innerHTML = "";
  const msg = $("cal-msg");
  if (msg) msg.textContent = "";

  if (!calFeed || !calFeed.drops || !calFeed.drops.length) {
    if (msg) msg.textContent = t("cal.noFeed") || "No feed yet";
    // Even with no feed, a recent scan verdict is worth showing.
    renderCalRecent(list, new Set());
    paintCalStatus();
    return;
  }

  calSyncChainOptions();

  const now = calNow();
  let drops = calFeed.drops.filter((d) => calDropActionable(d));
  if (calChain) drops = drops.filter((d) => d.chain === calChain);
  if (calFilter === "wl") {
    drops = drops.filter((d) => (d.stages || []).some((s) => !calStagePublic(s)));
  } else if (calFilter === "public") {
    drops = drops.filter(
      (d) => (d.stages || []).length > 0 && (d.stages || []).every(calStagePublic)
    );
  } else if (calFilter === "live") {
    drops = drops.filter(calDropLive);
  }

  if (!drops.length) {
    if (msg) msg.textContent = t("cal.empty") || "No drops";
    // Recent verdicts are worth showing even when the filtered board is empty.
    renderCalRecent(list, new Set());
    paintCalStatus();
    return;
  }

  // Live-only count badge: fully-live drops are off the default board (by
  // operator request), so the Live chip must advertise how many are hidden.
  const liveOnly = drops.filter((d) => calUpcomingStart(d) === 0).length;
  const liveChip = document.querySelector('[data-cal-filter="live"]');
  if (liveChip) {
    liveChip.textContent = `${t("cal.filterLive") || "Live"}${liveOnly ? ` (${liveOnly})` : ""}`;
  }

  // Upcoming-first: a drop's home group is its NEXT stage start, even when
  // an earlier stage is already live — that is the mint the operator is
  // waiting for. Drops with no future stage (already fully live) only show
  // under the Live filter, not on the default board.
  if (calFilter !== "live") {
    drops = drops.filter((d) => calUpcomingStart(d) > 0);
  }
  drops.sort((a, b) => calUpcomingStart(a) - calUpcomingStart(b));

  // Verdicts first: a WL hit on a drop that already left the board is the
  // single most valuable row on the page — it must not hide below 75 cards.
  const shownSlugs = new Set(drops.map((d) => d.slug));
  renderCalRecent(list, shownSlugs);

  let dayWrap = null;
  let dayKey = "";
  for (const d of drops) {
    const start = calUpcomingStart(d);
    const key = calDayKey(start);
    if (key !== dayKey) {
      dayKey = key;
      dayWrap = document.createElement("div");
      dayWrap.className = "cal-day";
      const label = document.createElement("div");
      label.className = "cal-day-label";
      label.textContent = calDayLabel(start);
      dayWrap.appendChild(label);
      const grid = document.createElement("div");
      grid.className = "cal-day-grid";
      dayWrap.appendChild(grid);
      list.appendChild(dayWrap);
    }
    dayWrap.querySelector(".cal-day-grid").appendChild(calDropCard(d));
  }
  paintCalStatus();
}

/** Compact cards for snapshot entries scanned in the last 24h whose drops
 * are not on the board right now. */
function renderCalRecent(list, shownSlugs) {
  const dayAgo = calNow() - 24 * 3600;
  let recent = ((calSnapshot && calSnapshot.entries) || []).filter(
    (e) => e.scannedAt >= dayAgo && !shownSlugs.has(e.slug)
  );
  if (!recent.length) return;
  // Hits on top, then freshest — the section exists so a WL hit that left
  // the board stays findable; order it like that too.
  recent.sort((a, b) => {
    const ha = (a.stages || []).some((s) => s.hit) ? 0 : 1;
    const hb = (b.stages || []).some((s) => s.hit) ? 0 : 1;
    if (ha !== hb) return ha - hb;
    return b.scannedAt - a.scannedAt;
  });
  const wrap = document.createElement("div");
  wrap.className = "cal-day";
  const label = document.createElement("div");
  label.className = "cal-day-label";
  label.textContent = t("cal.recent") || "Recently scanned";
  wrap.appendChild(label);
  const grid = document.createElement("div");
  grid.className = "cal-day-grid";
  wrap.appendChild(grid);
  list.appendChild(wrap);
  for (const e of recent) {
    grid.appendChild(calRecentCard(e));
  }
}

/** Compact card for a snapshot entry whose drop is off the board. */
function calRecentCard(entry) {
  const card = document.createElement("div");
  card.className = "cal-card cal-card-recent";
  const body = document.createElement("div");
  body.className = "cal-card-body";
  const head = document.createElement("div");
  head.className = "cal-card-head";
  const name = document.createElement("span");
  name.className = "cal-card-name";
  name.textContent = entry.name || entry.slug;
  head.appendChild(name);
  const chain = document.createElement("span");
  chain.className = "cal-card-chain";
  chain.textContent = entry.chain || "";
  head.appendChild(chain);
  body.appendChild(head);
  const slugEl = document.createElement("div");
  slugEl.className = "cal-card-slug muted small";
  slugEl.textContent = entry.slug;
  body.appendChild(slugEl);
  const stages = document.createElement("div");
  stages.className = "cal-stages";
  for (const s of entry.stages || []) {
    const row = document.createElement("div");
    row.className = "cal-stage";
    const nm = document.createElement("span");
    nm.className = "cal-stage-name";
    nm.textContent = s.label || s.stageType || "?";
    row.appendChild(nm);
    const chip = document.createElement("span");
    chip.className =
      "cal-wl-chip " +
      (s.hit ? "cal-wl-hit" : s.notEligible > 0 && s.unknown === 0 ? "cal-wl-no" : "cal-wl-unknown");
    chip.textContent = s.hit
      ? `${t("cal.eligible") || "ELIGIBLE"} ${s.eligible}`
      : s.notEligible > 0 && s.unknown === 0
        ? `${t("cal.notEligible") || "NOT"} ${s.notEligible}`
        : `${t("cal.unknown") || "?"} ${s.unknown || ""}`.trim();
    row.appendChild(chip);
    stages.appendChild(row);
  }
  body.appendChild(stages);
  const when = document.createElement("div");
  when.className = "muted small";
  when.textContent = `${t("cal.lastScan") || "scan"}: ${new Date(entry.scannedAt * 1000).toLocaleTimeString()}`;
  body.appendChild(when);
  const actions = document.createElement("div");
  actions.className = "cal-card-actions";
  const recheck = document.createElement("button");
  recheck.type = "button";
  recheck.textContent = t("cal.recheck") || "Recheck";
  recheck.disabled = calScanning;
  recheck.addEventListener("click", () => calendarScan(entry.slug));
  actions.appendChild(recheck);
  body.appendChild(actions);
  card.appendChild(body);
  return card;
}

async function loadCalendarPage() {
  const [feed, snap] = await Promise.all([
    invokeSafe("calendar_get_feed", undefined, { quiet: true, fallback: null }),
    invokeSafe("calendar_snapshot", undefined, { quiet: true, fallback: null }),
  ]);
  calFeed = feed;
  calSnapshot = snap;
  renderCalendar();
  loadCalendarWallets().catch(() => {});
  // A cached board older than 15 minutes is yesterday's news — refresh it
  // in the background instead of making the operator press the button.
  const stale = !calFeed || !calFeed.fetchedAt || calNow() - calFeed.fetchedAt > 15 * 60;
  if (stale) {
    calendarRefreshFeed().catch(() => {});
  }
}

/** Vault wallets for the card selector (addresses only, never keys). */
let calWallets = [];
/** Selected card name, "all" = the whole vault. */
let calCard = "all";

async function loadCalendarWallets() {
  if (!walletMetaLoaded) await loadWalletMeta();
  try {
    calWallets = (await invoke("list_wallets")) || [];
  } catch (_) {
    calWallets = [];
  }
  paintCalCardSelect();
}

function paintCalCardSelect() {
  const sel = $("cal-card");
  if (!sel) return;
  const counts = groupCounts();
  const names = getUniqueGroups();
  const prev = calCard;
  sel.innerHTML =
    `<option value="all">${escapeHtml(t("pick.allCards") || "All cards")} (${calWallets.length})</option>` +
    names
      .map(
        (n) =>
          `<option value="${escapeHtml(n)}">${escapeHtml(n)} (${counts.get(n) || 0})</option>`
      )
      .join("");
  sel.value = names.includes(prev) || prev === "all" ? prev : "all";
  calCard = sel.value;
}

/** Addresses of the selected card, or `null` for the whole vault. */
function calSelectedWallets() {
  if (calCard === "all") return null;
  const addrs = calWallets
    .map((w) => w.address)
    .filter((a) => a && walletGroupsOf(a).includes(calCard));
  return addrs.length ? addrs : null;
}

function calThreadCount() {
  const n = Number($("cal-threads")?.value) || 0;
  return Math.min(32, Math.max(1, Math.floor(n)));
}

function paintCalProgress(slugLabel, done, total) {
  const box = $("cal-progress");
  if (!box) return;
  if (slugLabel == null) {
    box.classList.add("hidden");
    return;
  }
  box.classList.remove("hidden");
  const slugEl = $("cal-progress-slug");
  if (slugEl) slugEl.textContent = slugLabel;
  const frac = $("cal-progress-frac");
  const bar = $("cal-progress-bar");
  const pct = total > 0 ? Math.round((done / total) * 100) : 0;
  if (frac) frac.textContent = `${done} / ${total}`;
  if (bar) bar.style.width = pct + "%";
}

async function calendarRefreshFeed() {
  const btn = $("btn-cal-refresh");
  if (btn) btn.disabled = true;
  paintCalStatus(t("cal.refreshing") || "refreshing…");
  try {
    calFeed = await invoke("calendar_refresh_feed");
    renderCalendar();
  } catch (e) {
    showToast(String(e), "warn");
    paintCalStatus();
  } finally {
    if (btn) btn.disabled = false;
  }
}

let calPollTimer = null;

function calStartPolling() {
  if (calPollTimer) clearInterval(calPollTimer);
  calPollTimer = setInterval(async () => {
    let st = null;
    try {
      st = await invoke("calendar_scan_status");
    } catch (_) {
      return;
    }
    if (!st) return;
    if (st.running) {
      paintCalProgress(st.label || "…", st.walletsDone || 0, st.walletsTotal || 0);
      return;
    }
    // Finished (or died) — stop polling, reload the verdicts.
    clearInterval(calPollTimer);
    calPollTimer = null;
    calScanning = false;
    const scanBtn = $("btn-cal-scan-all");
    const stopBtn = $("btn-cal-stop");
    if (scanBtn) scanBtn.disabled = false;
    if (stopBtn) stopBtn.classList.add("hidden");
    document.querySelectorAll(".cal-card-actions button:first-child").forEach((b) => {
      b.disabled = false;
    });
    if (st.lastError) showToast(st.lastError, "warn");
    paintCalStatus();
    // Keep the plate a moment so "201 / 201" doesn't vanish instantly.
    setTimeout(() => paintCalProgress(null), 1500);
    invokeSafe("calendar_snapshot", undefined, { quiet: true }).then((snap) => {
      calSnapshot = snap;
      renderCalendar();
    });
  }, 1500);
}

async function calendarScan(slug) {
  if (calScanning) return;
  calScanning = true;
  const scanBtn = $("btn-cal-scan-all");
  const stopBtn = $("btn-cal-stop");
  if (scanBtn) scanBtn.disabled = true;
  if (stopBtn) stopBtn.classList.remove("hidden");
  document.querySelectorAll(".cal-card-actions button:first-child").forEach((b) => {
    b.disabled = true;
  });
  paintCalProgress(t("cal.scanning") || "Scanning…", 0, 0);
  paintCalStatus(t("cal.scanning") || "Scanning…");

  const input = {
    concurrency: calThreadCount(),
  };
  if (slug) input.slug = slug;
  const wallets = calSelectedWallets();
  if (wallets) input.walletAddresses = wallets;

  try {
    // The server runs the pass detached; this call only validates+launches,
    // so a dropped phone connection can no longer kill the scan.
    await invoke("calendar_scan", { input });
    calStartPolling();
  } catch (e) {
    showToast(String(e), "warn");
    calScanning = false;
    if (scanBtn) scanBtn.disabled = false;
    if (stopBtn) stopBtn.classList.add("hidden");
    document.querySelectorAll(".cal-card-actions button:first-child").forEach((b) => {
      b.disabled = false;
    });
    paintCalProgress(null);
    paintCalStatus();
  }
}

$("btn-cal-refresh")?.addEventListener("click", () => {
  calendarRefreshFeed().catch((e) => showToast(String(e), "warn"));
});
$("btn-cal-scan-all")?.addEventListener("click", () => {
  calendarScan(null).catch((e) => showToast(String(e), "warn"));
});
$("btn-cal-stop")?.addEventListener("click", () => {
  invokeSafe("cancel_batch", undefined, { quiet: true });
});
$("cal-filters")
  ?.querySelectorAll("[data-cal-filter]")
  .forEach((chip) => {
    chip.addEventListener("click", () => {
      $("cal-filters")
        ?.querySelectorAll("[data-cal-filter]")
        .forEach((c) => c.classList.toggle("is-active", c === chip));
      calFilter = chip.dataset.calFilter || "all";
      renderCalendar();
    });
  });
$("cal-chain")?.addEventListener("change", (ev) => {
  calChain = ev.target.value || "";
  renderCalendar();
});
$("cal-card")?.addEventListener("change", (ev) => {
  calCard = ev.target.value || "all";
});

// Countdowns go stale: repaint while the page is open.
let calLastFinishedSeen = 0;

calTickTimer = setInterval(async () => {
  if (!calVisible()) return;
  // A daemon scan (scheduled / pre-mint) finishes without any page knowing:
  // watch the pollable status and pull the fresh verdicts in.
  try {
    const st = await invoke("calendar_scan_status");
    if (st && !st.running && st.lastFinishedAt && st.lastFinishedAt !== calLastFinishedSeen) {
      calLastFinishedSeen = st.lastFinishedAt;
      const snap = await invokeSafe("calendar_snapshot", undefined, { quiet: true });
      if (snap) {
        calSnapshot = snap;
        renderCalendar();
        return;
      }
    }
  } catch (_) {
    /* status is best-effort */
  }
  renderCalendar();
}, 30_000);

// ===== Phases 3–5 surfaces: execution engine, OpenSea keys, notifications,
// custom decode/adapt, wallet tools. Self-contained: every element is
// optional, so older cached pages keep working.
async function phase6RefreshExec() {
  const st = await invokeSafe("execution_status");
  if (!st) return;
  const sel = document.getElementById("exec-engine");
  if (sel) sel.value = st.engine === "strategy" ? "strategy" : "legacy";
  const caps = document.getElementById("exec-caps");
  if (caps && st.caps) {
    const c = st.caps;
    caps.textContent =
      `Effective caps — gas ${c.maxGasLimit}, max fee ${c.maxFeeGwei} gwei, ` +
      `tip ${c.maxPriorityFeeGwei} gwei, value ${c.maxValueEth} ETH, ` +
      `per-tx fee ${c.maxFeeEthPerTx} ETH, attempts ${c.maxAttemptsPerWallet}, ` +
      `total txs ${c.maxTotalTxs}`;
  }
}
document.getElementById("btn-exec-apply")?.addEventListener("click", async () => {
  const sel = document.getElementById("exec-engine");
  if (!sel) return;
  try {
    await invoke("set_execution_engine", { engine: sel.value });
    await phase6RefreshExec();
  } catch (e) {
    alert(String(e));
  }
});

async function phase6RefreshKeys() {
  const box = document.getElementById("osk-status");
  if (!box) return;
  const report = await invokeSafe("opensea_keys_status");
  oskIssuerGate = report
    ? { configured: !!report.issuerConfigured, nextAt: report.issuerNextAllowedAt || null, known: true }
    : { configured: false, nextAt: null, known: false };
  renderOskGenerateGate();
  const keys = report && report.keys ? report.keys : null;
  if (!keys) {
    box.textContent = "Unlock vault to see keys…";
    return;
  }
  const issuerNote = report.issuerConfigured
    ? report.issuerNextAllowedAt
      ? `\nInstant issue: cooldown until ${new Date(report.issuerNextAllowedAt * 1000).toISOString().slice(11, 19)} UTC`
      : "\nInstant issue: ready"
    : "\nInstant issue: no issuer endpoint configured";
  const issuerState = document.getElementById("osk-issuer-state");
  if (issuerState) {
    issuerState.textContent = report.issuerConfigured
      ? "Instant issue: endpoint configured."
      : "Instant issue: disabled (no endpoint).";
  }
  if (!keys.length) {
    box.textContent = `No keys stored. Import a developer key below.${issuerNote}`;
    return;
  }
  box.innerHTML = "";
  for (const k of keys) {
    const row = document.createElement("div");
    row.className = "row";
    const until = k.expiresAt ? new Date(k.expiresAt * 1000).toISOString().slice(0, 16).replace("T", " ") + " UTC" : "no expiry";
    const label = document.createElement("span");
    label.textContent = `${k.mask} · ${k.source} · ${k.state} · ${until}`;
    row.appendChild(label);
    const health = document.createElement("button");
    health.type = "button";
    health.textContent = "Health";
    health.addEventListener("click", async () => {
      try {
        await invoke("opensea_key_health", { keyId: k.id });
        await phase6RefreshKeys();
      } catch (e) {
        alert(String(e));
      }
    });
    row.appendChild(health);
    const del = document.createElement("button");
    del.type = "button";
    del.textContent = "Delete";
    del.addEventListener("click", async () => {
      const confirmText = prompt(`Type DELETE to remove key ${k.mask}`);
      if (confirmText !== "DELETE") return;
      try {
        await invoke("opensea_key_delete", { keyId: k.id, confirm: confirmText });
        await phase6RefreshKeys();
      } catch (e) {
        alert(String(e));
      }
    });
    row.appendChild(del);
    box.appendChild(row);
  }
}
document.getElementById("btn-osk-import")?.addEventListener("click", async () => {
  const input = document.getElementById("osk-secret");
  if (!input || !input.value.trim()) return;
  try {
    await invoke("opensea_key_import", {
      input: { secret: input.value.trim(), source: "developer" },
    });
    input.value = "";
    await phase6RefreshKeys();
  } catch (e) {
    alert(String(e));
  }
});

document.getElementById("btn-osk-issuer-save")?.addEventListener("click", async () => {
  const input = document.getElementById("osk-issuer-url");
  if (!input) return;
  try {
    const r = await invoke("set_opensea_issuer_url", {
      input: { url: input.value.trim() },
    });
    input.value = "";
    if (r && r.host) {
      const st = document.getElementById("osk-issuer-state");
      if (st) st.textContent = `Instant issue: configured for ${r.host}.`;
    }
    await phase6RefreshKeys();
  } catch (e) {
    alert(String(e));
  }
});
document.getElementById("btn-osk-issuer-clear")?.addEventListener("click", async () => {
  try {
    await invoke("set_opensea_issuer_url", { input: { url: "" } });
    const inp = document.getElementById("osk-issuer-url");
    if (inp) inp.value = "";
    await phase6RefreshKeys();
  } catch (e) {
    alert(String(e));
  }
});

// Instant issuance gate: issuer endpoint configured + not in local cooldown.
// Mirrors the server-side gate (ensure_issuer_allowed) — 429 stays a hard
// cooldown there, never rotation; this only keeps the button honest.
let oskGenerateBusy = false;
let oskIssuerGate = { configured: false, nextAt: null, known: false };
let oskGateMsg = "";

function setOskGenState(text, isErr) {
  const el = document.getElementById("osk-generate-state");
  if (!el) return;
  el.textContent = text;
  el.classList.toggle("osk-gen-err", !!isErr);
}

function renderOskGenerateGate() {
  const btn = document.getElementById("btn-osk-generate");
  if (!btn || oskGenerateBusy) return;
  let disabled = true;
  let label = "Generate instant key";
  let msg = "";
  if (oskIssuerGate.known) {
    if (!oskIssuerGate.configured) {
      msg = "Set an issuer endpoint first";
    } else if (oskIssuerGate.nextAt && Date.now() / 1000 < oskIssuerGate.nextAt) {
      label = `Cooldown until ${new Date(oskIssuerGate.nextAt * 1000).toISOString().slice(11, 19)} UTC`;
      msg = label;
    } else {
      disabled = false;
    }
  }
  btn.disabled = disabled;
  btn.textContent = label;
  btn.title = msg;
  const el = document.getElementById("osk-generate-state");
  if (el && el.textContent === oskGateMsg) {
    el.textContent = msg;
    el.classList.remove("osk-gen-err");
  }
  oskGateMsg = msg;
}

document.getElementById("btn-osk-generate")?.addEventListener("click", async () => {
  const btn = document.getElementById("btn-osk-generate");
  if (!btn || oskGenerateBusy) return;
  // Optimistic disable: one invoke per click until the status refresh lands;
  // the server confirm gate stays the second line of defense.
  oskGenerateBusy = true;
  btn.disabled = true;
  btn.textContent = "Generating…";
  setOskGenState("", false);
  try {
    if (!confirm("Issue a new instant OpenSea key? Keys live ~7 days.")) return;
    const k = await invoke("opensea_key_generate", { input: { confirm: "GENERATE" } });
    setOskGenState(
      k && k.mask ? `Instant key issued: ${k.mask} · ${k.state}.` : "Instant key issued.",
      false
    );
  } catch (e) {
    setOskGenState(String(e && e.message ? e.message : e), true);
  } finally {
    await phase6RefreshKeys();
    oskGenerateBusy = false;
    renderOskGenerateGate();
  }
});

// Re-evaluate the cooldown label on the clock, so the button flips back on
// its own once issuerNextAllowedAt passes (render is skipped mid-flight).
setInterval(renderOskGenerateGate, 1000);

async function phase6RefreshNotify() {
  const st = await invokeSafe("notify_status");
  const box = document.getElementById("ntf-status");
  if (!st) return;
  if (box) {
    box.textContent = st.discord?.enabled
      ? "Discord webhook configured (stored encrypted)."
      : "Discord webhook not set.";
  }
  const tgTx = document.getElementById("ntf-tg-tx");
  if (tgTx) tgTx.checked = !!st.telegramTxEvents;
}
document.getElementById("btn-ntf-save")?.addEventListener("click", async () => {
  const input = document.getElementById("ntf-webhook");
  if (!input || !input.value.trim()) return;
  try {
    await invoke("set_discord_webhook", { url: input.value.trim() });
    input.value = "";
    await phase6RefreshNotify();
  } catch (e) {
    alert(String(e));
  }
});
document.getElementById("btn-ntf-clear")?.addEventListener("click", async () => {
  try {
    await invoke("set_discord_webhook", { url: null });
    await phase6RefreshNotify();
  } catch (e) {
    alert(String(e));
  }
});
document.getElementById("btn-ntf-test")?.addEventListener("click", async () => {
  try {
    const r = await invoke("test_notifications");
    alert((r && r.results ? r.results : []).join("\n") || "no sink configured");
  } catch (e) {
    alert(String(e));
  }
});
document.getElementById("ntf-tg-tx")?.addEventListener("change", async (ev) => {
  try {
    await invoke("set_telegram_tx_events", { enabled: ev.target.checked });
  } catch (e) {
    alert(String(e));
  }
});

function phase6RowsToTable(rows) {
  const table = document.createElement("table");
  table.style.width = "100%";
  for (const r of rows) {
    const tr = document.createElement("tr");
    for (const cell of [r.address || r.walletShort || "", r.status || "", r.rawBalance ?? "", r.error || ""]) {
      const td = document.createElement("td");
      td.textContent = String(cell);
      tr.appendChild(td);
    }
    table.appendChild(tr);
  }
  return table;
}

document.getElementById("btn-cdec-preview")?.addEventListener("click", async () => {
  const out = document.getElementById("cdec-out");
  out.textContent = "Decoding…";
  try {
    const input = {
      input: {
        chain: document.getElementById("cdec-chain").value,
        txHash: document.getElementById("cdec-tx").value.trim(),
        valueEth: document.getElementById("cdec-value").value.trim() || null,
      },
    };
    const p = await invoke("custom_decode", input);
    const dropped = (p.dropped || []).join(", ");
    const flags = (p.walletBound || []).map((w) => w.reason || w.Reason || JSON.stringify(w));
    out.textContent =
      `selector ${p.source.selectorHex} → ${p.source.to}\n` +
      `value (source) ${p.source.valueWei} wei · reuse ${p.reuse.valueWei} wei · data ${p.reuse.dataLen} bytes\n` +
      `signature: ${p.source.signature || "unresolved (unknown ABI)"}\n` +
      `dropped: ${dropped}\n` +
      (p.executable ? "executable: yes (runs per selected wallet)" : `NOT executable: ${flags.join("; ")}`);
  } catch (e) {
    out.textContent = String(e);
  }
});

async function phase6AdaptRun(dryRun) {
  const out = document.getElementById("cdec-out");
  out.textContent = dryRun ? "Dry adapt…" : "LIVE adapt…";
  try {
    const input = {
      input: {
        chain: document.getElementById("cdec-chain").value,
        txHash: document.getElementById("cdec-tx").value.trim(),
        valueEth: document.getElementById("cdec-value").value.trim() || null,
        dryRun,
        walletAddresses: null,
      },
    };
    const rows = dryRun
      ? await invoke("custom_adapt_run", input)
      : await invoke("custom_adapt_run", input);
    out.textContent = "";
    out.appendChild(phase6RowsToTable(rows));
  } catch (e) {
    out.textContent = String(e);
  }
}
document.getElementById("btn-cdec-dry")?.addEventListener("click", () => phase6AdaptRun(true));
document.getElementById("btn-cdec-live")?.addEventListener("click", () => {
  if (window.__liveConfirmRequired === false || confirm("LIVE adapt: broadcast per wallet. Continue?")) {
    phase6AdaptRun(false);
  }
});

document.getElementById("btn-wtk-check")?.addEventListener("click", async () => {
  const out = document.getElementById("wtk-out");
  out.textContent = "Checking…";
  try {
    const kind = document.getElementById("wtk-kind").value;
    const rows = await invoke("wallet_check_tokens", {
      input: {
        chain: document.getElementById("cdec-chain").value,
        kind,
        token: document.getElementById("wtk-token").value.trim(),
        tokenId: kind === "erc1155" ? document.getElementById("wtk-token-id").value.trim() : null,
      },
    });
    out.textContent = "";
    out.appendChild(phase6RowsToTable(rows));
  } catch (e) {
    out.textContent = String(e);
  }
});

async function phase6SelfSend(previewOnly) {
  const out = document.getElementById("wtk-out");
  out.textContent = previewOnly ? "Previewing…" : "Dry run…";
  try {
    const r = await invoke("self_send", {
      input: {
        chain: document.getElementById("cdec-chain").value,
        dryRun: true,
        walletAddresses: null,
        previewOnly,
      },
    });
    out.textContent =
      `preview: ${r.preview.txCount} tx, value ${r.preview.totalValueWei} wei, ` +
      `fee ≤ ${r.preview.feeUpperBoundWei} wei` +
      (r.notes && r.notes.length ? ` · ${r.notes.join("; ")}` : "");
    if (!previewOnly && r.rows && r.rows.length) {
      out.textContent += "\n" + r.rows.map((x) => `${x.address}: ${x.status}${x.error ? " — " + x.error : ""}`).join("\n");
    }
  } catch (e) {
    out.textContent = String(e);
  }
}
document.getElementById("btn-wtk-selfsend-preview")?.addEventListener("click", () => phase6SelfSend(true));
document.getElementById("btn-wtk-selfsend-dry")?.addEventListener("click", () => phase6SelfSend(false));

// Boot the new surfaces once the app is up (settings page may not be open).
if (document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", () => {
    phase6RefreshExec();
    phase6RefreshKeys();
    phase6RefreshNotify();
  });
} else {
  phase6RefreshExec();
  phase6RefreshKeys();
  phase6RefreshNotify();
}
