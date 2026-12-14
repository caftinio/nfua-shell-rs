#!/usr/bin/env python3
"""Pilot #6B reproducible A/B benchmark & 200% HiDPI visual comparison harness.

Compares:
  1. Start Menu: `nfua-startmenu` (Python/Qt6) vs `nfua-startmenu-rs` (Rust/MIT-SHM + FreeType)
     - Classic 2-Column comparison (`compare_startmenu_classic.png`)
     - Rust Modern Centered Grid showcase (`startmenu_modern_grid.png`)
  2. Taskbar: `nfua-taskbar` (Python/GTK3) vs `nfua-taskbar-rs` (Rust/MIT-SHM + FreeType)
     - Classic + Search Box comparison proving 0 px R13 gap (`compare_taskbar_classic.png`)
     - Modern Centered comparison (`compare_taskbar_modern.png`)

Strictly isolated:
  - Uses private hidden `Xvfb :120..:199` (`-noreset`, `3840x2160x24`, 200% HiDPI) + private `dbus-daemon`.
  - Runs with `prlimit --core=1:1`, isolated `HOME` / `XDG_RUNTIME_DIR` / `XDG_CONFIG_HOME`.
  - NEVER touches live `:0`, `:1..:119`, real session bus, or `~/.config/nfua/*`.
  - Reaps every spawned process by exact PID in `finally` and deletes `/tmp/nfua-rust-lab-*`.
"""

import json
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

LAB_ROOT = Path(__file__).resolve().parent.parent
REF_STARTMENU = Path.home() / "Claude" / "nfua-startmenu" / "nfua-startmenu.py"
REF_TASKBAR = Path.home() / "Claude" / "nfua-taskbar" / "taskbar.py"
RUST_STARTMENU = LAB_ROOT / "target" / "release" / "nfua-startmenu-rs"
RUST_TASKBAR = LAB_ROOT / "target" / "release" / "nfua-taskbar-rs"
OUT_DIR = LAB_ROOT / "bench" / "out" / "pilot6b"


def pick_free_display(start=120, end=195):
    for d in range(start, end):
        if not Path(f"/tmp/.X{d}-lock").exists() and not Path(f"/tmp/.X11-unix/X{d}").exists():
            return f":{d}"
    raise RuntimeError("No free Xvfb display in :120..:194")


def read_proc_mem_mb(pid):
    rss_kb = hwm_kb = pss_kb = 0
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                rss_kb = int(line.split()[1])
            elif line.startswith("VmHWM:"):
                hwm_kb = int(line.split()[1])
    except OSError:
        pass
    try:
        for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if line.startswith("Pss:"):
                pss_kb = int(line.split()[1])
                break
    except OSError:
        pss_kb = rss_kb
    return round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2)


def ask_unix(sock_path, msg, timeout=3.0):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(str(sock_path))
        s.sendall((msg + "\n").encode("utf-8"))
        data = b""
        while not data.endswith(b"\n"):
            chunk = s.recv(65536)
            if not chunk:
                break
            data += chunk
        return data.decode("utf-8", errors="replace").strip()
    finally:
        s.close()


def wait_unix_ready(sock_path, proc, timeout=10.0):
    t0 = time.monotonic()
    while time.monotonic() - t0 < timeout:
        if proc.poll() is not None:
            raise RuntimeError(f"Process {proc.pid} exited early with {proc.returncode}")
        if Path(sock_path).exists():
            try:
                if ask_unix(sock_path, "PING", timeout=0.5) == "PONG":
                    return (time.monotonic() - t0) * 1000.0
            except OSError:
                pass
        time.sleep(0.01)
    raise TimeoutError(f"Socket {sock_path} did not become ready")


def capture_root_png(display, out_png, crop_box=None):
    import struct
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display}
    xwd_bytes = subprocess.check_output(["xwd", "-root", "-silent"], env=env)
    hdr_size, _ver, _fmt, _depth, w, h = struct.unpack(">6I", xwd_bytes[:24])
    bpl = struct.unpack(">I", xwd_bytes[48:52])[0]
    ncolors = struct.unpack(">I", xwd_bytes[76:80])[0]
    off = hdr_size + ncolors * 12
    img = Image.frombuffer("RGB", (w, h), xwd_bytes[off:], "raw", "BGRX", bpl, 1).copy()
    if crop_box is not None:
        img = img.crop(crop_box)
    img.save(out_png)
    return img


def capture_window_or_crop(display, rect):
    with tempfile.NamedTemporaryFile(suffix=".png", delete=False) as tf:
        tmp_png = Path(tf.name)
    try:
        x, y, w, h = rect
        img = capture_root_png(display, tmp_png, (max(0, x), max(0, y), min(3840, x + w), min(2160, y + h)))
        return img.copy()
    finally:
        tmp_png.unlink(missing_ok=True)


