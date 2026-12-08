import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Commit, Lane, Repo } from "../bindings";
import App from "../App";
import type { ConnectionSnapshot, ConnectionSource } from "../ipc/connection";
import type { EditorStore } from "../stores/editor";
import type { FleetStore } from "../stores/fleet";
import GitExplorerPanel, { parseCommits, parseStatFiles } from "./GitExplorerPanel";

function sourceFor(snapshot: ConnectionSnapshot): ConnectionSource {
  return {
    current: async () => snapshot,
    subscribe: async () => () => undefined,
  };
}

const calls = vi.hoisted(() => ({ list: [] as Array<{ method: string; params: unknown }> }));
const responses = vi.hoisted(() => ({
  diff: null as unknown,
  diffError: null as string | null,
  history: [] as unknown[],
  historyError: null as string | null,
  commitShow: null as unknown,
  commitShowError: null as string | null,
}));

vi.mock("../ipc/rpc", () => ({
  daemonCall: (method: string, params?: unknown) => {
    calls.list.push({ method, params });
    if (method === "lane.diff") {
      return responses.diffError ? Promise.reject(new Error(responses.diffError)) : Promise.resolve(responses.diff);
    }
    if (method === "commit.recent") {
      return responses.historyError ? Promise.reject(new Error(responses.historyError)) : Promise.resolve(responses.history);
    }
    if (method === "commit.show") {
      return responses.commitShowError
        ? Promise.reject(new Error(responses.commitShowError))
        : Promise.resolve(responses.commitShow);
    }
    return Promise.resolve({});
  },
  subscribeDaemon: () => Promise.resolve(() => undefined),
}));

afterEach(() => {
  cleanup();
  calls.list = [];
  responses.diff = null;
  responses.diffError = null;
  responses.history = [];
  responses.historyError = null;
  responses.commitShow = null;
  responses.commitShowError = null;
  localStorage.clear();
});

function repo(): Repo {
  return { id: 2, path: "/code/repomon", name: "repomon", added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null };
}

function lane(overrides: Partial<Lane> = {}): Lane {
  return {
    id: 7,
    repo: repo(),
    worktree: { id: 3, repo_id: 2, path: "/code/repomon-wt/desktop", branch: "feat/desktop", head: "abc1234", is_main: false, name: "desktop" },
    state: {
      worktree_id: 3,
      head: "abc1234",
      branch: "feat/desktop",
      upstream: null,
      ahead: 2,
      behind: 1,
      dirty: { staged: 1, unstaged: 0, untracked: 1 },
      last_commit_at: null,
      locked: false,
      prunable: false,
      last_change_at: null,
    },
    agent_sessions: [],
    last_activity_at: "2026-07-20T00:00:00Z",
    pinned: false,
    role: null,
    ...overrides,
  };
}

function commit(overrides: Partial<Commit> = {}): Commit {
  return {
    oid: "0123456789abcdef0123456789abcdef01234567",
    repo_id: 2,
    author_name: "Ada Lovelace",
    author_email: "ada@example.com",
    summary: "Add the analytical engine",
    time: "2026-08-16T11:00:00Z",
    parent_count: 1,
    ...overrides,
  };
}

function commitShow(overrides: Partial<{
  oid: string;
  author_name: string;
  author_email: string;
  time: string;
  summary: string;
  body: string;
  patch: string;
  stat: string;
  patch_truncated: boolean;
}> = {}) {
  return {
    oid: "0123456789abcdef0123456789abcdef01234567",
    author_name: "Ada Lovelace",
    author_email: "ada@example.com",
    time: "2026-08-16T11:00:00Z",
    summary: "Add the analytical engine",
    body: "Explains why the engine was added.",
    patch: "diff --git a/engine.ts b/engine.ts\n@@ -0,0 +1 @@\n+export const engine = 1;\n",
    stat: " engine.ts | 1 +\n 1 file changed, 1 insertion(+)",
    patch_truncated: false,
    ...overrides,
  };
}

function fleetWith(current: Lane | null): FleetStore {
  return { selectedLane: () => current } as unknown as FleetStore;
}

describe("parseCommits", () => {
  it("splits raw `git log --oneline` text into oid/summary rows", () => {
    expect(parseCommits("abc1234 Fix the thing\ndef5678 Add the other thing\n")).toEqual([
      { oid: "abc1234", summary: "Fix the thing" },
      { oid: "def5678", summary: "Add the other thing" },
    ]);
  });

  it("ignores blank lines and copes with a bare oid (no message)", () => {
    expect(parseCommits("abc1234 \n\ndef5678\n")).toEqual([
      { oid: "abc1234", summary: "" },
      { oid: "def5678", summary: "" },
    ]);
  });

  it("returns an empty list for empty input", () => {
    expect(parseCommits("")).toEqual([]);
  });
});

