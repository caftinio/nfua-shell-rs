//! Main `System Properties` 5-tab X11 window (`500x568` logical -> `1000x1136` @ 200% HiDPI),
//! zero-flicker MIT-SHM rendering, NFUA OS 5.0 elevated cards & pill tabs, live `ThemeCache`
//! dark/light switching, `WindowGeomStore`, `CursorManager`, `WheelCoalescer`, `ClipboardManager`,
//! `context_menu`, `dialogs`, and non-blocking IPC socket handling.

use crate::i18n;
use crate::palette::{self, Palette};
use crate::sysbus::{self, HelperClient, HostnamedClient, SystemdClient};
use crate::sysinfo::{self, BackupRow, ComputerInfo, RemoteState};
use crate::remote_ssh;
use crate::ui_dialogs::{
    log_change, show_env_vars_dialog, show_message_dialog, show_name_changes_dialog,
    show_performance_dialog, show_profiles_dialog, show_red_warning_dialog, show_startup_dialog,
    MsgIcon, UiCtx,
};
use crate::widgets::{
    draw_banner, draw_button, draw_checkbox, draw_footer_bar, draw_link_button,
    draw_section_card, draw_tab_widget, draw_table, draw_text_input, draw_wrapped_text,
    ellipsize, spx, Rect, TableRowData, TableState, TextInputState,
    UI_FONT_LPX,
};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::LineServer;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::session;
use nfua_common_rs::shm_surface::{
    detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_LEFT, XK_RETURN, XK_RIGHT, XK_TAB,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask, PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const TABS: [&str; 5] = ["name", "hardware", "advanced", "protection", "remote"];
pub const TAB_TITLES: [&str; 5] = [
    "Computer Name",
    "Hardware",
    "Advanced",
    "System Protection",
    "Remote",
];

const XK_F1: u32 = 0xffbe;
const XK_KP_ENTER: u32 = 0xff8d;

#[derive(Debug, Clone)]
pub enum LaunchTarget {
    Tab(usize),
    Dialog(String),
}

pub fn settings_path() -> PathBuf {
    nfua_common_rs::paths::config_dir("sysprop")
        .unwrap_or_else(|_| {
            nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config)
                .join("nfua")
                .join("sysprop")
        })
        .join("settings.json")
}

pub fn app_keys() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "the look: follow the shell, or pin Dark / Light",
        ),
    );
    t.insert(
        "import_all",
        KeySpec::bool(
            true,
            "the sign-in importer also applies your other ~/.config/environment.d files to programs started from the desktop (off: only 99-nfua-sysprop.conf)",
        ),
    );
    t
}

pub fn effective_mode(theme_setting: &str, cache: &ThemeCache) -> ThemeMode {
    match theme_setting {
        "dark" => ThemeMode::Dark,
        "light" => ThemeMode::Light,
        _ => cache.snapshot().mode(ThemeTarget::Apps),
    }
}

#[derive(Default)]
struct MainHits {
    tabs: Vec<Rect>,
    // Name tab
    desc_input: Rect,
    full_name: Rect,
    workgroup: Rect,
    btn_netid: Rect,
    btn_change: Rect,
    link_tidy: Rect,
    // Hardware tab
    btn_devmgr: Rect,
    // Advanced tab
    btn_perf: Rect,
    btn_profiles: Rect,
    btn_startup: Rect,
    btn_env: Rect,
    // Protection tab
    btn_restore: Rect,
    backups_table: Rect,
    btn_configure: Rect,
    btn_create: Rect,
    // Remote tab
    chk_remote_auto: Rect,
    btn_remote_toggle: Rect,
    btn_remote_open_host: Rect,
    btn_remote_fw: Rect,
    btn_remote_open_client: Rect,
    btn_rem_services: Rect,
    chk_ssh: Rect,
    btn_ssh_copy: Rect,
    // Strip
    btn_ok: Rect,
    btn_cancel: Rect,
    btn_apply: Rect,
}

#[derive(Clone)]
enum ProtRow {
    Restore(Value),
    Backup(Box<BackupRow>),
}

struct AppState {
    active_tab: usize,
    theme_setting: String,
    import_all: bool,
    gate: Option<String>,
    helper_installed: bool,
    info: ComputerInfo,
    pretty0: String,
    pretty_err: Option<String>,
    desc_in: TextInputState,
    desc_focused: bool,
    has_devmgr: bool,
    restore_st: Option<Value>,
    prot_rows: Vec<ProtRow>,
    prot_tbl: TableState,
    remote_st: RemoteState,
    /// "Enable SSH access" turning on / off in the background (Remote tab).
    ssh_job: Option<crate::ssh_install::SshAccessJob>,
    /// What the last SSH job left to say (translated), shown under the SSH status.
    ssh_note: Option<String>,
    /// `ssh user@address` for this computer while SSH access is on.
    ssh_connect: Option<String>,
    /// The connect command was just copied (the button says so until the next refresh).
    ssh_copied: bool,
    /// The Remote tab readout running on its worker thread.
    remote_refresh: Option<RemoteRefresh>,
    /// Another refresh was asked for while one was running.
    remote_again: bool,
    hovered_tab: Option<usize>,
    hovered_id: Option<&'static str>,
    restart_needed: bool,
}

impl AppState {
    fn should_isolate_probes() -> bool {
        cfg!(test)
            || nfua_common_rs::paths::in_test()
            || std::env::var_os("NFUA_SYSPROP_ISOLATED").is_some()
    }

    fn load(initial_tab: usize) -> Self {
        let isolated = Self::should_isolate_probes();
        let cfg = config::read(&settings_path());
        let theme_setting = cfg
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("follow")
            .to_string();
        let import_all = cfg
            .get("import_all")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let gate = if isolated { Some("isolated".to_string()) } else { sysbus::gate() };
        let helper_installed = if isolated { false } else { HelperClient.installed() };
        let info = if isolated {
            ComputerInfo::default()
        } else {
            sysinfo::computer()
        };
        let (pretty0, pretty_err) = if isolated {
            (String::new(), None)
        } else {
            sysinfo::pretty()
        };
        let mut desc_in = TextInputState::new(&pretty0, 64);
        desc_in.enabled = gate.is_none() && pretty_err.is_none();

        let restore_st = if isolated { None } else { sysinfo::restore_status() };
        let mut prot_rows = Vec::new();
        if let Some(ref rst) = restore_st {
            prot_rows.push(ProtRow::Restore(rst.clone()));
        }
        if !isolated {
            for b in sysinfo::backup_rows() {
                prot_rows.push(ProtRow::Backup(Box::new(b)));
            }
        }
        let prot_tbl = TableState {
            selected: if prot_rows.is_empty() { None } else { Some(0) },
            ..TableState::default()
        };
        let remote_st = if isolated { RemoteState::default() } else { sysinfo::remote() };
        let ssh_connect = ssh_connect_line(&remote_st);

        Self {
            active_tab: initial_tab.min(TABS.len() - 1),
            theme_setting,
            import_all,
            gate,
            helper_installed,
            info,
            pretty0,
            pretty_err,
            desc_in,
            desc_focused: false,
            has_devmgr: sysinfo::tool("nfua-devmgr").is_some(),
            restore_st,
            prot_rows,
            prot_tbl,
            remote_st,
            ssh_job: None,
            ssh_note: None,
            ssh_connect,
            ssh_copied: false,
            remote_refresh: None,
            remote_again: false,
            hovered_tab: None,
            hovered_id: None,
            restart_needed: false,
        }
    }

    fn refresh_name(&mut self) {
        self.info = sysinfo::computer();
        let (p, err) = sysinfo::pretty();
        self.pretty0 = p.clone();
        self.pretty_err = err;
        self.desc_in.set_text(p);
        self.desc_in.enabled = self.gate.is_none() && self.pretty_err.is_none();
    }

    fn refresh_protection(&mut self) {
        self.restore_st = sysinfo::restore_status();
        self.prot_rows.clear();
        if let Some(ref rst) = self.restore_st {
            self.prot_rows.push(ProtRow::Restore(rst.clone()));
        }
        for b in sysinfo::backup_rows() {
            self.prot_rows.push(ProtRow::Backup(Box::new(b)));
        }
        if self.prot_rows.is_empty() {
            self.prot_tbl.selected = None;
        } else {
            self.prot_tbl.selected = Some(self.prot_tbl.selected.unwrap_or(0).min(self.prot_rows.len() - 1));
        }
    }

    /// Read the Remote tab again (on a worker: it runs systemctl and the firewall listing) and
    /// clear what the last SSH job said.
    fn refresh_remote(&mut self) {
        self.ssh_note = None;
        self.ssh_copied = false;
        self.request_remote();
    }

    fn request_remote(&mut self) {
        if self.remote_refresh.is_some() {
            self.remote_again = true;
            return;
        }
        match RemoteRefresh::start() {
            Ok(r) => self.remote_refresh = Some(r),
            Err(_) => {
                // No thread or pipe: read it here once rather than not at all.
                self.remote_st = sysinfo::remote();
                self.ssh_connect = ssh_connect_line(&self.remote_st);
            }
        }
    }

    /// Take a finished Remote readout; `true` when something new arrived.
    fn take_remote(&mut self) -> bool {
        let Some(fresh) = self.remote_refresh.as_ref().and_then(RemoteRefresh::try_take) else {
            return false;
        };
        self.remote_refresh = None;
        (self.remote_st, self.ssh_connect) = fresh;
        if std::mem::take(&mut self.remote_again) {
            self.request_remote();
        }
        true
    }

    fn desc_changed(&self) -> bool {
        self.desc_in.enabled && self.desc_in.text.trim() != self.pretty0
    }

    fn restore_enabled(&self, create: bool) -> bool {
        let Some(ref st) = self.restore_st else {
            return false;
        };
        if st.get("error").is_some() || !sysinfo::restore_helper_ok(st) {
            return false;
        }
        if create {
            if self.gate.is_some() {
                return false;
            }
            if st.get("running").and_then(Value::as_bool).unwrap_or(false) {
                return false;
            }
            if !st.get("protection").and_then(Value::as_bool).unwrap_or(false) {
                return false;
            }
        }
        true
    }

    fn status_json(&self, cache: &ThemeCache) -> Map<String, Value> {
        let mode = effective_mode(&self.theme_setting, cache);
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert("tab".into(), json!(TABS[self.active_tab]));
        m.insert("dialogs".into(), json!([]));
        m.insert("gate".into(), json!(self.gate));
        m.insert("changes_allowed".into(), json!(self.gate.is_none()));
        m.insert("helper_installed".into(), json!(self.helper_installed));
        m.insert("helper_current".into(), json!(sysbus::helper_copy_exists().map(|_| true)));
        m.insert("import_all".into(), json!(self.import_all));
        m.insert("theme".into(), json!(mode.as_str()));
        m.insert("theme_which".into(), json!("apps"));
        m.insert("theme_setting".into(), json!(self.theme_setting));
        m
    }
}

/// The Remote tab readout on a worker thread; it wakes the main `poll(2)` loop when done.
struct RemoteRefresh {
    rx: std::sync::mpsc::Receiver<(RemoteState, Option<String>)>,
    wake_r: std::os::fd::OwnedFd,
}

impl RemoteRefresh {
    fn start() -> std::io::Result<Self> {
        let (wake_r, wake_w) = crate::ssh_install::pipe_cloexec()?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("sysprop-remote-read".into()).spawn(move || {
            let st = sysinfo::remote();
            let line = ssh_connect_line(&st);
            let _ = tx.send((st, line));
            crate::ssh_install::poke(wake_w.as_raw_fd());
        })?;
        Ok(Self { rx, wake_r })
    }

    fn wake_fd(&self) -> i32 {
        self.wake_r.as_raw_fd()
    }

