//! 1:1 native Rust USB Image Writer (`nfua-usbwriter` / `nfua-diskmgmt --write-image`).
//!
//! Mirrors Python `imagewriter.py` + `writerwin.py` 1:1:
//! - Image inspection (`.iso`, `.img`, `.raw`, `.bin`, and compressed `.xz`, `.gz`, `.bz2`, `.zst`)
//!   detecting hybrid ISOs, raw disk images, plain ISOs (no USB boot record), ISO 9660 volume
//!   labels, MBR/GPT partition tables, and UEFI System Partitions.
//! - Target USB/removable disk filter strictly refusing internal disks, optical drives,
//!   Tier A running-system disks/volumes, write-protected drives, and protected/backup drives.
//! - Pure-Rust streaming SHA-256 (FIPS 180-4) for on-demand image hashing and post-write
//!   read-back verification.
//! - Safe UDisks2 D-Bus write path (`Filesystem.Unmount` -> `Block.OpenForRestore` -> 4 MiB
//!   chunked write with 64 MiB `fdatasync` -> `fsync` + `POSIX_FADV_DONTNEED` ->
//!   `Block.OpenForBackup` read-back SHA-256 verify -> optional `Drive.PowerOff` eject).
//! - Fail-closed automation/harness gate (`actions::mutation_gate`) blocking real writes unless
//!   a verified stand-in bus (`NFUA_DISKMGMT_UDISKS_BUS`) is configured.
//! - Zero-flicker 200% HiDPI Dark & Light X11 window (`ShmSurface`, `TextEngine`,
//!   `WindowGeomStore`, `CursorManager`, `ClipboardManager`, `XdndTarget`, `dialogs`).

use std::env;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::cli;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::modern_ui::draw_card;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::shm_surface::{
    detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_SPACE, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::FontSmoothing;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xdnd::{XdndEvent, XdndTarget};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, InputFocus, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::actions::{
    base_udisks_opts, friendly_udisks_error, log_change, mutation_gate, open_udisks_connection,
    udisks_block_object, udisks_drive_object, udisks_open_fd, UDISKS_BUS,
};
use crate::icons::draw_warning_triangle;
use crate::modals::{
    create_modal_window, destroy_modal, draw_button, draw_modal_section_header,
    keysym_to_ascii_char, show_message_modal, wait_x11_event_timeout, wrap_lines, MODAL_IDLE_MS,
};
use crate::model::{format_gb, Disk, ItemRef, Layout, Source, GIB, MIB};
use crate::palette::{load_palette, Palette};
use crate::ui::{
    elide_dots, fill_rounded_rect, px, stroke_rounded_rect, Rect,
};

pub const WRITER_APP: &str = "nfua-usbwriter";
pub const WRITER_TITLE: &str = "USB Image Writer";

pub const CHUNK: usize = 4 * 1024 * 1024;
pub const SYNC_EVERY: u64 = 64 * MIB;
pub const TYPED_ABOVE: u64 = 64 * GIB;

pub const FILES_WHY: &str =
    "Writing an ISO's files to a new FAT32 drive (for ISOs without a USB boot record) is not in this version.";

pub const NOT_USABLE: &str =
    "The drive is not usable until an image is written to it again or it is formatted (Disk Management > Format).";

const SOFT_DANGER: &[&str] = &[
    "a bootable",
    "an EFI System Partition",
    "holds an installed system",
    "holds an installed OS",
];

const XK_BACKSPACE: u32 = 0xff08;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_KP_ENTER: u32 = 0xff8d;

pub fn writer_socket_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_USBWRITER_SERVER") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    ipc::socket_path(WRITER_APP, false)
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependencies)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) << 3);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().expect("64-byte chunk");
            self.compress(block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut s = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for b in digest {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0f) as usize] as char);
        }
        s
    }
}

#[allow(dead_code)]
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

pub fn sha256_file(path: &Path, cancel: Option<&AtomicBool>) -> Result<Option<String>, String> {
    let mut f = File::open(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
            return Ok(None);
        }
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(Some(h.finalize_hex()))
}

// ---------------------------------------------------------------------------
// Image Inspection & Decompression Stream (1:1 with `imagewriter.py`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Hybrid,
    Raw,
    Iso,
    Unknown,
}

impl ImageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hybrid => "hybrid",
            Self::Raw => "raw",
            Self::Iso => "iso",
            Self::Unknown => "unknown",
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Hybrid => "Hybrid ISO (bootable from USB)",
            Self::Raw => "Disk image (exact copy)",
            Self::Iso => "ISO without a USB boot record",
            Self::Unknown => "Unknown image (no partition table found)",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageInfo {
    pub path: String,
    pub name: String,
    pub file_size: u64,
    pub size: Option<u64>,
    pub size_exact: bool,
    pub compression: String,
    pub kind: ImageKind,
    pub label: String,
    pub partition_table: String,
    pub efi: bool,
    pub bios_boot: bool,
}

impl ImageInfo {
    pub fn summary_line(&self) -> String {
        let mut bits = vec![
            self.kind.text().to_string(),
            self.size
                .map(format_gb)
                .unwrap_or_else(|| "unpacked size unknown".into()),
        ];
        if !self.compression.is_empty() {
            bits.push(format!(
                ".{} packed ({})",
                self.compression,
                format_gb(self.file_size)
            ));
        }
        if !self.label.is_empty() {
            bits.push(format!("label {}", self.label));
        }
        if self.efi {
            bits.push("UEFI boot".into());
        }
        if self.kind == ImageKind::Iso {
            bits.push(FILES_WHY.into());
        }
        bits.join(", ")
    }

    pub fn as_json(&self) -> Value {
        json!({
            "path": self.path,
            "name": self.name,
            "file_size": self.file_size,
            "size": self.size,
            "size_exact": self.size_exact,
            "compression": self.compression,
            "kind": self.kind.as_str(),
            "kind_text": self.kind.text(),
            "label": self.label,
            "partition_table": self.partition_table,
            "efi": self.efi,
            "bios_boot": self.bios_boot,
        })
    }
}

pub fn image_compression(path: &str) -> &'static str {
    let p = path.to_ascii_lowercase();
    if p.ends_with(".xz") {
        "xz"
    } else if p.ends_with(".gz") {
        "gz"
    } else if p.ends_with(".bz2") {
        "bz2"
    } else if p.ends_with(".zst") {
        "zst"
    } else {
        ""
    }
}

enum ImageStream {
    Plain(File),
    Pipe {
        child: Child,
        stdout: ChildStdout,
    },
}

impl ImageStream {
    fn open(path: &Path) -> Result<Self, String> {
        let pstr = path.to_string_lossy();
        let comp = image_compression(&pstr);
        if comp.is_empty() {
            let f = File::open(path).map_err(|e| format!("{e}"))?;
            return Ok(Self::Plain(f));
        }
        let tool = match comp {
            "xz" => "xz",
            "gz" => "gzip",
            "bz2" => "bzip2",
            "zst" => "zstd",
            _ => unreachable!(),
        };
        let mut child = Command::new(tool)
            .args(["-dc", "--"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run {tool} to unpack .{comp} image: {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("{tool} did not provide stdout"))?;
        Ok(Self::Pipe { child, stdout })
    }

    fn finish_check(mut self) -> Result<(), String> {
        if let Self::Pipe { ref mut child, .. } = self {
            if let Ok(st) = child.wait() {
                if !st.success() {
                    return Err(format!("decompressor exited with status {st}"));
                }
            }
        }
        Ok(())
    }
}

impl Read for ImageStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(f) => f.read(buf),
            Self::Pipe { stdout, .. } => stdout.read(buf),
        }
    }
}

impl Drop for ImageStream {
    fn drop(&mut self) {
        if let Self::Pipe { child, .. } = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn xz_uncompressed_size(path: &Path) -> Option<u64> {
    let out = Command::new("xz")
        .args(["--robot", "--list", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.first().copied() == Some("totals") {
            if let Some(val) = fields.get(4).and_then(|s| s.parse::<u64>().ok()) {
                return Some(val);
            }
        }
    }
    None
}

fn zst_uncompressed_size(path: &Path) -> Option<u64> {
    // Parse single-frame zstd header per RFC 8878
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 24];
    let n = f.read(&mut head).ok()?;
    if n < 6 || u32::from_le_bytes([head[0], head[1], head[2], head[3]]) != 0xFD2F_B528 {
        return None;
    }
    let fhd = head[4];
    let fcs_flag = (fhd >> 6) & 0x3;
    let single_seg = (fhd & 0x20) != 0;
    let dict_flag = fhd & 0x3;
    let mut off = 5usize;
    if !single_seg {
        off += 1; // window descriptor
    }
    off += match dict_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => 0,
    };
    let fcs_size = match (fcs_flag, single_seg) {
        (0, false) => 0,
        (0, true) => 1,
        (1, _) => 2,
        (2, _) => 4,
        (3, _) => 8,
        _ => 0,
    };
    if fcs_size == 0 || off + fcs_size > n {
        return None;
    }
    let val = match fcs_size {
        1 => head[off] as u64,
        2 => u16::from_le_bytes([head[off], head[off + 1]]) as u64 + 256,
        4 => u32::from_le_bytes([head[off], head[off + 1], head[off + 2], head[off + 3]]) as u64,
        8 => u64::from_le_bytes([
            head[off],
            head[off + 1],
            head[off + 2],
            head[off + 3],
            head[off + 4],
            head[off + 5],
            head[off + 6],
            head[off + 7],
        ]),
        _ => return None,
    };
    if val > 0 { Some(val) } else { None }
}

fn data_size(path: &Path, comp: &str, file_size: u64) -> (Option<u64>, bool) {
    if comp.is_empty() {
        return (Some(file_size), true);
    }
    let n = match comp {
        "xz" => xz_uncompressed_size(path),
        "zst" => zst_uncompressed_size(path),
        _ => None,
    };
    (n, n.is_some())
}

struct MbrPart {
    ptype: u8,
}

fn mbr_parts(head: &[u8]) -> Vec<MbrPart> {
    if head.len() < 512 || head[510] != 0x55 || head[511] != 0xaa {
        return Vec::new();
    }
    let mut out = Vec::new();
    for i in 0..4 {
        let e = &head[446 + 16 * i..462 + 16 * i];
        let ptype = e[4];
        let count = u32::from_le_bytes([e[12], e[13], e[14], e[15]]);
        if ptype != 0 && count != 0 {
            out.push(MbrPart { ptype });
        }
    }
    out
}

fn gpt_has_esp(head: &[u8]) -> Option<bool> {
    if head.len() < 1024 || &head[512..520] != b"EFI PART" {
        return None;
    }
    let lba = u64::from_le_bytes(head[584..592].try_into().ok()?);
    let count = u32::from_le_bytes(head[592..596].try_into().ok()?) as usize;
    let esize = u32::from_le_bytes(head[596..600].try_into().ok()?) as usize;
    if esize < 16 {
        return Some(false);
    }
    let off = (lba as usize).saturating_mul(512);
    // C12A7328-F81F-11D2-BA4B-00A0C93EC93B (mixed-endian GPT GUID bytes)
    const ESP_GUID: [u8; 16] = [
        0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9,
        0x3b,
    ];
    for i in 0..count.min(128) {
        let start = off.saturating_add(i.saturating_mul(esize));
        let Some(slice) = head.get(start..start + 16) else {
            break;
        };
        if slice == ESP_GUID {
            return Some(true);
        }
    }
    Some(false)
}

/// Inspect an image file (`.iso`, `.img`, `.raw`, `.bin`, `.xz`, `.gz`, `.bz2`, `.zst`).
/// Returns an `Err` message matching `imagewriter.Refused` if the file is missing, unreadable,
/// empty, or smaller than 1024 bytes.
pub fn inspect_image(raw_path: &str) -> Result<ImageInfo, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("Choose an image file.".into());
    }
    let path = Path::new(trimmed);
    let meta = fs::metadata(path).map_err(|_| format!("{trimmed} is not a file."))?;
    if !meta.is_file() {
        return Err(format!("{trimmed} is not a file."));
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| trimmed.to_string());
    let abs_path = fs::canonicalize(path)
        .unwrap_or_else(|_| {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                env::current_dir()
                    .map(|c| c.join(path))
                    .unwrap_or_else(|_| path.to_path_buf())
            }
        })
        .to_string_lossy()
        .into_owned();

    let mut stream = ImageStream::open(path)
        .map_err(|e| format!("Cannot read {name}: {e}"))?;
    let mut head = Vec::with_capacity(64 * 1024);
    let mut tmp = [0u8; 8192];
    while head.len() < 64 * 1024 {
        let want = (64 * 1024 - head.len()).min(tmp.len());
        match stream.read(&mut tmp[..want]) {
            Ok(0) => break,
            Ok(n) => head.extend_from_slice(&tmp[..n]),
            Err(e) => return Err(format!("Cannot read {name}: {e}")),
        }
    }
    drop(stream);

    if head.len() < 1024 {
        return Err(format!("{name} is too small to be a disk image."));
    }

    let file_size = meta.len();
    let comp = image_compression(trimmed);
    let (size, size_exact) = data_size(path, comp, file_size);

    let iso = head.get(0x8001..0x8006) == Some(b"CD001");
    let label = if iso {
        head.get(0x8028..0x8048)
            .map(|b| String::from_utf8_lossy(b).trim().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let parts = mbr_parts(&head);
    let gpt = head.get(512..520) == Some(b"EFI PART");
    let protective = parts.len() == 1 && parts[0].ptype == 0xee;
    let efi = if gpt {
        gpt_has_esp(&head).unwrap_or(false)
    } else {
        parts.iter().any(|p| p.ptype == 0xef)
    };
    let kind = if iso {
        if !parts.is_empty() || gpt {
            ImageKind::Hybrid
        } else {
            ImageKind::Iso
        }
    } else if !parts.is_empty() || gpt {
        ImageKind::Raw
    } else {
        ImageKind::Unknown
    };
    let partition_table = if gpt || protective {
        "GPT".to_string()
    } else if !parts.is_empty() {
        "MBR".to_string()
    } else {
        String::new()
    };
    let bios_boot = head.len() >= 512 && head[510] == 0x55 && head[511] == 0xaa;

    Ok(ImageInfo {
        path: abs_path,
        name,
        file_size,
        size,
        size_exact,
        compression: comp.to_string(),
        kind,
        label,
        partition_table,
        efi,
        bios_boot,
    })
}

// ---------------------------------------------------------------------------
// Target USB Drive Filtering (Tier A + non-removable strictly refused!)
// ---------------------------------------------------------------------------

/// Returns `None` when `d` may be written by USB Image Writer, else the refusal reason.
/// Strictly refuses internal disks, optical drives, Tier A running-system disks/volumes,
/// write-protected drives, empty media, and protected/backup drives.
pub fn target_why(lay: &Layout, d: &Disk) -> Option<String> {
    if d.is_rom {
        return Some("Not a disk (an optical drive).".into());
    }
    if d.protected() {
        return Some(format!("Refused: {}.", d.refuse));
    }
    if !(d.removable || matches!(d.tran.as_str(), "usb" | "mmc")) {
        return Some("Not a removable or USB drive: only those can be written here.".into());
    }
    if d.ro {
        return Some("The drive is write-protected.".into());
    }
    if d.size == 0 {
        return Some("No medium in the drive.".into());
    }
    let mut hard: Vec<String> = d
        .danger
        .iter()
        .filter(|x| !SOFT_DANGER.iter().any(|p| x.starts_with(p)))
        .cloned()
        .collect();
    for vid in &d.volume_ids {
        if let Some(v) = lay.volume(vid) {
            if v.protected() {
                return Some(format!("Refused: {} is {}.", v.name(), v.refuse));
            }
            for x in &v.danger {
                if !SOFT_DANGER.iter().any(|p| x.starts_with(p)) && !hard.contains(x) {
                    hard.push(x.clone());
                }
            }
        }
    }
    if !hard.is_empty() {
        return Some(format!("Protected: {}.", hard.join("; ")));
    }
    None
}

pub fn targets(lay: &Layout) -> Vec<(&Disk, Option<String>)> {
    lay.disks
        .iter()
        .map(|d| (d, target_why(lay, d)))
        .collect()
}

pub fn disk_line(d: &Disk) -> String {
    format!(
        "{} - {} ({}, {})",
        d.name(),
        d.display_model(),
        format_gb(d.size),
        d.device_type()
    )
}

pub fn volume_lines(lay: &Layout, d: &Disk) -> Vec<String> {
    let mut out = Vec::new();
    for vid in &d.volume_ids {
        if let Some(v) = lay.volume(vid) {
            let fs = v.fs_name();
            let mut bits = vec![
                v.name(),
                if fs.is_empty() {
                    "no file system".to_string()
                } else {
                    fs
                },
                format_gb(v.size),
            ];
            if v.mounted() {
                bits.push(format!("mounted at {}", v.mount_point()));
            }
            out.push(bits.join(", "));
        }
    }
    out
}

fn find_disk_by_target<'a>(lay: &'a Layout, device: &str) -> Result<&'a Disk, String> {
    if let Some(it) = lay.find(device).or_else(|| lay.item(device)) {
        match it {
            ItemRef::Disk(d) => return Ok(d),
            ItemRef::Volume(v) => {
                if let Some(d) = lay.disk(&v.disk_id) {
                    return Ok(d);
                }
            }
            ItemRef::Gap(_, d) => return Ok(d),
        }
    }
    Err(format!("{device} is not a disk."))
}

