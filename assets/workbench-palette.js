// Command palette for the server-rendered Workbench shell.
// Upstream opens a React command palette from Cmd/Ctrl+K; this keeps the
// same gesture and searchable actions without adding a client framework.
(() => {
  "use strict";

  const isMac = /Mac|iPhone|iPad/.test(navigator.platform || "");
  const modifier = isMac ? "metaKey" : "ctrlKey";
  let palette = null;
  let entries = [];
  let visible = [];
  let selected = 0;

  const fixedCommands = [
    { label: "New thread", detail: "Compose a draft", href: "/new" },
    { label: "Settings", detail: "General preferences", href: "/settings/general" },
    { label: "Pull requests", detail: "Review open changes", href: "/pull-requests" },
    { label: "Issues", detail: "Tracker inbox", href: "/issues" },
    { label: "Usage", detail: "Provider and thread counts", href: "/usage" },
  ];

  function collectCommands() {
    const seen = new Set();
    const commands = [];
    for (const command of fixedCommands) {
      commands.push(command);
      seen.add(command.href);
    }
    for (const anchor of document.querySelectorAll("a[href]")) {
      if (anchor.closest("#wb-command-palette")) continue;
      const href = anchor.getAttribute("href") || "";
      if (!href || href.startsWith("#") || href.startsWith("javascript:")) continue;
      if (seen.has(href)) continue;
      const label = (anchor.textContent || "").replace(/\s+/g, " ").trim();
      if (!label || label.length > 120) continue;
      seen.add(href);
      commands.push({ label, detail: href, href });
    }
    return commands;
  }

  function ensurePalette() {
    if (palette) return palette;
    palette = document.createElement("div");
    palette.id = "wb-command-palette";
    palette.hidden = true;
    palette.innerHTML = `
      <div class="wb-palette-backdrop" data-close></div>
      <div class="wb-palette-card" role="dialog" aria-modal="true" aria-label="Command palette">
        <input class="wb-palette-input" type="text" autocomplete="off" spellcheck="false"
               placeholder="Search threads, projects, settings and actions" aria-label="Search commands">
        <ul class="wb-palette-list" role="listbox"></ul>
        <div class="wb-palette-hint">↑↓ choose · Enter open · Esc close</div>
      </div>`;
    document.body.appendChild(palette);

    const input = palette.querySelector(".wb-palette-input");
    input.addEventListener("input", () => render(palette.querySelector(".wb-palette-list"), input.value));
    input.addEventListener("keydown", (event) => {
      if (event.key === "ArrowDown") {
        event.preventDefault();
        if (visible.length) selected = (selected + 1) % visible.length;
        paintSelection();
      } else if (event.key === "ArrowUp") {
        event.preventDefault();
        if (visible.length) selected = (selected - 1 + visible.length) % visible.length;
        paintSelection();
      } else if (event.key === "Enter") {
        event.preventDefault();
        const command = visible[selected];
        if (command) window.location.assign(command.href);
      } else if (event.key === "Escape") {
        event.preventDefault();
        close();
      }
    });
    palette.querySelector("[data-close]").addEventListener("click", close);
    return palette;
  }

  function render(list, query) {
    const needle = (query || "").trim().toLowerCase();
    visible = entries.filter((entry) => {
      if (!needle) return true;
      return (entry.label + " " + entry.detail).toLowerCase().includes(needle);
    });
    selected = 0;
    list.replaceChildren();
    if (!visible.length) {
      const empty = document.createElement("li");
      empty.className = "wb-palette-empty";
      empty.textContent = "No matching commands";
      list.appendChild(empty);
      return;
    }
    visible.forEach((entry, index) => {
      const item = document.createElement("li");
      item.className = "wb-palette-item";
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", index === selected ? "true" : "false");
      const label = document.createElement("span");
      label.textContent = entry.label;
      const detail = document.createElement("span");
      detail.className = "wb-palette-detail";
      detail.textContent = entry.detail;
      item.append(label, detail);
      item.addEventListener("mouseenter", () => {
        selected = index;
        paintSelection();
      });
      item.addEventListener("click", () => window.location.assign(entry.href));
      list.appendChild(item);
    });
  }

  function paintSelection() {
    if (!palette) return;
    const items = palette.querySelectorAll(".wb-palette-item");
    items.forEach((item, index) => {
      item.setAttribute("aria-selected", index === selected ? "true" : "false");
    });
    items[selected]?.scrollIntoView({ block: "nearest" });
  }

  function open() {
    const root = ensurePalette();
    entries = collectCommands();
    root.hidden = false;
    const input = root.querySelector(".wb-palette-input");
    input.value = "";
    render(root.querySelector(".wb-palette-list"), "");
    input.focus();
  }

  function close() {
    if (palette) palette.hidden = true;
  }

  function toggle() {
    if (palette && !palette.hidden) close();
    else open();
  }

  // Effective keybindings (Settings → Keybindings overrides merged
  // over upstream defaults) drive the palette/new-thread gestures;
  // the hardcoded chords remain the fallback while loading or on
  // fetch failure. `when` clauses are not evaluated here (no
  // terminal-focus context in this shell).
  let boundShortcuts = {
    "commandPalette.toggle": [{ key: "k", modKey: true }],
    "chat.new": [{ key: "n", modKey: true }],
  };
  fetch("/api/v1/keybindings", { credentials: "same-origin" })
    .then((response) => (response.ok ? response.json() : []))
    .then((bindings) => {
      if (!Array.isArray(bindings)) return;
      // The endpoint returns the effective (merged) list; when it
      // carries a command at all, its bindings replace the fallback.
      for (const command of Object.keys(boundShortcuts)) {
        const fromServer = bindings.filter((binding) => binding.command === command);
        if (fromServer.length) boundShortcuts[command] = fromServer.map((binding) => binding.shortcut);
      }
    })
    .catch(() => {});

  function shortcutMatches(event, shortcut) {
    if (!shortcut || typeof shortcut.key !== "string") return false;
    const keyOk = event.key.toLowerCase() === shortcut.key.toLowerCase();
    const metaOk = shortcut.metaKey || (shortcut.modKey && isMac);
    const ctrlOk = shortcut.ctrlKey || (shortcut.modKey && !isMac);
    return (
      keyOk &&
      event.metaKey === Boolean(metaOk) &&
      event.ctrlKey === Boolean(ctrlOk) &&
      event.shiftKey === Boolean(shortcut.shiftKey) &&
      event.altKey === Boolean(shortcut.altKey)
    );
  }

  const boundTo = (command, event) => (boundShortcuts[command] || []).some((shortcut) => shortcutMatches(event, shortcut));

  document.addEventListener("keydown", (event) => {
    if (boundTo("commandPalette.toggle", event)) {
      event.preventDefault();
      toggle();
      return;
    }
    if (boundTo("chat.new", event)) {
      const target = event.target;
      const typing = target instanceof HTMLElement &&
        (target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName));
      if (!typing) {
        event.preventDefault();
        window.location.assign("/new");
      }
    }
  });

  window.WorkbenchPalette = { open, close, toggle };
  // Deep link for documentation/screenshots and for a link that should
  // land directly in search.
  if (new URLSearchParams(window.location.search).has("palette")) open();
})();
