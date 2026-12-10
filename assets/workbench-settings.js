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
