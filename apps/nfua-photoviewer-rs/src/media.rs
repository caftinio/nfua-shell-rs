//! Fast image decoding, animated GIF playback, mipmap generation, EXIF/TIFF metadata &
//! lossless rotation, histogram computation, Explorer-sorted folder listing, and Trash/Undo.

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use image::{AnimationDecoder, DynamicImage, GenericImageView, ImageDecoder, ImageFormat, Limits};
use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};

// ---------------------------------------------------------------------------
// Supported extensions & Explorer sort order (1:1 parity with `folder.py`)
// ---------------------------------------------------------------------------

pub const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "pjpeg", "pjp", "png", "apng", "gif", "webp", "avif", "avifs",
    "heic", "heif", "hif", "jxl", "tif", "tiff", "bmp", "dib", "ico", "cur", "icns", "svg", "svgz",
    "tga", "icb", "vda", "vst", "psd", "psb", "pdd", "psdt", "xcf", "kra", "ora", "jp2", "j2k",
    "jpf", "jpx", "jpm", "j2c", "qoi", "exr", "hdr", "pic", "dds", "pcx", "pbm", "pgm", "ppm",
    "pnm", "pam", "pfm", "phm", "xbm", "xpm", "sgi", "rgb", "rgba", "bw", "ras", "sun", "iff",
    "ilbm", "lbm", "pxr", "sct", "wbmp", "mng", "eps", "epsf", "epsi", "ani", "im", "msp", "dcx",
    "fli", "flc", "blp", "ftc", "ftu", "gbr", "mpo", "wal", "spider", "fits", "fit", "dpx", "cin",
    "xwd",
];

pub const RAW_EXTS: &[&str] = &[
    "3fr", "ari", "arw", "bay", "braw", "cap", "cr2", "cr3", "crw", "cs1", "dcr", "dcs", "dng",
    "drf", "eip", "erf", "fff", "gpr", "iiq", "k25", "kdc", "mdc", "mef", "mos", "mrw", "nef",
    "nrw", "obm", "orf", "pef", "ptx", "pxn", "r3d", "raf", "raw", "rw2", "rwl", "rwz", "sr2",
    "srf", "srw", "sti", "x3f",
];

pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "3gp", "3g2", "ts", "mts", "m2ts", "wmv", "mpg",
    "mpeg", "ogv", "flv",
];

const MAX_EXTERNAL_PNG_BYTES: usize = 128 * 1024 * 1024;
const MAX_IMAGE_FILE_BYTES: usize = 512 * 1024 * 1024;
const MAX_GIF_BYTES: usize = 512 * 1024 * 1024;
const MAX_GIF_FRAMES: usize = 2048;
const MAX_GIF_DIM: u32 = 16_384;
const MAX_IMAGE_DIM: u32 = 32_768;
const MAX_SVGZ_BYTES: usize = 16 * 1024 * 1024;
const MAX_VIDEO_PROBE_BYTES: usize = 16 * 1024 * 1024;
const EXTERNAL_CMD_TIMEOUT: Duration = Duration::from_secs(15);

static PV_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn random_hex_64() -> u64 {
    let mut buf = [0u8; 8];
    if let Ok(mut f) = OpenOptions::new().read(true).open("/dev/urandom") {
        if f.read_exact(&mut buf).is_ok() {
            return u64::from_ne_bytes(buf);
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seq = PV_TMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    nanos ^ (seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)) ^ ((std::process::id() as u64) << 32)
}

/// Create an exclusive (`O_CREAT | O_EXCL | O_NOFOLLOW`, mode `0600`) temporary file with a
/// random suffix in `dir`.
pub(crate) fn create_unique_temp(
    dir: &Path,
    prefix: &str,
    suffix: &str,
) -> Result<(PathBuf, fs::File), String> {
    let pid = std::process::id();
    for _ in 0..32 {
        let rnd = random_hex_64();
        let cand = dir.join(format!("{prefix}-{pid}-{rnd:016x}{suffix}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&cand)
        {
            Ok(f) => return Ok((cand, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp {}: {e}", cand.display())),
        }
    }
    Err("could not allocate unique temp file".into())
}

/// Why a path the viewer was asked to show cannot be opened as a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unopenable {
    /// Nothing is there.
    NotFound,
    /// A symbolic link whose target is gone (or loops).
    BrokenLink,
    /// A named pipe, socket, device or folder.
    NotRegular,
    NoPermission,
    Other(String),
}

/// Check that `path` is a regular file this user can open, without ever blocking and without
/// opening anything that is not a regular file: the type is looked up first, then the file
/// is opened non-blocking and its type checked again on the descriptor (so a file swapped for
/// a FIFO in between is still caught).
pub(crate) fn check_openable(path: &Path) -> Result<(), Unopenable> {
    use std::io::ErrorKind;
    let classify = |e: std::io::Error| match e.kind() {
        ErrorKind::NotFound => Unopenable::NotFound,
        ErrorKind::PermissionDenied => Unopenable::NoPermission,
        _ if e.raw_os_error() == Some(libc::ELOOP) => Unopenable::BrokenLink,
        _ => Unopenable::Other(e.to_string()),
    };
    let link = fs::symlink_metadata(path).map_err(classify)?;
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if (link.file_type().is_symlink() && e.kind() == ErrorKind::NotFound) || e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(Unopenable::BrokenLink);
        }
        Err(e) => return Err(classify(e)),
    };
    if !meta.file_type().is_file() {
        return Err(Unopenable::NotRegular);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
        .map_err(classify)?;
    match file.metadata() {
        Ok(m) if m.file_type().is_file() => Ok(()),
        Ok(_) => Err(Unopenable::NotRegular),
        Err(e) => Err(classify(e)),
    }
}

/// Open a file non-blockingly (`O_NONBLOCK`), verify it is a regular file, and read at most
/// `max_bytes` bytes (rejecting FIFOs, device nodes like `/dev/zero`, sockets, and oversized inputs).
pub(crate) fn read_regular_capped(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "file too large ({} bytes, max {max_bytes}): {}",
            meta.len(),
            path.display()
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(16 * 1024 * 1024));
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "file exceeded max size ({max_bytes} bytes): {}",
            path.display()
        ));
    }
    Ok(buf)
}

/// Atomically rename `src` to `dst` without overwriting an existing `dst` (`RENAME_NOREPLACE`),
/// using a `create_new` copy only on `EXDEV`.
pub(crate) fn rename_noreplace(src: &Path, dst: &Path) -> Result<(), String> {
    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| "invalid source path".to_string())?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| "invalid destination path".to_string())?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            c_src.as_ptr(),
            libc::AT_FDCWD,
            c_dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EEXIST) {
        return Err("A file with that name is already there.".into());
    }
    if err.raw_os_error() != Some(libc::EXDEV) {
        return Err(err.to_string());
    }
    let src_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(src)
        .map_err(|e| e.to_string())?;
    let src_meta = src_file.metadata().map_err(|e| e.to_string())?;
    if !src_meta.is_file() {
        return Err("source is not a regular file".into());
    }
    let mode = src_meta.permissions().mode() & 0o7777;
    let mut dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "A file with that name is already there.".to_string()
            } else {
                e.to_string()
            }
        })?;
    let mut reader = src_file;
    let copy_res = std::io::copy(&mut reader, &mut dst_file)
        .and_then(|_| dst_file.sync_all())
        .and_then(|_| dst_file.set_permissions(fs::Permissions::from_mode(mode)));
    drop(dst_file);
    if let Err(e) = copy_res {
        let _ = fs::remove_file(dst);
        return Err(e.to_string());
    }
    fs::remove_file(src).map_err(|e| format!("remove moved file: {e}"))?;
    Ok(())
}

/// Run an external command with bounded stdout (`max_bytes`) and wall-clock `timeout`.
fn run_cmd_capped_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    run_cmd_capped_timeout_with_stdin(cmd, Stdio::null(), timeout, max_bytes)
}

fn run_cmd_capped_timeout_with_stdin(
    cmd: &mut Command,
    stdin_cfg: Stdio,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut child = cmd
        .stdin(stdin_cfg)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing stdout pipe".to_string())?;
    let fd = stdout.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    drop(stdout);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("command output exceeded {max_bytes} bytes"));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    drop(stdout);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("command timed out".into());
                }
                let rem_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, 250) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe {
                    let _ = libc::poll(&mut pfd, 1, rem_ms);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                drop(stdout);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("read pipe: {e}"));
            }
        }
    }
    drop(stdout);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                if st.success() {
                    return Ok(out);
                }
                return Err(format!("command exited with {st}"));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("command exit timed out".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait: {e}"));
            }
        }
    }
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

struct BitReader<'a> {
    src: &'a [u8],
    pos: usize,
    bitbuf: u64,
    bitcnt: u8,
}

impl<'a> BitReader<'a> {
    fn new(src: &'a [u8], pos: usize) -> Self {
        Self {
            src,
            pos,
            bitbuf: 0,
            bitcnt: 0,
        }
    }

    fn ensure(&mut self, n: u8) -> Result<(), String> {
        while self.bitcnt < n {
            let b = *self
                .src
                .get(self.pos)
                .ok_or_else(|| "truncated deflate stream".to_string())?;
            self.pos += 1;
            self.bitbuf |= u64::from(b) << self.bitcnt;
            self.bitcnt += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, String> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        let v = (self.bitbuf & ((1u64 << n) - 1)) as u32;
        self.bitbuf >>= n;
        self.bitcnt -= n;
        Ok(v)
    }

    fn align_byte(&mut self) {
        let discard = self.bitcnt & 7;
        self.bitbuf >>= discard;
        self.bitcnt -= discard;
        let whole_bytes = (self.bitcnt / 8) as usize;
        self.pos = self.pos.saturating_sub(whole_bytes);
        self.bitbuf = 0;
        self.bitcnt = 0;
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        self.align_byte();
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "deflate offset overflow".to_string())?;
        let slice = self
            .src
            .get(self.pos..end)
            .ok_or_else(|| "truncated stored deflate block".to_string())?;
        self.pos = end;
        Ok(slice)
    }
}

struct HuffTable {
    count: [i32; 16],
    symbols: Vec<u16>,
}

impl HuffTable {
    fn build(lengths: &[u8]) -> Result<Self, String> {
        let mut count = [0i32; 16];
        for &len in lengths {
            if len > 15 {
                return Err("invalid Huffman length".into());
            }
            count[len as usize] += 1;
        }
        if count[0] as usize == lengths.len() {
            return Ok(Self {
                count,
                symbols: Vec::new(),
            });
        }
        let mut left = 1i32;
        for &c in &count[1..=15] {
            left = (left << 1) - c;
            if left < 0 {
                return Err("oversubscribed Huffman table".into());
            }
        }
        let mut offs = [0i32; 16];
        for len in 1..15 {
            offs[len + 1] = offs[len] + count[len];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let idx = offs[len as usize] as usize;
                offs[len as usize] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Ok(Self { count, symbols })
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=15 {
            code |= br.read_bits(1)? as i32;
            let c = self.count[len];
            if code - c < first {
                return self
                    .symbols
                    .get((index + (code - first)) as usize)
                    .copied()
                    .ok_or_else(|| "Huffman symbol out of bounds".into());
            }
            index += c;
            first = (first + c) << 1;
            code <<= 1;
        }
        Err("invalid Huffman code".into())
    }
}

fn fixed_tables() -> Result<(HuffTable, HuffTable), String> {
    let mut ll = [0u8; 288];
    ll[0..=143].fill(8);
    ll[144..=255].fill(9);
    ll[256..=279].fill(7);
    ll[280..=287].fill(8);
    let dist = [5u8; 32];
    Ok((HuffTable::build(&ll)?, HuffTable::build(&dist)?))
}

fn dynamic_tables(br: &mut BitReader<'_>) -> Result<(HuffTable, HuffTable), String> {
    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let hlit = br.read_bits(5)? as usize + 257;
    let hdist = br.read_bits(5)? as usize + 1;
    let hclen = br.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 || hclen > 19 {
        return Err("invalid dynamic Huffman header".into());
    }
    let mut cl_lens = [0u8; 19];
    for &idx in &CL_ORDER[..hclen] {
        cl_lens[idx] = br.read_bits(3)? as u8;
    }
    let cl_tbl = HuffTable::build(&cl_lens)?;
    let total = hlit + hdist;
    let mut lens = vec![0u8; total];
    let mut i = 0usize;
    while i < total {
        let sym = cl_tbl.decode(br)?;
        match sym {
            0..=15 => {
                lens[i] = sym as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err("invalid repeat code in Huffman lengths".into());
                }
                let prev = lens[i - 1];
                let rep = 3 + br.read_bits(2)? as usize;
                if i + rep > total {
                    return Err("Huffman lengths overflow".into());
                }
                lens[i..i + rep].fill(prev);
                i += rep;
            }
            17 => {
                let rep = 3 + br.read_bits(3)? as usize;
                if i + rep > total {
                    return Err("Huffman lengths overflow".into());
                }
                lens[i..i + rep].fill(0);
                i += rep;
            }
            18 => {
                let rep = 11 + br.read_bits(7)? as usize;
                if i + rep > total {
                    return Err("Huffman lengths overflow".into());
                }
                lens[i..i + rep].fill(0);
                i += rep;
            }
            _ => return Err("invalid code length symbol".into()),
        }
    }
    if lens[256] == 0 {
        return Err("missing end-of-block symbol".into());
    }
    Ok((
        HuffTable::build(&lens[..hlit])?,
        HuffTable::build(&lens[hlit..])?,
    ))
}

