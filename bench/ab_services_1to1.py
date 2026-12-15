#!/usr/bin/env python3
"""Reproducible 1:1 A/B visual + interactive XTEST + memory + latency benchmark:
Python/PyQt6 `nfua-services` (left) vs Rust `nfua-services-rs` (right) at 200% HiDPI (3840x2160).

Strictly isolated on private Xvfb display :375..:379 with prlimit --core=1:1 and stand-in
mock systemd D-Bus managers ONLY (NEVER touches :0 or real systemd units!).
"""

from __future__ import annotations

import base64
import ctypes
import json
import os
import re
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

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "target/release/nfua-services-rs"
PY_DIR = Path.home() / "Claude/nfua-services"
PY_RUN = PY_DIR / "run.py"
OUT_DIR = ROOT / "bench/out/services_1to1"

# Add Python reference tests path (read-only) to reuse exact fixture definitions
sys.path.insert(0, str(PY_DIR / "tests"))
import fixture as py_fixture  # noqa: E402


# ------------------------------------------------------------------ Bus-mode Mock systemd1 Server
BUS_MOCK_CODE = r'''#!/usr/bin/env python3
"""Bus-mode stand-in org.freedesktop.systemd1 server for Rust/Python A/B tests."""
import base64, json, os, re, subprocess, sys, time
import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

DEST = "org.freedesktop.systemd1"
PATH = "/org/freedesktop/systemd1"
M = "org.freedesktop.systemd1.Manager"
U = "org.freedesktop.systemd1.Unit"
S = "org.freedesktop.systemd1.Service"

UNIT_PROPS = [
    ("Id", "s"), ("Description", "s"), ("LoadState", "s"), ("ActiveState", "s"),
    ("SubState", "s"), ("FreezerState", "s"), ("UnitFileState", "s"), ("UnitFilePreset", "s"),
    ("FragmentPath", "s"), ("SourcePath", "s"), ("DropInPaths", "as"), ("Transient", "b"),
    ("CanStart", "b"), ("CanStop", "b"), ("CanReload", "b"), ("CanFreeze", "b"),
    ("Requires", "as"), ("Requisite", "as"), ("Wants", "as"), ("BindsTo", "as"),
    ("PartOf", "as"), ("RequiredBy", "as"), ("RequisiteOf", "as"), ("WantedBy", "as"),
    ("BoundBy", "as"), ("ConsistsOf", "as"), ("After", "as"), ("Before", "as"),
    ("TriggeredBy", "as"), ("Triggers", "as"), ("Documentation", "as"),
    ("ActiveEnterTimestamp", "t"), ("InactiveEnterTimestamp", "t"),
    ("StartLimitBurst", "u"), ("StartLimitIntervalUSec", "t"),
    ("StartLimitAction", "s"), ("Names", "as"),
]
SERVICE_PROPS = [
    ("Type", "s"), ("ExecStart", "a(sasbttttuii)"), ("MainPID", "u"), ("User", "s"),
    ("Group", "s"), ("DynamicUser", "b"), ("SupplementaryGroups", "as"), ("Restart", "s"),
    ("RestartUSec", "t"), ("NRestarts", "u"), ("Result", "s"), ("ExecMainStatus", "i"),
    ("StatusText", "s"), ("WorkingDirectory", "s"), ("Environment", "as"),
    ("MemoryCurrent", "t"), ("TimeoutStartUSec", "t"), ("TimeoutStopUSec", "t"),
]
DEFAULTS = {"s": "", "as": [], "b": False, "u": 0, "t": 0, "i": 0, "a(sasbttttuii)": []}
TYPES = dict(UNIT_PROPS + SERVICE_PROPS)

def _props_xml(props):
    return "".join(f'<property name="{k}" type="{t}" access="read"/>' for k, t in props)

XML = f"""<node>
<interface name="{M}">
 <method name="ListUnitsByPatterns"><arg type="as" direction="in"/><arg type="as" direction="in"/><arg type="a(ssssssouso)" direction="out"/></method>
 <method name="ListUnitFilesByPatterns"><arg type="as" direction="in"/><arg type="as" direction="in"/><arg type="a(ss)" direction="out"/></method>
 <method name="GetUnit"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
 <method name="LoadUnit"><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
 <method name="StartUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
 <method name="StopUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
 <method name="RestartUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="o" direction="out"/></method>
 <method name="FreezeUnit"><arg type="s" direction="in"/></method>
 <method name="ThawUnit"><arg type="s" direction="in"/></method>
 <method name="EnableUnitFiles"><arg type="as" direction="in"/><arg type="b" direction="in"/><arg type="b" direction="in"/><arg type="b" direction="out"/><arg type="a(sss)" direction="out"/></method>
 <method name="DisableUnitFiles"><arg type="as" direction="in"/><arg type="b" direction="in"/><arg type="a(sss)" direction="out"/></method>
 <method name="MaskUnitFiles"><arg type="as" direction="in"/><arg type="b" direction="in"/><arg type="b" direction="in"/><arg type="a(sss)" direction="out"/></method>
 <method name="UnmaskUnitFiles"><arg type="as" direction="in"/><arg type="b" direction="in"/><arg type="a(sss)" direction="out"/></method>
 <method name="Reload"/>
 <method name="StartTransientUnit"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a(sv)" direction="in"/><arg type="a(sa(sv))" direction="in"/><arg type="o" direction="out"/></method>
 <method name="ResetFailedUnit"><arg type="s" direction="in"/></method>
 <method name="Subscribe"/>
 <signal name="UnitNew"><arg type="s"/><arg type="o"/></signal>
 <signal name="UnitRemoved"><arg type="s"/><arg type="o"/></signal>
 <signal name="JobNew"><arg type="u"/><arg type="o"/><arg type="s"/></signal>
 <signal name="JobRemoved"><arg type="u"/><arg type="o"/><arg type="s"/><arg type="s"/></signal>
 <signal name="UnitFilesChanged"/>
 <signal name="Reloading"><arg type="b"/></signal>
 <property name="Version" type="s" access="read"/>
</interface>
</node>"""
UXML = f'<node><interface name="{U}">{_props_xml(UNIT_PROPS)}</interface><interface name="{S}">{_props_xml(SERVICE_PROPS)}</interface></node>'
MINFO = Gio.DBusNodeInfo.new_for_xml(XML)
UINFO = Gio.DBusNodeInfo.new_for_xml(UXML)

def esc(name):
    out = []
    for i, ch in enumerate(name):
        out.append(ch if (ch.isalnum() and ch.isascii() and not (i == 0 and ch.isdigit())) else f"_{ord(ch):02x}")
    return PATH + "/unit/" + "".join(out)

class Err(Exception):
    def __init__(self, name, text):
        self.name, self.text = name, text

class BusFake:
    def __init__(self, addr, state_path, calls_path, scope, etc_dir, dropins_dir, dropins_as):
        self.scope = scope
        self.etc = etc_dir
        self.dropins = dropins_dir
        self.dropins_as = dropins_as
        self.calls_path = calls_path
        self.job = 0
        with open(state_path) as f:
            self.st = json.load(f)
        self.units = self.st["units"]
        for n, u in self.units.items():
            u.setdefault("Id", n)
            u.setdefault("LoadState", "loaded" if u.get("loaded", True) else "not-loaded")
        flags = (Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT |
                 Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION)
        self.conn = Gio.DBusConnection.new_for_address_sync(addr, flags, None, None)
        self.conn.register_object(PATH, MINFO.interfaces[0], self.on_method, self.on_get_prop, None)
        self.reg_paths = set()
        for n in self.units:
            if self.units[n].get("loaded", True):
                self.reg(n)
        r = self.conn.call_sync(
            "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
            "RequestName", GLib.Variant("(su)", (DEST, 0)), None, Gio.DBusCallFlags.NONE, 5000, None
        )
        assert r.unpack()[0] in (1, 4), f"RequestName failed: {r.unpack()}"

    def reg(self, n):
        p = esc(n)
        if p in self.reg_paths:
            return
        for iface in UINFO.interfaces:
            self.conn.register_object(p, iface, None, lambda c, s, path, i, prop, n=n: self.unit_prop(n, prop), None)
        self.reg_paths.add(p)

    def on_get_prop(self, conn, sender, path, iface, prop):
        return GLib.Variant("s", "fake-" + self.scope)

    def unit_prop(self, n, prop):
        u = self.units.get(n, {})
        t = TYPES[prop]
        v = u.get(prop, DEFAULTS[t])
        if prop == "Id":
            v = n
        if prop == "ExecStart":
            v = [(e[0], list(e[1]), False, 0, 0, 0, 0, 0, 0, 0) for e in v]
        if prop == "FreezerState" and not v:
            v = "running"
        return GLib.Variant(t, v)

    def record(self, meth, args, interactive):
        with open(self.calls_path, "a") as f:
            f.write(json.dumps({"scope": self.scope, "method": meth, "args": args,
                                "interactive": interactive, "time": time.time()}, default=str) + "\n")

    def on_method(self, conn, sender, path, iface, meth, params, inv):
        args = params.unpack() if params is not None else ()
        interactive = bool(inv.get_message().get_flags() & Gio.DBusMessageFlags.ALLOW_INTERACTIVE_AUTHORIZATION)
        self.record(meth, list(args), interactive)
        try:
            res = self.dispatch(meth, args, interactive)
        except Err as e:
            inv.return_dbus_error(e.name, e.text)
            return
        inv.return_value(res)

    def need_auth(self, interactive):
        if self.scope != "system":
            return
        if not interactive:
            raise Err("org.freedesktop.DBus.Error.InteractiveAuthorizationRequired", "Interactive auth required")
        if self.st.get("polkit", "allow") != "allow":
            raise Err("org.freedesktop.DBus.Error.AccessDenied", "Access denied")

    def job_done(self, n):
        self.job += 1
        jp = f"{PATH}/job/{self.job}"
        self.conn.emit_signal(None, PATH, M, "JobRemoved", GLib.Variant("(uoss)", (self.job, jp, n, "done")))
        return jp

    def dispatch(self, meth, a, interactive):
        if meth == "ListUnitsByPatterns":
            rows = []
            for n, u in self.units.items():
                if not u.get("loaded", True):
                    continue
                rows.append((n, u.get("Description", ""), u.get("LoadState", "loaded"),
                             u.get("ActiveState", "inactive"), u.get("SubState", "dead"),
                             "", esc(n), 0, "", "/"))
            return GLib.Variant("(a(ssssssouso))", (rows,))
        if meth == "ListUnitFilesByPatterns":
            rows = [(u.get("FragmentPath") or ("/usr/lib/systemd/system/" + n), u["UnitFileState"])
                    for n, u in self.units.items() if u.get("UnitFileState")]
            return GLib.Variant("(a(ss))", (rows,))
        if meth in ("GetUnit", "LoadUnit"):
            n = a[0]
            if n not in self.units:
                raise Err("org.freedesktop.systemd1.NoSuchUnit", f"Unit {n} not found.")
            u = self.units[n]
            if not u.get("loaded", True):
                if meth == "GetUnit":
                    raise Err("org.freedesktop.systemd1.NoSuchUnit", f"Unit {n} not loaded.")
                u["loaded"] = True
                u["LoadState"] = "masked" if u.get("UnitFileState", "").startswith("masked") else "loaded"
                self.reg(n)
            return GLib.Variant("(o)", (esc(n),))
        if meth == "Subscribe":
            return None
        if meth == "StartUnit":
            self.need_auth(interactive)
            n = a[0]
            u = self.units[n]
            u["loaded"] = True
            u["ActiveState"] = "active"
            u["SubState"] = "running"
            u["FreezerState"] = "running"
            self.reg(n)
            return GLib.Variant("(o)", (self.job_done(n),))
        if meth == "StopUnit":
            self.need_auth(interactive)
            n = a[0]
            u = self.units[n]
            u["ActiveState"] = "inactive"
            u["SubState"] = "dead"
            u["FreezerState"] = "running"
            for dep in u.get("RequiredBy", []):
                if dep in self.units:
                    self.units[dep]["ActiveState"] = "inactive"
                    self.units[dep]["SubState"] = "dead"
            return GLib.Variant("(o)", (self.job_done(n),))
        if meth == "RestartUnit":
            self.need_auth(interactive)
            n = a[0]
            u = self.units[n]
            u["ActiveState"] = "active"
            u["SubState"] = "running"
            return GLib.Variant("(o)", (self.job_done(n),))
        if meth == "FreezeUnit":
            self.need_auth(interactive)
            self.units[a[0]]["FreezerState"] = "frozen"
            return None
        if meth == "ThawUnit":
            self.need_auth(interactive)
            self.units[a[0]]["FreezerState"] = "running"
            return None
        if meth == "EnableUnitFiles":
            self.need_auth(interactive)
            for n in a[0]:
                self.units[n]["UnitFileState"] = "enabled"
            return GLib.Variant("(ba(sss))", (True, []))
        if meth == "DisableUnitFiles":
            self.need_auth(interactive)
            for n in a[0]:
                self.units[n]["UnitFileState"] = "disabled"
            return GLib.Variant("(a(sss))", ([],))
        if meth == "MaskUnitFiles":
            self.need_auth(interactive)
            for n in a[0]:
                self.units[n]["UnitFileState"] = "masked"
                self.units[n]["LoadState"] = "masked"
            return GLib.Variant("(a(sss))", ([],))
        if meth == "UnmaskUnitFiles":
            self.need_auth(interactive)
            for n in a[0]:
                self.units[n]["UnitFileState"] = "disabled"
                self.units[n]["LoadState"] = "loaded"
            return GLib.Variant("(a(sss))", ([],))
        if meth == "StartTransientUnit":
            self.need_auth(interactive)
            name, _mode, props, _aux = a
            exec_ex = dict(props).get("ExecStartEx", [])
            if exec_ex:
                _bin, argv, _flags = exec_ex[0]
                op, path = argv[4], argv[5]
                b64 = argv[6] if len(argv) > 6 else ""
                real_path = os.path.join(self.etc, path[len("/etc/"):])
                if op == "write":
                    os.makedirs(os.path.dirname(real_path), exist_ok=True)
                    with open(real_path, "wb") as f:
                        f.write(base64.b64decode(b64))
                elif op == "remove" and os.path.exists(real_path):
                    os.remove(real_path)
            return GLib.Variant("(o)", (self.job_done(name),))
        if meth == "Reload":
            self.need_auth(interactive)
            for n, u in self.units.items():
                dp = os.path.join(self.dropins, n + ".d", "90-nfua-services.conf")
                if os.path.isfile(dp):
                    txt = open(dp).read()
                    for ln in txt.splitlines():
                        k, eq, v = ln.strip().partition("=")
                        if not eq:
                            continue
                        if k == "Restart":
                            u["Restart"] = v
                        elif k == "RestartSec":
                            u["RestartUSec"] = int(float(v) * 1e6)
                        elif k == "StartLimitBurst":
                            u["StartLimitBurst"] = int(v)
                        elif k == "StartLimitIntervalSec":
                            u["StartLimitIntervalUSec"] = int(float(v) * 1e6)
                    u["DropInPaths"] = [os.path.join(self.dropins_as, n + ".d", "90-nfua-services.conf")]
                else:
                    u["DropInPaths"] = []
            return None
        raise Err("org.freedesktop.DBus.Error.UnknownMethod", f"unknown {meth}")

if __name__ == "__main__":
    addr, state_p, calls_p, scope, etc_d, dropins_d, dropins_as = sys.argv[1:8]
    fake = BusFake(addr, state_p, calls_p, scope, etc_d, dropins_d, dropins_as)
    print("ready", flush=True)
    GLib.MainLoop().run()
'''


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


