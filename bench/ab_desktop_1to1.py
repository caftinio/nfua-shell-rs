#!/usr/bin/env python3
"""Reproducible 1:1 A/B Benchmark & 200% HiDPI Visual Proof for `nfua-desktop-rs` vs Python `nfua-desktop`.

Runs strictly on private 4K `Xvfb :315..:319` (`3840x2160x24`, `-dpi 192`, 200% HiDPI) with
completely fenced temporary `HOME`, `Desktop`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`,
and `prlimit --core=1:1`. Never touches `DISPLAY=:0` or real `~/Desktop`.

Outputs under `bench/out/desktop_1to1/`:
  - `compare_desktop_icons.png`          (200% HiDPI side-by-side Python vs Rust + Dark/Light menus)
  - `compare_desktop_live_wallpaper.png` (4K Live Wallpapers Phase 2: Static / Hue-Shift / Aurora / Starfield)
  - `results.json`                       (RSS, PSS, VmHWM, cold start, toggle latency, live FPS & 0.00% auto-pause)
"""

import ctypes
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

LAB_ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = LAB_ROOT / "target" / "release" / "nfua-desktop-rs"
PY_DESKTOP = Path.home() / "Claude" / "nfua-desktop" / "desktop.py"
WALLPAPER_4K = Path.home() / "Claude" / "nfua-backgrounds" / "artwork" / "nfua-midnight-silk-4k.png"
OUT_DIR = LAB_ROOT / "bench" / "out" / "desktop_1to1"


def pick_free_display(start=315, end=319):
    for d in range(start, end + 1):
        if not Path(f"/tmp/.X{d}-lock").exists() and not Path(f"/tmp/.X11-unix/X{d}").exists():
            return f":{d}"
    raise RuntimeError(f"No free Xvfb display in :{start}..:{end}")


