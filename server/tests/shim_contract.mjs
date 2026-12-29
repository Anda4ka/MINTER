// Contract test for assets/tauri-shim.js.
//
// The shim's COMMAND path is XMLHttpRequest (deliberately: a console
// `fetch = …` hook would log the JSON body and leak the vault password).
// This suite therefore mocks XMLHttpRequest — the actual transport contract
// — and needs NO live server for the unit section.
//
// The integration section at the bottom exercises a real minter-server
// (fetch-based upload round-trip, envelope behaviour over the wire). It is
// opt-in because it needs a running binary AND Node >= 18 (File/FormData):
//
//   LIVE=1 node tests/shim_contract.mjs            # units + integration
//   node tests/shim_contract.mjs                   # units only
//   BASE=http://host:port LIVE=1 node tests/…      # non-default server

import { readFileSync } from "node:fs";
import assert from "assert";

const LIVE = process.env.LIVE === "1";
const BASE = process.env.BASE || "http://127.0.0.1:7791";
const SHIM = new URL("../assets/tauri-shim.js", import.meta.url);

// --- minimal browser surface ------------------------------------------------
globalThis.window = globalThis;

// --- XHR mock: the shim's actual command transport ---------------------------
const sent = []; // {method, url, headers, body, timeout}
let xhrOnSend = null; // (req) => void, set by each test
class MockXHR {
  constructor() {
    this.headers = {};
    this.timeout = 0;
    this.onload = null;
    this.onerror = null;
    this.ontimeout = null;
    this.status = 0;
    this.statusText = "";
    this.responseText = "";
  }
  open(method, url) {
    this.method = method;
    this.url = url;
  }
  setRequestHeader(k, v) {
    this.headers[k.toLowerCase()] = v;
  }
  send(body) {
    this.body = body;
    const req = {
      method: this.method,
      url: this.url,
      headers: this.headers,
      body,
      timeout: this.timeout,
      respond: (status, text, statusText) => {
        this.status = status;
        this.statusText = statusText || "";
        this.responseText = text;
        // onload fires from a task, like a real network reply.
        setTimeout(() => this.onload && this.onload(), 0);
      },
      failNetwork: () => setTimeout(() => this.onerror && this.onerror(), 0),
      fireTimeout: () => setTimeout(() => this.ontimeout && this.ontimeout(), 0),
    };
    sent.push(req);
    if (xhrOnSend) xhrOnSend(req);
  }
}
globalThis.XMLHttpRequest = MockXHR;

const realFetch = globalThis.fetch;
// Capture the REAL web APIs before the mocks below clobber the globals, so the
// LIVE section can still build a genuine multipart body (Node >= 18).
const realFormData = globalThis.FormData;
const realFile = globalThis.File;

// Node 12 has no FormData/File/Blob/Response; the picker-upload tests only
// need the shapes the shim touches (name, form.append, res.ok/json).
class MockFormData {
  constructor() { this.parts = []; }
  append(name, file, filename) {
    this.parts.push({ name, file, filename: filename || (file && file.name) });
  }
}
class MockFile {
  constructor(bytes, name) {
    this.bytes = bytes;
    this.name = name;
  }
}
function mockResponse(env, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => env,
  };
}
globalThis.FormData = MockFormData;
globalThis.File = MockFile;
// The upload path is the ONE place the shim legitimately uses fetch — mock
// it too, so the picker → upload → token flow is testable without a server.
let fetchHandler = null;
globalThis.fetch = (url, opts) => {
  if (fetchHandler) return fetchHandler(url, opts);
  return Promise.resolve(mockResponse({ ok: true, data: [] }));
};

// Node has no global EventSource. A stub isolates the shim's dispatch logic
// and lets tests push synthetic frames.
let esUrl = null;
let es = null;
globalThis.EventSource = class {
  static get CONNECTING() { return 0; }
  static get OPEN() { return 1; }
  static get CLOSED() { return 2; }
  constructor(url) {
    esUrl = url;
    es = this;
    this.listeners = new Map();
    this.readyState = EventSource.CONNECTING;
    setTimeout(() => {
      this.readyState = EventSource.OPEN;
      this.dispatch("open", {});
    }, 0);
  }
  addEventListener(name, fn) {
    if (!this.listeners.has(name)) this.listeners.set(name, new Set());
    this.listeners.get(name).add(fn);
  }
  removeEventListener(name, fn) {
    const set = this.listeners.get(name);
    if (set) set.delete(fn);
  }
  dispatch(name, msg) {
    for (const fn of this.listeners.get(name) || []) fn(msg);
  }
  push(name, payload, id) {
    this.dispatch(name, { data: JSON.stringify(payload), lastEventId: String(id) });
  }
};

