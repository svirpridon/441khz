// When a list inside [data-glide] is swapped for a changed one (a speaker taken out of a
// group, a collection added to a station), each [data-glide-id] glides from where it was to
// its new place instead of jumping; a new [data-glide-box] around them fades in.
(() => {
  const still = matchMedia("(prefers-reduced-motion: reduce)");
  let was = null; // {root: id, items: Map id → rect, boxes: Set}
  document.addEventListener("htmx:beforeSwap", (e) => {
    const root = e.detail.target.closest?.("[data-glide]");
    if (!root || still.matches) return;
    was = { root: root.id, items: new Map(), boxes: new Set() };
    root.querySelectorAll("[data-glide-id]").forEach((el) => was.items.set(el.dataset.glideId, el.getBoundingClientRect()));
    root.querySelectorAll("[data-glide-box]").forEach((el) => was.boxes.add(el.dataset.glideBox));
  });
  document.addEventListener("htmx:afterSwap", () => {
    const before = was, root = was && document.getElementById(was.root);
    was = null;
    if (!root) return;
    root.querySelectorAll("[data-glide-box]").forEach((g) => {
      if (!before.boxes.has(g.dataset.glideBox)) g.animate([{ opacity: 0 }, { opacity: 1 }], { duration: 300, easing: "ease-out" });
    });
    root.querySelectorAll("[data-glide-id]").forEach((el) => {
      const from = before.items.get(el.dataset.glideId);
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
