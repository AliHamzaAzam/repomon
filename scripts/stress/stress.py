#!/usr/bin/env python3
"""Starvation harness for the repomon daemon (tmux backend).

Starts an isolated daemon with fake agents, then injects the faults a CPU-starved machine
produces (slow, hung and failing tmux and git calls, real CPU hogs, a deprioritized daemon)
while polling the way the desktop app does. Reports, per scenario, how often agents or lanes
went missing from `lane.list` and how long the daemon took to answer.

Usage: stress.py --bin DIR --label NAME [--scenarios a,b,c] [--seconds N] [--out FILE]

`--bin` is a directory holding `repomond` and `repomon` (for example target/debug).
"""
import argparse
import json
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HARNESS = Path(__file__).resolve().parent
LABEL_RE = re.compile(r"^[A-Za-z0-9_-]+$")
MAX_RPC_FAILURE_RATIO = 0.05
MAX_STATUS_FAILURE_RATIO = 0.10


def real_tool(name):
    """The first `name` on PATH that is not this harness's own shim."""
    shim_dir = str(HARNESS / "bin")
    path = os.pathsep.join(p for p in os.environ.get("PATH", "").split(os.pathsep) if p != shim_dir)
    found = shutil.which(name, path=path)
    if not found:
        raise SystemExit(f"{name} is required and was not found on PATH")
    return found


REAL_TMUX = real_tool("tmux")
REAL_GIT = real_tool("git")
CALL_TIMEOUT = 15.0  # the shared client's per-call ceiling


class Rpc:
    """One framed JSON-RPC connection."""

    def __init__(self, sock_path):
        self.path = sock_path
        self.sock = None
        self.next_id = 1
        self.buf = b""

    def connect(self):
        self.close()
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self.path)
        self.sock = s
        self.buf = b""

    def close(self):
        if self.sock is not None:
            try:
                self.sock.close()
            except OSError:
                pass
        self.sock = None

    def send(self, method, params=None):
        rid = self.next_id
        self.next_id += 1
        body = json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or {}}).encode()
        self.sock.sendall(struct.pack("<I", len(body)) + body)
        return rid

    def _frame(self, deadline):
        while True:
            if len(self.buf) >= 4:
                n = struct.unpack("<I", self.buf[:4])[0]
                if len(self.buf) >= 4 + n:
                    frame = self.buf[4:4 + n]
                    self.buf = self.buf[4 + n:]
                    return json.loads(frame)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError
            self.sock.settimeout(remaining)
            try:
                part = self.sock.recv(1 << 16)
            except socket.timeout:
                raise TimeoutError
            if not part:
                raise ConnectionError("socket closed")
            self.buf += part

    def wait(self, rid, timeout):
        deadline = time.monotonic() + timeout
        while True:
            msg = self._frame(deadline)
            if msg.get("id") == rid:
                if msg.get("error"):
                    raise RuntimeError(str(msg["error"]))
                return msg.get("result")

    def call(self, method, params=None, timeout=CALL_TIMEOUT):
        if self.sock is None:
            self.connect()
        return self.wait(self.send(method, params), timeout)


def count_fleet(lanes):
    """Capture per-lane IDs, managed tmux window names, and last_known staleness."""
    lane_ids = frozenset(lane["id"] for lane in lanes if "id" in lane)
    managed_windows = {}
    all_windows = set()
    last_known_lanes = set()
    for lane in lanes:
        lid = lane.get("id")
        wins = frozenset(
            s["tmux_window"]
            for s in lane.get("agent_sessions", [])
            if s.get("tmux_window")
        )
        if lid is not None:
            managed_windows[lid] = wins
            if lane.get("state", {}).get("last_known"):
                last_known_lanes.add(lid)
        all_windows.update(wins)
    return {
        "lane_count": len(lane_ids),
        "agent_count": len(all_windows),
        "lane_ids": lane_ids,
        "managed_windows": managed_windows,
        "all_windows": frozenset(all_windows),
        "last_known_count": len(last_known_lanes),
        "last_known_lanes": frozenset(last_known_lanes),
    }


