import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DaemonEvent } from "../ipc/rpc";
import type { AgentSession, Lane, TranscriptItem } from "../bindings";
import { provideAttentionQueue, resetAttentionQueueForTests } from "../stores/home";
import { daemonCall, subscribeDaemon } from "../ipc/rpc";
import { markChatLatency } from "../ipc/chatLatency";
import { resetTranscriptCacheForTests } from "../stores/transcriptCache";
import { resetComposerDraftsForTests } from "../stores/composerDrafts";
import ConversationPane, { activityLabel, dialogSummary, groupTurnWork } from "./ConversationPane";
vi.mock("../ipc/rpc", () => ({ daemonCall:vi.fn(), subscribeDaemon:vi.fn() }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl:vi.fn() }));
vi.mock("../ipc/chatLatency", () => ({ markChatLatency:vi.fn() }));
let emit: (event: DaemonEvent) => void;
let items: TranscriptItem[];
const target = { lane_id:7, window:"lane-7/1", session_id:"s7", kind:"codex" };
const row = (id: string, text: string, partial = false): TranscriptItem => ({ id, kind:"assistant", role:"assistant", text, at:null, partial });
function update(incoming: TranscriptItem[], removed_ids: string[] = [], overrides = {}) {
  emit({ jsonrpc:"2.0", method:"event.agent.transcript", params:{ lane_id:7, window:"lane-7/1", subscription_id:91, items:incoming, removed_ids, next_before:120, ...overrides } });
}
beforeEach(() => {
  resetTranscriptCacheForTests();
  // The pane polls for a pending dialog only while its window is in the foreground.
  vi.spyOn(document, "hasFocus").mockReturnValue(true);
  items = [row("live:1", "Still writing", true)];
  vi.mocked(subscribeDaemon).mockImplementation(async (callback) => { emit = callback; return vi.fn(); });
  vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
    if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:120 } : null;
    if (method === "agent.transcript_page") return { items:[row("old:1", "Earlier history")], next_before:40 };
    if (method === "agent.capture") return { content:"line one\nline two\nline three" };
    if (method === "agent.prompt") return { dialog:null };
    if (method === "agent.command_catalog") return { commands:[{name:"model",description:"",source:"builtin",one_shot:true}], models:[], model_command:"/model", efforts: [], effort_command: null };
    return null;
  });
});
afterEach(() => { cleanup(); vi.useRealTimers(); vi.clearAllMocks(); resetComposerDraftsForTests(); resetAttentionQueueForTests(); });
const mount = () => render(() => <ConversationPane target={target} kind="codex" visible onTerminal={vi.fn()} />);
describe("ConversationPane", () => {
  it("renders a partial immediately and replaces it in the same DOM row, retaining loaded history", async () => {
    const result = mount();
    expect(await screen.findByText("Still writing")).toBeInTheDocument();
    const node = result.container.querySelector('[data-transcript-id="live:1"]');
    expect(node).toHaveAttribute("data-partial", "true");
    fireEvent.click(screen.getByRole("button", { name:"Load earlier messages" }));
    await screen.findByText("Earlier history");
    update([row("live:1", "Final answer")]);
    await screen.findByText("Final answer");
    expect(result.container.querySelector('[data-transcript-id="live:1"]')).toBe(node);
    expect(node).not.toHaveAttribute("data-partial");
    expect(screen.getByText("Earlier history")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name:"Load earlier messages" }));
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.transcript_page", { ...target, before:40 }));
    update([], ["live:1"]);
    expect(screen.queryByText("Final answer")).not.toBeInTheDocument();
  });
  it("keeps malformed and unknown entries readable as monospace blocks", async () => {
    items = [row("ok", "Intact message"), { id:"bad", role:"tools", kind:"unknown-future-kind", text:'{"broken":', at:null }];
    const result = mount();
    await screen.findByText("Intact message");
    fireEvent.click(screen.getByRole("button", { name:/Unformatted entry/ }));
    expect(result.container.querySelector('pre.conversation-raw')).toHaveTextContent('{"broken":');
    expect(screen.getAllByRole("article")).toHaveLength(2);
    expect(screen.getByText("entry")).toBeInTheDocument();
  });
  it("shows running and failed tools with keyboard-operable disclosure", async () => {
    items = [{ id:"tool", role:"tools", kind:"tool_call", name:"exec_command", input_summary:"bun run build", status:"running", text:"build starting", at:null }];
    mount();
    const button = await screen.findByRole("button", { name:/Using 1 tool/ });
    expect(button).toHaveAttribute("aria-expanded", "false");
    update([{ ...items[0], status:"error", text:"Build exited with code 1" }]);
    fireEvent.click(screen.getByRole("button", { name:/Used 1 tool.*1 failed/ }));
    expect(screen.getByText("Build exited with code 1")).toBeInTheDocument();
  });
  it("answers the current dialog using zero-based choice and the exact stale-prompt guard", async () => {
    const dialog = { title:"Bash command", question:"Do you want to proceed?", body:["bun run build"], options:[{number:1,text:"Yes"},{number:2,text:"No"}], selected:0 };
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => method === "agent.prompt" ? {dialog} : original(method, ...args));
    mount();
    await screen.findByText(/Do you want to proceed/);
    expect(screen.getByRole("textbox", { name:"Reply to codex" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name:"No" }));
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.answer", { lane_id:7, window:"lane-7/1", choice:1, expect_summary:"Bash command: Do you want to proceed?" }));
    await waitFor(() => expect(screen.getByRole("textbox", { name:"Reply to codex" })).not.toBeDisabled());
    expect(dialogSummary({ ...dialog, question:"x".repeat(140) })).toHaveLength(120);
    // Mirrors PendingDialog::summary() in the daemon exactly: "{title}: {question}", or the
    // question alone, and past 120 characters the first 119 plus an ellipsis.
    expect(dialogSummary(dialog)).toBe("Bash command: Do you want to proceed?");
    expect(dialogSummary({ ...dialog, title: null })).toBe("Do you want to proceed?");
    const long = dialogSummary({ ...dialog, question:"x".repeat(140) });
    expect(long).toBe(`Bash command: ${"x".repeat(105)}…`);
    expect(dialogSummary({ ...dialog, title: null, question:"y".repeat(120) })).toBe("y".repeat(120));
  });
  it("drives the decision with digits, arrow keys, and Enter, and drops a trailing period from the label", async () => {
    const dialog = { title:null, question:"Do you want to proceed?", body:[], options:[{number:1,text:"Type something."},{number:2,text:"Leave it"},{number:3,text:"Cancel"}], selected:0 };
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => method === "agent.prompt" ? {dialog} : original(method, ...args));
    mount();
    const first = await screen.findByRole("button", { name:"Type something" });
    await waitFor(() => expect(first).toHaveFocus());
    fireEvent.keyDown(first, { key:"ArrowDown" });
    expect(screen.getByRole("button", { name:"Leave it" })).toHaveFocus();
    fireEvent.keyDown(screen.getByRole("button", { name:"Leave it" }), { key:"Enter" });
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.answer", { lane_id:7, window:"lane-7/1", choice:1, expect_summary:"Do you want to proceed?" }));
  });
  it("shows the description beneath its label when the daemon sends one, and nothing when it omits it", async () => {
    const dialog = { title:null, question:"Pick one", body:[], options:[{number:1,text:"Add the index",description:"Runs CREATE INDEX CONCURRENTLY."},{number:2,text:"Leave it"}], selected:0 };
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => method === "agent.prompt" ? {dialog} : original(method, ...args));
    mount();
    await screen.findByText("Add the index");
    expect(screen.getByText("Runs CREATE INDEX CONCURRENTLY.")).toBeInTheDocument();
    expect(screen.queryByText(/Leave it.+/)).not.toBeInTheDocument();
  });
  it("answers immediately on a digit key, without needing Enter", async () => {
    const dialog = { title:null, question:"Pick one", body:[], options:[{number:1,text:"Yes"},{number:2,text:"No"}], selected:0 };
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => method === "agent.prompt" ? {dialog} : original(method, ...args));
    mount();
    const first = await screen.findByRole("button", { name:"Yes" });
    fireEvent.keyDown(first, { key:"2" });
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.answer", { lane_id:7, window:"lane-7/1", choice:1, expect_summary:"Pick one" }));
  });
  it("sends a reply on Enter, leaving Shift+Enter for a newline", async () => {
    mount();
    await screen.findByText("Still writing");
    const input = screen.getByRole("textbox", { name:"Reply to codex" });
    fireEvent.input(input, {target:{value:"Please continue"}});
    fireEvent.keyDown(input, {key:"Enter",shiftKey:true});
    expect(daemonCall).not.toHaveBeenCalledWith("agent.send_input", expect.anything());
    fireEvent.keyDown(input, {key:"Enter"});
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.send_input", {lane_id:7,window:"lane-7/1",text:"Please continue",enter:true}));
    await waitFor(() => expect(input).toHaveValue(""));
  });
  it("isolates windows and stops the watch when hidden", async () => {
    const [visible, setVisible] = createSignal(true);
    render(() => <ConversationPane target={target} kind="codex" visible={visible()} onTerminal={vi.fn()} />);
    await screen.findByText("Still writing");
    update([row("other", "Other window")], [], {window:"lane-7/2"});
    expect(screen.queryByText("Other window")).not.toBeInTheDocument();
    setVisible(false);
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.transcript_watch", {lane_id:7,window:"lane-7/1",on:false}));
  });
});

