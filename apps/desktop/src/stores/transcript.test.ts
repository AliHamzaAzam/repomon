import { createRoot, createSignal } from "solid-js";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { DaemonEvent } from "../ipc/rpc";
import { daemonCall, subscribeDaemon } from "../ipc/rpc";
import { markChatLatency } from "../ipc/chatLatency";
import { getCachedTranscriptPage, resetTranscriptCacheForTests } from "./transcriptCache";
import { WATCH_RETRY_DELAYS_MS, createTranscript, isUnresolvedIdentity, orderRows, transcriptRow, type ConversationRow } from "./transcript";
import { noteConnectionEpoch, resetConnectionEpochForTests } from "./connectionEpoch";

vi.mock("../ipc/rpc", () => ({ daemonCall: vi.fn(), subscribeDaemon: vi.fn() }));
vi.mock("../ipc/chatLatency", () => ({ markChatLatency: vi.fn() }));

beforeEach(() => { resetTranscriptCacheForTests(); resetConnectionEpochForTests(); vi.mocked(markChatLatency).mockClear(); });

const row = (id: string): ConversationRow => transcriptRow({ id, kind: "assistant", role: "assistant", text: id, at: null }, id);

describe("orderRows", () => {
  it("reseats a row the daemon's order puts earlier than where it happened to arrive", () => {
    // Arrival order put the assistant reply first (its partial showed up before the user row that
    // asked for it landed), but the daemon's order says the user row answers it, so it belongs
    // first - upsert order alone can never fix this, since both rows already exist by the time
    // order disagrees with arrival.
    const current = [row("assistant-1"), row("user-1")];
    const ordered = orderRows(current, ["user-1", "assistant-1"]);
    expect(ordered.map((r) => r.key)).toEqual(["user-1", "assistant-1"]);
  });
  it("keeps already-loaded older rows absent from the window's order as a leading block", () => {
    const current = [row("older-1"), row("older-2"), row("live-1")];
    const ordered = orderRows(current, ["live-1"]);
    expect(ordered.map((r) => r.key)).toEqual(["older-1", "older-2", "live-1"]);
  });
  it("drops ids the order references but the store never received a row for", () => {
    const current = [row("a")];
    expect(orderRows(current, ["ghost", "a"]).map((r) => r.key)).toEqual(["a"]);
  });
  it("keeps a row that drops out of one order snapshot at the position it already occupies", () => {
    // u2 was seated by an earlier order (it's in everLive) but this tick's order omits it - a
    // daemon-side hiccup mid-handoff, not a demotion to older, paged-in history. "Keeps its
    // seated position" means the index it already occupies relative to the rows around it: u2
    // stays between u1 and a1. The stale row starts MID-list because that is the only
    // arrangement that can tell "kept its position" apart from "appended to the end" - and
    // appending is what promoted a Friday message to the newest slot in the operator's Chat.
    const current = [row("u1"), row("u2"), row("a1")];
    const ordered = orderRows(current, ["u1", "a1"], new Set(["u1", "a1", "u2"]));
    expect(ordered.map((r) => r.key)).toEqual(["u1", "u2", "a1"]);
  });
  it("seats a stale row after the leading block it already followed, without merging into it", () => {
    // Two rows order has never named: older-1 is paged-in history (leading), stale-1 dropped out
    // of an order that once carried it. They are different classes and must not collapse into
    // one block - stale-1 stays where it sits, below older-1 and above live-1.
    const current = [row("older-1"), row("stale-1"), row("live-1")];
    const ordered = orderRows(current, ["live-1"], new Set(["live-1", "stale-1"]));
    expect(ordered.map((r) => r.key)).toEqual(["older-1", "stale-1", "live-1"]);
  });
});

