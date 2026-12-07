import type { Lane } from "../bindings";
import type { WorktreeState } from "../bindings/WorktreeState";

/// A lane's git state as the daemon sends it. `last_known` is newer than the generated
/// `WorktreeState` binding: true when the worktree's folder is not answering reads and the state
/// is the last one seen; absent otherwise.
export type LaneState = WorktreeState & { last_known?: boolean };

export const LAST_KNOWN_TITLE = "This folder is not answering. Showing what was last known.";

export function isLastKnown(lane: Pick<Lane, "state">): boolean {
  return (lane.state as LaneState | undefined)?.last_known === true;
}
