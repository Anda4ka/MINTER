/* MINTER UI controls layer
   - range sliders synced with paired number inputs
   - custom tooltips replacing native title popups
   Patterns adapted from SL UI Library (SLtowl/sl-ui-library). */

(() => {
  const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");

  /* —— Range + number sync —— */
  function paintFill(range) {
    const min = Number(range.min) || 0;
    const max = Number(range.max) || 100;
    const v = Number(range.value);
    const pct = max > min ? ((v - min) / (max - min)) * 100 : 0;
    range.style.setProperty("--fill", `${Math.min(100, Math.max(0, pct))}%`);
  }

  function linkRange(range) {
    const targetId = range.dataset.for;
    const number = targetId ? document.getElementById(targetId) : null;
    if (!number) return;
    const sync = (src, dst) => {
      const v = Math.min(Number(dst.max || Infinity), Math.max(Number(dst.min || -Infinity), Number(src.value)));
      if (String(v) !== dst.value) {
        dst.value = v;
        dst.dispatchEvent(new Event("input", { bubbles: true }));
        dst.dispatchEvent(new Event("change", { bubbles: true }));
      }
    };
    range.addEventListener("input", () => {
      paintFill(range);
      sync(range, number);
    });
    number.addEventListener("input", () => {
      range.value = number.value;
      paintFill(range);
    });
    number.addEventListener("change", () => {
      range.value = number.value;
      paintFill(range);
    });
    range.value = number.value;
    paintFill(range);
  }

  function initRanges(root = document) {
    root.querySelectorAll("input[type='range'].range[data-for]").forEach((r) => {
      if (!r.dataset.linked) {
        r.dataset.linked = "1";
        linkRange(r);
      }
    });
  }
  initRanges();

  /* —— Tooltips —— */
  let tip = null;
  let hideTimer = null;

  function ensureTip() {
    if (tip) return tip;
    tip = document.createElement("div");
    tip.className = "sl-tip";
    tip.setAttribute("role", "tooltip");
    document.body.appendChild(tip);
    return tip;
  }

  function placeTip(el) {
    const rect = el.getBoundingClientRect();
    const t = ensureTip();
    const pad = 8;
    let top = rect.top - t.offsetHeight - pad;
    if (top < 4) top = rect.bottom + pad;
    const left = Math.min(
      Math.max(4, rect.left + rect.width / 2 - t.offsetWidth / 2),
      innerWidth - t.offsetWidth - 4
    );
    t.style.top = `${Math.round(top)}px`;
    t.style.left = `${Math.round(left)}px`;
  }

  function showTip(el) {
    const text = el.dataset.tip;
    if (!text) return;
    const t = ensureTip();
    clearTimeout(hideTimer);
    t.textContent = text;
    t.classList.add("is-visible");
    placeTip(el);
  }

  function hideTip(restoreEl) {
    if (!tip) return;
    clearTimeout(hideTimer);
    hideTimer = setTimeout(() => {
      tip?.classList.remove("is-visible");
      if (restoreEl && restoreEl.dataset.tip !== undefined) {
        const holder = restoreEl;
        holder.setAttribute("title", holder.dataset.tip);
        delete holder.dataset.tip;
      }
    }, 60);
  }

  const hoverTarget = (el) => el.closest?.("[title]");
  const pinnedTarget = (el) => el.closest?.("[data-tip]");

  document.addEventListener("pointerover", (e) => {
    if (e.pointerType === "touch") return;
    const pinned = pinnedTarget(e.target);
    if (pinned) {
      showTip(pinned);
      return;
    }
    const el = hoverTarget(e.target);
    if (!el || el.disabled) return;
    const title = el.getAttribute("title");
    if (!title) return;
    el.dataset.tip = title;
    el.removeAttribute("title");
    showTip(el);
  }, true);

  document.addEventListener("pointerout", (e) => {
    if (e.pointerType === "touch") return;
    const pinned = pinnedTarget(e.target);
    if (pinned) {
      hideTip();
      return;
    }
    const el = pinnedTarget(e.relatedTarget) || e.target.closest?.("[data-tip]");
    if (el) hideTip(el);
  }, true);

  document.addEventListener(
    "focusin",
    (e) => {
      const pinned = pinnedTarget(e.target);
      if (pinned) showTip(pinned);
    },
    true
  );
  document.addEventListener(
    "focusout",
    (e) => {
      const pinned = pinnedTarget(e.target);
      if (pinned) hideTip(pinned);
    },
    true
  );

  window.addEventListener("scroll", () => tip?.classList.remove("is-visible"), true);

  /* expose for dynamically created sliders */
  window.MINTER_CONTROLS = { initRanges, reducedMotion };
})();