/// Decompress gzip (`RFC 1952` + `RFC 1951`) completely in memory with strict `max_out` cap
/// (`<= 16 MiB` for `.svgz` / compressed `.svg`). Never spawns external `gzip` subprocesses.
pub(crate) fn gunzip_capped(src: &[u8], max_out: usize) -> Result<Vec<u8>, String> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < src.len() {
        let hdr_start = pos;
        if pos + 10 > src.len() {
            return Err("truncated gzip header".into());
        }
        if src[pos] != 0x1f || src[pos + 1] != 0x8b || src[pos + 2] != 8 {
            return Err("not a valid gzip stream".into());
        }
        let flg = src[pos + 3];
        if (flg & 0xe0) != 0 {
            return Err("unsupported gzip header flags".into());
        }
        pos += 10;
        if (flg & 0x04) != 0 {
            if pos + 2 > src.len() {
                return Err("truncated gzip FEXTRA".into());
            }
            let xlen = u16::from_le_bytes([src[pos], src[pos + 1]]) as usize;
            pos = pos.checked_add(2 + xlen).ok_or("gzip header overflow")?;
            if pos > src.len() {
                return Err("truncated gzip extra field".into());
            }
        }
        for flag_bit in [0x08u8, 0x10u8] {
            if (flg & flag_bit) != 0 {
                let rel = src[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or_else(|| "unterminated gzip string field".to_string())?;
                pos += rel + 1;
            }
        }
        if (flg & 0x02) != 0 {
            if pos + 2 > src.len() {
                return Err("truncated gzip FHCRC".into());
            }
            let want = u16::from_le_bytes([src[pos], src[pos + 1]]);
            let got = (crc32_ieee(&src[hdr_start..pos]) & 0xffff) as u16;
            if want != got {
                return Err("gzip header CRC mismatch".into());
            }
            pos += 2;
        }

        let member_start = out.len();
        let mut br = BitReader::new(src, pos);
        loop {
            let bfinal = br.read_bits(1)?;
            let btype = br.read_bits(2)?;
            match btype {
                0 => {
                    let hdr = br.read_bytes(4)?;
                    let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                    let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                    if (len as u16) != !nlen {
                        return Err("corrupt stored deflate block".into());
                    }
                    if out.len().saturating_add(len) > max_out {
                        return Err(format!("decompressed data exceeds {max_out} byte cap"));
                    }
                    let raw = br.read_bytes(len)?;
                    out.extend_from_slice(raw);
                }
                1 | 2 => {
                    let (ll_tbl, dist_tbl) = if btype == 1 {
                        fixed_tables()?
                    } else {
                        dynamic_tables(&mut br)?
                    };
                    loop {
                        let sym = ll_tbl.decode(&mut br)?;
                        if sym < 256 {
                            if out.len() >= max_out {
                                return Err(format!("decompressed data exceeds {max_out} byte cap"));
                            }
                            out.push(sym as u8);
                        } else if sym == 256 {
                            break;
                        } else {
                            let lidx = (sym - 257) as usize;
                            if lidx >= LEN_BASE.len() {
                                return Err("invalid deflate length code".into());
                            }
                            let length = LEN_BASE[lidx] as usize
                                + br.read_bits(LEN_EXTRA[lidx])? as usize;
                            let dsym = dist_tbl.decode(&mut br)? as usize;
                            if dsym >= DIST_BASE.len() {
                                return Err("invalid deflate distance code".into());
                            }
                            let dist = DIST_BASE[dsym] as usize
                                + br.read_bits(DIST_EXTRA[dsym])? as usize;
                            if dist == 0 || dist > out.len() - member_start {
                                return Err("invalid deflate back-reference distance".into());
                            }
                            if out.len().saturating_add(length) > max_out {
                                return Err(format!("decompressed data exceeds {max_out} byte cap"));
                            }
                            for _ in 0..length {
                                let b = out[out.len() - dist];
                                out.push(b);
                            }
                        }
                    }
                }
                _ => return Err("reserved deflate block type".into()),
            }
            if bfinal == 1 {
                break;
            }
        }
        br.align_byte();
        pos = br.pos;
        if pos + 8 > src.len() {
            return Err("truncated gzip trailer".into());
        }
        let want_crc = u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]]);
        let want_isize =
            u32::from_le_bytes([src[pos + 4], src[pos + 5], src[pos + 6], src[pos + 7]]);
        pos += 8;
        let member = &out[member_start..];
        if crc32_ieee(member) != want_crc || (member.len() as u32) != want_isize {
            return Err("gzip checksum or size mismatch".into());
        }
    }
    if out.is_empty() {
        return Err("empty gzip stream".into());
    }
    Ok(out)
}

pub fn ext_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn is_supported_image_path(path: &Path) -> bool {
    let e = ext_of(path);
    IMAGE_EXTS.contains(&e.as_str()) || RAW_EXTS.contains(&e.as_str())
}

pub fn is_video_path(path: &Path) -> bool {
    let e = ext_of(path);
    VIDEO_EXTS.contains(&e.as_str())
}

pub fn is_supported_media_path(path: &Path, include_videos: bool) -> bool {
    is_supported_image_path(path) || (include_videos && is_video_path(path))
}

pub fn mime_for_ext(ext: &str) -> (&'static str, &'static str) {
    match ext {
        "jpg" | "jpeg" | "jpe" | "jfif" | "pjpeg" | "pjp" => (i18n::tr("JPEG image"), "image/jpeg"),
        "png" | "apng" => (i18n::tr("PNG image"), "image/png"),
        "gif" => (i18n::tr("GIF image"), "image/gif"),
        "webp" => (i18n::tr("WebP image"), "image/webp"),
        "avif" | "avifs" => (i18n::tr("AVIF image"), "image/avif"),
        "heic" | "heif" | "hif" => (i18n::tr("HEIF image"), "image/heif"),
        "jxl" => (i18n::tr("JPEG XL image"), "image/jxl"),
        "bmp" | "dib" => (i18n::tr("BMP image"), "image/bmp"),
        "ico" | "cur" => (i18n::tr("Icon image"), "image/x-icon"),
        "tif" | "tiff" => (i18n::tr("TIFF image"), "image/tiff"),
        "svg" | "svgz" => (i18n::tr("SVG vector image"), "image/svg+xml"),
        "tga" | "icb" | "vda" | "vst" => (i18n::tr("TGA image"), "image/x-tga"),
        "psd" | "psb" | "pdd" | "psdt" => (i18n::tr("Photoshop image"), "image/vnd.adobe.photoshop"),
        "jp2" | "j2k" | "jpf" | "jpx" | "jpm" | "j2c" => (i18n::tr("JPEG 2000 image"), "image/jp2"),
        "qoi" => (i18n::tr("QOI image"), "image/qoi"),
        "exr" => (i18n::tr("OpenEXR image"), "image/x-exr"),
        "hdr" => (i18n::tr("Radiance HDR image"), "image/vnd.radiance"),
        "dds" => (i18n::tr("DDS texture"), "image/vnd-ms.dds"),
        "ppm" | "pgm" | "pbm" | "pnm" | "pam" => (i18n::tr("PNM image"), "image/x-portable-anymap"),
        "mp4" | "m4v" => (i18n::tr("MP4 video"), "video/mp4"),
        "mov" => (i18n::tr("QuickTime video"), "video/quicktime"),
        "mkv" => (i18n::tr("Matroska video"), "video/x-matroska"),
        "webm" => (i18n::tr("WebM video"), "video/webm"),
        "avi" => (i18n::tr("AVI video"), "video/x-msvideo"),
        "wmv" => (i18n::tr("WMV video"), "video/x-ms-wmv"),
        "flv" => (i18n::tr("Flash video"), "video/x-flv"),
        "ts" | "mts" | "m2ts" => (i18n::tr("MPEG transport stream"), "video/mp2t"),
        "mpg" | "mpeg" => (i18n::tr("MPEG video"), "video/mpeg"),
        "3gp" | "3g2" => (i18n::tr("3GP video"), "video/3gpp"),
        "ogv" => (i18n::tr("Ogg video"), "video/ogg"),
        e if RAW_EXTS.contains(&e) => (i18n::tr("Camera RAW image"), "image/x-raw"),
        _ => (i18n::tr("Media file"), "application/octet-stream"),
    }
}

/// Natural sort key comparing numeric runs numerically (`img2` < `img10`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut i, mut j) = (0usize, 0usize);
    while i < ab.len() && j < bb.len() {
        let ca = ab[i];
        let cb = bb[j];
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let mut ia = i;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let mut jb = j;
            while jb < bb.len() && bb[jb].is_ascii_digit() {
                jb += 1;
            }
            let na: u128 = std::str::from_utf8(&ab[i..ia])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let nb: u128 = std::str::from_utf8(&bb[j..jb])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            match na.cmp(&nb) {
                Ordering::Equal => {
                    if (ia - i) != (jb - j) {
                        return (ia - i).cmp(&(jb - j));
                    }
                }
                ord => return ord,
            }
            i = ia;
            j = jb;
        } else {
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            match la.cmp(&lb) {
                Ordering::Equal => {
                    i += 1;
                    j += 1;
                }
                ord => return ord,
            }
        }
    }
    ab.len().cmp(&bb.len())
}

