const search = document.querySelector(".settings-search input");
const navigation = document.querySelector(".settings-nav");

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
}

search?.addEventListener("input", applySettingsSearch);

search?.addEventListener("keydown", event => {
  if (event.key === "Enter") {
    const firstMatch = navigation.querySelector("li:not([hidden]) a");
    firstMatch?.click();
  }
});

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
