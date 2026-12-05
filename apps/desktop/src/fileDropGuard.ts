// Stops a dropped file from replacing the app.
//
// A webview treats a file dropped on a page the way a browser does: it navigates to it. Here that
// would put the dropped file, which may well be HTML an agent wrote, in the app's own window
// with the app's own access to the daemon. The composer handles the drops it wants; everywhere
// else a file drop must simply do nothing.

function carriesFiles(event: DragEvent): boolean {
  return Array.from(event.dataTransfer?.types ?? []).includes("Files");
}

/**
 * Cancel the default action of every file drag that reaches the document. A drop zone that has
 * already claimed the event (it called `preventDefault` first) keeps working and keeps its
 * cursor; anywhere else the cursor shows that dropping does nothing. Drags of text or links
 * within the page carry no files and are left alone.
 */
export function installFileDropGuard(target: Document = document): () => void {
  const guard = (event: DragEvent) => {
    if (!carriesFiles(event)) return;
    const claimed = event.defaultPrevented;
    event.preventDefault();
    if (!claimed && event.type === "dragover" && event.dataTransfer) {
      event.dataTransfer.dropEffect = "none";
    }
  };
  target.addEventListener("dragover", guard);
  target.addEventListener("drop", guard);
  return () => {
    target.removeEventListener("dragover", guard);
    target.removeEventListener("drop", guard);
  };
}