fn explorer_sort_order(folder: &Path) -> (i64, bool, bool) {
    let path = paths::app_dir(XdgKind::Config, "explorer")
        .map(|d| d.join("config.json"))
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua/explorer/config.json"));
    let data = nfua_common_rs::config::read(&path);
    let mut col = 0i64;
    let mut desc = false;
    if let Some(arr) = data.get("sort").and_then(|v| v.as_array()) {
        if arr.len() >= 2 {
            col = arr[0].as_i64().unwrap_or(0);
            desc = arr[1].as_i64().unwrap_or(0) != 0 || arr[1].as_bool().unwrap_or(false);
        }
    }
    if let Some(folders) = data.get("folders").and_then(|v| v.as_object()) {
        if let Some(st) = folders
            .get(&folder.to_string_lossy().to_string())
            .and_then(|v| v.as_object())
        {
            if let Some(arr) = st.get("sort").and_then(|v| v.as_array()) {
                if arr.len() >= 2 {
                    col = arr[0].as_i64().unwrap_or(col);
                    desc = arr[1].as_i64().unwrap_or(0) != 0 || arr[1].as_bool().unwrap_or(false);
                }
            }
        }
    }
    let show_hidden = data
        .get("show_hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    (col, desc, show_hidden)
}

/// List pictures (and video clips when `include_videos`) in `folder` sorted in Explorer's sort order,
/// keeping `include` even if unusual ext.
pub fn list_folder_images(folder: &Path, include: Option<&Path>, include_videos: bool) -> Vec<PathBuf> {
    let (col, desc, show_hidden) = explorer_sort_order(folder);
    let mut rows: Vec<(String, PathBuf, u64, i64)> = Vec::new();
    let inc_canon = include.and_then(|p| fs::canonicalize(p).ok());

    if let Ok(rd) = fs::read_dir(folder) {
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let is_inc = include.is_some_and(|i| i == path)
                || inc_canon
                    .as_ref()
                    .is_some_and(|ic| fs::canonicalize(&path).ok().as_ref() == Some(ic));
            if !show_hidden && name.starts_with('.') && !is_inc {
                continue;
            }
            if !is_supported_media_path(&path, include_videos) && !is_inc {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            rows.push((name, path, meta.len(), mtime));
        }
    }
    // The picture asked for always has its own place in the list, even when it is missing, a
    // broken link or not a regular file: it then shows its own error instead of a neighbour.
    // Only its name and link are looked at here, never its contents.
    if let Some(inc) = include {
        if !rows.iter().any(|r| r.1 == inc) {
            let name = inc
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let meta = fs::metadata(inc).or_else(|_| fs::symlink_metadata(inc)).ok();
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            rows.push((name, inc.to_path_buf(), size, mtime));
        }
    }
    rows.sort_by(|a, b| {
        let ord = match col {
            1 => a.3.cmp(&b.3).then_with(|| natural_cmp(&a.0, &b.0)),
            2 => ext_of(&a.1)
                .cmp(&ext_of(&b.1))
                .then_with(|| natural_cmp(&a.0, &b.0)),
            3 => a.2.cmp(&b.2).then_with(|| natural_cmp(&a.0, &b.0)),
            _ => natural_cmp(&a.0, &b.0),
        };
        if desc {
            ord.reverse()
        } else {
            ord
        }
    });
    rows.into_iter().map(|r| r.1).collect()
}

// ---------------------------------------------------------------------------
// Image & Mipmap Representation + Animated GIF Frames
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct MipLevel {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone)]
pub struct AnimFrame {
    pub rgba: Vec<u8>,
    pub delay_ms: u32,
}

#[derive(Clone)]
pub struct HistogramData {
    pub r: [u32; 256],
    pub g: [u32; 256],
    pub b: [u32; 256],
    pub l: [u32; 256],
}

#[derive(Clone)]
pub struct DecodedImage {
    pub w: u32,
    pub h: u32,
    /// Straight RGBA8 pixels of the current frame (or static image).
    pub rgba: Vec<u8>,
    /// Precomputed 2x box-averaged mipmaps for smooth zoomed-out rendering.
    pub mips: Vec<MipLevel>,
    pub format_name: String,
    pub bit_depth: String,
    pub has_alpha: bool,
    pub is_svg: bool,
    /// Intrinsic size of a vector picture (SVG `width` × `height`), which is rasterized larger
    /// than that for crisp zooming: Properties / Info must report this, not the raster size.
    pub vector_size: Option<(u32, u32)>,
    /// Animated GIF frames (if > 1).
    pub frames: Vec<AnimFrame>,
    pub cur_frame: usize,
    pub histogram: HistogramData,
}

impl DecodedImage {
    pub fn rebuild_derived(&mut self) {
        self.mips = build_mipmaps(self.w, self.h, &self.rgba);
        self.histogram = compute_histogram(self.w, self.h, &self.rgba);
        self.has_alpha = detect_alpha(&self.rgba);
    }

    /// Picture dimensions shown to the user (the intrinsic size for vector pictures).
    pub fn display_size(&self) -> (u32, u32) {
        self.vector_size.unwrap_or((self.w, self.h))
    }

    pub fn rotate_cw(&mut self) {
        let (nw, nh) = (self.h, self.w);
        self.rgba = rotate_rgba_cw(self.w, self.h, &self.rgba);
        for f in &mut self.frames {
            f.rgba = rotate_rgba_cw(self.w, self.h, &f.rgba);
        }
        self.vector_size = self.vector_size.map(|(w, h)| (h, w));
        self.w = nw;
        self.h = nh;
        self.rebuild_derived();
    }

    pub fn rotate_ccw(&mut self) {
        let (nw, nh) = (self.h, self.w);
        self.rgba = rotate_rgba_ccw(self.w, self.h, &self.rgba);
        for f in &mut self.frames {
            f.rgba = rotate_rgba_ccw(self.w, self.h, &f.rgba);
        }
        self.vector_size = self.vector_size.map(|(w, h)| (h, w));
        self.w = nw;
        self.h = nh;
        self.rebuild_derived();
    }

    pub fn flip_h(&mut self) {
        flip_rgba_h(self.w, self.h, &mut self.rgba);
        for f in &mut self.frames {
            flip_rgba_h(self.w, self.h, &mut f.rgba);
        }
        self.mips = build_mipmaps(self.w, self.h, &self.rgba);
    }

    pub fn flip_v(&mut self) {
        flip_rgba_v(self.w, self.h, &mut self.rgba);
        for f in &mut self.frames {
            flip_rgba_v(self.w, self.h, &mut f.rgba);
        }
        self.mips = build_mipmaps(self.w, self.h, &self.rgba);
    }

    pub fn apply_exif_orientation(&mut self, orient: u16) {
        match orient {
            2 => self.flip_h(),
            3 => {
                self.rotate_cw();
                self.rotate_cw();
            }
            4 => self.flip_v(),
            5 => {
                self.rotate_cw();
                self.flip_h();
            }
            6 => self.rotate_cw(),
            7 => {
                self.rotate_ccw();
                self.flip_h();
            }
            8 => self.rotate_ccw(),
            _ => {}
        }
    }

    /// Select the best mipmap level for display zoom `z` (device px / picture px).
    pub fn pick_source(&self, z: f32) -> (u32, u32, &[u8]) {
        if z < 0.5 && !self.mips.is_empty() && self.frames.len() <= 1 {
            let mut best: Option<&MipLevel> = None;
            for m in &self.mips {
                let s = m.w as f32 / self.w.max(1) as f32;
                if s >= z * 0.95 {
                    best = Some(m);
                } else {
                    break;
                }
            }
            if let Some(m) = best {
                return (m.w, m.h, &m.rgba);
            }
        }
        let rgba = if self.frames.len() > 1 {
            self.frames
                .get(self.cur_frame)
                .map(|f| f.rgba.as_slice())
                .unwrap_or(&self.rgba)
        } else {
            &self.rgba
        };
        (self.w, self.h, rgba)
    }

    /// Encode current RGBA pixels as PNG bytes (for X11 CLIPBOARD `image/png`).
    pub fn to_png_bytes(&self) -> Result<Vec<u8>, String> {
        let (_, _, rgba) = (self.w, self.h, &self.rgba);
        let img = image::RgbaImage::from_raw(self.w, self.h, rgba.clone())
            .ok_or_else(|| "invalid rgba buffer".to_string())?;
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|e| format!("png encode: {e}"))?;
        Ok(out.into_inner())
    }
}

