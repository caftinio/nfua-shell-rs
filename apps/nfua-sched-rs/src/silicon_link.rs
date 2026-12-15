//! Userspace consumer for the NFUA Silicon Link v1 shared page (`/proc/driver/nvidia/rs_sched_link`).
//!
//! When the NFUA NVIDIA kernel driver (`nvidia_rs`) is loaded, it exposes a root-only (`0400`)
//! 4 KiB read-only `mmap` + `poll` page with:
//! - Cache Line 0 (`0x000..0x03F`): hot lock-holder metadata + `hot_kaddr` for bounded `<= 250 us`
//!   BPF preemption immunity + `state_seq` counter.
//! - Cache Line 1 (`0x040..0x07F`): GPU PCI BDF, MSI/MSI-X IRQ vectors, live GDDR/GPC clocks,
//!   P-state, and runtime D3 suspend state (replaces NVML `dlopen` / `nvidia-smi` polling).
//! - Cache Lines 2..17 (`0x080..0x47F`): 32 seqlocked active GPU client PID slots (`tsgs_gr`, flags).
//! - Cache Lines 18..49 (`0x480..0xC7F`): 64 seqlocked render/present/fence-wait TID slots.
//!
//! Fail-open guarantee: on stock NVIDIA drivers, AMD/Intel GPUs, VMs, or runtime `rmmod nvidia_rs`
//! (`ENOENT` / `POLLHUP` / `magic == 0`), the consumer stays dormant or detaches cleanly with zero
//! errors, panics, or extra idle wakeups.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::raw::{c_int, c_long, c_void};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, IntoRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{fence, Ordering};
use std::sync::{Arc, Mutex};

pub const RS_SCHED_LINK_PATH: &str = "/proc/driver/nvidia/rs_sched_link";

pub const NV_RS_SCHED_LINK_MAGIC: u32 = 0x4C53_464E; // "NFSL"
pub const NV_RS_SCHED_LINK_ABI_VER: u32 = 1;
pub const NV_RS_SCHED_MAX_PIDS: usize = 32;
pub const NV_RS_SCHED_MAX_TIDS: usize = 64;
pub const NV_RS_SCHED_MAX_IRQS: usize = 4;
pub const NV_RS_SCHED_LINK_PAGE_SIZE: usize = 4096;

#[allow(dead_code)]
pub const NV_RS_FLAG_GSP_ACTIVE: u32 = 1 << 0;
#[allow(dead_code)]
pub const NV_RS_FLAG_RUNTIME_ENGINES: u32 = 1 << 1;
#[allow(dead_code)]
pub const NV_RS_FLAG_PERF_BOOST_ON: u32 = 1 << 2;

pub const NV_RS_PID_FLAG_3D: u16 = 1 << 0;
#[allow(dead_code)]
pub const NV_RS_PID_FLAG_COMPUTE: u16 = 1 << 1;
pub const NV_RS_PID_FLAG_COMPOSITOR: u16 = 1 << 2;
#[allow(dead_code)]
pub const NV_RS_PID_FLAG_GPU_BOOSTED: u16 = 1 << 3;

#[allow(dead_code)]
pub const NV_RS_TID_ROLE_NONE: u8 = 0;
#[allow(dead_code)]
pub const NV_RS_TID_ROLE_RENDER_SUBMIT: u8 = 1;
#[allow(dead_code)]
pub const NV_RS_TID_ROLE_FENCE_WAIT: u8 = 2;
#[allow(dead_code)]
pub const NV_RS_TID_ROLE_PRESENT_SYNC: u8 = 3;
#[allow(dead_code)]
pub const NV_RS_TID_ROLE_UVM_COMPUTE: u8 = 4;

/// Bit 7 of `tid_class_map` value: marks a driver-stamped render/present/fence-wait TID as CCD0 strict VIP.
pub const TID_FLAG_STRICT_VIP: u8 = 0x80;

const O_NONBLOCK: i32 = 0x00800;
const O_NOFOLLOW: i32 = 0x20000;
const O_CLOEXEC: i32 = 0x80000;
const PROT_READ: c_int = 0x1;
const MAP_SHARED: c_int = 0x01;
const POLLERR: i16 = 0x0008;
const POLLHUP: i16 = 0x0010;
const POLLNVAL: i16 = 0x0020;

const SEQLOCK_MAX_RETRIES: usize = 4;

extern "C" {
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: c_long,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> c_int;
    fn close(fd: c_int) -> c_int;
}

