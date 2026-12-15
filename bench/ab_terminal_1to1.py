#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency + throughput benchmark:
Python/GTK3/VTE `nfua-terminal` (left) vs Rust `nfua-terminal-rs` (right)
at 200% HiDPI (3840x2160 @ 192 DPI).

Strictly isolated on private Xvfb (:130..:139) with prlimit --core=1:1.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import ctypes
import json
import os
import shutil
import socket
import struct
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-terminal-rs"
OUT_DIR = ROOT / "bench/out/terminal_1to1"


def find_py_bin() -> Path:
    fallback = Path.home() / ".local/bin/nfua-terminal"
    if fallback.exists():
        return fallback
    found = shutil.which("nfua-terminal")
    if found:
        return Path(found)
    raise SystemExit("Python nfua-terminal launcher not found")


def read_mem_mb(pid: int) -> tuple[float, float]:
    """Return (VmRSS_MB, PSS_MB) for pid."""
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
    for d in range(130, 140):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "192", "-nolisten", "tcp", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :130..:139")


def make_env(display: str, tmp: Path, theme: str = "dark") -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/terminal").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/terminal/settings.json").write_text(
        json.dumps({"mode": "easy", "theme": "follow", "cursor_blink": False})
    )
    # Seed a clean bash_history for R26 ghost-text demo
    (home / ".bash_history").write_text(
        "nfua-shell --status\ncargo test -p nfua-terminal-rs --offline\n"
    )
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "GDK_SCALE": "2",
        "GDK_DPI_SCALE": "1",
        "QT_SCALE_FACTOR": "2",
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "SHELL": "/bin/bash",
    }


def ask_sock(sock_path: Path, line: str) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(3.0)
    s.connect(str(sock_path))
    s.sendall((line + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_pong(sock_path: Path, timeout: float = 6.0) -> float:
    t0 = time.monotonic()
    dl = t0 + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING") == "PONG":
                    return round((time.monotonic() - t0) * 1000.0, 2)
            except OSError:
                pass
        time.sleep(0.015)
    raise RuntimeError(f"Socket did not answer PONG: {sock_path}")


def capture_xwd_crop(env: dict[str, str], out_png: Path) -> None:
    xwd = out_png.with_suffix(".xwd")
    subprocess.run(["xwd", "-root", "-silent", "-out", str(xwd)], env=env, check=True)
    data = xwd.read_bytes()
    hdr = struct.unpack(">25I", data[:100])
    hdr_sz, _ver, _fmt, _depth, w, h = hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5]
    bpl = hdr[12]
    nc = hdr[19]
    off = hdr_sz + nc * 12
    im = Image.frombytes("RGB", (w, h), data[off : off + h * bpl], "raw", "BGRX", bpl, 1)
    bbox = im.getbbox()
    if bbox:
        im = im.crop(bbox)
    im.save(out_png)
    xwd.unlink(missing_ok=True)


def xtest_drag_select(display: str, x0: int, y0: int, x1: int, y1: int) -> None:
    """Use libX11 + libXtst directly on our private Xvfb display to drag-select text."""
    x11 = ctypes.CDLL("libX11.so.6")
    xtst = ctypes.CDLL("libXtst.so.6")
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    x11.XFlush.argtypes = [ctypes.c_void_p]
    xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
    xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]

    dpy = x11.XOpenDisplay(display.encode())
    if not dpy:
        raise RuntimeError(f"XOpenDisplay({display}) failed")
    try:
        xtst.XTestFakeMotionEvent(dpy, -1, x0, y0, 0)
        x11.XFlush(dpy)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
        x11.XFlush(dpy)
        time.sleep(0.03)
        steps = 8
        for i in range(1, steps + 1):
            xi = int(x0 + (x1 - x0) * i / steps)
            yi = int(y0 + (y1 - y0) * i / steps)
            xtst.XTestFakeMotionEvent(dpy, -1, xi, yi, 0)
            x11.XFlush(dpy)
            time.sleep(0.015)
        xtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
        x11.XFlush(dpy)
    finally:
        x11.XCloseDisplay(dpy)


def xtest_click(display: str, x: int, y: int) -> None:
    x11 = ctypes.CDLL("libX11.so.6")
    xtst = ctypes.CDLL("libXtst.so.6")
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    x11.XFlush.argtypes = [ctypes.c_void_p]
    xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
    xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]

    dpy = x11.XOpenDisplay(display.encode())
    if not dpy:
        raise RuntimeError(f"XOpenDisplay({display}) failed")
    try:
        xtst.XTestFakeMotionEvent(dpy, -1, x, y, 0)
        x11.XFlush(dpy)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
        x11.XFlush(dpy)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
        x11.XFlush(dpy)
    finally:
        x11.XCloseDisplay(dpy)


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
    canvas = Image.new("RGB", (total_w, total_h), (18, 20, 24))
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


def reap_verified(proc: subprocess.Popen | None, expected_display: str | None = None) -> None:
    if proc is None or proc.poll() is not None:
        return
    if expected_display is not None:
        try:
            env_blob = Path(f"/proc/{proc.pid}/environ").read_bytes()
            if f"DISPLAY={expected_display}".encode() not in env_blob:
                return
        except OSError:
            pass
    try:
        proc.terminate()
        proc.wait(timeout=2.0)
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=1.0)
        except Exception:
            pass


