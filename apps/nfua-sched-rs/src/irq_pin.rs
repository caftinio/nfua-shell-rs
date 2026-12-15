//! NIC and audio interrupts on the non-game CCD, each class on its own core.
//!
//! Nobody owns IRQ placement on this system (no irqbalance), so the network card and the HD
//! audio controller land wherever the boot put them, often on a game core. The NIC's hard IRQ
//! drags all its NET_RX softirq work (torrents included) onto that CPU, and every HDA period
//! interrupt preempts the game thread there. The daemon owns their placement instead: every
//! IRQ of a PCI device whose class is network (`0x02....`) or audio (`0x0401..` / `0x0403..`)
//! is restricted to the non-game CCD. The GPU (`0x03....`) keeps its IRQs on the game CCD.
//!
//! Within that CCD each class gets its own single core, never the whole mask: given the whole
//! mask the kernel picks one CPU itself and can stack the NIC's receive work on the core that
//! serves the 8 kHz mouse's USB controller, so a network burst delays mouse completions. The
//! NIC takes the highest core (multi-queue NICs spread over the cores below it), audio the next
//! one, and the cores the USB (xHCI) controller's vectors currently use are avoided. With
//! `--pin-usb-irq` the xHCI vectors are moved too, onto the lowest core of that CCD. After a
//! write the kernel's `effective_affinity_list` is checked; a line the kernel did not follow is
//! counted as unverified.
//!
//! Devices are found by PCI class in sysfs, never by IRQ number (those move between boots); a
//! device's IRQs are its `msi_irqs/` entries, or its legacy `irq` when no other device or
//! handler shares that line. Each moved line is recorded as `(device, irq, original, applied,
//! pending)` in a state file before the write: `applied` is the last mask confirmed written,
//! `pending` the one being written. A restart after a crash at any point takes the line back
//! (it sits on one of the two) instead of mistaking a moved mask for the original. Before every
//! write and every restore the line must still belong to the same device, and a restore also
//! needs one of our masks to still be there. A restore the kernel refuses stays in the state
//! file and is retried; only lines that are gone or that someone else moved are forgotten.
//! Kernel-managed vectors that refuse a new affinity are left alone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::affinity;
use crate::safe_write;

const MAX_STATE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IrqKind {
    Network,
    Audio,
    /// USB xHCI controller (only moved with `--pin-usb-irq`).
    Usb,
    /// Display/3D GPU controller (co-located onto a CCD0 non-prefcore core for L3 locality).
    Gpu,
}

impl IrqKind {
    pub fn as_str(self) -> &'static str {
        match self {
            IrqKind::Network => "network",
            IrqKind::Audio => "audio",
            IrqKind::Usb => "usb",
            IrqKind::Gpu => "gpu",
        }
    }
}

/// One interrupt line of a NIC or audio controller.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IrqLine {
    pub irq: u32,
    /// PCI address (`0000:2a:00.0`).
    pub device: String,
    pub kind: IrqKind,
}

/// The kind of a PCI class code (`0x020000`), `None` for everything else.
pub fn kind_of_class(class: u32) -> Option<IrqKind> {
    match class >> 16 {
        0x02 => Some(IrqKind::Network),
        // Multimedia: 0x01 audio device, 0x03 HD audio controller.
        0x04 if matches!((class >> 8) & 0xff, 0x01 | 0x03) => Some(IrqKind::Audio),
        _ => None,
    }
}

/// USB xHCI controller (`0x0c0330`).
pub fn is_xhci_class(class: u32) -> bool {
    class >> 8 == 0x0c03 && class & 0xff == 0x30
}

/// PCI Display/3D GPU controller (`0x0300xx` VGA / `0x0302xx` 3D controller).
pub fn is_gpu_class(class: u32) -> bool {
    class >> 16 == 0x03 && matches!((class >> 8) & 0xff, 0x00 | 0x02)
}

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// `dddd:bb:dd.f` (domain 4 to 8 hex digits), so a stored address can never walk out of sysfs.
fn valid_pci_addr(addr: &str) -> bool {
    let hex = |s: &str, lo: usize, hi: usize| {
        (lo..=hi).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
    };
    let mut parts = addr.split(':');
    let (Some(dom), Some(bus), Some(devfn), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let Some((dev, func)) = devfn.split_once('.') else {
        return false;
    };
    hex(dom, 4, 8) && hex(bus, 2, 2) && hex(dev, 2, 2) && matches!(func.as_bytes(), [b'0'..=b'7'])
}

fn pci_dir(sys_root: &Path) -> PathBuf {
    sys_root.join("bus/pci/devices")
}

fn device_class(dev: &Path) -> Option<u32> {
    read_trim(&dev.join("class")).and_then(|c| u32::from_str_radix(c.trim_start_matches("0x"), 16).ok())
}

fn device_class_kind(dev: &Path) -> Option<IrqKind> {
    let class = device_class(dev)?;
    kind_of_class(class)
        .or_else(|| is_xhci_class(class).then_some(IrqKind::Usb))
        .or_else(|| is_gpu_class(class).then_some(IrqKind::Gpu))
}

fn msi_vectors(dev: &Path) -> BTreeSet<u32> {
    fs::read_dir(dev.join("msi_irqs"))
        .map(|rd| rd.flatten().filter_map(|m| m.file_name().to_str()?.parse().ok()).collect())
        .unwrap_or_default()
}

/// Legacy (INTx) line of a device without MSI vectors.
fn legacy_irq(dev: &Path) -> Option<u32> {
    if !msi_vectors(dev).is_empty() {
        return None;
    }
    read_trim(&dev.join("irq"))
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&irq| irq > 0)
}

