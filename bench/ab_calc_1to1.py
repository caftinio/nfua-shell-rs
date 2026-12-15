#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + live X11 xtest interaction benchmark:
Python/PyQt6 `nfua-calc` (left) vs Rust `nfua-calc-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :215..:219 with prlimit --core=1:1.
Never touches :0 or live user configs.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-calc-rs"
PY_RUN = Path.home() / "Claude/nfua-calc/run.py"
OUT_DIR = ROOT / "bench/out/calc_1to1"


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
    for d in range(215, 220):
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
    raise RuntimeError("No free Xvfb display in :215..:219")


def make_env(
    display: str,
    tmp: Path,
    theme: str,
    mode: str = "standard",
    geometry: list[int] | None = None,
) -> dict[str, str]:
    home = tmp / "home"
    cfg = home / ".config"
    rt = tmp / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/calc").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    settings: dict = {"mode": mode}
    if geometry is not None:
        settings["geometry"] = geometry
    (cfg / "nfua/calc/settings.json").write_text(json.dumps(settings))
    return {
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
        "NFUA_CALC_SCALE": "2",
    }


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
        chunk = s.recv(65536)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_sock(sock_path: Path, timeout: float = 5.0) -> None:
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING") == "PONG":
                    return
            except OSError:
                pass
        time.sleep(0.02)
    raise RuntimeError(f"Timeout waiting for socket {sock_path}")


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


def xtest_helper(display: str, actions: list[tuple]) -> None:
    """Send real X11 XTEST mouse clicks and key presses via libX11 + libXtst on the isolated Xvfb."""
    import ctypes

    x11 = ctypes.CDLL("libX11.so.6")
    xtst = ctypes.CDLL("libXtst.so.6")

    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    x11.XFlush.argtypes = [ctypes.c_void_p]
    x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
    x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
    x11.XStringToKeysym.restype = ctypes.c_ulong
    x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
    x11.XKeysymToKeycode.restype = ctypes.c_uint

    xtst.XTestFakeMotionEvent.argtypes = [
        ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong
    ]
    xtst.XTestFakeButtonEvent.argtypes = [
        ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
    ]
    xtst.XTestFakeKeyEvent.argtypes = [
        ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
    ]

    dpy = x11.XOpenDisplay(display.encode())
    assert dpy, f"XOpenDisplay({display}) failed"
    try:
        for act in actions:
            kind = act[0]
            if kind == "click":
                x, y = int(act[1]), int(act[2])
                xtst.XTestFakeMotionEvent(dpy, -1, x, y, 0)
                x11.XSync(dpy, 0)
                time.sleep(0.02)
                xtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
                x11.XSync(dpy, 0)
                time.sleep(0.02)
                xtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
                x11.XSync(dpy, 0)
                time.sleep(0.03)
            elif kind == "move":
                x, y = int(act[1]), int(act[2])
                xtst.XTestFakeMotionEvent(dpy, -1, x, y, 0)
                x11.XSync(dpy, 0)
                time.sleep(0.02)
            elif kind == "focus":
                win_id = int(act[1])
                x11.XSetInputFocus(dpy, win_id, 1, 0)  # RevertToPointerRoot = 1, CurrentTime = 0
                x11.XSync(dpy, 0)
                time.sleep(0.03)
            elif kind == "key":
                sym_name, mods = act[1], act[2]
                mod_kcs = []
                for m in mods:
                    msym = x11.XStringToKeysym(m.encode())
                    mkc = x11.XKeysymToKeycode(dpy, msym)
                    if mkc:
                        mod_kcs.append(mkc)
                ksym = x11.XStringToKeysym(sym_name.encode())
                kc = x11.XKeysymToKeycode(dpy, ksym)
                for mkc in mod_kcs:
                    xtst.XTestFakeKeyEvent(dpy, mkc, 1, 0)
                x11.XSync(dpy, 0)
                if kc:
                    xtst.XTestFakeKeyEvent(dpy, kc, 1, 0)
                    x11.XSync(dpy, 0)
                    time.sleep(0.02)
                    xtst.XTestFakeKeyEvent(dpy, kc, 0, 0)
                    x11.XSync(dpy, 0)
                for mkc in reversed(mod_kcs):
                    xtst.XTestFakeKeyEvent(dpy, mkc, 0, 0)
                x11.XSync(dpy, 0)
                time.sleep(0.03)
    finally:
        x11.XCloseDisplay(dpy)


def run_cli_and_interaction_tests(disp: str, tmp: Path, procs: list[subprocess.Popen]) -> dict:
    """Gate 6 & Gate 7: CLI contract + live X11 xtest clicks, keyboard, modes, memory, geometry."""
    results: dict[str, bool | str | dict] = {}

    # 1. Headless CLI tests (--eval, --status, --get, --set, --keys)
    env_cli = make_env(disp, tmp / "cli_test", "dark")
    r_eval = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--eval", "0.1 + 0.2"],
        env=env_cli, capture_output=True, text=True, check=True,
    )
    ev = json.loads(r_eval.stdout.strip())
    assert ev["ok"] is True and ev["exact"] == "0.3", f"Unexpected eval: {ev}"

    r_trig = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--eval", "sin(30)"],
        env=env_cli, capture_output=True, text=True, check=True,
    )
    assert json.loads(r_trig.stdout.strip())["exact"] == "0.5"

    r_set = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--set", "programmer.word", "dword"],
        env=env_cli, capture_output=True, text=True, check=True,
    )
    assert json.loads(r_set.stdout.strip()) == "DWORD"

    r_get = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--get", "programmer.word"],
        env=env_cli, capture_output=True, text=True, check=True,
    )
    assert json.loads(r_get.stdout.strip()) == "DWORD"

    r_stat = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--status"],
        env=env_cli, capture_output=True, text=True, check=True,
    )
    st_json = json.loads(r_stat.stdout.strip())
    assert st_json["running"] is False and st_json["settings"]["programmer.word"] == "DWORD"

    r_keys = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--keys", "--json"],
        env=env_cli, capture_output=True, text=True, check=True,
    )
    assert "programmer.word" in json.loads(r_keys.stdout.strip())
    results["cli_contract"] = True

    # 2. Live X11 XTEST clicking + typing + mode switch + memory + geometry save/restore
    geom_init = [160, 120, 680, 1120]
    env_live = make_env(disp, tmp / "xtest_live", "dark", mode="standard", geometry=geom_init)
    sock = Path(env_live["XDG_RUNTIME_DIR"]) / "calc-xtest.sock"
    rs = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--test-sock", str(sock)],
        env=env_live, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    procs.append(rs)
    wait_sock(sock)
    time.sleep(0.15)

    state0 = json.loads(ask_sock(sock, "STATE"))
    gx, gy = state0["geometry"][0], state0["geometry"][1]
    btns = state0["buttons"]

    def click_btn(name: str) -> tuple:
        bx, by = btns[name]
        return ("click", gx + bx, gy + by)

    # Click 1 2 + 3 4 =  -> expect "46"
    xtest_helper(
        disp,
        [
            ("focus", state0["win_id"]),
            click_btn("1"),
            click_btn("2"),
            click_btn("add"),
            click_btn("3"),
            click_btn("4"),
            click_btn("eq"),
        ],
    )
    time.sleep(0.1)
    s1 = json.loads(ask_sock(sock, "STATE"))
    assert s1["display"] == "46", f"Click 12+34= expected 46, got {s1}"
    assert s1["history_len"] == 1, f"Expected 1 history item, got {s1}"
    results["xtest_click_12_plus_34"] = s1["display"]

    # Memory MS -> C -> MR -> expect "46"
    xtest_helper(disp, [click_btn("ms"), click_btn("clr"), click_btn("mr")])
    time.sleep(0.1)
    s_mem = json.loads(ask_sock(sock, "STATE"))
    assert s_mem["display"] == "46" and s_mem["memory_len"] == 1, f"Memory failed: {s_mem}"
    results["xtest_memory_ms_mr"] = s_mem["display"]

    # Keyboard input: * 2 Return -> expect "92"
    xtest_helper(
        disp,
        [
            ("focus", state0["win_id"]),
            ("key", "asterisk", ["Shift_L"]),
            ("key", "2", []),
            ("key", "Return", []),
        ],
    )
    time.sleep(0.1)
    s2 = json.loads(ask_sock(sock, "STATE"))
    assert s2["display"] == "92", f"Keyboard *2= expected 92, got {s2}"
    results["xtest_keyboard_mul_2"] = s2["display"]

    # Ctrl+C copy "92", Escape clear -> "0", Ctrl+V paste -> "92"
    xtest_helper(
        disp,
        [
            ("focus", state0["win_id"]),
            ("key", "c", ["Control_L"]),
            ("key", "Escape", []),
            ("key", "v", ["Control_L"]),
        ],
    )
    time.sleep(0.1)
    s_clip = json.loads(ask_sock(sock, "STATE"))
    assert s_clip["display"] == "92", f"Ctrl+C/Ctrl+V expected 92, got {s_clip}"
    results["xtest_clipboard_copy_paste"] = s_clip["display"]

    # Mode switch via keyboard: Alt+2 (Scientific), Alt+3 (Programmer), Alt+1 (Standard)
    xtest_helper(disp, [("key", "2", ["Alt_L"])])
    time.sleep(0.1)
    s_sci = json.loads(ask_sock(sock, "STATE"))
    assert s_sci["mode"] == "scientific", f"Alt+2 expected scientific, got {s_sci}"

    xtest_helper(disp, [("key", "3", ["Alt_L"])])
    time.sleep(0.1)
    s_prog = json.loads(ask_sock(sock, "STATE"))
    assert s_prog["mode"] == "programmer", f"Alt+3 expected programmer, got {s_prog}"

    xtest_helper(disp, [("key", "1", ["Alt_L"])])
    time.sleep(0.1)
    s_std = json.loads(ask_sock(sock, "STATE"))
    assert s_std["mode"] == "standard", f"Alt+1 expected standard, got {s_std}"
    results["xtest_mode_switching"] = True

    # Quit cleanly and verify geometry + mode persistence on reopen!
    ask_sock(sock, "QUIT")
    reap(rs)

    saved_cfg = json.loads((Path(env_live["XDG_CONFIG_HOME"]) / "nfua/calc/settings.json").read_text())
    assert saved_cfg["mode"] == "standard"
    assert saved_cfg["geometry"][:2] == [160, 120], f"Geometry drift on save: {saved_cfg['geometry']}"

    # Reopen and confirm exact geometry restore
    sock2 = Path(env_live["XDG_RUNTIME_DIR"]) / "calc-xtest2.sock"
    rs2 = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--test-sock", str(sock2)],
        env=env_live, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    procs.append(rs2)
    wait_sock(sock2)
    time.sleep(0.12)
    s_reopen = json.loads(ask_sock(sock2, "STATE"))
    assert s_reopen["geometry"] == saved_cfg["geometry"], (
        f"Geometry restore mismatch: {s_reopen['geometry']} vs {saved_cfg['geometry']}"
    )
    results["geometry_save_restore"] = s_reopen["geometry"]
    ask_sock(sock2, "QUIT")
    reap(rs2)

    return results


def main() -> None:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")
    if not PY_RUN.exists():
        raise SystemExit(f"Python reference not found: {PY_RUN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-calc-"))
    disp, xvfb = start_xvfb()
    procs: list[subprocess.Popen] = []

    try:
        # 1. Automated live X11 xtest + CLI + geometry tests
        interaction = run_cli_and_interaction_tests(disp, tmp, procs)

        # 2. Cold-start latency: Rust (5 runs) vs Python (3 runs)
        rs_cold_runs: list[float] = []
        for idx in range(5):
            env_c = make_env(disp, tmp / f"rs_cold_{idx}", "dark", "standard", [100, 100, 680, 1120])
            shot_p = tmp / f"cold_{idx}.png"
            t0 = time.perf_counter()
            r = subprocess.run(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--shot", str(shot_p)],
                env=env_c, capture_output=True, text=True, check=True,
            )
            wall_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            info = json.loads(r.stdout.strip())
            rs_cold_runs.append(round(float(info.get("open_ms", wall_ms)), 2))

        py_cold_runs: list[float] = []
        for idx in range(3):
            env_c = make_env(disp, tmp / f"py_cold_{idx}", "dark", "standard", [100, 100, 680, 1120])
            sock_py = Path(env_c["XDG_RUNTIME_DIR"]) / f"nfua-calc-{os.getuid()}.sock"
            t0 = time.perf_counter()
            p = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_RUN)],
                env=env_c, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            procs.append(p)
            dl = time.monotonic() + 8.0
            while time.monotonic() < dl:
                if sock_py.exists():
                    try:
                        if ask_sock(sock_py, "PING") == "PONG":
                            py_cold_runs.append(round((time.perf_counter() - t0) * 1000.0, 2))
                            break
                    except OSError:
                        pass
                time.sleep(0.01)
            reap(p)

        # Park pointer at (0, 0) so no stray hover tile appears in any screenshot
        xtest_helper(disp, [("move", 0, 0)])

        # 3. Rust Active RSS/PSS + interaction paint latency + ALL mode screenshots
        env_rs = make_env(disp, tmp / "rs_live", "dark", "standard", [100, 100, 680, 1120])
        sock = Path(env_rs["XDG_RUNTIME_DIR"]) / "calc-bench.sock"
        rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--test-sock", str(sock)],
            env=env_rs, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        procs.append(rs)
        wait_sock(sock)
        time.sleep(0.25)
        rs_rss, rs_pss = read_mem_mb(rs.pid)

        # Capture clean initial Standard Dark/Light, Scientific, Programmer, Converter first
        ask_sock(sock, "THEME dark")
        ask_sock(sock, "MODE standard")
        ask_sock(sock, "RESIZE 680 1120")
        time.sleep(0.08)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_dark.png'}")

        ask_sock(sock, "THEME light")
        time.sleep(0.08)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_light.png'}")

        ask_sock(sock, "THEME dark")
        ask_sock(sock, "MODE scientific")
        ask_sock(sock, "RESIZE 680 1240")
        time.sleep(0.08)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_scientific.png'}")

        ask_sock(sock, "MODE programmer")
        ask_sock(sock, "RESIZE 680 1280")
        time.sleep(0.08)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_programmer.png'}")

        ask_sock(sock, "MODE length")
        ask_sock(sock, "RESIZE 680 1120")
        time.sleep(0.08)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_converter.png'}")

        # Measure 15 wake-to-paint key presses (also populates History for docked capture!)
        ask_sock(sock, "MODE standard")
        ask_sock(sock, "RESIZE 1400 1120")
        time.sleep(0.08)
        paint_ms_list: list[float] = []
        for k in ["1", "2", "add", "3", "4", "eq", "clr", "9", "mul", "9", "eq", "clr", "5", "bs", "clr"]:
            t0 = time.perf_counter()
            ask_sock(sock, f"KEY {k}")
            paint_ms_list.append(round((time.perf_counter() - t0) * 1000.0, 3))
        time.sleep(0.08)
        ask_sock(sock, f"SHOT {raw_dir / 'rs_docked.png'}")

        ask_sock(sock, "QUIT")
        reap(rs)

        # 4. Python Reference Active RSS/PSS + ALL matching mode screenshots
        py_rss = 0.0
        py_pss = 0.0
        for tag, theme, mode, geom in [
            ("dark", "dark", "standard", [100, 100, 680, 1120]),
            ("light", "light", "standard", [100, 100, 680, 1120]),
            ("scientific", "dark", "scientific", [100, 100, 680, 1240]),
            ("programmer", "dark", "programmer", [100, 100, 680, 1280]),
            ("docked", "dark", "standard", [100, 100, 1400, 1120]),
            ("converter", "dark", "converter", [100, 100, 680, 1120]),
        ]:
            xtest_helper(disp, [("move", 0, 0)])
            env_py = make_env(disp, tmp / f"py_{tag}", theme, mode, geom)
            py = subprocess.Popen(
                ["prlimit", "--core=1:1", "python3", str(PY_RUN)],
                env=env_py, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            procs.append(py)
            time.sleep(1.3)
            if tag == "dark":
                py_rss, py_pss = read_mem_mb(py.pid)
            if tag == "docked":
                # Populate matching History items (12 + 34 = 46, 9 * 9 = 81) on Python too!
                xtest_helper(
                    disp,
                    [
                        ("click", 250, 250),
                        ("key", "1", []), ("key", "2", []), ("key", "plus", ["Shift_L"]),
                        ("key", "3", []), ("key", "4", []), ("key", "Return", []),
                        ("key", "Escape", []),
                        ("key", "9", []), ("key", "asterisk", ["Shift_L"]),
                        ("key", "9", []), ("key", "Return", []),
                        ("key", "Escape", []),
                        ("move", 0, 0),
                    ],
                )
                time.sleep(0.2)
            grab_root_crop(disp, raw_dir / f"py_{tag}.png")
            reap(py)

        # 5. Compose Side-by-Side 200% HiDPI Proofs
        rs_cold_p50 = sorted(rs_cold_runs)[len(rs_cold_runs) // 2]
        py_cold_p50 = sorted(py_cold_runs)[len(py_cold_runs) // 2] if py_cold_runs else 0.0
        paint_sorted = sorted(paint_ms_list)
        paint_p50 = paint_sorted[len(paint_sorted) // 2]
        paint_p95 = paint_sorted[int(len(paint_sorted) * 0.95)]

        pairs = [
            (
                "dark",
                "compare_calc_dark.png",
                f"Python/PyQt6 nfua-calc (Dark — {py_rss:.1f} MB RSS, {py_cold_p50:.0f} ms)",
                f"Rust nfua-calc-rs 1:1 (Dark — {rs_rss:.1f} MB RSS, {rs_cold_p50:.1f} ms)",
            ),
            (
                "light",
                "compare_calc_light.png",
                f"Python/PyQt6 nfua-calc (Light — {py_rss:.1f} MB RSS)",
                f"Rust nfua-calc-rs 1:1 (Light — {rs_rss:.1f} MB RSS)",
            ),
            (
                "scientific",
                "compare_calc_scientific.png",
                "Python/PyQt6 nfua-calc (Scientific, 200% HiDPI)",
                "Rust nfua-calc-rs 1:1 (Scientific, 200% HiDPI)",
            ),
            (
                "programmer",
                "compare_calc_programmer.png",
                "Python/PyQt6 nfua-calc (Programmer, 200% HiDPI)",
                "Rust nfua-calc-rs 1:1 (Programmer, 200% HiDPI)",
            ),
            (
                "docked",
                "compare_calc_docked.png",
                "Python/PyQt6 nfua-calc (Docked History/Memory, 200% HiDPI)",
                "Rust nfua-calc-rs 1:1 (Docked History/Memory, 200% HiDPI)",
            ),
            (
                "converter",
                "compare_calc_converter.png",
                "Python/PyQt6 nfua-calc (Length Converter, 200% HiDPI)",
                "Rust nfua-calc-rs 1:1 (Length Converter, 200% HiDPI)",
            ),
        ]
        shots = []
        for tag, fname, ll, rl in pairs:
            out_p = OUT_DIR / fname
            compose_side_by_side(raw_dir / f"py_{tag}.png", raw_dir / f"rs_{tag}.png", out_p, ll, rl)
            shots.append(str(out_p))

        results = {
            "display": disp,
            "scale": "200% (3840x2160, NFUA_CALC_SCALE=2)",
            "python_reference": {
                "active_rss_mb": py_rss,
                "active_pss_mb": py_pss,
                "cold_start_ms_runs": py_cold_runs,
                "cold_start_p50_ms": py_cold_p50,
            },
            "rust_1to1": {
                "active_rss_mb": rs_rss,
                "active_pss_mb": rs_pss,
                "cold_start_ms_runs": rs_cold_runs,
                "cold_start_p50_ms": rs_cold_p50,
                "paint_latency_p50_ms": paint_p50,
                "paint_latency_p95_ms": paint_p95,
                "binary_size_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
            },
            "speedup": {
                "rss_reduction_x": round(py_rss / max(rs_rss, 0.1), 2),
                "pss_reduction_x": round(py_pss / max(rs_pss, 0.1), 2),
                "cold_start_speedup_x": round(py_cold_p50 / max(rs_cold_p50, 0.1), 2)
                if py_cold_p50 > 0
                else 0.0,
            },
            "interaction_tests": interaction,
            "screenshots": shots,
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