it("buffers live output arriving before the initial watch response", async () => {
  let finish!: (page: { items: TranscriptItem[]; next_before: null }) => void;
  const page = new Promise<{ items: TranscriptItem[]; next_before: null }>((resolve) => { finish = resolve; });
  const original = vi.mocked(daemonCall).getMockImplementation()!;
  vi.mocked(daemonCall).mockImplementation(async (method, ...args) => method === "agent.transcript_watch" && (args[0] as {on:boolean}).on ? page : original(method, ...args));
  mount();
  await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.transcript_watch", { ...target, on:true }));
  update([row("live:1", "Newer partial", true)]);
  finish({ items:[row("live:1", "Initial partial", true)], next_before:null });
  expect(await screen.findByText("Newer partial")).toBeInTheDocument();
  expect(screen.queryByText("Initial partial")).not.toBeInTheDocument();
});

it("retains older pages across a Terminal / Chat round trip", async () => {
  const [visible, setVisible] = createSignal(true);
  render(() => <ConversationPane target={target} kind="codex" visible={visible()} onTerminal={vi.fn()} />);
  await screen.findByText("Still writing");
  fireEvent.click(screen.getByRole("button", { name:"Load earlier messages" }));
  await screen.findByText("Earlier history");
  setVisible(false);
  await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.transcript_watch", {lane_id:7,window:"lane-7/1",on:false}));
  setVisible(true);
  await waitFor(() => expect(vi.mocked(daemonCall).mock.calls.filter(([method, params]) => method === "agent.transcript_watch" && (params as {on:boolean}).on)).toHaveLength(2));
  expect(screen.getByText("Earlier history")).toBeInTheDocument();
});

it("groups work by turn and renders the daemon cost text only once inside expanded work", async () => {
  items = [
    {id:"u",role:"user",kind:"user",text:"Check it",at:null},
    {id:"start",role:"tools",kind:"status",status_kind:"turn_started",text:"Turn started",at:null},
    {id:"tool",role:"tools",kind:"tool_call",status:"ok",name:"Bash",text:"Done",at:null},
    {id:"cost",role:"tools",kind:"status",status_kind:"turn_cost",text:"Turn cost $0.0511",cost_usd:0.0511,at:null},
    {id:"end",role:"tools",kind:"status",status_kind:"turn_finished",text:"Turn finished",at:null},
  ];
  const [detail, setDetail] = createSignal<"normal" | "verbose">("normal");
  render(() => <ConversationPane target={target} kind="codex" visible detail={detail()} onTerminal={vi.fn()} />);
  await screen.findByRole("button", {name:"Used 1 tool"});
  expect(screen.queryByText(/Turn cost/)).not.toBeInTheDocument();
  setDetail("verbose");
  expect(await screen.findByText("Turn cost $0.0511")).toBeInTheDocument();
  expect(document.body.textContent?.match(/\$0\.0511/g)).toHaveLength(1);
  const rows = [...items, {...items[1],id:"next-start"}, {...items[2],id:"next-tool"}].map((item) => ({key:item.id!,item,fallback:false}));
  expect([...groupTurnWork(rows).groups.keys()]).toEqual(["start", "next-start"]);
});

describe("turn bookkeeping notices (round 8: hide Usage recorded)", () => {
  const turnUsage = (id: string) => ({id,role:"tools",kind:"status",status_kind:"turn_usage",text:"Usage recorded",at:null});
  it("keeps Turn started and Turn finished visible at verbose detail while never surfacing token-count bookkeeping rows", async () => {
    items = [
      {id:"u",role:"user",kind:"user",text:"Check it",at:null},
      {id:"start",role:"tools",kind:"status",status_kind:"turn_started",text:"Turn started",at:null},
      {id:"tool",role:"tools",kind:"tool_call",status:"ok",name:"Bash",text:"Done",at:null},
      turnUsage("usage1"), turnUsage("usage2"), turnUsage("usage3"),
      {id:"end",role:"tools",kind:"status",status_kind:"turn_finished",text:"Turn finished",at:null},
    ];
    const [detail, setDetail] = createSignal<"normal" | "verbose">("normal");
    render(() => <ConversationPane target={target} kind="codex" visible detail={detail()} onTerminal={vi.fn()} />);
    await screen.findByRole("button", {name:"Used 1 tool"});
    expect(document.body.textContent).not.toContain("Usage recorded");
    setDetail("verbose");
    expect(await screen.findByText("Turn started")).toBeInTheDocument();
    expect(screen.getByText("Turn finished")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("Usage recorded");
  });
  it("renders no work row, and no stray separator, for a turn made only of hidden bookkeeping rows", async () => {
    items = [
      {id:"u",role:"user",kind:"user",text:"Check it",at:null},
      turnUsage("usage1"), turnUsage("usage2"), turnUsage("usage3"),
      {id:"a",role:"assistant",kind:"assistant",text:"Done, nothing to report.",at:null},
    ];
    const [detail, setDetail] = createSignal<"normal" | "verbose">("normal");
    const result = render(() => <ConversationPane target={target} kind="codex" visible detail={detail()} onTerminal={vi.fn()} />);
    await screen.findByText("Done, nothing to report.");
    expect(document.body.textContent).not.toContain("Usage recorded");
    expect(screen.queryByRole("button", {name:/tool|Turn details/})).not.toBeInTheDocument();
    expect(result.container.querySelector(".conversation-work")).toBeNull();
    setDetail("verbose");
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(document.body.textContent).not.toContain("Usage recorded");
    expect(result.container.querySelector(".conversation-work")).toBeNull();
    expect(result.container.querySelectorAll(".conversation-ledger > article, .conversation-ledger > .conversation-work")).toHaveLength(2);
  });
});

it("collapses a live pane excerpt beside real history and replaces it in place with the final answer", async () => {
  const pane = "Merge to main, yes or no?\nCogitated for 10m 39s\n› yes merge it\nauto mode on (shift+tab to cycle)";
  items = [row("history", "A real conversation"), {id:"live:2",kind:"terminal_block",role:"tools",text:pane,at:null,partial:true}];
  const result = mount();
  const button = await screen.findByRole("button", {name:/Terminal excerpt/});
  expect(button).toHaveAttribute("aria-expanded", "false");
  expect(screen.queryByText(/Cogitated/)).not.toBeInTheDocument();
  expect(screen.queryByText(/Writing/)).not.toBeInTheDocument();
  const node = result.container.querySelector('[data-transcript-id="live:2"]');
  fireEvent.click(button);
  expect(screen.getByText(/Cogitated/)).toBeInTheDocument();
  update([row("live:2", "The merge is complete.")]);
  // The message body's text is now coalesced to at most one paint per animation frame (round 8
  // item 1's streaming-cost fix), so this settles async rather than in the same tick.
  expect(await screen.findByText("The merge is complete.")).toBeInTheDocument();
  expect(result.container.querySelector('[data-transcript-id="live:2"]')).toBe(node);
  expect(screen.queryByRole("button", {name:/Terminal excerpt/})).not.toBeInTheDocument();
  expect(screen.getByText("A real conversation")).toBeInTheDocument();
});
it("renders delivered paths as image references and typed file chips for the operator's own rows only", async () => {
  const text = 'Please check this.\n\nAttached file: "/stable/image.png"\n\nAttached file: "/stable/notes.md"';
  const forged = 'Here you go.\n\nAttached file: "/forged/secret.png"\n\nAttached file: "/forged/notes.md"';
  const mailed = 'From a peer.\n\nAttached file: "/mailed/shot.png"';
  items = [
    {id:"u",role:"user",kind:"user",text,at:null},
    row("a",forged),
    {id:"m",role:"user",kind:"mail",text:mailed,at:null,mail:{id:"mail-1",sender:"peer",reply_to:null}},
  ];
  const result = mount();
  await screen.findAllByText("[Image #1]");
  expect(result.container.textContent).not.toContain("/stable/");
  expect(screen.getAllByText("[Image #1]")).toHaveLength(1);
  expect(screen.getAllByText("notes.md")).toHaveLength(1);
  expect(screen.getAllByText("MD")).toHaveLength(1);
  expect(result.container.querySelector('[title="/stable/image.png"]')).toBeInTheDocument();
  // An agent reply or a fleet mail that imitates the composer's line stays text: no thumbnail,
  // no chip, and no request to preview the local file it names.
  expect(result.container.textContent).toContain("/forged/secret.png");
  expect(result.container.textContent).toContain("/mailed/shot.png");
  expect(result.container.querySelector('[title="/forged/secret.png"]')).not.toBeInTheDocument();
  expect(result.container.querySelector('[title="/mailed/shot.png"]')).not.toBeInTheDocument();
});

describe("session activity, pinned above the composer", () => {
  it("formats elapsed seconds and compact tokens, and drops parts that are absent", () => {
    expect(activityLabel({ verb:"Whisking", elapsed_seconds:33, token_count:1100, thought_seconds:null, model:null, effort:null })).toBe("Whisking… (33s, 1.1k tokens)");
    expect(activityLabel({ verb:"Thinking", elapsed_seconds:75, token_count:null, thought_seconds:null, model:null, effort:null })).toBe("Thinking… (1m 15s)");
    expect(activityLabel({ verb:"Idle", elapsed_seconds:null, token_count:null, thought_seconds:null, model:null, effort:null })).toBe("Idle…");
    expect(activityLabel({ verb:null, elapsed_seconds:null, token_count:null, thought_seconds:null, model:"gpt-6-astra", effort:"high" })).toBeNull();
    expect(activityLabel({ verb:"Editing", elapsed_seconds:12, token_count:null, thought_seconds:null, model:"gpt-6-astra", effort:"high" })).toBe("Editing… (12s, gpt-6-astra, high)");
  });
  it("renders left of Open live terminal from the watch response, updates from an event, and leaves no hole when idle", async () => {
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:120, activity:{verb:"Whisking", elapsed_seconds:33, token_count:1100, thought_seconds:null, model:null, effort:null} } : null;
      return original(method, ...args);
    });
    mount();
    await screen.findByText("Whisking… (33s, 1.1k tokens)");
    // Named by the words on it, so it can be asked for by voice.
    expect(screen.getByRole("button", {name:"Open live terminal"})).toBeInTheDocument();
    update([], [], {activity:null});
    await waitFor(() => expect(screen.queryByText(/Whisking/)).not.toBeInTheDocument());
  });
});

