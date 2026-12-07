import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, createSignal } from "solid-js";

import { createEditorStore } from "./editor";
import type { FleetStore } from "./fleet";

const rpcMock = vi.fn();

vi.mock("../ipc/rpc", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../ipc/rpc")>();
  return {
    ...actual,
    daemonCall: (method: string, params?: unknown) => rpcMock(method, params),
    subscribeDaemon: () => Promise.resolve(() => {}),
  };
});

function fleetStub(laneId: () => number | null): FleetStore {
  return {
    selectedLaneId: laneId,
    selectedLane: () => {
      const id = laneId();
      if (id == null) return null;
      return {
        id,
        name: `lane-${id}`,
        repo: "my-repo",
        worktree: { name: `lane-${id}`, path: `/tmp/repo-${id}`, branch: "main" },
        agent_sessions: [],
      };
    },
  } as unknown as FleetStore;
}

const listCalls = () =>
  rpcMock.mock.calls
    .filter(([method]) => method === "file.list")
    .map(([, params]) => params as { lane_id: number; path: string });
const readCalls = () => rpcMock.mock.calls.filter(([method]) => method === "file.read");

async function flush() {
  for (let i = 0; i < 5; i++) await Promise.resolve();
}

beforeEach(() => {
  localStorage.clear();
  rpcMock.mockReset();
  rpcMock.mockImplementation((method: string) => {
    if (method === "file.list") return Promise.resolve({ entries: [], truncated: false });
    if (method === "file.read") return Promise.resolve({ content: "x", mtime_ms: 1, size: 1, kind: "text" });
    return Promise.resolve({});
  });
});

afterEach(() => {
  vi.useRealTimers();
});

describe("EditorStore defers a lane's first load while no Editor is shown", () => {
  it("selecting lanes with the Editor hidden lists no folder and reads no restored tab", async () => {
    localStorage.setItem(
      "repomon.editor.v1",
      JSON.stringify({ lanes: { "2": { openPaths: ["a.ts"], activePath: "a.ts", expandedDirs: [] } } }),
    );
    await createRoot(async (dispose) => {
      const [laneId, setLaneId] = createSignal<number | null>(1);
      const [visible] = createSignal(false);
      createEditorStore(fleetStub(laneId), { visible });
      setLaneId(2);
      setLaneId(3);
      await flush();
      expect(listCalls()).toEqual([]);
      expect(readCalls()).toEqual([]);
      dispose();
    });
  });

  it("loads the current lane's root and restored tab once the Editor is shown", async () => {
    localStorage.setItem(
      "repomon.editor.v1",
      JSON.stringify({ lanes: { "2": { openPaths: ["a.ts"], activePath: "a.ts", expandedDirs: [] } } }),
    );
    await createRoot(async (dispose) => {
      const [laneId, setLaneId] = createSignal<number | null>(1);
      const [visible, setVisible] = createSignal(false);
      const editor = createEditorStore(fleetStub(laneId), { visible });
      setLaneId(2);
      setVisible(true);
      await flush();
      expect(listCalls()).toEqual([{ lane_id: 2, path: "" }]);
      expect(readCalls()).toHaveLength(1);
      expect(editor.dirCache().get("")?.status).toBe("loaded");

      // Hiding and showing again does not reload a lane that has already loaded.
      setVisible(false);
      setVisible(true);
      await flush();
      expect(listCalls()).toHaveLength(1);
      dispose();
    });
  });

  it("a lane passed through while hidden still loads when it is selected again with the Editor shown", async () => {
    await createRoot(async (dispose) => {
      const [laneId, setLaneId] = createSignal<number | null>(1);
      const [visible, setVisible] = createSignal(false);
      createEditorStore(fleetStub(laneId), { visible });
      setLaneId(2);
      setVisible(true);
      await flush();
      expect(listCalls()).toEqual([{ lane_id: 2, path: "" }]);

      setLaneId(1);
      await flush();
      expect(listCalls()).toEqual([
        { lane_id: 2, path: "" },
        { lane_id: 1, path: "" },
      ]);
      dispose();
    });
  });

  it("with the Editor shown, selecting a lane loads its root at once, as before", async () => {
    await createRoot(async (dispose) => {
      const [laneId, setLaneId] = createSignal<number | null>(1);
      const [visible] = createSignal(true);
      createEditorStore(fleetStub(laneId), { visible });
      setLaneId(2);
      await flush();
      expect(listCalls()).toEqual([
        { lane_id: 1, path: "" },
        { lane_id: 2, path: "" },
      ]);
      dispose();
    });
  });
});

describe("EditorStore file.list failures", () => {
  it("records the daemon's error message for the folder and retryDir lists it again", async () => {
    const { DaemonRpcError } = await import("../ipc/rpc");
    let fail = true;
    rpcMock.mockImplementation((method: string) => {
      if (method === "file.list") {
        if (fail) {
          return Promise.reject(
            new DaemonRpcError({ code: -32000, message: "This folder is not answering", data: null }),
          );
        }
        return Promise.resolve({ entries: [], truncated: false });
      }
      return Promise.resolve({});
    });
    await createRoot(async (dispose) => {
      const [laneId] = createSignal<number | null>(1);
      const editor = createEditorStore(fleetStub(laneId));
      await flush();
      const root = editor.dirCache().get("");
      expect(root?.status).toBe("error");
      expect(root && root.status === "error" ? root.error.friendly : "").toBe("This folder is not answering");

      fail = false;
      editor.retryDir("");
      await flush();
      expect(editor.dirCache().get("")?.status).toBe("loaded");
      expect(listCalls()).toHaveLength(2);
      dispose();
    });
  });
});
