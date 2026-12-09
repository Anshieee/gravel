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
    const style = document.createElement("style");
    style.textContent = `
      #wb-command-palette { position: fixed; inset: 0; z-index: 10000; font: 14px/1.4 system-ui, sans-serif; }
      #wb-command-palette[hidden] { display: none; }
      #wb-command-palette .wb-palette-backdrop { position: absolute; inset: 0; background: rgba(8, 10, 14, .55); backdrop-filter: blur(3px); }
      #wb-command-palette .wb-palette-card { position: relative; width: min(640px, calc(100vw - 32px)); margin: 12vh auto 0; background: #171a20; color: #eceef2; border: 1px solid #333945; border-radius: 14px; box-shadow: 0 24px 80px rgba(0,0,0,.5); overflow: hidden; }
      #wb-command-palette .wb-palette-input { width: 100%; box-sizing: border-box; padding: 16px 18px; border: 0; border-bottom: 1px solid #2b3039; background: transparent; color: inherit; font: inherit; font-size: 16px; outline: none; }
      #wb-command-palette .wb-palette-list { list-style: none; margin: 0; padding: 6px; max-height: 52vh; overflow-y: auto; }
      #wb-command-palette .wb-palette-item { display: flex; justify-content: space-between; gap: 16px; padding: 10px 12px; border-radius: 9px; cursor: pointer; }
      #wb-command-palette .wb-palette-item[aria-selected="true"] { background: #2a3140; }
      #wb-command-palette .wb-palette-detail { color: #9aa3b2; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
      #wb-command-palette .wb-palette-hint { padding: 9px 14px; border-top: 1px solid #2b3039; color: #8b93a1; font-size: 12px; }
      #wb-command-palette .wb-palette-empty { padding: 18px; color: #9aa3b2; }
      @media (prefers-color-scheme: light) {
        #wb-command-palette .wb-palette-card { background: #fff; color: #1b1f27; border-color: #d9dde5; }
        #wb-command-palette .wb-palette-input { border-color: #e6e9ef; }
        #wb-command-palette .wb-palette-item[aria-selected="true"] { background: #eef1f6; }
        #wb-command-palette .wb-palette-detail { color: #667085; }
        #wb-command-palette .wb-palette-hint { border-color: #e6e9ef; color: #667085; }
      }`;
    document.head.appendChild(style);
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

  document.addEventListener("keydown", (event) => {
    if (event[modifier] && event.key.toLowerCase() === "k") {
      event.preventDefault();
      toggle();
      return;
    }
    if (event[modifier] && event.key.toLowerCase() === "n" && !event.shiftKey && !event.altKey) {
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
})();
