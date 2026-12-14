//! Zero-flicker banded MIT-SHM + X11 Pixmap renderer and UI layout / hit-testing engine.
//!
//! Draws every view and popup 1:1 with `nfua-greeter/greeter/view.py` + `vendor/lockui.py`,
//! while keeping client RAM under ~12 MB even at full 4K (3840x2160) by rendering through a
//! compact 270-row MIT-SHM band into an offscreen server-side `Pixmap` and presenting with ONE
//! atomic `copy_area` (zero flicker on uncomposited 160 Hz X11!).

use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use nfua_common_rs::dialogs;
use nfua_common_rs::i18n::{self, LocaleMeta, MsgKey, LOCALES};
use nfua_common_rs::modern_ui;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme;
use nfua_common_rs::themes_gallery::{self, WallpaperPresetHint};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Gcontext, Pixmap, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::artwork::{self, AvatarBitmap, RgbImage};
use crate::conf::{self, GreeterConfig, GreeterTheme, Rgb, ShowUsers};
use crate::ldm::{PowerAction, SessionInfo, UserInfo};

pub const WRONG_TEXT: &str = "The password is incorrect. Try again.";
pub const BAND_HEIGHT: u32 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectI {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl RectI {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub const fn cx(self) -> f32 {
        self.x as f32 + self.w as f32 * 0.5
    }

    pub const fn cy(self) -> f32 {
        self.y as f32 + self.h as f32 * 0.5
    }

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewState {
    Lock,
    Signin,
    Busy,
    Wrong,
    Notice,
    Welcome,
    Bye,
}

impl ViewState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::Signin => "signin",
            Self::Busy => "busy",
            Self::Wrong => "wrong",
            Self::Notice => "notice",
            Self::Welcome => "welcome",
            Self::Bye => "bye",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMenu {
    None,
    Power,
    Layout,
    Language,
    Session,
    Accessibility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GreeterPhrase {
    Password,
    UserName,
    Welcome,
    OtherUser,
    SignedIn,
    CapsLockOn,
    WrongPassword,
    HighContrast,
    LargeText,
    SmoothText,
    On,
    Off,
    ShuttingDown,
    Restarting,
    FilterHint,
    CantStartSignin,
    CantSignIn,
    CantStartSession,
    WrongNameOrPassword,
    AutologinFailed,
    SigninTimedOut,
}

/// Canonical localized UI strings for `nfua-greeter-rs` across locales (strictly ZERO Russian!).
/// Global shell nouns (`Sleep`, `ShutDown`, `Restart`, `Ok`, `Language`, `SignOut`, `Lock`)
/// route straight through `nfua_common_rs::i18n::t_for(...)`.
pub fn phrase_for(locale: &str, phrase: GreeterPhrase) -> &'static str {
    let base = i18n::resolve_locale(locale).code;
    match (base, phrase) {
        ("uk", GreeterPhrase::Password) => "Пароль",
        ("uk", GreeterPhrase::UserName) => "Ім'я користувача",
        ("uk", GreeterPhrase::Welcome) => "Ласкаво просимо",
        ("uk", GreeterPhrase::OtherUser) => "Інший користувач",
        ("uk", GreeterPhrase::SignedIn) => "Увійшов",
        ("uk", GreeterPhrase::CapsLockOn) => "Увімкнено Caps Lock",
        ("uk", GreeterPhrase::WrongPassword) => "Неправильний пароль. Спробуйте ще раз.",
        ("uk", GreeterPhrase::HighContrast) => "Висока контрастність",
        ("uk", GreeterPhrase::LargeText) => "Великий текст",
        ("uk", GreeterPhrase::SmoothText) => "Згладжування тексту",
        ("uk", GreeterPhrase::On) => "Увімк.",
        ("uk", GreeterPhrase::Off) => "Вимк.",
        ("uk", GreeterPhrase::ShuttingDown) => "Вимкнення",
        ("uk", GreeterPhrase::Restarting) => "Перезапуск",
        ("uk", GreeterPhrase::FilterHint) => "Пошук мови…",
        ("uk", GreeterPhrase::CantStartSignin) => "Не вдалося почати вхід.",
        ("uk", GreeterPhrase::CantSignIn) => "Не вдалося увійти.",
        ("uk", GreeterPhrase::CantStartSession) => "Не вдалося запустити сеанс.",
        ("uk", GreeterPhrase::WrongNameOrPassword) => {
            "Неправильне ім'я користувача або пароль. Спробуйте ще раз."
        }
        ("uk", GreeterPhrase::AutologinFailed) => {
            "Не вдалося виконати автоматичний вхід. Увійдіть вручну."
        }
        ("uk", GreeterPhrase::SigninTimedOut) => {
            "Вхід триває занадто довго, тому його скасовано. Спробуйте ще раз."
        }

        ("de", GreeterPhrase::Password) => "Passwort",
        ("de", GreeterPhrase::UserName) => "Benutzername",
        ("de", GreeterPhrase::Welcome) => "Willkommen",
        ("de", GreeterPhrase::OtherUser) => "Anderer Benutzer",
        ("de", GreeterPhrase::SignedIn) => "Angemeldet",
        ("de", GreeterPhrase::CapsLockOn) => "Feststelltaste ist aktiviert",
        ("de", GreeterPhrase::WrongPassword) => "Das Passwort ist falsch. Bitte erneut versuchen.",
        ("de", GreeterPhrase::HighContrast) => "Hoher Kontrast",
        ("de", GreeterPhrase::LargeText) => "Großer Text",
        ("de", GreeterPhrase::SmoothText) => "Glatter Text",
        ("de", GreeterPhrase::On) => "Ein",
        ("de", GreeterPhrase::Off) => "Aus",
        ("de", GreeterPhrase::ShuttingDown) => "Wird heruntergefahren",
        ("de", GreeterPhrase::Restarting) => "Wird neu gestartet",
        ("de", GreeterPhrase::FilterHint) => "Sprache filtern…",

        ("fr", GreeterPhrase::Password) => "Mot de passe",
        ("fr", GreeterPhrase::UserName) => "Nom d'utilisateur",
        ("fr", GreeterPhrase::Welcome) => "Bienvenue",
        ("fr", GreeterPhrase::OtherUser) => "Autre utilisateur",
        ("fr", GreeterPhrase::SignedIn) => "Connecté",
        ("fr", GreeterPhrase::CapsLockOn) => "Verrouillage majuscule activé",
        ("fr", GreeterPhrase::WrongPassword) => "Mot de passe incorrect. Veuillez réessayer.",
        ("fr", GreeterPhrase::HighContrast) => "Contraste élevé",
        ("fr", GreeterPhrase::LargeText) => "Grand texte",
        ("fr", GreeterPhrase::SmoothText) => "Lissage du texte",
        ("fr", GreeterPhrase::On) => "Oui",
        ("fr", GreeterPhrase::Off) => "Non",
        ("fr", GreeterPhrase::ShuttingDown) => "Arrêt en cours",
        ("fr", GreeterPhrase::Restarting) => "Redémarrage en cours",
        ("fr", GreeterPhrase::FilterHint) => "Filtrer la langue…",

        ("es", GreeterPhrase::Password) => "Contraseña",
        ("es", GreeterPhrase::UserName) => "Nombre de usuario",
        ("es", GreeterPhrase::Welcome) => "Bienvenido",
        ("es", GreeterPhrase::OtherUser) => "Otro usuario",
        ("es", GreeterPhrase::SignedIn) => "Sesión iniciada",
        ("es", GreeterPhrase::CapsLockOn) => "Bloq Mayús activado",
        ("es", GreeterPhrase::WrongPassword) => "La contraseña no es correcta. Inténtalo de nuevo.",
        ("es", GreeterPhrase::HighContrast) => "Contraste alto",
        ("es", GreeterPhrase::LargeText) => "Texto grande",
        ("es", GreeterPhrase::SmoothText) => "Texto suavizado",
        ("es", GreeterPhrase::On) => "Act.",
        ("es", GreeterPhrase::Off) => "Des.",
        ("es", GreeterPhrase::ShuttingDown) => "Apagando",
        ("es", GreeterPhrase::Restarting) => "Reiniciando",
        ("es", GreeterPhrase::FilterHint) => "Filtrar idioma…",

        ("pl", GreeterPhrase::Password) => "Hasło",
        ("pl", GreeterPhrase::UserName) => "Nazwa użytkownika",
        ("pl", GreeterPhrase::Welcome) => "Witamy",
        ("pl", GreeterPhrase::OtherUser) => "Inny użytkownik",
        ("pl", GreeterPhrase::SignedIn) => "Zalogowano",
        ("pl", GreeterPhrase::CapsLockOn) => "Caps Lock jest włączony",
        ("pl", GreeterPhrase::WrongPassword) => "Hasło jest nieprawidłowe. Spróbuj ponownie.",
        ("pl", GreeterPhrase::HighContrast) => "Wysoki kontrast",
        ("pl", GreeterPhrase::LargeText) => "Duży tekst",
        ("pl", GreeterPhrase::SmoothText) => "Wygładzony tekst",
        ("pl", GreeterPhrase::On) => "Wł.",
        ("pl", GreeterPhrase::Off) => "Wył.",
        ("pl", GreeterPhrase::ShuttingDown) => "Zamykanie",
        ("pl", GreeterPhrase::Restarting) => "Ponowne uruchamianie",
        ("pl", GreeterPhrase::FilterHint) => "Filtruj język…",

        ("ja", GreeterPhrase::Password) => "パスワード",
        ("ja", GreeterPhrase::UserName) => "ユーザー名",
        ("ja", GreeterPhrase::Welcome) => "ようこそ",
        ("ja", GreeterPhrase::OtherUser) => "別のユーザー",
        ("ja", GreeterPhrase::SignedIn) => "サインイン済み",
        ("ja", GreeterPhrase::CapsLockOn) => "Caps Lock がオンです",
        ("ja", GreeterPhrase::WrongPassword) => "パスワードが正しくありません。やり直してください。",
        ("ja", GreeterPhrase::HighContrast) => "ハイコントラスト",
        ("ja", GreeterPhrase::LargeText) => "大きいテキスト",
        ("ja", GreeterPhrase::SmoothText) => "滑らかなテキスト",
        ("ja", GreeterPhrase::On) => "オン",
        ("ja", GreeterPhrase::Off) => "オフ",
        ("ja", GreeterPhrase::ShuttingDown) => "シャットダウン中",
        ("ja", GreeterPhrase::Restarting) => "再起動中",
        ("ja", GreeterPhrase::FilterHint) => "言語を検索…",

        (_, GreeterPhrase::Password) => "Password",
        (_, GreeterPhrase::UserName) => "User name",
        (_, GreeterPhrase::Welcome) => "Welcome",
        (_, GreeterPhrase::OtherUser) => "Other user",
        (_, GreeterPhrase::SignedIn) => "Signed in",
        (_, GreeterPhrase::CapsLockOn) => "Caps Lock is on",
        (_, GreeterPhrase::WrongPassword) => WRONG_TEXT,
        (_, GreeterPhrase::HighContrast) => "High contrast",
        (_, GreeterPhrase::LargeText) => "Large text",
        (_, GreeterPhrase::SmoothText) => "Smooth text",
        (_, GreeterPhrase::On) => "On",
        (_, GreeterPhrase::Off) => "Off",
        (_, GreeterPhrase::ShuttingDown) => "Shutting down",
        (_, GreeterPhrase::Restarting) => "Restarting",
        (_, GreeterPhrase::FilterHint) => "Type to search…",
        (_, GreeterPhrase::CantStartSignin) => "Couldn't start signing in.",
        (_, GreeterPhrase::CantSignIn) => "Couldn't sign in.",
        (_, GreeterPhrase::CantStartSession) => "Couldn't start the session.",
        (_, GreeterPhrase::WrongNameOrPassword) => {
            "The user name or password is incorrect. Try again."
        }
        (_, GreeterPhrase::AutologinFailed) => {
            "Automatic sign-in didn't work. Sign in with your password."
        }
        (_, GreeterPhrase::SigninTimedOut) => {
            "Signing in took too long and was cancelled. Try again."
        }
    }
}

/// Notice heading when a power action fails.
pub fn power_failed_text(locale: &str, act: PowerAction) -> &'static str {
    let uk = i18n::resolve_locale(locale).code == "uk";
    match (uk, act) {
        (true, PowerAction::Suspend) => "Не вдалося перевести ПК у сон.",
        (true, PowerAction::Shutdown) => "Не вдалося вимкнути ПК.",
        (true, PowerAction::Restart) => "Не вдалося перезапустити ПК.",
        (false, PowerAction::Suspend) => "Couldn't sleep.",
        (false, PowerAction::Shutdown) => "Couldn't shut down.",
        (false, PowerAction::Restart) => "Couldn't restart.",
    }
}

/// Explain that other signed-in sessions block a power action from the login screen.
pub fn open_sessions_text(locale: &str, names: &[String], act: PowerAction) -> String {
    if i18n::resolve_locale(locale).code == "uk" {
        let verb = match act {
            PowerAction::Suspend => "переведіть ПК у сон",
            PowerAction::Shutdown => "вимкніть ПК",
            PowerAction::Restart => "перезапустіть ПК",
        };
        return match names {
            [] => format!(
                "На цьому ПК ще відкрито сеанс.\nСпочатку вийдіть із нього або {verb} з його робочого стола."
            ),
            [one] => format!(
                "{one} досі в системі на цьому ПК.\nСпочатку вийдіть із сеансу {one} або {verb} з його робочого стола."
            ),
            [head @ .., last] => format!(
                "{} і {last} досі в системі на цьому ПК.\nСпочатку вийдіть із їхніх сеансів або {verb} з їхніх робочих столів.",
                head.join(", ")
            ),
        };
    }
    let verb = act.verb();
    match names {
        [] => format!(
            "A session is still open on this PC.\nSign it out first, or {verb} from its desktop."
        ),
        [one] => format!(
            "{one} is still signed in to this PC.\nSign out of {one} first, or {verb} from its desktop."
        ),
        [head @ .., last] => format!(
            "{} and {last} are still signed in to this PC.\nSign out of them first, or {verb} from their desktops.",
            head.join(", ")
        ),
    }
}

pub fn power_action_label(locale: &str, act: PowerAction) -> &'static str {
    match act {
        PowerAction::Suspend => i18n::t_for(locale, MsgKey::Sleep),
        PowerAction::Shutdown => i18n::t_for(locale, MsgKey::ShutDown),
        PowerAction::Restart => i18n::t_for(locale, MsgKey::Restart),
    }
}

