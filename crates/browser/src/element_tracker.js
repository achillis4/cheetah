// Runs in the page's isolated world with `selectors` set: waits until the page scrolls or
// resizes, or a while has passed, and then gives where each selected element is in the
// viewport, or null for one that's gone.
await new Promise((resolve) => {
  let timer = null;
  const done = () => {
    removeEventListener("scroll", changed, true);
    removeEventListener("resize", changed, true);
    clearTimeout(timer);
    requestAnimationFrame(resolve);
  };
  const changed = () => done();
  addEventListener("scroll", changed, { capture: true, passive: true });
  addEventListener("resize", changed, { capture: true, passive: true });
  timer = setTimeout(done, 1000);
});
return selectors.map((selector) => {
  let element = null;
  try {
    element = document.querySelector(selector);
  } catch {}
  if (!element) {
    return null;
  }
  const rect = element.getBoundingClientRect();
  return { x: rect.left, y: rect.top, width: rect.width, height: rect.height };
});