fn rotate_rgba_cw(w: u32, h: u32, src: &[u8]) -> Vec<u8> {
    let (nw, nh) = (h, w);
    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    for y in 0..h {
        let nx = (h - 1 - y) as usize;
        let srow = (y as usize) * (w as usize) * 4;
        for x in 0..w {
            let s = srow + (x as usize) * 4;
            let d = ((x as usize) * (nw as usize) + nx) * 4;
            out[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    out
}

fn rotate_rgba_ccw(w: u32, h: u32, src: &[u8]) -> Vec<u8> {
    let (nw, nh) = (h, w);
    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    for y in 0..h {
        let nx = y as usize;
        let srow = (y as usize) * (w as usize) * 4;
        for x in 0..w {
            let ny = (w - 1 - x) as usize;
            let s = srow + (x as usize) * 4;
            let d = (ny * (nw as usize) + nx) * 4;
            out[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    out
}

fn flip_rgba_h(w: u32, h: u32, rgba: &mut [u8]) {
    for y in 0..h {
        let row = (y as usize) * (w as usize) * 4;
        for x in 0..(w / 2) {
            let a = row + (x as usize) * 4;
            let b = row + ((w - 1 - x) as usize) * 4;
            for c in 0..4 {
                rgba.swap(a + c, b + c);
            }
        }
    }
}

fn flip_rgba_v(w: u32, h: u32, rgba: &mut [u8]) {
    let row = (w as usize) * 4;
    for y in 0..(h / 2) {
        let a = (y as usize) * row;
        let b = ((h - 1 - y) as usize) * row;
        for i in 0..row {
            rgba.swap(a + i, b + i);
        }
    }
}

fn detect_alpha(rgba: &[u8]) -> bool {
    let step = ((rgba.len() / 4) / 16384).max(1) * 4;
    let mut i = 3;
    while i < rgba.len() {
        if rgba[i] < 255 {
            return true;
        }
        i += step;
    }
    false
}

/// Build 2x box-averaged mipmap chain down to ~256px for alias-free zoomed-out blits.
fn build_mipmaps(w: u32, h: u32, base: &[u8]) -> Vec<MipLevel> {
    let mut out = Vec::new();
    let mut cw = w;
    let mut ch = h;

    while cw > 384 && ch > 384 && out.len() < 4 {
        let prev: &[u8] = out.last().map(|m: &MipLevel| m.rgba.as_slice()).unwrap_or(base);
        let nw = (cw / 2).max(1);
        let nh = (ch / 2).max(1);
        let mut next = vec![0u8; (nw as usize) * (nh as usize) * 4];
        for y in 0..nh {
            let sy0 = (y * 2) as usize;
            let sy1 = (sy0 + 1).min((ch - 1) as usize);
            let r0 = sy0 * (cw as usize) * 4;
            let r1 = sy1 * (cw as usize) * 4;
            let dr = (y as usize) * (nw as usize) * 4;
            for x in 0..nw {
                let sx0 = (x * 2) as usize;
                let sx1 = (sx0 + 1).min((cw - 1) as usize);
                let o00 = r0 + sx0 * 4;
                let o10 = r0 + sx1 * 4;
                let o01 = r1 + sx0 * 4;
                let o11 = r1 + sx1 * 4;
                let d = dr + (x as usize) * 4;
                for c in 0..4 {
                    let s = prev[o00 + c] as u32
                        + prev[o10 + c] as u32
                        + prev[o01 + c] as u32
                        + prev[o11 + c] as u32;
                    next[d + c] = ((s + 2) >> 2) as u8;
                }
            }
        }
        out.push(MipLevel {
            w: nw,
            h: nh,
            rgba: next,
        });
        cw = nw;
        ch = nh;
    }
    out
}

pub fn compute_histogram(w: u32, h: u32, rgba: &[u8]) -> HistogramData {
    let mut r = [0u32; 256];
    let mut g = [0u32; 256];
    let mut b = [0u32; 256];
    let mut l = [0u32; 256];
    let total = (w as usize) * (h as usize);
    if total == 0 || rgba.len() < total * 4 {
        return HistogramData { r, g, b, l };
    }
    // Sample at most ~160k pixels for < 1 ms histogram on 4K/24MP images
    let stride = (total / 160_000).max(1);
    let mut i = 0usize;
    while i < total {
        let o = i * 4;
        let rv = rgba[o];
        let gv = rgba[o + 1];
        let bv = rgba[o + 2];
        let lv = ((77u32 * rv as u32 + 150u32 * gv as u32 + 29u32 * bv as u32) >> 8) as usize;
        r[rv as usize] += 1;
        g[gv as usize] += 1;
        b[bv as usize] += 1;
        l[lv.min(255)] += 1;
        i += stride;
    }
    HistogramData { r, g, b, l }
}

pub fn decode_image_file(path: &Path) -> Result<DecodedImage, String> {
    let bytes = read_regular_capped(path, MAX_IMAGE_FILE_BYTES)?;
    if bytes.is_empty() {
        return Err("Empty file".to_string());
    }
    let ext = ext_of(path);

    // SVG / SVGZ vector decoding via bounded in-process inflate + resvg/tiny-skia
    if ext == "svgz" || bytes.starts_with(&[0x1f, 0x8b]) {
        let inflated = gunzip_capped(&bytes, MAX_SVGZ_BYTES)?;
        if let Some(img) = try_decode_svg_bytes(&inflated) {
            return Ok(img);
        }
        if ext == "svgz" || ext == "svg" {
            return Err("Invalid SVGZ vector image".into());
        }
    }
    let trimmed = bytes
        .iter()
        .position(|&b| !b.is_ascii_whitespace())
        .map(|i| &bytes[i..])
        .unwrap_or(&bytes);
    if ext == "svg" || trimmed.starts_with(b"<svg") || trimmed.starts_with(b"<?xml") {
        if let Some(img) = try_decode_svg_bytes(&bytes) {
            return Ok(img);
        }
    }

    let fmt = image::guess_format(&bytes).ok();
    let fmt_name = match fmt {
        Some(ImageFormat::Png) => "PNG",
        Some(ImageFormat::Jpeg) => "JPEG",
        Some(ImageFormat::WebP) => "WebP",
        Some(ImageFormat::Gif) => "GIF",
        Some(ImageFormat::Bmp) => "BMP",
        Some(ImageFormat::Ico) => "ICO",
        Some(ImageFormat::Tiff) => "TIFF",
        Some(ImageFormat::Tga) => "TGA",
        Some(ImageFormat::Pnm) => "PNM",
        Some(ImageFormat::Qoi) => "QOI",
        Some(ImageFormat::Dds) => "DDS",
        Some(ImageFormat::Hdr) => "HDR",
        _ => "IMG",
    };

    // Animated GIF multi-frame decode with explicit Limits + cumulative byte/frame cap
    if fmt == Some(ImageFormat::Gif) {
        if let Ok(mut decoder) = image::codecs::gif::GifDecoder::new(Cursor::new(&bytes)) {
            let mut limits = Limits::default();
            limits.max_image_width = Some(MAX_GIF_DIM);
            limits.max_image_height = Some(MAX_GIF_DIM);
            limits.max_alloc = Some(MAX_GIF_BYTES as u64);
            decoder
                .set_limits(limits)
                .map_err(|e| format!("GIF exceeds decoder limits: {e}"))?;
            let (w, h) = decoder.dimensions();
            let frame_rgba_bytes = (w as usize)
                .checked_mul(h as usize)
                .and_then(|p| p.checked_mul(4))
                .ok_or_else(|| "GIF dimensions overflow".to_string())?;
            if frame_rgba_bytes > MAX_GIF_BYTES {
                return Err("GIF frame exceeds 512 MiB memory budget".into());
            }
            let mut frames = Vec::new();
            let mut total_bytes = 0usize;
            for frame_res in decoder.into_frames() {
                if frames.len() >= MAX_GIF_FRAMES {
                    break;
                }
                let next_total = total_bytes.saturating_add(frame_rgba_bytes);
                if next_total > MAX_GIF_BYTES {
                    if frames.is_empty() {
                        return Err("GIF exceeds 512 MiB memory budget".into());
                    }
                    break;
                }
                let Ok(f) = frame_res else {
                    break;
                };
                let (num, den) = f.delay().numer_denom_ms();
                let ms = num.checked_div(den).map_or(100, |v| v.clamp(20, 10_000));
                let rgba = f.into_buffer().into_raw();
                total_bytes = total_bytes.saturating_add(rgba.len());
                frames.push(AnimFrame { rgba, delay_ms: ms });
            }
            if !frames.is_empty() {
                let first = frames[0].rgba.clone();
                let mut img = DecodedImage {
                    w,
                    h,
                    rgba: first,
                    mips: Vec::new(),
                    format_name: "GIF".into(),
                    bit_depth: "8-bit".into(),
                    has_alpha: false,
                    is_svg: false,
                    vector_size: None,
                    frames,
                    cur_frame: 0,
                    histogram: HistogramData {
                        r: [0; 256],
                        g: [0; 256],
                        b: [0; 256],
                        l: [0; 256],
                    },
                };
                img.rebuild_derived();
                return Ok(img);
            }
        }
    }

    let orient = read_exif_orientation(&bytes);
    let mut reader = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| format!("decode format: {e}"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_FILE_BYTES as u64);
    reader.limits(limits);
    let dyn_img = match reader.decode() {
        Ok(d) => d,
        Err(native_err) => {
            // Graceful fallback for exotic formats not compiled into Rust `image`
            // (HEIC/HEIF/AVIF/JXL/JP2/PSD/EXR/RAW/XPM/etc.) via external tools if installed.
            decode_external_fallback(path, &ext)
                .map_err(|_| format!("decode: {native_err}"))?
        }
    };
    let bit_depth = match dyn_img.color() {
        image::ColorType::L16 | image::ColorType::La16 | image::ColorType::Rgb16 | image::ColorType::Rgba16 => {
            "16-bit"
        }
        image::ColorType::Rgb32F | image::ColorType::Rgba32F => "32-bit float",
        _ => "8-bit",
    };
    let (w, h) = dyn_img.dimensions();
    let rgba = dyn_img.to_rgba8().into_raw();
    let resolved_fmt = if fmt_name == "IMG" && !ext.is_empty() {
        ext.to_ascii_uppercase()
    } else {
        fmt_name.into()
    };
    let mut img = DecodedImage {
        w,
        h,
        rgba,
        mips: Vec::new(),
        format_name: resolved_fmt,
        bit_depth: bit_depth.into(),
        has_alpha: false,
        is_svg: false,
        vector_size: None,
        frames: Vec::new(),
        cur_frame: 0,
        histogram: HistogramData {
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            l: [0; 256],
        },
    };
    if orient != 1 {
        img.apply_exif_orientation(orient);
    } else {
        img.rebuild_derived();
    }
    Ok(img)
}

fn try_decode_svg_bytes(bytes: &[u8]) -> Option<DecodedImage> {
    let mut opt = resvg::usvg::Options::default();
    opt.image_href_resolver.resolve_string = Box::new(|_, _| None);
    let tree = resvg::usvg::Tree::from_data(bytes, &opt).ok()?;
    let sz = tree.size();
    let scale = (1024.0 / sz.width().max(sz.height()).max(1.0)).clamp(1.0, 8.0);
    let tw = ((sz.width() * scale).round() as u32).clamp(16, 4096);
    let th = ((sz.height() * scale).round() as u32).clamp(16, 4096);
    let mut pm = tiny_skia::Pixmap::new(tw, th)?;
    let ts = tiny_skia::Transform::from_scale(
        tw as f32 / sz.width().max(1.0),
        th as f32 / sz.height().max(1.0),
    );
    resvg::render(&tree, ts, &mut pm.as_mut());
    let mut rgba = pm.data().to_vec();
    unpremultiply_rgba(&mut rgba);
    let mut img = DecodedImage {
        w: tw,
        h: th,
        rgba,
        mips: Vec::new(),
        format_name: "SVG".into(),
        bit_depth: "Vector".into(),
        has_alpha: true,
        is_svg: true,
        vector_size: Some((
            (sz.width().round() as u32).max(1),
            (sz.height().round() as u32).max(1),
        )),
        frames: Vec::new(),
        cur_frame: 0,
        histogram: HistogramData {
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            l: [0; 256],
        },
    };
    img.rebuild_derived();
    Some(img)
}

/// Map file extensions to an explicit allowlisted raster-only ImageMagick coder prefix.
/// Never permits delegate/scriptable/network coders (`mvg`, `msl`, `svg`, `url`, `text`, `@file`).
fn allowlisted_magick_coder(ext: &str) -> Option<&'static str> {
    match ext {
        "heic" | "heif" | "hif" => Some("heic"),
        "avif" => Some("avif"),
        "tif" | "tiff" => Some("tiff"),
        "webp" => Some("webp"),
        "jxl" => Some("jxl"),
        "jp2" | "j2k" => Some("jp2"),
        "psd" => Some("psd"),
        "dds" => Some("dds"),
        "tga" => Some("tga"),
        "exr" => Some("exr"),
        "hdr" => Some("hdr"),
        "pbm" => Some("pbm"),
        "pgm" => Some("pgm"),
        "ppm" => Some("ppm"),
        "pam" => Some("pam"),
        "xbm" => Some("xbm"),
        "xpm" => Some("xpm"),
        "ico" | "cur" => Some("ico"),
        "bmp" => Some("bmp"),
        "gif" => Some("gif"),
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpeg"),
        _ => None,
    }
}

fn open_verified_regular_for_decoder(path: &Path, max_bytes: u64) -> Option<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > max_bytes {
        return None;
    }
    Some(file)
}

fn decode_external_fallback(path: &Path, ext: &str) -> Result<DynamicImage, String> {
    // 1. Dedicated HEIF/HEIC decoder if installed
    if matches!(ext, "heic" | "heif" | "hif") {
        let tmp_dir = std::env::temp_dir();
        if let Ok((tmp_png, tmp_file)) = create_unique_temp(&tmp_dir, "nfua-pv-heif", ".png") {
            drop(tmp_file);
            for bin in ["heif-dec", "heif-convert"] {
                if let Ok(mut child) = Command::new(bin)
                    .arg(path)
                    .arg(&tmp_png)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let deadline = Instant::now() + EXTERNAL_CMD_TIMEOUT;
                    let ok = loop {
                        match child.try_wait() {
                            Ok(Some(st)) => break st.success(),
                            Ok(None) if Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            _ => {
                                let _ = child.kill();
                                let _ = child.wait();
                                break false;
                            }
                        }
                    };
                    if ok && tmp_png.is_file() {
                        let res = read_regular_capped(&tmp_png, MAX_EXTERNAL_PNG_BYTES)
                            .ok()
                            .and_then(|b| image::load_from_memory(&b).ok());
                        let _ = fs::remove_file(&tmp_png);
                        if let Some(img) = res {
                            return Ok(img);
                        }
                    }
                }
                let _ = fs::remove_file(&tmp_png);
            }
        }
    }

    // 2. ffmpeg single-frame PNG pipe (protocol-whitelisted to local files, capped + timed out)
    let mut ff_cmd = Command::new("ffmpeg");
    ff_cmd
        .args(["-v", "error", "-nostdin", "-protocol_whitelist", "file", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-an", "-f", "image2pipe", "-c:v", "png", "-"]);
    if let Ok(stdout) = run_cmd_capped_timeout(&mut ff_cmd, EXTERNAL_CMD_TIMEOUT, MAX_EXTERNAL_PNG_BYTES) {
        if stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
            if let Ok(img) = image::load_from_memory(&stdout) {
                return Ok(img);
            }
        }
    }

    // 3. ImageMagick (`magick` or `convert`) fallback — locked down to verified regular files
    //    fed via stdin with an explicit allowlisted raster coder and strict resource limits.
    if let Some(coder) = allowlisted_magick_coder(ext) {
        let src_spec = format!("{coder}:-[0]");
        for bin in ["magick", "convert"] {
            let Some(file) = open_verified_regular_for_decoder(path, 64 * 1024 * 1024) else {
                break;
            };
            let mut im_cmd = Command::new(bin);
            im_cmd.args([
                "-limit", "memory", "256MiB",
                "-limit", "map", "256MiB",
                "-limit", "disk", "512MiB",
                "-limit", "area", "128MP",
                "-limit", "time", "10",
                &src_spec,
                "png:-",
            ]);
            if let Ok(stdout) = run_cmd_capped_timeout_with_stdin(
                &mut im_cmd,
                Stdio::from(file),
                EXTERNAL_CMD_TIMEOUT,
                MAX_EXTERNAL_PNG_BYTES,
            ) {
                if stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
                    if let Ok(img) = image::load_from_memory(&stdout) {
                        return Ok(img);
                    }
                }
            }
        }
    }

    Err("no external decoder succeeded".into())
}

fn unpremultiply_rgba(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = a as f32 / 255.0;
            px[0] = (px[0] as f32 / af).min(255.0) as u8;
            px[1] = (px[1] as f32 / af).min(255.0) as u8;
            px[2] = (px[2] as f32 / af).min(255.0) as u8;
        }
    }
}

// ---------------------------------------------------------------------------
// EXIF / TIFF Parser & Lossless JPEG Orientation Writer (matching `meta.py`)
// ---------------------------------------------------------------------------

const TAG_ORIENT: u16 = 0x0112;

#[derive(Debug, Default, Clone)]
pub struct CameraInfo {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub taken: Option<String>,
    pub datetime: Option<String>,
    pub exposure: Option<f64>,
    pub fnumber: Option<f64>,
    pub iso: Option<u32>,
    pub focal: Option<f64>,
    pub focal35: Option<u32>,
    pub bias: Option<f64>,
    pub flash: Option<u32>,
    pub software: Option<String>,
    pub artist: Option<String>,
    pub copyright: Option<String>,
    pub gps: Option<(f64, f64, Option<f64>)>,
}

impl CameraInfo {
    #[allow(dead_code)]
    pub fn describe(&self) -> Vec<(String, String)> {
        self.describe_labeled()
            .into_iter()
            .map(|(raw, _, v)| (raw.to_string(), v))
            .collect()
    }

    pub fn describe_labeled(&self) -> Vec<(&'static str, &'static str, String)> {
        let mut rows = Vec::new();
        if let Some(ref md) = self.model {
            let mk = self.make.as_deref().unwrap_or("");
            let first_mk = mk.split_whitespace().next().unwrap_or("").to_lowercase();
            let text = if !first_mk.is_empty() && md.to_lowercase().starts_with(&first_mk) {
                md.clone()
            } else {
                format!("{mk} {md}").trim().to_string()
            };
            rows.push(("Camera", i18n::tr("Camera"), text));
        }
        if let Some(ref lens) = self.lens {
            rows.push(("Lens", i18n::tr("Lens"), lens.clone()));
        }
        if let Some(d) = self.taken.as_ref().or(self.datetime.as_ref()) {
            rows.push(("Date taken", i18n::tr("Date taken"), format_exif_date(d)));
        }
        if let Some(e) = self.exposure {
            if e > 0.0 {
                let s = if e < 0.5 {
                    format!("1/{} sec.", (1.0 / e).round() as u64)
                } else {
                    format!("{:.2} sec.", e).replace(".00 ", " ")
                };
                rows.push(("Exposure time", i18n::tr("Exposure time"), s));
            }
        }
        if let Some(f) = self.fnumber {
            if f > 0.0 {
                rows.push(("F-stop", i18n::tr("F-stop"), format!("f/{:.1}", f).replace(".0", "")));
            }
        }
        if let Some(iso) = self.iso {
            rows.push(("ISO speed", i18n::tr("ISO speed"), format!("ISO-{iso}")));
        }
        if let Some(fl) = self.focal {
            if fl > 0.0 {
                let mut txt = format!("{:.1} mm", fl).replace(".0 ", " ");
                if let Some(f35) = self.focal35 {
                    txt.push_str(&format!(" (35 mm: {f35} mm)"));
                }
                rows.push(("Focal length", i18n::tr("Focal length"), txt));
            }
        }
        if let Some(b) = self.bias {
            if b.abs() > 1e-6 {
                rows.push(("Exposure bias", i18n::tr("Exposure bias"), format!("{b:+.1} step")));
            }
        }
        if let Some(fl) = self.flash {
            rows.push((
                "Flash",
                i18n::tr("Flash"),
                if (fl & 1) != 0 {
                    i18n::tr("Flash fired").into()
                } else {
                    i18n::tr("No flash").into()
                },
            ));
        }
        if let Some(ref sw) = self.software {
            rows.push(("Program name", i18n::tr("Program name"), sw.clone()));
        }
        if let Some(ref a) = self.artist {
            rows.push(("Authors", i18n::tr("Authors"), a.clone()));
        }
        if let Some(ref c) = self.copyright {
            rows.push(("Copyright", i18n::tr("Copyright"), c.clone()));
        }
        rows
    }
}

fn format_exif_date(d: &str) -> String {
    // "YYYY:MM:DD HH:MM:SS" -> "DD.MM.YYYY HH:MM" matching `meta.py`
    let b = d.as_bytes();
    if b.len() >= 16
        && b[4] == b':'
        && b[7] == b':'
        && b[10] == b' '
        && b[13] == b':'
    {
        return format!("{}.{}.{} {}:{}", &d[8..10], &d[5..7], &d[0..4], &d[11..13], &d[14..16]);
    }
    d.to_string()
}

struct TiffView<'a> {
    buf: &'a [u8],
    base: usize,
    le: bool,
    ifd0: usize,
}

