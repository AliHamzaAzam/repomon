import type { DaemonEvent } from "../ipc/rpc";

/// Backoff delays (ms) when attaching a daemon event subscription fails (e.g. during startup
/// while the native client is still connecting to the daemon).
export const SUBSCRIBE_RETRY_MS = [500, 1_000, 3_000, 10_000] as const;

export interface DaemonSubscriptionHandle {
  /// Resolves once the initial subscription attempt has settled (attached or scheduled a retry).
  ready: Promise<void>;
  /// Cancels any pending backoff timer and attempts to attach immediately.
  retryNow: () => void;
  /// Stops retrying and removes the active subscription, if any.
  stop: () => void;
}

export interface KeepDaemonSubscribedOptions {
  /// Invoked when the subscription attaches after at least one failed attempt so callers can
  /// refresh state that may have changed while disconnected.
  onRecovered?: () => void;
  /// Custom backoff schedule, primarily for tests.
  delaysMs?: readonly number[];
}

/// Attaches a daemon event listener and keeps retrying with backoff until it succeeds or `stop()`
/// is called. Calling `subscribe(onEvent)` synchronously on the first attempt preserves existing
/// ordering for callers and synchronous unit-test doubles.
export function keepDaemonSubscribed(
  subscribe: (onEvent: (event: DaemonEvent) => void) => Promise<() => void>,
  onEvent: (event: DaemonEvent) => void,
  options: KeepDaemonSubscribedOptions = {},
): DaemonSubscriptionHandle {
  const delays = options.delaysMs ?? SUBSCRIBE_RETRY_MS;
  let active = true;
  let unsubscribe: (() => void) | undefined;
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let inFlight = false;
  let attempts = 0;

  let resolveInitial!: () => void;
  let initialSettled = false;
  const ready = new Promise<void>((resolve) => {
    resolveInitial = resolve;
  });

  function settleInitial() {
    if (initialSettled) return;
    initialSettled = true;
    resolveInitial();
  }

  function clearTimer() {
    if (retryTimer !== undefined) {
      clearTimeout(retryTimer);
      retryTimer = undefined;
    }
  }

  function attempt() {
    if (!active || unsubscribe || inFlight) return;
    inFlight = true;
    const currentAttempt = attempts++;

    let pending: Promise<() => void>;
    try {
      pending = subscribe(onEvent);
    } catch (error) {
      pending = Promise.reject(error);
    }

    void pending
      .then((stop) => {
        inFlight = false;
        if (!active) {
          stop();
          settleInitial();
          return;
        }
        unsubscribe = stop;
        settleInitial();
        if (currentAttempt > 0) options.onRecovered?.();
      })
      .catch(() => {
        inFlight = false;
        settleInitial();
        if (!active) return;
        const delay = delays[Math.min(currentAttempt, delays.length - 1)];
        clearTimer();
        retryTimer = setTimeout(() => {
          retryTimer = undefined;
          attempt();
        }, delay);
      });
  }

  attempt();

  return {
    ready,
    retryNow() {
      if (!active || unsubscribe || inFlight) return;
      clearTimer();
      attempt();
    },
    stop() {
      active = false;
      clearTimer();
      settleInitial();
      unsubscribe?.();
      unsubscribe = undefined;
    },
  };
}
