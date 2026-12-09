import { setAgentStatusRows, setAgentViewDefaults } from "./stores/agentViews";
import { Show, createEffect, createMemo, createSignal, onCleanup, onMount } from "solid-js";

import ActionModals from "./components/ActionModals";
import FleetSidebar from "./components/FleetSidebar";
import ControlCenter from "./components/ControlCenter";
import ExtensionsView from "./components/ExtensionsView";
import UsageView from "./components/UsageView";
import Onboarding from "./components/Onboarding";
import WindowChromeHeader from "./components/WindowChrome";
import RepomindPanel from "./components/RepomindPanel";
import { RepomindStateDot } from "./components/RepomindRow";
import RightPanelHost, {
  RIGHT_PANEL_DEFAULT_WIDTH_PX,
  RIGHT_PANEL_MAX_WIDTH_PX,
  RIGHT_PANEL_MIN_WIDTH_PX,
} from "./components/RightPanelHost";
import { ResizableSplit } from "./components/ResizableSplit";
import TerminalWorkspace from "./components/TerminalWorkspace";
import HomeScreen from "./components/HomeScreen";
import UpdateBanner from "./components/UpdateBanner";
import { startDaemon } from "./ipc/daemonControl";
import ConnectionTrouble from "./components/ConnectionTrouble";
import { daemonDiagnostics, openDaemonLog } from "./ipc/boot";
import { getVersion } from "@tauri-apps/api/app";
import { checkForUpdate, type AvailableUpdate } from "./ipc/updater";
import { createActionsStore } from "./stores/actions";
import {
  initialConnection,
  tauriConnectionSource,
  type ConnectionPhase,
  type ConnectionSource,
} from "./ipc/connection";
import { daemonCall } from "./ipc/rpc";
import { translateError } from "./ipc/errors";
import { plural } from "./plural";
import { chordFor, formatChord, isMac, matchChord, matchSidebarKey } from "./keymap";
import BrandLockup from "./components/BrandLockup";
import { setAgentIconOverrides } from "./components/icons";
import { applyAccent, applyTheme, nextTheme, readTheme, type Theme } from "./theme";
import { createExtensionsStore } from "./stores/extensions";
import { createUsageStore } from "./stores/usage";
import { createEditorStore } from "./stores/editor";
import { createDaemonStats } from "./stores/daemonStats";
import { createFleetStore, type FleetSource } from "./stores/fleet";
import { provideAttentionQueue } from "./stores/home";
import { createNotificationStore } from "./stores/notifications";
import { createRepomindStore } from "./stores/repomind";
import { createMessageStore } from "./stores/messages";
import { createApprovalStore } from "./stores/approvals";
import { createWorkspaceStore } from "./stores/workspace";
import { readOnboardingStep } from "./stores/onboarding";
import { noteConnectionEpoch } from "./stores/connectionEpoch";
import {
  notifyLayoutChanged,
  readOnboardingCompleted,
  readShortcutsHintLaunchCount,
  recordShortcutsHintLaunch,
  saveOnboardingCompleted,
  SHORTCUTS_HINT_MAX_LAUNCHES,
} from "./stores/uiSettings";
import EditorWorkspace from "./components/EditorWorkspace";
import FileFinder from "./components/FileFinder";
import ShortcutsOverlay from "./components/ShortcutsOverlay";
import { IconChevronDown, IconClose, IconExtensions, IconGitBranch, IconLayers, IconMail, IconMeter, IconMultitask, IconSettings, IconShield, IconSparkles } from "./components/icons";

interface AppProps {
  connectionSource?: ConnectionSource;
  fleetSource?: FleetSource;
}

function phaseLabel(phase: ConnectionPhase): string {
  switch (phase) {
    case "starting":
      return "Starting daemon";
    case "connecting":
      return "Connecting";
    case "connected":
      return "Connected";
    case "retrying":
      return "Reconnecting";
    case "stopped":
      return "Daemon stopped";
  }
}

/// What the strip under the title bar is reporting, or null when there is nothing to report.
/// `slow` is the one state the native phase does not carry: the connection is up but the fleet
/// loads keep failing, so the screen is showing an old snapshot.
type DegradedKind = "starting" | "reconnecting" | "stopped" | "slow";

/// How long a toast stays before it leaves on its own. Hovering or focusing it holds it.
const TOAST_MS = 8000;