impl<'a> TiffView<'a> {
    fn parse(buf: &'a [u8], base: usize) -> Option<Self> {
        if base + 8 > buf.len() {
            return None;
        }
        let le = match &buf[base..base + 2] {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        let t = Self {
            buf,
            base,
            le,
            ifd0: 0,
        };
        let ifd0 = t.u32_at(base + 4)? as usize;
        Some(Self { ifd0, ..t })
    }

    fn u16_at(&self, pos: usize) -> Option<u16> {
        if pos + 2 > self.buf.len() {
            return None;
        }
        let b = [self.buf[pos], self.buf[pos + 1]];
        Some(if self.le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }

    fn u32_at(&self, pos: usize) -> Option<u32> {
        if pos + 4 > self.buf.len() {
            return None;
        }
        let b = [
            self.buf[pos],
            self.buf[pos + 1],
            self.buf[pos + 2],
            self.buf[pos + 3],
        ];
        Some(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    fn i32_at(&self, pos: usize) -> Option<i32> {
        self.u32_at(pos).map(|v| v as i32)
    }

    fn entries(&self, rel_off: usize) -> (Vec<(u16, u16, u32, usize)>, u32) {
        let pos = self.base + rel_off;
        if rel_off == 0 || pos + 2 > self.buf.len() {
            return (Vec::new(), 0);
        }
        let Some(n) = self.u16_at(pos) else {
            return (Vec::new(), 0);
        };
        let n = n as usize;
        if n > 2000 || pos + 2 + n * 12 + 4 > self.buf.len() {
            return (Vec::new(), 0);
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let p = pos + 2 + i * 12;
            let tag = self.u16_at(p).unwrap_or(0);
            let typ = self.u16_at(p + 2).unwrap_or(0);
            let cnt = self.u32_at(p + 4).unwrap_or(0);
            out.push((tag, typ, cnt, p));
        }
        let nxt = self.u32_at(pos + 2 + n * 12).unwrap_or(0);
        (out, nxt)
    }

    fn type_size(typ: u16) -> usize {
        match typ {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 | 13 => 4,
            5 | 10 | 12 => 8,
            _ => 0,
        }
    }

    fn value_pos(&self, typ: u16, count: u32, entry_pos: usize) -> Option<usize> {
        let ts = Self::type_size(typ);
        if ts == 0 {
            return None;
        }
        let total = ts.checked_mul(count as usize)?;
        if total <= 4 {
            Some(entry_pos + 8)
        } else {
            Some(self.base + self.u32_at(entry_pos + 8)? as usize)
        }
    }

    fn read_str(&self, typ: u16, count: u32, entry_pos: usize) -> Option<String> {
        if typ != 2 || count == 0 {
            return None;
        }
        let pos = self.value_pos(typ, count, entry_pos)?;
        let len = (count as usize).min(1024);
        if pos + len > self.buf.len() {
            return None;
        }
        let slice = &self.buf[pos..pos + len];
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        let s = String::from_utf8_lossy(&slice[..end]).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    fn read_u32_first(&self, typ: u16, count: u32, entry_pos: usize) -> Option<u32> {
        if count == 0 {
            return None;
        }
        let pos = self.value_pos(typ, count, entry_pos)?;
        match typ {
            3 => self.u16_at(pos).map(|v| v as u32),
            4 | 13 => self.u32_at(pos),
            1 => self.buf.get(pos).map(|&v| v as u32),
            _ => None,
        }
    }

    fn read_rational(&self, typ: u16, count: u32, entry_pos: usize) -> Option<f64> {
        if count == 0 {
            return None;
        }
        let pos = self.value_pos(typ, count, entry_pos)?;
        match typ {
            5 => {
                let num = self.u32_at(pos)? as f64;
                let den = self.u32_at(pos + 4)? as f64;
                if den == 0.0 { None } else { Some(num / den) }
            }
            10 => {
                let num = self.i32_at(pos)? as f64;
                let den = self.i32_at(pos + 4)? as f64;
                if den == 0.0 { None } else { Some(num / den) }
            }
            _ => None,
        }
    }

    fn read_gps_dms(&self, typ: u16, count: u32, entry_pos: usize) -> Option<f64> {
        if typ != 5 || count < 3 {
            return None;
        }
        let pos = self.value_pos(typ, count, entry_pos)?;
        if pos + 24 > self.buf.len() {
            return None;
        }
        let mut vals = [0.0f64; 3];
        for (i, val) in vals.iter_mut().enumerate() {
            let n = self.u32_at(pos + i * 8)? as f64;
            let d = self.u32_at(pos + i * 8 + 4)? as f64;
            if d == 0.0 {
                return None;
            }
            *val = n / d;
        }
        Some(vals[0] + vals[1] / 60.0 + vals[2] / 3600.0)
    }
}

fn find_jpeg_segments(data: &[u8]) -> Vec<(u8, usize, usize)> {
    if data.len() < 4 || data[0] != 0xff || data[1] != 0xd8 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        if data[pos] != 0xff {
            break;
        }
        let marker = data[pos + 1];
        if marker == 0xff {
            pos += 1;
            continue;
        }
        if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            pos += 2;
            continue;
        }
        let len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        if len < 2 || pos + len + 2 > data.len() {
            break;
        }
        out.push((marker, pos, len + 2));
        if marker == 0xda {
            break;
        }
        pos += len + 2;
    }
    out
}

fn find_tiff_block(data: &[u8]) -> Option<TiffView<'_>> {
    if data.len() >= 4 && data[0] == 0xff && data[1] == 0xd8 {
        for (m, start, len) in find_jpeg_segments(data) {
            if m == 0xe1 && len > 16 && &data[start + 4..start + 10] == b"Exif\0\0" {
                return TiffView::parse(data, start + 10);
            }
        }
        return None;
    }
    if data.len() >= 8 && (data.starts_with(b"II*\0") || data.starts_with(b"MM\0*")) {
        return TiffView::parse(data, 0);
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let lim = data.len().min(1 << 20);
        if let Some(pos) = data[..lim].windows(4).position(|w| w == b"eXIf") {
            return TiffView::parse(data, pos + 4);
        }
    }
    if data.len() > 16 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        let lim = data.len().min(1 << 20);
        if let Some(pos) = data[12..lim].windows(4).position(|w| w == b"EXIF") {
            let off = 12 + pos + 8;
            if data.get(off..off + 6) == Some(b"Exif\0\0") {
                return TiffView::parse(data, off + 6);
            }
            return TiffView::parse(data, off);
        }
    }
    None
}

pub fn read_exif_orientation(bytes: &[u8]) -> u16 {
    let Some(t) = find_tiff_block(bytes) else {
        return 1;
    };
    let (ents, _) = t.entries(t.ifd0);
    for (tag, typ, cnt, p) in ents {
        if tag == TAG_ORIENT {
            if let Some(v) = t.read_u32_first(typ, cnt, p) {
                if (1..=8).contains(&v) {
                    return v as u16;
                }
            }
        }
    }
    1
}

pub fn read_camera_info(path: &Path) -> CameraInfo {
    let Ok(bytes) = read_regular_capped(path, MAX_IMAGE_FILE_BYTES) else {
        return CameraInfo::default();
    };
    let Some(t) = find_tiff_block(&bytes) else {
        return CameraInfo::default();
    };
    let mut info = CameraInfo::default();
    let (ifd0_ents, _) = t.entries(t.ifd0);
    let mut exif_off: Option<usize> = None;
    let mut gps_off: Option<usize> = None;

    for &(tag, typ, cnt, p) in &ifd0_ents {
        match tag {
            0x010F => info.make = t.read_str(typ, cnt, p),
            0x0110 => info.model = t.read_str(typ, cnt, p),
            0x0131 => info.software = t.read_str(typ, cnt, p),
            0x0132 => info.datetime = t.read_str(typ, cnt, p),
            0x013B => info.artist = t.read_str(typ, cnt, p),
            0x8298 => info.copyright = t.read_str(typ, cnt, p),
            0x8769 => exif_off = t.read_u32_first(typ, cnt, p).map(|v| v as usize),
            0x8825 => gps_off = t.read_u32_first(typ, cnt, p).map(|v| v as usize),
            _ => {}
        }
    }
    if let Some(eo) = exif_off {
        let (ex_ents, _) = t.entries(eo);
        for &(tag, typ, cnt, p) in &ex_ents {
            match tag {
                0x9003 => info.taken = t.read_str(typ, cnt, p),
                0x829A => info.exposure = t.read_rational(typ, cnt, p),
                0x829D => info.fnumber = t.read_rational(typ, cnt, p),
                0x8827 => info.iso = t.read_u32_first(typ, cnt, p),
                0x920A => info.focal = t.read_rational(typ, cnt, p),
                0xA405 => info.focal35 = t.read_u32_first(typ, cnt, p),
                0x9209 => info.flash = t.read_u32_first(typ, cnt, p),
                0xA434 => info.lens = t.read_str(typ, cnt, p),
                0x9204 => info.bias = t.read_rational(typ, cnt, p),
                _ => {}
            }
        }
    }
    if let Some(go) = gps_off {
        let (g_ents, _) = t.entries(go);
        let mut lat_ref = "N".to_string();
        let mut lon_ref = "E".to_string();
        let mut lat = None;
        let mut lon = None;
        let mut alt = None;
        let mut alt_ref = 0u32;
        for &(tag, typ, cnt, p) in &g_ents {
            match tag {
                1 => {
                    if let Some(s) = t.read_str(typ, cnt, p) {
                        lat_ref = s;
                    }
                }
                2 => lat = t.read_gps_dms(typ, cnt, p),
                3 => {
                    if let Some(s) = t.read_str(typ, cnt, p) {
                        lon_ref = s;
                    }
                }
                4 => lon = t.read_gps_dms(typ, cnt, p),
                5 => alt_ref = t.read_u32_first(typ, cnt, p).unwrap_or(0),
                6 => alt = t.read_rational(typ, cnt, p),
                _ => {}
            }
        }
        if let (Some(mut la), Some(mut lo)) = (lat, lon) {
            if la != 0.0 || lo != 0.0 {
                if lat_ref.to_ascii_uppercase().starts_with('S') {
                    la = -la;
                }
                if lon_ref.to_ascii_uppercase().starts_with('W') {
                    lo = -lo;
                }
                if (-90.0..=90.0).contains(&la) && (-180.0..=180.0).contains(&lo) {
                    let a = alt.map(|v| if alt_ref == 1 { -v } else { v });
                    info.gps = Some((la, lo, a));
                }
            }
        }
    }
    info
}

fn orient_matrix(o: u16) -> (i8, i8, i8, i8) {
    match o {
        2 => (-1, 0, 0, 1),
        3 => (-1, 0, 0, -1),
        4 => (1, 0, 0, -1),
        5 => (0, 1, 1, 0),
        6 => (0, -1, 1, 0),
        7 => (0, -1, -1, 0),
        8 => (0, 1, -1, 0),
        _ => (1, 0, 0, 1),
    }
}

fn matrix_to_orient(m: (i8, i8, i8, i8)) -> u16 {
    match m {
        (1, 0, 0, 1) => 1,
        (-1, 0, 0, 1) => 2,
        (-1, 0, 0, -1) => 3,
        (1, 0, 0, -1) => 4,
        (0, 1, 1, 0) => 5,
        (0, -1, 1, 0) => 6,
        (0, -1, -1, 0) => 7,
        (0, 1, -1, 0) => 8,
        _ => 1,
    }
}

/// EXIF Orientation after rotating clockwise `quarter_turns` times.
pub fn turned_orientation(orientation: u16, quarter_turns: i32) -> u16 {
    let mut m = orient_matrix(orientation);
    let steps = quarter_turns.rem_euclid(4);
    for _ in 0..steps {
        let (a, b, c, d) = m;
        m = (-c, -d, a, b);
    }
    matrix_to_orient(m)
}

/// Persist rotation to disk: lossless EXIF orientation patch for JPEG, atomic re-save for
/// PNG/BMP/TGA/QOI, or `Ok(false)` (screen-only) for SVG/GIF/read-only.
/// True for a path inside a `/tmp/nfua-rust-lab-*` test sandbox. `..` components are
/// refused, so `/tmp/nfua-rust-lab-x/../../home/...` can't slip past the automation write gate,
/// and a symlink inside the sandbox must not resolve to a file outside it.
pub fn in_test_sandbox(path: &Path) -> bool {
    const PREFIX: &str = "/tmp/nfua-rust-lab-";
    path.to_string_lossy().starts_with(PREFIX)
        && !path.components().any(|c| matches!(c, std::path::Component::ParentDir))
        && fs::canonicalize(path).map_or(true, |real| real.to_string_lossy().starts_with(PREFIX))
}

/// Encode an RGBA8 buffer to PNG bytes (for clipboard copy of annotated slides).
pub fn rgba_to_png_bytes(w: u32, h: u32, rgba: Vec<u8>) -> Result<Vec<u8>, String> {
    let img = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| "invalid rgba buffer".to_string())?;
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img)
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|e| format!("png encode: {e}"))?;
    Ok(out.into_inner())
}

