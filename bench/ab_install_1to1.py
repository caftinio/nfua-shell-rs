#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency + live X11 interactive test suite:
Python/PyQt6 `nfua-install` (left) vs Rust `nfua-install-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb displays (:285..:289) with `prlimit --core=1:1`,
isolated HOME/XDG_CONFIG_HOME/XDG_RUNTIME_DIR, and PID-verified cleanup.
Never touches DISPLAY=:0, live configs, or real sudo/apt install.
"""

from __future__ import annotations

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
RUST_BIN = ROOT / "target/release/nfua-install-rs"
PY_REPO = Path.home() / "Claude" / "nfua-install"
OUT_DIR = ROOT / "bench/out/install_1to1"
DISPLAY_RANGE = range(285, 290)


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    """Return (VmRSS_MB, VmHWM_MB, PSS_MB) for pid."""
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


def start_xvfb(preferred: int = 285) -> tuple[int, subprocess.Popen]:
    order = [preferred] + [d for d in DISPLAY_RANGE if d != preferred]
    for d in order:
        if Path(f"/tmp/.X{d}-lock").exists():
            continue
        p = subprocess.Popen(
            ["Xvfb", f":{d}", "-screen", "0", "3840x2160x24", "-dpi", "192", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return d, p
            if p.poll() is not None:
                break
            time.sleep(0.03)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :285..:289")


def reap_proc(proc: subprocess.Popen | None, expected_display: str | None = None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        if expected_display is not None:
            try:
                env_raw = Path(f"/proc/{proc.pid}/environ").read_bytes()
                if f"DISPLAY={expected_display}".encode() not in env_raw and b"Xvfb" not in Path(f"/proc/{proc.pid}/cmdline").read_bytes():
                    return
            except OSError:
                pass
        proc.terminate()
        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def make_env(display: str, tmp: Path, theme: str = "dark") -> dict[str, str]:
    home = tmp / f"home_{theme}_{display.lstrip(':')}"
    cfg = home / ".config"
    rt = tmp / f"rt_{theme}_{display.lstrip(':')}"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/install").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_SCALE_FACTOR": "2",
        "NFUA_HIDDEN_DISPLAY": "1",
        "NFUA_INSTALL_NO_MODAL": "1",
        "NFUA_INSTALL_OFFLINE": "1",
        "NFUA_INSTALL_CATALOG_DIR": str(PY_REPO / "catalog"),
        "NFUA_INSTALL_ASSETS_DIR": str(PY_REPO),
    }


def ask_sock(sock_path: Path, line: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((line + "\n").encode("utf-8"))
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def compose_side_by_side(left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str) -> None:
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
    draw.text((pad, 14), left_lbl, fill=(235, 240, 248), font=font)
    draw.text((pad * 2 + l_im.width, 14), right_lbl, fill=(86, 204, 242), font=font)
    canvas.paste(l_im, (pad, hdr + pad // 2))
    canvas.paste(r_im, (pad * 2 + l_im.width, hdr + pad // 2))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_path)


def capture_python_and_bench(display: str, tmp: Path, theme: str, shots_dir: Path) -> dict:
    env = make_env(display, tmp, theme)
    out_json = tmp / f"py_metrics_{theme}.json"
    code = f"""
import json, os, sys, time
t0 = time.perf_counter()
sys.path.insert(0, {str(PY_REPO)!r})
import libpath
from PyQt6.QtCore import QTimer
from nfua_install.ui import app as ui_app

qapp = ui_app.build(['nfua-install'])
a = ui_app.open_app(qapp)
a.win.resize(1000, 640)
a.win.show()
a.win.show_page('browse')
qapp.processEvents()
first_paint_ms = round((time.perf_counter() - t0) * 1000.0, 2)

def mem_mb():
    rss = hwm = pss = 0.0
    for ln in open(f'/proc/{{os.getpid()}}/status'):
        if ln.startswith('VmRSS:'): rss = float(ln.split()[1]) / 1024.0
        elif ln.startswith('VmHWM:'): hwm = float(ln.split()[1]) / 1024.0
    try:
        for ln in open(f'/proc/{{os.getpid()}}/smaps_rollup'):
            if ln.startswith('Pss:'): pss = float(ln.split()[1]) / 1024.0; break
    except OSError:
        pass
    return round(rss, 2), round(hwm, 2), round(pss, 2)

def save(name):
    qapp.processEvents()
    a.win.grab().save(os.path.join({str(shots_dir)!r}, f'py_{theme}_{{name}}.png'))

def finish():
    rss, hwm, pss = mem_mb()
    with open({str(out_json)!r}, 'w') as f:
        json.dump({{'cold_start_ms': first_paint_ms, 'rss_mb': rss, 'peak_rss_mb': hwm, 'pss_mb': pss}}, f)
    qapp.quit()

def step_sources():
    save('sources')
    finish()

def step_extras():
    save('extras')
    a.win.show_page('sources')
    QTimer.singleShot(450, step_sources)

def step_updates():
    save('updates')
    a.win.show_page('extras')
    QTimer.singleShot(450, step_extras)

def step_detail():
    save('detail')
    a.win.show_page('updates')
    QTimer.singleShot(600, step_updates)

def step_apps():
    save('apps')
    if {theme!r} == 'dark':
        a.win.pages['browse']._select_key('steam-installer')
        QTimer.singleShot(500, step_detail)
    else:
        finish()

QTimer.singleShot(1200, step_apps)
qapp.exec()
"""
    subprocess.run(
        ["prlimit", "--core=1:1", sys.executable, "-c", code],
        env=env,
        timeout=45,
        check=True,
    )
    return json.loads(out_json.read_text())


def capture_rust_shots_and_bench(display: str, tmp: Path, theme: str, shots_dir: Path) -> dict:
    env = make_env(display, tmp, theme)

    # 1. Measure cold start via --shot --standalone (first painted frame!)
    apps_png = shots_dir / f"rs_{theme}_apps.png"
    r = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", "--shot", str(apps_png)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=20,
        check=True,
    )
    shot_meta = json.loads(r.stdout.strip().splitlines()[-1])

    if theme == "dark":
        for name, extra_args in (
            ("detail", ["--entry", "steam"]),
            ("updates", ["--page", "updates"]),
            ("extras", ["--page", "extras"]),
            ("sources", ["--page", "sources"]),
        ):
            subprocess.run(
                ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone", *extra_args, "--shot", str(shots_dir / f"rs_{theme}_{name}.png")],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                timeout=20,
                check=True,
            )

    # 2. Measure live idle RSS / Peak RSS / PSS on private Xvfb
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN)],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    sock = Path(env["XDG_RUNTIME_DIR"]) / f"nfua-install-{os.getuid()}.sock"
    try:
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if sock.exists():
                try:
                    if ask_sock(sock, "PING", 1.0) == "PONG":
                        break
                except OSError:
                    pass
            time.sleep(0.03)
        time.sleep(0.35)
        rss, hwm, pss = read_mem_mb(proc.pid)
        try:
            ask_sock(sock, "QUIT", 2.0)
        except OSError:
            pass
        proc.wait(timeout=4.0)
    finally:
        reap_proc(proc, display)

    return {
        "cold_start_ms": shot_meta["open_ms"],
        "dpkg_scan_ms": shot_meta["dpkg_scan_ms"],
        "dpkg_count": shot_meta["dpkg_count"],
        "catalog_count": shot_meta["catalog_count"],
        "rss_mb": rss,
        "peak_rss_mb": hwm,
        "pss_mb": pss,
    }


def run_cli_contract_tests(tmp: Path) -> dict:
    env = make_env(":285", tmp, "dark")
    env["NFUA_AUTOMATION"] = "1"
    checks = {}

    def run_json(*args: str):
        r = subprocess.run(
            ["prlimit", "--core=1:1", str(RUST_BIN), *args],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=20,
            check=True,
        )
        return json.loads(r.stdout)

    st = run_json("--status")
    assert st["app"] == "nfua-install" and st["read_only"] is True
    checks["status"] = True

    cat = run_json("--catalog", "--json")
    assert cat["count"] >= 40
    checks["catalog_count"] = cat["count"]

    wb = run_json("--winboat", "--json")
    assert "kvm_ready" in wb and "summary_lines" in wb
    checks["winboat"] = True

    res = run_json("--resolve", "--json")
    assert "packages" in res and "opencl_icd" in res["packages"]
    checks["resolve"] = True

    ex = run_json("--extras", "--json")
    assert len(ex["bundles"]) >= 2 and len(ex["components"]) >= 5
    checks["extras"] = True

    dr = run_json("--dry-run", "photocraft")
    assert dr["ok"] is True and dr["dry_run"] is True and dr["name"] == "PhotoCraft"
    checks["dry_run_artcraft"] = True

    # Inspect mock .deb magic & SHA-256
    fake_deb = tmp / "sample.deb"
    fake_deb.write_bytes(b"!<arch>\ndebian-binary   0\n")
    r_insp = subprocess.run(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--inspect", str(fake_deb), "--json"],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=10,
    )
    insp = json.loads(r_insp.stdout)
    assert insp["kind"] == "deb" and len(insp["sha256"]) == 64
    checks["inspect_deb"] = True

    # --keys / --set / --get
    subprocess.run([str(RUST_BIN), "--set", "prefer_flatpak=true"], env=env, check=True, stdout=subprocess.DEVNULL)
    g = subprocess.run([str(RUST_BIN), "--get", "prefer_flatpak"], env=env, check=True, stdout=subprocess.PIPE, text=True).stdout.strip()
    assert g == "true", f"expected true got {g!r}"
    checks["cli_get_set"] = True

    return checks


def run_live_x11_xtest_suite(display: str, tmp: Path) -> dict:
    """Exercise live X11 mouse clicks, wheel coalescing, sidebar navigation, category filter,
    card details, and IPC commands on private Xvfb using python-xlib XTest (zero :0 access!)."""
    env = make_env(display, tmp, "dark")
    sock = Path(env["XDG_RUNTIME_DIR"]) / f"nfua-install-{os.getuid()}.sock"
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN)],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    results = {}
    try:
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if sock.exists():
                try:
                    if ask_sock(sock, "PING", 1.0) == "PONG":
                        break
                except OSError:
                    pass
            time.sleep(0.03)
        assert ask_sock(sock, "PING", 2.0) == "PONG"
        results["ipc_ping"] = True

        import ctypes

        x11 = ctypes.CDLL("libX11.so.6")
        xtst = ctypes.CDLL("libXtst.so.6")

        x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        x11.XOpenDisplay.restype = ctypes.c_void_p
        x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        x11.XDefaultRootWindow.restype = ctypes.c_ulong
        x11.XQueryTree.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
            ctypes.POINTER(ctypes.c_uint),
        ]
        x11.XQueryTree.restype = ctypes.c_int
        x11.XFree.argtypes = [ctypes.c_void_p]
        x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        x11.XCloseDisplay.argtypes = [ctypes.c_void_p]

        class XWindowAttributes(ctypes.Structure):
            _fields_ = [
                ("x", ctypes.c_int),
                ("y", ctypes.c_int),
                ("width", ctypes.c_int),
                ("height", ctypes.c_int),
                ("border_width", ctypes.c_int),
                ("depth", ctypes.c_int),
                ("visual", ctypes.c_void_p),
                ("root", ctypes.c_ulong),
                ("c_class", ctypes.c_int),
                ("bit_gravity", ctypes.c_int),
                ("win_gravity", ctypes.c_int),
                ("backing_store", ctypes.c_int),
                ("backing_planes", ctypes.c_ulong),
                ("backing_pixel", ctypes.c_ulong),
                ("save_under", ctypes.c_int),
                ("colormap", ctypes.c_ulong),
                ("map_installed", ctypes.c_int),
                ("map_state", ctypes.c_int),
                ("all_event_masks", ctypes.c_long),
                ("your_event_mask", ctypes.c_long),
                ("do_not_propagate_mask", ctypes.c_long),
                ("override_redirect", ctypes.c_int),
                ("screen", ctypes.c_void_p),
            ]

        x11.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(XWindowAttributes)]
        x11.XGetWindowAttributes.restype = ctypes.c_int
        xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
        xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]

        dpy = x11.XOpenDisplay(display.encode("ascii"))
        assert dpy, f"XOpenDisplay({display}) failed"
        root = x11.XDefaultRootWindow(dpy)

        # Find the mapped App Installer window
        wx = wy = ww = wh = 0
        found = False
        for _ in range(40):
            r_ret = ctypes.c_ulong()
            p_ret = ctypes.c_ulong()
            children = ctypes.POINTER(ctypes.c_ulong)()
            nchildren = ctypes.c_uint()
            if x11.XQueryTree(dpy, root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(children), ctypes.byref(nchildren)):
                for i in range(nchildren.value):
                    wa = XWindowAttributes()
                    if x11.XGetWindowAttributes(dpy, children[i], ctypes.byref(wa)):
                        if wa.map_state == 2 and wa.width >= 1000 and wa.height >= 800:
                            wx, wy, ww, wh = wa.x, wa.y, wa.width, wa.height
                            found = True
                            break
                if children:
                    x11.XFree(children)
            if found:
                break
            time.sleep(0.05)
        assert found, "Rust App Installer window did not map"
        results["window_geom_px"] = [ww, wh]

        def click_logical(lx: int, ly: int):
            px = wx + int(lx * 2)
            py = wy + int(ly * 2)
            xtst.XTestFakeMotionEvent(dpy, -1, px, py, 0)
            x11.XSync(dpy, 0)
            xtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.02)
            xtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.12)

        def status():
            return json.loads(ask_sock(sock, "STATUS", 2.0))

        # 1. Click "Gaming" category pill (around logical x=335, y=102)
        click_logical(335, 102)
        st1 = status()
        assert st1["category"] == "gaming", f"expected gaming, got {st1}"
        results["click_gaming_pill"] = True

        # 2. Click "All" category pill (around logical x=255, y=102)
        click_logical(255, 102)
        st2 = status()
        assert st2["category"] == "all", f"expected all, got {st2}"
        results["click_all_pill"] = True

        # 3. Click "Updates" sidebar row (logical x=80, y=50)
        click_logical(80, 50)
        st3 = status()
        assert st3["page"] == "updates", f"expected updates, got {st3}"
        results["click_updates_tab"] = True

        # 4. Click "NFUA Extras" sidebar row (logical x=80, y=80)
        click_logical(80, 80)
        st4 = status()
        assert st4["page"] == "extras", f"expected extras, got {st4}"
        results["click_extras_tab"] = True

        # 5. Click "Sources & History" sidebar row (logical x=80, y=110)
        click_logical(80, 110)
        st5 = status()
        assert st5["page"] == "sources", f"expected sources, got {st5}"
        results["click_sources_tab"] = True

        # 6. Click "Apps" sidebar row (logical x=80, y=20)
        click_logical(80, 20)
        st6 = status()
        assert st6["page"] == "browse", f"expected browse, got {st6}"
        results["click_apps_tab"] = True

        # 7. Send 3x rapid wheel burst on Cards area and verify app stays responsive
        xtst.XTestFakeMotionEvent(dpy, -1, wx + 1000, wy + 600, 0)
        for _ in range(3):
            xtst.XTestFakeButtonEvent(dpy, 5, 1, 0)
            xtst.XTestFakeButtonEvent(dpy, 5, 0, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.08)
        assert ask_sock(sock, "PING", 2.0) == "PONG"
        results["wheel_burst_ok"] = True

        # 8. Test IPC ENTRY deep link (ArtCraft PhotoCraft)
        assert ask_sock(sock, "ENTRY\tphotocraft", 2.0) == "OK"
        results["ipc_entry_photocraft"] = True

        # 9. Clean IPC QUIT & verify persisted window geometry
        assert ask_sock(sock, "QUIT", 2.0) == "OK"
        rc = proc.wait(timeout=4.0)
        assert rc == 0, f"expected clean exit 0, got {rc}"
        geom_file = Path(env["XDG_CONFIG_HOME"]) / "nfua/nfua-install/windows.json"
        results["geom_saved"] = geom_file.is_file()
        x11.XCloseDisplay(dpy)
    finally:
        reap_proc(proc, display)
    return results


def main() -> int:
    if not RUST_BIN.is_file():
        print(f"Missing release binary: {RUST_BIN}", file=sys.stderr)
        return 1

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    shots_dir = OUT_DIR / "raw"
    shots_dir.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-install-"))

    xvfb1 = xvfb2 = None
    try:
        d1, xvfb1 = start_xvfb(285)
        d2, xvfb2 = start_xvfb(286)
        disp1 = f":{d1}"
        disp2 = f":{d2}"

        py_dark = capture_python_and_bench(disp1, tmp, "dark", shots_dir)
        py_light = capture_python_and_bench(disp1, tmp, "light", shots_dir)
        rs_dark = capture_rust_shots_and_bench(disp1, tmp, "dark", shots_dir)
        rs_light = capture_rust_shots_and_bench(disp1, tmp, "light", shots_dir)

        # Compose 200% HiDPI side-by-side comparison PNGs
        compose_side_by_side(
            shots_dir / "py_dark_apps.png",
            shots_dir / "rs_dark_apps.png",
            OUT_DIR / "compare_install_dark.png",
            f"Python/PyQt6 nfua-install (Dark) — {py_dark['rss_mb']} MB RSS · {py_dark['cold_start_ms']} ms",
            f"Rust nfua-install-rs (Dark) — {rs_dark['rss_mb']} MB RSS · {rs_dark['cold_start_ms']} ms",
        )
        compose_side_by_side(
            shots_dir / "py_light_apps.png",
            shots_dir / "rs_light_apps.png",
            OUT_DIR / "compare_install_light.png",
            f"Python/PyQt6 nfua-install (Light) — {py_light['rss_mb']} MB RSS · {py_light['cold_start_ms']} ms",
            f"Rust nfua-install-rs (Light) — {rs_light['rss_mb']} MB RSS · {rs_light['cold_start_ms']} ms",
        )
        for tab in ("detail", "updates", "extras", "sources"):
            compose_side_by_side(
                shots_dir / f"py_dark_{tab}.png",
                shots_dir / f"rs_dark_{tab}.png",
                OUT_DIR / f"compare_install_{tab}_dark.png",
                f"Python nfua-install ({tab})",
                f"Rust nfua-install-rs ({tab})",
            )

        cli_checks = run_cli_contract_tests(tmp)
        x11_checks = run_live_x11_xtest_suite(disp2, tmp)

        results = {
            "python_dark": py_dark,
            "python_light": py_light,
            "rust_dark": rs_dark,
            "rust_light": rs_light,
            "speedup_cold_start_x": round(py_dark["cold_start_ms"] / max(0.1, rs_dark["cold_start_ms"]), 2),
            "rss_reduction_x": round(py_dark["rss_mb"] / max(0.1, rs_dark["rss_mb"]), 2),
            "pss_reduction_x": round(py_dark["pss_mb"] / max(0.1, rs_dark["pss_mb"]), 2),
            "cli_checks": cli_checks,
            "x11_live_checks": x11_checks,
            "proofs": [
                str(OUT_DIR / "compare_install_dark.png"),
                str(OUT_DIR / "compare_install_light.png"),
                str(OUT_DIR / "compare_install_detail_dark.png"),
                str(OUT_DIR / "compare_install_updates_dark.png"),
                str(OUT_DIR / "compare_install_extras_dark.png"),
                str(OUT_DIR / "compare_install_sources_dark.png"),
            ],
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        reap_proc(xvfb1)
        reap_proc(xvfb2)
        shutil.rmtree(tmp, ignore_errors=True)
        # Assert zero leftover Xvfb on our :285..:289 display slice
        leftover = subprocess.run(["pgrep", "-af", "Xvfb :28[5-9]"], stdout=subprocess.PIPE, text=True).stdout.strip()
        if leftover:
            print(f"WARNING leftover Xvfb: {leftover}", file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main())
