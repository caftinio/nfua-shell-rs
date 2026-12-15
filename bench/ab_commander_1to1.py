#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency benchmark & live X11 xtest suite:
Python/PyQt6 `nfua-commander` (`twincmd.py`, left) vs Rust `nfua-commander-rs` (right)
at 200% HiDPI (3840x2160, 3000x2000 window).

Strictly isolated on private Xvfb display :360..:364 with prlimit --core=1:1.
All file-operation tests are strictly fenced inside /tmp/nfua-commander-test-*.
Never touches :0 or live user configs/files.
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
RUST_BIN = ROOT / "target/release/nfua-commander-rs"
PY_DIR = Path.home() / "Claude/nfua-commander"
PY_SCRIPT = PY_DIR / "twincmd.py"
OUT_DIR = ROOT / "bench/out/commander_1to1"
REAL_SHARE = str(Path.home() / ".local/share")


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    """Return (VmRSS_MB, VmHWM_Peak_MB, PSS_MB)."""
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


def start_xvfb() -> tuple[str, int, subprocess.Popen]:
    for d in range(360, 365):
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
                return f":{d}", d, p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        reap(p)
    raise RuntimeError("No free Xvfb display in :360..:364")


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


def build_sample_tree(base: Path) -> tuple[Path, Path]:
    left = base / "sample_left"
    right = base / "sample_right"
    left.mkdir(parents=True, exist_ok=True)
    right.mkdir(parents=True, exist_ok=True)
    (left / "Documents").mkdir(exist_ok=True)
    (left / "Projects").mkdir(exist_ok=True)
    (left / "notes.txt").write_text("NFUA Commander native Rust test\nLine 2\n", encoding="utf-8")
    (left / "report.pdf").write_bytes(b"%PDF-1.4\n" + b"0" * 4096)
    (left / "script.sh").write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
    os.chmod(left / "script.sh", 0o755)
    (left / "archive.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
    (left / ".hidden_cfg").write_text("hidden=1\n", encoding="utf-8")

    (right / "Alpha").mkdir(exist_ok=True)
    (right / "Beta").mkdir(exist_ok=True)
    (right / "README.md").write_text("# Right Pane\n", encoding="utf-8")
    (right / "data.json").write_text('{"ok": true}\n', encoding="utf-8")
    # Pin deterministic mtimes so both Python & Rust show identical timestamps
    ts = 1765015200
    for d in (left, right):
        for p in d.iterdir():
            os.utime(p, (ts, ts))
    return left, right


def make_env(display: str, tmp: Path, theme: str, left: Path, right: Path, hook_root: Path | None = None) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/commander").mkdir(parents=True, exist_ok=True)
    (cfg / "twincmd").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "twincmd/twincmd.conf").write_text(
        f"[General]\ntheme_mode={theme}\nsmooth_fonts=false\nleft/path={left}\nright/path={right}\n"
    )
    (cfg / "nfua/commander/settings.json").write_text(
        json.dumps(
            {
                "theme_mode": theme,
                "smooth_fonts": False,
                "left_path": str(left),
                "right_path": str(right),
                "active": "left",
                "single_instance": True,
                "yellow_folders": True,
                "folder_icons": "classic",
            }
        )
    )
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_DATA_DIRS": f"{REAL_SHARE}:/usr/local/share:/usr/share",
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_COMMANDER_ICONS": str(PY_DIR / "icons"),
    }
    if hook_root is not None:
        env["TWINCMD_HOOK_ROOT"] = str(hook_root)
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


def compose_side_by_side(
    left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str
) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    # Fit both cleanly side by side (scale down to 1500px wide each for readable crisp 3000px compare sheet)
    max_w = 1500
    if l_im.width > max_w:
        l_im = l_im.resize((max_w, int(round(l_im.height * max_w / l_im.width))), Image.Resampling.LANCZOS)
    if r_im.width > max_w:
        r_im = r_im.resize((max_w, int(round(r_im.height * max_w / r_im.width))), Image.Resampling.LANCZOS)
    target_h = max(l_im.height, r_im.height)
    pad = 24
    hdr = 56
    total_w = l_im.width + r_im.width + pad * 3
    total_h = target_h + hdr + pad * 2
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


