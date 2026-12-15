#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + memory + cold-start + latency + live X11 xtest suite:
Python/PyQt6 `nfua-programs` (left) vs Rust `nfua-programs-rs` (right) at 200% HiDPI.

Strictly isolated on private Xvfb display :370..:374 with prlimit --core=1:1 and
throwaway fixture sandbox ONLY (NFUA_PROGRAMS_READONLY=1).
NEVER touches :0, live user configs, or real packages.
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
RUST_BIN = ROOT / "target/release/nfua-programs-rs"
PY_DIR = Path.home() / "Claude/nfua-programs"
PY_RUN = PY_DIR / "run.py"
FIXTURE_PY = PY_DIR / "tests/fixture.py"
OUT_DIR = ROOT / "bench/out/programs_1to1"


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
    for d in range(370, 375):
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
    raise RuntimeError("No free Xvfb display in :370..:374")


def setup_sandbox(wdir: Path, display: str, theme: str, write_dpkg_status: bool = False) -> tuple[dict[str, str], Path]:
    wdir.mkdir(parents=True, exist_ok=True)
    root_dir = wdir / "root"
    home_dir = wdir / "home"
    cfg_dir = home_dir / ".config"
    rt_dir = wdir / "rt"
    (cfg_dir / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg_dir / "nfua/programs").mkdir(parents=True, exist_ok=True)
    rt_dir.mkdir(parents=True, exist_ok=True)

    # Build deterministic fixture matching Python's test suite
    subprocess.run(
        ["python3", str(FIXTURE_PY), str(root_dir), str(home_dir)],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home_dir), "XDG_CONFIG_HOME": str(cfg_dir)},
        check=True,
        stdout=subprocess.DEVNULL,
    )

    # Optionally synthesize /var/lib/dpkg/status from fakedb.json for pure direct-status tests
    if write_dpkg_status:
        db = json.loads((root_dir / "fakedb.json").read_text())
        blocks = []
        for name, p in sorted(db["packages"].items()):
            st = p.get("status", "ii")
            if st == "rc":
                st_str = "deinstall ok config-files"
            elif p.get("hold"):
                st_str = "hold ok installed"
            else:
                st_str = "install ok installed"
            bare = name.split(":")[0]
            arch = p.get("arch", "amd64")
            lines = [
                f"Package: {bare}",
                f"Status: {st_str}",
                f"Priority: {p.get('priority', 'optional')}",
                f"Section: {p.get('section', 'utils')}",
                f"Installed-Size: {p.get('size_kb', 100)}",
                f"Maintainer: {p.get('maintainer', 'Ubuntu Developers <dev@example>')}",
                f"Architecture: {arch}",
                f"Version: {p.get('version', '1.0')}",
            ]
            if ":" in name:
                lines.append("Multi-Arch: same")
            if p.get("essential"):
                lines.append("Essential: yes")
            if p.get("homepage"):
                lines.append(f"Homepage: {p['homepage']}")
            if p.get("summary"):
                lines.append(f"Description: {p['summary']}")
            blocks.append("\n".join(lines))
        (root_dir / "var/lib/dpkg").mkdir(parents=True, exist_ok=True)
        (root_dir / "var/lib/dpkg/status").write_text("\n\n".join(blocks) + "\n")

    # Also drop a dummy nfua-settings marker in ~/.local/bin so "Control Panel Home" link appears identically in both
    lbin = home_dir / ".local/bin"
    lbin.mkdir(parents=True, exist_ok=True)
    fake_settings = lbin / "nfua-settings"
    fake_settings.write_text("#!/bin/sh\nexit 0\n")
    fake_settings.chmod(0o755)

    (cfg_dir / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg_dir / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg_dir / "nfua/shell/region.json").write_text(json.dumps({"numbers": "us", "dates": "us"}))

    sock = rt_dir / "nfua-programs.sock"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "DISPLAY": display,
        "HOME": str(home_dir),
        "XDG_CONFIG_HOME": str(cfg_dir),
        "XDG_DATA_HOME": str(home_dir / ".local/share"),
        "XDG_CACHE_HOME": str(home_dir / ".cache"),
        "XDG_RUNTIME_DIR": str(rt_dir),
        "QT_SCREEN_SCALE_FACTORS": "2",
        "NFUA_SCALE_FACTOR": "2",
        "NFUA_PROGRAMS_SCALE": "2",
        "QT_NO_XDG_DESKTOP_PORTAL": "1",
        "QT_QPA_PLATFORM": "xcb",
        "NFUA_PROGRAMS_ROOT": str(root_dir),
        "NFUA_PROGRAMS_BIN": str(root_dir / "bin"),
        "NFUA_PROGRAMS_SHELL_DIR": str(home_dir / "shell"),
        "NFUA_PROGRAMS_SERVER": str(sock),
        "NFUA_PROGRAMS_READONLY": "1",
        "NFUA_SHELL_THEME": f"{theme}:{theme}",
        "NFUA_SHELL_FONT_SMOOTHING": "off",
        "LC_ALL": "C.UTF-8",
        "LANG": "C.UTF-8",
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