// Sample lines are real `git diff --stat` output (captured from a scratch repo), not hand-typed
// guesses - git pads paths to the longest one in the block and uses a literal " | " separator.
describe("parseStatFiles", () => {
  const stat = [
    " src/app.tsx             | 5 +++--",
    " bin.dat                 | Bin 7 -> 15 bytes",
    " file.txt => notes.txt   | 1 +",
    " src/{old => new}/mod.rs | 0",
    " 4 files changed, 6 insertions(+), 2 deletions(-)",
  ].join("\n");

  it("parses a modified file's path and +/- bar counts", () => {
    expect(parseStatFiles(stat)[0]).toEqual({ path: "src/app.tsx", adds: 3, dels: 2, binary: false });
  });

  it("marks a `Bin ... bytes` line as binary with no adds/dels", () => {
    expect(parseStatFiles(stat)[1]).toEqual({ path: "bin.dat", adds: 0, dels: 0, binary: true });
  });

  it("parses a plain rename line (`old => new`) into path + renamedFrom", () => {
    expect(parseStatFiles(stat)[2]).toEqual({
      path: "notes.txt",
      renamedFrom: "file.txt",
      adds: 1,
      dels: 0,
      binary: false,
    });
  });

  it("expands a brace rename (`prefix/{old => new}/suffix`) to full paths", () => {
    expect(parseStatFiles(stat)[3]).toEqual({
      path: "src/new/mod.rs",
      renamedFrom: "src/old/mod.rs",
      adds: 0,
      dels: 0,
      binary: false,
    });
  });

  it("drops the trailing summary line (it has no ` | ` column and would misparse as a path)", () => {
    expect(parseStatFiles(stat)).toHaveLength(4);
  });

  it("returns an empty list for empty input", () => {
    expect(parseStatFiles("")).toEqual([]);
  });
});

