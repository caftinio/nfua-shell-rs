//! 1:1 Bottom-Right Network / Wi-Fi Tray Flyout Panel (`nfua-taskbar/net.py` + `style.css` parity).
//!
//! Renders Ethernet, Wi-Fi (with crisp signal-strength bars + lock icons + expandable Connect /
//! Disconnect / Connect automatically / Forget + inline Wi-Fi password input + last-connection
//! disconnect warning), VPN/WireGuard cards, `Network & Internet settings` link, and Wi-Fi /
//! Airplane mode quick tiles onto an offscreen MIT-SHM surface at any HiDPI scale (100–200%).

use nfua_common_rs::glass::{self, PopupGlassCache};
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{self, mix_rgb, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use nfua_common_rs::xcursor::CursorKind;
use serde_json::{json, Value};

use crate::icons::{draw_checkbox, draw_eye_icon, draw_net_icon, NetIcon};
use crate::nm_dbus::NetAction;
use crate::pingcard::{PingCardData, Tier, BTN_AGAIN, BTN_FIRST, BTN_RUNNING};
use crate::state::{flyout_bars, NetState, SecretString, LAST_ONE_WARNING};

pub const FLYOUT_LOGICAL_W: i32 = 360;
const PING_MARGIN: i32 = 8;
const PING_PAD: i32 = 10;
const PING_HEAD_H: i32 = 26;
const PING_BADGE_H: i32 = 18;
const PING_ROW_H: i32 = 24;
const PING_ROW_GAP: i32 = 4;
const XK_BACKSPACE: u32 = 0xff08;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl PhysRect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub fn to_json(self, ox: i32, oy: i32) -> Value {
        json!({
            "x": ox + self.x,
            "y": oy + self.y,
            "w": self.w,
            "h": self.h,
            "local_x": self.x,
            "local_y": self.y,
        })
    }
}

#[derive(Debug, Clone)]
pub enum ConfirmAction {
    DisconnectDevice(String),
    WifiForget(String),
    WifiOff,
    AirplaneOn,
}

#[derive(Debug, Clone)]
pub enum HitTarget {
    Row(String),
    RowConnect(String),
    RowDisconnect(String),
    RowForget(String),
    RowAutoconnect(String),
    ConfirmYes,
    ConfirmNo,
    PasswordEntry,
    PasswordEye,
    PasswordNext(String),
    PasswordCancel,
    VpnButton { uuid: String, name: String, active: bool },
    SettingsLink,
    TileWifi,
    TileAirplane,
    /// Ping card button: fires on mouse-up only (see [`FlyoutView::ping_button_at`]).
    PingAll,
}

#[derive(Debug, Clone)]
pub struct HitRegion {
    pub rect: PhysRect,
    pub target: HitTarget,
}

#[derive(Debug, Clone)]
pub enum RightClickTarget {
    WifiRow { ssid: String, known: bool, autoconnect: bool },
    Tile { page: String },
}

#[derive(Debug, Clone)]
pub struct RowSnapshot {
    pub id: String,
    pub title: String,
    pub sub: String,
    pub selected: bool,
    pub rect: PhysRect,
    pub buttons: Vec<(String, PhysRect)>,
    pub autoconnect_rect: Option<PhysRect>,
}

#[derive(Debug, Clone)]
pub struct VpnSnapshot {
    pub name: String,
    pub active: bool,
    pub rect: PhysRect,
    pub button_rect: PhysRect,
}

pub struct FlyoutPalette {
    pub light: bool,
    pub bg: (u8, u8, u8),
    pub edge: (u8, u8, u8),
    pub row_hover: (u8, u8, u8),
    pub row_sel: (u8, u8, u8),
    pub line: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub note: (u8, u8, u8),
    pub error: (u8, u8, u8),
    pub link: (u8, u8, u8),
    pub link_hover: (u8, u8, u8),
    pub btn_bg: (u8, u8, u8),
    pub btn_hover_border: (u8, u8, u8),
    pub entry_bg: (u8, u8, u8),
    pub entry_focus: (u8, u8, u8),
    pub tile_bg: (u8, u8, u8),
    pub tile_hover: (u8, u8, u8),
    pub tile_on: (u8, u8, u8),
    pub tile_on_hover: (u8, u8, u8),
    pub on_tile_on: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub card_bg: (u8, u8, u8),
    pub good: (u8, u8, u8),
    pub fair: (u8, u8, u8),
    pub bad: (u8, u8, u8),
}

impl FlyoutPalette {
    pub fn current(override_light: Option<bool>) -> Self {
        let th = theme::current_theme();
        let light = override_light.unwrap_or(th.shell_mode == ThemeMode::Light);
        let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
        if light {
            Self {
                light: true,
                bg: (0xee, 0xee, 0xee),
                edge: (0x99, 0x99, 0x99),
                row_hover: (0xe0, 0xe0, 0xe0),
                row_sel: (0xbc, 0xd9, 0xf1),
                line: (0xb4, 0xb4, 0xb4),
                text: (0x00, 0x00, 0x00),
                dim: (0x57, 0x57, 0x57),
                note: (0x6b, 0x4e, 0x00),
                error: (0xa8, 0x00, 0x00),
                link: (0x00, 0x5a, 0x9e),
                link_hover: (0x00, 0x3e, 0x6e),
                btn_bg: (0xc8, 0xc8, 0xc8),
                btn_hover_border: (0x6e, 0x6e, 0x6e),
                entry_bg: (0xff, 0xff, 0xff),
                entry_focus: (0x00, 0x00, 0x00),
                tile_bg: (0xff, 0xff, 0xff),
                tile_hover: (0xd8, 0xd8, 0xd8),
                tile_on: (0x8c, 0xc4, 0xee),
                tile_on_hover: (0xb0, 0xd7, 0xf5),
                on_tile_on: (0x00, 0x00, 0x00),
                accent,
                card_bg: (0xf8, 0xf8, 0xf8),
                good: (0x0b, 0x7a, 0x0b),
                fair: (0x9a, 0x5b, 0x00),
                bad: (0xc4, 0x16, 0x2b),
            }
        } else {
            Self {
                light: false,
                bg: (0x1f, 0x1f, 0x1f),
                edge: (0x48, 0x48, 0x48),
                row_hover: (0x2b, 0x2b, 0x2b),
                row_sel: (0x3a, 0x3a, 0x3a),
                line: (0x45, 0x45, 0x45),
                text: (0xff, 0xff, 0xff),
                dim: (0xa8, 0xa8, 0xa8),
                note: (0xff, 0xd7, 0x6a),
                error: (0xff, 0x9a, 0x8a),
                link: (0xa6, 0xd8, 0xff),
                link_hover: (0xd6, 0xec, 0xff),
                btn_bg: (0x5a, 0x5a, 0x5a),
                btn_hover_border: (0x8a, 0x8a, 0x8a),
                entry_bg: (0x00, 0x00, 0x00),
                entry_focus: (0xff, 0xff, 0xff),
                tile_bg: (0x3a, 0x3a, 0x3a),
                tile_hover: (0x4a, 0x4a, 0x4a),
                tile_on: accent,
                tile_on_hover: (
                    accent.0.saturating_add(24),
                    accent.1.saturating_add(16),
                    accent.2.saturating_add(12),
                ),
                on_tile_on: theme::contrast_ink(accent),
                accent,
                card_bg: (0x27, 0x27, 0x27),
                good: (0x5f, 0xd0, 0x6a),
                fair: (0xff, 0xb9, 0x3a),
                bad: (0xff, 0x5c, 0x6c),
            }
        }
    }
}

pub struct FlyoutView {
    pub selected: Option<String>,
    pub confirm: Option<(String, ConfirmAction)>,
    pub ask_password: Option<String>,
    pub password: SecretString,
    pub password_cursor: usize,
    pub password_visible: bool,
    pub pending_autoconnect: bool,
    pub scroll_px: i32,
    pub max_scroll_px: i32,
    pub list_viewport_h: i32,
    pub scrollbar: Option<VScrollbar>,
    pub dragging_scrollbar: Option<i32>,
    pub hover_xy: Option<(i32, i32)>,
    pub hits: Vec<HitRegion>,
    pub row_snaps: Vec<RowSnapshot>,
    pub vpn_snaps: Vec<VpnSnapshot>,
    pub link_rect: Option<PhysRect>,
    pub wifi_tile_rect: Option<PhysRect>,
    pub airplane_tile_rect: Option<PhysRect>,
    pub password_rect: Option<PhysRect>,
    pub password_eye_rect: Option<PhysRect>,
    pub total_h_px: i32,
    pub list_area_rect: PhysRect,
    /// Live ping card contents (set by the UI loop before every paint; `None` = no card).
    pub ping: Option<PingCardData>,
    /// Left button went down on the ping button and has not been released yet.
    pub ping_pressed: bool,
    pub ping_btn_rect: Option<PhysRect>,
    pub ping_card_rect: Option<PhysRect>,
}

impl Default for FlyoutView {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
struct FlyoutLook {
    modern: bool,
    use_glass: bool,
    tok: ModernTokens,
}

impl FlyoutLook {
    fn from(light: bool, accent: (u8, u8, u8), ui_style: UiStyle, use_glass: bool) -> Self {
        let hex = format!("#{:02x}{:02x}{:02x}", accent.0, accent.1, accent.2);
        Self {
            modern: ui_style.is_modern(),
            use_glass,
            tok: ModernTokens::from_mode_accent(light, &hex),
        }
    }

    fn card_fill_rgba(self) -> (u8, u8, u8, u8) {
        if self.tok.is_light {
            (255, 255, 255, 134)
        } else {
            (255, 255, 255, 18)
        }
    }

    fn card_border_rgba(self) -> (u8, u8, u8, u8) {
        if self.tok.is_light {
            (20, 28, 40, 36)
        } else {
            (255, 255, 255, 34)
        }
    }

    fn tile_fill_rgba(self) -> (u8, u8, u8, u8) {
        if self.tok.is_light {
            (255, 255, 255, 152)
        } else {
            (255, 255, 255, 24)
        }
    }

    fn tile_border_rgba(self) -> (u8, u8, u8, u8) {
        if self.tok.is_light {
            (20, 28, 40, 42)
        } else {
            (255, 255, 255, 38)
        }
    }

    fn subtile_fill_rgba(self) -> (u8, u8, u8, u8) {
        if self.tok.is_light {
            (255, 255, 255, 118)
        } else {
            (255, 255, 255, 14)
        }
    }

    fn text_col(self, pal: &FlyoutPalette) -> (u8, u8, u8) {
        if self.use_glass {
            if self.tok.is_light { (16, 18, 24) } else { (255, 255, 255) }
        } else if self.modern {
            self.tok.text
        } else {
            pal.text
        }
    }