/// Cache Line 0 (offset `0x000`, 64 B) — hot lock window + userspace handshake.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct NvRsSchedHot {
    pub magic: u32,
    pub rmapi_lock_tid: u32,
    pub rmapi_lock_ts_ns: u64,
    pub uvm_lock_tid: u32,
    pub abi_version: u32,
    pub uvm_lock_ts_ns: u64,
    pub hot_kaddr: u64,
    pub state_seq: u32,
    pub active_3d_count: u32,
    pub active_tid_count: u32,
    pub flags: u32,
    pub last_event_ns: u64,
}

/// Cache Line 1 (offset `0x040`, 64 B) — GPU IRQ & live clock/P-state telemetry.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct NvRsSchedGpuInfo {
    pub gpu_id: u32,
    pub pci_vendor: u16,
    pub pci_device: u16,
    pub irq_mode: u8,
    pub irq_vec_count: u8,
    pub pstate: u8,
    pub d3_suspended: u8,
    pub irq_vecs: [u32; NV_RS_SCHED_MAX_IRQS],
    pub mem_clk_mhz: u32,
    pub gr_clk_mhz: u32,
    pub max_mem_clk_mhz: u32,
    pub max_gr_clk_mhz: u32,
    pub pci_bdf: [u8; 16],
    pub telemetry_seq: u32,
}

/// Cache Lines 2..17 (`0x080..0x47F`, 32 * 32 B = 1024 B) — active GPU client PIDs.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvRsSchedPidSlot {
    pub seq: u32,
    pub pid: u32,
    pub start_time_ns: u64,
    pub tsgs_gr: u16,
    pub tsgs_ce: u16,
    pub tsgs_oth: u16,
    pub flags: u16,
    pub last_active_ns: u64,
}

/// Cache Lines 18..49 (`0x480..0xC7F`, 64 * 32 B = 2048 B) — stamped render/present TIDs.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvRsSchedTidSlot {
    pub seq: u32,
    pub tid: u32,
    pub tgid: u32,
    pub role: u8,
    pub strict_vip: u8,
    pub gpu_id_lo: u16,
    pub last_active_ns: u64,
    pub start_time_ns: u64,
}

/// Full 4096 B Silicon Link v1 page (ABI v1).
#[repr(C, align(64))]
pub struct NvRsSchedLinkPage {
    pub hot: NvRsSchedHot,
    pub gpu: NvRsSchedGpuInfo,
    pub pids: [NvRsSchedPidSlot; NV_RS_SCHED_MAX_PIDS],
    pub tids: [NvRsSchedTidSlot; NV_RS_SCHED_MAX_TIDS],
    pub reserved: [u8; 896],
}

const _: () = {
    assert!(std::mem::size_of::<NvRsSchedHot>() == 64);
    assert!(std::mem::size_of::<NvRsSchedGpuInfo>() == 64);
    assert!(std::mem::size_of::<NvRsSchedPidSlot>() == 32);
    assert!(std::mem::size_of::<NvRsSchedTidSlot>() == 32);
    assert!(std::mem::size_of::<NvRsSchedLinkPage>() == NV_RS_SCHED_LINK_PAGE_SIZE);
};

/// Live GPU telemetry snapshot read from Cache Line 1 (zero syscalls).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuTelemetrySnapshot {
    pub pci_bdf: String,
    pub irq_vecs: Vec<u32>,
    pub pstate: u8,
    pub d3_suspended: bool,
    pub mem_clk_mhz: u32,
    pub gr_clk_mhz: u32,
    pub max_mem_clk_mhz: u32,
    pub max_gr_clk_mhz: u32,
}

/// Snapshot of active PIDs & render/present TIDs read via per-slot seqlocks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LinkMembership {
    /// PIDs with `tsgs_gr > 0` or `NV_RS_PID_FLAG_3D`.
    pub active_3d_pids: HashSet<u32>,
    /// PIDs with `NV_RS_PID_FLAG_COMPOSITOR`.
    pub compositor_pids: HashSet<u32>,
    /// Stamped strict-VIP TIDs mapped to BPF `tid_class_map` value (`CLASS_* | TID_FLAG_STRICT_VIP`).
    pub strict_vip_tids: HashMap<u32, u8>,
}