// ---------------------------------------------------------------------------
// Write Plan & Execution (1:1 with `imagewriter.py`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct WritePlan {
    pub info: ImageInfo,
    pub disk: Disk,
    pub device: String,
    pub verify: bool,
    pub unmounts: Vec<(String, String)>, // (device_path, volume_name)
    pub erased: Vec<String>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
    pub typed: bool,
    pub confirm_word: String,
    pub question: String,
    pub steps: Vec<String>,
}

impl WritePlan {
    pub fn subject(&self) -> String {
        format!("{} ({})", self.disk.name(), self.disk.display_model())
    }

    pub fn finger(&self) -> (String, String, String, String, u64, Option<u64>, bool) {
        (
            self.disk.path.clone(),
            self.disk.serial.clone(),
            self.disk.wwn.clone(),
            self.disk.ptuuid.clone(),
            self.disk.size,
            self.disk.diskseq,
            self.disk.ro,
        )
    }

    pub fn plan_text(&self) -> String {
        let sz_txt = self
            .info
            .size
            .map(format_gb)
            .unwrap_or_else(|| "size unknown".into());
        let mut out = vec![
            format!(
                "Write image: {} ({}, {sz_txt})",
                self.info.name,
                self.info.kind.text()
            ),
            format!("To: {}", disk_line(&self.disk)),
            self.question.clone(),
        ];
        for e in &self.erased {
            out.push(format!("  erased: {e}"));
        }
        for n in self.warnings.iter().chain(self.notes.iter()) {
            out.push(format!("  note: {n}"));
        }
        if self.typed {
            out.push(format!("Typed confirmation: {}", self.confirm_word));
        }
        out.push("udisks calls:".into());
        for s in &self.steps {
            out.push(format!("  {s}"));
        }
        out.join("\n")
    }

    pub fn as_json(&self) -> Value {
        json!({
            "action": "write-image",
            "image": self.info.as_json(),
            "target": self.device,
            "drive": {
                "name": self.disk.name(),
                "model": self.disk.display_model(),
                "size": self.disk.size,
                "bus": self.disk.device_type(),
                "serial": self.disk.serial,
            },
            "question": self.question,
            "erased": self.erased,
            "warnings": self.warnings,
            "notes": self.notes,
            "typed_confirmation": if self.typed { json!(self.confirm_word) } else { Value::Null },
            "unmounted_first": self.unmounts.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(),
            "udisks_calls": self.steps,
            "verify": self.verify,
        })
    }
}

pub fn make_write_plan(
    lay: &Layout,
    info: &ImageInfo,
    device: &str,
    verify: bool,
) -> Result<WritePlan, String> {
    let d = find_disk_by_target(lay, device)?;
    if let Some(why) = target_why(lay, d) {
        return Err(why);
    }
    if info.kind == ImageKind::Iso {
        return Err(format!(
            "{} is an ISO without a USB boot record: an exact copy would not start. Writing its files (mode \"Files\") is not in this version.",
            info.name
        ));
    }
    if let Some(sz) = info.size {
        if sz > d.size {
            return Err(format!(
                "The image ({}) is larger than {} ({}).",
                format_gb(sz),
                d.display_model(),
                format_gb(d.size)
            ));
        }
    }

    let mut unmounts = Vec::new();
    let mut warnings = d.danger.clone();
    for vid in &d.volume_ids {
        if let Some(v) = lay.volume(vid) {
            if v.mounted() {
                unmounts.push((v.path.clone(), v.name()));
            }
            for w in &v.danger {
                if !warnings.contains(w) {
                    warnings.push(w.clone());
                }
            }
        }
    }
    let erased = volume_lines(lay, d);
    let typed = d.size > TYPED_ABOVE;
    let confirm_word = if !d.model.is_empty() {
        d.model.clone()
    } else {
        d.kname.clone()
    };
    let question = format!(
        "Everything on {} ({}) will be erased.",
        d.display_model(),
        format_gb(d.size)
    );
    let mut notes = Vec::new();
    if !info.size_exact {
        notes.push(
            "The image's unpacked size is known only while writing: the write stops if it does not fit."
                .into(),
        );
    }
    if info.kind == ImageKind::Unknown {
        notes.push(
            "The image has no partition table: the drive will hold exactly these bytes.".into(),
        );
    }
    let mut steps: Vec<String> = unmounts
        .iter()
        .map(|(p, _)| format!("Filesystem.Unmount {p}"))
        .collect();
    steps.push(format!(
        "Block.OpenForRestore {} (polkit asks the administrator password)",
        d.path
    ));
    let sz_desc = info
        .size
        .map(format_gb)
        .unwrap_or_else(|| "the unpacked image".into());
    let comp_desc = if info.compression.is_empty() {
        String::new()
    } else {
        format!(" (unpacked from .{})", info.compression)
    };
    steps.push(format!(
        "write {sz_desc}{comp_desc} to the drive from its first byte"
    ));
    if verify {
        steps.push(format!(
            "Block.OpenForBackup {}, read the written range back, compare SHA-256",
            d.path
        ));
    }

    Ok(WritePlan {
        info: info.clone(),
        disk: d.clone(),
        device: d.path.clone(),
        verify,
        unmounts,
        erased,
        warnings,
        notes,
        typed,
        confirm_word,
        question,
        steps,
    })
}

#[derive(Debug, Clone, Default)]
pub struct WriteResult {
    pub ok: bool,
    pub written: u64,
    pub verified: Option<bool>,
    pub sha256: String,
    pub message: String,
    pub unusable: bool,
    pub cancelled: bool,
}

impl WriteResult {
    pub fn as_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "written": self.written,
            "verified": self.verified,
            "sha256": self.sha256,
            "message": self.message,
            "unusable": self.unusable,
            "cancelled": self.cancelled,
        })
    }
}

pub fn rate_text(done: u64, secs: f64) -> String {
    if secs <= 0.2 || done == 0 {
        return String::new();
    }
    let rate = (done as f64 / secs).round() as u64;
    if rate < MIB {
        let kb = (rate as f64) / 1024.0;
        format!("{kb:.0} KB/s")
    } else {
        let mb = (rate as f64) / (MIB as f64);
        if mb < 1024.0 {
            format!("{mb:.1} MB/s")
        } else {
            format!("{:.2} GB/s", (rate as f64) / (GIB as f64))
        }
    }
}

pub fn left_text(done: u64, total: u64, secs: f64) -> String {
    if secs <= 1.0 || done == 0 || total <= done {
        return String::new();
    }
    let rest = ((total - done) as f64 / (done as f64 / secs)) as u64;
    let m = rest / 60;
    let s = rest % 60;
    if m > 0 {
        format!("{m} min {s} s left")
    } else {
        format!("{s} s left")
    }
}

fn zero_first_mib(fd: i32) {
    let zeros = vec![0u8; MIB as usize];
    unsafe {
        let _ = libc::pwrite(fd, zeros.as_ptr() as *const libc::c_void, zeros.len(), 0);
        let _ = libc::fsync(fd);
    }
}