// window event registry, so the picker's focus fallback can be exercised.
const winListeners = new Map();
globalThis.window.addEventListener = (n, fn) => {
  if (!winListeners.has(n)) winListeners.set(n, new Set());
  winListeners.get(n).add(fn);
};
globalThis.window.removeEventListener = (n, fn) => {
  const set = winListeners.get(n);
  if (set) set.delete(fn);
};
const fireWindow = (n, event) => {
  for (const fn of winListeners.get(n) || []) fn(event);
};
globalThis.CustomEvent = class {
  constructor(type, { detail }) {
    this.type = type;
    this.detail = detail;
  }
};
globalThis.window.dispatchEvent = (event) => fireWindow(event.type, event);

let createdInputs = 0;
let inputOnClick = (el) => el.fire("cancel");
const bodyNodes = [];
globalThis.document = {
  readyState: "complete",
  createElement: (tag) => {
    if (tag === "input") createdInputs++;
    const listeners = new Map();
    const el = {
      tag,
      style: {},
      files: [],
      children: [],
      textContent: "",
      addEventListener(n, fn) {
        if (!listeners.has(n)) listeners.set(n, new Set());
        listeners.get(n).add(fn);
      },
      removeEventListener(n, fn) {
        const set = listeners.get(n);
        if (set) set.delete(fn);
      },
      fire(n) {
        for (const fn of listeners.get(n) || []) fn();
      },
      click() {
        if (tag === "input") setTimeout(() => inputOnClick(el), 0);
        else this.fire("click");
      },
      setAttribute() {},
      appendChild(c) {
        this.children.push(c);
        return c;
      },
      remove() {
        const i = bodyNodes.indexOf(this);
        if (i >= 0) bodyNodes.splice(i, 1);
      },
    };
    return el;
  },
  body: {
    appendChild(el) {
      bodyNodes.push(el);
      return el;
    },
    removeChild(el) {
      const i = bodyNodes.indexOf(el);
      if (i >= 0) bodyNodes.splice(i, 1);
    },
  },
  addEventListener() {},
};

const results = [];
const check = async (name, fn) => {
  try {
    await fn();
    results.push(["PASS", name, ""]);
  } catch (e) {
    results.push(["FAIL", name, e.message]);
  }
};

// --- load the shim exactly as a <script> would -------------------------------
const src = readFileSync(SHIM, "utf8");
new Function(src)();