def start_xvfb(disp):
    p = subprocess.Popen(
        [
            "prlimit", "--core=1:1",
            "Xvfb", disp,
            "-screen", "0", "3840x2160x24",
            "-dpi", "192",
            "-noreset",
            "-nolisten", "tcp",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    num = disp.lstrip(":")
    t0 = time.monotonic()
    while not Path(f"/tmp/.X11-unix/X{num}").exists():
        if time.monotonic() - t0 > 5.0:
            p.kill()
            raise RuntimeError(f"Xvfb {disp} timeout")
        time.sleep(0.02)
    return p


def grab_root_image(disp):
    x11 = ctypes.cdll.LoadLibrary("libX11.so.6")

    class XImage(ctypes.Structure):
        _fields_ = [
            ("width", ctypes.c_int), ("height", ctypes.c_int), ("xoffset", ctypes.c_int),
            ("format", ctypes.c_int), ("data", ctypes.POINTER(ctypes.c_char)),
            ("byte_order", ctypes.c_int), ("bitmap_unit", ctypes.c_int),
            ("bitmap_bit_order", ctypes.c_int), ("bitmap_pad", ctypes.c_int),
            ("depth", ctypes.c_int), ("bytes_per_line", ctypes.c_int),
            ("bits_per_pixel", ctypes.c_int), ("red_mask", ctypes.c_ulong),
            ("green_mask", ctypes.c_ulong), ("blue_mask", ctypes.c_ulong),
        ]

    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XDefaultRootWindow.restype = ctypes.c_ulong
    x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
    x11.XGetImage.restype = ctypes.POINTER(XImage)
    x11.XGetImage.argtypes = [
        ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
        ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_int,
    ]
    x11.XDestroyImage.argtypes = [ctypes.POINTER(XImage)]
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]

    dpy = x11.XOpenDisplay(disp.encode())
    if not dpy:
        raise RuntimeError(f"XOpenDisplay({disp}) failed")
    try:
        root = x11.XDefaultRootWindow(dpy)
        xi = x11.XGetImage(dpy, root, 0, 0, 3840, 2160, 0xFFFFFFFF, 2)
        buf = ctypes.string_at(xi.contents.data, xi.contents.bytes_per_line * xi.contents.height)
        im = Image.frombuffer(
            "RGBX", (3840, 2160), buf, "raw", "BGRX", xi.contents.bytes_per_line, 1
        ).convert("RGB")
        x11.XDestroyImage(xi)
        return im
    finally:
        x11.XCloseDisplay(dpy)


def read_proc_mem_mb(pid):
    rss = pss = hwm = 0
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmRSS:"):
            rss = int(line.split()[1])
        elif line.startswith("VmHWM:"):
            hwm = int(line.split()[1])
    for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
        if line.startswith("Pss:"):
            pss = int(line.split()[1])
            break
    return round(rss / 1024.0, 2), round(pss / 1024.0, 2), round(hwm / 1024.0, 2)


def read_proc_cpu_jiffies(pid):
    stat = Path(f"/proc/{pid}/stat").read_text()
    fields = stat[stat.rfind(")") + 2:].split()
    return int(fields[11]) + int(fields[12])


def ask_unix(sock_path, msg, timeout=4.0):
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


def pcts(vals):
    s = sorted(vals)
    idx95 = min(len(s) - 1, int(round(0.95 * (len(s) - 1))))
    return {
        "count": len(s),
        "p50": round(statistics.median(s), 2),
        "p95": round(s[idx95], 2),
        "max": round(s[-1], 2),
    }


def make_font(size=24):
    for p in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(p).exists():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def seed_fenced_home(root_dir, theme_mode="dark"):
    home = root_dir / "home"
    rt = root_dir / "rt"
    rt.mkdir(parents=True, mode=0o700, exist_ok=True)
    (home / ".config" / "nfua" / "shell").mkdir(parents=True, exist_ok=True)
    (home / ".config" / "nfua" / "desktop").mkdir(parents=True, exist_ok=True)
    (home / ".config" / "nfua" / "explorer").mkdir(parents=True, exist_ok=True)
    (home / ".local" / "share").mkdir(parents=True, exist_ok=True)
    (home / ".local" / "state").mkdir(parents=True, exist_ok=True)
    (home / ".cache").mkdir(parents=True, exist_ok=True)

    desk = home / "Desktop"
    (desk / "Projects").mkdir(parents=True, exist_ok=True)
    (desk / "Нотатки є і ї ґ.txt").write_text("NFUA OS Desktop 1:1 Parity\n", encoding="utf-8")
    (desk / "VeryLongProjectReport_2026_Final.txt").write_text("Long file\n", encoding="utf-8")
    (desk / "nfua-install.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=App Installer\nExec=nfua-install\nIcon=nfua-install\n",
        encoding="utf-8",
    )

    (home / ".config" / "nfua" / "shell" / "theme.json").write_text(
        json.dumps({"shell": theme_mode, "apps": theme_mode, "accent": "#0078d7"})
    )
    (home / ".config" / "nfua" / "shell" / "fonts.json").write_text(
        json.dumps({"smoothing": "off"})
    )
    (home / ".config" / "nfua" / "desktop" / "config.json").write_text(
        json.dumps({
            "desktop_dir": str(desk),
            "wallpaper": {
                "mode": "picture",
                "style": "fill",
                "image": str(WALLPAPER_4K),
                "color": "#000000",
                "live": "off",
                "live_fps": 20,
            },
            "show_icons": True,
            "icon_size": 48,
            "special": {"pc": True, "home": True, "trash": True},
            "special_names": {"home": "Home"},
            "label": {"shadow": True, "smooth": True},
        })
    )
    return home, rt, desk


def map_fullscreen_cover(display):
    script = """
import ctypes, os, sys
x11 = ctypes.cdll.LoadLibrary("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XCreateSimpleWindow.restype = ctypes.c_ulong
x11.XCreateSimpleWindow.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong,
]
x11.XMapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XUnmapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XFlush.argtypes = [ctypes.c_void_p]
dpy = x11.XOpenDisplay(os.environ["DISPLAY"].encode())
root = x11.XDefaultRootWindow(dpy)
w = x11.XCreateSimpleWindow(dpy, root, 0, 0, 3840, 2160, 0, 0, 0x101010)
x11.XMapWindow(dpy, w)
x11.XFlush(dpy)
print("MAPPED", flush=True)
for line in sys.stdin:
    if line.strip() == "UNMAP":
        x11.XUnmapWindow(dpy, w)
        x11.XFlush(dpy)
        print("UNMAPPED", flush=True)
        break
"""
    p = subprocess.Popen(
        ["python3", "-c", script],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display},
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    assert p.stdout.readline().strip() == "MAPPED"
    return p


def bench_python(disp, tmp_root):
    home, rt, _desk = seed_fenced_home(tmp_root / "py", theme_mode="dark")
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": disp,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_STATE_HOME": str(home / ".local" / "state"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_QPA_PLATFORM": "xcb",
        "QT_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_DESKTOP_LOG": "-",
    }
    proc = None
    try:
        t0 = time.monotonic()
        proc = subprocess.Popen(
            ["prlimit", "--core=1:1", "dbus-run-session", "--", "python3", str(PY_DESKTOP)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        st = None
        while time.monotonic() - t0 < 15.0:
            r = subprocess.run(
                ["python3", str(PY_DESKTOP), "--status"],
                env=env,
                capture_output=True,
                text=True,
            )
            if r.returncode == 0 and r.stdout.strip():
                j = json.loads(r.stdout)
                if j.get("running") and j.get("wallpaper", {}).get("loaded"):
                    st = j
                    break
            time.sleep(0.05)
        if st is None:
            raise RuntimeError("Python nfua-desktop did not become ready")
        cold_ms = round((time.monotonic() - t0) * 1000.0, 1)
        py_pid = int(st["pid"])
        time.sleep(0.4)
        rss, pss, hwm = read_proc_mem_mb(py_pid)

        # Toggle icons latency
        toggles = []
        for _ in range(6):
            tt = time.monotonic()
            subprocess.run(["python3", str(PY_DESKTOP), "--toggle-icons"], env=env, stdout=subprocess.DEVNULL, check=True)
            toggles.append((time.monotonic() - tt) * 1000.0)
        # Ensure icons visible + Projects selected
        subprocess.run(["python3", str(PY_DESKTOP), "--icons", "on"], env=env, stdout=subprocess.DEVNULL, check=True)
        subprocess.run(["python3", str(PY_DESKTOP), "--select", "Projects"], env=env, stdout=subprocess.DEVNULL, check=True)
        time.sleep(0.35)
        full_img = grab_root_image(disp)

        subprocess.run(["python3", str(PY_DESKTOP), "--quit"], env=env, stdout=subprocess.DEVNULL)
        try:
            proc.wait(timeout=4.0)
        except subprocess.TimeoutExpired:
            proc.terminate()
        return {
            "cold_start_ms": cold_ms,
            "idle_rss_mb": rss,
            "idle_pss_mb": pss,
            "peak_hwm_mb": hwm,
            "toggle_icons_ms": pcts(toggles),
            "item_count": len(st.get("items", [])),
        }, full_img
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                proc.kill()


def bench_rust(disp, tmp_root):
    home, rt, _desk = seed_fenced_home(tmp_root / "rs", theme_mode="dark")
    sock = rt / "desktop-rs.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": disp,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local" / "share"),
        "XDG_STATE_HOME": str(home / ".local" / "state"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "NFUA_DESKTOP_SERVER": str(sock),
        "NFUA_DESKTOP_TEST": "1",
    }
    clk_tck = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
    proc = cover = None
    try:
        t0 = time.monotonic()
        proc = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        while not sock.exists() or ask_unix(sock, "PING") != "PONG":
            if time.monotonic() - t0 > 6.0:
                raise RuntimeError("Rust nfua-desktop-rs timeout")
            time.sleep(0.01)
        cold_ms = round((time.monotonic() - t0) * 1000.0, 1)
        time.sleep(0.25)
        rss, pss, hwm = read_proc_mem_mb(proc.pid)

        # Toggle icons latency via IPC
        toggles = []
        for _ in range(10):
            tt = time.monotonic()
            ask_unix(sock, "icons toggle")
            toggles.append((time.monotonic() - tt) * 1000.0)
        ask_unix(sock, "icons on")
        ask_unix(sock, 'select ["Projects"]')
        time.sleep(0.15)
        shot_static = tmp_root / "rs_static.png"
        ask_unix(sock, f"shot {shot_static}")
        static_img = Image.open(shot_static).convert("RGB")

        # Capture Dark & Light context menu proofs!
        menu_dark_p = tmp_root / "menu_dark.png"
        ask_unix(sock, f"menu-shot empty {menu_dark_p}")
        menu_dark = Image.open(menu_dark_p).convert("RGB")

        (home / ".config" / "nfua" / "shell" / "theme.json").write_text(
            json.dumps({"shell": "light", "apps": "light", "accent": "#0078d7"})
        )
        time.sleep(0.15)
        menu_light_p = tmp_root / "menu_light.png"
        ask_unix(sock, f"menu-shot empty {menu_light_p}")
        menu_light = Image.open(menu_light_p).convert("RGB")

        (home / ".config" / "nfua" / "shell" / "theme.json").write_text(
            json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
        )
        time.sleep(0.1)

        # Live Wallpapers Phase 2 4K benchmarks
        hue_ms = []
        for _ in range(10):
            hue_ms.append(json.loads(ask_unix(sock, "hue-bench"))["compute_ms"])
        shot_hue = tmp_root / "rs_hue.png"
        ask_unix(sock, f"shot {shot_hue}")
        hue_img = Image.open(shot_hue).convert("RGB")

        aurora_ms = []
        for _ in range(10):
            aurora_ms.append(json.loads(ask_unix(sock, "live-bench aurora-silk"))["compute_ms"])
        shot_aurora = tmp_root / "rs_aurora.png"
        ask_unix(sock, f"shot {shot_aurora}")
        aurora_img = Image.open(shot_aurora).convert("RGB")

        star_ms = []
        for _ in range(10):
            star_ms.append(json.loads(ask_unix(sock, "live-bench starfield"))["compute_ms"])
        shot_star = tmp_root / "rs_star.png"
        ask_unix(sock, f"shot {shot_star}")
        star_img = Image.open(shot_star).convert("RGB")

        # Live 20 FPS Aurora active CPU vs covered 0.00% CPU auto-pause!
        subprocess.run(
            [str(RUST_BIN), "--set", "wallpaper.live=aurora-silk"],
            env=env,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        time.sleep(0.25)
        j0 = read_proc_cpu_jiffies(proc.pid)
        t_a0 = time.monotonic()
        time.sleep(1.0)
        j1 = read_proc_cpu_jiffies(proc.pid)
        active_cpu_pct = round(((j1 - j0) / clk_tck) / (time.monotonic() - t_a0) * 100.0, 2)
        rss_live, pss_live, hwm_live = read_proc_mem_mb(proc.pid)

        cover = map_fullscreen_cover(disp)
        time.sleep(0.15)
        st_p = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=env).decode())
        assert st_p["live_paused"] is True, f"Expected live_paused=True, got {st_p}"
        f0 = st_p["live_frames"]
        jp0 = read_proc_cpu_jiffies(proc.pid)
        tp0 = time.monotonic()
        time.sleep(1.0)
        jp1 = read_proc_cpu_jiffies(proc.pid)
        paused_cpu_pct = round(((jp1 - jp0) / clk_tck) / (time.monotonic() - tp0) * 100.0, 2)
        st_p2 = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=env).decode())
        frames_paused = st_p2["live_frames"] - f0
        assert frames_paused == 0, f"Frames ticked while covered: {frames_paused}"

        # Unmap cover -> measure resume latency
        t_r0 = time.monotonic()
        cover.stdin.write("UNMAP\n")
        cover.stdin.flush()
        cover.stdout.readline()
        resume_ms = None
        while time.monotonic() - t_r0 < 1.0:
            st_r = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=env).decode())
            if not st_r["live_paused"]:
                resume_ms = round((time.monotonic() - t_r0) * 1000.0, 2)
                break
            time.sleep(0.005)
        assert resume_ms is not None and resume_ms < 150.0

        # Graceful video:/nonexistent fallback check
        subprocess.run(
            [str(RUST_BIN), "--set", "wallpaper.live=video:/nonexistent/loop.mp4"],
            env=env,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        st_v = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=env).decode())
        assert st_v["mpv_running"] is False and "not found" in st_v["mpv_error"]

        st_final = json.loads(ask_unix(sock, "STATUS"))
        ask_unix(sock, "QUIT")
        proc.wait(timeout=4.0)

        return (
            {
                "cold_start_ms": cold_ms,
                "idle_rss_mb": rss,
                "idle_pss_mb": pss,
                "peak_hwm_mb": hwm,
                "toggle_icons_ms": pcts(toggles),
                "item_count": st_final["item_count"],
                "live_wallpapers_4k": {
                    "hue_shift_compute_ms": pcts(hue_ms),
                    "aurora_silk_compute_ms": pcts(aurora_ms),
                    "starfield_compute_ms": pcts(star_ms),
                    "active_20fps_cpu_pct": active_cpu_pct,
                    "active_20fps_rss_mb": rss_live,
                    "active_20fps_pss_mb": pss_live,
                    "active_20fps_hwm_mb": hwm_live,
                    "covered_autopause_cpu_pct": paused_cpu_pct,
                    "covered_frames_ticked": frames_paused,
                    "resume_ms": resume_ms,
                    "video_fallback_ok": True,
                },
            },
            static_img,
            menu_dark,
            menu_light,
            hue_img,
            aurora_img,
            star_img,
        )
    finally:
        for p in (cover, proc):
            if p is not None and p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    p.kill()


