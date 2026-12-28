// Cover by paste or drop: send the image like the upload form would, then follow the
// redirect to the album page (which shows the result).
(() => {
  const zone = document.getElementById("cover-drop");
  if (!zone) return;
  async function send(file) {
    if (!file || !/^image\/(jpeg|png|webp)$/.test(file.type)) {
      zone.textContent = "That isn't a JPEG, PNG or WebP image.";
      return;
    }
    zone.textContent = "Saving the cover…";
    const fd = new FormData();
    fd.append("cover", file, file.name || "pasted");
    const r = await fetch(zone.dataset.action, { method: "POST", body: fd });
    window.location.href = r.url; // the album page, with a message
  }
  const fromItems = (items) => [...(items || [])].map((i) => (i.kind === "file" ? i.getAsFile() : null)).find((f) => f && f.type.startsWith("image/"));
  // Paste works anywhere on the page unless you're typing in a field.
  if (!window.__khzCoverPaste) {
    window.__khzCoverPaste = true;
    document.addEventListener("paste", (e) => {
      const z = document.getElementById("cover-drop");
      if (!z || (e.target.closest("input, textarea") && e.target !== z)) return;
      const f = fromItems(e.clipboardData && e.clipboardData.items);
      if (f) { e.preventDefault(); z.__send(f); }
    });
  }
  zone.__send = send;
  zone.addEventListener("dragover", (e) => { e.preventDefault(); zone.classList.add("over"); });
  zone.addEventListener("dragleave", () => zone.classList.remove("over"));
  zone.addEventListener("drop", (e) => {
    e.preventDefault();
    zone.classList.remove("over");
    send(e.dataTransfer.files[0] || fromItems(e.dataTransfer.items));
  });
})();
