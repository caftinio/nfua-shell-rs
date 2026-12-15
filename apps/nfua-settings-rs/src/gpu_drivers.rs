//! Settings → System → Graphics Drivers: hardware classification, driver track discovery,
//! atomic APT branch switching, safe one-shot boot-track switching (`nvidia_rs` / `595`),
//! Mesa cleanup, and 1-click rollback.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::agent_gate;
use nfua_common_rs::paths;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zbus::blocking::Connection;
use zbus::message::{Flags, Message};

use crate::backends;
use crate::gpu_clocks::{unwrap_gvariant_string, GPU1_DEST, GPU1_PATH};
use crate::gpu_tuning::{GpuVendor, VENDOR_NVIDIA};
use crate::pkg_install::{change_packages, undo_last_change, JobResult, PkgError, PkgOps, Stage};
use crate::sys_backends::run_capture;

const HISTORY_FILE: &str = "gpu_driver_history.json";
const DEFAULT_PROPRIETARY_BRANCHES: &[&str] = &["580", "570", "550", "535"];

/// NVIDIA GPU microarchitecture generation used to determine Open-Kernel & `nvidia_rs` support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvidiaArch {
    Blackwell,
    Ada,
    Ampere,
    Turing,
    Volta,
    Pascal,
    Maxwell,
    KeplerOrOlder,
}

impl NvidiaArch {
    /// True for Turing (GTX 16xx / RTX 20xx) and newer GPUs with GSP firmware support.
    #[inline]
    pub fn supports_open_kernel(self) -> bool {
        matches!(self, Self::Turing | Self::Ampere | Self::Ada | Self::Blackwell)
    }

    /// True for Volta / Pascal (GTX 10xx) / Maxwell (GTX 900) / Kepler and older.
    #[inline]
    pub fn is_pre1600_legacy(self) -> bool {
        !self.supports_open_kernel()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blackwell => "Blackwell (RTX 50-series)",
            Self::Ada => "Ada Lovelace (RTX 40-series)",
            Self::Ampere => "Ampere (RTX 30-series)",
            Self::Turing => "Turing (GTX 16xx / RTX 20-series)",
            Self::Volta => "Volta (Pre-1600 Legacy)",
            Self::Pascal => "Pascal (GTX 10-series · Legacy)",
            Self::Maxwell => "Maxwell (GTX 900-series · Legacy)",
            Self::KeplerOrOlder => "Kepler / Older (Legacy)",
        }
    }
}

/// Classify an NVIDIA PCI device ID (`0x10de` vendor) into its architecture generation.
///
/// Cross-verified against `/usr/share/misc/pci.ids`: every Turing+ display GPU is `>= 0x1e00`,
/// while all Volta (`0x1d80..=0x1dff`), Pascal (`0x1500..=0x1d7f` excl. GM20x), Maxwell, and
/// Kepler GPUs are `< 0x1e00`.
pub fn classify_nvidia_pci(device_id: u16) -> NvidiaArch {
    match device_id {
        0x2900..=0xffff => NvidiaArch::Blackwell,
        0x2600..=0x28ff => NvidiaArch::Ada,
        0x2200..=0x25ff => NvidiaArch::Ampere,
        0x1e00..=0x21ff => NvidiaArch::Turing,
        0x1d80..=0x1dff => NvidiaArch::Volta,
        0x1340..=0x14ff | 0x1610..=0x167f | 0x17c0..=0x17ff => NvidiaArch::Maxwell,
        0x1500..=0x1d7f => NvidiaArch::Pascal,
        _ => NvidiaArch::KeplerOrOlder,
    }
}

/// One PCI display or 3D controller detected under `/sys/bus/pci/devices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciAdapter {
    pub pci_slot: String,
    pub vendor_id: u16,
    pub device_id: u16,
    pub vendor: GpuVendor,
    pub model: String,
    pub driver: String,
    pub nvidia_arch: Option<NvidiaArch>,
    pub boot_vga: bool,
}

impl PciAdapter {
    pub fn display_name(&self) -> String {
        if !self.model.is_empty() {
            let v = self.vendor.label();
            if self.model.starts_with(v) {
                return self.model.clone();
            }
            return format!("{v} {}", self.model);
        }
        format!(
            "{} Graphics ({:04x}:{:04x})",
            self.vendor.label(),
            self.vendor_id,
            self.device_id
        )
    }
}

/// Installed driver-related package from `dpkg-query`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPkg {
    pub name: String,
    pub version: String,
    pub held: bool,
}

/// Available NVIDIA driver branch discovered from APT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableBranch {
    /// Package name (`nvidia-driver-620-open`, `nvidia-driver-580`, `nfua-os-nvidia`).
    pub package: String,
    /// Short branch tag (`620-open`, `595-open`, `580`, `nfua-os-nvidia`).
    pub branch: String,
    pub major: u32,
    pub open_kernel: bool,
    pub summary: String,
    pub in_apt_cache: bool,
}

/// State of multi-track boot switching (`io.github.nfuaos.Gpu1.GetDriverTracks`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootTracksState {
    pub available: bool,
    pub active_track: String,
    pub next_boot_track: String,
    pub live_track: String,
    pub live_driver: String,
    pub rust_staged: bool,
    pub rust_verified: bool,
    pub rust_srcversion: String,
    pub rust_signer: String,
    pub track_595_ready: bool,
    pub track_595_version: String,
    pub secure_boot_enabled: bool,
    pub secure_boot_text: String,
    pub next_boot: String,
    pub default_entry: String,
}

impl BootTracksState {
    pub fn from_json(v: &Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let b = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        Self {
            available: b("available"),
            active_track: s("active_track"),
            next_boot_track: s("next_boot_track"),
            live_track: s("live_track"),
            live_driver: s("live_driver"),
            rust_staged: b("rust_staged"),
            rust_verified: b("rust_verified"),
            rust_srcversion: s("rust_srcversion"),
            rust_signer: s("rust_signer"),
            track_595_ready: b("track_595_ready"),
            track_595_version: s("track_595_version"),
            secure_boot_enabled: b("secure_boot_enabled"),
            secure_boot_text: s("secure_boot_text"),
            next_boot: s("next_boot"),
            default_entry: s("default_entry"),
        }
    }
}

/// Persistent rollback metadata saved in `~/.config/nfua/settings/gpu_driver_history.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverSwitchHistory {
    pub last_set_id: Option<String>,
    pub previous_driver: String,
    pub target_driver: String,
    pub timestamp_unix: u64,
}

/// Complete live snapshot of Graphics Drivers state for UI rendering & actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDriversState {
    pub adapters: Vec<PciAdapter>,
    pub kernel_release: String,
    pub active_driver: String,
    pub active_version: String,
    pub secure_boot: Option<bool>,
    pub boot_tracks: BootTracksState,
    pub installed_pkgs: Vec<InstalledPkg>,
    pub installed_branch: Option<String>,
    pub open_branches: Vec<AvailableBranch>,
    pub proprietary_branches: Vec<AvailableBranch>,
    pub history: Option<DriverSwitchHistory>,
    pub has_turing_plus_nvidia: bool,
    pub has_legacy_nvidia: bool,
    pub has_any_nvidia: bool,
}