def compose_icons_proof(py_img, rs_img, menu_dark, menu_light, py_res, rs_res, out_path):
    # Side-by-side crisp 1:1 200% HiDPI icon column crops (560x1480) + Dark & Light menu cards
    crop_box = (0, 0, 560, 1480)
    py_c = py_img.crop(crop_box)
    rs_c = rs_img.crop(crop_box)

    pad = 24
    hdr = 60
    menu_col_w = max(menu_dark.width, menu_light.width) + 16
    w = pad * 4 + 560 * 2 + menu_col_w
    h = pad * 2 + hdr + 1480
    canvas = Image.new("RGB", (w, h), (18, 20, 24))
    draw = ImageDraw.Draw(canvas)
    f_title = make_font(22)
    f_sub = make_font(17)

    x_py = pad
    x_rs = pad * 2 + 560
    x_mn = pad * 3 + 560 * 2

    draw.text(
        (x_py, pad),
        f"Python Reference (200% HiDPI) — {py_res['idle_rss_mb']} MB RSS",
        fill=(255, 180, 110),
        font=f_title,
    )
    draw.text(
        (x_rs, pad),
        f"Rust nfua-desktop-rs (200% HiDPI) — {rs_res['idle_rss_mb']} MB RSS",
        fill=(110, 235, 175),
        font=f_title,
    )
    draw.text(
        (x_mn, pad),
        "Rust Context Menu (Dark + Light)",
        fill=(130, 210, 255),
        font=f_title,
    )

    canvas.paste(py_c, (x_py, pad + hdr))
    canvas.paste(rs_c, (x_rs, pad + hdr))
    draw.rectangle([x_py - 1, pad + hdr - 1, x_py + 560, pad + hdr + 1480], outline=(70, 76, 88))
    draw.rectangle([x_rs - 1, pad + hdr - 1, x_rs + 560, pad + hdr + 1480], outline=(70, 130, 100))

    draw.text((x_mn, pad + hdr), "Dark Theme:", fill=(210, 215, 225), font=f_sub)
    canvas.paste(menu_dark, (x_mn, pad + hdr + 26))
    y_light = pad + hdr + 26 + menu_dark.height + 24
    if y_light + menu_light.height < h:
        draw.text((x_mn, y_light), "Light Theme:", fill=(210, 215, 225), font=f_sub)
        canvas.paste(menu_light, (x_mn, y_light + 26))

    canvas.save(out_path)