function clockTime(at: number | null): string | null {
  if (at === null) return null;
  return new Date(at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function formatUptime(totalSeconds?: number): string {
  if (totalSeconds === undefined) return "--";
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  return hours > 0 ? `${hours}h ${minutes.toString().padStart(2, "0")}m` : `${minutes}m`;
}

const REPOMIND_OPEN_STORAGE_KEY = "repomon.repomind_open";

function readRepomindOpen(): boolean {
  try {
    const raw = localStorage.getItem(REPOMIND_OPEN_STORAGE_KEY);
    return raw !== null ? raw === "true" : false;
  } catch {
    return false;
  }
}

function persistRepomindOpen(open: boolean) {
  try {
    localStorage.setItem(REPOMIND_OPEN_STORAGE_KEY, String(open));
  } catch {}
}

function App(props: AppProps) {
  const [theme, setTheme] = createSignal(readTheme());
  const [connection, setConnection] = createSignal(initialConnection);
  const [repomindOpen, setRepomindOpen] = createSignal(readRepomindOpen());
  const [repomindFull, setRepomindFull] = createSignal(false);
  // Share the right-rail tab request across panel shortcuts because the host accepts a single
  // request slot.
  const [rightPanelTab, setRightPanelTab] = createSignal("repomind");
  const [panelTabRequest, setPanelTabRequest] = createSignal<{ id: string; token: number } | null>(null);
  let panelTabRequestToken = 0;
  const [onboardingOpen, setOnboardingOpen] = createSignal(false);
  const [extensionsOpen, setExtensionsOpen] = createSignal(false);
  // The Usage view takes the whole bay: a timeline, five breakdowns and a sessions table do not
  // fit the right rail, and reading them is its own task rather than something done beside a lane.
  const [usageOpen, setUsageOpen] = createSignal(false);
  const [update, setUpdate] = createSignal<AvailableUpdate | null>(null);
  const [appVersion, setAppVersion] = createSignal("");
  // "App 0.10.1 · daemon 0.10.1", with each half present only when it is known.
  const versionLine = () =>
    [appVersion() ? `App ${appVersion()}` : "", connection().daemon?.version ? `daemon ${connection().daemon?.version}` : ""]
      .filter(Boolean)
      .join(" · ");
  // Footer discoverability hint for the shortcuts guide, shown for a launch count decided once at
  // mount (see onMount below) rather than recomputed on every render, so it cannot flip mid-session.
  const [showShortcutsHint, setShowShortcutsHint] = createSignal(false);

  const [sustainedDisconnect, setSustainedDisconnect] = createSignal(false);
  const source = props.connectionSource ?? tauriConnectionSource;
  const fleet = createFleetStore(props.fleetSource);
  const workspace = createWorkspaceStore(fleet);
  const isEditorActive = () =>
    workspace.editorWorkspace() || (repomindOpen() && rightPanelTab() === "editor");
  // The store defers a lane's first directory listing until an Editor is on screen. The full
  // screen Repomind view covers the rail, so its Editor tab is not visible then.
  const daemonStats = createDaemonStats({ connection, fetchCurrent: () => source.current() });
  const editor = createEditorStore(fleet, {
    visible: () => workspace.editorWorkspace() || (isEditorActive() && !repomindFull()),
  });
  const actions = createActionsStore(fleet, workspace);
  // Chat panes are not handed the fleet. Provided here, not from Home, so the "next lane that
  // needs you" offer works even when the app opens straight into a lane and Home never mounts.
  provideAttentionQueue(fleet);
  const ext = createExtensionsStore();
  const usage = createUsageStore();
  const repomind = createRepomindStore();
  const notifications = createNotificationStore((laneId) => fleet.setSelectedLaneId(laneId));
  const messages = createMessageStore((laneId, slot, sourceWindow) => {
    fleet.setSelectedLaneId(laneId);
    const lane = fleet.lanes().find((item) => item.id === laneId);
    const window = sourceWindow ?? lane?.agent_sessions[(slot ?? 1) - 1]?.tmux_window;
    if (window) fleet.setFocusedWindow(window);
  });
  // Actions repomind asked for that wait on a person. Kept live app-wide so the toolbar count
  // shows from any view, since the daemon does not send its own notification while this app is
  // watching.
  const approvals = createApprovalStore();
  let approvalsStarted = false;
  let stopListening: (() => void) | undefined;
  let fleetStarted = false;
  let notificationsStarted = false;
  let messagesStarted = false;
  let repomindStarted = false;
  let searchInput: HTMLInputElement | undefined;
  let active = true;

  createEffect(() => {
    applyTheme(theme());
  });

  createEffect(() => {
    if (connection().phase === "connected" && fleet.synced()) {
      const repos = fleet.repos();
      const completed = readOnboardingCompleted();
      // A fresh install has no repos; a wizard abandoned midway has a stored resume step, and
      // usually a repo too, since adding one is step 3. Both cases reopen it.
      if (!completed && (repos.length === 0 || readOnboardingStep() !== null)) {
        setOnboardingOpen(true);
      }
    }
  });

  createEffect(() => {
    if (connection().phase === "connected" && !fleetStarted) {
      fleetStarted = true;
      fleet.start();
      // `?home=1` is read only by the qa/ screenshot harness (vite.screenshot.config.ts), to
      // land on the home screen instead of the auto-selected first lane; an ordinary launch
      // never carries it.
      if (new URLSearchParams(location.search).get("home") === "1") fleet.selectHome();
      void daemonCall("config.get")
        .then((config) => {
          if (config.theme && typeof config.theme === "string") {
            setTheme(config.theme as Theme);
            applyTheme(config.theme as Theme);
          }
          applyAccent(config.accent);
          setAgentViewDefaults(config.agent_views ?? {});
          setAgentStatusRows(config.agent_status_rows ?? {});
          if (config.agent_icons) setAgentIconOverrides(config.agent_icons);
        })
        .catch(() => undefined);
    } else if (connection().phase !== "connected" && fleetStarted) {
      fleetStarted = false;
      fleet.stop();
    }
  });

  // The native client re-established its daemon connection. Its subscriptions were replayed
  // blind and anything announced in the gap was missed, so ask again instead of waiting for a
  // poll. `epoch` is optional: an older native shell does not send it.
  createEffect(() => {
    const epoch = (connection() as { epoch?: unknown }).epoch;
    if (!noteConnectionEpoch(epoch)) return;
    void fleet.resync();
    void repomind.refresh();
    void messages.refresh().catch(() => undefined);
  });

  createEffect(() => {
    if (connection().phase === "connected" && !repomindStarted) {
      repomindStarted = true;
      repomind.start();
    } else if (connection().phase !== "connected" && repomindStarted) {
      repomindStarted = false;
      repomind.stop();
    }
  });

  // The status store refreshes itself the moment an agent in the controller lane changes state,
  // which is when its counts actually move; this keeps it told which windows those are.
  createEffect(() => {
    repomind.setControllerWindows(
      fleet
        .controllerLanes()
        .flatMap((lane) => lane.agent_sessions)
        .flatMap((session) => (session.tmux_window ? [session.tmux_window] : [])),
    );
  });

  createEffect(() => {
    if (connection().phase === "connected" && !messagesStarted) {
      messagesStarted = true;
      void messages.start();
    } else if (connection().phase !== "connected" && messagesStarted) {
      messagesStarted = false;
      messages.stop();
    }
  });

  createEffect(() => {
    if (connection().phase === "connected" && !approvalsStarted) {
      approvalsStarted = true;
      void approvals.start();
    } else if (connection().phase !== "connected" && approvalsStarted) {
      approvalsStarted = false;
      approvals.stop();
    }
  });

  createEffect(() => {
    if (connection().phase === "connected" && !notificationsStarted) {
      notificationsStarted = true;
      void notifications.start();
    } else if (connection().phase !== "connected" && notificationsStarted) {
      notificationsStarted = false;
      notifications.stop();
    }
  });

  createEffect(() => {
    const available = update();
    if (connection().phase === "connected" && available) {
      void notifications.notifyUpdateReady(available.version);
    }
  });

  // Switching lanes should surface that lane's agent session, not leave Extensions or Usage
  // covering it. Leaving for Home also clears the center Editor overlay so Home is visible.
  createEffect(() => {
    fleet.selectedLaneId();
    setExtensionsOpen(false);
    setUsageOpen(false);
    if (fleet.homeSelected()) workspace.setEditorWorkspace(false);
  });

  createEffect(() => {
    // Notify terminal panes whenever sibling panels or fullscreens change dimensions
    extensionsOpen();
    usageOpen();
    workspace.editorWorkspace();
    repomindOpen();
    repomindFull();
    notifyLayoutChanged();
  });

  createEffect(() => {
    if (!workspace.multitasking()) return;
    setExtensionsOpen(false);
    setUsageOpen(false);
    workspace.setEditorWorkspace(false);
    setRepomindOpen(false);
    setRepomindFull(false);
    persistRepomindOpen(false);
  });

  // Shared open/switch/toggle-close behavior for the mail, git, editor, and supervision right-rail
  // tabs, used by both their numbered panel chords (see keymap.ts) and their header icon-button
  // counterparts (item 4) so the entry points can never drift apart.
  const openPanelTab = (id: "repomind" | "git" | "editor" | "mail" | "supervision") => {
    // The right rail and fleet-wide grid use mutually exclusive mission-grid column models.
    // Entering multitasking already closes the rail above; make opening a rail tab symmetric.
    workspace.setMultitasking(false);
    workspace.setEditorWorkspace(false);
    if (!repomindOpen()) {
      // Closed → open already on the requested tab. RightPanelHost consults `requestTab.id` on its
      // very first render, so bumping this in the same tick as opening is enough - no need to wait
      // for the panel to mount before it takes effect.
      setPanelTabRequest({ id, token: ++panelTabRequestToken });
      setRepomindOpen(true);
      persistRepomindOpen(true);
    } else if (rightPanelTab() === id) {
      // Already open and already on this tab: mirrors the repomind toggle's own feel - activating
      // "the panel I'm looking at" closes it.
      setRepomindOpen(false);
      persistRepomindOpen(false);
    } else {
      // Open on some other tab: switch to the requested one without closing.
      setPanelTabRequest({ id, token: ++panelTabRequestToken });
    }
  };

  // Multitasking spans the whole fleet rather than one lane, so it keeps its own view regardless
  // of selection; the home screen only replaces the single-lane view.
  const homeShown = () => !workspace.multitasking() && fleet.selectedLaneId() === null;
  const bayOverlayOpen = () => extensionsOpen() || usageOpen() || workspace.editorWorkspace();

  const closeBayOverlays = () => {
    setExtensionsOpen(false);
    setUsageOpen(false);
    workspace.setEditorWorkspace(false);
  };

  const openHome = () => {
    workspace.setMultitasking(false);
    closeBayOverlays();
    setRepomindFull(false);
    fleet.selectHome();
  };

  const toggleUsage = () => {
    const next = !usageOpen();
    if (next) {
      workspace.setMultitasking(false);
      setExtensionsOpen(false);
      workspace.setEditorWorkspace(false);
    }
    setUsageOpen(next);
  };

  const toggleExtensions = () => {
    const next = !extensionsOpen();
    if (next) {
      workspace.setMultitasking(false);
      setUsageOpen(false);
      workspace.setEditorWorkspace(false);
    }
    setExtensionsOpen(next);
  };

  const toggleEditor = () => {
    if (workspace.editorWorkspace()) {
      workspace.setEditorWorkspace(false);
    } else if (repomindOpen() && rightPanelTab() === "editor") {
      setRepomindOpen(false);
      persistRepomindOpen(false);
    } else {
      workspace.setMultitasking(false);
      setExtensionsOpen(false);
      setUsageOpen(false);
      setRepomindOpen(false);
      persistRepomindOpen(false);
      workspace.setEditorWorkspace(true);
    }
  };

  /// Run one of the header's panel commands by binding id, or report that this id is not one.
  /// The global chord handler and the command palette both go through here, so a command can
  /// never do one thing from the keyboard and another from the palette.
  const runPanelCommand = (id: string): boolean => {
    switch (id) {
      case "panel.control": actions.toggleControl(); return true;
      case "panel.settings": actions.openSettings(); return true;
      case "panel.multitasking": workspace.toggleMultitasking(); return true;
      case "panel.extensions":
        toggleExtensions();
        return true;
      case "panel.usage":
        toggleUsage();
        return true;
      case "panel.git": openPanelTab("git"); return true;
      case "panel.editor": openPanelTab("editor"); return true;
      case "panel.mail": openPanelTab("mail"); return true;
      case "panel.supervision": openPanelTab("supervision"); return true;
      case "panel.repomind": openPanelTab("repomind"); return true;
      default: return false;
    }
  };

  const onShortcut = (event: KeyboardEvent) => {
    if (event.defaultPrevented) return;
    const binding = matchChord(event);
    if (!binding) return;

    if (actions.settingsOpen() || actions.spawnLane() || actions.newLaneOpen()
      || actions.renameTarget() || actions.confirmOptions()) return;

    const lane = fleet.selectedLane();
    if (binding.when && !lane) return;
    const active = workspace.activeWindow();
    const agent = lane?.agent_sessions.find((session) => session.tmux_window === active)
      ?? lane?.agent_sessions.find((session) => session.tmux_window)
      ?? null;
    if (binding.when === "agent" && !agent) return;

    event.preventDefault();
    if (runPanelCommand(binding.id)) return;
    switch (binding.id) {
      case "finder.open":
        if (lane) editor.openFinder();
        break;
      case "search.project":
        if (lane) {
          if (!workspace.editorWorkspace() && (!repomindOpen() || rightPanelTab() !== "editor")) {
            openPanelTab("editor");
          }
        }
        break;
      case "editor.markdownPreview":
        if (lane) editor.toggleMarkdownPreview();
        break;
      case "panel.repomindFull":
        workspace.setMultitasking(false);
        if (!repomindFull()) {
          setRepomindOpen(true);
          persistRepomindOpen(true);
        }
        setRepomindFull((full) => !full);
        break;
      case "panel.theme": cycleTheme(); break;
      case "layout.focused": workspace.chooseLayout("focused"); break;
      case "layout.split": workspace.chooseLayout("split"); break;
      case "layout.grid": workspace.chooseLayout("grid"); break;
      case "fleet.home": openHome(); break;
      case "fleet.filter": searchInput?.focus(); break;
      case "fleet.urgent": fleet.setUrgentOnly(!fleet.urgentOnly()); break;
      case "fleet.refresh": void fleet.refresh(); break;
      case "fleet.newLane": actions.newLane(); break;
      case "fleet.addRepo": void actions.addRepo(); break;
      case "fleet.jumpUrgent": fleet.moveSelection(1, true); break;
      case "fleet.hideRepo": if (lane) void actions.setRepoHidden(lane.repo, true); break;
      case "fleet.repoNotes": if (lane) actions.openRepoNotes(lane.repo); break;
      case "lane.spawn": if (lane) actions.spawn(lane); break;
      case "lane.toggleView": workspace.toggleView(actions.reportError); break;
      case "lane.terminal": void workspace.openShell(actions.reportError); break;
      case "lane.pin": if (lane) void actions.pinLane(lane); break;
      case "lane.delete": if (lane) actions.deleteLane(lane); break;
      case "lane.merge": if (lane) actions.mergeLane(lane); break;
      case "lane.stop": if (lane) actions.stopAgent(lane, agent); break;
      case "agents.prev": workspace.cycleTab(-1, workspace.laneTargets()); break;
      case "agents.next": workspace.cycleTab(1, workspace.laneTargets()); break;
      case "help.open": actions.openShortcutsGuide(); break;
      default:
        console.warn(`No handler for keyboard binding: ${binding.id}`);
        break;
    }
  };

  // Guard bare-question-mark help separately so it cannot steal text input or bypass an active
  // modal.
  const onBareHelpKey = (event: KeyboardEvent) => {
    if (event.defaultPrevented || event.key !== "?" || event.metaKey || event.ctrlKey || event.altKey) return;
    const target = event.target;
    if (
      target instanceof HTMLInputElement
      || target instanceof HTMLTextAreaElement
      || target instanceof HTMLSelectElement
      || (target instanceof HTMLElement && target.isContentEditable)
    ) {
      return;
    }
    if (actions.settingsOpen() || actions.spawnLane() || actions.newLaneOpen()
      || actions.renameTarget() || actions.confirmOptions()) return;
    event.preventDefault();
    actions.openShortcutsGuide();
  };

  onMount(() => {
    window.addEventListener("keydown", onShortcut);
    window.addEventListener("keydown", onBareHelpKey);
    setShowShortcutsHint(readShortcutsHintLaunchCount() < SHORTCUTS_HINT_MAX_LAUNCHES);
    recordShortcutsHintLaunch();
    void getVersion().then(setAppVersion).catch(() => undefined);

    void checkForUpdate()
      .then((available) => {
        if (active && available) {
          setUpdate(available);
        }
      })
      .catch(() => undefined);

    void source
      .subscribe(setConnection)
      .then((stop) => {
        if (active) stopListening = stop;
        else stop();
      })
      .catch(() => undefined);

    void source
      .current()
      .then((snapshot) => {
        if (active) setConnection(snapshot);
      })
      .catch((error: unknown) => {
        if (!active) return;
        setConnection({
          phase: "retrying",
          endpoint: initialConnection.endpoint,
          message: error instanceof Error ? error.message : String(error),
          hint: null,
          log_path: null,
          daemon: null,
        });
      });
  });

  onCleanup(() => {
    active = false;
    window.removeEventListener("keydown", onShortcut);
    window.removeEventListener("keydown", onBareHelpKey);
    stopListening?.();
    fleet.stop();
    notifications.stop();
    messages.stop();
    approvals.stop();
    repomind.stop();
  });

  const cycleTheme = () => {
    const value = nextTheme(theme());
    setTheme(value);
    applyTheme(value);
    void daemonCall("config.set", { theme: value }).catch(() => undefined);
  };

  createEffect(() => {
    if (!repomindFull()) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      setRepomindFull(false);
    };
    window.addEventListener("keydown", onKey);
    onCleanup(() => window.removeEventListener("keydown", onKey));
  });

  // A start or a first connect that takes under five seconds is not worth a line of its own; hide
  // it immediately on reconnect.
  createEffect(() => {
    const phase = connection().phase;
    if (phase === "connected") {
      setSustainedDisconnect(false);
      return;
    }
    const timer = setTimeout(() => setSustainedDisconnect(true), 5000);
    onCleanup(() => clearTimeout(timer));
  });

  // The one place a degraded daemon is reported. `retrying` and `stopped` show at once: the
  // native supervisor only reaches them after several failed probes, so they are never a blip,
  // and they carry the recovery actions. Two failed fleet loads in a row on a live connection
  // count as slow, because by then the screen is an old snapshot; before the first snapshot
  // there is nothing on screen at all, so one failure is enough to say why.
  const degraded = createMemo<DegradedKind | null>(() => {
    const phase = connection().phase;
    if (phase === "stopped") return "stopped";
    if (phase === "retrying") return "reconnecting";
    if (phase !== "connected") return sustainedDisconnect() ? (phase === "starting" ? "starting" : "reconnecting") : null;
    return fleet.loadFailures() >= (fleet.synced() ? 2 : 1) ? "slow" : null;
  });
  const asOf = createMemo(() => clockTime(fleet.lastSyncedAt()));
  // Say so once when the daemon comes back, then get out of the way.
  const [recovered, setRecovered] = createSignal(false);
  let wasDegraded = false;
  createEffect(() => {
    const now = degraded() !== null;
    if (wasDegraded && !now) {
      setRecovered(true);
      const timer = setTimeout(() => setRecovered(false), 2000);
      onCleanup(() => clearTimeout(timer));
    } else if (now) {
      setRecovered(false);
    }
    wasDegraded = now;
  });
  const stripTitle = (kind: DegradedKind): string => {
    switch (kind) {
      case "starting":
        return "Starting the daemon…";
      case "reconnecting":
        return "Reconnecting to the daemon.";
      case "stopped":
        return "The daemon is stopped.";
      case "slow":
        return "The daemon is slow to answer.";
    }
  };
  const stripDetail = (kind: DegradedKind): string => {
    const time = asOf();
    const shown = time ? `Showing the fleet as of ${time}.` : "";
    if (kind === "starting") return "This can take a few seconds on a busy machine.";
    if (kind === "slow") return shown || "Waiting for the first fleet snapshot.";
    return [shown, "Agents keep running in tmux."].filter(Boolean).join(" ");
  };

  // One source of truth for sidebar header and footer repo/lane counts. When hidden repos or
  // controller lanes make the visible sidebar subset smaller than the daemon's tracked total,
  // both surfaces show matching visible/total counts and the same tooltip breakdown.
  const fleetSummary = createMemo(() => {
    const visibleRepos = fleet.visibleRepos().length;
    const visibleLanes = fleet.fleetLanes().length;
    const hiddenRepos = fleet.hiddenRepos().length;
    const daemonRepos = daemonStats.status()?.repos ?? 0;
    const totalRepos = fleet.synced()
      ? Math.max(fleet.repos().length, daemonRepos)
      : daemonRepos;
    const totalLanes = fleet.lanes().length;
    const hiddenLanes = Math.max(0, totalLanes - fleet.unhiddenLanes().length);
    const controllerLanes = fleet.controllerLanes().length;
    const hasDifference = visibleRepos !== totalRepos || visibleLanes !== totalLanes;

    const repoCountLabel = visibleRepos === totalRepos
      ? plural(totalRepos, "repo")
      : `${visibleRepos}/${totalRepos} ${totalRepos === 1 ? "repo" : "repos"}`;
    const laneCountLabel = visibleLanes === totalLanes
      ? plural(totalLanes, "lane")
      : `${visibleLanes}/${totalLanes} ${totalLanes === 1 ? "lane" : "lanes"}`;
    const label = `${repoCountLabel} · ${laneCountLabel}`;

    const breakdown: string[] = [
      `Sidebar: ${plural(visibleRepos, "visible repo")} · ${plural(visibleLanes, "lane")}`,
    ];
    if (hiddenRepos > 0) {
      breakdown.push(
        `Hidden: ${plural(hiddenRepos, "repo")}${hiddenLanes > 0 ? ` (${plural(hiddenLanes, "lane")})` : ""}`,
      );
    }
    if (controllerLanes > 0) {
      breakdown.push(`Repomind: ${plural(controllerLanes, "controller lane")}`);
    }
    if (hasDifference) {
      breakdown.push(`Daemon total: ${plural(totalRepos, "repo")} · ${plural(totalLanes, "lane")}`);
    }

    return {
      visibleRepos,
      visibleLanes,
      hiddenRepos,
      totalRepos,
      totalLanes,
      label,
      title: breakdown.join("\n"),
    };
  });

  // Toasts: a failed action, and the one-line notice for a lane that stopped being reported.
  // Fleet load failures are not toasts; the strip above owns them, so a struggling daemon does
  // not raise a new alert on every poll.
  const actionError = createMemo(() => {
    const message = actions.error();
    return message ? translateError(message) : null;
  });
  const [toastHeld, setToastHeld] = createSignal(false);
  createEffect(() => {
    if (!actions.error() || toastHeld()) return;
    const timer = setTimeout(() => actions.dismissError(), TOAST_MS);
    onCleanup(() => clearTimeout(timer));
  });
  createEffect(() => {
    if (!fleet.laneNotice() || toastHeld()) return;
    const timer = setTimeout(() => fleet.dismissLaneNotice(), TOAST_MS);
    onCleanup(() => clearTimeout(timer));
  });

  // The bare-key match itself lives in keymap.ts's matchSidebarKey, described there as "sidebar"
  // scope bindings, so the shortcuts guide and this dispatch can never disagree about what "j"
  // does here.
  const navigateFleet = (event: KeyboardEvent) => {
    const target = event.target;
    if (
      target instanceof HTMLInputElement
      || target instanceof HTMLTextAreaElement
      || target instanceof HTMLSelectElement
      || (target instanceof HTMLElement && target.isContentEditable)
    ) {
      if (event.key === "Escape") event.currentTarget instanceof HTMLElement && event.currentTarget.focus();
      return;
    }
    const action = matchSidebarKey(event);
    if (!action) return;
    event.preventDefault();
    switch (action) {
      case "sidebar.filter": searchInput?.focus(); break;
      case "sidebar.next": fleet.moveSelection(1); break;
      case "sidebar.prev": fleet.moveSelection(-1); break;
      case "sidebar.jumpUrgent": fleet.moveSelection(1, true); break;
    }
  };

  // The footer row is sized by its content rather than fixed at 2rem: while the daemon is
  // unreachable the connection rail grows a second line of recovery actions, and a fixed row
  // clipped them at the bottom of the window.
  return (
    <div class="grid h-screen min-h-[36rem] grid-rows-[35px_auto_minmax(0,1fr)_auto] overflow-hidden bg-background text-foreground">
      <WindowChromeHeader>
        <BrandLockup
          heading
          markOnly={isMac()}
          onActivate={() => actions.openSettingsTab("general")}
          activateLabel="About Repomon"
        />

        {/* Nine destinations in chord order (mod+1 to mod+9), so position doubles as the
            shortcut. One hairline sets Settings apart; the open ones carry a filled pill, at a
            constant weight so opening a panel never nudges its neighbours. */}
        <div class="header-toolbar flex min-w-0 items-center gap-0.5" role="group" aria-label="Panels">
          <button
            type="button"
            class={`focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors ${
              repomindOpen() && rightPanelTab() === "git"
                ? "bg-raised text-signal"
                : "text-muted hover:text-foreground"
            }`}
            onClick={() => openPanelTab("git")}
            aria-pressed={repomindOpen() && rightPanelTab() === "git"}
            aria-label="Git"
            title={`Git (${chordFor("panel.git")})`}
          >
            <IconGitBranch size={13} />
            <span class="toolbar-label">Git</span>
          </button>
          <div class="flex items-center">
            <button
              type="button"
              class={`focus-ring flex h-7 items-center gap-1.5 rounded-l-md px-2 text-xs font-medium transition-colors ${
                isEditorActive()
                  ? "bg-raised text-signal"
                  : "text-muted hover:text-foreground"
              }`}
              onClick={toggleEditor}
              aria-pressed={isEditorActive()}
              aria-label="Editor"
              title="Editor workspace (center mode)"
            >
              <IconLayers size={13} />
              <span class="toolbar-label">Editor</span>
            </button>
            <button
              type="button"
              class={`focus-ring flex h-7 items-center rounded-r-md px-1 text-xs transition-colors ${
                repomindOpen() && rightPanelTab() === "editor"
                  ? "bg-raised text-signal"
                  : "text-muted hover:text-foreground"
              }`}
              onClick={(e) => {
                e.stopPropagation();
                openPanelTab("editor");
              }}
              aria-pressed={repomindOpen() && rightPanelTab() === "editor"}
              title={`Toggle compact editor in side rail (${chordFor("panel.editor")})`}
            >
              <IconChevronDown size={10} />
            </button>
          </div>
          <button
            type="button"
            class={`focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors ${
              usageOpen() ? "bg-raised text-signal" : "text-muted hover:text-foreground"
            }`}
            onClick={toggleUsage}
            aria-pressed={usageOpen()}
            aria-label="Usage"
            title={`Usage (${chordFor("panel.usage")})`}
          >
            <IconMeter size={13} />
            <span class="toolbar-label">Usage</span>
          </button>
          <ControlCenter
            fleet={fleet}
            notifications={notifications}
            messages={messages}
            actions={actions}
            onPanelCommand={runPanelCommand}
          />
          <button
            type="button"
            class={`focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors ${
              workspace.multitasking()
                ? "bg-raised text-signal"
                : "text-muted hover:text-foreground"
            }`}
            onClick={workspace.toggleMultitasking}
            aria-pressed={workspace.multitasking()}
            aria-label="Multitasking"
            title={`Multitasking (${chordFor("panel.multitasking")})`}
          >
            <IconMultitask size={13} />
            <span class="toolbar-label">Multitasking</span>
          </button>
          <button
            type="button"
            class={`focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors ${
              extensionsOpen()
                ? "bg-raised text-signal"
                : "text-muted hover:text-foreground"
            }`}
            onClick={toggleExtensions}
            aria-pressed={extensionsOpen()}
            aria-label="Extensions"
            title={`Extensions (${chordFor("panel.extensions")})`}
          >
            <IconExtensions size={13} />
            <span class="toolbar-label">Extensions</span>
          </button>
          <button
            type="button"
            class={`focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors ${
              repomindOpen() && rightPanelTab() === "supervision"
                ? "bg-raised text-signal"
                : "text-muted hover:text-foreground"
            }`}
            onClick={() => openPanelTab("supervision")}
            aria-pressed={repomindOpen() && rightPanelTab() === "supervision"}
            aria-label="Supervision"
            title={`Supervision (${chordFor("panel.supervision")})`}
          >
            <IconShield size={13} />
            <span class="toolbar-label">Supervision</span>
          </button>
          <Show when={approvals.count() > 0}>
            <button
              type="button"
              class="focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium text-attention transition-colors hover:text-foreground"
              onClick={openHome}
              aria-label={`${approvals.count()} waiting for your approval`}
              title="repomind is waiting for your approval. Open Home to approve or reject."
            >
              <IconShield size={13} />
              <span class="toolbar-label">Approve</span>
              <span class="rounded-full bg-attention/15 px-1 font-mono text-[9px] text-attention">{approvals.count()}</span>
            </button>
          </Show>
          <button
            type="button"
            class={`focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors ${
              repomindOpen() && rightPanelTab() === "mail"
                ? "bg-raised text-signal"
                : "text-muted hover:text-foreground"
            }`}
            onClick={() => openPanelTab("mail")}
            aria-pressed={repomindOpen() && rightPanelTab() === "mail"}
            aria-label="Repomail"
            title={`Repomail (${chordFor("panel.mail")})`}
          >
            <IconMail size={13} />
            <span class="toolbar-label">Repomail</span>
            <Show when={messages.unread() > 0}>
              <span class="rounded-full bg-signal/15 px-1 font-mono text-[9px] text-signal">{messages.unread()}</span>
            </Show>
          </button>
          <button
            type="button"
            class={`focus-ring flex h-7 items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors ${
              repomindOpen() && rightPanelTab() === "repomind"
                ? "bg-raised text-signal"
                : "text-muted hover:text-foreground"
            }`}
            onClick={() => openPanelTab("repomind")}
            aria-pressed={repomindOpen() && rightPanelTab() === "repomind"}
            aria-label="Repomind"
            title={`Repomind (${chordFor("panel.repomind")})`}
          >
            <IconSparkles size={13} />
            <span class="toolbar-label">Repomind</span>
            <RepomindStateDot controller={fleet.controller()} />
          </button>
          <span class="toolbar-divider mx-1 h-3.5 w-px bg-line/60" aria-hidden="true" />
          <button
            type="button"
            class="focus-ring flex size-7 items-center justify-center text-muted transition-colors hover:text-foreground"
            onClick={() => actions.openSettings()}
            aria-label="Settings"
            title={`Settings (${chordFor("panel.settings")})`}
          >
            <IconSettings size={14} />
          </button>
        </div>
      </WindowChromeHeader>

      {/* A row of the layout, never an overlay: it pushes the workspace down by its own height
          and covers nothing. The wrapper is always present so the grid keeps its four rows. */}
      <div class="connection-strip-row min-w-0">
        <Show when={degraded()} fallback={
          <Show when={recovered()}>
            <div role="status" class="connection-strip is-recovered">
              <span class="connection-strip__lead">
                <span class="status-light is-connected" aria-hidden="true" />
                <span class="connection-strip__title">Reconnected.</span>
              </span>
            </div>
          </Show>
        }>
          {(kind) => (
            <div
              role={kind() === "stopped" ? "alert" : "status"}
              aria-live={kind() === "stopped" ? "assertive" : "polite"}
              class={`connection-strip is-${kind()}`}
              data-testid="connection-strip"
            >
              <div class="connection-strip__main">
                <span class="connection-strip__lead">
                  <span class={`status-light is-${kind() === "stopped" ? "stopped" : "retrying"}`} aria-hidden="true" />
                  <span class="connection-strip__title">{stripTitle(kind())}</span>
                  <span class="connection-strip__detail">{stripDetail(kind())}</span>
                </span>
                <button
                  type="button"
                  class="connection-strip__action focus-ring"
                  onClick={() => actions.openSettingsTab("system")}
                  title="Open System Health and daemon diagnostics"
                >
                  System health
                </button>
              </div>
              {/* The daemon's own words for a failed load, kept in view so a load that never
                  succeeds is not a silent one. */}
              <Show when={kind() === "slow" && fleet.error()}>
                {(cause) => (
                  <div class="connection-strip__trouble">
                    <span class="connection-strip__message" title={cause()}>{cause()}</span>
                  </div>
                )}
              </Show>
              <Show when={connection().phase === "retrying" || connection().phase === "stopped"}>
                <div class="connection-strip__trouble">
                  <Show when={connection().message}>
                    {(msg) => <span class="connection-strip__message" title={msg()}>{msg()}</span>}
                  </Show>
                  <ConnectionTrouble
                    snapshot={connection()}
                    onShowLog={openDaemonLog}
                    collectDiagnostics={daemonDiagnostics}
                    onStart={startDaemon}
                  />
                </div>
              </Show>
            </div>
          )}
        </Show>
      </div>

      <div
        class={`mission-grid ${repomindOpen() ? "is-repomind-open" : ""} ${workspace.multitasking() ? "is-multitasking" : ""}`}
        data-connection={degraded() ? "stale" : undefined}
      >
        <Show when={!workspace.multitasking()}>
          <nav
          aria-label="Fleet"
          class="flex min-h-0 flex-col border-r border-line bg-surface outline-none"
          tabIndex={0}
          onKeyDown={navigateFleet}
        >
          <div class="panel-header">
            <span class="section-label">Fleet</span>
            <span
              class="min-w-0 truncate font-mono text-[10px] text-muted"
              title={fleet.synced() ? fleetSummary().title : undefined}
            >
              {/* No counts before the first snapshot: "0 repos" would be a guess, not a fact. */}
              {!fleet.synced()
                ? ""
                : degraded() && asOf()
                  ? `${plural(fleetSummary().visibleLanes, "lane")} · as of ${asOf()}`
                  : fleetSummary().label}
            </span>
          </div>
          <FleetSidebar
            fleet={fleet}
            actions={actions}
            workspace={workspace}
            repomind={repomind}
            searchRef={(element) => { searchInput = element; }}
            onOpenRepomindPanel={() => openPanelTab("repomind")}
            onOpenEditor={() => {
              workspace.setMultitasking(false);
              setExtensionsOpen(false);
              setUsageOpen(false);
              setRepomindOpen(false);
              persistRepomindOpen(false);
              workspace.setEditorWorkspace(true);
            }}
            onOpenExtensions={(repoId) => {
              workspace.setMultitasking(false);
              setUsageOpen(false);
              workspace.setEditorWorkspace(false);
              ext.setScope({ scope: "repo", repo_id: repoId });
              setExtensionsOpen(true);
            }}
          />
          </nav>
        </Show>

        <main aria-label="Terminal bay" class="terminal-bay relative min-h-0 overflow-hidden bg-background">
          {/* The workspace stays mounted under every other view of the bay, the home screen
              included. Unmounting it disposed every warm pane: scrollback, composer drafts and
              terminal watches, all of which had to be rebuilt on the way back. */}
          <div
            class={`absolute inset-0 ${bayOverlayOpen() || homeShown() ? "warm-terminal-hidden" : ""}`}
            aria-hidden={bayOverlayOpen() || homeShown() ? "true" : undefined}
            inert={bayOverlayOpen() || homeShown()}
          >
            <TerminalWorkspace
              fleet={fleet}
              actions={actions}
              workspace={workspace}
              editor={editor}
              onEnsureEditorOpen={() => {
                if (!isEditorActive()) {
                  workspace.setMultitasking(false);
                  setExtensionsOpen(false);
                  setUsageOpen(false);
                  setRepomindOpen(false);
                  persistRepomindOpen(false);
                  workspace.setEditorWorkspace(true);
                }
              }}
            />
          </div>
          <Show when={homeShown()}>
            <div
              class={`absolute inset-0 bg-background ${bayOverlayOpen() ? "warm-terminal-hidden" : ""}`}
              aria-hidden={bayOverlayOpen() ? "true" : undefined}
              inert={bayOverlayOpen()}
            >
              <HomeScreen fleet={fleet} actions={actions} approvals={approvals} onReplayOnboarding={() => setOnboardingOpen(true)} />
            </div>
          </Show>
          <Show when={extensionsOpen()}>
            <div class="absolute inset-0 z-10 bg-background">
              <ExtensionsView store={ext} fleet={fleet} />
            </div>
          </Show>
          <Show when={usageOpen()}>
            <div class="absolute inset-0 z-10 bg-background">
              <UsageView
                store={usage}
                fleet={fleet}
                onOpenLane={(laneId) => {
                  fleet.setSelectedLaneId(laneId);
                  setUsageOpen(false);
                }}
                onOpenSettings={(model) => actions.openSettingsTab("usage", undefined, model)}
              />
            </div>
          </Show>
          <Show when={workspace.editorWorkspace()}>
            <div class="absolute inset-0 z-10 bg-background">
              <EditorWorkspace
                fleet={fleet}
                editor={editor}
                actions={actions}
                onOpenFinder={() => editor.openFinder()}
              />
            </div>
          </Show>
        </main>

        <aside
          aria-label="Repomind"
          class="repomind-panel min-h-0 bg-surface"
        >
          <Show when={repomindOpen() && !repomindFull()}>
            <div class="flex h-full min-h-0 flex-row">
              <ResizableSplit
                storageKey="repomon:right-panel-width"
                defaultWidth={RIGHT_PANEL_DEFAULT_WIDTH_PX}
                minWidth={RIGHT_PANEL_MIN_WIDTH_PX}
                maxWidth={RIGHT_PANEL_MAX_WIDTH_PX}
                panelSide="after"
                cssVar="--right-panel-width"
                label="Resize right panel"
              />
              {/* min-w-0 lets nested editors scroll horizontally instead of widening the flex item beyond the
 * clipped rail. */}
              <div class="flex min-h-0 min-w-0 flex-1 flex-col border-l border-line">
                <RightPanelHost
                  onToggleFullscreen={() => setRepomindFull(true)}
                  fleet={fleet}
                  actions={actions}
                  messages={messages}
                  editor={editor}
                  workspace={workspace}
                  onEnsureEditorOpen={() => {
                    workspace.setMultitasking(false);
                    setExtensionsOpen(false);
                    setUsageOpen(false);
                    workspace.setEditorWorkspace(true);
                  }}
                  repomind={repomind}
                  requestTab={panelTabRequest()}
                  onActiveTabChange={setRightPanelTab}
                />
              </div>
            </div>
          </Show>
        </aside>
      </div>

      <Show when={repomindFull()}>
        <div class="fixed inset-0 z-50 flex flex-col bg-background" role="dialog" aria-modal="true" aria-label="Repomind, full screen">
          <RepomindPanel
            fullscreen
            onToggleFullscreen={() => setRepomindFull(false)}
            fleet={fleet}
            repomind={repomind}
            actions={actions}
            editor={editor}
            onEnsureEditorOpen={() => {
              setRepomindFull(false);
              workspace.setMultitasking(false);
              setExtensionsOpen(false);
              setUsageOpen(false);
              workspace.setEditorWorkspace(true);
            }}
          />
        </div>
      </Show>

      <footer
        role="status"
        aria-label="Daemon connection"
        class="connection-rail flex min-w-0 items-center justify-between border-t border-line bg-surface px-3.5 py-1.5 font-mono text-[11px] text-muted"
      >
        <div class="connection-rail__leading flex min-w-0 items-center gap-2">
          <button
            type="button"
            class="focus-ring flex items-center gap-1.5 rounded-md px-1.5 py-0.5 -mx-1.5 text-foreground font-medium hover:bg-line/40 transition-colors cursor-pointer text-left"
            title={[`Daemon socket: ${connection().endpoint}`, versionLine(), "Click to view System Health"].filter(Boolean).join(" · ")}
            aria-label="View system health and daemon connection"
            onClick={() => actions.openSettingsTab("system")}
          >
            <span class={`status-light is-${connection().phase}`} aria-hidden="true" />
            <span class="uppercase tracking-wider text-[10px]">{phaseLabel(connection().phase)}</span>
          </button>
        </div>

        <div class="connection-rail__trailing flex shrink-0 items-center gap-4 text-muted">
          <Show when={showShortcutsHint()}>
            <button
              type="button"
              class="connection-rail__hint focus-ring rounded px-1 -mx-1 text-signal hover:text-foreground transition-colors"
              onClick={() => actions.openShortcutsGuide()}
            >
              {formatChord("mod+?")} for shortcuts
            </button>
          </Show>
          {/* Only what the daemon actually reported: an unreachable daemon has no counts and no
              uptime, and printing zeros beside a sidebar full of lanes contradicts the screen. */}
          <Show when={daemonStats.status()}>
            {(daemon) => (
              <>
                {/* Unified with the sidebar header: shows visible/total when hidden repos or
                    controller lanes make them differ, with the full breakdown in the tooltip. */}
                <span title={fleet.synced() ? fleetSummary().title : undefined}>
                  {fleet.synced()
                    ? fleetSummary().label
                    : plural(daemon().repos, "repo")}
                </span>
                <span>Uptime {formatUptime(daemonStats.uptimeSecs())}</span>
              </>
            )}
          </Show>
          <Show when={versionLine()}>
            {(line) => <span class="connection-rail__version">{line()}</span>}
          </Show>
        </div>
      </footer>

      <Show when={onboardingOpen()}>
        <div
          class="fixed inset-0 z-50 flex flex-col bg-background"
          role="dialog"
          aria-modal="true"
          aria-label="Welcome to Repomon"
        >
          <Onboarding
            actions={actions}
            notifications={notifications}
            onComplete={() => {
              saveOnboardingCompleted(true);
              setOnboardingOpen(false);
            }}
            onSkip={() => {
              saveOnboardingCompleted(true);
              setOnboardingOpen(false);
            }}
          />
        </div>
      </Show>

      <ActionModals
        actions={actions}
        notifications={notifications}
        onReplayOnboarding={() => setOnboardingOpen(true)}
      />
      <FileFinder
        editor={editor}
        isOpen={editor.finderOpen()}
        onClose={() => editor.closeFinder()}
        onOpenPath={(path) => {
          if (!workspace.editorWorkspace() && (!repomindOpen() || rightPanelTab() !== "editor")) {
            openPanelTab("editor");
          }
          void editor.openFile(path);
        }}
      />
      <ShortcutsOverlay actions={actions} />
      <div
        class="toast-stack"
        onMouseEnter={() => setToastHeld(true)}
        onMouseLeave={() => setToastHeld(false)}
        onFocusIn={() => setToastHeld(true)}
        onFocusOut={() => setToastHeld(false)}
      >
        <Show when={fleet.laneNotice()}>
          {(notice) => (
            <div role="status" class="toast">
              <span class="toast__body">
                <span class="toast__title">Back on Home</span>
                <span class="toast__text">{notice()}</span>
              </span>
              <button
                type="button"
                class="toast__close focus-ring"
                aria-label="Dismiss notice"
                onClick={() => fleet.dismissLaneNotice()}
              >
                <IconClose size={12} />
              </button>
            </div>
          )}
        </Show>
        <Show when={actionError()}>
          {(failure) => (
            <div role="alert" class="toast is-fault">
              <span class="toast__body">
                <span class="toast__title">That did not work</span>
                <span class="toast__text">{failure().friendly}</span>
                <Show when={failure().raw && failure().raw !== failure().friendly}>
                  <span class="toast__raw">{failure().raw}</span>
                </Show>
              </span>
              <button
                type="button"
                class="toast__close focus-ring"
                aria-label="Dismiss error"
                onClick={() => actions.dismissError()}
              >
                <IconClose size={12} />
              </button>
            </div>
          )}
        </Show>
      </div>
      <Show when={update()}>
        {(available) => <UpdateBanner update={available()} onDismiss={() => setUpdate(null)} />}
      </Show>
    </div>
  );
}

export default App;
