const search = document.querySelector(".settings-search input");
const navigation = document.querySelector(".settings-nav");

// Cross-page results from the shell's embedded search index: sections
// and curated rows on other pages, linked back with the query applied.
const indexEl = document.querySelector("#settings-search-index");
let searchIndex = [];
try { searchIndex = JSON.parse(indexEl?.textContent || "[]"); } catch (e) { searchIndex = []; }
let crossBox = null;
function renderCrossResults(words) {
  const sidebar = document.querySelector(".settings-sidebar");
  if (!sidebar) return;
  crossBox?.remove();
  crossBox = null;
  if (!words.length) return;
  const matches = searchIndex.filter(entry => {
    if (entry.href === location.pathname) return false;
    const haystack = `${entry.section} ${entry.title} ${entry.terms || ""}`.toLocaleLowerCase();
    return words.every(word => haystack.includes(word));
  }).slice(0, 8);
  if (!matches.length) return;
  crossBox = document.createElement("div");
  crossBox.className = "settings-cross-results";
  const heading = document.createElement("h3");
  heading.textContent = "Other settings pages";
  crossBox.append(heading);
  const list = document.createElement("ul");
  const params = new URLSearchParams(location.search);
  for (const entry of matches) {
    const li = document.createElement("li");
    const a = document.createElement("a");
    const url = new URL(entry.href, location.origin);
    url.searchParams.set("q", words.join(" "));
    for (const key of ["environment", "project"]) {
      const value = params.get(key);
      if (value) url.searchParams.set(key, value);
    }
    a.href = url.pathname + url.search;
    a.textContent = `${entry.title} · ${entry.section}`;
    li.append(a);
    list.append(li);
  }
  crossBox.append(list);
  sidebar.insertBefore(crossBox, navigation);
}

function applySettingsSearch() {
  if (!search) return;
  const words = search.value.trim().toLocaleLowerCase().split(/\s+/).filter(Boolean);
  for (const group of navigation.querySelectorAll(".settings-nav-group")) {
    let visible = false;
    for (const item of group.querySelectorAll("li")) {
      const label = item.textContent.trim().toLocaleLowerCase();
      item.hidden = !words.every(word => label.includes(word));
      visible ||= !item.hidden;
    }
    group.hidden = !visible;
  }

  // Search the visible page's rows as well as the section names, so a query
  // such as "confirmation" finds the control on General, not only its page.
  const content = document.querySelector(".settings-content");
  if (!content) return;
  let anyVisible = false;
  for (const section of content.querySelectorAll(".settings-section")) {
    let sectionVisible = false;
    for (const row of section.querySelectorAll(".settings-row")) {
      const haystack = row.textContent.trim().toLocaleLowerCase();
      row.hidden = words.length > 0 && !words.every(word => haystack.includes(word));
      sectionVisible ||= !row.hidden;
    }
    // Forms/sections without rows keep their own match based on heading text.
    if (!section.querySelector(".settings-row")) {
      const heading = section.textContent.trim().toLocaleLowerCase();
      sectionVisible = words.length === 0 || words.every(word => heading.includes(word));
    }
    section.hidden = !sectionVisible;
    anyVisible ||= sectionVisible;
  }
  let empty = content.querySelector("[data-settings-no-match]");
  if (words.length > 0 && !anyVisible) {
    if (!empty) {
      empty = document.createElement("p");
      empty.dataset.settingsNoMatch = "";
      empty.className = "settings-search-empty";
      empty.textContent = "No settings match this search.";
      content.prepend(empty);
    }
  } else {
    empty?.remove();
  }
  renderCrossResults(words);
}

search?.addEventListener("input", applySettingsSearch);

search?.addEventListener("keydown", event => {
  if (event.key === "Enter") {
    const firstMatch = navigation.querySelector("li:not([hidden]) a") || crossBox?.querySelector("a");
    firstMatch?.click();
  }
});

// Scope persistence + initial query from the URL: the scope form's
// selects reflect ?environment=/?project=, nav links carry them to
// other pages, and ?q= pre-fills the search (cross-page results land
// here filtered to the matching row).
const urlParams = new URLSearchParams(location.search);
for (const select of document.querySelectorAll(".settings-scope select")) {
  const value = urlParams.get(select.name);
  if (value) select.value = value;
}
for (const key of ["environment", "project"]) {
  const value = urlParams.get(key);
  if (!value) continue;
  for (const link of navigation.querySelectorAll("a[href^='/settings/']")) {
    try {
      const url = new URL(link.getAttribute("href"), location.origin);
      if (!url.searchParams.has(key)) {
        url.searchParams.set(key, value);
        link.setAttribute("href", url.pathname + url.search);
      }
    } catch (e) {}
  }
}
const initialQuery = urlParams.get("q");
if (initialQuery && search) {
  search.value = initialQuery;
  applySettingsSearch();
}

