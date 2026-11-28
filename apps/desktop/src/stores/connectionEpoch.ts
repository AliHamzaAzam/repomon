import { createSignal } from "solid-js";

/// The native client's connection generation, as carried on the connection snapshot. It moves
/// when the shared daemon connection was re-established: subscriptions and watches were replayed
/// blind, and anything that arrived in between was missed. Stores that hold streamed state read
/// this to know when to ask again rather than trust what they have.
const [epoch, setEpoch] = createSignal<number | undefined>(undefined);

export const connectionEpoch = epoch;

/// Record the snapshot's epoch. Returns true only for a real change: a number different from the
/// previous number. The first value seen is a baseline, not a reconnect, and a snapshot without
/// the field (an older native shell) is ignored.
export function noteConnectionEpoch(value: unknown): boolean {
  if (typeof value !== "number" || !Number.isFinite(value)) return false;
  const previous = epoch();
  if (previous === value) return false;
  setEpoch(value);
  return previous !== undefined;
}

// Test-only: forget the recorded epoch between test cases.
export function resetConnectionEpochForTests(): void {
  setEpoch(undefined);
}
