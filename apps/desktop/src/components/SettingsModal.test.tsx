import { cleanup, fireEvent, render, screen, within, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SystemDoctorResult } from "../bindings";
import type { ConfigView } from "../ipc/rpc";
import { TERMINAL_CSS_VAR_TOKENS, terminalSurfaceStyle, type TerminalAppearance } from "../theme";
import SettingsModal from "./SettingsModal";

const calls = vi.hoisted(() => ({
  saved: [] as ConfigView[],
  addedAgents: [] as Array<{ name: string; command: string }>,
  removedAgents: [] as string[],
  defaultAgents: [] as Array<string | null>,
}));
const state = vi.hoisted(() => ({
  config: null as ConfigView | null,
  configError: null as string | null,
  doctor: null as SystemDoctorResult | null,
  doctorCalls: 0,
  remoteDevices: [] as Array<{ name: string; role: string; created_at: string; last_seen_at: string | null }>,
}));

vi.mock("../ipc/rpc", () => ({
  daemonCall: (method: string, params?: any) => {
    if (method === "config.get") {
      if (state.configError) return Promise.reject(new Error(state.configError));
      return Promise.resolve({ ...state.config });
    }
    if (method === "agent.detect") {
      const list = [
        { kind: "claude-code", name: "claude-code", command: "claude", detected: true, custom: false, default: false },
        { kind: "cursor", name: "cursor", command: "cursor-agent", detected: false, custom: false, default: false },
        { kind: "aider", name: "aider", command: "aider", detected: true, custom: false, default: false },
        { kind: "codex", name: "codex", command: "codex", detected: true, custom: false, default: false },
        { kind: "antigravity", name: "antigravity", command: "agy", detected: true, custom: false, default: false },
        { kind: "opencode", name: "opencode", command: "opencode", detected: true, custom: false, default: false },
      ];
      if (state.config?.agents) {
        for (const [name, cmd] of Object.entries(state.config.agents)) {
          list.push({
            kind: name,
            name,
            command: cmd,
            detected: true,
            custom: true,
            default: state.config.default_agent === name,
          });
        }
      }
      return Promise.resolve(list);
    }
    if (method === "agent.add") {
      if (params.name === "claude-code") {
        return Promise.reject(new Error("'claude-code' is a built-in agent name; pick a different name"));
      }
      calls.addedAgents.push(params);
      if (state.config) {
        state.config = {
          ...state.config,
          agents: { ...(state.config.agents ?? {}), [params.name]: params.command },
        };
      }
      return Promise.resolve(null);
    }
    if (method === "agent.remove") {
      calls.removedAgents.push(params.name);
      if (state.config && state.config.agents) {
        const nextAgents: Record<string, string> = { ...state.config.agents };
        delete nextAgents[params.name];
        state.config = { ...state.config, agents: nextAgents };
      }
      return Promise.resolve(null);
    }
    if (method === "agent.set_default") {
      calls.defaultAgents.push(params.name ?? null);
      if (state.config) {
        state.config = { ...state.config, default_agent: params.name ?? null };
      }
      return Promise.resolve(null);
    }
    if (method === "system.doctor") {
      state.doctorCalls++;
      if (state.doctor) return Promise.resolve({ ...state.doctor });
      return Promise.resolve({
        tmux: { available: true, version: "tmux 3.4", source: "system", path: "/opt/homebrew/bin/tmux" },
        git: { available: true, version: "git version 2.44.0", path: "/usr/bin/git" },
        agents: [
          { kind: "claude-code", name: "Claude Code", command: "claude", detected: true },
          { kind: "cursor", name: "Cursor Agent", command: "cursor-agent", detected: false },
        ],
      });
    }
    if (method === "remote.devices") return Promise.resolve([...state.remoteDevices]);
    if (method === "remote.revoke") {
      state.remoteDevices = state.remoteDevices.filter((device) => device.name !== params.name);
      return Promise.resolve({ revoked: true });
    }
    if (method === "config.set" && params) {
      calls.saved.push(params);
      state.config = { ...params };
      return Promise.resolve({ ...params });
    }
    return Promise.reject(new Error(`unexpected RPC ${method}`));
  },
}));

