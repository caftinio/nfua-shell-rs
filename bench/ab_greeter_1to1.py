#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + startup + latency benchmark:
Python/PyQt6 `nfua-greeter` (left) vs Rust `nfua-greeter-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :335..:339 with `prlimit --core=1:1`, private
HOME / XDG_RUNTIME_DIR / XDG_CONFIG_HOME / XDG_CACHE_HOME, and MockBackend/demo mode ONLY.
NEVER restarts LightDM, NEVER runs sudo, NEVER touches /etc/lightdm or DISPLAY=:0.

Outputs:
  - bench/out/greeter_1to1/compare_greeter_clock.png
  - bench/out/greeter_1to1/compare_greeter_login.png
  - bench/out/greeter_1to1/compare_greeter_menus.png
  - bench/out/greeter_1to1/results.json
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
RUST_BIN = ROOT / "target" / "release" / "nfua-greeter-rs"
PY_GREETER = Path.home() / "Claude" / "nfua-greeter" / "greeter" / "greeter.py"
OUT_DIR = ROOT / "bench" / "out" / "greeter_1to1"
FIXED_TIME = "2026-12-02 10:24"


def start_xvfb(lo: int = 335, hi: int = 339) -> tuple[str, subprocess.Popen]:
    for d in range(lo, hi + 1):
        lock = Path(f"/tmp/.X{d}-lock")
        sock = Path(f"/tmp/.X11-unix/X{d}")
        if lock.exists() or sock.exists():
            continue
        p = subprocess.Popen(
            [
                "prlimit",
                "--core=1:1",
                "Xvfb",
                f":{d}",
                "-screen",
                "0",
                "3840x2160x24",
                "-nolisten",
                "tcp",
                "-dpi",
                "192",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 4.0
        while time.monotonic() < dl:
            if sock.exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        reap(p)
    raise RuntimeError(f"No free Xvfb display in :{lo}..:{hi}")


def reap(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    try:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait(timeout=2.0)
    except OSError:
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
    return round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2)


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    cands = (
        [
            "/usr/share/fonts/truetype/msttcorefonts/Arial_Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ]
        if bold
        else [
            "/usr/share/fonts/truetype/msttcorefonts/Arial.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
    )
    for p in cands:
        if Path(p).is_file():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def make_side_by_side(
    left_png: Path,
    right_png: Path,
    out_png: Path,
    banner: str,
    left_label: str,
    right_label: str,
    pane_w: int = 1280,
) -> None:
    l_im = Image.open(left_png).convert("RGB")
    r_im = Image.open(right_png).convert("RGB")
    pane_h = round(pane_w * l_im.height / l_im.width)
    l_im = l_im.resize((pane_w, pane_h), Image.Resampling.LANCZOS)
    r_im = r_im.resize((pane_w, pane_h), Image.Resampling.LANCZOS)

    pad = 24
    header_h = 64
    sub_h = 34
    cw = pane_w * 2 + pad * 3
    ch = header_h + sub_h + pane_h + pad * 2
    canvas = Image.new("RGB", (cw, ch), (14, 18, 26))
    dr = ImageDraw.Draw(canvas)
    dr.text((pad, 18), banner, fill=(116, 212, 255), font=load_font(22, bold=True))
    dr.text((pad, header_h), left_label, fill=(224, 232, 242), font=load_font(16, bold=True))
    dr.text(
        (pad * 2 + pane_w, header_h),
        right_label,
        fill=(134, 239, 172),
        font=load_font(16, bold=True),
    )

    y0 = header_h + sub_h
    canvas.paste(l_im, (pad, y0))
    canvas.paste(r_im, (pad * 2 + pane_w, y0))
    dr.rectangle([pad - 1, y0 - 1, pad + pane_w, y0 + pane_h], outline=(62, 74, 92), width=1)
    dr.rectangle(
        [pad * 2 + pane_w - 1, y0 - 1, pad * 2 + pane_w * 2, y0 + pane_h],
        outline=(56, 189, 248),
        width=1,
    )
    canvas.save(out_png)


def make_grid_2x2(
    tiles: list[tuple[Path, str]],
    out_png: Path,
    banner: str,
    pane_w: int = 960,
) -> None:
    ims = [Image.open(p).convert("RGB") for p, _ in tiles]
    pane_h = round(pane_w * ims[0].height / ims[0].width)
    ims = [im.resize((pane_w, pane_h), Image.Resampling.LANCZOS) for im in ims]

    pad = 20
    header_h = 56
    sub_h = 28
    cw = pane_w * 2 + pad * 3
    ch = header_h + (sub_h + pane_h + pad) * 2 + pad
    canvas = Image.new("RGB", (cw, ch), (14, 18, 26))
    dr = ImageDraw.Draw(canvas)
    dr.text((pad, 16), banner, fill=(116, 212, 255), font=load_font(20, bold=True))

    for idx, (im, (_, label)) in enumerate(zip(ims, tiles)):
        row, col = divmod(idx, 2)
        x = pad + col * (pane_w + pad)
        y = header_h + row * (sub_h + pane_h + pad)
        col_txt = (224, 232, 242) if col == 0 else (134, 239, 172)
        dr.text((x, y), label, fill=col_txt, font=load_font(15, bold=True))
        canvas.paste(im, (x, y + sub_h))
        dr.rectangle(
            [x - 1, y + sub_h - 1, x + pane_w, y + sub_h + pane_h],
            outline=(62, 74, 92) if col == 0 else (56, 189, 248),
            width=1,
        )
    canvas.save(out_png)


def measure_py_greeter(env: dict[str, str], tmp: Path) -> dict:
    """Measure Python/PyQt6 greeter cold start, memory (RSS/PSS/Peak), and capture 4K shots."""
    shots: dict[str, Path] = {}
    cold_ms_list: list[float] = []
    for demo in ("clock", "signin", "typing", "caps", "power", "layout", "users", "wrong"):
        shot = tmp / f"py_{demo}.png"
        t0 = time.monotonic()
        r = subprocess.run(
            [
                "prlimit",
                "--core=1:1",
                "python3",
                str(PY_GREETER),
                "--demo",
                demo,
                "--shot",
                str(shot),
                "--time",
                FIXED_TIME,
            ],
            env=env,
            capture_output=True,
            text=True,
            timeout=25,
            check=True,
        )
        # Note: greeter.py --demo sleeps 600ms internally before grabWindow; subtract 600ms for fair paint time
        elapsed = max(1.0, (time.monotonic() - t0) * 1000.0 - 600.0)
        if demo in ("clock", "signin", "typing"):
            cold_ms_list.append(round(elapsed, 2))
        shots[demo] = shot

    # Measure active RSS/PSS/Peak while Python greeter window is alive on 4K Xvfb
    py_hold = (
        "import sys, datetime; sys.path.insert(0, %r); sys.path.insert(0, %r); "
        "import conf as C, greeter as G; c = C.load(); G.early_env(c); "
        "from PyQt6.QtWidgets import QApplication; from PyQt6.QtGui import QGuiApplication; "
        "from view import GreeterView; app = QApplication(['g']); "
        "v = GreeterView(2.0, C.lockview_cfg(c)); v.users = [{'name':'alex','display':'alex','image':'','logged_in':True}]; "
        "v.state = 'signin'; v.slide = 1.0; v.setGeometry(QGuiApplication.primaryScreen().geometry()); "
        "v.layers(); v.show(); v.repaint(); app.exec()"
    ) % (str(PY_GREETER.parent), str(PY_GREETER.parent / "vendor"))
    p = subprocess.Popen(
        ["prlimit", "--core=1:1", "python3", "-c", py_hold],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        time.sleep(0.8)
        rss, pss, peak = read_mem_mb(p.pid)
    finally:
        reap(p)

    return {
        "rss_mb": rss,
        "pss_mb": pss,
        "peak_rss_mb": peak,
        "cold_start_ms_p50": round(statistics.median(cold_ms_list), 2),
        "cold_start_ms_samples": cold_ms_list,
        "shots": shots,
    }


def measure_rs_greeter(env: dict[str, str], tmp: Path) -> dict:
    """Measure Rust nfua-greeter-rs cold start, 4K memory (RSS/PSS/Peak), wake latency, and 4K shots."""
    shots: dict[str, Path] = {}
    cold_4k_samples: list[float] = []
    for demo in (
        "clock",
        "signin",
        "typing",
        "reveal",
        "caps",
        "power",
        "layout",
        "session",
        "a11y",
        "users",
        "wrong",
    ):
        shot = tmp / f"rs_{demo}.png"
        out = subprocess.check_output(
            [
                "prlimit",
                "--core=1:1",
                str(RUST_BIN),
                "--demo",
                demo,
                "--shot",
                str(shot),
                "--time",
                FIXED_TIME,
            ],
            env=env,
            text=True,
            timeout=20,
        )
        j = json.loads(out)
        if demo in ("clock", "signin", "typing"):
            cold_4k_samples.append(float(j["open_ms"]))
        shots[demo] = shot

    # Measure 1080p preview cold start (p50/p95)
    cold_1080_samples: list[float] = []
    for i in range(5):
        s_tmp = tmp / f"rs_1080_{i}.png"
        out = subprocess.check_output(
            [
                "prlimit",
                "--core=1:1",
                str(RUST_BIN),
                "--preview",
                "--size",
                "1280x720",
                "--state",
                "clock",
                "--shot",
                str(s_tmp),
                "--time",
                FIXED_TIME,
            ],
            env={**env, "NFUA_SCALE_FACTOR": "1"},
            text=True,
            timeout=20,
        )
        cold_1080_samples.append(float(json.loads(out)["open_ms"]))

    # Measure live 4K memory (clock + signin) and wake-to-paint latency
    mem_by_state = {}
    for st_name in ("clock", "signin"):
        state_file = tmp / f"rs_state_{st_name}.json"
        p = subprocess.Popen(
            [
                "prlimit",
                "--core=1:1",
                str(RUST_BIN),
                "--preview",
                "--fullscreen",
                "--state",
                st_name,
                "--time",
                FIXED_TIME,
                "--ui-state",
                str(state_file),
            ],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            dl = time.monotonic() + 3.0
            while not state_file.exists() and time.monotonic() < dl:
                time.sleep(0.02)
            time.sleep(0.25)
            rss, pss, peak = read_mem_mb(p.pid)
            mem_by_state[st_name] = {"rss_mb": rss, "pss_mb": pss, "peak_rss_mb": peak}
        finally:
            reap(p)

    # Also measure 1080p preview RSS/PSS
    p_prev = subprocess.Popen(
        [
            "prlimit",
            "--core=1:1",
            str(RUST_BIN),
            "--preview",
            "--size",
            "1280x720",
            "--state",
            "signin",
            "--time",
            FIXED_TIME,
        ],
        env={**env, "NFUA_SCALE_FACTOR": "1"},
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        time.sleep(0.3)
        prev_rss, prev_pss, prev_peak = read_mem_mb(p_prev.pid)
    finally:
        reap(p_prev)

    cold_1080_sorted = sorted(cold_1080_samples)
    return {
        "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
        "clock_4k": mem_by_state["clock"],
        "signin_4k": mem_by_state["signin"],
        "preview_720p": {"rss_mb": prev_rss, "pss_mb": prev_pss, "peak_rss_mb": prev_peak},
        "cold_start_4k_ms_p50": round(statistics.median(cold_4k_samples), 2),
        "cold_start_4k_ms_samples": cold_4k_samples,
        "cold_start_preview_ms_p50": round(statistics.median(cold_1080_sorted), 2),
        "cold_start_preview_ms_p95": round(cold_1080_sorted[-1], 2),
        "shots": shots,
    }


def main() -> int:
    if not RUST_BIN.is_file():
        raise SystemExit(f"missing release binary: {RUST_BIN}")
    if not PY_GREETER.is_file():
        raise SystemExit(f"missing reference Python greeter: {PY_GREETER}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-greeter-ab-"))
    disp = ""
    xvfb: subprocess.Popen | None = None
    try:
        disp, xvfb = start_xvfb(335, 339)
        home = tmp / "home"
        cfg = home / ".config"
        cache = home / ".cache"
        rt = tmp / "rt"
        for d in (cfg / "nfua" / "shell", cache, rt):
            d.mkdir(parents=True, exist_ok=True)
        os.chmod(rt, 0o700)
        (cfg / "nfua" / "shell" / "theme.json").write_text(
            json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
        )
        (cfg / "nfua" / "shell" / "fonts.json").write_text(json.dumps({"smoothing": "on"}))

        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": disp,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(cfg),
            "XDG_CACHE_HOME": str(cache),
            "XDG_RUNTIME_DIR": str(rt),
            "NFUA_SCALE_FACTOR": "2",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
        }

        py_res = measure_py_greeter(env, tmp)
        rs_res = measure_rs_greeter(env, tmp)

        # 1. Side-by-side Clock Curtain comparison (200% HiDPI 3840x2160)
        make_side_by_side(
            py_res["shots"]["clock"],
            rs_res["shots"]["clock"],
            OUT_DIR / "compare_greeter_clock.png",
            f"NFUA Greeter 1:1 Clock Curtain (3840x2160 @ 200% HiDPI) | "
            f"Python {py_res['rss_mb']} MB RSS ({py_res['pss_mb']} MB PSS) vs "
            f"Rust {rs_res['clock_4k']['rss_mb']} MB RSS ({rs_res['clock_4k']['pss_mb']} MB PSS)",
            f"Python/PyQt6 Reference ({py_res['rss_mb']} MB RSS | {py_res['cold_start_ms_p50']} ms cold)",
            f"Rust nfua-greeter-rs ({rs_res['clock_4k']['rss_mb']} MB RSS / {rs_res['clock_4k']['pss_mb']} MB PSS | Strict 90-deg 3x3 Logo)",
        )

        # 2. Side-by-side Login / Typing / Reveal-Eye / Users comparison (200% HiDPI 3840x2160)
        make_grid_2x2(
            [
                (
                    py_res["shots"]["typing"],
                    f"Python/PyQt6 Sign-In Typing ({py_res['rss_mb']} MB RSS / {py_res['pss_mb']} MB PSS)",
                ),
                (
                    rs_res["shots"]["typing"],
                    f"Rust nfua-greeter-rs Sign-In + Reveal-Eye ({rs_res['signin_4k']['rss_mb']} MB RSS / {rs_res['signin_4k']['pss_mb']} MB PSS)",
                ),
                (
                    py_res["shots"]["users"],
                    "Python/PyQt6 Multi-User Switcher + Other User",
                ),
                (
                    rs_res["shots"]["users"],
                    "Rust nfua-greeter-rs Multi-User Switcher + Session/A11y/Power",
                ),
            ],
            OUT_DIR / "compare_greeter_login.png",
            "NFUA Greeter 1:1 Sign-In Parity Proof (3840x2160 @ 200% HiDPI, Acrylic Blur, Arial, Reveal-Eye, User Switcher)",
        )

        # 3. Bonus Menus & States proof (Caps Lock, Power, Layout UKR/ENG, Reveal-Eye + Accessibility)
        make_grid_2x2(
            [
                (rs_res["shots"]["caps"], "Rust: Caps Lock Warning Tooltip + Dots"),
                (rs_res["shots"]["power"], "Rust: Power Menu (Sleep / Shut down / Restart)"),
                (rs_res["shots"]["layout"], "Rust: Keyboard Layout Menu (ENG / UKR)"),
                (rs_res["shots"]["a11y"], "Rust: Accessibility Menu (High Contrast / Large Text / Smooth)"),
            ],
            OUT_DIR / "compare_greeter_menus.png",
            "NFUA Greeter Rust Interactive Menus & States (3840x2160 @ 200% HiDPI)",
        )

        # Build clean JSON summary
        summary = {
            "display_resolution": "3840x2160",
            "scale": 2.0,
            "python_reference": {
                "rss_mb": py_res["rss_mb"],
                "pss_mb": py_res["pss_mb"],
                "peak_rss_mb": py_res["peak_rss_mb"],
                "cold_start_4k_ms_p50": py_res["cold_start_ms_p50"],
            },
            "rust_greeter": {
                "binary_kb": rs_res["binary_kb"],
                "clock_4k": rs_res["clock_4k"],
                "signin_4k": rs_res["signin_4k"],
                "preview_720p": rs_res["preview_720p"],
                "cold_start_4k_ms_p50": rs_res["cold_start_4k_ms_p50"],
                "cold_start_preview_ms_p50": rs_res["cold_start_preview_ms_p50"],
                "cold_start_preview_ms_p95": rs_res["cold_start_preview_ms_p95"],
            },
            "reduction": {
                "rss_ratio_4k": round(py_res["rss_mb"] / max(rs_res["signin_4k"]["rss_mb"], 0.1), 2),
                "pss_ratio_4k": round(py_res["pss_mb"] / max(rs_res["signin_4k"]["pss_mb"], 0.1), 2),
                "cold_start_speedup_4k": round(
                    py_res["cold_start_ms_p50"] / max(rs_res["cold_start_4k_ms_p50"], 0.1), 2
                ),
            },
            "proofs": {
                "clock": str(OUT_DIR / "compare_greeter_clock.png"),
                "login": str(OUT_DIR / "compare_greeter_login.png"),
                "menus": str(OUT_DIR / "compare_greeter_menus.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        return 0
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Assert zero leftover Xvfb on our display
        if disp:
            dnum = disp[1:]
            assert not Path(f"/tmp/.X11-unix/X{dnum}").exists(), f"Leftover Xvfb on {disp}!"


if __name__ == "__main__":
    raise SystemExit(main())
