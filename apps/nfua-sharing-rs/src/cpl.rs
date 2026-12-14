//! Modern NFUA Settings UI for Network & Folder Sharing (`--advanced [shares|list|all]`).
//!
//! Replaces the legacy Control Panel breadcrumb + radio-button accordion with
//! crisp surface cards (`rx=8`), live status pills, modern pill toggle switches,
//! and an always-visible interactive Shared Folders card.

use crate::dbus_client::{self, FirewallState, SaveOutcome, SaveStep, ServiceState};
use crate::dialogs::{self, MsgKind, UiCtx};
use crate::icons;
use crate::shares::{self, Conf, Share, UnitStates};
use crate::theme_pal::{px, Palette};
use crate::widgets::{
    self, BannerKind, ButtonStyle, PillTone, Rect, XK_PAGE_DOWN, XK_PAGE_UP,
};
use nfua_common_rs::cli::{self, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::ThemeTarget;
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, PropMode};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchState {
    pub discovery: bool,
    pub filesharing: bool,
    pub public: bool,
    pub protected: bool,
}

impl SwitchState {
    pub fn as_json(self) -> Value {
        json!({
            "discovery": self.discovery,
            "filesharing": self.filesharing,
            "public": self.public,
            "protected": self.protected,
        })
    }
}

pub(crate) fn security_policy_copy(uk: bool) -> (&'static str, &'static str, &'static str) {
    if uk {
        (
            "Приватні підмережі та підпис SMB",
            "Samba обмежує підключення приватними IP-діапазонами через hosts allow; ізоляція публічних мереж також залежить від активного профілю брандмауера. Обов'язковий підпис SMB 2/3 тут не вмикається — діють типові параметри smb.conf.",
            "Приватні IP · Типовий підпис",
        )
    } else {
        (
            i18n::tr("Private subnets & SMB signing"),
            i18n::tr("Samba restricts connections to private IP ranges via hosts allow; Public network blocking also depends on an active firewall profile. Mandatory SMB 2/3 signing is not enforced here — smb.conf defaults apply."),
            i18n::tr("Private IPs · Default signing"),
        )
    }
}

pub(crate) fn file_sharing_copy(uk: bool) -> &'static str {
    if uk {
        "Запускати сервер Samba (smbd) з обмеженням hosts allow до приватних IP-діапазонів і оновлювати правила брандмауера для профілю Private під час збереження."
    } else {
        i18n::tr("Run the Samba server (smbd) restricted to private IP ranges via hosts allow and update Private-profile firewall rules when saved.")
    }
}

/// Build the ordered save step plan for applying sharing toggle changes.
pub fn build_save_plan(
    wanted: SwitchState,
    initial: SwitchState,
    fw_allowed: Option<bool>,
) -> Vec<SaveStep> {
    let mut steps = Vec::new();
    if wanted.protected != initial.protected {
        if wanted.protected {
            steps.push(SaveStep::UserGuests(false));
            steps.push(SaveStep::RootBool("SetPasswordProtected", true));
        } else {
            steps.push(SaveStep::RootBool("SetPasswordProtected", false));
            steps.push(SaveStep::UserGuests(true));
        }
    }
    if wanted.public != initial.public {
        steps.push(SaveStep::UserPublic(wanted.public));
    }
    if wanted.filesharing != initial.filesharing {
        steps.push(SaveStep::RootBool("SetFileSharing", wanted.filesharing));
        if Some(wanted.filesharing) != fw_allowed {
            steps.push(SaveStep::FirewallFileSharing(wanted.filesharing));
        }
    }
    if wanted.discovery != initial.discovery {
        steps.push(SaveStep::RootBool("SetDiscovery", wanted.discovery));
        steps.push(SaveStep::FirewallDiscovery(wanted.discovery));
    }
    steps
}

/// Determine a clean human-readable access badge (`Read-only` vs `Read & Write`).
pub(crate) fn share_access_badge(sh: &Share) -> (&'static str, bool) {
    let me_sid = shares::sid_of_me();
    let others: Vec<char> = sh
        .acl
        .iter()
        .filter(|(sid, ch)| sid != &me_sid && matches!(ch, 'R' | 'F'))
        .map(|(_, ch)| *ch)
        .collect();
    if !others.is_empty() {
        if others.contains(&'F') {
            ("Read & Write", true)
        } else {
            ("Read-only", false)
        }
    } else if sh.acl.iter().any(|(_, ch)| *ch == 'F') {
        ("Read & Write", true)
    } else {
        ("Read-only", false)
    }
}

/// The folder a picker printed: raw bytes (non-UTF-8 names survive), only the line ending
/// stripped (a folder name may really end with a space), and it must be a directory.
pub(crate) fn picked_dir(stdout: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let first = stdout.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let line = first.strip_suffix(b"\r").unwrap_or(first);
    if line.is_empty() {
        return None;
    }
    let p = PathBuf::from(std::ffi::OsStr::from_bytes(line));
    (p.is_absolute() && p.is_dir()).then_some(p)
}

/// Open a native folder picker (`nfua-filedialog --folder` -> `zenity` -> `kdialog`).
/// Blocks until the picker closes: call it on a worker thread, never on the X11 loop.
fn pick_folder_to_share() -> Option<PathBuf> {
    let home = shares::home_path();
    let dir_str = home.to_string_lossy().into_owned();
    let title = i18n::tr("Choose a folder to share");

    if let Ok(out) = Command::new("nfua-filedialog")
        .args([
            "--folder",
            "--title",
            title,
            "--dir",
            &dir_str,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Some(p) = picked_dir(&out.stdout) {
                return Some(p);
            }
        }
        return None;
    }

    let with_slash = if dir_str.ends_with('/') {
        dir_str.clone()
    } else {
        format!("{dir_str}/")
    };
    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--directory",
            &format!("--title={title}"),
            &format!("--filename={with_slash}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Some(p) = picked_dir(&out.stdout) {
                return Some(p);
            }
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--getexistingdirectory",
            &dir_str,
            "--title",
            title,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Some(p) = picked_dir(&out.stdout) {
                return Some(p);
            }
        }
    }
    None
}

#[derive(Default)]
pub(crate) struct CplState {
    pub conf: Option<Conf>,
    pub units: UnitStates,
    pub gate: Option<String>,
    pub svc_ok: bool,
    pub svc: Option<ServiceState>,
    pub fw_state: Option<FirewallState>,
    pub shares: Vec<Share>,
    pub host: String,
    pub addrs: Vec<String>,
    pub initial: Option<SwitchState>,
    pub wanted: Option<SwitchState>,
    pub fw_errors: Vec<String>,
    pub busy: bool,
    pub copy_host_until: Option<Instant>,
    pub copy_share_until: Option<(usize, Instant)>,
}

impl CplState {
    fn reload(&mut self) {
        let conf = Conf::load(None);
        let units = shares::unit_states();
        let gate = shares::write_gate();
        let svc_ok = shares::service_installed() || shares::env_opt("BUS_ADDRESS").is_some();
        let svc = if svc_ok {
            dbus_client::get_service_state()
        } else {
            None
        };
        let all_shares = shares::read_shares(&conf);
        let pub_rp = std::fs::canonicalize(shares::public_dir())
            .unwrap_or_else(|_| shares::public_dir());
        let has_public = all_shares.iter().any(|s| {
            let sp = PathBuf::from(&s.path);
            std::fs::canonicalize(&sp).unwrap_or(sp) == pub_rp
        });
        let init = SwitchState {
            discovery: units.wsdd.active,
            filesharing: units.smbd.active,
            public: has_public,
            protected: conf.password_protected(),
        };
        let fw_state = dbus_client::get_firewall_state();
        self.conf = Some(conf);
        self.units = units;
        self.gate = gate;
        self.svc_ok = svc_ok;
        self.svc = svc;
        self.fw_state = Some(fw_state);
        self.shares = all_shares;
        self.host = shares::hostname();
        self.addrs = shares::addresses();
        self.initial = Some(init);
        self.wanted = Some(init);
    }

    fn is_dirty(&self) -> bool {
        self.wanted != self.initial
    }

    fn needs_root_shield(&self) -> bool {
        let (Some(w), Some(i)) = (self.wanted, self.initial) else {
            return false;
        };
        let fw_allowed = self.fw_state.as_ref().and_then(FirewallState::allowed_opt);
        build_save_plan(w, i, fw_allowed)
            .iter()
            .any(|s| matches!(s, SaveStep::RootBool(..) | SaveStep::FirewallFileSharing(..) | SaveStep::FirewallDiscovery(..)))
    }

    fn root_allowed(&self) -> bool {
        self.gate.is_none() && self.svc_ok && !self.busy
    }

    fn discovery_enabled(&self) -> bool {
        self.root_allowed() && self.units.wsdd.installed
    }

    fn filesharing_enabled(&self) -> bool {
        self.root_allowed() && self.units.smbd.installed
    }

    fn protected_enabled(&self) -> bool {
        self.root_allowed()
    }

    fn public_enabled(&self) -> bool {
        let us_ok = self
            .conf
            .as_ref()
            .map(|c| shares::usershare_dir_state(c) == "ok")
            .unwrap_or(false);
        self.gate.is_none() && !self.busy && us_ok && shares::public_dir().is_dir()
    }

    fn password_note(&self) -> (String, &'static str) {
        let user = shares::me();
        match &self.svc {
            None => (
                dialogs::tr_tpl(
                    "Network password for {0}: unknown (system helper not installed).",
                    "Мережевий пароль для {0}: невідомо (системний помічник не встановлено).",
                )
                .replace("{0}", &user),
                i18n::tr("Set password..."),
            ),
            Some(s) => match s.has_password {
                None => (
                    dialogs::tr_tpl(
                        "Network password for {0}: unknown (Samba not installed).",
                        "Мережевий пароль для {0}: невідомо (Samba не встановлено).",
                    )
                    .replace("{0}", &user),
                    i18n::tr("Set password..."),
                ),
                Some(true) => (
                    dialogs::tr_tpl(
                        "Network password for {0}: configured (other PCs sign in as {0}).",
                        "Мережевий пароль для {0}: налаштовано (інші ПК входять як {0}).",
                    )
                    .replace("{0}", &user),
                    i18n::tr("Change password..."),
                ),
                Some(false) => (
                    dialogs::tr_tpl(
                        "Network password for {0}: not set yet.",
                        "Мережевий пароль для {0}: ще не задано.",
                    )
                    .replace("{0}", &user),
                    i18n::tr("Set password..."),
                ),
            },
        }
    }

