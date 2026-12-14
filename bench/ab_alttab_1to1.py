#!/usr/bin/env python3
"""Reproducible 1:1 A/B benchmark & 200% HiDPI visual parity verification:
Python `nfua-alttab` (`nfua_alttab.py`, read-only invocation)
vs Rust `nfua-alttab-rs` (release binary).

Runs strictly on private hidden Xvfb (:255..:259, `-noreset`, 3840x2160x24, 200% HiDPI)
with 4 live coloured test windows (Latin + Ukrainian Cyrillic titles) and 2 virtual desktops.

Outputs:
  - bench/out/alttab_1to1/compare_alttab_dark.png   (Python vs Rust: Alt+Tab Dark + hover X + 3x text zoom + Task View Dark)
  - bench/out/alttab_1to1/compare_alttab_light.png  (Python vs Rust: Alt+Tab + Task View Light)
  - bench/out/alttab_1to1/results.json
"""

from __future__ import annotations

import ctypes
import ctypes.util
import json
import os
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path

from PIL import Image, ImageDraw

LAB_ROOT = Path(__file__).resolve().parent.parent
CLAUDE_ROOT = LAB_ROOT.parent
RUST_BIN = LAB_ROOT / "target" / "release" / "nfua-alttab-rs"
PY_ALTTAB = CLAUDE_ROOT / "nfua-alttab" / "nfua_alttab.py"
OUT_DIR = LAB_ROOT / "bench" / "out" / "alttab_1to1"
OUT_JSON = OUT_DIR / "results.json"

TEST_WINDOWS = [
    ("Terminal — bash", 120, 120, 1200, 800, 0x1E3A5F),
    ("Привіт Київ — Нотатки є і ї ґ", 360, 160, 1440, 900, 0x2D6A4F),
    ("Browser — Architecture Guide", 600, 200, 1600, 960, 0x7F4F24),
    ("Editor — main.rs", 820, 240, 1320, 820, 0x5A189A),
]


class X11Helper:
    """Minimal ctypes X11 + XTEST client to create 4 real windows + 2 desktops and send XTEST input."""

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
        self.xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]

        self.dpy = self.x11.XOpenDisplay(display_str.encode("utf-8"))
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display_str}) failed")
        self.scr = self.x11.XDefaultScreen(self.dpy)
        self.root = self.x11.XRootWindow(self.dpy, self.scr)
        self.wins: list[int] = []

        self.kc_ctrl = self.x11.XKeysymToKeycode(self.dpy, 0xFFE3)
        self.kc_alt = self.x11.XKeysymToKeycode(self.dpy, 0xFFE9)
        self.kc_tab = self.x11.XKeysymToKeycode(self.dpy, 0xFF09)
        self.kc_esc = self.x11.XKeysymToKeycode(self.dpy, 0xFF1B)

    def create_windows(self):
        a_wm_name = self.x11.XInternAtom(self.dpy, b"_NET_WM_NAME", 0)
        a_utf8 = self.x11.XInternAtom(self.dpy, b"UTF8_STRING", 0)
        a_client_list = self.x11.XInternAtom(self.dpy, b"_NET_CLIENT_LIST", 0)
        a_client_stack = self.x11.XInternAtom(self.dpy, b"_NET_CLIENT_LIST_STACKING", 0)
        a_active = self.x11.XInternAtom(self.dpy, b"_NET_ACTIVE_WINDOW", 0)
        a_num_desks = self.x11.XInternAtom(self.dpy, b"_NET_NUMBER_OF_DESKTOPS", 0)
        a_cur_desk = self.x11.XInternAtom(self.dpy, b"_NET_CURRENT_DESKTOP", 0)
        a_wm_desk = self.x11.XInternAtom(self.dpy, b"_NET_WM_DESKTOP", 0)

        c2 = ctypes.c_ulong(2)
        c0 = ctypes.c_ulong(0)
        self.x11.XChangeProperty(self.dpy, self.root, a_num_desks, 6, 32, 0, ctypes.byref(c2), 1)
        self.x11.XChangeProperty(self.dpy, self.root, a_cur_desk, 6, 32, 0, ctypes.byref(c0), 1)

        for title, x, y, w, h, rgb in TEST_WINDOWS:
            win = self.x11.XCreateSimpleWindow(self.dpy, self.root, x, y, w, h, 0, 0xFFFFFF, rgb)
            tb = title.encode("utf-8")
            self.x11.XChangeProperty(self.dpy, win, a_wm_name, a_utf8, 8, 0, ctypes.c_char_p(tb), len(tb))
            self.x11.XChangeProperty(self.dpy, win, 39, 31, 8, 0, ctypes.c_char_p(tb), len(tb))
            self.x11.XChangeProperty(self.dpy, win, a_wm_desk, 6, 32, 0, ctypes.byref(c0), 1)
            self.x11.XMapWindow(self.dpy, win)
            self.wins.append(win)

        arr = (ctypes.c_ulong * len(self.wins))(*self.wins)
        for atom in (a_client_list, a_client_stack):
            self.x11.XChangeProperty(self.dpy, self.root, atom, 33, 32, 0, arr, len(self.wins))
        act = ctypes.c_ulong(self.wins[-1])
        self.x11.XChangeProperty(self.dpy, self.root, a_active, 33, 32, 0, ctypes.byref(act), 1)
        self.x11.XSync(self.dpy, 0)

    def move_pointer(self, x: int, y: int):
        self.xtst.XTestFakeMotionEvent(self.dpy, -1, int(x), int(y), 0)
        self.x11.XFlush(self.dpy)

    def send_ctrl_alt_tab(self) -> float:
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


