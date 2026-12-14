#!/usr/bin/env python3
"""1:1 A/B Parity & Performance Benchmark: Python nfua-gamemode vs Rust nfua-gamemode-rs.

Strictly isolated in a private temporary sandbox (temp HOME, XDG_*, XDG_RUNTIME_DIR,
NFUA_GAMEMODE_TEST_ROOT=os.getpid(), NFUA_GAMEMODE_NO_SYSTEMD=1, stub pactl/notify-send,
prlimit --core=1:1). Zero live :0, zero real sudo, zero host config mutation.

Measures:
  - Cold CLI latencies (p50 / p95): --status, --list, --toggle (On+Off)
  - Resident daemon RSS / PSS / idle CPU%:
      Python --auto & --watch-loop vs Rust --daemon & --watch-loop
  - Rust IPC socket latency (PING, STATUS, TOGGLE)
  - Exact 1:1 CLI & JSON schema parity checks between Python and Rust
Saves results to bench/out/gamemode_1to1/results.json.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

LAB_ROOT = Path(__file__).resolve().parent.parent
PY_RUN = Path(
    os.environ.get("NFUA_GAMEMODE_PY") or (Path.home() / "Claude" / "nfua-gamemode" / "run.py")
)
RS_BIN = LAB_ROOT / "target" / "release" / "nfua-gamemode-rs"
OUT_DIR = LAB_ROOT / "bench" / "out" / "gamemode_1to1"


def mem_mb(pid: int) -> tuple[float, float]:
    rss = pss = 0.0
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Rss:"):
                rss = int(ln.split()[1]) / 1024.0
            elif ln.startswith("Pss:"):
                pss = int(ln.split()[1]) / 1024.0
    except OSError:
        pass
    return round(rss, 2), round(pss, 2)


def proc_jiffies(pid: int) -> int:
    try:
        st = Path(f"/proc/{pid}/stat").read_text()
        rest = st[st.rindex(")") + 2 :].split()
        return int(rest[11]) + int(rest[12])
    except (OSError, ValueError, IndexError):
        return 0


def idle_cpu_pct(pid: int, window_s: float = 1.0) -> float:
    hz = float(os.sysconf("SC_CLK_TCK") or 100)
    j0 = proc_jiffies(pid)
    t0 = time.monotonic()
    time.sleep(window_s)
    j1 = proc_jiffies(pid)
    dt = max(0.01, time.monotonic() - t0)
    return round(100.0 * max(0, j1 - j0) / (hz * dt), 3)


def reap(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    try:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait(timeout=2.0)
    except OSError:
        pass


def pct(vals: list[float], q: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * q))))
    return round(s[idx], 2)


def make_env(base: Path, with_test_root: bool = True) -> dict[str, str]:
    home = base / "home"
    rt = base / "rt"
    logs = base / "logs"
    fbin = base / "bin"
    for d in (home, rt, logs, fbin):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    for name, body in (
        ("pactl", "#!/bin/sh\necho '[]'\n"),
        ("notify-send", "#!/bin/sh\nexit 0\n"),
    ):
        p = fbin / name
        p.write_text(body)
        os.chmod(p, 0o755)
    env = {
        "PATH": f"{fbin}:{os.environ.get('PATH', '/usr/bin:/bin')}",
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "W": str(base),
        "NFUA_GAMEMODE_LOGS": str(logs),
        "NFUA_GAMEMODE_NO_SYSTEMD": "1",
        "NFUA_GAMEMODE_SERVER": str(rt / "gm.sock"),
        "NFUA_GAMEMODE_AUTO_INTERVAL": "2.0",
        "NFUA_GAMEMODE_SYSCHECK": str(base / "no-syscheck"),
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
    }
    if with_test_root:
        env["NFUA_GAMEMODE_TEST_ROOT"] = str(os.getpid())
    return env


def bench_cmd(argv: list[str], env: dict[str, str], n: int) -> dict[str, float]:
    times: list[float] = []
    for _ in range(n):
        t0 = time.perf_counter()
        subprocess.run(
            ["prlimit", "--core=1:1"] + argv,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        times.append((time.perf_counter() - t0) * 1000.0)
    return {
        "p50_ms": pct(times, 0.50),
        "p95_ms": pct(times, 0.95),
        "mean_ms": round(statistics.mean(times), 2),
    }


def ipc_ask(sock_path: Path, line: str) -> str:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(3.0)
        s.connect(str(sock_path))
        s.sendall((line + "\n").encode())
        buf = b""
        while b"\n" not in buf:
            chunk = s.recv(4096)
            if not chunk:
                break
            buf += chunk
        return buf.decode("utf-8", "replace").strip()


def run_json(argv: list[str], env: dict[str, str]) -> tuple[int, dict]:
    r = subprocess.run(
        ["prlimit", "--core=1:1"] + argv,
        env=env,
        capture_output=True,
        text=True,
        timeout=20,
    )
    return r.returncode, json.loads(r.stdout) if r.stdout.strip() else {}


def main() -> int:
    if not RS_BIN.is_file():
        raise SystemExit(f"Release binary missing: {RS_BIN}")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-gm-ab-"))
    procs: list[subprocess.Popen] = []

    try:
        py_env = make_env(tmp / "py")
        rs_env = make_env(tmp / "rs")

        py_cmd = ["python3", str(PY_RUN)]
        rs_cmd = [str(RS_BIN)]

        # 1. Exact 1:1 Schema & Contract Parity Verification
        parity: dict[str, bool] = {}

        _, py_keys = run_json(py_cmd + ["--keys", "--json"], py_env)
        _, rs_keys = run_json(rs_cmd + ["--keys", "--json"], rs_env)
        parity["keys_json_exact_match"] = py_keys == rs_keys

        _, py_st = run_json(py_cmd + ["--status", "--json"], py_env)
        _, rs_st = run_json(rs_cmd + ["--status", "--json"], rs_env)
        parity["status_keys_exact_match"] = set(py_st.keys()) == set(rs_st.keys())

        _, py_list = run_json(py_cmd + ["--list"], py_env)
        _, rs_list = run_json(rs_cmd + ["--list"], rs_env)
        parity["list_keys_exact_match"] = set(py_list.keys()) == set(rs_list.keys())
        parity["topology_split_and_cpus_match"] = (
            py_list.get("split") == rs_list.get("split")
            and py_list.get("game_cpus") == rs_list.get("game_cpus")
            and py_list.get("rest_cpus") == rs_list.get("rest_cpus")
            and py_list.get("low_cpus") == rs_list.get("low_cpus")
        )

        # --set / --get parity
        rc_ps, _ = run_json(py_cmd + ["--set", "cpu_mode=manual"], py_env)
        rc_rs, _ = run_json(rs_cmd + ["--set", "cpu_mode=manual"], rs_env)
        _, py_g = run_json(py_cmd + ["--get", "cpu_mode"], py_env)
        _, rs_g = run_json(rs_cmd + ["--get", "cpu_mode"], rs_env)
        parity["set_get_parity"] = rc_ps == 0 and rc_rs == 0 and py_g == rs_g == "manual"
        run_json(py_cmd + ["--set", "cpu_mode=auto"], py_env)
        run_json(rs_cmd + ["--set", "cpu_mode=auto"], rs_env)

        # Automation gate parity (no test_root + CLAUDECODE=1 -> dry_run=true, ok=false)
        py_gate_env = make_env(tmp / "py_gate", with_test_root=False)
        py_gate_env["CLAUDECODE"] = "1"
        rs_gate_env = make_env(tmp / "rs_gate", with_test_root=False)
        rs_gate_env["CLAUDECODE"] = "1"
        rc_pg, j_pg = run_json(py_cmd + ["--on"], py_gate_env)
        rc_rg, j_rg = run_json(rs_cmd + ["--on"], rs_gate_env)
        parity["automation_gate_parity"] = (
            rc_pg == 1
            and rc_rg == 1
            and j_pg.get("dry_run") is True
            and j_rg.get("dry_run") is True
            and j_pg.get("ok") is False
            and j_rg.get("ok") is False
        )

        # State JSON parity for Taskbar/Overlay/Desktop consumers
        run_json(rs_cmd + ["--on"], rs_env)
        rs_state_file = Path(rs_env["XDG_RUNTIME_DIR"]) / "nfua" / "gamemode" / "state.json"
        st_on_file = json.loads(rs_state_file.read_text())
        run_json(rs_cmd + ["--off"], rs_env)
        st_off_file = json.loads(rs_state_file.read_text())
        parity["runtime_state_json_on_off_parity"] = (
            st_on_file.get("on") is True and st_off_file.get("on") is False
        )

        # 2. Cold CLI Latency A/B
        py_status_ms = bench_cmd(py_cmd + ["--status", "--json"], py_env, 12)
        rs_status_ms = bench_cmd(rs_cmd + ["--status", "--json"], rs_env, 12)

        py_list_ms = bench_cmd(py_cmd + ["--list"], py_env, 8)
        rs_list_ms = bench_cmd(rs_cmd + ["--list"], rs_env, 8)

        # Toggle latency (with cpu_mode=off for clean isolated rapid cycles)
        run_json(py_cmd + ["--set", "cpu_mode=off"], py_env)
        run_json(rs_cmd + ["--set", "cpu_mode=off"], rs_env)
        # Ensure off before timing
        run_json(py_cmd + ["--off"], py_env)
        run_json(rs_cmd + ["--off"], rs_env)

        py_toggle_ms = bench_cmd(py_cmd + ["--toggle"], py_env, 10)
        rs_toggle_ms = bench_cmd(rs_cmd + ["--toggle"], rs_env, 10)
        run_json(py_cmd + ["--off"], py_env)
        run_json(rs_cmd + ["--off"], rs_env)
        run_json(py_cmd + ["--set", "cpu_mode=auto"], py_env)
        run_json(rs_cmd + ["--set", "cpu_mode=auto"], rs_env)

        # 3. Resident Daemon RSS / PSS / Idle CPU A/B
        # Enable auto_on in settings so --auto stays alive
        for env in (py_env, rs_env):
            sp = Path(env["XDG_CONFIG_HOME"]) / "nfua" / "gamemode" / "settings.json"
            sp.parent.mkdir(parents=True, exist_ok=True)
            d = json.loads(sp.read_text()) if sp.is_file() else {}
            d["auto_on"] = True
            sp.write_text(json.dumps(d))

        p_py_auto = subprocess.Popen(
            ["prlimit", "--core=1:1"] + py_cmd + ["--auto"],
            env=py_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_py_auto)
        time.sleep(0.5)
        py_auto_rss, py_auto_pss = mem_mb(p_py_auto.pid)
        py_auto_cpu = idle_cpu_pct(p_py_auto.pid, 0.8)
        reap(p_py_auto)

        # Python --watch-loop (with active state so it stays running)
        py_rt_state = Path(py_env["XDG_RUNTIME_DIR"]) / "nfua" / "gamemode" / "state.json"
        py_rt_state.parent.mkdir(parents=True, exist_ok=True)
        py_rt_state.write_text(json.dumps({"on": True, "watch_token": "bench-tok"}))
        p_py_watch = subprocess.Popen(
            ["prlimit", "--core=1:1"] + py_cmd + ["--watch-loop", "bench-tok"],
            env=py_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_py_watch)
        time.sleep(0.6)
        py_watch_rss, py_watch_pss = mem_mb(p_py_watch.pid)
        reap(p_py_watch)
        py_rt_state.write_text(json.dumps({"on": False}))

        # Rust --watch-loop
        rs_rt_state = Path(rs_env["XDG_RUNTIME_DIR"]) / "nfua" / "gamemode" / "state.json"
        rs_rt_state.parent.mkdir(parents=True, exist_ok=True)
        rs_rt_state.write_text(json.dumps({"on": True, "watch_token": "bench-tok"}))
        p_rs_watch = subprocess.Popen(
            ["prlimit", "--core=1:1"] + rs_cmd + ["--watch-loop", "bench-tok"],
            env=rs_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_rs_watch)
        time.sleep(0.4)
        rs_watch_rss, rs_watch_pss = mem_mb(p_rs_watch.pid)
        reap(p_rs_watch)
        rs_rt_state.write_text(json.dumps({"on": False}))

        # Rust --daemon (IPC + auto watcher)
        p_rs_daemon = subprocess.Popen(
            ["prlimit", "--core=1:1"] + rs_cmd + ["--daemon"],
            env=rs_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_rs_daemon)
        sock_path = Path(rs_env["NFUA_GAMEMODE_SERVER"])
        t0 = time.monotonic()
        while not sock_path.exists() and time.monotonic() - t0 < 3.0:
            time.sleep(0.01)
        time.sleep(0.2)
        rs_daemon_rss, rs_daemon_pss = mem_mb(p_rs_daemon.pid)
        rs_daemon_cpu = idle_cpu_pct(p_rs_daemon.pid, 0.8)

        # IPC latencies (PING, TOGGLE)
        ping_ms: list[float] = []
        for _ in range(20):
            ts = time.perf_counter()
            assert ipc_ask(sock_path, "PING") == "PONG"
            ping_ms.append((time.perf_counter() - ts) * 1000.0)

        ipc_toggle_ms: list[float] = []
        ipc_ask(sock_path, 'SET cpu_mode "off"')
        for _ in range(10):
            ts = time.perf_counter()
            ipc_ask(sock_path, "TOGGLE")
            ipc_toggle_ms.append((time.perf_counter() - ts) * 1000.0)
        ipc_ask(sock_path, "OFF")
        assert ipc_ask(sock_path, "QUIT") == "OK"
        p_rs_daemon.wait(timeout=3.0)

        results = {
            "parity": parity,
            "all_parity_passed": all(parity.values()),
            "binary_kb": round(RS_BIN.stat().st_size / 1024.0, 1),
            "python": {
                "cold_status": py_status_ms,
                "cold_list": py_list_ms,
                "cold_toggle": py_toggle_ms,
                "auto_daemon_rss_mb": py_auto_rss,
                "auto_daemon_pss_mb": py_auto_pss,
                "auto_daemon_idle_cpu_pct": py_auto_cpu,
                "watch_loop_rss_mb": py_watch_rss,
                "watch_loop_pss_mb": py_watch_pss,
            },
            "rust": {
                "cold_status": rs_status_ms,
                "cold_list": rs_list_ms,
                "cold_toggle": rs_toggle_ms,
                "daemon_rss_mb": rs_daemon_rss,
                "daemon_pss_mb": rs_daemon_pss,
                "daemon_idle_cpu_pct": rs_daemon_cpu,
                "watch_loop_rss_mb": rs_watch_rss,
                "watch_loop_pss_mb": rs_watch_pss,
                "ipc_ping": {"p50_ms": pct(ping_ms, 0.50), "p95_ms": pct(ping_ms, 0.95)},
                "ipc_toggle": {
                    "p50_ms": pct(ipc_toggle_ms, 0.50),
                    "p95_ms": pct(ipc_toggle_ms, 0.95),
                },
            },
            "speedups": {
                "status_x": round(
                    py_status_ms["p50_ms"] / max(0.01, rs_status_ms["p50_ms"]), 1
                ),
                "toggle_x": round(
                    py_toggle_ms["p50_ms"] / max(0.01, rs_toggle_ms["p50_ms"]), 1
                ),
                "watch_rss_reduction_x": round(
                    py_watch_rss / max(0.01, rs_watch_rss), 1
                ),
                "daemon_rss_reduction_x": round(
                    py_auto_rss / max(0.01, rs_daemon_rss), 1
                ),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        if not results["all_parity_passed"]:
            return 1
        return 0
    finally:
        for p in procs:
            reap(p)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
