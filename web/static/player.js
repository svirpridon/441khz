// The persistent player. Pages swap only #main, so this element and its queue survive
// navigation; the queue is also kept in localStorage so a reload doesn't lose it.
(() => {
  const $ = (id) => document.getElementById(id);
  const audio = $("p-audio"), bar = $("p-bar"), list = $("p-queue"), box = $("p-queue-box");
  let queue = [], cur = -1, seeking = false;
  // The track now loaded, and whether its "start" was reported (once per play, not per pause).
  let curTrack = null, started = false;
  // DJ mode: {req: {station} | {collection}, label, ctx}. The DJ keeps 10 songs queued
  // after the current one; anything that replaces the queue ends it.
  let dj = null;
  const svg = (d) => `<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path fill="currentColor" d="${d}"/></svg>`;
  const ICON_PLAY = svg("M7 4v16l13-8z"), ICON_PAUSE = svg("M6 4h4v16H6zM14 4h4v16h-4z");

  const fmt = (s) => {
    s = Math.max(0, Math.round(s || 0));
    const h = Math.floor(s / 3600), m = Math.floor(s / 60) % 60, ss = String(s % 60).padStart(2, "0");
    return h ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
  };
  const save = () => localStorage.setItem("khz.queue", JSON.stringify({ queue, cur, t: audio.currentTime || 0, started, dj }));

  // ---- The listening log: what happened to each track, sent to /api/events. Events wait
  // in localStorage until the server has them, so a dropped connection loses nothing;
  // each has its own id, so sending one twice is harmless.
  const LOG = "khz.events", who = document.body.dataset.user || "";
  const uuid = () => {
    const b = crypto.getRandomValues(new Uint8Array(16)); // works without HTTPS, unlike randomUUID
    b[6] = (b[6] & 15) | 64; b[8] = (b[8] & 63) | 128;
    const h = [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
    return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
  };
  const device = localStorage.getItem("khz.device") || (() => {
    const d = "web-" + uuid().slice(0, 8); localStorage.setItem("khz.device", d); return d;
  })();
  const pending = () => { try { return JSON.parse(localStorage.getItem(LOG) || "[]"); } catch (_) { return []; } };
  function report(kind, t, position) {
    if (!t) return;
    const d = t === curTrack && isFinite(audio.duration) ? audio.duration : t.seconds;
    const list = pending();
    list.push({ uuid: uuid(), who, kind, track: t.id, position: position == null ? null : Math.round(position * 10) / 10,
      duration: d || null, at: new Date().toISOString(), context: t.ctx || null, device });
    localStorage.setItem(LOG, JSON.stringify(list.slice(-5000)));
    flush();
  }
  // Only this account's events go up; someone else's wait for them to sign in here again.
  const mine = () => pending().filter((e) => (e.who || who) === who);
  let sending = false, retry = 0;
  async function flush() {
    if (sending || !who) return;
    const batch = mine().slice(0, 200);
    if (!batch.length) return;
    sending = true;
    try {
      const r = await fetch("/api/events", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(batch) });
      const j = r.ok ? await r.json() : null;
      if (!j || !j.ok) throw new Error(`HTTP ${r.status}`);
      const sent = new Set(batch.map((e) => e.uuid));
      localStorage.setItem(LOG, JSON.stringify(pending().filter((e) => !sent.has(e.uuid))));
      sending = false;
      if (mine().length) flush();
    } catch (_) {
      sending = false;
      clearTimeout(retry); retry = setTimeout(flush, 30000);
    }
  }
  addEventListener("online", flush);
  addEventListener("pagehide", () => {
    const b = mine().slice(0, 200);
    if (b.length && navigator.sendBeacon) navigator.sendBeacon("/api/events", new Blob([JSON.stringify(b)], { type: "application/json" }));
  });
  // Leaving the loaded track. Within its last 10 s it counts as played; otherwise ⏭ is a
  // skip, ⏮ (first 10 s) is "back", and choosing something else to play says nothing.
  function leave(how) {
    const t = curTrack;
    if (!t || !started) return;
    started = false;
    const pos = audio.currentTime || 0, d = isFinite(audio.duration) ? audio.duration : t.seconds || 0;
    if (how === "end" || (d && d - pos <= 10)) return report("complete", t, how === "end" ? d : pos);
    if (how === "next") report("skip", t, pos);
    else if (how === "back") report("back", t, pos);
  }

  let pageTitle = document.title, songTitle = ""; // the page's own title, for when nothing plays
  function show() {
    const t = queue[cur];
    $("p-title").textContent = t ? t.title || "(untitled)" : "Nothing playing";
    $("p-sub").textContent = t ? [t.artist, t.album].filter(Boolean).join(" · ") : "";
    const img = $("p-cover");
    if (t && t.cover) { img.src = t.cover; img.hidden = false; } else { img.hidden = true; }
    const title = t && `${t.title} · 441khz`;
    if (document.title !== songTitle) pageTitle = document.title;
    songTitle = title || "";
    const want = title || pageTitle;
    if (document.title !== want) document.title = want; // setting it flags a background tab
    document.body.classList.toggle("no-player", !queue.length); // nothing to play: no bar
    $("p-dj").hidden = !dj;
    $("p-dj-name").textContent = dj ? dj.label : "";
    $("p-play").innerHTML = audio.paused ? ICON_PLAY : ICON_PAUSE;
    $("p-play").setAttribute("aria-label", audio.paused ? "Play" : "Pause");
    list.replaceChildren(...queue.map((q, i) => {
      const li = document.createElement("li");
      li.className = (i === cur ? "cur" : "") + (q.dj && i > cur ? " dj" : "");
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

  // ---- 👍/👎. A rating belongs to the recording, so every box showing the same subject
  // (the player bar, album rows) is repainted together.
  // Ratings have a level: general, or the collection or station now playing ("👍 in
  // Evening"). With none of its own at that level, the box shows what it inherits, dimmed.
  const rateBar = $("p-rate"), rateBox = rateBar.querySelector(".rate"), rateAt = $("p-rate-at");
  function paintRate(box, value, inherited = 0) {
    box.dataset.value = String(value);
    const shown = value || inherited;
    box.classList.toggle("inherited", !value && !!inherited);
    box.querySelectorAll("[data-rate]").forEach((b) => b.setAttribute("aria-pressed", String(Number(b.dataset.rate) === shown)));
  }
  const repaint = (subject, scope, value) => document.querySelectorAll(".rate").forEach((b) => {
    if (b.dataset.subject === subject && (b.dataset.scope || "") === scope) paintRate(b, value);
  });
  const enc = (id) => id.split("/").map(encodeURIComponent).join("/");
  async function showRating(t) {
    rateBar.hidden = !t;
    rateBox.dataset.subject = "";
    rateBox.dataset.scope = (t && t.scope) || "";
    rateAt.textContent = "";
    paintRate(rateBox, 0);
    if (!t) return;
    rateBox.dataset.track = t.id;
    try {
      const r = await fetch("/api/rating/" + enc(t.id) + "?scope=" + encodeURIComponent(rateBox.dataset.scope));
      if (!r.ok || rateBox.dataset.track !== t.id) return; // a missing track, or moved on already
      const j = await r.json();
      rateBox.dataset.subject = j.subject;
      rateBox.dataset.scope = j.scope;
      rateAt.textContent = j.label ? `in ${j.label}` : "";
      paintRate(rateBox, j.value, j.inherited);
    } catch (_) { /* offline: the buttons still work when it's back */ }
  }
  document.addEventListener("click", async (e) => {
    const b = e.target.closest("[data-rate]");
    const box = b && b.closest(".rate");
    if (!box || !box.dataset.track) return;
    const want = Number(b.dataset.rate);
    const value = Number(box.dataset.value) === want ? 0 : want;
    const scope = box.dataset.scope || "";
    try {
      const r = await ask("/api/rating/" + enc(box.dataset.track), {
        method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify({ value, scope }) });
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      const j = await r.json();
      if (box === rateBox) { box.dataset.subject = j.subject; paintRate(box, j.value, j.inherited); }
      repaint(j.subject, j.scope, j.value);
      // A general rating changes what the player bar inherits.
      if (box !== rateBox && rateBox.dataset.subject === j.subject && rateBox.dataset.scope !== j.scope) showRating(curTrack);
      // 👎 on the DJ: it won't play here again, so don't make you sit through it now.
      if (box === rateBox && dj && j.value === -1 && curTrack && curTrack.dj) next();
    } catch (e) { why(e, "Couldn't save that rating; try again."); }
  });

  function load(i, at = 0, autoplay = true, how = "other") {
    if (i < 0 || i >= queue.length) return;
    leave(how);
    cur = i; curTrack = queue[i]; started = false;
    showRating(curTrack);
    audio.src = "/stream/" + queue[i].id.split("/").map(encodeURIComponent).join("/");
    if (at) audio.addEventListener("loadedmetadata", () => { audio.currentTime = at; }, { once: true });
    if (autoplay) audio.play().catch(() => {});
    show(); save();
    if (dj) topUp();
  }
  const play = (i) => load(i);

  // ---- The DJ. It asks the server for songs, telling it what's already queued so the
  // repeat rules see those too. Played songs beyond the last 20 drop off the front.
  let filling = null;
  async function djFetch(n) {
    const upcoming = queue.slice(Math.max(cur, 0)).map((q) => q.id);
    const r = await (queue.length ? fetch : ask)("/api/dj", { method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ ...dj.req, n, upcoming }) });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    const j = await r.json();
    return { label: j.label, items: j.items.map((t) => ({ ...t, ctx: dj.ctx, dj: true })) };
  }
  function topUp() {
    if (!dj) return Promise.resolve();
    if (filling) return filling;
    if (cur > 20) { queue.splice(0, cur - 20); cur = 20; show(); save(); }
    const ahead = queue.length - cur - 1;
    if (ahead >= 10) return Promise.resolve();
    const want = dj;
    filling = djFetch(10 - ahead)
      .then(({ items }) => { if (dj === want) { queue.push(...items); show(); save(); } })
      .catch(() => { /* offline: try again on the next song */ })
      .finally(() => { filling = null; });
    return filling;
  }
  async function startDj(req, ctx) {
    const was = dj;
    dj = { req, label: "", ctx };
    const prevQueue = queue, prevCur = cur;
    queue = []; cur = -1;
    try {
      const { label, items } = await djFetch(11);
      if (!items.length) throw new Error("empty");
      dj.label = label;
      queue = items;
      load(0);
    } catch (e) {
      dj = was; queue = prevQueue; cur = prevCur;
      why(e, e.message === "empty" ? "Nothing to play: the station's collections are empty." : "Couldn't start the DJ.");
    }
  }
  // Stop the DJ: what it had lined up goes; what's playing and anything you queued stays.
  function stopDj() {
    if (!dj) return;
    dj = null;
    queue = queue.filter((q, i) => i <= cur || !q.dj);
    show(); save();
  }
  $("p-dj-stop").onclick = stopDj;
  // Removing the src alone doesn't stop a browser that already buffered audio.
  function stop() {
    leave("other");
    curTrack = null;
    showRating(null);
    audio.pause();
    audio.removeAttribute("src");
    audio.load();
    cur = -1;
  }
  function remove(i) {
    if (i === cur) leave("other");
    queue.splice(i, 1);
    if (i < cur) cur--;
    else if (i === cur) { if (cur < queue.length) load(cur, 0, !audio.paused); else stop(); }
    show(); save();
  }

  $("p-play").onclick = () => {
    if (cur < 0 && queue.length) return load(0);
    audio.paused ? audio.play().catch(() => {}) : audio.pause();
  };
  const next = () => load(cur + 1, 0, true, "next");
  // ⏮ after the first 10 s restarts the song (kept: a restart near the end reads as
  // "again!"); in the first 10 s it goes back to the previous song, which gets a "return".
  function prev() {
    const pos = audio.currentTime || 0;
    if (pos > 10 || cur <= 0) {
      if (started && pos > 10) report("restart", curTrack, pos);
      audio.currentTime = 0;
      return;
    }
    load(cur - 1, 0, true, "back");
    report("return", curTrack, 0);
  }
  $("p-next").onclick = next;
  $("p-prev").onclick = prev;
  $("p-qbtn").onclick = () => {
    box.hidden = !box.hidden;
    $("p-qbtn").setAttribute("aria-expanded", String(!box.hidden));
  };
  // ✕ stops, empties the queue and so closes the bar; playing something brings it back.
  const clear = () => { dj = null; queue = []; stop(); box.hidden = true; $("p-qbtn").setAttribute("aria-expanded", "false"); show(); save(); };
  $("p-qclear").onclick = clear;
  $("p-close").onclick = clear;
  $("p-qsave").onclick = () => savePlaylist(queue.map((q) => q.id));

  function toast(text, bad) {
    let t = document.getElementById("toast");
    if (!t) { t = document.createElement("div"); t.id = "toast"; t.setAttribute("role", "status"); document.body.append(t); }
    t.textContent = text; t.className = bad ? "bad show" : "show";
    clearTimeout(toast.timer); toast.timer = setTimeout(() => { t.className = ""; }, 4000);
  }
  window.khzToast = toast;

  // ---- When the server doesn't answer. Anything you press says so, at once if it's down,
  // after a few seconds if it's just silent (that isn't cancelled: it may still finish).
  // Background refreshes stay quiet.
  const NO_ANSWER = "The server didn't respond. Try again in a moment.", SLOW = 5000;
  const slowly = () => setTimeout(() => toast("Still waiting for the server…", true), SLOW);
  async function ask(url, opts) {
    const t = slowly();
    try { return await fetch(url, opts); } catch (_) { throw new Error(NO_ANSWER); } finally { clearTimeout(t); }
  }
  const why = (e, text) => toast(e.message === NO_ANSWER ? NO_ANSWER : text, true);
  const waiting = new WeakMap(); // request → its timer
  const refresh = (c) => c?.verb === "get" && !!c.elt?.getAttribute?.("hx-trigger")?.startsWith("every");
  document.addEventListener("htmx:beforeSend", (e) => {
    if (!refresh(e.detail.requestConfig)) waiting.set(e.detail.xhr, slowly());
  });
  document.addEventListener("htmx:afterRequest", (e) => clearTimeout(waiting.get(e.detail.xhr)));
  document.addEventListener("htmx:sendError", (e) => { if (!refresh(e.detail.requestConfig)) toast(NO_ANSWER, true); });
  document.addEventListener("htmx:responseError", (e) => {
    if (refresh(e.detail.requestConfig)) return;
    const { status, responseText } = e.detail.xhr;
    const text = (responseText || "").trim();
    // Our own errors are a line of text; anything longer is a page from something between.
    toast(text && text.length < 200 && !text.startsWith("<") ? text : `The server had a problem (HTTP ${status}).`, true);
  });

  async function savePlaylist(ids) {
    if (!ids.length) return toast("Nothing to save.", true);
    let mine = [];
    try { mine = await (await fetch("/api/playlists")).json(); } catch (_) { /* offer a new name only */ }
    const hint = mine.length ? `\nYours: ${mine.join(", ")} (an existing name adds to it)` : "";
    const name = prompt(`Playlist name${hint}`, localStorage.getItem("khz.lastPlaylist") || "");
    if (!name) return;
    localStorage.setItem("khz.lastPlaylist", name);
    let r;
    try {
      r = await ask("/api/playlists", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ name, ids }) });
    } catch (e) { return why(e); }
    const j = await r.json().catch(() => ({ message: `HTTP ${r.status}` }));
    toast(j.message, !r.ok);
  }
  audio.addEventListener("ended", async () => {
    leave("end");
    if (dj && cur + 1 >= queue.length) await topUp();
    load(cur + 1);
  });
  audio.addEventListener("play", show);
  audio.addEventListener("error", () => {
    if (!curTrack || !audio.hasAttribute("src")) return;
    toast(`Couldn't load “${curTrack.title || "(untitled)"}” from the server.`, true);
    show();
  });
  audio.addEventListener("playing", () => {
    if (!started && curTrack) { started = true; report("start", curTrack, audio.currentTime); save(); }
  });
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
    const from = audio.currentTime || 0, to = (bar.value / 1000) * d;
    // Dragging back to the very start counts as a restart, like ⏮.
    if (d && started && from > 10 && to < 3) report("restart", curTrack, from);
    if (d) audio.currentTime = to;
    seeking = false;
  });
  setInterval(() => { if (!audio.paused) save(); }, 5000);

  // Buttons on pages: data-act inside an element carrying data-tracks (JSON).
  document.addEventListener("click", async (e) => {
    const b = e.target.closest("[data-act]");
    if (!b) return;
    if (b.dataset.act === "dj") {
      const req = b.dataset.station ? { station: Number(b.dataset.station) } : { collection: Number(b.dataset.collection) };
      return startDj(req, b.dataset.station ? `/stations/${b.dataset.station}` : `/collection/${b.dataset.collection}`);
    }
    if (b.dataset.act === "play-url") {
      const src = b.closest("[data-tracks-url]");
      const ctx = location.pathname + location.search, scope = src.dataset.scope || "";
      let tracks;
      try {
        const r = await ask(src.dataset.tracksUrl + (b.dataset.shuffle ? "?shuffle=1" : ""));
        if (!r.ok) throw new Error(`HTTP ${r.status}`);
        tracks = (await r.json()).map((t) => ({ ...t, ctx, scope }));
      } catch (e) { return why(e, "Couldn't get its songs; try again."); }
      if (!tracks.length) return toast("Nothing to play.", true);
      dj = null; queue = tracks; load(0);
      if (tracks.length >= 5000) toast("Queued the first 5,000 tracks.");
      return;
    }
    const box = b.closest("[data-tracks]");
    if (!box) return;
    const ctx = location.pathname + location.search;
    const tracks = JSON.parse(box.dataset.tracks).map((t) => ({ ...t, ctx }));
    if (b.dataset.act === "save-playlist") return savePlaylist(tracks.map((t) => t.id));
    const i = Number(b.dataset.i || 0);
    // While the DJ plays, what you queue goes ahead of its picks.
    const slot = () => {
      if (!dj) return queue.length;
      const k = queue.findIndex((q, j) => j > cur && q.dj);
      return k < 0 ? queue.length : k;
    };
    const add = (items) => { const at = slot(); queue.splice(at, 0, ...items); return at; };
    switch (b.dataset.act) {
      case "play-all": dj = null; queue = tracks; load(0); break;
      case "play-from": dj = null; queue = tracks; load(i); break;
      case "play-one": queue.splice(cur + 1, 0, tracks[i]); load(cur + 1); break;
      case "queue-all": { const at = add(tracks); if (cur < 0) load(at); else { show(); save(); } break; }
      case "queue-one": { const at = add([tracks[i]]); if (cur < 0) load(at); else { show(); save(); } break; }
    }
  });
  // ---- The ▾ beside a Play button: this browser, or one of the Sonos groups.
  let whereMenu = null; // {el, btn}
  function closeWhere(refocus) {
    if (!whereMenu) return;
    const { el, btn } = whereMenu;
    whereMenu = null;
    el.remove();
    btn.setAttribute("aria-expanded", "false");
    if (refocus) btn.focus();
  }
  // What a Play button plays, as /api/speakers/<group>/play takes it.
  async function forSpeakers(act, title) {
    const d = act.dataset;
    if (d.act === "dj") return d.station ? { station: Number(d.station) } : { collection: Number(d.collection) };
    let tracks;
    if (d.act === "play-url") {
      const r = await ask(act.closest("[data-tracks-url]").dataset.tracksUrl + (d.shuffle ? "?shuffle=1" : ""));
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      tracks = await r.json();
    } else tracks = JSON.parse(act.closest("[data-tracks]").dataset.tracks);
    return { ids: tracks.map((t) => t.id), title, context: location.pathname + location.search };
  }
  async function playOn(group, act, title) {
    toast(`Starting ${title} in ${group.name}…`);
    try {
      const body = await forSpeakers(act, title);
      const r = await ask(`/api/speakers/${encodeURIComponent(group.id)}/play`, {
        method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
      const j = await r.json().catch(() => ({ message: `HTTP ${r.status}` }));
      toast(j.message, !r.ok);
      if (r.ok && !audio.paused) audio.pause(); // the music moved to the speakers
    } catch (e) { why(e, `Couldn't start it in ${group.name}; try again.`); }
  }
  // Pictures for the menu: this browser's logo, going by its user agent, and each
  // speaker's own; drawn ones (a computer or phone, a speaker) where there's none.
  const drawn = (shapes) => {
    const t = document.createElement("template");
    t.innerHTML = `<svg class="pic" viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round">${shapes}</svg>`;
    return t.content.firstChild;
  };
  const picture = (src, other) => {
    const img = document.createElement("img");
    img.className = "pic"; img.alt = "";
    img.onerror = () => img.replaceWith(other());
    img.src = src;
    return img;
  };
  // In this order: most of them also claim to be Chrome, and Chrome to be Safari.
  const BROWSERS = [["firefox", /Firefox|FxiOS/], ["edge", /Edg(e|A|iOS)?\//], ["opera", /OPR|OPT|Opera/],
    ["samsung-internet", /SamsungBrowser/], ["vivaldi", /Vivaldi/], ["chrome", /Chrome|CriOS/], ["safari", /Version\/.*Safari/]];
  function browserIcon() {
    // Brave's user agent is Chrome's, but it says so here.
    const name = navigator.brave ? "brave" : BROWSERS.find(([, is]) => is.test(navigator.userAgent))?.[0];
    return name ? picture(`/static/browser-${name}.svg`, deviceIcon) : deviceIcon();
  }
  const deviceIcon = () => drawn(matchMedia("(hover: none)").matches
    ? '<rect x="6.5" y="2.5" width="11" height="19" rx="2.5"/><path d="M11 18.5h2"/>'
    : '<rect x="2.5" y="4" width="19" height="13" rx="2"/><path d="M12 17v3.5M8 20.5h8"/>');
  const speakerIcon = (uuid) => picture(`/speakers/icon/${encodeURIComponent(uuid)}`, () => drawn('<rect x="6" y="2.5" width="12" height="19" rx="3"/><circle cx="12" cy="14" r="3.2"/><circle cx="12" cy="7" r=".6"/>'));
  async function openWhere(btn) {
    const acts = [...btn.closest(".split").querySelectorAll("[data-act]")];
    const title = btn.dataset.title;
    let act = acts[0];
    const el = document.createElement("div");
    el.className = "where-menu"; el.setAttribute("role", "menu"); el.setAttribute("aria-label", `Play ${title} on`);
    const entry = (role, text, sub, run, pic) => {
      const b = document.createElement("button");
      b.type = "button"; b.setAttribute("role", role);
      const words = document.createElement("span");
      words.append(text);
      if (sub) { const s = document.createElement("span"); s.className = "sub"; s.textContent = sub; words.append(s); }
      if (pic) b.append(pic);
      b.append(words);
      b.onclick = run;
      return b;
    };
    if (acts.length > 1) {
      const row = document.createElement("div");
      row.className = "where-modes"; row.setAttribute("role", "group"); row.setAttribute("aria-label", "How");
      const modes = acts.map((a) => entry("menuitemradio", a.dataset.mode, "", () => {
        act = a;
        modes.forEach((m, i) => m.setAttribute("aria-checked", String(acts[i] === a)));
      }));
      modes.forEach((m, i) => m.setAttribute("aria-checked", String(i === 0)));
      row.append(...modes);
      el.append(row);
    }
    const here = entry("menuitem", "This browser", "", () => { closeWhere(true); act.click(); }, browserIcon());
    const note = document.createElement("p");
    note.className = "hint"; note.textContent = "Looking for speakers…";
    el.append(here, note);
    document.body.append(el);
    whereMenu = { el, btn };
    btn.setAttribute("aria-expanded", "true");
    const place = () => {
      const r = btn.getBoundingClientRect(), m = el.getBoundingClientRect();
      const floor = innerHeight - $("player").offsetHeight - 8;
      el.style.left = `${Math.max(8, Math.min(r.right - m.width, innerWidth - m.width - 8))}px`;
      el.style.top = `${Math.max(8, r.bottom + 4 + m.height > floor ? Math.min(r.top - m.height - 4, floor - m.height) : r.bottom + 4)}px`;
    };
    place();
    here.focus();
    let j;
    try {
      const r = await fetch("/api/speakers");
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      j = await r.json();
    } catch (_) { j = { groups: [], problem: "Couldn't get the list of speakers from the server." }; }
    if (whereMenu?.el !== el) return; // closed meanwhile
    if (j.problem || !j.groups.length) note.textContent = j.problem || "No Sonos speakers found.";
    else {
      note.remove();
      el.append(...j.groups.map((g) => entry("menuitem", g.name, g.playing === null ? "" : `playing${g.playing ? " " + g.playing : ""}`,
        () => { closeWhere(true); playOn(g, act, title); }, speakerIcon(g.id))));
    }
    place();
  }
  document.addEventListener("click", (e) => {
    const btn = e.target.closest("[data-where]");
    const same = btn && whereMenu?.btn === btn;
    if (!e.target.closest(".where-menu")) closeWhere(false);
    if (btn && !same) openWhere(btn);
  });
  document.addEventListener("keydown", (e) => {
    if (!whereMenu) return;
    if (e.key === "Escape") { e.stopPropagation(); return closeWhere(true); }
    if (e.key === "Tab") return closeWhere(true);
    const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[e.key];
    if (!step) return;
    e.preventDefault();
    const all = [...whereMenu.el.querySelectorAll("button")];
    all[(all.indexOf(document.activeElement) + step + all.length) % all.length].focus();
  });
  addEventListener("scroll", () => closeWhere(false), { passive: true });
  addEventListener("resize", () => closeWhere(false));
  document.body.addEventListener("htmx:beforeSwap", (e) => { if (e.detail.target.contains(whereMenu?.btn)) closeWhere(false); });

  // Select mode on album grids and track lists (the form #pick): tick items, then add
  // them to a collection. In: the Select button, or a long press on an item (as on a
  // phone). While selecting, a click anywhere on an item ticks it instead of opening or
  // playing it. Out: Done, Escape, or unticking the last one; ticks clear on the way out.
  const pickForm = () => document.getElementById("pick");
  const itemOf = (el) => el.closest(".pickform li:has(> input.pick)");
  function setSelecting(on) {
    const form = pickForm();
    if (!form) return;
    form.classList.toggle("selecting", on);
    document.querySelectorAll("[data-select-toggle]").forEach((t) => {
      t.setAttribute("aria-pressed", String(on));
      t.textContent = on ? "Done" : "Select";
    });
    if (!on) form.querySelectorAll("input.pick:checked").forEach((c) => { c.checked = false; });
    countPicked();
  }
  function tick(li, value) {
    const cb = li.querySelector(":scope > input.pick");
    cb.checked = value ?? !cb.checked;
    countPicked();
    if (!pickForm().querySelector("input.pick:checked")) setSelecting(false);
  }
  let press = null; // a long press under way: {li, x, y, timer}
  let swallowClick = false;
  document.addEventListener("pointerdown", (e) => {
    const li = itemOf(e.target);
    if (!li || e.button > 0 || pickForm()?.classList.contains("selecting")) return;
    if (e.target.closest("input, select, .rate, .cut, button.add, .st-btn")) return;
    press = { li, x: e.clientX, y: e.clientY, timer: setTimeout(() => {
      setSelecting(true);
      tick(li, true);
      swallowClick = true;
      navigator.vibrate?.(10);
      press = null;
    }, 500) };
  });
  const cancelPress = () => { if (press) { clearTimeout(press.timer); press = null; } };
  document.addEventListener("pointermove", (e) => {
    if (press && Math.hypot(e.clientX - press.x, e.clientY - press.y) > 10) cancelPress();
  });
  // The press became a drag (station.js): undo what the hold started.
  document.addEventListener("khz:drag", () => {
    cancelPress();
    swallowClick = false;
    if (pickForm()?.classList.contains("selecting")) setSelecting(false);
  });
  document.addEventListener("pointerup", cancelPress);
  document.addEventListener("pointercancel", cancelPress);
  document.addEventListener("scroll", cancelPress, { passive: true });
  // No browser menu (or image callout) over an item while pressing it.
  document.addEventListener("contextmenu", (e) => { if (itemOf(e.target)) e.preventDefault(); });
  document.addEventListener("click", (e) => {
    if (swallowClick) {
      // The click that ends a long press doesn't open the album or play the track.
      swallowClick = false;
      if (itemOf(e.target)) { e.preventDefault(); e.stopImmediatePropagation(); return; }
    }
    const toggle = e.target.closest("[data-select-toggle]");
    const form = pickForm();
    if (toggle && form) return setSelecting(!form.classList.contains("selecting"));
    if (e.target.closest("[data-select-all]") && form) {
      const boxes = [...form.querySelectorAll("input.pick")];
      const all = boxes.every((c) => c.checked);
      boxes.forEach((c) => { c.checked = !all; });
      countPicked();
      if (all) setSelecting(false);
      return;
    }
    const li = form?.classList.contains("selecting") && itemOf(e.target);
    if (li && !e.target.matches("input.pick")) {
      e.preventDefault();
      e.stopImmediatePropagation();
      tick(li);
    }
  }, true);
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && pickForm()?.classList.contains("selecting")) setSelecting(false);
  });
  function countPicked() {
    const form = pickForm();
    const n = form ? form.querySelectorAll("input.pick:checked").length : 0;
    document.querySelectorAll("[data-picked]").forEach((el) => { el.textContent = String(n); });
  }
  document.addEventListener("change", (e) => {
    if (e.target.matches("input.pick")) {
      countPicked();
      if (!pickForm()?.querySelector("input.pick:checked")) setSelecting(false);
    }
    if (e.target.matches("select[data-new-toggle]")) {
      const nn = e.target.form.querySelector(".newname");
      nn.hidden = e.target.value !== "new";
      if (!nn.hidden) nn.focus();
    }
  });

  // Header menus (gear, person): one open at a time; a click elsewhere or on one of
  // their links closes them (htmx swaps only <main>, so they'd stay open otherwise).
  document.addEventListener("click", (e) => {
    const inside = e.target.closest("details.menu");
    document.querySelectorAll("details.menu[open]").forEach((m) => {
      if (m !== inside || e.target.closest(".menu-list a")) m.open = false;
    });
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") document.querySelectorAll("details.menu[open]").forEach((m) => { m.open = false; });
  });

  // The toolbar over album lists: the view menu goes to that page, the sort menu
  // re-sorts; both boosted, so the player keeps playing.
  document.addEventListener("change", (e) => {
    const form = e.target.closest("form[data-toolbar]");
    if (!form) return;
    if (e.target.matches("select[data-view]")) {
      // As a boosted link: htmx fixed the form's own address when the page loaded, so
      // submitting the form always went back to Albums.
      const a = document.createElement("a");
      a.href = e.target.value;
      a.hidden = true;
      form.append(a);
      htmx.process(a);
      a.click();
    } else if (e.target.matches("select[name=sort]")) {
      form.requestSubmit();
    }
  });
  // Dialogs (New collection, New station): a button with data-dialog opens one,
  // data-close (or Escape, or a click outside it) closes it.
  document.addEventListener("click", (e) => {
    const open = e.target.closest("[data-dialog]");
    if (open) {
      const d = document.getElementById(open.dataset.dialog);
      d?.showModal();
      d?.querySelector("input:not([type=hidden]), select")?.focus();
      return;
    }
    if (e.target.closest("[data-close]")) return e.target.closest("dialog")?.close();
    if (e.target.matches("dialog.dlg")) e.target.close(); // the backdrop
  });

  // For pages that drive the player from the keyboard (the guided builder).
  window.khzPlayer = {
    toggle: () => $("p-play").click(),
    next,
    prev,
    currentId: () => (queue[cur] ? queue[cur].id : null),
  };

  // Times on pages (History) in the browser's own time zone.
  function localTimes() {
    document.querySelectorAll("time[data-local]").forEach((el) => {
      const d = new Date(el.dateTime);
      if (!isNaN(d)) el.textContent = d.toLocaleString([], { dateStyle: "medium", timeStyle: "short" });
      el.removeAttribute("data-local");
    });
  }
  // The header stays put while pages swap in (only <main> changes): mark the tab,
  // menu item and menu of the page now showing.
  function markSection() {
    const sec = $("section")?.dataset.is || "";
    document.querySelectorAll("header [data-section]").forEach((a) => {
      if (a.dataset.section === sec) a.setAttribute("aria-current", "page");
      else a.removeAttribute("aria-current");
    });
    document.querySelectorAll("header [data-sections]").forEach((m) => {
      if (sec && m.dataset.sections.split(" ").includes(sec)) m.setAttribute("aria-current", "page");
      else m.removeAttribute("aria-current");
    });
  }
  // The header's search box looks through what the page is about: its [data-search] (the
  // page then follows as you type), or else its section's list, or the catalog, on Enter.
  const searchForm = $("search"), searchBox = searchForm.elements.q;
  const LISTS = { stations: "/stations", collections: "/collections", playlists: "/playlists" };
  const noKeys = matchMedia("(hover: none)").matches;
  let searchAt = {}, searchTimer;
  function syncSearch(moved) {
    const here = $("main")?.querySelector("[data-search]"), sec = $("section")?.dataset.is;
    const was = searchAt.to;
    searchAt = here ? { to: here.dataset.search, what: here.dataset.what, q: here.dataset.q, live: true }
      : LISTS[sec] ? { to: LISTS[sec], what: sec, q: "" } : { to: "/catalog", what: "the catalog", q: "" };
    searchBox.placeholder = (noKeys ? "Search " : "[/] to search ") + searchAt.what;
    searchBox.setAttribute("aria-label", `Search ${searchAt.what}`);
    // Not under someone's typing: what they've typed since is newer than this page.
    if (moved || was !== searchAt.to || document.activeElement !== searchBox) searchBox.value = searchAt.q;
  }
  function search() {
    clearTimeout(searchTimer);
    const q = searchBox.value.trim(), here = location.pathname === searchAt.to;
    if (!q && !here) return;
    searchForm.removeAttribute(here ? "hx-push-url" : "hx-replace-url");
    searchForm.setAttribute(here ? "hx-replace-url" : "hx-push-url", "true");
    htmx.ajax("GET", searchAt.to + (q ? "?q=" + encodeURIComponent(q) : ""),
      { source: searchForm, target: "#main", select: "#main", swap: "outerHTML show:window:top" });
  }
  searchForm.addEventListener("submit", (e) => { e.preventDefault(); search(); });
  searchBox.addEventListener("input", () => {
    clearTimeout(searchTimer);
    if (searchAt.live) searchTimer = setTimeout(search, 200);
  });
  document.addEventListener("keydown", (e) => {
    if (e.key !== "/" || e.ctrlKey || e.metaKey || e.altKey || e.defaultPrevented) return;
    if (e.target.closest("input:not([type=checkbox], [type=radio], [type=range]), textarea, select, [contenteditable]") || document.querySelector("dialog[open]")) return;
    e.preventDefault();
    searchBox.focus();
    searchBox.select();
  });
  document.body.addEventListener("htmx:beforeRequest", (e) => { if (e.detail.elt !== searchForm) clearTimeout(searchTimer); });
  document.body.addEventListener("htmx:afterSettle", () => syncSearch(false));
  document.body.addEventListener("htmx:historyRestore", () => { markSection(); syncSearch(true); });
  syncSearch(true);
  // The gear's dot: taken from each page as it loads.
  let newGear = null;
  document.body.addEventListener("htmx:beforeSwap", (e) => {
    const html = e.detail.target.id === "main" && e.detail.serverResponse;
    const at = html ? html.indexOf('<a id="gear"') : -1;
    if (at >= 0) newGear = html.slice(at, html.indexOf("</a>", at) + 4);
  });
  document.body.addEventListener("htmx:afterSettle", () => {
    const gear = $("gear");
    if (!newGear || !gear) return;
    const t = document.createElement("template");
    t.innerHTML = newGear;
    newGear = null;
    gear.replaceChildren(...t.content.firstElementChild.childNodes);
  });
  document.body.addEventListener("htmx:afterSettle", markSection);
  // Re-mark the playing track after htmx swaps in a new page.
  document.body.addEventListener("htmx:afterSettle", () => { show(); localTimes(); });
  localTimes();

  try {
    const s = JSON.parse(localStorage.getItem("khz.queue") || "null");
    if (s && Array.isArray(s.queue)) { queue = s.queue; dj = s.dj || null; if (s.cur >= 0) { load(s.cur, s.t, false); started = !!s.started; } }
  } catch (_) { /* a bad saved queue just starts empty */ }
  show();
  flush();
})();
