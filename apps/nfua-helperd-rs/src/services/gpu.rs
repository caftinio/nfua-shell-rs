//! `io.github.nfuaos.Gpu1`: the power limit and the clock policy of the graphics card.
//!
//! Power limit: one whole number of watts within the card's own range, set now and kept in the one boot
//! unit that sets it. A unit of another form, or for another card, is left alone.
//!
//! Clock policy (desktop snappiness): a floor for the memory clock, so the card does not drop to its
//! lowest memory clock between frames on a high-resolution, high-refresh desktop, and an optional cap for
//! the core clock. Every value is one of the card's own clocks or within its own range: the driver's
//! locked-clock calls only ever narrow the factory range, never raise it, and never touch voltages. A
//! power plan picks one of four fixed policies; on battery power the card keeps its stock clocks.
//! Without an NVIDIA card a power plan sets the AMD driver's performance level instead. Intel
//! integrated graphics (`i915` / `xe`) get a floor for the graphics clock (GT min) per plan. On a
//! hybrid laptop whose NVIDIA card sleeps (runtime D3), the card tool is never started: it would wake
//! the card; the integrated graphics are tuned instead.
//!
//! Processor clocks (cpufreq, sysfs only, any AMD or Intel processor): the clock range, governor,
//! energy preference (EPP) and turbo of every core, as a power-plan preset or the user's own values,
//! always within the processor's own range. The presets differ for a desktop (or laptop on AC power) and
//! a laptop on battery, found automatically. A processor whose clock is fixed in the firmware exposes no
//! cpufreq: it is reported, never changed. `nfua-cpu-clocks.service` sets the kept policy at boot.
//!
//! Display initializer (`gpu_xorg.rs`): `ApplyDisplayXorg` / `ClearDisplayXorg` keep one Xorg snippet so
//! the X server starts in the saved display mode and signing in needs no second mode switch.

use super::{args, method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Result};
use crate::runner::{Runner, Tool};
use crate::{read_optional, safety, store, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use zbus::message::Body;

const ACTION: &str = "io.github.nfuaos.gpu.set-power-limit";
const PLAN_ACTION: &str = "io.github.nfuaos.gpu.apply-power-plan";
const DISPLAY_XORG_ACTION: &str = "io.github.nfuaos.gpu.display-xorg";
const CLOCK_POLICY_ACTION: &str = "io.github.nfuaos.gpu.clock-policy";
const SERVICE_VERSION: &str = "1.5";

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("SetPowerLimit", &[("watts", "u")], &[("result", "s")]),
    method(
        "SetClockPolicy",
        &[("mode", "s"), ("vram_floor_mhz", "u"), ("core_cap_mhz", "u"), ("persist", "b")],
        &[("result", "s")],
    ),
    method("ApplyPowerPlan", &[("plan", "s")], &[("result", "s")]),
    method("GetCpuClockInfo", &[], &[("info", "s")]),
    method(
        "SetCpuClockPolicy",
        &[
            ("mode", "s"),
            ("min_floor_mhz", "u"),
            ("max_cap_mhz", "u"),
            ("governor", "s"),
            ("epp", "s"),
            ("turbo_on", "b"),
            ("persist", "b"),
        ],
        &[("result", "s")],
    ),
    method("ApplyCpuPowerPlan", &[("plan", "s")], &[("result", "s")]),
    method("ApplyDisplayXorg", &[("spec_json", "s")], &[("result", "s")]),
    method("ClearDisplayXorg", &[], &[("result", "s")]),
    method("GetDriverTracks", &[], &[("info", "s")]),
    method("SetDriverBootTrack", &[("track", "s")], &[("result", "s")]),
];

pub static INFO: Info = Info {
    key: "gpu",
    iface: "io.github.nfuaos.Gpu1",
    path: "/io/github/nfuaos/Gpu1",
    state_dir: "nfua-settings",
    methods: METHODS,
    signals: &[],
    properties: &[],
};

const UNIT: &str = "/etc/systemd/system/gpu-power-limit.service";
const UNIT_NAME: &str = "gpu-power-limit.service";
const CONDITIONS: &[&str] = &[
    "ConditionPathExists=/dev/nvidiactl",
    "ConditionPathExists=/proc/driver/nvidia/gpus",
    "ConditionPathExists=/usr/bin/nvidia-smi",
];

/// NVIDIA clocks applied by a plan: `(floor MHz, core cap MHz, mode, tool commands)`.
type NvApplied = (Option<u32>, Option<u32>, &'static str, Vec<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Card {
    index: u32,
    /// As the card tool lists it (`00000000:2B:00.0`).
    bus: String,
    name: String,
    count: usize,
}

struct Limits {
    current: f64,
    default: f64,
    min: f64,
    max: f64,
}

/// The boot unit as it is now.
#[derive(Debug, PartialEq)]
enum Unit {
    Missing,
    /// Another form, another card, or every card of several.
    Foreign,
    /// The line this helper may edit, the watts in it, and the whole text.
    Ours { line: usize, watts: f64, text: String },
}

/// `00000000:2B:00.0` and `0000:2b:00.0` are one card: the name below `/sys/bus/pci/devices`.
fn normal_bus(bus: &str) -> String {
    let b = bus.trim().to_ascii_lowercase();
    match b.split_once(':') {
        Some((dom, rest)) if rest.matches(':').count() == 1 => match u32::from_str_radix(dom, 16) {
            Ok(d) => format!("{d:04x}:{rest}"),
            Err(_) => b,
        },
        _ => b,
    }
}

fn is_bus(bus: &str) -> bool {
    bus.len() <= 20 && bus.contains(':') && bus.bytes().all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
}

/// `ExecStart=.../nvidia-smi [-i CARD] -pl WATTS`: the card, the watts, and the text before them.
fn exec_line(line: &str) -> Option<(Option<&str>, f64, &str)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let program = words.first()?.strip_prefix("ExecStart=")?;
    let (card, watts) = match words[1..] {
        ["-pl", w] => (None, w),
        ["-i", c, "-pl", w] => (Some(c), w),
        _ => return None,
    };
    let number = watts.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if !program.ends_with("nvidia-smi") || !line.starts_with("ExecStart=") || !number {
        return None;
    }
    let head = line.trim_end().strip_suffix(watts)?;
    Some((card, watts.parse().ok()?, head))
}

/// The unit must not fail on a computer without the card: add the conditions that are missing.
fn with_conditions(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|l| l.trim() == "[Unit]") else {
        return format!("[Unit]\n{}\n\n{text}", CONDITIONS.join("\n"));
    };
    let next = lines[start + 1..].iter().position(|l| l.trim().starts_with('['));
    let mut end = next.map_or(lines.len(), |n| start + 1 + n);
    let missing: Vec<&str> =
        CONDITIONS.iter().copied().filter(|c| !lines[start..end].iter().any(|l| l.trim() == *c)).collect();
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    lines.splice(end..end, missing);
    lines.join("\n") + "\n"
}

fn new_unit(bus: &str, watts: u32) -> String {
    format!(
        "[Unit]\nDescription=Set the graphics card power limit (Settings > Display > Graphics)\n\
         After=nvidia-persistenced.service\nWants=nvidia-persistenced.service\n{}\n\n\
         [Service]\nType=oneshot\nExecStartPre=/usr/bin/nvidia-smi -i {bus} -pm 1\n\
         ExecStart=/usr/bin/nvidia-smi -i {bus} -pl {watts}\nRemainAfterExit=yes\n\n\
         [Install]\nWantedBy=multi-user.target\n",
        CONDITIONS.join("\n")
    )
}

/// The kept clock policy, read by `GetInfo`, the power plans and `--gpu-boot-apply`.
const CLOCK_FILE: &str = "/etc/nfua/gpu-clocks.json";
const CLOCK_UNIT: &str = "/etc/systemd/system/nfua-gpu-clocks.service";
const CLOCK_UNIT_NAME: &str = "nfua-gpu-clocks.service";
const BOOT_EXEC: &str = "/usr/libexec/nfua/nfua-helperd --gpu-boot-apply";
/// The lowest core clock of every recent card; a cap is `MIN_GR_MHZ..=max`.
const MIN_GR_MHZ: u32 = 210;
/// The lowest memory clock when the card does not list its own.
const MIN_MEM_MHZ: u32 = 405;
const MODES: &[&str] = &["stock", "snappy", "max", "custom"];
const PLANS: &[&str] = &["power-saver", "balanced", "performance", "max-performance"];
const TELEMETRY: &str =
    "--query-gpu=pstate,temperature.gpu,fan.speed,power.draw,clocks.gr,clocks.mem,clocks.max.gr,clocks.max.mem";
const NOUNITS: &str = "--format=csv,noheader,nounits";
/// The AMD driver's performance level, below `/sys/class/drm/cardN`.
const AMD_LEVEL: &str = "device/power_dpm_force_performance_level";
/// The AMD driver's power profile table, sibling to `power_dpm_force_performance_level`.
const AMD_POWER_PROFILE_FILE: &str = "pp_power_profile_mode";
/// The 3D gaming workload profile in `pp_power_profile_mode`.
const AMD_PROFILE_3D: &str = "3D_FULL_SCREEN";
const AMD_VENDOR: &str = "0x1002";
const INTEL_VENDOR: &str = "0x8086";
const NVIDIA_VENDOR: &str = "0x10de";

/// What the card tool tells about the card now; each part is missing when the card or driver lacks it.
#[derive(Debug, Default, Clone, PartialEq)]
struct Telemetry {
    pstate: Option<String>,
    temp_c: Option<i64>,
    fan_pct: Option<i64>,
    power_draw_w: Option<f64>,
    cur_gr: Option<u32>,
    cur_mem: Option<u32>,
    max_gr: Option<u32>,
    max_mem: Option<u32>,
}

/// One line of `TELEMETRY`; `[N/A]` and other words become `None`.
fn parse_telemetry(text: &str) -> Option<Telemetry> {
    let f: Vec<&str> = text.lines().next()?.split(',').map(str::trim).collect();
    let num = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0);
    let mhz = |i: usize| num(i).filter(|v| *v >= 1.0 && *v <= 100_000.0).map(|v| v.round() as u32);
    let whole = |i: usize| num(i).filter(|v| *v <= 1000.0).map(|v| v.round() as i64);
    let pstate = f.first().filter(|p| {
        p.len() > 1 && p.len() <= 3 && p.starts_with('P') && p[1..].bytes().all(|b| b.is_ascii_digit())
    });
    let t = Telemetry {
        pstate: pstate.map(|p| p.to_string()),
        temp_c: whole(1),
        fan_pct: whole(2),
        power_draw_w: num(3).filter(|w| *w <= 10_000.0),
        cur_gr: mhz(4),
        cur_mem: mhz(5),
        max_gr: mhz(6),
        max_mem: mhz(7),
    };
    (t != Telemetry::default()).then_some(t)
}

fn telemetry_json(t: &Telemetry) -> Value {
    json!({
        "pstate": t.pstate, "temp_c": t.temp_c, "fan_pct": t.fan_pct, "power_draw_w": t.power_draw_w,
        "cur_gr_mhz": t.cur_gr, "cur_mem_mhz": t.cur_mem, "max_gr_mhz": t.max_gr, "max_mem_mhz": t.max_mem,
    })
}

/// The memory clocks of `--query-supported-clocks=mem`, lowest first, each once.
fn parse_clock_list(text: &str) -> Vec<u32> {
    let mut v: Vec<u32> =
        text.lines().filter_map(|l| l.trim().parse::<u32>().ok()).filter(|c| (1..=100_000).contains(c)).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The memory clock floor that keeps the desktop smooth: of the card's own memory clocks, the one
/// closest to 48 %..55 % of its highest (on a tie the lower one). Without a list, half the highest,
/// at least 1500 MHz and never above the highest.
pub fn recommended_vram_floor_mhz(supported: &[u32], max_mem: u32) -> u32 {
    let (lo, hi) = (u64::from(max_mem) * 48 / 100, u64::from(max_mem) * 55 / 100);
    let distance = |c: u32| {
        let c = u64::from(c);
        if c < lo { lo - c } else { c.saturating_sub(hi) }
    };
    supported
        .iter()
        .copied()
        .filter(|c| *c > 0 && *c <= max_mem)
        .min_by_key(|c| (distance(*c), *c))
        .unwrap_or_else(|| (max_mem / 2).max(1500).min(max_mem))
}

/// The card's own clock ranges.
#[derive(Debug, Clone, PartialEq)]
struct Bounds {
    min_mem: u32,
    max_mem: u32,
    min_gr: u32,
    max_gr: u32,
    supported: Vec<u32>,
    floor: u32,
}

impl Bounds {
    fn new(t: Option<&Telemetry>, supported: Vec<u32>) -> Option<Self> {
        let max_mem = t.and_then(|t| t.max_mem).or(supported.last().copied())?;
        let max_gr = t.and_then(|t| t.max_gr)?;
        let min_mem = supported.first().copied().unwrap_or(MIN_MEM_MHZ).min(max_mem);
        let floor = recommended_vram_floor_mhz(&supported, max_mem).max(min_mem);
        Some(Self { min_mem, max_mem, min_gr: MIN_GR_MHZ.min(max_gr), max_gr, supported, floor })
    }

    fn mem_ok(&self, mhz: u32) -> bool {
        (self.min_mem..=self.max_mem).contains(&mhz)
    }

    fn gr_ok(&self, mhz: u32) -> bool {
        (self.min_gr..=self.max_gr).contains(&mhz)
    }

    /// The memory floor of a mode; a custom floor must lie in the card's range (`0` = stock).
    fn floor_of(&self, mode: &str, custom: u32) -> Result<Option<u32>> {
        Ok(match mode {
            "stock" => None,
            "snappy" => Some(self.floor),
            "max" => Some(self.max_mem),
            _ if custom == 0 => None,
            _ if self.mem_ok(custom) => Some(custom),
            _ => {
                return Err(HelperError::invalid(format!(
                    "a memory floor of {custom} MHz is outside the card's range {} to {} MHz",
                    self.min_mem, self.max_mem
                )))
            }
        })
    }

    /// `0` = no cap.
    fn cap_of(&self, cap: u32) -> Result<Option<u32>> {
        match cap {
            0 => Ok(None),
            c if self.gr_ok(c) => Ok(Some(c)),
            c => Err(HelperError::invalid(format!(
                "a core clock cap of {c} MHz is outside the card's range {} to {} MHz", self.min_gr, self.max_gr
            ))),
        }
    }
}

/// The kept clock policy (`/etc/nfua/gpu-clocks.json`).
#[derive(Debug, Clone, PartialEq)]
struct Policy {
    mode: String,
    vram_floor: Option<u32>,
    core_cap: Option<u32>,
    /// False while the user's own custom clocks stand: power plans leave them alone.
    follow_plan: bool,
    persist: bool,
    /// The power plan that set this policy, if one did.
    plan: Option<String>,
}

impl Policy {
    /// What the boot job does when nothing was chosen yet.
    fn boot_default() -> Self {
        Self { mode: "snappy".into(), vram_floor: None, core_cap: None, follow_plan: true, persist: false, plan: None }
    }

    /// `None` for an unreadable or unknown form: treated as never chosen.
    fn parse(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let mode = v["mode"].as_str().filter(|m| MODES.contains(m))?.to_string();
        let mhz = |k: &str| v[k].as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
        let plan = v["plan"].as_str().filter(|p| PLANS.contains(p)).map(str::to_string);
        Some(Self {
            vram_floor: mhz("vram_floor_mhz"),
            core_cap: mhz("core_cap_mhz"),
            follow_plan: v["follow_power_plan"].as_bool().unwrap_or(mode != "custom"),
            persist: v["persist"].as_bool().unwrap_or(true),
            plan,
            mode,
        })
    }

    fn to_json(&self, card: &str) -> Value {
        json!({
            "mode": self.mode, "vram_floor_mhz": self.vram_floor, "core_cap_mhz": self.core_cap,
            "follow_power_plan": self.follow_plan, "persist": self.persist, "plan": self.plan, "card": card,
        })
    }
}

/// A boot unit of this helper: where it lives, how it is named, the job it starts.
struct BootUnit {
    file: &'static str,
    name: &'static str,
    exec: &'static str,
    text: fn() -> String,
    /// For the messages: "clocks", "processor clocks".
    what: &'static str,
}

const GPU_BOOT: BootUnit =
    BootUnit { file: CLOCK_UNIT, name: CLOCK_UNIT_NAME, exec: BOOT_EXEC, text: clock_unit, what: "clocks" };

fn clock_unit() -> String {
    format!(
        "[Unit]\nDescription=NFUA OS graphics card clock policy (Settings > Display > Graphics)\n\
         After=nvidia-persistenced.service\nWants=nvidia-persistenced.service\n\
         ConditionPathExists=/sys/class/drm\nConditionACPower=true\n\n\
         [Service]\nType=oneshot\nExecStart={BOOT_EXEC}\nRemainAfterExit=yes\n\n\
         [Install]\nWantedBy=multi-user.target\n"
    )
}

/// The clock mode a power plan stands for.
fn plan_mode(plan: &str) -> &'static str {
    match plan {
        "power-saver" => "stock",
        "balanced" | "performance" => "snappy",
        _ => "max",
    }
}