/// Complete greeter UI model (secrets live in `Controller`, never serialized here).
pub struct GreeterModel {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub cfg: GreeterConfig,
    pub theme: GreeterTheme,
    pub locale_code: String,
    pub lang_filter: String,
    pub lang_scroll: usize,
    pub lang_highlight: usize,
    pub lang_scrollbar: Option<nfua_common_rs::scrollbar::VScrollbar>,
    pub lang_sb_drag: Option<(nfua_common_rs::scrollbar::VScrollbar, i32)>,

    pub state: ViewState,
    pub slide: f32, // 0.0 = clock curtain down, 1.0 = sign-in visible
    pub users: Vec<UserInfo>,
    pub sel: i32, // 0..users.len(), -1 = "Other user"
    pub manual: bool,

    pub prompt: String,
    pub secret: bool,
    pub dots: usize,
    pub revealed_text: Option<String>, // populated only while reveal-eye is active
    pub text: String,                  // non-secret prompt text (e.g. username)
    pub select_all: bool,              // Ctrl+A: whole field selected (next key replaces it)
    pub message: String,               // PAM message under box
    pub notice: String,                // full notice text with OK button
    pub bye_text: String,

    pub caps: bool,
    pub net_up: bool,
    pub layout_codes: Vec<String>,
    pub layout_items: Vec<(String, String)>, // (short, long)
    pub layout_index: usize,
    pub layout_label: String,

    pub sessions: Vec<SessionInfo>,
    pub session_index: usize,

    pub power_items: Vec<PowerAction>,
    pub open_menu: OpenMenu,

    // Accessibility toggles (live visual effects)
    pub high_contrast: bool,
    pub large_text: bool,

    // Interactive hover / press
    pub hover: Option<String>,
    pub pressed: Option<String>,

    // Fixed clock override for `--demo` / deterministic tests
    pub fixed_time: Option<(u32, u32, u32, u32, u32)>, // (hour, min, wday_0sun, month_1, mday)

    // Last computed hit rectangles (in window physical pixels)
    pub rects: HashMap<String, RectI>,
}

impl GreeterModel {
    pub fn new(width: u32, height: u32, scale: f32, cfg: GreeterConfig) -> Self {
        let theme = GreeterTheme::load(&cfg);
        Self {
            width,
            height,
            scale,
            cfg,
            theme,
            locale_code: i18n::DEFAULT_LOCALE.to_string(),
            lang_filter: String::new(),
            lang_scroll: 0,
            lang_highlight: 0,
            lang_scrollbar: None,
            lang_sb_drag: None,
            state: ViewState::Lock,
            slide: 0.0,
            users: Vec::new(),
            sel: 0,
            manual: false,
            prompt: "Password".to_string(),
            secret: true,
            dots: 0,
            revealed_text: None,
            select_all: false,
            text: String::new(),
            message: String::new(),
            notice: String::new(),
            bye_text: String::new(),
            caps: false,
            net_up: true,
            layout_codes: vec!["us".to_string()],
            layout_items: vec![("ENG".to_string(), "English (US)".to_string())],
            layout_index: 0,
            layout_label: "ENG".to_string(),
            sessions: vec![SessionInfo {
                key: "nfua-rust".to_string(),
                name: "NFUA OS".to_string(),
            }],
            session_index: 0,
            power_items: vec![PowerAction::Shutdown, PowerAction::Restart],
            open_menu: OpenMenu::None,
            high_contrast: false,
            large_text: false,
            hover: None,
            pressed: None,
            fixed_time: None,
            rects: HashMap::new(),
        }
    }

    pub fn lang_sb_press(&mut self, mx: i32, my: i32) -> bool {
        let Some(sb) = self.lang_scrollbar else {
            return false;
        };
        let Some((grab, jumped)) = sb.on_press(mx, my) else {
            return false;
        };
        self.lang_sb_drag = Some((sb, grab));
        if let Some(ns) = jumped {
            self.lang_scroll = ns as usize;
        }
        true
    }

    pub fn lang_sb_drag(&mut self, my: i32) -> bool {
        if self.open_menu != OpenMenu::Language {
            self.lang_sb_drag = None;
            return false;
        }
        let Some((sb, grab)) = self.lang_sb_drag else {
            return false;
        };
        let ns = sb.drag_scroll(my, grab) as usize;
        let changed = ns != self.lang_scroll;
        self.lang_scroll = ns;
        changed
    }

    pub fn lang_sb_release(&mut self) -> bool {
        self.lang_sb_drag.take().is_some()
    }

    /// Text of the Wrong / Notice view: the notice, the PAM message, or the localized
    /// wrong-password phrase. Hit-testing and painting both use this one string.
    pub fn notice_text(&self) -> &str {
        if self.state == ViewState::Notice {
            self.notice.as_str()
        } else if !self.message.is_empty() {
            self.message.as_str()
        } else {
            phrase_for(&self.locale_code, GreeterPhrase::WrongPassword)
        }
    }

    pub fn px(&self, logical: f32) -> i32 {
        (logical * self.scale).round() as i32
    }

    pub fn pxf(&self, logical: f32) -> f32 {
        logical * self.scale
    }

    pub fn font_scale(&self) -> f32 {
        if self.large_text {
            self.scale * 1.15
        } else {
            self.scale
        }
    }

    pub fn current_user(&self) -> (&str, &str, &str) {
        if self.sel >= 0 && (self.sel as usize) < self.users.len() {
            let u = &self.users[self.sel as usize];
            let disp = if u.display_name.is_empty() {
                u.name.as_str()
            } else {
                u.display_name.as_str()
            };
            (u.name.as_str(), disp, u.image.as_str())
        } else {
            ("", "Other user", "")
        }
    }

    pub fn users_shown(&self) -> bool {
        match self.cfg.show_users {
            ShowUsers::Always => true,
            ShowUsers::Never => false,
            ShowUsers::Auto => self.users.len() + usize::from(self.manual) > 1,
        }
    }

    /// Fingerprint of everything painted outside the input row. Typing only changes the
    /// password dots / text, selection and caret, which all live inside [`Self::input_row_span`].
    pub fn layout_signature(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.state.as_str().hash(&mut h);
        self.slide.to_bits().hash(&mut h);
        self.scale.to_bits().hash(&mut h);
        (self.width, self.height).hash(&mut h);
        (self.sel, self.manual, self.users.len()).hash(&mut h);
        (&self.prompt, self.secret, &self.message, &self.notice, &self.bye_text).hash(&mut h);
        (self.caps, self.net_up, self.layout_index, self.session_index).hash(&mut h);
        (format!("{:?}", self.open_menu), self.high_contrast, self.large_text).hash(&mut h);
        (&self.hover, &self.pressed, &self.locale_code).hash(&mut h);
        (&self.lang_filter, self.lang_scroll, self.lang_highlight).hash(&mut h);
        h.finish()
    }

    /// Physical rows `[y0, y1)` of the input field row (field, reveal eye, submit arrow and
    /// their focus borders), or `None` when no field is on screen.
    pub fn input_row_span(&self) -> Option<(i32, i32)> {
        let f = self.rects.get("field")?;
        let margin = self.px(4.0).max(2);
        Some((f.y - margin, f.bottom() + margin))
    }

    pub fn show_reveal_eye(&self) -> bool {
        self.state == ViewState::Signin && self.secret && self.dots > 0
    }