fn flush_and_drop_cache(fd: i32) -> io::Result<()> {
    let rc = unsafe { libc::fsync(fd) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        let _ = libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    Ok(())
}

fn write_all_fd(fd: i32, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let n = unsafe {
            libc::write(fd, data.as_ptr() as *const libc::c_void, data.len())
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        data = &data[n as usize..];
    }
    Ok(())
}

fn read_fd(fd: i32, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        let n = unsafe {
            libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(n as usize);
    }
}

fn fresh_check(plan: &WritePlan, src: &Source) -> Result<WritePlan, String> {
    let lay = Layout::scan(src, false)?;
    let d = find_disk_by_target(&lay, &plan.device)
        .map_err(|_| format!("{} is gone (was the drive pulled out?).", plan.device))?;
    let fresh = make_write_plan(&lay, &plan.info, &d.path, plan.verify)?;
    if fresh.finger() != plan.finger() {
        return Err("The drive changed since this was planned: nothing was written.".into());
    }
    if let Some(why) = target_why(&lay, d) {
        return Err(why);
    }
    Ok(fresh)
}

/// Execute a validated `WritePlan` through UDisks2 (`Block.OpenForRestore` + optional
/// `Block.OpenForBackup` SHA-256 verification). Strictly enforces `mutation_gate()`.
pub fn execute_write<F>(
    plan: &WritePlan,
    src: &Source,
    mut progress: F,
    cancel: &AtomicBool,
) -> WriteResult
where
    F: FnMut(&str, u64, u64, f64),
{
    let mut r = WriteResult::default();
    if let Some(why) = mutation_gate() {
        r.message = why.clone();
        log_change("refused", "write-image", &plan.subject(), "C", &why);
        return r;
    }

    let fresh = match fresh_check(plan, src) {
        Ok(p) => p,
        Err(e) => {
            r.message = e.clone();
            log_change("refused", "write-image", &plan.subject(), "C", &e);
            return r;
        }
    };

    let conn = match open_udisks_connection() {
        Ok(c) => c,
        Err(e) => {
            r.message = e.clone();
            log_change("refused", "write-image", &plan.subject(), "C", &e);
            return r;
        }
    };

    // Unmount mounted volumes on the target USB stick first
    for (vpath, vname) in &fresh.unmounts {
        progress("unmount", 0, 0, 0.0);
        let bp = match udisks_block_object(&conn, vpath) {
            Ok(p) => p,
            Err(e) => {
                r.message = format!("Could not unmount {vname}: {e}. Nothing was written.");
                log_change("refused", "write-image", &plan.subject(), "C", &r.message);
                return r;
            }
        };
        let opts = base_udisks_opts();
        if let Err(err) = conn.call_method(
            Some(UDISKS_BUS),
            bp.as_str(),
            Some("org.freedesktop.UDisks2.Filesystem"),
            "Unmount",
            &(opts,),
        ) {
            let (_name, text) = friendly_udisks_error(&err);
            r.message = format!("Could not unmount {vname}: {text}. Nothing was written.");
            log_change("refused", "write-image", &plan.subject(), "C", &r.message);
            return r;
        }
    }

    let write_fd: OwnedFd = match udisks_open_fd(&conn, &plan.device, "OpenForRestore") {
        Ok(fd) => fd,
        Err(e) => {
            r.message = e.clone();
            log_change("refused", "write-image", &plan.subject(), "C", &e);
            return r;
        }
    };

    let mut hasher = Sha256::new();
    let total = plan.info.size.unwrap_or(0);
    let mut started = false;
    let t0 = Instant::now();
    let mut since_sync: u64 = 0;

    let write_outcome: Result<(), (bool, String)> = (|| {
        let mut reader = ImageStream::open(Path::new(&plan.info.path))
            .map_err(|e| (true, format!("Could not read the image: {e}.")))?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            if cancel.load(Ordering::Relaxed) {
                r.cancelled = true;
                break;
            }
            let n = reader
                .read(&mut buf)
                .map_err(|e| (true, format!("Could not read the image: {e}.")))?;
            if n == 0 {
                break;
            }
            if r.written.saturating_add(n as u64) > plan.disk.size {
                return Err((
                    false,
                    format!(
                        "The unpacked image is larger than the drive ({}).",
                        format_gb(plan.disk.size)
                    ),
                ));
            }
            started = true;
            write_all_fd(write_fd.as_raw_fd(), &buf[..n]).map_err(|e| {
                (
                    false,
                    format!(
                        "Writing stopped after {}: the drive stopped answering ({e}). Was it pulled out?",
                        format_gb(r.written)
                    ),
                )
            })?;
            hasher.update(&buf[..n]);
            r.written = r.written.saturating_add(n as u64);
            since_sync = since_sync.saturating_add(n as u64);
            if since_sync >= SYNC_EVERY {
                let rc = unsafe { libc::fdatasync(write_fd.as_raw_fd()) };
                if rc != 0 {
                    let e = io::Error::last_os_error();
                    return Err((
                        false,
                        format!(
                            "Writing stopped after {}: the drive stopped answering ({e}). Was it pulled out?",
                            format_gb(r.written)
                        ),
                    ));
                }
                since_sync = 0;
            }
            progress(
                "write",
                r.written,
                if total > 0 { total } else { r.written },
                t0.elapsed().as_secs_f64(),
            );
        }
        if !r.cancelled {
            reader
                .finish_check()
                .map_err(|e| (true, format!("Could not read the image: {e}.")))?;
        }
        Ok(())
    })();

    if r.cancelled {
        if started {
            zero_first_mib(write_fd.as_raw_fd());
            r.unusable = true;
        }
        r.message = format!(
            "Cancelled after {}. {}",
            format_gb(r.written),
            if started {
                NOT_USABLE
            } else {
                "Nothing was written."
            }
        );
    } else if let Err((is_read_err, msg)) = write_outcome {
        if started {
            if !is_read_err {
                zero_first_mib(write_fd.as_raw_fd());
            }
            r.unusable = true;
            r.message = format!("{msg} {NOT_USABLE}");
        } else {
            r.message = msg;
        }
    } else {
        progress("flush", r.written, r.written, t0.elapsed().as_secs_f64());
        if let Err(e) = flush_and_drop_cache(write_fd.as_raw_fd()) {
            r.unusable = started;
            r.message = format!(
                "Flushing stopped after {}: {e}. {}",
                format_gb(r.written),
                if started { NOT_USABLE } else { "" }
            )
            .trim()
            .to_string();
        }
    }

    drop(write_fd);
    r.sha256 = hasher.finalize_hex();

    if !r.message.is_empty() {
        log_change(
            if r.cancelled { "cancelled" } else { "failed" },
            "write-image",
            &plan.subject(),
            "C",
            &format!("{}: {}", plan.info.name, r.message),
        );
        return r;
    }

    if plan.verify {
        progress("verify", 0, r.written, 0.0);
        match verify_written(&conn, &plan.device, r.written, &r.sha256, &mut progress, cancel) {
            Ok(Some(true)) => {
                r.verified = Some(true);
                r.ok = true;
                let short = &r.sha256[..16.min(r.sha256.len())];
                r.message = format!(
                    "Written and verified ({}, SHA-256 {short}...).",
                    format_gb(r.written)
                );
            }
            Ok(Some(false)) => {
                r.verified = Some(false);
                r.unusable = true;
                r.message = format!(
                    "Verify failed: what the drive returns differs from the image. The drive may be faulty or fake (smaller than it says). {NOT_USABLE}"
                );
                log_change("failed", "write-image", &plan.subject(), "C", &r.message);
                return r;
            }
            Ok(None) => {
                r.ok = true;
                r.message = format!(
                    "Written ({}); the check was cancelled.",
                    format_gb(r.written)
                );
            }
            Err(e) => {
                r.message = format!("Written, but reading it back failed: {e}.");
                log_change("failed", "write-image", &plan.subject(), "C", &r.message);
                return r;
            }
        }
    } else {
        r.ok = true;
        r.message = format!("Written ({}), not verified.", format_gb(r.written));
    }

    log_change(
        "done",
        "write-image",
        &plan.subject(),
        "C",
        &format!("{}: {}", plan.info.name, r.message),
    );
    r
}

fn verify_written<F>(
    conn: &zbus::blocking::Connection,
    device: &str,
    expected_len: u64,
    expected_sha: &str,
    progress: &mut F,
    cancel: &AtomicBool,
) -> Result<Option<bool>, String>
where
    F: FnMut(&str, u64, u64, f64),
{
    let backup_fd = udisks_open_fd(conn, device, "OpenForBackup")?;
    unsafe {
        let _ = libc::posix_fadvise(backup_fd.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    let mut hasher = Sha256::new();
    let mut left = expected_len;
    let mut done: u64 = 0;
    let t0 = Instant::now();
    let mut buf = vec![0u8; CHUNK];
    while left > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let want = (left as usize).min(buf.len());
        let n = read_fd(backup_fd.as_raw_fd(), &mut buf[..want])
            .map_err(|e| format!("{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
        done += n as u64;
        progress("verify", done, expected_len, t0.elapsed().as_secs_f64());
    }
    drop(backup_fd);
    let actual = hasher.finalize_hex();
    Ok(Some(left == 0 && actual == expected_sha))
}

/// Safely unmount all partitions on `device` and power off the USB drive via UDisks2.
pub fn eject_drive(device: &str, src: &Source) -> Result<String, String> {
    if let Some(why) = mutation_gate() {
        return Err(why);
    }
    let lay = Layout::scan(src, false)?;
    let d = find_disk_by_target(&lay, device)?;
    if let Some(why) = target_why(&lay, d) {
        return Err(why);
    }
    let conn = open_udisks_connection()?;
    for vid in &d.volume_ids {
        if let Some(v) = lay.volume(vid) {
            if v.mounted() {
                let bp = udisks_block_object(&conn, &v.path)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Filesystem"),
                    "Unmount",
                    &(opts,),
                )
                .map_err(|e| format!("Could not eject: {}", friendly_udisks_error(&e).1))?;
            }
        }
    }
    let dp = udisks_drive_object(&conn, &d.path)?;
    let opts = base_udisks_opts();
    conn.call_method(
        Some(UDISKS_BUS),
        dp.as_str(),
        Some("org.freedesktop.UDisks2.Drive"),
        "PowerOff",
        &(opts,),
    )
    .map_err(|e| format!("Could not eject: {}", friendly_udisks_error(&e).1))?;
    let subj = format!("{} ({})", d.name(), d.display_model());
    log_change("done", "eject", &subj, "C", "ejected");
    Ok(format!("{} can be removed now.", d.display_model()))
}

// ---------------------------------------------------------------------------
// File Picker Helper (`nfua-filedialog` -> `zenity` -> `kdialog`)
// ---------------------------------------------------------------------------

fn browse_for_image(start_dir: &str) -> Option<String> {
    let dir = if !start_dir.is_empty() && Path::new(start_dir).is_dir() {
        start_dir.to_string()
    } else if let Ok(home) = env::var("HOME") {
        let dl = PathBuf::from(&home).join("Downloads");
        if dl.is_dir() {
            dl.to_string_lossy().into_owned()
        } else {
            home
        }
    } else {
        "/".to_string()
    };

    // 1. Prefer native NFUA OS File Dialog (`nfua-filedialog --open`)
    let dlg_title = i18n::tr("Choose an image");
    let flt_img = if i18n::current_locale() == "en" {
        "Disk images|*.iso;*.img;*.raw;*.bin;*.xz;*.gz;*.bz2;*.zst".to_string()
    } else {
        format!("{}|*.iso;*.img;*.raw;*.bin;*.xz;*.gz;*.bz2;*.zst", i18n::tr("Images"))
    };
    let flt_all = format!("{}|*", i18n::tr("All files"));
    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--open",
            "--title",
            dlg_title,
            "--dir",
            &dir,
            "--filter",
            &flt_img,
            "--filter",
            &flt_all,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
        return None;
    }

    // 2. Fallback: zenity
    let start_with_slash = if dir.ends_with('/') {
        dir.clone()
    } else {
        format!("{dir}/")
    };
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            &format!("--title={dlg_title}"),
            &format!("--filename={start_with_slash}"),
            &format!("--file-filter={} | *.iso *.img *.raw *.bin *.xz *.gz *.bz2 *.zst", i18n::tr("Images")),
            &format!("--file-filter={} | *", i18n::tr("All files")),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
        return None;
    }

    // 3. Fallback: kdialog
    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getopenfilename",
            &dir,
            &format!("*.iso *.img *.raw *.bin *.xz *.gz *.bz2 *.zst|{}", i18n::tr("Images")),
            "--title",
            dlg_title,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(p);
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// 200% HiDPI USB Image Writer GUI (`writerwin.py` 1:1)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct WriterLaunchOpts {
    pub image: Option<String>,
    pub to_disk: Option<String>,
    pub standalone: bool,
    pub theme_override: Option<bool>,
    pub shot_path: Option<PathBuf>,
    pub shot_modal: Option<String>,
}

#[derive(Debug, Clone)]
struct DriveEntry {
    device: String,
    label: String,
    why_disabled: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterHit {
    None,
    PathField,
    BrowseBtn,
    ShaField,
    ShaBtn,
    DriveCombo,
    RefreshBtn,
    VerifyCheck,
    EjectAfterCheck,
    StartBtn,
    EjectBtn,
    CloseBtn,
}

#[derive(Default)]
struct WriterHits {
    path_field: Rect,
    browse_btn: Rect,
    sha_field: Rect,
    sha_btn: Rect,
    drive_combo: Rect,
    refresh_btn: Rect,
    verify_check: Rect,
    eject_after_check: Rect,
    start_btn: Rect,
    eject_btn: Rect,
    close_btn: Rect,
}

impl WriterHits {
    fn hit(&self, x: i32, y: i32) -> WriterHit {
        if self.path_field.contains(x, y) {
            WriterHit::PathField
        } else if self.browse_btn.contains(x, y) {
            WriterHit::BrowseBtn
        } else if self.sha_field.contains(x, y) {
            WriterHit::ShaField
        } else if self.sha_btn.contains(x, y) {
            WriterHit::ShaBtn
        } else if self.drive_combo.contains(x, y) {
            WriterHit::DriveCombo
        } else if self.refresh_btn.contains(x, y) {
            WriterHit::RefreshBtn
        } else if self.verify_check.contains(x, y) {
            WriterHit::VerifyCheck
        } else if self.eject_after_check.contains(x, y) {
            WriterHit::EjectAfterCheck
        } else if self.start_btn.contains(x, y) {
            WriterHit::StartBtn
        } else if self.eject_btn.contains(x, y) {
            WriterHit::EjectBtn
        } else if self.close_btn.contains(x, y) {
            WriterHit::CloseBtn
        } else {
            WriterHit::None
        }
    }
}

struct WriterState {
    path_text: String,
    image_info: Option<ImageInfo>,
    image_desc: String,
    image_error: bool,
    sha_text: String,
    hashing: bool,
    layout: Option<Layout>,
    drives: Vec<DriveEntry>,
    selected_drive: Option<String>,
    drive_desc: String,
    verify_after: bool,
    eject_after: bool,
    writing: bool,
    phase: String,
    progress_frac: f64,
    status_text: String,
    can_eject: bool,
    last_plan: Option<WritePlan>,
    last_result: Option<WriteResult>,
    focus_path: bool,
    hover: WriterHit,
    xdnd_hover: bool,
}

fn ui_image_summary(info: &ImageInfo) -> String {
    if i18n::current_locale() == "en" {
        return info.summary_line();
    }
    let mut bits = vec![
        i18n::tr(info.kind.text()).to_string(),
        info.size
            .map(format_gb)
            .unwrap_or_else(|| i18n::tr("unpacked size unknown").into()),
    ];
    if !info.compression.is_empty() {
        bits.push(format!(".{} ({})", info.compression, format_gb(info.file_size)));
    }
    if !info.label.is_empty() {
        bits.push(format!("{} {}", i18n::tr("Label:"), info.label));
    }
    if info.efi {
        bits.push(i18n::tr("UEFI boot").into());
    }
    if info.kind == ImageKind::Iso {
        bits.push(i18n::tr(FILES_WHY).into());
    }
    bits.join(", ")
}

impl WriterState {
    fn new() -> Self {
        Self {
            path_text: String::new(),
            image_info: None,
            image_desc: i18n::tr("No image chosen.").into(),
            image_error: false,
            sha_text: String::new(),
            hashing: false,
            layout: None,
            drives: Vec::new(),
            selected_drive: None,
            drive_desc: i18n::tr("Only removable and USB drives can be written. The system disk and protected disks are never offered.").into(),
            verify_after: true,
            eject_after: false,
            writing: false,
            phase: String::new(),
            progress_frac: 0.0,
            status_text: i18n::tr("Ready").into(),
            can_eject: false,
            last_plan: None,
            last_result: None,
            focus_path: false,
            hover: WriterHit::None,
            xdnd_hover: false,
        }
    }

