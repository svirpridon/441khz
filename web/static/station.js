// Station page: drag a collection between "Playing from" and "Other collections" to add it
// or take it out. Pointer events, as on the Sonos page: a mouse drags at once; on a touch
// screen, hold briefly, then drag (a quick swipe scrolls). Holding still instead starts
// select mode (player.js).
(() => {
  let drag = null; // {row, from, x0, y0, id, touch, armed, timer, ghost, over}

  const end = () => {
    if (!drag) return;
    clearTimeout(drag.timer);
    drag.ghost?.remove();
    drag.over?.classList.remove("st-drop");
    drag.row.classList.remove("st-lifted");
    document.body.classList.remove("st-dragging");
    drag = null;
  };
  const lift = () => {
    document.dispatchEvent(new CustomEvent("khz:drag")); // not a long press after all
    const r = drag.row.getBoundingClientRect();
    const g = drag.row.cloneNode(true);
    g.classList.add("st-ghost");
    g.removeAttribute("data-glide-id");
    Object.assign(g.style, { width: `${r.width}px`, left: `${r.left}px`, top: `${r.top}px` });
    document.body.append(g);
    Object.assign(drag, { ghost: g, dx: drag.x0 - r.left, dy: drag.y0 - r.top });
    drag.row.classList.add("st-lifted");
    document.body.classList.add("st-dragging");
  };

  document.addEventListener("pointerdown", (e) => {
    const row = e.target.closest(".st-row:has(> input.pick)");
    if (!row || e.button > 0 || e.target.closest("button, input") || row.closest(".selecting")) return;
    drag = { row, from: row.closest("[data-drop]"), x0: e.clientX, y0: e.clientY, id: e.pointerId, touch: e.pointerType !== "mouse", armed: false };
    if (drag.touch) drag.timer = setTimeout(() => { if (drag) drag.armed = true; }, 280);
    else drag.armed = true;
  });
  document.addEventListener("pointermove", (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    if (!drag.ghost) {
      const moved = Math.hypot(e.clientX - drag.x0, e.clientY - drag.y0);
      if (!drag.armed) { if (moved > 10) end(); return; } // a swipe: let it scroll
      if (moved < 6) return;
      lift();
    }
    drag.ghost.style.left = `${e.clientX - drag.dx}px`;
    drag.ghost.style.top = `${e.clientY - drag.dy}px`;
    const zone = document.elementFromPoint(e.clientX, e.clientY)?.closest("[data-drop]");
    const over = zone && zone !== drag.from ? zone : null;
    if (over !== drag.over) {
      drag.over?.classList.remove("st-drop");
      over?.classList.add("st-drop");
      drag.over = over;
    }
  });
  document.addEventListener("touchmove", (e) => { if (drag?.armed) e.preventDefault(); }, { passive: false });
  document.addEventListener("pointerup", (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const { ghost, over, row } = drag;
    end();
    if (!ghost) return;
    // A drag isn't a click: don't open the collection.
    const swallow = (c) => { c.preventDefault(); c.stopPropagation(); };
    document.addEventListener("click", swallow, { capture: true, once: true });
    setTimeout(() => document.removeEventListener("click", swallow, { capture: true }), 50);
    if (!over) return;
    htmx.ajax("POST", row.closest("form").getAttribute("action"), {
      values: { action: `${over.dataset.drop}:${row.querySelector("input.pick").value}` },
      target: "#station", select: "#station", swap: "outerHTML",
    });
  });
  document.addEventListener("pointercancel", end);
  document.addEventListener("keydown", (e) => { if (e.key === "Escape") end(); });
})();