    pub fn filtered_locales(&self) -> Vec<&'static LocaleMeta> {
        let q = self.lang_filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return LOCALES.iter().collect();
        }
        LOCALES
            .iter()
            .filter(|m| {
                m.code.to_ascii_lowercase().contains(&q)
                    || m.english_name.to_ascii_lowercase().contains(&q)
                    || m.native_name.to_lowercase().contains(&q)
            })
            .collect()
    }

    pub fn lang_badge(&self) -> String {
        let up = self.locale_code.to_ascii_uppercase();
        if up == "ZH-HANT" {
            "ZHT".to_string()
        } else if up == "ZH-HANS" {
            "ZHS".to_string()
        } else if up == "SR-LATN" {
            "SR".to_string()
        } else if up == "PT-BR" {
            "PTB".to_string()
        } else {
            up
        }
    }

    pub fn max_lang_visible_rows(&self) -> usize {
        let h = self.height as i32;
        let bh = self.px(48.0);
        let anchor_y = h - self.px(24.0) - bh;
        let hdr_h = self.px(36.0);
        let ftr_h = self.px(28.0);
        let pad = self.px(8.0);
        let rh = self.px(34.0).max(1);
        let avail = anchor_y - pad * 2 - hdr_h - ftr_h - self.px(16.0);
        (avail / rh).clamp(3, 8) as usize
    }

    pub fn scroll_lang(&mut self, delta: isize) {
        let total = self.filtered_locales().len();
        let vis = self.max_lang_visible_rows();
        let max_s = total.saturating_sub(vis);
        if delta < 0 {
            self.lang_scroll = self.lang_scroll.saturating_sub((-delta) as usize);
        } else {
            self.lang_scroll = (self.lang_scroll + delta as usize).min(max_s);
        }
    }

    pub fn move_lang_highlight(&mut self, delta: isize) {
        let total = self.filtered_locales().len();
        if total == 0 {
            self.lang_highlight = 0;
            self.lang_scroll = 0;
            return;
        }
        let next = if delta < 0 {
            self.lang_highlight.saturating_sub((-delta) as usize)
        } else {
            (self.lang_highlight + delta as usize).min(total - 1)
        };
        self.lang_highlight = next;
        let vis = self.max_lang_visible_rows();
        if next < self.lang_scroll {
            self.lang_scroll = next;
        } else if next >= self.lang_scroll + vis {
            self.lang_scroll = next + 1 - vis;
        }
    }

    /// Recompute all interactive hit rectangles for the current layout (independent of band).
    pub fn recompute_rects(&mut self, text: &mut TextEngine) {
        self.rects.clear();
        self.lang_scrollbar = None;
        if self.open_menu != OpenMenu::Language {
            self.lang_sb_drag = None;
        }
        if self.slide <= 0.0 {
            return;
        }
        let w = self.width as i32;
        let h = self.height as i32;
        let cx = w / 2;

        let av_sz = self.px(192.0);
        let top = h / 2 - self.px(192.0 + 24.0 + 52.0 + 32.0 + 32.0) / 2 - self.px(24.0);
        let name_top = top + av_sz + self.px(18.0);
        let row = name_top + self.px(56.0) + self.px(28.0);
        let field_w = self.px(264.0);
        let btn = self.px(32.0);
        let x0 = cx - (field_w + btn) / 2;

        match self.state {
            ViewState::Wrong | ViewState::Notice => {
                // Measure exactly the localized text the painter draws, with its line step.
                let msg = self.notice_text().to_string();
                let fscale = self.font_scale();
                let lines = wrap_text(text, &msg, 15.0, fscale, w - self.px(96.0));
                let (_, _, mlh) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
                let step = mlh.max(self.px(22.0));
                let ok_y = row + self.px(32.0) + (lines.len().saturating_sub(1) as i32) * step;
                self.rects.insert(
                    "ok".to_string(),
                    RectI::new(cx - self.px(148.0), ok_y, self.px(296.0), btn),
                );
            }
            ViewState::Signin | ViewState::Busy => {
                let field_r = RectI::new(x0, row, field_w, btn);
                let arrow_r = RectI::new(x0 + field_w, row, btn, btn);
                self.rects.insert("field".to_string(), field_r);
                self.rects.insert("arrow".to_string(), arrow_r);
                if self.show_reveal_eye() {
                    let eye_w = self.px(30.0);
                    self.rects.insert(
                        "eye".to_string(),
                        RectI::new(field_r.right() - eye_w, field_r.y, eye_w, field_r.h),
                    );
                }
            }
            _ => {}
        }

        // Bottom-right controls (right-to-left: Power, Accessibility, Session, Network, Layout, Language)
        let y = h - self.px(24.0 + 48.0);
        let mut rx = w - self.px(24.0);
        let bh = self.px(48.0);

        if self.cfg.show_power && !self.power_items.is_empty() {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("power".to_string(), RectI::new(rx, y, bw, bh));
        }
        {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("a11y".to_string(), RectI::new(rx, y, bw, bh));
        }
        if !self.sessions.is_empty() {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("session".to_string(), RectI::new(rx, y, bw, bh));
        }
        if self.cfg.show_network {
            let bw = self.px(48.0);
            rx -= bw;
            self.rects.insert("network".to_string(), RectI::new(rx, y, bw, bh));
        }
        {
            let bw = self.px(52.0);
            rx -= bw;
            self.rects.insert("layout".to_string(), RectI::new(rx, y, bw, bh));
        }
        {
            let bw = self.px(64.0);
            rx -= bw;
            self.rects.insert("lang".to_string(), RectI::new(rx, y, bw, bh));
        }

        // Bottom-left user list
        if self.users_shown() {
            let total_rows = self.users.len() + usize::from(self.manual);
            let row_h = self.px(64.0);
            let row_w = self.px(280.0);
            let mut uy = h - self.px(24.0) - row_h * (total_rows as i32);
            for i in 0..self.users.len() {
                self.rects
                    .insert(format!("user:{i}"), RectI::new(self.px(24.0), uy, row_w, row_h));
                uy += row_h;
            }
            if self.manual {
                self.rects
                    .insert("user:other".to_string(), RectI::new(self.px(24.0), uy, row_w, row_h));
            }
        }

        // Open popup menu rects
        match self.open_menu {
            OpenMenu::Power => {
                if let Some(&anchor) = self.rects.get("power") {
                    let ih = self.px(40.0);
                    let mw = self.px(200.0);
                    let pad = self.px(8.0);
                    let mh = ih * (self.power_items.len() as i32) + pad * 2;
                    let mr = RectI::new(anchor.right() - mw, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("menu".to_string(), mr);
                    for (i, act) in self.power_items.iter().enumerate() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("menu:{}", act.label()), ir);
                    }
                }
            }
            OpenMenu::Layout => {
                if let Some(&anchor) = self.rects.get("layout") {
                    let ih = self.px(48.0);
                    let mw = self.px(300.0);
                    let pad = self.px(8.0);
                    let mh = ih * (self.layout_items.len() as i32) + pad * 2;
                    let mx = (anchor.right() - mw).max(self.px(12.0));
                    let mr = RectI::new(mx, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("lmenu".to_string(), mr);
                    for i in 0..self.layout_items.len() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("lmenu:{i}"), ir);
                    }
                }
            }
            OpenMenu::Language => {
                if let Some(&anchor) = self.rects.get("lang") {
                    let filtered = self.filtered_locales();
                    let vis = self.max_lang_visible_rows();
                    let max_scroll = filtered.len().saturating_sub(vis);
                    let scroll = self.lang_scroll.min(max_scroll);
                    self.lang_scroll = scroll;
                    if !filtered.is_empty() {
                        self.lang_highlight = self.lang_highlight.min(filtered.len() - 1);
                    } else {
                        self.lang_highlight = 0;
                    }

                    let row_h = self.px(34.0);
                    let hdr_h = self.px(36.0);
                    let need_scroll = filtered.len() > vis;
                    let ftr_h = if need_scroll { self.px(28.0) } else { self.px(6.0) };
                    let pad = self.px(8.0);
                    let shown = filtered.len().clamp(1, vis);
                    let mw = self.px(320.0).min(w - self.px(24.0));
                    let mh = pad + hdr_h + (shown as i32) * row_h + ftr_h;
                    let mx = (anchor.right() - mw)
                        .clamp(self.px(12.0), (w - mw - self.px(12.0)).max(self.px(12.0)));
                    let my = (anchor.y - pad - mh).max(self.px(12.0));
                    let mr = RectI::new(mx, my, mw, mh);
                    self.rects.insert("langmenu".to_string(), mr);

                    let right_pad = if need_scroll { self.px(18.0) } else { self.px(6.0) };
                    let list_top = mr.y + pad + hdr_h;
                    for (vi, meta) in filtered.iter().skip(scroll).take(vis).enumerate() {
                        let ir = RectI::new(
                            mr.x + self.px(6.0),
                            list_top + (vi as i32) * row_h,
                            mr.w - self.px(6.0) - right_pad,
                            row_h,
                        );
                        self.rects.insert(format!("lang:{}", meta.code), ir);
                    }
                    if need_scroll {
                        let track_x = mr.right() - self.px(10.0);
                        let track_y = list_top + self.px(4.0);
                        let track_w = self.px(4.0).max(3);
                        let track_h = (vis as i32 * row_h - self.px(8.0)).max(20);
                        let min_thumb = ((track_h as f32 * 0.12).round() as i32).max(12);
                        let sb = nfua_common_rs::scrollbar::VScrollbar::from_counts(
                            track_x,
                            track_y,
                            track_w,
                            track_h,
                            vis as i32,
                            filtered.len() as i32,
                            scroll as i32,
                            min_thumb,
                            self.px(14.0).max(track_w),
                        );
                        self.lang_scrollbar = sb;
                        if let Some(sb) = sb {
                            self.rects.insert(
                                "langmenu_sb".to_string(),
                                RectI::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                            );
                        }
                        let fy = mr.bottom() - ftr_h;
                        let half = mr.w / 2;
                        self.rects.insert(
                            "langmenu_up".to_string(),
                            RectI::new(mr.x + self.px(6.0), fy + self.px(2.0), half - self.px(10.0), ftr_h - self.px(6.0)),
                        );
                        self.rects.insert(
                            "langmenu_down".to_string(),
                            RectI::new(mr.x + half + self.px(4.0), fy + self.px(2.0), half - self.px(10.0), ftr_h - self.px(6.0)),
                        );
                    }
                }
            }
            OpenMenu::Session => {
                if let Some(&anchor) = self.rects.get("session") {
                    let ih = self.px(42.0);
                    let mw = self.px(260.0);
                    let pad = self.px(8.0);
                    let mh = ih * (self.sessions.len() as i32) + pad * 2;
                    let mx = (anchor.right() - mw).max(self.px(12.0));
                    let mr = RectI::new(mx, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("smenu".to_string(), mr);
                    for i in 0..self.sessions.len() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("smenu:{i}"), ir);
                    }
                }
            }
            OpenMenu::Accessibility => {
                if let Some(&anchor) = self.rects.get("a11y") {
                    let ih = self.px(40.0);
                    // Wide enough for the longest label and On/Off in this language (Ukrainian
                    // with large text needs more than the 248 px default).
                    let fs = self.font_scale();
                    let loc = self.locale_code.clone();
                    let label_w = [GreeterPhrase::HighContrast, GreeterPhrase::LargeText, GreeterPhrase::SmoothText]
                        .iter()
                        .map(|&p| text.measure_width(phrase_for(&loc, p), 15.0, fs, FontRole::UiRegular))
                        .max()
                        .unwrap_or(0);
                    let state_w = [GreeterPhrase::On, GreeterPhrase::Off]
                        .iter()
                        .map(|&p| text.measure_width(phrase_for(&loc, p), 13.0, fs, FontRole::UiRegular))
                        .max()
                        .unwrap_or(0);
                    let need = label_w + state_w + self.px(16.0 + 16.0 + 14.0 + 2.0);
                    let mw = self.px(248.0).max(need).min(w - self.px(24.0));
                    let pad = self.px(8.0);
                    let mh = ih * 3 + pad * 2;
                    let mx = (anchor.right() - mw).max(self.px(12.0));
                    let mr = RectI::new(mx, anchor.y - pad - mh, mw, mh);
                    self.rects.insert("amenu".to_string(), mr);
                    for (i, id) in ["high_contrast", "large_text", "smooth_text"].iter().enumerate() {
                        let ir = RectI::new(
                            mr.x + self.px(1.0),
                            mr.y + pad + (i as i32) * ih,
                            mw - self.px(2.0),
                            ih,
                        );
                        self.rects.insert(format!("amenu:{id}"), ir);
                    }
                }
            }
            OpenMenu::None => {}
        }
    }

    /// Hit-test window physical coordinates `(px, py)` (popups take priority over background).
    pub fn hit(&self, px: i32, py: i32) -> Option<String> {
        // 1. Open popup items first
        for (name, r) in &self.rects {
            if (name.starts_with("menu:")
                || name.starts_with("lmenu:")
                || name.starts_with("smenu:")
                || name.starts_with("amenu:")
                || name.starts_with("lang:")
                || name.starts_with("langmenu_"))
                && r.contains(px, py)
            {
                return Some(name.clone());
            }
        }
        // Popup frames swallow clicks inside their border
        for frame in ["menu", "lmenu", "langmenu", "smenu", "amenu"] {
            if let Some(r) = self.rects.get(frame) {
                if r.contains(px, py) {
                    return Some(frame.to_string());
                }
            }
        }
        // 2. Primary form controls (eye, arrow, ok) take priority over corner controls
        for key in ["eye", "arrow", "ok"] {
            if let Some(r) = self.rects.get(key) {
                if r.contains(px, py) {
                    return Some(key.to_string());
                }
            }
        }
        // 3. Corner buttons and user rows
        for (name, r) in &self.rects {
            if matches!(
                name.as_str(),
                "menu" | "lmenu" | "langmenu" | "smenu" | "amenu" | "network" | "field" | "eye" | "arrow" | "ok"
            ) {
                continue;
            }
            if r.contains(px, py) {
                return Some(name.clone());
            }
        }
        None
    }

    /// True if `(px, py)` is inside the text input area (used to set `CursorKind::Text`).
    pub fn in_text_field(&self, px: i32, py: i32) -> bool {
        if let Some(eye) = self.rects.get("eye") {
            if eye.contains(px, py) {
                return false;
            }
        }
        self.rects
            .get("field")
            .map(|r| r.contains(px, py))
            .unwrap_or(false)
    }
}

/// Cached compact background layers and circular avatars (acrylic is built lazily on first sign-in!).
pub struct GreeterAssets {
    pub picture: RgbImage,
    pub picture_is_light: bool,
    pub signin_tint: Rgb,
    signin: Option<RgbImage>,
    signin_is_light_cache: Option<bool>,
    screen_w: u32,
    screen_h: u32,
    scale: f32,
    signin_picture: bool,
    avatars: HashMap<(String, u32), AvatarBitmap>,
}

