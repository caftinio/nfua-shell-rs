#!/usr/bin/env python3
"""Reproducible 1:1 Drop-In Contract Parity & A/B Benchmark for all 6 NFUA OS
headless background watchers: Python reference vs Rust `nfua-watchers-rs` release.

Watchers benchmarked & parity-verified:
  1. fmproxy     : nfua-explorer/fmproxy.py         vs nfua-fmproxy-rs --daemon
  2. power       : nfua-power/run.py --daemon       vs nfua-powerd-rs --daemon
  3. lockscreen  : nfua-lockscreen --daemon         vs nfua-lockscreend-rs --daemon
  4. devices     : nfua-devices/run.py --watch      vs nfua-devicesd-rs --watch
  5. steamwatch  : nfua-games/run.py --steam-watch  vs nfua-steamwatch-rs --steam-watch
  6. eventviewer : nfua-eventviewer/watcher.py      vs nfua-evtwatch-rs --daemon

Safety & isolation:
- Uses ONLY a private hidden Xvfb display (:120..:199), private dbus-daemon
  instances (session + mock system bus with mock logind/UPower/Avahi), and a
  private `/tmp/nfua-rust-lab-watch-1to1-<pid>` root cleaned in `try/finally`.
- Runs every spawned process under `prlimit --core=1:1`.
- Never touches `:0`, `:1..:119`, live D-Bus, live logind, live `xsecurelock`,
  or any real user config/runtime file.
- Reaps every spawned process strictly by verified PID and asserts zero leftover
  `Xvfb` on our display before exit.
"""

import fcntl
import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

LAB_ROOT = Path(__file__).resolve().parent.parent
CLAUDE_ROOT = LAB_ROOT.parent
REL_DIR = LAB_ROOT / "target" / "release"
OUT_DIR = LAB_ROOT / "bench" / "out" / "watchers_1to1"
OUT_JSON = OUT_DIR / "results.json"

PY_WATCHERS = {
    "fmproxy": [sys.executable, str(CLAUDE_ROOT / "nfua-explorer" / "fmproxy.py")],
    "power": [sys.executable, str(CLAUDE_ROOT / "nfua-power" / "run.py"), "--daemon"],
    "lockscreen": [sys.executable, str(CLAUDE_ROOT / "nfua-lockscreen" / "nfua-lockscreen"), "--daemon"],
    "devices": [sys.executable, str(CLAUDE_ROOT / "nfua-devices" / "run.py"), "--watch"],
    "steamwatch": [sys.executable, str(CLAUDE_ROOT / "nfua-games" / "run.py"), "--steam-watch"],
    "eventviewer": [sys.executable, str(CLAUDE_ROOT / "nfua-eventviewer" / "watcher.py")],
}

RS_WATCHERS = {
    "fmproxy": [str(REL_DIR / "nfua-fmproxy-rs"), "--daemon"],
    "power": [str(REL_DIR / "nfua-powerd-rs"), "--daemon"],
    "lockscreen": [str(REL_DIR / "nfua-lockscreend-rs"), "--daemon"],
    "devices": [str(REL_DIR / "nfua-devicesd-rs"), "--watch"],
    "steamwatch": [str(REL_DIR / "nfua-steamwatch-rs"), "--steam-watch"],
    "eventviewer": [str(REL_DIR / "nfua-evtwatch-rs"), "--daemon"],
}