impl GpuDriversState {
    /// True when a one-shot boot track (`rust` or `595`) is active or armed for next boot.
    pub fn has_oneshot_boot_active_or_armed(&self) -> bool {
        matches!(self.boot_tracks.active_track.as_str(), "rust" | "595")
            || matches!(self.boot_tracks.next_boot_track.as_str(), "rust" | "595")
    }

    /// True when only legacy pre-1600 NVIDIA cards are present (no Turing+ NVIDIA card).
    pub fn legacy_nvidia_only(&self) -> bool {
        self.has_legacy_nvidia && !self.has_turing_plus_nvidia
    }

    /// Package names currently installed that belong to NVIDIA drivers/userspace (safe to swap/clean).
    pub fn removable_nvidia_packages(&self) -> Vec<String> {
        self.installed_pkgs
            .iter()
            .filter(|p| is_driver_swap_package(&p.name))
            .map(|p| p.name.clone())
            .collect()
    }
}

/// Pick the active branch for a collapsed track card:
/// explicit dropdown selection -> installed branch -> newest branch in APT cache -> first branch.
pub fn resolve_selected_branch<'a>(
    branches: &'a [AvailableBranch],
    selected_pkg: Option<&str>,
    installed_branch: Option<&str>,
) -> Option<&'a AvailableBranch> {
    if let Some(pkg) = selected_pkg {
        if let Some(found) = branches.iter().find(|b| b.package == pkg) {
            return Some(found);
        }
    }
    if let Some(inst) = installed_branch {
        if let Some(found) = branches.iter().find(|b| b.branch == inst) {
            return Some(found);
        }
    }
    branches
        .iter()
        .find(|b| b.in_apt_cache)
        .or_else(|| branches.first())
}

/// Compact label shown inside the branch selector button (`580 (nvidia-driver-580)`).
pub fn branch_combo_label(br: &AvailableBranch) -> String {
    if br.package == "nfua-os-nvidia" {
        br.package.clone()
    } else {
        format!("{} ({})", br.branch, br.package)
    }
}

/// Canonical English status key (`Active` / `Available` / `Not in APT Cache` / `Incompatible`)
/// for a branch badge or dropdown option.
pub fn branch_status_key(
    br: &AvailableBranch,
    installed_branch: Option<&str>,
    is_open_track: bool,
    legacy_only: bool,
) -> &'static str {
    if installed_branch == Some(br.branch.as_str()) {
        "Active"
    } else if !br.in_apt_cache {
        "Not in APT Cache"
    } else if is_open_track && legacy_only {
        "Incompatible"
    } else {
        "Available"
    }
}

/// Dropdown popup `(package, localized_label)` items showing branch + availability status.
pub fn branch_dropdown_options(
    loc: &str,
    branches: &[AvailableBranch],
    installed_branch: Option<&str>,
    is_open_track: bool,
    legacy_only: bool,
) -> Vec<(String, String)> {
    branches
        .iter()
        .map(|br| {
            let status_key = branch_status_key(br, installed_branch, is_open_track, legacy_only);
            let status = crate::l10n::tr_for(loc, status_key);
            (br.package.clone(), format!("{} · {status}", branch_combo_label(br)))
        })
        .collect()
}

/// True for NVIDIA driver/DKMS/userspace packages managed during driver switches (never `nvidia-prime`
/// or Mesa or `nvidia-settings` unless part of driver metapackage cleanup; `nvidia-settings` is harmless).
pub fn is_driver_swap_package(name: &str) -> bool {
    let base = name.split(':').next().unwrap_or(name);
    if matches!(base, "nvidia-prime" | "nvidia-settings") {
        return false;
    }
    base == "nfua-os-nvidia"
        || base.starts_with("nvidia-driver-")
        || base.starts_with("nvidia-dkms-")
        || base.starts_with("nvidia-kernel-")
        || base.starts_with("nvidia-utils-")
        || base.starts_with("nvidia-compute-utils-")
        || base.starts_with("nvidia-firmware-")
        || base.starts_with("libnvidia-")
        || base.starts_with("xserver-xorg-video-nvidia-")
        || base.starts_with("linux-modules-nvidia-")
        || base.starts_with("linux-objects-nvidia-")
        || base.starts_with("linux-signatures-nvidia-")
}

/// Backend trait isolating sysfs, APT queries, D-Bus `Gpu1`, and history persistence for unit tests.
pub trait GpuDriverBackend {
    fn read_pci_adapters(&self) -> Vec<PciAdapter>;
    fn active_kernel_release(&self) -> String;
    fn cmdline(&self) -> String;
    fn module_loaded(&self, name: &str) -> bool;
    fn module_version(&self, name: &str) -> Option<String>;
    fn secure_boot_enabled(&self) -> Option<bool>;
    fn installed_nvidia_packages(&self) -> Vec<InstalledPkg>;
    fn available_nvidia_branches(&self) -> Vec<AvailableBranch>;
    fn query_boot_tracks(&self) -> BootTracksState;
    fn set_boot_track(&self, track: &str) -> Result<String, String>;
    fn load_history(&self) -> Option<DriverSwitchHistory>;
    fn save_history(&self, h: &DriverSwitchHistory) -> Result<(), String>;
}

/// Production backend reading real sysfs, dpkg/apt-cache, `io.github.nfuaos.Gpu1`, and XDG config.
pub struct SystemDriverBackend {
    pub sys_root: PathBuf,
}

impl Default for SystemDriverBackend {
    fn default() -> Self {
        Self { sys_root: PathBuf::from("/") }
    }
}

impl SystemDriverBackend {
    fn path(&self, abs: &str) -> PathBuf {
        self.sys_root.join(abs.trim_start_matches('/'))
    }
}

impl GpuDriverBackend for SystemDriverBackend {
    fn read_pci_adapters(&self) -> Vec<PciAdapter> {
        discover_pci_adapters(&self.sys_root)
    }

    fn active_kernel_release(&self) -> String {
        run_capture("uname", &["-r"])
            .filter(|(code, _, _)| *code == 0)
            .map(|(_, stdout, _)| stdout.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into())
    }

    fn cmdline(&self) -> String {
        fs::read_to_string(self.path("/proc/cmdline")).unwrap_or_default()
    }

    fn module_loaded(&self, name: &str) -> bool {
        self.path(&format!("/sys/module/{name}")).exists()
    }

