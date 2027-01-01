// Sonos page: drag a speaker onto another speaker's group to group them. Pointer
// events, so it works with a mouse (drag at once) and on touch screens (hold briefly,
// then drag; a quick swipe still scrolls). The page's "Add a speaker" form does the
// same without dragging.
(() => {
  let drag = null; // {el, uuid, from, x0, y0, ghost, over, armed, timer, id}

  const groupAt = (x, y) => {
    const el = document.elementFromPoint(x, y);
    return el && el.closest(".spk-group");
  };
  const end = () => {
    if (!drag) return;
    clearTimeout(drag.timer);
    drag.ghost?.remove();
    drag.over?.classList.remove("spk-drop");
    drag.el.classList.remove("spk-lifted");
    document.body.classList.remove("spk-dragging");
    drag = null;
  };
  const start = () => {
    drag.armed = true;
    const r = drag.el.getBoundingClientRect();
    const g = drag.el.cloneNode(true);
    g.querySelector("form")?.remove();
    g.classList.add("spk-ghost");
    g.style.width = `${r.width}px`;
    g.style.left = `${r.left}px`;
    g.style.top = `${r.top}px`;
    document.body.appendChild(g);
    drag.ghost = g;
    drag.dx = drag.x0 - r.left;
    drag.dy = drag.y0 - r.top;
    drag.el.classList.add("spk-lifted");
    document.body.classList.add("spk-dragging");
    navigator.vibrate?.(10);
  };

  document.addEventListener("pointerdown", (e) => {
    const el = e.target.closest(".spk");
    if (!el || e.button > 0 || e.target.closest("form, button")) return;
    drag = { el, uuid: el.dataset.speaker, from: el.closest(".spk-group"), x0: e.clientX, y0: e.clientY, id: e.pointerId, armed: false, touch: e.pointerType !== "mouse" };
    // Touch: hold to lift, so a swipe still scrolls the page.
    if (drag.touch) drag.timer = setTimeout(() => drag && start(), 280);
  });

  document.addEventListener("pointermove", (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const moved = Math.hypot(e.clientX - drag.x0, e.clientY - drag.y0);
    if (!drag.armed) {
      if (drag.touch) { if (moved > 10) end(); return; } // a swipe: let it scroll
      if (moved < 6) return;
      start();
    }
    drag.ghost.style.left = `${e.clientX - drag.dx}px`;
    drag.ghost.style.top = `${e.clientY - drag.dy}px`;
    const over = groupAt(e.clientX, e.clientY);
    const target = over && over !== drag.from ? over : null;
    if (target !== drag.over) {
      drag.over?.classList.remove("spk-drop");
      target?.classList.add("spk-drop");
      drag.over = target;
    }
  });

  // While lifted on a touch screen, the finger moves the speaker, not the page.
  document.addEventListener("touchmove", (e) => { if (drag?.armed) e.preventDefault(); }, { passive: false });

  document.addEventListener("pointerup", (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const { armed, over, uuid } = drag;
    end();
    if (!armed) return;
    // A drag isn't a click: don't open the group it started on.
    const swallow = (c) => { c.preventDefault(); c.stopPropagation(); };
    document.addEventListener("click", swallow, { capture: true, once: true });
    setTimeout(() => document.removeEventListener("click", swallow, { capture: true }), 50);
    if (!over) return;
    const to = over.dataset.group;
    htmx.ajax("POST", `/speakers/${encodeURIComponent(to)}`, {
      values: { action: "add", speaker: uuid, g: to },
      target: "#speakers", select: "#speakers", swap: "outerHTML",
    });
  });
  // A click anywhere on a group (its speakers' names and icons included) opens it; the
  // link underneath is for the keyboard.
  document.addEventListener("click", (e) => {
    const g = e.target.closest(".spk-group");
    if (!g || e.defaultPrevented || e.target.closest("a, form, button")) return;
    g.querySelector(".spk-open")?.click();
  });
  document.addEventListener("pointercancel", end);
  document.addEventListener("keydown", (e) => { if (e.key === "Escape") end(); });
  // Touch-and-hold would otherwise open the browser's menu over the speaker.
  document.addEventListener("contextmenu", (e) => { if (e.target.closest(".spk")) e.preventDefault(); });
})();

// When the speaker list changes (a speaker taken out, added, or moved by someone else),
// each speaker glides from where it was to its new place instead of jumping; a group
// box that's new fades in around it.
(() => {
  const still = matchMedia("(prefers-reduced-motion: reduce)");
  let before = null; // {speakers: Map uuid → rect, groups: Set group}
  document.addEventListener("htmx:beforeSwap", (e) => {
    const old = document.getElementById("speakers");
    if (!old || still.matches || !old.contains(e.detail.target) && e.detail.target !== old) return;
    before = { speakers: new Map(), groups: new Set() };
    old.querySelectorAll(".spk[data-speaker]").forEach((el) => before.speakers.set(el.dataset.speaker, el.getBoundingClientRect()));
    old.querySelectorAll(".spk-group[data-group]").forEach((el) => before.groups.add(el.dataset.group));
  });
  document.addEventListener("htmx:afterSwap", () => {
    const now = document.getElementById("speakers");
    const was = before;
    before = null;
    if (!now || !was) return;
    now.querySelectorAll(".spk-group[data-group]").forEach((g) => {
      if (!was.groups.has(g.dataset.group)) g.animate([{ opacity: 0 }, { opacity: 1 }], { duration: 300, easing: "ease-out" });
    });
    now.querySelectorAll(".spk[data-speaker]").forEach((el) => {
      const from = was.speakers.get(el.dataset.speaker);
      if (!from) return;
      const to = el.getBoundingClientRect();
      const dx = from.left - to.left, dy = from.top - to.top;
      if (Math.abs(dx) < 1 && Math.abs(dy) < 1) return;
      el.animate(
        [{ transform: `translate(${dx}px, ${dy}px)`, zIndex: 2 }, { transform: "none", zIndex: 2 }],
        { duration: 350, easing: "cubic-bezier(.2, .7, .3, 1)" },
      );
    });
  });
})();
