// Runs in the page's isolated world, as the body of an async function, with `request` set by
// the host. Reading a page numbers its links, buttons and fields; actions take those numbers,
// which stay valid until the next read. The elements are held strongly: a weak reference to an
// element's wrapper in this world can be collected while the element is still on the page.
const refs = globalThis.__cheetahRefs || (globalThis.__cheetahRefs = new Map());

const SKIPPED = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "HEAD", "META", "LINK"]);
const BLOCKS = new Set([
  "ADDRESS", "ARTICLE", "ASIDE", "BLOCKQUOTE", "BR", "DD", "DETAILS", "DIALOG", "DIV", "DL", "DT",
  "FIELDSET", "FIGCAPTION", "FIGURE", "FOOTER", "FORM", "H1", "H2", "H3", "H4", "H5", "H6",
  "HEADER", "HR", "LI", "MAIN", "NAV", "OL", "P", "PRE", "SECTION", "SUMMARY", "TABLE", "TR", "UL",
]);
const TEXT_INPUTS = new Set([
  "", "text", "search", "email", "url", "tel", "password", "number", "date", "datetime-local",
  "month", "time", "week",
]);

function hidden(element) {
  if (element.hidden || element.getAttribute("aria-hidden") === "true") {
    return true;
  }
  const style = getComputedStyle(element);
  return style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse";
}

function clean(text) {
  return (text || "").replace(/\s+/g, " ").trim();
}

function quote(text, limit = 120) {
  const cleaned = clean(text);
  return JSON.stringify(cleaned.length > limit ? cleaned.slice(0, limit) + "…" : cleaned);
}

function labelOf(element) {
  const labelledBy = element.getAttribute("aria-labelledby");
  if (labelledBy) {
    const text = labelledBy
      .split(/\s+/)
      .map((id) => document.getElementById(id)?.textContent || "")
      .join(" ");
    if (clean(text)) {
      return text;
    }
  }
  const aria = element.getAttribute("aria-label");
  if (clean(aria)) {
    return aria;
  }
  if (element.labels && element.labels.length) {
    return Array.from(element.labels, (label) => label.textContent).join(" ");
  }
  return element.getAttribute("placeholder") || element.getAttribute("title") || element.getAttribute("name") || "";
}

function nameOf(element) {
  return (
    element.getAttribute("aria-label") ||
    clean(element.innerText || element.textContent) ||
    element.getAttribute("title") ||
    element.querySelector("img[alt]")?.getAttribute("alt") ||
    element.getAttribute("value") ||
    ""
  );
}

// What an element is to the agent, or null for plain content.
function describe(element) {
  const tag = element.tagName;
  const role = element.getAttribute("role");
  if (tag === "A" && element.hasAttribute("href")) {
    return `link ${quote(nameOf(element))} -> ${element.href}`;
  }
  if (tag === "BUTTON" || role === "button" || (tag === "INPUT" && ["button", "submit", "reset", "image"].includes(element.type))) {
    return `button ${quote(nameOf(element) || element.value)}${element.disabled ? " disabled" : ""}`;
  }
  if (tag === "INPUT" && (element.type === "checkbox" || element.type === "radio")) {
    return `${element.type} ${quote(labelOf(element))}${element.checked ? " checked" : ""}`;
  }
  if (tag === "INPUT" && TEXT_INPUTS.has(element.type)) {
    const value = element.type === "password" ? "•".repeat(element.value.length) : element.value;
    return `textbox ${quote(labelOf(element))}${element.type && element.type !== "text" ? ` (${element.type})` : ""} value=${quote(value, 200)}`;
  }
  if (tag === "INPUT" && element.type === "file") {
    return `file input ${quote(labelOf(element))}`;
  }
  if (tag === "TEXTAREA") {
    return `textbox ${quote(labelOf(element))} (multiline) value=${quote(element.value, 200)}`;
  }
  if (tag === "SELECT") {
    const options = Array.from(element.options, (option) => clean(option.label)).slice(0, 30);
    return `select ${quote(labelOf(element))} value=${quote(element.selectedOptions[0]?.label || "")} options: ${options.join(" | ")}`;
  }
  if (element.isContentEditable && element.getAttribute("contenteditable") !== null) {
    return `textbox ${quote(labelOf(element))} (rich text) value=${quote(element.innerText, 200)}`;
  }
  if (role && ["checkbox", "switch", "tab", "menuitem", "option", "radio", "link", "combobox", "textbox"].includes(role)) {
    const checked = element.getAttribute("aria-checked") === "true" || element.getAttribute("aria-selected") === "true";
    return `${role} ${quote(nameOf(element))}${checked ? " checked" : ""}`;
  }
  if (element.getAttribute("draggable") === "true") {
    return `draggable ${quote(nameOf(element))}`;
  }
  if (element.hasAttribute("onclick") || (element.tabIndex >= 0 && tag !== "BODY" && getComputedStyle(element).cursor === "pointer")) {
    return `clickable ${quote(nameOf(element))}`;
  }
  return null;
}