/// How many PCI functions sit on each legacy line.
fn legacy_users(sys_root: &Path) -> HashMap<u32, usize> {
    let mut users = HashMap::new();
    if let Ok(rd) = fs::read_dir(pci_dir(sys_root)) {
        for e in rd.flatten() {
            if let Some(irq) = legacy_irq(&e.path()) {
                *users.entry(irq).or_insert(0) += 1;
            }
        }
    }
    users
}

/// More than one handler registered on the line (`/sys/kernel/irq/<n>/actions`).
fn line_has_several_handlers(sys_root: &Path, irq: u32) -> bool {
    read_trim(&sys_root.join(format!("kernel/irq/{irq}/actions")))
        .is_some_and(|a| a.split(',').filter(|h| !h.trim().is_empty()).count() > 1)
}

/// A legacy line counts only when exactly one PCI function and one handler use it.
fn legacy_line_is_exclusive(sys_root: &Path, irq: u32, users: &HashMap<u32, usize>) -> bool {
    users.get(&irq) == Some(&1) && !line_has_several_handlers(sys_root, irq)
}

/// Whether `irq` is still a line of the NIC / audio device at `addr`.
fn device_owns(sys_root: &Path, addr: &str, irq: u32) -> bool {
    if !valid_pci_addr(addr) {
        return false;
    }
    let dev = pci_dir(sys_root).join(addr);
    if device_class_kind(&dev).is_none() {
        return false;
    }
    if msi_vectors(&dev).contains(&irq) {
        return true;
    }
    legacy_irq(&dev) == Some(irq) && legacy_line_is_exclusive(sys_root, irq, &legacy_users(sys_root))
}

/// NIC and audio IRQ lines under `<sys_root>/bus/pci/devices`, sorted by IRQ. Shared legacy
/// lines are left out: their affinity is not this device's alone.
pub fn find_lines(sys_root: &Path) -> Vec<IrqLine> {
    find_lines_of(sys_root, |k| matches!(k, IrqKind::Network | IrqKind::Audio))
}

/// USB xHCI controller lines (same rules).
pub fn find_usb_lines(sys_root: &Path) -> Vec<IrqLine> {
    find_lines_of(sys_root, |k| k == IrqKind::Usb)
}