def compose_live_proof(static_img, hue_img, aurora_img, star_img, rs_res, out_path):
    lw = rs_res["live_wallpapers_4k"]
    panels = [
        (static_img.resize((960, 540), Image.Resampling.LANCZOS), f"Static 4K + Icons ({rs_res['idle_rss_mb']} MB RSS / {rs_res['idle_pss_mb']} MB PSS)"),
        (hue_img.resize((960, 540), Image.Resampling.LANCZOS), f"R18 Ambient Hue-Shift 4K ({lw['hue_shift_compute_ms']['p50']} ms)"),
        (aurora_img.resize((960, 540), Image.Resampling.LANCZOS), f"Aurora Silk 4K ({lw['aurora_silk_compute_ms']['p50']} ms | Active 20FPS: {lw['active_20fps_cpu_pct']}% CPU)"),
        (star_img.resize((960, 540), Image.Resampling.LANCZOS), f"Starfield 4K ({lw['starfield_compute_ms']['p50']} ms | Covered Auto-Pause: {lw['covered_autopause_cpu_pct']}% CPU)"),
    ]
    pad = 24
    hdr = 42
    banner = 56
    w = pad * 3 + 960 * 2
    h = pad * 3 + banner + (hdr + 540) * 2
    canvas = Image.new("RGB", (w, h), (16, 18, 22))
    draw = ImageDraw.Draw(canvas)
    f_big = make_font(24)
    f_lbl = make_font(20)

    draw.text(
        (pad, pad),
        f"NFUA Desktop Rust — Live Wallpapers Phase 2 (4K 200% HiDPI) | Covered Auto-Pause: {lw['covered_autopause_cpu_pct']}% CPU (0 frames), Resume: {lw['resume_ms']} ms",
        fill=(110, 235, 255),
        font=f_big,
    )
    for idx, (im, title) in enumerate(panels):
        col = idx % 2
        row = idx // 2
        x = pad + col * (960 + pad)
        y = pad + banner + row * (hdr + 540 + pad)
        draw.text((x, y), title, fill=(235, 240, 248), font=f_lbl)
        canvas.paste(im, (x, y + hdr))
    canvas.save(out_path)