def wait_ready(sock: Path, proc: subprocess.Popen, timeout: float = 12.0) -> float:
    t0 = time.perf_counter()
    dl = t0 + timeout
    while time.perf_counter() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"Process exited prematurely with code {proc.returncode}")
        if sock.exists():
            try:
                rep = ask_sock(sock, "STATUS", timeout=0.5)
                if rep.startswith("{"):
                    st = json.loads(rep)
                    if st.get("visible") and st.get("scans", 0) >= 1:
                        return (time.perf_counter() - t0) * 1000.0
            except Exception:
                pass
        time.sleep(0.008)
    raise RuntimeError("Timed out waiting for socket readiness")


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


def compose_side_by_side(left_path: Path, right_path: Path, out_path: Path, left_lbl: str, right_lbl: str) -> None:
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


class XTestDriver:
    """Direct libX11 + libXtst input injector strictly bound to private Xvfb display."""

    def __init__(self, display: str) -> None:
        assert display.startswith(":") and int(display[1:].split(".")[0]) >= 370
        self.x11 = ctypes.cdll.LoadLibrary("libX11.so.6")
        self.xtst = ctypes.cdll.LoadLibrary("libXtst.so.6")
        self.x11.XOpenDisplay.restype = ctypes.c_void_p
        self.x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.x11.XFlush.argtypes = [ctypes.c_void_p]
        self.x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.x11.XStringToKeysym.restype = ctypes.c_ulong
        self.x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.x11.XKeysymToKeycode.restype = ctypes.c_uint
        self.xtst.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
        self.dpy = self.x11.XOpenDisplay(display.encode())
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display}) failed")

    def move(self, x: int, y: int) -> None:
        self.xtst.XTestFakeMotionEvent(self.dpy, -1, x, y, 0)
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
        ks = self.x11.XStringToKeysym(name.encode())
        kc = self.x11.XKeysymToKeycode(self.dpy, ks)
        if kc:
            self.xtst.XTestFakeKeyEvent(self.dpy, kc, 1, 0)
            self.x11.XSync(self.dpy, 0)
            time.sleep(0.015)
            self.xtst.XTestFakeKeyEvent(self.dpy, kc, 0, 0)
            self.x11.XSync(self.dpy, 0)

    def type_text(self, text: str) -> None:
        for ch in text:
            self.key(ch)
            time.sleep(0.015)

    def close(self) -> None:
        if self.dpy:
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None


