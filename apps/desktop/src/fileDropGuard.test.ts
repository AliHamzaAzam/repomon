import { afterEach, describe, expect, it } from "vitest";

import { installFileDropGuard } from "./fileDropGuard";

// jsdom has no DataTransfer, so the events carry a stand-in with the two fields the guard reads.
function drag(type: "dragover" | "drop", types: string[]) {
  const event = new Event(type, { bubbles: true, cancelable: true }) as DragEvent;
  const dataTransfer = { types, dropEffect: "copy" };
  Object.defineProperty(event, "dataTransfer", { value: dataTransfer });
  return { event, dataTransfer };
}

describe("file drop guard", () => {
  let remove: (() => void) | undefined;
  afterEach(() => {
    remove?.();
    remove = undefined;
    document.body.replaceChildren();
  });

  it("cancels a file dragged over or dropped anywhere in the document", () => {
    remove = installFileDropGuard();
    const sidebar = document.body.appendChild(document.createElement("nav"));
    for (const type of ["dragover", "drop"] as const) {
      const { event } = drag(type, ["Files"]);
      sidebar.dispatchEvent(event);
      expect(event.defaultPrevented, type).toBe(true);
    }
    // Dropped straight on the page with nothing under it.
    const { event } = drag("drop", ["text/uri-list", "Files"]);
    document.body.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
  });

  it("shows that dropping does nothing outside a drop zone", () => {
    remove = installFileDropGuard();
    const { event, dataTransfer } = drag("dragover", ["Files"]);
    document.body.dispatchEvent(event);
    expect(dataTransfer.dropEffect).toBe("none");
  });

  it("leaves a drop zone that claimed the event working, cursor included", () => {
    remove = installFileDropGuard();
    const composer = document.body.appendChild(document.createElement("div"));
    const received: string[] = [];
    for (const type of ["dragover", "drop"] as const) {
      composer.addEventListener(type, (event) => {
        event.preventDefault();
        received.push(type);
      });
    }
    const over = drag("dragover", ["Files"]);
    composer.dispatchEvent(over.event);
    const dropped = drag("drop", ["Files"]);
    composer.dispatchEvent(dropped.event);
    expect(received).toEqual(["dragover", "drop"]);
    expect(over.dataTransfer.dropEffect).toBe("copy");
    expect(dropped.event.defaultPrevented).toBe(true);
  });

  it("does not interfere with drags that carry no files", () => {
    remove = installFileDropGuard();
    for (const types of [["text/plain"], ["text/uri-list", "text/html"], []]) {
      const { event, dataTransfer } = drag("dragover", types);
      document.body.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(false);
      expect(dataTransfer.dropEffect).toBe("copy");
    }
    const event = new Event("drop", { bubbles: true, cancelable: true });
    document.body.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
  });

  it("stops guarding once removed", () => {
    installFileDropGuard()();
    const { event } = drag("drop", ["Files"]);
    document.body.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
  });
});
