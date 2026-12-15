#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency benchmark:
Python/PyQt6 `nfua-filedialog` (left) vs Rust `nfua-filedialog-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :325..:329 + private dbus-daemon + prlimit --core=1:1.
Never touches :0 or live user configs or the live session D-Bus.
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
RUST_BIN = ROOT / "target/release/nfua-filedialog-rs"
PY_PORTAL = Path.home() / "Claude/nfua-filedialog/portal.py"
OUT_DIR = ROOT / "bench/out/filedialog_1to1"


def read_mem_mb(pid: int) -> tuple[float, float]:
    rss_kb = 0.0
    pss_kb = 0.0
    try:
        for ln in Path(f"/proc/{pid}/status").read_text().splitlines():
            if ln.startswith("VmRSS:"):
                rss_kb = float(ln.split()[1])
                break
    except OSError:
        pass
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Pss:"):
                pss_kb = float(ln.split()[1])
                break
    except OSError:
        pass
    return (round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2))


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(325, 330):
        if Path(f"/tmp/.X{d}-lock").exists():
            continue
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
        reap(p)
    raise RuntimeError("No free Xvfb display in :325..:329")


def start_private_dbus(rt: Path) -> tuple[str, subprocess.Popen]:
    sock = rt / "bus.sock"
    addr = f"unix:path={sock}"
    p = subprocess.Popen(
        ["dbus-daemon", "--session", "--nofork", f"--address={addr}"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    dl = time.monotonic() + 3.0
    while time.monotonic() < dl:
        if sock.exists():
            return addr, p
        if p.poll() is not None:
            break
        time.sleep(0.02)
    reap(p)
    raise RuntimeError("Private dbus-daemon failed to start")


def make_env(display: str, tmp: Path, theme: str, bus_addr: str = "") -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/filedialog").mkdir(parents=True, exist_ok=True)
    (home / "Desktop").mkdir(parents=True, exist_ok=True)
    (home / "Downloads").mkdir(parents=True, exist_ok=True)
    (home / "Documents").mkdir(parents=True, exist_ok=True)
    (home / "Pictures").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
    }
    if bus_addr:
        env["DBUS_SESSION_BUS_ADDRESS"] = bus_addr
    return env


def grab_root_crop(display: str, out_png: Path) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); scr = app.primaryScreen(); "
            "pm = scr.grabWindow(0); pm.save(sys.argv[1])",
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


def ask_sock(sock_path: Path, cmd: str) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(3.0)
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


def compose_2x2(
    top_left: Path,
    top_right: Path,
    bot_left: Path,
    bot_right: Path,
    out_path: Path,
    tl_lbl: str,
    tr_lbl: str,
    bl_lbl: str,
    br_lbl: str,
) -> None:
    ims = [Image.open(p).convert("RGB") for p in (top_left, top_right, bot_left, bot_right)]
    col0_w = max(ims[0].width, ims[2].width)
    col1_w = max(ims[1].width, ims[3].width)
    row0_h = max(ims[0].height, ims[1].height)
    row1_h = max(ims[2].height, ims[3].height)
    pad = 24
    hdr = 48
    total_w = col0_w + col1_w + pad * 3
    total_h = row0_h + row1_h + hdr * 2 + pad * 3
    canvas = Image.new("RGB", (total_w, total_h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
    except OSError:
        font = ImageFont.load_default()

    # Row 0 (Dark)
    draw.text((pad, 12), tl_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + col0_w, 12), tr_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(ims[0], (pad, hdr))
    canvas.paste(ims[1], (pad * 2 + col0_w, hdr))

    # Row 1 (Light)
    y1 = hdr + row0_h + pad
    draw.text((pad, y1 + 12), bl_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + col0_w, y1 + 12), br_lbl, fill=(90, 210, 255), font=font)
    canvas.paste(ims[2], (pad, y1 + hdr))
    canvas.paste(ims[3], (pad * 2 + col0_w, y1 + hdr))
    canvas.save(out_path)


def compose_side_by_side(
    left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str
) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    target_h = max(l_im.height, r_im.height)
    pad = 24
    hdr = 48
    total_w = l_im.width + r_im.width + pad * 3
    total_h = target_h + hdr + pad * 2
    canvas = Image.new("RGB", (total_w, total_h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 22)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 12), left_lbl, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + l_im.width, 12), right_lbl, fill=(90, 210, 255), font=font)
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


def p95(vals: list[float]) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, int(round(0.95 * (len(s) - 1))))
    return round(s[idx], 2)


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_PORTAL.exists():
        raise SystemExit(f"Python reference not found: {PY_PORTAL}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-fd-"))
    sample_dir = tmp / "sample_docs"
    (sample_dir / "Archive").mkdir(parents=True)
    (sample_dir / "Projects").mkdir(parents=True)
    (sample_dir / "notes.txt").write_text("Hello world\n" * 40, encoding="utf-8")
    (sample_dir / "README.md").write_text("# Sample Readme\n", encoding="utf-8")
    (sample_dir / "photo.png").write_bytes(b"\x89PNG\r\n\x1a\n" + b"0" * 48000)

    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # ------------------------------------------------------------------
        # 1. Rust cold-start & wake-to-paint latency (7 runs)
        # ------------------------------------------------------------------
        rs_open_runs: list[float] = []
        rs_wall_runs: list[float] = []
        for idx in range(7):
            env_c = make_env(disp, tmp / f"rs_cold_{idx}", "dark")
            shot_p = tmp / f"rs_cold_{idx}.png"
            t0 = time.perf_counter()
            r = subprocess.run(
                [
                    "prlimit",
                    "--core=1:1",
                    str(RUST_BIN),
                    "--open",
                    "--dir",
                    str(sample_dir),
                    "--filter",
                    "Text Documents|*.txt;*.md",
                    "--filter",
                    "All Files|*",
                    "--shot",
                    str(shot_p),
                ],
                env=env_c,
                capture_output=True,
                text=True,
                check=True,
            )
            wall_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            info = json.loads(r.stdout.strip())
            rs_open_runs.append(round(float(info["open_ms"]), 2))
            rs_wall_runs.append(wall_ms)

        # ------------------------------------------------------------------
        # 2. Rust portal daemon idle RSS/PSS + portal wake-to-paint + Dark/Light shots
        # ------------------------------------------------------------------
        rs_env_root = tmp / "rs_portal"
        (rs_env_root / "rt").mkdir(parents=True, exist_ok=True)
        rs_bus, rs_dbus = start_private_dbus(rs_env_root / "rt")
        procs.append(rs_dbus)
        env_rs_p = make_env(disp, rs_env_root, "dark", rs_bus)
        rs_marks = rs_env_root / "marks.jsonl"
        env_rs_p["NFUA_FILEDIALOG_MARKS"] = str(rs_marks)
        rs_daemon = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--serve"],
            env=env_rs_p,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(rs_daemon)
        time.sleep(0.35)
        rs_idle_rss, rs_idle_pss = read_mem_mb(rs_daemon.pid)

        # Measure real D-Bus portal wake-to-paint latency (5 runs, matching Python portal benchmark!)
        rs_portal_paint_runs: list[float] = []
        for idx in range(5):
            req_path = f"/org/freedesktop/portal/desktop/request/1/rs_bench_{idx}"
            caller_code = f"""
import dbus
bus = dbus.SessionBus()
fc = dbus.Interface(bus.get_object('org.freedesktop.impl.portal.desktop.nfua', '/org/freedesktop/portal/desktop'), 'org.freedesktop.impl.portal.FileChooser')
opts = {{
    'current_folder': dbus.ByteArray(b'{sample_dir}\\x00'),
    'filters': dbus.Array([
        dbus.Struct(('Text Documents', dbus.Array([dbus.Struct((dbus.UInt32(0), '*.txt'), signature='us'), dbus.Struct((dbus.UInt32(0), '*.md'), signature='us')], signature='(us)')), signature='sa(us)'),
        dbus.Struct(('All Files', dbus.Array([dbus.Struct((dbus.UInt32(0), '*'), signature='us')], signature='(us)')), signature='sa(us)'),
    ], signature='(sa(us))'),
}}
fc.OpenFile('{req_path}', 'org.test.Bench', '', 'Open', dbus.Dictionary(opts, signature='sv'))
"""
            cp = subprocess.Popen(
                ["python3", "-c", caller_code],
                env=env_rs_p,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(cp)
            dl = time.monotonic() + 3.0
            while time.monotonic() < dl:
                if rs_marks.exists() and len(rs_marks.read_text().splitlines()) > idx:
                    break
                time.sleep(0.01)
            subprocess.run(
                [
                    "python3",
                    "-c",
                    f"import dbus; bus=dbus.SessionBus(); r=dbus.Interface(bus.get_object('org.freedesktop.impl.portal.desktop.nfua', '{req_path}'), 'org.freedesktop.impl.portal.Request'); r.Close()",
                ],
                env=env_rs_p,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            reap(cp)
            time.sleep(0.05)

        if rs_marks.exists():
            for ln in rs_marks.read_text().splitlines():
                try:
                    rec = json.loads(ln)
                    if rec.get("ev") == "painted" and "dt_ms" in rec:
                        rs_portal_paint_runs.append(round(float(rec["dt_ms"]), 2))
                except Exception:
                    pass

        # Capture Rust live Open/Save/Folder (Dark + Light) and measure active RSS/PSS
        rs_active_rss = 0.0
        rs_active_pss = 0.0
        for dlg_kind in ("open", "save", "folder"):
            for th in ("dark", "light"):
                if dlg_kind == "folder" and th == "light":
                    continue
                e = make_env(disp, tmp / f"rs_shot_{dlg_kind}_{th}", th)
                sock = Path(e["XDG_RUNTIME_DIR"]) / f"fd_{dlg_kind}_{th}.sock"
                cmd = [
                    "prlimit",
                    "--core=1:1",
                    str(RUST_BIN),
                    f"--{dlg_kind}",
                    "--dir",
                    str(sample_dir),
                    "--theme",
                    th,
                    "--test-sock",
                    str(sock),
                ]
                if dlg_kind in ("open", "save"):
                    cmd += [
                        "--filter",
                        "Text Documents|*.txt;*.md",
                        "--filter",
                        "All Files|*",
                    ]
                if dlg_kind == "save":
                    cmd += ["--name", "report.txt"]
                p = subprocess.Popen(cmd, env=e, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                procs.append(p)
                dl = time.monotonic() + 4.0
                while time.monotonic() < dl:
                    if sock.exists():
                        try:
                            if ask_sock(sock, "PING") == "PONG":
                                break
                        except OSError:
                            pass
                    time.sleep(0.02)
                time.sleep(0.12)
                if dlg_kind == "open" and th == "dark":
                    rs_active_rss, rs_active_pss = read_mem_mb(p.pid)
                ask_sock(sock, f"SHOT {raw_dir / f'rs_{dlg_kind}_{th}.png'}")
                ask_sock(sock, "QUIT")
                reap(p)

        reap(rs_daemon)
        reap(rs_dbus)

        # ------------------------------------------------------------------
        # 3. Python portal daemon idle RSS/PSS + wake-to-paint + active RSS/PSS + shots
        # ------------------------------------------------------------------
        py_idle_rss = 0.0
        py_idle_pss = 0.0
        py_active_rss = 0.0
        py_active_pss = 0.0
        py_paint_runs: list[float] = []
        py_cold_ms = 0.0

        for th in ("dark", "light"):
            py_root = tmp / f"py_{th}"
            (py_root / "rt").mkdir(parents=True, exist_ok=True)
            py_bus, py_dbus = start_private_dbus(py_root / "rt")
            procs.append(py_dbus)
            env_py = make_env(disp, py_root, th, py_bus)
            marks_file = py_root / "marks.jsonl"
            env_py["NFUA_FILEDIALOG_MARKS"] = str(marks_file)

            t_py0 = time.perf_counter()
            py_daemon = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_PORTAL)],
                env=env_py,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            procs.append(py_daemon)
            dl = time.monotonic() + 8.0
            while time.monotonic() < dl:
                if marks_file.exists() and '"on_bus"' in marks_file.read_text(errors="ignore"):
                    break
                time.sleep(0.03)
            if th == "dark":
                py_cold_ms = round((time.perf_counter() - t_py0) * 1000.0, 2)
                time.sleep(0.3)
                py_idle_rss, py_idle_pss = read_mem_mb(py_daemon.pid)

            for dlg_kind in ("open", "save", "folder"):
                if th == "light" and dlg_kind == "folder":
                    continue
                req_path = f"/org/freedesktop/portal/desktop/request/1/ab_{th}_{dlg_kind}"
                caller_code = f"""
import dbus
bus = dbus.SessionBus()
fc = dbus.Interface(bus.get_object('org.freedesktop.impl.portal.desktop.nfua', '/org/freedesktop/portal/desktop'), 'org.freedesktop.impl.portal.FileChooser')
opts = {{
    'current_folder': dbus.ByteArray(b'{sample_dir}\\x00'),
    'filters': dbus.Array([
        dbus.Struct(('Text Documents', dbus.Array([dbus.Struct((dbus.UInt32(0), '*.txt'), signature='us'), dbus.Struct((dbus.UInt32(0), '*.md'), signature='us')], signature='(us)')), signature='sa(us)'),
        dbus.Struct(('All Files', dbus.Array([dbus.Struct((dbus.UInt32(0), '*'), signature='us')], signature='(us)')), signature='sa(us)'),
    ], signature='(sa(us))'),
}}
if '{dlg_kind}' == 'save':
    opts['current_name'] = 'report.txt'
    fc.SaveFile('{req_path}', 'org.test.Bench', '', 'Save As', dbus.Dictionary(opts, signature='sv'))
elif '{dlg_kind}' == 'folder':
    opts['directory'] = True
    fc.OpenFile('{req_path}', 'org.test.Bench', '', 'Select Folder', dbus.Dictionary(opts, signature='sv'))
else:
    fc.OpenFile('{req_path}', 'org.test.Bench', '', 'Open', dbus.Dictionary(opts, signature='sv'))
"""
                cp = subprocess.Popen(
                    ["python3", "-c", caller_code],
                    env=env_py,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                procs.append(cp)
                time.sleep(0.95)
                if th == "dark" and dlg_kind == "open":
                    py_active_rss, py_active_pss = read_mem_mb(py_daemon.pid)
                grab_root_crop(disp, raw_dir / f"py_{dlg_kind}_{th}.png")
                subprocess.run(
                    [
                        "python3",
                        "-c",
                        f"import dbus; bus=dbus.SessionBus(); r=dbus.Interface(bus.get_object('org.freedesktop.impl.portal.desktop.nfua', '{req_path}'), 'org.freedesktop.impl.portal.Request'); r.Close()",
                    ],
                    env=env_py,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                reap(cp)
                time.sleep(0.25)

            if marks_file.exists():
                for ln in marks_file.read_text().splitlines():
                    try:
                        rec = json.loads(ln)
                        if rec.get("ev") == "painted" and "dt_ms" in rec:
                            py_paint_runs.append(round(float(rec["dt_ms"]), 2))
                    except Exception:
                        pass

            reap(py_daemon)
            reap(py_dbus)

        # ------------------------------------------------------------------
        # 4. Compose 200% HiDPI side-by-side comparison proofs
        # ------------------------------------------------------------------
        rs_p50 = round(statistics.median(rs_open_runs), 2)
        rs_p95 = p95(rs_open_runs)
        rs_portal_p50 = (
            round(statistics.median(rs_portal_paint_runs), 2)
            if rs_portal_paint_runs
            else rs_p50
        )
        rs_portal_p95 = p95(rs_portal_paint_runs) if rs_portal_paint_runs else rs_p95
        py_p50 = round(statistics.median(py_paint_runs), 2) if py_paint_runs else 0.0
        py_p95 = p95(py_paint_runs)

        compose_2x2(
            raw_dir / "py_open_dark.png",
            raw_dir / "rs_open_dark.png",
            raw_dir / "py_open_light.png",
            raw_dir / "rs_open_light.png",
            OUT_DIR / "compare_filedialog_open.png",
            f"Python/PyQt6 Open (Dark) — {py_active_rss:.1f} MB RSS / {py_p50:.1f} ms",
            f"Rust nfua-filedialog-rs Open (Dark) — {rs_active_rss:.1f} MB RSS / {rs_portal_p50:.1f} ms",
            "Python/PyQt6 Open (Light)",
            "Rust nfua-filedialog-rs Open (Light)",
        )
        compose_2x2(
            raw_dir / "py_save_dark.png",
            raw_dir / "rs_save_dark.png",
            raw_dir / "py_save_light.png",
            raw_dir / "rs_save_light.png",
            OUT_DIR / "compare_filedialog_save.png",
            "Python/PyQt6 Save As (Dark)",
            "Rust nfua-filedialog-rs Save As (Dark)",
            "Python/PyQt6 Save As (Light)",
            "Rust nfua-filedialog-rs Save As (Light)",
        )
        compose_side_by_side(
            raw_dir / "py_folder_dark.png",
            raw_dir / "rs_folder_dark.png",
            OUT_DIR / "compare_filedialog_folder.png",
            "Python/PyQt6 Select Folder (Dark)",
            "Rust nfua-filedialog-rs Select Folder (Dark)",
        )

        results = {
            "app": "nfua-filedialog-rs",
            "scale": "200% HiDPI (3840x2160)",
            "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            "python": {
                "idle_rss_mb": py_idle_rss,
                "idle_pss_mb": py_idle_pss,
                "active_rss_mb": py_active_rss,
                "active_pss_mb": py_active_pss,
                "daemon_cold_start_ms": py_cold_ms,
                "wake_to_paint_p50_ms": py_p50,
                "wake_to_paint_p95_ms": py_p95,
                "paint_runs_ms": py_paint_runs,
            },
            "rust": {
                "idle_rss_mb": rs_idle_rss,
                "idle_pss_mb": rs_idle_pss,
                "active_rss_mb": rs_active_rss,
                "active_pss_mb": rs_active_pss,
                "cold_start_p50_ms": rs_p50,
                "cold_start_p95_ms": rs_p95,
                "wake_to_paint_p50_ms": rs_portal_p50,
                "wake_to_paint_p95_ms": rs_portal_p95,
                "portal_paint_runs_ms": rs_portal_paint_runs,
                "wall_p50_ms": round(statistics.median(rs_wall_runs), 2),
                "open_runs_ms": rs_open_runs,
            },
            "savings": {
                "idle_rss_ratio": round(py_idle_rss / max(rs_idle_rss, 0.01), 2),
                "active_rss_ratio": round(py_active_rss / max(rs_active_rss, 0.01), 2),
                "portal_paint_speedup": round(py_p50 / max(rs_portal_p50, 0.01), 2) if py_p50 else 0.0,
            },
            "proofs": [
                str(OUT_DIR / "compare_filedialog_open.png"),
                str(OUT_DIR / "compare_filedialog_save.png"),
                str(OUT_DIR / "compare_filedialog_folder.png"),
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