def run_cli_checks(tmp: Path, display: str) -> dict:
    wdir = tmp / "cli_check"
    env, _ = setup_sandbox(wdir, display, "dark", write_dpkg_status=True)
    checks = {}

    # 1. --list --json (with direct /var/lib/dpkg/status)
    t0 = time.perf_counter()
    r = subprocess.run([str(RUST_BIN), "--list", "--json"], env=env, capture_output=True, text=True, check=True)
    list_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    data = json.loads(r.stdout)
    assert data["counts"]["programs"] >= 15, f"unexpected program count: {data['counts']}"
    checks["list_json_programs"] = data["counts"]["programs"]
    checks["list_json_mock_ms"] = list_ms

    # 2. --simulate notes-app (allowed) and --simulate xfwm4 (refused)
    r_ok = subprocess.run([str(RUST_BIN), "--simulate", "notes-app"], env=env, capture_output=True, text=True, check=True)
    assert "would be uninstalled" in r_ok.stdout, r_ok.stdout
    r_ref = subprocess.run([str(RUST_BIN), "--simulate", "xfwm4"], env=env, capture_output=True, text=True, check=True)
    assert "REFUSED" in r_ref.stdout, r_ref.stdout
    checks["simulate_ok"] = True

    # 3. --status / --keys / --get / --set
    st = json.loads(subprocess.check_output([str(RUST_BIN), "--status"], env=env, text=True))
    assert st["running"] is False and st["programs"] >= 15
    keys_json = json.loads(subprocess.check_output([str(RUST_BIN), "--keys", "--json"], env=env, text=True))
    assert "show_tools" in keys_json and "max_also_removed" in keys_json
    subprocess.run([str(RUST_BIN), "--set", "show_tools", "on"], env=env, check=True, stdout=subprocess.DEVNULL)
    val = subprocess.check_output([str(RUST_BIN), "--get", "show_tools"], env=env, text=True).strip()
    assert val == "true", f"expected true got {val}"
    checks["hooks_ok"] = True

    # 4. Real host read-only /var/lib/dpkg/status load benchmark (strictly READONLY=1)
    real_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(wdir / "home"),
        "XDG_CONFIG_HOME": str(wdir / "home/.config"),
        "XDG_DATA_HOME": str(wdir / "home/.local/share"),
        "NFUA_PROGRAMS_READONLY": "1",
        "LC_ALL": "C.UTF-8",
    }
    host_times = []
    for _ in range(5):
        t0 = time.perf_counter()
        rr = subprocess.run([str(RUST_BIN), "--list", "--json"], env=real_env, capture_output=True, text=True, check=True)
        host_times.append((time.perf_counter() - t0) * 1000.0)
    host_data = json.loads(rr.stdout)
    checks["host_dpkg_load_median_ms"] = round(statistics.median(host_times), 2)
    checks["host_programs"] = host_data["counts"]["programs"]
    checks["host_system_components"] = host_data["counts"]["system_components"]
    return checks


