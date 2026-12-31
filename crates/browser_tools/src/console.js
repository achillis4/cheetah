// Runs in the page's own world before its scripts, in agents' tabs: keeps the page's console
// messages and errors for browser_console, under a symbol the page's own code doesn't use.
(() => {
  const key = Symbol.for("cheetah.console");
  if (window[key]) {
    return;
  }
  const entries = [];
  let dropped = 0;
  Object.defineProperty(window, key, {
    value: {
      take() {
        const taken = { entries: entries.splice(0), dropped };
        dropped = 0;
        return taken;
      },
    },
  });
  const describe = (value) => {
    if (typeof value === "string") {
      return value;
    }
    if (value instanceof Error) {
      // WebKit's stacks leave out the message.
      return value.stack ? `${value}\n${value.stack}` : String(value);
    }
    try {
      return JSON.stringify(value) ?? String(value);
    } catch {
      return String(value);
    }
  };
  const record = (level, values) => {
    entries.push({ level, text: values.map(describe).join(" ").slice(0, 2000) });
    if (entries.length > 500) {
      entries.shift();
      dropped += 1;
    }
  };
  for (const level of ["log", "info", "warn", "error", "debug"]) {
    const original = console[level];
    console[level] = function (...values) {
      record(level, values);
      return original.apply(this, values);
    };
  }
  addEventListener("error", (event) => {
    const where = event.filename ? ` (${event.filename}:${event.lineno})` : "";
    record("error", [`${event.message}${where}`]);
  });
  addEventListener("unhandledrejection", (event) => {
    record("error", ["Unhandled promise rejection:", event.reason]);
  });
})();