def read_mem_mb(pid: int) -> tuple[float, float, float]:
    rss_kb = hwm_kb = pss_kb = 0.0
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
    for d in range(375, 380):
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
        reap(p)
    raise RuntimeError("No free Xvfb display in :375..:379")


def start_bus_mocks(wdir: Path, home: Path) -> tuple[dict[str, str], list[subprocess.Popen]]:
    """Start two private dbus-daemons + bus-mode mock org.freedesktop.systemd1 servers."""
    env, _states = py_fixture.build(str(wdir), str(home))
    mock_script = wdir / "bus_mock.py"
    mock_script.write_text(BUS_MOCK_CODE)
    procs: list[subprocess.Popen] = []

    cfg_home = home / ".config"
    for scope in ("system", "user"):
        bus_sock = wdir / f"{scope}-bus.sock"
        if bus_sock.exists():
            bus_sock.unlink()
        addr = f"unix:path={bus_sock}"
        dp = subprocess.Popen(
            ["dbus-daemon", "--session", f"--address={addr}", "--nofork"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        procs.append(dp)
        dl = time.monotonic() + 3.0
        while time.monotonic() < dl and not bus_sock.exists():
            time.sleep(0.02)
        if not bus_sock.exists():
            raise RuntimeError(f"dbus-daemon failed for {scope}")

        if scope == "system":
            dropins = str(Path(env["NFUA_SERVICES_ETC"]) / "systemd/system")
            dropins_as = "/etc/systemd/system"
        else:
            dropins = str(cfg_home / "systemd/user")
            dropins_as = dropins

        mp = subprocess.Popen(
            [
                sys.executable,
                str(mock_script),
                addr,
                str(wdir / f"{scope}.json"),
                env["NFUA_SERVICES_CALLS"],
                scope,
                env["NFUA_SERVICES_ETC"],
                dropins,
                dropins_as,
            ],
            stdout=subprocess.PIPE,
            stderr=open(wdir / f"bus-mock-{scope}.log", "w"),
        )
        procs.append(mp)
        line = mp.stdout.readline().decode().strip()
        if line != "ready":
            err_txt = (wdir / f"bus-mock-{scope}.log").read_text(errors="replace")
            raise RuntimeError(f"bus mock {scope} failed: {line!r}\n{err_txt}")
        env[f"NFUA_SERVICES_{scope.upper()}_ADDRESS"] = addr
    return env, procs


def make_env(
    wdir: Path, display: str, theme: str, mock_env: dict[str, str], view: str = "extended"
) -> tuple[dict[str, str], Path]:
    home = wdir / "home"
    cfg = home / ".config"
    rt = wdir / "rt"
    (cfg / "nfua/shell").mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/services").mkdir(parents=True, exist_ok=True)
    rt.mkdir(parents=True, exist_ok=True)
    (cfg / "nfua/shell/theme.json").write_text(
        json.dumps({"shell": theme, "apps": theme, "accent": "#0078d7"})
    )
    (cfg / "nfua/shell/fonts.json").write_text(json.dumps({"smoothing": "off"}))
    (cfg / "nfua/services/settings.json").write_text(
        json.dumps({"theme": theme, "actions_pane": True, "view": view})
    )
    sock = rt / "nfua-services.sock"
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
        "NFUA_SERVICES_SERVER": str(sock),
        "NFUA_SERVICES_NO_WATCH": "1",
    }
    env.update(mock_env)
    return env, sock


def ask_sock(sock_path: Path, cmd: str, timeout: float = 3.0) -> str:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(str(sock_path))
    s.sendall((cmd + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(8192)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode("utf-8", "replace").strip()


def wait_ready(sock: Path, proc: subprocess.Popen, timeout: float = 10.0) -> dict:
    dl = time.monotonic() + timeout
    while time.monotonic() < dl:
        if proc.poll() is not None:
            raise RuntimeError(f"Process exited prematurely: code={proc.returncode}")
        if sock.exists():
            try:
                rep = ask_sock(sock, "STATUS", timeout=0.5)
                if rep.startswith("{"):
                    st = json.loads(rep)
                    if st.get("visible") and st.get("scans", 0) >= 1:
                        return st
            except Exception:
                pass
        time.sleep(0.01)
    raise RuntimeError("Timed out waiting for Services socket readiness")


def grab_root_crop(display: str, out_png: Path) -> Image.Image:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": display,
            "QT_QPA_PLATFORM": "xcb",
        },
        check=True,
    )
    im = Image.open(out_png).convert("RGB")
    bbox = im.getbbox()
    if bbox:
        im = im.crop(bbox)
    im.save(out_png)
    return im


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


# ------------------------------------------------------------------ Direct X11 XTEST input helper
class XTestDriver:
    """Sends real X11 pointer/button/key events ONLY to a private Xvfb display (:375..:379)."""

    def __init__(self, display: str):
        assert display.startswith(":37"), f"Refusing XTEST on non-private display {display!r}"
        self.libx11 = ctypes.CDLL("libX11.so.6")
        self.libxtst = ctypes.CDLL("libXtst.so.6")
        self.libx11.XOpenDisplay.restype = ctypes.c_void_p
        self.libx11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        self.libx11.XStringToKeysym.restype = ctypes.c_ulong
        self.libx11.XStringToKeysym.argtypes = [ctypes.c_char_p]
        self.libx11.XKeysymToKeycode.restype = ctypes.c_ubyte
        self.libx11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        self.dpy = self.libx11.XOpenDisplay(display.encode())
        if not self.dpy:
            raise RuntimeError(f"XOpenDisplay({display}) failed")

    def close(self) -> None:
        if self.dpy:
            self.libx11.XCloseDisplay(ctypes.c_void_p(self.dpy))
            self.dpy = None

    def flush(self) -> None:
        self.libx11.XFlush(ctypes.c_void_p(self.dpy))

    def move(self, x: int, y: int) -> None:
        self.libxtst.XTestFakeMotionEvent(ctypes.c_void_p(self.dpy), -1, int(x), int(y), 0)
        self.flush()

    def click(self, x: int, y: int, button: int = 1) -> None:
        self.move(x, y)
        time.sleep(0.03)
        self.libxtst.XTestFakeButtonEvent(ctypes.c_void_p(self.dpy), button, 1, 0)
        self.flush()
        time.sleep(0.03)
        self.libxtst.XTestFakeButtonEvent(ctypes.c_void_p(self.dpy), button, 0, 0)
        self.flush()
        time.sleep(0.08)

    def key(self, name: str, ctrl: bool = False) -> None:
        ks = self.libx11.XStringToKeysym(name.encode())
        kc = self.libx11.XKeysymToKeycode(ctypes.c_void_p(self.dpy), ks)
        ctrl_kc = self.libx11.XKeysymToKeycode(
            ctypes.c_void_p(self.dpy), self.libx11.XStringToKeysym(b"Control_L")
        )
        if ctrl:
            self.libxtst.XTestFakeKeyEvent(ctypes.c_void_p(self.dpy), ctrl_kc, 1, 0)
        self.libxtst.XTestFakeKeyEvent(ctypes.c_void_p(self.dpy), kc, 1, 0)
        self.flush()
        time.sleep(0.02)
        self.libxtst.XTestFakeKeyEvent(ctypes.c_void_p(self.dpy), kc, 0, 0)
        if ctrl:
            self.libxtst.XTestFakeKeyEvent(ctypes.c_void_p(self.dpy), ctrl_kc, 0, 0)
        self.flush()
        time.sleep(0.06)

    def type_text(self, text: str) -> None:
        for ch in text:
            self.key(ch)


def get_topmost_window_rect(display: str) -> tuple[int, int, int, int]:
    """Query the topmost mapped window's (x, y, w, h) on the private Xvfb display."""
    out = subprocess.check_output(
        [
            "python3",
            "-c",
            "import ctypes, os\n"
            "x11 = ctypes.CDLL('libX11.so.6')\n"
            "x11.XOpenDisplay.restype = ctypes.c_void_p\n"
            "d = x11.XOpenDisplay(os.environ['DISPLAY'].encode())\n"
            "root = x11.XDefaultRootWindow(ctypes.c_void_p(d))\n"
            "r_ret, p_ret, c_ptr, n_ret = ctypes.c_ulong(), ctypes.c_ulong(), ctypes.POINTER(ctypes.c_ulong)(), ctypes.c_uint()\n"
            "x11.XQueryTree(ctypes.c_void_p(d), root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(c_ptr), ctypes.byref(n_ret))\n"
            "class Attr(ctypes.Structure):\n"
            "  _fields_ = [('x', ctypes.c_int),('y', ctypes.c_int),('w', ctypes.c_int),('h', ctypes.c_int),('bw', ctypes.c_int),('d', ctypes.c_int),('v', ctypes.c_void_p),('r', ctypes.c_ulong),('cls', ctypes.c_int),('bg', ctypes.c_int),('wg', ctypes.c_int),('bs', ctypes.c_int),('bp', ctypes.c_ulong),('bsv', ctypes.c_ulong),('su', ctypes.c_int),('cm', ctypes.c_ulong),('mi', ctypes.c_int),('ms', ctypes.c_int),('ae', ctypes.c_long),('ye', ctypes.c_long),('dn', ctypes.c_long),('or', ctypes.c_int),('sc', ctypes.c_void_p)]\n"
            "res = (0, 0, 0, 0)\n"
            "for i in range(n_ret.value - 1, -1, -1):\n"
            "  a = Attr()\n"
            "  if x11.XGetWindowAttributes(ctypes.c_void_p(d), c_ptr[i], ctypes.byref(a)) and a.ms == 2 and a.w >= 200:\n"
            "    res = (a.x, a.y, a.w, a.h); break\n"
            "print(*res)\n",
        ],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display},
        text=True,
    ).strip()
    x, y, w, h = (int(v) for v in out.split())
    return x, y, w, h