function read() {
  refs.clear();
  let next = 1;
  const lines = [];
  let line = "";
  const flush = () => {
    const cleaned = clean(line);
    if (cleaned) {
      lines.push(cleaned);
    }
    line = "";
  };
  const walk = (node) => {
    if (node.nodeType === Node.TEXT_NODE) {
      line += node.textContent;
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE || SKIPPED.has(node.tagName) || hidden(node)) {
      return;
    }
    const description = describe(node);
    if (description) {
      flush();
      const ref = next++;
      refs.set(ref, node);
      lines.push(`[${ref}] ${description}`);
      return;
    }
    if (node.tagName === "IMG" && clean(node.alt)) {
      line += ` [image ${quote(node.alt)}] `;
      return;
    }
    const block = BLOCKS.has(node.tagName);
    if (block) {
      flush();
    }
    const heading = /^H([1-6])$/.exec(node.tagName);
    if (heading) {
      line += "#".repeat(Number(heading[1])) + " ";
    }
    if (node.tagName === "LI") {
      line += "- ";
    }
    for (const child of node.shadowRoot ? node.shadowRoot.childNodes : node.childNodes) {
      walk(child);
    }
    if (node.tagName === "IFRAME") {
      line += " [frame] ";
    }
    if (block) {
      flush();
    }
  };
  if (document.body) {
    walk(document.body);
  }
  flush();
  const text = lines.join("\n");
  const start = Math.max(0, request.start || 0);
  const limit = request.limit || 20000;
  const part = text.slice(start, start + limit);
  const more = start + limit < text.length ? `\n\n…the page continues: read again with start=${start + limit}` : "";
  return { title: document.title, url: location.href, text: part + more };
}

function element(ref) {
  const found = refs.get(ref);
  if (!found) {
    throw new Error(`There is no element [${ref}]. Read the page again.`);
  }
  if (!found.isConnected) {
    throw new Error(`Element [${ref}] is not on the page any more. Read the page again.`);
  }
  found.scrollIntoView({ block: "center", inline: "center" });
  return found;
}

function pointer(target, type, init = {}) {
  const rect = target.getBoundingClientRect();
  const options = {
    bubbles: true,
    cancelable: true,
    composed: true,
    view: window,
    clientX: rect.left + rect.width / 2,
    clientY: rect.top + rect.height / 2,
    ...init,
  };
  const Event = type.startsWith("pointer") ? PointerEvent : MouseEvent;
  target.dispatchEvent(new Event(type, options));
}

function key(target, key, type) {
  const named = { Enter: "Enter", Tab: "Tab", Escape: "Escape", Backspace: "Backspace", ArrowUp: "ArrowUp", ArrowDown: "ArrowDown", ArrowLeft: "ArrowLeft", ArrowRight: "ArrowRight", Space: " " };
  const value = named[key] ?? key;
  target.dispatchEvent(new KeyboardEvent(type, { key: value, code: key, bubbles: true, cancelable: true, composed: true }));
}

function setValue(target, value) {
  const prototype = target instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : target instanceof HTMLSelectElement ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(prototype, "value").set.call(target, value);
  target.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, inputType: "insertText", data: value }));
  target.dispatchEvent(new Event("change", { bubbles: true }));
}

