//! Full 1:1 native X11 MIT-SHM interactive GUI for `nfua-accounts-rs`:
//! - Control Panel User Accounts (`nusrmgr.cpl`, all 10 pages)
//! - Local Users and Groups (`lusrmgr.msc`, 3-pane MMC console, menubar, toolbar, Actions pane,
//!   User Properties & Group Properties modal dialogs)
//! - Advanced User Accounts (`netplwiz`, Users + Advanced tabs)
//! - Standalone `--dialog WHAT [NAME]` mode
//!
//! Uses `nfua-common-rs` toolkit: `window_geom`, `xcursor::CursorManager`,
//! `wheel::WheelCoalescer::dir_from_button`, `clipboard::ClipboardManager`, `context_menu`, `dialogs`,
//! `ShmSurface`, `TextEngine`, and `IconLoader`. Zero flicker on uncomposited 160 Hz X11.

use crate::accounts::{self as A, Bus, State, User};
use crate::autologin as AL;
use crate::changes::{self as C, Changes, ExpiryPolicy};
use crate::names;
use crate::palette::{CornerStyle, Palette};
use crate::pictures;
use crate::rules::{self, Level, Verdict};
use crate::widgets::{self, px, Rect, SecretString, TextField};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::LineServer;
use nfua_common_rs::monitor_scale::WindowScale;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT,
    XK_RETURN, XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use nfua_common_rs::inotify::FileWatcher;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Command;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, Mapping, PropMode, Window,
};
use x11rb::protocol::Event;
use crate::keymap::{self, keysym_to_char, TextKeymap};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const XK_BACKSPACE: u32 = 0xff08;
const XK_ISO_LEFT_TAB: u32 = 0xfe20;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

const STANDARD_TEXT: &str = "Standard accounts can use most software and change system settings \
    that don't affect other users or the security of this PC.";
const ADMIN_TEXT: &str = "Administrators have complete control over the PC. They can change any \
    settings and access all of the files and programs stored on the PC.";
const NEW_ACCOUNT_NOTE: &str = "New accounts start with the standard Xfce desktop. The NFUA OS \
    shell runs only in the accounts it is set up for.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Cpl,
    Lusrmgr,
    Netplwiz,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CplPage {
    Home,
    Manage,
    User,
    Name,
    Password,
    Picture,
    Type,
    Create,
    Delete,
    Confirm,
}

impl CplPage {
    pub fn from_str(s: &str) -> Self {
        match s {
            "manage" => Self::Manage,
            "user" => Self::User,
            "name" => Self::Name,
            "password" => Self::Password,
            "picture" => Self::Picture,
            "type" => Self::Type,
            "create" => Self::Create,
            "delete" => Self::Delete,
            "confirm" => Self::Confirm,
            _ => Self::Home,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Manage => "manage",
            Self::User => "user",
            Self::Name => "name",
            Self::Password => "password",
            Self::Picture => "picture",
            Self::Type => "type",
            Self::Create => "create",
            Self::Delete => "delete",
            Self::Confirm => "confirm",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Home => i18n::tr("User Accounts"),
            Self::Manage => i18n::tr("Manage Accounts"),
            Self::User => i18n::tr("Change an Account"),
            Self::Name => i18n::tr("Rename Account"),
            Self::Password => i18n::tr("Change Password"),
            Self::Picture => i18n::tr("Change Picture"),
            Self::Type => i18n::tr("Change Account Type"),
            Self::Create => i18n::tr("Create New Account"),
            Self::Delete | Self::Confirm => i18n::tr("Delete Account"),
        }
    }