describe("createTranscript, end to end", () => {
  it("uses the daemon's order to seat a delayed user row before the assistant partial it answers", async () => {
    let emit!: (event: DaemonEvent) => void;
    vi.mocked(subscribeDaemon).mockImplementation(async (callback) => { emit = callback; return vi.fn(); });
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on
        ? { items: [{ id: "a1", kind: "assistant", role: "assistant", text: "Answer", at: null }], next_before: null, order: ["a1"] }
        : null;
      return null;
    });
    const { transcript, dispose } = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(transcript.rows().map((r) => r.key)).toEqual(["a1"]);
    emit({
      jsonrpc: "2.0", method: "event.agent.transcript",
      params: { lane_id: 1, window: "lane-1", subscription_id: 1, items: [{ id: "u1", kind: "user", role: "user", text: "Do the thing", at: null }], removed_ids: [], next_before: null, order: ["u1", "a1"] },
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(transcript.rows().map((r) => r.key)).toEqual(["u1", "a1"]);
    dispose();
  });

  it("replaces the input_states snapshot each update and reflects a pending row's own state", async () => {
    let emit!: (event: DaemonEvent) => void;
    vi.mocked(subscribeDaemon).mockImplementation(async (callback) => { emit = callback; return vi.fn(); });
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on
        ? { items: [{ id: "u1", kind: "user", role: "user", text: "Do the thing", at: null, partial: true }], next_before: null, order: ["u1"], input_states: { u1: "queued" } }
        : null;
      return null;
    });
    const { transcript, dispose } = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(transcript.inputStates()).toEqual({ u1: "queued" });
    // Consumption: the daemon upserts the same id, clears partial, and drops it from input_states.
    emit({
      jsonrpc: "2.0", method: "event.agent.transcript",
      params: { lane_id: 1, window: "lane-1", subscription_id: 1, items: [{ id: "u1", kind: "user", role: "user", text: "Do the thing", at: null, partial: false }], removed_ids: [], next_before: null, order: ["u1"], input_states: {} },
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(transcript.inputStates()).toEqual({});
    expect(transcript.rows().find((r) => r.key === "u1")?.item.partial).toBe(false);
    dispose();
  });

  it("does not bump revision for a metadata-only push (round 6 item 1, candidate 4)", async () => {
    // ConversationPane's follow-scroll effect depends on revision alone; a push that only ticks
    // activity or input_states, with no row content and no order change, must not fire it -
    // that is exactly "runs the follow-scroll on every single update, including ones that
    // changed nothing visible."
    let emit!: (event: DaemonEvent) => void;
    vi.mocked(subscribeDaemon).mockImplementation(async (callback) => { emit = callback; return vi.fn(); });
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on
        ? { items: [{ id: "a1", kind: "assistant", role: "assistant", text: "Answer", at: null, partial: true }], next_before: null, order: ["a1"], activity: { verb: "Whisking", elapsed_seconds: 1, token_count: null, thought_seconds: null, model: null, effort: null } }
        : null;
      return null;
    });
    const { transcript, dispose } = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    const before = transcript.revision();
    emit({
      jsonrpc: "2.0", method: "event.agent.transcript",
      params: { lane_id: 1, window: "lane-1", subscription_id: 1, items: [], removed_ids: [], next_before: null, order: ["a1"], activity: { verb: "Whisking", elapsed_seconds: 2, token_count: null, thought_seconds: null, model: null, effort: null } },
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(transcript.activity()?.elapsed_seconds).toBe(2);
    expect(transcript.revision()).toBe(before);
    dispose();
  });

  it("drops a live preview the re-attached watch no longer names instead of seating it beside the durable row that replaced it", async () => {
    // A turn can end without ever writing its durable row - a usage limit, an interrupt, an auth
    // failure, a crash. The daemon stamps `partial = active.then_some(true)`, so the pane preview
    // it leaves behind has `partial` absent and kind "assistant": it matched neither half of the
    // old eviction test (partial, or a transient kind), so it outlived the watch that issued it.
    // The next watch re-sent the same turn under its durable id and both rows rendered - the
    // preview boxed as a pane excerpt, the durable one plain. `live:` is the daemon's namespace
    // for rows that only exist while a watch is attached, and its serial is per-stream, so a
    // watch can never reconcile one it did not issue itself.
    const text = "Hi Kent, checking in. Ready for the next milestone.";
    vi.mocked(subscribeDaemon).mockImplementation(async () => vi.fn());
    const watch = (items: unknown[], order: string[]) => vi.mocked(daemonCall).mockImplementation(async (method, ...args) => (
      method === "agent.transcript_watch" && (args[0] as { on: boolean }).on ? { items, next_before: null, order } as never : null
    ));
    watch([
      { id: "u1", kind: "user", role: "user", text: "Status?", at: null },
      { id: "live:7", kind: "assistant", role: "assistant", text, at: null },
    ], ["u1", "live:7"]);
    const first = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(first.transcript.rows().map((r) => r.key)).toEqual(["u1", "live:7"]);
    first.dispose();
    // The next watch issues its own stream: the same turn, now durable, under an id of its own.
    watch([
      { id: "u1", kind: "user", role: "user", text: "Status?", at: null },
      { id: "claude:abc", kind: "assistant", role: "assistant", text, at: null },
    ], ["u1", "claude:abc"]);
    const second = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(second.transcript.rows().map((r) => r.key)).toEqual(["u1", "claude:abc"]);
    second.dispose();
  });

  it("keeps both copies of a prompt the operator sent twice, and any live row the watch still names", async () => {
    // The eviction above keys on the daemon's ephemeral id namespace, never on rendered text.
    // Two identical prompts are two real turns, and a live row the current order still names is
    // simply the turn in flight - neither may be collapsed away.
    vi.mocked(subscribeDaemon).mockImplementation(async () => vi.fn());
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => (
      method === "agent.transcript_watch" && (args[0] as { on: boolean }).on ? {
        items: [
          { id: "u1", kind: "user", role: "user", text: "retry the build", at: null },
          { id: "u2", kind: "user", role: "user", text: "retry the build", at: null },
          { id: "live:3", kind: "assistant", role: "assistant", text: "On it.", at: null, partial: true },
        ], next_before: null, order: ["u1", "u2", "live:3"],
      } as never : null
    ));
    const { transcript, dispose } = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(transcript.rows().map((r) => r.key)).toEqual(["u1", "u2", "live:3"]);
    expect(transcript.rows().filter((r) => r.item.text === "retry the build")).toHaveLength(2);
    dispose();
  });

  it("caches the loaded page under its watch identity and paints a later mount of the exact same identity from it", async () => {
    vi.mocked(subscribeDaemon).mockImplementation(async () => vi.fn());
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => (method === "agent.transcript_watch" && (args[0] as { on: boolean }).on
      ? { items: [{ id: "a1", kind: "assistant", role: "assistant", text: "Answer", at: null }], next_before: 40, older_message_count: 12 }
      : null));
    const first = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(first.transcript.rows().map((r) => r.key)).toEqual(["a1"]);
    const cached = getCachedTranscriptPage(JSON.stringify({ lane_id: 1, window: "lane-1" }));
    expect(cached?.rows.map((r) => r.key)).toEqual(["a1"]);
    expect(cached?.nextBefore).toBe(40);
    first.dispose();
    // A never-resolving watch on the fresh instance proves the paint came from the cache, not
    // from this mount's own (still pending) network round trip.
    vi.mocked(daemonCall).mockImplementation(() => new Promise(() => {}));
    const second = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    expect(second.transcript.rows().map((r) => r.key)).toEqual(["a1"]);
    expect(second.transcript.nextBefore()).toBe(40);
    second.dispose();
  });

  it("never seeds a different identity's cached history, and a window whose identity the daemon cannot resolve falls back to its own live pane excerpt with no history and no hard error", async () => {
    vi.mocked(subscribeDaemon).mockImplementation(async () => vi.fn());
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") {
        const params = args[0] as { on: boolean; window: string };
        if (!params.on) return null;
        if (params.window === "lane-2/1") return { items: [{ id: "other", kind: "assistant", role: "assistant", text: "Other agent's reply", at: null }], next_before: null };
        // The daemon rejects an unresolvable identity as JSON-RPC invalid params, and that code
        // is what tells this failure apart from a timeout.
        throw Object.assign(new Error("session_id does not belong to window lane-2/2; omit session_id to address this window"), { code: -32602 });
      }
      if (method === "agent.capture") return { content: "$ codex\nWaiting for input.\n› " };
      return null;
    });
    const other = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 2, window: "lane-2/1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(other.transcript.rows().map((r) => r.key)).toEqual(["other"]);
    other.dispose();
    const unresolved = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 2, window: "lane-2/2", session_id: "stale-session" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(unresolved.transcript.error()).toBeNull();
    expect(unresolved.transcript.rows().map((r) => r.item.text)).toEqual(["$ codex\nWaiting for input.\n› "]);
    expect(unresolved.transcript.rows().every((r) => r.paneExcerpt)).toBe(true);
    unresolved.dispose();
  });
});