/// The NVIDIA memory clock mode of a power plan on AC power. Every plan but `max-performance`
/// keeps the snappy anti-jelly floor: dropping the memory clock to its 405 MHz idle state on AC
/// brings back the wake-up stutter on high refresh desktops. Only the user's own explicit
/// `stock` / `adaptive` choice (`explicit_stock`) frees it; battery power is handled before this.
fn ac_plan_mode(plan: &str, explicit_stock: bool) -> &'static str {
    match plan_mode(plan) {
        "stock" if !explicit_stock => "snappy",
        m => m,
    }
}

/// The user chose stock (adaptive) clocks in the kept policy: `"mode": "stock"` or the scheduler's
/// spelling `"mode": "adaptive"`, set by the user and not by a power plan (`plan` empty).
fn explicit_stock_text(text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let mode = v["mode"].as_str().unwrap_or("");
    let by_plan = v["plan"].as_str().is_some_and(|p| !p.is_empty());
    (mode.eq_ignore_ascii_case("stock") || mode.eq_ignore_ascii_case("adaptive")) && !by_plan
}

/// The snappy memory floor: the kept snappy floor when the card still has it, else the card's own
/// recommendation.
fn snappy_floor(b: &Bounds, saved: Option<&Policy>) -> u32 {
    saved
        .filter(|p| p.mode == "snappy")
        .and_then(|p| p.vram_floor)
        .filter(|f| b.mem_ok(*f))
        .unwrap_or(b.floor)
}

/// The AMD `power_dpm_force_performance_level` for a power plan.
/// Never writes `profile_standard`, which locks SCLK/MCLK to fixed mid-range profiling clocks.
fn amd_level(plan: &str) -> &'static str {
    match plan {
        "power-saver" => "low",
        "balanced" | "performance" => "auto",
        _ => "high",
    }
}

/// Parse the numeric mode ID of `wanted` (e.g. `"3D_FULL_SCREEN"`) from `amdgpu`
/// `pp_power_profile_mode` sysfs output, handling `*` active markers and `:` suffixes.
fn parse_amd_power_profile_id(text: &str, wanted: &str) -> Option<u32> {
    for line in text.lines() {
        let mut toks = line.split_whitespace();
        let Some(id) = toks.next().and_then(|t| t.parse::<u32>().ok()) else {
            continue;
        };
        let Some(raw_name) = toks.next() else {
            continue;
        };
        let name = raw_name.trim_end_matches([':', '*']);
        if name == wanted {
            return Some(id);
        }
    }
    None
}

/// The plan the boot job stands for: the one that set the kept policy, else the one of its mode.
fn boot_plan(p: &Policy) -> &str {
    match (p.plan.as_deref(), p.mode.as_str()) {
        (Some(plan), _) => plan,
        (None, "stock") => "power-saver",
        (None, "max") => "max-performance",
        _ => "balanced",
    }
}

/// The Intel graphics clock floor (GT min, MHz) of a plan, from the lowest (RPn) to the highest (RP0).
/// On battery, power-saver, or laptop balanced, leaves `gt_min_freq_mhz` at hardware default (`RPn`).
fn intel_floor(plan: &str, laptop: bool, battery: bool, rpn: u32, rp0: u32) -> u32 {
    let span = u64::from(rp0.saturating_sub(rpn));
    let up = |pct: u64| rpn.saturating_add(u32::try_from(span * pct / 100).unwrap_or(u32::MAX));
    if battery || plan == "power-saver" || (laptop && plan == "balanced") {
        return rpn;
    }
    match plan {
        "balanced" => up(50),
        "performance" => up(70),
        _ => rp0,
    }
}

/// One graphics tile of an Intel card: `i915` has one per card, `xe` one per `tileN/gtN`.
#[derive(Debug, Clone)]
struct IntelGt {
    card: String,
    driver: &'static str,
    min_file: PathBuf,
    /// The current upper limit (the floor must never pass it).
    max_file: PathBuf,
    rpn: u32,
    rp0: u32,
}

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|t| t.trim().to_string())
}

pub struct Gpu {
    cfg: Config,
    runner: Arc<dyn Runner>,
    clocks: Mutex<()>,
    /// One processor clock change at a time.
    cpu: Mutex<()>,
    /// In-memory live GPU plan (`(mode, plan)`) applied via `ApplyPowerPlan` without overwriting `/etc/nfua/gpu-clocks.json`.
    runtime_gpu_plan: Mutex<Option<(String, String)>>,
    /// In-memory live GPU policy applied via `SetClockPolicy(..., persist=false)` without overwriting `/etc/nfua/gpu-clocks.json`.
    runtime_gpu_policy: Mutex<Option<Policy>>,
    /// In-memory live CPU plan applied via `ApplyCpuPowerPlan` without overwriting `/etc/nfua/cpu-clocks.json`.
    runtime_cpu_plan: Mutex<Option<String>>,
    /// In-memory live CPU policy applied via `SetCpuClockPolicy(..., persist=false)` without overwriting `/etc/nfua/cpu-clocks.json`.
    runtime_cpu_policy: Mutex<Option<CpuPolicy>>,
}

impl Gpu {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self {
            cfg,
            runner,
            clocks: Mutex::new(()),
            cpu: Mutex::new(()),
            runtime_gpu_plan: Mutex::new(None),
            runtime_gpu_policy: Mutex::new(None),
            runtime_cpu_plan: Mutex::new(None),
            runtime_cpu_policy: Mutex::new(None),
        }
    }

    fn smi(&self, words: &[&str]) -> Result<String> {
        let o = self.runner.run(Tool::GpuSmi, words).map_err(HelperError::failed)?;
        if o.ok { Ok(o.stdout) } else { Err(HelperError::failed(format!("the card tool: {}", o.why()))) }
    }

    /// The card that drives the desktop, else the one with the lowest bus address.
    fn card(&self) -> Result<Card> {
        let text = self.smi(&["--query-gpu=index,pci.bus_id,name", "--format=csv,noheader"])?;
        let mut all: Vec<Card> = text
            .lines()
            .filter_map(|l| {
                let mut f = l.splitn(3, ',').map(str::trim);
                let (index, bus, name) = (f.next()?.parse().ok()?, f.next()?, f.next()?);
                is_bus(bus).then(|| Card { index, bus: bus.into(), name: name.into(), count: 0 })
            })
            .collect();
        all.sort_by_key(|c| normal_bus(&c.bus));
        let count = all.len();
        let screen = all.iter().position(|c| {
            let f = self.cfg.path(&format!("/sys/bus/pci/devices/{}/boot_vga", normal_bus(&c.bus)));
            std::fs::read_to_string(f).is_ok_and(|t| t.trim() == "1")
        });
        if count == 0 {
            return Err(HelperError::failed("the card tool lists no card"));
        }
        Ok(Card { count, ..all.swap_remove(screen.unwrap_or(0)) })
    }

    fn limits(&self, c: &Card) -> Result<Limits> {
        let query = "--query-gpu=power.limit,power.default_limit,power.min_limit,power.max_limit";
        let text = self.smi(&["-i", &c.bus, query, "--format=csv,noheader,nounits"])?;
        let n: Option<Vec<f64>> =
            text.lines().next().unwrap_or("").split(',').map(|x| x.trim().parse().ok().filter(|v: &f64| v.is_finite())).collect();
        match n.as_deref() {
            Some([current, default, min, max]) => {
                Ok(Limits { current: *current, default: *default, min: *min, max: *max })
            }
            _ => Err(HelperError::failed("the card tool gave no power limits")),
        }
    }

    fn unit(&self, c: &Card) -> Unit {
        let text = match read_optional(&self.cfg.path(UNIT)) {
            Ok(Some(t)) => t,
            Ok(None) => return Unit::Missing,
            Err(_) => return Unit::Foreign,
        };
        let found: Vec<(usize, Option<&str>, f64)> =
            text.lines().enumerate().filter_map(|(i, l)| exec_line(l).map(|(id, w, _)| (i, id, w))).collect();
        let [(line, id, watts)] = found[..] else { return Unit::Foreign };
        let mine = match id {
            Some(id) => id.parse().map_or_else(|_| normal_bus(id) == normal_bus(&c.bus), |n: u32| n == c.index),
            None => c.count == 1,
        };
        if mine { Unit::Ours { line, watts, text } } else { Unit::Foreign }
    }

    fn info_json(&self) -> Result<Value> {
        if self.nvidia_rtd3_suspended() {
            return Ok(json!({
                "version": SERVICE_VERSION,
                "nvidia_rtd3_suspended": true,
                "limits": Value::Null,
                "unit": UNIT,
                "unit_value": Value::Null,
                "unit_state": "missing",
                "card": Value::Null,
                "telemetry": Value::Null,
                "clocks": self.clocks_json(None, Vec::new()),
            }));
        }
        let c = self.card()?;
        let l = self.limits(&c)?;
        let (state, watts) = match self.unit(&c) {
            Unit::Missing => ("missing", None),
            Unit::Foreign => ("foreign", None),
            Unit::Ours { watts, .. } => ("ours", Some(watts)),
        };
        let t = self.telemetry(&c);
        let clocks = self.clocks_json(t.as_ref(), self.supported_mem(&c));
        Ok(json!({
            "version": SERVICE_VERSION,
            "limits": {"current": l.current, "default": l.default, "min": l.min, "max": l.max},
            "unit": UNIT, "unit_value": watts, "unit_state": state,
            "card": {"bus": c.bus, "index": c.index, "name": c.name, "cards": c.count},
            "telemetry": t.as_ref().map(telemetry_json),
            "clocks": clocks,
        }))
    }

    fn check(&self, watts: u32) -> Result<(Card, Limits)> {
        let c = self.card()?;
        let l = self.limits(&c)?;
        if f64::from(watts) < l.min || f64::from(watts) > l.max {
            return Err(HelperError::invalid(format!(
                "{watts} W is outside the card's range {} to {} W", l.min, l.max
            )));
        }
        Ok((c, l))
    }

    /// Keep the value for the next start: `(kept, what was done)`.
    fn persist(&self, c: &Card, watts: u32) -> Result<(bool, String)> {
        let fail = |e: std::io::Error| HelperError::failed(format!("the limit is set, but {UNIT} was not written: {e}"));
        let file = self.cfg.path(UNIT);
        let systemctl = |words: &[&str]| match self.runner.run(Tool::Systemctl, words) {
            Ok(o) if o.ok => None,
            Ok(o) => Some(o.why()),
            Err(e) => Some(e),
        };
        match self.unit(c) {
            Unit::Foreign => Ok((false, format!(
                "{UNIT} does not set the limit of this card ({}): left alone, the limit lasts until the next restart", c.bus
            ))),
            Unit::Ours { line, text, .. } => {
                let dir = self.cfg.state_dir(INFO.state_dir);
                let first = dir.join(format!("{UNIT_NAME}.original"));
                if !first.exists() {
                    store::ensure_dir(&dir, 0o755).and_then(|()| store::write_atomic(&first, text.as_bytes(), 0o644)).map_err(fail)?;
                }
                let edited: Vec<String> = text
                    .lines()
                    .enumerate()
                    .map(|(i, l)| match exec_line(l) {
                        Some((_, _, head)) if i == line => format!("{head}{watts}"),
                        _ => l.to_string(),
                    })
                    .collect();
                store::write_atomic(&file, with_conditions(&edited.join("\n")).as_bytes(), 0o644).map_err(fail)?;
                systemctl(&["daemon-reload"]);
                Ok((true, format!("boot value in {UNIT} changed to {watts} W")))
            }
            Unit::Missing => {
                store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755)
                    .and_then(|()| store::write_atomic(&file, new_unit(&c.bus, watts).as_bytes(), 0o644))
                    .map_err(fail)?;
                systemctl(&["daemon-reload"]);
                Ok(match systemctl(&["enable", UNIT_NAME]) {
                    None => (true, format!("{UNIT} created and enabled ({watts} W at boot)")),
                    Some(e) => (false, format!("{UNIT} written, but it could not be enabled: {e}")),
                })
            }
        }
    }

    fn set(&self, watts: u32) -> Result<Value> {
        // Asked again: the card may have changed while the password was typed.
        let (c, before) = self.check(watts)?;
        self.smi(&["-i", &c.bus, "-pl", &watts.to_string()])?;
        let (kept, detail) = self.persist(&c, watts)?;
        Ok(json!({
            "applied": watts, "previous": before.current, "persisted": kept, "unit": UNIT, "detail": detail,
            "card": c.bus,
        }))
    }
}

/// The clock policy.
impl Gpu {
    fn telemetry(&self, c: &Card) -> Option<Telemetry> {
        self.smi(&["-i", &c.bus, TELEMETRY, NOUNITS]).ok().and_then(|t| parse_telemetry(&t))
    }

    fn supported_mem(&self, c: &Card) -> Vec<u32> {
        self.smi(&["-i", &c.bus, "--query-supported-clocks=mem", NOUNITS]).map(|t| parse_clock_list(&t)).unwrap_or_default()
    }

    fn bounds(&self, c: &Card) -> Option<Bounds> {
        Bounds::new(self.telemetry(c).as_ref(), self.supported_mem(c))
    }

    fn policy(&self) -> Option<Policy> {
        read_optional(&self.cfg.path(CLOCK_FILE)).ok().flatten().and_then(|t| Policy::parse(&t))
    }

    fn effective_policy(&self) -> Option<Policy> {
        self.runtime_gpu_policy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .or_else(|| self.policy())
    }

