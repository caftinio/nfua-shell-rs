//! Native modal X11 dialogs for `nfua-notepad-rs`:
//! 1. Unsaved Changes Confirmation (`Save` / `Don't Save` / `Cancel`)
//! 2. Rich System Font Picker (`Font:` filter + scrollable system families, `Font style:`,
//!    `Size:` list + custom entry, live FreeType `Sample` preview)
//! 3. Full `About Notepad` dialog (sharp 90° 3×3 NFUA emblem, summary, all 4 feature bullets,
//!    all 14 keyboard shortcuts with monospace keycaps, scrollable table)
//! 4. Full `View Help` / `Keyboard Shortcuts` reference dialog.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::i18n::{self, t, MsgKey};
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme;
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::x11::{workarea, Rect as ScreenRect};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity, InputFocus,
    KeyButMask, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::doc::Document;
use crate::fonts::{
    default_ui_family, enumerate_system_fonts, normalize_style_name, EditorFont, FONT_SIZES,
    FONT_STYLES,
};
use crate::settings::{expand_header_footer, PageSetup, APP_VERSION, PAPER_NAMES};
use crate::ui::{Palette, Rect, PT_TO_PX, UI_LOGICAL_PX};
use crate::x11_util::{
    clamp_window_rect, decode_keypress_char, handle_selection_request, set_dialog_hints,
    set_window_title, set_wm_class, set_wm_normal_hints, X11Atoms,
};

const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_KP_ENTER: u32 = 0xff8d;

pub const NOTEPAD_SUMMARY: &str =
    "A classic plain text editor that opens any text file without altering its bytes.";

pub const NOTEPAD_FEATURES: [&str; 4] = [
    "Preserves original encoding, line endings (LF / CRLF / CR / mixed), and raw invalid bytes",
    "Atomic saves with external-change checks and crash-safe unsaved session restore",
    "Find, Replace, Go To, word wrap, zoom, printing, and clickable status bar controls",
    "1-click Code Mode (Plain / Code) with syntax highlighting, line numbers, JSON formatter, and split Markdown preview",
];

pub const NOTEPAD_SHORTCUTS: [(&str, &str); 14] = [
    ("Ctrl+N / Ctrl+Shift+N", "New document / new window"),
    ("Ctrl+O / Ctrl+S / Ctrl+Shift+S", "Open / save / save as"),
    ("Ctrl+P", "Print document"),
    ("Ctrl+Z / Ctrl+Y", "Undo / redo (also Alt+Backspace / Ctrl+Shift+Z)"),
    ("Ctrl+X / Ctrl+C / Ctrl+V", "Cut / copy / paste (also Shift+Del / Ctrl+Ins / Shift+Ins)"),
    ("Ctrl+F / F3 / Shift+F3", "Find / find next / find previous"),
    ("Ctrl+H / Ctrl+G", "Replace / go to line"),
    ("Ctrl+A / F5", "Select all / insert time and date"),
    ("Ctrl+E / Ctrl+Shift+F", "Search selected text on web / Format JSON (2-space indent)"),
    ("Ctrl++ / Ctrl+- / Ctrl+0", "Zoom in / zoom out / restore 100% (or Ctrl+Wheel)"),
    ("Ctrl+Shift+M / Ctrl+Shift+U", "Toggle Code Mode (Plain / Code)"),
    ("Ctrl+Up / Ctrl+Down", "Scroll view one line without moving cursor"),
    ("Ctrl+Left / Ctrl+Right", "Move by word (Ctrl+Home / End: start / end of file)"),
    ("Ctrl+Backspace / Ctrl+Del", "Delete word left / right"),
];

pub const HELP_SECTIONS: [(&str, &[&str]); 4] = [
    (
        "Editing & Selection",
        &[
            "Click anywhere to move the caret; drag to select text character-by-character.",
            "Double-click selects a whole word; triple-click selects an entire line.",
            "Multi-level Undo (Ctrl+Z / Alt+Backspace) and Redo (Ctrl+Y / Ctrl+Shift+Z).",
            "Insert current time and date with F5 or Edit -> Time/Date.",
        ],
    ),
    (
        "Files, Encodings & Line Endings",
        &[
            "Opens UTF-8, UTF-8 with BOM, UTF-16 LE/BE, and ISO-8859-1 files cleanly.",
            "Preserves original LF, CRLF, CR, or mixed line endings and saves atomically.",
            "Prompts to Save, Don't Save, or Cancel before closing or replacing unsaved edits.",
            "Click the Encoding or Line Ending cells in the Status Bar to switch formats.",
        ],
    ),
    (
        "Search, Navigation & Web Search",
        &[
            "Find (Ctrl+F), Find Next (F3), Find Previous (Shift+F3), and Replace (Ctrl+H).",
            "Jump directly to any line with Go To (Ctrl+G) or by clicking Ln/Col in the Status Bar.",
            "Select any text and press Ctrl+E (or Edit / right-click -> Search the web...) to look it up on the web.",
        ],
    ),
    (
        "Fonts, Themes & Code Mode",
        &[
            "Format -> Font... opens the full system font picker with family search, Regular/Italic/Bold/Bold Italic styles, size list, and live sample preview.",
            "Format -> Word Wrap toggles soft wrapping; Ctrl+Wheel or Ctrl+Plus/Minus zooms 10%-500%.",
            "View -> Theme follows the shell look or pins Dark / Light mode.",
            "Code Mode (Plain | Code pill or Ctrl+Shift+M) enables 9-language syntax highlighting, line numbers, Ctrl+Shift+F JSON formatting, and split Markdown preview.",
        ],
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsavedChoice {
    Save,
    DontSave,
    Cancel,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FontSelection {
    pub family: String,
    pub style: String,
    pub size_pt: f32,
}

pub struct DialogCtx<'a> {
    pub conn: &'a RustConnection,
    pub screen_num: usize,
    pub parent_win: Window,
    pub parent_gc: u32,
    pub parent_surf: &'a ShmSurface,
    pub atoms: &'a X11Atoms,
    pub pkeys: &'a PhysicalKeys,
    pub text: &'a mut TextEngine,
    pub scale: f32,
    pub dark: bool,
    pub accent: (u8, u8, u8),
    pub own_clip: &'a str,
    pub test_listener: Option<&'a UnixListener>,
}

struct ModalWin {
    win: Window,
    parent_win: Window,
    gc: u32,
    depth: u8,
    root: Window,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    surf: ShmSurface,
}

impl ModalWin {
    fn create(
        ctx: &DialogCtx<'_>,
        title: &str,
        logical_w: i32,
        logical_h: i32,
    ) -> Result<Self, String> {
        let screen = &ctx.conn.setup().roots[ctx.screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let full_screen = ScreenRect {
            x: 0,
            y: 0,
            width: i32::from(screen.width_in_pixels),
            height: i32::from(screen.height_in_pixels),
        };
        let wa = workarea(ctx.conn, root, full_screen);

        let raw_w = ((logical_w as f32) * ctx.scale).round().max(280.0) as u32;
        let raw_h = ((logical_h as f32) * ctx.scale).round().max(140.0) as u32;
        let w = raw_w.min(wa.width.max(320) as u32);
        let h = raw_h.min(wa.height.max(240) as u32);

        // Center over parent window
        let (px, py) = ctx
            .conn
            .translate_coordinates(ctx.parent_win, root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (i32::from(r.dst_x), i32::from(r.dst_y)))
            .unwrap_or((wa.x + (wa.width - w as i32) / 2, wa.y + (wa.height - h as i32) / 2));
        let pw = ctx.parent_surf.width() as i32;
        let ph = ctx.parent_surf.height() as i32;
        let want_x = px + (pw - w as i32) / 2;
        let want_y = py + (ph - h as i32) / 2;
        let (x, y, cw, ch) = clamp_window_rect(want_x, want_y, w, h, wa);

        let win = ctx.conn.generate_id().map_err(|e| format!("{e}"))?;
        let gc = ctx.conn.generate_id().map_err(|e| format!("{e}"))?;
        let aux = CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW
                    | EventMask::FOCUS_CHANGE,
            );
        ctx.conn
            .create_window(
                depth,
                win,
                root,
                x as i16,
                y as i16,
                cw as u16,
                ch as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &aux,
            )
            .map_err(|e| format!("{e}"))?;
        ctx.conn
            .create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0))
            .map_err(|e| format!("{e}"))?;

        set_wm_class(ctx.conn, win, "nfua-notepad", "nfua-notepad");
        set_window_title(ctx.conn, win, ctx.atoms, title);
        set_dialog_hints(ctx.conn, win, ctx.parent_win, ctx.atoms);
        set_wm_normal_hints(
            ctx.conn,
            win,
            x,
            y,
            cw,
            ch,
            cw,
            ch,
            Some((cw, ch)),
            true,
        );

        let mut surf = ShmSurface::new(ctx.conn);
        surf.ensure_size(ctx.conn, cw, ch);

        Ok(Self {
            win,
            parent_win: ctx.parent_win,
            gc,
            depth,
            root,
            x,
            y,
            w: cw,
            h: ch,
            surf,
        })
    }

    fn map_and_present(&self, conn: &RustConnection) {
        let _ = conn.map_window(self.win);
        let _ = self.surf.present(conn, self.win, self.gc, self.depth);
        let _ = conn.flush();
    }

    fn present(&self, conn: &RustConnection) {
        let _ = self.surf.present(conn, self.win, self.gc, self.depth);
        let _ = conn.flush();
    }

    fn root_origin(&self, conn: &RustConnection) -> (i32, i32) {
        conn.translate_coordinates(self.win, self.root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (i32::from(r.dst_x), i32::from(r.dst_y)))
            .unwrap_or((self.x, self.y))
    }

    /// Destroy the dialog and hand the keyboard back to the editor window, but only when this
    /// dialog itself owns the focus: never steal it from a window the user switched to.
    fn destroy(mut self, conn: &RustConnection) {
        let restore_focus = self.parent_win != 0
            && conn
                .get_input_focus()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|f| modal_focus_should_return(f.focus, self.win));
        self.surf.release(conn);
        let _ = conn.free_gc(self.gc);
        if restore_focus {
            let _ = conn.set_input_focus(InputFocus::PARENT, self.parent_win, x11rb::CURRENT_TIME);
        }
        let _ = conn.destroy_window(self.win);
        let _ = conn.flush();
    }
}

/// Only the dialog's own focus (or `None`: no window would get keys at all) goes back to the
/// parent. `PointerRoot` already follows the pointer, and any other window keeps what it has.
fn modal_focus_should_return(focus: Window, modal: Window) -> bool {
    focus == modal || focus == x11rb::NONE
}

thread_local! {
    /// An event x11rb had already queued when a dialog loop was about to sleep.
    static CARRY_EVENT: std::cell::RefCell<Option<Event>> = const { std::cell::RefCell::new(None) };
}

/// Next X11 event for a dialog loop: the one [`wait_events`] set aside first, then the queue.
fn next_event(conn: &RustConnection) -> Option<Event> {
    CARRY_EVENT
        .with(|c| c.borrow_mut().take())
        .or_else(|| conn.poll_for_event().ok().flatten())
}

/// Sleep until X11 / test-socket activity, a stop signal, or `deadline` (`None` = no timeout,
/// so an idle dialog causes 0 wakeups).
fn wait_events(conn: &RustConnection, test_listener: Option<&UnixListener>, deadline: Option<Duration>) {
    // A reply wait after the drain (e.g. `root_origin`) can pull an event into x11rb's own
    // queue; the socket is then quiet and poll() would not report it.
    if let Ok(Some(ev)) = conn.poll_for_event() {
        CARRY_EVENT.with(|c| *c.borrow_mut() = Some(ev));
        return;
    }
    let xfd = conn.stream().as_raw_fd();
    let tfd = test_listener.map(|l| l.as_raw_fd()).unwrap_or(-1);
    crate::sleep_until_ready(xfd, tfd, deadline, false);
}

