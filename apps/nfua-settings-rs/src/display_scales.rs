//! `~/.config/nfua/shell/display-scales.json`: the scale picked for each monitor, and whether
//! monitors of different scale are drawn natively or made the same size by the GPU.
//!
//! Settings is the only writer, `nfua-wm` the reader: it resolves the file against the monitors it
//! sees and publishes the per-monitor table. Entries are keyed by the monitor's EDID identity, so a
//! scale follows the monitor to another port; monitors without an EDID use their output name.
//! Entries of monitors that are not connected stay, and apply again when they come back.

use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::edid;
use nfua_common_rs::monitor_scale::{self as ms, ScaleMode, ScalesFile};
use serde_json::{json, Map, Value};

use crate::adv_display::DisplayOutput;
use crate::display_layout::{Monitor, Saved};

/// The file (`NFUA_SETTINGS_DISPLAY_SCALES` overrides it for stand-in runs).
pub fn file() -> PathBuf {
    std::env::var_os("NFUA_SETTINGS_DISPLAY_SCALES")
        .filter(|s| !s.is_empty())
        .map_or_else(ms::scales_file, PathBuf::from)
}

/// All keys a monitor can be stored under, most stable first (as the WM looks them up).
///
/// Two identical panels that are both on share an EDID key; theirs is qualified with the output
/// (`edid:…@DP-1`), exactly as `nfua-wm` qualifies it, so each keeps its own scale.
fn keys_for(output: &str, outputs: &[DisplayOutput]) -> Vec<String> {
    let on: Vec<&DisplayOutput> = outputs.iter().filter(|o| o.current.is_some() || o.output == output).collect();
    let mut edids: Vec<Option<String>> = on.iter().map(|o| edid::edid_key(&o.edid_bytes)).collect();
    let places: Vec<&str> = on.iter().map(|o| o.output.as_str()).collect();
    edid::qualify_duplicate_keys(&mut edids, &places);
    let mut k = Vec::with_capacity(2);
    if let Some(e) = on.iter().position(|o| o.output == output).and_then(|i| edids[i].take()) {
        k.push(e);
    }
    k.push(format!("output:{output}"));
    k
}

/// The file as it is, `None` when there is none yet.
pub fn read(path: &Path) -> Option<ScalesFile> {
    path.is_file().then(|| ScalesFile::from_map(&config::read(path)))
}

/// Mode in use. Without a file yet: "uniform" when a monitor is GPU-scaled right now (how per-monitor
/// scales worked before), else "native".
pub fn mode_now(path: &Path, monitors: &[Monitor]) -> ScaleMode {
    read(path).map_or_else(
        || if monitors.iter().any(Monitor::scaled) { ScaleMode::Uniform } else { ScaleMode::Native },
        |f| f.mode,
    )
}

/// Mode the sign-in restore uses. Without a file yet: "uniform" when the saved monitors had different
/// scales (they were GPU-scaled then), so nothing changes for a setup made before the file existed.
pub fn mode_for_restore(saved: &[Saved]) -> ScaleMode {
    mode_for_restore_from(read(&file()), saved)
}

pub fn mode_for_restore_from(file: Option<ScalesFile>, saved: &[Saved]) -> ScaleMode {
    if let Some(f) = file {
        return f.mode;
    }
    let scales: Vec<f64> = saved.iter().filter_map(|s| s.layout.as_ref().map(|l| l.0)).collect();
    let mixed = scales.len() > 1 && scales.iter().any(|&s| (s - scales[0]).abs() > 0.001);
    if mixed { ScaleMode::Uniform } else { ScaleMode::Native }
}

/// In native mode RandR shows every monitor 1:1, so the scales come from the file: each monitor gets
/// its stored scale, the main display the session scale.
pub fn fill_native_scales(monitors: &mut [Monitor], outputs: &[DisplayOutput], file: Option<&ScalesFile>, session: f64) {
    for m in monitors.iter_mut() {
        let stored = file.and_then(|f| keys_for(&m.output, outputs).iter().find_map(|k| f.scales.get(k).copied()));
        m.scale = match stored {
            Some(pct) if !m.primary => f64::from(pct) / 100.0,
            _ => session,
        };
    }
}

/// Only the scales differ between `want` and `now` (same modes, rates, places, rotations, main
/// display, and nothing GPU-scaled): in native mode that switches no mode, so it applies at once.
pub fn scale_only(want: &[Monitor], now: &[Monitor]) -> bool {
    want.len() == now.len()
        && now.iter().all(|n| !n.scaled())
        && want.iter().all(|w| {
            now.iter().any(|n| {
                n.output == w.output
                    && (n.w, n.h, n.rect, n.primary) == (w.w, w.h, w.rect, w.primary)
                    && n.rotation == w.rotation
                    && (n.rate - w.rate).abs() < 0.06
            })
        })
}

