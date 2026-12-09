import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import App from "./App";
import type { ConnectionSnapshot, ConnectionSource } from "./ipc/connection";
import type { FleetSource } from "./stores/fleet";
import { formatChord } from "./keymap";
import { SHORTCUTS_HINT_LAUNCH_COUNT_KEY } from "./stores/uiSettings";
import { resetConnectionEpochForTests } from "./stores/connectionEpoch";
import { controllerLane, home } from "./test/repomindFixtures";

function sourceFor(snapshot: ConnectionSnapshot): ConnectionSource {
  return {
    current: async () => snapshot,
    subscribe: async () => () => undefined,
  };
}

describe("Repomon desktop shell", () => {
  beforeAll(() => {
    // Pin the platform because these fixtures use Meta as the macOS modifier and jsdom reports no
    // platform.
    Object.defineProperty(navigator, "platform", { value: "MacIntel", configurable: true });
  });

  // Unmount listeners after each test so a previous App cannot consume the current test’s keyboard
  // event.
  afterEach(() => {
    cleanup();
  });

  it("renders the mission control frame and connection rail", () => {
    render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    expect(screen.getByRole("heading", { name: "Repomon" })).toBeInTheDocument();
    expect(screen.getByRole("navigation", { name: "Fleet" })).toBeInTheDocument();
    expect(screen.getByRole("main", { name: "Terminal bay" })).toBeInTheDocument();
    expect(screen.getByRole("complementary", { name: "Repomind" })).toBeInTheDocument();
    expect(screen.getByRole("status", { name: "Daemon connection" })).toBeInTheDocument();
  });

  it("shows live daemon metrics when the host connects", async () => {
    // The daemon counts 1479 lane rows, long-gone lanes included; the footer counts listed lanes.
    const lanes = [controllerLane([]), { ...controllerLane([]), id: 91, worktree: { ...controllerLane([]).worktree, id: 91, name: "feat" } }];
    const fleetSource: FleetSource = {
      load: async () => ({ repos: [home], lanes, usage: [], terminals: [], sortReposByActivity: null, sortMode: null, tabSortMode: null }),
      refreshUsage: async () => undefined,
      subscribe: async () => () => undefined,
    };
    render(() => <App fleetSource={fleetSource} connectionSource={sourceFor({
      phase: "connected",
      endpoint: "/tmp/repomon.sock",
      message: null,
      hint: null,
      log_path: null,
      daemon: {
        uptime_secs: 3661,
        repos: 3,
        lanes: 1479,
        db_size_bytes: 4096,
        version: "0.5.0",
      },
    })} />);

    await waitFor(() => {
      expect(screen.getByText("Connected")).toBeInTheDocument();
      expect(screen.getByText(/daemon 0\.5\.0/)).toBeInTheDocument();
      expect(screen.getAllByText("0/3 repos · 0/2 lanes").length).toBeGreaterThanOrEqual(2);
      expect(screen.getByText("Uptime 1h 01m")).toBeInTheDocument();
    });
    expect(screen.queryByText(/1479 lanes/)).toBeNull();
  });

  it("makes a lost connection actionable", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "retrying",
      endpoint: "\\\\.\\pipe\\repomon-azama",
      message: "the daemon started and exited immediately (exit code -1073741515 / 0xC0000135)",
      hint: "The Visual C++ runtime is missing or is the wrong architecture, so the daemon dies before it starts.",
      log_path: "C:\\logs\\repomond.out.log",
      daemon: null,
    })} />);

    await waitFor(() => {
      expect(screen.getByText("Reconnecting")).toBeInTheDocument();
      expect(screen.getByText(/exited immediately/)).toBeInTheDocument();
    });
    // The pill alone is a dead end; the retrying state has to carry the fix and a way to report it.
    const trouble = within(container).getByTestId("connection-trouble");
    expect(within(trouble).getByText(/Visual C\+\+ runtime is missing/)).toBeInTheDocument();
    expect(within(trouble).queryByRole("button", { name: "Start daemon" })).not.toBeInTheDocument();
    expect(within(trouble).getByRole("button", { name: "Show log" })).toBeInTheDocument();
    expect(within(trouble).getByRole("button", { name: "Copy diagnostics" })).toBeInTheDocument();
    // The report is a row of the layout, not an overlay on top of the workspace, and it is
    // announced politely: reconnecting is a wait, not an alarm.
    const strip = within(container).getByTestId("connection-strip");
    expect(strip.className).not.toMatch(/\bfixed\b/);
    expect(strip).toHaveAttribute("role", "status");
    expect(within(strip).getByText("Reconnecting to the daemon.")).toBeInTheDocument();
    // An unreachable daemon reports no counts, so the rail prints none.
    expect(within(container).queryByText(/repos? ·/)).toBeNull();
    expect(within(container).queryByText(/Uptime/)).toBeNull();
  });

  it("does not render the trouble strip while starting or connecting", async () => {
    vi.useFakeTimers();
    try {
      for (const phase of ["starting", "connecting"] as const) {
        const { container, unmount } = render(() => (
          <App
            connectionSource={sourceFor({
              phase,
              endpoint: "/tmp/repomon.sock",
              message: "waiting",
              hint: "still booting",
              log_path: "/tmp/repomond.out.log",
              daemon: null,
            })}
          />
        ));
        await vi.advanceTimersByTimeAsync(5000);
        expect(within(container).getByTestId("connection-strip")).toBeInTheDocument();
        expect(container.querySelector("[data-testid='connection-trouble']")).toBeNull();
        unmount();
      }
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the trouble row out of the rail while the daemon is healthy", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "connected",
      endpoint: "/tmp/repomon.sock",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    await waitFor(() => {
      expect(within(container).getByText("Connected")).toBeInTheDocument();
    });
    expect(container.querySelector("[data-testid='connection-trouble']")).toBeNull();
  });

  it("surfaces fleet loading errors instead of failing silently", async () => {
    const fleetSource: FleetSource = {
      load: async () => { throw new Error("fleet sync failed"); },
      refreshUsage: async () => undefined,
      subscribe: async () => () => undefined,
    };
    render(() => <App connectionSource={sourceFor({
      phase: "connected",
      endpoint: "/tmp/repomon.sock",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} fleetSource={fleetSource} />);

    expect(await screen.findByText("fleet sync failed")).toBeInTheDocument();
  });

  it("keeps the terminal workspace and its panes mounted under the home screen", async () => {
    // jsdom gaps the terminal pane hits while mounting.
    Element.prototype.scrollIntoView = () => undefined;
    HTMLCanvasElement.prototype.getContext = (() => null) as typeof HTMLCanvasElement.prototype.getContext;
    const repo = { id: 1, path: "/code/repomon", name: "repomon", added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null };
    const fleetSource: FleetSource = {
      load: async () => ({
        repos: [repo],
        lanes: [{
          id: 10,
          repo,
          worktree: { id: 1, repo_id: 1, path: "/code/repomon", branch: "main", head: "abc", is_main: true, name: "main" },
          state: { worktree_id: 1, head: "abc", branch: "main", upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, last_change_at: null, locked: false, prunable: false },
          agent_sessions: [{
            id: 1, agent: "codex", repo_id: 1, worktree_id: 1, started_at: "2026-07-20T00:00:00Z", last_activity_at: "2026-07-20T00:00:00Z", ended_at: null,
            manifest_path: "", tool_call_count: 0, title: "Ship", status: "running", external: false, session_id: "s1", resume_at: null, inferred: false,
            tmux_window: "lane-10-1", last_message: null, pending_prompt: null, stale: false, config_dir: null, custom_label: null, generated_label: null,
          }],
          last_activity_at: "2026-07-20T00:00:00Z",
          pinned: false,
          role: null,
        }],
        usage: [], terminals: [], sortReposByActivity: false, sortMode: "default", tabSortMode: "activity",
      }),
      refreshUsage: async () => undefined,
      subscribe: async () => () => undefined,
    };
    // The pane is a lazy chunk; resolve it up front so the waits below measure the app, not the import.
    await import("./components/TerminalPane");
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "connected", endpoint: "/tmp/repomon.sock", message: null, hint: null, log_path: null, daemon: null,
    })} fleetSource={fleetSource} />);
    const bay = within(container).getByRole("main", { name: "Terminal bay" });
    const pane = () => bay.querySelector<HTMLElement>(".terminal-layout > div");

    await waitFor(() => expect(pane()?.querySelector("section")).toBeTruthy());
    const mounted = pane()!;
    const section = mounted.querySelector("section");
    const workspaceLayer = mounted.closest(".absolute.inset-0") as HTMLElement;
    expect(workspaceLayer.classList.contains("warm-terminal-hidden")).toBe(false);

    const fleetNav = within(container).getByRole("navigation", { name: "Fleet" });
    fireEvent.click(within(fleetNav).getByText("Home"));
    await waitFor(() => expect(workspaceLayer.classList.contains("warm-terminal-hidden")).toBe(true));
    // The home screen covers the workspace; it does not replace it.
    expect(workspaceLayer.getAttribute("aria-hidden")).toBe("true");
    expect(pane()).toBe(mounted);
    expect(mounted.isConnected).toBe(true);
    expect(bay.querySelector(".home-screen")).toBeTruthy();

    fireEvent.click(within(fleetNav).getAllByText("main")[0]);
    await waitFor(() => expect(workspaceLayer.classList.contains("warm-terminal-hidden")).toBe(false));
    expect(pane()).toBe(mounted);
    expect(mounted.querySelector("section")).toBe(section);
    expect(bay.querySelector(".home-screen")).toBeNull();
  }, 20_000);

  it("reloads the fleet when the native connection was re-established, and only then", async () => {
    resetConnectionEpochForTests();
    const base: ConnectionSnapshot = { phase: "connected", endpoint: "/tmp/repomon.sock", message: null, hint: null, log_path: null, daemon: null };
    // `epoch` is the native client's connection generation; older shells do not send it.
    const withEpoch = (epoch: number) => ({ ...base, epoch }) as ConnectionSnapshot;
    let push!: (snapshot: ConnectionSnapshot) => void;
    const connectionSource: ConnectionSource = {
      current: async () => withEpoch(1),
      subscribe: async (onSnapshot) => { push = onSnapshot; return () => undefined; },
    };
    const load = vi.fn(async () => ({ repos: [], lanes: [], usage: [], terminals: [], sortReposByActivity: null, sortMode: null, tabSortMode: null }));
    const fleetSource: FleetSource = { load, refreshUsage: async () => undefined, subscribe: async () => () => undefined };
    render(() => <App connectionSource={connectionSource} fleetSource={fleetSource} />);

    await waitFor(() => expect(load).toHaveBeenCalled());
    await new Promise((resolve) => setTimeout(resolve, 20));
    const before = load.mock.calls.length;

    // The status poll republishes the same snapshot every two seconds: not a reconnect.
    push(withEpoch(1));
    push(base);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(load.mock.calls.length).toBe(before);

    push(withEpoch(2));
    await waitFor(() => expect(load.mock.calls.length).toBe(before + 1));
  });

  it("drives the Extensions panel from the keymap table, not a bare digit", async () => {
    // Scoped to this render's container: earlier tests in this file leave their DOM mounted
    // (no cleanup wired up), so an unscoped query would see every prior "Extensions" button too.
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const extensions = within(container).getByRole("button", { name: "Extensions" });
    expect(extensions).toHaveAttribute("aria-pressed", "false");

    // Bare keys must remain available to the focused terminal.
    fireEvent.keyDown(window, { key: "6", code: "Digit6" });
    expect(extensions).toHaveAttribute("aria-pressed", "false");

    fireEvent.keyDown(window, { key: "6", code: "Digit6", metaKey: true });
    await waitFor(() => expect(extensions).toHaveAttribute("aria-pressed", "true"));

    fireEvent.keyDown(window, { key: "6", code: "Digit6", metaKey: true });
    await waitFor(() => expect(extensions).toHaveAttribute("aria-pressed", "false"));
  });

  it("shows the real keymap.ts chord in header toolbar button titles, not hand-written text", () => {
    // Shortcut titles must match the registry.
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const extensions = within(container).getByRole("button", { name: "Extensions" });
    expect(extensions).toHaveAttribute("title", `Extensions (${formatChord("mod+6")})`);

    const settings = within(container).getByRole("button", { name: "Settings" });
    expect(settings).toHaveAttribute("title", `Settings (${formatChord("mod+,")})`);
  });

  it("toggles the fleet-wide Multitasking workspace and hides the lane sidebar", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const button = within(container).getByRole("button", { name: "Multitasking" });
    expect(button).toHaveAttribute("aria-pressed", "false");
    expect(within(container).getByRole("navigation", { name: "Fleet" })).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "5", code: "Digit5", metaKey: true });
    await waitFor(() => expect(button).toHaveAttribute("aria-pressed", "true"));
    expect(within(container).queryByRole("navigation", { name: "Fleet" })).not.toBeInTheDocument();
    expect(within(container).getByText("Multitasking", { selector: ".section-label" })).toBeInTheDocument();

    fireEvent.click(button);
    await waitFor(() => expect(button).toHaveAttribute("aria-pressed", "false"));
    expect(within(container).getByRole("navigation", { name: "Fleet" })).toBeInTheDocument();
  });

  it("exits Multitasking before opening every right-rail panel", async () => {
    localStorage.setItem("repomon.repomind_open", "false");
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const multitasking = within(container).getByRole("button", { name: "Multitasking" });
    for (const panel of ["Repomail", "Git", "Editor", "Supervision", "Repomind"]) {
      if (multitasking.getAttribute("aria-pressed") !== "true") fireEvent.click(multitasking);
      await waitFor(() => expect(multitasking).toHaveAttribute("aria-pressed", "true"));
      const panelButton = within(container).getByRole("button", { name: panel });
      fireEvent.click(panelButton);
      await waitFor(() => {
        expect(multitasking).toHaveAttribute("aria-pressed", "false");
        expect(panelButton).toHaveAttribute("aria-pressed", "true");
      });
    }
    localStorage.setItem("repomon.repomind_open", "false");
  });

  it("opens and closes the Repomail panel with mod+8", async () => {
    localStorage.setItem("repomon.repomind_open", "false");
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const button = within(container).getByRole("button", { name: "Repomail" });
    expect(button).toHaveAttribute("aria-pressed", "false");

    fireEvent.keyDown(window, { key: "8", code: "Digit8", metaKey: true });
    await waitFor(() => expect(button).toHaveAttribute("aria-pressed", "true"));
    const panel = within(container).getByRole("complementary", { name: "Repomind" });
    expect(within(panel).getByText("Repomail", { selector: "span.text-xs.font-semibold" })).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "8", code: "Digit8", metaKey: true });
    await waitFor(() => expect(button).toHaveAttribute("aria-pressed", "false"));
  });

  it("ignores a shortcut keydown whose default was already prevented by another handler (item 6)", async () => {
    // A capture-phase handler consumes the event before App to verify focused controls take
    // precedence.
    localStorage.setItem("repomon.repomind_open", "false");
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const button = within(container).getByRole("button", { name: "Repomail" });
    expect(button).toHaveAttribute("aria-pressed", "false");

    const preventer = (e: KeyboardEvent) => e.preventDefault();
    window.addEventListener("keydown", preventer, true);
    try {
      fireEvent.keyDown(window, { key: "8", code: "Digit8", metaKey: true });
    } finally {
      window.removeEventListener("keydown", preventer, true);
    }

    // Give any (incorrect) handling a turn before asserting nothing changed.
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(button).toHaveAttribute("aria-pressed", "false");
  });

  it("opens settings on the system tab when the footer connection pill is clicked", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "connected",
      endpoint: "/tmp/repomon.sock",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const connectionButton = within(container).getByRole("button", { name: "View system health and daemon connection" });
    expect(connectionButton).toBeInTheDocument();

    fireEvent.click(connectionButton);

    const systemTab = await screen.findByRole("tab", { name: "System" });
    expect(systemTab).toBeInTheDocument();
    expect(systemTab).toHaveAttribute("aria-selected", "true");
  });

  it("mounts first-run onboarding wizard when repos=0 and onboarding not completed", async () => {
    localStorage.removeItem("repomon:onboarding-completed");
    localStorage.removeItem("repomon:onboarding-step");
    const fleetSource: FleetSource = {
      load: async () => ({
        repos: [],
        lanes: [],
        usage: [],
        terminals: [],
        sortReposByActivity: null, sortMode: null, tabSortMode: null,
      }),
      refreshUsage: async () => undefined,
      subscribe: async () => () => undefined,
    };

    const { container } = render(() => (
      <App
        connectionSource={sourceFor({
          phase: "connected",
          endpoint: "/tmp/repomon.sock",
          message: null,
          hint: null,
          log_path: null,
          daemon: null,
        })}
        fleetSource={fleetSource}
      />
    ));

    await waitFor(() => {
      expect(within(container).getByTestId("onboarding-wizard")).toBeInTheDocument();
      expect(within(container).getByText("Set up Repomon")).toBeInTheDocument();
    });

    const skipBtn = within(container).getByRole("button", { name: "Skip setup" });
    fireEvent.click(skipBtn);

    await waitFor(() => {
      expect(within(container).queryByTestId("onboarding-wizard")).not.toBeInTheDocument();
      expect(localStorage.getItem("repomon:onboarding-completed")).toBe("true");
    });
  });

  // The two full-window headers (the shell's and the wizard's) are one component, so the macOS
  // traffic-light inset and the brand treatment cannot drift apart between them. Before this,
  // the wizard drew its own header and its mark sat under the traffic lights.
  it("draws the same brand lockup in the shell header and the wizard header", async () => {
    localStorage.removeItem("repomon:onboarding-completed");
    localStorage.removeItem("repomon:onboarding-step");
    const fleetSource: FleetSource = {
      load: async () => ({
        repos: [],
        lanes: [],
        usage: [],
        terminals: [],
        sortReposByActivity: null, sortMode: null, tabSortMode: null,
      }),
      refreshUsage: async () => undefined,
      subscribe: async () => () => undefined,
    };

    const { container } = render(() => (
      <App
        connectionSource={sourceFor({
          phase: "connected",
          endpoint: "/tmp/repomon.sock",
          message: null,
          hint: null,
          log_path: null,
          daemon: null,
        })}
        fleetSource={fleetSource}
      />
    ));

    await waitFor(() => {
      expect(within(container).getByTestId("onboarding-wizard")).toBeInTheDocument();
    });

    const headers = Array.from(container.querySelectorAll("[data-window-chrome]"));
    expect(headers).toHaveLength(2);

    const lockups = headers.map((header) => header.querySelector("[data-brand-lockup]"));
    expect(lockups.every(Boolean)).toBe(true);
    // navigator.platform is pinned to macOS for this file, so both must carry the inset.
    for (const header of headers) expect(header.className).toContain("pl-[78px]");
    // Same component, same mark: compare the drawn glyph rather than the wrapper, which differs
    // by design (the shell's lockup opens Settings, the wizard's is inert).
    const marks = lockups.map((lockup) => lockup!.querySelector("svg")!.outerHTML);
    expect(marks[0]).toBe(marks[1]);
    expect(lockups.map((lockup) => lockup!.textContent)).toEqual(["Repomon", "Repomon"]);
  });

  it("does not mount onboarding wizard if user already has repositories", async () => {
    localStorage.removeItem("repomon:onboarding-completed");
    localStorage.removeItem("repomon:onboarding-step");
    const fleetSource: FleetSource = {
      load: async () => ({
        repos: [{ id: 1, name: "repo-1", path: "/path/to/1", added_at: "2026-08-01T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null }],
        lanes: [],
        usage: [],
        terminals: [],
        sortReposByActivity: null, sortMode: null, tabSortMode: null,
      }),
      refreshUsage: async () => undefined,
      subscribe: async () => () => undefined,
    };

    const { container } = render(() => (
      <App
        connectionSource={sourceFor({
          phase: "connected",
          endpoint: "/tmp/repomon.sock",
          message: null,
          hint: null,
          log_path: null,
          daemon: null,
        })}
        fleetSource={fleetSource}
      />
    ));

    await waitFor(() => {
      expect(within(container).getByText("Connected")).toBeInTheDocument();
    });
    expect(within(container).queryByTestId("onboarding-wizard")).not.toBeInTheDocument();
  });

  it("item 5a: keeps min-w-0 on the right-rail pane so long content scrolls instead of blowing out the rail", async () => {
    // The rail’s growing child needs min-w-0 so long editor lines scroll internally instead of
    // widening beyond the rail.
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const repomindToggle = within(container).getByRole("button", { name: "Repomind" });
    fireEvent.click(repomindToggle);
    await waitFor(() => expect(repomindToggle).toHaveAttribute("aria-pressed", "true"));

    const pane = container.querySelector(".border-l.border-line");
    expect(pane).not.toBeNull();
    expect(pane).toHaveClass("min-w-0");
    expect(pane).toHaveClass("flex-1");
  });

  it("opens the shortcuts overlay on mod+? (help.open)", async () => {
    render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).not.toBeInTheDocument();

    fireEvent.keyDown(window, { key: "?", metaKey: true });
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeInTheDocument();
    });

    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => {
      expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).not.toBeInTheDocument();
    });
  });

  it("opens the shortcuts overlay on Cmd+Shift+/ without focusing or typing into the fleet filter", async () => {
    // Dispatch from the sidebar input to verify bare-key navigation does not consume the modified
    // help chord.
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const filterInput = within(container).getByPlaceholderText(/Filter/i);
    expect(document.activeElement).not.toBe(filterInput);

    fireEvent.keyDown(filterInput, { key: "?", code: "Slash", shiftKey: true, metaKey: true });

    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeInTheDocument();
    });
    expect(document.activeElement).not.toBe(filterInput);
    expect(filterInput).toHaveValue("");
  });

  it("opens the shortcuts overlay for Cmd+Shift+/ even when the browser reports event.key as the unshifted \"/\"", async () => {
    // Cmd can suppress event.key shift translation; physical Slash plus Shift must still open help
    // rather than focus the filter.
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const filterInput = within(container).getByPlaceholderText(/Filter/i);
    expect(document.activeElement).not.toBe(filterInput);

    fireEvent.keyDown(filterInput, { key: "/", code: "Slash", shiftKey: true, metaKey: true });

    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeInTheDocument();
    });
    expect(document.activeElement).not.toBe(filterInput);
    expect(filterInput).toHaveValue("");
  });

  it("focuses the fleet filter on Cmd+/, never the shortcuts overlay", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const filterInput = within(container).getByPlaceholderText(/Filter/i);
    expect(document.activeElement).not.toBe(filterInput);

    fireEvent.keyDown(filterInput, { key: "/", code: "Slash", metaKey: true });

    await waitFor(() => {
      expect(document.activeElement).toBe(filterInput);
    });
    expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).not.toBeInTheDocument();
  });

  it("opens the shortcuts overlay on a bare \"?\" outside a text input", async () => {
    render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    fireEvent.keyDown(window, { key: "?" });
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeInTheDocument();
    });
  });

  it("does not steal a bare \"?\" typed into a text input", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const filterInput = within(container).getByPlaceholderText(/Filter/i);
    fireEvent.keyDown(filterInput, { key: "?" });
    expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).not.toBeInTheDocument();
  });

  it("shows the footer shortcuts hint for a fresh install and opens the overlay from it", async () => {
    localStorage.removeItem(SHORTCUTS_HINT_LAUNCH_COUNT_KEY);
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const hint = within(container).getByRole("button", { name: /for shortcuts/i });
    fireEvent.click(hint);
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeInTheDocument();
    });
  });

  it("stops showing the footer shortcuts hint after the max launch count", () => {
    localStorage.setItem(SHORTCUTS_HINT_LAUNCH_COUNT_KEY, "3");
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    expect(within(container).queryByRole("button", { name: /for shortcuts/i })).not.toBeInTheDocument();
  });

  it("closes sibling bay overlays when switching between Usage, Extensions, Editor, and Multitasking", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const editorBtn = within(container).getByRole("button", { name: "Editor" });
    const usageBtn = within(container).getByRole("button", { name: "Usage" });
    const extensionsBtn = within(container).getByRole("button", { name: "Extensions" });
    const multitaskingBtn = within(container).getByRole("button", { name: "Multitasking" });
    const bay = within(container).getByRole("main", { name: "Terminal bay" });

    // Open Editor, then switch to Usage: Editor must close and the underlying workspace must be inert.
    fireEvent.click(editorBtn);
    await waitFor(() => expect(editorBtn).toHaveAttribute("aria-pressed", "true"));

    fireEvent.click(usageBtn);
    await waitFor(() => {
      expect(usageBtn).toHaveAttribute("aria-pressed", "true");
      expect(editorBtn).toHaveAttribute("aria-pressed", "false");
    });
    const workspaceLayer = bay.firstElementChild as HTMLElement;
    expect(workspaceLayer).toHaveAttribute("aria-hidden", "true");
    expect(workspaceLayer.classList.contains("warm-terminal-hidden")).toBe(true);

    // Switch to Extensions: Usage must close.
    fireEvent.click(extensionsBtn);
    await waitFor(() => {
      expect(extensionsBtn).toHaveAttribute("aria-pressed", "true");
      expect(usageBtn).toHaveAttribute("aria-pressed", "false");
    });

    // Switch to Multitasking: Extensions must close.
    fireEvent.click(multitaskingBtn);
    await waitFor(() => {
      expect(multitaskingBtn).toHaveAttribute("aria-pressed", "true");
      expect(extensionsBtn).toHaveAttribute("aria-pressed", "false");
    });
  });

  it("keeps sidebar header and status bar fleet counts consistent when hidden repos exist", async () => {
    const visibleRepo = { id: 1, path: "/code/alpha", name: "alpha", added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null };
    const hiddenRepo = { id: 2, path: "/code/beta", name: "beta", added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: true, position: null, label: null, accent: null, description: null };
    const mkLane = (id: number, repo: typeof visibleRepo) => ({
      id,
      repo,
      worktree: { id, repo_id: repo.id, path: repo.path, branch: "main", head: "abc", is_main: true, name: "main" },
      state: { worktree_id: id, head: "abc", branch: "main", upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, last_change_at: null, locked: false, prunable: false },
      agent_sessions: [],
      last_activity_at: "2026-07-20T00:00:00Z",
      pinned: false,
      role: null,
    });
    const fleetSource: FleetSource = {
      load: async () => ({
        repos: [visibleRepo, hiddenRepo],
        lanes: [mkLane(10, visibleRepo), mkLane(11, hiddenRepo)],
        usage: [],
        terminals: [],
        sortReposByActivity: null,
        sortMode: null,
        tabSortMode: null,
      }),
      refreshUsage: async () => undefined,
      subscribe: async () => () => undefined,
    };

    const { container } = render(() => (
      <App
        fleetSource={fleetSource}
        connectionSource={sourceFor({
          phase: "connected",
          endpoint: "/tmp/repomon.sock",
          message: null,
          hint: null,
          log_path: null,
          daemon: { uptime_secs: 120, repos: 2, lanes: 2, db_size_bytes: 1024, version: "0.11.0" },
        })}
      />
    ));

    await waitFor(() => {
      const matches = within(container).getAllByText("1/2 repos · 1/2 lanes");
      expect(matches).toHaveLength(2);
      for (const el of matches) {
        expect(el.getAttribute("title")).toContain("Hidden: 1 repo (1 lane)");
      }
    });
  });
});