describe("GitExplorerPanel", () => {
  it("shows a designed empty state and fetches nothing when no lane is selected", () => {
    render(() => <GitExplorerPanel fleet={fleetWith(null)} />);

    expect(screen.getByText("No lane selected")).toBeInTheDocument();
    expect(screen.getByText(/Select a lane in the fleet/)).toBeInTheDocument();
    expect(calls.list).toHaveLength(0);
  });

  it("renders the header's branch name plus ahead/behind/dirty badges from lane.state", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    expect(await screen.findByText("feat/desktop")).toBeInTheDocument();
    expect(screen.getByTitle("Git tracking: 2 ahead, 1 behind upstream")).toBeInTheDocument();
    expect(screen.getByTitle("2 uncommitted files (1 staged, 0 unstaged, 1 untracked)")).toBeInTheDocument();
  });

  it("marks the header when the lane's git state is the last one seen", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    const hung = lane();
    hung.state = { ...hung.state, last_known: true } as Lane["state"];
    render(() => <GitExplorerPanel fleet={fleetWith(hung)} />);

    expect(await screen.findByText("last known")).toHaveAttribute(
      "title",
      "Showing last confirmed state while the folder or probe recovers.",
    );
  });

  it("shows no last-known mark for a lane whose folder answers", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    expect(await screen.findByText("feat/desktop")).toBeInTheDocument();
    expect(screen.queryByText("last known")).toBeNull();
  });

  it("renders the branch section from lane.diff, including the truncation note", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "abc1234 Fix the thing\ndef5678 Add the other thing\n",
      commits_truncated: true,
      committed_stat: " 2 files changed, 10 insertions(+), 1 deletion(-)",
      uncommitted_stat: "",
      untracked: 0,
    };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    expect(await screen.findByText("Fix the thing")).toBeInTheDocument();
    expect(screen.getByText("Add the other thing")).toBeInTheDocument();
    expect(screen.getByText("abc1234")).toBeInTheDocument();
    expect(screen.getByText(/2 commits ahead of/)).toBeInTheDocument();
    expect(screen.getByText("main", { selector: "span.font-mono" })).toBeInTheDocument();
    expect(screen.getByText("Showing the most recent 20 commits.")).toBeInTheDocument();
    expect(screen.getByText("2 files changed, 10 insertions(+), 1 deletion(-)")).toBeInTheDocument();
  });

  it("shows a 'nothing ahead' empty state when there are no commits ahead of base", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    expect(await screen.findByText(/Nothing ahead of/)).toBeInTheDocument();
    expect(screen.getByText("main", { selector: "span.font-mono" })).toBeInTheDocument();
  });

  it("renders commit.recent as the History section: short oid, summary, relative time, author", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [
      commit({ oid: "0123456789abcdef0123456789abcdef01234567", summary: "Add the analytical engine", author_name: "Ada Lovelace", time: new Date(Date.now() - 5 * 60_000).toISOString() }),
    ];
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    expect(await screen.findByText("Add the analytical engine")).toBeInTheDocument();
    expect(screen.getByText("0123456")).toBeInTheDocument();
    expect(screen.getByText("Ada Lovelace")).toBeInTheDocument();
    expect(screen.getByText("5m ago")).toBeInTheDocument();
  });

  // Growing row text must shrink and truncate while fixed metadata stays visible; jsdom checks
  // these structural constraints.
  it("truncates the growing summary text (not the trailing metadata columns) in every row type", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "abc1234 A very very very long commit summary that could overflow the narrow rail\n",
      committed_stat: "",
      uncommitted_stat: " src/a/very/deeply/nested/path/that/is/quite/long/indeed.ts | 12 +++++-----\n",
      untracked: 0,
    };
    responses.history = [
      commit({
        oid: "0123456789abcdef0123456789abcdef01234567",
        summary: "Another very very very long commit summary that could overflow the narrow rail",
        author_name: "Ada Lovelace",
      }),
    ];
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    const branchSummary = await screen.findByText(/A very very very long commit summary/);
    expect(branchSummary).toHaveClass("min-w-0", "flex-1", "truncate");
    const branchOid = within(branchSummary.closest("li")!).getByText("abc1234");
    expect(branchOid).toHaveClass("shrink-0");

    const historySummary = screen.getByText(/Another very very very long commit summary/);
    expect(historySummary).toHaveClass("min-w-0", "flex-1", "truncate");
    const historyRow = historySummary.closest("li")!;
    expect(within(historyRow).getByText("Ada Lovelace")).toHaveClass("shrink-0");
    expect(within(historyRow).getByText("0123456")).toHaveClass("shrink-0");

    // Working-tree file row (StatFileRowView) - open it via the Working tree section, which is
    // expanded by default.
    const fileSummary = screen.getByTitle("src/a/very/deeply/nested/path/that/is/quite/long/indeed.ts");
    expect(fileSummary).toHaveClass("min-w-0", "flex-1");
    expect(within(fileSummary).getByText("indeed.ts")).toHaveClass("shrink-0", "truncate");
    expect(within(fileSummary).getByText("src/a/very/deeply/nested/path/that/is/quite/long/")).toHaveClass("min-w-0", "truncate");
  });

  it("shows an empty state for History when the lane has no recorded commits", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    expect(await screen.findByText("No commits recorded for this lane yet.")).toBeInTheDocument();
  });

  it("shows a friendly error with a retry that re-fetches", async () => {
    responses.diffError = "no such file or directory (os error 2)";
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    expect(await screen.findByText("Couldn't load git status")).toBeInTheDocument();
    expect(screen.getByText(/git isn't installed/)).toBeInTheDocument();
    const callsBeforeRetry = calls.list.length;

    responses.diffError = null;
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    fireEvent.click(screen.getByText("Retry"));

    await waitFor(() => expect(calls.list.length).toBeGreaterThan(callsBeforeRetry));
    await waitFor(() => expect(screen.queryByText("Couldn't load git status")).not.toBeInTheDocument());
  });

  it("shows nothing from the lane just left when the next lane's load fails", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "abc1234 only on the first lane",
      committed_stat: "",
      uncommitted_stat: "",
      untracked: 0,
    };
    responses.history = [];
    const [current, setCurrent] = createSignal<Lane>(lane({ id: 7 }));
    const fleet = { selectedLane: current } as unknown as FleetStore;
    render(() => <GitExplorerPanel fleet={fleet} />);
    expect(await screen.findByText("only on the first lane")).toBeInTheDocument();

    responses.diffError = "This folder is not answering";
    setCurrent(
      lane({
        id: 8,
        worktree: { id: 4, repo_id: 2, path: "/code/repomon-wt/hung", branch: "hung", head: "def", is_main: false, name: "hung" },
      }),
    );

    expect(await screen.findByText("Couldn't load git status")).toBeInTheDocument();
    expect(screen.queryByText("only on the first lane")).not.toBeInTheDocument();
    // Nothing was read, so "no commits yet" would be a guess.
    expect(screen.getByText("History unavailable.")).toBeInTheDocument();
    expect(screen.queryByText("No commits recorded for this lane yet.")).not.toBeInTheDocument();
  });

  it("refetches when the selected lane changes, in place", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    const [current, setCurrent] = createSignal<Lane>(lane({ id: 7 }));
    const fleet = { selectedLane: current } as unknown as FleetStore;
    render(() => <GitExplorerPanel fleet={fleet} />);

    await screen.findByText("feat/desktop");
    const diffCallsForFirstLane = calls.list.filter((c) => c.method === "lane.diff").length;
    expect(diffCallsForFirstLane).toBeGreaterThan(0);

    setCurrent(
      lane({
        id: 8,
        worktree: { id: 4, repo_id: 2, path: "/code/repomon-wt/other", branch: "chore/other", head: "def", is_main: false, name: "other" },
      }),
    );

    expect(await screen.findByText("chore/other")).toBeInTheDocument();
    expect(calls.list.filter((c) => c.method === "lane.diff").length).toBeGreaterThan(diffCallsForFirstLane);
  });
});