/// Returns `true` if `img` at `path` can be atomically overwritten with composited annotations.
pub fn can_overwrite_annotated_image(img: &DecodedImage, path: &Path) -> bool {
    if img.is_svg || img.frames.len() > 1 {
        return false;
    }
    let fmt = img.format_name.as_str();
    let supported_fmt = matches!(fmt, "PNG" | "JPEG" | "WebP" | "BMP" | "TGA" | "QOI")
        || matches!(
            ext_of(path).as_str(),
            "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "webp" | "bmp" | "tga" | "qoi"
        );
    if !supported_fmt {
        return false;
    }
    fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
}

/// Encode `rgba` in the file's original format (`PNG`, `JPEG` q95, `WebP`, `BMP`, `TGA`, `QOI`)
/// and atomically overwrite `path` on disk via `atomic_replace_file`.
pub fn save_annotated_image(path: &Path, img: &DecodedImage, rgba: &[u8]) -> Result<(), String> {
    if paths::in_automation()
        && env::var("NFUA_PHOTOVIEWER_ALLOW_WRITE").as_deref() != Ok("1")
        && !in_test_sandbox(path)
    {
        return Err("write blocked outside test sandbox".into());
    }
    if img.is_svg || img.frames.len() > 1 {
        return Err("unsupported_format".into());
    }
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = fs::metadata(&target).map_err(|e| e.to_string())?;
    if meta.permissions().readonly() {
        return Err("readonly".into());
    }

    let fmt = match img.format_name.as_str() {
        "PNG" => "PNG",
        "JPEG" => "JPEG",
        "WebP" => "WebP",
        "BMP" => "BMP",
        "TGA" => "TGA",
        "QOI" => "QOI",
        _ => match ext_of(&target).as_str() {
            "png" => "PNG",
            "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG",
            "webp" => "WebP",
            "bmp" => "BMP",
            "tga" => "TGA",
            "qoi" => "QOI",
            _ => return Err("unsupported_format".into()),
        },
    };

    let rgba_img = image::RgbaImage::from_raw(img.w, img.h, rgba.to_vec())
        .ok_or_else(|| "invalid buffer".to_string())?;
    let mut encoded = Cursor::new(Vec::new());
    match fmt {
        "JPEG" => {
            let rgb = DynamicImage::ImageRgba8(rgba_img).to_rgb8();
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 95);
            enc.encode_image(&rgb)
                .map_err(|e| format!("encode JPEG: {e}"))?;
        }
        "PNG" => {
            DynamicImage::ImageRgba8(rgba_img)
                .write_to(&mut encoded, ImageFormat::Png)
                .map_err(|e| format!("encode PNG: {e}"))?;
        }
        "WebP" => {
            DynamicImage::ImageRgba8(rgba_img)
                .write_to(&mut encoded, ImageFormat::WebP)
                .map_err(|e| format!("encode WebP: {e}"))?;
        }
        "BMP" => {
            DynamicImage::ImageRgba8(rgba_img)
                .write_to(&mut encoded, ImageFormat::Bmp)
                .map_err(|e| format!("encode BMP: {e}"))?;
        }
        "TGA" => {
            DynamicImage::ImageRgba8(rgba_img)
                .write_to(&mut encoded, ImageFormat::Tga)
                .map_err(|e| format!("encode TGA: {e}"))?;
        }
        "QOI" => {
            DynamicImage::ImageRgba8(rgba_img)
                .write_to(&mut encoded, ImageFormat::Qoi)
                .map_err(|e| format!("encode QOI: {e}"))?;
        }
        _ => return Err("unsupported_format".into()),
    }
    atomic_replace_file(&target, &encoded.into_inner())?;
    Ok(())
}

pub fn save_rotated_image(path: &Path, img: &DecodedImage, quarter_turns: i32) -> Result<bool, String> {
    if paths::in_automation() && env::var("NFUA_PHOTOVIEWER_ALLOW_WRITE").as_deref() != Ok("1") {
        // Still allow writes inside `/tmp/nfua-rust-lab-*` test sandboxes
        if !in_test_sandbox(path) {
            return Ok(false);
        }
    }
    if img.is_svg || img.frames.len() > 1 {
        return Ok(false);
    }
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.permissions().readonly() {
        return Ok(false);
    }

    let fmt = img.format_name.as_str();
    if fmt == "JPEG" {
        rotate_jpeg_exif(path, quarter_turns)?;
        return Ok(true);
    }
    if fmt == "TIFF" {
        rotate_tiff_exif(path, quarter_turns)?;
        return Ok(true);
    }
    let out_fmt = match fmt {
        "PNG" => Some(ImageFormat::Png),
        "BMP" => Some(ImageFormat::Bmp),
        "TGA" => Some(ImageFormat::Tga),
        "QOI" => Some(ImageFormat::Qoi),
        _ => None,
    };
    let Some(img_fmt) = out_fmt else {
        return Ok(false);
    };
    let rgba = image::RgbaImage::from_raw(img.w, img.h, img.rgba.clone())
        .ok_or_else(|| "invalid buffer".to_string())?;
    let mut encoded = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(rgba)
        .write_to(&mut encoded, img_fmt)
        .map_err(|e| format!("encode {fmt}: {e}"))?;
    atomic_replace_file(path, &encoded.into_inner())?;
    Ok(true)
}

