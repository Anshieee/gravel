(function () {
  "use strict";

  document.querySelectorAll("img[data-device-shot]").forEach(function (img) {
    const panel = img.closest(".device-panel");
    const stream = img.hasAttribute("data-device-stream");
    const status = panel?.querySelector("[data-device-status]");
    const url = "/api/v1/devices/" + encodeURIComponent(img.dataset.deviceShot);
    let gesture;

    async function send(payload) {
      if (status) status.textContent = "";
      try {
        const response = await fetch(url + "/input", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify(payload),
        });
        if (!response.ok) {
          const result = await response.json().catch(() => null);
          throw new Error(result?.error || "Could not send device input.");
        }
        if (!stream) {
          window.setTimeout(() => { img.src = url + "/screenshot?t=" + Date.now(); }, 250);
        }
        return true;
      } catch (error) {
        if (status) status.textContent = error.message;
        return false;
      }
    }

    function point(event) {
      const rect = img.getBoundingClientRect();
      if (!rect.width || !rect.height || !img.naturalWidth || !img.naturalHeight) return null;
      return {
        x: Math.max(0, Math.min(img.naturalWidth - 1,
          Math.round((event.clientX - rect.left) * img.naturalWidth / rect.width))),
        y: Math.max(0, Math.min(img.naturalHeight - 1,
          Math.round((event.clientY - rect.top) * img.naturalHeight / rect.height))),
      };
    }

    img.addEventListener("dragstart", event => event.preventDefault());
    img.addEventListener("pointerdown", event => {
      if (!event.isPrimary || event.button !== 0) return;
      const start = point(event);
      if (!start) return;
      gesture = {...start, at: performance.now(), id: event.pointerId};
      img.setPointerCapture(event.pointerId);
    });
    img.addEventListener("pointercancel", () => { gesture = null; });
    img.addEventListener("pointerup", event => {
      if (gesture?.id !== event.pointerId) return;
      const start = gesture;
      gesture = null;
      const end = point(event);
      if (!end) return;
      if (Math.hypot(end.x - start.x, end.y - start.y) > 10) {
        void send({
          type: "swipe", x1: start.x, y1: start.y, x2: end.x, y2: end.y,
          durationMs: Math.max(100, Math.min(1500, Math.round(performance.now() - start.at))),
        });
      } else {
        void send({ type: "tap", x: end.x, y: end.y });
      }
    });
    img.addEventListener("error", () => {
      if (status) status.textContent = "The device screen is unavailable.";
    });
    panel?.querySelectorAll("[data-device-key]").forEach(button => {
      button.addEventListener("click", () => void send({type: "key", key: button.dataset.deviceKey}));
    });
    panel?.querySelector("[data-device-text]")?.addEventListener("submit", async event => {
      event.preventDefault();
      const input = event.currentTarget.elements.text;
      if (await send({type: "text", text: input.value})) input.value = "";
    });
  });
})();
