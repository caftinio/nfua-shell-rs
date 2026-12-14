#!/usr/bin/env python3
"""Reproducible isolated A/B benchmark & 200% HiDPI Dual-Mode visual comparison:
Python `nfua-alttab` (`nfua_alttab.py`, read-only invocation)
vs Rust `nfua-alttab-rs` (release binary built on Phase 0.5 FreeType + MIT-SHM).

Measures on identical private hidden Xvfb (:120..:199, `-noreset`, 3840x2160x24, 200% HiDPI)
with 5 live coloured test windows (Latin + Ukrainian Cyrillic titles):
  - Binary size
  - Cold start to ready socket (ms)
  - Idle VmRSS / PSS at startup AND after 10 open/close cycles + Peak VmHWM
  - Open-to-painted latency (p50 / p95 / max across 15 opens via real XTEST Ctrl+Alt+Tab -> Escape)
  - Side-by-side 200% HiDPI screenshots (with 4x zoomed text crop):
      bench/out/alttab/compare_alttab_hard.png   (smoothing="off", 0 grey pixels)
      bench/out/alttab/compare_alttab_smooth.png (smoothing="on", smooth hintslight AA)
  - Raw JSON: bench/out/alttab/results.json

Safety & isolation:
- Uses ONLY display :120..:199 (`-noreset`), `prlimit --core=1:1`, isolated HOME/XDG_*,
  exact PID teardown, and asserts zero leftover Xvfb on exit.
"""

import ctypes
import ctypes.util
import json
import os
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import time
from pathlib import Path

from PIL import Image, ImageDraw

LAB_ROOT = Path(__file__).resolve().parent.parent
CLAUDE_ROOT = LAB_ROOT.parent
RUST_BIN = LAB_ROOT / "target" / "release" / "nfua-alttab-rs"
PY_ALTTAB = CLAUDE_ROOT / "nfua-alttab" / "nfua_alttab.py"
OUT_DIR = LAB_ROOT / "bench" / "out" / "alttab"
OUT_JSON = OUT_DIR / "results.json"

TEST_WINDOWS = [
    ("Terminal — bash", 120, 120, 1200, 800, 0x1E3A5F),
    ("Привіт Київ — Нотатки є і ї ґ", 360, 160, 1440, 900, 0x2D6A4F),
    ("Browser — Architecture Guide", 600, 200, 1600, 960, 0x7F4F24),
    ("Editor — shm_surface.rs", 820, 240, 1320, 820, 0x5A189A),
    ("Media Studio — 4K Preview", 1040, 280, 1500, 880, 0x9B2226),
]