impl GreeterAssets {
    pub fn build(
        screen_w: u32,
        screen_h: u32,
        scale: f32,
        cfg: &GreeterConfig,
        gr_theme: &GreeterTheme,
    ) -> Self {
        let preset_solid = gr_theme
            .active_preset
            .as_deref()
            .and_then(themes_gallery::find_theme)
            .and_then(|p| match p.wallpaper_hint {
                WallpaperPresetHint::SolidColor(rgb) => Some(rgb),
                _ => None,
            });
        // Procedural backdrop is rendered at the output's native size (capped at 4K) and blitted
        // 1:1; a small picture stretched up shows as blocks and bands.
        let (pic_w, pic_h) = artwork::wallpaper_target_size(screen_w, screen_h);
        let pic = if !cfg.picture.is_empty() {
            RgbImage::load_wallpaper(Path::new(&cfg.picture), screen_w, screen_h)
                .or_else(|| {
                    conf::resolve_fallback_picture(gr_theme)
                        .and_then(|p| RgbImage::load_wallpaper(&p, screen_w, screen_h))
                })
                .unwrap_or_else(|| RgbImage::default_picture(pic_w, pic_h))
        } else if let Some(fb) = conf::resolve_fallback_picture(gr_theme) {
            RgbImage::load_wallpaper(&fb, screen_w, screen_h)
                .unwrap_or_else(|| RgbImage::default_picture(pic_w, pic_h))
        } else if let Some(rgb) = preset_solid {
            RgbImage::solid(64, 36, rgb)
        } else {
            RgbImage::default_picture(pic_w, pic_h)
        };
        let picture_is_light = pic.is_light();
        let signin_tint = modern_ui::mix_rgb(
            gr_theme.canvas,
            gr_theme.accent,
            if gr_theme.is_light { 0.14 } else { 0.24 },
        );
        Self {
            picture: pic,
            picture_is_light,
            signin_tint,
            signin: None,
            signin_is_light_cache: None,
            screen_w,
            screen_h,
            scale,
            signin_picture: cfg.signin_picture,
            avatars: HashMap::new(),
        }
    }

    pub fn signin_bg(&mut self) -> &RgbImage {
        if self.signin.is_none() {
            let bg = if self.signin_picture {
                self.picture
                    .acrylic_blur(self.screen_w, self.screen_h, 60.0 * self.scale)
            } else {
                RgbImage::solid(64, 36, self.signin_tint)
            };
            self.signin_is_light_cache = Some(bg.is_light());
            self.signin = Some(bg);
        }
        self.signin.as_ref().unwrap()
    }

    pub fn signin_is_light(&mut self) -> bool {
        if let Some(cached) = self.signin_is_light_cache {
            return cached;
        }
        let _ = self.signin_bg();
        self.signin_is_light_cache.unwrap_or(false)
    }

    pub fn avatar(&mut self, path: &str, size: u32) -> &AvatarBitmap {
        let key = (path.to_string(), size);
        self.avatars
            .entry(key)
            .or_insert_with(|| AvatarBitmap::load(path, size))
    }
}

/// Server-side Pixmap + compact SHM band presenter (zero flicker at full 4K, ~4 MB SHM!).
pub struct BandPresenter {
    pub surf: ShmSurface,
    pub back_pix: Pixmap,
    pub band_pix: Pixmap,
    pub width: u32,
    pub height: u32,
    pub band_h: u32,
    pub depth: u8,
}

impl BandPresenter {
    pub fn new(
        conn: &RustConnection,
        win: Window,
        depth: u8,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let band_h = BAND_HEIGHT.min(height).max(1);
        let back_pix = conn.generate_id().map_err(|e| e.to_string())?;
        let band_pix = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_pixmap(depth, back_pix, win, width as u16, height as u16)
            .map_err(|e| e.to_string())?;
        conn.create_pixmap(depth, band_pix, win, width as u16, band_h as u16)
            .map_err(|e| e.to_string())?;
        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, width, band_h);
        Ok(Self {
            surf,
            back_pix,
            band_pix,
            width,
            height,
            band_h,
            depth,
        })
    }

    /// Render the entire screen strip-by-strip into `back_pix`, then blit atomically to `win`.
    pub fn render_and_present(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        text: &mut TextEngine,
        model: &mut GreeterModel,
        assets: &mut GreeterAssets,
    ) -> Result<(), String> {
        model.recompute_rects(text);
        let mut y = 0u32;
        while y < self.height {
            let cur_h = (self.height - y).min(self.band_h);
            render_band(&mut self.surf, text, model, assets, y as i32, cur_h as i32);
            self.surf.present(conn, self.band_pix, gc, self.depth)?;
            conn.copy_area(
                self.band_pix,
                self.back_pix,
                gc,
                0,
                0,
                0,
                y as i16,
                self.width as u16,
                cur_h as u16,
            )
            .map_err(|e| e.to_string())?;
            y += cur_h;
        }
        // Single atomic VRAM-to-VRAM present -> zero flicker!
        conn.copy_area(
            self.back_pix,
            win,
            gc,
            0,
            0,
            0,
            0,
            self.width as u16,
            self.height as u16,
        )
        .map_err(|e| e.to_string())?;
        // Each band's SHM upload already waited for the server; no extra round trip here.
        conn.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Re-render only physical rows `[y0, y1)` (an input-field edit) and present just that
    /// strip: one ~100-row strip instead of every band of a 4K frame per keystroke.
    #[allow(clippy::too_many_arguments)]
    pub fn render_rows_and_present(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        text: &mut TextEngine,
        model: &mut GreeterModel,
        assets: &mut GreeterAssets,
        rows: (i32, i32),
    ) -> Result<(), String> {
        model.recompute_rects(text);
        let y0 = rows.0.clamp(0, self.height as i32);
        let y1 = rows.1.clamp(y0, self.height as i32);
        let mut y = y0;
        while y < y1 {
            let cur_h = (y1 - y).min(self.band_h as i32);
            render_band(&mut self.surf, text, model, assets, y, cur_h);
            self.surf.present(conn, self.band_pix, gc, self.depth)?;
            conn.copy_area(
                self.band_pix,
                self.back_pix,
                gc,
                0,
                0,
                0,
                y as i16,
                self.width as u16,
                cur_h as u16,
            )
            .map_err(|e| e.to_string())?;
            y += cur_h;
        }
        if y1 > y0 {
            conn.copy_area(
                self.back_pix,
                win,
                gc,
                0,
                y0 as i16,
                0,
                y0 as i16,
                self.width as u16,
                (y1 - y0) as u16,
            )
            .map_err(|e| e.to_string())?;
        }
        conn.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Render only the backdrop picture (no clock, no sign-in controls) for secondary monitors.
    pub fn render_backdrop_only(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        assets: &GreeterAssets,
        high_contrast: bool,
    ) -> Result<(), String> {
        let mut y = 0u32;
        while y < self.height {
            let cur_h = (self.height - y).min(self.band_h);
            if high_contrast {
                self.surf.clear((0, 0, 0));
            } else {
                assets.picture.blit_band_bgra(
                    &mut self.surf,
                    self.width,
                    self.height,
                    y as i32,
                    cur_h as i32,
                    0,
                    self.height as i32,
                );
            }
            self.surf.present(conn, self.band_pix, gc, self.depth)?;
            conn.copy_area(
                self.band_pix,
                self.back_pix,
                gc,
                0,
                0,
                0,
                y as i16,
                self.width as u16,
                cur_h as u16,
            )
            .map_err(|e| e.to_string())?;
            y += cur_h;
        }
        conn.copy_area(
            self.back_pix,
            win,
            gc,
            0,
            0,
            0,
            0,
            self.width as u16,
            self.height as u16,
        )
        .map_err(|e| e.to_string())?;
        conn.sync().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Resize the offscreen pixmaps and SHM band surface when moving between monitors of different sizes.
    pub fn resize(
        &mut self,
        conn: &RustConnection,
        win: Window,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        let next = Self::new(conn, win, self.depth, width, height)?;
        self.release(conn);
        *self = next;
        Ok(())
    }

    /// Fast expose repaint directly from `back_pix` (0.05 ms, zero re-rendering).
    pub fn repaint_expose(
        &self,
        conn: &RustConnection,
        win: Window,
        gc: Gcontext,
        rect: (i16, i16, u16, u16),
    ) {
        let (x, y, w, h) = rect;
        let _ = conn.copy_area(self.back_pix, win, gc, x, y, x, y, w, h);
        let _ = conn.flush();
    }

    /// Render full-resolution PNG via banded SHM pass and encode with `image::codecs::png::PngEncoder`.
    pub fn save_png_banded(
        &mut self,
        path: &Path,
        text: &mut TextEngine,
        model: &mut GreeterModel,
        assets: &mut GreeterAssets,
    ) -> Result<(), String> {
        model.recompute_rects(text);
        let mut rgb = vec![0u8; (self.width as usize) * (self.height as usize) * 3];
        let stride_src = (self.width as usize) * 4;
        let stride_dst = (self.width as usize) * 3;
        let mut y = 0u32;
        while y < self.height {
            let cur_h = (self.height - y).min(self.band_h);
            render_band(&mut self.surf, text, model, assets, y as i32, cur_h as i32);
            let src = self.surf.pixels();
            for r in 0..cur_h as usize {
                let srow = &src[r * stride_src..(r + 1) * stride_src];
                let dy = (y as usize) + r;
                let drow = &mut rgb[dy * stride_dst..(dy + 1) * stride_dst];
                for (s, d) in srow.as_chunks::<4>().0.iter().zip(drow.as_chunks_mut::<3>().0.iter_mut()) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                }
            }
            y += cur_h;
        }
        let file = File::create(path).map_err(|e| e.to_string())?;
        let enc = PngEncoder::new(BufWriter::new(file));
        enc.write_image(&rgb, self.width, self.height, ExtendedColorType::Rgb8)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn release(&mut self, conn: &RustConnection) {
        self.surf.release(conn);
        let _ = conn.free_pixmap(self.back_pix);
        let _ = conn.free_pixmap(self.band_pix);
    }
}

// ---------------------------------------------------------------------------
// Band rendering implementation
// ---------------------------------------------------------------------------

#[inline]
fn band_radius(model: &GreeterModel, logical_px: f32) -> i32 {
    if model.theme.rounded && !model.high_contrast {
        model.px(logical_px).max(2)
    } else {
        0
    }
}

#[inline]
fn band_fill_box(
    surf: &mut ShmSurface,
    r: RectI,
    band_y: i32,
    radius: i32,
    col: Rgb,
    alpha_01: f32,
) {
    let ly = r.y - band_y;
    if radius > 0 {
        modern_ui::fill_rounded_rect_alpha(surf, r.x, ly, r.w, r.h, radius, col, alpha_01);
    } else {
        let a = (alpha_01.clamp(0.0, 1.0) * 255.0).round() as u8;
        surf.blend_rect(r.x, ly, r.w, r.h, col, a);
    }
}

#[inline]
fn band_stroke_box(
    surf: &mut ShmSurface,
    r: RectI,
    band_y: i32,
    radius: i32,
    thick: i32,
    col: Rgb,
) {
    let ly = r.y - band_y;
    if radius > 0 {
        modern_ui::stroke_rounded_rect(surf, r.x, ly, r.w, r.h, radius, thick, col);
    } else {
        surf.stroke_rect(r.x, ly, r.w, r.h, thick, col);
    }
}

pub fn render_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &mut GreeterAssets,
    band_y: i32,
    cur_h: i32,
) {
    let w = model.width;
    let h = model.height;
    let e = model.slide.clamp(0.0, 1.0);

    // Ensure TextEngine mode matches config
    text.set_mode(if model.cfg.smooth_text {
        TextMode::Smooth
    } else {
        TextMode::HardPixel
    });

    // 1. Sign-in layer (blurred acrylic + controls) whenever slide > 0
    if e > 0.0 {
        if model.high_contrast {
            surf.clear((0, 0, 0));
        } else {
            assets
                .signin_bg()
                .blit_band_bgra(surf, w, h, band_y, cur_h, 0, h as i32);
        }
        let op = ((e * 1.3).min(1.0) * 255.0).round() as u8;
        paint_signin_band(surf, text, model, assets, band_y, op);
    }

    // 2. Clock curtain layer whenever slide < 1 (translates upward by -round(e * h))
    if e < 1.0 {
        let y_shift = -((e * (h as f32)).round() as i32);
        let curtain_bottom = (h as i32) + y_shift;
        if band_y < curtain_bottom {
            if model.high_contrast {
                surf.fill_rect(0, 0, w as i32, (curtain_bottom - band_y).min(cur_h), (0, 0, 0));
            } else {
                assets.picture.blit_band_bgra(
                    surf,
                    w,
                    h,
                    band_y,
                    cur_h,
                    y_shift,
                    curtain_bottom,
                );
            }
            paint_lock_curtain_band(surf, text, model, assets, band_y, y_shift);
        }
    }

    // 3. Canonical strict 90-degree sharp 3x3 NFUA emblem + subtle wordmark (top-left)
    paint_nfua_brand_band(surf, text, model, assets, band_y);
}

fn paint_nfua_brand_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &mut GreeterAssets,
    band_y: i32,
) {
    let lx = model.px(28.0);
    let ly = model.px(24.0);
    let lsz = model.px(26.0);
    if ly + lsz + model.px(8.0) < band_y || ly > band_y + surf.height() as i32 {
        return;
    }
    // NFUA 3x3 Logo Rule #1: strictly use `dialogs::draw_nfua_logo_3x3` (90-deg sharp corners, rx=0!)
    dialogs::draw_nfua_logo_3x3(surf, lx, ly - band_y, lsz);
    let fs = 14.0;
    let (asc, desc, _) = text.line_metrics(fs, model.font_scale(), FontRole::UiBold);
    let text_base = ly + (lsz + asc - desc) / 2;
    let light_bg = if model.high_contrast {
        false
    } else if model.slide < 0.5 {
        assets.picture_is_light
    } else {
        assets.signin_is_light()
    };
    let word_col = if model.high_contrast {
        (255, 255, 255)
    } else if light_bg {
        theme::ensure_visible_on_bg(model.theme.accent, (245, 240, 232), 3.5)
    } else {
        theme::ensure_visible_on_bg(model.theme.accent, (12, 16, 28), 3.5)
    };
    draw_shadow_text(
        surf,
        text,
        lx + lsz + model.px(10.0),
        text_base - band_y,
        model.width as i32,
        "NFUA OS",
        fs,
        model.font_scale(),
        FontRole::UiBold,
        word_col,
        model.scale,
        light_bg,
    );
}