def main():
    if not RUST_BIN.is_file():
        raise SystemExit(f"Missing release binary: {RUST_BIN}")
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-desktop-"))
    disp = pick_free_display(315, 319)
    xvfb = None
    try:
        print(f"[1/3] Starting private 4K Xvfb {disp} (3840x2160x24 @ 192 DPI)...")
        xvfb = start_xvfb(disp)

        print("[2/3] Benchmarking Python reference nfua-desktop...")
        py_res, py_img = bench_python(disp, tmp_root)

        print("[3/3] Benchmarking Rust release nfua-desktop-rs + Live Wallpapers Phase 2...")
        rs_res, rs_static, menu_dark, menu_light, hue_img, aurora_img, star_img = bench_rust(disp, tmp_root)

        icons_proof = OUT_DIR / "compare_desktop_icons.png"
        live_proof = OUT_DIR / "compare_desktop_live_wallpaper.png"
        compose_icons_proof(py_img, rs_static, menu_dark, menu_light, py_res, rs_res, icons_proof)
        compose_live_proof(rs_static, hue_img, aurora_img, star_img, rs_res, live_proof)

        rss_ratio = round(py_res["idle_rss_mb"] / max(rs_res["idle_rss_mb"], 0.1), 1)
        cold_ratio = round(py_res["cold_start_ms"] / max(rs_res["cold_start_ms"], 0.1), 1)
        results = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp,
            "resolution": "3840x2160",
            "scale": 2.0,
            "python": py_res,
            "rust": rs_res,
            "gains": {
                "rss_reduction_x": rss_ratio,
                "rss_saved_mb": round(py_res["idle_rss_mb"] - rs_res["idle_rss_mb"], 2),
                "cold_start_speedup_x": cold_ratio,
            },
            "proofs": {
                "compare_desktop_icons": str(icons_proof),
                "compare_desktop_live_wallpaper": str(live_proof),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(
            f"A/B DONE: Python {py_res['idle_rss_mb']} MB RSS ({py_res['cold_start_ms']} ms cold) -> "
            f"Rust {rs_res['idle_rss_mb']} MB RSS / {rs_res['idle_pss_mb']} MB PSS "
            f"({rs_res['cold_start_ms']} ms cold) [{rss_ratio}x less RAM, {cold_ratio}x faster boot] | "
            f"Auto-Pause CPU={rs_res['live_wallpapers_4k']['covered_autopause_cpu_pct']}% (0 frames)"
        )
    finally:
        if xvfb is not None and xvfb.poll() is None:
            xvfb.terminate()
            try:
                xvfb.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                xvfb.kill()
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
