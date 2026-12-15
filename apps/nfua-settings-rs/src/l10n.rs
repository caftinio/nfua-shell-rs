//! Localization helpers for `nfua-settings-rs`.
//!
//! Wraps `nfua_common_rs::i18n` (`phrases` 3,411-phrase table + `MsgKey` 111-locale catalog)
//! with app-specific UI string translations, structured card/status formatters, and
//! bilingual lookup helpers while keeping canonical backend IDs and CLI JSON untouched.

use std::borrow::Cow;

use nfua_common_rs::dialogs::AboutInfo;
use nfua_common_rs::i18n::{self, MsgKey};

use crate::a11y_page;
use crate::cpu_clocks::{CpuClocksState, CpuMode, CpuSource};
use crate::gpu_clocks::{ClockMode, GpuClocksState, Source as GpuClockSource};
use crate::gpu_tuning::{AmdTelemetry, FormFactor, GpuCard, GpuRole, IntelTelemetry};
use crate::lang_picker::LanguageExtraPack;
use crate::mouseprops::mouse_esports::{FlatVerdict, HidrawAccess};
use crate::mouseprops::{
    accel_profile_label, MousePropsCapabilities, MousePropsValues, CURSOR_LATENCY_NOTE,
    WHEEL_MAX, WHEEL_MIN,
};
use crate::sys_backends::{
    describe_caps_lock, describe_layout_switch, describe_xkb_layouts, BatteryState,
    MitigationsState, NumlockSource,
};
use crate::sysdata::{self, HardwareInfo};
use crate::usb_topology::{self, ControllerClass, DevClass, UsbBus, UsbDevice, UsbTopology, Verdict};

// ---------------------------------------------------------------------------
// Core Lookup
// ---------------------------------------------------------------------------

/// Canonical locale code to use when rendering `RenderView` (defaults to cached active locale).
#[inline]
pub fn view_locale(view_loc: &str) -> &str {
    if view_loc.trim().is_empty() {
        i18n::current_locale()
    } else {
        i18n::resolve_locale(view_loc).code
    }
}

/// True when the resolved locale is Ukrainian (`uk`).
#[inline]
pub fn is_uk(locale: &str) -> bool {
    i18n::resolve_locale(locale).code == "uk"
}

/// True when the resolved locale is English (`en`).
#[inline]
pub fn is_en(locale: &str) -> bool {
    i18n::resolve_locale(locale).code == "en"
}

/// Translate a static template string via `tr_for` and substitute `{0}`.
#[inline]
fn tr_fmt1(loc: &str, en_tpl: &'static str, a0: &str) -> String {
    tr_for(loc, en_tpl).replace("{0}", a0)
}

/// Translate a static template string via `tr_for` and substitute `{0}`, `{1}`.
#[inline]
fn tr_fmt2(loc: &str, en_tpl: &'static str, a0: &str, a1: &str) -> String {
    tr_for(loc, en_tpl).replace("{0}", a0).replace("{1}", a1)
}

/// Translate a static template string via `tr_for` and substitute `{0}`, `{1}`, `{2}`.
#[inline]
fn tr_fmt3(loc: &str, en_tpl: &'static str, a0: &str, a1: &str, a2: &str) -> String {
    tr_for(loc, en_tpl)
        .replace("{0}", a0)
        .replace("{1}", a1)
        .replace("{2}", a2)
}

/// Translate a static template string via `tr_for` and substitute `{0}`, `{1}`, `{2}`, `{3}`.
#[inline]
fn tr_fmt4(loc: &str, en_tpl: &'static str, a0: &str, a1: &str, a2: &str, a3: &str) -> String {
    tr_for(loc, en_tpl)
        .replace("{0}", a0)
        .replace("{1}", a1)
        .replace("{2}", a2)
        .replace("{3}", a3)
}

/// Replace an exact English phrase inside `s` with its translation in `loc`.
#[inline]
fn rep_exact(s: String, loc: &str, en: &'static str) -> String {
    let t = tr_for(loc, en);
    if t == en || !s.contains(en) {
        s
    } else {
        s.replace(en, t)
    }
}

/// Replace `{before}{en}{after}` inside `s` with `{before}{tr_for(loc, en)}{after}`.
/// Keeps leading/trailing punctuation and spaces out of the translation catalog keys.
#[inline]
fn rep_wrap(s: String, loc: &str, before: &str, en: &'static str, after: &str) -> String {
    let t = tr_for(loc, en);
    if t == en {
        return s;
    }
    let pat = format!("{before}{en}{after}");
    if !s.contains(&pat) {
        return s;
    }
    s.replace(&pat, &format!("{before}{t}{after}"))
}

/// Translate a static English UI string using an explicit locale tag.
pub fn tr_for(locale: &str, en: &'static str) -> &'static str {
    let canon = i18n::resolve_locale(locale).code;
    if canon == "en" {
        return en;
    }
    let phrase_hit = i18n::tr_locale(canon, en);
    if !std::ptr::eq(phrase_hit, en) {
        return phrase_hit;
    }
    if canon == "uk" {
        if let Some(extra) = extra_uk(en) {
            return extra;
        }
        let norm = normalize_ascii_punct(en);
        if norm != en {
            if let Some(extra) = extra_uk(&norm) {
                return extra;
            }
        }
    }
    if let Some(key) = msgkey_for(en) {
        let k_hit = i18n::t_for(canon, key);
        if k_hit != i18n::t_for("en", key) {
            return k_hit;
        }
    }
    en
}

/// Translate a static English UI string using the globally active locale.
#[inline]
#[allow(dead_code)]
pub fn tr(en: &'static str) -> &'static str {
    tr_for(i18n::current_locale(), en)
}

/// Extra Ukrainian search synonyms so bilingual searches (e.g. "дисплей" or "екран") rank top pages naturally.
pub fn uk_page_search_synonyms(page_id: &str) -> &'static [&'static str] {
    match page_id {
        "display" => &["дисплей", "екран", "монітор", "яскравість", "масштаб", "роздільна здатність", "частота оновлення", "hdr"],
        "nightlight" => &["нічне світло", "фільтр синього", "теплі кольори"],
        "sound" => &["звук", "гучність", "аудіо", "мікрофон", "динаміки", "навушники"],
        "notifications" => &["сповіщення", "повідомлення", "не турбувати"],
        "powersleep" => &["живлення", "сон", "енергозбереження", "режим сну", "вимкнення екрана"],
        "batterysaver" => &["батарея", "акумулятор", "економія заряду", "заряд"],
        "laptop" => &["ноутбук", "охолодження", "вентилятор", "заряд батареї"],
        "storage" => &["сховище", "диск", "накопичувач", "вільне місце", "ssd"],
        "performance" => &["швидкодія", "продуктивність", "частота cpu", "пам'ять", "zram"],
        "about" => &["про систему", "характеристики", "індекс продуктивності", "версія"],
        "usb" => &["usb", "порти usb", "контролер", "опитування", "polling"],
        "printers" => &["принтери", "сканери", "друкувати"],
        "mouse" => &["миша", "вказівник", "курсор", "коліщатко", "клік", "кіберспорт"],
        "touchpad" => &["сенсорна панель", "тачпад", "жести"],
        "typing" => &["введення", "клавіатура", "розкладка", "перемикання мови", "numlock"],
        "autoplay" => &["автовідтворення", "флешка", "знімні носії"],
        "network-status" => &["мережа", "інтернет", "з'єднання", "статус мережі"],
        "wifi" => &["wifi", "wi-fi", "вайфай", "бездротова мережа"],
        "ethernet" => &["ethernet", "провідна мережа", "кабель"],
        "vpn" => &["vpn", "тунель"],
        "proxy" => &["проксі", "proxy"],
        "background" => &["тло", "шпалери", "фон", "робочий стіл"],
        "colours" => &["кольори", "акцент", "темна тема", "світла тема", "палітра"],
        "themes-icons" => &["теми", "значки", "іконки", "стиль оболонки"],
        "fonts" => &["шрифти", "згладжування", "інтерфейс"],
        "start" => &["пуск", "меню пуск", "нещодавні"],
        "taskbar" => &["панель завдань", "трей", "годинник"],
        "appsfeatures" => &["програми", "пакунки", "встановлені програми"],
        "defaultapps" => &["типові програми", "браузер", "пошта", "плеєр"],
        "yourinfo" => &["обліковий запис", "аватар", "користувач"],
        "signinoptions" => &["вхід", "пароль", "автовхід"],
        "datetime" => &["дата", "час", "годинник", "часовий пояс"],
        "region" => &["регіон", "формат дати", "країна", "одиниці виміру"],
        "language" => &["мова", "українська", "розкладка", "мова інтерфейсу"],
        "gaming-gamemode" => &["ігровий режим", "ігри", "fps"],
        "gaming-latency" => &["плавна гра", "затримка", "fps", "ліміт кадрів"],
        "a11y-vision" => &["спеціальні можливості", "доступність", "фільтри кольорів", "дальтонізм", "контрастність", "диктор"],
        "privacy-general" => &["конфіденційність", "приватність", "діагностика"],
        "update" => &["оновлення", "безпека", "перевірка оновлень", "apt"],
        "security" => &["безпека", "брандмауер", "захист"],
        _ => &[],
    }
}

/// Translate a runtime-borrowed English string using an explicit locale tag.
pub fn tr_dyn_for<'a>(locale: &str, en: &'a str) -> Cow<'a, str> {
    let canon = i18n::resolve_locale(locale).code;
    if canon == "en" {
        return Cow::Borrowed(en);
    }
    let phrase_hit = i18n::tr_dyn_locale(canon, en);
    if let Cow::Borrowed(s) = &phrase_hit {
        if !std::ptr::eq(s.as_ptr(), en.as_ptr()) {
            return Cow::Borrowed(s);
        }
    } else {
        return phrase_hit;
    }
    if canon == "uk" {
        if let Some(extra) = extra_uk(en) {
            return Cow::Borrowed(extra);
        }
        let norm = normalize_ascii_punct(en);
        if norm != en {
            if let Some(extra) = extra_uk(&norm) {
                return Cow::Borrowed(extra);
            }
        }
    }
    if let Some(key) = msgkey_for(en) {
        let k_hit = i18n::t_for(canon, key);
        if k_hit != i18n::t_for("en", key) {
            return Cow::Borrowed(k_hit);
        }
    }
    Cow::Borrowed(en)
}

/// Translate a runtime-borrowed English string using the globally active locale.
#[inline]
#[allow(dead_code)]
pub fn tr_dyn<'a>(en: &'a str) -> Cow<'a, str> {
    tr_dyn_for(i18n::current_locale(), en)
}

fn normalize_ascii_punct(s: &str) -> String {
    s.trim()
        .replace('\u{2026}', "...")
        .replace(['\u{2019}', '\u{2018}'], "'")
        .replace(['\u{2014}', '\u{2013}'], "--")
}

/// Map core UI labels missing from `phrases.rs` or needed across all 111 locales to [`MsgKey`].
fn msgkey_for(en: &str) -> Option<MsgKey> {
    match en {
        "OK" | "Ok" => Some(MsgKey::Ok),
        "Cancel" => Some(MsgKey::Cancel),
        "Apply" => Some(MsgKey::Apply),
        "Close" => Some(MsgKey::Close),
        "Save" => Some(MsgKey::Save),
        "Reset" => Some(MsgKey::Reset),
        "Delete" => Some(MsgKey::Delete),
        "Rename" => Some(MsgKey::Rename),
        "Copy" => Some(MsgKey::Copy),
        "Cut" => Some(MsgKey::Cut),
        "Paste" => Some(MsgKey::Paste),
        "Refresh" => Some(MsgKey::Refresh),
        "Search" => Some(MsgKey::Search),
        "Back" => Some(MsgKey::Back),
        "Next" => Some(MsgKey::Next),
        "Finish" => Some(MsgKey::Finish),
        "Yes" => Some(MsgKey::Yes),
        "No" => Some(MsgKey::No),
        "Open" => Some(MsgKey::Open),
        "Edit" => Some(MsgKey::Edit),
        "Browse" => Some(MsgKey::Browse),
        "Help" => Some(MsgKey::Help),
        "Select all" | "Select All" => Some(MsgKey::SelectAll),
        "Settings" => Some(MsgKey::Settings),
        "Home" => Some(MsgKey::Home),
        "Properties" => Some(MsgKey::Properties),
        "Name" => Some(MsgKey::Name),
        "System" => Some(MsgKey::System),
        "Display" => Some(MsgKey::Display),
        "Sound" => Some(MsgKey::Sound),
        "Network" => Some(MsgKey::Network),
        "Storage" => Some(MsgKey::Storage),
        "Language" => Some(MsgKey::Language),
        "Keyboard" => Some(MsgKey::Keyboard),
        "Accounts" => Some(MsgKey::Accounts),
        "Security" => Some(MsgKey::Security),
        "Privacy" => Some(MsgKey::Privacy),
        "Updates" => Some(MsgKey::Updates),
        "About" => Some(MsgKey::About),
        "Time & language" => Some(MsgKey::TimeAndLanguage),
        "Region" => Some(MsgKey::Region),
        "Background" => Some(MsgKey::Background),
        "Colours" | "Colors" => Some(MsgKey::Colors),
        "Themes" => Some(MsgKey::Themes),
        "Light" => Some(MsgKey::Light),
        "Dark" => Some(MsgKey::Dark),
        "Custom" => Some(MsgKey::Custom),
        "Clipboard" => Some(MsgKey::Clipboard),
        "Notifications" => Some(MsgKey::Notifications),
        "Shut down" => Some(MsgKey::ShutDown),
        "Task Manager" => Some(MsgKey::TaskManager),
        "Personalize" => Some(MsgKey::Personalize),
        _ => None,
    }
}