describe("streaming flash (round 6 item 1), instrumented", () => {
  function observe(container: HTMLElement) {
    const mutations: MutationRecord[] = [];
    const observer = new MutationObserver((records) => mutations.push(...records));
    observer.observe(container.querySelector(".conversation-ledger")!, { childList: true, subtree: true });
    return { mutations, stop: () => observer.disconnect(), flush: () => observer.takeRecords().forEach((r) => mutations.push(r)) };
  }
  it("does not add or remove any DOM node across a streamed run whose order stays byte-identical", async () => {
    items = [
      { id: "u1", kind: "user", role: "user", text: "Do it", at: null },
      { id: "live:1", kind: "assistant", role: "assistant", text: "Start", at: null, partial: true },
    ];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on ? { items, next_before: null, order: ["u1", "live:1"] } : null;
      return original(method, ...args);
    });
    const result = mount();
    await screen.findByText("Start");
    const ledger = result.container.querySelector(".conversation-ledger")!;
    const rowNode = result.container.querySelector('[data-transcript-id="live:1"]')!;
    const probe = observe(result.container);
    for (let i = 0; i < 8; i++) {
      // next_before must be pinned explicitly: the shared update() helper otherwise defaults it
      // to a truthy value, which flips the pagination affordance on mid-stream - a real proof
      // artifact once, not a fixture default worth repeating.
      update([{ id: "live:1", kind: "assistant", role: "assistant", text: `Start plus token ${i}`, at: null, partial: true }], [], { order: ["u1", "live:1"], next_before: null });
    }
    await screen.findByText(/Start plus token 7/);
    probe.flush();
    // Row-internal mutations (markdown re-parsing new text into existing nodes) are expected;
    // what must never happen is the ledger's own direct children being added/removed/reordered.
    const topLevel = probe.mutations.filter((m) => m.target === ledger);
    expect(topLevel).toHaveLength(0);
    expect(result.container.querySelector('[data-transcript-id="live:1"]')).toBe(rowNode);
    probe.stop();
  });
  it("keeps a row's own DOM node across a same-membership order that resequences (robustness, not the observed cause)", async () => {
    // Confirmed separately (crates/repomon-core/src/agent/conversation.rs) that order and items
    // come from one Vec-built snapshot per poll and never reshuffle for stable membership - this
    // scenario does not occur in practice. Kept as a robustness check: even if it did, Solid's
    // keyed reconcile must not treat a repositioned id as a new row.
    items = [
      { id: "u1", kind: "user", role: "user", text: "Do it", at: null },
      { id: "t1", kind: "tool_call", role: "tools", name: "exec", status: "ok", text: "ran", at: null },
      { id: "live:1", kind: "assistant", role: "assistant", text: "Start", at: null, partial: true },
    ];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on ? { items, next_before: null, order: ["u1", "t1", "live:1"] } : null;
      return original(method, ...args);
    });
    const result = mount();
    await screen.findByText("Start");
    const node = result.container.querySelector('[data-transcript-id="live:1"]');
    const rotations = [["t1", "u1", "live:1"], ["u1", "live:1", "t1"], ["u1", "t1", "live:1"]];
    for (const order of rotations) update([{ id: "live:1", kind: "assistant", role: "assistant", text: "Start updated", at: null, partial: true }], [], { order, next_before: null });
    await screen.findByText("Start updated");
    expect(result.container.querySelector('[data-transcript-id="live:1"]')).toBe(node);
  });
});

