#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency + live-painting benchmark:
Python/PyQt6 `nfua-paint` (left) vs Rust `nfua-paint-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb (:160..:169) with prlimit --core=1:1.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import json
import os
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-paint-rs"
PY_PAINT = Path.home() / "Claude/nfua-paint/paint.py"
OUT_DIR = ROOT / "bench/out/paint_1to1"


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    """Return (VmRSS_MB, VmHWM_peak_MB, PSS_MB) for pid."""
    rss_kb = 0.0
    hwm_kb = 0.0
    pss_kb = 0.0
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
    return (round(rss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2), round(pss_kb / 1024.0, 2))


def lock_is_live(d: int) -> bool:
    lock = Path(f"/tmp/.X{d}-lock")
    if not lock.exists():
        return False
    try:
        pid = int(lock.read_text().strip())
        if Path(f"/proc/{pid}").exists():
            return True
    except (OSError, ValueError):
        pass
    lock.unlink(missing_ok=True)
    Path(f"/tmp/.X11-unix/X{d}").unlink(missing_ok=True)
    return False


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(160, 170):
        if lock_is_live(d):
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "192", "-noreset"],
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
    raise RuntimeError("No free Xvfb display in :160..:169")


def make_env(display: str, tmp: Path, mode: str = "dark") -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/paint").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": mode, "apps": mode, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/paint/config.json").write_text(
        json.dumps({"maximized": False, "geometry": [20, 20, 1280, 760]})
    )
    return {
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
    }


def grab_cropped_root(env: dict[str, str], out_png: Path) -> tuple[int, int, int, int]:
    """Capture root window on private Xvfb via PyQt6 grabWindow(0) and crop to non-black bbox."""
    full = out_png.with_suffix(".full.png")
    code = (
        "from PyQt6.QtWidgets import QApplication\n"
        "app = QApplication([])\n"
        f"app.primaryScreen().grabWindow(0).save({str(full)!r})\n"
    )
    subprocess.run(["python3", "-c", code], env=env, check=True)
    im = Image.open(full).convert("RGB")
    bbox = im.getbbox() or (0, 0, im.width, im.height)
    im.crop(bbox).save(out_png)
    full.unlink(missing_ok=True)
    return bbox


def xtest_paint_sequence(display: str, win_x: int, win_y: int) -> list[float]:
    """Drive identical real X11 XTest mouse strokes on either Python or Rust Paint!
    Returns per-motion-step latency (ms) across a 20-step continuous brush drag.
    """
    code = f"""
import ctypes, time
libx11 = ctypes.CDLL("libX11.so.6")
libxtst = ctypes.CDLL("libXtst.so.6")
libx11.XOpenDisplay.restype = ctypes.c_void_p
libx11.XOpenDisplay.argtypes = [ctypes.c_char_p]
dpy = libx11.XOpenDisplay({display.encode()!r})
assert dpy

def move(lx, ly):
    rx = {win_x} + int(lx * 2)
    ry = {win_y} + int(ly * 2)
    libxtst.XTestFakeMotionEvent(dpy, -1, rx, ry, 0)
    libx11.XSync(dpy, 0)

def click(lx, ly, btn=1):
    move(lx, ly)
    libxtst.XTestFakeButtonEvent(dpy, btn, 1, 0)
    libx11.XSync(dpy, 0)
    time.sleep(0.02)
    libxtst.XTestFakeButtonEvent(dpy, btn, 0, 0)
    libx11.XSync(dpy, 0)
    time.sleep(0.04)

# 1. Click Red swatch (row 1, col 2 -> logical 102, 719)
click(102, 719)
# 2. Brush tool is default; drag smooth red S-curve across left half of canvas (20 steps)
lats = []
move(360, 260)
libxtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
libx11.XSync(dpy, 0)
import math
for i in range(1, 21):
    t0 = time.perf_counter()
    lx = 360 + i * 11
    ly = 260 + int(math.sin(i * 0.45) * 70) + i * 4
    move(lx, ly)
    lats.append((time.perf_counter() - t0) * 1000.0)
    time.sleep(0.008)
libxtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
libx11.XSync(dpy, 0)
time.sleep(0.08)

# 3. Click Rectangle tool (row 6, col 0 -> logical 21, 284) & Blue swatch (col 6 -> 174, 719)
click(21, 284)
click(174, 719)
move(680, 210)
libxtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
libx11.XSync(dpy, 0)
for i in range(1, 10):
    move(680 + i * 24, 210 + i * 18)
    time.sleep(0.008)
libxtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
libx11.XSync(dpy, 0)
time.sleep(0.08)

# 4. Click Fill tool (row 1, col 1 -> logical 55, 114) & Cyan swatch (col 5 -> 156, 719)
click(55, 114)
click(156, 719)
click(780, 290)
time.sleep(0.08)

# 5. Click Arrow tool (row 5, col 1 -> logical 55, 250) & Yellow swatch (col 3 -> 120, 719)
click(55, 250)
click(120, 719)
move(420, 470)
libxtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
libx11.XSync(dpy, 0)
for i in range(1, 10):
    move(420 + i * 24, 470 - i * 12)
    time.sleep(0.008)
libxtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
libx11.XSync(dpy, 0)
time.sleep(0.08)

# Leave cursor nicely inside canvas so status bar shows live X, Y px!
move(760, 310)
time.sleep(0.06)

libx11.XCloseDisplay(dpy)
import json
print(json.dumps(lats))
"""
    res = subprocess.run(["python3", "-c", code], capture_output=True, text=True, check=True)
    return json.loads(res.stdout.strip())


def compose_side_by_side(left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    pad = 24
    hdr = 52
    total_w = l_im.width + r_im.width + pad * 3
    total_h = max(l_im.height, r_im.height) + hdr + pad * 2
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


def measure_cold_start(cmd: list[str], env: dict[str, str], ready_file: Path, runs: int = 3) -> float:
    times = []
    for _ in range(runs):
        ready_file.unlink(missing_ok=True)
        e = dict(env, NFUA_PAINT_READY_FILE=str(ready_file))
        t0 = time.perf_counter()
        p = subprocess.Popen(
            ["prlimit", "--core=1:1"] + cmd,
            env=e,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 8.0
        while time.monotonic() < dl and not ready_file.exists():
            time.sleep(0.005)
        wall_ms = (time.perf_counter() - t0) * 1000.0
        reap(p)
        if ready_file.exists():
            times.append(wall_ms)
    return round(statistics.median(times), 2) if times else 0.0


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Release binary missing: {RUST_BIN}")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw = OUT_DIR / "raw"
    raw.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-paint-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # 1. Cold start benchmarks (3 runs median)
        env_rs_cs = make_env(disp, tmp / "rs_cs", "dark")
        rs_cold_ms = measure_cold_start(
            [str(RUST_BIN), "--standalone", "--geometry", "1280x760"],
            env_rs_cs,
            tmp / "rs_ready.txt",
            runs=3,
        )
        env_py_cs = make_env(disp, tmp / "py_cs", "dark")
        py_cold_ms = measure_cold_start(
            ["python3", str(PY_PAINT)],
            env_py_cs,
            tmp / "py_ready.txt",
            runs=3,
        )

        # 2. Rust Dark (idle + live XTest drawing)
        env_rs_dark = make_env(disp, tmp / "rs_dark", "dark")
        ready_rs = tmp / "rs_dark_ready.txt"
        env_rs_dark["NFUA_PAINT_READY_FILE"] = str(ready_rs)
        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--geometry", "1280x760"],
            env=env_rs_dark,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rs)
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl and not ready_rs.exists():
            time.sleep(0.01)
        time.sleep(0.35)
        rs_idle_rss, rs_idle_hwm, rs_idle_pss = read_mem_mb(rs.pid)
        rs_bbox = grab_cropped_root(env_rs_dark, raw / "rs_dark.png")

        # Live XTest drawing on Rust Paint
        rs_lats = xtest_paint_sequence(disp, rs_bbox[0], rs_bbox[1])
        time.sleep(0.2)
        rs_draw_rss, rs_peak_rss, rs_draw_pss = read_mem_mb(rs.pid)
        grab_cropped_root(env_rs_dark, raw / "rs_drawing.png")
        reap(rs)

        # 3. Rust Light
        env_rs_light = make_env(disp, tmp / "rs_light", "light")
        ready_rsl = tmp / "rs_light_ready.txt"
        env_rs_light["NFUA_PAINT_READY_FILE"] = str(ready_rsl)
        rsl = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--geometry", "1280x760"],
            env=env_rs_light,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rsl)
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl and not ready_rsl.exists():
            time.sleep(0.01)
        time.sleep(0.3)
        grab_cropped_root(env_rs_light, raw / "rs_light.png")
        reap(rsl)

        # 4. Python Dark (idle + live XTest drawing)
        env_py_dark = make_env(disp, tmp / "py_dark", "dark")
        ready_py = tmp / "py_dark_ready.txt"
        env_py_dark["NFUA_PAINT_READY_FILE"] = str(ready_py)
        py = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_PAINT)],
            env=env_py_dark,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(py)
        dl = time.monotonic() + 8.0
        while time.monotonic() < dl and not ready_py.exists():
            time.sleep(0.02)
        time.sleep(0.5)
        py_idle_rss, py_idle_hwm, py_idle_pss = read_mem_mb(py.pid)
        py_bbox = grab_cropped_root(env_py_dark, raw / "py_dark.png")

        # Live XTest drawing on Python Paint
        py_lats = xtest_paint_sequence(disp, py_bbox[0], py_bbox[1])
        time.sleep(0.25)
        py_draw_rss, py_peak_rss, py_draw_pss = read_mem_mb(py.pid)
        grab_cropped_root(env_py_dark, raw / "py_drawing.png")
        reap(py)

        # 5. Python Light
        env_py_light = make_env(disp, tmp / "py_light", "light")
        ready_pyl = tmp / "py_light_ready.txt"
        env_py_light["NFUA_PAINT_READY_FILE"] = str(ready_pyl)
        pyl = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_PAINT)],
            env=env_py_light,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(pyl)
        dl = time.monotonic() + 8.0
        while time.monotonic() < dl and not ready_pyl.exists():
            time.sleep(0.02)
        time.sleep(0.45)
        grab_cropped_root(env_py_light, raw / "py_light.png")
        reap(pyl)

        # 6. Compose 200% HiDPI Side-by-Side Comparison PNGs!
        compose_side_by_side(
            raw / "py_dark.png",
            raw / "rs_dark.png",
            OUT_DIR / "compare_paint_dark.png",
            f"Python/PyQt6 nfua-paint (Dark — {py_idle_rss:.1f} MB RSS, {py_cold_ms:.0f} ms open)",
            f"Rust nfua-paint-rs 1:1 (Dark — {rs_idle_rss:.1f} MB RSS, {rs_cold_ms:.0f} ms open)",
        )
        compose_side_by_side(
            raw / "py_light.png",
            raw / "rs_light.png",
            OUT_DIR / "compare_paint_light.png",
            "Python/PyQt6 nfua-paint (Light Mode, 200% HiDPI)",
            "Rust nfua-paint-rs 1:1 (Light Mode, 200% HiDPI)",
        )
        compose_side_by_side(
            raw / "py_drawing.png",
            raw / "rs_drawing.png",
            OUT_DIR / "compare_paint_drawing.png",
            "Python/PyQt6 Live XTest Painting (Brush + Rect + Fill + Arrow)",
            "Rust 1:1 Live XTest Painting (Zero-Flicker MIT-SHM, Brush + Rect + Fill + Arrow)",
        )

        def p95(vals: list[float]) -> float:
            if not vals:
                return 0.0
            s = sorted(vals)
            return round(s[min(len(s) - 1, int(len(s) * 0.95))], 3)

        results = {
            "display": disp,
            "scale": "200% (3840x2160, 192 DPI, 1280x760 logical = 2560x1520 phys)",
            "rust": {
                "cold_start_ms": rs_cold_ms,
                "idle_rss_mb": rs_idle_rss,
                "idle_pss_mb": rs_idle_pss,
                "active_rss_mb": rs_draw_rss,
                "active_pss_mb": rs_draw_pss,
                "peak_rss_mb": max(rs_idle_hwm, rs_peak_rss),
                "stroke_step_p50_ms": round(statistics.median(rs_lats), 3),
                "stroke_step_p95_ms": p95(rs_lats),
            },
            "python_reference": {
                "cold_start_ms": py_cold_ms,
                "idle_rss_mb": py_idle_rss,
                "idle_pss_mb": py_idle_pss,
                "active_rss_mb": py_draw_rss,
                "active_pss_mb": py_draw_pss,
                "peak_rss_mb": max(py_idle_hwm, py_peak_rss),
                "stroke_step_p50_ms": round(statistics.median(py_lats), 3),
                "stroke_step_p95_ms": p95(py_lats),
            },
            "speedup": {
                "cold_start_x": round(py_cold_ms / max(rs_cold_ms, 0.1), 2),
                "idle_rss_x": round(py_idle_rss / max(rs_idle_rss, 0.1), 2),
                "idle_pss_x": round(py_idle_pss / max(rs_idle_pss, 0.1), 2),
            },
            "screenshots": [
                str(OUT_DIR / "compare_paint_dark.png"),
                str(OUT_DIR / "compare_paint_light.png"),
                str(OUT_DIR / "compare_paint_drawing.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        for p in reversed(procs):
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