/// Complete Ukrainian dictionary for every UI label and string introduced after `phrases.rs` generation.
fn extra_uk(en: &str) -> Option<&'static str> {
    Some(match en {
        // System → Graphics Drivers
        "Graphics Drivers" => "Графічні драйвери",
        "1-Click Graphics Drivers" => "Графічні драйвери в 1 клік",
        "Install, switch, test one-shot boot tracks, or roll back your GPU driver without a terminal." => {
            "Установлюйте, перемикайте, тестуйте одноразові профілі завантаження або відкочуйте драйвер GPU без термінала."
        }
        "Hardware-aware NVIDIA Open, Legacy Proprietary, Rust driver track, Mesa cleanup, and 1-click Undo." => {
            "Визначення відеокарти, гілки NVIDIA Open і Legacy Proprietary, трек Rust-драйвера, очищення до Mesa та відкіт в 1 клік."
        }
        "Graphics Drivers (NVIDIA / Mesa / Rollback)" => "Графічні драйвери (NVIDIA / Mesa / Відкіт)",
        "Switch NVIDIA Open / Proprietary branches, test Rust nvidia_rs boot track, clean to Mesa, or roll back." => {
            "Перемикання гілок NVIDIA Open / Proprietary, тест завантаження Rust nvidia_rs, перехід на Mesa та відкіт."
        }
        "Modern NVIDIA Open-Kernel (RTX 20–50 & GTX 16xx)" => {
            "Сучасний NVIDIA Open-Kernel (RTX 20–50 і GTX 16xx)"
        }
        "Open-Kernel NVIDIA (RTX 20–50 & GTX 16xx)" => {
            "Відкрите ядро NVIDIA (RTX 20–50 і GTX 16xx)"
        }
        "Open-kernel driver branch for Turing GTX 16xx and RTX 20–50 series" => {
            "Гілка драйвера з відкритим ядром для Turing GTX 16xx і серій RTX 20–50"
        }
        "Pre-1600 GTX (900/10xx) & Stable Proprietary NVIDIA" => {
            "Pre-1600 GTX (900/10xx) та стабільний пропрієтарний NVIDIA"
        }
        "Proprietary NVIDIA (Pre-1600 GTX & Legacy)" => {
            "Пропрієтарний NVIDIA (Pre-1600 GTX і старіші)"
        }
        "Closed-kernel driver branch for GTX 900/10xx or stable fallback" => {
            "Гілка із закритим ядром для GTX 900/10xx або стабільний резерв"
        }
        "Not compatible with GTX 900/10xx — use Pre-1600 Proprietary below (open kernel modules require Turing GTX 16xx or RTX 20-series+)." => {
            "Несумісно з GTX 900/10xx — скористайтеся пропрієтарним драйвером нижче (відкриті модулі ядра потребують Turing GTX 16xx або RTX 20+)."
        }
        "Available" => "Доступно",
        "Not in APT Cache" => "Немає в кеші APT",
        "Incompatible" => "Несумісно",
        "Switch" => "Перемкнути",
        "Incompatible (Override)" => "Несумісно (Примусово)",
        "Confirm Incompatible Install" => "Підтвердити несумісне встановлення",
        "NFUA Recommended" => "Рекомендовано NFUA",
        // Network & Internet subpages
        "Wired LAN adapters, IP assignment, and connection profile." => "Дротові адаптери LAN, призначення IP і профіль мережі.",
        "Ethernet adapters" => "Адаптери Ethernet",
        "Wireless radio, available networks, and known profiles." => "Бездротовий модуль, доступні мережі та відомі профілі.",
        "Wi-Fi networks" => "Мережі Wi-Fi",
        "Stop all wireless communication or toggle individual radios." => "Вимкнути весь бездротовий зв’язок або окремі модулі.",
        "Wireless radios" => "Бездротові модулі",
        "Share your Internet connection with other devices over Wi-Fi." => "Надати спільний доступ до Інтернету іншим пристроям через Wi-Fi.",
        "Hotspot settings" => "Параметри точки доступу",
        "Configured WireGuard and OpenVPN connections." => "Налаштовані підключення WireGuard та OpenVPN.",
        "Automatic and manual proxy server settings." => "Автоматичне та ручне налаштування проксі-сервера.",
        "Proxy configuration" => "Конфігурація проксі",
        "Reading Ethernet adapters (nmcli / sysfs)…" => "Зчитування адаптерів Ethernet (nmcli / sysfs)…",
        "No Ethernet adapters detected." => "Адаптери Ethernet не виявлено.",
        "Adapter" => "Адаптер",
        "Driver" => "Драйвер",
        "IPv6 address" => "Адреса IPv6",
        "Disconnect" => "Від’єднати",
        "Connect" => "Під’єднати",
        "Copy properties" => "Копіювати властивості",
        "IP assignment" => "Призначення IP",
        "Metered connection" => "Лімітне з’єднання",
        "Set as metered connection to limit background data usage." => "Установити як лімітне з’єднання для обмеження фонового трафіку.",
        "Private network profile" => "Приватний профіль мережі",
        "Allow this device to be discoverable on your local network (Private vs Public)." => "Дозволити виявлення цього пристрою в локальній мережі (Приватна / Загальнодоступна).",
        "Manual (Static IPv4)" => "Вручну (статична IPv4)",
        "Automatic (DHCP)" => "Автоматично (DHCP)",
        "Scanning Wi-Fi adapters and networks…" => "Пошук адаптерів і мереж Wi-Fi…",
        "Turn Wi-Fi wireless radio on or off." => "Увімкнути або вимкнути бездротовий модуль Wi-Fi.",
        "No Wi-Fi adapter detected on this PC." => "На цьому ПК не виявлено адаптер Wi-Fi.",
        "Wi-Fi hardware" => "Обладнання Wi-Fi",
        "No Wi-Fi adapter detected" => "Адаптер Wi-Fi не виявлено",
        "Refresh / Scan" => "Оновити / Сканувати",
        "Manage known networks" => "Керування відомими мережами",
        "Known networks" => "Відомі мережі",
        "Saved profiles" => "Збережені профілі",
        "No saved Wi-Fi networks" => "Немає збережених мереж Wi-Fi",
        "Forget" => "Забути",
        "Available networks" => "Доступні мережі",
        "Turn on Wi-Fi to see available networks." => "Увімкніть Wi-Fi, щоб переглянути доступні мережі.",
        "No Wi-Fi networks found nearby." => "Поблизу не знайдено мереж Wi-Fi.",
        "Open" => "Відкрита",
        "Enter network security key" => "Введіть ключ безпеки мережі",
        "Reading wireless radio states (rfkill / nmcli)…" => "Зчитування стану бездротових модулів (rfkill / nmcli)…",
        "Turn off all wireless communication (Wi-Fi, Bluetooth, mobile broadband)." => "Вимкнути весь бездротовий зв’язок (Wi-Fi, Bluetooth, стільниковий).",
        "Wireless devices" => "Бездротові пристрої",
        "No wireless radios detected on this PC." => "На цьому ПК не виявлено бездротових модулів.",
        "Blocked by hardware switch." => "Заблоковано апаратним перемикачем.",
        "Toggle Wi-Fi wireless radio independently." => "Окремо перемкнути бездротовий модуль Wi-Fi.",
        "Toggle Bluetooth wireless radio independently." => "Окремо перемкнути бездротовий модуль Bluetooth.",
        "Cellular / WWAN" => "Стільниковий зв’язок / WWAN",
        "Toggle mobile broadband radio independently." => "Окремо перемкнути мобільний широкосмуговий модуль.",
        "Checking Wi-Fi AP / hotspot capability…" => "Перевірка підтримки точки доступу Wi-Fi…",
        "Share my Internet connection with other devices" => "Надати спільний доступ до Інтернету іншим пристроям",
        "Turn your PC into a Wi-Fi mobile hotspot." => "Перетворити ПК на мобільну точку доступу Wi-Fi.",
        "No Wi-Fi adapter with AP/Hotspot support detected on this PC." => "На цьому ПК не виявлено адаптер Wi-Fi з підтримкою точки доступу.",
        "Unavailable: a Wi-Fi adapter supporting AP mode is required." => "Недоступно: потрібен адаптер Wi-Fi з підтримкою режиму точки доступу (AP).",
        "Share my Internet connection from" => "Спільний доступ до Інтернету з",
        "Network name (SSID)" => "Ім’я мережі (SSID)",
        "Network password (min 8 chars)" => "Пароль мережі (мін. 8 символів)",
        "Save & Apply" => "Зберегти та застосувати",
        "Reading VPN connections (nmcli)…" => "Зчитування підключень VPN (nmcli)…",
        "Add a VPN connection" => "Додати підключення VPN",
        "Path to .ovpn or WireGuard .conf file" => "Шлях до файлу .ovpn або WireGuard .conf",
        "Import" => "Імпортувати",
        "VPN connections" => "Підключення VPN",
        "No VPN connections configured. Import an .ovpn or WireGuard .conf profile above." => "Підключення VPN не налаштовано. Імпортуйте профіль .ovpn або WireGuard .conf вище.",
        "Remove" => "Видалити",
        "Loading proxy settings…" => "Завантаження параметрів проксі…",
        "Automatic proxy setup" => "Автоматичне налаштування проксі",
        "Automatically detect settings" => "Автоматично визначати параметри",
        "Use Web Proxy Auto-Discovery (WPAD) when available." => "Використовувати автоматичне виявлення проксі (WPAD), якщо доступно.",
        "Use setup script" => "Використовувати сценарій налаштування",
        "Use an automatic configuration script (.pac) URL." => "Використовувати URL сценарію автоматичного налаштування (.pac).",
        "Manual proxy setup" => "Налаштування проксі вручну",
        "Use a proxy server" => "Використовувати проксі-сервер",
        "Route HTTP/HTTPS traffic through a specific proxy server." => "Направляти трафік HTTP/HTTPS через вказаний проксі-сервер.",
        "Address (e.g. 127.0.0.1)" => "Адреса (напр. 127.0.0.1)",
        "Port" => "Порт",
        "Don't use the proxy server for addresses beginning with:" => "Не використовувати проксі-сервер для адрес, що починаються з:",
        "Applies to org.gnome.system.proxy and ~/.config/environment.d/60-nfua-proxy.conf." => "Застосовується до org.gnome.system.proxy та ~/.config/environment.d/60-nfua-proxy.conf.",

        // Common UI / controls
        "Applied" => "Застосовано",
        "Auto" => "Авто",
        "Automatic (default)" => "Автоматично (типово)",
        "0 (Off)" => "0 (Вимк.)",
        "fps" => "FPS",
        "Standard" => "Стандарт",
        "Drivers" => "Драйвери",
        "Working in Background" | "Working In Background" => "Робота у фоновому режимі",
        "Mute" => "Вимкнути звук",
        "Muted" => "Без звуку",
        "manual only" => "лише вручну",
        "never" => "ніколи",
        "Partial hidraw" => "Частковий доступ hidraw",
        "Active" => "Активно",
        "Busy" => "Зайнятий",
        "Disabled" => "Вимкнено",
        "Working" => "Працює",
        "6-bit" => "6 біт",
        "8-bit" => "8 біт",
        "10-bit" => "10 біт",
        "DSC" => "DSC",
        "No DSC" => "Без DSC",
        "RGB" => "RGB",
        "YCbCr 4:4:4" => "YCbCr 4:4:4",
        "YCbCr 4:2:2" => "YCbCr 4:2:2",
        "YCbCr 4:2:0" => "YCbCr 4:2:0",
        "None" => "Немає",
        "(none)" => "(немає)",
        "Unknown" => "Невідомо",
        "N/A" => "Н/Д",
        "Unlimited" => "Без ліміту",
        "Manual" => "Вручну",
        "Live" => "Наживо",
        "Ready" => "Готово",
        "Installed" => "Встановлено",
        "Not installed (manual)" => "Не встановлено (вручну)",
        "Smooth" => "Згладжено",
        "Hard pixels" => "Чіткі пікселі",
        "NFUA OS" => "NFUA OS",
        "CPU Tuning" => "Налаштування ЦП",
        "CPU Tuning (clocks, mitigations & ZRAM)" => "Налаштування ЦП (частоти, захист і ZRAM)",
        "Configure CPU clocks, mitigations & ZRAM in CPU Tuning" => {
            "Налаштуйте частоти ЦП, захист і ZRAM у «Налаштуваннях ЦП»"
        }
        "Enable Night light" => "Увімкнути нічне світло",
        "Enable Game Mode" => "Увімкнути ігровий режим",
        "Enable automatic updates" => "Увімкнути автоматичні оновлення",
        "System clock" => "Системний годинник",
        "Packages installed on this PC." => "Пакети, встановлені на цьому ПК.",
        "Right (Minimize, Maximize, Close)" => "Праворуч (Згорнути, Розгорнути, Закрити)",
        "Modern (Soft)" => "Сучасний (М'який)",
        "Switch between sharp Classic flyouts & menus and Modern (Soft) rounded floating surfaces." => {
            "Перемикання між чіткими класичними меню та сучасними (м'якими) округлими панелями."
        }
        "Switch between Classic sharp 90° menus and Modern (Soft) rounded floating surfaces. Applies live across the shell." => {
            "Перемикання між класичними меню під 90° та сучасними (м'якими) округлими панелями. Застосовується миттєво в усій оболонці."
        }
        "Window corner roundness" => "Округлення кутів вікон",
        "Live G² corner radius for floating windows (0 px = razor-sharp 90°, up to 24 px = lush rounding). Applies instantly." => {
            "Живий радіус G²-кутів для плаваючих вікон (0 px = гострі 90°, до 24 px = м'яке округлення). Застосовується миттєво."
        }
        "Adjust floating window corners live from sharp 90° (0 px) to lush G² curves (24 px). Maximized and tiled windows stay square." => {
            "Налаштовуйте кути плаваючих вікон наживо: від гострих 90° (0 px) до плавних G²-кривих (24 px). Розгорнуті та закріплені вікна залишаються прямокутними."
        }
        "Sharp 90°" => "Гострі 90°",
        "Balanced G²" => "Збалансовані G²",
        "Lush G²" => "Плавні G²",
        "nfua-wm --reload updates open windows live" => "nfua-wm --reload миттєво оновлює відкриті вікна",
        "Stored in: ~/.config/nfua/frames/config.json → corner_radius_lpx   ·   Applied by: nfua-wm --reload updates open windows live" => {
            "Зберігається у: ~/.config/nfua/frames/config.json → corner_radius_lpx   ·   Застосовується через: nfua-wm --reload миттєво оновлює відкриті вікна"
        }
        "How fast Aurora Silk, Polyhedra and animated scenes move. Same setting as Personalise." => {
            "Швидкість руху «Аврора Шовк», «Багатогранників» та анімованих сцен. Той самий параметр, що й у «Персоналізації»."
        }
        "Aurora Silk, Polyhedra, Midnight Rain and other live scenes; they pause on their own in games." => {
            "«Аврора Шовк», «Багатогранники», «Нічний дощ» та інші живі сцени; автоматично зупиняються в іграх."
        }
        "Connected video devices" => "Підключені відеопристрої",
        "Detected V4L2 camera devices on this PC." => "Виявлені камери V4L2 на цьому ПК.",
        "Video devices" => "Відеопристрої",
        "Detected camera" => "Виявлена камера",
        "No camera detected (/dev/video* not found)." => "Камеру не знайдено (/dev/video* відсутній).",
        "Privacy & hardware" => "Конфіденційність та обладнання",
        "Show taskbar indicator when a camera is in use" => {
            "Показувати індикатор на панелі завдань, коли камера використовується"
        }
        "Lights up a camera indicator on the Start logo whenever an app opens /dev/video*." => {
            "Вмикає індикатор камери на логотипі «Пуск», коли будь-яка програма відкриває /dev/video*."
        }
        "Inspect, enable, or disable connected webcam hardware." => {
            "Перегляд, увімкнення або вимкнення підключених вебкамер."
        }
        "Check which USB controller your webcam shares." => {
            "Перевірте, з якими пристроями вебкамера ділить USB-контролер."
        }
        "Connected game controllers" => "Підключені ігрові контролери",
        "Detected joystick and gamepad devices (/dev/input/js*)." => {
            "Виявлені джойстики та геймпади (/dev/input/js*)."
        }
        "Detected controller" => "Виявлений контролер",
        "No game controller connected (/dev/input/js* not found)." => {
            "Ігрових контролерів не підключено (/dev/input/js* відсутній)."
        }
        "Gaming audio & hardware" => "Ігровий звук та обладнання",
        "Check controller USB polling and shared hubs." => {
            "Перевірте частоту опитування USB та спільні хаби контролера."
        }
        "Inspect connected gamepads, receivers, and audio hardware." => {
            "Перегляд підключених геймпадів, приймачів та аудіообладнання."
        }
        "Ubuntu" => "Ubuntu",
        "Details" => "Деталі",
        "▾  Details" => "▾  Деталі",
        "▸  Details" => "▸  Деталі",
        "Original" => "Оригінал",
        "Corrected" => "Після фільтра",
        "Status Pills" => "Індикатори стану",
        "Warning" => "Попередження",
        "Error" => "Помилка",
        "Pass" => "Гаразд",
        "Warn" => "Увага",
        "Fail" => "Збій",
        "Read notes  →" => "Читати нотатки  →",
        "What's New in NFUA OS — Patch Notes" | "What's New in NFUA OS -- Patch Notes" => {
            "Що нового в NFUA OS — Нотатки до випуску"
        }
        "Release highlights, speedups & changelog · nfuaos.org/patches" => {
            "Основні зміни, прискорення та список оновлень · nfuaos.org/patches"
        }
        "Scanning /var/lib/dpkg/status asynchronously..." => {
            "Асинхронне сканування /var/lib/dpkg/status..."
        }
        "No updates waiting." => "Оновлень немає.",
        "System UI font" => "Системний шрифт інтерфейсу",
        "Monospace font" => "Моноширинний шрифт",
        "No monospace fonts were found; Automatic uses the system's monospace alias." => {
            "Моноширинних шрифтів не знайдено; «Автоматично» використовує системний псевдонім monospace."
        }
        "fontconfig (~/.config/fontconfig/fonts.conf): synced natively by NFUA OS" => {
            "fontconfig (~/.config/fontconfig/fonts.conf): синхронізується нативно NFUA OS"
        }
        "Font families (~/.config/nfua/shell/font-roles.json): \"ui\" and \"mono\"; empty = Automatic" => {
            "Сімейства шрифтів (~/.config/nfua/shell/font-roles.json): \"ui\" і \"mono\"; порожньо = Автоматично"
        }
        "Xfce xsettings: GTK live · Xft X resources: Qt next start" => {
            "Xfce xsettings: GTK наживо · Xft X-ресурси: Qt після наступного запуску"
        }
        "Stored in: ~/.config/nfua/shell/theme.json → ui_style   ·   Applied by: all running shell daemons switch live" => {
            "Зберігається в: ~/.config/nfua/shell/theme.json → ui_style   ·   Застосовується: усі активні демони оболонки перемикаються наживо"
        }
        "Stored in: ~/.config/nfua/shell/theme.json → modern_palette   ·   Applied by: all running shell daemons switch live" => {
            "Зберігається в: ~/.config/nfua/shell/theme.json → modern_palette   ·   Застосовується: усі активні демони оболонки перемикаються наживо"
        }
        "Glass Transparency (Uncomposited Blur)" => "Скляна прозорість (розмиття без композитора)",
        "Translucent blurred taskbar, menus, and flyouts with zero compositor overhead. Auto-pauses in fullscreen games." => {
            "Напівпрозоре розмиття панелі завдань, меню та спливних вікон без композитора. Автоматично зупиняється у повноекранних іграх."
        }
        "Glass Style" => "Стиль скла",
        "Subtle" => "Легкий",
        "Balanced" => "Збалансований",
        "Frosted" => "Матовий",
        "Live Wallpaper Glass" => "Скло живих шпалер",
        "144 Hz Live" => "144 Гц наживо",
        "Static Snapshot" => "Статичний знімок",
        "Tracks live wallpapers smoothly; pauses in games" => {
            "Плавно відстежує живі шпалери; пауза в іграх"
        }
        "Single blurred snapshot; 0% live-blur CPU load" => {
            "Один розмитий знімок; 0% навантаження CPU"
        }
        "Stored in: ~/.config/nfua/shell/theme.json → glass_*   ·   Applied by: all running shell daemons switch live" => {
            "Зберігається в: ~/.config/nfua/shell/theme.json → glass_*   ·   Застосовується: усі активні демони оболонки перемикаються наживо"
        }
        "Glass Transparency enabled." => "Скляну прозорість увімкнено.",
        "Glass Transparency disabled." => "Скляну прозорість вимкнено.",
        "Glass Style set to Subtle." => "Стиль скла встановлено: Легкий.",
        "Glass Style set to Balanced." => "Стиль скла встановлено: Збалансований.",
        "Glass Style set to Frosted." => "Стиль скла встановлено: Матовий.",
        "Live Wallpaper Glass set to 144 Hz Live." => "Скло живих шпалер: 144 Гц наживо.",
        "Live Wallpaper Glass set to Static Snapshot." => "Скло живих шпалер: Статичний знімок.",
        "No connected display output found for mode switching." => {
            "Не знайдено підключених відеовиходів для перемикання режиму."
        }
        "The desktop is drawn at the largest scale; displays with a smaller one are scaled down by the graphics card." => {
            "Робочий стіл малюється в найбільшому масштабі; дисплеї з меншим масштабом масштабуються відеокартою."
        }
        "Mixed scales" => "Різні масштаби",
        "Use HDR" => "Використовувати HDR",
        "Supported" => "Підтримується",
        "Not supported by this display" => "Не підтримується цим дисплеєм",
        "No display information (EDID) found" => "Не знайдено даних дисплея (EDID)",
        "HLG only" => "Лише HLG",
        "no HDR10 for games" => "без HDR10 для ігор",
        "nits" => "ніт",
        "Off: nothing runs for HDR and the desktop is not touched." => {
            "Вимкнено: для HDR нічого не запускається, робочий стіл не змінюється."
        }
        "HDR runs in its own game session that drives the display directly (DRM/KMS). The X11 desktop stays SDR and uncomposited." => {
            "HDR працює в окремому ігровому сеансі, який керує дисплеєм напряму (DRM/KMS). Робочий стіл X11 лишається SDR і без композитора."
        }
        "Games there get HDR10 (BT.2020 colours, PQ, 10-bit) with the brightness data they send." => {
            "Ігри там отримують HDR10 (кольори BT.2020, PQ, 10 біт) разом із даними яскравості, які вони передають."
        }
        "Needs gamescope (App Installer)." => "Потрібен gamescope (Інсталятор програм).",
        "Needs the gamescope WSI layer (part of the gamescope package)." => {
            "Потрібен шар gamescope WSI (входить до пакета gamescope)."
        }
        "Session command:" => "Команда сеансу:",
        "No connected display takes HDR10." => "Жоден підключений дисплей не підтримує HDR10.",
        "HDR is off. Turn on Use HDR in Settings, Display." => {
            "HDR вимкнено. Увімкніть «Використовувати HDR» у Параметрах, розділ «Дисплей»."
        }
        "Not changed in an agent session." => "У сеансі агента не змінюється.",
        "Sharp on every display" => "Чітко на кожному дисплеї",
        "Same size for all apps" => "Однаковий розмір для всіх програм",
        "Window frames and NFUA apps are drawn for each display. Other apps (browsers, Steam, GTK) use the main display's size everywhere." => {
            "Рамки вікон і програми NFUA малюються для кожного дисплея окремо. Інші програми (браузери, Steam, GTK) усюди мають розмір головного дисплея."
        }
        "Other displays are scaled by the graphics card so every app has the same size. The main display is never scaled." => {
            "Інші дисплеї масштабує відеокарта, тож усі програми мають однаковий розмір. Головний дисплей ніколи не масштабується."
        }
        "Applied. Window frames and NFUA apps changed size right away; other apps change after you sign out." => {
            "Застосовано. Рамки вікон і програми NFUA змінили розмір одразу; інші програми зміняться після виходу із системи."
        }
        "Apps that are not per-monitor yet resize after you sign out." => {
            "Програми без масштабу для кожного дисплея змінять розмір після виходу із системи."
        }
        "Sign out and back in to resize apps that are open." => {
            "Вийдіть і знову ввійдіть, щоб змінити розмір відкритих програм."
        }
        "Applied via CurrentMetaMode (preserving rotation and AllowGSYNCCompatible=Off while VRR is off)." => {
            "Застосовується через CurrentMetaMode (зі збереженням повороту й AllowGSYNCCompatible=Off, поки VRR вимкнено)."
        }
        "Applied via xrandr for the selected display output." => {
            "Застосовується через xrandr для вибраного відеовиходу."
        }
        "Stored in: X server state (blocked at startup by xorg.conf.d) · Applied by: gsync on | off" => {
            "Зберігається в: стані X-сервера (блокується під час запуску через xorg.conf.d) · Застосовується: gsync on | off"
        }
        "Stored in: X server / display driver VRR state · Applied at once" => {
            "Зберігається в: стані VRR X-сервера / відеодрайвера · Застосовується миттєво"
        }
        "Match your monitor's Adaptive-Sync / VRR menu switch. Tip: on uncomposited Linux with stable high FPS, keeping VRR Off usually gives smooth motion with the lowest possible input lag." => {
            "Має відповідати пункту Adaptive-Sync / VRR у меню монітора. Порада: на Linux без композитингу зі стабільним високим FPS вимкнений VRR зазвичай дає плавний рух із мінімальною затримкою введення."
        }
        "The driver's V-Sync for OpenGL programs that leave the choice to the driver. A program's or game's own V-Sync setting wins." => {
            "V-Sync драйвера для програм OpenGL, які передають вибір драйверу. Власне налаштування V-Sync у програмі чи грі має вищий пріоритет."
        }
        "Lets full-screen OpenGL programs hand their frames straight to the screen (page flipping) instead of copying them: less lag. Leave it on." => {
            "Дозволяє повноекранним програмам OpenGL передавати кадри напряму на екран (page flipping) замість копіювання: менша затримка. Краще залишити увімкненим."
        }
        "Bit depth / Dithering depth" => "Глибина кольору / дизеринг",
        "Pin GPU sync to fastest display" => "Прив'язати синхронізацію GPU до найшвидшого дисплея",
        "Stored in: ~/.config/environment.d/proton-fps-limit.conf → DXVK_FRAME_RATE, VKD3D_FRAME_RATE · Applied to games started after the next login" => {
            "Зберігається в: ~/.config/environment.d/proton-fps-limit.conf → DXVK_FRAME_RATE, VKD3D_FRAME_RATE · Діє для ігор, запущених після наступного входу"
        }
        "Mixed refresh rates detected" => "Виявлено різні частоти оновлення",
        "Scales not saved:" => "Масштаби не збережено:",
        "Display settings not saved:" => "Параметри дисплея не збережено:",
        "but not saved:" => "але не збережено:",
        "The previous display settings could not be restored:" => {
            "Не вдалося відновити попередні параметри дисплея:"
        }
        "Could not apply the display settings:" => "Не вдалося застосувати параметри дисплея:",
        "the main display is never scaled." => "головний дисплей ніколи не масштабується.",
        "the way back would scale the main display; nothing changed." => {
            "повернення змінило б масштаб головного дисплея; нічого не змінено."
        }
        "invalid mode or scale" => "недійсний режим або масштаб",
        "A frame cap must be 0 (no cap) or between 30 and 100000 fps." => {
            "Ліміт кадрів має бути 0 (без ліміту) або від 30 до 100000 FPS."
        }

        // Package installs through the system helper (Orca, language packs)
        "The installation was cancelled." => "Встановлення скасовано.",
        "The package manager stopped with exit code {0}." => {
            "Менеджер пакунків зупинився з кодом виходу {0}."
        }
        "The package manager failed." => "Помилка менеджера пакунків.",
        "No package to install." => "Немає пакунків для встановлення.",
        "The package helper gave an unreadable answer." => {
            "Помічник пакунків повернув незрозумілу відповідь."
        }
        "The package helper (nfua-helperd) is not installed, so packages cannot be installed from here." => {
            "Помічник пакунків (nfua-helperd) не встановлено, тому встановити пакунки звідси неможливо."
        }
        "The system bus connection closed." => "З'єднання із системною шиною закрито.",

        // Keyboard / Region / Time & Language live controls
        "Up to 4 layouts. The first one is the default; the switch key goes through them in this order. Every change applies at once and is kept for every sign-in (~/.config/nfua/session/keyboard.json)." => {
            "До 4 розкладок. Перша — типова; клавіша перемикання перебирає їх у цьому порядку. Кожна зміна діє миттєво та зберігається для кожного входу (~/.config/nfua/session/keyboard.json)."
        }
        "+ Add layout..." => "+ Додати розкладку...",
        "Follow regional format" => "За регіональним форматом",
        "24-hour" => "24-годинний",
        "12-hour (AM / PM)" => "12-годинний (AM / PM)",
        "Monday" => "Понеділок",
        "Tuesday" => "Вівторок",
        "Wednesday" => "Середа",
        "Thursday" => "Четвер",
        "Friday" => "П'ятниця",
        "Saturday" => "Субота",
        "Sunday" => "Неділя",
        "Ukraine" => "Україна",
        "United States" => "Сполучені Штати",
        "United Kingdom" => "Велика Британія",
        "Germany" => "Німеччина",
        "Poland" => "Польща",
        "Canada" => "Канада",
        "France" => "Франція",
        "Japan" => "Японія",
        "Match system locale" => "Відповідати системній локалі",
        "Follow system locale" => "Як у системній локалі",
        "Metric (km, °C, kg)" => "Метрична (км, °C, кг)",
        "Imperial (mi, °F, lb)" => "Імперська (милі, °F, фунти)",
        "Stored in ~/.config/nfua/shell/region.json → clock." => {
            "Зберігається в ~/.config/nfua/shell/region.json → clock."
        }
        "Stored in ~/.config/nfua/shell/region.json → week_start." => {
            "Зберігається в ~/.config/nfua/shell/region.json → week_start."
        }
        "Stored in ~/.config/nfua/shell/region.json → country." => {
            "Зберігається в ~/.config/nfua/shell/region.json → country."
        }
        "Populated dynamically from installed system locales (locale -a)." => {
            "Заповнюється динамічно зі встановлених системних локалей (locale -a)."
        }
        "Date format" => "Формат дати",
        "Time format" => "Формат часу",
        "First day of week" => "Перший день тижня",
        "Measurement units" => "Одиниці вимірювання",
        "Numbers preview" => "Попередній перегляд чисел",
        "Units preview" => "Попередній перегляд одиниць",
        "Live date preview" => "Перегляд дати наживо",
        "Live time preview" => "Перегляд часу наживо",
        "Keyboard layouts & input switching" => "Розкладки клавіатури та перемикання мови вводу",
        "Reading active XKB keyboard layouts (setxkbmap -query)..." => {
            "Читання активних розкладок XKB (setxkbmap -query)..."
        }
        "Reading active XKB layouts (setxkbmap -query)..." => {
            "Читання активних розкладок XKB (setxkbmap -query)..."
        }
        "Reading keyboard layouts (setxkbmap -query)..." => {
            "Читання розкладок клавіатури (setxkbmap -query)..."
        }
        "Reading PipeWire / PulseAudio devices (pactl)..." => {
            "Читання пристроїв PipeWire / PulseAudio (pactl)..."
        }
        "Match your monitor OSD setting. Tip: on uncomposited Linux with stable high FPS, keeping VRR Off (here and in your monitor OSD) usually feels just as smooth with the lowest possible input lag." => {
            "Має відповідати налаштуванню в меню монітора (OSD). Порада: на Linux без композитингу зі стабільним високим FPS вимкнений VRR (і тут, і в меню монітора) дає таку ж плавність із мінімальною затримкою введення."
        }
        "Region & number, date, and time formats" => {
            "Регіон і формати чисел, дати та часу"
        }
        "POSIX locale" => "Локаль POSIX",
        "24h / 12h clock" => "24- / 12-годинний годинник",
        "Number format" => "Формат чисел",
        "Active shell locale" => "Активна локаль оболонки",
        "Active system LANG" => "Активна системна LANG",
        "Installed system locales" => "Встановлені системні локалі",
        "LTR" => "Зліва направо (LTR)",
        "RTL" => "Справа наліво (RTL)",
        "Fcitx5 IME" => "Fcitx5 IME",
        "Noto Fonts" => "Шрифти Noto",
        "Optional Language Input & Fonts Pack" => {
            "Додатковий пакет вводу та шрифтів"
        }
        "Install Input & Fonts Pack..." => "Встановити пакет вводу та шрифтів...",
        "Persisted in ~/.config/nfua/locale.json. Supports 111 global languages with live shell preview and RTL script support." => {
            "Зберігається в ~/.config/nfua/locale.json. Підтримує 111 мов світу з попереднім переглядом оболонки наживо та підтримкою письма справа наліво (RTL)."
        }
        "Turns the number pad's NumLock on when you sign in." => {
            "Вмикає NumLock на цифровій клавіатурі під час входу."
        }
        "Applied right away; apps started earlier pick it up when they restart." => {
            "Застосовується миттєво; раніше запущені програми підхоплять зміну після перезапуску."
        }
        "Keyboard layouts" => "Розкладки клавіатури",
        "Switch layouts with" => "Перемикання розкладок",
        "Caps Lock key" => "Клавіша Caps Lock",
        "NumLock at sign-in" => "NumLock під час входу",
        "Keeps the system clock synced with network time servers via timedatectl set-ntp." => {
            "Синхронізує системний годинник із мережевими серверами часу через timedatectl set-ntp."
        }
        "Applied via: timedatectl set-ntp true|false" => {
            "Застосовується через: timedatectl set-ntp true|false"
        }
        "Applied to the whole system via timedatectl set-timezone (asks for your password)." => {
            "Застосовується до всієї системи через timedatectl set-timezone (запитує пароль)."
        }
        "Useful when dual-booting with another OS that expects local time in the BIOS/RTC clock." => {
            "Корисно для подвійного завантаження з іншою ОС, яка очікує місцевий час у годиннику BIOS/RTC."
        }
        "Applied via: timedatectl set-local-rtc 1|0" => {
            "Застосовується через: timedatectl set-local-rtc 1|0"
        }

        // Accessibility (a11y-vision)
        "Visual & Focus Aids" => "Візуальні засоби та фокус",
        "Color Filters (Color Vision)" => "Колірні фільтри (сприйняття кольорів)",
        "LMS Daltonization shifts lost red-green or blue-yellow contrast onto visible color channels with a real-time swatch & status preview." => {
            "Дальтонізація LMS переносить втрачений червоно-зелений або синьо-жовтий контраст у видимі колірні канали з переглядом зразків і індикаторів у реальному часі."
        }
        "Color filter mode" => "Режим колірного фільтра",
        "Filter strength" => "Інтенсивність фільтра",
        "Live Visual Preview" => "Візуальний перегляд наживо",
        "Identity (No filter)" => "Без змін (фільтр вимкнено)",
        "Stored in: ~/.config/nfua/shell/a11y.json (color_vision_mode, color_vision_strength)" => {
            "Зберігається в: ~/.config/nfua/shell/a11y.json (color_vision_mode, color_vision_strength)"
        }
        "Screen Reader & AT-SPI2 Bridge" => "Екранний диктор і міст AT-SPI2",
        "Screen Reader announcements" => "Оголошення екранного диктора",
        "AT-SPI2 Accessibility Bridge" => "Міст доступності AT-SPI2",
        "Speech Rate" => "Швидкість мовлення",
        "Orca Screen Reader" => "Екранний диктор Orca",
        "Bridge Active" => "Міст активний",
        "Optional APT Pack" => "Додатковий пакет APT",
        "Install Orca Screen Reader..." => "Встановити екранний диктор Orca...",
        "Announces focused controls, dialogs, and live status regions over Speech Dispatcher (SSIP)." => {
            "Озвучує елементи керування у фокусі, діалоги та динамічні області стану через Speech Dispatcher (SSIP)."
        }
        "Exposes the pure-Rust semantic widget tree on org.a11y.Bus for assistive tools (0.5 ns idle gate when off)." => {
            "Надає семантичне дерево віджетів на чистому Rust у шині org.a11y.Bus для допоміжних засобів (затримка 0,5 нс у режимі простою)."
        }
        "Adjusts Speech Dispatcher speaking speed (-100 slowest to +100 fastest)." => {
            "Регулює швидкість мовлення Speech Dispatcher (від -100 найповільніше до +100 найшвидше)."
        }
        "On-demand screen reader & speech bundle (kept optional so the base OS stays lean):" => {
            "Додатковий набір екранного диктора та синтезу мовлення (не обов'язковий, щоб базова система залишалася легкою):"
        }
        "Stored in: ~/.config/nfua/shell/a11y.json (screen_reader, atspi_bridge, speech_rate)" => {
            "Зберігається в: ~/.config/nfua/shell/a11y.json (screen_reader, atspi_bridge, speech_rate)"
        }
        "High Contrast Mode" => "Режим високої контрастності",
        "Always Show Keyboard Focus Rings" => "Завжди показувати рамку фокуса клавіатури",
        "Reduce Motion" => "Зменшити анімації та рух",
        "Boosts borders, selection outlines, and text contrast across NFUA OS shell surfaces." => {
            "Підсилює межі, контури виділення та контрастність тексту на поверхнях оболонки NFUA OS."
        }
        "Keeps high-visibility keyboard focus outlines visible even after pointer interactions." => {
            "Зберігає чіткі контури фокуса клавіатури видимими навіть після дій мишею."
        }
        "Minimizes window springs, animated scene motion, and transition effects." => {
            "Мінімізує пружну анімацію вікон, рух живих сцен і ефекти переходів."
        }
        "Stored in: ~/.config/nfua/shell/a11y.json (high_contrast, always_show_focus_ring, reduce_motion)" => {
            "Зберігається в: ~/.config/nfua/shell/a11y.json (high_contrast, always_show_focus_ring, reduce_motion)"
        }
        "Sticky Keys" => "Липкі клавіші",
        "Slow Keys" => "Повільні клавіші",
        "Bounce Keys" => "Захист від повторних натискань (Bounce Keys)",
        "Mouse Keys" => "Керування вказівником з клавіатури",
        "Set in the X server (XKB) until you sign out" => {
            "Застосовано в X-сервері (XKB) до виходу із сеансу"
        }
        "Stored in: ~/.config/nfua/session/config.json (a11y_...)" => {
            "Зберігається в: ~/.config/nfua/session/config.json (a11y_...)"
        }
        "Press Shift, Ctrl, or Alt one key at a time instead of holding them together." => {
            "Натискайте Shift, Ctrl або Alt по одній клавіші замість одночасного утримання."
        }
        "Requires holding a key briefly before it registers to prevent accidental presses." => {
            "Вимагає короткого утримання клавіші для спрацювання, щоб уникнути випадкових натискань."
        }
        "Ignores fast accidental duplicate key presses." => {
            "Ігнорує швидкі випадкові повторні натискання тієї самої клавіші."
        }
        "Lets the numeric keypad move the mouse cursor." => {
            "Дозволяє рухати вказівник миші за допомогою цифрової клавіатури."
        }
        "Stored in: xfconf accessibility /StickyKeys" => {
            "Зберігається в: xfconf accessibility /StickyKeys"
        }
        "Stored in: xfconf accessibility /SlowKeys" => {
            "Зберігається в: xfconf accessibility /SlowKeys"
        }
        "Stored in: xfconf accessibility /BounceKeys" => {
            "Зберігається в: xfconf accessibility /BounceKeys"
        }
        "Stored in: xfconf accessibility /MouseKeys" => {
            "Зберігається в: xfconf accessibility /MouseKeys"
        }

        // Update auto & Battery & Laptop & Performance & GPU & CPU
        "Off on this PC until you turn it on." => {
            "Вимкнено на цьому ПК, доки ви не увімкнете їх."
        }
        "Checking automatic update settings…" => {
            "Перевірка параметрів автоматичних оновлень…"
        }
        "Waits automatically during Game Mode, battery power, or metered connections." => {
            "Автоматично чекає під час Ігрового режиму, роботи від батареї або лімітного з'єднання."
        }
        "Backed by: nfua-install --updates auto on|off" => {
            "Забезпечується через: nfua-install --updates auto on|off"
        }
        "Every day" => "Щодня",
        "Once a week" => "Раз на тиждень",
        "All updates" => "Усі оновлення",
        "Security updates only" => "Лише оновлення безпеки",
        "Check and install" => "Перевіряти та встановлювати",
        "Check and tell me" => "Перевіряти та повідомляти",
        "Local time for daily or weekly scheduled checks." => {
            "Місцевий час для щоденних або щотижневих запланованих перевірок."
        }
        "APT::Periodic switches" => "Перемикачі APT::Periodic",
        "Release upgrade prompt" => "Підказка оновлення випуску",
        "Auto-update timer" => "Таймер автооновлення",
        "DDC/CI" => "DDC/CI",
        "Sends brightness via brightness-toggle / nfua-osd when DDC/CI is available." => {
            "Керує яскравістю через brightness-toggle / nfua-osd, коли доступний DDC/CI."
        }
        "Mutes the active default playback sink via pactl set-sink-mute." => {
            "Вимикає звук основного пристрою відтворення через pactl set-sink-mute."
        }
        "Mutes the active default recording source via pactl set-source-mute." => {
            "Вимикає звук основного пристрою запису через pactl set-source-mute."
        }
        "Always shown while moving and resizing (NFUA window manager)" => {
            "Завжди показується під час переміщення та зміни розміру (віконний менеджер NFUA)"
        }
        "Keep windows visible instead of showing an outline while moving them." => {
            "Показувати вміст вікна замість рамки під час переміщення."
        }
        "Stored in: xfconf xfwm4 /general/box_move" => {
            "Зберігається в: xfconf xfwm4 /general/box_move"
        }
        "Keep windows visible instead of showing an outline while resizing them." => {
            "Показувати вміст вікна замість рамки під час зміни розміру."
        }
        "Stored in: xfconf xfwm4 /general/box_resize" => {
            "Зберігається в: xfconf xfwm4 /general/box_resize"
        }
        "Off sets drives.autoplay to \"nothing\"; On restores \"ask\"." => {
            "Вимк. встановлює drives.autoplay = \"nothing\"; Увімк. повертає \"ask\"."
        }
        "Stored in: ~/.config/nfua/taskbar/config.json → drives.autoplay" => {
            "Зберігається в: ~/.config/nfua/taskbar/config.json → drives.autoplay"
        }
        "Reading /sys/class/power_supply..." => "Читання /sys/class/power_supply...",
        "Lowers power consumption via power-profiles-daemon (powerprofilesctl set power-saver / balanced)." => {
            "Знижує енергоспоживання через power-profiles-daemon (powerprofilesctl set power-saver / balanced)."
        }
        "Applied via: powerprofilesctl set power-saver" => {
            "Застосовується через: powerprofilesctl set power-saver"
        }
        "100% (no limit)" => "100% (без обмеження)",
        "80% (recommended)" => "80% (рекомендовано)",
        "100% (full)" => "100% (повний заряд)",
        "~60% (conservation)" => "~60% (режим збереження)",
        "Preserves long-term battery capacity via io.github.nfuaos.ChargeLimit1." => {
            "Зберігає довготривалу ємність батареї через io.github.nfuaos.ChargeLimit1."
        }
        "Detecting laptop drivers (/sys/devices/platform, /sys/class/powercap)..." => {
            "Визначення драйверів ноутбука (/sys/devices/platform, /sys/class/powercap)..."
        }
        "Model" => "Модель",
        "Not reported" => "Не повідомлено",
        "Detected controls" => "Виявлені засоби керування",
        "Laptop" => "Ноутбук",
        "This computer does not report laptop battery or vendor controls." => {
            "Цей комп'ютер не повідомляє про батарею ноутбука чи фірмові модулі керування."
        }
        "Cooling & fan profile" => "Охолодження та профіль вентилятора",
        "CPU power limit (max performance)" => {
            "Ліміт потужності CPU (максимальна продуктивність)"
        }
        "Unlock manufacturer CPU power throttle (PL1)" => {
            "Зняти заводське обмеження потужності CPU (PL1)"
        }
        "Applied via: /sys/class/powercap/intel-rapl-mmio:0 (+ intel-rapl:0, never lowered) and a boot unit" => {
            "Застосовується через: /sys/class/powercap/intel-rapl-mmio:0 (+ intel-rapl:0, без заниження) та службу завантаження"
        }
        "Applied via: /sys/class/powercap/intel-rapl:0 and a boot unit" => {
            "Застосовується через: /sys/class/powercap/intel-rapl:0 та службу завантаження"
        }
        "Pauses the conservative thermal daemon and raises the CPU wattage cap to the processor's rated TDP for higher sustained gaming performance. Fans run louder and the chassis gets warmer; hardware thermal protection (~100°C) stays active." => {
            "Призупиняє консервативний тепловий демон і піднімає ліміт потужності CPU до номінального TDP процесора для вищої стабільної ігрової продуктивності. Вентилятори працюватимуть голосніше, а корпус нагріватиметься більше; апаратний теплозахист (~100°C) залишається активним."
        }
        "Battery charge limit" => "Ліміт заряду батареї",
        "Charges to 100% (no limit)" => "Заряджається до 100% (без обмеження)",
        "Current limit: unknown" => "Поточний ліміт: невідомо",
        "Keeping the battery below full most of the time slows its wear. Kept for every start." => {
            "Обмеження повного заряду більшість часу сповільнює знос батареї. Зберігається при кожному запуску."
        }
        "Display & graphics fixes" => "Виправлення дисплея та графіки",
        "Fix Intel laptop screen & window freezing (disable Panel Self-Refresh)" => {
            "Виправити зависання екрана та вікон на ноутбуках Intel (вимкнути Panel Self-Refresh)"
        }
        "Fixes visual freezes on Intel eDP laptop displays where windows stop updating until you move the mouse (writes i915.enable_psr=0)." => {
            "Усуває візуальні зависання на вбудованих дисплеях Intel eDP, коли вікна не оновлюються до руху мишею (записує i915.enable_psr=0)."
        }
        "Stored in: /etc/modprobe.d/99-nfua-intel-no-psr.conf (initramfs updated)" => {
            "Зберігається в: /etc/modprobe.d/99-nfua-intel-no-psr.conf (initramfs оновлено)"
        }
        "Restart required to apply" => "Для застосування потрібне перезавантаження",
        "Hardware extras" => "Додаткові параметри обладнання",
        "Reading CPU mitigations (nfua-sysprop / /proc/cmdline)..." => {
            "Читання захисних механізмів CPU (nfua-sysprop / /proc/cmdline)..."
        }
        "Current boot" => "Поточне завантаження",
        "Next boot" => "Наступне завантаження",
        "CPU vulnerabilities" => "Вразливості CPU",
        "External GRUB override" => "Зовнішнє перевизначення GRUB",
        "On — Safe Default (recommended)" => "Увімк. — Безпечно типово (рекомендовано)",
        "Off — Max Performance (mitigations=off)" => {
            "Вимк. — Макс. продуктивність (mitigations=off)"
        }
        "On — Safe Default" => "Увімк. — Безпечно типово",
        "Off — Max Performance" => "Вимк. — Макс. продуктивність",
        "Trade-off: Mitigations guard against speculative-execution leaks (Spectre/Meltdown/MDS). Changing writes GRUB config via nfua-sysprop and applies after reboot." => {
            "Компроміс: механізми захисту захищають від витоків спекулятивного виконання (Spectre/Meltdown/MDS). Зміна записує конфігурацію GRUB через nfua-sysprop і діє після перезавантаження."
        }
        "Apply change" => "Застосувати зміну",
        "Reading /proc/meminfo & /sys/block/zram*..." => {
            "Читання /proc/meminfo і /sys/block/zram*..."
        }
        "Physical RAM" => "Фізична ОЗП",
        "Swap" => "Підкачка (Swap)",
        "No swap active" => "Підкачка не активна",
        "ZRAM devices" => "Пристрої ZRAM",
        "No active ZRAM swap devices" => "Немає активних пристроїв ZRAM",
        "Kernel VM tuning" => "Параметри віртуальної пам'яті ядра",

        // GPU / CPU Clocks
        "Power Limit (Watts)" => "Ліміт потужності (Вт)",
        "Active limit" => "Активний ліміт",
        "Allowed range" => "Допустимий діапазон",
        "Boot persistence" => "Застосування при старті",
        "Not persisted at boot" => "Не зберігається при запуску",
        "Target power limit" => "Цільовий ліміт потужності",
        "Default" => "Типово",
        "−10 W" => "−10 Вт",
        "+10 W" => "+10 Вт",
        "−250 MHz" => "−250 МГц",
        "+250 MHz" => "+250 МГц",
        "−50 MHz" => "−50 МГц",
        "+50 MHz" => "+50 МГц",
        "−100 MHz" => "−100 МГц",
        "+100 MHz" => "+100 МГц",
        "Applying GPU settings... confirm the password prompt (Polkit) if one appears." => {
            "Застосування параметрів GPU... підтвердьте запит пароля (Polkit), якщо він з'явиться."
        }
        "Reading GPU telemetry and clocks (GPU helper / nvidia-smi)..." => {
            "Читання телеметрії та частот GPU (помічник GPU / nvidia-smi)..."
        }
        "Desktop Snappiness — VRAM Idle Floor (Anti-Jelly)" => {
            "Чуйність інтерфейсу — Мінімальна частота VRAM (Анти-желе)"
        }
        "The driver lowers VRAM clocks freely when idle (lowest power)." => {
            "Драйвер вільно знижує частоту VRAM у простої (мінімальне енергоспоживання)."
        }
        "VRAM idle floor" => "Нижній поріг VRAM",
        "Core Clock Cap (Optional Efficiency / Cool & Quiet)" => {
            "Обмеження частоти ядра (Ефективність / Тиша й прохолода)"
        }
        "Unlimited (Stock)" => "Без обмежень (Сток)",
        "Cap Max Core" => "Обмежити макс. частоту ядра",
        "Maximum core clock" => "Максимальна частота ядра",
        "The core boosts as high as the card allows." => {
            "Ядро розганяється наскільки дозволяє відеокарта."
        }
        "PowerMizer Mode (Zero-Root, On the Fly)" => {
            "Режим PowerMizer (Без root, на льоту)"
        }
        "Prefer Max Performance (1)" => "Макс. продуктивність (1)",
        "Adaptive (0)" => "Адаптивний (0)",
        "Max Performance (1)" => "Макс. продуктивність (1)",
        "Auto (2)" => "Авто (2)",
        "Applies at once through nvidia-settings (no password). Max Performance keeps clocks high while apps run." => {
            "Застосовується миттєво через nvidia-settings (без пароля). «Макс. продуктивність» утримує високі частоти під час роботи програм."
        }
        "Follow Power Plan automatically" => {
            "Автоматично дотримуватися схеми живлення"
        }
        "Saved for the power plan switch: Power saver → Adaptive, Balanced → Auto, High performance → Max Performance." => {
            "Збережено для перемикання схем живлення: Економія → Адаптивний, Збалансована → Авто, Висока продуктивність → Макс. продуктивність."
        }
        "Stored in: ~/.config/nfua/settings/gpu.json → powermizer_mode, powermizer_follow_plan" => {
            "Зберігається в: ~/.config/nfua/settings/gpu.json → powermizer_mode, powermizer_follow_plan"
        }
        "Boot Persistence" => "Застосування під час завантаження",
        "Apply at boot (AC power only — skips automatically on laptop battery)" => {
            "Застосовувати при старті (лише від мережі — автоматично пропускається на батареї ноутбука)"
        }
        "Stored by the GPU helper (io.github.nfuaos.Gpu1) as a boot step." => {
            "Зберігається помічником GPU (io.github.nfuaos.Gpu1) як крок завантаження."
        }
        "Apply Clocks" => "Застосувати частоти",
        "Reset to Stock" => "Скинути до стокових",
        "Read-only: the GPU helper (io.github.nfuaos.Gpu1) is not installed or does not support clocks yet. Live numbers come from nvidia-smi; PowerMizer above still works." => {
            "Лише читання: помічник GPU (io.github.nfuaos.Gpu1) не встановлений або ще не підтримує частоти. Дані наживо надходять з nvidia-smi; PowerMizer вище працює."
        }
        "Detecting graphics cards (sysfs, no card is woken up)..." => {
            "Пошук відеокарт (sysfs, сплячі карти не пробуджуються)..."
        }
        "No GPU detected" => "GPU не виявлено",
        "1 GPU detected" => "Виявлено 1 GPU",
        "Hybrid graphics · RTD3-safe" => "Гібридна графіка · безпечно для RTD3",
        "Graphics" => "Графіка",
        "No graphics card was found under /sys/class/drm." => {
            "У /sys/class/drm не знайдено жодної відеокарти."
        }
        "GPU" => "Відеокарта",
        "Power State" => "Стан живлення",
        "The kernel has put this card to sleep to save battery. Settings does not wake it just to read numbers; start a game or app on it, then press Refresh." => {
            "Ядро приспало цю відеокарту для економії батареї. Параметри не пробуджують її лише для зчитування чисел; запустіть на ній гру або програму й натисніть «Оновити»."
        }
        "DPM Performance Mode" => "Режим продуктивності DPM",
        "Intel GT clocks are shown read-only. The driver scales them between the allowed range on its own; the power plan (Power & sleep) decides how eagerly the whole chip boosts." => {
            "Частоти Intel GT показані лише для читання. Драйвер сам регулює їх у допустимих межах; схема живлення (Живлення і сон) визначає, наскільки агресивно розганяється чип."
        }
        "No live numbers: the GPU helper and nvidia-smi did not answer." => {
            "Немає даних наживо: помічник GPU і nvidia-smi не відповіли."
        }
        "This card has no tuning controls here; its driver manages the clocks." => {
            "Для цієї карти тут немає параметрів керування; її драйвер сам керує частотами."
        }
        "Reading CPU clocks (helper / sysfs)..." => {
            "Читання частот CPU (помічник / sysfs)..."
        }
        "CPU Downclock Presets" => "Пресети мінімальної частоти CPU",
        "Stock: the driver's own range and defaults." => {
            "Сток: стандартний діапазон і типові налаштування драйвера."
        }
        "Lowest floor, power-saving EPP and Turbo off: coolest and quietest." => {
            "Найнижчий поріг, енергоощадний EPP і вимкнений Turbo: найпрохолодніше та найтихіше."
        }
        "Your own floor, cap, governor, EPP and Turbo." => {
            "Власний нижній поріг, верхнє обмеження, governor, EPP та Turbo."
        }
        "Minimum clock floor" => "Мінімальний поріг частоти",
        "Maximum clock cap" => "Максимальне обмеження частоти",
        "Turbo Boost" => "Turbo Boost",
        "Lets the cores run above their base clock when there is thermal headroom." => {
            "Дозволяє ядрам працювати вище базової частоти, якщо є запас за температурою."
        }
        "Governor" => "Регулятор (Governor)",
        "Energy Performance Preference (EPP)" => {
            "Профіль енергоефективності (EPP)"
        }
        "Stored by the helper (io.github.nfuaos.Gpu1.SetCpuClockPolicy) as a boot step." => {
            "Зберігається помічником (io.github.nfuaos.Gpu1.SetCpuClockPolicy) як крок завантаження."
        }
        "Apply CPU Clocks" => "Застосувати частоти CPU",
        "Read-only: the helper (io.github.nfuaos.Gpu1) does not offer CPU clock control yet. Live numbers come straight from sysfs." => {
            "Лише читання: помічник (io.github.nfuaos.Gpu1) ще не підтримує керування частотами CPU. Числа наживо зчитуються напряму із sysfs."
        }
        "Applying CPU clocks... confirm the password prompt (Polkit) if one appears." => {
            "Застосування частот CPU... підтвердьте запит пароля (Polkit), якщо він з'явиться."
        }

        // Mouse & Wheel & Touchpad & Default apps & Network & Gaming & Accounts
        "Active keyboard layouts" => "Активні розкладки клавіатури",
        "No layouts reported by the X server" => {
            "X-сервер не повідомив про жодну розкладку"
        }
        "Off: middle-click does not paste highlighted text into terminals or apps." => {
            "Вимк.: клацання середньою кнопкою не вставляє виділений текст у термінали чи програми."
        }
        "Stored in: session XSETTINGS Gtk/EnablePrimaryPaste + ~/.config/gtk-3.0 and gtk-4.0 settings.ini" => {
            "Зберігається в: сесійному XSETTINGS Gtk/EnablePrimaryPaste + settings.ini у ~/.config/gtk-3.0 і gtk-4.0"
        }
        "Scroll wheel (nfua-scroll)" => "Коліщатко прокрутки (nfua-scroll)",
        "When on, nfua-scroll scales each mouse wheel notch by the line count below." => {
            "Коли увімкнено, nfua-scroll масштабує кожен клац коліщатка миші на вказану нижче кількість рядків."
        }
        "Applied via: nfua-scroll --enable | --disable" => {
            "Застосовується через: nfua-scroll --enable | --disable"
        }
        "Applied immediately via nfua-scroll --set lines=N." => {
            "Застосовується миттєво через nfua-scroll --set lines=N."
        }
        "Keeps Ctrl+wheel zoom and Shift+wheel stepping precise (1 notch = 1 step)." => {
            "Зберігає точність масштабування Ctrl+коліщатко та прокрутки Shift+коліщатко (1 клац = 1 крок)."
        }
        "Applied via: nfua-scroll --set modifier_once=true|false" => {
            "Застосовується через: nfua-scroll --set modifier_once=true|false"
        }
        "Detected pointer(s)" => "Виявлені маніпулятори",
        "Reading automatic sign-in state (nfua-accounts)..." => {
            "Читання стану автоматичного входу (nfua-accounts)..."
        }
        "Sign in automatically on startup" => "Автоматичний вхід під час запуску",
        "Applied via: nfua-accounts --autologin on|off <user> --yes" => {
            "Застосовується через: nfua-accounts --autologin on|off <user> --yes"
        }
        "Reading account details (nfua-accounts)..." => {
            "Читання даних облікового запису (nfua-accounts)..."
        }
        "Username" => "Ім'я користувача",
        "Account type" => "Тип облікового запису",
        "Account picture" => "Зображення облікового запису",
        "Custom picture set" => "Встановлено власне зображення",
        "Default avatar" => "Стандартний аватар",
        "Account" => "Обліковий запис",
        "Current user details unavailable" => "Дані поточного користувача недоступні",
        "Reading local accounts (nfua-accounts)..." => {
            "Читання локальних облікових записів (nfua-accounts)..."
        }
        "Other users" => "Інші користувачі",
        "No other local user accounts on this PC." => {
            "На цьому ПК немає інших локальних облікових записів."
        }
        "Reading system clock & timezone (timedatectl)..." => {
            "Читання системного годинника та часового поясу (timedatectl)..."
        }
        "Current date & time" => "Поточні дата й час",
        "Clock synchronisation" => "Синхронізація годинника",
        "Synchronised (NTP active)" => "Синхронізовано (NTP активний)",
        "NTP enabled (syncing)" => "NTP увімкнено (триває синхронізація)",
        "Manual (NTP off)" => "Вручну (NTP вимкнено)",
        "Lock Default Apps" => "Заблокувати типові програми",
        "Installers and updates cannot change your default apps: your choices are put back. Changes you make on this page are kept." => {
            "Інсталятори та оновлення не зможуть змінити ваші типові програми: вибір автоматично відновиться. Зміни на цій сторінці зберігаються."
        }
        "Stored in: ~/.config/nfua/settings/default-apps-lock.json" => {
            "Зберігається в: ~/.config/nfua/settings/default-apps-lock.json"
        }
        "Reading default applications (gio mime)..." => {
            "Читання типових програм (gio mime)..."
        }
        "Reading network adapters (nmcli / ip / sysfs)..." => {
            "Читання мережевих адаптерів (nmcli / ip / sysfs)..."
        }
        "Adapters" => "Адаптери",
        "No physical Ethernet or Wi-Fi adapters detected." => {
            "Фізичних адаптерів Ethernet чи Wi-Fi не виявлено."
        }
        "Interface" => "Інтерфейс",
        "Status" => "Стан",
        "IPv4 address" => "Адреса IPv4",
        "Default gateway" => "Основний шлюз",
        "DNS servers" => "Сервери DNS",
        "MAC address" => "MAC-адреса",
        "Checking Steam config.vdf..." => "Перевірка Steam config.vdf...",
        "Steam Shader Pre-Caching" => "Попереднє кешування шейдерів Steam",
        "Steam is not installed (config.vdf not found)" => {
            "Steam не встановлений (config.vdf не знайдено)"
        }
        "Shader Pre-Caching" => "Кешування шейдерів",
        "Enabled" => "Увімкнено",
        "Steam status" => "Стан Steam",
        "Running (close Steam before editing config.vdf)" => {
            "Запущений (закрийте Steam перед редагуванням config.vdf)"
        }
        "Not running" => "Не запущений",
        "Config file" => "Файл конфігурації",
        "Querying nfua-gamemode --status..." => "Запит nfua-gamemode --status...",
        "Live status" => "Стан наживо",
        "Querying nfua-presets --status..." => "Запит nfua-presets --status...",
        "Preset Wheel" => "Колесо пресетів",
        "Reading the monitor's refresh rate..." => {
            "Читання частоти оновлення монітора..."
        }
        "Smooth Gaming (Refresh - 3 FPS + VSync)" => {
            "Плавна гра (Частота - 3 FPS + VSync)"
        }
        "Caps games just below the monitor's refresh rate: no tearing, low latency, even frame pacing. Uses ~/.config/framepace/config, which running games pick up within 250 ms, no restart needed." => {
            "Обмежує частоту кадрів трохи нижче частоти монітора: без розривів кадру, з низькою затримкою та рівним часом кадру. Використовує ~/.config/framepace/config — запущені ігри підхоплюють зміни за 250 мс без перезапуску."
        }
        "Device" => "Пристрій",
        "Touchpad" => "Сенсорна панель",
        "No touchpad device detected." => "Сенсорну панель не виявлено.",
        "Touchpad enabled" => "Сенсорну панель увімкнено",
        "Enable or disable the built-in touchpad." => {
            "Увімкнути або вимкнути вбудовану сенсорну панель."
        }
        "Tap with a single finger to single-click" => "Дотик одним пальцем замість натискання",
        "Tap the touchpad lightly instead of pressing down to click." => {
            "Легко торкніться сенсорної панелі замість фізичного натискання."
        }
        "Natural scrolling" => "Природна прокрутка",
        "Scroll content in the same direction as your fingers move." => {
            "Прокручувати вміст у напрямку руху пальців."
        }
        "Turn touchpad off while typing (palm rejection)" => {
            "Вимикати сенсорну панель під час друку (захист від долоні)"
        }
        "Ignore accidental touchpad brushes while typing." => {
            "Ігнорувати випадкові дотики до сенсорної панелі під час набору тексту."
        }
        "Scanning /sys/class/bluetooth & rfkill..." => {
            "Сканування /sys/class/bluetooth та rfkill..."
        }
        "Bluetooth" => "Bluetooth",
        "No Bluetooth adapter found in /sys/class/bluetooth." => {
            "У /sys/class/bluetooth не знайдено жодного адаптера Bluetooth."
        }
        "Turned off by hardware switch (hard rfkill)" => {
            "Вимкнено апаратним перемикачем (hard rfkill)"
        }
        "Turned off (soft rfkill / airplane mode)" => {
            "Вимкнено програмно (soft rfkill / режим польоту)"
        }
        "Quiet" => "Тихо",
        "Quiet: no pop-ups, stays in Notification Center · Off: muted completely" => {
            "Тихо: без спливних вікон, лишається в Центрі сповіщень · Вимк.: повністю без звуку та вікон"
        }
        "Reading connected RandR outputs..." => "Читання підключених виходів RandR...",
        "Detecting..." => "Визначення...",
        "Default (driver auto)" => "Типово (автоматично драйвером)",
        "Fastest active display" => "Найшвидший активний дисплей",
        "Active GPU sync target" => "Активна ціль синхронізації GPU",
        "Pin GPU sync to fastest display (prevents 60 Hz lock)" => {
            "Прив'язати синхронізацію GPU до найшвидшого дисплея (усуває фіксацію 60 Гц)"
        }
        "Generates ~/.config/environment.d/60-nfua-display-sync.conf (__GL_SYNC_DISPLAY_DEVICE) when mixed refresh rates are detected." => {
            "Створює ~/.config/environment.d/60-nfua-display-sync.conf (__GL_SYNC_DISPLAY_DEVICE), коли виявлено різні частоти оновлення."
        }
        "Stored in: ~/.config/environment.d/60-nfua-display-sync.conf · ~/.config/nfua/settings/display-sync.json" => {
            "Зберігається в: ~/.config/environment.d/60-nfua-display-sync.conf · ~/.config/nfua/settings/display-sync.json"
        }
        "Match Secondary Monitor Scale" => "Узгодити масштаб додаткового монітора",

        // USB Topology
        "Refresh Ports" => "Оновити порти",
        "Scanning USB buses" => "Сканування шин USB",
        "Active buses" => "Активні шини",
        "Controllers" => "Контролери",
        "Clean Direct" => "Чистий прямий",
        "Devices" => "Пристрої",
        "Bottlenecks" => "Вузькі місця",
        "No USB root hubs found under /sys/bus/usb/devices." => {
            "У /sys/bus/usb/devices не знайдено кореневих концентраторів USB."
        }
        "CLEAN DIRECT" => "ЧИСТИЙ ПРЯМИЙ",
        "SHARED BUS" => "СПІЛЬНА ШИНА",
        "BOTTLENECK" => "ВУЗЬКЕ МІСЦЕ",
        "EMPTY" => "ПОРОЖНІЙ",
        "Always Awake" => "Завжди активний",
        "Autosuspend" => "Автопризупинення",
        "WebHID Ready" => "Готово до WebHID",
        "No hidraw uaccess" => "Немає доступу hidraw uaccess",
        "Unknown speed" => "Невідома швидкість",
        "Read-only: sysfs, /proc/interrupts and /dev/hidraw, no root. Polling = fastest HID interrupt endpoint (bInterval). CPU-Direct controllers have the shortest path to the cores; keep a 4K/8K receiver alone on one." => {
            "Лише читання: sysfs, /proc/interrupts і /dev/hidraw, без root. Опитування = найшвидша кінцева точка переривань HID (bInterval). Прямі контролери CPU мають найкоротший шлях до ядер; тримайте приймач 4K/8K на одному такому контролері наодинці."
        }

        // Mouse Properties + Esports Pro
        "Esports Pro" => "Кіберспорт Pro",
        "Open Esports Pro Tester..." => "Тестер Кіберспорт Pro...",
        "Full proof tool..." => "Повний тест...",
        "Latency and frame-skip proof" => "Перевірка затримки та пропуску кадрів",
        "Shows on screen, in a form a camera can film, that every refresh is drawn, and measures your mouse's real report rate." => "Показує на екрані, так що це можна зняти камерою, що кожне оновлення відмальовано, і вимірює справжню частоту звітів миші.",
        "Wheel..." => "Коліщатко...",
        "Pointers..." => "Вказівники...",
        "Properties..." => "Властивості...",
        "Use Default" => "Типова схема",
        "Handwriting" => "Рукописне введення",
        "Unavailable" => "Недоступно",
        "Vertical Resize" => "Зміна розміру по вертикалі",
        "Horizontal Resize" => "Зміна розміру по горизонталі",
        "Diagonal Resize 1" => "Зміна розміру по діагоналі 1",
        "Diagonal Resize 2" => "Зміна розміру по діагоналі 2",
        "Move" => "Переміщення",
        "Alternate Select" => "Альтернативний вибір",
        "Link Select" => "Вибір посилання",
        "Click a cursor role to inspect its real bitmap preview. Press Apply or OK to activate." => {
            "Натисніть роль вказівника, щоб побачити його реальний растр. Натисніть «Застосувати» або «Гаразд» для активації."
        }
        "Select a pointer speed:" => "Виберіть швидкість руху вказівника:",
        "Esports Input Profile" => "Кіберспортивний профіль введення",
        "Fast Access" | "Quick Access" => "Швидкий доступ",
        "Show location of pointer when I press the CTRL key" => {
            "Позначати розташування вказівника при натисканні CTRL"
        }
        "Enable custom wheel scroll scaling" => {
            "Увімкнути власне масштабування прокрутки коліщатком"
        }
        "One step per notch while holding Ctrl / Alt / Shift" => {
            "Один крок на клац при утриманні Ctrl / Alt / Shift"
        }
        "Horizontal wheel tilt is passed straight through to each application; the wheel helper only scales vertical scrolling." => {
            "Горизонтальний нахил коліщатка передається напряму програмам; помічник коліщатка масштабує лише вертикальну прокрутку."
        }
        "ClickLock is not shown: nothing on this system holds the primary button down after a long press." => {
            "ClickLock не показано: у цій системі немає залипання основної кнопки після тривалого натискання."
        }
        "Mouse (libinput)" => "Миша (libinput)",
        "Mouse (evdev)" => "Миша (evdev)",
        "Pointing device" => "Координатний пристрій",
        "Floating pointer" => "Відключений вказівник",
        "This device is working properly." => "Цей пристрій працює належним чином.",
        "This device is currently disabled." => "Цей пристрій наразі вимкнений.",
        "No pointing device selected." => "Не вибрано жодного координатного пристрою.",
        "No pointer devices detected." => "Координатних пристроїв не виявлено.",
        "Polling Rate & Jitter (125 – 8000 Hz)" => {
            "Частота опитування та джитер (125 – 8000 Гц)"
        }
        "Peak" => "Пік",
        "Tier" => "Рівень",
        "Avg interval" => "Сер. інтервал",
        "P99 spike" => "Пік P99",
        "median interval" => "медіанний інтервал",
        "Move the mouse in fast circles" => "Швидко водіть мишею по колу",
        "Raw / Flatness Verifier (1:1 Accel Spotter)" => {
            "Перевірка сирого вводу / лінійності 1:1 (без акселерації)"
        }
        "Sweep slowly, then flick fast" => "Проведіть повільно, потім різко флікніть",
        "Raw \u{0394}" => "Сирий Δ",
        "Screen \u{0394}" => "Екран Δ",
        "Gain" => "Коеф.",
        "Slow" => "Повільно",
        "Fast" => "Швидко",
        "Fast/Slow" => "Швидко/Пов.",
        "Reset Test" => "Скинути тест",
        "Hardware & Kernel Esports Spotter" => {
            "Кіберспортивна перевірка обладнання та ядра"
        }
        "Not scanned" => "Не скановано",
        "No USB mouse or receiver found" => {
            "USB-мишу або приймач не знайдено"
        }
        "USB bus" => "Шина USB",
        "USB Ports" => "Порти USB",
        "Accel" => "Акселер.",
        "No libinput mouse" => "Немає миші libinput",
        "Pure Flat (0.00)" => "Чисто плаский (0.00)",
        "Force Pure Flat 1:1" => "Увімкнути чистий 1:1",
        "USB power" => "Живлення USB",
        "Always Awake (on)" => "Завжди активний (on)",
        "HID access" => "Доступ HID",
        "WebHID / Wine Ready (hidraw read/write)" => {
            "Готово до WebHID / Wine (читання/запис hidraw)"
        }
        "No hidraw uaccess (configurators cannot connect)" => {
            "Немає доступу hidraw uaccess (конфігуратори не зможуть підключитись)"
        }
        "No hidraw node for this device" => "Для цього пристрою немає вузла hidraw",
        "Window contents" => "Вміст вікна",
        "Scroll / paste" => "Прокрутка / вставка",
        "Wheel helper unknown" => "Стан помічника невідомий",
        "paste on" => "вставка увімк.",
        "paste off" => "вставка вимк.",
        "live" => "наживо",

        // Night Light location preset cities
        "Dublin" => "Дублін",
        "Amsterdam" => "Амстердам",
        "Brussels" => "Брюссель",
        "Madrid" => "Мадрид",
        "Lisbon" => "Лісабон",
        "Rome" => "Рим",
        "Zurich" => "Цюрих",
        "Vienna" => "Відень",
        "Prague" => "Прага",
        "Budapest" => "Будапешт",
        "Bucharest" => "Бухарест",
        "Chisinau" => "Кишинів",
        "Vilnius" => "Вільнюс",
        "Riga" => "Рига",
        "Tallinn" => "Таллінн",
        "Helsinki" => "Гельсінкі",
        "Stockholm" => "Стокгольм",
        "Oslo" => "Осло",
        "Copenhagen" => "Копенгаген",
        "Athens" => "Афіни",
        "Istanbul" => "Стамбул",
        "Toronto" => "Торонто",
        "Chicago" => "Чикаго",
        "Denver" => "Денвер",
        "Phoenix" => "Фінікс",
        "Los Angeles" => "Лос-Анджелес",
        "Vancouver" => "Ванкувер",
        "Mexico City" => "Мехіко",
        "Sao Paulo" => "Сан-Паулу",
        "Buenos Aires" => "Буенос-Айрес",
        "Cairo" => "Каїр",
        "Johannesburg" => "Йоганнесбург",
        "Dubai" => "Дубай",
        "New Delhi" => "Нью-Делі",
        "Singapore" => "Сінгапур",
        "Hong Kong" => "Гонконг",
        "Sydney" => "Сідней",
        "Melbourne" => "Мельбурн",
        "Auckland" => "Окленд",

        // Multi-language dynamic templates & refactored formatter strings
        "NFUA Settings" => "Параметри NFUA",
        "1.0.0 (Native Rust)" => "1.0.0 (Нативний Rust)",
        "Fast native X11 Settings Hub & Classic Control Panel > System." => "Швидкий нативний центр параметрів X11 та класична Панель керування > Система.",
        "12 categories & 66 sub-pages matching SETTINGS-MAP.md" => "12 категорій і 66 підсторінок згідно з SETTINGS-MAP.md",
        "Sub-millisecond search & zero-stall async system probes" => "Субмілісекундний пошук і миттєві асинхронні опитування системи",
        "Live Wallpapers Phase 2 & Classic System ELO Card" => "Живі шпалери Phase 2 і картка індексу продуктивності ELO",
        "Go back" => "Повернутися назад",
        "Refresh live settings" => "Оновити живі параметри",
        "About NFUA Settings" => "Про Параметри NFUA",
        "Close search / Exit" => "Закрити пошук / Вийти",
        "NFUA OS — Public Domain (Unlicense / CC0 1.0)" => "NFUA OS — Суспільне надбання (Unlicense / CC0 1.0)",
        "classic control panel system elo performance index hardware edition" => "класична панель керування система індекс продуктивності elo обладнання випуск",
        "also" => "також",
        "open" => "відкрита",
        "closed" => "закрита",
        "off" => "вимк.",
        "on" => "на",
        "at" => "на",
        "via" => "через",
        "only" => "(лише)",
        "Hz" => "Гц",
        "MHz" => "МГц",
        "GHz" => "ГГц",
        "W" => "Вт",
        "ms" => "мс",
        "px" => "пкс",
        "GB" => "ГБ",
        "MB" => "МБ",
        "Gbps" => "Гбіт/с",
        "Mbps" => "Мбіт/с",
        "mm" => "мм",
        "h" => "год",
        "AM" => "ДП",
        "PM" => "ПП",
        "PTS" => "БАЛИ",
        "12-bit" => "12 біт",
        "Recommended" => "Рекомендовано",
        "No results for {0}" => "Немає результатів для «{0}»",
        "Going back to the previous settings in {0} second." => "Повернення до попередніх параметрів через {0} секунду.",
        "Going back to the previous settings in {0} seconds." => "Повернення до попередніх параметрів через {0} секунд.",
        "Stored in: {0}" => "Зберігається в: {0}",
        "Stored in: {0}   ·   Applied by: {1}" => "Зберігається в: {0}   ·   Застосовується: {1}",
        "Stored in: X server state (nvidia-settings -a {0}) · {1}" => "Зберігається в: стані X-сервера (nvidia-settings -a {0}) · {1}",
        "Driver: {0}" => "Драйвер: {0}",
        "{0} via {1}" => "{0} через {1}",
        "{0} ({1} @ {2}, primary)" => "{0} ({1} @ {2}, основний)",
        "Based on {0}" => "На базі {0}",
        "Shell accent ({0}): controls highlights, links, switches, and Settings icons." => "Акцент оболонки ({0}): керує підсвічуванням, посиланнями, перемикачами та значками Параметрів.",
        "{0} Hz" => "{0} Гц",
        "{0}-bit" => "{0} біт",
        "{0} fps" => "{0} кадр/с",
        "{0} — no active mode" => "{0} — немає активного режиму",
        "Link: {0} · {1}" => "Канал: {0} · {1}",
        "{0} ({1}) — {2} GB free of {3} GB" => "{0} ({1}) — вільно {2} ГБ із {3} ГБ",
        "{0} installed packages (dpkg)" => "Встановлено {0} пакунків (dpkg)",
        "407 × 443 px  ·  rows 28 px  ·  icons 22 px  ·  text 12 px" => "407 × 443 пкс  ·  рядки 28 пкс  ·  значки 22 пкс  ·  текст 12 пкс",
        "470 × 560 px  ·  rows 38 px  ·  icons 30 px  ·  text 15 px" => "470 × 560 пкс  ·  рядки 38 пкс  ·  значки 30 пкс  ·  текст 15 пкс",
        "407 × 490 px  ·  rows 32 px  ·  icons 24 px  ·  text 13 px" => "407 × 490 пкс  ·  рядки 32 пкс  ·  значки 24 пкс  ·  текст 13 пкс",
        "Last checked: {0}   ·   {1} packages scanned in {2} ms" => "Остання перевірка: {0}   ·   перевірено {1} пакунків за {2} мс",
        "NFUA OS (Native Rust Shell) — No updates waiting." => "NFUA OS (Нативна оболонка Rust) — Оновлень немає.",
        "{0} — No updates waiting." => "{0} — Оновлень немає.",
        "{0} update waiting.   Last checked: {1}   ({2} ms)" => "Очікують оновлення: {0}   ·   Остання перевірка: {1}   ({2} мс)",
        "{0} updates waiting.   Last checked: {1}   ({2} ms)" => "Очікують оновлення: {0}   ·   Остання перевірка: {1}   ({2} мс)",
        "NFUA OS — Ready" => "NFUA OS — Готово",
        "{0} — {1} package update(s) waiting" => "{0} — очікують оновлення пакунків: {1}",
        "Upgrade (history)" => "Оновлення",
        "Install (history)" => "Встановлення",
        "{0} package(s) updated" => "оновлено пакунків: {0}",
        "{0} — loading fonts…" => "{0} — завантаження шрифтів...",
        "Automatic (default) — {0}" => "Автоматично (типово) — {0}",
        "{0} (not installed)" => "{0} (не встановлено)",
        "Shell-wide setting (~/.config/nfua/shell/fonts.json): {0}" => "Загальносистемний параметр (~/.config/nfua/shell/fonts.json): {0}",
        "usable" => "доступно",
        "64-bit Operating System, x64-based processor" => "64-розрядна операційна система, процесор x64",
        "64-bit Operating System, ARM-based processor" => "64-розрядна операційна система, процесор ARM",
        "{0}-bit Operating System" => "{0}-розрядна операційна система",
        "Pen or Touch Input is available ({0})" => "Доступне введення пером або дотиком ({0})",
        "Potato PC" => "Картопля-ПК",
        "Wooden PC" => "Дерев'яний ПК",
        "Toaster" => "Тостер",
        "Office PC" => "Офісний ПК",
        "Gaming PC" => "Ігровий ПК",
        "Esports PC" => "Кіберспортивний ПК",
        "Supercomputer" => "Суперкомп'ютер",
        "Top {0} in the world" => "Топ {0} у світі",
        "< 1 ms" => "< 1 мс",
        "{0} ms" => "{0} мс",
        "{0} fields · probed in {1}" => "Полів: {0} · опитування за {1}",
        "Nothing here adds input lag: compositor off, variable refresh off, the monitor's highest refresh rate." => "Проблем, що додають затримку, не виявлено — конвеєр виводу чистий",
        "Not everything could be read: see the lines below." => "Не все вдалося зчитати: дивіться рядки нижче.",
        "Desktop compositor (xfwm4 use_compositing) is ON — adds 1–2 frames of input lag." => "Композитор робочого столу (xfwm4 use_compositing) увімкнений — додає 1–2 кадри затримки введення.",
        "The window compositor is on: every frame waits for compositing (extra input lag)." => "Композитор вікон увімкнений: кожен кадр чекає на композитинг (зайва затримка введення).",
        "Display VRR / G-SYNC Compatible is ON — keep Off if you notice VRR flicker or micro-latency." => "Увімкнено VRR / G-SYNC Compatible — вимкніть, якщо помічаєте мерехтіння VRR або мікрозатримку.",
        "Variable refresh rate is on: can add latency or flicker on some panels." => "Змінну частоту оновлення (VRR) увімкнено: на деяких матрицях можливі затримка або мерехтіння.",
        "Driver Sync to VBlank is ON — limits OpenGL apps to the monitor refresh rate." => "Синхронізація VBlank у драйвері увімкнена — обмежує програми OpenGL частотою оновлення монітора.",
        "Sync to VBlank is on: OpenGL apps deferring to the driver wait for vertical blank." => "Синхронізацію VBlank увімкнено: програми OpenGL, що покладаються на драйвер, чекають на вертикальний гасящий імпульс.",
        "Allow Flipping is OFF — full-screen OpenGL games copy frames instead of page-flipping." => "Allow Flipping вимкнено — повноекранні ігри OpenGL копіюють кадри замість прямого перемикання сторінок.",
        "Allow Flipping is off: full-screen OpenGL frames are copied instead of page-flipped." => "Allow Flipping вимкнено: повноекранні кадри OpenGL копіюються замість прямого перемикання сторінок.",
        "The monitor has no active mode (black screen): switch the monitor off and on, or unplug its cable and plug it in again." => "Монітор не має активного режиму (чорний екран): вимкніть і знову увімкніть монітор або від'єднайте та знову підключіть кабель.",
        "Refresh rate is {0} while the monitor offers {1} at {2}." => "Частота оновлення становить {0}, тоді як монітор підтримує {1} на {2}.",
        "Off (lowest input lag)" => "Вимк. (мінімальна затримка введення)",
        "On (adds ~1–2 frames of latency)" => "Увімк. (додає ~1–2 кадри затримки)",
        "Off (lowest latency; per-game V-Sync settings win)" => "Вимк. (мінімальна затримка; ігрові налаштування V-Sync мають пріоритет)",
        "On (forced by driver for OpenGL apps)" => "Увімк. (примусово драйвером для програм OpenGL)",
        "On (direct page-flipping in full-screen OpenGL)" => "Увімк. (прямий вивід у повноекранному OpenGL)",
        "Off (extra frame copy — higher latency)" => "Вимк. (зайве копіювання кадрів — вища затримка)",
        "None (not configured · proton-fps-limit.conf)" => "Немає (не налаштовано · proton-fps-limit.conf)",
        "Unlimited (0 fps)" => "Без ліміту (0 FPS)",
        "No monitor detected" => "Монітор не виявлено",
        "Monitor reports no variable refresh range" => "Монітор не повідомляє діапазон змінної частоти (VRR)",
        "No mode in force (black screen): switch the monitor off and on or replug the cable" => "Немає активного режиму (чорний екран): вимкніть і знову увімкніть монітор або перепідключіть кабель",
        "also connected" => "також підключено",
        "the monitor's highest here" => "максимум монітора тут",
        "the monitor offers" => "монітор підтримує",
        "from EDID" => "з EDID",
        "blocked in X configuration (xorg.conf.d)" => "заблоковано у X (xorg.conf.d)",
        "disabled in X metamode" => "вимкнено в X metamode",
        "active now" => "зараз активно",
        "G-SYNC: off" => "G-SYNC: вимк.",
        "G-SYNC: on" => "G-SYNC: увімк.",
        "indicator: off" => "індикатор: вимк.",
        "indicator: on" => "індикатор: увімк.",
        "permission: no" => "дозвіл: ні",
        "permission: yes" => "дозвіл: так",
        "not given" => "не надано",
        "not exposed" => "не повідомляється",
        "card max" => "макс. карти",
        "shell scale" => "масштаб оболонки",
        "from next sign-in" => "з наступного входу",
        "dithering off" => "дизеринг вимк.",
        "dithering" => "дизеринг",
        "Dithering: Off" => "Дизеринг: Вимк.",
        "Dithering" => "Дизеринг",
        "Limited (16–235)" => "Обмежений (16–235)",
        "Full (0–255)" => "Повний (0–255)",
        "Limited 16:235" => "Обмежений 16:235",
        "Full 0:255" => "Повний 0:255",
        "Integrated Graphics" => "Вбудована графіка",
        "Verified via EDID" => "Підтверджено через EDID",
        "NVIDIA active link" => "активний канал NVIDIA",
        "Verified" => "Підтверджено",
        "FRL/uncompressed" => "FRL / без стиснення",
        "TMDS/uncompressed" => "TMDS / без стиснення",
        "EDID max" => "макс. EDID",
        "stream (8–10 bpc)" => "потік (8–10 bpc)",
        "at once; ~/.nvidia-settings-rc restores it at next login" => "миттєво; ~/.nvidia-settings-rc відновить при наступному вході",
        "at once; nothing saves it across logins" => "миттєво; не зберігається між сеансами",
        "Desktop (AC)" => "Настільний ПК (від мережі)",
        "Laptop · Plugged In (AC)" => "Ноутбук · Від мережі (AC)",
        "Laptop · On Battery" => "Ноутбук · Від батареї",
        "{0} GPUs detected" => "Виявлено {0} GPU",
        "{0} {1} · sleeping" => "{0} {1} · спить",
        "Integrated / Display" => "Інтегрована / Дисплей",
        "Discrete / Display" => "Дискретна / Дисплей",
        "driver {0}" => "драйвер {0}",
        "graphics" => "графіка",
        "Sleeping (RTD3 · powered off)" => "Спить (RTD3 · вимкнено)",
        "Suspended (RTD3 battery saving) — not woken up" => "Спить (RTD3 · вимкнено)",
        "Thermals & Power" => "Температура і живлення",
        "Power Cap" => "Ліміт потужності",
        "Core Clock" => "Частота ядра",
        "VRAM Clock" => "Частота VRAM",
        "DPM Performance Level" => "Рівень продуктивності DPM",
        "Fan {0}% ({1} RPM)" => "Вентилятор {0}% ({1} об/хв)",
        "Fan {0}%" => "Вентилятор {0}%",
        "Fan {0} RPM" => "Вентилятор {0} об/хв",
        "Fan n/a" => "Вентилятор н/д",
        "{0} W (range {1} – {2} W)" => "{0} Вт (діапазон {1} – {2} Вт)",
        "{0} W" => "{0} Вт",
        "Not exposed by this card" => "Не підтримується цією картою",
        "{0} live (max {1})" => "{0} наживо (макс. {1})",
        "{0} live (max {1} · steps {2})" => "{0} наживо (макс. {1} · кроки {2})",
        "Power Saver (low)" => "Економія енергії (low)",
        "Balanced Snappy (auto)" => "Збалансовано чуйний (auto)",
        "High Performance (3D Fullscreen)" => "Висока продуктивність (3D Fullscreen)",
        "Max Performance (high — No Downclock)" => "Макс. продуктивність (high — без зниження частот)",
        "Sets power_dpm_force_performance_level through the GPU helper (io.github.nfuaos.Gpu1.ApplyPowerPlan, password prompt). On battery the driver keeps auto." => "Задає power_dpm_force_performance_level через помічника GPU (io.github.nfuaos.Gpu1.ApplyPowerPlan, із запитом пароля). На батареї драйвер утримує auto.",
        "This card does not expose a manual power cap." => "Ця карта не надає ручного обмеження потужності.",
        "The power cap is shown read-only." => "Ліміт потужності показаний лише для читання.",
        "With an NVIDIA card present, the helper applies power plans to the NVIDIA card first." => "За наявності карти NVIDIA помічник спершу застосовує схеми живлення до NVIDIA.",
        "{0} MHz requested · {1} MHz actual" => "{0} МГц запит · {1} МГц фактично",
        "{0} live" => "{0} наживо",
        "GT Clock" => "Частота GT",
        "Allowed Range" => "Дозволений діапазон",
        "boost {0} MHz" => "boost {0} МГц",
        "Hardware Range" => "Апаратний діапазон",
        "Driver Layout" => "Схема драйвера",
        "Power Saver (Stock)" => "Економія (Сток)",
        "Snappy P3 (Recommended)" => "Чуйний P3 (Рекомендовано)",
        "Max Perf (No Downclock)" => "Макс. швидкість (Без зниження)",
        "Snappy P3" => "Чуйний P3",
        "Max Perf" => "Макс. швидкість",
        "Custom floor" => "Власний поріг",
        "GPU & P-State" => "GPU і P-State",
        "cap {0} MHz" => "ліміт {0} МГц",
        "{0} live (max {1} · {2})" => "{0} наживо (макс. {1} · {2})",
        "floor {0} MHz" => "поріг {0} МГц",
        "floor stock" => "поріг стоковий",
        "{0} live ({1} · max {2})" => "{0} наживо ({1} · макс. {2})",
        "Follows Power Plan" => "За схемою живлення",
        "Boot enabled (AC only)" => "При старті (лише AC)",
        "Not applied at boot" => "Не застосовується при старті",
        "On battery (boot step skipped)" => "На батареї (старт пропущено)",
        "Mode & Boot" => "Режим і старт",
        "nvidia-smi (live numbers) + GPU helper (clock policy)" => "nvidia-smi (числа наживо) + помічник GPU (політика частот)",
        "nvidia-smi, read-only (the GPU helper does not report clocks yet)" => "nvidia-smi, лише читання (помічник GPU ще не повідомляє частоти)",
        "{0} W (gpu-power-limit.service)" => "{0} Вт (gpu-power-limit.service)",
        "{0} W (default {1} W)" => "{0} Вт (типово {1} Вт)",
        "{0} W – {1} W" => "{0} Вт – {1} Вт",
        "{0} MHz" => "{0} МГц",
        "Keeps VRAM at {0} MHz or more. Prevents VRAM from dropping to {1} MHz (P8) on high-Hz/4K displays — kills 1-second window-drag lag at ~19 W & 0% fan." => "Утримує VRAM на рівні {0} МГц або вище. Не дає пам'яті скидатись до {1} МГц (P8) на 4K/високогерцових дисплеях — прибирає 1-секундне підгальмовування перетягування вікон при ~19 Вт і 0% вентилятора.",
        "VRAM stays at its full {0} MHz all the time (most power, no downclock)." => "VRAM постійно тримає максимум {0} МГц (макс. енергоспоживання, без скидання частот).",
        "Pick the lowest VRAM clock allowed, {0} – {1} MHz." => "Виберіть найнижчу дозволену частоту VRAM, {0} – {1} МГц.",
        "Balanced Snappy (~45% floor)" => "Збалансовано чуйний (~45% поріг)",
        "High Perf (~65% floor)" => "Висока продуктивність (~65% поріг)",
        "Max Perf (Zero Downclock)" => "Макс. продуктивність (Без скидання)",
        "Balanced Snappy" => "Збалансовано чуйний",
        "High Perf" => "Висока продуктивність",
        "Keeps every core at {0} MHz or more so the desktop never feels sluggish after idle." => "Утримує кожне ядро на частоті {0} МГц або вище, щоб стільниця ніколи не гальмувала після простою.",
        "Keeps every core at {0} MHz or more with a performance-leaning EPP." => "Утримує кожне ядро на частоті {0} МГц або вище з пріоритетом продуктивності EPP.",
        "Every core stays at {0} MHz: zero downclock (most power and heat)." => "Усі ядра тримаються на {0} МГц: без зниження частоти (макс. споживання й нагрів).",
        "Governor {0} · EPP {1} (pick Custom to choose them yourself)." => "Governor {0} · EPP {1} (виберіть «Власний», щоб обрати їх самостійно).",
        "{0} MHz (min {1} · max {2})" => "{0} МГц (мін. {1} · макс. {2})",
        "Locked in BIOS/firmware — OS frequency scaling is bypassed cleanly." => "Зафіксовано в BIOS/прошивці — масштабування частоти ОС коректно обходиться.",
        "The driver" => "Драйвер",
        "Locked in BIOS/firmware ({0} reports one fixed clock)." => "Зафіксовано в BIOS/прошивці ({0} повідомляє одну фіксовану частоту).",
        "CPU Model" => "Модель CPU",
        "Live Fixed Clock" => "Фіксована частота наживо",
        "{0} · {1} cores" => "{0} · ядер: {1}",
        "Driver · Cores" => "Драйвер · Ядра",
        "Live MHz" => "Частота наживо",
        "{0} / {1} / {2} MHz (min / avg / max)" => "{0} / {1} / {2} МГц (мін. / сер. / макс.)",
        "hardware {0} – {1} MHz · now {2} – {3} MHz" => "апаратно {0} – {1} МГц · зараз {2} – {3} МГц",
        "not supported" => "не підтримується",
        "sysfs, read-only (the helper does not report CPU clocks yet)" => "sysfs, лише читання (помічник ще не підтримує частоти CPU)",
        "{0} lines" => "{0} ряд.",
        "X input driver has no wheel-factor property" => "Драйвер вводу X не має властивості wheel-factor",
        "Wheel scaling is off (1 step per notch)" => "Масштабування коліщатка вимкнено (1 крок на клац)",
        "Helper stopped (values saved for next start)" => "Помічник зупинено (значення збережено для наступного запуску)",
        "Helper running · {0} lines/notch · driver patched" => "Помічник працює · {0} ряд./клац · драйвер виправлено",
        "Wheel helper (nfua-scroll-watch) is not installed" => "Помічник коліщатка (nfua-scroll-watch) не встановлено",
        "Monitor brightness not reported (DDC/CI or backlight)" => "Яскравість монітора не повідомляється (DDC/CI або підсвічування)",
        "Built-in display ({0})" => "Вбудований дисплей ({0})",
        "DDC/CI bus" => "шина DDC/CI",
        "External monitor ({0})" => "Зовнішній монітор ({0})",
        "plugged in, not charging" => "підключено до мережі, не заряджається",
        "fully charged" => "повністю заряджена",
        "on battery" => "від батареї",
        "charging" => "заряджається",
        "min left" => "хв залишилось",
        "min to full" => "хв до повного",
        "Health: Unknown" => "Стан: Невідомо",
        "Health: {0}" => "Стан: {0}",
        "Power draw now: not reported" => "Потужність зараз: не повідомляється",
        "Power draw now: {0}" => "Потужність зараз: {0}",
        "Vendor fan controller (lg-laptop)" => "Контролер вентиляторів (lg-laptop)",
        "Thermal policy (asus-nb-wmi)" => "Теплова політика (asus-nb-wmi)",
        "Fan mode (ideapad_acpi)" => "Режим вентиляторів (ideapad_acpi)",
        "ACPI platform profile" => "Профіль платформи ACPI",
        "Fan boost (hwmon PWM)" => "Прискорення вентиляторів (hwmon PWM)",
        "Silent" => "Тихий",
        "Performance (High Fan)" => "Продуктивність (високі оберти)",
        "No-Noise" => "Безшумний",
        "Performance / Overboost" => "Продуктивність / Overboost",
        "Full Speed" => "Повна швидкість",
        "Low Power" => "Низьке споживання",
        "charge threshold" => "ліміт заряду",
        "Fan profile" => "Профіль вентилятора",
        "not installed" => "не встановлений",
        "active" => "активний",
        "paused" => "призупинений",
        "Unlocked to {0} W · Thermal daemon {1}" => "Розблоковано до {0} Вт · Тепловий демон {1}",
        "Current limit: {0} · Rated TDP: {1} W · Thermal daemon: {2}" => "Поточний ліміт: {0} · Номінальний TDP: {1} Вт · Тепловий демон: {2}",
        "Stops charging at {0}%" => "Зупиняє заряджання на {0}%",
        "Fn Lock" => "Блокування Fn (Fn Lock)",
        "USB charging while off" => "Заряджання USB при вимкненні",
        "Hardware reader mode" => "Апаратний режим читання",
        "Use the top-row keys as F1-F12 without holding Fn." => "Використовувати верхній ряд клавіш як F1–F12 без утримання Fn.",
        "Keep powering the USB ports while the laptop is off or asleep." => "Продовжувати живити порти USB, коли ноутбук вимкнений або в режимі сну.",
        "Lower the screen's blue light in the display hardware (eye care)." => "Зменшувати синє світло екрана на рівні апаратного дисплея (захист очей).",
        "{0} (pending reboot)" => "{0} (очікує перезавантаження)",
        "{0} total · {1} mitigated · {2} vulnerable · {3} not affected" => "всього: {0} · захищено: {1} · вразливо: {2} · не стосується: {3}",
        "{0} GB used / {1} GB total ({2} GB available)" => "використано {0} ГБ / {1} ГБ ({2} ГБ доступно)",
        "{0} GB used / {1} GB total" => "використано {0} ГБ / {1} ГБ",
        "idle" => "простоює",
        "current user" => "поточного користувача",
        "Enabled for {0} ({1}). Takes effect on next startup." => "Увімкнено для {0} ({1}). Діятиме з наступного запуску.",
        "Off — LightDM asks for {0}'s password at startup." => "Вимк. — LightDM запитуватиме пароль для {0} під час запуску.",
        "Blocker in lightdm.conf.d: {0}" => "Перекривається в lightdm.conf.d: {0}",
        "Standard user" => "Звичайний користувач",
        "Local Account · {0}" => "Локальний обліковий запис · {0}",
        "Follow system ({0})" => "Як у системі ({0})",
        "{0}   (week starts {1})" => "{0}   (тиждень починається: {1})",
        "68 °F · 10.0 mi" => "68 °F · 10.0 миль",
        "20 °C · 16.1 km" => "20 °C · 16.1 км",
        "DD.MM.YYYY" => "ДД.ММ.РРРР",
        "YYYY-MM-DD" => "РРРР-ММ-ДД",
        "MM/DD/YYYY" => "ММ/ДД/РРРР",
        "DD/MM/YYYY" => "ДД/ММ/РРРР",
        "DD" => "ДД",
        "MM" => "ММ",
        "YYYY" => "РРРР",
        "DD.MM.YYYY (02.12.2026)" => "ДД.ММ.РРРР (02.12.2026)",
        "YYYY-MM-DD (2026-12-02)" => "РРРР-ММ-ДД (2026-12-02)",
        "MM/DD/YYYY (12/02/2026)" => "ММ/ДД/РРРР (12/02/2026)",
        "DD/MM/YYYY (02/12/2026)" => "ДД/ММ/РРРР (02/12/2026)",
        "Live shell preview:" => "Попередній перегляд оболонки наживо:",
        "Selected [{0}] · click Apply to save" => "Вибрано [{0}] · натисніть «Застосувати», щоб зберегти",
        "Active [{0}] · {1} · {2}" => "Активна [{0}] · {1} · {2}",
        "Chinese (Simplified) input (Fcitx5) & Noto CJK fonts" => "Китайське (спрощене) введення (Fcitx5) і шрифти Noto CJK",
        "Chinese (Traditional) input (Fcitx5) & Noto CJK fonts" => "Китайське (традиційне) введення (Fcitx5) і шрифти Noto CJK",
        "Japanese input (Fcitx5 Mozc) & Noto CJK fonts" => "Японське введення (Fcitx5 Mozc) і шрифти Noto CJK",
        "Korean input (Fcitx5 Hangul) & Noto CJK fonts" => "Корейське введення (Fcitx5 Hangul) і шрифти Noto CJK",
        "Vietnamese input (Fcitx5 Unikey)" => "В'єтнамське введення (Fcitx5 Unikey)",
        "Extended Noto script fonts pack" => "Розширений набір шрифтів Noto для писемностей",
        "Adds Fcitx5 Chinese input methods, GTK/Qt IME bridges, and Noto CJK fonts." => "Додає методи введення Fcitx5 для китайської мови, мости GTK/Qt IME та шрифти Noto CJK.",
        "Adds Fcitx5 Mozc Japanese IME, GTK/Qt IME bridges, and Noto CJK fonts." => "Додає японський метод введення Fcitx5 Mozc, мости GTK/Qt IME та шрифти Noto CJK.",
        "Adds Fcitx5 Hangul Korean IME, GTK/Qt IME bridges, and Noto CJK fonts." => "Додає корейський метод введення Fcitx5 Hangul, мости GTK/Qt IME та шрифти Noto CJK.",
        "Adds Fcitx5 Unikey input method and GTK/Qt IME bridges." => "Додає метод введення Fcitx5 Unikey та мости GTK/Qt IME.",
        "Adds Noto Core & Extra font families for full complex-script shaping and glyphs." => "Додає родини шрифтів Noto Core і Extra для коректного відображення складних писемностей і гліфів.",
        "APT packages: {0}" => "Пакунки APT: {0}",
        "IME environment: ~/.config/environment.d/{0} (fcitx)" => "Середовище IME: ~/.config/environment.d/{0} (fcitx)",
        "12-hour (AM/PM)" => "12-годинний (ДП/ПП)",
        "{0} · 24h: {1} · 12h: {2}" => "{0} · 24г: {1} · 12г: {2}",
        "Not reported by the X server" => "X-сервер не повідомив",
        "Ukrainian" => "Українська",
        "English (US)" => "Англійська (США)",
        "English (UK)" => "Англійська (Велика Британія)",
        "German" => "Німецька",
        "Polish" => "Польська",
        "French" => "Французька",
        "Spanish (Latin America)" => "Іспанська (Лат. Америка)",
        "Spanish" => "Іспанська",
        "Czech" => "Чеська",
        "Slovak" => "Словацька",
        "Italian" => "Італійська",
        "Portuguese (Brazil)" => "Португальська (Бразилія)",
        "Portuguese" => "Португальська",
        "Dutch" => "Нідерландська",
        "Belgian" => "Бельгійська",
        "Swiss" => "Швейцарська",
        "Swedish" => "Шведська",
        "Norwegian" => "Норвезька",
        "Danish" => "Данська",
        "Finnish" => "Фінська",
        "Estonian" => "Естонська",
        "Latvian" => "Латвійська",
        "Lithuanian" => "Литовська",
        "Hungarian" => "Угорська",
        "Romanian" => "Румунська",
        "Bulgarian" => "Болгарська",
        "Croatian" => "Хорватська",
        "Slovenian" => "Словенська",
        "Serbian" => "Сербська",
        "Greek" => "Грецька",
        "Turkish" => "Турецька",
        "Georgian" => "Грузинська",
        "Armenian" => "Вірменська",
        "Hebrew" => "Іврит",
        "Arabic" => "Арабська",
        "Japanese" => "Японська",
        "Korean" => "Корейська",
        "Chinese" => "Китайська",
        "Thai" => "Тайська",
        "Vietnamese" => "В'єтнамська",
        "Indian" => "Індійська",
        "Urdu" => "Урду",
        "Persian" => "Перська",
        "Azerbaijani" => "Азербайджанська",
        "Kazakh" => "Казахська",
        "Uzbek" => "Узбецька",
        "Canadian" => "Канадська",
        "Belarusian" => "Білоруська",
        "None (taskbar only)" => "Немає (лише на панелі завдань)",
        "None (one layout)" => "Немає (одна розкладка)",
        "Unknown ({0})" => "Невідомо ({0})",
        "(on release)" => "(при відпусканні)",
        "(taskbar only)" => "(лише панель завдань)",
        "Left Alt + Left Shift" => "Лівий Alt + Лівий Shift",
        "Left Ctrl + Left Shift" => "Лівий Ctrl + Лівий Shift",
        "Right Win" => "Правий Win",
        "Right Alt" => "Правий Alt",
        "Menu (Caps Lock)" => "Меню (Menu)",
        "Standard (Caps Lock)" => "Стандартна (Caps Lock)",
        "Escape (swapped with Esc)" => "Escape (поміняна місцями з Esc)",
        "Ctrl" => "Ctrl",
        "Ctrl (swapped with Left Ctrl)" => "Ctrl (поміняна місцями з лівим Ctrl)",
        "Hyper" => "Hyper",
        "Read from: {0}" => "Зчитано з: {0}",
        "session settings (~/.config/nfua/session/config.json → numlock)" => "параметрів сеансу (~/.config/nfua/session/config.json → numlock)",
        "xfconf keyboards /Default/Numlock" => "xfconf keyboards /Default/Numlock",
        "login screen settings (nfua-greeter.conf → numlock)" => "параметрів екрана входу (nfua-greeter.conf → numlock)",
        "default (on)" => "типового значення (увімк.)",
        "Types: {0}" => "Типи: {0}",
        "Default application" => "Типова програма",
        "You're connected to the Internet" => "Підключено до Інтернету",
        "Connected to local network (no Internet)" => "Підключено до локальної мережі (без доступу до Інтернету)",
        "Sign-in required (captive portal)" => "Потрібна авторизація в мережі (captive portal)",
        "Not connected" => "Немає підключення",
        "Cable unplugged" => "Кабель від'єднано",
        "nfua-gamemode status unavailable" => "Стан nfua-gamemode недоступний",
        "State" => "Стан",
        "Game detected" => "Гру виявлено",
        "Frozen apps" => "Заморожено програм",
        "CPU split" => "Розподіл CPU",
        "Idle" => "Очікування",
        "nfua-presets status unavailable" => "Стан nfua-presets недоступний",
        "Active preset" => "Активний пресет",
        "Service: Running" => "Служба: Працює",
        "Service: Not running" => "Служба: Не запущена",
        "Active: {0} Hz display → {1} FPS cap + Smooth VSync (hot reload)" => "Активно: дисплей {0} Гц → ліміт {1} FPS + Плавний VSync (гаряче перезавантаження)",
        "Off — no FPS cap (fps_limit=0)" => "Вимк. — без ліміту FPS (fps_limit=0)",
        "Off — custom cap {0} FPS set; toggle on for {1} FPS" => "Вимк. — встановлено власний ліміт {0} FPS; увімкніть для {1} FPS",
        "Off — custom cap {0} FPS set" => "Вимк. — встановлено власний ліміт {0} FPS",
        "Mixed refresh rates detected: {0} — Sync pinned to {1} ({2})" => "Виявлено різні частоти оновлення: {0} — синхронізацію зафіксовано на {1} ({2})",
        "Mixed refresh rates detected: {0} — Sync pinning disabled (fastest: {1})" => "Виявлено різні частоти оновлення: {0} — фіксацію синхронізації вимкнено (найшвидший: {1})",
        "Synchronized refresh rates ({0}) — no mixed-Hz lock." => "Частоти оновлення синхронізовані ({0}) — обмеження різних Гц немає.",
        "Single active display ({0}) — no mixed-Hz lock." => "Один активний дисплей ({0}) — без обмеження різних Гц.",
        "{0} via active __GL_SYNC_DISPLAY_DEVICE" => "{0} через активну змінну __GL_SYNC_DISPLAY_DEVICE",
        "(applies on launch / next login)" => "(діє з запуску / наступного входу)",
        "Unpinned (driver default; recommend {0})" => "Не прив'язано (типово драйвер; рекомендовано {0})",
        "driver default" => "типово драйвер",
        "Displays match cleanly (scale {0})" => "Дисплеї узгоджені без спотворень (масштаб {0})",
        "Mixed resolutions" => "Різні роздільні здатності",
        "on primary vs" => "на основному та",
        "Secondary" => "Додатковий",
        "sits at" => "зараз у",
        "with native 1×1 scale." => "із нативним масштабом 1×1.",
        "can be scaled" => "можна масштабувати",
        "so windows keep uniform size across monitors." => "щоб вікна мали однаковий розмір на всіх моніторах.",
        "Protanopia (Red-Weak)" => "Протанопія (слабкість червоного)",
        "Deuteranopia (Green-Weak)" => "Дейтеранопія (слабкість зеленого)",
        "Tritanopia (Blue-Yellow)" => "Тританопія (синьо-жовтий)",
        "Grayscale" => "Відтінки сірого",
        "Protanopia" => "Протанопія",
        "Deuteranopia" => "Дейтеранопія",
        "Tritanopia" => "Тританопія",
        "Mild 35%" => "Слабкий 35%",
        "Moderate 65%" => "Помірний 65%",
        "Strong 100%" => "Сильний 100%",
        "0 (Normal)" => "0 (Звичайна)",
        "{0} active" => "Активних: {0}",
        "Score {0}" => "Оцінка {0}",
        "CPU-Direct" => "Прямий до CPU",
        "Chipset" => "Чипсет",
        "PCIe xHCI" => "PCIe xHCI",
        "Bus {0} · {1} {2} · {3}" => "Шина {0} · {1} {2} · {3}",
        "same controller as Bus {0}" => "той самий контролер, що й Шина {0}",
        "HID Mouse/Dongle" => "HID Миша/приймач",
        "HID Keyboard" => "HID Клавіатура",
        "HID" => "HID",
        "USB Audio" => "USB Аудіо",
        "Webcam/Video" => "Веб-камера/відео",
        "Network/Serial" => "Мережа/порт",
        "Billboard" => "Billboard",
        "Vendor-specific" => "Пристрій виробника",
        "Via Hub" => "Через хаб",
        "Via Hub ×{0}" => "Через хаб ×{0}",
        "Port {0} · {1}" => "Порт {0} · {1}",
        "{0} Hz capable" => "Підтримує {0} Гц",
        "No devices. {0}" => "Немає пристроїв. {0}",
        "Free ports, but this controller already serves busy devices on its other bus." => "Є вільні порти, але цей контролер уже обслуговує навантажені пристрої на іншій шині.",
        "Free root ports: a good home for a high-rate mouse receiver." => "Вільні кореневі порти: чудове місце для високочастотного приймача миші.",
        "Free legacy root ports (slow bus)." => "Вільні застарілі кореневі порти (повільна шина).",
        "Plug the mouse / receiver straight into a High-Speed root port and keep it Always Awake." => "Підключіть мишу / приймач напряму до кореневого порту High-Speed і встановіть режим «Завжди активний».",
        "Shares controller with audio/hub/storage — move 4K/8K dongle to a clean controller for lowest jitter" => "Ділить контролер з аудіо/хабом/накопичувачем — перенесіть 4K/8K-приймач на чистий контролер для найнижчого джитера.",
        "Nothing else competes for this controller." => "Жоден інший пристрій не конкурує за цей контролер.",
        "Root bus is only {0} (no High-Speed)" => "Коренева шина лише {0} (без High-Speed)",
        "{0} is behind an external hub" => "{0} підключено через зовнішній концентратор",
        "{0} runs at {1} (caps polling at 1000 Hz)" => "{0} працює на {1} (обмежує опитування до 1000 Гц)",
        "{0} has USB autosuspend on (power/control = auto)" => "Для {0} увімкнено автопризупинення USB (power/control = auto)",
        "Shares the controller with {0}" => "Ділить контролер із {0}",
        "Esport tip: {0}" => "Кіберспортивна порада: {0}",
        "sits on Bus" => "знаходиться на Шині",
        "Move it to a port on Bus" => "Перепідключіть у порт на Шині",
        "for the lowest jitter." => "для мінімального джитера.",
        "empty" => "порожня",
        "clean" => "чиста",
        "{0} ms  (folder: {1})" => "{0} мс  (тека: {1})",
        "24 px (small)" => "24 пкс (малий)",
        "32 px (standard)" => "32 пкс (стандартний)",
        "48 px (large)" => "48 пкс (великий)",
        "64 px (extra large)" => "64 пкс (дуже великий)",
        "96 px (huge)" => "96 пкс (величезний)",
        "{0} px" => "{0} пкс",
        "{0}  (not in scheme)" => "{0}  (немає у схемі)",
        "Adaptive acceleration (libinput)" => "Адаптивне прискорення (libinput)",
        "Flat profile (no pointer acceleration)" => "Плаский профіль (без прискорення вказівника)",
        "Speed {0} ({1}/11), {2}" => "Швидкість {0} ({1}/11), {2}",
        "Adaptive (libinput acceleration)" => "Адаптивний (прискорення libinput)",
        "Flat 1:1 (zero acceleration)" => "Плаский 1:1 (нульове прискорення)",
        "{0} line / notch" => "{0} ряд. / клац",
        "{0} lines / notch" => "{0} ряд. / клац",
        "Application default (wheel scaling off)" => "Типово для програм (масштабування вимк.)",
        "Acceleration profile:" => "Профіль прискорення:",
        "Raw libinput speed:" => "Сира швидкість libinput:",
        "{0} (notch {1}/{2})" => "{0} (поділка {1}/{2})",
        "Wheel rate:" => "Швидкість коліщатка:",
        "Scrolling: {0}" => "Прокрутка: {0}",
        "Pointer scheme: {0} · {1}" => "Схема вказівників: {0} · {1}",
        "nfua-wm keeps hardware cursor latency at 0 frames: the display server draws the pointer as a hardware sprite, independent of window compositing." => "nfua-wm тримає апаратну затримку курсора на рівні 0 кадрів: сервер дисплея малює вказівник як апаратний спрайт, незалежно від композитингу вікон.",
        "({0}..{1} lines per notch)" => "({0}..{1} рядків за клац)",
        "Configured via nfua-scroll (per-application rules remain unchanged)." => "Налаштовується через nfua-scroll (правила окремих програм не змінюються).",
        "Wheel helper: {0}." => "Помічник коліщатка: {0}.",
        "Kernel input device (/sys/class/input)" => "Пристрій введення ядра (/sys/class/input)",
        "Speed" => "Швидкість",
        "Profile: Adaptive" => "Профіль: Адаптивний",
        "Profile: Flat" => "Профіль: Плаский",
        "Left-handed: Yes" => "Для лівші: Так",
        "Left-handed: No" => "Для лівші: Ні",
        "Standard pointer" => "Стандартний вказівник",
        "target {0} ms ({1} Hz)" => "ціль {0} мс ({1} Гц)",
        "COLLECTING: slow {0}/{2} · fast {1}/{2} (smooth & flick moves)" => "ЗБІР ДАНИХ: повільно {0}/{2} · швидко {1}/{2} (плавні й різкі рухи)",
        "VERIFIED 1:1 FLAT — ZERO ACCEL" => "ПІДТВЕРДЖЕНО 1:1 ПЛАСКИЙ — НУЛЬОВА АКСЕЛЕРАЦІЯ",
        "ACCELERATION DETECTED (Fast/Slow = {0}x)" => "ВИЯВЛЕНО АКСЕЛЕРАЦІЮ (Швидко/Повільно = {0}x)",
        "SPEED SCALED (Gain = {0}x)" => "МАСШТАБОВАНА ШВИДКІСТЬ (Коеф. = {0}x)",
        "Live test unavailable: {0}" => "Тест наживо недоступний: {0}",
        "Unknown bus speed" => "Невідома швидкість шини",
        "capped at 1000 Hz" => "обмежено на 1000 Гц",
        "capped at 125 Hz" => "обмежено на 125 Гц",
        "+{0} more" => "+ще {0}",
        "Adaptive / Scaled ({0}/{1} flat, speed {2})" => "Адаптивно / Масштабовано ({0}/{1} пласких, швидк. {2})",
        "Autosuspend ({0} — may micro-stutter wireless receivers)" => "Автопризупинення ({0} — може викликати мікростатери бездротових приймачів)",
        "Partial hidraw access ({0}/{1})" => "Частковий доступ hidraw ({0}/{1})",
        "xinput is not installed" => "xinput не встановлено",
        "No libinput mouse detected; settings will be saved for the next connected mouse." => "Миші libinput не виявлено; параметри буде збережено для наступної підключеної миші.",
        "Opened." => "Відкрито.",
        "Display output disconnected." => "Відеовихід відключено.",
        "The previous display settings are back." => "Попередні параметри дисплея відновлено.",
        "The most-used list shows every program again." => "У списку найчастіше використовуваних знову показуються всі програми.",
        "System UI font and monospace font reset to Automatic (default)." => "Системний шрифт інтерфейсу та моноширинний шрифт скинуто на «Автоматично (типово)».",
        "AutoPlay set to Ask every time." => "Для Автовідтворення встановлено «Запитувати щоразу».",
        "AutoPlay set to Take no action." => "Для Автовідтворення встановлено «Не виконувати дій».",
        "Refresh rate / mode unchanged." => "Частота оновлення / режим не змінилися.",
        "Refreshing display telemetry..." => "Оновлення телеметрії дисплея...",
        "Display outputs are still loading…" => "Відеовиходи ще завантажуються…",
        "Connect at least two active monitors to match secondary scale." => "Підключіть принаймні два активні монітори, щоб узгодити масштаб додаткового.",
        "Secondary monitor scale already matches visual DPI." => "Масштаб додаткового монітора вже відповідає візуальному DPI.",
        "Checking for updates…" => "Перевірка оновлень…",
        "1 update available" => "Доступне 1 оновлення",
        "Display link verified from monitor EDID (live HDMI cable register telemetry isn't exposed by this GPU driver)." => {
            "Канал дисплея підтверджено за EDID монітора (цей відеодрайвер не надає телеметрію регістрів кабелю HDMI наживо)."
        }
        "Live HDMI cable register telemetry isn't exposed on this connector." => {
            "Телеметрія регістрів кабелю HDMI наживо не надається для цього роз'єму."
        }
        "Display link check:" => "Перевірка каналу дисплея:",
        "Display link status:" => "Стан каналу дисплея:",
        "Update check complete." => "Перевірку оновлень завершено.",
        "Smooth gaming turned off." => "Плавну гру вимкнено.",
        "The monitor's refresh rate could not be read." => "Не вдалося зчитати частоту оновлення монітора.",
        "Variable refresh backend unavailable." => "Серверна частина змінної частоти (VRR) недоступна.",
        "Graphics driver refused variable refresh change." => "Графічний драйвер відхилив зміну змінної частоти (VRR).",
        "PowerMizer follows the power plan." => "PowerMizer дотримується поточної схеми живлення.",
        "PowerMizer stays on the chosen mode." => "PowerMizer залишається в обраному режимі.",
        "PowerMizer: nvidia-settings is not installed (the choice is saved)." => "PowerMizer: nvidia-settings не встановлений (вибір збережено).",
        "Polling and flatness tests reset." => "Тести частоти опитування та лінійності скинуто.",
        "Reset pointer scheme to default (click Apply or OK to save)." => "Схему вказівників скинуто на типову (натисніть «Застосувати» або «Гаразд» для збереження).",
        "Default apps unlocked." => "Типові програми розблоковано.",
        "Paint is never a default app (Open with only)" => "Paint ніколи не є типовою програмою (лише «Відкрити за допомогою»)",
        "Not a pointer theme name." => "Некоректна назва теми вказівників.",
        "No touchpad is connected" => "Сенсорну панель не підключено.",
        "No connected display output found." => "Не знайдено підключеного відеовиходу.",
        "Shell & menu style set to Classic." => "Стиль оболонки та меню встановлено: Класичний.",
        "Shell & menu style set to Modern (Soft)." => "Стиль оболонки та меню встановлено: Сучасний (М'який).",
        "Settings applied." => "Параметри застосовано.",
        "Updated pointer location highlight." => "Підсвічування розташування вказівника оновлено.",
        "Applied." => "Застосовано.",
        "Dry-run:" => "Пробний запуск:",
        "Dry run:" => "Пробний запуск:",
        "would save active language" => "зберіг би активну мову",
        "would write" => "записав би",
        "would open" => "відкрив би",
        "would run" => "виконав би",
        "would call" => "викликав би",
        "would set" => "встановив би",
        "would save" => "зберіг би",
        "blocked writing Proton frame cap outside test sandbox." => "заблоковано запис обмеження кадрів Proton поза пісочницею тестів.",
        "blocked" => "заблоковано",
        "in automation/sandbox session." => "у сеансі автоматизації/пісочниці.",
        "Display language applied:" => "Мову інтерфейсу застосовано:",
        "Restart shell apps for full effect." => "Перезапустіть програми оболонки для повного ефекту.",
        "Settings will flip live; restart other shell apps for full effect." => "Параметри перемкнулися наживо; перезапустіть інші програми оболонки для повного ефекту.",
        "Window frames colour set to" => "Колір рамок вікон встановлено на",
        "Taskbar tint set to" => "Відтінок панелі завдань встановлено на",
        "Live Wallpaper set to" => "Живі шпалери встановлено на",
        "Modern Color Palette set to" => "Сучасну палітру кольорів встановлено на",
        "Proton frame cap disabled (0 fps)." => "Ліміт кадрів Proton вимкнено (0 FPS).",
        "Proton frame cap set to" => "Ліміт кадрів Proton встановлено на",
        "Custom frame rate cap" => "Власне обмеження частоти кадрів",
        "Any cap from 5 to 2000 FPS, for example your monitor's refresh rate. Same setting as Personalise." => "Будь-яке обмеження від 5 до 2000 FPS, наприклад частота оновлення монітора. Синхронно з Персоналізацією.",
        "For games run through Proton (DXVK and VKD3D); native Linux games are not affected. 0 = no cap; otherwise 30 to 100000." => "Для ігор через Proton (DXVK і VKD3D); на нативні ігри Linux не впливає. 0 = без ліміту; або 30–100000.",
        "fps (applies at next login)." => "FPS (діятиме з наступного входу).",
        "Pinned GPU sync to fastest display" => "Синхронізацію GPU прив'язано до найшвидшого дисплея",
        "Disabled fastest-display GPU sync pin and removed" => "Прив'язку синхронізації GPU до найшвидшого дисплея вимкнено та видалено",
        "Color filter set to" => "Колірний фільтр встановлено:",
        "Color filter strength set to" => "Інтенсивність колірного фільтра встановлено:",
        "Speech rate set to" => "Швидкість мовлення встановлено:",
        "Opened installer for Orca screen reader" => "Відкрито інсталятор для екранного диктора Orca",
        "Waiting for the administrator password to install Orca…" => "Очікування пароля адміністратора для встановлення Orca…",
        "Preparing the Orca screen reader installation…" => "Підготовка до встановлення екранного диктора Orca…",
        "Refreshing the package lists…" => "Оновлення списків пакунків…",
        "Downloading the Orca screen reader:" => "Завантаження екранного диктора Orca:",
        "Installing the Orca screen reader:" => "Встановлення екранного диктора Orca:",
        "Orca screen reader installed." => "Екранний диктор Orca встановлено.",
        "Could not install the Orca screen reader:" => "Не вдалося встановити екранний диктор Orca:",
        "would ask the package helper to install" => "попросив би службу пакунків встановити",
        "Opened installer for" => "Відкрито інсталятор для",
        "Waiting for the administrator password to install the language pack…" => "Очікування пароля адміністратора для встановлення мовного пакета…",
        "Preparing the language pack installation…" => "Підготовка до встановлення мовного пакета…",
        "Downloading the language pack:" => "Завантаження мовного пакета:",
        "Installing the language pack:" => "Встановлення мовного пакета:",
        "Language pack installed." => "Мовний пакет встановлено.",
        "Could not install the language pack:" => "Не вдалося встановити мовний пакет:",
        "The package helper stopped answering." => "Помічник пакунків перестав відповідати.",
        "Sign out and back in after install to activate Fcitx5." => "Вийдіть і зайдіть знову після встановлення, щоб активувати Fcitx5.",
        "Not everything applied:" => "Не все вдалося застосувати:",
        "Could not" => "Не вдалося",
        "could not" => "не вдалося",
        "Link verified:" => "Канал підтверджено:",
        "Link probe:" => "Зонд каналу:",
        "Link status:" => "Стан каналу:",
        "Smooth gaming is on:" => "Плавна гра увімкнена:",
        "FPS cap with VSync. Running games follow at once." => "FPS + VSync. Запущені ігри підхоплять одразу.",
        "PowerMizer set to" => "PowerMizer встановлено на",
        "GPU clocks applied —" => "Частоти GPU застосовано —",
        "CPU clocks applied —" => "Частоти CPU застосовано —",
        "GPU power limit set to" => "Ліміт потужності GPU встановлено на",
        "Variable refresh rate turned" => "Змінну частоту оновлення (VRR)",
        "Colour space set to" => "Колірний простір встановлено:",
        "Colour range set to" => "Діапазон кольорів встановлено:",
        "Bit depth / dithering set to" => "Глибину кольору / дизеринг встановлено:",
        "Max bit depth set to" => "Макс. глибину кольору встановлено:",
        "Default app set to" => "Типову програму встановлено:",
        "Default apps locked" => "Типові програми заблоковано",
        "file types)." => "типів файлів).",
        "Brightness set to" => "Яскравість встановлено на",
        "Power profile set to" => "Профіль живлення встановлено:",
        "Charge limit set to" => "Ліміт заряду встановлено:",
        "CPU mitigations set to" => "Захисні механізми CPU встановлено:",
        "for next reboot." => "для наступного перезавантаження.",
        "Automatic updates turned" => "Автоматичні оновлення",
        "Cursor speed set to" => "Швидкість вказівника встановлено:",
        "Primary button set to" => "Основну кнопку встановлено:",
        "Middle-click paste" => "Вставку середньою кнопкою",
        "Wheel scaling" => "Масштабування коліщатка",
        "Pointer scheme set to" => "Схему вказівників встановлено:",
        "Double-click interval set to" => "Інтервал подвійного клацання встановлено:",
        "Pure flat 1:1 applied." => "Чистий плаский режим 1:1 застосовано.",
        "Automatic sign-in turned on for" => "Автоматичний вхід увімкнено для",
        "Automatic sign-in turned off." => "Автоматичний вхід вимкнено.",
        "Regional format locale set to" => "Локаль регіонального формату встановлено:",
        "Time zone set to" => "Часовий пояс встановлено:",
        "Hardware clock set to" => "Апаратний годинник встановлено:",
        "Notifications for" => "Сповіщення для",
        "GPU performance level set to" => "Рівень продуктивності GPU встановлено:",
        "Off (No filter)" => "Вимк. (без фільтра)",
        "Sync to VBlank set to" => "Синхронізацію VBlank встановлено:",
        "Allow Flipping set to" => "Allow Flipping встановлено:",
        "Variable refresh rate (Adaptive-Sync / VRR)" => "Змінну частоту оновлення (Adaptive-Sync / VRR)",
        "Screen reader announcements" => "Оголошення екранного диктора",
        "AT-SPI2 bridge" => "Міст AT-SPI2",
        "High contrast mode" => "Режим високої контрастності",
        "Always show keyboard focus rings" => "Завжди показувати рамки фокуса клавіатури",
        "Reduce motion" => "Зменшення руху",
        "turned on." => "увімкнено.",
        "turned off." => "вимкнено.",
        "set to On." => "— Увімк.",
        "set to Off." => "— Вимк.",
        "Applied {0}" => "Застосовано {0}",

        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Generic / Chrome / Dialog Formatters
// ---------------------------------------------------------------------------

pub fn on_off(loc: &str, on: bool) -> &'static str {
    tr_for(loc, if on { "On" } else { "Off" })
}

pub struct LocalizedAbout {
    app_name: &'static str,
    version: &'static str,
    summary: &'static str,
    bullets: [&'static str; 3],
    shortcuts: [(&'static str, &'static str); 5],
    footer: &'static str,
}

impl LocalizedAbout {
    pub fn as_about_info(&self) -> AboutInfo<'_> {
        AboutInfo {
            app_name: self.app_name,
            version: self.version,
            summary: self.summary,
            bullets: &self.bullets,
            shortcuts: &self.shortcuts,
            footer: self.footer,
        }
    }
}

pub fn about_info(loc: &str) -> LocalizedAbout {
    LocalizedAbout {
        app_name: tr_for(loc, "NFUA Settings"),
        version: tr_for(loc, "1.0.0 (Native Rust)"),
        summary: tr_for(loc, "Fast native X11 Settings Hub & Classic Control Panel > System."),
        bullets: [
            tr_for(loc, "12 categories & 66 sub-pages matching SETTINGS-MAP.md"),
            tr_for(loc, "Sub-millisecond search & zero-stall async system probes"),
            tr_for(loc, "Live Wallpapers Phase 2 & Classic System ELO Card"),
        ],
        shortcuts: [
            ("Ctrl+F", tr_for(loc, "Find a setting")),
            ("Alt+Left / Backspace", tr_for(loc, "Go back")),
            ("F5", tr_for(loc, "Refresh live settings")),
            ("F1", tr_for(loc, "About NFUA Settings")),
            ("Esc", tr_for(loc, "Close search / Exit")),
        ],
        footer: tr_for(loc, "NFUA OS — Public Domain (Unlicense / CC0 1.0)"),
    }
}

pub fn format_no_results(loc: &str, query: &str) -> String {
    tr_fmt1(loc, "No results for {0}", query)
}

pub fn format_revert_msg(loc: &str, secs: u64) -> String {
    if is_uk(loc) {
        let word = if secs % 10 == 1 && secs % 100 != 11 {
            "секунду"
        } else if (2..=4).contains(&(secs % 10)) && !(12..=14).contains(&(secs % 100)) {
            "секунди"
        } else {
            "секунд"
        };
        return format!("Повернення до попередніх параметрів через {secs} {word}.");
    }
    let s_num = secs.to_string();
    if secs == 1 {
        tr_fmt1(loc, "Going back to the previous settings in {0} second.", &s_num)
    } else {
        tr_fmt1(loc, "Going back to the previous settings in {0} seconds.", &s_num)
    }
}

pub fn format_stored_line(loc: &str, stored: &str, reload: &str) -> String {
    if reload.is_empty() {
        tr_fmt1(loc, "Stored in: {0}", stored)
    } else {
        tr_fmt2(loc, "Stored in: {0}   ·   Applied by: {1}", stored, reload)
    }
}

pub fn format_stored_nvidia_attr(loc: &str, attr: &str, persist_note: &str) -> String {
    tr_fmt2(
        loc,
        "Stored in: X server state (nvidia-settings -a {0}) · {1}",
        attr,
        persist_note,
    )
}

pub fn format_driver_line(loc: &str, drv_lbl: &str) -> String {
    tr_fmt1(loc, "Driver: {0}", drv_lbl)
}

pub fn format_via_file(loc: &str, target: &str, file: &str) -> String {
    tr_fmt2(loc, "{0} via {1}", target, file)
}

pub fn format_fastest_display_label(
    loc: &str,
    name: &str,
    w: u32,
    h: u32,
    rate_s: &str,
    is_primary: bool,
) -> String {
    let rate_tr = tr_rate_str(loc, rate_s);
    let dim = format!("{w}×{h}");
    if is_primary {
        tr_fmt3(loc, "{0} ({1} @ {2}, primary)", name, &dim, &rate_tr)
    } else {
        format!("{name} ({dim} @ {rate_tr})")
    }
}

pub fn format_based_on(loc: &str, real_sys: &str) -> String {
    tr_fmt1(loc, "Based on {0}", real_sys)
}

pub fn format_accent_info(loc: &str, hex: &str) -> String {
    tr_fmt1(
        loc,
        "Shell accent ({0}): controls highlights, links, switches, and Settings icons.",
        hex,
    )
}

pub fn recommended_word(loc: &str) -> &'static str {
    let direct = tr_for(loc, "Recommended");
    if direct != "Recommended" || is_en(loc) {
        return direct;
    }
    let translated = tr_for(loc, "100% (Recommended)");
    if let Some(i) = translated.find('(') {
        let inner = translated[i + 1..].trim_end_matches(')').trim();
        if !inner.is_empty() && inner != "Recommended" {
            return inner;
        }
    }
    "Recommended"
}

