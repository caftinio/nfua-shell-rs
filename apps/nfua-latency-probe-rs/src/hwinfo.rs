//! CPU and GPU model names for the proof card, read from `/proc` and `/sys` only (no `lspci`,
//! no GL context): the NVIDIA driver's own `information` file first, else the PCI ids of the
//! first DRM card looked up in the system's `pci.ids`.

use std::path::Path;

/// `model name` of `/proc/cpuinfo` (the first core), whitespace squeezed.
pub fn cpu_model(root: &Path) -> String {
    let text = std::fs::read_to_string(root.join("proc/cpuinfo")).unwrap_or_default();
    cpu_from_cpuinfo(&text)
}

pub fn cpu_from_cpuinfo(text: &str) -> String {
    text.lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            matches!(k.trim(), "model name" | "Model" | "Hardware").then(|| v.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_default()
}

/// Reject generic NVIDIA open-driver placeholder names such as `NVIDIA GPU (0x2782)` or
/// `GPU (0x2782)` so `gpu_model` resolves the marketing name from `pci.ids`.
fn is_generic_gpu_placeholder(v: &str) -> bool {
    let rest = v.strip_prefix("NVIDIA ").unwrap_or(v);
    rest.strip_prefix("GPU (0x")
        .and_then(|s| s.strip_suffix(')'))
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The `Model:` line of the NVIDIA driver's GPU information.
pub fn nvidia_model(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("Model:"))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty() && !is_generic_gpu_placeholder(v))
}

/// Vendor and device name of `vendor:device` in a `pci.ids` text.
pub fn pci_name(ids: &str, vendor: u16, device: u16) -> Option<String> {
    let v = format!("{vendor:04x}");
    let d = format!("{device:04x}");
    let mut vendor_name: Option<&str> = None;
    for line in ids.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            if vendor_name.is_some() {
                break;
            }
            if let Some(rest) = line.strip_prefix(&v) {
                vendor_name = Some(rest.trim());
            }
            continue;
        }
        if vendor_name.is_some() && !line.starts_with("\t\t") {
            if let Some(rest) = line[1..].strip_prefix(&d) {
                let dev = rest.trim();
                // `GA104 [GeForce RTX 3070]`: the marketing name is in the brackets.
                let dev = dev.rfind('[').and_then(|i| dev[i + 1..].strip_suffix(']')).unwrap_or(dev);
                let vend = short_vendor(vendor_name.unwrap_or_default());
                return Some(format!("{vend} {dev}").trim().to_string());
            }
        }
    }
    None
}

fn short_vendor(v: &str) -> &str {
    if v.contains("NVIDIA") {
        "NVIDIA"
    } else if v.contains("Advanced Micro Devices") || v.contains("AMD") {
        "AMD"
    } else if v.contains("Intel") {
        "Intel"
    } else {
        v
    }
}

fn hex(path: &Path) -> Option<u16> {
    let t = std::fs::read_to_string(path).ok()?;
    u16::from_str_radix(t.trim().trim_start_matches("0x"), 16).ok()
}

