// Runs in the page's isolated world: outlines the element under the pointer until the user
// clicks one, which it describes, or presses Escape, which gives null. The click doesn't reach
// the page. Tab and Shift-Tab move through the page's focusable elements, as the page would,
// and Enter picks the focused one.
const MAX_MARKUP = 4000;

function selectorFor(element) {
  const parts = [];
  for (let node = element; node && node.nodeType === Node.ELEMENT_NODE && node !== document.documentElement; node = node.parentElement) {
    if (node.id) {
      parts.unshift(`#${CSS.escape(node.id)}`);
      break;
    }
    let part = node.localName;
    const siblings = node.parentElement ? Array.from(node.parentElement.children).filter((sibling) => sibling.localName === node.localName) : [];
    if (siblings.length > 1) {
      part += `:nth-of-type(${siblings.indexOf(node) + 1})`;
    }
    parts.unshift(part);
  }
  return parts.join(" > ");
}

function describe(element) {
  const style = getComputedStyle(element);
  const styles = {};
  for (const name of ["display", "position", "width", "height", "margin", "padding", "color", "background-color", "font-family", "font-size", "font-weight", "border"]) {
    styles[name] = style.getPropertyValue(name);
  }
  const markup = element.outerHTML;
  const rect = element.getBoundingClientRect();
  return {
    rect: { x: rect.left, y: rect.top, width: rect.width, height: rect.height },
    url: location.href,
    selector: selectorFor(element),
    markup: markup.length > MAX_MARKUP ? markup.slice(0, MAX_MARKUP) + "\n<!-- … -->" : markup,
    styles,
  };
}

return await new Promise((resolve) => {
  const outline = document.createElement("div");
  outline.style.cssText = "position:fixed;z-index:2147483647;pointer-events:none;box-sizing:border-box;border:2px solid #4c8bf5;background:rgba(76,139,245,.12);border-radius:2px";
  const label = document.createElement("div");
  label.style.cssText = "position:fixed;z-index:2147483647;pointer-events:none;background:#4c8bf5;color:#fff;font:12px/1.4 system-ui,sans-serif;padding:1px 6px;border-radius:3px;white-space:nowrap";
  document.documentElement.append(outline, label);
  let current = null;
  const place = (element) => {
    const rect = element.getBoundingClientRect();
    Object.assign(outline.style, { left: `${rect.left}px`, top: `${rect.top}px`, width: `${rect.width}px`, height: `${rect.height}px` });
    label.textContent = selectorFor(element).split(" > ").pop();
    Object.assign(label.style, { left: `${Math.max(0, rect.left)}px`, top: `${Math.max(0, rect.top - 20)}px` });
  };
  const move = (event) => {
    const target = event.composedPath()[0];
    if (target instanceof Element && target !== current && target !== outline && target !== label) {
      current = target;
      place(target);
    }
  };
  const block = (event) => {
    event.preventDefault();
    event.stopImmediatePropagation();
  };
  const finish = (value) => {
    removeEventListener("pointermove", move, true);
    for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup"]) {
      removeEventListener(type, block, true);
    }
    removeEventListener("click", click, true);
    removeEventListener("keydown", key, true);
    removeEventListener("focusin", focus, true);
    outline.remove();
    label.remove();
    resolve(value);
  };
  const click = (event) => {
    block(event);
    finish(current ? describe(current) : null);
  };
  const focus = (event) => {
    const target = event.composedPath()[0];
    if (target instanceof Element) {
      current = target;
      place(target);
    }
  };
  const key = (event) => {
    if (event.key === "Escape") {
      block(event);
      finish(null);
    } else if (event.key === "Enter" && document.activeElement && document.activeElement !== document.body) {
      block(event);
      finish(describe(document.activeElement));
    }
  };
  addEventListener("pointermove", move, true);
  for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup"]) {
    addEventListener(type, block, true);
  }
  addEventListener("click", click, true);
  addEventListener("keydown", key, true);
  addEventListener("focusin", focus, true);
});