describe("Repomon desktop shell: Slash key shortcuts on a non-mac platform", () => {
  // "mod" resolves from navigator.platform when App.tsx calls matchChord without an explicit
  // platform argument (the real, unmocked path), so exercising the non-mac branch here means
  // actually flipping the platform rather than just swapping metaKey for ctrlKey.
  beforeAll(() => {
    Object.defineProperty(navigator, "platform", { value: "Win32", configurable: true });
  });
  afterAll(() => {
    Object.defineProperty(navigator, "platform", { value: "MacIntel", configurable: true });
  });
  afterEach(() => {
    cleanup();
  });

  it("opens the shortcuts overlay on Ctrl+Shift+/ without focusing or typing into the fleet filter", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const filterInput = within(container).getByPlaceholderText(/Filter/i);
    expect(document.activeElement).not.toBe(filterInput);

    fireEvent.keyDown(filterInput, { key: "?", code: "Slash", shiftKey: true, ctrlKey: true });

    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: "Keyboard shortcuts" })).toBeInTheDocument();
    });
    expect(document.activeElement).not.toBe(filterInput);
    expect(filterInput).toHaveValue("");
  });

  it("focuses the fleet filter on Ctrl+/, never the shortcuts overlay", async () => {
    const { container } = render(() => <App connectionSource={sourceFor({
      phase: "starting",
      endpoint: "Resolving local daemon endpoint",
      message: null,
      hint: null,
      log_path: null,
      daemon: null,
    })} />);

    const filterInput = within(container).getByPlaceholderText(/Filter/i);
    expect(document.activeElement).not.toBe(filterInput);

    fireEvent.keyDown(filterInput, { key: "/", code: "Slash", ctrlKey: true });

    await waitFor(() => {
      expect(document.activeElement).toBe(filterInput);
    });
    expect(screen.queryByRole("dialog", { name: "Keyboard shortcuts" })).not.toBeInTheDocument();
  });
});
