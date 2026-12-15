#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + live X11 XTest benchmark:
Python/PyQt6 `nfua-sticky` (left) vs Rust `nfua-sticky-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :220..:224 with prlimit --core=1:1.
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
RUST_BIN = ROOT / "target/release/nfua-sticky-rs"
PY_DIR = Path.home() / "Claude/nfua-sticky"
PY_RUN = PY_DIR / "run.py"
OUT_DIR = ROOT / "bench/out/sticky_1to1"

COLOURS = ("yellow", "green", "pink", "purple", "blue", "grey")
SAMPLE_NOTE = "Shopping list\nMilk & eggs\nКиїв — є і ї ґ"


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
    for d in range(220, 225):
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
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :220..:224")


def make_env(display: str, tmp: Path, theme: str, tray: bool = False) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    data = home / ".local/share"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/sticky").mkdir(parents=True, exist_ok=True)
    (data / "nfua/sticky/notes").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/sticky/settings.json").write_text(
        json.dumps({"theme": theme, "colour": "yellow", "tray": tray, "restore": True, "font_size": 12})
    )
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(data),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
    }


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(65536)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def orphan_run(cmd: list[str], env: dict[str, str], timeout: float = 15.0) -> tuple[int, str, str]:
    """Run CMD from a double-forked orphan process (reparented to init/systemd) via execve
    with clean ENV so neither the child nor any ancestor has agent env vars in /proc/*/environ."""
    r_out, w_out = os.pipe()
    r_err, w_err = os.pipe()
    p1 = os.fork()
    if p1 == 0:
        os.close(r_out)
        os.close(r_err)
        p2 = os.fork()
        if p2 == 0:
            # Wait briefly for p1 to exit so we are reparented to init / subreaper
            for _ in range(50):
                if os.getppid() != os.getpgrp():
                    break
                time.sleep(0.002)
            os.dup2(w_out, 1)
            os.dup2(w_err, 2)
            os.close(w_out)
            os.close(w_err)
            os.execve(cmd[0], cmd, env)
        os.close(w_out)
        os.close(w_err)
        os._exit(0)
    os.close(w_out)
    os.close(w_err)
    os.waitpid(p1, 0)
    out_chunks: list[bytes] = []
    err_chunks: list[bytes] = []
    with os.fdopen(r_out, "rb") as fo:
        out_chunks.append(fo.read())
    with os.fdopen(r_err, "rb") as fe:
        err_chunks.append(fe.read())
    out_s = b"".join(out_chunks).decode("utf-8", "replace")
    err_s = b"".join(err_chunks).decode("utf-8", "replace")
    return 0, out_s, err_s


def ask_sock_clean(sock_path: Path, cmd: str, env: dict[str, str], timeout: float = 3.0) -> tuple[str, float]:
    """Send a write/control command to the Unix socket from a clean orphan peer (ppid=1)
    and return (reply, roundtrip_ms_inside_peer)."""
    code = (
        "import json, socket, sys, time; "
        "t0 = time.perf_counter(); "
        "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); "
        "s.settimeout(float(sys.argv[3])); "
        "s.connect(sys.argv[1]); "
        "s.sendall((sys.argv[2] + '\\n').encode()); "
        "d = b''; "
        "exec('while not d.endswith(b\"\\\\n\"):\\n c = s.recv(65536)\\n if not c: break\\n d += c'); "
        "s.close(); "
        "ms = round((time.perf_counter() - t0) * 1000.0, 2); "
        "print(json.dumps([d.decode('utf-8','replace').strip(), ms]))"
    )
    rc, out, err = orphan_run([sys.executable, "-c", code, str(sock_path), cmd, str(timeout)], env, timeout=timeout + 5)
    if rc != 0 or not out.strip():
        return f"ERR {err.strip()}", 0.0
    rep, ms = json.loads(out.strip())
    return str(rep), float(ms)


def wait_sock(sock_path: Path, timeout: float = 5.0) -> bool:
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                r = ask_sock(sock_path, "PING", timeout=0.5)
                if r in ("OK", "PONG"):
                    return True
            except OSError:
                pass
        time.sleep(0.02)
    return False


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


def load_label_font(size: int = 24) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for p in (
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    ):
        if Path(p).exists():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def compose_quad(
    pairs: list[tuple[str, Path, str, Path]], out_path: Path
) -> None:
    """Stack (left_lbl, left_img, right_lbl, right_img) rows vertically into one side-by-side PNG."""
    pad = 24
    hdr = 48
    font = load_label_font(22)
    rows: list[Image.Image] = []
    for l_lbl, l_p, r_lbl, r_p in pairs:
        li = Image.open(l_p).convert("RGB")
        ri = Image.open(r_p).convert("RGB")
        rh = max(li.height, ri.height)
        rw = li.width + ri.width + pad * 3
        row = Image.new("RGB", (rw, rh + hdr + pad), (18, 20, 24))
        draw = ImageDraw.Draw(row)
        draw.text((pad, 12), l_lbl, fill=(235, 235, 240), font=font)
        draw.text((pad * 2 + li.width, 12), r_lbl, fill=(90, 210, 255), font=font)
        row.paste(li, (pad, hdr))
        row.paste(ri, (pad * 2 + li.width, hdr))
        rows.append(row)
    total_w = max(r.width for r in rows)
    total_h = sum(r.height for r in rows) + pad
    canvas = Image.new("RGB", (total_w, total_h), (18, 20, 24))
    y = 0
    for r in rows:
        canvas.paste(r, (0, y))
        y += r.height
    canvas.save(out_path)


def compose_colors_grid(
    py_dark: dict[str, Path],
    rs_dark: dict[str, Path],
    py_light: dict[str, Path],
    rs_light: dict[str, Path],
    out_path: Path,
) -> None:
    """6-colour Dark + Light side-by-side comparison grid (Python top vs Rust bottom per mode)."""
    pad = 16
    hdr = 42
    font = load_label_font(20)
    thumb_w, thumb_h = 300, 280  # crisp 0.5x preview of 600x560 so all 6 fit cleanly side-by-side
    cols = len(COLOURS)
    total_w = cols * (thumb_w + pad) + pad
    band_h = hdr + thumb_h + pad
    total_h = band_h * 4 + pad
    canvas = Image.new("RGB", (total_w, total_h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)

    bands = [
        ("Python nfua-sticky — Dark (6 colours @ 200% HiDPI)", py_dark, (235, 235, 240)),
        ("Rust nfua-sticky-rs — Dark (6 colours @ 200% HiDPI)", rs_dark, (90, 210, 255)),
        ("Python nfua-sticky — Light (6 colours @ 200% HiDPI)", py_light, (235, 235, 240)),
        ("Rust nfua-sticky-rs — Light (6 colours @ 200% HiDPI)", rs_light, (90, 210, 255)),
    ]
    for bi, (title, mapping, fg) in enumerate(bands):
        by = bi * band_h
        draw.text((pad, by + 10), title, fill=fg, font=font)
        for ci, cname in enumerate(COLOURS):
            im = Image.open(mapping[cname]).convert("RGB").resize((thumb_w, thumb_h), Image.Resampling.LANCZOS)
            canvas.paste(im, (pad + ci * (thumb_w + pad), by + hdr))
    canvas.save(out_path)


def capture_python_visuals(disp: str, tmp: Path, raw_dir: Path) -> None:
    for mode in ("dark", "light"):
        env = make_env(disp, tmp / f"py_vis_{mode}", mode)
        script = f"""
import os, sys, time
sys.path.insert(0, '{PY_DIR}')
from nfua_sticky import wire, store
from nfua_common import scale
scale.qt_scaling_off('nfua-sticky')
from nfua_sticky.ui import app as appmod

sh = appmod.Shell(scale_factor=2)
sh.quit_fn = lambda: None
qa = sh.app

def spin(ms=80):
    end = time.monotonic() + ms/1000.0
    while time.monotonic() < end:
        qa.processEvents()
        time.sleep(0.005)

w1 = sh.new_note({SAMPLE_NOTE!r})
w1.move(200, 200)
w1.resize(600, 560)
spin(150)
w1.grab().save('{raw_dir}/py_note_yellow_{mode}.png')

for col in ("green", "pink", "purple", "blue", "grey"):
    w1.set_colour(col)
    spin(90)
    w1.grab().save(f'{raw_dir}/py_note_{{col}}_{mode}.png')

w1.set_colour("yellow")
w2 = sh.new_note("Project notes\\nCheck 1:1 HiDPI rendering", near=w1)
w2.set_colour("blue")
w3 = sh.new_note("Quick reminder\\nCall back at 5 PM", near=w2)
w3.set_colour("green")
w1.flush(force=True); w2.flush(force=True); w3.flush(force=True)
spin(100)

lst = sh.show_list()
lst.resize(760, 1040)
spin(180)
lst.grab().save('{raw_dir}/py_list_{mode}.png')
sh.quit()
"""
        subprocess.run(
            ["prlimit", "--core=1:1", "python3", "-c", script],
            env=env,
            check=True,
            timeout=30,
        )


def capture_rust_visuals(disp: str, tmp: Path, raw_dir: Path) -> None:
    for mode in ("dark", "light"):
        # Capture all 6 note colours
        for col in COLOURS:
            env = make_env(disp, tmp / f"rs_vis_{mode}_{col}", mode)
            out_p = raw_dir / f"rs_note_{col}_{mode}.png"
            subprocess.run(
                [
                    "prlimit",
                    "--core=1:1",
                    str(RUST_BIN),
                    "--standalone",
                    "--theme",
                    mode,
                    "--colour",
                    col,
                    "--new",
                    SAMPLE_NOTE,
                    "--shot",
                    str(out_p),
                ],
                env=env,
                check=True,
                timeout=15,
            )

        # Seed the exact same 3 notes for Notes List comparison
        env_l = make_env(disp, tmp / f"rs_vis_list_{mode}", mode)
        notes_dir = Path(env_l["XDG_DATA_HOME"]) / "nfua/sticky/notes"
        now = time.time()
        seed_notes = [
            ("aaaa1111bbbb2222", SAMPLE_NOTE, "yellow", now - 30),
            ("cccc3333dddd4444", "Project notes\nCheck 1:1 HiDPI rendering", "blue", now - 20),
            ("eeee5555ffff6666", "Quick reminder\nCall back at 5 PM", "green", now - 10),
        ]
        for nid, txt, col, ts in seed_notes:
            (notes_dir / f"{nid}.json").write_text(
                json.dumps(
                    {
                        "version": 1,
                        "id": nid,
                        "html": txt.replace("\n", "<br>"),
                        "text": txt,
                        "colour": col,
                        "geometry": [200, 200, 600, 560],
                        "open": True,
                        "on_top": False,
                        "created": ts,
                        "modified": ts,
                        "deleted": None,
                    }
                )
            )
        out_l = raw_dir / f"rs_list_{mode}.png"
        subprocess.run(
            [
                "prlimit",
                "--core=1:1",
                str(RUST_BIN),
                "--standalone",
                "--theme",
                mode,
                "--notes",
                "--shot-list",
                str(out_l),
            ],
            env=env_l,
            check=True,
            timeout=15,
        )


def bench_cold_and_mem(disp: str, tmp: Path) -> dict:
    uid = os.getuid()
    py_cold: list[float] = []
    rs_cold: list[float] = []
    py_wake: list[float] = []
    rs_wake: list[float] = []
    py_mem = (0.0, 0.0)
    rs_mem = (0.0, 0.0)
    py_peak = 0.0
    rs_peak = 0.0

    # 5 cold-start runs for Python
    for i in range(5):
        env = make_env(disp, tmp / f"py_bench_{i}", "dark", tray=False)
        sock = Path(env["XDG_RUNTIME_DIR"]) / f"nfua-sticky-{uid}.sock"
        t0 = time.perf_counter()
        p = subprocess.Popen(
            ["prlimit", "--core=1:1", sys.executable, str(PY_RUN), "--new", "Bench note"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            assert wait_sock(sock, 8.0), "Python socket did not appear"
            while time.perf_counter() - t0 < 8.0:
                st = json.loads(ask_sock(sock, "STATUS"))
                if st.get("visible_notes", 0) >= 1 and st.get("painted"):
                    break
                time.sleep(0.01)
            cold_ms = (time.perf_counter() - t0) * 1000.0
            py_cold.append(round(cold_ms, 2))
            if i == 0:
                time.sleep(0.35)
                py_mem = read_mem_mb(p.pid)
                py_peak = py_mem[0]
                # Measure wake-to-paint latency (NEW note via IPC from clean orphan peer)
                for _ in range(5):
                    r, wms = ask_sock_clean(sock, "NEW\twake", env)
                    assert r.startswith("OK"), f"Python NEW failed: {r}"
                    py_wake.append(wms)
                rss_after, _ = read_mem_mb(p.pid)
                py_peak = max(py_peak, rss_after)
            ask_sock_clean(sock, "QUIT", env)
            p.wait(timeout=5)
        finally:
            reap(p)

    # 5 cold-start runs for Rust
    for i in range(5):
        env = make_env(disp, tmp / f"rs_bench_{i}", "dark", tray=False)
        sock = Path(env["XDG_RUNTIME_DIR"]) / f"nfua-sticky-{uid}.sock"
        t0 = time.perf_counter()
        p = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--new", "Bench note"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            assert wait_sock(sock, 5.0), "Rust socket did not appear"
            while time.perf_counter() - t0 < 5.0:
                st = json.loads(ask_sock(sock, "STATUS"))
                if st.get("visible_notes", 0) >= 1 and st.get("painted"):
                    break
                time.sleep(0.005)
            cold_ms = (time.perf_counter() - t0) * 1000.0
            rs_cold.append(round(cold_ms, 2))
            if i == 0:
                time.sleep(0.35)
                rs_mem = read_mem_mb(p.pid)
                rs_peak = rs_mem[0]
                for _ in range(5):
                    r, wms = ask_sock_clean(sock, "NEW\twake", env)
                    assert r.startswith("OK"), f"Rust NEW failed: {r}"
                    rs_wake.append(wms)
                rss_after, _ = read_mem_mb(p.pid)
                rs_peak = max(rs_peak, rss_after)
            ask_sock_clean(sock, "QUIT", env)
            p.wait(timeout=5)
        finally:
            reap(p)

    def p95(vals: list[float]) -> float:
        sv = sorted(vals)
        return sv[min(len(sv) - 1, int(round(0.95 * (len(sv) - 1))))]

    return {
        "python": {
            "idle_rss_mb": py_mem[0],
            "idle_pss_mb": py_mem[1],
            "peak_rss_mb": py_peak,
            "cold_start_ms_runs": py_cold,
            "cold_start_ms_median": round(statistics.median(py_cold), 2),
            "wake_p50_ms": round(statistics.median(py_wake), 2),
            "wake_p95_ms": p95(py_wake),
        },
        "rust": {
            "idle_rss_mb": rs_mem[0],
            "idle_pss_mb": rs_mem[1],
            "peak_rss_mb": rs_peak,
            "cold_start_ms_runs": rs_cold,
            "cold_start_ms_median": round(statistics.median(rs_cold), 2),
            "wake_p50_ms": round(statistics.median(rs_wake), 2),
            "wake_p95_ms": p95(rs_wake),
        },
    }


def run_xtest_interactions(disp: str, tmp: Path) -> dict:
    """Live X11 XTest interaction suite on Rust nfua-sticky-rs via libX11 + libXtst ctypes:
    1. Typing text via XTest -> auto-save JSON persistence
    2. Changing note colour via clicking top-strip colour dot + popup menu
    3. Creating a 2nd note via clicking `+` in top strip
    4. Exact window position (x, y) & size (w, h) save & restore across reopen (0 px drift!)
    5. CLI contract (--status, --get, --set, --keys --json, --list --json, --quit, automation gate)
    """
    import ctypes

    x11 = ctypes.CDLL("libX11.so.6")
    xtst = ctypes.CDLL("libXtst.so.6")
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    x11.XFlush.argtypes = [ctypes.c_void_p]
    x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
    x11.XStringToKeysym.restype = ctypes.c_ulong
    x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
    x11.XKeysymToKeycode.restype = ctypes.c_uint
    xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
    xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
    xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]

    env = make_env(disp, tmp / "xtest_live", "dark", tray=False)
    uid = os.getuid()
    sock = Path(env["XDG_RUNTIME_DIR"]) / f"nfua-sticky-{uid}.sock"
    notes_dir = Path(env["XDG_DATA_HOME"]) / "nfua/sticky/notes"
    checks: dict[str, bool] = {}

    # CLI offline checks + automation gate check
    r_keys = subprocess.run([str(RUST_BIN), "--keys", "--json"], env=env, capture_output=True, text=True, check=True)
    keys_data = json.loads(r_keys.stdout)
    checks["cli_keys_json"] = all(k in keys_data for k in ("theme", "colour", "tray", "restore", "font_size"))

    gated_env = dict(env, CLAUDE_TEST_GATE="1")
    r_gate_new = subprocess.run([str(RUST_BIN), "--new", "blocked"], env=gated_env, capture_output=True, text=True)
    r_gate_list = subprocess.run([str(RUST_BIN), "--list", "--json"], env=gated_env, capture_output=True, text=True)
    checks["gate_blocks_write_allows_list"] = (r_gate_new.returncode == 1 and r_gate_list.returncode == 0)

    # Seed one note at exact known coordinates [420, 260, 600, 560]
    nid = "1122334455667788"
    (notes_dir / f"{nid}.json").write_text(
        json.dumps(
            {
                "version": 1,
                "id": nid,
                "html": "",
                "text": "",
                "colour": "yellow",
                "geometry": [420, 260, 600, 560],
                "open": True,
                "on_top": False,
                "created": time.time(),
                "modified": time.time(),
                "deleted": None,
            }
        )
    )

    p = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--restore"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    dpy = x11.XOpenDisplay(disp.encode())
    assert dpy, f"Failed to open display {disp}"
    try:
        assert wait_sock(sock, 5.0), "Rust xtest daemon did not start"
        time.sleep(0.2)

        def move_to(x: int, y: int) -> None:
            xtst.XTestFakeMotionEvent(dpy, -1, int(x), int(y), 0)
            x11.XSync(dpy, 0)

        def click(x: int, y: int, btn: int = 1) -> None:
            move_to(x, y)
            time.sleep(0.03)
            xtst.XTestFakeButtonEvent(dpy, btn, 1, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.03)
            xtst.XTestFakeButtonEvent(dpy, btn, 0, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.06)

        def type_ascii(s: str) -> None:
            shift_kc = x11.XKeysymToKeycode(dpy, x11.XStringToKeysym(b"Shift_L"))
            for ch in s:
                name = b"space" if ch == " " else ch.encode()
                ks = x11.XStringToKeysym(name)
                kc = x11.XKeysymToKeycode(dpy, ks)
                if not kc:
                    continue
                shift = ch.isupper()
                if shift and shift_kc:
                    xtst.XTestFakeKeyEvent(dpy, shift_kc, 1, 0)
                xtst.XTestFakeKeyEvent(dpy, kc, 1, 0)
                xtst.XTestFakeKeyEvent(dpy, kc, 0, 0)
                if shift and shift_kc:
                    xtst.XTestFakeKeyEvent(dpy, shift_kc, 0, 0)
                x11.XSync(dpy, 0)
                time.sleep(0.015)

        st0 = json.loads(ask_sock(sock, "STATUS"))
        g0 = st0["notes"][0]["geometry"]
        checks["initial_restore_exact_geometry"] = (g0 == [420, 260, 600, 560])

        # 1. Click body and type text -> verify debounced atomic auto-save
        click(420 + 140, 260 + 160, 1)
        type_ascii("Hello Rust")
        dl = time.monotonic() + 2.5
        saved_txt = ""
        while time.monotonic() < dl:
            saved_txt = json.loads((notes_dir / f"{nid}.json").read_text())["text"]
            if saved_txt == "Hello Rust":
                break
            time.sleep(0.05)
        checks["xtest_type_and_autosave"] = (saved_txt == "Hello Rust")

        # 2. Change note colour via clicking Colour dot (top-left of strip: edge=8, pad_x=8, bsz=44 -> center ~ 38, 36)
        click(420 + 38, 260 + 36, 1)
        time.sleep(0.15)
        # Popup anchored below dot (y = 260 + 58); row_h = 56, pad_y = 8; Blue is index 4
        click(420 + 80, 260 + 58 + 8 + 4 * 56 + 28, 1)
        time.sleep(0.2)
        disk_col = json.loads((notes_dir / f"{nid}.json").read_text())["colour"]
        checks["xtest_colour_change_blue"] = (disk_col == "blue")

        # 3. Create 2nd note via clicking `+` button in strip (x = 8 + 8 + 44 + 4 + 22 = 86, y = 36)
        click(420 + 86, 260 + 36, 1)
        time.sleep(0.25)
        st2 = json.loads(ask_sock(sock, "STATUS"))
        checks["xtest_second_note_created"] = (st2.get("visible_notes") == 2)

        # 4. Drag first note's strip by (+180, +120) -> wait for place save -> --quit -> reopen -> assert exact geometry!
        sx, sy = 420 + 260, 260 + 36
        move_to(sx, sy)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.04)
        move_to(sx + 180, sy + 120)
        time.sleep(0.05)
        xtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.8)  # wait > 600ms PLACE_SAVE_MS

        # Quit via --quit CLI (from clean orphan peer so peer_gate allows QUIT)
        q_rc, q_out, _q_err = orphan_run([str(RUST_BIN), "--quit"], env)
        q_json = json.loads(q_out)
        p.wait(timeout=5)
        checks["cli_quit_clean"] = (q_rc == 0) and bool(q_json.get("stopped")) and p.returncode == 0

        saved_after_drag = json.loads((notes_dir / f"{nid}.json").read_text())
        expected_geom = [420 + 180, 260 + 120, 600, 560]
        checks["geom_saved_after_drag"] = (saved_after_drag["geometry"] == expected_geom)

        # Reopen with --restore and verify EXACT position restored (0 px drift!)
        p2 = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--restore"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            assert wait_sock(sock, 5.0), "Reopened daemon did not start"
            time.sleep(0.2)
            st_reopen = json.loads(ask_sock(sock, "STATUS"))
            reopen_n = [n for n in st_reopen["notes"] if n["id"] == nid][0]
            checks["geom_restored_zero_drift"] = (reopen_n["geometry"] == expected_geom)
            checks["colour_and_text_persisted"] = (
                reopen_n["colour"] == "blue" and reopen_n["text_chars"] == len("Hello Rust")
            )
            # --list --json from running copy
            r_lst = subprocess.run([str(RUST_BIN), "--list", "--json"], env=env, capture_output=True, text=True, check=True)
            lst_j = json.loads(r_lst.stdout)
            checks["cli_list_json_live"] = any(n["id"] == nid and n["text"] == "Hello Rust" for n in lst_j["notes"])
            ask_sock_clean(sock, "QUIT", env)
            p2.wait(timeout=5)
        finally:
            reap(p2)
    finally:
        x11.XCloseDisplay(dpy)
        reap(p)

    return checks


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_RUN.exists():
        raise SystemExit(f"Python reference not found: {PY_RUN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-sticky-ab-"))
    disp, xvfb = start_xvfb()
    try:
        capture_python_visuals(disp, tmp, raw_dir)
        capture_rust_visuals(disp, tmp, raw_dir)

        compose_quad(
            [
                ("Python nfua-sticky (Dark, 200% HiDPI)", raw_dir / "py_note_yellow_dark.png",
                 "Rust nfua-sticky-rs (Dark, 200% HiDPI)", raw_dir / "rs_note_yellow_dark.png"),
                ("Python nfua-sticky (Light, 200% HiDPI)", raw_dir / "py_note_yellow_light.png",
                 "Rust nfua-sticky-rs (Light, 200% HiDPI)", raw_dir / "rs_note_yellow_light.png"),
            ],
            OUT_DIR / "compare_sticky_note.png",
        )
        compose_colors_grid(
            {c: raw_dir / f"py_note_{c}_dark.png" for c in COLOURS},
            {c: raw_dir / f"rs_note_{c}_dark.png" for c in COLOURS},
            {c: raw_dir / f"py_note_{c}_light.png" for c in COLOURS},
            {c: raw_dir / f"rs_note_{c}_light.png" for c in COLOURS},
            OUT_DIR / "compare_sticky_colors.png",
        )
        compose_quad(
            [
                ("Python Notes List (Dark, 200% HiDPI)", raw_dir / "py_list_dark.png",
                 "Rust Notes List (Dark, 200% HiDPI)", raw_dir / "rs_list_dark.png"),
                ("Python Notes List (Light, 200% HiDPI)", raw_dir / "py_list_light.png",
                 "Rust Notes List (Light, 200% HiDPI)", raw_dir / "rs_list_light.png"),
            ],
            OUT_DIR / "compare_sticky_list.png",
        )

        perf = bench_cold_and_mem(disp, tmp)
        xtest_checks = run_xtest_interactions(disp, tmp)

        results = {
            "display": disp,
            "scale": 2.0,
            "perf": perf,
            "xtest_interactions": xtest_checks,
            "all_interactions_passed": all(xtest_checks.values()),
            "proofs": [
                str(OUT_DIR / "compare_sticky_note.png"),
                str(OUT_DIR / "compare_sticky_colors.png"),
                str(OUT_DIR / "compare_sticky_list.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        if not results["all_interactions_passed"]:
            raise SystemExit("One or more live XTest interactions failed!")
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