// `dirty` drives the Working tree section directly (same field the header's dirty badge reads),
// with `ahead`/`behind` zeroed so their header badge never contributes a stray digit that could
// collide with a count asserted in these tests.
function dirtyLane(dirty: { staged: number; unstaged: number; untracked: number }, overrides: Partial<Lane> = {}): Lane {
  const base = lane();
  return lane({ state: { ...base.state, ahead: 0, behind: 0, dirty }, ...overrides });
}

describe("GitExplorerPanel Working tree section", () => {
  it("shows a quiet 'Working tree clean' row when nothing is staged, unstaged, or untracked", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 0, unstaged: 0, untracked: 0 }))} />);

    expect(await screen.findByText("Working tree")).toBeInTheDocument();
    expect(await screen.findByText("Working tree clean")).toBeInTheDocument();
    expect(screen.queryByText("Changes")).not.toBeInTheDocument();
    expect(screen.queryByText("Untracked")).not.toBeInTheDocument();
  });

  it("renders one honest 'Changes' group (not a staged/unstaged split) plus per-file rows, and a count-only 'Untracked' group", async () => {
    // uncommitted_stat is `git diff HEAD --stat` - it already mixes staged and unstaged hunks
    // into one line per file, so there's no way to attribute a given row to one or the other.
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " apps/desktop/src/App.tsx | 5 +++--\n new-thing.md             | 2 ++\n 2 files changed, 5 insertions(+), 2 deletions(-)\n",
      untracked: 1,
    };
    responses.history = [];
    // staged+unstaged (3) deliberately differs from staged+unstaged+untracked (4, the header's
    // dirty-badge total) so every asserted digit below is unambiguous.
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 2, untracked: 1 }))} />);

    expect(await screen.findByTitle("4 uncommitted files (1 staged, 2 unstaged, 1 untracked)")).toBeInTheDocument();

    // "Changes" group: header count is DirtyState's staged+unstaged (3), same source of truth as
    // the header badge above, described honestly as "1 staged · 2 unstaged" rather than split.
    expect(await screen.findByText("Changes")).toBeInTheDocument();
    expect(screen.getByText("3")).toBeInTheDocument();
    expect(screen.getByText("1 staged · 2 unstaged")).toBeInTheDocument();

    // Per-file rows parsed from uncommitted_stat: dir muted, basename emphasized, +/- colored.
    expect(screen.getByText("apps/desktop/src/")).toBeInTheDocument();
    expect(screen.getByText("App.tsx")).toBeInTheDocument();
    expect(screen.getByText("+3")).toBeInTheDocument();
    expect(screen.getByText("-2")).toBeInTheDocument();
    expect(screen.getByText("new-thing.md")).toBeInTheDocument();
    expect(screen.getByText("+2")).toBeInTheDocument();

    // "Untracked": count-only (no filenames available from lane.diff or the live dirty walk).
    expect(screen.getByText("Untracked")).toBeInTheDocument();
    expect(screen.getByText("1")).toBeInTheDocument();
    expect(screen.getByText("1 file not tracked by git")).toBeInTheDocument();
    expect(screen.getByText("U")).toBeInTheDocument();
  });

  it("pluralizes and omits the Changes group entirely when only untracked files are dirty", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 2 };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 0, unstaged: 0, untracked: 2 }))} />);

    expect(await screen.findByText("Untracked")).toBeInTheDocument();
    expect(screen.getByText("2 files not tracked by git")).toBeInTheDocument();
    expect(screen.queryByText("Changes")).not.toBeInTheDocument();
  });

  it("shows an honest fallback when DirtyState says there are changes but uncommitted_stat has no file lines for them", async () => {
    // The two counts come from different code paths (gix's live status walk vs. a shelled-out
    // `git diff --stat`), so they can legitimately disagree for one in-flight snapshot.
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))} />);

    expect(await screen.findByText("Changes")).toBeInTheDocument();
    expect(screen.getByText("No per-file details available.")).toBeInTheDocument();
  });

  it("collapses and re-expands the Changes file list on click, leaving the group's counts visible", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " App.tsx | 1 +\n 1 file changed, 1 insertion(+)\n",
      untracked: 0,
    };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))} />);

    const toggle = await screen.findByRole("button", { name: /Changes/ });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("App.tsx")).toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText("App.tsx")).not.toBeInTheDocument();
    expect(screen.getByText("1 staged · 0 unstaged")).toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("App.tsx")).toBeInTheDocument();
  });
});