describe("pending queued/sent user turns", () => {
  it("reads a sent-but-unconsumed user row as waiting, not as Writing or failed, and resolves in place on consumption", async () => {
    items = [{ id:"u1", kind:"user", role:"user", text:"Do the thing", at:null, partial:true }];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:null, input_states:{u1:"queued"} } : null;
      return original(method, ...args);
    });
    const result = mount();
    // Matches the TUI: not yet read by the agent means not seated in the transcript as though
    // delivered - it lives in the pinned queue below the ledger, not as an ordinary ledger row.
    await screen.findByText("Queued");
    expect(screen.queryByText(/Writing/)).not.toBeInTheDocument();
    expect(result.container.querySelector(".conversation-pending-queue [data-transcript-id=\"u1\"]")).not.toBeNull();
    expect(result.container.querySelector(".conversation-ledger [data-transcript-id=\"u1\"]")).toBeNull();
    update([{ id:"u1", kind:"user", role:"user", text:"Do the thing", at:null, partial:false }], [], {input_states:{}});
    await waitFor(() => expect(screen.queryByText("Queued")).not.toBeInTheDocument());
    expect(result.container.querySelector(".conversation-pending-queue")).toBeNull();
    const seated = result.container.querySelector(".conversation-ledger [data-transcript-id=\"u1\"]");
    expect(seated).not.toBeNull();
    expect(seated?.textContent).not.toContain("Queued");
    expect(seated?.textContent).not.toContain("Sent");
  });
  it("attributes inbound mail to its sender rather than to the operator, pinned or seated", async () => {
    const mail = { id: "2dd190b818e0323bb958c845ab7d2f0b", sender: "lane-48358676/1", reply_to: null };
    items = [{ id: "m1", kind: "mail", role: "user", text: "Gates are green.", at: null, partial: true, mail }];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:null, input_states:{m1:"sent"} } : null;
      return original(method, ...args);
    });
    const result = mount();
    await screen.findByText("Gates are green.");
    // Mail is typed into the agent's pane, so it arrives on the input path carrying role "user".
    // That is a mechanism, not authorship: it must never be labelled or aligned as the operator's.
    const pinned = result.container.querySelector('.conversation-pending-queue [data-transcript-id="m1"]');
    expect(pinned).not.toBeNull();
    // The label is the identifying tail rather than the full address; see the gutter test below.
    expect(pinned?.querySelector(".conversation-gutter")?.textContent).toContain("48358676/1");
    expect(pinned?.querySelector(".conversation-gutter")?.textContent).not.toContain("you");
    expect(pinned?.classList.contains("conversation-user")).toBe(false);
  });
  it("keeps the identifying tail of a sender in the gutter, not the prefix every lane shares", async () => {
    const mail = { id: "2dd190b818e0323bb958c845ab7d2f0b", sender: "lane-48358676/1", reply_to: null };
    items = [{ id: "m1", kind: "mail", role: "user", text: "Gates are green.", at: null, partial: true, mail }];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:null, input_states:{m1:"sent"} } : null;
      return original(method, ...args);
    });
    const result = mount();
    await screen.findByText("Gates are green.");
    // The gutter is 68px, then 44px, then 32px. "lane-" is common to every address on the fleet,
    // so left-to-right ellipsis keeps only the part that identifies nobody. Dropping the shared
    // prefix and clipping from the start (.truncate-tail, pinned in index.css.fleet.test.ts) is
    // what leaves something readable at 32px. The full address stays in the title.
    const label = result.container.querySelector('.conversation-pending-queue .conversation-gutter span') as HTMLElement;
    expect(label.textContent).toBe("48358676/1");
    expect(label.textContent).not.toContain("lane-");
    expect(label.classList.contains("truncate-tail")).toBe(true);
    expect(label.title).toBe("lane-48358676/1");
  });
  it("seats an unobservable agent's message in the ledger marked Delivered, never pinned as unread", async () => {
    items = [{ id:"u1", kind:"user", role:"user", text:"Do the thing", at:null, partial:true }];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:null, input_states:{u1:"delivered"} } : null;
      return original(method, ...args);
    });
    const result = mount();
    await screen.findByText("Do the thing");
    // The pinned queue is captioned "Not yet read by the agent". For a kind whose pane we cannot
    // read and whose transcript has not bound, we do not know that, so the row belongs in the
    // ordinary ledger - but it must still not read as an ordinary consumed message, or an agent
    // we cannot observe becomes indistinguishable from one that has replied.
    expect(result.container.querySelector(".conversation-pending-queue")).toBeNull();
    const seated = result.container.querySelector('.conversation-ledger [data-transcript-id="u1"]');
    expect(seated).not.toBeNull();
    expect(seated?.textContent).toContain("Delivered");
    expect(seated?.textContent).not.toContain("Sent");
    expect(seated?.textContent).not.toContain("Queued");
  });
  it("treats consumed as an ordinary seated row with no label, even while still briefly partial", async () => {
    items = [{ id:"u1", kind:"user", role:"user", text:"Do the thing", at:null, partial:true }];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:null, input_states:{u1:"consumed"} } : null;
      return original(method, ...args);
    });
    const result = mount();
    await screen.findByText("Do the thing");
    expect(result.container.querySelector(".conversation-pending-queue")).toBeNull();
    const seated = result.container.querySelector('.conversation-ledger [data-transcript-id="u1"]');
    expect(seated).not.toBeNull();
    expect(seated?.textContent).not.toContain("Queued");
    expect(seated?.textContent).not.toContain("Sent");
    expect(screen.queryByText(/Writing/)).not.toBeInTheDocument();
  });
  it("clamps a long pending message to its own height budget with an explicit toggle, not a nested scrollbar", async () => {
    items = [{ id:"u1", kind:"user", role:"user", text:"A very long queued message\n".repeat(20), at:null, partial:true }];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:null, input_states:{u1:"queued"} } : null;
      return original(method, ...args);
    });
    const result = mount();
    await screen.findByText("Queued");
    const message = result.container.querySelector(".conversation-pending-queue .conversation-message") as HTMLElement;
    expect(message).not.toBeNull();
    expect(message).not.toHaveStyle({ overflow: "auto" });
    expect(message.className).toContain("conversation-message-clamped");
    stubScrollMetrics(message, { scrollHeight: 400, clientHeight: 128, scrollTop: 0 });
    fireEvent(window, new Event("resize"));
    const toggle = await screen.findByRole("button", { name: /Show more/ });
    fireEvent.click(toggle);
    expect(await screen.findByRole("button", { name: /Show less/ })).toBeInTheDocument();
    expect(message.className).not.toContain("conversation-message-clamped");
  });
});

describe("Codex tool-rollup summaries", () => {
  it("shows the rollup summary without a redundant tool_summary label, inside the normal tool disclosure", async () => {
    items = [{ id:"t1", kind:"tool_call", role:"tools", name:"tool_summary", input_summary:"Ran 1 shell command", status:"ok", text:"Ran 1 shell command", at:null }];
    mount();
    fireEvent.click(await screen.findByRole("button", {name:/Used 1 tool/}));
    const toolButton = await screen.findByRole("button", {name:/Ran 1 shell command/});
    expect(toolButton.textContent).not.toContain("tool_summary");
  });
});

describe("per-kind fallback state", () => {
  it("reads Hermes' missing transcript as a deliberate, named explanation rather than a failure", async () => {
    items = [{id:"source:lane-10", kind:"status", role:"assistant", text:"Hermes Agent: no state.db session has been uniquely matched to this window. The live terminal excerpt remains available below.", status_kind:"source_unavailable", at:null}, {id:"pane:lane-10", kind:"terminal_block", role:"tools", text:"$ hermes\nWaiting for input.\n› ", at:null}];
    render(() => <ConversationPane target={target} kind="hermes" visible onTerminal={vi.fn()} />);
    const note = await screen.findByText(/Hermes Agent/);
    expect(note.textContent).toContain("no state.db session has been uniquely matched");
    fireEvent.click(await screen.findByRole("button", {name:/Terminal excerpt/}));
    expect(screen.getByLabelText("Terminal excerpt content")).toHaveTextContent("Waiting for input.");
    expect(note.textContent?.toLowerCase()).not.toContain("broken");
    expect(await screen.findByRole("button", {name:/Terminal excerpt/})).toBeInTheDocument();
  });
  it("no longer shows the no-transcript note for Antigravity, one of the daemon's four scanned kinds", async () => {
    items = [row("a1", "The scanner now feeds this lane's real transcript.")];
    render(() => <ConversationPane target={target} kind="antigravity" visible onTerminal={vi.fn()} />);
    await screen.findByText("The scanner now feeds this lane's real transcript.");
    expect(screen.queryByText(/sends its output straight to the terminal/)).not.toBeInTheDocument();
  });
});

describe("selecting transcript text copies it, Claude TUI style", () => {
  it("writes a selection inside the ledger to the clipboard on mouseup, but not one outside it", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    items = [row("a1", "Copy this reply text.")];
    const result = mount();
    const node = await screen.findByText("Copy this reply text.");
    const range = document.createRange();
    range.selectNodeContents(node);
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);
    fireEvent.mouseUp(result.container.querySelector(".conversation")!);
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("Copy this reply text."));
    writeText.mockClear();
    const outside = document.createElement("p");
    outside.textContent = "Outside the ledger";
    document.body.appendChild(outside);
    const outsideRange = document.createRange();
    outsideRange.selectNodeContents(outside);
    selection.removeAllRanges();
    selection.addRange(outsideRange);
    fireEvent.mouseUp(result.container.querySelector(".conversation")!);
    expect(writeText).not.toHaveBeenCalled();
    outside.remove();
  });
  it("copies a selection whose anchor starts in the scroll wrapper's empty space but ends in real ledger text (round 8 item 3)", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    items = [row("a1", "Copy this reply text.")];
    const result = mount();
    const node = await screen.findByText("Copy this reply text.");
    const scrollWrapper = result.container.querySelector(".conversation-scroll") as HTMLElement;
    const range = document.createRange();
    range.setStart(scrollWrapper, 0);
    range.setEnd(node.firstChild!, 4);
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);
    expect(selection.anchorNode).toBe(scrollWrapper);
    fireEvent.mouseUp(result.container.querySelector(".conversation")!);
    await waitFor(() => expect(writeText).toHaveBeenCalled());
  });
  it("surfaces a clipboard write failure instead of silently swallowing it (round 8 item 3)", async () => {
    const writeText = vi.fn().mockRejectedValue(new Error("NotAllowedError: Document is not focused."));
    Object.assign(navigator, { clipboard: { writeText } });
    items = [row("a1", "Copy this reply text.")];
    const result = mount();
    const node = await screen.findByText("Copy this reply text.");
    const range = document.createRange();
    range.selectNodeContents(node);
    const selection = window.getSelection()!;
    selection.removeAllRanges();
    selection.addRange(range);
    fireEvent.mouseUp(result.container.querySelector(".conversation")!);
    const alert = await screen.findByRole("alert");
    expect(within(alert).getByText("Couldn't copy the selection")).toHaveClass("conversation-problem-title");
    // The browser's own words stay available, underneath and apart from the sentence.
    expect(within(alert).getByText("NotAllowedError: Document is not focused.")).toHaveClass("conversation-problem-detail");
  });
});