    fn module_version(&self, name: &str) -> Option<String> {
        let ver = fs::read_to_string(self.path(&format!("/sys/module/{name}/version")))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if ver.is_some() {
            return ver;
        }
        fs::read_to_string(self.path(&format!("/sys/module/{name}/srcversion")))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn secure_boot_enabled(&self) -> Option<bool> {
        if let Some(sb) = read_efivars_secure_boot(&self.sys_root) {
            return Some(sb);
        }
        let (_, stdout, _) = run_capture("mokutil", &["--sb-state"])?;
        let text = stdout.to_ascii_lowercase();
        if text.contains("secureboot enabled") {
            Some(true)
        } else if text.contains("secureboot disabled") {
            Some(false)
        } else {
            None
        }
    }

    fn installed_nvidia_packages(&self) -> Vec<InstalledPkg> {
        let Some((_, stdout, _)) = run_capture(
            "dpkg-query",
            &[
                "-W",
                "-f=${Package}\t${Status}\t${Version}\n",
                "nvidia-*",
                "libnvidia-*",
                "xserver-xorg-video-nvidia*",
                "linux-modules-nvidia-*",
                "nfua-os-nvidia*",
            ],
        ) else {
            return Vec::new();
        };
        parse_dpkg_query_lines(&stdout)
    }

    fn available_nvidia_branches(&self) -> Vec<AvailableBranch> {
        let mut lines = String::new();
        if let Some((0, stdout, _)) =
            run_capture("apt-cache", &["search", "^(nvidia-driver-|nfua-os-nvidia)"])
        {
            lines = stdout;
        }
        parse_apt_search_branches(&lines)
    }

    fn query_boot_tracks(&self) -> BootTracksState {
        if let Ok(conn) = Connection::system() {
            if let Ok(msg) = conn.call_method(
                Some(GPU1_DEST),
                GPU1_PATH,
                Some(GPU1_DEST),
                "GetDriverTracks",
                &(),
            ) {
                if let Ok(raw) = msg.body().deserialize::<String>() {
                    let s = unwrap_gvariant_string(&raw).unwrap_or(raw);
                    if let Ok(v) = serde_json::from_str::<Value>(&s) {
                        return BootTracksState::from_json(&v);
                    }
                }
            }
        }
        fallback_boot_tracks(&self.sys_root)
    }

    fn set_boot_track(&self, track: &str) -> Result<String, String> {
        if dry_run_reason().is_some() {
            return Err("Driver boot track changes are disabled in read-only agent/sandbox sessions.".into());
        }
        let conn = Connection::system().map_err(|e| format!("System bus unavailable: {e}"))?;
        let reply = call_gpu1_with_auth(&conn, "SetDriverBootTrack", &(track,))?;
        let v: Value = serde_json::from_str(&reply).unwrap_or_default();
        Ok(v.get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("Boot track updated for next boot.")
            .to_string())
    }

    fn load_history(&self) -> Option<DriverSwitchHistory> {
        let p = history_path()?;
        let text = fs::read_to_string(p).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn save_history(&self, h: &DriverSwitchHistory) -> Result<(), String> {
        let Some(p) = history_path() else {
            return Err("Could not determine config directory.".into());
        };
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
        }
        let json = serde_json::to_string_pretty(h).map_err(|e| format!("serialize history: {e}"))?;
        let tmp = p.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|e| format!("write history tmp: {e}"))?;
        fs::rename(&tmp, &p).map_err(|e| format!("rename history: {e}"))
    }
}

fn call_gpu1_with_auth<B: serde::Serialize + zbus::zvariant::DynamicType>(
    conn: &Connection,
    method: &str,
    body: &B,
) -> Result<String, String> {
    let call = Message::method_call(GPU1_PATH, method)
        .and_then(|b| b.destination(GPU1_DEST))
        .and_then(|b| b.interface(GPU1_DEST))
        .and_then(|b| b.with_flags(Flags::AllowInteractiveAuth))
        .and_then(|b| b.build(body))
        .map_err(|e| format!("Failed to build D-Bus request: {e}"))?;
    let serial = call.primary_header().serial_num();
    let mut stream = std::pin::pin!(zbus::MessageStream::from(conn.inner()));
    conn.send(&call)
        .map_err(|e| format!("Failed to send D-Bus request: {e}"))?;
    let mut timer = async_io::Timer::after(std::time::Duration::from_secs(120));
    use std::future::Future;
    use std::pin::Pin;
    use std::task::Poll;
    use zbus::export::futures_core::Stream;
    let reply = async_io::block_on(std::future::poll_fn(|cx| {
        loop {
            if let Poll::Ready(item) = stream.as_mut().poll_next(cx) {
                match item {
                    Some(Ok(msg)) if msg.header().reply_serial() == Some(serial) => {
                        return Poll::Ready(Ok(msg));
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Poll::Ready(Err(format!("D-Bus error: {e}"))),
                    None => return Poll::Ready(Err("System bus closed.".into())),
                }
            }
            if Pin::new(&mut timer).poll(cx).is_ready() {
                return Poll::Ready(Err("Timed out waiting for authorization.".into()));
            }
            return Poll::Pending;
        }
    }))?;
    if reply.message_type() == zbus::message::Type::Error {
        let name = reply
            .header()
            .error_name()
            .map(|n| n.as_str().to_string())
            .unwrap_or_default();
        let detail = reply.body().deserialize::<String>().unwrap_or_default();
        return Err(if detail.trim().is_empty() { name } else { detail });
    }
    let raw = reply
        .body()
        .deserialize::<String>()
        .map_err(|e| format!("Invalid helper reply: {e}"))?;
    Ok(unwrap_gvariant_string(&raw).unwrap_or(raw))
}

fn history_path() -> Option<PathBuf> {
    paths::config_dir("settings").ok().map(|d| d.join(HISTORY_FILE))
}

/// Non-`None` when running inside an agent or test sandbox and real mutations must be blocked.
pub fn dry_run_reason() -> Option<String> {
    if backends::is_sandboxed() || agent_gate::current_env_is_agent() {
        Some("Read-only session: real driver and boot changes are disabled.".into())
    } else {
        None
    }
}

fn read_efivars_secure_boot(sys_root: &Path) -> Option<bool> {
    let efivars = sys_root.join("sys/firmware/efi/efivars");
    let rd = fs::read_dir(&efivars).ok()?;
    let mut entries: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("SecureBoot-"))
        })
        .collect();
    entries.sort();
    for p in entries {
        if let Ok(data) = fs::read(&p) {
            if data.len() >= 5 {
                return Some((data[4] & 1) != 0);
            }
        }
    }
    None
}

fn parse_hex_u16(raw: &str) -> Option<u16> {
    let s = raw.trim().strip_prefix("0x").or_else(|| raw.trim().strip_prefix("0X")).unwrap_or(raw.trim());
    u16::from_str_radix(s, 16).ok()
}

