//! EDID facts that more than one program needs: a stable monitor identity (the key per-monitor
//! settings are stored under) and the HDR capability from the CTA-861 extension.
//!
//! Only parsing and read-only sysfs lookups live here. Nothing in this module ever writes to a
//! display, a connector property or a file.

use std::fs;
use std::path::{Path, PathBuf};

const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
const BLOCK: usize = 128;
/// Where the kernel lists DRM connectors.
pub const DRM_SYSFS: &str = "/sys/class/drm";

/// The 128 bytes of a block add up to 0 modulo 256 (VESA E-EDID and CTA-861 alike).
pub fn checksum_ok(block: &[u8]) -> bool {
    block.len() == BLOCK && block.iter().fold(0u8, |a, &b| a.wrapping_add(b)) == 0
}

/// Base block that starts with the EDID header, is long enough and has the right checksum. A
/// corrupt base block is no EDID: neither its identity nor anything it claims is used.
fn base(edid: &[u8]) -> Option<&[u8]> {
    let b = edid.get(..BLOCK)?;
    (b[..8] == HEADER && checksum_ok(b)).then_some(b)
}

/// Three-letter manufacturer id (`AOC`, `DEL`, …) from bytes 8–9.
pub fn pnp_id(edid: &[u8]) -> Option<String> {
    let b = base(edid)?;
    let v = u16::from_be_bytes([b[8], b[9]]);
    let letter = |shift: u16| {
        let c = ((v >> shift) & 0x1f) as u8;
        (1..=26).contains(&c).then_some((b'A' + c - 1) as char)
    };
    Some([letter(10)?, letter(5)?, letter(0)?].iter().collect())
}

/// Product code (bytes 10–11, little endian).
pub fn product_code(edid: &[u8]) -> Option<u16> {
    base(edid).map(|b| u16::from_le_bytes([b[10], b[11]]))
}

/// Numeric serial (bytes 12–15, little endian); 0 means "not given".
pub fn serial_number(edid: &[u8]) -> Option<u32> {
    base(edid).map(|b| u32::from_le_bytes([b[12], b[13], b[14], b[15]]))
}

/// Text of the display descriptor `tag` (`0xFC` name, `0xFF` serial string), trimmed.
pub fn descriptor_text(edid: &[u8], tag: u8) -> Option<String> {
    let b = base(edid)?;
    [54usize, 72, 90, 108].into_iter().find_map(|at| {
        let d = &b[at..at + 18];
        if d[..3] != [0, 0, 0] || d[3] != tag {
            return None;
        }
        let raw = &d[5..18];
        let end = raw.iter().position(|&c| c == b'\n').unwrap_or(raw.len());
        let s: String =
            raw[..end].iter().map(|&c| if c.is_ascii_graphic() || c == b' ' { c as char } else { ' ' }).collect();
        let s = s.trim().to_string();
        (!s.is_empty()).then_some(s)
    })
}

/// Monitor name from the `0xFC` descriptor.
pub fn monitor_name(edid: &[u8]) -> Option<String> {
    descriptor_text(edid, 0xFC)
}

fn fnv64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Stable identity of a monitor: `edid:<PNP>-<product hex4>-<serial hex8>`. It survives moving the
/// cable to another port. Panels without a numeric serial use an FNV-64 of the `0xFF` serial string,
/// or of the whole base block when there is none: `edid:<PNP>-<product>-h<hex16>`.
pub fn edid_key(edid: &[u8]) -> Option<String> {
    let b = base(edid)?;
    let pnp = pnp_id(edid)?;
    let product = product_code(edid)?;
    match serial_number(edid)? {
        0 => {
            let h = descriptor_text(edid, 0xFF).map_or_else(|| fnv64(b), |s| fnv64(s.as_bytes()));
            Some(format!("edid:{pnp}-{product:04x}-h{h:016x}"))
        }
        serial => Some(format!("edid:{pnp}-{product:04x}-{serial:08x}")),
    }
}