    fn banners(&self) -> Vec<(BannerKind, String)> {
        let mut out = Vec::new();
        if !self.units.smbd.installed {
            out.push((
                BannerKind::Info,
                i18n::tr("Samba (smbd) isn't installed: install the 'samba' package to enable file sharing.")
                    .to_string(),
            ));
        }
        if !self.units.wsdd.installed {
            out.push((
                BannerKind::Info,
                i18n::tr("wsdd-server isn't installed: install 'wsdd-server' to enable automatic network discovery.")
                    .to_string(),
            ));
        }
        if !self.svc_ok {
            out.push((
                BannerKind::Info,
                i18n::tr("The sharing system helper isn't installed, so administrator toggles are disabled.")
                    .to_string(),
            ));
        }
        if let Some(ref c) = self.conf {
            let st = shares::usershare_dir_state(c);
            if st != "ok" {
                out.push((
                    BannerKind::Info,
                    dialogs::tr_text(shares::usershare_problem_text(st)).into_owned(),
                ));
            }
        }
        if let Some(ref g) = self.gate {
            out.push((BannerKind::Info, dialogs::tr_text(g).into_owned()));
        }
        if !self.fw_errors.is_empty() {
            let errs = self.fw_errors.join(" ");
            let msg = dialogs::tr_tpl(
                "Sharing settings were saved, but the firewall wasn't updated: {0} \
                 Allow File and Printer Sharing in NFUA Firewall so other PCs can connect.",
                "Параметри спільного доступу збережено, але брандмауер не оновлено: {0} \
                 Дозвольте «Спільний доступ до файлів і принтерів» у Брандмауері NFUA, щоб інші ПК могли підключатися.",
            )
            .replace("{0}", &errs);
            out.push((BannerKind::Warn, msg));
        }
        out
    }

    fn status_map(&self, ctx: &UiCtx) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert("busy".into(), json!(self.busy));
        if let Some(w) = self.wanted {
            m.insert("wanted".into(), w.as_json());
        }
        if let Some(i) = self.initial {
            m.insert("initial".into(), i.as_json());
        }
        m.insert(
            "firewall".into(),
            json!(self
                .fw_state
                .as_ref()
                .map(|f| f.as_status_str())
                .unwrap_or("unknown")),
        );
        m.insert("firewall_errors".into(), json!(self.fw_errors));
        let eff_mode = if ctx.palette().light { "light" } else { "dark" };
        m.insert("theme".into(), json!(eff_mode));
        m.insert("theme_which".into(), json!(ThemeTarget::Apps.as_str()));
        m
    }
}

#[derive(Default, Clone)]
pub(crate) struct ShareRowHit {
    pub idx: usize,
    pub row_rect: Rect,
    pub copy_btn: Rect,
    pub adv_btn: Rect,
    pub stop_btn: Rect,
}

#[derive(Default, Clone)]
pub(crate) struct CplHit {
    pub refresh_btn: Rect,
    pub copy_host_btn: Rect,
    pub toggle_disc: Rect,
    pub toggle_fs: Rect,
    pub toggle_prot: Rect,
    pub toggle_pub: Rect,
    pub pw_btn: Rect,
    pub add_share_btn: Rect,
    pub share_rows: Vec<ShareRowHit>,
    pub save_btn: Rect,
    pub cancel_btn: Rect,
    pub scroll_track: Rect,
    pub scroll_thumb: Option<Rect>,
    pub content_h: i32,
    pub viewport_h: i32,
    pub shares_sec_y: i32,
}

fn toggle_label_width(text: &mut TextEngine, scale: f32) -> i32 {
    let on_w = widgets::text_width(text, i18n::tr("On"), 11.5, scale, FontRole::UiBold);
    let off_w = widgets::text_width(text, i18n::tr("Off"), 11.5, scale, FontRole::UiBold);
    on_w.max(off_w).max(px(28, scale))
}

fn format_shared_folders_count(n: usize) -> String {
    if n == 1 {
        return i18n::tr("1 Shared Folder").to_string();
    }
    if i18n::current_locale() == "uk" {
        let m10 = n % 10;
        let m100 = n % 100;
        let noun = if m10 == 1 && m100 != 11 {
            "спільна тека"
        } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
            "спільні теки"
        } else {
            "спільних тек"
        };
        format!("{n} {noun}")
    } else {
        dialogs::tr_tpl("{0} Shared Folders", "{0} спільних тек").replace("{0}", &n.to_string())
    }
}