/// Discover all PCI display (`0x0300*`) and 3D (`0x0302*`) adapters below `sys_root/sys/bus/pci/devices`.
pub fn discover_pci_adapters(sys_root: &Path) -> Vec<PciAdapter> {
    let pci_dir = sys_root.join("sys/bus/pci/devices");
    let Ok(rd) = fs::read_dir(&pci_dir) else {
        return Vec::new();
    };
    let mut slots: Vec<String> = rd
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    slots.sort();

    let pci_ids = ["usr/share/misc/pci.ids", "usr/share/hwdata/pci.ids"]
        .iter()
        .find_map(|rel| fs::read_to_string(sys_root.join(rel)).ok())
        .unwrap_or_default();

    let mut out = Vec::new();
    for slot in slots {
        let dev_dir = pci_dir.join(&slot);
        let Ok(cls) = fs::read_to_string(dev_dir.join("class")) else {
            continue;
        };
        let cls_trim = cls.trim().to_ascii_lowercase();
        if !cls_trim.starts_with("0x0300") && !cls_trim.starts_with("0x0302") {
            continue;
        }
        let Some(vendor_id) = fs::read_to_string(dev_dir.join("vendor")).ok().and_then(|s| parse_hex_u16(&s)) else {
            continue;
        };
        let Some(device_id) = fs::read_to_string(dev_dir.join("device")).ok().and_then(|s| parse_hex_u16(&s)) else {
            continue;
        };
        let driver = fs::read_link(dev_dir.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let boot_vga = fs::read_to_string(dev_dir.join("boot_vga"))
            .ok()
            .is_some_and(|s| s.trim() == "1");
        let vendor = GpuVendor::from_id(vendor_id);
        let model = pci_ids_model(&pci_ids, vendor_id, device_id).unwrap_or_default();
        let nvidia_arch = (vendor_id == VENDOR_NVIDIA).then(|| classify_nvidia_pci(device_id));
        out.push(PciAdapter {
            pci_slot: slot,
            vendor_id,
            device_id,
            vendor,
            model,
            driver,
            nvidia_arch,
            boot_vga,
        });
    }
    out
}

fn pci_ids_model(text: &str, vendor_id: u16, device_id: u16) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let v_tag = format!("{vendor_id:04x}");
    let d_tag = format!("{device_id:04x}");
    let mut in_vendor = false;
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !line.starts_with('\t') {
            in_vendor = line.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(&v_tag))
                && line.as_bytes().get(4).is_some_and(|b| b.is_ascii_whitespace());
            continue;
        }
        if !in_vendor || line.starts_with("\t\t") {
            continue;
        }
        let rest = &line[1..];
        if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(&d_tag)) {
            let name = rest[4..].trim();
            if let (Some(a), Some(b)) = (name.find('['), name.rfind(']')) {
                if a < b {
                    return Some(name[a + 1..b].trim().to_string());
                }
            }
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

/// Parse `dpkg-query -W -f='${Package}\t${Status}\t${Version}\n'` output.
/// Keeps only actively installed packages (`install ok installed` or `hold ok installed`).
pub fn parse_dpkg_query_lines(raw: &str) -> Vec<InstalledPkg> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split('\t');
        let Some(pkg) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(status) = parts.next().map(str::trim) else {
            continue;
        };
        let version = parts.next().map(str::trim).unwrap_or("").to_string();
        if status.ends_with(" ok installed") {
            let held = status.starts_with("hold ");
            out.push(InstalledPkg { name: pkg.to_string(), version, held });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Parse `apt-cache search` output for `nvidia-driver-*` and `nfua-os-nvidia` branches.
pub fn parse_apt_search_branches(raw: &str) -> Vec<AvailableBranch> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in raw.lines() {
        let Some((pkg_part, summary_part)) = line.split_once(" - ") else {
            continue;
        };
        let pkg = pkg_part.trim();
        let summary = summary_part.trim().to_string();
        if pkg == "nfua-os-nvidia" {
            if seen.insert(pkg.to_string()) {
                out.push(AvailableBranch {
                    package: pkg.to_string(),
                    branch: "nfua-os-nvidia".to_string(),
                    major: 9999,
                    open_kernel: true,
                    summary,
                    in_apt_cache: true,
                });
            }
            continue;
        }
        let Some(rest) = pkg.strip_prefix("nvidia-driver-") else {
            continue;
        };
        // Skip server/headless/binary/libs/tesla variants; keep desktop `<digits>` and `<digits>-open`.
        let (digits, open_kernel) = if let Some(d) = rest.strip_suffix("-open") {
            (d, true)
        } else {
            (rest, false)
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(major) = digits.parse::<u32>() else {
            continue;
        };
        if major < 470 {
            continue;
        }
        if seen.insert(pkg.to_string()) {
            out.push(AvailableBranch {
                package: pkg.to_string(),
                branch: rest.to_string(),
                major,
                open_kernel,
                summary,
                in_apt_cache: true,
            });
        }
    }
    out.sort_by(|a, b| b.major.cmp(&a.major).then_with(|| b.open_kernel.cmp(&a.open_kernel)));
    out
}

fn fallback_boot_tracks(sys_root: &Path) -> BootTracksState {
    let cmdline = fs::read_to_string(sys_root.join("proc/cmdline")).unwrap_or_default();
    let has_nvrs = sys_root.join("sys/module/nvidia_rs").exists();
    let nv_ver = fs::read_to_string(sys_root.join("sys/module/nvidia/version"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let tree_595 = fs::read_to_string(sys_root.join("opt/nfua/nvidia-595/VERSION"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut rust_staged = false;
    let mut rust_srcversion = String::new();
    let mut rust_signer = String::new();
    if let Ok(rd) = fs::read_dir(sys_root.join("lib/modules")) {
        let mut manifests: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path().join("updates/nvrs/manifest"))
            .filter(|p| p.exists())
            .collect();
        manifests.sort();
        if let Some(m) = manifests.into_iter().next() {
            if let Ok(text) = fs::read_to_string(m) {
                rust_staged = true;
                for l in text.lines() {
                    let parts: Vec<&str> = l.split_whitespace().collect();
                    if parts.first() == Some(&"signer") {
                        rust_signer = l.trim_start_matches("signer").trim().to_string();
                    } else if parts.len() >= 4 && parts[0] == "module" && parts[1] == "nvidia_rs.ko" {
                        rust_srcversion = parts[3].to_string();
                    }
                }
            }
        }
    }
    let active_track = if cmdline.split_whitespace().any(|w| w == "nfua_rust_gpu=620") || has_nvrs {
        "rust"
    } else {
        "stock"
    };
    BootTracksState {
        available: sys_root.join("usr/local/sbin/nfua-gpu-boot").exists(),
        active_track: active_track.into(),
        next_boot_track: "stock".into(),
        live_track: if active_track == "rust" {
            "620 Rust (nvidia_rs)".into()
        } else {
            String::new()
        },
        live_driver: if has_nvrs {
            "nvidia_rs".into()
        } else {
            nv_ver.map(|v| format!("nvidia {v}")).unwrap_or_default()
        },
        rust_staged,
        rust_verified: rust_staged,
        rust_srcversion,
        rust_signer,
        track_595_ready: tree_595.is_some(),
        track_595_version: tree_595.unwrap_or_default(),
        secure_boot_enabled: read_efivars_secure_boot(sys_root).unwrap_or(false),
        secure_boot_text: String::new(),
        next_boot: String::new(),
        default_entry: String::new(),
    }
}

/// Detect the primary active branch string from installed packages (`nvidia-driver-*` / `nfua-os-nvidia`).
pub fn detect_installed_branch(pkgs: &[InstalledPkg]) -> Option<String> {
    if pkgs.iter().any(|p| p.name == "nfua-os-nvidia") {
        return Some("nfua-os-nvidia".into());
    }
    for p in pkgs {
        if let Some(rest) = p.name.strip_prefix("nvidia-driver-") {
            return Some(rest.to_string());
        }
    }
    None
}

/// Collect the full [`GpuDriversState`] using `backend`.
pub fn load_state_with(backend: &dyn GpuDriverBackend) -> GpuDriversState {
    let adapters = backend.read_pci_adapters();
    let kernel_release = backend.active_kernel_release();
    let cmdline = backend.cmdline();
    let nvrs_loaded = backend.module_loaded("nvidia_rs")
        || cmdline.split_whitespace().any(|w| w == "nfua_rust_gpu=620")
        || adapters.iter().any(|a| a.driver == "nvidia_rs");
    let nv_loaded = backend.module_loaded("nvidia") || adapters.iter().any(|a| a.driver == "nvidia");

    let (active_driver, active_version) = if nvrs_loaded {
        let ver = backend
            .module_version("nvidia_rs")
            .unwrap_or_else(|| "620 (Rust)".into());
        ("nvidia_rs".into(), ver)
    } else if nv_loaded {
        let ver = backend.module_version("nvidia").unwrap_or_default();
        ("nvidia".into(), ver)
    } else if let Some(drv) = adapters.iter().find(|a| !a.driver.is_empty()).map(|a| a.driver.clone()) {
        (drv, kernel_release.clone())
    } else {
        ("none".into(), String::new())
    };

    let secure_boot = backend.secure_boot_enabled();
    let boot_tracks = backend.query_boot_tracks();
    let installed_pkgs = backend.installed_nvidia_packages();
    let installed_branch = detect_installed_branch(&installed_pkgs);
    let mut all_branches = backend.available_nvidia_branches();

    // Ensure at least the installed branch appears if APT cache was empty offline.
    if let Some(inst) = &installed_branch {
        let pkg = if inst == "nfua-os-nvidia" {
            inst.clone()
        } else {
            format!("nvidia-driver-{inst}")
        };
        if !all_branches.iter().any(|b| b.package == pkg) {
            let open_kernel = inst == "nfua-os-nvidia" || inst.ends_with("-open");
            let major = inst
                .trim_end_matches("-open")
                .parse::<u32>()
                .unwrap_or(0);
            all_branches.push(AvailableBranch {
                package: pkg,
                branch: inst.clone(),
                major,
                open_kernel,
                summary: "Currently installed driver".into(),
                in_apt_cache: false,
            });
        }
    }

    let mut open_branches: Vec<AvailableBranch> = all_branches
        .iter()
        .filter(|b| b.open_kernel)
        .cloned()
        .collect();
    let mut proprietary_branches: Vec<AvailableBranch> = all_branches
        .iter()
        .filter(|b| !b.open_kernel)
        .cloned()
        .collect();

    // If APT cache returned no proprietary branches (e.g. only 620-open in minimal repo), still
    // expose canonical proprietary branches marked `in_apt_cache: false` when a legacy card or
    // explicit section needs visibility — or keep only installable + fallback defaults cleanly.
    if proprietary_branches.is_empty() {
        for b in DEFAULT_PROPRIETARY_BRANCHES {
            if let Ok(major) = b.parse::<u32>() {
                proprietary_branches.push(AvailableBranch {
                    package: format!("nvidia-driver-{b}"),
                    branch: (*b).to_string(),
                    major,
                    open_kernel: false,
                    summary: "Proprietary closed-kernel branch (Pre-1600 GTX & stable)".into(),
                    in_apt_cache: false,
                });
            }
        }
    }

    // Order open branches: `nfua-os-nvidia` first if present, then newest version first.
    open_branches.sort_by(|a, b| {
        (b.package == "nfua-os-nvidia")
            .cmp(&(a.package == "nfua-os-nvidia"))
            .then_with(|| b.major.cmp(&a.major))
    });
    proprietary_branches.sort_by_key(|a| std::cmp::Reverse(a.major));

    let has_turing_plus_nvidia = adapters
        .iter()
        .any(|a| a.vendor == GpuVendor::Nvidia && a.nvidia_arch.is_some_and(|g| g.supports_open_kernel()));
    let has_legacy_nvidia = adapters
        .iter()
        .any(|a| a.vendor == GpuVendor::Nvidia && a.nvidia_arch.is_some_and(|g| g.is_pre1600_legacy()));
    let has_any_nvidia = adapters.iter().any(|a| a.vendor == GpuVendor::Nvidia);
    let history = backend.load_history();

    GpuDriversState {
        adapters,
        kernel_release,
        active_driver,
        active_version,
        secure_boot,
        boot_tracks,
        installed_pkgs,
        installed_branch,
        open_branches,
        proprietary_branches,
        history,
        has_turing_plus_nvidia,
        has_legacy_nvidia,
        has_any_nvidia,
    }
}

/// Load live state using the real system backend.
pub fn load_state() -> GpuDriversState {
    load_state_with(&SystemDriverBackend::default())
}

/// Outcome of a driver switch or boot-track action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchOutcome {
    pub message: String,
    pub needs_reboot: bool,
    pub job: Option<JobResult>,
}

/// Switch to an APT NVIDIA branch (`nvidia-driver-*` or `nfua-os-nvidia`) atomically via
/// `io.github.nfuaos.Install1` `"change"` and record undo metadata.
pub fn switch_apt_branch_with(
    backend: &dyn GpuDriverBackend,
    pkg_ops: &dyn PkgOps,
    state: &GpuDriversState,
    target_package: &str,
    stage: &mut dyn FnMut(Stage),
) -> Result<SwitchOutcome, PkgError> {
    let remove: Vec<String> = state
        .removable_nvidia_packages()
        .into_iter()
        .filter(|p| p != target_package)
        .collect();
    let rm_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
    let note = format!("Graphics driver switch to {target_package}");
    let prev = state
        .installed_branch
        .clone()
        .unwrap_or_else(|| state.active_driver.clone());
    let res = change_packages(pkg_ops, &[target_package], &rm_refs, &note, stage)?;
    let _ = backend.save_history(&DriverSwitchHistory {
        last_set_id: res.set_id.clone(),
        previous_driver: prev,
        target_driver: target_package.to_string(),
        timestamp_unix: unix_now(),
    });
    Ok(SwitchOutcome {
        message: format!("Switched graphics driver to {target_package}. Reboot to apply."),
        needs_reboot: true,
        job: Some(res),
    })
}

/// Switch cleanly to Mesa / open-source drivers by removing installed NVIDIA driver packages
/// without ever touching Mesa or core system packages.
pub fn switch_to_mesa_with(
    backend: &dyn GpuDriverBackend,
    pkg_ops: &dyn PkgOps,
    state: &GpuDriversState,
    stage: &mut dyn FnMut(Stage),
) -> Result<SwitchOutcome, PkgError> {
    let remove = state.removable_nvidia_packages();
    if remove.is_empty() {
        return Ok(SwitchOutcome {
            message: "Mesa / open-source graphics are already active (no NVIDIA packages installed).".into(),
            needs_reboot: false,
            job: None,
        });
    }
    let rm_refs: Vec<&str> = remove.iter().map(String::as_str).collect();
    let prev = state
        .installed_branch
        .clone()
        .unwrap_or_else(|| state.active_driver.clone());
    let res = change_packages(
        pkg_ops,
        &[],
        &rm_refs,
        "Switch to Mesa open-source graphics and clean NVIDIA driver packages",
        stage,
    )?;
    let _ = backend.save_history(&DriverSwitchHistory {
        last_set_id: res.set_id.clone(),
        previous_driver: prev,
        target_driver: "mesa".to_string(),
        timestamp_unix: unix_now(),
    });
    Ok(SwitchOutcome {
        message: "Removed NVIDIA driver packages cleanly. Reboot to use Mesa / open-source graphics.".into(),
        needs_reboot: true,
        job: Some(res),
    })
}

/// Undo the last recorded APT driver switch using `io.github.nfuaos.Install1.Undo`.
pub fn undo_last_apt_switch_with(
    backend: &dyn GpuDriverBackend,
    pkg_ops: &dyn PkgOps,
    state: &GpuDriversState,
    stage: &mut dyn FnMut(Stage),
) -> Result<SwitchOutcome, PkgError> {
    let set_id = state
        .history
        .as_ref()
        .and_then(|h| h.last_set_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PkgError::new("Invalid", "No previous driver switch recorded to undo."))?;
    let res = undo_last_change(pkg_ops, set_id, stage)?;
    let _ = backend.save_history(&DriverSwitchHistory {
        last_set_id: None,
        previous_driver: state
            .history
            .as_ref()
            .map(|h| h.target_driver.clone())
            .unwrap_or_default(),
        target_driver: state
            .history
            .as_ref()
            .map(|h| h.previous_driver.clone())
            .unwrap_or_else(|| "previous".into()),
        timestamp_unix: unix_now(),
    });
    Ok(SwitchOutcome {
        message: "Restored the previous graphics driver. Reboot to apply.".into(),
        needs_reboot: true,
        job: Some(res),
    })
}

/// Arm or clear a one-shot boot track (`"rust" | "595" | "stock"`).
pub fn set_boot_track_with(
    backend: &dyn GpuDriverBackend,
    track: &str,
) -> Result<SwitchOutcome, String> {
    if !matches!(track, "rust" | "595" | "stock") {
        return Err(format!("Unsupported boot track: {track}"));
    }
    let msg = backend.set_boot_track(track)?;
    Ok(SwitchOutcome {
        message: msg,
        needs_reboot: true,
        job: None,
    })
}

/// Human-readable status text for [`Stage`] during driver operations.
pub fn stage_text(stage: Stage) -> String {
    match stage {
        Stage::Authorizing => "Waiting for administrator authorization…".into(),
        Stage::Checking => "Checking driver package dependencies…".into(),
        Stage::Refreshing => "Refreshing package catalog…".into(),
        Stage::Downloading(p) => format!("Downloading driver packages: {}%", p.round() as u32),
        Stage::Installing(p) => format!("Applying graphics driver change: {}%", p.round() as u32),
    }
}

/// Numeric 0..=100 progress fraction for [`Stage`].
pub fn stage_percent(stage: Stage) -> f32 {
    match stage {
        Stage::Authorizing => 5.0,
        Stage::Checking => 12.0,
        Stage::Refreshing => 18.0,
        Stage::Downloading(p) => 20.0 + (p as f32).clamp(0.0, 100.0) * 0.40,
        Stage::Installing(p) => 60.0 + (p as f32).clamp(0.0, 100.0) * 0.40,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
pub fn sample_state_rtx_with_tracks() -> GpuDriversState {
    GpuDriversState {
        adapters: vec![PciAdapter {
            pci_slot: "0000:2b:00.0".into(),
            vendor_id: VENDOR_NVIDIA,
            device_id: 0x2782,
            vendor: GpuVendor::Nvidia,
            model: "GeForce RTX 4070 Ti".into(),
            driver: "nvidia_rs".into(),
            nvidia_arch: Some(NvidiaArch::Ada),
            boot_vga: true,
        }],
        kernel_release: "7.3.8-nfua3".into(),
        active_driver: "nvidia_rs".into(),
        active_version: "043458536790661FC46BA04".into(),
        secure_boot: Some(false),
        boot_tracks: BootTracksState {
            available: true,
            active_track: "rust".into(),
            next_boot_track: "stock".into(),
            live_track: "620 Rust (nvidia_rs)   [kernel 7.3.8-nfua3]".into(),
            live_driver: "nvidia_rs srcversion 04345853 (+ bridge: loaded)".into(),
            rust_staged: true,
            rust_verified: true,
            rust_srcversion: "04345853".into(),
            rust_signer: "nfua-pc Secure Boot Module Signature key".into(),
            track_595_ready: true,
            track_595_version: "595.112.07".into(),
            secure_boot_enabled: false,
            secure_boot_text: "SecureBoot disabled".into(),
            next_boot: "NFUA OS — NVIDIA 620  [default]".into(),
            default_entry: "NFUA OS — NVIDIA 620".into(),
        },
        installed_pkgs: vec![
            InstalledPkg {
                name: "nvidia-driver-620-open".into(),
                version: "620.73.04-0ubuntu0.26.04.1".into(),
                held: true,
            },
            InstalledPkg {
                name: "nvidia-dkms-620-open".into(),
                version: "620.73.04-0ubuntu0.26.04.1".into(),
                held: true,
            },
        ],
        installed_branch: Some("620-open".into()),
        open_branches: vec![
            AvailableBranch {
                package: "nvidia-driver-620-open".into(),
                branch: "620-open".into(),
                major: 620,
                open_kernel: true,
                summary: "NVIDIA driver (open kernel) metapackage".into(),
                in_apt_cache: true,
            },
            AvailableBranch {
                package: "nvidia-driver-595-open".into(),
                branch: "595-open".into(),
                major: 595,
                open_kernel: true,
                summary: "NVIDIA driver (open kernel) metapackage".into(),
                in_apt_cache: true,
            },
        ],
        proprietary_branches: vec![
            AvailableBranch {
                package: "nvidia-driver-580".into(),
                branch: "580".into(),
                major: 580,
                open_kernel: false,
                summary: "NVIDIA proprietary driver metapackage".into(),
                in_apt_cache: true,
            },
            AvailableBranch {
                package: "nvidia-driver-550".into(),
                branch: "550".into(),
                major: 550,
                open_kernel: false,
                summary: "NVIDIA proprietary driver metapackage".into(),
                in_apt_cache: true,
            },
        ],
        history: Some(DriverSwitchHistory {
            last_set_id: Some("set-20261215-01".into()),
            previous_driver: "595-open".into(),
            target_driver: "nvidia-driver-620-open".into(),
            timestamp_unix: 1_797_300_000,
        }),
        has_turing_plus_nvidia: true,
        has_legacy_nvidia: false,
        has_any_nvidia: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeBackend {
        adapters: Vec<PciAdapter>,
        kernel: String,
        cmdline: String,
        modules: Vec<(String, Option<String>)>,
        secure_boot: Option<bool>,
        installed: Vec<InstalledPkg>,
        available: Vec<AvailableBranch>,
        boot_tracks: BootTracksState,
        history: RefCell<Option<DriverSwitchHistory>>,
        boot_calls: RefCell<Vec<String>>,
    }

    impl GpuDriverBackend for FakeBackend {
        fn read_pci_adapters(&self) -> Vec<PciAdapter> {
            self.adapters.clone()
        }
        fn active_kernel_release(&self) -> String {
            self.kernel.clone()
        }
        fn cmdline(&self) -> String {
            self.cmdline.clone()
        }
        fn module_loaded(&self, name: &str) -> bool {
            self.modules.iter().any(|(m, _)| m == name)
        }
        fn module_version(&self, name: &str) -> Option<String> {
            self.modules.iter().find(|(m, _)| m == name).and_then(|(_, v)| v.clone())
        }
        fn secure_boot_enabled(&self) -> Option<bool> {
            self.secure_boot
        }
        fn installed_nvidia_packages(&self) -> Vec<InstalledPkg> {
            self.installed.clone()
        }
        fn available_nvidia_branches(&self) -> Vec<AvailableBranch> {
            self.available.clone()
        }
        fn query_boot_tracks(&self) -> BootTracksState {
            self.boot_tracks.clone()
        }
        fn set_boot_track(&self, track: &str) -> Result<String, String> {
            self.boot_calls.borrow_mut().push(track.to_string());
            Ok(format!("Armed {track}"))
        }
        fn load_history(&self) -> Option<DriverSwitchHistory> {
            self.history.borrow().clone()
        }
        fn save_history(&self, h: &DriverSwitchHistory) -> Result<(), String> {
            *self.history.borrow_mut() = Some(h.clone());
            Ok(())
        }
    }

    struct FakePkg {
        next_set: String,
        calls: RefCell<Vec<String>>,
    }
    impl PkgOps for FakePkg {
        fn install(&self, _: &[&str], _: &str, _: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
            Ok(())
        }
        fn refresh(&self, _: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
            Ok(())
        }
        fn change(
            &self,
            install: &[&str],
            remove: &[&str],
            _accept_remove: &[&str],
            _note: &str,
            p: &mut dyn FnMut(&str, f64),
        ) -> Result<JobResult, PkgError> {
            p("download", 50.0);
            p("install", 95.0);
            self.calls.borrow_mut().push(format!("change +{install:?} -{remove:?}"));
            Ok(JobResult { set_id: Some(self.next_set.clone()) })
        }
        fn undo(
            &self,
            set_id: &str,
            _accept_remove: &[&str],
            _accept_downgrade: &[&str],
            p: &mut dyn FnMut(&str, f64),
        ) -> Result<JobResult, PkgError> {
            p("install", 100.0);
            self.calls.borrow_mut().push(format!("undo {set_id}"));
            Ok(JobResult { set_id: Some(set_id.to_string()) })
        }
    }

    #[test]
    fn pci_id_classifier_covers_legacy_turing_ada_blackwell_amd_intel() {
        // Legacy Pre-1600 (Maxwell / Pascal / Volta): incompatible with -open and nvidia_rs.
        for (id, want, name) in [
            (0x13c2, NvidiaArch::Maxwell, "GTX 970"),
            (0x1c03, NvidiaArch::Pascal, "GTX 1060 6GB"),
            (0x1b06, NvidiaArch::Pascal, "GTX 1080 Ti"),
            (0x1d81, NvidiaArch::Volta, "TITAN V"),
        ] {
            let arch = classify_nvidia_pci(id);
            assert_eq!(arch, want, "{name}");
            assert!(arch.is_pre1600_legacy(), "{name} must be legacy");
            assert!(!arch.supports_open_kernel(), "{name} cannot use open kernel");
        }
        // Turing+ (GTX 16xx / RTX 20 / 30 / 40 / 50): supports Open-Kernel & nvidia_rs.
        for (id, want, name) in [
            (0x1f82, NvidiaArch::Turing, "GTX 1650"),
            (0x2184, NvidiaArch::Turing, "GTX 1660"),
            (0x1f08, NvidiaArch::Turing, "RTX 2060"),
            (0x2206, NvidiaArch::Ampere, "RTX 3080"),
            (0x2782, NvidiaArch::Ada, "RTX 4070 Ti"),
            (0x2b85, NvidiaArch::Blackwell, "RTX 5090"),
        ] {
            let arch = classify_nvidia_pci(id);
            assert_eq!(arch, want, "{name}");
            assert!(arch.supports_open_kernel(), "{name} must support open kernel");
            assert!(!arch.is_pre1600_legacy(), "{name} is not legacy");
        }
        // AMD RX 7900 XTX & Intel Iris Xe / Arc via vendor IDs.
        assert_eq!(GpuVendor::from_id(0x1002), GpuVendor::Amd);
        assert_eq!(GpuVendor::from_id(0x8086), GpuVendor::Intel);
    }

    #[test]
    fn sysfs_discovery_and_dpkg_apt_parsers() {
        let root = std::env::temp_dir().join(format!("nfua-gpudrv-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let nv = root.join("sys/bus/pci/devices/0000:2b:00.0");
        let audio = root.join("sys/bus/pci/devices/0000:2b:00.1");
        let igpu = root.join("sys/bus/pci/devices/0000:00:02.0");
        fs::create_dir_all(&nv).unwrap();
        fs::create_dir_all(&audio).unwrap();
        fs::create_dir_all(&igpu).unwrap();
        fs::write(nv.join("vendor"), "0x10de\n").unwrap();
        fs::write(nv.join("device"), "0x2782\n").unwrap();
        fs::write(nv.join("class"), "0x030000\n").unwrap();
        fs::write(nv.join("boot_vga"), "1\n").unwrap();
        fs::write(audio.join("vendor"), "0x10de\n").unwrap();
        fs::write(audio.join("device"), "0x22bc\n").unwrap();
        fs::write(audio.join("class"), "0x040300\n").unwrap();
        fs::write(igpu.join("vendor"), "0x8086\n").unwrap();
        fs::write(igpu.join("device"), "0x46a6\n").unwrap();
        fs::write(igpu.join("class"), "0x030000\n").unwrap();
        fs::create_dir_all(root.join("usr/share/misc")).unwrap();
        fs::write(
            root.join("usr/share/misc/pci.ids"),
            "10de  NVIDIA Corporation\n\t2782  AD104 [GeForce RTX 4070 Ti]\n8086  Intel Corporation\n\t46a6  Alder Lake-P GT2 [Iris Xe Graphics]\n",
        )
        .unwrap();

        let adapters = discover_pci_adapters(&root);
        assert_eq!(adapters.len(), 2, "audio function excluded");
        assert_eq!(adapters[0].model, "Iris Xe Graphics");
        assert_eq!(adapters[0].vendor, GpuVendor::Intel);
        assert_eq!(adapters[1].model, "GeForce RTX 4070 Ti");
        assert_eq!(adapters[1].nvidia_arch, Some(NvidiaArch::Ada));
        assert!(adapters[1].boot_vga);
        let _ = fs::remove_dir_all(&root);

        let dpkg = "\
nvidia-driver-620-open\thold ok installed\t620.73.04-0ubuntu0.26.04.1
nvidia-dkms-595-open\tdeinstall ok config-files\t595.112.07
nvidia-prime\tinstall ok installed\t0.8.17
";
        let inst = parse_dpkg_query_lines(dpkg);
        assert_eq!(inst.len(), 2);
        assert_eq!(detect_installed_branch(&inst).as_deref(), Some("620-open"));

        let apt = "\
nvidia-driver-620-open - NVIDIA driver (open kernel) metapackage
nvidia-driver-595-open - NVIDIA driver (open kernel) metapackage
nvidia-driver-580 - NVIDIA driver metapackage
nvidia-driver-550-server - server metapackage
nfua-os-nvidia - NFUA OS NVIDIA recommended driver
";
        let branches = parse_apt_search_branches(apt);
        assert_eq!(branches.len(), 4, "server excluded");
        assert_eq!(branches[0].package, "nfua-os-nvidia");
        assert_eq!(branches[1].package, "nvidia-driver-620-open");
        assert!(!branches[3].open_kernel);
    }

    #[test]
    fn legacy_gtx_1080_ti_switch_and_rollback_flow() {
        let backend = FakeBackend {
            adapters: vec![PciAdapter {
                pci_slot: "0000:01:00.0".into(),
                vendor_id: VENDOR_NVIDIA,
                device_id: 0x1b06,
                vendor: GpuVendor::Nvidia,
                model: "GeForce GTX 1080 Ti".into(),
                driver: "nouveau".into(),
                nvidia_arch: Some(NvidiaArch::Pascal),
                boot_vga: true,
            }],
            kernel: "7.3.8-nfua3".into(),
            cmdline: String::new(),
            modules: vec![("nouveau".into(), None)],
            secure_boot: Some(false),
            installed: vec![
                InstalledPkg { name: "nvidia-driver-595-open".into(), version: "595.1".into(), held: false },
                InstalledPkg { name: "nvidia-prime".into(), version: "0.8".into(), held: false },
            ],
            available: parse_apt_search_branches(
                "nvidia-driver-595-open - open\nnvidia-driver-580 - proprietary\n",
            ),
            boot_tracks: BootTracksState::default(),
            history: RefCell::new(None),
            boot_calls: RefCell::new(Vec::new()),
        };

        let st = load_state_with(&backend);
        assert!(st.legacy_nvidia_only());
        assert!(!st.has_turing_plus_nvidia);
        assert_eq!(st.removable_nvidia_packages(), vec!["nvidia-driver-595-open"]);

        let pkg = FakePkg { next_set: "set-nv-580".into(), calls: RefCell::new(Vec::new()) };
        let mut pcts = Vec::new();
        let out = switch_apt_branch_with(&backend, &pkg, &st, "nvidia-driver-580", &mut |s| {
            pcts.push(stage_percent(s));
        })
        .unwrap();
        assert!(out.needs_reboot);
        assert_eq!(backend.history.borrow().as_ref().unwrap().last_set_id.as_deref(), Some("set-nv-580"));
        assert!(pcts.len() >= 2);

        // Reload state with new history and undo.
        let st2 = load_state_with(&backend);
        let undo_out = undo_last_apt_switch_with(&backend, &pkg, &st2, &mut |_| {}).unwrap();
        assert!(undo_out.needs_reboot);
        assert_eq!(backend.history.borrow().as_ref().unwrap().last_set_id, None);
        assert!(pkg.calls.borrow().iter().any(|c| c == "undo set-nv-580"));

        // Mesa switch cleans NVIDIA packages only (never nvidia-prime or mesa).
        let mesa_out = switch_to_mesa_with(&backend, &pkg, &st, &mut |_| {}).unwrap();
        assert!(mesa_out.needs_reboot);
        assert!(pkg.calls.borrow().iter().any(|c| c.contains("change +[] -[\"nvidia-driver-595-open\"]")));
    }

    #[test]
    fn boot_track_switch_rejects_bad_and_delegates_valid() {
        let backend = FakeBackend {
            adapters: Vec::new(),
            kernel: "7.3.8-nfua3".into(),
            cmdline: String::new(),
            modules: Vec::new(),
            secure_boot: Some(false),
            installed: Vec::new(),
            available: Vec::new(),
            boot_tracks: BootTracksState { available: true, ..BootTracksState::default() },
            history: RefCell::new(None),
            boot_calls: RefCell::new(Vec::new()),
        };
        assert!(set_boot_track_with(&backend, "bad").is_err());
        assert!(backend.boot_calls.borrow().is_empty());
        assert!(set_boot_track_with(&backend, "rust").is_ok());
        assert!(set_boot_track_with(&backend, "stock").is_ok());
        assert_eq!(*backend.boot_calls.borrow(), vec!["rust", "stock"]);
    }

    #[test]
    fn resolve_selected_branch_prioritizes_selection_installed_cache_and_fallback() {
        let mut st = sample_state_rtx_with_tracks();
        // Default on Track B selects installed branch (620-open).
        let b_def = resolve_selected_branch(&st.open_branches, None, st.installed_branch.as_deref()).unwrap();
        assert_eq!(b_def.package, "nvidia-driver-620-open");
        // Explicit selection overrides installed branch.
        let b_sel = resolve_selected_branch(&st.open_branches, Some("nvidia-driver-595-open"), st.installed_branch.as_deref()).unwrap();
        assert_eq!(b_sel.package, "nvidia-driver-595-open");

        // Track C: neither 580 nor 550 is installed, both in cache -> newest in cache (580).
        let c_def = resolve_selected_branch(&st.proprietary_branches, None, st.installed_branch.as_deref()).unwrap();
        assert_eq!(c_def.package, "nvidia-driver-580");

        // If 580 is not in cache and 550 is in cache -> defaults to newest available in cache (550).
        st.proprietary_branches[0].in_apt_cache = false;
        let c_cache = resolve_selected_branch(&st.proprietary_branches, None, st.installed_branch.as_deref()).unwrap();
        assert_eq!(c_cache.package, "nvidia-driver-550");

        // If none are in cache -> falls back to newest known (580).
        st.proprietary_branches[1].in_apt_cache = false;
        let c_none = resolve_selected_branch(&st.proprietary_branches, None, st.installed_branch.as_deref()).unwrap();
        assert_eq!(c_none.package, "nvidia-driver-580");
        assert_eq!(branch_combo_label(c_none), "580 (nvidia-driver-580)");
        assert_eq!(branch_status_key(c_none, st.installed_branch.as_deref(), false, false), "Not in APT Cache");
    }
}