/// Two identical panels (same make, model and serial, or both without a serial and with the same
/// bytes) have the same [`edid_key`]. Such a key cannot tell them apart, so it is qualified with the
/// place it is plugged in (`edid:AOC-b483-h…@DP-1`, `@card1-DP-1` for DRM): each one keeps its own
/// settings, and a lookup never picks the wrong one of the two. Unique keys stay as they are, so
/// they still follow the monitor to another port.
pub fn qualify_duplicate_keys(keys: &mut [Option<String>], places: &[&str]) {
    let dup: Vec<bool> = keys
        .iter()
        .map(|k| k.as_ref().is_some_and(|k| keys.iter().filter(|o| o.as_deref() == Some(k.as_str())).count() > 1))
        .collect();
    for ((k, dup), place) in keys.iter_mut().zip(dup).zip(places) {
        if let Some(k) = k.as_mut().filter(|_| dup) {
            k.push('@');
            k.push_str(place);
        }
    }
}

/// HDR and colour facts of one monitor, as its EDID states them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HdrCaps {
    /// The CTA-861 HDR Static Metadata Data Block is present.
    pub static_metadata_block: bool,
    /// EOTFs: traditional gamma SDR / HDR, SMPTE ST 2084 (PQ), HLG.
    pub eotf_sdr: bool,
    pub eotf_hdr_gamma: bool,
    pub eotf_pq: bool,
    pub eotf_hlg: bool,
    /// Static Metadata Type 1 (the one HDR10 uses).
    pub metadata_type1: bool,
    /// Desired content max luminance, max frame-average and min luminance in cd/m².
    pub max_luminance: Option<f32>,
    pub max_frame_avg: Option<f32>,
    pub min_luminance: Option<f32>,
    /// Colorimetry Data Block lists BT.2020 RGB.
    pub bt2020_rgb: bool,
    /// Colorimetry Data Block lists BT.2020 YCC or cYCC.
    pub bt2020_ycc: bool,
    /// Bits per colour of the digital input (EDID 1.4 byte 20).
    pub input_bpc: Option<u8>,
    /// Highest deep colour of the HDMI VSDB / HF-VSDB (10, 12 or 16).
    pub hdmi_deep_color_bpc: Option<u8>,
}

impl HdrCaps {
    /// What HDR10 needs: the PQ curve with Type 1 static metadata.
    pub fn hdr10(&self) -> bool {
        self.eotf_pq && self.metadata_type1
    }

    /// Any HDR transfer function the display accepts.
    pub fn any_hdr(&self) -> bool {
        self.eotf_pq || self.eotf_hlg
    }

    /// Best bits per colour the link can carry, from the input field or HDMI deep colour.
    pub fn best_bpc(&self) -> Option<u8> {
        match (self.input_bpc, self.hdmi_deep_color_bpc) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    /// Short honest line: `HDR10 / PQ · HLG · 10-bit`, `None` when there is no HDR at all.
    pub fn summary(&self) -> Option<String> {
        if !self.any_hdr() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if self.hdr10() {
            parts.push("HDR10 / PQ".into());
        } else if self.eotf_pq {
            parts.push("PQ".into());
        }
        if self.eotf_hlg {
            parts.push("HLG".into());
        }
        if let Some(bpc) = self.best_bpc().filter(|&b| b >= 10) {
            parts.push(format!("{}-bit", bpc.min(12)));
        }
        if let Some(nits) = self.max_luminance {
            parts.push(format!("{} nits", nits.round() as u32));
        }
        Some(parts.join(" · "))
    }
}

/// `50 · 2^(cv/32)` cd/m² (CTA-861-G, max and max frame-average luminance).
pub fn luminance_from_code(cv: u8) -> f32 {
    50.0 * 2f32.powf(f32::from(cv) / 32.0)
}

/// `max · (cv/255)² / 100` cd/m² (CTA-861-G, min luminance).
pub fn min_luminance_from_code(max: f32, cv: u8) -> f32 {
    let r = f32::from(cv) / 255.0;
    max * r * r / 100.0
}

/// Data blocks of one CTA-861 extension block as `(tag, payload)`. A block with a wrong checksum,
/// or whose data block collection end (byte 2) is not one CTA-861 allows (`0`, or `4..=127`), gives
/// nothing: a corrupt extension never adds a capability.
fn cta_blocks(block: &[u8]) -> Vec<(u8, &[u8])> {
    if !checksum_ok(block) || block[0] != 0x02 || block[1] < 3 {
        return Vec::new();
    }
    match usize::from(block[2]) {
        d @ 4..BLOCK => cta_collection(&block[4..d]),
        _ => Vec::new(), // 0: neither data blocks nor timings; 1..=3 and 128..: corrupt
    }
}

/// A CTA-861 data block collection as `(tag, payload)`; a block running past its end stops the walk.
fn cta_collection(data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let hdr = data[pos];
        let (tag, len) = (hdr >> 5, usize::from(hdr & 0x1f));
        let Some(payload) = data.get(pos + 1..pos + 1 + len) else {
            break; // a block running past the collection is not trusted
        };
        out.push((tag, payload));
        pos += 1 + len;
    }
    out
}

