// The Markdown preview's page. The host sends the rendered document and the line at the top of
// the editor; the page sends back the line at its own top as it scrolls, and asks the host to
// open links and to reveal lines that are double-clicked.
(function () {
  "use strict";

  const api = acquireCheetahApi();
  const content = document.getElementById("content");
  const base = document.querySelector("base");
  const state = api.getState() || {};
  // Scroll events that follow a scroll the host asked for aren't the user's.
  let hostScrollUntil = 0;
  let scrollFrame = 0;
  let rendered = false;

  function markers() {
    return Array.from(document.querySelectorAll(".cheetah-line"), (element) => ({
      line: Number(element.dataset.line),
      top: element.getBoundingClientRect().top + window.scrollY,
    }));
  }

  function scrollToLine(line) {
    const all = markers();
    let previous = null;
    let next = null;
    for (const marker of all) {
      if (marker.line <= line) {
        previous = marker;
      } else {
        next = marker;
        break;
      }
    }
    let top = 0;
    if (previous) {
      top = previous.top;
      if (next && next.line > previous.line) {
        top += ((next.top - previous.top) * (line - previous.line)) / (next.line - previous.line);
      }
    }
    hostScrollUntil = performance.now() + 150;
    window.scrollTo(0, Math.max(0, top));
  }

  function lineAt(top) {
    const all = markers();
    let previous = null;
    for (const marker of all) {
      if (marker.top <= top) {
        previous = marker;
        continue;
      }
      if (!previous) {
        return marker.line;
      }
      if (marker.top > previous.top) {
        return previous.line + ((marker.line - previous.line) * (top - previous.top)) / (marker.top - previous.top);
      }
      return previous.line;
    }
    return previous ? previous.line : 0;
  }

  function slug(text) {
    return text
      .trim()
      .toLowerCase()
      .replace(/[^\p{L}\p{N}\s_-]/gu, "")
      .replace(/\s/g, "-");
  }

  // GitHub's heading anchors, for links within the document.
  function addHeadingIds() {
    const used = new Map();
    for (const heading of content.querySelectorAll("h1, h2, h3, h4, h5, h6")) {
      if (heading.id) {
        continue;
      }
      const name = slug(heading.textContent);
      const count = used.get(name) || 0;
      used.set(name, count + 1);
      heading.id = count ? `${name}-${count}` : name;
    }
  }

  window.addEventListener("message", (event) => {
    const message = event.data;
    if (message.type === "render") {
      base.href = message.base;
      content.innerHTML = message.html;
      addHeadingIds();
      if (!rendered && typeof state.line === "number") {
        scrollToLine(state.line);
      }
      rendered = true;
    } else if (message.type === "scrollToLine") {
      scrollToLine(message.line);
    }
  });

  window.addEventListener("scroll", () => {
    if (performance.now() < hostScrollUntil || scrollFrame) {
      return;
    }
    scrollFrame = requestAnimationFrame(() => {
      scrollFrame = 0;
      const line = lineAt(window.scrollY);
      state.line = line;
      api.setState(state);
      api.postMessage({ type: "scrolled", line });
    });
  });

  document.addEventListener("dblclick", (event) => {
    api.postMessage({ type: "reveal", line: Math.floor(lineAt(event.pageY)) });
  });

  document.addEventListener("click", (event) => {
    const link = event.target.closest("a[href]");
    if (!link) {
      return;
    }
    event.preventDefault();
    const href = link.getAttribute("href");
    // With the document's folder as the base, a fragment would name another page.
    if (href.startsWith("#")) {
      const target = document.getElementById(decodeURIComponent(href.slice(1)));
      if (target) {
        target.scrollIntoView();
      }
      return;
    }
    api.postMessage({ type: "openLink", href: link.href });
  });

  api.postMessage({ type: "ready" });
})();