describe("chat-mode first-open latency breakdown (round 9)", () => {
  it("marks pane_mount, subscribe_daemon_resolved, and both transcript_watch marks, in order, for a genuinely new pane", async () => {
    vi.mocked(subscribeDaemon).mockImplementation(async () => vi.fn());
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on
        ? { items: [{ id: "a1", kind: "assistant", role: "assistant", text: "Answer", at: null }], next_before: null }
        : null;
      return null;
    });
    const { dispose } = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 9, window: "lane-9" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    const labels = vi.mocked(markChatLatency).mock.calls.map(([label]) => label);
    expect(labels).toEqual(["pane_mount", "subscribe_daemon_resolved", "transcript_watch_issued", "transcript_watch_resolved"]);
    for (const call of vi.mocked(markChatLatency).mock.calls) {
      expect(call[1]).toEqual({ lane_id: 9, window: "lane-9" });
    }
    const resolvedCall = vi.mocked(markChatLatency).mock.calls.find(([label]) => label === "transcript_watch_resolved")!;
    expect(typeof resolvedCall[2]).toBe("number");
    dispose();
  });

  it("does not mark pane_mount again when the effect re-runs for the same retained identity", async () => {
    vi.mocked(subscribeDaemon).mockImplementation(async () => vi.fn());
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => (
      method === "agent.transcript_watch" && (args[0] as { on: boolean }).on ? { items: [], next_before: null } : null
    ));
    const [trigger, setTrigger] = createSignal(0);
    // Reads a signal but always returns the same logical identity, so the effect re-runs
    // (something a reconnect can genuinely do) without this being a new pane.
    const target = () => { trigger(); return { lane_id: 9, window: "lane-9" }; };
    const { dispose } = createRoot((dispose) => ({ transcript: createTranscript(target), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(vi.mocked(markChatLatency).mock.calls.map(([label]) => label)).toContain("pane_mount");
    vi.mocked(markChatLatency).mockClear();
    setTrigger(1);
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(vi.mocked(markChatLatency).mock.calls.map(([label]) => label)).not.toContain("pane_mount");
    dispose();
  });
});