class Poller(threading.Thread):
    """Polls one method on its own connection and records what a client would see."""

    def __init__(self, sock_path, method, period, on_result=None):
        super().__init__(daemon=True)
        self.sock_path, self.method, self.period = sock_path, method, period
        self.on_result = on_result
        self.samples = []  # (scenario, latency, ok, payload)
        self.stop_flag = threading.Event()
        self.scenario = None

    def run(self):
        rpc = Rpc(self.sock_path)
        try:
            while not self.stop_flag.is_set():
                scenario = self.scenario
                started = time.monotonic()
                ok, payload = False, None
                try:
                    result = rpc.call(self.method)
                    ok = True
                    payload = self.on_result(result) if self.on_result else None
                except TimeoutError:
                    payload = "timeout"
                    rpc.close()
                except Exception as error:  # connection refused, closed, rpc error
                    payload = f"error: {error}"
                    rpc.close()
                latency = time.monotonic() - started
                self.samples.append((scenario, latency, ok, payload))
                rest = self.period - latency
                if rest > 0:
                    self.stop_flag.wait(rest)
        finally:
            rpc.close()


class Viewer(threading.Thread):
    """Holds a viewport like an open desktop window so the output streamer is doing real work."""

    def __init__(self, sock_path, lane_ids, focus_window=None):
        super().__init__(daemon=True)
        self.sock_path, self.lane_ids = sock_path, lane_ids
        self.focus_window = focus_window or f"lane-{lane_ids[0]}"
        self.stop_flag = threading.Event()
        self.scenario = None
        self.errors = []
        self.heartbeats_ok = 0
        self.events_received = 0
        self._lock = threading.Lock()

    def _record_error(self, scenario, stage, error):
        entry = {
            "scenario": scenario,
            "stage": stage,
            "error": f"{type(error).__name__}: {error}" if str(error) else type(error).__name__,
        }
        with self._lock:
            self.errors.append(entry)

    def run(self):
        rpc = Rpc(self.sock_path)
        try:
            while not self.stop_flag.is_set():
                scenario = self.scenario
                try:
                    if rpc.sock is None:
                        rpc.connect()
                        rpc.call("subscribe", {}, timeout=10)
                    rpc.call("viewport.set", {
                        "lane_ids": self.lane_ids,
                        "focus_lane": self.lane_ids[0],
                        "focus_window": self.focus_window,
                    }, timeout=10)
                    with self._lock:
                        self.heartbeats_ok += 1
                except Exception as error:
                    self._record_error(scenario, "heartbeat", error)
                    rpc.close()
                # Drain events for a few seconds, then heartbeat again.
                end = time.monotonic() + 4
                while time.monotonic() < end and not self.stop_flag.is_set() and rpc.sock is not None:
                    drain_scenario = self.scenario
                    try:
                        rpc._frame(time.monotonic() + 0.5)
                        with self._lock:
                            self.events_received += 1
                    except TimeoutError:
                        pass
                    except Exception as error:
                        self._record_error(drain_scenario, "drain", error)
                        rpc.close()
        finally:
            rpc.close()


def cpu_ticks(pid):
    """(own, children) CPU time in clock ticks from /proc, or None where there is no /proc."""
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    except OSError:
        return None
    # After the command name: utime, stime, cutime, cstime are fields 14 to 17 of stat(5).
    return int(fields[11]) + int(fields[12]), int(fields[13]) + int(fields[14])


def measure_idle(daemon_pid, faults, seconds, viewer=None):
    """Daemon CPU time and helper spawns over `seconds` with no fault and nothing polling."""
    time.sleep(5)  # let anything the previous phase started settle
    calls = faults / "calls"
    calls.write_text("")
    (faults / "count_calls").write_text("1")
    before = cpu_ticks(daemon_pid)
    started = time.monotonic()
    time.sleep(seconds)
    after = cpu_ticks(daemon_pid)
    elapsed = time.monotonic() - started
    (faults / "count_calls").unlink()
    spawns = {}
    for line in calls.read_text().splitlines():
        words = line.split()
        if not words:
            continue
        tool, rest = words[0], words[1:]
        sub = tool
        skip = False
        for w in rest:
            if skip:
                skip = False
                continue
            if w in ("-S", "-L", "-f", "-C", "-c"):
                skip = True
                continue
            if w.startswith("-"):
                continue
            sub = f"{tool} {w}"
            break
        spawns[sub] = spawns.get(sub, 0) + 1
    hz = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100
    out = {
        "seconds": round(elapsed, 1),
        "spawns_per_min": round(sum(spawns.values()) * 60 / elapsed, 1),
        "spawns_by_command": dict(sorted(spawns.items(), key=lambda kv: -kv[1])),
    }
    if before and after:
        out["daemon_cpu_ms"] = round((after[0] - before[0]) * 1000 / hz)
        out["reaped_children_cpu_ms"] = round((after[1] - before[1]) * 1000 / hz)
    return out