fn wrap_text_lines(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
) -> Vec<String> {
    if max_w <= 20 || s.is_empty() {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, logical_px, scale, role) <= max_w {
                cur = cand;
            } else if cur.is_empty() {
                // Single long token (e.g. file path): break by character
                let mut part = String::new();
                for ch in word.chars() {
                    let mut next = part.clone();
                    next.push(ch);
                    if !part.is_empty()
                        && text.measure_width(&next, logical_px, scale, role) > max_w
                    {
                        out.push(part);
                        part = ch.to_string();
                    } else {
                        part = next;
                    }
                }
                cur = part;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() || out.is_empty() {
            out.push(cur);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    label: &str,
    scale: f32,
    pal: &Palette,
    dark: bool,
    primary: bool,
    focused: bool,
    hovered: bool,
) {
    let bdr_px = ((1.0 * scale).round() as i32).max(1);
    let focus_px = ((2.0 * scale).round() as i32).max(1);

    let bg = if primary {
        if hovered {
            (
                pal.accent.0.saturating_add(16),
                pal.accent.1.saturating_add(16),
                pal.accent.2.saturating_add(16),
            )
        } else {
            pal.accent
        }
    } else if hovered {
        pal.btn_hover_bg
    } else {
        pal.btn_bg
    };
    let bdr = if primary || focused || hovered {
        pal.accent
    } else {
        pal.btn_bdr
    };
    let fg = if primary {
        theme::contrast_ink(bg)
    } else {
        pal.menu_fg
    };

    surf.fill_rect(r.x, r.y, r.w, r.h, bg);
    surf.stroke_rect(r.x, r.y, r.w, r.h, if focused { focus_px } else { bdr_px }, bdr);
    if focused && primary {
        let _ = dark;
        let inset = focus_px + bdr_px;
        surf.stroke_rect(
            r.x + inset,
            r.y + inset,
            (r.w - inset * 2).max(2),
            (r.h - inset * 2).max(2),
            bdr_px,
            fg,
        );
    }

    let tw = text.measure_width(label, UI_LOGICAL_PX, scale, FontRole::UiRegular);
    let tx = r.x + ((r.w - tw) / 2).max(bdr_px * 3);
    let ty = text.optical_baseline_y(r.y, r.h, UI_LOGICAL_PX, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        tx,
        ty,
        r.x + r.w - bdr_px * 2,
        label,
        UI_LOGICAL_PX,
        scale,
        FontRole::UiRegular,
        fg,
    );
}

fn service_dialog_test_socket(
    listener: Option<&UnixListener>,
    surf: &ShmSurface,
    state_json: &Value,
) {
    let Some(l) = listener else {
        return;
    };
    while let Ok((mut stream, _)) = l.accept() {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
        let mut line = String::new();
        let mut br = BufReader::new(&stream);
        if br.read_line(&mut line).is_err() {
            continue;
        }
        let cmd = line.trim();
        let reply = if cmd == "PING" {
            "PONG".to_string()
        } else if cmd == "DIALOG_STATE" || cmd == "STATE" {
            state_json.to_string()
        } else if let Some(rest) = cmd.strip_prefix("SHOT ") {
            match surf.save_png(Path::new(rest.trim())) {
                Ok(()) => "OK".to_string(),
                Err(e) => format!("ERR {e}"),
            }
        } else {
            "ERR dialog_modal".to_string()
        };
        let _ = writeln!(stream, "{reply}");
    }
}

// ===========================================================================
// 1. Unsaved Changes Confirmation Dialog ("Do you want to save changes to ...?")
// ===========================================================================

pub fn show_unsaved_dialog(
    ctx: &mut DialogCtx<'_>,
    doc_label: &str,
    shot_only: Option<&Path>,
) -> UnsavedChoice {
    let message = format!("Do you want to save changes to {doc_label}?");
    let s = |v: i32| ((v as f32) * ctx.scale).round() as i32;
    let pal = Palette::current(ctx.dark, ctx.accent);

    // Measure wrapped message to size dialog height cleanly
    let log_w = 430;
    let msg_pt = 11.5 * PT_TO_PX;
    let max_text_w = s(log_w - 40);
    let msg_lines = wrap_text_lines(ctx.text, &message, msg_pt, ctx.scale, FontRole::UiRegular, max_text_w);
    let (_asc, _desc, msg_lh) = ctx.text.line_metrics(msg_pt, ctx.scale, FontRole::UiRegular);
    let msg_block_h = ((msg_lines.len() as i32) * (msg_lh + s(4))).max(s(28));
    let log_h = ((msg_block_h as f32 / ctx.scale).ceil() as i32 + 102).clamp(146, 280);

    let Ok(mut mw) = ModalWin::create(ctx, i18n::tr("Notepad"), log_w, log_h) else {
        return UnsavedChoice::Cancel;
    };

    let mut focused_btn: usize = 0; // 0 = Save, 1 = Don't Save, 2 = Cancel
    let mut hovered_btn: Option<usize> = None;
    // Button pressed with the left button: it fires on mouse-up over the same button.
    let mut pressed_btn: Option<usize> = None;

    let render = |mw: &mut ModalWin,
                  text: &mut TextEngine,
                  focused_btn: usize,
                  hovered_btn: Option<usize>| -> [Rect; 3] {
        let w = mw.w as i32;
        let h = mw.h as i32;
        let bdr_px = s(1).max(1);
        let band_h = s(48);
        let top_h = h - band_h;

        let top_bg = pal.dlg_top_bg;
        let band_bg = pal.bar_bg;
        let instr_col = pal.dlg_instr;

        mw.surf.fill_rect(0, 0, w, top_h, top_bg);
        mw.surf.fill_rect(0, top_h, w, band_h, band_bg);
        mw.surf.fill_rect(0, top_h, w, bdr_px, pal.menu_border);

        let (m_asc, _, m_lh) = text.line_metrics(msg_pt, ctx.scale, FontRole::UiRegular);
        let step_y = m_lh + s(4);
        let total_msg_h = (msg_lines.len() as i32) * step_y - s(4);
        let mut y = ((top_h - total_msg_h) / 2).max(s(18));
        for line in &msg_lines {
            mw.surf.draw_text(
                text,
                s(20),
                y + m_asc,
                w - s(16),
                line,
                msg_pt,
                ctx.scale,
                FontRole::UiRegular,
                instr_col,
            );
            y += step_y;
        }

        let bh = s(26);
        let by = top_h + (band_h - bh) / 2;
        let gap = s(8);
        let dont_lbl = i18n::tr("Don't Save");
        let w_cancel = s(78).max(
            text.measure_width(t(MsgKey::Cancel), UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular)
                + s(20),
        );
        let w_dont = s(92).max(
            text.measure_width(dont_lbl, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular) + s(20),
        );
        let w_save = s(78).max(
            text.measure_width(t(MsgKey::Save), UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular)
                + s(20),
        );
        let x_cancel = w - s(16) - w_cancel;
        let x_dont = x_cancel - gap - w_dont;
        let x_save = x_dont - gap - w_save;

        let rects = [
            Rect::new(x_save, by, w_save, bh),
            Rect::new(x_dont, by, w_dont, bh),
            Rect::new(x_cancel, by, w_cancel, bh),
        ];
        let labels = [t(MsgKey::Save), dont_lbl, t(MsgKey::Cancel)];
        for i in 0..3 {
            draw_button(
                &mut mw.surf,
                text,
                rects[i],
                labels[i],
                ctx.scale,
                &pal,
                ctx.dark,
                i == 0,
                focused_btn == i,
                hovered_btn == Some(i),
            );
        }
        rects
    };

    let mut btn_rects = render(&mut mw, ctx.text, focused_btn, hovered_btn);
    mw.map_and_present(ctx.conn);

    if let Some(sp) = shot_only {
        let _ = mw.surf.save_png(sp);
        mw.destroy(ctx.conn);
        return UnsavedChoice::Cancel;
    }

    let mut choice = UnsavedChoice::Cancel;
    let mut open = true;
    while open && !crate::stop_requested() {
        let mut dirty = false;
        while let Some(ev) = next_event(ctx.conn) {
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == ctx.parent_win && e.count == 0 => {
                    let _ = ctx
                        .parent_surf
                        .present(ctx.conn, ctx.parent_win, ctx.parent_gc, mw.depth);
                }
                Event::SelectionRequest(req) => {
                    handle_selection_request(ctx.conn, ctx.atoms, &req, ctx.own_clip);
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == ctx.atoms.wm_protocols
                        && cm.data.as_data32()[0] == ctx.atoms.wm_delete_window
                    {
                        choice = UnsavedChoice::Cancel;
                        open = false;
                    }
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (i32::from(m.event_x), i32::from(m.event_y));
                    let nh = btn_rects.iter().position(|r| r.contains(px, py));
                    if nh != hovered_btn {
                        hovered_btn = nh;
                        dirty = true;
                    }
                }
                Event::LeaveNotify(l) if l.event == mw.win => {
                    if hovered_btn.is_some() {
                        hovered_btn = None;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win && bp.detail == 1 => {
                    let (px, py) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    pressed_btn = btn_rects.iter().position(|r| r.contains(px, py));
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    let (px, py) = (i32::from(br.event_x), i32::from(br.event_y));
                    let over = btn_rects.iter().position(|r| r.contains(px, py));
                    if let Some(idx) = pressed_btn.take().filter(|&p| Some(p) == over) {
                        choice = match idx {
                            0 => UnsavedChoice::Save,
                            1 => UnsavedChoice::DontSave,
                            _ => UnsavedChoice::Cancel,
                        };
                        open = false;
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = ctx.pkeys.group0_keysym(kp.detail);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ch = crate::shortcut_char(ks);
                    match ks {
                        XK_ESCAPE => {
                            choice = UnsavedChoice::Cancel;
                            open = false;
                        }
                        XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                            choice = match focused_btn {
                                0 => UnsavedChoice::Save,
                                1 => UnsavedChoice::DontSave,
                                _ => UnsavedChoice::Cancel,
                            };
                            open = false;
                        }
                        XK_LEFT => {
                            focused_btn = (focused_btn + 2) % 3;
                            dirty = true;
                        }
                        XK_RIGHT => {
                            focused_btn = (focused_btn + 1) % 3;
                            dirty = true;
                        }
                        XK_TAB => {
                            focused_btn = if shift {
                                (focused_btn + 2) % 3
                            } else {
                                (focused_btn + 1) % 3
                            };
                            dirty = true;
                        }
                        _ if ch == 's' => {
                            choice = UnsavedChoice::Save;
                            open = false;
                        }
                        _ if ch == 'n' => {
                            choice = UnsavedChoice::DontSave;
                            open = false;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        if dirty && open {
            btn_rects = render(&mut mw, ctx.text, focused_btn, hovered_btn);
            mw.present(ctx.conn);
        }

        if open && ctx.test_listener.is_some() {
            let (rx, ry) = mw.root_origin(ctx.conn);
            let labels = [t(MsgKey::Save), i18n::tr("Don't Save"), t(MsgKey::Cancel)];
            let btns: Vec<Value> = btn_rects
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    json!({
                        "label": labels[i],
                        "root_cx": rx + r.x + r.w / 2,
                        "root_cy": ry + r.y + r.h / 2,
                    })
                })
                .collect();
            let st_json = json!({
                "dialog": "unsaved",
                "title": "Notepad",
                "message": message,
                "focused": focused_btn,
                "buttons": btns,
            });
            service_dialog_test_socket(ctx.test_listener, &mw.surf, &st_json);
        }

        if open {
            wait_events(ctx.conn, ctx.test_listener, None);
        }
    }

    mw.destroy(ctx.conn);
    choice
}

// ===========================================================================
// 2. Rich System Font Picker Modal Dialog (Format -> Font...)
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontFocus {
    FamilyInput,
    StyleList,
    SizeInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontDrag {
    None,
    FamilyScroll { grab_y: i32 },
    SizeScroll { grab_y: i32 },
}

struct FontLayout {
    fam_input: Rect,
    fam_list: Rect,
    fam_sb_track: Option<Rect>,
    fam_sb_thumb: Option<Rect>,
    fam_row_h: i32,
    fam_vis_rows: usize,
    style_list: Rect,
    style_row_h: i32,
    size_input: Rect,
    size_list: Rect,
    size_sb_track: Option<Rect>,
    size_sb_thumb: Option<Rect>,
    size_row_h: i32,
    size_vis_rows: usize,
    ok_btn: Rect,
    cancel_btn: Rect,
}

pub fn show_font_dialog(
    ctx: &mut DialogCtx<'_>,
    current_family: Option<&str>,
    current_style: &str,
    current_pt: f32,
    mode: TextMode,
    shot_only: Option<&Path>,
) -> Option<FontSelection> {
    let all_families = enumerate_system_fonts();
    let initial_fam = current_family
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(default_ui_family);
    let mut selected_family = all_families
        .iter()
        .find(|f| f.eq_ignore_ascii_case(&initial_fam))
        .cloned()
        .unwrap_or_else(|| {
            all_families
                .first()
                .cloned()
                .unwrap_or_else(|| "Arial".to_string())
        });
    let mut filter_text = String::new();
    let mut selected_style = normalize_style_name(current_style).to_string();
    let mut size_pt = current_pt.clamp(6.0, 144.0);
    let mut size_input = format!("{}", size_pt.round() as i32);

    let mut focus = FontFocus::FamilyInput;
    let mut drag = FontDrag::None;
    let mut hover_btn: Option<usize> = None; // 0 = OK, 1 = Cancel

    let mut preview_font = EditorFont::new(Some(&selected_family), &selected_style, mode);

    let s = |v: i32| ((v as f32) * ctx.scale).round() as i32;
    let pal = Palette::current(ctx.dark, ctx.accent);

    let Ok(mut mw) = ModalWin::create(ctx, i18n::tr("Font"), 560, 470) else {
        return None;
    };

    let filtered_list = |filter: &str| -> Vec<String> {
        let q = filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            all_families.clone()
        } else {
            all_families
                .iter()
                .filter(|f| f.to_ascii_lowercase().contains(&q))
                .cloned()
                .collect()
        }
    };

    let mut shown_families = filtered_list(&filter_text);
    let init_idx = shown_families
        .iter()
        .position(|f| f.eq_ignore_ascii_case(&selected_family))
        .unwrap_or(0);
    let mut fam_scroll = init_idx.saturating_sub(3);
    let mut size_scroll: usize = FONT_SIZES
        .iter()
        .position(|&sz| sz == size_pt.round() as i32)
        .unwrap_or(3)
        .saturating_sub(2);
    let mut caret_vis = true;
    let mut last_blink = Instant::now();

    let render = |mw: &mut ModalWin,
                  text: &mut TextEngine,
                  preview_font: &mut Option<EditorFont>,
                  shown_families: &[String],
                  selected_family: &str,
                  filter_text: &str,
                  fam_scroll: usize,
                  selected_style: &str,
                  size_input: &str,
                  size_pt: f32,
                  size_scroll: usize,
                  focus: FontFocus,
                  hover_btn: Option<usize>,
                  caret_vis: bool| -> FontLayout {
        let w = mw.w as i32;
        let h = mw.h as i32;
        let bdr_px = s(1).max(1);
        let (ui_asc, _ui_desc, _) = text.line_metrics(UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);

        let dlg_bg = pal.dlg_bg;
        let list_bg = pal.dlg_card_bg;
        let bdr_col = pal.inp_bdr;

        mw.surf.fill_rect(0, 0, w, h, dlg_bg);

        let pad = s(16);
        let col_gap = s(12);
        let fam_w = s(252);
        let style_w = s(156);
        let size_w = (w - pad * 2 - col_gap * 2 - fam_w - style_w).max(s(88));

        let x_fam = pad;
        let x_style = x_fam + fam_w + col_gap;
        let x_size = x_style + style_w + col_gap;

        let lbl_y = s(14);
        let inp_y = s(34);
        let inp_h = s(24);
        let list_y = inp_y + inp_h + s(4);
        let list_h = s(206);
        let row_h = s(22);
        let sb_w = s(14);

        // Column headers
        for (cx, cw, title) in [
            (x_fam, fam_w, i18n::tr("Font:")),
            (x_style, style_w, i18n::tr("Font style:")),
            (x_size, size_w, i18n::tr("Size:")),
        ] {
            mw.surf.draw_text(
                text,
                cx,
                lbl_y + ui_asc,
                cx + cw,
                title,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                pal.menu_fg,
            );
        }

        // Helper for text inputs
        let draw_box = |surf: &mut ShmSurface,
                        text: &mut TextEngine,
                        r: Rect,
                        val: &str,
                        placeholder: &str,
                        is_focused: bool| {
            surf.fill_rect(r.x, r.y, r.w, r.h, list_bg);
            surf.stroke_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                bdr_px,
                if is_focused { pal.accent } else { bdr_col },
            );
            let ty = text.optical_baseline_y(r.y, r.h, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
            let (disp, col) = if val.is_empty() && !placeholder.is_empty() {
                (placeholder, pal.dim)
            } else {
                (val, pal.ed_fg)
            };
            let drawn = surf.draw_text(
                text,
                r.x + s(6),
                ty,
                r.x + r.w - s(6),
                disp,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                col,
            );
            if is_focused && caret_vis {
                let cx = if val.is_empty() {
                    r.x + s(6)
                } else {
                    (r.x + s(6) + drawn).min(r.x + r.w - s(4))
                };
                surf.fill_rect(cx, r.y + s(4), bdr_px, r.h - s(8), pal.caret);
            }
        };

        // 1. Font family filter input + scrollable list
        let fam_input = Rect::new(x_fam, inp_y, fam_w, inp_h);
        draw_box(
            &mut mw.surf,
            text,
            fam_input,
            filter_text,
            selected_family,
            focus == FontFocus::FamilyInput,
        );

        let fam_list = Rect::new(x_fam, list_y, fam_w, list_h);
        mw.surf.fill_rect(fam_list.x, fam_list.y, fam_list.w, fam_list.h, list_bg);
        let fam_vis_rows = ((list_h - bdr_px * 2) / row_h.max(1)).max(1) as usize;
        let need_fam_sb = shown_families.len() > fam_vis_rows;
        let fam_content_w = fam_list.w - bdr_px * 2 - if need_fam_sb { sb_w } else { 0 };

        for i in 0..fam_vis_rows {
            let idx = fam_scroll + i;
            if idx >= shown_families.len() {
                break;
            }
            let fam = &shown_families[idx];
            let ry = fam_list.y + bdr_px + (i as i32) * row_h;
            let is_sel = fam.eq_ignore_ascii_case(selected_family);
            if is_sel {
                mw.surf
                    .fill_rect(fam_list.x + bdr_px, ry, fam_content_w, row_h, pal.sel_bg);
            }
            let ty = text.optical_baseline_y(ry, row_h, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
            let elided = text.elide_right(
                fam,
                fam_content_w - s(12),
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
            );
            mw.surf.draw_text(
                text,
                fam_list.x + bdr_px + s(6),
                ty,
                fam_list.x + bdr_px + fam_content_w - s(4),
                &elided,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                if is_sel { pal.sel_fg } else { pal.ed_fg },
            );
        }

        let mut fam_sb_track = None;
        let mut fam_sb_thumb = None;
        if need_fam_sb {
            let tr = Rect::new(
                fam_list.x + fam_list.w - bdr_px - sb_w,
                fam_list.y + bdr_px,
                sb_w,
                fam_list.h - bdr_px * 2,
            );
            mw.surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sb_track);
            let max_s = shown_families.len().saturating_sub(fam_vis_rows).max(1);
            let th = clamp_len(
                ((fam_vis_rows as f32 / shown_families.len() as f32) * tr.h as f32).round() as i32,
                s(22),
                tr.h,
            );
            let avail = (tr.h - th).max(0);
            let ty = tr.y + ((fam_scroll.min(max_s) as f32 / max_s as f32) * avail as f32).round() as i32;
            let thumb = Rect::new(tr.x + s(2), ty, (tr.w - s(4)).max(4), th);
            mw.surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, pal.sb_thumb);
            fam_sb_track = Some(tr);
            fam_sb_thumb = Some(thumb);
        }
        mw.surf
            .stroke_rect(fam_list.x, fam_list.y, fam_list.w, fam_list.h, bdr_px, bdr_col);

        // 2. Font style display box + list (Regular / Italic / Bold / Bold Italic)
        let style_box = Rect::new(x_style, inp_y, style_w, inp_h);
        let disp_selected_style = i18n::tr_dyn(selected_style);
        draw_box(&mut mw.surf, text, style_box, &disp_selected_style, "", false);

        let style_list = Rect::new(x_style, list_y, style_w, list_h);
        mw.surf
            .fill_rect(style_list.x, style_list.y, style_list.w, style_list.h, list_bg);
        for (i, &st_name) in FONT_STYLES.iter().enumerate() {
            let ry = style_list.y + bdr_px + (i as i32) * row_h;
            let is_sel = st_name.eq_ignore_ascii_case(selected_style);
            if is_sel {
                mw.surf.fill_rect(
                    style_list.x + bdr_px,
                    ry,
                    style_list.w - bdr_px * 2,
                    row_h,
                    pal.sel_bg,
                );
            }
            let role = if st_name.contains("Bold") {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let ty = text.optical_baseline_y(ry, row_h, UI_LOGICAL_PX, ctx.scale, role);
            mw.surf.draw_text(
                text,
                style_list.x + bdr_px + s(6),
                ty,
                style_list.x + style_list.w - s(6),
                i18n::tr(st_name),
                UI_LOGICAL_PX,
                ctx.scale,
                role,
                if is_sel { pal.sel_fg } else { pal.ed_fg },
            );
        }
        mw.surf.stroke_rect(
            style_list.x,
            style_list.y,
            style_list.w,
            style_list.h,
            bdr_px,
            if focus == FontFocus::StyleList {
                pal.accent
            } else {
                bdr_col
            },
        );

        // 3. Size editable input + scrollable list
        let size_input_rect = Rect::new(x_size, inp_y, size_w, inp_h);
        draw_box(
            &mut mw.surf,
            text,
            size_input_rect,
            size_input,
            "",
            focus == FontFocus::SizeInput,
        );

        let size_list = Rect::new(x_size, list_y, size_w, list_h);
        mw.surf
            .fill_rect(size_list.x, size_list.y, size_list.w, size_list.h, list_bg);
        let size_vis_rows = ((list_h - bdr_px * 2) / row_h.max(1)).max(1) as usize;
        let need_size_sb = FONT_SIZES.len() > size_vis_rows;
        let size_content_w = size_list.w - bdr_px * 2 - if need_size_sb { sb_w } else { 0 };
        let cur_sz_i = size_pt.round() as i32;

        for i in 0..size_vis_rows {
            let idx = size_scroll + i;
            if idx >= FONT_SIZES.len() {
                break;
            }
            let sz = FONT_SIZES[idx];
            let ry = size_list.y + bdr_px + (i as i32) * row_h;
            let is_sel = sz == cur_sz_i;
            if is_sel {
                mw.surf
                    .fill_rect(size_list.x + bdr_px, ry, size_content_w, row_h, pal.sel_bg);
            }
            let ty = text.optical_baseline_y(ry, row_h, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
            let sz_s = sz.to_string();
            mw.surf.draw_text(
                text,
                size_list.x + bdr_px + s(6),
                ty,
                size_list.x + bdr_px + size_content_w - s(4),
                &sz_s,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                if is_sel { pal.sel_fg } else { pal.ed_fg },
            );
        }

        let mut size_sb_track = None;
        let mut size_sb_thumb = None;
        if need_size_sb {
            let tr = Rect::new(
                size_list.x + size_list.w - bdr_px - sb_w,
                size_list.y + bdr_px,
                sb_w,
                size_list.h - bdr_px * 2,
            );
            mw.surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sb_track);
            let max_s = FONT_SIZES.len().saturating_sub(size_vis_rows).max(1);
            let th = clamp_len(
                ((size_vis_rows as f32 / FONT_SIZES.len() as f32) * tr.h as f32).round() as i32,
                s(22),
                tr.h,
            );
            let avail = (tr.h - th).max(0);
            let ty = tr.y + ((size_scroll.min(max_s) as f32 / max_s as f32) * avail as f32).round() as i32;
            let thumb = Rect::new(tr.x + s(2), ty, (tr.w - s(4)).max(4), th);
            mw.surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, pal.sb_thumb);
            size_sb_track = Some(tr);
            size_sb_thumb = Some(thumb);
        }
        mw.surf
            .stroke_rect(size_list.x, size_list.y, size_list.w, size_list.h, bdr_px, bdr_col);

        // 4. Live Sample Preview Box
        let samp_top = list_y + list_h + s(16);
        let samp_h = s(112);
        let samp_rect = Rect::new(pad, samp_top, w - pad * 2, samp_h);
        mw.surf
            .fill_rect(samp_rect.x, samp_rect.y, samp_rect.w, samp_rect.h, list_bg);
        mw.surf
            .stroke_rect(samp_rect.x, samp_rect.y, samp_rect.w, samp_rect.h, bdr_px, bdr_col);

        // Group box header label ("Sample") on top border
        let hdr_lbl = i18n::tr(" Sample ");
        let hdr_w = text.measure_width(hdr_lbl, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
        mw.surf
            .fill_rect(samp_rect.x + s(10), samp_rect.y - s(8), hdr_w + s(4), s(16), dlg_bg);
        mw.surf.draw_text(
            text,
            samp_rect.x + s(12),
            samp_rect.y - s(8) + ui_asc,
            samp_rect.x + samp_rect.w - s(10),
            hdr_lbl,
            UI_LOGICAL_PX,
            ctx.scale,
            FontRole::UiRegular,
            pal.menu_fg,
        );

        let sample_str = "AaBbYyZz 0123456789";
        let preview_pt = size_pt.clamp(8.0, 36.0);
        let preview_lpx = preview_pt * PT_TO_PX;
        if let Some(ref mut pf) = preview_font {
            pf.set_font(Some(selected_family), selected_style);
            let (p_asc, p_desc, _) = pf.line_metrics(preview_lpx, ctx.scale);
            let pw = pf.measure_width(sample_str, preview_lpx, ctx.scale);
            let px0 = samp_rect.x + ((samp_rect.w - pw) / 2).max(s(10));
            let py_base =
                samp_rect.y + ((samp_rect.h - s(18) - (p_asc + p_desc)) / 2) + p_asc + s(2);
            pf.draw_line(
                &mut mw.surf,
                px0,
                py_base,
                samp_rect.x + s(6),
                samp_rect.x + samp_rect.w - s(6),
                sample_str,
                preview_lpx,
                ctx.scale,
                pal.ed_fg,
            );
        }

        // Subtle footer caption inside sample box showing exact chosen family/style/size + total fonts
        let meta = format!(
            "{selected_family} · {} · {} pt   ({} installed fonts)",
            i18n::tr_dyn(selected_style),
            size_pt.round() as i32,
            all_families.len()
        );
        mw.surf.draw_text(
            text,
            samp_rect.x + s(10),
            samp_rect.y + samp_rect.h - s(18) + ui_asc,
            samp_rect.x + samp_rect.w - s(10),
            &meta,
            8.0 * PT_TO_PX,
            ctx.scale,
            FontRole::UiRegular,
            pal.dim,
        );

        // 5. Bottom OK / Cancel buttons
        let bh = s(28);
        let bw_ok = s(86).max(
            text.measure_width(t(MsgKey::Ok), UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular) + s(20),
        );
        let bw_cancel = s(86).max(
            text.measure_width(t(MsgKey::Cancel), UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular)
                + s(20),
        );
        let bw = bw_ok.max(bw_cancel);
        let by = h - s(16) - bh;
        let cancel_btn = Rect::new(w - pad - bw, by, bw, bh);
        let ok_btn = Rect::new(cancel_btn.x - s(8) - bw, by, bw, bh);
        draw_button(
            &mut mw.surf,
            text,
            ok_btn,
            t(MsgKey::Ok),
            ctx.scale,
            &pal,
            ctx.dark,
            true,
            false,
            hover_btn == Some(0),
        );
        draw_button(
            &mut mw.surf,
            text,
            cancel_btn,
            t(MsgKey::Cancel),
            ctx.scale,
            &pal,
            ctx.dark,
            false,
            false,
            hover_btn == Some(1),
        );

        FontLayout {
            fam_input,
            fam_list,
            fam_sb_track,
            fam_sb_thumb,
            fam_row_h: row_h,
            fam_vis_rows,
            style_list,
            style_row_h: row_h,
            size_input: size_input_rect,
            size_list,
            size_sb_track,
            size_sb_thumb,
            size_row_h: row_h,
            size_vis_rows,
            ok_btn,
            cancel_btn,
        }
    };

    let mut fl = render(
        &mut mw,
        ctx.text,
        &mut preview_font,
        &shown_families,
        &selected_family,
        &filter_text,
        fam_scroll,
        &selected_style,
        &size_input,
        size_pt,
        size_scroll,
        focus,
        hover_btn,
        caret_vis,
    );
    mw.map_and_present(ctx.conn);

    if let Some(sp) = shot_only {
        let _ = mw.surf.save_png(sp);
        mw.destroy(ctx.conn);
        return None;
    }

    let mut result: Option<FontSelection> = None;
    let mut open = true;
    while open && !crate::stop_requested() {
        let mut dirty = false;
        while let Some(ev) = next_event(ctx.conn) {
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == ctx.parent_win && e.count == 0 => {
                    let _ = ctx
                        .parent_surf
                        .present(ctx.conn, ctx.parent_win, ctx.parent_gc, mw.depth);
                }
                Event::SelectionRequest(req) => {
                    handle_selection_request(ctx.conn, ctx.atoms, &req, ctx.own_clip);
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == ctx.atoms.wm_protocols
                        && cm.data.as_data32()[0] == ctx.atoms.wm_delete_window
                    {
                        open = false;
                    }
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    drag = FontDrag::None;
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (i32::from(m.event_x), i32::from(m.event_y));
                    match drag {
                        FontDrag::FamilyScroll { grab_y } => {
                            if let (Some(tr), Some(th)) = (fl.fam_sb_track, fl.fam_sb_thumb) {
                                let avail = (tr.h - th.h).max(1);
                                let rel = (py - tr.y - grab_y).clamp(0, avail);
                                let max_s = shown_families.len().saturating_sub(fl.fam_vis_rows);
                                let ns = ((rel as f32 / avail as f32) * max_s as f32).round() as usize;
                                if ns != fam_scroll {
                                    fam_scroll = ns;
                                    dirty = true;
                                }
                            }
                        }
                        FontDrag::SizeScroll { grab_y } => {
                            if let (Some(tr), Some(th)) = (fl.size_sb_track, fl.size_sb_thumb) {
                                let avail = (tr.h - th.h).max(1);
                                let rel = (py - tr.y - grab_y).clamp(0, avail);
                                let max_s = FONT_SIZES.len().saturating_sub(fl.size_vis_rows);
                                let ns = ((rel as f32 / avail as f32) * max_s as f32).round() as usize;
                                if ns != size_scroll {
                                    size_scroll = ns;
                                    dirty = true;
                                }
                            }
                        }
                        FontDrag::None => {
                            let nh = if fl.ok_btn.contains(px, py) {
                                Some(0)
                            } else if fl.cancel_btn.contains(px, py) {
                                Some(1)
                            } else {
                                None
                            };
                            if nh != hover_btn {
                                hover_btn = nh;
                                dirty = true;
                            }
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win => {
                    let (px, py) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    // Mouse wheel on Family or Size list
                    if bp.detail == 4 || bp.detail == 5 {
                        let up = bp.detail == 4;
                        if fl.fam_list.contains(px, py) {
                            let max_s = shown_families.len().saturating_sub(fl.fam_vis_rows);
                            let ns = if up {
                                fam_scroll.saturating_sub(3)
                            } else {
                                (fam_scroll + 3).min(max_s)
                            };
                            if ns != fam_scroll {
                                fam_scroll = ns;
                                dirty = true;
                            }
                        } else if fl.size_list.contains(px, py) {
                            let max_s = FONT_SIZES.len().saturating_sub(fl.size_vis_rows);
                            let ns = if up {
                                size_scroll.saturating_sub(2)
                            } else {
                                (size_scroll + 2).min(max_s)
                            };
                            if ns != size_scroll {
                                size_scroll = ns;
                                dirty = true;
                            }
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }
                    if fl.ok_btn.contains(px, py) {
                        result = Some(FontSelection {
                            family: selected_family.clone(),
                            style: selected_style.clone(),
                            size_pt,
                        });
                        open = false;
                        continue;
                    }
                    if fl.cancel_btn.contains(px, py) {
                        open = false;
                        continue;
                    }
                    if fl.fam_input.contains(px, py) {
                        focus = FontFocus::FamilyInput;
                        caret_vis = true;
                        last_blink = Instant::now();
                        dirty = true;
                    } else if fl.size_input.contains(px, py) {
                        focus = FontFocus::SizeInput;
                        caret_vis = true;
                        last_blink = Instant::now();
                        dirty = true;
                    } else if fl.fam_sb_track.is_some_and(|r| r.contains(px, py)) {
                        if let Some(th) = fl.fam_sb_thumb {
                            if th.contains(px, py) {
                                drag = FontDrag::FamilyScroll { grab_y: py - th.y };
                            } else {
                                let max_s = shown_families.len().saturating_sub(fl.fam_vis_rows);
                                fam_scroll = if py < th.y {
                                    fam_scroll.saturating_sub(fl.fam_vis_rows.max(1))
                                } else {
                                    (fam_scroll + fl.fam_vis_rows.max(1)).min(max_s)
                                };
                                dirty = true;
                            }
                        }
                    } else if fl.fam_list.contains(px, py) {
                        focus = FontFocus::FamilyInput;
                        let row = ((py - fl.fam_list.y) / fl.fam_row_h.max(1)).max(0) as usize;
                        let idx = fam_scroll + row;
                        if let Some(fam) = shown_families.get(idx) {
                            selected_family = fam.clone();
                            dirty = true;
                        }
                    } else if fl.style_list.contains(px, py) {
                        focus = FontFocus::StyleList;
                        let row = ((py - fl.style_list.y) / fl.style_row_h.max(1)).max(0) as usize;
                        if let Some(&st_name) = FONT_STYLES.get(row) {
                            selected_style = st_name.to_string();
                            dirty = true;
                        }
                    } else if fl.size_sb_track.is_some_and(|r| r.contains(px, py)) {
                        if let Some(th) = fl.size_sb_thumb {
                            if th.contains(px, py) {
                                drag = FontDrag::SizeScroll { grab_y: py - th.y };
                            } else {
                                let max_s = FONT_SIZES.len().saturating_sub(fl.size_vis_rows);
                                size_scroll = if py < th.y {
                                    size_scroll.saturating_sub(fl.size_vis_rows.max(1))
                                } else {
                                    (size_scroll + fl.size_vis_rows.max(1)).min(max_s)
                                };
                                dirty = true;
                            }
                        }
                    } else if fl.size_list.contains(px, py) {
                        focus = FontFocus::SizeInput;
                        let row = ((py - fl.size_list.y) / fl.size_row_h.max(1)).max(0) as usize;
                        let idx = size_scroll + row;
                        if let Some(&sz) = FONT_SIZES.get(idx) {
                            size_pt = sz as f32;
                            size_input = sz.to_string();
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = ctx.pkeys.group0_keysym(kp.detail);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    caret_vis = true;
                    last_blink = Instant::now();

                    if ks == XK_ESCAPE {
                        open = false;
                        continue;
                    }
                    if ks == XK_RETURN || ks == XK_KP_ENTER {
                        result = Some(FontSelection {
                            family: selected_family.clone(),
                            style: selected_style.clone(),
                            size_pt,
                        });
                        open = false;
                        continue;
                    }
                    if ks == XK_TAB {
                        focus = match focus {
                            FontFocus::FamilyInput => FontFocus::StyleList,
                            FontFocus::StyleList => FontFocus::SizeInput,
                            FontFocus::SizeInput => FontFocus::FamilyInput,
                        };
                        dirty = true;
                        continue;
                    }

                    match focus {
                        FontFocus::FamilyInput => match ks {
                            XK_UP | XK_DOWN | XK_PAGE_UP | XK_PAGE_DOWN => {
                                if !shown_families.is_empty() {
                                    let cur = shown_families
                                        .iter()
                                        .position(|f| f.eq_ignore_ascii_case(&selected_family))
                                        .unwrap_or(0);
                                    let step = if ks == XK_PAGE_UP || ks == XK_PAGE_DOWN {
                                        fl.fam_vis_rows.max(1)
                                    } else {
                                        1
                                    };
                                    let next = if ks == XK_UP || ks == XK_PAGE_UP {
                                        cur.saturating_sub(step)
                                    } else {
                                        (cur + step).min(shown_families.len() - 1)
                                    };
                                    selected_family = shown_families[next].clone();
                                    if next < fam_scroll {
                                        fam_scroll = next;
                                    } else if next >= fam_scroll + fl.fam_vis_rows {
                                        fam_scroll = next + 1 - fl.fam_vis_rows;
                                    }
                                    dirty = true;
                                }
                            }
                            XK_BACKSPACE => {
                                if filter_text.pop().is_some() {
                                    shown_families = filtered_list(&filter_text);
                                    fam_scroll = 0;
                                    if !shown_families
                                        .iter()
                                        .any(|f| f.eq_ignore_ascii_case(&selected_family))
                                    {
                                        if let Some(first) = shown_families.first() {
                                            selected_family = first.clone();
                                        }
                                    }
                                    dirty = true;
                                }
                            }
                            _ if !ctrl && !alt => {
                                if let Some(ch) = decode_keypress_char(ctx.conn, kp.detail, kp.state)
                                {
                                    if !ch.is_control() {
                                        filter_text.push(ch);
                                        shown_families = filtered_list(&filter_text);
                                        fam_scroll = 0;
                                        if let Some(first) = shown_families.first() {
                                            selected_family = first.clone();
                                        }
                                        dirty = true;
                                    }
                                }
                            }
                            _ => {}
                        },
                        FontFocus::StyleList => {
                            let cur = FONT_STYLES
                                .iter()
                                .position(|s| s.eq_ignore_ascii_case(&selected_style))
                                .unwrap_or(0);
                            if ks == XK_UP && cur > 0 {
                                selected_style = FONT_STYLES[cur - 1].to_string();
                                dirty = true;
                            } else if ks == XK_DOWN && cur + 1 < FONT_STYLES.len() {
                                selected_style = FONT_STYLES[cur + 1].to_string();
                                dirty = true;
                            }
                        }
                        FontFocus::SizeInput => match ks {
                            XK_UP | XK_DOWN => {
                                let cur = FONT_SIZES
                                    .iter()
                                    .position(|&sz| sz == size_pt.round() as i32)
                                    .unwrap_or(3);
                                let next = if ks == XK_UP {
                                    cur.saturating_sub(1)
                                } else {
                                    (cur + 1).min(FONT_SIZES.len() - 1)
                                };
                                size_pt = FONT_SIZES[next] as f32;
                                size_input = FONT_SIZES[next].to_string();
                                if next < size_scroll {
                                    size_scroll = next;
                                } else if next >= size_scroll + fl.size_vis_rows {
                                    size_scroll = next + 1 - fl.size_vis_rows;
                                }
                                dirty = true;
                            }
                            XK_BACKSPACE => {
                                size_input.pop();
                                if let Ok(v) = size_input.trim().parse::<f32>() {
                                    if (6.0..=144.0).contains(&v) {
                                        size_pt = v;
                                    }
                                }
                                dirty = true;
                            }
                            _ if !ctrl && !alt => {
                                if let Some(ch) = decode_keypress_char(ctx.conn, kp.detail, kp.state)
                                {
                                    if (ch.is_ascii_digit() || ch == '.') && size_input.len() < 5 {
                                        size_input.push(ch);
                                        if let Ok(v) = size_input.trim().parse::<f32>() {
                                            if (6.0..=144.0).contains(&v) {
                                                size_pt = v;
                                            }
                                        }
                                        dirty = true;
                                    }
                                }
                            }
                            _ => {}
                        },
                    }
                }
                _ => {}
            }
        }

        if open && drag == FontDrag::None && last_blink.elapsed() >= Duration::from_millis(530) {
            caret_vis = !caret_vis;
            last_blink = Instant::now();
            dirty = true;
        }

        if dirty && open {
            fl = render(
                &mut mw,
                ctx.text,
                &mut preview_font,
                &shown_families,
                &selected_family,
                &filter_text,
                fam_scroll,
                &selected_style,
                &size_input,
                size_pt,
                size_scroll,
                focus,
                hover_btn,
                caret_vis,
            );
            mw.present(ctx.conn);
        }

        if open && ctx.test_listener.is_some() {
            let (rx, ry) = mw.root_origin(ctx.conn);
            let st_json = json!({
                "dialog": "font",
                "title": "Font",
                "total_families": all_families.len(),
                "shown_families": shown_families.len(),
                "selected_family": selected_family,
                "selected_style": selected_style,
                "size_pt": size_pt,
                "fam_input_cx": rx + fl.fam_input.x + fl.fam_input.w / 2,
                "fam_input_cy": ry + fl.fam_input.y + fl.fam_input.h / 2,
                "style_bold_cx": rx + fl.style_list.x + fl.style_list.w / 2,
                "style_bold_cy": ry + fl.style_list.y + fl.style_row_h * 2 + fl.style_row_h / 2,
                "size_input_cx": rx + fl.size_input.x + fl.size_input.w / 2,
                "size_input_cy": ry + fl.size_input.y + fl.size_input.h / 2,
                "ok_cx": rx + fl.ok_btn.x + fl.ok_btn.w / 2,
                "ok_cy": ry + fl.ok_btn.y + fl.ok_btn.h / 2,
                "cancel_cx": rx + fl.cancel_btn.x + fl.cancel_btn.w / 2,
                "cancel_cy": ry + fl.cancel_btn.y + fl.cancel_btn.h / 2,
            });
            service_dialog_test_socket(ctx.test_listener, &mw.surf, &st_json);
        }

        if open {
            let blink_due = (drag == FontDrag::None)
                .then(|| Duration::from_millis(530).saturating_sub(last_blink.elapsed()));
            wait_events(ctx.conn, ctx.test_listener, blink_due);
        }
    }

    mw.destroy(ctx.conn);
    result
}

// ===========================================================================
// 3. Full About Notepad Modal Dialog (1:1 with Python dialogs.py + nfua_common/qt/about.py)
// ===========================================================================

pub fn show_about_dialog(ctx: &mut DialogCtx<'_>, shot_only: Option<&Path>) {
    let s = |v: i32| ((v as f32) * ctx.scale).round() as i32;
    let pal = Palette::current(ctx.dark, ctx.accent);

    let Ok(mut mw) = ModalWin::create(ctx, i18n::tr("About Notepad"), 600, 684) else {
        return;
    };

    let mut scroll_px: i32 = 0;
    let mut hover_ok = false;
    let mut dragging_sb: Option<i32> = None;

    let render = |mw: &mut ModalWin,
                  text: &mut TextEngine,
                  scroll_px: &mut i32,
                  hover_ok: bool|
     -> (Rect, Option<Rect>, Option<Rect>, i32) {
        let w = mw.w as i32;
        let h = mw.h as i32;
        let bdr_px = s(1).max(1);

        let dlg_bg = pal.dlg_bg;
        let pill_bg = pal.dlg_pill_bg;
        let pill_bdr = pal.dlg_pill_bdr;
        let div_col = pal.dlg_div;

        mw.surf.fill_rect(0, 0, w, h, dlg_bg);

        let pad_x = s(24);
        let mut y = s(22);

        // Header: sharp 90° 3×3 NFUA emblem + Title + Version pill + Summary
        let logo_sz = s(48);
        mw.surf.draw_nfua_logo_3x3(pad_x, y, logo_sz);

        let hx = pad_x + logo_sz + s(16);
        let title_lpx = 13.5 * PT_TO_PX;
        let (t_asc, t_desc, _) = text.line_metrics(title_lpx, ctx.scale, FontRole::UiBold);
        let title_w = mw.surf.draw_text(
            text,
            hx,
            y + t_asc,
            w - pad_x,
            i18n::tr("Notepad"),
            title_lpx,
            ctx.scale,
            FontRole::UiBold,
            pal.menu_fg,
        );

        let ver_lpx = 8.5 * PT_TO_PX;
        let (v_asc, v_desc, _) = text.line_metrics(ver_lpx, ctx.scale, FontRole::UiBold);
        let vw = text.measure_width(APP_VERSION, ver_lpx, ctx.scale, FontRole::UiBold);
        let pill_w = vw + s(16);
        let pill_h = (v_asc + v_desc) + s(6);
        let pill_x = hx + title_w + s(10);
        let pill_y = y + ((t_asc + t_desc) - pill_h) / 2;
        mw.surf.fill_rect(pill_x, pill_y, pill_w, pill_h, pill_bg);
        mw.surf.stroke_rect(pill_x, pill_y, pill_w, pill_h, bdr_px, pill_bdr);
        let pill_ty = text.optical_baseline_y(pill_y, pill_h, ver_lpx, ctx.scale, FontRole::UiBold);
        mw.surf.draw_text(
            text,
            pill_x + (pill_w - vw) / 2,
            pill_ty,
            pill_x + pill_w - s(4),
            APP_VERSION,
            ver_lpx,
            ctx.scale,
            FontRole::UiBold,
            pal.dim,
        );

        let sum_lpx = 9.5 * PT_TO_PX;
        let (s_asc, _, s_lh) = text.line_metrics(sum_lpx, ctx.scale, FontRole::UiRegular);
        let sum_lines = wrap_text_lines(
            text,
            i18n::tr(NOTEPAD_SUMMARY),
            sum_lpx,
            ctx.scale,
            FontRole::UiRegular,
            w - hx - pad_x,
        );
        let mut sy = y + (t_asc + t_desc) + s(6);
        for line in &sum_lines {
            mw.surf.draw_text(
                text,
                hx,
                sy + s_asc,
                w - pad_x,
                line,
                sum_lpx,
                ctx.scale,
                FontRole::UiRegular,
                pal.menu_fg,
            );
            sy += s_lh + s(2);
        }
        y = sy.max(y + logo_sz) + s(14);

        // ALL 4 feature bullets
        let feat_lpx = 9.0 * PT_TO_PX;
        let (f_asc, _, f_lh) = text.line_metrics(feat_lpx, ctx.scale, FontRole::UiRegular);
        for feat in &NOTEPAD_FEATURES {
            mw.surf.draw_text(
                text,
                pad_x + s(2),
                y + f_asc,
                pad_x + s(18),
                "\u{2022}",
                feat_lpx,
                ctx.scale,
                FontRole::UiBold,
                pal.accent,
            );
            let lines = wrap_text_lines(
                text,
                i18n::tr(feat),
                feat_lpx,
                ctx.scale,
                FontRole::UiRegular,
                w - pad_x * 2 - s(16),
            );
            for line in &lines {
                mw.surf.draw_text(
                    text,
                    pad_x + s(16),
                    y + f_asc,
                    w - pad_x,
                    line,
                    feat_lpx,
                    ctx.scale,
                    FontRole::UiRegular,
                    pal.menu_fg,
                );
                y += f_lh + s(2);
            }
            y += s(4);
        }

        // Subtle 1px horizontal divider
        y += s(6);
        mw.surf.fill_rect(pad_x, y, w - pad_x * 2, bdr_px, div_col);
        y += s(12);

        // Section heading: Keyboard Shortcuts
        let sec_lpx = 9.5 * PT_TO_PX;
        let (sh_asc, _, sh_lh) = text.line_metrics(sec_lpx, ctx.scale, FontRole::UiBold);
        mw.surf.draw_text(
            text,
            pad_x,
            y + sh_asc,
            w - pad_x,
            i18n::tr("Keyboard Shortcuts"),
            sec_lpx,
            ctx.scale,
            FontRole::UiBold,
            pal.menu_fg,
        );
        y += sh_lh + s(8);

        // Footer + OK button area reserved at bottom
        let footer_h = s(68);
        let list_rect = Rect::new(pad_x, y, w - pad_x * 2, (h - y - footer_h).max(s(120)));

        // Measure keycap column width across ALL 14 shortcuts
        let key_lpx = 8.5 * PT_TO_PX;
        let (k_asc, k_desc, _) = text.line_metrics(key_lpx, ctx.scale, FontRole::Mono);
        let mut max_key_w = s(120);
        for (keys, _) in &NOTEPAD_SHORTCUTS {
            let kw = text.measure_width(keys, key_lpx, ctx.scale, FontRole::Mono) + s(16);
            max_key_w = max_key_w.max(kw);
        }
        let sb_w = s(12);
        let desc_x = list_rect.x + max_key_w + s(12);
        let desc_max_w = (list_rect.x + list_rect.w - sb_w - s(6) - desc_x).max(s(120));
        let row_h = (k_asc + k_desc + s(10)).max(f_lh + s(8));
        let row_gap = s(5);

        let mut row_heights = Vec::with_capacity(NOTEPAD_SHORTCUTS.len());
        let mut total_h = 0i32;
        for (_, desc) in &NOTEPAD_SHORTCUTS {
            let dlines = wrap_text_lines(
                text,
                i18n::tr(desc),
                feat_lpx,
                ctx.scale,
                FontRole::UiRegular,
                desc_max_w,
            );
            let rh = row_h.max((dlines.len() as i32) * (f_lh + s(2)) + s(4));
            row_heights.push((rh, dlines));
            total_h += rh + row_gap;
        }
        let max_scroll = (total_h - list_rect.h).max(0);
        *scroll_px = (*scroll_px).clamp(0, max_scroll);

        // Draw visible shortcut rows clipped to list_rect
        let mut cy = list_rect.y - *scroll_px;
        for (idx, (keys, _)) in NOTEPAD_SHORTCUTS.iter().enumerate() {
            let (rh, ref dlines) = row_heights[idx];
            if cy + rh >= list_rect.y
                && cy < list_rect.y + list_rect.h
                && cy >= list_rect.y - s(2)
                && cy + rh <= list_rect.y + list_rect.h + s(2)
            {
                let kw = text.measure_width(keys, key_lpx, ctx.scale, FontRole::Mono) + s(14);
                let kh = (k_asc + k_desc) + s(6);
                let ky = cy + (rh - kh) / 2;
                mw.surf.fill_rect(list_rect.x, ky, kw, kh, pill_bg);
                mw.surf.stroke_rect(list_rect.x, ky, kw, kh, bdr_px, pill_bdr);
                let key_ty = text.optical_baseline_y(ky, kh, key_lpx, ctx.scale, FontRole::Mono);
                mw.surf.draw_text(
                    text,
                    list_rect.x + s(7),
                    key_ty,
                    list_rect.x + kw - s(4),
                    keys,
                    key_lpx,
                    ctx.scale,
                    FontRole::Mono,
                    pal.menu_fg,
                );

                let d_total_h = (dlines.len() as i32) * (f_lh + s(2)) - s(2);
                let mut dy = cy + (rh - d_total_h) / 2;
                for dl in dlines {
                    mw.surf.draw_text(
                        text,
                        desc_x,
                        dy + f_asc,
                        desc_x + desc_max_w,
                        dl,
                        feat_lpx,
                        ctx.scale,
                        FontRole::UiRegular,
                        pal.menu_fg,
                    );
                    dy += f_lh + s(2);
                }
            }
            cy += rh + row_gap;
        }

        // Scrollbar for shortcuts table when needed
        let mut sb_track = None;
        let mut sb_thumb = None;
        if max_scroll > 0 {
            let tr = Rect::new(list_rect.x + list_rect.w - sb_w, list_rect.y, sb_w, list_rect.h);
            mw.surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sb_track);
            let th = clamp_len(
                ((list_rect.h as f32 / total_h.max(1) as f32) * tr.h as f32).round() as i32,
                s(24),
                tr.h,
            );
            let avail = (tr.h - th).max(0);
            let ty = tr.y + ((*scroll_px as f32 / max_scroll as f32) * avail as f32).round() as i32;
            let thumb = Rect::new(tr.x + s(2), ty, (tr.w - s(4)).max(4), th);
            mw.surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, pal.sb_thumb);
            sb_track = Some(tr);
            sb_thumb = Some(thumb);
        }

        // Clean mask over footer band so scrolled text never bleeds
        let foot_y = h - footer_h;
        mw.surf.fill_rect(0, foot_y, w, footer_h, dlg_bg);
        mw.surf.fill_rect(pad_x, foot_y + s(4), w - pad_x * 2, bdr_px, div_col);

        let extra_lpx = 8.5 * PT_TO_PX;
        let (e_asc, _, _) = text.line_metrics(extra_lpx, ctx.scale, FontRole::UiRegular);
        mw.surf.draw_text(
            text,
            pad_x,
            foot_y + s(14) + e_asc,
            w - pad_x - s(100),
            i18n::tr("NFUA OS · Native Rust X11 / MIT-SHM · FreeType + Fontconfig"),
            extra_lpx,
            ctx.scale,
            FontRole::UiRegular,
            pal.dim,
        );

        let ok_w = s(84);
        let ok_h = s(28);
        let ok_btn = Rect::new(w - pad_x - ok_w, h - s(18) - ok_h, ok_w, ok_h);
        draw_button(
            &mut mw.surf,
            text,
            ok_btn,
            t(MsgKey::Ok),
            ctx.scale,
            &pal,
            ctx.dark,
            true,
            true,
            hover_ok,
        );
        (ok_btn, sb_track, sb_thumb, max_scroll)
    };

    let (mut ok_btn, mut sb_track, mut sb_thumb, mut max_scroll) =
        render(&mut mw, ctx.text, &mut scroll_px, hover_ok);
    mw.map_and_present(ctx.conn);

    if let Some(sp) = shot_only {
        let _ = mw.surf.save_png(sp);
        mw.destroy(ctx.conn);
        return;
    }

    let mut open = true;
    while open && !crate::stop_requested() {
        let mut dirty = false;
        while let Some(ev) = next_event(ctx.conn) {
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == ctx.parent_win && e.count == 0 => {
                    let _ = ctx
                        .parent_surf
                        .present(ctx.conn, ctx.parent_win, ctx.parent_gc, mw.depth);
                }
                Event::SelectionRequest(req) => {
                    handle_selection_request(ctx.conn, ctx.atoms, &req, ctx.own_clip);
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == ctx.atoms.wm_protocols
                        && cm.data.as_data32()[0] == ctx.atoms.wm_delete_window
                    {
                        open = false;
                    }
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    dragging_sb = None;
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (i32::from(m.event_x), i32::from(m.event_y));
                    if let Some(grab_y) = dragging_sb {
                        if let (Some(tr), Some(th)) = (sb_track, sb_thumb) {
                            let avail = (tr.h - th.h).max(1);
                            let rel = (py - tr.y - grab_y).clamp(0, avail);
                            let ns = ((rel as f32 / avail as f32) * max_scroll as f32).round() as i32;
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                    } else {
                        let nh = ok_btn.contains(px, py);
                        if nh != hover_ok {
                            hover_ok = nh;
                            dirty = true;
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win => {
                    let (px, py) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if bp.detail == 4 || bp.detail == 5 {
                        let step = s(42);
                        let ns = if bp.detail == 4 {
                            (scroll_px - step).max(0)
                        } else {
                            (scroll_px + step).min(max_scroll)
                        };
                        if ns != scroll_px {
                            scroll_px = ns;
                            dirty = true;
                        }
                    } else if bp.detail == 1 {
                        if ok_btn.contains(px, py) {
                            open = false;
                        } else if let Some(tr) = sb_track {
                            if tr.contains(px, py) {
                                if let Some(th) = sb_thumb {
                                    if th.contains(px, py) {
                                        dragging_sb = Some(py - th.y);
                                    } else {
                                        let step = tr.h / 2;
                                        scroll_px = if py < th.y {
                                            (scroll_px - step).max(0)
                                        } else {
                                            (scroll_px + step).min(max_scroll)
                                        };
                                        dirty = true;
                                    }
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = ctx.pkeys.group0_keysym(kp.detail);
                    match ks {
                        XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE => open = false,
                        XK_UP => {
                            let ns = (scroll_px - s(36)).max(0);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_DOWN => {
                            let ns = (scroll_px + s(36)).min(max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_UP => {
                            let ns = (scroll_px - s(160)).max(0);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_DOWN => {
                            let ns = (scroll_px + s(160)).min(max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_HOME => {
                            if scroll_px != 0 {
                                scroll_px = 0;
                                dirty = true;
                            }
                        }
                        XK_END if scroll_px != max_scroll => {
                            scroll_px = max_scroll;
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        if dirty && open {
            (ok_btn, sb_track, sb_thumb, max_scroll) =
                render(&mut mw, ctx.text, &mut scroll_px, hover_ok);
            mw.present(ctx.conn);
        }

        if open && ctx.test_listener.is_some() {
            let (rx, ry) = mw.root_origin(ctx.conn);
            let st_json = json!({
                "dialog": "about",
                "title": "About Notepad",
                "features_count": NOTEPAD_FEATURES.len(),
                "shortcuts_count": NOTEPAD_SHORTCUTS.len(),
                "ok_cx": rx + ok_btn.x + ok_btn.w / 2,
                "ok_cy": ry + ok_btn.y + ok_btn.h / 2,
            });
            service_dialog_test_socket(ctx.test_listener, &mw.surf, &st_json);
        }

        if open {
            wait_events(ctx.conn, ctx.test_listener, None);
        }
    }

    mw.destroy(ctx.conn);
}



enum HelpBlock {
    Heading(String),
    Bullet(Vec<String>),
    Divider,
    ShortcutRow { keys: String, desc_lines: Vec<String> },
}

pub fn show_help_dialog(
    ctx: &mut DialogCtx<'_>,
    focus_shortcuts: bool,
    shot_only: Option<&Path>,
) {
    let s = |v: i32| ((v as f32) * ctx.scale).round() as i32;
    let pal = Palette::current(ctx.dark, ctx.accent);
    let title = if focus_shortcuts {
        i18n::tr("Keyboard Shortcuts - Notepad")
    } else {
        i18n::tr("Notepad Help")
    };

    let Ok(mut mw) = ModalWin::create(ctx, title, 640, 620) else {
        return;
    };

    let mut scroll_px: i32 = 0;
    let mut initial_scroll_applied = false;
    let mut hover_ok = false;
    let mut dragging_sb: Option<i32> = None;

    let render = |mw: &mut ModalWin,
                  text: &mut TextEngine,
                  scroll_px: &mut i32,
                  initial_scroll_applied: &mut bool,
                  hover_ok: bool|
     -> (Rect, Option<Rect>, Option<Rect>, i32) {
        let w = mw.w as i32;
        let h = mw.h as i32;
        let bdr_px = s(1).max(1);

        let dlg_bg = pal.dlg_bg;
        let card_bg = pal.dlg_card_bg;
        let pill_bg = pal.dlg_pill_bg;
        let pill_bdr = pal.dlg_pill_bdr;
        let div_col = pal.dlg_div;

        mw.surf.fill_rect(0, 0, w, h, dlg_bg);

        let pad_x = s(22);
        let head_h = s(58);
        let foot_h = s(56);
        let body_rect = Rect::new(pad_x, head_h, w - pad_x * 2, (h - head_h - foot_h).max(s(120)));

        // Build structured scrollable help content
        let sb_w = s(14);
        let content_x = body_rect.x + s(14);
        let content_w = (body_rect.w - sb_w - s(28)).max(s(200));

        let head_lpx = 10.0 * PT_TO_PX;
        let body_lpx = 9.0 * PT_TO_PX;
        let key_lpx = 8.5 * PT_TO_PX;
        let (hd_asc, _, hd_lh) = text.line_metrics(head_lpx, ctx.scale, FontRole::UiBold);
        let (bd_asc, _, bd_lh) = text.line_metrics(body_lpx, ctx.scale, FontRole::UiRegular);
        let (k_asc, k_desc, _) = text.line_metrics(key_lpx, ctx.scale, FontRole::Mono);

        let mut max_key_w = s(120);
        for (keys, _) in &NOTEPAD_SHORTCUTS {
            let kw = text.measure_width(keys, key_lpx, ctx.scale, FontRole::Mono) + s(16);
            max_key_w = max_key_w.max(kw);
        }
        let desc_max_w = (content_w - max_key_w - s(14)).max(s(120));

        let mut blocks: Vec<(HelpBlock, i32)> = Vec::new();
        let mut total_h = s(12);

        if !focus_shortcuts {
            for &(sec_title, items) in &HELP_SECTIONS {
                let hh = hd_lh + s(6);
                blocks.push((HelpBlock::Heading(i18n::tr(sec_title).to_string()), hh));
                total_h += hh;
                for &item in items {
                    let lines = wrap_text_lines(
                        text,
                        i18n::tr(item),
                        body_lpx,
                        ctx.scale,
                        FontRole::UiRegular,
                        content_w - s(16),
                    );
                    let bh = (lines.len() as i32) * (bd_lh + s(2)) + s(5);
                    blocks.push((HelpBlock::Bullet(lines), bh));
                    total_h += bh;
                }
                blocks.push((HelpBlock::Divider, s(14)));
                total_h += s(14);
            }
        }

        let shortcuts_y_offset = total_h.saturating_sub(s(8));
        let sh_h = hd_lh + s(8);
        blocks.push((
            HelpBlock::Heading(i18n::tr("Keyboard Shortcuts").to_string()),
            sh_h,
        ));
        total_h += sh_h;

        let min_row_h = (k_asc + k_desc + s(10)).max(bd_lh + s(8));
        for &(keys, desc) in &NOTEPAD_SHORTCUTS {
            let dlines = wrap_text_lines(
                text,
                i18n::tr(desc),
                body_lpx,
                ctx.scale,
                FontRole::UiRegular,
                desc_max_w,
            );
            let rh = min_row_h.max((dlines.len() as i32) * (bd_lh + s(2)) + s(6)) + s(4);
            blocks.push((
                HelpBlock::ShortcutRow {
                    keys: keys.to_string(),
                    desc_lines: dlines,
                },
                rh,
            ));
            total_h += rh;
        }
        total_h += s(12);

        let max_scroll = (total_h - body_rect.h).max(0);
        if !*initial_scroll_applied {
            *initial_scroll_applied = true;
            if focus_shortcuts {
                *scroll_px = shortcuts_y_offset.min(max_scroll);
            }
        }
        *scroll_px = (*scroll_px).clamp(0, max_scroll);

        // Card background
        mw.surf
            .fill_rect(body_rect.x, body_rect.y, body_rect.w, body_rect.h, card_bg);

        let mut cy = body_rect.y + s(12) - *scroll_px;
        for (blk, bh) in &blocks {
            if cy >= body_rect.y - s(4) && cy + *bh <= body_rect.y + body_rect.h + s(4) {
                match blk {
                    HelpBlock::Heading(t) => {
                        mw.surf.draw_text(
                            text,
                            content_x,
                            cy + hd_asc,
                            content_x + content_w,
                            t,
                            head_lpx,
                            ctx.scale,
                            FontRole::UiBold,
                            pal.accent,
                        );
                    }
                    HelpBlock::Bullet(lines) => {
                        mw.surf.draw_text(
                            text,
                            content_x + s(2),
                            cy + bd_asc,
                            content_x + s(16),
                            "\u{2022}",
                            body_lpx,
                            ctx.scale,
                            FontRole::UiBold,
                            pal.accent,
                        );
                        let mut ly = cy;
                        for l in lines {
                            mw.surf.draw_text(
                                text,
                                content_x + s(16),
                                ly + bd_asc,
                                content_x + content_w,
                                l,
                                body_lpx,
                                ctx.scale,
                                FontRole::UiRegular,
                                pal.menu_fg,
                            );
                            ly += bd_lh + s(2);
                        }
                    }
                    HelpBlock::Divider => {
                        mw.surf
                            .fill_rect(content_x, cy + s(6), content_w, bdr_px, div_col);
                    }
                    HelpBlock::ShortcutRow { keys, desc_lines } => {
                        let inner_h = *bh - s(4);
                        let kw = text.measure_width(keys, key_lpx, ctx.scale, FontRole::Mono) + s(14);
                        let kh = (k_asc + k_desc) + s(6);
                        let ky = cy + (inner_h - kh) / 2;
                        mw.surf.fill_rect(content_x, ky, kw, kh, pill_bg);
                        mw.surf.stroke_rect(content_x, ky, kw, kh, bdr_px, pill_bdr);
                        let key_ty = text.optical_baseline_y(ky, kh, key_lpx, ctx.scale, FontRole::Mono);
                        mw.surf.draw_text(
                            text,
                            content_x + s(7),
                            key_ty,
                            content_x + kw - s(4),
                            keys,
                            key_lpx,
                            ctx.scale,
                            FontRole::Mono,
                            pal.menu_fg,
                        );
                        let dx = content_x + max_key_w + s(14);
                        let d_h = (desc_lines.len() as i32) * (bd_lh + s(2)) - s(2);
                        let mut dy = cy + (inner_h - d_h) / 2;
                        for dl in desc_lines {
                            mw.surf.draw_text(
                                text,
                                dx,
                                dy + bd_asc,
                                dx + desc_max_w,
                                dl,
                                body_lpx,
                                ctx.scale,
                                FontRole::UiRegular,
                                pal.menu_fg,
                            );
                            dy += bd_lh + s(2);
                        }
                    }
                }
            }
            cy += *bh;
        }

        // Scrollbar inside body_rect
        let mut sb_track = None;
        let mut sb_thumb = None;
        if max_scroll > 0 {
            let tr = Rect::new(
                body_rect.x + body_rect.w - bdr_px - sb_w,
                body_rect.y + bdr_px,
                sb_w,
                body_rect.h - bdr_px * 2,
            );
            mw.surf.fill_rect(tr.x, tr.y, tr.w, tr.h, pal.sb_track);
            let th = clamp_len(
                ((body_rect.h as f32 / total_h.max(1) as f32) * tr.h as f32).round() as i32,
                s(24),
                tr.h,
            );
            let avail = (tr.h - th).max(0);
            let ty = tr.y + ((*scroll_px as f32 / max_scroll as f32) * avail as f32).round() as i32;
            let thumb = Rect::new(tr.x + s(2), ty, (tr.w - s(4)).max(4), th);
            mw.surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, pal.sb_thumb);
            sb_track = Some(tr);
            sb_thumb = Some(thumb);
        }

        // Mask top header & bottom footer cleanly, then stroke body border
        mw.surf.fill_rect(0, 0, w, head_h, dlg_bg);
        mw.surf.fill_rect(0, h - foot_h, w, foot_h, dlg_bg);
        mw.surf
            .stroke_rect(body_rect.x, body_rect.y, body_rect.w, body_rect.h, bdr_px, div_col);

        // Top Header with sharp 90° 3×3 NFUA emblem
        mw.surf.draw_nfua_logo_3x3(pad_x, s(12), s(34));
        let title_lpx = 12.5 * PT_TO_PX;
        let (t_asc, t_desc, _) = text.line_metrics(title_lpx, ctx.scale, FontRole::UiBold);
        mw.surf.draw_text(
            text,
            pad_x + s(46),
            (head_h - (t_asc + t_desc)) / 2 + t_asc,
            w - pad_x,
            title,
            title_lpx,
            ctx.scale,
            FontRole::UiBold,
            pal.menu_fg,
        );

        let ok_w = s(84);
        let ok_h = s(28);
        let ok_btn = Rect::new(w - pad_x - ok_w, h - s(14) - ok_h, ok_w, ok_h);
        draw_button(
            &mut mw.surf,
            text,
            ok_btn,
            t(MsgKey::Ok),
            ctx.scale,
            &pal,
            ctx.dark,
            true,
            true,
            hover_ok,
        );
        (ok_btn, sb_track, sb_thumb, max_scroll)
    };

    let (mut ok_btn, mut sb_track, mut sb_thumb, mut max_scroll) = render(
        &mut mw,
        ctx.text,
        &mut scroll_px,
        &mut initial_scroll_applied,
        hover_ok,
    );
    mw.map_and_present(ctx.conn);

    if let Some(sp) = shot_only {
        let _ = mw.surf.save_png(sp);
        mw.destroy(ctx.conn);
        return;
    }

    let mut open = true;
    while open && !crate::stop_requested() {
        let mut dirty = false;
        while let Some(ev) = next_event(ctx.conn) {
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => {
                    dirty = true;
                }
                Event::Expose(e) if e.window == ctx.parent_win && e.count == 0 => {
                    let _ = ctx
                        .parent_surf
                        .present(ctx.conn, ctx.parent_win, ctx.parent_gc, mw.depth);
                }
                Event::SelectionRequest(req) => {
                    handle_selection_request(ctx.conn, ctx.atoms, &req, ctx.own_clip);
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == ctx.atoms.wm_protocols
                        && cm.data.as_data32()[0] == ctx.atoms.wm_delete_window
                    {
                        open = false;
                    }
                }
                Event::ButtonRelease(br) if br.event == mw.win && br.detail == 1 => {
                    dragging_sb = None;
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (i32::from(m.event_x), i32::from(m.event_y));
                    if let Some(grab_y) = dragging_sb {
                        if let (Some(tr), Some(th)) = (sb_track, sb_thumb) {
                            let avail = (tr.h - th.h).max(1);
                            let rel = (py - tr.y - grab_y).clamp(0, avail);
                            let ns = ((rel as f32 / avail as f32) * max_scroll as f32).round() as i32;
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                    } else {
                        let nh = ok_btn.contains(px, py);
                        if nh != hover_ok {
                            hover_ok = nh;
                            dirty = true;
                        }
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win => {
                    let (px, py) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    if bp.detail == 4 || bp.detail == 5 {
                        let step = s(48);
                        let ns = if bp.detail == 4 {
                            (scroll_px - step).max(0)
                        } else {
                            (scroll_px + step).min(max_scroll)
                        };
                        if ns != scroll_px {
                            scroll_px = ns;
                            dirty = true;
                        }
                    } else if bp.detail == 1 {
                        if ok_btn.contains(px, py) {
                            open = false;
                        } else if let Some(tr) = sb_track {
                            if tr.contains(px, py) {
                                if let Some(th) = sb_thumb {
                                    if th.contains(px, py) {
                                        dragging_sb = Some(py - th.y);
                                    } else {
                                        let step = tr.h / 2;
                                        scroll_px = if py < th.y {
                                            (scroll_px - step).max(0)
                                        } else {
                                            (scroll_px + step).min(max_scroll)
                                        };
                                        dirty = true;
                                    }
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = ctx.pkeys.group0_keysym(kp.detail);
                    match ks {
                        XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE => open = false,
                        XK_UP => {
                            let ns = (scroll_px - s(40)).max(0);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_DOWN => {
                            let ns = (scroll_px + s(40)).min(max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_UP => {
                            let ns = (scroll_px - s(180)).max(0);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_PAGE_DOWN => {
                            let ns = (scroll_px + s(180)).min(max_scroll);
                            if ns != scroll_px {
                                scroll_px = ns;
                                dirty = true;
                            }
                        }
                        XK_HOME => {
                            if scroll_px != 0 {
                                scroll_px = 0;
                                dirty = true;
                            }
                        }
                        XK_END if scroll_px != max_scroll => {
                            scroll_px = max_scroll;
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        if dirty && open {
            (ok_btn, sb_track, sb_thumb, max_scroll) = render(
                &mut mw,
                ctx.text,
                &mut scroll_px,
                &mut initial_scroll_applied,
                hover_ok,
            );
            mw.present(ctx.conn);
        }

        if open && ctx.test_listener.is_some() {
            let (rx, ry) = mw.root_origin(ctx.conn);
            let st_json = json!({
                "dialog": if focus_shortcuts { "shortcuts" } else { "help" },
                "title": title,
                "sections_count": HELP_SECTIONS.len(),
                "shortcuts_count": NOTEPAD_SHORTCUTS.len(),
                "ok_cx": rx + ok_btn.x + ok_btn.w / 2,
                "ok_cy": ry + ok_btn.y + ok_btn.h / 2,
            });
            service_dialog_test_socket(ctx.test_listener, &mw.surf, &st_json);
        }

        if open {
            wait_events(ctx.conn, ctx.test_listener, None);
        }
    }

    mw.destroy(ctx.conn);
}

// =================================================================================================
// 5. Page Setup Modal Dialog
// =================================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PsField {
    Left,
    Right,
    Top,
    Bottom,
    Header,
    Footer,
}

impl PsField {
    fn next(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Top,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Header,
            Self::Header => Self::Footer,
            Self::Footer => Self::Left,
        }
    }
}

pub fn show_page_setup_dialog(ctx: &mut DialogCtx<'_>, initial: &PageSetup) -> Option<PageSetup> {
    let s = |v: i32| ((v as f32) * ctx.scale).round() as i32;
    let pal = Palette::current(ctx.dark, ctx.accent);

    let pad = s(14);
    let paper_lbl = i18n::tr("Paper size:");
    let orient_lbl = i18n::tr("Orientation:");
    let margins_lbl = i18n::tr("Margins (millimeters):");
    let left_lbl = i18n::tr("Left:");
    let right_lbl = i18n::tr("Right:");
    let top_lbl = i18n::tr("Top:");
    let bottom_lbl = i18n::tr("Bottom:");
    let header_lbl = i18n::tr("Header:");
    let footer_lbl = i18n::tr("Footer:");
    let portrait_lbl = i18n::tr("Portrait");
    let landscape_lbl = i18n::tr("Landscape");

    let mut meas = |txt: &str| ctx.text.measure_width(txt, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
    let top_ctl_x = s(96).max(pad + meas(paper_lbl).max(meas(orient_lbl)) + s(10));
    let pw_btn = s(112).max(meas(&format!("(o) {portrait_lbl}")) + s(18));
    let lw_btn = s(118).max(meas(&format!("(o) {landscape_lbl}")) + s(18));
    let orient_end_x = top_ctl_x + pw_btn + s(8) + lw_btn;

    let col1_x = s(74).max(pad + meas(left_lbl).max(meas(top_lbl)) + s(10));
    let m_box_w = s(82);
    let col2_lbl_x = s(178).max(col1_x + m_box_w + s(16));
    let col2_x = s(244).max(col2_lbl_x + meas(right_lbl).max(meas(bottom_lbl)) + s(10));
    let m_end_x = col2_x + m_box_w;

    let hf_x = s(74).max(pad + meas(header_lbl).max(meas(footer_lbl)) + s(10));
    let hf_end_x = hf_x + s(266).min(s(266));

    let prev_x = s(368).max(orient_end_x.max(m_end_x).max(hf_end_x) + s(14));
    let extra_w_log = (((prev_x - s(368)).max(0) as f32) / ctx.scale).ceil() as i32;
    let log_w = 540 + extra_w_log;
    let log_h = 370;
    let Ok(mut mw) = ModalWin::create(ctx, i18n::tr("Page Setup"), log_w, log_h) else {
        return None;
    };

    let mut paper_idx = PAPER_NAMES
        .iter()
        .position(|&p| p == initial.paper)
        .unwrap_or(0);
    let mut landscape = initial.landscape;
    let mut left_s = format!("{:.1}", initial.left_mm);
    let mut right_s = format!("{:.1}", initial.right_mm);
    let mut top_s = format!("{:.1}", initial.top_mm);
    let mut bottom_s = format!("{:.1}", initial.bottom_mm);
    let mut header_s = initial.header.clone();
    let mut footer_s = initial.footer.clone();
    let mut active = PsField::Header;
    let mut hovered_btn: Option<usize> = None;

    let build_page = |paper_idx: usize,
                      landscape: bool,
                      left_s: &str,
                      right_s: &str,
                      top_s: &str,
                      bottom_s: &str,
                      header_s: &str,
                      footer_s: &str|
     -> PageSetup {
        PageSetup {
            paper: PAPER_NAMES[paper_idx].to_string(),
            landscape,
            left_mm: left_s.trim().parse::<f32>().unwrap_or(20.0).clamp(0.0, 100.0),
            right_mm: right_s.trim().parse::<f32>().unwrap_or(20.0).clamp(0.0, 100.0),
            top_mm: top_s.trim().parse::<f32>().unwrap_or(25.0).clamp(0.0, 100.0),
            bottom_mm: bottom_s.trim().parse::<f32>().unwrap_or(25.0).clamp(0.0, 100.0),
            header: header_s.to_string(),
            footer: footer_s.to_string(),
        }
    };

    struct PsLayout {
        paper_btn: Rect,
        portrait_btn: Rect,
        landscape_btn: Rect,
        fields: [(PsField, Rect); 6],
        ok_btn: Rect,
        cancel_btn: Rect,
    }

    let render = |mw: &mut ModalWin,
                  text: &mut TextEngine,
                  paper_idx: usize,
                  landscape: bool,
                  left_s: &str,
                  right_s: &str,
                  top_s: &str,
                  bottom_s: &str,
                  header_s: &str,
                  footer_s: &str,
                  active: PsField,
                  hovered_btn: Option<usize>|
     -> PsLayout {
        let w = mw.w as i32;
        let h = mw.h as i32;
        let bdr = s(1).max(1);
        let bg = pal.dlg_bg;
        let band_h = s(46);
        mw.surf.fill_rect(0, 0, w, h, bg);
        mw.surf.fill_rect(0, h - band_h, w, bdr, pal.menu_border);

        let (asc, _, lh) = text.line_metrics(UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
        let small_pt = 8.2 * PT_TO_PX;
        let (s_asc, _, _) = text.line_metrics(small_pt, ctx.scale, FontRole::UiRegular);

        let left_w = prev_x - s(20);
        let row_h = s(24);

        // Paper row
        mw.surf.draw_text(
            text,
            pad,
            s(16) + (row_h - lh) / 2 + asc,
            top_ctl_x - s(4),
            paper_lbl,
            UI_LOGICAL_PX,
            ctx.scale,
            FontRole::UiRegular,
            pal.menu_fg,
        );
        let paper_btn = Rect::new(top_ctl_x, s(16), s(130), row_h);
        draw_button(
            &mut mw.surf,
            text,
            paper_btn,
            &format!("{}  v", PAPER_NAMES[paper_idx]),
            ctx.scale,
            &pal,
            ctx.dark,
            false,
            false,
            hovered_btn == Some(10),
        );

        // Orientation
        mw.surf.draw_text(
            text,
            pad,
            s(52) + (row_h - lh) / 2 + asc,
            top_ctl_x - s(4),
            orient_lbl,
            UI_LOGICAL_PX,
            ctx.scale,
            FontRole::UiRegular,
            pal.menu_fg,
        );
        let portrait_btn = Rect::new(top_ctl_x, s(52), pw_btn, row_h);
        let landscape_btn = Rect::new(top_ctl_x + pw_btn + s(8), s(52), lw_btn, row_h);
        let portrait_btn_lbl = if !landscape {
            format!("(o) {portrait_lbl}")
        } else {
            format!("( ) {portrait_lbl}")
        };
        let landscape_btn_lbl = if landscape {
            format!("(o) {landscape_lbl}")
        } else {
            format!("( ) {landscape_lbl}")
        };
        draw_button(
            &mut mw.surf,
            text,
            portrait_btn,
            &portrait_btn_lbl,
            ctx.scale,
            &pal,
            ctx.dark,
            !landscape,
            false,
            hovered_btn == Some(11),
        );
        draw_button(
            &mut mw.surf,
            text,
            landscape_btn,
            &landscape_btn_lbl,
            ctx.scale,
            &pal,
            ctx.dark,
            landscape,
            false,
            hovered_btn == Some(12),
        );

        // Margins (mm)
        mw.surf.draw_text(
            text,
            pad,
            s(90) + asc,
            left_w,
            margins_lbl,
            UI_LOGICAL_PX,
            ctx.scale,
            FontRole::UiBold,
            pal.menu_fg,
        );

        let draw_input_box = |surf: &mut ShmSurface,
                              text: &mut TextEngine,
                              r: Rect,
                              val: &str,
                              focused: bool| {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.inp_bg);
            let bc = if focused { pal.accent } else { pal.inp_bdr };
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr, bc);
            let ty = r.y + (r.h - lh) / 2 + asc;
            surf.draw_text(
                text,
                r.x + s(6),
                ty,
                r.x + r.w - s(6),
                val,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                pal.menu_fg,
            );
            if focused {
                let tw = text.measure_width(val, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
                let cx = (r.x + s(6) + tw).min(r.x + r.w - s(4));
                surf.fill_rect(cx, r.y + s(3), bdr, r.h - s(6), pal.caret);
            }
        };

        let m_y1 = s(114);
        let m_y2 = s(146);
        let left_r = Rect::new(col1_x, m_y1, m_box_w, row_h);
        let right_r = Rect::new(col2_x, m_y1, m_box_w, row_h);
        let top_r = Rect::new(col1_x, m_y2, m_box_w, row_h);
        let bottom_r = Rect::new(col2_x, m_y2, m_box_w, row_h);

        for (lx, ly, lbl, r, val, fld) in [
            (pad, m_y1, left_lbl, left_r, left_s, PsField::Left),
            (col2_lbl_x, m_y1, right_lbl, right_r, right_s, PsField::Right),
            (pad, m_y2, top_lbl, top_r, top_s, PsField::Top),
            (col2_lbl_x, m_y2, bottom_lbl, bottom_r, bottom_s, PsField::Bottom),
        ] {
            mw.surf.draw_text(
                text,
                lx,
                ly + (row_h - lh) / 2 + asc,
                r.x - s(4),
                lbl,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                pal.menu_fg,
            );
            draw_input_box(&mut mw.surf, text, r, val, active == fld);
        }

        // Header / Footer
        let h_y = s(188);
        let f_y = s(222);
        let hf_w = (prev_x - s(14) - hf_x).max(s(140));
        let hdr_r = Rect::new(hf_x, h_y, hf_w, row_h);
        let ftr_r = Rect::new(hf_x, f_y, hf_w, row_h);
        for (ly, lbl, r, val, fld) in [
            (h_y, header_lbl, hdr_r, header_s, PsField::Header),
            (f_y, footer_lbl, ftr_r, footer_s, PsField::Footer),
        ] {
            mw.surf.draw_text(
                text,
                pad,
                ly + (row_h - lh) / 2 + asc,
                r.x - s(4),
                lbl,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                pal.menu_fg,
            );
            draw_input_box(&mut mw.surf, text, r, val, active == fld);
        }

        mw.surf.draw_text(
            text,
            pad,
            s(258) + s_asc,
            w - pad,
            i18n::tr("Codes: &f file name, &p page, &d date, &t time, &l &c &r align, && literal &"),
            small_pt,
            ctx.scale,
            FontRole::UiRegular,
            pal.dim,
        );

        // Live Page Preview box on right
        let prev_box = Rect::new(prev_x, s(16), s(156), s(212));
        mw.surf.stroke_rect(prev_box.x, prev_box.y, prev_box.w, prev_box.h, bdr, pal.menu_border);
        let cur_p = build_page(paper_idx, landscape, left_s, right_s, top_s, bottom_s, header_s, footer_s);
        let (pw_mm, ph_mm) = cur_p.size_mm();
        let sc = ((prev_box.w - s(24)) as f32 / pw_mm).min((prev_box.h - s(24)) as f32 / ph_mm);
        let pw = (pw_mm * sc).round() as i32;
        let ph = (ph_mm * sc).round() as i32;
        let px0 = prev_box.x + (prev_box.w - pw) / 2;
        let py0 = prev_box.y + (prev_box.h - ph) / 2;
        mw.surf.fill_rect(px0 + s(3), py0 + s(3), pw, ph, (110, 110, 110));
        mw.surf.fill_rect(px0, py0, pw, ph, (255, 255, 255));
        mw.surf.stroke_rect(px0, py0, pw, ph, bdr, (40, 40, 40));
        let ml = (cur_p.left_mm * sc).round() as i32;
        let mr = (cur_p.right_mm * sc).round() as i32;
        let mt = (cur_p.top_mm * sc).round() as i32;
        let mb = (cur_p.bottom_mm * sc).round() as i32;
        let line_x0 = (px0 + ml).min(px0 + pw - s(2));
        let line_x1 = (px0 + pw - mr).max(line_x0 + s(2));
        let mut ly = py0 + mt;
        while ly < py0 + ph - mb {
            mw.surf.fill_rect(line_x0, ly, (line_x1 - line_x0).max(1), bdr, (185, 185, 185));
            ly += s(5).max(3);
        }

        let bh = s(26);
        let by = h - band_h + (band_h - bh) / 2;
        let ok_w = s(82).max(
            text.measure_width(t(MsgKey::Ok), UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular) + s(20),
        );
        let cancel_w = s(82).max(
            text.measure_width(t(MsgKey::Cancel), UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular)
                + s(20),
        );
        let cancel_btn = Rect::new(w - s(16) - cancel_w, by, cancel_w, bh);
        let ok_btn = Rect::new(cancel_btn.x - s(8) - ok_w, by, ok_w, bh);
        draw_button(&mut mw.surf, text, ok_btn, t(MsgKey::Ok), ctx.scale, &pal, ctx.dark, true, false, hovered_btn == Some(0));
        draw_button(&mut mw.surf, text, cancel_btn, t(MsgKey::Cancel), ctx.scale, &pal, ctx.dark, false, false, hovered_btn == Some(1));

        PsLayout {
            paper_btn,
            portrait_btn,
            landscape_btn,
            fields: [
                (PsField::Left, left_r),
                (PsField::Right, right_r),
                (PsField::Top, top_r),
                (PsField::Bottom, bottom_r),
                (PsField::Header, hdr_r),
                (PsField::Footer, ftr_r),
            ],
            ok_btn,
            cancel_btn,
        }
    };

    let mut lay = render(
        &mut mw,
        ctx.text,
        paper_idx,
        landscape,
        &left_s,
        &right_s,
        &top_s,
        &bottom_s,
        &header_s,
        &footer_s,
        active,
        hovered_btn,
    );
    mw.map_and_present(ctx.conn);

    let mut result: Option<PageSetup> = None;
    let mut open = true;
    while open && !crate::stop_requested() {
        let mut dirty = false;
        while let Some(ev) = next_event(ctx.conn) {
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => dirty = true,
                Event::Expose(e) if e.window == ctx.parent_win && e.count == 0 => {
                    let _ = ctx.parent_surf.present(ctx.conn, ctx.parent_win, ctx.parent_gc, mw.depth);
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == ctx.atoms.wm_protocols && cm.data.as_data32()[0] == ctx.atoms.wm_delete_window {
                        open = false;
                    }
                }
                Event::SelectionRequest(req) => {
                    handle_selection_request(ctx.conn, ctx.atoms, &req, ctx.own_clip);
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (m.event_x as i32, m.event_y as i32);
                    let nh = if lay.ok_btn.contains(px, py) {
                        Some(0)
                    } else if lay.cancel_btn.contains(px, py) {
                        Some(1)
                    } else if lay.paper_btn.contains(px, py) {
                        Some(10)
                    } else if lay.portrait_btn.contains(px, py) {
                        Some(11)
                    } else if lay.landscape_btn.contains(px, py) {
                        Some(12)
                    } else {
                        None
                    };
                    if nh != hovered_btn {
                        hovered_btn = nh;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    if lay.ok_btn.contains(px, py) {
                        result = Some(build_page(paper_idx, landscape, &left_s, &right_s, &top_s, &bottom_s, &header_s, &footer_s));
                        open = false;
                    } else if lay.cancel_btn.contains(px, py) {
                        open = false;
                    } else if lay.paper_btn.contains(px, py) {
                        paper_idx = (paper_idx + 1) % PAPER_NAMES.len();
                        dirty = true;
                    } else if lay.portrait_btn.contains(px, py) {
                        landscape = false;
                        dirty = true;
                    } else if lay.landscape_btn.contains(px, py) {
                        landscape = true;
                        dirty = true;
                    } else {
                        for (fld, r) in lay.fields {
                            if r.contains(px, py) {
                                active = fld;
                                dirty = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = ctx.pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        open = false;
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        result = Some(build_page(paper_idx, landscape, &left_s, &right_s, &top_s, &bottom_s, &header_s, &footer_s));
                        open = false;
                    } else if ks == XK_TAB {
                        active = active.next();
                        dirty = true;
                    } else {
                        let buf = match active {
                            PsField::Left => &mut left_s,
                            PsField::Right => &mut right_s,
                            PsField::Top => &mut top_s,
                            PsField::Bottom => &mut bottom_s,
                            PsField::Header => &mut header_s,
                            PsField::Footer => &mut footer_s,
                        };
                        let numeric = matches!(active, PsField::Left | PsField::Right | PsField::Top | PsField::Bottom);
                        if ks == XK_BACKSPACE {
                            buf.pop();
                            dirty = true;
                        } else if let Some(ch) = decode_keypress_char(ctx.conn, kp.detail, kp.state) {
                            let ok = if numeric {
                                ch.is_ascii_digit() || (ch == '.' && !buf.contains('.'))
                            } else {
                                !ch.is_control()
                            };
                            if ok && buf.len() < 80 {
                                buf.push(ch);
                                dirty = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if dirty && open {
            lay = render(
                &mut mw,
                ctx.text,
                paper_idx,
                landscape,
                &left_s,
                &right_s,
                &top_s,
                &bottom_s,
                &header_s,
                &footer_s,
                active,
                hovered_btn,
            );
            mw.present(ctx.conn);
        }
        if open {
            wait_events(ctx.conn, ctx.test_listener, None);
        }
    }
    mw.destroy(ctx.conn);
    result
}

// =================================================================================================
// 6. Paginated PDF Generator & Print Dialog (CUPS lp/lpr + Print to PDF)
// =================================================================================================

fn pdf_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let b = if (ch as u32) < 0x20 {
            ' '
        } else if (ch as u32) <= 0x7E {
            ch
        } else {
            // Clean ASCII-safe fallback for built-in PDF Type1 Courier
            match ch {
                '\u{2013}' | '\u{2014}' => '-',
                '\u{2018}' | '\u{2019}' => '\'',
                '\u{201C}' | '\u{201D}' => '"',
                _ => '?',
            }
        };
        match b {
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out
}

/// Generate a valid paginated PDF 1.4 document honoring `PageSetup` paper size,
/// orientation, margins, headers/footers, and wrapped monospace body lines.
/// Returns `(pdf_bytes, page_count)`.
pub fn generate_document_pdf(doc: &Document, page: &PageSetup, font_pt: f32) -> (Vec<u8>, usize) {
    const MM_TO_PT: f32 = 72.0 / 25.4;
    let (pw_mm, ph_mm) = page.size_mm();
    let pw = pw_mm * MM_TO_PT;
    let ph = ph_mm * MM_TO_PT;
    let ml = (page.left_mm * MM_TO_PT).min(pw * 0.4);
    let mr = (page.right_mm * MM_TO_PT).min(pw * 0.4);
    let mt = (page.top_mm * MM_TO_PT).min(ph * 0.4);
    let mb = (page.bottom_mm * MM_TO_PT).min(ph * 0.4);
    let body_w = (pw - ml - mr).max(72.0);
    let pt = font_pt.clamp(6.0, 36.0);
    let line_h = pt * 1.25;
    let char_w = pt * 0.6;
    let max_cols = ((body_w / char_w).floor() as usize).max(16);

    let has_hdr = !page.header.is_empty();
    let has_ftr = !page.footer.is_empty();
    let head_h = if has_hdr { line_h * 1.8 } else { 0.0 };
    let foot_h = if has_ftr { line_h * 1.8 } else { 0.0 };
    let body_h = (ph - mt - mb - head_h - foot_h).max(line_h);
    let lines_per_page = ((body_h / line_h).floor() as usize).max(1);

    // Wrap logical lines into printable physical lines
    let mut wrapped: Vec<String> = Vec::new();
    for line in &doc.lines {
        let expanded = line.replace('\t', "        ");
        let chars: Vec<char> = expanded.chars().collect();
        if chars.is_empty() {
            wrapped.push(String::new());
        } else {
            for chunk in chars.chunks(max_cols) {
                wrapped.push(chunk.iter().collect());
            }
        }
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }

    let pages: Vec<&[String]> = wrapped.chunks(lines_per_page).collect();
    let page_count = pages.len().max(1);
    let doc_name = doc.title_name();

    // PDF object assembly:
    // 1: Catalog, 2: Pages, 3: Font (Courier), then per page: (4 + 2*i) Page, (5 + 2*i) Contents
    let mut objects: Vec<Vec<u8>> = Vec::new();
    let mut page_refs = String::new();
    for i in 0..page_count {
        if i > 0 {
            page_refs.push(' ');
        }
        page_refs.push_str(&format!("{} 0 R", 4 + i * 2));
    }
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    objects.push(format!("<< /Type /Pages /Kids [ {page_refs} ] /Count {page_count} >>").into_bytes());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_vec());

    for (idx, chunk) in pages.iter().enumerate() {
        let page_no = idx + 1;
        let content_id = 5 + idx * 2;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.2} {:.2}] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                pw, ph, content_id
            )
            .into_bytes(),
        );

        let mut stream = String::new();
        stream.push_str("BT\n");
        let draw_line_at = |stream: &mut String, x: f32, y: f32, fpt: f32, txt: &str| {
            if !txt.is_empty() {
                stream.push_str(&format!(
                    "/F1 {:.2} Tf 1 0 0 1 {:.2} {:.2} Tm ({}) Tj\n",
                    fpt,
                    x,
                    y,
                    pdf_escape(txt)
                ));
            }
        };

        if has_hdr {
            let (l, c, r) = expand_header_footer(&page.header, &doc_name, page_no);
            let hy = ph - mt - pt;
            let hpt = (pt * 0.9).max(7.0);
            draw_line_at(&mut stream, ml, hy, hpt, &l);
            let cw = c.chars().count() as f32 * hpt * 0.6;
            draw_line_at(&mut stream, ml + (body_w - cw).max(0.0) / 2.0, hy, hpt, &c);
            let rw = r.chars().count() as f32 * hpt * 0.6;
            draw_line_at(&mut stream, (pw - mr - rw).max(ml), hy, hpt, &r);
        }

        let mut y = ph - mt - head_h - pt;
        for line in *chunk {
            draw_line_at(&mut stream, ml, y, pt, line);
            y -= line_h;
        }

        if has_ftr {
            let (l, c, r) = expand_header_footer(&page.footer, &doc_name, page_no);
            let fy = mb;
            let fpt = (pt * 0.9).max(7.0);
            draw_line_at(&mut stream, ml, fy, fpt, &l);
            let cw = c.chars().count() as f32 * fpt * 0.6;
            draw_line_at(&mut stream, ml + (body_w - cw).max(0.0) / 2.0, fy, fpt, &c);
            let rw = r.chars().count() as f32 * fpt * 0.6;
            draw_line_at(&mut stream, (pw - mr - rw).max(ml), fy, fpt, &r);
        }

        stream.push_str("ET\n");
        let sbytes = stream.into_bytes();
        let mut obj = format!("<< /Length {} >>\nstream\n", sbytes.len()).into_bytes();
        obj.extend_from_slice(&sbytes);
        obj.extend_from_slice(b"endstream");
        objects.push(obj);
    }

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets: Vec<usize> = Vec::with_capacity(objects.len());
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(obj);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for off in &offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    (pdf, page_count)
}

pub fn discover_printers() -> Vec<String> {
    let mut out = vec!["Print to PDF file".to_string()];
    if let Ok(res) = std::process::Command::new("lpstat").arg("-a").output() {
        if res.status.success() {
            for line in String::from_utf8_lossy(&res.stdout).lines() {
                if let Some(name) = line.split_whitespace().next() {
                    if !name.is_empty() {
                        out.push(name.to_string());
                    }
                }
            }
        }
    }
    out
}

fn is_pdf_extension(p: &Path) -> bool {
    p.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

pub fn default_print_pdf_path(doc_path: Option<&Path>) -> PathBuf {
    if let Some(p) = doc_path {
        if is_pdf_extension(p) {
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Untitled");
            let name = format!("{stem}-print.pdf");
            return match p.parent() {
                Some(par) if !par.as_os_str().is_empty() => par.join(name),
                _ => PathBuf::from(name),
            };
        }
        return p.with_extension("pdf");
    }
    nfua_common_rs::paths::home_dir().join("Untitled.pdf")
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
        use std::os::unix::fs::MetadataExt;
        if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
            return true;
        }
    }
    let canon_with_name = |p: &Path| -> Option<(PathBuf, std::ffi::OsString)> {
        let fname = p.file_name()?.to_os_string();
        let par = match p.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        Some((std::fs::canonicalize(par).ok()?, fname))
    };
    matches!((canon_with_name(a), canon_with_name(b)), (Some(ca), Some(cb)) if ca == cb)
}

pub fn write_exported_pdf(
    target: &Path,
    opened_doc: Option<&Path>,
    pdf_bytes: &[u8],
) -> Result<(), String> {
    if target.as_os_str().is_empty() {
        return Err("Empty PDF path".to_string());
    }
    if let Ok(meta) = std::fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            return Err("Refusing to write through a symlink".to_string());
        }
        if meta.file_type().is_dir() {
            return Err("Target path is a directory".to_string());
        }
    }
    if let Some(doc_p) = opened_doc {
        if paths_refer_to_same_file(target, doc_p) {
            return Err(
                "Refusing to overwrite the currently open file; choose a different PDF path"
                    .to_string(),
            );
        }
    }
    crate::doc::atomic_write(target, pdf_bytes)
}

pub fn show_print_dialog(
    ctx: &mut DialogCtx<'_>,
    doc: &Document,
    page: &PageSetup,
    font_pt: f32,
) -> Option<String> {
    let s = |v: i32| ((v as f32) * ctx.scale).round() as i32;
    let pal = Palette::current(ctx.dark, ctx.accent);

    let printers = discover_printers();
    let mut printer_idx: usize = if printers.len() > 1 { 1 } else { 0 };
    let mut copies_s = "1".to_string();
    let mut pdf_path_s = default_print_pdf_path(doc.path.as_deref())
        .to_string_lossy()
        .into_owned();
    let mut active_field = 0u8; // 0 = pdf_path, 1 = copies
    let mut hovered_btn: Option<usize> = None;

    let log_w = 480;
    let log_h = 250;
    let Ok(mut mw) = ModalWin::create(ctx, i18n::tr("Print"), log_w, log_h) else {
        return None;
    };

    let render = |mw: &mut ModalWin,
                  text: &mut TextEngine,
                  printer_idx: usize,
                  copies_s: &str,
                  pdf_path_s: &str,
                  active_field: u8,
                  hovered_btn: Option<usize>|
     -> (Rect, Rect, Rect, Rect, Rect) {
        let w = mw.w as i32;
        let h = mw.h as i32;
        let bdr = s(1).max(1);
        let bg = pal.dlg_bg;
        let band_h = s(46);
        mw.surf.fill_rect(0, 0, w, h, bg);
        mw.surf.fill_rect(0, h - band_h, w, bdr, pal.menu_border);

        let (asc, _, lh) = text.line_metrics(UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular);
        let pad = s(16);
        let row_h = s(26);

        let pr_lbl = i18n::tr("Printer:");
        let field_lbl = if printer_idx == 0 {
            i18n::tr("PDF File:")
        } else {
            i18n::tr("Copies:")
        };
        let ctl_x = s(108).max(
            pad + text
                .measure_width(pr_lbl, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular)
                .max(text.measure_width(field_lbl, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular))
                + s(10),
        );

        mw.surf.draw_text(
            text,
            pad,
            s(20) + (row_h - lh) / 2 + asc,
            ctl_x - s(4),
            pr_lbl,
            UI_LOGICAL_PX,
            ctx.scale,
            FontRole::UiRegular,
            pal.menu_fg,
        );
        let pr_btn = Rect::new(ctl_x, s(20), (w - ctl_x - pad).max(s(120)), row_h);
        let pr_disp = if printer_idx == 0 {
            i18n::tr("Print to PDF file")
        } else {
            &printers[printer_idx]
        };
        draw_button(
            &mut mw.surf,
            text,
            pr_btn,
            &format!("{pr_disp}  v"),
            ctx.scale,
            &pal,
            ctx.dark,
            false,
            false,
            hovered_btn == Some(10),
        );

        let is_pdf = printer_idx == 0;
        let pdf_r = Rect::new(ctl_x, s(62), (w - ctl_x - pad).max(s(120)), row_h);
        mw.surf.draw_text(
            text,
            pad,
            s(62) + (row_h - lh) / 2 + asc,
            ctl_x - s(4),
            field_lbl,
            UI_LOGICAL_PX,
            ctx.scale,
            FontRole::UiRegular,
            pal.menu_fg,
        );

        let draw_box = |surf: &mut ShmSurface, text: &mut TextEngine, r: Rect, val: &str, foc: bool| {
            surf.fill_rect(r.x, r.y, r.w, r.h, pal.inp_bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, bdr, if foc { pal.accent } else { pal.inp_bdr });
            surf.draw_text(
                text,
                r.x + s(6),
                r.y + (r.h - lh) / 2 + asc,
                r.x + r.w - s(6),
                val,
                UI_LOGICAL_PX,
                ctx.scale,
                FontRole::UiRegular,
                pal.menu_fg,
            );
        };

        let copies_r = if is_pdf {
            draw_box(&mut mw.surf, text, pdf_r, pdf_path_s, active_field == 0);
            Rect::new(0, 0, 0, 0)
        } else {
            let cr = Rect::new(ctl_x, s(62), s(88), row_h);
            draw_box(&mut mw.surf, text, cr, copies_s, active_field == 1);
            cr
        };

        let orient = i18n::tr(if page.landscape { "Landscape" } else { "Portrait" });
        let summary = format!(
            "Layout: {} {}, margins {:.0}/{:.0}/{:.0}/{:.0} mm",
            page.paper, orient, page.left_mm, page.right_mm, page.top_mm, page.bottom_mm
        );
        mw.surf.draw_text(
            text,
            pad,
            s(112) + asc,
            w - pad,
            &summary,
            UI_LOGICAL_PX,
            ctx.scale,
            FontRole::UiRegular,
            pal.dim,
        );

        let bh = s(26);
        let by = h - band_h + (band_h - bh) / 2;
        let ok_lbl = if is_pdf {
            i18n::tr("Export PDF")
        } else {
            i18n::tr("Print")
        };
        let cancel_w = s(82).max(
            text.measure_width(t(MsgKey::Cancel), UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular)
                + s(20),
        );
        let ok_w = s(88).max(
            text.measure_width(ok_lbl, UI_LOGICAL_PX, ctx.scale, FontRole::UiRegular) + s(20),
        );
        let cancel_btn = Rect::new(w - s(16) - cancel_w, by, cancel_w, bh);
        let ok_btn = Rect::new(cancel_btn.x - s(8) - ok_w, by, ok_w, bh);
        draw_button(&mut mw.surf, text, ok_btn, ok_lbl, ctx.scale, &pal, ctx.dark, true, false, hovered_btn == Some(0));
        draw_button(&mut mw.surf, text, cancel_btn, t(MsgKey::Cancel), ctx.scale, &pal, ctx.dark, false, false, hovered_btn == Some(1));
        (pr_btn, pdf_r, copies_r, ok_btn, cancel_btn)
    };

    let (mut pr_btn, mut pdf_r, mut copies_r, mut ok_btn, mut cancel_btn) =
        render(&mut mw, ctx.text, printer_idx, &copies_s, &pdf_path_s, active_field, hovered_btn);
    mw.map_and_present(ctx.conn);

    let mut do_print = false;
    let mut open = true;
    while open && !crate::stop_requested() {
        let mut dirty = false;
        while let Some(ev) = next_event(ctx.conn) {
            match ev {
                Event::Expose(e) if e.window == mw.win && e.count == 0 => dirty = true,
                Event::Expose(e) if e.window == ctx.parent_win && e.count == 0 => {
                    let _ = ctx.parent_surf.present(ctx.conn, ctx.parent_win, ctx.parent_gc, mw.depth);
                }
                Event::ClientMessage(cm) if cm.window == mw.win => {
                    if cm.type_ == ctx.atoms.wm_protocols && cm.data.as_data32()[0] == ctx.atoms.wm_delete_window {
                        open = false;
                    }
                }
                Event::MotionNotify(m) if m.event == mw.win => {
                    let (px, py) = (m.event_x as i32, m.event_y as i32);
                    let nh = if ok_btn.contains(px, py) {
                        Some(0)
                    } else if cancel_btn.contains(px, py) {
                        Some(1)
                    } else if pr_btn.contains(px, py) {
                        Some(10)
                    } else {
                        None
                    };
                    if nh != hovered_btn {
                        hovered_btn = nh;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == mw.win && bp.detail == 1 => {
                    let (px, py) = (bp.event_x as i32, bp.event_y as i32);
                    if ok_btn.contains(px, py) {
                        do_print = true;
                        open = false;
                    } else if cancel_btn.contains(px, py) {
                        open = false;
                    } else if pr_btn.contains(px, py) {
                        printer_idx = (printer_idx + 1) % printers.len();
                        active_field = if printer_idx == 0 { 0 } else { 1 };
                        dirty = true;
                    } else if printer_idx == 0 && pdf_r.contains(px, py) {
                        active_field = 0;
                        dirty = true;
                    } else if printer_idx > 0 && copies_r.contains(px, py) {
                        active_field = 1;
                        dirty = true;
                    }
                }
                Event::KeyPress(kp) if kp.event == mw.win => {
                    let ks = ctx.pkeys.group0_keysym(kp.detail);
                    if ks == XK_ESCAPE {
                        open = false;
                    } else if ks == XK_RETURN || ks == XK_KP_ENTER {
                        do_print = true;
                        open = false;
                    } else if ks == XK_BACKSPACE {
                        if printer_idx == 0 {
                            pdf_path_s.pop();
                        } else {
                            copies_s.pop();
                        }
                        dirty = true;
                    } else if let Some(ch) = decode_keypress_char(ctx.conn, kp.detail, kp.state) {
                        if printer_idx == 0 && !ch.is_control() && pdf_path_s.len() < 260 {
                            pdf_path_s.push(ch);
                            dirty = true;
                        } else if printer_idx > 0 && ch.is_ascii_digit() && copies_s.len() < 3 {
                            copies_s.push(ch);
                            dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }
        if dirty && open {
            (pr_btn, pdf_r, copies_r, ok_btn, cancel_btn) =
                render(&mut mw, ctx.text, printer_idx, &copies_s, &pdf_path_s, active_field, hovered_btn);
            mw.present(ctx.conn);
        }
        if open {
            wait_events(ctx.conn, ctx.test_listener, None);
        }
    }
    mw.destroy(ctx.conn);

    if !do_print {
        return None;
    }

    let (pdf_bytes, pages) = generate_document_pdf(doc, page, font_pt);
    if printer_idx == 0 {
        let target = Path::new(pdf_path_s.trim());
        match write_exported_pdf(target, doc.path.as_deref(), &pdf_bytes) {
            Ok(()) => Some(format!("Exported PDF ({pages} pages)")),
            Err(e) => Some(format!("PDF export failed: {e}")),
        }
    } else {
        let printer = &printers[printer_idx];
        let copies = copies_s.trim().parse::<u32>().unwrap_or(1).clamp(1, 99);
        let spool_dir = nfua_common_rs::paths::safe_tmp_dir("notepad-print");
        let (tmp, mut tmp_file) =
            match crate::doc::create_unique_temp(&spool_dir, "print", "pdf") {
                Ok(pair) => pair,
                Err(e) => return Some(format!("Print error: {e}")),
            };
        let _tmp_guard = crate::doc::TempGuard(Some(tmp.clone()));
        if let Err(e) = std::io::Write::write_all(&mut tmp_file, &pdf_bytes)
            .and_then(|()| tmp_file.sync_all())
        {
            return Some(format!("Print error: {e}"));
        }
        drop(tmp_file);
        let lp_res = std::process::Command::new("lp")
            .arg("-d")
            .arg(printer)
            .arg("-n")
            .arg(copies.to_string())
            .arg("-t")
            .arg(doc.title_name())
            .arg(&tmp)
            .status();
        let ok = match lp_res {
            Ok(st) if st.success() => true,
            _ => std::process::Command::new("lpr")
                .arg("-P")
                .arg(printer)
                .arg(format!("-#{copies}"))
                .arg(&tmp)
                .status()
                .map(|st| st.success())
                .unwrap_or(false),
        };
        drop(_tmp_guard);
        if ok {
            Some(format!("Sent {pages} page(s) to {printer}"))
        } else {
            Some(format!("Print failed for {printer}"))
        }
    }
}