    fn dim_col(self, pal: &FlyoutPalette) -> (u8, u8, u8) {
        if self.use_glass {
            if self.tok.is_light { (68, 74, 88) } else { (198, 206, 220) }
        } else if self.modern {
            self.tok.muted
        } else {
            pal.dim
        }
    }

    fn accent_col(self, pal: &FlyoutPalette) -> (u8, u8, u8) {
        if self.modern { self.tok.accent } else { pal.accent }
    }

    fn link_col(self, pal: &FlyoutPalette, hovered: bool) -> (u8, u8, u8) {
        if self.use_glass || self.modern {
            let acc = self.tok.accent;
            if hovered {
                if self.tok.is_light { mix_rgb(acc, (0, 0, 0), 0.30) } else { mix_rgb(acc, (255, 255, 255), 0.55) }
            } else if self.use_glass && !self.tok.is_light {
                mix_rgb(acc, (255, 255, 255), 0.42)
            } else if self.use_glass && self.tok.is_light {
                mix_rgb(acc, (0, 0, 0), 0.18)
            } else {
                acc
            }
        } else if hovered {
            pal.link_hover
        } else {
            pal.link
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_box(self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r: i32, rgba: (u8, u8, u8, u8), solid: (u8, u8, u8)) {
        if self.use_glass {
            let eff_r = if self.modern { r } else { 0 };
            glass::blend_rounded_rect_rgba(surf, x, y, w, h, eff_r, rgba);
        } else if self.modern && r > 0 {
            modern_ui::fill_rounded_rect(surf, x, y, w, h, r, solid);
        } else {
            surf.fill_rect(x, y, w, h, solid);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_box(self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r: i32, thickness: i32, rgba: (u8, u8, u8, u8), solid: (u8, u8, u8)) {
        if self.use_glass {
            let eff_r = if self.modern { r } else { 0 };
            glass::stroke_rounded_rect_rgba(surf, x, y, w, h, eff_r, thickness.max(1) as f32, rgba);
        } else if self.modern && r > 0 {
            modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, thickness.max(1), solid);
        } else {
            surf.stroke_rect(x, y, w, h, thickness.max(1), solid);
        }
    }

    fn draw_sep(self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, pal: &FlyoutPalette) {
        if self.use_glass {
            glass::blend_rect_rgba(surf, x, y, w, h, glass::glass_separator_rgba(self.tok.is_light));
        } else if self.modern {
            surf.fill_rect(x, y, w, h, self.tok.border);
        } else {
            surf.fill_rect(x, y, w, h, pal.line);
        }
    }
}

impl FlyoutView {
    pub fn new() -> Self {
        Self {
            selected: None,
            confirm: None,
            ask_password: None,
            password: SecretString::new(),
            password_cursor: 0,
            password_visible: false,
            pending_autoconnect: true,
            scroll_px: 0,
            max_scroll_px: 0,
            list_viewport_h: 0,
            scrollbar: None,
            dragging_scrollbar: None,
            hover_xy: None,
            hits: Vec::new(),
            row_snaps: Vec::new(),
            vpn_snaps: Vec::new(),
            link_rect: None,
            wifi_tile_rect: None,
            airplane_tile_rect: None,
            password_rect: None,
            password_eye_rect: None,
            total_h_px: 200,
            list_area_rect: PhysRect { x: 0, y: 0, w: 0, h: 0 },
            ping: None,
            ping_pressed: false,
            ping_btn_rect: None,
            ping_card_rect: None,
        }
    }

    pub fn reset_on_open(&mut self) {
        self.selected = None;
        self.confirm = None;
        self.ask_password = None;
        self.password.clear();
        self.password_cursor = 0;
        self.password_visible = false;
        self.pending_autoconnect = true;
        self.ping_pressed = false;
        self.scroll_px = 0;
        self.scrollbar = None;
        self.dragging_scrollbar = None;
        self.hover_xy = None;
    }

    pub fn clear_secrets(&mut self) {
        self.password.clear();
        self.password_cursor = 0;
        self.password_visible = false;
    }

    fn wrap_lines(
        text: &mut TextEngine,
        s: &str,
        max_w: i32,
        pt_px: f32,
        scale: f32,
        role: FontRole,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let mut cur = String::new();
        for word in s.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, pt_px, scale, role) <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        lines
    }

    /// Measure required physical `(width, height)` for the current `NetState`, capped to `max_h_px`.
    /// Measure required physical `(width, height)` for the given `UiStyle`, capped to `max_h_px`.
    pub fn measure_styled(
        &mut self,
        state: &NetState,
        text: &mut TextEngine,
        scale: f32,
        max_h_px: i32,
        ui_style: UiStyle,
    ) -> (u32, u32) {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let w = s(FLYOUT_LOGICAL_W);
        let pad_x = s(16);
        let pad_y = s(13);
        let (_, _, title_lh) = text.line_metrics(14.67, scale, FontRole::UiRegular);
        let (_, _, dim_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let base_row_h = pad_y * 2 + (s(24).max(title_lh + s(2) + dim_lh));
        let btn_h = s(28);

        // Compute natural height of network list
        let mut list_h = 0i32;
        let mut row_count = 0usize;
        for d in state.shown_ethernet() {
            row_count += 1;
            let rid = format!("eth:{}", d.iface);
            list_h += self.row_height(&rid, false, false, state, text, scale, w, base_row_h, dim_lh, btn_h);
        }
        if state.wifi_hw && state.wifi_on {
            for ap in &state.aps {
                row_count += 1;
                let rid = format!("wifi:{}", ap.ssid);
                list_h += self.row_height(
                    &rid,
                    true,
                    ap.active,
                    state,
                    text,
                    scale,
                    w,
                    base_row_h,
                    dim_lh,
                    btn_h,
                );
            }
        }
        if row_count == 0 {
            list_h = s(18) * 2 + dim_lh;
        }

        // Fixed footer height (error + tile-confirm + VPN cards + settings link + quick tiles)
        let mut footer_h = 0i32;
        let shown_inline_err = self.ask_password.is_some() && !state.error.is_empty();
        if !state.error.is_empty() && !shown_inline_err {
            let elines = Self::wrap_lines(text, &state.error, w - pad_x * 2, 12.0, scale, FontRole::UiRegular);
            footer_h += s(16) + (elines.len() as i32) * (dim_lh + s(2));
        }
        if self.confirm.is_some() && self.selected.is_none() {
            let msg = self.confirm.as_ref().map(|c| c.0.as_str()).unwrap_or("");
            let lines = Self::wrap_lines(text, msg, w - pad_x * 2, 12.0, scale, FontRole::UiRegular);
            footer_h += pad_y * 2 + (lines.len() as i32) * (dim_lh + s(2)) + s(12) + btn_h;
        }
        if !state.vpns.is_empty() {
            let card_h = s(16) + title_lh + s(1) + dim_lh;
            footer_h += s(1) + s(16) + (state.vpns.len() as i32) * card_h
                + ((state.vpns.len().saturating_sub(1)) as i32) * s(4);
        }
        if self.ping.is_some() {
            footer_h += Self::ping_block_h(scale);
        }
        if state.settings_ok {
            let (_, _, link_lh) = text.line_metrics(13.3, scale, FontRole::UiRegular);
            footer_h += s(1) + pad_y * 2 + link_lh + s(2) + dim_lh;
        }
        if state.wifi_hw {
            footer_h += if ui_style.is_modern() {
                s(8) + s(64) + s(6)
            } else {
                s(8) + s(64)
            };
        }

        let border = s(1).max(1);
        let cap_list = (max_h_px - footer_h - border * 2).max(s(120));
        let vis_list_h = list_h.min(cap_list);
        self.list_viewport_h = vis_list_h;
        self.max_scroll_px = (list_h - vis_list_h).max(0);
        self.scroll_px = self.scroll_px.clamp(0, self.max_scroll_px);

        let total_h = (vis_list_h + footer_h + border * 2).max(s(80));
        self.total_h_px = total_h;
        (w as u32, total_h as u32)
    }

    #[allow(clippy::too_many_arguments)]
    fn row_height(
        &self,
        rid: &str,
        is_wifi: bool,
        is_active: bool,
        state: &NetState,
        text: &mut TextEngine,
        scale: f32,
        w: i32,
        base_row_h: i32,
        dim_lh: i32,
        btn_h: i32,
    ) -> i32 {
        if self.selected.as_deref() != Some(rid) {
            return base_row_h;
        }
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let inner_w = w - s(32);
        let mut h = base_row_h;
        if let Some((ref msg, _)) = self.confirm {
            let lines = Self::wrap_lines(text, msg, inner_w, 12.0, scale, FontRole::UiRegular);
            h += s(10) + (lines.len() as i32) * (dim_lh + s(2)) + s(12) + btn_h;
        } else if is_wifi
            && !is_active
            && self
                .ask_password
                .as_deref()
                .is_some_and(|ss| rid == format!("wifi:{ss}"))
        {
            if !state.error.is_empty() {
                let lines =
                    Self::wrap_lines(text, &state.error, inner_w, 12.0, scale, FontRole::UiRegular);
                h += s(8) + (lines.len() as i32) * (dim_lh + s(2));
            }
            h += s(12) + s(32) + s(12) + btn_h;
        } else {
            if is_wifi {
                h += s(10) + s(18); // "Connect automatically" checkbox row
            }
            h += s(12) + btn_h;
        }
        h
    }

    /// Render the flyout with explicit [`UiStyle`] and optional Tier 1 [`PopupGlassCache`].
    #[allow(clippy::too_many_arguments)]
    pub fn render_styled(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        state: &NetState,
        scale: f32,
        override_light: Option<bool>,
        ui_style: UiStyle,
        glass_bg: Option<&PopupGlassCache>,
    ) {
        let pal = FlyoutPalette::current(override_light);
        let use_glass = glass_bg.is_some_and(|g| g.blit_into(surf));
        let look = FlyoutLook::from(pal.light, pal.accent, ui_style, use_glass);
        let text_col = look.text_col(&pal);
        let dim_col = look.dim_col(&pal);
        let accent_col = look.accent_col(&pal);
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let pw = surf.width() as i32;
        let ph = surf.height() as i32;
        let border = s(1).max(1);
        let pad_x = s(16);
        let pad_y = s(13);
        let icon_sz = s(24);
        let icon_gap = s(12);
        let btn_h = s(28);
        let r_win = if look.modern {
            ModernTokens::radius_px(look.tok.r_window, pw, ph, scale)
        } else {
            0
        };

        let (title_asc, _, title_lh) = text.line_metrics(14.67, scale, FontRole::UiRegular);
        let (dim_asc, _, dim_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let (link_asc, _, link_lh) = text.line_metrics(13.3, scale, FontRole::UiRegular);
        let base_row_h = pad_y * 2 + icon_sz.max(title_lh + s(2) + dim_lh);

        self.hits.clear();
        self.row_snaps.clear();
        self.vpn_snaps.clear();
        self.link_rect = None;
        self.wifi_tile_rect = None;
        self.airplane_tile_rect = None;
        self.password_rect = None;
        self.password_eye_rect = None;
        self.ping_btn_rect = None;
        self.ping_card_rect = None;

        if !use_glass {
            if look.modern {
                surf.clear(look.tok.canvas);
                modern_ui::fill_rounded_rect(surf, 0, 0, pw, ph, r_win, look.tok.card);
            } else {
                surf.clear(pal.bg);
            }
        }

        // --- 1. Network rows list (clipped to list_viewport_h) ---
        let list_top = if look.modern { s(6) } else { border };
        let list_bottom = list_top + self.list_viewport_h;
        self.list_area_rect = PhysRect {
            x: border,
            y: list_top,
            w: pw - border * 2,
            h: self.list_viewport_h,
        };
        let scroll_bar_w = if self.max_scroll_px > 0 { s(6) } else { 0 };
        let content_right = pw - border - scroll_bar_w;
        let row_inset = if look.modern { s(8) } else { 0 };

        let mut y = list_top - self.scroll_px;
        let mut drew_rows = false;
        let mut shown_inline_err = false;

        // Ethernet rows
        for d in state.shown_ethernet() {
            drew_rows = true;
            let rid = format!("eth:{}", d.iface);
            let up = d.state.is_up();
            let rh = self.row_height(&rid, false, up, state, text, scale, pw, base_row_h, dim_lh, btn_h);
            let rrect = PhysRect {
                x: border,
                y,
                w: content_right - border,
                h: rh,
            };
            if y + rh > list_top && y < list_bottom {
                let selected = self.selected.as_deref() == Some(rid.as_str());
                let hovered = self.hover_xy.is_some_and(|(hx, hy)| rrect.contains(hx, hy));
                if selected || hovered {
                    let cy0 = rrect.y.max(list_top);
                    let cy1 = (rrect.y + rrect.h).min(list_bottom);
                    if cy1 > cy0 {
                        let hx = rrect.x + row_inset;
                        let hw = (rrect.w - row_inset * 2).max(8);
                        let hh = cy1 - cy0;
                        let hr = if look.modern {
                            ModernTokens::radius_px(8, hw, hh, scale)
                        } else {
                            0
                        };
                        let rgba = if selected {
                            glass::glass_pressed_pill_rgba(look.tok.is_light, accent_col)
                        } else {
                            glass::glass_hover_pill_rgba(look.tok.is_light, accent_col)
                        };
                        let solid = if look.modern {
                            if selected { look.tok.accent_soft } else { look.tok.hover }
                        } else if selected {
                            pal.row_sel
                        } else {
                            pal.row_hover
                        };
                        look.fill_box(surf, hx, cy0, hw, hh, hr, rgba, solid);
                    }
                }
                let word = if up {
                    if state.internet() { i18n::tr("Connected") } else { i18n::tr("No internet") }
                } else {
                    match d.state {
                        crate::state::DeviceState::Connecting => i18n::tr("Connecting"),
                        crate::state::DeviceState::Disconnecting => i18n::tr("Disconnecting"),
                        _ => i18n::tr("Not connected"),
                    }
                };
                let title = if d.connection.is_empty() {
                    format!("{} ({})", i18n::tr("Ethernet"), d.iface)
                } else {
                    d.connection.clone()
                };
                let sub = format!("{} — {word}", i18n::tr("Ethernet"));
                let icon = if up {
                    if state.internet() {
                        NetIcon::Wired
                    } else {
                        NetIcon::WiredWarn
                    }
                } else {
                    NetIcon::Disconnected
                };

                if y >= list_top && y + base_row_h <= list_bottom {
                    draw_net_icon(surf, icon, border + pad_x, y + pad_y, icon_sz, text_col, pal.light);
                    let tx = border + pad_x + icon_sz + icon_gap;
                    let max_tw = (content_right - pad_x - tx).max(s(40));
                    let tel = text.elide_right(&title, max_tw, 14.67, scale, FontRole::UiRegular);
                    let sel = text.elide_right(&sub, max_tw, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, tx, y + pad_y + title_asc, content_right - pad_x, &tel, 14.67, scale, FontRole::UiRegular, text_col);
                    surf.draw_text(text, tx, y + pad_y + title_lh + s(2) + dim_asc, content_right - pad_x, &sel, 12.0, scale, FontRole::UiRegular, dim_col);
                }

                let mut row_btns = Vec::new();
                if selected {
                    let mut ey = y + base_row_h;
                    if let Some((ref msg, _)) = self.confirm {
                        let lines = Self::wrap_lines(text, msg, content_right - border - pad_x * 2, 12.0, scale, FontRole::UiRegular);
                        ey += s(10);
                        for ln in &lines {
                            surf.draw_text(text, border + pad_x, ey + dim_asc, content_right - pad_x, ln, 12.0, scale, FontRole::UiRegular, pal.note);
                            ey += dim_lh + s(2);
                        }
                        ey += s(12);
                        let (r_yes, r_no) = self.draw_two_buttons(
                            surf, text, &pal, content_right - pad_x, ey, btn_h, scale, look,
                            i18n::tr("Disconnect anyway"), i18n::tr("Cancel"),
                        );
                        self.hits.push(HitRegion { rect: r_yes, target: HitTarget::ConfirmYes });
                        self.hits.push(HitRegion { rect: r_no, target: HitTarget::ConfirmNo });
                        row_btns.push(("yes".into(), r_yes));
                        row_btns.push(("no".into(), r_no));
                    } else if !d.state.is_busy() {
                        ey += s(12);
                        let (lbl, name, target) = if up {
                            (i18n::tr("Disconnect"), "disconnect", HitTarget::RowDisconnect(rid.clone()))
                        } else {
                            (i18n::tr("Connect"), "connect", HitTarget::RowConnect(rid.clone()))
                        };
                        let br = self.draw_single_button(surf, text, &pal, look, content_right - pad_x, ey, btn_h, scale, lbl);
                        self.hits.push(HitRegion { rect: br, target });
                        row_btns.push((name.into(), br));
                    }
                }
                self.hits.push(HitRegion {
                    rect: PhysRect {
                        x: rrect.x,
                        y: rrect.y.max(list_top),
                        w: rrect.w,
                        h: (rrect.y + rrect.h).min(list_bottom) - rrect.y.max(list_top),
                    },
                    target: HitTarget::Row(rid.clone()),
                });
                self.row_snaps.push(RowSnapshot {
                    id: rid,
                    title,
                    sub,
                    selected,
                    rect: rrect,
                    buttons: row_btns,
                    autoconnect_rect: None,
                });
            }
            y += rh;
        }

        // Wi-Fi AP rows
        if state.wifi_hw && state.wifi_on {
            for ap in &state.aps {
                drew_rows = true;
                let rid = format!("wifi:{}", ap.ssid);
                let rh = self.row_height(
                    &rid,
                    true,
                    ap.active,
                    state,
                    text,
                    scale,
                    pw,
                    base_row_h,
                    dim_lh,
                    btn_h,
                );
                let rrect = PhysRect {
                    x: border,
                    y,
                    w: content_right - border,
                    h: rh,
                };
                if y + rh > list_top && y < list_bottom {
                    let selected = self.selected.as_deref() == Some(rid.as_str());
                    let hovered = self.hover_xy.is_some_and(|(hx, hy)| rrect.contains(hx, hy));
                    if selected || hovered {
                        let cy0 = rrect.y.max(list_top);
                        let cy1 = (rrect.y + rrect.h).min(list_bottom);
                        if cy1 > cy0 {
                            let hx = rrect.x + row_inset;
                            let hw = (rrect.w - row_inset * 2).max(8);
                            let hh = cy1 - cy0;
                            let hr = if look.modern {
                                ModernTokens::radius_px(8, hw, hh, scale)
                            } else {
                                0
                            };
                            let rgba = if selected {
                                glass::glass_pressed_pill_rgba(look.tok.is_light, accent_col)
                            } else {
                                glass::glass_hover_pill_rgba(look.tok.is_light, accent_col)
                            };
                            let solid = if look.modern {
                                if selected { look.tok.accent_soft } else { look.tok.hover }
                            } else if selected {
                                pal.row_sel
                            } else {
                                pal.row_hover
                            };
                            look.fill_box(surf, hx, cy0, hw, hh, hr, rgba, solid);
                        }
                    }

                    let sub = if ap.active {
                        if ap.secure {
                            if state.internet() {
                                i18n::tr("Connected, secured").to_string()
                            } else {
                                i18n::tr("No internet, secured").to_string()
                            }
                        } else if state.internet() {
                            i18n::tr("Connected").to_string()
                        } else {
                            i18n::tr("No internet").to_string()
                        }
                    } else if ap.secure {
                        i18n::tr("Secured").to_string()
                    } else {
                        i18n::tr("Open").to_string()
                    };
                    let icon = NetIcon::Wifi {
                        bars: flyout_bars(ap.signal),
                        locked: ap.secure,
                        warn: false,
                    };

                    if y >= list_top - s(4) && y + base_row_h <= list_bottom + s(4) {
                        draw_net_icon(surf, icon, border + pad_x, y + pad_y, icon_sz, text_col, pal.light);
                        let tx = border + pad_x + icon_sz + icon_gap;
                        let max_tw = (content_right - pad_x - tx).max(s(40));
                        let tel = text.elide_right(&ap.ssid, max_tw, 14.67, scale, FontRole::UiRegular);
                        let sel = text.elide_right(&sub, max_tw, 12.0, scale, FontRole::UiRegular);
                        surf.draw_text(text, tx, y + pad_y + title_asc, content_right - pad_x, &tel, 14.67, scale, FontRole::UiRegular, text_col);
                        surf.draw_text(text, tx, y + pad_y + title_lh + s(2) + dim_asc, content_right - pad_x, &sel, 12.0, scale, FontRole::UiRegular, dim_col);
                    }

                    let mut row_btns = Vec::new();
                    let mut ac_rect = None;

                    if selected {
                        let mut ey = y + base_row_h;
                        if let Some((ref msg, _)) = self.confirm {
                            let lines = Self::wrap_lines(text, msg, content_right - border - pad_x * 2, 12.0, scale, FontRole::UiRegular);
                            ey += s(10);
                            for ln in &lines {
                                surf.draw_text(text, border + pad_x, ey + dim_asc, content_right - pad_x, ln, 12.0, scale, FontRole::UiRegular, pal.note);
                                ey += dim_lh + s(2);
                            }
                            ey += s(12);
                            let (r_yes, r_no) = self.draw_two_buttons(
                                surf, text, &pal, content_right - pad_x, ey, btn_h, scale, look,
                                i18n::tr("Disconnect anyway"), i18n::tr("Cancel"),
                            );
                            self.hits.push(HitRegion { rect: r_yes, target: HitTarget::ConfirmYes });
                            self.hits.push(HitRegion { rect: r_no, target: HitTarget::ConfirmNo });
                            row_btns.push(("yes".into(), r_yes));
                            row_btns.push(("no".into(), r_no));
                        } else if !ap.active && self.ask_password.as_deref() == Some(ap.ssid.as_str()) {
                            if !state.error.is_empty() {
                                shown_inline_err = true;
                                let lines = Self::wrap_lines(text, &state.error, content_right - border - pad_x * 2, 12.0, scale, FontRole::UiRegular);
                                ey += s(8);
                                for ln in &lines {
                                    surf.draw_text(text, border + pad_x, ey + dim_asc, content_right - pad_x, ln, 12.0, scale, FontRole::UiRegular, pal.error);
                                    ey += dim_lh + s(2);
                                }
                            }
                            ey += s(12);
                            let ex = border + pad_x;
                            let ew = content_right - pad_x - ex;
                            let eh = s(32);
                            let eye_w = s(30);
                            let entry_rect = PhysRect { x: ex, y: ey, w: ew, h: eh };
                            let eye_rect = PhysRect { x: ex + ew - eye_w - s(2), y: ey + s(2), w: eye_w, h: eh - s(4) };
                            let er = if look.modern {
                                ModernTokens::radius_px(look.tok.r_input, ew, eh, scale)
                            } else {
                                0
                            };
                            let entry_rgba = if look.tok.is_light { (255, 255, 255, 220) } else { (12, 16, 24, 185) };
                            let entry_solid = if look.modern { look.tok.canvas } else { pal.entry_bg };
                            let entry_bd = if look.modern { accent_col } else { pal.entry_focus };
                            look.fill_box(surf, ex, ey, ew, eh, er, entry_rgba, entry_solid);
                            look.stroke_box(
                                surf,
                                ex,
                                ey,
                                ew,
                                eh,
                                er,
                                s(2).max(1),
                                (entry_bd.0, entry_bd.1, entry_bd.2, 220),
                                entry_bd,
                            );

                            let text_x = ex + s(8);
                            let text_max_x = eye_rect.x - s(4);
                            let ty = text.optical_baseline_y(ey, eh, 12.0, scale, FontRole::UiRegular);
                            if self.password.is_empty() {
                                let ph_txt = text.elide_right(
                                    i18n::tr("Enter the network security key"),
                                    (text_max_x - text_x).max(s(20)),
                                    12.0,
                                    scale,
                                    FontRole::UiRegular,
                                );
                                surf.draw_text(text, text_x, ty, text_max_x, &ph_txt, 12.0, scale, FontRole::UiRegular, dim_col);
                                // Caret at start
                                surf.fill_rect(text_x, ey + s(6), s(1).max(1), eh - s(12), text_col);
                            } else {
                                let shown: String = if self.password_visible {
                                    self.password.as_str().to_string()
                                } else {
                                    "●".repeat(self.password.char_len().min(48))
                                };
                                surf.draw_text(text, text_x, ty, text_max_x, &shown, 12.0, scale, FontRole::UiRegular, text_col);
                                let before_cur: String = shown.chars().take(self.password_cursor).collect();
                                let cw = text.measure_width(&before_cur, 12.0, scale, FontRole::UiRegular);
                                let cx = (text_x + cw).min(text_max_x - s(2));
                                surf.fill_rect(cx, ey + s(6), s(1).max(1), eh - s(12), text_col);
                            }

                            // Show-password eye button
                            let eye_sz = s(18);
                            draw_eye_icon(
                                surf,
                                eye_rect.x + (eye_rect.w - eye_sz) / 2,
                                eye_rect.y + (eye_rect.h - eye_sz) / 2,
                                eye_sz,
                                text_col,
                                self.password_visible,
                            );

                            self.password_rect = Some(entry_rect);
                            self.password_eye_rect = Some(eye_rect);
                            self.hits.push(HitRegion { rect: eye_rect, target: HitTarget::PasswordEye });
                            self.hits.push(HitRegion { rect: entry_rect, target: HitTarget::PasswordEntry });

                            ey += eh + s(12);
                            let (r_next, r_can) = self.draw_two_buttons(
                                surf, text, &pal, content_right - pad_x, ey, btn_h, scale, look,
                                i18n::tr("Next"), i18n::tr("Cancel"),
                            );
                            self.hits.push(HitRegion {
                                rect: r_next,
                                target: HitTarget::PasswordNext(ap.ssid.clone()),
                            });
                            self.hits.push(HitRegion { rect: r_can, target: HitTarget::PasswordCancel });
                            row_btns.push(("next".into(), r_next));
                            row_btns.push(("no".into(), r_can));
                        } else {
                            // Auto-connect checkbox row
                            ey += s(10);
                            let cb_sz = s(15);
                            let cb_x = border + pad_x + icon_sz + icon_gap;
                            let cb_y = ey + (s(18) - cb_sz) / 2;
                            let checked = if ap.known { ap.autoconnect } else { self.pending_autoconnect };
                            draw_checkbox(surf, (cb_x, cb_y), cb_sz, checked, true, accent_col, pal.light);
                            let lbl_x = cb_x + cb_sz + s(8);
                            let ac_y = text.optical_baseline_y(ey, s(18), 12.0, scale, FontRole::UiRegular);
                            surf.draw_text(
                                text,
                                lbl_x,
                                ac_y,
                                content_right - pad_x,
                                i18n::tr("Connect automatically"),
                                12.0,
                                scale,
                                FontRole::UiRegular,
                                text_col,
                            );
                            let cb_hit = PhysRect {
                                x: cb_x,
                                y: ey - s(2),
                                w: (content_right - pad_x - cb_x).max(s(120)),
                                h: s(22),
                            };
                            ac_rect = Some(cb_hit);
                            self.hits.push(HitRegion {
                                rect: cb_hit,
                                target: HitTarget::RowAutoconnect(ap.ssid.clone()),
                            });
                            ey += s(18) + s(12);

                            // Action buttons: Connect/Disconnect (+ Forget if known)
                            let primary_lbl = if ap.active { i18n::tr("Disconnect") } else { i18n::tr("Connect") };
                            let primary_name = if ap.active { "disconnect" } else { "connect" };
                            let primary_target = if ap.active {
                                HitTarget::RowDisconnect(rid.clone())
                            } else {
                                HitTarget::RowConnect(rid.clone())
                            };
                            if ap.known {
                                let (r_pri, r_fgt) = self.draw_two_buttons(
                                    surf, text, &pal, content_right - pad_x, ey, btn_h, scale, look,
                                    primary_lbl, i18n::tr("Forget"),
                                );
                                self.hits.push(HitRegion { rect: r_pri, target: primary_target });
                                self.hits.push(HitRegion {
                                    rect: r_fgt,
                                    target: HitTarget::RowForget(ap.ssid.clone()),
                                });
                                row_btns.push((primary_name.into(), r_pri));
                                row_btns.push(("forget".into(), r_fgt));
                            } else {
                                let br = self.draw_single_button(
                                    surf, text, &pal, look, content_right - pad_x, ey, btn_h, scale,
                                    primary_lbl,
                                );
                                self.hits.push(HitRegion { rect: br, target: primary_target });
                                row_btns.push((primary_name.into(), br));
                            }
                        }
                    }

                    let clip_y0 = rrect.y.max(list_top);
                    let clip_y1 = (rrect.y + rrect.h).min(list_bottom);
                    if clip_y1 > clip_y0 {
                        self.hits.push(HitRegion {
                            rect: PhysRect {
                                x: rrect.x,
                                y: clip_y0,
                                w: rrect.w,
                                h: clip_y1 - clip_y0,
                            },
                            target: HitTarget::Row(rid.clone()),
                        });
                    }
                    self.row_snaps.push(RowSnapshot {
                        id: rid,
                        title: ap.ssid.clone(),
                        sub,
                        selected,
                        rect: rrect,
                        buttons: row_btns,
                        autoconnect_rect: ac_rect,
                    });
                }
                y += rh;
            }
        }

        if !drew_rows {
            let empty_msg = if !state.ok {
                i18n::tr("No information from NetworkManager")
            } else if state.wifi_hw && !state.wifi_on {
                i18n::tr("Wi-Fi is turned off")
            } else if !state.wifi_hw {
                i18n::tr("Ethernet cable unplugged")
            } else {
                i18n::tr("No networks found")
            };
            surf.draw_text(
                text,
                border + pad_x,
                list_top + s(18) + dim_asc,
                content_right - pad_x,
                empty_msg,
                12.0,
                scale,
                FontRole::UiRegular,
                dim_col,
            );
        }

        // Subtle scrollbar when list overflows (draggable thumb + track click-jump)
        self.scrollbar = if self.max_scroll_px > 0 {
            let total_content = self.list_viewport_h + self.max_scroll_px;
            VScrollbar::compute(
                pw - border - s(6),
                list_top,
                s(6).max(4),
                self.list_viewport_h,
                self.list_viewport_h,
                total_content,
                self.scroll_px,
                s(24),
                s(14).max(14),
            )
        } else {
            None
        };
        if let Some(sb) = self.scrollbar {
            let active = self.dragging_scrollbar.is_some()
                || self.hover_xy.is_some_and(|(hx, hy)| sb.hit_track(hx, hy));
            let vis_w = if active { s(5).max(4) } else { s(3).max(2) };
            let vis_x = pw - border - vis_w - s(2);
            let sb_r = if look.modern { vis_w / 2 } else { 0 };
            let rgba = if active {
                if look.tok.is_light { (20, 28, 40, 175) } else { (255, 255, 255, 190) }
            } else if look.tok.is_light {
                (20, 28, 40, 90)
            } else {
                (255, 255, 255, 95)
            };
            let solid = if active { text_col } else { pal.btn_hover_border };
            look.fill_box(surf, vis_x, sb.thumb_y, vis_w, sb.thumb_h, sb_r, rgba, solid);
        }

        // Paint clean backdrop over any scrolled list overflow below list_bottom
        let mut fy = list_bottom;
        if fy < ph - border {
            if let Some(g) = glass_bg.filter(|_| use_glass) {
                g.blit_rect_into(surf, 0, fy, pw, ph - fy);
            } else if look.modern {
                let clear_h = (ph - r_win - fy).max(0);
                if clear_h > 0 {
                    surf.fill_rect(border, fy, pw - border * 2, clear_h, look.tok.card);
                }
            } else {
                surf.fill_rect(border, fy, pw - border * 2, ph - border - fy, pal.bg);
            }
        }

        // --- 2. Flyout-level error notice ---
        if !state.error.is_empty() && !shown_inline_err {
            let lines = Self::wrap_lines(text, &state.error, pw - border * 2 - pad_x * 2, 12.0, scale, FontRole::UiRegular);
            fy += s(6);
            for ln in &lines {
                surf.draw_text(text, border + pad_x, fy + dim_asc, pw - border - pad_x, ln, 12.0, scale, FontRole::UiRegular, pal.error);
                fy += dim_lh + s(2);
            }
            fy += s(10);
        }

        // --- 3. Tile-triggered disconnect confirmation ---
        if let Some((ref msg, _)) = self.confirm {
            if self.selected.is_none() {
                let lines = Self::wrap_lines(text, msg, pw - border * 2 - pad_x * 2, 12.0, scale, FontRole::UiRegular);
                let box_h = pad_y * 2 + (lines.len() as i32) * (dim_lh + s(2)) + s(12) + btn_h;
                let bx = border + row_inset;
                let bw = (pw - border * 2 - row_inset * 2).max(16);
                let br = if look.modern { ModernTokens::radius_px(10, bw, box_h, scale) } else { 0 };
                look.fill_box(
                    surf,
                    bx,
                    fy,
                    bw,
                    box_h,
                    br,
                    glass::glass_pressed_pill_rgba(look.tok.is_light, accent_col),
                    if look.modern { look.tok.accent_soft } else { pal.row_sel },
                );
                let mut cy = fy + pad_y;
                for ln in &lines {
                    surf.draw_text(text, border + pad_x, cy + dim_asc, pw - border - pad_x, ln, 12.0, scale, FontRole::UiRegular, pal.note);
                    cy += dim_lh + s(2);
                }
                cy += s(12);
                let (r_yes, r_no) = self.draw_two_buttons(
                    surf, text, &pal, pw - border - pad_x, cy, btn_h, scale, look,
                    i18n::tr("Disconnect anyway"), i18n::tr("Cancel"),
                );
                self.hits.push(HitRegion { rect: r_yes, target: HitTarget::ConfirmYes });
                self.hits.push(HitRegion { rect: r_no, target: HitTarget::ConfirmNo });
                fy += box_h;
            }
        }

        // --- 4. VPN / WireGuard cards ---
        if !state.vpns.is_empty() {
            let sep_x = if look.modern { border + s(12) } else { border };
            let sep_w = if look.modern { pw - border * 2 - s(24) } else { pw - border * 2 };
            look.draw_sep(surf, sep_x, fy, sep_w, s(1).max(1), &pal);
            fy += s(1).max(1) + s(8);
            let card_x = border + s(12);
            let card_w = pw - border * 2 - s(24);
            let card_h = s(16) + title_lh + s(1) + dim_lh;
            let vpn_r = if look.modern {
                ModernTokens::radius_px(look.tok.r_tile, card_w, card_h, scale)
            } else {
                0
            };
            for (idx, v) in state.vpns.iter().enumerate() {
                let crect = PhysRect { x: card_x, y: fy, w: card_w, h: card_h };
                let (c_rgba, c_solid) = if v.active {
                    let a = accent_col;
                    (
                        (a.0, a.1, a.2, if look.tok.is_light { 195 } else { 185 }),
                        if look.modern { accent_col } else { pal.tile_on },
                    )
                } else {
                    (
                        look.card_fill_rgba(),
                        if look.modern { look.tok.card2 } else { pal.tile_bg },
                    )
                };
                let cfg = if v.active {
                    if look.modern { look.tok.accent_ink } else { pal.on_tile_on }
                } else {
                    text_col
                };
                let cdim = if v.active { cfg } else { dim_col };
                look.fill_box(surf, crect.x, crect.y, crect.w, crect.h, vpn_r, c_rgba, c_solid);
                if look.modern {
                    let bd_rgba = if v.active {
                        (accent_col.0, accent_col.1, accent_col.2, 210)
                    } else {
                        look.card_border_rgba()
                    };
                    look.stroke_box(surf, crect.x, crect.y, crect.w, crect.h, vpn_r, s(1).max(1), bd_rgba, look.tok.border);
                }

                let v_ico = s(16);
                draw_net_icon(
                    surf,
                    NetIcon::Vpn { active: v.active },
                    crect.x + s(10),
                    crect.y + (crect.h - v_ico) / 2,
                    v_ico,
                    cfg,
                    pal.light,
                );

                let btn_lbl = if v.active { i18n::tr("Disconnect") } else { i18n::tr("Connect") };
                let blw = text.measure_width(btn_lbl, 12.0, scale, FontRole::UiRegular);
                let bw = blw + s(24);
                let bh = s(26);
                let bx = crect.x + crect.w - s(10) - bw;
                let by = crect.y + (crect.h - bh) / 2;
                let brect = PhysRect { x: bx, y: by, w: bw, h: bh };
                let b_hov = self.hover_xy.is_some_and(|(hx, hy)| brect.contains(hx, hy));
                let br = if look.modern {
                    ModernTokens::radius_px(look.tok.r_pill, bw, bh, scale)
                } else {
                    0
                };
                let btn_rgba = if b_hov {
                    glass::glass_pressed_pill_rgba(look.tok.is_light, accent_col)
                } else {
                    look.tile_fill_rgba()
                };
                let btn_solid = if look.modern {
                    if b_hov { look.tok.hover } else { look.tok.card }
                } else {
                    pal.btn_bg
                };
                look.fill_box(surf, bx, by, bw, bh, br, btn_rgba, btn_solid);
                if look.modern || b_hov {
                    look.stroke_box(
                        surf,
                        bx,
                        by,
                        bw,
                        bh,
                        br,
                        if b_hov && !look.modern { s(2).max(1) } else { s(1).max(1) },
                        look.tile_border_rgba(),
                        if look.modern { look.tok.border_strong } else { pal.btn_hover_border },
                    );
                }
                let btn_ty = text.optical_baseline_y(by, bh, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    bx + (bw - blw) / 2,
                    btn_ty,
                    bx + bw - s(4),
                    btn_lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    text_col,
                );

                let tx = crect.x + s(10) + v_ico + s(8);
                let max_tw = (bx - s(8) - tx).max(s(40));
                let kind_lbl = if v.kind == "wireguard" { "WireGuard" } else { "VPN" };
                let sub = if v.state == "activating" {
                    i18n::tr("Connecting...").to_string()
                } else if v.state == "deactivating" {
                    i18n::tr("Disconnecting...").to_string()
                } else if v.active {
                    format!("{kind_lbl} — {}", i18n::tr("Connected"))
                } else {
                    kind_lbl.to_string()
                };
                let tel = text.elide_right(&v.name, max_tw, 14.67, scale, FontRole::UiRegular);
                let sel = text.elide_right(&sub, max_tw, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(text, tx, crect.y + s(8) + title_asc, bx - s(8), &tel, 14.67, scale, FontRole::UiRegular, cfg);
                surf.draw_text(text, tx, crect.y + s(8) + title_lh + s(1) + dim_asc, bx - s(8), &sel, 12.0, scale, FontRole::UiRegular, cdim);

                self.hits.push(HitRegion {
                    rect: brect,
                    target: HitTarget::VpnButton {
                        uuid: v.uuid.clone(),
                        name: v.name.clone(),
                        active: v.active,
                    },
                });
                self.vpn_snaps.push(VpnSnapshot {
                    name: v.name.clone(),
                    active: v.active,
                    rect: crect,
                    button_rect: brect,
                });
                fy += card_h + if idx + 1 < state.vpns.len() { s(4) } else { 0 };
            }
            fy += s(8);
        }

        // --- 5. Live multi-server ping & link card ---
        if let Some(card) = self.ping.clone() {
            fy = self.draw_ping_card(surf, text, &pal, look, &card, fy, pw, border, scale);
        }

        // --- 6. "Network & Internet settings" link ---
        if state.settings_ok {
            let sep_x = if look.modern { border + s(12) } else { border };
            let sep_w = if look.modern { pw - border * 2 - s(24) } else { pw - border * 2 };
            look.draw_sep(surf, sep_x, fy, sep_w, s(1).max(1), &pal);
            fy += s(1).max(1);
            let lrect = PhysRect {
                x: border,
                y: fy,
                w: pw - border * 2,
                h: pad_y * 2 + link_lh + s(2) + dim_lh,
            };
            let l_hov = self.hover_xy.is_some_and(|(hx, hy)| lrect.contains(hx, hy));
            if l_hov {
                let hx = lrect.x + row_inset;
                let hw = (lrect.w - row_inset * 2).max(8);
                let hr = if look.modern {
                    ModernTokens::radius_px(8, hw, lrect.h, scale)
                } else {
                    0
                };
                look.fill_box(
                    surf,
                    hx,
                    lrect.y + s(2),
                    hw,
                    (lrect.h - s(4)).max(8),
                    hr,
                    glass::glass_hover_pill_rgba(look.tok.is_light, accent_col),
                    if look.modern { look.tok.hover } else { pal.row_hover },
                );
            }
            let lcol = look.link_col(&pal, l_hov);
            surf.draw_text(
                text,
                border + pad_x,
                fy + pad_y + link_asc,
                pw - border - pad_x,
                i18n::tr("Network & Internet settings"),
                13.3,
                scale,
                FontRole::UiRegular,
                lcol,
            );
            let sub_txt = text.elide_right(
                i18n::tr("Change settings, such as making a connection metered."),
                pw - border * 2 - pad_x * 2,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                border + pad_x,
                fy + pad_y + link_lh + s(2) + dim_asc,
                pw - border - pad_x,
                &sub_txt,
                12.0,
                scale,
                FontRole::UiRegular,
                dim_col,
            );
            self.link_rect = Some(lrect);
            self.hits.push(HitRegion {
                rect: lrect,
                target: HitTarget::SettingsLink,
            });
            fy += lrect.h;
        }

        // --- 7. Wi-Fi & Airplane mode Quick Tiles ---
        if state.wifi_hw {
            let tm = if look.modern { s(12) } else { s(4) };
            let gap = if look.modern { s(8) } else { s(4) };
            let wifi_lbl = i18n::tr("Wi-Fi");
            let air_lbl = i18n::tr("Airplane mode");
            let air_w = text.measure_width(air_lbl, 11.5, scale, FontRole::UiRegular) + s(18);
            let wifi_w = text.measure_width(wifi_lbl, 11.5, scale, FontRole::UiRegular) + s(18);
            let tile_w = s(86).max(air_w).max(wifi_w);
            let tile_h = s(64);
            let ty = fy + if look.modern { s(6) } else { s(4) };

            let wifi_rect = PhysRect { x: border + tm, y: ty, w: tile_w, h: tile_h };
            let air_rect = PhysRect { x: border + tm + tile_w + gap, y: ty, w: tile_w, h: tile_h };

            self.draw_tile(
                surf,
                text,
                &pal,
                look,
                wifi_rect,
                NetIcon::Wifi { bars: 4, locked: false, warn: false },
                wifi_lbl,
                state.wifi_on,
                scale,
            );
            self.draw_tile(
                surf,
                text,
                &pal,
                look,
                air_rect,
                NetIcon::Airplane,
                air_lbl,
                state.airplane,
                scale,
            );
            self.wifi_tile_rect = Some(wifi_rect);
            self.airplane_tile_rect = Some(air_rect);
            self.hits.push(HitRegion { rect: wifi_rect, target: HitTarget::TileWifi });
            self.hits.push(HitRegion { rect: air_rect, target: HitTarget::TileAirplane });
        }

        // Outer border (Fresnel rim is drawn by PopupGlassCache when glass is active)
        if !use_glass {
            if look.modern {
                modern_ui::stroke_rounded_rect(surf, 0, 0, pw, ph, r_win, border, look.tok.border_strong);
            } else {
                surf.stroke_rect(0, 0, pw, ph, border, pal.edge);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_tile(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &FlyoutPalette,
        look: FlyoutLook,
        rect: PhysRect,
        icon: NetIcon,
        label: &str,
        on: bool,
        scale: f32,
    ) {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let hov = self.hover_xy.is_some_and(|(hx, hy)| rect.contains(hx, hy));
        let acc = look.accent_col(pal);
        let r_tile = if look.modern {
            ModernTokens::radius_px(look.tok.r_tile, rect.w, rect.h, scale)
        } else {
            0
        };
        let (rgba, solid) = match (on, hov) {
            (true, true) => (
                (acc.0, acc.1, acc.2, 225),
                if look.modern { mix_rgb(acc, (255, 255, 255), 0.14) } else { pal.tile_on_hover },
            ),
            (true, false) => (
                (acc.0, acc.1, acc.2, 195),
                if look.modern { acc } else { pal.tile_on },
            ),
            (false, true) => (
                glass::glass_hover_pill_rgba(look.tok.is_light, acc),
                if look.modern { look.tok.hover } else { pal.tile_hover },
            ),
            (false, false) => (
                look.tile_fill_rgba(),
                if look.modern { look.tok.card2 } else { pal.tile_bg },
            ),
        };
        let ink = if on {
            if look.modern { look.tok.accent_ink } else { pal.on_tile_on }
        } else {
            look.text_col(pal)
        };
        look.fill_box(surf, rect.x, rect.y, rect.w, rect.h, r_tile, rgba, solid);
        if look.modern {
            let bd_rgba = if on {
                (acc.0, acc.1, acc.2, 220)
            } else {
                look.tile_border_rgba()
            };
            look.stroke_box(
                surf,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                r_tile,
                s(1).max(1),
                bd_rgba,
                if on { acc } else { look.tok.border },
            );
        }
        let pad = s(8);
        let isz = s(16);
        draw_net_icon(surf, icon, rect.x + pad, rect.y + pad, isz, ink, pal.light);
        let (asc, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let el = text.elide_right(label, rect.w - pad * 2, 11.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            rect.x + pad,
            rect.y + rect.h - pad - lh + asc,
            rect.x + rect.w - pad,
            &el,
            11.5,
            scale,
            FontRole::UiRegular,
            ink,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_single_button(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &FlyoutPalette,
        look: FlyoutLook,
        right_x: i32,
        y: i32,
        h: i32,
        scale: f32,
        label: &str,
    ) -> PhysRect {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
        let w = (lw + s(44)).max(s(88));
        let rect = PhysRect { x: right_x - w, y, w, h };
        self.paint_button(surf, text, pal, look, rect, label, scale);
        rect
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_two_buttons(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &FlyoutPalette,
        right_x: i32,
        y: i32,
        h: i32,
        scale: f32,
        look: FlyoutLook,
        left_lbl: &str,
        right_lbl: &str,
    ) -> (PhysRect, PhysRect) {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let rw = (text.measure_width(right_lbl, 12.5, scale, FontRole::UiRegular) + s(44)).max(s(84));
        let lw = (text.measure_width(left_lbl, 12.5, scale, FontRole::UiRegular) + s(44)).max(s(84));
        let r_rect = PhysRect { x: right_x - rw, y, w: rw, h };
        let l_rect = PhysRect { x: r_rect.x - s(8) - lw, y, w: lw, h };
        self.paint_button(surf, text, pal, look, l_rect, left_lbl, scale);
        self.paint_button(surf, text, pal, look, r_rect, right_lbl, scale);
        (l_rect, r_rect)
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_button(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &FlyoutPalette,
        look: FlyoutLook,
        rect: PhysRect,
        label: &str,
        scale: f32,
    ) {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let hov = self.hover_xy.is_some_and(|(hx, hy)| rect.contains(hx, hy));
        let r_btn = if look.modern {
            ModernTokens::radius_px(look.tok.r_pill, rect.w, rect.h, scale)
        } else {
            0
        };
        let rgba = if hov {
            glass::glass_pressed_pill_rgba(look.tok.is_light, look.accent_col(pal))
        } else {
            look.tile_fill_rgba()
        };
        let solid = if look.modern {
            if hov { look.tok.hover } else { look.tok.card2 }
        } else {
            pal.btn_bg
        };
        look.fill_box(surf, rect.x, rect.y, rect.w, rect.h, r_btn, rgba, solid);
        if look.modern || hov {
            look.stroke_box(
                surf,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                r_btn,
                if hov && !look.modern { s(2).max(1) } else { s(1).max(1) },
                look.tile_border_rgba(),
                if look.modern {
                    if hov { look.tok.accent } else { look.tok.border_strong }
                } else {
                    pal.btn_hover_border
                },
            );
        }
        let lw = text.measure_width(label, 12.5, scale, FontRole::UiRegular);
        let ty = text.optical_baseline_y(rect.y, rect.h, 12.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            rect.x + (rect.w - lw) / 2,
            ty,
            rect.x + rect.w - s(4),
            label,
            12.5,
            scale,
            FontRole::UiRegular,
            look.text_col(pal),
        );
    }

    /// Physical height the ping card block adds to the footer (separator + margins + card).
    pub fn ping_block_h(scale: f32) -> i32 {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        s(1).max(1) + s(PING_MARGIN) * 2 + Self::ping_card_h(scale)
    }

    fn ping_card_h(scale: f32) -> i32 {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        s(PING_PAD) * 2
            + s(PING_HEAD_H)
            + s(6)
            + s(PING_BADGE_H)
            + s(8)
            + s(PING_ROW_H) * 3
            + s(PING_ROW_GAP) * 2
    }

    /// `true` when `(px, py)` is on the ping card button.
    pub fn ping_button_at(&self, px: i32, py: i32) -> bool {
        self.ping_btn_rect.is_some_and(|r| r.contains(px, py))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_ping_card(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &FlyoutPalette,
        look: FlyoutLook,
        card: &PingCardData,
        top: i32,
        pw: i32,
        border: i32,
        scale: f32,
    ) -> i32 {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let one = s(1).max(1);
        let text_col = look.text_col(pal);
        let dim_col = look.dim_col(pal);
        let acc = look.accent_col(pal);
        let tier_col = |t: Option<Tier>| match t {
            Some(Tier::Good) => pal.good,
            Some(Tier::Fair) => pal.fair,
            Some(Tier::Bad) => pal.bad,
            None => dim_col,
        };
        let sep_x = if look.modern { border + s(12) } else { border };
        let sep_w = if look.modern { pw - border * 2 - s(24) } else { pw - border * 2 };
        look.draw_sep(surf, sep_x, top, sep_w, one, pal);
        let cx = border + s(12);
        let cw = pw - border * 2 - s(24);
        let cy = top + one + s(PING_MARGIN);
        let ch = Self::ping_card_h(scale);
        let r_card = if look.modern {
            ModernTokens::radius_px(look.tok.r_card, cw, ch, scale)
        } else {
            0
        };
        self.ping_card_rect = Some(PhysRect { x: cx, y: cy, w: cw, h: ch });
        look.fill_box(
            surf,
            cx,
            cy,
            cw,
            ch,
            r_card,
            look.card_fill_rgba(),
            if look.modern { look.tok.card2 } else { pal.card_bg },
        );
        look.stroke_box(
            surf,
            cx,
            cy,
            cw,
            ch,
            r_card,
            one,
            look.card_border_rgba(),
            if look.modern { look.tok.border } else { pal.line },
        );
        let pad = s(PING_PAD);
        let ix = cx + pad;
        let iw = cw - pad * 2;

        // Header: link status dot/square + "Ethernet · 1000 Mbps" + Re-ping pill button.
        let hy = cy + pad;
        let hh = s(PING_HEAD_H);
        let bh = s(24);
        let blpx = 12.0;
        let bw = [BTN_FIRST, BTN_AGAIN, BTN_RUNNING]
            .iter()
            .map(|l| text.measure_width(i18n::tr(l), blpx, scale, FontRole::UiBold))
            .max()
            .unwrap_or(0)
            + s(20);
        let brect = PhysRect { x: ix + iw - bw, y: hy + (hh - bh) / 2, w: bw, h: bh };
        let link_sq = s(8).max(4);
        let link_ok = !card.link.starts_with("No ");
        let sq_col = if link_ok { pal.good } else { pal.bad };
        if look.modern {
            modern_ui::fill_rounded_rect(surf, ix, hy + (hh - link_sq) / 2, link_sq, link_sq, link_sq / 2, sq_col);
        } else {
            surf.fill_rect(ix, hy + (hh - link_sq) / 2, link_sq, link_sq, sq_col);
        }
        let lx = ix + link_sq + s(8);
        let disp_link = if card.link == "No default route" {
            i18n::tr("No default route").to_string()
        } else if card.link == "Ethernet" {
            i18n::tr("Ethernet").to_string()
        } else {
            card.link.clone()
        };
        let link_txt = text.elide_right(&disp_link, brect.x - s(8) - lx, 12.5, scale, FontRole::UiBold);
        let link_ty = text.optical_baseline_y(hy, hh, 12.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            lx,
            link_ty,
            brect.x - s(4),
            &link_txt,
            12.5,
            scale,
            FontRole::UiBold,
            text_col,
        );

        let hov = self.hover_xy.is_some_and(|(x, y)| brect.contains(x, y));
        // Dragged off the button: drawn released (and the release does nothing).
        let down = self.ping_pressed && hov;
        let r_btn = if look.modern {
            ModernTokens::radius_px(look.tok.r_pill, brect.w, brect.h, scale)
        } else {
            0
        };
        let (bbg, bbd, bfg, b_rgba, bd_rgba) = if card.running {
            (
                if look.modern { look.tok.card } else { pal.card_bg },
                if look.modern { look.tok.border } else { pal.line },
                dim_col,
                look.subtile_fill_rgba(),
                look.card_border_rgba(),
            )
        } else if down {
            (
                acc,
                acc,
                if look.modern { look.tok.accent_ink } else { theme::contrast_ink(pal.accent) },
                (acc.0, acc.1, acc.2, 235),
                (acc.0, acc.1, acc.2, 240),
            )
        } else if hov {
            (
                if look.modern { look.tok.hover } else { pal.btn_bg },
                acc,
                text_col,
                glass::glass_hover_pill_rgba(look.tok.is_light, acc),
                (acc.0, acc.1, acc.2, 200),
            )
        } else {
            (
                if look.modern { look.tok.card } else { pal.btn_bg },
                if look.modern { look.tok.border_strong } else { pal.btn_hover_border },
                text_col,
                look.tile_fill_rgba(),
                look.tile_border_rgba(),
            )
        };
        look.fill_box(surf, brect.x, brect.y, brect.w, brect.h, r_btn, b_rgba, bbg);
        look.stroke_box(surf, brect.x, brect.y, brect.w, brect.h, r_btn, one, bd_rgba, bbd);
        let btn_tr = i18n::tr(card.button);
        let btw = text.measure_width(btn_tr, blpx, scale, FontRole::UiBold);
        let off = if down { one } else { 0 };
        let btn_ty = text.optical_baseline_y(brect.y, brect.h, blpx, scale, FontRole::UiBold) + off;
        surf.draw_text(
            text,
            brect.x + (brect.w - btw) / 2,
            btn_ty,
            brect.x + brect.w - s(2),
            btn_tr,
            blpx,
            scale,
            FontRole::UiBold,
            bfg,
        );
        self.ping_btn_rect = Some(brect);
        self.hits.push(HitRegion { rect: brect, target: HitTarget::PingAll });

        // Jitter / loss badge from the primary ICMP probe.
        let by = hy + hh + s(6);
        let bdh = s(PING_BADGE_H);
        let blab = 11.5;
        let (btxt, bcol) = match &card.summary {
            Some((t, tier)) => (t.as_str(), tier_col(Some(*tier))),
            None => (i18n::tr("Jitter … · probing"), dim_col),
        };
        let btw = text.measure_width(btxt, blab, scale, FontRole::UiBold).min(iw - s(12));
        let bw_badge = btw + s(16);
        let r_badge = if look.modern {
            ModernTokens::radius_px(6, bw_badge, bdh, scale)
        } else {
            0
        };
        look.fill_box(
            surf,
            ix,
            by,
            bw_badge,
            bdh,
            r_badge,
            look.subtile_fill_rgba(),
            if look.modern { look.tok.card } else { pal.bg },
        );
        if look.modern {
            let bar_w = s(3).max(2);
            let bar_h = (bdh - s(6)).max(6);
            modern_ui::fill_rounded_rect(surf, ix + s(4), by + (bdh - bar_h) / 2, bar_w, bar_h, bar_w / 2, bcol);
        } else {
            surf.fill_rect(ix, by, s(3).max(2), bdh, bcol);
        }
        let b_ty = text.optical_baseline_y(by, bdh, blab, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            ix + s(11),
            b_ty,
            ix + iw,
            btxt,
            blab,
            scale,
            FontRole::UiBold,
            bcol,
        );
        let via = i18n::tr("via DNS 1.1.1.1");
        let vlab = 11.0;
        let vw = text.measure_width(via, vlab, scale, FontRole::UiRegular);
        if btw + s(26) + vw <= iw {
            let v_ty = text.optical_baseline_y(by, bdh, vlab, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                ix + iw - vw,
                v_ty,
                ix + iw,
                via,
                vlab,
                scale,
                FontRole::UiRegular,
                dim_col,
            );
        }

        // 2 x 3 grid: short ICMP names left, wider column for the regional names right.
        let gy = by + bdh + s(8);
        let col_gap = s(6);
        let rh = s(PING_ROW_H);
        let dot = s(8).max(5);
        let glpx = 12.0;
        // Split from the label widths plus a fixed reference value, so the columns never
        // shift between refreshes; spare room is shared evenly.
        let avail = iw - col_gap;
        let ref_val = text.measure_width("999 ms", glpx, scale, FontRole::UiBold);
        let need = |text: &mut TextEngine, col: usize| {
            card.rows
                .iter()
                .skip(col)
                .step_by(2)
                .map(|r| text.measure_width(&i18n::tr_dyn(&r.label), glpx, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0)
                + ref_val
                + dot
                + s(22)
        };
        let (need_l, need_r) = (need(text, 0), need(text, 1));
        let left_w = if need_l + need_r <= avail {
            need_l + (avail - need_l - need_r) / 2
        } else {
            avail * need_l / (need_l + need_r).max(1)
        };
        let right_w = avail - left_w;
        let name_ty_off = text.optical_baseline_y(0, rh, glpx, scale, FontRole::UiRegular);
        let val_ty_off = text.optical_baseline_y(0, rh, glpx, scale, FontRole::UiBold);
        for (i, row) in card.rows.iter().enumerate().take(6) {
            let col = (i % 2) as i32;
            let r = (i / 2) as i32;
            let x = if col == 0 { ix } else { ix + left_w + col_gap };
            let col_w = if col == 0 { left_w } else { right_w };
            let y = gy + r * (rh + s(PING_ROW_GAP));
            let r_tile = if look.modern {
                ModernTokens::radius_px(8, col_w, rh, scale)
            } else {
                0
            };
            look.fill_box(
                surf,
                x,
                y,
                col_w,
                rh,
                r_tile,
                look.subtile_fill_rgba(),
                if look.modern { look.tok.card } else { pal.bg },
            );
            if look.modern {
                look.stroke_box(
                    surf,
                    x,
                    y,
                    col_w,
                    rh,
                    r_tile,
                    one,
                    (255, 255, 255, if look.tok.is_light { 72 } else { 20 }),
                    look.tok.border,
                );
            }
            let c = tier_col(row.tier);
            if look.modern {
                modern_ui::fill_rounded_rect(surf, x + s(6), y + (rh - dot) / 2, dot, dot, dot / 2, c);
            } else {
                draw_dot(surf, x + s(6), y + (rh - dot) / 2, dot, c);
            }
            let vw = text.measure_width(&row.value, glpx, scale, FontRole::UiBold);
            let vx = x + col_w - s(6) - vw;
            surf.draw_text(
                text,
                vx,
                y + val_ty_off,
                x + col_w,
                &row.value,
                glpx,
                scale,
                FontRole::UiBold,
                c,
            );
            let nx = x + s(6) + dot + s(6);
            let name = text.elide_right(&i18n::tr_dyn(&row.label), (vx - s(4) - nx).max(s(20)), glpx, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                nx,
                y + name_ty_off,
                vx - s(2),
                &name,
                glpx,
                scale,
                FontRole::UiRegular,
                text_col,
            );
        }
        top + Self::ping_block_h(scale)
    }

    pub fn cursor_at(&self, px: i32, py: i32) -> CursorKind {
        if self.scrollbar.is_some_and(|sb| sb.hit_track(px, py)) {
            return CursorKind::Pointer;
        }
        for hr in &self.hits {
            if hr.rect.contains(px, py) {
                return match hr.target {
                    HitTarget::PasswordEntry => CursorKind::Text,
                    _ => CursorKind::Pointer,
                };
            }
        }
        CursorKind::Arrow
    }

    pub fn right_click_at(&self, state: &NetState, px: i32, py: i32) -> Option<RightClickTarget> {
        if self.wifi_tile_rect.is_some_and(|r| r.contains(px, py)) {
            return Some(RightClickTarget::Tile { page: "wifi".into() });
        }
        if self.airplane_tile_rect.is_some_and(|r| r.contains(px, py)) {
            return Some(RightClickTarget::Tile {
                page: "airplane".into(),
            });
        }
        for row in &self.row_snaps {
            if row.rect.contains(px, py) {
                if let Some(ssid) = row.id.strip_prefix("wifi:") {
                    if let Some(ap) = state.aps.iter().find(|a| a.ssid == ssid) {
                        return Some(RightClickTarget::WifiRow {
                            ssid: ap.ssid.clone(),
                            known: ap.known,
                            autoconnect: ap.autoconnect,
                        });
                    }
                }
            }
        }
        None
    }

    pub fn on_scrollbar_press(&mut self, px: i32, py: i32) -> bool {
        let Some(sb) = self.scrollbar else {
            return false;
        };
        if let Some((grab, jumped)) = sb.on_press(px, py) {
            if let Some(ns) = jumped {
                self.scroll_px = ns.clamp(0, self.max_scroll_px);
            }
            self.dragging_scrollbar = Some(grab);
            return true;
        }
        false
    }

    pub fn on_scrollbar_drag(&mut self, py: i32) -> bool {
        let (Some(sb), Some(grab)) = (self.scrollbar, self.dragging_scrollbar) else {
            return false;
        };
        let next = sb.drag_scroll(py, grab).clamp(0, self.max_scroll_px);
        if next != self.scroll_px {
            self.scroll_px = next;
            true
        } else {
            false
        }
    }

    pub fn on_scrollbar_release(&mut self) -> bool {
        self.dragging_scrollbar.take().is_some()
    }

    pub fn scroll_step(&mut self, dir: i32, scale: f32) -> bool {
        if self.max_scroll_px <= 0 {
            return false;
        }
        let step = (48.0 * scale).round() as i32;
        let next = (self.scroll_px + dir * step).clamp(0, self.max_scroll_px);
        if next != self.scroll_px {
            self.scroll_px = next;
            true
        } else {
            false
        }
    }

    /// Handle a left click at `(px, py)`. Returns `(changed_ui, optional_action, should_close)`.
    pub fn handle_click(
        &mut self,
        state: &mut NetState,
        px: i32,
        py: i32,
    ) -> (bool, Option<NetAction>, bool) {
        let hit = self
            .hits
            .iter()
            .find(|h| h.rect.contains(px, py))
            .map(|h| h.target.clone());
        let Some(target) = hit else {
            return (false, None, false);
        };
        match target {
            HitTarget::Row(rid) => {
                if self.selected.as_deref() == Some(rid.as_str()) {
                    return (false, None, false);
                }
                self.selected = Some(rid);
                self.confirm = None;
                self.ask_password = None;
                self.clear_secrets();
                self.pending_autoconnect = true;
                state.error.clear();
                (true, None, false)
            }
            HitTarget::RowAutoconnect(ssid) => {
                if let Some(ap) = state.aps.iter().find(|a| a.ssid == ssid) {
                    if ap.known {
                        let next = !ap.autoconnect;
                        return (
                            true,
                            Some(NetAction::WifiSetAutoconnect {
                                ssid,
                                enabled: next,
                            }),
                            false,
                        );
                    }
                }
                self.pending_autoconnect = !self.pending_autoconnect;
                (true, None, false)
            }
            HitTarget::RowConnect(rid) => {
                if let Some(iface) = rid.strip_prefix("eth:") {
                    self.confirm = None;
                    return (true, Some(NetAction::ConnectDevice { iface: iface.into() }), false);
                }
                if let Some(ssid) = rid.strip_prefix("wifi:") {
                    if let Some(ap) = state.aps.iter().find(|a| a.ssid == ssid).cloned() {
                        if ap.secure && !ap.known {
                            self.ask_password = Some(ap.ssid);
                            self.clear_secrets();
                            return (true, None, false);
                        } else if ap.known {
                            return (
                                true,
                                Some(NetAction::WifiConnect {
                                    ssid: ap.ssid,
                                    autoconnect: ap.autoconnect,
                                }),
                                false,
                            );
                        } else {
                            return (
                                true,
                                Some(NetAction::WifiConnectNew {
                                    ssid: ap.ssid,
                                    secret: None,
                                    autoconnect: self.pending_autoconnect,
                                }),
                                false,
                            );
                        }
                    }
                }
                (false, None, false)
            }
            HitTarget::RowDisconnect(rid) => {
                let iface = if let Some(i) = rid.strip_prefix("eth:") {
                    Some(i.to_string())
                } else if let Some(ssid) = rid.strip_prefix("wifi:") {
                    state.aps.iter().find(|a| a.ssid == ssid).map(|a| a.device.clone())
                } else {
                    None
                };
                let Some(iface) = iface else {
                    return (false, None, false);
                };
                if state.active_devices().len() <= 1 {
                    self.confirm = Some((
                        LAST_ONE_WARNING.to_string(),
                        ConfirmAction::DisconnectDevice(iface),
                    ));
                    return (true, None, false);
                }
                (true, Some(NetAction::DisconnectDevice { iface }), false)
            }
            HitTarget::RowForget(ssid) => {
                let is_active = state.aps.iter().any(|a| a.ssid == ssid && a.active);
                if is_active && state.active_devices().len() <= 1 {
                    self.confirm = Some((
                        LAST_ONE_WARNING.to_string(),
                        ConfirmAction::WifiForget(ssid),
                    ));
                    return (true, None, false);
                }
                (true, Some(NetAction::WifiForget { ssid }), false)
            }
            HitTarget::ConfirmYes => {
                let act = self.confirm.take().map(|(_, a)| match a {
                    ConfirmAction::DisconnectDevice(iface) => NetAction::DisconnectDevice { iface },
                    ConfirmAction::WifiForget(ssid) => NetAction::WifiForget { ssid },
                    ConfirmAction::WifiOff => NetAction::SetWifi { on: false },
                    ConfirmAction::AirplaneOn => NetAction::SetAirplane { on: true },
                });
                (true, act, false)
            }
            HitTarget::ConfirmNo | HitTarget::PasswordCancel => {
                self.confirm = None;
                self.ask_password = None;
                self.clear_secrets();
                (true, None, false)
            }
            HitTarget::PasswordEntry => (false, None, false),
            // Fires on the button release in the UI loop, never on the press.
            HitTarget::PingAll => (false, None, false),
            HitTarget::PasswordEye => {
                self.password_visible = !self.password_visible;
                (true, None, false)
            }
            HitTarget::PasswordNext(ssid) => {
                if self.password.char_len() < 8 {
                    state.error = i18n::tr("Network security key must be at least 8 characters.").into();
                    return (true, None, false);
                }
                let secret = SecretString::from_string(self.password.take_into_string());
                self.password_cursor = 0;
                self.password_visible = false;
                self.ask_password = None;
                state.error.clear();
                (
                    true,
                    Some(NetAction::WifiConnectNew {
                        ssid,
                        secret: Some(secret),
                        autoconnect: self.pending_autoconnect,
                    }),
                    false,
                )
            }
            HitTarget::VpnButton { uuid, name, active } => (
                true,
                Some(NetAction::VpnToggle {
                    uuid,
                    name,
                    connect: !active,
                }),
                false,
            ),
            HitTarget::SettingsLink => (
                true,
                Some(NetAction::OpenSettings {
                    page: "status".into(),
                }),
                true,
            ),
            HitTarget::TileWifi => {
                self.selected = None;
                self.ask_password = None;
                self.clear_secrets();
                let next_on = !state.wifi_on;
                if !next_on && state.wifi_carries_all() && state.active_devices().len() <= 1 {
                    self.confirm = Some((LAST_ONE_WARNING.to_string(), ConfirmAction::WifiOff));
                    return (true, None, false);
                }
                (true, Some(NetAction::SetWifi { on: next_on }), false)
            }
            HitTarget::TileAirplane => {
                self.selected = None;
                self.ask_password = None;
                self.clear_secrets();
                let next_on = !state.airplane;
                if next_on && state.wifi_carries_all() && state.active_devices().len() <= 1 {
                    self.confirm = Some((LAST_ONE_WARNING.to_string(), ConfirmAction::AirplaneOn));
                    return (true, None, false);
                }
                (true, Some(NetAction::SetAirplane { on: next_on }), false)
            }
        }
    }

    /// Handle a keyboard press while flyout is open. Returns `(need_repaint, optional_action, close_flyout)`.
    pub fn handle_key(
        &mut self,
        state: &mut NetState,
        keysym: u32,
        ctrl: bool,
    ) -> (bool, Option<NetAction>, bool) {
        if keysym == XK_ESCAPE {
            if self.confirm.is_some() || self.ask_password.is_some() {
                self.confirm = None;
                self.ask_password = None;
                self.clear_secrets();
                return (true, None, false);
            }
            return (false, None, true);
        }

        // Inline password input active
        if let Some(ssid) = self.ask_password.clone() {
            if keysym == XK_RETURN {
                if self.password.char_len() < 8 {
                    state.error = i18n::tr("Network security key must be at least 8 characters.").into();
                    return (true, None, false);
                }
                let secret = SecretString::from_string(self.password.take_into_string());
                self.password_cursor = 0;
                self.password_visible = false;
                self.ask_password = None;
                state.error.clear();
                return (
                    true,
                    Some(NetAction::WifiConnectNew {
                        ssid,
                        secret: Some(secret),
                        autoconnect: self.pending_autoconnect,
                    }),
                    false,
                );
            }
            if ctrl && (keysym == b'u' as u32 || keysym == b'U' as u32) {
                self.password.clear();
                self.password_cursor = 0;
                return (true, None, false);
            }
            if keysym == XK_BACKSPACE {
                if self.password_cursor > 0 {
                    self.password_cursor -= 1;
                    self.password.remove_char_at(self.password_cursor);
                    return (true, None, false);
                }
                return (false, None, false);
            }
            if keysym == XK_DELETE {
                if self.password_cursor < self.password.char_len() {
                    self.password.remove_char_at(self.password_cursor);
                    return (true, None, false);
                }
                return (false, None, false);
            }
            if keysym == XK_LEFT {
                self.password_cursor = self.password_cursor.saturating_sub(1);
                return (true, None, false);
            }
            if keysym == XK_RIGHT {
                self.password_cursor = (self.password_cursor + 1).min(self.password.char_len());
                return (true, None, false);
            }
            if keysym == XK_HOME {
                self.password_cursor = 0;
                return (true, None, false);
            }
            if keysym == XK_END {
                self.password_cursor = self.password.char_len();
                return (true, None, false);
            }
            if !ctrl && (0x20..=0x7e).contains(&keysym) && self.password.char_len() < 63 {
                if let Some(ch) = char::from_u32(keysym) {
                    self.password.insert_char_at(self.password_cursor, ch);
                    self.password_cursor += 1;
                    return (true, None, false);
                }
            }
            return (false, None, false);
        }

        // Row keyboard navigation (Up / Down)
        if keysym == XK_UP || keysym == XK_DOWN {
            let mut ids: Vec<String> = state
                .shown_ethernet()
                .iter()
                .map(|d| format!("eth:{}", d.iface))
                .collect();
            if state.wifi_hw && state.wifi_on {
                for ap in &state.aps {
                    ids.push(format!("wifi:{}", ap.ssid));
                }
            }
            if ids.is_empty() {
                return (false, None, false);
            }
            let cur_idx = self
                .selected
                .as_deref()
                .and_then(|s| ids.iter().position(|x| x == s));
            let next_idx = match (cur_idx, keysym == XK_DOWN) {
                (None, true) => 0,
                (None, false) => ids.len() - 1,
                (Some(i), true) => (i + 1) % ids.len(),
                (Some(i), false) => (i + ids.len() - 1) % ids.len(),
            };
            self.selected = Some(ids[next_idx].clone());
            self.confirm = None;
            return (true, None, false);
        }

        (false, None, false)
    }

    pub fn state_json(&self, win_x: i32, win_y: i32) -> Value {
        let rows: Vec<Value> = self
            .row_snaps
            .iter()
            .map(|r| {
                let mut btns = serde_json::Map::new();
                for (name, rect) in &r.buttons {
                    btns.insert(name.clone(), rect.to_json(win_x, win_y));
                }
                json!({
                    "id": r.id,
                    "title": r.title,
                    "sub": r.sub,
                    "selected": r.selected,
                    "rect": r.rect.to_json(win_x, win_y),
                    "buttons": btns,
                    "autoconnect_rect": r.autoconnect_rect.map(|ar| ar.to_json(win_x, win_y)),
                })
            })
            .collect();
        let vpns: Vec<Value> = self
            .vpn_snaps
            .iter()
            .map(|v| {
                json!({
                    "name": v.name,
                    "active": v.active,
                    "rect": v.rect.to_json(win_x, win_y),
                    "button": v.button_rect.to_json(win_x, win_y),
                })
            })
            .collect();
        json!({
            "selected": self.selected,
            "asking": self.confirm.is_some(),
            "ask_password": self.ask_password,
            "password_len": self.password.char_len(),
            "password_visible": self.password_visible,
            "scroll_px": self.scroll_px,
            "max_scroll_px": self.max_scroll_px,
            "rows": rows,
            "vpns": vpns,
            "password_rect": self.password_rect.map(|r| r.to_json(win_x, win_y)),
            "password_eye_rect": self.password_eye_rect.map(|r| r.to_json(win_x, win_y)),
            "link_rect": self.link_rect.map(|r| r.to_json(win_x, win_y)),
            "wifi_tile_rect": self.wifi_tile_rect.map(|r| r.to_json(win_x, win_y)),
            "airplane_tile_rect": self.airplane_tile_rect.map(|r| r.to_json(win_x, win_y)),
            "ping_card_rect": self.ping_card_rect.map(|r| r.to_json(win_x, win_y)),
            "ping_button_rect": self.ping_btn_rect.map(|r| r.to_json(win_x, win_y)),
            "ping_pressed": self.ping_pressed,
        })
    }
}

/// Hard-pixel filled disc (no anti-aliasing, matches the hard-pixel UI text).
fn draw_dot(surf: &mut ShmSurface, x: i32, y: i32, d: i32, col: (u8, u8, u8)) {
    let r = d as f32 / 2.0;
    for row in 0..d {
        let dy = row as f32 + 0.5 - r;
        let half = (r * r - dy * dy).max(0.0).sqrt();
        let x0 = (r - half).round() as i32;
        let x1 = (r + half).round() as i32;
        if x1 > x0 {
            surf.fill_rect(x + x0, y + row, x1 - x0, 1, col);
        }
    }
}