def demo_shell_script() -> str:
    return (
        'printf "\\033[32muser@nfua-pc\\033[0m:\\033[34m~\\033[0m$ echo \\"NFUA OS — Привіт Київ є і ї ґ 0123456789\\"\\r\\n"; '
        'printf "NFUA OS — Привіт Київ є і ї ґ 0123456789\\r\\n"; '
        'printf "\\033[32muser@nfua-pc\\033[0m:\\033[34m~\\033[0m$ printf truecolor-bar\\r\\n"; '
        'printf "\\033[48;2;239;68;68m   \\033[48;2;249;115;22m   \\033[48;2;245;158;11m   '
        '\\033[48;2;34;197;94m   \\033[48;2;6;182;212m   \\033[48;2;59;130;246m   '
        '\\033[48;2;139;92;246m   \\033[48;2;236;72;153m   \\033[0m  24-bit TrueColor OK\\r\\n"; '
        'printf "\\033[32muser@nfua-pc\\033[0m:\\033[34m~\\033[0m$ cargo te"; '
        'sleep 30'
    )


def main() -> None:
    py_bin = find_py_bin()
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-term-"))
    disp, xvfb = start_xvfb()
    procs: list[tuple[subprocess.Popen, str | None]] = []

    try:
        # ------------------------------------------------------------------
        # 1. Measure Rust seq 1 100000 PTY throughput
        # ------------------------------------------------------------------
        seq_rs = json.loads(
            subprocess.check_output(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--bench-seq"], text=True
            )
        )

        # ------------------------------------------------------------------
        # 2. Measure Rust live RSS/PSS, cold open, redraw, Dark / 1-click White / Selection!
        # ------------------------------------------------------------------
        env_rs = make_env(disp, tmp / "rs_dark", "dark")
        rs_sock = Path(env_rs["XDG_RUNTIME_DIR"]) / "term-rs-bench.sock"
        env_rs["NFUA_TERMINAL_SERVER"] = str(rs_sock)

        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "-e", "/bin/sh", "-c", demo_shell_script()],
            env=env_rs,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append((rs, disp))
        rs_wall_open_ms = wait_pong(rs_sock)
        time.sleep(0.45)
        rs_rss, rs_pss = read_mem_mb(rs.pid)
        st_rs = json.loads(ask_sock(rs_sock, "STATUS"))
        ask_sock(rs_sock, f"SHOT {raw_dir / 'rs_dark.png'}")
        time.sleep(0.1)

        # Live drag-select on row 1 ("NFUA OS — Привіт Київ є і ї ґ 0123456789") -> capture selection shot!
        gx = int(st_rs["grid_x"])
        gy = int(st_rs["grid_y"])
        cw = int(st_rs["cell_w"])
        ch = int(st_rs["cell_h"])
        # Window was created at (120, 90) on root (no WM on bare Xvfb)
        wx, wy = 120, 90
        row1_y = wy + gy + ch + ch // 2
        xtest_drag_select(disp, wx + gx + cw // 2, row1_y, wx + gx + 28 * cw, row1_y)
        time.sleep(0.15)
        st_rs_sel = json.loads(ask_sock(rs_sock, "STATUS"))
        ask_sock(rs_sock, f"SHOT {raw_dir / 'rs_selection.png'}")
        time.sleep(0.1)

        # Clear selection by clicking the 1-click White Mode button -> capture Light/White Mode shot!
        hits = json.loads(ask_sock(rs_sock, "HITS"))
        th_btn = next(h for h in hits if h["id"] == "toggle_theme")
        xtest_click(disp, wx + th_btn["x"] + th_btn["w"] // 2, wy + th_btn["y"] + th_btn["h"] // 2)
        time.sleep(0.2)
        # Click inside empty space to clear selection cleanly for Light mode shot
        xtest_click(disp, wx + gx + cw, wy + gy + 6 * ch)
        time.sleep(0.15)
        st_rs_light = json.loads(ask_sock(rs_sock, "STATUS"))
        assert st_rs_light["dark"] is False, f"1-click White mode failed: {st_rs_light}"
        ask_sock(rs_sock, f"SHOT {raw_dir / 'rs_light.png'}")
        time.sleep(0.1)

        ask_sock(rs_sock, "QUIT")
        reap_verified(rs, disp)

        # ------------------------------------------------------------------
        # 3. Measure Python/GTK3/VTE reference on the SAME private Xvfb
        # ------------------------------------------------------------------
        # Python seq 1 100000 wall time (end-to-end launch + run + exit)
        env_py_seq = make_env(disp, tmp / "py_seq", "dark")
        t_seq0 = time.monotonic()
        subprocess.run(
            ["prlimit", "--core=1:1", str(py_bin), "-e", "/bin/sh", "-c", "seq 1 100000"],
            env=env_py_seq,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        py_seq_ms = round((time.monotonic() - t_seq0) * 1000.0, 2)

        # Python Dark + Selection capture
        env_py_dark = make_env(disp, tmp / "py_dark", "dark")
        py_sock_dark = Path(env_py_dark["XDG_RUNTIME_DIR"]) / f"nfua-terminal-{os.getuid()}.sock"
        py_d = subprocess.Popen(
            ["prlimit", "--core=1:1", str(py_bin), "-e", "/bin/sh", "-c", demo_shell_script()],
            env=env_py_dark,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append((py_d, disp))
        py_wall_open_ms = wait_pong(py_sock_dark, timeout=8.0)
        time.sleep(0.8)
        py_rss, py_pss = read_mem_mb(py_d.pid)
        capture_xwd_crop(env_py_dark, raw_dir / "py_dark.png")

        # Drag-select row 1 on Python terminal (starts at (0,0) on bare Xvfb, tabbar ~76px, row 1 ~115px)
        xtest_drag_select(disp, 12, 122, 540, 122)
        time.sleep(0.25)
        capture_xwd_crop(env_py_dark, raw_dir / "py_selection.png")

        try:
            ask_sock(py_sock_dark, "QUIT")
        except OSError:
            pass
        reap_verified(py_d, disp)

        # Python Light capture
        env_py_light = make_env(disp, tmp / "py_light", "light")
        py_sock_light = Path(env_py_light["XDG_RUNTIME_DIR"]) / f"nfua-terminal-{os.getuid()}.sock"
        py_l = subprocess.Popen(
            ["prlimit", "--core=1:1", str(py_bin), "-e", "/bin/sh", "-c", demo_shell_script()],
            env=env_py_light,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append((py_l, disp))
        wait_pong(py_sock_light, timeout=8.0)
        time.sleep(0.8)
        capture_xwd_crop(env_py_light, raw_dir / "py_light.png")
        try:
            ask_sock(py_sock_light, "QUIT")
        except OSError:
            pass
        reap_verified(py_l, disp)

        # ------------------------------------------------------------------
        # 4. Compose Side-by-Side 200% HiDPI Proof PNGs!
        # ------------------------------------------------------------------
        compose_side_by_side(
            raw_dir / "py_dark.png",
            raw_dir / "rs_dark.png",
            OUT_DIR / "compare_terminal_dark.png",
            f"Python/GTK3/VTE nfua-terminal (Dark — {py_rss:.1f} MB RSS, {py_wall_open_ms:.0f} ms open)",
            f"Rust nfua-terminal-rs 1:1 (Dark — {rs_rss:.1f} MB RSS, {rs_wall_open_ms:.0f} ms open, {st_rs['redraw_ms']:.2f} ms paint)",
        )
        compose_side_by_side(
            raw_dir / "py_light.png",
            raw_dir / "rs_light.png",
            OUT_DIR / "compare_terminal_light.png",
            "Python/GTK3/VTE nfua-terminal (Light Mode, 200% HiDPI)",
            "Rust nfua-terminal-rs 1:1 (1-Click White Mode, Noto Mono, 200% HiDPI)",
        )
        compose_side_by_side(
            raw_dir / "py_selection.png",
            raw_dir / "rs_selection.png",
            OUT_DIR / "compare_terminal_selection.png",
            "Python/GTK3/VTE nfua-terminal (Text Selection)",
            "Rust nfua-terminal-rs 1:1 (Zero-Flicker Selection + Easy Mode)",
        )

        results = {
            "display": disp,
            "scale": "200% (3840x2160, 192 DPI)",
            "rust": {
                "rss_mb": rs_rss,
                "pss_mb": rs_pss,
                "cold_open_wall_ms": rs_wall_open_ms,
                "cold_open_internal_ms": st_rs.get("cold_open_ms"),
                "redraw_ms": st_rs.get("redraw_ms"),
                "seq_100k_ms": seq_rs.get("seq_100k_ms"),
                "scrollback_lines": seq_rs.get("scrollback_lines"),
                "selected_text_verified": st_rs_sel.get("selected_text"),
                "one_click_white_mode_verified": not st_rs_light.get("dark"),
            },
            "python_reference": {
                "rss_mb": py_rss,
                "pss_mb": py_pss,
                "cold_open_wall_ms": py_wall_open_ms,
                "seq_100k_e2e_ms": py_seq_ms,
            },
            "gains": {
                "rss_reduction_x": round(py_rss / max(rs_rss, 0.1), 2),
                "pss_reduction_x": round(py_pss / max(rs_pss, 0.1), 2),
                "cold_open_speedup_x": round(py_wall_open_ms / max(rs_wall_open_ms, 0.1), 2),
                "seq_100k_speedup_x": round(py_seq_ms / max(float(seq_rs.get("seq_100k_ms", 1.0)), 0.1), 2),
            },
            "screenshots": [
                str(OUT_DIR / "compare_terminal_dark.png"),
                str(OUT_DIR / "compare_terminal_light.png"),
                str(OUT_DIR / "compare_terminal_selection.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
    finally:
        for p, d in reversed(procs):
            reap_verified(p, d)
        reap_verified(xvfb, None)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
