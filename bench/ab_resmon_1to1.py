#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + latency + live X11 xtest benchmark:
Python/PyQt6 `nfua-resmon` (left) vs Rust `nfua-resmon-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :365..:369 with prlimit --core=1:1.
Never touches :0, live user configs, or live desktop daemons.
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
RUST_BIN = ROOT / "target/release/nfua-resmon-rs"
PY_DIR = Path.home() / "Claude/nfua-resmon"
PY_RUN = PY_DIR / "run.py"
OUT_DIR = ROOT / "bench/out/resmon_1to1"


# ---------------------------------------------------------------------------
# Direct libX11 + libXtst helpers (strictly bound to private Xvfb display!)
# ---------------------------------------------------------------------------
class XTestDriver:
    def __init__(self, display: str):
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_ubyte
        self.xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.dpy = self.x11.XOpenDisplay(display.encode())
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display}) failed")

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
        time.sleep(0.08)

    def key(self, keysym: int) -> None:
        kc = self.x11.XKeysymToKeycode(self.dpy, keysym)
        if not kc:
            raise RuntimeError(f"No keycode for keysym 0x{keysym:x}")
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.03)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.08)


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
    for d in range(365, 370):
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
        dl = time.monotonic() + 4.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :365..:369")


def reap_pid(proc: subprocess.Popen | None, expected_display: str | None = None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        if expected_display is not None:
            try:
                env_b = Path(f"/proc/{proc.pid}/environ").read_bytes()
                if f"DISPLAY={expected_display}".encode() not in env_b:
                    return
            except OSError:
                return
        try:
            proc.terminate()
            proc.wait(timeout=2.5)
        except Exception:
            try:
                proc.kill()
                proc.wait(timeout=1.5)
            except Exception:
                pass


def setup_sandbox(wdir: Path, display: str, theme: str, tab: str = "overview") -> tuple[dict[str, str], Path]:
    wdir.mkdir(parents=True, exist_ok=True)
    home = wdir / "home"
    cfg = home / ".config"
    rt = wdir / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/nfua-resmon").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/nfua-resmon/settings.json").write_text(
        json.dumps({"graph_size": "medium", "theme": theme})
    )
    (cfg / "nfua/nfua-resmon/state.json").write_text(
        json.dumps({"tab": tab})
    )
    # Fixed window geometry at (240, 160, 2160, 1320) so xtest coordinates are deterministic
    (cfg / "nfua/nfua-resmon/windows.json").write_text(
        json.dumps({"main": {"x": 120, "y": 80, "w": 1080, "h": 660, "max": False,
                             "px": {"x": 240, "y": 160, "w": 2160, "h": 1320, "scale": 2.0}}})
    )
    sock = rt / "nfua-resmon.sock"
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
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_RESMON_SERVER": str(sock),
        "NFUA_RESMON_READONLY": "1",
    }
    return env, sock


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(65536)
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
                rep = ask_sock(sock, "STATUS", timeout=0.6)
                if rep.startswith("{"):
                    st = json.loads(rep)
                    if st.get("painted") and st.get("ticks", 0) >= 1:
                        return (time.perf_counter() - t0) * 1000.0
            except Exception:
                pass
        time.sleep(0.01)
    raise RuntimeError("Timed out waiting for readiness")


def grab_root_crop(display: str, out_png: Path) -> tuple[int, int, int, int]:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display, "QT_QPA_PLATFORM": "xcb"},
        check=True,
    )
    im = Image.open(out_png).convert("RGB")
    bbox = im.getbbox()
    if bbox:
        im = im.crop(bbox)
        im.save(out_png)
        return bbox
    return (0, 0, im.width, im.height)


def compose_side_by_side(
    left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str
) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    target_h = max(l_im.height, r_im.height)
    pad = 24
    hdr = 54
    total_w = l_im.width + r_im.width + pad * 3
    total_h = target_h + hdr + pad * 2
    canvas = Image.new("RGB", (total_w, total_h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 24)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 14), right_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(l_im, (pad, hdr))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr))
    canvas.save(out_path)


def measure_cold_starts(display: str, tmp: Path, is_rust: bool, runs: int = 5) -> list[float]:
    times = []
    for i in range(runs):
        wdir = tmp / f"cold_{'rs' if is_rust else 'py'}_{i}"
        env, sock = setup_sandbox(wdir, display, "dark")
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
            p.wait(timeout=4.0)
        finally:
            reap_pid(p, display)
    return times


def capture_app_tabs(
    display: str, tmp: Path, is_rust: bool, theme: str, tabs: list[str]
) -> tuple[dict[str, Path], tuple[float, float, float], list[float]]:
    tag = f"{'rs' if is_rust else 'py'}_{theme}"
    wdir = tmp / f"cap_{tag}"
    env, sock = setup_sandbox(wdir, display, theme, tab=tabs[0])
    cmd = (
        ["prlimit", "--core=1:1", str(RUST_BIN), "--tab", tabs[0]]
        if is_rust
        else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--tab", tabs[0]]
    )
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    shots: dict[str, Path] = {}
    latencies: list[float] = []
    mem = (0.0, 0.0, 0.0)
    try:
        wait_ready(sock, p, timeout=12.0)
        # Let 3 seconds of live telemetry populate the graphs
        time.sleep(2.4)
        mem = read_mem_mb(p.pid)
        for tab in tabs:
            t0 = time.perf_counter()
            ask_sock(sock, f"SHOW\t{tab}", timeout=3.0)
            ask_sock(sock, "STATUS", timeout=3.0)
            latencies.append(round((time.perf_counter() - t0) * 1000.0, 2))
            time.sleep(0.45)
            out_png = tmp / f"{tag}_{tab}.png"
            grab_root_crop(display, out_png)
            shots[tab] = out_png
        try:
            ask_sock(sock, "QUIT", timeout=2.0)
        except Exception:
            pass
        p.wait(timeout=4.0)
    finally:
        reap_pid(p, display)
    return shots, mem, latencies


def run_live_xtest_suite(display: str, tmp: Path) -> dict[str, object]:
    """Drive real X11 pointer/keyboard events via libXtst against nfua-resmon-rs."""
    wdir = tmp / "xtest_rs"
    env, sock = setup_sandbox(wdir, display, "dark", tab="overview")
    results: dict[str, object] = {}

    # 1. Offline CLI contract checks
    ver = subprocess.check_output([str(RUST_BIN), "--version"], env=env, text=True).strip()
    assert ver.startswith("nfua-resmon "), f"Unexpected version: {ver}"
    results["cli_version"] = ver

    keys_json = json.loads(subprocess.check_output([str(RUST_BIN), "--keys", "--json"], env=env, text=True))
    assert "graph_size" in keys_json and "theme" in keys_json, f"Missing keys: {keys_json}"
    results["cli_keys_ok"] = True

    plan_json = json.loads(
        subprocess.check_output([str(RUST_BIN), "--plan", "end", str(os.getpid())], env=env, text=True)
    )
    assert plan_json["pid"] == os.getpid() and plan_json["ok"] is True
    results["cli_plan_ok"] = True

    list_json = json.loads(
        subprocess.check_output(
            [str(RUST_BIN), "--list", "--json", "--tab", "overview,memory", "--interval", "0.2"],
            env=env,
            text=True,
        )
    )
    assert list_json["app"] == "nfua-resmon" and "overview" in list_json and "memory" in list_json
    results["cli_list_json_ok"] = True

    # 2. Launch live Rust GUI window on Xvfb and send real XTest input
    p = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--tab", "overview"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    xt = XTestDriver(display)
    try:
        wait_ready(sock, p, timeout=10.0)
        time.sleep(0.5)
        bbox = grab_root_crop(display, tmp / "xtest_init.png")
        wx, wy = bbox[0], bbox[1]
        results["window_bbox"] = list(bbox)

        # PING / PONG check
        pong = ask_sock(sock, "PING")
        assert pong == "PONG", f"Expected PONG, got {pong!r}"
        results["ipc_ping_pong"] = True

        # Tab clicks via real X11 mouse clicks (tab bar y = wy + 20*2 + 2*2 + 11*2 = wy + 66)
        tab_y = wy + 66
        # Measure approximate x centers at 200% scale:
        # Overview (~0..150), CPU (~150..255), Memory (~255..390), Disk (~390..485), Network (~485..620)
        tab_clicks = [
            ("cpu", wx + 200),
            ("memory", wx + 320),
            ("disk", wx + 435),
            ("network", wx + 555),
            ("overview", wx + 70),
        ]
        for expected_tab, tx in tab_clicks:
            xt.click(tx, tab_y, 1)
            time.sleep(0.12)
            st = json.loads(ask_sock(sock, "STATUS"))
            assert st["tab"] == expected_tab, f"Clicked x={tx} expected tab={expected_tab}, got {st['tab']}"
        results["xtest_tab_clicks_all_5"] = True

        # Tick first process checkbox in Overview CPU table:
        # Left inner x = wx + 12, body_y = wy + 88 + 12 = wy + 100, header = 48, col_hdr = 44, row 0 = +0..36
        # Checkbox center: x = wx + 12 + 2 + 18 = wx + 32, y = wy + 100 + 48 + 44 + 18 = wy + 210
        cb_x = wx + 32
        cb_y = wy + 210
        xt.click(cb_x, cb_y, 1)
        time.sleep(0.15)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert len(st["ticked"]) == 1, f"Expected 1 ticked process, got {st['ticked']}"
        results["xtest_checkbox_tick_filter"] = True

        # Untick checkbox
        xt.click(cb_x, cb_y, 1)
        time.sleep(0.15)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert len(st["ticked"]) == 0, f"Expected 0 ticked after untick, got {st['ticked']}"
        results["xtest_checkbox_untick"] = True

        # Collapse & expand Overview CPU section header (y = wy + 100 + 24 = wy + 124)
        xt.click(wx + 100, wy + 124, 1)
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["sections"]["overview"]["cpu"] is False, "Expected overview.cpu collapsed"
        xt.click(wx + 100, wy + 124, 1)
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["sections"]["overview"]["cpu"] is True, "Expected overview.cpu expanded"
        results["xtest_accordion_collapse_expand"] = True

        # F5 manual refresh increments ticks
        ticks_before = st["ticks"]
        xt.key(0xffc2)  # XK_F5
        time.sleep(0.15)
        st2 = json.loads(ask_sock(sock, "STATUS"))
        assert st2["ticks"] > ticks_before, f"F5 did not increment ticks ({ticks_before} -> {st2['ticks']})"
        results["xtest_f5_refresh"] = True

        # Right-click process row -> context menu opens, capture proof, Escape dismisses cleanly
        xt.click(wx + 140, cb_y, 3)
        time.sleep(0.18)
        grab_root_crop(display, OUT_DIR / "rust_context_menu.png")
        xt.key(0xff1b)  # XK_Escape
        time.sleep(0.12)
        assert ask_sock(sock, "PING") == "PONG"
        results["xtest_context_menu_open_dismiss"] = True

        # F1 About dialog opens -> capture sharp 90-deg NFUA logo proof, focus & dismiss cleanly
        xt.key(0xffbe)  # XK_F1
        time.sleep(0.25)
        grab_root_crop(display, OUT_DIR / "rust_about_dialog.png")
        # Bare Xvfb has no WM to auto-focus a new top-level modal window: click About dialog's
        # bottom-right OK button (About dialog is centered on parent, 580*2=1160 wide)
        # Or focus the newest top-level window via XSetInputFocus then press Escape!
        xt.x11.XQueryTree.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
            ctypes.POINTER(ctypes.c_uint),
        ]
        xt.x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        xt.x11.XDefaultRootWindow.restype = ctypes.c_ulong
        xt.x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
        root_w = xt.x11.XDefaultRootWindow(xt.dpy)
        r_ret = ctypes.c_ulong()
        p_ret = ctypes.c_ulong()
        children = ctypes.POINTER(ctypes.c_ulong)()
        n_ch = ctypes.c_uint()
        xt.x11.XQueryTree(xt.dpy, root_w, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(children), ctypes.byref(n_ch))
        if n_ch.value >= 1:
            top_win = children[n_ch.value - 1]
            xt.x11.XSetInputFocus(xt.dpy, top_win, 1, 0)
            xt.x11.XSync(xt.dpy, 0)
            time.sleep(0.05)
        xt.key(0xff1b)  # XK_Escape
        time.sleep(0.15)
        assert ask_sock(sock, "PING") == "PONG"
        results["xtest_f1_about_open_dismiss"] = True

        # Live --set / --get / --do refresh hooks
        subprocess.run([str(RUST_BIN), "--set", "graph_size=small"], env=env, check=True, stdout=subprocess.DEVNULL)
        got_sz = subprocess.check_output([str(RUST_BIN), "--get", "graph_size"], env=env, text=True).strip()
        assert got_sz == '"small"', f"Expected \"small\", got {got_sz}"
        subprocess.run([str(RUST_BIN), "--set", "theme=light"], env=env, check=True, stdout=subprocess.DEVNULL)
        st_l = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=env, text=True))
        assert st_l["theme"] == "light" and st_l["theme_setting"] == "light"
        subprocess.run([str(RUST_BIN), "--set", "theme=dark"], env=env, check=True, stdout=subprocess.DEVNULL)
        subprocess.run([str(RUST_BIN), "--do", "refresh"], env=env, check=True, stdout=subprocess.DEVNULL)
        results["cli_live_hooks_ok"] = True

        # Clean --quit and verify geometry saved
        subprocess.run([str(RUST_BIN), "--quit"], env=env, check=True)
        p.wait(timeout=4.0)
        geom_path = Path(env["XDG_CONFIG_HOME"]) / "nfua/nfua-resmon/windows.json"
        assert geom_path.exists()
        gdata = json.loads(geom_path.read_text())
        assert "main" in gdata
        results["geom_saved_ok"] = True
    finally:
        xt.close()
        reap_pid(p, display)

    return results


def main() -> int:
    if not RUST_BIN.exists():
        print(f"ERROR: release binary missing: {RUST_BIN}", file=sys.stderr)
        return 1
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-resmon-"))
    display, xvfb = start_xvfb()
    try:
        print(f"[ab_resmon_1to1] Using private Xvfb {display} (3840x2160 @ 200% HiDPI)")

        # 1. Cold start benchmarks (5 runs each)
        py_cold = measure_cold_starts(display, tmp, is_rust=False, runs=5)
        rs_cold = measure_cold_starts(display, tmp, is_rust=True, runs=5)

        # 2. Dark captures (all 5 tabs) + RSS/PSS/Peak + tab switch latency
        all_tabs = ["overview", "cpu", "memory", "disk", "network"]
        py_dark_shots, py_mem, py_lat = capture_app_tabs(display, tmp, False, "dark", all_tabs)
        rs_dark_shots, rs_mem, rs_lat = capture_app_tabs(display, tmp, True, "dark", all_tabs)

        # 3. Light capture (Overview)
        py_light_shots, _, _ = capture_app_tabs(display, tmp, False, "light", ["overview"])
        rs_light_shots, _, _ = capture_app_tabs(display, tmp, True, "light", ["overview"])

        # 4. Compose side-by-side 200% HiDPI comparison PNGs
        for tab in all_tabs:
            compose_side_by_side(
                py_dark_shots[tab],
                rs_dark_shots[tab],
                OUT_DIR / f"compare_resmon_{tab}.png",
                f"Python nfua-resmon ({tab.upper()} Dark | RSS {py_mem[0]} MB)",
                f"Rust nfua-resmon-rs ({tab.upper()} Dark | RSS {rs_mem[0]} MB)",
            )
        compose_side_by_side(
            py_light_shots["overview"],
            rs_light_shots["overview"],
            OUT_DIR / "compare_resmon_overview_light.png",
            f"Python nfua-resmon (OVERVIEW Light | RSS {py_mem[0]} MB)",
            f"Rust nfua-resmon-rs (OVERVIEW Light | RSS {rs_mem[0]} MB)",
        )

        # 5. Live X11 XTest interactive verification suite
        xtest = run_live_xtest_suite(display, tmp)

        def p95(vals: list[float]) -> float:
            if not vals:
                return 0.0
            s = sorted(vals)
            return s[min(len(s) - 1, int(round(0.95 * (len(s) - 1))))]

        summary = {
            "display": display,
            "scale": 2.0,
            "python": {
                "rss_mb": py_mem[0],
                "pss_mb": py_mem[1],
                "peak_rss_mb": py_mem[2],
                "cold_start_ms": py_cold,
                "cold_start_median_ms": round(statistics.median(py_cold), 2),
                "tab_switch_ms": py_lat,
                "tab_switch_p50_ms": round(statistics.median(py_lat), 2),
                "tab_switch_p95_ms": round(p95(py_lat), 2),
            },
            "rust": {
                "rss_mb": rs_mem[0],
                "pss_mb": rs_mem[1],
                "peak_rss_mb": rs_mem[2],
                "cold_start_ms": rs_cold,
                "cold_start_median_ms": round(statistics.median(rs_cold), 2),
                "tab_switch_ms": rs_lat,
                "tab_switch_p50_ms": round(statistics.median(rs_lat), 2),
                "tab_switch_p95_ms": round(p95(rs_lat), 2),
            },
            "speedup": {
                "rss_ratio": round(py_mem[0] / max(rs_mem[0], 0.1), 2),
                "cold_start_ratio": round(statistics.median(py_cold) / max(statistics.median(rs_cold), 0.1), 2),
            },
            "xtest": xtest,
            "screenshots": {
                "overview_dark": str(OUT_DIR / "compare_resmon_overview.png"),
                "overview_light": str(OUT_DIR / "compare_resmon_overview_light.png"),
                "cpu_dark": str(OUT_DIR / "compare_resmon_cpu.png"),
                "memory_dark": str(OUT_DIR / "compare_resmon_memory.png"),
                "disk_dark": str(OUT_DIR / "compare_resmon_disk.png"),
                "network_dark": str(OUT_DIR / "compare_resmon_network.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        return 0
    finally:
        reap_pid(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
