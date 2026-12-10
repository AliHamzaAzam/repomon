import { beforeEach, describe, expect, it } from "vitest";

import { connectionEpoch, noteConnectionEpoch, resetConnectionEpochForTests } from "./connectionEpoch";

beforeEach(() => resetConnectionEpochForTests());

describe("connection epoch", () => {
  it("treats the first epoch as a baseline and every later change as a reconnect", () => {
    expect(noteConnectionEpoch(3)).toBe(false);
    expect(connectionEpoch()).toBe(3);
    expect(noteConnectionEpoch(3)).toBe(false);
    expect(noteConnectionEpoch(4)).toBe(true);
    expect(connectionEpoch()).toBe(4);
  });

  it("ignores a snapshot that carries no usable epoch, as an older native shell sends", () => {
    expect(noteConnectionEpoch(undefined)).toBe(false);
    expect(noteConnectionEpoch(null)).toBe(false);
    expect(noteConnectionEpoch("7")).toBe(false);
    expect(noteConnectionEpoch(Number.NaN)).toBe(false);
    expect(connectionEpoch()).toBeUndefined();
    expect(noteConnectionEpoch(1)).toBe(false);
    expect(noteConnectionEpoch(undefined)).toBe(false);
    expect(connectionEpoch()).toBe(1);
  });
});