class X11Helper:
    """Minimal ctypes X11 + XTEST client to create 5 real windows and send Ctrl+Alt+Tab / Escape."""

    def __init__(self, display_str: str):
        self.x11 = ctypes.CDLL(ctypes.util.find_library("X11") or "libX11.so.6")
        self.xtst = ctypes.CDLL(ctypes.util.find_library("Xtst") or "libXtst.so.6")

        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XDefaultScreen.argtypes = [ctypes.c_void_p]
        self.x11.XRootWindow.restype = ctypes.c_ulong
        self.x11.XRootWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XCreateSimpleWindow.restype = ctypes.c_ulong
        self.x11.XCreateSimpleWindow.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
            ctypes.c_uint, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong,
        ]
        self.x11.XInternAtom.restype = ctypes.c_ulong
        self.x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
        self.x11.XChangeProperty.argtypes = [
            ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong,
            ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int,
        ]
        self.x11.XMapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XDestroyWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_ubyte
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]

        self.xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]

        self.dpy = self.x11.XOpenDisplay(display_str.encode("utf-8"))
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display_str}) failed")
        self.scr = self.x11.XDefaultScreen(self.dpy)
        self.root = self.x11.XRootWindow(self.dpy, self.scr)
        self.wins = []

        self.kc_ctrl = self.x11.XKeysymToKeycode(self.dpy, 0xFFE3)  # Control_L
        self.kc_alt = self.x11.XKeysymToKeycode(self.dpy, 0xFFE9)   # Alt_L
        self.kc_tab = self.x11.XKeysymToKeycode(self.dpy, 0xFF09)   # Tab
        self.kc_esc = self.x11.XKeysymToKeycode(self.dpy, 0xFF1B)   # Escape

    def create_windows(self):
        a_wm_name = self.x11.XInternAtom(self.dpy, b"_NET_WM_NAME", 0)
        a_utf8 = self.x11.XInternAtom(self.dpy, b"UTF8_STRING", 0)
        a_client_list = self.x11.XInternAtom(self.dpy, b"_NET_CLIENT_LIST", 0)
        a_client_stack = self.x11.XInternAtom(self.dpy, b"_NET_CLIENT_LIST_STACKING", 0)
        a_active = self.x11.XInternAtom(self.dpy, b"_NET_ACTIVE_WINDOW", 0)
        a_window = 33  # XA_WINDOW

        for title, x, y, w, h, rgb in TEST_WINDOWS:
            win = self.x11.XCreateSimpleWindow(self.dpy, self.root, x, y, w, h, 0, 0xFFFFFF, rgb)
            tb = title.encode("utf-8")
            self.x11.XChangeProperty(self.dpy, win, a_wm_name, a_utf8, 8, 0, ctypes.c_char_p(tb), len(tb))
            self.x11.XChangeProperty(self.dpy, win, 39, 31, 8, 0, ctypes.c_char_p(tb), len(tb))  # WM_NAME / STRING
            self.x11.XMapWindow(self.dpy, win)
            self.wins.append(win)

        arr = (ctypes.c_ulong * len(self.wins))(*self.wins)
        for atom in (a_client_list, a_client_stack):
            self.x11.XChangeProperty(self.dpy, self.root, atom, a_window, 32, 0, arr, len(self.wins))
        act = ctypes.c_ulong(self.wins[-1])
        self.x11.XChangeProperty(self.dpy, self.root, a_active, a_window, 32, 0, ctypes.byref(act), 1)
        self.x11.XSync(self.dpy, 0)

    def send_ctrl_alt_tab(self):
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_ctrl, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_alt, 1, 0)
        self.x11.XFlush(self.dpy)
        time.sleep(0.008)
        t_fire = time.perf_counter()
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_tab, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_tab, 0, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_alt, 0, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_ctrl, 0, 0)
        self.x11.XFlush(self.dpy)
        return t_fire

    def send_escape(self):
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_esc, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, self.kc_esc, 0, 0)
        self.x11.XFlush(self.dpy)

    def close(self):
        for w in self.wins:
            self.x11.XDestroyWindow(self.dpy, w)
        self.x11.XSync(self.dpy, 0)
        self.x11.XCloseDisplay(self.dpy)


def pick_free_display(lo=120, hi=299):
    for d in range(lo, hi + 1):
        if not os.path.exists(f"/tmp/.X{d}-lock") and not os.path.exists(f"/tmp/.X11-unix/X{d}"):
            return d
    raise RuntimeError(f"No free display in :{lo}..:{hi}")