fn paint_lock_curtain_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &GreeterAssets,
    band_y: i32,
    y_shift: i32,
) {
    let w = model.width as i32;
    let h = model.height as i32;
    let bh = surf.height() as i32;
    let bottom_zone_top = h - model.px(320.0) + y_shift;
    let bottom_zone_bot = h + y_shift;
    if bottom_zone_bot <= band_y || bottom_zone_top >= band_y + bh {
        return;
    }
    let light_bg = !model.high_contrast && assets.picture_is_light;
    let ink = if light_bg { (20, 22, 28) } else { (255, 255, 255) };
    let (time_str, ampm, date_str) =
        format_clock_date_for(&model.locale_code, model.cfg.clock_24h, model.fixed_time);

    let left = model.px(48.0);
    let fscale = model.font_scale();
    let date_base = h - model.px(98.0) + y_shift;
    let (d_asc, _, _) = text.line_metrics(40.0, fscale, FontRole::UiRegular);
    let time_base = if model.cfg.show_date {
        date_base - d_asc - model.px(12.0)
    } else {
        date_base
    };

    // Draw date
    if model.cfg.show_date {
        draw_shadow_text(
            surf,
            text,
            left + model.px(4.0),
            date_base - band_y,
            w,
            &date_str,
            40.0,
            fscale,
            FontRole::UiRegular,
            ink,
            model.scale,
            light_bg,
        );
    }

    // Draw huge crisp time
    let tw = draw_shadow_text(
        surf,
        text,
        left,
        time_base - band_y,
        w,
        &time_str,
        120.0,
        fscale,
        FontRole::UiRegular,
        ink,
        model.scale,
        light_bg,
    );

    if let Some(ap) = ampm {
        draw_shadow_text(
            surf,
            text,
            left + tw + model.px(10.0),
            time_base - band_y,
            w,
            ap,
            40.0,
            fscale,
            FontRole::UiRegular,
            ink,
            model.scale,
            light_bg,
        );
    }

    if model.cfg.show_network {
        let bx = w - model.px(24.0 + 48.0);
        let by = h - model.px(24.0 + 48.0) + y_shift;
        let r = RectI::new(bx, by, model.px(48.0), model.px(48.0));
        artwork::draw_network_glyph_col(
            surf,
            r.cx(),
            r.cy(),
            model.scale,
            model.net_up,
            band_y,
            ink,
            255,
        );
    }
}

