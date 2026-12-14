//! 1:1 Font Viewer window (single font or TTC collection waterfall preview + Install).

use crate::appconf;
use crate::fontdb::{self, Conflict, Decision, Face, FontInfo};
use crate::fontface::{FaceRenderer, LATIN_SAMPLE};
use crate::text_input::TextField;
use crate::theme_pal::{
    calc_scrollbar, draw_glyph_down, draw_pill_badge, draw_scrollbar, smooth_describe, Palette,
    Rect, ScrollbarGeom,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use nfua_common_rs::xcursor::CursorKind;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

pub const SIZES: &[u32] = &[12, 18, 24, 36, 48, 60, 72];

#[inline]
fn tr_tpl(en: &'static str, uk_fallback: &'static str) -> &'static str {
    let translated = i18n::tr(en);
    if translated == en && i18n::current_locale() == "uk" {
        uk_fallback
    } else {
        translated
    }
}
pub const PANGRAM: &str = "The quick brown fox jumps over the lazy dog. 1234567890";
pub const ALPHABET: &[&str] = &[
    "abcdefghijklmnopqrstuvwxyz",
    "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
    "1234567890.:,; ' \" (!?) +-*/=",
];

const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

#[derive(Debug, Clone)]
enum SheetLine {
    MetaCard {
        title: String,
        rows: Vec<(&'static str, String)>,
        gap_px: i32,
        height_px: i32,
    },
    UiText {
        text: String,
        logical_px: f32,
        dim: bool,
        gap_px: i32,
        height_px: i32,
        ascent_px: i32,
    },
    Rule {
        gap_px: i32,
        height_px: i32,
    },
    SampleText {
        text: String,
        phys_px: u32,
        gap_px: i32,
        height_px: i32,
        ascent_px: i32,
    },
    Waterfall {
        pt_label: String,
        text: String,
        phys_px: u32,
        gap_px: i32,
        height_px: i32,
        ascent_px: i32,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ViewerLayout {
    pub install_btn: Rect,
    pub hide_btn: Rect,
    pub delete_btn: Rect,
    pub face_combo: Option<Rect>,
    pub preview_field: Rect,
    pub sheet_rect: Rect,
}

pub struct FontViewerWin {
    pub win: ZeroFlickerWindow,
    pub surf: ShmSurface,
    pub scale: f32,
    pub win_scale: WindowScale,
    pub width: u32,
    pub height: u32,
    pub path: PathBuf,
    pub faces: Vec<Face>,
    pub face_idx: usize,
    pub info: FontInfo,
    pub where_text: String,
    pub state_label: String,
    pub install_enabled: bool,
    pub is_hidden: bool,
    pub can_hide: bool,
    pub can_delete: bool,
    pub installs: usize,
    pub preview_input: TextField,
    pub scroll_y: i32,
    pub content_h: i32,
    pub hover_pos: (i32, i32),
    pub sb_drag_offset: Option<i32>,
    pub last_sb: Option<ScrollbarGeom>,
    pub layout: ViewerLayout,
    pub closed: bool,
    lines: Vec<SheetLine>,
    lines_dirty: bool,
}

impl FontViewerWin {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        conn: &RustConnection,
        screen_num: usize,
        path: PathBuf,
        req_index: i32,
        scale: f32,
        offset_n: usize,
        parent_pos: Option<(i32, i32)>,
        event_mask: x11rb::protocol::xproto::EventMask,
    ) -> Result<Self, String> {
        let px = |v: f32| (v * scale).round().max(1.0) as u32;
        let def_w = px(760.0);
        let def_h = px(640.0);
        let min_w = px(440.0);
        let min_h = px(320.0);
        let (bx, by) = parent_pos.unwrap_or((160, 120));
        let off = (40.0 * scale + offset_n as f32 * 24.0 * scale).round() as i32;
        let (x, y, w, h) = window_geom::clamp_to_workarea(
            conn,
            screen_num,
            bx + off,
            by + off,
            def_w,
            def_h,
            min_w,
            min_h,
        );
        let win = window_geom::create_zero_flicker_window(
            conn, screen_num, x, y, w, h, min_w, min_h, None, event_mask,
        )?;
        window_geom::set_wm_class(conn, win.window, "nfua-fontmgr", "nfua-fontmgr");
        let win_scale = WindowScale::attach(conn, win.root, win.window, scale);

        let faces = fontdb::scan_file(&path);
        let face_idx = faces
            .iter()
            .position(|f| f.index == req_index)
            .unwrap_or(0);
        let surf = ShmSurface::new(conn);

        let mut viewer = Self {
            win,
            surf,
            scale,
            win_scale,
            width: w,
            height: h,
            path,
            faces,
            face_idx,
            info: FontInfo::default(),
            where_text: String::new(),
            state_label: String::new(),
            install_enabled: false,
            is_hidden: false,
            can_hide: false,
            can_delete: false,
            installs: 0,
            preview_input: TextField::new(i18n::tr("Preview text..."), true),
            scroll_y: 0,
            content_h: 0,
            hover_pos: (-1, -1),
            sb_drag_offset: None,
            last_sb: None,
            layout: ViewerLayout::default(),
            closed: false,
            lines: Vec::new(),
            lines_dirty: true,
        };
        viewer.choose_face(conn, face_idx);
        Ok(viewer)
    }

    pub fn current_face(&self) -> Option<&Face> {
        self.faces.get(self.face_idx)
    }

    pub fn window_id(&self) -> Window {
        self.win.window
    }

    pub fn choose_face(&mut self, conn: &RustConnection, idx: usize) {
        self.face_idx = idx;
        if let Some(f) = self.faces.get(idx) {
            self.info = fontdb::font_info(&self.path.to_string_lossy(), f.index);
            window_geom::set_window_title(conn, self.win.window, &f.name());
        } else {
            self.info = FontInfo::default();
            let bn = self
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_else(|| i18n::tr("Font Viewer"));
            window_geom::set_window_title(conn, self.win.window, bn);
        }
        self.update_state();
        self.lines_dirty = true;
    }

    pub fn update_state(&mut self) {
        let Some(_face) = self.current_face() else {
            self.where_text.clear();
            self.install_enabled = false;
            self.is_hidden = false;
            self.can_hide = false;
            self.can_delete = false;
            self.state_label.clear();
            self.lines_dirty = true;
            return;
        };
        let path_str = self.path.to_string_lossy().into_owned();
        let plans = fontdb::plan_install(std::slice::from_ref(&self.path), None);
        let pl = plans.first();
        let real = fontdb::resolve_realpath(&self.path);
        let real_str = real.to_string_lossy().into_owned();
        let user_owned = fontdb::is_user_file(&self.path);
        let self_installed = user_owned || pl.is_some_and(|p| p.conflict == Some(Conflict::SelfFile));
        let hidden_set: HashSet<PathBuf> = fontdb::hidden_files()
            .into_iter()
            .map(|p| fontdb::resolve_realpath(Path::new(&p)))
            .collect();
        self.is_hidden = self_installed && hidden_set.contains(&real);
        self.can_hide = self_installed;
        self.can_delete = user_owned;

        if self_installed {
            if user_owned {
                self.where_text = tr_tpl(
                    "Installed in your fonts: {0}",
                    "Установлено у ваших шрифтах: {0}",
                )
                .replace("{0}", &path_str);
            } else {
                let owners = fontdb::owners(std::slice::from_ref(&path_str));
                let pk = owners.get(&path_str).and_then(|v| v.as_deref());
                self.where_text = match pk {
                    Some(p) => tr_tpl(
                        "Installed system font (package {0}): {1}",
                        "Установлений системний шрифт (пакунок {0}): {1}",
                    )
                    .replace("{0}", p)
                    .replace("{1}", &path_str),
                    None => tr_tpl(
                        "Installed system font: {0}",
                        "Установлений системний шрифт: {0}",
                    )
                    .replace("{0}", &path_str),
                };
            }
            self.install_enabled = false;
            self.state_label = if self.is_hidden {
                "Hidden".into()
            } else {
                "Installed".into()
            };
        } else if let Some(c) = pl.and_then(|p| p.conflict.as_ref()) {
            let where_word = if *c == Conflict::User {
                i18n::tr("your fonts")
            } else {
                i18n::tr("system font")
            };
            self.where_text = tr_tpl(
                "A font of this name is installed already ({0}). File: {1}",
                "Шрифт із такою назвою вже встановлено ({0}). Файл: {1}",
            )
            .replace("{0}", where_word)
            .replace("{1}", &real_str);
            self.install_enabled = true;
            self.state_label = "Same name installed".into();
        } else {
            self.where_text = tr_tpl("Not installed. File: {0}", "Не встановлено. Файл: {0}")
                .replace("{0}", &real_str);
            self.install_enabled = true;
            self.state_label = "Not installed".into();
        }
        self.lines_dirty = true;
    }

    pub fn mark_dirty(&mut self) {
        self.lines_dirty = true;
    }

    fn pt_px(pt: u32, scale: f32) -> u32 {
        ((pt as f32 * 96.0 / 72.0 * scale).round().max(1.0)) as u32
    }

    fn rebuild_lines(&mut self, text_eng: &mut TextEngine, faces: &mut FaceRenderer, scale: f32) {
        let px = |v: f32| (v * scale).round() as i32;
        let (ui_asc, _, ui_lh) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
        let (big_asc, _, big_lh) = text_eng.line_metrics(15.0, scale, FontRole::UiRegular);
        let (_, _, title_lh) = text_eng.line_metrics(17.0, scale, FontRole::UiBold);

        let mut out = Vec::new();
        let Some(face) = self.current_face().cloned() else {
            out.push(SheetLine::UiText {
                text: i18n::tr("This file is not a font this PC can read.").into(),
                logical_px: 15.0,
                dim: false,
                gap_px: 0,
                height_px: big_lh,
                ascent_px: big_asc,
            });
            out.push(SheetLine::UiText {
                text: self.path.to_string_lossy().into_owned(),
                logical_px: 12.0,
                dim: true,
                gap_px: px(6.0),
                height_px: ui_lh,
                ascent_px: ui_asc,
            });
            self.lines = out;
            self.recalc_content_height(scale);
            self.lines_dirty = false;
            return;
        };

        let path_str = self.path.to_string_lossy().into_owned();
        let ver = if !self.info.version.is_empty() {
            self.info.version.clone()
        } else {
            let fv = face.version_text();
            if fv.is_empty() {
                i18n::tr("unknown").to_string()
            } else {
                fv
            }
        };
        let is_smooth = faces.mode() == nfua_common_rs::text::TextMode::Smooth;
        let mut rows = vec![
            (i18n::tr("Version"), ver),
            (i18n::tr("Format"), fontdb::kind_text_ui(&self.info, &path_str)),
            (i18n::tr("Location"), self.where_text.clone()),
            (i18n::tr("Rendering"), i18n::tr(smooth_describe(is_smooth)).to_string()),
        ];
        if !self.info.copyright.is_empty() {
            rows.push((
                i18n::tr("Copyright"),
                self.info.copyright.replace(['\r', '\n'], " "),
            ));
        }
        let row_step = ui_lh + px(5.0);
        let meta_h = px(20.0) + title_lh + px(8.0) + rows.len() as i32 * row_step;
        out.push(SheetLine::MetaCard {
            title: face.name(),
            rows,
            gap_px: 0,
            height_px: meta_h,
        });

        let sample_18 = Self::pt_px(18, scale);
        let met18 = faces.metrics(&face.file, face.index, sample_18);
        let latin = faces.sample_for(&face.file, face.index, 3) == LATIN_SAMPLE;
        let own_alpha = if latin {
            String::new()
        } else {
            faces.sample_for(&face.file, face.index, 40)
        };
        let alpha_rows: Vec<String> = if latin {
            ALPHABET.iter().map(|s| (*s).to_string()).collect()
        } else {
            vec![own_alpha.clone(), "1234567890".to_string()]
        };
        for (i, row) in alpha_rows.into_iter().enumerate() {
            out.push(SheetLine::SampleText {
                text: row,
                phys_px: sample_18,
                gap_px: if i == 0 { px(16.0) } else { px(4.0) },
                height_px: met18.height,
                ascent_px: met18.ascent,
            });
        }

        out.push(SheetLine::Rule {
            gap_px: px(14.0),
            height_px: px(1.0).max(1),
        });

        let custom = self.preview_input.text.trim();
        let tr_pangram = i18n::tr(PANGRAM);
        let sentence = if !custom.is_empty() {
            custom.to_string()
        } else if tr_pangram != PANGRAM && faces.supports_all(&face.file, face.index, tr_pangram) {
            tr_pangram.to_string()
        } else if latin {
            PANGRAM.to_string()
        } else {
            format!("{own_alpha} 1234567890")
        };

        for &pt in SIZES {
            let sz = Self::pt_px(pt, scale);
            let m = faces.metrics(&face.file, face.index, sz);
            out.push(SheetLine::Waterfall {
                pt_label: format!("{pt} pt"),
                text: sentence.clone(),
                phys_px: sz,
                gap_px: px(10.0),
                height_px: m.height,
                ascent_px: m.ascent,
            });
        }

        self.lines = out;
        self.recalc_content_height(scale);
        self.lines_dirty = false;
    }

    fn recalc_content_height(&mut self, scale: f32) {
        let px = |v: f32| (v * scale).round() as i32;
        let mut h = px(16.0);
        for ln in &self.lines {
            match ln {
                SheetLine::MetaCard {
                    gap_px, height_px, ..
                }
                | SheetLine::UiText {
                    gap_px, height_px, ..
                }
                | SheetLine::Rule { gap_px, height_px }
                | SheetLine::SampleText {
                    gap_px, height_px, ..
                }
                | SheetLine::Waterfall {
                    gap_px, height_px, ..
                } => {
                    h += gap_px + height_px;
                }
            }
        }
        self.content_h = h + px(28.0);
    }

    pub fn render(
        &mut self,
        conn: &RustConnection,
        text_eng: &mut TextEngine,
        faces: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
        present: bool,
    ) {
        let w = self.width.max(1);
        let h = self.height.max(1);
        self.surf.ensure_size(conn, w, h);
        if self.lines_dirty {
            self.rebuild_lines(text_eng, faces, scale);
        }

        let px = |v: f32| (v * scale).round() as i32;
        let bdr = scale.round().max(1.0) as i32;
        let bar_h = px(44.0);

        self.surf.clear(pal.doc_bg);

        let (hx, hy) = self.hover_pos;
        let btn_h = px(28.0);
        let btn_y = (bar_h - btn_h) / 2;
        let mut bx = px(12.0);
        let mut pill_rect = |label: &str, min_w: f32| -> Rect {
            let tw = text_eng.measure_width(label, 12.0, scale, FontRole::UiBold);
            let bw = (tw + px(22.0)).max(px(min_w));
            let r = Rect::new(bx, btn_y, bw, btn_h);
            bx += bw + px(6.0);
            r
        };

        let install_btn = pill_rect(i18n::tr("Install"), 68.0);
        let hide_label = if self.is_hidden { i18n::tr("Show") } else { i18n::tr("Hide") };
        let hide_btn = pill_rect(hide_label, 58.0);
        let delete_btn = pill_rect(i18n::tr("Delete"), 64.0);
        let mut next_x = bx + px(4.0);

        let face_combo = if self.faces.len() > 1 {
            let cw = px(170.0).min((w as i32 / 4).max(px(110.0)));
            let cr = Rect::new(next_x, btn_y, cw, btn_h);
            next_x = cr.x + cr.w + px(8.0);
            Some(cr)
        } else {
            None
        };

        // Right-aligned state badge pill
        let state_pill = if !self.state_label.is_empty() {
            let state_disp = i18n::tr_dyn(&self.state_label);
            let sw = text_eng.measure_width(&state_disp, 11.0, scale, FontRole::UiBold);
            let pw = sw + px(18.0);
            let ph = px(22.0);
            Some(Rect::new(w as i32 - px(12.0) - pw, (bar_h - ph) / 2, pw, ph))
        } else {
            None
        };
        let state_left = state_pill
            .map(|r| r.x)
            .unwrap_or(w as i32 - px(12.0));

        // Inline custom preview text input
        let avail_for_preview = state_left - next_x - px(12.0);
        let preview_field = if avail_for_preview >= px(110.0) {
            let pw = avail_for_preview.min(px(220.0));
            Rect::new(state_left - px(10.0) - pw, btn_y, pw, btn_h)
        } else {
            Rect::default()
        };

        // Document Sheet area
        let sheet_rect = Rect::new(0, bar_h, w as i32, (h as i32 - bar_h).max(1));
        self.layout = ViewerLayout {
            install_btn,
            hide_btn,
            delete_btn,
            face_combo,
            preview_field,
            sheet_rect,
        };

        let sb = calc_scrollbar(sheet_rect, self.content_h, self.scroll_y, scale);
        self.last_sb = sb;
        let max_scroll = sb.map(|g| g.max_scroll).unwrap_or(0);
        self.scroll_y = self.scroll_y.clamp(0, max_scroll);
        let sb = calc_scrollbar(sheet_rect, self.content_h, self.scroll_y, scale);
        self.last_sb = sb;

        let right_edge = sb
            .map(|g| g.track.x)
            .unwrap_or(sheet_rect.x + sheet_rect.w);
        let margin_x = px(18.0);
        let card_w = (right_edge - 2 * margin_x).max(40);
        let mut y = sheet_rect.y + px(14.0) - self.scroll_y;
        let bw = self.surf.width();
        let bh = self.surf.height();
        let face_file_idx = self.current_face().map(|f| (f.file.clone(), f.index));
        let mut specimen_top: Option<i32> = None;

        // Pass 1: locate specimen area top and compute bottom if visible so we can paint an elevated card behind it
        {
            let mut sy = y;
            for ln in &self.lines {
                match ln {
                    SheetLine::MetaCard { gap_px, height_px, .. }
                    | SheetLine::UiText { gap_px, height_px, .. }
                    | SheetLine::Rule { gap_px, height_px } => {
                        sy += gap_px + height_px;
                    }
                    SheetLine::SampleText { gap_px, height_px, .. }
                    | SheetLine::Waterfall { gap_px, height_px, .. } => {
                        if specimen_top.is_none() {
                            specimen_top = Some(sy + gap_px - px(10.0));
                        }
                        sy += gap_px + height_px;
                    }
                }
            }
            if let Some(st) = specimen_top {
                let sh = (sy + px(14.0) - st).max(px(40.0));
                pal.draw_card(&mut self.surf, margin_x, st, card_w, sh, scale);
            }
        }

        let inner_x = margin_x + px(16.0);
        let inner_right = margin_x + card_w - px(16.0);
        let (title_asc, _, title_lh) = text_eng.line_metrics(17.0, scale, FontRole::UiBold);
        let (ui_asc, _, ui_lh) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);

        for ln in &self.lines {
            match ln {
                SheetLine::MetaCard {
                    title,
                    rows,
                    gap_px,
                    height_px,
                } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        pal.draw_card(&mut self.surf, margin_x, y, card_w, *height_px, scale);
                        // Accent left bar on title
                        let ind_w = px(3.0).max(2);
                        let ind_y = y + px(11.0);
                        modern_ui::fill_rounded_rect(
                            &mut self.surf,
                            margin_x + px(10.0),
                            ind_y,
                            ind_w,
                            title_lh.max(px(16.0)),
                            ind_w / 2,
                            pal.accent,
                        );
                        let el_title = text_eng.elide_right(
                            title,
                            (inner_right - (margin_x + px(22.0))).max(20),
                            17.0,
                            scale,
                            FontRole::UiBold,
                        );
                        text_eng.draw_line_bgra(
                            self.surf.pixels_mut(),
                            bw,
                            bh,
                            margin_x + px(20.0),
                            ind_y + title_asc,
                            inner_right,
                            &el_title,
                            17.0,
                            scale,
                            FontRole::UiBold,
                            pal.doc_text,
                        );
                        let div_y = ind_y + title_lh + px(5.0);
                        self.surf.fill_rect(
                            margin_x + px(14.0),
                            div_y,
                            (card_w - px(28.0)).max(2),
                            bdr,
                            pal.border,
                        );
                        let label_w = rows
                            .iter()
                            .map(|(lbl, _)| text_eng.measure_width(lbl, 12.0, scale, FontRole::UiBold))
                            .max()
                            .unwrap_or(0)
                            .saturating_add(px(14.0))
                            .max(px(78.0))
                            .min((card_w - px(80.0)).max(px(78.0)));
                        let row_step = ui_lh + px(5.0);
                        let mut ry = div_y + px(8.0);
                        for (lbl, val) in rows {
                            let val_x = margin_x + px(16.0) + label_w;
                            if ry + ui_lh >= sheet_rect.y && ry < sheet_rect.y + sheet_rect.h {
                                text_eng.draw_line_bgra(
                                    self.surf.pixels_mut(),
                                    bw,
                                    bh,
                                    margin_x + px(16.0),
                                    ry + ui_asc,
                                    val_x - px(6.0),
                                    lbl,
                                    12.0,
                                    scale,
                                    FontRole::UiBold,
                                    pal.doc_dim,
                                );
                                let el_val = text_eng.elide_right(
                                    val,
                                    (inner_right - val_x).max(20),
                                    12.0,
                                    scale,
                                    FontRole::UiRegular,
                                );
                                text_eng.draw_line_bgra(
                                    self.surf.pixels_mut(),
                                    bw,
                                    bh,
                                    val_x,
                                    ry + ui_asc,
                                    inner_right,
                                    &el_val,
                                    12.0,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.doc_text,
                                );
                            }
                            ry += row_step;
                        }
                    }
                    y += height_px;
                }
                SheetLine::UiText {
                    text,
                    logical_px,
                    dim,
                    gap_px,
                    height_px,
                    ascent_px,
                } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        let elided = text_eng.elide_right(
                            text,
                            (card_w - px(20.0)).max(20),
                            *logical_px,
                            scale,
                            FontRole::UiRegular,
                        );
                        let col = if *dim { pal.doc_dim } else { pal.doc_text };
                        text_eng.draw_line_bgra(
                            self.surf.pixels_mut(),
                            bw,
                            bh,
                            inner_x,
                            y + ascent_px,
                            inner_right,
                            &elided,
                            *logical_px,
                            scale,
                            FontRole::UiRegular,
                            col,
                        );
                    }
                    y += height_px;
                }
                SheetLine::Rule { gap_px, height_px } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        self.surf.fill_rect(
                            inner_x,
                            y,
                            (inner_right - inner_x).max(1),
                            (*height_px).max(1),
                            pal.doc_rule,
                        );
                    }
                    y += height_px;
                }
                SheetLine::SampleText {
                    text,
                    phys_px,
                    gap_px,
                    height_px,
                    ascent_px,
                } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        if let Some((ref fpath, fidx)) = face_file_idx {
                            faces.draw_line_bgra(
                                self.surf.pixels_mut(),
                                bw,
                                bh,
                                fpath,
                                fidx,
                                inner_x,
                                y + ascent_px,
                                inner_x,
                                inner_right,
                                sheet_rect.y,
                                sheet_rect.y + sheet_rect.h,
                                text,
                                *phys_px,
                                pal.doc_text,
                                255,
                            );
                        }
                    }
                    y += height_px;
                }
                SheetLine::Waterfall {
                    pt_label,
                    text,
                    phys_px,
                    gap_px,
                    height_px,
                    ascent_px,
                } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        let base = y + ascent_px;
                        let pill_w = px(44.0);
                        let pill_h = px(20.0);
                        let pill_y = (base - pill_h + px(3.0)).max(y);
                        if pill_y + pill_h > sheet_rect.y && pill_y < sheet_rect.y + sheet_rect.h {
                            draw_pill_badge(
                                &mut self.surf,
                                text_eng,
                                pal,
                                Rect::new(inner_x, pill_y, pill_w, pill_h),
                                pt_label,
                                pal.card2,
                                pal.doc_dim,
                                pal.border,
                                scale,
                            );
                        }
                        if let Some((ref fpath, fidx)) = face_file_idx {
                            faces.draw_line_bgra(
                                self.surf.pixels_mut(),
                                bw,
                                bh,
                                fpath,
                                fidx,
                                inner_x + pill_w + px(12.0),
                                base,
                                inner_x + pill_w + px(12.0),
                                inner_right,
                                sheet_rect.y,
                                sheet_rect.y + sheet_rect.h,
                                text,
                                *phys_px,
                                pal.doc_text,
                                255,
                            );
                        }
                    }
                    y += height_px;
                }
            }
        }

        // Paint top toolbar AFTER sheet so scrolled cards/text never bleed over toolbar chrome
        self.draw_toolbar(
            text_eng,
            pal,
            scale,
            bar_h,
            install_btn,
            hide_btn,
            delete_btn,
            face_combo,
            preview_field,
            state_pill,
            (hx, hy),
        );

        if let Some(sb_geom) = sb {
            let sb_hov = sb_geom.thumb.contains(hx, hy) || self.sb_drag_offset.is_some();
            draw_scrollbar(&mut self.surf, sb_geom, pal, sb_hov);
        }

        if present {
            let _ = self
                .surf
                .present(conn, self.win.window, self.win.gc, self.win.depth);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_toolbar(
        &mut self,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        bar_h: i32,
        install_btn: Rect,
        hide_btn: Rect,
        delete_btn: Rect,
        face_combo: Option<Rect>,
        preview_field: Rect,
        state_pill: Option<Rect>,
        hover: (i32, i32),
    ) {
        let px = |v: f32| (v * scale).round() as i32;
        let bdr = scale.round().max(1.0) as i32;
        let w = self.surf.width() as i32;
        let bw = self.surf.width();
        let bh = self.surf.height();
        let (hx, hy) = hover;

        self.surf.fill_rect(0, 0, w, bar_h, pal.cmdbar);
        self.surf
            .fill_rect(0, bar_h - bdr, w, bdr, pal.cmdbar_line);

        draw_push_button_toned(
            &mut self.surf,
            text_eng,
            pal,
            install_btn,
            i18n::tr("Install"),
            self.install_enabled,
            self.install_enabled && install_btn.contains(hx, hy),
            ButtonTone::Primary,
            scale,
        );
        let hide_label = if self.is_hidden { i18n::tr("Show") } else { i18n::tr("Hide") };
        draw_push_button_toned(
            &mut self.surf,
            text_eng,
            pal,
            hide_btn,
            hide_label,
            self.can_hide,
            self.can_hide && hide_btn.contains(hx, hy),
            ButtonTone::Neutral,
            scale,
        );
        draw_push_button_toned(
            &mut self.surf,
            text_eng,
            pal,
            delete_btn,
            i18n::tr("Delete"),
            self.can_delete,
            self.can_delete && delete_btn.contains(hx, hy),
            ButtonTone::Danger,
            scale,
        );

        if let Some(cr) = face_combo {
            let hov = cr.contains(hx, hy);
            let crad = pal.tile_rad(cr.w, cr.h, scale);
            modern_ui::fill_rounded_rect(&mut self.surf, cr.x, cr.y, cr.w, cr.h, crad, pal.cp_field);
            modern_ui::stroke_rounded_rect(
                &mut self.surf,
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                crad,
                bdr,
                if hov {
                    pal.cp_field_hover
                } else {
                    pal.cp_field_border
                },
            );
            let label = self
                .current_face()
                .map(Face::name)
                .unwrap_or_default();
            let arrow_w = px(18.0);
            let elided = text_eng.elide_right(
                &label,
                cr.w - px(12.0) - arrow_w,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                cr.x + px(8.0),
                cr.y + (cr.h + asc - desc) / 2,
                cr.x + cr.w - arrow_w,
                &elided,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_bar_text,
            );
            draw_glyph_down(
                &mut self.surf,
                Rect::new(
                    cr.x + cr.w - arrow_w,
                    cr.y + (cr.h - px(12.0)) / 2,
                    px(12.0),
                    px(12.0),
                ),
                pal.cp_glyph,
            );
        }

        if preview_field.w > 0 {
            self.preview_input.draw(
                &mut self.surf,
                text_eng,
                pal,
                preview_field,
                scale,
                preview_field.contains(hx, hy),
            );
        }

        if let Some(sr) = state_pill {
            let (sbg, sfg, sbdr) = if self.is_hidden {
                (pal.warn_bg, pal.warn_fg, pal.warn_border)
            } else if !self.install_enabled {
                (pal.ok_bg, pal.ok_fg, pal.ok_border)
            } else {
                (pal.badge_bg, pal.badge_fg, pal.badge_border)
            };
            let state_disp = i18n::tr_dyn(&self.state_label);
            draw_pill_badge(
                &mut self.surf,
                text_eng,
                pal,
                sr,
                &state_disp,
                sbg,
                sfg,
                sbdr,
                scale,
            );
        }
    }

    pub fn cursor_at(&self, px: i32, py: i32) -> CursorKind {
        if self.layout.preview_field.w > 0 && self.layout.preview_field.contains(px, py) {
            return CursorKind::Text;
        }
        if (self.install_enabled && self.layout.install_btn.contains(px, py))
            || (self.can_hide && self.layout.hide_btn.contains(px, py))
            || (self.can_delete && self.layout.delete_btn.contains(px, py))
            || self
                .layout
                .face_combo
                .is_some_and(|r| r.contains(px, py))
        {
            return CursorKind::Pointer;
        }
        CursorKind::Arrow
    }

    pub fn scroll_by(&mut self, delta: i32) {
        let max_s = self.last_sb.map(|g| g.max_scroll).unwrap_or(0);
        self.scroll_y = (self.scroll_y + delta).clamp(0, max_s);
    }

    /// Handle left button press. Returns `(dirty, db_changed)`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_button_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        x: i32,
        y: i32,
        root_x: i32,
        root_y: i32,
        double_click: bool,
        text_eng: &mut TextEngine,
        icons: &mut IconLoader,
        pal: &Palette,
        scale: f32,
    ) -> (bool, bool) {
        // Scrollbar check
        if let Some(sb) = self.last_sb {
            if sb.thumb.contains(x, y) {
                self.sb_drag_offset = Some(y - sb.thumb.y);
                return (true, false);
            }
            if sb.track.contains(x, y) {
                let page = (self.layout.sheet_rect.h - 40).max(60);
                if y < sb.thumb.y {
                    self.scroll_by(-page);
                } else {
                    self.scroll_by(page);
                }
                return (true, false);
            }
        }

        // Custom preview input
        if self.layout.preview_field.w > 0 && self.layout.preview_field.contains(x, y) {
            let changed = self.preview_input.handle_click(
                self.layout.preview_field,
                x,
                y,
                text_eng,
                scale,
                double_click,
            );
            if changed {
                self.lines_dirty = true;
            }
            return (true, false);
        } else if self.preview_input.focused {
            self.preview_input.focused = false;
        }

        // Install button
        if self.install_enabled && self.layout.install_btn.contains(x, y) {
            let installed = self.run_install(conn, screen_num, text_eng, pal, scale);
            return (true, installed);
        }

        // Hide / Show button
        if self.can_hide && self.layout.hide_btn.contains(x, y) {
            let changed = self.run_hide_toggle(conn, screen_num, text_eng, pal, scale);
            return (true, changed);
        }

        // Delete button (user fonts only)
        if self.can_delete && self.layout.delete_btn.contains(x, y) {
            let deleted = self.run_delete(conn, screen_num, text_eng, pal, scale);
            return (!self.closed, deleted);
        }

        // Face combo dropdown
        if let Some(cr) = self.layout.face_combo {
            if cr.contains(x, y) {
                let items: Vec<MenuItem> = self
                    .faces
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        let it = MenuItem::action(format!("face:{i}"), f.name());
                        if i == self.face_idx {
                            it.with_mark(MenuMark::Radio)
                        } else {
                            it
                        }
                    })
                    .collect();
                let anchor_x = root_x - x + cr.x;
                let anchor_y = root_y - y + cr.y + cr.h;
                let win_id = self.win.window;
                let win_gc = self.win.gc;
                let win_depth = self.win.depth;
                let surf_ref = &self.surf;
                let mut repaint = || {
                    let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
                };
                if let Some(picked) = show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text_eng,
                    icons,
                    &items,
                    anchor_x,
                    anchor_y,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint),
                ) {
                    if let Some(idx_s) = picked.strip_prefix("face:") {
                        if let Ok(idx) = idx_s.parse::<usize>() {
                            self.choose_face(conn, idx);
                        }
                    }
                }
                return (true, false);
            }
        }

        (true, false)
    }

    pub fn handle_motion(&mut self, x: i32, y: i32) -> bool {
        self.hover_pos = (x, y);
        if let Some(off) = self.sb_drag_offset {
            if let Some(sb) = self.last_sb {
                let avail = (sb.track.h - sb.thumb.h).max(1);
                let rel = (y - off - sb.track.y).clamp(0, avail);
                self.scroll_y = ((rel as f64 / avail as f64) * sb.max_scroll as f64).round() as i32;
                return true;
            }
        }
        true
    }

    pub fn handle_button_release(&mut self) {
        self.sb_drag_offset = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_key(
        &mut self,
        keysym: u32,
        shift: bool,
        ctrl: bool,
        conn: &RustConnection,
        clip: &mut ClipboardManager,
        scale: f32,
    ) -> bool {
        if self.preview_input.focused {
            if keysym == XK_ESCAPE || keysym == XK_RETURN {
                self.preview_input.focused = false;
                return true;
            }
            let changed = self
                .preview_input
                .handle_key(keysym, shift, ctrl, conn, self.win.window, clip);
            if changed {
                self.lines_dirty = true;
            }
            return true;
        }
        if keysym == XK_ESCAPE || (ctrl && crate::text_input::keysym_ascii_lower(keysym) == Some('w'))
        {
            self.closed = true;
            return false;
        }
        let step = (40.0 * scale).round() as i32;
        let page = (self.layout.sheet_rect.h - step).max(step);
        match keysym {
            XK_UP => {
                self.scroll_by(-step);
                true
            }
            XK_DOWN => {
                self.scroll_by(step);
                true
            }
            XK_PAGE_UP => {
                self.scroll_by(-page);
                true
            }
            XK_PAGE_DOWN => {
                self.scroll_by(page);
                true
            }
            XK_HOME => {
                self.scroll_y = 0;
                true
            }
            XK_END => {
                self.scroll_y = self.last_sb.map(|g| g.max_scroll).unwrap_or(0);
                true
            }
            _ => false,
        }
    }

    pub fn run_install(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) -> bool {
        let mut plans = fontdb::plan_install(std::slice::from_ref(&self.path), None);
        if plans.is_empty() {
            return false;
        }
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };

        if let Some(pl) = plans.first_mut() {
            match pl.conflict {
                Some(Conflict::User) => {
                    let body = tr_tpl(
                        "The font \u{201c}{0}\u{201d} is already installed. Do you want to replace it?\n\nYour copy in your own font folder is moved to the Recycle Bin.",
                        "Шрифт «{0}» уже встановлено. Замінити його?\n\nВашу копію з власної теки шрифтів буде переміщено до Кошика.",
                    )
                    .replace("{0}", &pl.name);
                    let ok = dialogs::show_confirm_dialog(
                        conn,
                        screen_num,
                        win_id,
                        text_eng,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: i18n::tr("Font Already Installed"),
                            heading: i18n::tr("Replace existing font?"),
                            body: &body,
                            confirm_label: i18n::tr("Yes"),
                            cancel_label: i18n::tr("No"),
                            danger: false,
                        },
                        &mut repaint,
                    );
                    if !ok {
                        return false;
                    }
                    pl.decision = Some(Decision::Replace);
                }
                Some(Conflict::System) => {
                    let sys_paths: Vec<String> = pl
                        .existing
                        .iter()
                        .filter(|f| !f.user)
                        .map(|f| f.file.clone())
                        .collect();
                    let pkgs = fontdb::owners(&sys_paths);
                    let mut pnames: Vec<String> = pkgs
                        .values()
                        .filter_map(|v| v.clone())
                        .collect();
                    pnames.sort();
                    pnames.dedup();
                    let body = if pnames.is_empty() {
                        tr_tpl(
                            "The font \u{201c}{0}\u{201d} is already installed as a system font. Do you want to install your own copy as well?\n\nSystem fonts are not replaced; programs may use either copy.",
                            "Шрифт «{0}» уже встановлено як системний шрифт. Установити також власну копію?\n\nСистемні шрифти не замінюються; програми можуть використовувати будь-яку копію.",
                        )
                        .replace("{0}", &pl.name)
                    } else {
                        tr_tpl(
                            "The font \u{201c}{0}\u{201d} is already installed as a system font from the package \u{201c}{1}\u{201d}. Do you want to install your own copy as well?\n\nSystem fonts are not replaced; programs may use either copy.",
                            "Шрифт «{0}» уже встановлено як системний шрифт із пакунка «{1}». Установити також власну копію?\n\nСистемні шрифти не замінюються; програми можуть використовувати будь-яку копію.",
                        )
                        .replace("{0}", &pl.name)
                        .replace("{1}", &pnames.join(", "))
                    };
                    let ok = dialogs::show_confirm_dialog(
                        conn,
                        screen_num,
                        win_id,
                        text_eng,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: i18n::tr("Font Already Installed"),
                            heading: i18n::tr("Install user copy?"),
                            body: &body,
                            confirm_label: i18n::tr("Yes"),
                            cancel_label: i18n::tr("No"),
                            danger: false,
                        },
                        &mut repaint,
                    );
                    if !ok {
                        return false;
                    }
                    pl.decision = Some(Decision::Install);
                }
                _ => {
                    pl.decision = Some(Decision::Install);
                }
            }
        }

        if let Err(e) = fontdb::install(&mut plans, true) {
            dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text_eng,
                scale,
                pal.light,
                &ConfirmOpts {
                    title: i18n::tr("Install Font"),
                    heading: i18n::tr("The font could not be installed."),
                    body: &e.0,
                    confirm_label: i18n::tr("OK"),
                    cancel_label: i18n::tr("Close"),
                    danger: false,
                },
                &mut repaint,
            );
            return false;
        }
        self.installs += 1;
        if let Some(pl) = plans.first() {
            if matches!(pl.result.as_deref(), Some("installed" | "replaced")) {
                self.install_enabled = false;
                self.can_hide = true;
                self.state_label = if self.is_hidden {
                    "Hidden".into()
                } else {
                    "Installed".into()
                };
                if let Some(ref dest) = pl.dest {
                    self.where_text = tr_tpl(
                        "Installed in your fonts: {0}",
                        "Установлено у ваших шрифтах: {0}",
                    )
                    .replace("{0}", &dest.display().to_string());
                }
                self.lines_dirty = true;
                return true;
            }
        }
        false
    }

    pub fn run_hide_toggle(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) -> bool {
        if !self.can_hide {
            return false;
        }
        let path_str = self.path.to_string_lossy().into_owned();
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };

        if self.is_hidden {
            if let Err(e) = fontdb::show(std::slice::from_ref(&path_str)) {
                dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win_id,
                    text_eng,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: i18n::tr("Show Font"),
                        heading: i18n::tr("Could not update hidden fonts."),
                        body: &e.0,
                        confirm_label: i18n::tr("OK"),
                        cancel_label: i18n::tr("Close"),
                        danger: false,
                    },
                    &mut repaint,
                );
                return false;
            }
            self.update_state();
            return true;
        }

        if let Some(face) = self.current_face() {
            let shell_fams = appconf::shell_families();
            if shell_fams
                .iter()
                .any(|sf| sf.eq_ignore_ascii_case(&face.family))
            {
                let body = tr_tpl(
                    "{0} is used by the shell's own windows. Hidden, programs started from now on show another font in its place. Hide it anyway?",
                    "{0} використовується власними вікнами оболонки. Якщо його приховати, запущені з цього моменту програми використовуватимуть інший шрифт. Усе одно приховати?",
                )
                .replace("{0}", &face.family);
                let ok = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win_id,
                    text_eng,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: i18n::tr("Hide Font"),
                        heading: i18n::tr("Hide UI font?"),
                        body: &body,
                        confirm_label: i18n::tr("Yes"),
                        cancel_label: i18n::tr("No"),
                        danger: true,
                    },
                    &mut repaint,
                );
                if !ok {
                    return false;
                }
            }
        }

        if let Err(e) = fontdb::hide(std::slice::from_ref(&path_str)) {
            dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text_eng,
                scale,
                pal.light,
                &ConfirmOpts {
                    title: i18n::tr("Hide Font"),
                    heading: i18n::tr("Could not update hidden fonts."),
                    body: &e.0,
                    confirm_label: i18n::tr("OK"),
                    cancel_label: i18n::tr("Close"),
                    danger: false,
                },
                &mut repaint,
            );
            return false;
        }
        self.update_state();
        true
    }

    pub fn run_delete(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) -> bool {
        let path_str = self.path.to_string_lossy().into_owned();
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };

        if !fontdb::is_user_file(&self.path) {
            let pk = fontdb::owners(std::slice::from_ref(&path_str));
            let pkg = pk.get(&path_str).and_then(|v| v.as_deref());
            let reason = fontdb::delete_reason_ui(&path_str, pkg);
            let name = self
                .current_face()
                .map(Face::name)
                .unwrap_or_else(|| i18n::tr("This font").to_string());
            let heading = tr_tpl("{0} cannot be deleted.", "{0} не можна видалити.")
                .replace("{0}", &name);
            dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text_eng,
                scale,
                pal.light,
                &ConfirmOpts {
                    title: i18n::tr("Delete Font"),
                    heading: &heading,
                    body: &reason,
                    confirm_label: i18n::tr("OK"),
                    cancel_label: i18n::tr("Close"),
                    danger: false,
                },
                &mut repaint,
            );
            return false;
        }

        let name = self
            .current_face()
            .map(Face::name)
            .unwrap_or_else(|| path_str.clone());
        let heading = tr_tpl(
            "Are you sure you want to move \u{201c}{0}\u{201d} to the Recycle Bin?",
            "Ви справді хочете перемістити «{0}» до Кошика?",
        )
        .replace("{0}", &name);
        let body = if self.faces.len() > 1 {
            let others: Vec<String> = self
                .faces
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != self.face_idx)
                .take(8)
                .map(|(_, f)| f.name())
                .collect();
            tr_tpl(
                "Deleting this font collection file will also remove other faces inside it: {0}.",
                "Видалення цього файлу колекції шрифтів також призведе до вилучення інших накреслень у ньому: {0}.",
            )
            .replace("{0}", &others.join(", "))
        } else {
            String::new()
        };

        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win_id,
            text_eng,
            scale,
            pal.light,
            &ConfirmOpts {
                title: i18n::tr("Delete Font"),
                heading: &heading,
                body: &body,
                confirm_label: i18n::tr("Yes"),
                cancel_label: i18n::tr("No"),
                danger: true,
            },
            &mut repaint,
        );
        if !ok {
            return false;
        }

        if let Err(e) = fontdb::delete(std::slice::from_ref(&path_str)) {
            dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text_eng,
                scale,
                pal.light,
                &ConfirmOpts {
                    title: i18n::tr("Delete Font"),
                    heading: i18n::tr("The font could not be deleted."),
                    body: &e.0,
                    confirm_label: i18n::tr("OK"),
                    cancel_label: i18n::tr("Close"),
                    danger: false,
                },
                &mut repaint,
            );
            return false;
        }
        self.closed = true;
        true
    }

    pub fn status_json(&self) -> Value {
        json!({
            "file": self.path.to_string_lossy().into_owned(),
            "face": self.current_face().map(Face::name),
            "faces": self.faces.len(),
            "install_enabled": self.install_enabled,
            "hidden": self.is_hidden,
            "can_hide": self.can_hide,
            "can_delete": self.can_delete,
            "state": self.state_label,
            "installs": self.installs,
            "lines": self.lines.len(),
            "visible": !self.closed,
        })
    }

    pub fn destroy(&mut self, conn: &RustConnection) {
        self.surf.release(conn);
        let _ = conn.free_gc(self.win.gc);
        let _ = conn.destroy_window(self.win.window);
        let _ = conn.flush();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonTone {
    Primary,
    Neutral,
    Danger,
}

#[allow(clippy::too_many_arguments)]
fn draw_push_button_toned(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    r: Rect,
    label: &str,
    enabled: bool,
    hovered: bool,
    tone: ButtonTone,
    scale: f32,
) {
    let bdr = scale.round().max(1.0) as i32;
    let brad = pal.pill_rad(r.w, r.h, scale);
    let (bg, border, fg) = if !enabled {
        (pal.btn_disabled_bg, pal.btn_disabled_border, pal.text_disabled)
    } else {
        match tone {
            ButtonTone::Primary => {
                let base = if hovered {
                    modern_ui::mix_rgb(pal.accent, (255, 255, 255), 0.14)
                } else {
                    pal.accent
                };
                (base, base, pal.on_accent)
            }
            ButtonTone::Danger => {
                let base = if hovered {
                    modern_ui::mix_rgb(pal.danger_bg, (255, 255, 255), 0.10)
                } else {
                    pal.danger_bg
                };
                (base, pal.danger_border, pal.danger_fg)
            }
            ButtonTone::Neutral => {
                if hovered {
                    (pal.btn_hover_bg, pal.btn_hover_border, pal.item_text)
                } else {
                    (pal.btn_bg, pal.btn_border, pal.item_text)
                }
            }
        }
    };
    modern_ui::fill_rounded_rect(surf, r.x, r.y, r.w, r.h, brad, bg);
    modern_ui::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, brad, bdr, border);
    let tw = text_eng.measure_width(label, 12.0, scale, FontRole::UiBold);
    let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiBold);
    let bw = surf.width();
    let bh = surf.height();
    text_eng.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        r.x + (r.w - tw) / 2,
        r.y + (r.h + asc - desc) / 2,
        r.x + r.w - bdr,
        label,
        12.0,
        scale,
        FontRole::UiBold,
        fg,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::modern_ui::ModernPaletteId;
    use nfua_common_rs::theme::{ThemeMode, UiStyle};

    #[test]
    fn test_viewer_button_safety_guards() {
        // System path is never a user file so Delete remains gated off
        assert!(!fontdb::is_user_file(Path::new("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf")));
        assert!(!fontdb::is_user_file(Path::new("/tmp/uninstalled-preview.ttf")));
    }

    #[test]
    fn test_offscreen_viewer_button_and_badge_render() {
        let Some(mut eng) = TextEngine::new(None) else {
            return;
        };
        for style in [UiStyle::Modern, UiStyle::Classic] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                let pal = Palette::for_palette_style(
                    ModernPaletteId::TitaniumNeon,
                    mode == ThemeMode::Light,
                    "#00d4ff",
                    style == UiStyle::Classic,
                );
                let mut surf = ShmSurface::new_offscreen(400, 120);
                surf.clear(pal.cmdbar);
                draw_push_button_toned(
                    &mut surf,
                    &mut eng,
                    &pal,
                    Rect::new(16, 16, 92, 32),
                    "Install",
                    true,
                    false,
                    ButtonTone::Primary,
                    2.0,
                );
                draw_push_button_toned(
                    &mut surf,
                    &mut eng,
                    &pal,
                    Rect::new(118, 16, 84, 32),
                    "Delete",
                    false,
                    false,
                    ButtonTone::Danger,
                    2.0,
                );
                assert!(surf.pixels().iter().any(|&b| b != 0));
            }
        }
    }
}