    /// The user explicitly chose stock (adaptive) clocks: a runtime `SetClockPolicy("stock")`, or a
    /// kept `/etc/nfua/gpu-clocks.json` with `"mode": "stock"` / `"adaptive"` not set by a plan.
    fn explicit_stock(&self) -> bool {
        if let Some(p) = self.runtime_gpu_policy.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            return p.mode == "stock" && p.plan.is_none();
        }
        read_optional(&self.cfg.path(CLOCK_FILE)).ok().flatten().is_some_and(|t| explicit_stock_text(&t))
    }

    fn save_policy(&self, p: &Policy, card: &str) -> std::io::Result<()> {
        let file = self.cfg.path(CLOCK_FILE);
        store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755)?;
        let text = serde_json::to_string_pretty(&p.to_json(card)).unwrap_or_default() + "\n";
        store::write_atomic(&file, text.as_bytes(), 0o644)
    }

    /// `(a battery of the computer itself, a charger online)`. Batteries with `scope=Device` belong to
    /// wireless mice, keyboards and game pads, never to the computer; so do their chargers.
    fn power_supplies(&self) -> (bool, bool) {
        let (mut battery, mut charger) = (false, false);
        for d in safety::list(&self.cfg.path("/sys/class/power_supply")) {
            if read_trim(&d.join("scope")).is_some_and(|s| s.eq_ignore_ascii_case("Device")) {
                continue;
            }
            let kind = read_trim(&d.join("type")).unwrap_or_default();
            if kind.eq_ignore_ascii_case("Battery") {
                battery = true;
            } else if kind.eq_ignore_ascii_case("Mains") || kind.to_ascii_uppercase().starts_with("USB") {
                // USB-C chargers show as `USB`, `USB_C` or `USB_PD` on many laptops.
                charger |= read_trim(&d.join("online")).as_deref() == Some("1");
            }
        }
        (battery, charger)
    }

    /// A laptop (or tablet, convertible): a battery of the computer itself, else a portable chassis in
    /// the firmware tables. Everything else is a desktop.
    pub(crate) fn is_laptop(&self) -> bool {
        self.power_supplies().0
            || read_trim(&self.cfg.path("/sys/class/dmi/id/chassis_type"))
                .and_then(|t| t.parse::<u32>().ok())
                .is_some_and(|t| LAPTOP_CHASSIS.contains(&t))
    }

    /// A laptop running from its battery: no charger online. A desktop is never on battery.
    pub(crate) fn on_battery(&self) -> bool {
        self.is_laptop() && !self.power_supplies().1
    }

    fn form_factor(&self) -> &'static str {
        if self.is_laptop() { "laptop" } else { "desktop" }
    }

    fn boot_persisted(&self) -> bool {
        self.cfg.path(CLOCK_UNIT).is_file()
    }

    fn clocks_json(&self, t: Option<&Telemetry>, supported: Vec<u32>) -> Value {
        let b = Bounds::new(t, supported.clone());
        let p = self.effective_policy();
        let follow = p.as_ref().is_none_or(|p| p.follow_plan);
        let rt = if follow {
            self.runtime_gpu_plan.lock().unwrap_or_else(PoisonError::into_inner).clone()
        } else {
            None
        };
        let min_mem = supported.first().copied().unwrap_or(MIN_MEM_MHZ);
        let mode_str = rt
            .as_ref()
            .map(|(m, _)| m.as_str())
            .unwrap_or_else(|| p.as_ref().map_or("stock", |p| p.mode.as_str()));
        let plan_opt = rt
            .as_ref()
            .map(|(_, pl)| pl.clone())
            .or_else(|| p.as_ref().and_then(|p| p.plan.clone()));
        json!({
            "recommended_vram_floor_mhz": b.as_ref().map(|b| b.floor),
            "min_mem_mhz": b.as_ref().map_or(min_mem, |b| b.min_mem),
            "max_mem_mhz": b.as_ref().map(|b| b.max_mem).or(t.and_then(|t| t.max_mem)).or(supported.last().copied()),
            "min_gr_mhz": b.as_ref().map_or(MIN_GR_MHZ, |b| b.min_gr),
            "max_gr_mhz": t.and_then(|t| t.max_gr),
            "supported_mem_clocks": supported,
            "mode": mode_str,
            "vram_floor_mhz": p.as_ref().and_then(|p| p.vram_floor),
            "core_cap_mhz": p.as_ref().and_then(|p| p.core_cap),
            "follow_power_plan": follow,
            "plan": plan_opt,
            "boot_persisted": self.boot_persisted(),
            "on_battery": self.on_battery(),
            "form_factor": self.form_factor(),
        })
    }

    /// The card and the checked values of `SetClockPolicy`: `(card, ranges, memory floor, core cap)`.
    fn clock_check(&self, mode: &str, floor: u32, cap: u32) -> Result<(Card, Bounds, Option<u32>, Option<u32>)> {
        if !MODES.contains(&mode) {
            return Err(HelperError::invalid(format!(
                "unknown clock mode {:?}: one of {}", super::brief(mode), MODES.join(", ")
            )));
        }
        let c = self.card()?;
        let b = self.bounds(&c).ok_or_else(|| HelperError::failed("the card tool gave no clock ranges"))?;
        let floor = b.floor_of(mode, floor)?;
        let cap = b.cap_of(cap)?;
        Ok((c, b, floor, cap))
    }

    /// Lock (or free) the memory clock from `floor` to the highest, and cap (or free) the core clock.
    /// If the core clock step fails after memory clock succeeded, restores `prev_floor`.
    fn apply_clocks_inner(
        &self,
        c: &Card,
        b: &Bounds,
        floor: Option<u32>,
        cap: Option<u32>,
        prev_floor: Option<u32>,
    ) -> Result<Vec<String>> {
        let mem = floor.map(|f| format!("{},{}", f.clamp(b.min_mem, b.max_mem), b.max_mem));
        let gr = cap.map(|g| format!("{},{}", b.min_gr, g.clamp(b.min_gr, b.max_gr)));
        let mem_step: Vec<&str> = match &mem {
            Some(m) => vec!["-i", &c.bus, "-lmc", m],
            None => vec!["-i", &c.bus, "-rmc"],
        };
        let gr_step: Vec<&str> = match &gr {
            Some(g) => vec!["-i", &c.bus, "-lgc", g],
            None => vec!["-i", &c.bus, "-rgc"],
        };
        let mut done = Vec::new();
        self.smi(&mem_step)?;
        done.push(mem_step[2..].join(" "));
        if let Err(e) = self.smi(&gr_step) {
            // Roll back the memory clock change so we do not leave clocks half-applied.
            match prev_floor {
                Some(pf) => {
                    let prev_m = format!("{},{}", pf.clamp(b.min_mem, b.max_mem), b.max_mem);
                    let _ = self.smi(&["-i", &c.bus, "-lmc", &prev_m]);
                }
                None => {
                    let _ = self.smi(&["-i", &c.bus, "-rmc"]);
                }
            }
            return Err(e);
        }
        done.push(gr_step[2..].join(" "));
        Ok(done)
    }

    fn apply_clocks(&self, c: &Card, b: &Bounds, floor: Option<u32>, cap: Option<u32>) -> Result<Vec<String>> {
        let prev_floor = self.effective_policy().and_then(|p| match p.mode.as_str() {
            "custom" => p.vram_floor.filter(|f| b.mem_ok(*f)),
            m => b.floor_of(m, 0).ok().flatten(),
        });
        self.apply_clocks_inner(c, b, floor, cap, prev_floor)
    }

    /// The boot unit on (`true`) or off: `(kept at boot, what was done)`. A unit of that name that
    /// does not start this helper is left alone.
    fn keep_clocks(&self, on: bool) -> Result<(bool, String)> {
        self.keep_unit(&GPU_BOOT, on)
    }

    /// A boot unit of this helper on or off; shared by the card and the processor.
    fn keep_unit(&self, u: &BootUnit, on: bool) -> Result<(bool, String)> {
        let file = self.cfg.path(u.file);
        let systemctl = |words: &[&str]| match self.runner.run(Tool::Systemctl, words) {
            Ok(o) if o.ok => None,
            Ok(o) => Some(o.why()),
            Err(e) => Some(e),
        };
        let fail = |e: std::io::Error| HelperError::failed(format!("the {} are set, but {}: {e}", u.what, u.file));
        let old = read_optional(&file).map_err(fail)?;
        if old.as_ref().is_some_and(|t| !t.contains(u.exec)) {
            return Ok((false, format!("{} is not this helper's: left alone", u.file)));
        }
        if on {
            store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755)
                .and_then(|()| store::write_atomic(&file, (u.text)().as_bytes(), 0o644))
                .map_err(fail)?;
            systemctl(&["daemon-reload"]);
            return Ok(match systemctl(&["enable", u.name]) {
                None => (true, format!("{} enabled: the {} are set again at every start on AC power", u.file, u.what)),
                Some(e) => (false, format!("{} written, but it could not be enabled: {e}", u.file)),
            });
        }
        if old.is_none() {
            return Ok((false, format!("the {} last until the next restart", u.what)));
        }
        systemctl(&["disable", u.name]);
        std::fs::remove_file(&file).map_err(fail)?;
        systemctl(&["daemon-reload"]);
        Ok((false, format!("{} removed: the {} last until the next restart", u.file, u.what)))
    }

    fn set_clocks(&self, mode: &str, floor: u32, cap: u32, persist: bool) -> Result<Value> {
        let _one = self.clocks.lock().unwrap_or_else(PoisonError::into_inner);
        // Asked again: the card may have changed while the password was typed.
        let (c, b, floor, cap) = self.clock_check(mode, floor, cap)?;
        let commands = self.apply_clocks(&c, &b, floor, cap)?;
        let keep = persist && !(mode == "stock" && cap.is_none());
        let policy = Policy {
            mode: mode.into(),
            vram_floor: floor,
            core_cap: cap,
            follow_plan: mode != "custom",
            persist: keep,
            plan: None,
        };
        if persist {
            self.save_policy(&policy, &c.bus)
                .map_err(|e| HelperError::failed(format!("the clocks are set, but {CLOCK_FILE} was not written: {e}")))?;
            *self.runtime_gpu_policy.lock().unwrap_or_else(PoisonError::into_inner) = None;
        } else {
            // Runtime-only override: never overwrite persistent `/etc/nfua/gpu-clocks.json` under auth_admin_keep.
            *self.runtime_gpu_policy.lock().unwrap_or_else(PoisonError::into_inner) = Some(policy.clone());
        }
        *self.runtime_gpu_plan.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let (persisted, detail) = self.keep_clocks(keep)?;
        Ok(json!({
            "mode": mode, "vram_floor_mhz": floor, "core_cap_mhz": cap, "max_mem_mhz": b.max_mem,
            "follow_power_plan": policy.follow_plan, "persisted": persisted, "boot_unit": CLOCK_UNIT,
            "detail": detail, "commands": commands, "card": c.bus,
        }))
    }

    /// The AMD cards' performance level files (skipping RTD3-suspended discrete GPUs on hybrid laptops).
    fn amd_cards(&self) -> Vec<PathBuf> {
        self.drm_cards(AMD_VENDOR)
            .into_iter()
            .filter(|d| read_trim(&d.join("device/power/runtime_status")).as_deref() != Some("suspended"))
            .map(|d| d.join(AMD_LEVEL))
            .filter(|f| f.is_file())
            .collect()
    }

    fn apply_plan(&self, plan: &str) -> Result<Value> {
        let _one = self.clocks.lock().unwrap_or_else(PoisonError::into_inner);
        let saved = self.effective_policy();
        let battery = self.on_battery();
        if saved.as_ref().is_some_and(|p| !p.follow_plan) {
            let mut v = json!({"skipped": true, "reason": "custom_override_active", "plan": plan});
            // Custom clock overrides target the NVIDIA card; hybrid laptop iGPUs still follow power
            // plans and AC/battery transitions so AC floors never stay stuck on battery.
            if let Some(i) = self.apply_integrated(plan, battery)? {
                v["integrated"] = i;
                v["on_battery"] = json!(battery);
            }
            return Ok(v);
        }
        // A sleeping card of a hybrid laptop: the card tool would wake it.
        let rtd3 = self.is_laptop() && self.nvidia_rtd3_suspended();
        let c = match (rtd3, self.card_unless(rtd3)) {
            (false, Some(c)) => c,
            _ => return self.apply_igpu_plan(plan, battery, rtd3),
        };
        if battery {
            let nv_res = self.smi(&["-i", &c.bus, "-rmc"]);
            // Always tune integrated graphics on battery even if the NVIDIA step fails.
            let igpu = self.apply_integrated(plan, true);
            nv_res?;
            let mut v = json!({
                "plan": plan, "applied_mode": "stock", "on_battery": true, "vendor": "nvidia",
                "commands": ["-rmc"], "card": c.bus,
            });
            if let Some(i) = igpu? {
                v["integrated"] = i;
            }
            return Ok(v);
        }
        let nv_res: Result<NvApplied> = (|| {
            let b = self.bounds(&c).ok_or_else(|| HelperError::failed("the card tool gave no clock ranges"))?;
            let cap = saved.as_ref().and_then(|p| p.core_cap).filter(|g| b.gr_ok(*g));
            // On AC power the anti-jelly floor stays unless the user chose stock clocks themselves.
            let mode = ac_plan_mode(plan, self.explicit_stock());
            let floor = match mode {
                "snappy" => Some(snappy_floor(&b, saved.as_ref())),
                m => b.floor_of(m, 0)?,
            };
            let commands = self.apply_clocks(&c, &b, floor, cap)?;
            Ok((floor, cap, mode, commands))
        })();
        // Always tune integrated graphics even if the NVIDIA step fails.
        let igpu = self.apply_integrated(plan, false);
        let (floor, cap, mode, commands) = nv_res?;
        // Runtime live tuning only: passwordless `ApplyPowerPlan` (`allow_active=yes`) must NEVER
        // persistently overwrite `/etc/nfua/gpu-clocks.json`.
        *self.runtime_gpu_plan.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((mode.to_string(), plan.to_string()));
        let mut v = json!({
            "plan": plan, "applied_mode": mode, "on_battery": false, "vendor": "nvidia", "vram_floor_mhz": floor,
            "core_cap_mhz": cap, "commands": commands, "card": c.bus, "saved": false,
        });
        if let Some(i) = igpu? {
            v["integrated"] = i;
        }
        Ok(v)
    }

    /// The NVIDIA card, unless it must not be woken.
    fn card_unless(&self, sleeping: bool) -> Option<Card> {
        if sleeping { None } else { self.card().ok() }
    }

    /// The `cardN` folders below `/sys/class/drm` of one maker (connector folders left out).
    fn drm_cards(&self, vendor: &str) -> Vec<PathBuf> {
        safety::list(&self.cfg.path("/sys/class/drm"))
            .into_iter()
            .filter(|d| {
                let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name.strip_prefix("card").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                    && read_trim(&d.join("device/vendor")).as_deref() == Some(vendor)
            })
            .collect()
    }

    /// True when the computer has NVIDIA graphics and every one of them sleeps in runtime D3
    /// (`power/runtime_status` = `suspended`). Reading these files never wakes a card.
    fn nvidia_rtd3_suspended(&self) -> bool {
        let pci = safety::list(&self.cfg.path("/sys/bus/pci/devices")).into_iter().filter(|d| {
            read_trim(&d.join("vendor")).as_deref() == Some(NVIDIA_VENDOR)
                && read_trim(&d.join("class")).is_some_and(|c| c.starts_with("0x03"))
        });
        let drm = self.drm_cards(NVIDIA_VENDOR).into_iter().map(|d| d.join("device"));
        let states: Vec<Option<String>> = pci.chain(drm).map(|d| read_trim(&d.join("power/runtime_status"))).collect();
        !states.is_empty() && states.iter().all(|s| s.as_deref() == Some("suspended"))
    }

    /// Every Intel graphics tile with a readable clock range.
    fn intel_gts(&self) -> Vec<IntelGt> {
        let mut gts = Vec::new();
        for d in self.drm_cards(INTEL_VENDOR) {
            let card = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let mhz = |p: PathBuf| read_trim(&p).and_then(|t| t.parse::<u32>().ok()).filter(|m| *m > 0);
            let mut add = |driver, dir: &Path, [rpn, rp0, min, max]: [&str; 4]| {
                let (min_file, max_file) = (dir.join(min), dir.join(max));
                if let (Some(rpn), Some(rp0), true) = (mhz(dir.join(rpn)), mhz(dir.join(rp0)), min_file.is_file()) {
                    if rp0 >= rpn {
                        gts.push(IntelGt { card: card.clone(), driver, min_file, max_file, rpn, rp0 });
                    }
                }
            };
            add("i915", &d, ["gt_RPn_freq_mhz", "gt_RP0_freq_mhz", "gt_min_freq_mhz", "gt_max_freq_mhz"]);
            for tile in safety::list(&d.join("device")).into_iter().filter(|t| is_numbered(t, "tile")) {
                for gt in safety::list(&tile).into_iter().filter(|g| is_numbered(g, "gt")) {
                    add("xe", &gt.join("freq0"), ["rpn_freq", "rp0_freq", "min_freq", "max_freq"]);
                }
            }
        }
        gts
    }

    /// Set the Intel GT floors of a plan: one reply entry per tile.
    fn apply_intel(&self, gts: &[IntelGt], plan: &str, battery: bool) -> Result<Vec<Value>> {
        let laptop = self.is_laptop();
        let mut done = Vec::new();
        for g in gts {
            let max = read_trim(&g.max_file).and_then(|t| t.parse::<u32>().ok()).filter(|m| *m >= g.rpn);
            let floor = intel_floor(plan, laptop, battery, g.rpn, g.rp0).min(max.unwrap_or(g.rp0));
            store::write_attr(&g.min_file, &floor.to_string())
                .map_err(|e| HelperError::failed(format!("{} could not be set: {e}", g.min_file.display())))?;
            done.push(json!({
                "card": g.card, "driver": g.driver, "min_freq_mhz": floor, "rpn_mhz": g.rpn, "rp0_mhz": g.rp0,
            }));
        }
        Ok(done)
    }

    /// Set the AMD performance level (and optional `pp_power_profile_mode`, e.g. `3D_FULL_SCREEN`)
    /// on every AMD card: `(card names, whether a power profile mode was applied)`.
    ///
    /// In Linux `amdgpu`, selecting `pp_power_profile_mode` requires `power_dpm_force_performance_level`
    /// to be `"manual"` first (leaving dynamic clock scaling active under the chosen workload profile).
    /// If `pp_power_profile_mode` is absent, lacks the requested profile, or rejects the write, falls
    /// back cleanly to writing `level` (`"auto"`).
    fn apply_amd(&self, files: &[PathBuf], level: &str, profile: Option<&str>) -> Result<(Vec<String>, bool)> {
        let mut cards = Vec::new();
        let mut applied_profile = false;
        for f in files {
            let mut used_profile = false;
            if let Some(wanted) = profile {
                let pfile = f.with_file_name(AMD_POWER_PROFILE_FILE);
                if pfile.is_file() {
                    if let Some(mode_id) =
                        read_trim(&pfile).and_then(|t| parse_amd_power_profile_id(&t, wanted))
                    {
                        store::write_attr(f, "manual")
                            .map_err(|e| HelperError::failed(format!("{} could not be set: {e}", f.display())))?;
                        if store::write_attr(&pfile, &mode_id.to_string()).is_ok() {
                            used_profile = true;
                            applied_profile = true;
                        }
                    }
                }
            }
            if !used_profile {
                store::write_attr(f, level)
                    .map_err(|e| HelperError::failed(format!("{} could not be set: {e}", f.display())))?;
            }
            let card = f.ancestors().nth(2).and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned());
            cards.push(card.unwrap_or_default());
        }
        Ok((cards, applied_profile))
    }

    /// The AMD and Intel part of a plan; `None` without such graphics.
    fn apply_integrated(&self, plan: &str, battery: bool) -> Result<Option<Value>> {
        self.apply_integrated_inner(plan, battery, true)
    }

    fn apply_integrated_inner(
        &self,
        plan: &str,
        battery: bool,
        has_saved_policy: bool,
    ) -> Result<Option<Value>> {
        let (amd, intel) = (self.amd_cards(), self.intel_gts());
        if amd.is_empty() && intel.is_empty() {
            return Ok(None);
        }
        let mut v = json!({});
        if !amd.is_empty() {
            let level = if battery { "auto" } else { amd_level(plan) };
            let want_profile = (!battery && plan == "performance").then_some(AMD_PROFILE_3D);
            let (cards, profile_applied) = self.apply_amd(&amd, level, want_profile)?;
            let mut a = json!({
                "level": if profile_applied { "manual" } else { level },
                "cards": cards,
            });
            if profile_applied {
                a["power_profile"] = json!(AMD_PROFILE_3D);
            }
            v["amd"] = a;
        }
        if !intel.is_empty() {
            let intel_plan = if has_saved_policy { plan } else { "power-saver" };
            v["intel"] = json!(self.apply_intel(&intel, intel_plan, battery)?);
        }
        Ok(Some(v))
    }

    /// A plan without a usable NVIDIA card: the AMD level and the Intel GT floor.
    fn apply_igpu_plan(&self, plan: &str, battery: bool, rtd3: bool) -> Result<Value> {
        let Some(i) = self.apply_integrated(plan, battery)? else {
            let mut v = json!({"skipped": true, "reason": "no_supported_gpu", "plan": plan});
            if rtd3 {
                v["nvidia_rtd3_suspended"] = json!(true);
            }
            return Ok(v);
        };
        let mode = if battery { "stock" } else { plan_mode(plan) };
        let mut v = json!({"plan": plan, "applied_mode": mode, "on_battery": battery});
        if let Some(a) = i.get("amd") {
            v["vendor"] = json!("amd");
            v["level"] = a["level"].clone();
            v["cards"] = a["cards"].clone();
            if let Some(pp) = a.get("power_profile") {
                v["power_profile"] = pp.clone();
            }
        } else {
            v["vendor"] = json!("intel");
        }
        if let Some(intel) = i.get("intel") {
            v["intel"] = intel.clone();
        }
        if rtd3 {
            v["nvidia_rtd3_suspended"] = json!(true);
        }
        // Runtime live tuning only: passwordless `ApplyPowerPlan` never writes `/etc/nfua/gpu-clocks.json`.
        if !battery {
            *self.runtime_gpu_plan.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((mode.to_string(), plan.to_string()));
            v["saved"] = json!(false);
        }
        Ok(v)
    }
}

