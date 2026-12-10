import { createSignal } from "solid-js";

import type { PullRequestSummary } from "../bindings";
import { daemonCall } from "../ipc/rpc";

/// Every open pull request across the tracked repos, shared by the home screen and each lane's
/// context rail.
///
/// `repo.pull_requests` runs `gh` on the daemon and has been measured at several seconds, so it
/// is fetched once for everyone who shows it rather than once per mounted view, never twice at
/// the same time, and never more often than its own freshness window. The list on screen is the
/// last one that arrived: a refresh in flight, or one that failed, leaves it as it is.
const [list, setList] = createSignal<PullRequestSummary[]>([]);

let inFlight: Promise<void> | null = null;
let fetchedAt: number | null = null;

/// How long a fetched list is served without asking again. The daemon caches for about as long.
export const PULL_REQUESTS_MAX_AGE_MS = 30_000;

export const pullRequests = list;

/// Bring the list up to date if it is older than `maxAgeMs`. Joins a fetch already in flight.
export function refreshPullRequests(maxAgeMs: number = PULL_REQUESTS_MAX_AGE_MS): Promise<void> {
  if (inFlight) return inFlight;
  if (fetchedAt !== null && Date.now() - fetchedAt < maxAgeMs) return Promise.resolve();
  const request = daemonCall("repo.pull_requests")
    .then((items) => {
      // Anything but a list is not an answer about pull requests: keep what is shown.
      if (!Array.isArray(items)) return;
      setList(items);
      fetchedAt = Date.now();
    })
    // A failed fetch says nothing about the pull requests: keep what is shown.
    .catch(() => undefined)
    .finally(() => {
      if (inFlight === request) inFlight = null;
    });
  inFlight = request;
  return request;
}

// Test-only: forget the list and its age between test cases.
export function resetPullRequestsForTests(): void {
  setList([]);
  inFlight = null;
  fetchedAt = null;
}
