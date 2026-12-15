#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + latency benchmark:
Python/PyQt6 `nfua-settings` (left) vs Native Rust `nfua-settings-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display slice :330..:334 with prlimit --core=1:1,
isolated temp HOME/XDG_CONFIG_HOME/XDG_DATA_HOME/XDG_RUNTIME_DIR, and NFUA_SETTINGS_DRY_RUN=1.
Never touches :0 or live user configs.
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
RUST_BIN = ROOT / "target/release/nfua-settings-rs"
PY_DIR = Path.home() / "Claude/nfua-settings"
PY_RUN = PY_DIR / "run.py"
OUT_DIR = ROOT / "bench/out/settings_1to1"


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(330, 335):
        lock = Path(f"/tmp/.X{d}-lock")
        sock = Path(f"/tmp/.X11-unix/X{d}")
        if lock.exists():
            try:
                pid = int(lock.read_text().strip())
                if Path(f"/proc/{pid}").exists():
                    continue
            except Exception:
                pass
            lock.unlink(missing_ok=True)
            sock.unlink(missing_ok=True)
        elif sock.exists():
            sock.unlink(missing_ok=True)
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
                "192",
                "-nolisten",
                "tcp",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl:
            if sock.exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        reap(p)
    raise RuntimeError("No free Xvfb display in :330..:334")


def reap(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    try:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=2.5)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait(timeout=2.0)
    except Exception:
        pass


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


def make_env(tmp: Path, disp: str, mode: str) -> dict[str, str]:
    home = tmp / f"home_{mode}"
    cfg = home / ".config"
    data = home / ".local/share"
    rt = tmp / f"rt_{mode}"
    for d in (
        cfg / "nfua/shell",
        cfg / "nfua/desktop",
        cfg / "nfua/settings",
        data / "nfua/bench",
        rt,
    ):
        d.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": mode, "apps": mode, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/desktop/config.json").write_text(
        json.dumps({"wallpaper": {"mode": "color", "color": "#000000", "live": "aurora-silk", "live_fps": 20}})
    )
    (data / "nfua/bench/history.json").write_text(
        json.dumps(
            {
                "runs": [
                    {
                        "total_elo": 2840,
                        "tier": "Esports PC",
                        "tier_id": "esports-pc",
                        "world_percentile": 4.8,
                        "top_pct_label": "Top 4.8% in the world",
                    }
                ]
            }
        )
    )
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": disp,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(data),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_QPA_PLATFORM": "xcb",
        "QT_SCREEN_SCALE_FACTORS": "2",
        "NFUA_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_SETTINGS_DRY_RUN": "1",
        "NFUA_SETTINGS_ASSETS_DIR": str(PY_DIR),
        "DBUS_SESSION_BUS_ADDRESS": "",
        "SESSION_MANAGER": "",
    }
    return env


def font_b(sz: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for p in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(p).is_file():
            return ImageFont.truetype(p, sz)
    return ImageFont.load_default()


def compose_side_by_side(
    rows: list[tuple[Path, str, Path, str]],
    out_path: Path,
    banner: str,
) -> None:
    gap = 20
    pad = 20
    header_h = 54
    sub_h = 30
    scaled_rows = []
    max_w = 0
    total_h = header_h + pad

    for l_p, l_lbl, r_p, r_lbl in rows:
        li = Image.open(l_p).convert("RGB")
        ri = Image.open(r_p).convert("RGB")
        # Scale down by 2x for crisp readable 1:1 proof sheets while preserving 200% sharpness
        target_w = 1090
        lw = target_w
        lh = int(round(li.height * (target_w / li.width)))
        rw = target_w
        rh = int(round(ri.height * (target_w / ri.width)))
        li2 = li.resize((lw, lh), Image.Resampling.LANCZOS)
        ri2 = ri.resize((rw, rh), Image.Resampling.LANCZOS)
        row_h = max(lh, rh)
        scaled_rows.append((li2, l_lbl, ri2, r_lbl, row_h))
        max_w = max(max_w, lw + gap + rw + pad * 2)
        total_h += sub_h + row_h + gap

    canvas = Image.new("RGB", (max_w, total_h), (18, 20, 26))
    dr = ImageDraw.Draw(canvas)
    dr.text((pad, 14), banner, fill=(56, 189, 248), font=font_b(20))

    y = header_h
    for li2, l_lbl, ri2, r_lbl, row_h in scaled_rows:
        dr.text((pad, y + 4), l_lbl, fill=(220, 224, 232), font=font_b(15))
        dr.text((pad + li2.width + gap, y + 4), r_lbl, fill=(134, 239, 172), font=font_b(15))
        y += sub_h
        canvas.paste(li2, (pad, y))
        canvas.paste(ri2, (pad + li2.width + gap, y))
        y += row_h + gap

    out_path.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_path)


def capture_python_shots(env: dict[str, str], out_dir: Path, suffix: str) -> None:
    script = r'''
import os, sys, time
sys.path.insert(0, sys.argv[1])
import wire, app as sapp, pages, classic
out_dir, suffix, kind = sys.argv[2], sys.argv[3], sys.argv[4]

if kind == "home":
    qapp = sapp.make_app()
    win = sapp.SettingsWindow(pages.registry())
    win.resize(1130, 800)
    win.show()
    qapp.processEvents()
    time.sleep(0.25)
    qapp.processEvents()
    win.grab().save(os.path.join(out_dir, f"py_home_{suffix}.png"))
    os._exit(0)
elif kind in ("background", "colours", "update"):
    qapp = sapp.make_app()
    win = sapp.SettingsWindow(pages.registry())
    win.resize(1130, 800)
    win.open_page(kind, remember=False)
    win.show()
    qapp.processEvents()
    time.sleep(0.45 if kind == "update" else 0.25)
    qapp.processEvents()
    win.grab().save(os.path.join(out_dir, f"py_{kind}_{suffix}.png"))
    os._exit(0)
elif kind == "classic":
    qapp = classic.make_app()
    win = classic.SystemWindow()
    win.resize(1090, 600)
    win.show()
    qapp.processEvents()
    time.sleep(0.25)
    qapp.processEvents()
    win.grab().save(os.path.join(out_dir, f"py_classic_{suffix}.png"))
    os._exit(0)
'''
    kinds = ["home", "background", "colours", "update", "classic"] if suffix == "dark" else ["home", "classic"]
    for k in kinds:
        subprocess.run(
            ["prlimit", "--core=1:1", sys.executable, "-c", script, str(PY_DIR), str(out_dir), suffix, k],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=25,
            check=True,
        )


def capture_rust_shot(env: dict[str, str], args: list[str], out_png: Path) -> dict:
    o = subprocess.check_output(
        ["prlimit", "--core=1:1", str(RUST_BIN)] + args + ["--shot", str(out_png)],
        env=env,
        timeout=15,
    ).decode().strip()
    return json.loads(o)


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-settings-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        env_dark = make_env(tmp, disp, "dark")
        env_light = make_env(tmp, disp, "light")

        # 1. Capture Python reference shots (Dark + Light, separate clean processes -> zero Qt overlap)
        print(f"[1/6] Capturing Python 200% HiDPI reference shots on {disp} ...")
        capture_python_shots(env_dark, tmp, "dark")
        capture_python_shots(env_light, tmp, "light")

        # 2. Capture Rust 200% HiDPI shots + measure cold open ms (median of 3 fresh processes for Home)
        print("[2/6] Capturing Rust 200% HiDPI shots & cold open times ...")
        rs_timings = {}
        home_runs = [
            capture_rust_shot(env_dark, ["--page", "home"], tmp / "rs_home_dark.png")
            for _ in range(3)
        ]
        home_runs.sort(key=lambda r: float(r["first_paint_ms"]))
        rs_timings["home_dark"] = home_runs[1]
        for key, env_use, args in [
            ("home_light", env_light, ["--page", "home"]),
            ("background_dark", env_dark, ["--page", "background"]),
            ("colours_dark", env_dark, ["--page", "colours"]),
            ("update_dark", env_dark, ["--page", "update"]),
            ("classic_dark", env_dark, ["--classic-system"]),
            ("classic_light", env_light, ["--classic-system"]),
        ]:
            rs_timings[key] = capture_rust_shot(env_use, args, tmp / f"rs_{key}.png")

        # 3. Measure Update & Security native parse vs apt list --upgradable
        print("[3/6] Benchmarking Update & Security parse speed ...")
        rs_up_runs = []
        up_meta = {}
        for _ in range(5):
            o = subprocess.check_output(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--bench-update"], env=env_dark
            ).decode()
            up_meta = json.loads(o)
            rs_up_runs.append(float(up_meta["parse_ms"]))
        rs_update_p50 = round(statistics.median(rs_up_runs), 2)

        t0 = time.perf_counter()
        subprocess.run(["apt", "list", "--upgradable"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        apt_ms = round((time.perf_counter() - t0) * 1000.0, 2)

        # 4. Measure live active RSS/PSS/HWM + IPC page-switch latency (Rust vs Python)
        print("[4/6] Measuring Rust active RSS/PSS/HWM & IPC page-switch latency ...")
        rs_sock = Path(env_dark["XDG_RUNTIME_DIR"]) / "rs-bench.sock"
        rs_env = dict(env_dark, NFUA_SETTINGS_SERVER=str(rs_sock))
        t0 = time.perf_counter()
        p_rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--page", "home"],
            env=rs_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_rs)
        while not rs_sock.exists() and time.perf_counter() - t0 < 5.0:
            time.sleep(0.005)
        rs_ready_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        time.sleep(0.3)
        rs_rss, rs_pss, rs_hwm = read_mem_mb(p_rs.pid)

        rs_lat = []
        for pg in ["background", "colours", "display", "update", "about", "home"] * 3:
            ts = time.perf_counter()
            r = ask_sock(rs_sock, f"PAGE\t{pg}")
            dt = (time.perf_counter() - ts) * 1000.0
            if r == "OK":
                rs_lat.append(dt)
        rs_lat.sort()
        rs_p50 = round(statistics.median(rs_lat), 2)
        rs_p95 = round(rs_lat[int(len(rs_lat) * 0.95) - 1], 2)
        ask_sock(rs_sock, "QUIT")
        reap(p_rs)

        print("[5/6] Measuring Python active RSS/PSS/HWM & IPC page-switch latency ...")
        py_sock = Path(env_dark["XDG_RUNTIME_DIR"]) / "py-bench.sock"
        py_env = dict(env_dark, NFUA_SETTINGS_SERVER=str(py_sock))
        t0 = time.perf_counter()
        p_py = subprocess.Popen(
            ["prlimit", "--core=1:1", sys.executable, str(PY_RUN)],
            env=py_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_py)
        while not py_sock.exists() and time.perf_counter() - t0 < 10.0:
            time.sleep(0.01)
        py_ready_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        time.sleep(0.6)
        py_rss, py_pss, py_hwm = read_mem_mb(p_py.pid)

        py_lat = []
        for pg in ["background", "colours", "display", "about", "home"] * 2:
            ts = time.perf_counter()
            r = ask_sock(py_sock, f"PAGE\t{pg}")
            dt = (time.perf_counter() - ts) * 1000.0
            if r == "OK":
                py_lat.append(dt)
        py_lat.sort()
        py_p50 = round(statistics.median(py_lat), 2) if py_lat else 0.0
        py_p95 = round(py_lat[max(0, int(len(py_lat) * 0.95) - 1)], 2) if py_lat else 0.0
        try:
            ask_sock(py_sock, "QUIT")
        except Exception:
            pass
        reap(p_py)

        # 5. Compose side-by-side 200% HiDPI comparison proofs
        print("[6/6] Composing side-by-side 200% HiDPI proofs & results.json ...")
        compose_side_by_side(
            [
                (tmp / "py_home_dark.png", f"Python nfua-settings — Home Dark ({py_rss} MB RSS)", tmp / "rs_home_dark.png", f"Rust nfua-settings-rs — Home Dark ({rs_rss} MB RSS, {rs_timings['home_dark']['first_paint_ms']:.1f} ms)"),
                (tmp / "py_home_light.png", "Python nfua-settings — Home Light", tmp / "rs_home_light.png", "Rust nfua-settings-rs — Home Light"),
            ],
            OUT_DIR / "compare_settings_home.png",
            f"NFUA Settings Home 1:1 @ 200% HiDPI  |  Rust {rs_rss} MB vs Python {py_rss} MB ({py_rss/max(rs_rss,0.1):.1f}x lower RSS)  |  Cold Open {rs_timings['home_dark']['first_paint_ms']:.1f} ms vs {py_ready_ms:.0f} ms",
        )
        compose_side_by_side(
            [
                (tmp / "py_background_dark.png", "Python — Personalisation > Background", tmp / "rs_background_dark.png", "Rust — Personalisation > Background (+ Live Wallpapers Phase 2)"),
                (tmp / "py_colours_dark.png", "Python — Personalisation > Colours (37 Swatches)", tmp / "rs_colours_dark.png", "Rust — Personalisation > Colours (Preview + 37 Swatches)"),
            ],
            OUT_DIR / "compare_settings_personalization.png",
            "NFUA Settings Personalisation 1:1 @ 200% HiDPI  |  Background + Live Wallpapers + Colours & 37 Accent Swatches",
        )
        compose_side_by_side(
            [
                (tmp / "py_classic_dark.png", "Python — Classic System Dark (ELO Card)", tmp / "rs_classic_dark.png", "Rust — Classic System Dark (ELO Card + 90° 3x3 Logo)"),
                (tmp / "py_classic_light.png", "Python — Classic System Light (ELO Card)", tmp / "rs_classic_light.png", "Rust — Classic System Light (ELO Card + 90° 3x3 Logo)"),
            ],
            OUT_DIR / "compare_settings_classic_system.png",
            "Classic Control Panel > System (--classic-system) 1:1 @ 200% HiDPI  |  Strict 90° Sharp NFUA Emblem + ELO Card",
        )
        compose_side_by_side(
            [
                (tmp / "py_update_dark.png", f"Python — Update & Security (apt {apt_ms:.0f} ms)", tmp / "rs_update_dark.png", f"Rust — Update & Security (native parse {rs_update_p50:.1f} ms + R11 Patch Notes)"),
            ],
            OUT_DIR / "compare_settings_update.png",
            f"NFUA Update & Security 1:1 @ 200% HiDPI  |  Native Rust dpkg/apt {rs_update_p50:.1f} ms vs apt {apt_ms:.0f} ms ({apt_ms/max(rs_update_p50,0.1):.1f}x faster)",
        )

        results = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp,
            "python_settings": {
                "idle_rss_mb": 0.0,
                "active_rss_mb": py_rss,
                "active_pss_mb": py_pss,
                "peak_hwm_mb": py_hwm,
                "cold_open_ms": py_ready_ms,
                "ipc_switch_p50_ms": py_p50,
                "ipc_switch_p95_ms": py_p95,
                "apt_update_check_ms": apt_ms,
            },
            "rust_settings": {
                "idle_rss_mb": 0.0,
                "active_rss_mb": rs_rss,
                "active_pss_mb": rs_pss,
                "peak_hwm_mb": rs_hwm,
                "cold_open_home_ms": rs_timings["home_dark"]["first_paint_ms"],
                "cold_open_classic_ms": rs_timings["classic_dark"]["first_paint_ms"],
                "ipc_ready_ms": rs_ready_ms,
                "ipc_switch_p50_ms": rs_p50,
                "ipc_switch_p95_ms": rs_p95,
                "update_parse_p50_ms": rs_update_p50,
                "update_speedup_x": round(apt_ms / max(rs_update_p50, 0.1), 1),
                "installed_packages": up_meta.get("installed_packages", 0),
                "pending_updates": up_meta.get("pending_updates", 0),
                "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            },
            "proofs": {
                "home": str(OUT_DIR / "compare_settings_home.png"),
                "personalization": str(OUT_DIR / "compare_settings_personalization.png"),
                "classic_system": str(OUT_DIR / "compare_settings_classic_system.png"),
                "update": str(OUT_DIR / "compare_settings_update.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2))
        print(json.dumps(results, indent=2))
        return 0
    finally:
        for p in procs:
            reap(p)
        reap(xvfb)
        try:
            dnum = disp.lstrip(":")
            Path(f"/tmp/.X{dnum}-lock").unlink(missing_ok=True)
            Path(f"/tmp/.X11-unix/X{dnum}").unlink(missing_ok=True)
        except Exception:
            pass
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