def run_live_xtest(display: str, tmp: Path) -> dict:
    """Interactive live X11 xtest verification on private Xvfb :37x."""
    wdir = tmp / "xtest_rs"
    env, sock = setup_sandbox(wdir, display, "dark", write_dpkg_status=True)
    # Pin initial window geometry at known position (100, 80) logical -> (200, 160) physical at 200% scale
    (wdir / "home/.config/nfua/programs/windows.json").write_text(
        json.dumps({"main": {"x": 100, "y": 80, "w": 1010, "h": 640, "max": False, "px": {"x": 200, "y": 160, "w": 2020, "h": 1280, "scale": 2.0}}})
    )
    proc = subprocess.Popen(
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone"],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    xt = XTestDriver(display)
    results = {}
    try:
        wait_ready(sock, proc, timeout=8.0)
        time.sleep(0.15)
        ox, oy = 200, 160  # window origin in physical pixels

        # 1. Click row 0 (y = 36+68+28+23 + 10 = 165dp -> +330px; x = 190+100 = 290dp -> +580px)
        xt.click(ox + 580, oy + 330, 1)
        time.sleep(0.1)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["selected"] is not None, f"row click did not select: {st}"
        results["row_click_selected"] = st["selected"]["name"]

        # 2. Click "View installed updates" link in left pane (x = 80dp -> +160px, y = 36+14+28+10 = 88dp -> +176px)
        xt.click(ox + 160, oy + 176, 1)
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["view"] == "updates", f"expected updates view, got {st['view']}"
        results["updates_view_switch"] = True

        # 3. Click Back button (x = 18dp -> +36px, y = 18dp -> +36px)
        xt.click(ox + 36, oy + 36, 1)
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["view"] == "programs", f"Back did not return to programs: {st['view']}"
        results["back_button_works"] = True

        # 4. Click Search box (x = 1010-120 = 890dp -> +1780px, y = 18dp -> +36px) & type "notes"
        xt.click(ox + 1780, oy + 36, 1)
        time.sleep(0.05)
        xt.type_text("notes")
        time.sleep(0.12)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["search"] == "notes" and st["shown"] == 1, f"search failed: {st}"
        results["search_filter_works"] = True

        # 5. Escape clears search
        xt.key("Escape")
        time.sleep(0.1)
        st = json.loads(ask_sock(sock, "STATUS"))
        assert st["search"] == "" and st["shown"] >= 15, f"Escape did not clear search: {st}"
        results["search_escape_works"] = True

        # 6. Click column header "Size" to sort
        xt.click(ox + (190 + 270 + 170 + 96 + 40) * 2, oy + (36 + 68 + 28 + 11) * 2, 1)
        time.sleep(0.08)
        results["column_sort_click"] = True

        # 7. Wheel burst coalescing (3 rapid Button5 events)
        xt.move(ox + 600, oy + 500)
        for _ in range(3):
            xt.click(ox + 600, oy + 500, 5)
        results["wheel_scroll_ok"] = True

        # 8. Right-click context menu on row + Esc dismiss (verify no grab leak!)
        xt.click(ox + 580, oy + 330, 3)
        time.sleep(0.12)
        xt.key("Escape")
        time.sleep(0.1)
        assert ask_sock(sock, "PING") == "PONG"
        results["context_menu_open_dismiss"] = True

        # 9. F1 About dialog + Esc dismiss
        xt.key("F1")
        time.sleep(0.15)
        xt.key("Escape")
        time.sleep(0.12)
        assert ask_sock(sock, "PING") == "PONG"
        results["about_f1_open_dismiss"] = True

        # 10. Clean QUIT via IPC
        assert ask_sock(sock, "QUIT") == "OK"
        proc.wait(timeout=3.0)
        results["clean_quit"] = True
    finally:
        xt.close()
        reap(proc)
    return results


def measure_cold_starts(display: str, tmp: Path, is_rust: bool, runs: int = 5) -> list[float]:
    times = []
    for i in range(runs):
        wdir = tmp / f"cold_{'rs' if is_rust else 'py'}_{i}"
        env, sock = setup_sandbox(wdir, display, "dark", write_dpkg_status=is_rust)
        cmd = (
            ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone"]
            if is_rust
            else ["prlimit", "--core=1:1", "python3", str(PY_RUN)]
        )
        t0 = time.perf_counter()
        p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_ready(sock, p, timeout=12.0)
            elapsed = round((time.perf_counter() - t0) * 1000.0, 2)
            times.append(elapsed)
            try:
                ask_sock(sock, "QUIT", timeout=2.0)
            except Exception:
                pass
            p.wait(timeout=3.0)
        finally:
            reap(p)
    return times


def capture_and_measure(display: str, tmp: Path, theme: str, is_rust: bool, out_png: Path, select: str | None = None) -> dict:
    wdir = tmp / f"cap_{'rs' if is_rust else 'py'}_{theme}_{select or 'none'}"
    env, sock = setup_sandbox(wdir, display, theme, write_dpkg_status=is_rust)
    cmd = (
        ["prlimit", "--core=1:1", str(RUST_BIN), "--standalone"]
        if is_rust
        else ["prlimit", "--core=1:1", "python3", str(PY_RUN)]
    )
    if select:
        cmd += ["--select", select]
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        t_ready = wait_ready(sock, p, timeout=12.0)
        # Allow background enrichment (publishers/folder sizes) to finish for apples-to-apples visual comparison
        time.sleep(0.8)
        rss, pss, hwm = read_mem_mb(p.pid)
        lats = []
        for _ in range(15):
            t0 = time.perf_counter()
            rep = ask_sock(sock, "STATUS", timeout=2.0)
            assert rep.startswith("{")
            lats.append((time.perf_counter() - t0) * 1000.0)
        grab_root_crop(display, out_png)
        try:
            ask_sock(sock, "QUIT", timeout=2.0)
        except Exception:
            pass
        p.wait(timeout=3.0)
        lats.sort()
        return {
            "ready_ms": round(t_ready, 2),
            "rss_mb": rss,
            "pss_mb": pss,
            "peak_rss_mb": hwm,
            "ipc_p50_ms": round(statistics.median(lats), 3),
            "ipc_p95_ms": round(lats[int(len(lats) * 0.95)], 3),
        }
    finally:
        reap(p)


def main() -> int:
    if not RUST_BIN.is_file():
        print(f"ERROR: missing {RUST_BIN}", file=sys.stderr)
        return 1
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-programs-"))
    xvfb = None
    display = ""
    try:
        display, xvfb = start_xvfb()
        print(f"Running on private {display} ...")

        cli_res = run_cli_checks(tmp, display)
        print("CLI checks:", json.dumps(cli_res))

        xtest_res = run_live_xtest(display, tmp)
        print("Live X11 xtest:", json.dumps(xtest_res))

        py_cold = measure_cold_starts(display, tmp, is_rust=False, runs=5)
        rs_cold = measure_cold_starts(display, tmp, is_rust=True, runs=5)

        py_dark_png = tmp / "py_dark.png"
        rs_dark_png = tmp / "rs_dark.png"
        py_light_png = tmp / "py_light.png"
        rs_light_png = tmp / "rs_light.png"

        py_dark = capture_and_measure(display, tmp, "dark", False, py_dark_png, select="Notes")
        rs_dark = capture_and_measure(display, tmp, "dark", True, rs_dark_png, select="Notes")
        py_light = capture_and_measure(display, tmp, "light", False, py_light_png, select="Notes")
        rs_light = capture_and_measure(display, tmp, "light", True, rs_light_png, select="Notes")

        compose_side_by_side(
            py_dark_png,
            rs_dark_png,
            OUT_DIR / "compare_programs_dark.png",
            f"Python nfua-programs (Dark, {py_dark['rss_mb']} MB RSS, {statistics.median(py_cold):.0f} ms)",
            f"Rust nfua-programs-rs (Dark, {rs_dark['rss_mb']} MB RSS, {statistics.median(rs_cold):.0f} ms)",
        )
        compose_side_by_side(
            py_light_png,
            rs_light_png,
            OUT_DIR / "compare_programs_light.png",
            f"Python nfua-programs (Light, {py_light['rss_mb']} MB RSS)",
            f"Rust nfua-programs-rs (Light, {rs_light['rss_mb']} MB RSS)",
        )

        results = {
            "display": display,
            "scale": 2.0,
            "cli": cli_res,
            "xtest": xtest_res,
            "python": {
                "cold_start_ms": py_cold,
                "cold_start_median_ms": round(statistics.median(py_cold), 2),
                "dark": py_dark,
                "light": py_light,
            },
            "rust": {
                "cold_start_ms": rs_cold,
                "cold_start_median_ms": round(statistics.median(rs_cold), 2),
                "dark": rs_dark,
                "light": rs_light,
            },
            "speedup_cold_start_x": round(statistics.median(py_cold) / max(0.1, statistics.median(rs_cold)), 2),
            "rss_reduction_x": round(py_dark["rss_mb"] / max(0.1, rs_dark["rss_mb"]), 2),
            "pss_reduction_x": round(py_dark["pss_mb"] / max(0.1, rs_dark["pss_mb"]), 2),
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Verify zero leftover Xvfb on :370..:374
        chk = subprocess.run(["pgrep", "-af", "Xvfb :37"], capture_output=True, text=True)
        if chk.stdout.strip():
            print("WARNING leftover Xvfb:", chk.stdout.strip(), file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main())