pub fn format_resolution_label(loc: &str, rw: u32, rh: u32, recommended: bool) -> String {
    if recommended {
        format!("{rw} × {rh} ({})", recommended_word(loc))
    } else {
        format!("{rw} × {rh}")
    }
}

/// Translate a refresh-rate string formatted as `"{num} Hz"` into `loc`.
pub fn tr_rate_str(loc: &str, rate_s: &str) -> String {
    if is_en(loc) {
        return rate_s.to_string();
    }
    if let Some(num) = rate_s.strip_suffix(" Hz") {
        return tr_fmt1(loc, "{0} Hz", num);
    }
    if let Some(num) = rate_s.strip_suffix("Hz") {
        return tr_fmt1(loc, "{0} Hz", num.trim_end());
    }
    rate_s.to_string()
}

/// Translate dynamic choice labels used in dropdowns and `ItemKind::Choice` buttons.
pub fn tr_choice_label<'a>(loc: &str, lbl: &'a str) -> Cow<'a, str> {
    if let Some(prefix) = lbl.strip_suffix(" (Recommended)") {
        let rec = recommended_word(loc);
        return Cow::Owned(format!("{prefix} ({rec})"));
    }
    if !is_en(loc) {
        if let Some(num) = lbl.strip_suffix("-bit") {
            if num.trim().bytes().all(|b| b.is_ascii_digit()) {
                return Cow::Owned(tr_fmt1(loc, "{0}-bit", num.trim()));
            }
        }
        if let Some(num) = lbl.strip_suffix(" fps") {
            if num.trim().bytes().all(|b| b.is_ascii_digit()) {
                return Cow::Owned(tr_fmt1(loc, "{0} fps", num.trim()));
            }
        }
    }
    tr_dyn_for(loc, lbl)
}