fn normalize_sysfs_pci_addr(addr: &str) -> Option<String> {
    let mut parts = addr.split(':');
    let (Some(dom), Some(bus), Some(devfn), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if dom.len() > 4 && dom.starts_with("0000") {
        let trimmed = &dom[dom.len() - 4..];
        let cand = format!("{trimmed}:{bus}:{devfn}");
        if valid_pci_addr(&cand) {
            return Some(cand);
        }
    }
    None
}

/// GPU MSI/MSI-X (or exclusive legacy) lines. When `silicon_link_irqs` provides `(bdf, irq_vecs)`
/// from `nvidia_rs`, verifies each vector against sysfs (`device_owns`); falls back to scanning
/// PCI class `0x0300xx` / `0x0302xx` on stock drivers, AMD, or Intel GPUs.
pub fn find_gpu_lines(
    sys_root: &Path,
    silicon_link_irqs: Option<(&str, &[u32])>,
) -> Vec<IrqLine> {
    if let Some((bdf, vecs)) = silicon_link_irqs {
        if valid_pci_addr(bdf) && !vecs.is_empty() {
            let mut dev = pci_dir(sys_root).join(bdf);
            let mut eff_bdf = bdf.to_string();
            if !dev.exists() {
                if let Some(norm) = normalize_sysfs_pci_addr(bdf) {
                    let norm_dev = pci_dir(sys_root).join(&norm);
                    if norm_dev.exists() {
                        dev = norm_dev;
                        eff_bdf = norm;
                    }
                }
            }
            if device_class_kind(&dev) == Some(IrqKind::Gpu) {
                let mut verified = BTreeSet::new();
                for &irq in vecs {
                    if irq > 0 && device_owns(sys_root, &eff_bdf, irq) {
                        verified.insert(IrqLine {
                            irq,
                            device: eff_bdf.clone(),
                            kind: IrqKind::Gpu,
                        });
                    }
                }
                if !verified.is_empty() {
                    return verified.into_iter().collect();
                }
            }
        }
    }
    find_lines_of(sys_root, |k| k == IrqKind::Gpu)
}

/// Read-only lookup of `/proc/irq/<irq>/smp_affinity_list` as a CPU set.
pub fn read_irq_affinity(proc_root: &Path, irq: u32) -> Option<BTreeSet<u32>> {
    read_trim(&proc_root.join(format!("irq/{irq}/smp_affinity_list")))
        .map(|t| affinity::parse_cpus_bounded(&t))
        .filter(|set| !set.is_empty())
}

/// Read-only lookup of `/proc/irq/<irq>/effective_affinity_list` as a CPU set.
pub fn read_effective_affinity(proc_root: &Path, irq: u32) -> Option<BTreeSet<u32>> {
    read_trim(&proc_root.join(format!("irq/{irq}/effective_affinity_list")))
        .map(|t| affinity::parse_cpus_bounded(&t))
        .filter(|set| !set.is_empty())
}

fn find_lines_of(sys_root: &Path, match_kind: impl Fn(IrqKind) -> bool) -> Vec<IrqLine> {
    let mut out = BTreeSet::new();
    let Ok(rd) = fs::read_dir(pci_dir(sys_root)) else {
        return Vec::new();
    };
    let users = legacy_users(sys_root);
    for e in rd.flatten() {
        let dev = e.path();
        let Some(kind) = device_class_kind(&dev) else {
            continue;
        };
        if !match_kind(kind) {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if !valid_pci_addr(&name) {
            continue;
        }
        let mut irqs = msi_vectors(&dev);
        if irqs.is_empty() {
            if let Some(irq) = legacy_irq(&dev) {
                if legacy_line_is_exclusive(sys_root, irq, &users) {
                    irqs.insert(irq);
                }
            }
        }
        for irq in irqs {
            out.insert(IrqLine { irq, device: name.clone(), kind });
        }
    }
    out.into_iter().collect()
}

/// One single-CPU target per line: the NIC takes the highest core of `cpus` (further NIC
/// vectors spread over the cores below it, skipping the audio core), audio the next one, USB
/// the lowest. Cores in `avoid` (where the USB controller's vectors run) are skipped for NIC and
/// audio while any other core is left.
pub fn plan_targets(lines: &[IrqLine], cpus: &BTreeSet<u32>, avoid: &BTreeSet<u32>) -> Vec<(IrqLine, BTreeSet<u32>)> {
    if cpus.is_empty() {
        return Vec::new();
    }
    let usb_core = *cpus.iter().next().unwrap_or(&0);
    let has_usb = lines.iter().any(|l| l.kind == IrqKind::Usb);
    let mut pool: Vec<u32> = cpus
        .iter()
        .rev()
        .copied()
        .filter(|c| !avoid.contains(c) && !(has_usb && *c == usb_core))
        .collect();
    if pool.is_empty() {
        pool = cpus.iter().rev().copied().collect();
    }
    let audio_core = if pool.len() > 1 { pool[1] } else { pool[0] };
    let net_pool: Vec<u32> = if pool.len() > 1 {
        pool.iter().copied().filter(|c| *c != audio_core).collect()
    } else {
        pool.clone()
    };
    let mut nic_seq = 0usize;
    let mut out = Vec::with_capacity(lines.len());
    for l in lines {
        let core = match l.kind {
            IrqKind::Network => {
                let c = net_pool[nic_seq % net_pool.len()];
                nic_seq += 1;
                c
            }
            IrqKind::Audio => audio_core,
            IrqKind::Usb | IrqKind::Gpu => usb_core,
        };
        out.push((l.clone(), BTreeSet::from([core])));
    }
    out
}

/// Co-locate GPU MSI/MSI-X vectors onto non-prefcore core(s) inside `ccd0` so hard-IRQ handlers
/// share the 32 MiB CCD0 L3 cache with game render threads while leaving at least 4 golden CCD0
/// cores untouched. Returns empty when `ccd0` has fewer than 5 cores (never starves game cores).
pub fn plan_gpu_targets(
    lines: &[IrqLine],
    ccd0: &BTreeSet<u32>,
    prefcore_top: &BTreeSet<u32>,
) -> Vec<(IrqLine, BTreeSet<u32>)> {
    if lines.is_empty() || ccd0.len() < 5 {
        return Vec::new();
    }
    let max_irq_cores = ccd0.len().saturating_sub(4).min(2);
    let mut pool: Vec<u32> = ccd0
        .iter()
        .rev()
        .copied()
        .filter(|c| !prefcore_top.contains(c))
        .take(max_irq_cores)
        .collect();
    if pool.is_empty() {
        pool = ccd0.iter().rev().copied().take(max_irq_cores).collect();
    }
    if pool.is_empty() {
        return Vec::new();
    }
    lines
        .iter()
        .enumerate()
        .map(|(idx, l)| (l.clone(), BTreeSet::from([pool[idx % pool.len()]])))
        .collect()
}

/// Result of one [`IrqPinner::apply`] / [`IrqPinner::restore`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PinStats {
    /// Lines whose affinity was written.
    pub moved: usize,
    /// Lines already where they belong.
    pub kept: usize,
    /// Lines the kernel refused (managed vectors), that vanished, or that are no longer ours.
    pub refused: usize,
    /// Restores the kernel refused: kept in the state file and retried.
    pub failed: usize,
    /// Writes the kernel accepted but whose `effective_affinity_list` is outside the target.
    pub unverified: usize,
}

/// A line this daemon moved.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Owned {
    device: String,
    /// `smp_affinity_list` before the first change.
    original: String,
    /// The last mask confirmed written.
    applied: BTreeSet<u32>,
    /// A mask being written right now (journaled first; cleared once the write is confirmed).
    pending: Option<BTreeSet<u32>>,
}

impl Owned {
    fn holds(&self, cur: &BTreeSet<u32>) -> bool {
        *cur == self.applied || self.pending.as_ref() == Some(cur)
    }
}

/// Owns the affinity of the NIC / audio (and opt-in USB) lines while the daemon runs.
pub struct IrqPinner {
    proc_root: PathBuf,
    sys_root: PathBuf,
    state_path: Option<PathBuf>,
    saved: BTreeMap<u32, Owned>,
    warned: bool,
}

impl IrqPinner {
    pub fn new(
        proc_root: impl Into<PathBuf>,
        sys_root: impl Into<PathBuf>,
        state_path: Option<PathBuf>,
    ) -> Self {
        Self {
            proc_root: proc_root.into(),
            sys_root: sys_root.into(),
            state_path,
            saved: BTreeMap::new(),
            warned: false,
        }
    }

    fn list_path(&self, irq: u32) -> PathBuf {
        self.proc_root.join(format!("irq/{irq}/smp_affinity_list"))
    }

    fn current(&self, irq: u32) -> Option<String> {
        read_trim(&self.list_path(irq))
    }

    /// The CPUs the kernel actually delivers `irq` to (`None` without the file).
    pub fn effective(&self, irq: u32) -> Option<BTreeSet<u32>> {
        read_trim(&self.proc_root.join(format!("irq/{irq}/effective_affinity_list")))
            .map(|t| affinity::parse_cpus_bounded(&t))
            .filter(|set| !set.is_empty())
    }

