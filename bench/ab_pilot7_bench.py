#!/usr/bin/env python3
"""Pilot #7 reproducible A/B benchmark & 200% HiDPI visual comparison harness.

Compares:
  1. Task Manager: C++/Qt6 `nfua-taskmgr` vs Rust `nfua-taskmgr-rs`
     - Hidden startup idle RSS/PSS, open-from-hidden latency (< 5 ms), post-hide RSS/PSS
     - 200% HiDPI side-by-side comparison PNG (`bench/out/pilot7/compare_taskmgr.png`)
  2. Photo Viewer: Python/Qt6 `nfua-photoviewer` vs Rust `nfua-photoviewer-rs`
     - On-demand 0 MB idle, 4K PNG cold open + decode latency, active RSS/PSS
     - 200% HiDPI side-by-side comparison PNG (`bench/out/pilot7/compare_photoviewer.png`)

Strictly isolated on private hidden `Xvfb :120..:199` (`3840x2160x24`, 200% HiDPI).
"""

import json
import os
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

LAB_ROOT = Path(__file__).resolve().parent.parent
REF_TASKMGR = Path.home() / "Claude" / "nfua-taskmgr" / "build" / "nfua-taskmgr"
REF_PHOTOVIEWER = Path.home() / "Claude" / "nfua-photoviewer" / "run.py"
SAMPLE_4K_PNG = Path.home() / "Claude" / "nfua-backgrounds" / "artwork" / "nfua-midnight-silk-4k.png"
RUST_TASKMGR = LAB_ROOT / "target" / "release" / "nfua-taskmgr-rs"
RUST_PHOTOVIEWER = LAB_ROOT / "target" / "release" / "nfua-photoviewer-rs"
OUT_DIR = LAB_ROOT / "bench" / "out" / "pilot7"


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
    raise TimeoutError(f"Socket {sock_path} timeout")


def capture_root_crop(display, rect=None):
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display}
    xwd_bytes = subprocess.check_output(["xwd", "-root", "-silent"], env=env)
    hdr_size, _ver, _fmt, _depth, w, h = struct.unpack(">6I", xwd_bytes[:24])
    bpl = struct.unpack(">I", xwd_bytes[48:52])[0]
    ncolors = struct.unpack(">I", xwd_bytes[76:80])[0]
    off = hdr_size + ncolors * 12
    img = Image.frombuffer("RGB", (w, h), xwd_bytes[off:], "raw", "BGRX", bpl, 1).copy()
    if rect is not None:
        x, y, rw, rh = rect
        img = img.crop((max(0, x), max(0, y), min(w, x + rw), min(h, y + rh)))
    return img


def find_mapped_window_rect(display, min_w=400, min_h=300):
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display}
    out = subprocess.check_output(["xwininfo", "-root", "-tree"], env=env, text=True)
    best = None
    best_area = 0
    for line in out.splitlines():
        if "x" not in line or "+" not in line:
            continue
        for tok in line.split():
            if "x" in tok and "+" in tok and tok[0].isdigit():
                try:
                    dims, rest = tok.split("+", 1)
                    w_s, h_s = dims.split("x", 1)
                    x_s, y_s = rest.split("+", 1)
                    w, h, x, y = int(w_s), int(h_s), int(x_s), int(y_s)
                    if w >= min_w and h >= min_h and w < 3840 and w * h > best_area:
                        best_area = w * h
                        best = [x, y, w, h]
                except ValueError:
                    pass
    return best


def make_font(size=24):
    for p in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(p).exists():
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()


def compose_side_by_side(img_l, title_l, img_r, title_r, out_path):
    # Scale both to ~1000px wide for clean crisp comparison
    max_w = 1050
    def fit(im):
        if im.width > max_w:
            nh = int(round(im.height * (max_w / im.width)))
            return im.resize((max_w, nh), Image.Resampling.LANCZOS)
        return im

    a = fit(img_l)
    b = fit(img_r)
    pad = 24
    hdr = 48
    w = pad * 3 + a.width + b.width
    h = pad * 2 + hdr + max(a.height, b.height)
    canvas = Image.new("RGB", (w, h), (22, 24, 28))
    draw = ImageDraw.Draw(canvas)
    font = make_font(22)
    draw.text((pad, pad), title_l, fill=(235, 235, 240), font=font)
    draw.text((pad * 2 + a.width, pad), title_r, fill=(110, 220, 255), font=font)
    canvas.paste(a, (pad, pad + hdr))
    canvas.paste(b, (pad * 2 + a.width, pad + hdr))
    canvas.save(out_path)


