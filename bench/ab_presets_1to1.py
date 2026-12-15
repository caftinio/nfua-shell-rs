#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + wake-to-paint benchmark:
Python/PyQt6 `nfua-presets` (left) vs Rust `nfua-presets-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :270..:274 with prlimit --core=1:1 and test-fenced
HOME/XDG_CONFIG_HOME/XDG_STATE_HOME/XDG_RUNTIME_DIR. Never touches :0 or live configs.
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
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-presets-rs"
PY_RUN = Path.home() / "Claude/nfua-presets/run.py"
OUT_DIR = ROOT / "bench/out/presets_1to1"


def read_mem_mb(pid: int) -> tuple[float, float, float]:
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
    return (round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2))


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(270, 275):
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
            [
                "prlimit",
                "--core=1:1",
                "Xvfb",
                f":{d}",
                "-screen",
                "0",
                "3840x2160x24",
                "-dpi",
                "96",
                "-noreset",
                "-nolisten",
                "tcp",
            ],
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
    raise RuntimeError("No free Xvfb display in :270..:274")


def setup_sandbox(wdir: Path, display: str, mode: str) -> tuple[dict[str, str], Path]:
    wdir.mkdir(parents=True, exist_ok=True)
    home = wdir / "home"
    cfg = wdir / "cfg"
    st = wdir / "state"
    rt = wdir / "rt"
    for x in (home, cfg / "nfua/shell", cfg / "nfua/presets", st / "nfua/presets", rt):
        x.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": mode, "apps": mode, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/presets/settings.json").write_text(json.dumps({"theme": mode, "osd": True}))
    (st / "nfua/presets/state.json").write_text(
        json.dumps({"active": "max-fps", "active_name": "Max FPS", "active_colour": "#ff6978"})
    )
    uid = os.getuid()
    sock = rt / f"nfua-presets-{uid}.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_STATE_HOME": str(st),
        "XDG_DATA_HOME": str(wdir / "data"),
        "XDG_CACHE_HOME": str(wdir / "cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "NFUA_SCALE_FACTOR": "2",
        "QT_QPA_PLATFORM": "xcb",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_HARNESS": "1",
        "NFUA_PRESETS_FENCE": str(wdir),
        "NFUA_PRESETS_IN_UNIT": "1",
        "NFUA_PRESETS_REFRESH": "160",
        "NFUA_PRESETS_VRR": "0",
        "NFUA_PRESETS_TEST": "1",
    }
    return env, sock


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        ch = s.recv(4096)
        if not ch:
            break
        buf += ch
    s.close()
    return buf.decode("utf-8", "replace").strip()


def wait_ping(sock: Path, proc: subprocess.Popen, timeout: float = 8.0) -> float:
    t0 = time.perf_counter()
    dl = t0 + timeout
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"Daemon exited prematurely ({proc.returncode})")
        if sock.exists():
            try:
                if ask_sock(sock, "PING", 0.5) == "OK":
                    return (time.perf_counter() - t0) * 1000.0
            except Exception:
                pass
        time.sleep(0.008)
    raise RuntimeError(f"Timed out waiting for socket {sock}")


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


def measure_side(
    display: str, tmp: Path, is_rust: bool, mode: str, capture_dir: Path
) -> dict:
    tag = "rs" if is_rust else "py"
    wdir = tmp / f"run_{tag}_{mode}"
    env, sock = setup_sandbox(wdir, display, mode)
    cmd = (
        ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"]
        if is_rust
        else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--daemon"]
    )
    proc = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        cold_ms = round(wait_ping(sock, proc, 8.0), 2)
        time.sleep(0.25)
        idle_rss, idle_pss, idle_hwm = read_mem_mb(proc.pid)

        # Measure WHEEL wake-to-paint latency (10 cycles on dark run)
        wake_ms: list[float] = []
        if mode == "dark":
            prev_paints = 0
            for _ in range(10):
                t0 = time.perf_counter()
                rep = ask_sock(sock, "WHEEL", 3.0)
                if is_rust:
                    assert rep.startswith("OK"), f"Rust WHEEL reply: {rep!r}"
                else:
                    assert rep.startswith("OK") or "QPoint" in rep, f"Py WHEEL reply: {rep!r}"
                # Wait until new frame actually painted
                dl_w = time.monotonic() + 2.0
                while time.monotonic() < dl_w:
                    st_raw = ask_sock(sock, "STATUS", 2.0)
                    st = json.loads(st_raw)
                    w = st.get("wheel") or {}
                    p_cnt = w.get("paints", 0) if isinstance(w, dict) else 0
                    if isinstance(w, dict) and w.get("visible") and p_cnt > prev_paints:
                        prev_paints = p_cnt
                        break
                    time.sleep(0.002)
                wake_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
                if len(wake_ms) == 1:
                    time.sleep(0.12)
                    grab_root_crop(display, capture_dir / f"{tag}_wheel_{mode}.png")
                rep_c = ask_sock(sock, "CANCEL", 3.0)
                assert rep_c.startswith("OK"), f"CANCEL reply: {rep_c!r}"
                time.sleep(0.03)

        # Capture Configurator Wheel tab
        assert ask_sock(sock, "EDIT wheel", 3.0) == "OK"
        time.sleep(0.45 if not is_rust else 0.18)
        grab_root_crop(display, capture_dir / f"{tag}_presets_{mode}.png")
        ed_rss, ed_pss, ed_hwm = read_mem_mb(proc.pid)

        # Capture Configurator Start button tab
        assert ask_sock(sock, "EDIT start", 3.0) == "OK"
        time.sleep(0.35 if not is_rust else 0.15)
        grab_root_crop(display, capture_dir / f"{tag}_start_{mode}.png")

        assert ask_sock(sock, "CLOSE-EDITOR", 3.0) == "OK"
        time.sleep(0.1)
        assert ask_sock(sock, "QUIT", 3.0) == "OK"
        proc.wait(timeout=3.0)
        return {
            "cold_start_ms": cold_ms,
            "idle_rss_mb": idle_rss,
            "idle_pss_mb": idle_pss,
            "editor_rss_mb": ed_rss,
            "editor_pss_mb": ed_pss,
            "peak_rss_mb": max(idle_hwm, ed_hwm),
            "wake_samples_ms": wake_ms,
            "wake_p50_ms": round(statistics.median(wake_ms), 2) if wake_ms else None,
            "wake_p95_ms": (
                round(sorted(wake_ms)[min(len(wake_ms) - 1, int(len(wake_ms) * 0.95))], 2)
                if wake_ms
                else None
            ),
        }
    finally:
        reap(proc)


def measure_cold_median(display: str, tmp: Path, is_rust: bool, runs: int = 5) -> float:
    tag = "rs" if is_rust else "py"
    vals = []
    for i in range(runs):
        wdir = tmp / f"cold_{tag}_{i}"
        env, sock = setup_sandbox(wdir, display, "dark")
        cmd = (
            ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"]
            if is_rust
            else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--daemon"]
        )
        p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            vals.append(round(wait_ping(sock, p, 8.0), 2))
            try:
                ask_sock(sock, "QUIT", 2.0)
            except Exception:
                pass
            p.wait(timeout=3.0)
        finally:
            reap(p)
    return round(statistics.median(vals), 2)


def main() -> None:
    assert RUST_BIN.is_file(), f"Missing release binary: {RUST_BIN}"
    assert PY_RUN.is_file(), f"Missing Python reference: {PY_RUN}"
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-presets-"))
    disp, xvfb = start_xvfb()
    try:
        py_dark = measure_side(disp, tmp, False, "dark", tmp)
        rs_dark = measure_side(disp, tmp, True, "dark", tmp)
        py_light = measure_side(disp, tmp, False, "light", tmp)
        rs_light = measure_side(disp, tmp, True, "light", tmp)

        py_cold_med = measure_cold_median(disp, tmp, False, runs=5)
        rs_cold_med = measure_cold_median(disp, tmp, True, runs=5)

        compose_side_by_side(
            tmp / "py_presets_dark.png",
            tmp / "rs_presets_dark.png",
            OUT_DIR / "compare_presets_dark.png",
            f"Python/PyQt6 nfua-presets (Dark, 200% HiDPI) — {py_dark['editor_rss_mb']} MB RSS",
            f"Rust nfua-presets-rs (Dark, 200% HiDPI) — {rs_dark['editor_rss_mb']} MB RSS",
        )
        compose_side_by_side(
            tmp / "py_presets_light.png",
            tmp / "rs_presets_light.png",
            OUT_DIR / "compare_presets_light.png",
            f"Python/PyQt6 nfua-presets (Light, 200% HiDPI) — {py_light['editor_rss_mb']} MB RSS",
            f"Rust nfua-presets-rs (Light, 200% HiDPI) — {rs_light['editor_rss_mb']} MB RSS",
        )
        compose_side_by_side(
            tmp / "py_start_dark.png",
            tmp / "rs_start_dark.png",
            OUT_DIR / "compare_start_dark.png",
            "Python/PyQt6 Start button tab (Dark, 200% HiDPI)",
            "Rust Start button tab (Dark, 200% HiDPI)",
        )
        compose_side_by_side(
            tmp / "py_start_light.png",
            tmp / "rs_start_light.png",
            OUT_DIR / "compare_start_light.png",
            "Python/PyQt6 Start button tab (Light, 200% HiDPI)",
            "Rust Start button tab (Light, 200% HiDPI)",
        )
        compose_side_by_side(
            tmp / "py_wheel_dark.png",
            tmp / "rs_wheel_dark.png",
            OUT_DIR / "compare_wheel_dark.png",
            f"Python Radial Wheel (200% HiDPI) — p50 {py_dark['wake_p50_ms']} ms",
            f"Rust Radial Wheel (200% HiDPI) — p50 {rs_dark['wake_p50_ms']} ms",
        )

        results = {
            "display": disp,
            "scale": 2.0,
            "python": {
                "idle_rss_mb": py_dark["idle_rss_mb"],
                "idle_pss_mb": py_dark["idle_pss_mb"],
                "editor_rss_mb": py_dark["editor_rss_mb"],
                "editor_pss_mb": py_dark["editor_pss_mb"],
                "peak_rss_mb": py_dark["peak_rss_mb"],
                "cold_start_median_ms": py_cold_med,
                "wake_p50_ms": py_dark["wake_p50_ms"],
                "wake_p95_ms": py_dark["wake_p95_ms"],
            },
            "rust": {
                "idle_rss_mb": rs_dark["idle_rss_mb"],
                "idle_pss_mb": rs_dark["idle_pss_mb"],
                "editor_rss_mb": rs_dark["editor_rss_mb"],
                "editor_pss_mb": rs_dark["editor_pss_mb"],
                "peak_rss_mb": rs_dark["peak_rss_mb"],
                "cold_start_median_ms": rs_cold_med,
                "wake_p50_ms": rs_dark["wake_p50_ms"],
                "wake_p95_ms": rs_dark["wake_p95_ms"],
            },
            "speedup": {
                "idle_rss_ratio": round(py_dark["idle_rss_mb"] / max(rs_dark["idle_rss_mb"], 0.1), 2),
                "editor_rss_ratio": round(py_dark["editor_rss_mb"] / max(rs_dark["editor_rss_mb"], 0.1), 2),
                "cold_start_ratio": round(py_cold_med / max(rs_cold_med, 0.1), 2),
                "wake_p50_ratio": round(
                    (py_dark["wake_p50_ms"] or 1.0) / max(rs_dark["wake_p50_ms"] or 0.1, 0.1), 2
                ),
            },
            "proofs": {
                "compare_presets_dark": str(OUT_DIR / "compare_presets_dark.png"),
                "compare_presets_light": str(OUT_DIR / "compare_presets_light.png"),
                "compare_start_dark": str(OUT_DIR / "compare_start_dark.png"),
                "compare_start_light": str(OUT_DIR / "compare_start_light.png"),
                "compare_wheel_dark": str(OUT_DIR / "compare_wheel_dark.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Verify zero leftover Xvfb on our display
        d_num = disp.lstrip(":")
        Path(f"/tmp/.X{d_num}-lock").unlink(missing_ok=True)
        Path(f"/tmp/.X11-unix/X{d_num}").unlink(missing_ok=True)


if __name__ == "__main__":
    main()
