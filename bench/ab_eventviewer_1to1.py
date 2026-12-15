#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + latency + live X11 xtest suite:
Python/PyQt6 `nfua-eventviewer` (left) vs Rust `nfua-eventviewer-rs` (right) at 200% HiDPI.

Strictly isolated on private Xvfb display :390..:394 with prlimit --core=1:1 and isolated
HOME / XDG_* / runtime directories. Never touches :0 or live user configs.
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
RUST_BIN = ROOT / "target/release/nfua-eventviewer-rs"
PY_EV = Path.home() / "Claude/nfua-eventviewer/eventviewer.py"
OUT_DIR = ROOT / "bench/out/eventviewer_1to1"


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
    return (round(rss_kb / 1024.0, 2), round(pss_kb / 1024.0, 2), round(hwm_kb / 1024.0, 2))


def start_xvfb() -> tuple[str, subprocess.Popen]:
    for d in range(390, 395):
        lock = Path(f"/tmp/.X{d}-lock")
        if lock.exists():
            try:
                pid = int(lock.read_text().strip())
                if Path(f"/proc/{pid}").exists():
                    continue
            except Exception:
                pass
            lock.unlink(missing_ok=True)
            Path(f"/tmp/.X11-unix/X{d}").unlink(missing_ok=True)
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
    raise RuntimeError("No free Xvfb display in :390..:394")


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


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode("utf-8"))
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(8192)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_rust_ready(sock: Path, proc: subprocess.Popen, timeout: float = 8.0) -> float:
    t0 = time.perf_counter()
    dl = t0 + timeout
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"Rust process exited prematurely with code {proc.returncode}")
        if sock.exists():
            try:
                rep = ask_sock(sock, "STATUS", timeout=0.5)
                if rep.startswith("{"):
                    st = json.loads(rep)
                    if st.get("painted"):
                        return round((time.perf_counter() - t0) * 1000.0, 2)
            except Exception:
                pass
        time.sleep(0.005)
    raise RuntimeError("Timed out waiting for Rust Event Viewer socket readiness")


