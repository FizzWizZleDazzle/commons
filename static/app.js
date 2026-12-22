// The dashboard works without this file. It adds live updates, search as you
// type, and small conveniences.

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

// Fetches a dashboard page. Null when it failed or the session ended.
async function load(url, signal) {
  const res = await fetch(url, { signal });
  if (!res.ok || res.redirected) return null;
  return new DOMParser().parseFromString(await res.text(), "text/html");
}

// ---- Live updates
// Elements marked data-live are refreshed from the server while the tab is
// visible. Children carry data-key, so unchanged ones stay in place, new ones
// are highlighted, and progress bars move from their old value.
const LIVE_MS = 4000;

function patch(oldEl, newEl) {
  const before = new Map($$("[data-key]", oldEl).map((el) => [el.dataset.key, el]));
  for (const el of $$("[data-key]", newEl)) {
    const old = before.get(el.dataset.key);
    if (!old) {
      el.classList.add("fresh");
      continue;
    }
    old.classList.remove("fresh");
    if (old.outerHTML === el.outerHTML) {
      el.replaceWith(old);
      continue;
    }
    if (old.dataset.rev !== el.dataset.rev) el.classList.add("fresh");
    const from = $(".progress i", old);
    const to = $(".progress i", el);
    if (from && to && from.style.width !== to.style.width) {
      const target = to.style.width;
      to.style.width = from.style.width;
      requestAnimationFrame(() => requestAnimationFrame(() => (to.style.width = target)));
    }
  }
  oldEl.replaceChildren(...newEl.childNodes);
}

function busy(el) {
  const sel = getSelection();
  return el.contains(document.activeElement) || (!sel.isCollapsed && el.contains(sel.anchorNode));
}

async function refresh() {
  const live = $$("[data-live]");
  if (!live.length || document.hidden) return;
  const url = location.href;
  try {
    const doc = await load(url);
    // The page may have moved on while the request was running.
    if (!doc || url !== location.href) return;
    const next = $$("[data-live]", doc);
    if (next.length !== live.length) return;
    live.forEach((el, i) => el.isConnected && !busy(el) && patch(el, next[i]));
  } catch {
    // Offline or restarting: try again on the next tick.
  }
}
(function tick() {
  setTimeout(async () => {
    await refresh();
    tick();
  }, LIVE_MS);
})();
document.addEventListener("visibilitychange", refresh);

// ---- Search as you type
// Results replace the page body while there is text in the box, and the page
// comes back when it is cleared.
const box = $(".search input");
if (box) {
  const view = $("#view");
  const onSearchPage = location.pathname === "/search";
  let page = null;
  let timer, request;

  const show = async () => {
    const q = box.value.trim();
    if (!q && !onSearchPage) {
      box.classList.remove("loading");
      if (!page) return;
      view.replaceChildren(...page.nodes);
      document.title = page.title;
      history.replaceState(null, "", page.url);
      page = null;
      return;
    }
    const kind = location.pathname === "/search" && new URLSearchParams(location.search).get("kind");
    const url = `/search?q=${encodeURIComponent(q)}${kind ? `&kind=${encodeURIComponent(kind)}` : ""}`;
    const mine = (request = new AbortController());
    box.classList.add("loading");
    try {
      const doc = await load(url, mine.signal);
      if (doc && !mine.signal.aborted) {
        page ??= { nodes: [...view.childNodes], title: document.title, url: location.href };
        view.replaceChildren(...$("#view", doc).childNodes);
        document.title = doc.title;
        history.replaceState(null, "", url);
      }
    } catch (e) {
      if (e.name !== "AbortError") console.warn("search failed", e);
    }
    if (request === mine) box.classList.remove("loading");
  };
  box.addEventListener("input", () => {
    clearTimeout(timer);
    request?.abort();
    timer = setTimeout(show, box.value.trim() ? 220 : 0);
  });
  // Put the cursor after restored text, not before it.
  if (onSearchPage) box.setSelectionRange(box.value.length, box.value.length);
}

// ---- Keyboard: "/" jumps to search, Escape closes menus
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    $$("details.menu[open]").forEach((d) => {
      d.open = false;
      $("summary", d).focus();
    });
  }
  const typing = e.target.closest("input, select, textarea");
  if ((e.ctrlKey || e.metaKey) && e.key === "Enter" && e.target.matches("textarea")) {
    e.target.form.requestSubmit();
  }
  if (e.key === "/" && box && !typing && !e.ctrlKey && !e.metaKey && !e.altKey) {
    e.preventDefault();
    box.focus();
    box.select();
  }
});

// ---- Opening the message form puts the cursor in it
$(".compose")?.addEventListener("toggle", (e) => {
  if (!e.target.open) return;
  const to = $("[name=to]", e.target);
  (to.value ? $("textarea", e.target) : to).focus();
});

// ---- Menus and copy buttons
document.addEventListener("click", async (e) => {
  $$("details.menu[open]").forEach((d) => {
    if (!d.contains(e.target)) d.open = false;
  });
  // <button data-copy="#input-id">Copy</button>
  const btn = e.target.closest("[data-copy]");
  if (!btn) return;
  const input = $(btn.dataset.copy);
  input.select();
  try {
    await navigator.clipboard.writeText(input.value);
  } catch {
    document.execCommand("copy");
  }
  btn.dataset.label ??= btn.textContent;
  btn.textContent = "Copied";
  setTimeout(() => (btn.textContent = btn.dataset.label), 1500);
});

// ---- Forms: <form data-confirm="Delete this?">, and no double submits
document.addEventListener("submit", (e) => {
  const form = e.target;
  if (form.dataset.sent || (form.dataset.confirm && !confirm(form.dataset.confirm))) {
    e.preventDefault();
    return;
  }
  form.dataset.sent = "1";
});
addEventListener("pageshow", () => $$("form[data-sent]").forEach((f) => delete f.dataset.sent));

// A new share link is shown once. Drop it from the address bar and history.
if (new URLSearchParams(location.search).has("created")) {
  history.replaceState(null, "", location.pathname);
}
