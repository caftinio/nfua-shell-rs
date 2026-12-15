//! Read-only vertical silicon unit health check (`nfua-sched --silicon-check [--json]`).
//!
//! Inspects `nfua-kernel` (`sched_ext`, `PREEMPT`, BBR), `nfua-sched` (CCD topology,
//! `TID_FLAG_STRICT_VIP` BPF map, NVIDIA IRQ CCD0 affinity), and `nvidia_rs` / `modeset-bridge`
//! (loaded module, Silicon Link v1, `PERF_BOOST` endpoint, NVML Solid-P0 readiness, live
//! clock/temp/power, and zero stale game-lock verification) in < 20 ms with zero mutations.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

use crate::affinity;
use crate::gpu_clock_guard::{EsportsGpuClockGuard, GpuClocksConfig, NvmlClient};
use crate::gpu_prio;
use crate::irq_pin;
use crate::silicon_link::{SiliconLink, NV_RS_FLAG_GSP_ACTIVE, NV_RS_FLAG_PERF_BOOST_ON};
use crate::topo;

const O_NOFOLLOW: i32 = 0x20000;
const O_CLOEXEC: i32 = 0x80000;
const O_NONBLOCK: i32 = 0x00800;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuIrqHealth {
    pub irq: u32,
    pub device: String,
    pub affinity: String,
    pub effective: Option<String>,
    pub pinned_to_ccd0: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiliconCheckReport {
    pub verdict: &'static str,
    pub elapsed_us: u64,
    // Kernel layer
    pub kernel_release: String,
    pub kernel_version: String,
    pub preempt: String,
    pub clocksource: String,
    pub sched_ext_state: String,
    pub sched_ext_ops: String,
    pub tcp_cc: String,
    pub default_qdisc: String,
    // Scheduler layer
    pub topo_kind: &'static str,
    pub nr_cpus: u32,
    pub nr_online_cpus: u32,
    pub has_smt: bool,
    pub ccd0_cpus: Option<String>,
    pub ccd1_cpus: Option<String>,
    pub strict_vip_bpf_map: bool,
    pub daemon_mode: String,
    pub daemon_games: u32,
    pub gpu_irqs: Vec<GpuIrqHealth>,
    pub gpu_irqs_pinned_ccd0: bool,
    // GPU Driver layer
    pub nvidia_pci_present: bool,
    pub gpu_driver: &'static str,
    pub modeset_bridge_loaded: bool,
    pub silicon_link_status: &'static str,
    pub silicon_link_hot_kaddr: u64,
    pub silicon_link_gsp_active: Option<bool>,
    pub perf_boost_endpoint: &'static str,
    pub perf_boost_external: Option<bool>,
    pub nvml_ready: bool,
    pub gpu_clock_mode: &'static str,
    pub gpu_core_cap_mhz: Option<u32>,
    pub gpu_thermal_ceiling_c: u32,
    pub gpu_pstate: Option<u32>,
    pub gpu_gr_clk_mhz: Option<u32>,
    pub gpu_mem_clk_mhz: Option<u32>,
    pub gpu_temp_c: Option<u32>,
    pub gpu_power_mw: Option<u32>,
    pub gpu_power_cap_mw: Option<u32>,
    pub gpu_lock_journal_status: &'static str,
    pub stale_game_locks: Vec<String>,
    // Summary
    pub remediations: Vec<String>,
}

fn read_trimmed(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > 65_536 {
        return None;
    }
    let mut s = String::new();
    file.take(65_537).read_to_string(&mut s).ok()?;
    Some(s.trim().to_string())
}

fn read_proc_modules(proc_root: &Path) -> Vec<String> {
    let Some(text) = read_trimmed(&proc_root.join("modules")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

fn parse_preempt_mode(version: &str, sys_root: &Path) -> String {
    if let Some(p) = read_trimmed(&sys_root.join("kernel/debug/sched/preempt")) {
        for tok in p.split_whitespace() {
            if let Some(inner) = tok.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                return inner.to_string();
            }
        }
    }
    for tok in version.split_whitespace() {
        if tok.starts_with("PREEMPT") {
            return tok.to_string();
        }
    }
    "unknown".into()
}

fn has_nvidia_pci_gpu(sys_root: &Path) -> bool {
    let Ok(rd) = fs::read_dir(sys_root.join("bus/pci/devices")) else {
        return false;
    };
    for ent in rd.flatten() {
        let dev = ent.path();
        let Some(vendor) = read_trimmed(&dev.join("vendor")) else {
            continue;
        };
        if !vendor.eq_ignore_ascii_case("0x10de") {
            continue;
        }
        let Some(class_hex) = read_trimmed(&dev.join("class")) else {
            continue;
        };
        if let Ok(class) = u32::from_str_radix(class_hex.trim_start_matches("0x"), 16) {
            if irq_pin::is_gpu_class(class) {
                return true;
            }
        }
    }
    false
}

fn detect_gpu_driver(
    root: &Path,
    proc_root: &Path,
    sys_root: &Path,
) -> (&'static str, bool) {
    let modules = read_proc_modules(proc_root);
    let mod_loaded = |name: &str| modules.iter().any(|m| m == name);

    let sys_mod_rs = sys_root.join("module/nvidia_rs").exists();
    let sys_mod_nv_target_rs = fs::read_link(sys_root.join("module/nvidia"))
        .ok()
        .and_then(|t| t.file_name().map(|n| n == "nvidia_rs"))
        .unwrap_or(false);
    let ver_rs = read_trimmed(&proc_root.join("driver/nvidia/version"))
        .is_some_and(|v| v.contains("nvdriver") || v.contains("Rust"));

    let modeset_bridge_loaded = mod_loaded("nvidia_rs_modeset_bridge")
        || sys_root.join("module/nvidia_rs_modeset_bridge").exists();

    let driver = if mod_loaded("nvidia_rs") || sys_mod_rs || sys_mod_nv_target_rs || ver_rs {
        "nvidia_rs"
    } else if mod_loaded("nvidia")
        || sys_root.join("module/nvidia").exists()
        || root.join("proc/driver/nvidia/version").exists()
    {
        "stock_nvidia"
    } else {
        "absent"
    };
    (driver, modeset_bridge_loaded)
}

fn parse_public_state(path: &Path) -> (String, u32) {
    let Some(text) = read_trimmed(path) else {
        return ("absent".into(), 0);
    };
    let mut mode = String::from("unknown");
    let mut games = 0u32;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "mode" => mode = v.trim().to_string(),
                "games" => games = v.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    (mode, games)
}

#[derive(Debug, Default)]
struct HwmonGpuTelemetry {
    temp_c: Option<u32>,
    power_mw: Option<u32>,
    gr_mhz: Option<u32>,
    mem_mhz: Option<u32>,
    pstate: Option<u32>,
}

fn read_hwmon_gpu_telemetry(sys_root: &Path, pci_bdf: Option<&str>) -> HwmonGpuTelemetry {
    let mut out = HwmonGpuTelemetry::default();

    let mut candidate_dirs = Vec::new();
    if let Some(bdf) = pci_bdf {
        let dir = sys_root.join("bus/pci/devices").join(bdf).join("hwmon");
        if dir.is_dir() {
            candidate_dirs.push(dir);
        }
    }
    if candidate_dirs.is_empty() {
        if let Ok(rd) = fs::read_dir(sys_root.join("bus/pci/devices")) {
            for ent in rd.flatten() {
                let hwmon = ent.path().join("hwmon");
                if hwmon.is_dir() {
                    candidate_dirs.push(hwmon);
                }
            }
        }
    }

    for hwmon_root in candidate_dirs {
        let Ok(rd) = fs::read_dir(&hwmon_root) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if read_trimmed(&p.join("name")).as_deref() != Some("nvdriver") {
                continue;
            }
            if out.temp_c.is_none() {
                out.temp_c = read_trimmed(&p.join("temp1_input"))
                    .and_then(|v| v.parse::<u32>().ok())
                    .map(|mc| mc / 1000);
            }
            if out.power_mw.is_none() {
                out.power_mw = read_trimmed(&p.join("power1_average"))
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|uw| (uw / 1000) as u32);
            }
            if out.gr_mhz.is_none() {
                out.gr_mhz = read_trimmed(&p.join("gpc_clock_mhz")).and_then(|v| v.parse::<u32>().ok());
            }
            if out.mem_mhz.is_none() {
                out.mem_mhz = read_trimmed(&p.join("mem_clock_mhz")).and_then(|v| v.parse::<u32>().ok());
            }
            if out.pstate.is_none() {
                out.pstate = read_trimmed(&p.join("pstate"))
                    .and_then(|v| v.trim_start_matches(['P', 'p']).parse::<u32>().ok());
            }
        }
    }
    out
}

