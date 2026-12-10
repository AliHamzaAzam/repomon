import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { PullRequestSummary } from "../bindings";

const rpc = vi.hoisted(() => ({ answer: (): Promise<unknown> => Promise.resolve([]), calls: 0 }));

vi.mock("../ipc/rpc", () => ({
  daemonCall: (method: string) => {
    if (method !== "repo.pull_requests") return Promise.resolve(null);
    rpc.calls += 1;
    return rpc.answer();
  },
}));

import { PULL_REQUESTS_MAX_AGE_MS, pullRequests, refreshPullRequests, resetPullRequestsForTests } from "./pullRequests";

const pr = (number: number): PullRequestSummary => ({ repo_id: 1, repo_name: "repomon", number, title: `PR ${number}`, url: "", is_draft: false, updated_at: "" });

beforeEach(() => {
  vi.useFakeTimers();
  resetPullRequestsForTests();
  rpc.calls = 0;
  rpc.answer = () => Promise.resolve([]);
});
afterEach(() => vi.useRealTimers());

describe("shared pull request list", () => {
  it("serves every view from one fetch until the list goes stale", async () => {
    rpc.answer = () => Promise.resolve([pr(1)]);
    // The home screen and two context rails all ask at once.
    await Promise.all([refreshPullRequests(), refreshPullRequests(), refreshPullRequests()]);
    expect(rpc.calls).toBe(1);
    expect(pullRequests().map((item) => item.number)).toEqual([1]);

    await refreshPullRequests();
    expect(rpc.calls).toBe(1);

    vi.advanceTimersByTime(PULL_REQUESTS_MAX_AGE_MS);
    rpc.answer = () => Promise.resolve([pr(1), pr(2)]);
    await refreshPullRequests();
    expect(rpc.calls).toBe(2);
    expect(pullRequests().map((item) => item.number)).toEqual([1, 2]);
  });

  it("keeps the list it has when a refresh fails, and tries again next time", async () => {
    rpc.answer = () => Promise.resolve([pr(1)]);
    await refreshPullRequests();
    vi.advanceTimersByTime(PULL_REQUESTS_MAX_AGE_MS);

    rpc.answer = () => Promise.reject(new Error("request 'repo.pull_requests' timed out"));
    await refreshPullRequests();
    expect(rpc.calls).toBe(2);
    expect(pullRequests().map((item) => item.number)).toEqual([1]);

    // The failure did not count as a fresh answer.
    rpc.answer = () => Promise.resolve([pr(3)]);
    await refreshPullRequests();
    expect(rpc.calls).toBe(3);
    expect(pullRequests().map((item) => item.number)).toEqual([3]);
  });

  it("ignores an answer that is not a list", async () => {
    rpc.answer = () => Promise.resolve([pr(1)]);
    await refreshPullRequests();
    vi.advanceTimersByTime(PULL_REQUESTS_MAX_AGE_MS);
    rpc.answer = () => Promise.resolve(null);
    await refreshPullRequests();
    expect(pullRequests().map((item) => item.number)).toEqual([1]);
  });

  it("never runs two fetches at once", async () => {
    let release!: (items: PullRequestSummary[]) => void;
    rpc.answer = () => new Promise((resolve) => { release = resolve; });
    const first = refreshPullRequests(0);
    const second = refreshPullRequests(0);
    expect(rpc.calls).toBe(1);
    release([pr(9)]);
    await Promise.all([first, second]);
    expect(pullRequests().map((item) => item.number)).toEqual([9]);
  });
});