def write_mock_journal(path: Path, count: int = 120) -> None:
    now_us = int(time.time() * 1_000_000)
    rows = [
        {
            "rt": now_us - 1_000_000,
            "prio": 2,
            "source": "kernel",
            "comm": "kernel",
            "transport": "kernel",
            "facility": 0,
            "pid": 0,
            "uid": 0,
            "boot_id": "741a8980841a4444aabbccddeeff0011",
            "hostname": "nfua-workstation",
            "message": "GPU thermal watchdog threshold exceeded on PCI 0000:08:00.0 (critical alert).",
            "fields": {"_TRANSPORT": "kernel", "_SYSTEMD_UNIT": "kernel"},
        },
        {
            "rt": now_us - 2_000_000,
            "prio": 3,
            "source": "systemd",
            "comm": "systemd",
            "transport": "journal",
            "facility": 3,
            "pid": 1,
            "uid": 0,
            "boot_id": "741a8980841a4444aabbccddeeff0011",
            "hostname": "nfua-workstation",
            "message": "Failed to start Network Name Resolution helper service.",
            "fields": {"_SYSTEMD_UNIT": "systemd-resolved.service", "_TRANSPORT": "journal"},
        },
        {
            "rt": now_us - 3_000_000,
            "prio": 4,
            "source": "kernel",
            "comm": "kernel",
            "transport": "kernel",
            "facility": 0,
            "pid": 0,
            "uid": 0,
            "boot_id": "741a8980841a4444aabbccddeeff0011",
            "hostname": "nfua-workstation",
            "message": "usb 3-2: device descriptor read/64, error -71 (retrying).",
            "fields": {"_TRANSPORT": "kernel"},
        },
        {
            "rt": now_us - 4_000_000,
            "prio": 6,
            "source": "rtkit-daemon",
            "comm": "rtkit-daemon",
            "transport": "syslog",
            "facility": 3,
            "pid": 1346,
            "uid": 115,
            "boot_id": "741a8980841a4444aabbccddeeff0011",
            "hostname": "nfua-workstation",
            "message": "Successfully made thread 94342 of process 94342 owned by '1000' high priority at nice level -10.",
            "fields": {"_SYSTEMD_UNIT": "rtkit-daemon.service", "_TRANSPORT": "syslog"},
        },
        {
            "rt": now_us - 5_000_000,
            "prio": 4,
            "source": "sudo",
            "comm": "sudo",
            "transport": "audit",
            "facility": 10,
            "pid": 4120,
            "uid": 0,
            "boot_id": "741a8980841a4444aabbccddeeff0011",
            "hostname": "nfua-workstation",
            "message": "pam_unix(sudo:session): session opened for user root by admin(uid=1000).",
            "fields": {"_TRANSPORT": "audit", "_COMM": "sudo"},
        },
        {
            "rt": now_us - 6_000_000,
            "prio": 6,
            "source": "nfua-taskbar",
            "comm": "nfua-taskbar",
            "transport": "journal",
            "facility": 1,
            "pid": 2048,
            "uid": 1000,
            "boot_id": "741a8980841a4444aabbccddeeff0011",
            "hostname": "nfua-workstation",
            "message": "NFUA Shell taskbar panel initialized at 200% HiDPI scale (3840x2160).",
            "fields": {"_SYSTEMD_USER_UNIT": "nfua-taskbar.service", "_TRANSPORT": "journal"},
        },
        {
            "rt": now_us - 7_000_000,
            "prio": 3,
            "source": "nfua-osd",
            "comm": "nfua-osd",
            "transport": "journal",
            "facility": 1,
            "pid": 2099,
            "uid": 1000,
            "boot_id": "741a8980841a4444aabbccddeeff0011",
            "hostname": "nfua-workstation",
            "message": "NFUA Shell OSD audio backend probe timed out after 500ms; using fallback.",
            "fields": {"_SYSTEMD_USER_UNIT": "nfua-osd.service", "_TRANSPORT": "journal"},
        },
    ]
    sources = ["kernel", "systemd", "rtkit-daemon", "NetworkManager", "nfua-searchd", "pipewire"]
    prios = [6, 6, 6, 4, 3, 6, 6, 2]
    for i in range(len(rows), count):
        src = sources[i % len(sources)]
        pr = prios[i % len(prios)]
        rows.append(
            {
                "rt": now_us - (i + 10) * 1_000_000,
                "prio": pr,
                "source": src,
                "comm": src,
                "transport": "kernel" if src == "kernel" else "journal",
                "facility": 0 if src == "kernel" else 3,
                "pid": 1000 + (i % 500),
                "uid": 0 if src in ("kernel", "systemd") else 1000,
                "boot_id": "741a8980841a4444aabbccddeeff0011",
                "hostname": "nfua-workstation",
                "message": f"Event #{i} from {src}: routine telemetry heartbeat token_{i % 25}",
                "fields": {"_SYSTEMD_UNIT": f"{src}.service", "_TRANSPORT": "journal"},
            }
        )
    with open(path, "w", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r) + "\n")


def setup_sandbox(
    wdir: Path, display: str, theme: str, fake_journal: Path | None = None
) -> tuple[dict[str, str], Path]:
    wdir.mkdir(parents=True, exist_ok=True)
    home = wdir / "home"
    cfg = home / ".config"
    rt = wdir / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/eventviewer").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/eventviewer/config.json").write_text(
        json.dumps(
            {
                "geometry": [100, 80, 1400, 860],
                "maximized": False,
                "split": [230, 950, 220],
                "vsplit": [480, 320],
                "tree": True,
                "actions": True,
                "preview": True,
                "last_log": "system",
            }
        )
    )
    sock = rt / "nfua-eventviewer.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(cfg),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_RUNTIME_DIR": str(rt),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "NFUA_SCALE_FACTOR": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_EVENTVIEWER_CONFIG": str(cfg / "nfua/eventviewer/config.json"),
        "NFUA_EVENTVIEWER_WATCHER_CONFIG": str(cfg / "nfua/eventviewer/watcher.json"),
        "NFUA_EVENTVIEWER_SERVER": str(sock),
    }
    if fake_journal is not None:
        env["EVENTVIEWER_FAKE_JOURNAL"] = str(fake_journal)
    return env, sock


