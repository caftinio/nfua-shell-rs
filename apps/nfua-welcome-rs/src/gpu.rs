//! Read-only NVIDIA PCI GPU driver check and Device Manager launcher.
//!
//! Mirrors `nfua_welcome/gpu.py`.

use crate::safety;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEVMGR_APP: &str = "nfua-devmgr";
pub const NVIDIA_VENDOR: &str = "0x10de";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PciGpu {
    pub slot: String,
    pub vendor: String,
    pub device: String,
    #[serde(rename = "class")]
    pub class_id: String,
    pub driver: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuStatus {
    pub gpus: Vec<PciGpu>,
    pub nvidia_gpus: Vec<PciGpu>,
    pub inactive_gpus: Vec<PciGpu>,
    pub warning: bool,
    pub drivers: Vec<String>,
    pub secure_boot: Option<bool>,
    pub devmgr_app: bool,
}

pub fn sysroot() -> PathBuf {
    for var in ["NFUA_WELCOME_SYSROOT", "NFUA_SYSROOT"] {
        if let Some(val) = safety::test_env(var) {
            let trimmed = val.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    PathBuf::from("/")
}

fn read_text(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn read_driver(dev_dir: &Path) -> String {
    let drv_link = dev_dir.join("driver");
    if let Ok(target) = fs::read_link(&drv_link) {
        return target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
    }
    if drv_link.exists() {
        if let Ok(real) = fs::canonicalize(&drv_link) {
            return real
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
        }
    }
    String::new()
}

pub fn pci_gpus(root_override: Option<&Path>) -> Vec<PciGpu> {
    let base = root_override
        .map(Path::to_path_buf)
        .unwrap_or_else(sysroot);
    let pci_dir = base.join("sys/bus/pci/devices");
    let Ok(rd) = fs::read_dir(&pci_dir) else {
        return Vec::new();
    };
    let mut slots: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    slots.sort();

    let mut out = Vec::new();
    for slot in slots {
        let dev_dir = pci_dir.join(&slot);
        let vendor = read_text(&dev_dir.join("vendor")).to_ascii_lowercase();
        let cls = read_text(&dev_dir.join("class")).to_ascii_lowercase();
        if vendor.is_empty() || (!cls.starts_with("0x0300") && !cls.starts_with("0x0302")) {
            continue;
        }
        let device = read_text(&dev_dir.join("device")).to_ascii_lowercase();
        let driver = read_driver(&dev_dir);
        out.push(PciGpu {
            slot,
            vendor,
            device,
            class_id: cls,
            driver,
        });
    }
    out
}

pub fn secure_boot_enabled(root_override: Option<&Path>) -> Option<bool> {
    let base = root_override
        .map(Path::to_path_buf)
        .unwrap_or_else(sysroot);
    let efivars = base.join("sys/firmware/efi/efivars");
    let Ok(rd) = fs::read_dir(&efivars) else {
        return None;
    };
    let mut entries: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("SecureBoot-"))
                .unwrap_or(false)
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

pub fn is_active_nvidia_driver(driver: &str) -> bool {
    matches!(driver, "nvidia" | "nvidia_rs")
}

pub fn nvidia_driver_status(root_override: Option<&Path>) -> GpuStatus {
    let gpus = pci_gpus(root_override);
    let nvidia_gpus: Vec<PciGpu> = gpus
        .iter()
        .filter(|g| g.vendor == NVIDIA_VENDOR)
        .cloned()
        .collect();
    let inactive_gpus: Vec<PciGpu> = nvidia_gpus
        .iter()
        .filter(|g| !is_active_nvidia_driver(&g.driver))
        .cloned()
        .collect();
    let mut drivers = Vec::new();
    for g in &inactive_gpus {
        let drv = if g.driver.is_empty() {
            "unbound".to_string()
        } else {
            g.driver.clone()
        };
        if !drivers.contains(&drv) {
            drivers.push(drv);
        }
    }
    GpuStatus {
        warning: !inactive_gpus.is_empty(),
        gpus,
        nvidia_gpus,
        inactive_gpus,
        drivers,
        secure_boot: secure_boot_enabled(root_override),
        devmgr_app: safety::app_command(DEVMGR_APP).is_some(),
    }
}

fn describe_drivers(drivers: &[String]) -> String {
    if drivers.is_empty() {
        return "no active NVIDIA driver".to_string();
    }
    drivers
        .iter()
        .map(|d| {
            if d == "unbound" {
                "no active driver (unbound)"
            } else {
                d.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn banner_message(st: &GpuStatus) -> String {
    let drv_text = describe_drivers(&st.drivers);
    let sb_note = if st.secure_boot == Some(true) {
        " (UEFI Secure Boot is enabled)"
    } else {
        ""
    };
    format!(
        "An NVIDIA GPU was detected using {drv_text} instead of the proprietary NVIDIA driver{sb_note}. \
         This usually happens if UEFI Secure Boot blocked the kernel module (MOK enrollment needed) \
         or if you have a GTX 10-series (Pascal) or older GPU that requires the closed-module / \
         legacy driver branch."
    )
}

pub fn guide_text(st: Option<&GpuStatus>) -> String {
    let mut lines = vec!["NVIDIA GPU driver guidance".to_string(), String::new()];
    if let Some(s) = st {
        if !s.inactive_gpus.is_empty() {
            lines.push("Detected NVIDIA device(s) not using the nvidia driver:".to_string());
            for g in &s.inactive_gpus {
                let drv = if g.driver.is_empty() {
                    "unbound (no driver)"
                } else {
                    g.driver.as_str()
                };
                let dev_id = if g.device.is_empty() { "?" } else { &g.device };
                lines.push(format!(
                    "  - {} (device {}): currently using {}",
                    g.slot, dev_id, drv
                ));
            }
            lines.push(String::new());
        }
        if s.secure_boot == Some(true) {
            lines.push("UEFI Secure Boot status: Enabled".to_string());
            lines.push(String::new());
        }
    }
    lines.extend([
        "1. Turing or newer GPUs (GTX 16-series, RTX 20-series or newer) with Secure Boot:".to_string(),
        "   - If the NVIDIA kernel module was blocked by UEFI Secure Boot, enroll the Machine Owner".to_string(),
        "     Key (MOK) on reboot when prompted by the firmware MOK manager, or inspect the driver".to_string(),
        "     status in Device Manager -> Drivers.".to_string(),
        "   - Alternatively, you can disable Secure Boot in your UEFI firmware settings.".to_string(),
        String::new(),
        "2. GTX 10-series (Pascal) or older GPUs (Maxwell / Kepler):".to_string(),
        "   - The preinstalled open kernel module package (nvidia-driver-595-open) only supports".to_string(),
        "     Turing (GTX 16-series / RTX 20-series) and newer GPUs.".to_string(),
        "   - Open Device Manager -> Drivers (nfua-devmgr --view drivers) or NFUA Store to switch".to_string(),
        "     to a compatible closed-module / legacy driver branch (such as nvidia-driver-535 or".to_string(),
        "     the recommended proprietary driver), then reboot.".to_string(),
        String::new(),
        "3. Next step:".to_string(),
        "   - Click 'Open Device Manager...' to inspect available driver branches safely.".to_string(),
        "   - Driver installation always asks for your explicit confirmation and password.".to_string(),
    ]);
    lines.join("\n")
}

pub fn open_devmgr() -> Value {
    if let Err(e) = safety::require() {
        return json!({ "ok": false, "argv": Value::Null, "error": e.0 });
    }
    let Some(cmd) = safety::app_command(DEVMGR_APP) else {
        return json!({ "ok": false, "argv": Value::Null, "error": "Device Manager is not installed." });
    };
    let argv = vec![
        cmd.to_string_lossy().into_owned(),
        "--view".to_string(),
        "drivers".to_string(),
    ];
    match safety::spawn_detached(&argv) {
        Ok(()) => json!({ "ok": true, "argv": argv }),
        Err(e) => json!({ "ok": false, "argv": argv, "error": e }),
    }
}