// Theme import (Settings → Appearance → Add theme): a chosen or
// dropped .json file is read into the Theme JSON textarea (256 KB
// client-side cap, upstream's file limit); the server re-validates.
const themeFileInput = document.querySelector("#theme-file-input");
const themeJson = document.querySelector("#theme-json");
const themeImportNote = document.querySelector("#theme-import-note");
function loadThemeFile(file) {
  if (!file || !themeJson) return;
  if (file.size > 262144) {
    if (themeImportNote) themeImportNote.textContent = `That file is ${file.size} bytes. Theme files are only a few KB, so this one was not read (limit 256 KB).`;
    return;
  }
  file.text().then(text => { themeJson.value = text; if (themeImportNote) themeImportNote.textContent = ""; }).catch(() => {});
}
themeFileInput?.addEventListener("change", () => loadThemeFile(themeFileInput.files?.[0]));
const themeAddDetails = document.querySelector("#theme-add");
themeAddDetails?.addEventListener("dragover", event => event.preventDefault());
themeAddDetails?.addEventListener("drop", event => {
  event.preventDefault();
  loadThemeFile(event.dataTransfer?.files?.[0]);
});

// Community theme search (Open VSX): results render as named import
// forms posting back to the appearance handler.
const vsxQuery = document.querySelector("#theme-vsx-query");
const vsxResults = document.querySelector("#theme-vsx-results");
async function searchCommunityThemes(term) {
  if (!vsxResults) return;
  vsxResults.textContent = "Searching themes...";
  try {
    const response = await fetch(`/settings/appearance/vsx-search?q=${encodeURIComponent(term || "")}`);
    const data = await response.json();
    vsxResults.textContent = "";
    if (data.error) {
      const note = document.createElement("p");
      note.className = "form-hint";
      note.textContent = data.error;
      vsxResults.append(note);
      return;
    }
    if (!data.themes?.length) {
      vsxResults.textContent = "No themes found.";
      return;
    }
    for (const theme of data.themes) {
      const row = document.createElement("div");
      row.className = "theme-vsx-result";
      const label = document.createElement("span");
      label.textContent = `${theme.name} · ${theme.publisher}`;
      const form = document.createElement("form");
      form.method = "post";
      form.action = "/settings/appearance";
      const rowInput = document.createElement("input");
      rowInput.type = "hidden";
      rowInput.name = "appearance_row";
      rowInput.value = "theme-import-vsx";
      const idInput = document.createElement("input");
      idInput.type = "hidden";
      idInput.name = "theme_vsx_id";
      idInput.value = theme.id;
      const button = document.createElement("button");
      button.className = "btn";
      button.type = "submit";
      button.textContent = "Add theme";
      form.append(rowInput, idInput, button);
      row.append(label, form);
      vsxResults.append(row);
    }
  } catch (e) {
    vsxResults.textContent = "Open VSX search is unavailable right now.";
  }
}
document.querySelector("#theme-vsx-button")?.addEventListener("click", () => searchCommunityThemes(vsxQuery?.value || ""));
vsxQuery?.addEventListener("keydown", event => {
  if (event.key === "Enter") { event.preventDefault(); searchCommunityThemes(vsxQuery.value); }
});
for (const chip of document.querySelectorAll("[data-theme-query]")) {
  chip.addEventListener("click", () => {
    if (vsxQuery) vsxQuery.value = chip.dataset.themeQuery;
    searchCommunityThemes(chip.dataset.themeQuery);
  });
}

document.addEventListener("keydown", event => {
  if (event.defaultPrevented || event.ctrlKey || event.altKey || event.metaKey) return;
  const target = event.target;
  if (target.closest?.("input, textarea, select, [contenteditable]")) return;
  if (event.key === "/" && search?.getClientRects().length) {
    event.preventDefault();
    search.focus();
  }
  if (event.key === "Escape" && !document.querySelector(".settings-shell[inert]")) {
    document.querySelector('.settings-header a[href="/"]')?.click();
  }
});

// Shortcut recorder (Settings → Keybindings): the next keydown
// becomes the chord written into the sibling key input, using the
// stored spelling (`mod+shift+k`, `space`, `esc`, …).
for (const button of document.querySelectorAll("[data-record-shortcut]")) {
  button.addEventListener("click", () => {
    const input = button.closest("form")?.querySelector("input[name='key']");
    if (!input) return;
    const original = button.textContent;
    button.textContent = "Press shortcut…";
    const capture = (event) => {
      if (["Control", "Shift", "Alt", "Meta"].includes(event.key)) return;
      event.preventDefault();
      event.stopPropagation();
      document.removeEventListener("keydown", capture, true);
      button.textContent = original;
      if (event.key === "Escape") return;
      const parts = [];
      if (event.metaKey || event.ctrlKey) parts.push("mod");
      if (event.altKey) parts.push("alt");
      if (event.shiftKey) parts.push("shift");
      const key = event.key === " " ? "space" : event.key === "Escape" ? "esc" : event.key.toLowerCase();
      if (key.length === 1 || ["arrowup", "arrowdown", "arrowleft", "arrowright", "enter", "tab", "backspace", "delete", "home", "end", "pageup", "pagedown"].includes(key) || /^f\d{1,2}$/.test(key)) {
        parts.push(key);
        input.value = parts.join("+");
        input.dispatchEvent(new Event("input", { bubbles: true }));
      }
    };
    document.addEventListener("keydown", capture, true);
    setTimeout(() => {
      document.removeEventListener("keydown", capture, true);
      button.textContent = original;
    }, 10000);
  });
}