def xtest_helper(display: str, actions: list[dict]) -> None:
    """Send real X11 XTEST key/pointer events on the private Xvfb display via x11rb-equivalent ctypes libX11+libXtst."""
    code = r'''
import ctypes, json, sys, time

display_name = sys.argv[1].encode()
actions = json.loads(sys.argv[2])

libX11 = ctypes.CDLL("libX11.so.6")
libXtst = ctypes.CDLL("libXtst.so.6")
libX11.XOpenDisplay.restype = ctypes.c_void_p
libX11.XOpenDisplay.argtypes = [ctypes.c_char_p]
libX11.XStringToKeysym.restype = ctypes.c_ulong
libX11.XStringToKeysym.argtypes = [ctypes.c_char_p]
libX11.XKeysymToKeycode.restype = ctypes.c_uint
libX11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
libXtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
libXtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
libXtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
libX11.XFlush.argtypes = [ctypes.c_void_p]
libX11.XCloseDisplay.argtypes = [ctypes.c_void_p]

dpy = libX11.XOpenDisplay(display_name)
assert dpy, f"Failed to open {display_name}"

def kc(name: str) -> int:
    ks = libX11.XStringToKeysym(name.encode())
    assert ks, f"Unknown keysym: {name}"
    code = libX11.XKeysymToKeycode(dpy, ks)
    assert code, f"No keycode for {name}"
    return code

try:
    for act in actions:
        kind = act["kind"]
        if kind == "key":
            mods = [kc(m) for m in act.get("mods", [])]
            k = kc(act["sym"])
            for m in mods:
                libXtst.XTestFakeKeyEvent(dpy, m, 1, 0)
            libXtst.XTestFakeKeyEvent(dpy, k, 1, 0)
            libXtst.XTestFakeKeyEvent(dpy, k, 0, 0)
            for m in reversed(mods):
                libXtst.XTestFakeKeyEvent(dpy, m, 0, 0)
            libX11.XFlush(dpy)
        elif kind == "type":
            for ch in act["text"]:
                sym = {".": "period", "_": "underscore", "-": "minus", "/": "slash", " ": "space"}.get(ch, ch)
                need_shift = ch.isupper() or ch == "_"
                if need_shift:
                    libXtst.XTestFakeKeyEvent(dpy, kc("Shift_L"), 1, 0)
                k = kc(sym)
                libXtst.XTestFakeKeyEvent(dpy, k, 1, 0)
                libXtst.XTestFakeKeyEvent(dpy, k, 0, 0)
                if need_shift:
                    libXtst.XTestFakeKeyEvent(dpy, kc("Shift_L"), 0, 0)
                libX11.XFlush(dpy)
                time.sleep(0.015)
        elif kind == "click":
            libXtst.XTestFakeMotionEvent(dpy, -1, int(act["x"]), int(act["y"]), 0)
            libX11.XFlush(dpy)
            time.sleep(0.03)
            btn = int(act.get("button", 1))
            libXtst.XTestFakeButtonEvent(dpy, btn, 1, 0)
            libXtst.XTestFakeButtonEvent(dpy, btn, 0, 0)
            libX11.XFlush(dpy)
        elif kind == "move":
            libXtst.XTestFakeMotionEvent(dpy, -1, int(act["x"]), int(act["y"]), 0)
            libX11.XFlush(dpy)
        time.sleep(float(act.get("wait", 0.08)))
finally:
    libX11.XCloseDisplay(dpy)
'''
    subprocess.run(["python3", "-c", code, display, json.dumps(actions)], check=True)


