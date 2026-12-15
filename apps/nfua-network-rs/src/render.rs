//! Pixel-perfect 200% HiDPI **C6 — Titanium Neon** (Code C — Soft Fluent) renderer
//! for every page & dialog of `nfua-network-rs`.

use crate::actions;
use crate::consts as K;
use crate::diagnose;
use crate::draw::{self, sc, Rect};
use crate::gate;
use crate::icons::{self, NetIconCache};
use crate::ipconf;
use crate::linkinfo;
use crate::model;
use crate::regdomain;
use crate::state::{FieldId, HitAction, HitZone, UiState, ViewMode};
use crate::theme::{NetPalette, Rgb};
use crate::wifi;
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::ensure_visible_on_bg;
use nfua_common_rs::xcursor::CursorKind;
use std::borrow::Cow;

#[inline]
pub(crate) fn is_en() -> bool {
    i18n::current_locale() == "en"
}

#[inline]
pub(crate) fn is_uk() -> bool {
    i18n::current_locale() == "uk"
}

#[inline]
fn tr_tpl(en: &'static str, uk_fallback: &'static str) -> &'static str {
    let cat = i18n::tr(en);
    if cat != en {
        return cat;
    }
    if is_uk() {
        uk_fallback
    } else {
        en
    }
}

pub(crate) fn uk_plural(n: u32, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let m100 = n % 100;
    let m10 = n % 10;
    if (11..=14).contains(&m100) {
        many
    } else if m10 == 1 {
        one
    } else if (2..=4).contains(&m10) {
        few
    } else {
        many
    }
}

pub(crate) fn tr_speed(s: &str) -> String {
    if is_en() || s.is_empty() {
        return s.to_string();
    }
    let gbps = format!(" {}", tr_tpl("Gbps", "Гбіт/с"));
    let mbps = format!(" {}", tr_tpl("Mbps", "Мбіт/с"));
    s.replace(" Gbps", &gbps).replace(" Mbps", &mbps)
}

pub(crate) fn tr_bytes(s: &str) -> String {
    if is_en() || s.is_empty() {
        return s.to_string();
    }
    if let Some(n) = s.strip_suffix(" TB") {
        format!("{n} {}", tr_tpl("TB", "ТБ"))
    } else if let Some(n) = s.strip_suffix(" GB") {
        format!("{n} {}", tr_tpl("GB", "ГБ"))
    } else if let Some(n) = s.strip_suffix(" MB") {
        format!("{n} {}", tr_tpl("MB", "МБ"))
    } else if let Some(n) = s.strip_suffix(" KB") {
        format!("{n} {}", tr_tpl("KB", "КБ"))
    } else if let Some(n) = s.strip_suffix(" B") {
        format!("{n} {}", tr_tpl("B", "Б"))
    } else {
        s.to_string()
    }
}

pub(crate) fn tr_duration(s: &str) -> String {
    if is_en() || s.is_empty() {
        return s.to_string();
    }
    if let Some((d_str, rest)) = s.split_once(" days ") {
        if let Ok(d) = d_str.trim().parse::<u32>() {
            if is_uk() {
                return format!("{d} {} {rest}", uk_plural(d, "день", "дні", "днів"));
            }
            return tr_tpl("{0} days {1}", "{0} днів {1}")
                .replace("{0}", &d.to_string())
                .replace("{1}", rest);
        }
    } else if let Some((d_str, rest)) = s.split_once(" day ") {
        if let Ok(d) = d_str.trim().parse::<u32>() {
            if is_uk() {
                return format!("{d} {} {rest}", uk_plural(d, "день", "дні", "днів"));
            }
            return tr_tpl("{0} day {1}", "{0} день {1}")
                .replace("{0}", &d.to_string())
                .replace("{1}", rest);
        }
    }
    s.to_string()
}

pub(crate) fn tr_country_name<'a>(code: &str, english_name: &'a str) -> Cow<'a, str> {
    let d = i18n::tr_dyn(english_name);
    if d.as_ref() != english_name {
        return d;
    }
    if is_uk() {
        let uk = match code {
            "00" => "Світ",
            "US" => "Сполучені Штати",
            "GB" => "Велика Британія",
            "DE" => "Німеччина",
            "FR" => "Франція",
            "UA" => "Україна",
            "PL" => "Польща",
            "CA" => "Канада",
            "JP" => "Японія",
            "AU" => "Австралія",
            "NL" => "Нідерланди",
            "SE" => "Швеція",
            "NO" => "Норвегія",
            "FI" => "Фінляндія",
            "ES" => "Іспанія",
            "IT" => "Італія",
            "CH" => "Швейцарія",
            "AT" => "Австрія",
            "CZ" => "Чехія",
            "RO" => "Румунія",
            "BR" => "Бразилія",
            "KR" => "Південна Корея",
            "TW" => "Тайвань",
            "SG" => "Сінгапур",
            _ => "",
        };
        if !uk.is_empty() {
            return Cow::Borrowed(uk);
        }
    }
    let _ = code;
    Cow::Owned(english_name.to_string())
}

pub(crate) fn tr_regdomain_summary(info: &regdomain::RegDomainInfo) -> String {
    if is_en() {
        return regdomain::summary(info);
    }
    if !info.available {
        let why = if info.error.is_empty() {
            i18n::tr("not read")
        } else {
            &info.error
        };
        return tr_tpl("Unknown ({0})", "Невідомо ({0})").replace("{0}", why);
    }
    let mut codes: Vec<&str> = info.phys.iter().filter_map(|p| p.country.as_deref()).collect();
    if codes.is_empty() {
        if let Some(ref c) = info.country {
            codes.push(c.as_str());
        }
    }
    let mut uniq = Vec::new();
    for c in codes {
        if !uniq.contains(&c) {
            uniq.push(c);
        }
    }
    let mut text = uniq
        .into_iter()
        .map(|c| {
            let en = regdomain::country_name(Some(c));
            format!("{} ({c})", tr_country_name(c, &en))
        })
        .collect::<Vec<_>>()
        .join(", ");
    if info.world {
        text.push_str(": ");
        text.push_str(tr_tpl(
            "the world rules limit channels and signal strength",
            "глобальні правила обмежують канали та потужність сигналу",
        ));
    }
    text
}

pub(crate) fn tr_powersave_item(val: u32, cur: u32, raw: &str) -> String {
    if is_en() {
        return raw.to_string();
    }
    let cur_sfx = if cur == wifi::PS_ENABLE {
        tr_tpl("On", "Увімк.")
    } else if cur == wifi::PS_DISABLE {
        tr_tpl("Off", "Вимк.")
    } else {
        tr_tpl("unchanged", "без змін")
    };
    let base = match val {
        wifi::PS_DEFAULT => {
            tr_tpl("Use the system default", "Використовувати типове значення системи").to_string()
        }
        wifi::PS_ENABLE => {
            tr_tpl("Turn power saving on", "Увімкнути енергозбереження").to_string()
        }
        wifi::PS_DISABLE => {
            tr_tpl("Turn power saving off", "Вимкнути енергозбереження").to_string()
        }
        wifi::PS_IGNORE => tr_tpl(
            "Don't change power saving (leave what the driver sets)",
            "Не змінювати енергозбереження (залишити значення драйвера)",
        )
        .to_string(),
        other => tr_tpl(
            "Value {0} (set elsewhere)",
            "Значення {0} (задано в іншому місці)",
        )
        .replace("{0}", &other.to_string()),
    };
    if raw.contains(" (here: ") {
        tr_tpl("{0} (here: {1})", "{0} (тут: {1})")
            .replace("{0}", &base)
            .replace("{1}", cur_sfx)
    } else {
        base
    }
}

pub(crate) fn tr_window_title(st: &UiState) -> String {
    match &st.view {
        ViewMode::Main { .. } => i18n::tr(K::NAME).to_string(),
        ViewMode::Adapters => i18n::tr(K::ADAPTERS_NAME).to_string(),
        ViewMode::StatusDialog { iface } => {
            let name = model::find_device(&st.snap, iface)
                .map(|d| tr_text(&model::tile_name(&st.snap, d)).into_owned())
                .unwrap_or_else(|| iface.clone());
            format!("{name} — {}", i18n::tr("Status"))
        }
        ViewMode::DetailsDialog { .. } => i18n::tr("Network Connection Details").to_string(),
        ViewMode::PropertiesDialog { profile_path } => {
            let name = model::find_profile(&st.snap, profile_path)
                .map(|p| p.id.clone())
                .unwrap_or_else(|| i18n::tr("Connection").to_string());
            format!("{name}: {}", i18n::tr("Properties"))
        }
        ViewMode::IpDialog { fam, .. } => {
            if *fam == 4 {
                i18n::tr("Internet Protocol Version 4 (TCP/IPv4) Properties").to_string()
            } else {
                i18n::tr("Internet Protocol Version 6 (TCP/IPv6) Properties").to_string()
            }
        }
        ViewMode::AdvancedIpDialog { fam, .. } => {
            tr_tpl(
                "Advanced TCP/IPv{0} Settings",
                "Додаткові параметри TCP/IPv{0}",
            )
            .replace("{0}", &fam.to_string())
        }
        ViewMode::KnownNetworksDialog => i18n::tr("Manage known networks").to_string(),
        ViewMode::RegDomainDialog => {
            tr_tpl("Wi-Fi country or region", "Країна або регіон Wi-Fi").to_string()
        }
        ViewMode::ConfigureDialog { profile_path } => {
            let name = model::find_profile(&st.snap, profile_path)
                .map(|p| p.id.clone())
                .unwrap_or_else(|| i18n::tr("Adapter").to_string());
            tr_tpl("{0} link settings", "{0} — параметри каналу").replace("{0}", &name)
        }
        ViewMode::DiagnoseDialog { .. } => i18n::tr("Network troubleshooter").to_string(),
        ViewMode::ResetDialog => i18n::tr("Network reset").to_string(),
        ViewMode::OverviewDialog => i18n::tr("Hardware and connection properties").to_string(),
        ViewMode::KeepDialog => i18n::tr("Keep these network settings?").to_string(),
    }
}