    fn set_image(&mut self, raw: &str) -> bool {
        if self.writing {
            return false;
        }
        let path = raw.trim();
        self.path_text = path.to_string();
        self.sha_text.clear();
        self.hashing = false;
        self.image_info = None;
        self.image_error = false;
        if path.is_empty() {
            self.image_desc = i18n::tr("No image chosen.").into();
            return false;
        }
        match inspect_image(path) {
            Ok(info) => {
                self.path_text = info.path.clone();
                self.image_desc = ui_image_summary(&info);
                self.image_error = info.kind == ImageKind::Iso;
                self.image_info = Some(info);
                true
            }
            Err(e) => {
                self.image_desc = i18n::tr_dyn(&e).into_owned();
                self.image_error = true;
                false
            }
        }
    }

    fn refresh_drives(&mut self, src: &Source, want_device: Option<&str>) {
        if self.writing {
            return;
        }
        let want = want_device
            .map(|s| s.to_string())
            .or_else(|| self.selected_drive.clone());
        match Layout::scan(src, false) {
            Ok(lay) => {
                let mut rows: Vec<(&Disk, Option<String>)> = targets(&lay);
                rows.sort_by_key(|(d, why)| (why.is_some(), d.number));
                let mut entries = Vec::new();
                let mut first_ok: Option<String> = None;
                for (d, why) in rows {
                    if why.is_none() && first_ok.is_none() {
                        first_ok = Some(d.path.clone());
                    }
                    entries.push(DriveEntry {
                        device: d.path.clone(),
                        label: disk_line(d),
                        why_disabled: why,
                    });
                }
                let pick = want
                    .as_deref()
                    .and_then(|w| {
                        entries
                            .iter()
                            .find(|e| {
                                e.why_disabled.is_none()
                                    && (e.device == w
                                        || e.device.ends_with(&format!("/{w}")))
                            })
                            .map(|e| e.device.clone())
                    })
                    .or(first_ok);
                self.drives = entries;
                self.selected_drive = pick;
                self.layout = Some(lay);
                self.update_drive_desc();
            }
            Err(e) => {
                self.layout = None;
                self.drives.clear();
                self.selected_drive = None;
                self.drive_desc = if i18n::current_locale() == "en" {
                    format!("Could not read the disks: {e}")
                } else {
                    format!("{}: {e}", i18n::tr("Error"))
                };
            }
        }
    }

    fn update_drive_desc(&mut self) {
        let Some(ref dev) = self.selected_drive else {
            self.drive_desc = i18n::tr("Only removable and USB drives can be written. The system disk and protected disks are never offered.").into();
            return;
        };
        let Some(ref lay) = self.layout else {
            return;
        };
        if let Ok(d) = find_disk_by_target(lay, dev) {
            let vols = volume_lines(lay, d);
            if vols.is_empty() {
                self.drive_desc = i18n::tr("Now on it: no volumes").into();
            } else if i18n::current_locale() == "en" {
                self.drive_desc = format!("Now on it: {}", vols.join("; "));
            } else {
                self.drive_desc = format!("{}: {}", i18n::tr("Volumes"), vols.join("; "));
            }
        }
    }

    fn current_drive_label(&self) -> String {
        if let Some(ref dev) = self.selected_drive {
            if let Some(e) = self.drives.iter().find(|e| &e.device == dev) {
                return e.label.clone();
            }
        }
        i18n::tr("No USB drive found: plug one in, then Refresh").into()
    }

    fn can_start(&self) -> bool {
        if self.writing {
            return false;
        }
        let Some(ref info) = self.image_info else {
            return false;
        };
        if info.kind == ImageKind::Iso {
            return false;
        }
        self.selected_drive.is_some()
    }