describe("earlier-message pagination affordance", () => {
  it("shows the daemon's count, a loading state while fetching, and a beginning-of-conversation result", async () => {
    items = [row("live:1", "Now")];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    let resolvePage!: (value: {items: TranscriptItem[]; next_before: number | null; older_message_count?: number | null}) => void;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as {on:boolean}).on ? { items, next_before:10, older_message_count:42 } : null;
      if (method === "agent.transcript_page") return new Promise((resolve) => { resolvePage = resolve; });
      return original(method, ...args);
    });
    mount();
    const older = await screen.findByRole("button", {name:"Load 42 earlier messages"});
    fireEvent.click(older);
    await waitFor(() => expect(screen.getByRole("button", {name:"Loading earlier messages…"})).toBeDisabled());
    resolvePage({ items:[row("old:1", "The very first message")], next_before:null, older_message_count:null });
    await screen.findByText("The very first message");
    expect(await screen.findByText("Beginning of conversation")).toBeInTheDocument();
    expect(screen.queryByRole("button", {name:/Load/})).not.toBeInTheDocument();
  });

  it("reveals already-loaded rows beyond the render cap for free before asking the daemon for more", async () => {
    items = Array.from({length: 260}, (_, i) => row(`h${i}`, `Message ${i}`));
    const result = mount();
    await screen.findByText("Message 259");
    expect(result.container.querySelectorAll("article")).toHaveLength(250);
    expect(screen.queryByText("Message 0")).not.toBeInTheDocument();
    const older = await screen.findByRole("button", {name:"Load 10 earlier messages"});
    fireEvent.click(older);
    await screen.findByText("Message 0");
    expect(result.container.querySelectorAll("article")).toHaveLength(260);
    expect(daemonCall).not.toHaveBeenCalledWith("agent.transcript_page", expect.anything());
  });
});

function stubScrollMetrics(el: HTMLElement, metrics: { scrollHeight: number; clientHeight: number; scrollTop: number }) {
  Object.defineProperty(el, "scrollHeight", { value: metrics.scrollHeight, configurable: true });
  Object.defineProperty(el, "clientHeight", { value: metrics.clientHeight, configurable: true });
  el.scrollTop = metrics.scrollTop;
}

describe("cached first paint and the skeleton loading state (round 6 item 2)", () => {
  it("shows skeleton rows, not a hard-coded loading paragraph, while a never-before-seen window is still loading", async () => {
    vi.mocked(daemonCall).mockImplementation(() => new Promise(() => {}));
    const result = mount();
    expect(screen.getByRole("status", { name: "Opening conversation" })).toBeInTheDocument();
    expect(screen.queryByText("Opening conversation…")).not.toBeInTheDocument();
    expect(result.container.querySelectorAll(".conversation-skeleton-row")).toHaveLength(3);
  });

  it("brings an unsent reply back when the pane is mounted again, and only for that window", async () => {
    const first = mount();
    await screen.findByText("Still writing");
    fireEvent.input(screen.getByRole("textbox", { name: "Reply to codex" }), { target: { value: "do not lose this" } });
    first.unmount();
    cleanup();

    const again = mount();
    await screen.findByText("Still writing");
    expect(screen.getByRole("textbox", { name: "Reply to codex" })).toHaveValue("do not lose this");
    again.unmount();
    cleanup();

    render(() => <ConversationPane target={{ ...target, window: "lane-7/2" }} kind="codex" visible onTerminal={vi.fn()} />);
    expect(screen.getByRole("textbox", { name: "Reply to codex" })).toHaveValue("");
  });

  it("keeps the conversation on screen and says it is reconnecting when the watch times out on a remount", async () => {
    items = [row("a1", "First answer")];
    const first = mount();
    await screen.findByText("First answer");
    first.unmount();
    cleanup();
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch" && (args[0] as { on: boolean }).on) throw new Error("request 'agent.transcript_watch' timed out");
      if (method === "agent.capture") return { content: "raw pane text" } as never;
      return null;
    });
    mount();
    expect(await screen.findByText(/Reconnecting to this conversation/)).toBeInTheDocument();
    // The loaded rows stay; no pane excerpt and no error banner take their place.
    expect(screen.getByText("First answer")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Terminal excerpt/ })).not.toBeInTheDocument();
    expect(screen.queryByText(/timed out/)).not.toBeInTheDocument();
    expect(daemonCall).not.toHaveBeenCalledWith("agent.capture", expect.anything());
  });

  it("paints the previously loaded page instantly on a fresh mount of the exact same window, with no skeleton", async () => {
    items = [row("a1", "First answer")];
    const first = mount();
    await screen.findByText("First answer");
    first.unmount();
    cleanup();
    // A never-resolving watch on the fresh mount proves the paint came from the cache, not from
    // this mount's own (still pending) round trip.
    vi.mocked(daemonCall).mockImplementation((method) => (method === "agent.transcript_watch" ? new Promise(() => {}) : Promise.resolve(null)));
    mount();
    expect(screen.queryByRole("status", { name: "Opening conversation" })).not.toBeInTheDocument();
    expect(screen.getByText("First answer")).toBeInTheDocument();
  });
});

describe("adaptive dialog polling (round 6 item 3)", () => {
  it("stops polling agent.prompt once the pane is no longer the displayed chat view, though it stays visible", async () => {
    const [shown, setShown] = createSignal(true);
    render(() => <ConversationPane target={target} kind="codex" visible shown={shown()} onTerminal={vi.fn()} />);
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.prompt", { lane_id: 7, window: "lane-7/1" }));
    vi.mocked(daemonCall).mockClear();
    setShown(false);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(daemonCall).not.toHaveBeenCalledWith("agent.prompt", expect.anything());
  });

  it("does not poll agent.prompt from a window that is not in the foreground, and resumes on focus", async () => {
    vi.mocked(document.hasFocus).mockReturnValue(false);
    mount();
    await screen.findByText("Still writing");
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(daemonCall).not.toHaveBeenCalledWith("agent.prompt", expect.anything());

    vi.mocked(document.hasFocus).mockReturnValue(true);
    window.dispatchEvent(new Event("focus"));
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.prompt", { lane_id: 7, window: "lane-7/1" }));
  });

  it("drops the reply of a poll that left before the operator answered, instead of putting the dialog back", async () => {
    const dialog = { title: "Bash command", question: "Do you want to proceed?", body: ["bun run build"], options: [{ number: 1, text: "Yes" }, { number: 2, text: "No" }], selected: 0 };
    // An agent mid-turn, so the safety-net poll runs every second rather than every eight.
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    let prompts = 0;
    let releaseSlowPoll!: (value: { dialog: typeof dialog }) => void;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch" && (args[0] as { on: boolean }).on) {
        return { items, next_before: 120, activity: { verb: "Thinking", elapsed_seconds: 3, token_count: null, thought_seconds: null, model: null, effort: null } } as never;
      }
      if (method === "agent.prompt") {
        prompts += 1;
        // Answer the first poll after the watch has reported the running turn, so the next
        // poll is scheduled at the active cadence.
        if (prompts === 1) { await new Promise((resolve) => setTimeout(resolve, 40)); return { dialog } as never; }
        // The second poll is slow: it left while the dialog was still up.
        return new Promise((resolve) => { releaseSlowPoll = resolve as typeof releaseSlowPoll; }) as never;
      }
      if (method === "agent.answer") return { answered: "No", sent: ["2"] } as never;
      return original(method, ...args);
    });
    mount();
    await screen.findByRole("button", { name: "No" });
    await waitFor(() => expect(prompts).toBe(2), { timeout: 3000 });

    fireEvent.click(screen.getByRole("button", { name: "No" }));
    await waitFor(() => expect(screen.getByRole("textbox", { name: "Reply to codex" })).not.toBeDisabled());

    // The slow poll finally answers, with the dialog as it stood before the answer.
    releaseSlowPoll({ dialog });
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(screen.getByRole("textbox", { name: "Reply to codex" })).not.toBeDisabled();
    expect(screen.queryByRole("button", { name: "No" })).not.toBeInTheDocument();
  });

  it("latches a dialog straight from the transcript's own dialog item, even while agent.prompt never resolves", async () => {
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation((method, ...args) => (method === "agent.prompt" ? new Promise(() => {}) : original(method, ...args)));
    items = [{ id: "d1", kind: "dialog", role: "tools", text: "Allow Bash: bun run build?", at: null, dialog: { title: null, question: "Allow Bash: bun run build?", body: [], options: [{ number: 1, text: "Yes" }, { number: 2, text: "No" }], selected: 0 } }];
    mount();
    // A unique query: the ledger also renders the raw dialog item's own question text, so this
    // asserts on the footer's answer control rather than risking a multi-match on the text alone.
    expect(await screen.findByRole("button", { name: "No" })).toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: "Reply to codex" })).toBeDisabled();
  });
});

