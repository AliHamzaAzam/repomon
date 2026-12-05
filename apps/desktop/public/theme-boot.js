// Runs before the stylesheet paints anything, so the window never flashes the wrong theme while
// the app bundle loads. Kept as a plain blocking script: a module would run too late.
(() => {
  // `?theme=` is read only by the qa/ screenshot harness (vite.screenshot.config.ts); an
  // ordinary launch never carries it, so this is a no-op outside that harness.
  const requested = new URLSearchParams(location.search).get("theme");
  if (requested) localStorage.setItem("repomon-theme", requested);
  const saved = requested || localStorage.getItem("repomon-theme") || "system";
  const dark =
    saved === "dark" ||
    (saved === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.classList.add(dark ? "dark" : "light");
})();
