#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + latency benchmark:
Python/PyQt6 `nfua-sound` (left) vs Rust `nfua-sound-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :225..:229 with prlimit --core=1:1 and stand-in
mock pactl/parec/paplay ONLY (PULSE_SERVER=/nonexistent-test-pulse).
Never touches :0, live user configs, or live PipeWire/PulseAudio devices.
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
RUST_BIN = ROOT / "target/release/nfua-sound-rs"
PY_DIR = Path.home() / "Claude/nfua-sound"
PY_RUN = PY_DIR / "run.py"
FAKE_PACTL = PY_DIR / "tests/fakepactl.py"
DATA_SOUNDS = PY_DIR / "data/sounds"
OUT_DIR = ROOT / "bench/out/sound_1to1"

METER_LEVELS = {
    "alsa_output.usb-C-Media_Electronics_Inc._USB_Audio_Device-00.analog-stereo.monitor": 21000,
    "alsa_output.pci-0000_2b_00.1.hdmi-stereo.monitor": 8000,
    "alsa_input.usb-C-Media_Electronics_Inc._USB_Audio_Device-00.mono-fallback": 17500,
}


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
    for d in range(225, 230):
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
    raise RuntimeError("No free Xvfb display in :225..:229")


def setup_sandbox(wdir: Path, display: str, theme: str) -> tuple[dict[str, str], Path]:
    wdir.mkdir(parents=True, exist_ok=True)
    bin_dir = subprocess.check_output(
        ["python3", str(FAKE_PACTL), "install", str(wdir)], text=True
    ).strip()
    (wdir / "levels.json").write_text(json.dumps(METER_LEVELS))
    home = wdir / "home"
    cfg = home / ".config"
    rt = wdir / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/sound").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/sound/settings.json").write_text(
        json.dumps(
            {
                "theme": theme,
                "show_disabled": True,
                "show_disconnected": True,
                "enable_event_sounds": True,
                "sound_scheme": "nfua-default",
            }
        )
    )
    sock = rt / "nfua-sound.sock"
    env = {
        "PATH": f"{bin_dir}:{os.environ.get('PATH', '/usr/bin:/bin')}",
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
        "W": str(wdir),
        "NFUA_SOUND_SANDBOX": str(wdir),
        "NFUA_SOUND_PACTL": str(Path(bin_dir) / "pactl"),
        "NFUA_SOUND_DATA_DIR": str(DATA_SOUNDS),
        "PULSE_SERVER": "/nonexistent-test-pulse",
        "NFUA_SOUND_SERVER": str(sock),
    }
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


def grab_root_crop(display: str, out_png: Path) -> None:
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


def wait_ready(sock: Path, proc: subprocess.Popen, timeout: float = 8.0) -> float:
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
                    if st.get("painted") or st.get("reads", 0) >= 1:
                        return (time.perf_counter() - t0) * 1000.0
            except Exception:
                pass
        time.sleep(0.008)
    raise RuntimeError("Timed out waiting for dialog socket readiness")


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
            wait_ready(sock, p, timeout=8.0)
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


def capture_and_bench_app(display: str, tmp: Path, is_rust: bool, theme: str, prefix: str) -> dict:
    wdir = tmp / f"cap_{prefix}_{theme}"
    env, sock = setup_sandbox(wdir, display, theme)
    cmd = (
        ["prlimit", "--core=1:1", str(RUST_BIN)]
        if is_rust
        else ["prlimit", "--core=1:1", "python3", str(PY_RUN)]
    )
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    stats: dict = {}
    try:
        wait_ready(sock, p, timeout=8.0)
        time.sleep(0.55)  # allow passive parec meters to populate 10-bar level indicators
        rss, pss, hwm = read_mem_mb(p.pid)
        stats["idle_rss_mb"] = rss
        stats["idle_pss_mb"] = pss
        stats["peak_rss_mb"] = hwm

        grab_root_crop(display, OUT_DIR / f"{prefix}_{theme}_playback.png")

        # Measure tab wake-to-paint latency across 11 switches
        latencies = []
        seq = ["recording", "playback", "sounds", "communications"] * 3
        for tb in seq[:11]:
            t0 = time.perf_counter()
            ask_sock(sock, f"TAB\t{tb}", timeout=2.0)
            ask_sock(sock, "PING", timeout=2.0)
            latencies.append(round((time.perf_counter() - t0) * 1000.0, 2))
        latencies.sort()
        stats["wake_p50_ms"] = latencies[len(latencies) // 2]
        stats["wake_p95_ms"] = latencies[min(len(latencies) - 1, int(len(latencies) * 0.95))]

        for tb in ("recording", "sounds", "communications"):
            ask_sock(sock, f"TAB\t{tb}", timeout=2.0)
            time.sleep(0.35)
            grab_root_crop(display, OUT_DIR / f"{prefix}_{theme}_{tb}.png")

        if theme == "dark":
            ask_sock(sock, "DEVICE\tSpeakers", timeout=3.0)
            time.sleep(0.45)
            grab_root_crop(display, OUT_DIR / f"{prefix}_dark_props_general.png")
            rss2, pss2, hwm2 = read_mem_mb(p.pid)
            stats["with_props_rss_mb"] = rss2
            stats["with_props_pss_mb"] = pss2
            stats["peak_rss_mb"] = max(stats["peak_rss_mb"], hwm2)

        ask_sock(sock, "QUIT", timeout=2.0)
        p.wait(timeout=3.0)
    finally:
        reap(p)
    return stats


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_RUN.exists():
        raise SystemExit(f"Python reference not found: {PY_RUN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    disp, xvfb = start_xvfb()
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-sound-ab-"))
    try:
        py_cold = measure_cold_starts(disp, tmp, is_rust=False, runs=5)
        rs_cold = measure_cold_starts(disp, tmp, is_rust=True, runs=5)

        py_dark = capture_and_bench_app(disp, tmp, is_rust=False, theme="dark", prefix="py")
        rs_dark = capture_and_bench_app(disp, tmp, is_rust=True, theme="dark", prefix="rs")

        capture_and_bench_app(disp, tmp, is_rust=False, theme="light", prefix="py")
        capture_and_bench_app(disp, tmp, is_rust=True, theme="light", prefix="rs")

        # Also capture Rust Properties Levels (with Balance expanded) via --shot for verification
        wdir_lvl = tmp / "cap_rs_lvl"
        env_lvl, _ = setup_sandbox(wdir_lvl, disp, "dark")
        subprocess.run(
            [
                "prlimit", "--core=1:1", str(RUST_BIN),
                "--standalone", "--device", "Speakers", "--props-tab", "levels", "--balance",
                "--shot", str(OUT_DIR / "rs_dark_props_levels.png"),
            ],
            env=env_lvl,
            check=True,
        )

        # Compose mandatory side-by-side 200% HiDPI comparison sheets
        compose_side_by_side(
            OUT_DIR / "py_dark_playback.png",
            OUT_DIR / "rs_dark_playback.png",
            OUT_DIR / "compare_sound_playback.png",
            f"Python nfua-sound (Dark, 200%) — {py_dark['idle_rss_mb']} MB RSS",
            f"Rust nfua-sound-rs (Dark, 200%) — {rs_dark['idle_rss_mb']} MB RSS",
        )
        compose_side_by_side(
            OUT_DIR / "py_dark_recording.png",
            OUT_DIR / "rs_dark_recording.png",
            OUT_DIR / "compare_sound_recording.png",
            "Python nfua-sound (Recording, 200%)",
            "Rust nfua-sound-rs (Recording, 200%)",
        )
        compose_side_by_side(
            OUT_DIR / "py_dark_props_general.png",
            OUT_DIR / "rs_dark_props_general.png",
            OUT_DIR / "compare_sound_properties.png",
            "Python Speakers Properties (200%)",
            "Rust Speakers Properties (200%)",
        )
        compose_side_by_side(
            OUT_DIR / "py_dark_sounds.png",
            OUT_DIR / "rs_dark_sounds.png",
            OUT_DIR / "compare_sound_sounds.png",
            "Python Sounds Tab (200%)",
            "Rust Sounds Tab (200%)",
        )
        compose_side_by_side(
            OUT_DIR / "py_dark_communications.png",
            OUT_DIR / "rs_dark_communications.png",
            OUT_DIR / "compare_sound_comms.png",
            "Python Communications Tab (200%)",
            "Rust Communications Tab (200%)",
        )
        compose_side_by_side(
            OUT_DIR / "py_light_playback.png",
            OUT_DIR / "rs_light_playback.png",
            OUT_DIR / "compare_sound_light.png",
            "Python nfua-sound (Light, 200%)",
            "Rust nfua-sound-rs (Light, 200%)",
        )
        ref_lvl = OUT_DIR / "ref/py_dark_props_levels.png"
        if ref_lvl.exists():
            compose_side_by_side(
                ref_lvl,
                OUT_DIR / "rs_dark_props_levels.png",
                OUT_DIR / "compare_sound_props_levels.png",
                "Python Properties Levels+Balance (200%)",
                "Rust Properties Levels+Balance (200%)",
            )

        results = {
            "pilot": "nfua-sound-rs",
            "display": disp,
            "scale": 2.0,
            "binary_size_mb": round(RUST_BIN.stat().st_size / (1024 * 1024), 2),
            "python": {
                **py_dark,
                "cold_start_ms_runs": py_cold,
                "cold_start_median_ms": round(statistics.median(py_cold), 2),
            },
            "rust": {
                **rs_dark,
                "cold_start_ms_runs": rs_cold,
                "cold_start_median_ms": round(statistics.median(rs_cold), 2),
            },
            "speedup": {
                "rss_ratio": round(py_dark["idle_rss_mb"] / max(0.1, rs_dark["idle_rss_mb"]), 2),
                "pss_ratio": round(py_dark["idle_pss_mb"] / max(0.1, rs_dark["idle_pss_mb"]), 2),
                "cold_start_ratio": round(
                    statistics.median(py_cold) / max(0.1, statistics.median(rs_cold)), 2
                ),
            },
            "screenshots": {
                "playback": str(OUT_DIR / "compare_sound_playback.png"),
                "recording": str(OUT_DIR / "compare_sound_recording.png"),
                "properties": str(OUT_DIR / "compare_sound_properties.png"),
                "sounds": str(OUT_DIR / "compare_sound_sounds.png"),
                "communications": str(OUT_DIR / "compare_sound_comms.png"),
                "light": str(OUT_DIR / "compare_sound_light.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        if xvfb.poll() is None:
            xvfb.terminate()
            try:
                xvfb.wait(timeout=2.0)
            except Exception:
                xvfb.kill()
                xvfb.wait()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