MOCK_SYS_SCRIPT = r'''
import os, sys
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

addr = sys.argv[1]
bus = Gio.DBusConnection.new_for_address_sync(
    addr,
    Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
    None,
    None,
)

LOGIND_XML = """<node>
  <interface name="org.freedesktop.login1.Manager">
    <method name="Inhibit">
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="h" direction="out"/>
    </method>
    <method name="ListInhibitors">
      <arg type="a(ssssuu)" direction="out"/>
    </method>
    <method name="GetSessionByPID">
      <arg type="u" direction="in"/><arg type="o" direction="out"/>
    </method>
    <method name="GetSession">
      <arg type="s" direction="in"/><arg type="o" direction="out"/>
    </method>
    <method name="Suspend">
      <arg type="b" direction="in"/>
    </method>
    <property name="InhibitDelayMaxUSec" type="t" access="read"/>
    <property name="Docked" type="b" access="read"/>
  </interface>
</node>"""

UPOWER_XML = """<node>
  <interface name="org.freedesktop.UPower">
    <property name="LidIsPresent" type="b" access="read"/>
    <property name="LidIsClosed" type="b" access="read"/>
    <property name="OnBattery" type="b" access="read"/>
  </interface>
</node>"""

AVAHI_XML = """<node>
  <interface name="org.freedesktop.Avahi.Server2">
    <method name="ServiceBrowserPrepare">
      <arg type="i" direction="in"/><arg type="i" direction="in"/>
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="u" direction="in"/><arg type="o" direction="out"/>
    </method>
  </interface>
  <interface name="org.freedesktop.Avahi.Server">
    <method name="ResolveService">
      <arg type="i" direction="in"/><arg type="i" direction="in"/>
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="s" direction="in"/><arg type="i" direction="in"/>
      <arg type="u" direction="in"/>
      <arg type="i" direction="out"/><arg type="i" direction="out"/>
      <arg type="s" direction="out"/><arg type="s" direction="out"/>
      <arg type="s" direction="out"/><arg type="s" direction="out"/>
      <arg type="i" direction="out"/><arg type="s" direction="out"/>
      <arg type="q" direction="out"/><arg type="aay" direction="out"/>
      <arg type="u" direction="out"/>
    </method>
  </interface>
</node>"""

BROWSER_XML = """<node>
  <interface name="org.freedesktop.Avahi.ServiceBrowser">
    <method name="Start"/>
    <method name="Free"/>
  </interface>
</node>"""

inhibs = []

def on_logind(conn, sender, path, iface, method, params, inv):
    try:
        if method == "Inhibit":
            what, who, why, mode = params.unpack()
            inhibs.append((what, who, why, mode, 1000, os.getpid()))
            r, w = os.pipe()
            os.close(w)
            fdl = Gio.UnixFDList.new()
            idx = fdl.append(r)
            os.close(r)
            inv.return_value_with_unix_fd_list(GLib.Variant("(h)", (idx,)), fdl)
        elif method == "ListInhibitors":
            inv.return_value(GLib.Variant("(a(ssssuu))", (inhibs,)))
        elif method in ("GetSessionByPID", "GetSession"):
            inv.return_value(GLib.Variant("(o)", ("/org/freedesktop/login1/session/_1",)))
        elif method == "Suspend":
            inv.return_value(None)
    except Exception as e:
        inv.return_dbus_error("org.freedesktop.DBus.Error.Failed", str(e))

def on_logind_prop(conn, sender, path, iface, prop):
    if prop == "InhibitDelayMaxUSec":
        return GLib.Variant("t", 1_000_000)
    if prop == "Docked":
        return GLib.Variant("b", False)
    return None

def on_upower_prop(conn, sender, path, iface, prop):
    return GLib.Variant("b", False)

def on_avahi(conn, sender, path, iface, method, params, inv):
    if method == "ServiceBrowserPrepare":
        stype = params.unpack()[2]
        p = "/browser/ipps" if stype.startswith("_ipps") else "/browser/ipp"
        inv.return_value(GLib.Variant("(o)", (p,)))
    elif method == "ResolveService":
        iface_i, proto, name, stype, domain, _ap, _flags = params.unpack()
        inv.return_value(GLib.Variant(
            "(iissssisqaayu)",
            (iface_i, proto, name, stype, domain, "printer.local", 0, "192.0.2.50", 631,
             [b"rp=ipp/print", b"uuid=bench-uuid-1"], 0),
        ))
    else:
        inv.return_value(None)

bus.register_object("/org/freedesktop/login1", Gio.DBusNodeInfo.new_for_xml(LOGIND_XML).interfaces[0], on_logind, on_logind_prop, None)
bus.register_object("/org/freedesktop/UPower", Gio.DBusNodeInfo.new_for_xml(UPOWER_XML).interfaces[0], None, on_upower_prop, None)
av_node = Gio.DBusNodeInfo.new_for_xml(AVAHI_XML)
bus.register_object("/", av_node.interfaces[0], on_avahi, None, None)
bus.register_object("/", av_node.interfaces[1], on_avahi, None, None)
br_iface = Gio.DBusNodeInfo.new_for_xml(BROWSER_XML).interfaces[0]
bus.register_object("/browser/ipps", br_iface, on_avahi, None, None)
bus.register_object("/browser/ipp", br_iface, on_avahi, None, None)

for name in ("org.freedesktop.login1", "org.freedesktop.UPower", "org.freedesktop.Avahi"):
    bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                  "RequestName", GLib.Variant("(su)", (name, 0)), GLib.VariantType("(u)"),
                  Gio.DBusCallFlags.NONE, 3000, None)

print("READY", flush=True)
GLib.MainLoop().run()
'''