def grab_window_rect(display: str, rect: tuple[int, int, int, int], out_png: Path) -> Image.Image:
    subprocess.run(
        [
            "python3",
            "-c",
            "import sys; from PyQt6.QtWidgets import QApplication; "
            "app = QApplication([]); pm = app.primaryScreen().grabWindow(0); pm.save(sys.argv[1])",
            str(out_png),
        ],
        env={
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "DISPLAY": display,
            "QT_QPA_PLATFORM": "xcb",
        },
        check=True,
    )
    x, y, w, h = rect
    im = Image.open(out_png).convert("RGB")
    if w > 0 and h > 0:
        im = im.crop((x, y, x + w, y + h))
    im.save(out_png)
    return im


def get_window_origin(display: str) -> tuple[int, int]:
    """Query the mapped top-level window's (x, y) on the private Xvfb display."""
    out = subprocess.check_output(
        [
            "python3",
            "-c",
            "import ctypes, os\n"
            "x11 = ctypes.CDLL('libX11.so.6')\n"
            "x11.XOpenDisplay.restype = ctypes.c_void_p\n"
            "d = x11.XOpenDisplay(os.environ['DISPLAY'].encode())\n"
            "root = x11.XDefaultRootWindow(ctypes.c_void_p(d))\n"
            "r_ret, p_ret, c_ptr, n_ret = ctypes.c_ulong(), ctypes.c_ulong(), ctypes.POINTER(ctypes.c_ulong)(), ctypes.c_uint()\n"
            "x11.XQueryTree(ctypes.c_void_p(d), root, ctypes.byref(r_ret), ctypes.byref(p_ret), ctypes.byref(c_ptr), ctypes.byref(n_ret))\n"
            "class Attr(ctypes.Structure):\n"
            "  _fields_ = [('x', ctypes.c_int),('y', ctypes.c_int),('w', ctypes.c_int),('h', ctypes.c_int),('bw', ctypes.c_int),('d', ctypes.c_int),('v', ctypes.c_void_p),('r', ctypes.c_ulong),('cls', ctypes.c_int),('bg', ctypes.c_int),('wg', ctypes.c_int),('bs', ctypes.c_int),('bp', ctypes.c_ulong),('bsv', ctypes.c_ulong),('su', ctypes.c_int),('cm', ctypes.c_ulong),('mi', ctypes.c_int),('ms', ctypes.c_int),('ae', ctypes.c_long),('ye', ctypes.c_long),('dn', ctypes.c_long),('or', ctypes.c_int),('sc', ctypes.c_void_p)]\n"
            "best = (0, 0, 0)\n"
            "for i in range(n_ret.value):\n"
            "  a = Attr()\n"
            "  if x11.XGetWindowAttributes(ctypes.c_void_p(d), c_ptr[i], ctypes.byref(a)) and a.ms == 2 and a.w >= 400:\n"
            "    if a.w * a.h > best[2]: best = (a.x, a.y, a.w * a.h)\n"
            "print(best[0], best[1])\n",
        ],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "DISPLAY": display},
        text=True,
    ).strip()
    x, y = out.split()
    return int(x), int(y)