/// The GPU's model name, or empty.
pub fn gpu_model(root: &Path) -> String {
    if let Ok(rd) = std::fs::read_dir(root.join("proc/driver/nvidia/gpus")) {
        let mut dirs: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        dirs.sort();
        if let Some(m) = dirs.iter().find_map(|d| nvidia_model(&std::fs::read_to_string(d.join("information")).ok()?)) {
            return if m.starts_with("NVIDIA") { m } else { format!("NVIDIA {m}") };
        }
    }
    let ids = ["usr/share/hwdata/pci.ids", "usr/share/misc/pci.ids", "usr/share/pci.ids"]
        .iter()
        .find_map(|p| std::fs::read_to_string(root.join(p)).ok())
        .unwrap_or_default();
    let Ok(rd) = std::fs::read_dir(root.join("sys/class/drm")) else { return String::new() };
    let mut cards: Vec<_> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("card") && !n.contains('-')))
        .collect();
    cards.sort();
    let mut fallback_pci: Option<(u16, u16)> = None;
    for c in cards {
        let (Some(v), Some(d)) = (hex(&c.join("device/vendor")), hex(&c.join("device/device"))) else { continue };
        if let Some(name) = pci_name(&ids, v, d) {
            return name;
        }
        fallback_pci.get_or_insert((v, d));
    }
    fallback_pci.map_or_else(String::new, |(v, d)| format!("PCI {v:04x}:{d:04x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_and_gpu_names_come_from_the_system_files() {
        assert_eq!(cpu_from_cpuinfo("processor\t: 0\nmodel name\t: AMD Ryzen 9 5950X   16-Core Processor\n"), "AMD Ryzen 9 5950X 16-Core Processor");
        assert_eq!(cpu_from_cpuinfo("nothing"), "");
        assert_eq!(nvidia_model("Model: \t\t NVIDIA GeForce RTX 4070 Ti\nIRQ: 1\n").as_deref(), Some("NVIDIA GeForce RTX 4070 Ti"));
        let ids = "# x\n10de  NVIDIA Corporation\n\t2782  AD104 [GeForce RTX 4070 Ti]\n\t\t1043 8850  sub\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t6900  Mars [Radeon HD 8670A/8670M/8750M]\n8086  Intel Corporation\n\t46a6  Alder Lake-P GT2 [Iris Xe Graphics]\n";
        assert_eq!(pci_name(ids, 0x10de, 0x2782).as_deref(), Some("NVIDIA GeForce RTX 4070 Ti"));
        assert_eq!(pci_name(ids, 0x1002, 0x6900).as_deref(), Some("AMD Radeon HD 8670A/8670M/8750M"));
        assert_eq!(pci_name(ids, 0x8086, 0x46a6).as_deref(), Some("Intel Iris Xe Graphics"));
        assert_eq!(pci_name(ids, 0x8086, 0x1111), None);
        // BUG-06: nvidia-driver-595-open placeholder must be rejected so pci.ids wins.
        assert_eq!(nvidia_model("Model: \t\t NVIDIA GPU (0x2782)\nIRQ: 1\n"), None);
        assert_eq!(nvidia_model("Model: GPU (0x2782)\n"), None);
    }

    #[test]
    fn gpu_model_falls_back_from_generic_nvidia_to_pci_ids_and_pci_hex() {
        // BUG-06 + B10: generic NVIDIA placeholder falls back to pci.ids, and missing pci.ids
        // falls back to `PCI vendor:device` so gpu is never empty.
        let root = std::env::temp_dir().join(format!("nfua-hwinfo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nv = root.join("proc/driver/nvidia/gpus/0000:01:00.0");
        let card = root.join("sys/class/drm/card0/device");
        let ids_dir = root.join("usr/share/misc");
        std::fs::create_dir_all(&nv).unwrap();
        std::fs::create_dir_all(&card).unwrap();
        std::fs::create_dir_all(&ids_dir).unwrap();
        std::fs::write(nv.join("information"), "Model: \t\t NVIDIA GPU (0x2782)\n").unwrap();
        std::fs::write(card.join("vendor"), "0x10de\n").unwrap();
        std::fs::write(card.join("device"), "0x2782\n").unwrap();
        std::fs::write(ids_dir.join("pci.ids"), "10de  NVIDIA Corporation\n\t2782  AD104 [GeForce RTX 4070 Ti]\n").unwrap();
        assert_eq!(gpu_model(&root), "NVIDIA GeForce RTX 4070 Ti");
        // Without pci.ids, fall back to PCI hex.
        std::fs::remove_file(ids_dir.join("pci.ids")).unwrap();
        assert_eq!(gpu_model(&root), "PCI 10de:2782");
        let _ = std::fs::remove_dir_all(&root);
    }
}