fn paint_signin_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &mut GreeterAssets,
    band_y: i32,
    opacity: u8,
) {
    let w = model.width as i32;
    let h = model.height as i32;
    let cx = w / 2;
    let fscale = model.font_scale();
    let light_bg = !model.high_contrast && assets.signin_is_light();
    let ink = if light_bg { (20, 22, 28) } else { (255, 255, 255) };

    let (u_key, raw_disp_name, avatar_path) = model.current_user();
    let disp_name = if u_key.is_empty() && raw_disp_name == "Other user" {
        phrase_for(&model.locale_code, GreeterPhrase::OtherUser)
    } else {
        raw_disp_name
    };
    let av_sz = model.px(192.0) as u32;
    let top = h / 2 - model.px(192.0 + 24.0 + 52.0 + 32.0 + 32.0) / 2 - model.px(24.0);
    let av_x = cx - (av_sz as i32) / 2;
    let bh = surf.height() as i32;
    if top < band_y + bh && top + (av_sz as i32) > band_y {
        let av = assets.avatar(avatar_path, av_sz);
        av.blit_band(surf, av_x, top, band_y, opacity);
    }

    // Username centered below avatar
    let name_top = top + (av_sz as i32) + model.px(18.0);
    if name_top < band_y + bh && name_top + model.px(64.0) > band_y {
        let (na, nd, _) = text.line_metrics(40.0, fscale, FontRole::UiRegular);
        let nw = text.measure_width(disp_name, 40.0, fscale, FontRole::UiRegular);
        let name_base = name_top + (model.px(56.0) + na - nd) / 2;
        surf.draw_text(
            text,
            cx - nw / 2,
            name_base - band_y,
            w,
            disp_name,
            40.0,
            fscale,
            FontRole::UiRegular,
            ink,
        );
    }

    let row = name_top + model.px(56.0) + model.px(28.0);
    let field_w = model.px(264.0);
    let btn = model.px(32.0);
    let x0 = cx - (field_w + btn) / 2;

    // Band-cull central interactive region (row - 16 .. row + 260)
    if row - model.px(16.0) < band_y + bh && row + model.px(260.0) > band_y {
        match model.state {
            ViewState::Wrong | ViewState::Notice => {
                let msg = model.notice_text();
                paint_notice_band(surf, text, model, cx, row, msg, band_y, opacity, ink);
            }
            ViewState::Welcome | ViewState::Bye => {
                let label = if model.state == ViewState::Welcome {
                    phrase_for(&model.locale_code, GreeterPhrase::Welcome)
                } else {
                    model.bye_text.as_str()
                };
                let (wa, wd, _) = text.line_metrics(28.0, fscale, FontRole::UiRegular);
                let lw = text.measure_width(label, 28.0, fscale, FontRole::UiRegular);
                let base = row - model.px(6.0) + (model.px(44.0) + wa - wd) / 2;
                surf.draw_text(
                    text,
                    cx - lw / 2,
                    base - band_y,
                    w,
                    label,
                    28.0,
                    fscale,
                    FontRole::UiRegular,
                    ink,
                );
            }
            _ => {
                let field = RectI::new(x0, row, field_w, btn);
                let arrow = RectI::new(x0 + field_w, row, btn, btn);
                paint_field_band(surf, text, model, field, arrow, band_y, opacity);
                if !model.message.is_empty() {
                    let lines = wrap_text(text, &model.message, 15.0, fscale, w - model.px(96.0));
                    let (ma, _, mlh) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
                    let mut ly = row + btn + model.px(36.0) + ma;
                    for ln in lines.iter().take(4) {
                        let lw = text.measure_width(ln, 15.0, fscale, FontRole::UiRegular);
                        surf.draw_text(
                            text,
                            cx - lw / 2,
                            ly - band_y,
                            w - model.px(48.0),
                            ln,
                            15.0,
                            fscale,
                            FontRole::UiRegular,
                            ink,
                        );
                        ly += mlh.max(model.px(22.0));
                    }
                }
            }
        }
    }

    // Bottom-right controls: Power, Accessibility, Session, Network, Layout, Language
    paint_bottom_right_band(surf, text, model, band_y, opacity, ink, light_bg);

    // Bottom-left user switcher
    if model.users_shown() {
        paint_users_band(surf, text, model, assets, band_y, opacity, ink, light_bg);
    }

    // Active popup menu (drawn last so it floats cleanly above all controls)
    match model.open_menu {
        OpenMenu::Power => paint_power_menu_band(surf, text, model, band_y),
        OpenMenu::Layout => paint_layout_menu_band(surf, text, model, band_y),
        OpenMenu::Language => paint_language_menu_band(surf, text, model, band_y),
        OpenMenu::Session => paint_session_menu_band(surf, text, model, band_y),
        OpenMenu::Accessibility => paint_a11y_menu_band(surf, text, model, band_y),
        OpenMenu::None => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_field_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    field: RectI,
    arrow: RectI,
    band_y: i32,
    opacity: u8,
) {
    let busy = model.state == ViewState::Busy;
    let fscale = model.font_scale();
    let fy = field.y - band_y;
    let rad = band_radius(model, 8.0);
    let op_01 = opacity as f32 / 255.0;

    let (ink, placeholder_col, eye_col, arrow_glyph_col) = if model.high_contrast {
        surf.fill_rect(field.x, fy, field.w, field.h, (0, 0, 0));
        surf.stroke_rect(field.x, fy, field.w, field.h, model.px(2.0).max(2), (255, 255, 255));
        let bg = if model.hover.as_deref() == Some("arrow") {
            model.theme.accent
        } else {
            (32, 32, 32)
        };
        surf.fill_rect(arrow.x, fy, arrow.w, arrow.h, bg);
        surf.stroke_rect(arrow.x, fy, arrow.w, arrow.h, model.px(2.0).max(2), (255, 255, 255));
        (
            (255, 255, 255),
            (200, 200, 200),
            if model.revealed_text.is_some() {
                model.theme.accent
            } else {
                (255, 255, 0)
            },
            if model.hover.as_deref() == Some("arrow") {
                model.theme.accent_ink
            } else {
                (255, 255, 255)
            },
        )
    } else {
        let field_bg = model.theme.card2;
        let fa = if busy { 0.65 } else { 0.94 } * op_01;
        band_fill_box(surf, field, band_y, rad, field_bg, fa);
        let active_field = model.dots > 0 || !model.text.is_empty() || model.hover.as_deref() == Some("field");
        let bdr_col = if active_field {
            model.theme.accent
        } else {
            model.theme.border_strong
        };
        band_stroke_box(surf, field, band_y, rad, model.px(1.0).max(1), bdr_col);

        let arr_hot = matches!(model.hover.as_deref(), Some("arrow"))
            || matches!(model.pressed.as_deref(), Some("arrow"));
        let arr_bg = if arr_hot {
            model.theme.accent
        } else {
            modern_ui::mix_rgb(model.theme.card, model.theme.accent, 0.28)
        };
        let aa = if model.pressed.as_deref() == Some("arrow") {
            1.0
        } else if arr_hot {
            0.94
        } else {
            0.86
        } * op_01;
        band_fill_box(surf, arrow, band_y, rad, arr_bg, aa);
        band_stroke_box(surf, arrow, band_y, rad, model.px(1.0).max(1), bdr_col);

        let fg = theme::ensure_visible_on_bg(model.theme.text, field_bg, 4.5);
        let ph = theme::ensure_visible_on_bg(model.theme.muted, field_bg, 3.2);
        let ec = if model.revealed_text.is_some() {
            theme::ensure_visible_on_bg(model.theme.accent, field_bg, 3.0)
        } else {
            ph
        };
        let ag = if arr_hot {
            model.theme.accent_ink
        } else {
            theme::contrast_ink(arr_bg)
        };
        (fg, ph, ec, ag)
    };
    artwork::draw_submit_arrow_col(surf, arrow.cx(), arrow.cy(), model.scale, band_y, arrow_glyph_col, opacity);

    // Reveal-eye button inside right edge of password field
    let show_eye = model.show_reveal_eye();
    let right_margin = if show_eye { model.px(32.0) } else { model.px(10.0) };
    if show_eye {
        if let Some(&er) = model.rects.get("eye") {
            if model.hover.as_deref() == Some("eye") {
                let ha = if model.pressed.as_deref() == Some("eye") {
                    0.20
                } else {
                    0.12
                };
                band_fill_box(surf, er, band_y, rad.min(er.h / 2), model.theme.hover, ha);
            }
            artwork::draw_reveal_eye(
                surf,
                er.cx(),
                er.cy(),
                model.scale,
                model.revealed_text.is_some(),
                band_y,
                eye_col,
                opacity,
            );
        }
    }

    let pad = model.px(10.0);
    let (pa, pd, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let text_base = field.y + (field.h + pa - pd) / 2;
    let avail_w = (field.w - pad - right_margin).max(16);

    let has_content = (model.secret && model.dots > 0) || (!model.secret && !model.text.is_empty());
    let selected = model.select_all && has_content;
    let sel_bg = model.theme.selection;
    let sel_ink = if selected {
        theme::contrast_ink(sel_bg)
    } else {
        ink
    };
    let sel_h = model.px(22.0).min(field.h);
    let sel_y = field.y + (field.h - sel_h) / 2 - band_y;

    let caret_x: i32;
    if model.secret && model.dots > 0 {
        if let Some(ref plain) = model.revealed_text {
            let tw = draw_elided_field_text(
                surf,
                text,
                plain,
                field.x + pad,
                text_base - band_y,
                avail_w,
                15.0,
                fscale,
                selected,
                sel_y,
                sel_h,
                sel_bg,
                sel_ink,
            );
            caret_x = field.x + pad + tw + model.px(1.0);
        } else {
            // Integer dot size and pitch so every dot lands on the same pixel phase at fractional
            // scales (a 12.5 px pitch at 125 % made alternate dots look different).
            let d = model.px(7.0).max(3);
            let pitch = model.px(10.0).max(d + 1);
            let max_dots = (avail_w / pitch).max(1) as usize;
            let n = model.dots.min(max_dots);
            let cy = field.cy();
            if selected {
                surf.fill_rect(field.x + pad - model.px(1.0), sel_y, n as i32 * pitch, sel_h, sel_bg);
            }
            for i in 0..n {
                let left = field.x + pad + i as i32 * pitch;
                let dcx = left as f32 + d as f32 * 0.5;
                artwork::draw_aa_circle(surf, dcx, cy, d as f32 * 0.5, band_y, sel_ink, opacity);
            }
            caret_x = field.x + pad + n as i32 * pitch + model.px(1.0);
        }
    } else if !model.secret && !model.text.is_empty() {
        let tw = draw_elided_field_text(
            surf,
            text,
            &model.text,
            field.x + pad,
            text_base - band_y,
            avail_w,
            15.0,
            fscale,
            selected,
            sel_y,
            sel_h,
            sel_bg,
            sel_ink,
        );
        caret_x = field.x + pad + tw + model.px(1.0);
    } else {
        surf.draw_text(
            text,
            field.x + pad,
            text_base - band_y,
            field.right() - pad,
            &model.prompt,
            15.0,
            fscale,
            FontRole::UiRegular,
            placeholder_col,
        );
        caret_x = field.x + pad;
    }

    // Crisp caret
    if !busy {
        let cw = model.scale.round().max(1.0) as i32;
        let ch = model.px(18.0);
        let cy0 = field.y + (field.h - ch) / 2;
        surf.fill_rect(caret_x, cy0 - band_y, cw, ch, ink);
    }

    // Caps Lock warning tooltip below field (exact 1:1 with lockui.py::paint_tooltip)
    if model.caps && model.secret {
        paint_tooltip_band(
            surf,
            text,
            model,
            field.x,
            field.bottom() + model.px(6.0),
            phrase_for(&model.locale_code, GreeterPhrase::CapsLockOn),
            band_y,
        );
    }
}

fn paint_tooltip_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    x: i32,
    y: i32,
    label: &str,
    band_y: i32,
) {
    let fscale = model.font_scale();
    let (asc, desc, lh) = text.line_metrics(12.0, fscale, FontRole::UiRegular);
    let tw = text.measure_width(label, 12.0, fscale, FontRole::UiRegular);
    let pad_x = model.px(8.0);
    let pad_y = model.px(5.0);
    let rw = tw + pad_x * 2;
    let rh = lh + pad_y * 2;
    let tr = RectI::new(x, y, rw, rh);
    let rad = band_radius(model, 6.0);
    let bdr = model.px(1.0).max(1);
    let (bg, border, fg) = if model.high_contrast {
        ((0, 0, 0), (255, 255, 0), (255, 255, 255))
    } else {
        (model.theme.card2, model.theme.border_strong, model.theme.text)
    };
    band_fill_box(surf, tr, band_y, rad, bg, 0.96);
    band_stroke_box(surf, tr, band_y, rad, bdr, border);
    let base = y + (rh + asc - desc) / 2;
    surf.draw_text(
        text,
        x + pad_x,
        base - band_y,
        x + rw,
        label,
        12.0,
        fscale,
        FontRole::UiRegular,
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_notice_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    cx: i32,
    row: i32,
    msg: &str,
    band_y: i32,
    opacity: u8,
    ink: Rgb,
) {
    let w = model.width as i32;
    let fscale = model.font_scale();
    let lines = wrap_text(text, msg, 15.0, fscale, w - model.px(96.0));
    let (ma, md, mlh) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let step = mlh.max(model.px(22.0));
    let mut ly = row - model.px(8.0) + ma;
    for ln in &lines {
        let lw = text.measure_width(ln, 15.0, fscale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx - lw / 2,
            ly - band_y,
            w - model.px(48.0),
            ln,
            15.0,
            fscale,
            FontRole::UiRegular,
            ink,
        );
        ly += step;
    }
    if let Some(&b) = model.rects.get("ok") {
        let op_01 = opacity as f32 / 255.0;
        let hovered = model.hover.as_deref() == Some("ok");
        let pressed = model.pressed.as_deref() == Some("ok");
        let rad = band_radius(model, 8.0);
        let (btn_bg, btn_border, btn_fg) = if model.high_contrast {
            (
                if pressed || hovered { model.theme.accent } else { (0, 0, 0) },
                (255, 255, 255),
                if pressed || hovered { model.theme.accent_ink } else { (255, 255, 255) },
            )
        } else if pressed {
            (model.theme.accent, model.theme.accent, model.theme.accent_ink)
        } else if hovered {
            (model.theme.hover, model.theme.accent, model.theme.text)
        } else {
            (model.theme.card2, model.theme.border_strong, model.theme.text)
        };
        band_fill_box(surf, b, band_y, rad, btn_bg, (0.94 * op_01).clamp(0.0, 1.0));
        band_stroke_box(surf, b, band_y, rad, model.px(2.0).max(2), btn_border);
        let ok_str = i18n::t_for(&model.locale_code, MsgKey::Ok);
        let ow = text.measure_width(ok_str, 15.0, fscale, FontRole::UiRegular);
        let base = b.y + (b.h + ma - md) / 2;
        surf.draw_text(
            text,
            b.x + (b.w - ow) / 2,
            base - band_y,
            b.right(),
            ok_str,
            15.0,
            fscale,
            FontRole::UiRegular,
            btn_fg,
        );
    }
}

fn paint_bottom_right_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
    opacity: u8,
    ink: Rgb,
    light_bg: bool,
) {
    let h = model.height as i32;
    let bh = surf.height() as i32;
    if h - model.px(80.0) >= band_y + bh {
        return;
    }
    let fscale = model.font_scale();
    let rad = band_radius(model, 8.0);
    let hover_bg = if model.high_contrast || !light_bg {
        (255, 255, 255)
    } else {
        (24, 28, 38)
    };

    let hover_tile = |surf: &mut ShmSurface, r: RectI, name: &str, active: bool| {
        if active || model.hover.as_deref() == Some(name) {
            let a = if model.pressed.as_deref() == Some(name) {
                0.24
            } else if active {
                0.18
            } else {
                0.15
            };
            band_fill_box(surf, r, band_y, rad, hover_bg, a);
        }
    };

    if let Some(&r) = model.rects.get("power") {
        hover_tile(surf, r, "power", model.open_menu == OpenMenu::Power);
        artwork::draw_power_glyph_col(surf, r.cx(), r.cy(), model.scale, band_y, ink, opacity);
    }
    if let Some(&r) = model.rects.get("a11y") {
        hover_tile(surf, r, "a11y", model.open_menu == OpenMenu::Accessibility);
        artwork::draw_accessibility_glyph_col(surf, r.cx(), r.cy(), model.scale, band_y, ink, opacity);
    }
    if let Some(&r) = model.rects.get("session") {
        hover_tile(surf, r, "session", model.open_menu == OpenMenu::Session);
        artwork::draw_session_glyph_col(surf, r.cx(), r.cy(), model.scale, band_y, ink, opacity);
    }
    if let Some(&r) = model.rects.get("network") {
        artwork::draw_network_glyph_col(surf, r.cx(), r.cy(), model.scale, model.net_up, band_y, ink, opacity);
    }
    if let Some(&r) = model.rects.get("layout") {
        hover_tile(surf, r, "layout", model.open_menu == OpenMenu::Layout);
        let (la, ld, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
        let lw = text.measure_width(&model.layout_label, 15.0, fscale, FontRole::UiRegular);
        let base = r.y + (r.h + la - ld) / 2;
        surf.draw_text(
            text,
            r.x + (r.w - lw) / 2,
            base - band_y,
            r.right(),
            &model.layout_label,
            15.0,
            fscale,
            FontRole::UiRegular,
            ink,
        );
    }
    if let Some(&r) = model.rects.get("lang") {
        let open = model.open_menu == OpenMenu::Language;
        hover_tile(surf, r, "lang", open);
        let g_col = if open && !model.high_contrast {
            theme::ensure_visible_on_bg(
                model.theme.accent,
                if light_bg { (240, 236, 228) } else { (18, 22, 34) },
                3.0,
            )
        } else {
            ink
        };
        artwork::draw_globe_glyph(
            surf,
            r.x as f32 + model.pxf(17.0),
            r.cy(),
            model.scale * 0.9,
            band_y,
            g_col,
            opacity,
        );
        let badge = model.lang_badge();
        let (la, ld, _) = text.line_metrics(12.5, fscale, FontRole::UiBold);
        let lw = text.measure_width(&badge, 12.5, fscale, FontRole::UiBold);
        let right_zone_x = r.x + model.px(28.0);
        let right_zone_w = (r.right() - right_zone_x).max(1);
        let tx = right_zone_x + (right_zone_w - lw).max(0) / 2;
        let base = r.y + (r.h + la - ld) / 2;
        surf.draw_text(
            text,
            tx,
            base - band_y,
            r.right() - model.px(2.0),
            &badge,
            12.5,
            fscale,
            FontRole::UiBold,
            ink,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_users_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    assets: &mut GreeterAssets,
    band_y: i32,
    opacity: u8,
    ink: Rgb,
    light_bg: bool,
) {
    let fscale = model.font_scale();
    let av_sz = model.px(48.0) as u32;
    let (a15, d15, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let (a12, d12, _) = text.line_metrics(12.0, fscale, FontRole::UiRegular);
    let rad = band_radius(model, 8.0);
    let hover_bg = if model.high_contrast || !light_bg {
        (255, 255, 255)
    } else {
        (24, 28, 38)
    };

    let mut rows: Vec<(String, String, String, bool)> = model
        .users
        .iter()
        .enumerate()
        .map(|(i, u)| {
            let label = if u.display_name.is_empty() {
                u.name.clone()
            } else {
                u.display_name.clone()
            };
            (format!("user:{i}"), u.image.clone(), label, u.logged_in)
        })
        .collect();
    if model.manual {
        rows.push((
            "user:other".to_string(),
            String::new(),
            phrase_for(&model.locale_code, GreeterPhrase::OtherUser).to_string(),
            false,
        ));
    }

    let selected_key = if model.sel >= 0 {
        format!("user:{}", model.sel)
    } else {
        "user:other".to_string()
    };

    for (key, img, label, signed_in) in rows {
        let Some(&r) = model.rects.get(&key) else {
            continue;
        };
        if r.bottom() < band_y || r.y > band_y + surf.height() as i32 {
            continue;
        }
        let is_selected = key == selected_key;
        if is_selected {
            let tile_bg = if model.high_contrast {
                (255, 255, 255)
            } else {
                model.theme.card2
            };
            let tile_a = if model.high_contrast { 0.20 } else { 0.80 };
            band_fill_box(surf, r, band_y, rad, tile_bg, tile_a);
            if !model.high_contrast {
                let bar = RectI::new(
                    r.x,
                    r.y + model.px(10.0),
                    model.px(4.0).max(2),
                    r.h - model.px(20.0),
                );
                let bar_rad = if model.theme.rounded { bar.w / 2 } else { 0 };
                band_fill_box(surf, bar, band_y, bar_rad, model.theme.accent, 1.0);
            }
        } else if model.hover.as_deref() == Some(key.as_str()) {
            let a = if model.pressed.as_deref() == Some(key.as_str()) {
                0.24
            } else {
                0.15
            };
            band_fill_box(surf, r, band_y, rad, hover_bg, a);
        }
        {
            let av = assets.avatar(&img, av_sz);
            av.blit_band(surf, r.x + model.px(12.0), r.y + model.px(8.0), band_y, opacity);
        }
        let row_ink = if is_selected && !model.high_contrast {
            model.theme.text
        } else {
            ink
        };
        let row_muted = if is_selected && !model.high_contrast {
            model.theme.muted
        } else {
            ink
        };
        let tx = r.x + model.px(70.0);
        let clip_x = r.right() - model.px(8.0);
        if signed_in {
            let base1 = r.y + (r.h - model.px(18.0) + a15 - d15) / 2;
            surf.draw_text(
                text,
                tx,
                base1 - band_y,
                clip_x,
                &label,
                15.0,
                fscale,
                FontRole::UiRegular,
                row_ink,
            );
            let base2 = r.y + model.px(22.0) + (r.h - model.px(22.0) + a12 - d12) / 2;
            surf.draw_text(
                text,
                tx,
                base2 - band_y,
                clip_x,
                phrase_for(&model.locale_code, GreeterPhrase::SignedIn),
                12.0,
                fscale,
                FontRole::UiRegular,
                row_muted,
            );
        } else {
            let base = r.y + (r.h + a15 - d15) / 2;
            surf.draw_text(
                text,
                tx,
                base - band_y,
                clip_x,
                &label,
                15.0,
                fscale,
                FontRole::UiRegular,
                row_ink,
            );
        }
    }
}

fn paint_popup_frame(surf: &mut ShmSurface, model: &GreeterModel, r: RectI, band_y: i32) {
    let rad = band_radius(model, 10.0);
    let bdr = model.scale.round().max(1.0) as i32;
    let (bg, border) = if model.high_contrast {
        ((0, 0, 0), (255, 255, 0))
    } else {
        (model.theme.card, model.theme.border_strong)
    };
    band_fill_box(surf, r, band_y, rad, bg, 0.96);
    band_stroke_box(surf, r, band_y, rad, bdr, border);
}

fn paint_power_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("menu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, model, mr, band_y);
    let fscale = model.font_scale();
    let (a, d, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let item_rad = band_radius(model, 6.0);
    let (fg, hover_bg) = if model.high_contrast {
        ((255, 255, 255), (48, 48, 48))
    } else {
        (model.theme.text, model.theme.hover)
    };
    for act in &model.power_items {
        let key = format!("menu:{}", act.label());
        let Some(&ir) = model.rects.get(&key) else {
            continue;
        };
        if model.hover.as_deref() == Some(key.as_str()) {
            let hr = RectI::new(ir.x + model.px(4.0), ir.y, ir.w - model.px(8.0), ir.h);
            band_fill_box(surf, hr, band_y, item_rad, hover_bg, 0.95);
        }
        let base = ir.y + (ir.h + a - d) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base - band_y,
            ir.right() - model.px(8.0),
            power_action_label(&model.locale_code, *act),
            15.0,
            fscale,
            FontRole::UiRegular,
            fg,
        );
    }
}

fn paint_layout_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("lmenu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, model, mr, band_y);
    let fscale = model.font_scale();
    let (ab, db, _) = text.line_metrics(15.0, fscale, FontRole::UiBold);
    let (ar, dr, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let item_rad = band_radius(model, 6.0);
    let (fg, hover_bg, active_bg) = if model.high_contrast {
        ((255, 255, 255), (48, 48, 48), (30, 30, 30))
    } else {
        (model.theme.text, model.theme.hover, model.theme.card2)
    };
    for (i, (short, long_name)) in model.layout_items.iter().enumerate() {
        let key = format!("lmenu:{i}");
        let Some(&ir) = model.rects.get(&key) else {
            continue;
        };
        let hr = RectI::new(ir.x + model.px(4.0), ir.y, ir.w - model.px(8.0), ir.h);
        if i == model.layout_index {
            band_fill_box(surf, hr, band_y, item_rad, active_bg, 0.90);
            let bar = RectI::new(
                ir.x + model.px(4.0),
                ir.y + model.px(8.0),
                model.px(3.0).max(2),
                ir.h - model.px(16.0),
            );
            band_fill_box(surf, bar, band_y, 0, model.theme.accent, 1.0);
        }
        if model.hover.as_deref() == Some(key.as_str()) {
            band_fill_box(surf, hr, band_y, item_rad, hover_bg, 0.90);
        }
        let base_b = ir.y + (ir.h + ab - db) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base_b - band_y,
            ir.x + model.px(70.0),
            short,
            15.0,
            fscale,
            FontRole::UiBold,
            fg,
        );
        let base_r = ir.y + (ir.h + ar - dr) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(76.0),
            base_r - band_y,
            ir.right() - model.px(8.0),
            long_name,
            15.0,
            fscale,
            FontRole::UiRegular,
            fg,
        );
    }
}

fn paint_language_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("langmenu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, model, mr, band_y);
    let fscale = model.font_scale();
    let pad = model.px(8.0);
    let hdr_h = model.px(36.0);
    let (fg, muted, hover_bg, active_bg) = if model.high_contrast {
        ((255, 255, 255), (200, 200, 200), (48, 48, 48), (30, 30, 30))
    } else {
        (model.theme.text, model.theme.muted, model.theme.hover, model.theme.card2)
    };
    let item_rad = band_radius(model, 6.0);

    // Header: Title + live search filter indicator + total count (111 languages, zero Russian!)
    let title = i18n::t_for(&model.locale_code, MsgKey::Language);
    let (ah, dh, _) = text.line_metrics(14.0, fscale, FontRole::UiBold);
    let hbase = mr.y + pad + (hdr_h + ah - dh) / 2;
    surf.draw_text(
        text,
        mr.x + model.px(14.0),
        hbase - band_y,
        mr.x + mr.w / 2,
        title,
        14.0,
        fscale,
        FontRole::UiBold,
        fg,
    );

    let filtered = model.filtered_locales();
    let right_hint = if model.lang_filter.is_empty() {
        let stem = phrase_for(&model.locale_code, GreeterPhrase::FilterHint)
            .trim_end_matches('…');
        format!("{stem} ({})…", LOCALES.len())
    } else {
        format!("{} ({})", model.lang_filter, filtered.len())
    };
    let (ar, dr, _) = text.line_metrics(12.0, fscale, FontRole::UiRegular);
    let rw = text.measure_width(&right_hint, 12.0, fscale, FontRole::UiRegular);
    let hx = (mr.right() - rw - model.px(14.0)).max(mr.x + mr.w / 2);
    let rbase = mr.y + pad + (hdr_h + ar - dr) / 2;
    surf.draw_text(
        text,
        hx,
        rbase - band_y,
        mr.right() - model.px(10.0),
        &right_hint,
        12.0,
        fscale,
        FontRole::UiRegular,
        if model.lang_filter.is_empty() {
            muted
        } else {
            model.theme.accent
        },
    );

    // Subtle separator under header
    let sep = RectI::new(mr.x + model.px(10.0), mr.y + pad + hdr_h - 1, mr.w - model.px(20.0), 1);
    band_fill_box(surf, sep, band_y, 0, model.theme.border, 1.0);

    let vis = model.max_lang_visible_rows();
    let (na, nd, _) = text.line_metrics(14.0, fscale, FontRole::UiRegular);
    let (ca, cd, _) = text.line_metrics(11.5, fscale, FontRole::UiBold);
    for (vi, meta) in filtered.iter().skip(model.lang_scroll).take(vis).enumerate() {
        let abs_idx = model.lang_scroll + vi;
        let key = format!("lang:{}", meta.code);
        let Some(&ir) = model.rects.get(&key) else {
            continue;
        };
        if ir.bottom() < band_y || ir.y > band_y + surf.height() as i32 {
            continue;
        }
        let is_selected = meta.code == model.locale_code;
        let is_highlighted = abs_idx == model.lang_highlight && !model.lang_filter.is_empty();
        if is_selected {
            band_fill_box(surf, ir, band_y, item_rad, active_bg, 0.92);
            let bar = RectI::new(
                ir.x + model.px(2.0),
                ir.y + model.px(6.0),
                model.px(3.0).max(2),
                ir.h - model.px(12.0),
            );
            band_fill_box(surf, bar, band_y, 0, model.theme.accent, 1.0);
        }
        if model.hover.as_deref() == Some(key.as_str()) || is_highlighted {
            band_fill_box(surf, ir, band_y, item_rad, hover_bg, 0.88);
        }

        let code_tag = meta.code.to_ascii_uppercase();
        let cw = text.measure_width(&code_tag, 11.5, fscale, FontRole::UiBold);
        let code_x = ir.right() - cw - model.px(10.0);
        let code_base = ir.y + (ir.h + ca - cd) / 2;
        surf.draw_text(
            text,
            code_x,
            code_base - band_y,
            ir.right() - model.px(6.0),
            &code_tag,
            11.5,
            fscale,
            FontRole::UiBold,
            if is_selected { model.theme.accent } else { muted },
        );

        let name_base = ir.y + (ir.h + na - nd) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(12.0),
            name_base - band_y,
            code_x - model.px(8.0),
            meta.native_name,
            14.0,
            fscale,
            if is_selected { FontRole::UiBold } else { FontRole::UiRegular },
            fg,
        );
    }

    // Visual scrollbar thumb + optional Up/Down footer buttons when > vis items
    let need_scroll = filtered.len() > vis;
    if need_scroll {
        if let Some(sb) = model.lang_scrollbar {
            let track = RectI::new(sb.track_x, sb.track_y, sb.track_w, sb.track_h);
            band_fill_box(surf, track, band_y, 2, model.theme.border, 0.85);
            let thumb = RectI::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h);
            band_fill_box(surf, thumb, band_y, 2, model.theme.accent, 0.95);
        }

        let (ba, bd, _) = text.line_metrics(12.0, fscale, FontRole::UiBold);
        for (btn_key, glyph) in [("langmenu_up", "▲"), ("langmenu_down", "▼")] {
            if let Some(&br) = model.rects.get(btn_key) {
                let bbg = if model.hover.as_deref() == Some(btn_key) {
                    hover_bg
                } else {
                    active_bg
                };
                band_fill_box(surf, br, band_y, item_rad, bbg, 0.92);
                let gw = text.measure_width(glyph, 12.0, fscale, FontRole::UiBold);
                let gb = br.y + (br.h + ba - bd) / 2;
                surf.draw_text(
                    text,
                    br.x + (br.w - gw) / 2,
                    gb - band_y,
                    br.right(),
                    glyph,
                    12.0,
                    fscale,
                    FontRole::UiBold,
                    fg,
                );
            }
        }
    }
}

fn paint_session_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("smenu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, model, mr, band_y);
    let fscale = model.font_scale();
    let (a, d, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let item_rad = band_radius(model, 6.0);
    let (fg, hover_bg, active_bg) = if model.high_contrast {
        ((255, 255, 255), (48, 48, 48), (30, 30, 30))
    } else {
        (model.theme.text, model.theme.hover, model.theme.card2)
    };
    for (i, sess) in model.sessions.iter().enumerate() {
        let key = format!("smenu:{i}");
        let Some(&ir) = model.rects.get(&key) else {
            continue;
        };
        let hr = RectI::new(ir.x + model.px(4.0), ir.y, ir.w - model.px(8.0), ir.h);
        if i == model.session_index {
            band_fill_box(surf, hr, band_y, item_rad, active_bg, 0.90);
            let bar = RectI::new(
                ir.x + model.px(4.0),
                ir.y + model.px(8.0),
                model.px(3.0).max(2),
                ir.h - model.px(16.0),
            );
            band_fill_box(surf, bar, band_y, 0, model.theme.accent, 1.0);
        }
        if model.hover.as_deref() == Some(key.as_str()) {
            band_fill_box(surf, hr, band_y, item_rad, hover_bg, 0.90);
        }
        let base = ir.y + (ir.h + a - d) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base - band_y,
            ir.right() - model.px(8.0),
            &sess.name,
            15.0,
            fscale,
            FontRole::UiRegular,
            fg,
        );
    }
}

fn paint_a11y_menu_band(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    model: &GreeterModel,
    band_y: i32,
) {
    let Some(&mr) = model.rects.get("amenu") else {
        return;
    };
    if mr.bottom() < band_y || mr.y > band_y + surf.height() as i32 {
        return;
    }
    paint_popup_frame(surf, model, mr, band_y);
    let fscale = model.font_scale();
    let (a, d, _) = text.line_metrics(15.0, fscale, FontRole::UiRegular);
    let item_rad = band_radius(model, 6.0);
    let (fg, muted, hover_bg, active_bg) = if model.high_contrast {
        ((255, 255, 255), (200, 200, 200), (48, 48, 48), (30, 30, 30))
    } else {
        (model.theme.text, model.theme.muted, model.theme.hover, model.theme.card2)
    };
    let rows = [
        (
            "amenu:high_contrast",
            phrase_for(&model.locale_code, GreeterPhrase::HighContrast),
            model.high_contrast,
        ),
        (
            "amenu:large_text",
            phrase_for(&model.locale_code, GreeterPhrase::LargeText),
            model.large_text,
        ),
        (
            "amenu:smooth_text",
            phrase_for(&model.locale_code, GreeterPhrase::SmoothText),
            model.cfg.smooth_text,
        ),
    ];
    let on_str = phrase_for(&model.locale_code, GreeterPhrase::On);
    let off_str = phrase_for(&model.locale_code, GreeterPhrase::Off);
    // The label stops short of the widest state word, whichever is shown.
    let state_max = text
        .measure_width(on_str, 13.0, fscale, FontRole::UiRegular)
        .max(text.measure_width(off_str, 13.0, fscale, FontRole::UiRegular));
    for (key, label, active) in rows {
        let Some(&ir) = model.rects.get(key) else {
            continue;
        };
        let hr = RectI::new(ir.x + model.px(4.0), ir.y, ir.w - model.px(8.0), ir.h);
        if active {
            band_fill_box(surf, hr, band_y, item_rad, active_bg, 0.90);
            let bar = RectI::new(
                ir.x + model.px(4.0),
                ir.y + model.px(8.0),
                model.px(3.0).max(2),
                ir.h - model.px(16.0),
            );
            band_fill_box(surf, bar, band_y, 0, model.theme.accent, 1.0);
        }
        if model.hover.as_deref() == Some(key) {
            band_fill_box(surf, hr, band_y, item_rad, hover_bg, 0.90);
        }
        let base = ir.y + (ir.h + a - d) / 2;
        surf.draw_text(
            text,
            ir.x + model.px(16.0),
            base - band_y,
            ir.right() - state_max - model.px(22.0),
            label,
            15.0,
            fscale,
            FontRole::UiRegular,
            fg,
        );
        let state_str = if active { on_str } else { off_str };
        let sw = text.measure_width(state_str, 13.0, fscale, FontRole::UiRegular);
        surf.draw_text(
            text,
            ir.right() - sw - model.px(14.0),
            base - band_y,
            ir.right() - model.px(8.0),
            state_str,
            13.0,
            fscale,
            FontRole::UiRegular,
            if active { model.theme.accent } else { muted },
        );
    }
}

// ---------------------------------------------------------------------------
// Text helpers (soft drop shadow, left-elide, word-wrap, clock/date formatting)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_shadow_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    clip_max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
    ui_scale: f32,
    light_bg: bool,
) -> i32 {
    let (asc, desc, _) = text.line_metrics(logical_px, scale, role);
    let bh = surf.height() as i32;
    let pad_y = (ui_scale * 2.0).ceil() as i32 + 4;
    // Fast band-cull: skip all shadow + glyph rasterization when text lies completely outside this band!
    if baseline_y + desc + pad_y <= 0 || baseline_y - asc - pad_y >= bh {
        return text.measure_width(s, logical_px, scale, role);
    }

    let tw = text.measure_width(s, logical_px, scale, role);
    let bw = surf.width() as i32;
    let sx0 = (x - 4).clamp(0, bw);
    let sy0 = (baseline_y - asc - 4).clamp(0, bh);
    let sx1 = (x + tw + pad_y).clamp(0, bw);
    let sy1 = (baseline_y + desc + pad_y).clamp(0, bh);

    if sx0 < sx1 && sy0 < sy1 {
        let rw = (sx1 - sx0) as usize;
        let rh = (sy1 - sy0) as usize;
        let stride = (bw as usize) * 4;
        let mut saved = vec![0u8; rw * rh * 4];
        {
            let src = surf.pixels();
            for row in 0..rh {
                let soff = ((sy0 as usize + row) * stride) + (sx0 as usize) * 4;
                saved[row * rw * 4..(row + 1) * rw * 4]
                    .copy_from_slice(&src[soff..soff + rw * 4]);
            }
        }
        let d1 = (0.5 * ui_scale).round().max(1.0) as i32;
        let d2 = (1.0 * ui_scale).round().max(1.0) as i32;
        let sh_col = if light_bg { (255, 255, 255) } else { (0, 0, 0) };
        surf.draw_text(text, x, baseline_y + d1, clip_max_x, s, logical_px, scale, role, sh_col);
        surf.draw_text(text, x + d1, baseline_y + d1, clip_max_x, s, logical_px, scale, role, sh_col);
        surf.draw_text(text, x, baseline_y + d2, clip_max_x, s, logical_px, scale, role, sh_col);
        {
            let dst = surf.pixels_mut();
            // Blend 70/255 of the black shadow onto the saved pixels
            const SA: u32 = 72;
            const INV: u32 = 255 - SA;
            for row in 0..rh {
                let doff = ((sy0 as usize + row) * stride) + (sx0 as usize) * 4;
                let srow = &saved[row * rw * 4..(row + 1) * rw * 4];
                let drow = &mut dst[doff..doff + rw * 4];
                for i in 0..(rw * 4) {
                    if (i & 3) == 3 {
                        drow[i] = 255;
                    } else {
                        drow[i] = ((drow[i] as u32 * SA + srow[i] as u32 * INV + 127) / 255) as u8;
                    }
                }
            }
        }
    }

    surf.draw_text(text, x, baseline_y, clip_max_x, s, logical_px, scale, role, color)
}

/// Zero-allocation left-elision returning `(needs_ellipsis, tail_slice)` so revealed passwords
/// never create extra unwiped heap strings while painting.
fn elide_left_slice<'a>(
    text: &mut TextEngine,
    s: &'a str,
    logical_px: f32,
    scale: f32,
    max_w: i32,
) -> (bool, &'a str) {
    if text.measure_width(s, logical_px, scale, FontRole::UiRegular) <= max_w {
        return (false, s);
    }
    let ell_w = text.measure_width("…", logical_px, scale, FontRole::UiRegular);
    for (idx, _) in s.char_indices().skip(1) {
        let tail = &s[idx..];
        if ell_w + text.measure_width(tail, logical_px, scale, FontRole::UiRegular) <= max_w {
            return (true, tail);
        }
    }
    let last = s
        .char_indices()
        .last()
        .map(|(i, _)| &s[i..])
        .unwrap_or("");
    (false, last)
}

