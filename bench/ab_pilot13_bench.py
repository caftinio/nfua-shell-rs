#!/usr/bin/env python3
"""Pilot #13 A/B Benchmark: App Store & Boot-to-Login Pack (nfua-install-rs + nfua-greeter-rs).

Strictly isolated on private 4K Xvfb (:120..:199) + temp HOME/XDG_RUNTIME_DIR + prlimit --core=1:1.
Never touches live LightDM or host APT/Flatpak!
Saves:
  - bench/out/pilot13/pilot13_app_installer.png
  - bench/out/pilot13/pilot13_greeter.png
  - bench/out/pilot13/results.json
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

LAB_ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = LAB_ROOT / "bench" / "out" / "pilot13"
REL = LAB_ROOT / "target" / "release"
REAL_ICONS = Path.home() / ".local" / "share" / "icons"
WP_CANDIDATES = [
    Path.home() / "Claude" / "nfua-desktop" / "assets" / "nfua-midnight-silk-4k.png",
    Path.home() / "Pictures" / "Wallpapers" / "nfua-midnight-silk-4k.png",
]


def pick_free_display(lo: int = 120, hi: int = 199) -> str:
    for d in range(lo, hi + 1):
        if not Path(f"/tmp/.X{d}-lock").exists() and not Path(f"/tmp/.X11-unix/X{d}").exists():
            return f":{d}"
    raise RuntimeError("no free display")


def reap(p: subprocess.Popen | None) -> None:
    if p is None:
        return
    try:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=2.0)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait(timeout=2.0)
    except Exception:
        pass


def mem_mb(pid: int) -> tuple[float, float]:
    rss = pss = 0.0
    try:
        for ln in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if ln.startswith("Rss:"):
                rss = int(ln.split()[1]) / 1024.0
            elif ln.startswith("Pss:"):
                pss = int(ln.split()[1]) / 1024.0
    except Exception:
        pass
    return round(rss, 2), round(pss, 2)


def font_b(sz: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for p in (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ):
        if Path(p).is_file():
            return ImageFont.truetype(p, sz)
    return ImageFont.load_default()


def add_banner(src: Path, dst: Path, title: str) -> None:
    im = Image.open(src).convert("RGB")
    im2 = im.resize((im.width // 2, im.height // 2), Image.Resampling.LANCZOS)
    c = Image.new("RGB", (im2.width + 40, im2.height + 64), (16, 18, 24))
    dr = ImageDraw.Draw(c)
    dr.text((20, 16), title, fill=(103, 232, 249), font=font_b(17))
    c.paste(im2, (20, 48))
    c.save(dst)


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-p13-"))
    disp = pick_free_display()
    xvfb = None
    procs: list[subprocess.Popen] = []

    try:
        xvfb = subprocess.Popen(
            ["prlimit", "--core=1:1", "Xvfb", disp, "-screen", "0", "3840x2160x24", "-dpi", "192", "-nolisten", "tcp"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        t0 = time.monotonic()
        while not Path(f"/tmp/.X11-unix/X{disp[1:]}").exists():
            if time.monotonic() - t0 > 5.0:
                raise RuntimeError("Xvfb timeout")
            time.sleep(0.02)

        home = tmp / "home"
        rt = tmp / "rt"
        for d in (home / ".config/nfua/shell", rt):
            d.mkdir(parents=True, exist_ok=True)
        os.chmod(rt, 0o700)
        (home / ".config/nfua/shell/theme.json").write_text(
            json.dumps({"shell": "dark", "apps": "dark", "accent": "#0078d7"})
        )
        (home / ".config/nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "on"}))

        icon_dirs = ([str(REAL_ICONS)] if REAL_ICONS.is_dir() else []) + ["/usr/share/icons", "/usr/share/pixmaps"]
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": disp,
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "XDG_RUNTIME_DIR": str(rt),
            "NFUA_ICON_DIRS": ":".join(icon_dirs),
            "QT_SCREEN_SCALE_FACTORS": "2",
            "QT_NO_XDG_DESKTOP_PORTAL": "1",
        }

        # 1. nfua-install-rs
        inst_bin = REL / "nfua-install-rs"
        inst_raw = tmp / "install.png"
        inst_j = json.loads(
            subprocess.check_output(["prlimit", "--core=1:1", str(inst_bin), "--shot", str(inst_raw)], env=env).decode()
        )
        dry_j = json.loads(
            subprocess.check_output(["prlimit", "--core=1:1", str(inst_bin), "--dry-run", "mpv"], env=env).decode()
        )
        p_i = subprocess.Popen(
            ["prlimit", "--core=1:1", str(inst_bin)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_i)
        time.sleep(0.3)
        inst_rss, inst_pss = mem_mb(p_i.pid)
        reap(p_i)
        add_banner(
            inst_raw,
            OUT_DIR / "pilot13_app_installer.png",
            f"nfua-install-rs (0 MB idle | Active {inst_rss} MB RSS / {inst_pss} MB PSS | mmap dpkg {inst_j['dpkg_count']} pkgs in {inst_j['dpkg_scan_ms']} ms)",
        )

        # 2. nfua-greeter-rs (strictly standalone --test-mode on private Xvfb!)
        gr_bin = REL / "nfua-greeter-rs"
        gr_raw = tmp / "greeter.png"
        wp_args = []
        for c in WP_CANDIDATES:
            if c.is_file():
                wp_args = ["--wallpaper", str(c)]
                break
        gr_j = json.loads(
            subprocess.check_output(
                ["prlimit", "--core=1:1", str(gr_bin), "--test-mode", "--user", "NFUA User", *wp_args, "--shot", str(gr_raw)],
                env=env,
            ).decode()
        )
        p_g = subprocess.Popen(
            ["prlimit", "--core=1:1", str(gr_bin), "--test-mode", "--user", "NFUA User", *wp_args],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(p_g)
        time.sleep(0.3)
        gr_rss, gr_pss = mem_mb(p_g.pid)
        reap(p_g)
        add_banner(
            gr_raw,
            OUT_DIR / "pilot13_greeter.png",
            f"nfua-greeter-rs LightDM Login Greeter (Active {gr_rss} MB RSS / {gr_pss} MB PSS | Strict 90-deg Cyan+Gold 3x3 Emblem)",
        )

        results = {
            "nfua-install-rs": {
                "binary_kb": round(inst_bin.stat().st_size / 1024.0, 1),
                "idle_rss_mb": 0.0,
                "active_rss_mb": inst_rss,
                "active_pss_mb": inst_pss,
                "open_ms": inst_j["open_ms"],
                "dpkg_scan_ms": inst_j["dpkg_scan_ms"],
                "dpkg_count": inst_j["dpkg_count"],
                "dry_run_ok": dry_j["ok"],
            },
            "nfua-greeter-rs": {
                "binary_kb": round(gr_bin.stat().st_size / 1024.0, 1),
                "idle_rss_mb": 0.0,
                "active_rss_mb": gr_rss,
                "active_pss_mb": gr_pss,
                "open_ms": gr_j["open_ms"],
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(json.dumps(results, indent=2))
        return 0
    finally:
        for p in procs:
            reap(p)
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