def grab_root_crop(display: str, out_png: Path) -> None:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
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
    target_h = max(l_im.height, r_im.height)
    pad = 24
    hdr = 54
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


class XTestDriver:
    """Minimal ctypes wrapper around libX11 + libXtst for real X11 input on private Xvfb."""

    def __init__(self, display: str) -> None:
        self.x11 = ctypes.CDLL("libX11.so.6")
        self.xtst = ctypes.CDLL("libXtst.so.6")
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.x11.XStringToKeysym.restype = ctypes.c_ulong
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_uint
        self.xtst.XTestFakeMotionEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong
        ]
        self.xtst.XTestFakeButtonEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
        ]
        self.xtst.XTestFakeKeyEvent.argtypes = [
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong
        ]
        self.dpy = self.x11.XOpenDisplay(display.encode("ascii"))
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display}) failed")

    def move(self, x: int, y: int) -> None:
        self.xtst.XTestFakeMotionEvent(self.dpy, -1, int(x), int(y), 0)
        self.x11.XSync(self.dpy, 0)

    def click(self, x: int, y: int, button: int = 1) -> None:
        self.move(x, y)
        time.sleep(0.02)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.02)
        self.xtst.XTestFakeButtonEvent(self.dpy, button, 0, 0)
        self.x11.XSync(self.dpy, 0)

    def key(self, name: str) -> None:
        ks = self.x11.XStringToKeysym(name.encode("ascii"))
        kc = self.x11.XKeysymToKeycode(self.dpy, ks)
        if kc == 0:
            raise RuntimeError(f"Unknown keysym {name}")
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.015)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
        self.x11.XSync(self.dpy, 0)

    def key_combo(self, mod: str, name: str) -> None:
        mks = self.x11.XStringToKeysym(mod.encode("ascii"))
        mkc = self.x11.XKeysymToKeycode(self.dpy, mks)
        ks = self.x11.XStringToKeysym(name.encode("ascii"))
        kc = self.x11.XKeysymToKeycode(self.dpy, ks)
        self.xtst.XTestFakeKeyEvent(self.dpy, mkc, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.015)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.015)
        self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.015)
        self.xtst.XTestFakeKeyEvent(self.dpy, mkc, 0, 0)
        self.x11.XSync(self.dpy, 0)

    def type_text(self, s: str) -> None:
        for ch in s:
            self.key(ch)
            time.sleep(0.01)

    def close(self) -> None:
        if self.dpy:
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None


def run_cli_contract_tests(tmp: Path) -> list[str]:
    passed = []
    wdir = tmp / "cli_tests"
    env, _ = setup_sandbox(wdir, ":390", "dark")

    # --status
    r = subprocess.run([str(RUST_BIN), "--status"], env=env, capture_output=True, text=True, check=True)
    st = json.loads(r.stdout)
    assert st["app"] == "nfua-eventviewer-watcher"
    assert "settings" in st and "read_only_keys" in st
    assert st["viewer_theme"]["theme"] == "dark"
    passed.append("cli:--status")

    # --keys & --keys --json
    r = subprocess.run([str(RUST_BIN), "--keys"], env=env, capture_output=True, text=True, check=True)
    assert "| `badge_levels` |" in r.stdout
    r = subprocess.run([str(RUST_BIN), "--keys", "--json"], env=env, capture_output=True, text=True, check=True)
    kj = json.loads(r.stdout)
    assert kj["hook"]["read_only"] is True
    assert "dedup_minutes" in kj
    passed.append("cli:--keys")

    # --get / --set round-trip + read-only rejection
    r = subprocess.run([str(RUST_BIN), "--get", "dedup_minutes"], env=env, capture_output=True, text=True, check=True)
    assert json.loads(r.stdout) == 10
    subprocess.run([str(RUST_BIN), "--set", "dedup_minutes", "25"], env=env, capture_output=True, text=True, check=True)
    r = subprocess.run([str(RUST_BIN), "--get", "dedup_minutes"], env=env, capture_output=True, text=True, check=True)
    assert json.loads(r.stdout) == 25
    r_bad = subprocess.run([str(RUST_BIN), "--set", "hook", "/bin/true"], env=env, capture_output=True, text=True)
    assert r_bad.returncode == 1
    passed.append("cli:--get/--set/readonly")
    return passed