#[allow(clippy::too_many_arguments)]
fn draw_elided_field_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x0: i32,
    baseline_y: i32,
    avail_w: i32,
    logical_px: f32,
    scale: f32,
    selected: bool,
    sel_y: i32,
    sel_h: i32,
    sel_bg: (u8, u8, u8),
    ink: (u8, u8, u8),
) -> i32 {
    let (ellipsized, tail) = elide_left_slice(text, s, logical_px, scale, avail_w);
    let ell_w = if ellipsized {
        text.measure_width("…", logical_px, scale, FontRole::UiRegular)
    } else {
        0
    };
    if selected {
        let tail_w = text.measure_width(tail, logical_px, scale, FontRole::UiRegular);
        let sw = (ell_w + tail_w).min(avail_w);
        surf.fill_rect(x0, sel_y, sw, sel_h, sel_bg);
    }
    let max_x = x0 + avail_w;
    let mut x = x0;
    if ellipsized {
        x += surf.draw_text(
            text,
            x,
            baseline_y,
            max_x,
            "…",
            logical_px,
            scale,
            FontRole::UiRegular,
            ink,
        );
    }
    let tw = surf.draw_text(
        text,
        x,
        baseline_y,
        max_x,
        tail,
        logical_px,
        scale,
        FontRole::UiRegular,
        ink,
    );
    (x - x0) + tw
}

