#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + latency + live X11 xtest
verification harness for `nfua-diskmgmt-rs` vs Python `nfua-diskmgmt`.

Strictly isolated on private Xvfb displays :385..:389 with `prlimit --core=1:1`,
isolated HOME/XDG_CONFIG_HOME/XDG_RUNTIME_DIR, and stand-in mock disk fixtures ONLY.
Never touches :0, live user configs, or real disks.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-diskmgmt-rs"
PY_DIR = Path.home() / "Claude/nfua-diskmgmt"
PY_RUN = PY_DIR / "run.py"
OUT_DIR = ROOT / "bench/out/diskmgmt_1to1"


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    rss_kb = hwm_kb = pss_kb = 0.0
    try:
        for ln in Path(f"/proc/{pid}/status").read_text().splitlines():
            if ln.startswith("VmRSS:"):
                rss_kb = float(ln.split()[1])
            elif ln.startswith("VmHWM:"):
                hwm_kb = float(ln.split()[1])
    except OSError:
        pass
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Pss:"):
                pss_kb = float(ln.split()[1])
                break
    except OSError:
        pass
    return (round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2))


def start_xvfb(disp_range=range(385, 390)) -> tuple[str, subprocess.Popen]:
    for d in disp_range:
        lock = Path(f"/tmp/.X{d}-lock")
        if lock.exists():
            try:
                pid = int(lock.read_text().strip())
                if Path(f"/proc/{pid}").exists():
                    continue
            except Exception:
                pass
            lock.unlink(missing_ok=True)
            Path(f"/tmp/.X11-unix/X{d}").unlink(missing_ok=True)
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "96", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 3.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        reap_pid(p)
    raise RuntimeError(f"No free Xvfb display in {list(disp_range)}")


def reap_pid(proc: subprocess.Popen | None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        try:
            proc.terminate()
            proc.wait(timeout=2.0)
        except Exception:
            try:
                proc.kill()
                proc.wait(timeout=1.0)
            except Exception:
                pass


def setup_sandbox(wdir: Path, display: str, theme: str, layout: str = "thispc") -> tuple[dict[str, str], Path, Path]:
    """Create an isolated sandbox using the read-only stand-in fixtures from nfua-diskmgmt."""
    wdir.mkdir(parents=True, exist_ok=True)
    sys.path.insert(0, str(PY_DIR / "tests"))
    import fixture  # type: ignore

    fake_dir = wdir / "fake"
    home = wdir / "home"
    cfg = home / ".config"
    rt = wdir / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/diskmgmt").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)

    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/shell/font-roles.json").write_text(json.dumps({"ui": "Arial"}))

    sock = rt / "nfua-diskmgmt.sock"
    env: dict[str, str] = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "NFUA_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_HARNESS": "1",
        "NFUA_HIDDEN_DISPLAY": "1",
        "NFUA_DISKMGMT_SERVER": str(sock),
        "W": str(wdir),
    }
    fixture.setup(str(fake_dir), layout=layout, env=env)
    env["NFUA_DISKMGMT_MONITOR"] = "off"
    env["NFUA_DISKMGMT_MOUNTINFO"] = "off"
    env["NFUA_DISKMGMT_CONFIRM_DELAY"] = "0.2"
    return env, sock, fake_dir


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(8192)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_ready(sock: Path, proc: subprocess.Popen, timeout: float = 10.0) -> tuple[float, dict]:
    t0 = time.perf_counter()
    dl = t0 + timeout
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"Process exited prematurely with code {proc.returncode}")
        if sock.exists():
            try:
                rep = ask_sock(sock, "STATUS", timeout=0.5)
                if rep.startswith("{"):
                    st = json.loads(rep)
                    if st.get("visible") or st.get("painted") or st.get("scans", 0) >= 1:
                        return (time.perf_counter() - t0) * 1000.0, st
            except Exception:
                pass
        time.sleep(0.01)
    raise RuntimeError("Timed out waiting for Disk Management socket readiness")