/// Result of handling a `poll(2)` wakeup on the Silicon Link FD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkPollAction {
    /// Driver unloaded (`POLLHUP`/`POLLERR` or `magic == 0`): page unmapped, caller must clear
    /// `cfg.rs_hot_kaddr = 0` and purge driver-stamped TIDs.
    Unloaded,
    /// `state_seq` advanced: caller should refresh TIDs, 3D PIDs, and GPU IRQ co-location.
    Updated,
    /// No structural change.
    NoChange,
}

/// Owns the read-only `mmap` of the 4 KiB page. Shared with the GPU clock guard worker via `Arc`
/// so unloading/detaching on the main thread can never race with a concurrent Cache Line 1 read.
pub struct MappedLinkPage {
    ptr: *const NvRsSchedLinkPage,
}

// SAFETY: The mapping is read-only (`PROT_READ`), page-aligned, valid for `4096` bytes for the
// entire lifetime of `MappedLinkPage`, and only accessed through `read_volatile` + memory fences.
unsafe impl Send for MappedLinkPage {}
unsafe impl Sync for MappedLinkPage {}

impl MappedLinkPage {
    fn from_fd(fd: c_int) -> io::Result<Self> {
        let raw = unsafe {
            mmap(
                std::ptr::null_mut(),
                NV_RS_SCHED_LINK_PAGE_SIZE,
                PROT_READ,
                MAP_SHARED,
                fd,
                0,
            )
        };
        if raw.is_null() || raw as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: raw.cast::<NvRsSchedLinkPage>(),
        })
    }

    fn read_magic_and_ver(&self) -> (u32, u32) {
        unsafe {
            let magic = std::ptr::read_volatile(&(*self.ptr).hot.magic);
            let ver = std::ptr::read_volatile(&(*self.ptr).hot.abi_version);
            fence(Ordering::Acquire);
            (magic, ver)
        }
    }

    pub fn is_live(&self) -> bool {
        let (magic, ver) = self.read_magic_and_ver();
        magic == NV_RS_SCHED_LINK_MAGIC && ver == NV_RS_SCHED_LINK_ABI_VER
    }

    pub fn hot_kaddr(&self) -> u64 {
        if !self.is_live() {
            return 0;
        }
        let val = unsafe { std::ptr::read_volatile(&(*self.ptr).hot.hot_kaddr) };
        if !self.is_live() {
            return 0;
        }
        val
    }

    pub fn hot_flags(&self) -> u32 {
        if !self.is_live() {
            return 0;
        }
        let val = unsafe { std::ptr::read_volatile(&(*self.ptr).hot.flags) };
        if !self.is_live() {
            return 0;
        }
        val
    }

    pub fn state_seq(&self) -> u32 {
        unsafe {
            let seq = std::ptr::read_volatile(&(*self.ptr).hot.state_seq);
            fence(Ordering::Acquire);
            seq
        }
    }

    /// Read Cache Line 1 GPU telemetry with zero syscalls. Returns `None` if the page is no longer
    /// live (`magic == 0` / unloading) or if the seqlock remained contended across retries.
    pub fn read_gpu_telemetry(&self) -> Option<GpuTelemetrySnapshot> {
        if !self.is_live() {
            return None;
        }
        let mut info = None;
        unsafe {
            for _ in 0..SEQLOCK_MAX_RETRIES {
                let s1 = std::ptr::read_volatile(&(*self.ptr).gpu.telemetry_seq);
                if (s1 & 1) != 0 {
                    continue;
                }
                fence(Ordering::Acquire);
                let g = std::ptr::read_volatile(&(*self.ptr).gpu);
                fence(Ordering::Acquire);
                let s2 = std::ptr::read_volatile(&(*self.ptr).gpu.telemetry_seq);
                if s1 == s2 {
                    info = Some(g);
                    break;
                }
            }
        }
        let info = info?;
        if !self.is_live() {
            return None;
        }
        let bdf_len = info
            .pci_bdf
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(info.pci_bdf.len());
        let pci_bdf = String::from_utf8_lossy(&info.pci_bdf[..bdf_len])
            .trim()
            .to_string();
        let n_vecs = usize::from(info.irq_vec_count).min(NV_RS_SCHED_MAX_IRQS);
        let irq_vecs: Vec<u32> = info.irq_vecs[..n_vecs]
            .iter()
            .copied()
            .filter(|&v| v > 0)
            .collect();
        Some(GpuTelemetrySnapshot {
            pci_bdf,
            irq_vecs,
            pstate: info.pstate,
            d3_suspended: info.d3_suspended != 0,
            mem_clk_mhz: info.mem_clk_mhz,
            gr_clk_mhz: info.gr_clk_mhz,
            max_mem_clk_mhz: info.max_mem_clk_mhz,
            max_gr_clk_mhz: info.max_gr_clk_mhz,
        })
    }

    fn read_pid_slot(&self, idx: usize) -> Option<NvRsSchedPidSlot> {
        if idx >= NV_RS_SCHED_MAX_PIDS {
            return None;
        }
        unsafe {
            let slot_ptr = &(*self.ptr).pids[idx];
            for _ in 0..SEQLOCK_MAX_RETRIES {
                let s1 = std::ptr::read_volatile(&slot_ptr.seq);
                if s1 & 1 != 0 {
                    continue;
                }
                fence(Ordering::Acquire);
                let val = std::ptr::read_volatile(slot_ptr);
                fence(Ordering::Acquire);
                let s2 = std::ptr::read_volatile(&slot_ptr.seq);
                if s1 == s2 {
                    return (val.pid > 1).then_some(val);
                }
            }
        }
        None
    }

    fn read_tid_slot(&self, idx: usize) -> Option<NvRsSchedTidSlot> {
        if idx >= NV_RS_SCHED_MAX_TIDS {
            return None;
        }
        unsafe {
            let slot_ptr = &(*self.ptr).tids[idx];
            for _ in 0..SEQLOCK_MAX_RETRIES {
                let s1 = std::ptr::read_volatile(&slot_ptr.seq);
                if s1 & 1 != 0 {
                    continue;
                }
                fence(Ordering::Acquire);
                let val = std::ptr::read_volatile(slot_ptr);
                fence(Ordering::Acquire);
                let s2 = std::ptr::read_volatile(&slot_ptr.seq);
                if s1 == s2 {
                    return (val.tid > 1).then_some(val);
                }
            }
        }
        None
    }

    pub fn read_membership(&self, class_game_fg: u8, class_shell_wm: u8) -> Option<LinkMembership> {
        if !self.is_live() {
            return None;
        }
        let mut out = LinkMembership::default();
        for i in 0..NV_RS_SCHED_MAX_PIDS {
            if let Some(slot) = self.read_pid_slot(i) {
                if slot.tsgs_gr > 0 || (slot.flags & NV_RS_PID_FLAG_3D) != 0 {
                    out.active_3d_pids.insert(slot.pid);
                }
                if (slot.flags & NV_RS_PID_FLAG_COMPOSITOR) != 0 {
                    out.compositor_pids.insert(slot.pid);
                }
            }
        }
        for i in 0..NV_RS_SCHED_MAX_TIDS {
            if let Some(slot) = self.read_tid_slot(i) {
                if slot.strict_vip != 1 {
                    continue;
                }
                if out.compositor_pids.contains(&slot.tgid) {
                    out.strict_vip_tids
                        .insert(slot.tid, class_shell_wm | TID_FLAG_STRICT_VIP);
                } else if out.active_3d_pids.contains(&slot.tgid) {
                    out.strict_vip_tids
                        .insert(slot.tid, class_game_fg | TID_FLAG_STRICT_VIP);
                }
            }
        }
        if !self.is_live() {
            return None;
        }
        Some(out)
    }
}