pub(crate) fn tr_text<'a>(s: &'a str) -> Cow<'a, str> {
    if is_en() {
        return Cow::Borrowed(s);
    }
    let cat = i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }

    // Exact UI strings & helper constants not yet present in shared catalog (UK fallback)
    if is_uk() {
        let exact: Option<&'static str> = match s {
        "Half" => Some("Напівдуплекс"),
        "half" => Some("напівдуплекс"),
        "full" => Some("повний"),
        "enabled" => Some("увімкнено"),
        "disabled" => Some("вимкнено"),
        "allowed" => Some("дозволено"),
        "blocked" => Some("заблоковано"),
        "the system default" => Some("типове значення системи"),
        "VPN configurations" => Some("Конфігурації VPN"),
        "Add a VPN connection" => Some("Додати VPN-підключення"),
        "Show loopback and helper devices" => Some("Показувати петльові та службові пристрої"),
        "Copy all" => Some("Копіювати все"),
        "Network overview" => Some("Огляд мережі"),
        "Open security (no password)" => Some("Відкрита мережа (без пароля)"),
        "WEP" => Some("WEP"),
        "Security key" => Some("Ключ безпеки"),
        "No adapters match." => Some("Немає відповідних адаптерів."),
        "No matching adapters" => Some("Немає відповідних адаптерів"),
        "Connecting…" => Some("Підключення…"),
        "Disconnecting…" => Some("Відключення…"),
        "Identifying…" => Some("Ідентифікація…"),
        "Wi-Fi is turned off" => Some("Wi-Fi вимкнено"),
        "Driver firmware missing" => Some("Немає мікропрограми драйвера"),
        "Not available" => Some("Недоступно"),
        "Not managed" => Some("Не керується"),
        "Connection failed" => Some("Помилка підключення"),
        "Sign-in page (portal)" => Some("Сторінка входу (портал)"),
        "Local network" => Some("Локальна мережа"),
        "Secured" => Some("Захищено"),
        "Secured (WEP, outdated)" => Some("Захищено (WEP, застарілий)"),
        "Secured (WPA3)" => Some("Захищено (WPA3)"),
        "Open (encrypted)" => Some("Відкрита (із шифруванням)"),
        "Secured (enterprise)" => Some("Захищено (корпоративна)"),
        "WEP (outdated)" => Some("WEP (застарілий)"),
        "Turn power saving on" => Some("Увімкнути енергозбереження"),
        "Turn power saving off" => Some("Вимкнути енергозбереження"),
        "Don't change power saving (leave what the driver sets)" => Some("Не змінювати енергозбереження (залишити значення драйвера)"),
        "‹ Back to Network Settings" => Some("‹ Назад до Параметрів мережі"),
        "Hardware properties" => Some("Властивості обладнання"),
        "Manage known networks" => Some("Керування відомими мережами"),
        "Hidden network…" => Some("Прихована мережа…"),
        "Country or region for Wi-Fi" => Some("Країна або регіон для Wi-Fi"),
        "WireGuard" => Some("WireGuard"),
        "OpenVPN" => Some("OpenVPN"),
        "Show hidden adapters" => Some("Показувати приховані адаптери"),
        "   Show hidden adapters" => Some("   Показувати приховані адаптери"),
        "✓ Show hidden adapters" => Some("✓ Показувати приховані адаптери"),
        "● Tiles" => Some("● Плитка"),
        "   Tiles" => Some("   Плитка"),
        "● Details" => Some("● Деталі"),
        "   Details" => Some("   Деталі"),
        "Keyboard Shortcuts" => Some("Сполучення клавіш"),
        "Network Settings — Keyboard Shortcuts" => Some("Параметри мережі — Сполучення клавіш"),
        "General" => Some("Загальні"),
        "Refresh NetworkManager state" => Some("Оновити стан NetworkManager"),
        "Rename selected connection" => Some("Перейменувати вибране підключення"),
        "Close dialog / Cancel rename" => Some("Закрити вікно / Скасувати перейменування"),
        "Paste into active field" => Some("Вставити в активне поле"),
        "Refresh" => Some("Оновити"),
        "Rename adapter" => Some("Перейменувати адаптер"),
        "Back / Close" => Some("Назад / Закрити"),
        "Native NFUA OS network manager for Ethernet, Wi-Fi, VPN, proxy, mobile hotspot, and diagnostics." => Some("Власний мережевий менеджер NFUA OS для Ethernet, Wi-Fi, VPN, проксі, мобільного хот-спота та діагностики."),
        "Native zbus NetworkManager D-Bus client with checkpoint keep-or-revert" => Some("Нативний D-Bus-клієнт NetworkManager на zbus із точками відновлення (зберегти або повернути)"),
        "Zero-flicker 200% HiDPI MIT-SHM rendering" => Some("Відтворення MIT-SHM без мерехтіння у 200% HiDPI"),
        "Interface-bound read-only network troubleshooter" => Some("Засіб діагностики мережі лише для читання з прив'язкою до інтерфейсу"),
        "Import VPN configuration" => Some("Імпортувати конфігурацію VPN"),
        "No network connection is in use to check." => Some("Немає активного мережевого підключення для перевірки."),
        "Properties copied to clipboard." => Some("Властивості скопійовано до буфера обміну."),
        "Details copied." => Some("Відомості скопійовано."),
        "Hardware properties copied." => Some("Властивості обладнання скопійовано."),
        "Turn Wi-Fi off?" => Some("Вимкнути Wi-Fi?"),
        "No Wi-Fi adapter found." => Some("Адаптер Wi-Fi не знайдено."),
        "This deletes the saved Wi-Fi profile and its password from this computer." => Some("Це видалить збережений профіль Wi-Fi та його пароль із цього комп'ютера."),
        "Turn on airplane mode?" => Some("Увімкнути режим «У літаку»?"),
        "Turn off Wi-Fi?" => Some("Вимкнути Wi-Fi?"),
        "Turn off mobile broadband?" => Some("Вимкнути мобільний широкосмуговий зв'язок?"),
        "Turn on mobile hotspot?" => Some("Увімкнути мобільний хот-спот?"),
        "Remove VPN connection?" => Some("Вилучити VPN-підключення?"),
        "This deletes the saved VPN connection profile." => Some("Це видалить збережений профіль VPN-підключення."),
        "Turn on VPN Kill Switch?" => Some("Увімкнути VPN Kill Switch?"),
        "While the Kill Switch is active, all outgoing Internet traffic outside the VPN tunnel is blocked by NFUA Firewall." => Some("Поки Kill Switch активний, увесь вихідний інтернет-трафік поза тунелем VPN блокується брандмауером NFUA Firewall."),
        "VPN Kill Switch enabled." => Some("VPN Kill Switch увімкнено."),
        "VPN Kill Switch disabled." => Some("VPN Kill Switch вимкнено."),
        "Use this proxy?" => Some("Використовувати цей проксі?"),
        "A wrong proxy stops web pages and downloads from working until it is fixed here. The previous settings are saved and can be restored." => Some("Неправильний проксі заблокує вебсторінки та завантаження, доки ви не виправите це тут. Попередні параметри збережено та можна відновити."),
        "Saved. Sign out and in again so every program uses it." => Some("Збережено. Вийдіть і знову ввійдіть у систему, щоб усі програми використовували нові параметри."),
        "The previous proxy settings are back." => Some("Попередні параметри проксі відновлено."),
        "The interface metric must be 0 to 4294967295 (or blank for automatic)." => Some("Метрика інтерфейсу має бути від 0 до 4294967295 (або порожньою для автовибору)."),
        "The MTU is 68 to 65535 bytes (blank = automatic)." => Some("MTU має бути від 68 до 65535 байтів (порожньо = автоматично)."),
        "This can cut the network connection" => Some("Це може розірвати мережеве підключення"),
        "Change the connection in use?" => Some("Змінити активне підключення?"),
        "Failed to read profile from NetworkManager." => Some("Не вдалося прочитати профіль із NetworkManager."),
        // regdomain constants
        regdomain::WORLD_WHY => Some("Правила Wi-Fi (дозволені канали та максимальна потужність сигналу) різняться залежно від країни. Доки країну не визначено, Linux застосовує глобальні правила «00»: лише те, що дозволено всюди, тому частина каналів недоступна, мережі 5 ГГц знаходяться повільніше, а сигнал слабший. Багато адаптерів отримують код країни від роутера після підключення."),
        regdomain::CHANGE_NEEDS_HELPER => Some("Для зміни країни потрібен помічник налаштування обладнання (установник NFUA OS встановлює його на комп'ютери з Wi-Fi). NFUA OS задає країну за вашим регіоном і часовим поясом під час встановлення."),
        regdomain::CHANGE_HOW => Some("Виберіть країну, правила Wi-Fi якої слід застосовувати. Потрібен пароль адміністратора."),
        "Country code must be two uppercase ISO letters (e.g. US, DE, UA)." => Some("Код країни має складатися з двох великих літер ISO (наприклад, UA, US, DE)."),
        // wifi.rs constants
        wifi::POWERSAVE_WHY => Some("Енергозбереження дозволяє адаптеру Wi-Fi переходити в режим сну між пакетами, подовжуючи час роботи від батареї. Це може сповільнювати відгук (в іграх, дзвінках, віддаленому робочому столі), а на деяких адаптерах і роутерах — спричиняти обриви з'єднання. Вимкніть, якщо Wi-Fi підвисає або обривається; залиште ввімкненим для максимальної автономності."),
        wifi::POWERSAVE_WHEN => Some("Набуде чинності під час наступного підключення цього комп'ютера до мережі."),
        "Enter the network name (SSID)." => Some("Введіть ім'я мережі (SSID)."),
        "A network name (SSID) is at most 32 bytes long." => Some("Ім'я мережі (SSID) не може перевищувати 32 байти."),
        "The network security key is 8 to 63 characters long (or 64 hexadecimal digits)." => Some("Ключ безпеки мережі має містити від 8 до 63 символів (або 64 шістнадцяткові цифри)."),
        "The network security key can only use plain letters, digits, spaces and punctuation." => Some("Ключ безпеки мережі може містити лише звичайні літери, цифри, пробіли та розділові знаки."),
        "Enter the network security key." => Some("Введіть ключ безпеки мережі."),
        "The network security key is too long." => Some("Ключ безпеки мережі занадто довгий."),
        "A WEP key is 5 or 13 characters, or 10 or 26 hexadecimal digits." => Some("Ключ WEP має містити 5 або 13 символів чи 10 або 26 шістнадцяткових цифр."),
        "Enterprise Wi-Fi (802.1X sign-in) is not supported here yet." => Some("Корпоративний Wi-Fi (вхід 802.1X) тут поки не підтримується."),
        "Enter a 2.4 GHz or 5 GHz hotspot band." => Some("Виберіть діапазон хот-спота 2.4 ГГц або 5 ГГц."),
        // gate.rs constants
        gate::AUTOMATION_GATE => Some("Запущено з сеансу автоматизації: Параметри мережі працюють лише у режимі перегляду. Щоб внести зміни, відкрийте Параметри мережі з меню «Пуск», панелі завдань або вікна «Виконати»."),
        gate::HARNESS_GATE => Some("у тестовому середовищі можна змінювати лише імітацію NetworkManager"),
        gate::READONLY_GATE => Some("режим лише для читання ($NFUA_NETWORK_READONLY): зміни не вносяться"),
        // hotspot_state why strings
        "NetworkManager is not running." => Some("NetworkManager не запущено."),
        "This computer has no Wi-Fi adapter." => Some("На цьому комп'ютері немає адаптера Wi-Fi."),
        "This Wi-Fi adapter does not support access point (hotspot) mode." => Some("Цей адаптер Wi-Fi не підтримує режим точки доступу (хот-спота)."),
        "The Wi-Fi radio is turned off by a switch or key." => Some("Радіомодуль Wi-Fi вимкнено апаратним перемикачем або клавішею."),
        "Turn Wi-Fi on to use the mobile hotspot." => Some("Увімкніть Wi-Fi, щоб скористатися мобільним хот-спотом."),
        // actions / rollback strings
        "no permission for an automatic rollback (password not given)" => Some("немає дозволу на автоматичний відкат (пароль не введено)"),
        "this NetworkManager has no rollback points" => Some("у цьому NetworkManager немає точок відновлення"),
        "None of the deleted connections store a password or key." => Some("Жодне з видалених підключень не зберігає пароль або ключ."),
        "Wi-Fi and mobile broadband are turned on (airplane mode off)" => Some("Wi-Fi та мобільний широкосмуговий зв'язок буде ввімкнено (режим «У літаку» вимкнено)"),
        "every soft kernel radio block (rfkill) is cleared; the shell's airplane snapshot is dropped" => Some("усі програмні блокування радіомодулів ядра (rfkill) буде знято; збережений стан оболонки видалено"),
        "every adapter connects automatically again (Disable is undone)" => Some("усі адаптери знову підключатимуться автоматично (вимкнення скасовано)"),
        "the proxy is turned off" => Some("проксі буде вимкнено"),
        // proxy errors
        "Enter the proxy server's address." => Some("Введіть адресу проксі-сервера."),
        "The port is a number from 1 to 65535." => Some("Порт має бути числом від 1 до 65535."),
        "Enter the script address." => Some("Введіть адресу скрипта."),
        // ipconf / adapter_properties / overview strings
        "No network adapters." => Some("Немає мережевих адаптерів."),
        "Another program or a configuration file controls it." => Some("Цим керує інша програма або файл конфігурації."),
        "Turn Wi-Fi on (and airplane mode off)." => Some("Увімкніть Wi-Fi (і вимкніть режим «У літаку»)."),
        "A switch or key on the computer turned the radio off." => Some("Апаратний перемикач або клавіша на комп'ютері вимкнули радіомодуль."),
        "The network's address service (DHCP) did not answer: restart the router, or set a fixed address." => Some("Служба адрес мережі (DHCP) не відповідає: перезавантажте роутер або задайте фіксовану адресу."),
        "Connect it from Network Connections." => Some("Підключіть його через «Мережеві підключення»."),
        // reset dialog note & Advanced IP label
        "The connection drops for a moment. Every connection is saved first, without its password. For 60 seconds you can keep the result or go back: then everything comes back as it was, passwords included (held in memory for that minute only, never written to disk). Later the saved copy can be restored from here, without passwords." => Some("З'єднання ненадовго перерветься. Усі підключення спершу зберігаються без паролів. Протягом 60 секунд ви можете залишити зміни або скасувати їх — тоді все повернеться, включно з паролями (вони зберігаються лише в пам'яті на цю хвилину й не записуються на диск). Згодом збережену копію можна відновити звідси без паролів."),
        "DNS search domains & interface metric" => Some("Пошукові домени DNS та метрика інтерфейсу"),
        "The interface route metric must be 0 to 4294967295 (or blank for automatic)." => Some("Метрика маршруту інтерфейсу має бути від 0 до 4294967295 (або порожньою для автовибору)."),
        // USB Tethering (iPhone & Android)
        "iPhone USB Tethering" => Some("iPhone USB-модем"),
        "Android USB Tethering" => Some("Android USB-модем"),
        "Cellular · Metered" => Some("Мобільна мережа · Лімітоване"),
        "USB Tethering (iPhone & Android)" => Some("USB-модем (iPhone та Android)"),
        "USB Tethering" => Some("USB-модем"),
        "USB Detected" => Some("Виявлено USB"),
        "iPhone USB Tethering — Connected" => Some("iPhone USB-модем — Підключено"),
        "Android USB Tethering — Connected" => Some("Android USB-модем — Підключено"),
        "iPhone USB Tethering — Disconnected" => Some("iPhone USB-модем — Відключено"),
        "Android USB Tethering — Disconnected" => Some("Android USB-модем — Відключено"),
        "iPhone USB Tethering — Connecting…" => Some("iPhone USB-модем — Підключення…"),
        "Android USB Tethering — Connecting…" => Some("Android USB-модем — Підключення…"),
        "Using phone cellular data (takes priority over Wi-Fi)" => Some("Використовується мобільний інтернет телефона (має пріоритет над Wi-Fi)"),
        "Ready to share your phone's cellular connection over USB." => Some("Готово до використання мобільного інтернету телефона через USB."),
        "Turn on Personal Hotspot on your iPhone to connect." => Some("Увімкніть «Власний хот-спот» на iPhone для підключення."),
        "iPhone plugged in via USB — tap Trust on your iPhone and turn on Personal Hotspot." => Some("iPhone підключено через USB — натисніть «Довіряти» на iPhone та увімкніть «Власний хот-спот»."),
        "Trust iPhone" => Some("Довіряти iPhone"),
        "libimobiledevice-utils (idevicepair) is not installed. Install it to pair an iPhone over USB." => Some("Пакет libimobiledevice-utils (idevicepair) не встановлено. Встановіть його для сполучення з iPhone через USB."),
        "iPhone paired. Turn on Personal Hotspot to connect." => Some("iPhone сполучено. Увімкніть «Власний хот-спот» для підключення."),
        "iPhone pairing failed. Unlock your iPhone, tap Trust, and try again." => Some("Не вдалося сполучити iPhone. Розблокуйте iPhone, натисніть «Довіряти» та спробуйте ще раз."),
            _ => None,
        };
        if let Some(t) = exact {
            return Cow::Borrowed(t);
        }
    }

    // Dynamic prefix/suffix template translations (work in ALL 13+ NFUA OS languages)
    if let Some(rest) = s.strip_prefix("Problem found: ") {
        return Cow::Owned(
            tr_tpl("Problem found: {0}", "Виявлено проблему: {0}")
                .replace("{0}", &tr_text(rest)),
        );
    }
    if let Some(rest) = s.strip_prefix("Something to look at: ") {
        return Cow::Owned(
            tr_tpl("Something to look at: {0}", "Варто перевірити: {0}")
                .replace("{0}", &tr_text(rest)),
        );
    }
    if let Some(ip) = s.strip_prefix("Copied ") {
        if let Some(name) = ip.strip_prefix("password for \"") {
            let clean = name.strip_suffix("\".").unwrap_or(name);
            return Cow::Owned(
                tr_tpl("Copied password for \"{0}\".", "Скопійовано пароль для «{0}».")
                    .replace("{0}", clean),
            );
        }
        return Cow::Owned(tr_tpl("Copied {0}", "Скопійовано {0}").replace("{0}", ip));
    }
    if let Some(rest) = s.strip_prefix("Connecting to hidden network ") {
        let name = rest.strip_suffix('…').unwrap_or(rest);
        return Cow::Owned(
            tr_tpl("Connecting to hidden network {0}…", "Підключення до прихованої мережі {0}…")
                .replace("{0}", name),
        );
    }
    if let Some(rest) = s.strip_prefix("Connecting to ") {
        let name = rest.strip_suffix('…').unwrap_or(rest);
        return Cow::Owned(
            tr_tpl("Connecting to {0}…", "Підключення до {0}…").replace("{0}", name),
        );
    }
    if let Some(rest) = s.strip_prefix("Disable ") {
        let name = rest.strip_suffix('?').unwrap_or(rest);
        return Cow::Owned(tr_tpl("Disable {0}?", "Вимкнути {0}?").replace("{0}", name));
    }
    if let Some(rest) = s.strip_prefix("Forget \"") {
        let name = rest.strip_suffix("\"?").unwrap_or(rest);
        return Cow::Owned(tr_tpl("Forget \"{0}\"?", "Забути «{0}»?").replace("{0}", name));
    }
    if let Some(rest) = s.strip_prefix("Hotspot \"") {
        if let Some(name) = rest.strip_suffix("\" saved.") {
            return Cow::Owned(
                tr_tpl("Hotspot \"{0}\" saved.", "Хот-спот «{0}» збережено.")
                    .replace("{0}", name),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("DNS leak protection ") {
        let st = rest.strip_suffix('.').unwrap_or(rest);
        return Cow::Owned(
            tr_tpl("DNS leak protection {0}.", "Захист від витоку DNS {0}.")
                .replace("{0}", &tr_text(st)),
        );
    }
    if let Some(rest) = s.strip_prefix("Local network access ") {
        let st = rest.strip_suffix('.').unwrap_or(rest);
        return Cow::Owned(
            tr_tpl("Local network access {0}.", "Доступ до локальної мережі {0}.")
                .replace("{0}", &tr_text(st)),
        );
    }
    if let Some(rest) = s.strip_prefix("Imported VPN profile from ") {
        let p = rest.strip_suffix('.').unwrap_or(rest);
        return Cow::Owned(
            tr_tpl("Imported VPN profile from {0}.", "Імпортовано VPN-профіль із {0}.")
                .replace("{0}", p),
        );
    }
    if let Some(rest) = s.strip_prefix("Wi-Fi country set to ") {
        let inner = rest.strip_suffix('.').unwrap_or(rest);
        return Cow::Owned(
            tr_tpl("Wi-Fi country set to {0}.", "Країну Wi-Fi встановлено: {0}.")
                .replace("{0}", inner),
        );
    }
    if let Some(rest) = s.strip_prefix("The file ") {
        if let Some(f) = rest.strip_suffix(" was not found.") {
            return Cow::Owned(
                tr_tpl("The file {0} was not found.", "Файл {0} не знайдено.").replace("{0}", f),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("Could not run nmcli: ") {
        return Cow::Owned(
            tr_tpl("Could not run nmcli: {0}", "Не вдалося запустити nmcli: {0}")
                .replace("{0}", rest),
        );
    }
    if let Some(rest) = s.strip_prefix("Could not run idevicepair: ") {
        return Cow::Owned(
            tr_tpl(
                "Could not run idevicepair: {0}",
                "Не вдалося запустити idevicepair: {0}",
            )
            .replace("{0}", rest),
        );
    }
    if let Some(rest) = s.strip_prefix("Disconnected ") {
        if let Some(iface) = rest.strip_suffix('.') {
            return Cow::Owned(
                tr_tpl("Disconnected {0}.", "Відключено {0}.").replace("{0}", iface),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("Failed to disconnect ") {
        if let Some(iface) = rest.strip_suffix('.') {
            return Cow::Owned(
                tr_tpl("Failed to disconnect {0}.", "Не вдалося відключити {0}.")
                    .replace("{0}", iface),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("Failed to connect ") {
        if let Some(iface) = rest.strip_suffix('.') {
            return Cow::Owned(
                tr_tpl("Failed to connect {0}.", "Не вдалося підключити {0}.")
                    .replace("{0}", iface),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("every saved connection is deleted (") {
        if let Some(n) = rest.strip_suffix("), Wi-Fi keys included") {
            return Cow::Owned(
                tr_tpl(
                    "every saved connection is deleted ({0}), Wi-Fi keys included",
                    "усі збережені підключення ({0}) буде видалено разом із ключами Wi-Fi",
                )
                .replace("{0}", n),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("each Ethernet adapter gets a fresh automatic (DHCP) connection (") {
        if let Some(n) = rest.strip_suffix(')') {
            return Cow::Owned(
                tr_tpl(
                    "each Ethernet adapter gets a fresh automatic (DHCP) connection ({0})",
                    "кожен адаптер Ethernet отримає нове автоматичне підключення (DHCP) ({0})",
                )
                .replace("{0}", n),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("Passwords will be asked again for: ") {
        if let Some(shown) = rest.strip_suffix(". Passwords and keys are never kept in the saved copy, so a later restore brings these connections back without them as well.") {
            return Cow::Owned(
                tr_tpl(
                    "Passwords will be asked again for: {0}. Passwords and keys are never kept in the saved copy, so a later restore brings these connections back without them as well.",
                    "Паролі буде запитано повторно для: {0}. Паролі та ключі ніколи не зберігаються в резервній копії, тож після відновлення ці підключення також будуть без них.",
                )
                .replace("{0}", shown),
            );
        }
    }
    // actions::confirm_tier templates
    if let Some(rest) = s.strip_prefix("Airplane mode turns off ") {
        if let Some((kind, tail)) = rest.split_once(", which carries this computer's connection \"") {
            if let Some(conn) = tail.strip_suffix("\": it goes offline until airplane mode is turned off.") {
                return Cow::Owned(
                    tr_tpl(
                        "Airplane mode turns off {0}, which carries this computer's connection \"{1}\": it goes offline until airplane mode is turned off.",
                        "Режим «У літаку» вимкне {0}, через який працює підключення «{1}»: комп'ютер буде поза мережею, доки режим «У літаку» увімкнено.",
                    )
                    .replace("{0}", &tr_text(kind))
                    .replace("{1}", conn),
                );
            }
        }
    }
    if let Some((kind, tail)) = s.split_once(" carries this computer's connection \"") {
        if let Some(conn) = tail.strip_suffix("\": it goes offline until it is turned on again.") {
            return Cow::Owned(
                tr_tpl(
                    "{0} carries this computer's connection \"{1}\": it goes offline until it is turned on again.",
                    "{0} забезпечує підключення «{1}»: зв'язок зникне, доки пристрій не ввімкнуть знову.",
                )
                .replace("{0}", &tr_text(kind))
                .replace("{1}", conn),
            );
        }
    }
    if let Some(rest) = s.strip_prefix('"') {
        if let Some(name) = rest.strip_suffix("\" carries this computer's network connection. Disabling it cuts this computer off the network until it is enabled again. You get 30 seconds to keep this change.") {
            return Cow::Owned(
                tr_tpl(
                    "\"{0}\" carries this computer's network connection. Disabling it cuts this computer off the network until it is enabled again. You get 30 seconds to keep this change.",
                    "«{0}» забезпечує мережеве підключення цього комп'ютера. Вимкнення від'єднає комп'ютер від мережі, доки адаптер не ввімкнуть знову. У вас буде 30 секунд на підтвердження.",
                )
                .replace("{0}", name),
            );
        }
        if let Some(name) = rest.strip_suffix("\" is connected. Disabling it drops that connection.") {
            return Cow::Owned(
                tr_tpl(
                    "\"{0}\" is connected. Disabling it drops that connection.",
                    "«{0}» зараз підключено. Вимкнення розірве це з'єднання.",
                )
                .replace("{0}", name),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("This Wi-Fi adapter carries the connection \"") {
        if let Some(name) = rest.strip_suffix("\". Starting a hotspot disconnects it. You get 30 seconds to keep the hotspot.") {
            return Cow::Owned(
                tr_tpl(
                    "This Wi-Fi adapter carries the connection \"{0}\". Starting a hotspot disconnects it. You get 30 seconds to keep the hotspot.",
                    "Цей адаптер Wi-Fi забезпечує підключення «{0}». Запуск хот-спота розірве його. У вас буде 30 секунд на підтвердження.",
                )
                .replace("{0}", name),
            );
        }
    }
    // ipconf warnings/confirmations
    if let Some(rest) = s.strip_prefix("The connection \"") {
        if let Some((name, tail)) = rest.split_once("\" is in use") {
            if tail.contains("Wrong settings cut this computer off") {
                if tail.contains("Internet traffic") {
                    return Cow::Owned(
                        tr_tpl(
                            "The connection \"{0}\" is in use and carries this computer's Internet traffic. Wrong settings cut this computer off the network: other computers, shared folders, and the Internet stop answering until the settings come back. You get 30 seconds to keep the change; otherwise the previous settings come back.",
                            "Підключення «{0}» зараз використовується і передає інтернет-трафік цього комп'ютера. Помилкові параметри відріжуть комп'ютер від мережі: інші комп'ютери, спільні папки та інтернет перестануть відповідати до повернення параметрів. У вас буде 30 секунд, щоб підтвердити зміни; інакше повернуться попередні.",
                        )
                        .replace("{0}", name),
                    );
                }
                return Cow::Owned(
                    tr_tpl(
                        "The connection \"{0}\" is in use. Wrong settings cut this computer off the network: other computers, shared folders, and the Internet stop answering until the settings come back. You get 30 seconds to keep the change; otherwise the previous settings come back.",
                        "Підключення «{0}» зараз використовується. Помилкові параметри відріжуть комп'ютер від мережі: інші комп'ютери, спільні папки та інтернет перестануть відповідати до повернення параметрів. У вас буде 30 секунд, щоб підтвердити зміни; інакше повернуться попередні.",
                    )
                    .replace("{0}", name),
                );
            }
            if tail.contains("Wrong DNS servers stop names") {
                return Cow::Owned(
                    tr_tpl(
                        "The connection \"{0}\" is in use. Wrong DNS servers stop names (web pages, devices by name) from resolving, though IP addresses still work. You get 30 seconds to keep the new settings.",
                        "Підключення «{0}» зараз використовується. Помилкові DNS-сервери зупинять розв'язання імен (вебсторінки, пристрої за назвою), хоча IP-адреси працюватимуть. У вас буде 30 секунд на підтвердження нових параметрів.",
                    )
                    .replace("{0}", name),
                );
            }
        }
    }
    // ipconf validation messages
    if let Some(what) = s.strip_prefix("Enter the ") {
        let clean = what.strip_suffix('.').unwrap_or(what);
        return match clean {
            "IP address" => Cow::Borrowed(tr_tpl("Enter the IP address.", "Введіть IP-адресу.")),
            "IPv6 address" => Cow::Borrowed(tr_tpl("Enter the IPv6 address.", "Введіть IPv6-адресу.")),
            "subnet mask" => Cow::Borrowed(tr_tpl("Enter the subnet mask.", "Введіть маску підмережі.")),
            "prefix length" => Cow::Borrowed(tr_tpl("Enter the prefix length.", "Введіть довжину префікса.")),
            "default gateway" => Cow::Borrowed(tr_tpl("Enter the default gateway.", "Введіть типовий шлюз.")),
            "DNS server" => Cow::Borrowed(tr_tpl("Enter the DNS server.", "Введіть DNS-сервер.")),
            _ => Cow::Owned(tr_tpl("Enter the {0}.", "Введіть {0}.").replace("{0}", &tr_text(clean))),
        };
    }
    if let Some(addr) = s.strip_suffix(" is not a subnet mask.") {
        return Cow::Owned(
            tr_tpl("{0} is not a subnet mask.", "{0} не є маскою підмережі.").replace("{0}", addr),
        );
    }
    if let Some(addr) = s.strip_suffix(" is not a valid subnet mask: its ones must come first.") {
        return Cow::Owned(
            tr_tpl(
                "{0} is not a valid subnet mask: its ones must come first.",
                "{0} не є коректною маскою підмережі: одиниці мають іти на початку.",
            )
            .replace("{0}", addr),
        );
    }
    if let Some(addr) = s.strip_suffix(" is not a valid IPv4 address.") {
        return Cow::Owned(
            tr_tpl("{0} is not a valid IPv4 address.", "{0} не є коректною IPv4-адресою.")
                .replace("{0}", addr),
        );
    }
    if let Some(addr) = s.strip_suffix(" is not a valid IPv6 address.") {
        return Cow::Owned(
            tr_tpl("{0} is not a valid IPv6 address.", "{0} не є коректною IPv6-адресою.")
                .replace("{0}", addr),
        );
    }
    if let Some(addr) = s.strip_suffix(" is the computer's own loopback address.") {
        return Cow::Owned(
            tr_tpl(
                "{0} is the computer's own loopback address.",
                "{0} — власна петльова адреса (loopback) цього комп'ютера.",
            )
            .replace("{0}", addr),
        );
    }
    if let Some(addr) = s.strip_suffix(" is a reserved address.") {
        return Cow::Owned(
            tr_tpl("{0} is a reserved address.", "{0} є зарезервованою адресою.")
                .replace("{0}", addr),
        );
    }
    if let Some(addr) = s.strip_suffix(" is in the list twice.") {
        return Cow::Owned(
            tr_tpl("{0} is in the list twice.", "{0} вказано у списку двічі.").replace("{0}", addr),
        );
    }
    if let Some((addr, what)) = s.split_once(" cannot be used as an ") {
        let w = what.strip_suffix('.').unwrap_or(what);
        return Cow::Owned(
            tr_tpl(
                "{0} cannot be used as an {1}.",
                "{0} не можна використовувати як {1}.",
            )
            .replace("{0}", addr)
            .replace("{1}", &tr_text(w)),
        );
    }
    if let Some((addr, what)) = s.split_once(" is a multicast address and cannot be used as an ") {
        let w = what.strip_suffix('.').unwrap_or(what);
        return Cow::Owned(
            tr_tpl(
                "{0} is a multicast address and cannot be used as an {1}.",
                "{0} є адресою групової розсилки (multicast) і не може використовуватися як {1}.",
            )
            .replace("{0}", addr)
            .replace("{1}", &tr_text(w)),
        );
    }
    if let Some(v4) = s.strip_suffix(" is an automatic private address (169.254.x.x); a fixed address should come from your network's range.") {
        return Cow::Owned(
            tr_tpl(
                "{0} is an automatic private address (169.254.x.x); a fixed address should come from your network's range.",
                "{0} є автоматичною приватною адресою (169.254.x.x); фіксована адреса має бути з діапазону вашої мережі.",
            )
            .replace("{0}", v4),
        );
    }
    if let Some((v4, tail)) = s.split_once(" is ") {
        if tail.ends_with(" for this subnet mask; choose another address.") {
            let which = tail.strip_suffix(" for this subnet mask; choose another address.").unwrap_or(tail);
            return match which {
                "the network address" => Cow::Owned(
                    tr_tpl(
                        "{0} is the network address for this subnet mask; choose another address.",
                        "{0} є адресою мережі для цієї маски підмережі; виберіть іншу адресу.",
                    )
                    .replace("{0}", v4),
                ),
                "the broadcast address" => Cow::Owned(
                    tr_tpl(
                        "{0} is the broadcast address for this subnet mask; choose another address.",
                        "{0} є широкомовною адресою для цієї маски підмережі; виберіть іншу адресу.",
                    )
                    .replace("{0}", v4),
                ),
                _ => Cow::Owned(
                    tr_tpl(
                        "{0} is {1} for this subnet mask; choose another address.",
                        "{0} є {1} для цієї маски підмережі; виберіть іншу адресу.",
                    )
                    .replace("{0}", v4)
                    .replace("{1}", &tr_text(which)),
                ),
            };
        }
    }
    if let Some(rest) = s.strip_prefix("The default gateway ") {
        if let Some(g) = rest.strip_suffix(" is not in the same network as the address. The connection may not reach other networks.") {
            return Cow::Owned(
                tr_tpl(
                    "The default gateway {0} is not in the same network as the address. The connection may not reach other networks.",
                    "Типовий шлюз {0} не в тій самій мережі, що й адреса. Підключення може не мати доступу до інших мереж.",
                )
                .replace("{0}", g),
            );
        }
        if let Some(gw) = rest.strip_suffix(" answers.") {
            return Cow::Owned(
                tr_tpl("The default gateway {0} answers.", "Типовий шлюз {0} відповідає.")
                    .replace("{0}", gw),
            );
        }
        if let Some(gw) = rest.strip_suffix(" does not answer.") {
            return Cow::Owned(
                tr_tpl(
                    "The default gateway {0} does not answer.",
                    "Типовий шлюз {0} не відповідає.",
                )
                .replace("{0}", gw),
            );
        }
    }
    if let Some(d) = s.strip_suffix(" is not a valid DNS suffix (letters, digits, hyphens and dots).") {
        return Cow::Owned(
            tr_tpl(
                "{0} is not a valid DNS suffix (letters, digits, hyphens and dots).",
                "{0} не є коректним DNS-суфіксом (дозволені літери, цифри, дефіси та крапки).",
            )
            .replace("{0}", d),
        );
    }
    if let Some(d) = s.strip_suffix(" is not a valid IPv4 route destination.") {
        return Cow::Owned(
            tr_tpl(
                "{0} is not a valid IPv4 route destination.",
                "{0} не є коректним IPv4-призначенням маршруту.",
            )
            .replace("{0}", d),
        );
    }
    if let Some(d) = s.strip_suffix(" is not a valid IPv6 route destination.") {
        return Cow::Owned(
            tr_tpl(
                "{0} is not a valid IPv6 route destination.",
                "{0} не є коректним IPv6-призначенням маршруту.",
            )
            .replace("{0}", d),
        );
    }
    if let Some(max_p) = s.strip_prefix("Route prefix must be 0 to ") {
        return Cow::Owned(
            tr_tpl(
                "Route prefix must be 0 to {0}",
                "Префікс маршруту має бути від 0 до {0}",
            )
            .replace("{0}", max_p),
        );
    }
    if let Some(tok) = s.strip_prefix("Unexpected route token ") {
        return Cow::Owned(
            tr_tpl("Unexpected route token {0}", "Неочікуваний маркер маршруту {0}")
                .replace("{0}", tok),
        );
    }
    if let Some(h) = s.strip_suffix(" is not a valid server name or IP address (no http:// in front).") {
        return Cow::Owned(
            tr_tpl(
                "{0} is not a valid server name or IP address (no http:// in front).",
                "{0} не є коректною назвою сервера або IP-адресою (без http:// спереду).",
            )
            .replace("{0}", h),
        );
    }
    if let Some(b) = s.strip_suffix(" is not an address, a name or a pattern like *.example.com.") {
        return Cow::Owned(
            tr_tpl(
                "{0} is not an address, a name or a pattern like *.example.com.",
                "{0} не є адресою, ім'ям або шаблоном на кшталт *.example.com.",
            )
            .replace("{0}", b),
        );
    }
    // diagnose.rs dynamic messages
    if let Some(iface) = s.strip_suffix(" is not managed by NetworkManager.") {
        return Cow::Owned(
            tr_tpl(
                "{0} is not managed by NetworkManager.",
                "{0} не керується NetworkManager.",
            )
            .replace("{0}", iface),
        );
    }
    if let Some(iface) = s.strip_suffix(" is disabled.") {
        return Cow::Owned(
            tr_tpl("{0} is disabled.", "{0} вимкнено.").replace("{0}", iface),
        );
    }
    if let Some(rest) = s.strip_prefix("The driver's firmware for ") {
        if let Some(iface) = rest.strip_suffix(" is missing.") {
            return Cow::Owned(
                tr_tpl(
                    "The driver's firmware for {0} is missing.",
                    "Мікропрограма драйвера для {0} відсутня.",
                )
                .replace("{0}", iface),
            );
        }
    }
    if let Some(desc) = s.strip_suffix(" is present and enabled.") {
        return Cow::Owned(
            tr_tpl("{0} is present and enabled.", "{0} присутній та увімкнений.")
                .replace("{0}", desc),
        );
    }
    if let Some(iface) = s.strip_prefix("No network cable is connected to ") {
        let c = iface.strip_suffix('.').unwrap_or(iface);
        return Cow::Owned(
            tr_tpl(
                "No network cable is connected to {0}.",
                "Мережевий кабель не підключено до {0}.",
            )
            .replace("{0}", c),
        );
    }
    if let Some(rest) = s.strip_prefix("The cable is connected") {
        let inner = rest.strip_suffix('.').unwrap_or(rest);
        if inner.is_empty() {
            return Cow::Borrowed(tr_tpl("The cable is connected.", "Кабель підключено."));
        }
        return Cow::Owned(
            tr_tpl("The cable is connected{0}.", "Кабель підключено{0}.")
                .replace("{0}", &tr_speed(inner)),
        );
    }
    if let Some(rest) = s.strip_prefix("Not connected to a Wi-Fi network") {
        let inner = rest.strip_suffix('.').unwrap_or(rest);
        if let Some(r) = inner.strip_prefix(": ") {
            return Cow::Owned(
                tr_tpl(
                    "Not connected to a Wi-Fi network: {0}.",
                    "Не підключено до мережі Wi-Fi: {0}.",
                )
                .replace("{0}", &tr_reason(r)),
            );
        }
        return Cow::Borrowed(tr_tpl(
            "Not connected to a Wi-Fi network.",
            "Не підключено до мережі Wi-Fi.",
        ));
    }
    if let Some(rest) = s.strip_prefix("Connected to \"") {
        if let Some(name) = rest.strip_suffix("\".") {
            return Cow::Owned(
                tr_tpl("Connected to \"{0}\".", "Підключено до «{0}».").replace("{0}", name),
            );
        }
    }
    if let Some(name) = s.strip_suffix(" is still connecting.") {
        return Cow::Owned(
            tr_tpl("{0} is still connecting.", "{0} досі підключається.").replace("{0}", name),
        );
    }
    if let Some((iface, tail)) = s.split_once(" is not connected") {
        let inner = tail.strip_suffix('.').unwrap_or(tail);
        if let Some(r) = inner.strip_prefix(": ") {
            return Cow::Owned(
                tr_tpl("{0} is not connected: {1}.", "{0} не підключено: {1}.")
                    .replace("{0}", iface)
                    .replace("{1}", &tr_reason(r)),
            );
        }
        return Cow::Owned(
            tr_tpl("{0} is not connected.", "{0} не підключено.").replace("{0}", iface),
        );
    }
    if let Some(iface) = s.strip_suffix(" has no IP address.") {
        return Cow::Owned(
            tr_tpl("{0} has no IP address.", "{0} не має IP-адреси.").replace("{0}", iface),
        );
    }
    if let Some(rest) = s.strip_prefix("Only an automatic private address (") {
        if let Some(ip) = rest.strip_suffix("): no answer from the network's address service.") {
            return Cow::Owned(
                tr_tpl(
                    "Only an automatic private address ({0}): no answer from the network's address service.",
                    "Лише автоматична приватна адреса ({0}): немає відповіді від служби адрес мережі.",
                )
                .replace("{0}", ip),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("IP address ") {
        if let Some(ips) = rest.strip_suffix('.') {
            return Cow::Owned(
                tr_tpl("IP address {0}.", "IP-адреса: {0}.").replace("{0}", ips),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("DNS server ") {
        if let Some(sv) = rest.strip_suffix(" answers.") {
            return Cow::Owned(
                tr_tpl("DNS server {0} answers.", "DNS-сервер {0} відповідає.").replace("{0}", sv),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("No DNS server answers (") {
        if let Some(sv) = rest.strip_suffix(").") {
            return Cow::Owned(
                tr_tpl(
                    "No DNS server answers ({0}).",
                    "Жоден DNS-сервер не відповідає ({0}).",
                )
                .replace("{0}", sv),
            );
        }
    }
    if let Some(rest) = s.strip_prefix("Data too long for QR code (") {
        if let Some(n) = rest.strip_suffix(" bytes)") {
            return Cow::Owned(
                tr_tpl(
                    "Data too long for QR code ({0} bytes)",
                    "Дані занадто великі для QR-коду ({0} Б)",
                )
                .replace("{0}", n),
            );
        }
    }
    // Check Link Choice variants or other fallback
    Cow::Borrowed(s)
}

fn tr_reason(r: &str) -> Cow<'_, str> {
    let cat = i18n::tr_dyn(r);
    if cat.as_ref() != r {
        return cat;
    }
    if is_uk() {
        let exact = match r {
            "the settings could not be applied" => "не вдалося застосувати параметри",
            "no IP address was offered" => "IP-адресу не надано",
            "the IP address expired" => "термін дії IP-адреси минув",
            "the network asked for a key that was not given or not accepted" => "мережа запитала ключ, який не вказано або не прийнято",
            "the Wi-Fi network ended the connection" => "мережа Wi-Fi завершила підключення",
            "the Wi-Fi settings were not accepted" => "параметри Wi-Fi не прийнято",
            "the Wi-Fi connection failed" => "не вдалося підключитися до Wi-Fi",
            "the Wi-Fi network did not answer in time" => "мережа Wi-Fi не відповіла вчасно",
            "the address service could not start" => "не вдалося запустити службу адрес",
            "the address service failed" => "збій служби адрес",
            "the adapter's firmware is missing" => "відсутня мікропрограма адаптера",
            "the adapter was removed" => "адаптер вилучено",
            "the connection profile was removed" => "профіль підключення видалено",
            "you disconnected it" => "ви відключили його",
            "the cable was unplugged" => "кабель від'єднано",
            "the network was not found" => "мережу не знайдено",
            _ => "",
        };
        if !exact.is_empty() {
            return Cow::Borrowed(exact);
        }
    }
    tr_text(r)
}

fn tr_adapter_properties(raw: &str) -> String {
    if is_en() {
        return raw.to_string();
    }
    let mut out = Vec::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once(":  ") {
            let tk = tr_text(k);
            let tv = match k {
                "Link speed (Receive/Transmit)" => {
                    if v == "Not connected" {
                        tr_text(v).into_owned()
                    } else if let Some((a, b)) = v.split_once('/') {
                        format!("{}/{}", tr_speed(a), tr_speed(b))
                    } else {
                        tr_speed(v)
                    }
                }
                "Link speed" => tr_speed(v),
                "Duplex" => tr_text(v).into_owned(),
                _ => v.to_string(),
            };
            out.push(format!("{tk}:  {tv}"));
        } else {
            out.push(tr_text(line).into_owned());
        }
    }
    out.join("\n")
}

fn tr_overview_text(raw: &str) -> String {
    if is_en() {
        return raw.to_string();
    }
    if raw == "No network adapters." {
        return tr_text(raw).into_owned();
    }
    let mut out = Vec::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once(":  ") {
            let tk = match k {
                "Name" => Cow::Borrowed(i18n::tr("Name")),
                "Kind" => Cow::Borrowed(i18n::tr("Kind")),
                "State" => Cow::Borrowed(i18n::tr("Status")),
                "Duration" => Cow::Borrowed(tr_tpl("Duration", "Тривалість")),
                _ => tr_text(k),
            };
            let tv = match k {
                "Kind" | "State" => tr_text(v).into_owned(),
                "Duration" => tr_duration(v),
                "Link speed (Receive/Transmit)" => {
                    if v == "Not connected" {
                        tr_text(v).into_owned()
                    } else if let Some((a, b)) = v.split_once('/') {
                        format!("{}/{}", tr_speed(a), tr_speed(b))
                    } else {
                        tr_speed(v)
                    }
                }
                "Link speed" => tr_speed(v),
                "Duplex" => tr_text(v).into_owned(),
                _ => v.to_string(),
            };
            out.push(format!("{tk}:  {tv}"));
        } else {
            out.push(line.to_string());
        }
    }
    out.join("\n")
}

fn tr_nav_label(key: &str, fallback: &'static str) -> &'static str {
    match key {
        "status" => i18n::tr("Status"),
        "ethernet" => i18n::tr("Ethernet"),
        "wifi" => i18n::tr("Wi-Fi"),
        "airplane" => i18n::tr("Airplane mode"),
        "hotspot" => i18n::tr("Mobile hotspot"),
        "vpn" => i18n::tr("VPN"),
        "proxy" => i18n::tr("Proxy"),
        _ => i18n::tr(fallback),
    }
}

fn tr_detail_key<'a>(k: &'a str) -> Cow<'a, str> {
    if k.is_empty() {
        return Cow::Borrowed("");
    }
    let cat = i18n::tr_dyn(k);
    if cat.as_ref() != k {
        return cat;
    }
    Cow::Owned(tr_text(k).into_owned())
}

fn tr_detail_val<'a>(k: &str, v: &'a str) -> Cow<'a, str> {
    match k {
        "Description" | "DHCP enabled" => tr_text(v),
        _ => Cow::Borrowed(v),
    }
}

fn tr_prop_item(key: &str, en_label: &'static str, en_desc: &'static str) -> (&'static str, &'static str) {
    let _ = key;
    (i18n::tr(en_label), i18n::tr(en_desc))
}

#[allow(dead_code)]
fn _keep_unused_warnings_away() {}

pub fn render_and_clamp(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    render(surf, text, icons_cache, st, pal, scale);
    let prev = st.scroll_y;
    VScrollbar::clamp_to_optional(&mut st.scroll_y, st.vscroll.as_ref());
    if st.scroll_y != prev {
        render(surf, text, icons_cache, st, pal, scale);
    }
}

pub fn render(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    st.hits.clear();
    st.menubar_rects.clear();
    st.scroll_track = Rect::default();
    st.scroll_thumb = None;
    st.vscroll = None;

    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if w <= 0 || h <= 0 {
        return;
    }

    match st.view.clone() {
        ViewMode::Main { page } => render_main(surf, text, icons_cache, st, pal, scale, &page),
        ViewMode::Adapters => render_adapters(surf, text, icons_cache, st, pal, scale),
        ViewMode::StatusDialog { iface } => {
            render_status_dialog(surf, text, icons_cache, st, pal, scale, &iface)
        }
        ViewMode::DetailsDialog { iface } => {
            render_details_dialog(surf, text, st, pal, scale, &iface)
        }
        ViewMode::PropertiesDialog { profile_path } => {
            render_properties_dialog(surf, text, icons_cache, st, pal, scale, &profile_path)
        }
        ViewMode::IpDialog { profile_path, fam } => {
            render_ip_dialog(surf, text, st, pal, scale, &profile_path, fam)
        }
        ViewMode::AdvancedIpDialog { profile_path, fam } => {
            render_advanced_ip_dialog(surf, text, st, pal, scale, &profile_path, fam)
        }
        ViewMode::KnownNetworksDialog => {
            render_known_networks_dialog(surf, text, st, pal, scale)
        }
        ViewMode::RegDomainDialog => render_regdomain_dialog(surf, text, st, pal, scale),
        ViewMode::ConfigureDialog { profile_path } => {
            render_configure_dialog(surf, text, st, pal, scale, &profile_path)
        }
        ViewMode::DiagnoseDialog { iface } => {
            render_diagnose_dialog(surf, text, icons_cache, st, pal, scale, &iface)
        }
        ViewMode::ResetDialog => render_reset_dialog(surf, text, icons_cache, st, pal, scale),
        ViewMode::OverviewDialog => render_overview_dialog(surf, text, st, pal, scale),
        ViewMode::KeepDialog => render_keep_dialog(surf, text, st, pal, scale),
    }
}

fn push_hit(st: &mut UiState, rect: Rect, action: HitAction, cursor: CursorKind) {
    st.hits.push(HitZone {
        rect,
        action,
        cursor,
    });
}

fn push_hit_clipped(
    st: &mut UiState,
    rect: Rect,
    clip_top: i32,
    clip_bot: i32,
    action: HitAction,
    cursor: CursorKind,
) {
    let y0 = rect.y.max(clip_top);
    let y1 = (rect.y + rect.h).min(clip_bot);
    if y1 > y0 && rect.w > 0 {
        st.hits.push(HitZone {
            rect: Rect::new(rect.x, y0, rect.w, y1 - y0),
            action,
            cursor,
        });
    }
}

fn is_hovered(st: &UiState, rect: Rect) -> bool {
    rect.contains(st.mouse_x, st.mouse_y)
}

fn is_hovered_clipped(st: &UiState, rect: Rect, clip_top: i32, clip_bot: i32) -> bool {
    let y0 = rect.y.max(clip_top);
    let y1 = (rect.y + rect.h).min(clip_bot);
    y1 > y0 && Rect::new(rect.x, y0, rect.w, y1 - y0).contains(st.mouse_x, st.mouse_y)
}

fn draw_banner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: (i32, i32, i32),
    msg: &str,
    pal: &NetPalette,
    scale: f32,
) -> i32 {
    let (x, y, w) = rect;
    if msg.is_empty() {
        return 0;
    }
    let pad_x = sc(14.0, scale);
    let pad_y = sc(8.0, scale);
    let text_h =
        draw::measure_wrapped_height(text, msg, w - 2 * pad_x, 11.8, scale, FontRole::UiRegular);
    let bh = text_h + 2 * pad_y;
    surf.fill_rect(x, y, w, bh, pal.yellow_bg);
    let line_t = sc(1.0, scale).max(1);
    surf.fill_rect(x, y + bh - line_t, w, line_t, pal.yellow_line);
    draw::draw_wrapped_text(
        surf,
        text,
        x + pad_x,
        y + pad_y,
        w - 2 * pad_x,
        y,
        y + bh,
        msg,
        11.8,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    bh
}

fn banner_message(st: &UiState) -> String {
    if !st.snap.running {
        let err = st.snap.error.as_deref().unwrap_or("");
        tr_tpl(
            "NetworkManager is not running: nothing can be shown or changed. ({0})",
            "NetworkManager не запущено: неможливо показати або змінити параметри. ({0})",
        )
        .replace("{0}", err)
    } else if let Some(ref g) = st.gate {
        tr_text(g).into_owned()
    } else {
        String::new()
    }
}

fn pill_btn_width(text: &mut TextEngine, label: &str, min_lpx: f32, scale: f32) -> i32 {
    let w = text
        .layout_line(label, 12.0, scale, FontRole::UiBold)
        .width_phys
        + sc(28.0, scale);
    w.max(sc(min_lpx, scale))
}

#[allow(clippy::too_many_arguments)]
fn draw_page_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    clip_top: i32,
    clip_bot: i32,
    title: &str,
    subtitle: &str,
    scale: f32,
    pal: &NetPalette,
) -> i32 {
    let lay = text.layout_line(title, 22.0, scale, FontRole::UiBold);
    draw::draw_text_clipped(
        surf,
        text,
        x,
        y + lay.ascent_phys,
        x + max_w,
        clip_top,
        clip_bot,
        title,
        22.0,
        scale,
        FontRole::UiBold,
        pal.page_text,
    );
    let mut cy = y + lay.line_height_phys;
    if !subtitle.is_empty() {
        cy += sc(2.0, scale);
        cy = draw::draw_wrapped_text(
            surf,
            text,
            x,
            cy,
            max_w,
            clip_top,
            clip_bot,
            subtitle,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
    cy + sc(14.0, scale)
}

#[allow(clippy::too_many_arguments)]
fn draw_section_title(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    clip_top: i32,
    clip_bot: i32,
    title: &str,
    scale: f32,
    pal: &NetPalette,
) -> i32 {
    let lay = text.layout_line(title, 14.2, scale, FontRole::UiBold);
    draw::draw_text_clipped(
        surf,
        text,
        x,
        y + lay.ascent_phys,
        x + max_w,
        clip_top,
        clip_bot,
        title,
        14.2,
        scale,
        FontRole::UiBold,
        pal.page_text,
    );
    y + lay.line_height_phys + sc(8.0, scale)
}

/// Interactive setting row inside an elevated `12 lpx` card with icon well, bold title,
/// muted description, rounded hover highlight, and right chevron `›`.
#[allow(clippy::too_many_arguments)]
fn draw_settings_row(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    card_x: i32,
    row_y: i32,
    card_w: i32,
    row_h: i32,
    clip_top: i32,
    clip_bot: i32,
    icon_slot: &str,
    icon_tint: Option<Rgb>,
    title: &str,
    desc: &str,
    enabled: bool,
    draw_sep_below: bool,
    action: HitAction,
) {
    let inset_x = sc(6.0, scale);
    let inset_y = sc(4.0, scale);
    let hit_r = Rect::new(
        card_x + inset_x,
        row_y + inset_y,
        (card_w - 2 * inset_x).max(20),
        (row_h - 2 * inset_y).max(20),
    );
    let hov = enabled && is_hovered_clipped(st, hit_r, clip_top, clip_bot);
    if hov {
        let rr = ModernTokens::radius_px(pal.tok.r_tile, hit_r.w, hit_r.h, scale);
        draw::fill_rounded_rect_clipped(
            surf,
            hit_r.x,
            hit_r.y,
            hit_r.w,
            hit_r.h,
            rr,
            clip_top,
            clip_bot,
            pal.tok.hover,
        );
    }

    // Icon well
    let well_sz = sc(34.0, scale);
    let well_x = card_x + sc(16.0, scale);
    let well_y = row_y + (row_h - well_sz) / 2;
    let well_r = ModernTokens::radius_px(8, well_sz, well_sz, scale);
    let well_bg = if hov {
        mix_rgb(pal.card2, pal.tok.hover, 0.35)
    } else {
        pal.card2
    };
    draw::fill_rounded_rect_clipped(
        surf, well_x, well_y, well_sz, well_sz, well_r, clip_top, clip_bot, well_bg,
    );
    let base_tint = icon_tint.unwrap_or(pal.accent);
    let ic_col = if enabled {
        ensure_visible_on_bg(base_tint, well_bg, 3.5)
    } else {
        pal.text_disabled
    };
    let ic_sz = sc(18.0, scale) as u32;
    if let Some(pix) = icons_cache.get(icon_slot, ic_sz, ic_col) {
        draw::blit_icon_clipped(
            surf,
            well_x + (well_sz - pix.w as i32) / 2,
            well_y + (well_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }

    let tx = well_x + well_sz + sc(12.0, scale);
    let chev_x = card_x + card_w - sc(20.0, scale);
    let max_tx = chev_x - sc(16.0, scale);
    let avail_w = (max_tx - tx).max(40);

    let title_col = if enabled {
        pal.text
    } else {
        pal.text_disabled
    };
    let desc_col = if enabled {
        pal.text_dim
    } else {
        pal.text_disabled
    };

    let t_elided = text.elide_right(title, avail_w, 12.6, scale, FontRole::UiBold);
    if desc.is_empty() {
        let base = text.optical_baseline_y(row_y, row_h, 12.6, scale, FontRole::UiBold);
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            base,
            max_tx,
            clip_top,
            clip_bot,
            &t_elided,
            12.6,
            scale,
            FontRole::UiBold,
            title_col,
        );
    } else {
        let t_lay = text.layout_line(&t_elided, 12.6, scale, FontRole::UiBold);
        let d_elided = text.elide_right(desc, avail_w, 11.4, scale, FontRole::UiRegular);
        let d_lay = text.layout_line(&d_elided, 11.4, scale, FontRole::UiRegular);
        let gap = sc(2.0, scale);
        let block_h = t_lay.line_height_phys + gap + d_lay.line_height_phys;
        let top_y = row_y + (row_h - block_h) / 2;
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + t_lay.ascent_phys,
            max_tx,
            clip_top,
            clip_bot,
            &t_elided,
            12.6,
            scale,
            FontRole::UiBold,
            title_col,
        );
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + t_lay.line_height_phys + gap + d_lay.ascent_phys,
            max_tx,
            clip_top,
            clip_bot,
            &d_elided,
            11.4,
            scale,
            FontRole::UiRegular,
            desc_col,
        );
    }

    draw::draw_chevron_right(
        surf,
        chev_x,
        row_y + row_h / 2,
        sc(13.0, scale),
        scale,
        clip_top,
        clip_bot,
        if enabled {
            if hov {
                pal.text
            } else {
                pal.text_dim
            }
        } else {
            pal.text_disabled
        },
    );

    if draw_sep_below {
        let sep_pad = sc(16.0, scale);
        draw::fill_rect_clipped(
            surf,
            Rect::new(
                card_x + sep_pad,
                row_y + row_h - sc(1.0, scale).max(1),
                card_w - 2 * sep_pad,
                sc(1.0, scale).max(1),
            ),
            clip_top,
            clip_bot,
            pal.border,
        );
    }

    if enabled {
        push_hit_clipped(st, hit_r, clip_top, clip_bot, action, CursorKind::Pointer);
    }
}

fn render_main(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    page: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.page);

    // 1. Sleek Left Navigation Sidebar (#0c0e13 dark / #eff1f6 light)
    // Expand dynamically if translated sidebar items need more width, capped cleanly
    let header_txt = i18n::tr("Network & Internet");
    let sub_txt = i18n::tr("Connections & adapters");
    let head_lay = text.layout_line(header_txt, 15.2, scale, FontRole::UiBold);
    let sub_lay = text.layout_line(sub_txt, 11.0, scale, FontRole::UiRegular);
    let mut need_nav_w = sc(228.0, scale)
        .max(head_lay.width_phys + sc(28.0, scale))
        .max(sub_lay.width_phys + sc(28.0, scale));
    for &(key, label, _) in K::NAV_PAGES {
        let lbl = tr_nav_label(key, label);
        let nw = text.layout_line(lbl, 12.4, scale, FontRole::UiBold).width_phys;
        need_nav_w = need_nav_w.max(sc(49.0, scale) + nw + sc(18.0, scale));
    }
    let nav_w = need_nav_w.min((w * 2 / 5).max(sc(228.0, scale))).min(w / 2);
    let line_t = sc(1.0, scale).max(1);
    surf.fill_rect(0, 0, nav_w, h, pal.nav);
    surf.fill_rect(nav_w - line_t, 0, line_t, h, pal.border);

    // Bold header ("Network & Internet") + subtle subtitle ("Connections & adapters")
    let pad_x = sc(8.0, scale);
    let header_x = sc(16.0, scale);
    let head_y = sc(18.0, scale);
    surf.draw_text(
        text,
        header_x,
        head_y + head_lay.ascent_phys,
        nav_w - sc(12.0, scale),
        header_txt,
        15.2,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    let sub_y = head_y + head_lay.line_height_phys + sc(1.0, scale);
    surf.draw_text(
        text,
        header_x,
        sub_y + sub_lay.ascent_phys,
        nav_w - sc(12.0, scale),
        sub_txt,
        11.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Symmetric 8 lpx horizontal inset, 10 lpx (r_tile) rounded nav rows, 4 lpx inset vertical accent bar
    let row_h = sc(36.0, scale);
    let row_gap = sc(4.0, scale);
    let row_w = (nav_w - line_t - 2 * pad_x).max(40);
    let tile_r = ModernTokens::radius_px(pal.tok.r_tile, row_w, row_h, scale);
    let bar_w = sc(pal.tok.accent_bar_w as f32, scale).max(3);
    let ic_sz = sc(17.0, scale) as u32;
    let mut ny = sub_y + sub_lay.line_height_phys + sc(16.0, scale);

    for &(key, label, slot) in K::NAV_PAGES {
        let label = tr_nav_label(key, label);
        let r = Rect::new(pad_x, ny, row_w, row_h);
        let selected = key == page;
        let hovered = is_hovered(st, r);

        if selected {
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, tile_r, 0, h, pal.nav_sel);
            let bar_h = (row_h - sc(14.0, scale)).max(sc(12.0, scale));
            let bar_x = r.x + sc(4.0, scale);
            let bar_y = r.y + (row_h - bar_h) / 2;
            draw::fill_rounded_rect_clipped(
                surf,
                bar_x,
                bar_y,
                bar_w,
                bar_h,
                bar_w / 2,
                0,
                h,
                pal.nav_bar,
            );
        } else if hovered {
            draw::fill_rounded_rect_clipped(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                tile_r,
                0,
                h,
                pal.tok.hover,
            );
        }

        let ic_col = if selected {
            pal.nav_icon_active
        } else if hovered {
            pal.text
        } else {
            pal.text_dim
        };
        if let Some(pix) = icons_cache.get(slot, ic_sz, ic_col) {
            let ix = r.x + sc(15.0, scale);
            let iy = r.y + (row_h - pix.h as i32) / 2;
            surf.blit_icon(ix, iy, pix);
        }

        let role = if selected {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tcol = if selected || hovered {
            pal.text
        } else {
            pal.text_dim
        };
        let baseline = text.optical_baseline_y(r.y, row_h, 12.4, scale, role);
        surf.draw_text(
            text,
            r.x + sc(41.0, scale),
            baseline,
            r.x + r.w - sc(8.0, scale),
            label,
            12.4,
            scale,
            role,
            tcol,
        );
        push_hit(st, r, HitAction::NavPage(key.to_string()), CursorKind::Pointer);
        ny += row_h + row_gap;
    }

    // Sidebar bottom status footer (live link pill if vertical room permits)
    let foot_h = sc(60.0, scale);
    if h - foot_h > ny + sc(12.0, scale) {
        let foot_y = h - foot_h;
        surf.fill_rect(pad_x + sc(4.0, scale), foot_y, row_w - sc(8.0, scale), line_t, pal.border);
        let primary = model::primary_device(&st.snap);
        let ap_on = st.snap.running && actions::airplane_on(&st.snap);
        let (lbl, bg, bdr, fg, dot) = if !st.snap.running {
            (
                i18n::tr("Service stopped"),
                pal.red_bg,
                pal.red_line,
                ensure_visible_on_bg(pal.red, pal.red_bg, 4.5),
                pal.red,
            )
        } else if primary.is_some() && st.snap.connectivity == K::CONN_FULL {
            (
                i18n::tr("Internet"),
                pal.green_bg,
                pal.green_line,
                ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
                pal.green,
            )
        } else if primary.is_some() {
            (
                i18n::tr("Limited"),
                pal.yellow_bg,
                pal.yellow_line,
                ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                pal.yellow,
            )
        } else if ap_on {
            (
                i18n::tr("Airplane mode"),
                pal.yellow_bg,
                pal.yellow_line,
                ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                pal.yellow,
            )
        } else {
            (i18n::tr("Offline"), pal.card2, pal.border, pal.text_dim, pal.text_dim)
        };
        let pw = draw::measure_status_pill_w(text, lbl, true, scale).min(row_w - sc(8.0, scale));
        let ph = sc(24.0, scale);
        let pr = Rect::new(pad_x + sc(6.0, scale), foot_y + sc(11.0, scale), pw, ph);
        draw::draw_status_pill(surf, text, pr, lbl, bg, bdr, fg, Some(dot), scale, 0, h);
        let foot_sub = primary
            .map(|d| tr_text(&model::display_conn_name(d)).into_owned())
            .unwrap_or_else(|| i18n::tr("No active adapter").to_string());
        let f_elided = text.elide_right(&foot_sub, row_w - sc(16.0, scale), 10.8, scale, FontRole::UiRegular);
        let f_lay = text.layout_line(&f_elided, 10.8, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad_x + sc(8.0, scale),
            pr.y + pr.h + sc(5.0, scale) + f_lay.ascent_phys,
            nav_w - sc(12.0, scale),
            &f_elided,
            10.8,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    // 2. Right page content area (scrollable)
    let page_x = nav_w;
    let page_w = (w - nav_w).max(1);
    let bmsg = banner_message(st);
    let top_y = draw_banner(surf, text, (page_x, 0, page_w), &bmsg, pal, scale);

    let sb_w = sc(12.0, scale);
    let pad_content_x = sc(26.0, scale);
    let content_x = page_x + pad_content_x;
    let content_w = (page_w - 2 * pad_content_x - sb_w).max(sc(260.0, scale));
    let clip_top = top_y;
    let clip_bot = h;
    st.viewport_h = (h - top_y).max(1);

    let y_start = top_y + sc(20.0, scale) - st.scroll_y;
    let y_end = match page {
        "status" => render_page_status(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "ethernet" => render_page_ethernet(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "wifi" => render_page_wifi(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "airplane" => render_page_airplane(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "hotspot" => render_page_hotspot(
            surf, text, st, pal, scale, content_x, y_start, content_w, clip_top, clip_bot,
        ),
        "vpn" => render_page_vpn(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
        "proxy" => render_page_proxy(
            surf, text, st, pal, scale, content_x, y_start, content_w, clip_top, clip_bot,
        ),
        _ => render_page_status(
            surf, text, icons_cache, st, pal, scale, content_x, y_start, content_w, clip_top,
            clip_bot,
        ),
    };

    st.content_h = (y_end - y_start) + sc(42.0, scale);
    let max_scroll = (st.content_h - st.viewport_h).max(0);
    if st.scroll_y > max_scroll {
        st.scroll_y = max_scroll;
    }

    let sb_rect = Rect::new(w - sb_w, top_y, sb_w, st.viewport_h);
    let sb_hov = st.scroll_dragging || is_hovered(st, sb_rect);
    if let Some(sb) = draw::draw_scrollbar(
        surf,
        sb_rect.x,
        sb_rect.y,
        sb_rect.w,
        sb_rect.h,
        st.content_h,
        st.scroll_y,
        sb_hov,
        scale,
        pal,
    ) {
        st.scroll_track = sb_rect;
        st.scroll_thumb = Some(Rect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h));
        st.vscroll = Some(sb);
    }

    // Optional floating toast pill at bottom-right
    if !st.toast_msg.is_empty() {
        let toast_tr = tr_text(&st.toast_msg);
        let lay = text.layout_line(&toast_tr, 11.5, scale, FontRole::UiBold);
        let tw = (lay.width_phys + sc(26.0, scale)).min(page_w - sc(32.0, scale));
        let th = sc(30.0, scale);
        let tx = w - tw - sc(18.0, scale);
        let ty = h - th - sc(14.0, scale);
        let r = ModernTokens::radius_px(999, tw, th, scale);
        draw::fill_rounded_rect_clipped(surf, tx, ty, tw, th, r, 0, h, pal.card);
        draw::stroke_rounded_rect_clipped(
            surf,
            tx,
            ty,
            tw,
            th,
            r,
            sc(1.0, scale).max(1),
            0,
            h,
            pal.accent,
        );
        let t_elided = text.elide_right(&toast_tr, tw - sc(23.0, scale), 11.5, scale, FontRole::UiBold);
        let toast_base = text.optical_baseline_y(ty, th, 11.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            tx + sc(13.0, scale),
            toast_base,
            tx + tw - sc(10.0, scale),
            &t_elided,
            11.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_usb_tethering_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let tether_devs: Vec<model::Device> = model::usb_tether_devices(&st.snap)
        .into_iter()
        .cloned()
        .collect();
    let has_ipheth = tether_devs.iter().any(|d| {
        d.usb_tether
            .as_ref()
            .is_some_and(|u| u.kind == linkinfo::UsbTetherKind::IPhone)
    });
    let show_unpaired_iphone = st.snap.usb_iphone_present && !has_ipheth;
    if tether_devs.is_empty() && !show_unpaired_iphone {
        return y;
    }

    let sec_title = tr_text("USB Tethering (iPhone & Android)").into_owned();
    y = draw_section_title(surf, text, x, y, w, clip_top, clip_bot, &sec_title, scale, pal);

    let pad = sc(16.0, scale);
    let well_sz = sc(40.0, scale);
    let well_gap = sc(14.0, scale);
    let btn_h = sc(30.0, scale);
    let pill_h = sc(22.0, scale);
    let ro = st.gate.is_some();
    let tx = x + pad + well_sz + well_gap;
    let text_col_w = (x + w - pad - tx).max(120);

    for d in &tether_devs {
        let Some(ref ut) = d.usb_tether else {
            continue;
        };
        let is_iphone = ut.kind == linkinfo::UsbTetherKind::IPhone;
        let connected = d.state == K::ACTIVATED;
        let connecting = K::is_activating(d.state);

        let headline_en = match (is_iphone, connected, connecting) {
            (true, true, _) => "iPhone USB Tethering — Connected",
            (false, true, _) => "Android USB Tethering — Connected",
            (true, false, true) => "iPhone USB Tethering — Connecting…",
            (false, false, true) => "Android USB Tethering — Connecting…",
            (true, false, false) => "iPhone USB Tethering — Disconnected",
            (false, false, false) => "Android USB Tethering — Disconnected",
        };
        let headline = tr_text(headline_en).into_owned();

        let pill_lbl = tr_text("Cellular · Metered").into_owned();
        let pill_w = draw::measure_status_pill_w(text, &pill_lbl, false, scale)
            .min((text_col_w / 2).max(sc(96.0, scale)));
        let head_max_w = (text_col_w - pill_w - sc(10.0, scale)).max(80);
        let head_h = draw::measure_wrapped_height(
            text,
            &headline,
            head_max_w,
            13.4,
            scale,
            FontRole::UiBold,
        );

        let mut meta_parts = vec![d.iface.clone()];
        let ip = model::device_ip(d);
        if !ip.is_empty() {
            meta_parts.push(ip);
        }
        if !ut.product.is_empty() {
            meta_parts.push(ut.product.clone());
        }
        let meta_txt = meta_parts.join("  ·  ");
        let meta_h = draw::measure_wrapped_height(
            text,
            &meta_txt,
            text_col_w,
            11.4,
            scale,
            FontRole::UiRegular,
        );

        let desc_en = if connected {
            "Using phone cellular data (takes priority over Wi-Fi)"
        } else if is_iphone {
            "Turn on Personal Hotspot on your iPhone to connect."
        } else {
            "Ready to share your phone's cellular connection over USB."
        };
        let desc = tr_text(desc_en).into_owned();
        let desc_h = draw::measure_wrapped_height(
            text,
            &desc,
            text_col_w,
            11.8,
            scale,
            FontRole::UiRegular,
        );

        let card_h = (pad
            + head_h.max(pill_h)
            + sc(4.0, scale)
            + meta_h
            + sc(5.0, scale)
            + desc_h
            + sc(10.0, scale)
            + btn_h
            + pad)
            .max(pad * 2 + well_sz);

        let card_r = Rect::new(x, y, w, card_h);
        draw::draw_card_clipped(surf, card_r, clip_top, clip_bot, scale, &pal.tok);

        // Icon well
        let well_x = x + pad;
        let well_y = y + pad;
        let well_r = ModernTokens::radius_px(10, well_sz, well_sz, scale);
        let well_bg = if connected { pal.green_bg } else { pal.card2 };
        draw::fill_rounded_rect_clipped(
            surf, well_x, well_y, well_sz, well_sz, well_r, clip_top, clip_bot, well_bg,
        );
        let ic_col = if connected {
            ensure_visible_on_bg(pal.green, well_bg, 3.5)
        } else {
            pal.text_dim
        };
        let slot = icons::adapter_slot(d, None);
        if let Some(pix) = icons_cache.get(slot, sc(22.0, scale) as u32, ic_col) {
            draw::blit_icon_clipped(
                surf,
                well_x + (well_sz - pix.w as i32) / 2,
                well_y + (well_sz - pix.h as i32) / 2,
                clip_top,
                clip_bot,
                pix,
            );
        }

        // Top-right "Cellular · Metered" pill
        let pr = Rect::new(x + w - pad - pill_w, y + pad, pill_w, pill_h);
        draw::draw_status_pill(
            surf,
            text,
            pr,
            &pill_lbl,
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            None,
            scale,
            clip_top,
            clip_bot,
        );

        let mut cy = y + pad;
        let after_head = draw::draw_wrapped_text(
            surf,
            text,
            tx,
            cy,
            head_max_w,
            clip_top,
            clip_bot,
            &headline,
            13.4,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        cy = after_head.max(y + pad + pill_h) + sc(4.0, scale);
        cy = draw::draw_wrapped_text(
            surf,
            text,
            tx,
            cy,
            text_col_w,
            clip_top,
            clip_bot,
            &meta_txt,
            11.4,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += sc(5.0, scale);
        cy = draw::draw_wrapped_text(
            surf,
            text,
            tx,
            cy,
            text_col_w,
            clip_top,
            clip_bot,
            &desc,
            11.8,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += sc(10.0, scale);

        let (btn_lbl, is_primary_btn, action) = if connected {
            (
                i18n::tr("Disconnect"),
                false,
                HitAction::UsbTetherDisconnect(d.iface.clone()),
            )
        } else {
            (
                i18n::tr("Connect"),
                true,
                HitAction::UsbTetherConnect(d.iface.clone()),
            )
        };
        let btn_w = pill_btn_width(text, btn_lbl, 112.0, scale);
        let btn_r = Rect::new(tx, cy, btn_w, btn_h);
        draw::draw_button(
            surf,
            text,
            btn_r,
            btn_lbl,
            !ro,
            is_hovered_clipped(st, btn_r, clip_top, clip_bot),
            is_primary_btn,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(st, btn_r, clip_top, clip_bot, action, CursorKind::Pointer);
        }

        y += card_h + sc(12.0, scale);
    }

    if show_unpaired_iphone {
        let headline = tr_text("iPhone USB Tethering").into_owned();
        let pill_lbl = tr_text("USB Detected").into_owned();
        let pill_w = draw::measure_status_pill_w(text, &pill_lbl, true, scale)
            .min((text_col_w / 2).max(sc(96.0, scale)));
        let head_max_w = (text_col_w - pill_w - sc(10.0, scale)).max(80);
        let head_h = draw::measure_wrapped_height(
            text,
            &headline,
            head_max_w,
            13.4,
            scale,
            FontRole::UiBold,
        );
        let desc = tr_text(
            "iPhone plugged in via USB — tap Trust on your iPhone and turn on Personal Hotspot.",
        )
        .into_owned();
        let desc_h = draw::measure_wrapped_height(
            text,
            &desc,
            text_col_w,
            11.8,
            scale,
            FontRole::UiRegular,
        );
        let card_h = (pad
            + head_h.max(pill_h)
            + sc(6.0, scale)
            + desc_h
            + sc(10.0, scale)
            + btn_h
            + pad)
            .max(pad * 2 + well_sz);

        let card_r = Rect::new(x, y, w, card_h);
        draw::draw_card_clipped(surf, card_r, clip_top, clip_bot, scale, &pal.tok);

        let well_x = x + pad;
        let well_y = y + pad;
        let well_r = ModernTokens::radius_px(10, well_sz, well_sz, scale);
        draw::fill_rounded_rect_clipped(
            surf,
            well_x,
            well_y,
            well_sz,
            well_sz,
            well_r,
            clip_top,
            clip_bot,
            pal.yellow_bg,
        );
        let ic_col = ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 3.5);
        if let Some(pix) =
            icons_cache.get("network.adapter-usb-tether", sc(22.0, scale) as u32, ic_col)
        {
            draw::blit_icon_clipped(
                surf,
                well_x + (well_sz - pix.w as i32) / 2,
                well_y + (well_sz - pix.h as i32) / 2,
                clip_top,
                clip_bot,
                pix,
            );
        }

        let pr = Rect::new(x + w - pad - pill_w, y + pad, pill_w, pill_h);
        draw::draw_status_pill(
            surf,
            text,
            pr,
            &pill_lbl,
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            Some(pal.yellow),
            scale,
            clip_top,
            clip_bot,
        );

        let mut cy = y + pad;
        let after_head = draw::draw_wrapped_text(
            surf,
            text,
            tx,
            cy,
            head_max_w,
            clip_top,
            clip_bot,
            &headline,
            13.4,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        cy = after_head.max(y + pad + pill_h) + sc(6.0, scale);
        cy = draw::draw_wrapped_text(
            surf,
            text,
            tx,
            cy,
            text_col_w,
            clip_top,
            clip_bot,
            &desc,
            11.8,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += sc(10.0, scale);

        let trust_lbl = tr_text("Trust iPhone").into_owned();
        let trust_w = pill_btn_width(text, &trust_lbl, 124.0, scale);
        let trust_r = Rect::new(tx, cy, trust_w, btn_h);
        draw::draw_button(
            surf,
            text,
            trust_r,
            &trust_lbl,
            !ro,
            is_hovered_clipped(st, trust_r, clip_top, clip_bot),
            true,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(
                st,
                trust_r,
                clip_top,
                clip_bot,
                HitAction::UsbTrustIPhone,
                CursorKind::Pointer,
            );
        }

        y += card_h + sc(12.0, scale);
    }

    y + sc(4.0, scale)
}

#[allow(clippy::too_many_arguments)]
fn render_page_status(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Status"),
        i18n::tr("Overview of your active connection and network tools"),
        scale,
        pal,
    );

    let primary = model::primary_device(&st.snap).cloned();
    let inet = st.snap.running && st.snap.connectivity == K::CONN_FULL && primary.is_some();
    let ap_on = st.snap.running && actions::airplane_on(&st.snap);

    let (state_txt, sub_txt, pill_lbl, pill_bg, pill_bdr, pill_fg, pill_dot) = if !st.snap.running {
        (
            i18n::tr("NetworkManager is not running"),
            i18n::tr("The network service of this computer is stopped, so nothing can be shown or changed."),
            i18n::tr("Service Stopped"),
            pal.red_bg,
            pal.red_line,
            ensure_visible_on_bg(pal.red, pal.red_bg, 4.5),
            pal.red,
        )
    } else if primary.is_none() && ap_on {
        (
            i18n::tr("Airplane mode is on"),
            i18n::tr("All wireless radios are turned off. Turn off airplane mode or plug in an Ethernet cable."),
            i18n::tr("Airplane Mode"),
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            pal.yellow,
        )
    } else if primary.is_none() {
        (
            i18n::tr("You're not connected"),
            i18n::tr("No network connection is in use. Plug in a cable or pick a Wi-Fi network."),
            i18n::tr("Offline"),
            pal.card2,
            pal.border_strong,
            pal.text_dim,
            pal.text_dim,
        )
    } else if st.snap.connectivity == K::CONN_FULL {
        (
            i18n::tr("You're connected to the Internet"),
            i18n::tr("If you have a limited data plan, you can make this network a metered connection or change other properties."),
            i18n::tr("Connected"),
            pal.green_bg,
            pal.green_line,
            ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
            pal.green,
        )
    } else if st.snap.connectivity == K::CONN_UNKNOWN {
        (
            i18n::tr("You're connected"),
            i18n::tr("If you have a limited data plan, you can make this network a metered connection or change other properties."),
            i18n::tr("Connected"),
            pal.green_bg,
            pal.green_line,
            ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
            pal.green,
        )
    } else if st.snap.connectivity == K::CONN_PORTAL {
        (
            i18n::tr("Sign in to this network"),
            i18n::tr("A sign-in page stands between this network and the Internet: open a web browser."),
            i18n::tr("Sign-in Required"),
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            pal.yellow,
        )
    } else {
        (
            i18n::tr("No Internet access"),
            i18n::tr("This computer is on a network, but the Internet does not answer through it."),
            i18n::tr("No Internet"),
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            pal.yellow,
        )
    };

    // Pre-measure Elevated Hero Connectivity Card height
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let diag_h = sc(62.0, scale);
    let big_lay = text.layout_line(state_txt, 16.0, scale, FontRole::UiBold);
    let sub_h =
        draw::measure_wrapped_height(text, sub_txt, inner_w, 12.0, scale, FontRole::UiRegular);
    let strip_h = if primary.is_some() { sc(54.0, scale) } else { 0 };
    let btn_h = sc(30.0, scale);
    let actions_h = if primary.is_some() {
        sc(12.0, scale) + btn_h
    } else {
        0
    };
    let hero_h = pad
        + diag_h
        + sc(10.0, scale)
        + big_lay.line_height_phys
        + sc(4.0, scale)
        + sub_h
        + if primary.is_some() {
            sc(12.0, scale) + strip_h + actions_h
        } else {
            0
        }
        + pad;

    let hero_r = Rect::new(x, y, w, hero_h);
    draw::draw_card_clipped(surf, hero_r, clip_top, clip_bot, scale, &pal.tok);

    // Top-right Status Pill inside Hero Card
    let pill_w = draw::measure_status_pill_w(text, pill_lbl, true, scale);
    let pill_h = sc(26.0, scale);
    let pill_r = Rect::new(hero_r.x + hero_r.w - pad - pill_w, hero_r.y + pad, pill_w, pill_h);
    draw::draw_status_pill(
        surf,
        text,
        pill_r,
        pill_lbl,
        pill_bg,
        pill_bdr,
        pill_fg,
        Some(pill_dot),
        scale,
        clip_top,
        clip_bot,
    );

    // Diagram: This PC — Adapter — Internet with glowing green/accent connection lines
    let mut hy = hero_r.y + pad;
    let node_sz = sc(44.0, scale);
    let mid_node_sz = sc(40.0, scale);
    let line_w = sc(44.0, scale);
    let line_gap = sc(6.0, scale);
    let node_cy = hy + node_sz / 2;
    let tile_r = ModernTokens::radius_px(10, node_sz, node_sz, scale);
    let bw = sc(1.0, scale).max(1);

    let line1_active = primary.is_some();
    let line1_col = if inet {
        pal.green
    } else if line1_active {
        pal.accent
    } else {
        pal.border_strong
    };
    let line2_active = inet;
    let line2_col = if inet {
        pal.green
    } else if primary.is_some() && st.snap.connectivity != K::CONN_FULL {
        pal.yellow
    } else {
        pal.border_strong
    };

    // Node 1: This PC
    let pc_x = x + pad;
    draw::fill_rounded_rect_clipped(
        surf, pc_x, hy, node_sz, node_sz, tile_r, clip_top, clip_bot, pal.card2,
    );
    draw::stroke_rounded_rect_clipped(
        surf, pc_x, hy, node_sz, node_sz, tile_r, bw, clip_top, clip_bot, pal.border,
    );
    if let Some(pix) = icons_cache.get("network.status-pc", sc(24.0, scale) as u32, pal.text) {
        draw::blit_icon_clipped(
            surf,
            pc_x + (node_sz - pix.w as i32) / 2,
            hy + (node_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let lbl_y = hy + node_sz + sc(5.0, scale);
    let lbl_asc = text
        .layout_line("Ag", 10.5, scale, FontRole::UiRegular)
        .ascent_phys;
    let pc_lbl = i18n::tr("This PC");
    let pc_lbl_w = text
        .layout_line(pc_lbl, 10.5, scale, FontRole::UiRegular)
        .width_phys;
    draw::draw_text_clipped(
        surf,
        text,
        pc_x + (node_sz - pc_lbl_w) / 2,
        lbl_y + lbl_asc,
        pc_x + node_sz + sc(26.0, scale),
        clip_top,
        clip_bot,
        pc_lbl,
        10.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Line 1: PC -> Adapter
    let l1_x = pc_x + node_sz + line_gap;
    draw::draw_connection_line(
        surf,
        l1_x,
        node_cy,
        line_w,
        line1_active,
        line1_col,
        pal.card,
        scale,
        clip_top,
        clip_bot,
    );

    // Node 2: Adapter (or Airplane mode indicator when offline in Airplane mode)
    let show_ap_node = primary.is_none() && ap_on;
    let mid_x = l1_x + line_w + line_gap;
    let mid_y = hy + (node_sz - mid_node_sz) / 2;
    let mid_bg = if line1_active {
        mix_rgb(pal.card2, line1_col, if pal.light { 0.10 } else { 0.16 })
    } else if show_ap_node {
        pal.yellow_bg
    } else {
        pal.card2
    };
    let mid_bdr = if line1_active {
        mix_rgb(pal.border, line1_col, 0.55)
    } else if show_ap_node {
        pal.yellow_line
    } else {
        pal.border
    };
    let mid_r = ModernTokens::radius_px(10, mid_node_sz, mid_node_sz, scale);
    draw::fill_rounded_rect_clipped(
        surf, mid_x, mid_y, mid_node_sz, mid_node_sz, mid_r, clip_top, clip_bot, mid_bg,
    );
    draw::stroke_rounded_rect_clipped(
        surf, mid_x, mid_y, mid_node_sz, mid_node_sz, mid_r, bw, clip_top, clip_bot, mid_bdr,
    );
    let mid_slot = if show_ap_node {
        "network.nav-airplane".to_string()
    } else {
        icons::link_slot(
            if st.snap.running {
                primary.as_ref()
            } else {
                None
            },
            Some(st.snap.connectivity),
        )
    };
    let mid_ic_col = if line1_active {
        ensure_visible_on_bg(line1_col, mid_bg, 3.5)
    } else if show_ap_node {
        ensure_visible_on_bg(pal.yellow, mid_bg, 3.5)
    } else {
        pal.text_dim
    };
    if let Some(pix) = icons_cache.get(&mid_slot, sc(22.0, scale) as u32, mid_ic_col) {
        draw::blit_icon_clipped(
            surf,
            mid_x + (mid_node_sz - pix.w as i32) / 2,
            mid_y + (mid_node_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let mid_lbl = if show_ap_node {
        i18n::tr("Airplane mode").to_string()
    } else {
        primary
            .as_ref()
            .map(|d| {
                if let Some(ref ut) = d.usb_tether {
                    tr_text(ut.short_label()).into_owned()
                } else {
                    tr_text(&K::kind_word(&d.kind)).into_owned()
                }
            })
            .unwrap_or_else(|| i18n::tr("Adapter").to_string())
    };
    let mid_lbl_w = text
        .layout_line(&mid_lbl, 10.5, scale, FontRole::UiRegular)
        .width_phys;
    draw::draw_text_clipped(
        surf,
        text,
        mid_x + (mid_node_sz - mid_lbl_w) / 2,
        lbl_y + lbl_asc,
        mid_x + mid_node_sz + sc(32.0, scale),
        clip_top,
        clip_bot,
        &mid_lbl,
        10.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Line 2: Adapter -> Internet
    let l2_x = mid_x + mid_node_sz + line_gap;
    draw::draw_connection_line(
        surf,
        l2_x,
        node_cy,
        line_w,
        line2_active,
        line2_col,
        pal.card,
        scale,
        clip_top,
        clip_bot,
    );

    // Node 3: Internet
    let net_x = l2_x + line_w + line_gap;
    let net_bg = if inet {
        pal.green_bg
    } else if primary.is_some() && st.snap.connectivity != K::CONN_FULL {
        pal.yellow_bg
    } else {
        pal.card2
    };
    let net_bdr = if inet {
        pal.green_line
    } else if primary.is_some() && st.snap.connectivity != K::CONN_FULL {
        pal.yellow_line
    } else {
        pal.border
    };
    draw::fill_rounded_rect_clipped(
        surf, net_x, hy, node_sz, node_sz, tile_r, clip_top, clip_bot, net_bg,
    );
    draw::stroke_rounded_rect_clipped(
        surf, net_x, hy, node_sz, node_sz, tile_r, bw, clip_top, clip_bot, net_bdr,
    );
    let globe_slot = if inet {
        "network.status-internet"
    } else {
        "network.status-no-internet"
    };
    let globe_col = if inet {
        ensure_visible_on_bg(pal.green, net_bg, 3.5)
    } else if primary.is_some() {
        ensure_visible_on_bg(pal.yellow, net_bg, 3.5)
    } else {
        pal.text_dim
    };
    if let Some(pix) = icons_cache.get(globe_slot, sc(24.0, scale) as u32, globe_col) {
        draw::blit_icon_clipped(
            surf,
            net_x + (node_sz - pix.w as i32) / 2,
            hy + (node_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let net_lbl = i18n::tr("Internet");
    let net_lbl_w = text
        .layout_line(net_lbl, 10.5, scale, FontRole::UiRegular)
        .width_phys;
    draw::draw_text_clipped(
        surf,
        text,
        net_x + (node_sz - net_lbl_w) / 2,
        lbl_y + lbl_asc,
        net_x + node_sz + sc(26.0, scale),
        clip_top,
        clip_bot,
        net_lbl,
        10.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    hy += diag_h + sc(10.0, scale);

    // Headline + Subtitle inside Hero Card
    draw::draw_text_clipped(
        surf,
        text,
        x + pad,
        hy + big_lay.ascent_phys,
        x + w - pad,
        clip_top,
        clip_bot,
        state_txt,
        16.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    hy += big_lay.line_height_phys + sc(4.0, scale);
    hy = draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        hy,
        inner_w,
        clip_top,
        clip_bot,
        sub_txt,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    // Active connection info strip + full-pill primary/secondary buttons inside Hero Card
    if let Some(ref d) = primary {
        hy += sc(12.0, scale);
        let strip_r = Rect::new(x + pad, hy, inner_w, strip_h);
        let strip_hov = is_hovered_clipped(st, strip_r, clip_top, clip_bot);
        let s_bg = if strip_hov { pal.tok.hover } else { pal.card2 };
        let s_rad = ModernTokens::radius_px(pal.tok.r_tile, strip_r.w, strip_r.h, scale);
        draw::fill_rounded_rect_clipped(
            surf, strip_r.x, strip_r.y, strip_r.w, strip_r.h, s_rad, clip_top, clip_bot, s_bg,
        );
        draw::stroke_rounded_rect_clipped(
            surf,
            strip_r.x,
            strip_r.y,
            strip_r.w,
            strip_r.h,
            s_rad,
            bw,
            clip_top,
            clip_bot,
            pal.border,
        );

        let c_slot = icons::adapter_slot(d, Some(st.snap.connectivity));
        let ic_col = ensure_visible_on_bg(pal.accent, s_bg, 3.5);
        if let Some(pix) = icons_cache.get(c_slot, sc(24.0, scale) as u32, ic_col) {
            draw::blit_icon_clipped(
                surf,
                strip_r.x + sc(14.0, scale),
                strip_r.y + (strip_h - pix.h as i32) / 2,
                clip_top,
                clip_bot,
                pix,
            );
        }

        let tx = strip_r.x + sc(48.0, scale);
        let conn_name = tr_text(&model::display_conn_name(d)).into_owned();
        let is_tether = d.usb_tether.is_some();
        let kind_w = if is_tether {
            tr_text("Cellular · Metered").into_owned()
        } else {
            tr_text(&K::kind_word(&d.kind)).into_owned()
        };
        let kw = draw::measure_status_pill_w(text, &kind_w, false, scale);
        let name_lay = text.layout_line(&conn_name, 13.0, scale, FontRole::UiBold);
        let ty0 = strip_r.y + sc(9.0, scale);
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            ty0 + name_lay.ascent_phys,
            strip_r.x + strip_r.w - kw - sc(20.0, scale),
            clip_top,
            clip_bot,
            &conn_name,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );

        // Kind / Cellular · Metered badge vertically centered with connection name
        let kh = sc(20.0, scale);
        let kr = Rect::new(
            (tx + name_lay.width_phys + sc(10.0, scale)).min(strip_r.x + strip_r.w - kw - sc(12.0, scale)),
            ty0 + (name_lay.line_height_phys - kh) / 2,
            kw,
            kh,
        );
        let (k_bg, k_bdr, k_fg) = if is_tether {
            (
                pal.yellow_bg,
                pal.yellow_line,
                ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
            )
        } else {
            (
                pal.tok.accent_soft,
                mix_rgb(pal.border, pal.accent, 0.40),
                ensure_visible_on_bg(pal.accent, pal.tok.accent_soft, 3.5),
            )
        };
        draw::draw_status_pill(
            surf,
            text,
            kr,
            &kind_w,
            k_bg,
            k_bdr,
            k_fg,
            None,
            scale,
            clip_top,
            clip_bot,
        );

        // Metadata line: Speed · IP · Data used
        let mut meta = Vec::new();
        let sp = tr_speed(&model::speed_text(d.speed));
        if !sp.is_empty() {
            meta.push(sp);
        }
        let ip = model::local_ip(&st.snap);
        if !ip.is_empty() {
            meta.push(ip.clone());
        }
        let used = d.stats.rx_bytes.unwrap_or(0) + d.stats.tx_bytes.unwrap_or(0);
        let used_fmt = tr_bytes(&model::format_bytes(used));
        meta.push(tr_tpl("{0} used", "використано {0}").replace("{0}", &used_fmt));
        let meta_txt = meta.join("  ·  ");
        let meta_elided = text.elide_right(
            &meta_txt,
            strip_r.w - sc(64.0, scale),
            11.5,
            scale,
            FontRole::UiRegular,
        );
        let meta_lay = text.layout_line(&meta_elided, 11.5, scale, FontRole::UiRegular);
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            ty0 + name_lay.line_height_phys + sc(4.0, scale) + meta_lay.ascent_phys,
            strip_r.x + strip_r.w - sc(12.0, scale),
            clip_top,
            clip_bot,
            &meta_elided,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        if d.connection.is_some() {
            push_hit_clipped(
                st,
                strip_r,
                clip_top,
                clip_bot,
                HitAction::OpenPrimaryProps,
                CursorKind::Pointer,
            );
        }

        hy += strip_h + sc(12.0, scale);

        // Action Buttons (Full-pill 999 lpx): Properties (primary) + Copy local IP (secondary)
        let prop_lbl = i18n::tr("Properties");
        let p_w = pill_btn_width(text, prop_lbl, 104.0, scale);
        let p_rect = Rect::new(x + pad, hy, p_w, btn_h);
        draw::draw_button(
            surf,
            text,
            p_rect,
            prop_lbl,
            d.connection.is_some(),
            is_hovered_clipped(st, p_rect, clip_top, clip_bot),
            true,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if d.connection.is_some() {
            push_hit_clipped(
                st,
                p_rect,
                clip_top,
                clip_bot,
                HitAction::OpenPrimaryProps,
                CursorKind::Pointer,
            );
        }

        if !ip.is_empty() {
            let copy_ip_lbl = i18n::tr("Copy local IP");
            let c_w = pill_btn_width(text, copy_ip_lbl, 122.0, scale);
            let c_rect = Rect::new(p_rect.x + p_rect.w + sc(10.0, scale), hy, c_w, btn_h);
            draw::draw_button(
                surf,
                text,
                c_rect,
                copy_ip_lbl,
                true,
                is_hovered_clipped(st, c_rect, clip_top, clip_bot),
                false,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            push_hit_clipped(
                st,
                c_rect,
                clip_top,
                clip_bot,
                HitAction::CopyLocalIp,
                CursorKind::Pointer,
            );

            if !st.ip_copied_note.is_empty() {
                let copied_tr = tr_text(&st.ip_copied_note);
                let copied_base = text.optical_baseline_y(hy, btn_h, 11.5, scale, FontRole::UiBold);
                draw::draw_text_clipped(
                    surf,
                    text,
                    c_rect.x + c_rect.w + sc(12.0, scale),
                    copied_base,
                    x + w - pad,
                    clip_top,
                    clip_bot,
                    &copied_tr,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    ensure_visible_on_bg(pal.green, pal.card, 4.5),
                );
            }
        }
    }

    y += hero_h + sc(16.0, scale);

    // First-class USB Tethering (iPhone & Android) card when phone tether or USB iPhone detected
    y = draw_usb_tethering_card(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y,
        w,
        clip_top,
        clip_bot,
    );

    // Elevated "Change your network settings" Card with 4 interactive chevron rows
    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Change your network settings"),
        scale,
        pal,
    );

    let row_h = sc(54.0, scale);
    let settings_card = Rect::new(x, y, w, row_h * 4);
    draw::draw_card_clipped(surf, settings_card, clip_top, clip_bot, scale, &pal.tok);

    let nm_on = st.snap.running;
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.nav-ethernet",
        None,
        i18n::tr("Change adapter options"),
        i18n::tr("View network adapters and change connection settings."),
        true,
        true,
        HitAction::OpenAdapters,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y + row_h,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.tool-status",
        None,
        i18n::tr("View hardware and connection properties"),
        i18n::tr("Inspect IP addresses, MAC addresses, DNS servers, and driver info."),
        true,
        true,
        HitAction::OpenOverview,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y + row_h * 2,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.tool-diagnose",
        None,
        i18n::tr("Network troubleshooter"),
        i18n::tr("Find and explain network problems (checks only, nothing is changed)."),
        nm_on,
        true,
        HitAction::OpenDiagnosePrimary,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y + row_h * 3,
        w,
        row_h,
        clip_top,
        clip_bot,
        "network.warning",
        Some(pal.red),
        i18n::tr("Network reset"),
        i18n::tr("Delete every saved connection and start fresh (with a saved copy and a way back)."),
        nm_on,
        false,
        HitAction::OpenReset,
    );

    y + settings_card.h
}

#[allow(clippy::too_many_arguments)]
fn render_page_ethernet(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Ethernet"),
        i18n::tr("Wired adapters, metered status, and IP settings"),
        scale,
        pal,
    );

    let detail_dev = st
        .eth_detail_iface
        .as_deref()
        .and_then(|iface| model::find_device(&st.snap, iface))
        .cloned();

    let btn_h = sc(30.0, scale);
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);

    if let Some(d) = detail_dev {
        let back_lbl = i18n::tr("‹ All Ethernet adapters");
        let back_w = pill_btn_width(text, back_lbl, 168.0, scale);
        let back_r = Rect::new(x, y, back_w, sc(28.0, scale));
        draw::draw_button(
            surf,
            text,
            back_r,
            back_lbl,
            true,
            is_hovered_clipped(st, back_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(st, back_r, clip_top, clip_bot, HitAction::EthBack, CursorKind::Pointer);
        y += back_r.h + sc(14.0, scale);

        let prof_path = model::profile_for_device(&st.snap, &d);
        let prof = prof_path
            .as_deref()
            .and_then(|p| model::find_profile(&st.snap, p))
            .cloned();
        let title = if let Some(ref ut) = d.usb_tether {
            tr_text(ut.display_title()).into_owned()
        } else if !d.connection_id.is_empty() {
            d.connection_id.clone()
        } else if let Some(ref p) = prof {
            p.id.clone()
        } else {
            d.iface.clone()
        };
        if d.usb_tether.is_some() {
            let pill_lbl = tr_text("Cellular · Metered").into_owned();
            let pill_w = draw::measure_status_pill_w(text, &pill_lbl, false, scale);
            let pill_h = sc(22.0, scale);
            let title_max_w = (w - pill_w - sc(12.0, scale)).max(120);
            let next_y =
                draw_section_title(surf, text, x, y, title_max_w, clip_top, clip_bot, &title, scale, pal);
            let pr = Rect::new(x + w - pill_w, y, pill_w, pill_h);
            draw::draw_status_pill(
                surf,
                text,
                pr,
                &pill_lbl,
                pal.yellow_bg,
                pal.yellow_line,
                ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                None,
                scale,
                clip_top,
                clip_bot,
            );
            y = next_y;
        } else {
            y = draw_section_title(surf, text, x, y, w, clip_top, clip_bot, &title, scale, pal);
        }

        // Card 1: Metered connection
        let met_desc = i18n::tr("If you have a limited data plan and want more control over data usage, make this connection a metered network.");
        let met_desc_h =
            draw::measure_wrapped_height(text, met_desc, inner_w, 12.0, scale, FontRole::UiRegular);
        let met_card_h = pad + sc(24.0, scale) + met_desc_h + sc(10.0, scale) + sc(26.0, scale) + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, met_card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut cy = draw_section_title(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            i18n::tr("Metered connection"),
            scale,
            pal,
        );
        cy = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            cy,
            inner_w,
            clip_top,
            clip_bot,
            met_desc,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        cy += sc(10.0, scale);
        let ro = st.gate.is_some() || prof.is_none();
        let metered_on = prof
            .as_ref()
            .map(|p| matches!(p.metered, K::METERED_YES | K::METERED_GUESS_YES))
            .unwrap_or(false);
        let sw_r = draw::draw_switch(
            surf,
            text,
            x + pad,
            cy,
            metered_on,
            !ro,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(
                st,
                sw_r,
                clip_top,
                clip_bot,
                HitAction::EthToggleMetered(d.iface.clone()),
                CursorKind::Pointer,
            );
        }
        y += met_card_h + sc(14.0, scale);

        // Card 2: IP settings
        let ip_summary = if let Some(ref p) = prof {
            let (a4, d4) = ipconf::summary(&p.ipv4, 4);
            let (a6, _) = ipconf::summary(&p.ipv6, 6);
            let a4_t = tr_text(&a4);
            let d4_t = tr_text(&d4);
            let a6_t = tr_text(&a6);
            tr_tpl(
                "IPv4 assignment: {0}\nIPv4 DNS server assignment: {1}\nIPv6 assignment: {2}",
                "Призначення IPv4: {0}\nПризначення DNS-сервера IPv4: {1}\nПризначення IPv6: {2}",
            )
            .replace("{0}", &a4_t)
            .replace("{1}", &d4_t)
            .replace("{2}", &a6_t)
        } else {
            i18n::tr("No connection profile for this adapter.").to_string()
        };
        let ip_sum_h = draw::measure_wrapped_height(
            text,
            &ip_summary,
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let ip_card_h = pad + sc(24.0, scale) + ip_sum_h + sc(12.0, scale) + btn_h + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, ip_card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut iy = draw_section_title(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            i18n::tr("IP settings"),
            scale,
            pal,
        );
        iy = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            iy,
            inner_w,
            clip_top,
            clip_bot,
            &ip_summary,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        iy += sc(12.0, scale);
        let e4_lbl = i18n::tr("Edit IPv4…");
        let e6_lbl = i18n::tr("Edit IPv6…");
        let e4_w = pill_btn_width(text, e4_lbl, 104.0, scale);
        let e6_w = pill_btn_width(text, e6_lbl, 104.0, scale);
        let e4_r = Rect::new(x + pad, iy, e4_w, btn_h);
        let e6_r = Rect::new(e4_r.x + e4_r.w + sc(10.0, scale), iy, e6_w, btn_h);
        draw::draw_button(
            surf,
            text,
            e4_r,
            e4_lbl,
            prof.is_some(),
            is_hovered_clipped(st, e4_r, clip_top, clip_bot),
            true,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        draw::draw_button(
            surf,
            text,
            e6_r,
            e6_lbl,
            prof.is_some(),
            is_hovered_clipped(st, e6_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if let Some(ref pp) = prof_path {
            push_hit_clipped(
                st,
                e4_r,
                clip_top,
                clip_bot,
                HitAction::EthEditIp(pp.clone(), 4),
                CursorKind::Pointer,
            );
            push_hit_clipped(
                st,
                e6_r,
                clip_top,
                clip_bot,
                HitAction::EthEditIp(pp.clone(), 6),
                CursorKind::Pointer,
            );
        }
        y += ip_card_h + sc(14.0, scale);

        // Card 3: Adapter Properties
        let props_txt = tr_adapter_properties(&model::adapter_properties(&d));
        let props_h = draw::measure_wrapped_height(
            text,
            &props_txt,
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let copy_lbl = i18n::tr("Copy");
        let copy_w = pill_btn_width(text, copy_lbl, 84.0, scale);
        let ip = model::device_ip(&d);
        let copy_ip_lbl = if ip.is_empty() {
            i18n::tr("Copy local IP").to_string()
        } else {
            format!("{} ({ip})", i18n::tr("Copy local IP"))
        };
        let cip_w = pill_btn_width(text, &copy_ip_lbl, 118.0, scale);
        let adv_lbl = i18n::tr("Advanced properties…");
        let adv_w = pill_btn_width(text, adv_lbl, 156.0, scale);
        let btn_gap = sc(8.0, scale);
        let wrap_adv = copy_w + btn_gap + cip_w + btn_gap + adv_w > inner_w;
        let p_btns_h = if wrap_adv {
            btn_h * 2 + sc(8.0, scale)
        } else {
            btn_h
        };
        let p_card_h = pad + sc(24.0, scale) + props_h + sc(14.0, scale) + p_btns_h + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, p_card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut py = draw_section_title(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            i18n::tr("Properties"),
            scale,
            pal,
        );
        py = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            &props_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        py += sc(14.0, scale);

        let copy_r = Rect::new(x + pad, py, copy_w, btn_h);
        draw::draw_button(
            surf,
            text,
            copy_r,
            copy_lbl,
            true,
            is_hovered_clipped(st, copy_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(
            st,
            copy_r,
            clip_top,
            clip_bot,
            HitAction::EthCopyProps(d.iface.clone()),
            CursorKind::Pointer,
        );

        let cip_r = Rect::new(copy_r.x + copy_r.w + btn_gap, py, cip_w, btn_h);
        draw::draw_button(
            surf,
            text,
            cip_r,
            &copy_ip_lbl,
            !ip.is_empty(),
            is_hovered_clipped(st, cip_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ip.is_empty() {
            push_hit_clipped(
                st,
                cip_r,
                clip_top,
                clip_bot,
                HitAction::EthCopyIp(d.iface.clone()),
                CursorKind::Pointer,
            );
        }

        let adv_r = if wrap_adv {
            Rect::new(x + pad, py + btn_h + sc(8.0, scale), adv_w, btn_h)
        } else {
            Rect::new(cip_r.x + cip_r.w + btn_gap, py, adv_w, btn_h)
        };
        draw::draw_button(
            surf,
            text,
            adv_r,
            adv_lbl,
            prof.is_some(),
            is_hovered_clipped(st, adv_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if let Some(ref pp) = prof_path {
            push_hit_clipped(
                st,
                adv_r,
                clip_top,
                clip_bot,
                HitAction::EthAdvancedProps(pp.clone()),
                CursorKind::Pointer,
            );
        }
        return y + p_card_h;
    }

    // First-class USB Tethering (iPhone & Android) card when phone tether or USB iPhone detected
    y = draw_usb_tethering_card(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y,
        w,
        clip_top,
        clip_bot,
    );

    // List of Ethernet adapters as elevated 12 lpx cards
    let eths: Vec<_> = st
        .snap
        .devices
        .iter()
        .filter(|d| d.kind == "ethernet")
        .cloned()
        .collect();
    if eths.is_empty() {
        let empty_h = sc(68.0, scale);
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, empty_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            y + sc(22.0, scale),
            inner_w,
            clip_top,
            clip_bot,
            i18n::tr("No Ethernet adapter was found on this computer."),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        y += empty_h + sc(16.0, scale);
    } else {
        let card_h = sc(68.0, scale);
        let ic_sz = sc(24.0, scale) as u32;
        for d in &eths {
            let r = Rect::new(x, y, w, card_h);
            let hov = is_hovered_clipped(st, r, clip_top, clip_bot);
            if hov {
                draw::draw_card_tinted_clipped(
                    surf,
                    r,
                    pal.tok.hover,
                    pal.border_strong,
                    clip_top,
                    clip_bot,
                    scale,
                    &pal.tok,
                );
            } else {
                draw::draw_card_clipped(surf, r, clip_top, clip_bot, scale, &pal.tok);
            }

            let connected = d.state == K::ACTIVATED;
            let well_sz = sc(40.0, scale);
            let well_x = r.x + sc(14.0, scale);
            let well_y = r.y + (card_h - well_sz) / 2;
            let well_r = ModernTokens::radius_px(10, well_sz, well_sz, scale);
            let well_bg = if connected {
                pal.green_bg
            } else {
                pal.card2
            };
            draw::fill_rounded_rect_clipped(
                surf, well_x, well_y, well_sz, well_sz, well_r, clip_top, clip_bot, well_bg,
            );
            let slot = icons::adapter_slot(d, None);
            let ic_col = if connected {
                ensure_visible_on_bg(pal.green, well_bg, 3.5)
            } else {
                pal.text_dim
            };
            if let Some(pix) = icons_cache.get(slot, ic_sz, ic_col) {
                draw::blit_icon_clipped(
                    surf,
                    well_x + (well_sz - pix.w as i32) / 2,
                    well_y + (well_sz - pix.h as i32) / 2,
                    clip_top,
                    clip_bot,
                    pix,
                );
            }

            let name = tr_text(&model::tile_name(&st.snap, d)).into_owned();
            let sub = if connected {
                let sp = tr_speed(&model::speed_text(d.speed));
                let ip = model::device_ip(d);
                let mut parts = vec![i18n::tr("Connected").to_string()];
                if d.usb_tether.is_some() {
                    parts.push(d.iface.clone());
                } else if !sp.is_empty() {
                    parts.push(sp);
                }
                if !ip.is_empty() {
                    parts.push(ip);
                }
                parts.join("  ·  ")
            } else {
                format!("{}  ·  {}", tr_text(&model::device_state_text(d)), d.iface)
            };

            let tx = well_x + well_sz + sc(14.0, scale);
            let chev_x = r.x + r.w - sc(20.0, scale);
            let badge_lbl = if connected {
                i18n::tr("Connected")
            } else {
                i18n::tr("Disconnected")
            };
            let bw = draw::measure_status_pill_w(text, badge_lbl, true, scale);
            let bh = sc(24.0, scale);
            let br = Rect::new(chev_x - sc(18.0, scale) - bw, r.y + (card_h - bh) / 2, bw, bh);
            if connected {
                draw::draw_status_pill(
                    surf,
                    text,
                    br,
                    badge_lbl,
                    pal.green_bg,
                    pal.green_line,
                    ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
                    Some(pal.green),
                    scale,
                    clip_top,
                    clip_bot,
                );
            } else {
                draw::draw_status_pill(
                    surf,
                    text,
                    br,
                    badge_lbl,
                    pal.card2,
                    pal.border,
                    pal.text_dim,
                    Some(pal.text_dim),
                    scale,
                    clip_top,
                    clip_bot,
                );
            }

            let mut max_tx = br.x - sc(12.0, scale);
            if d.usb_tether.is_some() {
                let cell_lbl = tr_text("Cellular · Metered").into_owned();
                let cw = draw::measure_status_pill_w(text, &cell_lbl, false, scale);
                let cr_x = br.x - sc(8.0, scale) - cw;
                if cr_x > tx + sc(120.0, scale) {
                    let cr = Rect::new(cr_x, r.y + (card_h - bh) / 2, cw, bh);
                    draw::draw_status_pill(
                        surf,
                        text,
                        cr,
                        &cell_lbl,
                        pal.yellow_bg,
                        pal.yellow_line,
                        ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                        None,
                        scale,
                        clip_top,
                        clip_bot,
                    );
                    max_tx = cr.x - sc(12.0, scale);
                }
            }
            let avail_w = (max_tx - tx).max(40);
            let n_elided = text.elide_right(&name, avail_w, 13.0, scale, FontRole::UiBold);
            let s_elided = text.elide_right(&sub, avail_w, 11.5, scale, FontRole::UiRegular);
            let n_lay = text.layout_line(&n_elided, 13.0, scale, FontRole::UiBold);
            let s_lay = text.layout_line(&s_elided, 11.5, scale, FontRole::UiRegular);
            let block_h = n_lay.line_height_phys + sc(3.0, scale) + s_lay.line_height_phys;
            let ty = r.y + (card_h - block_h) / 2;
            draw::draw_text_clipped(
                surf,
                text,
                tx,
                ty + n_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &n_elided,
                13.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            draw::draw_text_clipped(
                surf,
                text,
                tx,
                ty + n_lay.line_height_phys + sc(3.0, scale) + s_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &s_elided,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            draw::draw_chevron_right(
                surf,
                chev_x,
                r.y + card_h / 2,
                sc(13.0, scale),
                scale,
                clip_top,
                clip_bot,
                if hov { pal.text } else { pal.text_dim },
            );
            push_hit_clipped(
                st,
                r,
                clip_top,
                clip_bot,
                HitAction::EthSelect(d.iface.clone()),
                CursorKind::Pointer,
            );
            y += card_h + sc(10.0, scale);
        }
        y += sc(6.0, scale);
    }

    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Related settings"),
        scale,
        pal,
    );
    let rel_h = sc(56.0, scale);
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, rel_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    draw_settings_row(
        surf,
        text,
        icons_cache,
        st,
        pal,
        scale,
        x,
        y,
        w,
        rel_h,
        clip_top,
        clip_bot,
        "network.nav-ethernet",
        None,
        i18n::tr("Change adapter options"),
        i18n::tr("Open Network Connections to enable, disable, rename, or inspect adapters."),
        true,
        false,
        HitAction::OpenAdapters,
    );
    y + rel_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_wifi(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Wi-Fi"),
        i18n::tr("Wireless networks, power saving, and regulatory region"),
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let btn_h = sc(30.0, scale);

    let wifi_dev = st.snap.devices.iter().find(|d| d.kind == "wifi").cloned();
    let Some(d) = wifi_dev else {
        let card_h = sc(78.0, scale);
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, card_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            y + sc(26.0, scale),
            inner_w,
            clip_top,
            clip_bot,
            i18n::tr("No Wi-Fi adapter was found on this computer."),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        y += card_h + sc(12.0, scale);
        if st.snap.profiles.iter().any(|p| p.kind == "wifi") {
            let kn_lbl = tr_text("Manage known networks");
            let kr = Rect::new(
                x,
                y,
                pill_btn_width(text, &kn_lbl, 172.0, scale),
                btn_h,
            );
            draw::draw_button(
                surf,
                text,
                kr,
                &kn_lbl,
                true,
                is_hovered_clipped(st, kr, clip_top, clip_bot),
                false,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            push_hit_clipped(st, kr, clip_top, clip_bot, HitAction::WifiOpenKnown, CursorKind::Pointer);
            y += kr.h;
        }
        return y;
    };

    // Master Wi-Fi radio card
    let hw_note = if !st.snap.wireless.hardware {
        i18n::tr("The Wi-Fi radio is turned off by a switch or key on the computer.")
    } else {
        i18n::tr("Connect to nearby wireless networks and manage saved credentials.")
    };
    let sw_w = draw::switch_width(text, scale);
    let note_max_w = (inner_w - sw_w - sc(20.0, scale)).max(100);
    let note_h =
        draw::measure_wrapped_height(text, hw_note, note_max_w, 11.5, scale, FontRole::UiRegular);
    let radio_h = (pad * 2 + sc(22.0, scale) + note_h).max(sc(68.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, radio_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let wifi_radio_lbl = i18n::tr("Wi-Fi radio");
    let t_lay = text.layout_line(wifi_radio_lbl, 13.5, scale, FontRole::UiBold);
    let sw_x = x + w - pad - sw_w;
    draw::draw_text_clipped(
        surf,
        text,
        x + pad,
        y + pad + t_lay.ascent_phys,
        sw_x - sc(12.0, scale),
        clip_top,
        clip_bot,
        wifi_radio_lbl,
        13.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        y + pad + t_lay.line_height_phys + sc(3.0, scale),
        note_max_w,
        clip_top,
        clip_bot,
        hw_note,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    let sw_enabled = st.gate.is_none() && st.snap.wireless.hardware;
    let sw_y = y + (radio_h - sc(26.0, scale)) / 2;
    let sw_r = draw::draw_switch(
        surf,
        text,
        sw_x,
        sw_y,
        st.snap.wireless.enabled,
        sw_enabled,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if sw_enabled {
        push_hit_clipped(
            st,
            sw_r,
            clip_top,
            clip_bot,
            HitAction::WifiToggleSwitch,
            CursorKind::Pointer,
        );
    }
    y += radio_h + sc(16.0, scale);

    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Available networks"),
        scale,
        pal,
    );

    // Wi-Fi list inside elevated 12 lpx card
    let box_y = y;
    let row_h = sc(50.0, scale);
    let mut inner_y = y + sc(6.0, scale);
    let ic_sz = sc(22.0, scale) as u32;

    let mut total_list_h = sc(12.0, scale);
    for net in &d.networks {
        total_list_h += row_h;
        if st.wifi_expanded_ssid.as_deref() == Some(net.ssid.as_str()) {
            total_list_h += sc(86.0, scale);
        }
    }
    total_list_h += row_h; // Hidden network row
    if st.wifi_expanded_ssid.as_deref() == Some("__hidden__") {
        total_list_h += sc(108.0, scale);
    }

    draw::draw_card_clipped(
        surf,
        Rect::new(x, box_y, w, total_list_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );

    let row_inset = sc(6.0, scale);
    for net in &d.networks {
        let expanded = st.wifi_expanded_ssid.as_deref() == Some(net.ssid.as_str());
        let r = Rect::new(x + row_inset, inner_y, w - 2 * row_inset, row_h);
        let rr = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
        if expanded {
            draw::fill_rounded_rect_clipped(
                surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.tile_sel,
            );
        } else if is_hovered_clipped(st, r, clip_top, clip_bot) {
            draw::fill_rounded_rect_clipped(
                surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.hover_list,
            );
        }
        let slot = icons::wifi_slot(net.bars, &net.security);
        let ic_col = if net.connected || expanded {
            ensure_visible_on_bg(pal.accent, if expanded { pal.tile_sel } else { pal.card }, 3.5)
        } else {
            pal.text
        };
        if let Some(pix) = icons_cache.get(&slot, ic_sz, ic_col) {
            draw::blit_icon_clipped(
                surf,
                r.x + sc(12.0, scale),
                r.y + (row_h - pix.h as i32) / 2,
                clip_top,
                clip_bot,
                pix,
            );
        }
        let mut parts = Vec::new();
        if net.connected {
            parts.push(i18n::tr("Connected").to_string());
        }
        parts.push(tr_text(K::security_word(&net.security)).into_owned());
        if !net.band.is_empty() {
            parts.push(tr_text(&net.band).into_owned());
        }
        let sub = parts.join(" · ");
        let tx = r.x + sc(44.0, scale);
        let n_lay = text.layout_line(&net.ssid, 12.6, scale, FontRole::UiBold);
        let s_lay = text.layout_line(&sub, 11.4, scale, FontRole::UiRegular);
        let top_y = r.y + (row_h - (n_lay.line_height_phys + sc(2.0, scale) + s_lay.line_height_phys)) / 2;
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + n_lay.ascent_phys,
            r.x + r.w - sc(12.0, scale),
            clip_top,
            clip_bot,
            &net.ssid,
            12.6,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw::draw_text_clipped(
            surf,
            text,
            tx,
            top_y + n_lay.line_height_phys + sc(2.0, scale) + s_lay.ascent_phys,
            r.x + r.w - sc(12.0, scale),
            clip_top,
            clip_bot,
            &sub,
            11.4,
            scale,
            FontRole::UiRegular,
            if net.connected {
                ensure_visible_on_bg(pal.green, pal.card, 4.5)
            } else {
                pal.text_dim
            },
        );
        push_hit_clipped(
            st,
            r,
            clip_top,
            clip_bot,
            HitAction::WifiSelectRow(net.ssid.clone()),
            CursorKind::Pointer,
        );
        inner_y += row_h;

        if expanded {
            let ex_x = x + sc(48.0, scale);
            if net.connected {
                let disc_lbl = i18n::tr("Disconnect");
                let disc_r = Rect::new(
                    ex_x,
                    inner_y + sc(10.0, scale),
                    pill_btn_width(text, disc_lbl, 110.0, scale),
                    btn_h,
                );
                draw::draw_button(
                    surf,
                    text,
                    disc_r,
                    disc_lbl,
                    st.gate.is_none(),
                    is_hovered_clipped(st, disc_r, clip_top, clip_bot),
                    false,
                    scale,
                    clip_top,
                    clip_bot,
                    pal,
                );
                if st.gate.is_none() {
                    push_hit_clipped(
                        st,
                        disc_r,
                        clip_top,
                        clip_bot,
                        HitAction::WifiDisconnect(d.path.clone()),
                        CursorKind::Pointer,
                    );
                }
            } else {
                let cb_r = draw::draw_checkbox(
                    surf,
                    text,
                    ex_x,
                    inner_y + sc(6.0, scale),
                    i18n::tr("Connect automatically"),
                    st.wifi_auto_connect,
                    true,
                    scale,
                    clip_top,
                    clip_bot,
                    pal,
                );
                push_hit_clipped(
                    st,
                    cb_r,
                    clip_top,
                    clip_bot,
                    HitAction::WifiToggleAutoConnect,
                    CursorKind::Pointer,
                );

                let need_key = wifi::needs_key(&net.security) && net.saved.is_none();
                let mut bx = ex_x;
                let by = inner_y + sc(38.0, scale);
                if need_key {
                    let kf_r = Rect::new(bx, by, sc(210.0, scale), btn_h);
                    draw::draw_text_field(
                        surf,
                        text,
                        kf_r,
                        &st.wifi_key_input,
                        i18n::tr("Network security key"),
                        st.focused_field == Some(FieldId::WifiKey),
                        st.gate.is_none(),
                        !st.wifi_error.is_empty(),
                        !st.wifi_show_key,
                        scale,
                        clip_top,
                        clip_bot,
                        pal,
                    );
                    push_hit_clipped(
                        st,
                        kf_r,
                        clip_top,
                        clip_bot,
                        HitAction::FocusField(FieldId::WifiKey),
                        CursorKind::Text,
                    );
                    let eye_r = Rect::new(kf_r.x + kf_r.w + sc(6.0, scale), by, sc(32.0, scale), btn_h);
                    draw::draw_button(
                        surf,
                        text,
                        eye_r,
                        "",
                        true,
                        is_hovered_clipped(st, eye_r, clip_top, clip_bot),
                        false,
                        scale,
                        clip_top,
                        clip_bot,
                        pal,
                    );
                    if let Some(pix) =
                        icons_cache.get("network.show-key", sc(16.0, scale) as u32, pal.text)
                    {
                        draw::blit_icon_clipped(
                            surf,
                            eye_r.x + (eye_r.w - pix.w as i32) / 2,
                            eye_r.y + (eye_r.h - pix.h as i32) / 2,
                            clip_top,
                            clip_bot,
                            pix,
                        );
                    }
                    push_hit_clipped(
                        st,
                        eye_r,
                        clip_top,
                        clip_bot,
                        HitAction::WifiToggleShowKey,
                        CursorKind::Pointer,
                    );
                    bx = eye_r.x + eye_r.w + sc(8.0, scale);
                }
                let conn_lbl = i18n::tr("Connect");
                let conn_r =
                    Rect::new(bx, by, pill_btn_width(text, conn_lbl, 98.0, scale), btn_h);
                draw::draw_button(
                    surf,
                    text,
                    conn_r,
                    conn_lbl,
                    st.gate.is_none(),
                    is_hovered_clipped(st, conn_r, clip_top, clip_bot),
                    true,
                    scale,
                    clip_top,
                    clip_bot,
                    pal,
                );
                if st.gate.is_none() {
                    push_hit_clipped(
                        st,
                        conn_r,
                        clip_top,
                        clip_bot,
                        HitAction::WifiConnect(net.ssid.clone()),
                        CursorKind::Pointer,
                    );
                }
            }
            inner_y += sc(86.0, scale);
        }
    }

    // Hidden network row
    let hr = Rect::new(x + row_inset, inner_y, w - 2 * row_inset, row_h);
    let h_exp = st.wifi_expanded_ssid.as_deref() == Some("__hidden__");
    let h_rr = ModernTokens::radius_px(pal.tok.r_tile, hr.w, hr.h, scale);
    if h_exp {
        draw::fill_rounded_rect_clipped(
            surf, hr.x, hr.y, hr.w, hr.h, h_rr, clip_top, clip_bot, pal.tile_sel,
        );
    } else if is_hovered_clipped(st, hr, clip_top, clip_bot) {
        draw::fill_rounded_rect_clipped(
            surf, hr.x, hr.y, hr.w, hr.h, h_rr, clip_top, clip_bot, pal.hover_list,
        );
    }
    if let Some(pix) = icons_cache.get("network.wifi-hidden", ic_sz, pal.text_dim) {
        draw::blit_icon_clipped(
            surf,
            hr.x + sc(12.0, scale),
            hr.y + (row_h - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let hid_title = i18n::tr("Hidden network");
    let hid_sub = i18n::tr("A network that does not show its name");
    let hn_lay = text.layout_line(hid_title, 12.6, scale, FontRole::UiBold);
    let hs_lay = text.layout_line(hid_sub, 11.4, scale, FontRole::UiRegular);
    let h_top = hr.y + (row_h - (hn_lay.line_height_phys + sc(2.0, scale) + hs_lay.line_height_phys)) / 2;
    draw::draw_text_clipped(
        surf,
        text,
        hr.x + sc(44.0, scale),
        h_top + hn_lay.ascent_phys,
        hr.x + hr.w - sc(12.0, scale),
        clip_top,
        clip_bot,
        hid_title,
        12.6,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    draw::draw_text_clipped(
        surf,
        text,
        hr.x + sc(44.0, scale),
        h_top + hn_lay.line_height_phys + sc(2.0, scale) + hs_lay.ascent_phys,
        hr.x + hr.w - sc(12.0, scale),
        clip_top,
        clip_bot,
        hid_sub,
        11.4,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    push_hit_clipped(
        st,
        hr,
        clip_top,
        clip_bot,
        HitAction::WifiSelectRow("__hidden__".to_string()),
        CursorKind::Pointer,
    );
    inner_y += row_h;

    if h_exp {
        let ex_x = x + sc(48.0, scale);
        let sf = Rect::new(ex_x, inner_y + sc(8.0, scale), sc(230.0, scale), btn_h);
        draw::draw_text_field(
            surf,
            text,
            sf,
            &st.wifi_hidden_ssid,
            i18n::tr("Network name (SSID)"),
            st.focused_field == Some(FieldId::WifiHiddenSsid),
            st.gate.is_none(),
            false,
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(
            st,
            sf,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::WifiHiddenSsid),
            CursorKind::Text,
        );
        let hsec_raw = wifi::HIDDEN_SECURITY
            .get(st.wifi_hidden_sec_idx)
            .map(|(_, l)| *l)
            .unwrap_or("WPA2-Personal");
        let hsec_lbl = tr_text(hsec_raw);
        let hsec_avail = (x + w - sc(16.0, scale) - (ex_x + sc(238.0, scale))).max(sc(148.0, scale));
        let hsec_w = (text.layout_line(&hsec_lbl, 12.0, scale, FontRole::UiRegular).width_phys
            + sc(40.0, scale))
            .max(sc(148.0, scale))
            .min(hsec_avail);
        let hsec_r = Rect::new(
            ex_x + sc(238.0, scale),
            inner_y + sc(8.0, scale),
            hsec_w,
            btn_h,
        );
        draw::draw_dropdown(
            surf,
            text,
            hsec_r,
            &hsec_lbl,
            st.gate.is_none(),
            is_hovered_clipped(st, hsec_r, clip_top, clip_bot),
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if st.gate.is_none() {
            push_hit_clipped(
                st,
                hsec_r,
                clip_top,
                clip_bot,
                HitAction::WifiCycleHiddenSec,
                CursorKind::Pointer,
            );
        }
        let kf = Rect::new(ex_x, inner_y + sc(46.0, scale), sc(230.0, scale), btn_h);
        draw::draw_text_field(
            surf,
            text,
            kf,
            &st.wifi_key_input,
            i18n::tr("Security key (optional)"),
            st.focused_field == Some(FieldId::WifiKey),
            st.gate.is_none(),
            false,
            !st.wifi_show_key,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(
            st,
            kf,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::WifiKey),
            CursorKind::Text,
        );
        let hconn_lbl = i18n::tr("Connect");
        let cb = Rect::new(
            ex_x + sc(238.0, scale),
            inner_y + sc(46.0, scale),
            pill_btn_width(text, hconn_lbl, 98.0, scale),
            btn_h,
        );
        draw::draw_button(
            surf,
            text,
            cb,
            hconn_lbl,
            st.gate.is_none(),
            is_hovered_clipped(st, cb, clip_top, clip_bot),
            true,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if st.gate.is_none() {
            push_hit_clipped(
                st,
                cb,
                clip_top,
                clip_bot,
                HitAction::WifiHiddenConnect,
                CursorKind::Pointer,
            );
        }
    }

    y = box_y + total_list_h + sc(12.0, scale);

    // Quick action pills (wrap cleanly onto row 2 if longer translated text exceeds w)
    let b1_lbl = tr_text("Manage known networks");
    let b2_lbl = tr_text("Hidden network…");
    let b3_lbl = tr_text("Hardware properties");
    let b1_w = pill_btn_width(text, &b1_lbl, 168.0, scale);
    let b2_w = pill_btn_width(text, &b2_lbl, 132.0, scale);
    let b3_w = pill_btn_width(text, &b3_lbl, 148.0, scale);
    let gap = sc(8.0, scale);
    let mut bx = x;
    let mut by = y;
    let b1 = Rect::new(bx, by, b1_w, btn_h);
    bx += b1_w + gap;
    if bx + b2_w > x + w {
        bx = x;
        by += btn_h + sc(8.0, scale);
    }
    let b2 = Rect::new(bx, by, b2_w, btn_h);
    bx += b2_w + gap;
    if bx + b3_w > x + w {
        bx = x;
        by += btn_h + sc(8.0, scale);
    }
    let b3 = Rect::new(bx, by, b3_w, btn_h);
    draw::draw_button(
        surf, text, b1, &b1_lbl, true, is_hovered_clipped(st, b1, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, b2, &b2_lbl, true, is_hovered_clipped(st, b2, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, b3, &b3_lbl, true, is_hovered_clipped(st, b3, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, b1, clip_top, clip_bot, HitAction::WifiOpenKnown, CursorKind::Pointer);
    push_hit_clipped(
        st,
        b2,
        clip_top,
        clip_bot,
        HitAction::WifiSelectRow("__hidden__".to_string()),
        CursorKind::Pointer,
    );
    push_hit_clipped(st, b3, clip_top, clip_bot, HitAction::WifiOpenHardware, CursorKind::Pointer);
    y = by + btn_h + sc(16.0, scale);

    // Power saving elevated card
    let ps_prof = d
        .connection
        .as_deref()
        .and_then(|cp| model::find_profile(&st.snap, cp))
        .filter(|p| p.kind == "wifi" && !p.hotspot)
        .cloned();
    let ps_why = tr_text(wifi::POWERSAVE_WHY);
    let ps_when = tr_text(wifi::POWERSAVE_WHEN);
    let ps_why_h = draw::measure_wrapped_height(
        text,
        &ps_why,
        inner_w,
        12.0,
        scale,
        FontRole::UiRegular,
    );
    let ps_no_conn = i18n::tr("Connect to a network to set its power saving (or open Manage known networks).");
    let ps_extra_h = if ps_prof.is_some() {
        sc(24.0, scale)
            + btn_h
            + sc(8.0, scale)
            + draw::measure_wrapped_height(
                text,
                &ps_when,
                inner_w,
                11.5,
                scale,
                FontRole::UiRegular,
            )
    } else {
        draw::measure_wrapped_height(
            text,
            ps_no_conn,
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        )
    };
    let ps_card_h = pad + sc(26.0, scale) + ps_why_h + sc(8.0, scale) + ps_extra_h + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, ps_card_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut py = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        i18n::tr("Power saving"),
        scale,
        pal,
    );
    py = draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        py,
        inner_w,
        clip_top,
        clip_bot,
        &ps_why,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    py += sc(8.0, scale);
    if let Some(p) = ps_prof {
        let for_net = tr_tpl(
            "For the network in use, \"{0}\":",
            "Для активної мережі «{0}»:",
        )
        .replace("{0}", &p.id);
        py = draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            &for_net,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        py += sc(6.0, scale);
        let items = wifi::powersave_items(p.powersave);
        let cur_raw = items
            .iter()
            .find(|(v, _)| *v == p.powersave)
            .map(|(_, t)| t.as_str())
            .unwrap_or("Use the system default");
        let cur_lbl = tr_powersave_item(p.powersave, p.powersave, cur_raw);
        let ps_lbl_w = text
            .layout_line(&cur_lbl, 12.0, scale, FontRole::UiRegular)
            .width_phys
            + sc(42.0, scale);
        let ps_r = Rect::new(x + pad, py, ps_lbl_w.max(sc(340.0, scale)).min(inner_w), btn_h);
        draw::draw_dropdown(
            surf,
            text,
            ps_r,
            &cur_lbl,
            st.gate.is_none(),
            is_hovered_clipped(st, ps_r, clip_top, clip_bot),
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if st.gate.is_none() {
            push_hit_clipped(
                st,
                ps_r,
                clip_top,
                clip_bot,
                HitAction::WifiCyclePowersave,
                CursorKind::Pointer,
            );
        }
        py += ps_r.h + sc(6.0, scale);
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            &ps_when,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    } else {
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            py,
            inner_w,
            clip_top,
            clip_bot,
            ps_no_conn,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    y += ps_card_h + sc(14.0, scale);

    // Country or region elevated card
    let reg_sum = st
        .wifi_reg
        .as_ref()
        .map(tr_regdomain_summary)
        .unwrap_or_else(|| i18n::tr("Unknown").to_string());
    let cur_str = tr_tpl("Current: {0}", "Поточна: {0}").replace("{0}", &reg_sum);
    let why_reg = tr_text(regdomain::WORLD_WHY);
    let why_str = tr_tpl("Why it matters: {0}", "Чому це важливо: {0}").replace("{0}", &why_reg);
    let note = if !st.wifi_reg_helper {
        tr_text(regdomain::CHANGE_NEEDS_HELPER).into_owned()
    } else if let Some(ref g) = st.gate {
        tr_text(g).into_owned()
    } else {
        tr_text(regdomain::CHANGE_HOW).into_owned()
    };
    let h1 = draw::measure_wrapped_height(text, &cur_str, inner_w, 12.0, scale, FontRole::UiBold);
    let h2 = draw::measure_wrapped_height(text, &why_str, inner_w, 12.0, scale, FontRole::UiRegular);
    let h3 = draw::measure_wrapped_height(text, &note, inner_w, 11.5, scale, FontRole::UiRegular);
    let reg_card_h = pad + sc(26.0, scale) + h1 + sc(6.0, scale) + h2 + sc(10.0, scale) + btn_h + sc(8.0, scale) + h3 + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, reg_card_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut ry = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        &tr_text("Country or region for Wi-Fi"),
        scale,
        pal,
    );
    ry = draw::draw_wrapped_text(
        surf, text, x + pad, ry, inner_w, clip_top, clip_bot, &cur_str, 12.0, scale,
        FontRole::UiBold, pal.text,
    );
    ry += sc(6.0, scale);
    ry = draw::draw_wrapped_text(
        surf, text, x + pad, ry, inner_w, clip_top, clip_bot, &why_str, 12.0, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    ry += sc(10.0, scale);
    let ch_lbl = i18n::tr("Change…");
    let ch_r = Rect::new(x + pad, ry, pill_btn_width(text, ch_lbl, 98.0, scale), btn_h);
    let can_ch = st.wifi_reg_helper && st.gate.is_none();
    draw::draw_button(
        surf,
        text,
        ch_r,
        ch_lbl,
        can_ch,
        is_hovered_clipped(st, ch_r, clip_top, clip_bot),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if can_ch {
        push_hit_clipped(
            st,
            ch_r,
            clip_top,
            clip_bot,
            HitAction::WifiOpenRegDomain,
            CursorKind::Pointer,
        );
    }
    ry += ch_r.h + sc(8.0, scale);
    draw::draw_wrapped_text(
        surf, text, x + pad, ry, inner_w, clip_top, clip_bot, &note, 11.5, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    y + reg_card_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_airplane(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Airplane mode"),
        i18n::tr("Stop all wireless communication such as Wi-Fi and mobile broadband"),
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let ro = st.gate.is_some() || !st.snap.running;
    let ap_on = st.snap.running && actions::airplane_on(&st.snap);

    // Master Airplane mode card with visual airplane icon badge
    let sw_w = draw::switch_width(text, scale);
    let badge_sz = sc(40.0, scale);
    let badge_gap = sc(14.0, scale);
    let text_x = x + pad + badge_sz + badge_gap;
    let desc_max_w = (inner_w - badge_sz - badge_gap - sw_w - sc(20.0, scale)).max(100);
    let desc = i18n::tr("Turn this on to stop all wireless communication, such as Wi-Fi and mobile broadband.");
    let dh = draw::measure_wrapped_height(
        text,
        desc,
        desc_max_w,
        11.8,
        scale,
        FontRole::UiRegular,
    );
    let card1_h = (pad * 2 + sc(22.0, scale) + dh).max(sc(76.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, card1_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    // Visual airplane icon badge
    let bx = x + pad;
    let by = y + (card1_h - badge_sz) / 2;
    let br = ModernTokens::radius_px(10, badge_sz, badge_sz, scale);
    let bw = sc(1.0, scale).max(1);
    let (badge_bg, badge_bdr, badge_fg) = if ap_on {
        (
            pal.yellow_bg,
            pal.yellow_line,
            ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 3.5),
        )
    } else {
        (pal.card2, pal.border, pal.text_dim)
    };
    draw::fill_rounded_rect_clipped(
        surf, bx, by, badge_sz, badge_sz, br, clip_top, clip_bot, badge_bg,
    );
    draw::stroke_rounded_rect_clipped(
        surf, bx, by, badge_sz, badge_sz, br, bw, clip_top, clip_bot, badge_bdr,
    );
    if let Some(pix) = icons_cache.get("network.nav-airplane", sc(22.0, scale) as u32, badge_fg) {
        draw::blit_icon_clipped(
            surf,
            bx + (badge_sz - pix.w as i32) / 2,
            by + (badge_sz - pix.h as i32) / 2,
            clip_top,
            clip_bot,
            pix,
        );
    }
    let ap_lbl = i18n::tr("Airplane mode");
    let h_lay = text.layout_line(ap_lbl, 13.5, scale, FontRole::UiBold);
    let sw_x = x + w - pad - sw_w;
    draw::draw_text_clipped(
        surf,
        text,
        text_x,
        y + pad + h_lay.ascent_phys,
        sw_x - sc(12.0, scale),
        clip_top,
        clip_bot,
        ap_lbl,
        13.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    draw::draw_wrapped_text(
        surf,
        text,
        text_x,
        y + pad + h_lay.line_height_phys + sc(3.0, scale),
        desc_max_w,
        clip_top,
        clip_bot,
        desc,
        11.8,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    let main_sw = draw::draw_switch(
        surf,
        text,
        sw_x,
        y + (card1_h - sc(26.0, scale)) / 2,
        ap_on,
        !ro,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if !ro {
        push_hit_clipped(
            st,
            main_sw,
            clip_top,
            clip_bot,
            HitAction::AirplaneToggleMain,
            CursorKind::Pointer,
        );
    }
    y += card1_h + sc(18.0, scale);

    y = draw_section_title(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Wireless devices"),
        scale,
        pal,
    );

    let has_wifi = st.snap.devices.iter().any(|d| d.kind == "wifi");
    let has_wwan = st.snap.devices.iter().any(|d| d.kind == "modem") || st.snap.wwan.hardware;
    let mut notes = Vec::new();
    if !has_wifi && !has_wwan {
        notes.push(i18n::tr("This computer has no wireless adapter that NetworkManager switches; airplane mode changes nothing it uses."));
    }
    if has_wifi && !st.snap.wireless.hardware {
        notes.push(i18n::tr("The Wi-Fi radio is off by a hardware switch or key."));
    }
    let notes_str = notes.join(" ");

    let row_h = sc(56.0, scale);
    let mut dev_card_h = 0;
    if has_wifi {
        dev_card_h += row_h;
    }
    if has_wwan {
        dev_card_h += row_h;
    }
    if !notes_str.is_empty() {
        dev_card_h += pad
            + draw::measure_wrapped_height(
                text,
                &notes_str,
                inner_w,
                12.0,
                scale,
                FontRole::UiRegular,
            )
            + pad;
    }
    dev_card_h = dev_card_h.max(sc(64.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, dev_card_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );

    let mut cy = y;
    if has_wifi {
        let wifi_lbl = i18n::tr("Wi-Fi");
        let wifi_base = text.optical_baseline_y(cy, row_h, 13.0, scale, FontRole::UiBold);
        draw::draw_text_clipped(
            surf,
            text,
            x + pad,
            wifi_base,
            sw_x - sc(12.0, scale),
            clip_top,
            clip_bot,
            wifi_lbl,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let sw = draw::draw_switch(
            surf,
            text,
            sw_x,
            cy + (row_h - sc(26.0, scale)) / 2,
            st.snap.wireless.enabled,
            !ro,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(
                st,
                sw,
                clip_top,
                clip_bot,
                HitAction::AirplaneToggleWifi,
                CursorKind::Pointer,
            );
        }
        cy += row_h;
        if has_wwan || !notes_str.is_empty() {
            draw::fill_rect_clipped(
                surf,
                Rect::new(
                    x + pad,
                    cy - sc(1.0, scale).max(1),
                    inner_w,
                    sc(1.0, scale).max(1),
                ),
                clip_top,
                clip_bot,
                pal.border,
            );
        }
    }
    if has_wwan {
        let mb_lbl = i18n::tr("Mobile broadband");
        let mb_base = text.optical_baseline_y(cy, row_h, 13.0, scale, FontRole::UiBold);
        draw::draw_text_clipped(
            surf,
            text,
            x + pad,
            mb_base,
            sw_x - sc(12.0, scale),
            clip_top,
            clip_bot,
            mb_lbl,
            13.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let sw = draw::draw_switch(
            surf,
            text,
            sw_x,
            cy + (row_h - sc(26.0, scale)) / 2,
            st.snap.wwan.enabled,
            !ro,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        if !ro {
            push_hit_clipped(
                st,
                sw,
                clip_top,
                clip_bot,
                HitAction::AirplaneToggleWwan,
                CursorKind::Pointer,
            );
        }
        cy += row_h;
        if !notes_str.is_empty() {
            draw::fill_rect_clipped(
                surf,
                Rect::new(
                    x + pad,
                    cy - sc(1.0, scale).max(1),
                    inner_w,
                    sc(1.0, scale).max(1),
                ),
                clip_top,
                clip_bot,
                pal.border,
            );
        }
    }
    if !notes_str.is_empty() {
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            cy + pad,
            inner_w,
            clip_top,
            clip_bot,
            &notes_str,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    y + dev_card_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_hotspot(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Mobile hotspot"),
        i18n::tr("Share your Internet connection with other devices over Wi-Fi"),
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let btn_h = sc(30.0, scale);

    let hs = st.hotspot_state.clone();
    let ro = st.gate.is_some();
    let can_sw = !ro && hs.capable && hs.why.is_empty();

    // Card 1: Hotspot master switch
    let sw_w = draw::switch_width(text, scale);
    let share_max_w = (inner_w - sw_w - sc(20.0, scale)).max(100);
    let share_lbl = i18n::tr("Share my Internet connection with other devices");
    let share_h =
        draw::measure_wrapped_height(text, share_lbl, share_max_w, 13.2, scale, FontRole::UiBold);
    let why_tr = tr_text(&hs.why);
    let why_h = if hs.why.is_empty() {
        0
    } else {
        sc(6.0, scale)
            + draw::measure_wrapped_height(
                text,
                &why_tr,
                share_max_w,
                11.5,
                scale,
                FontRole::UiRegular,
            )
    };
    let c1_h = (pad * 2 + share_h + why_h).max(sc(68.0, scale));
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c1_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let next_cy = draw::draw_wrapped_text(
        surf,
        text,
        x + pad,
        y + pad,
        share_max_w,
        clip_top,
        clip_bot,
        share_lbl,
        13.2,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    if !hs.why.is_empty() {
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            next_cy + sc(4.0, scale),
            share_max_w,
            clip_top,
            clip_bot,
            &why_tr,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }
    let sw = draw::draw_switch(
        surf,
        text,
        x + w - pad - sw_w,
        y + (c1_h - sc(26.0, scale)) / 2,
        hs.on,
        can_sw,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if can_sw {
        push_hit_clipped(st, sw, clip_top, clip_bot, HitAction::HotspotToggle, CursorKind::Pointer);
    }
    y += c1_h + sc(14.0, scale);

    // Card 2: Source & hotspot credentials
    let src_txt = if let Some(ref src) = hs.share_from {
        format!(
            "{} ({})",
            if src.connection_id.is_empty() {
                src.iface.as_str()
            } else {
                src.connection_id.as_str()
            },
            tr_text(&K::kind_word(&src.kind))
        )
    } else {
        i18n::tr("No Internet connection to share right now.").to_string()
    };
    let info_txt = if let Some(ref prof) = hs.profile {
        let band_raw = wifi::BANDS
            .iter()
            .find(|(k, _)| *k == prof.band.as_str())
            .map(|(_, l)| *l)
            .unwrap_or("Any available");
        let band_lbl = tr_text(band_raw);
        let pw_saved = i18n::tr("(saved in NetworkManager)");
        let pw = if st.hotspot_show_pw {
            if st.hotspot_pw_cached.is_empty() {
                pw_saved
            } else {
                st.hotspot_pw_cached.as_str()
            }
        } else {
            "••••••••••••"
        };
        let ssid_val = prof.ssid.as_deref().unwrap_or(K::HOTSPOT_NAME);
        tr_tpl(
            "Network name: {0}\nNetwork password: {1}\nNetwork band: {2}",
            "Назва мережі: {0}\nПароль мережі: {1}\nДіапазон мережі: {2}",
        )
        .replace("{0}", ssid_val)
        .replace("{1}", pw)
        .replace("{2}", &band_lbl)
    } else {
        i18n::tr("No hotspot is set up yet: click Edit to set its name, password, and band.")
            .to_string()
    };
    let hs_err_tr = tr_text(&st.hotspot_err).into_owned();
    let s_h = draw::measure_wrapped_height(text, &src_txt, inner_w, 12.0, scale, FontRole::UiRegular);
    let i_h = draw::measure_wrapped_height(text, &info_txt, inner_w, 12.0, scale, FontRole::UiRegular);
    let edit_h = if st.hotspot_editing {
        sc(168.0, scale)
            + if st.hotspot_err.is_empty() {
                0
            } else {
                sc(6.0, scale)
                    + draw::measure_wrapped_height(
                        text,
                        &hs_err_tr,
                        inner_w,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                    )
            }
    } else {
        i_h + sc(12.0, scale) + btn_h
    };
    let c2_h = pad + sc(24.0, scale) + s_h + sc(14.0, scale) + edit_h + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c2_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut cy = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        i18n::tr("Share my Internet connection from"),
        scale,
        pal,
    );
    cy = draw::draw_wrapped_text(
        surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &src_txt, 12.0, scale,
        FontRole::UiRegular, pal.text,
    );
    cy += sc(12.0, scale);
    draw::fill_rect_clipped(
        surf,
        Rect::new(x + pad, cy - sc(6.0, scale), inner_w, sc(1.0, scale).max(1)),
        clip_top,
        clip_bot,
        pal.border,
    );
    if st.hotspot_editing {
        let lbl_name = i18n::tr("Network name:");
        let lbl_pw = i18n::tr("Password:");
        let lbl_band = i18n::tr("Network band:");
        let lbl_w = [lbl_name, lbl_pw, lbl_band]
            .iter()
            .map(|l| text.layout_line(l, 12.0, scale, FontRole::UiRegular).width_phys)
            .max()
            .unwrap_or(0)
            .max(sc(110.0, scale))
            + sc(14.0, scale);
        let fx = x + pad + lbl_w;
        let fw = (inner_w - lbl_w).max(120);
        let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;

        draw::draw_text_clipped(
            surf, text, x + pad, cy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
            clip_top, clip_bot, lbl_name, 12.0, scale, FontRole::UiRegular, pal.text,
        );
        let sr = Rect::new(fx, cy, fw, btn_h);
        draw::draw_text_field(
            surf, text, sr, &st.hotspot_ssid_input, i18n::tr("Hotspot SSID"),
            st.focused_field == Some(FieldId::HotspotSsid), !ro, false, false, scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, sr, clip_top, clip_bot, HitAction::FocusField(FieldId::HotspotSsid), CursorKind::Text);
        }
        cy += btn_h + sc(8.0, scale);

        let gen_lbl = i18n::tr("Generate");
        let gen_w = pill_btn_width(text, gen_lbl, 86.0, scale);
        let pw_w = (fw - gen_w - sc(8.0, scale)).max(80);
        draw::draw_text_clipped(
            surf, text, x + pad, cy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
            clip_top, clip_bot, lbl_pw, 12.0, scale, FontRole::UiRegular, pal.text,
        );
        let pr = Rect::new(fx, cy, pw_w, btn_h);
        let pw_ph = if hs.profile.is_some() {
            i18n::tr("Leave blank to keep current")
        } else {
            i18n::tr("8 to 63 characters")
        };
        draw::draw_text_field(
            surf, text, pr, &st.hotspot_pw_input, pw_ph,
            st.focused_field == Some(FieldId::HotspotPw), !ro, false, false, scale, clip_top, clip_bot, pal,
        );
        let gr = Rect::new(fx + pw_w + sc(8.0, scale), cy, gen_w, btn_h);
        draw::draw_button(
            surf, text, gr, gen_lbl, !ro, is_hovered_clipped(st, gr, clip_top, clip_bot),
            false, scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, pr, clip_top, clip_bot, HitAction::FocusField(FieldId::HotspotPw), CursorKind::Text);
            push_hit_clipped(st, gr, clip_top, clip_bot, HitAction::HotspotGenPw, CursorKind::Pointer);
        }
        cy += btn_h + sc(8.0, scale);

        draw::draw_text_clipped(
            surf, text, x + pad, cy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
            clip_top, clip_bot, lbl_band, 12.0, scale, FontRole::UiRegular, pal.text,
        );
        let band_raw = wifi::BANDS
            .get(st.hotspot_band_idx)
            .map(|(_, l)| *l)
            .unwrap_or("Any available");
        let band_lbl = tr_text(band_raw);
        let br = Rect::new(fx, cy, fw.min(sc(220.0, scale)), btn_h);
        draw::draw_dropdown(
            surf, text, br, &band_lbl, !ro, is_hovered_clipped(st, br, clip_top, clip_bot),
            scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, br, clip_top, clip_bot, HitAction::HotspotCycleBand, CursorKind::Pointer);
        }
        cy += btn_h + sc(12.0, scale);

        let save_lbl = i18n::tr("Save");
        let canc_lbl = i18n::tr("Cancel");
        let save_r = Rect::new(x + pad, cy, pill_btn_width(text, save_lbl, 90.0, scale), btn_h);
        let canc_r = Rect::new(save_r.x + save_r.w + sc(8.0, scale), cy, pill_btn_width(text, canc_lbl, 90.0, scale), btn_h);
        draw::draw_button(
            surf, text, save_r, save_lbl, !ro, is_hovered_clipped(st, save_r, clip_top, clip_bot),
            true, scale, clip_top, clip_bot, pal,
        );
        draw::draw_button(
            surf, text, canc_r, canc_lbl, true, is_hovered_clipped(st, canc_r, clip_top, clip_bot),
            false, scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, save_r, clip_top, clip_bot, HitAction::HotspotSave, CursorKind::Pointer);
        }
        push_hit_clipped(st, canc_r, clip_top, clip_bot, HitAction::HotspotEditToggle, CursorKind::Pointer);
        if !st.hotspot_err.is_empty() {
            cy += btn_h + sc(6.0, scale);
            draw::draw_wrapped_text(
                surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &hs_err_tr,
                11.5, scale, FontRole::UiRegular, pal.error_text,
            );
        }
    } else {
        cy = draw::draw_wrapped_text(
            surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &info_txt, 12.0, scale,
            FontRole::UiRegular, pal.text,
        );
        cy += sc(12.0, scale);
        let edit_lbl = i18n::tr("Edit");
        let edit_r = Rect::new(x + pad, cy, pill_btn_width(text, edit_lbl, 88.0, scale), btn_h);
        draw::draw_button(
            surf, text, edit_r, edit_lbl, !ro, is_hovered_clipped(st, edit_r, clip_top, clip_bot),
            hs.profile.is_none(), scale, clip_top, clip_bot, pal,
        );
        if !ro {
            push_hit_clipped(st, edit_r, clip_top, clip_bot, HitAction::HotspotEditToggle, CursorKind::Pointer);
        }
        if hs.profile.is_some() {
            let lbl = if st.hotspot_show_pw {
                i18n::tr("Hide password")
            } else {
                i18n::tr("Show password")
            };
            let btn_r = Rect::new(
                edit_r.x + edit_r.w + sc(8.0, scale),
                cy,
                pill_btn_width(text, lbl, 130.0, scale),
                btn_h,
            );
            draw::draw_button(
                surf,
                text,
                btn_r,
                lbl,
                true,
                is_hovered_clipped(st, btn_r, clip_top, clip_bot),
                false,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            push_hit_clipped(
                st,
                btn_r,
                clip_top,
                clip_bot,
                HitAction::HotspotToggleShowPw,
                CursorKind::Pointer,
            );
        }
    }
    y += c2_h + sc(14.0, scale);

    if hs.on {
        let head = tr_tpl(
            "Devices connected: {0} of {1}",
            "Підключені пристрої: {0} із {1}",
        )
        .replace("{0}", &hs.clients.len().to_string())
        .replace("{1}", &K::HOTSPOT_MAX.to_string());
        let rows_h = (hs.clients.len().max(1) as i32) * sc(22.0, scale);
        let c3_h = pad + sc(26.0, scale) + rows_h + pad;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, c3_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        let mut dy = draw_section_title(
            surf, text, x + pad, y + pad, inner_w, clip_top, clip_bot, &head, scale, pal,
        );
        if hs.clients.is_empty() {
            draw::draw_wrapped_text(
                surf,
                text,
                x + pad,
                dy,
                inner_w,
                clip_top,
                clip_bot,
                i18n::tr("No devices connected yet."),
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        } else {
            let no_name = i18n::tr("(no name)");
            for (mac, ip, name) in &hs.clients {
                let line = format!(
                    "{}   {}   {}",
                    if name.is_empty() { no_name } else { name.as_str() },
                    ip,
                    mac
                );
                dy = draw::draw_wrapped_text(
                    surf, text, x + pad, dy, inner_w, clip_top, clip_bot, &line, 12.0, scale,
                    FontRole::UiRegular, pal.text,
                );
            }
        }
        y += c3_h;
    }
    y
}

#[allow(clippy::too_many_arguments)]
fn render_page_vpn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("VPN"),
        i18n::tr("Manage WireGuard and OpenVPN tunnels, DNS leak protection, and kill switch"),
        scale,
        pal,
    );
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let btn_h = sc(30.0, scale);

    let add_lbl = i18n::tr("Add a VPN connection…");
    let add_w = pill_btn_width(text, add_lbl, 184.0, scale);
    let add_r = Rect::new(x, y, add_w, btn_h);
    let can_add = st.gate.is_none() && st.snap.running;
    draw::draw_button(
        surf,
        text,
        add_r,
        add_lbl,
        can_add,
        is_hovered_clipped(st, add_r, clip_top, clip_bot),
        true,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if can_add {
        push_hit_clipped(st, add_r, clip_top, clip_bot, HitAction::VpnAddHint, CursorKind::Pointer);
    }
    y += btn_h + sc(14.0, scale);

    let mut vpns: Vec<_> = st
        .snap
        .profiles
        .iter()
        .filter(|p| p.kind == "vpn" || p.kind == "wireguard")
        .cloned()
        .collect();
    vpns.sort_by_key(|a| a.id.to_lowercase());

    if vpns.is_empty() {
        let empty_msg = i18n::tr("No VPN connection yet. Click \"Add a VPN connection…\" to import a WireGuard (.conf) or OpenVPN (.ovpn) file.");
        let eh = draw::measure_wrapped_height(
            text,
            empty_msg,
            inner_w,
            12.0,
            scale,
            FontRole::UiRegular,
        );
        let empty_h = pad * 2 + eh;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, empty_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );
        draw::draw_wrapped_text(
            surf,
            text,
            x + pad,
            y + pad,
            inner_w,
            clip_top,
            clip_bot,
            empty_msg,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        y += empty_h + sc(14.0, scale);
    } else {
        let sel_uuid = st
            .vpn_selected_uuid
            .clone()
            .filter(|u| vpns.iter().any(|p| &p.uuid == u))
            .unwrap_or_else(|| vpns[0].uuid.clone());

        let row_h = sc(52.0, scale);
        let list_h = sc(12.0, scale) + (vpns.len() as i32) * row_h;
        draw::draw_card_clipped(
            surf,
            Rect::new(x, y, w, list_h),
            clip_top,
            clip_bot,
            scale,
            &pal.tok,
        );

        let ic_sz = sc(22.0, scale) as u32;
        let row_inset = sc(6.0, scale);
        let mut ly = y + sc(6.0, scale);
        for p in &vpns {
            let r = Rect::new(x + row_inset, ly, w - 2 * row_inset, row_h);
            let rr = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
            let is_sel = p.uuid == sel_uuid;
            if is_sel {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.tile_sel,
                );
                draw::stroke_rounded_rect_clipped(
                    surf,
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    rr,
                    sc(1.0, scale).max(1),
                    clip_top,
                    clip_bot,
                    pal.tile_sel_line,
                );
            } else if is_hovered_clipped(st, r, clip_top, clip_bot) {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, clip_top, clip_bot, pal.hover_list,
                );
            }
            let ic_col = if is_sel || p.active_state == Some(K::AC_ACTIVATED) {
                ensure_visible_on_bg(pal.accent, if is_sel { pal.tile_sel } else { pal.card }, 3.5)
            } else {
                pal.text_dim
            };
            if let Some(pix) = icons_cache.get("network.adapter-vpn", ic_sz, ic_col) {
                draw::blit_icon_clipped(
                    surf,
                    r.x + sc(12.0, scale),
                    r.y + (row_h - pix.h as i32) / 2,
                    clip_top,
                    clip_bot,
                    pix,
                );
            }
            let kind_w = match p.vpn_kind.as_deref() {
                Some("wireguard") => "WireGuard",
                Some("openvpn") => "OpenVPN",
                Some(other) => other,
                None => i18n::tr("VPN"),
            };
            let srv = if p.server.is_empty() {
                String::new()
            } else {
                format!(" · {}", p.server)
            };
            let sub = format!("{kind_w}{srv}");

            let status_pill = match p.active_state {
                Some(K::AC_ACTIVATED) => Some((i18n::tr("Connected"), true)),
                Some(K::AC_ACTIVATING) => Some((i18n::tr("Connecting…"), false)),
                Some(K::AC_DEACTIVATING) => Some((i18n::tr("Disconnecting…"), false)),
                _ => None,
            };
            let mut max_tx = r.x + r.w - sc(12.0, scale);
            if let Some((slbl, is_on)) = status_pill {
                let sw = draw::measure_status_pill_w(text, slbl, true, scale);
                let sh = sc(22.0, scale);
                let sr = Rect::new(r.x + r.w - sc(12.0, scale) - sw, r.y + (row_h - sh) / 2, sw, sh);
                if is_on {
                    draw::draw_status_pill(
                        surf,
                        text,
                        sr,
                        slbl,
                        pal.green_bg,
                        pal.green_line,
                        ensure_visible_on_bg(pal.green, pal.green_bg, 4.5),
                        Some(pal.green),
                        scale,
                        clip_top,
                        clip_bot,
                    );
                } else {
                    draw::draw_status_pill(
                        surf,
                        text,
                        sr,
                        slbl,
                        pal.yellow_bg,
                        pal.yellow_line,
                        ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                        Some(pal.yellow),
                        scale,
                        clip_top,
                        clip_bot,
                    );
                }
                max_tx = sr.x - sc(10.0, scale);
            }

            let n_lay = text.layout_line(&p.id, 12.6, scale, FontRole::UiBold);
            let s_lay = text.layout_line(&sub, 11.4, scale, FontRole::UiRegular);
            let ty = r.y + (row_h - (n_lay.line_height_phys + sc(2.0, scale) + s_lay.line_height_phys)) / 2;
            draw::draw_text_clipped(
                surf,
                text,
                r.x + sc(44.0, scale),
                ty + n_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &p.id,
                12.6,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            draw::draw_text_clipped(
                surf,
                text,
                r.x + sc(44.0, scale),
                ty + n_lay.line_height_phys + sc(2.0, scale) + s_lay.ascent_phys,
                max_tx,
                clip_top,
                clip_bot,
                &sub,
                11.4,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            push_hit_clipped(
                st,
                r,
                clip_top,
                clip_bot,
                HitAction::VpnSelect(p.uuid.clone()),
                CursorKind::Pointer,
            );
            ly += row_h;
        }
        y += list_h + sc(12.0, scale);

        if let Some(sel) = vpns.iter().find(|p| p.uuid == sel_uuid) {
            let ro = st.gate.is_some();
            let on = sel.active.is_some();
            let c_lbl = if on {
                i18n::tr("Disconnect")
            } else {
                i18n::tr("Connect")
            };
            let adv_lbl = i18n::tr("Advanced options");
            let rem_lbl = i18n::tr("Remove");
            let b1_w = pill_btn_width(text, c_lbl, 106.0, scale);
            let b2_w = pill_btn_width(text, adv_lbl, 140.0, scale);
            let b3_w = pill_btn_width(text, rem_lbl, 92.0, scale);
            let gap = sc(8.0, scale);
            let mut bx = x;
            let mut by = y;
            let b1 = Rect::new(bx, by, b1_w, btn_h);
            bx += b1_w + gap;
            if bx + b2_w > x + w {
                bx = x;
                by += btn_h + gap;
            }
            let b2 = Rect::new(bx, by, b2_w, btn_h);
            bx += b2_w + gap;
            if bx + b3_w > x + w {
                bx = x;
                by += btn_h + gap;
            }
            let b3 = Rect::new(bx, by, b3_w, btn_h);
            draw::draw_button(
                surf, text, b1, c_lbl, !ro, is_hovered_clipped(st, b1, clip_top, clip_bot),
                !on, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, b2, adv_lbl, true,
                is_hovered_clipped(st, b2, clip_top, clip_bot), false, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, b3, rem_lbl, !ro, is_hovered_clipped(st, b3, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    b1,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleConnect(sel.path.clone()),
                    CursorKind::Pointer,
                );
                push_hit_clipped(
                    st,
                    b3,
                    clip_top,
                    clip_bot,
                    HitAction::VpnRemove(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            push_hit_clipped(
                st,
                b2,
                clip_top,
                clip_bot,
                HitAction::VpnOpenProps(sel.path.clone()),
                CursorKind::Pointer,
            );
            y = by + btn_h + sc(14.0, scale);

            // Selected VPN details elevated card
            let card_h = sc(162.0, scale);
            draw::draw_card_clipped(
                surf,
                Rect::new(x, y, w, card_h),
                clip_top,
                clip_bot,
                scale,
                &pal.tok,
            );
            let mut cy = y + pad;
            let cx = x + pad;
            cy = draw_section_title(surf, text, cx, cy, inner_w, clip_top, clip_bot, &sel.id, scale, pal);
            let rx = sel.stats.rx_bytes.unwrap_or(0);
            let tx = sel.stats.tx_bytes.unwrap_or(0);
            let tr = if sel.active_state == Some(K::AC_ACTIVATED) {
                let rx_s = tr_bytes(&model::format_bytes(rx));
                let tx_s = tr_bytes(&model::format_bytes(tx));
                tr_tpl(
                    "Live traffic: Received {0} · Sent {1}",
                    "Трафік наживо: отримано {0} · надіслано {1}",
                )
                .replace("{0}", &rx_s)
                .replace("{1}", &tx_s)
            } else {
                i18n::tr("Traffic: not connected").to_string()
            };
            cy = draw::draw_wrapped_text(
                surf, text, cx, cy, inner_w, clip_top, clip_bot, &tr, 11.5, scale,
                FontRole::UiRegular, pal.text_dim,
            );
            cy += sc(8.0, scale);
            let c1 = draw::draw_checkbox(
                surf,
                text,
                cx,
                cy,
                i18n::tr("Block DNS leaks (route all DNS queries through this VPN)"),
                sel.dns_leak,
                !ro,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    c1,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleDnsLeak(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            cy += c1.h + sc(4.0, scale);
            let c2 = draw::draw_checkbox(
                surf,
                text,
                cx,
                cy,
                i18n::tr("Allow local network (LAN, shared folders, printers)"),
                sel.allow_lan,
                !ro,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    c2,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleAllowLan(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            cy += c2.h + sc(4.0, scale);
            let c3 = draw::draw_checkbox(
                surf,
                text,
                cx,
                cy,
                i18n::tr("Connect automatically"),
                sel.autoconnect,
                !ro,
                scale,
                clip_top,
                clip_bot,
                pal,
            );
            if !ro {
                push_hit_clipped(
                    st,
                    c3,
                    clip_top,
                    clip_bot,
                    HitAction::VpnToggleAutoConnect(sel.path.clone()),
                    CursorKind::Pointer,
                );
            }
            y += card_h + sc(12.0, scale);
        }
    }

    if !st.vpn_status_msg.is_empty() {
        let msg = tr_text(&st.vpn_status_msg);
        y = draw::draw_wrapped_text(
            surf, text, x, y, w, clip_top, clip_bot, &msg, 12.0, scale,
            FontRole::UiRegular, pal.text_dim,
        );
        y += sc(10.0, scale);
    }

    // VPN Kill Switch elevated card
    let ks_txt = if st.kill_switch.active {
        let lan = if st.kill_switch.allow_lan {
            i18n::tr("local network allowed")
        } else {
            i18n::tr("local network blocked")
        };
        let vname = if st.kill_switch.vpn_name.is_empty() {
            i18n::tr("VPN")
        } else {
            &st.kill_switch.vpn_name
        };
        tr_tpl(
            "Active ({0}; {1}): all other outgoing traffic is blocked.",
            "Активний ({0}; {1}): увесь інший вихідний трафік заблоковано.",
        )
        .replace("{0}", vname)
        .replace("{1}", lan)
    } else if !st.kill_switch.available {
        i18n::tr("Requires the NFUA Firewall system helper, which is not installed.").to_string()
    } else {
        i18n::tr("Off: blocks all outgoing traffic outside the VPN tunnel if it disconnects.")
            .to_string()
    };
    let sw_w = draw::switch_width(text, scale);
    let ks_max_w = (inner_w - sw_w - sc(20.0, scale)).max(100);
    let ks_th =
        draw::measure_wrapped_height(text, &ks_txt, ks_max_w, 11.8, scale, FontRole::UiRegular);
    let ks_h = pad + sc(26.0, scale) + ks_th + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, ks_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let ks_x = x + pad;
    let ks_y = draw_section_title(
        surf,
        text,
        ks_x,
        y + pad,
        ks_max_w,
        clip_top,
        clip_bot,
        i18n::tr("VPN Kill Switch"),
        scale,
        pal,
    );
    let ks_can_toggle = st.kill_switch.available && st.gate.is_none();
    let ks_sw = draw::draw_switch(
        surf,
        text,
        x + w - pad - sw_w,
        y + pad - sc(2.0, scale),
        st.kill_switch.active,
        ks_can_toggle,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if ks_can_toggle {
        push_hit_clipped(
            st,
            ks_sw,
            clip_top,
            clip_bot,
            HitAction::VpnToggleKillSwitch,
            CursorKind::Pointer,
        );
    }
    draw::draw_wrapped_text(
        surf, text, ks_x, ks_y, ks_max_w, clip_top, clip_bot, &ks_txt, 11.8, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    y + ks_h
}

#[allow(clippy::too_many_arguments)]
fn render_page_proxy(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    x: i32,
    mut y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    y = draw_page_header(
        surf,
        text,
        x,
        y,
        w,
        clip_top,
        clip_bot,
        i18n::tr("Proxy"),
        i18n::tr("Configure automatic PAC scripts or a manual HTTP/HTTPS proxy server"),
        scale,
        pal,
    );
    let ro = st.gate.is_some();
    let pad = sc(16.0, scale);
    let inner_w = (w - 2 * pad).max(120);
    let field_h = sc(30.0, scale);
    let btn_h = sc(30.0, scale);

    // Card 1: Automatic proxy setup
    let auto_desc = i18n::tr("A setup script (PAC file) from the network tells programs which proxy to use.");
    let ad_h =
        draw::measure_wrapped_height(text, auto_desc, inner_w, 11.8, scale, FontRole::UiRegular);
    let script_err_tr = tr_text(&st.proxy_ui.script_err).into_owned();
    let err1_h = if st.proxy_ui.script_err.is_empty() {
        0
    } else {
        sc(4.0, scale)
            + draw::measure_wrapped_height(
                text,
                &script_err_tr,
                inner_w,
                11.5,
                scale,
                FontRole::UiRegular,
            )
    };
    let c1_h = pad + sc(26.0, scale) + ad_h + sc(10.0, scale) + sc(26.0, scale) + sc(12.0, scale) + sc(20.0, scale) + field_h + err1_h + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c1_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );
    let mut cy = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        i18n::tr("Automatic proxy setup"),
        scale,
        pal,
    );
    cy = draw::draw_wrapped_text(
        surf, text, x + pad, cy, inner_w, clip_top, clip_bot, auto_desc, 11.8, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    cy += sc(10.0, scale);
    let auto_sw = draw::draw_switch(
        surf, text, x + pad, cy, st.proxy_ui.auto_on, !ro, scale, clip_top, clip_bot, pal,
    );
    if !ro {
        push_hit_clipped(
            st,
            auto_sw,
            clip_top,
            clip_bot,
            HitAction::ProxyToggleAuto,
            CursorKind::Pointer,
        );
    }
    cy += auto_sw.h + sc(12.0, scale);
    cy = draw::draw_wrapped_text(
        surf, text, x + pad, cy, inner_w, clip_top, clip_bot, i18n::tr("Script address"), 12.0, scale,
        FontRole::UiBold, pal.text,
    );
    cy += sc(4.0, scale);
    let sf_r = Rect::new(x + pad, cy, inner_w, field_h);
    let sf_en = !ro && st.proxy_ui.auto_on;
    draw::draw_text_field(
        surf,
        text,
        sf_r,
        &st.proxy_ui.script,
        "http://proxy.example/proxy.pac",
        st.focused_field == Some(FieldId::ProxyScript),
        sf_en,
        !st.proxy_ui.script_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if sf_en {
        push_hit_clipped(
            st,
            sf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyScript),
            CursorKind::Text,
        );
    }
    cy += sf_r.h + sc(4.0, scale);
    if !st.proxy_ui.script_err.is_empty() {
        draw::draw_wrapped_text(
            surf, text, x + pad, cy, inner_w, clip_top, clip_bot, &script_err_tr, 11.5,
            scale, FontRole::UiRegular, pal.error_text,
        );
    }
    y += c1_h + sc(14.0, scale);

    // Card 2: Manual proxy setup
    let man_desc = i18n::tr("Send web and file transfers through a proxy server.");
    let md_h =
        draw::measure_wrapped_height(text, man_desc, inner_w, 11.8, scale, FontRole::UiRegular);
    let bypass_lbl = i18n::tr("Go straight, without the proxy, to these addresses (separate them with semicolons):");
    let bl_h =
        draw::measure_wrapped_height(text, bypass_lbl, inner_w, 12.0, scale, FontRole::UiRegular);
    let host_err_tr = tr_text(&st.proxy_ui.host_err).into_owned();
    let err2_h = if st.proxy_ui.host_err.is_empty() {
        0
    } else {
        sc(4.0, scale)
            + draw::measure_wrapped_height(
                text,
                &host_err_tr,
                inner_w,
                11.5,
                scale,
                FontRole::UiRegular,
            )
    };
    let foot_note = i18n::tr("Web browsers and command-line programs read the proxy when you sign in: sign out and in again after a change. A setup script reaches only programs that ask the desktop.");
    let fn_h =
        draw::measure_wrapped_height(text, foot_note, inner_w, 11.4, scale, FontRole::UiRegular);
    let status_tr = tr_text(&st.proxy_ui.status_msg).into_owned();
    let st_h = if st.proxy_ui.status_msg.is_empty() {
        0
    } else {
        sc(6.0, scale)
            + draw::measure_wrapped_height(
                text,
                &status_tr,
                inner_w,
                11.8,
                scale,
                FontRole::UiRegular,
            )
    };

    let c2_h = pad
        + sc(26.0, scale)
        + md_h
        + sc(10.0, scale)
        + sc(26.0, scale)
        + sc(12.0, scale)
        + sc(20.0, scale)
        + field_h
        + err2_h
        + sc(12.0, scale)
        + bl_h
        + sc(5.0, scale)
        + sc(48.0, scale)
        + sc(10.0, scale)
        + sc(24.0, scale)
        + sc(14.0, scale)
        + btn_h
        + sc(12.0, scale)
        + fn_h
        + st_h
        + pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(x, y, w, c2_h),
        clip_top,
        clip_bot,
        scale,
        &pal.tok,
    );

    let mut my = draw_section_title(
        surf,
        text,
        x + pad,
        y + pad,
        inner_w,
        clip_top,
        clip_bot,
        i18n::tr("Manual proxy setup"),
        scale,
        pal,
    );
    my = draw::draw_wrapped_text(
        surf, text, x + pad, my, inner_w, clip_top, clip_bot, man_desc, 11.8, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    my += sc(10.0, scale);
    let man_sw = draw::draw_switch(
        surf, text, x + pad, my, st.proxy_ui.manual_on, !ro, scale, clip_top, clip_bot, pal,
    );
    if !ro {
        push_hit_clipped(
            st,
            man_sw,
            clip_top,
            clip_bot,
            HitAction::ProxyToggleManual,
            CursorKind::Pointer,
        );
    }
    my += man_sw.h + sc(12.0, scale);

    let port_w = sc(96.0, scale);
    let gap = sc(10.0, scale);
    let host_w = (inner_w - port_w - gap).max(sc(120.0, scale));
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiBold).ascent_phys;
    draw::draw_text_clipped(
        surf, text, x + pad, my + asc, x + pad + host_w, clip_top, clip_bot, i18n::tr("Address"), 12.0,
        scale, FontRole::UiBold, pal.text,
    );
    draw::draw_text_clipped(
        surf, text, x + pad + host_w + gap, my + asc, x + pad + inner_w, clip_top, clip_bot, i18n::tr("Port"),
        12.0, scale, FontRole::UiBold, pal.text,
    );
    my += sc(20.0, scale);

    let man_en = !ro && st.proxy_ui.manual_on;
    let hf_r = Rect::new(x + pad, my, host_w, field_h);
    let pf_r = Rect::new(x + pad + host_w + gap, my, port_w, field_h);
    draw::draw_text_field(
        surf,
        text,
        hf_r,
        &st.proxy_ui.host,
        "proxy.example",
        st.focused_field == Some(FieldId::ProxyHost),
        man_en,
        !st.proxy_ui.host_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    draw::draw_text_field(
        surf,
        text,
        pf_r,
        &st.proxy_ui.port,
        "3128",
        st.focused_field == Some(FieldId::ProxyPort),
        man_en,
        !st.proxy_ui.host_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if man_en {
        push_hit_clipped(
            st,
            hf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyHost),
            CursorKind::Text,
        );
        push_hit_clipped(
            st,
            pf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyPort),
            CursorKind::Text,
        );
    }
    my += hf_r.h + sc(4.0, scale);
    if !st.proxy_ui.host_err.is_empty() {
        my = draw::draw_wrapped_text(
            surf, text, x + pad, my, inner_w, clip_top, clip_bot, &host_err_tr, 11.5,
            scale, FontRole::UiRegular, pal.error_text,
        );
    }
    my += sc(8.0, scale);

    my = draw::draw_wrapped_text(
        surf, text, x + pad, my, inner_w, clip_top, clip_bot, bypass_lbl, 12.0, scale,
        FontRole::UiRegular, pal.text,
    );
    my += sc(5.0, scale);
    let bf_r = Rect::new(x + pad, my, inner_w, sc(48.0, scale));
    draw::draw_text_field(
        surf,
        text,
        bf_r,
        &st.proxy_ui.bypass,
        i18n::tr("*.intra.example; 192.0.2.0/24"),
        st.focused_field == Some(FieldId::ProxyBypass),
        man_en,
        !st.proxy_ui.bypass_err.is_empty(),
        false,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if man_en {
        push_hit_clipped(
            st,
            bf_r,
            clip_top,
            clip_bot,
            HitAction::FocusField(FieldId::ProxyBypass),
            CursorKind::Text,
        );
    }
    my += bf_r.h + sc(10.0, scale);

    let local_r = draw::draw_checkbox(
        surf,
        text,
        x + pad,
        my,
        i18n::tr("Don't use the proxy server for local (intranet) addresses"),
        st.proxy_ui.bypass_local,
        man_en,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if man_en {
        push_hit_clipped(
            st,
            local_r,
            clip_top,
            clip_bot,
            HitAction::ProxyToggleLocal,
            CursorKind::Pointer,
        );
    }
    my += local_r.h + sc(14.0, scale);

    let save_lbl = i18n::tr("Save");
    let save_r = Rect::new(x + pad, my, pill_btn_width(text, save_lbl, 92.0, scale), btn_h);
    draw::draw_button(
        surf,
        text,
        save_r,
        save_lbl,
        !ro,
        is_hovered_clipped(st, save_r, clip_top, clip_bot),
        true,
        scale,
        clip_top,
        clip_bot,
        pal,
    );
    if !ro {
        push_hit_clipped(st, save_r, clip_top, clip_bot, HitAction::ProxySave, CursorKind::Pointer);
    }
    if st.proxy_ui.has_backup && !ro {
        let restore_lbl = i18n::tr("Restore previous");
        let u_w = pill_btn_width(text, restore_lbl, 138.0, scale);
        let u_r = Rect::new(save_r.x + save_r.w + sc(10.0, scale), my, u_w, btn_h);
        draw::draw_button(
            surf,
            text,
            u_r,
            restore_lbl,
            true,
            is_hovered_clipped(st, u_r, clip_top, clip_bot),
            false,
            scale,
            clip_top,
            clip_bot,
            pal,
        );
        push_hit_clipped(st, u_r, clip_top, clip_bot, HitAction::ProxyUndo, CursorKind::Pointer);
    }
    my += save_r.h + sc(12.0, scale);

    my = draw::draw_wrapped_text(
        surf, text, x + pad, my, inner_w, clip_top, clip_bot, foot_note, 11.4, scale,
        FontRole::UiRegular, pal.text_dim,
    );
    if !st.proxy_ui.status_msg.is_empty() {
        my += sc(6.0, scale);
        draw::draw_wrapped_text(
            surf, text, x + pad, my, inner_w, clip_top, clip_bot, &status_tr, 11.8,
            scale, FontRole::UiRegular, pal.text_dim,
        );
    }
    y + c2_h
}

fn render_adapters(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.page);

    let line_t = sc(1.0, scale).max(1);
    // Menubar on sidebar surface
    let mb_h = sc(28.0, scale);
    surf.fill_rect(0, 0, w, mb_h, pal.nav);
    surf.fill_rect(0, mb_h - line_t, w, line_t, pal.border);

    let mut mx = sc(8.0, scale);
    let mut add_menu = |label: &str, act: HitAction| {
        let lay = text.layout_line(label, 12.0, scale, FontRole::UiRegular);
        let mw = lay.width_phys + sc(18.0, scale);
        let r = Rect::new(mx, sc(3.0, scale), mw, mb_h - sc(6.0, scale));
        if is_hovered(st, r) {
            let rr = ModernTokens::radius_px(6, r.w, r.h, scale);
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rr, 0, mb_h, pal.tok.hover);
        }
        let menu_base = text.optical_baseline_y(r.y, r.h, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            r.x + sc(9.0, scale),
            menu_base,
            r.x + r.w,
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        st.menubar_rects.push((r.x, 0, r.w, mb_h));
        push_hit(st, r, act, CursorKind::Pointer);
        mx += mw + sc(2.0, scale);
    };
    add_menu(i18n::tr("View"), HitAction::MenuView);
    add_menu(i18n::tr("Help"), HitAction::MenuHelp);
    if !st.view_stack.is_empty() {
        let back_lbl = tr_text("‹ Back to Network Settings");
        let lay = text.layout_line(&back_lbl, 11.8, scale, FontRole::UiBold);
        let bw = lay.width_phys + sc(18.0, scale);
        let br = Rect::new(w - bw - sc(8.0, scale), sc(3.0, scale), bw, mb_h - sc(6.0, scale));
        if is_hovered(st, br) {
            let rr = ModernTokens::radius_px(999, br.w, br.h, scale);
            draw::fill_rounded_rect_clipped(
                surf, br.x, br.y, br.w, br.h, rr, 0, mb_h, pal.tok.accent_soft,
            );
        }
        let back_base = text.optical_baseline_y(br.y, br.h, 11.8, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            br.x + sc(9.0, scale),
            back_base,
            w,
            &back_lbl,
            11.8,
            scale,
            FontRole::UiBold,
            pal.link,
        );
        push_hit(st, br, HitAction::ReturnView, CursorKind::Pointer);
    }

    // Toolbar (auto-wraps onto a second row on narrow windows or longer translations)
    let sel_dev = st
        .adapter_selected_iface
        .as_deref()
        .and_then(|i| model::find_device(&st.snap, i))
        .cloned();
    let ro = st.gate.is_some();
    let has_sel = sel_dev.is_some();
    let has_prof = sel_dev
        .as_ref()
        .and_then(|d| model::profile_for_device(&st.snap, d))
        .is_some();
    let dis_label = if sel_dev.as_ref().map(|d| d.disabled).unwrap_or(false) {
        i18n::tr("Enable device")
    } else {
        i18n::tr("Disable device")
    };

    let tools: &[(&str, &str, bool, HitAction)] = &[
        (
            "network.tool-disable",
            dis_label,
            has_sel && !ro && sel_dev.as_ref().map(|d| d.managed).unwrap_or(false),
            HitAction::AdapterToolDisable,
        ),
        (
            "network.tool-diagnose",
            i18n::tr("Diagnose"),
            has_sel,
            HitAction::AdapterToolDiagnose,
        ),
        (
            "network.tool-rename",
            i18n::tr("Rename"),
            has_sel && !ro && has_prof,
            HitAction::AdapterToolRename,
        ),
        (
            "network.tool-status",
            i18n::tr("View status"),
            has_sel,
            HitAction::AdapterToolStatus,
        ),
        (
            "network.tool-properties",
            i18n::tr("Properties"),
            has_sel && has_prof,
            HitAction::AdapterToolProps,
        ),
    ];

    let tool_btn_h = sc(30.0, scale);
    let row_step = sc(34.0, scale);
    let mut tool_rects = Vec::with_capacity(tools.len());
    let mut tx = sc(10.0, scale);
    let mut row_idx = 0;
    for (_, label, _, _) in tools {
        let lay = text.layout_line(label, 11.8, scale, FontRole::UiRegular);
        let tw = sc(28.0, scale) + lay.width_phys + sc(12.0, scale);
        if tx > sc(10.0, scale) && tx + tw > w - sc(6.0, scale) {
            tx = sc(10.0, scale);
            row_idx += 1;
        }
        tool_rects.push((tx, row_idx, tw, lay));
        tx += tw + sc(6.0, scale);
    }

    let tb_y = mb_h;
    let tb_h = sc(10.0, scale) + (row_idx + 1) * row_step;
    surf.fill_rect(0, tb_y, w, tb_h, pal.nav);
    surf.fill_rect(0, tb_y + tb_h - line_t, w, line_t, pal.border);

    let tic = sc(15.0, scale) as u32;
    for ((slot, label, enabled, act), (rx, ridx, tw, _lay)) in tools.iter().zip(tool_rects) {
        let ry = tb_y + sc(5.0, scale) + ridx * row_step;
        let r = Rect::new(rx, ry, tw, tool_btn_h);
        let rr = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
        let hov = *enabled && is_hovered(st, r);
        if hov {
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rr, tb_y, tb_y + tb_h, pal.tok.hover);
            draw::stroke_rounded_rect_clipped(
                surf, r.x, r.y, r.w, r.h, rr, line_t, tb_y, tb_y + tb_h, pal.border_strong,
            );
        }
        let col = if *enabled { pal.text } else { pal.text_disabled };
        let ic_col = if *enabled {
            ensure_visible_on_bg(pal.accent, pal.nav, 3.5)
        } else {
            pal.text_disabled
        };
        if let Some(pix) = icons_cache.get(slot, tic, ic_col) {
            surf.blit_icon(r.x + sc(8.0, scale), r.y + (r.h - pix.h as i32) / 2, pix);
        }
        let tool_base = text.optical_baseline_y(r.y, r.h, 11.8, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            r.x + sc(28.0, scale),
            tool_base,
            r.x + r.w - sc(6.0, scale),
            label,
            11.8,
            scale,
            FontRole::UiRegular,
            col,
        );
        if *enabled {
            push_hit(st, r, act.clone(), CursorKind::Pointer);
        }
    }

    let mut body_y = tb_y + tb_h;
    let bmsg = banner_message(st);
    body_y += draw_banner(surf, text, (0, body_y, w), &bmsg, pal, scale);

    let devs: Vec<_> = model::visible_devices(&st.snap, st.show_hidden_adapters)
        .into_iter()
        .cloned()
        .collect();
    let sb_w = sc(12.0, scale);
    let clip_top = body_y;
    let clip_bot = h;
    st.viewport_h = (h - body_y).max(1);

    if st.adapters_view == "details" {
        let pad = sc(14.0, scale);
        let card_x = pad;
        let card_y = body_y + pad;
        let card_w = (w - 2 * pad - sb_w).max(200);
        let card_h = (h - card_y - pad).max(80);
        draw::draw_card_clipped(
            surf,
            Rect::new(card_x, card_y, card_w, card_h),
            body_y,
            h,
            scale,
            &pal.tok,
        );

        let hdr_h = sc(30.0, scale);
        let hdr_r = ModernTokens::radius_px(pal.tok.r_card, card_w, hdr_h * 2, scale);
        draw::fill_rounded_rect_clipped(
            surf,
            card_x + line_t,
            card_y + line_t,
            card_w - 2 * line_t,
            hdr_h,
            hdr_r,
            card_y,
            card_y + hdr_h,
            pal.card2,
        );
        surf.fill_rect(card_x + line_t, card_y + hdr_h, card_w - 2 * line_t, line_t, pal.border);

        let cw = details_column_widths(card_w - sc(24.0, scale), scale);
        let cols = [
            (i18n::tr("Name"), cw[0]),
            (i18n::tr("Status"), cw[1]),
            (i18n::tr("Device name"), cw[2]),
            (i18n::tr("Connectivity"), cw[3]),
            (i18n::tr("Kind"), cw[4]),
        ];
        let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiBold).ascent_phys;
        let mut cx = card_x + sc(12.0, scale);
        for &(cname, cw) in &cols {
            surf.draw_text(
                text,
                cx,
                card_y + (hdr_h + asc) / 2 - sc(1.0, scale),
                (cx + cw - sc(6.0, scale)).min(card_x + card_w),
                cname,
                11.8,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            cx += cw;
        }
        let rows_top = card_y + hdr_h + line_t;
        let rows_bot = card_y + card_h - line_t;
        st.viewport_h = (rows_bot - rows_top).max(1);
        let row_h = sc(32.0, scale);
        let row_ic = sc(16.0, scale) as u32;
        let mut ry = rows_top + sc(4.0, scale) - st.scroll_y;
        let r_asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
        for d in &devs {
            let r = Rect::new(card_x + sc(6.0, scale), ry, card_w - sc(12.0, scale), row_h);
            let rr = ModernTokens::radius_px(8, r.w, r.h, scale);
            let is_sel = st.adapter_selected_iface.as_deref() == Some(d.iface.as_str());
            if is_sel {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, rows_top, rows_bot, pal.tile_sel,
                );
            } else if is_hovered_clipped(st, r, rows_top, rows_bot) {
                draw::fill_rounded_rect_clipped(
                    surf, r.x, r.y, r.w, r.h, rr, rows_top, rows_bot, pal.hover_list,
                );
            }
            if let Some(pix) = icons_cache.get(icons::adapter_slot(d, None), row_ic, pal.text) {
                draw::blit_icon_clipped(
                    surf,
                    r.x + sc(8.0, scale),
                    ry + (row_h - pix.h as i32) / 2,
                    rows_top,
                    rows_bot,
                    pix,
                );
            }
            let vals = [
                tr_text(&model::tile_name(&st.snap, d)).into_owned(),
                tr_text(&model::adapter_status_line(d)).into_owned(),
                if d.description.is_empty() {
                    d.iface.clone()
                } else {
                    d.description.clone()
                },
                if d.state == K::ACTIVATED {
                    tr_text(model::ip_connectivity_text(d, 4)).into_owned()
                } else {
                    String::new()
                },
                if d.usb_tether.is_some() {
                    tr_text("Cellular · Metered").into_owned()
                } else {
                    tr_text(&K::kind_word(&d.kind)).into_owned()
                },
            ];
            let mut rx = card_x + sc(12.0, scale);
            for (i, (_, cw)) in cols.iter().enumerate() {
                let x_off = if i == 0 { sc(24.0, scale) } else { 0 };
                let elided = text.elide_right(
                    &vals[i],
                    *cw - x_off - sc(8.0, scale),
                    11.8,
                    scale,
                    FontRole::UiRegular,
                );
                draw::draw_text_clipped(
                    surf,
                    text,
                    rx + x_off,
                    ry + (row_h + r_asc) / 2 - sc(2.0, scale),
                    (rx + *cw - sc(6.0, scale)).min(card_x + card_w - sc(8.0, scale)),
                    rows_top,
                    rows_bot,
                    &elided,
                    11.8,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                rx += *cw;
            }
            push_hit_clipped(
                st,
                r,
                rows_top,
                rows_bot,
                HitAction::AdapterSelect(d.iface.clone()),
                CursorKind::Pointer,
            );
            ry += row_h;
        }
        st.content_h = (devs.len() as i32) * row_h + sc(8.0, scale);
        let sb_rect = Rect::new(w - sb_w, rows_top, sb_w, st.viewport_h);
        if let Some(sb) = draw::draw_scrollbar(
            surf,
            sb_rect.x,
            sb_rect.y,
            sb_rect.w,
            sb_rect.h,
            st.content_h,
            st.scroll_y,
            st.scroll_dragging || is_hovered(st, sb_rect),
            scale,
            pal,
        ) {
            st.scroll_track = sb_rect;
            st.scroll_thumb = Some(Rect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h));
            st.vscroll = Some(sb);
        }
    } else {
        // Elevated 12 lpx adapter cards grid
        let tile_w = sc(274.0, scale);
        let tile_h = sc(72.0, scale);
        let gap_x = sc(12.0, scale);
        let gap_y = sc(12.0, scale);
        let pad = sc(16.0, scale);
        let usable_w = (w - sb_w - pad).max(tile_w);
        let cols_n = (usable_w / (tile_w + gap_x)).max(1);
        let ic_sz = sc(32.0, scale) as u32;
        let asc = text.layout_line("Ag", 12.2, scale, FontRole::UiBold).ascent_phys;
        let lh = sc(16.5, scale);

        for (idx, d) in devs.iter().enumerate() {
            let col = (idx as i32) % cols_n;
            let row = (idx as i32) / cols_n;
            let tx = pad + col * (tile_w + gap_x);
            let ty = body_y + pad + row * (tile_h + gap_y) - st.scroll_y;
            let r = Rect::new(tx, ty, tile_w, tile_h);
            let is_sel = st.adapter_selected_iface.as_deref() == Some(d.iface.as_str());
            let hov = is_hovered_clipped(st, r, clip_top, clip_bot);
            if is_sel {
                draw::draw_card_tinted_clipped(
                    surf,
                    r,
                    pal.tile_sel,
                    pal.tile_sel_line,
                    clip_top,
                    clip_bot,
                    scale,
                    &pal.tok,
                );
            } else if hov {
                draw::draw_card_tinted_clipped(
                    surf,
                    r,
                    pal.tok.hover,
                    pal.border_strong,
                    clip_top,
                    clip_bot,
                    scale,
                    &pal.tok,
                );
            } else {
                draw::draw_card_clipped(surf, r, clip_top, clip_bot, scale, &pal.tok);
            }

            let well_sz = sc(44.0, scale);
            let well_x = r.x + sc(12.0, scale);
            let well_y = r.y + (tile_h - well_sz) / 2;
            let well_r = ModernTokens::radius_px(10, well_sz, well_sz, scale);
            let well_bg = if d.state == K::ACTIVATED {
                pal.green_bg
            } else {
                pal.card2
            };
            draw::fill_rounded_rect_clipped(
                surf, well_x, well_y, well_sz, well_sz, well_r, clip_top, clip_bot, well_bg,
            );
            let ic_col = if d.state == K::ACTIVATED {
                ensure_visible_on_bg(pal.green, well_bg, 3.5)
            } else {
                pal.text_dim
            };
            if let Some(pix) = icons_cache.get(icons::adapter_slot(d, None), ic_sz, ic_col) {
                draw::blit_icon_clipped(
                    surf,
                    well_x + (well_sz - pix.w as i32) / 2,
                    well_y + (well_sz - pix.h as i32) / 2,
                    clip_top,
                    clip_bot,
                    pix,
                );
            }
            let text_x = well_x + well_sz + sc(12.0, scale);
            let max_tw = (r.x + r.w - text_x - sc(10.0, scale)).max(40);
            let line1 = tr_text(&model::tile_name(&st.snap, d)).into_owned();
            let line2 = tr_text(&model::adapter_status_line(d)).into_owned();
            let line3 = if d.description.is_empty() {
                d.iface.clone()
            } else {
                d.description.clone()
            };
            if d.usb_tether.is_some() && st.adapter_renaming_iface.as_deref() != Some(d.iface.as_str()) {
                let y0 = r.y + sc(7.0, scale);
                let e1 = text.elide_right(&line1, max_tw, 12.2, scale, FontRole::UiBold);
                draw::draw_text_clipped(
                    surf, text, text_x, y0 + asc, text_x + max_tw, clip_top, clip_bot, &e1, 12.2,
                    scale, FontRole::UiBold, pal.text,
                );
                let cell_lbl = tr_text("Cellular · Metered").into_owned();
                let cell_w = draw::measure_status_pill_w(text, &cell_lbl, false, scale).min(max_tw);
                let cell_h = sc(18.0, scale);
                let cell_r = Rect::new(text_x, y0 + sc(17.0, scale), cell_w, cell_h);
                draw::draw_status_pill(
                    surf,
                    text,
                    cell_r,
                    &cell_lbl,
                    pal.yellow_bg,
                    pal.yellow_line,
                    ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
                    None,
                    scale,
                    clip_top,
                    clip_bot,
                );
                let foot_line = format!("{line2} · {}", d.iface);
                let e3 = text.elide_right(&foot_line, max_tw, 11.2, scale, FontRole::UiRegular);
                draw::draw_text_clipped(
                    surf,
                    text,
                    text_x,
                    y0 + sc(39.0, scale) + asc,
                    text_x + max_tw,
                    clip_top,
                    clip_bot,
                    &e3,
                    11.2,
                    scale,
                    FontRole::UiRegular,
                    if d.state == K::ACTIVATED {
                        ensure_visible_on_bg(pal.green, pal.card, 4.5)
                    } else {
                        pal.text_dim
                    },
                );
            } else {
                let y0 = r.y + sc(10.0, scale);
                if st.adapter_renaming_iface.as_deref() == Some(d.iface.as_str()) {
                    let edit_r = Rect::new(text_x, y0 - sc(2.0, scale), max_tw, sc(24.0, scale));
                    draw::draw_text_field(
                        surf, text, edit_r, &st.adapter_rename_buf, "", true, true, false, false,
                        scale, clip_top, clip_bot, pal,
                    );
                } else {
                    let e1 = text.elide_right(&line1, max_tw, 12.2, scale, FontRole::UiBold);
                    draw::draw_text_clipped(
                        surf, text, text_x, y0 + asc, text_x + max_tw, clip_top, clip_bot, &e1, 12.2,
                        scale, FontRole::UiBold, pal.text,
                    );
                }
                let e2 = text.elide_right(&line2, max_tw, 11.4, scale, FontRole::UiRegular);
                let e3 = text.elide_right(&line3, max_tw, 11.2, scale, FontRole::UiRegular);
                draw::draw_text_clipped(
                    surf,
                    text,
                    text_x,
                    y0 + lh + asc,
                    text_x + max_tw,
                    clip_top,
                    clip_bot,
                    &e2,
                    11.4,
                    scale,
                    FontRole::UiRegular,
                    if d.state == K::ACTIVATED {
                        ensure_visible_on_bg(pal.green, pal.card, 4.5)
                    } else {
                        pal.text_dim
                    },
                );
                draw::draw_text_clipped(
                    surf, text, text_x, y0 + lh * 2 + asc, text_x + max_tw, clip_top, clip_bot, &e3,
                    11.2, scale, FontRole::UiRegular, pal.text_dim,
                );
            }
            push_hit_clipped(
                st,
                r,
                clip_top,
                clip_bot,
                HitAction::AdapterSelect(d.iface.clone()),
                CursorKind::Pointer,
            );
        }
        let rows_n = ((devs.len() as i32) + cols_n - 1) / cols_n;
        st.content_h = pad * 2 + rows_n * (tile_h + gap_y);
        let sb_rect = Rect::new(w - sb_w, body_y, sb_w, st.viewport_h);
        if let Some(sb) = draw::draw_scrollbar(
            surf,
            sb_rect.x,
            sb_rect.y,
            sb_rect.w,
            sb_rect.h,
            st.content_h,
            st.scroll_y,
            st.scroll_dragging || is_hovered(st, sb_rect),
            scale,
            pal,
        ) {
            st.scroll_track = sb_rect;
            st.scroll_thumb = Some(Rect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h));
            st.vscroll = Some(sb);
        }
    }
}

fn render_status_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = w - 2 * pad;
    let btn_h = sc(30.0, scale);
    let dev = model::find_device(&st.snap, iface).cloned();

    // Connection elevated card
    let is_wifi = dev.as_ref().map(|d| d.kind == "wifi").unwrap_or(false);
    let conn_h = sc(if is_wifi { 220.0 } else { 184.0 }, scale);
    let conn_r = Rect::new(pad, pad, iw, conn_h);
    draw::draw_groupbox(surf, text, conn_r, i18n::tr("Connection"), pal.page, scale, 0, h, pal);

    let mut rows: Vec<(&str, String)> = Vec::new();
    if let Some(ref d) = dev {
        let on = d.state == K::ACTIVATED;
        rows.push((
            i18n::tr("IPv4 Connectivity:"),
            if on {
                tr_text(model::ip_connectivity_text(d, 4)).into_owned()
            } else {
                i18n::tr("No network access").to_string()
            },
        ));
        rows.push((
            i18n::tr("IPv6 Connectivity:"),
            if on {
                tr_text(model::ip_connectivity_text(d, 6)).into_owned()
            } else {
                i18n::tr("No network access").to_string()
            },
        ));
        let media = if on {
            i18n::tr("Enabled").to_string()
        } else if d.disabled {
            i18n::tr("Disabled").to_string()
        } else {
            tr_text(&model::device_state_text(d)).into_owned()
        };
        rows.push((i18n::tr("Media State:"), media));
        if is_wifi {
            let ap = d.networks.iter().find(|n| n.connected);
            rows.push((i18n::tr("SSID:"), ap.map(|a| a.ssid.clone()).unwrap_or_default()));
            rows.push((
                i18n::tr("Signal Quality:"),
                ap.map(|a| format!("{}%", a.strength)).unwrap_or_default(),
            ));
        }
        let elapsed = st.status_started.elapsed().as_secs_f64();
        let dur = if on {
            d.age
                .map(|a| tr_duration(&linkinfo::duration_text(Some(a + elapsed))))
                .unwrap_or_default()
        } else {
            String::new()
        };
        rows.push((i18n::tr("Duration:"), dur));
        rows.push((
            i18n::tr("Speed:"),
            if on {
                tr_speed(&model::speed_text(d.speed))
            } else {
                String::new()
            },
        ));
    } else {
        rows.push((i18n::tr("Media State:"), i18n::tr("The adapter is gone").to_string()));
    }

    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let mut ry = conn_r.y + sc(34.0, scale);
    let max_key_w = rows
        .iter()
        .map(|(k, _)| text.layout_line(k, 12.0, scale, FontRole::UiRegular).width_phys)
        .max()
        .unwrap_or(0);
    let col2_x = (conn_r.x + sc(28.0, scale) + max_key_w)
        .max(conn_r.x + sc(166.0, scale))
        .min(conn_r.x + conn_r.w / 2 + sc(30.0, scale));
    for (k, v) in &rows {
        surf.draw_text(
            text,
            conn_r.x + sc(14.0, scale),
            ry + asc,
            col2_x - sc(6.0, scale),
            k,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        surf.draw_text(
            text,
            col2_x,
            ry + asc,
            conn_r.x + conn_r.w - sc(12.0, scale),
            v,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        ry += sc(21.0, scale);
    }
    let det_lbl = i18n::tr("Details…");
    let det_r = Rect::new(
        conn_r.x + sc(14.0, scale),
        conn_r.y + conn_h - sc(40.0, scale),
        pill_btn_width(text, det_lbl, 118.0, scale),
        sc(28.0, scale),
    );
    let det_en = dev.as_ref().map(|d| d.state == K::ACTIVATED).unwrap_or(false);
    draw::draw_button(
        surf, text, det_r, det_lbl, det_en, is_hovered(st, det_r), false, scale, 0, h, pal,
    );
    if det_en {
        push_hit(
            st,
            det_r,
            HitAction::StatusOpenDetails(iface.to_string()),
            CursorKind::Pointer,
        );
    }

    // Activity elevated card
    let act_y = conn_r.y + conn_h + sc(12.0, scale);
    let act_h = sc(108.0, scale);
    let act_r = Rect::new(pad, act_y, iw, act_h);
    draw::draw_groupbox(surf, text, act_r, i18n::tr("Activity"), pal.page, scale, 0, h, pal);

    let live_stats = dev
        .as_ref()
        .map(|d| {
            let live = linkinfo::stats(if d.ip_iface.is_empty() {
                &d.iface
            } else {
                &d.ip_iface
            });
            if live.rx_bytes.is_some() || live.tx_bytes.is_some() {
                live
            } else {
                d.stats.clone()
            }
        })
        .unwrap_or_default();

    let sent_lbl = i18n::tr("Sent");
    let recv_lbl = i18n::tr("Received");
    let recv_w = text
        .layout_line(recv_lbl, 12.0, scale, FontRole::UiRegular)
        .width_phys;
    let recv_col = act_r.x + iw - sc(16.0, scale);
    let sent_col = (recv_col - recv_w.max(sc(96.0, scale)) - sc(26.0, scale))
        .min(act_r.x + iw - sc(144.0, scale));
    let ay0 = act_r.y + sc(34.0, scale);
    surf.draw_text(
        text,
        act_r.x + sc(14.0, scale),
        ay0 + sc(22.0, scale) + asc,
        sent_col,
        i18n::tr("Bytes:"),
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    surf.draw_text(
        text,
        act_r.x + sc(14.0, scale),
        ay0 + sc(44.0, scale) + asc,
        sent_col,
        i18n::tr("Packets:"),
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    let mut draw_right = |rx: i32, y_pos: i32, s: &str, col: Rgb| {
        let lay = text.layout_line(s, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            rx - lay.width_phys,
            y_pos + asc,
            rx + 2,
            s,
            12.0,
            scale,
            FontRole::UiRegular,
            col,
        );
    };
    draw_right(sent_col, ay0, sent_lbl, pal.text_dim);
    draw_right(recv_col, ay0, recv_lbl, pal.text_dim);
    draw_right(
        sent_col,
        ay0 + sc(22.0, scale),
        &model::format_num(live_stats.tx_bytes.unwrap_or(0)),
        pal.text,
    );
    draw_right(
        recv_col,
        ay0 + sc(22.0, scale),
        &model::format_num(live_stats.rx_bytes.unwrap_or(0)),
        pal.text,
    );
    draw_right(
        sent_col,
        ay0 + sc(44.0, scale),
        &model::format_num(live_stats.tx_packets.unwrap_or(0)),
        pal.text,
    );
    draw_right(
        recv_col,
        ay0 + sc(44.0, scale),
        &model::format_num(live_stats.rx_packets.unwrap_or(0)),
        pal.text,
    );

    // Action buttons: Properties | Disable | Diagnose
    let brow_y = act_r.y + act_h + sc(14.0, scale);
    let prop_lbl = i18n::tr("Properties");
    let dis_lbl = i18n::tr("Disable");
    let diag_lbl = i18n::tr("Diagnose");
    let pw = pill_btn_width(text, prop_lbl, 96.0, scale);
    let dw = pill_btn_width(text, dis_lbl, 92.0, scale);
    let gw = pill_btn_width(text, diag_lbl, 96.0, scale);
    let bgap = sc(8.0, scale);
    let p_r = Rect::new(pad, brow_y, pw, btn_h);
    let d_r = Rect::new(p_r.x + pw + bgap, brow_y, dw, btn_h);
    let g_r = Rect::new(d_r.x + dw + bgap, brow_y, gw, btn_h);
    let has_prof = dev
        .as_ref()
        .and_then(|d| model::profile_for_device(&st.snap, d))
        .is_some();
    let can_dis = st.gate.is_none()
        && dev
            .as_ref()
            .map(|d| d.managed && !d.disabled)
            .unwrap_or(false);
    draw::draw_button(
        surf, text, p_r, prop_lbl, has_prof, is_hovered(st, p_r), false, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, d_r, dis_lbl, can_dis, is_hovered(st, d_r), false, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, g_r, diag_lbl, dev.is_some(), is_hovered(st, g_r), false, scale, 0, h, pal,
    );
    if has_prof {
        push_hit(st, p_r, HitAction::StatusOpenProps(iface.to_string()), CursorKind::Pointer);
    }
    if can_dis {
        push_hit(st, d_r, HitAction::StatusDisable(iface.to_string()), CursorKind::Pointer);
    }
    if dev.is_some() {
        push_hit(st, g_r, HitAction::StatusDiagnose(iface.to_string()), CursorKind::Pointer);
    }

    // Close primary pill
    let close_lbl = i18n::tr("Close");
    let close_w = pill_btn_width(text, close_lbl, 96.0, scale);
    let close_r = Rect::new(w - pad - close_w, h - sc(44.0, scale), close_w, btn_h);
    draw::draw_button(
        surf, text, close_r, close_lbl, true, is_hovered(st, close_r), true, scale, 0, h, pal,
    );
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_details_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let line_t = sc(1.0, scale).max(1);
    let head_y = draw_section_title(
        surf,
        text,
        pad,
        pad,
        w - 2 * pad,
        0,
        h,
        i18n::tr("Network Connection Details"),
        scale,
        pal,
    );

    let list_y = head_y + sc(2.0, scale);
    let list_h = (h - list_y - sc(56.0, scale)).max(80);
    let list_w = w - 2 * pad;
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, list_y, list_w, list_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let hdr_h = sc(28.0, scale);
    let hdr_r = ModernTokens::radius_px(pal.tok.r_card, list_w, hdr_h * 2, scale);
    draw::fill_rounded_rect_clipped(
        surf,
        pad + line_t,
        list_y + line_t,
        list_w - 2 * line_t,
        hdr_h,
        hdr_r,
        list_y,
        list_y + hdr_h,
        pal.card2,
    );
    surf.fill_rect(pad + line_t, list_y + hdr_h, list_w - 2 * line_t, line_t, pal.border);

    let raw_rows = model::find_device(&st.snap, iface)
        .map(model::detail_rows)
        .unwrap_or_else(|| vec![("The adapter is gone".into(), String::new())]);
    let rows: Vec<(String, String)> = raw_rows
        .into_iter()
        .map(|(k, v)| {
            let tv = tr_detail_val(&k, &v).into_owned();
            let tk = tr_detail_key(&k).into_owned();
            (tk, tv)
        })
        .collect();
    let max_k_w = rows
        .iter()
        .map(|(k, _)| text.layout_line(k, 11.8, scale, FontRole::UiRegular).width_phys)
        .max()
        .unwrap_or(0);
    let col0_w = (max_k_w + sc(24.0, scale))
        .max(sc(224.0, scale))
        .min((list_w * 52) / 100);
    let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiBold).ascent_phys;
    surf.draw_text(
        text,
        pad + sc(12.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + col0_w,
        i18n::tr("Property"),
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );
    surf.draw_text(
        text,
        pad + col0_w + sc(8.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + list_w - sc(12.0, scale),
        i18n::tr("Value"),
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );
    let row_h = sc(24.0, scale);
    let clip_top = list_y + hdr_h + line_t;
    let clip_bot = list_y + list_h - line_t;
    let sb_w = sc(10.0, scale);
    st.viewport_h = (clip_bot - clip_top).max(1);
    st.content_h = (rows.len() as i32) * row_h + sc(8.0, scale);

    let mut ry = clip_top + sc(4.0, scale) - st.scroll_y;
    let r_asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
    for (k, v) in &rows {
        draw::draw_text_clipped(
            surf,
            text,
            pad + sc(12.0, scale),
            ry + sc(4.0, scale) + r_asc,
            pad + col0_w - sc(4.0, scale),
            clip_top,
            clip_bot,
            k,
            11.8,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        draw::draw_text_clipped(
            surf,
            text,
            pad + col0_w + sc(8.0, scale),
            ry + sc(4.0, scale) + r_asc,
            pad + list_w - sb_w - sc(8.0, scale),
            clip_top,
            clip_bot,
            v,
            11.8,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        ry += row_h;
    }

    let sb_rect = Rect::new(pad + list_w - sb_w - sc(2.0, scale), clip_top, sb_w, st.viewport_h);
    if let Some(sb) = draw::draw_scrollbar(
        surf,
        sb_rect.x,
        sb_rect.y,
        sb_rect.w,
        sb_rect.h,
        st.content_h,
        st.scroll_y,
        st.scroll_dragging || is_hovered(st, sb_rect),
        scale,
        pal,
    ) {
        st.scroll_track = sb_rect;
        st.scroll_thumb = Some(Rect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h));
        st.vscroll = Some(sb);
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let copy_lbl = i18n::tr("Copy");
    let close_lbl = i18n::tr("Close");
    let copy_r = Rect::new(pad, by, pill_btn_width(text, copy_lbl, 88.0, scale), btn_h);
    let close_w = pill_btn_width(text, close_lbl, 92.0, scale);
    let close_r = Rect::new(w - pad - close_w, by, close_w, btn_h);
    draw::draw_button(surf, text, copy_r, copy_lbl, true, is_hovered(st, copy_r), false, scale, 0, h, pal);
    draw::draw_button(surf, text, close_r, close_lbl, true, is_hovered(st, close_r), true, scale, 0, h, pal);
    push_hit(st, copy_r, HitAction::DetailsCopy, CursorKind::Pointer);
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_properties_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    profile_path: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let pane_w = w - 2 * pad;
    let pane_h = (h - pad - sc(56.0, scale)).max(200);
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, pad, pane_w, pane_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let ix = pad + sc(16.0, scale);
    let iw = pane_w - sc(32.0, scale);
    let mut y = pad + sc(16.0, scale);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiBold).ascent_phys;

    surf.draw_text(
        text,
        ix,
        y + asc,
        ix + iw,
        i18n::tr("Connect using:"),
        12.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    y += sc(22.0, scale);

    let prof = model::find_profile(&st.snap, profile_path).cloned();
    let dev = model::device_of_profile(&st.snap, profile_path).cloned();
    let slot = dev
        .as_ref()
        .map(|d| icons::adapter_slot(d, None))
        .unwrap_or("network.adapter-other");
    if let Some(pix) = icons_cache.get(
        slot,
        sc(28.0, scale) as u32,
        ensure_visible_on_bg(pal.accent, pal.card, 3.5),
    ) {
        surf.blit_icon(ix, y, pix);
    }
    let using_txt = if let Some(ref d) = dev {
        if d.description.is_empty() {
            d.iface.clone()
        } else {
            format!("{}  ({})", d.description, d.iface)
        }
    } else {
        prof.as_ref()
            .filter(|p| !p.interface.is_empty())
            .map(|p| p.interface.clone())
            .unwrap_or_else(|| i18n::tr("any matching adapter").to_string())
    };
    let u_elided = text.elide_right(&using_txt, iw - sc(38.0, scale), 12.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        ix + sc(38.0, scale),
        y + sc(7.0, scale) + asc,
        ix + iw,
        &u_elided,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    y += sc(36.0, scale);

    let btn_h = sc(28.0, scale);
    let has_link = prof
        .as_ref()
        .and_then(|p| K::link_section(&p.prof_type))
        .is_some();
    if has_link {
        let cfg_lbl = i18n::tr("Configure…");
        let cw = pill_btn_width(text, cfg_lbl, 112.0, scale);
        let cfg_r = Rect::new(ix + iw - cw, y, cw, btn_h);
        draw::draw_button(
            surf, text, cfg_r, cfg_lbl, true, is_hovered(st, cfg_r), false, scale, 0, h, pal,
        );
        push_hit(st, cfg_r, HitAction::PropsOpenConfigure, CursorKind::Pointer);
        y += btn_h + sc(10.0, scale);
    }

    surf.draw_text(
        text,
        ix,
        y + asc,
        ix + iw,
        i18n::tr("This connection uses the following items:"),
        12.0,
        scale,
        FontRole::UiBold,
        pal.text,
    );
    y += sc(22.0, scale);

    let list_h = sc(124.0, scale);
    let lr = ModernTokens::radius_px(pal.tok.r_input, iw, list_h, scale);
    draw::fill_rounded_rect_clipped(surf, ix, y, iw, list_h, lr, 0, h, pal.card2);
    draw::stroke_rounded_rect_clipped(
        surf,
        ix,
        y,
        iw,
        list_h,
        lr,
        sc(1.0, scale).max(1),
        0,
        h,
        pal.border,
    );

    let pe = st.props_edit.clone();
    let is_eth = prof
        .as_ref()
        .map(|p| p.prof_type == "802-3-ethernet")
        .unwrap_or(true);
    let sel_idx = pe.as_ref().map(|e| e.selected_item).unwrap_or(0);
    let mut iy = y + sc(6.0, scale);
    for (idx, &(key, raw_label, _desc)) in K::PROP_ITEMS.iter().enumerate() {
        if key == "lldp" && !is_eth {
            continue;
        }
        let (label, _) = tr_prop_item(key, raw_label, _desc);
        let r = Rect::new(ix + sc(4.0, scale), iy, iw - sc(8.0, scale), sc(30.0, scale));
        let rr = ModernTokens::radius_px(8, r.w, r.h, scale);
        if idx == sel_idx {
            draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rr, 0, h, pal.tile_sel);
            draw::stroke_rounded_rect_clipped(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                rr,
                sc(1.0, scale).max(1),
                0,
                h,
                pal.tile_sel_line,
            );
        }
        let checked = pe
            .as_ref()
            .map(|e| match idx {
                0 => e.ipv4_enabled,
                1 => e.ipv6_enabled,
                _ => e.lldp_enabled,
            })
            .unwrap_or(idx < 2);
        let cb_r = draw::draw_checkbox(
            surf,
            text,
            r.x + sc(8.0, scale),
            r.y + sc(3.0, scale),
            label,
            checked,
            true,
            scale,
            0,
            h,
            pal,
        );
        let box_only = Rect::new(cb_r.x, cb_r.y, sc(22.0, scale), cb_r.h);
        push_hit(st, r, HitAction::PropsSelectItem(idx), CursorKind::Pointer);
        push_hit(st, box_only, HitAction::PropsToggleItem(idx), CursorKind::Pointer);
        iy += sc(32.0, scale);
    }
    y += list_h + sc(10.0, scale);

    let prop_btn_lbl = i18n::tr("Properties");
    let pw = pill_btn_width(text, prop_btn_lbl, 104.0, scale);
    let prop_btn = Rect::new(ix + iw - pw, y, pw, btn_h);
    let can_item_props = sel_idx < 2;
    draw::draw_button(
        surf,
        text,
        prop_btn,
        prop_btn_lbl,
        can_item_props,
        is_hovered(st, prop_btn),
        false,
        scale,
        0,
        h,
        pal,
    );
    if can_item_props {
        push_hit(st, prop_btn, HitAction::PropsOpenItem(sel_idx), CursorKind::Pointer);
    }
    y += btn_h + sc(10.0, scale);

    // Description sub-card
    let desc_txt = K::PROP_ITEMS
        .get(sel_idx)
        .map(|&(k, lbl, d)| tr_prop_item(k, lbl, d).1)
        .unwrap_or("");
    let desc_need_h =
        draw::measure_wrapped_height(text, desc_txt, iw - sc(24.0, scale), 11.6, scale, FontRole::UiRegular)
            + sc(20.0, scale);
    let desc_h = desc_need_h.max(sc(68.0, scale));
    let desc_r = Rect::new(ix, y, iw, desc_h);
    let dr = ModernTokens::radius_px(pal.tok.r_input, desc_r.w, desc_r.h, scale);
    draw::fill_rounded_rect_clipped(surf, desc_r.x, desc_r.y, desc_r.w, desc_r.h, dr, 0, h, pal.card2);
    draw::stroke_rounded_rect_clipped(
        surf,
        desc_r.x,
        desc_r.y,
        desc_r.w,
        desc_r.h,
        dr,
        sc(1.0, scale).max(1),
        0,
        h,
        pal.border,
    );
    draw::draw_wrapped_text(
        surf,
        text,
        desc_r.x + sc(12.0, scale),
        desc_r.y + sc(10.0, scale),
        iw - sc(24.0, scale),
        0,
        h,
        desc_txt,
        11.6,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    y += desc_h + sc(12.0, scale);

    let auto_on = pe.as_ref().map(|e| e.autoconnect).unwrap_or(true);
    let met_on = pe.as_ref().map(|e| e.metered).unwrap_or(false);
    let ac_r = draw::draw_checkbox(
        surf, text, ix, y, i18n::tr("Connect automatically"), auto_on, true, scale, 0, h, pal,
    );
    push_hit(st, ac_r, HitAction::PropsToggleAutoConnect, CursorKind::Pointer);
    y += ac_r.h + sc(4.0, scale);
    let mt_r = draw::draw_checkbox(
        surf, text, ix, y, i18n::tr("Set as metered connection"), met_on, true, scale, 0, h, pal,
    );
    push_hit(st, mt_r, HitAction::PropsToggleMetered, CursorKind::Pointer);

    // OK / Cancel pills
    let fbtn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let can_ok = st.gate.is_none();
    let ok_lbl = i18n::tr("OK");
    let canc_lbl = i18n::tr("Cancel");
    let cw = pill_btn_width(text, canc_lbl, 94.0, scale);
    let ow = pill_btn_width(text, ok_lbl, 94.0, scale);
    let cancel_r = Rect::new(w - pad - cw, by, cw, fbtn_h);
    let ok_r = Rect::new(cancel_r.x - ow - sc(8.0, scale), by, ow, fbtn_h);
    draw::draw_button(surf, text, ok_r, ok_lbl, can_ok, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(
        surf, text, cancel_r, canc_lbl, true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_ok {
        push_hit(st, ok_r, HitAction::PropsOk, CursorKind::Pointer);
    }
    push_hit(
        st,
        cancel_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_ip_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    _profile_path: &str,
    fam: u8,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let mut y = pad;
    let iw = w - 2 * pad;

    y = draw::draw_wrapped_text(
        surf,
        text,
        pad,
        y,
        iw,
        0,
        h,
        i18n::tr("Settings can come from the network automatically. Otherwise enter the values your network uses (ask whoever runs the network)."),
        11.8,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    y += sc(12.0, scale);

    let Some(ie) = st.ip_edit.clone() else {
        return;
    };

    // Card 1: IP Address settings
    let box_h = sc(182.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, box_h), 0, h, scale, &pal.tok);
    let mut iy = y + sc(12.0, scale);
    let auto_lbl = if fam == 4 {
        i18n::tr("Obtain an IP address automatically")
    } else {
        i18n::tr("Obtain an IPv6 address automatically")
    };
    let man_lbl = if fam == 4 {
        i18n::tr("Use the following IP address:")
    } else {
        i18n::tr("Use the following IPv6 address:")
    };
    let r1 = draw::draw_radio(
        surf, text, pad + sc(14.0, scale), iy, auto_lbl, ie.form.auto, true, scale, 0, h, pal,
    );
    push_hit(st, r1, HitAction::IpSetAuto(true), CursorKind::Pointer);
    iy += r1.h + sc(4.0, scale);
    let r2 = draw::draw_radio(
        surf, text, pad + sc(14.0, scale), iy, man_lbl, !ie.form.auto, true, scale, 0, h, pal,
    );
    push_hit(st, r2, HitAction::IpSetAuto(false), CursorKind::Pointer);
    iy += r2.h + sc(10.0, scale);

    let lbl_ip_addr = if fam == 4 {
        i18n::tr("IP address:")
    } else {
        i18n::tr("IPv6 address:")
    };
    let lbl_ip_mask = if fam == 4 {
        i18n::tr("Subnet mask:")
    } else {
        i18n::tr("Subnet prefix length:")
    };
    let lbl_ip_gw = i18n::tr("Default gateway:");
    let lbl_dns1 = i18n::tr("Preferred DNS server:");
    let lbl_dns2 = i18n::tr("Alternate DNS server:");
    let max_lbl_w = [lbl_ip_addr, lbl_ip_mask, lbl_ip_gw, lbl_dns1, lbl_dns2]
        .iter()
        .map(|l| text.layout_line(l, 12.0, scale, FontRole::UiRegular).width_phys)
        .max()
        .unwrap_or(0);
    let col_off = (sc(24.0, scale) + max_lbl_w)
        .max(sc(172.0, scale))
        .min(iw / 2);
    let fx = pad + col_off;
    let fw = (iw - col_off - sc(16.0, scale)).max(sc(110.0, scale));
    let fh = sc(28.0, scale);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let man = !ie.form.auto;
    let ip_fields = [
        (lbl_ip_addr, &ie.addr_text, FieldId::IpAddr, "address0"),
        (lbl_ip_mask, &ie.mask_text, FieldId::IpMask, "prefix0"),
        (lbl_ip_gw, &ie.gw_text, FieldId::IpGateway, "gateway"),
    ];
    for (lbl, val, fid, err_key) in ip_fields {
        surf.draw_text(
            text,
            pad + sc(16.0, scale),
            iy + sc(6.0, scale) + asc,
            fx - sc(6.0, scale),
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            if man { pal.text } else { pal.text_dim },
        );
        let fr = Rect::new(fx, iy, fw, fh);
        let bad = ie
            .problems
            .iter()
            .any(|p| p.field == err_key && p.level == "error");
        draw::draw_text_field(
            surf,
            text,
            fr,
            val,
            "",
            st.focused_field == Some(fid.clone()),
            man,
            bad,
            false,
            scale,
            0,
            h,
            pal,
        );
        if man {
            push_hit(st, fr, HitAction::FocusField(fid), CursorKind::Text);
        }
        iy += sc(34.0, scale);
    }
    y += box_h + sc(12.0, scale);

    // Card 2: DNS Server settings
    let box2_h = sc(148.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, box2_h), 0, h, scale, &pal.tok);
    let mut dy = y + sc(12.0, scale);
    let d1 = draw::draw_radio(
        surf,
        text,
        pad + sc(14.0, scale),
        dy,
        i18n::tr("Obtain DNS server address automatically"),
        ie.form.dns_auto,
        !man,
        scale,
        0,
        h,
        pal,
    );
    if !man {
        push_hit(st, d1, HitAction::IpSetDnsAuto(true), CursorKind::Pointer);
    }
    dy += d1.h + sc(4.0, scale);
    let d2 = draw::draw_radio(
        surf,
        text,
        pad + sc(14.0, scale),
        dy,
        i18n::tr("Use the following DNS server addresses:"),
        !ie.form.dns_auto,
        true,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, d2, HitAction::IpSetDnsAuto(false), CursorKind::Pointer);
    dy += d2.h + sc(10.0, scale);

    let dman = !ie.form.dns_auto;
    let dns_fields = [
        (lbl_dns1, &ie.dns1_text, FieldId::IpDns1, "dns0"),
        (lbl_dns2, &ie.dns2_text, FieldId::IpDns2, "dns1"),
    ];
    for (lbl, val, fid, err_key) in dns_fields {
        surf.draw_text(
            text,
            pad + sc(16.0, scale),
            dy + sc(6.0, scale) + asc,
            fx - sc(6.0, scale),
            lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            if dman { pal.text } else { pal.text_dim },
        );
        let fr = Rect::new(fx, dy, fw, fh);
        let bad = ie
            .problems
            .iter()
            .any(|p| p.field == err_key && p.level == "error");
        draw::draw_text_field(
            surf,
            text,
            fr,
            val,
            "",
            st.focused_field == Some(fid.clone()),
            dman,
            bad,
            false,
            scale,
            0,
            h,
            pal,
        );
        if dman {
            push_hit(st, fr, HitAction::FocusField(fid), CursorKind::Text);
        }
        dy += sc(34.0, scale);
    }
    y += box2_h + sc(10.0, scale);

    let vr = draw::draw_checkbox(
        surf,
        text,
        pad,
        y,
        i18n::tr("Validate settings upon exit"),
        ie.validate_after,
        true,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, vr, HitAction::IpToggleValidate, CursorKind::Pointer);
    y += vr.h + sc(6.0, scale);

    for p in ie.problems.iter().take(2) {
        let col = if p.level == "error" {
            pal.error_text
        } else {
            pal.warn_text
        };
        let p_txt = tr_text(&p.text);
        y = draw::draw_wrapped_text(
            surf,
            text,
            pad,
            y,
            iw,
            0,
            h - sc(50.0, scale),
            &p_txt,
            11.5,
            scale,
            FontRole::UiRegular,
            col,
        );
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let adv_lbl = i18n::tr("Advanced…");
    let adv_w = pill_btn_width(text, adv_lbl, 104.0, scale);
    let adv_r = Rect::new(pad, by, adv_w, btn_h);
    draw::draw_button(
        surf, text, adv_r, adv_lbl, true, is_hovered(st, adv_r), false, scale, 0, h, pal,
    );
    push_hit(st, adv_r, HitAction::IpOpenAdvanced, CursorKind::Pointer);
    let ok_lbl = i18n::tr("OK");
    let canc_lbl = i18n::tr("Cancel");
    let cw = pill_btn_width(text, canc_lbl, 92.0, scale);
    let ow = pill_btn_width(text, ok_lbl, 92.0, scale);
    let cancel_r = Rect::new(w - pad - cw, by, cw, btn_h);
    let ok_r = Rect::new(cancel_r.x - ow - sc(8.0, scale), by, ow, btn_h);
    let can_ok = st.gate.is_none();
    draw::draw_button(surf, text, ok_r, ok_lbl, can_ok, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(
        surf, text, cancel_r, canc_lbl, true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_ok {
        push_hit(st, ok_r, HitAction::IpOk, CursorKind::Pointer);
    }
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_configure_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    _profile_path: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let iw = w - 2 * pad;
    let Some(pe) = st.props_edit.clone() else {
        return;
    };

    let card_h = (h - pad - sc(56.0, scale)).max(180);
    draw::draw_card_clipped(surf, Rect::new(pad, pad, iw, card_h), 0, h, scale, &pal.tok);

    let ix = pad + sc(16.0, scale);
    let ciw = iw - sc(32.0, scale);
    let mut y = pad + sc(16.0, scale);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let lbl_sp = i18n::tr("Speed & Duplex:");
    let lbl_mtu = i18n::tr("MTU (bytes):");
    let lbl_mac = i18n::tr("Network address:");
    let max_lw = [lbl_sp, lbl_mtu, lbl_mac]
        .iter()
        .map(|l| text.layout_line(l, 12.0, scale, FontRole::UiRegular).width_phys)
        .max()
        .unwrap_or(0);
    let lbl_col = (max_lw + sc(12.0, scale)).max(sc(136.0, scale)).min(ciw / 2);
    let fx = ix + lbl_col;
    let fw = (ciw - lbl_col).max(sc(120.0, scale));
    let fh = sc(30.0, scale);

    surf.draw_text(
        text,
        ix,
        y + sc(7.0, scale) + asc,
        fx - sc(6.0, scale),
        lbl_sp,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let sp_raw = K::LINK_CHOICES
        .get(pe.speed_idx)
        .map(|(_, l)| *l)
        .unwrap_or("Leave as the driver sets it");
    let sp_lbl = tr_text(sp_raw);
    let sp_r = Rect::new(fx, y, fw, fh);
    draw::draw_dropdown(
        surf, text, sp_r, &sp_lbl, true, is_hovered(st, sp_r), scale, 0, h, pal,
    );
    push_hit(st, sp_r, HitAction::ConfigCycleSpeed, CursorKind::Pointer);
    y += sc(38.0, scale);

    let wol_r = draw::draw_checkbox(
        surf, text, ix, y, i18n::tr("Wake on magic packet"), pe.wol_magic, true, scale, 0, h, pal,
    );
    push_hit(st, wol_r, HitAction::ConfigToggleWol, CursorKind::Pointer);
    y += sc(34.0, scale);

    surf.draw_text(
        text,
        ix,
        y + sc(7.0, scale) + asc,
        fx - sc(6.0, scale),
        lbl_mtu,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let mtu_r = Rect::new(fx, y, fw, fh);
    draw::draw_text_field(
        surf,
        text,
        mtu_r,
        &pe.mtu_text,
        i18n::tr("Automatic"),
        st.focused_field == Some(FieldId::ConfigMtu),
        true,
        false,
        false,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, mtu_r, HitAction::FocusField(FieldId::ConfigMtu), CursorKind::Text);
    y += sc(38.0, scale);

    surf.draw_text(
        text,
        ix,
        y + sc(7.0, scale) + asc,
        fx - sc(6.0, scale),
        lbl_mac,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let mac_r = Rect::new(fx, y, fw, fh);
    draw::draw_text_field(
        surf,
        text,
        mac_r,
        &pe.mac_text,
        i18n::tr("Not present (use the adapter's own)"),
        st.focused_field == Some(FieldId::ConfigMac),
        true,
        false,
        false,
        scale,
        0,
        h,
        pal,
    );
    push_hit(st, mac_r, HitAction::FocusField(FieldId::ConfigMac), CursorKind::Text);
    y += sc(40.0, scale);

    y = draw::draw_wrapped_text(
        surf,
        text,
        ix,
        y,
        ciw,
        0,
        h,
        i18n::tr("A wrong speed or duplex setting can stop the link from working: the countdown after OK puts the old settings back if nothing answers."),
        11.5,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );
    if !pe.config_err.is_empty() {
        y += sc(6.0, scale);
        let err_tr = tr_text(&pe.config_err);
        draw::draw_wrapped_text(
            surf, text, ix, y, ciw, 0, h, &err_tr, 11.6, scale, FontRole::UiRegular,
            pal.error_text,
        );
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let ok_lbl = i18n::tr("OK");
    let canc_lbl = i18n::tr("Cancel");
    let cw = pill_btn_width(text, canc_lbl, 92.0, scale);
    let ow = pill_btn_width(text, ok_lbl, 92.0, scale);
    let cancel_r = Rect::new(w - pad - cw, by, cw, btn_h);
    let ok_r = Rect::new(cancel_r.x - ow - sc(8.0, scale), by, ow, btn_h);
    draw::draw_button(surf, text, ok_r, ok_lbl, true, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(
        surf, text, cancel_r, canc_lbl, true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    push_hit(st, ok_r, HitAction::ConfigOk, CursorKind::Pointer);
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_diagnose_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    iface: &str,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let iw = w - 2 * pad;
    let line_t = sc(1.0, scale).max(1);

    let (v_status, v_text) = diagnose::verdict(&st.diag_rows);
    let v_tr = tr_text(&v_text);
    let y_after = draw_section_title(surf, text, pad, pad, iw, 0, h, &v_tr, scale, pal);

    let list_y = y_after + sc(4.0, scale);
    let list_h = (h - list_y - sc(58.0, scale)).max(80);
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, list_y, iw, list_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let hdr_h = sc(28.0, scale);
    let hdr_r = ModernTokens::radius_px(pal.tok.r_card, iw, hdr_h * 2, scale);
    draw::fill_rounded_rect_clipped(
        surf,
        pad + line_t,
        list_y + line_t,
        iw - 2 * line_t,
        hdr_h,
        hdr_r,
        list_y,
        list_y + hdr_h,
        pal.card2,
    );
    surf.fill_rect(pad + line_t, list_y + hdr_h, iw - 2 * line_t, line_t, pal.border);

    let max_chk_w = st
        .diag_rows
        .iter()
        .map(|r| text.layout_line(&tr_text(&r.check), 12.0, scale, FontRole::UiRegular).width_phys)
        .max()
        .unwrap_or(0);
    let col0_w = (sc(42.0, scale) + max_chk_w)
        .max(sc(150.0, scale))
        .min((iw * 38) / 100);
    let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiBold).ascent_phys;
    surf.draw_text(
        text,
        pad + sc(12.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + col0_w,
        i18n::tr("Check"),
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );
    surf.draw_text(
        text,
        pad + col0_w + sc(8.0, scale),
        list_y + sc(7.0, scale) + asc,
        pad + iw,
        i18n::tr("Result"),
        11.8,
        scale,
        FontRole::UiBold,
        pal.text_dim,
    );

    let ic_sz = sc(16.0, scale) as u32;
    let r_asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    let mut ry = list_y + hdr_h + sc(8.0, scale);
    for r in &st.diag_rows {
        let (slot, col) = match r.status.as_str() {
            "ok" => ("network.ok", pal.green),
            "fail" => ("network.fail", pal.red),
            "warn" => ("network.warning", pal.yellow),
            _ => ("network.ok", pal.text_dim),
        };
        if let Some(pix) = icons_cache.get(slot, ic_sz, col) {
            surf.blit_icon(pad + sc(12.0, scale), ry + sc(2.0, scale), pix);
        }
        let chk_tr = tr_text(&r.check);
        surf.draw_text(
            text,
            pad + sc(34.0, scale),
            ry + sc(3.0, scale) + r_asc,
            pad + col0_w - sc(4.0, scale),
            &chk_tr,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let t_tr = tr_text(&r.text);
        let msg = if !r.advice.is_empty() && r.status != "ok" {
            let a_tr = tr_text(&r.advice);
            format!("{t_tr}\n{a_tr}")
        } else {
            t_tr.into_owned()
        };
        let end_y = draw::draw_wrapped_text(
            surf,
            text,
            pad + col0_w + sc(8.0, scale),
            ry + sc(2.0, scale),
            iw - col0_w - sc(18.0, scale),
            list_y + hdr_h,
            list_y + list_h - sc(4.0, scale),
            &msg,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        ry = end_y.max(ry + sc(26.0, scale)) + sc(4.0, scale);
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let again_lbl = i18n::tr("Check again");
    let rec_lbl = i18n::tr("Try reconnecting");
    let close_lbl = i18n::tr("Close");
    let again_r = Rect::new(pad, by, pill_btn_width(text, again_lbl, 112.0, scale), btn_h);
    let rec_r = Rect::new(
        again_r.x + again_r.w + sc(8.0, scale),
        by,
        pill_btn_width(text, rec_lbl, 136.0, scale),
        btn_h,
    );
    let cw = pill_btn_width(text, close_lbl, 92.0, scale);
    let close_r = Rect::new(w - pad - cw, by, cw, btn_h);
    let can_rec = st.gate.is_none() && v_status != "ok";
    draw::draw_button(
        surf, text, again_r, again_lbl, true, is_hovered(st, again_r), true, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, rec_r, rec_lbl, can_rec, is_hovered(st, rec_r), false, scale, 0, h,
        pal,
    );
    draw::draw_button(
        surf, text, close_r, close_lbl, true, is_hovered(st, close_r), false, scale, 0, h, pal,
    );
    push_hit(st, again_r, HitAction::DiagnoseAgain(iface.to_string()), CursorKind::Pointer);
    if can_rec {
        push_hit(st, rec_r, HitAction::DiagnoseReconnect(iface.to_string()), CursorKind::Pointer);
    }
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_reset_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons_cache: &mut NetIconCache,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(20.0, scale);
    let iw = w - 2 * pad;
    let mut y = draw_page_header(
        surf,
        text,
        pad,
        pad,
        iw,
        0,
        h,
        i18n::tr("Network reset"),
        i18n::tr("Remove saved network profiles and return to clean defaults"),
        scale,
        pal,
    );

    let pl = actions::reset_plan(&st.snap);
    let box_y = y;
    let box_pad = sc(16.0, scale);
    let text_x = pad + sc(56.0, scale);
    let text_w = iw - sc(72.0, scale);

    let mut inner_h = sc(26.0, scale);
    let steps_txt = pl
        .steps
        .iter()
        .map(|s| format!("• {}", tr_text(s)))
        .collect::<Vec<_>>()
        .join("\n");
    inner_h +=
        draw::measure_wrapped_height(text, &steps_txt, text_w, 12.0, scale, FontRole::UiRegular)
            + sc(8.0, scale);
    let del_names: String = pl
        .delete
        .iter()
        .take(8)
        .map(|p| p.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let del_line = if del_names.is_empty() {
        String::new()
    } else {
        let more = if pl.delete.len() > 8 { " …" } else { "" };
        tr_tpl("Deleted: {0}{1}", "Буде видалено: {0}{1}")
            .replace("{0}", &del_names)
            .replace("{1}", more)
    };
    if !del_line.is_empty() {
        inner_h +=
            draw::measure_wrapped_height(text, &del_line, text_w, 12.0, scale, FontRole::UiRegular)
                + sc(8.0, scale);
    }
    let pw_raw = actions::passwords_text(&pl.passwords);
    let pw_txt = tr_text(&pw_raw);
    inner_h += draw::measure_wrapped_height(text, &pw_txt, text_w, 12.0, scale, FontRole::UiBold)
        + sc(8.0, scale);
    let note_txt = tr_text("The connection drops for a moment. Every connection is saved first, without its password. For 60 seconds you can keep the result or go back: then everything comes back as it was, passwords included (held in memory for that minute only, never written to disk). Later the saved copy can be restored from here, without passwords.");
    inner_h +=
        draw::measure_wrapped_height(text, &note_txt, text_w, 11.6, scale, FontRole::UiRegular)
            + box_pad * 2;

    draw::draw_card_tinted_clipped(
        surf,
        Rect::new(pad, box_y, iw, inner_h),
        pal.red_bg,
        pal.red_line,
        0,
        h,
        scale,
        &pal.tok,
    );
    if let Some(pix) = icons_cache.get(
        "network.warning",
        sc(30.0, scale) as u32,
        ensure_visible_on_bg(pal.red, pal.red_bg, 3.5),
    ) {
        surf.blit_icon(
            pad + sc(14.0, scale),
            box_y + sc(16.0, scale),
            pix,
        );
    }

    let mut cy = box_y + box_pad;
    let warn_head = i18n::tr("This starts the network settings from scratch");
    let hlay = text.layout_line(
        warn_head,
        14.2,
        scale,
        FontRole::UiBold,
    );
    surf.draw_text(
        text,
        text_x,
        cy + hlay.ascent_phys,
        text_x + text_w,
        warn_head,
        14.2,
        scale,
        FontRole::UiBold,
        ensure_visible_on_bg(pal.red, pal.red_bg, 4.5),
    );
    cy += hlay.line_height_phys + sc(8.0, scale);
    cy = draw::draw_wrapped_text(
        surf, text, text_x, cy, text_w, 0, h, &steps_txt, 12.0, scale, FontRole::UiRegular, pal.text,
    ) + sc(8.0, scale);
    if !del_line.is_empty() {
        cy = draw::draw_wrapped_text(
            surf, text, text_x, cy, text_w, 0, h, &del_line, 12.0, scale, FontRole::UiRegular,
            pal.text,
        ) + sc(8.0, scale);
    }
    cy = draw::draw_wrapped_text(
        surf, text, text_x, cy, text_w, 0, h, &pw_txt, 12.0, scale, FontRole::UiBold, pal.text,
    ) + sc(8.0, scale);
    draw::draw_wrapped_text(
        surf, text, text_x, cy, text_w, 0, h, &note_txt, 11.6, scale, FontRole::UiRegular,
        pal.text_dim,
    );

    y = box_y + inner_h + sc(14.0, scale);
    let confirm_prompt = tr_tpl("Type {0} to confirm:", "Введіть {0}, щоб підтвердити:")
        .replace("{0}", actions::RESET_WORD);
    y = draw::draw_wrapped_text(
        surf,
        text,
        pad,
        y,
        iw,
        0,
        h,
        &confirm_prompt,
        12.0,
        scale,
        FontRole::UiBold,
        pal.text,
    ) + sc(6.0, scale);

    let wf_r = Rect::new(pad, y, iw, sc(32.0, scale));
    draw::draw_text_field(
        surf,
        text,
        wf_r,
        &st.reset_word,
        actions::RESET_WORD,
        st.focused_field == Some(FieldId::ResetWord),
        st.gate.is_none(),
        false,
        false,
        scale,
        0,
        h,
        pal,
    );
    if st.gate.is_none() {
        push_hit(st, wf_r, HitAction::FocusField(FieldId::ResetWord), CursorKind::Text);
    }
    y += wf_r.h + sc(8.0, scale);
    if let Some(ref g) = st.gate {
        let g_tr = tr_text(g);
        draw::draw_wrapped_text(
            surf, text, pad, y, iw, 0, h, &g_tr, 11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let reset_lbl = i18n::tr("Reset now");
    let canc_lbl = i18n::tr("Cancel");
    let cw = pill_btn_width(text, canc_lbl, 98.0, scale);
    let gw = pill_btn_width(text, reset_lbl, 106.0, scale);
    let cancel_r = Rect::new(w - pad - cw, by, cw, btn_h);
    let go_r = Rect::new(cancel_r.x - gw - sc(8.0, scale), by, gw, btn_h);
    let can_go = st.gate.is_none()
        && st.snap.running
        && st.reset_word.trim() == actions::RESET_WORD;
    draw::draw_danger_button(
        surf, text, go_r, reset_lbl, can_go, is_hovered(st, go_r), scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, cancel_r, canc_lbl, true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_go {
        push_hit(st, go_r, HitAction::ResetConfirm, CursorKind::Pointer);
    }
    push_hit(
        st,
        cancel_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_overview_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(16.0, scale);
    let box_w = w - 2 * pad;
    let box_h = (h - pad - sc(56.0, scale)).max(80);
    draw::draw_card_clipped(
        surf,
        Rect::new(pad, pad, box_w, box_h),
        0,
        h,
        scale,
        &pal.tok,
    );

    let txt = tr_overview_text(&model::overview_text(&st.snap));
    let sb_w = sc(12.0, scale);
    let clip_top = pad + sc(4.0, scale);
    let clip_bot = pad + box_h - sc(4.0, scale);
    st.viewport_h = (clip_bot - clip_top).max(1);
    let end_y = draw::draw_wrapped_text(
        surf,
        text,
        pad + sc(14.0, scale),
        pad + sc(14.0, scale) - st.scroll_y,
        box_w - sc(28.0, scale) - sb_w,
        clip_top,
        clip_bot,
        &txt,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    st.content_h = (end_y - (pad + sc(14.0, scale) - st.scroll_y)) + sc(24.0, scale);
    let sb_rect = Rect::new(pad + box_w - sb_w - sc(2.0, scale), clip_top, sb_w, st.viewport_h);
    if let Some(sb) = draw::draw_scrollbar(
        surf,
        sb_rect.x,
        sb_rect.y,
        sb_rect.w,
        sb_rect.h,
        st.content_h,
        st.scroll_y,
        st.scroll_dragging || is_hovered(st, sb_rect),
        scale,
        pal,
    ) {
        st.scroll_track = sb_rect;
        st.scroll_thumb = Some(Rect::new(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h));
        st.vscroll = Some(sb);
    }

    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let copy_lbl = i18n::tr("Copy");
    let close_lbl = i18n::tr("Close");
    let copy_r = Rect::new(pad, by, pill_btn_width(text, copy_lbl, 88.0, scale), btn_h);
    let close_w = pill_btn_width(text, close_lbl, 92.0, scale);
    let close_r = Rect::new(w - pad - close_w, by, close_w, btn_h);
    draw::draw_button(surf, text, copy_r, copy_lbl, true, is_hovered(st, copy_r), false, scale, 0, h, pal);
    draw::draw_button(surf, text, close_r, close_lbl, true, is_hovered(st, close_r), true, scale, 0, h, pal);
    push_hit(st, copy_r, HitAction::OverviewCopy, CursorKind::Pointer);
    push_hit(
        st,
        close_r,
        if st.view_stack.is_empty() {
            HitAction::CloseWindow
        } else {
            HitAction::ReturnView
        },
        CursorKind::Pointer,
    );
}

fn render_keep_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);
    let pad = sc(18.0, scale);
    let iw = w - 2 * pad;
    let card_h = (h - pad - sc(56.0, scale)).max(110);
    draw::draw_card_clipped(surf, Rect::new(pad, pad, iw, card_h), 0, h, scale, &pal.tok);

    let ix = pad + sc(16.0, scale);
    let ciw = iw - sc(32.0, scale);
    let is_reset = st.pending.as_ref().map(|p| p.is_reset).unwrap_or(false);
    let title = if is_reset {
        i18n::tr("Keep the reset network settings?")
    } else {
        i18n::tr("Keep these network settings?")
    };
    let mut y = draw_section_title(surf, text, ix, pad + sc(14.0, scale), ciw, 0, h, title, scale, pal);
    let name = st
        .pending
        .as_ref()
        .map(|p| p.profile_id.as_str())
        .unwrap_or_else(|| i18n::tr("the connection"));
    let body = if is_reset {
        i18n::tr("The network settings were reset. If this computer can reach the network, choose Keep changes. Without an answer every saved connection comes back as it was.").to_string()
    } else {
        tr_tpl(
            "The new settings of \"{0}\" are in use. If this computer can still reach the network, choose Keep changes. Without an answer the previous settings come back.",
            "Нові параметри підключення «{0}» застосовано. Якщо комп'ютер досі має доступ до мережі, натисніть «Зберегти зміни». Без відповіді повернуться попередні параметри.",
        )
        .replace("{0}", name)
    };
    y = draw::draw_wrapped_text(
        surf, text, ix, y, ciw, 0, h, &body, 12.0, scale, FontRole::UiRegular, pal.text,
    ) + sc(10.0, scale);
    let cnt = if is_uk() {
        format!(
            "Повернення через {} {}",
            st.keep_left_secs,
            uk_plural(st.keep_left_secs, "секунду", "секунди", "секунд")
        )
    } else if st.keep_left_secs == 1 {
        tr_tpl("Reverting in 1 second", "Повернення через 1 секунду").to_string()
    } else {
        tr_tpl("Reverting in {0} seconds", "Повернення через {0} секунд")
            .replace("{0}", &st.keep_left_secs.to_string())
    };
    let cnt_w = draw::measure_status_pill_w(text, &cnt, true, scale);
    draw::draw_status_pill(
        surf,
        text,
        Rect::new(ix, y, cnt_w, sc(24.0, scale)),
        &cnt,
        pal.yellow_bg,
        pal.yellow_line,
        ensure_visible_on_bg(pal.yellow, pal.yellow_bg, 4.5),
        Some(pal.yellow),
        scale,
        0,
        h,
    );
    y += sc(30.0, scale);
    if let Some(ref p) = st.pending {
        if p.checkpoint.is_none() {
            let reason = if p.note.is_empty() {
                Cow::Borrowed(i18n::tr("none was made"))
            } else {
                tr_text(&p.note)
            };
            let note = tr_tpl(
                "Without a NetworkManager rollback point ({0}) the previous settings are put back by this window.",
                "Без точки відновлення NetworkManager ({0}) попередні параметри поверне це вікно.",
            )
            .replace("{0}", &reason);
            draw::draw_wrapped_text(
                surf, text, ix, y, ciw, 0, h, &note, 11.4, scale, FontRole::UiRegular, pal.text_dim,
            );
        }
    }
    let btn_h = sc(30.0, scale);
    let by = h - sc(44.0, scale);
    let keep_lbl = i18n::tr("Keep changes");
    let rev_lbl = i18n::tr("Revert");
    let rw = pill_btn_width(text, rev_lbl, 98.0, scale);
    let kw = pill_btn_width(text, keep_lbl, 126.0, scale);
    let rev_r = Rect::new(w - pad - rw, by, rw, btn_h);
    let keep_r = Rect::new(
        rev_r.x - kw - sc(8.0, scale),
        by,
        kw,
        btn_h,
    );
    draw::draw_button(
        surf, text, keep_r, keep_lbl, true, is_hovered(st, keep_r), true, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, rev_r, rev_lbl, true, is_hovered(st, rev_r), false, scale, 0, h, pal,
    );
    push_hit(st, keep_r, HitAction::KeepChanges, CursorKind::Pointer);
    push_hit(st, rev_r, HitAction::RevertChanges, CursorKind::Pointer);
}

#[allow(clippy::too_many_arguments)]
fn render_advanced_ip_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
    _profile_path: &str,
    fam: u8,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = (w - 2 * pad).max(160);
    let btn_h = sc(28.0, scale);
    let footer_h = sc(54.0, scale);
    let clip_top = 0;
    let clip_bot = (h - footer_h).max(60);
    let mut y = pad - st.scroll_y;
    let Some(ie) = st.ip_edit.clone() else {
        return;
    };

    // Card 1: Additional IP addresses (multi-IP)
    let extra_addrs: Vec<(usize, String, u32)> = ie
        .form
        .addresses
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, (a, p))| (i, a.clone(), *p))
        .collect();
    let c1_rows_h = (extra_addrs.len().max(1) as i32) * sc(26.0, scale);
    let c1_h = sc(40.0, scale) + c1_rows_h + sc(42.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, c1_h), clip_top, clip_bot, scale, &pal.tok);
    let c1_title = tr_tpl("Additional IPv{0} addresses", "Додаткові IPv{0}-адреси")
        .replace("{0}", &fam.to_string());
    let mut cy = draw_section_title(
        surf,
        text,
        pad + pad,
        y + sc(12.0, scale),
        iw - 2 * pad,
        clip_top,
        clip_bot,
        &c1_title,
        scale,
        pal,
    );
    let rm_lbl = i18n::tr("Remove");
    let add_lbl = i18n::tr("Add");
    if extra_addrs.is_empty() {
        draw::draw_wrapped_text(
            surf, text, pad + pad, cy, iw - 2 * pad, clip_top, clip_bot,
            if ie.form.auto {
                i18n::tr("Additional addresses apply when Manual IP mode is selected.")
            } else {
                i18n::tr("No additional IP addresses yet.")
            },
            11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
        cy += sc(26.0, scale);
    } else {
        let rm_w = pill_btn_width(text, rm_lbl, 74.0, scale);
        for (idx, addr, pfx) in &extra_addrs {
            let line = format!("{addr}/{pfx}");
            let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
            draw::draw_text_clipped(
                surf, text, pad + pad, cy + sc(4.0, scale) + asc,
                pad + iw - pad - rm_w - sc(8.0, scale), clip_top, clip_bot,
                &line, 11.8, scale, FontRole::UiRegular, pal.text,
            );
            let rm_r = Rect::new(pad + iw - pad - rm_w, cy, rm_w, sc(22.0, scale));
            draw::draw_button(
                surf, text, rm_r, rm_lbl, true, is_hovered_clipped(st, rm_r, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            push_hit_clipped(st, rm_r, clip_top, clip_bot, HitAction::AdvIpRemoveAddr(*idx), CursorKind::Pointer);
            cy += sc(26.0, scale);
        }
    }
    cy += sc(6.0, scale);
    let add_w = pill_btn_width(text, add_lbl, 66.0, scale);
    let mask_w = sc(124.0, scale);
    let addr_w = (iw - 2 * pad - add_w - mask_w - sc(16.0, scale)).max(90);
    let ar = Rect::new(pad + pad, cy, addr_w, btn_h);
    let mr = Rect::new(ar.x + ar.w + sc(8.0, scale), cy, mask_w, btn_h);
    let ab = Rect::new(mr.x + mr.w + sc(8.0, scale), cy, add_w, btn_h);
    let man = !ie.form.auto;
    draw::draw_text_field(
        surf, text, ar, &st.adv_ip_extra_addr,
        if fam == 4 { i18n::tr("e.g. 192.0.2.50") } else { i18n::tr("e.g. fd00::50") },
        st.focused_field == Some(FieldId::AdvIpExtraAddr), man, false, false,
        scale, clip_top, clip_bot, pal,
    );
    draw::draw_text_field(
        surf, text, mr, &st.adv_ip_extra_mask,
        if fam == 4 { "255.255.255.0" } else { "64" },
        st.focused_field == Some(FieldId::AdvIpExtraMask), man, false, false,
        scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, ab, add_lbl, man, is_hovered_clipped(st, ab, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    if man {
        push_hit_clipped(st, ar, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpExtraAddr), CursorKind::Text);
        push_hit_clipped(st, mr, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpExtraMask), CursorKind::Text);
        push_hit_clipped(st, ab, clip_top, clip_bot, HitAction::AdvIpAddAddr, CursorKind::Pointer);
    }
    y += c1_h + sc(12.0, scale);

    // Card 2: Static routes
    let c2_rows_h = (ie.form.routes.len().max(1) as i32) * sc(26.0, scale);
    let c2_h = sc(40.0, scale) + c2_rows_h + sc(42.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, c2_h), clip_top, clip_bot, scale, &pal.tok);
    let mut ry = draw_section_title(
        surf, text, pad + pad, y + sc(12.0, scale), iw - 2 * pad, clip_top, clip_bot,
        i18n::tr("Static routes"), scale, pal,
    );
    if ie.form.routes.is_empty() {
        draw::draw_wrapped_text(
            surf, text, pad + pad, ry, iw - 2 * pad, clip_top, clip_bot,
            i18n::tr("No static routes configured."), 11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
        ry += sc(26.0, scale);
    } else {
        let rm_w = pill_btn_width(text, rm_lbl, 74.0, scale);
        for (idx, rt) in ie.form.routes.iter().enumerate() {
            let via = if rt.next_hop.is_empty() {
                String::new()
            } else {
                format!(
                    " {}",
                    tr_tpl("via {0}", "через {0}").replace("{0}", &rt.next_hop)
                )
            };
            let met = if rt.metric >= 0 {
                format!(
                    " {}",
                    tr_tpl("metric {0}", "метрика {0}").replace("{0}", &rt.metric.to_string())
                )
            } else {
                String::new()
            };
            let line = format!("{}/{}{via}{met}", rt.dest, rt.prefix);
            let asc = text.layout_line("Ag", 11.8, scale, FontRole::UiRegular).ascent_phys;
            draw::draw_text_clipped(
                surf, text, pad + pad, ry + sc(4.0, scale) + asc,
                pad + iw - pad - rm_w - sc(8.0, scale), clip_top, clip_bot,
                &line, 11.8, scale, FontRole::UiRegular, pal.text,
            );
            let rm_r = Rect::new(pad + iw - pad - rm_w, ry, rm_w, sc(22.0, scale));
            draw::draw_button(
                surf, text, rm_r, rm_lbl, true, is_hovered_clipped(st, rm_r, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            push_hit_clipped(st, rm_r, clip_top, clip_bot, HitAction::AdvIpRemoveRoute(idx), CursorKind::Pointer);
            ry += sc(26.0, scale);
        }
    }
    ry += sc(6.0, scale);
    let rw = (iw - 2 * pad - add_w - sc(8.0, scale)).max(100);
    let rfield = Rect::new(pad + pad, ry, rw, btn_h);
    let rbtn = Rect::new(rfield.x + rfield.w + sc(8.0, scale), ry, add_w, btn_h);
    draw::draw_text_field(
        surf, text, rfield, &st.adv_ip_route_input,
        if fam == 4 { i18n::tr("10.0.0.0/8 via 192.0.2.1 metric 100") } else { i18n::tr("fd00::/8 via fe80::1") },
        st.focused_field == Some(FieldId::AdvIpRoute), true, false, false,
        scale, clip_top, clip_bot, pal,
    );
    draw::draw_button(
        surf, text, rbtn, add_lbl, true, is_hovered_clipped(st, rbtn, clip_top, clip_bot),
        false, scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, rfield, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpRoute), CursorKind::Text);
    push_hit_clipped(st, rbtn, clip_top, clip_bot, HitAction::AdvIpAddRoute, CursorKind::Pointer);
    y += c2_h + sc(12.0, scale);

    // Card 3: DNS search domains & Route metric
    let c3_h = sc(122.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, c3_h), clip_top, clip_bot, scale, &pal.tok);
    let mut dy = draw_section_title(
        surf, text, pad + pad, y + sc(12.0, scale), iw - 2 * pad, clip_top, clip_bot,
        &tr_text("DNS search domains & interface metric"), scale, pal,
    );
    let lbl_dom = i18n::tr("DNS search domains:");
    let lbl_met = i18n::tr("Interface route metric:");
    let max_lw = [lbl_dom, lbl_met]
        .iter()
        .map(|l| text.layout_line(l, 12.0, scale, FontRole::UiRegular).width_phys)
        .max()
        .unwrap_or(0);
    let lbl_w = (max_lw + sc(12.0, scale)).max(sc(152.0, scale)).min((iw - 2 * pad) / 2);
    let fx = pad + pad + lbl_w;
    let fw = (iw - 2 * pad - lbl_w).max(100);
    let asc = text.layout_line("Ag", 12.0, scale, FontRole::UiRegular).ascent_phys;
    draw::draw_text_clipped(
        surf, text, pad + pad, dy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
        clip_top, clip_bot, lbl_dom, 12.0, scale, FontRole::UiRegular, pal.text,
    );
    let sr = Rect::new(fx, dy, fw, btn_h);
    draw::draw_text_field(
        surf, text, sr, &st.adv_ip_search_text, i18n::tr("corp.local, example.org"),
        st.focused_field == Some(FieldId::AdvIpSearch), true, false, false,
        scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, sr, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpSearch), CursorKind::Text);
    dy += btn_h + sc(10.0, scale);

    draw::draw_text_clipped(
        surf, text, pad + pad, dy + sc(6.0, scale) + asc, fx - sc(6.0, scale),
        clip_top, clip_bot, lbl_met, 12.0, scale, FontRole::UiRegular, pal.text,
    );
    let mr2 = Rect::new(fx, dy, fw.min(sc(160.0, scale)), btn_h);
    draw::draw_text_field(
        surf, text, mr2, &st.adv_ip_metric_text, i18n::tr("Automatic (-1)"),
        st.focused_field == Some(FieldId::AdvIpMetric), true, false, false,
        scale, clip_top, clip_bot, pal,
    );
    push_hit_clipped(st, mr2, clip_top, clip_bot, HitAction::FocusField(FieldId::AdvIpMetric), CursorKind::Text);
    y += c3_h + sc(8.0, scale);

    if !st.adv_ip_err.is_empty() {
        let err_tr = tr_text(&st.adv_ip_err);
        y = draw::draw_wrapped_text(
            surf, text, pad, y, iw, clip_top, clip_bot, &err_tr,
            11.5, scale, FontRole::UiRegular, pal.error_text,
        );
    }
    st.content_h = (y + st.scroll_y + pad).max(clip_bot);
    st.viewport_h = clip_bot;

    // Footer bar
    surf.fill_rect(0, h - footer_h, w, footer_h, pal.dialog);
    surf.fill_rect(0, h - footer_h, w, sc(1.0, scale).max(1), pal.border);
    let fbh = sc(30.0, scale);
    let by = h - footer_h + (footer_h - fbh) / 2;
    let ok_lbl = i18n::tr("OK");
    let canc_lbl = i18n::tr("Cancel");
    let cw = pill_btn_width(text, canc_lbl, 92.0, scale);
    let ow = pill_btn_width(text, ok_lbl, 92.0, scale);
    let cancel_r = Rect::new(w - pad - cw, by, cw, fbh);
    let ok_r = Rect::new(cancel_r.x - ow - sc(8.0, scale), by, ow, fbh);
    draw::draw_button(surf, text, ok_r, ok_lbl, true, is_hovered(st, ok_r), true, scale, 0, h, pal);
    draw::draw_button(surf, text, cancel_r, canc_lbl, true, is_hovered(st, cancel_r), false, scale, 0, h, pal);
    push_hit(st, ok_r, HitAction::AdvIpOk, CursorKind::Pointer);
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_known_networks_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = (w - 2 * pad).max(180);
    let footer_h = sc(54.0, scale);
    let clip_top = 0;
    let clip_bot = (h - footer_h).max(80);
    let mut y = pad - st.scroll_y;
    let ro = st.gate.is_some();

    let mut saved: Vec<_> = st
        .snap
        .profiles
        .iter()
        .filter(|p| p.kind == "wifi" && !p.hotspot)
        .cloned()
        .collect();
    saved.sort_by_key(|a| a.id.to_lowercase());

    let row_h = sc(48.0, scale);
    let list_h = sc(42.0, scale) + (saved.len().max(1) as i32) * row_h + sc(8.0, scale);
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, list_h), clip_top, clip_bot, scale, &pal.tok);
    let list_hdr = tr_tpl("Known Wi-Fi networks ({0})", "Відомі мережі Wi-Fi ({0})")
        .replace("{0}", &saved.len().to_string());
    let mut ry = draw_section_title(
        surf, text, pad + pad, y + sc(12.0, scale), iw - 2 * pad, clip_top, clip_bot,
        &list_hdr, scale, pal,
    );
    if saved.is_empty() {
        draw::draw_wrapped_text(
            surf, text, pad + pad, ry, iw - 2 * pad, clip_top, clip_bot,
            i18n::tr("No saved Wi-Fi networks yet."), 12.0, scale, FontRole::UiRegular, pal.text_dim,
        );
    } else {
        let btn_h = sc(26.0, scale);
        let qr_lbl = i18n::tr("Show QR");
        let fgt_lbl = i18n::tr("Forget");
        let auto_lbl = i18n::tr("Auto-connect");
        let qr_w = pill_btn_width(text, qr_lbl, 84.0, scale);
        let fgt_w = pill_btn_width(text, fgt_lbl, 74.0, scale);
        let auto_txt_w = text
            .layout_line(auto_lbl, 12.0, scale, FontRole::UiRegular)
            .width_phys;
        let ac_w = (sc(28.0, scale) + auto_txt_w).max(sc(116.0, scale));
        for p in &saved {
            let ssid = p.ssid.as_deref().unwrap_or(&p.id);
            let sec_raw = p.security.as_deref().unwrap_or("saved");
            let sec = if sec_raw == "saved" {
                Cow::Borrowed(tr_tpl("saved", "збережено"))
            } else {
                tr_text(sec_raw)
            };
            let r = Rect::new(pad + sc(8.0, scale), ry, iw - sc(16.0, scale), row_h - sc(4.0, scale));
            let is_sel = st.known_selected_path.as_deref() == Some(p.path.as_str());
            if is_sel {
                let rad = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);
                draw::fill_rounded_rect_clipped(surf, r.x, r.y, r.w, r.h, rad, clip_top, clip_bot, pal.tile_sel);
            }
            let fgt_r = Rect::new(r.x + r.w - fgt_w - sc(6.0, scale), r.y + (r.h - btn_h) / 2, fgt_w, btn_h);
            let qr_r = Rect::new(fgt_r.x - qr_w - sc(6.0, scale), fgt_r.y, qr_w, btn_h);
            let ac_x = qr_r.x - ac_w - sc(6.0, scale);

            let n_lay = text.layout_line(ssid, 12.4, scale, FontRole::UiBold);
            let s_lay = text.layout_line(&sec, 11.0, scale, FontRole::UiRegular);
            let ty = r.y + (r.h - (n_lay.line_height_phys + s_lay.line_height_phys + sc(2.0, scale))) / 2;
            draw::draw_text_clipped(
                surf, text, r.x + sc(10.0, scale), ty + n_lay.ascent_phys, ac_x - sc(6.0, scale),
                clip_top, clip_bot, ssid, 12.4, scale, FontRole::UiBold, pal.text,
            );
            draw::draw_text_clipped(
                surf, text, r.x + sc(10.0, scale),
                ty + n_lay.line_height_phys + sc(2.0, scale) + s_lay.ascent_phys,
                ac_x - sc(6.0, scale), clip_top, clip_bot, &sec, 11.0, scale, FontRole::UiRegular, pal.text_dim,
            );

            let ac_r = draw::draw_checkbox(
                surf, text, ac_x, r.y + (r.h - sc(22.0, scale)) / 2,
                auto_lbl, p.autoconnect, !ro, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, qr_r, qr_lbl, !ro, is_hovered_clipped(st, qr_r, clip_top, clip_bot),
                is_sel, scale, clip_top, clip_bot, pal,
            );
            draw::draw_button(
                surf, text, fgt_r, fgt_lbl, !ro, is_hovered_clipped(st, fgt_r, clip_top, clip_bot),
                false, scale, clip_top, clip_bot, pal,
            );
            if !ro {
                push_hit_clipped(st, ac_r, clip_top, clip_bot, HitAction::KnownToggleAuto(p.path.clone()), CursorKind::Pointer);
                push_hit_clipped(st, qr_r, clip_top, clip_bot, HitAction::KnownShowQr(p.path.clone()), CursorKind::Pointer);
                push_hit_clipped(st, fgt_r, clip_top, clip_bot, HitAction::KnownForget(p.path.clone()), CursorKind::Pointer);
            }
            ry += row_h;
        }
    }
    y += list_h + sc(12.0, scale);

    if !st.known_qr_err.is_empty() {
        let qr_err_tr = tr_text(&st.known_qr_err);
        y = draw::draw_wrapped_text(
            surf, text, pad, y, iw, clip_top, clip_bot, &qr_err_tr,
            11.8, scale, FontRole::UiRegular, pal.error_text,
        );
        y += sc(10.0, scale);
    }

    // QR code & password card
    if let (Some(info), Some(mat)) = (st.known_qr_info.clone(), st.known_qr_matrix.clone()) {
        let n = mat.len() as i32;
        let quiet = 4i32;
        let target_px = sc(168.0, scale).max(120);
        let mod_px = (target_px / (n + 2 * quiet).max(1)).max(2);
        let qr_side = (n + 2 * quiet) * mod_px;
        let card_h = (qr_side + 2 * pad).max(sc(184.0, scale));
        draw::draw_card_clipped(surf, Rect::new(pad, y, iw, card_h), clip_top, clip_bot, scale, &pal.tok);

        // Crisp black-on-white QR code matrix with quiet zone
        let qx = pad + pad;
        let qy = y + (card_h - qr_side) / 2;
        draw::fill_rect_clipped(
            surf,
            Rect::new(qx, qy, qr_side, qr_side),
            clip_top,
            clip_bot,
            (255, 255, 255),
        );
        for (r_idx, row) in mat.iter().enumerate() {
            for (c_idx, &dark) in row.iter().enumerate() {
                if dark {
                    draw::fill_rect_clipped(
                        surf,
                        Rect::new(
                            qx + (c_idx as i32 + quiet) * mod_px,
                            qy + (r_idx as i32 + quiet) * mod_px,
                            mod_px,
                            mod_px,
                        ),
                        clip_top,
                        clip_bot,
                        (0, 0, 0),
                    );
                }
            }
        }

        let tx = qx + qr_side + sc(18.0, scale);
        let tw = (pad + iw - pad - tx).max(100);
        let join_hdr = tr_tpl("Scan to join \"{0}\"", "Скануйте для підключення до «{0}»")
            .replace("{0}", &info.ssid);
        let mut ty = draw_section_title(
            surf, text, tx, y + pad, tw, clip_top, clip_bot,
            &join_hdr, scale, pal,
        );
        let sec_tr = tr_text(&info.security);
        let sec_line = if info.hidden {
            tr_tpl(
                "Security: {0} · Hidden network",
                "Захист: {0} · Прихована мережа",
            )
            .replace("{0}", &sec_tr)
        } else {
            tr_tpl("Security: {0}", "Захист: {0}").replace("{0}", &sec_tr)
        };
        let pw_line = if info.password.is_empty() {
            let open_lbl = tr_tpl("Open network (no password)", "Відкрита мережа (без пароля)");
            format!("{open_lbl}\n{sec_line}")
        } else {
            let pw_lbl = tr_tpl("Password: {0}", "Пароль: {0}").replace("{0}", &info.password);
            format!("{pw_lbl}\n{sec_line}")
        };
        ty = draw::draw_wrapped_text(
            surf, text, tx, ty, tw, clip_top, clip_bot, &pw_line,
            12.2, scale, FontRole::UiBold, pal.text,
        );
        ty += sc(6.0, scale);
        ty = draw::draw_wrapped_text(
            surf, text, tx, ty, tw, clip_top, clip_bot,
            i18n::tr("Point your phone camera at this QR code to connect automatically."),
            11.5, scale, FontRole::UiRegular, pal.text_dim,
        );
        if !info.password.is_empty() {
            ty += sc(12.0, scale);
            let cp_lbl = i18n::tr("Copy password");
            let cp_r = Rect::new(tx, ty, pill_btn_width(text, cp_lbl, 124.0, scale), sc(28.0, scale));
            draw::draw_button(
                surf, text, cp_r, cp_lbl, true, is_hovered_clipped(st, cp_r, clip_top, clip_bot),
                true, scale, clip_top, clip_bot, pal,
            );
            push_hit_clipped(st, cp_r, clip_top, clip_bot, HitAction::KnownCopyPw, CursorKind::Pointer);
        }
        y += card_h + sc(12.0, scale);
    }

    st.content_h = (y + st.scroll_y + pad).max(clip_bot);
    st.viewport_h = clip_bot;

    surf.fill_rect(0, h - footer_h, w, footer_h, pal.dialog);
    surf.fill_rect(0, h - footer_h, w, sc(1.0, scale).max(1), pal.border);
    let fbh = sc(30.0, scale);
    let by = h - footer_h + (footer_h - fbh) / 2;
    let close_lbl = i18n::tr("Close");
    let cw = pill_btn_width(text, close_lbl, 92.0, scale);
    let close_r = Rect::new(w - pad - cw, by, cw, fbh);
    draw::draw_button(surf, text, close_r, close_lbl, true, is_hovered(st, close_r), true, scale, 0, h, pal);
    push_hit(st, close_r, HitAction::ReturnView, CursorKind::Pointer);
}

fn render_regdomain_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut UiState,
    pal: &NetPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    surf.clear(pal.dialog);

    let pad = sc(16.0, scale);
    let iw = (w - 2 * pad).max(180);
    let footer_h = sc(54.0, scale);
    let clip_top = 0;
    let clip_bot = (h - footer_h).max(80);
    let mut y = pad;

    let cur_sum = st
        .wifi_reg
        .as_ref()
        .map(tr_regdomain_summary)
        .unwrap_or_else(|| i18n::tr("Unknown").to_string());
    let how_tr = tr_text(regdomain::CHANGE_HOW);
    let cur_dom = tr_tpl(
        "Current regulatory domain: {0}",
        "Поточний регуляторний домен: {0}",
    )
    .replace("{0}", &cur_sum);
    let intro = format!("{cur_dom}\n{how_tr}");
    y = draw::draw_wrapped_text(
        surf, text, pad, y, iw, clip_top, clip_bot, &intro,
        11.8, scale, FontRole::UiRegular, pal.text_dim,
    );
    y += sc(12.0, scale);

    let cols = 3i32;
    let gap = sc(8.0, scale);
    let item_h = sc(30.0, scale);
    let rows = (regdomain::COUNTRIES.len() as i32 + cols - 1) / cols;
    let card_h = pad + rows * (item_h + gap) + pad;
    draw::draw_card_clipped(surf, Rect::new(pad, y, iw, card_h), clip_top, clip_bot, scale, &pal.tok);
    let cell_w = ((iw - 2 * pad - (cols - 1) * gap) / cols).max(80);
    for (idx, &(code, name)) in regdomain::COUNTRIES.iter().enumerate() {
        let r_i = (idx as i32) / cols;
        let c_i = (idx as i32) % cols;
        let rx = pad + pad + c_i * (cell_w + gap);
        let ry = y + pad + r_i * (item_h + gap);
        let rect = Rect::new(rx, ry, cell_w, item_h);
        let selected = st.wifi_reg_selected == code;
        let cname = tr_country_name(code, name);
        let lbl = format!("{code} · {cname}");
        draw::draw_button(
            surf, text, rect, &lbl, true, is_hovered_clipped(st, rect, clip_top, clip_bot),
            selected, scale, clip_top, clip_bot, pal,
        );
        push_hit_clipped(
            st, rect, clip_top, clip_bot, HitAction::RegDomainSelect(code.to_string()), CursorKind::Pointer,
        );
    }

    surf.fill_rect(0, h - footer_h, w, footer_h, pal.dialog);
    surf.fill_rect(0, h - footer_h, w, sc(1.0, scale).max(1), pal.border);
    let fbh = sc(30.0, scale);
    let by = h - footer_h + (footer_h - fbh) / 2;
    let apply_lbl = i18n::tr("Apply");
    let canc_lbl = i18n::tr("Cancel");
    let cw = pill_btn_width(text, canc_lbl, 92.0, scale);
    let aw = pill_btn_width(text, apply_lbl, 98.0, scale);
    let cancel_r = Rect::new(w - pad - cw, by, cw, fbh);
    let apply_r = Rect::new(cancel_r.x - aw - sc(8.0, scale), by, aw, fbh);
    let can_apply = st.wifi_reg_helper && st.gate.is_none();
    draw::draw_button(
        surf, text, apply_r, apply_lbl, can_apply, is_hovered(st, apply_r), true, scale, 0, h, pal,
    );
    draw::draw_button(
        surf, text, cancel_r, canc_lbl, true, is_hovered(st, cancel_r), false, scale, 0, h, pal,
    );
    if can_apply {
        push_hit(st, apply_r, HitAction::RegDomainApply, CursorKind::Pointer);
    }
    push_hit(st, cancel_r, HitAction::ReturnView, CursorKind::Pointer);
}

/// Column widths of Network Connections' Details view for a table `avail` pixels wide.
/// The Device name column takes whatever the fixed columns leave (it used to stay at
/// 210 dp and elide long adapter names next to a wide empty strip), down to 120 dp.
pub(crate) fn details_column_widths(avail: i32, scale: f32) -> [i32; 5] {
    let name = sc(200.0, scale);
    let status = sc(160.0, scale);
    let conn = sc(120.0, scale);
    let kind = sc(96.0, scale);
    let dev = (avail - name - status - conn - kind).max(sc(120.0, scale));
    [name, status, dev, conn, kind]
}

#[cfg(test)]
mod details_tests {
    use super::*;

    #[test]
    fn device_name_column_fills_the_table() {
        // 200% scale, the 1840 px wide window: the table is about 1740 px wide.
        let cw = details_column_widths(1740, 2.0);
        assert_eq!(cw.iter().sum::<i32>(), 1740);
        assert!(cw[2] > sc(210.0, 2.0));
        // Narrow table: Device name shrinks but keeps a usable minimum.
        let narrow = details_column_widths(500, 1.0);
        assert_eq!(narrow[2], 120);
        assert_eq!(narrow[0], 200);
    }
}
