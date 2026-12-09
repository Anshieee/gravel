// Thread notifications for the server-rendered Workbench shell.
// Mirrors upstream General → Notifications: OS notifications, an optional
// sound, and in-app toasts driven by the server's agent-awareness inbox.
(() => {
  "use strict";

  const SEEN_KEY = "workbench.notifications.seen";
  const POLL_MS = 15000;

  function cookie(name) {
    for (const pair of document.cookie.split(";")) {
      const [key, ...rest] = pair.trim().split("=");
      if (key === name) return decodeURIComponent(rest.join("="));
    }
    return "";
  }

  function mode() {
    return cookie("workbench_notification_mode") || "off";
  }

  function inAppEnabled() {
    return ["1", "true", "on"].includes(cookie("workbench_in_app_notifications"));
  }

  function wantsNotifications() {
    return mode() === "notifications" || mode() === "notifications-and-sound";
  }

  function wantsSound() {
    return mode() === "sound" || mode() === "notifications-and-sound";
  }

  let audio = null;

  function beep() {
    try {
      audio = audio || new (window.AudioContext || window.webkitAudioContext)();
      const oscillator = audio.createOscillator();
      const gain = audio.createGain();
      oscillator.frequency.value = 880;
      gain.gain.value = 0.04;
      oscillator.connect(gain);
      gain.connect(audio.destination);
      oscillator.start();
      oscillator.stop(audio.currentTime + 0.14);
    } catch {
      /* sound is best-effort */
    }
  }

  function toast(delivery) {
    const viewport = document.querySelector("[data-workbench-toasts]");
    if (!viewport) return;
    const card = document.createElement("div");
    card.className = "workbench-toast";
    const title = document.createElement("strong");
    title.textContent = delivery.headline || "Thread update";
    const body = document.createElement("span");
    body.textContent = delivery.detail || "";
    card.append(title, body);
    if (delivery.deepLink) {
      const open = document.createElement("a");
      open.href = delivery.deepLink;
      open.textContent = "Open";
      card.append(open);
    }
    viewport.append(card);
    setTimeout(() => card.remove(), 8000);
  }

  function osNotify(delivery) {
    if (!wantsNotifications() || typeof Notification === "undefined") return;
    if (Notification.permission !== "granted") return;
    try {
      const notification = new Notification(delivery.headline || "Thread update", {
        body: delivery.detail || "",
        tag: `workbench-${delivery.id}`,
      });
      notification.onclick = () => {
        window.focus();
        if (delivery.deepLink) window.location.assign(delivery.deepLink);
        notification.close();
      };
    } catch {
      /* permission or platform refused; the inbox still has the record */
    }
  }

  function deliver(delivery) {
    if (inAppEnabled()) toast(delivery);
    osNotify(delivery);
    if (wantsSound()) beep();
  }

  async function poll() {
    try {
      const response = await fetch("/api/v1/agent-awareness/deliveries?limit=20", {
        credentials: "same-origin",
        headers: { accept: "application/json" },
      });
      if (!response.ok) return;
      const body = await response.json();
      const deliveries = Array.isArray(body.deliveries) ? body.deliveries : [];
      const newest = deliveries.reduce((max, row) => Math.max(max, Number(row.id) || 0), 0);
      const seen = Number(localStorage.getItem(SEEN_KEY) || 0);
      if (!seen) {
        localStorage.setItem(SEEN_KEY, String(newest));
        return;
      }
      for (const delivery of deliveries.slice().reverse()) {
        const id = Number(delivery.id) || 0;
        if (id > seen) deliver(delivery);
      }
      if (newest > seen) localStorage.setItem(SEEN_KEY, String(newest));
    } catch {
      /* keep polling; a disconnected host will recover */
    }
  }

  window.WorkbenchNotifications = {
    refresh: poll,
    requestPermission: () => (typeof Notification === "undefined"
      ? Promise.resolve("unsupported")
      : Notification.requestPermission()),
  };

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => {
      poll();
      setInterval(poll, POLL_MS);
    });
  } else {
    poll();
    setInterval(poll, POLL_MS);
  }
})();
