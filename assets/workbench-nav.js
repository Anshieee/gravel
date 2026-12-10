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
})();