const config: ConfigView = {
  usage_enabled: true,
  usage_refresh_prices: true,
  worktree_template: "../{repo}-{branch}",
  auto_continue: true,
  auto_continue_message: "continue",
  spawn_prompt: true,
  notify_enabled: true,
  notify_needs_you: true,
  notify_rate_limited: true,
  notify_resumed: true,
  notify_idle: true,
  notify_sound: true,
  notify_sound_volume: 0.25,
  notify_sound_unfocused_only: true,
  notify_sound_agent_needs_you: true,
  notify_sound_agent_finished: true,
  notify_sound_repomind_needs_you: true,
  notify_sound_error_or_stall: true,
  notify_sound_incoming_message: true,
  notify_sound_update_ready: true,
  notify_show_why: true,
  notify_coalesce: true,
  notify_click_focus: true,
  notify_desktop_fallback: true,
  notify_subagents: true,
  usage_probe: true,
  expand_agents: true,
  sort_repos_by_activity: true,
  embedded_pty: true,
  supervision: {
    enabled: false,
    nudge_text: "Repomon: checking in on this lane.",
    stall_mins: 15,
    nudge_retries: 2,
    classes: {},
  },
};

afterEach(() => {
  cleanup();
  calls.saved = [];
  state.config = { ...config };
  state.configError = null;
  state.remoteDevices = [];
});

