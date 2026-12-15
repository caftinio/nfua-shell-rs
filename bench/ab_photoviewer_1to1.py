#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency benchmark:
Python/PyQt6 `nfua-photoviewer` (left) vs Rust `nfua-photoviewer-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb (:210..:214) with prlimit --core=1:1.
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
RUST_BIN = ROOT / "target/release/nfua-photoviewer-rs"
PY_VIEWER = Path.home() / "Claude/nfua-photoviewer/viewer.py"
OUT_DIR = ROOT / "bench/out/photoviewer_1to1"


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    """Return (VmRSS_MB, VmHWM_peak_MB, PSS_MB) for pid."""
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
    for d in range(210, 215):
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
    raise RuntimeError("No free Xvfb display in :210..:214")


def make_sample_images(img_dir: Path) -> Path:
    img_dir.mkdir(parents=True, exist_ok=True)
    # 1. Landscape JPEG with EXIF tags
    w, h = 800, 520
    im = Image.new("RGB", (w, h))
    dr = ImageDraw.Draw(im)
    for y in range(h):
        r = int(30 + 180 * y / h)
        g = int(70 + 110 * (1 - y / h))
        b = int(140 + 90 * (y / h))
        dr.line([(0, y), (w, y)], fill=(r, g, b))
    dr.rectangle([60, 60, 320, 260], fill=(230, 60, 50), outline=(255, 255, 255), width=4)
    dr.ellipse([360, 100, 680, 420], fill=(40, 190, 90), outline=(255, 230, 80), width=5)
    dr.polygon([(120, 440), (260, 260), (400, 440)], fill=(45, 110, 235))
    exif = im.getexif()
    exif[0x010F] = "NFUACam"
    exif[0x0110] = "NFUACam X100"
    exif[0x0131] = "NFUA Studio 1.0"
    exif[0x0132] = "2026:11:28 14:35:00"
    p1 = img_dir / "01_landscape.jpg"
    im.save(p1, "JPEG", quality=92, exif=exif.tobytes())

    # 2. Transparent PNG
    im2 = Image.new("RGBA", (420, 320), (0, 0, 0, 0))
    dr2 = ImageDraw.Draw(im2)
    dr2.ellipse([40, 30, 380, 290], fill=(0, 120, 215, 210), outline=(255, 255, 255, 255), width=6)
    dr2.rectangle([130, 110, 290, 210], fill=(245, 180, 40, 240))
    im2.save(img_dir / "02_alpha.png", "PNG")

    # 3. Color bars PNG
    im3 = Image.new("RGB", (600, 400), (40, 40, 55))
    dr3 = ImageDraw.Draw(im3)
    for i in range(6):
        dr3.rectangle([20 + i * 95, 40, 100 + i * 95, 360], fill=(40 + i * 35, 200 - i * 25, 120 + i * 20))
    im3.save(img_dir / "03_bars.png", "PNG")
    return p1


def make_env(
    display: str,
    tmp: Path,
    mode: str = "dark",
    info_panel: bool = False,
    filmstrip: bool = False,
) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/photoviewer").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": mode, "apps": mode, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/photoviewer/config.json").write_text(
        json.dumps(
            {
                "geometry": [20, 20, 1100, 720],
                "maximized": False,
                "info_panel": info_panel,
                "filmstrip": filmstrip,
                "resident": False,
                "transparency": "checker",
                "smooth_zoom": False,
            }
        )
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


def xtest_flip_latency(display: str, count: int = 12) -> list[float]:
    code = f"""
import ctypes, json, time
libx11 = ctypes.CDLL("libX11.so.6")
libxtst = ctypes.CDLL("libXtst.so.6")
libx11.XOpenDisplay.restype = ctypes.c_void_p
libx11.XOpenDisplay.argtypes = [ctypes.c_char_p]
libx11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
libx11.XKeysymToKeycode.restype = ctypes.c_uint
dpy = libx11.XOpenDisplay({display.encode()!r})
assert dpy
libxtst.XTestFakeMotionEvent(dpy, -1, 900, 700, 0)
libx11.XSync(dpy, 0)
kc_r = libx11.XKeysymToKeycode(dpy, 0xff53)
lats = []
for _ in range({count}):
    t0 = time.perf_counter()
    libxtst.XTestFakeKeyEvent(dpy, kc_r, 1, 0)
    libx11.XSync(dpy, 0)
    libxtst.XTestFakeKeyEvent(dpy, kc_r, 0, 0)
    libx11.XSync(dpy, 0)
    lats.append((time.perf_counter() - t0) * 1000.0)
    time.sleep(0.05)
libx11.XCloseDisplay(dpy)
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


def measure_rust_cold_start(env: dict[str, str], img: Path, ready: Path, runs: int = 3) -> float:
    times = []
    for _ in range(runs):
        ready.unlink(missing_ok=True)
        e = dict(env, NFUA_PHOTOVIEWER_READY_FILE=str(ready))
        t0 = time.perf_counter()
        p = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", str(img)],
            env=e,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl and not ready.exists():
            time.sleep(0.004)
        wall_ms = (time.perf_counter() - t0) * 1000.0
        reap(p)
        if ready.exists():
            times.append(wall_ms)
    return round(statistics.median(times), 2) if times else 0.0


def measure_py_cold_start(env: dict[str, str], img: Path, trace: Path, runs: int = 3) -> float:
    times = []
    for _ in range(runs):
        trace.unlink(missing_ok=True)
        e = dict(env, NFUA_PHOTOVIEWER_TRACE=str(trace))
        t0 = time.perf_counter()
        p = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_VIEWER), str(img)],
            env=e,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 8.0
        while time.monotonic() < dl and not trace.exists():
            time.sleep(0.004)
        wall_ms = (time.perf_counter() - t0) * 1000.0
        reap(p)
        if trace.exists():
            times.append(wall_ms)
    return round(statistics.median(times), 2) if times else 0.0


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Release binary missing: {RUST_BIN}")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw = OUT_DIR / "raw"
    raw.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-pv-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        sample = make_sample_images(tmp / "pics")

        # 1. Cold start benchmarks (3-run median)
        rs_cold_ms = measure_rust_cold_start(make_env(disp, tmp / "rs_cs", "dark"), sample, tmp / "rs_ready.txt")
        py_cold_ms = measure_py_cold_start(make_env(disp, tmp / "py_cs", "dark"), sample, tmp / "py_trace.txt")

        # 2. Rust Dark + memory + flip latency
        env_rs_dark = make_env(disp, tmp / "rs_dark", "dark")
        ready_rs = tmp / "rs_dark_ready.txt"
        env_rs_dark["NFUA_PHOTOVIEWER_READY_FILE"] = str(ready_rs)
        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", str(sample)],
            env=env_rs_dark,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rs)
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl and not ready_rs.exists():
            time.sleep(0.01)
        time.sleep(0.25)
        rs_idle_rss, rs_idle_hwm, rs_idle_pss = read_mem_mb(rs.pid)
        grab_cropped_root(env_rs_dark, raw / "rs_dark.png")
        rs_lats = xtest_flip_latency(disp, 12)
        rs_act_rss, rs_peak_rss, rs_act_pss = read_mem_mb(rs.pid)
        reap(rs)

        # 3. Rust Light
        env_rs_light = make_env(disp, tmp / "rs_light", "light")
        ready_rsl = tmp / "rs_light_ready.txt"
        env_rs_light["NFUA_PHOTOVIEWER_READY_FILE"] = str(ready_rsl)
        rsl = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", str(sample)],
            env=env_rs_light,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rsl)
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl and not ready_rsl.exists():
            time.sleep(0.01)
        time.sleep(0.25)
        grab_cropped_root(env_rs_light, raw / "rs_light.png")
        reap(rsl)

        # 4. Rust Info Panel + Filmstrip
        env_rs_info = make_env(disp, tmp / "rs_info", "dark", info_panel=True, filmstrip=True)
        ready_rsi = tmp / "rs_info_ready.txt"
        env_rs_info["NFUA_PHOTOVIEWER_READY_FILE"] = str(ready_rsi)
        rsi = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", str(sample)],
            env=env_rs_info,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rsi)
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl and not ready_rsi.exists():
            time.sleep(0.01)
        time.sleep(0.30)
        grab_cropped_root(env_rs_info, raw / "rs_info.png")
        reap(rsi)

        # 5. Python Dark + memory + flip latency
        env_py_dark = make_env(disp, tmp / "py_dark", "dark")
        py = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_VIEWER), str(sample)],
            env=env_py_dark,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(py)
        time.sleep(1.3)
        py_idle_rss, py_idle_hwm, py_idle_pss = read_mem_mb(py.pid)
        grab_cropped_root(env_py_dark, raw / "py_dark.png")
        py_lats = xtest_flip_latency(disp, 12)
        py_act_rss, py_peak_rss, py_act_pss = read_mem_mb(py.pid)
        reap(py)

        # 6. Python Light
        env_py_light = make_env(disp, tmp / "py_light", "light")
        pyl = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_VIEWER), str(sample)],
            env=env_py_light,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(pyl)
        time.sleep(1.3)
        grab_cropped_root(env_py_light, raw / "py_light.png")
        reap(pyl)

        # 7. Python Info Panel + Filmstrip
        env_py_info = make_env(disp, tmp / "py_info", "dark", info_panel=True, filmstrip=True)
        pyi = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_VIEWER), str(sample)],
            env=env_py_info,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(pyi)
        time.sleep(1.4)
        grab_cropped_root(env_py_info, raw / "py_info.png")
        reap(pyi)

        # 8. Side-by-side 200% HiDPI Comparisons
        compose_side_by_side(
            raw / "py_dark.png",
            raw / "rs_dark.png",
            OUT_DIR / "compare_photoviewer_dark.png",
            f"Python/PyQt6 nfua-photoviewer (Dark — {py_idle_rss:.1f} MB RSS, {py_cold_ms:.0f} ms open)",
            f"Rust nfua-photoviewer-rs 1:1 (Dark — {rs_idle_rss:.1f} MB RSS, {rs_cold_ms:.0f} ms open)",
        )
        compose_side_by_side(
            raw / "py_light.png",
            raw / "rs_light.png",
            OUT_DIR / "compare_photoviewer_light.png",
            "Python/PyQt6 nfua-photoviewer (Light Mode, 200% HiDPI)",
            "Rust nfua-photoviewer-rs 1:1 (Light Mode, 200% HiDPI)",
        )
        compose_side_by_side(
            raw / "py_info.png",
            raw / "rs_info.png",
            OUT_DIR / "compare_photoviewer_info.png",
            "Python/PyQt6 nfua-photoviewer (Info Panel + Histogram + Filmstrip)",
            "Rust nfua-photoviewer-rs 1:1 (Info Panel + Histogram + Filmstrip)",
        )

        def p95(vals: list[float]) -> float:
            if not vals:
                return 0.0
            s = sorted(vals)
            return round(s[min(len(s) - 1, int(len(s) * 0.95))], 3)

        results = {
            "display": disp,
            "scale": "200% (3840x2160, 192 DPI, 1100x720 logical = 2200x1440 phys)",
            "rust": {
                "cold_start_ms": rs_cold_ms,
                "idle_rss_mb": rs_idle_rss,
                "idle_pss_mb": rs_idle_pss,
                "active_rss_mb": rs_act_rss,
                "active_pss_mb": rs_act_pss,
                "peak_rss_mb": max(rs_idle_hwm, rs_peak_rss),
                "flip_p50_ms": round(statistics.median(rs_lats), 3),
                "flip_p95_ms": p95(rs_lats),
            },
            "python_reference": {
                "cold_start_ms": py_cold_ms,
                "idle_rss_mb": py_idle_rss,
                "idle_pss_mb": py_idle_pss,
                "active_rss_mb": py_act_rss,
                "active_pss_mb": py_act_pss,
                "peak_rss_mb": max(py_idle_hwm, py_peak_rss),
                "flip_p50_ms": round(statistics.median(py_lats), 3),
                "flip_p95_ms": p95(py_lats),
            },
            "speedup": {
                "cold_start_x": round(py_cold_ms / max(rs_cold_ms, 0.1), 2),
                "idle_rss_x": round(py_idle_rss / max(rs_idle_rss, 0.1), 2),
                "idle_pss_x": round(py_idle_pss / max(rs_idle_pss, 0.1), 2),
            },
            "screenshots": [
                str(OUT_DIR / "compare_photoviewer_dark.png"),
                str(OUT_DIR / "compare_photoviewer_light.png"),
                str(OUT_DIR / "compare_photoviewer_info.png"),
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