fn check_nvml_ready(root: &Path, check_dlopen: bool) -> bool {
    if check_dlopen && root == Path::new("/") {
        return NvmlClient::library_ready();
    }
    root.join("usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1").exists()
        || root.join("usr/lib64/libnvidia-ml.so.1").exists()
}

pub fn run_silicon_check(
    root: &Path,
    bpf_object_bytes: &[u8],
    check_dlopen: bool,
) -> SiliconCheckReport {
    let t0 = Instant::now();
    let proc_root = root.join("proc");
    let sys_root = root.join("sys");
    let is_real_root = root == Path::new("/");

    // 1. Kernel layer
    let kernel_release =
        read_trimmed(&proc_root.join("sys/kernel/osrelease")).unwrap_or_else(|| "unknown".into());
    let kernel_version =
        read_trimmed(&proc_root.join("sys/kernel/version")).unwrap_or_else(|| "unknown".into());
    let preempt = parse_preempt_mode(&kernel_version, &sys_root);
    let clocksource =
        read_trimmed(&sys_root.join("devices/system/clocksource/clocksource0/current_clocksource"))
            .unwrap_or_else(|| "unknown".into());
    let sched_ext_state =
        read_trimmed(&sys_root.join("kernel/sched_ext/state")).unwrap_or_else(|| "unavailable".into());
    let sched_ext_ops =
        read_trimmed(&sys_root.join("kernel/sched_ext/root/ops")).unwrap_or_else(|| "none".into());
    let tcp_cc = read_trimmed(&proc_root.join("sys/net/ipv4/tcp_congestion_control"))
        .unwrap_or_else(|| "unknown".into());
    let default_qdisc =
        read_trimmed(&proc_root.join("sys/net/core/default_qdisc")).unwrap_or_else(|| "unknown".into());

    // 2. Scheduler layer
    let topo_info = topo::detect_at(&sys_root, None);
    let ccd_split = affinity::ccd_split(&topo_info);
    let (ccd0_cpus, ccd1_cpus) = match &ccd_split {
        Some((c0, c1)) => (
            Some(affinity::format_cpulist(c0)),
            Some(affinity::format_cpulist(c1)),
        ),
        None => (None, None),
    };
    let strict_vip_bpf_map = crate::btf_has_name(bpf_object_bytes, "tid_class_map");
    let (daemon_mode, daemon_games) = parse_public_state(&root.join("run/nfua-sched-pub/state"));

    // 3. GPU Driver layer
    let nvidia_pci_present = has_nvidia_pci_gpu(&sys_root);
    let (gpu_driver, modeset_bridge_loaded) = detect_gpu_driver(root, &proc_root, &sys_root);

    let rs_link_path = proc_root.join("driver/nvidia/rs_sched_link");
    let mut slink = SiliconLink::with_path(&rs_link_path, is_real_root);
    let (silicon_link_status, silicon_link_hot_kaddr, silicon_link_gsp_active, slink_perf_boost, slink_tel) =
        if slink.try_open() {
            let flags = slink.hot_flags();
            let kaddr = slink.hot_kaddr();
            let tel = slink.gpu_telemetry();
            (
                "live",
                kaddr,
                Some((flags & NV_RS_FLAG_GSP_ACTIVE) != 0),
                Some((flags & NV_RS_FLAG_PERF_BOOST_ON) != 0),
                tel,
            )
        } else {
            match fs::symlink_metadata(&rs_link_path) {
                Ok(m) if m.file_type().is_symlink() => ("untrusted", 0, None, None, None),
                Ok(_) => match OpenOptions::new().read(true).open(&rs_link_path) {
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                        ("present_root_only", 0, None, None, None)
                    }
                    _ => ("untrusted", 0, None, None, None),
                },
                Err(_) => ("absent", 0, None, None, None),
            }
        };

    let gpu_prio_path = proc_root.join("driver/nvidia/gpu-prio");
    let prio_info = gpu_prio::read_driver_info(&gpu_prio_path);
    let perf_boost_endpoint = match fs::symlink_metadata(&gpu_prio_path) {
        Ok(m) if m.file_type().is_symlink() => "symlink",
        Ok(_) => {
            if prio_info.as_ref().is_some_and(|i| i.game_p0_active == Some(true)) {
                "active"
            } else {
                "ready"
            }
        }
        Err(_) => "absent",
    };

    // IRQ verification (using Silicon Link hint if available, else PCI class scan)
    let slink_hint = slink_tel
        .as_ref()
        .filter(|t| !t.pci_bdf.is_empty() && !t.irq_vecs.is_empty())
        .map(|t| (t.pci_bdf.as_str(), t.irq_vecs.as_slice()));
    let gpu_lines = irq_pin::find_gpu_lines(&sys_root, slink_hint);
    let mut gpu_irqs = Vec::with_capacity(gpu_lines.len());
    let mut gpu_irqs_pinned_ccd0 = true;
    let ccd0_can_pin = ccd_split
        .as_ref()
        .is_some_and(|(c0, _)| c0.len() >= 5);

    for line in &gpu_lines {
        let cur_set = irq_pin::read_irq_affinity(&proc_root, line.irq);
        let eff_set = irq_pin::read_effective_affinity(&proc_root, line.irq);
        let pinned = if let Some((ref ccd0, _)) = ccd_split {
            if !ccd0_can_pin {
                true
            } else {
                let cur_ok = cur_set
                    .as_ref()
                    .is_some_and(|s| !s.is_empty() && s.is_subset(ccd0));
                let eff_ok = eff_set
                    .as_ref()
                    .is_none_or(|s| !s.is_empty() && s.is_subset(ccd0));
                cur_ok && eff_ok
            }
        } else {
            true
        };
        if !pinned {
            gpu_irqs_pinned_ccd0 = false;
        }
        gpu_irqs.push(GpuIrqHealth {
            irq: line.irq,
            device: line.device.clone(),
            affinity: cur_set
                .as_ref()
                .map(affinity::format_cpulist)
                .unwrap_or_else(|| "unknown".into()),
            effective: eff_set.as_ref().map(affinity::format_cpulist),
            pinned_to_ccd0: pinned,
        });
    }

    let cfg: GpuClocksConfig = EsportsGpuClockGuard::read_gpu_config_at(&root.join("etc/nfua/gpu-clocks.json"));
    let nvml_ready = check_nvml_ready(root, check_dlopen);
    let gpu_clock_mode = if cfg.user_adaptive_only {
        "adaptive"
    } else {
        "snappy"
    };

    let bdf_hint = slink_tel
        .as_ref()
        .map(|t| t.pci_bdf.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| gpu_lines.first().map(|l| l.device.as_str()));
    let hw = read_hwmon_gpu_telemetry(&sys_root, bdf_hint);

    let gpu_pstate = slink_tel
        .as_ref()
        .map(|t| u32::from(t.pstate))
        .or_else(|| prio_info.as_ref().and_then(|i| i.pstate))
        .or(hw.pstate);
    let gpu_gr_clk_mhz = slink_tel
        .as_ref()
        .and_then(|t| (t.gr_clk_mhz > 0).then_some(t.gr_clk_mhz))
        .or_else(|| prio_info.as_ref().and_then(|i| i.gpc_mhz))
        .or(hw.gr_mhz);
    let gpu_mem_clk_mhz = slink_tel
        .as_ref()
        .and_then(|t| (t.mem_clk_mhz > 0).then_some(t.mem_clk_mhz))
        .or_else(|| prio_info.as_ref().and_then(|i| i.mem_mhz))
        .or(hw.mem_mhz);
    let gpu_temp_c = prio_info
        .as_ref()
        .and_then(|i| i.temp_c)
        .or(hw.temp_c);
    let gpu_power_cap_mw = prio_info.as_ref().and_then(|i| i.cap_mw);
    let gpu_power_mw = hw.power_mw;
    let perf_boost_external = prio_info
        .as_ref()
        .and_then(|i| i.external)
        .or(slink_perf_boost);

    // Zero stale game-lock check
    let mut stale_game_locks = Vec::new();
    let lock_journal = root.join("run/nfua-sched/gpu-locked");
    let gpu_lock_journal_status = match fs::symlink_metadata(&lock_journal) {
        Ok(_) => {
            if daemon_games == 0 && daemon_mode != "esports" {
                stale_game_locks.push(format!(
                    "{} exists while daemon mode={} games={}",
                    lock_journal.display(),
                    daemon_mode,
                    daemon_games
                ));
                "stale"
            } else {
                "locked_in_game"
            }
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => "unverified_non_root",
        Err(_) => "clean",
    };
    if perf_boost_external == Some(true)
        && daemon_games == 0
        && daemon_mode != "esports"
        && daemon_mode != "absent"
    {
        stale_game_locks.push(format!(
            "external perf_boost lease active while daemon mode={} games={}",
            daemon_mode, daemon_games
        ));
    }

    // Verdict & exact actionable remediations
    let mut remediations = Vec::new();
    if sched_ext_state != "enabled" {
        remediations.push(format!(
            "sched_ext state is '{sched_ext_state}' (expected 'enabled'); start nfua-sched.service or verify CONFIG_SCHED_CLASS_EXT=y"
        ));
    } else if sched_ext_ops != "nfua_sched" {
        remediations.push(format!(
            "active sched_ext ops is '{sched_ext_ops}' (expected 'nfua_sched'); restart nfua-sched.service"
        ));
    }
    if tcp_cc != "bbr" && tcp_cc != "unknown" {
        remediations.push(format!(
            "TCP congestion control is '{tcp_cc}' (expected 'bbr'); apply 60-nfua-net sysctl"
        ));
    }
    if !strict_vip_bpf_map {
        remediations.push(
            "BPF object missing tid_class_map (TID_FLAG_STRICT_VIP); rebuild nfua-sched-rs".into(),
        );
    }
    if ccd_split.is_some() && ccd0_can_pin && !gpu_irqs_pinned_ccd0 {
        let ccd0_str = ccd0_cpus.as_deref().unwrap_or("0-7");
        for g in gpu_irqs.iter().filter(|g| !g.pinned_to_ccd0) {
            remediations.push(format!(
                "GPU IRQ {} ({}) affinity '{}' drifted off CCD0 ({}); restart nfua-sched.service or check managed IRQ routing",
                g.irq, g.device, g.affinity, ccd0_str
            ));
        }
    }
    if gpu_driver == "stock_nvidia" {
        remediations.push(format!(
            "stock nvidia module loaded instead of nvidia_rs for kernel {kernel_release}; install nvidia_rs via sudo /usr/local/sbin/nfua-rust-gpu-install"
        ));
    } else if gpu_driver == "absent" && nvidia_pci_present {
        remediations.push(format!(
            "NVIDIA PCI GPU present but nvidia_rs is not loaded for kernel {kernel_release}; rebuild/install nvidia_rs DKMS or run nfua-rust-gpu-install"
        ));
    } else if gpu_driver == "nvidia_rs" {
        if !modeset_bridge_loaded {
            remediations.push(
                "nvidia_rs loaded without nvidia_rs_modeset_bridge; verify module stack / depmod".into(),
            );
        }
        if silicon_link_status == "absent" || silicon_link_status == "untrusted" {
            remediations.push(format!(
                "Silicon Link v1 node /proc/driver/nvidia/rs_sched_link is {silicon_link_status}; verify nvidia_rs Silicon Link build"
            ));
        }
        if perf_boost_endpoint != "ready" && perf_boost_endpoint != "active" {
            remediations.push(format!(
                "PERF_BOOST endpoint /proc/driver/nvidia/gpu-prio is {perf_boost_endpoint}; verify nvidia_rs build"
            ));
        }
    }
    if !stale_game_locks.is_empty() {
        for s in &stale_game_locks {
            remediations.push(format!(
                "stale GPU game lock detected ({s}); clear stale state or restart nfua-sched.service"
            ));
        }
    }

    let verdict = if remediations.is_empty() {
        "GREEN"
    } else {
        "DEGRADED"
    };
    let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);

    SiliconCheckReport {
        verdict,
        elapsed_us,
        kernel_release,
        kernel_version,
        preempt,
        clocksource,
        sched_ext_state,
        sched_ext_ops,
        tcp_cc,
        default_qdisc,
        topo_kind: topo_info.kind.as_str(),
        nr_cpus: topo_info.nr_cpus,
        nr_online_cpus: topo_info.nr_online_cpus,
        has_smt: topo_info.has_smt,
        ccd0_cpus,
        ccd1_cpus,
        strict_vip_bpf_map,
        daemon_mode,
        daemon_games,
        gpu_irqs,
        gpu_irqs_pinned_ccd0,
        nvidia_pci_present,
        gpu_driver,
        modeset_bridge_loaded,
        silicon_link_status,
        silicon_link_hot_kaddr,
        silicon_link_gsp_active,
        perf_boost_endpoint,
        perf_boost_external,
        nvml_ready,
        gpu_clock_mode,
        gpu_core_cap_mhz: cfg.core_cap_mhz,
        gpu_thermal_ceiling_c: cfg.effective_thermal_ceiling(),
        gpu_pstate,
        gpu_gr_clk_mhz,
        gpu_mem_clk_mhz,
        gpu_temp_c,
        gpu_power_mw,
        gpu_power_cap_mw,
        gpu_lock_journal_status,
        stale_game_locks,
        remediations,
    }
}