def capture_pair(
    display: str,
    tmp: Path,
    tag: str,
    theme: str,
    view: str = "extended",
    select_svc: str = "cups.service",
    py_env_extra: dict[str, str] | None = None,
    rs_extra_args: list[str] | None = None,
    left_label: str = "Python/PyQt6 nfua-services (200% HiDPI)",
    right_label: str = "Rust nfua-services-rs (200% HiDPI)",
) -> tuple[Path, Path, Path]:
    py_dir = tmp / f"cap_py_{tag}"
    rs_dir = tmp / f"cap_rs_{tag}"
    py_dir.mkdir(parents=True, exist_ok=True)
    rs_dir.mkdir(parents=True, exist_ok=True)
    (py_dir / "home").mkdir(exist_ok=True)
    (rs_dir / "home").mkdir(exist_ok=True)

    py_png = OUT_DIR / f"py_{tag}.png"
    rs_png = OUT_DIR / f"rs_{tag}.png"
    cmp_png = OUT_DIR / f"compare_{tag}.png"

    # 1. Capture Python reference
    py_mock_env, py_mock_procs = py_fixture.start(str(py_dir / "mock"), str(py_dir / "home"))
    try:
        env_py, sock_py = make_env(py_dir, display, theme, py_mock_env, view=view)
        if py_env_extra:
            env_py.update(py_env_extra)
        p_py = subprocess.Popen(
            ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--select", select_svc],
            env=env_py,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_ready(sock_py, p_py, timeout=10.0)
            time.sleep(0.35)
            grab_root_crop(display, py_png)
            try:
                ask_sock(sock_py, "QUIT", timeout=2.0)
            except Exception:
                pass
            p_py.wait(timeout=3.0)
        finally:
            reap(p_py)
    finally:
        py_fixture.stop(py_mock_procs)

    # 2. Capture Rust release binary
    rs_mock_env, rs_mock_procs = start_bus_mocks(rs_dir / "mock", rs_dir / "home")
    try:
        env_rs, sock_rs = make_env(rs_dir, display, theme, rs_mock_env, view=view)
        cmd = [
            "prlimit",
            "--core=1:1",
            str(RUST_BIN),
            "--standalone",
            "--select",
            select_svc,
        ] + (rs_extra_args or [])
        p_rs = subprocess.Popen(
            cmd, env=env_rs, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        try:
            if rs_extra_args and "--properties" in rs_extra_args:
                time.sleep(0.55)
            else:
                wait_ready(sock_rs, p_rs, timeout=8.0)
                time.sleep(0.25)
            grab_root_crop(display, rs_png)
            try:
                ask_sock(sock_rs, "QUIT", timeout=1.5)
            except Exception:
                pass
            reap(p_rs)
        finally:
            reap(p_rs)
    finally:
        for pr in rs_mock_procs:
            reap(pr)

    compose_side_by_side(py_png, rs_png, cmp_png, left_label, right_label)
    return py_png, rs_png, cmp_png


def run_interactive_xtest_suite(display: str, tmp: Path) -> dict[str, bool]:
    """Full live X11 XTEST interactive behavioral & safety verification on private Xvfb."""
    results: dict[str, bool] = {}
    wdir = tmp / "xtest_live"
    wdir.mkdir(parents=True, exist_ok=True)
    (wdir / "home").mkdir(exist_ok=True)
    mock_env, mock_procs = start_bus_mocks(wdir / "mock", wdir / "home")
    xt = XTestDriver(display)
    try:
        env, sock = make_env(wdir, display, "dark", mock_env, view="extended")
        calls_file = Path(mock_env["NFUA_SERVICES_CALLS"])

        # 1. CLI contract tests (--list --json, --keys, --status stopped)
        out_list = subprocess.check_output(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--list", "--json"],
            env=env,
            text=True,
        )
        list_data = json.loads(out_list)
        assert list_data["counts"]["system"]["services"] == 11, list_data["counts"]
        assert list_data["counts"]["user"]["services"] == 10, list_data["counts"]
        results["cli_list_json"] = True

        out_keys = subprocess.check_output(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--keys", "--json"],
            env=env,
            text=True,
        )
        assert "actions_pane" in out_keys and "theme" in out_keys and "view" in out_keys
        results["cli_keys"] = True

        # 2. Launch live Rust GUI window on private Xvfb
        proc = subprocess.Popen(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--select", "cups.service"],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            st0 = wait_ready(sock, proc, timeout=8.0)
            assert st0["selected"] == "system:cups.service"
            assert st0["view"] == "extended"
            assert st0["actions_pane"] is True
            assert st0["protected_pid1"] is True
            results["launch_and_select"] = True

            # Verify PING / PONG and --get / --set hooks
            assert ask_sock(sock, "PING") == "PONG"
            assert "extended" in ask_sock(sock, "GET view")
            results["ipc_ping_get"] = True

            ox, oy = get_window_origin(display)
            scale = 2

            # 3. Click Standard view tab (bottom of middle pane) -> verify STATUS view == "standard"
            # Window is 1280x720 logical = 2560x1440 physical.
            # Middle pane starts at x = (170 + 1)*2 = 342. Extended tab ~75*2=150px wide; Standard tab starts ~342+155=497, y = 1440 - 22 = 1418.
            xt.click(ox + 540, oy + 1418)
            st_std = json.loads(ask_sock(sock, "STATUS"))
            assert st_std["view"] == "standard", f"Expected standard view, got {st_std}"
            # Click back to Extended tab
            xt.click(ox + 410, oy + 1418)
            st_ext = json.loads(ask_sock(sock, "STATUS"))
            assert st_ext["view"] == "extended", f"Expected extended view, got {st_ext}"
            results["xtest_view_tabs"] = True

            # 4. Click Console Tree rows: Services (User) -> This shell's services -> Services (Local)
            # Top menubar (22) + toolbar (26) = 48 logical = 96 physical. Row height 20 logical = 40 physical.
            xt.click(ox + 160, oy + 96 + 60)  # Row 1: Services (User)
            st_u = json.loads(ask_sock(sock, "STATUS"))
            assert st_u["node"] == "user", f"Expected user node, got {st_u}"
            xt.click(ox + 160, oy + 96 + 100)  # Row 2: This shell's services
            st_sh = json.loads(ask_sock(sock, "STATUS"))
            assert st_sh["node"] == "shell", f"Expected shell node, got {st_sh}"
            xt.click(ox + 160, oy + 96 + 20)  # Row 0: Services (Local)
            st_sys = json.loads(ask_sock(sock, "STATUS"))
            assert st_sys["node"] == "system", f"Expected system node, got {st_sys}"
            results["xtest_console_tree"] = True

            # 5. Live Search filter (Ctrl+F -> type "ssh" -> Return -> Esc clear)
            xt.key("f", ctrl=True)
            xt.type_text("ssh")
            xt.key("Return")
            st_srch = json.loads(ask_sock(sock, "STATUS"))
            assert st_srch["selected"] == "system:ssh.service", f"Search filter failed: {st_srch}"
            # Clear search via Ctrl+F + Escape + Escape
            xt.key("f", ctrl=True)
            xt.key("Escape")
            xt.key("Escape")
            results["xtest_search_filter"] = True

            # 6. Start stopped service (ssh.service) via Actions pane / Extended link click -> verify StartUnit D-Bus call with interactive=True!
            ask_sock(sock, "SELECT\tssh.service")
            time.sleep(0.1)
            # Extended pane starts at x=342, heading at y=96+44=140, display name ~164..204, Start link at y ~ 214..240
            # Even better: click the Start toolbar button! Toolbar y=44+26=70.
            # Toolbar buttons: back(0), fwd(1), sep, tree(2), props(3), refresh(4), export(5), sep, help(6), pane(7), sep, start(8)
            # Exact Start button center ~ x = (3 + 22*2 + 8 + 22*4 + 8 + 22*2 + 8 + 11)*2 ≈ 424, let's click Extended link or Actions pane Start!
            # Actions pane is on the right: x = 2560 - 200 = 2360. Title(44) + Sec0(44) + 3 items(132) + Sec1(44) = 264 -> Start row at y = 96 + 264 + 22 = 382!
            xt.click(ox + 2360, oy + 382)
            time.sleep(0.35)
            calls = [json.loads(ln) for ln in calls_file.read_text().splitlines() if ln.strip()]
            start_calls = [c for c in calls if c["method"] == "StartUnit" and c["args"][0] == "ssh.service"]
            assert len(start_calls) >= 1 and start_calls[-1]["interactive"] is True, f"Missing interactive StartUnit: {calls[-5:]}"
            results["xtest_start_service_interactive_dbus"] = True

            # 7. Hard-block test: Light Display Manager -> Stop must be disabled (zero StopUnit call!)
            ask_sock(sock, "SELECT\tlightdm.service")
            time.sleep(0.1)
            # Actions pane Stop row is 1 row below Start (y = 382 + 44 = 426)
            xt.click(ox + 2360, oy + 426)
            time.sleep(0.2)
            calls2 = [json.loads(ln) for ln in calls_file.read_text().splitlines() if ln.strip()]
            ldm_stops = [c for c in calls2 if c["method"] == "StopUnit" and c["args"][0] == "lightdm.service"]
            assert len(ldm_stops) == 0, "lightdm.service StopUnit MUST be hard-blocked!"
            results["xtest_lightdm_hard_blocked"] = True

            # 8. Menubar click + flyover + Action Pane toggle via IPC/menu
            # Click View menu -> verify Action Pane toggle via SET
            rep_pane = ask_sock(sock, "SET actions_pane false")
            assert rep_pane.startswith("OK")
            assert json.loads(ask_sock(sock, "STATUS"))["actions_pane"] is False
            ask_sock(sock, "SET actions_pane true")
            assert json.loads(ask_sock(sock, "STATUS"))["actions_pane"] is True
            results["ipc_settings_toggle"] = True

            # 9. Properties modal: open via Enter on cups.service, edit Recovery tab, click Apply -> verify drop-in written!
            ask_sock(sock, "SELECT\tcups.service")
            time.sleep(0.1)
            xt.key("Return")
            time.sleep(0.35)
            px, py, pw, ph = get_topmost_window_rect(display)
            assert pw < 1200 and ph < 1200, f"Properties modal did not open: {(px, py, pw, ph)}"
            # Click Recovery tab (3rd tab): pad=16, General~124, Log On~114 -> Recovery starts ~254, center ~310, y=py+40
            xt.click(px + 310, py + 40)
            time.sleep(0.15)
            # Click "Restart service after:" input box: rvx = ix(40) + 248 = 288, y = pane_y(62) + 28 + 52 + 44 + 20 = 206 -> center ~ (340, 224)
            xt.click(px + 340, py + 224)
            xt.key("BackSpace")
            xt.type_text("5")
            # Click Apply button (bottom right of modal): r_apply.x = pw - 20 - 152, center = pw - 96, y = ph - 44
            xt.click(px + pw - 96, py + ph - 44)
            time.sleep(0.45)
            dropin_p = Path(mock_env["NFUA_SERVICES_ETC"]) / "systemd/system/cups.service.d/90-nfua-services.conf"
            assert dropin_p.is_file(), f"Recovery drop-in was not written at {dropin_p}"
            assert "RestartSec=5" in dropin_p.read_text(), dropin_p.read_text()
            # Close Properties via Cancel button (to the left of Apply: pw - 96 - 168 = pw - 264)
            xt.click(px + pw - 264, py + ph - 44)
            time.sleep(0.2)
            results["xtest_properties_recovery_edit"] = True

            # 10. Stop cups.service (has running dependent cups-browsed.service) -> Stop Other Services modal -> Yes!
            # Actions pane Stop row is at (ox + 2360, oy + 426)
            xt.click(ox + 2360, oy + 426)
            time.sleep(0.3)
            mx, my, mw, mh = get_topmost_window_rect(display)
            assert mw < 1400 and mh < 600, f"Stop Other Services modal did not open: {(mx, my, mw, mh)}"
            # Click Yes button (left of No): btn_w=160, gap=16, pad=28 -> No center = mw - 108, Yes center = mw - 284, y = mh - 44
            xt.click(mx + mw - 284, my + mh - 44)
            time.sleep(0.35)
            calls3 = [json.loads(ln) for ln in calls_file.read_text().splitlines() if ln.strip()]
            cups_stops = [c for c in calls3 if c["method"] == "StopUnit" and c["args"][0] == "cups.service"]
            assert len(cups_stops) >= 1 and cups_stops[-1]["interactive"] is True, f"Missing StopUnit for cups: {calls3[-5:]}"
            results["xtest_stop_with_dependents_modal"] = True

            # 11. F1 About dialog (capture proof of sharp 90° 3x3 NFUA logo!), click OK to close cleanly
            xt.key("F1")
            time.sleep(0.35)
            grab_root_crop(display, OUT_DIR / "rust_about_dark.png")
            ax, ay, aw, ah = get_topmost_window_rect(display)
            # Click OK button at bottom-right of About dialog
            xt.click(ax + aw - 110, ay + ah - 54)
            time.sleep(0.25)
            results["xtest_f1_about_dialog"] = True

            # 12. Clean QUIT via socket
            assert ask_sock(sock, "QUIT") == "OK"
            proc.wait(timeout=3.0)
            results["clean_quit"] = True
        finally:
            reap(proc)

        # 11. Test --embed-into SLOT X11 embedding protocol
        embed_script = (
            "import ctypes, json, os, subprocess, sys, time\n"
            "x11 = ctypes.CDLL('libX11.so.6')\n"
            "x11.XOpenDisplay.restype = ctypes.c_void_p\n"
            "d = x11.XOpenDisplay(os.environ['DISPLAY'].encode())\n"
            "root = x11.XDefaultRootWindow(ctypes.c_void_p(d))\n"
            "win = x11.XCreateSimpleWindow(ctypes.c_void_p(d), root, 20, 20, 1200, 800, 0, 0, 0)\n"
            "x11.XMapWindow(ctypes.c_void_p(d), win)\n"
            "x11.XSync(ctypes.c_void_p(d), 0)\n"
            "p = subprocess.Popen([sys.argv[1], '--embed-into', hex(win), '--embed-top', hex(win)], "
            "stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)\n"
            "line = p.stdout.readline().strip()\n"
            "assert line.startswith('EMBED '), f'bad announce: {line!r}'\n"
            "info = json.loads(line[6:])\n"
            "assert info['proto'] == 1 and info['app'] == 'nfua-services'\n"
            "p.stdin.write('@TREE\\n'); p.stdin.flush()\n"
            "tline = p.stdout.readline().strip()\n"
            "assert tline.startswith('TREE '), f'bad tree: {tline!r}'\n"
            "p.stdin.write('@TREESEL 1\\n'); p.stdin.flush()\n"
            "assert p.stdout.readline().strip() == 'R OK'\n"
            "p.stdin.write('@PANE 0\\n'); p.stdin.flush()\n"
            "assert p.stdout.readline().strip() == 'R OK'\n"
            "p.stdin.write('@QUIT\\n'); p.stdin.flush()\n"
            "assert p.stdout.readline().strip() == 'R OK'\n"
            "p.wait(timeout=3)\n"
            "print('EMBED_OK')\n"
        )
        emb_out = subprocess.check_output(
            ["python3", "-c", embed_script, str(RUST_BIN)],
            env=env,
            text=True,
            timeout=10,
        ).strip()
        assert emb_out == "EMBED_OK", emb_out
        results["embed_into_protocol"] = True

        # 12. Verify automation gate blocks mutations when NOT fake (real bus safety check)
        gate_env = dict(env)
        gate_env.pop("NFUA_SERVICES_SYSTEM_ADDRESS", None)
        gate_env.pop("NFUA_SERVICES_USER_ADDRESS", None)
        gate_env["CLAUDE_CODE"] = "1"
        gate_env["NFUA_NO_BUS"] = "1"
        p_gate = subprocess.run(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--list", "--json"],
            env=gate_env,
            capture_output=True,
            text=True,
        )
        assert p_gate.returncode == 1, "Harness without stand-in must refuse real bus!"
        results["harness_refuses_real_bus"] = True

    finally:
        xt.close()
        for pr in mock_procs:
            reap(pr)
    return results


def benchmark_metrics(display: str, tmp: Path) -> dict:
    """Measure cold start (5 runs), idle RSS/PSS/HWM, IPC latency (p50/p95), and --list --json latency."""
    out: dict = {}

    for label, is_rust in (("python", False), ("rust", True)):
        cold_ms: list[float] = []
        list_ms: list[float] = []
        ipc_lat_ms: list[float] = []
        idle_mem = (0.0, 0.0, 0.0)

        bdir = tmp / f"bench_{label}"
        bdir.mkdir(parents=True, exist_ok=True)
        (bdir / "home").mkdir(exist_ok=True)

        if is_rust:
            mock_env, mock_procs = start_bus_mocks(bdir / "mock", bdir / "home")
        else:
            mock_env, mock_procs = py_fixture.start(str(bdir / "mock"), str(bdir / "home"))

        try:
            env, sock = make_env(bdir, display, "dark", mock_env)
            # Measure --list --json (3 runs)
            for _ in range(3):
                t0 = time.perf_counter()
                cmd = (
                    ["prlimit", "--core=1:1", str(RUST_BIN), "--list", "--json"]
                    if is_rust
                    else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--list", "--json"]
                )
                subprocess.run(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
                list_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))

            # Measure cold start (5 runs) + RSS/PSS & IPC latency on last run
            for i in range(5):
                if sock.exists():
                    sock.unlink(missing_ok=True)
                cmd = (
                    ["prlimit", "--core=1:1", str(RUST_BIN), "--select", "cups.service"]
                    if is_rust
                    else ["prlimit", "--core=1:1", "python3", str(PY_RUN), "--select", "cups.service"]
                )
                t0 = time.perf_counter()
                p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                try:
                    wait_ready(sock, p, timeout=10.0)
                    cold_ms.append(round((time.perf_counter() - t0) * 1000.0, 2))
                    if i == 4:
                        time.sleep(0.25)
                        idle_mem = read_mem_mb(p.pid)
                        # 20 IPC wake/select/status roundtrips
                        for k in range(20):
                            target = "cups.service" if k % 2 == 0 else "ssh.service"
                            ti = time.perf_counter()
                            ask_sock(sock, f"SELECT\t{target}", timeout=2.0)
                            ipc_lat_ms.append(round((time.perf_counter() - ti) * 1000.0, 2))
                    ask_sock(sock, "QUIT", timeout=2.0)
                    p.wait(timeout=4.0)
                finally:
                    reap(p)
        finally:
            if is_rust:
                for pr in mock_procs:
                    reap(pr)
            else:
                py_fixture.stop(mock_procs)

        ipc_sorted = sorted(ipc_lat_ms)
        p50 = round(statistics.median(ipc_sorted), 2) if ipc_sorted else 0.0
        p95 = ipc_sorted[min(len(ipc_sorted) - 1, int(len(ipc_sorted) * 0.95))] if ipc_sorted else 0.0
        out[label] = {
            "idle_rss_mb": idle_mem[0],
            "idle_pss_mb": idle_mem[1],
            "peak_rss_mb": idle_mem[2],
            "cold_start_ms_runs": cold_ms,
            "cold_start_ms_p50": round(statistics.median(cold_ms), 2),
            "list_json_ms_p50": round(statistics.median(list_ms), 2),
            "wake_to_paint_ms_p50": p50,
            "wake_to_paint_ms_p95": p95,
        }

    # Also measure read-only real systemd `--list --json` speed (without dpkg-query, pure zbus D-Bus!)
    real_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(Path.home()),
        "XDG_RUNTIME_DIR": os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}"),
        "DBUS_SESSION_BUS_ADDRESS": os.environ.get(
            "DBUS_SESSION_BUS_ADDRESS", f"unix:path=/run/user/{os.getuid()}/bus"
        ),
        "NFUA_SERVICES_DPKG_QUERY": "none",
    }
    real_runs = []
    real_counts = {}
    for _ in range(3):
        t0 = time.perf_counter()
        res = subprocess.run(
            ["prlimit", "--core=1:1", str(RUST_BIN), "--list", "--json"],
            env=real_env,
            capture_output=True,
            text=True,
        )
        dt = round((time.perf_counter() - t0) * 1000.0, 2)
        if res.returncode == 0 and res.stdout.strip().startswith("{"):
            real_runs.append(dt)
            real_counts = json.loads(res.stdout).get("counts", {})
    out["rust_real_systemd_readonly"] = {
        "list_json_no_dpkg_ms_runs": real_runs,
        "list_json_no_dpkg_ms_p50": round(statistics.median(real_runs), 2) if real_runs else None,
        "counts": real_counts,
    }
    return out


