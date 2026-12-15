//! Power-user panels & modal dialogs for NFUA File Explorer Wave 2:
//! - Batch Rename (`F2` on >= 2 selected items): Numbered template + Find & Replace + collision detection
//! - Details / Preview Pane (`Alt+P`): large thumbnail, live async folder size, `ffprobe` media metadata,
//!   image dimensions, interactive 1..5 star rating, and inline editable `user.xdg.tags`
//! - Image Convert / Resize Modal (PNG / JPEG / WebP, quality slider, max edge resize, strip metadata)
//! - Busy Unlocker Modal (`/proc/*/fd` + `lsof`/`fuser` locking process finder + End process & Retry)
//! - Recycle Bin Properties Modal (per-drive max MB / immediate-delete toggle / confirmation / Empty)
//! - NTFS Fast Startup Banner (`nfua-diskmgmt --ntfs-state <mount> --json` non-blocking probe)

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN};
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::Value;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::dialogs_ui::{
    draw_button, draw_checkbox, draw_flat_input, draw_radio, draw_text_top, edit_text_key,
    hit_rect, sp, ModalWin, XK_TAB,
};
use crate::fs_ops::{self, DirEntryItem, DriveInfo, FileJobHandle, TrashLimit, TrashLocationInfo};
use crate::icons::ExplorerIcons;
use crate::render::{HitRect, LineEditState};
use crate::theme_pal::{ExplorerPalette, Rgb};

// ===========================================================================
// 1. Batch Rename (Numbered Template + Find & Replace + Collision-Safe)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchRenameMode {
    Numbered,
    FindReplace,
}

#[derive(Debug, Clone)]
pub struct NumberedOpts {
    pub template: String,
    pub start: u32,
    pub padding: u32,
    pub keep_ext: bool,
}