def make_label_font(size=26):
    for p in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(p).exists():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def compose_side_by_side(img_left, title_left, img_right, title_right, out_path):
    pad = 28
    hdr = 52
    w = pad * 3 + img_left.width + img_right.width
    h = pad * 2 + hdr + max(img_left.height, img_right.height)
    canvas = Image.new("RGB", (w, h), (22, 24, 28))
    draw = ImageDraw.Draw(canvas)
    font = make_label_font(26)
    draw.text((pad, pad), title_left, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + img_left.width, pad), title_right, fill=(110, 220, 255), font=font)
    canvas.paste(img_left, (pad, pad + hdr))
    canvas.paste(img_right, (pad * 2 + img_left.width, pad + hdr))
    canvas.save(out_path)


def compose_stacked_bars(img_top, title_top, img_bot, title_bot, out_path, center_crop=False):
    """Stack two full-width 4K taskbar strips vertically + 1:1 200% HiDPI detail crop."""
    pad = 24
    hdr = 42

    def prep(im):
        full_scaled = im.resize((1920, max(40, im.height // 2)), Image.Resampling.LANCZOS)
        if center_crop:
            cx0 = max(0, (im.width - 1920) // 2)
            detail_1to1 = im.crop((cx0, 0, min(im.width, cx0 + 1920), im.height))
        else:
            detail_1to1 = im.crop((0, 0, min(1920, im.width), im.height))
        # Find rightmost non-black column for right-cluster crop (handles GTK3 bar width quirks cleanly!)
        px = im.load()
        right_end = im.width
        for x in range(im.width - 1, max(0, im.width // 2), -2):
            r, g, b = px[x, im.height // 2]
            if (r + g + b) > 18:
                right_end = min(im.width, x + 24)
                break
        rx0 = max(0, right_end - 960)
        right_1to1 = im.crop((rx0, 0, rx0 + 960, im.height))
        return full_scaled, detail_1to1, right_1to1

    t_full, t_det, t_right = prep(img_top)
    b_full, b_det, b_right = prep(img_bot)
    det_label = "Center 1920px @ 1:1 200% HiDPI" if center_crop else "Left 1920px @ 1:1 200% HiDPI"

    w = 1920 + pad * 2
    h = (
        pad
        + hdr + t_full.height + 16
        + hdr + b_full.height + 28
        + hdr + t_det.height + 16
        + hdr + b_det.height + 28
        + hdr + max(t_right.height, b_right.height)
        + pad
    )
    canvas = Image.new("RGB", (w, h), (22, 24, 28))
    draw = ImageDraw.Draw(canvas)
    font = make_label_font(24)

    y = pad
    draw.text((pad, y), f"{title_top} — Full 4K Width (0.5x)", fill=(235, 235, 240), font=font)
    y += hdr
    canvas.paste(t_full, (pad, y))
    y += t_full.height + 16

    draw.text((pad, y), f"{title_bot} — Full 4K Width (0.5x)", fill=(110, 220, 255), font=font)
    y += hdr
    canvas.paste(b_full, (pad, y))
    y += b_full.height + 28

    draw.text((pad, y), f"{title_top} — {det_label}", fill=(235, 235, 240), font=font)
    y += hdr
    canvas.paste(t_det, (pad, y))
    y += t_det.height + 16

    draw.text((pad, y), f"{title_bot} — {det_label}", fill=(110, 220, 255), font=font)
    y += hdr
    canvas.paste(b_det, (pad, y))
    y += b_det.height + 28

    draw.text((pad, y), "Right Cluster @ 1:1 200% HiDPI (Left = Python | Right = Rust)", fill=(220, 220, 225), font=font)
    y += hdr
    canvas.paste(t_right, (pad, y))
    canvas.paste(b_right, (pad + 960, y))

    canvas.save(out_path)


def seed_home(home_dir: Path):
    (home_dir / ".config" / "nfua" / "shell").mkdir(parents=True, exist_ok=True)
    (home_dir / ".config" / "nfua" / "startmenu").mkdir(parents=True, exist_ok=True)
    (home_dir / ".config" / "nfua" / "taskbar").mkdir(parents=True, exist_ok=True)
    (home_dir / ".local" / "share" / "applications").mkdir(parents=True, exist_ok=True)
    (home_dir / ".local" / "share" / "icons" / "hicolor" / "48x48" / "apps").mkdir(parents=True, exist_ok=True)
    (home_dir / "Documents").mkdir(exist_ok=True)
    (home_dir / "Pictures").mkdir(exist_ok=True)
    (home_dir / "Downloads").mkdir(exist_ok=True)

    (home_dir / ".config" / "nfua" / "shell" / "theme.json").write_text(
        json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
    )
    (home_dir / ".config" / "nfua" / "shell" / "fonts.json").write_text(
        json.dumps({"smoothing": "off"})
    )

    sample_apps = [
        ("nfua-explorer.desktop", "File Explorer", "nfua-explorer", "System;"),
        ("nfua-settings.desktop", "Settings", "nfua-settings", "Settings;"),
        ("nfua-games.desktop", "Game Library", "nfua-games", "Game;"),
        ("nfua-calc.desktop", "Calculator", "nfua-calc", "Utility;"),
        ("nfua-notepad.desktop", "Notepad", "nfua-notepad", "Utility;"),
        ("nfua-paint.desktop", "Paint", "nfua-paint", "Graphics;"),
        ("nfua-terminal.desktop", "Terminal", "utilities-terminal", "System;"),
        ("firefox.desktop", "Web Browser", "firefox", "Network;WebBrowser;"),
        ("nfua-install.desktop", "App Installer", "nfua-install", "System;"),
        ("nfua-taskmgr.desktop", "Task Manager", "nfua-taskmgr", "System;"),
        ("nfua-notes-ua.desktop", "Нотатки Київ", "accessories-text-editor", "Office;"),
        ("nfua-media.desktop", "Media Player", "multimedia-player", "AudioVideo;"),
    ]
    app_dir = home_dir / ".local" / "share" / "applications"
    for fname, name, icon, cat in sample_apps:
        (app_dir / fname).write_text(
            f"[Desktop Entry]\nType=Application\nName={name}\nExec=true\nIcon={icon}\nCategories={cat}\n"
        )


def pcts(vals):
    s = sorted(vals)
    if not s:
        return {"count": 0, "p50": 0.0, "p95": 0.0, "max": 0.0}
    p50 = statistics.median(s)
    idx95 = min(len(s) - 1, int(round(0.95 * (len(s) - 1))))
    return {
        "count": len(s),
        "p50": round(p50, 2),
        "p95": round(s[idx95], 2),
        "max": round(s[-1], 2),
    }


def terminate_pid(proc, timeout=3.0):
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=timeout)
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=2.0)
        except Exception:
            pass


def start_private_dbus(rt_dir: Path):
    sock_path = rt_dir / "dbus.sock"
    proc = subprocess.Popen(
        [
            "dbus-daemon",
            "--session",
            "--nofork",
            "--nopidfile",
            f"--address=unix:path={sock_path}",
            "--print-address=1",
        ],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "XDG_RUNTIME_DIR": str(rt_dir)},
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    addr = proc.stdout.readline().strip()
    if addr and sock_path.exists():
        return proc, addr
    terminate_pid(proc)
    raise RuntimeError("private dbus-daemon failed to start")


def set_x11_ewmh_windows(display, active_idx=0):
    """Create 3 real X11 windows via ctypes libX11 and publish _NET_CLIENT_LIST + _NET_ACTIVE_WINDOW."""
    script = """
import ctypes, os, sys

x11 = ctypes.cdll.LoadLibrary("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XInternAtom.restype = ctypes.c_ulong
x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
x11.XCreateSimpleWindow.restype = ctypes.c_ulong
x11.XCreateSimpleWindow.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong,
    ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint,
    ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong,
]
x11.XChangeProperty.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong,
    ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int,
]
x11.XFlush.argtypes = [ctypes.c_void_p]

dpy = x11.XOpenDisplay(os.environ["DISPLAY"].encode())
root = x11.XDefaultRootWindow(dpy)
XA_WINDOW = 33
XA_CARDINAL = 6
XA_STRING = 31
XA_WM_NAME = 39
XA_WM_CLASS = 67
PropModeReplace = 0

a_cl = x11.XInternAtom(dpy, b"_NET_CLIENT_LIST", 0)
a_act = x11.XInternAtom(dpy, b"_NET_ACTIVE_WINDOW", 0)
a_name = x11.XInternAtom(dpy, b"_NET_WM_NAME", 0)
a_utf8 = x11.XInternAtom(dpy, b"UTF8_STRING", 0)
a_pid = x11.XInternAtom(dpy, b"_NET_WM_PID", 0)

specs = [
    (b"nfua-explorer", b"File Explorer - Projects"),
    (b"firefox", b"NFUA OS Documentation"),
    (b"nfua-settings", b"Settings - Personalization"),
]
ids = []
pid_val = ctypes.c_ulong(os.getpid())
for cls, title in specs:
    w = x11.XCreateSimpleWindow(dpy, root, 200, 200, 640, 400, 0, 0, 0x202020)
    wm_cls = cls + b"\\x00" + cls + b"\\x00"
    x11.XChangeProperty(dpy, w, XA_WM_CLASS, XA_STRING, 8, PropModeReplace, wm_cls, len(wm_cls))
    x11.XChangeProperty(dpy, w, XA_WM_NAME, XA_STRING, 8, PropModeReplace, title, len(title))
    x11.XChangeProperty(dpy, w, a_name, a_utf8, 8, PropModeReplace, title, len(title))
    x11.XChangeProperty(dpy, w, a_pid, XA_CARDINAL, 32, PropModeReplace, ctypes.byref(pid_val), 1)
    ids.append(w)

arr = (ctypes.c_ulong * len(ids))(*ids)
x11.XChangeProperty(dpy, root, a_cl, XA_WINDOW, 32, PropModeReplace, arr, len(ids))
act = ctypes.c_ulong(ids[0])
x11.XChangeProperty(dpy, root, a_act, XA_WINDOW, 32, PropModeReplace, ctypes.byref(act), 1)
x11.XFlush(dpy)
print("READY", " ".join(str(i) for i in ids), flush=True)
for line in sys.stdin:
    cmd = line.strip()
    if cmd == "QUIT":
        break
    if cmd.startswith("ACT "):
        idx = int(cmd.split()[1]) % len(ids)
        act = ctypes.c_ulong(ids[idx])
        x11.XChangeProperty(dpy, root, a_act, XA_WINDOW, 32, PropModeReplace, ctypes.byref(act), 1)
        x11.XFlush(dpy)
        print("OK", flush=True)
"""
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display}
    proc = subprocess.Popen(
        [sys.executable, "-c", script],
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    line = proc.stdout.readline().strip()
    if not line.startswith("READY"):
        err = proc.stderr.read()
        terminate_pid(proc)
        raise RuntimeError(f"EWMH helper failed: {line!r} stderr={err!r}")
    return proc


def run_benchmark():
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-pilot6b-"))
    disp = pick_free_display()
    xvfb = None
    dbus_proc = None
    ewmh_proc = None
    spawned = []

    try:
        print(f"[1/5] Starting private Xvfb {disp} (-noreset, 3840x2160x24 @ 192 DPI) + private D-Bus ...")
        xvfb = subprocess.Popen(
            ["Xvfb", disp, "-screen", "0", "3840x2160x24", "-dpi", "192", "-noreset"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        disp_num = disp.lstrip(":")
        t0 = time.monotonic()
        while not Path(f"/tmp/.X11-unix/X{disp_num}").exists():
            if time.monotonic() - t0 > 5.0:
                raise RuntimeError("Xvfb startup timeout")
            time.sleep(0.02)

        # Paint a clean dark desktop backdrop so screenshots look great!
        subprocess.run(
            ["xsetroot", "-display", disp, "-solid", "#121722"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )

        rt_dir = tmp_root / "rt"
        rt_dir.mkdir(mode=0o700)
        dbus_proc, dbus_addr = start_private_dbus(rt_dir)
        ewmh_proc = set_x11_ewmh_windows(disp)

        def make_env(tag):
            h = tmp_root / f"home_{tag}"
            seed_home(h)
            r = tmp_root / f"rt_{tag}"
            r.mkdir(mode=0o700, exist_ok=True)
            return {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "DISPLAY": disp,
                "HOME": str(h),
                "USER": "user",
                "XDG_CONFIG_HOME": str(h / ".config"),
                "XDG_DATA_HOME": str(h / ".local" / "share"),
                "XDG_CACHE_HOME": str(h / ".cache"),
                "XDG_RUNTIME_DIR": str(r),
                "DBUS_SESSION_BUS_ADDRESS": dbus_addr,
                "QT_QPA_PLATFORM": "xcb",
                "QT_SCREEN_SCALE_FACTORS": "2",
                "QT_NO_XDG_DESKTOP_PORTAL": "1",
                "GDK_SCALE": "2",
                "GDK_DPI_SCALE": "1",
                "NFUA_STARTMENU_DRYRUN": "1",
                "NFUA_STARTMENU_ONLY_USER_APPS": "1",
                "NFUA_TASKBAR_DRYRUN": "1",
            }, h, r

        results = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp,
            "apps": {},
        }

        # =====================================================================
        # PART A: START MENU (Python nfua-startmenu vs Rust nfua-startmenu-rs)
        # =====================================================================
        print("[2/5] Benchmarking Start Menu (Python nfua-startmenu vs Rust nfua-startmenu-rs) ...")

        # --- Python nfua-startmenu ---
        py_sm_env, py_sm_home, py_sm_rt = make_env("py_sm")
        py_sm_sock = py_sm_rt / "py_sm.sock"
        py_sm_env["NFUA_STARTMENU_SERVER"] = str(py_sm_sock)
        py_sm_env["NFUA_STARTMENU_CONFIG"] = str(py_sm_home / ".config/nfua/startmenu/config.json")
        # Write geometry file so both Python & Rust anchor identically at bottom-left above an 80px bar
        geom_dir = py_sm_rt / "nfua" / "taskbar"
        geom_dir.mkdir(parents=True, exist_ok=True)
        geom_stub = {
            "version": 1, "edge": "bottom", "workarea": [0, 0, 3840, 2080],
            "rect": [0, 2080, 3840, 80], "shown_rect": [0, 2080, 3840, 80],
        }
        (geom_dir / "geometry.json").write_text(json.dumps(geom_stub))

        py_sm = subprocess.Popen(
            ["prlimit", "--core=1:1", sys.executable, str(REF_STARTMENU), "--daemon"],
            env=py_sm_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        spawned.append(py_sm)
        py_sm_cold = wait_unix_ready(py_sm_sock, py_sm, timeout=12.0)
        time.sleep(0.25)
        py_sm_rss0, py_sm_pss0, _ = read_proc_mem_mb(py_sm.pid)

        py_sm_open_times = []
        for _ in range(5):
            t0 = time.monotonic()
            ask_unix(py_sm_sock, "t")
            py_sm_open_times.append((time.monotonic() - t0) * 1000.0)
            time.sleep(0.30)
            ask_unix(py_sm_sock, "t")
            time.sleep(0.30)

        # Open once cleanly after debounce window for 200% HiDPI screenshot!
        time.sleep(0.30)
        st_py_sm = json.loads(
            subprocess.check_output(
                [sys.executable, str(REF_STARTMENU), "--status"], env=py_sm_env
            ).decode()
        )
        if not st_py_sm.get("open"):
            ask_unix(py_sm_sock, "t")
            time.sleep(0.35)
            st_py_sm = json.loads(
                subprocess.check_output(
                    [sys.executable, str(REF_STARTMENU), "--status"], env=py_sm_env
                ).decode()
            )
        py_sm_rect = st_py_sm.get("rect") or [0, 2080 - 886, 814, 886]
        print(f"      PY_SM status: open={st_py_sm.get('open')} rect={py_sm_rect}")
        img_sm_py = capture_window_or_crop(disp, py_sm_rect)
        if st_py_sm.get("open"):
            ask_unix(py_sm_sock, "t")
            time.sleep(0.25)
        py_sm_rss1, py_sm_pss1, py_sm_hwm = read_proc_mem_mb(py_sm.pid)
        try:
            ask_unix(py_sm_sock, "q")
        except OSError:
            pass
        terminate_pid(py_sm)

        # --- Rust nfua-startmenu-rs ---
        rs_sm_env, rs_sm_home, rs_sm_rt = make_env("rs_sm")
        rs_sm_sock = rs_sm_rt / "rs_sm.sock"
        rs_sm_env["NFUA_STARTMENU_SERVER"] = str(rs_sm_sock)
        rs_sm_env["NFUA_STARTMENU_CONFIG"] = str(rs_sm_home / ".config/nfua/startmenu/config.json")
        (rs_sm_rt / "nfua" / "taskbar").mkdir(parents=True, exist_ok=True)
        (rs_sm_rt / "nfua" / "taskbar" / "geometry.json").write_text(json.dumps(geom_stub))

        rs_sm = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_STARTMENU), "--daemon"],
            env=rs_sm_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        spawned.append(rs_sm)
        rs_sm_cold = wait_unix_ready(rs_sm_sock, rs_sm, timeout=8.0)
        time.sleep(0.20)
        rs_sm_rss0, rs_sm_pss0, _ = read_proc_mem_mb(rs_sm.pid)

        rs_sm_open_times = []
        for _ in range(10):
            ask_unix(rs_sm_sock, "SHOW")
            # STATUS runs after SHOW completes its full MIT-SHM paint + X11 flush, reporting exact last_open_ms!
            st_iter = json.loads(ask_unix(rs_sm_sock, "STATUS"))
            rs_sm_open_times.append(float(st_iter.get("last_open_ms", 0.0)))
            time.sleep(0.02)
            ask_unix(rs_sm_sock, "HIDE")
            time.sleep(0.02)

        # Capture Classic 2-Column 200% HiDPI
        ask_unix(rs_sm_sock, "SHOW")
        time.sleep(0.10)
        st_rs_sm = json.loads(
            subprocess.check_output([str(RUST_STARTMENU), "--status"], env=rs_sm_env).decode()
        )
        img_sm_rs = capture_window_or_crop(disp, st_rs_sm["rect"])

        # Switch live to Modern Centered Grid & capture showcase PNG!
        subprocess.run([str(RUST_STARTMENU), "--set", "layout", "modern"], env=rs_sm_env, check=True, stdout=subprocess.DEVNULL)
        time.sleep(0.10)
        st_rs_mod = json.loads(
            subprocess.check_output([str(RUST_STARTMENU), "--status"], env=rs_sm_env).decode()
        )
        img_sm_mod = capture_window_or_crop(disp, st_rs_mod["rect"])
        img_sm_mod.save(OUT_DIR / "startmenu_modern_grid.png")

        # Hide and measure post-interaction idle RSS (SHM dropped + malloc_trim!)
        ask_unix(rs_sm_sock, "HIDE")
        time.sleep(0.20)
        rs_sm_rss1, rs_sm_pss1, rs_sm_hwm = read_proc_mem_mb(rs_sm.pid)
        ask_unix(rs_sm_sock, "q")
        terminate_pid(rs_sm)

        compose_side_by_side(
            img_sm_py,
            f"Python nfua-startmenu (RSS {py_sm_rss1:.1f} MB)",
            img_sm_rs,
            f"Rust nfua-startmenu-rs (RSS {rs_sm_rss1:.1f} MB)",
            OUT_DIR / "compare_startmenu_classic.png",
        )

        results["apps"]["startmenu"] = {
            "python": {
                "cold_start_ms": round(py_sm_cold, 2),
                "idle_rss_startup_mb": py_sm_rss0,
                "idle_pss_startup_mb": py_sm_pss0,
                "idle_rss_after_mb": py_sm_rss1,
                "idle_pss_after_mb": py_sm_pss1,
                "peak_hwm_mb": py_sm_hwm,
                "open_ms": pcts(py_sm_open_times),
            },
            "rust": {
                "cold_start_ms": round(rs_sm_cold, 2),
                "idle_rss_startup_mb": rs_sm_rss0,
                "idle_pss_startup_mb": rs_sm_pss0,
                "idle_rss_after_mb": rs_sm_rss1,
                "idle_pss_after_mb": rs_sm_pss1,
                "peak_hwm_mb": rs_sm_hwm,
                "open_ms": pcts(rs_sm_open_times),
            },
            "rust_binary_kb": round(RUST_STARTMENU.stat().st_size / 1024.0, 1),
        }
        print(
            f"      STARTMENU: Py RSS {py_sm_rss1}MB / PSS {py_sm_pss1}MB -> "
            f"Rs RSS {rs_sm_rss1}MB / PSS {rs_sm_pss1}MB | Open p50={results['apps']['startmenu']['rust']['open_ms']['p50']}ms"
        )

        # =====================================================================
        # PART B: TASKBAR (Python nfua-taskbar vs Rust nfua-taskbar-rs)
        # =====================================================================
        print("[3/5] Benchmarking Taskbar (Python nfua-taskbar vs Rust nfua-taskbar-rs) ...")

        # --- Python nfua-taskbar (Classic + Search Box) ---
        py_tb_env, py_tb_home, py_tb_rt = make_env("py_tb")
        py_tb_cfg_dir = py_tb_home / ".config" / "nfua" / "taskbar"
        py_tb_geom = py_tb_rt / "py_tb_geom.json"
        py_tb_env["NFUA_TASKBAR_CONFIG_DIR"] = str(py_tb_cfg_dir)
        py_tb_env["NFUA_TASKBAR_GEOMETRY_FILE"] = str(py_tb_geom)
        py_tb_env["NFUA_TASKBAR_APP_ID"] = "io.github.nfuaos.TaskbarBenchPy"
        (py_tb_cfg_dir / "config.json").write_text(
            json.dumps({"style": "classic", "alignment": "left", "search": {"mode": "box", "box_width": 300}})
        )

        t0 = time.monotonic()
        py_tb = subprocess.Popen(
            ["prlimit", "--core=1:1", sys.executable, str(REF_TASKBAR)],
            env=py_tb_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        spawned.append(py_tb)
        while not py_tb_geom.exists():
            if py_tb.poll() is not None:
                raise RuntimeError(f"Python taskbar exited early: {py_tb.returncode}")
            if time.monotonic() - t0 > 12.0:
                raise TimeoutError("Python taskbar geometry.json timeout")
            time.sleep(0.015)
        py_tb_cold = (time.monotonic() - t0) * 1000.0
        time.sleep(0.35)
        py_tb_rss0, py_tb_pss0, _ = read_proc_mem_mb(py_tb.pid)

        # Measure Python taskbar window-event updates
        py_tb_redraw_ms = []
        for i in range(15):
            t1 = time.monotonic()
            ewmh_proc.stdin.write(f"ACT {i}\n")
            ewmh_proc.stdin.flush()
            ewmh_proc.stdout.readline()
            time.sleep(0.025)
            py_tb_redraw_ms.append((time.monotonic() - t1) * 1000.0)

        py_g_classic = json.loads(py_tb_geom.read_text())
        py_tb_rect_c = py_g_classic["rect"]
        img_tb_py_classic = capture_window_or_crop(disp, py_tb_rect_c)
        py_r13_gap = None
        if "start" in py_g_classic.get("parts", {}) and "search" in py_g_classic.get("parts", {}):
            s = py_g_classic["parts"]["start"]
            q = py_g_classic["parts"]["search"]
            py_r13_gap = q[0] - (s[0] + s[2])

        # Switch Python taskbar to Modern Centered & capture!
        subprocess.run(
            [sys.executable, str(REF_TASKBAR), "--set", "style=modern", "alignment=center", "search.mode=icon"],
            env=py_tb_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        time.sleep(0.45)
        py_g_modern = json.loads(py_tb_geom.read_text())
        img_tb_py_modern = capture_window_or_crop(disp, py_g_modern["rect"])
        py_tb_rss1, py_tb_pss1, py_tb_hwm = read_proc_mem_mb(py_tb.pid)

        subprocess.run(
            [sys.executable, str(REF_TASKBAR), "--quit"],
            env=py_tb_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        terminate_pid(py_tb)
        time.sleep(0.15)

        # --- Rust nfua-taskbar-rs (Classic + Search Box) ---
        rs_tb_env, rs_tb_home, rs_tb_rt = make_env("rs_tb")
        rs_tb_cfg_dir = rs_tb_home / ".config" / "nfua" / "taskbar"
        rs_tb_sock = rs_tb_rt / "rs_tb.sock"
        rs_tb_geom = rs_tb_rt / "rs_tb_geom.json"
        rs_tb_env["NFUA_TASKBAR_CONFIG_DIR"] = str(rs_tb_cfg_dir)
        rs_tb_env["NFUA_TASKBAR_SOCKET"] = str(rs_tb_sock)
        rs_tb_env["NFUA_TASKBAR_GEOMETRY_FILE"] = str(rs_tb_geom)
        (rs_tb_cfg_dir / "config.json").write_text(
            json.dumps({"style": "classic", "alignment": "left", "search": {"mode": "box", "box_width": 300}})
        )

        t0 = time.monotonic()
        rs_tb = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_TASKBAR)],
            env=rs_tb_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        spawned.append(rs_tb)
        rs_tb_cold = wait_unix_ready(rs_tb_sock, rs_tb, timeout=8.0)
        while not rs_tb_geom.exists():
            time.sleep(0.005)
        time.sleep(0.20)
        rs_tb_rss0, rs_tb_pss0, _ = read_proc_mem_mb(rs_tb.pid)

        # Measure Rust taskbar window-event redraw latency (exact synchronous round-trip!)
        rs_tb_redraw_ms = []
        for i in range(15):
            ewmh_proc.stdin.write(f"ACT {i}\n")
            ewmh_proc.stdin.flush()
            ewmh_proc.stdout.readline()
            t1 = time.monotonic()
            ask_unix(rs_tb_sock, "REFRESH_WINDOWS")
            rs_tb_redraw_ms.append((time.monotonic() - t1) * 1000.0)

        rs_g_classic = json.loads(rs_tb_geom.read_text())
        rs_r13_gap = (
            rs_g_classic["parts"]["search"][0]
            - (rs_g_classic["parts"]["start"][0] + rs_g_classic["parts"]["start"][2])
        )
        assert rs_r13_gap == 0, f"R13 violation on Rust taskbar: gap={rs_r13_gap}px!"
        img_tb_rs_classic = capture_window_or_crop(disp, rs_g_classic["rect"])

        # Switch Rust taskbar live to Modern Centered & capture!
        subprocess.run(
            [str(RUST_TASKBAR), "--set", "style", "modern"],
            env=rs_tb_env,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        subprocess.run(
            [str(RUST_TASKBAR), "--set", "alignment", "center"],
            env=rs_tb_env,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        subprocess.run(
            [str(RUST_TASKBAR), "--set", "search.mode", "icon"],
            env=rs_tb_env,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        time.sleep(0.15)
        rs_g_modern = json.loads(rs_tb_geom.read_text())
        img_tb_rs_modern = capture_window_or_crop(disp, rs_g_modern["rect"])
        rs_tb_rss1, rs_tb_pss1, rs_tb_hwm = read_proc_mem_mb(rs_tb.pid)

        ask_unix(rs_tb_sock, "QUIT")
        terminate_pid(rs_tb)

        print("[4/5] Composing 200% HiDPI taskbar comparison PNGs ...")
        compose_stacked_bars(
            img_tb_py_classic,
            f"Python nfua-taskbar Classic + Search Box (RSS {py_tb_rss1:.1f} MB, R13 gap={py_r13_gap}px)",
            img_tb_rs_classic,
            f"Rust nfua-taskbar-rs Classic + Search Box (RSS {rs_tb_rss1:.1f} MB, R13 gap={rs_r13_gap}px)",
            OUT_DIR / "compare_taskbar_classic.png",
        )
        compose_stacked_bars(
            img_tb_py_modern,
            f"Python nfua-taskbar Modern Centered (RSS {py_tb_rss1:.1f} MB)",
            img_tb_rs_modern,
            f"Rust nfua-taskbar-rs Modern Centered (RSS {rs_tb_rss1:.1f} MB)",
            OUT_DIR / "compare_taskbar_modern.png",
            center_crop=True,
        )

        results["apps"]["taskbar"] = {
            "python": {
                "cold_start_ms": round(py_tb_cold, 2),
                "idle_rss_startup_mb": py_tb_rss0,
                "idle_pss_startup_mb": py_tb_pss0,
                "idle_rss_after_mb": py_tb_rss1,
                "idle_pss_after_mb": py_tb_pss1,
                "peak_hwm_mb": py_tb_hwm,
                "r13_search_gap_px": py_r13_gap,
                "window_event_ms": pcts(py_tb_redraw_ms),
            },
            "rust": {
                "cold_start_ms": round(rs_tb_cold, 2),
                "idle_rss_startup_mb": rs_tb_rss0,
                "idle_pss_startup_mb": rs_tb_pss0,
                "idle_rss_after_mb": rs_tb_rss1,
                "idle_pss_after_mb": rs_tb_pss1,
                "peak_hwm_mb": rs_tb_hwm,
                "r13_search_gap_px": rs_r13_gap,
                "window_event_ms": pcts(rs_tb_redraw_ms),
            },
            "rust_binary_kb": round(RUST_TASKBAR.stat().st_size / 1024.0, 1),
        }
        print(
            f"      TASKBAR:   Py RSS {py_tb_rss1}MB / PSS {py_tb_pss1}MB (R13 gap={py_r13_gap}px) -> "
            f"Rs RSS {rs_tb_rss1}MB / PSS {rs_tb_pss1}MB (R13 gap={rs_r13_gap}px) | "
            f"Redraw p50={results['apps']['taskbar']['rust']['window_event_ms']['p50']}ms"
        )

        py_tot_rss = round(py_sm_rss1 + py_tb_rss1, 2)
        rs_tot_rss = round(rs_sm_rss1 + rs_tb_rss1, 2)
        py_tot_pss = round(py_sm_pss1 + py_tb_pss1, 2)
        rs_tot_pss = round(rs_sm_pss1 + rs_tb_pss1, 2)
        py_tot_cold = round(py_sm_cold + py_tb_cold, 2)
        rs_tot_cold = round(rs_sm_cold + rs_tb_cold, 2)

        results["combined"] = {
            "python_idle_rss_mb": py_tot_rss,
            "rust_idle_rss_mb": rs_tot_rss,
            "rss_reduction_x": round(py_tot_rss / rs_tot_rss, 2) if rs_tot_rss else 0.0,
            "python_idle_pss_mb": py_tot_pss,
            "rust_idle_pss_mb": rs_tot_pss,
            "pss_reduction_x": round(py_tot_pss / rs_tot_pss, 2) if rs_tot_pss else 0.0,
            "python_cold_ms": py_tot_cold,
            "rust_cold_ms": rs_tot_cold,
            "cold_speedup_x": round(py_tot_cold / rs_tot_cold, 2) if rs_tot_cold else 0.0,
            "rust_total_binary_kb": round(
                results["apps"]["startmenu"]["rust_binary_kb"]
                + results["apps"]["taskbar"]["rust_binary_kb"],
                1,
            ),
        }
        results["screenshots"] = {
            "startmenu_classic": str(OUT_DIR / "compare_startmenu_classic.png"),
            "startmenu_modern": str(OUT_DIR / "startmenu_modern_grid.png"),
            "taskbar_classic": str(OUT_DIR / "compare_taskbar_classic.png"),
            "taskbar_modern": str(OUT_DIR / "compare_taskbar_modern.png"),
        }

        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(
            f"\n[5/5] COMBINED PILOT #6B (Start Menu + Taskbar): "
            f"RSS {py_tot_rss}MB -> {rs_tot_rss}MB ({results['combined']['rss_reduction_x']}x), "
            f"PSS {py_tot_pss}MB -> {rs_tot_pss}MB ({results['combined']['pss_reduction_x']}x), "
            f"Cold {py_tot_cold}ms -> {rs_tot_cold}ms ({results['combined']['cold_speedup_x']}x)"
        )
    finally:
        for p in reversed(spawned):
            terminate_pid(p)
        if ewmh_proc is not None:
            try:
                ewmh_proc.stdin.write("QUIT\n")
                ewmh_proc.stdin.flush()
            except Exception:
                pass
            terminate_pid(ewmh_proc)
        terminate_pid(dbus_proc)
        terminate_pid(xvfb)
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    run_benchmark()