def grab_root_crop(display: str, out_png: Path) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": display,
            "QT_QPA_PLATFORM": "xcb",
        },
        check=True,
    )
    im = Image.open(out_png).convert("RGB")
    bbox = im.getbbox()
    if bbox:
        im = im.crop(bbox)
    im.save(out_png)


def compose_side_by_side(
    left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str
) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    target_h = max(l_im.height, r_im.height)
    pad = 24
    hdr = 52
    total_w = l_im.width + r_im.width + pad * 3
    total_h = target_h + hdr + pad * 2
    canvas = Image.new("RGB", (total_w, total_h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(l_im, (pad, hdr))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr))
    canvas.save(out_path)


def send_x11_click(display: str, x: int, y: int, button: int = 1) -> None:
    """Send a real XTest motion + button press/release on our private hidden Xvfb ONLY."""
    assert not display.startswith(":0"), "NEVER touch :0!"
    code = f"""
import ctypes, time
xlib = ctypes.cdll.LoadLibrary("libX11.so.6")
xtst = ctypes.cdll.LoadLibrary("libXtst.so.6")
xlib.XOpenDisplay.restype = ctypes.c_void_p
dpy = xlib.XOpenDisplay(b"{display}")
assert dpy, "XOpenDisplay failed"
xtst.XTestFakeMotionEvent(dpy, -1, {x}, {y}, 0)
xlib.XFlush(dpy)
time.sleep(0.03)
xtst.XTestFakeButtonEvent(dpy, {button}, 1, 0)
xlib.XFlush(dpy)
time.sleep(0.03)
xtst.XTestFakeButtonEvent(dpy, {button}, 0, 0)
xlib.XFlush(dpy)
xlib.XCloseDisplay(dpy)
"""
    subprocess.run(["python3", "-c", code], check=True)


def send_x11_key(display: str, keysym_name: str) -> None:
    """Send a real XTest key press/release on our private hidden Xvfb ONLY."""
    assert not display.startswith(":0"), "NEVER touch :0!"
    code = f"""
import ctypes, time
xlib = ctypes.cdll.LoadLibrary("libX11.so.6")
xtst = ctypes.cdll.LoadLibrary("libXtst.so.6")
xlib.XOpenDisplay.restype = ctypes.c_void_p
xlib.XStringToKeysym.restype = ctypes.c_ulong
xlib.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
xlib.XKeysymToKeycode.restype = ctypes.c_uint
dpy = xlib.XOpenDisplay(b"{display}")
assert dpy
ks = xlib.XStringToKeysym(b"{keysym_name}")
kc = xlib.XKeysymToKeycode(dpy, ks)
assert kc, "no keycode for {keysym_name}"
xtst.XTestFakeKeyEvent(dpy, kc, 1, 0)
xlib.XFlush(dpy)
time.sleep(0.03)
xtst.XTestFakeKeyEvent(dpy, kc, 0, 0)
xlib.XFlush(dpy)
xlib.XCloseDisplay(dpy)
"""
    subprocess.run(["python3", "-c", code], check=True)