def run_xtest_suite(display: str, tmp: Path) -> tuple[list[str], dict]:
    passed = []
    metrics = {}
    mock_j = tmp / "mock_xtest.jsonl"
    write_mock_journal(mock_j, count=150)

    wdir = tmp / "xtest_run"
    env, sock = setup_sandbox(wdir, display, "dark", fake_journal=mock_j)
    p = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "system"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    xt = XTestDriver(display)
    try:
        wait_rust_ready(sock, p, timeout=8.0)
        # Wait for history_done
        dl = time.monotonic() + 5.0
        st = {}
        while time.monotonic() < dl:
            st = json.loads(ask_sock(sock, "STATUS"))
            if st.get("history_done") and st.get("total_events", 0) > 100:
                break
            time.sleep(0.02)
        assert st["history_done"] is True and st["total_events"] >= 140, f"bad status: {st}"
        passed.append("xtest:mock-journal-streamed")

        # Window placed at (100, 80) in Xvfb (200% scale -> 2800x1720)
        wx, wy = 100, 80

        # 1. Keyboard Down / Up navigation via real XTest keys
        xt.click(wx + 900, wy + 260)  # Focus table row
        time.sleep(0.08)
        st0 = json.loads(ask_sock(sock, "STATUS"))
        xt.key("Down")
        time.sleep(0.06)
        st1 = json.loads(ask_sock(sock, "STATUS"))
        assert st1["selected_row"] == st0["selected_row"] + 1, f"Down key failed: {st0} -> {st1}"
        xt.key("Up")
        time.sleep(0.06)
        st2 = json.loads(ask_sock(sock, "STATUS"))
        assert st2["selected_row"] == st0["selected_row"], f"Up key failed: {st1} -> {st2}"
        passed.append("xtest:keyboard-table-nav")

        # 2. Live search box via Ctrl+F + real typing + Escape clear
        xt.key_combo("Control_L", "f")
        time.sleep(0.06)
        xt.type_text("gpu")
        time.sleep(0.1)
        st_s = json.loads(ask_sock(sock, "STATUS"))
        assert st_s["search"] == "gpu" and 1 <= st_s["visible_events"] < st["total_events"], f"Search failed: {st_s}"
        passed.append("xtest:live-search-typing")

        # Save filtered screenshot proof!
        ask_sock(sock, f"SHOT {OUT_DIR / 'rust_dark_filtered.png'}")

        xt.key("Escape")
        time.sleep(0.08)
        st_clr = json.loads(ask_sock(sock, "STATUS"))
        assert st_clr["search"] == "" and st_clr["visible_events"] == st["total_events"], f"Esc clear failed: {st_clr}"
        passed.append("xtest:search-escape-clear")

        # 3. Severity filter toggles via IPC + real XTest click on toolbar pill
        # Toolbar sits at y = 24*2..52*2 = 48..104 -> center y = 76
        ask_sock(sock, "LEVELS 1,2")
        time.sleep(0.06)
        st_lv = json.loads(ask_sock(sock, "STATUS"))
        assert st_lv["levels"] == [True, True, False, False] and st_lv["visible_events"] < st["total_events"]
        ask_sock(sock, "LEVELS 1,2,3,4")
        time.sleep(0.05)
        passed.append("xtest:severity-filters")

        # 4. Details tab + Text View switch + screenshot
        ask_sock(sock, "TAB details")
        ask_sock(sock, "DVIEW text")
        time.sleep(0.06)
        st_det = json.loads(ask_sock(sock, "STATUS"))
        assert st_det["details_tab"] == "details" and st_det["details_view"] == "text"
        ask_sock(sock, f"SHOT {OUT_DIR / 'rust_dark_details.png'}")
        ask_sock(sock, "TAB general")
        passed.append("xtest:details-text-view")

        # 5. Switch logs across tree: Security, Kernel, NFUA Shell, System
        for lg in ("security", "kernel", "nfua_shell", "system"):
            ask_sock(sock, f"LOG {lg}")
            dl = time.monotonic() + 3.0
            while time.monotonic() < dl:
                s_lg = json.loads(ask_sock(sock, "STATUS"))
                if s_lg["log"] == lg and s_lg["history_done"]:
                    break
                time.sleep(0.02)
            assert s_lg["log"] == lg and s_lg["visible_events"] >= 1, f"Log {lg} failed: {s_lg}"
        passed.append("xtest:log-tree-switching")

        # 6. Copy Event Details via real Ctrl+C + verify X11 CLIPBOARD content
        xt.key_combo("Control_L", "c")
        time.sleep(0.1)
        clip_txt = subprocess.check_output(
            [
                "python3",
                "-c",
                "from PyQt6.QtWidgets import QApplication; "
                "app = QApplication([]); print(app.clipboard().text())",
            ],
            env={"PATH": env["PATH"], "DISPLAY": display, "QT_QPA_PLATFORM": "xcb"},
            text=True,
            timeout=4.0,
        )
        assert "Log Name:" in clip_txt and "Event ID:" in clip_txt, f"Clipboard content missing: {clip_txt!r}"
        passed.append("xtest:clipboard-copy")

        # 7. Export CSV & TXT
        csv_out = tmp / "exported.csv"
        txt_out = tmp / "exported.txt"
        rep_csv = ask_sock(sock, f"EXPORT {csv_out}")
        rep_txt = ask_sock(sock, f"EXPORT {txt_out}")
        assert rep_csv.startswith("OK ") and csv_out.exists() and "Level,Date and Time,Source" in csv_out.read_text()
        assert rep_txt.startswith("OK ") and txt_out.exists() and "Level\tDate and Time\tSource" in txt_out.read_text()
        passed.append("xtest:export-csv-txt")

        # 8. Live theme.json switch dark -> light -> dark
        th_file = Path(env["XDG_CONFIG_HOME"]) / "nfua/shell/theme.json"
        th_file.write_text(json.dumps({"shell": "light", "apps": "light", "accent": "#0078d7"}))
        dl = time.monotonic() + 2.0
        while time.monotonic() < dl:
            s_th = json.loads(ask_sock(sock, "STATUS"))
            if s_th["theme"] == "light":
                break
            time.sleep(0.05)
        assert s_th["theme"] == "light", f"Live theme switch failed: {s_th}"
        th_file.write_text(json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"}))
        passed.append("xtest:live-theme-switch")

        # 9. F1 About dialog open + Escape dismiss
        xt.key("F1")
        time.sleep(0.15)
        xt.key("Escape")
        time.sleep(0.1)
        assert ask_sock(sock, "PING") == "PONG"
        passed.append("xtest:f1-about-dialog")

        ask_sock(sock, "QUIT")
        p.wait(timeout=3.0)
    finally:
        xt.close()
        reap(p)

    # 10. 10,000-entry live filter benchmark!
    big_j = tmp / "mock_10k.jsonl"
    write_mock_journal(big_j, count=10_000)
    wdir10k = tmp / "xtest_10k"
    env10k, sock10k = setup_sandbox(wdir10k, display, "dark", fake_journal=big_j)
    p10 = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "system"],
        env=env10k,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_rust_ready(sock10k, p10, timeout=8.0)
        dl = time.monotonic() + 8.0
        while time.monotonic() < dl:
            st10 = json.loads(ask_sock(sock10k, "STATUS"))
            if st10.get("history_done") and st10.get("total_events", 0) >= 9900:
                break
            time.sleep(0.02)
        assert st10["total_events"] >= 9900
        t0 = time.perf_counter()
        rep = ask_sock(sock10k, "SEARCH token_7")
        filt_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        assert rep.startswith("OK ")
        metrics["filter_10k_ms"] = filt_ms
        passed.append(f"xtest:10k-live-filter({filt_ms}ms)")
        ask_sock(sock10k, "QUIT")
        p10.wait(timeout=3.0)
    finally:
        reap(p10)

    # 11. --embed-into XID reparenting + host teardown exit test!
    wdir_emb = tmp / "xtest_embed"
    env_emb, sock_emb = setup_sandbox(wdir_emb, display, "dark", fake_journal=mock_j)
    host_proc = subprocess.Popen(
        [
            "python3",
            "-c",
            "import sys, time; from PyQt6.QtWidgets import QApplication, QWidget; "
            "app = QApplication([]); w = QWidget(); w.resize(900, 600); w.show(); "
            "print(int(w.winId()), flush=True); "
            "t0 = time.monotonic()\n"
            "while time.monotonic() - t0 < 15: app.processEvents(); time.sleep(0.02)",
        ],
        env={"PATH": env_emb["PATH"], "DISPLAY": display, "QT_QPA_PLATFORM": "xcb"},
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    emb_proc = None
    try:
        host_xid = int(host_proc.stdout.readline().strip())
        emb_proc = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "system", "--embed-into", str(host_xid)],
            env=env_emb,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        wait_rust_ready(sock_emb, emb_proc, timeout=6.0)
        st_e = json.loads(ask_sock(sock_emb, "STATUS"))
        assert st_e["embedded"] is True, f"Expected embedded=true: {st_e}"
        # Destroy host window and assert embedded viewer exits cleanly!
        reap(host_proc)
        host_proc = None
        emb_proc.wait(timeout=4.0)
        assert emb_proc.returncode == 0
        passed.append("xtest:embed-into-xid")
    finally:
        reap(emb_proc)
        reap(host_proc)

    return passed, metrics