impl SiliconCheckReport {
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "SILICON_UNIT: {} ({:.2} ms)\n",
            self.verdict,
            self.elapsed_us as f64 / 1000.0
        ));
        out.push_str(&format!(
            "  [Kernel]    release={} preempt={} clocksource={} sched_ext={}:{} tcp_cc={} qdisc={}\n",
            self.kernel_release,
            self.preempt,
            self.clocksource,
            self.sched_ext_state,
            self.sched_ext_ops,
            self.tcp_cc,
            self.default_qdisc
        ));
        let irq_summary = if self.gpu_irqs.is_empty() {
            "none".to_string()
        } else {
            self.gpu_irqs
                .iter()
                .map(|g| {
                    let eff = g.effective.as_deref().unwrap_or("-");
                    format!(
                        "{}({})={} [eff={} {}]",
                        g.irq,
                        g.device,
                        g.affinity,
                        eff,
                        if g.pinned_to_ccd0 { "CCD0-OK" } else { "DRIFT" }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "  [Scheduler] topo={} cpus={}/{} smt={} ccd0={} ccd1={} strict_vip_map={} daemon={}(games={}) gpu_irqs=[{}]\n",
            self.topo_kind,
            self.nr_online_cpus,
            self.nr_cpus,
            self.has_smt,
            self.ccd0_cpus.as_deref().unwrap_or("none"),
            self.ccd1_cpus.as_deref().unwrap_or("none"),
            self.strict_vip_bpf_map,
            self.daemon_mode,
            self.daemon_games,
            irq_summary
        ));
        let fmt_opt = |v: Option<u32>, unit: &str| -> String {
            v.map(|n| format!("{n}{unit}")).unwrap_or_else(|| "n/a".into())
        };
        let pwr_str = match (self.gpu_power_mw, self.gpu_power_cap_mw) {
            (Some(p), Some(cap)) => format!("{:.1}W/{:.0}W", p as f64 / 1000.0, cap as f64 / 1000.0),
            (Some(p), None) => format!("{:.1}W", p as f64 / 1000.0),
            (None, Some(cap)) => format!("cap={:.0}W", cap as f64 / 1000.0),
            (None, None) => "n/a".into(),
        };
        out.push_str(&format!(
            "  [GPU]       driver={} modeset_bridge={} silicon_link={}(kaddr=0x{:x}) perf_boost={}(ext={}) nvml_ready={} guard_mode={} cap={} ceil={}C pstate={} gr={} mem={} temp={} power={} lock_journal={}\n",
            self.gpu_driver,
            self.modeset_bridge_loaded,
            self.silicon_link_status,
            self.silicon_link_hot_kaddr,
            self.perf_boost_endpoint,
            self.perf_boost_external.map(|b| if b { "1" } else { "0" }).unwrap_or("?"),
            self.nvml_ready,
            self.gpu_clock_mode,
            fmt_opt(self.gpu_core_cap_mhz, "MHz"),
            self.gpu_thermal_ceiling_c,
            self.gpu_pstate.map(|p| format!("P{p}")).unwrap_or_else(|| "n/a".into()),
            fmt_opt(self.gpu_gr_clk_mhz, "MHz"),
            fmt_opt(self.gpu_mem_clk_mhz, "MHz"),
            fmt_opt(self.gpu_temp_c, "C"),
            pwr_str,
            self.gpu_lock_journal_status
        ));
        for rem in &self.remediations {
            out.push_str(&format!("  [REMEDIATE] {rem}\n"));
        }
        out
    }

    pub fn format_json(&self) -> String {
        let mut s = String::from("{");
        s.push_str(&format!("\"verdict\":\"{}\",", json_escape(self.verdict)));
        s.push_str(&format!("\"elapsed_us\":{},", self.elapsed_us));

        s.push_str("\"kernel\":{");
        s.push_str(&format!("\"release\":\"{}\",", json_escape(&self.kernel_release)));
        s.push_str(&format!("\"version\":\"{}\",", json_escape(&self.kernel_version)));
        s.push_str(&format!("\"preempt\":\"{}\",", json_escape(&self.preempt)));
        s.push_str(&format!("\"clocksource\":\"{}\",", json_escape(&self.clocksource)));
        s.push_str(&format!("\"sched_ext_state\":\"{}\",", json_escape(&self.sched_ext_state)));
        s.push_str(&format!("\"sched_ext_ops\":\"{}\",", json_escape(&self.sched_ext_ops)));
        s.push_str(&format!("\"tcp_cc\":\"{}\",", json_escape(&self.tcp_cc)));
        s.push_str(&format!("\"default_qdisc\":\"{}\"", json_escape(&self.default_qdisc)));
        s.push_str("},");

        s.push_str("\"scheduler\":{");
        s.push_str(&format!("\"topo\":\"{}\",", json_escape(self.topo_kind)));
        s.push_str(&format!("\"nr_cpus\":{},", self.nr_cpus));
        s.push_str(&format!("\"nr_online_cpus\":{},", self.nr_online_cpus));
        s.push_str(&format!("\"has_smt\":{},", self.has_smt));
        s.push_str(&format!("\"ccd0_cpus\":{},", opt_json_str(self.ccd0_cpus.as_deref())));
        s.push_str(&format!("\"ccd1_cpus\":{},", opt_json_str(self.ccd1_cpus.as_deref())));
        s.push_str(&format!("\"strict_vip_bpf_map\":{},", self.strict_vip_bpf_map));
        s.push_str(&format!("\"daemon_mode\":\"{}\",", json_escape(&self.daemon_mode)));
        s.push_str(&format!("\"daemon_games\":{},", self.daemon_games));
        s.push_str(&format!("\"gpu_irqs_pinned_ccd0\":{},", self.gpu_irqs_pinned_ccd0));
        s.push_str("\"gpu_irqs\":[");
        for (i, g) in self.gpu_irqs.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(
                "{{\"irq\":{},\"device\":\"{}\",\"affinity\":\"{}\",\"effective\":{},\"pinned_to_ccd0\":{}}}",
                g.irq,
                json_escape(&g.device),
                json_escape(&g.affinity),
                opt_json_str(g.effective.as_deref()),
                g.pinned_to_ccd0
            ));
        }
        s.push_str("]},");

        s.push_str("\"gpu\":{");
        s.push_str(&format!("\"nvidia_pci_present\":{},", self.nvidia_pci_present));
        s.push_str(&format!("\"driver\":\"{}\",", json_escape(self.gpu_driver)));
        s.push_str(&format!("\"modeset_bridge_loaded\":{},", self.modeset_bridge_loaded));
        s.push_str(&format!("\"silicon_link_status\":\"{}\",", json_escape(self.silicon_link_status)));
        s.push_str(&format!("\"silicon_link_hot_kaddr\":\"0x{:x}\",", self.silicon_link_hot_kaddr));
        s.push_str(&format!("\"silicon_link_gsp_active\":{},", opt_json_bool(self.silicon_link_gsp_active)));
        s.push_str(&format!("\"perf_boost_endpoint\":\"{}\",", json_escape(self.perf_boost_endpoint)));
        s.push_str(&format!("\"perf_boost_external\":{},", opt_json_bool(self.perf_boost_external)));
        s.push_str(&format!("\"nvml_ready\":{},", self.nvml_ready));
        s.push_str(&format!("\"guard_mode\":\"{}\",", json_escape(self.gpu_clock_mode)));
        s.push_str(&format!("\"core_cap_mhz\":{},", opt_json_u32(self.gpu_core_cap_mhz)));
        s.push_str(&format!("\"thermal_ceiling_c\":{},", self.gpu_thermal_ceiling_c));
        s.push_str(&format!("\"pstate\":{},", opt_json_u32(self.gpu_pstate)));
        s.push_str(&format!("\"gr_clk_mhz\":{},", opt_json_u32(self.gpu_gr_clk_mhz)));
        s.push_str(&format!("\"mem_clk_mhz\":{},", opt_json_u32(self.gpu_mem_clk_mhz)));
        s.push_str(&format!("\"temp_c\":{},", opt_json_u32(self.gpu_temp_c)));
        s.push_str(&format!("\"power_mw\":{},", opt_json_u32(self.gpu_power_mw)));
        s.push_str(&format!("\"power_cap_mw\":{},", opt_json_u32(self.gpu_power_cap_mw)));
        s.push_str(&format!("\"lock_journal_status\":\"{}\",", json_escape(self.gpu_lock_journal_status)));
        s.push_str("\"stale_game_locks\":[");
        for (i, st) in self.stale_game_locks.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("\"{}\"", json_escape(st)));
        }
        s.push_str("]},");

        s.push_str("\"remediations\":[");
        for (i, r) in self.remediations.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("\"{}\"", json_escape(r)));
        }
        s.push_str("]}\n");
        s
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn opt_json_str(v: Option<&str>) -> String {
    match v {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".into(),
    }
}