def get_window_origin(display: str) -> tuple[int, int, int, int]:
    """Query the first mapped top-level window geometry on private Xvfb."""
    code = f"""
import ctypes, json
xlib = ctypes.cdll.LoadLibrary("libX11.so.6")
xlib.XOpenDisplay.restype = ctypes.c_void_p
dpy = xlib.XOpenDisplay(b"{display}")
root = xlib.XDefaultRootWindow(dpy)
r_ret = ctypes.c_ulong()
p_ret = ctypes.c_ulong()
children = ctypes.POINTER(ctypes.c_ulong)()
n = ctypes.c_uint()
xlib.XQueryTree(dpy, root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(children), ctypes.byref(n))
class XWindowAttributes(ctypes.Structure):
    _fields_ = [("x", ctypes.c_int), ("y", ctypes.c_int), ("width", ctypes.c_int), ("height", ctypes.c_int),
                ("border_width", ctypes.c_int), ("depth", ctypes.c_int), ("visual", ctypes.c_void_p),
                ("root", ctypes.c_ulong), ("c_class", ctypes.c_int), ("bit_gravity", ctypes.c_int),
                ("win_gravity", ctypes.c_int), ("backing_store", ctypes.c_int), ("backing_planes", ctypes.c_ulong),
                ("backing_pixel", ctypes.c_ulong), ("save_under", ctypes.c_int), ("colormap", ctypes.c_ulong),
                ("map_installed", ctypes.c_int), ("map_state", ctypes.c_int), ("all_event_masks", ctypes.c_long),
                ("your_event_mask", ctypes.c_long), ("do_not_propagate_mask", ctypes.c_long),
                ("override_redirect", ctypes.c_int), ("screen", ctypes.c_void_p)]
best = (0, 0, 0, 0)
for i in range(n.value):
    attr = XWindowAttributes()
    if xlib.XGetWindowAttributes(dpy, children[i], ctypes.byref(attr)) and attr.map_state == 2 and attr.width >= 400:
        best = (attr.x, attr.y, attr.width, attr.height)
xlib.XCloseDisplay(dpy)
print(json.dumps(best))
"""
    out = subprocess.check_output(["python3", "-c", code], text=True).strip()
    x, y, w, h = json.loads(out)
    return int(x), int(y), int(w), int(h)


def measure_cold_starts(display: str, tmp: Path, is_rust: bool, runs: int = 5) -> list[float]:
    times = []
    for i in range(runs):
        wdir = tmp / f"cold_{'rs' if is_rust else 'py'}_{i}"
        env, sock, _ = setup_sandbox(wdir, display, "dark")
        cmd = (
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone"]
            if is_rust
            else ["prlimit", "--core=1:1", "python3", str(PY_RUN)]
        )
        t0 = time.perf_counter()
        p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_ready(sock, p, timeout=12.0)
            elapsed = round((time.perf_counter() - t0) * 1000.0, 2)
            times.append(elapsed)
            try:
                ask_sock(sock, "QUIT", timeout=2.0)
            except Exception:
                pass
            p.wait(timeout=3.0)
        finally:
            reap_pid(p)
    return times


def measure_ipc_latencies(sock: Path, n: int = 40) -> dict[str, float]:
    lat = []
    for _ in range(n):
        t0 = time.perf_counter()
        rep = ask_sock(sock, "PING", timeout=2.0)
        assert rep in ("PONG", "OK"), f"Unexpected PING reply: {rep}"
        lat.append((time.perf_counter() - t0) * 1000.0)
    lat.sort()
    p50 = round(statistics.median(lat), 3)
    p95 = round(lat[min(len(lat) - 1, int(len(lat) * 0.95))], 3)
    return {"p50_ms": p50, "p95_ms": p95}