pub fn format_display_mode_line(loc: &str, mon: &str, w: u32, h: u32, rate_s: &str) -> String {
    let rate = tr_rate_str(loc, rate_s);
    format!("{mon} — {w} × {h} @ {rate}")
}

pub fn format_display_no_mode(loc: &str, mon: &str) -> String {
    tr_fmt1(loc, "{0} — no active mode", mon)
}

/// `Link: Uncompressed · 40.0 Gbps…` with the badge in `loc` too.
pub fn format_display_link_line(loc: &str, badge: &str, summary: &str) -> String {
    let s = tr_adv_value(loc, "", summary);
    // "Uncompressed", "Verified", "DSC Active"… are words too.
    let badge = tr_dyn_for(loc, badge);
    tr_fmt2(loc, "Link: {0} · {1}", &badge, &s)
}

pub fn format_drive_line(
    loc: &str,
    label: &str,
    fstype: &str,
    free_gb: f64,
    total_gb: f64,
) -> String {
    tr_fmt4(
        loc,
        "{0} ({1}) — {2} GB free of {3} GB",
        label,
        fstype,
        &format!("{free_gb:.1}"),
        &format!("{total_gb:.1}"),
    )
}

pub fn format_installed_apps_hdr(loc: &str, total: usize) -> String {
    tr_fmt1(loc, "{0} installed packages (dpkg)", &total.to_string())
}

