#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + latency benchmark for `nfua-network-agent-rs`
vs Python references (`nfua-taskbar/net.py` NetFlyout + `nfua-network` --agent PasswordDialog)
at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :350..:354 + private dbus-daemon + temp HOME
with `prlimit --core=1:1`. Never touches :0, live NetworkManager, or live user configs.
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
RUST_BIN = ROOT / "target/release/nfua-network-agent-rs"
PY_NET_DIR = Path.home() / "Claude" / "nfua-network"
PY_BAR_DIR = Path.home() / "Claude" / "nfua-taskbar"
OUT_DIR = ROOT / "bench/out/network_1to1"


def pick_free_display() -> tuple[str, subprocess.Popen]:
    for d in range(350, 355):
        if Path(f"/tmp/.X{d}-lock").exists() or Path(f"/tmp/.X11-unix/X{d}").exists():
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
                "-dpi",
                "192",
                "-nolisten",
                "tcp",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        dl = time.monotonic() + 4.0
        while time.monotonic() < dl:
            if Path(f"/tmp/.X11-unix/X{d}").exists():
                return f":{d}", p
            if p.poll() is not None:
                break
            time.sleep(0.02)
        p.kill()
        p.wait()
    raise RuntimeError("No free Xvfb display in :350..:354")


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
                proc.wait(timeout=1.5)
            except Exception:
                pass


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    rss_kb = pss_kb = hwm_kb = 0.0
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
        round(hwm_kb / 1024.0, 2),
    )


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    try:
        s.connect(str(sock_path))
        s.sendall((cmd.rstrip("\n") + "\n").encode())
        chunks = []
        while True:
            b = s.recv(65536)
            if not b:
                break
            chunks.append(b)
            if b"\n" in b:
                break
        return b"".join(chunks).decode("utf-8", errors="replace").strip()
    finally:
        s.close()


def wait_sock(sock_path: Path, proc: subprocess.Popen, timeout: float = 6.0) -> float:
    t0 = time.perf_counter()
    while time.perf_counter() - t0 < timeout:
        if proc.poll() is not None:
            raise RuntimeError(f"Process exited early with rc={proc.returncode}")
        if sock_path.exists():
            try:
                if ask_sock(sock_path, "PING", 0.5) == "PONG":
                    return round((time.perf_counter() - t0) * 1000.0, 2)
            except OSError:
                pass
        time.sleep(0.008)
    raise TimeoutError(f"Socket timeout: {sock_path}")


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((len(s) - 1) * p))))
    return round(s[idx], 2)


def make_env(disp: str, base: Path, bus_addr: str, theme: str = "dark") -> dict[str, str]:
    home = base / "home"
    cfg = home / ".config"
    rt = base / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    os.chmod(rt, 0o700)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": disp,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "DBUS_SESSION_BUS_ADDRESS": bus_addr,
        "QT_SCREEN_SCALE_FACTORS": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "GDK_SCALE": "2",
        "GDK_DPI_SCALE": "1",
    }


