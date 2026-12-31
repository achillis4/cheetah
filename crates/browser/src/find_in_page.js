// Find in page, run in an isolated script world so the page can't see or change it. Matches are
// found in the visible text, highlighted with the CSS Custom Highlight API, and kept until the
// next search; the page's own selection is only used where that API is missing.
if (!globalThis.__cheetahFind) {
  const SKIPPED_ELEMENTS = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "HEAD", "TITLE"]);
  const MAX_MATCHES = 1000;
  const MATCHES = "cheetah-find";
  const ACTIVE_MATCH = "cheetah-find-active";
  const state = { ranges: [], style: null };
  const highlights = () => globalThis.CSS && CSS.highlights && globalThis.Highlight;

  function addStyle() {
    if (state.style && state.style.isConnected) {
      return;
    }
    const style = document.createElement("style");
    style.textContent =
      `::highlight(${MATCHES}) { background-color: rgba(255, 213, 0, 0.45); }` +
      `::highlight(${ACTIVE_MATCH}) { background-color: rgb(255, 150, 0); color: black; }`;
    (document.head || document.documentElement).appendChild(style);
    state.style = style;
  }

  function isVisible(element) {
    if (element.checkVisibility) {
      return element.checkVisibility({ visibilityProperty: true });
    }
    return element.getClientRects().length > 0;
  }

  function visibleTextNodes() {
    const nodes = [];
    const root = document.body || document.documentElement;
    if (!root) {
      return nodes;
    }
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
      acceptNode(node) {
        const parent = node.parentElement;
        if (!parent || SKIPPED_ELEMENTS.has(parent.tagName) || !isVisible(parent)) {
          return NodeFilter.FILTER_REJECT;
        }
        return node.data.length > 0 ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP;
      },
    });
    while (walker.nextNode()) {
      nodes.push(walker.currentNode);
    }
    return nodes;
  }

  function clear() {
    state.ranges = [];
    if (highlights()) {
      CSS.highlights.delete(MATCHES);
      CSS.highlights.delete(ACTIVE_MATCH);
    }
  }

  function search(query) {
    clear();
    if (!query.text) {
      return 0;
    }
    let source = query.regex ? query.text : query.text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    if (query.wholeWord) {
      source = `\\b(?:${source})\\b`;
    }
    let pattern;
    try {
      pattern = new RegExp(source, query.caseSensitive ? "gu" : "giu");
    } catch {
      return 0;
    }

    // Matches can span elements, as in "foo<b>bar</b>", so search the text of all nodes at once
    // and map each match back to the nodes it starts and ends in.
    const nodes = visibleTextNodes();
    const starts = [];
    let text = "";
    for (const node of nodes) {
      starts.push(text.length);
      text += node.data;
    }
    const locate = (offset, isEnd) => {
      let low = 0;
      let high = starts.length - 1;
      while (low < high) {
        const middle = (low + high + 1) >> 1;
        const before = isEnd ? starts[middle] < offset : starts[middle] <= offset;
        if (before) {
          low = middle;
        } else {
          high = middle - 1;
        }
      }
      return [nodes[low], offset - starts[low]];
    };
    for (const match of text.matchAll(pattern)) {
      if (match[0].length === 0) {
        continue;
      }
      const range = document.createRange();
      const [startNode, startOffset] = locate(match.index, false);
      const [endNode, endOffset] = locate(match.index + match[0].length, true);
      range.setStart(startNode, startOffset);
      range.setEnd(endNode, endOffset);
      state.ranges.push(range);
      if (state.ranges.length >= MAX_MATCHES) {
        break;
      }
    }
    if (highlights() && state.ranges.length > 0) {
      addStyle();
      CSS.highlights.set(MATCHES, new Highlight(...state.ranges));
    }
    return state.ranges.length;
  }

  function activate(index) {
    const range = state.ranges[index];
    if (!range) {
      return;
    }
    if (highlights()) {
      const active = new Highlight(range);
      active.priority = 1;
      CSS.highlights.set(ACTIVE_MATCH, active);
    } else {
      const selection = getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
    }
    const bounds = range.getBoundingClientRect();
    const onScreen =
      bounds.top >= 0 && bounds.bottom <= innerHeight && bounds.left >= 0 && bounds.right <= innerWidth;
    if (!onScreen && range.startContainer.parentElement) {
      range.startContainer.parentElement.scrollIntoView({ block: "center", inline: "nearest" });
    }
  }

  globalThis.__cheetahFind = { search, activate, clear };
}