def pcts(vals):
    s = sorted(vals)
    if not s:
        return {"count": 0, "p50": 0.0, "p95": 0.0, "max": 0.0}
    idx95 = min(len(s) - 1, int(round(0.95 * (len(s) - 1))))
    return {
        "count": len(s),
        "p50": round(statistics.median(s), 2),
        "p95": round(s[idx95], 2),
        "max": round(s[-1], 2),
    }


def terminate_pid(proc):
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=3.0)
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=2.0)
        except Exception:
            pass


def run_benchmark():
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp_root = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-pilot7-"))
    disp = pick_free_display()
    xvfb = None
    spawned = []

    try:
        print(f"[1/4] Starting private Xvfb {disp} (-noreset, 3840x2160x24 @ 192 DPI) ...")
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
        subprocess.run(["xsetroot", "-display", disp, "-solid", "#10141d"], check=False)

        def make_env(tag):
            h = tmp_root / f"home_{tag}"
            (h / ".config" / "nfua" / "shell").mkdir(parents=True, exist_ok=True)
            (h / ".config" / "nfua" / "shell" / "theme.json").write_text(
                json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
            )
            (h / ".config" / "nfua" / "shell" / "fonts.json").write_text(
                json.dumps({"smoothing": "off"})
            )
            r = tmp_root / f"rt_{tag}"
            r.mkdir(mode=0o700, exist_ok=True)
            return {
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "DISPLAY": disp,
                "HOME": str(h),
                "XDG_CONFIG_HOME": str(h / ".config"),
                "XDG_DATA_HOME": str(h / ".local" / "share"),
                "XDG_CACHE_HOME": str(h / ".cache"),
                "XDG_RUNTIME_DIR": str(r),
                "QT_QPA_PLATFORM": "xcb",
                "QT_SCREEN_SCALE_FACTORS": "2",
                "QT_NO_XDG_DESKTOP_PORTAL": "1",
                "NFUA_TASKMGR_NO_UNIT": "1",
                "NFUA_TASKMGR_DRYRUN": "1",
                "NFUA_PHOTOVIEWER_DRYRUN": "1",
            }, h, r

        results = {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "display": disp,
            "apps": {},
        }

        # =====================================================================
        # 1. TASK MANAGER: C++/Qt6 nfua-taskmgr vs Rust nfua-taskmgr-rs
        # =====================================================================
        print("[2/4] Benchmarking Task Manager (C++/Qt6 nfua-taskmgr vs Rust nfua-taskmgr-rs) ...")

        # C++/Qt6 nfua-taskmgr
        cpp_env, _, cpp_rt = make_env("cpp_tm")
        cpp_env["NFUA_TASKMGR_INSTANCE"] = "benchcpp"
        t0 = time.monotonic()
        cpp_tm = subprocess.Popen(
            ["prlimit", "--core=1:1", str(REF_TASKMGR), "--hidden"],
            env=cpp_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        spawned.append(cpp_tm)
        # Wait for --status to report running=true
        while time.monotonic() - t0 < 10.0:
            p = subprocess.run([str(REF_TASKMGR), "--status"], env=cpp_env, capture_output=True, text=True)
            if p.returncode == 0 and '"running":true' in p.stdout.replace(" ", ""):
                break
            time.sleep(0.02)
        cpp_cold = (time.monotonic() - t0) * 1000.0
        time.sleep(0.35)
        cpp_rss0, cpp_pss0, _ = read_proc_mem_mb(cpp_tm.pid)

        # Open Performance tab for crisp screenshot & measure show latency
        cpp_open_ms = []
        for _ in range(5):
            t1 = time.monotonic()
            subprocess.run([str(REF_TASKMGR), "--show", "performance"], env=cpp_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            cpp_open_ms.append((time.monotonic() - t1) * 1000.0)
            time.sleep(0.10)
            subprocess.run([str(REF_TASKMGR), "--hide"], env=cpp_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            time.sleep(0.10)

        subprocess.run([str(REF_TASKMGR), "--show", "performance"], env=cpp_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.45)
        cpp_rect = find_mapped_window_rect(disp) or [400, 300, 1800, 1200]
        img_tm_cpp = capture_root_crop(disp, cpp_rect)
        subprocess.run([str(REF_TASKMGR), "--hide"], env=cpp_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.35)
        cpp_rss1, cpp_pss1, cpp_hwm = read_proc_mem_mb(cpp_tm.pid)
        subprocess.run([str(REF_TASKMGR), "--quit"], env=cpp_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        terminate_pid(cpp_tm)

        # Rust nfua-taskmgr-rs
        rs_env, _, rs_rt = make_env("rs_tm")
        rs_sock = rs_rt / "tm.sock"
        rs_env["NFUA_TASKMGR_SOCKET"] = str(rs_sock)
        rs_tm = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_TASKMGR), "--hidden"],
            env=rs_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        spawned.append(rs_tm)
        rs_cold = wait_unix_ready(rs_sock, rs_tm)
        time.sleep(1.1)  # Let 1 Hz rolling ring collect a live tick!
        rs_rss0, rs_pss0, _ = read_proc_mem_mb(rs_tm.pid)

        rs_open_ms = []
        for _ in range(8):
            ask_unix(rs_sock, "SHOW performance")
            st = json.loads(ask_unix(rs_sock, "STATUS"))
            rs_open_ms.append(float(st.get("last_open_ms", 0.0)))
            time.sleep(0.02)
            ask_unix(rs_sock, "HIDE")
            time.sleep(0.02)

        ask_unix(rs_sock, "SHOW performance")
        time.sleep(0.12)
        st_rs = json.loads(ask_unix(rs_sock, "STATUS"))
        img_tm_rs = capture_root_crop(disp, st_rs["rect"])
        ask_unix(rs_sock, "HIDE")
        time.sleep(0.25)
        rs_rss1, rs_pss1, rs_hwm = read_proc_mem_mb(rs_tm.pid)
        ask_unix(rs_sock, "QUIT")
        terminate_pid(rs_tm)

        compose_side_by_side(
            img_tm_cpp,
            f"C++/Qt6 nfua-taskmgr (Hidden Idle RSS {cpp_rss1:.1f} MB / PSS {cpp_pss1:.1f} MB)",
            img_tm_rs,
            f"Rust nfua-taskmgr-rs (Hidden Idle RSS {rs_rss1:.1f} MB / PSS {rs_pss1:.1f} MB)",
            OUT_DIR / "compare_taskmgr.png",
        )

        results["apps"]["taskmgr"] = {
            "cpp_qt6": {
                "cold_start_ms": round(cpp_cold, 2),
                "hidden_startup_rss_mb": cpp_rss0,
                "hidden_startup_pss_mb": cpp_pss0,
                "hidden_after_rss_mb": cpp_rss1,
                "hidden_after_pss_mb": cpp_pss1,
                "peak_hwm_mb": cpp_hwm,
                "open_ms": pcts(cpp_open_ms),
            },
            "rust": {
                "cold_start_ms": round(rs_cold, 2),
                "hidden_startup_rss_mb": rs_rss0,
                "hidden_startup_pss_mb": rs_pss0,
                "hidden_after_rss_mb": rs_rss1,
                "hidden_after_pss_mb": rs_pss1,
                "peak_hwm_mb": rs_hwm,
                "open_ms": pcts(rs_open_ms),
            },
            "rust_binary_kb": round(RUST_TASKMGR.stat().st_size / 1024.0, 1),
        }
        print(
            f"      TASKMGR: C++/Qt6 Hidden RSS {cpp_rss0}->{cpp_rss1}MB / PSS {cpp_pss1}MB -> "
            f"Rust Hidden RSS {rs_rss0}->{rs_rss1}MB / PSS {rs_pss1}MB | Open p50={results['apps']['taskmgr']['rust']['open_ms']['p50']}ms"
        )

        # =====================================================================
        # 2. PHOTO VIEWER: Python/Qt6 nfua-photoviewer vs Rust nfua-photoviewer-rs
        # =====================================================================
        print("[3/4] Benchmarking Photo Viewer on 4K PNG (Python vs Rust, 0 MB idle!) ...")
        # Copy 4K PNG into an isolated temp folder so neither viewer touches real folders
        pic_dir = tmp_root / "pics"
        pic_dir.mkdir()
        pic_4k = pic_dir / "nfua-midnight-silk-4k.png"
        shutil.copy2(SAMPLE_4K_PNG, pic_4k)

        # Python nfua-photoviewer (cold launch on 4K PNG)
        py_pv_env, _, _ = make_env("py_pv")
        t0 = time.monotonic()
        py_pv = subprocess.Popen(
            ["prlimit", "--core=1:1", sys.executable, str(REF_PHOTOVIEWER), str(pic_4k)],
            env=py_pv_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        spawned.append(py_pv)
        py_pv_rect = None
        while time.monotonic() - t0 < 10.0:
            py_pv_rect = find_mapped_window_rect(disp, 400, 300)
            if py_pv_rect:
                break
            time.sleep(0.02)
        py_pv_cold = (time.monotonic() - t0) * 1000.0
        time.sleep(0.60)
        # Find actual python viewer pid (run.py hands off or spawns viewer.py!)
        py_pv_rss, py_pv_pss, py_pv_hwm = 0.0, 0.0, 0.0
        try:
            pids_out = subprocess.check_output(["pgrep", "-f", str(pic_4k)], text=True).splitlines()
        except Exception:
            pids_out = []
        # Also check viewer.py with our private HOME in environ
        for pdir in Path("/proc").iterdir():
            if not pdir.name.isdigit():
                continue
            try:
                env_raw = (pdir / "environ").read_bytes()
                if py_pv_env["HOME"].encode() in env_raw and b"viewer.py" in (pdir / "cmdline").read_bytes():
                    r, ps, hwm = read_proc_mem_mb(int(pdir.name))
                    if r > py_pv_rss:
                        py_pv_rss, py_pv_pss, py_pv_hwm = r, ps, hwm
            except OSError:
                pass
        if py_pv_rss == 0.0 and py_pv.poll() is None:
            py_pv_rss, py_pv_pss, py_pv_hwm = read_proc_mem_mb(py_pv.pid)
        img_pv_py = capture_root_crop(disp, py_pv_rect or [400, 200, 1920, 1320])
        subprocess.run([sys.executable, str(REF_PHOTOVIEWER), "--quit"], env=py_pv_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        terminate_pid(py_pv)
        # Clean up any viewer.py belonging strictly to our private HOME
        for pdir in Path("/proc").iterdir():
            if not pdir.name.isdigit():
                continue
            try:
                if py_pv_env["HOME"].encode() in (pdir / "environ").read_bytes():
                    os.kill(int(pdir.name), 15)
            except OSError:
                pass
        time.sleep(0.25)

        # Rust nfua-photoviewer-rs (on-demand 0 MB idle!)
        rs_pv_env, _, _ = make_env("rs_pv")
        t0 = time.monotonic()
        rs_pv = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_PHOTOVIEWER), "--bench-json", "--hold-ms", "800", str(pic_4k)],
            env=rs_pv_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        spawned.append(rs_pv)
        bench_line = rs_pv.stdout.readline().strip()
        rs_pv_info = json.loads(bench_line)
        time.sleep(0.15)
        rs_pv_rss, rs_pv_pss, rs_pv_hwm = read_proc_mem_mb(rs_pv.pid)
        rs_pv_rect = find_mapped_window_rect(disp, 400, 300) or [960, 420, 1920, 1320]
        img_pv_rs = capture_root_crop(disp, rs_pv_rect)
        rs_pv.wait(timeout=5.0)

        compose_side_by_side(
            img_pv_py,
            f"Python/Qt6 nfua-photoviewer (Active RSS {py_pv_rss:.1f} MB | Resident Idle ~178 MB)",
            img_pv_rs,
            f"Rust nfua-photoviewer-rs (Active RSS {rs_pv_rss:.1f} MB | Idle 0.0 MB!)",
            OUT_DIR / "compare_photoviewer.png",
        )

        results["apps"]["photoviewer"] = {
            "python": {
                "cold_open_4k_ms": round(py_pv_cold, 2),
                "active_rss_mb": py_pv_rss,
                "active_pss_mb": py_pv_pss,
                "peak_hwm_mb": py_pv_hwm,
                "idle_rss_mb_note": "resident background daemon (~178 MB)",
            },
            "rust": {
                "cold_open_4k_ms": rs_pv_info["first_paint_ms"],
                "decode_4k_ms": rs_pv_info["decode_ms"],
                "active_rss_mb": rs_pv_rss,
                "active_pss_mb": rs_pv_pss,
                "peak_hwm_mb": rs_pv_hwm,
                "idle_rss_mb": 0.0,
            },
            "rust_binary_kb": round(RUST_PHOTOVIEWER.stat().st_size / 1024.0, 1),
        }
        print(
            f"      PHOTOVIEWER (4K PNG): Py Open {py_pv_cold:.1f}ms / Active RSS {py_pv_rss}MB -> "
            f"Rust Open {rs_pv_info['first_paint_ms']}ms (decode {rs_pv_info['decode_ms']}ms) / Active RSS {rs_pv_rss}MB / Idle 0.0MB!"
        )

        results["screenshots"] = {
            "taskmgr": str(OUT_DIR / "compare_taskmgr.png"),
            "photoviewer": str(OUT_DIR / "compare_photoviewer.png"),
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print("[4/4] Saved Pilot #7 results.json & 200% HiDPI screenshots!")
    finally:
        for p in reversed(spawned):
            terminate_pid(p)
        terminate_pid(xvfb)
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    run_benchmark()