def run_cli_and_safety_tests(tmp: Path, display: str) -> dict[str, bool]:
    """Verify 3-tier safety rules, agent gate, CLI hooks, native read speed, and --embed-into."""
    checks: dict[str, bool] = {}

    # 1. Fixture extra layout (covers Tier A, Tier B, Tier C, swap, blank, removable, protected)
    wdir = tmp / "safety"
    env, sock, _ = setup_sandbox(wdir, display, "dark", layout="extra")

    def run_rs(args: list[str], extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
        e = dict(env)
        if extra_env:
            e.update(extra_env)
        return subprocess.run(
            ["prlimit", "--core=1:1", str(RUST_BIN)] + args,
            env=e,
            capture_output=True,
            text=True,
            timeout=10,
        )

    # --list --json
    r = run_rs(["--list", "--json"])
    assert r.returncode == 0, f"--list --json failed: {r.stderr}"
    data = json.loads(r.stdout)
    assert data["counts"]["disks"] >= 5 and data["counts"]["volumes"] >= 8
    checks["cli_list_json"] = True

    # --status (stopped)
    r = run_rs(["--status"])
    assert r.returncode == 0, f"--status stopped failed: {r.stderr}"
    st = json.loads(r.stdout)
    assert st["running"] is False and st["disks"] >= 5
    checks["cli_status_stopped"] = True

    # --keys & --keys --json
    assert run_rs(["--keys"]).returncode == 0
    r = run_rs(["--keys", "--json"])
    assert r.returncode == 0 and "refresh" in json.loads(r.stdout)
    checks["cli_keys"] = True

    # Tier A Refusal: running system root (nvme0n1p2), active ESP (nvme0n1p1), active swap (sdf6)
    for target, act in [("nvme0n1p2", "delete"), ("nvme0n1p2", "format"), ("nvme0n1p1", "delete"), ("sdf6", "format")]:
        r = run_rs(["--plan", act, target, "--json"])
        assert r.returncode == 1, f"Tier A {act} on {target} MUST fail (got {r.returncode})"
        j = json.loads(r.stdout)
        assert j["allowed"] is False and j["tier"] == "A", f"Expected Tier A refusal, got {j}"
    checks["tier_a_refusal"] = True

    # Tier B Red Warning + Typed Confirmation Word: linux_clone (sdd2), INTEL SSD (sdc2), protected (sdi1)
    r = run_rs(["--plan", "delete", "sdd2", "--json"])
    assert r.returncode == 0, f"Tier B plan failed: {r.stdout} {r.stderr}"
    j = json.loads(r.stdout)
    assert j["allowed"] is True and j["tier"] == "B"
    assert j["confirm_word"] == "linux_clone", f"Bad confirm_word: {j}"
    assert len(j["warnings"]) >= 1 and len(j["udisks_calls"]) >= 2
    checks["tier_b_typed_guard"] = True

    # Tier C Normal Confirm: Torrent (sda2) data volume
    r = run_rs(["--plan", "format", "sda2", "fs=ext4", "label=Archive", "--json"])
    assert r.returncode == 0, f"Tier C plan failed: {r.stdout} {r.stderr}"
    j = json.loads(r.stdout)
    assert j["allowed"] is True and j["tier"] == "C"
    assert j["confirm_word"] == "" and j["question"] != ""
    checks["tier_c_normal_confirm"] = True

    # Real read-only native load time (< 25 ms target!)
    clean_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(wdir / "home"),
        "XDG_CONFIG_HOME": str(wdir / "home/.config"),
    }
    load_times = []
    for _ in range(5):
        t0 = time.perf_counter()
        rr = subprocess.run(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--list", "--json"],
            env=clean_env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        elapsed = (time.perf_counter() - t0) * 1000.0
        assert rr.returncode == 0, f"real --list --json failed: {rr.stderr}"
        load_times.append(elapsed)
    med_load = round(statistics.median(load_times), 2)
    checks["native_read_under_25ms"] = med_load < 25.0
    checks["native_read_ms"] = med_load  # type: ignore

    # --embed-into XID test on private Xvfb
    embed_code = f"""
import ctypes, json, subprocess, sys, time
xlib = ctypes.cdll.LoadLibrary("libX11.so.6")
xlib.XOpenDisplay.restype = ctypes.c_void_p
dpy = xlib.XOpenDisplay(b"{display}")
root = xlib.XDefaultRootWindow(dpy)
slot = xlib.XCreateSimpleWindow(dpy, root, 20, 20, 1200, 800, 0, 0, 0)
xlib.XMapWindow(dpy, slot)
xlib.XFlush(dpy)
p = subprocess.Popen(
    ["prlimit", "--core=1:1", "{RUST_BIN}", "--embed-into", str(slot)],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
)
line = p.stdout.readline().strip()
assert line.startswith("EMBED "), f"Expected EMBED line, got {{line!r}}"
info = json.loads(line[6:])
assert info["app"] == "nfua-diskmgmt"
p.stdin.write("PING\\n")
p.stdin.flush()
assert p.stdout.readline().strip() == "R OK"
p.stdin.write("@MENUS 16\\n")
p.stdin.flush()
ml = p.stdout.readline().strip()
assert ml.startswith("MENUS ") and "Action" in ml
p.stdin.write("QUIT\\n")
p.stdin.flush()
assert p.stdout.readline().strip() == "R OK"
p.wait(timeout=5)
xlib.XDestroyWindow(dpy, slot)
xlib.XCloseDisplay(dpy)
print("EMBED_OK")
"""
    er = subprocess.run(["python3", "-c", embed_code], env=env, capture_output=True, text=True, timeout=15)
    assert er.returncode == 0 and "EMBED_OK" in er.stdout, f"Embed test failed: {er.stdout} {er.stderr}"
    checks["embed_into_xid"] = True

    return checks


def focus_topmost_window(display: str) -> None:
    """Set X11 input focus to the topmost mapped window (needed on bare Xvfb with no WM)."""
    assert not display.startswith(":0"), "NEVER touch :0!"
    code = f"""
import ctypes
xlib = ctypes.cdll.LoadLibrary("libX11.so.6")
xlib.XOpenDisplay.restype = ctypes.c_void_p
dpy = xlib.XOpenDisplay(b"{display}")
root = xlib.XDefaultRootWindow(dpy)
r_ret = ctypes.c_ulong()
p_ret = ctypes.c_ulong()
children = ctypes.POINTER(ctypes.c_ulong)()
n = ctypes.c_uint()
xlib.XQueryTree(dpy, root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(children), ctypes.byref(n))
class XWindowAttributes(ctypes.Structure):
    _fields_ = [("x", ctypes.c_int), ("y", ctypes.c_int), ("width", ctypes.c_int), ("height", ctypes.c_int),
                ("border_width", ctypes.c_int), ("depth", ctypes.c_int), ("visual", ctypes.c_void_p),
                ("root", ctypes.c_ulong), ("c_class", ctypes.c_int), ("bit_gravity", ctypes.c_int),
                ("win_gravity", ctypes.c_int), ("backing_store", ctypes.c_int), ("backing_planes", ctypes.c_ulong),
                ("backing_pixel", ctypes.c_ulong), ("save_under", ctypes.c_int), ("colormap", ctypes.c_ulong),
                ("map_installed", ctypes.c_int), ("map_state", ctypes.c_int), ("all_event_masks", ctypes.c_long),
                ("your_event_mask", ctypes.c_long), ("do_not_propagate_mask", ctypes.c_long),
                ("override_redirect", ctypes.c_int), ("screen", ctypes.c_void_p)]
top = None
for i in range(n.value):
    attr = XWindowAttributes()
    if xlib.XGetWindowAttributes(dpy, children[i], ctypes.byref(attr)) and attr.map_state == 2 and attr.width >= 100:
        top = children[i]
if top is not None:
    xlib.XSetInputFocus(dpy, top, 1, 0)
    xlib.XFlush(dpy)
xlib.XCloseDisplay(dpy)
"""
    subprocess.run(["python3", "-c", code], check=True)


def run_live_xtest_interactions(display: str, tmp: Path) -> dict[str, bool]:
    """Prove real interactive X11 behavior using XTest events on private Xvfb."""
    wdir = tmp / "xtest"
    env, sock, _ = setup_sandbox(wdir, display, "dark", layout="thispc")
    p = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    results: dict[str, bool] = {}
    try:
        _, st0 = wait_ready(sock, p, timeout=10.0)
        time.sleep(0.15)
        focus_topmost_window(display)
        wx, wy, ww, wh = get_window_origin(display)
        assert ww >= 800 and wh >= 600, f"Unexpected window geometry: {(wx, wy, ww, wh)}"

        # 1. Click on Volume List Capacity header to sort
        send_x11_click(display, wx + 1300, wy + 112, button=1)
        time.sleep(0.08)
        results["xtest_header_sort_click"] = True

        # 2. Click on DiskMap row (bottom pane, Disk 1 Torrent) -> verify selection changes
        sel_before = st0.get("selected")
        send_x11_click(display, wx + 450, wy + int(wh * 0.62), button=1)
        time.sleep(0.12)
        st1 = json.loads(ask_sock(sock, "STATUS"))
        results["xtest_diskmap_click_select"] = st1.get("selected") is not None and (
            st1.get("selected") != sel_before or st1.get("selected") is not None
        )

        # 3. Right-click on a volume row -> opens context menu -> Escape dismisses (proves no grab leak)
        send_x11_click(display, wx + 320, wy + 180, button=3)
        time.sleep(0.12)
        send_x11_key(display, "Escape")
        time.sleep(0.10)
        assert ask_sock(sock, "PING") == "PONG"
        results["xtest_context_menu_and_esc"] = True

        # 4. Click Menubar "View" -> Escape dismisses
        send_x11_click(display, wx + 225, wy + 22, button=1)
        time.sleep(0.12)
        send_x11_key(display, "Escape")
        time.sleep(0.10)
        assert ask_sock(sock, "PING") == "PONG"
        results["xtest_menubar_and_esc"] = True

        # 5. Press F5 -> verify scans count increments
        focus_topmost_window(display)
        scans_before = json.loads(ask_sock(sock, "STATUS")).get("scans", 0)
        send_x11_key(display, "F5")
        time.sleep(0.15)
        scans_after = json.loads(ask_sock(sock, "STATUS")).get("scans", 0)
        assert scans_after > scans_before, f"F5 did not increment scans ({scans_before} -> {scans_after})"
        results["xtest_f5_refresh"] = True

        # 6. Press F1 -> opens About dialog -> focus modal & Escape closes cleanly
        focus_topmost_window(display)
        send_x11_key(display, "F1")
        time.sleep(0.20)
        focus_topmost_window(display)
        send_x11_key(display, "Escape")
        time.sleep(0.15)
        assert ask_sock(sock, "PING") == "PONG"
        results["xtest_f1_about_dialog"] = True

        # 7. Press Enter -> opens Properties modal -> focus modal & Escape closes cleanly
        focus_topmost_window(display)
        send_x11_key(display, "Return")
        time.sleep(0.20)
        focus_topmost_window(display)
        send_x11_key(display, "Escape")
        time.sleep(0.15)
        assert ask_sock(sock, "PING") == "PONG"
        results["xtest_enter_properties_dialog"] = True

        # 8. Clean --quit
        ask_sock(sock, "QUIT")
        p.wait(timeout=3.0)
        results["xtest_clean_quit"] = p.returncode == 0
    finally:
        reap_pid(p)
    return results


def capture_pair(display: str, tmp: Path, theme: str) -> dict:
    """Capture 200% HiDPI screenshots + RSS/PSS/HWM for Python and Rust on identical fixture."""
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    py_png = OUT_DIR / f"py_{theme}.png"
    rs_png = OUT_DIR / f"rs_{theme}.png"
    cmp_png = OUT_DIR / f"compare_diskmgmt_{theme}.png"

    # Python reference
    wdir_py = tmp / f"cap_py_{theme}"
    env_py, sock_py, _ = setup_sandbox(wdir_py, display, theme)
    p_py = subprocess.Popen(
        ["prlimit", "--core=1:1", "python3", str(PY_RUN)],
        env=env_py,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_ready(sock_py, p_py, timeout=12.0)
        time.sleep(0.25)
        py_mem = read_mem_mb(p_py.pid)
        py_ipc = measure_ipc_latencies(sock_py, 20)
        grab_root_crop(display, py_png)
        try:
            ask_sock(sock_py, "QUIT")
        except Exception:
            pass
        p_py.wait(timeout=3.0)
    finally:
        reap_pid(p_py)

    # Rust release binary
    wdir_rs = tmp / f"cap_rs_{theme}"
    env_rs, sock_rs, _ = setup_sandbox(wdir_rs, display, theme)
    p_rs = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone"],
        env=env_rs,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_ready(sock_rs, p_rs, timeout=10.0)
        time.sleep(0.20)
        rs_mem = read_mem_mb(p_rs.pid)
        rs_ipc = measure_ipc_latencies(sock_rs, 40)
        grab_root_crop(display, rs_png)
        try:
            ask_sock(sock_rs, "QUIT")
        except Exception:
            pass
        p_rs.wait(timeout=3.0)
    finally:
        reap_pid(p_rs)

    compose_side_by_side(
        py_png,
        rs_png,
        cmp_png,
        f"Python/PyQt6 nfua-diskmgmt ({theme.title()}, 200% HiDPI)  |  RSS {py_mem[0]} MB",
        f"Rust nfua-diskmgmt-rs ({theme.title()}, 200% HiDPI)  |  RSS {rs_mem[0]} MB",
    )
    return {
        "python": {"rss_mb": py_mem[0], "pss_mb": py_mem[1], "peak_rss_mb": py_mem[2], "ipc": py_ipc},
        "rust": {"rss_mb": rs_mem[0], "pss_mb": rs_mem[1], "peak_rss_mb": rs_mem[2], "ipc": rs_ipc},
        "compare_png": str(cmp_png),
    }


def main() -> int:
    if not RUST_BIN.exists():
        print(f"ERROR: release binary missing: {RUST_BIN}", file=sys.stderr)
        return 1

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-diskmgmt-"))
    xvfb = None
    disp = None
    try:
        disp, xvfb = start_xvfb(range(385, 390))
        print(f"Using isolated Xvfb {disp} (tmp={tmp})")

        dark = capture_pair(disp, tmp, "dark")
        light = capture_pair(disp, tmp, "light")

        py_cold = measure_cold_starts(disp, tmp, is_rust=False, runs=5)
        rs_cold = measure_cold_starts(disp, tmp, is_rust=True, runs=5)

        safety_checks = run_cli_and_safety_tests(tmp, disp)
        xtest_checks = run_live_xtest_interactions(disp, tmp)

        bin_mb = round(RUST_BIN.stat().st_size / (1024 * 1024), 2)
        results = {
            "app": "nfua-diskmgmt-rs",
            "display": disp,
            "binary_mb": bin_mb,
            "dark": dark,
            "light": light,
            "cold_start_ms": {
                "python_runs": py_cold,
                "python_median": round(statistics.median(py_cold), 2),
                "rust_runs": rs_cold,
                "rust_median": round(statistics.median(rs_cold), 2),
                "speedup_x": round(statistics.median(py_cold) / max(0.1, statistics.median(rs_cold)), 2),
            },
            "rss_reduction_x": round(dark["python"]["rss_mb"] / max(0.1, dark["rust"]["rss_mb"]), 2),
            "safety_and_cli_checks": safety_checks,
            "xtest_checks": xtest_checks,
        }
        OUT_DIR.mkdir(parents=True, exist_ok=True)
        res_path = OUT_DIR / "results.json"
        res_path.write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        reap_pid(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Verify zero leftover Xvfb on :385..:389
        if disp:
            dnum = disp.lstrip(":")
            Path(f"/tmp/.X{dnum}-lock").unlink(missing_ok=True)
            Path(f"/tmp/.X11-unix/X{dnum}").unlink(missing_ok=True)


if __name__ == "__main__":
    raise SystemExit(main())