impl Drop for MappedLinkPage {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let _ = munmap(self.ptr as *mut c_void, NV_RS_SCHED_LINK_PAGE_SIZE);
            }
        }
    }
}

/// Thread-safe handle shared with `EsportsGpuClockGuard` for zero-syscall Cache Line 1 reads.
#[derive(Clone, Default)]
pub struct SharedLinkPage {
    inner: Arc<Mutex<Option<Arc<MappedLinkPage>>>>,
}

impl SharedLinkPage {
    pub fn new() -> Self {
        Self::default()
    }

    fn set(&self, page: Option<Arc<MappedLinkPage>>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = page;
    }

    pub fn read_gpu_telemetry(&self) -> Option<GpuTelemetrySnapshot> {
        let page = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(Arc::clone)
        }?;
        page.read_gpu_telemetry()
    }
}

struct LiveLink {
    fd: c_int,
    page: Arc<MappedLinkPage>,
    last_state_seq: u32,
}

impl Drop for LiveLink {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                let _ = close(self.fd);
            }
            self.fd = -1;
        }
    }
}

/// Stateful Silicon Link v1 client owned by the `nfua-sched` main loop.
pub struct SiliconLink {
    path: PathBuf,
    require_root_owner: bool,
    live: Option<LiveLink>,
    shared: SharedLinkPage,
    /// TIDs currently written to BPF `tid_class_map` by Silicon Link (never overwrites manual hints).
    stamped_tids: HashMap<u32, u8>,
}