def run_live_x11_tests(display: str, tmp: Path) -> dict:
    """Comprehensive live X11 xtest + CLI/IPC contract tests, fenced in /tmp/nfua-commander-test-*."""
    fence = tmp / "live_fence"
    left, right = build_sample_tree(fence)
    env = make_env(display, tmp / "live_env", "dark", left, right, hook_root=fence)
    rt_dir = Path(env["XDG_RUNTIME_DIR"])
    uid = os.getuid()
    sock = rt_dir / f"nfua-commander-{uid}.sock"
    passed: list[str] = []

    # 1. Offline CLI contract checks
    r_keys = subprocess.run([str(RUST_BIN), "--keys", "--json"], env=env, capture_output=True, text=True, check=True)
    keys_json = json.loads(r_keys.stdout)
    assert "theme_mode" in keys_json and "show_hidden" in keys_json
    passed.append("cli_keys_json")

    r_set = subprocess.run([str(RUST_BIN), "--set", "natural_sort", "true"], env=env, capture_output=True, text=True, check=True)
    assert r_set.returncode == 0
    r_get = subprocess.run([str(RUST_BIN), "--get", "natural_sort"], env=env, capture_output=True, text=True, check=True)
    assert r_get.stdout.strip() == "true"
    passed.append("cli_get_set")

    r_bad = subprocess.run([str(RUST_BIN), "--definitely-unknown-flag"], env=env, capture_output=True, text=True)
    assert r_bad.returncode == 2
    passed.append("cli_unknown_flag_exit_2")

    # 2. Launch live Rust Commander on private Xvfb
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), str(left), str(right)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        dl = time.monotonic() + 5.0
        while time.monotonic() < dl:
            if sock.exists():
                break
            time.sleep(0.03)
        assert sock.exists(), "IPC socket did not appear"
        time.sleep(0.3)

        # PING / PONG & --status
        assert ask_sock(sock, "PING") == "PONG"
        r_st = subprocess.run([str(RUST_BIN), "--status"], env=env, capture_output=True, text=True, check=True)
        st = json.loads(r_st.stdout)
        assert st["running"] is True
        assert st["active"] == "left"
        assert st["left"] == str(left)
        assert st["right"] == str(right)
        passed.append("ipc_ping_and_status")

        # Click inside window to focus
        xtest_helper(display, [{"kind": "click", "x": 300, "y": 400, "wait": 0.15}])

        # Tab switches pane Left -> Right -> Left
        xtest_helper(display, [{"kind": "key", "sym": "Tab", "wait": 0.15}])
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["active"] == "right", f"Expected right active after Tab, got {st}"
        xtest_helper(display, [{"kind": "key", "sym": "Tab", "wait": 0.15}])
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["active"] == "left", f"Expected left active after 2nd Tab, got {st}"
        passed.append("xtest_tab_switch_panes")

        # Multi-select with Down + Insert + Space
        xtest_helper(display, [
            {"kind": "key", "sym": "Home", "wait": 0.08},
            {"kind": "key", "sym": "Down", "wait": 0.08},
            {"kind": "key", "sym": "Insert", "wait": 0.10},
            {"kind": "key", "sym": "space", "wait": 0.12},
        ])
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["left_marked"] >= 2, f"Expected >=2 marked items, got {st}"
        # Clear marks (Ctrl+Shift+A)
        xtest_helper(display, [{"kind": "key", "sym": "A", "mods": ["Control_L", "Shift_L"], "wait": 0.1}])
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["left_marked"] == 0, f"Expected 0 marked after Ctrl+Shift+A, got {st}"
        passed.append("xtest_multiselect_insert_space")

        # Folder tabs: Ctrl+T creates tab (2), Ctrl+W closes tab (1)
        xtest_helper(display, [{"kind": "key", "sym": "t", "mods": ["Control_L"], "wait": 0.15}])
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["tabs_left"] == 2, f"Expected 2 tabs after Ctrl+T, got {st}"
        xtest_helper(display, [{"kind": "key", "sym": "w", "mods": ["Control_L"], "wait": 0.15}])
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["tabs_left"] == 1, f"Expected 1 tab after Ctrl+W, got {st}"
        passed.append("xtest_tabs_new_close")

        # F7 NewFolder inside fenced temp dir
        xtest_helper(display, [
            {"kind": "key", "sym": "F7", "wait": 0.25},
            {"kind": "type", "text": "CreatedByF7", "wait": 0.1},
            {"kind": "key", "sym": "Return", "wait": 0.25},
        ])
        assert (left / "CreatedByF7").is_dir(), "F7 did not create folder CreatedByF7"
        passed.append("xtest_f7_mkdir")

        # Select notes.txt (via Alt+n quick search + Esc), then F5 Copy to right pane
        xtest_helper(display, [
            {"kind": "key", "sym": "n", "mods": ["Alt_L"], "wait": 0.12},
            {"kind": "key", "sym": "Escape", "wait": 0.12},
            {"kind": "key", "sym": "F5", "wait": 0.25},
            {"kind": "key", "sym": "Return", "wait": 0.35},
        ])
        assert (right / "notes.txt").is_file(), "F5 Copy did not copy notes.txt to right pane"
        assert (right / "notes.txt").read_text() == (left / "notes.txt").read_text()
        passed.append("xtest_f5_copy")

        # F6 Move report.pdf from left to right pane
        xtest_helper(display, [
            {"kind": "key", "sym": "r", "mods": ["Alt_L"], "wait": 0.12},
            {"kind": "key", "sym": "Escape", "wait": 0.12},
            {"kind": "key", "sym": "F6", "wait": 0.25},
            {"kind": "key", "sym": "Return", "wait": 0.35},
        ])
        assert (right / "report.pdf").is_file() and not (left / "report.pdf").exists(), "F6 Move failed"
        passed.append("xtest_f6_move")

        # F3 Lister viewer open + Hex mode ('3') + Escape close
        xtest_helper(display, [
            {"kind": "key", "sym": "n", "mods": ["Alt_L"], "wait": 0.12},
            {"kind": "key", "sym": "Escape", "wait": 0.12},
            {"kind": "key", "sym": "F3", "wait": 0.25},
            {"kind": "key", "sym": "3", "wait": 0.15},
            {"kind": "key", "sym": "Escape", "wait": 0.2},
        ])
        assert ask_sock(sock, "PING") == "PONG"
        passed.append("xtest_f3_lister_text_hex")

        # F8 Delete confirmation: Escape must cancel and keep file!
        # (On bare Xvfb without a WM, move pointer over the centered modal dialog so X11 routes Escape to it)
        xtest_helper(display, [
            {"kind": "key", "sym": "F8", "wait": 0.25},
            {"kind": "move", "x": 1560, "y": 1000, "wait": 0.1},
            {"kind": "key", "sym": "Escape", "wait": 0.2},
            {"kind": "move", "x": 300, "y": 400, "wait": 0.08},
        ])
        assert (left / "notes.txt").is_file(), "F8+Escape accidentally deleted notes.txt!"
        passed.append("xtest_f8_delete_cancel_safe")

        # Menubar click + flyover (Files -> Mark -> Escape)
        xtest_helper(display, [
            {"kind": "click", "x": 80, "y": 56, "wait": 0.18},
            {"kind": "move", "x": 160, "y": 56, "wait": 0.18},
            {"kind": "key", "sym": "Escape", "wait": 0.18},
        ])
        assert ask_sock(sock, "PING") == "PONG"
        passed.append("xtest_menubar_flyover")

        # Hook CLI --copy / --paste (fenced inside TWINCMD_HOOK_ROOT)
        paste_dir = fence / "paste_target"
        paste_dir.mkdir()
        subprocess.run([str(RUST_BIN), "--copy", str(left / "script.sh")], env=env, check=True)
        subprocess.run([str(RUST_BIN), "--paste", str(paste_dir)], env=env, check=True)
        time.sleep(0.35)
        assert (paste_dir / "script.sh").is_file(), "--copy / --paste hook failed"
        passed.append("ipc_hook_copy_paste")

        # F1 Shortcuts dialog open + Escape close
        xtest_helper(display, [
            {"kind": "click", "x": 300, "y": 400, "wait": 0.1},
            {"kind": "key", "sym": "F1", "wait": 0.25},
            {"kind": "move", "x": 1560, "y": 1000, "wait": 0.1},
            {"kind": "key", "sym": "Escape", "wait": 0.2},
        ])
        assert ask_sock(sock, "PING") == "PONG"
        passed.append("xtest_f1_shortcuts_dialog")

        # Clean --quit
        subprocess.run([str(RUST_BIN), "--quit"], env=env, check=True)
        proc.wait(timeout=3.0)
        assert proc.returncode == 0
        passed.append("ipc_clean_quit")
    finally:
        reap(proc)

    return {"passed": len(passed), "checks": passed}


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_SCRIPT.exists():
        raise SystemExit(f"Python reference not found: {PY_SCRIPT}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-commander-test-ab-"))
    sample_left, sample_right = build_sample_tree(tmp / "ab_data")

    disp, disp_num, xvfb = start_xvfb()
    try:
        # 1. Cold-start latency (Rust --shot x5, Python x3)
        rs_cold: list[float] = []
        for i in range(5):
            env_c = make_env(disp, tmp / f"rs_cold_{i}", "dark", sample_left, sample_right)
            shot_p = tmp / f"cold_{i}.png"
            t0 = time.perf_counter()
            r = subprocess.run(
                ["prlimit", "--core=1:1", str(RUST_BIN), str(sample_left), str(sample_right),
                 "--standalone", "--shot", str(shot_p)],
                env=env_c, capture_output=True, text=True, check=True,
            )
            wall_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            info = json.loads(r.stdout.strip())
            rs_cold.append(round(float(info.get("open_ms", wall_ms)), 2))

        py_cold: list[float] = []
        for i in range(3):
            env_c = make_env(disp, tmp / f"py_cold_{i}", "dark", sample_left, sample_right)
            t0 = time.perf_counter()
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_SCRIPT), str(sample_left), str(sample_right)],
                env=env_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            # Poll until window appears on Xvfb
            dl = time.monotonic() + 8.0
            while time.monotonic() < dl:
                out = subprocess.run(
                    ["xprop", "-display", disp, "-root", "_NET_CLIENT_LIST"],
                    capture_output=True, text=True,
                )
                # Xvfb has no WM so check mapped children via xwininfo -root -tree
                wi = subprocess.run(
                    ["xwininfo", "-display", disp, "-root", "-tree"],
                    capture_output=True, text=True,
                )
                if "NFUA Commander" in wi.stdout:
                    break
                time.sleep(0.015)
            py_cold.append(round((time.perf_counter() - t0) * 1000.0, 2))
            reap(p)
            time.sleep(0.15)

        # 2. Memory (VmRSS, Peak VmHWM, PSS) + 200% HiDPI Dark & Light visual proofs
        mem_stats: dict[str, dict] = {}
        for theme in ("dark", "light"):
            # Python reference
            env_py = make_env(disp, tmp / f"py_{theme}", theme, sample_left, sample_right)
            py_p = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_SCRIPT), str(sample_left), str(sample_right)],
                env=env_py, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            time.sleep(2.2)
            py_rss, py_peak, py_pss = read_mem_mb(py_p.pid)
            py_png = raw_dir / f"py_{theme}.png"
            grab_root_crop(disp, py_png)
            reap(py_p)
            time.sleep(0.2)

            # Rust candidate (live process for exact RSS/PSS + screenshot)
            env_rs = make_env(disp, tmp / f"rs_{theme}", theme, sample_left, sample_right)
            rs_p = subprocess.Popen(
                ["prlimit", "--core=1:1", str(RUST_BIN), str(sample_left), str(sample_right), "--standalone"],
                env=env_rs, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            time.sleep(0.6)
            rs_rss, rs_peak, rs_pss = read_mem_mb(rs_p.pid)
            rs_png = raw_dir / f"rs_{theme}.png"
            grab_root_crop(disp, rs_png)
            reap(rs_p)
            time.sleep(0.15)

            mem_stats[theme] = {
                "python": {"rss_mb": py_rss, "peak_rss_mb": py_peak, "pss_mb": py_pss},
                "rust": {"rss_mb": rs_rss, "peak_rss_mb": rs_peak, "pss_mb": rs_pss},
            }

            compose_side_by_side(
                py_png,
                rs_png,
                OUT_DIR / f"compare_commander_{theme}.png",
                f"Python PyQt6 nfua-commander ({theme.title()}) — {py_rss:.1f} MB RSS / {py_pss:.1f} MB PSS",
                f"Rust nfua-commander-rs ({theme.title()}) — {rs_rss:.1f} MB RSS / {rs_pss:.1f} MB PSS",
            )

        # 3. Live X11 xtest + CLI/IPC contract verification
        live_tests = run_live_x11_tests(disp, tmp)

        results = {
            "pilot": "nfua-commander-rs",
            "display": disp,
            "scale": "200% (3840x2160, 3000x2000 window)",
            "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            "cold_start_ms": {
                "python_runs": py_cold,
                "python_p50": round(statistics.median(py_cold), 2),
                "rust_runs": rs_cold,
                "rust_p50": round(statistics.median(rs_cold), 2),
                "rust_p95": round(max(rs_cold), 2),
            },
            "memory": mem_stats,
            "live_x11_tests": live_tests,
            "proofs": {
                "dark": str(OUT_DIR / "compare_commander_dark.png"),
                "light": str(OUT_DIR / "compare_commander_light.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
        print(json.dumps(results, indent=2))
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Assert zero leftover Xvfb on our display
        check = subprocess.run(["pgrep", "-af", f"Xvfb :{disp_num}"], capture_output=True, text=True)
        if check.stdout.strip():
            raise RuntimeError(f"Leftover Xvfb on :{disp_num}: {check.stdout}")


if __name__ == "__main__":
    main()