/// `tile0`, `gt1`: the prefix and a number.
fn is_numbered(p: &Path, prefix: &str) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(prefix))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

// ---- Processor clocks: cpufreq through sysfs only ----

const CPU_DIR: &str = "/sys/devices/system/cpu";
/// The kept processor policy, read by `GetCpuClockInfo`, the power plans and `--cpu-boot-apply`.
const CPU_FILE: &str = "/etc/nfua/cpu-clocks.json";
const CPU_UNIT: &str = "/etc/systemd/system/nfua-cpu-clocks.service";
const CPU_UNIT_NAME: &str = "nfua-cpu-clocks.service";
const CPU_BOOT_EXEC: &str = "/usr/libexec/nfua/nfua-helperd --cpu-boot-apply";
const CPU_MODES: &[&str] = &["power-saver", "balanced", "performance", "max-performance", "custom"];
/// `0` = turbo on.
const INTEL_NO_TURBO: &str = "/sys/devices/system/cpu/intel_pstate/no_turbo";
/// `1` = turbo (boost) on.
const CPUFREQ_BOOST: &str = "/sys/devices/system/cpu/cpufreq/boost";
/// SMBIOS chassis types of portable computers: portable, laptop, notebook, hand held, sub notebook,
/// tablet (30), convertible (31), detachable (32).
const LAPTOP_CHASSIS: &[u32] = &[8, 9, 10, 11, 14, 30, 31, 32];
const BIOS_LOCKED: &str = "CPU frequency scaling is locked in firmware/BIOS (fixed clock)";
const NO_CPUFREQ: &str = "CPU frequency scaling is not exposed by the kernel (locked in BIOS/firmware)";
/// Drivers that pick the frequency themselves from the energy preference (EPP): there `powersave` is
/// the dynamic governor. With every other driver the generic `powersave` pins the lowest clock.
const ACTIVE_DRIVERS: &[&str] = &["amd-pstate-epp", "intel_pstate"];

const CPU_BOOT: BootUnit = BootUnit {
    file: CPU_UNIT,
    name: CPU_UNIT_NAME,
    exec: CPU_BOOT_EXEC,
    text: cpu_unit,
    what: "processor clocks",
};

fn cpu_unit() -> String {
    format!(
        "[Unit]\nDescription=NFUA OS processor clock policy (Settings > System > Power)\n\
         ConditionPathExists=/sys/devices/system/cpu/cpu0/cpufreq\nConditionACPower=true\n\n\
         [Service]\nType=oneshot\nExecStart={CPU_BOOT_EXEC}\nRemainAfterExit=yes\n\n\
         [Install]\nWantedBy=multi-user.target\n"
    )
}

fn read_khz(p: &Path) -> Option<u32> {
    read_trim(p)?.parse::<u32>().ok().filter(|k| *k > 0)
}

fn words(p: &Path) -> Vec<String> {
    read_trim(p).map(|t| t.split_whitespace().map(str::to_string).collect()).unwrap_or_default()
}

/// One logical processor with its own cpufreq folder (all frequencies in kHz, as sysfs has them).
#[derive(Debug, Clone)]
struct Core {
    name: String,
    dir: PathBuf,
    hw_min: u32,
    hw_max: u32,
    min: u32,
    max: u32,
    cur: Option<u32>,
}

#[derive(Debug, Clone)]
struct Turbo {
    file: PathBuf,
    /// `no_turbo`: `1` means off.
    inverted: bool,
    on: Option<bool>,
}

/// What the kernel exposes of the processor's clocks.
#[derive(Debug, Clone)]
struct CpuFreq {
    cores: Vec<Core>,
    driver: Option<String>,
    governor: Option<String>,
    governors: Vec<String>,
    epp: Option<String>,
    epps: Vec<String>,
    turbo: Option<Turbo>,
}

impl CpuFreq {
    /// Lowest of all cores (hybrid processors have cores of several ranges).
    fn hw_min(&self) -> u32 {
        self.cores.iter().map(|c| c.hw_min).min().unwrap_or(0)
    }

    fn hw_max(&self) -> u32 {
        self.cores.iter().map(|c| c.hw_max).max().unwrap_or(0)
    }

    fn hw_min_mhz(&self) -> u32 {
        self.hw_min() / 1000
    }

    fn hw_max_mhz(&self) -> u32 {
        self.hw_max() / 1000
    }

    /// `pct` % of the highest clock, within the processor's range.
    fn pct(&self, pct: u64) -> u32 {
        let v = u64::from(self.hw_max()) * pct / 100;
        u32::try_from(v).unwrap_or(u32::MAX).clamp(self.hw_min(), self.hw_max())
    }

    fn active(&self) -> bool {
        self.driver.as_deref().is_some_and(|d| ACTIVE_DRIVERS.contains(&d))
    }

    /// The first of `wanted` this processor offers.
    fn pick(&self, wanted: &[&str]) -> Option<String> {
        wanted.iter().find(|w| self.governors.iter().any(|g| g == *w)).map(|w| w.to_string())
    }

    fn governor_for(&self, kind: Gov) -> Option<String> {
        let dynamic: &[&str] = if self.active() {
            &["powersave", "schedutil", "ondemand"]
        } else {
            &["schedutil", "ondemand", "conservative", "powersave"]
        };
        match kind {
            Gov::Performance => self.pick(&["performance"]).or_else(|| self.pick(dynamic)),
            Gov::Dynamic => self.pick(dynamic),
        }
    }

    fn epp_if(&self, epp: &str) -> Option<String> {
        self.epps.iter().any(|e| e == epp).then(|| epp.to_string())
    }

    /// The fixed preset of a power plan:
    /// - Active CPPC/HWP desktops (`amd-pstate-epp`, `intel_pstate`): keep `scaling_min_freq` at
    ///   `hw_min` so idle cores do not burn PPT/TDP thermal headroom or lower PB2/TVB boost clocks;
    ///   governor + EPP drive sub-millisecond ramp-up.
    /// - Legacy `acpi-cpufreq` desktops keep a modest floor (`30%` / `50%` / `100%`).
    /// - Laptops on AC lift the minimum floor safely (`35%` / `55%` / `70%`) without hard-locking
    ///   100% turbo at idle so thin-and-light chassis stay cool and quiet while boosting to full max.
    /// - Laptops on battery drop floors back down for full battery life.
    fn preset(&self, plan: &str, laptop: bool, battery: bool) -> CpuTarget {
        use Gov::{Dynamic, Performance};
        let (lo, hi) = (self.hw_min(), self.hw_max());
        let (min, max, gov, epp, turbo) = if laptop && battery {
            match plan {
                "power-saver" => (lo, self.pct(70), Dynamic, "power", false),
                "balanced" => (lo, hi, Dynamic, "balance_power", true),
                "performance" => (self.pct(30), hi, Dynamic, "balance_performance", true),
                _ => (self.pct(50), hi, Performance, "performance", true),
            }
        } else if laptop {
            match plan {
                "power-saver" => (lo, hi, Dynamic, "power", false),
                "balanced" => (self.pct(35), hi, Dynamic, "balance_performance", true),
                "performance" => (self.pct(55), hi, Performance, "performance", true),
                _ => (self.pct(70), hi, Performance, "performance", true),
            }
        } else if self.active() {
            match plan {
                "power-saver" => (lo, hi, Dynamic, "power", true),
                "balanced" => (lo, hi, Dynamic, "balance_performance", true),
                "performance" => (lo, hi, Performance, "performance", true),
                _ => (lo, hi, Performance, "performance", true),
            }
        } else {
            match plan {
                "power-saver" => (lo, hi, Dynamic, "power", true),
                "balanced" => (self.pct(30), hi, Dynamic, "balance_performance", true),
                "performance" => (self.pct(50), hi, Performance, "performance", true),
                _ => (hi, hi, Performance, "performance", true),
            }
        };
        // The "powersave" of power-saver is the energy-preference one only on active drivers; on the
        // others it would pin the lowest clock, so a dynamic governor is used there.
        let governor = if plan == "power-saver" && self.active() {
            self.pick(&["powersave"]).or_else(|| self.governor_for(gov))
        } else {
            self.governor_for(gov)
        };
        CpuTarget {
            min,
            max,
            governor,
            epp: self.epp_if(epp),
            turbo: self.turbo.as_ref().map(|_| turbo),
        }
    }
}

#[derive(Clone, Copy)]
enum Gov {
    /// The governor that follows the load (or the energy preference).
    Dynamic,
    Performance,
}

/// What to write: the clock range (kHz, each core clamps it to its own range) and, when set, the
/// governor, the energy preference and turbo.
#[derive(Debug, Clone, PartialEq)]
struct CpuTarget {
    min: u32,
    max: u32,
    governor: Option<String>,
    epp: Option<String>,
    turbo: Option<bool>,
}

impl CpuTarget {
    fn to_json(&self) -> Value {
        json!({
            "min_mhz": self.min / 1000, "max_mhz": self.max / 1000, "governor": self.governor,
            "epp": self.epp, "turbo_on": self.turbo,
        })
    }
}

/// The kept processor policy (`/etc/nfua/cpu-clocks.json`); clocks in MHz.
#[derive(Debug, Clone, PartialEq)]
struct CpuPolicy {
    mode: String,
    min_floor: Option<u32>,
    max_cap: Option<u32>,
    governor: Option<String>,
    epp: Option<String>,
    turbo: Option<bool>,
    /// False while the user's own custom clocks stand: power plans leave them alone.
    follow_plan: bool,
    persist: bool,
}

impl CpuPolicy {
    /// What the boot job does when nothing was chosen yet: the NFUA snappy default.
    fn boot_default() -> Self {
        Self::plan("balanced", false)
    }

    fn plan(plan: &str, persist: bool) -> Self {
        Self {
            mode: plan.into(),
            min_floor: None,
            max_cap: None,
            governor: None,
            epp: None,
            turbo: None,
            follow_plan: true,
            persist,
        }
    }

    /// `None` for an unreadable or unknown form: treated as never chosen.
    fn parse(text: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(text).ok()?;
        let mode = v["mode"].as_str().filter(|m| CPU_MODES.contains(m))?.to_string();
        let mhz = |k: &str| v[k].as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
        let word = |k: &str| {
            v[k].as_str()
                .filter(|w| !w.is_empty() && w.len() <= 40 && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
                .map(str::to_string)
        };
        Some(Self {
            min_floor: mhz("min_floor_mhz"),
            max_cap: mhz("max_cap_mhz"),
            governor: word("governor"),
            epp: word("epp"),
            turbo: v["turbo_on"].as_bool(),
            follow_plan: v["follow_power_plan"].as_bool().unwrap_or(mode != "custom"),
            persist: v["persist"].as_bool().unwrap_or(true),
            mode,
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "mode": self.mode, "min_floor_mhz": self.min_floor, "max_cap_mhz": self.max_cap,
            "governor": self.governor, "epp": self.epp, "turbo_on": self.turbo,
            "follow_power_plan": self.follow_plan, "persist": self.persist,
        })
    }
}

/// `model name` and the `cpu MHz` lines of `/proc/cpuinfo`.
fn parse_cpuinfo(text: &str) -> (Option<String>, Vec<f64>) {
    let mut model = None;
    let mut mhz = Vec::new();
    for l in text.lines() {
        let Some((k, v)) = l.split_once(':') else { continue };
        match k.trim() {
            "model name" if model.is_none() => model = Some(v.trim().to_string()),
            "cpu MHz" => mhz.extend(v.trim().parse::<f64>().ok().filter(|m| m.is_finite() && *m > 0.0)),
            _ => {}
        }
    }
    (model, mhz)
}

/// The processor clocks.
impl Gpu {
    /// Every `cpuN/cpufreq` folder with a readable range, lowest number first; `None` when the kernel
    /// exposes no frequency scaling (fixed clock in the firmware, or no driver).
    fn cpufreq(&self) -> Option<CpuFreq> {
        let mut cores: Vec<(u32, Core)> = safety::list(&self.cfg.path(CPU_DIR))
            .into_iter()
            .filter_map(|d| {
                let name = d.file_name()?.to_str()?.to_string();
                let n: u32 = name.strip_prefix("cpu").filter(|n| !n.is_empty())?.parse().ok()?;
                let dir = d.join("cpufreq");
                let hw_min = read_khz(&dir.join("cpuinfo_min_freq"))?;
                let hw_max = read_khz(&dir.join("cpuinfo_max_freq")).filter(|m| *m >= hw_min)?;
                let min = read_khz(&dir.join("scaling_min_freq")).unwrap_or(hw_min);
                let max = read_khz(&dir.join("scaling_max_freq")).unwrap_or(hw_max);
                let cur = read_khz(&dir.join("scaling_cur_freq"));
                Some((n, Core { name, dir, hw_min, hw_max, min, max, cur }))
            })
            .collect();
        cores.sort_by_key(|(n, _)| *n);
        let cores: Vec<Core> = cores.into_iter().map(|(_, c)| c).collect();
        let first = cores.first()?.dir.clone();
        let turbo = [(INTEL_NO_TURBO, true), (CPUFREQ_BOOST, false)].into_iter().find_map(|(f, inverted)| {
            let file = self.cfg.path(f);
            file.is_file().then(|| {
                let on = read_trim(&file).and_then(|t| match t.as_str() {
                    "0" => Some(inverted),
                    "1" => Some(!inverted),
                    _ => None,
                });
                Turbo { file, inverted, on }
            })
        });
        Some(CpuFreq {
            driver: read_trim(&first.join("scaling_driver")).filter(|d| !d.is_empty()),
            governor: read_trim(&first.join("scaling_governor")).filter(|g| !g.is_empty()),
            governors: words(&first.join("scaling_available_governors")),
            epp: read_trim(&first.join("energy_performance_preference")).filter(|e| !e.is_empty()),
            epps: words(&first.join("energy_performance_available_preferences")),
            turbo,
            cores,
        })
    }

    fn cpu_policy(&self) -> Option<CpuPolicy> {
        read_optional(&self.cfg.path(CPU_FILE)).ok().flatten().and_then(|t| CpuPolicy::parse(&t))
    }

    fn effective_cpu_policy(&self) -> Option<CpuPolicy> {
        self.runtime_cpu_policy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .or_else(|| self.cpu_policy())
    }