impl SiliconLink {
    pub fn new() -> Self {
        Self::with_path(Path::new(RS_SCHED_LINK_PATH), true)
    }

    pub fn with_path(path: &Path, require_root_owner: bool) -> Self {
        Self {
            path: path.to_path_buf(),
            require_root_owner,
            live: None,
            shared: SharedLinkPage::new(),
            stamped_tids: HashMap::new(),
        }
    }

    pub fn shared_handle(&self) -> SharedLinkPage {
        self.shared.clone()
    }

    pub fn is_live(&self) -> bool {
        self.live.as_ref().is_some_and(|l| l.page.is_live())
    }

    pub fn status(&self) -> &'static str {
        if self.is_live() {
            "live"
        } else {
            "absent"
        }
    }

    pub fn poll_fd(&self) -> Option<c_int> {
        self.live.as_ref().map(|l| l.fd)
    }

    pub fn hot_kaddr(&self) -> u64 {
        self.live.as_ref().map_or(0, |l| l.page.hot_kaddr())
    }

    pub fn hot_flags(&self) -> u32 {
        self.live.as_ref().map_or(0, |l| l.page.hot_flags())
    }

    pub fn gpu_telemetry(&self) -> Option<GpuTelemetrySnapshot> {
        self.live.as_ref()?.page.read_gpu_telemetry()
    }

    /// Probe `/proc/driver/nvidia/rs_sched_link` when currently dormant. Returns `true` if the link
    /// transitioned from `Absent` to `Live`. Silent no-op on `ENOENT` or invalid/untrusted files.
    pub fn try_open(&mut self) -> bool {
        if self.live.is_some() {
            if self.is_live() {
                return false;
            }
            self.detach();
        }
        let file = match open_verified_link_file(&self.path, self.require_root_owner) {
            Ok(f) => f,
            Err(_) => return false,
        };
        let page = match MappedLinkPage::from_fd(file.as_raw_fd()) {
            Ok(p) => Arc::new(p),
            Err(_) => return false,
        };
        if !page.is_live() {
            return false;
        }
        let last_state_seq = page.state_seq();
        let fd = file.into_raw_fd();
        self.shared.set(Some(Arc::clone(&page)));
        self.live = Some(LiveLink {
            fd,
            page,
            last_state_seq,
        });
        true
    }

    /// Detach the `mmap` and close the FD cleanly (on driver unload or daemon shutdown).
    pub fn detach(&mut self) {
        self.shared.set(None);
        self.live = None;
    }

    /// Process a `poll(2)` revents mask on the Silicon Link FD (or a periodic liveness check).
    pub fn handle_poll_event(&mut self, revents: i16) -> LinkPollAction {
        let Some(ref mut live) = self.live else {
            return LinkPollAction::NoChange;
        };
        if (revents & (POLLHUP | POLLERR | POLLNVAL)) != 0 || !live.page.is_live() {
            self.detach();
            return LinkPollAction::Unloaded;
        }
        let seq = live.page.state_seq();
        if seq != live.last_state_seq {
            live.last_state_seq = seq;
            return LinkPollAction::Updated;
        }
        LinkPollAction::NoChange
    }

    /// Snapshot current active 3D PIDs & strict-VIP TIDs from the live page.
    pub fn snapshot_membership(
        &self,
        class_game_fg: u8,
        class_shell_wm: u8,
    ) -> Option<LinkMembership> {
        self.live
            .as_ref()?
            .page
            .read_membership(class_game_fg, class_shell_wm)
    }

    /// Compute `(to_insert_or_update, to_delete)` diff for BPF `tid_class_map` without ever
    /// overwriting explicit admin `manual_tids`. Updates internal tracking immediately for the
    /// entries returned; caller applies them to `tid_class_map`.
    pub fn diff_stamped_tids(
        &mut self,
        desired: &HashMap<u32, u8>,
        manual_tids: &HashSet<u32>,
    ) -> (Vec<(u32, u8)>, Vec<u32>) {
        let mut to_delete = Vec::new();
        let mut to_upsert = Vec::new();

        for &old_tid in self.stamped_tids.keys() {
            if !desired.contains_key(&old_tid) || manual_tids.contains(&old_tid) {
                to_delete.push(old_tid);
            }
        }
        for &tid in &to_delete {
            self.stamped_tids.remove(&tid);
        }

        for (&tid, &val) in desired {
            if manual_tids.contains(&tid) {
                continue;
            }
            if self.stamped_tids.get(&tid).copied() != Some(val) {
                self.stamped_tids.insert(tid, val);
                to_upsert.push((tid, val));
            }
        }

        // Never ask BPF to delete an admin-owned manual TID.
        to_delete.retain(|tid| !manual_tids.contains(tid));
        (to_upsert, to_delete)
    }

    /// Drain all currently stamped TIDs (used on driver unload / `POLLHUP`) so caller removes them
    /// from `tid_class_map`.
    pub fn clear_stamped_tids(&mut self, manual_tids: &HashSet<u32>) -> Vec<u32> {
        let removed: Vec<u32> = self
            .stamped_tids
            .drain()
            .map(|(tid, _)| tid)
            .filter(|tid| !manual_tids.contains(tid))
            .collect();
        removed
    }
}

