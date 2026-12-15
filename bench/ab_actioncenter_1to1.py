#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency + live X11 XTest interaction benchmark:
Python `nfua-actioncenter` (left) vs Rust `nfua-actioncenter-rs` (right) at 200% HiDPI
(3840x2160 @ 192 DPI).

Strictly isolated on private Xvfb display (:310..:314) + private dbus-daemon with
`prlimit --core=1:1`, isolated HOME/XDG_CONFIG_HOME/XDG_DATA_HOME/XDG_RUNTIME_DIR,
and zero leftover processes. Never touches :0 or live user configs.
"""

from __future__ import annotations

import ctypes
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
RUST_BIN = ROOT / "target/release/nfua-actioncenter-rs"
PY_ENTRY = Path(os.environ.get("NFUA_AC_PY_ENTRY") or (Path.home() / "Claude/nfua-actioncenter/run.py"))
OUT_DIR = ROOT / "bench/out/actioncenter_1to1"

# ---------------------------------------------------------------------------
# Minimal ctypes X11 + XTest helpers
# ---------------------------------------------------------------------------

x11 = ctypes.CDLL("libX11.so.6")
xtst = ctypes.CDLL("libXtst.so.6")


class XImage(ctypes.Structure):
    _fields_ = [
        ("width", ctypes.c_int), ("height", ctypes.c_int), ("xoffset", ctypes.c_int),
        ("format", ctypes.c_int), ("data", ctypes.c_void_p), ("byte_order", ctypes.c_int),
        ("bitmap_unit", ctypes.c_int), ("bitmap_bit_order", ctypes.c_int),
        ("bitmap_pad", ctypes.c_int), ("depth", ctypes.c_int), ("bytes_per_line", ctypes.c_int),
        ("bits_per_pixel", ctypes.c_int), ("red_mask", ctypes.c_ulong),
        ("green_mask", ctypes.c_ulong), ("blue_mask", ctypes.c_ulong),
    ]


class XWindowAttributes(ctypes.Structure):
    _fields_ = [
        ("x", ctypes.c_int), ("y", ctypes.c_int), ("width", ctypes.c_int), ("height", ctypes.c_int),
        ("border_width", ctypes.c_int), ("depth", ctypes.c_int), ("visual", ctypes.c_void_p),
        ("root", ctypes.c_ulong), ("c_class", ctypes.c_int), ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int), ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong), ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int), ("colormap", ctypes.c_ulong), ("map_installed", ctypes.c_int),
        ("map_state", ctypes.c_int), ("all_event_masks", ctypes.c_long),
        ("your_event_mask", ctypes.c_long), ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int), ("screen", ctypes.c_void_p),
    ]


x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XQueryTree.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(ctypes.c_ulong),
    ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
    ctypes.POINTER(ctypes.c_uint),
]
x11.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(XWindowAttributes)]
x11.XGetImage.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_int,
]
x11.XGetImage.restype = ctypes.POINTER(XImage)
x11.XFree.argtypes = [ctypes.c_void_p]
x11.XFlush.argtypes = [ctypes.c_void_p]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]

xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]


def grab_biggest_window(disp: str, min_w: int, min_h: int) -> tuple[Image.Image, tuple[int, int, int, int]]:
    dpy = x11.XOpenDisplay(disp.encode())
    assert dpy, f"XOpenDisplay failed on {disp}"
    try:
        root = x11.XDefaultRootWindow(dpy)
        r_ret, p_ret = ctypes.c_ulong(), ctypes.c_ulong()
        ch = ctypes.POINTER(ctypes.c_ulong)()
        nch = ctypes.c_uint()
        x11.XQueryTree(dpy, root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(ch), ctypes.byref(nch))
        wins = []
        for i in range(nch.value):
            w = ch[i]
            a = XWindowAttributes()
            if x11.XGetWindowAttributes(dpy, w, ctypes.byref(a)) and a.map_state == 2 and a.width >= min_w and a.height >= min_h:
                wins.append((a.width * a.height, int(w), a.x, a.y, a.width, a.height))
        if ch:
            x11.XFree(ch)
        wins.sort(reverse=True)
        assert wins, f"no mapped window >= {min_w}x{min_h} on {disp}"
        _, wid, x, y, w, h = wins[0]
        img_p = x11.XGetImage(dpy, wid, 0, 0, w, h, 0xFFFFFFFF, 2)
        assert img_p
        img = img_p.contents
        raw = ctypes.string_at(img.data, img.bytes_per_line * img.height)
        pil = Image.frombuffer("RGB", (img.width, img.height), raw, "raw", "BGRX", img.bytes_per_line, 1).copy()
        x11.XFree(img_p)
        return pil, (x, y, w, h)
    finally:
        x11.XCloseDisplay(dpy)


def xtest_click(disp: str, x: int, y: int) -> None:
    dpy = x11.XOpenDisplay(disp.encode())
    assert dpy
    try:
        xtst.XTestFakeMotionEvent(dpy, -1, x, y, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, 1, 1, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.03)
        xtst.XTestFakeButtonEvent(dpy, 1, 0, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.08)
    finally:
        x11.XCloseDisplay(dpy)


def ask_sock(sock: Path, line: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock))
    s.sendall((line + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        ch = s.recv(65536)
        if not ch:
            break
        data += ch
    s.close()
    return data.decode().strip()


def read_mem_mb(pid: int) -> tuple[float, float]:
    """Return (VmRSS_MB, PSS_MB) for pid."""
    rss_kb = 0
    pss_kb = 0
    try:
        for ln in Path(f"/proc/{pid}/status").read_text().splitlines():
            if ln.startswith("VmRSS:"):
                rss_kb = int(ln.split()[1])
                break
    except OSError:
        pass
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Pss:"):
                pss_kb = int(ln.split()[1])
                break
    except OSError:
        pss_kb = rss_kb
    return round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2)


def pick_free_display() -> tuple[str, subprocess.Popen]:
    for n in range(310, 315):
        if Path(f"/tmp/.X{n}-lock").exists() or Path(f"/tmp/.X11-unix/X{n}").exists():
            continue
        disp = f":{n}"
        p = subprocess.Popen(
            ["prlimit", "--core=1:1", "Xvfb", disp, "-noreset", "-screen", "0", "3840x2160x24", "-dpi", "192", "-nolisten", "tcp"],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        for _ in range(100):
            if Path(f"/tmp/.X11-unix/X{n}").exists():
                return disp, p
            if p.poll() is not None:
                break
            time.sleep(0.025)
        p.kill()
        p.wait()
    raise RuntimeError("No free display in :310..:314")


def reap_proc(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    try:
        p.terminate()
        p.wait(timeout=1.5)
    except Exception:
        try:
            p.kill()
            p.wait(timeout=1.0)
        except Exception:
            pass


def send_notif(env: dict[str, str], app: str, summary: str, body: str, actions: str, hints: str, timeout: int = 0) -> None:
    subprocess.run(
        [
            "gdbus", "call", "--session",
            "--dest", "org.freedesktop.Notifications",
            "--object-path", "/org/freedesktop/Notifications",
            "--method", "org.freedesktop.Notifications.Notify",
            "--", app, "0", "", summary, body, actions, hints, str(timeout),
        ],
        env=env, check=True, stdout=subprocess.DEVNULL,
    )


def run_candidate(name: str, cmd: list[str], disp: str, is_rust: bool) -> dict:
    root = Path(tempfile.mkdtemp(prefix=f"nfua-rust-lab-ab-{name}-"))
    dbus_p = daemon = None
    try:
        home = root / "home"
        cfg = root / "config"
        data = root / "data"
        rt = root / "runtime"
        stub = root / "stub"
        for d in (home, cfg, data, rt, stub):
            d.mkdir(parents=True, exist_ok=True)
        os.chmod(rt, 0o700)
        (cfg / "nfua" / "shell").mkdir(parents=True, exist_ok=True)
        (cfg / "nfua" / "shell" / "theme.json").write_text(json.dumps({"shell": "dark", "accent": "#0078d7"}))
        (cfg / "nfua" / "shell" / "fonts.json").write_text(json.dumps({"smoothing": "off"}))
        (stub / "volume").write_text("0.65 0")
        (stub / "brightness.value").write_text("80")
        (stub / "network").write_text("Wired connection 1")
        (stub / "mic").write_text("1")
        (stub / "load").write_text(json.dumps({"cpu": 12, "ram": 34, "gpu": 7}))
        (rt / "tb.json").write_text(json.dumps({
            "version": 1, "edge": "bottom", "workarea": [0, 0, 3840, 2080], "monitor": [0, 0, 3840, 2160],
        }))

        bus_sock = rt / "bus.sock"
        bus_addr = f"unix:path={bus_sock}"
        dbus_p = subprocess.Popen(
            ["dbus-daemon", "--session", "--nofork", "--nopidfile", f"--address={bus_addr}"],
            env={"HOME": str(home), "XDG_RUNTIME_DIR": str(rt)},
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        for _ in range(100):
            if bus_sock.exists():
                break
            time.sleep(0.02)

        sock_path = rt / f"{name}.sock"
        env = {
            "PATH": "/usr/bin:/bin",
            "DISPLAY": disp,
            "DBUS_SESSION_BUS_ADDRESS": bus_addr,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(cfg),
            "XDG_DATA_HOME": str(data),
            "XDG_RUNTIME_DIR": str(rt),
            "QT_SCALE_FACTOR": "2",
            "QT_QPA_PLATFORM": "xcb",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
            "NFUA_AC_SERVER": str(sock_path),
            "NFUA_AC_CONFIG": str(cfg / "nfua" / "actioncenter" / "config.json"),
            "NFUA_AC_DATA": str(data / "nfua" / "actioncenter"),
            "NFUA_AC_STUB": str(stub),
            "NFUA_AC_NO_TRAY": "1",
            "NFUA_TASKBAR_GEOMETRY_FILE": str(rt / "tb.json"),
            "NFUA_AC_TEST": "1",
        }

        t0 = time.perf_counter()
        daemon = subprocess.Popen(
            ["prlimit", "--core=1:1", *cmd],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
        pid = daemon.pid
        ready = False
        for _ in range(250):
            if sock_path.exists():
                try:
                    st = json.loads(ask_sock(sock_path, "STATS", timeout=1.0))
                    if st.get("registered"):
                        ready = True
                        break
                except Exception:
                    pass
            time.sleep(0.02)
        cold_start_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        assert ready, f"{name} failed to register org.freedesktop.Notifications"

        time.sleep(0.2)
        idle_rss_mb, idle_pss_mb = read_mem_mb(pid)

        # Send 3 identical notifications (2 grouped NFUA System + 1 Clock critical with 3 actions)
        send_notif(env, "NFUA System", "Update ready", "All 15 shell services are running smoothly.", "[]", '{"urgency": <byte 1>}')
        send_notif(env, "NFUA System", "Backup completed", "Nightly encrypted archive verified (2.4 GB).", "[]", '{"urgency": <byte 1>}')
        send_notif(
            env, "Clock", "Timer finished", "Coffee timer (05:00) has ended.",
            "['stop', 'Stop', 'snooze', 'Snooze 5 min', 'restart', 'Restart']",
            '{"urgency": <byte 2>, "resident": <true>}',
        )
        time.sleep(0.35)
        toast_img, toast_geom = grab_biggest_window(disp, min_w=500, min_h=150)

        # Measure 5 wake-to-paint cycles
        wake_latencies = []
        for _ in range(5):
            ask_sock(sock_path, "HIDE")
            time.sleep(0.08)
            tw0 = time.perf_counter()
            ask_sock(sock_path, "SHOW")
            dt_ms = (time.perf_counter() - tw0) * 1000.0
            st = json.loads(ask_sock(sock_path, "STATS"))
            om = st.get("open_ms") or []
            wake_latencies.append(round(om[-1] if om else dt_ms, 2))
            time.sleep(0.06)

        time.sleep(0.35)
        peak_rss_mb, peak_pss_mb = read_mem_mb(pid)
        dark_img, dark_geom = grab_biggest_window(disp, min_w=700, min_h=1500)

        # Switch to Light mode live via theme.json
        (cfg / "nfua" / "shell" / "theme.json").write_text(json.dumps({"shell": "light", "accent": "#0078d7"}))
        time.sleep(0.55)
        light_img, light_geom = grab_biggest_window(disp, min_w=700, min_h=1500)

        # Hide panel & measure post-hide idle RSS (verifies SHM drop!)
        ask_sock(sock_path, "HIDE")
        time.sleep(0.25)
        post_hide_rss_mb, post_hide_pss_mb = read_mem_mb(pid)

        # Live X11 XTest interaction proof on Rust: toast Notify -> click 'Stop' -> ActionInvoked!
        xtest_action_verified = False
        if is_rust:
            mon = subprocess.Popen(
                ["gdbus", "monitor", "--session", "--dest", "org.freedesktop.Notifications",
                 "--object-path", "/org/freedesktop/Notifications"],
                env={"DBUS_SESSION_BUS_ADDRESS": bus_addr},
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            )
            time.sleep(0.15)
            send_notif(
                env, "Clock", "XTest Alarm", "Click Stop to verify D-Bus ActionInvoked.",
                "['stop', 'Stop', 'snooze', 'Snooze 5 min']",
                '{"urgency": <byte 2>, "resident": <true>}',
            )
            time.sleep(0.25)
            st_x = json.loads(ask_sock(sock_path, "STATS"))
            btn_rect = st_x["toast_btns"][0]["stop"]
            xtest_click(disp, btn_rect[0] + btn_rect[2] // 2, btn_rect[1] + btn_rect[3] // 2)
            time.sleep(0.2)
            mon.terminate()
            mon_out = mon.communicate(timeout=2.0)[0].decode(errors="replace")
            xtest_action_verified = ("ActionInvoked" in mon_out and "'stop'" in mon_out)

        ask_sock(sock_path, "QUIT")
        try:
            daemon.wait(timeout=2.0)
        except Exception:
            pass

        wake_sorted = sorted(wake_latencies)
        p50 = round(statistics.median(wake_sorted), 2)
        p95 = round(wake_sorted[min(len(wake_sorted) - 1, int(len(wake_sorted) * 0.95))], 2)

        return {
            "cold_start_ms": cold_start_ms,
            "idle_rss_mb": idle_rss_mb,
            "idle_pss_mb": idle_pss_mb,
            "post_hide_rss_mb": post_hide_rss_mb,
            "post_hide_pss_mb": post_hide_pss_mb,
            "peak_rss_mb": peak_rss_mb,
            "peak_pss_mb": peak_pss_mb,
            "wake_p50_ms": p50,
            "wake_p95_ms": p95,
            "wake_samples_ms": wake_latencies,
            "dark_geom": list(dark_geom),
            "light_geom": list(light_geom),
            "toast_geom": list(toast_geom),
            "xtest_action_verified": xtest_action_verified,
            "dark_img": dark_img,
            "light_img": light_img,
            "toast_img": toast_img,
        }
    finally:
        reap_proc(daemon)
        reap_proc(dbus_p)
        shutil.rmtree(root, ignore_errors=True)


def make_side_by_side(py_img: Image.Image, rs_img: Image.Image, title: str, out_path: Path) -> None:
    gap = 28
    banner_h = 56
    pad = 20
    w = pad * 2 + py_img.width + gap + rs_img.width
    h = banner_h + pad + max(py_img.height, rs_img.height) + pad
    canvas = Image.new("RGB", (w, h), (18, 18, 20))
    draw = ImageDraw.Draw(canvas)
    try:
        font = ImageFont.truetype("/usr/share/fonts/truetype/msttcorefonts/Arial_Bold.ttf", 24)
    except Exception:
        font = ImageFont.load_default()
    draw.text((pad, 14), f"Python Reference — {title}", fill=(220, 220, 220), font=font)
    draw.text((pad + py_img.width + gap, 14), f"Rust 1:1 — {title}", fill=(76, 194, 255), font=font)
    canvas.paste(py_img, (pad, banner_h))
    canvas.paste(rs_img, (pad + py_img.width + gap, banner_h))
    canvas.save(out_path)


def main() -> int:
    assert RUST_BIN.is_file(), f"Release binary missing: {RUST_BIN}"
    assert PY_ENTRY.is_file(), f"Python reference missing: {PY_ENTRY}"
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    disp, xvfb = pick_free_display()
    try:
        py_res = run_candidate("python", ["python3", str(PY_ENTRY), "--daemon"], disp, is_rust=False)
        rs_res = run_candidate("rust", [str(RUST_BIN), "--daemon"], disp, is_rust=True)

        make_side_by_side(py_res.pop("dark_img"), rs_res.pop("dark_img"), "Action Center Dark (200% HiDPI)", OUT_DIR / "compare_ac_dark.png")
        make_side_by_side(py_res.pop("light_img"), rs_res.pop("light_img"), "Action Center Light (200% HiDPI)", OUT_DIR / "compare_ac_light.png")
        make_side_by_side(py_res.pop("toast_img"), rs_res.pop("toast_img"), "Interactive Clock Toast (200% HiDPI)", OUT_DIR / "compare_ac_toast.png")

        summary = {
            "display": disp,
            "scale": "200% (3840x2160 @ 192 DPI)",
            "python": py_res,
            "rust": rs_res,
            "speedup": {
                "rss_ratio": round(py_res["post_hide_rss_mb"] / max(rs_res["post_hide_rss_mb"], 0.1), 2),
                "cold_start_ratio": round(py_res["cold_start_ms"] / max(rs_res["cold_start_ms"], 0.1), 2),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        assert rs_res["xtest_action_verified"], "Rust live XTest toast ActionInvoked verification failed!"
        return 0
    finally:
        reap_proc(xvfb)
        # Clean up any temporary py_ref_* files if present
        for old in ("py_ref_dark.png", "py_ref_light.png", "py_ref_toast.png", "py_ref_toasts_area.png"):
            p = OUT_DIR / old
            if p.exists():
                p.unlink()


if __name__ == "__main__":
    sys.exit(main())