/// CTA-861 data blocks carried inside a DisplayID extension (tag `0x70`): some panels state HDR
/// only there, in a "CTA-861 DisplayID data block" (`0x81`). Checked like a CTA extension: the
/// 128-byte checksum and the DisplayID section bounds.
fn displayid_cta_blocks(block: &[u8]) -> Vec<(u8, &[u8])> {
    const CTA_IN_DISPLAYID: u8 = 0x81;
    if !checksum_ok(block) || block[0] != 0x70 {
        return Vec::new();
    }
    // Section: [1] version, [2] bytes of data blocks, [3] product type, [4] extension count,
    // data blocks from [5], then the section checksum.
    let len = usize::from(block[2]);
    let Some(section) = block.get(5..5 + len).filter(|_| 5 + len < BLOCK) else { return Vec::new() };
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(&[tag, _rev, n]) = section.get(pos..pos + 3) {
        let Some(payload) = section.get(pos + 3..pos + 3 + usize::from(n)) else { break };
        if tag == CTA_IN_DISPLAYID {
            out.extend(cta_collection(payload));
        }
        pos += 3 + usize::from(n);
    }
    out
}

/// HDR capability from the whole EDID (base block plus extensions). `None` when it is no EDID.
pub fn hdr_caps(edid: &[u8]) -> Option<HdrCaps> {
    let b = base(edid)?;
    let mut caps = HdrCaps::default();
    let input = b[20];
    if input & 0x80 != 0 && b[18] == 1 && b[19] >= 4 {
        caps.input_bpc = match (input >> 4) & 0x07 {
            1 => Some(6),
            2 => Some(8),
            3 => Some(10),
            4 => Some(12),
            5 => Some(14),
            6 => Some(16),
            _ => None,
        };
    }
    let mut deep_bpc: Option<u8> = None;
    let mut deep = |bpc: u8| deep_bpc = Some(deep_bpc.map_or(bpc, |b: u8| b.max(bpc)));
    let blocks = edid[BLOCK..].as_chunks::<BLOCK>().0.iter().take(usize::from(b[126]).min(7));
    for (tag, p) in blocks.flat_map(|b| if b[0] == 0x70 { displayid_cta_blocks(b) } else { cta_blocks(b) }) {
        match (tag, p) {
            // HDMI 1.4 VSDB: DC_48bit / DC_36bit / DC_30bit in byte 6.
            (3, [0x03, 0x0c, 0x00, _, _, dc, ..]) => {
                if dc & 0x40 != 0 {
                    deep(16);
                } else if dc & 0x20 != 0 {
                    deep(12);
                } else if dc & 0x10 != 0 {
                    deep(10);
                }
            }
            // HDMI Forum VSDB: DC_48/36/30bit_420 in byte 7.
            (3, [0xd8, 0x5d, 0xc4, _, _, _, dc, ..]) => {
                if dc & 0x04 != 0 {
                    deep(16);
                } else if dc & 0x02 != 0 {
                    deep(12);
                } else if dc & 0x01 != 0 {
                    deep(10);
                }
            }
            // Extended tag 5: Colorimetry Data Block.
            (7, [0x05, cm, ..]) => {
                caps.bt2020_rgb |= cm & 0x80 != 0;
                caps.bt2020_ycc |= cm & 0x60 != 0;
            }
            // Extended tag 6: HDR Static Metadata Data Block.
            (7, [0x06, eotf, sm, rest @ ..]) => {
                caps.static_metadata_block = true;
                caps.eotf_sdr = eotf & 0x01 != 0;
                caps.eotf_hdr_gamma = eotf & 0x02 != 0;
                caps.eotf_pq = eotf & 0x04 != 0;
                caps.eotf_hlg = eotf & 0x08 != 0;
                caps.metadata_type1 = sm & 0x01 != 0;
                let max = rest.first().filter(|&&c| c != 0).map(|&c| luminance_from_code(c));
                caps.max_luminance = max;
                caps.max_frame_avg = rest.get(1).filter(|&&c| c != 0).map(|&c| luminance_from_code(c));
                caps.min_luminance = match (max, rest.get(2)) {
                    (Some(m), Some(&c)) => Some(min_luminance_from_code(m, c)),
                    _ => None,
                };
            }
            // Extended tag 6 that is too short to hold the EOTF and metadata bytes.
            (7, [0x06, ..]) => caps.static_metadata_block = true,
            _ => {}
        }
    }
    caps.hdmi_deep_color_bpc = deep_bpc;
    Some(caps)
}

