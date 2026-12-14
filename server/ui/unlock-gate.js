/**
 * Unlock screen must work even if the ES module (app.js) never evaluates.
 * Classic script: no imports, no window.__TAURI__ required.
 * CSP allows script-src 'self' only — this file is that.
 */
(function () {
  "use strict";

  var burner = document.getElementById("burner-accept");
  var btn = document.getElementById("btn-unlock");
  var pw = document.getElementById("unlock-password");
  var err = document.getElementById("unlock-error");
  if (!btn) return;

  // Never leave the control inert. A disabled button cannot be clicked, so
  // a dead module used to trap the operator on a grey brick.
  btn.disabled = false;
  btn.removeAttribute("disabled");

  function setError(s) {
    if (err) err.textContent = s || "";
  }

  function enterMain(n) {
    btn.dataset.busy = "0";
    btn.textContent = "Unlock vault";
    if (typeof window.__minterOnUnlocked === "function") {
      window.__minterOnUnlocked(n);
      return;
    }
    var unlockView = document.getElementById("view-unlock");
    var main = document.getElementById("view-main");
    if (unlockView) unlockView.classList.add("hidden");
    if (main) main.classList.remove("hidden");
  }

  // If the vault is already unlocked (server restarted under us, or a
  // refresh after unlock), skip the password wall instead of looking dead.
  post("get_status", {})
    .then(function (s) {
      if (s && s.unlocked) enterMain(s.wallet_count || 0);
    })
    .catch(function () {});

  // XHR, not fetch: a DevTools `window.fetch` wrapper (the `[FETCH] Body:`
  // lines) would otherwise print the vault password in the console.
  function post(cmd, args) {
    return new Promise(function (resolve, reject) {
      var xhr = new XMLHttpRequest();
      xhr.open("POST", "/api/" + encodeURIComponent(cmd));
      xhr.withCredentials = true;
      xhr.setRequestHeader("content-type", "application/json");
      xhr.setRequestHeader("x-minter", "1");
      xhr.onload = function () {
        if (xhr.status < 200 || xhr.status >= 300) {
          reject(new Error(cmd + ": HTTP " + xhr.status));
          return;
        }
        var env;
        try {
          env = JSON.parse(xhr.responseText);
        } catch (e) {
          reject(new Error(cmd + ": bad response"));
          return;
        }
        if (!env || !env.ok) {
          reject(new Error((env && env.error) || "unknown error"));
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

  function unlock() {
    if (btn.dataset.busy === "1") return;
    setError("");
    if (!burner || !burner.checked) {
      setError("Tick “I will only use burner wallets” first");
      if (burner) burner.focus();
      return;
    }
    var password = pw ? pw.value : "";
    if (!password) {
      setError("Enter the vault password");
      if (pw) pw.focus();
      return;
    }
    btn.dataset.busy = "1";
    btn.textContent = "Unlocking…";
    var stuck = setTimeout(function () {
      if (btn.dataset.busy === "1") {
        btn.dataset.busy = "0";
        btn.textContent = "Unlock vault";
        setError("Unlock timed out — click again");
      }
    }, 20000);
    post("accept_burner", {})
      .then(function () {
        return post("unlock", { password: password });
      })
      .then(function (n) {
        clearTimeout(stuck);
        enterMain(n);
      })
      .catch(function (e) {
        clearTimeout(stuck);
        setError(String(e && e.message ? e.message : e));
        btn.dataset.busy = "0";
        btn.textContent = "Unlock vault";
      });
  }

  btn.addEventListener("click", function (e) {
    e.preventDefault();
    unlock();
  });
  if (pw) {
    pw.addEventListener("keydown", function (e) {
      if (e.key === "Enter") {
        e.preventDefault();
        unlock();
      }
    });
  }
})();