pub fn tr_start_size_dims(loc: &str, cur: &str) -> &'static str {
    tr_for(
        loc,
        match cur {
            "compact" => "407 × 443 px  ·  rows 28 px  ·  icons 22 px  ·  text 12 px",
            "large" => "470 × 560 px  ·  rows 38 px  ·  icons 30 px  ·  text 15 px",
            _ => "407 × 490 px  ·  rows 32 px  ·  icons 24 px  ·  text 13 px",
        },
    )
}

pub fn format_update_card(
    loc: &str,
    up: Option<&sysdata::UpdateSnapshot>,
) -> (bool, String, String, String, String) {
    let Some(up) = up else {
        return (
            false,
            tr_for(loc, "Reading the update state…").to_string(),
            tr_for(loc, "Scanning /var/lib/dpkg/status asynchronously...").to_string(),
            String::new(),
            String::new(),
        );
    };
    let ms_s = format!("{:.1}", up.parse_ms);
    if up.pending_updates == 0 {
        (
            true,
            tr_for(loc, "You're up to date").to_string(),
            tr_fmt3(
                loc,
                "Last checked: {0}   ·   {1} packages scanned in {2} ms",
                &up.last_checked,
                &up.installed_packages.to_string(),
                &ms_s,
            ),
            tr_for(loc, "NFUA OS (Native Rust Shell) — No updates waiting.").to_string(),
            tr_fmt1(loc, "{0} — No updates waiting.", &up.os_channel),
        )
    } else {
        let pend_s = up.pending_updates.to_string();
        let detail_tpl = if up.pending_updates == 1 {
            "{0} update waiting.   Last checked: {1}   ({2} ms)"
        } else {
            "{0} updates waiting.   Last checked: {1}   ({2} ms)"
        };
        (
            false,
            tr_for(loc, "Updates available").to_string(),
            tr_fmt3(loc, detail_tpl, &pend_s, &up.last_checked, &ms_s),
            tr_for(loc, "NFUA OS — Ready").to_string(),
            tr_fmt2(loc, "{0} — {1} package update(s) waiting", &up.os_channel, &pend_s),
        )
    }
}

pub fn format_update_history_line(loc: &str, h: &sysdata::UpdateHistoryItem) -> String {
    if is_en(loc) {
        return format!("{}  ·  {} ({})", h.date, h.action, h.summary);
    }
    let act = match h.action.as_str() {
        "Upgrade" => Cow::Borrowed(tr_for(loc, "Upgrade (history)")),
        "Install" => Cow::Borrowed(tr_for(loc, "Install (history)")),
        other => tr_dyn_for(loc, other),
    };
    let sum = if let Some(n) = h.summary.strip_suffix(" package(s) updated") {
        tr_fmt1(loc, "{0} package(s) updated", n)
    } else {
        h.summary.clone()
    };
    format!("{}  ·  {act} ({sum})", h.date)
}

pub fn tr_font_loading(loc: &str) -> String {
    tr_fmt1(loc, "{0} — loading fonts…", tr_for(loc, "Automatic (default)"))
}

pub fn tr_font_picker_label(loc: &str, raw_label: &str) -> String {
    if is_en(loc) {
        return raw_label.to_string();
    }
    if let Some(rest) = raw_label.strip_prefix("Automatic (default) — ") {
        return tr_fmt1(loc, "Automatic (default) — {0}", rest);
    }
    if let Some(cur) = raw_label.strip_suffix(" (not installed)") {
        return tr_fmt1(loc, "{0} (not installed)", cur);
    }
    raw_label.to_string()
}

pub fn tr_font_dropdown_options(loc: &str, opts: Vec<(String, String)>) -> Vec<(String, String)> {
    if is_en(loc) {
        return opts;
    }
    opts.into_iter()
        .map(|(k, lbl)| (k, tr_font_picker_label(loc, &lbl)))
        .collect()
}

pub fn format_font_smoothing_state_line(loc: &str, on: bool) -> String {
    let state_s = tr_for(loc, if on { "Smooth" } else { "Hard pixels" });
    tr_fmt1(loc, "Shell-wide setting (~/.config/nfua/shell/fonts.json): {0}", state_s)
}

// ---------------------------------------------------------------------------
// Hardware / Classic System / Performance Index Card
// ---------------------------------------------------------------------------

pub fn tr_hw_processor(loc: &str, hw: &HardwareInfo) -> String {
    let s = hw.processor_line();
    if is_en(loc) {
        return s;
    }
    let s = rep_wrap(s, loc, " ", "GHz", "");
    rep_exact(s, loc, "Processor")
}

pub fn tr_hw_memory(loc: &str, hw: &HardwareInfo) -> String {
    let s = hw.memory_line();
    if is_en(loc) {
        return s;
    }
    let s = rep_wrap(s, loc, " ", "GB", "");
    rep_wrap(s, loc, " ", "usable", "")
}

pub fn tr_hw_arch<'a>(loc: &str, arch: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(arch);
    }
    if arch == "64-bit Operating System, x64-based processor" {
        return Cow::Borrowed(tr_for(loc, "64-bit Operating System, x64-based processor"));
    }
    if arch == "64-bit Operating System, ARM-based processor" {
        return Cow::Borrowed(tr_for(loc, "64-bit Operating System, ARM-based processor"));
    }
    if let Some(bits) = arch.strip_suffix("-bit Operating System") {
        return Cow::Owned(tr_fmt1(loc, "{0}-bit Operating System", bits));
    }
    Cow::Borrowed(arch)
}

pub fn tr_hw_pen_touch<'a>(loc: &str, pt: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(pt);
    }
    if let Some(rest) = pt.strip_prefix("Pen or Touch Input is available (") {
        let name = rest.strip_suffix(')').unwrap_or(rest);
        return Cow::Owned(tr_fmt1(loc, "Pen or Touch Input is available ({0})", name));
    }
    tr_dyn_for(loc, pt)
}

pub fn tr_bench_tier_name(loc: &str, tier_id: &str, en_name: &str) -> &'static str {
    let canonical = match tier_id {
        "potato-pc" => "Potato PC",
        "wooden-pc" => "Wooden PC",
        "toaster" => "Toaster",
        "office-pc" => "Office PC",
        "gaming-pc" => "Gaming PC",
        "esports-pc" => "Esports PC",
        "supercomputer" => "Supercomputer",
        _ => sysdata::TIERS
            .iter()
            .find(|t| t.name == en_name)
            .map(|t| t.name)
            .unwrap_or("Office PC"),
    };
    tr_for(loc, canonical)
}

pub fn tr_bench_top_pct<'a>(loc: &str, en_label: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(en_label);
    }
    // Format from sysdata: "Top X% in the world"
    if let Some(rest) = en_label
        .strip_prefix("Top ")
        .and_then(|s| s.strip_suffix(" in the world"))
    {
        return Cow::Owned(tr_fmt1(loc, "Top {0} in the world", rest));
    }
    tr_dyn_for(loc, en_label)
}

pub fn tr_bench_unit(loc: &str, is_v3: bool) -> &'static str {
    if is_v3 {
        "ELO"
    } else {
        tr_for(loc, "PTS")
    }
}

pub fn tr_classic_search_hit(loc: &str) -> String {
    tr_for(loc, "System   —   Control Panel (Classic)").to_string()
}

// ---------------------------------------------------------------------------
// Advanced Display
// ---------------------------------------------------------------------------

pub fn format_probed_fields(loc: &str, count: usize, ms: f64) -> String {
    let ms_txt = if ms < 1.0 {
        tr_for(loc, "< 1 ms").to_string()
    } else {
        tr_fmt1(loc, "{0} ms", &format!("{ms:.0}"))
    };
    tr_fmt2(loc, "{0} fields · probed in {1}", &count.to_string(), &ms_txt)
}

pub fn tr_adv_lag_summary(loc: &str, raw: &str) -> String {
    if is_en(loc) {
        return raw.to_string();
    }
    raw.lines()
        .map(|l| tr_adv_lag_line(loc, l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tr_adv_lag_line(loc: &str, line: &str) -> String {
    if line == crate::adv_display::NO_LAG_TEXT {
        return tr_for(loc, crate::adv_display::NO_LAG_TEXT).to_string();
    }
    if line == "Not everything could be read: see the lines below." {
        return tr_for(loc, "Not everything could be read: see the lines below.").to_string();
    }
    let clean = line.strip_prefix("⚠  ").unwrap_or(line);
    let prefix = if line.starts_with("⚠  ") { "⚠  " } else { "" };
    for known in [
        "Desktop compositor (xfwm4 use_compositing) is ON — adds 1–2 frames of input lag.",
        "The window compositor is on: every frame waits for compositing (extra input lag).",
        "Display VRR / G-SYNC Compatible is ON — keep Off if you notice VRR flicker or micro-latency.",
        "Variable refresh rate is on: can add latency or flicker on some panels.",
        "Driver Sync to VBlank is ON — limits OpenGL apps to the monitor refresh rate.",
        "Sync to VBlank is on: OpenGL apps deferring to the driver wait for vertical blank.",
        "Allow Flipping is OFF — full-screen OpenGL games copy frames instead of page-flipping.",
        "Allow Flipping is off: full-screen OpenGL frames are copied instead of page-flipped.",
    ] {
        if clean == known {
            return format!("{prefix}{}", tr_for(loc, known));
        }
    }
    if clean.starts_with("The monitor has no active mode (black screen):") {
        return format!(
            "{prefix}{}",
            tr_for(
                loc,
                "The monitor has no active mode (black screen): switch the monitor off and on, or unplug its cable and plug it in again.",
            )
        );
    }
    if let Some(rest) = clean.strip_prefix("Refresh rate is ") {
        if let Some((cur_r, after_offers)) = rest.split_once(" while the monitor offers ") {
            if let Some((best_r, res_tail)) = after_offers.split_once(" at ") {
                let res_clean = res_tail.trim_end_matches('.');
                let cur_tr = tr_rate_str(loc, cur_r);
                let best_tr = tr_rate_str(loc, best_r);
                return format!(
                    "{prefix}{}",
                    tr_fmt3(
                        loc,
                        "Refresh rate is {0} while the monitor offers {1} at {2}.",
                        &cur_tr,
                        &best_tr,
                        res_clean,
                    )
                );
            }
        }
    }
    line.to_string()
}

pub fn tr_adv_value<'a>(loc: &str, row_id: &str, val: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(val);
    }
    if row_id == "compositor" {
        if val == "Off (lowest input lag)" {
            return Cow::Borrowed(tr_for(loc, "Off (lowest input lag)"));
        }
        if val == "On (adds ~1–2 frames of latency)" {
            return Cow::Borrowed(tr_for(loc, "On (adds ~1–2 frames of latency)"));
        }
    }
    if row_id == "vblank" {
        if val.starts_with("Off (lowest latency") {
            return Cow::Borrowed(tr_for(
                loc,
                "Off (lowest latency; per-game V-Sync settings win)",
            ));
        }
        if val.starts_with("On (forced by driver") {
            return Cow::Borrowed(tr_for(loc, "On (forced by driver for OpenGL apps)"));
        }
    }
    if row_id == "flipping" {
        if val.starts_with("On (direct") {
            return Cow::Borrowed(tr_for(loc, "On (direct page-flipping in full-screen OpenGL)"));
        }
        if val.starts_with("Off (extra copy") {
            return Cow::Borrowed(tr_for(loc, "Off (extra frame copy — higher latency)"));
        }
    }
    if val == "None (not configured · proton-fps-limit.conf)" {
        return Cow::Borrowed(tr_for(loc, "None (not configured · proton-fps-limit.conf)"));
    }
    if let Some(rest) = val.strip_prefix("None (0 fps)") {
        return Cow::Owned(format!("{}{}", tr_for(loc, "Unlimited (0 fps)"), rest));
    }
    if val == "No monitor detected" {
        return Cow::Borrowed(tr_for(loc, "No monitor detected"));
    }
    if val == "Monitor reports no variable refresh range" {
        return Cow::Borrowed(tr_for(loc, "Monitor reports no variable refresh range"));
    }
    if val.starts_with("No mode in force (black screen):") {
        return Cow::Borrowed(tr_for(
            loc,
            "No mode in force (black screen): switch the monitor off and on or replug the cable",
        ));
    }
    let mut s = val.to_string();
    // Structured phrase substitutions (preserving hardware/driver names verbatim)
    s = rep_wrap(s, loc, " · ", "also connected", ": ");
    s = rep_wrap(s, loc, " · ", "also", ": ");
    s = rep_wrap(s, loc, " · ", "the monitor's highest here", "");
    s = rep_wrap(s, loc, " · ", "the monitor offers", " ");
    s = rep_wrap(s, loc, " (", "from EDID", ")");
    s = s.replace(" to ", " – ");
    s = rep_wrap(s, loc, " · ", "blocked in X configuration (xorg.conf.d)", "");
    s = rep_wrap(s, loc, " · ", "disabled in X metamode", "");
    s = rep_wrap(s, loc, " · ", "active now", "");
    s = rep_exact(s, loc, "G-SYNC: off");
    s = rep_exact(s, loc, "G-SYNC: on");
    s = rep_exact(s, loc, "indicator: off");
    s = rep_exact(s, loc, "indicator: on");
    s = rep_exact(s, loc, "permission: no");
    s = rep_exact(s, loc, "permission: yes");
    s = rep_exact(s, loc, "not given");
    s = rep_exact(s, loc, "not exposed");
    s = rep_wrap(s, loc, " · ", "card max", " ");
    s = rep_wrap(s, loc, "", "shell scale", " ");
    s = rep_exact(s, loc, "from next sign-in");
    s = rep_wrap(s, loc, " · ", "dithering off", "");
    s = rep_wrap(s, loc, " · ", "dithering", " ");
    s = rep_exact(s, loc, "Dithering: Off");
    s = rep_wrap(s, loc, "", "Dithering", ": ");
    s = rep_exact(s, loc, "12-bit");
    s = rep_exact(s, loc, "10-bit");
    s = rep_exact(s, loc, "8-bit");
    s = rep_exact(s, loc, "6-bit");
    s = rep_exact(s, loc, "Limited (16–235)");
    s = rep_exact(s, loc, "Full (0–255)");
    s = rep_exact(s, loc, "Limited 16:235");
    s = rep_exact(s, loc, "Full 0:255");
    s = rep_exact(s, loc, "Integrated Graphics");
    s = rep_wrap(s, loc, "", "Verified via EDID", " (");
    s = rep_wrap(s, loc, ") + ", "NVIDIA active link", " (");
    s = rep_wrap(s, loc, "", "Verified", " · HDMI 2.1 ");
    s = rep_wrap(s, loc, "", "Verified", " · HDMI ");
    s = rep_wrap(s, loc, "", "Verified", " · DisplayPort ");
    s = rep_exact(s, loc, "FRL/uncompressed");
    s = rep_exact(s, loc, "TMDS/uncompressed");
    s = rep_wrap(s, loc, " (", "EDID max", ")");
    s = rep_wrap(s, loc, " (", "EDID max", " ");
    s = rep_exact(s, loc, "stream (8–10 bpc)");
    s = rep_wrap(s, loc, " ", "Hz", "");
    s = rep_wrap(s, loc, " ", "W", "");
    s = rep_wrap(s, loc, " ", "mm", ")");
    s = rep_wrap(s, loc, " ", "fps", "");
    s = rep_exact(s, loc, "fps");
    s = rep_exact(s, loc, "at once; ~/.nvidia-settings-rc restores it at next login");
    s = rep_exact(s, loc, "at once; nothing saves it across logins");
    s = rep_wrap(s, loc, "", "Off", " (");
    s = rep_wrap(s, loc, "", "On", " (");
    if s == "Off" {
        return Cow::Borrowed(tr_for(loc, "Off"));
    }
    if s == "On" {
        return Cow::Borrowed(tr_for(loc, "On"));
    }
    if s == "Unknown" {
        return Cow::Borrowed(tr_for(loc, "Unknown"));
    }
    Cow::Owned(s)
}

pub fn tr_nv_persistence_note(loc: &str, note: &str) -> Cow<'static, str> {
    if is_en(loc) {
        return Cow::Owned(note.to_string());
    }
    let s = rep_exact(
        note.to_string(),
        loc,
        "at once; ~/.nvidia-settings-rc restores it at next login",
    );
    let s = rep_exact(s, loc, "at once; nothing saves it across logins");
    Cow::Owned(s)
}

