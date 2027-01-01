// Cover by paste or drop: send the image like the upload form would, then follow the
// redirect (to the album page, or back to Review → Cards when the zone says so).
// A page can have several zones (one per card); a paste goes to the one you clicked,
// or to the only one there is.
(() => {
  const ok = (f) => f && /^image\/(jpeg|png|webp)$/.test(f.type);
  async function send(zone, file) {
    if (!ok(file)) {
      alert("That isn't a JPEG, PNG or WebP image.");
      return;
    }
    zone.textContent = "Saving the cover…";
    const fd = new FormData();
    fd.append("cover", file, file.name || "pasted");
    if (zone.dataset.return) fd.append("return", zone.dataset.return);
    try {
      const r = await fetch(zone.dataset.action, { method: "POST", body: fd });
      window.location.href = r.url;
    } catch (_) { window.khzToast?.("The server didn't respond; the image wasn't sent.", true); }
  }
  const fromItems = (items) => [...(items || [])].map((i) => (i.kind === "file" ? i.getAsFile() : null)).find((f) => f && f.type.startsWith("image/"));
  for (const zone of document.querySelectorAll(".cover-drop")) {
    if (zone.__khz) continue;
    zone.__khz = true;
    zone.__send = (f) => send(zone, f);
    zone.addEventListener("dragover", (e) => { e.preventDefault(); zone.classList.add("over"); });
    zone.addEventListener("dragleave", () => zone.classList.remove("over"));
    zone.addEventListener("drop", (e) => {
      e.preventDefault();
      zone.classList.remove("over");
      send(zone, e.dataTransfer.files[0] || fromItems(e.dataTransfer.items));
    });
  }
  // Paste works anywhere on the page unless you're typing in a field.
  if (!window.__khzCoverPaste) {
    window.__khzCoverPaste = true;
    document.addEventListener("paste", (e) => {
      const zones = [...document.querySelectorAll(".cover-drop")];
      if (!zones.length || (e.target.closest && e.target.closest("input, textarea"))) return;
      const f = fromItems(e.clipboardData && e.clipboardData.items);
      if (!f) return;
      const focused = document.activeElement && document.activeElement.closest && document.activeElement.closest(".cover-drop");
      const zone = focused || (zones.length === 1 ? zones[0] : null);
      e.preventDefault();
      if (!zone) {
        alert("Click the album's cover box first, then paste.");
        return;
      }
      zone.__send(f);
    });
  }
})();
