(() => {
  const browser = document.querySelector("[data-browser]");
  if (!browser) return;
  const form = browser.querySelector("[data-browser-address]");
  const address = form.elements.url;
  const frame = browser.querySelector("[data-browser-frame]");
  const notice = browser.querySelector("[data-browser-status]");
  const controls = Array.from(browser.querySelectorAll("[data-browser-command]"));
  const api = "/api/v1/threads/" + browser.dataset.browser + "/browser";
  const tab = browser.dataset.tab;
  let socket;
  let viewport;
  let canOperate = false;
  let controller = "";
  let frameUrl;

  function send(message) {
    if (socket?.readyState === WebSocket.OPEN) socket.send(JSON.stringify(message));
  }
  async function post(path, data) {
    const response = await fetch(path, {
      method: "POST",
      headers: {"Content-Type": "application/json"},
      body: JSON.stringify(data),
    });
    if (!response.ok) throw new Error(await response.text());
    return response.json();
  }
  // Address-bar search templates (upstream shared/preview.ts): the engine
  // and custom template come from Settings → Browser via data attributes;
  // an unusable custom template falls back to DuckDuckGo.
  const SEARCH_TEMPLATES = {
    duckduckgo: "https://duckduckgo.com/?q=%s",
    google: "https://www.google.com/search?q=%s",
    bing: "https://www.bing.com/search?q=%s",
    brave: "https://search.brave.com/search?q=%s",
    kagi: "https://kagi.com/search?q=%s",
    ecosia: "https://www.ecosia.org/search?q=%s",
  };
  function validSearchTemplate(template) {
    if (!template || !template.includes("%s")) return false;
    try {
      const fill = (q) => template.replaceAll("%s", encodeURIComponent(q));
      const a = new URL(fill("a"));
      const b = new URL(fill("b"));
      const authority = (u) => u.username + ":" + u.password + "@" + u.host;
      return (a.protocol === "http:" || a.protocol === "https:") && authority(a) === authority(b);
    } catch (e) {
      return false;
    }
  }
  function searchTemplate() {
    const engine = browser.dataset.searchEngine || "duckduckgo";
    if (engine === "custom") {
      const custom = (browser.dataset.customSearchUrl || "").trim();
      return validSearchTemplate(custom) ? custom : SEARCH_TEMPLATES.duckduckgo;
    }
    return SEARCH_TEMPLATES[engine] || SEARCH_TEMPLATES.duckduckgo;
  }
  form.addEventListener("submit", async event => {
    event.preventDefault();
    const input = address.value.trim();
    if (!input) return;
    const url = /\s/.test(input) || (!/[.:/]/.test(input) && input !== "localhost")
      ? searchTemplate().replaceAll("%s", encodeURIComponent(input)) : input;
    if (tab) {
      send({type: "navigate", url});
      return;
    }
    form.querySelector("button").disabled = true;
    notice.textContent = "Opening browser…";
    try {
      const newTab = await post(api, {url});
      const query = new URLSearchParams(location.search);
      query.set("tab", newTab.tabId);
      location.search = query;
    } catch (error) {
      notice.textContent = error.message;
      form.querySelector("button").disabled = false;
    }
  });
  for (const shortcut of browser.querySelectorAll("[data-browser-url]")) {
    shortcut.addEventListener("click", () => {
      address.value = shortcut.dataset.browserUrl;
      form.requestSubmit();
    });
  }
  if (!tab) return;

  let page = {};
  function updateControls() {
    const active = controller === "you";
    form.querySelector("button").disabled = !active;
    for (const button of controls) {
      const command = button.dataset.browserCommand;
      if (command === "back") button.disabled = !active || !page.canGoBack;
      else if (command === "forward") button.disabled = !active || !page.canGoForward;
      else if (command === "takeControl") button.hidden = !canOperate || active;
      else if (command === "close") button.disabled = !canOperate;
      else button.disabled = !active;
    }
  }
  updateControls();

  const wsUrl = new URL("/api/preview-stream/ws", location.href);
  wsUrl.protocol = location.protocol === "https:" ? "wss:" : "ws:";
  wsUrl.search = new URLSearchParams({threadId: browser.dataset.browser, tabId: tab});
  socket = new WebSocket(wsUrl);
  socket.onmessage = event => {
    if (event.data instanceof Blob) {
      const previous = frameUrl;
      frameUrl = URL.createObjectURL(event.data);
      frame.onload = frame.onerror = () => {
        if (previous) URL.revokeObjectURL(previous);
        send({type: "ack"});
      };
      frame.src = frameUrl;
      frame.hidden = false;
      return;
    }
    const message = JSON.parse(event.data);
    if (message.type === "viewport") {
      viewport = message;
    } else if (message.type === "state") {
      page = message.snapshot;
      const status = page.navStatus;
      if (document.activeElement !== address) address.value = status.url || "";
      if (status._tag === "LoadFailed") notice.textContent = status.description;
      else if (status._tag === "Loading") notice.textContent = "Loading…";
      else notice.textContent = status.title || "";
      updateControls();
    } else if (message.type === "control") {
      canOperate = message.canOperate;
      controller = message.controller;
      updateControls();
    } else if (message.type === "clipboard") {
      if (message.text) {
        navigator.clipboard?.writeText(message.text)
          .then(() => { notice.textContent = "Copied selection"; })
          .catch(() => { notice.textContent = "The browser selection could not be copied"; });
      } else {
        notice.textContent = "Nothing is selected in the browser";
      }
    } else if (message.type === "inputError" || message.type === "unavailable") {
      notice.textContent = message.message;
    }
  };
  socket.onclose = () => {
    if (frameUrl) URL.revokeObjectURL(frameUrl);
    controller = "";
    updateControls();
    notice.textContent = "Browser disconnected";
  };

  for (const button of controls) button.addEventListener("click", async () => {
    const command = button.dataset.browserCommand;
    if (command === "close") {
      try {
        await post(api + "/" + encodeURIComponent(tab) + "/close", {});
        const url = new URL(location.href);
        url.searchParams.set("tab", "new");
        location.assign(url);
      } catch (error) {
        notice.textContent = error.message;
      }
    } else if (command === "back" || command === "forward") {
      send({type: "history", delta: command === "back" ? -1 : 1});
    } else if (command === "copySelection") {
      send({type: "clipboardRead"});
    } else {
      send({type: command});
    }
  });

  const size = browser.querySelector("[data-browser-size]");
  size.addEventListener("change", () => {
    const [width, height] = size.value.split("x").map(Number);
    const setting = width ? {_tag: "freeform", width, height} : {_tag: "fill"};
    send({type: "viewport", setting});
  });

  const modifiers = event => (event.altKey ? 1 : 0) + (event.ctrlKey ? 2 : 0) +
    (event.metaKey ? 4 : 0) + (event.shiftKey ? 8 : 0);
  const position = event => {
    if (!viewport) return null;
    const bounds = frame.getBoundingClientRect();
    return {
      x: (event.clientX - bounds.left) / bounds.width * viewport.width,
      y: (event.clientY - bounds.top) / bounds.height * viewport.height,
      modifiers: modifiers(event),
    };
  };
  for (const action of ["move", "down", "up"]) frame.addEventListener("pointer" + action, event => {
    if (controller !== "you") return;
    const point = position(event);
    if (!point) return;
    if (action === "down") {
      event.preventDefault();
      frame.focus({preventScroll: true});
      frame.setPointerCapture(event.pointerId);
    }
    send({type: "mouse", action, ...point,
      button: ["left", "middle", "right"][event.button] ?? "none",
      buttons: event.buttons, clickCount: action === "move" ? 0 : Math.min(event.detail || 1, 3)});
  });
  frame.addEventListener("contextmenu", event => event.preventDefault());
  frame.addEventListener("wheel", event => {
    if (controller !== "you") return;
    const point = position(event);
    if (!point) return;
    event.preventDefault();
    const scale = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? viewport.height : 1;
    send({type: "wheel", ...point, deltaX: event.deltaX * scale, deltaY: event.deltaY * scale});
  }, {passive: false});
  for (const action of ["down", "up"]) frame.addEventListener("key" + action, event => {
    if (controller !== "you") return;
    if (event.key === "Escape") {
      if (action === "down") address.focus();
      return;
    }
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "v") return;
    event.preventDefault();
    const text = action === "down" && event.key.length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey
      ? event.key : "";
    send({type: "key", action, key: event.key, code: event.code, keyCode: event.keyCode,
      modifiers: modifiers(event), text});
  });
  frame.addEventListener("paste", event => {
    if (controller !== "you") return;
    event.preventDefault();
    send({type: "text", text: event.clipboardData.getData("text")});
  });
})();