pub fn adv_mode_is_ok(msg: &str) -> bool {
    let cur = i18n::current_locale();
    msg.starts_with("Applied")
        || msg.starts_with("The previous display settings are")
        || msg.starts_with("Link verified")
        || msg.starts_with("Display link verified")
        || msg.starts_with("Застосовано")
        || msg.starts_with("Попередні параметри дисплея")
        || msg.starts_with("Канал підтверджено")
        || msg.starts_with("Канал дисплея підтверджено")
        || msg.starts_with(tr_for(cur, "Applied"))
        || msg.starts_with(tr_for(cur, "The previous display settings are back."))
        || msg.starts_with(tr_for(cur, "Link verified:"))
}

pub fn adv_mode_is_warn(msg: &str) -> bool {
    let cur = i18n::current_locale();
    msg.starts_with("Dry-run")
        || msg.starts_with("Пробний запуск")
        || msg.starts_with("Link probe:")
        || msg.starts_with("Зонд каналу:")
        || msg.starts_with("Link status:")
        || msg.starts_with("Стан каналу:")
        || msg.starts_with("Display link check:")
        || msg.starts_with("Display link status:")
        || msg.starts_with("Перевірка каналу дисплея:")
        || msg.starts_with("Стан каналу дисплея:")
        || msg.contains("EDID verified on /dev/i2c-")
        || msg.contains("Підтверджено через EDID (/dev/i2c-")
        || msg.starts_with(tr_for(cur, "Dry-run:"))
        || msg.starts_with(tr_for(cur, "Link probe:"))
        || msg.starts_with(tr_for(cur, "Link status:"))
        || msg.starts_with(tr_for(cur, "Display link check:"))
        || msg.starts_with(tr_for(cur, "Display link status:"))
}

// ---------------------------------------------------------------------------
// render_live.rs Helpers (GPU, CPU, Battery, Laptop, Mitigations, ZRAM, Time/Region/Lang)
// ---------------------------------------------------------------------------

pub fn tr_form_factor(loc: &str, ff: FormFactor) -> &'static str {
    tr_for(loc, ff.label())
}

pub fn tr_gpu_count(loc: &str, n: usize) -> String {
    match n {
        0 => tr_for(loc, "No GPU detected").to_string(),
        1 => tr_for(loc, "1 GPU detected").to_string(),
        n => tr_fmt1(loc, "{0} GPUs detected", &n.to_string()),
    }
}

pub fn tr_gpu_pill(loc: &str, c: &GpuCard) -> String {
    if is_en(loc) {
        return c.pill_label();
    }
    let kind = tr_for(
        loc,
        if c.role == GpuRole::Integrated {
            "Integrated"
        } else {
            "Discrete"
        },
    );
    if c.suspended_rtd3 {
        tr_fmt2(loc, "{0} {1} · sleeping", c.vendor.label(), kind)
    } else {
        format!("{} {kind}", c.vendor.label())
    }
}

pub fn tr_gpu_role(loc: &str, c: &GpuCard) -> &'static str {
    tr_for(loc, c.role_label())
}

pub fn tr_gpu_device_row(loc: &str, c: &GpuCard) -> (&'static str, String) {
    if is_en(loc) {
        return crate::gpu_tuning::device_row(c);
    }
    let mut parts = vec![c.card.clone()];
    if !c.pci_slot.is_empty() {
        parts.push(format!("PCI {}", c.pci_slot));
    }
    if !c.driver.is_empty() {
        parts.push(tr_fmt1(loc, "driver {0}", &c.driver));
    }
    parts.push(tr_gpu_role(loc, c).to_string());
    (tr_for(loc, "Device"), parts.join(" · "))
}

pub fn tr_gpu_display_name(loc: &str, c: &GpuCard) -> String {
    let raw = c.display_name();
    if is_en(loc) {
        return raw;
    }
    rep_wrap(raw, loc, " ", "graphics", " (")
}

pub fn tr_gpu_power_state(loc: &str, c: &GpuCard) -> String {
    if is_en(loc) {
        return crate::gpu_tuning::power_state_text(c);
    }
    if c.suspended_rtd3 {
        tr_for(loc, "Sleeping (RTD3 · powered off)").to_string()
    } else if c.runtime_status.is_empty() || c.runtime_status.eq_ignore_ascii_case("active") {
        tr_for(loc, "Active").to_string()
    } else {
        crate::gpu_tuning::power_state_text(c)
    }
}

pub fn tr_gpu_suspended_badge(loc: &str) -> &'static str {
    tr_for(loc, crate::gpu_tuning::SUSPENDED_BADGE)
}

pub fn tr_gpu_amd_rows(loc: &str, c: &GpuCard, t: &AmdTelemetry) -> Vec<(&'static str, String)> {
    if is_en(loc) {
        return crate::gpu_tuning::amd_rows(c, t);
    }
    let mhz = |v: Option<u32>| v.map(|m| format_mhz(loc, m)).unwrap_or_else(|| "—".into());
    let watts = |v: Option<f64>| {
        v.map(|w| tr_fmt1(loc, "{0} W", &format!("{w:.0}")))
            .unwrap_or_else(|| "—".into())
    };
    let mut rows = vec![
        (tr_for(loc, "GPU"), tr_gpu_display_name(loc, c)),
        tr_gpu_device_row(loc, c),
    ];
    let temp = t.temp_c.map(|v| format!("{v:.0} °C")).unwrap_or_else(|| "— °C".into());
    let fan = match (t.fan_pct, t.fan_rpm) {
        (Some(p), Some(r)) => tr_fmt2(loc, "Fan {0}% ({1} RPM)", &format!("{p:.0}"), &r.to_string()),
        (Some(p), None) => tr_fmt1(loc, "Fan {0}%", &format!("{p:.0}")),
        (None, Some(r)) => tr_fmt1(loc, "Fan {0} RPM", &r.to_string()),
        (None, None) => tr_for(loc, "Fan n/a").to_string(),
    };
    rows.push((tr_for(loc, "Thermals & Power"), format!("{temp} · {fan} · {}", watts(t.power_w))));
    let cap = match (t.cap_w, t.cap_min_w, t.cap_max_w) {
        (Some(c), Some(lo), Some(hi)) => tr_fmt3(
            loc,
            "{0} W (range {1} – {2} W)",
            &format!("{c:.0}"),
            &format!("{lo:.0}"),
            &format!("{hi:.0}"),
        ),
        (Some(c), _, _) => tr_fmt1(loc, "{0} W", &format!("{c:.0}")),
        _ => tr_for(loc, "Not exposed by this card").to_string(),
    };
    rows.push((tr_for(loc, "Power Cap"), cap));
    rows.push((
        tr_for(loc, "Core Clock"),
        tr_fmt2(loc, "{0} live (max {1})", &mhz(t.sclk.cur), &mhz(t.sclk.max())),
    ));
    let vram_val = if t.mclk.levels.is_empty() {
        tr_fmt2(loc, "{0} live (max {1})", &mhz(t.mclk.cur), &mhz(t.mclk.max()))
    } else {
        let lvls = t.mclk.levels.iter().map(u32::to_string).collect::<Vec<_>>().join(" / ");
        tr_fmt3(loc, "{0} live (max {1} · steps {2})", &mhz(t.mclk.cur), &mhz(t.mclk.max()), &lvls)
    };
    rows.push((tr_for(loc, "VRAM Clock"), vram_val));
    rows.push((
        tr_for(loc, "DPM Performance Level"),
        if t.perf_level.is_empty() { "—".into() } else { t.perf_level.clone() },
    ));
    rows
}

pub fn tr_gpu_amd_plan_label(loc: &str, plan: &str, en_lbl: &'static str) -> &'static str {
    let canonical = match plan {
        "power-saver" => "Power Saver (low)",
        "balanced" => "Balanced Snappy (auto)",
        "performance" => "High Performance (3D Fullscreen)",
        "max-performance" => "Max Performance (high — No Downclock)",
        _ => en_lbl,
    };
    tr_for(loc, canonical)
}

pub fn tr_gpu_amd_note(loc: &str, has_cap: bool, has_nv: bool) -> String {
    let mut note = tr_for(
        loc,
        "Sets power_dpm_force_performance_level through the GPU helper (io.github.nfuaos.Gpu1.ApplyPowerPlan, password prompt). On battery the driver keeps auto.",
    )
    .to_string();
    note.push(' ');
    if !has_cap {
        note.push_str(tr_for(loc, "This card does not expose a manual power cap."));
    } else {
        note.push_str(tr_for(loc, "The power cap is shown read-only."));
    }
    if has_nv {
        note.push(' ');
        note.push_str(tr_for(
            loc,
            "With an NVIDIA card present, the helper applies power plans to the NVIDIA card first.",
        ));
    }
    note
}

pub fn tr_gpu_intel_rows(loc: &str, c: &GpuCard, t: &IntelTelemetry) -> Vec<(&'static str, String)> {
    if is_en(loc) {
        return crate::gpu_tuning::intel_rows(c, t);
    }
    let mhz = |v: Option<u32>| v.map(|m| format_mhz(loc, m)).unwrap_or_else(|| "—".into());
    let mut rows = vec![
        (tr_for(loc, "GPU"), tr_gpu_display_name(loc, c)),
        tr_gpu_device_row(loc, c),
    ];
    let live = match (t.cur_mhz, t.act_mhz) {
        (Some(cur), Some(act)) if act != cur => {
            tr_fmt2(loc, "{0} MHz requested · {1} MHz actual", &cur.to_string(), &act.to_string())
        }
        (cur, act) => tr_fmt1(loc, "{0} live", &mhz(act.or(cur))),
    };
    rows.push((tr_for(loc, "GT Clock"), live));
    rows.push((tr_for(loc, "Allowed Range"), format!("{} – {}", mhz(t.min_mhz), mhz(t.max_mhz))));
    let mut hw = format!("RPn {} · RP0 {}", mhz(t.rpn_mhz), mhz(t.rp0_mhz));
    if let Some(b) = t.boost_mhz {
        hw.push_str(" · ");
        hw.push_str(&tr_fmt1(loc, "boost {0} MHz", &b.to_string()));
    }
    rows.push((tr_for(loc, "Hardware Range"), hw));
    rows.push((
        tr_for(loc, "Driver Layout"),
        if t.xe { "xe (tile0/gt0/freq0)".into() } else { "i915 (gt_*_freq_mhz)".into() },
    ));
    rows
}

pub fn tr_gpu_clock_mode_btn(loc: &str, m: ClockMode) -> &'static str {
    tr_for(loc, m.button_label())
}

pub fn tr_gpu_clock_mode_short(loc: &str, m: ClockMode) -> &'static str {
    tr_for(loc, m.short_label())
}

pub fn tr_gpu_telemetry_rows(loc: &str, st: &GpuClocksState) -> Vec<(&'static str, String)> {
    if is_en(loc) {
        return crate::gpu_clocks::telemetry_rows(st);
    }
    let t = st.telemetry.clone().unwrap_or_default();
    let c = st.clocks.as_ref();
    let mut rows = Vec::with_capacity(6);
    let name = if t.name.is_empty() { "NVIDIA GPU".to_string() } else { t.name.clone() };
    rows.push((
        tr_for(loc, "GPU & P-State"),
        if t.pstate.is_empty() { name } else { format!("{name} · {}", t.pstate) },
    ));
    let temp = t.temp_c.map(|v| format!("{v:.0} °C")).unwrap_or_else(|| "— °C".into());
    let fan = t
        .fan_pct
        .map(|v| tr_fmt1(loc, "Fan {0}%", &format!("{v:.0}")))
        .unwrap_or_else(|| tr_for(loc, "Fan n/a").to_string());
    let pw = t
        .power_draw_w
        .map(|v| tr_fmt1(loc, "{0} W", &format!("{v:.1}")))
        .unwrap_or_else(|| tr_fmt1(loc, "{0} W", "—"));
    rows.push((tr_for(loc, "Thermals & Power"), format!("{temp} · {fan} · {pw}")));

    let mhz = |v: Option<u32>| v.map(|m| format_mhz(loc, m)).unwrap_or_else(|| "—".into());
    let max_gr = t.max_gr_mhz.or(c.map(|c| c.max_gr_mhz));
    let cap = match c.and_then(|c| c.core_cap_mhz) {
        Some(m) => tr_fmt1(loc, "cap {0} MHz", &m.to_string()),
        None => tr_for(loc, "Unlimited").to_string(),
    };
    rows.push((
        tr_for(loc, "Core Clock"),
        tr_fmt3(loc, "{0} live (max {1} · {2})", &mhz(t.cur_gr_mhz), &mhz(max_gr), &cap),
    ));
    let max_mem = t.max_mem_mhz.or(c.map(|c| c.max_mem_mhz));
    let floor = match c.and_then(|c| c.vram_floor_mhz) {
        Some(m) => tr_fmt1(loc, "floor {0} MHz", &m.to_string()),
        None => tr_for(loc, "floor stock").to_string(),
    };
    rows.push((
        tr_for(loc, "VRAM Clock"),
        tr_fmt3(loc, "{0} live ({1} · max {2})", &mhz(t.cur_mem_mhz), &floor, &mhz(max_mem)),
    ));

    if let Some(c) = c {
        let mut parts = vec![tr_gpu_clock_mode_short(loc, c.mode).to_string()];
        parts.push(
            tr_for(loc, if c.follow_power_plan { "Follows Power Plan" } else { "Manual" }).to_string(),
        );
        parts.push(
            tr_for(
                loc,
                if c.boot_persisted {
                    "Boot enabled (AC only)"
                } else {
                    "Not applied at boot"
                },
            )
            .to_string(),
        );
        if c.on_battery {
            parts.push(tr_for(loc, "On battery (boot step skipped)").to_string());
        }
        rows.push((tr_for(loc, "Mode & Boot"), parts.join(" · ")));
    }
    if st.telemetry_source == GpuClockSource::NvidiaSmi || st.clocks_source == GpuClockSource::NvidiaSmi {
        rows.push((
            tr_for(loc, "Source"),
            tr_for(
                loc,
                if st.helper_clocks {
                    "nvidia-smi (live numbers) + GPU helper (clock policy)"
                } else {
                    "nvidia-smi, read-only (the GPU helper does not report clocks yet)"
                },
            )
            .to_string(),
        ));
    }
    rows
}

pub fn format_gpu_power_boot(loc: &str, boot_w: Option<f64>) -> String {
    boot_w
        .map(|w| tr_fmt1(loc, "{0} W (gpu-power-limit.service)", &format!("{w:.0}")))
        .unwrap_or_else(|| tr_for(loc, "Not persisted at boot").to_string())
}

pub fn format_gpu_power_active(loc: &str, cur_w: f64, def_w: f64) -> String {
    tr_fmt2(loc, "{0} W (default {1} W)", &format!("{cur_w:.0}"), &format!("{def_w:.0}"))
}

pub fn format_gpu_power_range(loc: &str, min_w: f64, max_w: f64) -> String {
    tr_fmt2(loc, "{0} W – {1} W", &format!("{min_w:.0}"), &format!("{max_w:.0}"))
}

pub fn format_watts(loc: &str, w: u32) -> String {
    tr_fmt1(loc, "{0} W", &w.to_string())
}

pub fn format_mhz(loc: &str, mhz: u32) -> String {
    tr_fmt1(loc, "{0} MHz", &mhz.to_string())
}

pub fn format_gpu_vram_snappy_note(loc: &str, rec: u32, min_mem: u32) -> String {
    tr_fmt2(
        loc,
        "Keeps VRAM at {0} MHz or more. Prevents VRAM from dropping to {1} MHz (P8) on high-Hz/4K displays — kills 1-second window-drag lag at ~19 W & 0% fan.",
        &rec.to_string(),
        &min_mem.to_string(),
    )
}

pub fn format_gpu_vram_max_note(loc: &str, max_mem: u32) -> String {
    tr_fmt1(
        loc,
        "VRAM stays at its full {0} MHz all the time (most power, no downclock).",
        &max_mem.to_string(),
    )
}

pub fn format_gpu_vram_custom_note(loc: &str, min_mem: u32, max_mem: u32) -> String {
    tr_fmt2(
        loc,
        "Pick the lowest VRAM clock allowed, {0} – {1} MHz.",
        &min_mem.to_string(),
        &max_mem.to_string(),
    )
}

pub fn tr_cpu_mode_btn(loc: &str, m: CpuMode) -> &'static str {
    tr_for(loc, m.button_label())
}

pub fn tr_cpu_mode_short(loc: &str, m: CpuMode) -> &'static str {
    tr_for(
        loc,
        match m {
            CpuMode::Stock => "Stock",
            CpuMode::PowerSaver => "Power Saver",
            CpuMode::Balanced => "Balanced Snappy",
            CpuMode::High => "High Perf",
            CpuMode::Max => "Max Perf",
            CpuMode::Custom => "Custom",
        },
    )
}

pub fn tr_cpu_note(loc: &str, mode: CpuMode, floor: u32, cap: u32) -> String {
    match mode {
        CpuMode::Stock => tr_for(loc, "Stock: the driver's own range and defaults.").to_string(),
        CpuMode::PowerSaver => {
            tr_for(loc, "Lowest floor, power-saving EPP and Turbo off: coolest and quietest.").to_string()
        }
        CpuMode::Balanced => tr_fmt1(
            loc,
            "Keeps every core at {0} MHz or more so the desktop never feels sluggish after idle.",
            &floor.to_string(),
        ),
        CpuMode::High => tr_fmt1(
            loc,
            "Keeps every core at {0} MHz or more with a performance-leaning EPP.",
            &floor.to_string(),
        ),
        CpuMode::Max => tr_fmt1(
            loc,
            "Every core stays at {0} MHz: zero downclock (most power and heat).",
            &cap.to_string(),
        ),
        CpuMode::Custom => tr_for(loc, "Your own floor, cap, governor, EPP and Turbo.").to_string(),
    }
}

pub fn format_cpu_summary_note(loc: &str, gov: &str, epp: &str) -> String {
    let g = if gov.is_empty() { "—" } else { gov };
    let e = if epp.is_empty() {
        tr_for(loc, "not exposed")
    } else {
        epp
    };
    tr_fmt2(loc, "Governor {0} · EPP {1} (pick Custom to choose them yourself).", g, e)
}

pub fn tr_cpu_telemetry_rows(loc: &str, st: &CpuClocksState) -> Vec<(&'static str, String)> {
    if is_en(loc) {
        return crate::cpu_clocks::telemetry_rows(st);
    }
    let c = &st.info;
    let model = if c.model.is_empty() {
        tr_for(loc, "Processor").to_string()
    } else {
        c.model.clone()
    };
    if !c.available {
        let clock = if c.cur_mhz_avg > 0 {
            if c.cur_mhz_max.saturating_sub(c.cur_mhz_min) <= 25 {
                let r = ((c.cur_mhz_avg + 50) / 100) * 100;
                let shown = if r.abs_diff(c.cur_mhz_avg) <= 10 { r } else { c.cur_mhz_avg };
                format_mhz(loc, shown)
            } else {
                tr_fmt3(
                    loc,
                    "{0} MHz (min {1} · max {2})",
                    &c.cur_mhz_avg.to_string(),
                    &c.cur_mhz_min.to_string(),
                    &c.cur_mhz_max.to_string(),
                )
            }
        } else {
            "—".into()
        };
        let locked_note = if c.bios_locked_note == crate::cpu_clocks::LOCKED_NOTE {
            tr_for(loc, crate::cpu_clocks::LOCKED_NOTE).to_string()
        } else if let Some(drv) = c.bios_locked_note
            .strip_prefix(crate::cpu_clocks::LOCKED_NOTE)
            .and_then(|rest| rest.trim().strip_prefix('('))
            .and_then(|s| s.strip_suffix(" reports one fixed clock.)"))
        {
            let drv_tr = if drv == "The driver" { tr_for(loc, "The driver") } else { drv };
            tr_fmt1(
                loc,
                "Locked in BIOS/firmware ({0} reports one fixed clock).",
                drv_tr,
            )
        } else {
            c.bios_locked_note.clone()
        };
        let mut rows = vec![
            (tr_for(loc, "CPU Model"), model),
            (
                tr_for(loc, "Live Fixed Clock"),
                if c.cpu_count > 0 {
                    tr_fmt2(loc, "{0} · {1} cores", &clock, &c.cpu_count.to_string())
                } else {
                    clock
                },
            ),
            (tr_for(loc, "Status"), locked_note),
        ];
        if !c.driver.is_empty() {
            rows.push((tr_for(loc, "Driver"), c.driver.clone()));
        }
        rows.push((tr_for(loc, "Profile"), tr_form_factor(loc, c.form_factor).into()));
        return rows;
    }
    let mut rows = vec![
        (tr_for(loc, "CPU Model"), model),
        (
            tr_for(loc, "Driver · Cores"),
            tr_fmt2(
                loc,
                "{0} · {1} cores",
                if c.driver.is_empty() { "cpufreq" } else { &c.driver },
                &c.cpu_count.to_string(),
            ),
        ),
        (
            tr_for(loc, "Live MHz"),
            tr_fmt3(
                loc,
                "{0} / {1} / {2} MHz (min / avg / max)",
                &c.cur_mhz_min.to_string(),
                &c.cur_mhz_avg.to_string(),
                &c.cur_mhz_max.to_string(),
            ),
        ),
        (
            tr_for(loc, "Range"),
            tr_fmt4(
                loc,
                "hardware {0} – {1} MHz · now {2} – {3} MHz",
                &c.hw_min_mhz.to_string(),
                &c.hw_max_mhz.to_string(),
                &c.cur_min_mhz.to_string(),
                &c.cur_max_mhz.to_string(),
            ),
        ),
    ];
    let gov = if c.governor.is_empty() { "—" } else { &c.governor };
    let epp = if c.epp.is_empty() { tr_for(loc, "not exposed") } else { &c.epp };
    let turbo = match (c.turbo_supported, c.turbo_on) {
        (false, _) => tr_for(loc, "not supported"),
        (true, true) => tr_for(loc, "On"),
        (true, false) => tr_for(loc, "Off"),
    };
    rows.push(("Governor · EPP · Turbo", format!("{gov} · {epp} · Turbo {turbo}")));
    let prof = [
        tr_form_factor(loc, c.form_factor).to_string(),
        tr_cpu_mode_short(loc, c.mode).to_string(),
        tr_for(
            loc,
            if c.boot_persisted {
                "Boot enabled (AC only)"
            } else {
                "Not applied at boot"
            },
        )
        .to_string(),
    ];
    rows.push((tr_for(loc, "Profile"), prof.join(" · ")));
    if st.source == CpuSource::Sysfs {
        rows.push((
            tr_for(loc, "Source"),
            tr_for(loc, "sysfs, read-only (the helper does not report CPU clocks yet)").to_string(),
        ));
    }
    rows
}

pub fn format_mouse_speed_val(loc: &str, notch: i64, speed: f64, adaptive: bool) -> String {
    let prof = tr_for(loc, if adaptive { "Adaptive" } else { "Flat" });
    format!("{notch} / 11  ({speed:+.1}, {prof})")
}

pub fn format_scroll_lines(loc: &str, lines: i64) -> String {
    tr_fmt1(loc, "{0} lines", &lines.to_string())
}

pub fn tr_scroll_status<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if let Some(rest) = raw
        .strip_prefix("Helper running · ")
        .and_then(|s| s.strip_suffix(" lines/notch · driver patched"))
    {
        return Cow::Owned(tr_fmt1(loc, "Helper running · {0} lines/notch · driver patched", rest));
    }
    tr_dyn_for(loc, raw)
}

pub fn tr_brightness_label<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if raw == "Monitor brightness not reported (DDC/CI or backlight)" {
        return Cow::Borrowed(tr_for(
            loc,
            "Monitor brightness not reported (DDC/CI or backlight)",
        ));
    }
    if let Some(id) = raw.strip_prefix("Built-in display (").and_then(|s| s.strip_suffix(')')) {
        return Cow::Owned(tr_fmt1(loc, "Built-in display ({0})", id));
    }
    if let Some(rest) = raw.strip_prefix("External monitor (") {
        let translated = rep_wrap(rest.to_string(), loc, "", "DDC/CI bus", " ");
        let inner = translated.strip_suffix(')').unwrap_or(&translated);
        return Cow::Owned(tr_fmt1(loc, "External monitor ({0})", inner));
    }
    Cow::Borrowed(raw)
}

pub fn tr_battery_rows(loc: &str, bat: &BatteryState) -> Vec<(&'static str, String)> {
    if is_en(loc) {
        return vec![
            ("Battery", bat.summary.clone()),
            ("Battery health", bat.health_text.clone()),
            ("Power draw", bat.watts_text.clone()),
        ];
    }
    let mut summary = bat.summary.clone();
    summary = rep_exact(summary, loc, "plugged in, not charging");
    summary = rep_exact(summary, loc, "fully charged");
    summary = rep_exact(summary, loc, "on battery");
    summary = rep_exact(summary, loc, "charging");
    summary = rep_wrap(summary, loc, " ", "h", " ");
    summary = rep_wrap(summary, loc, " ", "min left", "");
    summary = rep_wrap(summary, loc, " ", "min to full", "");
    let health = if bat.health_text == "Health: Unknown" {
        tr_for(loc, "Health: Unknown").to_string()
    } else if let Some(rest) = bat.health_text.strip_prefix("Health: ") {
        tr_fmt1(loc, "Health: {0}", rest)
    } else {
        bat.health_text.clone()
    };
    let watts = if bat.watts_text == "Power draw now: not reported" {
        tr_for(loc, "Power draw now: not reported").to_string()
    } else if let Some(rest) = bat.watts_text.strip_prefix("Power draw now: ") {
        let rest_w = rep_wrap(rest.to_string(), loc, " ", "W", "");
        tr_fmt1(loc, "Power draw now: {0}", &rest_w)
    } else {
        rep_wrap(bat.watts_text.clone(), loc, " ", "W", "")
    };
    vec![
        (tr_for(loc, "Battery"), summary),
        (tr_for(loc, "Battery health"), health),
        (tr_for(loc, "Power draw"), watts),
    ]
}

pub fn tr_laptop_fan_label<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, raw)
}

pub fn tr_laptop_fan_choice<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, raw)
}

pub fn tr_laptop_caps(loc: &str, caps: &str) -> String {
    if is_en(loc) {
        return caps.to_string();
    }
    let s = rep_exact(caps.to_string(), loc, "charge threshold");
    rep_exact(s, loc, "Fan profile")
}

pub fn tr_laptop_cpu_status(
    loc: &str,
    unlocked: bool,
    max: u32,
    pl1: Option<u32>,
    thermald_installed: bool,
    thermald_active: bool,
) -> String {
    let daemon = tr_for(
        loc,
        if !thermald_installed {
            "not installed"
        } else if thermald_active {
            "active"
        } else {
            "paused"
        },
    );
    if unlocked {
        tr_fmt2(loc, "Unlocked to {0} W · Thermal daemon {1}", &max.to_string(), daemon)
    } else {
        let now = pl1.map_or_else(|| tr_for(loc, "unknown").to_string(), |p| format_watts(loc, p));
        tr_fmt3(
            loc,
            "Current limit: {0} · Rated TDP: {1} W · Thermal daemon: {2}",
            &now,
            &max.to_string(),
            daemon,
        )
    }
}

pub fn format_laptop_charge_now(loc: &str, pct: Option<u32>) -> String {
    match pct {
        Some(100) => tr_for(loc, "Charges to 100% (no limit)").to_string(),
        Some(p) => tr_fmt1(loc, "Stops charging at {0}%", &p.to_string()),
        None => tr_for(loc, "Current limit: unknown").to_string(),
    }
}

pub fn tr_laptop_extra_text<'a>(loc: &str, label: &'a str, desc: &'a str) -> (&'a str, &'a str) {
    if is_en(loc) {
        return (label, desc);
    }
    let lbl = match label {
        "Fn Lock" => tr_for(loc, "Fn Lock"),
        "USB charging while off" => tr_for(loc, "USB charging while off"),
        "Hardware reader mode" => tr_for(loc, "Hardware reader mode"),
        other => other,
    };
    let dsc = match desc {
        "Use the top-row keys as F1-F12 without holding Fn." => {
            tr_for(loc, "Use the top-row keys as F1-F12 without holding Fn.")
        }
        "Keep powering the USB ports while the laptop is off or asleep." => {
            tr_for(loc, "Keep powering the USB ports while the laptop is off or asleep.")
        }
        "Lower the screen's blue light in the display hardware (eye care)." => {
            tr_for(loc, "Lower the screen's blue light in the display hardware (eye care).")
        }
        other => other,
    };
    (lbl, dsc)
}

pub fn tr_mitigation_label<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, raw)
}

pub fn format_mitigation_next(loc: &str, m: &MitigationsState) -> String {
    let base = tr_mitigation_label(loc, &m.next_label);
    if !m.pending_reboot {
        return base.into_owned();
    }
    tr_fmt1(loc, "{0} (pending reboot)", &base)
}

pub fn format_mitigation_vulns(loc: &str, m: &MitigationsState) -> String {
    tr_fmt4(
        loc,
        "{0} total · {1} mitigated · {2} vulnerable · {3} not affected",
        &m.total_vulns.to_string(),
        &m.mitigated.to_string(),
        &m.vulnerable.to_string(),
        &m.not_affected.to_string(),
    )
}

pub fn format_ram_usage(loc: &str, used: f64, total: f64, avail: f64) -> String {
    tr_fmt3(
        loc,
        "{0} GB used / {1} GB total ({2} GB available)",
        &format!("{used:.1}"),
        &format!("{total:.1}"),
        &format!("{avail:.1}"),
    )
}

pub fn format_swap_usage(loc: &str, used: f64, total: f64) -> String {
    if total <= 0.01 {
        return tr_for(loc, "No swap active").to_string();
    }
    tr_fmt2(loc, "{0} GB used / {1} GB total", &format!("{used:.2}"), &format!("{total:.1}"))
}

pub fn format_zram_devices(loc: &str, devs: &[String]) -> String {
    if devs.is_empty() {
        return tr_for(loc, "No active ZRAM swap devices").to_string();
    }
    let joined = devs.join(" | ");
    if is_en(loc) {
        return joined;
    }
    let s = rep_wrap(joined, loc, " ", "GB", " (");
    let s = rep_wrap(s, loc, " ", "MB", " → ");
    let s = rep_wrap(s, loc, " ", "MB", " (");
    rep_wrap(s, loc, " · ", "idle", "")
}

pub fn format_autologin_desc(loc: &str, on: bool, who_opt: Option<&str>, from: &str) -> String {
    let who = who_opt.unwrap_or_else(|| tr_for(loc, "current user"));
    if on {
        let src = tr_account_source(loc, from);
        tr_fmt2(loc, "Enabled for {0} ({1}). Takes effect on next startup.", who, &src)
    } else {
        tr_fmt1(loc, "Off — LightDM asks for {0}'s password at startup.", who)
    }
}

pub fn format_autologin_blockers(loc: &str, blockers: &[String]) -> String {
    let list = blockers.join(", ");
    tr_fmt1(loc, "Blocker in lightdm.conf.d: {0}", &list)
}

fn tr_account_source<'a>(loc: &str, from: &'a str) -> Cow<'a, str> {
    match from {
        "AccountsService" => Cow::Borrowed("AccountsService"),
        "off" => Cow::Borrowed(tr_for(loc, "off")),
        other => Cow::Borrowed(other),
    }
}

pub fn tr_account_role(loc: &str, role: &str) -> &'static str {
    if role == "Administrator" {
        tr_for(loc, "Administrator")
    } else if is_en(loc) {
        "Standard"
    } else {
        tr_for(loc, "Standard user")
    }
}

pub fn format_local_account_type(loc: &str, role: &str) -> String {
    let r = tr_account_role(loc, role);
    tr_fmt1(loc, "Local Account · {0}", r)
}

pub fn format_follow_system_lang(loc: &str, sys_lang: &str) -> String {
    tr_fmt1(loc, "Follow system ({0})", sys_lang)
}

pub fn tr_week_preview(loc: &str, preview_date: &str, preview_wk: &str) -> String {
    let wk = tr_dyn_for(loc, preview_wk);
    tr_fmt2(loc, "{0}   (week starts {1})", preview_date, &wk)
}

pub fn tr_preview_units(loc: &str, imperial: bool) -> &'static str {
    tr_for(loc, if imperial { "68 °F · 10.0 mi" } else { "20 °C · 16.1 km" })
}