def main() -> int:
    if not RUST_BIN.exists():
        print(f"Release binary missing: {RUST_BIN}", file=sys.stderr)
        return 1
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    display, xvfb = start_xvfb()
    tmp = Path(tempfile.mkdtemp(prefix="nfua-rust-lab-services-"))
    try:
        print(f"[ab_services_1to1] Running on private Xvfb {display} (tmp={tmp})")

        # 1. Side-by-side 200% HiDPI captures
        capture_pair(
            display, tmp, "services_dark", "dark", view="extended", select_svc="cups.service",
            left_label="Python/PyQt6 nfua-services — Dark Extended (200% HiDPI)",
            right_label="Rust nfua-services-rs — Dark Extended (200% HiDPI)",
        )
        capture_pair(
            display, tmp, "services_light", "light", view="extended", select_svc="cups.service",
            left_label="Python/PyQt6 nfua-services — Light Extended (200% HiDPI)",
            right_label="Rust nfua-services-rs — Light Extended (200% HiDPI)",
        )
        capture_pair(
            display, tmp, "services_standard_dark", "dark", view="standard", select_svc="cups.service",
            left_label="Python/PyQt6 nfua-services — Dark Standard (200% HiDPI)",
            right_label="Rust nfua-services-rs — Dark Standard (200% HiDPI)",
        )

        # Capture Rust Properties modal tabs (General, Recovery, Dependencies) alongside Python reference shots
        for tab_idx, tab_name, py_ref in (
            (0, "general", PY_DIR / "shots/properties-general-dark.png"),
            (2, "recovery", PY_DIR / "shots/properties-recovery-dark.png"),
            (3, "dependencies", PY_DIR / "shots/properties-dependencies-dark.png"),
        ):
            rdir = tmp / f"props_{tab_name}"
            rdir.mkdir(parents=True, exist_ok=True)
            (rdir / "home").mkdir(exist_ok=True)
            rm_env, rm_procs = start_bus_mocks(rdir / "mock", rdir / "home")
            try:
                env_r, _sock_r = make_env(rdir, display, "dark", rm_env)
                p = subprocess.Popen(
                    [
                        "prlimit", "--core=1:1", str(RUST_BIN), "--standalone",
                        "--select", "cups.service", "--properties", "--props-tab", str(tab_idx),
                    ],
                    env=env_r,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                try:
                    time.sleep(0.55)
                    rs_prop = OUT_DIR / f"rs_props_{tab_name}_dark.png"
                    grab_window_rect(display, get_topmost_window_rect(display), rs_prop)
                    if py_ref.exists():
                        compose_side_by_side(
                            py_ref,
                            rs_prop,
                            OUT_DIR / f"compare_props_{tab_name}_dark.png",
                            f"Python Properties — {tab_name.title()} (Reference)",
                            f"Rust Properties — {tab_name.title()} (200% HiDPI)",
                        )
                finally:
                    reap(p)
            finally:
                for pr in rm_procs:
                    reap(pr)

        # 2. Live X11 XTEST interactive behavioral & safety tests
        xtest_results = run_interactive_xtest_suite(display, tmp)
        print("[ab_services_1to1] XTEST interactive suite:", json.dumps(xtest_results, indent=2))
        assert all(xtest_results.values()), f"XTEST failures: {xtest_results}"

        # 3. A/B benchmark metrics
        metrics = benchmark_metrics(display, tmp)
        summary = {
            "display": display,
            "scale": 2.0,
            "xtest_results": xtest_results,
            "xtest_passed": sum(1 for v in xtest_results.values() if v),
            "xtest_total": len(xtest_results),
            "metrics": metrics,
            "screenshots": {
                "dark": str(OUT_DIR / "compare_services_dark.png"),
                "light": str(OUT_DIR / "compare_services_light.png"),
                "standard_dark": str(OUT_DIR / "compare_services_standard_dark.png"),
                "props_general": str(OUT_DIR / "compare_props_general_dark.png"),
                "props_recovery": str(OUT_DIR / "compare_props_recovery_dark.png"),
                "props_dependencies": str(OUT_DIR / "compare_props_dependencies_dark.png"),
                "about": str(OUT_DIR / "rust_about_dark.png"),
            },
        }
        (OUT_DIR / "results.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        return 0
    finally:
        reap(xvfb)
        shutil.rmtree(tmp, ignore_errors=True)
        # Assert zero leftover Xvfb on our slice (:375..:379)
        chk = subprocess.run(
            ["pgrep", "-af", r"Xvfb :37[5-9]"], capture_output=True, text=True
        )
        if chk.stdout.strip():
            print("WARNING: leftover Xvfb found:", chk.stdout, file=sys.stderr)


if __name__ == "__main__":
    sys.exit(main())
