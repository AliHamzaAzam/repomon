import ViewToggle from "./controls/ViewToggle";
import { STATUS_ROWS, setAgentStatusRows, hasTranscriptSource, resolveAgentView, setAgentViewDefaults } from "../stores/agentViews";
import { For, Show, createEffect, createMemo, createSignal, onCleanup, onMount, type JSX } from "solid-js";

import type { AgentChoice } from "../bindings";
import {
  SOUND_PROFILES,
  readSoundProfile,
  saveSoundProfile,
  type SoundCue,
  type SoundProfile,
} from "../audio/sound";
import { daemonCall, type ConfigView, type RemoteDeviceSummary } from "../ipc/rpc";
import { checkForUpdate, type AvailableUpdate, type UpdateProgress } from "../ipc/updater";
import {
  applyAccent,
  applyTheme,
  readTheme,
  readTerminalAppearance,
  saveTerminalAppearance,
  terminalSurfaceStyle,
  ACCENT_SWATCHES,
  DEFAULT_ACCENT,
  TERMINAL_CSS_VAR_TOKENS,
  TERMINAL_FONT_FAMILIES,
  THEME_PRESETS,
  type Theme,
  type TerminalAppearance,
} from "../theme";
import {
  readAutoCollapseEmptyLanes,
  saveAutoCollapseEmptyLanes,
} from "../stores/uiSettings";
import PolicySettings, { type PolicySection } from "./PolicySettings";
import ColorField from "./controls/ColorField";
import Select from "./controls/Select";
import Switch from "./controls/Switch";
import { setTerminalClipboardWriteEnabled, terminalClipboardWriteEnabled } from "./terminalClipboard";
import KeyboardHelp from "./KeyboardHelp";
import { translateError } from "../ipc/errors";
import Modal from "./Modal";
import SystemHealthView from "./SystemHealthView";
import UsageSettingsView from "./UsageSettingsView";
import {
  AGENT_ICON_CATALOG,
  AgentIcon,
  resolveAgentIconKey,
  setAgentIconOverrides,
  IconCheck,
  IconClose,
  IconPlus,
  IconRefresh,
  IconSearch,
  IconTrash,
} from "./icons";

export type SettingsTab = "general" | "system" | "usage" | "agents" | "notifications" | "appearance" | "remote" | "policies" | "keyboard";

interface SettingsModalProps {
  onClose: () => void;
  initialTab?: SettingsTab;
  /// Which sub-tab of the Policies tab to open on, when that is the initial tab.
  initialPolicySection?: PolicySection;
  /// A model id to pre-fill the Usage tab's filter with, when that is the initial tab (the Usage
  /// view's unpriced-model warning opens Settings this way).
  initialUsageFilter?: string;
  onConfigSaved?: (config: ConfigView) => void;
  onPreviewSound?: (cue: SoundCue, volume: number, profile?: SoundProfile) => boolean;
  onUpdateAvailable?: (version: string) => void;
  onReplayOnboarding?: () => void;
  fleet?: import("../stores/fleet").FleetStore;
  actions?: import("../stores/actions").ActionsStore;
}

const TABS: Array<{ id: SettingsTab; label: string }> = [
  { id: "general", label: "General" },
  { id: "system", label: "System" },
  { id: "usage", label: "Usage" },
  { id: "agents", label: "Agents" },
  { id: "notifications", label: "Notifications" },
  { id: "appearance", label: "Appearance" },
  { id: "remote", label: "Remote" },
  { id: "policies", label: "Policies" },
  { id: "keyboard", label: "Keyboard" },
];

const NOTIFY_TOGGLES: Array<[keyof ConfigView, string, string]> = [
  ["notify_needs_you", "Needs you", "An agent finished its turn or is waiting on an answer."],
  ["notify_rate_limited", "Rate limited", "An agent paused on a usage or rate limit."],
  ["notify_resumed", "Resumed", "A rate-limited agent was continued and is working again."],
  ["notify_idle", "Idle / ended", "An agent went idle or its session ended. Can be noisy."],
  ["notify_show_why", "Show why (last message)", "Put the agent's last message in the alert instead of the task title."],
  ["notify_coalesce", "Coalesce bursts", "Fold alerts that arrive together into one. Each still lands in the feed."],
  ["notify_click_focus", "Click to focus", "Clicking a system popup opens the lane it came from."],
  ["notify_desktop_fallback", "System popup when no window is open", "Let the daemon alert through the operating system while no Repomon window is open."],
  ["notify_subagents", "Include subagents", "Also alert for subagents an agent delegated work to."],
];

const SOUND_CUE_CONTROLS: Array<{
  key: keyof ConfigView;
  cue: SoundCue;
  label: string;
}> = [
  { key: "notify_sound_agent_needs_you", cue: "agent-needs-you", label: "Agent needs you" },
  { key: "notify_sound_agent_finished", cue: "agent-finished", label: "Agent finished" },
  { key: "notify_sound_repomind_needs_you", cue: "repomind-needs-you", label: "Repomind needs you" },
  { key: "notify_sound_error_or_stall", cue: "error-or-stall", label: "Error or stall" },
  { key: "notify_sound_incoming_message", cue: "incoming-message", label: "Incoming message" },
  { key: "notify_sound_update_ready", cue: "update-ready", label: "Update ready" },
];

/// Every toggle says what it does or what it costs: a bare label such as "Probe account usage"
/// leaves the operator to guess, and guessing wrong here starts background processes.
const GENERAL_TOGGLES: Array<[keyof ConfigView, string, string]> = [
  ["auto_continue", "Auto-continue rate-limited agents", "When an agent pauses on a usage limit, resume it at the reset time with the message above."],
  ["spawn_prompt", "Prompt for agent on spawn", "Ask which agent to start each time. Off starts the default agent at once."],
  ["session_naming", "Name sessions with a local model", "Downloads a small model once (about 400 MB), then names each session on the CPU, one at a time, deferred while the machine is busy."],
  ["merge_needs_approval", "Ask before the orchestrator merges", "Holds each merge the orchestrator requests until you approve it on Home. Off lets it merge on its own at the autonomous level. Deletes always wait for you."],
  ["usage_probe", "Probe account usage", "Runs each agent CLI in the background to read its rate limits. Off leaves the usage meters empty."],
  ["expand_agents", "Expand multi-agent lanes", "Show one sidebar row per agent in a lane instead of a single row with a count."],
  ["embedded_pty", "Embedded terminal renderer", "Draw terminals from the live byte stream, falling back to captured screens when it is unavailable."],
];

const AUTO_COLLAPSE_DESCRIPTION = "Fold a lane to one line while nothing runs in it. Stored on this device.";

/// What Settings search can find and where it lives. Labels are the visible text of a heading,
/// a field or a toggle, so jumping to a result can find the element by its own words.
const SETTINGS_INDEX: Array<{ tab: SettingsTab; label: string }> = [
  ...(["Default Agent Runtime", "Worktree Template", "Auto-continue Message", "Auto-collapse lanes with no active agent",
    "Repomind Orchestrator Runtime", "Repomind Model", "Software Updates", "Onboarding & Setup", "Daemon & Recovery"]
    .map((label) => ({ tab: "general" as const, label }))),
  ...GENERAL_TOGGLES.map(([, label]) => ({ tab: "general" as const, label })),
  ...(["System Health", "Core Runtime Dependencies", "Coding Agents & Tooling"].map((label) => ({ tab: "system" as const, label }))),
  ...(["Usage ledger", "Model rates"].map((label) => ({ tab: "usage" as const, label }))),
  ...(["Default view", "Chat detail", "Custom Agent Registrations", "Built-in Runtime Icons & Overrides"]
    .map((label) => ({ tab: "agents" as const, label }))),
  ...(["Enable notifications", "Audio Cues", "Volume", "Sound Profile"].map((label) => ({ tab: "notifications" as const, label }))),
  ...NOTIFY_TOGGLES.map(([, label]) => ({ tab: "notifications" as const, label })),
  ...SOUND_CUE_CONTROLS.map(({ label }) => ({ tab: "notifications" as const, label: `Sound: ${label}` })),
  ...(["Color Themes & Presets", "Brand & Accent Color", "Terminal Pane Appearance", "Sidebar & Layout"]
    .map((label) => ({ tab: "appearance" as const, label }))),
  ...(["Remote bridge", "Bind address", "Legacy token", "Paired devices"].map((label) => ({ tab: "remote" as const, label }))),
  { tab: "policies", label: "Approval policies" },
  { tab: "keyboard", label: "Keyboard Shortcuts" },
];


function agentSelectOptions(agents: AgentChoice[], current: string | null | undefined): Array<{ value: string; label: string }> {
  const options = [{ value: "", label: "Default" }, ...agents.map((choice) => ({ value: choice.name, label: choice.name }))];
  const value = current ?? "";
  if (value && !options.some((option) => option.value === value)) {
    options.push({ value, label: value });
  }
  return options;
}

function TextField(props: {
  label: string;
  value: string;
  onInput: (value: string) => void;
  placeholder?: string;
}) {
  return (
    <label class="block">
      <span class="section-label">{props.label}</span>
      <input
        class="focus-ring mt-1.5 h-8 w-full rounded-lg border border-line bg-surface px-3 text-xs text-foreground outline-none placeholder:text-muted"
        // A config written by an older daemon can lack a field; an input given `undefined`
        // prints the word.
        value={props.value ?? ""}
        placeholder={props.placeholder}
        onInput={(event) => props.onInput(event.currentTarget.value)}
      />
    </label>
  );
}

function formatRemoteTimestamp(value: string | null): string {
  if (!value) return "Never seen";
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString();
}

