const search = document.querySelector(".settings-search input");
const navigation = document.querySelector(".settings-nav");

search?.addEventListener("input", () => {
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
});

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
