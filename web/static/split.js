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
  let lev = null, suggestions = []; // loudness per CD frame (0..255 over -80..0 dBFS)
  const snapBox = $("s-snap");
  snapBox.checked = localStorage.getItem("khz.snap") !== "0";
  snapBox.onchange = () => localStorage.setItem("khz.snap", snapBox.checked ? "1" : "0");
  audio.src = D.src;

  const secs = (samples) => samples / D.rate;
  const snap = (samples) => Math.round(samples / D.frame) * D.frame;
  const fmt = (s) => {
    s = Math.max(0, s);
    const m = Math.floor(s / 60), r = (s - m * 60).toFixed(2).padStart(5, "0");
    return `${m}:${r}`;
  };
  const end = (i) => (i + 1 < segs.length ? segs[i + 1].start : D.total);

  // The quietest moment within ±radius seconds of a sample position: the lowest frame,
  // widened to the run of frames within ~1.5 dB of it, and the middle of that run (a
  // silent gap gets cut in its middle). Stays a frame away from either end of the file.
  function quietest(at, radius) {
    if (!lev) return at;
    const r = Math.round((radius * D.rate) / D.frame), c = Math.round(at / D.frame);
    const lo = Math.max(1, c - r), hi = Math.min(lev.length - 2, c + r);
    if (hi <= lo) return at;
    let m = lo;
    for (let i = lo; i <= hi; i++) if (lev[i] < lev[m] || (lev[i] === lev[m] && Math.abs(i - c) < Math.abs(m - c))) m = i;
    let a = m, b = m;
    while (a > lo && lev[a - 1] <= lev[m] + 5) a--;
    while (b < hi && lev[b + 1] <= lev[m] + 5) b++;
    return Math.round((a + b) / 2) * D.frame;
  }

  // Quiet spots worth a listen: frames well below the track's typical level that are the
  // lowest point within ±1.5 s, deepest first, at most 8, none in the first/last 3 s.
  function suggest() {
    const n = lev.length, w = Math.round((1.5 * D.rate) / D.frame), edge = Math.round((3 * D.rate) / D.frame);
    const sorted = Array.from(lev).sort((x, y) => x - y);
    const median = sorted[Math.floor(n / 2)];
    // Leading and trailing silence aren't boundaries: only look between the first and last
    // moments that are anywhere near the music's level.
    let first = 0, last = n - 1;
    while (first < n && lev[first] <= median - 38) first++;
    while (last > 0 && lev[last] <= median - 38) last--;
    const cands = [];
    for (let i = Math.max(edge, first); i < Math.min(n - edge, last); i++) {
      if (lev[i] > median - 38) continue; // at least ~12 dB under the median
      let isMin = true;
      for (let j = Math.max(0, i - w); j <= Math.min(n - 1, i + w) && isMin; j++) if (lev[j] < lev[i] || (lev[j] === lev[i] && j < i)) isMin = false;
      if (isMin) cands.push({ at: quietest(i * D.frame, 1.5), depth: median - lev[i] });
    }
    cands.sort((x, y) => y.depth - x.depth);
    const out = [];
    for (const c of cands) if (out.length < 8 && out.every((o) => Math.abs(o.at - c.at) > 3 * D.rate)) out.push(c);
    return out.sort((x, y) => x.at - y.at);
  }

  function drawWave() {
    const cv = $("s-wave");
    if (!lev || !cv) return;
    const dpr = window.devicePixelRatio || 1, W = Math.max(1, Math.round(bar.clientWidth * dpr)), H = Math.max(1, Math.round(bar.clientHeight * dpr));
    cv.width = W; cv.height = H;
    const g = cv.getContext("2d");
    g.clearRect(0, 0, W, H);
    g.fillStyle = getComputedStyle(root).getPropertyValue("--fg") || "#888";
    g.globalAlpha = 0.45;
    for (let x = 0; x < W; x++) {
      const a = Math.floor((x * lev.length) / W), b = Math.max(a + 1, Math.floor(((x + 1) * lev.length) / W));
      let v = 0;
      for (let i = a; i < b && i < lev.length; i++) v = Math.max(v, lev[i]);
      const h = (v / 255) * H * 0.9;
      g.fillRect(x, (H - h) / 2, 1, Math.max(1, h));
    }
  }

  function renderTicks() {
    const box = $("s-ticks");
    box.replaceChildren(...suggestions.filter((sg) => segs.every((s) => Math.abs(s.start - sg.at) > D.rate)).map((sg) => {
      const t = document.createElement("button");
      t.type = "button"; t.className = "s-tick";
      t.style.left = `${(sg.at / D.total) * 100}%`;
      t.title = `Quiet at ${fmt(secs(sg.at))}: click to cut here`;
      t.setAttribute("aria-label", t.title);
      t.textContent = "▾";
      t.onclick = (e) => { e.stopPropagation(); addCut(sg.at); };
      return t;
    }));
  }

  // The timeline only. Typing a title redraws just this, so the input keeps focus.
  function renderBlocks() {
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
  }

  function render() {
    renderBlocks();
    renderTicks();
    rows.replaceChildren(...segs.map((s, i) => {
      const tr = document.createElement("tr");
      if (i === sel) tr.className = "sel";
      const td = (x) => { const c = document.createElement("td"); if (x instanceof Node) c.append(x); else c.textContent = x; return c; };
      const input = (key, ph) => {
        const el = document.createElement("input");
        el.value = s[key] || ""; el.placeholder = ph;
        el.oninput = () => { s[key] = el.value; dirty = true; renderBlocks(); };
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
    let at = snap(audio.currentTime * D.rate);
    if (snapBox.checked) at = quietest(at, 1.5);
    addCut(at);
  }
  function addCut(at) {
    at = snap(at);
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
  $("s-snapsel").onclick = () => {
    if (sel < 1) return;
    const lo = segs[sel - 1].start + D.frame, hi = end(sel) - D.frame;
    segs[sel].start = Math.min(hi, Math.max(lo, snap(quietest(segs[sel].start, 1.5))));
    dirty = true;
    render();
  };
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
  // Loudness arrives separately (the first time, the server decodes the whole file).
  $("s-sugg-note").textContent = "Measuring loudness…";
  fetch(D.envelope).then((r) => r.json()).then((e) => {
    const bin = atob(e.levels);
    lev = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) lev[i] = bin.charCodeAt(i);
    suggestions = suggest();
    $("s-sugg-note").textContent = suggestions.length ? `${suggestions.length} quiet spot${suggestions.length === 1 ? "" : "s"} marked ▾.` : "No clear quiet spots: the music runs straight through.";
    drawWave();
    render();
  }).catch(() => { $("s-sugg-note").textContent = "Couldn't measure loudness; snapping is off."; snapBox.checked = false; });
  window.addEventListener("resize", drawWave);
})();