pub fn format_region_time_now(loc: &str, time_s: &str) -> String {
    if is_en(loc) {
        return time_s.to_string();
    }
    let s = rep_wrap(time_s.to_string(), loc, " ", "AM", "");
    rep_wrap(s, loc, " ", "PM", "")
}

pub fn tr_date_pattern(loc: &str, pattern: &str) -> String {
    if is_en(loc) {
        return pattern.to_string();
    }
    match pattern {
        "DD.MM.YYYY" | "YYYY-MM-DD" | "MM/DD/YYYY" | "DD/MM/YYYY" => {
            tr_dyn_for(loc, pattern).into_owned()
        }
        other => {
            let s = rep_exact(other.to_string(), loc, "YYYY");
            let s = rep_exact(s, loc, "MM");
            rep_exact(s, loc, "DD")
        }
    }
}

pub fn tr_region_date_option(loc: &str, k: &str, en_lbl: &'static str) -> &'static str {
    let canonical = match k {
        "DD.MM.YYYY" => "DD.MM.YYYY (02.12.2026)",
        "YYYY-MM-DD" => "YYYY-MM-DD (2026-12-02)",
        "MM/DD/YYYY" => "MM/DD/YYYY (12/02/2026)",
        "DD/MM/YYYY" => "DD/MM/YYYY (02/12/2026)",
        _ => en_lbl,
    };
    tr_for(loc, canonical)
}

pub fn tr_lang_preview_header(loc: &str, native: &str, english: &str) -> String {
    let prefix = tr_for(loc, "Live shell preview:");
    if native == english {
        format!("{prefix} {native}")
    } else {
        format!("{prefix} {native} ({english})")
    }
}

pub fn tr_lang_apply_note(
    loc: &str,
    pending: bool,
    code: &str,
    posix: &str,
    font_hint: &str,
) -> String {
    if pending {
        tr_fmt1(loc, "Selected [{0}] · click Apply to save", code)
    } else {
        tr_fmt3(loc, "Active [{0}] · {1} · {2}", code, posix, font_hint)
    }
}

pub fn tr_lang_extra_pack(loc: &str, pack: &LanguageExtraPack) -> (&'static str, &'static str) {
    (tr_for(loc, pack.title), tr_for(loc, pack.description))
}

pub fn format_lang_apt_pkgs(loc: &str, pkgs: &[&str]) -> String {
    let joined = pkgs.join(" · ");
    tr_fmt1(loc, "APT packages: {0}", &joined)
}

pub fn format_lang_ime_env(loc: &str, filename: &str) -> String {
    tr_fmt1(loc, "IME environment: ~/.config/environment.d/{0} (fcitx)", filename)
}

pub fn format_lang_clock_row(loc: &str, mode_lbl: &str, ex24: &str, ex12: &str) -> String {
    let m = tr_dyn_for(loc, mode_lbl);
    let e12 = format_region_time_now(loc, ex12);
    tr_fmt3(loc, "{0} · 24h: {1} · 12h: {2}", &m, ex24, &e12)
}

pub fn format_lang_date_row(loc: &str, fmt_lbl: &str, example: &str) -> String {
    let translated = tr_date_pattern(loc, fmt_lbl);
    format!("{translated} ({example})")
}

pub fn tr_xkb_layouts_desc(loc: &str, layout: &str, variant: &str) -> String {
    let s = describe_xkb_layouts(layout, variant);
    tr_xkb_name(loc, &s)
}

pub fn tr_xkb_layout_row(pos: usize, pair: &crate::sys_backends::LayoutPair, loc: &str) -> String {
    let raw = crate::sys_backends::layout_row_label(pos, pair);
    tr_xkb_name(loc, &raw)
}

pub fn tr_xkb_layouts_preset_label(loc: &str, layouts: &str) -> String {
    let raw = crate::sys_backends::layouts_label(layouts);
    tr_xkb_name(loc, &raw)
}

fn tr_xkb_name(loc: &str, s: &str) -> String {
    if is_en(loc) {
        return s.to_string();
    }
    if s == "Not reported by the X server" {
        return tr_for(loc, "Not reported by the X server").to_string();
    }
    let mut out = s.to_string();
    for lang in [
        "Ukrainian",
        "English (US)",
        "English (UK)",
        "German",
        "Polish",
        "French",
        "Spanish (Latin America)",
        "Spanish",
        "Czech",
        "Slovak",
        "Italian",
        "Portuguese (Brazil)",
        "Portuguese",
        "Dutch",
        "Belgian",
        "Swiss",
        "Swedish",
        "Norwegian",
        "Danish",
        "Finnish",
        "Estonian",
        "Latvian",
        "Lithuanian",
        "Hungarian",
        "Romanian",
        "Bulgarian",
        "Croatian",
        "Slovenian",
        "Serbian",
        "Greek",
        "Turkish",
        "Georgian",
        "Armenian",
        "Hebrew",
        "Arabic",
        "Japanese",
        "Korean",
        "Chinese",
        "Thai",
        "Vietnamese",
        "Indian",
        "Urdu",
        "Persian",
        "Azerbaijani",
        "Kazakh",
        "Uzbek",
        "Canadian",
        "Belarusian",
    ] {
        out = rep_exact(out, loc, lang);
    }
    rep_wrap(out, loc, " ", "only", "")
}

pub fn tr_xkb_switch_desc(loc: &str, layout: &str, switch: &str) -> String {
    let s = describe_layout_switch(layout, switch);
    if is_en(loc) {
        return s;
    }
    tr_xkb_switch_label(loc, &s).into_owned()
}

pub fn tr_xkb_switch_label<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if raw == "None (taskbar only)" {
        return Cow::Borrowed(tr_for(loc, "None (taskbar only)"));
    }
    if raw == "None (one layout)" {
        return Cow::Borrowed(tr_for(loc, "None (one layout)"));
    }
    if let Some(rest) = raw.strip_prefix("Unknown (") {
        let inner = rest.strip_suffix(')').unwrap_or(rest);
        return Cow::Owned(tr_fmt1(loc, "Unknown ({0})", inner));
    }
    let mut s = raw.to_string();
    s = rep_exact(s, loc, "(on release)");
    s = rep_exact(s, loc, "(taskbar only)");
    s = rep_exact(s, loc, "Left Alt + Left Shift");
    s = rep_exact(s, loc, "Left Ctrl + Left Shift");
    s = rep_exact(s, loc, "Right Win");
    s = rep_exact(s, loc, "Right Alt");
    Cow::Owned(s)
}

pub fn tr_xkb_caps_desc(loc: &str, options: &str) -> String {
    let s = describe_caps_lock(options);
    if is_en(loc) {
        return s;
    }
    match s.as_str() {
        "Menu" => tr_for(loc, "Menu (Caps Lock)").to_string(),
        "Standard (Caps Lock)"
        | "Disabled"
        | "Escape"
        | "Escape (swapped with Esc)"
        | "Ctrl"
        | "Ctrl (swapped with Left Ctrl)"
        | "Hyper" => tr_dyn_for(loc, &s).into_owned(),
        _ => s,
    }
}

pub fn tr_numlock_source(loc: &str, src: NumlockSource) -> String {
    tr_fmt1(loc, "Read from: {0}", tr_for(loc, src.label()))
}

pub fn format_default_app_mimes(loc: &str, mimes: &[&str]) -> String {
    let list = mimes.join(", ");
    tr_fmt1(loc, "Types: {0}", &list)
}

pub fn tr_default_app_label<'a>(loc: &str, en_lbl: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, en_lbl)
}

pub fn tr_net_summary<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, raw)
}

pub fn tr_net_adapter_state<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, raw)
}

pub fn tr_net_speed(loc: &str, speed: &str) -> String {
    if is_en(loc) {
        return speed.to_string();
    }
    let s = rep_exact(speed.to_string(), loc, "Gbps");
    rep_exact(s, loc, "Mbps")
}

pub fn tr_gamemode_summary(loc: &str, raw: &str) -> String {
    if is_en(loc) {
        return raw.to_string();
    }
    if raw == "nfua-gamemode status unavailable" {
        return tr_for(loc, "nfua-gamemode status unavailable").to_string();
    }
    let mut s = raw.to_string();
    s = rep_wrap(s, loc, "", "State", ": ");
    s = rep_wrap(s, loc, " · ", "Game detected", ": ");
    s = rep_wrap(s, loc, " · ", "Frozen apps", ": ");
    s = rep_wrap(s, loc, " · ", "CPU split", ": ");
    s = rep_wrap(s, loc, ": ", "On", " ");
    s = rep_wrap(s, loc, ": ", "Off", " ");
    s = rep_wrap(s, loc, ": ", "Yes", " ");
    s = rep_wrap(s, loc, ": ", "No", " ");
    s = rep_exact(s, loc, "Active");
    rep_exact(s, loc, "Idle")
}

pub fn tr_presets_summary(loc: &str, raw: &str) -> String {
    if is_en(loc) {
        return raw.to_string();
    }
    if raw == "nfua-presets status unavailable" {
        return tr_for(loc, "nfua-presets status unavailable").to_string();
    }
    let mut s = raw.to_string();
    s = rep_wrap(s, loc, "", "Active preset", ": ");
    s = rep_wrap(s, loc, " · ", "Service: Running", "");
    rep_wrap(s, loc, " · ", "Service: Not running", "")
}

pub fn tr_framepace_status(loc: &str, fp: &crate::framepace::State) -> String {
    if is_en(loc) {
        return fp.status_line();
    }
    let limit = fp.config.fps_limit;
    match (fp.hz, fp.cap()) {
        (None, _) if limit <= 0.0 => {
            "Недоступно — не визначено частоту оновлення монітора (потрібна для ліміту Гц − 3 FPS)".to_string()
        }
        (None, _) => format!(
            "Недоступно — не визначено частоту оновлення монітора (у конфігу власний ліміт {limit} FPS)"
        ),
        (Some(hz), Some(cap)) if fp.on() => tr_fmt2(
            loc,
            "Active: {0} Hz display → {1} FPS cap + Smooth VSync (hot reload)",
            &hz.to_string(),
            &cap.to_string(),
        ),
        _ if limit <= 0.0 => tr_for(loc, "Off — no FPS cap (fps_limit=0)").to_string(),
        (_, Some(cap)) => tr_fmt2(
            loc,
            "Off — custom cap {0} FPS set; toggle on for {1} FPS",
            &limit.to_string(),
            &cap.to_string(),
        ),
        _ => tr_fmt1(loc, "Off — custom cap {0} FPS set", &limit.to_string()),
    }
}

pub fn tr_mixed_hz_badge(loc: &str, rates_summary: &str, fast_name: &str, fast_hz: &str) -> String {
    tr_fmt3(
        loc,
        "Mixed refresh rates detected: {0} — Sync pinned to {1} ({2})",
        rates_summary,
        fast_name,
        fast_hz,
    )
}

pub fn tr_mixed_hz_disabled_badge(loc: &str, rates_summary: &str, fast_desc: &str) -> String {
    tr_fmt2(
        loc,
        "Mixed refresh rates detected: {0} — Sync pinning disabled (fastest: {1})",
        rates_summary,
        fast_desc,
    )
}

pub fn tr_mixed_hz_synced_badge(loc: &str, rates_summary: &str) -> String {
    tr_fmt1(
        loc,
        "Synchronized refresh rates ({0}) — no mixed-Hz lock.",
        rates_summary,
    )
}

pub fn tr_mixed_hz_single_summary<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if let Some(inner) = raw
        .strip_prefix("Single active display (")
        .and_then(|s| s.strip_suffix(") — no mixed-Hz lock."))
    {
        return Cow::Owned(tr_fmt1(loc, "Single active display ({0}) — no mixed-Hz lock.", inner));
    }
    Cow::Borrowed(raw)
}

pub fn tr_mixed_hz_sync_target<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if let Some(target) = raw.strip_suffix(" via active __GL_SYNC_DISPLAY_DEVICE") {
        return Cow::Owned(tr_fmt1(loc, "{0} via active __GL_SYNC_DISPLAY_DEVICE", target));
    }
    if raw.contains("applies on launch / next login") {
        let s = rep_wrap(raw.to_string(), loc, " ", "via", " ");
        let s = rep_exact(s, loc, "(applies on launch / next login)");
        return Cow::Owned(s);
    }
    if let Some(rest) = raw.strip_prefix("Unpinned (driver default; recommend ") {
        let rec = rest.strip_suffix(')').unwrap_or(rest);
        return Cow::Owned(tr_fmt1(loc, "Unpinned (driver default; recommend {0})", rec));
    }
    if raw.ends_with(", driver default)") {
        return Cow::Owned(rep_wrap(raw.to_string(), loc, ", ", "driver default", ")"));
    }
    Cow::Borrowed(raw)
}

pub fn tr_mixed_dpi_summary<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if let Some(rest) = raw.strip_prefix("Displays match cleanly (scale ") {
        let inner = rest.strip_suffix(").").or_else(|| rest.strip_suffix(')')).unwrap_or(rest);
        let tail = if rest.ends_with(").") { "." } else { "" };
        return Cow::Owned(format!(
            "{}{tail}",
            tr_fmt1(loc, "Displays match cleanly (scale {0})", inner)
        ));
    }
    let mut s = raw.to_string();
    s = rep_wrap(s, loc, "", "Mixed resolutions", " (");
    s = rep_wrap(s, loc, " ", "on primary vs", " ");
    s = rep_wrap(s, loc, "", "Secondary", " ");
    s = rep_wrap(s, loc, " ", "sits at", " ");
    s = rep_wrap(s, loc, " ", "with native 1×1 scale.", "");
    s = rep_wrap(s, loc, " ", "can be scaled", " ");
    s = rep_wrap(
        s,
        loc,
        " ",
        "so windows keep uniform size across monitors.",
        "",
    );
    Cow::Owned(s)
}

// ---------------------------------------------------------------------------
// a11y_page Helpers
// ---------------------------------------------------------------------------

pub fn tr_a11y_mode_pill(loc: &str, mode: nfua_common_rs::a11y::ColorVisionMode) -> &'static str {
    tr_for(loc, a11y_page::mode_pill_label(mode))
}

pub fn tr_a11y_mode_short(loc: &str, mode: nfua_common_rs::a11y::ColorVisionMode) -> &'static str {
    tr_for(loc, a11y_page::mode_short_label(mode))
}

pub fn tr_a11y_strength_preset(
    loc: &str,
    preset: nfua_common_rs::a11y::ColorVisionStrengthPreset,
    en_lbl: &'static str,
) -> &'static str {
    use nfua_common_rs::a11y::ColorVisionStrengthPreset;
    let canonical = match preset {
        ColorVisionStrengthPreset::Mild => "Mild 35%",
        ColorVisionStrengthPreset::Moderate => "Moderate 65%",
        ColorVisionStrengthPreset::Strong => "Strong 100%",
    };
    let res = tr_for(loc, canonical);
    if res == canonical && en_lbl != canonical {
        tr_for(loc, en_lbl)
    } else {
        res
    }
}

pub fn tr_a11y_swatch<'a>(loc: &str, name: &'a str) -> &'a str {
    if is_en(loc) {
        return name;
    }
    match name {
        "Red" => tr_for(loc, "Red"),
        "Orange" => tr_for(loc, "Orange"),
        "Yellow" => tr_for(loc, "Yellow"),
        "Green" => tr_for(loc, "Green"),
        "Cyan" => tr_for(loc, "Cyan"),
        "Blue" => tr_for(loc, "Blue"),
        other => other,
    }
}

pub fn tr_a11y_speech_rate(loc: &str, rate: i32) -> String {
    let clamped = rate.clamp(-100, 100);
    if clamped == 0 {
        tr_for(loc, "0 (Normal)").to_string()
    } else if clamped > 0 {
        format!("+{clamped}")
    } else {
        format!("{clamped}")
    }
}

pub fn format_a11y_active_aids(loc: &str, active: usize) -> String {
    tr_fmt1(loc, "{0} active", &active.to_string())
}

// ---------------------------------------------------------------------------
// USB Topology Helpers
// ---------------------------------------------------------------------------

pub fn tr_usb_verdict(loc: &str, v: Verdict) -> &'static str {
    tr_for(loc, v.label())
}

pub fn tr_usb_score(loc: &str, score: u32) -> String {
    tr_fmt1(loc, "Score {0}", &score.to_string())
}

pub fn tr_usb_controller(loc: &str, c: ControllerClass) -> &'static str {
    tr_for(loc, c.label())
}

pub fn tr_usb_bus_header(loc: &str, bus: &UsbBus) -> String {
    if is_en(loc) {
        return bus.header();
    }
    let place = match bus.class {
        ControllerClass::PcieXhci => "PCIe",
        c => tr_usb_controller(loc, c),
    };
    let spd = tr_usb_speed_label(loc, bus.speed_mbps);
    tr_fmt4(
        loc,
        "Bus {0} · {1} {2} · {3}",
        &format!("{:03}", bus.bus),
        place,
        bus.kind(),
        &spd,
    )
}

pub fn tr_usb_speed_label(loc: &str, mbps: f64) -> String {
    let raw = usb_topology::speed_label(mbps);
    if is_en(loc) {
        return raw;
    }
    if raw == "Unknown speed" {
        return tr_for(loc, "Unknown speed").to_string();
    }
    let s = rep_exact(raw, loc, "Gbps");
    rep_exact(s, loc, "Mbps")
}

pub fn tr_usb_irq_label(_loc: &str, bus: &UsbBus) -> String {
    bus.irq_label()
}

pub fn tr_usb_sibling_bus(loc: &str, buses: &[u32]) -> String {
    let list: Vec<String> = buses.iter().map(|b| format!("{b:03}")).collect();
    let joined = list.join(", ");
    tr_fmt1(loc, "same controller as Bus {0}", &joined)
}

pub fn tr_usb_dev_class(loc: &str, cls: DevClass) -> &'static str {
    tr_for(loc, cls.label())
}

pub fn tr_usb_port_place(loc: &str, d: &UsbDevice) -> String {
    if is_en(loc) {
        return format!("Port {} · {}", d.sysname, d.port_label());
    }
    let place = match d.depth {
        0 => tr_for(loc, "Direct").to_string(),
        1 => tr_for(loc, "Via Hub").to_string(),
        n => tr_fmt1(loc, "Via Hub ×{0}", &n.to_string()),
    };
    tr_fmt2(loc, "Port {0} · {1}", &d.sysname, &place)
}

pub fn tr_usb_poll_cap(loc: &str, hz: u32) -> String {
    if hz >= 8000 {
        tr_fmt1(loc, "{0} Hz capable", &hz.to_string())
    } else {
        tr_fmt1(loc, "{0} Hz", &hz.to_string())
    }
}

pub fn tr_usb_no_devices(loc: &str, advice: &str) -> String {
    let adv = tr_usb_bus_advice(loc, advice);
    tr_fmt1(loc, "No devices. {0}", &adv)
}

pub fn tr_usb_bus_advice<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, raw)
}

pub fn tr_usb_bus_reason<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if let Some(rest) = raw
        .strip_prefix("Root bus is only ")
        .and_then(|s| s.strip_suffix(" (no High-Speed)"))
    {
        let spd = rep_exact(rep_exact(rest.to_string(), loc, "Gbps"), loc, "Mbps");
        return Cow::Owned(tr_fmt1(loc, "Root bus is only {0} (no High-Speed)", &spd));
    }
    if let Some(name) = raw.strip_suffix(" is behind an external hub") {
        return Cow::Owned(tr_fmt1(loc, "{0} is behind an external hub", name));
    }
    if let Some(before_cap) = raw.strip_suffix(" (caps polling at 1000 Hz)") {
        if let Some((name, spd)) = before_cap.split_once(" runs at ") {
            let spd_tr = rep_exact(spd.to_string(), loc, "Mbps");
            return Cow::Owned(tr_fmt2(
                loc,
                "{0} runs at {1} (caps polling at 1000 Hz)",
                name,
                &spd_tr,
            ));
        }
    }
    if let Some(name) = raw.strip_suffix(" has USB autosuspend on (power/control = auto)") {
        return Cow::Owned(tr_fmt1(
            loc,
            "{0} has USB autosuspend on (power/control = auto)",
            name,
        ));
    }
    if let Some(rest) = raw.strip_prefix("Shares the controller with ") {
        let mut tr = rest.to_string();
        tr = rep_wrap(tr, loc, "(", "USB Audio", ")");
        tr = rep_wrap(tr, loc, "(", "Webcam/Video", ")");
        tr = rep_wrap(tr, loc, "(", "Storage", ")");
        tr = rep_wrap(tr, loc, "(", "Hub", ")");
        return Cow::Owned(tr_fmt1(loc, "Shares the controller with {0}", &tr));
    }
    Cow::Borrowed(raw)
}

pub fn tr_usb_tip(loc: &str, topo: &UsbTopology) -> Option<String> {
    let raw = topo.tip.as_deref()?;
    if is_en(loc) {
        return Some(raw.to_string());
    }
    // Format from usb_topology.rs:
    // "Esport tip: {name}{rate} sits on Bus {bus} ({spd}). Move it to a port on Bus {to_bus} ({ctrl} {gen}, {to_spd}) for the lowest jitter."
    if let Some(rest) = raw.strip_prefix("Esport tip: ") {
        let mut s = rest.to_string();
        s = rep_wrap(s, loc, " ", "sits on Bus", " ");
        s = rep_wrap(s, loc, "", "Move it to a port on Bus", " ");
        s = rep_wrap(s, loc, " ", "for the lowest jitter.", "");
        s = rep_exact(s, loc, "CPU-Direct");
        s = rep_exact(s, loc, "Chipset");
        s = rep_exact(s, loc, "Integrated");
        s = rep_wrap(s, loc, ", ", "empty", ")");
        s = rep_wrap(s, loc, ", ", "clean", ")");
        s = rep_exact(s, loc, "SHARED BUS");
        s = rep_exact(s, loc, "BOTTLENECK");
        s = rep_exact(s, loc, "CLEAN DIRECT");
        s = rep_exact(s, loc, "Gbps");
        s = rep_exact(s, loc, "Mbps");
        s = rep_wrap(s, loc, " ", "Hz", "");
        return Some(tr_fmt1(loc, "Esport tip: {0}", &s));
    }
    Some(raw.to_string())
}

// ---------------------------------------------------------------------------
// Mouse Properties & Esports Pro Helpers
// ---------------------------------------------------------------------------

pub fn format_dclick_status(loc: &str, ms: i64, open: bool) -> String {
    let state = tr_for(loc, if open { "open" } else { "closed" });
    tr_fmt2(loc, "{0} ms  (folder: {1})", &ms.to_string(), state)
}

pub fn tr_cursor_size_label(loc: &str, size: u32) -> String {
    match size {
        24 => tr_for(loc, "24 px (small)").to_string(),
        32 => tr_for(loc, "32 px (standard)").to_string(),
        48 => tr_for(loc, "48 px (large)").to_string(),
        64 => tr_for(loc, "64 px (extra large)").to_string(),
        96 => tr_for(loc, "96 px (huge)").to_string(),
        n => tr_px(loc, n),
    }
}

pub fn tr_px(loc: &str, px: u32) -> String {
    tr_fmt1(loc, "{0} px", &px.to_string())
}

pub fn tr_mp_theme_not_installed(loc: &str, theme: &str) -> String {
    tr_fmt1(loc, "{0} (not installed)", theme)
}

pub fn tr_mp_role_label(loc: &str, role: &'static str, has_img: bool) -> String {
    let r = tr_for(loc, role);
    if has_img {
        r.to_string()
    } else {
        tr_fmt1(loc, "{0}  (not in scheme)", r)
    }
}

pub fn format_mp_speed_desc(loc: &str, spd: f64, notch: i64, adaptive: bool) -> String {
    let desc = tr_for(
        loc,
        if adaptive {
            "Adaptive acceleration (libinput)"
        } else {
            "Flat profile (no pointer acceleration)"
        },
    );
    tr_fmt3(
        loc,
        "Speed {0} ({1}/11), {2}",
        &format!("{spd:+.1}"),
        &notch.to_string(),
        desc,
    )
}

pub fn tr_accel_profile_label(loc: &str, adaptive: bool) -> &'static str {
    tr_for(loc, accel_profile_label(adaptive))
}

pub fn tr_esports_profile_rows(
    loc: &str,
    v: &MousePropsValues,
    caps: &MousePropsCapabilities,
) -> [(&'static str, String); 3] {
    if is_en(loc) {
        return crate::mouseprops::esports_profile_rows(v, caps);
    }
    let notch = v.speed_notch.clamp(1, crate::sys_backends::MOUSE_NOTCHES);
    let speed = crate::sys_backends::notch_to_speed(notch);
    let wheel_lbl = if caps.scroll_ok && v.scroll_enabled {
        let n = v.scroll_lines.clamp(WHEEL_MIN, WHEEL_MAX);
        tr_fmt1(loc, "{0} lines / notch", &n.to_string())
    } else {
        tr_for(loc, "Application default (wheel scaling off)").to_string()
    };
    [
        (
            tr_for(loc, "Acceleration profile:"),
            tr_accel_profile_label(loc, v.adaptive_profile).to_string(),
        ),
        (
            tr_for(loc, "Raw libinput speed:"),
            tr_fmt3(
                loc,
                "{0} (notch {1}/{2})",
                &format!("{speed:+.2}"),
                &notch.to_string(),
                &crate::sys_backends::MOUSE_NOTCHES.to_string(),
            ),
        ),
        (tr_for(loc, "Wheel rate:"), wheel_lbl),
    ]
}

pub fn tr_mp_wheel_summary(
    loc: &str,
    v: &MousePropsValues,
    caps: &MousePropsCapabilities,
) -> String {
    let rate = if caps.scroll_ok && v.scroll_enabled {
        let n = v.scroll_lines.clamp(WHEEL_MIN, WHEEL_MAX);
        let tpl = if n == 1 { "{0} line / notch" } else { "{0} lines / notch" };
        tr_fmt1(loc, tpl, &n.to_string())
    } else {
        tr_for(loc, "Application default (wheel scaling off)").to_string()
    };
    tr_fmt1(loc, "Scrolling: {0}", &rate)
}

pub fn tr_mp_pointer_scheme_summary(loc: &str, v: &MousePropsValues) -> String {
    let theme = if v.cursor_theme.is_empty() {
        tr_for(loc, "Default")
    } else {
        v.cursor_theme.as_str()
    };
    let size_s = tr_px(loc, v.cursor_size);
    tr_fmt2(loc, "Pointer scheme: {0} · {1}", theme, &size_s)
}

pub fn tr_mp_latency_note(loc: &str) -> &'static str {
    tr_for(loc, CURSOR_LATENCY_NOTE)
}

pub fn format_mp_wheel_range(loc: &str) -> String {
    tr_fmt2(
        loc,
        "({0}..{1} lines per notch)",
        &WHEEL_MIN.to_string(),
        &WHEEL_MAX.to_string(),
    )
}

pub fn format_mp_wheel_helper_note(loc: &str, scroll_status: &str) -> String {
    if scroll_status.is_empty() {
        tr_for(
            loc,
            "Configured via nfua-scroll (per-application rules remain unchanged).",
        )
        .to_string()
    } else {
        let st = tr_scroll_status(loc, scroll_status);
        tr_fmt1(loc, "Wheel helper: {0}.", &st)
    }
}

pub fn tr_mp_dev_location(loc: &str, node: &str, id: &str) -> String {
    let n = if node == "unknown" { tr_for(loc, "unknown") } else { node };
    format!("{n} (ID {id})")
}

pub fn tr_mp_dev_props<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    if is_en(loc) {
        return Cow::Borrowed(raw);
    }
    if raw == "Kernel input device (/sys/class/input)" {
        return Cow::Borrowed(tr_for(loc, "Kernel input device (/sys/class/input)"));
    }
    let mut s = raw.to_string();
    s = rep_wrap(s, loc, "", "Speed", ": ");
    s = rep_exact(s, loc, "Profile: Adaptive");
    s = rep_exact(s, loc, "Profile: Flat");
    s = rep_exact(s, loc, "Left-handed: Yes");
    s = rep_exact(s, loc, "Left-handed: No");
    s = rep_exact(s, loc, "Standard pointer");
    Cow::Owned(s)
}

pub fn tr_esports_hz(loc: &str, hz: f64) -> String {
    let num = if hz <= 0.0 {
        "0".to_string()
    } else if hz >= 995.0 {
        format!("{}", hz.round() as i64)
    } else {
        format!("{hz:.0}")
    };
    tr_fmt1(loc, "{0} Hz", &num)
}

pub fn tr_esports_hz_u32(loc: &str, hz: u32) -> String {
    tr_fmt1(loc, "{0} Hz", &hz.to_string())
}

/// Milliseconds with three decimals below 1 ms (8000 Hz polls every 0.125 ms), two above.
fn esports_ms_text(ms: f64) -> String {
    if ms < 1.0 {
        format!("{ms:.3}")
    } else {
        format!("{ms:.2}")
    }
}

pub fn tr_esports_ms(loc: &str, ms: f64) -> String {
    tr_fmt1(loc, "{0} ms", &esports_ms_text(ms))
}

pub fn tr_esports_target_ms(loc: &str, tier_hz: u32) -> String {
    let ms = 1000.0 / f64::from(tier_hz);
    tr_fmt2(loc, "target {0} ms ({1} Hz)", &esports_ms_text(ms), &tier_hz.to_string())
}

pub fn tr_esports_verdict(loc: &str, v: &FlatVerdict) -> String {
    if is_en(loc) {
        return v.label();
    }
    match *v {
        FlatVerdict::Collecting { slow, fast } => {
            let need = crate::mouseprops::mouse_esports::FLAT_MIN_SAMPLES.to_string();
            tr_fmt3(
                loc,
                "COLLECTING: slow {0}/{2} · fast {1}/{2} (smooth & flick moves)",
                &slow.to_string(),
                &fast.to_string(),
                &need,
            )
        }
        FlatVerdict::Verified { .. } => {
            tr_for(loc, "VERIFIED 1:1 FLAT — ZERO ACCEL").to_string()
        }
        FlatVerdict::Accel { ratio } => {
            tr_fmt1(loc, "ACCELERATION DETECTED (Fast/Slow = {0}x)", &format!("{ratio:.2}"))
        }
        FlatVerdict::Scaled { gain } => {
            tr_fmt1(loc, "SPEED SCALED (Gain = {0}x)", &format!("{gain:.2}"))
        }
    }
}

pub fn format_esports_probe_error(loc: &str, err: &str) -> String {
    tr_fmt1(loc, "Live test unavailable: {0}", err)
}

pub fn tr_esports_bus_label(loc: &str, raw: &str) -> String {
    if is_en(loc) {
        return raw.to_string();
    }
    let mut s = raw.to_string();
    s = rep_exact(s, loc, "Unknown bus speed");
    s = rep_exact(s, loc, "Mbps");
    s = rep_exact(s, loc, "capped at 1000 Hz");
    s = rep_exact(s, loc, "capped at 125 Hz");
    rep_exact(s, loc, "Unknown speed")
}

pub fn format_esports_device(loc: &str, name: &str, vid_pid: &str, extra: usize) -> String {
    let more = if extra > 0 {
        format!("  ({})", tr_fmt1(loc, "+{0} more", &extra.to_string()))
    } else {
        String::new()
    };
    format!("{name} · {vid_pid}{more}")
}

pub fn format_esports_accel_scaled(loc: &str, flat: usize, devs: usize, speed: f64) -> String {
    tr_fmt3(
        loc,
        "Adaptive / Scaled ({0}/{1} flat, speed {2})",
        &flat.to_string(),
        &devs.to_string(),
        &format!("{speed:.2}"),
    )
}

pub fn format_esports_autosuspend(loc: &str, other: &str) -> String {
    tr_fmt1(
        loc,
        "Autosuspend ({0} — may micro-stutter wireless receivers)",
        other,
    )
}

pub fn format_esports_hidraw(loc: &str, h: HidrawAccess) -> &'static str {
    match h {
        HidrawAccess::Ready => tr_for(loc, "WebHID / Wine Ready (hidraw read/write)"),
        HidrawAccess::Partial { .. } => tr_for(loc, "Partial hidraw"),
        HidrawAccess::Denied => tr_for(loc, "No hidraw uaccess (configurators cannot connect)"),
        HidrawAccess::NoNodes => tr_for(loc, "No hidraw node for this device"),
    }
}

pub fn format_esports_hidraw_string(loc: &str, h: HidrawAccess) -> String {
    match h {
        HidrawAccess::Partial { ok, total } => {
            tr_fmt2(loc, "Partial hidraw access ({0}/{1})", &ok.to_string(), &total.to_string())
        }
        other => format_esports_hidraw(loc, other).to_string(),
    }
}

pub fn tr_pointer_note<'a>(loc: &str, raw: &'a str) -> Cow<'a, str> {
    tr_dyn_for(loc, raw)
}

// ---------------------------------------------------------------------------
// Backend Status / Result Message Translation (preserves backend tests!)
// ---------------------------------------------------------------------------