    /// Write the state file; the first failure is logged.
    fn save(&mut self) -> bool {
        let Some(path) = &self.state_path else {
            return true;
        };
        let mut out = String::new();
        for (irq, o) in &self.saved {
            out.push_str(&format!(
                "{}\t{irq}\t{}\t{}\t{}\n",
                o.device,
                o.original,
                affinity::format_cpulist(&o.applied),
                o.pending.as_ref().map(affinity::format_cpulist).unwrap_or_else(|| "-".into())
            ));
        }
        let res = if out.is_empty() {
            safe_write::remove(path)
        } else {
            safe_write::write_atomic(path, out.as_bytes(), 0o600)
        };
        match res {
            Ok(()) => true,
            Err(e) => {
                if !self.warned {
                    self.warned = true;
                    eprintln!("nfua-sched: warning: irq state write failed: {e} (lines are not moved until it works)");
                }
                false
            }
        }
    }

    /// Take back the lines a previous run moved: each entry still owned by the same device and
    /// still on the mask that run confirmed or was writing is adopted with its recorded
    /// original; the rest are dropped. Returns the number adopted.
    pub fn recover(&mut self) -> usize {
        let Some(path) = self.state_path.clone() else {
            return 0;
        };
        let Ok(text) = safe_write::read_bounded(&path, MAX_STATE_BYTES) else {
            return 0;
        };
        let mut adopted = 0usize;
        for line in text.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            let (device, irq, original, applied, pending) = match parts.as_slice() {
                [d, i, o, a] => (*d, *i, *o, *a, "-"),
                [d, i, o, a, p] => (*d, *i, *o, *a, *p),
                _ => continue,
            };
            let Some(irq) = irq.parse::<u32>().ok().filter(|&i| i > 0) else {
                continue;
            };
            let applied = affinity::parse_cpus_bounded(applied);
            let original_set = affinity::parse_cpus_bounded(original);
            let pending = (pending != "-")
                .then(|| affinity::parse_cpus_bounded(pending))
                .filter(|p| !p.is_empty());
            if applied.is_empty() || original_set.is_empty() || self.saved.contains_key(&irq) {
                continue;
            }
            let Some(cur) = self.current(irq).map(|c| affinity::parse_cpus_bounded(&c)) else {
                continue;
            };
            let mut o = Owned {
                device: device.to_string(),
                original: affinity::format_cpulist(&original_set),
                applied,
                pending,
            };
            if o.holds(&cur) && device_owns(&self.sys_root, device, irq) {
                // Whichever of our masks is there is the confirmed one now.
                o.applied = cur;
                o.pending = None;
                self.saved.insert(irq, o);
                adopted += 1;
            }
        }
        self.save();
        adopted
    }

    /// Restrict every line to `cpus` (all of them on the same mask).
    #[cfg(test)]
    pub fn apply(&mut self, lines: &[IrqLine], cpus: &BTreeSet<u32>) -> PinStats {
        if cpus.is_empty() {
            return PinStats::default();
        }
        let plan: Vec<(IrqLine, BTreeSet<u32>)> = lines.iter().map(|l| (l.clone(), cpus.clone())).collect();
        self.apply_plan(&plan)
    }

    /// Move every line to its own target (re-run after hotplug or new MSI vectors). Lines that
    /// disappeared or changed hands are forgotten, never written back.
    pub fn apply_plan(&mut self, plan: &[(IrqLine, BTreeSet<u32>)]) -> PinStats {
        let mut st = PinStats::default();
        if plan.is_empty() && self.saved.is_empty() {
            return st;
        }
        let live: HashMap<u32, &str> = plan.iter().map(|(l, _)| (l.irq, l.device.as_str())).collect();
        // Owned lines that left the plan: still the device's and on our mask (e.g. USB pinning
        // switched off) go back to their original; gone or moved by someone else are forgotten.
        let stale: Vec<u32> = self
            .saved
            .iter()
            .filter(|(irq, o)| !live.get(irq).is_some_and(|d| *d == o.device))
            .map(|(irq, _)| *irq)
            .collect();
        let mut dirty = !stale.is_empty();
        for irq in stale {
            let Some(o) = self.saved.remove(&irq) else { continue };
            let ours = device_owns(&self.sys_root, &o.device, irq)
                && self.current(irq).is_some_and(|c| o.holds(&affinity::parse_cpus_bounded(&c)));
            if ours && fs::write(self.list_path(irq), format!("{}\n", o.original)).is_err() {
                self.saved.insert(irq, o);
            }
        }
        for (l, want) in plan {
            if want.is_empty() {
                continue;
            }
            let Some(cur_text) = self.current(l.irq) else {
                st.refused += 1;
                continue;
            };
            let cur = affinity::parse_cpus_bounded(&cur_text);
            if cur == *want {
                st.kept += 1;
                if let Some(o) = self.saved.get_mut(&l.irq) {
                    if o.applied != *want || o.pending.is_some() {
                        o.applied = want.clone();
                        o.pending = None;
                        dirty = true;
                    }
                }
                continue;
            }
            // The line must still be this device's right before the write.
            if !device_owns(&self.sys_root, &l.device, l.irq) {
                st.refused += 1;
                dirty |= self.saved.remove(&l.irq).is_some();
                continue;
            }
            // Journal first: the original of the first change is kept, the live mask is the
            // confirmed one, the target is pending until the write succeeds.
            let prev = self.saved.get(&l.irq).cloned();
            let entry = match &prev {
                Some(o) => Owned { applied: cur.clone(), pending: Some(want.clone()), ..o.clone() },
                None => Owned {
                    device: l.device.clone(),
                    original: cur_text,
                    applied: cur.clone(),
                    pending: Some(want.clone()),
                },
            };
            self.saved.insert(l.irq, entry);
            if !self.save() {
                match prev {
                    Some(o) => self.saved.insert(l.irq, o),
                    None => self.saved.remove(&l.irq),
                };
                st.refused += 1;
                continue;
            }
            if fs::write(self.list_path(l.irq), format!("{}\n", affinity::format_cpulist(want))).is_ok() {
                st.moved += 1;
                if let Some(o) = self.saved.get_mut(&l.irq) {
                    o.applied = want.clone();
                    o.pending = None;
                }
                if self.effective(l.irq).is_some_and(|eff| !eff.is_subset(want)) {
                    st.unverified += 1;
                }
            } else {
                match prev {
                    Some(o) => self.saved.insert(l.irq, o),
                    None => self.saved.remove(&l.irq),
                };
                st.refused += 1;
            }
            dirty = true;
        }
        if dirty {
            self.save();
        }
        st
    }

    /// Put every line back to the affinity it had before the first change, if it is still the
    /// same device's line and still on one of our masks. A write the kernel refuses stays owned
    /// (and journaled) for the next attempt.
    pub fn restore(&mut self) -> PinStats {
        let mut st = PinStats::default();
        let mut keep = BTreeMap::new();
        for (irq, o) in std::mem::take(&mut self.saved) {
            let ours = device_owns(&self.sys_root, &o.device, irq)
                && self
                    .current(irq)
                    .is_some_and(|c| o.holds(&affinity::parse_cpus_bounded(&c)));
            if !ours {
                st.refused += 1;
                continue;
            }
            if fs::write(self.list_path(irq), format!("{}\n", o.original)).is_ok() {
                st.moved += 1;
            } else {
                st.failed += 1;
                keep.insert(irq, o);
            }
        }
        self.saved = keep;
        self.save();
        st
    }

    /// Best-effort restore straight from the state file (the panic hook).
    pub fn restore_from_file(proc_root: &Path, sys_root: &Path, state_path: &Path) -> PinStats {
        let mut p = IrqPinner::new(proc_root, sys_root, Some(state_path.to_path_buf()));
        p.recover();
        p.restore()
    }

    /// Lines currently moved by this daemon (including restores still owed).
    pub fn owned(&self) -> usize {
        self.saved.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfs::FakeRoot;

    fn cpus(r: std::ops::RangeInclusive<u32>) -> BTreeSet<u32> {
        r.collect()
    }

    /// A desktop: wired NIC with 2 MSI-X vectors, HD audio on a legacy line, an NVIDIA GPU and
    /// its HDMI audio function, an NVMe drive and a USB controller.
    fn fixture(root: &FakeRoot) {
        let dev = |addr: &str, class: &str| root.write(&format!("sys/bus/pci/devices/{addr}/class"), &format!("{class}\n"));
        dev("0000:2a:00.0", "0x020000");
        root.write("sys/bus/pci/devices/0000:2a:00.0/msi_irqs/75", "msix\n");
        root.write("sys/bus/pci/devices/0000:2a:00.0/msi_irqs/76", "msix\n");
        root.write("sys/bus/pci/devices/0000:2a:00.0/irq", "75\n");
        dev("0000:2d:00.4", "0x040300");
        root.write("sys/bus/pci/devices/0000:2d:00.4/irq", "39\n");
        dev("0000:2b:00.0", "0x030000");
        root.write("sys/bus/pci/devices/0000:2b:00.0/msi_irqs/80", "msi\n");
        dev("0000:2b:00.1", "0x040300");
        root.write("sys/bus/pci/devices/0000:2b:00.1/msi_irqs/81", "msi\n");
        dev("0000:01:00.0", "0x010802");
        root.write("sys/bus/pci/devices/0000:01:00.0/msi_irqs/60", "msix\n");
        dev("0000:2d:00.3", "0x0c0330");
        root.write("sys/bus/pci/devices/0000:2d:00.3/msi_irqs/48", "msi\n");
        // A device without an IRQ (legacy 0) and one with an unreadable class.
        dev("0000:00:18.0", "0x020000");
        root.write("sys/bus/pci/devices/0000:00:18.0/irq", "0\n");
        root.write("sys/bus/pci/devices/0000:00:19.0/irq", "12\n");
        for irq in [75, 76, 39, 80, 81, 60, 48] {
            root.write(&format!("proc/irq/{irq}/smp_affinity_list"), "0-15\n");
        }
    }

    fn pinner(root: &FakeRoot) -> IrqPinner {
        IrqPinner::new(root.proc(), root.sys(), Some(root.path("irq-saved.tsv")))
    }

    #[test]
    fn classes_pick_network_and_audio_only() {
        assert_eq!(kind_of_class(0x020000), Some(IrqKind::Network));
        assert_eq!(kind_of_class(0x028000), Some(IrqKind::Network));
        assert_eq!(kind_of_class(0x040300), Some(IrqKind::Audio));
        assert_eq!(kind_of_class(0x040100), Some(IrqKind::Audio));
        assert_eq!(kind_of_class(0x040000), None, "video capture");
        assert_eq!(kind_of_class(0x030000), None, "GPU stays on the game CCD");
        assert_eq!(kind_of_class(0x0c0330), None, "USB controllers only with --pin-usb-irq");
        assert!(is_xhci_class(0x0c0330));
        assert!(!is_xhci_class(0x0c0320), "EHCI");
        assert_eq!(kind_of_class(0x010802), None);
    }

    #[test]
    fn pci_addresses_are_validated() {
        assert!(valid_pci_addr("0000:2a:00.0"));
        assert!(valid_pci_addr("10000:e1:1f.7"));
        for bad in ["0000:2a:00.8", "../../x:2a:00.0", "0000:2a:00", "0000:2a:00.0/..", "", "0000:2a:0g.1"] {
            assert!(!valid_pci_addr(bad), "{bad}");
        }
    }

    #[test]
    fn lines_come_from_msi_vectors_then_the_legacy_irq() {
        let root = FakeRoot::new("irqpin-find");
        fixture(&root);
        let lines = find_lines(&root.sys());
        let got: Vec<(u32, &str, IrqKind)> = lines.iter().map(|l| (l.irq, l.device.as_str(), l.kind)).collect();
        assert_eq!(
            got,
            vec![
                (39, "0000:2d:00.4", IrqKind::Audio),
                (75, "0000:2a:00.0", IrqKind::Network),
                (76, "0000:2a:00.0", IrqKind::Network),
                (81, "0000:2b:00.1", IrqKind::Audio),
            ]
        );
        assert!(find_lines(&root.path("nowhere")).is_empty());
    }

    #[test]
    fn shared_legacy_lines_are_skipped() {
        let root = FakeRoot::new("irqpin-shared");
        fixture(&root);
        // A SATA controller on the same INTx line as the audio function.
        root.write("sys/bus/pci/devices/0000:05:00.0/class", "0x010601\n");
        root.write("sys/bus/pci/devices/0000:05:00.0/irq", "39\n");
        assert!(!find_lines(&root.sys()).iter().any(|l| l.irq == 39));
        root.remove("sys/bus/pci/devices/0000:05:00.0");
        assert!(find_lines(&root.sys()).iter().any(|l| l.irq == 39));
        // Two handlers registered on the line (a non-PCI device shares it).
        root.write("sys/kernel/irq/39/actions", "snd_hda_intel:card1,i8042\n");
        assert!(!find_lines(&root.sys()).iter().any(|l| l.irq == 39));
        root.write("sys/kernel/irq/39/actions", "snd_hda_intel:card1\n");
        assert!(find_lines(&root.sys()).iter().any(|l| l.irq == 39));
    }

    #[test]
    fn apply_moves_once_keeps_originals_and_restores_them() {
        let root = FakeRoot::new("irqpin-apply");
        fixture(&root);
        root.write("proc/irq/39/smp_affinity_list", "5\n");
        let lines = find_lines(&root.sys());
        let mut p = pinner(&root);
        let st = p.apply(&lines, &cpus(8..=15));
        assert_eq!(st, PinStats { moved: 4, kept: 0, refused: 0, ..PinStats::default() });
        for irq in [39, 75, 76, 81] {
            assert_eq!(root.read(&format!("proc/irq/{irq}/smp_affinity_list")), "8-15\n");
        }
        // GPU, NVMe and USB lines are untouched.
        for irq in [80, 60, 48] {
            assert_eq!(root.read(&format!("proc/irq/{irq}/smp_affinity_list")), "0-15\n");
        }
        // The periodic refresh finds nothing to do and never overwrites the saved originals.
        assert_eq!(p.apply(&lines, &cpus(8..=15)), PinStats { moved: 0, kept: 4, refused: 0, ..PinStats::default() });
        assert_eq!(p.owned(), 4);
        // Something else moved line 75 back: it is moved again, its first original is kept.
        root.write("proc/irq/75/smp_affinity_list", "3\n");
        assert_eq!(p.apply(&lines, &cpus(8..=15)).moved, 1);
        let st = p.restore();
        assert_eq!((st.moved, st.refused), (4, 0));
        assert_eq!(root.read("proc/irq/39/smp_affinity_list"), "5\n");
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "0-15\n");
        assert_eq!(p.owned(), 0);
        assert!(!root.exists("irq-saved.tsv"));
        assert_eq!(p.restore(), PinStats::default(), "restoring twice is a no-op");
    }

    #[test]
    fn state_file_roundtrip_survives_a_crash() {
        let root = FakeRoot::new("irqpin-state");
        fixture(&root);
        root.write("proc/irq/39/smp_affinity_list", "5\n");
        let lines = find_lines(&root.sys());
        let mut p = pinner(&root);
        p.apply(&lines, &cpus(8..=15));
        let state = root.read("irq-saved.tsv");
        assert!(state.contains("0000:2d:00.4\t39\t5\t8-15\t-\n"), "{state}");
        assert!(state.contains("0000:2a:00.0\t75\t0-15\t8-15\t-\n"), "{state}");
        drop(p); // crash: nothing restored

        // The next run takes the lines back with their real originals.
        let mut next = pinner(&root);
        assert_eq!(next.recover(), 4);
        assert_eq!(next.apply(&lines, &cpus(8..=15)), PinStats { moved: 0, kept: 4, refused: 0, ..PinStats::default() });
        next.restore();
        assert_eq!(root.read("proc/irq/39/smp_affinity_list"), "5\n");
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "0-15\n");
        assert!(!root.exists("irq-saved.tsv"));
    }

    #[test]
    fn lines_that_changed_hands_are_never_written_back() {
        let root = FakeRoot::new("irqpin-revalidate");
        fixture(&root);
        let lines = find_lines(&root.sys());
        let mut p = pinner(&root);
        p.apply(&lines, &cpus(8..=15));
        // Vector 76 now belongs to another device (hotplug reused the number), and someone else
        // moved line 81 after us.
        root.remove("sys/bus/pci/devices/0000:2a:00.0/msi_irqs/76");
        root.write("sys/bus/pci/devices/0000:2c:00.0/class", "0x020000\n");
        root.write("sys/bus/pci/devices/0000:2c:00.0/msi_irqs/76", "msix\n");
        root.write("proc/irq/81/smp_affinity_list", "2\n");
        let st = p.restore();
        assert_eq!((st.moved, st.refused), (2, 2));
        assert_eq!(root.read("proc/irq/76/smp_affinity_list"), "8-15\n");
        assert_eq!(root.read("proc/irq/81/smp_affinity_list"), "2\n");

        // Recovery drops entries that fail the same checks.
        root.write(
            "irq-saved.tsv",
            "0000:2a:00.0\t76\t0-15\t8-15\n0000:2b:00.1\t81\t0-15\t8-15\n../../etc\t75\t0-15\t8-15\n0000:2a:00.0\t75\t0-15\t8-15\n",
        );
        root.write("proc/irq/75/smp_affinity_list", "8-15\n");
        let mut next = pinner(&root);
        assert_eq!(next.recover(), 1, "only line 75 is still ours");
        assert_eq!(root.read("irq-saved.tsv"), "0000:2a:00.0\t75\t0-15\t8-15\t-\n");
        assert_eq!(IrqPinner::restore_from_file(&root.proc(), &root.sys(), &root.path("irq-saved.tsv")).moved, 1);
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "0-15\n");
    }

    #[test]
    fn state_write_failure_moves_nothing() {
        let root = FakeRoot::new("irqpin-nostate");
        fixture(&root);
        let lines = find_lines(&root.sys());
        let mut p = IrqPinner::new(root.proc(), root.sys(), Some(root.path("missing/irq-saved.tsv")));
        let st = p.apply(&lines, &cpus(8..=15));
        assert_eq!((st.moved, st.refused), (0, 4));
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "0-15\n");
        assert_eq!(p.owned(), 0);
    }

    #[test]
    fn vanished_or_refusing_lines_are_skipped() {
        let root = FakeRoot::new("irqpin-refuse");
        fixture(&root);
        let mut lines = find_lines(&root.sys());
        // An IRQ without a /proc entry (released between the sysfs read and the write).
        lines.push(IrqLine { irq: 999, device: "0000:2a:00.0".into(), kind: IrqKind::Network });
        let mut p = pinner(&root);
        let st = p.apply(&lines, &cpus(8..=15));
        assert_eq!((st.moved, st.refused), (4, 1));
        // The device lost a vector: its saved original is dropped, nothing is written back.
        lines.retain(|l| l.irq != 76 && l.irq != 999);
        p.apply(&lines, &cpus(8..=15));
        assert_eq!(p.owned(), 3);
        assert_eq!(p.apply(&lines, &BTreeSet::new()), PinStats::default(), "no target, no change");
    }

    #[test]
    fn a_crash_between_journal_and_write_is_recovered_either_way() {
        let root = FakeRoot::new("irqpin-pending");
        fixture(&root);
        // The journal says 75 was confirmed on 8-15 and was being moved to 15.
        root.write("irq-saved.tsv", "0000:2a:00.0\t75\t0-15\t8-15\t15\n0000:2a:00.0\t76\t0-15\t8-15\t14\n");
        root.write("proc/irq/75/smp_affinity_list", "15\n"); // the write landed
        root.write("proc/irq/76/smp_affinity_list", "8-15\n"); // the crash came first
        let mut p = pinner(&root);
        assert_eq!(p.recover(), 2);
        let state = root.read("irq-saved.tsv");
        assert!(state.contains("0000:2a:00.0\t75\t0-15\t15\t-\n"), "{state}");
        assert!(state.contains("0000:2a:00.0\t76\t0-15\t8-15\t-\n"), "{state}");
        assert_eq!(p.restore().moved, 2);
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "0-15\n");
        assert_eq!(root.read("proc/irq/76/smp_affinity_list"), "0-15\n");
    }

    #[test]
    fn refused_restores_stay_owned_journaled_and_are_retried() {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0).unwrap_or(false) {
            return; // root ignores 0444
        }
        let root = FakeRoot::new("irqpin-retry");
        fixture(&root);
        let lines = find_lines(&root.sys());
        let mut p = pinner(&root);
        p.apply(&lines, &cpus(8..=15));
        let ro = |mode| fs::set_permissions(root.path("proc/irq/75/smp_affinity_list"), fs::Permissions::from_mode(mode)).unwrap();
        ro(0o444);
        let st = p.restore();
        assert_eq!((st.moved, st.failed), (3, 1));
        assert_eq!(p.owned(), 1);
        assert_eq!(root.read("irq-saved.tsv"), "0000:2a:00.0\t75\t0-15\t8-15\t-\n");
        ro(0o644);
        let st = p.restore();
        assert_eq!((st.moved, st.failed), (1, 0));
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "0-15\n");
        assert!(!root.exists("irq-saved.tsv"));
    }

    #[test]
    fn each_class_gets_its_own_core_away_from_the_usb_controller() {
        let line = |irq, kind| IrqLine { irq, device: "0000:2a:00.0".into(), kind };
        let lines = vec![
            line(39, IrqKind::Audio),
            line(75, IrqKind::Network),
            line(76, IrqKind::Network),
            line(81, IrqKind::Audio),
        ];
        let core = |plan: &[(IrqLine, BTreeSet<u32>)], irq| plan.iter().find(|(l, _)| l.irq == irq).unwrap().1.clone();
        // xHCI vectors run on 15: NIC and audio stay off it, never sharing a core.
        let plan = plan_targets(&lines, &cpus(8..=15), &BTreeSet::from([15]));
        assert_eq!(core(&plan, 75), BTreeSet::from([14]));
        assert_eq!(core(&plan, 39), BTreeSet::from([13]));
        assert_eq!(core(&plan, 81), BTreeSet::from([13]));
        assert_eq!(core(&plan, 76), BTreeSet::from([12]), "second NIC queue spreads below");
        // Opt-in USB: xHCI on the lowest core, the rest from the top.
        let mut with_usb = lines.clone();
        with_usb.push(line(48, IrqKind::Usb));
        let plan = plan_targets(&with_usb, &cpus(8..=15), &BTreeSet::new());
        assert_eq!(core(&plan, 48), BTreeSet::from([8]));
        assert_eq!(core(&plan, 75), BTreeSet::from([15]));
        assert_eq!(core(&plan, 39), BTreeSet::from([14]));
        // One core left: everything shares it rather than leaving the CCD.
        let plan = plan_targets(&lines, &cpus(9..=9), &BTreeSet::from([9]));
        assert!(plan.iter().all(|(_, c)| *c == BTreeSet::from([9])));
        assert!(plan_targets(&lines, &BTreeSet::new(), &BTreeSet::new()).is_empty());
    }

    #[test]
    fn plans_are_applied_and_effective_affinity_is_checked() {
        let root = FakeRoot::new("irqpin-plan");
        fixture(&root);
        let lines = find_lines(&root.sys());
        let plan = plan_targets(&lines, &cpus(8..=15), &BTreeSet::new());
        // The kernel keeps delivering line 81 to CPU 3 (it ignored the request).
        root.write("proc/irq/81/effective_affinity_list", "3\n");
        root.write("proc/irq/75/effective_affinity_list", "15\n");
        let mut p = pinner(&root);
        let st = p.apply_plan(&plan);
        assert_eq!((st.moved, st.unverified), (4, 1));
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "15\n");
        assert_eq!(root.read("proc/irq/39/smp_affinity_list"), "14\n");
        assert_eq!(root.read("proc/irq/76/smp_affinity_list"), "13\n");
        assert_eq!(p.apply_plan(&plan).kept, 4);
        assert_eq!(p.restore().moved, 4);
        assert_eq!(root.read("proc/irq/75/smp_affinity_list"), "0-15\n");
    }

    #[test]
    fn usb_lines_are_found_only_on_request() {
        let root = FakeRoot::new("irqpin-usb");
        fixture(&root);
        assert!(!find_lines(&root.sys()).iter().any(|l| l.kind == IrqKind::Usb));
        let usb = find_usb_lines(&root.sys());
        assert_eq!(usb.len(), 1);
        assert_eq!((usb[0].irq, usb[0].kind), (48, IrqKind::Usb));
    }

    #[test]
    fn gpu_lines_pin_to_ccd0_non_prefcore_and_restore_cleanly() {
        let root = FakeRoot::new("irqpin-gpu");
        fixture(&root);
        // Add an RTX GPU with single-MSI IRQ 83 and a second MSI-X vector 84.
        root.write("sys/bus/pci/devices/0000:2b:00.0/class", "0x030000\n");
        root.write("sys/bus/pci/devices/0000:2b:00.0/msi_irqs/83", "");
        root.write("proc/irq/83/smp_affinity_list", "0-15\n");
        root.write("proc/irq/83/effective_affinity_list", "7\n");

        // Regular find_lines still ignores GPU class 0x030000.
        assert!(!find_lines(&root.sys()).iter().any(|l| l.kind == IrqKind::Gpu));

        // Silicon Link hint verified against sysfs.
        let hinted = find_gpu_lines(&root.sys(), Some(("0000:2b:00.0", &[83, 999])));
        assert_eq!(hinted.len(), 1);
        assert_eq!((hinted[0].irq, hinted[0].kind), (83, IrqKind::Gpu));

        // Stock fallback discovers all MSI vectors on the GPU (fixture's 80 + our 83).
        let scanned = find_gpu_lines(&root.sys(), None);
        assert_eq!(
            scanned.iter().map(|l| (l.irq, l.kind)).collect::<Vec<_>>(),
            vec![(80, IrqKind::Gpu), (83, IrqKind::Gpu)]
        );

        // Dual-CCD 8-core CCD0 with golden prefcore cores {0,1,2,6}:
        // single-MSI lands on 7; 2-vector MSI-X spreads across non-prefcore cores {7, 5}.
        let ccd0 = cpus(0..=7);
        let pref = BTreeSet::from([0, 1, 2, 6]);
        let gpu_plan = plan_gpu_targets(&hinted, &ccd0, &pref);
        assert_eq!(gpu_plan.len(), 1);
        assert_eq!(gpu_plan[0].1, BTreeSet::from([7]));
        let multi_plan = plan_gpu_targets(&scanned, &ccd0, &pref);
        assert_eq!(multi_plan.len(), 2);
        assert_eq!(multi_plan[0].1, BTreeSet::from([7]));
        assert_eq!(multi_plan[1].1, BTreeSet::from([5]));

        // Tiny 4-core CCD0 skips pinning so >= 4 clean cores remain untouched.
        assert!(plan_gpu_targets(&hinted, &cpus(0..=3), &BTreeSet::new()).is_empty());

        // Apply + journal + clean restore.
        let mut p = pinner(&root);
        let st = p.apply_plan(&gpu_plan);
        assert_eq!((st.moved, st.unverified), (1, 0));
        assert_eq!(root.read("proc/irq/83/smp_affinity_list"), "7\n");
        assert!(root.read("irq-saved.tsv").contains("0000:2b:00.0\t83\t0-15\t7\t-\n"));

        // Crash recovery adopts and restores the GPU IRQ cleanly.
        let mut after_crash = pinner(&root);
        assert_eq!(after_crash.recover(), 1);
        let rst = after_crash.restore();
        assert_eq!((rst.moved, rst.failed), (1, 0));
        assert_eq!(root.read("proc/irq/83/smp_affinity_list"), "0-15\n");
        assert!(!root.exists("irq-saved.tsv"));
    }
}