    fn save_cpu_policy(&self, p: &CpuPolicy) -> std::io::Result<()> {
        let file = self.cfg.path(CPU_FILE);
        store::ensure_dir(file.parent().unwrap_or(Path::new("/")), 0o755)?;
        let text = serde_json::to_string_pretty(&p.to_json()).unwrap_or_default() + "\n";
        store::write_atomic(&file, text.as_bytes(), 0o644)
    }

    fn cpu_info_json(&self) -> Value {
        let p = self.effective_cpu_policy();
        let follow = p.as_ref().is_none_or(|p| p.follow_plan);
        let rt_plan = if follow {
            self.runtime_cpu_plan.lock().unwrap_or_else(PoisonError::into_inner).clone()
        } else {
            None
        };
        let mode_str = rt_plan
            .as_deref()
            .unwrap_or_else(|| p.as_ref().map_or("balanced", |p| p.mode.as_str()));
        let (model, cpuinfo_mhz) = parse_cpuinfo(&read_trim(&self.cfg.path("/proc/cpuinfo")).unwrap_or_default());
        let mut v = json!({
            "version": SERVICE_VERSION,
            "available": false,
            "model_name": model,
            "form_factor": self.form_factor(),
            "on_battery": self.on_battery(),
            "mode": mode_str,
            "policy_saved": p.is_some(),
            "min_floor_mhz": p.as_ref().and_then(|p| p.min_floor),
            "max_cap_mhz": p.as_ref().and_then(|p| p.max_cap),
            "follow_power_plan": follow,
            "boot_persisted": self.cfg.path(CPU_UNIT).is_file(),
            "boot_unit": CPU_UNIT,
        });
        let extra = match self.cpufreq() {
            None => {
                let avg = (!cpuinfo_mhz.is_empty())
                    .then(|| (cpuinfo_mhz.iter().sum::<f64>() / cpuinfo_mhz.len() as f64).round() as u32);
                json!({
                    "bios_locked_note": BIOS_LOCKED, "driver": null, "cpu_count": 0,
                    "logical_cpus": cpuinfo_mhz.len(), "hw_min_mhz": null, "hw_max_mhz": null,
                    "cur_min_mhz": null, "cur_max_mhz": null, "cur_mhz_min": avg.and(cpuinfo_mhz
                        .iter().copied().reduce(f64::min).map(|m| m.round() as u32)),
                    "cur_mhz_avg": avg, "cur_mhz_max": avg.and(cpuinfo_mhz.iter().copied()
                        .reduce(f64::max).map(|m| m.round() as u32)),
                    "governor": null, "available_governors": [], "epp": null, "available_epp": [],
                    "turbo_supported": false, "turbo_on": null,
                })
            }
            Some(f) => {
                let cur: Vec<u32> = f.cores.iter().filter_map(|c| c.cur).map(|k| k / 1000).collect();
                let avg = (!cur.is_empty()).then(|| {
                    (cur.iter().map(|c| u64::from(*c)).sum::<u64>() as f64 / cur.len() as f64).round() as u32
                });
                let (laptop, battery) = (self.is_laptop(), self.on_battery());
                let presets: serde_json::Map<String, Value> =
                    PLANS.iter().map(|p| (p.to_string(), f.preset(p, laptop, battery).to_json())).collect();
                json!({
                    "available": true, "bios_locked_note": null, "driver": f.driver, "cpu_count": f.cores.len(),
                    "hw_min_mhz": f.hw_min_mhz(), "hw_max_mhz": f.hw_max_mhz(),
                    "cur_min_mhz": f.cores[0].min / 1000, "cur_max_mhz": f.cores[0].max / 1000,
                    "cur_mhz_min": cur.iter().min(), "cur_mhz_avg": avg, "cur_mhz_max": cur.iter().max(),
                    "governor": f.governor, "available_governors": f.governors,
                    "epp": f.epp, "available_epp": f.epps,
                    "turbo_supported": f.turbo.is_some(), "turbo_on": f.turbo.as_ref().and_then(|t| t.on),
                    "plan_presets": presets,
                })
            }
        };
        if let (Some(v), Value::Object(extra)) = (v.as_object_mut(), extra) {
            v.extend(extra);
        }
        v
    }

    /// The checked values of `SetCpuClockPolicy`. A plan mode takes its fixed preset (the clocks,
    /// governor and preference given are still checked, but only `custom` uses them).
    fn cpu_check(
        &self,
        mode: &str,
        floor: u32,
        cap: u32,
        governor: &str,
        epp: &str,
        turbo: bool,
    ) -> Result<(CpuFreq, CpuTarget)> {
        let f = self.cpufreq().ok_or_else(|| HelperError::invalid(NO_CPUFREQ))?;
        if !CPU_MODES.contains(&mode) {
            return Err(HelperError::invalid(format!(
                "unknown processor mode {:?}: one of {}", super::brief(mode), CPU_MODES.join(", ")
            )));
        }
        let (lo, hi) = (f.hw_min_mhz(), f.hw_max_mhz());
        for (what, v) in [("minimum", floor), ("maximum", cap)] {
            if v != 0 && !(lo..=hi).contains(&v) {
                return Err(HelperError::invalid(format!(
                    "a {what} clock of {v} MHz is outside the processor's range {lo} to {hi} MHz"
                )));
            }
        }
        if floor > 0 && cap > 0 && floor > cap {
            return Err(HelperError::invalid(format!("the minimum {floor} MHz is above the maximum {cap} MHz")));
        }
        if !governor.is_empty() && !f.governors.iter().any(|g| g == governor) {
            return Err(HelperError::invalid(format!(
                "governor {:?} is not offered: one of {}", super::brief(governor), f.governors.join(", ")
            )));
        }
        if !epp.is_empty() && !f.epps.iter().any(|e| e == epp) {
            return Err(HelperError::invalid(format!(
                "energy preference {:?} is not offered: {}", super::brief(epp),
                if f.epps.is_empty() { "this driver has none".to_string() } else { f.epps.join(", ") }
            )));
        }
        let target = if mode == "custom" {
            let min = if floor == 0 { f.hw_min() } else { floor * 1000 };
            let max = if cap == 0 { f.hw_max() } else { cap * 1000 };
            CpuTarget {
                min: min.min(max),
                max,
                governor: (!governor.is_empty()).then(|| governor.to_string()),
                epp: (!epp.is_empty()).then(|| epp.to_string()),
                turbo: f.turbo.as_ref().map(|_| turbo),
            }
        } else {
            f.preset(mode, self.is_laptop(), self.on_battery())
        };
        Ok((f, target))
    }

    /// Write `t` to every core: `(writes in order, warnings)`. Turbo on comes first and turbo off last,
    /// so a range up to the boost clock is accepted; the governor comes before the energy preference
    /// (active drivers refuse a preference under `performance` otherwise). On each core the side that
    /// keeps `min <= max` at every step is written first, so the kernel never answers `EINVAL`. A
    /// preference or turbo switch the firmware refuses is a warning; a refused clock is an error.
    fn apply_cpu(&self, f: &CpuFreq, t: &CpuTarget) -> Result<(Vec<String>, Vec<String>)> {
        let (mut done, mut warn) = (Vec::new(), Vec::new());
        let fail = |file: &Path, e: std::io::Error| HelperError::failed(format!("{} could not be set: {e}", file.display()));
        let turbo = |on: bool, done: &mut Vec<String>, warn: &mut Vec<String>| {
            if let Some(tb) = &f.turbo {
                let value = if on != tb.inverted { "1" } else { "0" };
                let name = tb.file.file_name().and_then(|n| n.to_str()).unwrap_or("boost");
                match store::write_attr(&tb.file, value) {
                    Ok(()) => done.push(format!("{name}={value}")),
                    Err(e) => warn.push(format!("turbo could not be switched (locked in firmware?): {e}")),
                }
            }
        };
        if t.turbo == Some(true) {
            turbo(true, &mut done, &mut warn);
        }
        if let Some(g) = &t.governor {
            for c in &f.cores {
                let file = c.dir.join("scaling_governor");
                store::write_attr(&file, g).map_err(|e| fail(&file, e))?;
                done.push(format!("{}/scaling_governor={g}", c.name));
            }
        }
        for c in &f.cores {
            let lo = t.min.clamp(c.hw_min, c.hw_max);
            let hi = t.max.clamp(c.hw_min, c.hw_max).max(lo);
            let order = if lo > c.max { [("scaling_max_freq", hi), ("scaling_min_freq", lo)] } else {
                [("scaling_min_freq", lo), ("scaling_max_freq", hi)]
            };
            for (attr, khz) in order {
                let file = c.dir.join(attr);
                store::write_attr(&file, &khz.to_string()).map_err(|e| fail(&file, e))?;
                done.push(format!("{}/{attr}={khz}", c.name));
            }
        }
        if let Some(e) = &t.epp {
            for c in &f.cores {
                match store::write_attr(&c.dir.join("energy_performance_preference"), e) {
                    Ok(()) => done.push(format!("{}/energy_performance_preference={e}", c.name)),
                    Err(err) => warn.push(format!("{}: energy preference {e} refused: {err}", c.name)),
                }
            }
        }
        if t.turbo == Some(false) {
            turbo(false, &mut done, &mut warn);
        }
        Ok((done, warn))
    }

    #[allow(clippy::too_many_arguments)]
    fn set_cpu(
        &self,
        mode: &str,
        floor: u32,
        cap: u32,
        governor: &str,
        epp: &str,
        turbo: bool,
        persist: bool,
    ) -> Result<Value> {
        let _one = self.cpu.lock().unwrap_or_else(PoisonError::into_inner);
        // Asked again: the kernel's offer may have changed while the password was typed.
        let (f, t) = self.cpu_check(mode, floor, cap, governor, epp, turbo)?;
        let (writes, warnings) = self.apply_cpu(&f, &t)?;
        let custom = mode == "custom";
        let policy = CpuPolicy {
            mode: mode.into(),
            min_floor: (custom && floor > 0).then_some(floor),
            max_cap: (custom && cap > 0).then_some(cap),
            governor: t.governor.clone().filter(|_| custom),
            epp: t.epp.clone().filter(|_| custom),
            turbo: t.turbo.filter(|_| custom),
            follow_plan: !custom,
            persist,
        };
        if persist {
            self.save_cpu_policy(&policy)
                .map_err(|e| HelperError::failed(format!("the processor clocks are set, but {CPU_FILE} was not written: {e}")))?;
            *self.runtime_cpu_policy.lock().unwrap_or_else(PoisonError::into_inner) = None;
        } else {
            // Runtime-only override: never overwrite persistent `/etc/nfua/cpu-clocks.json` under auth_admin_keep.
            *self.runtime_cpu_policy.lock().unwrap_or_else(PoisonError::into_inner) = Some(policy.clone());
        }
        *self.runtime_cpu_plan.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let (persisted, detail) = self.keep_unit(&CPU_BOOT, persist)?;
        Ok(json!({
            "mode": mode, "applied": t.to_json(), "follow_power_plan": !custom, "persisted": persisted,
            "boot_unit": CPU_UNIT, "detail": detail, "writes": writes, "warnings": warnings,
            "form_factor": self.form_factor(), "on_battery": self.on_battery(),
        }))
    }

    fn apply_cpu_plan(&self, plan: &str) -> Result<Value> {
        let _one = self.cpu.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(f) = self.cpufreq() else {
            return Ok(json!({"skipped": true, "reason": "no_cpufreq", "plan": plan, "note": BIOS_LOCKED}));
        };
        let saved = self.effective_cpu_policy();
        if saved.as_ref().is_some_and(|p| !p.follow_plan) {
            return Ok(json!({"skipped": true, "reason": "custom_override_active", "plan": plan}));
        }
        let (laptop, battery) = (self.is_laptop(), self.on_battery());
        let t = f.preset(plan, laptop, battery);
        let (writes, warnings) = self.apply_cpu(&f, &t)?;
        // Runtime live tuning only: passwordless `ApplyCpuPowerPlan` (`allow_active=yes`) must NEVER
        // persistently overwrite `/etc/nfua/cpu-clocks.json`.
        *self.runtime_cpu_plan.lock().unwrap_or_else(PoisonError::into_inner) = Some(plan.to_string());
        Ok(json!({
            "plan": plan, "form_factor": if laptop { "laptop" } else { "desktop" }, "on_battery": battery,
            "profile": if laptop && battery { "battery" } else { "ac" }, "applied": t.to_json(),
            "writes": writes, "warnings": warnings, "saved": false, "driver": f.driver,
        }))
    }

    fn driver_tracks_json(&self) -> Value {
        let gpu_boot_bin = self.cfg.path("/usr/local/sbin/nfua-gpu-boot");
        let cmdline = read_optional(&self.cfg.path("/proc/cmdline")).ok().flatten().unwrap_or_default();
        let has_nvrs_mod = self.cfg.path("/sys/module/nvidia_rs").exists();
        let nv_mod_ver = read_optional(&self.cfg.path("/sys/module/nvidia/version"))
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let tree_595_ver = read_optional(&self.cfg.path("/opt/nfua/nvidia-595/VERSION"))
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let mut rust_staged = false;
        let mut rust_verified = false;
        let mut rust_srcversion = String::new();
        let mut rust_signer = String::new();
        let modules_dir = self.cfg.path("/lib/modules");
        if let Ok(rd) = std::fs::read_dir(&modules_dir) {
            let mut manifests: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join("updates/nvrs/manifest"))
                .filter(|p| p.exists())
                .collect();
            manifests.sort();
            if let Some(mpath) = manifests.into_iter().next() {
                if let Ok(Some(text)) = read_optional(&mpath) {
                    rust_staged = true;
                    for line in text.lines() {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.first() == Some(&"signer") {
                            rust_signer = line.trim_start_matches("signer").trim().to_string();
                        } else if parts.len() >= 4 && parts[0] == "module" && parts[1] == "nvidia_rs.ko" {
                            rust_srcversion = parts[3].to_string();
                        }
                    }
                }
            }
        }

        let mut available = false;
        let mut live_track = String::new();
        let mut live_driver = String::new();
        let mut track_595_ready = false;
        let mut track_595_version = tree_595_ver.clone().unwrap_or_default();
        let mut secure_boot_enabled = false;
        let mut secure_boot_text = String::new();
        let mut next_boot = String::new();
        let mut default_entry = String::new();
        let mut raw_status = String::new();

        if gpu_boot_bin.exists() {
            if let Ok(out) = self.runner.run(Tool::GpuBoot, &["status"]) {
                if out.ok {
                    available = true;
                    raw_status = out.stdout.clone();
                    for line in out.stdout.lines() {
                        let Some((k, v)) = line.split_once(':') else {
                            continue;
                        };
                        let key = k.trim();
                        let val = v.trim();
                        match key {
                            "live track" => live_track = val.to_string(),
                            "live driver" => live_driver = val.to_string(),
                            "staged Rust set" => {
                                if !val.starts_with("none") {
                                    rust_staged = true;
                                    rust_verified = val.contains("verifies OK");
                                    if rust_srcversion.is_empty() {
                                        if let Some(rest) = val.strip_prefix("nvidia_rs ") {
                                            if let Some(sv) = rest.split([',', ' ']).next() {
                                                rust_srcversion = sv.to_string();
                                            }
                                        }
                                    }
                                    if rust_signer.is_empty() {
                                        if let Some((_, tail)) = val.split_once("signer '") {
                                            if let Some((sig, _)) = tail.split_once('\'') {
                                                rust_signer = sig.to_string();
                                            }
                                        }
                                    }
                                }
                            }
                            "595 track" => {
                                track_595_ready = val.starts_with("ready");
                                if let Some(inner) = val.strip_prefix("ready (").and_then(|s| s.split(',').next()) {
                                    if !inner.trim().is_empty() {
                                        track_595_version = inner.trim().to_string();
                                    }
                                }
                            }
                            "Secure Boot" => {
                                secure_boot_text = val.to_string();
                                secure_boot_enabled = val.to_ascii_lowercase().contains("enabled");
                            }
                            "next boot" => next_boot = val.to_string(),
                            "default entry" => default_entry = val.to_string(),
                            _ => {}
                        }
                    }
                }
            }
        }

        if live_driver.is_empty() {
            if has_nvrs_mod {
                live_driver = "nvidia_rs".to_string();
            } else if let Some(v) = &nv_mod_ver {
                live_driver = format!("nvidia {v}");
            }
        }

        let active_track = if cmdline.split_whitespace().any(|w| w == "nfua_rust_gpu=620") || has_nvrs_mod {
            "rust"
        } else if live_track.contains("595") {
            "595"
        } else {
            "stock"
        };

        let next_boot_track = if next_boot.contains("Rust") || next_boot.contains("nfua-nvidia-620-rust") {
            "rust"
        } else if next_boot.contains("595") || next_boot.contains("nfua-nvidia-595-sb") {
            "595"
        } else {
            "stock"
        };