    fn status_json(&self, visible: bool) -> Value {
        json!({
            "visible": visible,
            "image": self.image_info.as_ref().map(|i| i.path.as_str()).unwrap_or(""),
            "drive": self.selected_drive.as_deref().unwrap_or(""),
            "writing": self.writing,
            "phase": self.phase,
            "progress": self.progress_frac,
            "result": self.last_result.as_ref().map(|r| r.as_json()),
        })
    }
}

enum WorkerEvent {
    Hashed { path: String, digest: String },
    Browsed(Option<String>),
    Progress { phase: String, done: u64, total: u64, secs: f64 },
    WriteFinished(WriteResult),
    Ejected { ok: bool, msg: String },
}

fn draw_groupbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    title: &str,
    scale: f32,
    pal: &Palette,
) {
    draw_card(surf, r.x, r.y, r.w, r.h, scale, &pal.tok);
    draw_modal_section_header(
        surf,
        text,
        r.x + px(12, scale),
        r.y + px(8, scale),
        r.right() - px(12, scale),
        title,
        scale,
        pal,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_x: i32,
    checked: bool,
    enabled: bool,
    hovered: bool,
    label: &str,
    scale: f32,
    pal: &Palette,
) -> Rect {
    let one = px(1, scale).max(1);
    let sz = px(15, scale);
    let rad = px(4, scale);
    let lpx = 12.0f32;
    let lm = text.layout_line(label, lpx, scale, FontRole::UiRegular);
    let row_h = sz.max(lm.line_height_phys + px(2, scale));
    let by = y + (row_h - sz) / 2;
    let box_r = Rect::new(x, by, sz, sz);

    if checked {
        let bg = if enabled { pal.accent } else { pal.border };
        fill_rounded_rect(surf, box_r, rad, bg);
        let fg = if enabled { pal.on_accent } else { pal.disabled_text };
        let t = (one * 2).max(2);
        for i in 0..=(sz / 4) {
            surf.fill_rect(x + sz / 5 + i, by + sz / 2 + i, t, t, fg);
        }
        for i in 0..=(sz / 2) {
            let cx = x + sz / 5 + sz / 4 + i;
            let cy = by + sz / 2 + sz / 4 - i;
            if cx + t <= x + sz - one && cy >= by + one {
                surf.fill_rect(cx, cy, t, t, fg);
            }
        }
    } else {
        fill_rounded_rect(surf, box_r, rad, pal.field_bg);
        stroke_rounded_rect(
            surf,
            box_r,
            rad,
            one,
            if hovered && enabled {
                pal.accent
            } else {
                pal.field_border
            },
        );
    }

    let tx = x + sz + px(7, scale);
    let ty = text.optical_baseline_y(y, row_h, lpx, scale, FontRole::UiRegular);
    let fg = if enabled { pal.text } else { pal.disabled_text };
    let el = elide_dots(text, label, (max_x - tx).max(0), lpx, scale, FontRole::UiRegular);
    surf.draw_text(text, tx, ty, max_x, &el, lpx, scale, FontRole::UiRegular, fg);
    Rect::new(x, y, (max_x - x).max(sz), row_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_radio(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_x: i32,
    checked: bool,
    enabled: bool,
    label: &str,
    scale: f32,
    pal: &Palette,
) {
    let sz = px(14, scale);
    let lpx = 12.0f32;
    let lm = text.layout_line(label, lpx, scale, FontRole::UiRegular);
    let row_h = sz.max(lm.line_height_phys + px(2, scale));
    let by = y + (row_h - sz) / 2;
    let cx = x as f32 + sz as f32 * 0.5;
    let cy = by as f32 + sz as f32 * 0.5;
    let r_outer = sz as f32 * 0.5;
    let r_inner = r_outer - (px(1, scale).max(1) as f32 * 1.4);
    let r_dot = sz as f32 * 0.24;

    let ring_col = if !enabled {
        pal.disabled_text
    } else if checked {
        pal.accent
    } else {
        pal.field_border
    };
    let fill_col = pal.field_bg;

    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let buf = surf.pixels_mut();
    for py in by..(by + sz) {
        for px_ in x..(x + sz) {
            if px_ < 0 || py < 0 || px_ >= w || py >= h {
                continue;
            }
            let dx = px_ as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let col = if dist > r_outer {
                continue;
            } else if dist >= r_inner || (checked && dist <= r_dot) {
                ring_col
            } else {
                fill_col
            };
            let idx = ((py * w + px_) * 4) as usize;
            buf[idx] = col.2;
            buf[idx + 1] = col.1;
            buf[idx + 2] = col.0;
            buf[idx + 3] = 255;
        }
    }

    let tx = x + sz + px(7, scale);
    let ty = text.optical_baseline_y(y, row_h, lpx, scale, FontRole::UiRegular);
    let fg = if enabled { pal.text } else { pal.disabled_text };
    let el = elide_dots(text, label, (max_x - tx).max(0), lpx, scale, FontRole::UiRegular);
    surf.draw_text(text, tx, ty, max_x, &el, lpx, scale, FontRole::UiRegular, fg);
}

fn render_writer_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &WriterState,
    scale: f32,
    pal: &Palette,
) -> WriterHits {
    let mut hits = WriterHits::default();
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pad = px(12, scale);
    let gap = px(9, scale);
    let in_pad = px(12, scale);
    let one = px(1, scale).max(1);
    let two = px(2, scale).max(2);
    let field_rad = px(8, scale);
    let lpx = 12.0f32;
    let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
    let field_h = (lm.line_height_phys + px(11, scale)).max(px(27, scale));
    let browse_lbl = i18n::tr("Browse...");
    let sha_lbl = i18n::tr("Show SHA-256");
    let refresh_lbl = i18n::tr("Refresh");
    let btn_w = text
        .layout_line(browse_lbl, lpx, scale, FontRole::UiRegular)
        .width_phys
        .max(text.layout_line(sha_lbl, lpx, scale, FontRole::UiRegular).width_phys)
        + px(24, scale);
    let btn_w = btn_w.clamp(px(106, scale), px(185, scale));
    let title_block = lm.line_height_phys + px(8, scale);

    surf.clear(pal.window);

    // Subtle XDND drop border highlight when dragging a file over the window
    if st.xdnd_hover {
        surf.stroke_rect(one, one, w - 2 * one, h - 2 * one, one * 2, pal.accent);
    }

    let mut y = pad;

    // ---------------------------------------------------------------- Image GroupBox
    let gi_h = title_block + in_pad + field_h + gap + lm.line_height_phys + gap + field_h + in_pad;
    let gi_r = Rect::new(pad, y, w - pad * 2, gi_h);
    draw_groupbox(surf, text, gi_r, i18n::tr("Image"), scale, pal);

    let ix = gi_r.x + in_pad;
    let iw = gi_r.w - in_pad * 2;
    let mut iy = gi_r.y + title_block + in_pad;

    // Row 1: Path LineEdit + Browse...
    let path_r = Rect::new(ix, iy, (iw - btn_w - gap).max(px(80, scale)), field_h);
    let browse_r = Rect::new(path_r.right() + gap, iy, btn_w, field_h);
    hits.path_field = path_r;
    hits.browse_btn = browse_r;

    let field_bdr = if st.focus_path && !st.writing {
        pal.accent
    } else {
        pal.field_border
    };
    let field_bw = if st.focus_path && !st.writing { two } else { one };
    fill_rounded_rect(surf, path_r, field_rad, pal.field_bg);
    stroke_rounded_rect(surf, path_r, field_rad, field_bw, field_bdr);
    let path_ty = text.optical_baseline_y(path_r.y, path_r.h, lpx, scale, FontRole::UiRegular);
    if st.path_text.is_empty() {
        let ph = elide_dots(
            text,
            i18n::tr("An .iso or .img file (also .xz .gz .bz2 .zst)"),
            path_r.w - px(10, scale),
            lpx,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            path_r.x + px(5, scale),
            path_ty,
            path_r.right() - px(5, scale),
            &ph,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.disabled_text,
        );
    } else {
        // Show trailing end of long paths (so filename is always visible, just like Qt QLineEdit)
        let max_tw = path_r.w - px(10, scale);
        let disp = tail_fit(text, &st.path_text, max_tw, lpx, scale);
        let dw = text.layout_line(&disp, lpx, scale, FontRole::UiRegular).width_phys;
        surf.draw_text(
            text,
            path_r.x + px(5, scale),
            path_ty,
            path_r.right() - px(5, scale),
            &disp,
            lpx,
            scale,
            FontRole::UiRegular,
            if st.writing { pal.disabled_text } else { pal.field_text },
        );
        if st.focus_path && !st.writing {
            let cx = (path_r.x + px(5, scale) + dw + one).min(path_r.right() - px(4, scale));
            surf.fill_rect(cx, path_r.y + px(4, scale), one, path_r.h - px(8, scale), pal.text);
        }
    }
    draw_button(
        surf,
        text,
        browse_r,
        browse_lbl,
        !st.writing,
        st.hover == WriterHit::BrowseBtn,
        false,
        false,
        scale,
        pal,
    );
    iy += field_h + gap;

    // Row 2: Image info text
    let desc_el = elide_dots(text, &st.image_desc, iw, lpx, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        ix,
        iy + lm.ascent_phys,
        ix + iw,
        &desc_el,
        lpx,
        scale,
        FontRole::UiRegular,
        if st.image_error { pal.bad } else { pal.text },
    );
    iy += lm.line_height_phys + gap;

    // Row 3: SHA-256 read-only field + Show SHA-256 button
    let sha_r = Rect::new(ix, iy, (iw - btn_w - gap).max(px(80, scale)), field_h);
    let sha_btn_r = Rect::new(sha_r.right() + gap, iy, btn_w, field_h);
    hits.sha_field = sha_r;
    hits.sha_btn = sha_btn_r;

    fill_rounded_rect(surf, sha_r, field_rad, pal.card2_bg);
    stroke_rounded_rect(surf, sha_r, field_rad, one, pal.field_border);
    let sha_ty = text.optical_baseline_y(sha_r.y, sha_r.h, lpx, scale, FontRole::UiRegular);
    let (sha_disp, sha_col) = if st.sha_text.is_empty() {
        (
            elide_dots(
                text,
                i18n::tr("Compare it with the one on the download page"),
                sha_r.w - px(10, scale),
                lpx,
                scale,
                FontRole::UiRegular,
            ),
            pal.disabled_text,
        )
    } else {
        (
            elide_dots(
                text,
                &st.sha_text,
                sha_r.w - px(10, scale),
                lpx,
                scale,
                FontRole::UiRegular,
            ),
            pal.field_text,
        )
    };
    surf.draw_text(
        text,
        sha_r.x + px(5, scale),
        sha_ty,
        sha_r.right() - px(5, scale),
        &sha_disp,
        lpx,
        scale,
        FontRole::UiRegular,
        sha_col,
    );
    draw_button(
        surf,
        text,
        sha_btn_r,
        sha_lbl,
        st.image_info.is_some() && !st.hashing,
        st.hover == WriterHit::ShaBtn,
        false,
        false,
        scale,
        pal,
    );

    y = gi_r.bottom() + gap;

    // ---------------------------------------------------------------- Drive GroupBox
    let gd_h = title_block + in_pad + field_h + gap + lm.line_height_phys + in_pad;
    let gd_r = Rect::new(pad, y, w - pad * 2, gd_h);
    draw_groupbox(surf, text, gd_r, i18n::tr("Drive"), scale, pal);

    let mut dy = gd_r.y + title_block + in_pad;
    let ref_w = (text.layout_line(refresh_lbl, lpx, scale, FontRole::UiRegular).width_phys
        + px(24, scale))
    .clamp(px(78, scale), px(150, scale));
    let combo_r = Rect::new(ix, dy, (iw - ref_w - gap).max(px(80, scale)), field_h);
    let ref_r = Rect::new(combo_r.right() + gap, dy, ref_w, field_h);
    hits.drive_combo = combo_r;
    hits.refresh_btn = ref_r;

    let combo_bg = if st.hover == WriterHit::DriveCombo && !st.writing {
        pal.button_hover
    } else {
        pal.field_bg
    };
    fill_rounded_rect(surf, combo_r, field_rad, combo_bg);
    stroke_rounded_rect(
        surf,
        combo_r,
        field_rad,
        if st.hover == WriterHit::DriveCombo && !st.writing {
            two
        } else {
            one
        },
        if st.hover == WriterHit::DriveCombo && !st.writing {
            pal.accent
        } else {
            pal.field_border
        },
    );
    let drive_lbl = elide_dots(
        text,
        &st.current_drive_label(),
        combo_r.w - px(24, scale),
        lpx,
        scale,
        FontRole::UiRegular,
    );
    let combo_ty = text.optical_baseline_y(combo_r.y, combo_r.h, lpx, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        combo_r.x + px(6, scale),
        combo_ty,
        combo_r.right() - px(20, scale),
        &drive_lbl,
        lpx,
        scale,
        FontRole::UiRegular,
        if st.writing { pal.disabled_text } else { pal.text },
    );
    // Down-arrow triangle on right of combo box
    let ax = combo_r.right() - px(12, scale);
    let ay = combo_r.y + combo_r.h / 2 - px(2, scale);
    let aw = px(4, scale);
    for row in 0..=aw {
        let span = (aw - row) * 2 + 1;
        surf.fill_rect(ax - (aw - row), ay + row, span, 1, pal.text_dim);
    }

    draw_button(
        surf,
        text,
        ref_r,
        refresh_lbl,
        !st.writing,
        st.hover == WriterHit::RefreshBtn,
        false,
        false,
        scale,
        pal,
    );
    dy += field_h + gap;

    let ddesc_el = elide_dots(text, &st.drive_desc, iw, lpx, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        ix,
        dy + lm.ascent_phys,
        ix + iw,
        &ddesc_el,
        lpx,
        scale,
        FontRole::UiRegular,
        if st.selected_drive.is_some() {
            pal.text
        } else {
            pal.text_dim
        },
    );

    y = gd_r.bottom() + gap;

    // ---------------------------------------------------------------- Options GroupBox
    let opt_row_h = px(18, scale).max(lm.line_height_phys + px(3, scale));
    let opt_gap = px(5, scale);
    let go_h = title_block + in_pad + opt_row_h * 4 + opt_gap * 3 + in_pad;
    let go_r = Rect::new(pad, y, w - pad * 2, go_h);
    draw_groupbox(surf, text, go_r, i18n::tr("Options"), scale, pal);

    let mut oy = go_r.y + title_block + in_pad;
    draw_radio(
        surf,
        text,
        ix,
        oy,
        ix + iw,
        true,
        !st.writing,
        i18n::tr("Image (exact copy): hybrid ISOs and disk images"),
        scale,
        pal,
    );
    oy += opt_row_h + opt_gap;
    draw_radio(
        surf,
        text,
        ix,
        oy,
        ix + iw,
        false,
        false,
        i18n::tr("Files (for ISOs that are not hybrid)"),
        scale,
        pal,
    );
    oy += opt_row_h + opt_gap;
    hits.verify_check = draw_checkbox(
        surf,
        text,
        ix,
        oy,
        ix + iw,
        st.verify_after,
        !st.writing,
        st.hover == WriterHit::VerifyCheck,
        i18n::tr("Verify after writing (read it back and compare)"),
        scale,
        pal,
    );
    oy += opt_row_h + opt_gap;
    hits.eject_after_check = draw_checkbox(
        surf,
        text,
        ix,
        oy,
        ix + iw,
        st.eject_after,
        !st.writing,
        st.hover == WriterHit::EjectAfterCheck,
        i18n::tr("Eject drive when finished"),
        scale,
        pal,
    );

    y = go_r.bottom() + gap;

    // ---------------------------------------------------------------- Progress Bar
    let bar_h = px(10, scale);
    let bar_r = Rect::new(pad, y, w - pad * 2, bar_h);
    fill_rounded_rect(surf, bar_r, bar_h / 2, pal.usage_track);
    let fill_w = ((bar_r.w as f64) * st.progress_frac.clamp(0.0, 1.0)).round() as i32;
    if fill_w > 0 {
        let fr = Rect::new(bar_r.x, bar_r.y, fill_w.max(bar_h).min(bar_r.w), bar_h);
        fill_rounded_rect(surf, fr, bar_h / 2, pal.accent);
    }
    y = bar_r.bottom() + gap;

    // ---------------------------------------------------------------- Status line
    let st_el = elide_dots(text, &st.status_text, w - pad * 2, lpx, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        pad,
        y + lm.ascent_phys,
        w - pad,
        &st_el,
        lpx,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    // ---------------------------------------------------------------- Pinned Footer Bar
    let strip_h = px(48, scale);
    let strip_y = (h - strip_h).max(y + lm.line_height_phys + gap);
    surf.fill_rect(0, strip_y, w, h - strip_y, pal.toolbar_bg);
    surf.fill_rect(0, strip_y, w, one, pal.border);
    let start_lbl = i18n::tr("Start");
    let eject_lbl = i18n::tr("Eject");
    let close_lbl = if st.writing { i18n::tr("Cancel") } else { i18n::tr("Close") };
    let b_w = [start_lbl, eject_lbl, close_lbl]
        .iter()
        .map(|s| text.layout_line(s, 12.0, scale, FontRole::UiBold).width_phys + px(26, scale))
        .max()
        .unwrap_or(px(82, scale))
        .clamp(px(82, scale), px(156, scale));
    let b_h = px(28, scale);
    let b_y = strip_y + (strip_h - b_h) / 2;
    let close_r = Rect::new(w - pad - b_w, b_y, b_w, b_h);
    let eject_r = Rect::new(close_r.x - gap - b_w, b_y, b_w, b_h);
    let start_r = Rect::new(eject_r.x - gap - b_w, b_y, b_w, b_h);
    hits.start_btn = start_r;
    hits.eject_btn = eject_r;
    hits.close_btn = close_r;

    draw_button(
        surf,
        text,
        start_r,
        start_lbl,
        st.can_start(),
        st.hover == WriterHit::StartBtn,
        true,
        false,
        scale,
        pal,
    );
    draw_button(
        surf,
        text,
        eject_r,
        eject_lbl,
        st.can_eject && !st.writing,
        st.hover == WriterHit::EjectBtn,
        false,
        false,
        scale,
        pal,
    );
    draw_button(
        surf,
        text,
        close_r,
        close_lbl,
        true,
        st.hover == WriterHit::CloseBtn,
        false,
        false,
        scale,
        pal,
    );

    hits
}

fn tail_fit(text: &mut TextEngine, s: &str, max_w: i32, lpx: f32, scale: f32) -> String {
    if text.layout_line(s, lpx, scale, FontRole::UiRegular).width_phys <= max_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let sub: String = chars[mid..].iter().collect();
        if text.layout_line(&sub, lpx, scale, FontRole::UiRegular).width_phys <= max_w {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    chars[lo.min(chars.len())..].iter().collect()
}

// ---------------------------------------------------------------------------
// Red Danger ConfirmErase Modal (1:1 with `writerwin.py` + `usbwriter-dark-confirm-typed.png`)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn show_confirm_erase(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    plan: &WritePlan,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let w = px(560, scale) as u32;
    let pad = px(14, scale);
    let one = px(1, scale).max(1);
    let lpx = 12.0f32;
    let inner_w = w as i32 - pad * 2;
    let band_h = px(58, scale);
    let lh = px(17, scale);

    let sz_txt = plan
        .info
        .size
        .map(format_gb)
        .unwrap_or_else(|| i18n::tr("Unknown").into());
    let img_line = format!(
        "{}: {} ({}, {sz_txt})",
        i18n::tr("Image"),
        plan.info.name,
        i18n::tr(plan.info.kind.text())
    );
    let img_wrapped = wrap_lines(text, &img_line, inner_w, lpx, scale, FontRole::UiRegular);

    let mut bullet_lines: Vec<Vec<String>> = Vec::new();
    if plan.erased.is_empty() {
        bullet_lines.push(vec![i18n::tr("(no volumes)").into()]);
    } else {
        for e in &plan.erased {
            bullet_lines.push(wrap_lines(
                text,
                e,
                inner_w - px(16, scale),
                lpx,
                scale,
                FontRole::UiRegular,
            ));
        }
    }
    for extra in plan.warnings.iter().chain(plan.notes.iter()) {
        let disp_extra = i18n::tr_dyn(extra);
        bullet_lines.push(wrap_lines(
            text,
            &disp_extra,
            inner_w - px(16, scale),
            lpx,
            scale,
            FontRole::UiRegular,
        ));
    }

    let total_bullets: i32 = bullet_lines.iter().map(|v| v.len() as i32).sum();
    let typed_h = if plan.typed {
        lh + px(6, scale) + px(28, scale) + px(12, scale)
    } else {
        0
    };
    let h = (band_h
        + pad * 2
        + img_wrapped.len() as i32 * lh
        + px(8, scale)
        + lh
        + total_bullets * lh
        + px(10, scale)
        + typed_h
        + px(36, scale))
    .clamp(px(210, scale), px(540, scale)) as u32;

    let Some((zwin, mut surf)) =
        create_modal_window(conn, screen_num, parent, i18n::tr("Write Image"), w, h)
    else {
        return false;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut typed = String::new();
    let mut hover: Option<u8> = None; // 1 = ok, 2 = cancel

    let ok_lbl = i18n::tr("Erase and Write");
    let cancel_lbl = i18n::tr("Cancel");
    let btn_h = px(27, scale);
    let btn_y = h as i32 - pad - btn_h;
    let cancel_w = (text.layout_line(cancel_lbl, 12.0, scale, FontRole::UiBold).width_phys + px(26, scale))
        .max(px(82, scale));
    let ok_w = (text.layout_line(ok_lbl, 12.0, scale, FontRole::UiRegular).width_phys + px(26, scale))
        .max(px(116, scale));
    let cancel_r = Rect::new(w as i32 - pad - cancel_w, btn_y, cancel_w, btn_h);
    let ok_r = Rect::new(cancel_r.x - px(8, scale) - ok_w, btn_y, ok_w, btn_h);

    let render = |surf: &mut ShmSurface,
                  text: &mut TextEngine,
                  typed: &str,
                  hover: Option<u8>| {
        let matches = !plan.typed || typed == plan.confirm_word;
        surf.clear(pal.danger_body);

        // Red danger header band
        surf.fill_rect(0, 0, w as i32, band_h, pal.danger_band);
        let ic_sz = px(32, scale);
        draw_warning_triangle(surf, pad, (band_h - ic_sz) / 2, ic_sz);
        let lm_b = text.layout_line("A", lpx, scale, FontRole::UiBold);
        let lm_r = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        let htx = pad + ic_sz + px(12, scale);
        let head_q = if i18n::current_locale() == "en" {
            plan.question.clone()
        } else {
            format!(
                "{}: {} ({})",
                ok_lbl,
                plan.disk.display_model(),
                format_gb(plan.disk.size)
            )
        };
        surf.draw_text(
            text,
            htx,
            px(11, scale) + lm_b.ascent_phys,
            w as i32 - pad,
            &head_q,
            lpx,
            scale,
            FontRole::UiBold,
            pal.danger_text,
        );
        let sub = if i18n::current_locale() == "en" {
            format!("{}, {}. This cannot be undone.", plan.disk.name(), plan.disk.device_type())
        } else {
            format!(
                "{}, {}. {}",
                plan.disk.name(),
                plan.disk.device_type(),
                i18n::tr("This action cannot be undone.")
            )
        };
        surf.draw_text(
            text,
            htx,
            px(31, scale) + lm_r.ascent_phys,
            w as i32 - pad,
            &sub,
            lpx,
            scale,
            FontRole::UiRegular,
            pal.danger_sub,
        );

        let mut y = band_h + pad;
        for ln in &img_wrapped {
            surf.draw_text(
                text,
                pad,
                y + lm_r.ascent_phys,
                w as i32 - pad,
                ln,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            y += lh;
        }
        y += px(6, scale);

        surf.draw_text(
            text,
            pad,
            y + lm_b.ascent_phys,
            w as i32 - pad,
            i18n::tr("Erased:"),
            lpx,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        y += lh;

        for b in &bullet_lines {
            for (bi, ln) in b.iter().enumerate() {
                if bi == 0 {
                    surf.draw_text(
                        text,
                        pad + px(4, scale),
                        y + lm_r.ascent_phys,
                        pad + px(16, scale),
                        "\u{2022}",
                        lpx,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
                surf.draw_text(
                    text,
                    pad + px(16, scale),
                    y + lm_r.ascent_phys,
                    w as i32 - pad,
                    ln,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                y += lh;
            }
        }
        y += px(8, scale);

        if plan.typed {
            let prompt = if i18n::current_locale() == "en" {
                format!(
                    "This drive is larger than 64 GB. To continue, type {} below:",
                    plan.confirm_word
                )
            } else {
                format!(
                    "(> 64 {}) {}{}{}",
                    i18n::tr("GB"),
                    i18n::tr("To continue, type "),
                    plan.confirm_word,
                    i18n::tr(" below:")
                )
            };
            surf.draw_text(
                text,
                pad,
                y + lm_r.ascent_phys,
                w as i32 - pad,
                &prompt,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            y += lh + px(4, scale);
            let fr = Rect::new(pad, y, inner_w, px(28, scale));
            fill_rounded_rect(surf, fr, px(8, scale), pal.field_bg);
            stroke_rounded_rect(surf, fr, px(8, scale), one, pal.accent);
            let fty = text.optical_baseline_y(fr.y, fr.h, lpx, scale, FontRole::UiRegular);
            if typed.is_empty() {
                surf.draw_text(
                    text,
                    fr.x + px(6, scale),
                    fty,
                    fr.right() - px(6, scale),
                    &plan.confirm_word,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.disabled_text,
                );
            } else {
                surf.draw_text(
                    text,
                    fr.x + px(6, scale),
                    fty,
                    fr.right() - px(6, scale),
                    typed,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.field_text,
                );
            }
            let tw = text.layout_line(typed, lpx, scale, FontRole::UiRegular).width_phys;
            let cx = (fr.x + px(6, scale) + tw + one).min(fr.right() - px(4, scale));
            surf.fill_rect(cx, fr.y + px(4, scale), one, fr.h - px(8, scale), pal.text);
        }

        draw_button(
            surf,
            text,
            ok_r,
            ok_lbl,
            matches,
            hover == Some(1),
            false,
            true,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            cancel_r,
            cancel_lbl,
            true,
            hover == Some(2),
            true,
            false,
            scale,
            pal,
        );

        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, &typed, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => {
                    render(&mut surf, text, &typed, hover);
                }
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let x = m.event_x as i32;
                    let y = m.event_y as i32;
                    let h2 = if ok_r.contains(x, y) {
                        Some(1)
                    } else if cancel_r.contains(x, y) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, &typed, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    let matches = !plan.typed || typed == plan.confirm_word;
                    if ok_r.contains(x, y) && matches {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return true;
                    }
                    if cancel_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ks = apply_shift_ascii(pkeys.group0_keysym(k.detail), shift);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        // Cancel is default! Never confirm on Enter.
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                    if plan.typed {
                        if ks == XK_BACKSPACE {
                            typed.pop();
                            render(&mut surf, text, &typed, hover);
                        } else if let Some(ch) = keysym_to_ascii_char(ks) {
                            if typed.len() < 128 {
                                typed.push(ch);
                                render(&mut surf, text, &typed, hover);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_yes_no_modal(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    title: &str,
    message: &str,
    yes_label: &str,
    no_label: &str,
    yes_default: bool,
    warn_icon: bool,
    scale: f32,
    pal: &Palette,
    on_host_expose: &mut dyn FnMut(),
) -> bool {
    let w = px(440, scale) as u32;
    let pad = px(14, scale);
    let lpx = 12.0f32;
    let ic_sz = px(32, scale);
    let lines = wrap_lines(
        text,
        message,
        w as i32 - pad * 2 - ic_sz - px(12, scale),
        lpx,
        scale,
        FontRole::UiRegular,
    );
    let lh = px(17, scale);
    let strip_h = px(48, scale);
    let h = ((lines.len() as i32 * lh).max(ic_sz) + pad * 2 + px(22, scale) + strip_h)
        .clamp(px(150, scale), px(320, scale)) as u32;

    let Some((zwin, mut surf)) = create_modal_window(conn, screen_num, parent, title, w, h) else {
        return false;
    };
    let depth = conn.setup().roots[screen_num].root_depth;
    let pkeys = PhysicalKeys::from_connection(conn);
    let one = px(1, scale).max(1);

    let btn_h = px(28, scale);
    let btn_y = h as i32 - strip_h + (strip_h - btn_h) / 2;
    let no_w = (text
        .layout_line(no_label, lpx, scale, FontRole::UiRegular)
        .width_phys
        + px(24, scale))
    .max(px(80, scale));
    let yes_w = (text
        .layout_line(yes_label, lpx, scale, FontRole::UiRegular)
        .width_phys
        + px(24, scale))
    .max(px(80, scale));
    let no_r = Rect::new(w as i32 - pad - no_w, btn_y, no_w, btn_h);
    let yes_r = Rect::new(no_r.x - px(8, scale) - yes_w, btn_y, yes_w, btn_h);
    let mut hover: Option<u8> = None;

    let render = |surf: &mut ShmSurface, text: &mut TextEngine, hover: Option<u8>| {
        surf.clear(pal.window);
        let card_r = Rect::new(
            px(12, scale),
            px(12, scale),
            w as i32 - px(24, scale),
            h as i32 - strip_h - px(24, scale),
        );
        draw_card(surf, card_r.x, card_r.y, card_r.w, card_r.h, scale, &pal.tok);
        let cx = card_r.x + px(14, scale);
        let cy = card_r.y + px(14, scale);
        if warn_icon {
            draw_warning_triangle(surf, cx, cy, ic_sz);
        } else {
            dialogs::draw_nfua_logo_3x3(surf, cx, cy, ic_sz);
        }
        let lm = text.layout_line("A", lpx, scale, FontRole::UiRegular);
        let tx = cx + ic_sz + px(12, scale);
        let mut ty = cy;
        for ln in &lines {
            surf.draw_text(
                text,
                tx,
                ty + lm.ascent_phys,
                card_r.right() - px(14, scale),
                ln,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            ty += lh;
        }
        surf.fill_rect(0, h as i32 - strip_h, w as i32, strip_h, pal.toolbar_bg);
        surf.fill_rect(0, h as i32 - strip_h, w as i32, one, pal.border);
        draw_button(
            surf,
            text,
            yes_r,
            yes_label,
            true,
            hover == Some(1),
            yes_default,
            warn_icon,
            scale,
            pal,
        );
        draw_button(
            surf,
            text,
            no_r,
            no_label,
            true,
            hover == Some(2),
            !yes_default,
            false,
            scale,
            pal,
        );
        let _ = surf.present(conn, zwin.window, zwin.gc, depth);
        let _ = conn.flush();
    };

    render(&mut surf, text, hover);
    let _ = conn.map_window(zwin.window);
    let _ = conn.set_input_focus(InputFocus::PARENT, zwin.window, x11rb::CURRENT_TIME);
    let _ = surf.present(conn, zwin.window, zwin.gc, depth);
    let _ = conn.flush();

    loop {
        if !wait_x11_event_timeout(conn, MODAL_IDLE_MS) {
            continue;
        }
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::Expose(e) if e.window == zwin.window => render(&mut surf, text, hover),
                Event::Expose(e) if e.window == parent => on_host_expose(),
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    let x = m.event_x as i32;
                    let y = m.event_y as i32;
                    let h2 = if yes_r.contains(x, y) {
                        Some(1)
                    } else if no_r.contains(x, y) {
                        Some(2)
                    } else {
                        None
                    };
                    if h2 != hover {
                        hover = h2;
                        render(&mut surf, text, hover);
                    }
                }
                Event::ButtonRelease(b) if b.event == zwin.window && b.detail == 1 => {
                    let x = b.event_x as i32;
                    let y = b.event_y as i32;
                    if yes_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return true;
                    }
                    if no_r.contains(x, y) {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ks = pkeys.group0_keysym(k.detail);
                    if ks == XK_ESCAPE {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return false;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        destroy_modal(conn, &zwin, &mut surf, on_host_expose);
                        return yes_default;
                    }
                }
                _ => {}
            }
        }
    }
}

fn apply_shift_ascii(ks: u32, shift: bool) -> u32 {
    if !shift {
        return ks;
    }
    match ks {
        0x61..=0x7a => ks - 32,
        0x30 => b')' as u32,
        0x31 => b'!' as u32,
        0x32 => b'@' as u32,
        0x33 => b'#' as u32,
        0x34 => b'$' as u32,
        0x35 => b'%' as u32,
        0x36 => b'^' as u32,
        0x37 => b'&' as u32,
        0x38 => b'*' as u32,
        0x39 => b'(' as u32,
        0x2d => b'_' as u32,
        0x3d => b'+' as u32,
        0x5b => b'{' as u32,
        0x5d => b'}' as u32,
        0x5c => b'|' as u32,
        0x3b => b':' as u32,
        0x27 => b'"' as u32,
        0x2c => b'<' as u32,
        0x2e => b'>' as u32,
        0x2f => b'?' as u32,
        0x60 => b'~' as u32,
        _ => ks,
    }
}

fn show_about_usbwriter(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    on_host_expose: &mut dyn FnMut(),
) {
    let info = AboutInfo {
        app_name: i18n::tr(WRITER_TITLE),
        version: "0.1.0",
        summary: i18n::tr("Write hybrid ISOs and raw disk images (.iso, .img, .raw, .xz, .gz, .bz2, .zst) safely to removable USB flash drives with live MB/s progress and SHA-256 verification."),
        bullets: &[
            i18n::tr("Strictly filters to removable USB/SD drives; internal and running-system disks are never offered"),
            i18n::tr("Red danger confirmation with typed drive-model confirmation for drives larger than 64 GB"),
            i18n::tr("Uses UDisks2 Block.OpenForRestore / OpenForBackup with polkit authorization (never dd or sudo)"),
            i18n::tr("On-demand SHA-256 checksum display and post-write read-back byte verification"),
        ],
        shortcuts: &[
            ("F5", i18n::tr("Refresh removable USB drives")),
            ("Ctrl+V", i18n::tr("Paste image file path")),
            ("Ctrl+C", i18n::tr("Copy SHA-256 or image path")),
            ("F1", i18n::tr("About USB Image Writer")),
            ("Esc", i18n::tr("Close window")),
        ],
        footer: i18n::tr("NFUA OS USB Image Writer (nfua-usbwriter)"),
    };
    dialogs::show_about_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        &info,
        on_host_expose,
    );
}

fn text_mode_for(s: FontSmoothing) -> TextMode {
    if s.is_smooth() {
        TextMode::Smooth
    } else {
        TextMode::HardPixel
    }
}

/// Run the standalone USB Image Writer 200% HiDPI X11 window (entry point for
/// `nfua-usbwriter`, `nfua-diskmgmt --write-image`, and `nfua-diskmgmt --write-iso`).
pub fn run_usbwriter_gui(opts: WriterLaunchOpts) -> i32 {
    i18n::reload_active_locale();
    let sock = writer_socket_path();
    let use_single_instance = !opts.standalone && opts.shot_path.is_none();

    if use_single_instance {
        let img = opts.image.as_deref().unwrap_or("");
        let to = opts.to_disk.as_deref().unwrap_or("");
        let line = format!("IMAGE\t{img}\t{to}");
        if let ipc::AskResult::Reply(rep) = ipc::ask(&sock, &line, Duration::from_secs(3)) {
            if let Some(err_msg) = rep.strip_prefix("ERR ") {
                eprintln!("{WRITER_APP}: {err_msg}");
                return cli::REFUSED;
            }
            return cli::OK;
        }
    }

    let _lock = if use_single_instance {
        match ipc::InstanceLock::acquire_app(WRITER_APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let img = opts.image.as_deref().unwrap_or("");
                let to = opts.to_disk.as_deref().unwrap_or("");
                let line = format!("IMAGE\t{img}\t{to}");
                if ipc::hand_over(&sock, &line, Duration::from_secs(5), Duration::from_secs(3))
                    .is_some()
                {
                    return cli::OK;
                }
                return cli::REFUSED;
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let (conn, screen_num) = match x11rb::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{WRITER_APP}: cannot open X11 display: {e}");
            return cli::REFUSED;
        }
    };
    let screen = &conn.setup().roots[screen_num];
    let depth = screen.root_depth;
    let geom_store = WindowGeomStore::for_app(WRITER_APP).ok();
    let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
    let place_hint = geom_store
        .as_ref()
        .and_then(|s| s.load("main", fallback_scale))
        .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);

    let (mut theme_snap, mut pal) = load_palette(opts.theme_override);
    let mut text = match TextEngine::new(None) {
        Some(mut t) => {
            t.set_mode(text_mode_for(theme_snap.font_smoothing));
            t
        }
        None => {
            eprintln!("{WRITER_APP}: failed to initialize FreeType text engine");
            return cli::REFUSED;
        }
    };
    let mut icon_loader = IconLoader::new();
    let pkeys = PhysicalKeys::from_connection(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn).ok();
    let mut xdnd = XdndTarget::new(&conn).ok();

    let src = Source::from_env();
    let mut st = WriterState::new();
    st.refresh_drives(&src, opts.to_disk.as_deref());
    if let Some(ref img) = opts.image {
        st.set_image(img);
    }

    let default_w = px(580, scale) as u32;
    let default_h = px(500, scale) as u32;
    let min_w = px(520, scale) as u32;
    let min_h = px(475, scale) as u32;

    let g = geom_store
        .as_ref()
        .and_then(|s| s.load("main", scale))
        .unwrap_or_else(|| SavedGeom::new(140, 120, default_w, default_h, false, scale));
    let (init_x, init_y, init_w, init_h) =
        window_geom::clamp_client_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h);

    let zwin = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        init_x,
        init_y,
        init_w,
        init_h,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::FOCUS_CHANGE
            | EventMask::LEAVE_WINDOW,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{WRITER_APP}: failed to create X11 window: {e}");
            return cli::REFUSED;
        }
    };

    window_geom::set_window_title(&conn, zwin.window, i18n::tr(WRITER_TITLE));
    window_geom::set_wm_class(&conn, zwin.window, WRITER_APP, WRITER_APP);
    let mut win_scale = WindowScale::attach(&conn, zwin.root, zwin.window, scale);
    if let Some(ref xd) = xdnd {
        let _ = xd.advertise(&conn, zwin.window);
    }

    let mut cur_w = init_w;
    let mut cur_h = init_h;
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, cur_w, cur_h);
    let mut hits = render_writer_window(&mut surf, &mut text, &st, scale, &pal);

    // Optional offline `--shot PATH` fast path (supports `--shot-modal writing`)
    if let Some(ref shot_path) = opts.shot_path {
        if opts.shot_modal.as_deref() == Some("writing") {
            st.writing = true;
            st.progress_frac = 0.42;
            st.status_text = i18n::tr("Writing 1.68 GB of 4.00 GB \u{00b7} 31.2 MB/s \u{00b7} 1 min 14 s left").into();
            let _ = render_writer_window(&mut surf, &mut text, &st, scale, &pal);
        }
        if let Some(parent) = shot_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = surf.save_png(shot_path);
        cursors.release(&conn);
        surf.release(&conn);
        let _ = conn.destroy_window(zwin.window);
        let _ = conn.free_gc(zwin.gc);
        let _ = conn.flush();
        return cli::OK;
    }

    let _ = conn.map_window(zwin.window);
    let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
    let _ = conn.sync();

    let mut server = LineServer::bind(&sock).ok().flatten();
    let (tx, rx) = mpsc::channel::<WorkerEvent>();
    let mut cancel_flag: Option<Arc<AtomicBool>> = None;
    let mut browsing = false;
    let mut ejecting = false;
    let mut last_theme_check = Instant::now();
    let mut quit_requested = false;

    while !quit_requested {
        let x11_fd = conn.stream().as_raw_fd();
        let mut pfds = vec![libc::pollfd {
            fd: x11_fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        // Worker threads report through a channel, so poll fast only while one runs; idle
        // ticks just pace the theme check.
        let timeout_ms = if st.writing || st.hashing || browsing || ejecting {
            40
        } else {
            800
        };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }

        let mut need_repaint = false;

        // Live theme / font-smoothing watch
        if last_theme_check.elapsed() >= Duration::from_millis(800) {
            last_theme_check = Instant::now();
            let (new_snap, new_pal) = load_palette(opts.theme_override);
            if new_snap != theme_snap {
                theme_snap = new_snap;
                pal = new_pal;
                text.set_mode(text_mode_for(theme_snap.font_smoothing));
                need_repaint = true;
            }
        }

        // Drain worker channel messages
        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerEvent::Hashed { path, digest } => {
                    st.hashing = false;
                    if st.image_info.as_ref().map(|i| i.path.as_str()) == Some(path.as_str()) {
                        st.sha_text = digest;
                    }
                    need_repaint = true;
                }
                WorkerEvent::Browsed(picked) => {
                    browsing = false;
                    if let Some(p) = picked {
                        st.set_image(&p);
                    }
                    need_repaint = true;
                }
                WorkerEvent::Progress {
                    phase,
                    done,
                    total,
                    secs,
                } => {
                    st.phase = phase.clone();
                    if phase == "unmount" {
                        st.status_text = i18n::tr("Unmounting...").into();
                    } else {
                        if total > 0 {
                            st.progress_frac = (done as f64 / total as f64).clamp(0.0, 1.0);
                        }
                        let verb = match phase.as_str() {
                            "write" => i18n::tr("Writing"),
                            "flush" => i18n::tr("Finishing the write (flushing)"),
                            "verify" => i18n::tr("Verifying"),
                            other => other,
                        };
                        let mut bits = if phase == "flush" {
                            vec![format!("{verb}...")]
                        } else if i18n::current_locale() == "en" {
                            vec![format!("{verb} {} of {}", format_gb(done), format_gb(total))]
                        } else {
                            vec![format!("{verb}: {} / {}", format_gb(done), format_gb(total))]
                        };
                        let rt = rate_text(done, secs);
                        if !rt.is_empty() {
                            bits.push(rt);
                        }
                        let lt = left_text(done, total, secs);
                        if !lt.is_empty() {
                            bits.push(lt);
                        }
                        st.status_text = bits.join(" \u{00b7} ");
                    }
                    need_repaint = true;
                }
                WorkerEvent::WriteFinished(res) => {
                    st.writing = false;
                    cancel_flag = None;
                    st.status_text = i18n::tr_dyn(&res.message).into_owned();
                    if res.ok {
                        st.progress_frac = 1.0;
                    }
                    let written_dev = st.last_plan.as_ref().map(|p| p.device.clone());
                    st.last_result = Some(res.clone());
                    st.refresh_drives(&src, written_dev.as_deref());
                    st.can_eject = res.ok && st.selected_drive.is_some();

                    // Paint finished bar before modal prompt
                    hits = render_writer_window(&mut surf, &mut text, &st, scale, &pal);
                    let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                    let _ = conn.flush();

                    if res.ok {
                        if st.eject_after {
                            if let Some(dev) = written_dev.or_else(|| st.selected_drive.clone()) {
                                st.can_eject = false;
                                st.status_text = i18n::tr("Ejecting...").into();
                                ejecting = true;
                                let tx2 = tx.clone();
                                let src2 = src.clone();
                                thread::spawn(move || {
                                    let (ok, msg) = match eject_drive(&dev, &src2) {
                                        Ok(m) => (true, m),
                                        Err(e) => (false, e),
                                    };
                                    let _ = tx2.send(WorkerEvent::Ejected { ok, msg });
                                });
                            }
                        } else {
                            let mut repaint_cb = || {
                                let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                                let _ = conn.flush();
                            };
                            let prompt = if i18n::current_locale() == "en" {
                                format!(
                                    "{}\n\nEject the drive now?\nSafely unmounts partitions so you can unplug the drive.",
                                    res.message
                                )
                            } else {
                                format!("{}\n\n{}?", i18n::tr_dyn(&res.message), i18n::tr("Eject"))
                            };
                            if show_yes_no_modal(
                                &conn,
                                screen_num,
                                zwin.window,
                                &mut text,
                                i18n::tr(WRITER_TITLE),
                                &prompt,
                                i18n::tr("Eject"),
                                i18n::tr("Not now"),
                                true,
                                false,
                                scale,
                                &pal,
                                &mut repaint_cb,
                            ) {
                                if let Some(dev) = written_dev.or_else(|| st.selected_drive.clone()) {
                                    st.can_eject = false;
                                    st.status_text = i18n::tr("Ejecting...").into();
                                    ejecting = true;
                                    let tx2 = tx.clone();
                                    let src2 = src.clone();
                                    thread::spawn(move || {
                                        let (ok, msg) = match eject_drive(&dev, &src2) {
                                            Ok(m) => (true, m),
                                            Err(e) => (false, e),
                                        };
                                        let _ = tx2.send(WorkerEvent::Ejected { ok, msg });
                                    });
                                }
                            }
                        }
                    } else if !(res.cancelled && !res.unusable) {
                        let mut repaint_cb = || {
                            let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                            let _ = conn.flush();
                        };
                        show_message_modal(
                            &conn,
                            screen_num,
                            zwin.window,
                            &mut text,
                            "Write Image",
                            &res.message,
                            None,
                            true,
                            scale,
                            &pal,
                            &mut repaint_cb,
                        );
                    }
                    need_repaint = true;
                }
                WorkerEvent::Ejected { ok, msg } => {
                    ejecting = false;
                    st.status_text = i18n::tr_dyn(&msg).into_owned();
                    if !ok {
                        let mut repaint_cb = || {
                            let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                            let _ = conn.flush();
                        };
                        show_message_modal(
                            &conn,
                            screen_num,
                            zwin.window,
                            &mut text,
                            i18n::tr("Eject"),
                            &msg,
                            None,
                            true,
                            scale,
                            &pal,
                            &mut repaint_cb,
                        );
                    }
                    st.refresh_drives(&src, None);
                    st.can_eject = false;
                    need_repaint = true;
                }
            }
        }

        // Poll Unix IPC socket (`IMAGE\t<img>\t<dev>`, `STATUS`, `PING`, `SHOW`, `QUIT`)
        let mut pending_raise = false;
        let mut pending_image: Option<(String, String)> = None;
        if let Some(ref mut srv) = server {
            let status_str = serde_json::to_string(&st.status_json(true)).unwrap_or_else(|_| "{}".into());
            let busy = st.writing;
            srv.poll_once(|line, _pid| {
                if let Some(rest) = line.strip_prefix("IMAGE\t") {
                    pending_raise = true;
                    if busy {
                        return Some("ERR busy writing".into());
                    }
                    let mut parts = rest.splitn(2, '\t');
                    let img = parts.next().unwrap_or("").to_string();
                    let dev = parts.next().unwrap_or("").to_string();
                    pending_image = Some((img, dev));
                    return Some("OK".into());
                }
                if line == "STATUS" {
                    return Some(status_str.clone());
                }
                if line == "PING" {
                    return Some("PONG".into());
                }
                if line == "SHOW" {
                    pending_raise = true;
                    return Some("OK".into());
                }
                if line == "QUIT" {
                    if !busy {
                        quit_requested = true;
                    }
                    return Some("OK".into());
                }
                Some("ERR unknown command".into())
            });
        }
        if pending_raise {
            window_geom::raise_and_activate(&conn, screen.root, zwin.window);
        }
        if let Some((img, dev)) = pending_image {
            if !img.is_empty() {
                st.set_image(&img);
            }
            if !dev.is_empty() {
                st.refresh_drives(&src, Some(&dev));
            }
            need_repaint = true;
        }

        // Poll X11 events (coalescing MotionNotify)
        let mut last_motion: Option<(i32, i32)> = None;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale = ch.new;
                icon_loader.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                let min_w = px(520, scale) as u32;
                let min_h = px(475, scale) as u32;
                let mut hints = [0u32; 18];
                hints[0] = 1 << 4; // PMinSize
                hints[5] = min_w;
                hints[6] = min_h;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    zwin.window,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                st.hover = WriterHit::None;
                need_repaint = true;
            }
            match ev {
                Event::Expose(e) if e.window == zwin.window && e.count == 0 => {
                    need_repaint = true;
                }
                Event::ConfigureNotify(c) if c.window == zwin.window => {
                    let nw = (c.width as u32).max(1);
                    let nh = (c.height as u32).max(1);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, cur_w, cur_h);
                        need_repaint = true;
                    }
                }
                Event::FocusIn(f) if f.event == zwin.window => {
                    if !st.writing {
                        st.refresh_drives(&src, None);
                        need_repaint = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == zwin.window => {
                    if st.hover != WriterHit::None {
                        st.hover = WriterHit::None;
                        need_repaint = true;
                    }
                }
                Event::ClientMessage(cm) if cm.window == zwin.window => {
                    if cm.data.as_data32()[0] == zwin.wm_delete_window {
                        if st.writing {
                            let mut repaint_cb = || {
                                let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                                let _ = conn.flush();
                            };
                            let msg = if i18n::current_locale() == "en" {
                                format!("Stop writing? {NOT_USABLE}")
                            } else {
                                format!("{}? {}", i18n::tr("Stop"), i18n::tr(NOT_USABLE))
                            };
                            if show_yes_no_modal(
                                &conn,
                                screen_num,
                                zwin.window,
                                &mut text,
                                i18n::tr(WRITER_TITLE),
                                &msg,
                                i18n::tr("Stop"),
                                i18n::tr("Keep writing"),
                                false,
                                true,
                                scale,
                                &pal,
                                &mut repaint_cb,
                            ) {
                                if let Some(ref cf) = cancel_flag {
                                    cf.store(true, Ordering::Relaxed);
                                    st.status_text = i18n::tr("Stopping...").into();
                                    need_repaint = true;
                                }
                            }
                        } else {
                            quit_requested = true;
                        }
                    } else if let Some(ref mut xd) = xdnd {
                        match xd.handle_client_message(&conn, zwin.window, &cm) {
                            XdndEvent::Hover { .. } => {
                                if !st.xdnd_hover {
                                    st.xdnd_hover = true;
                                    need_repaint = true;
                                }
                            }
                            XdndEvent::Leave | XdndEvent::DropRequested => {
                                if st.xdnd_hover {
                                    st.xdnd_hover = false;
                                    need_repaint = true;
                                }
                            }
                            XdndEvent::None => {}
                        }
                    }
                }
                Event::SelectionNotify(sn) if sn.requestor == zwin.window => {
                    if let Some(ref mut xd) = xdnd {
                        if let Some(paths) = xd.handle_selection_notify(&conn, zwin.window, &sn) {
                            st.xdnd_hover = false;
                            if let Some(first) = paths.first() {
                                st.set_image(&first.to_string_lossy());
                            }
                            need_repaint = true;
                        }
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref mut cl) = clip {
                        cl.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut cl) = clip {
                        cl.handle_selection_clear(&ev);
                    }
                }
                Event::MotionNotify(m) if m.event == zwin.window => {
                    last_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                Event::ButtonPress(b) if b.event == zwin.window && b.detail == 1 => {
                    let hit = hits.hit(b.event_x as i32, b.event_y as i32);
                    let new_focus = hit == WriterHit::PathField && !st.writing;
                    if new_focus != st.focus_path {
                        st.focus_path = new_focus;
                        need_repaint = true;
                    }
                    match hit {
                        WriterHit::BrowseBtn if !st.writing && !browsing => {
                            browsing = true;
                            let start_dir = Path::new(&st.path_text)
                                .parent()
                                .map(|p| p.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            let tx2 = tx.clone();
                            thread::spawn(move || {
                                let picked = browse_for_image(&start_dir);
                                let _ = tx2.send(WorkerEvent::Browsed(picked));
                            });
                        }
                        WriterHit::ShaBtn if !st.hashing => {
                            if let Some(ref info) = st.image_info {
                                st.hashing = true;
                                st.sha_text = i18n::tr("Calculating...").into();
                                let p = info.path.clone();
                                let tx2 = tx.clone();
                                thread::spawn(move || {
                                    let digest = match sha256_file(Path::new(&p), None) {
                                        Ok(Some(h)) => h,
                                        Ok(None) => String::new(),
                                        Err(e) => format!("error: {e}"),
                                    };
                                    let _ = tx2.send(WorkerEvent::Hashed { path: p, digest });
                                });
                                need_repaint = true;
                            }
                        }
                        WriterHit::DriveCombo if !st.writing => {
                            let mut items = Vec::new();
                            let has_ok = st.drives.iter().any(|d| d.why_disabled.is_none());
                            if !has_ok {
                                items.push(
                                    MenuItem::action(
                                        "",
                                        i18n::tr("No USB drive found: plug one in, then Refresh"),
                                    )
                                    .with_enabled(false),
                                );
                            }
                            for d in &st.drives {
                                let lbl = if let Some(ref why) = d.why_disabled {
                                    format!("{} \u{2014} {}", d.label, i18n::tr_dyn(why))
                                } else {
                                    d.label.clone()
                                };
                                items.push(
                                    MenuItem::action(&d.device, &lbl)
                                        .with_enabled(d.why_disabled.is_none()),
                                );
                            }
                            if let Ok(tr) = conn.translate_coordinates(
                                zwin.window,
                                screen.root,
                                hits.drive_combo.x as i16,
                                hits.drive_combo.bottom() as i16,
                            ) {
                                if let Ok(rep) = tr.reply() {
                                    let mut repaint_cb = || {
                                        let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                                        let _ = conn.flush();
                                    };
                                    if let Some(chosen) = show_context_menu_with_expose(
                                        &conn,
                                        screen_num,
                                        &mut text,
                                        &mut icon_loader,
                                        &items,
                                        rep.dst_x as i32,
                                        rep.dst_y as i32,
                                        scale,
                                        None,
                                        Some(pal.light),
                                        Some(&mut repaint_cb),
                                    ) {
                                        if !chosen.is_empty() {
                                            st.selected_drive = Some(chosen);
                                            st.update_drive_desc();
                                            need_repaint = true;
                                        }
                                    }
                                }
                            }
                        }
                        WriterHit::RefreshBtn if !st.writing => {
                            st.refresh_drives(&src, None);
                            need_repaint = true;
                        }
                        WriterHit::VerifyCheck if !st.writing => {
                            st.verify_after = !st.verify_after;
                            need_repaint = true;
                        }
                        WriterHit::EjectAfterCheck if !st.writing => {
                            st.eject_after = !st.eject_after;
                            need_repaint = true;
                        }
                        WriterHit::StartBtn if st.can_start() => {
                            start_write_flow(
                                &conn,
                                screen_num,
                                zwin.window,
                                depth,
                                &mut surf,
                                &mut text,
                                &mut st,
                                &src,
                                scale,
                                &pal,
                                &tx,
                                &mut cancel_flag,
                            );
                            need_repaint = true;
                        }
                        WriterHit::EjectBtn if st.can_eject && !st.writing => {
                            let dev = st
                                .last_plan
                                .as_ref()
                                .map(|p| p.device.clone())
                                .or_else(|| st.selected_drive.clone());
                            if let Some(dev) = dev {
                                st.can_eject = false;
                                st.status_text = i18n::tr("Ejecting...").into();
                                ejecting = true;
                                let tx2 = tx.clone();
                                let src2 = src.clone();
                                thread::spawn(move || {
                                    let (ok, msg) = match eject_drive(&dev, &src2) {
                                        Ok(m) => (true, m),
                                        Err(e) => (false, e),
                                    };
                                    let _ = tx2.send(WorkerEvent::Ejected { ok, msg });
                                });
                                need_repaint = true;
                            }
                        }
                        WriterHit::CloseBtn => {
                            if st.writing {
                                let mut repaint_cb = || {
                                    let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                                    let _ = conn.flush();
                                };
                                let msg = if i18n::current_locale() == "en" {
                                    format!("Stop writing? {NOT_USABLE}")
                                } else {
                                    format!("{}? {}", i18n::tr("Stop"), i18n::tr(NOT_USABLE))
                                };
                                if show_yes_no_modal(
                                    &conn,
                                    screen_num,
                                    zwin.window,
                                    &mut text,
                                    i18n::tr(WRITER_TITLE),
                                    &msg,
                                    i18n::tr("Stop"),
                                    i18n::tr("Keep writing"),
                                    false,
                                    true,
                                    scale,
                                    &pal,
                                    &mut repaint_cb,
                                ) {
                                    if let Some(ref cf) = cancel_flag {
                                        cf.store(true, Ordering::Relaxed);
                                        st.status_text = i18n::tr("Stopping...").into();
                                        need_repaint = true;
                                    }
                                }
                            } else {
                                quit_requested = true;
                            }
                        }
                        _ => {}
                    }
                }
                Event::KeyPress(k) if k.event == zwin.window => {
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ks = apply_shift_ascii(pkeys.group0_keysym(k.detail), shift);
                    if ks == XK_F1 {
                        let mut repaint_cb = || {
                            let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
                            let _ = conn.flush();
                        };
                        show_about_usbwriter(
                            &conn,
                            screen_num,
                            zwin.window,
                            &mut text,
                            scale,
                            pal.light,
                            &mut repaint_cb,
                        );
                        need_repaint = true;
                    } else if ks == XK_F5 && !st.writing {
                        st.refresh_drives(&src, None);
                        need_repaint = true;
                    } else if ctrl && (ks == b'q' as u32 || ks == b'Q' as u32) && !st.writing {
                        quit_requested = true;
                    } else if ctrl && (ks == b'c' as u32 || ks == b'C' as u32) {
                        let copy_text = if !st.sha_text.is_empty() && !st.focus_path {
                            st.sha_text.clone()
                        } else {
                            st.path_text.clone()
                        };
                        if !copy_text.is_empty() {
                            if let Some(ref mut cl) = clip {
                                cl.set_text(&conn, zwin.window, copy_text);
                            }
                        }
                    } else if ctrl && (ks == b'v' as u32 || ks == b'V' as u32) && !st.writing {
                        if let Some(ref mut cl) = clip {
                            if let Some(pasted) = cl.read_text(&conn, zwin.window, false, Duration::from_millis(500)) {
                                let clean = pasted.lines().next().unwrap_or("").trim();
                                if !clean.is_empty() {
                                    st.set_image(clean);
                                    need_repaint = true;
                                }
                            }
                        }
                    } else if ks == XK_ESCAPE && !st.writing {
                        quit_requested = true;
                    } else if st.focus_path && !st.writing {
                        if ks == XK_RETURN || ks == XK_KP_ENTER || ks == XK_TAB {
                            let p = st.path_text.clone();
                            st.set_image(&p);
                            st.focus_path = false;
                            need_repaint = true;
                        } else if ks == XK_BACKSPACE {
                            st.path_text.pop();
                            need_repaint = true;
                        } else if let Some(ch) = keysym_to_ascii_char(ks) {
                            if st.path_text.len() < 1024 {
                                st.path_text.push(ch);
                                need_repaint = true;
                            }
                        }
                    } else if (ks == XK_RETURN || ks == XK_KP_ENTER) && st.can_start() {
                        start_write_flow(
                            &conn,
                            screen_num,
                            zwin.window,
                            depth,
                            &mut surf,
                            &mut text,
                            &mut st,
                            &src,
                            scale,
                            &pal,
                            &tx,
                            &mut cancel_flag,
                        );
                        need_repaint = true;
                    } else if ks == XK_SPACE && !st.writing {
                        st.verify_after = !st.verify_after;
                        need_repaint = true;
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = last_motion {
            let h2 = hits.hit(mx, my);
            let want_cursor = match h2 {
                WriterHit::PathField if !st.writing => CursorKind::Text,
                WriterHit::BrowseBtn
                | WriterHit::ShaBtn
                | WriterHit::DriveCombo
                | WriterHit::RefreshBtn
                | WriterHit::VerifyCheck
                | WriterHit::EjectAfterCheck
                | WriterHit::StartBtn
                | WriterHit::EjectBtn
                | WriterHit::CloseBtn => CursorKind::Pointer,
                _ => CursorKind::Arrow,
            };
            cursors.set(&conn, zwin.window, want_cursor);
            if h2 != st.hover {
                st.hover = h2;
                need_repaint = true;
            }
        }

        if need_repaint {
            hits = render_writer_window(&mut surf, &mut text, &st, scale, &pal);
            let _ = surf.present(&conn, zwin.window, zwin.gc, depth);
            let _ = conn.flush();
        }
    }

    if let Some(ref store) = geom_store {
        if let Some((ox, oy, ow, oh)) =
            window_geom::query_outer_geometry(&conn, screen.root, zwin.window)
        {
            let max = window_geom::is_maximized(&conn, zwin.window);
            let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, max, scale));
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.unmap_window(zwin.window);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.free_gc(zwin.gc);
    let _ = conn.flush();
    cli::OK
}

#[allow(clippy::too_many_arguments)]
fn start_write_flow(
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut WriterState,
    src: &Source,
    scale: f32,
    pal: &Palette,
    tx: &mpsc::Sender<WorkerEvent>,
    cancel_flag: &mut Option<Arc<AtomicBool>>,
) {
    let Some(ref info) = st.image_info else {
        return;
    };
    let dev = st.selected_drive.clone().unwrap_or_default();
    let mut repaint_cb = || {
        if let Ok(gc) = conn.generate_id() {
            let _ = conn.create_gc(gc, win, &Default::default());
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.free_gc(gc);
            let _ = conn.flush();
        }
    };

    let fresh_lay = match Layout::scan(src, false) {
        Ok(l) => l,
        Err(e) => {
            let err_msg = if i18n::current_locale() == "en" {
                format!("Could not read the disks: {e}")
            } else {
                format!("{}: {e}", i18n::tr("Error"))
            };
            show_message_modal(
                conn,
                screen_num,
                win,
                text,
                "Write Image",
                &err_msg,
                None,
                true,
                scale,
                pal,
                &mut repaint_cb,
            );
            return;
        }
    };

    let plan = match make_write_plan(&fresh_lay, info, &dev, st.verify_after) {
        Ok(p) => p,
        Err(e) => {
            show_message_modal(
                conn,
                screen_num,
                win,
                text,
                "Write Image",
                &e,
                None,
                true,
                scale,
                pal,
                &mut repaint_cb,
            );
            st.refresh_drives(src, None);
            return;
        }
    };

    // Fail-closed automation/harness gate: show dry-run plan instead of writing!
    if let Some(why) = mutation_gate() {
        let det = plan.plan_text();
        show_message_modal(
            conn,
            screen_num,
            win,
            text,
            "Write Image",
            &why,
            Some(&det),
            false,
            scale,
            pal,
            &mut repaint_cb,
        );
        return;
    }

    if !show_confirm_erase(conn, screen_num, win, text, &plan, scale, pal, &mut repaint_cb) {
        st.status_text = i18n::tr("Not written.").into();
        return;
    }

    st.last_plan = Some(plan.clone());
    st.writing = true;
    st.can_eject = false;
    st.last_result = None;
    st.progress_frac = 0.0;
    st.status_text = if !plan.unmounts.is_empty() {
        i18n::tr("Unmounting...").into()
    } else {
        i18n::tr("Waiting for the password prompt...").into()
    };

    let cf = Arc::new(AtomicBool::new(false));
    *cancel_flag = Some(cf.clone());
    let tx2 = tx.clone();
    let src2 = src.clone();
    thread::spawn(move || {
        let res = execute_write(
            &plan,
            &src2,
            |phase, done, total, secs| {
                let _ = tx2.send(WorkerEvent::Progress {
                    phase: phase.to_string(),
                    done,
                    total,
                    secs,
                });
            },
            &cf,
        );
        let _ = tx2.send(WorkerEvent::WriteFinished(res));
    });
}