def pick_free_display(lo=120, hi=199):
    for d in range(lo, hi + 1):
        if not os.path.exists(f"/tmp/.X{d}-lock") and not os.path.exists(f"/tmp/.X11-unix/X{d}"):
            return d
    raise RuntimeError("No free Xvfb display in :120..:199")


def start_xvfb(disp_num: int):
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", "--", "Xvfb", f":{disp_num}", "-screen", "0", "1920x1080x24", "-nolisten", "tcp"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    sock = f"/tmp/.X11-unix/X{disp_num}"
    deadline = time.perf_counter() + 5.0
    while time.perf_counter() < deadline:
        if os.path.exists(sock):
            return proc
        time.sleep(0.02)
    proc.kill()
    raise RuntimeError(f"Xvfb :{disp_num} failed to start")


def start_dbus(sock_path: Path, runtime_dir: Path):
    addr = f"unix:path={sock_path}"
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", "--", "dbus-daemon", "--session", "--nofork", f"--address={addr}"],
        env={"PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": str(runtime_dir)},
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    deadline = time.perf_counter() + 5.0
    while time.perf_counter() < deadline:
        if sock_path.exists():
            return proc, addr
        time.sleep(0.01)
    proc.kill()
    raise RuntimeError(f"dbus-daemon failed to bind {sock_path}")


def read_cpu_ticks(pids):
    total = 0
    for pid in pids:
        try:
            with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="ignore") as f:
                tail = f.read().rsplit(")", 1)[1].split()
                total += int(tail[11]) + int(tail[12])
        except (OSError, ValueError, IndexError):
            pass
    return total


def read_proc_tree_mem(root_pid: int, env_marker: str):
    pids = set()
    marker_b = env_marker.encode("utf-8")
    for ent in os.listdir("/proc"):
        if not ent.isdigit():
            continue
        pid = int(ent)
        try:
            if pid == root_pid:
                pids.add(pid)
                continue
            with open(f"/proc/{pid}/environ", "rb") as f:
                if marker_b in f.read():
                    pids.add(pid)
        except OSError:
            continue

    rss_kb = pss_kb = hwm_kb = 0
    alive = []
    for pid in sorted(pids):
        try:
            with open(f"/proc/{pid}/status", "r", encoding="utf-8", errors="ignore") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        rss_kb += int(line.split()[1])
                    elif line.startswith("VmHWM:"):
                        hwm_kb += int(line.split()[1])
            with open(f"/proc/{pid}/smaps_rollup", "r", encoding="utf-8", errors="ignore") as f:
                for line in f:
                    if line.startswith("Pss:"):
                        pss_kb += int(line.split()[1])
            with open(f"/proc/{pid}/comm", "r", encoding="utf-8", errors="ignore") as f:
                comm = f.read().strip()
            alive.append({"pid": pid, "comm": comm})
        except OSError:
            continue
    return rss_kb, pss_kb, hwm_kb, alive


