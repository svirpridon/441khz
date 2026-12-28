// The virtual-track editor. Segments are kept as the objects splits.json holds
// ({start, title, recording, ...}); unknown keys ride along untouched.
(() => {
  const root = document.getElementById("splitter");
  if (!root) return;
  const D = JSON.parse(root.dataset.split);
  const $ = (id) => document.getElementById(id);
  const audio = $("s-audio"), bar = $("s-bar"), rows = $("s-rows");
  const segs = D.segments.map((s) => ({ ...s })).sort((a, b) => a.start - b.start);
  let sel = -1, stopAt = null, dirty = false;
  audio.src = D.src;

  const secs = (samples) => samples / D.rate;
  const snap = (samples) => Math.round(samples / D.frame) * D.frame;
  const fmt = (s) => {
    s = Math.max(0, s);
    const m = Math.floor(s / 60), r = (s - m * 60).toFixed(2).padStart(5, "0");
    return `${m}:${r}`;
  };
  const end = (i) => (i + 1 < segs.length ? segs[i + 1].start : D.total);

  function render() {
    const blocks = $("s-blocks");
    blocks.replaceChildren(...segs.map((s, i) => {
      const b = document.createElement("div");
      b.className = "s-block" + (i % 2 ? " alt" : "");
      b.style.left = `${(s.start / D.total) * 100}%`;
      b.style.width = `${((end(i) - s.start) / D.total) * 100}%`;
      b.title = s.title || `(part ${i + 1})`;
      b.textContent = s.title || "";
      if (i > 0) {
        const m = document.createElement("button");
        m.type = "button";
        m.className = "s-cut" + (i === sel ? " sel" : "");
        m.setAttribute("aria-label", `Cut at ${fmt(secs(s.start))}`);
        m.onclick = (e) => { e.stopPropagation(); select(i); };
        b.append(m);
      }
      return b;
    }));
    rows.replaceChildren(...segs.map((s, i) => {
      const tr = document.createElement("tr");
      if (i === sel) tr.className = "sel";
      const td = (x) => { const c = document.createElement("td"); if (x instanceof Node) c.append(x); else c.textContent = x; return c; };
      const input = (key, ph) => {
        const el = document.createElement("input");
        el.value = s[key] || ""; el.placeholder = ph;
        el.oninput = () => { s[key] = el.value; dirty = true; renderBlocksOnly(); };
        return el;
      };
      const play = document.createElement("button");
      play.type = "button"; play.textContent = "▶"; play.setAttribute("aria-label", `Play part ${i + 1}`);
      play.onclick = () => playRange(s.start, end(i));
      tr.append(td(String(i + 1)), td(fmt(secs(s.start))), td(fmt(secs(end(i) - s.start))),
        td(input("title", i === 0 ? "Title" : "Title of this part")), td(input("recording", "MBID")), td(play));
      tr.children[1].className = tr.children[2].className = "num";
      return tr;
    }));
    const box = $("s-sel");
    box.hidden = sel < 1;
    if (sel >= 1) $("s-sel-t").textContent = fmt(secs(segs[sel].start));
  }
  function renderBlocksOnly() {
    root.querySelectorAll(".s-block").forEach((b, i) => { b.textContent = segs[i].title || ""; b.title = segs[i].title || `(part ${i + 1})`; if (i > 0) { /* keep marker */ } });
    render();
  }
  function select(i) { sel = i; render(); }

  function playRange(from, to) {
    document.getElementById("p-audio")?.pause();
    audio.currentTime = secs(from);
    stopAt = to < D.total ? secs(to) : null;
    audio.play().catch(() => {});
  }
  function toggle() {
    document.getElementById("p-audio")?.pause();
    stopAt = null;
    audio.paused ? audio.play().catch(() => {}) : audio.pause();
  }
  function cut() {
    const at = snap(audio.currentTime * D.rate);
    if (at <= 0 || at >= D.total - D.frame || segs.some((s) => Math.abs(s.start - at) < D.frame)) return;
    segs.push({ start: at, title: "" });
    segs.sort((a, b) => a.start - b.start);
    dirty = true;
    select(segs.findIndex((s) => s.start === at));
  }
  function nudge(d) {
    if (sel < 1) return;
    const lo = segs[sel - 1].start + D.frame, hi = end(sel) - D.frame;
    segs[sel].start = Math.min(hi, Math.max(lo, snap(segs[sel].start + d * D.rate)));
    dirty = true;
    render();
  }

  $("s-play").onclick = toggle;
  $("s-back").onclick = () => { audio.currentTime = Math.max(0, audio.currentTime - 5); };
  $("s-fwd").onclick = () => { audio.currentTime = Math.min(secs(D.total), audio.currentTime + 5); };
  $("s-cut").onclick = cut;
  root.querySelectorAll("[data-nudge]").forEach((b) => { b.onclick = () => nudge(Number(b.dataset.nudge)); });
  $("s-around").onclick = () => { if (sel >= 1) playRange(Math.max(0, segs[sel].start - 3 * D.rate), Math.min(D.total, segs[sel].start + 3 * D.rate)); };
  $("s-del").onclick = () => { if (sel >= 1) { segs.splice(sel, 1); sel = -1; dirty = true; render(); } };
  bar.onclick = (e) => {
    const r = bar.getBoundingClientRect();
    audio.currentTime = ((e.clientX - r.left) / r.width) * secs(D.total);
  };
  audio.addEventListener("play", () => { $("s-play").textContent = "Pause"; });
  audio.addEventListener("pause", () => { $("s-play").textContent = "Play"; });
  audio.addEventListener("timeupdate", () => {
    if (stopAt !== null && audio.currentTime >= stopAt) { audio.pause(); stopAt = null; }
    $("s-time").textContent = fmt(audio.currentTime);
    $("s-head").style.left = `${(audio.currentTime / secs(D.total)) * 100}%`;
  });
  $("s-save").onclick = async () => {
    const msg = $("s-msg");
    msg.textContent = "Saving…"; msg.className = "";
    try {
      const r = await fetch(D.save, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ segments: segs }) });
      const j = await r.json().catch(() => ({ message: `HTTP ${r.status}` }));
      msg.textContent = j.message || (r.ok ? "Saved." : `HTTP ${r.status}`);
      msg.className = r.ok ? "ok" : "bad";
      if (r.ok) dirty = false;
    } catch (e) { msg.textContent = String(e); msg.className = "bad"; }
  };

  // One key handler for the whole session; it drives whichever editor is on screen.
  window.__khzSplit = { toggle, cut, seek: (d) => { audio.currentTime = Math.max(0, audio.currentTime + d); } };
  if (!window.__khzSplitKeys) {
    window.__khzSplitKeys = true;
    document.addEventListener("keydown", (e) => {
      const ed = document.getElementById("splitter") && window.__khzSplit;
      if (!ed || e.target.closest("input, textarea, select") || e.ctrlKey || e.metaKey || e.altKey) return;
      if (e.key === " ") { e.preventDefault(); ed.toggle(); }
      else if (e.key === "c" || e.key === "C") ed.cut();
      else if (e.key === "ArrowLeft") ed.seek(-5);
      else if (e.key === "ArrowRight") ed.seek(5);
    });
  }
  window.addEventListener("beforeunload", (e) => { if (dirty && document.getElementById("splitter")) e.preventDefault(); });
  render();
})();