describe("GitExplorerPanel Diff view", () => {
  const PATCH = [
    "diff --git a/App.tsx b/App.tsx",
    "index 1111111..2222222 100644",
    "--- a/App.tsx",
    "+++ b/App.tsx",
    "@@ -1,2 +1,3 @@",
    " line one",
    "+line two",
    " line three",
    "",
  ].join("\n");

  it("clicking a Working-tree file row loads the patch and shows that file's diff card", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " App.tsx | 1 +\n 1 file changed, 1 insertion(+)\n",
      untracked: 0,
      patch: PATCH,
      patch_truncated: false,
    };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))} />);

    const row = await screen.findByRole("button", { name: /App\.tsx/ });
    const diffCallsBeforeClick = calls.list.filter((c) => c.method === "lane.diff").length;
    fireEvent.click(row);

    // Opening the diff triggers a fresh `lane.diff` fetch (this time asking for the patch), and
    // the Working tree/Branch/History overview is replaced by the Diff view, not shown alongside it.
    await waitFor(() => expect(calls.list.filter((c) => c.method === "lane.diff").length).toBeGreaterThan(diffCallsBeforeClick));
    expect(await screen.findByRole("button", { name: "Close diff" })).toBeInTheDocument();
    expect(screen.queryByText("Working tree")).not.toBeInTheDocument();

    // The clicked file's card auto-expands (its added line is visible without a further click).
    expect(await screen.findByText("line two")).toBeInTheDocument();
  });

  it("closes back to the overview sections when the close button is clicked", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " App.tsx | 1 +\n 1 file changed, 1 insertion(+)\n",
      untracked: 0,
      patch: PATCH,
      patch_truncated: false,
    };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))} />);

    fireEvent.click(await screen.findByRole("button", { name: /App\.tsx/ }));
    fireEvent.click(await screen.findByRole("button", { name: "Close diff" }));

    expect(await screen.findByText("Working tree")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Close diff" })).not.toBeInTheDocument();
  });

  it("shows the truncation banner when the patch was capped", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " App.tsx | 1 +\n 1 file changed, 1 insertion(+)\n",
      untracked: 0,
      patch: PATCH,
      patch_truncated: true,
    };
    responses.history = [];
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))} />);

    fireEvent.click(await screen.findByRole("button", { name: /App\.tsx/ }));

    expect(await screen.findByRole("status")).toHaveTextContent("Diff truncated");
  });

  it("makes History commit rows clickable, opening that commit's detail via commit.show (item 6)", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [commit({ oid: "0123456789abcdef0123456789abcdef01234567", summary: "Add the analytical engine" })];
    responses.commitShow = commitShow({ oid: "0123456789abcdef0123456789abcdef01234567" });
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    const row = await screen.findByRole("button", { name: /Add the analytical engine/ });
    fireEvent.click(row);

    const showCall = await waitFor(() => {
      const c = calls.list.find((c) => c.method === "commit.show");
      expect(c).toBeDefined();
      return c!;
    });
    expect(showCall.params).toEqual({ lane_id: 7, oid: "0123456789abcdef0123456789abcdef01234567" });

    // Commit meta (author, relative+absolute date, full body) renders above the patch, and the
    // patch itself is rendered via the shared DiffView (its file card shows the changed path).
    expect(await screen.findByText("Add the analytical engine")).toBeInTheDocument();
    expect(screen.getByText("Explains why the engine was added.")).toBeInTheDocument();
    expect(screen.getByText("Ada Lovelace")).toBeInTheDocument();
    expect(screen.getByText("engine.ts")).toBeInTheDocument();
    // Same overview-replacing shape as the working-tree Diff view: Branch/Working tree/History
    // sections are gone while the commit view is open.
    expect(screen.queryByText("Working tree")).not.toBeInTheDocument();
  });

  it("makes Branch commit rows clickable too, and returns to the overview on close", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "abc1234 Fix the thing\n",
      committed_stat: "",
      uncommitted_stat: "",
      untracked: 0,
    };
    responses.history = [];
    responses.commitShow = commitShow({ oid: "abc1234full", summary: "Fix the thing" });
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    const row = await screen.findByRole("button", { name: /Fix the thing/ });
    fireEvent.click(row);

    await waitFor(() => {
      expect(calls.list.find((c) => c.method === "commit.show")?.params).toEqual({ lane_id: 7, oid: "abc1234" });
    });
    expect(await screen.findByLabelText("Close commit")).toBeInTheDocument();

    fireEvent.click(screen.getByLabelText("Close commit"));

    await waitFor(() => expect(screen.queryByLabelText("Close commit")).not.toBeInTheDocument());
    expect(await screen.findByText(/commits? ahead of/)).toBeInTheDocument();
  });

  it("shows a friendly error with retry when commit.show fails", async () => {
    responses.diff = { base: "main", merge_base: "abc0000", commits: "", committed_stat: "", uncommitted_stat: "", untracked: 0 };
    responses.history = [commit({ oid: "0123456789abcdef0123456789abcdef01234567", summary: "Add the analytical engine" })];
    responses.commitShowError = "no such file or directory (os error 2)";
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} />);

    fireEvent.click(await screen.findByRole("button", { name: /Add the analytical engine/ }));

    expect(await screen.findByText("Couldn't load commit")).toBeInTheDocument();
    const callsBeforeRetry = calls.list.length;

    responses.commitShowError = null;
    responses.commitShow = commitShow();
    fireEvent.click(screen.getByText("Retry"));

    await waitFor(() => expect(calls.list.length).toBeGreaterThan(callsBeforeRetry));
    await waitFor(() => expect(screen.queryByText("Couldn't load commit")).not.toBeInTheDocument());
  });

  it("returns to a working commit-row list after closing the working-tree diff view", async () => {
    // The working-tree Diff view and the commit view both replace the same overview sections, so
    // a commit row is only reachable once the tree diff is closed - this exercises that sequence
    // rather than a simultaneous click on a target that isn't in the DOM yet.
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " a.ts | 1 +\n",
      untracked: 0,
      patch: "diff --git a/a.ts b/a.ts\n@@ -0,0 +1 @@\n+x\n",
    };
    responses.history = [commit({ oid: "0123456789abcdef0123456789abcdef01234567", summary: "Add the analytical engine" })];
    responses.commitShow = commitShow();
    render(() => <GitExplorerPanel fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))} />);

    fireEvent.click(await screen.findByRole("button", { name: /a\.ts/ }));
    expect(await screen.findByTitle("Close diff")).toBeInTheDocument();

    fireEvent.click(screen.getByTitle("Close diff"));
    await waitFor(() => expect(screen.queryByTitle("Close diff")).not.toBeInTheDocument());

    fireEvent.click(await screen.findByRole("button", { name: /Add the analytical engine/ }));
    expect(await screen.findByLabelText("Close commit")).toBeInTheDocument();
  });
});