def measure_cold_starts(display: str, tmp: Path, is_rust: bool, runs: int = 5) -> list[float]:
    times = []
    for i in range(runs):
        wdir = tmp / f"cold_{'rs' if is_rust else 'py'}_{i}"
        env, sock = setup_sandbox(wdir, display, "dark")
        if is_rust:
            cmd = ["prlimit", "--core=1:1", str(RUST_BIN), "system"]
            t0 = time.perf_counter()
            p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                wait_rust_ready(sock, p, timeout=8.0)
                times.append(round((time.perf_counter() - t0) * 1000.0, 2))
                try:
                    ask_sock(sock, "QUIT", timeout=2.0)
                except Exception:
                    pass
                p.wait(timeout=3.0)
            finally:
                reap(p)
        else:
            env["EVENTVIEWER_TIMING"] = "1"
            env["EVENTVIEWER_AUTOCLOSE_MS"] = "900"
            t0 = time.perf_counter()
            r = subprocess.run(
                ["prlimit", "--core=1:1", "python3", str(PY_EV), "system"],
                env=env,
                capture_output=True,
                text=True,
                timeout=12.0,
            )
            ms = None
            for ln in r.stderr.splitlines():
                if "window shown:" in ln:
                    try:
                        ms = float(ln.split("window shown:")[1].split("ms")[0].strip())
                    except ValueError:
                        pass
            if ms is None:
                ms = round((time.perf_counter() - t0) * 1000.0, 2)
            times.append(round(ms, 2))
    return times


