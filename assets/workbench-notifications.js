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

  // Called from a gesture so browsers allow later background playback
  // (upstream `unlockNotificationAudio`).
  function unlockAudio() {
    try {
      audio = audio || new (window.AudioContext || window.webkitAudioContext)();
      if (audio.state === "suspended") void audio.resume().catch(() => {});
    } catch {
      /* sound is best-effort */
    }
  }
  document.addEventListener("pointerdown", unlockAudio);
  document.addEventListener("keydown", unlockAudio);

  function beep() {
    try {
      unlockAudio();
      if (!audio || audio.state !== "running") return;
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

  // The thread open in this window (`?thread=<id>` in the workspace
  // shell), mirroring upstream's active-route thread.
  function activeThreadId() {
    return new URLSearchParams(window.location.search).get("thread") || "";
  }

  function isActiveThread(delivery) {
    const active = activeThreadId();
    return active !== "" && String(delivery.threadId ?? "") === active;
  }

  function appFocused() {
    return document.visibilityState === "visible" && document.hasFocus();
  }

  // Upstream `ThreadNotificationCoordinator.present` gating: sound plays
  // regardless; a toast only shows while the app is focused and the
  // delivery is for another thread; an OS notification is suppressed
  // while the app is focused (the open thread needs no alert) — so the
  // focused thread itself only ever gets the sound.
  function deliveryPlan(delivery) {
    const focused = appFocused();
    const toast = inAppEnabled() && focused && !isActiveThread(delivery);
    return {
      sound: wantsSound(),
      toast,
      os: wantsNotifications() && !focused && !toast,
    };
  }

  function deliver(delivery) {
    const plan = deliveryPlan(delivery);
    if (plan.sound) beep();
    if (plan.toast) {
      toast(delivery);
      return;
    }
    if (plan.os) osNotify(delivery);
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
    isActiveThread,
    deliveryPlan,
  };

  // Inline browser-permission prompt (upstream `NotificationSettings`):
  // choosing a mode with desktop notifications asks the browser first;
  // the save only proceeds when permission is granted, and the row
  // explains itself otherwise. Sound modes unlock audio on the gesture.
  document.addEventListener("submit", (event) => {
    const form = event.target;
    if (!(form instanceof HTMLFormElement)) return;
    const select = form.querySelector('select[name="notification_mode"]');
    if (!select) return;
    const value = select.value;
    if (value === "sound" || value === "notifications-and-sound") unlockAudio();
    if (value !== "notifications" && value !== "notifications-and-sound") return;
    const message = form.querySelector(".notification-permission-message");
    const show = (text) => {
      if (message) {
        message.textContent = text;
        message.hidden = false;
      }
    };
    if (typeof Notification === "undefined" || !window.isSecureContext) {
      event.preventDefault();
      show("Notifications need a supported browser over HTTPS, or the desktop app. Sound only is still available.");
      return;
    }
    if (Notification.permission === "granted") return;
    event.preventDefault();
    Promise.resolve()
      .then(() => Notification.requestPermission())
      .then((permission) => {
        if (permission === "granted") {
          form.submit();
        } else {
          show("Allow notifications in your browser or system settings, then choose this option again. Sound only is still available.");
        }
      })
      .catch(() => show("Notifications are unavailable in this browser. Sound only is still available."));
  });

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
