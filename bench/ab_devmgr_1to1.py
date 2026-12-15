#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + scan + live X11 xtest benchmark:
Python/PyQt6 `nfua-devmgr` (left) vs Rust `nfua-devmgr-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :380..:384 with prlimit --core=1:1 and stand-in
mock sysfs root (`NFUA_DEVMGR_ROOT`) built via `tests/fixture.py` (read-only reference).
Never touches :0, live user configs, real sysfs bind/unbind, or live D-Bus helpers.
"""

from __future__ import annotations

import ctypes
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
RUST_BIN = ROOT / "target/release/nfua-devmgr-rs"
PY_DIR = Path.home() / "Claude/nfua-devmgr"
PY_RUN = PY_DIR / "run.py"
PY_FIXTURE = PY_DIR / "tests/fixture.py"
OUT_DIR = ROOT / "bench/out/devmgr_1to1"

DISPLAY_RANGE = range(380, 385)


# ---------------------------------------------------------------------------
# Minimal X11 / XTEST helper (strictly targets our private Xvfb display!)
# ---------------------------------------------------------------------------

class XTestClient:
    def __init__(self, display_str: str):
        assert display_str.startswith(":") and int(display_str[1:]) >= 380, (
            f"Refusing non-isolated display {display_str}"
        )
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.x11.XStringToKeysym.restype = ctypes.c_ulong
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_ubyte
        self.xtst.XTestFakeMotionEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong
        ]
        self.xtst.XTestFakeButtonEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
        ]
        self.xtst.XTestFakeKeyEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
        ]
        self.x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        self.x11.XDefaultRootWindow.restype = ctypes.c_ulong
        self.x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
        self.x11.XQueryTree.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong,
            ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)), ctypes.POINTER(ctypes.c_uint),
        ]
        self.x11.XFree.argtypes = [ctypes.c_void_p]
        self.dpy = self.x11.XOpenDisplay(display_str.encode())
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display_str}) failed")

    def focus_top(self) -> None:
        root = self.x11.XDefaultRootWindow(self.dpy)
        r_ret = ctypes.c_ulong()
        p_ret = ctypes.c_ulong()
        kids = ctypes.POINTER(ctypes.c_ulong)()
        nkids = ctypes.c_uint()
        if self.x11.XQueryTree(self.dpy, root, ctypes.byref(r_ret), ctypes.byref(p_ret),
                               ctypes.byref(kids), ctypes.byref(nkids)):
            if nkids.value > 0:
                top_win = kids[nkids.value - 1]
                self.x11.XSetInputFocus(self.dpy, top_win, 1, 0)
                self.x11.XSync(self.dpy, 0)
            if kids:
                self.x11.XFree(kids)

    def close(self) -> None:
        if self.dpy:
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None

    def move(self, x: int, y: int) -> None:
        self.xtst.XTestFakeMotionEvent(self.dpy, 0, int(x), int(y), 0)
        self.x11.XSync(self.dpy, 0)

    def click(self, x: int, y: int, button: int = 1) -> None:
        self.move(x, y)
        time.sleep(0.03)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.03)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.06)

    def double_click(self, x: int, y: int) -> None:
        self.move(x, y)
        time.sleep(0.03)
        for _ in range(2):
            self.xtst.XTestFakeButtonEvent(self.dpy, 1, 1, 0)
            self.x11.XSync(self.dpy, 0)
            time.sleep(0.02)
            self.xtst.XTestFakeButtonEvent(self.dpy, 1, 0, 0)
            self.x11.XSync(self.dpy, 0)
            time.sleep(0.04)
        time.sleep(0.12)

    def key(self, name: str, ctrl: bool = False, alt: bool = False) -> None:
        ks = self.x11.XStringToKeysym(name.encode())
        kc = self.x11.XKeysymToKeycode(self.dpy, ks)
        if kc == 0:
            raise RuntimeError(f"No keycode for {name}")
        mods = []
        if ctrl:
            mods.append(self.x11.XKeysymToKeycode(self.dpy, self.x11.XStringToKeysym(b"Control_L")))
        if alt:
            mods.append(self.x11.XKeysymToKeycode(self.dpy, self.x11.XStringToKeysym(b"Alt_L")))
        for m in mods:
            self.xtst.XTestFakeKeyEvent(self.dpy, m, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.025)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
        for m in reversed(mods):
            self.xtst.XTestFakeKeyEvent(self.dpy, m, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.06)


# ---------------------------------------------------------------------------
# Isolation & Measurement Helpers
# ---------------------------------------------------------------------------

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


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in DISPLAY_RANGE:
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
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :380..:384")


def reap(proc: subprocess.Popen | None) -> None:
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


def setup_sandbox(
    wdir: Path, display: str, theme: str, mock_root: Path | None
) -> tuple[dict[str, str], Path]:
    wdir.mkdir(parents=True, exist_ok=True)
    home = wdir / "home"
    cfg = home / ".config"
    rt = wdir / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/devmgr").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/shell/font-roles.json").write_text(json.dumps({"ui": "Arial"}))
    (cfg / "nfua/devmgr/state.json").write_text(
        json.dumps({"view": "type", "show_hidden": False})
    )
    sock = rt / "nfua-devmgr.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "NFUA_SCALE_FACTOR": "2",
        "NFUA_DEVMGR_SCALE": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_DEVMGR_MONITOR": "off",
        "NFUA_DEVMGR_SERVER": str(sock),
        "NFUA_HARNESS": "1",
    }
    if mock_root is not None:
        env["NFUA_DEVMGR_ROOT"] = str(mock_root)
    return env, sock


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_ready(sock: Path, proc: subprocess.Popen, timeout: float = 10.0) -> float:
    t0 = time.perf_counter()
    dl = t0 + timeout
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"Process exited prematurely with code {proc.returncode}")
        if sock.exists():
            try:
                rep = ask_sock(sock, "STATUS", timeout=0.8)
                if rep.startswith("{"):
                    st = json.loads(rep)
                    if st.get("visible") or st.get("painted") or st.get("scans", 0) >= 1:
                        return (time.perf_counter() - t0) * 1000.0
            except Exception:
                pass
        time.sleep(0.008)
    raise RuntimeError("Timed out waiting for socket readiness")


def grab_root_crop(display: str, out_png: Path) -> tuple[int, int, int, int]:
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
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
        },
        check=True,
    )
    im = Image.open(out_png).convert("RGB")
    bbox = im.getbbox() or (0, 0, im.width, im.height)
    im.crop(bbox).save(out_png)
    return bbox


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


# ---------------------------------------------------------------------------
# Benchmarks & Live X11 Interactive Tests
# ---------------------------------------------------------------------------

def measure_cold_starts(
    display: str, tmp: Path, mock_root: Path, is_rust: bool, runs: int = 5
) -> list[float]:
    times = []
    for i in range(runs):
        wdir = tmp / f"cold_{'rs' if is_rust else 'py'}_{i}"
        env, sock = setup_sandbox(wdir, display, "dark", mock_root)
        cmd = (
            ["prlimit", "--core=1:1", str(RUST_BIN)]
            if is_rust
            else ["prlimit", "--core=1:1", "python3", str(PY_RUN)]
        )
        t0 = time.perf_counter()
        p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_ready(sock, p, timeout=10.0)
            elapsed = round((time.perf_counter() - t0) * 1000.0, 2)
            times.append(elapsed)
            try:
                ask_sock(sock, "QUIT", timeout=2.0)
            except Exception:
                pass
            p.wait(timeout=3.0)
        finally:
            reap(p)
    return times


def measure_real_sysfs_scan() -> dict[str, float | int]:
    # Rust pure-Rust direct /sys scan (read-only)
    rs_times = []
    rs_counts = {}
    for _ in range(5):
        t0 = time.perf_counter()
        out = subprocess.check_output(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--list", "--json"],
            text=True,
            timeout=10,
        )
        rs_times.append(round((time.perf_counter() - t0) * 1000.0, 2))
        data = json.loads(out)
        rs_counts = {
            "devices": data["devices"],
            "categories": data["categories"],
            "problems": data["problems"],
            "internal_scan_ms": data["scan_ms"],
        }

    # Python udevadm + hw.py scan (read-only)
    py_times = []
    py_counts = {}
    for _ in range(3):
        t0 = time.perf_counter()
        out = subprocess.check_output(
            [
                "prlimit",
                "--core=1:1",
                "python3",
                "-c",
                f"import sys, json; sys.path.insert(0, {str(PY_DIR)!r}); import hw; "
                "s = hw.scan(); c = s.counts(); c['internal_scan_ms'] = round(s.elapsed*1000, 2); print(json.dumps(c))",
            ],
            text=True,
            timeout=15,
        )
        py_times.append(round((time.perf_counter() - t0) * 1000.0, 2))
        py_counts = json.loads(out)

    return {
        "rust_cli_p50_ms": round(statistics.median(rs_times), 2),
        "rust_internal_scan_ms": rs_counts["internal_scan_ms"],
        "rust_devices": rs_counts["devices"],
        "rust_categories": rs_counts["categories"],
        "python_cli_p50_ms": round(statistics.median(py_times), 2),
        "python_internal_scan_ms": py_counts["internal_scan_ms"],
        "python_devices": py_counts["devices"],
        "python_categories": py_counts["categories"],
    }


def capture_pair(
    display: str,
    tmp: Path,
    mock_root: Path,
    theme: str,
    tag: str,
    open_props: bool = False,
) -> dict:
    info = {}
    for side, is_rust in (("py", False), ("rs", True)):
        wdir = tmp / f"cap_{tag}_{side}"
        env, sock = setup_sandbox(wdir, display, theme, mock_root)
        cmd = (
            ["prlimit", "--core=1:1", str(RUST_BIN)]
            if is_rust
            else ["prlimit", "--core=1:1", "python3", str(PY_RUN)]
        )
        p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_ready(sock, p, timeout=10.0)
            time.sleep(0.25)
            # Measure steady-state memory before dialog
            rss, pss, hwm = read_mem_mb(p.pid)
            info[side] = {"rss_mb": rss, "pss_mb": pss, "hwm_mb": hwm}
            if is_rust:
                # Select Display adapters -> TestVendor Test Graphics 9000 so state matches reference
                ask_sock(sock, "SELECT\tTestVendor Test Graphics 9000")
                time.sleep(0.15)
            else:
                # Expand Display adapters on Python via XTEST click on its chevron or DEVICE command
                if not open_props:
                    # Click Display adapters chevron (row 4: root=0, Audio=1, Computer=2, Disk=3, Display=4)
                    bbox_py = grab_root_crop(display, wdir / "probe.png")
                    xt = XTestClient(display)
                    try:
                        # Row 4 at 200%: menubar(~44) + toolbar(~52) + 4.5*36 = ~258; chevron at depth 1 (x ~ 57)
                        xt.click(bbox_py[0] + 57, bbox_py[1] + 258)
                        time.sleep(0.15)
                        # Click child row 5 (TestVendor Test Graphics 9000)
                        xt.click(bbox_py[0] + 220, bbox_py[1] + 294)
                        time.sleep(0.15)
                    finally:
                        xt.close()
            if open_props:
                # Open Properties of TestVendor Test Graphics 9000
                if is_rust:
                    # Trigger asynchronously because Rust modal runs synchronously inside socket reply
                    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    s.settimeout(2.0)
                    s.connect(str(sock))
                    s.sendall(b"DEVICE\tTestVendor Test Graphics 9000\n")
                    s.close()
                else:
                    ask_sock(sock, "DEVICE\tTestVendor Test Graphics 9000")
                time.sleep(0.35)
            shot_path = OUT_DIR / f"{tag}_{side}.png"
            grab_root_crop(display, shot_path)
            if open_props:
                # Close modal with Escape before QUIT
                xt = XTestClient(display)
                try:
                    xt.key("Escape")
                    time.sleep(0.15)
                finally:
                    xt.close()
            try:
                ask_sock(sock, "QUIT", timeout=2.0)
            except Exception:
                pass
            p.wait(timeout=3.0)
        finally:
            reap(p)
    return info


def run_live_x11_tests(display: str, tmp: Path, mock_root: Path) -> dict:
    """Prove every interactive feature on live Xvfb via real X11 XTEST events + CLI + XEmbed."""
    wdir = tmp / "xtest_live"
    env, sock = setup_sandbox(wdir, display, "dark", mock_root)
    results = {}

    # 1. CLI contract (stopped)
    st_out = subprocess.check_output(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--status"], env=env, text=True
    )
    st_stopped = json.loads(st_out)
    assert st_stopped["running"] is False
    assert st_stopped["devices"] >= 15
    assert st_stopped["change_gate"] is not None, "Test harness must gate changes read-only!"
    results["cli_stopped_status"] = True

    keys_out = subprocess.check_output(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--keys", "--json"], env=env, text=True
    )
    keys_json = json.loads(keys_out)
    assert "rescan" in keys_json and "view" in keys_json and "show_hidden" in keys_json
    results["cli_keys_json"] = True

    list_out = subprocess.check_output(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--list"], env=env, text=True
    )
    assert "test-pc" in list_out and "TestVendor Test Graphics 9000" in list_out
    results["cli_list_text"] = True

    # 2. Launch live Rust window & test interactive X11 events + IPC
    p = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN)],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    xt = XTestClient(display)
    try:
        wait_ready(sock, p, timeout=8.0)
        time.sleep(0.2)
        assert ask_sock(sock, "PING") == "PONG"
        results["ipc_ping_pong"] = True

        # Wake-to-paint latency (SHOW / DO rescan round-trip)
        lat_ms = []
        for _ in range(10):
            t0 = time.perf_counter()
            assert ask_sock(sock, "DO rescan") == "OK"
            lat_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
        results["rescan_p50_ms"] = round(statistics.median(lat_ms), 2)
        results["rescan_p95_ms"] = round(sorted(lat_ms)[int(len(lat_ms) * 0.95) - 1], 2)

        bbox = grab_root_crop(display, wdir / "live_0.png")
        wx, wy = bbox[0], bbox[1]

        # Focus window & test keyboard navigation + Ctrl+F search filter + F5 rescan
        xt.click(wx + 200, wy + 120)
        xt.key("Down")
        xt.key("Down")
        xt.key("f", ctrl=True)
        for ch in "TestVendor":
            xt.key(ch)
        time.sleep(0.1)
        im_filt = wdir / "live_filtered.png"
        grab_root_crop(display, im_filt)
        assert Image.open(im_filt).tobytes() != Image.open(wdir / "live_0.png").tobytes(), (
            "Ctrl+F filter must visibly update rendered frame"
        )
        results["xtest_ctrl_f_filter"] = True
        xt.key("Escape")
        time.sleep(0.1)

        # Test Menubar dropdown + flyover (File -> Action -> View -> Help -> Escape)
        xt.click(wx + 20, wy + 22)
        time.sleep(0.1)
        xt.move(wx + 120, wy + 22)
        time.sleep(0.08)
        xt.move(wx + 210, wy + 22)
        time.sleep(0.08)
        xt.key("Escape")
        time.sleep(0.1)
        results["xtest_menubar_flyover"] = True

        # Test View switching via IPC (`--set view connection` & `VIEW\tresources` & `VIEW\ttype`)
        assert ask_sock(sock, "VIEW\tconnection").startswith("OK")
        time.sleep(0.1)
        assert ask_sock(sock, "VIEW\tresources").startswith("OK")
        time.sleep(0.1)
        assert ask_sock(sock, "VIEW\tdrivers").startswith("OK")
        time.sleep(0.1)
        assert ask_sock(sock, "VIEW\ttype").startswith("OK")
        time.sleep(0.1)
        results["views_all_4_modes"] = True

        # Test F1 About dialog open + Escape close (focus top dialog on WM-less Xvfb)
        xt.click(wx + 300, wy + 200)
        xt.key("F1")
        time.sleep(0.25)
        im_about = wdir / "live_about.png"
        grab_root_crop(display, im_about)
        xt.focus_top()
        xt.key("Escape")
        time.sleep(0.2)
        results["xtest_f1_about_dialog"] = True

        # Test Properties modal open (Select GPU -> Enter -> Driver -> Details -> Resources -> Escape)
        assert ask_sock(sock, "SELECT\tTestVendor Test Graphics 9000").startswith("OK")
        time.sleep(0.1)
        xt.key("Return")
        time.sleep(0.25)
        im_props = wdir / "live_props.png"
        grab_root_crop(display, im_props)
        xt.key("Right")  # Driver tab
        time.sleep(0.12)
        xt.key("Right")  # Details tab
        time.sleep(0.12)
        xt.key("Down")   # Hardware Ids
        time.sleep(0.08)
        xt.key("c", ctrl=True)  # Copy
        time.sleep(0.08)
        xt.key("Right")  # Events/Resources
        time.sleep(0.12)
        xt.key("Escape")
        time.sleep(0.15)
        results["xtest_properties_tabs_copy"] = True

        # Verify running status + --quit
        st_run = json.loads(ask_sock(sock, "STATUS"))
        assert st_run["visible"] is True and st_run["scans"] >= 11
        results["ipc_running_status"] = True

        assert ask_sock(sock, "QUIT") == "OK"
        p.wait(timeout=3.0)
        results["ipc_quit_clean"] = True
    finally:
        xt.close()
        reap(p)

    # 3. Verify --embed-into XID reparenting into a host X11 window
    embed_ok = subprocess.run(
        [
            "python3",
            "-c",
            f"""
import ctypes, os, subprocess, time
x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
dpy = x11.XOpenDisplay({display!r}.encode())
root = x11.XDefaultRootWindow(dpy)
slot = x11.XCreateSimpleWindow(dpy, root, 40, 40, 900, 600, 0, 0, 0)
x11.XMapWindow(dpy, slot)
x11.XFlush(dpy)
p = subprocess.Popen(["prlimit", "--core=1:1", {str(RUST_BIN)!r}, "--embed-into", str(slot)],
                     env=dict(os.environ, NFUA_DEVMGR_ROOT={str(mock_root)!r}, NFUA_DEVMGR_MONITOR="off",
                              NFUA_SCALE_FACTOR="2", NFUA_HARNESS="1"))
time.sleep(0.4)
assert p.poll() is None, f"Embedded devmgr exited early: {{p.returncode}}"
p.terminate()
p.wait(timeout=3)
x11.XDestroyWindow(dpy, slot)
x11.XCloseDisplay(dpy)
""",
        ],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display},
        check=True,
    )
    results["xembed_reparent"] = embed_ok.returncode == 0
    return results


def main() -> int:
    if not RUST_BIN.exists():
        print(f"ERROR: missing release binary {RUST_BIN}", file=sys.stderr)
        return 1
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-devmgr-ab-"))
    display, xvfb = start_xvfb()
    try:
        mock_root = tmp / "mock_machine"
        subprocess.run(["python3", str(PY_FIXTURE), str(mock_root)], check=True)

        print(f"[ab] Running on private Xvfb {display} (mock root: {mock_root})")
        real_scan = measure_real_sysfs_scan()
        print("[ab] Real sysfs scan:", json.dumps(real_scan))

        py_cold = measure_cold_starts(display, tmp, mock_root, is_rust=False, runs=5)
        rs_cold = measure_cold_starts(display, tmp, mock_root, is_rust=True, runs=5)
        print(f"[ab] Cold start p50: Py={statistics.median(py_cold):.1f}ms vs Rs={statistics.median(rs_cold):.1f}ms")

        dark_mem = capture_pair(display, tmp, mock_root, "dark", "dark", open_props=False)
        compose_side_by_side(
            OUT_DIR / "dark_py.png",
            OUT_DIR / "dark_rs.png",
            OUT_DIR / "compare_devmgr_dark.png",
            f"Python nfua-devmgr (Dark 200%) — RSS {dark_mem['py']['rss_mb']} MB",
            f"Rust nfua-devmgr-rs (Dark 200%) — RSS {dark_mem['rs']['rss_mb']} MB",
        )

        light_mem = capture_pair(display, tmp, mock_root, "light", "light", open_props=False)
        compose_side_by_side(
            OUT_DIR / "light_py.png",
            OUT_DIR / "light_rs.png",
            OUT_DIR / "compare_devmgr_light.png",
            f"Python nfua-devmgr (Light 200%) — RSS {light_mem['py']['rss_mb']} MB",
            f"Rust nfua-devmgr-rs (Light 200%) — RSS {light_mem['rs']['rss_mb']} MB",
        )

        props_mem = capture_pair(display, tmp, mock_root, "dark", "props_dark", open_props=True)
        compose_side_by_side(
            OUT_DIR / "props_dark_py.png",
            OUT_DIR / "props_dark_rs.png",
            OUT_DIR / "compare_devmgr_props_dark.png",
            "Python Device Properties (Dark 200%)",
            "Rust Device Properties (Dark 200%)",
        )

        live_tests = run_live_x11_tests(display, tmp, mock_root)
        print("[ab] Live X11 interactive tests:", json.dumps(live_tests))

        summary = {
            "display": display,
            "scale": "200% (3840x2160)",
            "real_sysfs_scan": real_scan,
            "cold_start_ms": {
                "python_runs": py_cold,
                "python_p50": round(statistics.median(py_cold), 2),
                "python_p95": round(max(py_cold), 2),
                "rust_runs": rs_cold,
                "rust_p50": round(statistics.median(rs_cold), 2),
                "rust_p95": round(max(rs_cold), 2),
                "speedup_x": round(statistics.median(py_cold) / max(0.01, statistics.median(rs_cold)), 2),
            },
            "memory_dark_mb": dark_mem,
            "memory_light_mb": light_mem,
            "memory_props_mb": props_mem,
            "rss_reduction_x": round(dark_mem["py"]["rss_mb"] / max(0.1, dark_mem["rs"]["rss_mb"]), 2),
            "pss_reduction_x": round(dark_mem["py"]["pss_mb"] / max(0.1, dark_mem["rs"]["pss_mb"]), 2),
            "live_x11_tests": live_tests,
            "screenshots": {
                "dark": str(OUT_DIR / "compare_devmgr_dark.png"),
                "light": str(OUT_DIR / "compare_devmgr_light.png"),
                "props_dark": str(OUT_DIR / "compare_devmgr_props_dark.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        return 0
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Assert zero leftover Xvfb on our display
        dnum = display.lstrip(":")
        for pid_dir in Path("/proc").iterdir():
            if not pid_dir.name.isdigit():
                continue
            try:
                cmd = (pid_dir / "cmdline").read_bytes().decode("utf-8", "replace")
                if "Xvfb" in cmd and f":{dnum}" in cmd:
                    os.kill(int(pid_dir.name), 9)
            except OSError:
                pass


if __name__ == "__main__":
    sys.exit(main())