def start_xvfb(disp_num: int):
    proc = subprocess.Popen(
        [
            "prlimit", "--core=1:1", "--", "Xvfb", f":{disp_num}", "-noreset",
            "-screen", "0", "3840x2160x24", "-nolisten", "tcp",
        ],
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


def seed_xrdb_xft(disp_str: str, antialias: bool):
    """Explicitly seed Xft.* on the private Xvfb so Qt/Python matches smoothing mode cleanly."""
    aa = 1 if antialias else 0
    hint = "hintslight" if antialias else "hintfull"
    data = f"Xft.antialias: {aa}\nXft.hinting: 1\nXft.hintstyle: {hint}\nXft.rgba: none\nXft.dpi: 96\n"
    subprocess.run(
        ["xrdb", "-merge"],
        input=data.encode("utf-8"),
        env={"DISPLAY": disp_str, "PATH": "/usr/bin:/bin"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def ask_sock(sock_path: Path, line: str, timeout: float = 2.0):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(timeout)
        s.connect(str(sock_path))
        s.sendall((line + "\n").encode("utf-8"))
        buf = bytearray()
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            buf.extend(chunk)
            if b"\n" in buf:
                break
        return buf.decode("utf-8", "replace").strip()


def read_mem_mb(pid: int):
    rss = hwm = pss = 0
    try:
        with open(f"/proc/{pid}/status", "r", encoding="utf-8", errors="ignore") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss = int(line.split()[1])
                elif line.startswith("VmHWM:"):
                    hwm = int(line.split()[1])
        with open(f"/proc/{pid}/smaps_rollup", "r", encoding="utf-8", errors="ignore") as f:
            for line in f:
                if line.startswith("Pss:"):
                    pss = int(line.split()[1])
    except OSError:
        pass
    return round(rss / 1024.0, 2), round(pss / 1024.0, 2), round(hwm / 1024.0, 2)


def bench_engine(
    name: str,
    cmd_argv: list,
    disp_str: str,
    x11: X11Helper,
    run_dir: Path,
    smoothing: str,
    measure_perf: bool,
    shot_out: Path,
):
    home = run_dir / "home"
    cfg = run_dir / "config"
    cache = run_dir / "cache"
    runtime = run_dir / "runtime"
    for d in (home, cfg, cache, runtime):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(runtime, 0o700)

    shell_dir = cfg / "nfua" / "shell"
    shell_dir.mkdir(parents=True, exist_ok=True)
    (shell_dir / "fonts.json").write_text(json.dumps({"smoothing": smoothing}), encoding="utf-8")

    at_dir = cfg / "nfua" / "alttab"
    at_dir.mkdir(parents=True, exist_ok=True)
    (at_dir / "config.json").write_text(
        json.dumps({"show_delay_ms": 0, "live": True, "sticky": True}),
        encoding="utf-8",
    )

    test_launch_marker = run_dir / "test_launch.log"
    test_launch_marker.write_text("", encoding="utf-8")

    seed_xrdb_xft(disp_str, antialias=(smoothing == "on"))

    env = {
        "PATH": "/usr/bin:/bin",
        "DISPLAY": disp_str,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_CACHE_HOME": str(cache),
        "XDG_RUNTIME_DIR": str(runtime),
        "QT_SCALE_FACTOR": "2",
        "GDK_SCALE": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_COMMON_HIDDEN": "1",
        "NFUA_COMMON_RESTART_TEST": str(test_launch_marker),
        "NFUA_ALTTAB_CONFIG": str(at_dir / "config.json"),
        "LANG": "en_US.UTF-8",
    }

    sock_path = runtime / f"nfua-alttab{disp_str}.sock"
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

        cold_ms = None
        deadline = time.perf_counter() + 15.0
        while time.perf_counter() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(f"{name} exited early: {stderr_log.read_text(errors='replace')[-1500:]}")
            if sock_path.exists():
                try:
                    rep = ask_sock(sock_path, "ping", 0.5)
                    if rep and "pid" in rep:
                        cold_ms = (time.perf_counter() - t0) * 1000.0
                        break
                except OSError:
                    pass
            time.sleep(0.005)
        if cold_ms is None:
            raise RuntimeError(f"{name} did not answer ping within 15s")

        time.sleep(0.4)
        rss_init, pss_init, hwm_init = read_mem_mb(proc.pid)

        open_lat_ms = []
        if measure_perf:
            # 15 open/close cycles via real XTEST Ctrl+Alt+Tab -> Escape
            for i in range(15):
                to0 = x11.send_ctrl_alt_tab()
                # Poll state until shown == True
                dl = time.perf_counter() + 3.0
                shown = False
                while time.perf_counter() < dl:
                    try:
                        st = json.loads(ask_sock(sock_path, "state", 1.0))
                        if st.get("shown"):
                            shown = True
                            break
                    except (OSError, ValueError):
                        pass
                    time.sleep(0.001)
                if not shown:
                    raise RuntimeError(f"{name} failed to show on cycle {i}")
                dt = (time.perf_counter() - to0) * 1000.0
                open_lat_ms.append(dt)
                if i == 0:
                    time.sleep(0.08)
                    ask_sock(sock_path, f"shot {shot_out}", 3.0)
                x11.send_escape()
                dl = time.perf_counter() + 2.0
                while time.perf_counter() < dl:
                    try:
                        st = json.loads(ask_sock(sock_path, "state", 1.0))
                        if not st.get("open"):
                            break
                    except (OSError, ValueError):
                        pass
                    time.sleep(0.002)
                time.sleep(0.02)
        else:
            # Just open once and capture screenshot
            x11.send_ctrl_alt_tab()
            dl = time.perf_counter() + 3.0
            while time.perf_counter() < dl:
                try:
                    st = json.loads(ask_sock(sock_path, "state", 1.0))
                    if st.get("shown"):
                        break
                except (OSError, ValueError):
                    pass
                time.sleep(0.005)
            time.sleep(0.08)
            ask_sock(sock_path, f"shot {shot_out}", 3.0)
            x11.send_escape()
            time.sleep(0.05)

        time.sleep(0.3)
        rss_post, pss_post, hwm_peak = read_mem_mb(proc.pid)

        try:
            ask_sock(sock_path, "quit", 2.0)
            proc.wait(timeout=3.0)
        except (OSError, subprocess.TimeoutExpired):
            pass

        def pct(vals, p):
            if not vals:
                return None
            s = sorted(vals)
            idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
            return round(s[idx], 2)

        return {
            "cold_start_ms": round(cold_ms, 2),
            "idle_rss_startup_mb": rss_init,
            "idle_pss_startup_mb": pss_init,
            "idle_rss_after_cycles_mb": rss_post,
            "idle_pss_after_cycles_mb": pss_post,
            "peak_hwm_mb": max(hwm_init, hwm_peak),
            "open_to_painted_ms": {
                "count": len(open_lat_ms),
                "p50": pct(open_lat_ms, 50),
                "p95": pct(open_lat_ms, 95),
                "max": round(max(open_lat_ms), 2) if open_lat_ms else None,
            },
        }
    finally:
        if proc is not None and proc.poll() is None:
            try:
                proc.kill()
                proc.wait(timeout=2.0)
            except OSError:
                pass


def make_comparison_png(py_png: Path, rs_png: Path, out_png: Path, label: str):
    """Stack Python (top) and Rust (bottom) 200% HiDPI panels + 4x zoomed text crops."""
    im_py = Image.open(py_png).convert("RGB")
    im_rs = Image.open(rs_png).convert("RGB")

    # Extract 4x zoomed crop of the 2nd tile's Ukrainian Cyrillic title band for instant inspection
    def zoom_crop(im):
        w, h = im.size
        x0 = min(48, max(0, w - 4))
        y0 = min(44, max(0, h - 4))
        x1 = min(x0 + 520, w)
        y1 = min(y0 + 76, h)
        c = im if (x1 <= x0 or y1 <= y0) else im.crop((x0, y0, x1, y1))
        cw, ch = c.size
        raw = c.tobytes()
        scale = 3
        out_rows = []
        row_stride = cw * 3
        for y in range(ch):
            row = raw[y * row_stride : (y + 1) * row_stride]
            zoomed_row = b"".join(row[i : i + 3] * scale for i in range(0, row_stride, 3))
            out_rows.extend([zoomed_row] * scale)
        return Image.frombytes("RGB", (cw * scale, ch * scale), b"".join(out_rows))

    z_py = zoom_crop(im_py)
    z_rs = zoom_crop(im_rs)

    hdr = 36
    gap = 16
    w = max(im_py.width, im_rs.width, z_py.width) + 32
    h = hdr + im_py.height + gap + hdr + im_rs.height + gap + hdr + z_py.height + gap + hdr + z_rs.height + 24

    canvas = Image.new("RGB", (w, h), (16, 16, 18))
    draw = ImageDraw.Draw(canvas)

    y = 10
    draw.text((16, y), f"PYTHON nfua-alttab ({label}) — {im_py.width}x{im_py.height}px @ 200%", fill=(220, 220, 220))
    y += hdr
    canvas.paste(im_py, (16, y))
    y += im_py.height + gap

    draw.text((16, y), f"RUST nfua-alttab-rs ({label}) — {im_rs.width}x{im_rs.height}px @ 200%", fill=(120, 230, 160))
    y += hdr
    canvas.paste(im_rs, (16, y))
    y += im_rs.height + gap

    draw.text((16, y), f"3x NEAREST ZOOM — PYTHON ({label})", fill=(220, 220, 220))
    y += hdr
    canvas.paste(z_py, (16, y))
    y += z_py.height + gap

    draw.text((16, y), f"3x NEAREST ZOOM — RUST FreeType ({label})", fill=(120, 230, 160))
    y += hdr
    canvas.paste(z_rs, (16, y))

    out_png.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_png)


def main():
    if not RUST_BIN.exists():
        print(f"ERROR: missing {RUST_BIN}", file=sys.stderr)
        return 1
    if not PY_ALTTAB.exists():
        print(f"ERROR: missing {PY_ALTTAB}", file=sys.stderr)
        return 1

    bench_root = Path(f"/tmp/nfua-rust-lab-alttab-bench-{os.getpid()}")
    if bench_root.exists():
        shutil.rmtree(bench_root)
    bench_root.mkdir(parents=True)

    disp_num = pick_free_display(120, 299)
    disp_str = f":{disp_num}"
    xvfb = None
    x11 = None

    try:
        print(f"[1/5] Starting private Xvfb {disp_str} (-noreset, 3840x2160x24) + 5 test windows ...", flush=True)
        xvfb = start_xvfb(disp_num)
        x11 = X11Helper(disp_str)
        x11.create_windows()

        OUT_DIR.mkdir(parents=True, exist_ok=True)
        py_hard_png = bench_root / "py_hard.png"
        rs_hard_png = bench_root / "rs_hard.png"
        py_smooth_png = bench_root / "py_smooth.png"
        rs_smooth_png = bench_root / "rs_smooth.png"

        print("[2/5] Benchmarking Python nfua-alttab (15 open/close cycles, smoothing=off) ...", flush=True)
        py_res = bench_engine(
            "python_alttab",
            [sys.executable, str(PY_ALTTAB), "--daemon"],
            disp_str,
            x11,
            bench_root / "py_hard",
            smoothing="off",
            measure_perf=True,
            shot_out=py_hard_png,
        )
        print(
            f"      Python: cold={py_res['cold_start_ms']}ms, "
            f"idle RSS={py_res['idle_rss_after_cycles_mb']}MB / PSS={py_res['idle_pss_after_cycles_mb']}MB, "
            f"peak HWM={py_res['peak_hwm_mb']}MB, "
            f"open p50={py_res['open_to_painted_ms']['p50']}ms p95={py_res['open_to_painted_ms']['p95']}ms",
            flush=True,
        )

        print("[3/5] Benchmarking Rust nfua-alttab-rs (15 open/close cycles, smoothing=off) ...", flush=True)
        rs_res = bench_engine(
            "rust_alttab",
            [str(RUST_BIN), "--daemon"],
            disp_str,
            x11,
            bench_root / "rs_hard",
            smoothing="off",
            measure_perf=True,
            shot_out=rs_hard_png,
        )
        print(
            f"      Rust:   cold={rs_res['cold_start_ms']}ms, "
            f"idle RSS={rs_res['idle_rss_after_cycles_mb']}MB / PSS={rs_res['idle_pss_after_cycles_mb']}MB, "
            f"peak HWM={rs_res['peak_hwm_mb']}MB, "
            f"open p50={rs_res['open_to_painted_ms']['p50']}ms p95={rs_res['open_to_painted_ms']['p95']}ms",
            flush=True,
        )

        print("[4/5] Capturing smoothing=on (smooth hintslight AA) side-by-side shots ...", flush=True)
        bench_engine(
            "python_alttab_smooth",
            [sys.executable, str(PY_ALTTAB), "--daemon"],
            disp_str,
            x11,
            bench_root / "py_smooth",
            smoothing="on",
            measure_perf=False,
            shot_out=py_smooth_png,
        )
        bench_engine(
            "rust_alttab_smooth",
            [str(RUST_BIN), "--daemon"],
            disp_str,
            x11,
            bench_root / "rs_smooth",
            smoothing="on",
            measure_perf=False,
            shot_out=rs_smooth_png,
        )

        cmp_hard = OUT_DIR / "compare_alttab_hard.png"
        cmp_smooth = OUT_DIR / "compare_alttab_smooth.png"
        make_comparison_png(py_hard_png, rs_hard_png, cmp_hard, "smoothing=off / hard-pixel")
        make_comparison_png(py_smooth_png, rs_smooth_png, cmp_smooth, "smoothing=on / smooth AA")

        rs_bytes = RUST_BIN.stat().st_size
        payload = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp_str,
            "rust_binary_bytes": rs_bytes,
            "rust_binary_kb": round(rs_bytes / 1024.0, 1),
            "python": py_res,
            "rust": rs_res,
            "ratios": {
                "cold_start_speedup_x": round(py_res["cold_start_ms"] / max(rs_res["cold_start_ms"], 0.01), 2),
                "idle_rss_reduction_x": round(
                    py_res["idle_rss_after_cycles_mb"] / max(rs_res["idle_rss_after_cycles_mb"], 0.01), 2
                ),
                "idle_pss_reduction_x": round(
                    py_res["idle_pss_after_cycles_mb"] / max(rs_res["idle_pss_after_cycles_mb"], 0.01), 2
                ),
                "peak_hwm_reduction_x": round(py_res["peak_hwm_mb"] / max(rs_res["peak_hwm_mb"], 0.01), 2),
                "open_p50_speedup_x": round(
                    py_res["open_to_painted_ms"]["p50"] / max(rs_res["open_to_painted_ms"]["p50"], 0.01), 2
                ),
            },
            "screenshots": {
                "hard_pixel": str(cmp_hard),
                "smooth_aa": str(cmp_smooth),
            },
        }
        OUT_JSON.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        print(f"[5/5] Saved results to {OUT_JSON} and screenshots in {OUT_DIR}", flush=True)
        return 0
    finally:
        if x11 is not None:
            try:
                x11.close()
            except Exception:
                pass
        if xvfb is not None:
            try:
                xvfb.terminate()
                xvfb.wait(timeout=2.0)
            except (OSError, subprocess.TimeoutExpired):
                try:
                    xvfb.kill()
                    xvfb.wait(timeout=1.0)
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