fn rotate_jpeg_exif(path: &Path, quarter_turns: i32) -> Result<u16, String> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut data = read_regular_capped(&target, MAX_IMAGE_FILE_BYTES)?;
    let segs = find_jpeg_segments(&data);
    if segs.is_empty() {
        return Err("not a JPEG file".into());
    }
    // Check for existing EXIF APP1
    if let Some((_, start, len)) = segs
        .iter()
        .copied()
        .find(|&(m, s, l)| m == 0xe1 && l > 16 && &data[s + 4..s + 10] == b"Exif\0\0")
    {
        if let Some(t) = TiffView::parse(&data, start + 10) {
            let (ents, nxt) = t.entries(t.ifd0);
            for (tag, typ, cnt, p) in &ents {
                if *tag == TAG_ORIENT && *typ == 3 && *cnt == 1 {
                    let cur = t.u16_at(p + 8).unwrap_or(1);
                    let new_o = turned_orientation(if (1..=8).contains(&cur) { cur } else { 1 }, quarter_turns);
                    let b = if t.le {
                        new_o.to_le_bytes()
                    } else {
                        new_o.to_be_bytes()
                    };
                    data[p + 8] = b[0];
                    data[p + 9] = b[1];
                    atomic_replace_file(&target, &data)?;
                    return Ok(new_o);
                }
            }
            // Add new IFD0 with Orientation tag at the end of APP1
            let new_o = turned_orientation(1, quarter_turns);
            let mut body = data[start..start + len].to_vec();
            let mut tiff_len = body.len() - 10;
            if tiff_len % 2 == 1 {
                body.push(0);
                tiff_len += 1;
            }
            let new_rel = tiff_len as u32;
            let mut rows: Vec<(u16, [u8; 12])> = ents
                .iter()
                .filter(|e| e.0 != TAG_ORIENT)
                .map(|e| {
                    let mut arr = [0u8; 12];
                    arr.copy_from_slice(&data[e.3..e.3 + 12]);
                    (e.0, arr)
                })
                .collect();
            let mut orient_row = [0u8; 12];
            if t.le {
                orient_row[0..2].copy_from_slice(&TAG_ORIENT.to_le_bytes());
                orient_row[2..4].copy_from_slice(&3u16.to_le_bytes());
                orient_row[4..8].copy_from_slice(&1u32.to_le_bytes());
                orient_row[8..10].copy_from_slice(&new_o.to_le_bytes());
            } else {
                orient_row[0..2].copy_from_slice(&TAG_ORIENT.to_be_bytes());
                orient_row[2..4].copy_from_slice(&3u16.to_be_bytes());
                orient_row[4..8].copy_from_slice(&1u32.to_be_bytes());
                orient_row[8..10].copy_from_slice(&new_o.to_be_bytes());
            }
            rows.push((TAG_ORIENT, orient_row));
            rows.sort_by_key(|r| r.0);
            let cnt_bytes = if t.le {
                (rows.len() as u16).to_le_bytes()
            } else {
                (rows.len() as u16).to_be_bytes()
            };
            body.extend_from_slice(&cnt_bytes);
            for (_, r) in rows {
                body.extend_from_slice(&r);
            }
            let nxt_bytes = if t.le {
                nxt.to_le_bytes()
            } else {
                nxt.to_be_bytes()
            };
            body.extend_from_slice(&nxt_bytes);
            let rel_bytes = if t.le {
                new_rel.to_le_bytes()
            } else {
                new_rel.to_be_bytes()
            };
            body[14..18].copy_from_slice(&rel_bytes);
            if body.len() - 2 > 0xFFFF {
                return Err("EXIF block full".into());
            }
            let seg_len = ((body.len() - 2) as u16).to_be_bytes();
            body[2..4].copy_from_slice(&seg_len);
            let mut out = Vec::with_capacity(data.len() + body.len());
            out.extend_from_slice(&data[..start]);
            out.extend_from_slice(&body);
            out.extend_from_slice(&data[start + len..]);
            atomic_replace_file(&target, &out)?;
            return Ok(new_o);
        }
    }
    // No EXIF block: insert a minimal APP1 after SOI (or after JFIF APP0)
    let new_o = turned_orientation(1, quarter_turns);
    let mut tiff = Vec::with_capacity(26);
    tiff.extend_from_slice(b"MM\0*");
    tiff.extend_from_slice(&8u32.to_be_bytes());
    tiff.extend_from_slice(&1u16.to_be_bytes());
    tiff.extend_from_slice(&TAG_ORIENT.to_be_bytes());
    tiff.extend_from_slice(&3u16.to_be_bytes());
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&new_o.to_be_bytes());
    tiff.extend_from_slice(&[0, 0]);
    tiff.extend_from_slice(&0u32.to_be_bytes());
    let mut app1 = Vec::with_capacity(10 + tiff.len());
    app1.extend_from_slice(&[0xff, 0xe1]);
    app1.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let at = if segs.first().is_some_and(|s| s.0 == 0xe0) {
        segs[0].1 + segs[0].2
    } else {
        2
    };
    let mut out = Vec::with_capacity(data.len() + app1.len());
    out.extend_from_slice(&data[..at]);
    out.extend_from_slice(&app1);
    out.extend_from_slice(&data[at..]);
    atomic_replace_file(&target, &out)?;
    Ok(new_o)
}

/// Lossless TIFF rotation by updating (or appending) the IFD0 EXIF Orientation tag (0x0112)
/// without touching image strips/tiles.
pub fn rotate_tiff_exif(path: &Path, quarter_turns: i32) -> Result<u16, String> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut data = read_regular_capped(&target, MAX_IMAGE_FILE_BYTES)?;
    let Some(t) = TiffView::parse(&data, 0) else {
        return Err("not a TIFF file".into());
    };
    let is_le = t.le;
    let (ents, nxt) = t.entries(t.ifd0);
    for (tag, typ, cnt, p) in &ents {
        if *tag == TAG_ORIENT && *typ == 3 && *cnt == 1 {
            let cur = t.u16_at(p + 8).unwrap_or(1);
            let new_o = turned_orientation(if (1..=8).contains(&cur) { cur } else { 1 }, quarter_turns);
            let b = if is_le { new_o.to_le_bytes() } else { new_o.to_be_bytes() };
            data[p + 8] = b[0];
            data[p + 9] = b[1];
            atomic_replace_file(&target, &data)?;
            return Ok(new_o);
        }
    }
    // No Orientation tag in IFD0 yet: append a new word-aligned IFD0 at EOF and redirect header offset 4..8.
    let new_o = turned_orientation(1, quarter_turns);
    let mut rows: Vec<(u16, [u8; 12])> = ents
        .iter()
        .filter(|e| e.0 != TAG_ORIENT)
        .map(|e| {
            let mut arr = [0u8; 12];
            arr.copy_from_slice(&data[e.3..e.3 + 12]);
            (e.0, arr)
        })
        .collect();
    if data.len() % 2 == 1 {
        data.push(0);
    }
    let new_ifd_off = u32::try_from(data.len()).map_err(|_| "TIFF file too large for 32-bit IFD offset")?;
    let mut orient_row = [0u8; 12];
    if is_le {
        orient_row[0..2].copy_from_slice(&TAG_ORIENT.to_le_bytes());
        orient_row[2..4].copy_from_slice(&3u16.to_le_bytes());
        orient_row[4..8].copy_from_slice(&1u32.to_le_bytes());
        orient_row[8..10].copy_from_slice(&new_o.to_le_bytes());
    } else {
        orient_row[0..2].copy_from_slice(&TAG_ORIENT.to_be_bytes());
        orient_row[2..4].copy_from_slice(&3u16.to_be_bytes());
        orient_row[4..8].copy_from_slice(&1u32.to_be_bytes());
        orient_row[8..10].copy_from_slice(&new_o.to_be_bytes());
    }
    rows.push((TAG_ORIENT, orient_row));
    rows.sort_by_key(|r| r.0);

    let cnt_bytes = if is_le {
        (rows.len() as u16).to_le_bytes()
    } else {
        (rows.len() as u16).to_be_bytes()
    };
    data.extend_from_slice(&cnt_bytes);
    for (_, r) in rows {
        data.extend_from_slice(&r);
    }
    let nxt_bytes = if is_le { nxt.to_le_bytes() } else { nxt.to_be_bytes() };
    data.extend_from_slice(&nxt_bytes);
    let off_bytes = if is_le { new_ifd_off.to_le_bytes() } else { new_ifd_off.to_be_bytes() };
    data[4..8].copy_from_slice(&off_bytes);
    atomic_replace_file(&target, &data)?;
    Ok(new_o)
}

#[derive(Debug, Clone)]
pub struct OpenWithApp {
    pub desktop_id: String,
    pub name: String,
    pub exec: String,
}

pub fn mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" | "jfif" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "svg" | "svgz" => "image/svg+xml",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        "heic" | "heif" => "image/heif",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        _ => "image/png",
    }
}

fn parse_desktop_entry(path: &Path) -> Option<(String, String, Vec<String>)> {
    let raw = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name = String::new();
    let mut exec = String::new();
    let mut mimes = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with('[') {
            in_entry = t == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            match k.trim() {
                "NoDisplay" | "Hidden" if v.trim().eq_ignore_ascii_case("true") => return None,
                "Name" if name.is_empty() => name = v.trim().to_string(),
                "Exec" if exec.is_empty() => exec = v.trim().to_string(),
                "MimeType" => {
                    for m in v.split(';') {
                        let mt = m.trim();
                        if !mt.is_empty() {
                            mimes.push(mt.to_ascii_lowercase());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if name.is_empty() || exec.is_empty() {
        return None;
    }
    Some((name, exec, mimes))
}

fn xdg_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs
}

/// Dynamically enumerate installed MIME handlers for `path` via `gio mime` + XDG `.desktop` scan.
pub fn discover_open_with_apps(path: &Path) -> Vec<OpenWithApp> {
    let mime = mime_for_path(path);
    let app_dirs = xdg_application_dirs();
    let mut ordered_ids: Vec<String> = Vec::new();

    if let Ok(out) = std::process::Command::new("gio").args(["mime", mime]).output() {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                for tok in line.split_whitespace() {
                    let clean = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '-' | '_'));
                    if clean.ends_with(".desktop") && !ordered_ids.iter().any(|x| x == clean) {
                        ordered_ids.push(clean.to_string());
                    }
                }
            }
        }
    }

    let mut apps: Vec<OpenWithApp> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let is_self = |id: &str| {
        let low = id.to_ascii_lowercase();
        low.contains("nfua-photoviewer") || low.contains("photoviewer")
    };

    // 1. Resolve IDs returned by `gio mime` first (preserves default & recommended priority)
    for id in ordered_ids {
        if is_self(&id) || !seen.insert(id.clone()) {
            continue;
        }
        for dir in &app_dirs {
            let dp = dir.join(&id);
            if dp.is_file() {
                if let Some((name, exec, _)) = parse_desktop_entry(&dp) {
                    apps.push(OpenWithApp { desktop_id: id.clone(), name, exec });
                }
                break;
            }
        }
    }

    // 2. Scan XDG application dirs for any additional `.desktop` handlers declaring `mime`
    for dir in &app_dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else { continue };
            if !fname.ends_with(".desktop") || is_self(fname) || seen.contains(fname) {
                continue;
            }
            if let Some((name, exec, mimes)) = parse_desktop_entry(&p) {
                if mimes.iter().any(|m| m == mime) {
                    seen.insert(fname.to_string());
                    apps.push(OpenWithApp {
                        desktop_id: fname.to_string(),
                        name,
                        exec,
                    });
                }
            }
        }
    }

    apps.truncate(12);
    apps
}