describe("Latest output pill: right-edge anchoring, unread count, and auto-paging (round 6 items 4 and 5)", () => {
  it("auto-loads exactly one page per near-top scroll gesture, preserving the scroll anchor, and never fires again mid-gesture", async () => {
    items = Array.from({ length: 5 }, (_, i) => row(`m${i}`, `Message ${i}`));
    const result = mount();
    await screen.findByText("Message 4");
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 1600 });
    fireEvent.scroll(scrollEl);
    expect(screen.queryByRole("button", { name: /Latest output/ })).not.toBeInTheDocument();
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 10 });
    fireEvent.scroll(scrollEl);
    await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.transcript_page", { ...target, before: 120 }));
    // Simulate the page landing and the ledger growing before the anchor-restoring frame runs.
    stubScrollMetrics(scrollEl, { scrollHeight: 2300, clientHeight: 400, scrollTop: 10 });
    await screen.findByText("Earlier history");
    await waitFor(() => expect(scrollEl.scrollTop).toBe(310));
    // Still sitting at the top after the restore (a short loaded page): a second near-top scroll
    // event must not fire a second fetch until the gesture actually ends.
    fireEvent.scroll(scrollEl);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(vi.mocked(daemonCall).mock.calls.filter(([method]) => method === "agent.transcript_page")).toHaveLength(1);
  });

  it("shows an unread count on the pill while scrolled up and clears it once the operator returns to the latest output", async () => {
    items = [row("a1", "First answer")];
    const result = mount();
    await screen.findByText("First answer");
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    // Mid-scroll, deliberately not near the top: isolates the unread badge from auto-paging
    // (covered separately above), since older() explicitly excludes its own loaded rows from
    // this count and a real scroll gesture would rarely land both at once regardless.
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 800 });
    fireEvent.scroll(scrollEl);
    const pill = await screen.findByRole("button", { name: /Latest output/ });
    expect(result.container.querySelector(".conversation-latest-count")).toBeNull();
    update([row("a2", "Second answer")]);
    await screen.findByText("Second answer");
    expect(result.container.querySelector(".conversation-latest-count")).toHaveTextContent("1");
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 1600 });
    fireEvent.click(pill);
    expect(result.container.querySelector(".conversation-latest-count")).toBeNull();
  });

  it("anchors the pill to the ledger's own right edge, not the pane's outer edge", async () => {
    items = [row("a1", "First answer")];
    const result = mount();
    await screen.findByText("First answer");
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 10 });
    fireEvent.scroll(scrollEl);
    await screen.findByRole("button", { name: /Latest output/ });
    const anchor = result.container.querySelector(".conversation-latest-anchor");
    expect(anchor?.parentElement).toHaveClass("conversation-scroll-area");
    expect(anchor?.parentElement).not.toHaveClass("conversation-main");
  });
});

describe("scroll follow during a stream (round 8 item 1)", () => {
  it("disengages follow on a genuine upward scroll even while the ledger's own growth keeps the gap under the follow threshold", async () => {
    items = [{ id: "live:1", kind: "assistant", role: "assistant", text: "Start", at: null, partial: true }];
    const result = mount();
    await screen.findByText("Start");
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    // At the bottom, following.
    stubScrollMetrics(scrollEl, { scrollHeight: 1000, clientHeight: 400, scrollTop: 600 });
    fireEvent.scroll(scrollEl);
    // The operator scrolls up 40px - short of the old 48px gap threshold, which a streamed
    // update growing the ledger underneath them could hold indefinitely.
    stubScrollMetrics(scrollEl, { scrollHeight: 1000, clientHeight: 400, scrollTop: 560 });
    fireEvent.scroll(scrollEl);
    expect(await screen.findByRole("button", { name: /Latest output/ })).toBeInTheDocument();
    // A token lands right after: the old bug yanked scrollTop back to scrollHeight here.
    update([{ id: "live:1", kind: "assistant", role: "assistant", text: "Start plus more", at: null, partial: true }]);
    await screen.findByText("Start plus more");
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(scrollEl.scrollTop).toBe(560);
  });
  it("re-engages follow once the operator scrolls back down themselves", async () => {
    items = [{ id: "live:1", kind: "assistant", role: "assistant", text: "Start", at: null, partial: true }];
    const result = mount();
    await screen.findByText("Start");
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    stubScrollMetrics(scrollEl, { scrollHeight: 1000, clientHeight: 400, scrollTop: 600 });
    fireEvent.scroll(scrollEl);
    stubScrollMetrics(scrollEl, { scrollHeight: 1000, clientHeight: 400, scrollTop: 400 });
    fireEvent.scroll(scrollEl);
    expect(await screen.findByRole("button", { name: /Latest output/ })).toBeInTheDocument();
    stubScrollMetrics(scrollEl, { scrollHeight: 1000, clientHeight: 400, scrollTop: 590 });
    fireEvent.scroll(scrollEl);
    await waitFor(() => expect(screen.queryByRole("button", { name: /Latest output/ })).not.toBeInTheDocument());
  });
});

describe("eager backfill for a short, non-scrollable ledger (round 8 item 2)", () => {
  it("pages in older history on its own when the loaded ledger cannot scroll, instead of requiring an impossible near-top gesture", async () => {
    items = [row("live:1", "Recent reply")];
    let pageCalls = 0;
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on ? { items, next_before: 10, older_message_count: 1 } : null;
      if (method === "agent.transcript_page") { pageCalls += 1; return { items: [row("old:1", "Earlier context")], next_before: null }; }
      return original(method, ...args);
    });
    const result = mount();
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    // Stubbed before the watch resolves: the whole loaded ledger fits inside the pane, so it can
    // never become scrollable and the near-top gesture in onLedgerScroll can never fire.
    stubScrollMetrics(scrollEl, { scrollHeight: 200, clientHeight: 400, scrollTop: 0 });
    await screen.findByText("Earlier context");
    expect(pageCalls).toBe(1);
    expect(screen.queryByRole("button", { name: "Load 1 earlier message" })).not.toBeInTheDocument();
  });
  it("does not eagerly load once the ledger is already scrollable, leaving the near-top gesture in charge", async () => {
    items = [row("live:1", "Recent reply")];
    let pageCalls = 0;
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on ? { items, next_before: 10, older_message_count: 1 } : null;
      if (method === "agent.transcript_page") { pageCalls += 1; return { items: [row("old:1", "Earlier context")], next_before: null }; }
      return original(method, ...args);
    });
    const result = mount();
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 600 });
    await screen.findByRole("button", { name: "Load 1 earlier message" });
    expect(pageCalls).toBe(0);
  });
});

