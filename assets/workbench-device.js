// Tap-to-touch for the Devices settings preview: clicking the live
// screenshot sends an `input tap` at the same relative position, then
// refreshes the screenshot. Navigation buttons are plain forms and work
// without this script.
(function () {
  "use strict";
  document.querySelectorAll("img[data-device-shot]").forEach(function (img) {
    img.addEventListener("click", function (event) {
      var rect = img.getBoundingClientRect();
      if (!rect.width || !rect.height || !img.naturalWidth || !img.naturalHeight) return;
      var x = Math.round(((event.clientX - rect.left) / rect.width) * img.naturalWidth);
      var y = Math.round(((event.clientY - rect.top) / rect.height) * img.naturalHeight);
      fetch("/api/v1/devices/" + encodeURIComponent(img.dataset.deviceShot) + "/input", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ type: "tap", x: x, y: y }),
      })
        .then(function (response) {
          if (!response.ok) return;
          window.setTimeout(function () {
            img.src =
              "/api/v1/devices/" +
              encodeURIComponent(img.dataset.deviceShot) +
              "/screenshot?t=" +
              Date.now();
          }, 250);
        })
        .catch(function () {});
    });
  });
})();