/// Draw a modern Settings toggle row inside a card; returns `(row_height, toggle_hit_rect)`.
#[allow(clippy::too_many_arguments)]
fn draw_toggle_setting_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    title: &str,
    badge: Option<(&str, PillTone)>,
    desc: &str,
    on: bool,
    enabled: bool,
    mx: i32,
    my: i32,
    scale: f32,
    pal: &Palette,
    clip_top: i32,
    clip_bot: i32,
) -> (i32, Rect) {
    let pad_x = px(16, scale);
    let pad_y = px(12, scale);
    let sw_w = px(42, scale);
    let sw_h = px(22, scale);
    let lbl_w = toggle_label_width(text, scale);
    let right_w = lbl_w + px(10, scale) + sw_w;
    let text_w = (w - pad_x * 2 - right_w - px(16, scale)).max(px(140, scale));

    let (_, title_lh) = widgets::line_metrics(text, 13.0, scale, FontRole::UiBold);
    let desc_h = widgets::measure_wrapped_height(text, text_w, desc, 11.5, scale, FontRole::UiRegular);
    let inner_h = (title_lh + px(4, scale) + desc_h).max(sw_h);
    let row_h = inner_h + pad_y * 2;

    let sw_x = x + w - pad_x - sw_w;
    let sw_y = y + (row_h - sw_h) / 2;
    let toggle_hit = Rect::new(sw_x - lbl_w - px(10, scale), sw_y - px(6, scale), right_w + px(4, scale), sw_h + px(12, scale));

    if y + row_h > clip_top && y < clip_bot {
        let tx = x + pad_x;
        let (asc_t, _) = widgets::line_metrics(text, 13.0, scale, FontRole::UiBold);
        let title_col = if enabled { pal.cp_text } else { pal.disabled_text };
        if y + pad_y + title_lh >= clip_top && y + pad_y <= clip_bot {
            surf.draw_text(
                text,
                tx,
                y + pad_y + asc_t,
                tx + text_w,
                title,
                13.0,
                scale,
                FontRole::UiBold,
                title_col,
            );
            if let Some((b_txt, b_tone)) = badge {
                let tw = widgets::text_width(text, title, 13.0, scale, FontRole::UiBold);
                let pw = widgets::measure_pill_width(text, b_txt, false, scale);
                let ph = px(18, scale);
                let px_pos = tx + tw + px(8, scale);
                if px_pos + pw <= tx + text_w + px(8, scale) {
                    let pr = Rect::new(px_pos, y + pad_y + (title_lh - ph) / 2, pw, ph);
                    widgets::draw_pill_clipped(
                        surf,
                        text,
                        pr,
                        b_txt,
                        b_tone,
                        false,
                        scale,
                        pal,
                        clip_top,
                        clip_bot,
                    );
                }
            }
        }
        widgets::draw_wrapped_clipped(
            surf,
            text,
            tx,
            y + pad_y + title_lh + px(3, scale),
            text_w,
            desc,
            11.5,
            scale,
            FontRole::UiRegular,
            if enabled { pal.cp_dim } else { pal.disabled_text },
            clip_top,
            clip_bot,
        );

        let state_lbl = if on { i18n::tr("On") } else { i18n::tr("Off") };
        let lby = widgets::center_baseline(text, sw_y, sw_h, 11.5, scale, FontRole::UiBold);
        if lby >= clip_top && lby <= clip_bot + px(12, scale) {
            let lw = widgets::text_width(text, state_lbl, 11.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                sw_x - px(10, scale) - lw,
                lby,
                sw_x - px(4, scale),
                state_lbl,
                11.5,
                scale,
                FontRole::UiBold,
                if !enabled {
                    pal.disabled_text
                } else if on {
                    pal.accent
                } else {
                    pal.cp_dim
                },
            );
        }
        let hov = enabled && toggle_hit.contains(mx, my) && my >= clip_top && my <= clip_bot;
        icons::draw_toggle_switch_clipped(
            surf, sw_x, sw_y, sw_w, sw_h, on, enabled, hov, pal, clip_top, clip_bot,
        );
    }

    (row_h, toggle_hit)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_cpl_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_ld: &mut IconLoader,
    st: &CplState,
    w: i32,
    h: i32,
    scroll_y: &mut i32,
    mx: i32,
    my: i32,
    scale: f32,
    pal: &Palette,
) -> CplHit {
        let line_t = px(1, scale).max(1);
        let now = Instant::now();
        surf.clear(pal.cp_page);

        let header_h = px(68, scale);
        let footer_h = px(54, scale);
        let view_top = header_h;
        let view_bot = (h - footer_h).max(header_h + px(80, scale));
        let view_h = view_bot - view_top;
        let sb_w = px(12, scale);
        let mut hit = CplHit {
            viewport_h: view_h,
            ..Default::default()
        };

        let pad_x = px(22, scale);
        let cw = (w - pad_x * 2 - sb_w).max(px(280, scale));
        let card_x = pad_x;
        let card_gap = px(14, scale);
        let host = if st.host.is_empty() {
            "WORKSTATION"
        } else {
            st.host.as_str()
        };
        let wanted = st.wanted.unwrap_or(SwitchState {
            discovery: false,
            filesharing: false,
            public: false,
            protected: true,
        });

        let mut y = view_top + px(16, scale) - *scroll_y;
        let start_y = y;

        // ---------------- Alerts / Banners (if any) ----------------
        for (kind, txt) in st.banners() {
            let bh = widgets::measure_banner_height(text, cw, &txt, false, scale);
            widgets::draw_banner(
                surf,
                text,
                Rect::new(card_x, y, cw, bh),
                kind,
                &txt,
                false,
                scale,
                pal,
                view_top,
                view_bot,
            );
            y += bh + px(10, scale);
        }

        // ---------------- Card 1: Hero Sharing-Status Card ----------------
        {
            let pad_i = px(16, scale);
            let pill_h = px(24, scale);
            let pill_gap = px(8, scale);
            let inner_w = (cw - pad_i * 2).max(px(160, scale));

            let sharing_on = st.units.smbd.active;
            let (hero_bg, hero_bdr, hero_bar_col, hero_title, hero_badge, hero_tone) = if sharing_on {
                (
                    Palette::mix(pal.card_bg, pal.ok_fg, if pal.light { 0.04 } else { 0.07 }),
                    Palette::mix(pal.card_border, pal.ok_fg, 0.45),
                    pal.ok_fg,
                    i18n::tr("Folder Sharing Active"),
                    i18n::tr("ACTIVE"),
                    PillTone::Ok,
                )
            } else {
                (
                    Palette::mix(pal.card_bg, pal.info_line, if pal.light { 0.06 } else { 0.09 }),
                    Palette::mix(pal.card_border, pal.info_line, 0.48),
                    pal.info_line,
                    i18n::tr("Folder Sharing Off"),
                    i18n::tr("OFF"),
                    PillTone::Off,
                )
            };

            let disc_pill = if !st.units.wsdd.installed {
                (i18n::tr("Discovery: Not installed"), PillTone::Off)
            } else if st.units.wsdd.active {
                (i18n::tr("Discovery: On"), PillTone::Ok)
            } else {
                (i18n::tr("Discovery: Off"), PillTone::Off)
            };
            let fs_pill = if !st.units.smbd.installed {
                (i18n::tr("Samba: Not installed"), PillTone::Off)
            } else if st.units.smbd.active {
                (i18n::tr("Samba: Running"), PillTone::Ok)
            } else {
                (i18n::tr("Samba: Stopped"), PillTone::Off)
            };
            let fw_pill = match st.fw_state.as_ref() {
                Some(FirewallState::Allowed) => (i18n::tr("Firewall: Allowed"), PillTone::Ok),
                Some(FirewallState::Blocked) => (i18n::tr("Firewall: Blocked"), PillTone::Danger),
                Some(FirewallState::NotInstalled) => (i18n::tr("Firewall: Not installed"), PillTone::Off),
                _ => (i18n::tr("Firewall: Unknown"), PillTone::Off),
            };
            let share_cnt_lbl = format_shared_folders_count(st.shares.len());
            let pills: [(&str, PillTone); 4] = [
                disc_pill,
                fs_pill,
                fw_pill,
                (
                    share_cnt_lbl.as_str(),
                    if st.shares.is_empty() { PillTone::Off } else { PillTone::Badge },
                ),
            ];

            // Pre-layout pills with wrapping so narrow viewports stay clean
            let mut pill_pos: Vec<(i32, i32, i32, &str, PillTone)> = Vec::with_capacity(4);
            let mut px_cur = 0;
            let mut py_cur = 0;
            for &(lbl, tone) in &pills {
                let pw = widgets::measure_pill_width(text, lbl, true, scale).min(inner_w);
                if px_cur > 0 && px_cur + pw > inner_w {
                    px_cur = 0;
                    py_cur += pill_h + px(6, scale);
                }
                pill_pos.push((px_cur, py_cur, pw, lbl, tone));
                px_cur += pw + pill_gap;
            }
            let pills_total_h = py_cur + pill_h;
            let hero_top_h = px(68, scale);
            let bot_pad_y = px(12, scale);
            let status_card_h = hero_top_h + line_t + bot_pad_y * 2 + pills_total_h;
            let card_r = Rect::new(card_x, y, cw, status_card_h);
            widgets::draw_card_tinted_clipped(surf, card_r, hero_bg, hero_bdr, scale, pal, view_top, view_bot);

            // Top row: Icon halo + Title + ACTIVE/OFF pill + \\HOST · IP + Copy path pill button
            let copy_lbl = if st.copy_host_until.is_some_and(|t| now < t) {
                i18n::tr("Copied ✓")
            } else {
                i18n::tr("Copy path")
            };
            let copy_w = widgets::measure_pill_button_width(text, copy_lbl, false, scale);
            let copy_h = px(28, scale);
            let copy_r = Rect::new(
                card_r.right() - pad_i - copy_w,
                card_r.y + (hero_top_h - copy_h) / 2,
                copy_w,
                copy_h,
            );
            hit.copy_host_btn = copy_r;

            if card_r.y + hero_top_h > view_top && card_r.y < view_bot {
                let bar_w = px(4, scale).max(3);
                let bar_h = hero_top_h - px(24, scale);
                let bar_y0 = (card_r.y + px(12, scale)).max(view_top);
                let bar_y1 = (card_r.y + px(12, scale) + bar_h).min(view_bot);
                if bar_y1 > bar_y0 {
                    icons::fill_rounded_rect_clipped(
                        surf,
                        card_r.x + px(4, scale),
                        card_r.y + px(12, scale),
                        bar_w,
                        bar_h,
                        if pal.corner_style.is_rounded() { bar_w as f32 * 0.5 } else { 0.0 },
                        hero_bar_col,
                        view_top,
                        view_bot,
                    );
                }

                let halo_sz = px(42, scale);
                let halo_x = card_r.x + pad_i;
                let halo_y = card_r.y + (hero_top_h - halo_sz) / 2;
                let halo_bg = Palette::mix(pal.card_bg, hero_bar_col, if pal.light { 0.14 } else { 0.20 });
                let halo_bdr = Palette::mix(pal.card_border, hero_bar_col, 0.55);
                let halo_rad = pal.radius(10.0, scale);
                icons::fill_rounded_rect_clipped(surf, halo_x, halo_y, halo_sz, halo_sz, halo_rad, halo_bg, view_top, view_bot);
                icons::stroke_rounded_rect_clipped(surf, halo_x, halo_y, halo_sz, halo_sz, halo_rad, line_t, halo_bdr, view_top, view_bot);
                let ic_sz = px(24, scale);
                if halo_y + (halo_sz - ic_sz) / 2 >= view_top && halo_y + (halo_sz + ic_sz) / 2 <= view_bot {
                    icons::draw_shared_folder(surf, halo_x + (halo_sz - ic_sz) / 2, halo_y + (halo_sz - ic_sz) / 2, ic_sz, pal);
                }

                let lx = halo_x + halo_sz + px(12, scale);
                let max_tx = (copy_r.x - px(10, scale)).max(lx + px(60, scale));
                let (asc_h, lh_h) = widgets::line_metrics(text, 15.0, scale, FontRole::UiBold);
                let (asc_s, lh_s) = widgets::line_metrics(text, 12.0, scale, FontRole::UiRegular);
                let blk_h = lh_h + px(4, scale) + lh_s;
                let ty0 = card_r.y + (hero_top_h - blk_h) / 2;
                if ty0 + lh_h >= view_top && ty0 <= view_bot {
                    let htw = widgets::text_width(text, hero_title, 15.0, scale, FontRole::UiBold);
                    let hb_w = widgets::measure_pill_width(text, hero_badge, false, scale);
                    let t_max = (max_tx - hb_w - px(8, scale)).max(lx + px(40, scale));
                    surf.draw_text(text, lx, ty0 + asc_h, t_max, hero_title, 15.0, scale, FontRole::UiBold, pal.cp_head);
                    let hbx = lx + htw.min(t_max - lx) + px(8, scale);
                    if hbx + hb_w <= max_tx {
                        let hbh = px(20, scale);
                        widgets::draw_pill_clipped(
                            surf,
                            text,
                            Rect::new(hbx, ty0 + (lh_h - hbh) / 2, hb_w, hbh),
                            hero_badge,
                            hero_tone,
                            false,
                            scale,
                            pal,
                            view_top,
                            view_bot,
                        );
                    }
                }
                let sub_y = ty0 + lh_h + px(4, scale);
                if sub_y + lh_s >= view_top && sub_y <= view_bot {
                    let prefix = i18n::tr("This PC on LAN: ");
                    let pw = widgets::text_width(text, prefix, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, lx, sub_y + asc_s, max_tx, prefix, 12.0, scale, FontRole::UiRegular, pal.cp_dim);
                    let unc = format!("\\\\{host}");
                    let uw = widgets::text_width(text, &unc, 12.0, scale, FontRole::UiBold);
                    surf.draw_text(text, lx + pw, sub_y + asc_s, max_tx, &unc, 12.0, scale, FontRole::UiBold, pal.cp_text);
                    if let Some(first_ip) = st.addrs.first() {
                        let ip_str = format!("  \u{00b7}  {first_ip}");
                        if lx + pw + uw + px(40, scale) < max_tx {
                            surf.draw_text(text, lx + pw + uw, sub_y + asc_s, max_tx, &ip_str, 11.5, scale, FontRole::UiRegular, pal.cp_dim);
                        }
                    }
                }

                widgets::draw_button_clipped(
                    surf,
                    text,
                    icons_ld,
                    copy_r,
                    copy_lbl,
                    ButtonStyle {
                        enabled: true,
                        hovered: copy_r.contains(mx, my) && my >= view_top && my <= view_bot,
                        pill: true,
                        ..Default::default()
                    },
                    scale,
                    pal,
                    view_top,
                    view_bot,
                );
            }

            // Hairline divider
            let div_y = card_r.y + hero_top_h;
            if div_y >= view_top && div_y < view_bot {
                surf.fill_rect(card_r.x + pad_i, div_y, inner_w, line_t, pal.divider);
            }

            // Status pills row
            let pills_y0 = div_y + line_t + bot_pad_y;
            for (rx, ry, pw, lbl, tone) in pill_pos {
                let pr = Rect::new(card_r.x + pad_i + rx, pills_y0 + ry, pw, pill_h);
                widgets::draw_pill_clipped(
                    surf,
                    text,
                    pr,
                    lbl,
                    tone,
                    true,
                    scale,
                    pal,
                    view_top,
                    view_bot,
                );
            }

            y += status_card_h + card_gap;
        }

        // ---------------- Card 2: Modern Settings Card (Pill Toggles) ----------------
        {
            let pad_i = px(16, scale);
            let inner_w = (cw - pad_i * 2).max(px(160, scale));
            let sw_w = px(42, scale);
            let lbl_w = toggle_label_width(text, scale);
            let right_w = lbl_w + px(10, scale) + sw_w;
            let text_w = (cw - pad_i * 2 - right_w - px(16, scale)).max(px(140, scale));
            let (_, title_lh) = widgets::line_metrics(text, 13.0, scale, FontRole::UiBold);
            let pad_y = px(12, scale);
            let sw_h = px(22, scale);

            let uk = i18n::current_locale() == "uk";
            let disc_desc = dialogs::tr_tpl(
                "Make {0} visible to other computers on your local network using wsdd.",
                "Зробити {0} видимим для інших комп'ютерів у локальній мережі через wsdd.",
            )
            .replace("{0}", host);
            let fs_desc = file_sharing_copy(uk);
            let prot_desc = i18n::tr("Require account login to access shared folders — recommended.");
            let (pw_txt, pw_lbl) = st.password_note();
            let pw_bw = widgets::measure_pill_button_width(text, pw_lbl, true, scale);
            let pw_bh = px(26, scale);
            let pw_tw = (inner_w - pw_bw - px(12, scale)).max(px(120, scale));
            let pw_sub_h = widgets::measure_wrapped_height(text, pw_tw, &pw_txt, 11.5, scale, FontRole::UiRegular).max(pw_bh) + px(14, scale);
            let pub_desc = dialogs::tr_tpl(
                "Share ~/Public as \\\\{0}\\{1} for quick drop-box access on your network.",
                "Надати спільний доступ до ~/Public як \\\\{0}\\{1} для швидкого обміну файлами в мережі.",
            )
            .replace("{0}", host)
            .replace("{1}", shares::PUBLIC_NAME);
            let (iso_title, iso_desc, iso_badge_lbl) = security_policy_copy(uk);
            let iso_badge_w = widgets::measure_pill_width(text, iso_badge_lbl, true, scale);
            let iso_tw = (cw - pad_i * 2 - iso_badge_w - px(16, scale)).max(px(120, scale));

            let measure_row = |text: &mut TextEngine, desc: &str, tw: i32| -> i32 {
                let dh = widgets::measure_wrapped_height(text, tw, desc, 11.5, scale, FontRole::UiRegular);
                (title_lh + px(4, scale) + dh).max(sw_h) + pad_y * 2
            };

            let r1_h = measure_row(text, &disc_desc, text_w);
            let r2_h = measure_row(text, fs_desc, text_w);
            let r3_h = measure_row(text, prot_desc, text_w) + pw_sub_h;
            let r4_h = measure_row(text, &pub_desc, text_w);
            let r5_h = measure_row(text, iso_desc, iso_tw);

            let card_h = r1_h + line_t + r2_h + line_t + r3_h + line_t + r4_h + line_t + r5_h;
            let card_r = Rect::new(card_x, y, cw, card_h);
            widgets::draw_card_clipped(surf, card_r, scale, pal, view_top, view_bot);

            let mut cy = card_r.y;
            let draw_div = |surf: &mut ShmSurface, dy: i32| {
                if dy >= view_top && dy < view_bot {
                    surf.fill_rect(card_r.x + pad_i, dy, inner_w, line_t, pal.divider);
                }
            };

            // Row 1: Network discovery
            let (h1, hit1) = draw_toggle_setting_row(
                surf,
                text,
                card_r.x,
                cy,
                card_r.w,
                i18n::tr("Network discovery"),
                None,
                &disc_desc,
                wanted.discovery,
                st.discovery_enabled(),
                mx,
                my,
                scale,
                pal,
                view_top,
                view_bot,
            );
            hit.toggle_disc = hit1;
            cy += h1;
            draw_div(surf, cy);
            cy += line_t;

            // Row 2: File sharing (Private networks)
            let (h2, hit2) = draw_toggle_setting_row(
                surf,
                text,
                card_r.x,
                cy,
                card_r.w,
                i18n::tr("File sharing (Private networks)"),
                None,
                fs_desc,
                wanted.filesharing,
                st.filesharing_enabled(),
                mx,
                my,
                scale,
                pal,
                view_top,
                view_bot,
            );
            hit.toggle_fs = hit2;
            cy += h2;
            draw_div(surf, cy);
            cy += line_t;

            // Row 3: Password-protected sharing + inline password status & Set/Change button
            let prot_badge = if wanted.protected {
                Some((i18n::tr("Recommended"), PillTone::Ok))
            } else {
                Some((i18n::tr("Guest access open"), PillTone::Danger))
            };
            let (h3_top, hit3) = draw_toggle_setting_row(
                surf,
                text,
                card_r.x,
                cy,
                card_r.w,
                i18n::tr("Password-protected sharing"),
                prot_badge,
                prot_desc,
                wanted.protected,
                st.protected_enabled(),
                mx,
                my,
                scale,
                pal,
                view_top,
                view_bot,
            );
            hit.toggle_prot = hit3;
            cy += h3_top;

            // Sub-strip inside Row 3 for Samba account password status + button
            let sub_r = Rect::new(
                card_r.x + pad_i,
                cy - px(2, scale),
                inner_w,
                pw_sub_h - px(8, scale),
            );
            if sub_r.bottom() > view_top && sub_r.y < view_bot {
                let sr = pal.radius(6.0, scale);
                icons::fill_rounded_rect_clipped(
                    surf,
                    sub_r.x,
                    sub_r.y,
                    sub_r.w,
                    sub_r.h,
                    sr,
                    pal.card_sub,
                    view_top,
                    view_bot,
                );
                let pw_btn_r = Rect::new(
                    sub_r.right() - px(8, scale) - pw_bw,
                    sub_r.y + (sub_r.h - pw_bh) / 2,
                    pw_bw,
                    pw_bh,
                );
                hit.pw_btn = pw_btn_r;
                let tx = sub_r.x + px(10, scale);
                let avail_w = (pw_btn_r.x - tx - px(10, scale)).max(px(80, scale));
                let th = widgets::measure_wrapped_height(text, avail_w, &pw_txt, 11.5, scale, FontRole::UiRegular);
                widgets::draw_wrapped_clipped(
                    surf,
                    text,
                    tx,
                    sub_r.y + (sub_r.h - th) / 2,
                    avail_w,
                    &pw_txt,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_dim,
                    view_top,
                    view_bot,
                );
                widgets::draw_button_clipped(
                    surf,
                    text,
                    icons_ld,
                    pw_btn_r,
                    pw_lbl,
                    ButtonStyle {
                        enabled: st.root_allowed(),
                        hovered: pw_btn_r.contains(mx, my) && my >= view_top && my <= view_bot,
                        shield: true,
                        pill: true,
                        ..Default::default()
                    },
                    scale,
                    pal,
                    view_top,
                    view_bot,
                );
            } else {
                hit.pw_btn = Rect::default();
            }
            cy += pw_sub_h;
            draw_div(surf, cy);
            cy += line_t;

            // Row 4: Public folder sharing
            let (h4, hit4) = draw_toggle_setting_row(
                surf,
                text,
                card_r.x,
                cy,
                card_r.w,
                i18n::tr("Public folder sharing"),
                None,
                &pub_desc,
                wanted.public,
                st.public_enabled(),
                mx,
                my,
                scale,
                pal,
                view_top,
                view_bot,
            );
            hit.toggle_pub = hit4;
            cy += h4;
            draw_div(surf, cy);
            cy += line_t;

            // Row 5: Private subnets & SMB signing (compact policy status row)
            if cy + r5_h > view_top && cy < view_bot {
                let tx = card_r.x + pad_i;
                let (asc_t, _) = widgets::line_metrics(text, 13.0, scale, FontRole::UiBold);
                if cy + pad_y + title_lh >= view_top && cy + pad_y <= view_bot {
                    surf.draw_text(
                        text,
                        tx,
                        cy + pad_y + asc_t,
                        tx + iso_tw,
                        iso_title,
                        13.0,
                        scale,
                        FontRole::UiBold,
                        pal.cp_text,
                    );
                }
                widgets::draw_wrapped_clipped(
                    surf,
                    text,
                    tx,
                    cy + pad_y + title_lh + px(3, scale),
                    iso_tw,
                    iso_desc,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_dim,
                    view_top,
                    view_bot,
                );
                let pill_h = px(24, scale);
                let pr = Rect::new(
                    card_r.right() - pad_i - iso_badge_w,
                    cy + (r5_h - pill_h) / 2,
                    iso_badge_w,
                    pill_h,
                );
                widgets::draw_pill_clipped(
                    surf,
                    text,
                    pr,
                    iso_badge_lbl,
                    PillTone::Ok,
                    true,
                    scale,
                    pal,
                    view_top,
                    view_bot,
                );
            }

            y += card_h + card_gap;
        }

        // ---------------- Card 3: Modern Card List of Shared Folders ----------------
        {
            hit.shares_sec_y = y - start_y;
            let pad_i = px(16, scale);
            let inner_w = (cw - pad_i * 2).max(px(160, scale));
            let hdr_h = px(50, scale);
            let item_gap = px(10, scale);
            let share_card_h = px(68, scale);
            let empty_h = px(82, scale);
            let list_pad_v = px(12, scale);
            let body_h = if st.shares.is_empty() {
                empty_h
            } else {
                list_pad_v * 2
                    + (st.shares.len() as i32) * share_card_h
                    + ((st.shares.len() as i32 - 1).max(0)) * item_gap
            };
            let card_h = hdr_h + line_t + body_h;
            let card_r = Rect::new(card_x, y, cw, card_h);
            widgets::draw_card_clipped(surf, card_r, scale, pal, view_top, view_bot);

            // Header: "Shared Folders" + count pill + primary "Add Share" button
            let add_lbl = i18n::tr("Add Share");
            let add_w = widgets::measure_button_width(text, add_lbl, false, scale);
            let add_h = px(28, scale);
            let add_r = Rect::new(
                card_r.right() - pad_i - add_w,
                card_r.y + (hdr_h - add_h) / 2,
                add_w,
                add_h,
            );
            hit.add_share_btn = add_r;

            if card_r.y + hdr_h > view_top && card_r.y < view_bot {
                let hdr_title = i18n::tr("Shared Folders");
                let (asc_ht, _) = widgets::line_metrics(text, 14.0, scale, FontRole::UiBold);
                let htw = widgets::text_width(text, hdr_title, 14.0, scale, FontRole::UiBold);
                let hty = widgets::center_baseline(text, card_r.y, hdr_h, 14.0, scale, FontRole::UiBold);
                let htx = card_r.x + pad_i;
                let max_hdr_x = (add_r.x - px(10, scale)).max(htx + px(80, scale));
                if hty >= view_top && hty <= view_bot + asc_ht {
                    surf.draw_text(text, htx, hty, max_hdr_x, hdr_title, 14.0, scale, FontRole::UiBold, pal.cp_head);
                }

                let count_pill_lbl = format!("{}", st.shares.len());
                let cp_w = widgets::measure_pill_width(text, &count_pill_lbl, false, scale);
                let cp_h = px(22, scale);
                let cp_x = htx + htw + px(10, scale);
                if cp_x + cp_w <= max_hdr_x {
                    let cp_r = Rect::new(cp_x, card_r.y + (hdr_h - cp_h) / 2, cp_w, cp_h);
                    widgets::draw_pill_clipped(
                        surf,
                        text,
                        cp_r,
                        &count_pill_lbl,
                        if st.shares.is_empty() { PillTone::Off } else { PillTone::Badge },
                        false,
                        scale,
                        pal,
                        view_top,
                        view_bot,
                    );
                }

                widgets::draw_button_clipped(
                    surf,
                    text,
                    icons_ld,
                    add_r,
                    add_lbl,
                    ButtonStyle {
                        enabled: st.gate.is_none() && !st.busy,
                        hovered: add_r.contains(mx, my) && my >= view_top && my <= view_bot,
                        primary: true,
                        ..Default::default()
                    },
                    scale,
                    pal,
                    view_top,
                    view_bot,
                );
            }

            let div_y = card_r.y + hdr_h;
            if div_y >= view_top && div_y < view_bot {
                surf.fill_rect(card_r.x + pad_i, div_y, inner_w, line_t, pal.divider);
            }

            let mut ry = div_y + line_t;
            if st.shares.is_empty() {
                if ry + empty_h > view_top && ry < view_bot {
                    let ic_sz = px(24, scale);
                    let msg = i18n::tr("No folders shared yet — click 'Add Share' or right-click any folder in Explorer.");
                    let msg_w = (inner_w - ic_sz - px(14, scale)).max(px(120, scale));
                    let th = widgets::measure_wrapped_height(text, msg_w, msg, 12.0, scale, FontRole::UiRegular);
                    let iy = ry + (empty_h - ic_sz) / 2;
                    if iy >= view_top && iy + ic_sz <= view_bot {
                        icons::draw_folder(surf, card_r.x + pad_i, iy, ic_sz, pal);
                    }
                    widgets::draw_wrapped_clipped(
                        surf,
                        text,
                        card_r.x + pad_i + ic_sz + px(12, scale),
                        ry + (empty_h - th) / 2,
                        msg_w,
                        msg,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.cp_dim,
                        view_top,
                        view_bot,
                    );
                }
            } else {
                ry += list_pad_v;
                let ic_box = px(38, scale);
                let ic_sz = px(22, scale);
                let btn_h = px(26, scale);
                let adv_lbl = i18n::tr("Advanced");
                let rem_lbl = i18n::tr("Remove");
                let copied_lbl = i18n::tr("Copied ✓");
                let copy_txt = i18n::tr("Copy");
                let adv_w = widgets::measure_pill_button_width(text, adv_lbl, false, scale);
                let rem_w = widgets::measure_pill_button_width(text, rem_lbl, false, scale);
                let sub_rad = pal.radius(8.0, scale);

                for (idx, sh) in st.shares.iter().enumerate() {
                    let item_r = Rect::new(card_r.x + pad_i, ry, inner_w, share_card_h);
                    let is_copied = st
                        .copy_share_until
                        .is_some_and(|(i, t)| i == idx && now < t);
                    let copy_lbl = if is_copied { copied_lbl } else { copy_txt };
                    let copy_w = widgets::measure_pill_button_width(text, copy_lbl, false, scale);

                    let rem_r = Rect::new(
                        item_r.right() - px(12, scale) - rem_w,
                        ry + (share_card_h - btn_h) / 2,
                        rem_w,
                        btn_h,
                    );
                    let adv_r = Rect::new(
                        rem_r.x - px(6, scale) - adv_w,
                        ry + (share_card_h - btn_h) / 2,
                        adv_w,
                        btn_h,
                    );
                    let copy_r = Rect::new(
                        adv_r.x - px(6, scale) - copy_w,
                        ry + (share_card_h - btn_h) / 2,
                        copy_w,
                        btn_h,
                    );
                    hit.share_rows.push(ShareRowHit {
                        idx,
                        row_rect: item_r,
                        copy_btn: copy_r,
                        adv_btn: adv_r,
                        stop_btn: rem_r,
                    });

                    if item_r.bottom() > view_top && item_r.y < view_bot {
                        let row_hov = item_r.contains(mx, my) && my >= view_top && my <= view_bot;
                        let item_bg = if row_hov {
                            Palette::mix(pal.card_sub, pal.accent, if pal.light { 0.06 } else { 0.10 })
                        } else {
                            pal.card_sub
                        };
                        let item_bdr = if row_hov { pal.accent } else { pal.card_border };
                        icons::fill_rounded_rect_clipped(
                            surf, item_r.x, item_r.y, item_r.w, item_r.h, sub_rad, item_bg, view_top, view_bot,
                        );
                        icons::stroke_rounded_rect_clipped(
                            surf, item_r.x, item_r.y, item_r.w, item_r.h, sub_rad, line_t, item_bdr, view_top, view_bot,
                        );

                        let ix = item_r.x + px(12, scale);
                        let iy_box = ry + (share_card_h - ic_box) / 2;
                        let ic_rad = pal.radius(7.0, scale);
                        icons::fill_rounded_rect_clipped(
                            surf, ix, iy_box, ic_box, ic_box, ic_rad, pal.card_bg, view_top, view_bot,
                        );
                        icons::stroke_rounded_rect_clipped(
                            surf, ix, iy_box, ic_box, ic_box, ic_rad, line_t, pal.card_border, view_top, view_bot,
                        );
                        let iy = iy_box + (ic_box - ic_sz) / 2;
                        if iy >= view_top && iy + ic_sz <= view_bot {
                            icons::draw_shared_folder(surf, ix + (ic_box - ic_sz) / 2, iy, ic_sz, pal);
                        }

                        let tx = ix + ic_box + px(12, scale);
                        let max_tx = (copy_r.x - px(10, scale)).max(tx + px(40, scale));
                        let (asc_n, lh_n) = widgets::line_metrics(text, 13.0, scale, FontRole::UiBold);
                        let (asc_p, lh_p) = widgets::line_metrics(text, 11.5, scale, FontRole::UiRegular);
                        let text_blk_h = lh_n + px(4, scale) + lh_p;
                        let top_y = ry + (share_card_h - text_blk_h) / 2;
                        let bot_y = top_y + lh_n + px(4, scale);

                        if top_y + lh_n >= view_top && top_y <= view_bot {
                            let nw = widgets::text_width(text, &sh.name, 13.0, scale, FontRole::UiBold);
                            surf.draw_text(
                                text,
                                tx,
                                top_y + asc_n,
                                max_tx,
                                &sh.name,
                                13.0,
                                scale,
                                FontRole::UiBold,
                                pal.cp_text,
                            );

                            let (acc_raw, is_rw) = share_access_badge(sh);
                            let acc_lbl = i18n::tr(acc_raw);
                            let acc_w = widgets::measure_pill_width(text, acc_lbl, false, scale);
                            let badge_h = px(18, scale);
                            let mut bx = tx + nw + px(8, scale);
                            if bx + acc_w <= max_tx {
                                let ar = Rect::new(bx, top_y + (lh_n - badge_h) / 2, acc_w, badge_h);
                                widgets::draw_pill_clipped(
                                    surf,
                                    text,
                                    ar,
                                    acc_lbl,
                                    if is_rw { PillTone::Ok } else { PillTone::Badge },
                                    false,
                                    scale,
                                    pal,
                                    view_top,
                                    view_bot,
                                );
                                bx += acc_w + px(6, scale);
                            }
                            if sh.guest_ok {
                                let guest_lbl = i18n::tr("Guests");
                                let gw = widgets::measure_pill_width(text, guest_lbl, false, scale);
                                if bx + gw <= max_tx {
                                    let gr = Rect::new(bx, top_y + (lh_n - badge_h) / 2, gw, badge_h);
                                    widgets::draw_pill_clipped(
                                        surf,
                                        text,
                                        gr,
                                        guest_lbl,
                                        PillTone::Danger,
                                        false,
                                        scale,
                                        pal,
                                        view_top,
                                        view_bot,
                                    );
                                }
                            }
                        }
                        if bot_y + asc_p >= view_top && bot_y <= view_bot {
                            let sub_line = format!("\\\\{host}\\{}  \u{00b7}  {}", sh.name, sh.path);
                            surf.draw_text(
                                text,
                                tx,
                                bot_y + asc_p,
                                max_tx,
                                &sub_line,
                                11.5,
                                scale,
                                FontRole::UiRegular,
                                pal.cp_dim,
                            );
                        }

                        widgets::draw_button_clipped(
                            surf,
                            text,
                            icons_ld,
                            copy_r,
                            copy_lbl,
                            ButtonStyle {
                                enabled: true,
                                hovered: copy_r.contains(mx, my) && my >= view_top && my <= view_bot,
                                pill: true,
                                ..Default::default()
                            },
                            scale,
                            pal,
                            view_top,
                            view_bot,
                        );
                        widgets::draw_button_clipped(
                            surf,
                            text,
                            icons_ld,
                            adv_r,
                            adv_lbl,
                            ButtonStyle {
                                enabled: st.gate.is_none() && !st.busy,
                                hovered: adv_r.contains(mx, my) && my >= view_top && my <= view_bot,
                                pill: true,
                                ..Default::default()
                            },
                            scale,
                            pal,
                            view_top,
                            view_bot,
                        );
                        widgets::draw_button_clipped(
                            surf,
                            text,
                            icons_ld,
                            rem_r,
                            rem_lbl,
                            ButtonStyle {
                                enabled: st.gate.is_none() && !st.busy,
                                hovered: rem_r.contains(mx, my) && my >= view_top && my <= view_bot,
                                danger: true,
                                pill: true,
                                ..Default::default()
                            },
                            scale,
                            pal,
                            view_top,
                            view_bot,
                        );
                    }
                    ry += share_card_h + item_gap;
                }
            }

            y += card_h + px(18, scale);
        }

        let content_h = (y - start_y + px(16, scale)).max(view_h);
        hit.content_h = content_h;
        let max_scroll = (content_h - view_h).max(0);
        if *scroll_y > max_scroll {
            *scroll_y = max_scroll;
        }

        // Slim vertical scrollbar
        hit.scroll_track = Rect::new(w - sb_w, view_top, sb_w, view_h);
        hit.scroll_thumb = widgets::draw_scrollbar(
            surf,
            hit.scroll_track,
            content_h,
            view_h,
            *scroll_y,
            hit.scroll_track.contains(mx, my),
            scale,
            pal,
        );

        // ---- Modern Fixed Header (overdraws anything scrolled past top) ----
        surf.fill_rect(0, 0, w, header_h, pal.cp_strip);
        surf.fill_rect(0, header_h - line_t, w, line_t, pal.cp_addr_line);

        let ref_sz = px(28, scale);
        let ref_r = Rect::new(w - pad_x - ref_sz, (header_h - ref_sz) / 2, ref_sz, ref_sz);
        hit.refresh_btn = ref_r;

        let prof_lbl = i18n::tr("Private Network");
        let prof_w = widgets::measure_pill_width(text, prof_lbl, true, scale);
        let prof_h = px(24, scale);
        let prof_r = Rect::new(
            ref_r.x - px(8, scale) - prof_w,
            (header_h - prof_h) / 2,
            prof_w,
            prof_h,
        );
        widgets::draw_pill_clipped(
            surf,
            text,
            prof_r,
            prof_lbl,
            PillTone::Badge,
            true,
            scale,
            pal,
            0,
            header_h,
        );
        widgets::draw_button_clipped(
            surf,
            text,
            icons_ld,
            ref_r,
            "↻",
            ButtonStyle {
                enabled: !st.busy,
                hovered: ref_r.contains(mx, my),
                ..Default::default()
            },
            scale,
            pal,
            0,
            header_h,
        );

        let ic_sz = px(32, scale);
        let ix = pad_x;
        let iy = (header_h - ic_sz) / 2;
        icons::draw_shared_folder(surf, ix, iy, ic_sz, pal);
        let htx = ix + ic_sz + px(12, scale);
        let h_max_x = (prof_r.x - px(12, scale)).max(htx + px(80, scale));
        let (asc_h, lh_h) = widgets::line_metrics(text, 16.0, scale, FontRole::UiBold);
        let (asc_s, lh_s) = widgets::line_metrics(text, 11.5, scale, FontRole::UiRegular);
        let blk_h = lh_h + px(2, scale) + lh_s;
        let hy0 = (header_h - blk_h) / 2;
        surf.draw_text(
            text,
            htx,
            hy0 + asc_h,
            h_max_x,
            i18n::tr("Network & Folder Sharing"),
            16.0,
            scale,
            FontRole::UiBold,
            pal.cp_head,
        );
        surf.draw_text(
            text,
            htx,
            hy0 + lh_h + px(2, scale) + asc_s,
            h_max_x,
            i18n::tr("Share folders on your local network safely with Samba and automatic discovery."),
            11.5,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
        );

        // ---- Modern Fixed Bottom Bar (overdraws anything scrolled past bottom) ----
        let sy = h - footer_h;
        surf.fill_rect(0, sy, w, footer_h, pal.cp_strip);
        surf.fill_rect(0, sy, w, line_t, pal.cp_addr_line);

        let is_dirty = st.is_dirty();
        let needs_shield = st.needs_root_shield();
        let bh = px(30, scale);
        let by = sy + (footer_h - bh) / 2;
        let close_lbl = if is_dirty {
            i18n::tr("Cancel")
        } else {
            i18n::tr("Close")
        };
        let close_w = widgets::measure_button_width(text, close_lbl, false, scale);
        let save_lbl = if st.busy {
            i18n::tr("Waiting for permission...")
        } else {
            i18n::tr("Save changes")
        };
        let save_w = widgets::measure_button_width(text, save_lbl, needs_shield, scale);

        hit.cancel_btn = Rect::new(w - pad_x - close_w, by, close_w, bh);
        hit.save_btn = Rect::new(hit.cancel_btn.x - px(8, scale) - save_w, by, save_w, bh);

        // Left status / dirty indicator
        let status_max_x = (hit.save_btn.x - px(12, scale)).max(pad_x + px(40, scale));
        if st.busy {
            let sby = widgets::center_baseline(text, sy, footer_h, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pad_x,
                sby,
                status_max_x,
                i18n::tr("Waiting for administrator permission..."),
                11.5,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        } else if is_dirty {
            let dlbl = i18n::tr("Unsaved changes");
            let dw = widgets::measure_pill_width(text, dlbl, true, scale);
            let dh = px(22, scale);
            let dr = Rect::new(pad_x, sy + (footer_h - dh) / 2, dw.min(status_max_x - pad_x), dh);
            widgets::draw_pill_clipped(
                surf,
                text,
                dr,
                dlbl,
                PillTone::Badge,
                true,
                scale,
                pal,
                sy,
                h,
            );
        } else {
            let hint = if st.gate.is_some() {
                i18n::tr("Read-only preview")
            } else {
                i18n::tr("All changes saved")
            };
            let sby = widgets::center_baseline(text, sy, footer_h, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                pad_x,
                sby,
                status_max_x,
                hint,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        }

        widgets::draw_button_clipped(
            surf,
            text,
            icons_ld,
            hit.save_btn,
            save_lbl,
            ButtonStyle {
                enabled: is_dirty && st.gate.is_none() && !st.busy,
                hovered: hit.save_btn.contains(mx, my),
                primary: is_dirty,
                shield: needs_shield,
                ..Default::default()
            },
            scale,
            pal,
            sy,
            h,
        );
        widgets::draw_button_clipped(
            surf,
            text,
            icons_ld,
            hit.cancel_btn,
            close_lbl,
            ButtonStyle {
                enabled: true,
                hovered: hit.cancel_btn.contains(mx, my),
                ..Default::default()
            },
            scale,
            pal,
            sy,
            h,
        );

        hit
}

/// Launch the modern Network & Folder Sharing window (`--advanced [shares|list|all]`).
pub fn run_advanced_settings(
    conn: &RustConnection,
    screen_num: usize,
    ctx: &mut UiCtx,
    expand: Option<&str>,
    keys_table: &KeyTable,
) -> i32 {
    let store = WindowGeomStore::for_app(shares::ID).ok();
    let fallback_scale = ctx.scale;
    let place_hint = if ctx.shot_path.is_none() {
        store
            .as_ref()
            .and_then(|s| s.load("main", fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = if shares::env_opt("SCALE").is_some() {
        fallback_scale
    } else {
        WindowScale::guess(conn, screen_num, place_hint)
    };
    ctx.scale = scale;
    let sock_path = ipc::socket_path(shares::APP, false);
    let mut _inst_lock: Option<InstanceLock> = None;
    let mut line_server: Option<LineServer> = None;

    if !ctx.standalone && ctx.shot_path.is_none() {
        match InstanceLock::acquire_app(shares::APP) {
            Ok(Some(lock)) => {
                _inst_lock = Some(lock);
                line_server = LineServer::bind(&sock_path).ok().flatten();
            }
            Ok(None) => {
                let msg = format!("SHOW\t{}", expand.unwrap_or(""));
                if ipc::hand_over(
                    &sock_path,
                    &msg,
                    Duration::from_secs(8),
                    Duration::from_secs(2),
                )
                .is_some()
                {
                    return 0;
                }
                return 1;
            }
            Err(_) => {}
        }
    }

    let mut st = CplState::default();
    st.reload();

    // Sized to fit cleanly on 1366x768 @ 100%, 1920x1080 @ 150%, and 3840x2160 @ 200%
    let def_w = px(820, scale).max(560) as u32;
    let def_h = if expand == Some("all-open") && ctx.shot_path.is_some() {
        px(960, scale) as u32
    } else {
        px(660, scale).max(440) as u32
    };
    let min_w = px(560, scale) as u32;
    let min_h = px(420, scale) as u32;

    let screen = &conn.setup().roots[screen_num];
    let cx = ((screen.width_in_pixels as i32) - (def_w as i32)) / 2;
    let cy = ((screen.height_in_pixels as i32) - (def_h as i32)) / 2;
    let saved = if ctx.shot_path.is_some() {
        SavedGeom::new(cx.max(0), cy.max(0), def_w, def_h, false, scale)
    } else {
        store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or_else(|| SavedGeom::new(cx.max(0), cy.max(0), def_w, def_h, false, scale))
    };
    let (wx, wy, ww, wh) =
        window_geom::clamp_to_workarea(conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h);

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::PROPERTY_CHANGE;
    let Ok(win) = window_geom::create_zero_flicker_window(
        conn, screen_num, wx, wy, ww, wh, min_w, min_h, None, mask,
    ) else {
        return 1;
    };
    window_geom::set_window_title(conn, win.window, i18n::tr("Network & Folder Sharing"));
    window_geom::set_wm_class(conn, win.window, shares::APP, "NfuaSharing");
    icons::set_window_icon(conn, win.window, &mut ctx.icons);
    let mut win_scale = WindowScale::attach(conn, win.root, win.window, scale);

    let mut surf = ShmSurface::new(conn);
    let keys = PhysicalKeys::from_connection(conn);
    let mut cursors = CursorManager::new(conn, screen_num, scale);
    let Ok(mut clip) = ClipboardManager::new(conn) else {
        let _ = conn.destroy_window(win.window);
        return 1;
    };

    let mut cur_w = ww as i32;
    let mut cur_h = wh as i32;
    let mut scroll_y: i32 = 0;
    let mut hover_mx = -1i32;
    let mut hover_my = -1i32;
    let mut dragging_sb = false;
    let mut drag_sb_off = 0i32;
    let mut last_click: Option<(Instant, usize)> = None;
    let mut save_rx: Option<Receiver<SaveOutcome>> = None;
    // The folder picker runs on a worker thread so this window keeps repainting meanwhile.
    let mut pick_rx: Option<Receiver<Option<PathBuf>>> = None;

    let render = |surf: &mut ShmSurface,
                  ctx: &mut UiCtx,
                  st: &CplState,
                  w: i32,
                  h: i32,
                  scroll_y: &mut i32,
                  mx: i32,
                  my: i32|
     -> CplHit {
        let pal = ctx.palette();
        let scale = ctx.scale;
        surf.ensure_size(conn, w as u32, h as u32);
        let hit = render_cpl_frame(
            surf,
            &mut ctx.text,
            &mut ctx.icons,
            st,
            w,
            h,
            scroll_y,
            mx,
            my,
            scale,
            &pal,
        );
        let _ = surf.present(conn, win.window, win.gc, win.depth);
        hit
    };

    let mut hit = render(&mut surf, ctx, &st, cur_w, cur_h, &mut scroll_y, -1, -1);
    if matches!(expand, Some("shares") | Some("list")) && ctx.shot_path.is_none() {
        let max_s = (hit.content_h - hit.viewport_h).max(0);
        scroll_y = hit.shares_sec_y.min(max_s);
        hit = render(&mut surf, ctx, &st, cur_w, cur_h, &mut scroll_y, -1, -1);
    }

    if let Some(ref sp) = ctx.shot_path {
        let _ = surf.save_png(sp);
        surf.release(conn);
        cursors.release(conn);
        let _ = conn.destroy_window(win.window);
        return 0;
    }

    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    window_geom::raise_and_activate(conn, win.root, win.window);

    let cfg_path = shares::settings_path();
    let mut should_quit = false;

    'ev: while !should_quit {
        let mut dirty = false;

        // Expire transient "Copied ✓" pill labels cleanly
        let now = Instant::now();
        if let Some(t) = st.copy_host_until {
            if now >= t {
                st.copy_host_until = None;
                dirty = true;
            }
        }
        if let Some((_, t)) = st.copy_share_until {
            if now >= t {
                st.copy_share_until = None;
                dirty = true;
            }
        }

        // Check async save worker completion
        if let Some(ref rx) = save_rx {
            if let Ok(outcome) = rx.try_recv() {
                save_rx = None;
                st.busy = false;
                st.fw_errors = outcome.fw_errors.clone();
                st.reload();
                if !outcome.errors.is_empty() {
                    let msg = dialogs::tr_tpl(
                        "Not every change was saved.\n\n{0}",
                        "Не всі зміни вдалося зберегти.\n\n{0}",
                    )
                    .replace("{0}", &outcome.errors.join("\n"));
                    let mut repaint = || {
                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                    };
                    dialogs::show_message_dialog(
                        conn,
                        screen_num,
                        ctx,
                        "Network & Folder Sharing",
                        &msg,
                        MsgKind::Error,
                        &mut repaint,
                    );
                    dirty = true;
                } else if !outcome.fw_errors.is_empty() {
                    scroll_y = 0;
                    dirty = true;
                } else {
                    dirty = true;
                }
            }
        }

        // Folder picker finished: open Network access for the chosen folder.
        let picked = match pick_rx.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(res)) => {
                pick_rx = None;
                res
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                pick_rx = None;
                None
            }
            _ => None,
        };
        if let Some(picked) = picked {
            if st.gate.is_none() && !st.busy {
                let mut repaint = || {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                };
                dialogs::run_network_access(conn, screen_num, ctx, &picked, Some(&mut repaint));
                st.reload();
                dirty = true;
            }
        }

        // Handle IPC Unix socket requests (STATUS, GET, SET, SETMANY, SHOW, PING, QUIT)
        if let Some(ref mut srv) = line_server {
            let status_snapshot = st.status_map(ctx);
            let mut new_theme_setting: Option<String> = None;
            srv.poll_once(|line, _pid| {
                let hook_reply = cli::serve_hook(
                    line,
                    keys_table,
                    || config::read(&cfg_path),
                    |k, v| {
                        let mut changes = Map::new();
                        changes.insert(k.to_string(), v.clone());
                        config::merge_write(&cfg_path, &changes, &[], false)?;
                        if k == "theme" {
                            if let Some(s) = v.as_str() {
                                new_theme_setting = Some(s.to_string());
                                dirty = true;
                            }
                        }
                        Ok(())
                    },
                    || status_snapshot.clone(),
                );
                if let Some(r) = hook_reply {
                    return Some(r);
                }
                if let Some(rest) = line.strip_prefix("SHOW") {
                    let part = rest.trim();
                    if matches!(part, "shares" | "list") {
                        let max_s = (hit.content_h - hit.viewport_h).max(0);
                        scroll_y = hit.shares_sec_y.min(max_s);
                    }
                    window_geom::raise_and_activate(conn, win.root, win.window);
                    dirty = true;
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    should_quit = true;
                    return Some("OK".to_string());
                }
                None
            });
            if let Some(ts) = new_theme_setting {
                ctx.theme_setting = ts;
            }
        }
        if should_quit {
            break 'ev;
        }

        // Drain X11 events
        while let Some(ev) = ctx.poll_event(conn) {
            if let Some(ch) = win_scale.on_event(conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                ctx.scale = scale;
                ctx.icons.clear();
                cursors.release(conn);
                cursors = CursorManager::new(conn, screen_num, scale);
                let min_w = px(560, scale) as u32;
                let min_h = px(420, scale) as u32;
                let mut hints = [0u32; 18];
                hints[0] = 1 << 4; // PMinSize
                hints[5] = min_w;
                hints[6] = min_h;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    win.window,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                scroll_y = ((scroll_y as f32) * ratio).round().max(0.0) as i32;
                dragging_sb = false;
                hover_mx = -1;
                hover_my = -1;
                dirty = true;
            }
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                }
                Event::SelectionRequest(req) => {
                    let _ = clip.handle_selection_request(conn, &req);
                }
                Event::SelectionClear(ev) => clip.handle_selection_clear(&ev),
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as i32 != cur_w || e.height as i32 != cur_h {
                        cur_w = e.width as i32;
                        cur_h = e.height as i32;
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    hover_mx = e.event_x as i32;
                    hover_my = e.event_y as i32;
                    if dragging_sb {
                        if let Some(thumb) = hit.scroll_thumb {
                            let usable = (hit.scroll_track.h - thumb.h).max(1);
                            let rel = (hover_my - drag_sb_off - hit.scroll_track.y).clamp(0, usable);
                            let max_s = (hit.content_h - hit.viewport_h).max(0);
                            scroll_y = ((rel as f64 / usable as f64) * max_s as f64).round() as i32;
                        }
                    } else {
                        let view_top = px(68, scale);
                        let view_bot = cur_h - px(54, scale);
                        let in_body = hover_my >= view_top && hover_my <= view_bot;
                        let on_interactive = hit.refresh_btn.contains(hover_mx, hover_my)
                            || hit.cancel_btn.contains(hover_mx, hover_my)
                            || (st.is_dirty() && st.gate.is_none() && hit.save_btn.contains(hover_mx, hover_my))
                            || (in_body
                                && (hit.copy_host_btn.contains(hover_mx, hover_my)
                                    || (st.discovery_enabled() && hit.toggle_disc.contains(hover_mx, hover_my))
                                    || (st.filesharing_enabled() && hit.toggle_fs.contains(hover_mx, hover_my))
                                    || (st.protected_enabled() && hit.toggle_prot.contains(hover_mx, hover_my))
                                    || (st.public_enabled() && hit.toggle_pub.contains(hover_mx, hover_my))
                                    || (st.root_allowed() && hit.pw_btn.contains(hover_mx, hover_my))
                                    || (st.gate.is_none() && hit.add_share_btn.contains(hover_mx, hover_my))
                                    || hit.share_rows.iter().any(|r| {
                                        r.copy_btn.contains(hover_mx, hover_my)
                                            || (st.gate.is_none()
                                                && (r.adv_btn.contains(hover_mx, hover_my)
                                                    || r.stop_btn.contains(hover_mx, hover_my)))
                                    })));
                        let kind = if st.busy {
                            CursorKind::Wait
                        } else if on_interactive {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        };
                        cursors.set(conn, win.window, kind);
                    }
                    dirty = true;
                }
                Event::LeaveNotify(e) if e.event == win.window => {
                    hover_mx = -1;
                    hover_my = -1;
                    dirty = true;
                }
                Event::ButtonPress(e) if e.event == win.window => {
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    if let Some(dir) = WheelCoalescer::dir_from_button(e.detail) {
                        let step = px(18, scale);
                        let max_s = (hit.content_h - hit.viewport_h).max(0);
                        scroll_y = (scroll_y - dir * step).clamp(0, max_s);
                        dirty = true;
                    } else if e.detail == 1 {
                        if let Some(thumb) = hit.scroll_thumb {
                            if thumb.contains(mx, my) {
                                dragging_sb = true;
                                drag_sb_off = my - thumb.y;
                            } else if hit.scroll_track.contains(mx, my) {
                                let max_s = (hit.content_h - hit.viewport_h).max(0);
                                let step = (hit.viewport_h * 3) / 4;
                                if my < thumb.y {
                                    scroll_y = (scroll_y - step).max(0);
                                } else {
                                    scroll_y = (scroll_y + step).min(max_s);
                                }
                                dirty = true;
                            }
                        }
                    } else if e.detail == 3 {
                        let view_top = px(68, scale);
                        let view_bot = cur_h - px(54, scale);
                        if my >= view_top && my <= view_bot {
                            for row in &hit.share_rows {
                                if row.row_rect.contains(mx, my) {
                                    let idx = row.idx;
                                    let sh_path = st.shares[idx].path.clone();
                                    let sh_np = shares::network_path(&st.shares[idx].name, None);
                                    let can_edit = st.gate.is_none();
                                    let items = vec![
                                        MenuItem::action("adv", i18n::tr("Advanced Sharing..."))
                                            .with_enabled(can_edit),
                                        MenuItem::action("copy", i18n::tr("Copy network path")),
                                        MenuItem::Separator,
                                        MenuItem::action("stop", i18n::tr("Stop sharing"))
                                            .with_enabled(can_edit)
                                            .with_danger(),
                                    ];
                                    let (ox, oy) = dialogs::window_origin(conn, win.root, win.window);
                                    let light = ctx.palette().light;
                                    let mut repaint = || {
                                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                                    };
                                    if let Some(act) = show_context_menu_with_expose(
                                        conn,
                                        screen_num,
                                        &mut ctx.text,
                                        &mut ctx.icons,
                                        &items,
                                        ox + mx,
                                        oy + my,
                                        scale,
                                        None,
                                        Some(light),
                                        Some(&mut repaint),
                                    ) {
                                        match act.as_str() {
                                            "copy" => {
                                                clip.set_text(conn, win.window, sh_np);
                                                st.copy_share_until =
                                                    Some((idx, Instant::now() + Duration::from_secs(2)));
                                            }
                                            "adv" if can_edit => {
                                                let mut rp2 = || {
                                                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                                                };
                                                dialogs::run_advanced_sharing(
                                                    conn,
                                                    screen_num,
                                                    ctx,
                                                    Path::new(&sh_path),
                                                    Some(&mut rp2),
                                                );
                                                st.reload();
                                            }
                                            "stop" if can_edit => {
                                                let mut rp2 = || {
                                                    let _ = surf.present(conn, win.window, win.gc, win.depth);
                                                };
                                                dialogs::run_stop_sharing(
                                                    conn,
                                                    screen_num,
                                                    ctx,
                                                    Path::new(&sh_path),
                                                    Some(&mut rp2),
                                                );
                                                st.reload();
                                            }
                                            _ => {}
                                        }
                                    }
                                    dirty = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    if dragging_sb {
                        dragging_sb = false;
                        continue;
                    }
                    let mx = e.event_x as i32;
                    let my = e.event_y as i32;
                    let view_top = px(68, scale);
                    let view_bot = cur_h - px(54, scale);

                    if hit.cancel_btn.contains(mx, my) {
                        if st.is_dirty() {
                            st.wanted = st.initial;
                            dirty = true;
                        } else {
                            break 'ev;
                        }
                    } else if hit.refresh_btn.contains(mx, my) && !st.busy {
                        st.fw_errors.clear();
                        st.reload();
                        dirty = true;
                    } else if hit.save_btn.contains(mx, my)
                        && st.is_dirty()
                        && st.gate.is_none()
                        && !st.busy
                    {
                        if let (Some(w), Some(i)) = (st.wanted, st.initial) {
                            let fw_allowed = st.fw_state.as_ref().and_then(FirewallState::allowed_opt);
                            let steps = build_save_plan(w, i, fw_allowed);
                            if steps.is_empty() {
                                st.initial = st.wanted;
                                dirty = true;
                            } else {
                                let turning_prot_off = steps.iter().any(|s| {
                                    matches!(s, SaveStep::RootBool("SetPasswordProtected", false))
                                });
                                let proceed = if turning_prot_off {
                                    let guest_shares = st
                                        .conf
                                        .as_ref()
                                        .map(shares::own_share_network_paths)
                                        .unwrap_or_default();
                                    let mut repaint = || {
                                        let _ = surf.present(conn, win.window, win.gc, win.depth);
                                    };
                                    dialogs::show_protection_off_dialog(
                                        conn,
                                        screen_num,
                                        ctx,
                                        &guest_shares,
                                        &mut repaint,
                                    )
                                } else {
                                    true
                                };
                                if proceed {
                                    st.busy = true;
                                    st.fw_errors.clear();
                                    save_rx = Some(dbus_client::spawn_save_steps(steps));
                                    dirty = true;
                                }
                            }
                        }
                    } else if my >= view_top && my <= view_bot {
                        if hit.copy_host_btn.contains(mx, my) {
                            let host = if st.host.is_empty() {
                                "WORKSTATION"
                            } else {
                                st.host.as_str()
                            };
                            clip.set_text(conn, win.window, format!("\\\\{host}"));
                            st.copy_host_until = Some(Instant::now() + Duration::from_secs(2));
                            dirty = true;
                        } else if st.discovery_enabled() && hit.toggle_disc.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.discovery = !w.discovery;
                                dirty = true;
                            }
                        } else if st.filesharing_enabled() && hit.toggle_fs.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.filesharing = !w.filesharing;
                                dirty = true;
                            }
                        } else if st.protected_enabled() && hit.toggle_prot.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.protected = !w.protected;
                                dirty = true;
                            }
                        } else if st.public_enabled() && hit.toggle_pub.contains(mx, my) {
                            if let Some(ref mut w) = st.wanted {
                                w.public = !w.public;
                                dirty = true;
                            }
                        } else if st.root_allowed() && hit.pw_btn.contains(mx, my) {
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            dialogs::run_password_dialog(conn, screen_num, ctx, Some(&mut repaint));
                            st.svc = dbus_client::get_service_state();
                            dirty = true;
                        } else if st.gate.is_none()
                            && !st.busy
                            && hit.add_share_btn.contains(mx, my)
                        {
                            if pick_rx.is_none() {
                                let (tx, rx) = std::sync::mpsc::channel();
                                std::thread::spawn(move || {
                                    let _ = tx.send(pick_folder_to_share());
                                });
                                pick_rx = Some(rx);
                            }
                        } else {
                            for row in &hit.share_rows {
                                let idx = row.idx;
                                if row.copy_btn.contains(mx, my) {
                                    if let Some(sh) = st.shares.get(idx) {
                                        let np = shares::network_path(&sh.name, None);
                                        clip.set_text(conn, win.window, np);
                                        st.copy_share_until =
                                            Some((idx, Instant::now() + Duration::from_secs(2)));
                                        dirty = true;
                                    }
                                    break;
                                } else if st.gate.is_none()
                                    && !st.busy
                                    && row.adv_btn.contains(mx, my)
                                {
                                    if let Some(p) = st.shares.get(idx).map(|s| PathBuf::from(&s.path))
                                    {
                                        let mut repaint = || {
                                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                                        };
                                        dialogs::run_advanced_sharing(
                                            conn,
                                            screen_num,
                                            ctx,
                                            &p,
                                            Some(&mut repaint),
                                        );
                                        st.reload();
                                        dirty = true;
                                    }
                                    break;
                                } else if st.gate.is_none()
                                    && !st.busy
                                    && row.stop_btn.contains(mx, my)
                                {
                                    if let Some(p) = st.shares.get(idx).map(|s| PathBuf::from(&s.path))
                                    {
                                        let mut repaint = || {
                                            let _ = surf.present(conn, win.window, win.gc, win.depth);
                                        };
                                        dialogs::run_stop_sharing(
                                            conn,
                                            screen_num,
                                            ctx,
                                            &p,
                                            Some(&mut repaint),
                                        );
                                        st.reload();
                                        dirty = true;
                                    }
                                    break;
                                } else if row.row_rect.contains(mx, my) {
                                    let now_c = Instant::now();
                                    let dbl = last_click.is_some_and(|(t, prev)| {
                                        prev == idx && now_c.duration_since(t) < Duration::from_millis(400)
                                    });
                                    last_click = Some((now_c, idx));
                                    if dbl && st.gate.is_none() {
                                        if let Some(p) =
                                            st.shares.get(idx).map(|s| PathBuf::from(&s.path))
                                        {
                                            let mut repaint = || {
                                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                                            };
                                            dialogs::run_advanced_sharing(
                                                conn,
                                                screen_num,
                                                ctx,
                                                &p,
                                                Some(&mut repaint),
                                            );
                                            st.reload();
                                            dirty = true;
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let sym = keys.group0_keysym(e.detail);
                    let max_s = (hit.content_h - hit.viewport_h).max(0);
                    match sym {
                        XK_ESCAPE => {
                            break 'ev;
                        }
                        XK_F5 => {
                            st.fw_errors.clear();
                            st.reload();
                            dirty = true;
                        }
                        XK_F1 => {
                            let light = ctx.palette().light;
                            let info = nfua_common_rs::dialogs::AboutInfo {
                                app_name: i18n::tr("NFUA Network & Folder Sharing"),
                                version: "0.1.0",
                                summary: i18n::tr("Modern local-network folder sharing powered by Samba usershares and wsdd discovery."),
                                bullets: &[
                                    i18n::tr("Samba usershares with strict folder safety checks"),
                                    i18n::tr("Password-protected private networks by default"),
                                    i18n::tr("Polkit-gated root service (io.github.nfuaos.Sharing1)"),
                                ],
                                shortcuts: &[
                                    ("F5", i18n::tr("Refresh sharing and firewall status")),
                                    ("Up / Down", i18n::tr("Scroll sharing options")),
                                    ("PageUp / PageDown", i18n::tr("Scroll by page")),
                                    ("Esc", i18n::tr("Close window")),
                                ],
                                footer: "NFUA OS",
                            };
                            let mut repaint = || {
                                let _ = surf.present(conn, win.window, win.gc, win.depth);
                            };
                            nfua_common_rs::dialogs::show_about_dialog(
                                conn,
                                screen_num,
                                win.window,
                                &mut ctx.text,
                                scale,
                                light,
                                &info,
                                &mut repaint,
                            );
                            dirty = true;
                        }
                        XK_DOWN => {
                            scroll_y = (scroll_y + px(40, scale)).min(max_s);
                            dirty = true;
                        }
                        XK_UP => {
                            scroll_y = (scroll_y - px(40, scale)).max(0);
                            dirty = true;
                        }
                        XK_PAGE_DOWN => {
                            scroll_y = (scroll_y + (hit.viewport_h * 3) / 4).min(max_s);
                            dirty = true;
                        }
                        XK_PAGE_UP => {
                            scroll_y = (scroll_y - (hit.viewport_h * 3) / 4).max(0);
                            dirty = true;
                        }
                        XK_HOME => {
                            scroll_y = 0;
                            dirty = true;
                        }
                        XK_END => {
                            scroll_y = max_s;
                            dirty = true;
                        }
                        _ => {}
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    break 'ev;
                }
                _ => {}
            }
        }

        if ctx.refresh_theme() {
            if ctx.take_locale_changed() {
                window_geom::set_window_title(
                    conn,
                    win.window,
                    i18n::tr("Network & Folder Sharing"),
                );
            }
            dirty = true;
        }
        if should_quit {
            break 'ev;
        }
        if dirty {
            hit = render(&mut surf, ctx, &st, cur_w, cur_h, &mut scroll_y, hover_mx, hover_my);
        }
        if should_quit {
            break 'ev;
        }

        // Sleep until X11, the IPC socket, the theme watch or the next deadline wakes us:
        // no fixed tick while idle.
        let mut ipc_fds: Vec<std::os::fd::RawFd> = Vec::new();
        let mut ipc_tick: Option<Instant> = None;
        if let Some(ref srv) = line_server {
            ipc_fds.push(srv.listener_fd());
            let clients = srv.client_fds();
            if !clients.is_empty() {
                // A silent client is dropped after 5 s, which needs a tick to notice.
                ipc_tick = Some(Instant::now() + Duration::from_secs(1));
            }
            ipc_fds.extend(clients);
        }
        let wait_ms = dialogs::idle_timeout_ms(
            Instant::now(),
            &[st.copy_host_until, st.copy_share_until.map(|(_, t)| t), ipc_tick],
            save_rx.is_some() || pick_rx.is_some(),
            ctx.theme_watched(),
        );
        dialogs::wait_x11_or_timeout(conn, ctx, true, &ipc_fds, wait_ms);
    }

    if let Some(ref st_geom) = store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(conn, win.root, win.window)
        {
            let _ = st_geom.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    surf.release(conn);
    cursors.release(conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    0
}