describe("structured fleet mail", () => {
  it("shows sender and time and seats a consumed delivery outside the pinned queue", async () => {
    const mail: TranscriptItem = {id:"sent:mail",kind:"mail",role:"user",text:"Please review the changes",at:"2026-09-11T10:36:00Z",partial:true,mail:{id:"m1",sender:"lane-2/1",reply_to:null}};
    items = [mail];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method,...args) => method === "agent.transcript_watch" ? {items,next_before:null,input_states:{"sent:mail":"sent"}} : original(method,...args));
    const result = mount();
    await screen.findByText(/Mail from lane-2\/1/);
    expect(result.container.querySelector(".conversation-pending-queue time")).toHaveAttribute("datetime",mail.at);
    update([{...mail,partial:false}],[],{input_states:{},order:["sent:mail"]});
    await waitFor(() => expect(result.container.querySelector(".conversation-pending-queue")).toBeNull());
    expect(result.container.querySelector(".conversation-ledger")).toHaveTextContent("Please review the changes");
    expect(result.container.textContent).not.toContain("[REPOMAIL");
  });
});


it.each(["claude-code", "codex", "antigravity", "hermes", "opencode", "cursor", "aider"])("sends %s a catalog-known one_shot command directly, never opening the terminal or creating a pending chat message", async (kind) => {
  const onCommand = vi.fn().mockResolvedValue(undefined);
  render(() => <ConversationPane target={{...target,kind}} kind={kind} visible onTerminal={vi.fn()} onCommand={onCommand} />);
  const input = screen.getByRole("textbox", { name:`Reply to ${kind}` });
  fireEvent.input(input, {target:{value:"/model"}});
  fireEvent.keyDown(input, {key:"Enter"});
  await waitFor(() => expect(daemonCall).toHaveBeenCalledWith("agent.send_input", {lane_id:7, window:"lane-7/1", text:"/model", enter:true}));
  expect(onCommand).not.toHaveBeenCalled();
  await waitFor(() => expect(input).toHaveValue(""));
  expect(screen.queryByText("Sent")).not.toBeInTheDocument();
});
it("falls back to the terminal route for a command the catalog does not vouch for, never firing it blind", async () => {
  const onCommand = vi.fn().mockResolvedValue(undefined);
  render(() => <ConversationPane target={target} kind="codex" visible onTerminal={vi.fn()} onCommand={onCommand} />);
  const input = screen.getByRole("textbox", { name:"Reply to codex" });
  fireEvent.input(input, {target:{value:"/vim"}});
  fireEvent.keyDown(input, {key:"Enter"});
  await waitFor(() => expect(onCommand).toHaveBeenCalledWith("/vim"));
  expect(daemonCall).not.toHaveBeenCalledWith("agent.send_input", expect.objectContaining({text:"/vim"}));
});
it("keeps a failed command in the composer and shows its error", async () => {
  render(() => <ConversationPane target={target} kind="codex" visible onTerminal={vi.fn()} onCommand={vi.fn().mockRejectedValue(new Error("Agent disconnected"))} />);
  const input = screen.getByRole("textbox", {name:"Reply to codex"});
  fireEvent.input(input, {target:{value:"/vim"}});
  fireEvent.keyDown(input, {key:"Enter"});
  await screen.findByRole("alert");
  expect(input).toHaveValue("/vim");
});
it("places user and agent metadata beside separate message bodies", async () => {
  items = [{...row("u1","Please review this"),kind:"user",role:"user",at:"2026-09-11T12:00:00Z"},row("a1","The change is ready")];
  const {container} = mount();
  await screen.findByText("The change is ready");
  expect(container.querySelector(".conversation-user .conversation-gutter")?.textContent).toContain("you");
  expect(container.querySelector(".conversation-user .conversation-body .conversation-gutter")).toBeNull();
});


it("shows local command results without raw XML or a pending user turn", async () => {
  items=[{...row("cmd","Model set to fixture-model"),kind:"status",role:"tools",status_kind:"command_result"}];
  mount();
  await screen.findByText("Model set to fixture-model");
  expect(screen.queryByText("Sent")).not.toBeInTheDocument();
  expect(screen.getByText("command")).toBeInTheDocument();
});
it("reveals agent errors at normal detail", async () => {
  items=[{...row("error","Provider is unavailable. Choose another model."),kind:"status",role:"tools",status_kind:"error"}];
  mount();
  await screen.findByText("Provider is unavailable. Choose another model.");
  expect(screen.getByRole("button",{name:/Agent error/})).toHaveAttribute("aria-expanded","true");
});

describe("chat-mode first-open latency breakdown (round 9)", () => {
  it("marks first_content_visible exactly once, when the ledger first has a row to show", async () => {
    items = [];
    mount();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(markChatLatency).not.toHaveBeenCalledWith("first_content_visible", expect.anything());
    update([row("a1", "The first real reply")]);
    await screen.findByText("The first real reply");
    expect(markChatLatency).toHaveBeenCalledWith("first_content_visible", target);
    expect(vi.mocked(markChatLatency).mock.calls.filter(([label]) => label === "first_content_visible")).toHaveLength(1);
    update([row("a2", "A second reply, not a second first")]);
    await screen.findByText("A second reply, not a second first");
    expect(vi.mocked(markChatLatency).mock.calls.filter(([label]) => label === "first_content_visible")).toHaveLength(1);
  });
});

// The reply field as the pane names it for this file's agent kind.
const replyField = `Reply to ${target.kind}`;

describe("zero state", () => {
  it("centres a block with the two ways forward when there is no conversation and nothing loading", async () => {
    items = [];
    const onTerminal = vi.fn();
    const result = render(() => <ConversationPane target={target} kind={target.kind} visible onTerminal={onTerminal} />);
    const title = await screen.findByText("No conversation yet");
    const block = title.closest(".conversation-empty") as HTMLElement;
    expect(block).toHaveClass("empty-block");
    expect(result.container.querySelector(".conversation-ledger")).toHaveClass("is-empty");
    fireEvent.click(within(block).getByRole("button", { name: "Write a message" }));
    expect(screen.getByRole("textbox", { name: replyField })).toHaveFocus();
    fireEvent.click(within(block).getByRole("button", { name: "Open live terminal" }));
    expect(onTerminal).toHaveBeenCalledTimes(1);
    // The first row replaces it.
    update([row("a1", "The first real reply")]);
    await screen.findByText("The first real reply");
    expect(screen.queryByText("No conversation yet")).not.toBeInTheDocument();
    expect(result.container.querySelector(".conversation-ledger")).not.toHaveClass("is-empty");
  });

  it("says the conversation could not be loaded, with the raw reason beneath, instead of calling it empty", async () => {
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      // An unresolved identity with no pane to fall back on: the one failure that is not retried.
      if (method === "agent.transcript_watch" && (args[0] as { on: boolean }).on) return null as never;
      if (method === "agent.capture") throw new Error("no such window: lane-7/1");
      return null;
    });
    mount();
    const alert = await screen.findByRole("alert");
    expect(within(alert).getByText("Couldn't load this conversation")).toHaveClass("conversation-problem-title");
    expect(alert.querySelector(".conversation-problem-detail")).not.toBeEmptyDOMElement();
    expect(within(alert).getByRole("button", { name: "Open live terminal" })).toBeInTheDocument();
    expect(screen.queryByText("No conversation yet")).not.toBeInTheDocument();
  });
});

describe("Latest output pill: only on a ledger that overflows", () => {
  it("stays away after older rows are paged into a ledger that still fits, and after that ledger grows while followed", async () => {
    items = [row("live:1", "Recent reply")];
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.transcript_watch") return (args[0] as { on: boolean }).on ? { items, next_before: 10, older_message_count: 1 } : null;
      if (method === "agent.transcript_page") return { items: [row("old:1", "Earlier context")], next_before: null };
      return original(method, ...args);
    });
    const result = mount();
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    // Everything fits, so the pane pages the older row in by itself. Paging parks "following".
    stubScrollMetrics(scrollEl, { scrollHeight: 200, clientHeight: 400, scrollTop: 0 });
    await screen.findByText("Earlier context");
    expect(screen.queryByRole("button", { name: /Latest output/ })).not.toBeInTheDocument();
    expect(result.container.querySelector(".conversation-scroll-area")).not.toHaveClass("is-clipped");

    // A reply long enough to overflow arrives. The reader never left the bottom, so it is followed.
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 1600 });
    update([row("a2", "A much longer reply")]);
    await screen.findByText("A much longer reply");
    expect(screen.queryByRole("button", { name: /Latest output/ })).not.toBeInTheDocument();

    // Only scrolling away from the end of a ledger that overflows brings the pill.
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 900 });
    fireEvent.scroll(scrollEl);
    expect(await screen.findByRole("button", { name: /Latest output/ })).toBeInTheDocument();
  });

  it("draws the footer's boundary only while rows continue underneath it", async () => {
    items = [row("a1", "First answer")];
    const result = mount();
    await screen.findByText("First answer");
    const scrollEl = result.container.querySelector(".conversation-scroll") as HTMLElement;
    const area = result.container.querySelector(".conversation-scroll-area") as HTMLElement;
    expect(area).not.toHaveClass("is-clipped");
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 800 });
    fireEvent.scroll(scrollEl);
    expect(area).toHaveClass("is-clipped");
    stubScrollMetrics(scrollEl, { scrollHeight: 2000, clientHeight: 400, scrollTop: 1600 });
    fireEvent.scroll(scrollEl);
    expect(area).not.toHaveClass("is-clipped");
  });
});