/// Expand a `.desktop` `Exec=` line with `target` path into `(program, args)`.
pub fn expand_desktop_exec(exec: &str, target: &Path) -> Option<Vec<String>> {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = in_quote {
            if c == q {
                in_quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' || c == '\'' {
            in_quote = Some(c);
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return None;
    }
    let path_str = target.to_string_lossy().into_owned();
    let uri_str = nfua_common_rs::xdnd::format_uri_list(&[target.to_path_buf()])
        .trim_end_matches(&['\r', '\n'][..])
        .to_string();
    let mut out = Vec::with_capacity(tokens.len() + 1);
    let mut placed = false;
    for tok in tokens {
        match tok.as_str() {
            "%f" | "%F" => {
                out.push(path_str.clone());
                placed = true;
            }
            "%u" | "%U" => {
                out.push(uri_str.clone());
                placed = true;
            }
            "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            other => {
                let rep = other
                    .replace("%f", &path_str)
                    .replace("%F", &path_str)
                    .replace("%u", &uri_str)
                    .replace("%U", &uri_str);
                if rep != other {
                    placed = true;
                }
                out.push(rep);
            }
        }
    }
    if !placed {
        out.push(path_str);
    }
    Some(out)
}

pub fn unique_dest_path(dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let first = dir.join(file_name);
    if !first.exists() {
        return first;
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    let ext = p.extension().and_then(|s| s.to_str());
    for n in 2..10_000 {
        let cand = match ext {
            Some(e) if !e.is_empty() => dir.join(format!("{stem} ({n}).{e}")),
            _ => dir.join(format!("{stem} ({n})")),
        };
        if !cand.exists() {
            return cand;
        }
    }
    first
}

pub fn move_file_to_dir(src: &Path, dst_dir: &Path) -> Result<PathBuf, String> {
    if !dst_dir.is_dir() {
        return Err(format!("Folder does not exist: {}", dst_dir.display()));
    }
    let fname = src.file_name().ok_or_else(|| "invalid filename".to_string())?;
    let dest = unique_dest_path(dst_dir, fname);
    if fs::rename(src, &dest).is_err() {
        fs::copy(src, &dest).map_err(|e| format!("copy failed: {e}"))?;
        fs::remove_file(src).map_err(|e| format!("remove source failed: {e}"))?;
    }
    Ok(dest)
}

pub fn copy_file_to_dir(src: &Path, dst_dir: &Path) -> Result<PathBuf, String> {
    if !dst_dir.is_dir() {
        return Err(format!("Folder does not exist: {}", dst_dir.display()));
    }
    let fname = src.file_name().ok_or_else(|| "invalid filename".to_string())?;
    let dest = unique_dest_path(dst_dir, fname);
    fs::copy(src, &dest).map_err(|e| format!("copy failed: {e}"))?;
    Ok(dest)
}

pub fn collect_target_folders(recent: &[PathBuf], skip_dir: Option<&Path>) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let skip_canon = skip_dir.and_then(|p| fs::canonicalize(p).ok());

    let mut push_dir = |label: String, p: PathBuf| {
        if !p.is_dir() {
            return;
        }
        let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if skip_canon.as_ref() == Some(&canon) {
            return;
        }
        if seen.insert(canon) {
            out.push((label, p));
        }
    };

    for r in recent.iter().take(6) {
        let lbl = r
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Folder")
            .to_string();
        push_dir(lbl, r.clone());
    }

    if let Ok(home) = std::env::var("HOME") {
        let hb = PathBuf::from(&home);
        for name in ["Pictures", "Desktop", "Downloads", "Documents"] {
            push_dir(name.to_string(), hb.join(name));
        }
        push_dir("Home".to_string(), hb);
    }
    out
}

fn atomic_replace_file(target: &Path, data: &[u8]) -> Result<(), String> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("img");
    let orig_perms = fs::metadata(target).ok().map(|m| m.permissions());
    let (tmp, mut f) = create_unique_temp(dir, &format!(".{name}"), ".pvtmp")?;
    let write_res = f.write_all(data).and_then(|_| f.sync_all()).and_then(|_| {
        if let Some(p) = orig_perms {
            f.set_permissions(p)
        } else {
            Ok(())
        }
    });
    drop(f);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Trash & Undo Restore (matching `trashcan.py`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TrashedEntry {
    pub orig_path: PathBuf,
    pub trash_file: Option<PathBuf>,
    pub trash_info: Option<PathBuf>,
}

pub fn move_to_trash(path: &Path) -> Result<TrashedEntry, String> {
    if paths::in_automation() && !in_test_sandbox(path) {
        return Err("Refused to delete outside sandbox during automation".into());
    }
    // Prefer freedesktop home trash directly inside private test HOME or try `gio trash` first
    let use_direct = env::var("XDG_DATA_HOME").is_ok()
        && in_test_sandbox(path);
    if !use_direct {
        if let Ok(st) = Command::new("gio").args(["trash", "--"]).arg(path).status() {
            if st.success() && !path.exists() {
                return Ok(TrashedEntry {
                    orig_path: path.to_path_buf(),
                    trash_file: None,
                    trash_info: None,
                });
            }
        }
    }
    // Pure-Rust Freedesktop Trash fallback
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(&info_dir).map_err(|e| e.to_string())?;
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut tname = base.to_string();
    if files_dir.join(&tname).exists() || info_dir.join(format!("{tname}.trashinfo")).exists() {
        tname = format!("{stamp}_{base}");
    }
    let dest_file = files_dir.join(&tname);
    let info_file = info_dir.join(format!("{tname}.trashinfo"));
    let info = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_path(&path.to_string_lossy()),
        iso_now(),
    );
    fs::write(&info_file, info).map_err(|e| e.to_string())?;
    fs::rename(path, &dest_file).map_err(|e| {
        let _ = fs::remove_file(&info_file);
        e.to_string()
    })?;
    Ok(TrashedEntry {
        orig_path: path.to_path_buf(),
        trash_file: Some(dest_file),
        trash_info: Some(info_file),
    })
}

pub fn restore_from_trash(entry: &TrashedEntry) -> Result<(), String> {
    if entry.orig_path.exists() {
        return Err("A file with that name is already there.".into());
    }
    if let (Some(tf), Some(ti)) = (&entry.trash_file, &entry.trash_info) {
        rename_noreplace(tf, &entry.orig_path)?;
        let _ = fs::remove_file(ti);
        return Ok(());
    }
    // Search home Trash info dir for matching Path=
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    let info_dir = trash_root.join("info");
    let files_dir = trash_root.join("files");
    let target_s = entry.orig_path.to_string_lossy();
    let target_enc = percent_encode_path(&target_s);
    if let Ok(rd) = fs::read_dir(&info_dir) {
        for de in rd.flatten() {
            let p = de.path();
            if p.extension().and_then(|s| s.to_str()) != Some("trashinfo") {
                continue;
            }
            if let Ok(txt) = fs::read_to_string(&p) {
                let matched = txt.lines().any(|ln| {
                    ln.strip_prefix("Path=")
                        .is_some_and(|v| v.trim() == target_s || v.trim() == target_enc)
                });
                if matched {
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    let src = files_dir.join(stem);
                    if src.exists() {
                        rename_noreplace(&src, &entry.orig_path)?;
                        let _ = fs::remove_file(&p);
                        return Ok(());
                    }
                }
            }
        }
    }
    Err("The picture was not found in the Recycle Bin.".into())
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn iso_now() -> String {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

// ---------------------------------------------------------------------------
// Video Metadata (`ffprobe`) & Video Thumbnails (`ffmpeg`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub duration_secs: f64,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub fps: Option<f64>,
    pub bitrate: Option<u64>,
}

pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".to_string();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn probe_video_info(path: &Path) -> Option<VideoInfo> {
    // ffprobe opens by name and would wait for ever on a named pipe.
    check_openable(path).ok()?;
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-i",
    ])
    .arg(path);
    let stdout = run_cmd_capped_timeout(&mut cmd, Duration::from_secs(10), MAX_VIDEO_PROBE_BYTES).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&stdout).ok()?;
    let mut info = VideoInfo::default();
    if let Some(fmt) = v.get("format") {
        if let Some(d) = fmt
            .get("duration")
            .and_then(|x| x.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| x.as_f64()))
        {
            info.duration_secs = d.max(0.0);
        }
        if let Some(br) = fmt
            .get("bit_rate")
            .and_then(|x| x.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| x.as_u64()))
        {
            info.bitrate = Some(br);
        }
    }
    if let Some(streams) = v.get("streams").and_then(|x| x.as_array()) {
        for s in streams {
            let kind = s.get("codec_type").and_then(|x| x.as_str()).unwrap_or("");
            if kind == "video" && info.video_codec.is_none() {
                info.width = s.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                info.height = s.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                info.video_codec = s
                    .get("codec_name")
                    .and_then(|x| x.as_str())
                    .map(|c| c.to_ascii_uppercase());
                if let Some(fr) = s.get("avg_frame_rate").and_then(|x| x.as_str()) {
                    if let Some((n, d)) = fr.split_once('/') {
                        if let (Ok(nf), Ok(df)) = (n.parse::<f64>(), d.parse::<f64>()) {
                            if df > 0.0 && nf > 0.0 {
                                info.fps = Some(nf / df);
                            }
                        }
                    }
                }
                if info.duration_secs <= 0.0 {
                    if let Some(d) = s
                        .get("duration")
                        .and_then(|x| x.as_str().and_then(|t| t.parse::<f64>().ok()))
                    {
                        info.duration_secs = d.max(0.0);
                    }
                }
            } else if kind == "audio" && info.audio_codec.is_none() {
                info.audio_codec = s
                    .get("codec_name")
                    .and_then(|x| x.as_str())
                    .map(|c| c.to_ascii_uppercase());
            }
        }
    }
    Some(info)
}

fn make_video_thumbnail(path: &Path, box_w: u32, box_h: u32) -> Option<ThumbPixmap> {
    let bw = box_w.max(16);
    let bh = box_h.max(16);
    let vf = format!("scale={bw}:{bh}:force_original_aspect_ratio=decrease");
    for seek in ["0.5", "0"] {
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-nostdin",
            "-protocol_whitelist",
            "file",
            "-ss",
            seek,
            "-i",
        ])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-an",
            "-vf",
            &vf,
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "-",
        ]);
        let Ok(stdout) = run_cmd_capped_timeout(&mut cmd, Duration::from_secs(10), 32 * 1024 * 1024) else {
            continue;
        };
        if stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
            if let Ok(img) = image::load_from_memory(&stdout) {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                if w > 0 && h > 0 {
                    return Some(ThumbPixmap {
                        w,
                        h,
                        rgba: rgba.into_raw(),
                    });
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Filmstrip Thumbnail Cache (Non-blocking UI lookups + background fills)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct ThumbPixmap {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

pub struct ThumbCache {
    entries: HashMap<PathBuf, Option<ThumbPixmap>>,
    order: VecDeque<PathBuf>,
    cap: usize,
}

impl ThumbCache {
    pub fn new(cap: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    pub fn forget(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    pub fn get_cached(&self, path: &Path) -> Option<&ThumbPixmap> {
        self.entries.get(path).and_then(|o| o.as_ref())
    }

    pub fn insert(&mut self, path: PathBuf, thumb: Option<ThumbPixmap>) {
        if !self.entries.contains_key(&path) {
            if self.order.len() >= self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.entries.remove(&old);
                }
            }
            self.order.push_back(path.clone());
        }
        self.entries.insert(path, thumb);
    }
}

pub fn make_thumbnail(path: &Path, box_w: u32, box_h: u32) -> Option<ThumbPixmap> {
    // ffmpeg opens by name: never hand it a pipe or a device.
    check_openable(path).ok()?;
    if is_video_path(path) {
        return make_video_thumbnail(path, box_w, box_h);
    }
    let img = decode_image_file(path).ok()?;
    let scale = (box_w as f32 / img.w.max(1) as f32)
        .min(box_h as f32 / img.h.max(1) as f32)
        .min(1.0);
    let tw = ((img.w as f32 * scale).round() as u32).max(1);
    let th = ((img.h as f32 * scale).round() as u32).max(1);
    let raw = image::RgbaImage::from_raw(img.w, img.h, img.rgba)?;
    let resized = image::imageops::resize(&raw, tw, th, image::imageops::FilterType::Triangle);
    Some(ThumbPixmap {
        w: tw,
        h: th,
        rgba: resized.into_raw(),
    })
}

#[cfg(test)]
mod sec_tests {
    use super::*;

    #[test]
    fn test_magick_coder_allowlist_and_percent_encoded_desktop_uri() {
        assert_eq!(allowlisted_magick_coder("heic"), Some("heic"));
        assert_eq!(allowlisted_magick_coder("avif"), Some("avif"));
        assert_eq!(allowlisted_magick_coder("tiff"), Some("tiff"));
        assert_eq!(allowlisted_magick_coder("mvg"), None);
        assert_eq!(allowlisted_magick_coder("msl"), None);
        assert_eq!(allowlisted_magick_coder("svg"), None);
        assert_eq!(allowlisted_magick_coder("txt"), None);

        let argv = expand_desktop_exec("viewer %u", Path::new("/tmp/a\nb file.png")).unwrap();
        assert_eq!(argv[0], "viewer");
        assert_eq!(argv[1], "file:///tmp/a%0Ab%20file.png");
        assert!(!argv[1].contains('\n'));
    }
}