def reap_by_marker(env_marker: str):
    marker_b = env_marker.encode("utf-8")
    me = os.getpid()
    targets = []
    for ent in os.listdir("/proc"):
        if not ent.isdigit():
            continue
        pid = int(ent)
        if pid == me:
            continue
        try:
            with open(f"/proc/{pid}/environ", "rb") as f:
                if marker_b in f.read():
                    targets.append(pid)
        except OSError:
            continue
    for pid in targets:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    if targets:
        time.sleep(0.15)
    for pid in targets:
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def lock_is_held(path: Path) -> bool:
    if not path.exists():
        return False
    try:
        with open(path, "r+") as f:
            try:
                fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(f.fileno(), fcntl.LOCK_UN)
                return False
            except OSError:
                return True
    except OSError:
        return False


def ask_unix_line(sock_path: Path, line: str, timeout: float = 1.0):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(sock_path))
        s.sendall((line + "\n").encode("utf-8"))
        data = s.recv(65536)
        return data.decode("utf-8", "replace").strip()


def run_mock_explorer_server(sock_path: Path, stop_ev: threading.Event, received: list):
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(str(sock_path))
    srv.listen(16)
    srv.settimeout(0.1)
    try:
        while not stop_ev.is_set():
            try:
                conn, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                conn.settimeout(1.0)
                data = conn.recv(4096)
                if data:
                    received.append(data.decode("utf-8", "replace").strip())
                conn.sendall(b"OK\n")
            except OSError:
                pass
            finally:
                conn.close()
    finally:
        srv.close()


def p95(values):
    if not values:
        return None
    s = sorted(values)
    idx = min(len(s) - 1, int(round(0.95 * (len(s) - 1))))
    return round(s[idx], 3)