describe("panel.git keybinding (App integration)", () => {
  beforeEach(() => {
    Object.defineProperty(navigator, "platform", { value: "MacIntel", configurable: true });
  });

  afterEach(() => {
    localStorage.clear();
    document.documentElement.style.removeProperty("--right-panel-width");
  });

  function renderApp() {
    return render(() => (
      <App
        connectionSource={sourceFor({
          phase: "starting",
          endpoint: "Resolving local daemon endpoint",
          message: null,
          hint: null,
          log_path: null,
          daemon: null,
        })}
      />
    ));
  }

  it("opens the right panel already on the Git tab when closed", async () => {
    const { container } = renderApp();
    const toggle = within(container).getByRole("button", { name: "Repomind" });
    const gitButton = within(container).getByRole("button", { name: "Git" });
    expect(toggle).toHaveAttribute("aria-pressed", "false");

    fireEvent.keyDown(window, { key: "1", code: "Digit1", metaKey: true });

    // Only the active panel’s header button should report pressed.
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "true"));
    expect(toggle).toHaveAttribute("aria-pressed", "false");
  });

  it("closes the panel when mod+1 is pressed again while already on Git", async () => {
    const { container } = renderApp();
    const gitButton = within(container).getByRole("button", { name: "Git" });

    fireEvent.keyDown(window, { key: "1", code: "Digit1", metaKey: true });
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "true"));

    fireEvent.keyDown(window, { key: "1", code: "Digit1", metaKey: true });
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "false"));
  });

  it("switches to the Git tab without closing when the panel is open on another tab", async () => {
    const { container } = renderApp();
    const toggle = within(container).getByRole("button", { name: "Repomind" });
    const gitButton = within(container).getByRole("button", { name: "Git" });

    fireEvent.click(toggle);
    await waitFor(() => expect(toggle).toHaveAttribute("aria-pressed", "true"));
    expect(gitButton).toHaveAttribute("aria-pressed", "false");

    fireEvent.keyDown(window, { key: "1", code: "Digit1", metaKey: true });

    // Removed strip: assert the tab switch via the header buttons' own aria-pressed state.
    // Switching to Git un-lights Repomind (pressed state is tab-scoped, not rail-open-scoped).
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "true"));
    expect(toggle).toHaveAttribute("aria-pressed", "false");
  });
});