    pub fn is_form(self) -> bool {
        !matches!(self, Self::Home | Self::Manage | Self::User)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LusrNode {
    Users,
    Groups,
}

#[derive(Debug, Clone)]
pub struct LaunchOpts {
    pub mode: ViewMode,
    pub page: CplPage,
    pub who: Option<String>,
    pub lusr_node: LusrNode,
    pub standalone: bool,
    pub theme_override: Option<ThemeMode>,
    pub open_props: Option<String>,
    pub shot_path: Option<PathBuf>,
    pub embed_into: Option<u32>,
    pub dialog_only: Option<(String, Option<String>)>,
}

impl Default for LaunchOpts {
    fn default() -> Self {
        Self {
            mode: ViewMode::Cpl,
            page: CplPage::Home,
            who: None,
            lusr_node: LusrNode::Users,
            standalone: false,
            theme_override: None,
            open_props: None,
            shot_path: None,
            embed_into: None,
            dialog_only: None,
        }
    }
}

#[derive(Debug, Clone)]
enum HitAction {
    // CPL
    Back,
    Forward,
    Up,
    Refresh,
    NavLink(String),
    CplPage(CplPage, Option<String>),
    CplDeleteMode(String),
    CplSelectRadio(i32),
    CplPickPicture(String),
    CplBrowsePicture,
    CplSubmit,
    CplCancel,
    ToggleAutologin,
    ChooseAutologin,
    OpenUserProps(String, usize),
    FocusField(String),
    // Lusrmgr
    MenuBar(usize),
    TbOverview,
    TbToggleTree,
    TbRefresh,
    TbProps,
    LusrNode(LusrNode),
    LusrRow(usize),
    LusrAction(String),
    // Netplwiz
    NetTab(usize),
    NetRow(usize),
    NetToggleMust,
    NetAdd,
    NetRemove,
    NetProps,
    NetPassword,
    NetAdvancedLusrmgr,
    NetOk,
    NetCancel,
    NetApply,
    // Modal
    ModalTab(usize),
    ModalCheck(String),
    ModalRadio(i32),
    ModalToggleGroup(String),
    ModalToggleUser(String),
    ModalReadExpiry,
    ModalOk,
    ModalCancel,
}

#[derive(Debug, Clone)]
struct HitRegion {
    rect: Rect,
    action: HitAction,
    cursor: CursorKind,
    enabled: bool,
}

#[derive(Debug, Clone)]
#[allow(clippy::enum_variant_names)]
enum Modal {
    Message {
        title: String,
        body: String,
        is_error: bool,
    },
    Warn {
        title: String,
        verdict: Verdict,
        go_text: String,
        typed: TextField,
        problem: Option<String>,
        pending: PendingOp,
    },
    UserProps {
        user_name: String,
        tab: usize, // 0=General, 1=Member Of, 2=Profile
        full: TextField,
        desc: TextField,
        must_change: bool,
        cannot_change: bool,
        never_expires: bool,
        disabled: bool,
        expiry: Option<ExpiryPolicy>,
        members: Vec<String>,
        added: Vec<String>,
        removed: Vec<String>,
        error: Option<String>,
    },
    GroupProps {
        group_name: Option<String>, // None = New Group
        name_field: TextField,
        desc_field: TextField,
        members: Vec<String>,
        added: Vec<String>,
        removed: Vec<String>,
        error: Option<String>,
    },
    PasswordModal {
        user_name: String,
        new_pw: TextField,
        confirm_pw: TextField,
        hint: TextField,
        error: Option<String>,
    },
    AddUserModal {
        display: TextField,
        login: TextField,
        new_pw: TextField,
        confirm_pw: TextField,
        hint: TextField,
        account_type: i32,
        login_edited: bool,
        error: Option<String>,
    },
    DeleteModal {
        user_name: String,
        choice: i32, // 0=keep, 1=delete, 2=leave
        error: Option<String>,
    },
    AutologinModal {
        selected_idx: usize,
        error: Option<String>,
    },
    RenameModal {
        is_group: bool,
        old_name: String,
        new_field: TextField,
        error: Option<String>,
    },
}

#[derive(Debug, Clone)]
enum PendingOp {
    DeleteUser { login: String, files: String },
    SetType { login: String, account_type: i32 },
    SetPassword { login: String, pw: SecretString, hint: String },
    CreateUser {
        display: String,
        login: String,
        account_type: i32,
        pw: SecretString,
        hint: String,
    },
    RenameUser { login: String, new_name: String },
    DeleteGroup { name: String },
    SetAutologin { login: Option<String> },
    ApplyUserProps {
        login: String,
        full: Option<String>,
        desc: Option<String>,
        locked: Option<bool>,
        expiry_chg: Option<(bool, bool, ExpiryPolicy)>,
        must_change: Option<bool>,
        added: Vec<String>,
        removed: Vec<String>,
    },
    ApplyGroupProps {
        name: String,
        is_new: bool,
        desc: String,
        added: Vec<String>,
        removed: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct AppSettings {
    pub theme: String,
    pub show_all_groups: bool,
    pub show_system_accounts: bool,
}

impl AppSettings {
    pub fn load() -> Self {
        let path = C::config_dir().join("settings.json");
        let m = config::read(&path);
        Self {
            theme: m
                .get("theme")
                .and_then(Value::as_str)
                .unwrap_or("follow")
                .to_string(),
            show_all_groups: m
                .get("show_all_groups")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            show_system_accounts: m
                .get("show_system_accounts")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    pub fn save_key(&self, key: &str, val: Value) {
        let path = C::config_dir().join("settings.json");
        let mut map = Map::new();
        map.insert(key.into(), val);
        let _ = config::merge_write(&path, &map, &[], true);
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("theme".into(), json!(self.theme));
        m.insert("show_all_groups".into(), json!(self.show_all_groups));
        m.insert("show_system_accounts".into(), json!(self.show_system_accounts));
        m
    }
}

pub fn app_keys() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "View > Theme: follow the shell (apps key), or pin Dark / Light",
        ),
    );
    keys.insert(
        "show_all_groups",
        KeySpec::bool(
            false,
            "Local Users and Groups: View > Show all groups (personal and daemon groups)",
        ),
    );
    keys.insert(
        "show_system_accounts",
        KeySpec::bool(false, "Local Users and Groups: View > Show system accounts"),
    );
    keys.insert(
        "refresh",
        KeySpec::Action {
            help: "read the accounts again (Refresh)".into(),
        },
    );
    keys
}

struct AppState {
    mode: ViewMode,
    // CPL state
    page: CplPage,
    who: Option<String>,
    delete_mode: String,
    history: Vec<(CplPage, Option<String>, String)>,
    forward: Vec<(CplPage, Option<String>, String)>,
    cpl_scroll: i32,
    /// Largest useful `cpl_scroll` for the current page, measured at every render.
    cpl_max_scroll: i32,
    cpl_sb: Option<VScrollbar>,
    // CPL form fields
    f_name: TextField,
    f_display: TextField,
    f_login: TextField,
    f_new_pw: TextField,
    f_confirm_pw: TextField,
    f_hint: TextField,
    f_typed: TextField,
    login_edited: bool,
    radio_type: i32,
    picture_choice: Option<String>,
    form_error: Option<String>,
    confirm_verdict: Option<Verdict>,
    // Lusrmgr state
    lusr_node: LusrNode,
    tree_visible: bool,
    lusr_sel_user: usize,
    lusr_sel_group: usize,
    lusr_scroll: i32,
    /// Rows that fit in the Local Users & Groups table (measured at every render).
    lusr_rows_visible: usize,
    lusr_sb: Option<VScrollbar>,
    sb_drag: Option<(bool, i32)>,
    sb_hover: Option<bool>,
    // Netplwiz state
    net_tab: usize,
    net_sel: usize,
    net_must_sign_in: bool,
    net_box_pending: Option<bool>,
    // Modal & focus
    modal: Option<Modal>,
    focused_field: Option<String>,
    // Backend state
    bus: Bus,
    state: State,
    gate_reason: Option<String>,
    settings: AppSettings,
    theme_override: Option<ThemeMode>,
    theme_cache: ThemeCache,
    corner_style: CornerStyle,
    // Interactive UI state
    hits: Vec<HitRegion>,
    menubar_rects: Vec<(i32, i32, i32, i32)>,
    hover_idx: Option<usize>,
    last_click_time: Instant,
    last_click_row: Option<usize>,
    dialog_changed: bool,
    dialog_only: bool,
    should_quit: bool,
}

impl AppState {
    fn should_isolate_probes() -> bool {
        (cfg!(test) || nfua_common_rs::paths::in_test() || std::env::var_os("NFUA_ACCOUNTS_ISOLATED").is_some())
            && std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none()
    }

    fn new(opts: &LaunchOpts) -> Self {
        let mut bus = Bus::new(None);
        let (state, gate_reason) = if Self::should_isolate_probes() {
            (State::default(), Some("isolated".to_string()))
        } else {
            (A::read_state(&mut bus), C::gate(&mut bus))
        };
        let settings = AppSettings::load();
        let auto = if Self::should_isolate_probes() {
            String::new()
        } else {
            AL::effective().user
        };

        let mut app = Self {
            mode: opts.mode,
            page: opts.page,
            who: opts.who.clone().or_else(|| state.me_name.clone()),
            delete_mode: "delete".into(),
            history: Vec::new(),
            forward: Vec::new(),
            cpl_scroll: 0,
            cpl_max_scroll: 0,
            cpl_sb: None,
            f_name: TextField::new("", 100),
            f_display: TextField::new("", 100).with_placeholder(i18n::tr("New account name")),
            f_login: TextField::new("", names::MAX_LEN),
            f_new_pw: TextField::password(256),
            f_confirm_pw: TextField::password(256),
            f_hint: TextField::new("", 200),
            f_typed: TextField::new("", names::MAX_LEN),
            login_edited: false,
            radio_type: A::STANDARD,
            picture_choice: None,
            form_error: None,
            confirm_verdict: None,
            lusr_node: opts.lusr_node,
            tree_visible: true,
            lusr_sel_user: 0,
            lusr_sel_group: 0,
            lusr_scroll: 0,
            lusr_rows_visible: 1,
            lusr_sb: None,
            sb_drag: None,
            sb_hover: None,
            net_tab: 0,
            net_sel: 0,
            net_must_sign_in: auto.is_empty(),
            net_box_pending: None,
            modal: None,
            focused_field: None,
            bus,
            state,
            gate_reason,
            settings,
            theme_override: opts.theme_override,
            theme_cache: ThemeCache::new(),
            corner_style: CornerStyle::current("accounts"),
            hits: Vec::new(),
            menubar_rects: Vec::new(),
            hover_idx: None,
            last_click_time: Instant::now() - Duration::from_secs(5),
            last_click_row: None,
            dialog_changed: false,
            dialog_only: opts.dialog_only.is_some(),
            should_quit: false,
        };

        if app.page == CplPage::User {
            if let (Some(me), Some(w)) = (app.state.me_name.as_deref(), app.who.as_deref()) {
                if me == w {
                    app.page = CplPage::Home;
                }
            }
        }
        app.init_page_fields();

        if let Some(ref target) = opts.open_props {
            if app.mode == ViewMode::Lusrmgr && app.lusr_node == LusrNode::Groups {
                app.open_group_props(Some(target));
            } else {
                app.open_user_props(target);
            }
        }

        if let Some((ref what, ref who)) = opts.dialog_only {
            let target = who
                .clone()
                .or_else(|| app.state.me_name.clone())
                .unwrap_or_default();
            match what.as_str() {
                "password" => app.open_password_modal(&target),
                "add" => app.open_add_user_modal(),
                "type" => {
                    app.mode = ViewMode::Cpl;
                    app.navigate_cpl(CplPage::Type, Some(target), false);
                }
                "remove" => app.open_delete_modal(&target),
                "picture" => {
                    app.mode = ViewMode::Cpl;
                    app.navigate_cpl(CplPage::Picture, Some(target), false);
                }
                "name" => {
                    app.mode = ViewMode::Cpl;
                    app.navigate_cpl(CplPage::Name, Some(target), false);
                }
                "autologin" => app.open_autologin_modal(),
                _ => {}
            }
        }

        app
    }

    fn effective_theme(&self) -> (ThemeMode, String) {
        let snap = self.theme_cache.snapshot();
        let mode = if let Some(ov) = self.theme_override {
            ov
        } else {
            match self.settings.theme.as_str() {
                "light" => ThemeMode::Light,
                "dark" => ThemeMode::Dark,
                _ => snap.mode(ThemeTarget::Apps),
            }
        };
        (mode, snap.accent.clone())
    }

    fn palette(&self) -> Palette {
        let (mode, accent) = self.effective_theme();
        Palette::for_mode_corners(mode, &accent, self.corner_style)
    }

    fn refresh(&mut self) {
        self.state = A::read_state(&mut self.bus);
        self.gate_reason = C::gate(&mut self.bus);
        let auto = AL::effective().user;
        if self.net_box_pending.is_none() {
            self.net_must_sign_in = auto.is_empty();
        }
        if self.lusr_sel_user >= self.lusr_users().len() {
            self.lusr_sel_user = 0;
        }
        if self.lusr_sel_group >= self.lusr_groups().len() {
            self.lusr_sel_group = 0;
        }
        if self.net_sel >= self.state.users.len() {
            self.net_sel = 0;
        }
    }

    fn current_cpl_user(&self) -> Option<&User> {
        let name = self.who.as_deref().or(self.state.me_name.as_deref())?;
        self.state.user(name)
    }

    fn lusr_users(&self) -> Vec<&User> {
        let mut out: Vec<&User> = self.state.users.iter().collect();
        if self.settings.show_system_accounts {
            out.extend(self.state.system_users.iter());
        }
        out
    }

    fn lusr_groups(&self) -> Vec<&A::Group> {
        A::interesting_groups(&self.state.groups, self.settings.show_all_groups)
    }

    fn window_title(&self) -> String {
        match self.mode {
            ViewMode::Cpl => self.page.title().to_string(),
            ViewMode::Netplwiz => i18n::tr("User Accounts").to_string(),
            ViewMode::Lusrmgr => {
                if i18n::active_locale() == "en" {
                    format!(
                        "lusrmgr - [Local Users and Groups (Local)\\{}]",
                        if self.lusr_node == LusrNode::Groups {
                            "Groups"
                        } else {
                            "Users"
                        }
                    )
                } else {
                    format!(
                        "lusrmgr - [{} ({})\\{}]",
                        i18n::tr("Local Users and Groups"),
                        i18n::tr("Local"),
                        if self.lusr_node == LusrNode::Groups {
                            i18n::tr("Groups")
                        } else {
                            i18n::tr("Users")
                        }
                    )
                }
            }
        }
    }

    fn navigate_cpl(&mut self, mut page: CplPage, who: Option<String>, remember: bool) {
        let who = who.or_else(|| self.state.me_name.clone());
        if page == CplPage::User {
            if let (Some(me), Some(w)) = (self.state.me_name.as_deref(), who.as_deref()) {
                if me == w {
                    page = CplPage::Home;
                }
            }
        }
        if remember && (page != self.page || who != self.who) {
            self.history
                .push((self.page, self.who.clone(), self.delete_mode.clone()));
            self.forward.clear();
        }
        self.mode = ViewMode::Cpl;
        self.page = page;
        self.who = who;
        self.cpl_scroll = 0;
        self.form_error = None;
        self.init_page_fields();
    }

    fn init_page_fields(&mut self) {
        self.focused_field = None;
        self.confirm_verdict = None;
        self.picture_choice = None;
        self.login_edited = false;
        let u_opt = self.current_cpl_user().cloned();
        match self.page {
            CplPage::Name => {
                let d = u_opt.as_ref().map(|u| u.display().to_string()).unwrap_or_default();
                self.f_name = TextField::new(d, 100);
                self.focused_field = Some("name".into());
            }
            CplPage::Password => {
                self.f_new_pw.clear();
                self.f_confirm_pw.clear();
                self.f_hint.clear();
                self.focused_field = Some("new_pw".into());
            }
            CplPage::Type => {
                self.radio_type = if u_opt.as_ref().map(|u| u.admin()).unwrap_or(false) {
                    A::ADMINISTRATOR
                } else {
                    A::STANDARD
                };
            }
            CplPage::Create => {
                self.f_display.clear();
                self.f_login.clear();
                self.f_new_pw.clear();
                self.f_confirm_pw.clear();
                self.f_hint.clear();
                self.radio_type = A::STANDARD;
                self.focused_field = Some("display".into());
            }
            CplPage::Confirm => {
                self.f_typed.clear();
                if let Some(u) = u_opt {
                    let v = match self.delete_mode.as_str() {
                        "keep" => rules::keep_files(&self.state, &u, self.state.helper),
                        "leave" => rules::delete(&self.state, &u, false),
                        _ => rules::delete(&self.state, &u, true),
                    };
                    if v.level == Level::Typed {
                        self.focused_field = Some("typed".into());
                    }
                    self.confirm_verdict = Some(v);
                }
            }
            _ => {}
        }
    }

    fn go_back(&mut self) {
        if let Some((p, w, dm)) = self.history.pop() {
            self.forward
                .push((self.page, self.who.clone(), self.delete_mode.clone()));
            self.page = p;
            self.who = w;
            self.delete_mode = dm;
            self.cpl_scroll = 0;
            self.form_error = None;
            self.init_page_fields();
        }
    }

    fn go_forward(&mut self) {
        if let Some((p, w, dm)) = self.forward.pop() {
            self.history
                .push((self.page, self.who.clone(), self.delete_mode.clone()));
            self.page = p;
            self.who = w;
            self.delete_mode = dm;
            self.cpl_scroll = 0;
            self.form_error = None;
            self.init_page_fields();
        }
    }

    fn go_up(&mut self) {
        match self.page {
            CplPage::Home | CplPage::Manage => {
                spawn_reaped(Command::new("nfua-settings").args(["--page", "control"]));
            }
            CplPage::User | CplPage::Create => self.navigate_cpl(CplPage::Manage, None, true),
            CplPage::Confirm => {
                let w = self.who.clone();
                self.navigate_cpl(CplPage::Delete, w, true);
            }
            _ => {
                let target = self
                    .current_cpl_user()
                    .map(|u| if u.me { CplPage::Home } else { CplPage::User })
                    .unwrap_or(CplPage::Home);
                let w = self.who.clone();
                self.navigate_cpl(target, w, true);
            }
        }
    }

    fn open_user_props(&mut self, uname: &str) {
        self.open_user_props_tab(uname, 0);
    }

    fn open_user_props_tab(&mut self, uname: &str, init_tab: usize) {
        let Some(u) = self.state.user(uname).cloned() else {
            return;
        };
        let desc = self
            .state
            .descriptions
            .users
            .get(&u.name)
            .cloned()
            .unwrap_or_default();
        let mut desc_field = TextField::new(desc, 200);
        desc_field.readonly = !self.state.helper;
        let expiry = if (A::UID_MIN..=A::UID_MAX).contains(&u.uid) && !self.state.stand_in {
            let mut ch = Changes::new(Bus::new(None), false);
            ch.get_expiry(&u.name, false).ok()
        } else {
            None
        };
        let never_expires = expiry.as_ref().map(|e| e.never_expires).unwrap_or(true);
        let cannot_change = expiry.as_ref().map(|e| e.cannot_change).unwrap_or(false);
        let must_change = expiry.as_ref().map(|e| e.must_change).unwrap_or(false);
        self.modal = Some(Modal::UserProps {
            user_name: u.name.clone(),
            tab: init_tab.min(2),
            full: TextField::new(u.real_name.clone(), 100),
            desc: desc_field,
            must_change,
            cannot_change,
            never_expires,
            disabled: u.locked,
            expiry,
            members: u.groups.clone(),
            added: Vec::new(),
            removed: Vec::new(),
            error: None,
        });
        self.focused_field = if init_tab == 0 {
            Some("modal_full".into())
        } else {
            None
        };
    }

    fn open_group_props(&mut self, gname: Option<&str>) {
        if let Some(name) = gname {
            let Some(g) = self.state.group(name).cloned() else {
                return;
            };
            let desc = self
                .state
                .descriptions
                .groups
                .get(&g.name)
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| g.description.clone());
            let mut nf = TextField::new(g.name.clone(), names::MAX_LEN);
            nf.readonly = true;
            let mut df = TextField::new(desc, 200);
            df.readonly = !self.state.helper;
            self.modal = Some(Modal::GroupProps {
                group_name: Some(g.name.clone()),
                name_field: nf,
                desc_field: df,
                members: g.members.clone(),
                added: Vec::new(),
                removed: Vec::new(),
                error: None,
            });
            self.focused_field = Some("modal_desc".into());
        } else {
            self.modal = Some(Modal::GroupProps {
                group_name: None,
                name_field: TextField::new("", names::MAX_LEN),
                desc_field: TextField::new("", 200),
                members: Vec::new(),
                added: Vec::new(),
                removed: Vec::new(),
                error: None,
            });
            self.focused_field = Some("modal_gname".into());
        }
    }

    fn open_password_modal(&mut self, uname: &str) {
        self.modal = Some(Modal::PasswordModal {
            user_name: uname.into(),
            new_pw: TextField::password(256),
            confirm_pw: TextField::password(256),
            hint: TextField::new("", 200),
            error: None,
        });
        self.focused_field = Some("modal_pw1".into());
    }

    fn open_add_user_modal(&mut self) {
        self.modal = Some(Modal::AddUserModal {
            display: TextField::new("", 100),
            login: TextField::new("", names::MAX_LEN),
            new_pw: TextField::password(256),
            confirm_pw: TextField::password(256),
            hint: TextField::new("", 200),
            account_type: A::STANDARD,
            login_edited: false,
            error: None,
        });
        self.focused_field = Some("modal_disp".into());
    }

    fn open_delete_modal(&mut self, uname: &str) {
        let choice = if self.state.helper { 0 } else { 2 };
        self.modal = Some(Modal::DeleteModal {
            user_name: uname.into(),
            choice,
            error: None,
        });
        self.focused_field = None;
    }

    fn open_autologin_modal(&mut self) {
        let cur_auto = AL::effective().user;
        let idx = self
            .state
            .users
            .iter()
            .position(|u| !cur_auto.is_empty() && u.name == cur_auto)
            .or_else(|| self.state.users.iter().position(|u| u.me))
            .unwrap_or_else(|| self.net_sel.min(self.state.users.len().saturating_sub(1)));
        self.modal = Some(Modal::AutologinModal {
            selected_idx: idx,
            error: None,
        });
        self.focused_field = None;
    }

    fn open_warn(&mut self, title: &str, verdict: Verdict, go_text: &str, pending: PendingOp) {
        if !verdict.ok {
            self.modal = Some(Modal::Message {
                title: title.into(),
                body: verdict
                    .reason
                    .unwrap_or_else(|| i18n::tr("Action blocked.").into()),
                is_error: false,
            });
            return;
        }
        if matches!(verdict.level, Level::Confirm | Level::Red | Level::Typed)
            && verdict.warning.is_some()
        {
            let focus = if verdict.level == Level::Typed {
                Some("modal_typed".into())
            } else {
                None
            };
            self.modal = Some(Modal::Warn {
                title: title.into(),
                verdict,
                go_text: go_text.into(),
                typed: TextField::new("", names::MAX_LEN),
                problem: None,
                pending,
            });
            self.focused_field = focus;
        } else {
            let target = verdict.target;
            self.execute_pending(pending, Some(target));
        }
    }

    fn execute_pending(&mut self, op: PendingOp, expect: Option<Vec<(String, Option<i64>)>>) {
        if let Some(why) = self.gate_reason.clone() {
            self.modal = Some(Modal::Message {
                title: i18n::tr("User Accounts").into(),
                body: i18n::tr_dyn(&why).into_owned(),
                is_error: false,
            });
            return;
        }
        let mut ch = Changes::new(Bus::new(None), false);
        ch.set_expect(expect);
        let res = match op {
            PendingOp::DeleteUser { login, files } => ch.delete(&login, &files).map(|_| ()),
            PendingOp::SetType {
                login,
                account_type,
            } => ch.set_account_type(&login, account_type).map(|_| ()),
            PendingOp::SetPassword { login, pw, hint } => {
                let p = if pw.is_empty() { None } else { Some(pw.as_str()) };
                ch.set_password(&login, p, &hint).map(|_| ())
            }
            PendingOp::CreateUser {
                display,
                login,
                account_type,
                pw,
                hint,
            } => {
                let p = if pw.is_empty() { None } else { Some(pw.as_str()) };
                ch.create(&display, &login, account_type, p, &hint, None)
                    .map(|_| ())
            }
            PendingOp::RenameUser { login, new_name } => {
                ch.set_user_name(&login, &new_name).map(|_| ())
            }
            PendingOp::DeleteGroup { name } => ch.delete_group(&name).map(|_| ()),
            PendingOp::SetAutologin { login } => ch.set_autologin(login.as_deref()).map(|_| ()),
            PendingOp::ApplyUserProps {
                login,
                full,
                desc,
                locked,
                expiry_chg,
                must_change,
                added,
                removed,
            } => {
                let mut r = Ok(());
                if let Some(f) = full {
                    r = ch.set_real_name(&login, &f).map(|_| ());
                }
                if r.is_ok() {
                    if let Some(d) = desc {
                        r = ch.set_description("user", &login, &d).map(|_| ());
                    }
                }
                if r.is_ok() {
                    if let Some(l) = locked {
                        r = ch.set_locked(&login, l).map(|_| ());
                    }
                }
                if r.is_ok() {
                    if let Some((never, cant, cur)) = expiry_chg {
                        r = ch
                            .set_expiry(&login, Some(never), Some(cant), Some(cur))
                            .map(|_| ());
                    }
                }
                if r.is_ok() {
                    if let Some(mc) = must_change {
                        r = ch.must_change(&login, mc).map(|_| ());
                    }
                }
                for g in added {
                    if r.is_ok() {
                        r = ch.set_members(&g, std::slice::from_ref(&login), &[]).map(|_| ());
                    }
                }
                for g in removed {
                    if r.is_ok() {
                        r = ch.set_members(&g, &[], std::slice::from_ref(&login)).map(|_| ());
                    }
                }
                r
            }
            PendingOp::ApplyGroupProps {
                name,
                is_new,
                desc,
                added,
                removed,
            } => {
                let mut r = if is_new {
                    ch.create_group(&name, &desc).map(|_| ())
                } else {
                    ch.set_description("group", &name, &desc).map(|_| ())
                };
                if r.is_ok() && (!added.is_empty() || !removed.is_empty()) {
                    r = ch.set_members(&name, &added, &removed).map(|_| ());
                }
                r
            }
        };

        match res {
            Ok(()) => {
                self.dialog_changed = true;
                self.modal = None;
                self.refresh();
                if self.dialog_only {
                    self.should_quit = true;
                } else if self.mode == ViewMode::Cpl && self.page.is_form() {
                    let target = if matches!(self.page, CplPage::Delete | CplPage::Confirm) {
                        CplPage::Manage
                    } else if self.current_cpl_user().map(|u| u.me).unwrap_or(true) {
                        CplPage::Home
                    } else {
                        CplPage::User
                    };
                    let w = self.who.clone();
                    self.navigate_cpl(target, w, false);
                }
            }
            Err(err) => {
                self.modal = Some(Modal::Message {
                    title: i18n::tr("User Accounts").into(),
                    body: err.to_string(),
                    is_error: matches!(err, C::ChangeError::Failed { .. }),
                });
            }
        }
    }

    fn active_field_mut(&mut self) -> Option<&mut TextField> {
        let key = self.focused_field.as_deref()?;
        if let Some(ref mut modal) = self.modal {
            return match modal {
                Modal::Warn { typed, .. } if key == "modal_typed" => Some(typed),
                Modal::UserProps { full, desc, .. } => match key {
                    "modal_full" => Some(full),
                    "modal_desc" => Some(desc),
                    _ => None,
                },
                Modal::GroupProps {
                    name_field,
                    desc_field,
                    ..
                } => match key {
                    "modal_gname" => Some(name_field),
                    "modal_desc" => Some(desc_field),
                    _ => None,
                },
                Modal::PasswordModal {
                    new_pw,
                    confirm_pw,
                    hint,
                    ..
                } => match key {
                    "modal_pw1" => Some(new_pw),
                    "modal_pw2" => Some(confirm_pw),
                    "modal_hint" => Some(hint),
                    _ => None,
                },
                Modal::AddUserModal {
                    display,
                    login,
                    new_pw,
                    confirm_pw,
                    hint,
                    ..
                } => match key {
                    "modal_disp" => Some(display),
                    "modal_login" => Some(login),
                    "modal_pw1" => Some(new_pw),
                    "modal_pw2" => Some(confirm_pw),
                    "modal_hint" => Some(hint),
                    _ => None,
                },
                Modal::RenameModal { new_field, .. } if key == "modal_rename" => Some(new_field),
                _ => None,
            };
        }
        match key {
            "name" => Some(&mut self.f_name),
            "display" => Some(&mut self.f_display),
            "login" => Some(&mut self.f_login),
            "new_pw" => Some(&mut self.f_new_pw),
            "confirm_pw" => Some(&mut self.f_confirm_pw),
            "hint" => Some(&mut self.f_hint),
            "typed" => Some(&mut self.f_typed),
            _ => None,
        }
    }

    fn sync_auto_login_suggestion(&mut self) {
        let taken: Vec<String> = self
            .state
            .users
            .iter()
            .chain(self.state.system_users.iter())
            .map(|u| u.name.clone())
            .collect();
        if let Some(Modal::AddUserModal {
            display,
            login,
            login_edited,
            ..
        }) = &mut self.modal
        {
            if !*login_edited {
                let d = display.value.trim();
                login.set_text(if d.is_empty() {
                    String::new()
                } else {
                    names::login_from(d, &taken)
                });
            }
            return;
        }
        if self.page == CplPage::Create && !self.login_edited {
            let d = self.f_display.value.trim();
            self.f_login.set_text(if d.is_empty() {
                String::new()
            } else {
                names::login_from(d, &taken)
            });
        }
    }

    fn status_map(&self) -> Map<String, Value> {
        let (mode, _) = self.effective_theme();
        let mut m = Map::new();
        m.insert("visible".into(), json!(true));
        m.insert(
            "mode".into(),
            json!(match self.mode {
                ViewMode::Cpl => "cpl",
                ViewMode::Lusrmgr => "lusrmgr",
                ViewMode::Netplwiz => "netplwiz",
            }),
        );
        m.insert("page".into(), json!(self.page.as_str()));
        m.insert("who".into(), json!(self.who));
        m.insert(
            "users".into(),
            json!(self
                .state
                .users
                .iter()
                .map(|u| u.name.clone())
                .collect::<Vec<_>>()),
        );
        m.insert("me".into(), json!(self.state.me_name));
        m.insert("helper".into(), json!(self.state.helper));
        m.insert("changes_allowed".into(), json!(self.gate_reason.is_none()));
        m.insert("gate".into(), json!(self.gate_reason));
        m.insert("theme".into(), json!(mode.as_str()));
        m.insert("theme_which".into(), json!("apps"));
        m.insert("errors".into(), json!(self.state.errors));
        m
    }

    fn handle_ipc_line(&mut self, line: &str) -> String {
        if line == "DO refresh" || line.starts_with("DO refresh ") {
            self.refresh();
            return "OK".into();
        }
        let keys = app_keys();
        let settings_map = self.settings.to_map();
        let status_map = self.status_map();
        let mut applied: Vec<(String, Value)> = Vec::new();
        if let Some(reply) = cli::serve_hook(
            line,
            &keys,
            || settings_map.clone(),
            |k, v| {
                applied.push((k.to_string(), v));
                Ok(())
            },
            || status_map.clone(),
        ) {
            for (k, v) in applied {
                match k.as_str() {
                    "theme" => {
                        if let Some(s) = v.as_str() {
                            self.settings.theme = s.into();
                            self.settings.save_key("theme", json!(s));
                        }
                    }
                    "show_all_groups" => {
                        if let Some(b) = v.as_bool() {
                            self.settings.show_all_groups = b;
                            self.settings.save_key("show_all_groups", json!(b));
                        }
                    }
                    "show_system_accounts" => {
                        if let Some(b) = v.as_bool() {
                            self.settings.show_system_accounts = b;
                            self.settings.save_key("show_system_accounts", json!(b));
                        }
                    }
                    _ => {}
                }
            }
            return reply;
        }
        if line == "PING" {
            return "PONG".into();
        }
        if line == "QUIT" {
            self.should_quit = true;
            return "OK".into();
        }
        if let Some(rest) = line.strip_prefix("PAGE\t") {
            let mut parts = rest.splitn(2, '\t');
            let p = CplPage::from_str(parts.next().unwrap_or("home"));
            let w = parts.next().filter(|s| !s.is_empty()).map(String::from);
            self.navigate_cpl(p, w, true);
            return "OK".into();
        }
        if line == "NETPLWIZ" {
            self.mode = ViewMode::Netplwiz;
            return "OK".into();
        }
        if let Some(rest) = line.strip_prefix("LUSRMGR") {
            let node = rest.trim_start_matches('\t');
            self.mode = ViewMode::Lusrmgr;
            self.lusr_node = if node == "groups" {
                LusrNode::Groups
            } else {
                LusrNode::Users
            };
            return "OK".into();
        }
        if let Some(node) = line.strip_prefix("SELECT\t") {
            self.mode = ViewMode::Lusrmgr;
            self.lusr_node = if node == "groups" {
                LusrNode::Groups
            } else {
                LusrNode::Users
            };
            return "OK".into();
        }
        "ERR unknown command".into()
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn render_and_clamp(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    scale: f32,
) {
    render(app, surf, text, icons, scale);
    let prev_cpl = app.cpl_scroll;
    let prev_lusr = app.lusr_scroll;
    app.cpl_scroll = clamp_scroll(app.cpl_scroll, app.cpl_max_scroll);
    VScrollbar::clamp_to_optional(&mut app.lusr_scroll, app.lusr_sb.as_ref());
    if app.cpl_scroll != prev_cpl || app.lusr_scroll != prev_lusr {
        render(app, surf, text, icons, scale);
    }
}

fn render(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    scale: f32,
) {
    let pal = app.palette();
    app.hits.clear();
    app.menubar_rects.clear();
    app.cpl_sb = None;
    app.lusr_sb = None;

    match app.mode {
        ViewMode::Cpl => render_cpl(app, surf, text, icons, scale, &pal),
        ViewMode::Lusrmgr => render_lusrmgr(app, surf, text, icons, scale, &pal),
        ViewMode::Netplwiz => render_netplwiz(app, surf, text, icons, scale, &pal),
    }

    if app.modal.is_some() {
        surf.dim_all(110);
        render_modal(app, surf, text, icons, scale, &pal);
    }
}

/// One past the lowest row in `y_from..y_to` holding a pixel (from column `x0` on) that is not
/// the page background, or `None` when that band is empty.
fn painted_bottom(surf: &ShmSurface, x0: i32, y_from: i32, y_to: i32, bg: (u8, u8, u8)) -> Option<i32> {
    let w = surf.width() as usize;
    let rows = surf.height() as i32;
    let x0 = (x0.max(0) as usize).min(w);
    let pat = [bg.2, bg.1, bg.0];
    let px = surf.pixels();
    for y in (y_from.max(0)..y_to.min(rows)).rev() {
        let row = y as usize * w * 4;
        let Some(line) = px.get(row + x0 * 4..row + w * 4) else {
            continue;
        };
        if line.as_chunks::<4>().0.iter().any(|p| p[..3] != pat) {
            return Some(y + 1);
        }
    }
    None
}

/// Largest useful scroll offset: content reaching `content_bottom` (screen y at the current
/// `scroll`) plus `pad` must just fit above `view_bottom`. Never negative.
fn cpl_max_scroll(scroll: i32, content_bottom: i32, view_bottom: i32, pad: i32) -> i32 {
    scroll
        .saturating_add(content_bottom)
        .saturating_add(pad)
        .saturating_sub(view_bottom)
        .max(0)
}

/// Highest useful first row of a list with `rows` entries and `visible` rows on screen: the
/// last page stays full instead of scrolling down to a single row.
fn lusr_max_first_row(rows: usize, visible: usize) -> usize {
    rows.saturating_sub(visible.max(1))
}

/// First row the Local Users & Groups table draws for a stored scroll offset.
fn lusr_first_row(scroll: i32, rows: usize, visible: usize) -> usize {
    (scroll.max(0) as usize).min(lusr_max_first_row(rows, visible))
}

/// Scroll offset that keeps row `sel` inside the `visible` rows starting at `scroll`.
fn scroll_to_show(scroll: i32, sel: usize, visible: usize) -> i32 {
    let first = scroll.max(0) as usize;
    let visible = visible.max(1);
    let first = if sel < first {
        sel
    } else if sel >= first + visible {
        sel + 1 - visible
    } else {
        first
    };
    i32::try_from(first).unwrap_or(i32::MAX)
}

/// Panic-free scroll clamp (`max` may be negative on a page shorter than the window).
fn clamp_scroll(v: i32, max: i32) -> i32 {
    v.max(0).min(max.max(0))
}

fn render_cpl(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    scale: f32,
    pal: &Palette,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let t = px(1.0, scale).max(1);
    let ic16 = px(16.0, scale);
    let addr_h = px(44.0, scale);
    let mut nav_w = px(220.0, scale);
    for lbl in [
        i18n::tr("Your Account"),
        i18n::tr("Other Users"),
        i18n::tr("Groups"),
        i18n::tr("Local Users & Groups"),
        i18n::tr("Sign-in Options (netplwiz)"),
        i18n::tr("PC Settings"),
        i18n::tr("Control Panel Home"),
    ] {
        let need = text.measure_width(lbl, 12.5, scale, FontRole::UiBold) + px(68.0, scale);
        nav_w = nav_w.max(need);
    }
    nav_w = nav_w.min(px(280.0, scale)).min((w / 3).max(px(220.0, scale)));
    let body_y = addr_h;
    let body_h = (h - body_y).max(1);

    surf.clear(pal.cp_page);

    // 1. Main scrollable content area (rendered first so header/sidebar clip scroll cleanly and
    //    take hit-test priority via reverse hit lookup)
    let px0 = nav_w + px(24.0, scale);
    let content_w = (w - px0 - px(24.0, scale)).max(px(280.0, scale));
    let mut py = body_y + px(16.0, scale) - app.cpl_scroll;

    let mut notes: Vec<String> = Vec::new();
    if let Some(ref g) = app.gate_reason {
        notes.push(i18n::tr_dyn(g).into_owned());
    }
    for e in app.state.errors.iter().take(2) {
        notes.push(e.clone());
    }
    if !notes.is_empty() {
        let joined = notes.join("\n");
        let lines = widgets::wrap_lines(
            text,
            &joined,
            content_w - px(48.0, scale),
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let lh = px(17.0, scale);
        let bh = (lines.len() as i32) * lh + px(18.0, scale);
        let rad = ModernTokens::radius_px(pal.tok.r_card, content_w, bh, scale);
        fill_rounded_rect(surf, px0, py, content_w, bh, rad, pal.cp_warn_bg);
        stroke_rounded_rect(surf, px0, py, content_w, bh, rad, t, pal.cp_warn_line);
        pictures::draw_glyph(
            surf,
            "info",
            px0 + px(12.0, scale),
            py + (bh - ic16) / 2,
            ic16,
            pal,
            true,
        );
        widgets::draw_wrapped_text(
            surf,
            text,
            px0 + px(36.0, scale),
            py + px(9.0, scale),
            content_w - px(48.0, scale),
            &joined,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
        );
        py += bh + px(12.0, scale);
    }

    let first_page_hit = app.hits.len();
    match app.page {
        CplPage::Home => render_cpl_home(app, surf, text, icons, px0, py, content_w, scale, pal),
        CplPage::Manage => render_cpl_manage(app, surf, text, icons, px0, py, content_w, scale, pal),
        CplPage::User => render_cpl_user(app, surf, text, icons, px0, py, content_w, scale, pal),
        CplPage::Name => render_cpl_name(app, surf, text, icons, px0, py, content_w, scale, pal),
        CplPage::Password => {
            render_cpl_password(app, surf, text, icons, px0, py, content_w, scale, pal)
        }
        CplPage::Picture => {
            render_cpl_picture(app, surf, text, icons, px0, py, content_w, scale, pal)
        }
        CplPage::Type => render_cpl_type(app, surf, text, icons, px0, py, content_w, scale, pal),
        CplPage::Create => render_cpl_create(app, surf, text, icons, px0, py, content_w, scale, pal),
        CplPage::Delete => render_cpl_delete(app, surf, text, icons, px0, py, content_w, scale, pal),
        CplPage::Confirm => {
            render_cpl_confirm(app, surf, text, icons, px0, py, content_w, scale, pal)
        }
    }

    // Measure how far the page reaches (lowest hit region, then any painted pixel below it)
    // so the wheel / Page Down stop at the real end instead of a fixed 600 px.
    let hit_bottom = app.hits[first_page_hit..]
        .iter()
        .map(|hr| hr.rect.y + hr.rect.h)
        .max();
    let scan_from = hit_bottom.unwrap_or(body_y).clamp(body_y, h);
    let painted = painted_bottom(surf, px0, scan_from, h, pal.cp_page);
    // Content touching the last row is clipped: allow one more Page Down step beyond it.
    let painted = painted.map(|b| if b >= h { h + px(120.0, scale) } else { b });
    let content_bottom = hit_bottom.max(painted).unwrap_or(body_y);
    app.cpl_max_scroll = cpl_max_scroll(app.cpl_scroll, content_bottom, h, px(24.0, scale));
    let sb_w = px(6.0, scale).max(6);
    let sb_track_y = body_y + px(6.0, scale);
    let sb_track_h = (body_h - px(12.0, scale)).max(1);
    let content_h = body_h + app.cpl_max_scroll;
    app.cpl_sb = VScrollbar::compute(
        w - sb_w - px(5.0, scale),
        sb_track_y,
        sb_w,
        sb_track_h,
        body_h,
        content_h,
        app.cpl_scroll,
        VScrollbar::min_thumb_px(sb_w, sb_track_h),
        px(16.0, scale).max(16),
    );
    if let Some(sb) = app.cpl_sb {
        let is_drag = app.sb_drag.is_some_and(|(is_cpl, _)| is_cpl);
        let is_hov = app.sb_hover == Some(true);
        let rad = (sb.track_w / 2).max(2);
        fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, rad, pal.tok.card2);
        let col = if is_drag || is_hov { pal.accent } else { pal.tok.border };
        fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, rad, col);
    }

    // 2. Left Navigation Sidebar (Code C nav pills on Titanium Neon sidebar)
    surf.fill_rect(0, body_y, nav_w, body_h, pal.cp_nav);
    surf.fill_rect(nav_w - t, body_y, t, body_h, pal.cp_nav_line);

    let nx = px(12.0, scale);
    let nw = nav_w - px(24.0, scale);
    let mut ny = body_y + px(14.0, scale);
    let pill_h = px(34.0, scale);
    let sec_h = px(18.0, scale);

    let accounts_sec = if i18n::active_locale() == "en" {
        "ACCOUNTS".to_string()
    } else {
        i18n::tr("Accounts").to_uppercase()
    };
    widgets::draw_text_vcenter(
        surf,
        text,
        nx + px(10.0, scale),
        ny,
        sec_h,
        nx + nw,
        &accounts_sec,
        10.5,
        scale,
        FontRole::UiBold,
        pal.cp_dim,
    );
    ny += sec_h + px(6.0, scale);

    let cur_is_me = app.current_cpl_user().map(|u| u.me).unwrap_or(true);
    let on_your = app.page == CplPage::Home
        || (matches!(
            app.page,
            CplPage::Name | CplPage::Password | CplPage::Picture | CplPage::Type
        ) && cur_is_me);
    let on_users = !on_your;

    let user_count = app.state.users.len();
    let group_count = app.lusr_groups().len();

    let primary_nav = [
        (
            i18n::tr("Your Account"),
            None,
            on_your,
            HitAction::CplPage(CplPage::Home, None),
        ),
        (
            i18n::tr("Other Users"),
            Some(user_count),
            on_users,
            HitAction::CplPage(CplPage::Manage, None),
        ),
        (
            i18n::tr("Groups"),
            Some(group_count),
            false,
            HitAction::NavLink("lusrmgr_groups".into()),
        ),
    ];
    for (lbl, cnt, active, act) in primary_nav {
        let r = Rect::new(nx, ny, nw, pill_h);
        let hov = app.hover_idx == Some(app.hits.len());
        widgets::draw_nav_pill(surf, text, r, lbl, cnt, active, hov, scale, pal);
        app.hits.push(HitRegion {
            rect: r,
            action: act,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        ny += pill_h + px(4.0, scale);
    }

    ny += px(10.0, scale);
    surf.fill_rect(nx + px(6.0, scale), ny, nw - px(12.0, scale), t, pal.line);
    ny += px(12.0, scale);

    let adv_sec = if i18n::active_locale() == "en" {
        "ADVANCED".to_string()
    } else {
        i18n::tr("Advanced").to_uppercase()
    };
    widgets::draw_text_vcenter(
        surf,
        text,
        nx + px(10.0, scale),
        ny,
        sec_h,
        nx + nw,
        &adv_sec,
        10.5,
        scale,
        FontRole::UiBold,
        pal.cp_dim,
    );
    ny += sec_h + px(6.0, scale);

    let tool_nav = [
        (i18n::tr("Local Users & Groups"), "lusrmgr"),
        (i18n::tr("Sign-in Options (netplwiz)"), "netplwiz"),
        (i18n::tr("PC Settings"), "pcsettings"),
        (i18n::tr("Control Panel Home"), "controlpanel"),
    ];
    for (lbl, href) in tool_nav {
        let r = Rect::new(nx, ny, nw, px(32.0, scale));
        let hov = app.hover_idx == Some(app.hits.len());
        widgets::draw_nav_pill(surf, text, r, lbl, None, false, hov, scale, pal);
        app.hits.push(HitRegion {
            rect: r,
            action: HitAction::NavLink(href.into()),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        ny += px(35.0, scale);
    }

    // 3. Top Header Bar (clean Titanium Neon bar with rounded nav pills & breadcrumbs)
    surf.fill_rect(0, 0, w, addr_h, pal.cp_addr);
    surf.fill_rect(0, addr_h - t, w, t, pal.cp_addr_line);

    let mut ax = px(12.0, scale);
    let btn_sz = px(28.0, scale);
    let by = (addr_h - btn_sz) / 2;
    let btn_rad = ModernTokens::radius_px(pal.tok.r_pill, btn_sz, btn_sz, scale);
    let nav_btns = [
        ("back", HitAction::Back, !app.history.is_empty()),
        ("forward", HitAction::Forward, !app.forward.is_empty()),
        ("up", HitAction::Up, true),
    ];
    for (glyph, act, en) in nav_btns {
        let r = Rect::new(ax, by, btn_sz, btn_sz);
        let idx = app.hits.len();
        if en && app.hover_idx == Some(idx) {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, btn_rad, pal.button_hover);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, btn_rad, t, pal.tb_hover_border);
        } else if en {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, btn_rad, pal.tok.card);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, btn_rad, t, pal.tok.border);
        }
        pictures::draw_glyph(
            surf,
            glyph,
            r.x + (btn_sz - ic16) / 2,
            r.y + (btn_sz - ic16) / 2,
            ic16,
            pal,
            en,
        );
        app.hits.push(HitRegion {
            rect: r,
            action: act,
            cursor: if en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: en,
        });
        ax += btn_sz + px(6.0, scale);
    }

    ax += px(6.0, scale);
    let app_ic = px(20.0, scale);
    pictures::draw_app_icon(surf, icons, ax, (addr_h - app_ic) / 2, app_ic, pal);
    ax += app_ic + px(8.0, scale);

    // Right side: Refresh pill button + optional Read-only badge
    let ref_lbl = i18n::t(MsgKey::Refresh);
    let ref_w = text.measure_width(ref_lbl, 11.5, scale, FontRole::UiRegular) + px(38.0, scale);
    let ref_h = px(28.0, scale);
    let ref_r = Rect::new(w - px(14.0, scale) - ref_w, (addr_h - ref_h) / 2, ref_w, ref_h);
    let ref_idx = app.hits.len();
    let ref_hov = app.hover_idx == Some(ref_idx);
    let ref_rad = ModernTokens::radius_px(pal.tok.r_pill, ref_r.w, ref_r.h, scale);
    fill_rounded_rect(
        surf,
        ref_r.x,
        ref_r.y,
        ref_r.w,
        ref_r.h,
        ref_rad,
        if ref_hov { pal.button_hover } else { pal.tok.card },
    );
    stroke_rounded_rect(
        surf,
        ref_r.x,
        ref_r.y,
        ref_r.w,
        ref_r.h,
        ref_rad,
        t,
        if ref_hov { pal.tok.border_strong } else { pal.tok.border },
    );
    pictures::draw_glyph(
        surf,
        "refresh",
        ref_r.x + px(10.0, scale),
        ref_r.y + (ref_h - ic16) / 2,
        ic16,
        pal,
        true,
    );
    widgets::draw_text_vcenter(
        surf,
        text,
        ref_r.x + px(28.0, scale),
        ref_r.y,
        ref_h,
        ref_r.x + ref_r.w - px(6.0, scale),
        ref_lbl,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    app.hits.push(HitRegion {
        rect: ref_r,
        action: HitAction::Refresh,
        cursor: CursorKind::Pointer,
        enabled: true,
    });

    let mut right_edge = ref_r.x - px(10.0, scale);
    if app.gate_reason.is_some() {
        let ro_lbl = i18n::tr("Read-only");
        let ro_w = text.measure_width(ro_lbl, 11.0, scale, FontRole::UiBold) + px(28.0, scale);
        let ro_x = right_edge - ro_w;
        if ro_x > ax + px(100.0, scale) {
            widgets::draw_pill_badge(
                surf,
                text,
                ro_x,
                (addr_h - px(22.0, scale)) / 2,
                ro_lbl,
                pal.pill_warn_bg,
                pal.pill_warn_fg,
                Some(pal.tok.warning),
                scale,
                pal,
            );
            right_edge = ro_x - px(10.0, scale);
        }
    }

    // Breadcrumb text
    let mut crumbs = vec![i18n::tr("User Accounts")];
    let cur_u = app.current_cpl_user().cloned();
    if app.page != CplPage::Home {
        let not_me = cur_u.as_ref().map(|u| !u.me).unwrap_or(false);
        if matches!(
            app.page,
            CplPage::Manage | CplPage::User | CplPage::Create | CplPage::Delete | CplPage::Confirm
        ) || not_me
        {
            crumbs.push(i18n::tr("Other Users"));
        }
        if !matches!(app.page, CplPage::Manage | CplPage::Home | CplPage::Create) && not_me {
            crumbs.push(cur_u.as_ref().map(|u| u.display()).unwrap_or_else(|| i18n::tr("Account")));
        }
        if !matches!(app.page, CplPage::Manage | CplPage::User | CplPage::Home) {
            crumbs.push(app.page.title());
        }
    }
    let crumb_str = crumbs.join("  ›  ");
    widgets::draw_text_vcenter(
        surf,
        text,
        ax,
        0,
        addr_h,
        right_edge,
        &crumb_str,
        13.0,
        scale,
        FontRole::UiBold,
        pal.cp_text,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_cpl_heading(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    heading: &str,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let h = widgets::draw_wrapped_text(
        surf,
        text,
        x,
        y,
        max_w,
        heading,
        18.5,
        scale,
        FontRole::UiBold,
        pal.cp_head,
    );
    y + h + px(12.0, scale)
}

fn user_status_dot(u: &User, pal: &Palette) -> (u8, u8, u8) {
    if u.locked {
        pal.tok.danger
    } else if u.signed_in || u.me {
        pal.tok.success
    } else {
        pal.tok.muted
    }
}

/// Draw semantic Code C role/status pills for `u`, wrapping cleanly within `max_x`.
/// Returns the bottom Y after the last pill row.
#[allow(clippy::too_many_arguments)]
fn draw_user_role_pills(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    u: &User,
    auto_user: &str,
    x: i32,
    y: i32,
    max_x: i32,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let gap_x = px(6.0, scale);
    let gap_y = px(6.0, scale);
    let pill_h = px(22.0, scale);

    let pills = user_role_pills(u, auto_user, pal);
    let mut cx = x;
    let mut cy = y;
    for (lbl, bg, fg, dot) in pills {
        let pw = user_pill_width(text, lbl, dot.is_some(), scale);
        if cx > x && cx + pw > max_x {
            cx = x;
            cy += pill_h + gap_y;
        }
        let (drawn_w, _) =
            widgets::draw_pill_badge(surf, text, cx, cy, lbl, bg, fg, dot, scale, pal);
        cx += drawn_w + gap_x;
    }
    cy + pill_h
}

type UserPill = (&'static str, (u8, u8, u8), (u8, u8, u8), Option<(u8, u8, u8)>);

/// Width of one role/status pill as laid out by [`draw_user_role_pills`].
fn user_pill_width(text: &mut TextEngine, lbl: &str, dot: bool, scale: f32) -> i32 {
    let dot_extra = if dot {
        px(6.0, scale).max(5) + px(5.0, scale)
    } else {
        0
    };
    px(18.0, scale) + dot_extra + text.measure_width(lbl, 11.0, scale, FontRole::UiBold)
}

/// Number of rows a left-to-right wrapping strip of `widths` needs inside `avail` pixels
/// (same rule as [`draw_user_role_pills`]: an item wraps only when it is not first on its row).
fn wrapped_row_count(widths: &[i32], avail: i32, gap: i32) -> usize {
    if widths.is_empty() {
        return 1;
    }
    let mut rows = 1;
    let mut cx = 0;
    for &w in widths {
        if cx > 0 && cx + w > avail {
            rows += 1;
            cx = 0;
        }
        cx += w + gap;
    }
    rows
}

/// Height of the role/status pill strip for `u` inside `avail` pixels.
fn user_role_pills_height(
    text: &mut TextEngine,
    u: &User,
    auto_user: &str,
    avail: i32,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let widths: Vec<i32> = user_role_pills(u, auto_user, pal)
        .iter()
        .map(|(lbl, _, _, dot)| user_pill_width(text, lbl, dot.is_some(), scale))
        .collect();
    let rows = wrapped_row_count(&widths, avail, px(6.0, scale)) as i32;
    rows * px(22.0, scale) + (rows - 1) * px(6.0, scale)
}

/// Semantic role/status pills for `u` (label, background, foreground, dot colour).
fn user_role_pills(u: &User, auto_user: &str, pal: &Palette) -> Vec<UserPill> {
    let mut pills: Vec<UserPill> = Vec::new();
    if u.admin() {
        pills.push((
            i18n::tr("Administrator"),
            pal.pill_admin_bg,
            pal.pill_admin_fg,
            Some(pal.accent),
        ));
    } else {
        pills.push((i18n::tr("Standard"), pal.pill_std_bg, pal.pill_std_fg, None));
    }
    if u.me {
        pills.push((
            i18n::tr("Current Session"),
            pal.pill_signed_bg,
            pal.pill_signed_fg,
            Some(pal.tok.success),
        ));
    } else if u.signed_in {
        pills.push((
            i18n::tr("Signed in"),
            pal.pill_signed_bg,
            pal.pill_signed_fg,
            Some(pal.tok.success),
        ));
    }
    if u.locked {
        pills.push((
            i18n::tr("Disabled"),
            pal.pill_danger_bg,
            pal.pill_danger_fg,
            Some(pal.tok.danger),
        ));
    } else if u.password_mode == A::MODE_NONE {
        pills.push((
            i18n::tr("No password"),
            pal.pill_warn_bg,
            pal.pill_warn_fg,
            Some(pal.tok.warning),
        ));
    }
    if u.autologin || (!auto_user.is_empty() && auto_user == u.name) {
        pills.push((
            i18n::tr("Auto sign-in"),
            pal.pill_admin_bg,
            pal.pill_admin_fg,
            Some(pal.accent),
        ));
    }
    pills
}

/// Exact wrapped height of [`draw_pill_action_row`] for `(label, shield, is_primary)` tuples.
fn pill_action_row_height(
    text: &mut TextEngine,
    max_w: i32,
    actions: &[(&str, bool, bool)],
    scale: f32,
) -> i32 {
    if actions.is_empty() {
        return 0;
    }
    let bh = px(30.0, scale);
    let gap_x = px(8.0, scale);
    let gap_y = px(8.0, scale);
    let mut cx = 0;
    let mut rows = 1;
    for (lbl, shield, primary) in actions {
        let role = if *primary {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(lbl, 12.0, scale, role);
        let sh_extra = if *shield { px(20.0, scale) } else { 0 };
        let bw = (tw + sh_extra + px(26.0, scale)).max(px(96.0, scale));
        if cx > 0 && cx + bw > max_w {
            rows += 1;
            cx = 0;
        }
        cx += bw + gap_x;
    }
    rows * bh + (rows - 1) * gap_y
}

/// Draw a horizontal wrapping row of Code C full-pill buttons. Returns bottom Y.
#[allow(clippy::too_many_arguments)]
fn draw_pill_action_row(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    y: i32,
    max_w: i32,
    actions: &[(&str, bool, bool, bool, HitAction)], // (label, shield, enabled, is_primary, action)
    scale: f32,
    pal: &Palette,
) -> i32 {
    let bh = px(30.0, scale);
    let gap_x = px(8.0, scale);
    let gap_y = px(8.0, scale);
    let mut cx = x;
    let mut cy = y;
    for (lbl, shield, en, primary, act) in actions {
        let role = if *primary {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(lbl, 12.0, scale, role);
        let sh_extra = if *shield { px(20.0, scale) } else { 0 };
        let bw = (tw + sh_extra + px(26.0, scale)).max(px(96.0, scale));
        if cx > x && cx + bw > x + max_w {
            cx = x;
            cy += bh + gap_y;
        }
        let r = Rect::new(cx, cy, bw, bh);
        let hov = *en && app.hover_idx == Some(app.hits.len());
        widgets::draw_button(
            surf, text, icons, r, lbl, *shield, *en, hov, *primary, scale, pal,
        );
        app.hits.push(HitRegion {
            rect: r,
            action: act.clone(),
            cursor: if *en {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled: *en,
        });
        cx += bw + gap_x;
    }
    cy + bh
}

/// Height of a [`draw_user_tile`] card of width `w`: grows with the pill rows so wrapped
/// status pills (Administrator · Current Session · Auto sign-in…) stay inside the card.
fn user_tile_height(
    text: &mut TextEngine,
    u: &User,
    auto_user: &str,
    w: i32,
    avatar_logical: f32,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let av = px(avatar_logical, scale);
    let pad = px(14.0, scale);
    let name_h = px(20.0, scale);
    let handle_h = px(16.0, scale);
    let tx_off = pad + av + px(14.0, scale);
    let avail = w - tx_off - pad;
    let pills_h =
        user_role_pills_height(text, u, auto_user, avail, scale, pal) + px(4.0, scale);
    let text_block_h = name_h + handle_h + px(6.0, scale) + pills_h;
    av.max(text_block_h) + pad * 2
}

/// Draw a Code C user card (clickable elevated `draw_card` on Manage, or compact `tok.card2`
/// summary strip inside form cards).
#[allow(clippy::too_many_arguments)]
fn draw_user_tile(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    u: &User,
    x: i32,
    y: i32,
    w: i32,
    avatar_logical: f32,
    clickable: bool,
    min_h: i32,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let auto_user = AL::effective().user;
    let card_h = user_tile_height(text, u, &auto_user, w, avatar_logical, scale, pal).max(min_h);
    let av = px(avatar_logical, scale);
    let pad = px(14.0, scale);
    let name_h = px(20.0, scale);
    let handle_h = px(16.0, scale);
    let bw = px(1.0, scale).max(1);

    let bg_for_cutout = if clickable {
        let r = Rect::new(x, y, w, card_h);
        let hov = app.hover_idx == Some(app.hits.len());
        if hov {
            let rad = ModernTokens::radius_px(pal.tok.r_card, r.w, r.h, scale);
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.tile_hover);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bw, pal.accent);
        } else {
            draw_card(surf, r.x, r.y, r.w, r.h, scale, &pal.tok);
        }
        app.hits.push(HitRegion {
            rect: r,
            action: HitAction::CplPage(
                if u.me { CplPage::Home } else { CplPage::User },
                Some(u.name.clone()),
            ),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        if hov { pal.tile_hover } else { pal.tok.card }
    } else {
        let rad = ModernTokens::radius_px(pal.tok.r_input, w, card_h, scale);
        fill_rounded_rect(surf, x, y, w, card_h, rad, pal.tok.card2);
        stroke_rounded_rect(surf, x, y, w, card_h, rad, bw, pal.tok.border);
        pal.tok.card2
    };

    let pic_x = x + pad;
    let pic_y = y + (card_h - av) / 2;
    let dot_col = user_status_dot(u, pal);
    pictures::draw_circular_avatar(
        surf,
        text,
        icons,
        &u.icon,
        u.display(),
        pic_x,
        pic_y,
        av,
        scale,
        u.locked,
        if u.me { Some(pal.accent) } else { None },
        Some((dot_col, bg_for_cutout)),
        true,
        pal,
    );

    let tx = pic_x + av + px(14.0, scale);
    let clip_x = x + w - pad;
    let mut ty = y + pad;
    widgets::draw_text_vcenter(
        surf,
        text,
        tx,
        ty,
        name_h,
        clip_x,
        u.display(),
        14.0,
        scale,
        FontRole::UiBold,
        pal.cp_text,
    );
    ty += name_h;
    let sub = format!("@{}  ·  {}", u.name, u.password_display());
    widgets::draw_text_vcenter(
        surf,
        text,
        tx,
        ty,
        handle_h,
        clip_x,
        &sub,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
    );
    ty += handle_h + px(6.0, scale);
    let _ = draw_user_role_pills(surf, text, u, &auto_user, tx, ty, clip_x, scale, pal);
    card_h
}

#[allow(clippy::too_many_arguments)]
fn draw_info_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    msg: &str,
    kind: &str, // "info" | "red" | "block"
    scale: f32,
    pal: &Palette,
) -> i32 {
    let t = px(1.0, scale).max(1);
    let (bg, bdr, glyph, ic_sz) = match kind {
        "red" => (pal.red_bg, pal.red_line, "warning", px(20.0, scale)),
        "block" => (pal.tok.card2, pal.tok.border_strong, "info", px(16.0, scale)),
        _ => (pal.cp_busy_bg, pal.cp_busy_line, "info", px(16.0, scale)),
    };
    let text_x = x + px(12.0, scale) + ic_sz + px(10.0, scale);
    let text_w = (w - (text_x - x) - px(12.0, scale)).max(px(120.0, scale));
    let lines = widgets::wrap_lines(text, msg, text_w, 12.0, scale, FontRole::UiRegular);
    let lh = px(17.5, scale);
    let box_h = ((lines.len() as i32) * lh).max(ic_sz) + px(18.0, scale);
    let rad = ModernTokens::radius_px(pal.tok.r_input, w, box_h, scale);
    fill_rounded_rect(surf, x, y, w, box_h, rad, bg);
    stroke_rounded_rect(surf, x, y, w, box_h, rad, t, bdr);
    pictures::draw_glyph(
        surf,
        glyph,
        x + px(12.0, scale),
        y + px(9.0, scale),
        ic_sz,
        pal,
        true,
    );
    widgets::draw_wrapped_text(
        surf,
        text,
        text_x,
        y + px(9.0, scale),
        text_w,
        msg,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_text,
    );
    y + box_h + px(12.0, scale)
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_home(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(me) = app.state.me().cloned() else {
        y = draw_cpl_heading(surf, text, x, y, w, i18n::tr("User Accounts"), scale, pal);
        widgets::draw_wrapped_text(
            surf,
            text,
            x,
            y,
            w,
            i18n::tr("The accounts could not be read."),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
        );
        return;
    };

    let auto_user = AL::effective().user;
    let can = app.gate_reason.is_none();
    let pad = px(16.0, scale);
    let t = px(1.0, scale).max(1);

    // -----------------------------------------------------------------------
    // 1. Hero Profile Card (12 lpx elevated C6 Titanium Neon card)
    // -----------------------------------------------------------------------
    let av_sz = px(76.0, scale);
    let type_blocked = me.admin() && rules::last_admin(&app.state, &me);
    let inner_x = x + pad;
    let inner_w = w - pad * 2;
    let info_x = inner_x + av_sz + px(16.0, scale);
    let info_w = (inner_w - av_sz - px(16.0, scale)).max(px(160.0, scale));

    let hero_pills_h = user_role_pills_height(text, &me, &auto_user, info_w, scale, pal);
    let info_block_h = px(24.0, scale) + px(6.0, scale) + hero_pills_h + px(4.0, scale);
    let top_block_h = av_sz.max(info_block_h);

    let hero_action_specs: [(&str, bool, bool); 4] = [
        (i18n::tr("Change password…"), true, true),
        (i18n::tr("Change picture…"), false, false),
        (i18n::tr("Edit name…"), false, false),
        (i18n::tr("Account type…"), true, false),
    ];
    let hero_btns_h = pill_action_row_height(text, inner_w, &hero_action_specs, scale);
    let type_blocked_msg = i18n::tr(
        "Only administrator on this PC — promote another account before changing your account type.",
    );
    let type_blocked_h = if type_blocked {
        let lines = widgets::wrap_lines(text, type_blocked_msg, inner_w, 11.0, scale, FontRole::UiRegular);
        (lines.len() as i32) * px(15.5, scale) + px(6.0, scale)
    } else {
        0
    };
    let hero_h = pad
        + top_block_h
        + px(14.0, scale)
        + hero_btns_h
        + type_blocked_h
        + pad;

    draw_card(surf, x, y, w, hero_h, scale, &pal.tok);

    // Clickable circular avatar with accent ring + emerald online dot
    let av_r = Rect::new(inner_x, y + pad, av_sz, av_sz);
    let av_hov = app.hover_idx == Some(app.hits.len());
    pictures::draw_circular_avatar(
        surf,
        text,
        icons,
        &me.icon,
        me.display(),
        av_r.x,
        av_r.y,
        av_sz,
        scale,
        me.locked,
        Some(if av_hov { pal.accent_hover } else { pal.accent }),
        Some((user_status_dot(&me, pal), pal.tok.card)),
        false,
        pal,
    );
    app.hits.push(HitRegion {
        rect: av_r,
        action: HitAction::CplPage(CplPage::Picture, Some(me.name.clone())),
        cursor: CursorKind::Pointer,
        enabled: true,
    });

    // Bold Full Name + @username + UID
    let mut ty = y + pad + px(2.0, scale);
    let name_h = px(24.0, scale);
    let name_w = widgets::draw_text_vcenter(
        surf,
        text,
        info_x,
        ty,
        name_h,
        inner_x + inner_w,
        me.display(),
        19.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let handle = format!("@{}  ·  UID {}", me.name, me.uid);
    let hx = info_x + name_w + px(10.0, scale);
    if hx + px(80.0, scale) < inner_x + inner_w {
        widgets::draw_text_vcenter(
            surf,
            text,
            hx,
            ty + px(2.0, scale),
            name_h,
            inner_x + inner_w,
            &handle,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        ty += name_h + px(6.0, scale);
    } else {
        ty += name_h + px(2.0, scale);
        widgets::draw_text_vcenter(
            surf,
            text,
            info_x,
            ty,
            px(16.0, scale),
            inner_x + inner_w,
            &handle,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        ty += px(20.0, scale);
    }

    // Semantic role pills
    let _ = draw_user_role_pills(
        surf,
        text,
        &me,
        &auto_user,
        info_x,
        ty,
        info_x + info_w,
        scale,
        pal,
    );

    // Quick full-pill actions row inside Hero Card
    let act_y = y + pad + top_block_h + px(14.0, scale);
    let after_btns = draw_pill_action_row(
        app,
        surf,
        text,
        icons,
        inner_x,
        act_y,
        inner_w,
        &[
            (
                i18n::tr("Change password…"),
                true,
                true,
                true,
                HitAction::CplPage(CplPage::Password, Some(me.name.clone())),
            ),
            (
                i18n::tr("Change picture…"),
                false,
                true,
                false,
                HitAction::CplPage(CplPage::Picture, Some(me.name.clone())),
            ),
            (
                i18n::tr("Edit name…"),
                false,
                true,
                false,
                HitAction::CplPage(CplPage::Name, Some(me.name.clone())),
            ),
            (
                i18n::tr("Account type…"),
                true,
                !type_blocked,
                false,
                HitAction::CplPage(CplPage::Type, Some(me.name.clone())),
            ),
        ],
        scale,
        pal,
    );
    if type_blocked {
        widgets::draw_wrapped_text(
            surf,
            text,
            inner_x,
            after_btns + px(4.0, scale),
            inner_w,
            type_blocked_msg,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
    y += hero_h + px(12.0, scale);

    // -----------------------------------------------------------------------
    // 2. Sign-in & Autologin Card (12 lpx elevated card + pill toggle switch)
    // -----------------------------------------------------------------------
    let auto_on = !auto_user.is_empty();
    let blockers = AL::blockers();
    let status_line = if auto_on {
        if i18n::active_locale() == "en" {
            format!("Automatic sign-in is enabled for @{auto_user}. Takes effect at next startup.")
        } else {
            format!(
                "{}: @{auto_user} ({})",
                i18n::tr("Automatic Sign-in"),
                i18n::tr("takes effect at next login")
            )
        }
    } else {
        i18n::tr("Password sign-in is required at startup (automatic sign-in is off).").to_string()
    };
    let keyring_note = i18n::tr(
        "Your login keyring keeps its own password so saved browser and app sign-ins stay unlocked. The lock screen still protects your session when locked.",
    );
    let note_lines = widgets::wrap_lines(
        text,
        keyring_note,
        inner_w,
        11.5,
        scale,
        FontRole::UiRegular,
    );
    // "Choose account…" sits right of the status text; the keyring note starts below both, so
    // its full-width lines never run under the button (seen in Light at 200%).
    let ch_lbl = i18n::tr("Choose account…");
    let has_chooser = app.state.users.len() > 1;
    let ch_w = text.measure_width(ch_lbl, 11.5, scale, FontRole::UiRegular) + px(24.0, scale);
    let ch_h = px(26.0, scale);
    let status_max_w = if has_chooser {
        (inner_w - ch_w - px(12.0, scale)).max(px(140.0, scale))
    } else {
        inner_w
    };
    let status_lines = widgets::wrap_lines(
        text,
        &status_line,
        status_max_w,
        12.0,
        scale,
        FontRole::UiRegular,
    );
    let status_block_h = {
        let text_h = (status_lines.len() as i32) * px(16.5, scale);
        if has_chooser {
            text_h.max(ch_h - px(2.0, scale))
        } else {
            text_h
        }
    };
    let blocker_h = if blockers.is_empty() { 0 } else { px(22.0, scale) };
    let sign_h = pad
        + px(26.0, scale)
        + px(6.0, scale)
        + status_block_h
        + px(6.0, scale)
        + (note_lines.len() as i32) * px(16.0, scale)
        + blocker_h
        + pad;

    draw_card(surf, x, y, w, sign_h, scale, &pal.tok);
    let mut sy = y + pad;
    let auto_title = i18n::tr("Automatic Sign-in");
    let tog_r = widgets::draw_toggle_row(
        surf,
        text,
        inner_x,
        sy,
        inner_w,
        auto_title,
        auto_on,
        can,
        scale,
        pal,
    );
    // Crisp Auto-login status badge next to "Automatic Sign-in"
    let title_w = text.measure_width(auto_title, 12.5, scale, FontRole::UiBold);
    let (badge_lbl, badge_bg, badge_fg, badge_dot) = if auto_on {
        (
            i18n::tr("Auto-login: On"),
            pal.pill_signed_bg,
            pal.pill_signed_fg,
            Some(pal.tok.success),
        )
    } else {
        (i18n::tr("Auto-login: Off"), pal.pill_std_bg, pal.pill_std_fg, None)
    };
    let badge_x = inner_x + title_w + px(10.0, scale);
    let badge_w = px(18.0, scale)
        + if badge_dot.is_some() {
            px(6.0, scale).max(5) + px(5.0, scale)
        } else {
            0
        }
        + text.measure_width(badge_lbl, 11.0, scale, FontRole::UiBold);
    let sw_left = inner_x + inner_w - px(42.0, scale) - px(10.0, scale);
    if badge_x + badge_w <= sw_left {
        widgets::draw_pill_badge(
            surf,
            text,
            badge_x,
            sy + (tog_r.h - px(22.0, scale)) / 2,
            badge_lbl,
            badge_bg,
            badge_fg,
            badge_dot,
            scale,
            pal,
        );
    }
    app.hits.push(HitRegion {
        rect: tog_r,
        action: HitAction::ToggleAutologin,
        cursor: if can {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: can,
    });
    sy += tog_r.h + px(6.0, scale);

    let mut chooser_bottom = sy;
    if has_chooser {
        let ch_r = Rect::new(inner_x + inner_w - ch_w, sy - px(2.0, scale), ch_w, ch_h);
        let ch_hov = can && app.hover_idx == Some(app.hits.len());
        widgets::draw_button(
            surf, text, icons, ch_r, ch_lbl, false, can, ch_hov, false, scale, pal,
        );
        app.hits.push(HitRegion {
            rect: ch_r,
            action: HitAction::ChooseAutologin,
            cursor: if can {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled: can,
        });
        chooser_bottom = ch_r.y + ch_r.h;
    }

    let sh = widgets::draw_wrapped_text(
        surf,
        text,
        inner_x,
        sy,
        status_max_w,
        &status_line,
        12.0,
        scale,
        FontRole::UiRegular,
        if auto_on { pal.text } else { pal.text_dim },
    );
    sy = (sy + sh).max(chooser_bottom) + px(6.0, scale);
    let nh = widgets::draw_wrapped_text(
        surf,
        text,
        inner_x,
        sy,
        inner_w,
        keyring_note,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    sy += nh;
    if !blockers.is_empty() {
        let bmsg = if i18n::active_locale() == "en" {
            format!("Also set in {} (outside AccountsService).", blockers.join(", "))
        } else {
            format!("{}: {}", i18n::tr("Automatic Sign-in"), blockers.join(", "))
        };
        widgets::draw_text_vcenter(
            surf,
            text,
            inner_x,
            sy + px(4.0, scale),
            px(18.0, scale),
            inner_x + inner_w,
            &bmsg,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.pill_warn_fg,
        );
    }
    y += sign_h + px(12.0, scale);

    // -----------------------------------------------------------------------
    // 3. Users & Groups Card (12 lpx elevated card)
    // -----------------------------------------------------------------------
    let users = app.state.users.clone();
    let shown_users = users.len().min(4);
    let row_h = px(48.0, scale);
    let row_gap = px(6.0, scale);
    let admin_cnt = app.state.admins(false).len();

    // Measure wrapped height of group chips for `me.groups`
    let chip_h = px(24.0, scale);
    let chip_gap = px(6.0, scale);
    let mut chip_rows = 1i32;
    let mut cx_sim = 0i32;
    for gname in &me.groups {
        let cw = px(32.0, scale) + text.measure_width(gname, 11.5, scale, FontRole::UiBold);
        if cx_sim > 0 && cx_sim + cw > inner_w {
            chip_rows += 1;
            cx_sim = 0;
        }
        cx_sim += cw + chip_gap;
    }
    let groups_block_h = if me.groups.is_empty() {
        px(28.0, scale)
    } else {
        px(30.0, scale) + chip_rows * chip_h + (chip_rows - 1) * chip_gap
    };

    let users_h = pad
        + px(30.0, scale)
        + px(10.0, scale)
        + (shown_users as i32) * row_h
        + (shown_users.saturating_sub(1) as i32) * row_gap
        + px(14.0, scale)
        + t
        + px(12.0, scale)
        + groups_block_h
        + pad;

    draw_card(surf, x, y, w, users_h, scale, &pal.tok);
    let mut uy = y + pad;

    // Header row with title + "+ Add account" primary pill + "All users" secondary pill
    let add_lbl = i18n::tr("+ Add account");
    let add_w = text.measure_width(add_lbl, 12.0, scale, FontRole::UiBold) + px(42.0, scale);
    let btn_h = px(28.0, scale);
    let add_r = Rect::new(inner_x + inner_w - add_w, uy, add_w, btn_h);
    let add_hov = can && app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf, text, icons, add_r, add_lbl, true, can, add_hov, true, scale, pal,
    );
    app.hits.push(HitRegion {
        rect: add_r,
        action: HitAction::CplPage(CplPage::Create, None),
        cursor: if can {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: can,
    });

    let all_lbl = i18n::tr("Manage all");
    let all_w = text.measure_width(all_lbl, 12.0, scale, FontRole::UiRegular) + px(24.0, scale);
    let all_r = Rect::new(add_r.x - px(8.0, scale) - all_w, uy, all_w, btn_h);
    let all_hov = app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf, text, icons, all_r, all_lbl, false, true, all_hov, false, scale, pal,
    );
    app.hits.push(HitRegion {
        rect: all_r,
        action: HitAction::CplPage(CplPage::Manage, None),
        cursor: CursorKind::Pointer,
        enabled: true,
    });

    let u_summary = if i18n::active_locale() == "en" {
        format!(
            "Accounts on this PC  ·  {} total, {} admin",
            users.len(),
            admin_cnt
        )
    } else {
        format!(
            "{}  ·  {}: {}, {}: {}",
            i18n::tr("Accounts on this PC"),
            i18n::tr("Total"),
            users.len(),
            i18n::tr("Admin"),
            admin_cnt
        )
    };
    widgets::draw_text_vcenter(
        surf,
        text,
        inner_x,
        uy,
        btn_h,
        all_r.x - px(10.0, scale),
        &u_summary,
        13.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    uy += px(30.0, scale) + px(10.0, scale);

    // Compact rounded user rows
    let mini_av = px(32.0, scale);
    for u in users.iter().take(shown_users) {
        let rr = Rect::new(inner_x, uy, inner_w, row_h);
        let hov = app.hover_idx == Some(app.hits.len());
        let row_bg = if hov { pal.tok.hover } else { pal.tok.card2 };
        let row_rad = ModernTokens::radius_px(pal.tok.r_input, rr.w, rr.h, scale);
        fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, row_rad, row_bg);
        stroke_rounded_rect(
            surf,
            rr.x,
            rr.y,
            rr.w,
            rr.h,
            row_rad,
            t,
            if hov { pal.tok.border_strong } else { pal.tok.border },
        );

        pictures::draw_circular_avatar(
            surf,
            text,
            icons,
            &u.icon,
            u.display(),
            rr.x + px(10.0, scale),
            rr.y + (row_h - mini_av) / 2,
            mini_av,
            scale,
            u.locked,
            None,
            Some((user_status_dot(u, pal), row_bg)),
            true,
            pal,
        );

        // Right-aligned role badge + optional status badge
        let mut rx = rr.x + rr.w - px(10.0, scale);
        let (rlbl, rbg, rfg, rdot) = if u.admin() {
            (
                i18n::tr("Administrator"),
                pal.pill_admin_bg,
                pal.pill_admin_fg,
                Some(pal.accent),
            )
        } else {
            (i18n::tr("Standard"), pal.pill_std_bg, pal.pill_std_fg, None)
        };
        let rdot_w = if rdot.is_some() {
            px(6.0, scale).max(5) + px(5.0, scale)
        } else {
            0
        };
        let rw = px(18.0, scale)
            + rdot_w
            + text.measure_width(rlbl, 11.0, scale, FontRole::UiBold);
        rx -= rw;
        widgets::draw_pill_badge(
            surf,
            text,
            rx,
            rr.y + (row_h - px(22.0, scale)) / 2,
            rlbl,
            rbg,
            rfg,
            rdot,
            scale,
            pal,
        );
        if u.me {
            let slbl = i18n::tr("You");
            let sw = px(18.0, scale)
                + px(6.0, scale).max(5)
                + px(5.0, scale)
                + text.measure_width(slbl, 11.0, scale, FontRole::UiBold);
            rx -= sw + px(6.0, scale);
            widgets::draw_pill_badge(
                surf,
                text,
                rx,
                rr.y + (row_h - px(22.0, scale)) / 2,
                slbl,
                pal.pill_signed_bg,
                pal.pill_signed_fg,
                Some(pal.tok.success),
                scale,
                pal,
            );
        } else if u.locked {
            let slbl = i18n::tr("Disabled");
            let sw = px(18.0, scale)
                + px(6.0, scale).max(5)
                + px(5.0, scale)
                + text.measure_width(slbl, 11.0, scale, FontRole::UiBold);
            rx -= sw + px(6.0, scale);
            widgets::draw_pill_badge(
                surf,
                text,
                rx,
                rr.y + (row_h - px(22.0, scale)) / 2,
                slbl,
                pal.pill_danger_bg,
                pal.pill_danger_fg,
                Some(pal.tok.danger),
                scale,
                pal,
            );
        }

        let tx = rr.x + px(10.0, scale) + mini_av + px(12.0, scale);
        widgets::draw_text_vcenter(
            surf,
            text,
            tx,
            rr.y + px(5.0, scale),
            px(19.0, scale),
            rx - px(8.0, scale),
            u.display(),
            12.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let sub = format!("@{}  ·  {}", u.name, u.password_display());
        widgets::draw_text_vcenter(
            surf,
            text,
            tx,
            rr.y + px(24.0, scale),
            px(16.0, scale),
            rx - px(8.0, scale),
            &sub,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        app.hits.push(HitRegion {
            rect: rr,
            action: HitAction::CplPage(
                if u.me { CplPage::Home } else { CplPage::User },
                Some(u.name.clone()),
            ),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        uy += row_h + row_gap;
    }

    // Divider before Groups strip
    uy += px(8.0, scale);
    surf.fill_rect(inner_x, uy, inner_w, t, pal.tok.border);
    uy += px(12.0, scale);

    // Group memberships header + "Edit groups…" button
    let eg_lbl = i18n::tr("Edit groups…");
    let eg_w = text.measure_width(eg_lbl, 11.5, scale, FontRole::UiRegular) + px(24.0, scale);
    let eg_h = px(24.0, scale);
    let eg_r = Rect::new(inner_x + inner_w - eg_w, uy, eg_w, eg_h);
    let eg_hov = app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf, text, icons, eg_r, eg_lbl, false, true, eg_hov, false, scale, pal,
    );
    app.hits.push(HitRegion {
        rect: eg_r,
        action: HitAction::OpenUserProps(me.name.clone(), 1),
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    widgets::draw_text_vcenter(
        surf,
        text,
        inner_x,
        uy,
        eg_h,
        eg_r.x - px(8.0, scale),
        i18n::tr("Group Memberships"),
        12.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    uy += px(30.0, scale);

    // Wrapping pill chips for `me.groups`
    let mut gx = inner_x;
    let mut gy = uy;
    for gname in &me.groups {
        let powerful = A::POWERFUL_GROUPS.contains(&gname.as_str());
        let est_w = px(32.0, scale) + text.measure_width(gname, 11.5, scale, FontRole::UiBold);
        if gx > inner_x && gx + est_w > inner_x + inner_w {
            gx = inner_x;
            gy += chip_h + chip_gap;
        }
        let cr = widgets::draw_chip(
            surf, text, gx, gy, gname, true, powerful, false, true, scale, pal,
        );
        gx += cr.w + chip_gap;
    }

    y += users_h + px(10.0, scale);
    widgets::draw_wrapped_text(
        surf,
        text,
        x + px(4.0, scale),
        y,
        w - px(8.0, scale),
        i18n::tr("Administrator elevation is handled via polkit password prompts (replaces legacy UAC sliders)."),
        11.0,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_manage(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let can = app.gate_reason.is_none();
    let add_lbl = i18n::tr("+ Add account");
    let add_w = text.measure_width(add_lbl, 12.0, scale, FontRole::UiBold) + px(42.0, scale);
    let add_h = px(30.0, scale);
    let add_r = Rect::new(x + w - add_w, y, add_w, add_h);
    let add_hov = can && app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf, text, icons, add_r, add_lbl, true, can, add_hov, true, scale, pal,
    );
    app.hits.push(HitRegion {
        rect: add_r,
        action: HitAction::CplPage(CplPage::Create, None),
        cursor: if can {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: can,
    });

    let _ = widgets::draw_text_vcenter(
        surf,
        text,
        x,
        y,
        add_h,
        add_r.x - px(12.0, scale),
        i18n::tr("Accounts on this PC"),
        18.5,
        scale,
        FontRole::UiBold,
        pal.cp_head,
    );
    y += add_h + px(14.0, scale);

    let users = app.state.users.clone();
    let gap = px(12.0, scale);
    let cols = if users.len() > 1 && w >= px(580.0, scale) {
        2
    } else {
        1
    };
    let card_w = if cols == 2 { (w - gap) / 2 } else { w };
    let mut row_y = y;
    let auto_user = AL::effective().user;
    let mut i = 0;
    while i < users.len() {
        // Both tiles of a row share one height so their bottoms line up.
        let row_h = users[i..users.len().min(i + cols)]
            .iter()
            .map(|u| user_tile_height(text, u, &auto_user, card_w, 52.0, scale, pal))
            .max()
            .unwrap_or(0);
        let h0 = draw_user_tile(
            app,
            surf,
            text,
            icons,
            &users[i],
            x,
            row_y,
            card_w,
            52.0,
            true,
            row_h,
            scale,
            pal,
        );
        let mut max_h = h0;
        if cols == 2 && i + 1 < users.len() {
            let h1 = draw_user_tile(
                app,
                surf,
                text,
                icons,
                &users[i + 1],
                x + card_w + gap,
                row_y,
                card_w,
                52.0,
                true,
                row_h,
                scale,
                pal,
            );
            max_h = max_h.max(h1);
        }
        row_y += max_h + gap;
        i += cols;
    }

    row_y += px(4.0, scale);
    let _ = draw_info_box(surf, text, x, row_y, w, i18n::tr(NEW_ACCOUNT_NOTE), "info", scale, pal);
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_user(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(u) = app.current_cpl_user().cloned() else {
        let _ = draw_cpl_heading(
            surf,
            text,
            x,
            y,
            w,
            i18n::tr("This account no longer exists."),
            scale,
            pal,
        );
        return;
    };
    let auto_user = AL::effective().user;
    let can = app.gate_reason.is_none();
    let pad = px(16.0, scale);
    let inner_x = x + pad;
    let inner_w = w - pad * 2;

    // 1. User Hero Card
    let av_sz = px(68.0, scale);
    let type_v = if u.admin() && rules::last_admin(&app.state, &u) {
        Some(rules::set_type(&app.state, &u, A::STANDARD))
    } else {
        None
    };
    let type_block = type_v
        .as_ref()
        .and_then(|v| if !v.ok { v.reason.as_deref() } else { None });
    let info_x = inner_x + av_sz + px(16.0, scale);
    let info_w = (inner_w - av_sz - px(16.0, scale)).max(px(160.0, scale));
    let u_pills_h = user_role_pills_height(text, &u, &auto_user, info_w, scale, pal);
    let top_block_h = av_sz.max(px(24.0, scale) + px(16.0, scale) + px(4.0, scale) + u_pills_h);
    let pw_label = if u.password_mode != A::MODE_REGULAR {
        i18n::tr("Create password…")
    } else {
        i18n::tr("Change password…")
    };
    let u_action_specs: [(&str, bool, bool); 5] = [
        (pw_label, true, true),
        (i18n::tr("Edit name…"), true, false),
        (i18n::tr("Change picture…"), true, false),
        (i18n::tr("Account type…"), true, false),
        (i18n::tr("Properties…"), false, false),
    ];
    let btns_h = pill_action_row_height(text, inner_w, &u_action_specs, scale);
    let type_block_h = if let Some(reason) = type_block {
        let lines = widgets::wrap_lines(text, reason, inner_w, 11.0, scale, FontRole::UiRegular);
        (lines.len() as i32) * px(15.5, scale) + px(6.0, scale)
    } else {
        0
    };
    let hero_h = pad
        + top_block_h
        + px(14.0, scale)
        + btns_h
        + type_block_h
        + pad;

    draw_card(surf, x, y, w, hero_h, scale, &pal.tok);
    let av_r = Rect::new(inner_x, y + pad, av_sz, av_sz);
    let av_hov = app.hover_idx == Some(app.hits.len());
    pictures::draw_circular_avatar(
        surf,
        text,
        icons,
        &u.icon,
        u.display(),
        av_r.x,
        av_r.y,
        av_sz,
        scale,
        u.locked,
        Some(if av_hov { pal.accent_hover } else { pal.accent }),
        Some((user_status_dot(&u, pal), pal.tok.card)),
        false,
        pal,
    );
    app.hits.push(HitRegion {
        rect: av_r,
        action: HitAction::CplPage(CplPage::Picture, Some(u.name.clone())),
        cursor: CursorKind::Pointer,
        enabled: true,
    });

    let mut ty = y + pad;
    widgets::draw_text_vcenter(
        surf,
        text,
        info_x,
        ty,
        px(24.0, scale),
        inner_x + inner_w,
        u.display(),
        18.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    ty += px(24.0, scale);
    let sub = format!("@{}  ·  UID {}  ·  {}", u.name, u.uid, u.password_display());
    widgets::draw_text_vcenter(
        surf,
        text,
        info_x,
        ty,
        px(16.0, scale),
        inner_x + inner_w,
        &sub,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    ty += px(20.0, scale);
    let _ = draw_user_role_pills(
        surf,
        text,
        &u,
        &auto_user,
        info_x,
        ty,
        inner_x + inner_w,
        scale,
        pal,
    );

    let after_btns = draw_pill_action_row(
        app,
        surf,
        text,
        icons,
        inner_x,
        y + pad + top_block_h + px(14.0, scale),
        inner_w,
        &[
            (
                pw_label,
                true,
                true,
                true,
                HitAction::CplPage(CplPage::Password, Some(u.name.clone())),
            ),
            (
                i18n::tr("Edit name…"),
                true,
                true,
                false,
                HitAction::CplPage(CplPage::Name, Some(u.name.clone())),
            ),
            (
                i18n::tr("Change picture…"),
                true,
                true,
                false,
                HitAction::CplPage(CplPage::Picture, Some(u.name.clone())),
            ),
            (
                i18n::tr("Account type…"),
                true,
                type_block.is_none(),
                false,
                HitAction::CplPage(CplPage::Type, Some(u.name.clone())),
            ),
            (
                i18n::tr("Properties…"),
                false,
                true,
                false,
                HitAction::OpenUserProps(u.name.clone(), 0),
            ),
        ],
        scale,
        pal,
    );
    if let Some(reason) = type_block {
        widgets::draw_wrapped_text(
            surf,
            text,
            inner_x,
            after_btns + px(4.0, scale),
            inner_w,
            reason,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
    y += hero_h + px(12.0, scale);

    // 2. Group Memberships Card
    let chip_h = px(24.0, scale);
    let chip_gap = px(6.0, scale);
    let mut chip_rows = 1i32;
    let mut cx_sim = 0i32;
    for gname in &u.groups {
        let cw = px(32.0, scale) + text.measure_width(gname, 11.5, scale, FontRole::UiBold);
        if cx_sim > 0 && cx_sim + cw > inner_w {
            chip_rows += 1;
            cx_sim = 0;
        }
        cx_sim += cw + chip_gap;
    }
    let grp_h = pad
        + px(28.0, scale)
        + px(8.0, scale)
        + chip_rows * chip_h
        + (chip_rows - 1) * chip_gap
        + pad;
    draw_card(surf, x, y, w, grp_h, scale, &pal.tok);
    let gy0 = y + pad;
    let eg_lbl = i18n::tr("Edit groups…");
    let eg_w = text.measure_width(eg_lbl, 11.5, scale, FontRole::UiRegular) + px(24.0, scale);
    let eg_r = Rect::new(inner_x + inner_w - eg_w, gy0, eg_w, px(26.0, scale));
    let eg_hov = app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf, text, icons, eg_r, eg_lbl, false, true, eg_hov, false, scale, pal,
    );
    app.hits.push(HitRegion {
        rect: eg_r,
        action: HitAction::OpenUserProps(u.name.clone(), 1),
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    widgets::draw_text_vcenter(
        surf,
        text,
        inner_x,
        gy0,
        px(26.0, scale),
        eg_r.x - px(8.0, scale),
        i18n::tr("Group Memberships"),
        13.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let mut gx = inner_x;
    let mut gy = gy0 + px(36.0, scale);
    for gname in &u.groups {
        let powerful = A::POWERFUL_GROUPS.contains(&gname.as_str());
        let est_w = px(32.0, scale) + text.measure_width(gname, 11.5, scale, FontRole::UiBold);
        if gx > inner_x && gx + est_w > inner_x + inner_w {
            gx = inner_x;
            gy += chip_h + chip_gap;
        }
        let cr = widgets::draw_chip(
            surf, text, gx, gy, gname, true, powerful, false, true, scale, pal,
        );
        gx += cr.w + chip_gap;
    }
    y += grp_h + px(12.0, scale);

    // 3. Danger Zone Card (Delete account with hard-block explanation)
    let del_v = rules::delete(&app.state, &u, false);
    let del_desc = if let Some(ref why) = del_v.reason {
        why.clone()
    } else if i18n::active_locale() == "en" {
        format!(
            "Delete {}'s account with options to keep, delete, or leave files in {}.",
            u.display(),
            u.home
        )
    } else {
        format!(
            "{}: {} ({})",
            i18n::tr("Delete Account"),
            u.display(),
            u.home
        )
    };
    let del_lbl = i18n::tr("Delete Account");
    let del_btn_w = (text.measure_width(del_lbl, 12.0, scale, FontRole::UiBold) + px(46.0, scale))
        .max(px(152.0, scale));
    let desc_w = (inner_w - del_btn_w - px(16.0, scale)).max(px(160.0, scale));
    let dlines = widgets::wrap_lines(text, &del_desc, desc_w, 12.0, scale, FontRole::UiRegular);
    let dz_h = pad + px(28.0, scale) + (dlines.len() as i32) * px(17.0, scale) + pad;
    let dz_rad = ModernTokens::radius_px(pal.tok.r_card, w, dz_h, scale);
    fill_rounded_rect(surf, x, y, w, dz_h, dz_rad, pal.tok.card);
    stroke_rounded_rect(
        surf,
        x,
        y,
        w,
        dz_h,
        dz_rad,
        px(1.0, scale).max(1),
        if del_v.ok { pal.red_line } else { pal.tok.border },
    );

    let dz_title_w = widgets::draw_text_vcenter(
        surf,
        text,
        inner_x,
        y + pad,
        px(22.0, scale),
        inner_x + desc_w,
        del_lbl,
        13.0,
        scale,
        FontRole::UiBold,
        if del_v.ok { pal.pill_danger_fg } else { pal.text_dim },
    );
    let (dz_lbl, dz_bg, dz_fg, dz_dot) = if del_v.ok {
        (
            i18n::tr("Danger Zone"),
            pal.pill_danger_bg,
            pal.pill_danger_fg,
            Some(pal.tok.danger),
        )
    } else {
        (i18n::tr("Protected"), pal.pill_std_bg, pal.pill_std_fg, None)
    };
    let dz_badge_x = inner_x + dz_title_w + px(10.0, scale);
    let dz_badge_w = user_pill_width(text, dz_lbl, dz_dot.is_some(), scale);
    if dz_badge_x + dz_badge_w <= inner_x + desc_w {
        widgets::draw_pill_badge(
            surf,
            text,
            dz_badge_x,
            y + pad,
            dz_lbl,
            dz_bg,
            dz_fg,
            dz_dot,
            scale,
            pal,
        );
    }
    widgets::draw_wrapped_text(
        surf,
        text,
        inner_x,
        y + pad + px(26.0, scale),
        desc_w,
        &del_desc,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    let del_en = can && del_v.ok;
    let dr = Rect::new(
        inner_x + inner_w - del_btn_w,
        y + (dz_h - px(30.0, scale)) / 2,
        del_btn_w,
        px(30.0, scale),
    );
    let dhov = del_en && app.hover_idx == Some(app.hits.len());
    widgets::draw_danger_button(
        surf,
        text,
        icons,
        dr,
        del_lbl,
        true,
        del_en,
        dhov,
        scale,
        pal,
    );
    app.hits.push(HitRegion {
        rect: dr,
        action: HitAction::CplPage(CplPage::Delete, Some(u.name.clone())),
        cursor: if del_en {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: del_en,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_form_buttons(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    y: i32,
    w: i32,
    buttons: &[(&str, bool, bool, HitAction)],
    scale: f32,
    pal: &Palette,
) {
    draw_form_buttons_styled(app, surf, text, icons, x, y, w, buttons, false, scale, pal);
}

#[allow(clippy::too_many_arguments)]
fn draw_form_buttons_styled(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    buttons: &[(&str, bool, bool, HitAction)], // (label, shield, enabled, action)
    primary_danger: bool,
    scale: f32,
    pal: &Palette,
) {
    if let Some(ref err) = app.form_error {
        let eh = widgets::draw_wrapped_text(
            surf,
            text,
            x,
            y,
            w,
            err,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.error_text,
        );
        y += eh + px(8.0, scale);
    }
    y += px(8.0, scale);
    let bh = px(30.0, scale);
    let gap = px(8.0, scale);
    let mut widths = Vec::new();
    for (i, (lbl, sh, _, _)) in buttons.iter().enumerate() {
        let role = if i == 0 {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(lbl, 12.0, scale, role);
        let extra = if *sh { px(20.0, scale) } else { 0 };
        widths.push((tw + extra + px(28.0, scale)).max(px(108.0, scale)));
    }
    let total_w: i32 = widths.iter().sum::<i32>() + gap * (buttons.len().saturating_sub(1) as i32);
    let mut bx = (x + w - total_w).max(x);
    for (i, (lbl, sh, en, act)) in buttons.iter().enumerate() {
        let r = Rect::new(bx, y, widths[i], bh);
        let hov = *en && app.hover_idx == Some(app.hits.len());
        if i == 0 && primary_danger {
            widgets::draw_danger_button(surf, text, icons, r, lbl, *sh, *en, hov, scale, pal);
        } else {
            widgets::draw_button(
                surf, text, icons, r, lbl, *sh, *en, hov, i == 0, scale, pal,
            );
        }
        app.hits.push(HitRegion {
            rect: r,
            action: act.clone(),
            cursor: if *en {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled: *en,
        });
        bx += widths[i] + gap;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_name(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(u) = app.current_cpl_user().cloned() else {
        return;
    };
    let head = if u.me {
        i18n::tr("Change your account name").to_string()
    } else if i18n::active_locale() == "en" {
        format!("Rename {}'s display name", u.display())
    } else {
        format!("{}: {}", i18n::tr("Rename Account"), u.display())
    };
    y = draw_cpl_heading(surf, text, x, y, w, &head, scale, pal);

    let pad = px(18.0, scale);
    let err_h = if app.form_error.is_some() { px(34.0, scale) } else { 0 };
    let card_h = px(270.0, scale) + err_h;
    draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    let ix = x + pad;
    let iw = w - pad * 2;
    let mut cy = y + pad;

    cy += draw_user_tile(app, surf, text, icons, &u, ix, cy, iw, 48.0, false, 0, scale, pal)
        + px(14.0, scale);
    cy += widgets::draw_wrapped_text(
        surf,
        text,
        ix,
        cy,
        iw,
        i18n::tr("New display name"),
        12.0,
        scale,
        FontRole::UiBold,
        pal.cp_text,
    ) + px(6.0, scale);
    let fr = Rect::new(ix, cy, px(300.0, scale).min(iw), px(30.0, scale));
    let focused = app.focused_field.as_deref() == Some("name");
    widgets::draw_text_field(surf, text, fr, &app.f_name, focused, true, scale, pal);
    app.hits.push(HitRegion {
        rect: fr,
        action: HitAction::FocusField("name".into()),
        cursor: CursorKind::Text,
        enabled: true,
    });
    cy += fr.h + px(8.0, scale);
    cy += widgets::draw_wrapped_text(
        surf,
        text,
        ix,
        cy,
        iw,
        i18n::tr("This name will appear on the sign-in screen and in the Start menu."),
        11.5,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
    ) + px(8.0, scale);
    let can = app.gate_reason.is_none();
    draw_form_buttons(
        app,
        surf,
        text,
        icons,
        ix,
        cy,
        iw,
        &[
            (i18n::tr("Change Name"), !u.me, can, HitAction::CplSubmit),
            (i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel),
        ],
        scale,
        pal,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_password(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(u) = app.current_cpl_user().cloned() else {
        return;
    };
    let is_en = i18n::active_locale() == "en";
    let head = if u.me {
        i18n::tr("Change your password").to_string()
    } else if u.password_mode != A::MODE_REGULAR {
        if is_en {
            format!("Create a password for {}'s account", u.display())
        } else {
            format!("{}: {}", i18n::tr("Create password"), u.display())
        }
    } else if is_en {
        format!("Change {}'s password", u.display())
    } else {
        format!("{}: {}", i18n::tr("Change password"), u.display())
    };
    y = draw_cpl_heading(surf, text, x, y, w, &head, scale, pal);

    let pad = px(18.0, scale);
    let err_h = if app.form_error.is_some() { px(34.0, scale) } else { 0 };
    let ix = x + pad;
    let iw = w - pad * 2;
    let info_note = if u.me {
        Some(if is_en {
            format!(
                "You will be asked for your current password (the administrator prompt) when you press \
                 Change password.\n\n{}",
                rules::KEYRING_TEXT
            )
        } else {
            format!(
                "{}\n\n{}",
                i18n::tr("Change your password"),
                i18n::tr(rules::KEYRING_TEXT)
            )
        })
    } else if u.password_mode == A::MODE_REGULAR {
        Some(if is_en {
            format!(
                "You are resetting {}'s password. {}'s saved passwords (their \
                 keyring) stay locked with the old password; {} can unlock them once by typing the old \
                 one.",
                u.display(),
                u.display(),
                u.display()
            )
        } else {
            format!(
                "{}: {}\n\n{}",
                i18n::tr("Change Password"),
                u.display(),
                i18n::tr(rules::KEYRING_TEXT)
            )
        })
    } else {
        None
    };
    let info_h = if let Some(ref note) = info_note {
        let lines = widgets::wrap_lines(text, note, (iw - px(38.0, scale)).max(px(120.0, scale)), 12.0, scale, FontRole::UiRegular);
        ((lines.len() as i32) * px(17.5, scale)).max(px(16.0, scale)) + px(30.0, scale)
    } else {
        0
    };
    let auto_user = AL::effective().user;
    let tile_h = user_tile_height(text, &u, &auto_user, iw, 48.0, scale, pal);
    let card_h = (pad + tile_h + px(12.0, scale) + info_h + px(210.0, scale) + err_h + pad)
        .max(px(440.0, scale) + err_h);
    draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    let mut cy = y + pad;

    cy += draw_user_tile(app, surf, text, icons, &u, ix, cy, iw, 48.0, false, 0, scale, pal)
        + px(12.0, scale);
    if let Some(ref note) = info_note {
        cy = draw_info_box(surf, text, ix, cy, iw, note, "info", scale, pal);
    }

    let rows = [
        (i18n::tr("New password"), "new_pw", app.f_new_pw.clone()),
        (i18n::tr("Confirm new password"), "confirm_pw", app.f_confirm_pw.clone()),
        (i18n::tr("Password hint"), "hint", app.f_hint.clone()),
    ];
    let mut lbl_w = px(155.0, scale);
    for (lbl, _, _) in &rows {
        lbl_w = lbl_w.max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + px(14.0, scale));
    }
    lbl_w = lbl_w.min(iw / 2);
    let fh = px(30.0, scale);
    let fw = px(280.0, scale).min((iw - lbl_w - px(10.0, scale)).max(px(140.0, scale)));
    for (lbl, key, fld) in rows {
        widgets::draw_text_vcenter(
            surf,
            text,
            ix,
            cy,
            fh,
            ix + lbl_w,
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
        );
        let fr = Rect::new(ix + lbl_w + px(8.0, scale), cy, fw, fh);
        let foc = app.focused_field.as_deref() == Some(key);
        widgets::draw_text_field(surf, text, fr, &fld, foc, true, scale, pal);
        app.hits.push(HitRegion {
            rect: fr,
            action: HitAction::FocusField(key.into()),
            cursor: CursorKind::Text,
            enabled: true,
        });
        cy += fh + px(10.0, scale);
    }
    cy += widgets::draw_wrapped_text(
        surf,
        text,
        ix,
        cy,
        iw,
        i18n::tr("The password hint will be visible to everyone who uses this computer."),
        11.5,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
    ) + px(6.0, scale);

    let btn_lbl = if u.password_mode == A::MODE_REGULAR {
        i18n::tr("Change password")
    } else {
        i18n::tr("Create password")
    };
    let can = app.gate_reason.is_none();
    draw_form_buttons(
        app,
        surf,
        text,
        icons,
        ix,
        cy,
        iw,
        &[
            (btn_lbl, true, can, HitAction::CplSubmit),
            (i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel),
        ],
        scale,
        pal,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_picture(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(u) = app.current_cpl_user().cloned() else {
        return;
    };
    let head = if u.me {
        i18n::tr("Choose your account picture").to_string()
    } else if i18n::active_locale() == "en" {
        format!("Choose a picture for {}'s account", u.display())
    } else {
        format!("{}: {}", i18n::tr("Change Picture"), u.display())
    };
    y = draw_cpl_heading(surf, text, x, y, w, &head, scale, pal);

    let pad = px(18.0, scale);
    let gallery = pictures::gallery();
    let gallery_rows = if gallery.is_empty() {
        0
    } else {
        gallery.len().div_ceil(4) as i32
    };
    let btn_sz = px(60.0, scale);
    let gap = px(10.0, scale);
    let est_h = pad * 2
        + px(40.0, scale)
        + btn_sz
        + px(28.0, scale)
        + gallery_rows * (btn_sz + gap)
        + px(112.0, scale);
    let card_h = est_h.max(px(300.0, scale));
    draw_card(surf, x, y, w, card_h, scale, &pal.tok);

    let ix = x + pad;
    let iw = w - pad * 2;
    let mut cy = y + pad;
    let sub = if u.me {
        i18n::tr("Your picture appears on the sign-in screen, lock screen, and Start menu.").to_string()
    } else if i18n::active_locale() == "en" {
        format!("{}'s picture appears on the sign-in screen.", u.display())
    } else {
        format!(
            "{}: {}",
            u.display(),
            i18n::tr("Your picture appears on the sign-in screen, lock screen, and Start menu.")
        )
    };
    cy += widgets::draw_wrapped_text(
        surf,
        text,
        ix,
        cy,
        iw,
        &sub,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
    ) + px(14.0, scale);

    let prev_sz = px(96.0, scale);
    let preview_path = app
        .picture_choice
        .as_deref()
        .unwrap_or(u.icon.as_str());
    pictures::draw_circular_avatar(
        surf,
        text,
        icons,
        preview_path,
        u.display(),
        ix,
        cy,
        prev_sz,
        scale,
        false,
        Some(pal.accent),
        None,
        false,
        pal,
    );

    let gx0 = ix + prev_sz + px(20.0, scale);
    let mut gy = cy;
    let pic_sz = px(48.0, scale);

    // Default + recent row
    let mut choices: Vec<String> = vec![String::new()];
    for p in pictures::recent_pictures() {
        choices.push(p.to_string_lossy().into_owned());
    }
    let mut cx = gx0;
    for path in &choices {
        let r = Rect::new(cx, gy, btn_sz, btn_sz);
        let sel = app.picture_choice.as_deref() == Some(path.as_str());
        let hov = app.hover_idx == Some(app.hits.len());
        let rad = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
        fill_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if sel { pal.accent_soft } else if hov { pal.tok.hover } else { pal.tok.card2 },
        );
        stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if sel { px(2.0, scale).max(2) } else { px(1.0, scale).max(1) },
            if sel {
                pal.accent
            } else if hov {
                pal.tok.border_strong
            } else {
                pal.tok.border
            },
        );
        pictures::draw_account_picture(
            surf,
            icons,
            path,
            r.x + (btn_sz - pic_sz) / 2,
            r.y + (btn_sz - pic_sz) / 2,
            pic_sz,
            false,
        );
        app.hits.push(HitRegion {
            rect: r,
            action: HitAction::CplPickPicture(path.clone()),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        cx += btn_sz + gap;
    }
    gy += btn_sz + px(14.0, scale);

    if !gallery.is_empty() {
        gy += widgets::draw_wrapped_text(
            surf,
            text,
            gx0,
            gy,
            iw - (gx0 - ix),
            i18n::tr("Choose an avatar"),
            12.0,
            scale,
            FontRole::UiBold,
            pal.cp_dim,
        ) + px(8.0, scale);
        for (i, (p, _lbl)) in gallery.iter().enumerate() {
            let col = (i % 4) as i32;
            let row = (i / 4) as i32;
            let ps = p.to_string_lossy().into_owned();
            let r = Rect::new(
                gx0 + col * (btn_sz + gap),
                gy + row * (btn_sz + gap),
                btn_sz,
                btn_sz,
            );
            let sel = app.picture_choice.as_deref() == Some(ps.as_str());
            let hov = app.hover_idx == Some(app.hits.len());
            let rad = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
            fill_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                rad,
                if sel { pal.accent_soft } else if hov { pal.tok.hover } else { pal.tok.card2 },
            );
            stroke_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                rad,
                if sel { px(2.0, scale).max(2) } else { px(1.0, scale).max(1) },
                if sel {
                    pal.accent
                } else if hov {
                    pal.tok.border_strong
                } else {
                    pal.tok.border
                },
            );
            pictures::draw_account_picture(
                surf,
                icons,
                &ps,
                r.x + (btn_sz - pic_sz) / 2,
                r.y + (btn_sz - pic_sz) / 2,
                pic_sz,
                false,
            );
            app.hits.push(HitRegion {
                rect: r,
                action: HitAction::CplPickPicture(ps),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
        gy += gallery_rows * (btn_sz + gap) + px(8.0, scale);
    }

    // "Browse for more pictures..." button
    let browse_lbl = i18n::tr("Browse for more pictures...");
    let browse_w = (text.measure_width(browse_lbl, 12.0, scale, FontRole::UiRegular)
        + px(28.0, scale))
    .max(px(190.0, scale));
    let browse_h = px(30.0, scale);
    let browse_r = Rect::new(gx0, gy, browse_w, browse_h);
    let browse_hov = app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf,
        text,
        icons,
        browse_r,
        browse_lbl,
        false,
        true,
        browse_hov,
        false,
        scale,
        pal,
    );
    app.hits.push(HitRegion {
        rect: browse_r,
        action: HitAction::CplBrowsePicture,
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    gy += browse_h + px(12.0, scale);

    let end_y = gy.max(cy + prev_sz + px(16.0, scale));
    let can = app.gate_reason.is_none() && app.picture_choice.is_some();
    draw_form_buttons(
        app,
        surf,
        text,
        icons,
        ix,
        end_y,
        iw,
        &[
            (i18n::tr("Change Picture"), !u.me, can, HitAction::CplSubmit),
            (i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel),
        ],
        scale,
        pal,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_type(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(u) = app.current_cpl_user().cloned() else {
        return;
    };
    let head = if i18n::active_locale() == "en" {
        format!(
            "Choose a new account type for {}",
            if u.me { "your account" } else { u.display() }
        )
    } else {
        format!(
            "{}: {}",
            i18n::tr("Change Account Type"),
            if u.me {
                i18n::tr("Your Account")
            } else {
                u.display()
            }
        )
    };
    y = draw_cpl_heading(surf, text, x, y, w, &head, scale, pal);

    let pad = px(18.0, scale);
    let block_std = if u.admin() {
        let v = rules::set_type(&app.state, &u, A::STANDARD);
        if !v.ok { v.reason } else { None }
    } else {
        None
    };
    let ix = x + pad;
    let iw = w - pad * 2;
    let auto_user = AL::effective().user;
    let tile_h = user_tile_height(text, &u, &auto_user, iw, 48.0, scale, pal);
    let std_desc = i18n::tr(STANDARD_TEXT);
    let adm_desc = i18n::tr(ADMIN_TEXT);
    let opt_heights: Vec<i32> = [std_desc, adm_desc]
        .iter()
        .map(|d| {
            let lines = widgets::wrap_lines(text, d, iw - px(46.0, scale), 11.5, scale, FontRole::UiRegular);
            px(44.0, scale) + (lines.len() as i32) * px(16.0, scale)
        })
        .collect();
    let block_h = if let Some(ref why) = block_std {
        let lines = widgets::wrap_lines(text, why, (iw - px(38.0, scale)).max(px(120.0, scale)), 12.0, scale, FontRole::UiRegular);
        ((lines.len() as i32) * px(17.5, scale)).max(px(16.0, scale)) + px(30.0, scale)
    } else {
        0
    };
    let card_h = (pad
        + tile_h
        + px(14.0, scale)
        + opt_heights.iter().sum::<i32>()
        + px(20.0, scale)
        + block_h
        + px(54.0, scale)
        + pad)
        .max(px(390.0, scale) + if block_std.is_some() { px(56.0, scale) } else { 0 });
    draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    let mut cy = y + pad;

    cy += draw_user_tile(app, surf, text, icons, &u, ix, cy, iw, 48.0, false, 0, scale, pal)
        + px(14.0, scale);

    let t = px(1.0, scale).max(1);
    for (val, title, desc, en) in [
        (A::STANDARD, i18n::tr("Standard"), std_desc, block_std.is_none()),
        (A::ADMINISTRATOR, i18n::tr("Administrator"), adm_desc, true),
    ] {
        let sel = app.radio_type == val;
        let dlines = widgets::wrap_lines(
            text,
            desc,
            iw - px(46.0, scale),
            11.5,
            scale,
            FontRole::UiRegular,
        );
        let rh = px(44.0, scale) + (dlines.len() as i32) * px(16.0, scale);
        let opt_r = Rect::new(ix, cy, iw, rh);
        let hov = en && app.hover_idx == Some(app.hits.len());
        let rad = ModernTokens::radius_px(pal.tok.r_input, opt_r.w, opt_r.h, scale);
        fill_rounded_rect(
            surf,
            opt_r.x,
            opt_r.y,
            opt_r.w,
            opt_r.h,
            rad,
            if sel { pal.accent_soft } else if hov { pal.tok.hover } else { pal.tok.card2 },
        );
        stroke_rounded_rect(
            surf,
            opt_r.x,
            opt_r.y,
            opt_r.w,
            opt_r.h,
            rad,
            if sel { px(2.0, scale).max(2) } else { t },
            if sel { pal.accent } else if hov { pal.tok.border_strong } else { pal.tok.border },
        );
        let _ = widgets::draw_radio(
            surf,
            text,
            opt_r.x + px(12.0, scale),
            opt_r.y + px(10.0, scale),
            opt_r.w - px(24.0, scale),
            title,
            sel,
            en,
            scale,
            pal,
        );
        widgets::draw_wrapped_text(
            surf,
            text,
            opt_r.x + px(36.0, scale),
            opt_r.y + px(34.0, scale),
            opt_r.w - px(46.0, scale),
            desc,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
        );
        app.hits.push(HitRegion {
            rect: opt_r,
            action: HitAction::CplSelectRadio(val),
            cursor: if en {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled: en,
        });
        cy += rh + px(10.0, scale);
    }

    if let Some(ref why) = block_std {
        cy = draw_info_box(surf, text, ix, cy, iw, why, "block", scale, pal);
    }
    let can = app.gate_reason.is_none();
    draw_form_buttons(
        app,
        surf,
        text,
        icons,
        ix,
        cy,
        iw,
        &[
            (i18n::tr("Change Account Type"), true, can, HitAction::CplSubmit),
            (i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel),
        ],
        scale,
        pal,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_create(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    y = draw_cpl_heading(
        surf,
        text,
        x,
        y,
        w,
        i18n::tr("Create a new account"),
        scale,
        pal,
    );
    let pad = px(18.0, scale);
    let err_h = if app.form_error.is_some() { px(34.0, scale) } else { 0 };
    let ix = x + pad;
    let iw = w - pad * 2;
    let rows = [
        (i18n::tr("Account name"), "display", app.f_display.clone()),
        (i18n::tr("Sign-in name"), "login", app.f_login.clone()),
        (i18n::tr("Password"), "new_pw", app.f_new_pw.clone()),
        (i18n::tr("Confirm password"), "confirm_pw", app.f_confirm_pw.clone()),
        (i18n::tr("Password hint"), "hint", app.f_hint.clone()),
    ];
    let mut lbl_w = px(140.0, scale);
    for (lbl, _, _) in &rows {
        lbl_w = lbl_w.max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + px(14.0, scale));
    }
    lbl_w = lbl_w.min(iw / 2);
    let fh = px(28.0, scale);
    let fw = px(280.0, scale).min((iw - lbl_w - px(10.0, scale)).max(px(140.0, scale)));

    let std_desc = i18n::tr(STANDARD_TEXT);
    let adm_desc = i18n::tr(ADMIN_TEXT);
    let note_txt = i18n::tr(NEW_ACCOUNT_NOTE);
    let mut radio_total_h = 0i32;
    for d in [std_desc, adm_desc] {
        let dl = widgets::wrap_lines(text, d, iw - px(46.0, scale), 11.5, scale, FontRole::UiRegular);
        radio_total_h += px(38.0, scale) + (dl.len() as i32) * px(15.5, scale) + px(8.0, scale);
    }
    let note_lines = widgets::wrap_lines(text, note_txt, (iw - px(38.0, scale)).max(px(120.0, scale)), 12.0, scale, FontRole::UiRegular);
    let note_box_h = ((note_lines.len() as i32) * px(17.5, scale)).max(px(16.0, scale)) + px(30.0, scale);
    let card_h = (pad
        + (rows.len() as i32) * (fh + px(8.0, scale))
        + px(6.0, scale)
        + radio_total_h
        + note_box_h
        + px(52.0, scale)
        + err_h
        + pad)
        .max(px(525.0, scale) + err_h);
    draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    let mut cy = y + pad;

    for (lbl, key, fld) in rows {
        widgets::draw_text_vcenter(
            surf,
            text,
            ix,
            cy,
            fh,
            ix + lbl_w,
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
        );
        let fr = Rect::new(ix + lbl_w + px(8.0, scale), cy, fw, fh);
        let foc = app.focused_field.as_deref() == Some(key);
        widgets::draw_text_field(surf, text, fr, &fld, foc, true, scale, pal);
        app.hits.push(HitRegion {
            rect: fr,
            action: HitAction::FocusField(key.into()),
            cursor: CursorKind::Text,
            enabled: true,
        });
        cy += fh + px(8.0, scale);
    }

    cy += px(6.0, scale);
    let t = px(1.0, scale).max(1);
    for (val, title, desc) in [
        (A::STANDARD, i18n::tr("Standard user"), std_desc),
        (A::ADMINISTRATOR, i18n::tr("Administrator"), adm_desc),
    ] {
        let sel = app.radio_type == val;
        let dlines = widgets::wrap_lines(
            text,
            desc,
            iw - px(46.0, scale),
            11.5,
            scale,
            FontRole::UiRegular,
        );
        let rh = px(38.0, scale) + (dlines.len() as i32) * px(15.5, scale);
        let opt_r = Rect::new(ix, cy, iw, rh);
        let hov = app.hover_idx == Some(app.hits.len());
        let rad = ModernTokens::radius_px(pal.tok.r_input, opt_r.w, opt_r.h, scale);
        fill_rounded_rect(
            surf,
            opt_r.x,
            opt_r.y,
            opt_r.w,
            opt_r.h,
            rad,
            if sel { pal.accent_soft } else if hov { pal.tok.hover } else { pal.tok.card2 },
        );
        stroke_rounded_rect(
            surf,
            opt_r.x,
            opt_r.y,
            opt_r.w,
            opt_r.h,
            rad,
            if sel { px(2.0, scale).max(2) } else { t },
            if sel { pal.accent } else if hov { pal.tok.border_strong } else { pal.tok.border },
        );
        let _ = widgets::draw_radio(
            surf,
            text,
            opt_r.x + px(12.0, scale),
            opt_r.y + px(8.0, scale),
            opt_r.w - px(24.0, scale),
            title,
            sel,
            true,
            scale,
            pal,
        );
        widgets::draw_wrapped_text(
            surf,
            text,
            opt_r.x + px(36.0, scale),
            opt_r.y + px(30.0, scale),
            opt_r.w - px(46.0, scale),
            desc,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
        );
        app.hits.push(HitRegion {
            rect: opt_r,
            action: HitAction::CplSelectRadio(val),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        cy += rh + px(8.0, scale);
    }

    cy = draw_info_box(surf, text, ix, cy, iw, note_txt, "info", scale, pal);
    let can = app.gate_reason.is_none();
    draw_form_buttons(
        app,
        surf,
        text,
        icons,
        ix,
        cy,
        iw,
        &[
            (i18n::tr("Create Account"), true, can, HitAction::CplSubmit),
            (i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel),
        ],
        scale,
        pal,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_delete(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(u) = app.current_cpl_user().cloned() else {
        return;
    };
    let del_head = if i18n::active_locale() == "en" {
        format!("Do you want to keep {}'s files?", u.display())
    } else {
        format!("{}: {} ({})", i18n::tr("Keep Files"), u.display(), u.home)
    };
    y = draw_cpl_heading(surf, text, x, y, w, &del_head, scale, pal);
    let pad = px(18.0, scale);
    let err_h = if app.form_error.is_some() { px(34.0, scale) } else { 0 };
    let card_h = px(355.0, scale) + err_h;
    draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    let ix = x + pad;
    let iw = w - pad * 2;
    let mut cy = y + pad;

    cy += draw_user_tile(app, surf, text, icons, &u, ix, cy, iw, 48.0, false, 0, scale, pal)
        + px(14.0, scale);
    let base = rules::delete(&app.state, &u, false);
    if !base.ok {
        cy = draw_info_box(
            surf,
            text,
            ix,
            cy,
            iw,
            base.reason.as_deref().unwrap_or(""),
            "block",
            scale,
            pal,
        );
        draw_form_buttons(
            app,
            surf,
            text,
            icons,
            ix,
            cy,
            iw,
            &[(i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel)],
            scale,
            pal,
        );
        return;
    }
    let body = if i18n::active_locale() == "en" {
        format!(
            "Before you delete {}'s account, the whole home folder {} (desktop, documents, pictures, \
             downloads and settings) can be copied to a new folder called \"{}'s files\" on your \
             desktop.",
            u.display(),
            u.home,
            u.display()
        )
    } else {
        format!(
            "{}: {} ({})\n• {}\n• {}",
            i18n::tr("Delete Account"),
            u.display(),
            u.home,
            i18n::tr("Keep Files"),
            i18n::tr("Delete Files")
        )
    };
    cy += widgets::draw_wrapped_text(
        surf,
        text,
        ix,
        cy,
        iw,
        &body,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.cp_text,
    ) + px(12.0, scale);
    let keep = rules::keep_files(&app.state, &u, app.state.helper);
    if !keep.ok {
        let note = if i18n::active_locale() == "en" {
            format!(
                "Keep Files {}. Until then, Leave Files is the safe choice: it deletes the account \
                 but leaves its home folder at {}, where only an administrator can open it.",
                rules::HELPER_NEEDED,
                u.home
            )
        } else {
            format!(
                "{}: {} ({}: {})",
                i18n::tr("Keep Files"),
                i18n::tr(rules::HELPER_NEEDED),
                i18n::tr("Leave Files"),
                u.home
            )
        };
        cy = draw_info_box(surf, text, ix, cy, iw, &note, "block", scale, pal);
    }
    let can = app.gate_reason.is_none();
    let mut btns = vec![
        (i18n::tr("Delete Files"), true, can, HitAction::CplDeleteMode("delete".into())),
        (i18n::tr("Keep Files"), true, can && keep.ok, HitAction::CplDeleteMode("keep".into())),
    ];
    if !keep.ok {
        btns.push((i18n::tr("Leave Files"), true, can, HitAction::CplDeleteMode("leave".into())));
    }
    btns.push((i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel));
    draw_form_buttons_styled(app, surf, text, icons, ix, cy, iw, &btns, true, scale, pal);
}

#[allow(clippy::too_many_arguments)]
fn render_cpl_confirm(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    x: i32,
    mut y: i32,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let Some(u) = app.current_cpl_user().cloned() else {
        return;
    };
    let conf_head = if i18n::active_locale() == "en" {
        format!("Are you sure you want to delete {}'s account?", u.display())
    } else {
        format!("{}: {}", i18n::tr("Delete Account"), u.display())
    };
    y = draw_cpl_heading(surf, text, x, y, w, &conf_head, scale, pal);
    let pad = px(18.0, scale);
    let err_h = if app.form_error.is_some() { px(34.0, scale) } else { 0 };
    let card_h = px(385.0, scale) + err_h;
    draw_card(surf, x, y, w, card_h, scale, &pal.tok);
    let ix = x + pad;
    let iw = w - pad * 2;
    let mut cy = y + pad;

    cy += draw_user_tile(app, surf, text, icons, &u, ix, cy, iw, 48.0, false, 0, scale, pal)
        + px(12.0, scale);
    let Some(v) = app.confirm_verdict.clone() else {
        return;
    };
    if !v.ok {
        cy = draw_info_box(
            surf,
            text,
            ix,
            cy,
            iw,
            v.reason.as_deref().unwrap_or(""),
            "block",
            scale,
            pal,
        );
        draw_form_buttons(
            app,
            surf,
            text,
            icons,
            ix,
            cy,
            iw,
            &[(i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel)],
            scale,
            pal,
        );
        return;
    }
    let kind = if app.delete_mode == "keep" { "info" } else { "red" };
    cy = draw_info_box(
        surf,
        text,
        ix,
        cy,
        iw,
        v.warning.as_deref().unwrap_or(""),
        kind,
        scale,
        pal,
    );
    let mut ready = app.gate_reason.is_none();
    if v.level == Level::Typed {
        let want = v.typed.as_deref().unwrap_or("");
        let prompt = if i18n::active_locale() == "en" {
            format!("To delete the account and its files, type {want}:")
        } else {
            format!("{}: {want}", i18n::tr("Confirm"))
        };
        cy += widgets::draw_wrapped_text(
            surf,
            text,
            ix,
            cy,
            iw,
            &prompt,
            12.0,
            scale,
            FontRole::UiBold,
            pal.cp_text,
        ) + px(6.0, scale);
        let fr = Rect::new(ix, cy, px(240.0, scale).min(iw), px(30.0, scale));
        let foc = app.focused_field.as_deref() == Some("typed");
        widgets::draw_text_field(surf, text, fr, &app.f_typed, foc, true, scale, pal);
        app.hits.push(HitRegion {
            rect: fr,
            action: HitAction::FocusField("typed".into()),
            cursor: CursorKind::Text,
            enabled: true,
        });
        cy += fr.h + px(10.0, scale);
        ready = ready && app.f_typed.value.trim() == want;
    }
    draw_form_buttons_styled(
        app,
        surf,
        text,
        icons,
        ix,
        cy,
        iw,
        &[
            (i18n::tr("Delete Account"), true, ready, HitAction::CplSubmit),
            (i18n::t(MsgKey::Cancel), false, true, HitAction::CplCancel),
        ],
        app.delete_mode != "keep",
        scale,
        pal,
    );
}

// ---------------------------------------------------------------------------
// Local Users and Groups (lusrmgr.msc) — C6 Titanium Neon Edition
// ---------------------------------------------------------------------------

fn render_lusrmgr(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    scale: f32,
    pal: &Palette,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let t = px(1.0, scale).max(1);
    let ic16 = px(16.0, scale);
    surf.clear(pal.window);

    // 1. Menubar (File, Action, View, Help)
    let mb_h = px(26.0, scale);
    surf.fill_rect(0, 0, w, mb_h, pal.cp_nav);
    let menus = [
        i18n::tr("File"),
        i18n::tr("Action"),
        i18n::tr("View"),
        i18n::tr("Help"),
    ];
    let mut mx = px(8.0, scale);
    for (i, lbl) in menus.iter().enumerate() {
        let mw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + px(18.0, scale);
        let r = Rect::new(mx, px(2.0, scale), mw, mb_h - px(4.0, scale));
        if app.hover_idx == Some(app.hits.len()) {
            let rad = pal.radius(6, r.w, r.h, scale);
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.hover);
        }
        widgets::draw_text_vcenter(
            surf,
            text,
            r.x + px(9.0, scale),
            r.y,
            r.h,
            r.x + r.w,
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        app.menubar_rects.push((r.x, r.y, r.w, r.h));
        app.hits.push(HitRegion {
            rect: r,
            action: HitAction::MenuBar(i),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        mx += mw + px(2.0, scale);
    }

    // 2. Modern Toolbar
    let tb_y = mb_h;
    let tb_h = px(38.0, scale);
    surf.fill_rect(0, tb_y, w, tb_h, pal.cp_nav);
    surf.fill_rect(0, tb_y + tb_h - t, w, t, pal.line);

    let bsz = px(28.0, scale);
    let mut bx = px(10.0, scale);
    let by = tb_y + (tb_h - bsz) / 2;

    // Quick "Overview" pill to switch back to Account Overview
    let ov_lbl = i18n::tr("Overview");
    let ov_w = text.measure_width(ov_lbl, 11.5, scale, FontRole::UiRegular) + px(26.0, scale);
    let ov_r = Rect::new(bx, by, ov_w, bsz);
    let ov_hov = app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf, text, icons, ov_r, ov_lbl, false, true, ov_hov, false, scale, pal,
    );
    app.hits.push(HitRegion {
        rect: ov_r,
        action: HitAction::TbOverview,
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    bx += ov_w + px(10.0, scale);

    let btn_rad = ModernTokens::radius_px(pal.tok.r_pill, bsz, bsz, scale);
    let tb_items: [(&str, Option<HitAction>, bool); 3] = [
        ("tree", Some(HitAction::TbToggleTree), true),
        ("refresh", Some(HitAction::TbRefresh), true),
        ("properties", Some(HitAction::TbProps), true),
    ];
    for (glyph, act_opt, en) in tb_items {
        let r = Rect::new(bx, by, bsz, bsz);
        if let Some(act) = act_opt {
            let hov = en && app.hover_idx == Some(app.hits.len());
            fill_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                btn_rad,
                if hov { pal.button_hover } else { pal.tok.card },
            );
            stroke_rounded_rect(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                btn_rad,
                t,
                if hov { pal.tb_hover_border } else { pal.tok.border },
            );
            app.hits.push(HitRegion {
                rect: r,
                action: act,
                cursor: CursorKind::Pointer,
                enabled: en,
            });
        }
        pictures::draw_glyph(
            surf,
            glyph,
            r.x + (bsz - ic16) / 2,
            r.y + (bsz - ic16) / 2,
            ic16,
            pal,
            en,
        );
        bx += bsz + px(6.0, scale);
    }

    // Right-aligned primary CTA pill (+ New User / + New Group)
    let gate_ok = app.gate_reason.is_none();
    let (cta_lbl, cta_key, cta_en) = if app.lusr_node == LusrNode::Groups {
        (
            i18n::tr("+ New Group"),
            "newGroup",
            gate_ok && rules::group_create(&app.state, app.state.helper).ok,
        )
    } else {
        (i18n::tr("+ New User"), "newUser", gate_ok)
    };
    let cta_w = text.measure_width(cta_lbl, 12.0, scale, FontRole::UiBold) + px(42.0, scale);
    let cta_r = Rect::new(w - px(12.0, scale) - cta_w, by, cta_w, bsz);
    let cta_hov = cta_en && app.hover_idx == Some(app.hits.len());
    widgets::draw_button(
        surf, text, icons, cta_r, cta_lbl, true, cta_en, cta_hov, true, scale, pal,
    );
    app.hits.push(HitRegion {
        rect: cta_r,
        action: HitAction::LusrAction(cta_key.into()),
        cursor: if cta_en {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: cta_en,
    });

    // 3. Three-pane body
    let body_y = tb_y + tb_h;
    let body_h = (h - body_y).max(1);
    let pad = px(12.0, scale);
    let actions = lusr_actions(app);
    let tree_hdr = i18n::tr("LOCAL MACHINE");
    let mut tree_w = px(208.0, scale);
    if app.tree_visible {
        tree_w = tree_w.max(text.measure_width(tree_hdr, 10.5, scale, FontRole::UiBold) + px(40.0, scale));
        for lbl in [i18n::tr("Users"), i18n::tr("Groups")] {
            tree_w = tree_w.max(text.measure_width(lbl, 12.5, scale, FontRole::UiBold) + px(72.0, scale));
        }
        tree_w = tree_w.min(px(250.0, scale));
    } else {
        tree_w = 0;
    }
    let act_hdr = if app.lusr_node == LusrNode::Groups {
        i18n::tr("Group Actions")
    } else {
        i18n::tr("User Actions")
    };
    let mut act_w = px(206.0, scale).max(text.measure_width(act_hdr, 13.0, scale, FontRole::UiBold) + px(28.0, scale));
    for (k, lbl, sh, _) in &actions {
        if *k != "sep" {
            let extra = if *sh { ic16 + px(8.0, scale) } else { 0 };
            act_w = act_w.max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + extra + px(48.0, scale));
        }
    }
    act_w = act_w.min(px(260.0, scale));
    let mid_x = if app.tree_visible { tree_w + pad } else { pad };
    let mid_w = (w - mid_x - act_w - pad * 2).max(px(220.0, scale));
    let act_x = mid_x + mid_w + pad;

    // Left Console Tree Sidebar
    if app.tree_visible {
        surf.fill_rect(0, body_y, tree_w, body_h, pal.cp_nav);
        surf.fill_rect(tree_w - t, body_y, t, body_h, pal.line);

        let nx = px(10.0, scale);
        let nw = tree_w - px(20.0, scale);
        let mut ty = body_y + px(14.0, scale);
        widgets::draw_text_vcenter(
            surf,
            text,
            nx + px(10.0, scale),
            ty,
            px(18.0, scale),
            nx + nw,
            tree_hdr,
            10.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        ty += px(24.0, scale);

        let u_cnt = app.lusr_users().len();
        let g_cnt = app.lusr_groups().len();
        let nav_h = px(34.0, scale);
        for (node, lbl, cnt) in [
            (LusrNode::Users, i18n::tr("Users"), u_cnt),
            (LusrNode::Groups, i18n::tr("Groups"), g_cnt),
        ] {
            let r = Rect::new(nx, ty, nw, nav_h);
            let sel = app.lusr_node == node;
            let hov = app.hover_idx == Some(app.hits.len());
            widgets::draw_nav_pill(surf, text, r, lbl, Some(cnt), sel, hov, scale, pal);
            app.hits.push(HitRegion {
                rect: r,
                action: HitAction::LusrNode(node),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
            ty += nav_h + px(6.0, scale);
        }
    }

    // Middle Table Card + optional bottom note
    let mut notes = Vec::new();
    if let Some(ref g) = app.gate_reason {
        notes.push(i18n::tr_dyn(g).into_owned());
    }
    if !app.state.helper {
        if i18n::active_locale() == "en" {
            notes.push(format!(
                "Groups are shown read-only: creating, deleting and renaming groups and changing \
                 members {}.",
                rules::HELPER_NEEDED
            ));
        } else {
            notes.push(format!(
                "{}: {}",
                i18n::tr("Groups"),
                i18n::tr(rules::HELPER_NEEDED)
            ));
        }
    }
    let note_text = notes.join("\n");
    let note_h = if note_text.is_empty() {
        0
    } else {
        let lines = widgets::wrap_lines(
            text,
            &note_text,
            mid_w - px(20.0, scale),
            11.5,
            scale,
            FontRole::UiRegular,
        );
        (lines.len() as i32) * px(16.0, scale) + px(14.0, scale)
    };
    let card_y = body_y + pad;
    let table_h = (body_h - pad * 2 - note_h).max(px(100.0, scale));
    draw_card(surf, mid_x, card_y, mid_w, table_h, scale, &pal.tok);

    let hdr_h = px(30.0, scale);
    let hdr_rad = ModernTokens::radius_px(pal.tok.r_input, mid_w - px(8.0, scale), hdr_h, scale);
    fill_rounded_rect(
        surf,
        mid_x + px(4.0, scale),
        card_y + px(4.0, scale),
        mid_w - px(8.0, scale),
        hdr_h,
        hdr_rad,
        pal.tok.card2,
    );

    let row_h = px(32.0, scale);
    let data_y0 = card_y + hdr_h + px(8.0, scale);
    let max_rows = ((table_h - hdr_h - px(14.0, scale)) / row_h).max(1) as usize;
    app.lusr_rows_visible = max_rows;
    let total_rows = if app.lusr_node == LusrNode::Users {
        app.lusr_users().len()
    } else {
        app.lusr_groups().len()
    };
    let lusr_sb_w = px(6.0, scale).max(6);
    let lusr_track_h = (table_h - hdr_h - px(14.0, scale)).max(1);
    app.lusr_sb = VScrollbar::from_counts(
        mid_x + mid_w - lusr_sb_w - px(6.0, scale),
        data_y0,
        lusr_sb_w,
        lusr_track_h,
        max_rows as i32,
        total_rows as i32,
        app.lusr_scroll,
        VScrollbar::min_thumb_px(lusr_sb_w, lusr_track_h),
        px(16.0, scale).max(16),
    );
    let sb_gutter = if app.lusr_sb.is_some() {
        lusr_sb_w + px(8.0, scale)
    } else {
        0
    };
    let avail_w = (mid_w - sb_gutter).max(60);

    let is_en = i18n::active_locale() == "en";
    if app.lusr_node == LusrNode::Users {
        let min_c = px(48.0, scale).min(avail_w / 4).max(16);
        let mut c0 = px(145.0, scale);
        let mut c1 = px(140.0, scale);
        let max_role_w = [
            i18n::tr("System"),
            i18n::tr("Admin"),
            i18n::tr("Standard"),
        ]
        .iter()
        .map(|s| text.measure_width(s, 11.0, scale, FontRole::UiBold) + px(24.0, scale))
        .max()
        .unwrap_or(0);
        let mut c2 = max_role_w.max(px(92.0, scale)).min(px(140.0, scale));
        let fixed_cap = (avail_w - min_c).max(min_c * 3);
        let fixed_sum = c0 + c1 + c2;
        if fixed_sum > fixed_cap && fixed_sum > 0 {
            c0 = ((c0 as i64 * fixed_cap as i64) / fixed_sum as i64) as i32;
            c1 = ((c1 as i64 * fixed_cap as i64) / fixed_sum as i64) as i32;
            c2 = (fixed_cap - c0 - c1).max(1);
        }
        let c3 = (avail_w - c0 - c1 - c2 - px(14.0, scale)).max(0);
        let h_user = if is_en { "USER".to_string() } else { i18n::tr("User").to_uppercase() };
        let h_full = i18n::tr("FULL NAME").to_string();
        let h_role = if is_en { "ROLE".to_string() } else { i18n::tr("Role").to_uppercase() };
        let h_desc = if is_en { "DESCRIPTION".to_string() } else { i18n::tr("Description").to_uppercase() };
        let cols = [
            (mid_x + px(14.0, scale), c0, h_user.as_str()),
            (mid_x + c0 + px(8.0, scale), c1, h_full.as_str()),
            (mid_x + c0 + c1 + px(8.0, scale), c2, h_role.as_str()),
            (
                mid_x + c0 + c1 + c2 + px(8.0, scale),
                c3,
                h_desc.as_str(),
            ),
        ];
        for (cx, cw, lbl) in cols {
            widgets::draw_text_vcenter(
                surf,
                text,
                cx,
                card_y + px(4.0, scale),
                hdr_h,
                (cx + cw - px(6.0, scale)).max(cx),
                lbl,
                10.5,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
        }

        let users: Vec<User> = app.lusr_users().into_iter().cloned().collect();
        let start = lusr_first_row(app.lusr_scroll, users.len(), max_rows);
        let mini_av = px(22.0, scale);
        for (vis_i, u) in users.iter().skip(start).take(max_rows).enumerate() {
            let idx = start + vis_i;
            let ry = data_y0 + (vis_i as i32) * row_h;
            let r = Rect::new(
                mid_x + px(6.0, scale),
                ry + px(1.0, scale),
                (avail_w - px(12.0, scale)).max(20),
                row_h - px(2.0, scale),
            );
            let sel = idx == app.lusr_sel_user;
            let hov = app.hover_idx == Some(app.hits.len());
            let rrad = pal.radius(8, r.w, r.h, scale);
            let row_bg = if sel {
                pal.tree_sel
            } else if hov {
                pal.hover_list
            } else {
                pal.tok.card
            };
            if sel || hov {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rrad, row_bg);
            }
            if sel {
                let bar_w = px(3.0, scale).max(3);
                let bar_rad = if pal.corners.is_sharp() { 0 } else { bar_w / 2 };
                fill_rounded_rect(
                    surf,
                    r.x + px(2.0, scale),
                    r.y + px(5.0, scale),
                    bar_w,
                    r.h - px(10.0, scale),
                    bar_rad,
                    pal.accent,
                );
            }
            let fg = if sel {
                pal.tree_sel_text
            } else if !(A::UID_MIN..=A::UID_MAX).contains(&u.uid) {
                pal.disabled_text
            } else {
                pal.tree_text
            };
            pictures::draw_circular_avatar(
                surf,
                text,
                icons,
                &u.icon,
                u.display(),
                r.x + px(10.0, scale),
                r.y + (r.h - mini_av) / 2,
                mini_av,
                scale,
                u.locked,
                None,
                Some((user_status_dot(u, pal), row_bg)),
                true,
                pal,
            );
            let n_el = text.elide_right(
                &u.name,
                c0 - px(42.0, scale),
                12.0,
                scale,
                FontRole::UiBold,
            );
            widgets::draw_text_vcenter(
                surf,
                text,
                r.x + px(38.0, scale),
                r.y,
                r.h,
                mid_x + c0,
                &n_el,
                12.0,
                scale,
                FontRole::UiBold,
                fg,
            );
            let fn_el = text.elide_right(
                &u.real_name,
                c1 - px(10.0, scale),
                12.0,
                scale,
                FontRole::UiRegular,
            );
            widgets::draw_text_vcenter(
                surf,
                text,
                mid_x + c0 + px(8.0, scale),
                r.y,
                r.h,
                mid_x + c0 + c1 - px(4.0, scale),
                &fn_el,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            let (rlbl, rbg, rfg) = if !(A::UID_MIN..=A::UID_MAX).contains(&u.uid) {
                (i18n::tr("System"), pal.pill_std_bg, pal.disabled_text)
            } else if u.admin() {
                (i18n::tr("Admin"), pal.pill_admin_bg, pal.pill_admin_fg)
            } else {
                (i18n::tr("Standard"), pal.pill_std_bg, pal.pill_std_fg)
            };
            widgets::draw_pill_badge(
                surf,
                text,
                mid_x + c0 + c1 + px(8.0, scale),
                r.y + (r.h - px(22.0, scale)) / 2,
                rlbl,
                rbg,
                rfg,
                None,
                scale,
                pal,
            );
            let desc = app
                .state
                .descriptions
                .users
                .get(&u.name)
                .cloned()
                .unwrap_or_else(|| {
                    if u.system || u.uid < A::UID_MIN {
                        i18n::tr("System account").into()
                    } else {
                        String::new()
                    }
                });
            let d_el = text.elide_right(
                &desc,
                (avail_w - c0 - c1 - c2 - px(20.0, scale)).max(0),
                11.5,
                scale,
                FontRole::UiRegular,
            );
            widgets::draw_text_vcenter(
                surf,
                text,
                mid_x + c0 + c1 + c2 + px(8.0, scale),
                r.y,
                r.h,
                (mid_x + avail_w - px(10.0, scale)).max(mid_x + c0 + c1 + c2 + px(8.0, scale)),
                &d_el,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            app.hits.push(HitRegion {
                rect: r,
                action: HitAction::LusrRow(idx),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    } else {
        let min_c = px(48.0, scale).min(avail_w / 3).max(16);
        let mut c0 = px(150.0, scale);
        let h_grp = if is_en { "GROUP".to_string() } else { i18n::tr("Group").to_uppercase() };
        let h_mem = if is_en { "MEMBERS".to_string() } else { i18n::tr("Members").to_uppercase() };
        let h_desc = if is_en { "DESCRIPTION".to_string() } else { i18n::tr("Description").to_uppercase() };
        let mut c1 = (text.measure_width(&h_mem, 10.5, scale, FontRole::UiBold) + px(22.0, scale)).max(px(92.0, scale));
        let fixed_cap = (avail_w - min_c).max(min_c * 2);
        if c0 + c1 > fixed_cap && (c0 + c1) > 0 {
            let sum = c0 + c1;
            c0 = ((c0 as i64 * fixed_cap as i64) / sum as i64) as i32;
            c1 = (fixed_cap - c0).max(1);
        }
        widgets::draw_text_vcenter(
            surf,
            text,
            mid_x + px(14.0, scale),
            card_y + px(4.0, scale),
            hdr_h,
            mid_x + c0,
            &h_grp,
            10.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        widgets::draw_text_vcenter(
            surf,
            text,
            mid_x + c0 + px(8.0, scale),
            card_y + px(4.0, scale),
            hdr_h,
            mid_x + c0 + c1,
            &h_mem,
            10.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        widgets::draw_text_vcenter(
            surf,
            text,
            mid_x + c0 + c1 + px(8.0, scale),
            card_y + px(4.0, scale),
            hdr_h,
            (mid_x + avail_w - px(10.0, scale)).max(mid_x + c0 + c1 + px(8.0, scale)),
            &h_desc,
            10.5,
            scale,
            FontRole::UiBold,
            pal.text_dim,
        );

        let groups: Vec<A::Group> = app.lusr_groups().into_iter().cloned().collect();
        let start = lusr_first_row(app.lusr_scroll, groups.len(), max_rows);
        for (vis_i, g) in groups.iter().skip(start).take(max_rows).enumerate() {
            let idx = start + vis_i;
            let ry = data_y0 + (vis_i as i32) * row_h;
            let r = Rect::new(
                mid_x + px(6.0, scale),
                ry + px(1.0, scale),
                (avail_w - px(12.0, scale)).max(20),
                row_h - px(2.0, scale),
            );
            let sel = idx == app.lusr_sel_group;
            let hov = app.hover_idx == Some(app.hits.len());
            let rrad = pal.radius(8, r.w, r.h, scale);
            if sel {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rrad, pal.tree_sel);
                let bar_w = px(3.0, scale).max(3);
                let bar_rad = if pal.corners.is_sharp() { 0 } else { bar_w / 2 };
                fill_rounded_rect(
                    surf,
                    r.x + px(2.0, scale),
                    r.y + px(5.0, scale),
                    bar_w,
                    r.h - px(10.0, scale),
                    bar_rad,
                    pal.accent,
                );
            } else if hov {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rrad, pal.hover_list);
            }
            let fg = if sel { pal.tree_sel_text } else { pal.tree_text };
            pictures::draw_glyph(
                surf,
                "group",
                r.x + px(10.0, scale),
                r.y + (r.h - ic16) / 2,
                ic16,
                pal,
                true,
            );
            let n_el = text.elide_right(
                &g.name,
                c0 - px(36.0, scale),
                12.0,
                scale,
                FontRole::UiBold,
            );
            widgets::draw_text_vcenter(
                surf,
                text,
                r.x + px(32.0, scale),
                r.y,
                r.h,
                mid_x + c0,
                &n_el,
                12.0,
                scale,
                FontRole::UiBold,
                fg,
            );
            let powerful = A::POWERFUL_GROUPS.contains(&g.name.as_str());
            let m_lbl = format!("{}", g.members.len());
            widgets::draw_pill_badge(
                surf,
                text,
                mid_x + c0 + px(8.0, scale),
                r.y + (r.h - px(22.0, scale)) / 2,
                &m_lbl,
                if powerful { pal.pill_danger_bg } else { pal.pill_std_bg },
                if powerful { pal.pill_danger_fg } else { pal.pill_std_fg },
                if powerful { Some(pal.tok.danger) } else { None },
                scale,
                pal,
            );
            let desc = app
                .state
                .descriptions
                .groups
                .get(&g.name)
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| i18n::tr_dyn(&g.description).into_owned());
            let d_el = text.elide_right(
                &desc,
                (avail_w - c0 - c1 - px(20.0, scale)).max(0),
                11.5,
                scale,
                FontRole::UiRegular,
            );
            widgets::draw_text_vcenter(
                surf,
                text,
                mid_x + c0 + c1 + px(8.0, scale),
                r.y,
                r.h,
                (mid_x + avail_w - px(10.0, scale)).max(mid_x + c0 + c1 + px(8.0, scale)),
                &d_el,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            app.hits.push(HitRegion {
                rect: r,
                action: HitAction::LusrRow(idx),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }
    }

    if let Some(sb) = app.lusr_sb {
        let is_drag = app.sb_drag.is_some_and(|(is_cpl, _)| !is_cpl);
        let is_hov = app.sb_hover == Some(false);
        let rad = (sb.track_w / 2).max(2);
        fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, rad, pal.tok.card2);
        let col = if is_drag || is_hov { pal.accent } else { pal.tok.border };
        fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, rad, col);
    }

    if note_h > 0 {
        widgets::draw_wrapped_text(
            surf,
            text,
            mid_x + px(6.0, scale),
            card_y + table_h + px(8.0, scale),
            mid_w - px(12.0, scale),
            &note_text,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    // Right Actions Card
    let act_h = (body_h - pad * 2).max(px(120.0, scale));
    draw_card(surf, act_x, card_y, act_w, act_h, scale, &pal.tok);

    let ah = px(30.0, scale);
    widgets::draw_text_vcenter(
        surf,
        text,
        act_x + px(14.0, scale),
        card_y + px(8.0, scale),
        ah,
        act_x + act_w - px(10.0, scale),
        act_hdr,
        13.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    surf.fill_rect(
        act_x + px(12.0, scale),
        card_y + px(40.0, scale),
        act_w - px(24.0, scale),
        t,
        pal.line,
    );

    let mut ay = card_y + px(48.0, scale);
    let arow_h = px(30.0, scale);
    for (key, lbl, shield, enabled) in actions {
        if key == "sep" {
            surf.fill_rect(
                act_x + px(12.0, scale),
                ay + px(4.0, scale),
                act_w - px(24.0, scale),
                t,
                pal.line,
            );
            ay += px(10.0, scale);
            continue;
        }
        let r = Rect::new(
            act_x + px(10.0, scale),
            ay,
            act_w - px(20.0, scale),
            arow_h,
        );
        let hov = enabled && app.hover_idx == Some(app.hits.len());
        let rrad = pal.radius(8, r.w, r.h, scale);
        if hov {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rrad, pal.hover);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rrad, t, pal.tok.border_strong);
        }
        let mut tx = r.x + px(10.0, scale);
        if shield {
            pictures::draw_admin_shield(
                surf,
                icons,
                tx,
                r.y + (arow_h - ic16) / 2,
                ic16,
                !enabled,
            );
            tx += ic16 + px(8.0, scale);
        }
        let fg = if !enabled {
            pal.disabled_text
        } else if key == "delete" {
            pal.pill_danger_fg
        } else {
            pal.text
        };
        widgets::draw_text_vcenter(
            surf,
            text,
            tx,
            r.y,
            arow_h,
            r.x + r.w - px(8.0, scale),
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            fg,
        );
        app.hits.push(HitRegion {
            rect: r,
            action: HitAction::LusrAction(key.into()),
            cursor: if enabled {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled,
        });
        ay += arow_h + px(4.0, scale);
    }
}

fn lusr_actions(app: &AppState) -> Vec<(&'static str, &'static str, bool, bool)> {
    let gate_ok = app.gate_reason.is_none();
    let mut out = Vec::new();
    if app.lusr_node == LusrNode::Users {
        out.push(("newUser", i18n::tr("New User…"), true, gate_ok));
        if let Some(u) = app.lusr_users().get(app.lusr_sel_user).copied() {
            out.push(("sep", "", false, false));
            if (A::UID_MIN..=A::UID_MAX).contains(&u.uid) {
                let d_ok = gate_ok && rules::delete(&app.state, u, false).ok;
                let r_ok = gate_ok && rules::rename(&app.state, u).ok;
                out.push(("setPassword", i18n::tr("Set Password…"), true, gate_ok));
                out.push(("delete", i18n::t(MsgKey::Delete), true, d_ok));
                out.push(("rename", i18n::t(MsgKey::Rename), true, r_ok));
                out.push(("properties", i18n::t(MsgKey::Properties), false, true));
            } else {
                out.push(("properties", i18n::t(MsgKey::Properties), false, true));
            }
        }
    } else {
        let c_ok = gate_ok && rules::group_create(&app.state, app.state.helper).ok;
        out.push(("newGroup", i18n::tr("New Group…"), true, c_ok));
        if let Some(g) = app.lusr_groups().get(app.lusr_sel_group).copied() {
            out.push(("sep", "", false, false));
            let d_ok = gate_ok && rules::group_delete(&app.state, &g.name, app.state.helper).ok;
            let r_ok = gate_ok && rules::group_rename(&app.state, &g.name, app.state.helper).ok;
            out.push(("delete", i18n::t(MsgKey::Delete), true, d_ok));
            out.push(("rename", i18n::t(MsgKey::Rename), true, r_ok));
            out.push(("properties", i18n::t(MsgKey::Properties), false, true));
        }
    }
    out.push(("sep", "", false, false));
    out.push(("refresh", i18n::t(MsgKey::Refresh), false, true));
    out
}

// ---------------------------------------------------------------------------
// Advanced User Accounts (netplwiz) — C6 Titanium Neon Edition
// ---------------------------------------------------------------------------

fn render_netplwiz(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    scale: f32,
    pal: &Palette,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let t = px(1.0, scale).max(1);
    surf.clear(pal.window);

    let pad = px(12.0, scale);
    let strip_h = px(52.0, scale);
    let tab_bar_h = px(32.0, scale);

    // Modern segmented pill tab bar
    let net_tabs = [(0usize, i18n::tr("Users")), (1usize, i18n::tr("Advanced"))];
    let max_tab_w = net_tabs
        .iter()
        .map(|(_, l)| text.measure_width(l, 12.0, scale, FontRole::UiBold) + px(26.0, scale))
        .max()
        .unwrap_or(0);
    let seg_w = (max_tab_w * 2 + px(6.0, scale))
        .max(px(200.0, scale))
        .min(w - pad * 2);
    let seg_r = ModernTokens::radius_px(pal.tok.r_pill, seg_w, tab_bar_h, scale);
    fill_rounded_rect(surf, pad, pad, seg_w, tab_bar_h, seg_r, pal.tok.sidebar);
    stroke_rounded_rect(surf, pad, pad, seg_w, tab_bar_h, seg_r, t, pal.tok.border);
    let half_w = (seg_w - px(6.0, scale)) / 2;
    for (idx, lbl) in net_tabs {
        let tx = pad + px(3.0, scale) + (idx as i32) * half_w;
        let r = Rect::new(tx, pad + px(3.0, scale), half_w, tab_bar_h - px(6.0, scale));
        let sel = app.net_tab == idx;
        let hov = !sel && app.hover_idx == Some(app.hits.len());
        let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
        if sel {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.accent);
        } else if hov {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.tok.hover);
        }
        let role = if sel {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(lbl, 12.0, scale, role);
        widgets::draw_text_vcenter(
            surf,
            text,
            r.x + (r.w - tw) / 2,
            r.y,
            r.h,
            r.x + r.w,
            lbl,
            12.0,
            scale,
            role,
            if sel { pal.accent_ink } else { pal.text_dim },
        );
        app.hits.push(HitRegion {
            rect: r,
            action: HitAction::NetTab(idx),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }

    let ix = pad;
    let iw = w - pad * 2;
    let mut iy = pad + tab_bar_h + px(10.0, scale);
    let avail_bottom = h - strip_h - pad;

    if app.net_tab == 0 {
        let can = app.gate_reason.is_none();
        let auto = AL::effective().user;

        // 1. Sign-in Policy Card (toggle switch!)
        let note_h = if !auto.is_empty() { px(34.0, scale) } else { px(18.0, scale) };
        let pol_h = px(20.0, scale) + px(26.0, scale) + note_h;
        draw_card(surf, ix, iy, iw, pol_h, scale, &pal.tok);
        let cpad = px(12.0, scale);
        let tog_r = widgets::draw_toggle_row(
            surf,
            text,
            ix + cpad,
            iy + px(10.0, scale),
            iw - cpad * 2,
            i18n::tr("Require user name & password"),
            app.net_must_sign_in,
            can,
            scale,
            pal,
        );
        app.hits.push(HitRegion {
            rect: tog_r,
            action: HitAction::NetToggleMust,
            cursor: if can {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled: can,
        });
        let sub_note = if !auto.is_empty() {
            if i18n::active_locale() == "en" {
                format!("Auto sign-in: @{auto}. Keyring stays unlocked; applies next startup.")
            } else {
                format!(
                    "{}: @{auto}. {}",
                    i18n::tr("Auto sign-in"),
                    i18n::tr("Done. Takes effect the next time the PC starts.")
                )
            }
        } else {
            i18n::tr("Sign-in screen prompts for password at startup.").into()
        };
        widgets::draw_wrapped_text(
            surf,
            text,
            ix + cpad,
            iy + px(38.0, scale),
            iw - cpad * 2,
            &sub_note,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        iy += pol_h + px(10.0, scale);

        // 2. Users Card
        let pw_box_h = px(82.0, scale);
        let users_card_h = (avail_bottom - iy - pw_box_h - px(10.0, scale)).max(px(140.0, scale));
        draw_card(surf, ix, iy, iw, users_card_h, scale, &pal.tok);
        let mut uy = iy + px(10.0, scale);
        widgets::draw_text_vcenter(
            surf,
            text,
            ix + cpad,
            uy,
            px(20.0, scale),
            ix + iw - cpad,
            i18n::tr("Users for this computer"),
            12.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        uy += px(24.0, scale);

        let list_h = (users_card_h - px(74.0, scale)).max(px(64.0, scale));
        let row_h = px(28.0, scale);
        let mini_av = px(20.0, scale);
        let users = app.state.users.clone();
        for (i, u) in users.iter().enumerate() {
            let ry = uy + (i as i32) * row_h;
            if ry + row_h > uy + list_h {
                break;
            }
            let r = Rect::new(ix + px(8.0, scale), ry, iw - px(16.0, scale), row_h - px(2.0, scale));
            let sel = i == app.net_sel;
            let hov = app.hover_idx == Some(app.hits.len());
            let rrad = pal.radius(8, r.w, r.h, scale);
            let row_bg = if sel {
                pal.tree_sel
            } else if hov {
                pal.hover_list
            } else {
                pal.tok.card
            };
            if sel || hov {
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rrad, row_bg);
            }
            pictures::draw_circular_avatar(
                surf,
                text,
                icons,
                &u.icon,
                u.display(),
                r.x + px(8.0, scale),
                r.y + (r.h - mini_av) / 2,
                mini_av,
                scale,
                u.locked,
                None,
                Some((user_status_dot(u, pal), row_bg)),
                true,
                pal,
            );
            let rlbl = if u.admin() {
                i18n::tr("Admin")
            } else {
                i18n::tr("Standard")
            };
            let rw = text.measure_width(rlbl, 10.5, scale, FontRole::UiBold) + px(18.0, scale);
            widgets::draw_pill_badge(
                surf,
                text,
                r.x + r.w - rw - px(6.0, scale),
                r.y + (r.h - px(20.0, scale)) / 2,
                rlbl,
                if u.admin() { pal.pill_admin_bg } else { pal.pill_std_bg },
                if u.admin() { pal.pill_admin_fg } else { pal.pill_std_fg },
                None,
                scale,
                pal,
            );
            widgets::draw_text_vcenter(
                surf,
                text,
                r.x + px(34.0, scale),
                r.y,
                r.h,
                r.x + r.w - rw - px(12.0, scale),
                &u.name,
                12.0,
                scale,
                if sel { FontRole::UiBold } else { FontRole::UiRegular },
                pal.tree_text,
            );
            app.hits.push(HitRegion {
                rect: r,
                action: HitAction::NetRow(i),
                cursor: CursorKind::Pointer,
                enabled: true,
            });
        }

        // Add… / Remove / Properties pills
        let sel_u = app.state.users.get(app.net_sel).cloned();
        let can_rm = can
            && sel_u
                .as_ref()
                .map(|u| rules::delete(&app.state, u, false).ok)
                .unwrap_or(false);
        let btn_y = iy + users_card_h - px(36.0, scale);
        let gap = px(8.0, scale);
        let net_btns = [
            (i18n::tr("Add…"), true, can, HitAction::NetAdd),
            (i18n::tr("Remove"), true, can_rm, HitAction::NetRemove),
            (i18n::t(MsgKey::Properties), false, sel_u.is_some(), HitAction::NetProps),
        ];
        let mut widths: Vec<i32> = net_btns
            .iter()
            .map(|(lbl, sh, _, _)| {
                let extra = if *sh { px(20.0, scale) } else { 0 };
                (text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + extra + px(22.0, scale))
                    .max(px(82.0, scale))
            })
            .collect();
        let avail_btns = iw - cpad * 2;
        let tot_w: i32 = widths.iter().sum::<i32>() + gap * 2;
        if tot_w > avail_btns && tot_w > 0 {
            let scale_down = (avail_btns - gap * 2) as f32 / widths.iter().sum::<i32>() as f32;
            for bw in &mut widths {
                *bw = ((*bw as f32) * scale_down).floor() as i32;
            }
        }
        let mut bx = ix + iw - cpad - (widths.iter().sum::<i32>() + gap * 2);
        for ((lbl, sh, en, act), bw) in net_btns.into_iter().zip(widths) {
            let r = Rect::new(bx, btn_y, bw, px(26.0, scale));
            let hov = en && app.hover_idx == Some(app.hits.len());
            widgets::draw_button(surf, text, icons, r, lbl, sh, en, hov, false, scale, pal);
            app.hits.push(HitRegion {
                rect: r,
                action: act,
                cursor: if en { CursorKind::Pointer } else { CursorKind::Arrow },
                enabled: en,
            });
            bx += bw + gap;
        }
        iy += users_card_h + px(10.0, scale);

        // 3. Password Card
        let pw_title = sel_u
            .as_ref()
            .map(|u| {
                if i18n::active_locale() == "en" {
                    format!("Password for {}", u.name)
                } else {
                    format!("{}: @{}", i18n::tr("Password"), u.name)
                }
            })
            .unwrap_or_else(|| i18n::tr("Password").into());
        let gbox = Rect::new(ix, iy, iw, pw_box_h);
        widgets::draw_group_box(surf, text, gbox, &pw_title, scale, pal);
        pictures::draw_glyph(
            surf,
            "keys",
            gbox.x + px(14.0, scale),
            gbox.y + px(36.0, scale),
            px(26.0, scale),
            pal,
            true,
        );
        let (pw_msg, pw_btn_lbl) = match sel_u.as_ref() {
            Some(u) if u.me => (
                i18n::tr("Change your account password.").to_string(),
                i18n::tr("Change Password…"),
            ),
            Some(u) => (
                if i18n::active_locale() == "en" {
                    format!("Reset password for @{}.", u.name)
                } else {
                    format!("{}: @{}", i18n::tr("Reset Password"), u.name)
                },
                i18n::tr("Reset Password…"),
            ),
            None => (
                i18n::tr("Select an account.").to_string(),
                i18n::tr("Reset Password…"),
            ),
        };
        let pbw = (text.measure_width(pw_btn_lbl, 12.0, scale, FontRole::UiRegular) + px(42.0, scale))
            .max(px(152.0, scale))
            .min(gbox.w - px(80.0, scale));
        widgets::draw_wrapped_text(
            surf,
            text,
            gbox.x + px(48.0, scale),
            gbox.y + px(40.0, scale),
            (gbox.w - pbw - px(72.0, scale)).max(px(80.0, scale)),
            &pw_msg,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        let pbr = Rect::new(
            gbox.x + gbox.w - pbw - px(12.0, scale),
            gbox.y + gbox.h - px(38.0, scale),
            pbw,
            px(28.0, scale),
        );
        let pw_en = can && sel_u.is_some();
        let hov = pw_en && app.hover_idx == Some(app.hits.len());
        widgets::draw_button(
            surf, text, icons, pbr, pw_btn_lbl, true, pw_en, hov, false, scale, pal,
        );
        app.hits.push(HitRegion {
            rect: pbr,
            action: HitAction::NetPassword,
            cursor: if pw_en { CursorKind::Pointer } else { CursorKind::Arrow },
            enabled: pw_en,
        });
    } else {
        // Advanced tab — 3 elevated Code C cards
        let boxes = [
            (
                i18n::tr("Passwords"),
                i18n::tr("Manage passwords stored on this computer."),
                Some((i18n::tr("Manage Passwords"), false, None)),
            ),
            (
                i18n::tr("Advanced user management"),
                i18n::tr(
                    "Local Users and Groups can be used to manage users, roles, and group memberships.",
                ),
                Some((i18n::tr("Advanced…"), true, Some(HitAction::NetAdvancedLusrmgr))),
            ),
            (
                i18n::tr("Secure sign-in"),
                i18n::tr("Require users to press Ctrl+Alt+Delete when signing in."),
                None,
            ),
        ];
        for (title, body, btn) in boxes {
            let bh = px(102.0, scale);
            let r = Rect::new(ix, iy, iw, bh);
            widgets::draw_group_box(surf, text, r, title, scale, pal);
            widgets::draw_wrapped_text(
                surf,
                text,
                r.x + px(14.0, scale),
                r.y + px(32.0, scale),
                r.w - px(28.0, scale),
                body,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            if let Some((blbl, en, act_opt)) = btn {
                let bw = (text.measure_width(blbl, 12.0, scale, FontRole::UiRegular) + px(28.0, scale))
                    .max(px(140.0, scale))
                    .min(r.w - px(28.0, scale));
                let br = Rect::new(
                    r.x + r.w - bw - px(14.0, scale),
                    r.y + r.h - px(36.0, scale),
                    bw,
                    px(26.0, scale),
                );
                let hov = en && app.hover_idx == Some(app.hits.len());
                widgets::draw_button(surf, text, icons, br, blbl, false, en, hov, false, scale, pal);
                if let Some(act) = act_opt {
                    app.hits.push(HitRegion {
                        rect: br,
                        action: act,
                        cursor: CursorKind::Pointer,
                        enabled: en,
                    });
                }
            } else {
                let _ = widgets::draw_checkbox(
                    surf,
                    text,
                    r.x + px(14.0, scale),
                    r.y + r.h - px(32.0, scale),
                    r.w - px(28.0, scale),
                    i18n::tr("Require users to press Ctrl+Alt+Delete"),
                    false,
                    false,
                    scale,
                    pal,
                );
            }
            iy += bh + px(10.0, scale);
        }
    }

    // Bottom Strip: OK / Cancel / Apply
    let sy = h - strip_h;
    surf.fill_rect(0, sy, w, strip_h, pal.dialog_strip);
    surf.fill_rect(0, sy, w, t, pal.dialog_strip_line);
    let bh = px(28.0, scale);
    let gap = px(8.0, scale);
    let strip_btns = [
        (i18n::t(MsgKey::Ok), HitAction::NetOk),
        (i18n::t(MsgKey::Cancel), HitAction::NetCancel),
        (i18n::t(MsgKey::Apply), HitAction::NetApply),
    ];
    let widths: Vec<i32> = strip_btns
        .iter()
        .enumerate()
        .map(|(i, (lbl, _))| {
            let role = if i == 0 { FontRole::UiBold } else { FontRole::UiRegular };
            (text.measure_width(lbl, 12.0, scale, role) + px(24.0, scale)).max(px(82.0, scale))
        })
        .collect();
    let mut bx = w - pad - (widths.iter().sum::<i32>() + gap * 2);
    let by = sy + (strip_h - bh) / 2;
    for (i, ((lbl, act), bw)) in strip_btns.into_iter().zip(widths).enumerate() {
        let r = Rect::new(bx, by, bw, bh);
        let hov = app.hover_idx == Some(app.hits.len());
        widgets::draw_button(surf, text, icons, r, lbl, false, true, hov, i == 0, scale, pal);
        app.hits.push(HitRegion {
            rect: r,
            action: act,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        bx += bw + gap;
    }
}

// ---------------------------------------------------------------------------
// Modal overlays — C6 Titanium Neon rounded dialogs
// ---------------------------------------------------------------------------

fn render_modal(
    app: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    scale: f32,
    pal: &Palette,
) {
    let Some(modal) = app.modal.clone() else {
        return;
    };
    app.hits.clear(); // modal captures all pointer clicks!

    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let t = px(1.0, scale).max(1);

    let is_en = i18n::active_locale() == "en";
    let (mw, mh, title) = match &modal {
        Modal::Message { title, .. } => (px(470.0, scale), px(220.0, scale), title.clone()),
        Modal::Warn { title, verdict, .. } => (
            px(520.0, scale),
            if verdict.level == Level::Typed {
                px(340.0, scale)
            } else {
                px(268.0, scale)
            },
            title.clone(),
        ),
        Modal::UserProps { user_name, .. } => (
            px(530.0, scale),
            px(480.0, scale),
            if is_en {
                format!("{user_name} Properties")
            } else {
                format!("{}: {user_name}", i18n::t(MsgKey::Properties))
            },
        ),
        Modal::GroupProps { group_name, .. } => (
            px(490.0, scale),
            px(420.0, scale),
            group_name
                .as_ref()
                .map(|g| {
                    if is_en {
                        format!("{g} Properties")
                    } else {
                        format!("{}: {g}", i18n::t(MsgKey::Properties))
                    }
                })
                .unwrap_or_else(|| i18n::tr("New Group").into()),
        ),
        Modal::PasswordModal { user_name, .. } => {
            let own = app.state.me_name.as_deref() == Some(user_name.as_str());
            (
                px(500.0, scale),
                px(360.0, scale),
                if own {
                    i18n::tr("Change Password").into()
                } else {
                    i18n::tr("Reset Password").into()
                },
            )
        }
        Modal::AddUserModal { .. } => (
            px(520.0, scale),
            px(468.0, scale),
            i18n::tr("Add a user").into(),
        ),
        Modal::DeleteModal { .. } => (
            px(520.0, scale),
            px(380.0, scale),
            i18n::tr("Delete Account").into(),
        ),
        Modal::AutologinModal { .. } => (
            px(480.0, scale),
            px(340.0, scale),
            i18n::tr("Automatic Sign-in").into(),
        ),
        Modal::RenameModal { .. } => (
            px(430.0, scale),
            px(216.0, scale),
            i18n::t(MsgKey::Rename).into(),
        ),
    };

    let mw = mw.min(sw - px(24.0, scale));
    let mh = mh.min(sh - px(24.0, scale));
    let mx = (sw - mw) / 2;
    let my = (sh - mh) / 2;

    // Code C 14 lpx rounded modal container with specular rim
    widgets::draw_modal_frame(surf, mx, my, mw, mh, scale, pal);

    // Header
    let tb_h = px(44.0, scale);
    widgets::draw_text_vcenter(
        surf,
        text,
        mx + px(20.0, scale),
        my + px(2.0, scale),
        tb_h,
        mx + mw - px(20.0, scale),
        &title,
        14.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    surf.fill_rect(mx + px(16.0, scale), my + tb_h, mw - px(32.0, scale), t, pal.line);

    let strip_h = px(54.0, scale);
    let sy = my + mh - strip_h;
    surf.fill_rect(mx + px(16.0, scale), sy, mw - px(32.0, scale), t, pal.line);

    let bx0 = mx + px(20.0, scale);
    let bw = mw - px(40.0, scale);
    let mut by = my + tb_h + px(14.0, scale);
    let can = app.gate_reason.is_none();

    let mut ok_lbl = i18n::t(MsgKey::Ok).to_string();
    let mut ok_shield = false;
    let mut ok_en = true;
    let mut ok_danger = false;
    let mut show_cancel = true;

    match modal {
        Modal::Message { body, is_error, .. } => {
            show_cancel = false;
            pictures::draw_glyph(
                surf,
                if is_error { "warning" } else { "info" },
                bx0,
                by,
                px(30.0, scale),
                pal,
                true,
            );
            widgets::draw_wrapped_text(
                surf,
                text,
                bx0 + px(42.0, scale),
                by,
                bw - px(42.0, scale),
                &body,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }
        Modal::Warn {
            verdict,
            go_text,
            typed,
            problem,
            ..
        } => {
            ok_lbl = go_text;
            ok_shield = true;
            let red = matches!(verdict.level, Level::Red | Level::Typed);
            ok_danger = red;
            by = draw_info_box(
                surf,
                text,
                bx0,
                by,
                bw,
                verdict.warning.as_deref().unwrap_or(""),
                if red { "red" } else { "info" },
                scale,
                pal,
            );
            if verdict.level == Level::Typed {
                let want = verdict.typed.as_deref().unwrap_or("");
                let prompt = if is_en {
                    format!("To go ahead, type {want}:")
                } else {
                    format!("{}: {want}", i18n::tr("Confirm"))
                };
                by += widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by,
                    bw,
                    &prompt,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                ) + px(8.0, scale);
                let fr = Rect::new(bx0, by, px(240.0, scale).min(bw), px(30.0, scale));
                let foc = app.focused_field.as_deref() == Some("modal_typed");
                widgets::draw_text_field(surf, text, fr, &typed, foc, true, scale, pal);
                app.hits.push(HitRegion {
                    rect: fr,
                    action: HitAction::FocusField("modal_typed".into()),
                    cursor: CursorKind::Text,
                    enabled: true,
                });
                let matched = typed.value.trim() == want;
                let matched_lbl = i18n::tr("Matched");
                let matched_w = user_pill_width(text, matched_lbl, true, scale);
                if matched && fr.x + fr.w + px(10.0, scale) + matched_w <= bx0 + bw {
                    widgets::draw_pill_badge(
                        surf,
                        text,
                        fr.x + fr.w + px(10.0, scale),
                        fr.y + (fr.h - px(22.0, scale)) / 2,
                        matched_lbl,
                        pal.pill_signed_bg,
                        pal.pill_signed_fg,
                        Some(pal.tok.success),
                        scale,
                        pal,
                    );
                }
                by += fr.h + px(8.0, scale);
                ok_en = problem.is_none() && matched;
            } else {
                ok_en = problem.is_none();
            }
            if let Some(p) = problem {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by,
                    bw,
                    &p,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
        Modal::UserProps {
            user_name,
            tab,
            full,
            desc,
            must_change,
            cannot_change,
            never_expires,
            disabled,
            expiry,
            members,
            error,
            ..
        } => {
            ok_shield = true;
            ok_en = can;
            // Modern segmented pill tab strip: General | Member Of | Profile
            let tab_bar_h = px(32.0, scale);
            let seg_rad = ModernTokens::radius_px(pal.tok.r_pill, bw, tab_bar_h, scale);
            fill_rounded_rect(surf, bx0, by, bw, tab_bar_h, seg_rad, pal.tok.sidebar);
            stroke_rounded_rect(surf, bx0, by, bw, tab_bar_h, seg_rad, t, pal.tok.border);
            let seg_w = (bw - px(6.0, scale)) / 3;
            for (i, lbl) in [
                (0, i18n::tr("General")),
                (1, i18n::tr("Member Of")),
                (2, i18n::tr("Profile")),
            ] {
                let r = Rect::new(
                    bx0 + px(3.0, scale) + (i as i32) * seg_w,
                    by + px(3.0, scale),
                    seg_w,
                    tab_bar_h - px(6.0, scale),
                );
                let sel = tab == i;
                let hov = !sel && app.hover_idx == Some(app.hits.len());
                let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
                if sel {
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.accent);
                } else if hov {
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.tok.hover);
                }
                let role = if sel {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let tw = text.measure_width(lbl, 11.5, scale, role);
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    r.x + (r.w - tw) / 2,
                    r.y,
                    r.h,
                    r.x + r.w,
                    lbl,
                    11.5,
                    scale,
                    role,
                    if sel { pal.accent_ink } else { pal.text_dim },
                );
                app.hits.push(HitRegion {
                    rect: r,
                    action: HitAction::ModalTab(i),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }

            let mut iy = by + tab_bar_h + px(14.0, scale);
            let u_opt = app.state.user(&user_name).cloned();

            if tab == 0 {
                let av_sz = px(38.0, scale);
                let u_disp = u_opt
                    .as_ref()
                    .map(|u| u.display().to_string())
                    .unwrap_or_else(|| user_name.clone());
                let u_icon = u_opt.as_ref().map(|u| u.icon.as_str()).unwrap_or("");
                pictures::draw_circular_avatar(
                    surf,
                    text,
                    icons,
                    u_icon,
                    &u_disp,
                    bx0,
                    iy,
                    av_sz,
                    scale,
                    disabled,
                    Some(pal.accent),
                    None,
                    true,
                    pal,
                );
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    bx0 + av_sz + px(12.0, scale),
                    iy,
                    px(20.0, scale),
                    bx0 + bw,
                    &u_disp,
                    14.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    bx0 + av_sz + px(12.0, scale),
                    iy + px(20.0, scale),
                    px(16.0, scale),
                    bx0 + bw,
                    &format!("@{user_name}"),
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                iy += av_sz + px(12.0, scale);

                let prop_rows = [
                    (i18n::tr("Full name"), "modal_full", &full, true),
                    (i18n::tr("Description"), "modal_desc", &desc, app.state.helper),
                ];
                let mut lw = px(92.0, scale);
                for (lbl, _, _, _) in &prop_rows {
                    lw = lw.max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + px(14.0, scale));
                }
                lw = lw.min(bw / 2);
                let fh = px(28.0, scale);
                for (lbl, key, fld, en) in prop_rows {
                    widgets::draw_text_vcenter(
                        surf,
                        text,
                        bx0,
                        iy,
                        fh,
                        bx0 + lw,
                        lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    let fr = Rect::new(bx0 + lw, iy, bw - lw, fh);
                    widgets::draw_text_field(
                        surf,
                        text,
                        fr,
                        fld,
                        app.focused_field.as_deref() == Some(key),
                        en,
                        scale,
                        pal,
                    );
                    app.hits.push(HitRegion {
                        rect: fr,
                        action: HitAction::FocusField(key.into()),
                        cursor: if en { CursorKind::Text } else { CursorKind::Arrow },
                        enabled: en,
                    });
                    iy += fh + px(8.0, scale);
                }

                iy += px(4.0, scale);
                surf.fill_rect(bx0, iy, bw, t, pal.line);
                iy += px(10.0, scale);

                let known = expiry.is_some();
                let u_ref = u_opt.as_ref();
                let mv_ok = u_ref
                    .map(|u| rules::must_change(&app.state, u, app.state.helper).ok)
                    .unwrap_or(false)
                    && known;
                let fv_ok = u_ref
                    .map(|u| rules::force_change(&app.state, u).ok)
                    .unwrap_or(false);
                let dis_ok = u_ref
                    .map(|u| u.locked || rules::set_locked(&app.state, u, true).ok)
                    .unwrap_or(false);

                for (key, lbl, val, en) in [
                    ("must", i18n::tr("Must change password at next logon"), must_change, mv_ok),
                    ("cant", i18n::tr("User cannot change password"), cannot_change, known),
                    (
                        "never",
                        i18n::tr("Password never expires"),
                        never_expires,
                        known && (fv_ok || !never_expires),
                    ),
                    ("disabled", i18n::tr("Account is disabled"), disabled, dis_ok),
                ] {
                    let sw_w = px(38.0, scale);
                    let sw_h = px(20.0, scale);
                    let rh = px(26.0, scale);
                    let sw_x = bx0 + bw - sw_w;
                    let sw_y = iy + (rh - sw_h) / 2;
                    widgets::draw_text_vcenter(
                        surf,
                        text,
                        bx0,
                        iy,
                        rh,
                        sw_x - px(10.0, scale),
                        lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        if en { pal.text } else { pal.disabled_text },
                    );
                    if en {
                        draw_toggle_switch(surf, sw_x, sw_y, sw_w, sw_h, val, &pal.tok);
                    } else {
                        fill_rounded_rect(surf, sw_x, sw_y, sw_w, sw_h, sw_h / 2, pal.tok.border);
                        let p = (sw_h / 8).max(2);
                        let k = (sw_h - p * 2).max(4);
                        let kx = if val { sw_x + sw_w - p - k } else { sw_x + p };
                        fill_rounded_rect(surf, kx, sw_y + p, k, k, k / 2, pal.disabled_text);
                    }
                    app.hits.push(HitRegion {
                        rect: Rect::new(bx0, iy, bw, rh),
                        action: HitAction::ModalCheck(key.into()),
                        cursor: if en { CursorKind::Pointer } else { CursorKind::Arrow },
                        enabled: en,
                    });
                    iy += rh + px(4.0, scale);
                }

                if !known {
                    iy += px(6.0, scale);
                    let r_lbl = i18n::tr("Read password settings");
                    let rb_w = (text.measure_width(r_lbl, 12.0, scale, FontRole::UiRegular)
                        + px(44.0, scale))
                    .max(px(196.0, scale))
                    .min(bw);
                    let rb = Rect::new(bx0, iy, rb_w, px(28.0, scale));
                    let hov = can && app.hover_idx == Some(app.hits.len());
                    widgets::draw_button(
                        surf,
                        text,
                        icons,
                        rb,
                        r_lbl,
                        true,
                        can,
                        hov,
                        false,
                        scale,
                        pal,
                    );
                    app.hits.push(HitRegion {
                        rect: rb,
                        action: HitAction::ModalReadExpiry,
                        cursor: if can { CursorKind::Pointer } else { CursorKind::Arrow },
                        enabled: can,
                    });
                }
            } else if tab == 1 {
                let h_ok = can && app.state.helper;
                iy += widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    iy,
                    bw,
                    if h_ok {
                        i18n::tr(
                            "Click any group chip to toggle membership (changes apply at next sign-in):",
                        )
                    } else {
                        i18n::tr("Group memberships (install the accounts helper to modify):")
                    },
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                ) + px(10.0, scale);

                // Collect unique group names: current memberships first, then available interesting groups
                let mut all_groups: Vec<String> = members.clone();
                for g in app.lusr_groups() {
                    if !all_groups.contains(&g.name) {
                        all_groups.push(g.name.clone());
                    }
                }

                let chip_h = px(24.0, scale);
                let chip_gap = px(7.0, scale);
                let max_y = sy - px(32.0, scale);
                let mut gx = bx0;
                let mut gy = iy;
                for gname in all_groups {
                    let active = members.contains(&gname);
                    let powerful = A::POWERFUL_GROUPS.contains(&gname.as_str());
                    let role = if active {
                        FontRole::UiBold
                    } else {
                        FontRole::UiRegular
                    };
                    let est_w = px(32.0, scale) + text.measure_width(&gname, 11.5, scale, role);
                    if gx > bx0 && gx + est_w > bx0 + bw {
                        gx = bx0;
                        gy += chip_h + chip_gap;
                    }
                    if gy + chip_h > max_y {
                        break;
                    }
                    let hov = h_ok && app.hover_idx == Some(app.hits.len());
                    let cr = widgets::draw_chip(
                        surf, text, gx, gy, &gname, active, powerful, hov, h_ok, scale, pal,
                    );
                    app.hits.push(HitRegion {
                        rect: cr,
                        action: HitAction::ModalToggleGroup(gname),
                        cursor: if h_ok {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        },
                        enabled: h_ok,
                    });
                    gx += cr.w + chip_gap;
                }
            } else if let Some(u) = u_opt {
                let card_h = px(136.0, scale);
                let crad = ModernTokens::radius_px(pal.tok.r_input, bw, card_h, scale);
                fill_rounded_rect(surf, bx0, iy, bw, card_h, crad, pal.tok.card2);
                stroke_rounded_rect(surf, bx0, iy, bw, card_h, crad, t, pal.tok.border);
                let mut py = iy + px(12.0, scale);
                let uid_s = u.uid.to_string();
                let type_s = A::type_display(if u.admin() { A::ADMINISTRATOR } else { A::STANDARD });
                let prof_rows = [
                    (i18n::tr("Home folder"), u.home.as_str()),
                    (i18n::tr("Login shell"), u.shell.as_str()),
                    (i18n::tr("User ID"), uid_s.as_str()),
                    (i18n::tr("Account type"), type_s),
                ];
                let mut lw = px(112.0, scale);
                for (k, _) in &prof_rows {
                    lw = lw.max(text.measure_width(k, 12.0, scale, FontRole::UiRegular) + px(14.0, scale));
                }
                lw = lw.min(bw / 2);
                let rh = px(26.0, scale);
                for (k, v) in prof_rows {
                    widgets::draw_text_vcenter(
                        surf,
                        text,
                        bx0 + px(14.0, scale),
                        py,
                        rh,
                        bx0 + px(14.0, scale) + lw,
                        k,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    widgets::draw_text_vcenter(
                        surf,
                        text,
                        bx0 + px(14.0, scale) + lw,
                        py,
                        rh,
                        bx0 + bw - px(14.0, scale),
                        v,
                        12.0,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    py += rh + px(2.0, scale);
                }
            }

            if let Some(err) = error {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    sy - px(26.0, scale),
                    bw,
                    &err,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
        Modal::GroupProps {
            group_name,
            name_field,
            desc_field,
            members,
            error,
            ..
        } => {
            ok_lbl = if group_name.is_none() {
                i18n::tr("Create Group").into()
            } else {
                i18n::t(MsgKey::Save).into()
            };
            ok_shield = true;
            ok_en = can && app.state.helper;
            let grp_rows = [
                (
                    i18n::tr("Group name"),
                    "modal_gname",
                    &name_field,
                    group_name.is_none() && app.state.helper,
                ),
                (i18n::tr("Description"), "modal_desc", &desc_field, app.state.helper),
            ];
            let mut lw = px(100.0, scale);
            for (lbl, _, _, _) in &grp_rows {
                lw = lw.max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + px(14.0, scale));
            }
            lw = lw.min(bw / 2);
            let fh = px(28.0, scale);
            for (lbl, key, fld, en) in grp_rows {
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    bx0,
                    by,
                    fh,
                    bx0 + lw,
                    lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                let fr = Rect::new(bx0 + lw, by, bw - lw, fh);
                widgets::draw_text_field(
                    surf,
                    text,
                    fr,
                    fld,
                    app.focused_field.as_deref() == Some(key),
                    en,
                    scale,
                    pal,
                );
                app.hits.push(HitRegion {
                    rect: fr,
                    action: HitAction::FocusField(key.into()),
                    cursor: if en { CursorKind::Text } else { CursorKind::Arrow },
                    enabled: en,
                });
                by += fh + px(10.0, scale);
            }

            let h_ok = can && app.state.helper;
            by += widgets::draw_wrapped_text(
                surf,
                text,
                bx0,
                by,
                bw,
                if h_ok {
                    i18n::tr("Members (click a user chip to add or remove):")
                } else {
                    i18n::tr("Members:")
                },
                12.0,
                scale,
                FontRole::UiBold,
                pal.text,
            ) + px(10.0, scale);

            let mut all_users: Vec<String> = members.clone();
            for u in &app.state.users {
                if !all_users.contains(&u.name) {
                    all_users.push(u.name.clone());
                }
            }
            let chip_h = px(24.0, scale);
            let chip_gap = px(7.0, scale);
            let max_y = sy - px(34.0, scale);
            let mut gx = bx0;
            let mut gy = by;
            for uname in all_users {
                let active = members.contains(&uname);
                let role = if active {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let est_w = px(32.0, scale) + text.measure_width(&uname, 11.5, scale, role);
                if gx > bx0 && gx + est_w > bx0 + bw {
                    gx = bx0;
                    gy += chip_h + chip_gap;
                }
                if gy + chip_h > max_y {
                    break;
                }
                let hov = h_ok && app.hover_idx == Some(app.hits.len());
                let cr = widgets::draw_chip(
                    surf, text, gx, gy, &uname, active, false, hov, h_ok, scale, pal,
                );
                app.hits.push(HitRegion {
                    rect: cr,
                    action: HitAction::ModalToggleUser(uname),
                    cursor: if h_ok {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                    enabled: h_ok,
                });
                gx += cr.w + chip_gap;
            }
            if let Some(err) = error {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    sy - px(26.0, scale),
                    bw,
                    &err,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
        Modal::PasswordModal {
            user_name,
            new_pw,
            confirm_pw,
            hint,
            error,
        } => {
            ok_lbl = i18n::tr("Save Password").into();
            ok_shield = true;
            ok_en = can;
            let own = app.state.me_name.as_deref() == Some(user_name.as_str());
            let head = if own {
                i18n::tr("Type a new password for your account.").to_string()
            } else if is_en {
                format!("Type a new password for @{user_name}.")
            } else {
                format!("{}: @{user_name}", i18n::tr("New password"))
            };
            by += widgets::draw_wrapped_text(
                surf,
                text,
                bx0,
                by,
                bw,
                &head,
                12.5,
                scale,
                FontRole::UiBold,
                pal.text,
            ) + px(8.0, scale);
            by = draw_info_box(
                surf,
                text,
                bx0,
                by,
                bw,
                i18n::tr(rules::KEYRING_TEXT),
                "info",
                scale,
                pal,
            );
            let pw_rows = [
                (i18n::tr("New password"), "modal_pw1", &new_pw),
                (i18n::tr("Confirm password"), "modal_pw2", &confirm_pw),
                (i18n::tr("Password hint"), "modal_hint", &hint),
            ];
            let mut lw = px(146.0, scale);
            for (lbl, _, _) in &pw_rows {
                lw = lw.max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + px(14.0, scale));
            }
            lw = lw.min(bw / 2);
            let fh = px(28.0, scale);
            for (lbl, key, fld) in pw_rows {
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    bx0,
                    by,
                    fh,
                    bx0 + lw,
                    lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                let fr = Rect::new(bx0 + lw, by, bw - lw, fh);
                widgets::draw_text_field(
                    surf,
                    text,
                    fr,
                    fld,
                    app.focused_field.as_deref() == Some(key),
                    true,
                    scale,
                    pal,
                );
                app.hits.push(HitRegion {
                    rect: fr,
                    action: HitAction::FocusField(key.into()),
                    cursor: CursorKind::Text,
                    enabled: true,
                });
                by += fh + px(8.0, scale);
            }
            if let Some(err) = error {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by,
                    bw,
                    &err,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
        Modal::AddUserModal {
            display,
            login,
            new_pw,
            confirm_pw,
            hint,
            account_type,
            error,
            ..
        } => {
            ok_lbl = i18n::tr("Create Account").into();
            ok_shield = true;
            ok_en = can;
            let add_rows = [
                (i18n::tr("Account name"), "modal_disp", &display),
                (i18n::tr("Sign-in name"), "modal_login", &login),
                (i18n::tr("Password"), "modal_pw1", &new_pw),
                (i18n::tr("Confirm password"), "modal_pw2", &confirm_pw),
                (i18n::tr("Password hint"), "modal_hint", &hint),
            ];
            let mut lw = px(136.0, scale);
            for (lbl, _, _) in &add_rows {
                lw = lw.max(text.measure_width(lbl, 12.0, scale, FontRole::UiRegular) + px(14.0, scale));
            }
            lw = lw.min(bw / 2);
            let fh = px(28.0, scale);
            for (lbl, key, fld) in add_rows {
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    bx0,
                    by,
                    fh,
                    bx0 + lw,
                    lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                let fr = Rect::new(bx0 + lw, by, bw - lw, fh);
                widgets::draw_text_field(
                    surf,
                    text,
                    fr,
                    fld,
                    app.focused_field.as_deref() == Some(key),
                    true,
                    scale,
                    pal,
                );
                app.hits.push(HitRegion {
                    rect: fr,
                    action: HitAction::FocusField(key.into()),
                    cursor: CursorKind::Text,
                    enabled: true,
                });
                by += fh + px(8.0, scale);
            }
            by += px(6.0, scale);
            let half_w = (bw - px(10.0, scale)) / 2;
            let opt_h = px(42.0, scale);
            for (col, (val, lbl)) in [
                (A::STANDARD, i18n::tr("Standard user")),
                (A::ADMINISTRATOR, i18n::tr("Administrator")),
            ]
            .into_iter()
            .enumerate()
            {
                let rx = bx0 + (col as i32) * (half_w + px(10.0, scale));
                let opt_r = Rect::new(rx, by, half_w, opt_h);
                let sel = account_type == val;
                let hov = app.hover_idx == Some(app.hits.len());
                let rad = ModernTokens::radius_px(pal.tok.r_input, opt_r.w, opt_r.h, scale);
                fill_rounded_rect(
                    surf,
                    opt_r.x,
                    opt_r.y,
                    opt_r.w,
                    opt_r.h,
                    rad,
                    if sel { pal.accent_soft } else if hov { pal.tok.hover } else { pal.tok.card2 },
                );
                stroke_rounded_rect(
                    surf,
                    opt_r.x,
                    opt_r.y,
                    opt_r.w,
                    opt_r.h,
                    rad,
                    if sel { px(2.0, scale).max(2) } else { t },
                    if sel { pal.accent } else { pal.tok.border },
                );
                let _ = widgets::draw_radio(
                    surf,
                    text,
                    opt_r.x + px(12.0, scale),
                    opt_r.y + (opt_h - px(22.0, scale)) / 2,
                    opt_r.w - px(20.0, scale),
                    lbl,
                    sel,
                    true,
                    scale,
                    pal,
                );
                app.hits.push(HitRegion {
                    rect: opt_r,
                    action: HitAction::ModalRadio(val),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
            }
            by += opt_h + px(8.0, scale);
            if let Some(err) = error {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by,
                    bw,
                    &err,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
        Modal::DeleteModal {
            user_name,
            choice,
            error,
        } => {
            ok_lbl = i18n::tr("Delete Account").into();
            ok_shield = true;
            ok_danger = true;
            if let Some(u) = app.state.user(&user_name).cloned() {
                let base = rules::delete(&app.state, &u, false);
                ok_en = can && base.ok;
                let del_q = if is_en {
                    format!("Do you want to keep {}'s files?", u.display())
                } else {
                    format!("{}: {}", i18n::tr("Keep Files"), u.display())
                };
                by += widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by,
                    bw,
                    &del_q,
                    14.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                ) + px(12.0, scale);
                if !base.ok {
                    let _ = draw_info_box(
                        surf,
                        text,
                        bx0,
                        by,
                        bw,
                        base.reason.as_deref().unwrap_or(""),
                        "red",
                        scale,
                        pal,
                    );
                } else {
                    let keep = rules::keep_files(&app.state, &u, app.state.helper);
                    for (idx, head, sub, en) in [
                        (
                            0,
                            i18n::tr("Keep Files"),
                            if is_en {
                                format!("Copy {} to your desktop, then delete account", u.home)
                            } else {
                                format!("{}: {}", i18n::tr("Keep Files"), u.home)
                            },
                            keep.ok,
                        ),
                        (
                            1,
                            i18n::tr("Delete Files"),
                            if is_en {
                                format!("Permanently delete account and everything in {}", u.home)
                            } else {
                                format!("{}: {}", i18n::tr("Delete Files"), u.home)
                            },
                            true,
                        ),
                        (
                            2,
                            i18n::tr("Leave Files"),
                            if is_en {
                                format!("Delete account but leave {} on this PC", u.home)
                            } else {
                                format!("{}: {}", i18n::tr("Leave Files"), u.home)
                            },
                            true,
                        ),
                    ] {
                        let opt_h = px(54.0, scale);
                        let opt_r = Rect::new(bx0, by, bw, opt_h);
                        let sel = choice == idx;
                        let hov = en && app.hover_idx == Some(app.hits.len());
                        let rad = ModernTokens::radius_px(pal.tok.r_input, opt_r.w, opt_r.h, scale);
                        let sel_bg = if idx == 1 { pal.red_bg } else { pal.accent_soft };
                        let sel_bdr = if idx == 1 { pal.tok.danger } else { pal.accent };
                        fill_rounded_rect(
                            surf,
                            opt_r.x,
                            opt_r.y,
                            opt_r.w,
                            opt_r.h,
                            rad,
                            if sel { sel_bg } else if hov { pal.tok.hover } else { pal.tok.card2 },
                        );
                        stroke_rounded_rect(
                            surf,
                            opt_r.x,
                            opt_r.y,
                            opt_r.w,
                            opt_r.h,
                            rad,
                            if sel { px(2.0, scale).max(2) } else { t },
                            if sel { sel_bdr } else { pal.tok.border },
                        );
                        let _ = widgets::draw_radio(
                            surf,
                            text,
                            opt_r.x + px(12.0, scale),
                            opt_r.y + px(8.0, scale),
                            opt_r.w - px(24.0, scale),
                            head,
                            sel,
                            en,
                            scale,
                            pal,
                        );
                        widgets::draw_text_vcenter(
                            surf,
                            text,
                            opt_r.x + px(36.0, scale),
                            opt_r.y + px(30.0, scale),
                            px(18.0, scale),
                            opt_r.x + opt_r.w - px(12.0, scale),
                            &sub,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            if en { pal.text_dim } else { pal.disabled_text },
                        );
                        app.hits.push(HitRegion {
                            rect: opt_r,
                            action: HitAction::ModalRadio(idx),
                            cursor: if en {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            },
                            enabled: en,
                        });
                        by += opt_h + px(8.0, scale);
                    }
                }
            }
            if let Some(err) = error {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by,
                    bw,
                    &err,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
        Modal::AutologinModal {
            selected_idx,
            error,
        } => {
            ok_lbl = i18n::tr("Enable Auto Sign-in").into();
            ok_shield = true;
            ok_en = can && !app.state.users.is_empty();
            by += widgets::draw_wrapped_text(
                surf,
                text,
                bx0,
                by,
                bw,
                i18n::tr(
                    "Choose the account that signs in automatically when this PC starts. Your keyring stays unlocked for apps; the lock screen still protects your session.",
                ),
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            ) + px(12.0, scale);
            let users = app.state.users.clone();
            let row_h = px(44.0, scale);
            let mini_av = px(28.0, scale);
            for (i, u) in users.iter().enumerate() {
                if by + row_h > sy - px(20.0, scale) {
                    break;
                }
                let r = Rect::new(bx0, by, bw, row_h);
                let sel = i == selected_idx;
                let hov = app.hover_idx == Some(app.hits.len());
                let rad = ModernTokens::radius_px(pal.tok.r_input, r.w, r.h, scale);
                let rbg = if sel {
                    pal.accent_soft
                } else if hov {
                    pal.tok.hover
                } else {
                    pal.tok.card2
                };
                fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, rbg);
                stroke_rounded_rect(
                    surf,
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    rad,
                    if sel { px(2.0, scale).max(2) } else { t },
                    if sel { pal.accent } else { pal.tok.border },
                );
                pictures::draw_circular_avatar(
                    surf,
                    text,
                    icons,
                    &u.icon,
                    u.display(),
                    r.x + px(10.0, scale),
                    r.y + (row_h - mini_av) / 2,
                    mini_av,
                    scale,
                    u.locked,
                    None,
                    Some((user_status_dot(u, pal), rbg)),
                    true,
                    pal,
                );
                let rlbl = if u.admin() {
                    i18n::tr("Administrator")
                } else {
                    i18n::tr("Standard")
                };
                let rw = text.measure_width(rlbl, 10.5, scale, FontRole::UiBold) + px(22.0, scale);
                widgets::draw_pill_badge(
                    surf,
                    text,
                    r.x + r.w - rw - px(10.0, scale),
                    r.y + (row_h - px(22.0, scale)) / 2,
                    rlbl,
                    if u.admin() { pal.pill_admin_bg } else { pal.pill_std_bg },
                    if u.admin() { pal.pill_admin_fg } else { pal.pill_std_fg },
                    None,
                    scale,
                    pal,
                );
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    r.x + px(48.0, scale),
                    r.y + px(4.0, scale),
                    px(18.0, scale),
                    r.x + r.w - rw - px(16.0, scale),
                    u.display(),
                    12.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                widgets::draw_text_vcenter(
                    surf,
                    text,
                    r.x + px(48.0, scale),
                    r.y + px(22.0, scale),
                    px(16.0, scale),
                    r.x + r.w - rw - px(16.0, scale),
                    &format!("@{}", u.name),
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                app.hits.push(HitRegion {
                    rect: r,
                    action: HitAction::ModalRadio(i as i32),
                    cursor: CursorKind::Pointer,
                    enabled: true,
                });
                by += row_h + px(8.0, scale);
            }
            if let Some(err) = error {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by,
                    bw,
                    &err,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
        Modal::RenameModal {
            old_name,
            new_field,
            error,
            ..
        } => {
            ok_lbl = i18n::t(MsgKey::Rename).into();
            ok_shield = true;
            ok_en = can;
            let ren_prompt = if is_en {
                format!("New name for {old_name}:")
            } else {
                format!("{} {old_name}", i18n::tr("New name:"))
            };
            by += widgets::draw_wrapped_text(
                surf,
                text,
                bx0,
                by,
                bw,
                &ren_prompt,
                12.5,
                scale,
                FontRole::UiBold,
                pal.text,
            ) + px(10.0, scale);
            let fr = Rect::new(bx0, by, bw, px(30.0, scale));
            widgets::draw_text_field(
                surf,
                text,
                fr,
                &new_field,
                app.focused_field.as_deref() == Some("modal_rename"),
                true,
                scale,
                pal,
            );
            app.hits.push(HitRegion {
                rect: fr,
                action: HitAction::FocusField("modal_rename".into()),
                cursor: CursorKind::Text,
                enabled: true,
            });
            if let Some(err) = error {
                widgets::draw_wrapped_text(
                    surf,
                    text,
                    bx0,
                    by + px(38.0, scale),
                    bw,
                    &err,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.error_text,
                );
            }
        }
    }

    // Modal Footer Full-Pill Buttons
    let btn_h = px(30.0, scale);
    let btn_y = sy + (strip_h - btn_h) / 2;
    let gap = px(10.0, scale);
    let cancel_lbl = i18n::t(MsgKey::Cancel);
    let cancel_w =
        (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(28.0, scale))
            .max(px(88.0, scale));
    let ok_w = (text.measure_width(&ok_lbl, 12.0, scale, FontRole::UiBold)
        + if ok_shield { px(42.0, scale) } else { px(28.0, scale) })
    .max(px(96.0, scale));
    let mut rx = mx + mw - px(20.0, scale);
    if show_cancel {
        rx -= cancel_w;
        let cr = Rect::new(rx, btn_y, cancel_w, btn_h);
        let hov = app.hover_idx == Some(app.hits.len());
        widgets::draw_button(
            surf, text, icons, cr, cancel_lbl, false, true, hov, false, scale, pal,
        );
        app.hits.push(HitRegion {
            rect: cr,
            action: HitAction::ModalCancel,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        rx -= gap;
    }
    rx -= ok_w;
    let or = Rect::new(rx, btn_y, ok_w, btn_h);
    let hov = ok_en && app.hover_idx == Some(app.hits.len());
    if ok_danger {
        widgets::draw_danger_button(surf, text, icons, or, &ok_lbl, ok_shield, ok_en, hov, scale, pal);
    } else {
        widgets::draw_button(
            surf, text, icons, or, &ok_lbl, ok_shield, ok_en, hov, true, scale, pal,
        );
    }
    app.hits.push(HitRegion {
        rect: or,
        action: HitAction::ModalOk,
        cursor: if ok_en {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled: ok_en,
    });
}

// ---------------------------------------------------------------------------
// Action dispatch
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn handle_action(
    app: &mut AppState,
    action: HitAction,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    scale: f32,
) {
    match action {
        HitAction::Back => app.go_back(),
        HitAction::Forward => app.go_forward(),
        HitAction::Up => app.go_up(),
        HitAction::Refresh | HitAction::TbRefresh => app.refresh(),
        HitAction::NavLink(href) => match href.as_str() {
            "lusrmgr" => {
                app.mode = ViewMode::Lusrmgr;
                app.lusr_node = LusrNode::Users;
                app.lusr_scroll = 0;
            }
            "lusrmgr_groups" => {
                app.mode = ViewMode::Lusrmgr;
                app.lusr_node = LusrNode::Groups;
                app.lusr_scroll = 0;
            }
            "netplwiz" => {
                app.mode = ViewMode::Netplwiz;
                app.net_tab = 0;
            }
            "controlpanel" => {
                spawn_reaped(Command::new("nfua-settings").args(["--page", "control"]));
            }
            "pcsettings" => {
                spawn_reaped(Command::new("nfua-settings").args(["--page", "signin"]));
            }
            _ => {}
        },
        HitAction::CplPage(p, who) => app.navigate_cpl(p, who, true),
        HitAction::CplDeleteMode(m) => {
            app.delete_mode = m;
            let w = app.who.clone();
            app.navigate_cpl(CplPage::Confirm, w, true);
        }
        HitAction::CplSelectRadio(val) => app.radio_type = val,
        HitAction::CplPickPicture(path) => {
            app.picture_choice = Some(path);
            app.form_error = None;
        }
        HitAction::CplBrowsePicture => {
            let (mode, _) = app.effective_theme();
            let light = mode == ThemeMode::Light;
            if let Some(src_path) = pictures::pick_image_file(light) {
                let uname = app
                    .current_cpl_user()
                    .map(|u| u.name.clone())
                    .unwrap_or_else(|| "picture".to_string());
                match pictures::prepare(&src_path, &uname) {
                    Ok(prepared) => {
                        app.picture_choice = Some(prepared.to_string_lossy().into_owned());
                        app.form_error = None;
                    }
                    Err(e) => {
                        app.form_error = Some(e);
                    }
                }
            }
        }
        HitAction::CplCancel => {
            if app.dialog_only {
                app.should_quit = true;
            } else {
                app.go_up();
            }
        }
        HitAction::CplSubmit => submit_cpl_form(app),
        HitAction::ToggleAutologin => {
            if let Some(why) = app.gate_reason.clone() {
                app.modal = Some(Modal::Message {
                    title: i18n::tr("Automatic sign-in").into(),
                    body: i18n::tr_dyn(&why).into_owned(),
                    is_error: false,
                });
            } else if !AL::effective().user.is_empty() {
                if let Err(why) = AL::can_turn_off() {
                    app.modal = Some(Modal::Message {
                        title: i18n::tr("Automatic sign-in").into(),
                        body: why,
                        is_error: false,
                    });
                } else {
                    let v = rules::autologin(&app.state, None, false);
                    app.open_warn(
                        i18n::tr("Automatic sign-in"),
                        v,
                        i18n::tr("Turn off"),
                        PendingOp::SetAutologin { login: None },
                    );
                }
            } else {
                app.open_autologin_modal();
            }
        }
        HitAction::ChooseAutologin => app.open_autologin_modal(),
        HitAction::OpenUserProps(uname, tab) => app.open_user_props_tab(&uname, tab),
        HitAction::FocusField(k) => app.focused_field = Some(k),
        HitAction::TbOverview => {
            app.mode = ViewMode::Cpl;
            app.page = CplPage::Home;
            app.cpl_scroll = 0;
        }
        HitAction::TbToggleTree => app.tree_visible = !app.tree_visible,
        HitAction::TbProps => open_selected_lusr_props(app),
        HitAction::LusrNode(n) => {
            app.lusr_node = n;
            app.lusr_scroll = 0;
        }
        HitAction::LusrRow(idx) => {
            let now = Instant::now();
            let dbl = app.last_click_row == Some(idx)
                && now.duration_since(app.last_click_time) < Duration::from_millis(400);
            app.last_click_time = now;
            app.last_click_row = Some(idx);
            if app.lusr_node == LusrNode::Users {
                app.lusr_sel_user = idx;
            } else {
                app.lusr_sel_group = idx;
            }
            if dbl {
                open_selected_lusr_props(app);
            }
        }
        HitAction::LusrAction(key) => dispatch_lusr_action(app, &key),
        HitAction::MenuBar(mut idx) => {
            while let Some(&(rx, ry, _rw, rh)) = app.menubar_rects.get(idx) {
                let (wx, wy) = window_origin(conn, win);
                let items = build_menubar_items(app, idx);
                let (mode, _) = app.effective_theme();
                let light = mode == ThemeMode::Light;
                let mb_rects: Vec<(i32, i32, i32, i32)> = app
                    .menubar_rects
                    .iter()
                    .map(|&(x, y, w, h)| (wx + x, wy + y, w, h))
                    .collect();
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                };
                match show_menubar_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    wx + rx,
                    wy + ry + rh,
                    scale,
                    None,
                    Some(light),
                    Some(&mut repaint),
                    &mb_rects,
                    idx,
                ) {
                    MenuOutcome::Picked(id) => {
                        handle_menu_pick(app, &id, conn, screen_num, win, gc, depth, surf, text, scale);
                        break;
                    }
                    MenuOutcome::SwitchMenu(next) => {
                        idx = next;
                    }
                    MenuOutcome::Closed => break,
                }
            }
        }
        HitAction::NetTab(t) => app.net_tab = t,
        HitAction::NetRow(i) => {
            let now = Instant::now();
            let dbl = app.last_click_row == Some(i)
                && now.duration_since(app.last_click_time) < Duration::from_millis(400);
            app.last_click_time = now;
            app.last_click_row = Some(i);
            app.net_sel = i;
            if dbl {
                if let Some(u) = app.state.users.get(i).cloned() {
                    app.open_user_props(&u.name);
                }
            }
        }
        HitAction::NetToggleMust => {
            app.net_must_sign_in = !app.net_must_sign_in;
            let want_auto = !app.net_must_sign_in;
            let cur_auto = !AL::effective().user.is_empty();
            app.net_box_pending = if want_auto == cur_auto {
                None
            } else {
                Some(want_auto)
            };
        }
        HitAction::NetAdd => app.open_add_user_modal(),
        HitAction::NetRemove => {
            if let Some(u) = app.state.users.get(app.net_sel).cloned() {
                app.open_delete_modal(&u.name);
            }
        }
        HitAction::NetProps => {
            if let Some(u) = app.state.users.get(app.net_sel).cloned() {
                app.open_user_props(&u.name);
            }
        }
        HitAction::NetPassword => {
            if let Some(u) = app.state.users.get(app.net_sel).cloned() {
                app.open_password_modal(&u.name);
            }
        }
        HitAction::NetAdvancedLusrmgr => {
            app.mode = ViewMode::Lusrmgr;
            app.lusr_node = LusrNode::Users;
        }
        HitAction::NetApply => apply_netplwiz(app, false),
        HitAction::NetOk => apply_netplwiz(app, true),
        HitAction::NetCancel => app.should_quit = true,
        HitAction::ModalTab(t) => {
            if let Some(Modal::UserProps { tab, .. }) = &mut app.modal {
                *tab = t;
            }
        }
        HitAction::ModalCheck(k) => {
            if let Some(Modal::UserProps {
                must_change,
                cannot_change,
                never_expires,
                disabled,
                ..
            }) = &mut app.modal
            {
                match k.as_str() {
                    "must" => *must_change = !*must_change,
                    "cant" => *cannot_change = !*cannot_change,
                    "never" => *never_expires = !*never_expires,
                    "disabled" => *disabled = !*disabled,
                    _ => {}
                }
            }
        }
        HitAction::ModalRadio(v) => match &mut app.modal {
            Some(Modal::AddUserModal { account_type, .. }) => *account_type = v,
            Some(Modal::DeleteModal { choice, .. }) => *choice = v,
            Some(Modal::AutologinModal { selected_idx, .. }) => *selected_idx = v.max(0) as usize,
            _ => {}
        },
        HitAction::ModalToggleGroup(gname) => {
            if let Some(Modal::UserProps {
                members,
                added,
                removed,
                ..
            }) = &mut app.modal
            {
                if let Some(pos) = members.iter().position(|x| x == &gname) {
                    members.remove(pos);
                    if let Some(p) = added.iter().position(|x| x == &gname) {
                        added.remove(p);
                    } else {
                        removed.push(gname);
                    }
                } else {
                    members.push(gname.clone());
                    if let Some(p) = removed.iter().position(|x| x == &gname) {
                        removed.remove(p);
                    } else {
                        added.push(gname);
                    }
                }
            }
        }
        HitAction::ModalToggleUser(uname) => {
            if let Some(Modal::GroupProps {
                members,
                added,
                removed,
                ..
            }) = &mut app.modal
            {
                if let Some(pos) = members.iter().position(|x| x == &uname) {
                    members.remove(pos);
                    if let Some(p) = added.iter().position(|x| x == &uname) {
                        added.remove(p);
                    } else {
                        removed.push(uname);
                    }
                } else {
                    members.push(uname.clone());
                    if let Some(p) = removed.iter().position(|x| x == &uname) {
                        removed.remove(p);
                    } else {
                        added.push(uname);
                    }
                }
            }
        }
        HitAction::ModalReadExpiry => {
            if let Some(Modal::UserProps { user_name, .. }) = &app.modal {
                let u = user_name.clone();
                if let Some(why) = app.gate_reason.clone() {
                    app.modal = Some(Modal::Message {
                        title: i18n::tr("Local Users and Groups").into(),
                        body: i18n::tr_dyn(&why).into_owned(),
                        is_error: false,
                    });
                } else {
                    let mut ch = Changes::new(Bus::new(None), false);
                    if let Ok(exp) = ch.get_expiry(&u, true) {
                        if let Some(Modal::UserProps {
                            expiry,
                            must_change,
                            cannot_change,
                            never_expires,
                            ..
                        }) = &mut app.modal
                        {
                            *must_change = exp.must_change;
                            *cannot_change = exp.cannot_change;
                            *never_expires = exp.never_expires;
                            *expiry = Some(exp);
                        }
                    }
                }
            }
        }
        HitAction::ModalCancel => {
            app.modal = None;
            app.focused_field = None;
            if app.dialog_only {
                app.should_quit = true;
            }
        }
        HitAction::ModalOk => submit_modal(app),
    }
}

fn apply_netplwiz(app: &mut AppState, close_if_clean: bool) {
    let Some(want_auto) = app.net_box_pending.take() else {
        if close_if_clean {
            app.should_quit = true;
        }
        return;
    };
    if want_auto {
        app.open_autologin_modal();
    } else if let Err(why) = AL::can_turn_off() {
        app.modal = Some(Modal::Message {
            title: i18n::tr("User Accounts").into(),
            body: why,
            is_error: false,
        });
    } else {
        let v = rules::autologin(&app.state, None, false);
        app.open_warn(
            i18n::tr("User Accounts"),
            v,
            i18n::t(MsgKey::Continue),
            PendingOp::SetAutologin { login: None },
        );
    }
}

fn open_selected_lusr_props(app: &mut AppState) {
    if app.lusr_node == LusrNode::Groups {
        if let Some(g) = app.lusr_groups().get(app.lusr_sel_group).copied() {
            let n = g.name.clone();
            app.open_group_props(Some(&n));
        }
    } else if let Some(u) = app.lusr_users().get(app.lusr_sel_user).copied() {
        let n = u.name.clone();
        app.open_user_props(&n);
    }
}

fn dispatch_lusr_action(app: &mut AppState, key: &str) {
    match key {
        "newUser" => app.open_add_user_modal(),
        "newGroup" => app.open_group_props(None),
        "properties" => open_selected_lusr_props(app),
        "refresh" => app.refresh(),
        "setPassword" => {
            if let Some(u) = app.lusr_users().get(app.lusr_sel_user).copied() {
                let n = u.name.clone();
                app.open_password_modal(&n);
            }
        }
        "delete" => {
            if app.lusr_node == LusrNode::Users {
                if let Some(u) = app.lusr_users().get(app.lusr_sel_user).copied() {
                    let n = u.name.clone();
                    app.open_delete_modal(&n);
                }
            } else if let Some(g) = app.lusr_groups().get(app.lusr_sel_group).copied() {
                let n = g.name.clone();
                let v = rules::group_delete(&app.state, &n, app.state.helper);
                app.open_warn(
                    i18n::tr("Local Users and Groups"),
                    v,
                    i18n::t(MsgKey::Yes),
                    PendingOp::DeleteGroup { name: n },
                );
            }
        }
        "rename" => {
            if app.lusr_node == LusrNode::Users {
                if let Some(u) = app.lusr_users().get(app.lusr_sel_user).copied() {
                    let n = u.name.clone();
                    let v = rules::rename(&app.state, u);
                    if !v.ok {
                        app.modal = Some(Modal::Message {
                            title: i18n::tr("Local Users and Groups").into(),
                            body: v.reason.unwrap_or_default(),
                            is_error: false,
                        });
                    } else {
                        app.modal = Some(Modal::RenameModal {
                            is_group: false,
                            old_name: n.clone(),
                            new_field: TextField::new(n, names::MAX_LEN),
                            error: None,
                        });
                        app.focused_field = Some("modal_rename".into());
                    }
                }
            } else if let Some(g) = app.lusr_groups().get(app.lusr_sel_group).copied() {
                let n = g.name.clone();
                let v = rules::group_rename(&app.state, &n, app.state.helper);
                if !v.ok {
                    app.modal = Some(Modal::Message {
                        title: i18n::tr("Local Users and Groups").into(),
                        body: v.reason.unwrap_or_default(),
                        is_error: false,
                    });
                } else {
                    app.modal = Some(Modal::RenameModal {
                        is_group: true,
                        old_name: n.clone(),
                        new_field: TextField::new(n, names::MAX_LEN),
                        error: None,
                    });
                    app.focused_field = Some("modal_rename".into());
                }
            }
        }
        _ => {}
    }
}

fn submit_cpl_form(app: &mut AppState) {
    match app.page {
        CplPage::Name => {
            let Some(u) = app.current_cpl_user().cloned() else {
                return;
            };
            let text = app.f_name.value.trim().to_string();
            if let Some(p) = names::display_problem(&text) {
                app.form_error = Some(p);
                return;
            }
            if text == u.real_name {
                app.go_up();
                return;
            }
            app.form_error = None;
            app.execute_pending(
                PendingOp::ApplyUserProps {
                    login: u.name,
                    full: Some(text),
                    desc: None,
                    locked: None,
                    expiry_chg: None,
                    must_change: None,
                    added: Vec::new(),
                    removed: Vec::new(),
                },
                None,
            );
        }
        CplPage::Password => {
            let Some(u) = app.current_cpl_user().cloned() else {
                return;
            };
            if app.f_new_pw.value != app.f_confirm_pw.value {
                app.form_error = Some(
                    i18n::tr(
                        "The passwords you typed don't match. Please retype the new password in both boxes.",
                    )
                    .into(),
                );
                app.f_new_pw.clear();
                app.f_confirm_pw.clear();
                return;
            }
            let pw = SecretString::new(app.f_new_pw.value.clone());
            let hint = app.f_hint.value.trim().to_string();
            let mut pw_lower = pw.as_str().to_lowercase();
            let hint_has_pw = !pw.is_empty() && !hint.is_empty() && hint.to_lowercase().contains(&pw_lower);
            widgets::zeroize_string(&mut pw_lower);
            if hint_has_pw {
                app.form_error = Some(i18n::tr("The password hint can't contain the password.").into());
                return;
            }
            app.f_new_pw.clear();
            app.f_confirm_pw.clear();
            app.form_error = None;
            let v = rules::password(&app.state, &u, pw.is_empty(), None);
            app.open_warn(
                i18n::tr("Change password"),
                v,
                i18n::tr("Change password"),
                PendingOp::SetPassword {
                    login: u.name,
                    pw,
                    hint,
                },
            );
        }
        CplPage::Picture => {
            let Some(u) = app.current_cpl_user().cloned() else {
                return;
            };
            let Some(path) = app.picture_choice.clone() else {
                return;
            };
            if let Some(why) = app.gate_reason.clone() {
                app.form_error = Some(i18n::tr_dyn(&why).into_owned());
                return;
            }
            let mut ch = Changes::new(Bus::new(None), false);
            match ch.set_picture(&u.name, &path) {
                Ok(_) => {
                    app.dialog_changed = true;
                    app.refresh();
                    if app.dialog_only {
                        app.should_quit = true;
                    } else {
                        app.go_up();
                    }
                }
                Err(e) => app.form_error = Some(e.to_string()),
            }
        }
        CplPage::Type => {
            let Some(u) = app.current_cpl_user().cloned() else {
                return;
            };
            let cur = if u.admin() {
                A::ADMINISTRATOR
            } else {
                A::STANDARD
            };
            if app.radio_type == cur {
                app.go_up();
                return;
            }
            let v = rules::set_type(&app.state, &u, app.radio_type);
            let go = if app.radio_type == A::ADMINISTRATOR {
                i18n::tr("Make administrator")
            } else {
                i18n::tr("Make standard user")
            };
            app.open_warn(
                i18n::tr("Change Account Type"),
                v,
                go,
                PendingOp::SetType {
                    login: u.name,
                    account_type: app.radio_type,
                },
            );
        }
        CplPage::Create => {
            let display = app.f_display.value.trim().to_string();
            let login = app.f_login.value.trim().to_string();
            let taken: Vec<String> = app
                .state
                .users
                .iter()
                .chain(app.state.system_users.iter())
                .map(|u| u.name.clone())
                .collect();
            let groups: Vec<String> = app.state.groups.iter().map(|g| g.name.clone()).collect();
            if let Some(p) =
                names::display_problem(&display).or_else(|| names::problem(&login, &taken, &groups))
            {
                app.form_error = Some(p);
                return;
            }
            if app.f_new_pw.value != app.f_confirm_pw.value {
                app.form_error = Some(
                    i18n::tr(
                        "The passwords you typed don't match. Please retype the password in both boxes.",
                    )
                    .into(),
                );
                app.f_new_pw.clear();
                app.f_confirm_pw.clear();
                return;
            }
            let pw = SecretString::new(app.f_new_pw.value.clone());
            let hint = app.f_hint.value.trim().to_string();
            let mut pw_lower = pw.as_str().to_lowercase();
            let hint_has_pw = !pw.is_empty() && !hint.is_empty() && hint.to_lowercase().contains(&pw_lower);
            widgets::zeroize_string(&mut pw_lower);
            if hint_has_pw {
                app.form_error = Some(i18n::tr("The password hint can't contain the password.").into());
                return;
            }
            app.f_new_pw.clear();
            app.f_confirm_pw.clear();
            app.form_error = None;
            let v = rules::create(
                &display,
                &login,
                app.radio_type == A::ADMINISTRATOR,
                pw.is_empty(),
            );
            app.open_warn(
                i18n::tr("Create New Account"),
                v,
                i18n::tr("Create Account"),
                PendingOp::CreateUser {
                    display,
                    login,
                    account_type: app.radio_type,
                    pw,
                    hint,
                },
            );
        }
        CplPage::Confirm => {
            let Some(v) = app.confirm_verdict.clone() else {
                return;
            };
            let typed = if v.level == Level::Typed {
                Some(app.f_typed.value.as_str())
            } else {
                None
            };
            if let Some(why) = rules::confirm_problem(&app.state, &v, typed) {
                app.modal = Some(Modal::Message {
                    title: i18n::tr("Delete Account").into(),
                    body: why,
                    is_error: false,
                });
                return;
            }
            if let Some(u) = app.current_cpl_user().cloned() {
                let target = v.target;
                app.execute_pending(
                    PendingOp::DeleteUser {
                        login: u.name,
                        files: app.delete_mode.clone(),
                    },
                    Some(target),
                );
            }
        }
        _ => {}
    }
}

fn submit_modal(app: &mut AppState) {
    let Some(modal) = app.modal.clone() else {
        return;
    };
    match modal {
        Modal::Message { .. } => {
            app.modal = None;
        }
        Modal::Warn {
            verdict,
            typed,
            pending,
            ..
        } => {
            let t_opt = if verdict.level == Level::Typed {
                Some(typed.value.as_str())
            } else {
                None
            };
            if let Some(why) = rules::confirm_problem(&app.state, &verdict, t_opt) {
                if let Some(Modal::Warn {
                    problem,
                    typed: ref mut tf,
                    ..
                }) = &mut app.modal
                {
                    *problem = Some(why);
                    tf.clear();
                }
                return;
            }
            app.modal = None;
            app.execute_pending(pending, Some(verdict.target));
        }
        Modal::UserProps {
            user_name,
            full,
            desc,
            must_change,
            cannot_change,
            never_expires,
            disabled,
            expiry,
            added,
            removed,
            ..
        } => {
            let Some(u) = app.state.user(&user_name).cloned() else {
                app.modal = None;
                return;
            };
            let full_s = full.value.trim().to_string();
            let full_chg = if full_s != u.real_name {
                if let Some(p) = names::display_problem(&full_s) {
                    if let Some(Modal::UserProps { error, .. }) = &mut app.modal {
                        *error = Some(p);
                    }
                    return;
                }
                Some(full_s)
            } else {
                None
            };
            let desc_now = app
                .state
                .descriptions
                .users
                .get(&u.name)
                .cloned()
                .unwrap_or_default();
            let desc_s = desc.value.trim().to_string();
            let desc_chg = if app.state.helper && desc_s != desc_now {
                Some(desc_s)
            } else {
                None
            };
            let lock_chg = if disabled != u.locked {
                Some(disabled)
            } else {
                None
            };
            let expiry_chg = expiry.as_ref().and_then(|e| {
                if never_expires != e.never_expires || cannot_change != e.cannot_change {
                    Some((never_expires, cannot_change, e.clone()))
                } else {
                    None
                }
            });
            let must_chg = expiry.as_ref().and_then(|e| {
                if app.state.helper && must_change != e.must_change {
                    Some(must_change)
                } else {
                    None
                }
            });
            if full_chg.is_none()
                && desc_chg.is_none()
                && lock_chg.is_none()
                && expiry_chg.is_none()
                && must_chg.is_none()
                && added.is_empty()
                && removed.is_empty()
            {
                app.modal = None;
                return;
            }
            let mut v = if let Some(l) = lock_chg {
                rules::set_locked(&app.state, &u, l)
            } else {
                Verdict::plain()
            };
            if !v.ok {
                if let Some(Modal::UserProps { error, .. }) = &mut app.modal {
                    *error = v.reason;
                }
                return;
            }
            for g in &added {
                let gv = rules::group_member(&app.state, &u, g, true, app.state.helper);
                if !gv.ok {
                    if let Some(Modal::UserProps { error, .. }) = &mut app.modal {
                        *error = gv.reason;
                    }
                    return;
                }
                if gv.level > v.level {
                    let prev_warn = v.warning.take();
                    v = gv;
                    if let Some(pw) = prev_warn {
                        let cur_warn = v.warning.take().unwrap_or_default();
                        v.warning = Some(format!("{pw}\n\n{cur_warn}"));
                    }
                } else if let Some(gw) = gv.warning {
                    if !A::POWERFUL_GROUPS.contains(&g.as_str())
                        && !A::ADMIN_GROUPS.contains(&g.as_str())
                    {
                        continue;
                    }
                    match &mut v.warning {
                        Some(cur) => {
                            cur.push_str("\n\n");
                            cur.push_str(&gw);
                        }
                        None => v.warning = Some(gw),
                    }
                }
            }
            for g in &removed {
                let gv = rules::group_member(&app.state, &u, g, false, app.state.helper);
                if !gv.ok {
                    if let Some(Modal::UserProps { error, .. }) = &mut app.modal {
                        *error = gv.reason;
                    }
                    return;
                }
                if gv.level > v.level {
                    v.level = gv.level;
                    if v.typed.is_none() {
                        v.typed = gv.typed;
                    }
                    if v.target.is_empty() {
                        v.target = gv.target;
                    }
                    if let Some(gw) = gv.warning {
                        match &mut v.warning {
                            Some(cur) => {
                                cur.push_str("\n\n");
                                cur.push_str(&gw);
                            }
                            None => v.warning = Some(gw),
                        }
                    }
                }
            }
            app.modal = None;
            let props_title = if i18n::active_locale() == "en" {
                format!("{} Properties", u.name)
            } else {
                format!("{}: {}", i18n::t(MsgKey::Properties), u.name)
            };
            app.open_warn(
                &props_title,
                v,
                i18n::t(MsgKey::Continue),
                PendingOp::ApplyUserProps {
                    login: u.name,
                    full: full_chg,
                    desc: desc_chg,
                    locked: lock_chg,
                    expiry_chg,
                    must_change: must_chg,
                    added,
                    removed,
                },
            );
        }
        Modal::GroupProps {
            group_name,
            name_field,
            desc_field,
            added,
            removed,
            ..
        } => {
            let name = name_field.value.trim().to_string();
            let desc = desc_field.value.trim().to_string();
            if group_name.is_none() {
                let gnames: Vec<String> = app.state.groups.iter().map(|g| g.name.clone()).collect();
                let unames: Vec<String> = app.state.users.iter().map(|u| u.name.clone()).collect();
                if let Some(p) = names::group_problem(&name, &gnames, &unames) {
                    if let Some(Modal::GroupProps { error, .. }) = &mut app.modal {
                        *error = Some(p);
                    }
                    return;
                }
            }
            let mut v = Verdict::plain();
            if group_name.is_some() {
                for uname in &added {
                    if let Some(u) = app.state.user(uname) {
                        let gv = rules::group_member(&app.state, u, &name, true, app.state.helper);
                        if !gv.ok {
                            if let Some(Modal::GroupProps { error, .. }) = &mut app.modal {
                                *error = gv.reason;
                            }
                            return;
                        }
                        if gv.level > v.level {
                            let prev_warn = v.warning.take();
                            v = gv;
                            if let Some(pw) = prev_warn {
                                let cur_warn = v.warning.take().unwrap_or_default();
                                v.warning = Some(format!("{pw}\n\n{cur_warn}"));
                            }
                        } else if matches!(gv.level, Level::Red | Level::Typed) {
                            if let Some(gw) = gv.warning {
                                match &mut v.warning {
                                    Some(cur) => {
                                        cur.push_str("\n\n");
                                        cur.push_str(&gw);
                                    }
                                    None => v.warning = Some(gw),
                                }
                            }
                        }
                    }
                }
            }
            app.modal = None;
            let op = PendingOp::ApplyGroupProps {
                name: name.clone(),
                is_new: group_name.is_none(),
                desc,
                added,
                removed,
            };
            if v.level > Level::Plain {
                let props_title = if i18n::active_locale() == "en" {
                    format!("{name} Properties")
                } else {
                    format!("{}: {name}", i18n::t(MsgKey::Properties))
                };
                app.open_warn(&props_title, v, i18n::t(MsgKey::Continue), op);
            } else {
                app.execute_pending(op, None);
            }
        }
        Modal::PasswordModal {
            user_name,
            new_pw,
            confirm_pw,
            hint,
            ..
        } => {
            if new_pw.value != confirm_pw.value {
                if let Some(Modal::PasswordModal {
                    new_pw: a,
                    confirm_pw: b,
                    error,
                    ..
                }) = &mut app.modal
                {
                    a.clear();
                    b.clear();
                    *error = Some(i18n::tr("The passwords you typed don't match.").into());
                }
                return;
            }
            let Some(u) = app.state.user(&user_name).cloned() else {
                return;
            };
            let mut new_pw = new_pw;
            let pw = new_pw.take_secret();
            let v = rules::password(&app.state, &u, pw.is_empty(), None);
            app.modal = None;
            app.open_warn(
                i18n::tr("Password"),
                v,
                i18n::tr("Change password"),
                PendingOp::SetPassword {
                    login: user_name,
                    pw,
                    hint: hint.value.trim().into(),
                },
            );
        }
        Modal::AddUserModal {
            display,
            login,
            new_pw,
            confirm_pw,
            hint,
            account_type,
            ..
        } => {
            let d = display.value.trim().to_string();
            let l = login.value.trim().to_string();
            let taken: Vec<String> = app
                .state
                .users
                .iter()
                .chain(app.state.system_users.iter())
                .map(|u| u.name.clone())
                .collect();
            let groups: Vec<String> = app.state.groups.iter().map(|g| g.name.clone()).collect();
            if let Some(p) = names::display_problem(&d).or_else(|| names::problem(&l, &taken, &groups))
            {
                if let Some(Modal::AddUserModal { error, .. }) = &mut app.modal {
                    *error = Some(p);
                }
                return;
            }
            if new_pw.value != confirm_pw.value {
                if let Some(Modal::AddUserModal { error, .. }) = &mut app.modal {
                    *error = Some(i18n::tr("The passwords you typed don't match.").into());
                }
                return;
            }
            let mut new_pw = new_pw;
            let pw = new_pw.take_secret();
            let v = rules::create(&d, &l, account_type == A::ADMINISTRATOR, pw.is_empty());
            app.modal = None;
            app.open_warn(
                i18n::tr("Add a user"),
                v,
                i18n::tr("Create Account"),
                PendingOp::CreateUser {
                    display: d,
                    login: l,
                    account_type,
                    pw,
                    hint: hint.value.trim().into(),
                },
            );
        }
        Modal::DeleteModal {
            user_name, choice, ..
        } => {
            let Some(u) = app.state.user(&user_name).cloned() else {
                return;
            };
            let mode = match choice {
                0 => "keep",
                1 => "delete",
                _ => "leave",
            };
            let v = if mode == "keep" {
                rules::keep_files(&app.state, &u, app.state.helper)
            } else {
                rules::delete(&app.state, &u, mode == "delete")
            };
            app.modal = None;
            app.open_warn(
                i18n::tr("Delete Account"),
                v,
                i18n::tr("Delete Account"),
                PendingOp::DeleteUser {
                    login: user_name,
                    files: mode.into(),
                },
            );
        }
        Modal::AutologinModal { selected_idx, .. } => {
            if let Some(u) = app.state.users.get(selected_idx).cloned() {
                let v = rules::autologin(&app.state, Some(&u), true);
                app.modal = None;
                app.open_warn(
                    i18n::tr("Automatically sign in"),
                    v,
                    i18n::tr("Sign in automatically"),
                    PendingOp::SetAutologin {
                        login: Some(u.name),
                    },
                );
            }
        }
        Modal::RenameModal {
            is_group,
            old_name,
            new_field,
            ..
        } => {
            let new_s = new_field.value.trim().to_string();
            if new_s.is_empty() || new_s == old_name {
                app.modal = None;
                return;
            }
            if is_group {
                let mut ch = Changes::new(Bus::new(None), false);
                match ch.rename_group(&old_name, &new_s) {
                    Ok(_) => {
                        app.modal = None;
                        app.refresh();
                    }
                    Err(e) => {
                        if let Some(Modal::RenameModal { error, .. }) = &mut app.modal {
                            *error = Some(e.to_string());
                        }
                    }
                }
            } else if let Some(u) = app.state.user(&old_name).cloned() {
                let v = rules::rename(&app.state, &u);
                app.modal = None;
                app.open_warn(
                    i18n::t(MsgKey::Rename),
                    v,
                    i18n::t(MsgKey::Rename),
                    PendingOp::RenameUser {
                        login: old_name,
                        new_name: new_s,
                    },
                );
            }
        }
    }
}

fn build_menubar_items(app: &AppState, idx: usize) -> Vec<MenuItem> {
    match idx {
        0 => vec![
            MenuItem::action("switch_cpl", i18n::tr("User Accounts (Control Panel)")),
            MenuItem::action("switch_netplwiz", i18n::tr("Advanced user accounts (netplwiz)")),
            MenuItem::Separator,
            MenuItem::action("exit", i18n::tr("Exit")).with_shortcut("Alt+F4"),
        ],
        1 => lusr_actions(app)
            .into_iter()
            .map(|(k, lbl, _sh, en)| {
                if k == "sep" {
                    MenuItem::Separator
                } else {
                    MenuItem::action(format!("act:{k}"), lbl).with_enabled(en)
                }
            })
            .collect(),
        2 => vec![
            MenuItem::action("toggle_all_groups", i18n::tr("Show all groups")).with_mark(
                if app.settings.show_all_groups {
                    MenuMark::Check
                } else {
                    MenuMark::None
                },
            ),
            MenuItem::action("toggle_sys_users", i18n::tr("Show system accounts")).with_mark(
                if app.settings.show_system_accounts {
                    MenuMark::Check
                } else {
                    MenuMark::None
                },
            ),
            MenuItem::Separator,
            MenuItem::submenu(
                i18n::tr("Theme"),
                vec![
                    MenuItem::action("theme:follow", i18n::tr("Follow shell")).with_mark(
                        if app.settings.theme == "follow" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                    MenuItem::action("theme:dark", i18n::t(MsgKey::Dark)).with_mark(
                        if app.settings.theme == "dark" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                    MenuItem::action("theme:light", i18n::t(MsgKey::Light)).with_mark(
                        if app.settings.theme == "light" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                ],
            ),
            MenuItem::Separator,
            MenuItem::action("refresh", i18n::t(MsgKey::Refresh)).with_shortcut("F5"),
        ],
        _ => vec![MenuItem::action("about", i18n::tr("About Local Users and Groups"))],
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_menu_pick(
    app: &mut AppState,
    id: &str,
    conn: &RustConnection,
    screen_num: usize,
    win: Window,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
) {
    if let Some(act) = id.strip_prefix("act:") {
        dispatch_lusr_action(app, act);
        return;
    }
    if let Some(th) = id.strip_prefix("theme:") {
        app.theme_override = None;
        app.settings.theme = th.into();
        app.settings.save_key("theme", json!(th));
        return;
    }
    match id {
        "exit" => app.should_quit = true,
        "switch_cpl" => app.mode = ViewMode::Cpl,
        "switch_netplwiz" => app.mode = ViewMode::Netplwiz,
        "toggle_all_groups" => {
            app.settings.show_all_groups = !app.settings.show_all_groups;
            app.settings
                .save_key("show_all_groups", json!(app.settings.show_all_groups));
        }
        "toggle_sys_users" => {
            app.settings.show_system_accounts = !app.settings.show_system_accounts;
            app.settings.save_key(
                "show_system_accounts",
                json!(app.settings.show_system_accounts),
            );
        }
        "refresh" => app.refresh(),
        "about" => {
            let (mode, _) = app.effective_theme();
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            let bullets = [
                i18n::tr("Create, rename, delete, and configure local user accounts (full name, description, account flags, group membership, and profile)."),
                i18n::tr("Set or reset user passwords via AccountsService SetPassword (never PAM/passwd)."),
                i18n::tr("Create, rename, and delete local groups and edit group members via the accounts helper."),
                i18n::tr("Toggle display of personal/daemon groups and system accounts from the View menu."),
            ];
            let shortcuts = [("F5", i18n::tr("Refresh users and groups"))];
            dialogs::show_about_dialog(
                conn,
                screen_num,
                win,
                text,
                scale,
                mode == ThemeMode::Light,
                &AboutInfo {
                    app_name: i18n::tr("Local Users and Groups"),
                    version: env!("CARGO_PKG_VERSION"),
                    summary: i18n::tr("Manage local user accounts, groups, and group memberships on this PC."),
                    bullets: &bullets,
                    shortcuts: &shortcuts,
                    footer: i18n::tr("NFUA OS — AccountsService + Polkit"),
                },
                &mut repaint,
            );
        }
        _ => {}
    }
}

fn window_origin(conn: &RustConnection, win: Window) -> (i32, i32) {
    let root = conn.setup().roots[0].root;
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (i32::from(r.dst_x), i32::from(r.dst_y)))
        .unwrap_or((0, 0))
}


/// Keys of the enabled text fields on screen, in drawing (top-to-bottom) order.
fn focusable_field_keys(hits: &[HitRegion]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for h in hits {
        if let HitAction::FocusField(k) = &h.action {
            if h.enabled && !keys.contains(k) {
                keys.push(k.clone());
            }
        }
    }
    keys
}

/// Field that Tab (or Shift+Tab when `back`) moves to from `current`, wrapping around.
fn cycle_field_key(keys: &[String], current: Option<&str>, back: bool) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    let n = keys.len();
    let next = match current.and_then(|c| keys.iter().position(|k| k == c)) {
        Some(i) if back => (i + n - 1) % n,
        Some(i) => (i + 1) % n,
        None if back => n - 1,
        None => 0,
    };
    Some(keys[next].clone())
}

/// Text a KeyPress types into a focused field: the active layout group's character, or `None`
/// for Ctrl/Alt chords (Ctrl+Z, Alt+F … must never insert a letter). AltGr (Mod5) still types.
/// Timed theme re-check, used only when inotify is unavailable.
const THEME_FALLBACK_POLL: Duration = Duration::from_millis(500);

/// Milliseconds for poll(2), rounded up so a sub-millisecond remainder never spins at 0 ms.
fn poll_timeout_ms(d: Duration) -> i32 {
    let ms = d.as_micros().div_ceil(1000).max(1);
    i32::try_from(ms).unwrap_or(i32::MAX)
}

/// Block until one of `fds` is readable (or hung up) or `timeout_ms` passes (-1 = no timeout).
/// EINTR and errors just return: the caller re-checks everything on every pass.
fn wait_readable(fds: &[RawFd], timeout_ms: i32) {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .filter(|&&fd| fd >= 0)
        .map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
        .collect();
    // SAFETY: `pfds` is a valid, initialised array of `pfds.len()` pollfd entries.
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
    }
}

/// SIGTERM / SIGINT / SIGHUP delivered through a `signalfd`, so the main loop can exit cleanly
/// from poll(2) without a signal handler.
struct StopSignals {
    fd: OwnedFd,
}

impl StopSignals {
    fn mask() -> libc::sigset_t {
        // SAFETY: sigset_t is plain data; sigemptyset/sigaddset initialise it.
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGHUP);
            mask
        }
    }

    fn new() -> Option<Self> {
        let mask = Self::mask();
        // SAFETY: valid mask pointer; on signalfd failure the signals are unblocked again so
        // the window never ends up ignoring SIGTERM.
        unsafe {
            if libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
                return None;
            }
            let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if fd < 0 {
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
                return None;
            }
            Some(Self { fd: OwnedFd::from_raw_fd(fd) })
        }
    }

    fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// True when a stop signal is pending (drains all of them).
    fn take(&self) -> bool {
        let mut got = false;
        loop {
            // SAFETY: reading into a properly sized, zeroed signalfd_siginfo.
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let sz = std::mem::size_of::<libc::signalfd_siginfo>();
            let n = unsafe {
                libc::read(self.fd.as_raw_fd(), (&mut info as *mut libc::signalfd_siginfo).cast(), sz)
            };
            if n != sz as isize {
                return got;
            }
            got = true;
        }
    }
}

impl Drop for StopSignals {
    fn drop(&mut self) {
        let mask = Self::mask();
        // SAFETY: valid mask pointer; restores the default delivery for this thread.
        unsafe {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
        }
    }
}

/// Start a helper window (Settings) without blocking the UI and reap it when it exits, so a
/// long-running Accounts window never collects zombie children.
fn spawn_reaped(cmd: &mut Command) -> bool {
    let Ok(mut child) = cmd.stdin(std::process::Stdio::null()).spawn() else {
        return false;
    };
    let reaper = std::thread::Builder::new()
        .name("nfua-accounts-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    reaper.is_ok()
}

fn typed_char(keys: &TextKeymap, keycode: u8, state: u16) -> Option<char> {
    const CONTROL: u16 = 1 << 2;
    const MOD1: u16 = 1 << 3;
    if state & (CONTROL | MOD1) != 0 {
        return None;
    }
    keysym_to_char(keys.lookup(keycode, state))
}

// ---------------------------------------------------------------------------
// Public X11 entry point
// ---------------------------------------------------------------------------

pub fn run_gui(opts: LaunchOpts, mut server: Option<LineServer>) -> i32 {
    let _ = i18n::reload_active_locale();
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-accounts-rs: cannot open X11 display: {e}");
            return 1;
        }
    };
    // Block SIGTERM / SIGINT / SIGHUP before any helper thread (D-Bus) starts, so every
    // thread inherits the mask and the signals arrive on `stop` for a clean exit (geometry
    // saved, cursors and the SHM segment released) instead of killing the process mid-frame.
    let stop = StopSignals::new();
    let mut app = AppState::new(&opts);
    let geom_key = match app.mode {
        ViewMode::Cpl => "cpl",
        ViewMode::Lusrmgr => "lusrmgr",
        ViewMode::Netplwiz => "netplwiz",
    };
    let store = WindowGeomStore::for_app("accounts").ok();
    let fallback_scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let place_hint = if opts.embed_into.is_none() && opts.shot_path.is_none() && !opts.standalone {
        store
            .as_ref()
            .and_then(|s| s.load(geom_key, fallback_scale))
            .map(|g| (g.x + g.w as i32 / 2, g.y + g.h as i32 / 2))
    } else {
        None
    };
    let mut scale = WindowScale::guess(&conn, screen_num, place_hint);
    let (default_w, default_h) = match app.mode {
        ViewMode::Cpl => (px(900.0, scale) as u32, px(640.0, scale) as u32),
        ViewMode::Lusrmgr => (px(900.0, scale) as u32, px(560.0, scale) as u32),
        ViewMode::Netplwiz => (px(436.0, scale) as u32, px(470.0, scale) as u32),
    };

    let saved = if opts.embed_into.is_none() && opts.shot_path.is_none() && !opts.standalone {
        store.as_ref().and_then(|s| s.load(geom_key, scale))
    } else {
        None
    };
    let init_geom = saved.unwrap_or_else(|| {
        SavedGeom::new(
            px(100.0, scale),
            px(80.0, scale),
            default_w,
            default_h,
            false,
            scale,
        )
    });
    let min_w = px(400.0, scale) as u32;
    let min_h = px(320.0, scale) as u32;
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        init_geom.x,
        init_geom.y,
        init_geom.w,
        init_geom.h,
        min_w,
        min_h,
    );

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::PROPERTY_CHANGE;

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        ev_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-accounts-rs: create window failed: {e}");
            return 1;
        }
    };

    window_geom::set_window_title(&conn, win.window, &app.window_title());
    window_geom::set_wm_class(&conn, win.window, "nfua-accounts", "nfua-accounts");
    let mut win_scale = WindowScale::attach(&conn, win.root, win.window, scale);

    // Optional XEMBED reparenting for Computer Management (`--embed-into SLOT`)
    if let Some(slot_id) = opts.embed_into {
        let _ = conn.reparent_window(win.window, slot_id, 0, 0);
        if let Ok(Ok(rep)) = conn
            .intern_atom(false, b"_XEMBED_INFO")
            .map(|c| c.reply())
        {
            let info: [u32; 2] = [0, 1]; // version 0, XEMBED_MAPPED
            let bytes: Vec<u8> = info.iter().flat_map(|v| v.to_ne_bytes()).collect();
            let _ = conn.change_property(
                PropMode::REPLACE,
                win.window,
                rep.atom,
                AtomEnum::CARDINAL,
                32,
                2,
                &bytes,
            );
        }
        let _ = conn.flush();
        // Computer Management handshake: upgrade from plain XEmbed to the embed protocol.
        nfua_common_rs::cli::announce_embed(win.window, "nfua-accounts", Default::default());
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("nfua-accounts-rs: no usable font found (FreeType text engine failed)");
        surf.release(&conn);
        return 1;
    };
    text.set_mode(TextMode::from(theme::font_smoothing()));
    let mut icons = IconLoader::new();
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = ClipboardManager::new(&conn).ok();
    let mut phys_keys = PhysicalKeys::from_connection(&conn);
    // XKB-aware so KeyPress carries the active layout group (Ukrainian typing).
    let xkb_event = keymap::enable_xkb_text_input(&conn);
    let mut text_keys = TextKeymap::from_connection(&conn);

    // Zero-flash: paint first frame BEFORE mapping!
    render_and_clamp(&mut app, &mut surf, &mut text, &mut icons, scale);

    if let Some(ref shot_path) = opts.shot_path {
        if let Some(parent) = shot_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = surf.save_png(shot_path) {
            eprintln!("nfua-accounts-rs: save_png failed: {e}");
            cursors.release(&conn);
            surf.release(&conn);
            return 1;
        }
        cursors.release(&conn);
        surf.release(&conn);
        return 0;
    }

    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut last_title = app.window_title();
    let mut dirty = false;
    let mut last_theme_poll = Instant::now();
    // Theme / font-smoothing live reload: inotify on the two config files, so an idle window
    // sleeps in poll(2) with no timeout. Without inotify it falls back to a 500 ms check.
    let mut theme_watch = FileWatcher::new(&[theme::theme_file(), theme::fonts_file()]).ok();
    // An event x11rb read into its queue while the loop was about to sleep.
    let mut pending: Option<Event> = None;

    while !app.should_quit {
        // Poll IPC server if running in single-instance mode
        if let Some(ref mut srv) = server {
            if srv.poll_once(|line, _pid| {
                dirty = true;
                Some(app.handle_ipc_line(line))
            }) {
                dirty = true;
            }
        }

        if stop.as_ref().is_some_and(StopSignals::take) {
            app.should_quit = true;
            break;
        }

        // Theme/font-smoothing live reload (inotify-driven; timed fallback without inotify)
        let theme_due = match theme_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_poll.elapsed() >= THEME_FALLBACK_POLL,
        };
        if theme_due {
            last_theme_poll = Instant::now();
            if app.theme_cache.refresh() {
                text.set_mode(TextMode::from(app.theme_cache.snapshot().font_smoothing));
                dirty = true;
            }
            let next_corners = CornerStyle::current("accounts");
            if next_corners != app.corner_style {
                app.corner_style = next_corners;
                dirty = true;
            }
        }

        // Drain all queued X11 events (coalesce motion!)
        let mut last_motion: Option<(i32, i32)> = None;
        loop {
            let ev = match pending.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(e) => {
                        // X server gone: quit instead of spinning on a dead socket.
                        eprintln!("nfua-accounts-rs: X11 connection lost: {e}");
                        app.should_quit = true;
                        break;
                    }
                },
            };
            if let Some(ch) = win_scale.on_event(&conn, &ev) {
                let ratio = if ch.old > 0.0 { ch.new / ch.old } else { 1.0 };
                scale = ch.new;
                icons.clear();
                cursors.release(&conn);
                cursors = CursorManager::new(&conn, screen_num, scale);
                if opts.embed_into.is_none() {
                    let min_w = px(400.0, scale) as u32;
                    let min_h = px(320.0, scale) as u32;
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
                }
                app.cpl_scroll = ((app.cpl_scroll as f32) * ratio).round().max(0.0) as i32;
                app.lusr_scroll = ((app.lusr_scroll as f32) * ratio).round().max(0.0) as i32;
                app.hover_idx = None;
                dirty = true;
            }
            match ev {
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    // Layout reconfigured (setxkbmap, new keyboard): re-read both key tables.
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    text_keys = TextKeymap::from_connection(&conn);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    phys_keys = PhysicalKeys::from_connection(&conn);
                    text_keys = TextKeymap::from_connection(&conn);
                }
                Event::Expose(e) if e.count == 0 => {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                }
                Event::ConfigureNotify(cfg) => {
                    let nw = u32::from(cfg.width).max(1);
                    let nh = u32::from(cfg.height).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == win.wm_protocols
                        && cm.data.as_data32().first() == Some(&win.wm_delete_window)
                    {
                        app.should_quit = true;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref c) = clip {
                        c.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(sc) => {
                    if let Some(ref mut c) = clip {
                        c.handle_selection_clear(&sc);
                    }
                }
                Event::MotionNotify(m) => {
                    last_motion = Some((i32::from(m.event_x), i32::from(m.event_y)));
                }
                Event::LeaveNotify(_) => {
                    if app.hover_idx.take().is_some() {
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    let mx = i32::from(bp.event_x);
                    let my = i32::from(bp.event_y);
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let step = -dir; // +1 = up -> scroll up (-1), -1 = down -> scroll down (+1)
                        if step != 0 {
                            match app.mode {
                                ViewMode::Cpl => {
                                    app.cpl_scroll = clamp_scroll(
                                        app.cpl_scroll + step * px(18.0, scale),
                                        app.cpl_max_scroll,
                                    );
                                }
                                ViewMode::Lusrmgr => {
                                    // Same bound as the renderer's first row, so extra
                                    // notches past the end never pile up.
                                    let rows = if app.lusr_node == LusrNode::Users {
                                        app.lusr_users().len()
                                    } else {
                                        app.lusr_groups().len()
                                    };
                                    app.lusr_scroll = clamp_scroll(
                                        app.lusr_scroll + step,
                                        lusr_max_first_row(rows, app.lusr_rows_visible) as i32,
                                    );
                                }
                                ViewMode::Netplwiz => {}
                            }
                            dirty = true;
                        }
                    } else if bp.detail == 1 {
                        let active_sb = if app.modal.is_none() {
                            match app.mode {
                                ViewMode::Cpl => app.cpl_sb.map(|sb| (true, sb)),
                                ViewMode::Lusrmgr => app.lusr_sb.map(|sb| (false, sb)),
                                ViewMode::Netplwiz => None,
                            }
                        } else {
                            None
                        };
                        if let Some((is_cpl, sb)) = active_sb {
                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                app.sb_drag = Some((is_cpl, grab));
                                app.sb_hover = Some(is_cpl);
                                if let Some(ns) = jumped {
                                    if is_cpl {
                                        app.cpl_scroll = clamp_scroll(ns, app.cpl_max_scroll);
                                    } else {
                                        app.lusr_scroll = ns.max(0);
                                    }
                                }
                                dirty = true;
                                continue;
                            }
                        }
                        let picked = app
                            .hits
                            .iter()
                            .rev()
                            .find(|h| h.enabled && h.rect.contains(mx, my))
                            .map(|h| h.action.clone());
                        if let Some(act) = picked {
                            handle_action(
                                &mut app,
                                act,
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                scale,
                            );
                            dirty = true;
                        }
                    } else if bp.detail == 3 && app.mode == ViewMode::Lusrmgr && app.modal.is_none()
                    {
                        // Select row under pointer first, then show native context menu
                        if let Some(HitAction::LusrRow(idx)) = app
                            .hits
                            .iter()
                            .find(|h| h.rect.contains(mx, my))
                            .map(|h| h.action.clone())
                        {
                            if app.lusr_node == LusrNode::Users {
                                app.lusr_sel_user = idx;
                            } else {
                                app.lusr_sel_group = idx;
                            }
                            render(&mut app, &mut surf, &mut text, &mut icons, scale);
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        }
                        let items: Vec<MenuItem> = lusr_actions(&app)
                            .into_iter()
                            .map(|(k, lbl, _sh, en)| {
                                if k == "sep" {
                                    MenuItem::Separator
                                } else {
                                    MenuItem::action(k, lbl).with_enabled(en)
                                }
                            })
                            .collect();
                        let (ox, oy) = window_origin(&conn, win.window);
                        let (mode, _) = app.effective_theme();
                        let mut repaint = || {
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        };
                        if let Some(id) = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut icons,
                            &items,
                            ox + mx,
                            oy + my,
                            scale,
                            None,
                            Some(mode == ThemeMode::Light),
                            Some(&mut repaint),
                        ) {
                            dispatch_lusr_action(&mut app, &id);
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(kp) => {
                    let shift = kp.state.contains(KeyButMask::SHIFT);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let ks = phys_keys.shifted_keysym(kp.detail, shift);
                    let base_ks = phys_keys.group0_keysym(kp.detail);

                    if ks == XK_F5 {
                        app.refresh();
                        dirty = true;
                    } else if alt && base_ks == XK_LEFT && app.mode == ViewMode::Cpl {
                        app.go_back();
                        dirty = true;
                    } else if alt && base_ks == XK_RIGHT && app.mode == ViewMode::Cpl {
                        app.go_forward();
                        dirty = true;
                    } else if ks == XK_ESCAPE {
                        if app.modal.is_some() {
                            app.modal = None;
                            app.focused_field = None;
                            if app.dialog_only {
                                app.should_quit = true;
                            }
                            dirty = true;
                        } else if app.dialog_only || app.mode == ViewMode::Netplwiz {
                            app.should_quit = true;
                        }
                    } else if ks == XK_RETURN {
                        if app.modal.is_some() {
                            submit_modal(&mut app);
                            dirty = true;
                        } else if app.mode == ViewMode::Cpl && app.page.is_form() {
                            submit_cpl_form(&mut app);
                            dirty = true;
                        } else if app.mode == ViewMode::Lusrmgr {
                            open_selected_lusr_props(&mut app);
                            dirty = true;
                        }
                    } else if app.focused_field.is_some() {
                        if ctrl && (base_ks == b'c' as u32 || base_ks == b'C' as u32) {
                            if let Some(f) = app.active_field_mut() {
                                if !f.masked {
                                    let txt = f.value.clone();
                                    if let Some(ref mut c) = clip {
                                        c.set_text(&conn, win.window, txt);
                                    }
                                }
                            }
                        } else if ctrl && (base_ks == b'v' as u32 || base_ks == b'V' as u32) {
                            if let Some(ref mut c) = clip {
                                if let Some(pasted) =
                                    c.read_text(&conn, win.window, false, Duration::from_millis(120))
                                {
                                    if let Some(f) = app.active_field_mut() {
                                        if f.insert_str(&pasted) {
                                            dirty = true;
                                        }
                                    }
                                    app.sync_auto_login_suggestion();
                                }
                            }
                        } else if ctrl && (base_ks == b'a' as u32 || base_ks == b'A' as u32) {
                            if let Some(f) = app.active_field_mut() {
                                f.end();
                                dirty = true;
                            }
                        } else if base_ks == XK_BACKSPACE {
                            if let Some(f) = app.active_field_mut() {
                                if f.backspace() {
                                    dirty = true;
                                }
                            }
                            app.sync_auto_login_suggestion();
                        } else if base_ks == XK_DELETE {
                            if let Some(f) = app.active_field_mut() {
                                if f.delete() {
                                    dirty = true;
                                }
                            }
                            app.sync_auto_login_suggestion();
                        } else if base_ks == XK_LEFT {
                            if let Some(f) = app.active_field_mut() {
                                f.move_left();
                                dirty = true;
                            }
                        } else if base_ks == XK_RIGHT {
                            if let Some(f) = app.active_field_mut() {
                                f.move_right();
                                dirty = true;
                            }
                        } else if base_ks == XK_HOME {
                            if let Some(f) = app.active_field_mut() {
                                f.home();
                                dirty = true;
                            }
                        } else if base_ks == XK_END {
                            if let Some(f) = app.active_field_mut() {
                                f.end();
                                dirty = true;
                            }
                        } else if base_ks == XK_TAB || ks == XK_ISO_LEFT_TAB {
                            // Tab / Shift+Tab move to the next / previous field on screen.
                            let keys = focusable_field_keys(&app.hits);
                            app.focused_field = cycle_field_key(
                                &keys,
                                app.focused_field.as_deref(),
                                shift || ks == XK_ISO_LEFT_TAB,
                            );
                            dirty = true;
                        } else if let Some(ch) = typed_char(
                            &text_keys,
                            kp.detail,
                            u16::from(kp.state),
                        ) {
                            let is_login = matches!(
                                app.focused_field.as_deref(),
                                Some("login") | Some("modal_login")
                            );
                            if let Some(f) = app.active_field_mut() {
                                if f.insert_char(ch) {
                                    dirty = true;
                                }
                            }
                            if is_login {
                                app.login_edited = true;
                                if let Some(Modal::AddUserModal { login_edited, .. }) =
                                    &mut app.modal
                                {
                                    *login_edited = true;
                                }
                            } else {
                                app.sync_auto_login_suggestion();
                            }
                        }
                    } else if base_ks == XK_BACKSPACE && app.mode == ViewMode::Cpl {
                        app.go_up();
                        dirty = true;
                    } else if base_ks == XK_UP {
                        match app.mode {
                            ViewMode::Lusrmgr => {
                                let sel = if app.lusr_node == LusrNode::Users {
                                    app.lusr_sel_user = app.lusr_sel_user.saturating_sub(1);
                                    app.lusr_sel_user
                                } else {
                                    app.lusr_sel_group = app.lusr_sel_group.saturating_sub(1);
                                    app.lusr_sel_group
                                };
                                app.lusr_scroll =
                                    scroll_to_show(app.lusr_scroll, sel, app.lusr_rows_visible);
                                dirty = true;
                            }
                            ViewMode::Netplwiz => {
                                app.net_sel = app.net_sel.saturating_sub(1);
                                dirty = true;
                            }
                            ViewMode::Cpl => {}
                        }
                    } else if base_ks == XK_DOWN {
                        match app.mode {
                            ViewMode::Lusrmgr => {
                                let sel = if app.lusr_node == LusrNode::Users {
                                    let max_i = app.lusr_users().len().saturating_sub(1);
                                    app.lusr_sel_user = (app.lusr_sel_user + 1).min(max_i);
                                    app.lusr_sel_user
                                } else {
                                    let max_i = app.lusr_groups().len().saturating_sub(1);
                                    app.lusr_sel_group = (app.lusr_sel_group + 1).min(max_i);
                                    app.lusr_sel_group
                                };
                                app.lusr_scroll =
                                    scroll_to_show(app.lusr_scroll, sel, app.lusr_rows_visible);
                                dirty = true;
                            }
                            ViewMode::Netplwiz => {
                                let max_i = app.state.users.len().saturating_sub(1);
                                app.net_sel = (app.net_sel + 1).min(max_i);
                                dirty = true;
                            }
                            ViewMode::Cpl => {}
                        }
                    } else if base_ks == XK_PAGE_DOWN {
                        app.cpl_scroll =
                            clamp_scroll(app.cpl_scroll + px(120.0, scale), app.cpl_max_scroll);
                        dirty = true;
                    } else if base_ks == XK_PAGE_UP {
                        app.cpl_scroll =
                            clamp_scroll(app.cpl_scroll - px(120.0, scale), app.cpl_max_scroll);
                        dirty = true;
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 && app.sb_drag.take().is_some() => {
                    app.sb_hover = None;
                    dirty = true;
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = last_motion {
            if let Some((is_cpl, grab)) = app.sb_drag {
                let sb = if is_cpl { app.cpl_sb } else { app.lusr_sb };
                if let Some(sb) = sb {
                    let ns = sb.drag_scroll(my, grab);
                    if is_cpl {
                        let clamped = clamp_scroll(ns, app.cpl_max_scroll);
                        if app.cpl_scroll != clamped {
                            app.cpl_scroll = clamped;
                            dirty = true;
                        }
                    } else if app.lusr_scroll != ns.max(0) {
                        app.lusr_scroll = ns.max(0);
                        dirty = true;
                    }
                }
            } else {
                let next_sb_hov = if app.modal.is_none() {
                    match app.mode {
                        ViewMode::Cpl if app.cpl_sb.is_some_and(|sb| sb.hit_track(mx, my)) => Some(true),
                        ViewMode::Lusrmgr if app.lusr_sb.is_some_and(|sb| sb.hit_track(mx, my)) => Some(false),
                        _ => None,
                    }
                } else {
                    None
                };
                if next_sb_hov != app.sb_hover {
                    app.sb_hover = next_sb_hov;
                    dirty = true;
                }
                let new_hov = app
                    .hits
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, h)| h.rect.contains(mx, my))
                    .map(|(i, _)| i);
                let cur_kind = new_hov
                    .and_then(|i| app.hits.get(i))
                    .map(|h| h.cursor)
                    .unwrap_or(CursorKind::Arrow);
                cursors.set(&conn, win.window, cur_kind);
                if new_hov != app.hover_idx {
                    app.hover_idx = new_hov;
                    dirty = true;
                }
            }
        }

        if dirty {
            dirty = false;
            let new_title = app.window_title();
            if new_title != last_title {
                window_geom::set_window_title(&conn, win.window, &new_title);
                last_title = new_title;
            }
            render_and_clamp(&mut app, &mut surf, &mut text, &mut icons, scale);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }

        if app.should_quit {
            break;
        }
        // Sleep until X11 / IPC / theme / signal input arrives. Check x11rb's own queue first:
        // replies read during render may have queued events that poll(2) would never report.
        match conn.poll_for_event() {
            Ok(Some(ev)) => pending = Some(ev),
            Ok(None) => {
                let mut fds = vec![conn.stream().as_raw_fd()];
                if let Some(ref srv) = server {
                    fds.push(srv.listener_fd());
                    fds.extend(srv.client_fds());
                }
                if let Some(ref w) = theme_watch {
                    fds.push(w.as_raw_fd());
                }
                if let Some(ref sfd) = stop {
                    fds.push(sfd.raw_fd());
                }
                let timeout = if theme_watch.is_some() {
                    -1
                } else {
                    poll_timeout_ms(THEME_FALLBACK_POLL.saturating_sub(last_theme_poll.elapsed()))
                };
                wait_readable(&fds, timeout);
            }
            Err(e) => {
                eprintln!("nfua-accounts-rs: X11 connection lost: {e}");
                break;
            }
        }
    }

    // Save exact outer geometry on clean close
    if opts.embed_into.is_none() && !opts.standalone {
        if let Some(ref st) = store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(&conn, win.root, win.window)
            {
                let max = window_geom::is_maximized(&conn, win.window);
                let _ = st.save(geom_key, SavedGeom::new(ox, oy, ow, oh, max, scale));
            }
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    if app.dialog_only {
        if app.dialog_changed { 0 } else { 1 }
    } else {
        0
    }
}

#[cfg(test)]
mod qa_tests {
    use super::*;

    fn admin_me() -> User {
        User {
            name: "qaadmin".into(),
            real_name: "Тестовий Адміністратор".into(),
            uid: 1000,
            account_type: A::ADMINISTRATOR,
            signed_in: true,
            me: true,
            autologin: true,
            ..User::default()
        }
    }

    #[test]
    fn wrapped_row_count_matches_the_pill_layout_rule() {
        assert_eq!(wrapped_row_count(&[], 100, 6), 1);
        assert_eq!(wrapped_row_count(&[40, 40], 100, 6), 1);
        assert_eq!(wrapped_row_count(&[40, 40, 40], 100, 6), 2);
        // A single pill wider than the slot never forces an empty first row.
        assert_eq!(wrapped_row_count(&[150], 100, 6), 1);
        assert_eq!(wrapped_row_count(&[150, 150, 150], 100, 6), 3);
    }

    #[test]
    fn user_tile_grows_so_wrapped_pills_stay_inside_the_card() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let pal = Palette::for_mode(ThemeMode::Dark, "#0a84ff");
        let scale = 2.0;
        let u = admin_me();
        // Administrator · Current Session · Auto sign-in in a half-width Other Users tile.
        let narrow = px(310.0, scale);
        let wide = px(900.0, scale);
        let h_narrow = user_tile_height(&mut text, &u, "", narrow, 52.0, scale, &pal);
        let h_wide = user_tile_height(&mut text, &u, "", wide, 52.0, scale, &pal);
        assert!(h_narrow > h_wide, "narrow {h_narrow} vs wide {h_wide}");

        // Bottom of the last pill row must sit inside the card (above the bottom padding).
        let pad = px(14.0, scale);
        let av = px(52.0, scale);
        let avail = narrow - (pad + av + px(14.0, scale)) - pad;
        let pills_h = user_role_pills_height(&mut text, &u, "", avail, scale, &pal);
        assert!(pills_h > px(22.0, scale), "pills must wrap at this width");
        let pills_bottom = pad + px(20.0, scale) + px(16.0, scale) + px(6.0, scale) + pills_h;
        assert!(pills_bottom <= h_narrow - pad, "{pills_bottom} > {}", h_narrow - pad);
    }

    fn hit(action: HitAction, enabled: bool) -> HitRegion {
        HitRegion {
            rect: Rect::new(0, 0, 10, 10),
            action,
            cursor: CursorKind::Pointer,
            enabled,
        }
    }

    #[test]
    fn tab_cycles_through_enabled_fields_in_screen_order() {
        let hits = vec![
            hit(HitAction::FocusField("pw1".into()), true),
            hit(HitAction::Refresh, true),
            hit(HitAction::FocusField("pw2".into()), true),
            hit(HitAction::FocusField("locked".into()), false),
            hit(HitAction::FocusField("hint".into()), true),
            hit(HitAction::FocusField("pw2".into()), true),
        ];
        let keys = focusable_field_keys(&hits);
        assert_eq!(keys, ["pw1", "pw2", "hint"]);
        assert_eq!(cycle_field_key(&keys, Some("pw1"), false).as_deref(), Some("pw2"));
        assert_eq!(cycle_field_key(&keys, Some("hint"), false).as_deref(), Some("pw1"));
        assert_eq!(cycle_field_key(&keys, Some("pw1"), true).as_deref(), Some("hint"));
        assert_eq!(cycle_field_key(&keys, Some("gone"), false).as_deref(), Some("pw1"));
        assert_eq!(cycle_field_key(&keys, None, true).as_deref(), Some("hint"));
        assert_eq!(cycle_field_key(&[], Some("pw1"), false), None);
    }

    #[test]
    fn w2_poll_timeout_rounds_up_and_never_overflows() {
        assert_eq!(poll_timeout_ms(Duration::ZERO), 1);
        assert_eq!(poll_timeout_ms(Duration::from_micros(1)), 1);
        assert_eq!(poll_timeout_ms(Duration::from_micros(1001)), 2);
        assert_eq!(poll_timeout_ms(Duration::from_millis(500)), 500);
        assert_eq!(poll_timeout_ms(Duration::from_secs(u64::MAX)), i32::MAX);
    }

    #[test]
    fn w2_wait_readable_wakes_on_input_and_honours_the_timeout() {
        let mut p = [0 as libc::c_int; 2];
        // SAFETY: valid two-int array for pipe(2).
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let t0 = Instant::now();
        wait_readable(&[p[0], -1], 30);
        assert!(t0.elapsed() >= Duration::from_millis(25), "timeout honoured");
        // SAFETY: writing one byte from a valid buffer to the pipe's write end.
        assert_eq!(unsafe { libc::write(p[1], b"x".as_ptr().cast(), 1) }, 1);
        let t1 = Instant::now();
        wait_readable(&[p[0]], 5_000);
        assert!(t1.elapsed() < Duration::from_secs(2), "readable fd wakes at once");
        wait_readable(&[], 0);
        // SAFETY: closing the two fds this test opened.
        unsafe {
            libc::close(p[0]);
            libc::close(p[1]);
        }
    }

    #[test]
    fn w2_cpl_scroll_stops_at_the_real_content_end() {
        // Page shorter than the window: no scrolling at all.
        assert_eq!(cpl_max_scroll(0, 500, 1280, 48), 0);
        // Content 400 px past the window bottom (+48 pad).
        assert_eq!(cpl_max_scroll(0, 1680, 1280, 48), 448);
        // Same page already scrolled by 200: the end stays put.
        assert_eq!(cpl_max_scroll(200, 1480, 1280, 48), 448);
        // Extreme values saturate instead of overflowing.
        assert_eq!(cpl_max_scroll(i32::MAX, i32::MAX, 0, i32::MAX), i32::MAX);
        assert_eq!(cpl_max_scroll(0, i32::MIN, i32::MAX, 0), 0);

        assert_eq!(clamp_scroll(-50, 300), 0);
        assert_eq!(clamp_scroll(450, 300), 300);
        assert_eq!(clamp_scroll(120, 300), 120);
        // A negative maximum (tiny / short page) never panics and pins to 0.
        assert_eq!(clamp_scroll(10, -40), 0);
    }

    #[test]
    fn w2_lusrmgr_scroll_keeps_the_last_page_full_and_the_selection_visible() {
        assert_eq!(lusr_max_first_row(12, 12), 0);
        assert_eq!(lusr_max_first_row(30, 12), 18);
        assert_eq!(lusr_max_first_row(0, 0), 0);
        assert_eq!(lusr_first_row(-4, 30, 12), 0);
        assert_eq!(lusr_first_row(100, 30, 12), 18);
        assert_eq!(lusr_first_row(5, 0, 12), 0);
        // Selection above / inside / below the visible window.
        assert_eq!(scroll_to_show(10, 4, 12), 4);
        assert_eq!(scroll_to_show(10, 15, 12), 10);
        assert_eq!(scroll_to_show(10, 25, 12), 14);
        assert_eq!(scroll_to_show(-3, 0, 0), 0);
        assert_eq!(scroll_to_show(0, usize::MAX - 1, 1), i32::MAX);
    }

    #[test]
    fn w2_painted_bottom_finds_the_lowest_content_row() {
        let bg = (0x20, 0x20, 0x20);
        let mut surf = ShmSurface::new_offscreen(60, 40);
        surf.clear(bg);
        assert_eq!(painted_bottom(&surf, 10, 0, 40, bg), None);
        surf.fill_rect(20, 12, 5, 4, (0xff, 0, 0));
        assert_eq!(painted_bottom(&surf, 10, 0, 40, bg), Some(16));
        // Content left of the scanned column is ignored (the sidebar is not page content).
        assert_eq!(painted_bottom(&surf, 30, 0, 40, bg), None);
        // Out-of-range bands and columns never panic.
        assert_eq!(painted_bottom(&surf, -5, -10, 400, bg), Some(16));
        assert_eq!(painted_bottom(&surf, 999, 0, 40, bg), None);
        assert_eq!(painted_bottom(&surf, 0, 30, 10, bg), None);
        // A 0x0 request becomes a 1x1 surface: one background pixel, nothing painted.
        let mut tiny = ShmSurface::new_offscreen(0, 0);
        tiny.clear(bg);
        assert_eq!(painted_bottom(&tiny, 0, 0, 10, bg), None);
    }

    #[test]
    fn w2_spawn_reaped_reports_missing_helpers() {
        assert!(!spawn_reaped(&mut Command::new("/nonexistent/nfua-accounts-helper")));
        assert!(spawn_reaped(&mut Command::new("true")));
    }

    #[test]
    fn typed_text_follows_the_active_ukrainian_layout_group() {
        // keycode 42: g G Cyrillic_pe Cyrillic_PE ; keycode 43: backslash bar ґ Ґ (us,ua).
        let keys = TextKeymap::from_parts(42, 4, vec![
            0x67, 0x47, 0x06d0, 0x06f0, //
            0x5c, 0x7c, 0x06ad, 0x06bd,
        ]);
        let g2 = 1 << 13;
        assert_eq!(typed_char(&keys, 42, 0), Some('g'));
        assert_eq!(typed_char(&keys, 42, g2), Some('п'));
        assert_eq!(typed_char(&keys, 42, g2 | 1), Some('П'));
        assert_eq!(typed_char(&keys, 43, g2), Some('ґ'));
        assert_eq!(typed_char(&keys, 43, g2 | 1), Some('Ґ'));
        // Ctrl / Alt chords never insert text (Ctrl+Z, Alt+G …), in any group.
        assert_eq!(typed_char(&keys, 42, 1 << 2), None);
        assert_eq!(typed_char(&keys, 42, g2 | (1 << 3)), None);
    }

    #[test]
    fn pill_action_row_height_tracks_wrapping() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let actions = [
            ("Change password…", true, true),
            ("Change picture…", false, false),
            ("Edit name…", false, false),
            ("Account type…", true, false),
        ];
        let h_wide = pill_action_row_height(&mut text, px(800.0, 2.0), &actions, 2.0);
        let h_narrow = pill_action_row_height(&mut text, px(320.0, 2.0), &actions, 2.0);
        assert_eq!(h_wide, px(30.0, 2.0));
        assert!(h_narrow >= px(68.0, 2.0), "narrow={h_narrow}");
    }

    #[test]
    fn scale_change_renders_crisp_and_preserves_mode() {
        use nfua_common_rs::monitor_scale::{WindowScale, WindowScaleValue};
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let opts = crate::LaunchOpts {
            mode: ViewMode::Cpl,
            ..Default::default()
        };
        let mut app = AppState::new(&opts);
        let mut icons = IconLoader::new();
        let mut ws = WindowScale::detached(1, 2.0);
        for &(pct, want) in &[(100u16, 1.0f32), (150, 1.5), (200, 2.0)] {
            let ch = ws
                .apply(WindowScaleValue { pct, gen: 1, monitor: 1 })
                .expect("scale change");
            assert!((ch.new - want).abs() < 1e-4);
            icons.clear();
            let w = px(900.0, ch.new) as u32;
            let h = px(640.0, ch.new) as u32;
            let mut surf = ShmSurface::new_offscreen(w, h);
            render(&mut app, &mut surf, &mut text, &mut icons, ch.new);
            assert!(surf.pixels().iter().any(|&b| b != 0));
            assert_eq!(app.mode, ViewMode::Cpl);
        }
        let src = include_str!("ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("WindowScale::attach(&conn, win.root, win.window, scale)"));
        assert!(code.contains("win_scale.on_event(&conn, &ev)"));
    }

    #[test]
    fn w4_lusr_vscrollbar_thumb_drag_and_resize_grow_clamp() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let opts = crate::LaunchOpts {
            mode: ViewMode::Lusrmgr,
            ..Default::default()
        };
        let mut app = AppState::new(&opts);
        app.state.users = (0..40)
            .map(|i| User {
                path: None,
                name: format!("user{i:02}"),
                uid: 1000 + i,
                real_name: format!("User {i}"),
                home: format!("/home/user{i:02}"),
                shell: "/bin/bash".into(),
                account_type: A::STANDARD,
                icon: String::new(),
                locked: false,
                password_mode: 0,
                hint_set: false,
                autologin: false,
                system: false,
                local: true,
                login_time: 0,
                groups: Vec::new(),
                signed_in: false,
                has_processes: false,
                me: i == 0,
                known: true,
            })
            .collect();
        app.lusr_scroll = 25;
        let mut icons = IconLoader::new();

        // Compact height triggers interactive VScrollbar
        let mut surf_small = ShmSurface::new_offscreen(760, 320);
        render_and_clamp(&mut app, &mut surf_small, &mut text, &mut icons, 1.0);
        let sb = app.lusr_sb.expect("lusr scrollbar expected");
        assert!(sb.hit_w >= 16, "hit width {} < 16", sb.hit_w);
        assert!(sb.thumb_h >= VScrollbar::min_thumb_px(sb.track_w, sb.track_h));

        let (grab, jumped) = sb.on_press(sb.hit_x + 1, sb.thumb_y + sb.thumb_h / 2).expect("thumb press");
        assert!(jumped.is_none());
        assert_eq!(sb.drag_scroll(sb.track_y + sb.track_h + 200, grab), sb.max_scroll);

        // Resize-grow until all 40 rows fit -> clamps scroll to 0 and re-renders cleanly
        let mut surf_tall = ShmSurface::new_offscreen(900, 1800);
        render_and_clamp(&mut app, &mut surf_tall, &mut text, &mut icons, 1.0);
        assert!(app.lusr_sb.is_none());
        assert_eq!(app.lusr_scroll, 0);

        let by = text.optical_baseline_y(20, 32, 12.0, 1.0, FontRole::UiRegular);
        assert!(by > 20 && by < 52);
    }

    #[test]
    fn w4_lusr_narrow_width_renders_without_overflow() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let opts = crate::LaunchOpts {
            mode: ViewMode::Lusrmgr,
            ..Default::default()
        };
        let mut app = AppState::new(&opts);
        let mut icons = IconLoader::new();
        let mut surf = ShmSurface::new_offscreen(420, 420);
        render_and_clamp(&mut app, &mut surf, &mut text, &mut icons, 1.0);
        assert!(surf.pixels().iter().any(|&b| b != 0));
    }
}
