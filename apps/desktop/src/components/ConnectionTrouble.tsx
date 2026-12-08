import { Show, createSignal } from "solid-js";

import type { ConnectionSnapshot } from "../ipc/connection";
import { IconCheck, IconCopy, IconTerminal } from "./icons";

/// Supplies connection failure details and recovery actions when the detached daemon is
/// unreachable.
export interface ConnectionTroubleProps {
  snapshot: ConnectionSnapshot;
  /// Opens the daemon log in the system's text viewer.
  onShowLog: () => Promise<void>;
  /// Returns the diagnostics block to put on the clipboard.
  collectDiagnostics: () => Promise<string>;
  /// Starts the daemon again after the user stopped it. The only other Start button is in
  /// Settings, which cannot load while no daemon answers, so without this one a stopped daemon
  /// could only be brought back by relaunching the app.
  onStart?: () => Promise<void>;
  /// Injected so the copy path is testable without a real clipboard.
  writeClipboard?: (text: string) => Promise<void>;
}

export default function ConnectionTrouble(props: ConnectionTroubleProps) {
  const [copied, setCopied] = createSignal(false);
  const [failure, setFailure] = createSignal<string | null>(null);

  const write = (text: string) =>
    props.writeClipboard
      ? props.writeClipboard(text)
      : navigator.clipboard.writeText(text);

  async function showLog() {
    setFailure(null);
    try {
      await props.onShowLog();
    } catch (error) {
      setFailure(error instanceof Error ? error.message : String(error));
    }
  }

  const [starting, setStarting] = createSignal(false);
  async function start() {
    if (!props.onStart || starting()) return;
    setFailure(null);
    setStarting(true);
    try {
      await props.onStart();
    } catch (error) {
      setFailure(error instanceof Error ? error.message : String(error));
    } finally {
      setStarting(false);
    }
  }

  async function copyDiagnostics() {
    setFailure(null);
    try {
      await write(await props.collectDiagnostics());
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch (error) {
      setFailure(error instanceof Error ? error.message : String(error));
    }
  }

  return (
    <div class="flex min-w-0 flex-1 flex-wrap items-center gap-x-3 gap-y-1" data-testid="connection-trouble">
      <Show when={props.snapshot.hint}>
        {(hint) => (
          <span class="min-w-0 font-sans text-[11px] text-foreground" title={hint()}>
            {hint()}
          </span>
        )}
      </Show>
      <span class="connection-trouble__endpoint min-w-0 max-w-[18rem] truncate font-mono text-[10px] text-muted" title={props.snapshot.endpoint}>
        {props.snapshot.endpoint}
      </span>
      <Show when={(props.snapshot.phase === "stopped" || props.snapshot.phase === "retrying") && props.onStart}>
        <button
          type="button"
          class="focus-ring flex h-6 shrink-0 cursor-pointer items-center gap-1 rounded-md border border-signal/40 bg-signal/12 px-2.5 font-sans text-[11px] font-semibold text-signal transition-colors hover:bg-signal/20 disabled:cursor-not-allowed disabled:opacity-60"
          disabled={starting()}
          aria-busy={starting()}
          aria-label={starting() ? "Starting daemon" : "Start daemon"}
          title={props.snapshot.phase === "retrying" ? "Attempt to start the background daemon now" : "Start the background daemon"}
          onClick={() => void start()}
        >
          <span>{starting() ? "Starting…" : "Start daemon"}</span>
        </button>
      </Show>
      <button
        type="button"
        class="focus-ring flex h-6 shrink-0 cursor-pointer items-center gap-1 rounded-md border border-line bg-surface px-2 font-sans text-[11px] font-medium text-foreground transition-colors hover:bg-background"
        onClick={() => void showLog()}
        title={props.snapshot.log_path ?? "Open the daemon log"}
      >
        <IconTerminal size={10} class="text-muted" />
        <span>Show log</span>
      </button>
      <button
        type="button"
        class="focus-ring flex h-6 shrink-0 cursor-pointer items-center gap-1 rounded-md border border-line bg-surface px-2 font-sans text-[11px] font-medium text-foreground transition-colors hover:bg-background"
        onClick={() => void copyDiagnostics()}
      >
        <Show when={copied()} fallback={<IconCopy size={10} class="text-muted" />}>
          <IconCheck size={10} class="text-signal" />
        </Show>
        <span>{copied() ? "Copied" : "Copy diagnostics"}</span>
      </button>
      <Show when={failure()}>
        {(message) => (
          <span class="min-w-0 font-sans text-[11px] text-fault" title={message()}>
            {message()}
          </span>
        )}
      </Show>
    </div>
  );
}