describe("a watch that fails without saying anything about the conversation", () => {
  const identity = JSON.stringify({ lane_id: 1, window: "lane-1" });
  const answer = (id: string, text = id) => ({ id, kind: "assistant", role: "assistant", text, at: null });
  const timeout = () => new Error("request 'agent.transcript_watch' timed out");
  const settle = async () => { await vi.advanceTimersByTimeAsync(0); await vi.advanceTimersByTimeAsync(0); };

  /// A pane whose watch the test scripts call by call, and that can be hidden and shown again
  /// the way a warm pane is.
  function pane(watch: () => Promise<unknown>) {
    const watchCalls = { on: 0 };
    vi.mocked(daemonCall).mockClear();
    vi.mocked(subscribeDaemon).mockImplementation(async () => vi.fn());
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") {
        if (!(args[0] as { on: boolean }).on) return null;
        watchCalls.on += 1;
        return watch() as never;
      }
      if (method === "agent.capture") return { content: "$ pane excerpt" } as never;
      return null;
    });
    return createRoot((dispose) => {
      const [shown, setShown] = createSignal(true);
      const transcript = createTranscript(() => (shown() ? { lane_id: 1, window: "lane-1" } : null));
      return { transcript, setShown, dispose, watchCalls };
    });
  }

  it("tells an unresolvable identity apart from every other failure by the daemon's code", () => {
    expect(isUnresolvedIdentity(Object.assign(new Error("session_id does not belong to window"), { code: -32602 }))).toBe(true);
    expect(isUnresolvedIdentity({ code: -32602, message: "lane not found", data: null })).toBe(true);
    expect(isUnresolvedIdentity(timeout())).toBe(false);
    expect(isUnresolvedIdentity(Object.assign(new Error("daemon connection is still starting"), { code: -32098 }))).toBe(false);
    expect(isUnresolvedIdentity(Object.assign(new Error("request timed out"), { code: -32000 }))).toBe(false);
    expect(isUnresolvedIdentity("timed out")).toBe(false);
  });

  it("keeps the loaded rows and the cached page through a timeout, then retries until the watch answers", async () => {
    vi.useFakeTimers();
    const script: Array<() => Promise<unknown>> = [async () => ({ items: [answer("a1"), answer("a2")], next_before: 40 })];
    const view = pane(() => (script.shift() ?? (async () => { throw timeout(); }))());
    try {
      await settle();
      expect(view.transcript.rows().map((r) => r.key)).toEqual(["a1", "a2"]);

      // The pane is hidden and shown again; the re-attach times out on a busy daemon.
      view.setShown(false);
      await settle();
      view.setShown(true);
      await settle();
      expect(view.watchCalls.on).toBe(2);
      // Nothing is taken off the screen, and no pane excerpt replaces the conversation.
      expect(view.transcript.rows().map((r) => r.key)).toEqual(["a1", "a2"]);
      expect(view.transcript.rows().some((r) => r.paneExcerpt)).toBe(false);
      expect(view.transcript.error()).toBeNull();
      expect(view.transcript.retrying()).toBe(true);
      expect(view.transcript.loading()).toBe(false);
      expect(vi.mocked(daemonCall).mock.calls.some(([method]) => method === "agent.capture")).toBe(false);
      expect(getCachedTranscriptPage(identity)?.rows.map((r) => r.key)).toEqual(["a1", "a2"]);
      expect(getCachedTranscriptPage(identity)?.nextBefore).toBe(40);

      // Still failing: the wait grows instead of hammering the daemon.
      await vi.advanceTimersByTimeAsync(WATCH_RETRY_DELAYS_MS[0]);
      expect(view.watchCalls.on).toBe(3);
      await vi.advanceTimersByTimeAsync(WATCH_RETRY_DELAYS_MS[0]);
      expect(view.watchCalls.on).toBe(3);
      await vi.advanceTimersByTimeAsync(WATCH_RETRY_DELAYS_MS[1] - WATCH_RETRY_DELAYS_MS[0]);
      expect(view.watchCalls.on).toBe(4);
      expect(view.transcript.rows().map((r) => r.key)).toEqual(["a1", "a2"]);

      // The daemon answers: the fresh page is seated and the pane is live again.
      script.push(async () => ({ items: [answer("a1"), answer("a2"), answer("a3")], next_before: 40 }));
      await vi.advanceTimersByTimeAsync(WATCH_RETRY_DELAYS_MS[2]);
      expect(view.transcript.rows().map((r) => r.key)).toEqual(["a1", "a2", "a3"]);
      expect(view.transcript.retrying()).toBe(false);
      expect(view.transcript.error()).toBeNull();
      expect(getCachedTranscriptPage(identity)?.rows.map((r) => r.key)).toEqual(["a1", "a2", "a3"]);
    } finally { view.dispose(); vi.useRealTimers(); }
  });

  it("says why an empty pane is empty while it keeps trying, and clears that once it has rows", async () => {
    vi.useFakeTimers();
    const script: Array<() => Promise<unknown>> = [async () => { throw timeout(); }];
    const view = pane(() => (script.shift() ?? (async () => ({ items: [answer("a1")], next_before: null })))());
    try {
      await settle();
      expect(view.transcript.rows()).toHaveLength(0);
      expect(view.transcript.error()).toMatch(/timed out/);
      expect(view.transcript.loading()).toBe(true);
      expect(view.transcript.retrying()).toBe(true);

      await vi.advanceTimersByTimeAsync(WATCH_RETRY_DELAYS_MS[0]);
      expect(view.transcript.rows().map((r) => r.key)).toEqual(["a1"]);
      expect(view.transcript.error()).toBeNull();
      expect(view.transcript.loading()).toBe(false);
      expect(view.transcript.retrying()).toBe(false);
    } finally { view.dispose(); vi.useRealTimers(); }
  });

  it("stops retrying once the pane goes away", async () => {
    vi.useFakeTimers();
    const view = pane(async () => { throw timeout(); });
    try {
      await settle();
      expect(view.watchCalls.on).toBe(1);
      view.dispose();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(view.watchCalls.on).toBe(1);
    } finally { vi.useRealTimers(); }
  });

  it("never lets the pane excerpt shown for an unresolvable identity replace the cached page", async () => {
    vi.useFakeTimers();
    const script: Array<() => Promise<unknown>> = [async () => ({ items: [answer("a1")], next_before: 40 })];
    const view = pane(() => (script.shift() ?? (async () => { throw Object.assign(new Error("window does not belong to lane_id"), { code: -32602 }); }))());
    try {
      await settle();
      expect(getCachedTranscriptPage(identity)?.rows.map((r) => r.key)).toEqual(["a1"]);

      view.setShown(false);
      await settle();
      view.setShown(true);
      await settle();
      // The excerpt is what this window can honestly show now...
      expect(view.transcript.rows().every((r) => r.paneExcerpt)).toBe(true);
      expect(view.transcript.rows().map((r) => r.item.text)).toEqual(["$ pane excerpt"]);
      expect(view.transcript.error()).toBeNull();
      expect(view.transcript.retrying()).toBe(false);
      // ...but the real page stays in the cache for the next time the identity resolves.
      expect(getCachedTranscriptPage(identity)?.rows.map((r) => r.key)).toEqual(["a1"]);
    } finally { view.dispose(); vi.useRealTimers(); }
  });

  it("takes a fresh page when the native forwarder reports dropped events, and when the connection was re-established", async () => {
    vi.useFakeTimers();
    let emit!: (event: DaemonEvent) => void;
    let page = { items: [answer("a1")], next_before: null as number | null };
    const view = pane(async () => page);
    vi.mocked(subscribeDaemon).mockImplementation(async (callback) => { emit = callback; return vi.fn(); });
    try {
      // The pane above subscribed before the mock was replaced; remount so `emit` is captured.
      view.setShown(false);
      await settle();
      view.setShown(true);
      await settle();
      const before = view.watchCalls.on;

      page = { items: [answer("a1"), answer("a2", "written while events were dropped")], next_before: null };
      emit({ jsonrpc: "2.0", method: "event.client.lagged", params: {} });
      await settle();
      expect(view.watchCalls.on).toBe(before + 1);
      expect(view.transcript.rows().map((r) => r.key)).toEqual(["a1", "a2"]);

      // The first epoch seen is a baseline, not a reconnect.
      noteConnectionEpoch(4);
      await settle();
      expect(view.watchCalls.on).toBe(before + 1);

      page = { items: [answer("a1"), answer("a2"), answer("a3", "written during the reconnect")], next_before: null };
      noteConnectionEpoch(5);
      await settle();
      expect(view.watchCalls.on).toBe(before + 2);
      expect(view.transcript.rows().map((r) => r.key)).toEqual(["a1", "a2", "a3"]);
    } finally { view.dispose(); vi.useRealTimers(); }
  });
});