/// Write `mode` and the scale of every monitor in `monitors`, keeping entries of monitors that are not
/// connected. A stale entry under a less stable key of the same monitor is dropped.
pub fn write(path: &Path, outputs: &[DisplayOutput], monitors: &[Monitor], mode: ScaleMode) -> Result<(), String> {
    let old = config::read(path);
    let mut list: Map<String, Value> = old.get("monitors").and_then(Value::as_object).cloned().unwrap_or_default();
    for m in monitors {
        let keys = keys_for(&m.output, outputs);
        for k in &keys[1..] {
            list.remove(k);
        }
        let label = outputs.iter().find(|o| o.output == m.output).map(|o| o.name.clone()).unwrap_or_default();
        list.insert(keys[0].clone(), json!({ "scale": m.scale, "label": label, "last_output": m.output }));
    }
    let mut ch = Map::new();
    ch.insert("version".into(), json!(1));
    ch.insert("mode".into(), json!(mode.as_str()));
    ch.insert("monitors".into(), Value::Object(list));
    config::merge_write(path, &ch, &[], true).map(|_| ())
}

/// Several monitors that do not show the same picture: only then can they differ in scale.
pub fn mixed_possible(monitors: &[Monitor]) -> bool {
    monitors.len() > 1 && !crate::display_layout::duplicated(monitors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_layout::Rect;

    fn mon(output: &str, w: u32, h: u32, scale: f64, x: i32, primary: bool) -> Monitor {
        Monitor {
            output: output.into(), w, h, rate: 60.0, rotation: "normal".into(), primary, scale,
            rect: Rect { x, y: 0, w: w as i32, h: h as i32 },
        }
    }

    fn out(name: &str, edid: Vec<u8>) -> DisplayOutput {
        DisplayOutput {
            output: name.into(),
            primary: false,
            connection: "connected".into(),
            rotation: "normal".into(),
            x: 0,
            y: 0,
            fb_w: 0,
            fb_h: 0,
            width_mm: 0,
            height_mm: 0,
            name: format!("Panel {name}"),
            vrr_range: None,
            edid_bytes: edid,
            props: Default::default(),
            modes: Vec::new(),
            current: None,
        }
    }

    /// Minimal valid EDID base block with these ids.
    fn edid_block(product: u16, serial: u32) -> Vec<u8> {
        let mut b = vec![0u8; 128];
        b[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        b[8..10].copy_from_slice(&((1u16 << 10) | (15 << 5) | 3).to_be_bytes()); // "AOC"
        b[10..12].copy_from_slice(&product.to_le_bytes());
        b[12..16].copy_from_slice(&serial.to_le_bytes());
        b[127] = 0u8.wrapping_sub(b[..127].iter().fold(0u8, |a, &x| a.wrapping_add(x)));
        b
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-dscales-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("display-scales.json")
    }

    #[test]
    fn keys_prefer_the_edid_identity() {
        let outs = [out("HDMI-0", edid_block(0xb483, 0x000f_69b5)), out("DP-1", Vec::new())];
        assert_eq!(keys_for("HDMI-0", &outs), ["edid:AOC-b483-000f69b5", "output:HDMI-0"]);
        assert_eq!(keys_for("DP-1", &outs), ["output:DP-1"]);
        assert_eq!(keys_for("DP-9", &outs), ["output:DP-9"]);
    }

    #[test]
    fn identical_panels_are_stored_apart() {
        let shown = |name: &str| {
            let mut o = out(name, edid_block(0x0101, 0));
            let m = crate::adv_display::DisplayModeEntry { w: 1920, h: 1080, rate: 60.0, pixel_clock_mhz: 0.0, preferred: true, current: true };
            o.current = Some(m);
            o
        };
        let outs = [shown("DP-1"), shown("DP-2")];
        let k1 = keys_for("DP-1", &outs);
        let k2 = keys_for("DP-2", &outs);
        assert!(k1[0].starts_with("edid:AOC-0101-h") && k1[0].ends_with("@DP-1"), "{k1:?}");
        assert!(k2[0].ends_with("@DP-2"));
        assert_ne!(k1[0], k2[0]);
        // Only one of them on: its key is the plain one, which follows it to another port.
        let mut one = outs.clone();
        one[1].current = None;
        assert!(!keys_for("DP-1", &one)[0].contains('@'));

        // Written apart, read back apart, the same way the WM qualifies them.
        let path = tmp("twins");
        let mons = [mon("DP-1", 1920, 1080, 1.0, 0, true), mon("DP-2", 1920, 1080, 1.5, 1920, false)];
        write(&path, &outs, &mons, ScaleMode::Native).unwrap();
        let f = read(&path).unwrap();
        assert_eq!(f.scales.get(&k2[0]), Some(&150));
        let mut again = mons.clone();
        again.iter_mut().for_each(|m| m.scale = 1.0);
        fill_native_scales(&mut again, &outs, Some(&f), 1.0);
        assert_eq!(again.iter().map(|m| m.scale).collect::<Vec<_>>(), [1.0, 1.5]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn write_then_wm_resolve_agree() {
        let path = tmp("write");
        let outs = [out("HDMI-0", edid_block(1, 7)), out("DP-1", Vec::new())];
        // An old entry under the output name of the EDID monitor and one of a monitor that is away.
        std::fs::write(&path, r#"{"monitors":{"output:HDMI-0":{"scale":1.5},"output:DP-7":{"scale":1.25}}}"#).unwrap();
        let mons = [mon("HDMI-0", 3840, 2160, 2.0, 0, true), mon("DP-1", 1920, 1080, 1.0, 3840, false)];
        write(&path, &outs, &mons, ScaleMode::Native).unwrap();
        let f = read(&path).unwrap();
        assert_eq!(f.mode, ScaleMode::Native);
        assert_eq!(f.scales.get("edid:AOC-0001-00000007"), Some(&200));
        assert_eq!(f.scales.get("output:DP-1"), Some(&100));
        assert_eq!(f.scales.get("output:DP-7"), Some(&125), "away monitors keep their scale");
        assert!(!f.scales.contains_key("output:HDMI-0"), "the stale less stable key is gone");
        let raw = config::read(&path);
        assert_eq!(raw["monitors"]["output:DP-1"]["last_output"], "DP-1");

        // What the WM would publish for the same monitors.
        let live = [
            ms::LiveMonitor {
                name: "HDMI-0".into(),
                rect: ms::MonRect::new(0, 0, 3840, 2160),
                primary: true,
                output: Some("HDMI-0".into()),
                edid_key: Some("edid:AOC-0001-00000007".into()),
            },
            ms::LiveMonitor {
                name: "DP-1".into(),
                rect: ms::MonRect::new(3840, 0, 1920, 1080),
                primary: false,
                output: Some("DP-1".into()),
                edid_key: None,
            },
        ];
        let t = ms::resolve(&f, &live, 200);
        assert_eq!(t.monitors.iter().map(|m| m.pct).collect::<Vec<_>>(), [200, 100]);

        // Back in Settings, native mode reads the same scales.
        let mut again = mons.clone();
        again.iter_mut().for_each(|m| m.scale = 1.0);
        fill_native_scales(&mut again, &outs, Some(&f), 2.0);
        assert_eq!(again.iter().map(|m| m.scale).collect::<Vec<_>>(), [2.0, 1.0]);

        // A later write of only the main display keeps the other monitor's entry.
        write(&path, &outs, &mons[..1], ScaleMode::Uniform).unwrap();
        let f = read(&path).unwrap();
        assert_eq!(f.mode, ScaleMode::Uniform);
        assert_eq!(f.scales.get("output:DP-1"), Some(&100));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn migration_keeps_how_existing_setups_look() {
        let gpu_scaled = [mon("A", 3840, 2160, 2.0, 0, true), {
            let mut m = mon("B", 1920, 1080, 1.0, 3840, false);
            m.rect.w = 3840;
            m.rect.h = 2160;
            m
        }];
        let missing = tmp("missing");
        assert_eq!(mode_now(&missing, &gpu_scaled), ScaleMode::Uniform);
        let one_to_one = [mon("A", 3840, 2160, 2.0, 0, true), mon("B", 1920, 1080, 1.0, 3840, false)];
        assert_eq!(mode_now(&missing, &one_to_one), ScaleMode::Native);

        let saved = |scale: f64| Saved {
            output: "X".into(), w: 1920, h: 1080, rate: 60.0, layout: Some((scale, "normal".into(), 0, 0)), primary: None,
        };
        assert_eq!(mode_for_restore_from(None, &[saved(2.0), saved(1.0)]), ScaleMode::Uniform);
        assert_eq!(mode_for_restore_from(None, &[saved(2.0), saved(2.0)]), ScaleMode::Native);
        assert_eq!(mode_for_restore_from(None, &[saved(1.0)]), ScaleMode::Native);
        let f = ScalesFile { mode: ScaleMode::Native, ..Default::default() };
        assert_eq!(mode_for_restore_from(Some(f), &[saved(2.0), saved(1.0)]), ScaleMode::Native);
        let _ = std::fs::remove_dir_all(missing.parent().unwrap());
    }

    #[test]
    fn scale_only_changes_switch_no_mode() {
        let now = [mon("A", 3840, 2160, 2.0, 0, true), mon("B", 1920, 1080, 1.0, 3840, false)];
        let mut want = now.clone();
        want[1].scale = 1.25;
        assert!(scale_only(&want, &now));
        want[1].rate = 75.0;
        assert!(!scale_only(&want, &now), "a new rate is a mode switch");
        let mut moved = now.clone();
        moved[1].rect.x = 0;
        moved[1].rect.y = 2160;
        assert!(!scale_only(&moved, &now));
        let mut scaled_now = now.clone();
        scaled_now[1].rect.w = 3840;
        assert!(!scale_only(&scaled_now, &scaled_now), "leaving GPU scaling needs RandR");
        assert!(mixed_possible(&now));
        assert!(!mixed_possible(&now[..1]));
    }
}