def capture_python_agent_shots(disp: str, tmp: Path, bus_addr: str, raw_dir: Path) -> dict:
    """Capture 200% HiDPI Python PasswordDialog (Dark + Light) and measure live Python agent RSS."""
    env = make_env(disp, tmp / "py_agent", bus_addr, "dark")
    dark_png = raw_dir / "py_agent_dark.png"
    light_png = raw_dir / "py_agent_light.png"
    metrics_json = tmp / "py_agent_metrics.json"
    script = f"""
import json, os, sys, time
from pathlib import Path
t0 = time.perf_counter()
sys.path.insert(0, {str(PY_NET_DIR)!r})
from nfua_network import wire
from PyQt6.QtWidgets import QApplication
from nfua_common.qt import accesskeys, mode as qmode, widgets as qw
from nfua_network.ui import agentui, look

with qw.plain_platform_theme():
    qa = QApplication([sys.argv[0]])
accesskeys.install(qa)
qa.setPalette(qmode.palette("apps", "dark"))
look.use("dark")
qa.setStyleSheet(look.qss())
cold_ms = round((time.perf_counter() - t0) * 1000.0, 2)

# Idle RSS before showing any dialog (mirrors resident --agent idle state)
def read_mem():
    rss = pss = hwm = 0.0
    for ln in Path(f"/proc/{{os.getpid()}}/status").read_text().splitlines():
        if ln.startswith("VmRSS:"): rss = float(ln.split()[1]) / 1024.0
        elif ln.startswith("VmHWM:"): hwm = float(ln.split()[1]) / 1024.0
    for ln in Path(f"/proc/{{os.getpid()}}/smaps_rollup").read_text().splitlines():
        if ln.startswith("Pss:"): pss = float(ln.split()[1]) / 1024.0
    return round(rss, 2), round(pss, 2), round(hwm, 2)

for _ in range(5):
    qa.processEvents()
    time.sleep(0.02)
idle_rss, idle_pss, _ = read_mem()

req = {{
    "id": "HomeNet",
    "uuid": "11111111-2222-3333-4444-555555555557",
    "path": "/org/freedesktop/NetworkManager/Settings/7",
    "setting": "802-11-wireless-security",
    "keys": [("psk", 1, "Network security key")],
    "retry": True,
    "kind": "wifi",
    "username": "",
    "ssid": b"HomeNet",
    "hints": [],
}}
t_open = time.perf_counter()
d = agentui.PasswordDialog(req, lambda *_a: None)
d.show()
for _ in range(10):
    qa.processEvents()
    time.sleep(0.01)
open_ms = round((time.perf_counter() - t_open) * 1000.0, 2)
d.grab().save({str(dark_png)!r})

look.use("light")
qa.setPalette(qmode.palette("apps", "light"))
qa.setStyleSheet(look.qss())
for _ in range(10):
    qa.processEvents()
    time.sleep(0.01)
d.grab().save({str(light_png)!r})

d.hide()
d.deleteLater()
for _ in range(10):
    qa.processEvents()
    time.sleep(0.01)
post_rss, post_pss, hwm = read_mem()

Path({str(metrics_json)!r}).write_text(json.dumps({{
    "cold_ms": cold_ms,
    "open_ms": open_ms,
    "idle_rss_mb": idle_rss,
    "idle_pss_mb": idle_pss,
    "post_hide_rss_mb": post_rss,
    "post_hide_pss_mb": post_pss,
    "hwm_mb": hwm,
}}))
"""
    subprocess.run(["prlimit", "--core=1:1", sys.executable, "-c", script], env=env, check=True)
    return json.loads(metrics_json.read_text())


