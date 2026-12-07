import { Show } from "solid-js";

import type { Lane } from "../bindings";
import { isLastKnown, LAST_KNOWN_TITLE } from "../ipc/laneState";

/// A quiet mark for a lane whose folder stopped answering, styled like the "merged" mark beside
/// it: the row still shows the lane, only its git state may be out of date.
export default function LastKnownMark(props: { lane: Pick<Lane, "state"> }) {
  return (
    <Show when={isLastKnown(props.lane)}>
      <span
        class="shrink-0 font-mono text-[10px] uppercase tracking-normal text-muted"
        title={LAST_KNOWN_TITLE}
        aria-label={LAST_KNOWN_TITLE}
      >
        last known
      </span>
    </Show>
  );
}
