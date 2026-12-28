// The persistent player. Pages swap only #main, so this element and its queue survive
// navigation; the queue is also kept in localStorage so a reload doesn't lose it.
(() => {
  const $ = (id) => document.getElementById(id);
  const audio = $("p-audio"), bar = $("p-bar"), list = $("p-queue");
  let queue = [], cur = -1, seeking = false;
  const svg = (d) => `<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path fill="currentColor" d="${d}"/></svg>`;
  const ICON_PLAY = svg("M7 4v16l13-8z"), ICON_PAUSE = svg("M6 4h4v16H6zM14 4h4v16h-4z");

  const fmt = (s) => {
    s = Math.max(0, Math.round(s || 0));
    const h = Math.floor(s / 3600), m = Math.floor(s / 60) % 60, ss = String(s % 60).padStart(2, "0");
    return h ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
  };
  const save = () => localStorage.setItem("khz.queue", JSON.stringify({ queue, cur, t: audio.currentTime || 0 }));

  function show() {
    const t = queue[cur];
    $("p-title").textContent = t ? t.title || "(untitled)" : "Nothing playing";
    $("p-sub").textContent = t ? [t.artist, t.album].filter(Boolean).join(" · ") : "";
    const img = $("p-cover");
    if (t && t.cover) { img.src = t.cover; img.hidden = false; } else { img.hidden = true; }
    document.title = t ? `${t.title} · 441khz` : document.title;
    $("p-play").innerHTML = audio.paused ? ICON_PLAY : ICON_PAUSE;
    $("p-play").setAttribute("aria-label", audio.paused ? "Play" : "Pause");
    list.replaceChildren(...queue.map((q, i) => {
      const li = document.createElement("li");
      li.className = i === cur ? "cur" : "";
      const name = document.createElement("span");
      name.textContent = `${q.title || "(untitled)"} — ${q.artist || ""}`;
      const rm = document.createElement("button");
      rm.className = "rm"; rm.type = "button"; rm.textContent = "×"; rm.setAttribute("aria-label", "Remove");
      rm.onclick = (e) => { e.stopPropagation(); remove(i); };
      li.append(name, rm);
      li.onclick = () => play(i);
      return li;
    }));
    document.querySelectorAll(".tracks li.playing").forEach((li) => li.classList.remove("playing"));
    if (t) document.querySelectorAll(`.tracks [data-id="${CSS.escape(t.id)}"]`).forEach((el) => el.closest("li").classList.add("playing"));
  }

  function load(i, at = 0, autoplay = true) {
    if (i < 0 || i >= queue.length) return;
    cur = i;
    audio.src = "/stream/" + queue[i].id.split("/").map(encodeURIComponent).join("/");
    if (at) audio.addEventListener("loadedmetadata", () => { audio.currentTime = at; }, { once: true });
    if (autoplay) audio.play().catch(() => {});
    show(); save();
  }
  const play = (i) => load(i);
  function remove(i) {
    queue.splice(i, 1);
    if (i < cur) cur--;
    else if (i === cur) { if (cur < queue.length) load(cur, 0, !audio.paused); else { audio.removeAttribute("src"); cur = -1; } }
    show(); save();
  }

  $("p-play").onclick = () => {
    if (cur < 0 && queue.length) return load(0);
    audio.paused ? audio.play().catch(() => {}) : audio.pause();
  };
  $("p-next").onclick = () => load(cur + 1);
  $("p-prev").onclick = () => (audio.currentTime > 3 ? (audio.currentTime = 0) : load(Math.max(0, cur - 1)));
  $("p-qbtn").onclick = () => {
    list.hidden = !list.hidden;
    $("p-qbtn").setAttribute("aria-expanded", String(!list.hidden));
  };
  audio.addEventListener("ended", () => load(cur + 1));
  audio.addEventListener("play", show);
  audio.addEventListener("pause", () => { show(); save(); });
  audio.addEventListener("timeupdate", () => {
    const d = audio.duration || queue[cur]?.seconds || 0;
    $("p-pos").textContent = fmt(audio.currentTime);
    $("p-dur").textContent = fmt(d);
    if (!seeking && d) bar.value = Math.round((audio.currentTime / d) * 1000);
  });
  bar.addEventListener("input", () => { seeking = true; });
  bar.addEventListener("change", () => {
    const d = audio.duration || queue[cur]?.seconds || 0;
    if (d) audio.currentTime = (bar.value / 1000) * d;
    seeking = false;
  });
  setInterval(() => { if (!audio.paused) save(); }, 5000);

  // Buttons on pages: data-act inside an element carrying data-tracks (JSON).
  document.addEventListener("click", (e) => {
    const b = e.target.closest("[data-act]");
    if (!b) return;
    const box = b.closest("[data-tracks]");
    if (!box) return;
    const tracks = JSON.parse(box.dataset.tracks);
    const i = Number(b.dataset.i || 0);
    switch (b.dataset.act) {
      case "play-all": queue = tracks; load(0); break;
      case "play-from": queue = tracks; load(i); break;
      case "play-one": queue.splice(cur + 1, 0, tracks[i]); load(cur + 1); break;
      case "queue-all": queue.push(...tracks); if (cur < 0) load(0); else { show(); save(); } break;
      case "queue-one": queue.push(tracks[i]); if (cur < 0) load(queue.length - 1); else { show(); save(); } break;
    }
  });
  // Re-mark the playing track after htmx swaps in a new page.
  document.body.addEventListener("htmx:afterSettle", show);

  try {
    const s = JSON.parse(localStorage.getItem("khz.queue") || "null");
    if (s && Array.isArray(s.queue)) { queue = s.queue; if (s.cur >= 0) load(s.cur, s.t, false); }
  } catch (_) { /* a bad saved queue just starts empty */ }
  show();
})();