        json!({
            "available": available,
            "active_track": active_track,
            "next_boot_track": next_boot_track,
            "live_track": live_track,
            "live_driver": live_driver,
            "rust_staged": rust_staged,
            "rust_verified": rust_verified,
            "rust_srcversion": rust_srcversion,
            "rust_signer": rust_signer,
            "track_595_ready": track_595_ready,
            "track_595_version": track_595_version,
            "secure_boot_enabled": secure_boot_enabled,
            "secure_boot_text": secure_boot_text,
            "next_boot": next_boot,
            "default_entry": default_entry,
            "raw_status": raw_status,
        })
    }

    fn set_driver_boot_track(&self, track: &'static str) -> Result<Value> {
        if self.cfg.root == Path::new("/") && nfua_common_rs::agent_gate::current_env_is_agent() {
            return Err(HelperError::new(
                crate::error::Kind::AutomationSession,
                "agent session: changing the real GPU boot track is refused",
            ));
        }
        if !self.cfg.path("/usr/local/sbin/nfua-gpu-boot").exists() {
            return Err(HelperError::failed(
                "multi-track boot switcher (nfua-gpu-boot) is not staged on this system",
            ));
        }
        let out = self.runner.run(Tool::GpuBoot, &[track]).map_err(HelperError::failed)?;
        if !out.ok {
            return Err(HelperError::failed(out.why()));
        }
        let tracks = self.driver_tracks_json();
        Ok(json!({
            "ok": true,
            "track": track,
            "message": out.stdout.trim(),
            "tracks": tracks,
        }))
    }
}

/// `nfua-helperd --cpu-boot-apply`: set the kept processor policy again (the balanced snappy preset
/// when none was chosen). On battery power, or without cpufreq (a clock fixed in the firmware), nothing
/// is done. Values the processor no longer offers are left out. The exit code is 1 only when the
/// kernel refused the clocks.
pub fn cpu_boot_apply(cfg: Config, runner: Arc<dyn Runner>, say: &dyn Fn(&str)) -> i32 {
    let g = Gpu::new(cfg, runner);
    let Some(f) = g.cpufreq() else {
        say(&format!("NFUA OS CPU clocks: {BIOS_LOCKED}, nothing to do"));
        return 0;
    };
    if g.on_battery() {
        say("NFUA OS CPU clocks: on battery power, the processor keeps the kernel's defaults");
        return 0;
    }
    let p = g
        .cpu_policy()
        .filter(|p| p.persist)
        .unwrap_or_else(CpuPolicy::boot_default);
    let t = if p.mode == "custom" {
        let (lo, hi) = (f.hw_min_mhz(), f.hw_max_mhz());
        let ok = |m: &Option<u32>| m.filter(|m| (lo..=hi).contains(m)).map(|m| m * 1000);
        let max = ok(&p.max_cap).unwrap_or(f.hw_max());
        CpuTarget {
            min: ok(&p.min_floor).unwrap_or(f.hw_min()).min(max),
            max,
            governor: p.governor.filter(|g| f.governors.contains(g)),
            epp: p.epp.filter(|e| f.epps.contains(e)),
            turbo: p.turbo.filter(|_| f.turbo.is_some()),
        }
    } else {
        f.preset(&p.mode, g.is_laptop(), false)
    };
    match g.apply_cpu(&f, &t) {
        Ok((done, warnings)) => {
            say(&format!(
                "NFUA OS CPU clocks: {} on {} cores ({} writes{})",
                p.mode,
                f.cores.len(),
                done.len(),
                if warnings.is_empty() { String::new() } else { format!("; {}", warnings.join("; ")) }
            ));
            0
        }
        Err(e) => {
            say(&format!("NFUA OS CPU clocks: not set: {e}"));
            1
        }
    }
}

/// `nfua-helperd --gpu-boot-apply`: set the kept clock policy again (the snappy floor when none was
/// chosen) on the NVIDIA card, then the AMD level and the Intel GT floor of the same plan. On battery
/// power nothing is done; a sleeping NVIDIA card of a hybrid laptop is never woken; without any of
/// these graphics (a virtual machine) one line and exit 0. `say` gets one line per part; the exit code
/// is 1 only when a card refused the clocks.
pub fn boot_apply(cfg: Config, runner: Arc<dyn Runner>, say: &dyn Fn(&str)) -> i32 {
    let g = Gpu::new(cfg, runner);
    let saved_policy = g.policy().filter(|p| p.persist);
    let has_saved = saved_policy.is_some();
    let mut p = saved_policy.unwrap_or_else(Policy::boot_default);
    // `"mode": "adaptive"` (the scheduler's spelling of stock) is the user's own choice too.
    if p.mode != "stock" && g.explicit_stock() {
        p = Policy { mode: "stock".into(), vram_floor: None, ..p };
    }
    if g.on_battery() {
        say("NFUA OS GPU clocks: on battery power, the card keeps its stock clocks");
        return 0;
    }
    let rtd3 = g.is_laptop() && g.nvidia_rtd3_suspended();
    let mut code = 0;
    let nvidia = g.card_unless(rtd3);
    if rtd3 {
        say("NFUA OS GPU clocks: the NVIDIA card sleeps (runtime D3), left asleep");
    } else if let Some(c) = &nvidia {
        match g.bounds(c) {
            None => say("NFUA OS GPU clocks: the card tool gave no clock ranges, the NVIDIA card is left alone"),
            Some(b) => {
                let floor = match p.mode.as_str() {
                    "custom" => p.vram_floor.filter(|f| b.mem_ok(*f)),
                    "snappy" => Some(snappy_floor(&b, Some(&p))),
                    mode => b.floor_of(mode, 0).unwrap_or(None),
                };
                let cap = p.core_cap.filter(|g| b.gr_ok(*g));
                match g.apply_clocks(c, &b, floor, cap) {
                    Ok(done) => say(&format!("NFUA OS GPU clocks: {} on {} ({})", p.mode, c.bus, done.join("; "))),
                    Err(e) => {
                        say(&format!("NFUA OS GPU clocks: not set: {e}"));
                        code = 1;
                    }
                }
            }
        }
    }
    let plan = boot_plan(&p);
    match g.apply_integrated_inner(plan, false, has_saved) {
        Ok(Some(v)) => say(&format!("NFUA OS GPU clocks: {plan} on the integrated graphics ({v})")),
        Ok(None) if nvidia.is_none() && !rtd3 => {
            say("NFUA OS GPU clocks: no NVIDIA card and no AMD or Intel graphics here, nothing to do")
        }
        Ok(None) => {}
        Err(e) => {
            say(&format!("NFUA OS GPU clocks: integrated graphics not set: {e}"));
            code = 1;
        }
    }
    code
}

impl Service for Gpu {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        Ok(match method {
            // Runs nvidia-smi as root: only for an active local session (the power plan action),
            // and rate-limited.
            "GetInfo" => Prepared::new(Access::Probe(Some(PLAN_ACTION)), json!({}), move |_| {
                self.info_json().map(|v| Reply::Text(v.to_string()))
            }),
            "SetPowerLimit" => {
                let (watts,): (u32,) = args(body)?;
                if watts == 0 {
                    return Err(HelperError::invalid("power limit must be above 0 W"));
                }
                Prepared::new(Access::Change(ACTION), json!({"watts": watts}), move |_| {
                    self.set(watts).map(|v| Reply::Text(v.to_string()))
                })
            }
            "SetClockPolicy" => {
                let (mode, floor, cap, persist): (String, u32, u32, bool) = args(body)?;
                if !MODES.contains(&mode.as_str()) {
                    return Err(HelperError::invalid(format!(
                        "unknown clock mode {:?}: one of {}", super::brief(&mode), MODES.join(", ")
                    )));
                }
                let request = json!({"mode": mode, "vram_floor_mhz": floor, "core_cap_mhz": cap, "persist": persist});
                let action = if persist { CLOCK_POLICY_ACTION } else { ACTION };
                Prepared::new(Access::Change(action), request, move |_| {
                    self.set_clocks(&mode, floor, cap, persist).map(|v| Reply::Text(v.to_string()))
                })
            }
            "ApplyPowerPlan" => {
                let (plan,): (String,) = args(body)?;
                if !PLANS.contains(&plan.as_str()) {
                    return Err(HelperError::invalid(format!(
                        "unknown power plan {:?}: one of {}", super::brief(&plan), PLANS.join(", ")
                    )));
                }
                Prepared::new(Access::Change(PLAN_ACTION), json!({"plan": plan}), move |_| {
                    self.apply_plan(&plan).map(|v| Reply::Text(v.to_string()))
                })
            }
            "GetCpuClockInfo" => Prepared::new(Access::Probe(None), json!({}), move |_| {
                Ok(Reply::Text(self.cpu_info_json().to_string()))
            }),
            "SetCpuClockPolicy" => {
                let (mode, floor, cap, governor, epp, turbo, persist): (String, u32, u32, String, String, bool, bool) =
                    args(body)?;
                if !CPU_MODES.contains(&mode.as_str()) {
                    return Err(HelperError::invalid(format!(
                        "unknown processor mode {:?}: one of {}", super::brief(&mode), CPU_MODES.join(", ")
                    )));
                }
                if floor > 0 && cap > 0 && floor > cap {
                    return Err(HelperError::invalid(format!("the minimum {floor} MHz is above the maximum {cap} MHz")));
                }
                if governor.len() > 40 || epp.len() > 40 {
                    return Err(HelperError::invalid("governor or energy preference name is too long"));
                }
                let request = json!({
                    "mode": mode, "min_floor_mhz": floor, "max_cap_mhz": cap, "governor": governor, "epp": epp,
                    "turbo_on": turbo, "persist": persist,
                });
                let action = if persist { CLOCK_POLICY_ACTION } else { ACTION };
                Prepared::new(Access::Change(action), request, move |_| {
                    self.set_cpu(&mode, floor, cap, &governor, &epp, turbo, persist).map(|v| Reply::Text(v.to_string()))
                })
            }
            "ApplyCpuPowerPlan" => {
                let (plan,): (String,) = args(body)?;
                if !PLANS.contains(&plan.as_str()) {
                    return Err(HelperError::invalid(format!(
                        "unknown power plan {:?}: one of {}", super::brief(&plan), PLANS.join(", ")
                    )));
                }
                Prepared::new(Access::Change(PLAN_ACTION), json!({"plan": plan}), move |_| {
                    self.apply_cpu_plan(&plan).map(|v| Reply::Text(v.to_string()))
                })
            }
            "ApplyDisplayXorg" => {
                let (spec,): (String,) = args(body)?;
                // Checked before the password prompt: a bad list or a foreign file is never asked about.
                let request = json!({"monitors": self.xorg_check(&spec)?.monitors.len()});
                Prepared::new(Access::Change(DISPLAY_XORG_ACTION), request, move |_| {
                    self.apply_display_xorg(&spec).map(|v| Reply::Text(v.to_string()))
                })
            }
            "ClearDisplayXorg" => Prepared::new(Access::Change(DISPLAY_XORG_ACTION), json!({}), move |_| {
                self.clear_display_xorg().map(|v| Reply::Text(v.to_string()))
            }),
            "GetDriverTracks" => Prepared::new(Access::Probe(None), json!({}), move |_| {
                Ok(Reply::Text(self.driver_tracks_json().to_string()))
            }),
            "SetDriverBootTrack" => {
                let (raw,): (String,) = args(body)?;
                let track: &'static str = match raw.as_str() {
                    "rust" => "rust",
                    "595" => "595",
                    "stock" => "stock",
                    _ => {
                        return Err(HelperError::invalid(format!(
                            "unknown driver boot track {:?}: expected rust, 595, or stock",
                            super::brief(&raw)
                        )));
                    }
                };
                Prepared::new(Access::Change(CLOCK_POLICY_ACTION), json!({"track": track}), move |_| {
                    self.set_driver_boot_track(track).map(|v| Reply::Text(v.to_string()))
                })
            }
            _ => return Err(not_supported(method)),
        })
    }
}

#[path = "gpu_xorg.rs"]
mod xorg;

#[cfg(test)]
#[path = "gpu_cpu_tests.rs"]
mod cpu_tests;

