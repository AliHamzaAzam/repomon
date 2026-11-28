import { createEffect, createSignal, on, onCleanup } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import type { TranscriptItem } from "../bindings";
import { daemonCall, subscribeDaemon, type ActivitySnapshot, type DaemonEvent, type TranscriptPage, type TranscriptTarget, type TranscriptUpdate } from "../ipc/rpc";
import { getCachedTranscriptPage, setCachedTranscriptPage } from "./transcriptCache";
import { connectionEpoch } from "./connectionEpoch";
import { markChatLatency } from "../ipc/chatLatency";

/// JSON-RPC "invalid params": how the daemon says this window's transcript identity cannot be
/// resolved (a session id that no longer matches the window, a window outside the lane). It is
/// the one failure the live-pane excerpt below is the right answer to. Read off the error's
/// `code` rather than its class, so a rejection that crossed the IPC boundary as a plain object
/// is recognised too.
const INVALID_PARAMS = -32602;
export function isUnresolvedIdentity(cause: unknown): boolean {
  return typeof cause === "object" && cause !== null && (cause as { code?: unknown }).code === INVALID_PARAMS;
}

/// The watch answered, but with no page at all. Not a transport failure, so not retried.
class MissingPageError extends Error {}

/// How long to wait before asking for the watch again after a failure that says nothing about
/// the conversation itself: a timeout, a dropped connection, a daemon still starting.
export const WATCH_RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000, 15_000];

export interface ConversationRow { key: string; item: TranscriptItem; fallback: boolean; paneExcerpt?: boolean }
const KINDS = new Set(["user", "assistant", "tool_call", "dialog", "status", "terminal_block", "mail"]);

export function transcriptRow(value: unknown, fallbackKey: string): ConversationRow {
  const raw = value && typeof value === "object" ? value as Record<string, unknown> : {};
  const key = typeof raw.id === "string" && raw.id ? raw.id : fallbackKey;
  const text = typeof raw.text === "string" ? raw.text : typeof value === "string" ? value : JSON.stringify(value) ?? String(value);
  const kind = raw.kind ?? (raw.role === "user" || raw.role === "assistant" ? raw.role : "terminal_block");
  const malformed = typeof raw.text !== "string" || typeof kind !== "string" || !KINDS.has(kind)
    || ["name", "model", "input_summary", "result_summary", "diff", "status_kind"].some((field) => raw[field] != null && typeof raw[field] !== "string")
    || (raw.mail != null && (typeof raw.mail !== "object" || typeof (raw.mail as Record<string, unknown>).id !== "string" || typeof (raw.mail as Record<string, unknown>).sender !== "string"))
    || (raw.cost_usd != null && (typeof raw.cost_usd !== "number" || !Number.isFinite(raw.cost_usd)))
    || (raw.partial != null && typeof raw.partial !== "boolean")
    || (raw.status != null && !["running", "ok", "error"].includes(String(raw.status)));
  if (malformed) return { key, fallback: true, item: { role: "tools", kind: "terminal_block", text, at: null } };
  return { key, fallback: kind === "terminal_block", paneExcerpt: raw.kind === "terminal_block" && (raw.partial === true || key.startsWith("pane:")), item: { ...(value as TranscriptItem), text, kind: kind as string } };
}

export function mergeTranscript(current: ConversationRow[], incoming: ConversationRow[], removed: string[] = [], prepend = false): ConversationRow[] {
  const deleted = new Set(removed);
  const updates = new Map(incoming.map((row) => [row.key, row]));
  const known = new Set(current.map((row) => row.key));
  const kept = current.filter((row) => !deleted.has(row.key)).map((row) => prepend ? row : updates.get(row.key) ?? row);
  const added = [...updates.values()].filter((row) => !known.has(row.key) && !deleted.has(row.key));
  return prepend ? [...added, ...kept] : [...kept, ...added];
}

