#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + scan + live X11 xtest interaction benchmark:
Python/PyQt6 `nfua-games` (left) vs Rust `nfua-games-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :280..:284 with prlimit --core=1:1.
Never touches :0, live Steam, or live user configs.
"""

from __future__ import annotations

import ctypes
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-games-rs"
PY_DIR = Path.home() / "Claude/nfua-games"
PY_RUN = PY_DIR / "run.py"
OUT_DIR = ROOT / "bench/out/games_1to1"

sys.path.insert(0, str(PY_DIR))
from tests import fixtures  # noqa: E402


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
    return (
        round(rss_kb / 1024.0, 2),
        round(pss_kb / 1024.0, 2),
        round(max(rss_kb, hwm_kb) / 1024.0, 2),
    )


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(280, 285):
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
    raise RuntimeError("No free Xvfb display in :280..:284")


def make_env(
    display: str,
    tmp: Path,
    fix_paths: dict,
    theme: str,
    settings_extra: dict | None = None,
) -> tuple[dict[str, str], Path]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/games").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    st = {
        "theme": theme,
        "show": "installed",
        "tile_size": "large",
        "layout": "tiles",
        "sort": "recent",
    }
    if settings_extra:
        st.update(settings_extra)
    (cfg / "nfua/games/settings.json").write_text(json.dumps(st))
    sock = rt / f"nfua-games-{os.getuid()}.sock"
    env = {
        "PATH": fix_paths["bin"] + ":" + os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_SCALE_FACTOR": "2",
        "NFUA_GAMES_SCALE": "2",
        "NFUA_GAMES_STEAM_ROOT": fix_paths["steam"],
        "NFUA_GAMES_DIR": fix_paths["games"],
        "NFUA_GAMES_DESKTOP_DIRS": fix_paths["apps"],
        "NFUA_GAMES_FENCE": fix_paths["W"],
        "NFUA_GAMES_PICK_SEED": "42",
        "NFUA_GAMES_DRYRUN": "1",
    }
    return env, sock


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


def wait_sock(sock_path: Path, expect_ok_or_pong: bool = True, timeout: float = 8.0) -> float:
    t0 = time.monotonic()
    dl = t0 + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                rep = ask_sock(sock_path, "PING", timeout=1.0)
                if not expect_ok_or_pong or rep in ("PONG", "OK"):
                    return (time.monotonic() - t0) * 1000.0
            except OSError:
                pass
        time.sleep(0.01)
    raise RuntimeError(f"Timeout waiting for socket {sock_path}")


def grab_root_crop(display: str, out_png: Path) -> tuple[int, int]:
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
    return im.size


def compose_side_by_side(
    left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str
) -> None:
    l_im = Image.open(left_path).convert("RGB")
    r_im = Image.open(right_path).convert("RGB")
    target_h = max(l_im.height, r_im.height)
    pad = 24
    hdr = 56
    total_w = l_im.width + r_im.width + pad * 3
    total_h = target_h + hdr + pad * 2
    canvas = Image.new("RGB", (total_w, total_h), (18, 22, 30))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/msttcorefonts/arialbd.ttf", 28)
    except OSError:
        font = ImageFont.load_default()
    draw.text((pad, 14), left_lbl, fill=(235, 240, 248), font=font)
    draw.text((pad * 2 + l_im.width, 14), right_lbl, fill=(56, 189, 248), font=font)
    canvas.paste(l_im, (pad, hdr))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr))
    canvas.save(out_path)


class XTestDriver:
    """Direct libX11 + libXtst XTest input injector strictly targeting our private Xvfb display."""

    def __init__(self, display: str) -> None:
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_uint
        self.x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.x11.XStringToKeysym.restype = ctypes.c_ulong
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.xtst.XTestFakeMotionEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong
        ]
        self.xtst.XTestFakeButtonEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
        ]
        self.xtst.XTestFakeKeyEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
        ]
        self.dpy = self.x11.XOpenDisplay(display.encode())
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display}) failed")

    def move(self, x: int, y: int) -> None:
        self.xtst.XTestFakeMotionEvent(self.dpy, 0, int(x), int(y), 0)
        self.x11.XSync(self.dpy, 0)

    def click(self, x: int, y: int, button: int = 1) -> None:
        self.move(x, y)
        time.sleep(0.03)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.03)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.06)

    def key(self, name: str, ctrl: bool = False) -> None:
        ctrl_kc = self.x11.XKeysymToKeycode(self.dpy, self.x11.XStringToKeysym(b"Control_L"))
        ks = self.x11.XStringToKeysym(name.encode())
        kc = self.x11.XKeysymToKeycode(self.dpy, ks)
        if not kc:
            raise RuntimeError(f"No keycode for {name}")
        if ctrl:
            self.xtst.XTestFakeKeyEvent(self.dpy, ctrl_kc, 1, 0)
            self.x11.XSync(self.dpy, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.02)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
        self.x11.XSync(self.dpy, 0)
        if ctrl:
            self.xtst.XTestFakeKeyEvent(self.dpy, ctrl_kc, 0, 0)
            self.x11.XSync(self.dpy, 0)
        time.sleep(0.05)

    def close(self) -> None:
        if self.dpy:
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None


def stop_proc(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    if p.poll() is None:
        p.terminate()
        try:
            p.wait(timeout=3)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()


def measure_scan_ms(cmd: list[str], env: dict[str, str], runs: int = 5) -> float:
    times = []
    for _ in range(runs):
        t0 = time.monotonic()
        r = subprocess.run(
            ["prlimit", "--core=1:1"] + cmd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=True,
        )
        times.append((time.monotonic() - t0) * 1000.0)
        data = json.loads(r.stdout.decode())
        assert "games" in data and len(data["games"]) >= 9, f"Unexpected list output: {len(data.get('games', []))}"
    times.sort()
    return round(times[len(times) // 2], 2)


def main() -> int:
    assert RUST_BIN.is_file(), f"Missing release binary: {RUST_BIN}"
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    xvfb = None
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-games-ab-"))
    results: dict = {
        "pilot": "nfua-games-rs",
        "scale": 2.0,
        "resolution": "2960x1840",
        "rust_binary_mb": round(RUST_BIN.stat().st_size / (1024 * 1024), 2),
        "python": {},
        "rust": {},
        "xtest_checks": {},
        "proofs": {},
    }

    try:
        disp, xvfb = start_xvfb()
        fix = fixtures.build(str(tmp_root / "fix"), pictures=True)

        # 1. Measure cold `--list --json` CLI scan time (Python vs Rust)
        env_scan, _ = make_env(disp, tmp_root / "scan", fix, "dark")
        py_scan_ms = measure_scan_ms(["python3", str(PY_RUN), "--list", "--json"], env_scan, runs=3)
        rs_scan_ms = measure_scan_ms([str(RUST_BIN), "--list", "--json"], env_scan, runs=5)
        results["python"]["cli_list_ms"] = py_scan_ms
        results["rust"]["cli_list_ms"] = rs_scan_ms
        print(f"CLI --list --json median: Python={py_scan_ms} ms vs Rust={rs_scan_ms} ms")

        # 2. Capture 200% HiDPI Dark & Light side-by-side proofs + RSS/PSS/Cold-Start
        for mode in ("dark", "light"):
            # --- Python ---
            py_env, py_sock = make_env(disp, tmp_root / f"py_{mode}", fix, mode)
            t0 = time.monotonic()
            py_p = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_RUN)],
                env=py_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            try:
                py_ready_ms = wait_sock(py_sock, timeout=10.0)
                time.sleep(1.5)  # allow async covers + links snapshot to settle
                py_rss, py_pss, py_peak = read_mem_mb(py_p.pid)
                py_png = OUT_DIR / f"py_{mode}.png"
                grab_root_crop(disp, py_png)
            finally:
                stop_proc(py_p)
            if mode == "dark":
                results["python"].update({
                    "cold_start_ms": round(py_ready_ms, 1),
                    "idle_rss_mb": py_rss,
                    "idle_pss_mb": py_pss,
                    "peak_rss_mb": py_peak,
                })

            # --- Rust ---
            rs_env, rs_sock = make_env(disp, tmp_root / f"rs_{mode}", fix, mode)
            t0 = time.monotonic()
            rs_p = subprocess.Popen(
                ["prlimit", "--core=1:1", str(RUST_BIN)],
                env=rs_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
            try:
                rs_ready_ms = wait_sock(rs_sock, timeout=5.0)
                time.sleep(0.35)  # allow async covers + links snapshot to settle
                rs_rss, rs_pss, rs_peak = read_mem_mb(rs_p.pid)
                rs_png = OUT_DIR / f"rs_{mode}.png"
                grab_root_crop(disp, rs_png)
            finally:
                try:
                    ask_sock(rs_sock, "QUIT", timeout=1.0)
                except OSError:
                    pass
                stop_proc(rs_p)
            if mode == "dark":
                results["rust"].update({
                    "cold_start_ms": round(rs_ready_ms, 1),
                    "idle_rss_mb": rs_rss,
                    "idle_pss_mb": rs_pss,
                    "peak_rss_mb": rs_peak,
                })

            cmp_png = OUT_DIR / f"compare_games_{mode}.png"
            compose_side_by_side(
                py_png,
                rs_png,
                cmp_png,
                f"Python nfua-games ({mode.title()}, 200% HiDPI) — {results['python'].get('idle_rss_mb', py_rss)} MB RSS",
                f"Rust nfua-games-rs ({mode.title()}, 200% HiDPI) — {results['rust'].get('idle_rss_mb', rs_rss)} MB RSS",
            )
            results["proofs"][mode] = str(cmp_png)
            print(f"Saved {cmp_png}")

        # 3. Capture extra Rust states: R22 What-to-play + List view + R23 Apply & Play pending banner!
        rs_env_extra, _ = make_env(disp, tmp_root / "rs_picks", fix, "dark")
        picks_png = OUT_DIR / "rs_picks_list_dark.png"
        subprocess.run(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--show-picks", "--layout", "list", "--shot", str(picks_png)],
            env=rs_env_extra,
            check=True,
        )
        pending_png = OUT_DIR / "rs_pending_apply_play_dark.png"
        subprocess.run(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--pending-demo", "--shot", str(pending_png)],
            env=rs_env_extra,
            check=True,
        )
        results["proofs"]["picks_list_dark"] = str(picks_png)
        results["proofs"]["pending_apply_play_dark"] = str(pending_png)

        # 4. Live X11 XTest interaction + CLI/IPC contract test suite!
        xt_env, xt_sock = make_env(disp, tmp_root / "xtest", fix, "dark")
        # Force known geometry at (0, 0) for exact coordinate clicks
        cfg_dir = Path(xt_env["XDG_CONFIG_HOME"]) / "nfua/games"
        (cfg_dir / "windows.json").write_text(json.dumps({
            "main": {"x": 0, "y": 0, "w": 1480, "h": 920, "max": False, "px": {"x": 0, "y": 0, "w": 2960, "h": 1840, "scale": 2.0}}
        }))
        rs_live = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN)],
            env=xt_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        xtd = XTestDriver(disp)
        checks = results["xtest_checks"]
        try:
            wait_sock(xt_sock, timeout=5.0)
            time.sleep(0.25)

            # Check 1: PING & --status & --get & --set & --keys & --pick & --launch-option
            assert ask_sock(xt_sock, "PING") == "PONG"
            st0 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st0["running"] is True
            assert st0["games"] >= 9
            assert st0["shown"] == 9
            checks["ipc_ping_status"] = True

            kout = subprocess.check_output([str(RUST_BIN), "--keys"], env=xt_env).decode()
            assert "pick_not_installed" in kout and "steam_options_all" in kout
            get_out = subprocess.check_output([str(RUST_BIN), "--get", "tile_size"], env=xt_env).decode().strip()
            assert "large" in get_out
            pick_out = json.loads(subprocess.check_output([str(RUST_BIN), "--pick", "3", "--seed", "42"], env=xt_env).decode())
            assert len(pick_out) >= 1 and pick_out[0]["installed"] is True
            lo_out = subprocess.check_output([str(RUST_BIN), "--launch-option", "100"], env=xt_env).decode().strip()
            assert "PROTON_LOG=1 nfua-games --run %command%" in lo_out
            checks["cli_keys_get_pick_launch_option"] = True

            # Check 2: Click "Favourites" nav item & "All games" nav item!
            # Nav item 0 ("All games") is at x=160, y=112+28+40=180; item 2 ("Favourites") is at y=112+28+2*80+40=340
            xtd.click(160, 340)  # Click Favourites in left nav
            time.sleep(0.15)
            st1 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st1["view"] == "favourites", f"Expected favourites view, got {st1}"
            checks["click_nav_favourites"] = True

            xtd.click(160, 180)  # Click All games back
            time.sleep(0.15)
            st2 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st2["view"] == "all", f"Expected all view, got {st2}"
            checks["click_nav_all"] = True

            # Check 3: Keyboard navigation (Right arrow selects next game!)
            sel_before = st2["selected"]
            xtd.key("Right")
            time.sleep(0.12)
            st3 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st3["selected"] != sel_before, "Right arrow should move selection"
            checks["keyboard_grid_nav"] = True

            # Check 4: Ctrl+F search + type "Alpha" + Esc clear
            xtd.key("f", ctrl=True)
            for ch in ("a", "l", "p", "h", "a"):
                xtd.key(ch)
            time.sleep(0.15)
            st4 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st4["search"] == "alpha", f"Expected search 'alpha', got {st4}"
            assert st4["shown"] == 1, f"Expected 1 match, got {st4}"
            xtd.key("Escape")
            time.sleep(0.12)
            st5 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st5["search"] == "" and st5["shown"] == 9
            checks["ctrl_f_search_and_esc"] = True

            # Check 5: Right-click context menu on first game tile + Escape dismiss (proves RAII grab release!)
            xtd.click(720, 720, button=3)
            time.sleep(0.18)
            xtd.key("Escape")
            time.sleep(0.15)
            # Confirm keyboard still reaches main window (zero leaked grab!)
            sel_pre_menu = st5["selected"]
            xtd.key("Right")
            time.sleep(0.12)
            st6 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st6["selected"] != sel_pre_menu, "Grab leaked after context menu!"
            checks["context_menu_raii_ungrab"] = True

            # Check 6: Click "What to play?" button in TopBar (verify picks_open: True!) + Escape dismiss
            # At 200% scale (2960w): right edge controls from right:
            # pad_r=32, refresh=60, sp=20, settings~196, sp=20, add~228, sp=20, what_to_play~230 -> center around x=2260, y=54
            xtd.click(2260, 54)
            time.sleep(0.18)
            st_pk = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st_pk["picks_open"] is True, f"Expected picks_open True, got {st_pk}"
            xtd.key("Escape")
            time.sleep(0.12)
            st_pk2 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st_pk2["picks_open"] is False, f"Expected picks_open False after Escape, got {st_pk2}"
            checks["click_what_to_play_r22"] = True

            # Check 7: F1 About dialog (capture proof of strict 90° sharp 3x3 NFUA logo!) + Escape dismiss
            xtd.move(1480, 920)
            xtd.key("F1")
            time.sleep(0.28)
            about_png = OUT_DIR / "rs_about_dark.png"
            grab_root_crop(disp, about_png)
            results["proofs"]["about_dark"] = str(about_png)
            # In bare Xvfb (PointerRoot), place pointer over the centered dialog so Escape targets it
            xtd.move(1480, 920)
            xtd.key("Escape")
            time.sleep(0.18)
            assert ask_sock(xt_sock, "PING") == "PONG"
            checks["f1_about_dialog"] = True

            # Check 8: --set layout=list live IPC switch + --quit + geometry persistence
            subprocess.run([str(RUST_BIN), "--set", "layout=list"], env=xt_env, check=True)
            time.sleep(0.12)
            st7 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=xt_env).decode())
            assert st7["layout"] == "list"
            checks["ipc_set_layout_list"] = True

            subprocess.run([str(RUST_BIN), "--quit"], env=xt_env, check=True)
            rs_live.wait(timeout=3)
            geom_saved = json.loads((cfg_dir / "windows.json").read_text())
            assert "main" in geom_saved and geom_saved["main"]["w"] == 1480
            checks["quit_and_geom_persist"] = True
        finally:
            xtd.close()
            stop_proc(rs_live)

        # Compute summary ratios
        if results["python"].get("idle_rss_mb") and results["rust"].get("idle_rss_mb"):
            results["speedup"] = {
                "rss_reduction_x": round(results["python"]["idle_rss_mb"] / max(0.1, results["rust"]["idle_rss_mb"]), 2),
                "pss_reduction_x": round(results["python"]["idle_pss_mb"] / max(0.1, results["rust"]["idle_pss_mb"]), 2),
                "cold_start_x": round(results["python"]["cold_start_ms"] / max(0.1, results["rust"]["cold_start_ms"]), 2),
                "cli_scan_x": round(results["python"]["cli_list_ms"] / max(0.1, results["rust"]["cli_list_ms"]), 2),
            }

        res_path = OUT_DIR / "results.json"
        res_path.write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        stop_proc(xvfb)
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