describe("Settings auto-save persistence", () => {
  it("automatically saves sound preferences immediately on change", async () => {
    state.config = { ...config };
    render(() => (
      <SettingsModal
        initialTab="notifications"
        onClose={() => undefined}
      />
    ));

    const focusOnly = await screen.findByRole("switch", { name: "Only while unfocused" });
    fireEvent.click(focusOnly);
    await waitFor(() => expect(calls.saved.length).toBe(1));

    fireEvent.click(screen.getByRole("switch", { name: "Agent needs you" }));
    await waitFor(() => expect(calls.saved.length).toBe(2));

    fireEvent.change(screen.getByRole("slider"), { target: { value: "0.6" } });
    await waitFor(() => expect(calls.saved.length).toBe(3));

    await screen.findByText("Saved");
    expect(calls.saved[calls.saved.length - 1]).toMatchObject({
      notify_sound: true,
      notify_sound_volume: 0.6,
      notify_sound_unfocused_only: false,
      notify_sound_agent_needs_you: false,
      notify_sound_agent_finished: true,
      notify_sound_repomind_needs_you: true,
      notify_sound_error_or_stall: true,
      notify_sound_incoming_message: true,
      notify_sound_update_ready: true,
    });
    await waitFor(() => expect(focusOnly).toHaveAttribute("aria-checked", "false"));
  });

  it("automatically saves custom agent icon overrides immediately on selection", async () => {
    state.config = { ...config, agent_icons: {} };
    render(() => (
      <SettingsModal
        initialTab="agents"
        onClose={() => undefined}
      />
    ));

    await screen.findByText("Built-in Runtime Icons & Overrides");
    const changeCodexButton = screen.getByRole("button", { name: "Change icon for codex" });
    expect(changeCodexButton).toBeInTheDocument();

    fireEvent.click(changeCodexButton);

    await screen.findByText("Icon for");
    const lightningButton = screen.getByRole("button", { name: /Lightning Bolt/i });
    fireEvent.click(lightningButton);

    await waitFor(() => expect(calls.saved.length).toBeGreaterThan(0));
    await screen.findByText("Saved");

    expect(calls.saved[calls.saved.length - 1].agent_icons).toMatchObject({
      codex: "bolt",
    });
  });

  it("renders theme presets and allows accent color selection in appearance tab", async () => {
    state.config = { ...config, accent: "cyan" };
    render(() => (
      <SettingsModal
        initialTab="appearance"
        onClose={() => undefined}
      />
    ));

    await screen.findByText("Color Themes & Presets");
    expect(screen.getByText("Midnight OLED")).toBeInTheDocument();
    expect(screen.getByText("Nord Arctic")).toBeInTheDocument();
    expect(screen.getByText("Dracula")).toBeInTheDocument();
    expect(screen.getByText("Warm Paper")).toBeInTheDocument();
    expect(screen.getByText("Repomon Light")).toBeInTheDocument();

    const nordButton = screen.getByRole("button", { name: /Nord Arctic/i });
    fireEvent.click(nordButton);
    expect(nordButton).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("button", { name: /Warm Paper/i })).toHaveAttribute("aria-pressed", "false");

    const emeraldButton = screen.getByRole("button", { name: /Emerald/i });
    fireEvent.click(emeraldButton);

    await waitFor(() => expect(calls.saved.length).toBeGreaterThan(0));
    expect(calls.saved[calls.saved.length - 1].accent).toBe("green");
  });

  it("renders the terminal appearance preview with the exact styles a real pane would compute", async () => {
    const appearance: TerminalAppearance = {
      tintEnabled: true,
      tintOpacity: 0.02,
      fontFamily: "Berkeley Mono",
      fontSize: 14,
    };
    localStorage.setItem("repomon-terminal-appearance", JSON.stringify(appearance));

    state.config = { ...config, accent: "cyan" };
    render(() => (
      <SettingsModal
        initialTab="appearance"
        onClose={() => undefined}
      />
    ));

    const preview = await screen.findByLabelText("Terminal appearance preview");
    const expected = terminalSurfaceStyle(appearance, TERMINAL_CSS_VAR_TOKENS);

    expect(preview.style.backgroundColor).toBe(expected.background);
    expect(preview.style.fontFamily).toBe(expected.fontFamily);
    expect(preview.style.fontSize).toBe(`${expected.fontSize}px`);
    // The font stack must carry the same fallback chain a real pane uses, so an uninstalled
    // family degrades to a monospace font instead of the browser/OS default serif face.
    expect(preview.style.fontFamily.endsWith('"SFMono-Regular", "Cascadia Code", monospace')).toBe(true);

    localStorage.removeItem("repomon-terminal-appearance");
  });

  it("keeps the preview background in sync as the tint switch and intensity slider change", async () => {
    localStorage.removeItem("repomon-terminal-appearance");
    state.config = { ...config, accent: "cyan" };
    render(() => (
      <SettingsModal
        initialTab="appearance"
        onClose={() => undefined}
      />
    ));

    const preview = await screen.findByLabelText("Terminal appearance preview");
    expect(preview.style.backgroundColor).toBe("var(--background)");

    fireEvent.click(screen.getByRole("switch", { name: "Tint with theme accent" }));
    await waitFor(() =>
      expect(preview.style.backgroundColor).toBe("color-mix(in srgb, var(--signal) 8%, var(--background))"),
    );

    const slider = screen.getByRole("slider", { name: /tint intensity/i });
    fireEvent.input(slider, { target: { value: "0.02" } });
    await waitFor(() =>
      expect(preview.style.backgroundColor).toBe("color-mix(in srgb, var(--signal) 2%, var(--background))"),
    );
  });

  it("renders and toggles auto-collapse empty lanes switch in general tab", async () => {
    render(() => (
      <SettingsModal
        initialTab="general"
        onClose={() => undefined}
      />
    ));

    const toggle = await screen.findByRole("switch", { name: "Auto-collapse lanes with no active agent" });
    expect(toggle).toBeInTheDocument();
    expect(toggle).toHaveAttribute("aria-checked", "true");

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "false");
    expect(localStorage.getItem("repomon:auto-collapse-empty-lanes")).toBe("false");
  });

  it("exposes the remote bridge state and revokes a paired device", async () => {
    state.config = {
      ...config,
      remote_enabled: true,
      remote_bind: "100.121.102.39:7878",
      remote_token_masked: "abcd…wxyz",
    };
    state.remoteDevices = [{
      name: "iPhone",
      role: "full",
      created_at: "2026-08-20T10:00:00Z",
      last_seen_at: "2026-08-22T10:00:00Z",
    }];

    render(() => (
      <SettingsModal
        initialTab="remote"
        onClose={() => undefined}
      />
    ));

    await screen.findByText("Remote bridge");
    expect(screen.getByText("ws://100.121.102.39:7878")).toBeInTheDocument();
    expect(screen.getByText("abcd…wxyz")).toBeInTheDocument();
    expect(screen.getByText("iPhone")).toBeInTheDocument();
    // Device tokens are stored hashed, so the UI says plainly that they cannot be shown again.
    expect(screen.getByText(/shown only once, when you pair it, and cannot be shown again/)).toBeInTheDocument();

    const toggle = screen.getByRole("switch", { name: "Enable companion bridge" });
    fireEvent.click(toggle);
    await waitFor(() => expect(calls.saved[calls.saved.length - 1]?.remote_enabled).toBe(false));
    expect(screen.getByText("Restart required")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Revoke iPhone" }));
    await waitFor(() => expect(screen.queryByText("iPhone")).not.toBeInTheDocument());
  });
});