// The daemon's authoritative window order: place every id in `order`, in that sequence, as a
// suffix after whatever loaded (older-page) rows are absent from it. Never a timestamp sort -
// ordered upserts alone can't seat a newly-ingested user row before an assistant partial that
// answered it, since the partial kept an earlier arrival slot; `order` is what can.
// `everLive` distinguishes a row order has never mentioned (genuinely older, paged-in history -
// belongs leading) from one that dropped out of this one order snapshot after previously being in
// it (a daemon-side hiccup mid-turn, e.g. a pending input handed off between representations) -
// the latter keeps its seated position instead of jumping back above already-settled history.
export function orderRows(rows: ConversationRow[], order: string[], everLive?: ReadonlySet<string>): ConversationRow[] {
  const byId = new Map(rows.map((row) => [row.key, row]));
  const inOrder = new Set(order);
  const isStale = (row: ConversationRow) => !inOrder.has(row.key) && !!everLive?.has(row.key);
  const seated = rows.filter((row) => !inOrder.has(row.key) && !isStale(row));
  for (const id of order) { const row = byId.get(id); if (row) seated.push(row); }
  // Seated position means the index it already occupies, so put each stale row back directly
  // below the nearest row above it that survived into `seated` (the head, when none did).
  // Appending them instead would hand a row the daemon momentarily stopped naming the newest
  // slot in the window - the exact jump this branch exists to prevent.
  for (const [index, row] of rows.entries()) {
    if (!isStale(row)) continue;
    let anchor = -1;
    for (let above = index - 1; above >= 0 && anchor < 0; above--) anchor = seated.findIndex((seat) => seat.key === rows[above].key);
    seated.splice(anchor + 1, 0, row);
  }
  return seated;
}