#[cfg(test)]
#[path = "gpu_igpu_tests.rs"]
mod igpu_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{fail, ok, refusals, temp_root, Bench, MockRunner, TempRoot};

    /// Two cards; the second one drives the screen.
    fn two_cards(tag: &str) -> (TempRoot, Arc<MockRunner>) {
        let r = temp_root(tag);
        r.write("/sys/bus/pci/devices/0000:2b:00.0/boot_vga", "1\n");
        (r, tool("0, 00000000:0A:00.0, Card A\n1, 00000000:2B:00.0, Card B\n"))
    }

    fn tool(list: &'static str) -> Arc<MockRunner> {
        MockRunner::new(move |t, a| match (t, a) {
            (Tool::GpuSmi, [q, ..]) if q.starts_with("--query-gpu=index") => ok(list),
            (Tool::GpuSmi, ["-i", _, q, _]) if q.starts_with("--query-gpu=power") => ok("240.00, 285.00, 100.00, 320.00\n"),
            (Tool::GpuSmi, ["-i", _, "-pl", _]) | (Tool::Systemctl, _) => ok(""),
            other => fail(&format!("{other:?}")),
        })
    }

    fn bench(r: &TempRoot, run: &Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())))
    }

    #[test]
    fn the_limit_is_set_for_the_screen_card_and_kept() {
        let (r, run) = two_cards("gpu-new");
        let b = bench(&r, &run);
        assert_eq!(b.json("GetInfo", &())["card"], json!({"bus": "00000000:2B:00.0", "index": 1, "name": "Card B", "cards": 2}));
        let v = b.json("SetPowerLimit", &(200u32,));
        assert_eq!((&v["applied"], &v["previous"], &v["persisted"]), (&json!(200), &json!(240.0), &json!(true)));
        assert!(run.lines().contains(&"GpuSmi -i 00000000:2B:00.0 -pl 200".to_string()));
        assert!(run.lines().contains(&format!("Systemctl enable {UNIT_NAME}")));
        assert!(r.read(UNIT).contains("\nExecStart=/usr/bin/nvidia-smi -i 00000000:2B:00.0 -pl 200\n"));
        let i = b.json("GetInfo", &());
        assert_eq!((&i["unit_state"], &i["unit_value"]), (&json!("ours"), &json!(200.0)));
        // The next change edits only the number.
        b.json("SetPowerLimit", &(210u32,));
        assert_eq!(r.read(UNIT), new_unit("00000000:2B:00.0", 210));
        assert!(r.read("/var/lib/nfua-settings/gpu-power-limit.service.original").contains("-pl 200"));
    }

    #[test]
    fn a_unit_for_other_cards_is_left_alone() {
        for text in [
            "[Service]\nExecStart=/usr/bin/nvidia-smi -pl 200\n",
            "[Service]\nExecStart=/usr/bin/nvidia-smi -i 0 -pl 200\n",
            "[Service]\nExecStart=/bin/sh -c 'nvidia-smi -pl 200'\n",
            "[Service]\nExecStart=/usr/bin/nvidia-smi -i 1 -pl 200\nExecStart=/usr/bin/nvidia-smi -i 1 -pl 210\n",
        ] {
            let (r, run) = two_cards("gpu-foreign");
            r.write(UNIT, text);
            let v = bench(&r, &run).json("SetPowerLimit", &(150u32,));
            assert_eq!(v["persisted"], false, "{text}");
            assert_eq!(r.read(UNIT), text);
        }
        // With one card, a line without a card number is that card's.
        let r = temp_root("gpu-one");
        r.write(UNIT, "[Unit]\nDescription=x\n\n[Service]\nExecStart=/usr/bin/nvidia-smi  -pl 200.5\n");
        let v = bench(&r, &tool("0, 0000:01:00.0, Card\n")).json("SetPowerLimit", &(150u32,));
        assert_eq!(v["persisted"], true);
        assert_eq!(r.read(UNIT), format!(
            "[Unit]\nDescription=x\n{}\n\n[Service]\nExecStart=/usr/bin/nvidia-smi  -pl 150\n", CONDITIONS.join("\n")
        ));
    }

    #[test]
    fn values_outside_the_range_and_missing_cards_never_change_the_card() {
        let (r, run) = two_cards("gpu-range");
        let b = bench(&r, &run);
        // Zero is rejected syntactically before Polkit without spawning nvidia-smi.
        assert_eq!(b.error("SetPowerLimit", &(0u32,)), "Invalid");
        assert!(b.auth.asked.lock().unwrap().is_empty() && run.lines().is_empty());
        // Card-dependent range checks happen after authorization without applying -pl.
        for w in [99u32, 321, u32::MAX] {
            assert_eq!(b.error("SetPowerLimit", &(w,)), "Invalid", "{w}");
        }
        for list in ["", "0, --help, x\n"] {
            let b = bench(&r, &tool(list));
            assert_eq!(b.error("SetPowerLimit", &(200u32,)), "Failed");
        }
        assert!(!run.lines().iter().any(|l| l.contains("-pl")));
        assert!(!r.path(UNIT).exists());
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let (r, run) = two_cards("gpu-deny");
            let b = Bench::with(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetPowerLimit", &(200u32,)), kind);
            assert!(!run.lines().iter().any(|l| l.contains("-pl")) && !r.path(UNIT).exists());
        }
    }

    // ---- Clock policy ----

    const BUS: &str = "00000000:01:00.0";
    const CARD_4070TI: &str = "10501\n10251\n5001\n810\n405\n";
    const TELEMETRY_4070TI: &str = "P3, 48, 0, 19.60, 210, 5001, 3105, 10501\n";

    /// One card with the given memory clock list (`None` = the tool cannot list them) and telemetry.
    fn clock_tool(supported: Option<&'static str>, telemetry: &'static str) -> Arc<MockRunner> {
        MockRunner::new(move |t, a| match (t, a) {
            (Tool::GpuSmi, [q, ..]) if q.starts_with("--query-gpu=index") => ok("0, 00000000:01:00.0, Card\n"),
            (Tool::GpuSmi, ["-i", _, q, _]) if q.starts_with("--query-gpu=power") => ok("240.00, 285.00, 100.00, 320.00\n"),
            (Tool::GpuSmi, ["-i", _, q, _]) if *q == TELEMETRY => ok(telemetry),
            (Tool::GpuSmi, ["-i", _, "--query-supported-clocks=mem", _]) => match supported {
                Some(s) => ok(s),
                None => fail("Not Supported"),
            },
            (Tool::GpuSmi, ["-i", _, "-lmc" | "-lgc", _]) | (Tool::GpuSmi, ["-i", _, "-rmc" | "-rgc"]) => ok(""),
            (Tool::Systemctl, _) => ok(""),
            other => fail(&format!("{other:?}")),
        })
    }

    fn rtx(tag: &str) -> (TempRoot, Arc<MockRunner>) {
        (temp_root(tag), clock_tool(Some(CARD_4070TI), TELEMETRY_4070TI))
    }

    /// The clock calls only, without the card bus.
    fn clock_calls(run: &MockRunner) -> Vec<String> {
        run.lines()
            .into_iter()
            .filter_map(|l| l.strip_prefix(&format!("GpuSmi -i {BUS} ")).map(str::to_string))
            .filter(|l| !l.starts_with("--"))
            .collect()
    }

    fn laptop(r: &TempRoot, plugged: bool) {
        r.write("/sys/class/power_supply/BAT0/type", "Battery\n");
        r.write("/sys/class/power_supply/AC/type", "Mains\n");
        r.write("/sys/class/power_supply/AC/online", if plugged { "1\n" } else { "0\n" });
        // A wireless mouse battery is not the computer's.
        r.write("/sys/class/power_supply/hid-mouse/type", "Battery\n");
        r.write("/sys/class/power_supply/hid-mouse/scope", "Device\n");
    }

    #[test]
    fn the_vram_floor_follows_each_cards_own_clock_table() {
        // A 4070 Ti class card, a 3060 class card, a smaller card.
        assert_eq!(recommended_vram_floor_mhz(&[405, 810, 5001, 10251, 10501], 10501), 5001);
        assert_eq!(recommended_vram_floor_mhz(&[405, 810, 5001, 7501], 7501), 5001);
        assert_eq!(recommended_vram_floor_mhz(&[405, 810, 3500, 7000], 7000), 3500);
        // No list: half the highest, at least 1500, never above the highest.
        assert_eq!(recommended_vram_floor_mhz(&[], 10501), 5250);
        assert_eq!(recommended_vram_floor_mhz(&[], 2000), 1500);
        assert_eq!(recommended_vram_floor_mhz(&[], 1200), 1200);
        // Clocks above the highest are never chosen.
        assert_eq!(recommended_vram_floor_mhz(&[405, 4000, 9000], 8000), 4000);
        assert_eq!(parse_clock_list("10501\n5001\n405\n5001\n[N/A]\n\n"), vec![405, 5001, 10501]);
    }

    #[test]
    fn get_info_keeps_the_old_keys_and_adds_telemetry_and_clocks() {
        let (r, run) = rtx("gpu-info");
        let i = bench(&r, &run).json("GetInfo", &());
        assert_eq!(i["limits"]["current"], json!(240.0));
        assert_eq!((&i["unit_state"], &i["card"]["bus"]), (&json!("missing"), &json!(BUS)));
        assert_eq!(i["telemetry"], json!({
            "pstate": "P3", "temp_c": 48, "fan_pct": 0, "power_draw_w": 19.6, "cur_gr_mhz": 210,
            "cur_mem_mhz": 5001, "max_gr_mhz": 3105, "max_mem_mhz": 10501,
        }));
        let c = &i["clocks"];
        assert_eq!(c["recommended_vram_floor_mhz"], 5001);
        assert_eq!((&c["min_mem_mhz"], &c["max_mem_mhz"], &c["min_gr_mhz"], &c["max_gr_mhz"]),
            (&json!(405), &json!(10501), &json!(210), &json!(3105)));
        assert_eq!(c["supported_mem_clocks"], json!([405, 810, 5001, 10251, 10501]));
        assert_eq!((&c["mode"], &c["vram_floor_mhz"], &c["core_cap_mhz"]), (&json!("stock"), &Value::Null, &Value::Null));
        assert_eq!((&c["follow_power_plan"], &c["boot_persisted"], &c["on_battery"]), (&json!(true), &json!(false), &json!(false)));
        assert_eq!(c["form_factor"], "desktop");
        // Partial telemetry and no clock list: what is known, nothing invented.
        let run = clock_tool(None, "P8, 35, [N/A], [N/A], 210, 405, 2100, 7001\n");
        let i = bench(&r, &run).json("GetInfo", &());
        assert_eq!((&i["telemetry"]["fan_pct"], &i["telemetry"]["power_draw_w"]), (&Value::Null, &Value::Null));
        assert_eq!(i["clocks"]["recommended_vram_floor_mhz"], 3500);
        assert_eq!(i["clocks"]["supported_mem_clocks"], json!([]));
        // An older card tool that answers neither: the old reply, with empty extras.
        let i = bench(&r, &tool("0, 00000000:01:00.0, Card\n")).json("GetInfo", &());
        assert_eq!((&i["telemetry"], &i["clocks"]["recommended_vram_floor_mhz"]), (&Value::Null, &Value::Null));
        assert_eq!(i["limits"]["max"], json!(320.0));
    }

    #[test]
    fn set_clock_policy_modes_reach_the_card_and_are_kept() {
        let cases: [(&str, u32, u32, &[&str]); 7] = [
            ("snappy", 0, 0, &["-lmc 5001,10501", "-rgc"]),
            ("snappy", 9999, 2400, &["-lmc 5001,10501", "-lgc 210,2400"]),
            ("max", 0, 0, &["-lmc 10501,10501", "-rgc"]),
            ("max", 0, 2800, &["-lmc 10501,10501", "-lgc 210,2800"]),
            ("custom", 810, 0, &["-lmc 810,10501", "-rgc"]),
            ("custom", 0, 1500, &["-rmc", "-lgc 210,1500"]),
            ("stock", 0, 2000, &["-rmc", "-lgc 210,2000"]),
        ];
        for (mode, floor, cap, want) in cases {
            let (r, run) = rtx("gpu-modes");
            let b = bench(&r, &run);
            let v = b.json("SetClockPolicy", &(mode, floor, cap, false));
            assert_eq!(clock_calls(&run), want.to_vec(), "{mode} {floor} {cap}");
            assert_eq!(v["persisted"], false);
            assert_eq!(b.auth.asked.lock().unwrap()[0], (ACTION.to_string(), true));
            // persist == false stays strictly in daemon runtime memory and never writes CLOCK_FILE.
            assert!(!r.path(CLOCK_FILE).exists(), "persist=false must not write {CLOCK_FILE}");
            let c = &b.json("GetInfo", &())["clocks"];
            assert_eq!((&c["mode"], &c["core_cap_mhz"]), (&json!(mode), &json!((cap > 0).then_some(cap))));
            assert_eq!(c["follow_power_plan"], mode != "custom", "{mode}");
            assert!(!r.path(CLOCK_UNIT).exists());
        }
    }

    #[test]
    fn a_kept_policy_gets_its_boot_unit_and_stock_removes_it() {
        let (r, run) = rtx("gpu-persist");
        let b = bench(&r, &run);
        let v = b.json("SetClockPolicy", &("snappy", 0u32, 0u32, true));
        assert_eq!(v["persisted"], true);
        assert_eq!(b.auth.asked.lock().unwrap().last().map(|a| a.0.as_str()), Some(CLOCK_POLICY_ACTION));
        let unit = r.read(CLOCK_UNIT);
        // One unit for NVIDIA, AMD, Intel and hybrid laptops: no NVIDIA-only conditions.
        assert!(!unit.contains("nvidiactl") && !unit.contains("ConditionPathExists=/usr/bin/nvidia-smi"));
        for line in ["ConditionPathExists=/sys/class/drm", "ConditionACPower=true", "ExecStart=/usr/libexec/nfua/nfua-helperd --gpu-boot-apply"] {
            assert!(unit.contains(&format!("\n{line}\n")), "{line}");
        }
        assert!(run.lines().contains(&format!("Systemctl enable {CLOCK_UNIT_NAME}")));
        assert_eq!(b.json("GetInfo", &())["clocks"]["boot_persisted"], true);
        // Stock without a cap needs nothing at boot, even when asked to keep it.
        b.json("SetClockPolicy", &("stock", 0u32, 0u32, true));
        assert!(!r.path(CLOCK_UNIT).exists());
        assert!(run.lines().contains(&format!("Systemctl disable {CLOCK_UNIT_NAME}")));
        // Stock with a cap is kept; persist = false removes it again.
        b.json("SetClockPolicy", &("stock", 0u32, 2000u32, true));
        assert!(r.path(CLOCK_UNIT).exists());
        b.json("SetClockPolicy", &("max", 0u32, 0u32, false));
        assert!(!r.path(CLOCK_UNIT).exists());
        // A unit of that name that is not this helper's is left alone.
        r.write(CLOCK_UNIT, "[Service]\nExecStart=/usr/bin/true\n");
        assert_eq!(b.json("SetClockPolicy", &("snappy", 0u32, 0u32, true))["persisted"], false);
        assert_eq!(r.read(CLOCK_UNIT), "[Service]\nExecStart=/usr/bin/true\n");
    }

    #[test]
    fn clock_values_outside_the_card_and_unknown_modes_never_change_the_card() {
        let (r, run) = rtx("gpu-clock-range");
        let b = bench(&r, &run);
        // Unknown modes are rejected syntactically before Polkit without spawning nvidia-smi.
        for mode in ["turbo", ""] {
            assert_eq!(b.error("SetClockPolicy", &(mode, 0u32, 0u32, true)), "Invalid", "{mode}");
        }
        assert!(b.auth.asked.lock().unwrap().is_empty() && run.lines().is_empty());
        // Card-dependent bounds are rejected post-auth without applying clocks or writing files.
        for (mode, floor, cap) in [
            ("custom", 404u32, 0u32), ("custom", 10502, 0), ("custom", u32::MAX, 0),
            ("snappy", 0, 209), ("snappy", 0, 3106), ("max", 0, u32::MAX), ("stock", 0, 1),
        ] {
            assert_eq!(b.error("SetClockPolicy", &(mode, floor, cap, true)), "Invalid", "{mode} {floor} {cap}");
        }
        assert!(clock_calls(&run).is_empty());
        assert!(!r.path(CLOCK_FILE).exists() && !r.path(CLOCK_UNIT).exists());
        for (answer, gate, kind) in refusals() {
            let b = Bench::with(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())), answer, gate);
            run.calls.lock().unwrap().clear();
            assert_eq!(b.error("SetClockPolicy", &("max", 0u32, 0u32, true)), kind);
            // Denied callers never even spawn nvidia-smi.
            assert!(run.lines().is_empty(), "refused caller must not spawn nvidia-smi");
        }
        assert!(clock_calls(&run).is_empty() && !r.path(CLOCK_FILE).exists());
    }

    #[test]
    fn power_plans_pick_fixed_policies_on_ac_power() {
        for (plan, mode, want) in [
            // On AC power the anti-jelly floor stays even on power-saver (no explicit stock choice).
            ("power-saver", "snappy", ["-lmc 5001,10501", "-rgc"]),
            ("balanced", "snappy", ["-lmc 5001,10501", "-rgc"]),
            ("performance", "snappy", ["-lmc 5001,10501", "-rgc"]),
            ("max-performance", "max", ["-lmc 10501,10501", "-rgc"]),
        ] {
            let (r, run) = rtx("gpu-plan");
            laptop(&r, true);
            let b = bench(&r, &run);
            let v = b.json("ApplyPowerPlan", &(plan,));
            assert_eq!((&v["applied_mode"], &v["on_battery"], &v["saved"]), (&json!(mode), &json!(false), &json!(false)), "{plan}");
            assert!(!r.path(CLOCK_FILE).exists(), "ApplyPowerPlan must not write persistent {CLOCK_FILE}");
            assert_eq!(clock_calls(&run), want.to_vec(), "{plan}");
            assert_eq!(b.auth.asked.lock().unwrap().last().map(|a| a.0.as_str()), Some(PLAN_ACTION));
            let c = &b.json("GetInfo", &())["clocks"];
            assert_eq!((&c["mode"], &c["plan"], &c["follow_power_plan"]), (&json!(mode), &json!(plan), &json!(true)));
        }
        // Refused callers never change clocks on ApplyPowerPlan.
        for (answer, gate, kind) in refusals() {
            let (r, run) = rtx("gpu-plan-deny");
            let b = Bench::with(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("ApplyPowerPlan", &("balanced",)), kind);
            assert!(clock_calls(&run).is_empty());
        }
        // The user's core cap stays; a cap the card no longer has is dropped.
        for (cap, want) in [(2400, "-lgc 210,2400"), (9000, "-rgc")] {
            let (r, run) = rtx("gpu-plan-cap");
            r.write(CLOCK_FILE, &format!("{{\"mode\": \"snappy\", \"core_cap_mhz\": {cap}, \"follow_power_plan\": true}}"));
            bench(&r, &run).json("ApplyPowerPlan", &("max-performance",));
            assert_eq!(clock_calls(&run), ["-lmc 10501,10501", want]);
        }
        let (r, run) = rtx("gpu-plan-bad");
        for plan in ["turbo", "", "5001", "max-performance "] {
            assert_eq!(bench(&r, &run).error("ApplyPowerPlan", &(plan,)), "Invalid", "{plan:?}");
        }
        assert!(run.lines().is_empty());
    }

    #[test]
    fn power_plans_respect_the_battery_and_the_users_own_clocks() {
        let (r, run) = rtx("gpu-plan-battery");
        laptop(&r, false);
        let b = bench(&r, &run);
        assert_eq!(b.json("GetInfo", &())["clocks"]["on_battery"], true);
        assert_eq!(b.json("GetInfo", &())["clocks"]["form_factor"], "laptop");
        let v = b.json("ApplyPowerPlan", &("max-performance",));
        assert_eq!((&v["applied_mode"], &v["on_battery"]), (&json!("stock"), &json!(true)));
        assert_eq!(clock_calls(&run), ["-rmc"]);
        // A custom override is never touched by a plan.
        let (r, run) = rtx("gpu-plan-custom");
        let b = bench(&r, &run);
        b.json("SetClockPolicy", &("custom", 810u32, 1800u32, false));
        let kept = r.read(CLOCK_FILE);
        run.calls.lock().unwrap().clear();
        for plan in PLANS {
            let v = b.json("ApplyPowerPlan", &(*plan,));
            assert_eq!((&v["skipped"], &v["reason"]), (&json!(true), &json!("custom_override_active")));
        }
        assert!(clock_calls(&run).is_empty() && r.read(CLOCK_FILE) == kept);
        // Back to a plan mode: the plans follow again (power-saver on AC keeps the snappy floor).
        b.json("SetClockPolicy", &("snappy", 0u32, 0u32, false));
        assert_eq!(b.json("ApplyPowerPlan", &("power-saver",))["applied_mode"], "snappy");
        // The user's own runtime stock choice frees the floor.
        b.json("SetClockPolicy", &("stock", 0u32, 0u32, false));
        run.calls.lock().unwrap().clear();
        assert_eq!(b.json("ApplyPowerPlan", &("power-saver",))["applied_mode"], "stock");
        assert_eq!(clock_calls(&run), ["-rmc", "-rgc"]);
    }

    #[test]
    fn an_ac_desktop_never_loses_the_anti_jelly_floor_to_a_plan() {
        // Desktop (no battery), kept snappy policy with the 5001 MHz floor: power-saver keeps it.
        let (r, run) = rtx("gpu-jelly-desktop");
        r.write(CLOCK_FILE, r#"{"mode": "snappy", "vram_floor_mhz": 5001, "follow_power_plan": true}"#);
        let b = bench(&r, &run);
        let v = b.json("ApplyPowerPlan", &("power-saver",));
        assert_eq!((&v["applied_mode"], &v["vram_floor_mhz"]), (&json!("snappy"), &json!(5001)));
        assert_eq!(clock_calls(&run), ["-lmc 5001,10501", "-rgc"]);
        assert!(!run.lines().iter().any(|l| l.ends_with("-rmc")), "-rmc must never run on an AC desktop");
        // No kept policy at all (fresh install): the snappy default holds too.
        let (r, run) = rtx("gpu-jelly-fresh");
        bench(&r, &run).json("ApplyPowerPlan", &("power-saver",));
        assert_eq!(clock_calls(&run), ["-lmc 5001,10501", "-rgc"]);
        // A stock policy a plan once wrote is not the user's own choice.
        let (r, run) = rtx("gpu-jelly-planstock");
        r.write(CLOCK_FILE, r#"{"mode": "stock", "plan": "power-saver", "follow_power_plan": true}"#);
        bench(&r, &run).json("ApplyPowerPlan", &("power-saver",));
        assert_eq!(clock_calls(&run), ["-lmc 5001,10501", "-rgc"]);
        // The user's explicit stock / adaptive choice is honored on AC, by plans and at boot.
        for file in [r#"{"mode": "stock"}"#, r#"{"mode": "adaptive"}"#, r#"{"mode": "Adaptive", "plan": null}"#] {
            let (r, run) = rtx("gpu-jelly-explicit");
            r.write(CLOCK_FILE, file);
            assert_eq!(bench(&r, &run).json("ApplyPowerPlan", &("power-saver",))["applied_mode"], "stock", "{file}");
            assert_eq!(clock_calls(&run), ["-rmc", "-rgc"], "{file}");
            let (r, run) = rtx("gpu-jelly-explicit-boot");
            r.write(CLOCK_FILE, file);
            assert_eq!(boot_apply(r.config(), run.clone(), &|_| {}), 0);
            assert_eq!(clock_calls(&run), ["-rmc", "-rgc"], "boot {file}");
        }
        // On battery the floor is freed whatever the policy says.
        let (r, run) = rtx("gpu-jelly-battery");
        laptop(&r, false);
        r.write(CLOCK_FILE, r#"{"mode": "snappy", "vram_floor_mhz": 5001}"#);
        assert_eq!(bench(&r, &run).json("ApplyPowerPlan", &("balanced",))["applied_mode"], "stock");
        assert_eq!(clock_calls(&run), ["-rmc"]);
    }

    #[test]
    fn plan_mode_and_explicit_stock_rules() {
        assert_eq!(ac_plan_mode("power-saver", false), "snappy");
        assert_eq!(ac_plan_mode("power-saver", true), "stock");
        assert_eq!(ac_plan_mode("balanced", true), "snappy");
        assert_eq!(ac_plan_mode("max-performance", false), "max");
        assert!(explicit_stock_text(r#"{"mode":"stock"}"#));
        assert!(explicit_stock_text(r#"{"mode":"adaptive","vram_floor_mhz":null}"#));
        assert!(!explicit_stock_text(r#"{"mode":"stock","plan":"power-saver"}"#));
        assert!(!explicit_stock_text(r#"{"mode":"snappy","vram_floor_mhz":5001}"#));
        assert!(!explicit_stock_text("not json"));
        let b = Bounds::new(parse_telemetry(TELEMETRY_4070TI).as_ref(), parse_clock_list(CARD_4070TI)).unwrap();
        let kept = Policy { vram_floor: Some(5001), ..Policy::boot_default() };
        assert_eq!(snappy_floor(&b, Some(&kept)), 5001);
        let odd = Policy { vram_floor: Some(99_999), ..Policy::boot_default() };
        assert_eq!(snappy_floor(&b, Some(&odd)), b.floor);
        assert_eq!(snappy_floor(&b, None), b.floor);
    }

    #[test]
    fn without_an_nvidia_card_plans_set_the_amd_level() {
        let level = "/sys/class/drm/card1/device/power_dpm_force_performance_level";
        let none = || MockRunner::new(|_, _| Err("/usr/bin/nvidia-smi could not be started".into()));
        // Never write `profile_standard` (which locks SCLK/MCLK to fixed mid-range profiling clocks).
        assert_ne!(amd_level("performance"), "profile_standard");
        for (plan, want) in
            [("power-saver", "low"), ("balanced", "auto"), ("performance", "auto"), ("max-performance", "high")]
        {
            let r = temp_root("gpu-amd");
            r.write(level, "auto\n");
            r.write("/sys/class/drm/card1/device/vendor", "0x1002\n");
            // A connector folder and a card of another maker are not touched.
            r.write("/sys/class/drm/card1-DP-1/device/power_dpm_force_performance_level", "auto\n");
            r.write("/sys/class/drm/card0/device/vendor", "0x8086\n");
            r.write("/sys/class/drm/card0/device/power_dpm_force_performance_level", "auto\n");
            let v = bench(&r, &none()).json("ApplyPowerPlan", &(plan,));
            assert_eq!((&v["vendor"], &v["level"], &v["cards"]), (&json!("amd"), &json!(want), &json!(["card1"])));
            assert_eq!(r.read(level), want);
            assert_eq!(r.read("/sys/class/drm/card1-DP-1/device/power_dpm_force_performance_level"), "auto\n");
            assert_eq!(r.read("/sys/class/drm/card0/device/power_dpm_force_performance_level"), "auto\n");
            // On battery the driver chooses.
            laptop(&r, false);
            assert_eq!(bench(&r, &none()).json("ApplyPowerPlan", &(plan,))["level"], "auto");
        }
        // No card at all (a virtual machine): nothing to do, no error.
        let r = temp_root("gpu-none");
        let v = bench(&r, &none()).json("ApplyPowerPlan", &("balanced",));
        assert_eq!((&v["skipped"], &v["reason"]), (&json!(true), &json!("no_supported_gpu")));
    }

    #[test]
    fn amd_performance_plan_uses_3d_full_screen_profile_when_supported() {
        const TABLE: &str = "\
NUM        MODE_NAME     SCLK_UP_HYST   SCLK_DOWN_HYST SCLK_ACTIVE_LEVEL\n\
  0   BOOTUP_DEFAULT*:        -                -                -\n\
  1 3D_FULL_SCREEN :          0              100               30\n\
  2     POWER_SAVING :       10                0               30\n\
  4               VR :        0               11               50\n";
        assert_eq!(parse_amd_power_profile_id(TABLE, "3D_FULL_SCREEN"), Some(1));
        assert_eq!(parse_amd_power_profile_id(TABLE, "BOOTUP_DEFAULT"), Some(0));
        assert_eq!(parse_amd_power_profile_id(TABLE, "NONEXISTENT"), None);
        // Active marker on 3D_FULL_SCREEN itself still parses cleanly.
        assert_eq!(parse_amd_power_profile_id("  1 3D_FULL_SCREEN*: 0 100 30\n", "3D_FULL_SCREEN"), Some(1));

        let level = "/sys/class/drm/card1/device/power_dpm_force_performance_level";
        let profile = "/sys/class/drm/card1/device/pp_power_profile_mode";
        let none = || MockRunner::new(|_, _| Err("/usr/bin/nvidia-smi could not be started".into()));

        let r = temp_root("gpu-amd-3d-profile");
        r.write("/sys/class/drm/card1/device/vendor", "0x1002\n");
        r.write(level, "auto\n");
        r.write(profile, TABLE);

        // AC performance plan switches to manual + 3D_FULL_SCREEN (never profile_standard).
        let v = bench(&r, &none()).json("ApplyPowerPlan", &("performance",));
        assert_eq!(v["vendor"], "amd");
        assert_eq!(v["level"], "manual");
        assert_eq!(v["power_profile"], "3D_FULL_SCREEN");
        assert_eq!(r.read(level), "manual");
        assert_eq!(r.read(profile), "1");

        // Switching to balanced or max-performance exits manual cleanly.
        let v_bal = bench(&r, &none()).json("ApplyPowerPlan", &("balanced",));
        assert_eq!(v_bal["level"], "auto");
        assert!(v_bal.get("power_profile").is_none());
        assert_eq!(r.read(level), "auto");

        let v_max = bench(&r, &none()).json("ApplyPowerPlan", &("max-performance",));
        assert_eq!(v_max["level"], "high");
        assert_eq!(r.read(level), "high");

        // On battery, performance stays on auto and does not write pp_power_profile_mode.
        r.write(profile, TABLE);
        laptop(&r, false);
        let v_bat = bench(&r, &none()).json("ApplyPowerPlan", &("performance",));
        assert_eq!(v_bat["level"], "auto");
        assert!(v_bat.get("power_profile").is_none());
        assert_eq!(r.read(level), "auto");
        assert_eq!(r.read(profile), TABLE);
    }

    #[test]
    fn the_boot_job_sets_the_kept_policy_or_the_snappy_default() {
        let said = Mutex::new(Vec::<String>::new());
        let say = |t: &str| said.lock().unwrap().push(t.to_string());
        // Nothing chosen yet, AC power: the snappy floor.
        let (r, run) = rtx("gpu-boot");
        laptop(&r, true);
        assert_eq!(boot_apply(r.config(), run.clone(), &say), 0);
        assert_eq!(clock_calls(&run), ["-lmc 5001,10501", "-rgc"]);
        // On battery: nothing at all.
        let (r, run) = rtx("gpu-boot-battery");
        laptop(&r, false);
        assert_eq!(boot_apply(r.config(), run.clone(), &say), 0);
        assert!(run.lines().is_empty());
        // The kept policy wins, also a custom one; values the card lacks are left out.
        for (file, want) in [
            (r#"{"mode": "max", "core_cap_mhz": 2500}"#, ["-lmc 10501,10501", "-lgc 210,2500"]),
            (r#"{"mode": "custom", "vram_floor_mhz": 810, "follow_power_plan": false}"#, ["-lmc 810,10501", "-rgc"]),
            (r#"{"mode": "custom", "vram_floor_mhz": 99999, "core_cap_mhz": 99999}"#, ["-rmc", "-rgc"]),
            (r#"{"mode": "stock"}"#, ["-rmc", "-rgc"]),
        ] {
            let (r, run) = rtx("gpu-boot-kept");
            r.write(CLOCK_FILE, file);
            assert_eq!(boot_apply(r.config(), run.clone(), &say), 0);
            assert_eq!(clock_calls(&run), want.to_vec(), "{file}");
        }
        // No NVIDIA card (a virtual machine, another maker): one line, exit 0.
        let r = temp_root("gpu-boot-none");
        let none = MockRunner::new(|_, _| Err("/usr/bin/nvidia-smi could not be started".into()));
        assert_eq!(boot_apply(r.config(), none, &say), 0);
        assert!(said.lock().unwrap().last().unwrap().contains("no NVIDIA card"));
        // A card that refuses the clocks is the only failure.
        let card = clock_tool(Some(CARD_4070TI), TELEMETRY_4070TI);
        let refuse = MockRunner::new(move |t, a| match a {
            ["-i", _, "-lmc", _] => fail("Insufficient Permissions"),
            _ => card.run(t, a),
        });
        let r = temp_root("gpu-boot-refused");
        assert_eq!(boot_apply(r.config(), refuse, &say), 1);
        // Stored policy with persist == false is skipped on boot (falls back to boot_default: snappy).
        let (r, run) = rtx("gpu-boot-nopersist");
        r.write(CLOCK_FILE, r#"{"mode": "custom", "vram_floor_mhz": 810, "core_cap_mhz": 1800, "persist": false}"#);
        assert_eq!(boot_apply(r.config(), run.clone(), &say), 0);
        assert_eq!(clock_calls(&run), ["-lmc 5001,10501", "-rgc"]);
    }

    #[test]
    fn gpu_core_clock_failure_rolls_back_memory_clock() {
        let r = temp_root("gpu-rollback");
        let run = MockRunner::new(|t, a| match t {
            Tool::GpuSmi if a.iter().any(|x| x.starts_with("--query-gpu=index")) => ok("0, 00000000:01:00.0, RTX 4070 Ti\n"),
            Tool::GpuSmi if a.iter().any(|x| x.starts_with("--query-gpu=pstate")) => ok("P8, 35, 0, 12.0, 210, 405, 3105, 10501\n"),
            Tool::GpuSmi if a.iter().any(|x| x.starts_with("--query-supported-clocks")) => ok("10501\n5001\n810\n405\n"),
            Tool::GpuSmi if a.contains(&"-lgc") => fail("driver rejected core clock"),
            _ => ok(""),
        });
        let b = bench(&r, &run);
        assert_eq!(b.error("SetClockPolicy", &("snappy", 0u32, 2400u32, false)), "Failed");
        assert_eq!(clock_calls(&run), ["-lmc 5001,10501", "-lgc 210,2400", "-rmc"]);
    }

    #[test]
    fn driver_tracks_probe_and_boot_switch() {
        let r = temp_root("gpu-driver-tracks");
        r.write("/usr/local/sbin/nfua-gpu-boot", "#!/bin/sh\n");
        r.write("/proc/cmdline", "BOOT_IMAGE=/vmlinuz nfua_rust_gpu=620 quiet\n");
        r.write("/sys/module/nvidia_rs/srcversion", "04345853\n");
        r.write(
            "/lib/modules/7.3.8-nfua3/updates/nvrs/manifest",
            "kernel 7.3.8-nfua3\nsigner Test Signer\nmodule nvidia_rs.ko abcd 04345853\n",
        );
        r.write("/opt/nfua/nvidia-595/VERSION", "595.112.07\n");

        let status_out = "\
live track:        620 Rust (nvidia_rs)   [kernel 7.3.8-nfua3]
live driver:       nvidia_rs srcversion 04345853 (+ bridge: loaded)
userspace:         no (system userspace in use)
staged Rust set:   nvidia_rs 04345853, signer 'Test Signer', verifies OK
595 track:         ready (595.112.07, Canonical-signed, 7.0.0-48-generic)
Secure Boot:       SecureBoot disabled
next boot:         NFUA OS — NVIDIA 620  [default]
default entry:     NFUA OS — NVIDIA 620
";
        let run = MockRunner::new(move |t, a| match (t, a) {
            (Tool::GpuBoot, ["status"]) => ok(status_out),
            (Tool::GpuBoot, ["rust"]) => ok("Next boot ONLY: NFUA OS — NVIDIA 620 Rust (test)"),
            (Tool::GpuBoot, ["595"]) => ok("Next boot ONLY: NFUA OS — NVIDIA 595 (Secure Boot)"),
            (Tool::GpuBoot, ["stock"]) => ok("One-shot cleared: next boot is NFUA OS — NVIDIA 620."),
            other => fail(&format!("{other:?}")),
        });
        let b = bench(&r, &run);
        let info = b.json("GetDriverTracks", &());
        assert_eq!(info["available"], json!(true));
        assert_eq!(info["active_track"], json!("rust"));
        assert_eq!(info["next_boot_track"], json!("stock"));
        assert_eq!(info["rust_staged"], json!(true));
        assert_eq!(info["rust_verified"], json!(true));
        assert_eq!(info["track_595_ready"], json!(true));
        assert_eq!(info["track_595_version"], json!("595.112.07"));
        assert_eq!(info["secure_boot_enabled"], json!(false));

        // Invalid tracks fail BEFORE polkit.
        for bad in ["", "620", "invalid", "--grubenv", "rust\n"] {
            assert_eq!(b.error("SetDriverBootTrack", &(bad,)), "Invalid", "{bad:?}");
        }
        assert!(b.auth.asked.lock().unwrap().is_empty());

        for track in ["rust", "595", "stock"] {
            let res = b.json("SetDriverBootTrack", &(track,));
            assert_eq!(res["ok"], json!(true));
            assert_eq!(res["track"], json!(track));
        }
        assert!(run.lines().contains(&"GpuBoot rust".to_string()));
        assert!(run.lines().contains(&"GpuBoot 595".to_string()));
        assert!(run.lines().contains(&"GpuBoot stock".to_string()));
    }

    #[test]
    fn driver_tracks_refused_and_missing_binary() {
        for (answer, gate, kind) in refusals() {
            let r = temp_root("gpu-driver-refuse");
            r.write("/usr/local/sbin/nfua-gpu-boot", "#!/bin/sh\n");
            let run = MockRunner::new(|_, _| ok(""));
            let b = Bench::with(&r.config(), Arc::new(Gpu::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetDriverBootTrack", &("rust",)), kind);
            assert!(run.lines().is_empty());
        }

        let r = temp_root("gpu-driver-absent");
        let run = MockRunner::new(|_, _| fail("not installed"));
        let b = bench(&r, &run);
        let info = b.json("GetDriverTracks", &());
        assert_eq!(info["available"], json!(false));
        assert_eq!(b.error("SetDriverBootTrack", &("rust",)), "Failed");
    }
}