describe("System Health tab", () => {
  it("renders healthy system state with system tmux, git, and detected agents", async () => {
    state.config = { ...config };
    state.doctor = {
      platform: "macos",
      tmux: {
        available: true,
        version: "tmux 3.4",
        source: "system",
        path: "/opt/homebrew/bin/tmux",
        not_applicable: false,
      },
      git: { available: true, version: "git version 2.44.0", path: "/usr/bin/git" },
      agent_host: null,
      agents: [
        { kind: "claude-code", name: "Claude Code", command: "claude", detected: true },
        { kind: "cursor", name: "Cursor Agent", command: "cursor-agent", detected: false },
      ],
    };

    render(() => (
      <SettingsModal
        initialTab="system"
        onClose={() => undefined}
      />
    ));

    await screen.findByText("System Health");
    expect(screen.getByText("Core Runtime Dependencies")).toBeInTheDocument();
    expect(screen.getByText("/opt/homebrew/bin/tmux")).toBeInTheDocument();
    expect(screen.getByText("System PATH")).toBeInTheDocument();
    expect(screen.getByText("tmux 3.4")).toBeInTheDocument();
    expect(screen.getByText("/usr/bin/git")).toBeInTheDocument();
    expect(screen.getByText("git version 2.44.0")).toBeInTheDocument();
    expect(screen.getByText("Claude Code")).toBeInTheDocument();
    expect(screen.getByText("Detected")).toBeInTheDocument();
    expect(screen.getByText("Cursor Agent")).toBeInTheDocument();
    expect(screen.getByText("Not Found")).toBeInTheDocument();
  });

  it("renders reassuring badge when using bundled tmux", async () => {
    state.config = { ...config };
    state.doctor = {
      platform: "macos",
      tmux: {
        available: true,
        version: "tmux 3.4",
        source: "bundled",
        path: "/Applications/Repomon.app/Contents/MacOS/tmux",
        not_applicable: false,
      },
      git: { available: true, version: "git version 2.44.0", path: "/usr/bin/git" },
      agent_host: null,
      agents: [],
    };

    render(() => (
      <SettingsModal
        initialTab="system"
        onClose={() => undefined}
      />
    ));

    await screen.findByText("Repomon Built-in");
    expect(
      screen.getByText(/Using Repomon's built-in standalone tmux/i),
    ).toBeInTheDocument();
  });

  it("renders missing dependencies with actionable copy and copy buttons", async () => {
    state.config = { ...config };
    state.doctor = {
      platform: "macos",
      tmux: { available: false, version: null, source: null, path: null, not_applicable: false },
      git: { available: false, version: null, path: null },
      agent_host: null,
      agents: [
        { kind: "claude-code", name: "Claude Code", command: "claude", detected: false },
        { kind: "antigravity", name: "Antigravity", command: "agy", detected: false },
        { kind: "cursor", name: "Cursor Agent", command: "cursor-agent", detected: false },
        { kind: "opencode", name: "OpenCode", command: "opencode", detected: false },
      ],
    };

    const writeTextMock = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: writeTextMock },
      configurable: true,
    });

    render(() => (
      <SettingsModal
        initialTab="system"
        onClose={() => undefined}
      />
    ));

    await screen.findByText("System Health");
    const missingBadges = screen.getAllByText("Missing");
    expect(missingBadges.length).toBe(2);

    const copyTmuxButton = screen.getByRole("button", { name: "Copy tmux install command" });
    expect(copyTmuxButton).toBeInTheDocument();
    fireEvent.click(copyTmuxButton);
    expect(writeTextMock).toHaveBeenCalledWith(expect.stringContaining("tmux"));

    const copyGitButton = screen.getByRole("button", { name: "Copy git install command" });
    expect(copyGitButton).toBeInTheDocument();
    fireEvent.click(copyGitButton);
    expect(writeTextMock).toHaveBeenCalledWith(expect.stringContaining("git"));

    const copyClaudeButton = screen.getByRole("button", { name: /Copy install command for Claude Code/i });
    expect(copyClaudeButton).toBeInTheDocument();
    fireEvent.click(copyClaudeButton);
    expect(writeTextMock).toHaveBeenCalledWith("npm install -g @anthropic-ai/claude-code");

    const copyAgyButton = screen.getByRole("button", { name: /Copy install command for Antigravity/i });
    expect(copyAgyButton).toBeInTheDocument();
    fireEvent.click(copyAgyButton);
    expect(writeTextMock).toHaveBeenCalledWith("curl -fsSL https://antigravity.google/cli/install.sh | bash");

    const copyCursorButton = screen.getByRole("button", { name: /Copy install command for Cursor Agent/i });
    expect(copyCursorButton).toBeInTheDocument();
    fireEvent.click(copyCursorButton);
    expect(writeTextMock).toHaveBeenCalledWith("curl https://cursor.com/install -fsS | bash");

    const copyOpenCodeButton = screen.getByRole("button", { name: /Copy install command for OpenCode/i });
    expect(copyOpenCodeButton).toBeInTheDocument();
    fireEvent.click(copyOpenCodeButton);
    expect(writeTextMock).toHaveBeenCalledWith("npm install -g opencode-ai");
  });

  it("re-runs system.doctor when refresh button is clicked", async () => {
    state.config = { ...config };
    state.doctorCalls = 0;
    state.doctor = {
      platform: "macos",
      tmux: {
        available: true,
        version: "tmux 3.4",
        source: "system",
        path: "/opt/homebrew/bin/tmux",
        not_applicable: false,
      },
      git: { available: true, version: "git version 2.44.0", path: "/usr/bin/git" },
      agent_host: null,
      agents: [],
    };

    render(() => (
      <SettingsModal
        initialTab="system"
        onClose={() => undefined}
      />
    ));

    await screen.findByText("System Health");
    expect(state.doctorCalls).toBe(1);

    const refreshButton = screen.getByRole("button", { name: "Refresh system health status" });
    fireEvent.click(refreshButton);
    await waitFor(() => expect(state.doctorCalls).toBe(2));
  });

  it("triggers replay onboarding from General settings tab", async () => {
    state.config = { ...config };
    const onClose = vi.fn();
    const onReplayOnboarding = vi.fn();

    render(() => (
      <SettingsModal
        initialTab="general"
        onClose={onClose}
        onReplayOnboarding={onReplayOnboarding}
      />
    ));

    await screen.findByText("General Configuration");
    const replayBtn = screen.getByRole("button", { name: "Replay Onboarding" });
    expect(replayBtn).toBeInTheDocument();
    fireEvent.click(replayBtn);

    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onReplayOnboarding).toHaveBeenCalledTimes(1);
  });

  describe("Custom Agents in Settings", () => {
    it("renders custom agents list and allows registering a new custom agent", async () => {
      state.config = {
        ...config,
        agents: {
          "custom-runner": "python -m runner",
        },
      };
      calls.addedAgents = [];

      render(() => (
        <SettingsModal
          initialTab="agents"
          onClose={() => undefined}
        />
      ));

      await screen.findByText("Custom Agent Registrations");
      expect(screen.getAllByText("custom-runner")).toHaveLength(2);
      expect(screen.getByText("python -m runner")).toBeInTheDocument();

      const nameInput = screen.getByPlaceholderText("e.g. 'devin', 'gemini-cli', 'deepseek'");
      const cmdInput = screen.getByPlaceholderText("e.g. 'gemini --repomon', 'python run.py'");
      const registerButton = screen.getByRole("button", { name: "Register Agent" });

      fireEvent.input(nameInput, { target: { value: "devin" } });
      fireEvent.input(cmdInput, { target: { value: "devin-cli run" } });
      expect(registerButton).not.toBeDisabled();

      fireEvent.click(registerButton);

      await waitFor(() => {
        expect(calls.addedAgents).toContainEqual({
          name: "devin",
          command: "devin-cli run",
        });
      });

      await screen.findByText("Registered custom agent 'devin'");
      expect(screen.getAllByText("devin")).toHaveLength(2);
    });

    it("displays friendly validation error when trying to add a built-in agent name", async () => {
      state.config = { ...config, agents: {} };
      calls.addedAgents = [];

      render(() => (
        <SettingsModal
          initialTab="agents"
          onClose={() => undefined}
        />
      ));

      await screen.findByText("Custom Agent Registrations");
      const nameInput = screen.getByPlaceholderText("e.g. 'devin', 'gemini-cli', 'deepseek'");
      const cmdInput = screen.getByPlaceholderText("e.g. 'gemini --repomon', 'python run.py'");
      const registerButton = screen.getByRole("button", { name: "Register Agent" });

      fireEvent.input(nameInput, { target: { value: "claude-code" } });
      fireEvent.input(cmdInput, { target: { value: "claude --danger" } });
      fireEvent.click(registerButton);

      const alert = await screen.findByRole("alert");
      expect(alert).toHaveTextContent("'claude-code' is a built-in agent name; pick a different name");
      expect(calls.addedAgents).toHaveLength(0);
    });

    it("sets a custom agent as default with agent.set_default RPC", async () => {
      state.config = {
        ...config,
        agents: {
          "custom-runner": "python -m runner",
        },
        default_agent: null,
      };
      calls.defaultAgents = [];

      render(() => (
        <SettingsModal
          initialTab="agents"
          onClose={() => undefined}
        />
      ));

      await screen.findByText("Custom Agent Registrations");
      const setDefaultButton = screen.getByRole("button", { name: "Set custom-runner as default agent" });
      fireEvent.click(setDefaultButton);

      await waitFor(() => {
        expect(calls.defaultAgents).toContain("custom-runner");
      });
    });

    it("removes a custom agent with confirmation and agent.remove RPC", async () => {
      state.config = {
        ...config,
        agents: {
          "to-delete": "echo 'delete me'",
        },
      };
      calls.removedAgents = [];

      const mockConfirm = vi.fn((opts: { onConfirm: () => void }) => {
        opts.onConfirm();
      });

      render(() => (
        <SettingsModal
          initialTab="agents"
          onClose={() => undefined}
          actions={{ confirm: mockConfirm } as any}
        />
      ));

      await screen.findByText("Custom Agent Registrations");
      expect(screen.getAllByText("to-delete")).toHaveLength(2);

      const removeButton = screen.getByRole("button", { name: "Remove agent to-delete" });
      fireEvent.click(removeButton);

      expect(mockConfirm).toHaveBeenCalledTimes(1);
      expect(mockConfirm).toHaveBeenCalledWith(expect.objectContaining({
        title: "Remove agent 'to-delete'?",
        danger: true,
      }));

      await waitFor(() => {
        expect(calls.removedAgents).toContain("to-delete");
      });
    });
  });
});