function act() {
  switch (request.action) {
    case "click": {
      const target = element(request.ref);
      for (const type of ["pointerover", "mouseover", "pointerdown", "mousedown"]) {
        pointer(target, type);
      }
      target.focus?.({ preventScroll: true });
      for (const type of ["pointerup", "mouseup"]) {
        pointer(target, type);
      }
      // Later, so that a dialog the click opens doesn't hold up this answer.
      setTimeout(() => target.click(), 0);
      return `Clicked [${request.ref}].`;
    }
    case "drag": {
      const source = element(request.ref);
      let target;
      if (typeof request.to === "number") {
        target = element(request.to);
      } else {
        target = document.querySelector(request.to);
        if (!target) {
          throw new Error(`Nothing on the page matches ${request.to}.`);
        }
        target.scrollIntoView({ block: "nearest", inline: "nearest" });
      }
      const start = source.getBoundingClientRect();
      const end = target.getBoundingClientRect();
      const from = { x: start.left + start.width / 2, y: start.top + start.height / 2 };
      const to = { x: end.left + end.width / 2, y: end.top + end.height / 2 };
      const at = (point) => ({ clientX: point.x, clientY: point.y });
      pointer(source, "pointerdown", { ...at(from), buttons: 1 });
      pointer(source, "mousedown", { ...at(from), buttons: 1 });
      // Pointer-based drags (sortable lists, sliders) follow the moves; HTML drag and drop
      // follows the drag events.
      for (let step = 1; step <= 5; step++) {
        const point = { x: from.x + ((to.x - from.x) * step) / 5, y: from.y + ((to.y - from.y) * step) / 5 };
        const over = document.elementFromPoint(point.x, point.y) ?? target;
        pointer(over, "pointermove", { ...at(point), buttons: 1 });
        pointer(over, "mousemove", { ...at(point), buttons: 1 });
      }
      const transfer = new DataTransfer();
      const drag = (node, type, point) =>
        node.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, composed: true, dataTransfer: transfer, ...at(point) }));
      if (source.draggable) {
        drag(source, "dragstart", from);
        drag(target, "dragenter", to);
        drag(target, "dragover", to);
        drag(target, "drop", to);
        drag(source, "dragend", to);
      }
      pointer(target, "pointerup", at(to));
      pointer(target, "mouseup", at(to));
      return `Dragged [${request.ref}] to ${typeof request.to === "number" ? `[${request.to}]` : request.to}.`;
    }
    case "hover": {
      const target = element(request.ref);
      for (const type of ["pointerover", "pointerenter", "mouseover", "mouseenter", "pointermove", "mousemove"]) {
        pointer(target, type);
      }
      return `Hovering over [${request.ref}].`;
    }
    case "type": {
      const target = element(request.ref);
      target.focus?.({ preventScroll: true });
      if (target.isContentEditable) {
        if (!request.append) {
          document.execCommand("selectAll", false);
        }
        document.execCommand("insertText", false, request.text);
      } else if ("value" in target) {
        setValue(target, (request.append ? target.value : "") + request.text);
      } else {
        throw new Error(`Element [${request.ref}] doesn't take text.`);
      }
      if (request.submit) {
        setTimeout(() => {
          key(target, "Enter", "keydown");
          if (target.form) {
            target.form.requestSubmit();
          }
          key(target, "Enter", "keyup");
        }, 0);
      }
      return `Typed into [${request.ref}]${request.submit ? " and submitted" : ""}.`;
    }
    case "select": {
      const target = element(request.ref);
      if (!(target instanceof HTMLSelectElement)) {
        throw new Error(`Element [${request.ref}] is not a select.`);
      }
      const wanted = String(request.value);
      const option = Array.from(target.options).find((option) => option.value === wanted || clean(option.label) === clean(wanted));
      if (!option) {
        throw new Error(`[${request.ref}] has no option ${JSON.stringify(wanted)}.`);
      }
      setValue(target, option.value);
      return `Selected ${JSON.stringify(clean(option.label))} in [${request.ref}].`;
    }
    case "press": {
      const target = document.activeElement || document.body;
      setTimeout(() => {
        key(target, request.key, "keydown");
        if (request.key.length === 1) {
          key(target, request.key, "keypress");
        }
        if (request.key === "Enter" && target.form) {
          target.form.requestSubmit();
        }
        key(target, request.key, "keyup");
      }, 0);
      return `Pressed ${request.key}.`;
    }
    default:
      throw new Error(`Unknown action ${request.action}.`);
  }
}

async function wait() {
  const deadline = Date.now() + Math.min(request.timeout || 5000, 30000);
  const found = () => {
    if (request.selector) {
      const match = document.querySelector(request.selector);
      return Boolean(match && !hidden(match));
    }
    return (document.body?.innerText || "").includes(request.text);
  };
  while (Date.now() < deadline) {
    if (found()) {
      return true;
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  return found();
}

function area() {
  const target = element(request.ref);
  const rect = target.getBoundingClientRect();
  const left = Math.max(0, rect.left);
  const top = Math.max(0, rect.top);
  const right = Math.min(innerWidth, rect.right);
  const bottom = Math.min(innerHeight, rect.bottom);
  if (right <= left || bottom <= top) {
    throw new Error(`Element [${request.ref}] has nothing visible to take.`);
  }
  return { x: left, y: top, width: right - left, height: bottom - top };
}

try {
  switch (request.kind) {
    case "area":
      return { ok: area() };
    case "read":
      return { ok: read() };
    case "act":
      return { ok: act() };
    case "wait":
      return { ok: await wait() };
    default:
      return { error: `Unknown request ${request.kind}.` };
  }
} catch (error) {
  return { error: String(error.message || error) };
}