export default function SettingsModal(props: SettingsModalProps) {
  const [tab, setTab] = createSignal<SettingsTab>(props.initialTab ?? "general");
  // Settings search: nine tabs is too many to hunt through for one toggle.
  const [search, setSearch] = createSignal("");
  const [searchIndex, setSearchIndex] = createSignal(0);
  let settingsBody: HTMLDivElement | undefined;
  const searchResults = createMemo(() => {
    const needle = search().trim().toLowerCase();
    if (!needle) return [];
    return SETTINGS_INDEX.filter((entry) => entry.label.toLowerCase().includes(needle)).slice(0, 8);
  });
  const tabLabel = (id: SettingsTab) => TABS.find((item) => item.id === id)?.label ?? id;
  function jumpToSetting(entry: { tab: SettingsTab; label: string }) {
    setTab(entry.tab);
    setPickerAgent(null);
    setSearch("");
    setSearchIndex(0);
    const wanted = entry.label.replace(/^Sound: /, "").toLowerCase();
    // After the tab has rendered, bring the setting into view and put focus on it or beside it.
    requestAnimationFrame(() => {
      const candidates = settingsBody?.querySelectorAll<HTMLElement>(".settings-heading, .section-label, [role='switch'], label");
      const match = [...(candidates ?? [])].find((node) =>
        (node.getAttribute("aria-label") ?? node.textContent ?? "").trim().toLowerCase().includes(wanted));
      if (!match) return;
      match.scrollIntoView?.({ block: "center" });
      const focusable = match.matches("button, input, select") ? match : match.querySelector<HTMLElement>("button, input, select");
      focusable?.focus();
    });
  }

  createEffect(() => {
    const requested = props.initialTab;
    if (requested) setTab(requested);
  });
  const [config, setConfig] = createSignal<ConfigView | null>(null);
  const [configLoading, setConfigLoading] = createSignal(true);
  const [configError, setConfigError] = createSignal<string | null>(null);
  const [agents, setAgents] = createSignal<AgentChoice[]>([]);
  const [error, setError] = createSignal<string | null>(null);
  const [status, setStatus] = createSignal<string | null>(null);
  const [checking, setChecking] = createSignal(false);
  const [progress, setProgress] = createSignal<UpdateProgress | null>(null);
  const [availableUpdate, setAvailableUpdate] = createSignal<AvailableUpdate | null>(null);
  const [remoteDevices, setRemoteDevices] = createSignal<RemoteDeviceSummary[]>([]);
  const [remoteDevicesLoading, setRemoteDevicesLoading] = createSignal(false);
  const [remoteDeviceBusy, setRemoteDeviceBusy] = createSignal<string | null>(null);
  const [remoteRestartRequired, setRemoteRestartRequired] = createSignal(false);
  const [remoteRestartBusy, setRemoteRestartBusy] = createSignal(false);

  const [pickerAgent, setPickerAgent] = createSignal<string | null>(null);
  const [iconFilter, setIconFilter] = createSignal("");

  const [customAgentName, setCustomAgentName] = createSignal("");
  const [customAgentCommand, setCustomAgentCommand] = createSignal("");
  const [customAgentBusy, setCustomAgentBusy] = createSignal(false);
  const [customAgentError, setCustomAgentError] = createSignal<string | null>(null);
  const [customAgentSuccess, setCustomAgentSuccess] = createSignal<string | null>(null);

  async function loadConfig() {
    setConfigLoading(true);
    setConfigError(null);
    try {
      const cfg = await daemonCall("config.get");
      setConfig(cfg);
      if (cfg.agent_icons) setAgentIconOverrides(cfg.agent_icons);
      void daemonCall("agent.detect").then(setAgents).catch(() => undefined);
    } catch (cause: unknown) {
      setConfigError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setConfigLoading(false);
    }
  }

  onMount(() => {
    void loadConfig();
  });

  async function loadRemoteDevices() {
    setRemoteDevicesLoading(true);
    try {
      setRemoteDevices(await daemonCall("remote.devices"));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setRemoteDevicesLoading(false);
    }
  }

  const hasConfig = createMemo(() => config() !== null);
  createEffect(() => {
    if (tab() === "remote" && hasConfig()) void loadRemoteDevices();
  });

  async function executeRevokeRemoteDevice(name: string) {
    setRemoteDeviceBusy(name);
    setError(null);
    try {
      await daemonCall("remote.revoke", { name });
      await loadRemoteDevices();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setRemoteDeviceBusy(null);
    }
  }

  function revokeRemoteDevice(name: string) {
    if (props.actions) {
      props.actions.confirm({
        title: `Revoke ${name}?`,
        message: `This device will lose access to the companion bridge. You can pair it again later.`,
        confirmLabel: "Revoke Device",
        danger: true,
        onConfirm: () => executeRevokeRemoteDevice(name),
      });
    } else {
      void executeRevokeRemoteDevice(name);
    }
  }

  async function restartForRemoteChange() {
    setRemoteRestartBusy(true);
    setError(null);
    try {
      const { restartDaemon } = await import("../ipc/daemonControl");
      await restartDaemon();
      setRemoteRestartRequired(false);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setRemoteRestartBusy(false);
    }
  }

  async function addCustomAgent(e?: Event) {
    e?.preventDefault();
    const name = customAgentName().trim();
    const command = customAgentCommand().trim();
    if (!name || !command) {
      setCustomAgentError("Agent name and launch command are both required.");
      return;
    }
    setCustomAgentError(null);
    setCustomAgentBusy(true);
    try {
      await daemonCall("agent.add", { name, command });
      const [nextConfig, nextAgents] = await Promise.all([
        daemonCall("config.get"),
        daemonCall("agent.detect"),
      ]);
      setConfig(nextConfig);
      setAgents(nextAgents);
      props.onConfigSaved?.(nextConfig);
      void props.fleet?.refresh();
      setCustomAgentName("");
      setCustomAgentCommand("");
      setCustomAgentSuccess(`Registered custom agent '${name}'`);
      setTimeout(() => setCustomAgentSuccess(null), 3000);
    } catch (cause) {
      const trans = translateError(cause);
      setCustomAgentError(trans.friendly || String(cause));
    } finally {
      setCustomAgentBusy(false);
    }
  }

  function removeCustomAgent(name: string) {
    if (props.actions) {
      props.actions.confirm({
        title: `Remove agent '${name}'?`,
        message: `Remove custom agent '${name}' from Repomon. Any active sessions will not be affected.`,
        confirmLabel: "Remove Agent",
        danger: true,
        onConfirm: () => executeRemoveAgent(name),
      });
    } else {
      void executeRemoveAgent(name);
    }
  }

  async function executeRemoveAgent(name: string) {
    setError(null);
    setCustomAgentError(null);
    try {
      await daemonCall("agent.remove", { name });
      const [nextConfig, nextAgents] = await Promise.all([
        daemonCall("config.get"),
        daemonCall("agent.detect"),
      ]);
      setConfig(nextConfig);
      setAgents(nextAgents);
      props.onConfigSaved?.(nextConfig);
      void props.fleet?.refresh();
    } catch (cause) {
      const trans = translateError(cause);
      setCustomAgentError(trans.friendly || String(cause));
    }
  }

  async function setDefaultAgent(name: string | null) {
    setError(null);
    setCustomAgentError(null);
    try {
      await daemonCall("agent.set_default", { name });
      const [nextConfig, nextAgents] = await Promise.all([
        daemonCall("config.get"),
        daemonCall("agent.detect"),
      ]);
      setConfig(nextConfig);
      setAgents(nextAgents);
      props.onConfigSaved?.(nextConfig);
      void props.fleet?.refresh();
    } catch (cause) {
      const trans = translateError(cause);
      setCustomAgentError(trans.friendly || String(cause));
    }
  }

  const [daemonInfo, setDaemonInfo] = createSignal<{ service_managed: boolean; status: string } | null>(null);
  const [daemonBusy, setDaemonBusy] = createSignal(false);
  const [restoreBusy, setRestoreBusy] = createSignal(false);
  const [restoreResult, setRestoreResult] = createSignal<string | null>(null);
  const [confirmRestart, setConfirmRestart] = createSignal(false);

  // Load daemon service info on mount when fleet prop is available
  createEffect(() => {
    if (tab() === "general" && props.fleet) {
      import("../ipc/daemonControl").then(({ getDaemonServiceInfo }) => {
        getDaemonServiceInfo().then(setDaemonInfo).catch(() => undefined);
      });
    }
  });

  const orphanCount = () => {
    if (!props.fleet) return 0;
    let count = 0;
    for (const lane of props.fleet.lanes()) {
      for (const sess of lane.agent_sessions) {
        if (sess.external || (!sess.tmux_window && sess.session_id)) count++;
      }
    }
    return count;
  };

  const [saveStatus, setSaveStatus] = createSignal<"idle" | "saving" | "saved" | "error">("idle");
  let saveTimer: ReturnType<typeof setTimeout> | undefined;
  let debounceTimer: ReturnType<typeof setTimeout> | undefined;

  onCleanup(() => {
    if (saveTimer) clearTimeout(saveTimer);
    if (debounceTimer) clearTimeout(debounceTimer);
  });

  async function persistConfig(nextConfig: ConfigView, remoteChange = false) {
    setSaveStatus("saving");
    setError(null);
    try {
      const saved = await daemonCall("config.set", nextConfig);
      setConfig(saved);
      setAgentViewDefaults(saved.agent_views ?? {});
      setAgentStatusRows(saved.agent_status_rows ?? {});
      props.onConfigSaved?.(saved);
      if (saved.accent) applyAccent(saved.accent);
      if (saved.agent_icons) setAgentIconOverrides(saved.agent_icons);
      if (remoteChange) setRemoteRestartRequired(true);
      setSaveStatus("saved");
      if (saveTimer) clearTimeout(saveTimer);
      saveTimer = setTimeout(() => setSaveStatus("idle"), 2000);
    } catch (cause) {
      setSaveStatus("error");
      setError(cause instanceof Error ? cause.message : String(cause));
    }
  }

  const [currentTheme, setCurrentTheme] = createSignal<Theme>(readTheme());
  const [activeSoundProfile, setActiveSoundProfile] = createSignal<SoundProfile>(readSoundProfile());
  const [terminalApp, setTerminalApp] = createSignal<TerminalAppearance>(readTerminalAppearance());
  const [clipboardWrites, setClipboardWrites] = createSignal(terminalClipboardWriteEnabled());
  // Same formula TerminalPane uses to build a real pane's xterm theme, so this preview can
  // never drift from what a lane actually looks like -- see terminalSurfaceStyle in theme.ts.
  const terminalPreviewStyle = createMemo(() => terminalSurfaceStyle(terminalApp(), TERMINAL_CSS_VAR_TOKENS));
  const [autoCollapseEmpty, setAutoCollapseEmpty] = createSignal<boolean>(readAutoCollapseEmptyLanes());

  function selectTheme(themeId: Theme) {
    setCurrentTheme(themeId);
    applyTheme(themeId);
    patch({ theme: themeId });
  }

  function selectAccent(accentKey: string) {
    patch({ accent: accentKey });
    applyAccent(accentKey);
  }

  function patch(next: Partial<ConfigView>, debounce = false) {
    const current = config();
    if (!current) return;
    const merged = { ...current, ...next };
    const remoteChange = Object.prototype.hasOwnProperty.call(next, "remote_enabled");
    setConfig(merged);
    if (next.accent) applyAccent(next.accent);
    if (next.agent_icons) setAgentIconOverrides(next.agent_icons);

    if (debounce) {
      if (debounceTimer) clearTimeout(debounceTimer);
      setSaveStatus("saving");
      debounceTimer = setTimeout(() => {
        void persistConfig(merged, remoteChange);
      }, 400);
    } else {
      if (debounceTimer) clearTimeout(debounceTimer);
      void persistConfig(merged, remoteChange);
    }
  }

  function updateAgentIcon(agentName: string, iconId: string | null) {
    const current = config();
    if (!current) return;
    const lower = agentName.toLowerCase().trim();
    const nextIcons: Record<string, string> = { ...(current.agent_icons ?? {}) };
    if (iconId === null) {
      delete nextIcons[lower];
      delete nextIcons[agentName];
    } else {
      nextIcons[lower] = iconId;
    }
    patch({ agent_icons: nextIcons });
  }

  const knownAgentsList = () => {
    const cfg = config();
    const set = new Map<string, { name: string; custom: boolean; command?: string }>();

    const BUILTINS = [
      "claude-code",
      "cursor",
      "aider",
      "codex",
      "hermes",
      "antigravity",
      "opencode",
    ];
    for (const b of BUILTINS) {
      set.set(b, { name: b, custom: false });
    }

    for (const a of agents()) {
      const lower = a.name.toLowerCase().trim();
      if (!set.has(lower)) {
        set.set(lower, { name: a.name, custom: a.custom, command: a.command });
      }
    }

    if (cfg?.agents && typeof cfg.agents === "object") {
      for (const [name, cmd] of Object.entries(cfg.agents as Record<string, string>)) {
        const lower = name.toLowerCase().trim();
        if (!set.has(lower)) {
          set.set(lower, { name, custom: true, command: cmd });
        }
      }
    }

    if (cfg?.agent_icons && typeof cfg.agent_icons === "object") {
      for (const name of Object.keys(cfg.agent_icons)) {
        const lower = name.toLowerCase().trim();
        if (!set.has(lower)) {
          set.set(lower, { name, custom: true });
        }
      }
    }

    return Array.from(set.values());
  };

  const customAgentsList = createMemo(() => {
    const list: Array<{ name: string; command: string; isDefault: boolean; detected: boolean }> = [];
    const cfg = config();
    const detectMap = new Map(agents().map((a) => [a.name, a]));

    if (cfg?.agents && typeof cfg.agents === "object") {
      for (const [name, cmd] of Object.entries(cfg.agents as Record<string, string>)) {
        const detectedInfo = detectMap.get(name);
        const isDef = Boolean(cfg.default_agent === name || detectedInfo?.default);
        list.push({
          name,
          command: cmd,
          isDefault: isDef,
          detected: detectedInfo ? detectedInfo.detected : true,
        });
      }
    }

    for (const a of agents()) {
      if (a.custom && !list.some((item) => item.name === a.name)) {
        list.push({
          name: a.name,
          command: a.command,
          isDefault: Boolean(a.default || cfg?.default_agent === a.name),
          detected: a.detected,
        });
      }
    }

    return list;
  });

  const filteredIcons = () => {
    const q = iconFilter().toLowerCase().trim();
    if (!q) return AGENT_ICON_CATALOG;
    return AGENT_ICON_CATALOG.filter(
      (entry) => entry.id.toLowerCase().includes(q) || entry.label.toLowerCase().includes(q) || entry.category.toLowerCase().includes(q)
    );
  };

  async function checkForUpdates() {
    setChecking(true);
    setError(null);
    setProgress(null);
    setAvailableUpdate(null);
    setStatus("Checking for updates…");
    try {
      const update = await checkForUpdate();
      setAvailableUpdate(update);
      if (update) props.onUpdateAvailable?.(update.version);
      setStatus(update ? `Repomon ${update.version} is available.` : "Repomon is up to date.");
    } catch (cause) {
      setStatus(null);
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setChecking(false);
    }
  }

  async function installUpdate() {
    const update = availableUpdate();
    if (!update) return;
    setChecking(true);
    setError(null);
    setStatus(`Downloading Repomon ${update.version}…`);
    try {
      await update.install((value) => {
        setProgress(value);
        setStatus(`Downloading Repomon ${value.version}…`);
      });
    } catch (cause) {
      setStatus(null);
      setError(cause instanceof Error ? cause.message : String(cause));
      setChecking(false);
    }
  }

  const footer = (): JSX.Element => (
    <>
      <div class="mr-auto flex items-center gap-2">
        <Show when={saveStatus() === "saving"}>
          <span class="flex items-center gap-1.5 font-mono text-[11px] text-muted">
            <IconRefresh size={11} class="animate-spin text-signal" />
            <span>Saving…</span>
          </span>
        </Show>
        <Show when={saveStatus() === "saved"}>
          <span class="flex items-center gap-1.5 font-mono text-[11px] text-signal transition-opacity">
            <IconCheck size={12} strokeWidth={2.5} />
            <span>Saved</span>
          </span>
        </Show>
        <Show when={status()}>
          <span class="text-xs text-muted">{status()}</span>
        </Show>
      </div>
      <button
        type="button"
        class="focus-ring rounded-lg border border-line bg-surface px-4 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-raised"
        onClick={props.onClose}
      >
        Done
      </button>
    </>
  );

  const daemonConfigFallback = (): JSX.Element => (
    <Show
      when={!configLoading()}
      fallback={<p class="text-xs text-muted">Loading settings…</p>}
    >
      <div
        class="rounded-xl border border-line bg-surface/60 p-4 space-y-3"
        role="status"
        data-testid="daemon-unavailable-settings"
      >
        <div class="space-y-1">
          <p class="text-xs font-semibold text-foreground">Daemon unavailable</p>
          <p class="text-xs text-muted">
            Connect or start the daemon to view and change these settings.
          </p>
          <Show when={configError()}>
            {(msg) => (
              <p class="font-mono text-[11px] text-muted break-words">{msg()}</p>
            )}
          </Show>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <button
            type="button"
            class="focus-ring rounded-lg border border-signal/40 bg-signal/10 px-3 py-1.5 text-xs font-medium text-signal transition-colors hover:bg-signal/20 cursor-pointer"
            onClick={() => void loadConfig()}
          >
            Retry
          </button>
          <Show when={tab() !== "system"}>
            <button
              type="button"
              class="focus-ring rounded-lg border border-line bg-surface px-3 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-raised cursor-pointer"
              onClick={() => setTab("system")}
            >
              Open System Health
            </button>
          </Show>
        </div>
      </div>
    </Show>
  );

  const isDaemonConfigTab = () =>
    tab() === "usage"
    || tab() === "agents"
    || tab() === "notifications"
    || tab() === "appearance"
    || tab() === "remote";

  return (
    <Modal title="Settings" subtitle="Preferences are stored by the daemon and shared with the TUI." width={tab() === "usage" ? "min(70rem, 95vw)" : "min(56rem, 95vw)"} onClose={props.onClose} footer={footer()}>
      <div class="sticky -top-4 z-10 -mx-5 -mt-4 mb-5 border-b border-line bg-surface/95 px-5 pt-3 pb-2.5 backdrop-blur">
        <div class="flex items-center gap-2">
        <div class="flex min-w-0 flex-1 items-center justify-between overflow-x-auto rounded-lg border border-line bg-raised/50 p-0.5" role="tablist" aria-label="Settings sections">
          <For each={TABS}>
            {(item) => (
              <button
                type="button"
                role="tab"
                aria-selected={tab() === item.id}
                class={`focus-ring shrink-0 whitespace-nowrap rounded-md px-2.5 py-1 text-center text-xs font-medium transition-colors ${
                  tab() === item.id ? "bg-surface text-foreground shadow-xs font-semibold" : "text-muted hover:text-foreground"
                }`}
                onClick={() => {
                  setTab(item.id);
                  setPickerAgent(null);
                }}
              >
                {item.label}
              </button>
            )}
          </For>
        </div>
          <div class="relative w-44 shrink-0">
            <label class="relative block">
              <span class="sr-only">Search settings</span>
              <span class="pointer-events-none absolute left-2 top-1/2 -translate-y-1/2 text-muted">
                <IconSearch size={12} />
              </span>
              <input
                type="search"
                role="combobox"
                aria-expanded={searchResults().length > 0}
                aria-controls="settings-search-results"
                aria-autocomplete="list"
                class="focus-ring h-7 w-full rounded-lg border border-line bg-background pl-7 pr-2 font-sans text-xs text-foreground outline-none placeholder:text-muted"
                placeholder="Search settings"
                value={search()}
                onInput={(event) => {
                  setSearch(event.currentTarget.value);
                  setSearchIndex(0);
                }}
                onKeyDown={(event) => {
                  const results = searchResults();
                  if (event.key === "Escape" && search()) {
                    // Clear the query first; a second Escape closes the dialog as usual.
                    event.stopPropagation();
                    setSearch("");
                  } else if (event.key === "ArrowDown" && results.length) {
                    event.preventDefault();
                    setSearchIndex((searchIndex() + 1) % results.length);
                  } else if (event.key === "ArrowUp" && results.length) {
                    event.preventDefault();
                    setSearchIndex((searchIndex() - 1 + results.length) % results.length);
                  } else if (event.key === "Enter" && results[searchIndex()]) {
                    event.preventDefault();
                    jumpToSetting(results[searchIndex()]);
                  }
                }}
              />
            </label>
            <Show when={search().trim()}>
              <ul
                id="settings-search-results"
                role="listbox"
                aria-label="Matching settings"
                class="absolute right-0 top-full z-20 mt-1 w-72 overflow-hidden rounded-lg border border-line bg-surface py-1 shadow-[0_12px_36px_var(--shadow)]"
              >
                <For each={searchResults()} fallback={<li class="px-3 py-2 text-xs text-muted">No setting matches.</li>}>
                  {(entry, index) => (
                    <li
                      role="option"
                      aria-selected={searchIndex() === index()}
                      class={`flex cursor-pointer items-baseline justify-between gap-3 px-3 py-1.5 text-xs ${searchIndex() === index() ? "bg-raised text-foreground" : "text-foreground hover:bg-raised/60"}`}
                      onMouseDown={(event) => {
                        // Before the input loses focus, or the list is gone by the time of the click.
                        event.preventDefault();
                        jumpToSetting(entry);
                      }}
                    >
                      <span class="min-w-0 truncate">{entry.label}</span>
                      <span class="shrink-0 text-[11px] text-muted">{tabLabel(entry.tab)}</span>
                    </li>
                  )}
                </For>
              </ul>
            </Show>
          </div>
        </div>
      </div>

      <Show when={error()}>
        <p class="mb-4 rounded-xl border border-fault/30 bg-fault/8 p-3 text-xs text-fault">{error()}</p>
      </Show>
      {/* A floor on the body height keeps the modal from collapsing and re-centering when a
          short tab (Policies with no rules, Remote with no devices) follows a tall one. */}
      <div class="min-h-[26rem] space-y-6" ref={settingsBody}>
        <Show when={tab() === "general"}>
          <Show when={config()} fallback={daemonConfigFallback()}>
            {(settings) => (
              <>
                <section class="space-y-4">
                  <p class="settings-heading">General Configuration</p>
                  <Select
                    label="Default Agent Runtime"
                    value={String(settings().default_agent ?? "")}
                    options={agentSelectOptions(agents(), settings().default_agent)}
                    onChange={(value) => patch({ default_agent: value || null })}
                  />
                  <TextField label="Worktree Template" value={settings().worktree_template} onInput={(value) => patch({ worktree_template: value }, true)} />
                  <TextField label="Auto-continue Message" value={settings().auto_continue_message} onInput={(value) => patch({ auto_continue_message: value }, true)} />
                  <div class="grid gap-2 sm:grid-cols-2">
                    <Switch
                      label="Auto-collapse lanes with no active agent"
                      description={AUTO_COLLAPSE_DESCRIPTION}
                      checked={autoCollapseEmpty()}
                      onChange={(value) => {
                        setAutoCollapseEmpty(value);
                        saveAutoCollapseEmptyLanes(value);
                      }}
                    />
                    <For each={GENERAL_TOGGLES}>
                      {([key, label, description]) => <Switch label={label} description={description} checked={Boolean(settings()[key])} onChange={(value) => patch({ [key]: value } as Partial<ConfigView>)} />}
                    </For>
                  </div>
                </section>

                <section class="space-y-3 border-t border-line/70 pt-5">
                  <p class="settings-heading">Repomind Orchestration</p>
                  <Select
                    label="Repomind Orchestrator Runtime"
                    value={String(settings().orchestrator_agent ?? "")}
                    options={agentSelectOptions(agents(), settings().orchestrator_agent)}
                    onChange={(value) => patch({ orchestrator_agent: value || null })}
                  />
                  <TextField
                    label="Repomind Model"
                    value={String(settings().orchestrator_model ?? "")}
                    placeholder="opus / sonnet"
                    onInput={(value) => patch({ orchestrator_model: value || null }, true)}
                  />
                </section>
              </>
            )}
          </Show>

          <section class="space-y-3 border-t border-line/70 pt-5">
                <p class="settings-heading">Software Updates</p>
                <div class="flex items-center gap-3">
                  <button
                    type="button"
                    class="focus-ring rounded-lg border border-line bg-surface px-3.5 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-raised disabled:opacity-50"
                    disabled={checking()}
                    onClick={() => void checkForUpdates()}
                  >
                    {checking() ? "Checking…" : "Check for updates"}
                  </button>
                  <Show when={availableUpdate()}>
                    {(update) => (
                      <button
                        type="button"
                        class="focus-ring rounded-lg bg-signal px-3.5 py-1.5 text-xs font-semibold text-background transition-colors hover:bg-signal/90 disabled:opacity-50"
                        disabled={checking()}
                        onClick={() => void installUpdate()}
                      >
                        Install {update().version} & restart
                      </button>
                    )}
                  </Show>
                  <Show when={progress()?.total}>
                    <progress class="h-1.5 flex-1 accent-signal" max={progress()!.total} value={progress()!.downloaded} />
                  </Show>
                </div>
              </section>

              <section class="space-y-3 border-t border-line/70 pt-5">
                <p class="settings-heading">Onboarding & Setup</p>
                <div class="flex items-center justify-between gap-3">
                  <div class="min-w-0">
                    <p class="text-xs font-medium text-foreground">Setup wizard</p>
                    <p class="mt-0.5 text-[11px] text-muted leading-snug">
                      Run first-run setup again from the top: system check, repositories, default agent, alerts, and Repomind.
                    </p>
                  </div>
                  <button
                    type="button"
                    class="focus-ring shrink-0 rounded-lg border border-line bg-surface px-3.5 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-raised cursor-pointer"
                    onClick={() => {
                      props.onClose();
                      props.onReplayOnboarding?.();
                    }}
                  >
                    Replay Onboarding
                  </button>
                </div>
              </section>

              <Show when={props.fleet}>
                <section class="space-y-4 border-t border-line/70 pt-5">
                  <p class="settings-heading">Daemon & Recovery</p>

                  <div class="rounded-xl border border-line/80 bg-surface/50 p-4 space-y-3">
                    <div class="flex items-center justify-between gap-3">
                      <div class="min-w-0">
                        <p class="text-xs font-medium text-foreground">Background Daemon</p>
                        <p class="mt-0.5 text-[11px] text-muted leading-snug">
                          The daemon streams terminal state and manages agent sessions.
                          {daemonInfo()?.service_managed
                            ? " Running as a system service (launchd/systemd)."
                            : " Running as an unmanaged background process."}
                        </p>
                      </div>
                      <div class="flex items-center gap-2 shrink-0">
                        <Show when={daemonInfo()}>
                          <span class={`inline-flex items-center gap-1.5 rounded-md px-2 py-0.5 text-[10px] font-medium ${
                            daemonInfo()!.service_managed
                              ? "bg-signal/10 text-signal"
                              : "bg-muted/10 text-muted"
                          }`}>
                            {daemonInfo()!.service_managed ? "service" : "process"}
                          </span>
                        </Show>
                        <button
                          type="button"
                          class="focus-ring rounded-lg border border-line bg-surface px-3.5 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-raised disabled:opacity-50"
                          disabled={daemonBusy()}
                          onClick={async () => {
                            setDaemonBusy(true);
                            try {
                              const { stopDaemon } = await import("../ipc/daemonControl");
                              // The connected settings modal offers stop; it does not resolve the
                              // daemon’s transitional state.
                              await stopDaemon();
                              setDaemonInfo((prev) => prev ? { ...prev, status: "stopped" } : prev);
                            } catch (e) {
                              setError(e instanceof Error ? e.message : String(e));
                            } finally {
                              setDaemonBusy(false);
                            }
                          }}
                        >
                          {daemonBusy() ? "Working…" : "Stop Daemon"}
                        </button>
                        <button
                          type="button"
                          class="focus-ring rounded-lg border border-signal/40 bg-signal/10 px-3.5 py-1.5 text-xs font-medium text-signal transition-colors hover:bg-signal/20 disabled:opacity-50"
                          disabled={daemonBusy()}
                          onClick={async () => {
                            setDaemonBusy(true);
                            try {
                              const { startDaemon } = await import("../ipc/daemonControl");
                              await startDaemon();
                              setDaemonInfo((prev) => prev ? { ...prev, status: "running" } : prev);
                              if (!config()) void loadConfig();
                            } catch (e) {
                              setError(e instanceof Error ? e.message : String(e));
                            } finally {
                              setDaemonBusy(false);
                            }
                          }}
                        >
                          Start Daemon
                        </button>
                      </div>
                    </div>
                  </div>

                  <div class="rounded-xl border border-line/80 bg-surface/50 p-4 space-y-3">
                    <div class="flex items-center justify-between gap-3">
                      <div class="min-w-0">
                        <p class="text-xs font-medium text-foreground">Reset Daemon</p>
                        <p class="mt-0.5 text-[11px] text-muted leading-snug">
                          Restart the background daemon and clear all in-memory caches (overlay state, prompt caches,
                          known sessions). Use when agents stop showing up or the sidebar looks stale.
                        </p>
                      </div>
                      <Show when={!confirmRestart()} fallback={
                        <div class="flex items-center gap-2 shrink-0">
                          <span class="text-[11px] text-attention">Lanes will briefly disconnect.</span>
                          <button
                            type="button"
                            class="focus-ring rounded-lg border border-attention/40 bg-attention/10 px-3.5 py-1.5 text-xs font-semibold text-attention transition-colors hover:bg-attention/20 disabled:opacity-50"
                            disabled={daemonBusy()}
                            onClick={async () => {
                              setDaemonBusy(true);
                              setConfirmRestart(false);
                              try {
                                const { restartDaemon } = await import("../ipc/daemonControl");
                                await restartDaemon();
                                if (!config()) void loadConfig();
                              } catch (e) {
                                setError(e instanceof Error ? e.message : String(e));
                              } finally {
                                setDaemonBusy(false);
                              }
                            }}
                          >
                            {daemonBusy() ? "Restarting…" : "Confirm Reset"}
                          </button>
                          <button
                            type="button"
                            class="focus-ring rounded-lg border border-line bg-surface px-3 py-1.5 text-xs font-medium text-muted transition-colors hover:bg-raised"
                            onClick={() => setConfirmRestart(false)}
                          >
                            Cancel
                          </button>
                        </div>
                      }>
                        <button
                          type="button"
                          class="focus-ring rounded-lg border border-attention/40 bg-attention/10 px-3.5 py-1.5 text-xs font-medium text-attention transition-colors hover:bg-attention/20 disabled:opacity-50 shrink-0"
                          disabled={daemonBusy()}
                          onClick={() => setConfirmRestart(true)}
                        >
                          Reset Daemon
                        </button>
                      </Show>
                    </div>
                  </div>

                  <div class="rounded-xl border border-line/80 bg-surface/50 p-4 space-y-3">
                    <div class="flex items-center justify-between gap-3">
                      <div class="min-w-0">
                        <p class="text-xs font-medium text-foreground">Restore Orphaned Agents</p>
                        <p class="mt-0.5 text-[11px] text-muted leading-snug">
                          Re-adopt external or disconnected agent sessions back into tmux management.
                          Use after a tmux crash or when agents disappear from the sidebar.
                        </p>
                      </div>
                      <div class="flex items-center gap-2 shrink-0">
                        <Show when={orphanCount() > 0}>
                          <span class="inline-flex items-center rounded-md bg-attention/10 px-2 py-0.5 text-[10px] font-medium text-attention">
                            {orphanCount()} orphaned
                          </span>
                        </Show>
                        <Show when={restoreResult()}>
                          <span class="text-[11px] text-signal">{restoreResult()}</span>
                        </Show>
                        <button
                          type="button"
                          class="focus-ring rounded-lg border border-signal/40 bg-signal/10 px-3.5 py-1.5 text-xs font-medium text-signal transition-colors hover:bg-signal/20 disabled:opacity-50"
                          disabled={restoreBusy() || orphanCount() === 0}
                          onClick={async () => {
                            if (!props.actions) return;
                            setRestoreBusy(true);
                            setRestoreResult(null);
                            try {
                              const restored = await props.actions.restoreAllAgents();
                              setRestoreResult(`Restored ${restored} session${restored !== 1 ? "s" : ""}`);
                              setTimeout(() => setRestoreResult(null), 5000);
                            } catch (e) {
                              setError(e instanceof Error ? e.message : String(e));
                            } finally {
                              setRestoreBusy(false);
                            }
                          }}
                        >
                          {restoreBusy()
                            ? "Restoring…"
                            : orphanCount() === 0
                              ? "No orphans detected"
                              : `Restore ${orphanCount()} Agent${orphanCount() !== 1 ? "s" : ""}`}
                        </button>
                      </div>
                    </div>
                  </div>
                </section>
              </Show>
            </Show>

            <Show when={tab() === "system"}>
              <SystemHealthView onConfigureCustomAgents={() => setTab("agents")} />
            </Show>

            <Show when={isDaemonConfigTab()}>
              <Show when={config()} fallback={daemonConfigFallback()}>
                {(settings) => (
                  <>
                    <Show when={tab() === "usage"}>
                      <UsageSettingsView
                        settings={settings()}
                        patch={patch}
                        initialFilter={props.initialUsageFilter}
                      />
                    </Show>

            <Show when={tab() === "agents"}>
              <div class="space-y-6">
                <section aria-label="Default agent views">
                  <p class="settings-heading">Default view</p>
                  <p class="mt-1 mb-3 text-xs text-muted">Choose how each agent opens. A lane can keep its own view.</p>
                  <For each={knownAgentsList().map((agent) => agent.name)}>{(name) => <div class="flex items-center justify-between gap-4 border-b border-line py-2.5">
                    <span class="font-mono text-xs">{name}</span>
                    <div class="flex items-center gap-3">
                      <Show when={!hasTranscriptSource(name)}><span class="text-xs text-muted">Terminal only</span></Show>
                      <ViewToggle label={`${name} default view`} disabled={!hasTranscriptSource(name)} value={hasTranscriptSource(name) ? resolveAgentView(null, name, config()?.agent_views ?? {}) : "terminal"} onChange={(view) => patch({ agent_views: { ...config()?.agent_views, [name]: view } })} />
                    </div>
                  </div>}</For>
                </section>

                <section aria-label="Conversation detail" class="space-y-3 scroll-mt-20">
                  <p class="settings-heading">Chat detail</p>
                  <p class="text-xs text-muted">Summary keeps work collapsed and hides notices. Normal adds limit notices. Verbose opens work and includes all turn notices. Your chat's detail control sets this unless you customize an agent below.</p>
                  <For each={knownAgentsList().filter((agent) => hasTranscriptSource(agent.name)).map((agent) => agent.name)}>{(name) => <details class="border-b border-line py-2">
                    <summary class="focus-ring cursor-pointer text-xs py-1">{name}<span class="ml-3 text-muted">{config()?.agent_status_rows?.[name] === undefined ? "Follow detail level" : "Custom turn notices"}</span></summary>
                    <div class="py-3 space-y-2">
                      <Switch label={`${name}: Follow detail level`} checked={config()?.agent_status_rows?.[name] === undefined} onChange={(follow) => {
                        const next = { ...config()?.agent_status_rows };
                        if (follow) delete next[name]; else next[name] = ["rate_limit", "usage_limit"];
                        patch({ agent_status_rows: next });
                      }} />
                      <Show when={config()?.agent_status_rows?.[name] !== undefined}><p class="text-xs text-muted">These notices appear inside the turn's work summary at every detail level.</p><For each={STATUS_ROWS}>{([key, label]) => <Switch label={`${name}: ${label}`} checked={config()?.agent_status_rows?.[name]?.includes(key) ?? false} onChange={(show) => {
                        const current = config()?.agent_status_rows?.[name] ?? [];
                        patch({ agent_status_rows: { ...config()?.agent_status_rows, [name]: show ? [...current, key] : current.filter((item) => item !== key) } });
                      }} />}</For></Show>
                    </div>
                  </details>}</For>
                </section>

                <section class="space-y-4">
                  <div>
                    <p class="settings-heading">Custom Agent Registrations</p>
                    <p class="mt-0.5 text-xs text-muted">
                      Register custom coding agent CLIs with arbitrary arguments to spawn in git worktree lanes.
                    </p>
                  </div>

                  <form
                    class="rounded-xl border border-line bg-surface/50 p-4 space-y-3"
                    onSubmit={addCustomAgent}
                    aria-label="Register custom agent"
                  >
                    <div class="flex items-center justify-between">
                      <span class="text-xs font-semibold text-foreground">Register New Agent</span>
                      <Show when={customAgentSuccess()}>
                        {(msg) => (
                          <span class="text-xs text-signal font-medium animate-in fade-in flex items-center gap-1">
                            <IconCheck size={12} />
                            {msg()}
                          </span>
                        )}
                      </Show>
                    </div>

                    <div class="grid gap-3 sm:grid-cols-2">
                      <label class="block">
                        <span class="text-[11px] font-medium text-muted block mb-1">Agent Name / Kind</span>
                        <input
                          type="text"
                          class="focus-ring h-8 w-full rounded-lg border border-line bg-surface px-3 text-xs text-foreground outline-none placeholder:text-muted"
                          placeholder="e.g. 'devin', 'gemini-cli', 'deepseek'"
                          value={customAgentName()}
                          onInput={(e) => {
                            setCustomAgentName(e.currentTarget.value);
                            if (customAgentError()) setCustomAgentError(null);
                          }}
                        />
                      </label>

                      <label class="block">
                        <span class="text-[11px] font-medium text-muted block mb-1">Launch Command</span>
                        <input
                          type="text"
                          class="focus-ring h-8 w-full rounded-lg border border-line bg-surface px-3 text-xs font-mono text-foreground outline-none placeholder:text-muted"
                          placeholder="e.g. 'gemini --repomon', 'python run.py'"
                          value={customAgentCommand()}
                          onInput={(e) => {
                            setCustomAgentCommand(e.currentTarget.value);
                            if (customAgentError()) setCustomAgentError(null);
                          }}
                        />
                      </label>
                    </div>

                    <Show when={customAgentError()}>
                      {(errMsg) => (
                        <div
                          role="alert"
                          class="flex items-start justify-between gap-2 rounded-lg border border-fault/30 bg-fault/10 p-2.5 text-xs text-fault animate-in fade-in"
                        >
                          <div class="flex items-center gap-1.5">
                            <span class="font-medium">{errMsg()}</span>
                          </div>
                          <button
                            type="button"
                            class="text-fault/70 hover:text-fault p-0.5 cursor-pointer"
                            onClick={() => setCustomAgentError(null)}
                            aria-label="Dismiss error"
                          >
                            <IconClose size={12} />
                          </button>
                        </div>
                      )}
                    </Show>

                    <div class="flex items-center justify-end pt-1">
                      <button
                        type="submit"
                        class="focus-ring inline-flex items-center gap-1.5 rounded-lg bg-signal px-4 py-1.5 text-xs font-semibold text-background transition-colors hover:bg-signal/90 disabled:opacity-50 cursor-pointer"
                        disabled={customAgentBusy() || !customAgentName().trim() || !customAgentCommand().trim()}
                      >
                        <IconPlus size={13} />
                        <span>{customAgentBusy() ? "Registering…" : "Register Agent"}</span>
                      </button>
                    </div>
                  </form>

                  <div class="space-y-2.5">
                    <Show
                      when={customAgentsList().length > 0}
                      fallback={
                        <div class="rounded-xl border border-dashed border-line/80 bg-surface/20 p-5 text-center space-y-1">
                          <p class="text-xs font-medium text-foreground">No custom agents registered</p>
                          <p class="text-[11px] text-muted max-w-md mx-auto">
                            Add a custom CLI above to launch specialized scripts, local models, or proprietary agent binaries alongside built-in runtimes.
                          </p>
                        </div>
                      }
                    >
                      <For each={customAgentsList()}>
                        {(agent) => {
                          const currentKey = () =>
                            settings().agent_icons?.[agent.name.toLowerCase()] ??
                            settings().agent_icons?.[agent.name] ??
                            resolveAgentIconKey(agent.name);
                          const isDefault = () =>
                            Boolean(settings().default_agent === agent.name || agent.isDefault);

                          return (
                            <div class="flex flex-col sm:flex-row sm:items-center justify-between gap-3 rounded-xl border border-line/80 bg-surface/50 p-3.5 transition-colors hover:bg-surface/80">
                              <div class="flex items-center gap-3 min-w-0">
                                <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border border-line bg-raised/70 text-foreground">
                                  <AgentIcon agent={agent.name} iconKey={currentKey()} size={18} />
                                </div>
                                <div class="min-w-0 space-y-1">
                                  <div class="flex items-center gap-2 flex-wrap">
                                    <span class="truncate font-semibold text-xs text-foreground">{agent.name}</span>
                                    <span class="rounded px-1.5 py-0.2 text-[9.5px] font-mono uppercase tracking-wider bg-attention/10 text-attention border border-attention/25">
                                      Custom
                                    </span>
                                    <Show when={isDefault()}>
                                      <span class="flex items-center gap-1 rounded bg-signal/15 border border-signal/30 px-1.5 py-0.2 text-[9.5px] font-mono text-signal font-medium">
                                        <span class="size-1 rounded-full bg-signal" />
                                        Default Agent
                                      </span>
                                    </Show>
                                  </div>
                                  <div class="flex items-center gap-1.5">
                                    <span class="text-[10.5px] text-muted font-medium">Command:</span>
                                    <code class="font-mono text-[10.5px] text-foreground bg-surface px-1.5 py-0.2 rounded border border-line select-all truncate max-w-xs">
                                      {agent.command}
                                    </code>
                                  </div>
                                </div>
                              </div>

                              <div class="flex items-center gap-1.5 shrink-0 self-end sm:self-center">
                                <Show when={!isDefault()}>
                                  <button
                                    type="button"
                                    class="focus-ring inline-flex items-center gap-1 rounded-lg border border-line bg-surface px-2.5 py-1 text-xs text-muted transition-colors hover:bg-raised hover:text-foreground cursor-pointer"
                                    onClick={() => setDefaultAgent(agent.name)}
                                    title="Set as default agent for new lanes and spawns"
                                    aria-label={`Set ${agent.name} as default agent`}
                                  >
                                    <span>Set as Default</span>
                                  </button>
                                </Show>
                                <button
                                  type="button"
                                  class="focus-ring inline-flex items-center gap-1 rounded-lg border border-line bg-surface px-2.5 py-1 text-xs font-medium text-foreground transition-colors hover:bg-raised cursor-pointer"
                                  onClick={() => {
                                    setPickerAgent(agent.name);
                                    setIconFilter("");
                                  }}
                                  aria-label={`Change icon for ${agent.name}`}
                                >
                                  <span>Change Icon…</span>
                                </button>
                                <button
                                  type="button"
                                  class="focus-ring inline-flex items-center gap-1 rounded-lg border border-fault/30 bg-fault/5 px-2.5 py-1 text-xs text-fault transition-colors hover:bg-fault/15 hover:border-fault/50 cursor-pointer"
                                  onClick={() => removeCustomAgent(agent.name)}
                                  title={`Remove custom agent ${agent.name}`}
                                  aria-label={`Remove agent ${agent.name}`}
                                >
                                  <IconTrash size={12} />
                                  <span>Remove</span>
                                </button>
                              </div>
                            </div>
                          );
                        }}
                      </For>
                    </Show>
                  </div>
                </section>

                <section class="space-y-4 border-t border-line/70 pt-5">
                  <div class="flex items-center justify-between">
                    <div>
                      <p class="settings-heading">Built-in Runtime Icons & Overrides</p>
                      <p class="mt-0.5 text-xs text-muted">
                        Customize geometric visual identities for built-in runtimes (Claude Code, Cursor, Antigravity, OpenCode, Codex, Aider).
                      </p>
                    </div>
                  </div>

                  <div class="space-y-2">
                    <For each={knownAgentsList().filter((a) => !a.custom)}>
                      {(agent) => {
                        const currentKey = () =>
                          settings().agent_icons?.[agent.name.toLowerCase()] ??
                          settings().agent_icons?.[agent.name] ??
                          resolveAgentIconKey(agent.name);
                        const hasOverride = () =>
                          Boolean(
                            settings().agent_icons?.[agent.name.toLowerCase()] ||
                              settings().agent_icons?.[agent.name]
                          );
                        const currentEntry = () =>
                          AGENT_ICON_CATALOG.find((c) => c.id === currentKey());
                        const isDefault = () =>
                          Boolean(settings().default_agent === agent.name);

                        return (
                          <div class="flex items-center justify-between rounded-xl border border-line/80 bg-surface/50 p-3 transition-colors hover:bg-surface/80">
                            <div class="flex items-center gap-3 min-w-0">
                              <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border border-line bg-raised/70 text-foreground">
                                <AgentIcon agent={agent.name} iconKey={currentKey()} size={18} />
                              </div>
                              <div class="min-w-0">
                                <div class="flex items-center gap-2">
                                  <span class="truncate font-medium text-xs text-foreground">{agent.name}</span>
                                  <span class="rounded bg-surface px-1.5 py-0.2 text-[9.5px] font-mono uppercase tracking-wider text-muted border border-line">
                                    Built-in
                                  </span>
                                  <Show when={isDefault()}>
                                    <span class="flex items-center gap-1 rounded bg-signal/15 border border-signal/30 px-1.5 py-0.2 text-[9.5px] font-mono text-signal font-medium">
                                      <span class="size-1 rounded-full bg-signal" />
                                      Default
                                    </span>
                                  </Show>
                                </div>
                                <p class="truncate text-[11px] text-muted">
                                  {hasOverride() ? (
                                    <span class="text-signal font-medium">
                                      Custom icon: {currentEntry()?.label ?? currentKey()}
                                    </span>
                                  ) : (
                                    <span>Default: {currentEntry()?.label ?? currentKey()}</span>
                                  )}
                                </p>
                              </div>
                            </div>

                            <div class="flex items-center gap-2 shrink-0">
                              <Show when={!isDefault()}>
                                <button
                                  type="button"
                                  class="focus-ring inline-flex items-center gap-1 rounded-lg border border-line bg-surface px-2.5 py-1 text-xs text-muted transition-colors hover:bg-raised hover:text-foreground cursor-pointer"
                                  onClick={() => setDefaultAgent(agent.name)}
                                  title="Set as default agent for new lanes and spawns"
                                  aria-label={`Set ${agent.name} as default agent`}
                                >
                                  <span>Set as Default</span>
                                </button>
                              </Show>
                              <Show when={hasOverride()}>
                                <button
                                  type="button"
                                  class="focus-ring inline-flex items-center gap-1 rounded-lg border border-line/60 bg-surface px-2.5 py-1 text-xs text-muted transition-colors hover:bg-raised hover:text-foreground cursor-pointer"
                                  onClick={() => updateAgentIcon(agent.name, null)}
                                  title="Reset to default icon"
                                >
                                  <IconRefresh size={12} />
                                  <span>Reset</span>
                                </button>
                              </Show>
                              <button
                                type="button"
                                class="focus-ring inline-flex items-center gap-1.5 rounded-lg border border-line bg-surface px-3 py-1 text-xs font-medium text-foreground transition-colors hover:bg-raised cursor-pointer"
                                onClick={() => {
                                  setPickerAgent(agent.name);
                                  setIconFilter("");
                                }}
                                aria-label={`Change icon for ${agent.name}`}
                              >
                                <span>Change Icon…</span>
                              </button>
                            </div>
                          </div>
                        );
                      }}
                    </For>
                  </div>
                </section>
              </div>
            </Show>

            <Show when={tab() === "notifications"}>
              <section class="space-y-4">
                <p class="settings-heading">Alert Notifications</p>
                <Switch label="Enable notifications" description="The master switch. Off silences every alert below." checked={settings().notify_enabled} onChange={(value) => patch({ notify_enabled: value })} />
                <div class="grid gap-2 sm:grid-cols-2">
                  <For each={NOTIFY_TOGGLES}>
                    {([key, label, description]) => <Switch label={label} description={description} checked={Boolean(settings()[key])} disabled={!settings().notify_enabled} onChange={(value) => patch({ [key]: value } as Partial<ConfigView>)} />}
                  </For>
                </div>
                <div class="space-y-3 border-t border-line/70 pt-5">
                  <p class="settings-heading">Audio Cues</p>
                  <div class="grid gap-2 sm:grid-cols-2">
                    <Switch
                      label="Play sound cues"
                      checked={settings().notify_sound}
                      disabled={!settings().notify_enabled}
                      onChange={(value) => patch({ notify_sound: value })}
                    />
                    <Switch
                      label="Only while unfocused"
                      checked={settings().notify_sound_unfocused_only}
                      disabled={!settings().notify_enabled || !settings().notify_sound}
                      onChange={(value) => patch({ notify_sound_unfocused_only: value })}
                    />
                  </div>
                  <label class="block">
                    <span class="section-label">Volume ({Math.round(settings().notify_sound_volume * 100)}%)</span>
                    <input
                      class="mt-2 w-full accent-signal"
                      type="range"
                      min="0"
                      max="1"
                      step="0.05"
                      value={settings().notify_sound_volume}
                      disabled={!settings().notify_enabled || !settings().notify_sound}
                      onInput={(event) => patch({ notify_sound_volume: Number(event.currentTarget.value) })}
                      onChange={(event) => patch({ notify_sound_volume: Number(event.currentTarget.value) })}
                    />
                  </label>
                  <div class="space-y-2 border-t border-line/70 pt-4">
                    <div>
                      <p class="settings-heading">Sound Profile</p>
                      <p class="mt-0.5 text-xs text-muted">
                        Select the acoustic personality and synthesizer contour for all notification sound cues.
                      </p>
                    </div>
                    <div class="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-3">
                      <For each={SOUND_PROFILES}>
                        {(prof) => {
                          const isSelected = () => activeSoundProfile() === prof.id;
                          return (
                            <button
                              type="button"
                              class={`focus-ring flex flex-col rounded-xl border p-2.5 text-left transition-all ${
                                isSelected()
                                  ? "border-signal bg-signal/5 ring-1 ring-signal/30"
                                  : "border-line bg-surface hover:bg-raised/50"
                              }`}
                              onClick={() => {
                                setActiveSoundProfile(prof.id);
                                saveSoundProfile(prof.id);
                                props.onPreviewSound?.("agent-finished", settings().notify_sound_volume, prof.id);
                              }}
                            >
                              <div class="flex items-center justify-between">
                                <span class="text-xs font-semibold text-foreground">{prof.name}</span>
                                <Show when={isSelected()}>
                                  <span class="text-signal"><IconCheck size={13} /></span>
                                </Show>
                              </div>
                              <span class="mt-1 text-[11px] text-muted leading-snug">{prof.description}</span>
                            </button>
                          );
                        }}
                      </For>
                    </div>
                  </div>

                  <div class="grid gap-2 sm:grid-cols-2">
                    <For each={SOUND_CUE_CONTROLS}>
                      {(item) => (
                        <div class="flex items-center gap-2 rounded-lg border border-line bg-surface/50 p-2">
                          <div class="min-w-0 flex-1">
                            <Switch
                              label={item.label}
                              checked={Boolean(settings()[item.key])}
                              disabled={!settings().notify_enabled || !settings().notify_sound}
                              onChange={(value) => patch({ [item.key]: value } as Partial<ConfigView>)}
                            />
                          </div>
                          <button
                            type="button"
                            class="focus-ring rounded-md border border-line bg-surface px-2 py-1 text-[11px] font-medium text-muted transition-colors hover:bg-raised hover:text-foreground"
                            aria-label={`Preview ${item.label}`}
                            onClick={() => props.onPreviewSound?.(item.cue, settings().notify_sound_volume, activeSoundProfile())}
                          >
                            Play
                          </button>
                        </div>
                      )}
                    </For>
                  </div>
                </div>
              </section>
            </Show>

            <Show when={tab() === "appearance"}>
              <div class="space-y-6">

                <section class="space-y-3">
                  <div>
                    <p class="settings-heading">Color Themes & Presets</p>
                    <p class="mt-0.5 text-xs text-muted">
                      Select a theme palette for the application, terminal panes, and interactive chrome.
                    </p>
                  </div>

                  <div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
                    <For each={THEME_PRESETS}>
                      {(preset) => {
                        const isSelected = () => currentTheme() === preset.id;
                        return (
                          <button
                            type="button"
                            class={`focus-ring relative flex flex-col rounded-xl border p-3 text-left transition-all ${
                              isSelected()
                                ? "border-signal bg-signal/5 shadow-xs ring-1 ring-signal/30"
                                : "border-line bg-surface hover:border-line hover:bg-raised/40"
                            }`}
                            onClick={() => selectTheme(preset.id)}
                            aria-pressed={isSelected()}
                          >

                            <div
                              class="mb-2.5 flex h-10 w-full items-center justify-between rounded-lg border px-3"
                              style={{
                                "background-color": preset.preview.bg,
                                "border-color": preset.preview.line,
                              }}
                            >
                              <div class="flex items-center gap-1.5">
                                <span
                                  class="size-2.5 rounded-full"
                                  style={{ "background-color": preset.preview.signal }}
                                />
                                <span
                                  class="h-2 w-8 rounded-sm"
                                  style={{ "background-color": preset.preview.surface }}
                                />
                              </div>
                              <span
                                class="h-2 w-12 rounded-sm"
                                style={{ "background-color": preset.preview.line }}
                              />
                            </div>

                            <div class="flex items-center justify-between">
                              <span class="text-xs font-semibold text-foreground">
                                {preset.name}
                              </span>
                              <Show when={isSelected()}>
                                <span class="text-signal">
                                  <IconCheck size={14} />
                                </span>
                              </Show>
                            </div>
                            <span class="mt-0.5 text-[11px] leading-snug text-muted line-clamp-2">
                              {preset.description}
                            </span>
                          </button>
                        );
                      }}
                    </For>
                  </div>
                </section>

                <section class="space-y-3 border-t border-line/70 pt-5">
                  <div>
                    <p class="settings-heading">Brand & Accent Color</p>
                    <p class="mt-0.5 text-xs text-muted">
                      Customizes the primary highlight color used for badges, buttons, active focus rings, and terminal cursors.
                    </p>
                  </div>

                  <div class="flex flex-wrap items-center gap-2">
                    <For each={ACCENT_SWATCHES}>
                      {(swatch) => {
                        const isSelected = () => (settings().accent?.toLowerCase() ?? DEFAULT_ACCENT) === swatch.id;
                        return (
                          <button
                            type="button"
                            class={`focus-ring relative flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs font-medium transition-all ${
                              isSelected()
                                ? "border-signal bg-raised text-foreground shadow-xs font-semibold"
                                : "border-line bg-surface text-muted hover:bg-raised hover:text-foreground"
                            }`}
                            onClick={() => selectAccent(swatch.id)}
                            aria-pressed={isSelected()}
                          >
                            <span
                              class="size-3 shrink-0 rounded-full border border-line"
                              style={{ "background-color": swatch.color }}
                            />
                            <span>{swatch.label}</span>
                            <Show when={isSelected()}>
                              <span class="ml-0.5 text-signal">
                                <IconCheck size={12} />
                              </span>
                            </Show>
                          </button>
                        );
                      }}
                    </For>
                  </div>

                  <div class="mt-2 max-w-xs">
                    <ColorField
                      label="Custom Accent Color (Hex)"
                      value={String(settings().accent ?? "")}
                      onChange={(value) => {
                        patch({ accent: value });
                        applyAccent(value);
                      }}
                    />
                  </div>
                </section>

                <section class="space-y-4 border-t border-line/70 pt-5">
                  <div>
                    <p class="settings-heading">Terminal Pane Appearance</p>
                    <p class="mt-0.5 text-xs text-muted">
                      Optionally tint agent terminal backgrounds using the theme accent, and configure font styling.
                    </p>
                  </div>

                  <div
                    class="rounded-xl border border-line p-3 font-mono text-xs leading-relaxed"
                    style={{
                      "background-color": terminalPreviewStyle().background,
                      "font-family": terminalPreviewStyle().fontFamily,
                      "font-size": `${terminalPreviewStyle().fontSize}px`,
                    }}
                    aria-label="Terminal appearance preview"
                  >
                    <div class="flex items-center gap-1.5">
                      <span class="size-1.5 rounded-full bg-signal" aria-hidden="true" />
                      <span class="text-foreground font-semibold">claude-code</span>
                      <span class="text-muted">· lane-81</span>
                    </div>
                    <p class="mt-1.5 text-muted">
                      The quick brown fox jumps over the lazy dog 0123456789
                    </p>
                    <p class="mt-0.5 flex items-center gap-2 text-foreground">
                      <span class="text-signal">$</span>
                      <span>Waiting for your input</span>
                      <span class="inline-block h-3.5 w-[7px] animate-pulse bg-signal" aria-hidden="true" />
                    </p>
                  </div>

                  <Switch
                    label="Let programs in a pane set the clipboard"
                    description="Allows the OSC 52 escape sequence to replace your clipboard, up to 100,000 characters. Anything printed in a pane can send it, so it stays off unless you rely on it. Programs can never read the clipboard this way."
                    checked={clipboardWrites()}
                    onChange={(value) => {
                      setTerminalClipboardWriteEnabled(value);
                      setClipboardWrites(terminalClipboardWriteEnabled());
                    }}
                  />

                  <div class="grid gap-x-6 gap-y-4 sm:grid-cols-2">
                    <div class="space-y-3">
                      <p class="text-xs font-medium text-foreground">Background Tint</p>
                      <Switch
                        label="Tint with theme accent"
                        checked={terminalApp().tintEnabled}
                        onChange={(value) => {
                          const next = { ...terminalApp(), tintEnabled: value };
                          setTerminalApp(next);
                          saveTerminalAppearance(next);
                        }}
                      />
                      <label class="block">
                        <span class="flex items-center justify-between text-xs text-muted">
                          <span>Tint Intensity</span>
                          <span
                            class={`font-mono ${terminalApp().tintEnabled ? "text-foreground" : "text-muted"}`}
                          >
                            {Math.round(terminalApp().tintOpacity * 100)}%
                          </span>
                        </span>
                        <input
                          class="mt-1.5 w-full accent-signal disabled:opacity-40"
                          type="range"
                          min="0.01"
                          max="0.25"
                          step="0.01"
                          value={terminalApp().tintOpacity}
                          disabled={!terminalApp().tintEnabled}
                          onInput={(e) => {
                            const next = { ...terminalApp(), tintOpacity: Number(e.currentTarget.value) };
                            setTerminalApp(next);
                            saveTerminalAppearance(next);
                          }}
                        />
                      </label>
                    </div>

                    <div class="space-y-3">
                      <p class="text-xs font-medium text-foreground">Typeface</p>
                      <Select
                        label="Font Family"
                        value={terminalApp().fontFamily}
                        options={TERMINAL_FONT_FAMILIES.map((font) => ({
                          value: font.id,
                          label: font.label,
                        }))}
                        onChange={(value) => {
                          const next = { ...terminalApp(), fontFamily: value };
                          setTerminalApp(next);
                          saveTerminalAppearance(next);
                        }}
                      />
                      <label class="block">
                        <span class="flex items-center justify-between text-xs text-muted">
                          <span>Font Size</span>
                          <span class="font-mono text-foreground">{terminalApp().fontSize}px</span>
                        </span>
                        <input
                          class="mt-1.5 w-full accent-signal"
                          type="range"
                          min="10"
                          max="18"
                          step="1"
                          value={terminalApp().fontSize}
                          onInput={(e) => {
                            const next = { ...terminalApp(), fontSize: Number(e.currentTarget.value) };
                            setTerminalApp(next);
                            saveTerminalAppearance(next);
                          }}
                        />
                      </label>
                    </div>
                  </div>
                </section>

                <section class="space-y-3 border-t border-line/70 pt-5">
                  <p class="settings-heading">Sidebar & Layout</p>
                  <Select
                    label="Order projects"
                    value={settings().sort_mode ?? (settings().sort_repos_by_activity ? "activity" : "default")}
                    options={[
                      { value: "default", label: "Default" },
                      { value: "activity", label: "Recent activity" },
                      { value: "manual", label: "Manual" },
                    ]}
                    onChange={(value) => patch({ sort_mode: value })}
                  />
                  <Show when={settings().sort_mode === "manual"}>
                    <p class="text-xs text-muted">
                      Drag project headers in the sidebar to arrange them. Right-click a project to rename it.
                    </p>
                  </Show>
                  <Select
                    label="Order agent tabs in a lane"
                    value={settings().tab_sort_mode ?? "activity"}
                    options={[
                      { value: "activity", label: "Recent activity" },
                      { value: "manual", label: "Manual" },
                    ]}
                    onChange={(value) => patch({ tab_sort_mode: value })}
                  />
                  <Show when={settings().tab_sort_mode === "manual"}>
                    <p class="text-xs text-muted">
                      Hover a lane with several agents and drag the roster rows into your own order. Right-click a tab to rename it.
                    </p>
                  </Show>
                </section>
              </div>
            </Show>

            <Show when={tab() === "remote"}>
              <div class="space-y-6">
                <section class="space-y-4">
                  <div class="flex items-start justify-between gap-3">
                    <div>
                      <p class="settings-heading">Remote bridge</p>
                      <p class="mt-0.5 text-xs text-muted">
                        Connect the Repomon companion app over a private WebSocket address, such as your Tailscale network.
                      </p>
                    </div>
                    <span class={`shrink-0 rounded-md px-2 py-0.5 text-[10px] font-medium ${
                      settings().remote_enabled
                        ? "bg-signal/10 text-signal"
                        : "bg-muted/10 text-muted"
                    }`}>
                      {settings().remote_enabled ? "enabled" : "disabled"}
                    </span>
                  </div>

                  <Switch
                    label="Enable companion bridge"
                    checked={Boolean(settings().remote_enabled)}
                    onChange={(value) => patch({ remote_enabled: value })}
                  />

                  <Show when={remoteRestartRequired()}>
                    <div
                      class="flex items-center justify-between gap-3 rounded-xl border border-attention/30 bg-attention/8 p-3"
                      role="status"
                    >
                      <div class="min-w-0">
                        <p class="text-xs font-medium text-attention">Restart required</p>
                        <p class="mt-0.5 text-[11px] leading-snug text-muted">
                          The saved toggle will take effect when the daemon restarts. Until then, the previous bridge state remains active.
                        </p>
                      </div>
                      <button
                        type="button"
                        class="focus-ring shrink-0 rounded-lg border border-attention/40 bg-attention/10 px-3 py-1.5 text-[11px] font-semibold text-attention transition-colors hover:bg-attention/15 disabled:opacity-50"
                        disabled={remoteRestartBusy()}
                        onClick={() => void restartForRemoteChange()}
                      >
                        {remoteRestartBusy() ? "Restarting…" : "Restart daemon"}
                      </button>
                    </div>
                  </Show>

                  <div class="grid gap-2 sm:grid-cols-2">
                    <div class="rounded-lg border border-line bg-surface/60 px-3.5 py-2.5">
                      <span class="section-label">Bind address</span>
                      <p class="mt-1 break-all font-mono text-xs text-foreground">
                        {settings().remote_bind ? `ws://${settings().remote_bind}` : "Not configured"}
                      </p>
                    </div>
                    <div class="rounded-lg border border-line bg-surface/60 px-3.5 py-2.5">
                      <span class="section-label">Legacy token</span>
                      <p class="mt-1 font-mono text-xs text-foreground">
                        {settings().remote_token_masked ?? "Not configured"}
                      </p>
                    </div>
                  </div>

                  <p class="text-[11px] leading-snug text-muted">
                    The legacy token is never shown in full. Pairing creates individually revocable device tokens below; bridge changes intentionally apply after a daemon restart.
                  </p>
                </section>

                <section class="space-y-3 border-t border-line/70 pt-5">
                  <div class="flex items-center justify-between gap-3">
                    <div>
                      <p class="settings-heading">Paired devices</p>
                      <p class="mt-0.5 text-xs text-muted">
                        Review companion devices that can access this bridge and revoke them individually. A device's token is shown only once, when you pair it, and cannot be shown again; to re-pair a device, run the pair command for it again, which replaces its token.
                      </p>
                    </div>
                    <button
                      type="button"
                      class="focus-ring inline-flex shrink-0 items-center gap-1 rounded-lg border border-line bg-surface px-2.5 py-1.5 text-[11px] font-medium text-muted transition-colors hover:bg-raised hover:text-foreground disabled:opacity-50"
                      aria-label="Refresh paired devices"
                      disabled={remoteDevicesLoading()}
                      onClick={() => void loadRemoteDevices()}
                    >
                      <IconRefresh size={12} />
                      Refresh
                    </button>
                  </div>

                  <Show when={remoteDevicesLoading()}>
                    <p class="rounded-lg border border-line bg-surface/50 p-3 text-xs text-muted">Loading paired devices…</p>
                  </Show>
                  <Show when={!remoteDevicesLoading() && remoteDevices().length === 0}>
                    <p class="rounded-lg border border-dashed border-line bg-surface/30 p-3 text-xs text-muted">
                      No named devices are paired. Use <span class="font-mono text-foreground">repomon remote pair --name &lt;device&gt;</span> to create a pairing QR.
                    </p>
                  </Show>
                  <Show when={!remoteDevicesLoading() && remoteDevices().length > 0}>
                    <div class="space-y-2">
                      <For each={remoteDevices()}>
                        {(device) => (
                          <div class="flex items-center justify-between gap-3 rounded-xl border border-line/80 bg-surface/50 p-3 transition-colors hover:bg-surface/80">
                            <div class="min-w-0">
                              <div class="flex items-center gap-2">
                                <span class="truncate text-xs font-semibold text-foreground">{device.name}</span>
                                <span class="rounded bg-surface px-1.5 py-0.5 text-[9.5px] font-mono uppercase tracking-wider text-muted border border-line">
                                  {device.role}
                                </span>
                              </div>
                              <p class="mt-0.5 text-[11px] text-muted">
                                Paired {formatRemoteTimestamp(device.created_at)} · Last seen {formatRemoteTimestamp(device.last_seen_at)}
                              </p>
                            </div>
                            <button
                              type="button"
                              class="focus-ring inline-flex shrink-0 items-center gap-1 rounded-lg border border-fault/30 bg-fault/5 px-2.5 py-1.5 text-[11px] font-medium text-fault transition-colors hover:border-fault/50 hover:bg-fault/10 disabled:opacity-50"
                              disabled={remoteDeviceBusy() === device.name}
                              onClick={() => revokeRemoteDevice(device.name)}
                              aria-label={`Revoke ${device.name}`}
                            >
                              <IconTrash size={12} />
                              {remoteDeviceBusy() === device.name ? "Revoking…" : "Revoke"}
                            </button>
                          </div>
                        )}
                      </For>
                    </div>
                  </Show>
                </section>
              </div>
            </Show>
                  </>
                )}
              </Show>
            </Show>

            <Show when={tab() === "policies"}>
              <PolicySettings initialSection={props.initialPolicySection} />
            </Show>

            <Show when={tab() === "keyboard"}>
              <section class="space-y-3">
                <p class="settings-heading">Keyboard Shortcuts</p>
                <KeyboardHelp />
              </section>
            </Show>
      </div>

      <Show when={pickerAgent()}>
        {(targetAgent) => {
          const currentKey = () =>
            config()?.agent_icons?.[targetAgent().toLowerCase()] ??
            config()?.agent_icons?.[targetAgent()] ??
            resolveAgentIconKey(targetAgent());

          return (
            <div
              class="fixed inset-0 z-50 flex items-center justify-center bg-background/80 p-4 backdrop-blur-xs"
              onClick={(e) => {
                if (e.target === e.currentTarget) setPickerAgent(null);
              }}
            >
              <div class="focus-ring flex max-h-[85vh] w-full max-w-lg flex-col rounded-2xl border border-line bg-surface shadow-2xl overflow-hidden">
                <div class="flex items-center justify-between border-b border-line px-5 py-3.5">
                  <div class="flex items-center gap-2.5">
                    <div class="flex h-7 w-7 items-center justify-center rounded-md border border-line bg-raised text-foreground">
                      <AgentIcon agent={targetAgent()} iconKey={currentKey()} size={16} />
                    </div>
                    <div>
                      <h3 class="text-xs font-semibold text-foreground">
                        Icon for <span class="text-signal">{targetAgent()}</span>
                      </h3>
                      <p class="text-[11px] text-muted">Choose any abstract geometric symbol from the library.</p>
                    </div>
                  </div>
                  <button
                    type="button"
                    class="focus-ring rounded-lg p-1.5 text-muted transition-colors hover:bg-raised hover:text-foreground"
                    onClick={() => setPickerAgent(null)}
                    aria-label="Close icon picker"
                  >
                    <IconClose size={14} />
                  </button>
                </div>

                <div class="border-b border-line bg-raised/30 px-4 py-2.5">
                  <div class="flex items-center gap-2 rounded-lg border border-line bg-surface px-2.5 py-1 text-xs">
                    <IconSearch size={13} class="text-muted" />
                    <input
                      type="text"
                      placeholder="Search 26 geometric icons…"
                      class="w-full bg-transparent text-xs text-foreground outline-none placeholder:text-muted"
                      value={iconFilter()}
                      onInput={(e) => setIconFilter(e.currentTarget.value)}
                    />
                    <Show when={iconFilter()}>
                      <button
                        type="button"
                        class="text-muted hover:text-foreground"
                        onClick={() => setIconFilter("")}
                      >
                        <IconClose size={12} />
                      </button>
                    </Show>
                  </div>
                </div>

                <div class="flex-1 overflow-y-auto p-4">
                  <div class="grid grid-cols-3 gap-2.5 sm:grid-cols-4 md:grid-cols-6">
                    <For each={filteredIcons()}>
                      {(entry) => {
                        const isSelected = () => currentKey() === entry.id;
                        const EntryIcon = entry.Icon;
                        return (
                          <button
                            type="button"
                            class={`focus-ring flex flex-col items-center justify-center rounded-xl border p-2.5 text-center transition-all ${
                              isSelected()
                                ? "border-signal bg-signal/10 text-signal shadow-xs"
                                : "border-line bg-surface/70 text-muted hover:border-line hover:bg-raised hover:text-foreground"
                            }`}
                            onClick={() => {
                              updateAgentIcon(targetAgent(), entry.id);
                              setPickerAgent(null);
                            }}
                          >
                            <div class="mb-1.5 flex h-8 w-8 items-center justify-center">
                              <EntryIcon size={20} />
                            </div>
                            <span class="line-clamp-1 w-full text-[10px] font-medium leading-tight">
                              {entry.label}
                            </span>
                            <Show when={isSelected()}>
                              <span class="mt-1 inline-flex items-center gap-0.5 text-[9px] font-semibold text-signal">
                                <IconCheck size={10} /> Active
                              </span>
                            </Show>
                          </button>
                        );
                      }}
                    </For>
                  </div>
                  <Show when={!filteredIcons().length}>
                    <p class="py-8 text-center text-xs text-muted">No matching icons found.</p>
                  </Show>
                </div>

                <div class="flex items-center justify-between border-t border-line bg-raised/40 px-4 py-3">
                  <button
                    type="button"
                    class="focus-ring rounded-lg border border-line bg-surface px-3 py-1.5 text-xs text-muted transition-colors hover:bg-raised hover:text-foreground"
                    onClick={() => {
                      updateAgentIcon(targetAgent(), null);
                      setPickerAgent(null);
                    }}
                  >
                    Reset to Default
                  </button>
                  <button
                    type="button"
                    class="focus-ring rounded-lg bg-surface border border-line px-4 py-1.5 text-xs font-medium text-foreground transition-colors hover:bg-raised"
                    onClick={() => setPickerAgent(null)}
                  >
                    Done
                  </button>
                </div>
              </div>
            </div>
          );
        }}
      </Show>
    </Modal>
  );
}