    fn try_take(&self) -> Option<(RemoteState, Option<String>)> {
        let mut buf = [0u8; 16];
        // SAFETY: reads into a valid buffer from our non-blocking pipe end.
        while unsafe { libc::read(self.wake_r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        self.rx.try_recv().ok()
    }
}

/// `ssh <user>@<lan address>` while SSH access is on (read live, never stored).
fn ssh_connect_line(st: &RemoteState) -> Option<String> {
    if nfua_common_rs::paths::in_test() {
        return None;
    }
    remote_ssh::access_on(&st.ssh).then(crate::ssh_connect::connect_command_live).flatten()
}

/// systemd on the system bus; every call may ask polkit for the password.
struct SystemSshOps;

fn sd_err(e: sysbus::ServiceError) -> remote_ssh::PkgError {
    remote_ssh::PkgError { kind: e.kind, message: e.message, tail: e.detail }
}

impl remote_ssh::SshOps for SystemSshOps {
    fn enable(&self, unit: &str) -> Result<(), remote_ssh::PkgError> {
        SystemdClient::new(false).enable(unit).map_err(sd_err)
    }
    fn disable(&self, unit: &str) -> Result<(), remote_ssh::PkgError> {
        SystemdClient::new(false).disable(unit).map_err(sd_err)
    }
    fn start(&self, unit: &str) -> Result<(), remote_ssh::PkgError> {
        SystemdClient::new(false).start_and_wait(unit).map_err(sd_err)
    }
    fn stop(&self, unit: &str) -> Result<(), remote_ssh::PkgError> {
        SystemdClient::new(false).stop_and_wait(unit).map_err(sd_err)
    }
}

/// The work of an SSH access job; every D-Bus client is built on the worker thread.
fn ssh_access_work(action: remote_ssh::AccessAction) -> crate::ssh_install::AccessWork {
    Box::new(move |stage| {
        let pkg = crate::ssh_install::HelperPkg::system()?;
        let fw = crate::ssh_firewall::HelperFirewall::system()?;
        // A VPN or VM bridge holding the default route says nothing about the LAN's type.
        let iface = crate::ssh_connect::default_route_iface_live().filter(|i| !crate::ssh_connect::virtual_iface(i));
        let state = sysinfo::ssh_remote_state;
        let c = remote_ssh::Clients { pkg: &pkg, ops: &SystemSshOps, fw: &fw, state: &state, lan_iface: iface.as_deref() };
        match action {
            remote_ssh::AccessAction::Enable => remote_ssh::enable_access(None, true, &c, stage),
            remote_ssh::AccessAction::Disable => remote_ssh::disable_access(None, true, &c, stage),
        }
    })
}

/// What the window says after an SSH access job: a quiet note under the status (translated),
/// and / or a dialog (body, detail, icon). A closed password dialog stays silent; the checkbox
/// shows the real state again after the refresh.
type SshDialog = (String, Option<String>, MsgIcon);

/// Most rows a note under the SSH status may wrap to.
const SSH_NOTE_ROWS: usize = 3;

fn ssh_job_report(
    action: remote_ssh::AccessAction,
    result: &Result<remote_ssh::AccessOutcome, remote_ssh::PkgError>,
) -> (Option<String>, Option<SshDialog>) {
    use crate::ssh_firewall::FwStep;
    use remote_ssh::AccessAction::{Disable, Enable};
    let out = match result {
        Err(e) if e.dismissed() => return (None, None),
        // Closed part-way, with a consistent state: a quiet note says what it is.
        Err(e) if e.kind == "Interrupted" => return (Some(i18n::tr_dyn(&e.message).into_owned()), None),
        Err(e) => {
            let head = match action {
                Enable => i18n::tr("Could not turn on SSH access.\n\n{0}"),
                Disable => i18n::tr("Could not turn off SSH access.\n\n{0}"),
            };
            let tail = e.display();
            let detail = tail.get(e.message.len()..).map(str::trim).filter(|d| !d.is_empty()).map(i18n::ssh_detail_tr);
            return (None, Some((head.replace("{0}", &i18n::tr_dyn(&e.message)), detail, MsgIcon::Error)));
        }
        Ok(out) => out,
    };
    match (action, &out.firewall) {
        (Enable, FwStep::Failed(m)) => {
            let body = i18n::tr("SSH access is on, but the firewall rule for port 22/tcp could not be added.\n\n{0}");
            (None, Some((body.replace("{0}", &i18n::tr_dyn(m)), None, MsgIcon::Warning)))
        }
        (Disable, FwStep::Failed(m)) => {
            let body = i18n::tr("SSH access is off, but the firewall rule for port 22/tcp could not be removed.\n\n{0}");
            (None, Some((body.replace("{0}", &i18n::tr_dyn(m)), None, MsgIcon::Warning)))
        }
        (Enable, FwStep::Dismissed) => {
            (Some(i18n::tr("SSH is on; port 22/tcp was not opened in the firewall (password window closed).").into()), None)
        }
        (Disable, FwStep::Dismissed) => {
            (Some(i18n::tr("SSH is off; the firewall rule for port 22/tcp was kept (password window closed).").into()), None)
        }
        (Disable, FwStep::Removed { still_allowed: true, .. } | FwStep::NothingToRemove { still_allowed: true }) => {
            (Some(i18n::tr("SSH is off; other firewall rules still allow port 22/tcp.").into()), None)
        }
        (Enable, FwStep::Added(_) | FwStep::Updated | FwStep::AlreadyAllowed) if out.blocked_here => (
            Some(i18n::tr("SSH is on. This network is Public, so the firewall still blocks SSH here; set it to Private in the firewall to allow it.").into()),
            None,
        ),
        _ => (None, None),
    }
}

/// The window is closing while SSH access changes: a package job finishes on its own in the
/// helper, but the remaining steps would not run. `true` = close anyway.
#[allow(clippy::too_many_arguments)]
fn confirm_close_during_install(
    conn: &RustConnection,
    screen_num: usize,
    depth: u8,
    scale: f32,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    cursors: &mut CursorManager,
    keys: &PhysicalKeys,
    pal: Palette,
    geom_store: &WindowGeomStore,
    win: Window,
    surf: &ShmSurface,
    gc: u32,
) -> bool {
    let mut ctx = UiCtx { conn, screen_num, depth, scale, text, icons, clip, cursors, keys, pal, geom_store };
    let mut repaint_host = |c: &RustConnection| {
        let _ = surf.present(c, win, gc, depth);
    };
    show_message_dialog(
        &mut ctx,
        Some(win),
        i18n::tr("System Properties"),
        i18n::tr("SSH access is still being changed."),
        Some(i18n::tr("If you close System Properties now, a package installation in progress finishes, but the remaining steps (starting the server, the firewall rule) are not done.")),
        MsgIcon::Warning,
        &[("wait", i18n::tr("Wait")), ("close", i18n::tr("Close anyway"))],
        "wait",
        &mut repaint_host,
    )
    .as_deref()
        == Some("close")
}

#[allow(clippy::too_many_arguments)]
fn paint_main(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &AppState,
    w: i32,
    h: i32,
    scale: f32,
    pal: &Palette,
    hits: &mut MainHits,
) {
    *hits = MainHits::default();
    surf.clear(pal.dialog);

    let pad = spx(12, scale);
    let top_pad = spx(10, scale);
    let footer_h = spx(48, scale);
    let body_bottom = h - footer_h;
    let titles = [
        i18n::tr(TAB_TITLES[0]),
        i18n::tr(TAB_TITLES[1]),
        i18n::tr(TAB_TITLES[2]),
        i18n::tr(TAB_TITLES[3]),
        i18n::tr(TAB_TITLES[4]),
    ];
    let (tab_rects, pane) = draw_tab_widget(
        surf,
        text,
        pad,
        top_pad,
        w - pad * 2,
        body_bottom - top_pad - spx(8, scale),
        &titles,
        state.active_tab,
        state.hovered_tab,
        scale,
        pal,
    );
    hits.tabs = tab_rects;

    let bh = spx(28, scale);
    let gap_c = spx(10, scale);
    match state.active_tab {
        0 => {
            // ---- Computer Name ----
            let x = pane.x;
            let pw = pane.w;
            let mut cy = pane.y;

            let id_h = spx(226, scale);
            let inner = draw_section_card(
                surf,
                text,
                Rect::new(x, cy, pw, id_h),
                i18n::tr("Computer Identity"),
                Some(i18n::tr("NFUA OS uses this information to identify your computer on the network")),
                scale,
                pal,
                true,
            );
            let isz = spx(32, scale);
            palette::draw_monitor_icon(surf, inner.x, inner.y, isz, pal, false);
            let lbl_x = inner.x + isz + spx(12, scale);
            let desc_lbl = i18n::tr("Description:");
            let lbl_w = (text.measure_width(desc_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(10, scale))
                .max(spx(124, scale))
                .min((inner.x + inner.w - lbl_x - spx(110, scale)).max(spx(80, scale)));
            let val_x = lbl_x + lbl_w;
            let val_w = (inner.x + inner.w - val_x).max(spx(110, scale));
            let (_, _, lh) = text.line_metrics(UI_FONT_LPX, scale, FontRole::UiRegular);
            let fld_h = spx(28, scale);
            let mut iy = inner.y;

            let desc_base = text.optical_baseline_y(iy, fld_h, UI_FONT_LPX, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                lbl_x,
                desc_base,
                val_x - spx(6, scale),
                desc_lbl,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            hits.desc_input = Rect::new(val_x, iy, val_w, fld_h);
            draw_text_input(
                surf,
                text,
                hits.desc_input,
                &state.desc_in,
                state.desc_focused,
                state.hovered_id == Some("desc"),
                scale,
                pal,
            );
            iy += fld_h + spx(6, scale);

            let ex_h = draw_wrapped_text(
                surf,
                text,
                val_x,
                iy,
                val_w,
                i18n::tr("For example: \"Kitchen Computer\" or \"Studio Workstation\"."),
                crate::widgets::SUB_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            iy += ex_h + spx(12, scale);

            let full_str = if !state.info.kernel_name.is_empty() {
                state.info.kernel_name.as_str()
            } else {
                state.info.static_name.as_str()
            };
            let full_lbl = i18n::tr("Full computer name:");
            let wg_lbl = i18n::tr("Workgroup:");
            let meta_x = inner.x;
            let meta_lbl_w = text
                .measure_width(full_lbl, UI_FONT_LPX, scale, FontRole::UiRegular)
                .max(text.measure_width(wg_lbl, UI_FONT_LPX, scale, FontRole::UiRegular))
                + spx(10, scale);
            let meta_val_x = meta_x + meta_lbl_w.max(spx(146, scale)).min((inner.w - spx(90, scale)).max(spx(146, scale)));
            let meta_val_w = (inner.x + inner.w - meta_val_x).max(spx(80, scale));
            let meta_row_h = lh + spx(4, scale);
            let meta_base1 = text.optical_baseline_y(iy, meta_row_h, UI_FONT_LPX, scale, FontRole::UiRegular);
            let meta_base1_b = text.optical_baseline_y(iy, meta_row_h, UI_FONT_LPX, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                meta_x,
                meta_base1,
                meta_val_x - spx(6, scale),
                full_lbl,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            let full_el = ellipsize(text, full_str, meta_val_w, UI_FONT_LPX, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                meta_val_x,
                meta_base1_b,
                inner.x + inner.w,
                &full_el,
                UI_FONT_LPX,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            hits.full_name = Rect::new(meta_val_x, iy, meta_val_w, meta_row_h);
            iy += lh + spx(8, scale);

            let wg_str = state
                .info
                .workgroup
                .as_deref()
                .unwrap_or_else(|| i18n::tr("WORKGROUP (Samba is not set up)"));
            let meta_base2 = text.optical_baseline_y(iy, meta_row_h, UI_FONT_LPX, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                meta_x,
                meta_base2,
                meta_val_x - spx(6, scale),
                wg_lbl,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            let wg_el = ellipsize(text, wg_str, meta_val_w, UI_FONT_LPX, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                meta_val_x,
                meta_base2,
                inner.x + inner.w,
                &wg_el,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.workgroup = Rect::new(meta_val_x, iy, meta_val_w, meta_row_h);

            cy += id_h + gap_c;

            // Card 2: Rename / Network ID actions
            let change_lbl = i18n::tr("Change...");
            let netid_lbl = i18n::tr("Network ID...");
            let change_txt = i18n::tr("To rename this computer or change its domain or workgroup, click Change.");
            let netid_txt = i18n::tr("To use a wizard to join a domain or workgroup, click Network ID.");
            let act_in_w = pw - spx(28, scale);
            let bw = text
                .measure_width(change_lbl, UI_FONT_LPX, scale, FontRole::UiRegular)
                .max(text.measure_width(netid_lbl, UI_FONT_LPX, scale, FontRole::UiRegular))
                .saturating_add(spx(38, scale))
                .max(spx(118, scale))
                .min((act_in_w / 2).max(spx(118, scale)));
            let txt_w = act_in_w - bw - spx(12, scale);
            let h2 = crate::widgets::measure_wrapped_height(text, change_txt, txt_w, UI_FONT_LPX, scale, FontRole::UiRegular);
            let h1 = crate::widgets::measure_wrapped_height(text, netid_txt, txt_w, UI_FONT_LPX, scale, FontRole::UiRegular);
            let row2_h = h2.max(bh);
            let row1_h = h1.max(bh);
            let act_h = spx(134, scale).max(spx(38, scale) + row2_h + spx(12, scale) + row1_h + spx(14, scale));
            let act_in = draw_section_card(
                surf,
                text,
                Rect::new(x, cy, pw, act_h),
                i18n::tr("Name & Workgroup Settings"),
                None,
                scale,
                pal,
                true,
            );
            let mut ay = act_in.y;

            draw_wrapped_text(
                surf,
                text,
                act_in.x,
                ay,
                txt_w,
                change_txt,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let change_en = state.gate.is_none() && state.helper_installed;
            hits.btn_change = Rect::new(act_in.x + act_in.w - bw, ay + (row2_h - bh) / 2, bw, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_change,
                change_lbl,
                scale,
                pal,
                change_en,
                false,
                state.hovered_id == Some("change"),
                false,
                true,
            );
            ay += row2_h + spx(12, scale);

            draw_wrapped_text(
                surf,
                text,
                act_in.x,
                ay,
                txt_w,
                netid_txt,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            hits.btn_netid = Rect::new(act_in.x + act_in.w - bw, ay + (row1_h - bh) / 2, bw, bh);
            draw_button(surf, text, icons, hits.btn_netid, netid_lbl, scale, pal, false, false, false, false, false);

            cy += act_h + gap_c;

            // Optional pending restart banner or tidy /etc/hosts link
            if state.info.pending {
                let ptxt = i18n::tr("Restart required to apply the new computer name ({0}).")
                    .replace("{0}", &state.info.static_name);
                let br = draw_banner(surf, text, x, cy, pw, &ptxt, pal.warn_bg, pal.warn_line, pal.text, scale);
                cy = br.y + br.h + spx(8, scale);
            }
            if state.info.tidy {
                let lbl = i18n::tr("Remove the old name {0} from /etc/hosts")
                    .replace("{0}", &state.info.old_name);
                hits.link_tidy = draw_link_button(
                    surf,
                    text,
                    icons,
                    x,
                    cy,
                    pw,
                    &lbl,
                    scale,
                    pal,
                    change_en,
                    state.hovered_id == Some("tidy"),
                    true,
                );
            }
        }
        1 => {
            // ---- Hardware ----
            let x = pane.x;
            let pw = pane.w;
            let cy = pane.y;
            let gh = spx(156, scale);
            let inner = draw_section_card(
                surf,
                text,
                Rect::new(x, cy, pw, gh),
                i18n::tr("Device Manager"),
                Some(i18n::tr("Inspect installed hardware devices, drivers, and power states")),
                scale,
                pal,
                true,
            );
            let isz = spx(32, scale);
            palette::draw_devmgr_icon(surf, inner.x, inner.y, isz);
            draw_wrapped_text(
                surf,
                text,
                inner.x + isz + spx(12, scale),
                inner.y,
                inner.w - isz - spx(12, scale),
                i18n::tr("The Device Manager lists all the hardware devices installed on your computer. Use it to inspect properties or enable and disable devices."),
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let dm_lbl = i18n::tr("Device Manager");
            let bw = (text.measure_width(dm_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(26, scale))
                .max(spx(142, scale))
                .min(inner.w);
            hits.btn_devmgr = Rect::new(inner.x + inner.w - bw, inner.y + inner.h - bh, bw, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_devmgr,
                dm_lbl,
                scale,
                pal,
                state.has_devmgr,
                false,
                state.hovered_id == Some("devmgr"),
                false,
                false,
            );
        }
        2 => {
            // ---- Advanced ----
            let x = pane.x;
            let pw = pane.w;
            let mut cy = pane.y;
            cy += draw_wrapped_text(
                surf,
                text,
                x + spx(2, scale),
                cy,
                pw - spx(4, scale),
                i18n::tr("Administrator privileges are required for system-wide settings below."),
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            cy += spx(10, scale);
            let specs: &[(&str, &str, &str, i32)] = &[
                ("perf", "Performance", "Visual effects, processor scheduling, memory usage, and virtual memory", 104),
                ("profiles", "User Profiles", "Desktop settings related to your sign-in", 96),
                ("startup", "Startup and Recovery", "System startup, boot timer, and dual-boot clock settings", 96),
            ];
            let set_lbl = i18n::tr("Settings...");
            let bw = (text.measure_width(set_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(26, scale))
                .max(spx(104, scale))
                .min((pw / 2).max(spx(104, scale)));
            for &(key, title, desc, h_log) in specs {
                let gh = spx(h_log, scale);
                let gr = Rect::new(x, cy, pw, gh);
                let inner = draw_section_card(surf, text, gr, i18n::tr(title), None, scale, pal, true);
                let desc_w = inner.w - bw - spx(12, scale);
                draw_wrapped_text(surf, text, inner.x, inner.y, desc_w, i18n::tr(desc), UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
                let br = Rect::new(inner.x + inner.w - bw, inner.y + inner.h - bh, bw, bh);
                draw_button(surf, text, icons, br, set_lbl, scale, pal, true, false, state.hovered_id == Some(key), false, false);
                match key {
                    "perf" => hits.btn_perf = br,
                    "profiles" => hits.btn_profiles = br,
                    _ => hits.btn_startup = br,
                }
                cy += gh + gap_c;
            }
            let env_lbl = i18n::tr("Environment Variables...");
            let env_w = (text.measure_width(env_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(26, scale))
                .max(spx(186, scale))
                .min(pw);
            let env_h = spx(30, scale);
            hits.btn_env = Rect::new(x + pw - env_w, cy + spx(4, scale), env_w, env_h);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_env,
                env_lbl,
                scale,
                pal,
                true,
                false,
                state.hovered_id == Some("env"),
                false,
                false,
            );
        }
        3 => {
            // ---- System Protection ----
            let x = pane.x;
            let pw = pane.w;
            let mut cy = pane.y;

            let g1_h = spx(122, scale);
            let in1 = draw_section_card(
                surf,
                text,
                Rect::new(x, cy, pw, g1_h),
                i18n::tr("System Restore"),
                Some(i18n::tr("Undo unwanted system changes using restore points")),
                scale,
                pal,
                true,
            );
            let isz = spx(30, scale);
            palette::draw_drive_icon(surf, in1.x, in1.y, isz);
            let rest_lbl = i18n::tr("System Restore...");
            let rbw = (text.measure_width(rest_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(26, scale))
                .max(spx(136, scale))
                .min((in1.w / 2).max(spx(136, scale)));
            draw_wrapped_text(
                surf,
                text,
                in1.x + isz + spx(10, scale),
                in1.y,
                in1.w - isz - rbw - spx(20, scale),
                i18n::tr("Revert your computer to an earlier system state without affecting personal files."),
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.btn_restore = Rect::new(in1.x + in1.w - rbw, in1.y + in1.h - bh, rbw, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_restore,
                rest_lbl,
                scale,
                pal,
                state.restore_enabled(false),
                false,
                state.hovered_id == Some("restore"),
                false,
                false,
            );
            cy += g1_h + gap_c;

            let g2_h = (pane.y + pane.h - cy).max(spx(260, scale));
            let in2 = draw_section_card(surf, text, Rect::new(x, cy, pw, g2_h), i18n::tr("Protection Settings"), None, scale, pal, true);
            let mut y2 = in2.y;
            hits.backups_table = Rect::new(in2.x, y2, in2.w, spx(108, scale));
            let trows: Vec<TableRowData> = state
                .prot_rows
                .iter()
                .map(|r| match r {
                    ProtRow::Restore(st) => TableRowData {
                        cells: vec![i18n::tr(sysinfo::RESTORE_ROW_TITLE).into(), i18n::tr_dyn(&sysinfo::restore_state_text(st)).into_owned()],
                        disabled: false,
                        icon: Some("drive"),
                    },
                    ProtRow::Backup(b) => {
                        let st_txt = if b.running {
                            i18n::tr("Running")
                        } else {
                            match b.on {
                                Some(true) => i18n::tr("On"),
                                Some(false) => i18n::tr("Off"),
                                None => i18n::tr("Unknown"),
                            }
                        };
                        TableRowData {
                            cells: vec![b.title.clone(), st_txt.into()],
                            disabled: false,
                            icon: Some(if b.icon == "cloud" { "cloud" } else { "drive" }),
                        }
                    }
                })
                .collect();
            draw_table(surf, text, hits.backups_table, &[i18n::tr("Available Drives and Backups"), i18n::tr("Protection")], &[295, 100], &trows, &state.prot_tbl, scale, pal);
            y2 += hits.backups_table.h + spx(8, scale);

            let sel = state.prot_tbl.selected.and_then(|i| state.prot_rows.get(i));
            let (detail_txt, cfg_txt, cre_txt, cfg_en, cre_en, cre_shield) = match sel {
                Some(ProtRow::Restore(st)) => (
                    i18n::restore_detail_tr(st),
                    i18n::tr("Change restore settings, manage disk space, and delete restore points."),
                    i18n::tr("Create a restore point right now for the system disk."),
                    state.restore_enabled(false),
                    state.restore_enabled(true),
                    true,
                ),
                Some(ProtRow::Backup(b)) => {
                    let det = if let Some(ref e) = b.error {
                        i18n::tr("Not readable: {0}").replace("{0}", e)
                    } else {
                        let never = i18n::tr("never");
                        let last = b
                            .last_start
                            .or(b.last_trigger)
                            .map(sysinfo::format_timestamp)
                            .unwrap_or_else(|| never.into());
                        let next = b
                            .next
                            .map(sysinfo::format_timestamp)
                            .unwrap_or_else(|| never.into());
                        let res = match b.result.as_deref() {
                            Some("success") => format!(" {}", i18n::tr("(succeeded)")),
                            Some(s) if !s.is_empty() => format!(" ({s})"),
                            _ => String::new(),
                        };
                        i18n::tr("Last run: {0}{1}.  Next run: {2}.")
                            .replace("{0}", &last)
                            .replace("{1}", &res)
                            .replace("{2}", &next)
                    };
                    let cen = state.gate.is_none() && b.installed != Some(false) && !b.running;
                    (
                        det,
                        i18n::tr("See what the selected backup keeps, where, and how to restore from it."),
                        i18n::tr("Run the selected backup right now."),
                        true,
                        cen,
                        !b.user,
                    )
                }
                None => (
                    i18n::tr("No backups are listed. Add your backup timers to {0}.")
                        .replace("{0}", &sysinfo::backups_file().display().to_string()),
                    i18n::tr("See what the selected backup keeps, where, and how to restore from it."),
                    i18n::tr("Run the selected backup right now."),
                    false,
                    false,
                    true,
                ),
            };

            let dh = draw_wrapped_text(surf, text, in2.x, y2, in2.w, &detail_txt, crate::widgets::SUB_FONT_LPX, scale, FontRole::UiRegular, pal.text_dim);
            y2 += dh.min(spx(34, scale)) + spx(10, scale);

            let cfg_lbl = i18n::tr("Configure...");
            let cre_lbl = i18n::tr("Create...");
            let bw_p = text
                .measure_width(cfg_lbl, UI_FONT_LPX, scale, FontRole::UiRegular)
                .max(text.measure_width(cre_lbl, UI_FONT_LPX, scale, FontRole::UiRegular))
                .saturating_add(spx(40, scale))
                .max(spx(112, scale))
                .min((in2.w / 2).max(spx(112, scale)));
            let tw = in2.w - bw_p - spx(10, scale);
            let h_cfg = draw_wrapped_text(surf, text, in2.x, y2, tw, cfg_txt, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            let r_cfg_h = h_cfg.max(bh);
            hits.btn_configure = Rect::new(in2.x + in2.w - bw_p, y2 + (r_cfg_h - bh) / 2, bw_p, bh);
            draw_button(surf, text, icons, hits.btn_configure, cfg_lbl, scale, pal, cfg_en, false, state.hovered_id == Some("cfg"), false, false);
            y2 += r_cfg_h + spx(10, scale);

            let h_cre = draw_wrapped_text(surf, text, in2.x, y2, tw, cre_txt, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text);
            let r_cre_h = h_cre.max(bh);
            hits.btn_create = Rect::new(in2.x + in2.w - bw_p, y2 + (r_cre_h - bh) / 2, bw_p, bh);
            draw_button(surf, text, icons, hits.btn_create, cre_lbl, scale, pal, cre_en, false, state.hovered_id == Some("cre"), false, cre_shield);
        }
        _ => {
            // ---- Remote (NFUA Remote Host + Client + SSH/xrdp) ----
            let x = pane.x;
            let pw = pane.w;
            let mut cy = pane.y;

            let nr = &state.remote_st.nfua_remote;
            let tools = &state.remote_st.tools;
            let card_in_w = (pw - spx(28, scale)).max(spx(160, scale));
            let isz = spx(32, scale);
            let (_, _, lh_t) = text.line_metrics(crate::widgets::CARD_TITLE_LPX, scale, FontRole::UiBold);
            let card_chrome_h = spx(11, scale) + lh_t + spx(9, scale) + spx(12, scale);

            let host_desc = i18n::tr(
                "Stream your desktop and games over LAN with hardware encoding, 6-digit PIN pairing, and mobile QR connect.",
            );
            let host_st = if !nr.installed {
                i18n::tr("Status: Not installed")
            } else if nr.running && nr.running_via_service {
                i18n::tr("Status: Running (user service)")
            } else if nr.running {
                i18n::tr("Status: Running")
            } else {
                i18n::tr("Status: Stopped")
            };
            let host_tw = (card_in_w - isz - spx(10, scale)).max(spx(120, scale));
            let host_desc_h = crate::widgets::measure_wrapped_height(
                text,
                host_desc,
                host_tw,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
            );
            let host_st_h = crate::widgets::measure_wrapped_height(
                text,
                host_st,
                host_tw,
                UI_FONT_LPX,
                scale,
                FontRole::UiBold,
            );
            let host_top_h = isz.max(host_desc_h + spx(4, scale) + host_st_h);

            let miss_txt = i18n::tr("NFUA Remote is not installed. No streaming ports are open by default.");
            let host_ctrl_h = if nr.installed {
                spx(8, scale) + bh + spx(8, scale) + bh
            } else {
                let mh = crate::widgets::measure_wrapped_height(
                    text,
                    miss_txt,
                    card_in_w,
                    UI_FONT_LPX,
                    scale,
                    FontRole::UiRegular,
                );
                spx(8, scale) + mh
            };

            // Measure Card 2 & Card 3 up-front so all 3 cards always fit cleanly inside `pane.h`
            // across 100%/125%/150%/175%/200% scaling in both EN and UK.
            let c_txt = if nr.installed {
                i18n::tr("Connect to another PC running NFUA Remote with low-latency hardware streaming.\nStatus: Built-in")
            } else {
                i18n::tr("Connect to another PC running NFUA Remote with low-latency hardware streaming.\nStatus: Not installed")
            };
            let c_btn_lbl = i18n::tr("Open NFUA Remote");
            let cbw = (text.measure_width(c_btn_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(24, scale))
                .max(spx(142, scale))
                .min((card_in_w * 46 / 100).max(spx(142, scale)));
            let c_tw = (card_in_w - cbw - spx(10, scale)).max(spx(120, scale));
            let c_body_h = crate::widgets::measure_wrapped_height(
                text,
                c_txt,
                c_tw,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
            )
            .max(bh);

            let line_h = text.line_metrics(UI_FONT_LPX, scale, FontRole::UiRegular).2;
            // Second status line: the job's progress, its note, or the port. A note is a
            // sentence and wraps (up to three rows) instead of being cut off.
            let ssh_stage = state.ssh_job.as_ref().map(|j| j.stage().unwrap_or(remote_ssh::AccessStage::Authorizing));
            let ssh_line2: Vec<String> = match (ssh_stage, state.ssh_note.as_deref()) {
                (Some(st), _) => vec![i18n::ssh_access_status(&st)],
                (None, Some(note)) => {
                    let mut rows = crate::widgets::wrap_lines(text, note, card_in_w, UI_FONT_LPX, scale, FontRole::UiRegular);
                    if rows.len() > SSH_NOTE_ROWS {
                        let tail = rows.split_off(SSH_NOTE_ROWS - 1).join(" ");
                        rows.push(tail);
                    }
                    rows
                }
                (None, None) => vec![i18n::tr_dyn(remote_ssh::port_status_text(&state.remote_st.ssh_port)).into_owned()],
            };
            let ssh_rows = 1 + ssh_line2.len().max(1) as i32;
            let card3_h = card_chrome_h + remote_ssh::ssh_card_content_h(bh, line_h, ssh_rows, scale);
            let g1_need = (card_chrome_h + host_top_h + host_ctrl_h).max(if nr.installed {
                spx(180, scale)
            } else {
                spx(136, scale)
            });
            let g2_need = (card_chrome_h + c_body_h).max(spx(98, scale));

            let mut card_gap = gap_c;
            if g1_need + g2_need + card3_h + card_gap * 2 > pane.h {
                card_gap = spx(6, scale);
            }
            let avail_top = (pane.h - card3_h - card_gap * 2).max(spx(220, scale));
            let (g1_h, g2_h) = if g1_need + g2_need <= avail_top {
                (g1_need, g2_need)
            } else {
                let g2 = g2_need.min((avail_top - g1_need).max(spx(92, scale)));
                let g1 = (avail_top - g2).max(spx(136, scale));
                (g1, g2)
            };

            let in1 = draw_section_card(
                surf,
                text,
                Rect::new(x, cy, pw, g1_h),
                i18n::tr("NFUA Remote — Streaming Host"),
                None,
                scale,
                pal,
                true,
            );
            let mut y1 = in1.y;
            palette::draw_monitor_icon(surf, in1.x, y1, isz, pal, true);
            let tx = in1.x + isz + spx(10, scale);
            let tw = in1.w - isz - spx(10, scale);
            let mut ty = y1;
            ty += draw_wrapped_text(
                surf,
                text,
                tx,
                ty,
                tw,
                host_desc,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            ty += spx(4, scale);
            ty += draw_wrapped_text(
                surf,
                text,
                tx,
                ty,
                tw,
                host_st,
                UI_FONT_LPX,
                scale,
                FontRole::UiBold,
                if nr.running { pal.accent } else { pal.text_dim },
            );
            y1 = (y1 + isz).max(ty) + spx(8, scale);

            if !nr.installed {
                draw_wrapped_text(
                    surf,
                    text,
                    in1.x,
                    y1,
                    in1.w,
                    miss_txt,
                    UI_FONT_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            } else {
                // Anchor the two control rows cleanly within the card interior.
                let row2_y = (in1.y + in1.h - bh).max(y1 + bh + spx(6, scale));
                let row1_y = (row2_y - bh - spx(8, scale)).max(y1);
                let tlbl = if nr.running { i18n::tr("Stop Host") } else { i18n::tr("Start Host") };
                let tbw = (text.measure_width(tlbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(26, scale))
                    .max(spx(116, scale))
                    .min((in1.w / 2).max(spx(116, scale)));
                let en = state.gate.is_none();
                hits.chk_remote_auto = draw_checkbox(
                    surf,
                    text,
                    in1.x,
                    row1_y + spx(4, scale),
                    in1.w - tbw - spx(10, scale),
                    i18n::tr("Start at login"),
                    nr.autostart,
                    en,
                    state.hovered_id == Some("rem_auto"),
                    scale,
                    pal,
                );
                hits.btn_remote_toggle = Rect::new(in1.x + in1.w - tbw, row1_y, tbw, bh);
                draw_button(
                    surf,
                    text,
                    icons,
                    hits.btn_remote_toggle,
                    tlbl,
                    scale,
                    pal,
                    en,
                    false,
                    state.hovered_id == Some("rem_tog"),
                    false,
                    false,
                );

                let open_lbl = i18n::tr("Open NFUA Remote...");
                let fw_lbl = i18n::tr("Private Firewall...");
                let fbw_nat = (text.measure_width(fw_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(24, scale))
                    .max(spx(136, scale));
                let obw_nat = (text.measure_width(open_lbl, UI_FONT_LPX, scale, FontRole::UiRegular) + spx(24, scale))
                    .max(spx(160, scale));
                let btn_gap = spx(10, scale);
                let (obw, fbw) = if obw_nat + btn_gap + fbw_nat <= in1.w {
                    (obw_nat, fbw_nat)
                } else {
                    let fbw = fbw_nat.min((in1.w - btn_gap) / 2);
                    let obw = (in1.w - btn_gap - fbw).max(spx(110, scale));
                    (obw, fbw)
                };
                hits.btn_remote_open_host = Rect::new(in1.x, row2_y, obw, bh);
                hits.btn_remote_fw = Rect::new(in1.x + in1.w - fbw, row2_y, fbw, bh);
                draw_button(
                    surf,
                    text,
                    icons,
                    hits.btn_remote_open_host,
                    open_lbl,
                    scale,
                    pal,
                    nr.launch_argv.is_some(),
                    false,
                    state.hovered_id == Some("rem_open_host"),
                    false,
                    false,
                );
                draw_button(
                    surf,
                    text,
                    icons,
                    hits.btn_remote_fw,
                    fw_lbl,
                    scale,
                    pal,
                    tools.firewall,
                    false,
                    state.hovered_id == Some("rem_fw"),
                    false,
                    false,
                );
            }

            cy += g1_h + card_gap;
            let in2 = draw_section_card(
                surf,
                text,
                Rect::new(x, cy, pw, g2_h),
                i18n::tr("NFUA Remote — Connect to Another PC"),
                None,
                scale,
                pal,
                true,
            );
            let c_en = nr.installed && nr.launch_argv.is_some();
            draw_wrapped_text(
                surf,
                text,
                in2.x,
                in2.y,
                in2.w - cbw - spx(10, scale),
                c_txt,
                UI_FONT_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            hits.btn_remote_open_client = Rect::new(in2.x + in2.w - cbw, in2.y + in2.h - bh, cbw, bh);
            draw_button(
                surf,
                text,
                icons,
                hits.btn_remote_open_client,
                c_btn_lbl,
                scale,
                pal,
                c_en,
                false,
                state.hovered_id == Some("rem_open_client"),
                false,
                false,
            );

            cy += g2_h + card_gap;
            let in3 = draw_section_card(surf, text, Rect::new(x, cy, pw, card3_h), i18n::tr("Remote Desktop & SSH"), None, scale, pal, true);
            let svc_lbl = i18n::tr("Services...");
            let btn_w = |text: &mut TextEngine, labels: &[&str]| {
                labels
                    .iter()
                    .map(|l| text.measure_width(l, UI_FONT_LPX, scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0)
                    .saturating_add(spx(24, scale))
                    .max(spx(86, scale))
            };
            let svc_w = btn_w(text, &[svc_lbl]);
            let copy_w = btn_w(text, &[i18n::tr("Copy"), i18n::tr("Copied")]);
            let lay = remote_ssh::ssh_card_layout(in3, bh, line_h, ssh_rows, svc_w, copy_w, scale);

            let busy = state.ssh_job.as_ref().map(|j| j.action());
            let cb = remote_ssh::ssh_checkbox(&state.remote_st.ssh, tools.pkg_helper, state.gate.as_deref(), busy);
            hits.chk_ssh = draw_checkbox(
                surf,
                text,
                lay.chk_x,
                lay.chk_y,
                lay.chk_w,
                i18n::tr("Enable SSH access (port 22)"),
                cb.checked,
                cb.enabled,
                state.hovered_id == Some("ssh_chk"),
                scale,
                pal,
            );
            let svc_en = (state.remote_st.ssh.installed || state.remote_st.xrdp.installed) && tools.services;
            hits.btn_rem_services = lay.btn_services;
            draw_button(surf, text, icons, hits.btn_rem_services, svc_lbl, scale, pal, svc_en, false, state.hovered_id == Some("rem_svc"), false, false);

            // Status lines: server + xrdp, then the job's progress, its (wrapped) note, or the port.
            let ssh_w = match state.remote_st.ssh.state.as_str() {
                "running" => i18n::tr("Running"),
                "listening" => i18n::tr("Listening (socket)"),
                "stopped" => i18n::tr("Stopped"),
                _ => i18n::tr("Not installed"),
            };
            let xrdp_w = match state.remote_st.xrdp.state.as_str() {
                "running" => i18n::tr("Running"),
                "stopped" => i18n::tr("Stopped"),
                _ => i18n::tr("Not installed"),
            };
            let line1 = i18n::tr("OpenSSH server: {0}  ·  xrdp: {1}").replace("{0}", ssh_w).replace("{1}", xrdp_w);
            let line2_col = if ssh_stage.is_some() { pal.accent } else { pal.text_dim };
            let rows = std::iter::once((line1.as_str(), pal.text)).chain(ssh_line2.iter().map(|l| (l.as_str(), line2_col)));
            for (i, (line, col)) in rows.enumerate() {
                let shown = crate::widgets::ellipsize(text, line, lay.text_w, UI_FONT_LPX, scale, FontRole::UiRegular);
                let row_y = lay.text_y + line_h * i as i32;
                let base_y = text.optical_baseline_y(row_y, line_h, UI_FONT_LPX, scale, FontRole::UiRegular);
                surf.draw_text(text, lay.text_x, base_y, lay.text_x + lay.text_w, &shown, UI_FONT_LPX, scale, FontRole::UiRegular, col);
            }

            // Connect row (while SSH access is on).
            if busy.is_none() && remote_ssh::access_on(&state.remote_st.ssh) {
                let row_base = text.optical_baseline_y(lay.cmd.y, lay.cmd.h, UI_FONT_LPX, scale, FontRole::UiRegular);
                let row_base_b = text.optical_baseline_y(lay.cmd.y, lay.cmd.h, UI_FONT_LPX, scale, FontRole::UiBold);
                match state.ssh_connect.as_deref() {
                    Some(cmd) => {
                        let lbl = i18n::tr("Connect:");
                        let lw = text.measure_width(lbl, UI_FONT_LPX, scale, FontRole::UiRegular);
                        surf.draw_text(text, lay.cmd.x, row_base, lay.cmd.x + lay.cmd.w, lbl, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text_dim);
                        let cx = lay.cmd.x + lw + spx(6, scale);
                        let cw = (lay.cmd.x + lay.cmd.w - cx).max(1);
                        let shown = crate::widgets::ellipsize(text, cmd, cw, UI_FONT_LPX, scale, FontRole::UiBold);
                        surf.draw_text(text, cx, row_base_b, cx + cw, &shown, UI_FONT_LPX, scale, FontRole::UiBold, pal.text);
                        hits.btn_ssh_copy = lay.btn_copy;
                        let copy_lbl = if state.ssh_copied { i18n::tr("Copied") } else { i18n::tr("Copy") };
                        draw_button(surf, text, icons, hits.btn_ssh_copy, copy_lbl, scale, pal, true, false, state.hovered_id == Some("ssh_copy"), false, false);
                    }
                    None => {
                        let msg = i18n::tr("No network address found.");
                        surf.draw_text(text, lay.cmd.x, row_base, lay.cmd.x + lay.cmd.w, msg, UI_FONT_LPX, scale, FontRole::UiRegular, pal.text_dim);
                    }
                }
            }
        }
    }

    // ---- Pinned NFUA 5.0 Footer Bar (OK / Cancel / Apply) ----
    draw_footer_bar(surf, body_bottom, w, footer_h, scale, pal);
    let ok_lbl = i18n::tr("OK");
    let cancel_lbl = i18n::tr("Cancel");
    let apply_lbl = i18n::tr("Apply");
    let bw = text
        .measure_width(ok_lbl, UI_FONT_LPX, scale, FontRole::UiBold)
        .max(text.measure_width(cancel_lbl, UI_FONT_LPX, scale, FontRole::UiRegular))
        .max(text.measure_width(apply_lbl, UI_FONT_LPX, scale, FontRole::UiRegular))
        .saturating_add(spx(26, scale))
        .max(spx(86, scale));
    let gap = spx(8, scale);
    let by = body_bottom + (footer_h - bh) / 2;
    hits.btn_apply = Rect::new(w - pad - bw, by, bw, bh);
    hits.btn_cancel = Rect::new(hits.btn_apply.x - gap - bw, by, bw, bh);
    hits.btn_ok = Rect::new(hits.btn_cancel.x - gap - bw, by, bw, bh);

    draw_button(surf, text, icons, hits.btn_ok, ok_lbl, scale, pal, true, true, state.hovered_id == Some("ok"), false, false);
    draw_button(surf, text, icons, hits.btn_cancel, cancel_lbl, scale, pal, true, false, state.hovered_id == Some("cancel"), false, false);
    draw_button(surf, text, icons, hits.btn_apply, apply_lbl, scale, pal, state.desc_changed(), false, state.hovered_id == Some("apply"), false, false);
}

fn root_pos(conn: &RustConnection, win: Window, lx: i32, ly: i32) -> (i32, i32) {
    let root = conn.setup().roots[0].root;
    if let Ok(c) = conn.translate_coordinates(win, root, lx as i16, ly as i16) {
        if let Ok(r) = c.reply() {
            return (r.dst_x as i32, r.dst_y as i32);
        }
    }
    (lx, ly)
}

pub fn run_gui(
    target: LaunchTarget,
    mut server: Option<&mut LineServer>,
    shot_path: Option<&Path>,
) -> Result<i32, String> {
    crate::i18n::reload();
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let depth = conn.setup().roots[screen_num].root_depth;
    let geom_store = WindowGeomStore::for_app("sysprop").unwrap_or_else(|_| {
        WindowGeomStore::from_path(settings_path().with_file_name("windows.json"))
    });
    let fallback_scale = detect_scale_strict(Some(&conn), screen_num);
    let place_hint = geom_store
        .load("main", fallback_scale)
        .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2));
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);

    let mut theme_cache = ThemeCache::new();
    let cfg_init = config::read(&settings_path());
    let theme_pref = cfg_init.get("theme").and_then(Value::as_str).unwrap_or("follow");
    let mode = effective_mode(theme_pref, &theme_cache);
    let pal = Palette::for_mode(mode, &theme_cache.snapshot().accent);

    let mut text = TextEngine::new(None).ok_or_else(|| "TextEngine init failed".to_string())?;
    text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
    let mut icons = IconLoader::new();
    let mut clip = ClipboardManager::new(&conn).map_err(|e| format!("clipboard: {e}"))?;
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let keys = PhysicalKeys::from_connection(&conn);
    crate::keymap::init(&conn);

    // Standalone sub-dialog direct launch (--env / --startup / --performance / --profiles)
    if let LaunchTarget::Dialog(ref kind) = target {
        let import_all = cfg_init.get("import_all").and_then(Value::as_bool).unwrap_or(true);
        let mut ctx = UiCtx {
            conn: &conn,
            screen_num,
            depth,
            scale,
            text: &mut text,
            icons: &mut icons,
            clip: &mut clip,
            cursors: &mut cursors,
            keys: &keys,
            pal,
            geom_store: &geom_store,
        };
        let mut noop = |_: &RustConnection| {};
        match kind.as_str() {
            "env" => show_env_vars_dialog(&mut ctx, None, import_all, shot_path, &mut noop),
            "startup" => show_startup_dialog(&mut ctx, None, shot_path, &mut noop),
            "performance" => show_performance_dialog(&mut ctx, None, shot_path, &mut noop),
            "profiles" => show_profiles_dialog(&mut ctx, None, shot_path, &mut noop),
            _ => return Err(format!("unknown dialog: {kind}")),
        }
        cursors.release(&conn);
        return Ok(0);
    }

    let initial_tab = match target {
        LaunchTarget::Tab(i) => i,
        LaunchTarget::Dialog(_) => 0,
    };

    let phys_w = spx(500, scale) as u32;
    let phys_h = spx(568, scale) as u32;
    let saved = geom_store.load("main", scale);
    let (dx, dy) = if let Some(g) = saved {
        (g.x, g.y)
    } else {
        let scr = &conn.setup().roots[screen_num];
        (
            (scr.width_in_pixels as i32 - phys_w as i32) / 2,
            (scr.height_in_pixels as i32 - phys_h as i32) / 2,
        )
    };
    let (x, y, mut w, mut h) = window_geom::clamp_to_workarea(&conn, screen_num, dx, dy, phys_w, phys_h, phys_w, phys_h);

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let created = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        x,
        y,
        w,
        h,
        w,
        h,
        Some((w, h)),
        mask,
    )?;
    window_geom::set_window_title(&conn, created.window, i18n::tr("System Properties"));
    window_geom::set_wm_class(&conn, created.window, "nfua-sysprop", "nfua-sysprop");
    let mut win_scale = WindowScale::attach(&conn, created.root, created.window, scale);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, w, h);

    let mut state = AppState::load(initial_tab);
    let mut hits = MainHits::default();
    let mut pal = Palette::for_mode(
        effective_mode(&state.theme_setting, &theme_cache),
        &theme_cache.snapshot().accent,
    );

    // Paint BEFORE mapping (zero-flash rule!)
    paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
    if let Some(sp) = shot_path {
        surf.save_png(sp)?;
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.free_gc(created.gc);
        let _ = conn.destroy_window(created.window);
        return Ok(0);
    }

    let _ = conn.map_window(created.window);
    let _ = surf.present(&conn, created.window, created.gc, depth);
    let _ = conn.flush();

    let mut running = true;
    let x11_fd = conn.stream().as_raw_fd();
    let ipc_fd = server.as_deref().map(|s| s.listener_fd()).unwrap_or(-1);
    let keys_spec = app_keys();
    // inotify on theme.json / fonts.json / locale replaces the old 120 ms stat polling: zero idle wakeups.
    let locale_path = nfua_common_rs::i18n::locale_file();
    let mut watcher = FileWatcher::new(&[theme::theme_file(), theme::fonts_file(), locale_path.clone()]).ok();
    let mut active_loc = nfua_common_rs::i18n::current_locale().to_string();
    let watch_fd = watcher.as_ref().map(|w| w.as_raw_fd()).unwrap_or(-1);
    let sig_wake = crate::idle::SignalWake::install();
    let sig_fd = sig_wake.as_ref().map(|s| s.fd()).unwrap_or(-1);
    // An event x11rb already read into its own buffer (during a reply) leaves the socket empty:
    // pick it up before sleeping, or poll(2) would wait for the next unrelated X event.
    let mut stashed: Option<Event> = None;

    while running {
        if stashed.is_none() {
            match conn.poll_for_event() {
                Ok(ev) => stashed = ev,
                Err(_) => break, // X server gone: never spin on a hung-up socket
            }
        }
        let timeout = crate::idle::loop_poll_ms(stashed.is_some(), watcher.is_some());
        let job_fd = state.ssh_job.as_ref().map(|j| j.wake_fd()).unwrap_or(-1);
        let remote_fd = state.remote_refresh.as_ref().map(RemoteRefresh::wake_fd).unwrap_or(-1);
        let mut fds = [x11_fd, ipc_fd, watch_fd, sig_fd, job_fd, remote_fd]
            .into_iter()
            .filter(|fd| *fd >= 0)
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect::<Vec<_>>();
        if let Some(sw) = sig_wake.as_ref() {
            sw.set_polling(true);
        }
        // SAFETY: `fds` is a valid, initialised pollfd array of the given length.
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout);
        }
        if let Some(sw) = sig_wake.as_ref() {
            sw.set_polling(false);
            if sw.drain() {
                break;
            }
        }

        // Handle IPC commands
        if let Some(srv) = server.as_deref_mut() {
            let mut open_dialog_req: Option<String> = None;
            let mut ipc_dirty = false;
            let _ = srv.poll_once(|line, _pid| {
                let mut cur_settings = Map::new();
                cur_settings.insert("theme".into(), json!(state.theme_setting));
                cur_settings.insert("import_all".into(), json!(state.import_all));
                let cur_status = state.status_json(&theme_cache);
                let applied: std::cell::RefCell<Vec<(String, Value)>> = std::cell::RefCell::new(Vec::new());
                let hook_reply = cli::serve_hook(
                    line,
                    &keys_spec,
                    || {
                        let mut m = cur_settings.clone();
                        for (k, v) in applied.borrow().iter() {
                            m.insert(k.clone(), v.clone());
                        }
                        m
                    },
                    |k, v| {
                        let mut ch = Map::new();
                        ch.insert(k.to_string(), v.clone());
                        let _ = config::merge_write(&settings_path(), &ch, &[], true);
                        applied.borrow_mut().push((k.to_string(), v));
                        Ok(())
                    },
                    || cur_status.clone(),
                );
                for (k, v) in applied.into_inner() {
                    if k == "theme" {
                        if let Some(s) = v.as_str() {
                            state.theme_setting = s.to_string();
                            pal = Palette::for_mode(
                                effective_mode(&state.theme_setting, &theme_cache),
                                &theme_cache.snapshot().accent,
                            );
                            ipc_dirty = true;
                        }
                    } else if k == "import_all" {
                        if let Some(b) = v.as_bool() {
                            state.import_all = b;
                        }
                    }
                }
                if let Some(r) = hook_reply {
                    return Some(r);
                }
                if line == "SHOW" {
                    window_geom::raise_and_activate(&conn, created.root, created.window);
                    return Some("OK".into());
                }
                if let Some(tab) = line.strip_prefix("TAB\t") {
                    if let Some(idx) = TABS.iter().position(|&t| t == tab) {
                        state.active_tab = idx;
                        if idx == 4 {
                            state.refresh_remote();
                        }
                        ipc_dirty = true;
                    }
                    window_geom::raise_and_activate(&conn, created.root, created.window);
                    return Some("OK".into());
                }
                if let Some(dlg) = line.strip_prefix("OPEN\t") {
                    if matches!(dlg, "env" | "performance" | "startup" | "profiles") {
                        open_dialog_req = Some(dlg.to_string());
                        return Some("OK".into());
                    }
                    return Some(format!("ERR no dialog {dlg}"));
                }
                if line == "PING" {
                    return Some("OK".into());
                }
                if line == "QUIT" {
                    running = false;
                    return Some("OK".into());
                }
                None
            });
            if ipc_dirty {
                paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                let _ = surf.present(&conn, created.window, created.gc, depth);
            }
            if let Some(dk) = open_dialog_req {
                paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                let _ = surf.present(&conn, created.window, created.gc, depth);
                let mut ctx = UiCtx {
                    conn: &conn,
                    screen_num,
                    depth,
                    scale,
                    text: &mut text,
                    icons: &mut icons,
                    clip: &mut clip,
                    cursors: &mut cursors,
                    keys: &keys,
                    pal,
                    geom_store: &geom_store,
                };
                let mut repaint_host = |c: &RustConnection| {
                    let _ = surf.present(c, created.window, created.gc, depth);
                };
                match dk.as_str() {
                    "env" => show_env_vars_dialog(&mut ctx, Some(created.window), state.import_all, None, &mut repaint_host),
                    "startup" => show_startup_dialog(&mut ctx, Some(created.window), None, &mut repaint_host),
                    "performance" => show_performance_dialog(&mut ctx, Some(created.window), None, &mut repaint_host),
                    "profiles" => show_profiles_dialog(&mut ctx, Some(created.window), None, &mut repaint_host),
                    _ => {}
                }
                paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                let _ = surf.present(&conn, created.window, created.gc, depth);
            }
        }

        // Live theme / font smoothing / locale refresh (on inotify changes, or each pass without inotify)
        let theme_files_changed = match watcher.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => true,
        };
        if theme_files_changed {
            let mut need_repaint = false;
            let new_loc = nfua_common_rs::i18n::reload_active_locale();
            if new_loc != active_loc {
                active_loc = new_loc;
                window_geom::set_window_title(&conn, created.window, i18n::tr("System Properties"));
                need_repaint = true;
            }
            if theme_cache.refresh() {
                text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
                pal = Palette::for_mode(
                    effective_mode(&state.theme_setting, &theme_cache),
                    &theme_cache.snapshot().accent,
                );
                need_repaint = true;
            }
            if need_repaint {
                paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                let _ = surf.present(&conn, created.window, created.gc, depth);
            }
        }

        // SSH access job progress / result (the worker pokes `job_fd`).
        let mut job_dirty = false;
        if let Some(job) = state.ssh_job.as_mut() {
            job.drain();
            job_dirty = true;
            let action = job.action();
            if let Some(result) = job.take_result() {
                state.ssh_job = None;
                state.refresh_remote();
                let (note, dialog) = ssh_job_report(action, &result);
                state.ssh_note = note;
                if let Some((body, detail, icon)) = dialog {
                    paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
                    let _ = surf.present(&conn, created.window, created.gc, depth);
                    let mut ctx = UiCtx {
                        conn: &conn,
                        screen_num,
                        depth,
                        scale,
                        text: &mut text,
                        icons: &mut icons,
                        clip: &mut clip,
                        cursors: &mut cursors,
                        keys: &keys,
                        pal,
                        geom_store: &geom_store,
                    };
                    let mut repaint_host = |c: &RustConnection| {
                        let _ = surf.present(c, created.window, created.gc, depth);
                    };
                    show_message_dialog(
                        &mut ctx,
                        Some(created.window),
                        i18n::tr("System Properties"),
                        &body,
                        detail.as_deref(),
                        icon,
                        &[("ok", i18n::tr("OK"))],
                        "ok",
                        &mut repaint_host,
                    );
                }
            }
        }

        // The Remote tab readout finished on its worker.
        if state.take_remote() {
            job_dirty = true;
        }

        // Drain all pending X11 events (coalescing motion!)
        let mut dirty = job_dirty;
        let mut last_motion: Option<(i32, i32)> = None;
        loop {
            let ev = match stashed.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(_) => {
                        running = false;
                        break;
                    }
                },
            };
            crate::keymap::observe(&conn, &ev);
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                scale = ch.new;
                w = spx(500, scale).max(1) as u32;
                h = spx(568, scale).max(1) as u32;
                let mut hints = [0u32; 18];
                hints[0] = (1 << 4) | (1 << 5); // PMinSize | PMaxSize (fixed dialog)
                hints[5] = w;
                hints[6] = h;
                hints[7] = w;
                hints[8] = h;
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    created.window,
                    AtomEnum::WM_NORMAL_HINTS,
                    AtomEnum::WM_SIZE_HINTS,
                    &hints,
                );
                let _ = conn.configure_window(
                    created.window,
                    &ConfigureWindowAux::new().width(w).height(h),
                );
                surf.ensure_size(&conn, w, h);
                icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                state.hovered_tab = None;
                state.hovered_id = None;
                state.prot_tbl.sb_drag = None;
                dirty = true;
            }
            match ev {
                Event::ClientMessage(cm)
                    if cm.window == created.window
                        && cm.format == 32
                        && cm.data.as_data32()[0] == created.wm_delete_window =>
                {
                    if state.ssh_job.is_none()
                        || confirm_close_during_install(&conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc)
                    {
                        running = false;
                    }
                }
                Event::Expose(ex) if ex.window == created.window && ex.count == 0 => {
                    dirty = true;
                }
                Event::MotionNotify(m) if m.event == created.window => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    if state.active_tab == 3 && state.prot_tbl.sb_drag.is_some() {
                        if state.prot_tbl.sb_motion(hits.backups_table, true, state.prot_rows.len(), scale, mx, my) {
                            dirty = true;
                        }
                    } else {
                        last_motion = Some((mx, my));
                    }
                }
                Event::ButtonRelease(br) if br.event == created.window && br.detail == 1 => {
                    if state.prot_tbl.sb_release(br.event_x as i32, br.event_y as i32) {
                        dirty = true;
                    }
                }
                Event::LeaveNotify(lv) if lv.event == created.window => {
                    if state.hovered_tab.is_some() || state.hovered_id.is_some() {
                        state.hovered_tab = None;
                        state.hovered_id = None;
                        cursors.set(&conn, created.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(cl) => {
                    clip.handle_selection_clear(&cl);
                }
                Event::KeyPress(kp) if kp.event == created.window => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let sym = keys.group0_keysym(kp.detail);
                    if sym == XK_ESCAPE {
                        running = false;
                    } else if sym == XK_F1 {
                        let mut repaint_host = || {
                            let _ = surf.present(&conn, created.window, created.gc, depth);
                        };
                        dialogs::show_about_dialog(
                            &conn,
                            screen_num,
                            created.window,
                            &mut text,
                            scale,
                            pal.light,
                            &AboutInfo {
                                app_name: i18n::tr("System Properties"),
                                version: "1.0.0",
                                summary: i18n::tr("Computer Name, Hardware, Advanced, System Protection, and Remote settings."),
                                bullets: &[
                                    i18n::tr("Environment Variables (~/.config/environment.d + /etc/environment via polkit)"),
                                    i18n::tr("Startup & Recovery (GRUB menu, os-prober, dual-boot clock sync)"),
                                    i18n::tr("Performance Options, Virtual Memory & CPU Security Mitigations"),
                                ],
                                shortcuts: &[
                                    ("Ctrl+Tab", i18n::tr("Next tab")),
                                    ("Ctrl+Shift+Tab", i18n::tr("Previous tab")),
                                    ("Esc", i18n::tr("Close")),
                                    ("F1", i18n::tr("About System Properties")),
                                ],
                                footer: i18n::tr("NFUA OS"),
                            },
                            &mut repaint_host,
                        );
                        dirty = true;
                    } else if ctrl && sym == XK_TAB {
                        state.active_tab = if shift {
                            (state.active_tab + TABS.len() - 1) % TABS.len()
                        } else {
                            (state.active_tab + 1) % TABS.len()
                        };
                        state.desc_focused = false;
                        if state.active_tab == 4 {
                            state.refresh_remote();
                        }
                        dirty = true;
                    } else if state.active_tab == 0 && state.desc_focused {
                        if sym == XK_RETURN || sym == XK_KP_ENTER {
                            if apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc) {
                                running = false;
                            }
                            dirty = true;
                        } else if state.desc_in.handle_key(&kp, &keys, &mut clip, &conn, created.window) {
                            dirty = true;
                        }
                    } else if sym == XK_LEFT {
                        state.active_tab = (state.active_tab + TABS.len() - 1) % TABS.len();
                        dirty = true;
                    } else if sym == XK_RIGHT {
                        state.active_tab = (state.active_tab + 1) % TABS.len();
                        dirty = true;
                    } else if sym == XK_RETURN || sym == XK_KP_ENTER {
                        if apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc) {
                            running = false;
                        }
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == created.window => {
                    let (mx, my) = (bp.event_x as i32, bp.event_y as i32);
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        if state.active_tab == 3 && hits.backups_table.contains(mx, my) {
                            let vis = state.prot_tbl.visible_count(hits.backups_table, true, scale);
                            state.prot_tbl.scroll_by(if dir > 0 { -1 } else { 1 }, state.prot_rows.len(), vis);
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail == 3 {
                        // Right-click context menu!
                        let (rx, ry) = root_pos(&conn, created.window, mx, my);
                        if state.active_tab == 0 && hits.desc_input.contains(mx, my) {
                            state.desc_focused = true;
                            if state.desc_in.show_context_menu(&conn, screen_num, created.window, &mut text, &mut icons, &mut clip, rx, ry, scale, pal.light) {
                                dirty = true;
                            }
                        } else {
                            let cname = if !state.info.kernel_name.is_empty() {
                                state.info.kernel_name.clone()
                            } else {
                                state.info.static_name.clone()
                            };
                            let items = vec![
                                MenuItem::action("copy_name", i18n::tr("Copy computer name")).with_enabled(!cname.is_empty()),
                                MenuItem::Separator,
                                MenuItem::action("shortcuts", i18n::tr("Keyboard Shortcuts")),
                                MenuItem::action("about", i18n::tr("About System Properties")).with_shortcut("F1"),
                            ];
                            if let Some(pick) = context_menu::show_context_menu_themed(&conn, screen_num, &mut text, &mut icons, &items, rx, ry, scale, None, Some(pal.light)) {
                                let mut repaint_host = || {
                                    let _ = surf.present(&conn, created.window, created.gc, depth);
                                };
                                match pick.as_str() {
                                    "copy_name" => clip.set_text(&conn, created.window, cname),
                                    "shortcuts" => {
                                        dialogs::show_shortcuts_dialog(
                                            &conn,
                                            screen_num,
                                            created.window,
                                            &mut text,
                                            scale,
                                            pal.light,
                                            i18n::tr("Keyboard Shortcuts"),
                                            &[(
                                                i18n::tr("Navigation"),
                                                &[
                                                    ("Ctrl+Tab", i18n::tr("Next tab")),
                                                    ("Ctrl+Shift+Tab", i18n::tr("Previous tab")),
                                                    ("Left / Right", i18n::tr("Switch tab")),
                                                    ("Enter", i18n::tr("OK / Apply")),
                                                    ("Esc", i18n::tr("Cancel / Close")),
                                                    ("F1", i18n::tr("About System Properties")),
                                                ],
                                            )],
                                            &mut repaint_host,
                                        );
                                    }
                                    "about" => {
                                        dialogs::show_about_dialog(
                                            &conn,
                                            screen_num,
                                            created.window,
                                            &mut text,
                                            scale,
                                            pal.light,
                                            &AboutInfo {
                                                app_name: i18n::tr("System Properties"),
                                                version: "1.0.0",
                                                summary: i18n::tr("Computer Name, Hardware, Advanced, System Protection, and Remote settings."),
                                                bullets: &[
                                                    i18n::tr("Environment Variables (~/.config/environment.d + /etc/environment)"),
                                                    i18n::tr("Startup & Recovery (GRUB, os-prober, dual-boot clock)"),
                                                    i18n::tr("Performance Options, Virtual Memory & CPU Mitigations"),
                                                ],
                                                shortcuts: &[("Ctrl+Tab", i18n::tr("Switch tabs")), ("Esc", i18n::tr("Close"))],
                                                footer: i18n::tr("NFUA OS"),
                                            },
                                            &mut repaint_host,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            dirty = true;
                        }
                        continue;
                    }
                    if bp.detail != 1 {
                        continue;
                    }

                    // Tab bar clicks
                    if let Some(ti) = hits.tabs.iter().position(|r| r.contains(mx, my)) {
                        if ti != state.active_tab {
                            state.active_tab = ti;
                            state.desc_focused = false;
                            if ti == 4 {
                                state.refresh_remote();
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    // Strip buttons
                    if hits.btn_cancel.contains(mx, my) {
                        running = false;
                        continue;
                    }
                    if hits.btn_ok.contains(mx, my) {
                        if apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc) {
                            running = false;
                        }
                        dirty = true;
                        continue;
                    }
                    if hits.btn_apply.contains(mx, my) && state.desc_changed() {
                        let _ = apply_description(&mut state, &conn, screen_num, depth, scale, &mut text, &mut icons, &mut clip, &mut cursors, &keys, pal, &geom_store, created.window, &surf, created.gc);
                        dirty = true;
                        continue;
                    }

                    // Tab-specific clicks
                    state.desc_focused = false;
                    let mut ctx = UiCtx {
                        conn: &conn,
                        screen_num,
                        depth,
                        scale,
                        text: &mut text,
                        icons: &mut icons,
                        clip: &mut clip,
                        cursors: &mut cursors,
                        keys: &keys,
                        pal,
                        geom_store: &geom_store,
                    };
                    let mut repaint_host = |c: &RustConnection| {
                        let _ = surf.present(c, created.window, created.gc, depth);
                    };

                    match state.active_tab {
                        0 => {
                            if hits.desc_input.contains(mx, my) && state.desc_in.enabled {
                                state.desc_focused = true;
                                state.desc_in.place_cursor_from_x(mx, hits.desc_input, ctx.text, scale, bp.state.contains(KeyButMask::SHIFT));
                                dirty = true;
                            } else if hits.btn_change.contains(mx, my) && state.gate.is_none() && state.helper_installed {
                                if show_name_changes_dialog(&mut ctx, Some(created.window), &state.info, &mut repaint_host) {
                                    state.restart_needed = true;
                                    state.refresh_name();
                                }
                                dirty = true;
                            } else if state.info.tidy && hits.link_tidy.contains(mx, my) && state.gate.is_none() && state.helper_installed {
                                if let Err(e) = HelperClient.tidy_hosts() {
                                    let body = i18n::tr("/etc/hosts was not changed.\n\n{0}")
                                        .replace("{0}", &e.message);
                                    show_message_dialog(&mut ctx, Some(created.window), i18n::tr("System Properties"), &body, None, MsgIcon::Error, &[("ok", i18n::tr("OK"))], "ok", &mut repaint_host);
                                }
                                state.refresh_name();
                                dirty = true;
                            }
                        }
                        1 => {
                            if hits.btn_devmgr.contains(mx, my) && state.has_devmgr {
                                if let Some(p) = sysinfo::tool("nfua-devmgr") {
                                    let _ = sysinfo::launch_detached(&p, &[]);
                                }
                            }
                        }
                        2 => {
                            if hits.btn_perf.contains(mx, my) {
                                show_performance_dialog(&mut ctx, Some(created.window), None, &mut repaint_host);
                                dirty = true;
                            } else if hits.btn_profiles.contains(mx, my) {
                                show_profiles_dialog(&mut ctx, Some(created.window), None, &mut repaint_host);
                                dirty = true;
                            } else if hits.btn_startup.contains(mx, my) {
                                show_startup_dialog(&mut ctx, Some(created.window), None, &mut repaint_host);
                                dirty = true;
                            } else if hits.btn_env.contains(mx, my) {
                                show_env_vars_dialog(&mut ctx, Some(created.window), state.import_all, None, &mut repaint_host);
                                dirty = true;
                            }
                        }
                        3 => {
                            if state.prot_tbl.sb_press(hits.backups_table, true, state.prot_rows.len(), scale, mx, my) {
                                dirty = true;
                            } else if hits.backups_table.contains(mx, my) {
                                if let Some(r) = state.prot_tbl.row_at(hits.backups_table, my, true, scale) {
                                    if r < state.prot_rows.len() {
                                        state.prot_tbl.selected = Some(r);
                                        dirty = true;
                                    }
                                }
                            } else if hits.btn_restore.contains(mx, my) && state.restore_enabled(false) {
                                if let Some(p) = sysinfo::tool(sysinfo::RESTORE_NAME) {
                                    let _ = sysinfo::launch_detached(&p, &["--wizard".into()]);
                                }
                            } else if hits.btn_configure.contains(mx, my) {
                                match state.prot_tbl.selected.and_then(|i| state.prot_rows.get(i)).cloned() {
                                    Some(ProtRow::Restore(_)) if state.restore_enabled(false) => {
                                        if let Some(p) = sysinfo::tool(sysinfo::RESTORE_NAME) {
                                            let _ = sysinfo::launch_detached(&p, &["--configure-dialog".into()]);
                                        }
                                    }
                                    Some(ProtRow::Backup(b)) => {
                                        let sz = b.size_path.as_deref().and_then(sysinfo::du_bytes).map(i18n::format_size).unwrap_or_else(|| {
                                            if b.size_hint.is_empty() {
                                                i18n::tr("not known").into()
                                            } else {
                                                b.size_hint.clone()
                                            }
                                        });
                                        let en_s = b.enabled.as_deref().unwrap_or("?");
                                        let det_tpl = if b.user {
                                            i18n::tr("What: {0}\n\nWhere: {1}\n\nRestore: {2}\n\nSchedule: user timer {3} ({4}). Size: {5}\n\nTo turn it on or off, use the Task Scheduler.")
                                        } else {
                                            i18n::tr("What: {0}\n\nWhere: {1}\n\nRestore: {2}\n\nSchedule: system timer {3} ({4}). Size: {5}\n\nTo turn it on or off, use the Task Scheduler.")
                                        };
                                        let det = det_tpl
                                            .replace("{0}", &b.what)
                                            .replace("{1}", &b.where_str)
                                            .replace("{2}", &b.restore)
                                            .replace("{3}", &b.timer)
                                            .replace("{4}", en_s)
                                            .replace("{5}", &sz);
                                        show_message_dialog(&mut ctx, Some(created.window), i18n::tr("System Protection"), &b.title, Some(&det), MsgIcon::Info, &[("ok", i18n::tr("OK"))], "ok", &mut repaint_host);
                                        dirty = true;
                                    }
                                    _ => {}
                                }
                            } else if hits.btn_create.contains(mx, my) {
                                match state.prot_tbl.selected.and_then(|i| state.prot_rows.get(i)).cloned() {
                                    Some(ProtRow::Restore(_)) if state.restore_enabled(true) => {
                                        if let Some(p) = sysinfo::tool(sysinfo::RESTORE_NAME) {
                                            let _ = sysinfo::launch_detached(&p, &["--create-dialog".into()]);
                                        }
                                    }
                                    Some(ProtRow::Backup(b)) if state.gate.is_none() && b.installed != Some(false) && !b.running => {
                                        let go = if !b.user {
                                            let head = i18n::tr("Run the backup \"{0}\" now?")
                                                .replace("{0}", &b.title);
                                            let body = if b.run_note.is_empty() {
                                                i18n::tr("It runs the backup's system unit now.")
                                            } else {
                                                &b.run_note
                                            };
                                            let pt = i18n::tr("It runs as the system unit {0}; you are asked for your password.")
                                                .replace("{0}", &b.service);
                                            show_red_warning_dialog(
                                                &mut ctx,
                                                Some(created.window),
                                                i18n::tr("System Protection"),
                                                &head,
                                                body,
                                                &[pt],
                                                None,
                                                None,
                                                i18n::tr("Run now"),
                                                &mut repaint_host,
                                            )
                                        } else {
                                            true
                                        };
                                        if go {
                                            if let Err(e) = SystemdClient::new(b.user).start(&b.service) {
                                                let body = i18n::tr("The backup did not start.\n\n{0}")
                                                    .replace("{0}", &e.message);
                                                show_message_dialog(&mut ctx, Some(created.window), i18n::tr("System Protection"), &body, None, MsgIcon::Error, &[("ok", i18n::tr("OK"))], "ok", &mut repaint_host);
                                            }
                                            state.refresh_protection();
                                        }
                                        dirty = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {
                            // Remote tab clicks
                            let nr = state.remote_st.nfua_remote.clone();
                            let tools = state.remote_st.tools.clone();
                            if nr.installed && state.gate.is_none() && hits.chk_remote_auto.contains(mx, my) {
                                let res = if let Some(ref bin) = nr.binary {
                                    sysinfo::set_nfua_remote_autostart(bin, nr.unit_loaded, !nr.autostart)
                                } else {
                                    Err(i18n::tr("No command found to start NFUA Remote.").into())
                                };
                                if let Err(msg) = res {
                                    let body = i18n::tr("Could not change NFUA Remote startup setting.\n\n{0}")
                                        .replace("{0}", &msg);
                                    show_message_dialog(&mut ctx, Some(created.window), i18n::tr("System Properties"), &body, None, MsgIcon::Error, &[("ok", i18n::tr("OK"))], "ok", &mut repaint_host);
                                }
                                state.refresh_remote();
                                dirty = true;
                            } else if nr.installed && state.gate.is_none() && hits.btn_remote_toggle.contains(mx, my) {
                                let res = if let Some(ref bin) = nr.binary {
                                    sysinfo::set_nfua_remote_running(
                                        bin,
                                        nr.unit_loaded,
                                        nr.running_via_service,
                                        !nr.running,
                                    )
                                } else {
                                    Err(i18n::tr("No command found to start NFUA Remote.").into())
                                };
                                if let Err(msg) = res {
                                    let body = i18n::tr("Could not toggle NFUA Remote host.\n\n{0}")
                                        .replace("{0}", &msg);
                                    show_message_dialog(&mut ctx, Some(created.window), i18n::tr("System Properties"), &body, None, MsgIcon::Error, &[("ok", i18n::tr("OK"))], "ok", &mut repaint_host);
                                }
                                state.refresh_remote();
                                dirty = true;
                            } else if nr.installed
                                && (hits.btn_remote_open_host.contains(mx, my)
                                    || hits.btn_remote_open_client.contains(mx, my))
                            {
                                if let Some(ref argv) = nr.launch_argv {
                                    let _ = sysinfo::launch_detached(Path::new(&argv[0]), &argv[1..]);
                                }
                            } else if nr.installed && hits.btn_remote_fw.contains(mx, my) && tools.firewall {
                                if let Some(p) = sysinfo::tool("nfua-firewall") {
                                    let _ = sysinfo::launch_detached(
                                        &p,
                                        &[
                                            "--page".into(),
                                            "apps".into(),
                                            "--allow-port".into(),
                                            sysinfo::NFUA_REMOTE_FIREWALL_PORTS.into(),
                                            "--name".into(),
                                            sysinfo::NFUA_REMOTE_FIREWALL_NAME.into(),
                                        ],
                                    );
                                }
                            } else if hits.chk_ssh.contains(mx, my) {
                                let ssh = state.remote_st.ssh.clone();
                                let busy = state.ssh_job.as_ref().map(|j| j.action());
                                let cb = remote_ssh::ssh_checkbox(&ssh, tools.pkg_helper, state.gate.as_deref(), busy);
                                // Never act on a readout that is being replaced.
                                if cb.enabled && state.remote_refresh.is_none() {
                                    let action = remote_ssh::click_action(&ssh);
                                    let fw_pt = i18n::tr("If the firewall is on, port 22/tcp is opened on Private networks, for local addresses only. Your own firewall rules are not changed.").to_string();
                                    let remote_pt = i18n::tr("Remote users will be able to sign in over port 22/tcp whenever the firewall or network permits it.").to_string();
                                    let pw_pt = i18n::tr("Make sure local accounts use strong passwords or SSH keys; you will be asked for your administrator password.").to_string();
                                    let confirmed = match action {
                                        remote_ssh::AccessAction::Enable if !ssh.installed => show_red_warning_dialog(
                                            &mut ctx,
                                            Some(created.window),
                                            i18n::tr("System Properties"),
                                            i18n::tr("Install the SSH server?"),
                                            i18n::tr("This installs OpenSSH, then enables and starts ssh.service and configures it to start at boot."),
                                            &[
                                                i18n::tr("The openssh-server package is downloaded and installed, with a restore point first.").to_string(),
                                                remote_pt,
                                                fw_pt,
                                                pw_pt,
                                            ],
                                            None,
                                            None,
                                            i18n::tr("Install"),
                                            &mut repaint_host,
                                        ),
                                        remote_ssh::AccessAction::Enable => show_red_warning_dialog(
                                            &mut ctx,
                                            Some(created.window),
                                            i18n::tr("System Properties"),
                                            i18n::tr("Enable remote SSH access?"),
                                            i18n::tr("This enables and starts ssh.service (OpenSSH) and configures it to start at boot."),
                                            &[remote_pt, fw_pt, pw_pt],
                                            None,
                                            None,
                                            i18n::tr("Enable SSH"),
                                            &mut repaint_host,
                                        ),
                                        remote_ssh::AccessAction::Disable => show_message_dialog(
                                            &mut ctx,
                                            Some(created.window),
                                            i18n::tr("Turn off SSH access?"),
                                            i18n::tr("This stops and disables the SSH server (ssh.service and ssh.socket) and removes the port 22/tcp rule that System Properties added. Other firewall rules are not changed."),
                                            Some(i18n::tr("New SSH connections to this computer will be refused; you will be asked for your administrator password.")),
                                            MsgIcon::Warning,
                                            &[("off", i18n::tr("Turn off")), ("cancel", i18n::tr("Cancel"))],
                                            "cancel",
                                            &mut repaint_host,
                                        )
                                        .as_deref()
                                            == Some("off"),
                                    };
                                    if confirmed {
                                        match crate::ssh_install::SshAccessJob::start(state.gate.clone(), action, ssh_access_work(action)) {
                                            Ok(job) => {
                                                state.ssh_note = None;
                                                state.ssh_job = Some(job);
                                            }
                                            Err(e) => {
                                                let head = match action {
                                                    remote_ssh::AccessAction::Enable => i18n::tr("Could not turn on SSH access.\n\n{0}"),
                                                    remote_ssh::AccessAction::Disable => i18n::tr("Could not turn off SSH access.\n\n{0}"),
                                                };
                                                let body = head.replace("{0}", &e.to_string());
                                                show_message_dialog(&mut ctx, Some(created.window), i18n::tr("System Properties"), &body, None, MsgIcon::Error, &[("ok", i18n::tr("OK"))], "ok", &mut repaint_host);
                                            }
                                        }
                                    }
                                    dirty = true;
                                }
                            } else if hits.btn_ssh_copy.contains(mx, my) {
                                if let Some(cmd) = state.ssh_connect.clone() {
                                    ctx.clip.set_text(ctx.conn, created.window, cmd);
                                    state.ssh_copied = true;
                                    dirty = true;
                                }
                            } else if hits.btn_rem_services.contains(mx, my) && tools.services {
                                if let Some(p) = sysinfo::tool("nfua-services") {
                                    let args = if state.remote_st.ssh.installed {
                                        vec!["--select".into(), state.remote_st.ssh.unit.clone()]
                                    } else if state.remote_st.xrdp.installed {
                                        vec!["--select".into(), state.remote_st.xrdp.unit.clone()]
                                    } else {
                                        Vec::new()
                                    };
                                    let _ = sysinfo::launch_detached(&p, &args);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply coalesced pointer motion
        if let Some((mx, my)) = last_motion {
            if state.active_tab == 3
                && state.prot_tbl.sb_motion(hits.backups_table, true, state.prot_rows.len(), scale, mx, my)
            {
                dirty = true;
            }
            let nt = hits.tabs.iter().position(|r| r.contains(mx, my));
            let nid = if hits.btn_ok.contains(mx, my) {
                Some("ok")
            } else if hits.btn_cancel.contains(mx, my) {
                Some("cancel")
            } else if hits.btn_apply.contains(mx, my) {
                Some("apply")
            } else if hits.desc_input.contains(mx, my) {
                Some("desc")
            } else if hits.btn_change.contains(mx, my) {
                Some("change")
            } else if hits.link_tidy.contains(mx, my) {
                Some("tidy")
            } else if hits.btn_devmgr.contains(mx, my) {
                Some("devmgr")
            } else if hits.btn_perf.contains(mx, my) {
                Some("perf")
            } else if hits.btn_profiles.contains(mx, my) {
                Some("profiles")
            } else if hits.btn_startup.contains(mx, my) {
                Some("startup")
            } else if hits.btn_env.contains(mx, my) {
                Some("env")
            } else if hits.btn_restore.contains(mx, my) {
                Some("restore")
            } else if hits.btn_configure.contains(mx, my) {
                Some("cfg")
            } else if hits.btn_create.contains(mx, my) {
                Some("cre")
            } else if hits.chk_remote_auto.contains(mx, my) {
                Some("rem_auto")
            } else if hits.btn_remote_toggle.contains(mx, my) {
                Some("rem_tog")
            } else if hits.btn_remote_open_host.contains(mx, my) {
                Some("rem_open_host")
            } else if hits.btn_remote_fw.contains(mx, my) {
                Some("rem_fw")
            } else if hits.btn_remote_open_client.contains(mx, my) {
                Some("rem_open_client")
            } else if hits.btn_rem_services.contains(mx, my) {
                Some("rem_svc")
            } else if hits.chk_ssh.contains(mx, my) {
                Some("ssh_chk")
            } else if hits.btn_ssh_copy.contains(mx, my) {
                Some("ssh_copy")
            } else {
                None
            };
            if nt != state.hovered_tab || nid != state.hovered_id {
                state.hovered_tab = nt;
                state.hovered_id = nid;
                let cur = if nid == Some("desc") && state.desc_in.enabled {
                    CursorKind::Text
                } else if nt.is_some() || nid.is_some() {
                    CursorKind::Pointer
                } else {
                    CursorKind::Arrow
                };
                cursors.set(&conn, created.window, cur);
                dirty = true;
            }
        }

        if dirty {
            paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, scale, &pal, &mut hits);
            let _ = surf.present(&conn, created.window, created.gc, depth);
        }
    }

    // Persist outer geometry on close
    if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, created.root, created.window) {
        let _ = geom_store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
    }

    // SIGTERM / SIGINT (log-off): never block the session on a modal restart prompt.
    if state.restart_needed && !crate::idle::stop_requested() {
        let mut ctx = UiCtx {
            conn: &conn,
            screen_num,
            depth,
            scale,
            text: &mut text,
            icons: &mut icons,
            clip: &mut clip,
            cursors: &mut cursors,
            keys: &keys,
            pal,
            geom_store: &geom_store,
        };
        let mut noop = |_: &RustConnection| {};
        if let Some(ans) = show_message_dialog(
            &mut ctx,
            None,
            i18n::tr("NFUA OS"),
            i18n::tr("You must restart your computer to apply these changes"),
            Some(i18n::tr("Before restarting, save any open files and close all programs.")),
            MsgIcon::Info,
            &[("now", i18n::tr("Restart Now")), ("later", i18n::tr("Restart Later"))],
            "later",
            &mut noop,
        ) {
            if ans == "now" && sysbus::gate().is_none() {
                let _ = session::leave_session(session::Leave::Reboot);
            }
        }
    }

    let _ = conn.unmap_window(created.window);
    surf.release(&conn);
    cursors.release(&conn);
    let _ = conn.free_gc(created.gc);
    let _ = conn.destroy_window(created.window);
    let _ = conn.sync();
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn apply_description(
    state: &mut AppState,
    conn: &RustConnection,
    screen_num: usize,
    depth: u8,
    scale: f32,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    clip: &mut ClipboardManager,
    cursors: &mut CursorManager,
    keys: &PhysicalKeys,
    pal: Palette,
    geom_store: &WindowGeomStore,
    win: Window,
    surf: &ShmSurface,
    gc: u32,
) -> bool {
    if !state.desc_changed() {
        return true;
    }
    let val = state.desc_in.text.trim().to_string();
    match HostnamedClient.set_pretty(&val) {
        Ok(()) => {
            state.pretty0 = val;
            log_change("description", &[], &[], &[]);
            true
        }
        Err(e) => {
            let mut ctx = UiCtx {
                conn,
                screen_num,
                depth,
                scale,
                text,
                icons,
                clip,
                cursors,
                keys,
                pal,
                geom_store,
            };
            let mut repaint = |c: &RustConnection| {
                let _ = surf.present(c, win, gc, depth);
            };
            let msg = if e.kind == "Dismissed" {
                i18n::tr("The computer description was not changed.\n\nThe password window was closed, so nothing was changed.").into()
            } else {
                i18n::tr("The computer description was not changed.\n\n{0}")
                    .replace("{0}", &e.message)
            };
            show_message_dialog(&mut ctx, Some(win), i18n::tr("System Properties"), &msg, None, if e.kind == "Dismissed" { MsgIcon::Info } else { MsgIcon::Error }, &[("ok", i18n::tr("OK"))], "ok", &mut repaint);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::i18n::TEST_LOCALE_LOCK as LOCALE_LOCK;

    struct LocaleReset(String);
    impl Drop for LocaleReset {
        fn drop(&mut self) {
            let _ = nfua_common_rs::i18n::set_active_locale(&self.0);
        }
    }

    fn fake_state(tab: usize) -> AppState {
        AppState {
            active_tab: tab,
            theme_setting: "dark".into(),
            import_all: true,
            gate: None,
            helper_installed: true,
            info: ComputerInfo {
                static_name: "nfua-workstation".into(),
                kernel_name: "nfua-workstation".into(),
                pending: true,
                workgroup: Some("WORKGROUP".into()),
                tidy: true,
                old_name: "old-box".into(),
                base: "abc".into(),
            },
            pretty0: "Studio".into(),
            pretty_err: None,
            desc_in: TextInputState::new("Studio", 64),
            desc_focused: false,
            has_devmgr: true,
            restore_st: Some(json!({
                "protection": true,
                "points": 3,
                "used_bytes": 1_073_741_824u64,
                "helper": { "installed": true },
            })),
            prot_rows: vec![ProtRow::Restore(json!({
                "protection": true,
                "points": 3,
                "used_bytes": 1_073_741_824u64,
                "helper": { "installed": true },
            }))],
            prot_tbl: TableState {
                selected: Some(0),
                ..TableState::default()
            },
            remote_st: RemoteState::default(),
            ssh_job: None,
            ssh_note: None,
            ssh_connect: None,
            ssh_copied: false,
            remote_refresh: None,
            remote_again: false,
            hovered_tab: None,
            hovered_id: None,
            restart_needed: false,
        }
    }

    #[test]
    fn ukrainian_all_tabs_render_cleanly_without_overlap() {
        let _guard = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = nfua_common_rs::i18n::active_locale();
        let _reset = LocaleReset(prev);

        let scale = 2.0f32;
        let w = spx(500, scale);
        let h = spx(568, scale);
        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut icons = IconLoader::new();
        let pal = Palette::for_mode(ThemeMode::Dark, "#0078d7");

        for tab in 0..5 {
            let _ = nfua_common_rs::i18n::set_active_locale("en");
            let mut surf_en = ShmSurface::new_offscreen(w as u32, h as u32);
            let mut hits_en = MainHits::default();
            let st_en = fake_state(tab);
            paint_main(&mut surf_en, &mut text, &mut icons, &st_en, w, h, scale, &pal, &mut hits_en);

            let _ = nfua_common_rs::i18n::set_active_locale("uk");
            let mut surf_uk = ShmSurface::new_offscreen(w as u32, h as u32);
            let mut hits_uk = MainHits::default();
            let st_uk = fake_state(tab);
            paint_main(&mut surf_uk, &mut text, &mut icons, &st_uk, w, h, scale, &pal, &mut hits_uk);

            assert_eq!(hits_uk.tabs.len(), 5);
            for win in hits_uk.tabs.windows(2) {
                assert!(win[0].x + win[0].w <= win[1].x, "tabs overlapped on tab {tab}");
            }
            assert!(hits_uk.btn_ok.x + hits_uk.btn_ok.w <= hits_uk.btn_cancel.x);
            assert!(hits_uk.btn_cancel.x + hits_uk.btn_cancel.w <= hits_uk.btn_apply.x);
            assert_ne!(surf_en.pixels(), surf_uk.pixels(), "tab {tab} rendered identically in en and uk");
        }
        assert_eq!(i18n::tr("System Properties"), "Властивості системи");
        assert!(i18n::restore_detail_tr(&json!({
            "protection": true,
            "points": 2,
            "used_bytes": 2048u64,
            "helper": { "installed": true },
        })).contains("точки відновлення"));
    }

    /// The SSH card of the Remote tab in English and Ukrainian at 100-200 %: the checkbox text
    /// ends before "Services...", every status line the card can show fits its row in full, and
    /// "Connect:" leaves room for the command.
    #[test]
    fn ssh_card_texts_fit_at_every_scale_in_both_languages() {
        use remote_ssh::{AccessStage, FirewallMode, SshPortState};
        let _guard = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = LocaleReset(nfua_common_rs::i18n::active_locale());
        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut icons = IconLoader::new();
        let pal = Palette::for_mode(ThemeMode::Dark, "#0078d7");
        let mut over = Vec::new();
        for &scale in &[1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let (w, h) = (spx(500, scale), spx(568, scale));
            for loc in ["en", "uk"] {
                let _ = nfua_common_rs::i18n::set_active_locale(loc);
                let mut st = fake_state(4);
                st.remote_st.tools.services = true;
                st.remote_st.tools.pkg_helper = true;
                // The streaming host card at its tallest.
                st.remote_st.nfua_remote = sysinfo::NfuaRemoteState {
                    installed: true,
                    binary: Some("/usr/bin/nfua-remote".into()),
                    unit: sysinfo::NFUA_REMOTE_UNIT.into(),
                    unit_loaded: true,
                    active_state: "active".into(),
                    unit_file_state: "enabled".into(),
                    running: true,
                    running_via_service: true,
                    autostart: true,
                    socket_live: true,
                    launch_argv: Some(vec!["/usr/bin/nfua-remote".into()]),
                };
                st.remote_st.ssh = sysinfo::ClassicRemoteState {
                    installed: true,
                    state: "running".into(),
                    unit: "ssh.service".into(),
                    service_enabled: true,
                    ..Default::default()
                };
                st.ssh_connect = Some("ssh user@192.168.1.20".into());
                let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                let mut hits = MainHits::default();
                paint_main(&mut surf, &mut text, &mut icons, &st, w, h, scale, &pal, &mut hits);
                let ctx = format!("{loc} {scale}");
                assert!(hits.chk_ssh.w > 0 && hits.btn_rem_services.w > 0 && hits.btn_ssh_copy.w > 0, "{ctx}: SSH card not painted");
                let m = |text: &mut TextEngine, s: &str| text.measure_width(s, UI_FONT_LPX, scale, FontRole::UiRegular);

                // Checkbox: box + gap + text, up to the gap before "Services...".
                let chk_room = hits.btn_rem_services.x - spx(10, scale) - hits.chk_ssh.x;
                let need = spx(15, scale) + spx(7, scale) + m(&mut text, i18n::tr("Enable SSH access (port 22)"));
                if need > chk_room {
                    over.push(format!("{ctx}: checkbox {need} > {chk_room}"));
                }

                // Status lines span the card's content width.
                let text_w = hits.btn_rem_services.x + hits.btn_rem_services.w - hits.chk_ssh.x;
                let mut lines: Vec<String> = Vec::new();
                for ssh in ["Running", "Listening (socket)", "Stopped", "Not installed"] {
                    for xrdp in ["Running", "Stopped", "Not installed"] {
                        lines.push(i18n::tr("OpenSSH server: {0}  ·  xrdp: {1}").replace("{0}", i18n::tr(ssh)).replace("{1}", i18n::tr(xrdp)));
                    }
                }
                for stage in [
                    AccessStage::Authorizing,
                    AccessStage::Checking,
                    AccessStage::Refreshing,
                    AccessStage::Downloading(100.0),
                    AccessStage::Installing(100.0),
                    AccessStage::StartingService,
                    AccessStage::OpeningPort,
                    AccessStage::StoppingService,
                    AccessStage::ClosingPort,
                ] {
                    lines.push(i18n::ssh_access_status(&stage));
                }
                for (firewall, allowed) in [(FirewallMode::On, true), (FirewallMode::On, false), (FirewallMode::Off, false), (FirewallMode::Unknown, false)] {
                    let p = SshPortState { firewall, allowed };
                    lines.push(i18n::tr_dyn(remote_ssh::port_status_text(&p)).into_owned());
                }
                for l in &lines {
                    let lw = m(&mut text, l);
                    if lw > text_w {
                        over.push(format!("{ctx}: \"{l}\" {lw} > {text_w}"));
                    }
                }

                // Connect row: the label, its gap and at least 120 logical px for the command.
                let cmd_w = hits.btn_ssh_copy.x - spx(10, scale) - hits.chk_ssh.x;
                let need = m(&mut text, i18n::tr("Connect:")) + spx(6, scale) + spx(120, scale);
                if need > cmd_w {
                    over.push(format!("{ctx}: connect row {need} > {cmd_w}"));
                }

                // Notes after a job wrap: every one fits its rows, and the card (with the
                // connect row) still ends above the footer.
                let notes = [
                    remote_ssh::ENABLE_INTERRUPTED,
                    remote_ssh::DISABLE_INTERRUPTED,
                    "SSH is on; port 22/tcp was not opened in the firewall (password window closed).",
                    "SSH is off; the firewall rule for port 22/tcp was kept (password window closed).",
                    "SSH is off; other firewall rules still allow port 22/tcp.",
                    "SSH is on. This network is Public, so the firewall still blocks SSH here; set it to Private in the firewall to allow it.",
                ];
                for n in notes {
                    // As `ssh_job_report` translates them: its own texts by key, job messages
                    // as they come.
                    let note = match i18n::tr(n) {
                        same if same == n => i18n::tr_dyn(n).into_owned(),
                        t => t.to_string(),
                    };
                    assert_ne!(loc == "uk", note == n, "note not translated: {n}");
                    let rows = crate::widgets::wrap_lines(&mut text, &note, text_w, UI_FONT_LPX, scale, FontRole::UiRegular);
                    if rows.len() > SSH_NOTE_ROWS || rows.iter().any(|r| m(&mut text, r) > text_w) {
                        over.push(format!("{ctx}: note needs {} rows: {note}", rows.len()));
                    }
                    st.ssh_note = Some(note);
                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    let mut nh = MainHits::default();
                    paint_main(&mut surf, &mut text, &mut icons, &st, w, h, scale, &pal, &mut nh);
                    assert!(nh.btn_ssh_copy.w > 0, "{ctx}: no connect row under a note");
                    assert!(
                        nh.btn_remote_open_client.y + nh.btn_remote_open_client.h < nh.chk_ssh.y,
                        "{ctx}: the card above overlaps the SSH card with a note"
                    );
                    assert!(
                        nh.btn_ssh_copy.y + nh.btn_ssh_copy.h <= h - spx(48, scale),
                        "{ctx}: the card runs into the footer with a note"
                    );
                }
            }
        }
        assert!(over.is_empty(), "{over:#?}");
    }

    #[test]
    fn remote_tab_nfua_remote_layout_clean_across_all_scales_and_locales() {
        let _guard = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = nfua_common_rs::i18n::active_locale();
        let _reset = LocaleReset(prev);

        let mut text = TextEngine::new(None).expect("TextEngine");
        let mut icons = IconLoader::new();
        let pal = Palette::for_mode(ThemeMode::Dark, "#0078d7");

        for &scale in &[1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let w = spx(500, scale);
            let h = spx(568, scale);
            let body_bottom = h - spx(48, scale);

            for loc in ["en", "uk"] {
                let _ = nfua_common_rs::i18n::set_active_locale(loc);

                for &(installed, running, via_svc) in &[
                    (false, false, false),
                    (true, false, false),
                    (true, true, true),
                ] {
                    let mut st = fake_state(4);
                    st.remote_st.nfua_remote = sysinfo::NfuaRemoteState {
                        installed,
                        binary: installed.then(|| "/usr/bin/nfua-remote".into()),
                        unit: sysinfo::NFUA_REMOTE_UNIT.into(),
                        unit_loaded: via_svc,
                        active_state: if via_svc { "active".into() } else { "inactive".into() },
                        unit_file_state: if via_svc { "enabled".into() } else { "disabled".into() },
                        running,
                        running_via_service: via_svc,
                        autostart: via_svc,
                        socket_live: running,
                        launch_argv: installed.then(|| vec!["/usr/bin/nfua-remote".into()]),
                    };
                    st.remote_st.tools.firewall = true;
                    st.remote_st.tools.services = true;
                    st.remote_st.tools.installer = true;
                    st.remote_st.tools.pkg_helper = true;

                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    let mut hits = MainHits::default();
                    paint_main(&mut surf, &mut text, &mut icons, &st, w, h, scale, &pal, &mut hits);

                    if installed {
                        // Row 1: Start at login checkbox & Start/Stop Host button do not overlap
                        assert!(
                            hits.chk_remote_auto.x + hits.chk_remote_auto.w <= hits.btn_remote_toggle.x,
                            "checkbox overlapped toggle at scale={scale} loc={loc}"
                        );
                        // Row 2: Open NFUA Remote... & Private Firewall... do not overlap
                        assert!(
                            hits.btn_remote_open_host.x + hits.btn_remote_open_host.w <= hits.btn_remote_fw.x,
                            "host buttons overlapped at scale={scale} loc={loc}"
                        );
                        // Row 1 sits above Row 2
                        assert!(
                            hits.btn_remote_toggle.y + hits.btn_remote_toggle.h <= hits.btn_remote_open_host.y,
                            "row1 overlapped row2 at scale={scale} loc={loc}"
                        );
                        // Card 1 sits above Card 2's client button
                        assert!(
                            hits.btn_remote_open_host.y + hits.btn_remote_open_host.h < hits.btn_remote_open_client.y,
                            "card1 overlapped card2 at scale={scale} loc={loc}"
                        );
                    }
                    // Card 2 sits above Card 3's SSH checkbox, and Card 3 fits above footer bar
                    assert!(
                        hits.btn_remote_open_client.y + hits.btn_remote_open_client.h < hits.chk_ssh.y,
                        "card2 overlapped card3 at scale={scale} loc={loc}"
                    );
                    assert!(
                        hits.chk_ssh.y + hits.chk_ssh.h <= body_bottom,
                        "card3 overflowed footer at scale={scale} loc={loc}"
                    );

                    // SSH access on: the checkbox, then the `ssh user@address` row with Copy, all
                    // inside the body and the window.
                    st.remote_st.ssh = sysinfo::ClassicRemoteState {
                        installed: true,
                        state: "running".into(),
                        unit: "ssh.service".into(),
                        service_enabled: true,
                        ..Default::default()
                    };
                    st.ssh_connect = Some("ssh someone-with-a-long-name@192.168.100.200".into());
                    let mut surf = ShmSurface::new_offscreen(w as u32, h as u32);
                    let mut hits = MainHits::default();
                    paint_main(&mut surf, &mut text, &mut icons, &st, w, h, scale, &pal, &mut hits);
                    assert!(hits.chk_ssh.w > 0 && hits.btn_ssh_copy.w > 0, "no SSH row at scale={scale} loc={loc}");
                    assert!(
                        hits.chk_ssh.y + hits.chk_ssh.h <= hits.btn_ssh_copy.y,
                        "copy row overlapped the checkbox at scale={scale} loc={loc}"
                    );
                    assert!(
                        hits.btn_ssh_copy.y + hits.btn_ssh_copy.h <= body_bottom
                            && hits.btn_ssh_copy.x + hits.btn_ssh_copy.w <= w,
                        "copy row overflowed at scale={scale} loc={loc}"
                    );
                }
            }
        }
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_tab_state() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let pal = Palette::for_mode(ThemeMode::Light, "#0067c0");
        let state = AppState::load(2);
        let mut hits = MainHits::default();
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = spx(500, ch.new).max(1) as u32;
            let h = spx(568, ch.new).max(1) as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            paint_main(&mut surf, &mut text, &mut icons, &state, w as i32, h as i32, ch.new, &pal, &mut hits);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(state.active_tab, 2);
        }
        let src = include_str!("ui_main.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, created.root, created.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }
}