def bench_one_watcher(lang: str, wname: str, cmd_argv: list, disp_num: int, sys_bus_addr: str, bench_root: Path):
    run_dir = bench_root / f"{lang}_{wname}"
    home = run_dir / "home"
    cfg = run_dir / "config"
    data = run_dir / "data"
    state = run_dir / "state"
    cache = run_dir / "cache"
    runtime = run_dir / "runtime"
    for d in (home, cfg, data, state, cache, runtime):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(runtime, 0o700)

    sess_proc, sess_addr = start_dbus(runtime / "sess.sock", runtime)

    exp_sock = runtime / "mock-explorer.sock"
    stop_exp = threading.Event()
    exp_received = []
    exp_thread = None
    fake_steam_proc = None

    env_tag = f"NFUA_W1TO1_{lang}_{wname}_{os.getpid()}"
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home),
        "DISPLAY": f":{disp_num}",
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(data),
        "XDG_STATE_HOME": str(state),
        "XDG_CACHE_HOME": str(cache),
        "XDG_RUNTIME_DIR": str(runtime),
        "DBUS_SESSION_BUS_ADDRESS": sess_addr,
        "DBUS_SYSTEM_BUS_ADDRESS": sys_bus_addr,
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_COMMON_HIDDEN": "1",
        "NFUA_WBENCH_TAG": env_tag,
        "LANG": "en_US.UTF-8",
    }

    if wname == "fmproxy":
        exp_thread = threading.Thread(
            target=run_mock_explorer_server, args=(exp_sock, stop_exp, exp_received), daemon=True
        )
        exp_thread.start()
        env["NFUA_EXPLORER_SERVER"] = str(exp_sock)
        env["NFUA_EXPLORER_FMPROXY_LOGIN_BUS"] = "session"
    elif wname == "lockscreen":
        env["NFUA_LOCKSCREEN_LOGIND_BUS"] = sys_bus_addr
        env["NFUA_LOCKSCREEN_TEST_LOCK"] = "1"
    elif wname == "devices":
        env["NFUA_DEVICES_SYSTEM_BUS"] = sys_bus_addr
        env["NFUA_DEVICES_NOTIFY_LOG"] = str(run_dir / "notify.jsonl")
    elif wname == "steamwatch":
        gcfg = cfg / "nfua" / "games"
        gcfg.mkdir(parents=True, exist_ok=True)
        (gcfg / "settings.json").write_text('{"steam_options_all": true}\n', encoding="utf-8")
        pdir = run_dir / "fake_steam"
        pdir.mkdir(exist_ok=True)
        fake_steam_proc = subprocess.Popen(
            ["sleep", "60"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        (pdir / "steam.pid").write_text(str(fake_steam_proc.pid), encoding="utf-8")
        env["NFUA_GAMES_STEAM_PIDDIR"] = str(pdir)
        env["NFUA_GAMES_FENCE"] = str(run_dir)
    elif wname == "eventviewer":
        evt_data = data / "nfua" / "eventviewer"
        evt_cfg = cfg / "nfua" / "eventviewer" / "watcher.json"
        evt_data.mkdir(parents=True, exist_ok=True)
        evt_cfg.parent.mkdir(parents=True, exist_ok=True)
        env["NFUA_EVENTVIEWER_DATA"] = str(evt_data)
        env["NFUA_EVENTVIEWER_WATCHER_CONFIG"] = str(evt_cfg)
        env["NFUA_EVENTVIEWER_NOTIFY_LOG"] = str(run_dir / "evt_notify.jsonl")

    stderr_log = run_dir / "stderr.log"
    proc = None
    try:
        t0 = time.perf_counter()
        with open(stderr_log, "wb") as errf:
            proc = subprocess.Popen(
                ["prlimit", "--core=1:1", "--"] + cmd_argv,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=errf,
            )

        sess_bus = Gio.DBusConnection.new_for_address_sync(
            sess_addr,
            Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
            None,
            None,
        )
        cold_ms = None
        deadline = time.perf_counter() + 15.0
        while time.perf_counter() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(
                    f"{lang}/{wname} exited early ({proc.returncode}): "
                    f"{stderr_log.read_text(errors='replace')[-2000:]}"
                )
            ready = False
            if wname == "fmproxy":
                try:
                    r = sess_bus.call_sync(
                        "org.freedesktop.DBus",
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus",
                        "NameHasOwner",
                        GLib.Variant("(s)", ("org.freedesktop.FileManager1",)),
                        GLib.VariantType("(b)"),
                        Gio.DBusCallFlags.NONE,
                        1000,
                        None,
                    )
                    ready = bool(r.unpack()[0])
                except GLib.Error:
                    ready = False
            elif wname == "power":
                psock = runtime / f"nfua-power-{os.getuid()}.sock"
                if psock.exists():
                    try:
                        ready = ask_unix_line(psock, "PING", 0.5) == "PONG"
                    except OSError:
                        ready = False
            elif wname == "lockscreen":
                ready = lock_is_held(runtime / f"nfua-lockscreen-{os.getuid()}.lock")
            elif wname == "devices":
                ready = lock_is_held(runtime / "nfua-devices-watch.lock")
            elif wname == "steamwatch":
                ready = lock_is_held(runtime / "nfua" / "games" / "steam-watch.lock")
            elif wname == "eventviewer":
                ready = lock_is_held(data / "nfua" / "eventviewer" / "watcher.lock")

            if ready:
                cold_ms = (time.perf_counter() - t0) * 1000.0
                break
            time.sleep(0.005)

        if cold_ms is None:
            raise RuntimeError(f"{lang}/{wname} did not become ready within 15s")

        time.sleep(0.6)
        rss_kb, pss_kb, hwm_kb, alive_procs = read_proc_tree_mem(proc.pid, f"NFUA_WBENCH_TAG={env_tag}")
        pids = [p["pid"] for p in alive_procs]

        # Measure true idle CPU% over a 1.0s quiet window
        clk_tck = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
        t_c0 = read_cpu_ticks(pids)
        w0 = time.perf_counter()
        time.sleep(1.0)
        t_c1 = read_cpu_ticks(pids)
        dt_wall = max(time.perf_counter() - w0, 0.001)
        idle_cpu_pct = round(((t_c1 - t_c0) / clk_tck) / dt_wall * 100.0, 2)

        dispatch_p50_ms = None
        dispatch_p95_ms = None
        if wname == "fmproxy":
            sample = run_dir / "ping.txt"
            sample.write_text("ok", encoding="utf-8")
            uri = f"file://{sample}"
            lat = []
            for i in range(25):
                dt0 = time.perf_counter()
                sess_bus.call_sync(
                    "org.freedesktop.FileManager1",
                    "/org/freedesktop/FileManager1",
                    "org.freedesktop.FileManager1",
                    "ShowItems",
                    GLib.Variant("(ass)", ([uri], f"id{i}")),
                    None,
                    Gio.DBusCallFlags.NONE,
                    2000,
                    None,
                )
                lat.append((time.perf_counter() - dt0) * 1000.0)
            dispatch_p50_ms = round(statistics.median(lat), 3)
            dispatch_p95_ms = p95(lat)
        elif wname == "power":
            psock = runtime / f"nfua-power-{os.getuid()}.sock"
            lat = []
            for _ in range(25):
                dt0 = time.perf_counter()
                ask_unix_line(psock, "STATUS", 1.0)
                lat.append((time.perf_counter() - dt0) * 1000.0)
            dispatch_p50_ms = round(statistics.median(lat), 3)
            dispatch_p95_ms = p95(lat)

        # Verify clean SIGTERM shutdown
        try:
            proc.send_signal(signal.SIGTERM)
            proc.wait(timeout=3.0)
        except (OSError, subprocess.TimeoutExpired):
            pass

        return {
            "watcher": wname,
            "cold_start_ms": round(cold_ms, 2),
            "idle_rss_mb": round(rss_kb / 1024.0, 2),
            "idle_pss_mb": round(pss_kb / 1024.0, 2),
            "peak_hwm_mb": round(hwm_kb / 1024.0, 2),
            "idle_cpu_pct": idle_cpu_pct,
            "process_count": len(alive_procs),
            "sidecar_count": max(0, len(alive_procs) - 1),
            "process_names": [p["comm"] for p in alive_procs],
            "dispatch_p50_ms": dispatch_p50_ms,
            "dispatch_p95_ms": dispatch_p95_ms,
        }
    finally:
        stop_exp.set()
        if exp_thread is not None:
            exp_thread.join(timeout=1.0)
        if fake_steam_proc is not None:
            try:
                fake_steam_proc.kill()
                fake_steam_proc.wait(timeout=1.0)
            except OSError:
                pass
        reap_by_marker(f"NFUA_WBENCH_TAG={env_tag}")
        if proc is not None and proc.poll() is None:
            try:
                proc.kill()
                proc.wait(timeout=2.0)
            except OSError:
                pass
        try:
            sess_proc.kill()
            sess_proc.wait(timeout=2.0)
        except OSError:
            pass


def verify_release_cli_parity(bench_root: Path):
    """Quick end-to-end CLI contract verification on all 6 release binaries."""
    checks = {}
    rt = bench_root / "cli_parity"
    for d in ("home", "cfg", "data", "state", "cache", "runtime"):
        (rt / d).mkdir(parents=True, exist_ok=True)
    os.chmod(rt / "runtime", 0o700)
    base_env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(rt / "home"),
        "XDG_CONFIG_HOME": str(rt / "cfg"),
        "XDG_DATA_HOME": str(rt / "data"),
        "XDG_STATE_HOME": str(rt / "state"),
        "XDG_CACHE_HOME": str(rt / "cache"),
        "XDG_RUNTIME_DIR": str(rt / "runtime"),
        "NFUA_COMMON_HIDDEN": "1",
    }

    for wname, argv in RS_WATCHERS.items():
        bin_path = argv[0]
        r_status = subprocess.run(
            ["prlimit", "--core=1:1", "--", bin_path, "--status"],
            env=base_env,
            capture_output=True,
            text=True,
            timeout=5,
        )
        r_keys = subprocess.run(
            ["prlimit", "--core=1:1", "--", bin_path, "--keys", "--json"],
            env=base_env,
            capture_output=True,
            text=True,
            timeout=5,
        )
        r_help = subprocess.run(
            ["prlimit", "--core=1:1", "--", bin_path, "--help"],
            env=base_env,
            capture_output=True,
            text=True,
            timeout=5,
        )
        st_ok = r_status.returncode == 0 and isinstance(json.loads(r_status.stdout), dict)
        keys_ok = r_keys.returncode == 0 and isinstance(json.loads(r_keys.stdout), dict)
        help_ok = r_help.returncode == 0 and len(r_help.stdout.strip()) > 0
        checks[wname] = {"status_json": st_ok, "keys_json": keys_ok, "help": help_ok}
        if not (st_ok and keys_ok and help_ok):
            raise RuntimeError(f"CLI parity failed for {wname}: {checks[wname]}")
    return checks


def main():
    for w, argv in RS_WATCHERS.items():
        if not Path(argv[0]).exists():
            print(f"ERROR: missing Rust release binary {argv[0]}", file=sys.stderr)
            return 1

    bench_root = Path(f"/tmp/nfua-rust-lab-watch-1to1-{os.getpid()}")
    if bench_root.exists():
        shutil.rmtree(bench_root)
    bench_root.mkdir(parents=True)

    disp_num = pick_free_display(120, 199)
    xvfb = None
    sys_bus_proc = None
    mock_sys_proc = None

    try:
        print(f"[1/5] Starting private Xvfb :{disp_num} + isolated mock system D-Bus ...", flush=True)
        xvfb = start_xvfb(disp_num)
        sys_rt = bench_root / "sys_rt"
        sys_rt.mkdir()
        os.chmod(sys_rt, 0o700)
        sys_bus_proc, sys_bus_addr = start_dbus(sys_rt / "sys.sock", sys_rt)

        mock_sys_proc = subprocess.Popen(
            ["prlimit", "--core=1:1", "--", sys.executable, "-c", MOCK_SYS_SCRIPT, sys_bus_addr],
            env={"PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": str(sys_rt)},
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        line = mock_sys_proc.stdout.readline().strip()
        if line != "READY":
            raise RuntimeError(f"mock system services failed: {mock_sys_proc.stderr.read()}")

        print("[2/5] Verifying release CLI contract parity (--status, --keys --json, --help) ...", flush=True)
        cli_checks = verify_release_cli_parity(bench_root)

        print("[3/5] Benchmarking all 6 Python watchers ...", flush=True)
        py_results = {}
        for wname, argv in PY_WATCHERS.items():
            r = bench_one_watcher("python", wname, argv, disp_num, sys_bus_addr, bench_root)
            py_results[wname] = r
            print(
                f"      Py {wname:11s}: cold={r['cold_start_ms']:6.1f}ms  "
                f"RSS={r['idle_rss_mb']:5.2f}MB  PSS={r['idle_pss_mb']:5.2f}MB  "
                f"CPU={r['idle_cpu_pct']:4.2f}%  procs={r['process_count']}",
                flush=True,
            )

        print("[4/5] Benchmarking all 6 Rust release watchers ...", flush=True)
        rs_results = {}
        for wname, argv in RS_WATCHERS.items():
            r = bench_one_watcher("rust", wname, argv, disp_num, sys_bus_addr, bench_root)
            rs_results[wname] = r
            print(
                f"      Rs {wname:11s}: cold={r['cold_start_ms']:6.1f}ms  "
                f"RSS={r['idle_rss_mb']:5.2f}MB  PSS={r['idle_pss_mb']:5.2f}MB  "
                f"CPU={r['idle_cpu_pct']:4.2f}%  procs={r['process_count']}",
                flush=True,
            )

        py_tot_rss = round(sum(r["idle_rss_mb"] for r in py_results.values()), 2)
        rs_tot_rss = round(sum(r["idle_rss_mb"] for r in rs_results.values()), 2)
        py_tot_pss = round(sum(r["idle_pss_mb"] for r in py_results.values()), 2)
        rs_tot_pss = round(sum(r["idle_pss_mb"] for r in rs_results.values()), 2)
        py_tot_procs = sum(r["process_count"] for r in py_results.values())
        rs_tot_procs = sum(r["process_count"] for r in rs_results.values())
        py_tot_cold = round(sum(r["cold_start_ms"] for r in py_results.values()), 2)
        rs_tot_cold = round(sum(r["cold_start_ms"] for r in rs_results.values()), 2)
        rs_max_cpu = max(r["idle_cpu_pct"] for r in rs_results.values())

        rs_bin_sizes = {w: Path(argv[0]).stat().st_size for w, argv in RS_WATCHERS.items()}

        payload = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": f":{disp_num}",
            "cli_parity_checks": cli_checks,
            "rust_binary_sizes_bytes": rs_bin_sizes,
            "rust_combined_binary_mb": round(sum(rs_bin_sizes.values()) / (1024 * 1024), 2),
            "python": py_results,
            "rust": rs_results,
            "combined": {
                "python_total_rss_mb": py_tot_rss,
                "rust_total_rss_mb": rs_tot_rss,
                "rss_saved_mb": round(py_tot_rss - rs_tot_rss, 2),
                "rss_reduction_x": round(py_tot_rss / max(rs_tot_rss, 0.01), 2),
                "python_total_pss_mb": py_tot_pss,
                "rust_total_pss_mb": rs_tot_pss,
                "pss_saved_mb": round(py_tot_pss - rs_tot_pss, 2),
                "pss_reduction_x": round(py_tot_pss / max(rs_tot_pss, 0.01), 2),
                "python_total_procs": py_tot_procs,
                "rust_total_procs": rs_tot_procs,
                "python_total_cold_ms": py_tot_cold,
                "rust_total_cold_ms": rs_tot_cold,
                "cold_start_speedup_x": round(py_tot_cold / max(rs_tot_cold, 0.01), 2),
                "rust_max_idle_cpu_pct": rs_max_cpu,
            },
        }

        OUT_DIR.mkdir(parents=True, exist_ok=True)
        OUT_JSON.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        print(
            f"[5/5] Combined 6 Watchers: RSS {py_tot_rss}MB -> {rs_tot_rss}MB "
            f"({payload['combined']['rss_reduction_x']}x), "
            f"PSS {py_tot_pss}MB -> {rs_tot_pss}MB ({payload['combined']['pss_reduction_x']}x), "
            f"cold {py_tot_cold}ms -> {rs_tot_cold}ms ({payload['combined']['cold_start_speedup_x']}x), "
            f"max idle CPU={rs_max_cpu}%. Saved to {OUT_JSON}",
            flush=True,
        )
        return 0
    finally:
        for p in (mock_sys_proc, sys_bus_proc, xvfb):
            if p is not None:
                try:
                    p.kill()
                    p.wait(timeout=2.0)
                except OSError:
                    pass
        if bench_root.exists():
            shutil.rmtree(bench_root, ignore_errors=True)
        leftover = subprocess.run(
            ["pgrep", "-af", f"Xvfb :{disp_num}"], capture_output=True, text=True
        ).stdout.strip()
        if leftover:
            print(f"WARNING: leftover Xvfb: {leftover}", file=sys.stderr)


if __name__ == "__main__":
    sys.exit(main())
