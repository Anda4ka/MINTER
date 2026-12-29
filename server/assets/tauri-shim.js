/**
 * Browser transport for `window.__TAURI__`.
 *
 * Lets the MINTER desktop UI run against minter-server over an SSH tunnel:
 * `invoke` becomes a POST, `listen` becomes an EventSource, and the native file
 * picker becomes an upload. Nothing else belongs in here — behaviour the browser
 * needs and the desktop did not now lives in `app.js`, which this project owns.
 *
 * Loaded as a classic script before the module scripts, so `window.__TAURI__`
 * exists by the time `app.js` destructures it on its first line.
 */
(function () {
  "use strict";

  // Inside the Tauri webview the real bridge is already there. Do nothing, so
  // this file is harmless if it ever ends up in the desktop bundle.
  if (window.__TAURI__) return;

  var API = "/api";

  // ---------------------------------------------------------------- invoke --
  // XHR rather than fetch. A console `window.fetch = …` hook (Chrome shows
  // those as VM##) would log the JSON body and leak the vault password,
  // private keys, and Alchemy key. Upload below still uses fetch (no secrets
  // in the JSON).
  // Commands that legitimately run for minutes (whole mint runs, fund moves,
  // batch auth over every wallet). These keep the desktop's "no client
  // timeout" semantics — the server detaches the work and the UI recovers
  // via its status polling, so a client-side cut would only produce a
  // spurious error toast while the run continues.
  var UNLIMITED_CMDS = {
    run_mint: 1,
    run_scatter_mint: 1,
    raw_mint: 1,
    raw_sniper: 1,
    disperse: 1,
    sweep_eth: 1,
    sweep_nfts: 1,
    forward_minted: 1,
    test_auth: 1,
    warm_auth: 1,
    check_eligibility: 1,
    check_eligibility_wallets: 1,
    probe_networks: 1,
    probe_rpc: 1,
    measure_latency: 1,
    wallet_balances: 1,
    calendar_refresh_feed: 1,
    calendar_scan: 1,
    flip_inventory: 1,
    flip_approve: 1,
    flip_sell: 1
  };

  function post(cmd, args) {
    return new Promise(function (resolve, reject) {
      var xhr = new XMLHttpRequest();
      xhr.open("POST", API + "/" + encodeURIComponent(cmd));
      xhr.withCredentials = true;
      xhr.setRequestHeader("content-type", "application/json");
      xhr.setRequestHeader("x-minter", "1");
      // Hard client-side cap for everything else: without it a wedged
      // command left the caller waiting forever. 120s covers the slowest
      // bounded command (deep listing scan + receipt-bounded buys).
      if (!UNLIMITED_CMDS[cmd]) xhr.timeout = 120000;
      xhr.ontimeout = function () {
        reject(new Error(cmd + ": request timed out"));
      };
      xhr.onload = function () {
        if (xhr.status < 200 || xhr.status >= 300) {
          reject(new Error(cmd + ": HTTP " + xhr.status + " " + xhr.statusText));
          return;
        }
        var env;
        try {
          env = JSON.parse(xhr.responseText);
        } catch (e) {
          reject(new Error(cmd + ": bad response"));
          return;
        }
        if (!env.ok) {
          reject(new Error(env.error || "unknown error"));
          return;
        }
        resolve(env.data);
      };
      xhr.onerror = function () {
        reject(new Error(cmd + ": network error"));
      };
      xhr.send(JSON.stringify(args || {}));
    });
  }

  async function invoke(cmd, args) {
    if (cmd === "pick_file") return pickAndUpload(false, args);
    if (cmd === "pick_files") return pickAndUpload(true, args);
    if (cmd === "plugin:shell|open") return shellOpen(args && args.path);
    return post(cmd, args);
  }

  // ----------------------------------------------------------- event bridge --
  var es = null;
  var ready = null;
  var staleTimer = null;
  window.__MINTER_STREAM_STATUS__ = "reconnecting";

  function setStreamStatus(status) {
    if (window.__MINTER_STREAM_STATUS__ === status) return;
    window.__MINTER_STREAM_STATUS__ = status;
    window.dispatchEvent(new CustomEvent("minter-stream-status", { detail: { status: status } }));
  }

  function markStreamLive() {
    clearTimeout(staleTimer);
    staleTimer = null;
    setStreamStatus("live");
  }

  function markStreamDisconnected() {
    if (!es || es.readyState === EventSource.CLOSED) {
      clearTimeout(staleTimer);
      staleTimer = null;
      setStreamStatus("stale");
    } else if (window.__MINTER_STREAM_STATUS__ !== "stale") {
      setStreamStatus("reconnecting");
      if (staleTimer === null) {
        staleTimer = setTimeout(function () {
          staleTimer = null;
          setStreamStatus("stale");
        }, 15000);
      }
    }
  }

  function ensureStream() {
    if (ready) return ready;
    ready = new Promise(function (resolve) {
      try {
        es = new EventSource(API + "/events", { withCredentials: true });
      } catch (e) {
        console.warn("event stream unavailable:", e);
        markStreamDisconnected();
        resolve();
        return;
      }
      es.addEventListener("open", function () {
        markStreamLive();
        resolve();
      });
      es.addEventListener("error", function () {
        // EventSource reconnects on its own (and replays via Last-Event-ID).
        // Never reject: a dead stream must not block the UI.
        markStreamDisconnected();
        resolve();
      });
      markStreamDisconnected();
      // Belt and braces — resolve even if neither event ever fires, so a
      // wedged stream degrades to "final render only", which is the fallback
      // app.js already documents.
      setTimeout(resolve, 3000);
    });
    return ready;
  }

  /** Resolves to an unlisten function, matching @tauri-apps/api/event. */
  async function listen(event, cb) {
    await ensureStream();
    if (!es) return function () {};
    var handler = function (msg) {
      markStreamLive();
      var payload = null;
      try {
        payload = JSON.parse(msg.data);
      } catch (e) {
        /* keep null — a malformed frame must not kill the listener */
      }
      try {
        cb({ event: event, id: Number(msg.lastEventId) || 0, payload: payload });
      } catch (e) {
        console.warn("listener for " + event + " threw:", e);
      }
    };
    es.addEventListener(event, handler);
    return function () {
      es.removeEventListener(event, handler);
    };
  }

  // ------------------------------------------------------------ shell.open --
  async function shellOpen(url) {
    if (!url) return;
    var w = window.open(url, "_blank", "noopener,noreferrer");
    if (!w) {
      // Popup blocked — these calls happen after an `await`, so the click is no
      // longer "user activated". A synthetic anchor still works.
      var a = document.createElement("a");
      a.href = url;
      a.target = "_blank";
      a.rel = "noopener noreferrer";
      document.body.appendChild(a);
      a.click();
      a.remove();
    }
  }

  // ------------------------------------------------------- picker → upload --
  function chooseFiles(multiple, accept) {
    return new Promise(function (resolve) {
      var input = document.createElement("input");
      input.type = "file";
      input.multiple = !!multiple;
      input.style.display = "none";
      if (accept) input.accept = accept;

      var done = false;
      function finish(files) {
        if (done) return;
        done = true;
        window.removeEventListener("focus", onFocus);
        input.remove();
        resolve(files);
      }
      // `cancel` is not universally supported; without a fallback a dismissed
      // dialog would leave the UI waiting on a promise that never settles.
      function onFocus() {
        setTimeout(function () {
          finish(Array.prototype.slice.call(input.files || []));
        }, 400);
      }

      input.addEventListener("change", function () {
        finish(Array.prototype.slice.call(input.files || []));
      });
      input.addEventListener("cancel", function () {
        finish([]);
      });
      window.addEventListener("focus", onFocus);

      document.body.appendChild(input);
      input.click();
    });
  }

  async function pickAndUpload(multiple, args) {
    var filters = (args && args.filters) || [];
    var accept = filters
      .filter(function (f) {
        return f && f !== "*";
      })
      .map(function (f) {
        return "." + f;
      })
      .join(",");

    var files = await chooseFiles(multiple, accept);
    // rfd returns None / an empty Vec when the operator dismisses the dialog.
    if (!files.length) return multiple ? [] : null;

    var form = new FormData();
    for (var i = 0; i < files.length; i++) {
      form.append("files", files[i], files[i].name);
    }
    var res = await fetch(API + "/upload", {
      method: "POST",
      body: form,
      credentials: "same-origin",
      headers: { "x-minter": "1" },
    });
    if (!res.ok) throw new Error("upload: HTTP " + res.status);
    var env = await res.json();
    if (!env.ok) throw new Error(env.error || "upload failed");
    // pick_file returns one PickedFile, pick_files returns a list.
    return multiple ? env.data : env.data[0];
  }

  // ------------------------------------------------------------------ beep --
  // The desktop plays a Win32 sound from Rust because the WebView2 audio
  // context is unreliable. A real browser can do it itself, so the server host
  // stays silent and this handles it — no app.js change required.
  function chime() {
    try {
      var Ctor = window.AudioContext || window.webkitAudioContext;
      if (!Ctor) return;
      var ac = new Ctor();
      var osc = ac.createOscillator();
      var gain = ac.createGain();
      osc.connect(gain);
      gain.connect(ac.destination);
      osc.frequency.setValueAtTime(880, ac.currentTime);
      osc.frequency.setValueAtTime(1175, ac.currentTime + 0.16);
      gain.gain.setValueAtTime(0.12, ac.currentTime);
      gain.gain.exponentialRampToValueAtTime(0.0001, ac.currentTime + 0.36);
      osc.start();
      osc.stop(ac.currentTime + 0.37);
      setTimeout(function () {
        ac.close();
      }, 600);
    } catch (e) {
      /* autoplay policy — the UI's visual first-confirm cue still fires */
    }
  }

  window.__TAURI__ = {
    core: { invoke: invoke },
    event: { listen: listen },
    shell: { open: shellOpen },
  };

  listen("mint-first-confirm", function (ev) {
    if (ev && ev.payload && ev.payload.beep) chime();
  });
})();
