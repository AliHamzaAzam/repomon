import type { Lane } from "../bindings";

export const LAST_KNOWN_TITLE = "This folder is not answering. Showing what was last known.";

/// True when the daemon is showing the lane from the last state it read: the worktree's folder
/// is not answering, or its repo could not be listed.
export function isLastKnown(lane: Pick<Lane, "state">): boolean {
  return lane.state?.last_known === true;
}