describe("after an answer", () => {
  const dialog = { title: "Bash command", question: "Do you want to proceed?", body: ["bun run build"], options: [{ number: 1, text: "Yes" }, { number: 2, text: "No" }], selected: 0 };
  function session(id: number): AgentSession {
    return {
      id, repo_id: id, worktree_id: id, agent: target.kind, status: "waiting", title: null,
      started_at: "2026-09-10T00:00:00Z", last_activity_at: "2026-09-10T10:00:00Z", ended_at: null,
      manifest_path: "", tool_call_count: 0, external: false, session_id: `s${id}`, resume_at: null,
      inferred: false, tmux_window: `lane-${id}/1`, last_message: null, pending_prompt: "Do you want to proceed?",
      pending_dialog: dialog, stale: false, stalled_since: null, subagent_running: null, gate: null,
      config_dir: null, custom_label: null, generated_label: null, status_reason: null,
    };
  }
  /// A lane waiting on a question. Higher ids were active more recently, so they come first.
  function waitingLane(id: number, name: string): Lane {
    return {
      id, repo: { id, path: `/code/${name}`, name, added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null },
      worktree: { id, repo_id: id, path: `/code/${name}`, branch: "main", head: "abc", is_main: true, name: "main" },
      state: { worktree_id: id, head: "abc", branch: "main", upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, locked: false, prunable: false, last_change_at: null },
      agent_sessions: [session(id)], last_activity_at: `2026-09-10T10:${String(id).padStart(2, "0")}:00Z`, pinned: false, role: null,
    };
  }
  /// The daemon as it behaves around one question: it reports the dialog until it is answered.
  function oneQuestion(answer: () => Promise<unknown> = async () => ({ answered: "Yes", sent: ["1"] })) {
    let answered = false;
    const original = vi.mocked(daemonCall).getMockImplementation()!;
    vi.mocked(daemonCall).mockImplementation(async (method, ...args) => {
      if (method === "agent.prompt") return { dialog: answered ? null : dialog } as never;
      if (method === "agent.answer") { const result = await answer(); answered = true; return result as never; }
      return original(method, ...args);
    });
  }
  function fleetWith(lanes: Lane[]) {
    const open = vi.fn();
    const home = vi.fn();
    provideAttentionQueue({ fleetLanes: () => lanes, setSelectedLaneId: open, selectHome: home });
    return { open, home };
  }

  it("says the answer went through, counts the lanes still waiting, and offers the next one", async () => {
    oneQuestion();
    const { open, home } = fleetWith([waitingLane(7, "repomon"), waitingLane(8, "Mira"), waitingLane(9, "SAAS")]);
    mount();
    const yes = await screen.findByRole("button", { name: "Yes" });
    await waitFor(() => expect(yes).toHaveFocus());
    fireEvent.click(yes);
    // This pane's own lane (7) is not counted among the others.
    expect(await screen.findByText("Answered Yes. 2 more lanes need you.")).toHaveAttribute("role", "status");
    const next = screen.getByRole("button", { name: "Next lane that needs you" });
    expect(next).toHaveAttribute("title", "Open SAAS: main");
    // The option that had the keyboard is gone; the next step has it now.
    expect(next).toHaveFocus();
    fireEvent.click(next);
    expect(open).toHaveBeenCalledWith(9);
    expect(home).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "Back to Home" })).not.toBeInTheDocument();
  });

  it("words one remaining lane in the singular", async () => {
    oneQuestion();
    fleetWith([waitingLane(7, "repomon"), waitingLane(8, "Mira")]);
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "Yes" }));
    expect(await screen.findByText("Answered Yes. 1 more lane needs you.")).toBeInTheDocument();
  });

  it("says nothing else needs you and offers the way back to Home, with the keyboard in the reply field", async () => {
    oneQuestion(async () => ({ answered: "No", sent: ["2"] }));
    const { open, home } = fleetWith([waitingLane(7, "repomon")]);
    mount();
    const no = await screen.findByRole("button", { name: "No" });
    await waitFor(() => expect(screen.getByRole("button", { name: "Yes" })).toHaveFocus());
    fireEvent.click(no);
    expect(await screen.findByText("Answered No. Nothing else needs you.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Next lane that needs you" })).not.toBeInTheDocument();
    await waitFor(() => expect(screen.getByRole("textbox", { name: replyField })).toHaveFocus());
    fireEvent.click(screen.getByRole("button", { name: "Back to Home" }));
    expect(home).toHaveBeenCalledTimes(1);
    expect(open).not.toHaveBeenCalled();
  });

  it("points at another agent waiting in the same lane before any other lane, and never says nothing else needs you over it", async () => {
    oneQuestion();
    const { open, home } = fleetWith([waitingLane(7, "repomon")]);
    const lane = waitingLane(7, "repomon");
    lane.agent_sessions = [{ ...session(7), tmux_window: "lane-7/1" }, { ...session(70), tmux_window: "lane-7/2" }];
    const onFocusAgent = vi.fn();
    render(() => <ConversationPane target={target} kind={target.kind} visible lane={lane} onFocusAgent={onFocusAgent} onTerminal={vi.fn()} />);
    fireEvent.click(await screen.findByRole("button", { name: "Yes" }));
    expect(await screen.findByText("Answered Yes. Another agent in this lane needs you.")).toBeInTheDocument();
    expect(screen.queryByText(/Nothing else needs you/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Back to Home" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Show it" }));
    expect(onFocusAgent).toHaveBeenCalledWith("lane-7/2");
    expect(open).not.toHaveBeenCalled();
    expect(home).not.toHaveBeenCalled();
  });

  it("confirms the answer without an offer when no fleet has been shared with the pane", async () => {
    oneQuestion();
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "Yes" }));
    expect(await screen.findByText("Answered Yes.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Next lane that needs you" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Back to Home" })).not.toBeInTheDocument();
  });

  it("takes the line away after a few seconds, but not from under the keyboard", async () => {
    vi.useFakeTimers();
    oneQuestion();
    fleetWith([waitingLane(7, "repomon"), waitingLane(8, "Mira")]);
    mount();
    const flush = async () => { await vi.advanceTimersByTimeAsync(0); await vi.advanceTimersByTimeAsync(0); };
    await flush();
    fireEvent.click(screen.getByRole("button", { name: "Yes" }));
    await flush();
    const next = screen.getByRole("button", { name: "Next lane that needs you" });
    expect(next).toHaveFocus();
    // Focus is on the offer: it stays past its time.
    await vi.advanceTimersByTimeAsync(8_000);
    expect(screen.getByText("Answered Yes. 1 more lane needs you.")).toBeInTheDocument();
    next.blur();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(screen.queryByText(/Answered Yes/)).not.toBeInTheDocument();
  });

  it("reports an answer that did not go through in plain words, with the daemon's reason beneath", async () => {
    oneQuestion(async () => { throw new Error("dialog changed"); });
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "Yes" }));
    const alert = await screen.findByRole("alert");
    expect(within(alert).getByText("Couldn't send your answer")).toHaveClass("conversation-problem-title");
    expect(within(alert).getByText("dialog changed")).toHaveClass("conversation-problem-detail");
    expect(screen.queryByText(/Answered/)).not.toBeInTheDocument();
    // The question is still there to answer.
    expect(screen.getByRole("button", { name: "Yes" })).toBeInTheDocument();
  });
});