def capture_python_flyout_shots(disp: str, tmp: Path, bus_addr: str, raw_dir: Path) -> None:
    """Capture 200% HiDPI Python nfua-taskbar NetFlyout (Dark + Light) with matching mock state."""
    for theme_name in ("dark", "light"):
        env = make_env(disp, tmp / f"py_fly_{theme_name}", bus_addr, theme_name)
        out_png = raw_dir / f"py_flyout_{theme_name}.png"
        script = f"""
import os, sys, time
sys.path.insert(0, {str(PY_BAR_DIR)!r})
import wire
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, Gtk
import look, net, widgets

# Load exact taskbar CSS (Dark + Light overlay from isolated XDG_CONFIG_HOME/nfua/shell/theme.json)
sheets = look.Sheets(Gdk.Screen.get_default())
sheets.load()

# Build synthetic NetState matching our Rust mock_fixture() 1:1
mock_text = (
    "connected:full:enabled:enabled:enabled:disabled\\n"
    "---\\n"
    "enp5s0:ethernet:connected:Wired connection 1:/org/freedesktop/NetworkManager/Devices/1\\n"
    "wlan0:wifi:connected:Studio-5G:/org/freedesktop/NetworkManager/Devices/2\\n"
    "---\\n"
    "*:Studio-5G:92:WPA3:wlan0:/org/freedesktop/NetworkManager/AccessPoint/1\\n"
    " :Neighbour:68:WPA2:wlan0:/org/freedesktop/NetworkManager/AccessPoint/2\\n"
    " :Cafe\\\\: open:41:--:wlan0:/org/freedesktop/NetworkManager/AccessPoint/3\\n"
    "---\\n"
    "Studio-5G:802-11-wireless:11111111-2222-3333-4444-555555555551:yes:activated\\n"
    "Office WireGuard:wireguard:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeee1:no:\\n"
)

class FakePart(Gtk.EventBox):
    def __init__(self):
        super().__init__()
        self.net = net.NetState.parse(mock_text)
        self.net.plane = False
        self.settings_ok = True
        self.error = ""
        self.bar = None
    def app_argv(self, *a):
        return ["nfua-network", *a]
    def read(self): pass
    def act(self, *a, **kw): pass

win_anchor = Gtk.Window()
win_anchor.set_default_size(40, 40)
part = FakePart()
win_anchor.add(part)
win_anchor.move(3760, 2100)
win_anchor.show_all()

fly = net.NetFlyout(part)
fly.fill()
fly.move(100, 100)
fly.show_all()
for _ in range(30):
    while Gtk.events_pending():
        Gtk.main_iteration()
    time.sleep(0.015)

alloc = fly.get_allocation()
scale = fly.get_scale_factor()
gdk_win = fly.get_window()
pb = Gdk.pixbuf_get_from_window(gdk_win, 0, 0, alloc.width, alloc.height)
if pb is not None:
    pb.savev({str(out_png)!r}, "png", [], [])
fly.destroy()
win_anchor.destroy()
"""
        subprocess.run(["prlimit", "--core=1:1", sys.executable, "-c", script], env=env, check=True)


def compose_quad(
    out_path: Path,
    py_fly: Path,
    rs_fly: Path,
    py_dlg: Path,
    rs_dlg: Path,
    title: str,
    subtitle: str,
) -> None:
    im_pf = Image.open(py_fly).convert("RGB")
    im_rf = Image.open(rs_fly).convert("RGB")
    im_pd = Image.open(py_dlg).convert("RGB")
    im_rd = Image.open(rs_dlg).convert("RGB")

    pad = 28
    top_hdr = 76
    row_lbl = 38
    row1_h = max(im_pf.height, im_rf.height)
    row2_h = max(im_pd.height, im_rd.height)
    col1_w = max(im_pf.width, im_pd.width)
    col2_w = max(im_rf.width, im_rd.width)

    total_w = pad * 3 + col1_w + col2_w
    total_h = top_hdr + row_lbl + row1_h + pad + row_lbl + row2_h + pad

    canvas = Image.new("RGB", (total_w, total_h), (18, 20, 24))
    draw = ImageDraw.Draw(canvas)
    try:
        f_title = ImageFont.truetype("/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf", 24)
        f_sub = ImageFont.truetype("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf", 17)
        f_lbl = ImageFont.truetype("/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf", 18)
    except OSError:
        f_title = f_sub = f_lbl = ImageFont.load_default()

    draw.text((pad, 14), title, fill=(242, 244, 248), font=f_title)
    draw.text((pad, 44), subtitle, fill=(145, 210, 255), font=f_sub)

    y1 = top_hdr
    draw.text((pad, y1), f"Python Reference — NetFlyout ({im_pf.width}x{im_pf.height})", fill=(225, 225, 232), font=f_lbl)
    draw.text((pad * 2 + col1_w, y1), f"Rust nfua-network-agent-rs — Flyout ({im_rf.width}x{im_rf.height})", fill=(90, 215, 255), font=f_lbl)
    canvas.paste(im_pf, (pad, y1 + row_lbl))
    canvas.paste(im_rf, (pad * 2 + col1_w, y1 + row_lbl))

    y2 = y1 + row_lbl + row1_h + pad
    draw.text((pad, y2), f"Python Reference — PasswordDialog ({im_pd.width}x{im_pd.height})", fill=(225, 225, 232), font=f_lbl)
    draw.text((pad * 2 + col1_w, y2), f"Rust nfua-network-agent-rs — Secret Prompt ({im_rd.width}x{im_rd.height})", fill=(90, 215, 255), font=f_lbl)
    canvas.paste(im_pd, (pad, y2 + row_lbl))
    canvas.paste(im_rd, (pad * 2 + col1_w, y2 + row_lbl))

    canvas.save(out_path)


