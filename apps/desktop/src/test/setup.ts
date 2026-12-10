import "@testing-library/jest-dom/vitest";

// Node 25 and later define their own global `localStorage` and `sessionStorage`, which are
// unusable without a storage file and shadow the ones jsdom provides. Put a working store back
// so tests behave the same on every Node version.
for (const name of ["localStorage", "sessionStorage"] as const) {
  let usable = false;
  try {
    usable = typeof (globalThis as Record<string, unknown> & typeof globalThis)[name]?.getItem === "function";
  } catch {
    usable = false;
  }
  if (usable) continue;
  const fromJsdom = (globalThis as { jsdom?: { window?: Window } }).jsdom?.window?.[name];
  const items = new Map<string, string>();
  const memory: Storage = {
    get length() { return items.size; },
    clear: () => items.clear(),
    getItem: (key) => (items.has(String(key)) ? items.get(String(key))! : null),
    key: (index) => Array.from(items.keys())[index] ?? null,
    removeItem: (key) => void items.delete(String(key)),
    setItem: (key, value) => void items.set(String(key), String(value)),
  };
  const store = fromJsdom ?? memory;
  Object.defineProperty(globalThis, name, { value: store, configurable: true, writable: true });
  if (typeof window !== "undefined" && window !== (globalThis as unknown)) {
    Object.defineProperty(window, name, { value: store, configurable: true, writable: true });
  }
}

// jsdom does no layout, and some versions lack the Range measurement methods that xterm's link
// provider and CodeMirror call. Give them an empty answer instead of a TypeError.
if (typeof Range !== "undefined") {
  const emptyRect = () => ({ x: 0, y: 0, width: 0, height: 0, top: 0, left: 0, right: 0, bottom: 0, toJSON: () => ({}) });
  const proto = Range.prototype as unknown as Record<string, unknown>;
  if (typeof proto.getClientRects !== "function") {
    proto.getClientRects = () => ({ length: 0, item: () => null, [Symbol.iterator]: function* () {} });
  }
  if (typeof proto.getBoundingClientRect !== "function") {
    proto.getBoundingClientRect = emptyRect;
  }
}