pub fn wrap_text(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    max_w: i32,
) -> Vec<String> {
    let mut lines = Vec::new();
    for para in s.split('\n') {
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = words[0].to_string();
        for w in &words[1..] {
            let cand = format!("{cur} {w}");
            if text.measure_width(&cand, logical_px, scale, FontRole::UiRegular) <= max_w {
                cur = cand;
            } else {
                lines.push(cur);
                cur = (*w).to_string();
            }
        }
        lines.push(cur);
    }
    lines
}

/// Ukrainian month names in the genitive, the form used after a day number ("2 грудня").
const UK_MONTHS_GENITIVE: [&str; 12] = [
    "січня", "лютого", "березня", "квітня", "травня", "червня", "липня", "серпня", "вересня", "жовтня",
    "листопада", "грудня",
];

/// Format current (or fixed) clock and date localized for `locale`.
pub fn format_clock_date_for(
    locale: &str,
    clock_24h: bool,
    fixed: Option<(u32, u32, u32, u32, u32)>,
) -> (String, Option<&'static str>, String) {
    let (hour, min, wday, mon, mday) = if let Some(t) = fixed {
        t
    } else {
        let mut now: libc::time_t = 0;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::time(&mut now);
            libc::localtime_r(&now, &mut tm);
        }
        (
            tm.tm_hour.clamp(0, 23) as u32,
            tm.tm_min.clamp(0, 59) as u32,
            tm.tm_wday.clamp(0, 6) as u32,
            (tm.tm_mon + 1).clamp(1, 12) as u32,
            tm.tm_mday.clamp(1, 31) as u32,
        )
    };

    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];

    let (time_str, ampm) = if clock_24h {
        (format!("{hour:02}:{min:02}"), None)
    } else {
        let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
        let ap = if hour >= 12 { "PM" } else { "AM" };
        (format!("{h12}:{min:02}"), Some(ap))
    };

    let day_name = i18n::tr_locale(locale, DAYS[(wday as usize).min(6)]);
    let mon_idx = (mon.saturating_sub(1) as usize).min(11);
    // Ukrainian puts the day number first and the month in the lowercase genitive
    // ("Середа, 2 грудня"); the nominative "Грудень 2" is ungrammatical.
    let date_str = if i18n::resolve_locale(locale).code == "uk" {
        format!("{day_name}, {mday} {}", UK_MONTHS_GENITIVE[mon_idx])
    } else {
        format!("{day_name}, {} {mday}", i18n::tr_locale(locale, MONTHS[mon_idx]))
    };
    (time_str, ampm, date_str)
}

/// Format current (or fixed) clock and date matching `lockui.py::paint_lock_text` 1:1.
#[allow(dead_code)]
pub fn format_clock_date(
    clock_24h: bool,
    fixed: Option<(u32, u32, u32, u32, u32)>,
) -> (String, Option<&'static str>, String) {
    format_clock_date_for(i18n::current_locale(), clock_24h, fixed)
}

/// Parse `"YYYY-MM-DD HH:MM"` into `(hour, min, wday_0sun, month_1, mday)` using Zeller/Sakamoto.
pub fn parse_fixed_time(raw: &str) -> Option<(u32, u32, u32, u32, u32)> {
    let (dpart, tpart) = raw.trim().split_once(' ')?;
    let mut dp = dpart.split('-');
    let y: i32 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    let mut tp = tpart.split(':');
    let hh: u32 = tp.next()?.parse().ok()?;
    let mm: u32 = tp.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 {
        return None;
    }
    // Sakamoto's day-of-week algorithm (0 = Sunday)
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y_adj = if m < 3 { y - 1 } else { y };
    let wday = ((y_adj + y_adj / 4 - y_adj / 100 + y_adj / 400 + T[(m - 1) as usize] + d as i32)
        .rem_euclid(7)) as u32;
    Some((hh, mm, wday, m, d))
}

#[cfg(test)]
mod scrollbar_tests {
    use super::*;

    #[test]
    fn lang_picker_scrollbar_supports_thumb_drag_and_track_jump() {
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut model = GreeterModel::new(1920, 1080, 1.5, GreeterConfig::default());
        model.state = ViewState::Signin;
        model.slide = 1.0;
        model.open_menu = OpenMenu::Language;
        model.recompute_rects(&mut text);
        let sb = model.lang_scrollbar.expect("language menu scrollbar");
        assert!(sb.max_scroll > 0);
        assert_eq!(model.hit(sb.track_x + 1, sb.thumb_y + 2).as_deref(), Some("langmenu_sb"));

        // Press on thumb: no jump, smooth drag to end and back to top (even horizontally off-track)
        assert!(model.lang_sb_press(sb.track_x + 1, sb.thumb_y + 2));
        assert_eq!(model.lang_scroll, 0);
        assert!(model.lang_sb_drag(sb.track_y + sb.track_h + 40));
        assert_eq!(model.lang_scroll, sb.max_scroll as usize);
        assert!(model.lang_sb_drag(sb.track_y - 40));
        assert_eq!(model.lang_scroll, 0);
        assert!(model.lang_sb_release());

        // Press on lower track jumps immediately
        model.recompute_rects(&mut text);
        let sb2 = model.lang_scrollbar.expect("language menu scrollbar after reset");
        assert!(model.lang_sb_press(sb2.hit_x + 1, sb2.track_y + sb2.track_h - 2));
        assert!(model.lang_scroll > 0);
        assert!(model.lang_sb_release());
    }
}