/// One DRM connector as sysfs shows it (`card1-HDMI-A-1`).
#[derive(Debug, Clone, PartialEq)]
pub struct DrmConnector {
    /// Directory name, e.g. `card1-HDMI-A-1`.
    pub sysfs_name: String,
    /// Connector without the card prefix, e.g. `HDMI-A-1`.
    pub connector: String,
    pub connected: bool,
    pub edid: Vec<u8>,
}

impl DrmConnector {
    pub fn name(&self) -> Option<String> {
        monitor_name(&self.edid)
    }

    pub fn key(&self) -> Option<String> {
        edid_key(&self.edid)
    }

    pub fn hdr(&self) -> Option<HdrCaps> {
        hdr_caps(&self.edid)
    }
}

/// Connected connectors with an EDID under `root` (normally [`DRM_SYSFS`]), sorted by name.
/// Read-only: only `status` and `edid` are read.
pub fn scan_connectors(root: &Path) -> Vec<DrmConnector> {
    let Ok(rd) = fs::read_dir(root) else { return Vec::new() };
    let mut out: Vec<DrmConnector> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let (card, connector) = name.split_once('-')?;
            if !card.starts_with("card") || card[4..].parse::<u32>().is_err() {
                return None;
            }
            let dir: PathBuf = e.path();
            let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
            let edid = read_small(&dir.join("edid"));
            Some(DrmConnector {
                connector: connector.to_string(),
                connected: status.trim() == "connected",
                edid,
                sysfs_name: name,
            })
        })
        .filter(|c| c.connected && base(&c.edid).is_some())
        .collect();
    out.sort_by(|a, b| a.sysfs_name.cmp(&b.sysfs_name));
    out
}