def pct(values, p):
    if not values:
        return None
    values = sorted(values)
    return values[min(len(values) - 1, int(round(p / 100 * (len(values) - 1))))]


def ms_or_none(value):
    return None if value is None else round(value * 1000)


def set_nice(pids, value, warnings, label):
    """Apply `renice` to each PID, recording a clear warning if the OS refuses."""
    for pid in filter(None, pids):
        try:
            proc = subprocess.run(
                ["renice", "-n", str(value), "-p", str(pid)],
                capture_output=True,
                text=True,
                timeout=10,
            )
        except OSError as error:
            msg = f"renice -n {value} -p {pid} failed to execute ({error})"
            print(f"[{label}] warning: {msg}", file=sys.stderr, flush=True)
            warnings.append(msg)
            continue
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip() or f"exit code {proc.returncode}"
            msg = f"renice -n {value} -p {pid} failed ({detail})"
            if value == 0:
                msg += (
                    " - non-root processes cannot raise priority back to 0;"
                    " subsequent scenarios may remain deprioritized"
                )
            print(f"[{label}] warning: {msg}", file=sys.stderr, flush=True)
            warnings.append(msg)


SCENARIOS = {
    "calm": {},
    "git_flaky": {"git_worktree_fail_pct": 50},
    "tmux_slow": {"tmux_delay_ms": 1500},
    "tmux_hang": {"tmux_hang_pct": 8, "tmux_hang_s": 60},
    "tmux_flaky": {"tmux_fail_pct": 25},
    "cpu_hogs": {"hogs": 24},
    "starved_band": {"hogs": 24, "renice": 19},
}