/// Return `true` if a status banner/message represents an error or failure in any supported locale.
pub fn status_is_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    let cur = i18n::current_locale();
    let tr_err_prefix = |en: &'static str| {
        let t = tr_for(cur, en).to_lowercase();
        !t.is_empty() && m.starts_with(&t)
    };
    m.starts_with("failed")
        || m.starts_with("could not")
        || m.starts_with("cannot")
        || m.starts_with("unknown")
        || m.starts_with("не вдалося")
        || m.starts_with("невідом")
        || m.starts_with("помилка")
        || tr_err_prefix("Could not")
        || tr_err_prefix("Not everything applied:")
        || tr_err_prefix("Error")
        || m.contains("error")
        || m.contains("refused")
        || m.contains("failed")
        || m.contains("could not")
        || m.contains("couldn't")
        || m.contains("not saved")
        || m.contains("не збережено")
        || m.contains("не знайдено")
        || m.contains("не є ")
        || m.contains("недійс")
        || m.contains("заборонено")
        || m.contains("відхил")
        || m.contains("unavailable")
        || m.contains("not a valid")
        || m.contains("invalid")
        || m.contains("not installed")
        || m.contains("не встановлен")
        || m.contains("denied")
        || m.contains("not permitted")
        || m.contains("unsupported")
        || m.contains("не підтримує")
        || m.contains("не застосов")
}

/// A "Use HDR" capability line (`MON: Supported (HDR10 / PQ · 427 nits)`) in `loc`.
pub fn tr_hdr_capability(loc: &str, line: &str) -> String {
    let mut s = line.to_string();
    for en in [
        "No display information (EDID) found",
        "Not supported by this display",
        "no HDR10 for games",
        "HLG only",
        "Supported",
        "nits",
        "10-bit",
        "12-bit",
    ] {
        s = rep_exact(s, loc, en);
    }
    s
}

/// "The package manager stopped with exit code N." inside `s`, with the code kept.
fn tr_exit_code(s: String, loc: &str) -> String {
    const HEAD: &str = "The package manager stopped with exit code ";
    let Some(at) = s.find(HEAD) else { return s };
    let tail = &s[at + HEAD.len()..];
    let digits = tail.bytes().take_while(|b| b.is_ascii_digit() || *b == b'-').count();
    if digits == 0 || !tail[digits..].starts_with('.') {
        return s;
    }
    let line = tr_fmt1(loc, "The package manager stopped with exit code {0}.", &tail[..digits]);
    format!("{}{line}{}", &s[..at], &tail[digits + 1..])
}

/// A RandR summary line from the display card (`DP-0: Connected`, `DP-0: 1920x1080 @ 144 Hz`) in `loc`.
pub fn tr_randr_line(loc: &str, line: &str) -> String {
    if let Some(name) = line.strip_suffix(": Connected") {
        return format!("{name}: {}", tr_for(loc, "Connected"));
    }
    if let Some(head) = line.strip_suffix(" Hz") {
        return format!("{head} {}", tr_for(loc, "Hz"));
    }
    tr_dyn_for(loc, line).into_owned()
}

/// Translate runtime status/toast/error messages returned by backend helpers into `loc`.
pub fn translate_backend_message<'a>(loc: &str, msg: &'a str) -> Cow<'a, str> {
    if is_en(loc) || msg.is_empty() {
        return Cow::Borrowed(msg);
    }
    let exact = tr_dyn_for(loc, msg);
    if matches!(exact, Cow::Owned(_)) || !std::ptr::eq(exact.as_ref().as_ptr(), msg.as_ptr()) {
        return exact;
    }

    // Dynamic message templates
    if msg.starts_with("Dry-run:") || msg.starts_with("Dry run:") {
        let mut s = msg.to_string();
        s = rep_exact(s, loc, "Dry-run:");
        s = rep_exact(s, loc, "Dry run:");
        s = rep_wrap(s, loc, "", "would save active language", " ");
        s = rep_wrap(s, loc, "", "would ask the package helper to install", " ");
        s = rep_wrap(s, loc, "", "would write", " ");
        s = rep_wrap(s, loc, "", "would open", " ");
        s = rep_wrap(s, loc, "", "would run", " ");
        s = rep_wrap(s, loc, "", "would call", " ");
        s = rep_wrap(s, loc, "", "would set", " ");
        s = rep_wrap(s, loc, "", "would save", " ");
        s = rep_exact(s, loc, "blocked writing Proton frame cap outside test sandbox.");
        s = rep_wrap(s, loc, "", "blocked", " ");
        s = rep_exact(s, loc, "in automation/sandbox session.");
        return Cow::Owned(s);
    }

    if let Some(n_str) = msg.strip_suffix(" updates available") {
        if let Ok(n) = n_str.trim().parse::<usize>() {
            if is_uk(loc) {
                let phrase = if n % 10 == 1 && n % 100 != 11 {
                    format!("Доступне {n} оновлення")
                } else if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) {
                    format!("Доступно {n} оновлення")
                } else {
                    format!("Доступно {n} оновлень")
                };
                return Cow::Owned(phrase);
            }
        }
    }

    let mut s = msg.to_string();
    s = rep_wrap(s, loc, "", "Display language applied:", " ");
    s = rep_exact(s, loc, "Restart shell apps for full effect.");
    s = rep_exact(
        s,
        loc,
        "Settings will flip live; restart other shell apps for full effect.",
    );
    s = rep_wrap(s, loc, "", "Window frames colour set to", " ");
    s = rep_wrap(s, loc, "", "Taskbar tint set to", " ");
    s = rep_wrap(s, loc, "", "Live Wallpaper set to", " ");
    s = rep_wrap(s, loc, "", "Modern Color Palette set to", " ");
    s = rep_exact(s, loc, "Proton frame cap disabled (0 fps).");
    s = rep_wrap(s, loc, "", "Proton frame cap set to", " ");
    s = rep_wrap(s, loc, " ", "fps (applies at next login).", "");
    s = rep_wrap(s, loc, "", "Pinned GPU sync to fastest display", " (");
    s = rep_wrap(
        s,
        loc,
        "",
        "Disabled fastest-display GPU sync pin and removed",
        " ",
    );
    s = rep_wrap(s, loc, "", "Color filter set to", " ");
    s = rep_wrap(s, loc, "", "Color filter strength set to", " ");
    s = rep_wrap(s, loc, "", "Speech rate set to", " ");
    s = rep_wrap(s, loc, "", "Opened installer for Orca screen reader", " (");
    s = rep_wrap(s, loc, "", "Downloading the Orca screen reader:", " ");
    s = rep_wrap(s, loc, "", "Installing the Orca screen reader:", " ");
    s = rep_wrap(s, loc, "", "Could not install the Orca screen reader:", " ");
    s = rep_wrap(s, loc, "", "Downloading the language pack:", " ");
    s = rep_wrap(s, loc, "", "Installing the language pack:", " ");
    s = rep_wrap(s, loc, "", "Could not install the language pack:", " ");
    s = rep_exact(s, loc, "Language pack installed.");
    s = rep_exact(s, loc, "The package helper stopped answering.");
    for en in [
        "The installation was cancelled.",
        "The package manager failed.",
        "No package to install.",
        "The package helper gave an unreadable answer.",
        "The package helper (nfua-helperd) is not installed, so packages cannot be installed from here.",
        "The system bus connection closed.",
    ] {
        s = rep_exact(s, loc, en);
    }
    s = tr_exit_code(s, loc);
    // Display mode and per-monitor scale results (before the generic "Could not" below).
    s = rep_wrap(s, loc, "", "Scales not saved:", " ");
    s = rep_wrap(s, loc, "", "Display settings not saved:", " ");
    s = rep_wrap(s, loc, "", "The previous display settings could not be restored:", " ");
    s = rep_wrap(s, loc, "", "Could not apply the display settings:", " ");
    s = rep_wrap(s, loc, ": ", "the main display is never scaled.", "");
    s = rep_wrap(s, loc, ": ", "the way back would scale the main display; nothing changed.", "");
    s = rep_wrap(s, loc, ": ", "invalid mode or scale", "");
    s = rep_wrap(s, loc, "", "Opened installer for", " ");
    s = rep_exact(s, loc, "Sign out and back in after install to activate Fcitx5.");
    s = rep_wrap(s, loc, "", "Not everything applied:", " ");
    s = rep_wrap(s, loc, "", "Could not", " ");
    s = rep_wrap(s, loc, "", "could not", " ");
    s = rep_wrap(s, loc, "", "Link verified:", " ");
    s = rep_wrap(s, loc, "", "Link probe:", " ");
    s = rep_wrap(s, loc, "", "Link status:", " ");
    s = rep_wrap(s, loc, "", "Display link check:", " ");
    s = rep_wrap(s, loc, "", "Display link status:", " ");
    s = rep_exact(
        s,
        loc,
        "Live HDMI cable register telemetry isn't exposed on this connector.",
    );
    s = rep_wrap(s, loc, "", "Smooth gaming is on:", " ");
    s = rep_wrap(s, loc, " ", "FPS cap with VSync. Running games follow at once.", "");
    s = rep_wrap(s, loc, "", "PowerMizer set to", " ");
    s = rep_wrap(s, loc, "", "GPU clocks applied —", " ");
    s = rep_wrap(s, loc, "", "CPU clocks applied —", " ");
    s = rep_wrap(s, loc, "", "GPU power limit set to", " ");
    s = rep_wrap(s, loc, "", "Variable refresh rate turned", " ");
    s = rep_wrap(s, loc, "", "Colour space set to", " ");
    s = rep_wrap(s, loc, "", "Colour range set to", " ");
    s = rep_wrap(s, loc, "", "Bit depth / dithering set to", " ");
    s = rep_wrap(s, loc, "", "Max bit depth set to", " ");
    s = rep_wrap(s, loc, "", "Default app set to", " ");
    s = rep_wrap(s, loc, "", "Default apps locked", " (");
    s = rep_wrap(s, loc, " ", "file types).", "");
    s = rep_wrap(s, loc, "", "Brightness set to", " ");
    s = rep_wrap(s, loc, "", "Power profile set to", " ");
    s = rep_wrap(s, loc, "", "Charge limit set to", " ");
    s = rep_wrap(s, loc, "", "CPU mitigations set to", " ");
    s = rep_wrap(s, loc, " ", "for next reboot.", "");
    s = rep_wrap(s, loc, "", "Automatic updates turned", " ");
    s = rep_wrap(s, loc, "", "Cursor speed set to", " ");
    s = rep_wrap(s, loc, "", "Primary button set to", " ");
    s = rep_wrap(s, loc, "", "Middle-click paste", " ");
    s = rep_wrap(s, loc, "", "Wheel scaling", " ");
    s = rep_wrap(s, loc, "", "Pointer scheme set to", " ");
    s = rep_wrap(s, loc, "", "Double-click interval set to", " ");
    s = rep_wrap(s, loc, "", "Pure flat 1:1 applied.", " ");
    s = rep_wrap(s, loc, "", "Automatic sign-in turned on for", " ");
    s = rep_exact(s, loc, "Automatic sign-in turned off.");
    s = rep_wrap(s, loc, "", "Regional format locale set to", " ");
    s = rep_wrap(s, loc, "", "Time zone set to", " ");
    s = rep_wrap(s, loc, "", "Hardware clock set to", " ");
    s = rep_wrap(s, loc, "", "Notifications for", " ");
    s = rep_wrap(s, loc, "", "GPU performance level set to", " ");
    s = rep_exact(s, loc, "Protanopia (Red-Weak)");
    s = rep_exact(s, loc, "Deuteranopia (Green-Weak)");
    s = rep_exact(s, loc, "Tritanopia (Blue-Yellow)");
    s = rep_exact(s, loc, "Grayscale");
    s = rep_exact(s, loc, "Off (No filter)");
    s = rep_wrap(s, loc, "", "Sync to VBlank set to", " ");
    s = rep_wrap(s, loc, "", "Allow Flipping set to", " ");
    s = rep_exact(s, loc, "Variable refresh rate (Adaptive-Sync / VRR)");
    s = rep_exact(s, loc, "Screen Reader announcements");
    s = rep_exact(s, loc, "Screen reader announcements");
    s = rep_exact(s, loc, "AT-SPI2 Accessibility Bridge");
    s = rep_exact(s, loc, "AT-SPI2 bridge");
    s = rep_exact(s, loc, "High Contrast Mode");
    s = rep_exact(s, loc, "High contrast mode");
    s = rep_exact(s, loc, "Always Show Keyboard Focus Rings");
    s = rep_exact(s, loc, "Always show keyboard focus rings");
    s = rep_exact(s, loc, "Reduce Motion");
    s = rep_exact(s, loc, "Reduce motion");
    s = rep_wrap(s, loc, " ", "turned on.", "");
    s = rep_wrap(s, loc, " ", "turned off.", "");
    s = rep_wrap(s, loc, " ", "set to On.", "");
    s = rep_wrap(s, loc, " ", "set to Off.", "");
    s = rep_exact(s, loc, "MHz");
    s = rep_wrap(s, loc, " ", "W", "");
    s = rep_wrap(s, loc, " ", "px", "");
    s = rep_wrap(s, loc, " ", "ms", "");
    s = rep_exact(s, loc, "Apps that are not per-monitor yet resize after you sign out.");
    s = rep_exact(s, loc, "Sign out and back in to resize apps that are open.");
    if let Some(rest) = s.strip_prefix("Applied ") {
        let mut formatted = rest.to_string();
        formatted = rep_wrap(formatted, loc, ", ", "but not saved:", " ");
        formatted = rep_wrap(formatted, loc, " ", "at", " ");
        formatted = rep_wrap(formatted, loc, " ", "on", " ");
        formatted = rep_wrap(formatted, loc, " ", "Hz", "");
        return Cow::Owned(tr_fmt1(loc, "Applied {0}", &formatted));
    }
    Cow::Owned(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esports_poll_targets_show_sub_millisecond_digits() {
        assert_eq!(tr_esports_target_ms("en", 8000), "target 0.125 ms (8000 Hz)");
        assert_eq!(tr_esports_target_ms("en", 4000), "target 0.250 ms (4000 Hz)");
        assert_eq!(tr_esports_target_ms("en", 1000), "target 1.00 ms (1000 Hz)");
        assert_eq!(tr_esports_ms("en", 0.125), "0.125 ms");
        assert_eq!(tr_esports_ms("en", 8.0), "8.00 ms");
    }
    use crate::catalog::{self, ItemKind, COMMUNITY_LINKS};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct LocaleRestoreGuard {
        prev_loc: String,
        prev_file: Option<String>,
        tmp_dir: Option<PathBuf>,
    }

    impl LocaleRestoreGuard {
        fn enter(target_loc: &str, tmp_tag: Option<&str>) -> Self {
            let prev_loc = i18n::active_locale();
            let prev_file = std::env::var("NFUA_LOCALE_FILE").ok();
            let tmp_dir = tmp_tag.map(|tag| {
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let dir = std::env::temp_dir().join(format!(
                    "nfua-settings-l10n-test-{tag}-{}-{seq}",
                    std::process::id()
                ));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let loc_file = dir.join("locale.json");
                unsafe {
                    std::env::set_var("NFUA_LOCALE_FILE", &loc_file);
                }
                dir
            });
            i18n::set_active_locale(target_loc).expect("set test locale");
            Self {
                prev_loc,
                prev_file,
                tmp_dir,
            }
        }
    }

    impl Drop for LocaleRestoreGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.prev_loc);
            unsafe {
                match &self.prev_file {
                    Some(v) => std::env::set_var("NFUA_LOCALE_FILE", v),
                    None => std::env::remove_var("NFUA_LOCALE_FILE"),
                }
            }
            if let Some(ref dir) = self.tmp_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    fn has_russian_letters(s: &str) -> bool {
        s.chars().any(|c| {
            matches!(
                c,
                '\u{044b}' | '\u{044d}' | '\u{0451}' | '\u{044a}'
                    | '\u{042b}' | '\u{042d}' | '\u{0401}' | '\u{042a}'
            )
        })
    }

    #[test]
    fn uk_chrome_categories_pages_and_items_are_translated() {
        let _g = crate::lang_picker::tests::ENV_LOCK.lock().unwrap();
        let _restore = LocaleRestoreGuard::enter("uk", None);

        // Required chrome, buttons, and Home Screen categories in Ukrainian
        assert_eq!(tr("Settings"), "Параметри");
        assert_eq!(tr("Find a setting"), "Знайти параметр");
        assert_eq!(tr("Home"), "Головна");
        assert_eq!(tr("System"), "Система");
        assert_eq!(tr("Devices"), "Пристрої");
        assert_eq!(tr("Network & Internet"), "Мережа та Інтернет");
        assert_eq!(tr("Personalisation"), "Персоналізація");
        assert_eq!(tr("Apps"), "Програми");
        assert_eq!(tr("Phone"), "Телефон");

        for label in [
            "Back", "Apply", "Reset", "Cancel", "Close", "Save", "Open", "Browse", "On", "Off", "OK",
        ] {
            let got = tr(label);
            assert_ne!(got, label, "chrome/button {label:?} leaked in English");
            assert!(!has_russian_letters(got), "Russian char in {got:?}");
        }

        // All 12 Home categories and their descriptions must resolve to native Ukrainian
        for cat in catalog::CATEGORIES {
            let t = tr(cat.title);
            let d = tr(cat.desc);
            assert_ne!(t, cat.title, "category title leaked: {:?}", cat.title);
            assert_ne!(d, cat.desc, "category desc leaked: {:?}", cat.desc);
            assert!(!has_russian_letters(t));
            assert!(!has_russian_letters(d));
        }

        // All 66 sidebar pages, section headers, items, descriptions, choices, and community links
        let hw = crate::sysdata::HardwareInfo::default();
        let allowed_verbatim = [
            "NFUA OS",
            "Ubuntu",
            "Bluetooth",
            "Wi-Fi",
            "Ethernet",
            "VPN",
            "USB",
            "DirectX",
            "Game Mode",
            "Xbox Game Bar",
            "Proton / Steam",
            "DDC/CI",
            "Paint",
            "HEVC (H.265)",
            "H.264",
            "AV1",
            "Large v3 Turbo",
            "Large v3",
            "GPU (CUDA)",
            "GitHub",
            "Discord",
        ];
        let mut leaks = Vec::new();
        let check = |raw: &str, ctx: String, leaks: &mut Vec<(String, String)>| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            let got = tr_dyn(trimmed);
            assert!(!has_russian_letters(&got), "Russian char in {ctx}: {got:?}");
            let has_alpha = trimmed.chars().any(|c| c.is_ascii_alphabetic());
            if has_alpha && got.as_ref() == trimmed && !allowed_verbatim.contains(&trimmed) {
                leaks.push((ctx, trimmed.to_string()));
            }
        };

        for page in catalog::PAGES {
            check(page.title, format!("page:{}.title", page.id), &mut leaks);
            for item in catalog::build_page_items(page.id, &hw) {
                check(item.label, format!("page:{}.item.{}.label", page.id, item.key), &mut leaks);
                check(item.desc, format!("page:{}.item.{}.desc", page.id, item.key), &mut leaks);
                check(item.reload, format!("page:{}.item.{}.reload", page.id, item.key), &mut leaks);
                match &item.kind {
                    ItemKind::Header { desc } | ItemKind::Expander { desc } => {
                        check(desc, format!("page:{}.item.{}.hdr_desc", page.id, item.key), &mut leaks);
                    }
                    ItemKind::Text { placeholder, .. } => {
                        check(placeholder, format!("page:{}.item.{}.ph", page.id, item.key), &mut leaks);
                    }
                    ItemKind::Button { button_text, .. } => {
                        check(button_text, format!("page:{}.item.{}.btn", page.id, item.key), &mut leaks);
                    }
                    ItemKind::Choice { options, .. } => {
                        for (val, lbl) in options {
                            let c_got = tr_choice_label(i18n::current_locale(), lbl);
                            assert!(!has_russian_letters(&c_got), "Russian in choice {c_got:?}");
                            if lbl.chars().any(|c| c.is_ascii_alphabetic())
                                && c_got.as_ref() == lbl.as_str()
                                && !allowed_verbatim.contains(&lbl.as_str())
                                && !lbl.ends_with(" px")
                                && !lbl.ends_with('%')
                                && !["Auto", "Custom", "Ubuntu", "NFUA OS", "Static", "Default"].contains(&val.as_str())
                            {
                                leaks.push((
                                    format!("page:{}.item.{}.choice.{val}", page.id, item.key),
                                    lbl.clone(),
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for (idx, (_slug, title_en, _url, desc_en)) in COMMUNITY_LINKS.iter().enumerate() {
            check(title_en, format!("community[{idx}].title"), &mut leaks);
            check(desc_en, format!("community[{idx}].desc"), &mut leaks);
        }
        assert!(leaks.is_empty(), "Untranslated English strings in uk ({}):\n{:#?}", leaks.len(), leaks);
    }

    #[test]
    fn locale_file_reload_flips_active_locale() {
        let _g = crate::lang_picker::tests::ENV_LOCK.lock().unwrap();
        let _restore = LocaleRestoreGuard::enter("en", Some("reload"));
        assert_eq!(i18n::current_locale(), "en");
        assert_eq!(tr("Settings"), "Settings");

        let loc_file = i18n::locale_file();
        i18n::save_locale_to(&loc_file, "uk").unwrap();
        let reloaded = i18n::reload_active_locale();
        assert_eq!(reloaded, "uk");
        assert_eq!(i18n::current_locale(), "uk");
        assert_eq!(tr("Settings"), "Параметри");

        i18n::save_locale_to(&loc_file, "en").unwrap();
        assert_eq!(i18n::reload_active_locale(), "en");
        assert_eq!(tr("Settings"), "Settings");
    }

    #[test]
    fn refactored_dynamic_formatters_work_across_en_uk_and_non_uk_locales() {
        // Ukrainian exact parity on key refactored dynamic formatters
        assert_eq!(format_no_results("uk", "foo"), "Немає результатів для «foo»");
        assert_eq!(format_no_results("en", "foo"), "No results for foo");
        assert_eq!(format_revert_msg("uk", 1), "Повернення до попередніх параметрів через 1 секунду.");
        assert_eq!(format_revert_msg("uk", 3), "Повернення до попередніх параметрів через 3 секунди.");
        assert_eq!(format_revert_msg("uk", 15), "Повернення до попередніх параметрів через 15 секунд.");
        assert_eq!(format_revert_msg("en", 1), "Going back to the previous settings in 1 second.");
        assert_eq!(format_revert_msg("en", 15), "Going back to the previous settings in 15 seconds.");
        assert_eq!(tr_rate_str("uk", "160 Hz"), "160 Гц");
        assert_eq!(tr_rate_str("en", "160 Hz"), "160 Hz");
        assert_eq!(tr_lang_preview_header("uk", "Deutsch", "German"), "Попередній перегляд оболонки наживо: Deutsch (German)");
        assert_eq!(tr_lang_preview_header("en", "Deutsch", "German"), "Live shell preview: Deutsch (German)");
        assert_eq!(format_drive_line("uk", "Root", "ext4", 120.5, 500.0), "Root (ext4) — вільно 120.5 ГБ із 500.0 ГБ");
        assert_eq!(tr_gpu_count("uk", 2), "Виявлено 2 GPU");
        assert_eq!(tr_gpu_count("en", 2), "2 GPUs detected");
        assert_eq!(tr_date_pattern("uk", "DD.MM.YYYY"), "ДД.ММ.РРРР");
        assert_eq!(tr_date_pattern("en", "DD.MM.YYYY"), "DD.MM.YYYY");
        assert_eq!(about_info("uk").as_about_info().app_name, "Параметри NFUA");
        assert_eq!(about_info("en").as_about_info().app_name, "NFUA Settings");

        // Non-uk flagship locales (de, fr, es, pl, ja) now route through tr_for instead of English-only bypass
        for loc in ["de", "fr", "es", "pl", "ja"] {
            assert_ne!(recommended_word(loc), "Recommended", "{loc} recommended_word should translate");
            assert_ne!(tr_a11y_swatch(loc, "Red"), "Red", "{loc} swatch Red should translate");
            assert_ne!(tr_net_adapter_state(loc, "Connected").as_ref(), "Connected", "{loc} Connected should translate");
            assert_ne!(on_off(loc, true), "On", "{loc} On should translate");
            assert_ne!(on_off(loc, false), "Off", "{loc} Off should translate");
            // Dynamic formatters substitute placeholders cleanly for every locale
            assert!(format_no_results(loc, "xyz").contains("xyz"));
            assert!(format_revert_msg(loc, 12).contains("12"));
            assert!(format_drive_line(loc, "NVMe", "ext4", 50.0, 100.0).contains("50.0"));
            assert!(format_driver_line(loc, "acpi").contains("acpi"));
        }
        assert_ne!(tr_form_factor("uk", FormFactor::DesktopAc), "Desktop (AC)");
    }

    #[test]
    fn display_scale_and_package_status_lines_are_ukrainian() {
        let uk = |m: &str| translate_backend_message("uk", m).into_owned();
        let cases = [
            ("Scales not saved: disk full", "Масштаби не збережено: disk full"),
            ("Display settings not saved: disk full", "Параметри дисплея не збережено: disk full"),
            (
                "The previous display settings could not be restored: refused",
                "Не вдалося відновити попередні параметри дисплея: refused",
            ),
            (
                "Could not apply the display settings: refused",
                "Не вдалося застосувати параметри дисплея: refused",
            ),
            ("DP-0: the main display is never scaled.", "DP-0: головний дисплей ніколи не масштабується."),
            (
                "DP-0: the way back would scale the main display; nothing changed.",
                "DP-0: повернення змінило б масштаб головного дисплея; нічого не змінено.",
            ),
            ("DP-0: invalid mode or scale", "DP-0: недійсний режим або масштаб"),
            (
                "A frame cap must be 0 (no cap) or between 30 and 100000 fps.",
                "Ліміт кадрів має бути 0 (без ліміту) або від 30 до 100000 FPS.",
            ),
            (
                "Could not install the Orca screen reader: The installation was cancelled.",
                "Не вдалося встановити екранний диктор Orca: Встановлення скасовано.",
            ),
            (
                "Could not install the language pack: The package manager stopped with exit code 100. (E: broken)",
                "Не вдалося встановити мовний пакет: Менеджер пакунків зупинився з кодом виходу 100. (E: broken)",
            ),
            (
                "Could not install the Orca screen reader: The package helper (nfua-helperd) is not installed, so packages cannot be installed from here.",
                "Не вдалося встановити екранний диктор Orca: Помічник пакунків (nfua-helperd) не встановлено, тому встановити пакунки звідси неможливо.",
            ),
            ("The package manager failed.", "Помилка менеджера пакунків."),
            ("No package to install.", "Немає пакунків для встановлення."),
            ("The package helper gave an unreadable answer.", "Помічник пакунків повернув незрозумілу відповідь."),
            ("The system bus connection closed.", "З'єднання із системною шиною закрито."),
        ];
        for (en, want) in cases {
            assert_eq!(uk(en), want, "{en}");
            assert_eq!(translate_backend_message("en", en), en, "English stays as it is");
        }
        // The "Applied ..." line of a kept display change, saved or not.
        let applied = uk("Applied 3840x2160 at 144 Hz (200%) on HDMI-0, but not saved: disk full");
        assert!(applied.starts_with("Застосовано "), "{applied}");
        assert!(applied.contains(", але не збережено: disk full"), "{applied}");
        for en in [
            "Applied. Window frames and NFUA apps changed size right away; other apps change after you sign out.",
            "Applied 3840x2160 at 144 Hz (200%) on HDMI-0. Apps that are not per-monitor yet resize after you sign out.",
            "Applied 3840x2160 at 144 Hz (200%) on HDMI-0. Sign out and back in to resize apps that are open.",
            "The previous display settings are back.",
            "Waiting for the administrator password to install Orca…",
            "Preparing the Orca screen reader installation…",
            "Refreshing the package lists…",
            "Downloading the Orca screen reader: 25%",
            "Installing the language pack: 90%",
            "Orca screen reader installed.",
            "Language pack installed. Sign out and back in after install to activate Fcitx5.",
            "Not changed in an agent session.",
        ] {
            let got = uk(en);
            assert!(!has_russian_letters(&got), "{got}");
            for word in ["Applied", "Apps", "sign out", "display", "package", "install", "Orca screen", "not saved"] {
                assert!(!got.contains(word), "{en:?} -> {got:?} keeps {word:?}");
            }
        }
    }

    #[test]
    fn randr_summary_lines_are_ukrainian() {
        assert_eq!(tr_randr_line("en", "DP-0: Connected"), "DP-0: Connected");
        assert_eq!(tr_randr_line("en", "DP-0: 1920x1080 @ 144 Hz"), "DP-0: 1920x1080 @ 144 Hz");
        let connected = tr_randr_line("uk", "DP-0: Connected");
        assert!(connected.starts_with("DP-0: ") && !connected.contains("Connected"), "{connected}");
        assert_eq!(tr_randr_line("uk", "DP-0: 1920x1080 @ 144 Hz"), "DP-0: 1920x1080 @ 144 Гц");
        assert_eq!(tr_randr_line("uk", "DP-0: 1920x1080"), "DP-0: 1920x1080");
        assert_ne!(tr_randr_line("uk", "Not available"), "Not available");
    }

    #[test]
    fn beta9_display_hdr_and_install_labels_are_ukrainian() {
        for en in [
            "Mixed scales",
            "Sharp on every display",
            "Same size for all apps",
            "Window frames and NFUA apps are drawn for each display. Other apps (browsers, Steam, GTK) use the main display's size everywhere.",
            "Other displays are scaled by the graphics card so every app has the same size. The main display is never scaled.",
            "Scale of this display",
            "Use HDR",
            "Off: nothing runs for HDR and the desktop is not touched.",
            "HDR runs in its own game session that drives the display directly (DRM/KMS). The X11 desktop stays SDR and uncomposited.",
            "Games there get HDR10 (BT.2020 colours, PQ, 10-bit) with the brightness data they send.",
            "HDR is off. Turn on Use HDR in Settings, Display.",
            "No connected display takes HDR10.",
            "Needs gamescope (App Installer).",
            "Needs the gamescope WSI layer (part of the gamescope package).",
            "Session command:",
            "Custom frame rate cap",
            "Any cap from 5 to 2000 FPS, for example your monitor's refresh rate. Same setting as Personalise.",
            "Latency and frame-skip proof",
            "Full proof tool...",
            "Install Orca Screen Reader…",
            "Install Input & Fonts Pack...",
            "fps",
        ] {
            let got = tr_dyn_for("uk", en);
            assert_ne!(got.as_ref(), en, "{en:?} has no Ukrainian");
            assert!(!has_russian_letters(&got), "{got}");
        }
        for (line, want) in [
            ("U32G4U: Supported (HDR10 / PQ · 12-bit · 427 nits)", "U32G4U: Підтримується (HDR10 / PQ · 12 біт · 427 ніт)"),
            ("HLG only (HLG): no HDR10 for games", "Лише HLG (HLG): без HDR10 для ігор"),
            ("Not supported by this display", "Не підтримується цим дисплеєм"),
            ("No display information (EDID) found", "Не знайдено даних дисплея (EDID)"),
        ] {
            assert_eq!(tr_hdr_capability("uk", line), want);
            assert_eq!(tr_hdr_capability("en", line), line);
        }
        // Templates keep their placeholder.
        assert_eq!(
            tr_for("uk", "The package manager stopped with exit code {0}.").matches("{0}").count(),
            1
        );
    }

    #[test]
    fn ukrainian_sources_have_no_russian_letters() {
        // The local Ukrainian table and every file that draws or words UI text.
        for (name, src) in [
            ("l10n.rs", include_str!("l10n.rs")),
            ("render.rs", include_str!("render.rs")),
            ("render_live.rs", include_str!("render_live.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("catalog.rs", include_str!("catalog.rs")),
            ("lang_picker.rs", include_str!("lang_picker.rs")),
            ("a11y_page.rs", include_str!("a11y_page.rs")),
            ("hdr_page.rs", include_str!("hdr_page.rs")),
            ("pkg_install.rs", include_str!("pkg_install.rs")),
            ("gpu_drivers.rs", include_str!("gpu_drivers.rs")),
            ("display_layout.rs", include_str!("display_layout.rs")),
            ("display_scales.rs", include_str!("display_scales.rs")),
            ("adv_display.rs", include_str!("adv_display.rs")),
            ("mixed_hz.rs", include_str!("mixed_hz.rs")),
            ("mouse_esports.rs", include_str!("mouse_esports.rs")),
            ("mouseprops.rs", include_str!("mouseprops.rs")),
            ("usb_topology.rs", include_str!("usb_topology.rs")),
        ] {
            for (n, line) in src.lines().enumerate() {
                assert!(!has_russian_letters(line), "{name}:{}: {line}", n + 1);
            }
        }
    }
}