// Item 4: dedicated header buttons so the Git/Editor tabs don't require memorizing a shortcut or
// going through the Repomind button first.
describe("header Git/Editor buttons (App integration)", () => {
  beforeEach(() => {
    Object.defineProperty(navigator, "platform", { value: "MacIntel", configurable: true });
  });

  afterEach(() => {
    localStorage.clear();
    document.documentElement.style.removeProperty("--right-panel-width");
  });

  function renderApp() {
    return render(() => (
      <App
        connectionSource={sourceFor({
          phase: "starting",
          endpoint: "Resolving local daemon endpoint",
          message: null,
          hint: null,
          log_path: null,
          daemon: null,
        })}
      />
    ));
  }

  it("opens the rail already on the Git tab when closed, and mirrors the Repomind button's active styling", async () => {
    const { container } = renderApp();
    const gitButton = within(container).getByRole("button", { name: "Git" });
    expect(gitButton).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(gitButton);

    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "true"));
  });

  it("opens the rail already on the Editor tab when closed", async () => {
    const { container } = renderApp();
    const editorButton = within(container).getByRole("button", { name: "Editor" });
    expect(editorButton).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(editorButton);

    await waitFor(() => expect(editorButton).toHaveAttribute("aria-pressed", "true"));
  });

  it("closes the rail when clicking the Git header button again while already on Git", async () => {
    const { container } = renderApp();
    const gitButton = within(container).getByRole("button", { name: "Git" });

    fireEvent.click(gitButton);
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "true"));

    fireEvent.click(gitButton);
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "false"));
  });

  it("switches to the Editor tab without closing when the rail is open on Git, and updates both buttons' active state", async () => {
    const { container } = renderApp();
    const gitButton = within(container).getByRole("button", { name: "Git" });
    const editorButton = within(container).getByRole("button", { name: "Editor" });

    fireEvent.click(gitButton);
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "true"));
    expect(editorButton).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(editorButton);

    await waitFor(() => expect(editorButton).toHaveAttribute("aria-pressed", "true"));
    expect(gitButton).toHaveAttribute("aria-pressed", "false");
  });

  it("keeps the header buttons in sync with the mod+1 / mod+2 shortcuts (shared openPanelTab plumbing)", async () => {
    const { container } = renderApp();
    const gitButton = within(container).getByRole("button", { name: "Git" });
    const editorButton = within(container).getByRole("button", { name: "Editor" });

    fireEvent.keyDown(window, { key: "1", code: "Digit1", metaKey: true });
    await waitFor(() => expect(gitButton).toHaveAttribute("aria-pressed", "true"));

    fireEvent.keyDown(window, { key: "2", code: "Digit2", metaKey: true });
    await waitFor(() => expect(editorButton).toHaveAttribute("aria-pressed", "true"));
    expect(gitButton).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(editorButton);
    await waitFor(() => expect(editorButton).toHaveAttribute("aria-pressed", "false"));
  });
});

