// Sidebar navigation entries (General → Sidebar). Settings always stays.
(() => {
  const ENTRY_HREFS = {
    pull_requests: "/pull-requests",
    issues: "/issues",
    usage: "/usage",
  };
  function cookie(name) {
    for (const pair of document.cookie.split(";")) {
      const [key, ...rest] = pair.trim().split("=");
      if (key === name) return decodeURIComponent(rest.join("="));
    }
    return null;
  }
  const raw = cookie("workbench_nav_entries");
  const enabled = raw === null
    ? new Set(Object.keys(ENTRY_HREFS))
    : new Set(raw.split(",").map(value => value.trim()).filter(Boolean));
  for (const [entry, href] of Object.entries(ENTRY_HREFS)) {
    if (enabled.has(entry)) continue;
    for (const anchor of document.querySelectorAll(`a[href="${href}"]`)) {
      anchor.hidden = true;
    }
  }

  const confirmPref = (name, fallback) => {
    const value = cookie(name);
    if (value === "1" || value === "true" || value === "on") return true;
    if (value === "0" || value === "false" || value === "off") return false;
    return fallback;
  };
  const yes = (enabled, text) => !enabled || window.confirm(text);
  document.addEventListener("submit", event => {
    const form = event.target;
    if (!(form instanceof HTMLFormElement)) return;
    const action = form.getAttribute("action") || "";
    const submitter = event.submitter;
    if (/\/pin$/.test(action)
      && submitter?.value === "false"
      && !yes(confirmPref("workbench_confirm_unpin", false), "Unpin this thread?")) {
      event.preventDefault();
    } else if (/\/archive$/.test(action)
      && !yes(confirmPref("workbench_confirm_archive", false), "Archive this thread?")) {
      event.preventDefault();
    } else if (/\/delete$/.test(action)
      && !yes(confirmPref("workbench_confirm_delete", true), "Delete this thread and its chat history?")) {
      event.preventDefault();
    } else if (/\/terminal\/session$/.test(action)
      && submitter?.value === "close"
      && !yes(confirmPref("workbench_confirm_terminal_close", true), "Close this terminal?")) {
      event.preventDefault();
    }
  });
})();

// Manual thread order (sidebar drag handles): dragging a row handle
// reorders it live; on drop the full id order is remembered in a
// cookie the server applies on the next render.
(() => {
  let draggedRow = null;
  const collectOrder = () => [...document.querySelectorAll("[data-thread-id]")]
    .map((row) => row.dataset.threadId)
    .filter(Boolean)
    .join(",");
  document.addEventListener("dragstart", (event) => {
    const handle = event.target.closest?.(".thread-drag-handle");
    draggedRow = handle?.closest("[data-thread-id]") ?? null;
    if (draggedRow) event.dataTransfer?.setData("text/plain", draggedRow.dataset.threadId);
  });
  document.addEventListener("dragover", (event) => {
    if (!draggedRow) return;
    const row = event.target.closest?.("[data-thread-id]");
    if (!row || row === draggedRow || row.parentElement !== draggedRow.parentElement) return;
    event.preventDefault();
    const rect = row.getBoundingClientRect();
    const after = event.clientY > rect.top + rect.height / 2;
    row.parentElement.insertBefore(draggedRow, after ? row.nextSibling : row);
  });
  document.addEventListener("dragend", () => {
    if (!draggedRow) return;
    draggedRow = null;
    document.cookie = `workbench_thread_order=${collectOrder()}; path=/; max-age=31536000; samesite=lax`;
  });
})();