describe("Default agent views", () => {
  it("persists a supported kind's default and disables unsupported kinds", async () => {
    state.config = { ...config, agent_views: { codex: "terminal" } };
    render(() => <SettingsModal initialTab="agents" onClose={() => undefined} />);
    const codex = await screen.findByRole("group", { name: "codex default view" });
    fireEvent.click(within(codex).getByRole("button", { name: "Chat" }));
    await waitFor(() => expect(calls.saved[calls.saved.length - 1]).toMatchObject({ agent_views: { codex: "conversation" } }));
    expect(within(codex).getByRole("button", { name: "Chat" })).toHaveAttribute("aria-pressed", "true");
    const cursor = screen.getByRole("group", { name: "cursor default view" });
    expect(within(cursor).getByRole("button", { name: "Chat" })).toBeDisabled();
    expect(within(cursor).getByRole("button", { name: "Terminal" })).toBeDisabled();
  });
});

it("persists explicit status overrides and can return to detail-driven defaults", async () => {
  state.config = {...config, agent_status_rows:{}};
  render(() => <SettingsModal initialTab="agents" onClose={() => undefined} />);
  await screen.findByText("Chat detail");
  const follow = screen.getByRole("switch", {name:"codex: Follow detail level", hidden:true});
  fireEvent.click(follow);
  await waitFor(() => expect(calls.saved[calls.saved.length - 1]).toMatchObject({agent_status_rows:{codex:["rate_limit", "usage_limit"]}}));
  fireEvent.click(screen.getByRole("switch", {name:"codex: Turn cost", hidden:true}));
  await waitFor(() => expect(calls.saved[calls.saved.length - 1]).toMatchObject({agent_status_rows:{codex:["rate_limit", "usage_limit", "turn_cost"]}}));
  fireEvent.click(follow);
  await waitFor(() => expect(calls.saved[calls.saved.length - 1]?.agent_status_rows).toEqual({}));
});

describe("SettingsModal when daemon is unavailable", () => {
  it("renders SystemHealthView and local General controls even when config.get fails", async () => {
    state.config = null;
    state.configError = "NOT_CONNECTED";

    render(() => (
      <SettingsModal
        initialTab="system"
        onClose={() => undefined}
      />
    ));

    // System Health must render immediately without getting stuck on "Loading settings…".
    expect(await screen.findByText("System Health")).toBeInTheDocument();
    expect(screen.queryByText("Loading settings…")).not.toBeInTheDocument();

    // Switching to Notifications shows the daemon-unavailable fallback with Retry and System Health actions.
    fireEvent.click(screen.getByRole("tab", { name: "Notifications" }));
    expect(await screen.findByTestId("daemon-unavailable-settings")).toBeInTheDocument();
    expect(screen.getByText("Daemon unavailable")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open System Health" })).toBeInTheDocument();

    // Switching to General still exposes local-only Software Updates and Onboarding controls.
    fireEvent.click(screen.getByRole("tab", { name: "General" }));
    expect(await screen.findByText("Software Updates")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Check for updates" })).toBeInTheDocument();
    expect(screen.getByTestId("daemon-unavailable-settings")).toBeInTheDocument();
  });
});