impl Default for NumberedOpts {
    fn default() -> Self {
        Self {
            template: "{name}_{n}".to_string(),
            start: 1,
            padding: 2,
            keep_ext: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FindReplaceOpts {
    pub find: String,
    pub replace: String,
    pub case_sensitive: bool,
    pub include_ext: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRenameRow {
    pub old_path: PathBuf,
    pub old_name: String,
    pub new_name: String,
    pub collision: bool,
    pub invalid: bool,
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

fn format_padded(n: u32, padding: u32) -> String {
    if padding > 0 {
        format!("{:0width$}", n, width = padding as usize)
    } else {
        n.to_string()
    }
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let hay_chars: Vec<char> = haystack.chars().collect();
    let needle_low: Vec<char> = needle.to_lowercase().chars().collect();
    if needle_low.is_empty() {
        return haystack.to_string();
    }
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while i < hay_chars.len() {
        let mut matched = false;
        if i + needle_low.len() <= hay_chars.len() {
            let slice: String = hay_chars[i..i + needle_low.len()].iter().collect();
            if slice.to_lowercase() == needle.to_lowercase() {
                out.push_str(replacement);
                i += needle_low.len();
                matched = true;
            }
        }
        if !matched {
            out.push(hay_chars[i]);
            i += 1;
        }
    }
    out
}

/// Compute live before -> after batch rename preview with collision & validity checks.
pub fn preview_batch_rename(
    paths: &[PathBuf],
    mode: BatchRenameMode,
    num: &NumberedOpts,
    rep: &FindReplaceOpts,
) -> Vec<BatchRenameRow> {
    let mut rows = Vec::with_capacity(paths.len());
    let batch_sources: HashSet<PathBuf> = paths.iter().cloned().collect();

    for (i, p) in paths.iter().enumerate() {
        let old_name = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let is_dir = p.is_dir();
        let (stem, dot_ext) = if is_dir {
            (old_name.as_str(), "")
        } else {
            split_stem_ext(&old_name)
        };
        let ext_no_dot = dot_ext.trim_start_matches('.');

        let new_name = match mode {
            BatchRenameMode::Numbered => {
                let tpl = num.template.trim();
                let n_str = format_padded(num.start.saturating_add(i as u32), num.padding);
                let has_ext_tok = tpl.contains("{ext}");
                let base_tpl = if tpl.is_empty() { "File" } else { tpl };
                let mut rendered = base_tpl
                    .replace("{name}", stem)
                    .replace("{n}", &n_str)
                    .replace("{ext}", ext_no_dot)
                    .replace('#', &n_str);
                if !base_tpl.contains("{n}") && !base_tpl.contains('#') {
                    rendered = format!("{rendered} ({n_str})");
                }
                if num.keep_ext && !has_ext_tok && !dot_ext.is_empty() {
                    rendered.push_str(dot_ext);
                }
                rendered
            }
            BatchRenameMode::FindReplace => {
                if rep.find.is_empty() {
                    old_name.clone()
                } else if rep.include_ext || is_dir {
                    if rep.case_sensitive {
                        old_name.replace(&rep.find, &rep.replace)
                    } else {
                        replace_case_insensitive(&old_name, &rep.find, &rep.replace)
                    }
                } else {
                    let new_stem = if rep.case_sensitive {
                        stem.replace(&rep.find, &rep.replace)
                    } else {
                        replace_case_insensitive(stem, &rep.find, &rep.replace)
                    };
                    format!("{new_stem}{dot_ext}")
                }
            }
        };

        let invalid = new_name.is_empty()
            || new_name == "."
            || new_name == ".."
            || new_name.contains('/')
            || new_name.contains('\0');
        rows.push(BatchRenameRow {
            old_path: p.clone(),
            old_name,
            new_name,
            collision: false,
            invalid,
        });
    }

    // Detect duplicate destinations within the batch (keyed by parent dir + new_name)
    let mut dest_counts: HashMap<PathBuf, usize> = HashMap::new();
    for r in &rows {
        let dest = r
            .old_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(&r.new_name);
        *dest_counts.entry(dest).or_insert(0) += 1;
    }

    for r in &mut rows {
        let dest = r
            .old_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(&r.new_name);
        let dup_in_batch = dest_counts.get(&dest).copied().unwrap_or(0) > 1;
        let exists_outside = dest != r.old_path
            && !batch_sources.contains(&dest)
            && (dest.exists() || fs::symlink_metadata(&dest).is_ok());
        r.collision = dup_in_batch || exists_outside;
    }

    rows
}

/// Execute a validated batch rename collision-safely. Returns `(old_path, new_path)` pairs for Undo.
pub fn execute_batch_rename(rows: &[BatchRenameRow]) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if rows.iter().any(|r| r.invalid) {
        return Err("One or more target names are invalid.".into());
    }
    if rows.iter().any(|r| r.collision) {
        return Err("Target name collision detected.".into());
    }
    let pairs: Vec<(PathBuf, PathBuf)> = rows
        .iter()
        .filter(|r| r.old_name != r.new_name)
        .map(|r| {
            let dest = r
                .old_path
                .parent()
                .unwrap_or(Path::new("."))
                .join(&r.new_name);
            (r.old_path.clone(), dest)
        })
        .collect();
    fs_ops::safe_batch_rename_pairs(&pairs)
}

#[allow(clippy::too_many_arguments)]
pub fn show_batch_rename_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    paths: &[PathBuf],
    repaint_parent: &mut dyn FnMut(),
) -> Option<Vec<(PathBuf, PathBuf)>> {
    if paths.len() < 2 {
        return None;
    }
    let is_en = i18n::active_locale() == "en";
    let title = if is_en {
        format!("Batch Rename ({} items)", paths.len())
    } else {
        format!(
            "{} ({})",
            i18n::tr("Batch Rename"),
            crate::status_info::format_count_for(&i18n::active_locale(), paths.len())
        )
    };
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, &title, 620, 560, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);

    let mut mode = BatchRenameMode::Numbered;
    let first_stem = paths
        .first()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(|n| split_stem_ext(n).0.to_string())
        .unwrap_or_else(|| "File".into());
    let mut num = NumberedOpts {
        template: format!("{first_stem}_{{n}}"),
        start: 1,
        padding: 2,
        keep_ext: true,
    };
    let mut rep = FindReplaceOpts::default();
    let mut focus_field: usize = 0; // 0 = template, 1 = find, 2 = replace
    let mut scroll_rows: usize = 0;
    let mut sb_drag_grab: Option<i32> = None;
    let mut sb_hovered = false;
    let mut hover_id: i32 = -1;
    let mut err_msg = String::new();
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let rows = preview_batch_rename(paths, mode, &num, &rep);
        let has_conflict = rows.iter().any(|r| r.collision || r.invalid);
        let changed_count = rows.iter().filter(|r| r.old_name != r.new_name).count();

        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let content_w = w - pad * 2;
        let lbl_tpl = i18n::tr("Template:");
        let lbl_start = i18n::tr("Start at:");
        let lbl_digits = i18n::tr("Digits:");
        let lbl_keep_ext = i18n::tr("Keep extension");
        let lbl_find_rep = i18n::tr("Find & Replace");
        let lbl_find = i18n::tr("Find:");
        let lbl_replace = i18n::tr("Replace:");
        let lbl_case = i18n::tr("Case-sensitive");
        let lbl_inc_ext = i18n::tr("Replace in extension");
        let lbl_cur_name = i18n::tr("Current name");
        let lbl_new_name = i18n::tr("New name");
        let lbl_rename = i18n::tr("Rename");
        let lbl_cancel = i18n::tr("Cancel");
        let mut lbl_w = sp(84, scale);
        for l in [lbl_tpl, lbl_start, lbl_find, lbl_replace] {
            lbl_w = lbl_w.max(text.measure_width(l, 12.0, scale, FontRole::UiRegular) + sp(14, scale));
        }
        lbl_w = lbl_w.min(sp(140, scale));
        let inp_h = sp(26, scale);

        let r_num_y = sp(14, scale);
        let r_num_rect = (pad, r_num_y, sp(220, scale), sp(22, scale));
        let tpl_y = r_num_y + sp(26, scale);
        let tpl_rect = (pad + lbl_w, tpl_y, content_w - lbl_w, inp_h);
        let step_y = tpl_y + sp(32, scale);
        let start_minus = (pad + lbl_w, step_y, sp(26, scale), sp(24, scale));
        let start_plus = (pad + lbl_w + sp(76, scale), step_y, sp(26, scale), sp(24, scale));
        let digits_lbl_x = start_plus.0 + start_plus.2 + sp(14, scale);
        let digits_lbl_w = text.measure_width(lbl_digits.as_ref(), 12.0, scale, FontRole::UiRegular);
        let pad_minus = (digits_lbl_x + digits_lbl_w + sp(8, scale), step_y, sp(26, scale), sp(24, scale));
        let pad_plus = (pad_minus.0 + sp(64, scale), step_y, sp(26, scale), sp(24, scale));
        let keep_ext_x = pad_plus.0 + pad_plus.2 + sp(14, scale);
        let keep_ext_rect = (keep_ext_x, step_y, (w - pad - keep_ext_x).max(sp(90, scale)), sp(24, scale));

        let r_rep_y = step_y + sp(34, scale);
        let r_rep_rect = (pad, r_rep_y, sp(220, scale), sp(22, scale));
        let find_y = r_rep_y + sp(26, scale);
        let find_rect = (pad + lbl_w, find_y, content_w - lbl_w, inp_h);
        let repl_y = find_y + sp(32, scale);
        let repl_rect = (pad + lbl_w, repl_y, content_w - lbl_w, inp_h);
        let opt_y = repl_y + sp(30, scale);
        let case_w = sp(150, scale)
            .max(text.measure_width(lbl_case.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(28, scale));
        let case_rect = (pad + lbl_w, opt_y, case_w.min(content_w - lbl_w - sp(120, scale)), sp(22, scale));
        let ext_x = case_rect.0 + case_rect.2 + sp(12, scale);
        let ext_rect = (ext_x, opt_y, (w - pad - ext_x).max(sp(100, scale)), sp(22, scale));

        let tbl_y = opt_y + sp(30, scale);
        let btn_h = sp(28, scale);
        let cancel_w = sp(92, scale)
            .max(text.measure_width(lbl_cancel.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(22, scale));
        let ok_w = sp(92, scale)
            .max(text.measure_width(lbl_rename.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(22, scale));
        let btn_y = h - sp(42, scale);
        let warn_y = btn_y - sp(24, scale);
        let tbl_h = (warn_y - sp(8, scale) - tbl_y).max(sp(120, scale));
        let tbl_rect = (pad, tbl_y, content_w, tbl_h);

        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        let head_h = sp(24, scale);
        let row_h = sp(22, scale);
        let vis_rows = ((tbl_h - head_h) / row_h).max(1) as usize;
        let max_scroll = rows.len().saturating_sub(vis_rows);
        scroll_rows = scroll_rows.min(max_scroll);
        let sb_w_vis = sp(10, scale);
        let sb_track_h = (tbl_rect.3 - head_h - t1 * 2).max(1);
        let tbl_sb = VScrollbar::from_counts(
            tbl_rect.0 + tbl_rect.2 - sb_w_vis - t1,
            tbl_rect.1 + head_h + t1,
            sb_w_vis,
            sb_track_h,
            vis_rows as i32,
            rows.len() as i32,
            scroll_rows as i32,
            VScrollbar::min_thumb_px(sb_w_vis, sb_track_h),
            sp(16, scale).max(16),
        );

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            // Numbered Template Section
            draw_radio(&mut dlg.surf, pal, r_num_rect.0, r_num_rect.1 + sp(4, scale), mode == BatchRenameMode::Numbered, scale);
            let num_hdr = if is_en {
                "Numbered template  ({name}, {n}, {ext})".to_string()
            } else {
                format!("{} ({{name}}, {{n}}, {{ext}})", lbl_tpl.trim_end_matches(':'))
            };
            draw_text_top(&mut dlg.surf, text, &num_hdr, r_num_rect.0 + sp(20, scale), r_num_rect.1 + sp(3, scale), w - pad, 12.0, scale, FontRole::UiBold, pal.text);

            draw_text_top(&mut dlg.surf, text, lbl_tpl, pad + sp(6, scale), tpl_y + sp(5, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, pal.dim);
            draw_flat_input(&mut dlg.surf, text, pal, tpl_rect, &num.template, "{name}_{n}", focus_field == 0, false, 0, scale);

            draw_text_top(&mut dlg.surf, text, lbl_start, pad + sp(6, scale), step_y + sp(4, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, pal.dim);
            draw_button(&mut dlg.surf, text, pal, start_minus.0, start_minus.1, start_minus.2, start_minus.3, "-", hover_id == 10, false, num.start > 0, scale);
            let s_val = num.start.to_string();
            let sw = text.measure_width(&s_val, 12.0, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &s_val, start_minus.0 + start_minus.2 + (sp(50, scale) - sw) / 2, step_y + sp(4, scale), start_plus.0, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_button(&mut dlg.surf, text, pal, start_plus.0, start_plus.1, start_plus.2, start_plus.3, "+", hover_id == 11, false, true, scale);

            draw_text_top(&mut dlg.surf, text, lbl_digits, digits_lbl_x, step_y + sp(4, scale), pad_minus.0, 12.0, scale, FontRole::UiRegular, pal.dim);
            draw_button(&mut dlg.surf, text, pal, pad_minus.0, pad_minus.1, pad_minus.2, pad_minus.3, "-", hover_id == 12, false, num.padding > 0, scale);
            let p_val = num.padding.to_string();
            let pw_m = text.measure_width(&p_val, 12.0, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &p_val, pad_minus.0 + pad_minus.2 + (sp(38, scale) - pw_m) / 2, step_y + sp(4, scale), pad_plus.0, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_button(&mut dlg.surf, text, pal, pad_plus.0, pad_plus.1, pad_plus.2, pad_plus.3, "+", hover_id == 13, false, num.padding < 8, scale);

            draw_checkbox(&mut dlg.surf, pal, keep_ext_rect.0, keep_ext_rect.1 + sp(5, scale), num.keep_ext, scale);
            draw_text_top(&mut dlg.surf, text, lbl_keep_ext, keep_ext_rect.0 + sp(20, scale), keep_ext_rect.1 + sp(4, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            // Find & Replace Section
            draw_radio(&mut dlg.surf, pal, r_rep_rect.0, r_rep_rect.1 + sp(4, scale), mode == BatchRenameMode::FindReplace, scale);
            draw_text_top(&mut dlg.surf, text, lbl_find_rep, r_rep_rect.0 + sp(20, scale), r_rep_rect.1 + sp(3, scale), w - pad, 12.0, scale, FontRole::UiBold, pal.text);

            draw_text_top(&mut dlg.surf, text, lbl_find, pad + sp(6, scale), find_y + sp(5, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, pal.dim);
            let ph_find = i18n::tr("Text to find");
            draw_flat_input(&mut dlg.surf, text, pal, find_rect, &rep.find, ph_find, focus_field == 1, false, 0, scale);

            draw_text_top(&mut dlg.surf, text, lbl_replace, pad + sp(6, scale), repl_y + sp(5, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, pal.dim);
            let ph_rep = i18n::tr("Replacement text");
            draw_flat_input(&mut dlg.surf, text, pal, repl_rect, &rep.replace, ph_rep, focus_field == 2, false, 0, scale);

            draw_checkbox(&mut dlg.surf, pal, case_rect.0, case_rect.1 + sp(4, scale), rep.case_sensitive, scale);
            draw_text_top(&mut dlg.surf, text, lbl_case, case_rect.0 + sp(20, scale), case_rect.1 + sp(3, scale), ext_rect.0, 12.0, scale, FontRole::UiRegular, pal.text);
            draw_checkbox(&mut dlg.surf, pal, ext_rect.0, ext_rect.1 + sp(4, scale), rep.include_ext, scale);
            draw_text_top(&mut dlg.surf, text, lbl_inc_ext, ext_rect.0 + sp(20, scale), ext_rect.1 + sp(3, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            // Preview Table
            dlg.surf.fill_rect(tbl_rect.0, tbl_rect.1, tbl_rect.2, tbl_rect.3, pal.bg);
            dlg.surf.stroke_rect(tbl_rect.0, tbl_rect.1, tbl_rect.2, tbl_rect.3, t1, pal.border);
            let tbl_content_right = tbl_sb
                .map(|sb| sb.track_x)
                .unwrap_or(tbl_rect.0 + tbl_rect.2 - t1);
            let tbl_usable_w = (tbl_content_right - (tbl_rect.0 + t1)).max(0);
            let mid_x = tbl_rect.0 + t1 + tbl_usable_w / 2;
            dlg.surf.fill_rect(tbl_rect.0 + t1, tbl_rect.1 + t1, tbl_rect.2 - t1 * 2, head_h, pal.chrome);
            dlg.surf.fill_rect(tbl_rect.0 + t1, tbl_rect.1 + head_h, tbl_rect.2 - t1 * 2, t1, pal.rule);
            dlg.surf.fill_rect(mid_x, tbl_rect.1 + t1, t1, tbl_rect.3 - t1 * 2, pal.rule);
            draw_text_top(&mut dlg.surf, text, lbl_cur_name, tbl_rect.0 + sp(8, scale), tbl_rect.1 + sp(5, scale), mid_x - sp(6, scale), 11.5, scale, FontRole::UiBold, pal.head_text);
            draw_text_top(&mut dlg.surf, text, lbl_new_name, mid_x + sp(8, scale), tbl_rect.1 + sp(5, scale), tbl_content_right - sp(6, scale), 11.5, scale, FontRole::UiBold, pal.head_text);

            let old_avail_w = (mid_x - sp(6, scale) - (tbl_rect.0 + sp(8, scale))).max(sp(40, scale));
            let new_avail_w = (tbl_content_right - sp(6, scale) - (mid_x + sp(8, scale))).max(sp(40, scale));
            let mut ry = tbl_rect.1 + head_h + t1;
            for r in rows.iter().skip(scroll_rows).take(vis_rows) {
                if r.collision || r.invalid {
                    dlg.surf.blend_rect(tbl_rect.0 + t1, ry, tbl_usable_w, row_h, pal.warn, 45);
                }
                let old_el = text.elide_right(&r.old_name, old_avail_w, 11.5, scale, FontRole::UiRegular);
                let new_el = text.elide_right(&r.new_name, new_avail_w, 11.5, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &old_el, tbl_rect.0 + sp(8, scale), ry + sp(4, scale), mid_x - sp(6, scale), 11.5, scale, FontRole::UiRegular, pal.text);
                let new_col = if r.collision || r.invalid {
                    pal.warn
                } else if r.new_name != r.old_name {
                    pal.link
                } else {
                    pal.dim
                };
                draw_text_top(&mut dlg.surf, text, &new_el, mid_x + sp(8, scale), ry + sp(4, scale), tbl_content_right - sp(6, scale), 11.5, scale, FontRole::UiRegular, new_col);
                ry += row_h;
            }
            if let Some(sb) = tbl_sb {
                dlg.surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                let hcol = if sb_drag_grab.is_some() || sb_hovered {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                dlg.surf.fill_rect(
                    sb.track_x + t1,
                    sb.thumb_y,
                    (sb.track_w - t1 * 2).max(2),
                    sb.thumb_h,
                    hcol,
                );
            }

            let warn_txt: &str = if !err_msg.is_empty() {
                err_msg.as_str()
            } else if rows.iter().any(|r| r.invalid) {
                if is_en {
                    "Invalid file name (cannot be empty or contain '/')."
                } else {
                    i18n::tr("Error")
                }
            } else if rows.iter().any(|r| r.collision) {
                if is_en {
                    "Name collision detected — adjust template or pattern before renaming."
                } else {
                    i18n::tr("Warning")
                }
            } else {
                ""
            };
            if !warn_txt.is_empty() {
                draw_text_top(&mut dlg.surf, text, warn_txt, pad, warn_y, w - pad, 11.5, scale, FontRole::UiBold, pal.warn);
            } else {
                let info = if is_en {
                    format!("{changed_count} of {} items will be renamed.", rows.len())
                } else {
                    format!(
                        "{}: {changed_count} / {}",
                        lbl_rename,
                        crate::status_info::format_count_for(&i18n::active_locale(), rows.len())
                    )
                };
                draw_text_top(&mut dlg.surf, text, &info, pad, warn_y, w - pad, 11.5, scale, FontRole::UiRegular, pal.dim);
            }

            let can_ok = !has_conflict && changed_count > 0;
            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, lbl_rename, hover_id == 1, true, can_ok, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, lbl_cancel, hover_id == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        match conn.poll_for_event() {
            Ok(Some(ev)) => match ev {
                Event::Expose(e) if e.window == dlg.win => need_draw = true,
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if let Some(grab) = sb_drag_grab {
                        if let Some(sb) = tbl_sb {
                            let ns = sb.drag_scroll(my, grab) as usize;
                            if ns != scroll_rows {
                                scroll_rows = ns;
                                need_draw = true;
                            }
                        }
                    } else {
                        let nsb = tbl_sb.is_some_and(|sb| sb.hit_track(mx, my));
                        let nh = if hit_rect(mx, my, ok_r) {
                            1
                        } else if hit_rect(mx, my, cancel_r) {
                            2
                        } else if hit_rect(mx, my, start_minus) {
                            10
                        } else if hit_rect(mx, my, start_plus) {
                            11
                        } else if hit_rect(mx, my, pad_minus) {
                            12
                        } else if hit_rect(mx, my, pad_plus) {
                            13
                        } else {
                            -1
                        };
                        if nh != hover_id || nsb != sb_hovered {
                            hover_id = nh;
                            sb_hovered = nsb;
                            need_draw = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.event == dlg.win && br.detail == 1 => {
                    if sb_drag_grab.take().is_some() {
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == dlg.win => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if b.detail == 4 {
                        scroll_rows = scroll_rows.saturating_sub(2);
                        need_draw = true;
                    } else if b.detail == 5 {
                        scroll_rows = (scroll_rows + 2).min(max_scroll);
                        need_draw = true;
                    } else if b.detail == 1 {
                        if let Some(sb) = tbl_sb {
                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                sb_drag_grab = Some(grab);
                                sb_hovered = true;
                                if let Some(ns) = jumped {
                                    scroll_rows = ns as usize;
                                }
                                need_draw = true;
                                continue;
                            }
                        }
                        if hit_rect(mx, my, ok_r) && !has_conflict && changed_count > 0 {
                            match execute_batch_rename(&rows) {
                                Ok(pairs) => return Some(pairs),
                                Err(e) => {
                                    err_msg = e;
                                    need_draw = true;
                                }
                            }
                        } else if hit_rect(mx, my, cancel_r) {
                            return None;
                        } else if hit_rect(mx, my, r_num_rect) {
                            mode = BatchRenameMode::Numbered;
                            focus_field = 0;
                            need_draw = true;
                        } else if hit_rect(mx, my, r_rep_rect) {
                            mode = BatchRenameMode::FindReplace;
                            focus_field = 1;
                            need_draw = true;
                        } else if hit_rect(mx, my, tpl_rect) {
                            mode = BatchRenameMode::Numbered;
                            focus_field = 0;
                            need_draw = true;
                        } else if hit_rect(mx, my, find_rect) {
                            mode = BatchRenameMode::FindReplace;
                            focus_field = 1;
                            need_draw = true;
                        } else if hit_rect(mx, my, repl_rect) {
                            mode = BatchRenameMode::FindReplace;
                            focus_field = 2;
                            need_draw = true;
                        } else if hit_rect(mx, my, start_minus) && num.start > 0 {
                            mode = BatchRenameMode::Numbered;
                            num.start -= 1;
                            need_draw = true;
                        } else if hit_rect(mx, my, start_plus) {
                            mode = BatchRenameMode::Numbered;
                            num.start = num.start.saturating_add(1);
                            need_draw = true;
                        } else if hit_rect(mx, my, pad_minus) && num.padding > 0 {
                            mode = BatchRenameMode::Numbered;
                            num.padding -= 1;
                            need_draw = true;
                        } else if hit_rect(mx, my, pad_plus) && num.padding < 8 {
                            mode = BatchRenameMode::Numbered;
                            num.padding += 1;
                            need_draw = true;
                        } else if hit_rect(mx, my, keep_ext_rect) {
                            mode = BatchRenameMode::Numbered;
                            num.keep_ext = !num.keep_ext;
                            need_draw = true;
                        } else if hit_rect(mx, my, case_rect) {
                            mode = BatchRenameMode::FindReplace;
                            rep.case_sensitive = !rep.case_sensitive;
                            need_draw = true;
                        } else if hit_rect(mx, my, ext_rect) {
                            mode = BatchRenameMode::FindReplace;
                            rep.include_ext = !rep.include_ext;
                            need_draw = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    let alt = (mods & 8) != 0;
                    if ks == XK_ESCAPE {
                        return None;
                    } else if ks == XK_RETURN {
                        if !has_conflict && changed_count > 0 {
                            match execute_batch_rename(&rows) {
                                Ok(pairs) => return Some(pairs),
                                Err(e) => {
                                    err_msg = e;
                                    need_draw = true;
                                }
                            }
                        }
                    } else if ks == XK_TAB {
                        focus_field = (focus_field + 1) % 3;
                        mode = if focus_field == 0 {
                            BatchRenameMode::Numbered
                        } else {
                            BatchRenameMode::FindReplace
                        };
                        need_draw = true;
                    } else {
                        let buf = match focus_field {
                            0 => {
                                mode = BatchRenameMode::Numbered;
                                &mut num.template
                            }
                            1 => {
                                mode = BatchRenameMode::FindReplace;
                                &mut rep.find
                            }
                            _ => {
                                mode = BatchRenameMode::FindReplace;
                                &mut rep.replace
                            }
                        };
                        if edit_text_key(buf, crate::typed_char(conn, kp.detail, u16::from(kp.state)), ks, ctrl, alt) {
                            err_msg.clear();
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            },
            Ok(None) => std::thread::sleep(Duration::from_millis(8)),
            Err(_) => return None,
        }
    }
}

// ===========================================================================
// 2. Details / Preview Pane (`Alt+P`)
// ===========================================================================

pub fn fmt_duration(secs: f64) -> String {
    let total = secs.round().max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Probe image dimensions (native via `image`) or audio/video metadata via `ffprobe`.
pub fn probe_media_metadata(path: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let ext = fs_ops::ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    if fs_ops::is_image_ext(&ext) {
        if let Ok((w, h)) = image::image_dimensions(path) {
            out.push(("Dimensions".into(), format!("{w} \u{00d7} {h}")));
        }
        return out;
    }
    if !fs_ops::is_video_ext(&ext) && !fs_ops::is_audio_ext(&ext) {
        return out;
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let file_arg = format!("file:{}", abs.display());
    let Ok(res) = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "--",
            &file_arg,
        ])
        .stdin(Stdio::null())
        .output()
    else {
        return out;
    };
    if !res.status.success() {
        return out;
    }
    let Ok(val) = serde_json::from_slice::<Value>(&res.stdout) else {
        return out;
    };
    if let Some(fmt) = val.get("format") {
        if let Some(dur) = fmt
            .get("duration")
            .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()))
        {
            if dur > 0.0 {
                out.push(("Length".into(), fmt_duration(dur)));
            }
        }
    }
    if let Some(streams) = val.get("streams").and_then(Value::as_array) {
        if let Some(v) = streams.iter().find(|s| {
            s.get("codec_type").and_then(Value::as_str) == Some("video")
                && s.get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    == 0
        }) {
            if let (Some(w), Some(h)) = (
                v.get("width").and_then(Value::as_u64),
                v.get("height").and_then(Value::as_u64),
            ) {
                out.push(("Resolution".into(), format!("{w} \u{00d7} {h}")));
            }
            if let Some(rate) = v
                .get("avg_frame_rate")
                .or_else(|| v.get("r_frame_rate"))
                .and_then(Value::as_str)
            {
                if let Some((n_s, d_s)) = rate.split_once('/') {
                    if let (Ok(n), Ok(d)) = (n_s.parse::<f64>(), d_s.parse::<f64>()) {
                        if d > 0.0 && n > 0.0 {
                            let fps = n / d;
                            out.push(("Frame rate".into(), format!("{fps:.2} fps")));
                        }
                    }
                }
            }
            if let Some(codec) = v.get("codec_name").and_then(Value::as_str) {
                let mut cs = codec.to_uppercase();
                if let Some(pf) = v.get("pix_fmt").and_then(Value::as_str) {
                    if pf.ends_with("10le") || pf.ends_with("10be") {
                        cs.push_str(" 10-bit");
                    }
                }
                if let Some(ct) = v.get("color_transfer").and_then(Value::as_str) {
                    if ct == "smpte2084" || ct == "arib-std-b67" {
                        cs.push_str(" HDR");
                    }
                }
                out.push(("Video".into(), cs));
            }
        }
        if let Some(a) = streams
            .iter()
            .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"))
        {
            let codec = a
                .get("codec_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_uppercase();
            let ch_s = match a.get("channels").and_then(Value::as_u64) {
                Some(1) => "mono".to_string(),
                Some(2) => "stereo".to_string(),
                Some(6) => "5.1".to_string(),
                Some(8) => "7.1".to_string(),
                Some(n) => format!("{n} ch"),
                None => String::new(),
            };
            let audio_s = format!("{codec} {ch_s}").trim().to_string();
            if !audio_s.is_empty() {
                out.push(("Audio".into(), audio_s));
            }
        }
    }
    if let Some(br) = val
        .get("format")
        .and_then(|f| f.get("bit_rate"))
        .and_then(|v| v.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v.as_u64()))
    {
        if br > 0 {
            let s = if br >= 1_000_000 {
                format!("{:.1} Mbps", br as f64 / 1_000_000.0)
            } else {
                format!("{} kbps", br / 1000)
            };
            out.push(("Bitrate".into(), s));
        }
    }
    out
}

type FolderStatsRx = mpsc::Receiver<(u64, u64, usize, usize, bool)>;
type MediaInfoRx = mpsc::Receiver<(u64, Vec<(String, String)>, Option<IconPixmap>)>;

pub struct DetailsPaneState {
    pub visible: bool,
    pub width_log: i32,
    pub generation: u64,
    pub target_paths: Vec<PathBuf>,
    pub title: String,
    pub kind: String,
    pub icon_name: String,
    pub is_dir: bool,
    pub file_size: Option<u64>,
    pub mtime: Option<i64>,
    pub folder_stats: Option<(u64, usize, usize, bool)>,
    pub media_rows: Vec<(String, String)>,
    pub preview_pix: Option<IconPixmap>,
    pub rating: u8,
    pub tags: Vec<String>,
    pub tags_editing: bool,
    pub tags_edit: LineEditState,
    folder_rx: Option<FolderStatsRx>,
    folder_cancel: Option<Arc<AtomicBool>>,
    media_rx: Option<MediaInfoRx>,
}

impl Default for DetailsPaneState {
    fn default() -> Self {
        Self {
            visible: false,
            width_log: 260,
            generation: 0,
            target_paths: Vec::new(),
            title: String::new(),
            kind: String::new(),
            icon_name: "folder".into(),
            is_dir: false,
            file_size: None,
            mtime: None,
            folder_stats: None,
            media_rows: Vec::new(),
            preview_pix: None,
            rating: 0,
            tags: Vec::new(),
            tags_editing: false,
            tags_edit: LineEditState::default(),
            folder_rx: None,
            folder_cancel: None,
            media_rx: None,
        }
    }
}

impl DetailsPaneState {
    pub fn new(visible: bool) -> Self {
        Self {
            visible,
            ..Default::default()
        }
    }

    pub fn cancel_workers(&mut self) {
        if let Some(c) = self.folder_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.folder_rx = None;
        self.media_rx = None;
    }

    pub fn sync_selection(
        &mut self,
        selected: &[&DirEntryItem],
        folder_title: &str,
        folder_path: Option<&Path>,
        scale: f32,
    ) {
        let new_paths: Vec<PathBuf> = selected.iter().map(|e| e.path.clone()).collect();
        if new_paths == self.target_paths && !(new_paths.is_empty() && self.title != folder_title) {
            return;
        }
        self.cancel_workers();
        self.generation = self.generation.wrapping_add(1);
        let gen = self.generation;
        self.target_paths = new_paths;
        self.folder_stats = None;
        self.media_rows.clear();
        self.preview_pix = None;
        self.tags_editing = false;

        if selected.is_empty() {
            self.title = folder_title.to_string();
            self.kind = if folder_path.is_some() { "Folder".into() } else { String::new() };
            self.icon_name = "folder".into();
            self.is_dir = folder_path.is_some();
            self.file_size = None;
            self.mtime = None;
            self.rating = 0;
            self.tags.clear();
            self.tags_edit = LineEditState::default();
            return;
        }

        if selected.len() > 1 {
            let nd = selected.iter().filter(|e| e.is_dir).count();
            let nf = selected.len() - nd;
            self.title = format!("{} items selected", selected.len());
            self.kind = format!("{nf} files, {nd} folders");
            self.icon_name = "file".into();
            self.is_dir = nd > 0;
            self.file_size = if nd == 0 {
                Some(selected.iter().map(|e| e.size).sum())
            } else {
                None
            };
            self.mtime = None;
            self.rating = 0;
            let mut merged_tags: Vec<String> = Vec::new();
            for e in selected {
                for t in fs_ops::get_tags(&e.path) {
                    if !merged_tags.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
                        merged_tags.push(t);
                    }
                }
            }
            self.tags = merged_tags;
            self.tags_edit = LineEditState::from_end(self.tags.join(", "));
            return;
        }

        let e = selected[0];
        self.title = e.name.clone();
        self.kind = e.kind_label.clone();
        self.icon_name = e.icon_name.clone();
        self.is_dir = e.is_dir;
        self.file_size = (!e.is_dir).then_some(e.size);
        self.mtime = (e.mtime > 0).then_some(e.mtime);
        self.rating = fs_ops::get_rating(&e.path);
        self.tags = fs_ops::get_tags(&e.path);
        self.tags_edit = LineEditState::from_end(self.tags.join(", "));

        let p = e.path.clone();
        if e.is_dir && p.is_dir() {
            let cancel = Arc::new(AtomicBool::new(false));
            let c2 = Arc::clone(&cancel);
            let (tx, rx) = mpsc::channel();
            self.folder_cancel = Some(cancel);
            self.folder_rx = Some(rx);
            std::thread::spawn(move || {
                fs_ops::folder_stats_with_disk_stream(&[p], 80_000, &c2, |logical, _, files, dirs, done| {
                    let _ = tx.send((gen, logical, files, dirs, done));
                });
            });
        } else if !e.is_dir && p.is_file() {
            let target_px = sp(190, scale).clamp(96, 384) as u32;
            let (tx, rx) = mpsc::channel();
            self.media_rx = Some(rx);
            std::thread::spawn(move || {
                let rows = probe_media_metadata(&p);
                let ext = fs_ops::ext_of(p.file_name().and_then(|s| s.to_str()).unwrap_or(""));
                let pix = if crate::icons::is_thumbable_ext(&ext) {
                    crate::icons::decode_media_thumb(&p, target_px)
                } else {
                    None
                };
                let _ = tx.send((gen, rows, pix));
            });
        }
    }

    /// Poll async folder size and media metadata workers. Returns true if UI needs redraw.
    pub fn poll_async(&mut self) -> bool {
        let mut dirty = false;
        if let Some(ref rx) = self.folder_rx {
            while let Ok((gen, logical, files, dirs, done)) = rx.try_recv() {
                if gen == self.generation {
                    self.folder_stats = Some((logical, files, dirs, done));
                    dirty = true;
                }
            }
        }
        if let Some(ref rx) = self.media_rx {
            while let Ok((gen, rows, pix)) = rx.try_recv() {
                if gen == self.generation {
                    self.media_rows = rows;
                    self.preview_pix = pix;
                    dirty = true;
                }
            }
        }
        dirty
    }

    pub fn apply_star_click(&mut self, star: u8) -> bool {
        if self.target_paths.is_empty() {
            return false;
        }
        let next = if self.rating == star { 0 } else { star.min(5) };
        for p in &self.target_paths {
            let _ = fs_ops::set_rating(p, next);
        }
        self.rating = next;
        true
    }

    pub fn commit_tags(&mut self) -> bool {
        self.tags_editing = false;
        if self.target_paths.is_empty() {
            return false;
        }
        let parsed = fs_ops::parse_tag_list(&self.tags_edit.text);
        if self.target_paths.len() == 1 {
            let _ = fs_ops::set_tags(&self.target_paths[0], &parsed);
        } else {
            for p in &self.target_paths {
                let mut cur = fs_ops::get_tags(p);
                for t in &parsed {
                    if !cur.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                        cur.push(t.clone());
                    }
                }
                let _ = fs_ops::set_tags(p, &cur);
            }
        }
        self.tags = parsed;
        self.tags_edit = LineEditState::from_end(self.tags.join(", "));
        true
    }
}

/// Render the right-hand Details / Preview Pane into `rect`.
#[allow(clippy::too_many_arguments)]
pub fn render_details_pane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    pane: &DetailsPaneState,
    hover_id: Option<&str>,
    rect: (i32, i32, i32, i32),
    hits: &mut Vec<HitRect>,
) {
    let (rx, ry, rw, rh) = rect;
    let t1 = sp(1, scale).max(1);
    surf.fill_rect(rx, ry, rw, rh, pal.nav);
    surf.fill_rect(rx, ry, t1, rh, pal.splitter);

    let pad = sp(14, scale);
    let ix = rx + pad;
    let iw = (rw - pad * 2).max(sp(60, scale));
    let mut y = ry + pad;

    // 1. Preview thumbnail or 96px icon
    let prev_box_h = sp(150, scale).min((rh / 3).max(sp(80, scale)));
    if let Some(ref pix) = pane.preview_pix {
        let bx = ix + (iw - pix.w as i32).max(0) / 2;
        let by = y + (prev_box_h - pix.h as i32).max(0) / 2;
        surf.blit_icon(bx, by, pix);
    } else {
        let ic_sz = sp(72, scale) as u32;
        if let Some(pix) = icons.load(&pane.icon_name, ic_sz) {
            let bx = ix + (iw - pix.w as i32) / 2;
            let by = y + (prev_box_h - pix.h as i32) / 2;
            surf.blit_icon(bx, by, &pix);
        }
    }
    y += prev_box_h + sp(8, scale);

    // 2. Title & Type
    let is_en = i18n::active_locale() == "en";
    let disp_title = if pane.target_paths.len() > 1 && !is_en {
        format!(
            "{} {}",
            i18n::tr("Items:"),
            crate::status_info::format_count_for(&i18n::active_locale(), pane.target_paths.len())
        )
    } else {
        pane.title.clone()
    };
    let title_el = text.elide_right(&disp_title, iw, 13.5, scale, FontRole::UiBold);
    draw_text_top(surf, text, &title_el, ix, y, ix + iw, 13.5, scale, FontRole::UiBold, pal.text);
    y += sp(22, scale);
    if !pane.kind.is_empty() {
        let disp_kind = if pane.target_paths.len() > 1 && !is_en {
            std::borrow::Cow::Borrowed(i18n::tr("Multiple Types"))
        } else {
            i18n::tr_dyn(&pane.kind)
        };
        let k_el = text.elide_right(disp_kind.as_ref(), iw, 11.5, scale, FontRole::UiRegular);
        draw_text_top(surf, text, &k_el, ix, y, ix + iw, 11.5, scale, FontRole::UiRegular, pal.dim);
        y += sp(20, scale);
    }
    surf.fill_rect(ix, y, iw, t1, pal.rule);
    y += sp(10, scale);

    // 3. Key-value metadata rows
    let lbl_size = i18n::tr("Size");
    let lbl_mod = i18n::tr("Modified");
    let lbl_rat = i18n::tr("Rating");
    let lbl_tags = i18n::tr("Tags");
    fn tr_media_key(k: &str, is_en: bool) -> std::borrow::Cow<'_, str> {
        if is_en {
            return std::borrow::Cow::Borrowed(k);
        }
        match k {
            "Dimensions" | "Resolution" => std::borrow::Cow::Borrowed(i18n::tr("Display resolution")),
            "Frame rate" => std::borrow::Cow::Borrowed(i18n::tr("Refresh rate")),
            other => i18n::tr_dyn(other),
        }
    }
    let mut lbl_w = sp(76, scale);
    for l in [lbl_size, lbl_mod, lbl_rat, lbl_tags] {
        lbl_w = lbl_w.max(text.measure_width(l, 11.5, scale, FontRole::UiRegular) + sp(10, scale));
    }
    for (k, _) in &pane.media_rows {
        let tk = tr_media_key(k, is_en);
        lbl_w = lbl_w.max(text.measure_width(tk.as_ref(), 11.5, scale, FontRole::UiRegular) + sp(10, scale));
    }
    lbl_w = lbl_w.min((iw * 45) / 100);
    let val_x = ix + lbl_w;
    let val_w = (iw - lbl_w).max(sp(40, scale));
    let row_step = sp(20, scale);

    let draw_kv = |surf: &mut ShmSurface, te: &mut TextEngine, k: &str, v: &str, yy: &mut i32| {
        if *yy + row_step > ry + rh - sp(90, scale) {
            return;
        }
        let ke = te.elide_right(k, (val_x - ix - sp(4, scale)).max(sp(24, scale)), 11.5, scale, FontRole::UiRegular);
        draw_text_top(surf, te, &ke, ix, *yy, val_x - sp(4, scale), 11.5, scale, FontRole::UiRegular, pal.dim);
        let ve = te.elide_right(v, val_w, 11.5, scale, FontRole::UiRegular);
        draw_text_top(surf, te, &ve, val_x, *yy, ix + iw, 11.5, scale, FontRole::UiRegular, pal.text);
        *yy += row_step;
    };

    if let Some(sz) = pane.file_size {
        draw_kv(surf, text, lbl_size, &fs_ops::fmt_size(sz), &mut y);
    } else if pane.is_dir && pane.target_paths.len() == 1 {
        let s = match pane.folder_stats {
            Some((bytes, files, _, true)) => {
                if is_en {
                    format!("{} ({} files)", fs_ops::fmt_size(bytes), fs_ops::fmt_num_commas(files as u64))
                } else {
                    format!(
                        "{} ({})",
                        fs_ops::fmt_size(bytes),
                        crate::status_info::format_count_for(&i18n::active_locale(), files)
                    )
                }
            }
            Some((bytes, files, _, false)) => {
                format!("{} ({}...) ", fs_ops::fmt_size(bytes), fs_ops::fmt_num_commas(files as u64))
            }
            None => i18n::tr("Calculating...").to_owned(),
        };
        draw_kv(surf, text, lbl_size, &s, &mut y);
    }
    if let Some(mt) = pane.mtime {
        draw_kv(surf, text, lbl_mod, &fs_ops::fmt_mtime(mt), &mut y);
    }
    for (k, v) in &pane.media_rows {
        let tk = tr_media_key(k, is_en);
        draw_kv(surf, text, tk.as_ref(), v, &mut y);
    }

    // 4. Interactive Star Rating (1..5) & Tags editor (when >= 1 item selected)
    if !pane.target_paths.is_empty() && y + sp(70, scale) <= ry + rh {
        y += sp(6, scale);
        surf.fill_rect(ix, y, iw, t1, pal.rule);
        y += sp(10, scale);

        draw_text_top(surf, text, lbl_rat, ix, y + sp(2, scale), val_x - sp(4, scale), 11.5, scale, FontRole::UiRegular, pal.dim);
        let star_w = sp(20, scale);
        let star_h = sp(20, scale);
        let hov_star: Option<u8> = hover_id
            .and_then(|id| id.strip_prefix("dpane:star:"))
            .and_then(|s| s.parse::<u8>().ok());
        let active_stars = hov_star.unwrap_or(pane.rating);
        for s in 1u8..=5 {
            let sx = val_x + (s as i32 - 1) * star_w;
            let filled = s <= active_stars;
            let glyph = if filled { "\u{2605}" } else { "\u{2606}" };
            let col: Rgb = if filled { (240, 185, 25) } else { pal.dim };
            draw_text_top(surf, text, glyph, sx, y, sx + star_w, 14.0, scale, FontRole::UiRegular, col);
            hits.push(HitRect {
                id: format!("dpane:star:{s}"),
                x: sx,
                y,
                w: star_w,
                h: star_h,
            });
        }
        y += sp(28, scale);

        draw_text_top(surf, text, lbl_tags, ix, y + sp(5, scale), val_x - sp(4, scale), 11.5, scale, FontRole::UiRegular, pal.dim);
        let tags_r = (val_x, y, val_w, sp(26, scale));
        let disp_tags = if pane.tags_editing {
            pane.tags_edit.text.clone()
        } else {
            pane.tags.join(", ")
        };
        let tags_ph = if is_en {
            "Add tags (comma-separated)"
        } else {
            lbl_tags
        };
        draw_flat_input(
            surf,
            text,
            pal,
            tags_r,
            &disp_tags,
            tags_ph,
            pane.tags_editing,
            false,
            0,
            scale,
        );
        hits.push(HitRect {
            id: "dpane:tags".into(),
            x: tags_r.0,
            y: tags_r.1,
            w: tags_r.2,
            h: tags_r.3,
        });
    }
}

// ===========================================================================
// 3. Image Convert / Resize Modal
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormatChoice {
    Png,
    Jpeg,
    Webp,
}

impl ImageFormatChoice {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Webp => "WebP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageConvertParams {
    pub format: ImageFormatChoice,
    pub quality: u8,
    pub max_edge: Option<u32>,
}

/// Convert and/or resize an image safely without clobbering the original file.
pub fn convert_resize_image(
    src: &Path,
    dest: &Path,
    params: &ImageConvertParams,
) -> Result<PathBuf, String> {
    if fs_ops::fenced_out(src) || fs_ops::fenced_out(dest) {
        return Err("outside test fence".into());
    }
    if !src.is_file() {
        return Err("Source image not found.".into());
    }
    let src_canon = fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let dest_parent = dest.parent().unwrap_or(Path::new("."));
    let dest_canon = fs::canonicalize(dest_parent)
        .map(|p| p.join(dest.file_name().unwrap_or_default()))
        .unwrap_or_else(|_| dest.to_path_buf());
    if src_canon == dest_canon {
        return Err("Output path must differ from source file.".into());
    }

    let mut img = image::open(src).map_err(|e| format!("Could not decode image: {e}"))?;
    let (ow, oh) = img.dimensions();
    if ow == 0 || oh == 0 || ow > 16384 || oh > 16384 {
        return Err("Image dimensions exceed safety limit.".into());
    }
    if let Some(max_e) = params.max_edge {
        if max_e > 0 && (ow > max_e || oh > max_e) {
            img = img.resize(max_e, max_e, FilterType::Lanczos3);
        }
    }

    fs::create_dir_all(dest_parent).map_err(|e| e.to_string())?;
    let tmp = dest.with_extension(format!("tmp.{}.{}", std::process::id(), params.format.ext()));
    let save_res: Result<(), String> = match params.format {
        ImageFormatChoice::Png => img
            .save_with_format(&tmp, ImageFormat::Png)
            .map_err(|e| format!("PNG save failed: {e}")),
        ImageFormatChoice::Jpeg => {
            let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
            let mut out_file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut out_file,
                params.quality.clamp(10, 100),
            );
            enc.encode_image(&rgb)
                .map_err(|e| format!("JPEG encode failed: {e}"))
        }
        ImageFormatChoice::Webp => {
            // Try cwebp for lossy quality control; fall back to native lossless WebP encoder.
            let tmp_png = dest.with_extension(format!("tmp-in.{}.png", std::process::id()));
            let used_cwebp = if img.save_with_format(&tmp_png, ImageFormat::Png).is_ok() {
                let ok = Command::new("cwebp")
                    .args([
                        "-quiet",
                        "-q",
                        &params.quality.clamp(10, 100).to_string(),
                    ])
                    .arg(&tmp_png)
                    .arg("-o")
                    .arg(&tmp)
                    .stdin(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                let _ = fs::remove_file(&tmp_png);
                ok && tmp.is_file()
            } else {
                false
            };
            if used_cwebp {
                Ok(())
            } else {
                img.save_with_format(&tmp, ImageFormat::WebP)
                    .map_err(|e| format!("WebP save failed: {e}"))
            }
        }
    };

    if let Err(e) = save_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })?;
    Ok(dest.to_path_buf())
}

#[allow(clippy::too_many_arguments)]
pub fn show_image_convert_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    src_path: &Path,
    repaint_parent: &mut dyn FnMut(),
) -> Option<PathBuf> {
    let is_en = i18n::active_locale() == "en";
    let dlg_title = i18n::tr("Convert / Resize Image");
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, dlg_title, 470, 360, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let dims = image::image_dimensions(src_path).ok();
    let src_name = src_path.file_name().and_then(|s| s.to_str()).unwrap_or("image");
    let stem = split_stem_ext(src_name).0.to_string();
    let dir = src_path.parent().unwrap_or(Path::new(".")).to_path_buf();

    let mut fmt = ImageFormatChoice::Jpeg;
    let mut quality: u8 = 90;
    let mut resize_idx: usize = 0; // 0=Orig, 1=50%, 2=1920, 3=1280, 4=800, 5=Custom
    let mut custom_px = String::from("1920");
    let mut out_name = fs_ops::unique_path(&dir, &format!("{stem}_converted.{}", fmt.ext()))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("converted.jpg")
        .to_string();
    let mut focus_field: usize = 0; // 0=output, 1=custom_px
    let mut err_msg = String::new();
    let mut hover_id: i32 = -1;
    let mut dragging_slider = false;
    let mut need_draw = true;
    let mut mapped = false;

    let half_edge = dims.map(|(w, h)| (w.max(h) / 2).max(1)).unwrap_or(1024);
    let resize_labels = [
        i18n::tr("Original").to_owned(),
        format!("50% ({half_edge}px)"),
        "1920px".to_string(),
        "1280px".to_string(),
        "800px".to_string(),
        i18n::tr("Custom").to_owned(),
    ];

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let cw = w - pad * 2;
        let lbl_fmt = i18n::tr("Format:");
        let lbl_edge = i18n::tr("Max edge:");
        let lbl_qual = i18n::tr("Quality:");
        let lbl_out = i18n::tr("Output:");
        let lbl_conv = i18n::tr("Convert");
        let lbl_cancel = i18n::tr("Cancel");
        let mut lbl_w = sp(78, scale);
        for l in [lbl_fmt, lbl_edge, lbl_qual, lbl_out] {
            lbl_w = lbl_w.max(text.measure_width(l, 12.0, scale, FontRole::UiRegular) + sp(12, scale));
        }
        lbl_w = lbl_w.min(sp(130, scale));

        let src_y = sp(16, scale);
        let fmt_y = sp(48, scale);
        let res_y = sp(88, scale);
        let cust_y = sp(124, scale);
        let qual_y = sp(166, scale);
        let out_y = sp(206, scale);
        let err_y = sp(248, scale);
        let btn_h = sp(28, scale);
        let cancel_w = sp(90, scale)
            .max(text.measure_width(lbl_cancel.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(20, scale));
        let ok_w = sp(90, scale)
            .max(text.measure_width(lbl_conv.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(20, scale));
        let btn_y = h - sp(42, scale);
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, btn_y, ok_w, btn_h);

        let fmt_rects: [(ImageFormatChoice, (i32, i32, i32, i32)); 3] = [
            (ImageFormatChoice::Png, (pad + lbl_w, fmt_y, sp(82, scale), sp(26, scale))),
            (ImageFormatChoice::Jpeg, (pad + lbl_w + sp(90, scale), fmt_y, sp(82, scale), sp(26, scale))),
            (ImageFormatChoice::Webp, (pad + lbl_w + sp(180, scale), fmt_y, sp(82, scale), sp(26, scale))),
        ];

        let mut res_rects = Vec::with_capacity(6);
        let mut rx_cur = pad + lbl_w;
        for (i, rl) in resize_labels.iter().enumerate() {
            let min_rw = if i == 1 { sp(86, scale) } else { sp(62, scale) };
            let rw_btn = min_rw.max(text.measure_width(rl, 12.0, scale, FontRole::UiRegular) + sp(16, scale));
            if i == 4 {
                rx_cur = pad + lbl_w;
            }
            let ry_btn = if i < 4 { res_y } else { cust_y };
            res_rects.push((i, (rx_cur, ry_btn, rw_btn, sp(24, scale))));
            rx_cur += rw_btn + sp(6, scale);
        }
        let cust_inp_x = res_rects.get(5).map_or(pad + lbl_w + sp(142, scale), |(_, r)| r.0 + r.2 + sp(8, scale));
        let custom_inp_r = (cust_inp_x, cust_y, sp(110, scale).min((w - pad - cust_inp_x).max(sp(60, scale))), sp(24, scale));
        let lossless_lbl = i18n::tr("Lossless");
        let qual_right_w = sp(44, scale)
            .max(text.measure_width(lossless_lbl.as_ref(), 11.5, scale, FontRole::UiRegular) + sp(10, scale));
        let slider_r = (pad + lbl_w, qual_y + sp(4, scale), (cw - lbl_w - qual_right_w).max(sp(80, scale)), sp(18, scale));
        let out_inp_r = (pad + lbl_w, out_y, cw - lbl_w, sp(26, scale));

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            let src_lbl = i18n::tr("Source");
            let src_info = match dims {
                Some((dw, dh)) => format!("{src_lbl}: {src_name}  ({dw} \u{00d7} {dh})"),
                None => format!("{src_lbl}: {src_name}"),
            };
            let si_el = text.elide_right(&src_info, cw, 12.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &si_el, pad, src_y, w - pad, 12.0, scale, FontRole::UiBold, pal.text);

            draw_text_top(&mut dlg.surf, text, lbl_fmt, pad, fmt_y + sp(5, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, pal.dim);
            for (idx, (choice, r)) in fmt_rects.iter().enumerate() {
                draw_button(
                    &mut dlg.surf,
                    text,
                    pal,
                    r.0,
                    r.1,
                    r.2,
                    r.3,
                    choice.label(),
                    hover_id == 10 + idx as i32,
                    *choice == fmt,
                    true,
                    scale,
                );
            }

            draw_text_top(&mut dlg.surf, text, lbl_edge, pad, res_y + sp(4, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, pal.dim);
            for (idx, r) in &res_rects {
                draw_button(
                    &mut dlg.surf,
                    text,
                    pal,
                    r.0,
                    r.1,
                    r.2,
                    r.3,
                    &resize_labels[*idx],
                    hover_id == 20 + *idx as i32,
                    *idx == resize_idx,
                    true,
                    scale,
                );
            }
            if resize_idx == 5 {
                draw_flat_input(&mut dlg.surf, text, pal, custom_inp_r, &custom_px, "px", focus_field == 1, false, 0, scale);
            }

            let qual_en = fmt != ImageFormatChoice::Png;
            draw_text_top(&mut dlg.surf, text, lbl_qual, pad, qual_y + sp(4, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, if qual_en { pal.dim } else { pal.disabled });
            let gy = slider_r.1 + slider_r.3 / 2;
            dlg.surf.fill_rect(slider_r.0, gy, slider_r.2, sp(2, scale).max(2), pal.slider_groove);
            let frac = (quality.saturating_sub(10) as f32 / 90.0).clamp(0.0, 1.0);
            let kw = sp(10, scale);
            let kx = slider_r.0 + ((slider_r.2 - kw) as f32 * frac).round() as i32;
            dlg.surf.fill_rect(kx, slider_r.1 + sp(1, scale), kw, slider_r.3 - sp(2, scale), if qual_en { pal.accent } else { pal.disabled });
            let q_txt = if qual_en { format!("{quality}%") } else { lossless_lbl.to_owned() };
            draw_text_top(&mut dlg.surf, text, &q_txt, slider_r.0 + slider_r.2 + sp(8, scale), qual_y + sp(4, scale), w - pad, 11.5, scale, FontRole::UiRegular, pal.text);

            draw_text_top(&mut dlg.surf, text, lbl_out, pad, out_y + sp(5, scale), pad + lbl_w, 12.0, scale, FontRole::UiRegular, pal.dim);
            draw_flat_input(&mut dlg.surf, text, pal, out_inp_r, &out_name, "output_name.jpg", focus_field == 0, false, 0, scale);

            if !err_msg.is_empty() {
                let el = text.elide_right(&err_msg, cw, 11.5, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &el, pad, err_y, w - pad, 11.5, scale, FontRole::UiRegular, pal.warn);
            } else if is_en {
                let note = i18n::tr("Saves cleanly alongside the original file (metadata stripped).");
                draw_text_top(&mut dlg.surf, text, note, pad, err_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
            } else {
                let note = i18n::tr("Original video files are never overwritten.");
                draw_text_top(&mut dlg.surf, text, note, pad, err_y, w - pad, 11.0, scale, FontRole::UiRegular, pal.dim);
            }

            dlg.surf.fill_rect(pad, btn_y - sp(10, scale), cw, t1, pal.rule);
            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, lbl_conv, hover_id == 1, true, !out_name.trim().is_empty(), scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, lbl_cancel, hover_id == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let run_now = |fmt: ImageFormatChoice, quality: u8, resize_idx: usize, custom_px: &str, out_name: &str| -> Result<PathBuf, String> {
            let trimmed = out_name.trim();
            if trimmed.is_empty() || trimmed.contains('/') {
                return Err("Enter a valid output file name.".into());
            }
            let max_edge = match resize_idx {
                0 => None,
                1 => Some(half_edge),
                2 => Some(1920),
                3 => Some(1280),
                4 => Some(800),
                _ => match custom_px.trim().parse::<u32>() {
                    Ok(v) if (16..=16384).contains(&v) => Some(v),
                    _ => return Err("Custom max edge must be 16..16384 px.".into()),
                },
            };
            let dest = dir.join(trimmed);
            convert_resize_image(
                src_path,
                &dest,
                &ImageConvertParams {
                    format: fmt,
                    quality,
                    max_edge,
                },
            )
        };

        let update_quality_from_x = |mx: i32, q: &mut u8| {
            let frac = ((mx - slider_r.0) as f32 / slider_r.2.max(1) as f32).clamp(0.0, 1.0);
            *q = (10.0 + frac * 90.0).round() as u8;
        };

        match conn.poll_for_event() {
            Ok(Some(ev)) => match ev {
                Event::Expose(e) if e.window == dlg.win => need_draw = true,
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    return None;
                }
                Event::ButtonRelease(b) if b.event == dlg.win && b.detail == 1 => {
                    dragging_slider = false;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if dragging_slider && fmt != ImageFormatChoice::Png {
                        update_quality_from_x(mx, &mut quality);
                        need_draw = true;
                        continue;
                    }
                    let mut nh = -1;
                    if hit_rect(mx, my, ok_r) {
                        nh = 1;
                    } else if hit_rect(mx, my, cancel_r) {
                        nh = 2;
                    } else {
                        for (i, (_, r)) in fmt_rects.iter().enumerate() {
                            if hit_rect(mx, my, *r) {
                                nh = 10 + i as i32;
                            }
                        }
                        for (i, r) in &res_rects {
                            if hit_rect(mx, my, *r) {
                                nh = 20 + *i as i32;
                            }
                        }
                    }
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == dlg.win && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if hit_rect(mx, my, ok_r) {
                        match run_now(fmt, quality, resize_idx, &custom_px, &out_name) {
                            Ok(p) => return Some(p),
                            Err(e) => {
                                err_msg = e;
                                need_draw = true;
                            }
                        }
                    } else if hit_rect(mx, my, cancel_r) {
                        return None;
                    } else if hit_rect(mx, my, slider_r) && fmt != ImageFormatChoice::Png {
                        dragging_slider = true;
                        update_quality_from_x(mx, &mut quality);
                        need_draw = true;
                    } else if hit_rect(mx, my, out_inp_r) {
                        focus_field = 0;
                        need_draw = true;
                    } else if resize_idx == 5 && hit_rect(mx, my, custom_inp_r) {
                        focus_field = 1;
                        need_draw = true;
                    } else {
                        for (choice, r) in &fmt_rects {
                            if hit_rect(mx, my, *r) {
                                fmt = *choice;
                                out_name = fs_ops::unique_path(&dir, &format!("{stem}_converted.{}", fmt.ext()))
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("converted")
                                    .to_string();
                                err_msg.clear();
                                need_draw = true;
                            }
                        }
                        for (i, r) in &res_rects {
                            if hit_rect(mx, my, *r) {
                                resize_idx = *i;
                                if resize_idx == 5 {
                                    focus_field = 1;
                                }
                                err_msg.clear();
                                need_draw = true;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    let alt = (mods & 8) != 0;
                    if ks == XK_ESCAPE {
                        return None;
                    } else if ks == XK_RETURN {
                        match run_now(fmt, quality, resize_idx, &custom_px, &out_name) {
                            Ok(p) => return Some(p),
                            Err(e) => {
                                err_msg = e;
                                need_draw = true;
                            }
                        }
                    } else {
                        let buf = if focus_field == 1 && resize_idx == 5 {
                            &mut custom_px
                        } else {
                            &mut out_name
                        };
                        if edit_text_key(buf, crate::typed_char(conn, kp.detail, u16::from(kp.state)), ks, ctrl, alt) {
                            err_msg.clear();
                            need_draw = true;
                        }
                    }
                }
                _ => {}
            },
            Ok(None) => std::thread::sleep(Duration::from_millis(8)),
            Err(_) => return None,
        }
    }
}

// ===========================================================================
// 4. Busy Unlocker Modal (Find locking processes via /proc/*/fd + lsof + Retry)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockingProcess {
    pub pid: u32,
    pub comm: String,
    pub user: String,
}

const PROTECTED_COMMS: &[&str] = &[
    "systemd",
    "init",
    "xorg",
    "xfce4-session",
    "xfwm4",
    "lightdm",
    "dbus-daemon",
    "pipewire",
];

pub fn is_busy_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("busy")
        || low.contains("ebusy")
        || low.contains("in use")
        || low.contains("resource busy")
}

/// Inspect `/proc/*/fd` and `/proc/*/cwd` (plus `lsof` supplement) for processes locking `target`.
pub fn find_locking_processes(target: &Path) -> Vec<LockingProcess> {
    let self_pid = std::process::id();
    let canon = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let mut found: HashMap<u32, LockingProcess> = HashMap::new();

    if let Ok(rd) = fs::read_dir("/proc") {
        for ent in rd.flatten() {
            let Some(pid_s) = ent.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(pid) = pid_s.parse::<u32>() else {
                continue;
            };
            if pid <= 1 || pid == self_pid {
                continue;
            }
            let pdir = ent.path();
            let mut hits = false;
            if let Ok(cwd) = fs::read_link(pdir.join("cwd")) {
                if cwd == canon || cwd.starts_with(&canon) {
                    hits = true;
                }
            }
            if !hits {
                if let Ok(fds) = fs::read_dir(pdir.join("fd")) {
                    for fd in fds.flatten() {
                        if let Ok(link) = fs::read_link(fd.path()) {
                            if link == canon || link.starts_with(&canon) {
                                hits = true;
                                break;
                            }
                        }
                    }
                }
            }
            if hits {
                let comm = fs::read_to_string(pdir.join("comm"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if PROTECTED_COMMS.iter().any(|c| comm.eq_ignore_ascii_case(c)) {
                    continue;
                }
                let uid = fs::metadata(&pdir)
                    .map(|m| std::os::unix::fs::MetadataExt::uid(&m))
                    .unwrap_or(0);
                let (user, _) = fs_ops::owner_group_names(uid, 0);
                found.insert(pid, LockingProcess { pid, comm, user });
            }
        }
    }

    // Supplement with `lsof -F pcu` if available
    if let Ok(out) = Command::new("lsof")
        .args(["-F", "pcu", "--"])
        .arg(&canon)
        .stdin(Stdio::null())
        .output()
    {
        let mut cur_pid: Option<u32> = None;
        let mut cur_comm = String::new();
        let mut cur_user = String::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(p) = line.strip_prefix('p') {
                if let Some(pid) = cur_pid.take() {
                    if pid > 1
                        && pid != self_pid
                        && !PROTECTED_COMMS.iter().any(|c| cur_comm.eq_ignore_ascii_case(c))
                    {
                        found.entry(pid).or_insert(LockingProcess {
                            pid,
                            comm: cur_comm.clone(),
                            user: cur_user.clone(),
                        });
                    }
                }
                cur_pid = p.parse::<u32>().ok();
                cur_comm.clear();
                cur_user.clear();
            } else if let Some(c) = line.strip_prefix('c') {
                cur_comm = c.to_string();
            } else if let Some(u) = line.strip_prefix('L') {
                cur_user = u.to_string();
            }
        }
        if let Some(pid) = cur_pid {
            if pid > 1
                && pid != self_pid
                && !PROTECTED_COMMS.iter().any(|c| cur_comm.eq_ignore_ascii_case(c))
            {
                found.entry(pid).or_insert(LockingProcess {
                    pid,
                    comm: cur_comm,
                    user: cur_user,
                });
            }
        }
    }

    let mut list: Vec<LockingProcess> = found.into_values().collect();
    list.sort_by_key(|p| p.pid);
    list
}

/// Terminate a specific locking process by PID (never kills by name, never kills self/protected).
pub fn terminate_process(pid: u32, force: bool) -> Result<(), String> {
    if fs_ops::is_automated_session() {
        return Err("Refusing to terminate live processes during automated session".into());
    }
    if pid <= 1 || pid == std::process::id() {
        return Err("Refusing to terminate protected PID".into());
    }
    let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if PROTECTED_COMMS.iter().any(|c| comm.eq_ignore_ascii_case(c)) {
        return Err(format!("Refusing to terminate protected process {comm}"));
    }
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// Modal dialog listing processes holding open handles on `target`. Returns `true` if user clicks `Retry`.
#[allow(clippy::too_many_arguments)]
pub fn show_busy_unlocker_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    target: &Path,
    error_msg: &str,
    repaint_parent: &mut dyn FnMut(),
) -> bool {
    let is_en = i18n::active_locale() == "en";
    let dlg_title = i18n::tr("Item in Use");
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, dlg_title, 520, 380, scale) else {
        return false;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let mut procs = find_locking_processes(target);
    let mut sel_idx: Option<usize> = (!procs.is_empty()).then_some(0);
    let mut status_msg = String::new();
    let mut hover_id: i32 = -1;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let cw = w - pad * 2;
        let tbl_y = sp(72, scale);
        let act_y = h - sp(82, scale);
        let btn_y = h - sp(42, scale);
        let btn_h = sp(26, scale);
        let tbl_h = (act_y - sp(10, scale) - tbl_y).max(sp(100, scale));
        let tbl_r = (pad, tbl_y, cw, tbl_h);

        let lbl_ref = i18n::tr("Refresh");
        let lbl_end = i18n::tr("End process");
        let lbl_force = i18n::tr("Force kill");
        let lbl_retry = i18n::tr("Retry");
        let lbl_cancel = i18n::tr("Cancel");
        let mut btn_measure = |min_log: i32, lbl: &str| {
            sp(min_log, scale).max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + sp(18, scale))
        };
        let ref_r = (pad, act_y, btn_measure(82, lbl_ref), btn_h);
        let end_r = (ref_r.0 + ref_r.2 + sp(8, scale), act_y, btn_measure(106, lbl_end), btn_h);
        let force_r = (end_r.0 + end_r.2 + sp(8, scale), act_y, btn_measure(106, lbl_force), btn_h);

        let cancel_w = btn_measure(88, lbl_cancel);
        let retry_w = btn_measure(88, lbl_retry);
        let cancel_r = (w - pad - cancel_w, btn_y, cancel_w, btn_h);
        let retry_r = (cancel_r.0 - sp(8, scale) - retry_w, btn_y, retry_w, btn_h);
        let head_h = sp(24, scale);
        let row_h = sp(22, scale);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);

            let line1 = if error_msg.is_empty() {
                i18n::tr("Target is busy and cannot be completed right now.").to_owned()
            } else {
                error_msg.to_string()
            };
            let l1e = text.elide_right(&line1, cw, 12.0, scale, FontRole::UiBold);
            draw_text_top(&mut dlg.surf, text, &l1e, pad, sp(14, scale), w - pad, 12.0, scale, FontRole::UiBold, pal.warn);
            let line2 = if is_en {
                format!("Processes holding '{}':", target.display())
            } else {
                format!("{}: {}", i18n::tr("Process"), target.display())
            };
            let l2e = text.elide_right(&line2, cw, 11.5, scale, FontRole::UiRegular);
            draw_text_top(&mut dlg.surf, text, &l2e, pad, sp(38, scale), w - pad, 11.5, scale, FontRole::UiRegular, pal.text);

            dlg.surf.fill_rect(tbl_r.0, tbl_r.1, tbl_r.2, tbl_r.3, pal.bg);
            dlg.surf.stroke_rect(tbl_r.0, tbl_r.1, tbl_r.2, tbl_r.3, t1, pal.border);
            dlg.surf.fill_rect(tbl_r.0 + t1, tbl_r.1 + t1, tbl_r.2 - t1 * 2, head_h, pal.chrome);
            dlg.surf.fill_rect(tbl_r.0 + t1, tbl_r.1 + head_h, tbl_r.2 - t1 * 2, t1, pal.rule);
            let c_pid = sp(72, scale);
            let c_user = sp(110, scale);
            let c_proc = (tbl_r.2 - c_pid - c_user).max(sp(80, scale));
            let col_pid = i18n::tr("PID");
            let col_proc = i18n::tr("Process");
            let col_user = i18n::tr("User");
            draw_text_top(&mut dlg.surf, text, col_pid, tbl_r.0 + sp(8, scale), tbl_r.1 + sp(5, scale), tbl_r.0 + c_pid, 11.5, scale, FontRole::UiBold, pal.head_text);
            draw_text_top(&mut dlg.surf, text, col_proc, tbl_r.0 + c_pid + sp(8, scale), tbl_r.1 + sp(5, scale), tbl_r.0 + c_pid + c_proc, 11.5, scale, FontRole::UiBold, pal.head_text);
            draw_text_top(&mut dlg.surf, text, col_user, tbl_r.0 + c_pid + c_proc + sp(8, scale), tbl_r.1 + sp(5, scale), tbl_r.0 + tbl_r.2 - sp(6, scale), 11.5, scale, FontRole::UiBold, pal.head_text);

            if procs.is_empty() {
                let empty_p = i18n::tr("No open user file handles found (a kernel mount or another user may hold it).");
                draw_text_top(
                    &mut dlg.surf,
                    text,
                    empty_p,
                    tbl_r.0 + sp(10, scale),
                    tbl_r.1 + head_h + sp(14, scale),
                    tbl_r.0 + tbl_r.2 - sp(10, scale),
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            } else {
                let mut ry = tbl_r.1 + head_h + t1;
                for (i, pr) in procs.iter().enumerate() {
                    if ry + row_h > tbl_r.1 + tbl_r.3 {
                        break;
                    }
                    if sel_idx == Some(i) {
                        dlg.surf.fill_rect(tbl_r.0 + t1, ry, tbl_r.2 - t1 * 2, row_h, pal.selfocus);
                    }
                    draw_text_top(&mut dlg.surf, text, &pr.pid.to_string(), tbl_r.0 + sp(8, scale), ry + sp(4, scale), tbl_r.0 + c_pid, 11.5, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(&mut dlg.surf, text, &pr.comm, tbl_r.0 + c_pid + sp(8, scale), ry + sp(4, scale), tbl_r.0 + c_pid + c_proc, 11.5, scale, FontRole::UiRegular, pal.text);
                    draw_text_top(&mut dlg.surf, text, &pr.user, tbl_r.0 + c_pid + c_proc + sp(8, scale), ry + sp(4, scale), tbl_r.0 + tbl_r.2 - sp(6, scale), 11.5, scale, FontRole::UiRegular, pal.dim);
                    ry += row_h;
                }
            }

            let has_sel = sel_idx.is_some_and(|i| i < procs.len());
            draw_button(&mut dlg.surf, text, pal, ref_r.0, ref_r.1, ref_r.2, ref_r.3, lbl_ref, hover_id == 10, false, true, scale);
            draw_button(&mut dlg.surf, text, pal, end_r.0, end_r.1, end_r.2, end_r.3, lbl_end, hover_id == 11, false, has_sel, scale);
            draw_button(&mut dlg.surf, text, pal, force_r.0, force_r.1, force_r.2, force_r.3, lbl_force, hover_id == 12, false, has_sel, scale);

            if !status_msg.is_empty() {
                draw_text_top(&mut dlg.surf, text, &status_msg, pad, btn_y + sp(5, scale), retry_r.0 - sp(8, scale), 11.5, scale, FontRole::UiRegular, pal.dim);
            }

            draw_button(&mut dlg.surf, text, pal, retry_r.0, retry_r.1, retry_r.2, retry_r.3, lbl_retry, hover_id == 1, true, true, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, lbl_cancel, hover_id == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        match conn.poll_for_event() {
            Ok(Some(ev)) => match ev {
                Event::Expose(e) if e.window == dlg.win => need_draw = true,
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    return false;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, retry_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else if hit_rect(mx, my, ref_r) {
                        10
                    } else if hit_rect(mx, my, end_r) {
                        11
                    } else if hit_rect(mx, my, force_r) {
                        12
                    } else {
                        -1
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == dlg.win && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if hit_rect(mx, my, retry_r) {
                        return true;
                    } else if hit_rect(mx, my, cancel_r) {
                        return false;
                    } else if hit_rect(mx, my, ref_r) {
                        procs = find_locking_processes(target);
                        sel_idx = (!procs.is_empty()).then_some(0);
                        status_msg = format!("{} process(es) found.", procs.len());
                        need_draw = true;
                    } else if (hit_rect(mx, my, end_r) || hit_rect(mx, my, force_r)) && sel_idx.is_some() {
                        let force = hit_rect(mx, my, force_r);
                        if let Some(pr) = sel_idx.and_then(|i| procs.get(i)) {
                            match terminate_process(pr.pid, force) {
                                Ok(()) => {
                                    status_msg = format!("Sent {} to {} (PID {}).", if force { "SIGKILL" } else { "SIGTERM" }, pr.comm, pr.pid);
                                    std::thread::sleep(Duration::from_millis(120));
                                    procs = find_locking_processes(target);
                                    sel_idx = (!procs.is_empty()).then_some(0);
                                }
                                Err(e) => status_msg = e,
                            }
                            need_draw = true;
                        }
                    } else if hit_rect(mx, my, tbl_r) && my >= tbl_r.1 + head_h {
                        let idx = ((my - (tbl_r.1 + head_h)) / row_h) as usize;
                        if idx < procs.len() {
                            sel_idx = Some(idx);
                            need_draw = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        return false;
                    } else if ks == XK_RETURN {
                        return true;
                    }
                }
                _ => {}
            },
            Ok(None) => std::thread::sleep(Duration::from_millis(8)),
            Err(_) => return false,
        }
    }
}

// ===========================================================================
// 5. Recycle Bin Properties Modal
// ===========================================================================

#[derive(Debug, Clone)]
pub struct RecycleBinPropsOutcome {
    pub limits: HashMap<String, TrashLimit>,
    pub confirm_trash: bool,
    pub emptied: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn show_recycle_bin_properties_dialog(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    local_drives: &[DriveInfo],
    initial_limits: &HashMap<String, TrashLimit>,
    initial_confirm: bool,
    on_empty: &mut dyn FnMut() -> Arc<FileJobHandle>,
    repaint_parent: &mut dyn FnMut(),
) -> Option<RecycleBinPropsOutcome> {
    let is_en = i18n::active_locale() == "en";
    let dlg_title = i18n::tr("Recycle Bin Properties");
    let Ok(mut dlg) = ModalWin::open(conn, screen_num, parent, dlg_title, 520, 440, scale) else {
        return None;
    };
    let pkeys = PhysicalKeys::from_connection(conn);
    let locs: Vec<TrashLocationInfo> = fs_ops::trash_locations_info(local_drives, initial_limits);
    // Sizes are counted on a worker, one answer per location (`None` = still counting)
    let start_usage = || {
        let keys: Vec<String> = locs.iter().map(|l| l.key.clone()).collect();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for (i, key) in keys.iter().enumerate() {
                if tx.send((i, fs_ops::trash_used_bytes(key))).is_err() {
                    break;
                }
            }
        });
        rx
    };
    let mut usage_rx = start_usage();
    let mut used: Vec<Option<u64>> = vec![None; locs.len()];
    let mut emptying: Option<Arc<FileJobHandle>> = None;
    let mut policies: HashMap<String, TrashLimit> = locs
        .iter()
        .map(|l| (l.key.clone(), l.limit.clone()))
        .collect();
    let mut sel_row: usize = 0;
    let mut confirm = initial_confirm;
    let mut max_mb_buf = locs
        .first()
        .and_then(|l| l.limit.max_mb)
        .unwrap_or(4096)
        .to_string();
    let mut mb_focused = false;
    let mut emptied = false;
    let mut hover_id: i32 = -1;
    let mut need_draw = true;
    let mut mapped = false;

    loop {
        let (w, h) = (dlg.w, dlg.h);
        let pad = sp(16, scale);
        let t1 = sp(1, scale).max(1);
        let cw = w - pad * 2;
        let tbl_y = sp(38, scale);
        let tbl_h = sp(140, scale);
        let tbl_r = (pad, tbl_y, cw, tbl_h);
        let head_h = sp(24, scale);
        let row_h = sp(22, scale);

        let cur_key = locs.get(sel_row).map(|l| l.key.clone()).unwrap_or_else(|| "/".into());
        let cur_pol = policies.get(&cur_key).cloned().unwrap_or(TrashLimit {
            max_mb: Some(4096),
            immediate: false,
        });

        while let Ok((i, bytes)) = usage_rx.try_recv() {
            used[i] = Some(bytes);
            need_draw = true;
        }
        if emptying.as_ref().is_some_and(|j| !j.active.load(Ordering::SeqCst)) {
            emptying = None;
            usage_rx = start_usage();
            need_draw = true;
        }

        let set_y = tbl_y + tbl_h + sp(14, scale);
        let cust_lbl = i18n::tr("Custom max size (MB):");
        let cust_w = sp(130, scale)
            .max(text.measure_width(cust_lbl.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(26, scale));
        let r_cust = (pad, set_y + sp(24, scale), cust_w.min(cw - sp(114, scale)), sp(24, scale));
        let mb_inp = (pad + r_cust.2 + sp(10, scale), set_y + sp(22, scale), sp(100, scale), sp(26, scale));
        let r_imm = (pad, set_y + sp(54, scale), cw, sp(24, scale));
        let conf_r = (pad, set_y + sp(92, scale), cw, sp(24, scale));
        let empty_lbl = if emptying.is_some() {
            i18n::tr("Emptying...")
        } else {
            i18n::tr("Empty Recycle Bin")
        };
        let empty_w = sp(146, scale)
            .max(text.measure_width(empty_lbl.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(20, scale));
        let empty_r = (pad, set_y + sp(124, scale), empty_w, sp(28, scale));

        let ok_lbl = i18n::tr("OK");
        let cancel_lbl = i18n::tr("Cancel");
        let cancel_w = sp(86, scale)
            .max(text.measure_width(cancel_lbl.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(20, scale));
        let ok_w = sp(86, scale)
            .max(text.measure_width(ok_lbl.as_ref(), 12.0, scale, FontRole::UiRegular) + sp(20, scale));
        let bh = sp(26, scale);
        let by = h - sp(40, scale);
        let cancel_r = (w - pad - cancel_w, by, cancel_w, bh);
        let ok_r = (cancel_r.0 - sp(8, scale) - ok_w, by, ok_w, bh);

        if need_draw {
            need_draw = false;
            dlg.surf.fill_rect(0, 0, w, h, pal.dialog);
            let rb_loc_lbl = i18n::tr("Recycle Bin Location:");
            draw_text_top(&mut dlg.surf, text, rb_loc_lbl, pad, sp(14, scale), w - pad, 12.0, scale, FontRole::UiBold, pal.text);

            dlg.surf.fill_rect(tbl_r.0, tbl_r.1, tbl_r.2, tbl_r.3, pal.bg);
            dlg.surf.stroke_rect(tbl_r.0, tbl_r.1, tbl_r.2, tbl_r.3, t1, pal.border);
            dlg.surf.fill_rect(tbl_r.0 + t1, tbl_r.1 + t1, tbl_r.2 - t1 * 2, head_h, pal.chrome);
            dlg.surf.fill_rect(tbl_r.0 + t1, tbl_r.1 + head_h, tbl_r.2 - t1 * 2, t1, pal.rule);

            let c0 = sp(190, scale);
            let c1 = sp(86, scale);
            let c2 = sp(86, scale);
            let col_loc = i18n::tr("Location");
            let col_used = i18n::tr("Used");
            let col_free = if is_en {
                std::borrow::Cow::Borrowed("Free")
            } else {
                std::borrow::Cow::Owned(i18n::tr("Free space:").trim_end_matches(':').to_string())
            };
            let col_pol = i18n::tr("Policy");
            draw_text_top(&mut dlg.surf, text, col_loc, tbl_r.0 + sp(8, scale), tbl_r.1 + sp(5, scale), tbl_r.0 + c0, 11.5, scale, FontRole::UiBold, pal.head_text);
            draw_text_top(&mut dlg.surf, text, col_used, tbl_r.0 + c0 + sp(6, scale), tbl_r.1 + sp(5, scale), tbl_r.0 + c0 + c1, 11.5, scale, FontRole::UiBold, pal.head_text);
            draw_text_top(&mut dlg.surf, text, col_free.as_ref(), tbl_r.0 + c0 + c1 + sp(6, scale), tbl_r.1 + sp(5, scale), tbl_r.0 + c0 + c1 + c2, 11.5, scale, FontRole::UiBold, pal.head_text);
            draw_text_top(&mut dlg.surf, text, col_pol, tbl_r.0 + c0 + c1 + c2 + sp(6, scale), tbl_r.1 + sp(5, scale), tbl_r.0 + tbl_r.2 - sp(6, scale), 11.5, scale, FontRole::UiBold, pal.head_text);

            let mut ry = tbl_r.1 + head_h + t1;
            for (i, loc) in locs.iter().enumerate() {
                if ry + row_h > tbl_r.1 + tbl_r.3 {
                    break;
                }
                if i == sel_row {
                    dlg.surf.fill_rect(tbl_r.0 + t1, ry, tbl_r.2 - t1 * 2, row_h, pal.selfocus);
                }
                let pol = policies.get(&loc.key).unwrap_or(&loc.limit);
                let ptxt = if pol.immediate {
                    i18n::tr("Immediate").to_owned()
                } else if let Some(mb) = pol.max_mb {
                    format!("{mb} MB")
                } else {
                    i18n::tr("Unlimited").to_owned()
                };
                let le = text.elide_right(&loc.label, c0 - sp(12, scale), 11.5, scale, FontRole::UiRegular);
                draw_text_top(&mut dlg.surf, text, &le, tbl_r.0 + sp(8, scale), ry + sp(4, scale), tbl_r.0 + c0, 11.5, scale, FontRole::UiRegular, pal.text);
                draw_text_top(&mut dlg.surf, text, &used[i].map_or_else(|| "...".to_string(), fs_ops::fmt_size), tbl_r.0 + c0 + sp(6, scale), ry + sp(4, scale), tbl_r.0 + c0 + c1, 11.5, scale, FontRole::UiRegular, pal.dim);
                let free_s = loc.free_bytes.map(fs_ops::fmt_size).unwrap_or_else(|| "\u{2014}".into());
                draw_text_top(&mut dlg.surf, text, &free_s, tbl_r.0 + c0 + c1 + sp(6, scale), ry + sp(4, scale), tbl_r.0 + c0 + c1 + c2, 11.5, scale, FontRole::UiRegular, pal.dim);
                draw_text_top(&mut dlg.surf, text, &ptxt, tbl_r.0 + c0 + c1 + c2 + sp(6, scale), ry + sp(4, scale), tbl_r.0 + tbl_r.2 - sp(6, scale), 11.5, scale, FontRole::UiRegular, pal.text);
                ry += row_h;
            }

            let set_lbl = i18n::tr("Settings for selected location");
            draw_text_top(&mut dlg.surf, text, set_lbl, pad, set_y, w - pad, 12.0, scale, FontRole::UiBold, pal.text);
            draw_radio(&mut dlg.surf, pal, r_cust.0 + sp(2, scale), r_cust.1 + sp(5, scale), !cur_pol.immediate, scale);
            draw_text_top(&mut dlg.surf, text, cust_lbl, r_cust.0 + sp(20, scale), r_cust.1 + sp(4, scale), mb_inp.0 - sp(4, scale), 12.0, scale, FontRole::UiRegular, pal.text);
            draw_flat_input(&mut dlg.surf, text, pal, mb_inp, &max_mb_buf, "4096", mb_focused && !cur_pol.immediate, false, 0, scale);

            draw_radio(&mut dlg.surf, pal, r_imm.0 + sp(2, scale), r_imm.1 + sp(5, scale), cur_pol.immediate, scale);
            let imm_lbl = i18n::tr("Don't move files to Recycle Bin (delete immediately)");
            draw_text_top(&mut dlg.surf, text, imm_lbl, r_imm.0 + sp(20, scale), r_imm.1 + sp(4, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            draw_checkbox(&mut dlg.surf, pal, conf_r.0 + sp(2, scale), conf_r.1 + sp(5, scale), confirm, scale);
            let conf_lbl = i18n::tr("Display delete confirmation dialog");
            draw_text_top(&mut dlg.surf, text, conf_lbl, conf_r.0 + sp(20, scale), conf_r.1 + sp(4, scale), w - pad, 12.0, scale, FontRole::UiRegular, pal.text);

            draw_button(&mut dlg.surf, text, pal, empty_r.0, empty_r.1, empty_r.2, empty_r.3, empty_lbl, hover_id == 10, false, emptying.is_none(), scale);

            dlg.surf.fill_rect(pad, by - sp(10, scale), cw, t1, pal.rule);
            draw_button(&mut dlg.surf, text, pal, ok_r.0, ok_r.1, ok_r.2, ok_r.3, ok_lbl, hover_id == 1, true, true, scale);
            draw_button(&mut dlg.surf, text, pal, cancel_r.0, cancel_r.1, cancel_r.2, cancel_r.3, cancel_lbl, hover_id == 2, false, true, scale);

            if !mapped {
                dlg.show();
                mapped = true;
            } else {
                dlg.present();
            }
        }

        let sync_mb_to_policy = |key: &str, buf: &str, pols: &mut HashMap<String, TrashLimit>| {
            if let Some(p) = pols.get_mut(key) {
                if !p.immediate {
                    let parsed = buf.trim().parse::<u64>().ok().map(|v| v.clamp(1, 1_048_576));
                    p.max_mb = Some(parsed.unwrap_or(4096));
                }
            }
        };

        match conn.poll_for_event() {
            Ok(Some(ev)) => match ev {
                Event::Expose(e) if e.window == dlg.win => need_draw = true,
                Event::Expose(e) if e.window == parent => repaint_parent(),
                Event::ClientMessage(cm) if cm.window == dlg.win && cm.data.as_data32()[0] == dlg.wm_delete => {
                    return None;
                }
                Event::MotionNotify(m) if m.event == dlg.win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    let nh = if hit_rect(mx, my, ok_r) {
                        1
                    } else if hit_rect(mx, my, cancel_r) {
                        2
                    } else if hit_rect(mx, my, empty_r) {
                        10
                    } else {
                        -1
                    };
                    if nh != hover_id {
                        hover_id = nh;
                        need_draw = true;
                    }
                }
                Event::ButtonPress(b) if b.event == dlg.win && b.detail == 1 => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    if hit_rect(mx, my, ok_r) {
                        sync_mb_to_policy(&cur_key, &max_mb_buf, &mut policies);
                        return Some(RecycleBinPropsOutcome {
                            limits: policies,
                            confirm_trash: confirm,
                            emptied,
                        });
                    } else if hit_rect(mx, my, cancel_r) {
                        return None;
                    } else if hit_rect(mx, my, empty_r) {
                        if emptying.is_none() {
                            emptying = Some(on_empty());
                            emptied = true;
                            need_draw = true;
                        }
                    } else if hit_rect(mx, my, r_cust) || hit_rect(mx, my, mb_inp) {
                        if let Some(p) = policies.get_mut(&cur_key) {
                            p.immediate = false;
                            if p.max_mb.is_none() {
                                p.max_mb = Some(4096);
                            }
                            max_mb_buf = p.max_mb.unwrap_or(4096).to_string();
                        }
                        mb_focused = hit_rect(mx, my, mb_inp);
                        need_draw = true;
                    } else if hit_rect(mx, my, r_imm) {
                        if let Some(p) = policies.get_mut(&cur_key) {
                            p.immediate = true;
                        }
                        mb_focused = false;
                        need_draw = true;
                    } else if hit_rect(mx, my, conf_r) {
                        confirm = !confirm;
                        mb_focused = false;
                        need_draw = true;
                    } else if hit_rect(mx, my, tbl_r) && my >= tbl_r.1 + head_h {
                        let idx = ((my - (tbl_r.1 + head_h)) / row_h) as usize;
                        if idx < locs.len() {
                            sync_mb_to_policy(&cur_key, &max_mb_buf, &mut policies);
                            sel_row = idx;
                            let nk = &locs[sel_row].key;
                            max_mb_buf = policies
                                .get(nk)
                                .and_then(|p| p.max_mb)
                                .unwrap_or(4096)
                                .to_string();
                            mb_focused = false;
                            need_draw = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == dlg.win => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    let mods = u16::from(kp.state);
                    let ctrl = (mods & 4) != 0;
                    let alt = (mods & 8) != 0;
                    if ks == XK_ESCAPE {
                        return None;
                    } else if ks == XK_RETURN {
                        sync_mb_to_policy(&cur_key, &max_mb_buf, &mut policies);
                        return Some(RecycleBinPropsOutcome {
                            limits: policies,
                            confirm_trash: confirm,
                            emptied,
                        });
                    } else if mb_focused
                        && !cur_pol.immediate
                        && edit_text_key(&mut max_mb_buf, crate::typed_char(conn, kp.detail, u16::from(kp.state)), ks, ctrl, alt)
                    {
                        max_mb_buf.retain(|c| c.is_ascii_digit());
                        sync_mb_to_policy(&cur_key, &max_mb_buf, &mut policies);
                        need_draw = true;
                    }
                }
                _ => {}
            },
            Ok(None) => std::thread::sleep(Duration::from_millis(8)),
            Err(_) => return None,
        }
    }
}

// ===========================================================================
// 6. NTFS Fast Startup Warning Banner (Async non-blocking probe)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfsBannerInfo {
    pub mount_point: PathBuf,
    pub hibernated: bool,
    pub read_only: bool,
    pub dirty: bool,
    pub message: String,
}

pub fn parse_ntfs_state_json(mount_point: &Path, raw: &str) -> Option<NtfsBannerInfo> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let hibernated = val.get("hibernated").and_then(Value::as_bool).unwrap_or(false);
    let read_only = val.get("read_only").and_then(Value::as_bool).unwrap_or(false);
    let dirty = val.get("dirty").and_then(Value::as_bool).unwrap_or(false);
    let state_word = val.get("state").and_then(Value::as_str).unwrap_or("");
    let is_problem = hibernated
        || read_only
        || dirty
        || matches!(state_word, "hibernated" | "dirty" | "read_only" | "fast_startup");
    if !is_problem {
        return None;
    }
    let msg = val
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if i18n::active_locale() != "en" {
                let ro = i18n::tr("Read-only");
                let loc = i18n::tr("Location:");
                return format!("NTFS ({ro}) — {loc} {}", mount_point.display());
            }
            if hibernated {
                "This NTFS drive is hibernated (Fast Startup) and mounted read-only.".into()
            } else if dirty {
                "This NTFS drive was not shut down cleanly and is mounted read-only.".into()
            } else {
                "This NTFS drive is mounted read-only.".into()
            }
        });
    Some(NtfsBannerInfo {
        mount_point: mount_point.to_path_buf(),
        hibernated,
        read_only,
        dirty,
        message: msg,
    })
}

/// Spawn a non-blocking worker thread to query `nfua-diskmgmt --ntfs-state <mount> --json`.
pub fn probe_ntfs_state_async(mount_point: PathBuf) -> mpsc::Receiver<(PathBuf, Option<NtfsBannerInfo>)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let info = fs_ops::find_nfua_binary(&["nfua-diskmgmt", "nfua-diskmgmt-rs"]).and_then(|bin| {
            let out = Command::new(bin)
                .args(["--ntfs-state"])
                .arg(&mount_point)
                .arg("--json")
                .stdin(Stdio::null())
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            parse_ntfs_state_json(&mount_point, &String::from_utf8_lossy(&out.stdout))
        });
        let _ = tx.send((mount_point, info));
    });
    rx
}