def pick_free_display(lo=255, hi=259) -> int:
    for d in range(lo, hi + 1):
        if not os.path.exists(f"/tmp/.X{d}-lock") and not os.path.exists(f"/tmp/.X11-unix/X{d}"):
            return d
    raise RuntimeError(f"No free display in :{lo}..:{hi}")


def start_xvfb(disp_num: int) -> subprocess.Popen:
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


def seed_xrdb_xft(disp_str: str):
    data = "Xft.antialias: 0\nXft.hinting: 1\nXft.hintstyle: hintfull\nXft.rgba: none\nXft.dpi: 96\n"
    subprocess.run(
        ["xrdb", "-merge"],
        input=data.encode("utf-8"),
        env={"DISPLAY": disp_str, "PATH": "/usr/bin:/bin"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def ask_sock(sock_path: Path, line: str, timeout: float = 2.5) -> str:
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


def read_mem_mb(pid: int) -> tuple[float, float, float]:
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
    cmd_argv: list[str],
    disp_str: str,
    x11: X11Helper,
    run_dir: Path,
    theme_mode: str,
    measure_perf: bool,
    alttab_shot: Path,
    tv_shot: Path,
) -> dict:
    home = run_dir / "home"
    cfg = run_dir / "config"
    cache = run_dir / "cache"
    runtime = run_dir / "runtime"
    for d in (home, cfg, cache, runtime):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(runtime, 0o700)

    shell_dir = cfg / "nfua" / "shell"
    shell_dir.mkdir(parents=True, exist_ok=True)
    (shell_dir / "fonts.json").write_text(json.dumps({"smoothing": "off"}), encoding="utf-8")
    (shell_dir / "theme.json").write_text(
        json.dumps({"apps": theme_mode, "shell": theme_mode, "accent": "#0078d7"}),
        encoding="utf-8",
    )

    at_dir = cfg / "nfua" / "alttab"
    at_dir.mkdir(parents=True, exist_ok=True)
    (at_dir / "config.json").write_text(
        json.dumps({"show_delay_ms": 0, "live": True, "sticky": True}),
        encoding="utf-8",
    )

    test_launch_marker = run_dir / "test_launch.log"
    test_launch_marker.write_text("", encoding="utf-8")

    seed_xrdb_xft(disp_str)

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
        "NFUA_SHELL_THEME": f"{theme_mode}:{theme_mode}",
        "LANG": "en_US.UTF-8",
    }

    sock_path = runtime / f"nfua-alttab{disp_str}.sock"
    stderr_log = run_dir / "stderr.log"
    proc = None
    try:
        x11.move_pointer(40, 40)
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
            time.sleep(0.004)
        if cold_ms is None:
            raise RuntimeError(f"{name} did not answer ping within 15s")

        time.sleep(0.35)
        rss_init, pss_init, hwm_init = read_mem_mb(proc.pid)

        open_lat_ms: list[float] = []
        cycles = 15 if measure_perf else 1
        panel_rect = None
        for i in range(cycles):
            x11.move_pointer(40, 40)
            to0 = x11.send_ctrl_alt_tab()
            dl = time.perf_counter() + 3.0
            st = None
            while time.perf_counter() < dl:
                try:
                    cur = json.loads(ask_sock(sock_path, "state", 1.0))
                    if cur.get("shown"):
                        st = cur
                        break
                except (OSError, ValueError):
                    pass
                time.sleep(0.001)
            if st is None:
                raise RuntimeError(f"{name} failed to show on cycle {i}")
            dt = (time.perf_counter() - to0) * 1000.0
            if measure_perf:
                open_lat_ms.append(dt)
            if i == 0:
                panel_rect = st.get("panel")
                time.sleep(0.15)
                # Hover pointer onto tile 2's close button so shot proves exact hover + red close X!
                tiles = st.get("tiles") or []
                if len(tiles) >= 3 and "close" in tiles[2]:
                    cbox = tiles[2]["close"]
                    x11.move_pointer(int(cbox[0] + cbox[2] / 2), int(cbox[1] + cbox[3] / 2))
                    time.sleep(0.08)
                ask_sock(sock_path, f"shot {alttab_shot}", 3.0)
            x11.send_escape()
            dl = time.perf_counter() + 2.0
            while time.perf_counter() < dl:
                try:
                    cur = json.loads(ask_sock(sock_path, "state", 1.0))
                    if not cur.get("open"):
                        break
                except (OSError, ValueError):
                    pass
                time.sleep(0.002)
            time.sleep(0.015)

        # Capture Task View screenshot in the active theme_mode (dark / light)
        x11.move_pointer(40, 40)
        ask_sock(sock_path, "taskview", 3.0)
        time.sleep(0.20)
        ask_sock(sock_path, f"tvshot {tv_shot}", 3.0)
        ask_sock(sock_path, "taskview", 3.0)
        time.sleep(0.25)

        rss_post, pss_post, hwm_peak = read_mem_mb(proc.pid)

        try:
            ask_sock(sock_path, "quit", 2.0)
            proc.wait(timeout=3.0)
        except (OSError, subprocess.TimeoutExpired):
            pass

        def pct(vals: list[float], p: float):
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
            "panel_rect": panel_rect,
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