// One async main: keeps the suite runnable on Node 12 (no top-level await).
(async () => {
  await check("defines the three globals app.js destructures", () => {
    // app.js:3   const { invoke } = window.__TAURI__.core;
    // app.js:57  const { open }   = window.__TAURI__.shell;
    // app.js:836 const { listen } = window.__TAURI__.event;
    assert.equal(typeof window.__TAURI__.core.invoke, "function");
    assert.equal(typeof window.__TAURI__.event.listen, "function");
    assert.equal(typeof window.__TAURI__.shell.open, "function");
  });

  await check("self-disables when a real Tauri bridge is present", () => {
    const saved = window.__TAURI__;
    window.__TAURI__ = { core: { invoke: "REAL" } };
    new Function(src)();
    assert.equal(window.__TAURI__.core.invoke, "REAL", "shim overwrote the bridge");
    window.__TAURI__ = saved;
  });

  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  // --- the XHR command contract (audit B8) --------------------------------------

  await check("commands travel over XHR with the app header and JSON body", async () => {
    const p = invoke("should_warn_no_proxy", { walletCount: 20, proxyCount: 0 });
    const req = sent[sent.length - 1];
    assert.equal(req.method, "POST");
    assert.equal(req.url, "/api/should_warn_no_proxy");
    assert.equal(req.headers["x-minter"], "1", "the CSRF-closure header");
    assert.equal(req.headers["content-type"], "application/json");
    assert.equal(req.body, JSON.stringify({ walletCount: 20, proxyCount: 0 }));
    assert.equal(req.timeout, 120000, "bounded commands get the 120s client cap");
    req.respond(200, JSON.stringify({ ok: true, data: true }));
    assert.equal(await p, true);
  });

  await check("long-running commands are exempt from the client timeout", async () => {
    const p = invoke("run_mint", { input: {} });
    const req = sent[sent.length - 1];
    assert.equal(req.timeout, 0, "UNLIMITED_CMDS keep desktop no-timeout semantics");
    req.respond(200, JSON.stringify({ ok: true, data: null }));
    await p;
  });

await check("shell open is intercepted locally, no XHR leaves the page", async () => {
  const beforeSent = sent.length;
  let opened = null;
  globalThis.window.open = (url) => {
    opened = url;
    return {};
  };
  await invoke("plugin:shell|open", { path: "https://example.com/x" });
  globalThis.window.open = undefined;
  assert.equal(opened, "https://example.com/x");
  assert.equal(sent.length, beforeSent, "the shell bridge must not hit the command endpoint");
});

  await check("an !ok envelope rejects with an Error carrying the message", async () => {
    const p = invoke("read_text_file", { token: "nope" });
    sent[sent.length - 1].respond(200, JSON.stringify({ ok: false, error: "Unknown file token" }));
    await assert.rejects(
      () => p,
      (e) => {
        assert.ok(e instanceof Error, "app.js renders `e.message ?? e` — must be an Error");
        assert.match(e.message, /Unknown file token/);
        return true;
      },
    );
  });

  await check("an HTTP error status rejects with a diagnostic", async () => {
    const p = invoke("get_status");
    sent[sent.length - 1].respond(503, "", "Service Unavailable");
    await assert.rejects(() => p, (e) => /HTTP 503/.test(e.message));
  });

  await check("a non-JSON body rejects instead of resolving garbage", async () => {
    const p = invoke("get_status");
    sent[sent.length - 1].respond(200, "<html>proxy login</html>");
    await assert.rejects(() => p, (e) => /bad response/.test(e.message));
  });

  await check("network errors reject (never hang the caller)", async () => {
    const p = invoke("get_status");
    sent[sent.length - 1].failNetwork();
    await assert.rejects(() => p, (e) => /network error/.test(e.message));
  });

  await check("a timed-out bounded command rejects with the command name", async () => {
    const p = invoke("os_collection_activity", { slug: "x" });
    sent[sent.length - 1].fireTimeout();
    await assert.rejects(() => p, (e) => /os_collection_activity.*timed out/.test(e.message));
  });

  // --- picker interception (local, upload mocked) -------------------------------

  await check("pick_file is intercepted, never forwarded to the server", async () => {
    const before = createdInputs;
    const beforeSent = sent.length;
    inputOnClick = (el) => el.fire("cancel");
    const got = await invoke("pick_file", { title: "t", filters: ["txt", "*"] });
    assert.equal(got, null, "cancelled pick_file must yield null, like rfd's None");
    assert.ok(createdInputs > before, "must have opened a file input");
    assert.equal(sent.length, beforeSent, "no XHR may leave the page for a picker call");
  });

  await check("pick_files cancelled yields an empty list, like rfd's Vec", async () => {
    inputOnClick = (el) => el.fire("cancel");
    const got = await invoke("pick_files", { filters: ["txt"] });
    assert.deepEqual(got, []);
  });

  await check("dismissal is detected even without a `cancel` event", async () => {
    // Safari and older Chrome never fire `cancel`; the focus fallback must
    // settle the promise or the UI spins forever.
    inputOnClick = () => fireWindow("focus");
    const got = await invoke("pick_file", {});
    assert.equal(got, null);
  });

  await check("a chosen file is uploaded and comes back as {token, path}", async () => {
    inputOnClick = (el) => {
      el.files = [new MockFile(["0xfeed\n"], "picked keys.txt")];
      el.fire("change");
    };
    fetchHandler = (url, opts) => {
      assert.equal(url, "/api/upload", "upload goes to the multipart endpoint");
      assert.equal(opts.method, "POST");
      assert.equal(opts.headers["x-minter"], "1");
      const fd = opts.body;
      assert.equal(fd.parts.length, 1, "one file part");
      assert.equal(fd.parts[0].filename, "picked keys.txt");
      return Promise.resolve(
        mockResponse({ ok: true, data: [{ token: "tok-1", path: "picked keys.txt" }] }),
      );
    };
    const got = await invoke("pick_file", { filters: ["txt"] });
    fetchHandler = null;
    assert.equal(typeof got.token, "string", "app.js passes .token to import_file");
    assert.equal(got.path, "picked keys.txt", "the client's name, not a server path");
  });

  await check("a failed upload surfaces the envelope error", async () => {
    inputOnClick = (el) => {
      el.files = [new MockFile(["0xfeed\n"], "k.txt")];
      el.fire("change");
    };
    fetchHandler = () => Promise.resolve(mockResponse({ ok: false, error: "upload failed: boom" }));
    await assert.rejects(
      () => invoke("pick_file", { filters: ["txt"] }),
      (e) => /upload failed: boom/.test(e.message),
    );
    fetchHandler = null;
  });

  // --- event bridge --------------------------------------------------------------

  await check("listen resolves to an unlisten function", async () => {
    const un = await listen("mint-event", () => {});
    assert.equal(typeof un, "function", "app.js calls the return value");
    assert.equal(esUrl, "/api/events", "must subscribe to the SSE endpoint");
    un();
  });

  await check("a mint-event frame reaches the callback with a parsed payload", async () => {
    const seen = [];
    const un = await listen("mint-event", (ev) => seen.push(ev));
    es.push("mint-event", { address: "0xabc", status: "confirmed" }, 42);
    assert.equal(seen.length, 1);
    assert.equal(seen[0].payload.address, "0xabc");
    assert.equal(seen[0].event, "mint-event");
    assert.equal(seen[0].id, 42);
    un();
  });

  await check("stream status reports reconnecting, stale, and live again", async () => {
    const transitions = [];
    const onStatus = (ev) => transitions.push(ev.detail.status);
    window.addEventListener("minter-stream-status", onStatus);
    const un = await listen("mint-event", () => {});
    assert.equal(window.__MINTER_STREAM_STATUS__, "live");
    const realSetTimeout = globalThis.setTimeout;
    const realClearTimeout = globalThis.clearTimeout;
    let expire;
    const timer = {};
    globalThis.setTimeout = (fn, ms, ...args) => {
      if (ms !== 15000) return realSetTimeout(fn, ms, ...args);
      expire = fn;
      return timer;
    };
    globalThis.clearTimeout = (id) => {
      if (id === timer) expire = null;
      else realClearTimeout(id);
    };
    try {
      es.readyState = EventSource.CONNECTING;
      es.dispatch("error", {});
      const pending = expire;
      es.dispatch("error", {});
      assert.equal(expire, pending, "repeated errors must not push back the deadline");
      assert.equal(window.__MINTER_STREAM_STATUS__, "reconnecting");
      expire();
      assert.equal(window.__MINTER_STREAM_STATUS__, "stale");
      es.readyState = EventSource.OPEN;
      es.push("mint-event", {}, 43);
      assert.equal(window.__MINTER_STREAM_STATUS__, "live");
      es.readyState = EventSource.CLOSED;
      es.dispatch("error", {});
      assert.equal(window.__MINTER_STREAM_STATUS__, "stale");
      es.readyState = EventSource.OPEN;
      es.dispatch("open", {});
      assert.deepEqual(transitions, ["reconnecting", "stale", "live", "stale", "live"]);
    } finally {
      globalThis.setTimeout = realSetTimeout;
      globalThis.clearTimeout = realClearTimeout;
      window.removeEventListener("minter-stream-status", onStatus);
      un();
    }
  });

  await check("stream construction failure goes stale without blocking listen", async () => {
    const bridge = window.__TAURI__;
    const Source = globalThis.EventSource;
    try {
      delete window.__TAURI__;
      globalThis.EventSource = class { constructor() { throw new Error("unavailable"); } };
      new Function(src)();
      const un = await window.__TAURI__.event.listen("mint-event", () => assert.fail("no stream"));
      assert.equal(window.__MINTER_STREAM_STATUS__, "stale");
      un();
    } finally {
      globalThis.EventSource = Source;
      window.__TAURI__ = bridge;
      window.__MINTER_STREAM_STATUS__ = "live";
    }
  });

  await check("unlisten actually stops delivery", async () => {
    const seen = [];
    const un = await listen("batch-event", (ev) => seen.push(ev));
    es.push("batch-event", { done: 1 }, 1);
    un();
    es.push("batch-event", { done: 2 }, 2);
    assert.equal(seen.length, 1, "frames must stop after unlisten");
  });

  await check("a malformed frame does not kill the listener", async () => {
    const seen = [];
    const un = await listen("mint-event", (ev) => seen.push(ev));
    es.dispatch("mint-event", { data: "{not json", lastEventId: "7" });
    es.push("mint-event", { address: "0xdef" }, 8);
    assert.equal(seen.length, 2);
    assert.equal(seen[0].payload, null, "bad JSON yields a null payload, not a throw");
    un();
  });

  await check("a throwing callback does not break subsequent listeners", async () => {
    const seen = [];
    const bad = await listen("mint-reauth", () => {
      throw new Error("listener blew up");
    });
    const good = await listen("mint-reauth", (ev) => seen.push(ev));
    es.push("mint-reauth", { message: "401" }, 9);
    assert.equal(seen.length, 1, "one listener throwing must not stop the others");
    bad();
    good();
  });

  // --- integration against a live minter-server (opt-in) ------------------------
  // These need a running binary AND a Node with real fetch/FormData/File
  // (>= 18). They verify what a mock cannot: the real envelope over the wire
  // and the real multipart handling on the server side.
  if (LIVE) {
    const canLive =
      typeof realFetch === "function" &&
      (() => {
        try {
          // eslint-disable-next-line no-new
          new (globalThis.File || class {})("x", "y");
          return typeof globalThis.FormData === "function";
        } catch {
          return false;
        }
      })();
    if (!canLive) {
      results.push(["SKIP", "live integration", "needs Node >= 18 (File/FormData/fetch)"]);
    } else {
      // Re-use the REAL web APIs captured before the mocks were installed
      // (Node >= 18 ships File/FormData; the globals above hold mocks).
      const RealFormData = realFormData;
      const RealFile = realFile;
      const liveFetch = (url, opts) =>
        realFetch(typeof url === "string" && url.startsWith("/") ? BASE + url : url, opts);

      await check("LIVE: invoke round-trips the real envelope", async () => {
        const s = await new Promise((resolve, reject) => {
          const p = window.__TAURI__.core.invoke("get_status");
          // Route this one through the real server.
          const req = sent[sent.length - 1];
          liveFetch(req.url, { method: "POST", headers: { "x-minter": "1" }, body: req.body })
            .then((r) => r.json())
            .then((env) => req.respond(200, JSON.stringify(env)))
            .catch(reject);
          p.then(resolve, reject);
        });
        assert.equal(typeof s.vault_label, "string");
        assert.equal(typeof s.wallet_count, "number");
      });

      const liveInvoke = async (cmd, args) => {
        const idx = sent.length;
        const p = invoke(cmd, args);
        const req = sent[idx];
        if (sent.length !== idx + 1 || !req) {
          throw new Error(`liveInvoke(${cmd}): expected one XHR, got ${sent.length - idx}`);
        }
        const r = await liveFetch(req.url, {
          method: "POST",
          headers: { "content-type": "application/json", "x-minter": "1" },
          body: req.body,
        });
        req.respond(r.status, await r.text());
        return p;
      };

      await check("LIVE: upload -> token -> read_text_file round-trips", async () => {
        // Node's real FormData.append(blob) wraps the value via the GLOBAL
        // File constructor; the mocks above replaced it, so swap the real
        // web APIs in for the duration of the round-trip (the shim's own
        // picker upload tests keep the mocks).
        const saved = {
          File: globalThis.File,
          FormData: globalThis.FormData,
          fetch: globalThis.fetch,
        };
        globalThis.File = realFile;
        globalThis.FormData = realFormData;
        globalThis.fetch = realFetch;
        try {
          const form = new RealFormData();
          form.append("files", new RealFile(["0xdeadbeef\n"], "keys.txt"), "keys.txt");
          const res = await liveFetch("/api/upload", {
            method: "POST",
            body: form,
            headers: { "x-minter": "1" },
          });
          const env = await res.json();
          assert.ok(env.ok, env.error);
          const text = await liveInvoke("read_text_file", { token: env.data[0].token });
          assert.equal(text, "0xdeadbeef\n");
        } finally {
          globalThis.File = saved.File;
          globalThis.FormData = saved.FormData;
          globalThis.fetch = saved.fetch;
        }
      });
    }
  }

})().then(
  () => {
    for (const [status, name, msg] of results) {
      console.log(`${status}  ${name}${msg ? "\n        " + msg : ""}`);
    }
    const failed = results.filter((r) => r[0] === "FAIL").length;
    console.log(`\n${results.length - failed}/${results.length} passed`);
    process.exit(failed ? 1 : 0);
  },
  (e) => {
    console.error("suite crashed:", e);
    process.exit(1);
  },
);