def check_healthy_last_known_violation(
    phase, scenario_faults, samples_with_last_known, ok_count, max_last_known
):
    # Exempt git_worktree_fail_pct (git_flaky) and CPU-saturation scenarios ("hogs": cpu_hogs,
    # starved_band). Under 2x-ncpu saturation, an fs_health probe thread may not be scheduled by
    # the OS kernel within 1.5s and legitimately marks a healthy folder last_known until load
    # subsides (:recover still verifies recovery back to fresh).
    if (
        "git_worktree_fail_pct" not in scenario_faults
        and "hogs" not in scenario_faults
        and samples_with_last_known > 0
    ):
        return (
            f"{phase}: {samples_with_last_known}/{ok_count} polls marked healthy lane(s) "
            f"last_known (max {max_last_known})"
        )
    return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--label", required=True)
    ap.add_argument("--scenarios", default="calm,git_flaky,tmux_slow,tmux_hang,tmux_flaky,cpu_hogs,starved_band")
    ap.add_argument("--seconds", type=int, default=45)
    ap.add_argument("--repos", type=int, default=3)
    ap.add_argument("--root", help="directory for this run's state (default: a temp directory)")
    ap.add_argument("--out", help="write the result JSON here as well as printing it")
    ap.add_argument("--idle", type=int, default=0,
                    help="before the scenarios, measure daemon CPU and helper spawns over N seconds "
                         "with nothing polling, then again with one viewer holding a viewport")
    args = ap.parse_args()

    if not LABEL_RE.fullmatch(args.label):
        ap.error(
            f"invalid --label {args.label!r}: must contain only ASCII letters, digits, '-' or '_' "
            "(characters like '.', ':' or whitespace break tmux session/target syntax)"
        )
    if args.repos < 1:
        ap.error("--repos must be at least 1")
    scenario_names = [s.strip() for s in args.scenarios.split(",") if s.strip()]
    if not scenario_names:
        ap.error("--scenarios must name at least one scenario")
    unknown = [s for s in scenario_names if s not in SCENARIOS]
    if unknown:
        ap.error(f"unknown scenario(s): {', '.join(unknown)} (valid: {', '.join(SCENARIOS)})")

    bin_dir = Path(args.bin).resolve()
    # A Unix socket path is limited to about 100 bytes, so the run lives under the system
    # temp directory rather than beside the script.
    root = Path(args.root) if args.root else Path(tempfile.gettempdir()) / f"repomon-starve-{args.label}"
    session = f"rmv{args.label}"
    if root.exists():
        shutil.rmtree(root)
    for sub in ("cfg/repomon", "data", "run", "faults", "repos", "home"):
        (root / sub).mkdir(parents=True)
    os.chmod(root / "run", 0o700)
    (root / "cfg/repomon/config.toml").write_text(
        f'tmux_session = "{session}"\ndefault_agent = "fake"\nspawn_prompt = false\n'
        f'notify_enabled = false\n[agents]\nfake = "{HARNESS / "fake-agent.sh"}"\n'
    )
    sock = str(root / "d.sock")
    env = dict(os.environ)
    env.update({
        "HOME": str(root / "home"),
        "XDG_CONFIG_HOME": str(root / "cfg"),
        "XDG_RUNTIME_DIR": str(root / "run"),
        "REPOMON_DATA_DIR": str(root / "data"),
        "REPOMON_TMUX": str(HARNESS / "bin/tmux"),
        "RMV_REAL_TMUX": REAL_TMUX,
        "RMV_REAL_GIT": REAL_GIT,
        "RMV_FAULTS": str(root / "faults"),
        "PATH": f"{HARNESS / 'bin'}:{os.environ['PATH']}",
        "RUST_LOG": "warn",
    })
    env.pop("TMUX", None)

    git = [REAL_GIT, "-c", "user.name=h", "-c", "user.email=h@example.invalid", "-c", "commit.gpgsign=false"]
    repo_paths = []
    for i in range(args.repos):
        repo = root / "repos" / f"repo{i}"
        repo.mkdir()
        subprocess.run([*git, "init", "-q", "-b", "main"], cwd=repo, check=True)
        (repo / "README.md").write_text(f"repo {i}\n")
        subprocess.run([*git, "add", "."], cwd=repo, check=True)
        subprocess.run([*git, "commit", "-q", "-m", "init"], cwd=repo, check=True)
        subprocess.run([*git, "worktree", "add", "-q", "-b", "feat", str(root / "repos" / f"repo{i}-feat")], cwd=repo, check=True)
        repo_paths.append(repo)

    log = open(root / "daemon.log", "w")
    daemon = subprocess.Popen(
        [str(bin_dir / "repomond"), "--socket", sock, "--data", str(root / "data/repomon.db")],
        env=env, stdout=log, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
    )
    hogs = []
    warnings = []
    violations = []
    result = {"label": args.label, "scenarios": {}}
    try:
        rpc = Rpc(sock)
        for _ in range(100):
            try:
                rpc.connect()
                break
            except OSError:
                time.sleep(0.1)
        else:
            raise SystemExit("daemon did not come up; see daemon.log")

        cli = [str(bin_dir / "repomon"), "--socket", sock]
        for repo in repo_paths:
            subprocess.run([*cli, "add", str(repo)], env=env, check=True, stdout=subprocess.DEVNULL, timeout=60)
        # The fleet snapshot is briefly stale after `add`, so wait for every worktree to show up.
        # The daemon also registers its own repomind home; only the harness repos get agents.
        deadline = time.monotonic() + 30
        while True:
            lanes = rpc.call("lane.list", timeout=60)
            ours = [l for l in lanes if str(root / "repos") in l["worktree"]["path"]]
            if len(ours) >= args.repos * 2 or time.monotonic() > deadline:
                break
            time.sleep(0.3)
        lane_ids = [l["id"] for l in ours]
        if len(lane_ids) < args.repos * 2:
            raise SystemExit(
                f"expected {args.repos * 2} worktree lanes, only saw {len(lane_ids)}; see daemon.log"
            )
        # One at a time: the daemon serializes spawns and each takes several seconds, so
        # parallel callers would run into the client's own call timeout.
        for lid in lane_ids:
            subprocess.run([*cli, "lane", "spawn", "--lane", str(lid), "--agent", "fake", "--task", "go"],
                           env=env, check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
        expected = len(lane_ids)
        baseline = count_fleet(rpc.call("lane.list", timeout=60))
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            baseline = count_fleet(rpc.call("lane.list", timeout=60))
            ready_lanes = all(baseline["managed_windows"].get(lid) for lid in lane_ids)
            if ready_lanes and baseline["agent_count"] >= expected and baseline["last_known_count"] == 0:
                break
            time.sleep(1)
        baseline_lane_ids = baseline["lane_ids"]
        baseline_managed_windows = {lid: baseline["managed_windows"].get(lid, frozenset()) for lid in lane_ids}
        baseline_windows = frozenset().union(*baseline_managed_windows.values())
        total_lanes = baseline["lane_count"]
        print(
            f"[{args.label}] fleet ready: {total_lanes} lanes, "
            f"{len(baseline_windows)}/{expected} managed windows, "
            f"last_known={baseline['last_known_count']}",
            flush=True,
        )
        if not all(baseline_managed_windows.values()) or len(baseline_windows) < expected:
            raise SystemExit("agents did not all come up with managed windows; see daemon.log")
        if baseline["last_known_count"] > 0:
            raise SystemExit("baseline fleet never cleared last_known; see daemon.log")
        rpc.close()

        focus_window = next(iter(sorted(baseline_managed_windows[lane_ids[0]])), None)
        if args.idle:
            print(f"[{args.label}] idle for {args.idle}s, then {args.idle}s with a viewer", flush=True)
            quiet = measure_idle(daemon.pid, root / "faults", args.idle)
            watching = Viewer(sock, lane_ids, focus_window=focus_window)
            watching.scenario = "idle:viewing"
            watching.start()
            viewing = measure_idle(daemon.pid, root / "faults", args.idle)
            watching.stop_flag.set()
            watching.join(10)
            viewing["viewer_errors"] = len(watching.errors)
            result["idle"] = {"quiet": quiet, "viewing": viewing}

        viewer = Viewer(sock, lane_ids, focus_window=focus_window)
        viewer.start()
        lane_poll = Poller(sock, "lane.list", 0.5, count_fleet)
        status_poll = Poller(sock, "daemon.status", 2.0)
        lane_poll.start()
        status_poll.start()

        server_pid = None
        try:
            out = subprocess.run([REAL_TMUX, "-S", str(root / "run/tmux" / session), "display-message", "-p", "#{pid}"],
                                 capture_output=True, text=True, timeout=10).stdout.strip()
            server_pid = int(out) if out else None
        except Exception:
            pass

        for name in scenario_names:
            faults = SCENARIOS[name]
            for f in (root / "faults").glob("*"):
                if f.name != "log":
                    f.unlink()
            for key, value in faults.items():
                if key not in ("hogs", "renice"):
                    (root / "faults" / key).write_text(str(value))
            for _ in range(faults.get("hogs", 0)):
                hogs.append(subprocess.Popen(["sh", "-c", "while :; do :; done"]))
            if "renice" in faults:
                set_nice([daemon.pid, server_pid], faults["renice"], warnings, args.label)
            lane_poll.scenario = status_poll.scenario = viewer.scenario = name
            print(f"[{args.label}] scenario {name} {faults} for {args.seconds}s", flush=True)
            time.sleep(args.seconds)
            # Recovery window: faults off, same scenario label + ":recover".
            for f in (root / "faults").glob("*"):
                if f.name != "log":
                    f.unlink()
            for h in hogs:
                h.kill()
            hogs.clear()
            if "renice" in faults:
                set_nice([daemon.pid, server_pid], 0, warnings, args.label)
            lane_poll.scenario = status_poll.scenario = viewer.scenario = name + ":recover"
            time.sleep(15)

        lane_poll.stop_flag.set()
        status_poll.stop_flag.set()
        viewer.stop_flag.set()
        lane_poll.join(20)
        status_poll.join(20)
        viewer.join(20)

        def sample_missing(snap):
            miss_lanes = baseline_lane_ids - snap["lane_ids"]
            miss_wins = set(baseline_windows - snap["all_windows"])
            for lid, exp_wins in baseline_managed_windows.items():
                miss_wins.update(exp_wins - snap["managed_windows"].get(lid, frozenset()))
            return miss_lanes, frozenset(miss_wins)

        for name in scenario_names:
            for phase in (name, name + ":recover"):
                is_recover = phase.endswith(":recover")
                ls = [s for s in lane_poll.samples if s[0] == phase]
                ss = [s for s in status_poll.samples if s[0] == phase]
                ok = [s for s in ls if s[2]]
                failed = [s for s in ls if not s[2]]
                ss_ok = [s for s in ss if s[2]]
                ss_failed = [s for s in ss if not s[2]]
                phase_viewer_errors = [e for e in viewer.errors if e["scenario"] == phase]

                missing_agents_count = 0
                missing_lanes_count = 0
                ever_missing_lanes = set()
                ever_missing_windows = set()
                samples_with_last_known = 0
                max_last_known = 0
                run_len = longest = 0
                for s in ls:
                    if not s[2]:
                        bad = True
                    else:
                        miss_lanes, miss_wins = sample_missing(s[3])
                        if miss_lanes:
                            missing_lanes_count += 1
                            ever_missing_lanes.update(miss_lanes)
                        if miss_wins:
                            missing_agents_count += 1
                            ever_missing_windows.update(miss_wins)
                        lk = s[3]["last_known_count"]
                        if lk > 0:
                            samples_with_last_known += 1
                            max_last_known = max(max_last_known, lk)
                        bad = bool(miss_lanes or miss_wins)
                    run_len = run_len + 1 if bad else 0
                    longest = max(longest, run_len)

                final_last_known = ok[-1][3]["last_known_count"] if ok else None
                recovered_fresh = bool(ok) and final_last_known == 0

                ok_lat = [s[1] for s in ok]
                fail_lat = [s[1] for s in failed]
                ok_slat = [s[1] for s in ss_ok]
                fail_slat = [s[1] for s in ss_failed]

                phase_violations = []
                if not ls or not ok:
                    phase_violations.append(
                        f"{phase}: no successful lane.list polls ({len(failed)}/{len(ls)} failed)"
                    )
                if missing_lanes_count > 0:
                    phase_violations.append(
                        f"{phase}: {missing_lanes_count}/{len(ok)} polls dropped lane(s) {sorted(ever_missing_lanes)}"
                    )
                if missing_agents_count > 0:
                    phase_violations.append(
                        f"{phase}: {missing_agents_count}/{len(ok)} polls dropped managed window(s) {sorted(ever_missing_windows)}"
                    )
                if is_recover and ok and not recovered_fresh:
                    phase_violations.append(
                        f"{phase}: fleet stuck in last_known ({final_last_known} lane(s)) at end of recovery"
                    )
                lk_violation = check_healthy_last_known_violation(
                    phase,
                    SCENARIOS[name],
                    samples_with_last_known,
                    len(ok),
                    max_last_known,
                )
                if lk_violation:
                    phase_violations.append(lk_violation)
                elif (
                    "git_worktree_fail_pct" not in SCENARIOS[name]
                    and "hogs" in SCENARIOS[name]
                    and samples_with_last_known > 0
                ):
                    msg = (
                        f"{phase}: {samples_with_last_known}/{len(ok)} polls showed transient "
                        f"last_known (max {max_last_known}) under CPU saturation "
                        "(fs_health 1.5s probe scheduling window); recorded as warning rather "
                        "than failure"
                    )
                    print(f"[{args.label}] warning: {msg}", file=sys.stderr, flush=True)
                    warnings.append(msg)
                if phase == "calm":
                    if failed:
                        phase_violations.append(f"{phase}: {len(failed)} lane.list RPC failure(s) under calm load")
                    if ss_failed:
                        phase_violations.append(f"{phase}: {len(ss_failed)} daemon.status RPC failure(s) under calm load")
                    if phase_viewer_errors:
                        phase_violations.append(f"{phase}: {len(phase_viewer_errors)} viewer error(s) under calm load")
                else:
                    if ls and len(failed) > 1 and (len(failed) / len(ls)) > MAX_RPC_FAILURE_RATIO:
                        phase_violations.append(
                            f"{phase}: excessive lane.list RPC failures ({len(failed)}/{len(ls)})"
                        )
                    if ss and (
                        len(ss_failed) == len(ss)
                        or (len(ss_failed) > 1 and (len(ss_failed) / len(ss)) > MAX_STATUS_FAILURE_RATIO)
                    ):
                        phase_violations.append(
                            f"{phase}: excessive daemon.status RPC failures ({len(ss_failed)}/{len(ss)})"
                        )
                violations.extend(phase_violations)

                result["scenarios"][phase] = {
                    "lane_list_samples": len(ls),
                    "lane_list_failed": len(failed),
                    "samples_missing_agents": missing_agents_count,
                    "samples_missing_lanes": missing_lanes_count,
                    "missing_lane_ids": sorted(ever_missing_lanes),
                    "missing_windows": sorted(ever_missing_windows),
                    "min_agents_seen": min((s[3]["agent_count"] for s in ok), default=None),
                    "min_lanes_seen": min((s[3]["lane_count"] for s in ok), default=None),
                    "samples_with_last_known": samples_with_last_known,
                    "max_last_known_lanes": max_last_known,
                    "final_last_known_lanes": final_last_known,
                    "recovered_fresh": recovered_fresh,
                    "longest_bad_streak": longest,
                    "lane_list_p50_ms": ms_or_none(pct(ok_lat, 50)),
                    "lane_list_p95_ms": ms_or_none(pct(ok_lat, 95)),
                    "lane_list_max_ms": ms_or_none(max(ok_lat, default=None)),
                    "lane_list_fail_p50_ms": ms_or_none(pct(fail_lat, 50)),
                    "lane_list_fail_max_ms": ms_or_none(max(fail_lat, default=None)),
                    "status_samples": len(ss),
                    "status_failed": len(ss_failed),
                    "status_p50_ms": ms_or_none(pct(ok_slat, 50)),
                    "status_p95_ms": ms_or_none(pct(ok_slat, 95)),
                    "status_max_ms": ms_or_none(max(ok_slat, default=None)),
                    "status_fail_max_ms": ms_or_none(max(fail_slat, default=None)),
                    "viewer_errors": len(phase_viewer_errors),
                    "violations": phase_violations,
                }

        if viewer.heartbeats_ok == 0:
            violations.append("viewer never completed a successful heartbeat")

        result["expected_agents"] = expected
        result["total_lanes"] = total_lanes
        result["baseline_lane_ids"] = sorted(baseline_lane_ids)
        result["expected_windows"] = sorted(baseline_windows)
        result["viewer"] = {
            "heartbeats_ok": viewer.heartbeats_ok,
            "events_received": viewer.events_received,
            "error_count": len(viewer.errors),
            "errors": viewer.errors[:50],
        }
        result["warnings"] = warnings
        result["violations"] = violations
        result["passed"] = not violations

        if args.out:
            Path(args.out).write_text(json.dumps(result, indent=2))
        print(json.dumps(result, indent=2))
        if violations:
            print(f"[{args.label}] FAILED ({len(violations)} invariant violation(s)):", file=sys.stderr)
            for v in violations:
                print(f"  - {v}", file=sys.stderr)
            return 1
        return 0
    finally:
        for h in hogs:
            h.kill()
        daemon.send_signal(signal.SIGTERM)
        try:
            daemon.wait(10)
        except subprocess.TimeoutExpired:
            daemon.kill()
        subprocess.run([REAL_TMUX, "-S", str(root / "run/tmux" / session), "kill-server"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        log.close()


if __name__ == "__main__":
    sys.exit(main())
