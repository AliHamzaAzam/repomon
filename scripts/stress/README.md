# Starvation harness

Reproduces what a CPU-starved machine does to Repomon and measures whether the fleet survives it.

When several agents build at once, the helpers the daemon depends on (`tmux`, `git`) answer late, hang, or fail
outright. Before the fixes this harness was written for, the daemon read each of those as "the agent is gone": lanes
and agents dropped out of `lane.list`, clients detached their terminals, and the daemon itself stopped answering.
Those failures need a saturated machine to appear on their own, which makes them hard to catch. The harness makes
them appear on demand.

## What it does

`stress.py` starts an isolated daemon (its own socket, database, config and tmux server, all under a temp
directory) with three small repositories, two worktrees each, and six stand-in agents. It then polls the daemon the
way the desktop app does while injecting one fault at a time:

| Scenario | Fault |
|---|---|
| `calm` | none; the control |
| `git_flaky` | half of all `git worktree list` calls fail |
| `tmux_slow` | every `tmux` call is delayed by up to 1.5 s |
| `tmux_hang` | 8% of `tmux` calls hang for 60 s |
| `tmux_flaky` | a quarter of `tmux` calls fail as if the server were unreachable |
| `cpu_hogs` | 24 busy loops compete for the cores |
| `starved_band` | the daemon runs at the lowest scheduling priority behind the busy loops |

The faults come from the shims in `bin/`, which sit ahead of the real tools on the daemon's `PATH` and read their
settings from files, so one running daemon goes through every scenario. Each scenario is followed by a recovery
window with the fault removed.

For each scenario it reports how many polls were missing an agent or a lane, the fewest agents ever listed, the
longest run of bad polls, how many calls failed, and the latency of `lane.list`.

## Running it

```sh
cargo build -p repomon-daemon -p repomon-tui
python3 scripts/stress/stress.py --bin target/debug --label mine --out result.json
```

It needs Python 3, `tmux` and `git`, and runs on Linux and macOS. `--scenarios a,b` picks scenarios, `--seconds N`
sets how long each one runs (45 by default), and `--repos N` sizes the fleet. A full run takes about eight minutes.
`--idle N` first measures what the fleet costs at rest: the daemon's own CPU time, the CPU time of the helpers it
waited for, and the `tmux` and `git` processes it started, over N seconds with nothing polling and again with one
viewer holding a viewport. The shims count those processes; other helpers (`ps`, `pgrep`) are not counted. CPU time
comes from `/proc`, so it is reported on Linux only.
It never touches your own daemon, fleet or config.

## Reading the result

A healthy daemon shows the expected number of agents and lanes in every poll of every scenario. Slow answers under
`tmux_slow`, `cpu_hogs` and `starved_band` are expected, since the faults are real; missing agents are not. A poll
that fails or times out is a slow daemon, and a poll that succeeds with fewer agents than exist is the bug this
harness exists to catch.

## What it found

`results/` holds three runs on the same four-core machine, six agents each: `before.json` from the daemon as it
was, `after.json` once failed probes stopped being read as missing agents, and `final.json` once fleet reads were
also given a 750 ms budget before answering from the last known state. Other builds were running on that machine
during the first two, so read their latencies as rough.

| Scenario | Before | After | Final |
|---|---|---|---|
| `git_flaky` | 21 of 90 polls missing agents, 29 missing lanes, as few as 2 of 6 agents listed | none missing | none missing, p95 52 ms |
| `tmux_slow` | 3 polls in 45 s, 2 timed out at 15 s | 35 polls, none failed, p95 6.3 s | 85 polls, none failed, p95 0.75 s |
| `tmux_hang` | 3 polls, 2 timed out; still timing out after the fault was removed | 16 polls, 1 timed out, p95 10 s | 87 polls, none failed, p95 42 ms, slowest 0.75 s |
| `tmux_flaky` | 1 poll timed out, slowest answer 15 s | none failed, slowest 0.3 s | none failed, slowest 0.1 s |
| `cpu_hogs` | no agents lost, p95 1.8 s | no agents lost, p95 2.2 s | no agents lost, p95 0.33 s |
| `starved_band` | no agents lost, p95 2.3 s | no agents lost, p95 1.3 s | no agents lost, p95 0.35 s |

In the final run every poll of every scenario listed all six agents and all seven lanes, and no poll failed.

One thing the table does not show: the tmux backend never lost agents to plain CPU contention in any run; it lost
them to the failures contention causes, which is what the other scenarios isolate.