/// One watch per mounted pane. Reconciliation keeps Solid's row proxies and DOM nodes alive
/// across partial/final upserts. The latest-page cursor never overwrites an older page cursor.
export function createTranscript(target: () => TranscriptTarget | null) {
  const [state, setState] = createStore<{ rows: ConversationRow[] }>({ rows: [] });
  const [nextBefore, setNextBefore] = createSignal<number | null>(null);
  const [remaining, setRemaining] = createSignal<number | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [revision, setRevision] = createSignal(0);
  const [pagedOnce, setPagedOnce] = createSignal(false);
  const [activity, setActivity] = createSignal<ActivitySnapshot | null>(null);
  const [inputStates, setInputStates] = createSignal<Record<string, "sent" | "queued" | "consumed" | "delivered">>({});
  // True while the watch is being re-established after a transient failure. The rows already
  // loaded stay on screen through it.
  const [retrying, setRetrying] = createSignal(false);
  // False while the rows are the live-pane excerpt standing in for an unresolvable identity: that
  // stand-in must never replace the real page cached for this identity.
  let cacheable = true;
  // Re-establishes the active pane's watch; set by the effect below while a pane is subscribed.
  let rewatchActive: (() => void) | undefined;
  let epoch = 0;
  let paged = false;
  let historyTarget = "";
  let lifecycle: Promise<void> = Promise.resolve();
  // Mirrors state.rows' key -> index so a pure upsert (every incoming key already present, no
  // removals, no prepend, no order change - the common case for a streamed partial/final delta)
  // can patch just the changed rows in place instead of rebuilding and re-diffing the whole
  // loaded history on every token. Structural changes (paging, removal, a brand new row, or the
  // daemon's order actually moving something) still rebuild fully below and refresh this index;
  // those happen far less often than a streamed content update.
  let indexByKey = new Map<string, number>();
  const rebuildIndex = () => { indexByKey = new Map(state.rows.map((row, i) => [row.key, i])); };
  let lastOrderKey: string | undefined;
  const orderKeyOf = (order: string[]) => order.join(" ");
  // Every id this pane's live watch has ever placed in an `order` array - see orderRows' `everLive`
  // param. Reset alongside lastOrderKey whenever the pane identity changes.
  let seenInOrder = new Set<string>();

  // Whether the last `apply` added, removed or moved a row, as opposed to rewriting the text of
  // rows already seated. Read by the caller that decides whether the cached page needs rewriting.
  let lastApplyStructural = false;
  const apply = (rows: ConversationRow[], removed: string[] = [], prepend = false, order?: string[]): boolean => {
    const structural = prepend || removed.length > 0 || rows.some((row) => !indexByKey.has(row.key));
    lastApplyStructural = structural;
    // A metadata-only push (activity or input_states ticking with no row content changed) calls
    // apply([]) with an unchanged order; skip the revision bump so the follow-scroll effect below
    // does not run on updates that changed nothing visible - it depends on revision alone.
    let changed = rows.length > 0 || removed.length > 0;
    if (structural) {
      let merged = mergeTranscript([...state.rows], rows, removed, prepend);
      if (order && !prepend) {
        for (const id of order) seenInOrder.add(id);
        merged = orderRows(merged, order, seenInOrder);
        lastOrderKey = orderKeyOf(order);
      }
      setState("rows", reconcile(merged, { key: "key" }));
      rebuildIndex();
    } else {
      for (const row of rows) setState("rows", indexByKey.get(row.key)!, reconcile(row));
      if (order) {
        const key = orderKeyOf(order);
        if (key !== lastOrderKey) {
          for (const id of order) seenInOrder.add(id);
          setState("rows", reconcile(orderRows([...state.rows], order, seenInOrder), { key: "key" }));
          rebuildIndex();
          changed = true;
          lastApplyStructural = true;
        }
        lastOrderKey = key;
      }
    }
    if (changed) setRevision((n) => n + 1);
    return changed;
  };
  // Snapshots the loaded page under the identity currently active, so a future mount of this
  // exact (lane, window, session, kind) can paint from it immediately instead of blanking out
  // while its own watch re-attaches. Read by `getCachedTranscriptPage` on the next fresh mount.
  const persistPage = () => {
    if (!historyTarget || !cacheable) return;
    // Plain copies, not the store's own reactive proxies: this snapshot outlives the store that
    // produced it (read back by a future, unrelated `createTranscript` instance), so it must not
    // carry a reference into this one's reactivity graph.
    const rows = state.rows.map((row) => ({ key: row.key, fallback: row.fallback, paneExcerpt: row.paneExcerpt, item: { ...row.item } }));
    setCachedTranscriptPage(historyTarget, { rows, nextBefore: nextBefore(), remaining: remaining() });
  };
  // The daemon could not resolve this window's transcript identity (e.g. a session id that no
  // longer matches the window's current occupant). Rather than a permanent error banner, fall
  // back to the same live-pane-excerpt device already used for kinds with no transcript source:
  // one collapsed terminal_block row built from a fresh capture, replacing whatever rows were
  // showing (including anything seeded from a stale cache entry) so the pane never shows another
  // agent's history under this window's name. Returns null when the capture itself also fails,
  // leaving the caller to report the original error.
  async function captureFallbackRow(params: TranscriptTarget): Promise<ConversationRow | null> {
    try {
      const capture = await daemonCall("agent.capture", { lane_id: params.lane_id, window: params.window });
      if (!capture?.content) return null;
      const key = `pane:${params.lane_id}:${params.window ?? ""}`;
      return transcriptRow({ id: key, kind: "terminal_block", role: "tools", text: capture.content, at: null }, key);
    } catch {
      return null;
    }
  }

  createEffect(() => {
    const params = target();
    const run = ++epoch;
    if (!params) return;
    let disposed = false;
    let unsubscribe: (() => void) | undefined;
    let initialized = false;
    let attempt = 0;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    let rewatchQueued = false;
    const buffered: TranscriptUpdate[] = [];
    const identity = JSON.stringify(params);
    const retained = historyTarget === identity;
    if (!retained) {
      // Chat-mode first-open latency breakdown (round 9): a genuinely new pane identity, not a
      // reconnect retry of one already open.
      markChatLatency("pane_mount", params);
      historyTarget = identity;
      paged = false;
      cacheable = true;
      // A pane opened for the first time this mount still might not be the first time this exact
      // identity was ever watched this session - paint from what it last showed while the watch
      // re-attaches, instead of the blank "Opening conversation…" wait.
      const cachedPage = getCachedTranscriptPage(identity);
      setState("rows", cachedPage?.rows ?? []);
      indexByKey = new Map((cachedPage?.rows ?? []).map((row, i) => [row.key, i]));
      lastOrderKey = undefined;
      seenInOrder = new Set();
      setNextBefore(cachedPage?.nextBefore ?? null);
      setRemaining(cachedPage?.remaining ?? null);
      setPagedOnce(false);
      setActivity(null);
      setInputStates({});
    }
    setLoading(true);
    setError(null);
    setRetrying(false);
    const stale = () => disposed || run !== epoch;
    const queue = (step: () => Promise<void>) => { lifecycle = lifecycle.catch(() => undefined).then(step); };
    const update = (value: TranscriptUpdate) => {
      const changed = apply(value.items.map((item, index) => transcriptRow(item, `event:${run}:${index}`)), value.removed_ids, false, value.order);
      if (!paged) { setNextBefore(value.next_before); setRemaining(value.older_message_count ?? null); }
      if (value.activity !== undefined) setActivity(value.activity);
      if (value.input_states !== undefined) setInputStates(value.input_states);
      // A streamed reply upserts one row per token. Copying every loaded row into the cache
      // each time made a long conversation cost a full pass per token; the cache is rewritten
      // when the set or order of rows changes, and once more when this watch is torn down.
      if (changed && lastApplyStructural) persistPage();
    };
    const flushBuffered = () => {
      initialized = true;
      buffered.splice(0).forEach(update);
    };
    // Seat the page a watch (first, retried or re-established) answered with.
    const seat = (page: TranscriptPage) => {
      const incoming = page.items.map((item, index) => transcriptRow(item, `page:latest:${index}`));
      const present = new Set(incoming.map((row) => row.key));
      // Rows this re-attached watch no longer carries. `live:` is the daemon's namespace for
      // rows that exist only while a watch is attached (pane previews, turn/working status,
      // dialogs) and its serial is per-stream, so a watch can never reconcile one it did not
      // issue. Testing `partial` and the transient kinds alone missed a preview whose turn
      // ended without a durable row - a usage limit, interrupt or crash all leave `partial`
      // cleared - which then sat beside the durable row the next watch seated for that turn.
      const staleLive = state.rows.filter((row) => !present.has(row.key) && (row.key.startsWith("live:") || row.item.partial || ["status", "dialog", "terminal_block"].includes(row.item.kind ?? ""))).map((row) => row.key);
      cacheable = true;
      apply(incoming, staleLive, false, page.order);
      if (!paged) { setNextBefore(page.next_before); setRemaining(page.older_message_count ?? null); }
      if (page.activity !== undefined) setActivity(page.activity);
      if (page.input_states !== undefined) setInputStates(page.input_states);
      flushBuffered();
      persistPage();
      setRevision((n) => n + 1);
    };
    // A failure that says nothing about the conversation (a timeout, a dropped connection, a
    // daemon still starting): keep every loaded row, say why only when there is nothing to
    // read, and ask again later. The loaded page and its cache entry are left exactly as they
    // are.
    const retryLater = (cause: unknown) => {
      attempt += 1;
      const empty = state.rows.length === 0;
      setError(empty ? (cause instanceof Error ? cause.message : String(cause)) : null);
      setLoading(empty);
      setRetrying(true);
      const delay = WATCH_RETRY_DELAYS_MS[Math.min(attempt, WATCH_RETRY_DELAYS_MS.length) - 1];
      retryTimer = setTimeout(() => { retryTimer = undefined; queue(open); }, delay);
    };
    const onEvent = (event: DaemonEvent) => {
      if (disposed) return;
      // The native forwarder dropped events for this webview: deltas may be missing, so take a
      // fresh page rather than trust the rows on screen.
      if (event.method === "event.client.lagged") { rewatch(); return; }
      if (event.method !== "event.agent.transcript") return;
      const value = event.params as TranscriptUpdate;
      if (!value || value.lane_id !== params.lane_id || value.window !== params.window || !Array.isArray(value.items)) return;
      if (!initialized) buffered.push(value); else update(value);
    };
    const open = async (): Promise<void> => {
      if (stale()) return;
      try {
        if (!unsubscribe) {
          // Chat-mode first-open latency breakdown (round 9): timestamps either side of the two
          // calls this pane's first content is gated behind, plus the moment each resolves.
          const subscribeStart = performance.now();
          const stop = await subscribeDaemon(onEvent);
          markChatLatency("subscribe_daemon_resolved", params, performance.now() - subscribeStart);
          if (disposed) { stop(); return; }
          unsubscribe = stop;
        }
        markChatLatency("transcript_watch_issued", params);
        const watchStart = performance.now();
        const page = await daemonCall("agent.transcript_watch", { ...params, on: true });
        markChatLatency("transcript_watch_resolved", params, performance.now() - watchStart);
        if (stale()) return;
        if (!page) throw new MissingPageError("The transcript watch returned no page. Open terminal or retry.");
        seat(page);
        attempt = 0;
        setError(null);
        setRetrying(false);
        setLoading(false);
      } catch (cause) {
        if (stale()) return;
        if (!isUnresolvedIdentity(cause) && !(cause instanceof MissingPageError)) { retryLater(cause); return; }
        // The daemon could not resolve this window's identity (e.g. a stale session id). Show
        // this window's own live pane content instead of a hard error or another agent's
        // cached history, and never surface the error banner when that fallback succeeds.
        const fallback = await captureFallbackRow(params);
        if (stale()) return;
        setRetrying(false);
        setLoading(false);
        if (!fallback) { setError(cause instanceof Error ? cause.message : String(cause)); return; }
        cacheable = false;
        apply([fallback], state.rows.map((row) => row.key), false);
        setNextBefore(null);
        setRemaining(null);
        flushBuffered();
        setRevision((n) => n + 1);
      }
    };
    // Ask the daemon for the watch again without dropping anything: used when events were lost
    // or the connection was re-established underneath a pane that is already showing rows.
    const rewatch = () => {
      if (stale() || rewatchQueued || retryTimer !== undefined) return;
      rewatchQueued = true;
      queue(async () => { rewatchQueued = false; await open(); });
    };
    rewatchActive = rewatch;
    queue(open);
    onCleanup(() => {
      // The text streamed since the last structural change is only in the store: save it so the
      // next mount of this identity paints what was last on screen.
      if (initialized && run === epoch) persistPage();
      disposed = true;
      if (rewatchActive === rewatch) rewatchActive = undefined;
      if (retryTimer !== undefined) clearTimeout(retryTimer);
      unsubscribe?.();
      // Queue stop after a pending start, before the next activation of this same pane.
      lifecycle = lifecycle.catch(() => undefined).then(async () => {
        unsubscribe?.();
        await daemonCall("agent.transcript_watch", { lane_id: params.lane_id, window: params.window, on: false }).catch(() => undefined);
      });
    });
  });

  // The shared daemon connection was re-established: the native client replayed this watch
  // without reading its reply, so whatever was written in the gap is not on screen yet.
  // The first epoch seen is only a baseline.
  createEffect(on(connectionEpoch, (current, previous) => {
    if (previous !== undefined && current !== previous) rewatchActive?.();
  }, { defer: true }));

  async function loadOlder() {
    const params = target();
    const before = nextBefore();
    if (!params || before === null || loading()) return;
    const run = epoch;
    setLoading(true);
    setError(null);
    try {
      const page = await daemonCall("agent.transcript_page", { ...params, before });
      if (run !== epoch) return;
      paged = true;
      setPagedOnce(true);
      const rows = page.items.map((item, index) => transcriptRow(item, `page:${before}:${index}`));
      const ordered = page.order ? orderRows(rows, page.order) : rows;
      apply(ordered, page.removed_ids ?? [], true);
      setNextBefore(page.next_before);
      setRemaining(page.older_message_count ?? null);
      persistPage();
      return page.items.length;
    } catch (cause) {
      if (run === epoch) setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      if (run === epoch) setLoading(false);
    }
  }
  return { rows: () => state.rows, nextBefore, remaining, loading, error, retrying, revision, pagedOnce, activity, inputStates, loadOlder };
}