def make_1to1_proof(
    py_at: Path,
    rs_at: Path,
    py_tv: Path,
    rs_tv: Path,
    out_png: Path,
    mode_label: str,
):
    """Build a crisp 200% HiDPI proof sheet comparing Python vs Rust for BOTH Alt+Tab and Task View."""
    im_py_at = Image.open(py_at).convert("RGB")
    im_rs_at = Image.open(rs_at).convert("RGB")
    im_py_tv = Image.open(py_tv).convert("RGB")
    im_rs_tv = Image.open(rs_tv).convert("RGB")

    # Scale Task View cleanly to half-width side-by-side so full proof fits cleanly at 2568px width
    tv_w = (max(im_py_at.width, im_rs_at.width) - 24) // 2
    tv_h = max(1, round(im_py_tv.height * (tv_w / im_py_tv.width)))
    im_py_tv_s = im_py_tv.resize((tv_w, tv_h), Image.Resampling.LANCZOS)
    im_rs_tv_s = im_rs_tv.resize((tv_w, tv_h), Image.Resampling.LANCZOS)

    # 2x nearest zoom crop of tile 2 (Cyrillic title + hover close X) without PIL NEAREST bug
    def zoom_tile2(im: Image.Image) -> Image.Image:
        w, h = im.size
        x0 = min(1290, max(0, w - 4))
        y0 = min(44, max(0, h - 4))
        x1 = min(x0 + 640, w)
        y1 = min(y0 + 76, h)
        c = im.crop((x0, y0, x1, y1))
        cw, ch = c.size
        raw = c.tobytes()
        scale = 2
        row_stride = cw * 3
        out_rows = []
        for row_y in range(ch):
            row = raw[row_y * row_stride : (row_y + 1) * row_stride]
            zrow = b"".join(row[i : i + 3] * scale for i in range(0, row_stride, 3))
            out_rows.extend([zrow] * scale)
        return Image.frombytes("RGB", (cw * scale, ch * scale), b"".join(out_rows))

    z_py = zoom_tile2(im_py_at)
    z_rs = zoom_tile2(im_rs_at)

    hdr = 34
    gap = 16
    w = max(im_py_at.width, im_rs_at.width, z_py.width + z_rs.width + 24) + 32
    h = (
        hdr + im_py_at.height + gap
        + hdr + im_rs_at.height + gap
        + hdr + max(z_py.height, z_rs.height) + gap
        + hdr + tv_h + 24
    )

    canvas = Image.new("RGB", (w, h), (16, 16, 18))
    draw = ImageDraw.Draw(canvas)

    y = 10
    draw.text((16, y), f"PYTHON nfua-alttab Alt+Tab ({mode_label}) — {im_py_at.width}x{im_py_at.height}px @ 200%", fill=(225, 225, 225))
    y += hdr
    canvas.paste(im_py_at, (16, y))
    y += im_py_at.height + gap

    draw.text((16, y), f"RUST nfua-alttab-rs Alt+Tab ({mode_label}) — {im_rs_at.width}x{im_rs_at.height}px @ 200%", fill=(120, 235, 165))
    y += hdr
    canvas.paste(im_rs_at, (16, y))
    y += im_rs_at.height + gap

    draw.text((16, y), "2x NEAREST ZOOM — PYTHON (Cyrillic Arial + hover red X)", fill=(225, 225, 225))
    draw.text((16 + z_py.width + 24, y), "2x NEAREST ZOOM — RUST (Cyrillic Arial + hover red X)", fill=(120, 235, 165))
    y += hdr
    canvas.paste(z_py, (16, y))
    canvas.paste(z_rs, (16 + z_py.width + 24, y))
    y += max(z_py.height, z_rs.height) + gap

    draw.text((16, y), f"PYTHON Task View ({mode_label}) — {im_py_tv.width}x{im_py_tv.height}px", fill=(225, 225, 225))
    draw.text((16 + tv_w + 24, y), f"RUST Task View ({mode_label}) — {im_rs_tv.width}x{im_rs_tv.height}px", fill=(120, 235, 165))
    y += hdr
    canvas.paste(im_py_tv_s, (16, y))
    canvas.paste(im_rs_tv_s, (16 + tv_w + 24, y))

    out_png.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_png)