describe("what reaches the transcript cache, and when", () => {
  const identity = JSON.stringify({ lane_id: 1, window: "lane-1" });

  it("does not rewrite the cached page for a streamed text update, and saves the final text on teardown", async () => {
    let emit!: (event: DaemonEvent) => void;
    vi.mocked(subscribeDaemon).mockImplementation(async (callback) => { emit = callback; return vi.fn(); });
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => (method === "agent.transcript_watch" && (args[0] as { on: boolean }).on
      ? { items: [{ id: "a1", kind: "assistant", role: "assistant", text: "Wri", at: null, partial: true }], next_before: null, order: ["a1"] } as never
      : null));
    const token = (text: string, extra: object[] = [], order = ["a1"]) => emit({
      jsonrpc: "2.0", method: "event.agent.transcript",
      params: { lane_id: 1, window: "lane-1", subscription_id: 1, items: [{ id: "a1", kind: "assistant", role: "assistant", text, at: null, partial: true }, ...extra], removed_ids: [], next_before: null, order },
    });
    const view = createRoot((dispose) => ({ transcript: createTranscript(() => ({ lane_id: 1, window: "lane-1" })), dispose }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await new Promise((resolve) => setTimeout(resolve, 0));
    const seated = getCachedTranscriptPage(identity);
    expect(seated?.rows.map((r) => r.item.text)).toEqual(["Wri"]);

    // A reply streaming in: the store follows every token, the cache is left alone.
    token("Writ");
    token("Writing");
    token("Writing the answer");
    expect(view.transcript.rows()[0].item.text).toBe("Writing the answer");
    expect(getCachedTranscriptPage(identity)).toBe(seated);

    // A new row is a structural change: the cache is brought up to date, text included.
    token("Writing the answer", [{ id: "t1", kind: "tool_call", role: "tools", text: "ran", at: null, name: "exec" }], ["a1", "t1"]);
    expect(getCachedTranscriptPage(identity)?.rows.map((r) => r.item.text)).toEqual(["Writing the answer", "ran"]);

    token("Writing the answer, finished", [], ["a1", "t1"]);
    expect(getCachedTranscriptPage(identity)?.rows[0].item.text).toBe("Writing the answer");
    view.dispose();
    // Tearing the watch down saves what was last on screen for the next mount.
    expect(getCachedTranscriptPage(identity)?.rows[0].item.text).toBe("Writing the answer, finished");
  });
});
