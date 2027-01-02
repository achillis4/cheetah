// Runs at the start of every page in a web view, before the page's own scripts. Rust fills in
// the two `__CHEETAH_*__` markers: the saved state and theme, and the engine's way of sending a
// string to Cheetah. The API matches VS Code's, so web view UIs written for it port easily.
(() => {
  if (window.__cheetahWebview) {
    return;
  }
  const bootstrap = __CHEETAH_BOOTSTRAP__;
  const send = (message) => __CHEETAH_HOST_POST__(JSON.stringify(message));
  let state = bootstrap.state;
  let acquired = false;
  const api = Object.freeze({
    // The address of a file of the open project, for extensions allowed to load them.
    asWebviewUri(path) {
      const encoded = path.split("/").map(encodeURIComponent).join("/");
      return new URL(`/__project/${encoded}`, location.href).href;
    },
    postMessage(data) {
      send({ kind: "message", data });
    },
    getState() {
      return state;
    },
    setState(next) {
      state = next;
      send({ kind: "state", data: next });
      return next;
    },
  });
  const acquire = () => {
    if (acquired) {
      throw new Error("The Cheetah API has already been acquired.");
    }
    acquired = true;
    return api;
  };
  Object.defineProperty(window, "acquireCheetahApi", { value: acquire });
  Object.defineProperty(window, "acquireVsCodeApi", { value: acquire });

  const whenElement = (find, callback) => {
    const element = find();
    if (element) {
      callback(element);
      return;
    }
    const observer = new MutationObserver(() => {
      const element = find();
      if (element) {
        observer.disconnect();
        callback(element);
      }
    });
    observer.observe(document, { childList: true, subtree: true });
  };
  const setTheme = (theme) => {
    whenElement(
      () => document.documentElement,
      (root) => {
        for (const [name, value] of Object.entries(theme.variables)) {
          root.style.setProperty(name, value);
        }
        root.dataset.theme = theme.kind;
      },
    );
    whenElement(
      () => document.body,
      (body) => {
        body.classList.remove("vscode-light", "vscode-dark");
        body.classList.add(`vscode-${theme.kind}`);
        body.dataset.vscodeThemeKind = `vscode-${theme.kind}`;
      },
    );
  };

  Object.defineProperty(window, "__cheetahWebview", {
    value: Object.freeze({
      receive(data) {
        window.dispatchEvent(new MessageEvent("message", { data }));
      },
      setTheme,
    }),
  });
  setTheme(bootstrap.theme);
})();