describe("GitExplorerPanel open in editor (F4)", () => {
  const PATCH = [
    "diff --git a/App.tsx b/App.tsx",
    "index 1111111..2222222 100644",
    "--- a/App.tsx",
    "+++ b/App.tsx",
    "@@ -10,3 +10,4 @@",
    " context line",
    "-removed line",
    "+added line",
    " trailing context",
    "",
  ].join("\n");

  it("clicking the Open in editor hover button on a file row opens at the first changed line", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " App.tsx | 1 +\n 1 file changed, 1 insertion(+)\n",
      untracked: 0,
      patch: PATCH,
      patch_truncated: false,
    };
    responses.history = [];

    const openAt = vi.fn();
    const onEnsureEditorOpen = vi.fn();
    const mockEditor = { openAt } as unknown as EditorStore;

    render(() => (
      <GitExplorerPanel
        fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))}
        editor={mockEditor}
        onEnsureEditorOpen={onEnsureEditorOpen}
      />
    ));

    const openBtn = await screen.findByRole("button", { name: "Open in editor" });
    fireEvent.click(openBtn);

    expect(onEnsureEditorOpen).toHaveBeenCalled();
    // In PATCH: line 10 is context, line 11 is remove/add
    expect(openAt).toHaveBeenCalledWith("App.tsx", 11, 1);
  });

  it("pressing Enter on a focused file row opens it in the center editor", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " App.tsx | 1 +\n 1 file changed, 1 insertion(+)\n",
      untracked: 0,
      patch: PATCH,
      patch_truncated: false,
    };
    responses.history = [];

    const openAt = vi.fn();
    const onEnsureEditorOpen = vi.fn();
    const mockEditor = { openAt } as unknown as EditorStore;

    render(() => (
      <GitExplorerPanel
        fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))}
        editor={mockEditor}
        onEnsureEditorOpen={onEnsureEditorOpen}
      />
    ));

    const row = await screen.findByRole("button", { name: /App\.tsx/ });
    fireEvent.keyDown(row, { key: "Enter" });

    expect(onEnsureEditorOpen).toHaveBeenCalled();
    expect(openAt).toHaveBeenCalledWith("App.tsx", 11, 1);
  });

  it("right-clicking file row opens context menu with Open in editor", async () => {
    responses.diff = {
      base: "main",
      merge_base: "abc0000",
      commits: "",
      committed_stat: "",
      uncommitted_stat: " App.tsx | 1 +\n 1 file changed, 1 insertion(+)\n",
      untracked: 0,
      patch: PATCH,
      patch_truncated: false,
    };
    responses.history = [];

    const openAt = vi.fn();
    const onEnsureEditorOpen = vi.fn();
    const mockEditor = { openAt } as unknown as EditorStore;

    render(() => (
      <GitExplorerPanel
        fleet={fleetWith(dirtyLane({ staged: 1, unstaged: 0, untracked: 0 }))}
        editor={mockEditor}
        onEnsureEditorOpen={onEnsureEditorOpen}
      />
    ));

    const row = await screen.findByRole("button", { name: /App\.tsx/ });
    fireEvent.contextMenu(row);

    const menuBtn = await screen.findByRole("menuitem", { name: "Open in editor" });
    fireEvent.click(menuBtn);

    expect(onEnsureEditorOpen).toHaveBeenCalled();
    expect(openAt).toHaveBeenCalledWith("App.tsx", 11, 1);
  });
});

// Ported from qa/pr94/GitExplorerPanel.ime-audit.test.tsx without a global fake clock.
describe("IME Git row integration", () => {
  it.each([false, true])("opens a file row after composition in another input, ended=%s", async (ended) => {
    responses.diff = {
      base: "main", merge_base: "abc", commits: "", committed_stat: "",
      uncommitted_stat: " src/main.ts | 1 +\n", untracked: 0,
    };
    const openAt = vi.fn().mockResolvedValue(undefined);
    const editor = { openAt } as unknown as EditorStore;
    render(() => <GitExplorerPanel fleet={fleetWith(lane())} editor={editor} />);
    const row = (await screen.findByTitle("src/main.ts")).closest("button")!;
    const input = document.createElement("input");
    document.body.append(input);
    try {
      input.focus();
      fireEvent.compositionStart(input);
      if (ended) fireEvent.compositionEnd(input);
      row.focus();
      fireEvent.keyDown(row, { key: "Enter", keyCode: 13, isComposing: false });
      await waitFor(() => expect(openAt).toHaveBeenCalledWith("src/main.ts", 1, 1));
    } finally {
      input.remove();
    }
  });
});