impl Drop for SiliconLink {
    fn drop(&mut self) {
        self.detach();
    }
}

fn open_verified_link_file(path: &Path, require_root_owner: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > 0 && meta.len() < NV_RS_SCHED_LINK_PAGE_SIZE as u64 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated link page",
        ));
    }
    if require_root_owner && meta.uid() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "link file not owned by root",
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfs::FakeRoot;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    fn zeroed_page() -> Box<NvRsSchedLinkPage> {
        // SAFETY: NvRsSchedLinkPage is a plain-old-data C ABI struct; all-zero is valid.
        unsafe { Box::new(std::mem::zeroed()) }
    }

    fn write_page(root: &FakeRoot, rel: &str, page: &NvRsSchedLinkPage) -> PathBuf {
        root.write(rel, "");
        let path = root.path(rel);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (page as *const NvRsSchedLinkPage).cast::<u8>(),
                NV_RS_SCHED_LINK_PAGE_SIZE,
            )
        };
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        path
    }

    #[test]
    fn abi_layout_is_exact_4096_bytes_and_matches_blueprint_offsets() {
        assert_eq!(std::mem::size_of::<NvRsSchedHot>(), 64);
        assert_eq!(std::mem::size_of::<NvRsSchedGpuInfo>(), 64);
        assert_eq!(std::mem::size_of::<NvRsSchedPidSlot>(), 32);
        assert_eq!(std::mem::size_of::<NvRsSchedTidSlot>(), 32);
        assert_eq!(std::mem::size_of::<NvRsSchedLinkPage>(), 4096);

        assert_eq!(std::mem::offset_of!(NvRsSchedHot, magic), 0x00);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, rmapi_lock_tid), 0x04);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, rmapi_lock_ts_ns), 0x08);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, uvm_lock_tid), 0x10);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, abi_version), 0x14);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, uvm_lock_ts_ns), 0x18);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, hot_kaddr), 0x20);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, state_seq), 0x28);
        assert_eq!(std::mem::offset_of!(NvRsSchedHot, last_event_ns), 0x38);

        assert_eq!(std::mem::offset_of!(NvRsSchedGpuInfo, irq_vecs), 0x0C);
        assert_eq!(std::mem::offset_of!(NvRsSchedGpuInfo, mem_clk_mhz), 0x1C);
        assert_eq!(std::mem::offset_of!(NvRsSchedGpuInfo, pci_bdf), 0x2C);
        assert_eq!(std::mem::offset_of!(NvRsSchedGpuInfo, telemetry_seq), 0x3C);

        assert_eq!(std::mem::offset_of!(NvRsSchedLinkPage, hot), 0x000);
        assert_eq!(std::mem::offset_of!(NvRsSchedLinkPage, gpu), 0x040);
        assert_eq!(std::mem::offset_of!(NvRsSchedLinkPage, pids), 0x080);
        assert_eq!(std::mem::offset_of!(NvRsSchedLinkPage, tids), 0x480);
        assert_eq!(std::mem::offset_of!(NvRsSchedLinkPage, reserved), 0xC80);
    }

    #[test]
    fn absent_file_falls_back_silently_with_zero_kaddr() {
        let root = FakeRoot::new("slink-absent");
        let mut link = SiliconLink::with_path(&root.path("proc/driver/nvidia/rs_sched_link"), false);
        assert!(!link.try_open());
        assert!(!link.is_live());
        assert_eq!(link.status(), "absent");
        assert_eq!(link.hot_kaddr(), 0);
        assert!(link.poll_fd().is_none());
        assert!(link.gpu_telemetry().is_none());
        assert!(link.shared_handle().read_gpu_telemetry().is_none());
    }

    #[test]
    fn symlink_and_non_root_owner_are_rejected() {
        let root = FakeRoot::new("slink-sec");
        let mut page = zeroed_page();
        page.hot.magic = NV_RS_SCHED_LINK_MAGIC;
        page.hot.abi_version = NV_RS_SCHED_LINK_ABI_VER;
        page.hot.hot_kaddr = 0xffff_8880_0000_1000;
        let real_path = write_page(&root, "real_page", &page);
        root.write("proc/driver/nvidia/.keep", "");
        let link_path = root.path("proc/driver/nvidia/rs_sched_link");
        symlink(&real_path, &link_path).unwrap();

        let mut link = SiliconLink::with_path(&link_path, false);
        assert!(!link.try_open(), "symlinks must be rejected via O_NOFOLLOW");
        assert_eq!(link.hot_kaddr(), 0);

        // If tests run unprivileged (euid != 0), require_root_owner=true must reject user-owned file.
        let mut root_only = SiliconLink::with_path(&real_path, true);
        if unsafe { crate::geteuid() } != 0 {
            assert!(!root_only.try_open(), "non-root file must be rejected");
        }
    }

    #[test]
    fn live_mmap_reads_telemetry_membership_and_recovers_on_epollhup_or_magic_zero() {
        let root = FakeRoot::new("slink-live");
        let rel = "proc/driver/nvidia/rs_sched_link";

        let mut page = zeroed_page();
        page.hot.magic = NV_RS_SCHED_LINK_MAGIC;
        page.hot.abi_version = NV_RS_SCHED_LINK_ABI_VER;
        page.hot.hot_kaddr = 0xffff_8881_2345_0000;
        page.hot.state_seq = 7;
        page.gpu.irq_mode = 2;
        page.gpu.irq_vec_count = 1;
        page.gpu.irq_vecs[0] = 83;
        page.gpu.pstate = 0;
        page.gpu.d3_suspended = 0;
        page.gpu.mem_clk_mhz = 10501;
        page.gpu.gr_clk_mhz = 2600;
        page.gpu.max_mem_clk_mhz = 10501;
        page.gpu.max_gr_clk_mhz = 2820;
        let bdf = b"0000:2b:00.0\0";
        page.gpu.pci_bdf[..bdf.len()].copy_from_slice(bdf);

        // Slot 0: 3D game PID 4242, Slot 1: compositor PID 900.
        page.pids[0] = NvRsSchedPidSlot {
            seq: 2,
            pid: 4242,
            start_time_ns: 100,
            tsgs_gr: 2,
            tsgs_ce: 1,
            tsgs_oth: 0,
            flags: NV_RS_PID_FLAG_3D,
            last_active_ns: 500,
        };
        page.pids[1] = NvRsSchedPidSlot {
            seq: 2,
            pid: 900,
            start_time_ns: 50,
            tsgs_gr: 0,
            tsgs_ce: 0,
            tsgs_oth: 1,
            flags: NV_RS_PID_FLAG_COMPOSITOR,
            last_active_ns: 500,
        };
        // TIDs: 4245 render submit (strict_vip), 4246 noise worker (strict_vip=0), 905 compositor present.
        page.tids[0] = NvRsSchedTidSlot {
            seq: 4,
            tid: 4245,
            tgid: 4242,
            role: NV_RS_TID_ROLE_RENDER_SUBMIT,
            strict_vip: 1,
            gpu_id_lo: 0,
            last_active_ns: 600,
            start_time_ns: 101,
        };
        page.tids[1] = NvRsSchedTidSlot {
            seq: 4,
            tid: 4246,
            tgid: 4242,
            role: NV_RS_TID_ROLE_UVM_COMPUTE,
            strict_vip: 0,
            gpu_id_lo: 0,
            last_active_ns: 600,
            start_time_ns: 102,
        };
        page.tids[2] = NvRsSchedTidSlot {
            seq: 2,
            tid: 905,
            tgid: 900,
            role: NV_RS_TID_ROLE_PRESENT_SYNC,
            strict_vip: 1,
            gpu_id_lo: 0,
            last_active_ns: 600,
            start_time_ns: 51,
        };
        let path = write_page(&root, rel, &page);

        let mut link = SiliconLink::with_path(&path, false);
        assert!(link.try_open());
        assert!(link.is_live());
        assert_eq!(link.status(), "live");
        assert_eq!(link.hot_kaddr(), 0xffff_8881_2345_0000);

        let tel = link.shared_handle().read_gpu_telemetry().unwrap();
        assert_eq!(tel.pci_bdf, "0000:2b:00.0");
        assert_eq!(tel.irq_vecs, vec![83]);
        assert_eq!(tel.mem_clk_mhz, 10501);
        assert_eq!(tel.pstate, 0);
        assert!(!tel.d3_suspended);

        let mem = link.snapshot_membership(3, 2).unwrap();
        assert!(mem.active_3d_pids.contains(&4242));
        assert!(mem.compositor_pids.contains(&900));
        assert_eq!(mem.strict_vip_tids.get(&4245), Some(&(3 | TID_FLAG_STRICT_VIP)));
        assert_eq!(mem.strict_vip_tids.get(&905), Some(&(2 | TID_FLAG_STRICT_VIP)));
        assert!(!mem.strict_vip_tids.contains_key(&4246));

        // Manual TID overrides are never touched.
        let manual = HashSet::from([905u32]);
        let (upsert, del) = link.diff_stamped_tids(&mem.strict_vip_tids, &manual);
        assert_eq!(upsert, vec![(4245, 3 | TID_FLAG_STRICT_VIP)]);
        assert!(del.is_empty());

        // Simulate driver state_seq update in place on the shared file.
        page.hot.state_seq = 8;
        write_page(&root, rel, &page);
        assert_eq!(link.handle_poll_event(0x0001), LinkPollAction::Updated);
        assert_eq!(link.handle_poll_event(0x0001), LinkPollAction::NoChange);

        // Simulate driver unload via magic = 0 (zero-UAF safe detach).
        page.hot.magic = 0;
        write_page(&root, rel, &page);
        assert!(!link.is_live());
        assert!(link.shared_handle().read_gpu_telemetry().is_none());
        assert_eq!(link.handle_poll_event(0x0001), LinkPollAction::Unloaded);
        assert_eq!(link.hot_kaddr(), 0);
        assert!(link.poll_fd().is_none());
        let cleared = link.clear_stamped_tids(&manual);
        assert_eq!(cleared, vec![4245]);

        // Re-open after driver reload, then test explicit POLLHUP unload path.
        page.hot.magic = NV_RS_SCHED_LINK_MAGIC;
        page.hot.state_seq = 1;
        write_page(&root, rel, &page);
        assert!(link.try_open());
        assert_eq!(link.handle_poll_event(POLLHUP), LinkPollAction::Unloaded);
        assert_eq!(link.status(), "absent");
        assert_eq!(link.hot_kaddr(), 0);
    }

    #[test]
    fn rejects_truncated_page_and_contended_telemetry_seqlock() {
        let root = FakeRoot::new("slink-edge");
        let trunc_rel = "proc/driver/nvidia/trunc";
        root.write(trunc_rel, "short");
        let mut trunc = SiliconLink::with_path(&root.path(trunc_rel), false);
        assert!(!trunc.try_open(), "truncated page must not be mmapped");

        let rel = "proc/driver/nvidia/rs_sched_link";
        let mut page = zeroed_page();
        page.hot.magic = NV_RS_SCHED_LINK_MAGIC;
        page.hot.abi_version = NV_RS_SCHED_LINK_ABI_VER;
        page.hot.flags = NV_RS_FLAG_GSP_ACTIVE | NV_RS_FLAG_PERF_BOOST_ON;
        page.gpu.telemetry_seq = 3; // Odd = writer in flight
        page.gpu.gr_clk_mhz = 2600;
        let path = write_page(&root, rel, &page);

        let mut link = SiliconLink::with_path(&path, false);
        assert!(link.try_open());
        assert_eq!(link.hot_flags(), NV_RS_FLAG_GSP_ACTIVE | NV_RS_FLAG_PERF_BOOST_ON);
        assert!(
            link.gpu_telemetry().is_none(),
            "odd seqlock seq must return None instead of torn telemetry"
        );
        page.gpu.telemetry_seq = 4;
        write_page(&root, rel, &page);
        assert_eq!(link.gpu_telemetry().unwrap().gr_clk_mhz, 2600);
    }
}