def main() -> int:
    if not RUST_BIN.exists():
        print(f"ERROR: missing {RUST_BIN}", file=sys.stderr)
        return 1
    if not PY_ALTTAB.exists():
        print(f"ERROR: missing {PY_ALTTAB}", file=sys.stderr)
        return 1

    bench_root = Path(f"/tmp/nfua-rust-lab-alttab-1to1-{os.getpid()}")
    shutil.rmtree(bench_root, ignore_errors=True)
    bench_root.mkdir(parents=True)

    disp_num = pick_free_display(255, 259)
    disp_str = f":{disp_num}"
    xvfb = None
    x11 = None

    try:
        print(f"[1/5] Starting private Xvfb {disp_str} (-noreset, 3840x2160x24) + 4 windows + 2 desktops ...", flush=True)
        xvfb = start_xvfb(disp_num)
        x11 = X11Helper(disp_str)
        x11.create_windows()

        OUT_DIR.mkdir(parents=True, exist_ok=True)
        py_at_dark = bench_root / "py_at_dark.png"
        rs_at_dark = bench_root / "rs_at_dark.png"
        py_tv_dark = bench_root / "py_tv_dark.png"
        rs_tv_dark = bench_root / "rs_tv_dark.png"

        py_at_light = bench_root / "py_at_light.png"
        rs_at_light = bench_root / "rs_at_light.png"
        py_tv_light = bench_root / "py_tv_light.png"
        rs_tv_light = bench_root / "rs_tv_light.png"

        print("[2/5] Benchmarking Python nfua-alttab (15 cycles, Dark) ...", flush=True)
        py_res = bench_engine(
            "python_alttab_dark",
            [sys.executable, str(PY_ALTTAB), "--daemon"],
            disp_str, x11, bench_root / "py_dark",
            theme_mode="dark", measure_perf=True,
            alttab_shot=py_at_dark, tv_shot=py_tv_dark,
        )
        print(
            f"      Python: cold={py_res['cold_start_ms']}ms, "
            f"idle RSS={py_res['idle_rss_after_cycles_mb']}MB / PSS={py_res['idle_pss_after_cycles_mb']}MB, "
            f"peak HWM={py_res['peak_hwm_mb']}MB, "
            f"open p50={py_res['open_to_painted_ms']['p50']}ms p95={py_res['open_to_painted_ms']['p95']}ms",
            flush=True,
        )

        print("[3/5] Benchmarking Rust nfua-alttab-rs (15 cycles, Dark) ...", flush=True)
        rs_res = bench_engine(
            "rust_alttab_dark",
            [str(RUST_BIN), "--daemon"],
            disp_str, x11, bench_root / "rs_dark",
            theme_mode="dark", measure_perf=True,
            alttab_shot=rs_at_dark, tv_shot=rs_tv_dark,
        )
        print(
            f"      Rust:   cold={rs_res['cold_start_ms']}ms, "
            f"idle RSS={rs_res['idle_rss_after_cycles_mb']}MB / PSS={rs_res['idle_pss_after_cycles_mb']}MB, "
            f"peak HWM={rs_res['peak_hwm_mb']}MB, "
            f"open p50={rs_res['open_to_painted_ms']['p50']}ms p95={rs_res['open_to_painted_ms']['p95']}ms",
            flush=True,
        )

        print("[4/5] Capturing Light theme 200% HiDPI proofs (Python vs Rust) ...", flush=True)
        bench_engine(
            "python_alttab_light",
            [sys.executable, str(PY_ALTTAB), "--daemon"],
            disp_str, x11, bench_root / "py_light",
            theme_mode="light", measure_perf=False,
            alttab_shot=py_at_light, tv_shot=py_tv_light,
        )
        bench_engine(
            "rust_alttab_light",
            [str(RUST_BIN), "--daemon"],
            disp_str, x11, bench_root / "rs_light",
            theme_mode="light", measure_perf=False,
            alttab_shot=rs_at_light, tv_shot=rs_tv_light,
        )

        cmp_dark = OUT_DIR / "compare_alttab_dark.png"
        cmp_light = OUT_DIR / "compare_alttab_light.png"
        make_1to1_proof(py_at_dark, rs_at_dark, py_tv_dark, rs_tv_dark, cmp_dark, "Dark")
        make_1to1_proof(py_at_light, rs_at_light, py_tv_light, rs_tv_light, cmp_light, "Light")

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
                "dark": str(cmp_dark),
                "light": str(cmp_light),
            },
        }
        OUT_JSON.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        print(f"[5/5] Saved results to {OUT_JSON} and proofs in {OUT_DIR}", flush=True)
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
        shutil.rmtree(bench_root, ignore_errors=True)
        leftover = subprocess.run(
            ["pgrep", "-af", f"Xvfb :{disp_num}"], capture_output=True, text=True
        ).stdout.strip()
        if leftover:
            print(f"WARNING: leftover Xvfb: {leftover}", file=sys.stderr)


if __name__ == "__main__":
    sys.exit(main())