/// At most 32 KiB (EDIDs are at most a few blocks; sysfs never hands more).
fn read_small(path: &Path) -> Vec<u8> {
    use std::io::Read;
    let mut buf = Vec::new();
    if let Ok(f) = fs::File::open(path) {
        let _ = f.take(32 * 1024).read_to_end(&mut buf);
    }
    buf
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A base block with the given ids, a name, the digital input byte and `ext` extension count;
    /// the checksum is right.
    pub(crate) fn base_block(pnp: &str, product: u16, serial: u32, name: &str, input: u8, ext: u8) -> Vec<u8> {
        let mut b = vec![0u8; 128];
        b[..8].copy_from_slice(&HEADER);
        let c: Vec<u16> = pnp.bytes().map(|c| u16::from(c - b'A' + 1)).collect();
        b[8..10].copy_from_slice(&((c[0] << 10) | (c[1] << 5) | c[2]).to_be_bytes());
        b[10..12].copy_from_slice(&product.to_le_bytes());
        b[12..16].copy_from_slice(&serial.to_le_bytes());
        b[18] = 1;
        b[19] = 4;
        b[20] = input;
        let d = &mut b[54..72];
        d[3] = 0xFC;
        let n = name.as_bytes();
        d[5..5 + n.len()].copy_from_slice(n);
        if n.len() < 13 {
            d[5 + n.len()] = b'\n';
        }
        b[126] = ext;
        fix_sum(&mut b);
        b
    }

    pub(crate) fn fix_sum(b: &mut [u8]) {
        let s: u8 = b[..127].iter().fold(0u8, |a, &x| a.wrapping_add(x));
        b[127] = 0u8.wrapping_sub(s);
    }

    /// A CTA-861 extension holding `blocks` (each already with its header byte).
    pub(crate) fn cta(blocks: &[&[u8]]) -> Vec<u8> {
        let mut b = vec![0u8; 128];
        b[0] = 0x02;
        b[1] = 0x03;
        let mut pos = 4;
        for blk in blocks {
            b[pos..pos + blk.len()].copy_from_slice(blk);
            pos += blk.len();
        }
        b[2] = pos as u8;
        fix_sum(&mut b);
        b
    }

    /// The live 4K monitor's EDID (the same bytes the display settings tests use).
    const U32G4U: &str = "\
        00ffffffffffff0005e383b4b5690f00\
        04230103804627782ec9f5ad5146a124\
        0c5054bfef00d1c081803168317c4568\
        457c0101010150d000a0f0703e803058\
        8a00ba892100001a000000ff00313332\
        32313331323331323333000000fc0055\
        33324734550a202020202020000000fd\
        0830a01e6996000a2020202020200188\
        02034af1e278024f9004031f1301125d\
        5e5f60613f757623090707830100006d\
        030c00200038442000600102036dd85d\
        c401788063020000c3641de305e301e3\
        0f006ce606070163631f70c200a0a0a0\
        555030203500ba892100001e4d6c80a0\
        70703e8030203a00ba892100001a0000\
        00000000000000000000000000000090";

    fn hex(s: &str) -> Vec<u8> {
        let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        clean.chunks(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect()
    }

    #[test]
    fn real_monitor_ids_name_and_hdr10() {
        let e = hex(U32G4U);
        assert_eq!(e.len(), 256);
        assert_eq!(pnp_id(&e).as_deref(), Some("AOC"));
        assert_eq!(monitor_name(&e).as_deref(), Some("U32G4U"));
        assert_eq!(edid_key(&e).as_deref(), Some("edid:AOC-b483-000f69b5"));
        let c = hdr_caps(&e).unwrap();
        assert!(c.static_metadata_block && c.eotf_pq && c.metadata_type1 && c.hdr10());
        assert!(c.eotf_sdr && c.eotf_hdr_gamma && !c.eotf_hlg);
        assert!(c.bt2020_rgb && c.bt2020_ycc);
        assert_eq!(c.input_bpc, None, "EDID 1.3 has no bit depth field");
        assert_eq!(c.hdmi_deep_color_bpc, Some(12));
        // 0x63 = 99 → 50 · 2^(99/32) ≈ 427 nits.
        assert_eq!(c.max_luminance.map(|v| v.round() as u32), Some(427));
        assert_eq!(c.summary().as_deref(), Some("HDR10 / PQ · 12-bit · 427 nits"));
    }

    #[test]
    fn luminance_codes_follow_cta_861() {
        assert_eq!(luminance_from_code(0), 50.0);
        assert_eq!(luminance_from_code(32), 100.0);
        assert_eq!(luminance_from_code(160).round(), 1600.0);
        let max = luminance_from_code(128); // 800
        assert!((min_luminance_from_code(max, 255) - 8.0).abs() < 1e-3);
        assert_eq!(min_luminance_from_code(max, 0), 0.0);
    }

    #[test]
    fn sdr_monitor_without_cta_has_no_hdr() {
        let e = base_block("DEL", 0xa0f3, 0x4c4d_3032, "P2419H", 0xa5, 0);
        let c = hdr_caps(&e).unwrap();
        assert!(!c.any_hdr() && c.summary().is_none());
        assert_eq!(c.input_bpc, Some(8));
        assert_eq!(edid_key(&e).as_deref(), Some("edid:DEL-a0f3-4c4d3032"));
    }

    #[test]
    fn hlg_only_and_pq_without_type1_are_not_hdr10() {
        let hlg = [0xE3, 0x06, 0x09, 0x00]; // SDR + HLG, no metadata type
        let mut e = base_block("SAM", 1, 7, "TV", 0x80, 1);
        e.extend(cta(&[&hlg]));
        let c = hdr_caps(&e).unwrap();
        assert!(c.eotf_hlg && !c.eotf_pq && !c.hdr10() && c.any_hdr());
        assert_eq!(c.summary().as_deref(), Some("HLG"));

        let pq_no_meta = [0xE3, 0x06, 0x04, 0x00];
        let mut e = base_block("SAM", 1, 7, "TV", 0x80, 1);
        e.extend(cta(&[&pq_no_meta]));
        let c = hdr_caps(&e).unwrap();
        assert!(c.eotf_pq && !c.hdr10());
        assert_eq!(c.summary().as_deref(), Some("PQ"));
    }

    #[test]
    fn hdr_block_with_luminance_and_deep_colour() {
        // PQ + HLG, type 1, max 160 (1600 nits), avg 128 (800), min 50.
        let hdr = [0xE6, 0x06, 0x0D, 0x01, 160, 128, 50];
        let vsdb = [0x66, 0x03, 0x0c, 0x00, 0x10, 0x00, 0x10]; // DC_30bit
        let colorimetry = [0xE3, 0x05, 0x80, 0x00];
        let mut e = base_block("LGD", 2, 9, "OLED", 0x80, 1);
        e.extend(cta(&[&vsdb, &colorimetry, &hdr]));
        let c = hdr_caps(&e).unwrap();
        assert!(c.hdr10() && c.eotf_hlg && c.bt2020_rgb && !c.bt2020_ycc);
        assert_eq!(c.hdmi_deep_color_bpc, Some(10));
        assert_eq!(c.max_luminance.map(f32::round), Some(1600.0));
        assert_eq!(c.max_frame_avg.map(f32::round), Some(800.0));
        let min = c.min_luminance.unwrap();
        assert!((min - 1600.0 * (50.0f32 / 255.0).powi(2) / 100.0).abs() < 1e-3);
        assert_eq!(c.summary().as_deref(), Some("HDR10 / PQ · HLG · 10-bit · 1600 nits"));
    }

    #[test]
    fn hf_vsdb_deep_colour_and_truncated_blocks() {
        let hf = [0x67, 0xd8, 0x5d, 0xc4, 0x01, 0x78, 0x00, 0x02];
        let mut e = base_block("ABC", 3, 1, "X", 0x00, 1);
        e.extend(cta(&[&hf]));
        let c = hdr_caps(&e).unwrap();
        assert_eq!(c.hdmi_deep_color_bpc, Some(12));
        assert_eq!(c.input_bpc, None, "analog input byte");

        // An HDR block that claims more bytes than the collection holds is ignored.
        let mut ext = cta(&[&[0xE6, 0x06, 0x05, 0x01]]);
        ext[2] = 6; // collection ends inside the block
        fix_sum(&mut ext);
        let mut e = base_block("ABC", 3, 1, "X", 0x80, 1);
        e.extend(ext);
        assert!(!hdr_caps(&e).unwrap().static_metadata_block);
    }

    #[test]
    fn identity_without_numeric_serial_is_still_stable() {
        let a = base_block("ACR", 0x0101, 0, "A", 0x80, 0);
        let k = edid_key(&a).unwrap();
        assert!(k.starts_with("edid:ACR-0101-h") && k.len() == "edid:ACR-0101-h".len() + 16, "{k}");
        assert_eq!(edid_key(&a), edid_key(&a.clone()));
        // With a 0xFF serial string the hash follows the string, not the rest of the block.
        let mut b = a.clone();
        let d = &mut b[72..90];
        d[3] = 0xFF;
        d[5..10].copy_from_slice(b"SN123");
        d[10] = b'\n';
        fix_sum(&mut b);
        let mut c = b.clone();
        c[20] = 0xa5; // other input byte, same serial string
        fix_sum(&mut c);
        assert_eq!(edid_key(&b), edid_key(&c));
        assert_ne!(edid_key(&a), edid_key(&b));
    }

    #[test]
    fn corrupt_blocks_never_claim_hdr() {
        let pq = [0xE3, 0x06, 0x05, 0x01];
        let good = {
            let mut e = base_block("AOC", 1, 1, "A", 0x80, 1);
            e.extend(cta(&[&pq]));
            e
        };
        assert!(hdr_caps(&good).unwrap().hdr10());
        assert!(checksum_ok(&good[..128]) && checksum_ok(&good[128..]));

        // One flipped bit in the extension: its checksum fails, the HDR block is not believed.
        let mut bad_ext = good.clone();
        bad_ext[128 + 6] ^= 0x01;
        let c = hdr_caps(&bad_ext).unwrap();
        assert!(!c.static_metadata_block && !c.hdr10());

        // A collection end of 255 with a right checksum is still no collection (it used to be
        // clamped to 127 and read anyway).
        for d in [255u8, 128, 1, 2, 3] {
            let mut ext = cta(&[&pq]);
            ext[2] = d;
            fix_sum(&mut ext);
            let mut e = base_block("AOC", 1, 1, "A", 0x80, 1);
            e.extend(ext);
            assert!(!hdr_caps(&e).unwrap().static_metadata_block, "d={d}");
        }

        // A corrupt base block is no EDID at all: no identity, no capabilities.
        let mut bad_base = good.clone();
        bad_base[20] ^= 0x10;
        assert!(edid_key(&bad_base).is_none() && hdr_caps(&bad_base).is_none() && monitor_name(&bad_base).is_none());
    }

    #[test]
    fn hdr_stated_only_in_a_displayid_extension_is_found() {
        let pq = [0xE6u8, 0x06, 0x05, 0x01, 0x63, 0x63, 0x1f];
        let mut ext = vec![0u8; 128];
        ext[0] = 0x70;
        ext[1] = 0x20; // DisplayID 2.0
        // One "CTA-861 DisplayID data block" holding the HDR static metadata block.
        let blk: Vec<u8> = [&[0x81, 0x00, pq.len() as u8][..], &pq[..]].concat();
        ext[2] = blk.len() as u8;
        ext[5..5 + blk.len()].copy_from_slice(&blk);
        fix_sum(&mut ext);
        let mut e = base_block("SAM", 4, 2, "OLED", 0x80, 1);
        e.extend(&ext);
        let c = hdr_caps(&e).unwrap();
        assert!(c.hdr10(), "{c:?}");
        assert_eq!(c.max_luminance.map(|v| v.round() as u32), Some(427));
        // The same block with a bad checksum, or a section length past the block, is ignored.
        let mut bad = e.clone();
        bad[128 + 9] ^= 1;
        assert!(!hdr_caps(&bad).unwrap().static_metadata_block);
        let mut long = ext.clone();
        long[2] = 200;
        fix_sum(&mut long);
        let mut e2 = base_block("SAM", 4, 2, "OLED", 0x80, 1);
        e2.extend(&long);
        assert!(!hdr_caps(&e2).unwrap().static_metadata_block);
    }

    #[test]
    fn identical_panels_get_keys_qualified_by_their_place() {
        let twin = base_block("ACR", 0x0101, 0, "A", 0x80, 0);
        let other = base_block("DEL", 0x0202, 5, "B", 0x80, 0);
        let mut keys = vec![edid_key(&twin), edid_key(&twin), edid_key(&other), None];
        let k = keys[0].clone().unwrap();
        qualify_duplicate_keys(&mut keys, &["card0-DP-1", "card1-DP-1", "card1-HDMI-A-1", "card1-DP-2"]);
        assert_eq!(keys[0].as_deref(), Some(format!("{k}@card0-DP-1").as_str()));
        assert_eq!(keys[1].as_deref(), Some(format!("{k}@card1-DP-1").as_str()));
        assert_eq!(keys[2], edid_key(&other), "a unique key still follows the monitor");
        assert_eq!(keys[3], None);
    }

    #[test]
    fn garbage_is_no_edid() {
        assert!(edid_key(&[]).is_none());
        assert!(hdr_caps(&[0u8; 128]).is_none());
        let mut e = base_block("AOC", 1, 1, "A", 0x80, 3); // claims 3 extensions, has none
        assert!(hdr_caps(&e).is_some());
        e.truncate(100);
        assert!(hdr_caps(&e).is_none());
    }

    #[test]
    fn sysfs_scan_reads_only_connected_connectors() {
        let dir = std::env::temp_dir().join(format!("nfua-edid-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mk = |name: &str, status: &str, edid: &[u8]| {
            let d = dir.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("status"), format!("{status}\n")).unwrap();
            fs::write(d.join("edid"), edid).unwrap();
        };
        mk("card1-HDMI-A-1", "connected", &hex(U32G4U));
        mk("card1-DP-1", "disconnected", &[]);
        mk("card1-DP-2", "connected", &[1, 2, 3]);
        mk("renderD128", "connected", &hex(U32G4U));
        fs::create_dir_all(dir.join("card1")).unwrap();
        let found = scan_connectors(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].connector, "HDMI-A-1");
        assert_eq!(found[0].name().as_deref(), Some("U32G4U"));
        assert!(found[0].hdr().unwrap().hdr10());
    }
}
