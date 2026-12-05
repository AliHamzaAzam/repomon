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
    agents = 0
    for lane in lanes:
        for s in lane.get("agent_sessions", []):
            if s.get("tmux_window"):
                agents += 1
    return len(lanes), agents


class Poller(threading.Thread):
    """Polls one method on its own connection and records what a client would see."""

    def __init__(self, sock_path, method, period, on_result=None):
        super().__init__(daemon=True)
        self.sock_path, self.method, self.period = sock_path, method, period
        self.on_result = on_result
        self.samples = []  # (t, latency, ok, payload)
        self.stop_flag = threading.Event()
        self.scenario = None

    def run(self):
        rpc = Rpc(self.sock_path)
        while not self.stop_flag.is_set():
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
            self.samples.append((self.scenario, latency, ok, payload))
            rest = self.period - latency
            if rest > 0:
                self.stop_flag.wait(rest)


class Viewer(threading.Thread):
    """Holds a viewport like an open desktop window so the output streamer is doing real work."""

    def __init__(self, sock_path, lane_ids):
        super().__init__(daemon=True)
        self.sock_path, self.lane_ids = sock_path, lane_ids
        self.stop_flag = threading.Event()

    def run(self):
        rpc = Rpc(self.sock_path)
        while not self.stop_flag.is_set():
            try:
                if rpc.sock is None:
                    rpc.connect()
                    rpc.call("subscribe", {}, timeout=10)
                rpc.call("viewport.set", {
                    "lane_ids": self.lane_ids,
                    "focus_lane": self.lane_ids[0],
                    "focus_window": f"lane-{self.lane_ids[0]}",
                }, timeout=10)
            except Exception:
                rpc.close()
            # Drain events for a few seconds, then heartbeat again.
            end = time.monotonic() + 4
            while time.monotonic() < end and not self.stop_flag.is_set() and rpc.sock is not None:
                try:
                    rpc._frame(time.monotonic() + 0.5)
                except TimeoutError:
                    pass
                except Exception:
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
        return 0.0
    values = sorted(values)
    return values[min(len(values) - 1, int(round(p / 100 * (len(values) - 1))))]


SCENARIOS = {
    "calm": {},
    "git_flaky": {"git_worktree_fail_pct": 50},
    "tmux_slow": {"tmux_delay_ms": 1500},
    "tmux_hang": {"tmux_hang_pct": 8, "tmux_hang_s": 60},
    "tmux_flaky": {"tmux_fail_pct": 25},
    "cpu_hogs": {"hogs": 24},
    "starved_band": {"hogs": 24, "renice": 19},
}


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
        # One at a time: the daemon serializes spawns and each takes several seconds, so
        # parallel callers would run into the client's own call timeout.
        for lid in lane_ids:
            subprocess.run([*cli, "lane", "spawn", "--lane", str(lid), "--agent", "fake", "--task", "go"],
                           env=env, check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
        expected = len(lane_ids)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            n_lanes, n_agents = count_fleet(rpc.call("lane.list", timeout=60))
            if n_agents >= expected:
                break
            time.sleep(1)
        total_lanes = n_lanes
        print(f"[{args.label}] fleet ready: {n_lanes} lanes, {n_agents}/{expected} agents", flush=True)
        if n_agents < expected:
            raise SystemExit("agents did not all come up; see daemon.log")
        rpc.close()

        if args.idle:
            print(f"[{args.label}] idle for {args.idle}s, then {args.idle}s with a viewer", flush=True)
            quiet = measure_idle(daemon.pid, root / "faults", args.idle)
            watching = Viewer(sock, lane_ids)
            watching.start()
            viewing = measure_idle(daemon.pid, root / "faults", args.idle)
            watching.stop_flag.set()
            watching.join(10)
            result["idle"] = {"quiet": quiet, "viewing": viewing}

        viewer = Viewer(sock, lane_ids)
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

        for name in args.scenarios.split(","):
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
                for pid in filter(None, [daemon.pid, server_pid]):
                    subprocess.run(["renice", "-n", str(faults["renice"]), "-p", str(pid)], stdout=subprocess.DEVNULL)
            lane_poll.scenario = status_poll.scenario = name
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
                for pid in filter(None, [daemon.pid, server_pid]):
                    subprocess.run(["renice", "-n", "0", "-p", str(pid)], stdout=subprocess.DEVNULL)
            lane_poll.scenario = status_poll.scenario = name + ":recover"
            time.sleep(15)

        lane_poll.stop_flag.set()
        status_poll.stop_flag.set()
        viewer.stop_flag.set()
        lane_poll.join(20)
        status_poll.join(20)

        for name in args.scenarios.split(","):
            for phase in (name, name + ":recover"):
                ls = [s for s in lane_poll.samples if s[0] == phase]
                ss = [s for s in status_poll.samples if s[0] == phase]
                ok = [s for s in ls if s[2]]
                missing_agents = [s for s in ok if s[3][1] < expected]
                missing_lanes = [s for s in ok if s[3][0] < total_lanes]
                run_len = longest = 0
                for s in ls:
                    bad = (not s[2]) or s[3][1] < expected or s[3][0] < total_lanes
                    run_len = run_len + 1 if bad else 0
                    longest = max(longest, run_len)
                lat = [s[1] for s in ls]
                slat = [s[1] for s in ss]
                result["scenarios"][phase] = {
                    "lane_list_samples": len(ls),
                    "lane_list_failed": len(ls) - len(ok),
                    "samples_missing_agents": len(missing_agents),
                    "samples_missing_lanes": len(missing_lanes),
                    "min_agents_seen": min((s[3][1] for s in ok), default=None),
                    "min_lanes_seen": min((s[3][0] for s in ok), default=None),
                    "longest_bad_streak": longest,
                    "lane_list_p50_ms": round(pct(lat, 50) * 1000),
                    "lane_list_p95_ms": round(pct(lat, 95) * 1000),
                    "lane_list_max_ms": round(max(lat, default=0) * 1000),
                    "status_samples": len(ss),
                    "status_failed": len([s for s in ss if not s[2]]),
                    "status_max_ms": round(max(slat, default=0) * 1000),
                }
        result["expected_agents"] = expected
        result["total_lanes"] = total_lanes
        if args.out:
            Path(args.out).write_text(json.dumps(result, indent=2))
        print(json.dumps(result, indent=2))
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