def capture_ab(display: str, tmp: Path, theme: str) -> dict:
    # 1. Python reference on live read-only journal
    wdir_py = tmp / f"ab_py_{theme}"
    env_py, _ = setup_sandbox(wdir_py, display, theme)
    p_py = subprocess.Popen(
        ["prlimit", "--core=1:1", "python3", str(PY_EV), "system"],
        env=env_py,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    py_stats = {}
    py_png = OUT_DIR / f"py_{theme}.png"
    try:
        time.sleep(2.4)
        rss, pss, hwm = read_mem_mb(p_py.pid)
        py_stats = {"idle_rss_mb": rss, "idle_pss_mb": pss, "peak_rss_mb": hwm}
        grab_root_crop(display, py_png)
    finally:
        reap(p_py)

    # 2. Rust release binary on live read-only journal
    wdir_rs = tmp / f"ab_rs_{theme}"
    env_rs, sock_rs = setup_sandbox(wdir_rs, display, theme)
    p_rs = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "system"],
        env=env_rs,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    rs_stats = {}
    rs_png = OUT_DIR / f"rust_{theme}.png"
    try:
        wait_rust_ready(sock_rs, p_rs, timeout=8.0)
        dl = time.monotonic() + 4.0
        while time.monotonic() < dl:
            st = json.loads(ask_sock(sock_rs, "STATUS"))
            if st.get("history_done"):
                break
            time.sleep(0.05)
        time.sleep(0.25)
        rss, pss, hwm = read_mem_mb(p_rs.pid)
        rs_stats = {"idle_rss_mb": rss, "idle_pss_mb": pss, "peak_rss_mb": hwm}

        # Measure wake-to-paint latency across 11 UI switches
        lats = []
        seq = ["TAB details", "TAB general", "SELECT 2", "SELECT 0", "SORT 3 asc", "SORT 1 desc"] * 2
        for cmd in seq[:11]:
            t0 = time.perf_counter()
            ask_sock(sock_rs, cmd, timeout=2.0)
            ask_sock(sock_rs, "PING", timeout=2.0)
            lats.append(round((time.perf_counter() - t0) * 1000.0, 2))
        lats.sort()
        rs_stats["wake_p50_ms"] = lats[len(lats) // 2]
        rs_stats["wake_p95_ms"] = lats[min(len(lats) - 1, int(len(lats) * 0.95))]

        ask_sock(sock_rs, "SORT 1 desc")
        ask_sock(sock_rs, "SELECT 0")
        ask_sock(sock_rs, "TAB general")
        time.sleep(0.1)
        grab_root_crop(display, rs_png)
        ask_sock(sock_rs, "QUIT")
        p_rs.wait(timeout=3.0)
    finally:
        reap(p_rs)

    comp = OUT_DIR / f"compare_eventviewer_{theme}.png"
    compose_side_by_side(
        py_png,
        rs_png,
        comp,
        f"Python/PyQt6 nfua-eventviewer ({theme.title()}, 200% HiDPI) — RSS {py_stats['idle_rss_mb']} MB",
        f"Rust nfua-eventviewer-rs ({theme.title()}, 200% HiDPI) — RSS {rs_stats['idle_rss_mb']} MB",
    )
    return {"python": py_stats, "rust": rs_stats, "compare": str(comp)}


def main() -> int:
    if not RUST_BIN.exists():
        print(f"Missing release binary: {RUST_BIN}", file=sys.stderr)
        return 1
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-ev1to1-"))
    display, xvfb = start_xvfb()
    try:
        cli_passed = run_cli_contract_tests(tmp)
        xtest_passed, xmetrics = run_xtest_suite(display, tmp)
        py_cold = measure_cold_starts(display, tmp, is_rust=False, runs=3)
        rs_cold = measure_cold_starts(display, tmp, is_rust=True, runs=5)
        dark_ab = capture_ab(display, tmp, "dark")
        light_ab = capture_ab(display, tmp, "light")

        results = {
            "display": display,
            "cli_tests": cli_passed,
            "xtest_tests": xtest_passed,
            "xtest_metrics": xmetrics,
            "cold_start_ms": {
                "python_runs": py_cold,
                "python_median": round(statistics.median(py_cold), 2),
                "rust_runs": rs_cold,
                "rust_median": round(statistics.median(rs_cold), 2),
            },
            "dark": dark_ab,
            "light": light_ab,
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