def main() -> int:
    if not RUST_BIN.exists():
        raise SystemExit(f"Build release binary first: {RUST_BIN}")

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    raw_dir = OUT_DIR / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ab-net-"))
    disp, xvfb = pick_free_display()
    dbus_p = None
    procs: list[subprocess.Popen] = []

    try:
        bus_sock = tmp / "bus"
        bus_addr = f"unix:path={bus_sock}"
        dbus_p = subprocess.Popen(
            [
                "prlimit",
                "--core=1:1",
                "dbus-daemon",
                "--session",
                f"--address={bus_addr}",
                "--nofork",
                "--nopidfile",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        t0 = time.monotonic()
        while not bus_sock.exists():
            if time.monotonic() - t0 > 4.0:
                raise RuntimeError("dbus-daemon timeout")
            time.sleep(0.02)

        print(f"[1/4] Capturing 200% HiDPI Python references on {disp} ...")
        py_metrics = capture_python_agent_shots(disp, tmp, bus_addr, raw_dir)
        capture_python_flyout_shots(disp, tmp, bus_addr, raw_dir)

        print(f"[2/4] Benchmarking Rust release binary {RUST_BIN.name} ...")
        rs_env = make_env(disp, tmp / "rs_daemon", bus_addr, "dark")
        sock = Path(rs_env["XDG_RUNTIME_DIR"]) / "net-agent.sock"
        rs_env["NFUA_NET_AGENT_SERVER"] = str(sock)
        rs_env["NFUA_NET_AGENT_TEST"] = "1"

        p_rs = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--daemon"],
            env=rs_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_rs)
        rs_cold_ms = wait_sock(sock, p_rs)
        time.sleep(0.18)
        rs_start_rss, rs_start_pss, _ = read_mem_mb(p_rs.pid)

        # Capture Rust Flyout Dark + Light and Secret Prompt Dark + Light
        rs_fly_dark = raw_dir / "rs_flyout_dark.png"
        rs_fly_light = raw_dir / "rs_flyout_light.png"
        rs_fly_exp = raw_dir / "rs_flyout_expanded_dark.png"
        rs_dlg_dark = raw_dir / "rs_agent_dark.png"
        rs_dlg_light = raw_dir / "rs_agent_light.png"

        ask_sock(sock, "THEME dark")
        ask_sock(sock, "SHOW")
        time.sleep(0.06)
        ask_sock(sock, f"SHOT {rs_fly_dark}")

        ask_sock(sock, "SELECT wifi:Studio-5G")
        time.sleep(0.04)
        ask_sock(sock, f"SHOT {rs_fly_exp}")

        ask_sock(sock, "THEME light")
        ask_sock(sock, "SHOW")
        time.sleep(0.06)
        ask_sock(sock, f"SHOT {rs_fly_light}")

        ask_sock(sock, "THEME dark")
        ask_sock(sock, "MOCK_SECRET_RETRY HomeNet")
        time.sleep(0.06)
        ask_sock(sock, f"SHOT {rs_dlg_dark}")

        ask_sock(sock, "THEME light")
        ask_sock(sock, "MOCK_SECRET_RETRY HomeNet")
        time.sleep(0.06)
        ask_sock(sock, f"SHOT {rs_dlg_light}")

        # Measure wake-to-paint latency across 10 SHOW/HIDE cycles
        ask_sock(sock, "THEME dark")
        ask_sock(sock, "HIDE")
        time.sleep(0.05)
        wake_ms_list: list[float] = []
        ipc_ms_list: list[float] = []
        for _ in range(10):
            t_s = time.perf_counter()
            ask_sock(sock, "SHOW")
            ipc_ms_list.append(round((time.perf_counter() - t_s) * 1000.0, 2))
            st = json.loads(ask_sock(sock, "STATUS"))
            wake_ms_list.append(float(st.get("open_ms", 0.0)))
            ask_sock(sock, "HIDE")
            time.sleep(0.03)

        # Post-hide idle RSS after SHM drop + trim_heap()
        time.sleep(0.20)
        st_hidden = json.loads(ask_sock(sock, "STATUS"))
        rs_hide_rss, rs_hide_pss, rs_hwm = read_mem_mb(p_rs.pid)

        ask_sock(sock, "QUIT")
        reap(p_rs)

        print("[3/4] Composing 200% HiDPI side-by-side proofs ...")
        sub = (
            f"200% HiDPI (3840x2160) | Rust hidden idle RSS {rs_start_rss} MB (PSS {rs_start_pss} MB, post-hide PSS {rs_hide_pss} MB) "
            f"vs Python {py_metrics['idle_rss_mb']} MB | Wake-to-paint p50={pct(wake_ms_list, 0.5)} ms"
        )
        compose_quad(
            OUT_DIR / "compare_network_dark.png",
            raw_dir / "py_flyout_dark.png",
            rs_fly_dark,
            raw_dir / "py_agent_dark.png",
            rs_dlg_dark,
            "NFUA Network Flyout & Secret Agent — 1:1 Dark Mode Comparison",
            sub,
        )
        compose_quad(
            OUT_DIR / "compare_network_light.png",
            raw_dir / "py_flyout_light.png",
            rs_fly_light,
            raw_dir / "py_agent_light.png",
            rs_dlg_light,
            "NFUA Network Flyout & Secret Agent — 1:1 Light Mode Comparison",
            sub,
        )

        results = {
            "display": disp,
            "scale": 2.0,
            "python_reference": py_metrics,
            "rust_release": {
                "binary_kb": round(RUST_BIN.stat().st_size / 1024.0, 1),
                "cold_start_ms": rs_cold_ms,
                "startup_rss_mb": rs_start_rss,
                "startup_pss_mb": rs_start_pss,
                "post_hide_rss_mb": rs_hide_rss,
                "post_hide_pss_mb": rs_hide_pss,
                "peak_hwm_mb": rs_hwm,
                "shm_bytes_hidden": st_hidden.get("shm_bytes", -1),
                "wake_paint_p50_ms": pct(wake_ms_list, 0.5),
                "wake_paint_p95_ms": pct(wake_ms_list, 0.95),
                "wake_ipc_p50_ms": pct(ipc_ms_list, 0.5),
                "wake_ipc_p95_ms": pct(ipc_ms_list, 0.95),
                "wake_samples_ms": wake_ms_list,
            },
            "proofs": {
                "dark": str(OUT_DIR / "compare_network_dark.png"),
                "light": str(OUT_DIR / "compare_network_light.png"),
                "expanded_raw": str(rs_fly_exp),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print("[4/4] Done! Results:")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        for p in procs:
            reap(p)
        reap(dbus_p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Assert zero leftover Xvfb on our display
        disp_num = disp[1:]
        assert not Path(f"/tmp/.X11-unix/X{disp_num}").exists(), f"Leftover Xvfb {disp}"


if __name__ == "__main__":
    raise SystemExit(main())