fn opt_json_u32(v: Option<u32>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".into(),
    }
}

fn opt_json_bool(v: Option<bool>) -> String {
    match v {
        Some(b) => b.to_string(),
        None => "null".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::silicon_link::{
        NvRsSchedLinkPage, NV_RS_SCHED_LINK_ABI_VER, NV_RS_SCHED_LINK_MAGIC,
        NV_RS_SCHED_LINK_PAGE_SIZE,
    };
    use crate::testfs::FakeRoot;
    use std::io::Write;

    fn build_green_root(tag: &str) -> FakeRoot {
        let root = FakeRoot::new(tag);
        root.write("proc/sys/kernel/osrelease", "7.3.8-nfua3\n");
        root.write("proc/sys/kernel/version", "#1 SMP PREEMPT_DYNAMIC 2026-12-10\n");
        root.write("sys/devices/system/clocksource/clocksource0/current_clocksource", "tsc\n");
        root.write("sys/kernel/sched_ext/state", "enabled\n");
        root.write("sys/kernel/sched_ext/root/ops", "nfua_sched\n");
        root.write("proc/sys/net/ipv4/tcp_congestion_control", "bbr\n");
        root.write("proc/sys/net/core/default_qdisc", "fq_codel\n");

        // Dual-CCD 16-core SMT-off topology (0-7 CCD0, 8-15 CCD1)
        root.write("sys/devices/system/cpu/online", "0-15\n");
        for c in 0..16 {
            let shared = if c < 8 { "0-7" } else { "8-15" };
            root.write(&format!("sys/devices/system/cpu/cpu{c}/cache/index3/shared_cpu_list"), &format!("{shared}\n"));
            root.write(&format!("sys/devices/system/cpu/cpu{c}/cache/index3/size"), "32768K\n");
            root.write(&format!("sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list"), &format!("{c}\n"));
        }

        // Daemon public state (idle)
        root.write("run/nfua-sched-pub/state", "mode=balanced\ngames=0\nnames=none\ngame_pids=none\n");

        // NVIDIA PCI GPU + MSI IRQ 83 pinned to CCD0 core 7
        root.write("sys/bus/pci/devices/0000:2b:00.0/vendor", "0x10de\n");
        root.write("sys/bus/pci/devices/0000:2b:00.0/class", "0x030000\n");
        root.write("sys/bus/pci/devices/0000:2b:00.0/msi_irqs/83", "msi\n");
        root.write("proc/irq/83/smp_affinity_list", "7\n");
        root.write("proc/irq/83/effective_affinity_list", "7\n");

        // Modules & nvidia_rs endpoints
        root.write(
            "proc/modules",
            "nvidia_drm 159744 7 - Live 0x0\nnvidia_modeset 1642496 10 nvidia_drm, Live 0x0\nnvidia_rs_modeset_bridge 12288 1 nvidia_modeset, Live 0x0\nnvidia_rs 9121792 349 nvidia_rs_modeset_bridge, Live 0x0\n",
        );
        root.write("sys/module/nvidia_rs/version", "620.73.04\n");
        root.write("sys/module/nvidia_rs_modeset_bridge/version", "620.73.04\n");
        root.write("proc/driver/nvidia/version", "NVRM version: 620.73.04 (nvdriver clean-room Rust)\n");
        root.write(
            "proc/driver/nvidia/gpu-prio",
            "# policy: auto=1 desktop_boost=1 preempt=1 tracked_pids=0 active_tsgs=0\n\
             # game_p0: auto=1 active=0 fd_refs=0 game_pids=0 external=0 thermal_throttled=0 grace=0 temp_c=38 trip_c=76 resume_c=70 cap_mw=240000 pstate=8 gpc_mhz=210 mem_mhz=405\n",
        );
        root.write(
            "etc/nfua/gpu-clocks.json",
            r#"{"card":"00000000:2B:00.0","core_cap_mhz":2600,"thermal_ceiling_c":76,"mode":"snappy"}"#,
        );
        root.write("usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1", "");

        // Write valid 4096-byte Silicon Link v1 page
        let mut page: Box<NvRsSchedLinkPage> = unsafe { Box::new(std::mem::zeroed()) };
        page.hot.magic = NV_RS_SCHED_LINK_MAGIC;
        page.hot.abi_version = NV_RS_SCHED_LINK_ABI_VER;
        page.hot.hot_kaddr = 0xffff_8881_0000_2000;
        page.hot.flags = NV_RS_FLAG_GSP_ACTIVE;
        page.gpu.irq_vec_count = 1;
        page.gpu.irq_vecs[0] = 83;
        page.gpu.pstate = 8;
        page.gpu.gr_clk_mhz = 210;
        page.gpu.mem_clk_mhz = 405;
        let bdf = b"0000:2b:00.0\0";
        page.gpu.pci_bdf[..bdf.len()].copy_from_slice(bdf);
        root.write("proc/driver/nvidia/rs_sched_link", "");
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&*page as *const NvRsSchedLinkPage).cast::<u8>(),
                NV_RS_SCHED_LINK_PAGE_SIZE,
            )
        };
        let mut f = OpenOptions::new()
            .write(true)
            .open(root.path("proc/driver/nvidia/rs_sched_link"))
            .unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();

        root
    }

    #[test]
    fn silicon_check_green_reports_all_layers_and_runs_under_20ms() {
        let root = build_green_root("sdoc-green");
        let rep = run_silicon_check(&root.base, crate::BPF_OBJECT_BYTES, false);
        assert_eq!(rep.verdict, "GREEN", "remediations: {:?}", rep.remediations);
        assert!(rep.elapsed_us < 20_000, "took {} us", rep.elapsed_us);
        assert_eq!(rep.kernel_release, "7.3.8-nfua3");
        assert_eq!(rep.preempt, "PREEMPT_DYNAMIC");
        assert_eq!(rep.sched_ext_state, "enabled");
        assert_eq!(rep.sched_ext_ops, "nfua_sched");
        assert_eq!(rep.tcp_cc, "bbr");
        assert_eq!(rep.ccd0_cpus.as_deref(), Some("0-7"));
        assert_eq!(rep.ccd1_cpus.as_deref(), Some("8-15"));
        assert!(rep.strict_vip_bpf_map);
        assert!(rep.gpu_irqs_pinned_ccd0);
        assert_eq!(rep.gpu_driver, "nvidia_rs");
        assert!(rep.modeset_bridge_loaded);
        assert_eq!(rep.silicon_link_status, "live");
        assert_eq!(rep.perf_boost_endpoint, "ready");
        assert!(rep.nvml_ready);
        assert_eq!(rep.gpu_core_cap_mhz, Some(2600));
        assert_eq!(rep.gpu_temp_c, Some(38));
        assert_eq!(rep.gpu_power_cap_mw, Some(240_000));
        assert_eq!(rep.gpu_lock_journal_status, "clean");
        assert!(rep.stale_game_locks.is_empty());

        let human = rep.format_human();
        assert!(human.starts_with("SILICON_UNIT: GREEN"), "{human}");
        assert!(human.contains("7.3.8-nfua3"), "{human}");
        assert!(human.contains("CCD0-OK"), "{human}");

        let json = rep.format_json();
        assert!(json.contains(r#""verdict":"GREEN""#), "{json}");
        assert!(json.contains(r#""strict_vip_bpf_map":true"#), "{json}");
        assert!(json.contains(r#""driver":"nvidia_rs""#), "{json}");
        assert!(json.contains(r#""stale_game_locks":[]"#), "{json}");
    }

    #[test]
    fn silicon_check_degraded_catches_missing_scx_drifted_irq_stock_nvidia_and_stale_lock() {
        let root = build_green_root("sdoc-degraded");
        // Break 4 layers at once:
        root.write("sys/kernel/sched_ext/state", "disabled\n");
        root.write("proc/irq/83/smp_affinity_list", "8-15\n");
        root.write("proc/irq/83/effective_affinity_list", "12\n");
        root.write("proc/modules", "nvidia 50000000 1 - Live 0x0\n");
        root.remove("sys/module/nvidia_rs");
        root.remove("sys/module/nvidia_rs_modeset_bridge");
        root.write("sys/module/nvidia/version", "595.45.04\n");
        root.write("proc/driver/nvidia/version", "NVRM version: 595.45.04\n");
        root.remove("proc/driver/nvidia/rs_sched_link");
        root.write("run/nfua-sched/gpu-locked", "00000000:2B:00.0\n");

        let rep = run_silicon_check(&root.base, crate::BPF_OBJECT_BYTES, false);
        assert_eq!(rep.verdict, "DEGRADED");
        assert!(!rep.gpu_irqs_pinned_ccd0);
        assert_eq!(rep.gpu_driver, "stock_nvidia");
        assert_eq!(rep.silicon_link_status, "absent");
        assert_eq!(rep.gpu_lock_journal_status, "stale");
        assert_eq!(rep.stale_game_locks.len(), 1);
        assert!(rep.remediations.iter().any(|r| r.contains("sched_ext state")));
        assert!(rep.remediations.iter().any(|r| r.contains("drifted off CCD0")));
        assert!(rep.remediations.iter().any(|r| r.contains("stock nvidia")));
        assert!(rep.remediations.iter().any(|r| r.contains("stale GPU game lock")));

        let human = rep.format_human();
        assert!(human.starts_with("SILICON_UNIT: DEGRADED"), "{human}");
        assert!(human.contains("[REMEDIATE]"), "{human}");

        let json = rep.format_json();
        assert!(json.contains(r#""verdict":"DEGRADED""#), "{json}");
        assert!(json.contains(r#""gpu_irqs_pinned_ccd0":false"#), "{json}");
        assert!(json.contains(r#""driver":"stock_nvidia""#), "{json}");
    }
}
