//! Control Panel > Hardware and Sound > Power Options native X11 MIT-SHM UI.
//!
//! 1:1 visual & behavioral parity with `nfua-power/ui.py`:
//! - Four pages: `plans` ("Power Options"), `edit` ("Edit Plan Settings"),
//!   `buttons` ("System Settings"), and `advanced` ("Advanced Settings").
//! - Desktop & Laptop layouts (On battery / Plugged in columns, lid action, Battery saver,
//!   60 Hz auto-profile checkbox).
//! - Full toolkit integration: `window_geom`, `xcursor::CursorManager`, `wheel::WheelCoalescer`,
//!   `clipboard::ClipboardManager`, `context_menu::show_menubar_menu_with_expose`,
//!   `dialogs::show_about_dialog` / `show_shortcuts_dialog` (strict 90° sharp NFUA 3×3 logo).
//! - Zero-flicker MIT-SHM presentation with `BackPixmap::NONE` and `conn.sync()`.

use crate::cooling::{self, CoolingState};
use crate::icons::{self, GlyphKind};
use crate::power::{
    self, action_text, plan_text, PlansInfo, UpowerState, ACTIONS, LID_ACTIONS, PLANS,
    SAVER_LEVELS, UI_APP,
};
use crate::theme::{Palette, Rgb};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::mix_rgb;
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self as shell_theme, ThemeCache, UiStyle};
use nfua_common_rs::xkb;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_ui::math_ui::{self, SQUIRCLE_N};
use nfua_ui::watch::StyleWatch;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::HashSet;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, KeyButMask, Mapping};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Plans,
    Edit,
    Buttons,
    Advanced,
}

impl Page {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "plans" => Some(Self::Plans),
            "edit" => Some(Self::Edit),
            "buttons" => Some(Self::Buttons),
            "advanced" => Some(Self::Advanced),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plans => "plans",
            Self::Edit => "edit",
            Self::Buttons => "buttons",
            Self::Advanced => "advanced",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Plans => "Power Options",
            Self::Edit => "Edit Plan Settings",
            Self::Buttons => "System Settings",
            Self::Advanced => "Advanced Settings",
        }
    }
}

pub(crate) fn tr_power<'a>(s: &'a str) -> Cow<'a, str> {
    let cat = i18n::tr_dyn(s);
    if cat.as_ref() != s {
        return cat;
    }
    if !crate::is_uk() {
        return Cow::Borrowed(s);
    }
    match s {
        "Power Options" => Cow::Borrowed("Електроживлення"),
        "Edit Plan Settings" => Cow::Borrowed("Зміна параметрів схеми"),
        "System Settings" => Cow::Borrowed("Системні параметри"),
        "Advanced Settings" => Cow::Borrowed("Додаткові параметри"),
        "Control Panel" => Cow::Borrowed("Панель керування"),
        "Hardware and Sound" => Cow::Borrowed("Обладнання і звук"),
        "Search Control Panel" => Cow::Borrowed("Пошук у Панелі керування"),
        "Plans" => Cow::Borrowed("Схеми"),
        "Display & Sleep" => Cow::Borrowed("Екран і сон"),
        "Buttons & Lid" => Cow::Borrowed("Кнопки і кришка"),
        "Advanced" => Cow::Borrowed("Додатково"),
        "File" => Cow::Borrowed("Файл"),
        "Edit" => Cow::Borrowed("Правка"),
        "View" => Cow::Borrowed("Вигляд"),
        "Tools" => Cow::Borrowed("Сервіс"),
        "Close" => Cow::Borrowed("Закрити"),
        "Copy address" => Cow::Borrowed("Копіювати адресу"),
        "Refresh" => Cow::Borrowed("Оновити"),
        "Theme" => Cow::Borrowed("Тема"),
        "Follow the shell" => Cow::Borrowed("Як в оболонці"),
        "Dark" => Cow::Borrowed("Темна"),
        "Light" => Cow::Borrowed("Світла"),
        "Keyboard Shortcuts" => Cow::Borrowed("Комбінації клавіш"),
        "About Power Options" => Cow::Borrowed("Про «Електроживлення»"),
        "Power Options — Keyboard Shortcuts" => Cow::Borrowed("Електроживлення — Комбінації клавіш"),
        "Navigation" => Cow::Borrowed("Навігація"),
        "Back" => Cow::Borrowed("Назад"),
        "Forward" => Cow::Borrowed("Уперед"),
        "Up one level" => Cow::Borrowed("На рівень вище"),
        "Refresh power plans & status" => Cow::Borrowed("Оновити схеми живлення і стан"),
        "Copy Control Panel address" => Cow::Borrowed("Копіювати адресу Панелі керування"),
        "Return to Power Options" => Cow::Borrowed("Повернутися до «Електроживлення»"),
        "Navigate history" => Cow::Borrowed("Перехід історією"),
        "Control Panel Power Options and native logind power-button handler for NFUA OS." => {
            Cow::Borrowed("Панель керування «Електроживлення» та нативний обробник кнопки живлення logind для NFUA OS.")
        }
        "Manages power plans, per-plan display & sleep timeouts, and wakeup password protection." => {
            Cow::Borrowed("Керує схемами живлення, таймерами дисплея та сну для кожної схеми й захистом паролем при пробудженні.")
        }
        "Holds logind key/lid block inhibitors with zero-poll XInput2 + XSync handling." => {
            Cow::Borrowed("Утримує інгібітори кнопок і кришки logind з обробкою XInput2 + XSync без опитування.")
        }
        "Supports desktop & laptop AC/Battery profiles, Battery saver, and 3-tier cooling." => {
            Cow::Borrowed("Підтримує профілі живлення для ПК і ноутбуків (мережа/батарея), економію заряду й трирівневе охолодження.")
        }
        "Desktop \u{00b7} AC" => Cow::Borrowed("ПК \u{00b7} Від мережі"),
        "Laptop \u{00b7} Plugged In" => Cow::Borrowed("Ноутбук \u{00b7} Від мережі"),
        "Laptop \u{00b7} On Battery" => Cow::Borrowed("Ноутбук \u{00b7} Від батареї"),
        "Desktop Profile (AC) \u{2014} Auto-detected" => {
            Cow::Borrowed("Профіль ПК (від мережі) \u{2014} Визначено автоматично")
        }
        "Laptop Profile \u{b7} Plugged In (AC) \u{2014} Auto-detected" => {
            Cow::Borrowed("Профіль ноутбука \u{b7} Від мережі \u{2014} Визначено автоматично")
        }
        "Laptop Profile \u{b7} On Battery \u{2014} Auto-detected (Eco GPU/CPU floors active)" => {
            Cow::Borrowed("Профіль ноутбука \u{b7} Від батареї \u{2014} Визначено автоматично (активні еко-ліміти GPU/CPU)")
        }
        "Balanced" => Cow::Borrowed("Збалансований"),
        "Power Saver" | "Power saver" => Cow::Borrowed("Енергозбереження"),
        "High Performance" | "High performance" => Cow::Borrowed("Висока продуктивність"),
        "Maximum Performance" | "Maximum performance" => Cow::Borrowed("Максимальна продуктивність"),
        "ACTIVE" => Cow::Borrowed("АКТИВНА"),
        "Recommended" => Cow::Borrowed("Рекомендовано"),
        "NFUA Snappy P3 \u{00b7} Zero drag lag" => Cow::Borrowed("NFUA Snappy P3 \u{00b7} Плавність без затримок"),
        "Eco CPU & 405 MHz VRAM idle" => Cow::Borrowed("Еко CPU і 405 MHz VRAM у простої"),
        "Fast gaming & heavy workloads" => Cow::Borrowed("Швидкі ігри та важкі навантаження"),
        "Turbo locked \u{00b7} Never dims/sleeps" => Cow::Borrowed("Turbo зафіксовано \u{00b7} Не гасне і не спить"),
        "Not offered on this PC." => Cow::Borrowed("Не пропонується на цьому ПК."),
        "Plan settings \u{2192}" => Cow::Borrowed("Параметри схеми \u{2192}"),
        "Choose a power plan" => Cow::Borrowed("Виберіть схему живлення"),
        "Manage CPU, GPU VRAM clocks, sleep timeouts, and acoustic cooling for your PC." => {
            Cow::Borrowed("Налаштуйте частоти CPU і GPU VRAM, таймери сну та акустичне охолодження для вашого ПК.")
        }
        "Battery-friendly smoothness \u{2014} drops GPU VRAM to stock idle and uses eco CPU balance_power on battery, then automatically unlocks full Snappy P3 desktop clocks when plugged in." => {
            Cow::Borrowed("Плавність із турботою про батарею — знижує GPU VRAM до базового простою та вмикає еко-профіль CPU balance_power на батареї, а від мережі автоматично повертає повні частоти Snappy P3.")
        }
        "Instant zero-lag desktop without high idle power \u{2014} keeps a mid-tier GPU VRAM floor (P3, e.g. ~5001 MHz) and ~45% CPU floor on AC to eliminate 1-second 4K/high-Hz window drag lag while fans stay silent at 0%. Auto-drops to stock on laptop battery." => {
            Cow::Borrowed("Миттєвий відгук робочого столу без високого енергоспоживання в простої — утримує середній мінімум GPU VRAM (P3, ~5001 MHz) і ~45% мінімум CPU від мережі, щоб усунути затримки перетягування вікон у 4K, поки вентилятори мовчать на 0%. Автоматично знижується на батареї ноутбука.")
        }
        "Lowest idle power & max battery \u{2014} lets CPU drop to minimum MHz (powersave / EPP power) and GPU VRAM drop to stock 405 MHz (P8). Best for laptops on battery or quiet overnight idle." => {
            Cow::Borrowed("Мінімальне енергоспоживання в простої та максимум автономності — дозволяє CPU знижуватися до мінімальних MHz (powersave / EPP power), а GPU VRAM — до базових 405 MHz (P8). Найкраще для ноутбуків на батареї або тихого нічного простою.")
        }
        "Fast gaming & heavy work \u{2014} CPU performance governor (~65% floor, EPP performance), Snappy P3 GPU VRAM floor, and NVIDIA Adaptive boost (AMD peak profile) on AC." => {
            Cow::Borrowed("Швидкі ігри та важкі навантаження — регулятор CPU performance (мінімум ~65%, EPP performance), рівень GPU VRAM Snappy P3 і NVIDIA Adaptive boost (піковий профіль AMD) від мережі.")
        }
        "All out, zero downclocking \u{2014} locks CPU min clock to max (Turbo ON), locks GPU to Prefer Maximum Performance + full VRAM floor (no ramp delay), never sleeps, and never dims the display." => {
            Cow::Borrowed("Максимум без зниження частот — фіксує мінімальну частоту CPU на максимумі (Turbo ON), блокує GPU в режимі Prefer Maximum Performance із повним мінімумом VRAM (без затримки розгону), ніколи не засинає і не приглушує дисплей.")
        }
        "All timings \u{2192}" => Cow::Borrowed("Усі таймінги \u{2192}"),
        "On battery" => Cow::Borrowed("Від батареї"),
        "Plugged in" => Cow::Borrowed("Від мережі"),
        "Turn off the display:" => Cow::Borrowed("Вимикати дисплей:"),
        "Put computer to sleep:" => Cow::Borrowed("Переводити комп’ютер у сон:"),
        "Power button action:" => Cow::Borrowed("Дія кнопки живлення:"),
        "When closing the lid:" => Cow::Borrowed("При закритті кришки:"),
        "Turn off the display after:" => Cow::Borrowed("Вимикати дисплей через:"),
        "Put the computer to sleep after:" => Cow::Borrowed("Переводити комп’ютер у сон через:"),
        "When I press the power button:" => Cow::Borrowed("При натисканні кнопки живлення:"),
        "Fan boost (maximum cooling speed on verified hwmon control)" => {
            Cow::Borrowed("Форсаж вентиляторів (максимальні оберти через перевірений hwmon)")
        }
        "Laptop fan mode (lg-laptop):" => Cow::Borrowed("Режим вентиляторів ноутбука (lg-laptop):"),
        "read-only" => Cow::Borrowed("лише читання"),
        "unknown" => Cow::Borrowed("невідомо"),
        "none" => Cow::Borrowed("немає"),
        "Do nothing" => Cow::Borrowed("Нічого не робити"),
        "Sleep" => Cow::Borrowed("Сплячий режим"),
        "Hibernate" => Cow::Borrowed("Гібернація"),
        "Shut down" => Cow::Borrowed("Завершення роботи"),
        "Turn off the display" => Cow::Borrowed("Вимкнути дисплей"),
        "Ask what to do (Shut Down box)" => Cow::Borrowed("Запитати, що робити (діалог вимкнення)"),
        "Buttons & Wakeup" => Cow::Borrowed("Кнопки і пробудження"),
        "Sound / Audio Center" => Cow::Borrowed("Звук / Аудіоцентр"),
        "Control Panel Home" => Cow::Borrowed("Панель керування"),
        "Choose the display and sleep timeouts that you want this power plan to apply." => {
            Cow::Borrowed("Виберіть таймери вимкнення дисплея та сну, які застосовуватиме ця схема живлення.")
        }
        "Display & Sleep Timings" => Cow::Borrowed("Таймери дисплея та сну"),
        "Put the computer to sleep:" => Cow::Borrowed("Переводити комп’ютер у сон:"),
        "Turn the display off by:" => Cow::Borrowed("Спосіб вимкнення дисплея:"),
        "Battery Saver & Auto Refresh" => Cow::Borrowed("Економія заряду й авточастота"),
        "Turn battery saver on automatically at:" => {
            Cow::Borrowed("Автоматично вмикати економію заряду на:")
        }
        "Never" => Cow::Borrowed("Ніколи"),
        "Auto-switch to 60 Hz & Power saver on battery (restore previous rate & plan on AC)" => {
            Cow::Borrowed("Автоперемикання на 60 Гц і Енергозбереження на батареї (повертати частоту й схему від мережі)")
        }
        "Restore default settings for this plan" => {
            Cow::Borrowed("Відновити типові налаштування для цієї схеми")
        }
        "Change advanced power settings \u{2192}" => {
            Cow::Borrowed("Змінити додаткові параметри живлення \u{2192}")
        }
        "Save changes" => Cow::Borrowed("Зберегти зміни"),
        "Cancel" => Cow::Borrowed("Скасувати"),
        "Power buttons, lid & wakeup security" => {
            Cow::Borrowed("Кнопки живлення, кришка та захист пробудження")
        }
        "Choose what happens when you press physical hardware buttons or wake the computer from sleep. These settings apply across all power plans." => {
            Cow::Borrowed("Виберіть дію при натисканні фізичних кнопок або пробудженні комп’ютера зі сну. Ці параметри діють для всіх схем живлення.")
        }
        "Power and sleep buttons and lid settings" => {
            Cow::Borrowed("Налаштування кнопок живлення, сну та кришки")
        }
        "Power and sleep buttons settings" => Cow::Borrowed("Налаштування кнопок живлення і сну"),
        "When I press the sleep button:" => Cow::Borrowed("При натисканні кнопки сну:"),
        "When I close the lid:" => Cow::Borrowed("При закритті кришки:"),
        "Password protection on wakeup" => Cow::Borrowed("Захист паролем при пробудженні"),
        "Require a password (recommended)" => Cow::Borrowed("Вимагати пароль (рекомендовано)"),
        "When your computer wakes from sleep, no one can use it without entering your unlock password." => {
            Cow::Borrowed("Після виходу комп’ютера зі сну ніхто не зможе ним користуватися без введення пароля розблокування.")
        }
        "Don't require a password" => Cow::Borrowed("Не вимагати пароль"),
        "When your computer wakes from sleep, anyone nearby can use it immediately without unlocking." => {
            Cow::Borrowed("Після виходу комп’ютера зі сну будь-хто поруч зможе одразу ним користуватися без розблокування.")
        }
        "Active Power Button Handler" => Cow::Borrowed("Активний обробник кнопки живлення"),
        "\"Ask what to do\" opens the taskbar's Shut Down box. \"Shut down\" gives the 5-second notice with Cancel first. Holding the power button down for several seconds still switches the PC off in hardware." => {
            Cow::Borrowed("«Запитати, що робити» відкриває діалог завершення роботи на панелі завдань. «Завершення роботи» спершу показує 5-секундне попередження з кнопкою «Скасувати». Утримання кнопки живлення впродовж кількох секунд усе одно вимикає ПК апаратно.")
        }
        "Advanced power settings" => Cow::Borrowed("Додаткові параметри живлення"),
        "Select a power plan below, then click any setting value to customize timeouts, locks, buttons, or cooling." => {
            Cow::Borrowed("Виберіть схему живлення нижче й натисніть значення будь-якого параметра, щоб змінити таймери, блокування, кнопки або охолодження.")
        }
        "Customizing plan:" => Cow::Borrowed("Налаштування схеми:"),
        " [Active]" => Cow::Borrowed(" [Активна]"),
        "Turn off hard disk after" => Cow::Borrowed("Вимикати жорсткий диск через"),
        "Turn off hard disk after (set when this plan is chosen)" => {
            Cow::Borrowed("Вимикати жорсткий диск через (застосовується при виборі цієї схеми)")
        }
        "Turn off display after (Plugged in)" => {
            Cow::Borrowed("Вимикати дисплей через (Від мережі)")
        }
        "Turn off display after (On battery)" => {
            Cow::Borrowed("Вимикати дисплей через (Від батареї)")
        }
        "Display power-off method" => Cow::Borrowed("Спосіб вимкнення дисплея"),
        "Brightness to 0" => Cow::Borrowed("Яскравість на 0"),
        "Brightness to 0 (the local screen-off program; keeps the display link up, a key press turns it on)" => {
            Cow::Borrowed("Яскравість на 0 (локальна програма гасіння екрана; зберігає з’єднання з дисплеєм, натискання клавіші вмикає його)")
        }
        "Signal off (DPMS)" => Cow::Borrowed("Вимкнення сигналу (DPMS)"),
        "Sleep after (Plugged in)" => Cow::Borrowed("Сон через (Від мережі)"),
        "Sleep after (On battery)" => Cow::Borrowed("Сон через (Від батареї)"),
        "Require a password on wakeup" => Cow::Borrowed("Вимагати пароль при пробудженні"),
        "Yes" => Cow::Borrowed("Так"),
        "No" => Cow::Borrowed("Ні"),
        "Lock screen on idle" => Cow::Borrowed("Блокувати екран при простої"),
        "Lock screen on idle (set when this plan is chosen)" => {
            Cow::Borrowed("Блокувати екран при простої (застосовується при виборі цієї схеми)")
        }
        "Power button action (Plugged in)" => Cow::Borrowed("Дія кнопки живлення (Від мережі)"),
        "Sleep button action (Plugged in)" => Cow::Borrowed("Дія кнопки сну (Від мережі)"),
        "Lid close action (Plugged in)" => Cow::Borrowed("Дія при закритті кришки (Від мережі)"),
        "Lid close action (On battery)" => Cow::Borrowed("Дія при закритті кришки (Від батареї)"),
        "ACPI platform profile" => Cow::Borrowed("Профіль платформи ACPI"),
        "Not exposed" => Cow::Borrowed("Недоступно"),
        "Verified hwmon fan boost" => Cow::Borrowed("Перевірений форсаж вентиляторів hwmon"),
        "Hard disk" => Cow::Borrowed("Жорсткий диск"),
        "Display" => Cow::Borrowed("Дисплей"),
        "Sleep " => Cow::Borrowed("Сон "),
        "Power buttons and lid" => Cow::Borrowed("Кнопки живлення та кришка"),
        "Cooling and fan profile" => Cow::Borrowed("Охолодження та профіль вентиляторів"),
        "Battery" => Cow::Borrowed("Батарея"),
        "Battery saver auto-threshold" => Cow::Borrowed("Автопоріг економії заряду"),
        "Auto-switch to 60 Hz on battery" => Cow::Borrowed("Автоперехід на 60 Гц від батареї"),
        "On" => Cow::Borrowed("Увімк."),
        "Off" => Cow::Borrowed("Вимк."),
        "auto" => Cow::Borrowed("Авто"),
        "on" => Cow::Borrowed("Увімк."),
        "off" => Cow::Borrowed("Вимк."),
        "Restore plan defaults" => Cow::Borrowed("Відновити типові для схеми"),
        "OK" => Cow::Borrowed("Гаразд"),
        "Apply" => Cow::Borrowed("Застосувати"),
        "Normal" => Cow::Borrowed("Звичайний"),
        "Low / Silent" => Cow::Borrowed("Низький / Тихий"),
        "High / Performance" => Cow::Borrowed("Високий / Продуктивність"),
        "No Noise" => Cow::Borrowed("Без шуму"),
        "Auto (follow power plan)" => Cow::Borrowed("Авто (за схемою живлення)"),
        READ_ONLY_TEXT => Cow::Borrowed(
            "Лише читання: «Електроживлення» відкрито з сесії автоматизації, тому нічого не змінено.",
        ),
        _ => Cow::Borrowed(s),
    }
}

fn tr_plan_text(name: &str) -> Cow<'static, str> {
    tr_power(plan_text(name))
}

fn tr_time_text(minutes: i64) -> String {
    if minutes <= 0 {
        return tr_power("Never").into_owned();
    }
    let h = minutes / 60;
    let m = minutes % 60;
    if crate::is_uk() {
        if h > 0 && m > 0 {
            let hw = crate::uk_plural(h, "година", "години", "годин");
            let mw = crate::uk_plural(m, "хвилина", "хвилини", "хвилин");
            return format!("{h} {hw} {m} {mw}");
        }
        if h > 0 {
            let hw = crate::uk_plural(h, "година", "години", "годин");
            return format!("{h} {hw}");
        }
        let mw = crate::uk_plural(m, "хвилина", "хвилини", "хвилин");
        return format!("{m} {mw}");
    }
    if h > 0 && m > 0 {
        return match (h, m) {
            (1, 1) => crate::tr_tpl("1 hour 1 minute", "1 година 1 хвилина").to_string(),
            (1, _) => crate::tr_tpl("1 hour {0} minutes", "1 година {0} хвилин")
                .replace("{0}", &m.to_string()),
            (_, 1) => crate::tr_tpl("{0} hours 1 minute", "{0} годин 1 хвилина")
                .replace("{0}", &h.to_string()),
            _ => crate::tr_tpl("{0} hours {1} minutes", "{0} годин {1} хвилин")
                .replace("{0}", &h.to_string())
                .replace("{1}", &m.to_string()),
        };
    }
    if h > 0 {
        return if h == 1 {
            crate::tr_tpl("1 hour", "1 година").to_string()
        } else {
            crate::tr_tpl("{0} hours", "{0} годин").replace("{0}", &h.to_string())
        };
    }
    if m == 1 {
        crate::tr_tpl("1 minute", "1 хвилина").to_string()
    } else {
        crate::tr_tpl("{0} minutes", "{0} хвилин").replace("{0}", &m.to_string())
    }
}

fn tr_error_text<'a>(s: &'a str) -> Cow<'a, str> {
    if let Some(tail) = s.strip_prefix("Not saved: ") {
        return Cow::Owned(
            crate::tr_tpl("Not saved: {0}", "Не збережено: {0}").replace("{0}", tail),
        );
    }
    tr_power(s)
}

fn tr_upower_state(s: &str) -> Cow<'_, str> {
    Cow::Borrowed(match s {
        "charging" => crate::tr_tpl("charging", "заряджається"),
        "discharging" => crate::tr_tpl("discharging", "розряджається"),
        "empty" => crate::tr_tpl("empty", "розряджена"),
        "fully charged" => crate::tr_tpl("fully charged", "повністю заряджена"),
        "pending charge" => crate::tr_tpl("pending charge", "очікує заряджання"),
        "pending discharge" => crate::tr_tpl("pending discharge", "очікує розряджання"),
        "unknown" => crate::tr_tpl("unknown", "невідомо"),
        other => other,
    })
}

pub struct UiOpts {
    pub page: Page,
    pub standalone: bool,
    pub shot: Option<PathBuf>,
    pub theme_override: Option<bool>,
    pub style_override: Option<UiStyle>,
    pub show_extra: bool,
    pub laptop_demo: bool,
}

impl Default for UiOpts {
    fn default() -> Self {
        Self {
            page: Page::Plans,
            standalone: false,
            shot: None,
            theme_override: None,
            style_override: None,
            show_extra: false,
            laptop_demo: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HitId {
    Back,
    Forward,
    Recent,
    Up,
    Refresh,
    Search,
    Crumb(usize),
    Menu(usize),
    NavTab(Page),
    SideHome,
    SideButtons,
    SideDisplay,
    SideSound,
    PlanRadio(String),
    PlanEdit(String),
    QuickDisplayCombo,
    QuickDisplayBatteryCombo,
    QuickSleepCombo,
    QuickSleepBatteryCombo,
    QuickPowerCombo,
    QuickPowerBatteryCombo,
    QuickLidCombo,
    QuickLidBatteryCombo,
    FanBoostCheck,
    VendorFanCombo,
    EditDisplayCombo,
    EditSleepCombo,
    EditDisplayBatteryCombo,
    EditSleepBatteryCombo,
    EditMethodCombo,
    EditSaverCombo,
    EditAutoProfileCheck,
    EditRestoreDefaults,
    EditOpenAdvanced,
    BtnPowerCombo,
    BtnSleepCombo,
    BtnPowerBatteryCombo,
    BtnSleepBatteryCombo,
    BtnLidCombo,
    BtnLidBatteryCombo,
    PwRadio(bool),
    SaveBtn,
    CancelBtn,
    AdvPlanCombo,
    AdvToggleGroup(String),
    AdvPickSetting(String),
    AdvRestoreDefaults,
    AdvApplyBtn,
    AdvOkBtn,
    AdvCancelBtn,
}

#[derive(Debug, Clone)]
struct HitZone {
    rect: Rect,
    id: HitId,
    cursor: CursorKind,
    enabled: bool,
}

#[derive(Debug, Clone)]
struct EditDraft {
    plan: String,
    display_off: i64,
    sleep_after: i64,
    display_off_battery: i64,
    sleep_after_battery: i64,
    display_method: String,
    saver_threshold: i64,
    ac_battery_auto_profile: bool,
    hdd_spindown: i64,
    lock_on_idle: bool,
}

#[derive(Debug, Clone)]
struct ButtonsDraft {
    button: String,
    sleep_button: String,
    button_battery: String,
    sleep_button_battery: String,
    lid: String,
    lid_battery: String,
    wakeup_password: bool,
}

struct AppState {
    page: Page,
    history: Vec<Page>,
    pos: usize,
    laptop_demo: bool,
    laptop: bool,
    form_factor: FormFactor,
    has_method: bool,
    can_sleep: bool,
    plans: PlansInfo,
    settings: Map<String, Value>,
    outside: Map<String, Value>,
    upower: UpowerState,
    cooling: CoolingState,
    editing_plan: Option<String>,
    edit_draft: EditDraft,
    buttons_draft: ButtonsDraft,
    adv_expanded: HashSet<String>,
    adv_selected: Option<String>,
    adv_plan: String,
    search_text: String,
    search_focused: bool,
    result_error: Option<String>,
    /// Opened from an automation session (agent-session env / NFUA_AUTOMATION): show everything, change nothing.
    read_only: bool,
    scroll_y: i32,
    content_h: i32,
    viewport_h: i32,
    body_sb: Option<VScrollbar>,
    sb_drag: Option<i32>,
    sb_hover: bool,
    hover: Option<HitId>,
    hits: Vec<HitZone>,
    menubar_rects: Vec<Rect>,
    crumb_targets: Vec<(String, CrumbTarget)>,
    started_cmds: Vec<Vec<String>>,
    theme_pin: String,
    theme_override: Option<bool>,
    style_override: Option<UiStyle>,
    pal: Palette,
}

#[derive(Debug, Clone)]
enum CrumbTarget {
    Page(Page),
    Cmd(Vec<String>),
}

impl AppState {
    fn new(opts: &UiOpts) -> Self {
        let mut st = Self::offline(opts);
        st.refresh();
        st
    }

    /// State with built-in defaults, before the first `refresh()` (no tools, no buses).
    fn offline(opts: &UiOpts) -> Self {
        // All four power plans are always shown directly under Preferred plans; keep `--show-extra` accepted for compatibility.
        let _ = opts.show_extra;
        Self {
            page: opts.page,
            history: vec![opts.page],
            pos: 0,
            laptop_demo: opts.laptop_demo,
            laptop: false,
            form_factor: FormFactor::Desktop,
            has_method: false,
            can_sleep: true,
            plans: PlansInfo::default(),
            settings: Map::new(),
            outside: Map::new(),
            upower: UpowerState::default(),
            cooling: cooling::inspect(None, false),
            editing_plan: None,
            edit_draft: EditDraft {
                plan: "balanced".into(),
                display_off: 10,
                sleep_after: 30,
                display_off_battery: 5,
                sleep_after_battery: 15,
                display_method: "dpms".into(),
                saver_threshold: 20,
                ac_battery_auto_profile: false,
                hdd_spindown: 20,
                lock_on_idle: true,
            },
            buttons_draft: ButtonsDraft {
                button: "ask".into(),
                sleep_button: "nothing".into(),
                button_battery: "ask".into(),
                sleep_button_battery: "nothing".into(),
                lid: "sleep".into(),
                lid_battery: "sleep".into(),
                wakeup_password: true,
            },
            adv_expanded: ["hard_disk", "display", "sleep", "buttons", "cooling", "battery"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            adv_selected: None,
            adv_plan: "balanced".into(),
            search_text: String::new(),
            search_focused: false,
            result_error: None,
            read_only: cooling::in_automation(),
            scroll_y: 0,
            content_h: 0,
            viewport_h: 0,
            body_sb: None,
            sb_drag: None,
            sb_hover: false,
            hover: None,
            hits: Vec::new(),
            menubar_rects: Vec::new(),
            crumb_targets: Vec::new(),
            started_cmds: Vec::new(),
            theme_pin: "follow".into(),
            theme_override: opts.theme_override,
            style_override: opts.style_override,
            pal: Palette::resolve_with_style("follow", opts.theme_override, opts.style_override),
        }
    }

    fn refresh(&mut self) {
        // One `powerprofilesctl list` per refresh, shared by every reader below.
        self.plans = power::plans();
        let active = power::active_plan_from(Some(&self.plans));
        self.settings = power::settings(Some(&active), None);
        self.outside = power::outside_state_with(&self.plans);
        self.upower = power::upower(None);
        if self.laptop_demo {
            self.upower.reachable = true;
            self.upower.lid_present = true;
            self.upower.battery.present = true;
            self.upower.battery.percent = Some(78.0);
            self.upower.battery.state = Some("discharging".into());
        }
        self.laptop = self.upower.is_laptop();
        self.form_factor = if self.laptop {
            FormFactor::Laptop
        } else {
            detect_form_factor()
        };
        self.cooling = power::cooling_state(Some(!cooling::in_automation()));
        self.has_method = power::override_prog("display_off").is_some();
        self.can_sleep = power::possible("sleep");
        self.theme_pin = self
            .settings
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("follow")
            .to_string();
        self.pal = Palette::resolve_with_style(&self.theme_pin, self.theme_override, self.style_override);
        self.result_error = None;
        self.reload_drafts();
        self.rebuild_crumbs();
    }

    fn reload_drafts(&mut self) {
        let active = self
            .plans
            .active
            .clone()
            .unwrap_or_else(|| "balanced".into());
        let plan = self
            .editing_plan
            .clone()
            .unwrap_or_else(|| active.clone());
        let pt = power::timeouts_for_plan(Some(&plan), None);
        let pdef = power::plan_defaults(&plan);
        let hdd_spindown = if plan == active {
            self.settings
                .get("hdd_spindown")
                .and_then(Value::as_i64)
                .unwrap_or(pdef.hdd_spindown)
        } else {
            pdef.hdd_spindown
        };
        let lock_on_idle = if plan == active {
            self.settings
                .get("lock_on_idle")
                .and_then(Value::as_bool)
                .unwrap_or(pdef.lock_on_idle)
        } else {
            pdef.lock_on_idle
        };
        self.edit_draft = EditDraft {
            plan: plan.clone(),
            display_off: pt.get("display_off").and_then(Value::as_i64).unwrap_or(pdef.display_off),
            sleep_after: pt.get("sleep_after").and_then(Value::as_i64).unwrap_or(pdef.sleep_after),
            display_off_battery: pt
                .get("display_off_battery")
                .and_then(Value::as_i64)
                .unwrap_or(pdef.display_off_battery),
            sleep_after_battery: pt
                .get("sleep_after_battery")
                .and_then(Value::as_i64)
                .unwrap_or(pdef.sleep_after_battery),
            display_method: self
                .settings
                .get("display_method")
                .and_then(Value::as_str)
                .unwrap_or("dpms")
                .to_string(),
            saver_threshold: self
                .settings
                .get("saver_threshold")
                .and_then(Value::as_i64)
                .unwrap_or(20),
            ac_battery_auto_profile: self
                .settings
                .get("ac_battery_auto_profile")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hdd_spindown,
            lock_on_idle,
        };
        self.adv_plan = plan;
        self.buttons_draft = ButtonsDraft {
            button: self
                .settings
                .get("button")
                .and_then(Value::as_str)
                .unwrap_or("ask")
                .to_string(),
            sleep_button: self
                .settings
                .get("sleep_button")
                .and_then(Value::as_str)
                .unwrap_or("nothing")
                .to_string(),
            button_battery: self
                .settings
                .get("button_battery")
                .and_then(Value::as_str)
                .unwrap_or("ask")
                .to_string(),
            sleep_button_battery: self
                .settings
                .get("sleep_button_battery")
                .and_then(Value::as_str)
                .unwrap_or("nothing")
                .to_string(),
            lid: self
                .settings
                .get("lid")
                .and_then(Value::as_str)
                .unwrap_or("sleep")
                .to_string(),
            lid_battery: self
                .settings
                .get("lid_battery")
                .and_then(Value::as_str)
                .unwrap_or("sleep")
                .to_string(),
            wakeup_password: self
                .settings
                .get("wakeup_password")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        };
    }

    fn rebuild_crumbs(&mut self) {
        let mut c = vec![
            (
                "Control Panel".into(),
                CrumbTarget::Cmd(vec!["nfua-settings".into(), "--control".into(), "home".into()]),
            ),
            (
                "Hardware and Sound".into(),
                CrumbTarget::Cmd(vec![
                    "nfua-settings".into(),
                    "--control".into(),
                    "hardware".into(),
                ]),
            ),
            ("Power Options".into(), CrumbTarget::Page(Page::Plans)),
        ];
        if self.page != Page::Plans {
            c.push((self.page.title().into(), CrumbTarget::Page(self.page)));
        }
        self.crumb_targets = c;
    }

    fn navigate(&mut self, page: Page, remember: bool) {
        if page == Page::Plans {
            self.editing_plan = None;
        }
        if remember {
            self.history.truncate(self.pos + 1);
            self.history.push(page);
            self.pos = self.history.len() - 1;
        }
        self.page = page;
        self.scroll_y = 0;
        self.sb_drag = None;
        self.sb_hover = false;
        self.refresh();
    }

    fn go_back(&mut self) {
        if self.pos > 0 {
            self.pos -= 1;
            let target = self.history[self.pos];
            self.navigate(target, false);
        }
    }

    fn go_forward(&mut self) {
        if self.pos + 1 < self.history.len() {
            self.pos += 1;
            let target = self.history[self.pos];
            self.navigate(target, false);
        }
    }

    fn go_up(&mut self) {
        if self.page == Page::Plans {
            self.launch_cmd(&["nfua-settings", "--control", "hardware"]);
        } else {
            self.navigate(Page::Plans, true);
        }
    }

    fn launch_cmd(&mut self, argv: &[&str]) {
        let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        self.started_cmds.push(owned.clone());
        if owned.is_empty() {
            return;
        }
        if let Some(exe) = power::which(&owned[0]) {
            let mut cmd = Command::new(exe);
            cmd.args(&owned[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = paths::spawn_reaped(&mut cmd);
        }
    }

    /// True (and the reason shown) when this window must not change anything.
    fn refuse_write(&mut self) -> bool {
        if self.read_only {
            self.result_error = Some(READ_ONLY_TEXT.into());
        }
        self.read_only
    }

    fn choose_plan(&mut self, name: &str) {
        if self.plans.active.as_deref() == Some(name) {
            return;
        }
        if self.refuse_write() {
            return;
        }
        let (ok, text) = power::set_plan(name);
        self.refresh();
        if !ok {
            self.result_error = Some(text);
        }
    }

    fn set_theme(&mut self, key: &str) {
        if !self.read_only {
            let mut vals = Map::new();
            vals.insert("theme".into(), json!(key));
            let _ = power::send_settings(&vals);
        }
        // Read-only sessions still switch the look of this window, they just do not save it.
        self.theme_override = None;
        self.theme_pin = key.to_string();
        self.pal = Palette::resolve_with_style(&self.theme_pin, None, self.style_override);
    }

    fn save_quick_timeout(&mut self, key: &str, val: i64) {
        if self.refuse_write() {
            return;
        }
        let plan = self
            .plans
            .active
            .clone()
            .unwrap_or_else(|| "balanced".into());
        let mut timeouts = Map::new();
        timeouts.insert(key.to_string(), json!(val));
        let (ok, text) = power::send_plan_timeouts(&plan, &timeouts);
        self.refresh();
        if !ok {
            self.result_error = Some(format!("Not saved: {text}"));
        }
    }

    fn save_quick_setting(&mut self, key: &str, val: Value) {
        if self.refuse_write() {
            return;
        }
        let mut vals = Map::new();
        vals.insert(key.to_string(), val);
        let (ok, text) = power::send_settings(&vals);
        self.refresh();
        if !ok {
            self.result_error = Some(format!("Not saved: {text}"));
        }
    }

    fn restore_edit_defaults(&mut self) {
        let pdef = power::plan_defaults(&self.edit_draft.plan);
        self.edit_draft.display_off = pdef.display_off;
        self.edit_draft.sleep_after = pdef.sleep_after;
        self.edit_draft.display_off_battery = pdef.display_off_battery;
        self.edit_draft.sleep_after_battery = pdef.sleep_after_battery;
        self.edit_draft.hdd_spindown = pdef.hdd_spindown;
        self.edit_draft.lock_on_idle = pdef.lock_on_idle;
        self.edit_draft.display_method = "dpms".into();
        self.edit_draft.saver_threshold = 20;
        self.edit_draft.ac_battery_auto_profile = false;
    }

    /// Per-plan timeouts and the other Edit Plan Settings values, taken from the drafts.
    fn edit_payload(&self) -> (Map<String, Value>, Map<String, Value>) {
        let mut timeouts = Map::new();
        timeouts.insert("display_off".into(), json!(self.edit_draft.display_off));
        if self.can_sleep {
            timeouts.insert("sleep_after".into(), json!(self.edit_draft.sleep_after));
        }
        let mut other = Map::new();
        if self.has_method {
            other.insert("display_method".into(), json!(self.edit_draft.display_method));
        }
        if self.laptop {
            timeouts.insert(
                "display_off_battery".into(),
                json!(self.edit_draft.display_off_battery),
            );
            if self.can_sleep {
                timeouts.insert(
                    "sleep_after_battery".into(),
                    json!(self.edit_draft.sleep_after_battery),
                );
            }
            if self.plans.offered.iter().any(|p| p == "power-saver") {
                other.insert(
                    "saver_threshold".into(),
                    json!(self.edit_draft.saver_threshold),
                );
            }
            other.insert(
                "ac_battery_auto_profile".into(),
                json!(self.edit_draft.ac_battery_auto_profile),
            );
        }
        (timeouts, other)
    }

    /// Write a payload; `Err` carries the "Not saved" text.
    fn write_payload(
        plan: &str,
        timeouts: &Map<String, Value>,
        settings: &[&Map<String, Value>],
    ) -> Result<(), String> {
        let (ok, text) = power::send_plan_timeouts(plan, timeouts);
        if !ok {
            return Err(format!("Not saved: {text}"));
        }
        for vals in settings.iter().filter(|m| !m.is_empty()) {
            let (ok, text) = power::send_settings(vals);
            if !ok {
                return Err(format!("Not saved: {text}"));
            }
        }
        Ok(())
    }

    fn save_edit(&mut self, go_back_to_plans: bool) {
        if self.refuse_write() {
            return;
        }
        let (timeouts, other) = self.edit_payload();
        if let Err(e) = Self::write_payload(&self.edit_draft.plan, &timeouts, &[&other]) {
            self.result_error = Some(e);
            return;
        }
        if go_back_to_plans {
            self.navigate(Page::Plans, true);
        } else {
            self.refresh();
        }
    }

    fn save_buttons(&mut self) {
        if self.refuse_write() {
            return;
        }
        let mut vals = Map::new();
        vals.insert("button".into(), json!(self.buttons_draft.button));
        vals.insert("sleep_button".into(), json!(self.buttons_draft.sleep_button));
        vals.insert(
            "wakeup_password".into(),
            json!(self.buttons_draft.wakeup_password),
        );
        if self.laptop {
            vals.insert(
                "button_battery".into(),
                json!(self.buttons_draft.button_battery),
            );
            vals.insert(
                "sleep_button_battery".into(),
                json!(self.buttons_draft.sleep_button_battery),
            );
            vals.insert("lid".into(), json!(self.buttons_draft.lid));
            vals.insert("lid_battery".into(), json!(self.buttons_draft.lid_battery));
        }
        let (ok, text) = power::send_settings(&vals);
        if ok {
            self.navigate(Page::Plans, true);
        } else {
            self.result_error = Some(format!("Not saved: {text}"));
        }
    }

    /// Everything Advanced settings' OK / Apply writes, from ONE snapshot of the drafts.
    /// (It used to save the timeouts first, which refreshed and reloaded every draft from disk,
    /// so the hard disk, idle lock, button, wakeup password and lid edits were thrown away.)
    fn advanced_payload(&self) -> (Map<String, Value>, Map<String, Value>, Map<String, Value>) {
        let (timeouts, other) = self.edit_payload();
        let globals = advanced_global_values(
            &self.buttons_draft,
            &self.edit_draft,
            self.adv_plan_is_active(),
            self.laptop,
        );
        (timeouts, other, globals)
    }

    fn save_advanced(&mut self, close_after: bool) {
        if self.refuse_write() {
            return;
        }
        let (timeouts, other, globals) = self.advanced_payload();
        if let Err(e) = Self::write_payload(&self.edit_draft.plan, &timeouts, &[&other, &globals]) {
            self.result_error = Some(e);
            return;
        }
        if close_after {
            self.navigate(Page::Plans, true);
        } else {
            self.refresh();
        }
    }

    fn adv_plan_is_active(&self) -> bool {
        plan_is_active(self.plans.active.as_deref(), &self.edit_draft.plan)
    }

    fn address_string(&self) -> String {
        self.crumb_targets
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join("\\")
    }

    fn state_json(&self) -> Value {
        let crumbs: Vec<&str> = self.crumb_targets.iter().map(|(t, _)| t.as_str()).collect();
        let hist: Vec<&str> = self.history.iter().map(|p| p.as_str()).collect();
        let mut st = Map::new();
        st.insert("page".into(), json!(self.page.as_str()));
        st.insert("title".into(), json!(self.page.title()));
        st.insert("crumbs".into(), json!(crumbs));
        st.insert("history".into(), json!(hist));
        st.insert("pos".into(), json!(self.pos));
        st.insert("started".into(), json!(self.started_cmds));
        st.insert("theme".into(), json!(if self.pal.light { "light" } else { "dark" }));
        st.insert("ui_style".into(), json!(self.pal.style.as_str()));
        st.insert("laptop".into(), json!(self.laptop));
        st.insert("read_only".into(), json!(self.read_only));

        match self.page {
            Page::Plans => {
                let mut pm = Map::new();
                for &n in PLANS {
                    pm.insert(
                        n.into(),
                        json!({
                            "checked": self.plans.active.as_deref() == Some(n),
                            "enabled": true,
                        }),
                    );
                }
                st.insert("plans".into(), Value::Object(pm));
                st.insert("cooling".into(), self.cooling.to_json());
                st.insert("fan_boost_shown".into(), json!(self.cooling.fan_boost_available));
                st.insert("vendor_fan_shown".into(), json!(self.cooling.vendor_fan.available));
            }
            Page::Edit | Page::Advanced => {
                st.insert("editing_plan".into(), json!(self.edit_draft.plan));
                st.insert("display".into(), json!(self.edit_draft.display_off));
                st.insert("sleep".into(), json!(self.edit_draft.sleep_after));
                st.insert(
                    "method".into(),
                    if self.has_method {
                        json!(self.edit_draft.display_method)
                    } else {
                        Value::Null
                    },
                );
                st.insert("sleep_enabled".into(), json!(self.can_sleep));
                if self.laptop {
                    st.insert(
                        "display_battery".into(),
                        json!(self.edit_draft.display_off_battery),
                    );
                    st.insert(
                        "sleep_battery".into(),
                        json!(self.edit_draft.sleep_after_battery),
                    );
                    st.insert("saver".into(), json!(self.edit_draft.saver_threshold));
                    st.insert(
                        "ac_battery_auto_profile".into(),
                        json!(self.edit_draft.ac_battery_auto_profile),
                    );
                }
            }
            Page::Buttons => {
                let choices: Vec<&str> = ACTIONS
                    .iter()
                    .copied()
                    .filter(|a| power::possible(a))
                    .collect();
                st.insert("power".into(), json!(self.buttons_draft.button));
                st.insert("sleepkey".into(), json!(self.buttons_draft.sleep_button));
                st.insert("choices".into(), json!(choices));
                st.insert("wakeup_password".into(), json!(self.buttons_draft.wakeup_password));
                if self.laptop {
                    let lid_choices: Vec<&str> = LID_ACTIONS
                        .iter()
                        .copied()
                        .filter(|a| power::possible(a))
                        .collect();
                    st.insert("power_battery".into(), json!(self.buttons_draft.button_battery));
                    st.insert(
                        "sleepkey_battery".into(),
                        json!(self.buttons_draft.sleep_button_battery),
                    );
                    st.insert("lid".into(), json!(self.buttons_draft.lid));
                    st.insert("lid_battery".into(), json!(self.buttons_draft.lid_battery));
                    st.insert("lid_choices".into(), json!(lid_choices));
                }
            }
        }
        Value::Object(st)
    }
}

// ------------------------------------------------------------------ Text wrapping helper

fn wrap_lines(
    text_eng: &mut TextEngine,
    s: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    if s.is_empty() || max_w <= 20 {
        return vec![s.to_string()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if text_eng.measure_width(&cand, logical_px, scale, role) <= max_w || cur.is_empty() {
            cur = cand;
        } else {
            lines.push(cur);
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
    underline: bool,
    clip_top: i32,
    clip_bot: i32,
) -> (i32, i32) {
    let lines = wrap_lines(text_eng, s, max_w, logical_px, scale, role);
    let (asc, _desc, lh) = text_eng.line_metrics(logical_px, scale, role);
    let step = lh + (2.0 * scale).round() as i32;
    let bw = surf.width();
    let bh = surf.height();
    let mut max_line_w = 0i32;
    let mut cy = y;
    for line in &lines {
        let lw = text_eng.measure_width(line, logical_px, scale, role);
        max_line_w = max_line_w.max(lw);
        if cy + step >= clip_top && cy <= clip_bot {
            text_eng.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                x,
                cy + asc,
                x + max_w,
                line,
                logical_px,
                scale,
                role,
                color,
            );
            if underline {
                let uy = cy + asc + (2.0 * scale).round().max(1.0) as i32;
                let ut = scale.round().max(1.0) as i32;
                surf.fill_rect(x, uy, lw, ut, color);
            }
        }
        cy += step;
    }
    (max_line_w, (lines.len() as i32) * step)
}

// ------------------------------------------------------------------ Renderer

fn px(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

fn fill_box(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r_in: i32, rgb: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r_in.clamp(0, (w / 2).min(h / 2));
    if r <= 0 {
        surf.fill_rect(x, y, w, h, rgb);
    } else {
        math_ui::fill_squircle_rect(surf, x, y, w, h, r, SQUIRCLE_N, rgb);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_box(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r_in: i32, thick: i32, rgb: Rgb) {
    if w <= 0 || h <= 0 || thick <= 0 {
        return;
    }
    let r = r_in.clamp(0, (w / 2).min(h / 2));
    if r <= 0 {
        surf.stroke_rect(x, y, w, h, thick, rgb);
    } else {
        math_ui::stroke_squircle_rect(surf, x, y, w, h, r, thick, SQUIRCLE_N, rgb);
    }
}

/// Draw an elevated Titanium Neon card (squircle in Modern; sharp 0px in Classic).
#[allow(clippy::too_many_arguments)]
fn draw_surface_card(
    surf: &mut ShmSurface,
    rect: Rect,
    bg: Rgb,
    border: Rgb,
    border_w: i32,
    pal: Palette,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) {
    if rect.y + rect.h < clip_top || rect.y > clip_bot {
        return;
    }
    let r = pal.radius(pal.tok.r_card, rect.w, rect.h, scale);
    let bw = border_w.max(1);
    fill_box(surf, rect.x, rect.y, rect.w, rect.h, r, bg);
    stroke_box(surf, rect.x, rect.y, rect.w, rect.h, r, bw, border);
}

/// NFUA 5.0 3px accent left-stripe section header (`personalize.rs` benchmark).
#[allow(clippy::too_many_arguments)]
fn draw_section_header(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    w: i32,
    title: &str,
    sub: &str,
    scale: f32,
    pal: Palette,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let bar_w = px(3.5, scale).max(2);
    let bar_gap = px(9.0, scale);
    let (asc, _, lh) = text.line_metrics(14.0, scale, FontRole::UiBold);
    if y + lh >= clip_top && y <= clip_bot {
        let bar_h = (lh - px(3.0, scale)).max(px(12.0, scale));
        let bar_y = y + (lh - bar_h) / 2;
        let bar_r = pal.radius(bar_w, bar_w, bar_h, scale);
        fill_box(surf, x, bar_y, bar_w, bar_h, bar_r, pal.accent);
        let tx = x + bar_w + bar_gap;
        let shown = text.elide_right(title, (w - bar_w - bar_gap).max(20), 14.0, scale, FontRole::UiBold);
        let bw = surf.width();
        let bh = surf.height();
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            tx,
            y + asc,
            x + w,
            &shown,
            14.0,
            scale,
            FontRole::UiBold,
            pal.cp_text,
        );
    }
    let mut h_used = lh;
    if !sub.is_empty() {
        let sub_y = y + lh + px(3.0, scale);
        let (_, sub_h) = draw_wrapped(
            surf,
            text,
            x + bar_w + bar_gap,
            sub_y,
            (w - bar_w - bar_gap).max(40),
            sub,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
            false,
            clip_top,
            clip_bot,
        );
        h_used += px(3.0, scale) + sub_h;
    }
    h_used
}

/// Crisp capsule badge pill (`0px` in Classic, rounded pill in Modern).
#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
    pal: Palette,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pt = 10.0;
    let tw = text.measure_width(label, pt, scale, FontRole::UiBold);
    let (asc, desc, _) = text.line_metrics(pt, scale, FontRole::UiBold);
    let pad_x = px(8.0, scale);
    let h = px(20.0, scale);
    let w = tw + pad_x * 2;
    if y + h >= clip_top && y <= clip_bot {
        let rx = pal.pill_radius(w, h, scale);
        let t1 = scale.round().max(1.0) as i32;
        fill_box(surf, x, y, w, h, rx, bg);
        if border != bg {
            stroke_box(surf, x, y, w, h, rx, t1, border);
        }
        let bw = surf.width();
        let bh = surf.height();
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            x + pad_x,
            y + (h + asc - desc) / 2,
            x + w - pad_x + 2,
            label,
            pt,
            scale,
            FontRole::UiBold,
            fg,
        );
    }
    w
}

/// NFUA 5.0 Toggle Switch (`0px` sharp in Classic, capsule rounded in Modern).
#[allow(clippy::too_many_arguments)]
fn draw_toggle_switch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    scale: f32,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pal: Palette,
) -> (i32, i32) {
    let tw = px(40.0, scale);
    let th = px(22.0, scale);
    let t1 = scale.round().max(1.0) as i32;
    let rad = pal.pill_radius(tw, th, scale);
    let bg = if !enabled {
        pal.radio_disabled_bg
    } else if checked {
        if hovered {
            mix_rgb(pal.accent, (255, 255, 255), 0.14)
        } else {
            pal.accent
        }
    } else if hovered {
        pal.card_hover
    } else {
        pal.field_bg
    };
    let bdr = if !enabled {
        pal.field_border
    } else if checked {
        bg
    } else if hovered {
        pal.border_strong
    } else {
        pal.field_border
    };
    fill_box(surf, x, y, tw, th, rad, bg);
    if !checked || !enabled {
        stroke_box(surf, x, y, tw, th, rad, t1, bdr);
    }

    let pad = px(3.0, scale);
    let ksz = (th - pad * 2).max(px(12.0, scale));
    let kx = if checked { x + tw - pad - ksz } else { x + pad };
    let ky = y + (th - ksz) / 2;
    let knob_col = if !enabled {
        pal.cp_text_disabled
    } else if checked {
        pal.accent_ink
    } else {
        pal.cp_text
    };
    let k_rad = pal.pill_radius(ksz, ksz, scale);
    fill_box(surf, kx, ky, ksz, ksz, k_rad, knob_col);
    (tw, th)
}

fn render_app(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icon_loader: &mut IconLoader,
    scale: f32,
) {
    st.hits.clear();
    st.menubar_rects.clear();
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let bar_h = px(36.0, scale);
    let menu_h = px(24.0, scale);

    // Measure Hero Navigation Header height cleanly (wraps tabs onto row 2 if window is narrow)
    let hero_pad_x = px(20.0, scale);
    let hero_avail_w = (w - hero_pad_x * 2).max(200);
    let nav_items: [(Page, Cow<'static, str>); 4] = [
        (Page::Plans, tr_power("Plans")),
        (Page::Edit, tr_power("Display & Sleep")),
        (Page::Buttons, tr_power("Buttons & Lid")),
        (Page::Advanced, tr_power("Advanced")),
    ];
    let tab_pad = px(3.0, scale);
    let tab_gap = px(3.0, scale);
    let tab_pill_h = px(28.0, scale);
    let tray_h = tab_pill_h + tab_pad * 2;
    let mut tab_widths = [0i32; 4];
    let mut tray_w = tab_pad * 2 + tab_gap * (nav_items.len() as i32 - 1);
    for (idx, (_, lbl)) in nav_items.iter().enumerate() {
        let tw = text.measure_width(lbl, 11.5, scale, FontRole::UiBold);
        let pw = tw + px(22.0, scale);
        tab_widths[idx] = pw;
        tray_w += pw;
    }
    let logo_sz = px(20.0, scale);
    let title_lbl = tr_power("Power Options");
    let title_tw = text.measure_width(&title_lbl, 15.0, scale, FontRole::UiBold);
    let inline_tabs = logo_sz + px(10.0, scale) + title_tw + px(24.0, scale) + tray_w <= hero_avail_w;
    let hero_h = if inline_tabs {
        px(48.0, scale)
    } else {
        px(84.0, scale)
    };
    let body_top = bar_h + menu_h + hero_h;
    st.viewport_h = (h - body_top).max(1);

    // Clear full background
    surf.clear(pal.cp_bg);

    // ---- Scrollable Body (drawn first so overflow stays cleanly clipped below pinned top bars)
    render_page(
        st,
        surf,
        text,
        scale,
        0,
        body_top,
        w,
        h,
    );

    // ---- Pinned Hero Header with NFUA 3x3 90-deg Emblem + Segmented Page Tabs
    let hero_y = bar_h + menu_h;
    render_hero_header(
        st,
        surf,
        text,
        scale,
        w,
        hero_y,
        hero_h,
        t1,
        inline_tabs,
        &nav_items,
        &tab_widths,
        tray_w,
        tray_h,
        tab_pill_h,
        tab_pad,
        tab_gap,
    );

    // ---- Top toolbar (`cpbar`: 36px logical)
    surf.fill_rect(0, 0, w, bar_h, pal.cp_bar);
    render_toolbar(st, surf, text, icon_loader, scale, w, bar_h, t1);

    // ---- Menubar (24px logical)
    surf.fill_rect(0, bar_h, w, menu_h, pal.cp_side);
    surf.fill_rect(0, bar_h + menu_h - t1, w, t1, pal.cp_menu_line);
    render_menubar(st, surf, text, scale, bar_h, menu_h);
}

#[allow(clippy::too_many_arguments)]
fn render_hero_header(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    w: i32,
    hero_y: i32,
    hero_h: i32,
    t1: i32,
    inline_tabs: bool,
    nav_items: &[(Page, Cow<'static, str>); 4],
    tab_widths: &[i32; 4],
    tray_w: i32,
    tray_h: i32,
    tab_pill_h: i32,
    tab_pad: i32,
    tab_gap: i32,
) {
    let pal = st.pal;
    surf.fill_rect(0, hero_y, w, hero_h, pal.cp_side);
    surf.fill_rect(0, hero_y + hero_h - t1, w, t1, pal.cp_side_line);

    let pad_x = px(20.0, scale);
    let logo_sz = px(20.0, scale);
    let row_top = if inline_tabs {
        hero_y
    } else {
        hero_y + px(8.0, scale)
    };
    let row_h = if inline_tabs {
        hero_h
    } else {
        px(32.0, scale)
    };
    let logo_y = row_top + (row_h - logo_sz) / 2;
    surf.draw_nfua_logo_3x3(pad_x, logo_y, logo_sz);

    let tx = pad_x + logo_sz + px(10.0, scale);
    let (asc, desc, _) = text.line_metrics(15.0, scale, FontRole::UiBold);
    let title_y = row_top + (row_h + asc - desc) / 2;
    let title_lbl = tr_power("Power Options");
    let title_w = text.measure_width(&title_lbl, 15.0, scale, FontRole::UiBold);
    let bw = surf.width();
    let bh = surf.height();
    text.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        tx,
        title_y,
        tx + title_w + px(4.0, scale),
        &title_lbl,
        15.0,
        scale,
        FontRole::UiBold,
        pal.cp_text,
    );

    // Compact Form Factor / Power Source pill right next to the app title if room allows
    let ff_lbl = tr_power(match (st.form_factor, st.upower.effective_on_battery()) {
        (FormFactor::Desktop, _) => "Desktop \u{00b7} AC",
        (FormFactor::Laptop, false) => "Laptop \u{00b7} Plugged In",
        (FormFactor::Laptop, true) => "Laptop \u{00b7} On Battery",
    });
    let ff_w = text.measure_width(&ff_lbl, 10.0, scale, FontRole::UiBold) + px(16.0, scale);
    let badge_x = tx + title_w + px(12.0, scale);
    let tray_x = if inline_tabs {
        (w - pad_x - tray_w).max(badge_x + px(8.0, scale))
    } else {
        pad_x
    };
    if !inline_tabs || badge_x + ff_w + px(8.0, scale) <= tray_x {
        draw_badge_pill(
            surf,
            text,
            badge_x,
            row_top + (row_h - px(20.0, scale)) / 2,
            &ff_lbl,
            pal.accent_soft,
            mix_rgb(pal.border_strong, pal.accent, 0.35),
            pal.cp_text,
            pal,
            scale,
            hero_y,
            hero_y + hero_h,
        );
    }

    let tray_y = if inline_tabs {
        hero_y + (hero_h - tray_h) / 2
    } else {
        hero_y + px(44.0, scale)
    };
    let tray_r = Rect {
        x: tray_x,
        y: tray_y,
        w: tray_w.min(w - pad_x * 2),
        h: tray_h,
    };
    let tray_rad = pal.radius(10, tray_r.w, tray_r.h, scale);
    fill_box(surf, tray_r.x, tray_r.y, tray_r.w, tray_r.h, tray_rad, pal.cp_bg);
    stroke_box(surf, tray_r.x, tray_r.y, tray_r.w, tray_r.h, tray_rad, t1, pal.cp_rule);

    let (t_asc, t_desc, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
    let mut cx = tray_r.x + tab_pad;
    let py = tray_r.y + tab_pad;
    for (idx, (pg, lbl)) in nav_items.iter().enumerate() {
        let pw = tab_widths[idx];
        let pr = Rect {
            x: cx,
            y: py,
            w: pw,
            h: tab_pill_h,
        };
        let active = st.page == *pg;
        let hovered = !active && st.hover.as_ref() == Some(&HitId::NavTab(*pg));
        let prad = pal.radius(7, pr.w, pr.h, scale);
        if active {
            fill_box(surf, pr.x, pr.y, pr.w, pr.h, prad, pal.accent);
        } else if hovered {
            fill_box(surf, pr.x, pr.y, pr.w, pr.h, prad, pal.card_hover);
        }
        let fg = if active {
            pal.accent_ink
        } else if hovered {
            pal.cp_text
        } else {
            pal.cp_dim
        };
        let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let ltw = text.measure_width(lbl, 11.5, scale, role);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            pr.x + (pr.w - ltw) / 2,
            pr.y + (pr.h + t_asc - t_desc) / 2,
            pr.x + pr.w,
            lbl,
            11.5,
            scale,
            role,
            fg,
        );
        st.hits.push(HitZone {
            rect: pr,
            id: HitId::NavTab(*pg),
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        cx += pw + tab_gap;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_toolbar(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icon_loader: &mut IconLoader,
    scale: f32,
    w: i32,
    bar_h: i32,
    t1: i32,
) {
    let pal = st.pal;
    let mut x = px(8.0, scale);
    let btn_y = (bar_h - px(26.0, scale)) / 2;
    let btn_h = px(26.0, scale);

    let nav_btns: &[(HitId, GlyphKind, f32, i32, bool)] = &[
        (HitId::Back, GlyphKind::Back, 13.0, px(26.0, scale), st.pos > 0),
        (
            HitId::Forward,
            GlyphKind::Forward,
            13.0,
            px(26.0, scale),
            st.pos + 1 < st.history.len(),
        ),
        (HitId::Recent, GlyphKind::ChevronDown, 8.0, px(16.0, scale), true),
        (HitId::Up, GlyphKind::Up, 13.0, px(26.0, scale), true),
    ];

    for (id, kind, gsize, bw, enabled) in nav_btns {
        let r = Rect {
            x,
            y: btn_y,
            w: *bw,
            h: btn_h,
        };
        if *enabled && st.hover.as_ref() == Some(id) {
            let r_nav = pal.radius(6, r.w, r.h, scale);
            fill_box(surf, r.x, r.y, r.w, r.h, r_nav, pal.cp_menu_hover);
        }
        let col = if *enabled {
            pal.cp_glyph
        } else {
            pal.cp_glyph_off
        };
        icons::draw_glyph(
            surf,
            *kind,
            r.x as f32 + r.w as f32 * 0.5,
            r.y as f32 + r.h as f32 * 0.5,
            gsize * scale,
            col,
        );
        st.hits.push(HitZone {
            rect: r,
            id: id.clone(),
            cursor: if *enabled {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            },
            enabled: *enabled,
        });
        x += *bw;
    }

    x += px(6.0, scale);
    let placeholder = tr_power("Search Control Panel");
    let search_w = px(236.0, scale)
        .max(text.measure_width(&placeholder, 12.0, scale, FontRole::UiRegular) + px(38.0, scale));
    let right_pad = px(10.0, scale);
    let reload_w = px(26.0, scale);
    let gap_search = px(8.0, scale);
    let field_h = px(24.0, scale);
    let field_y = (bar_h - field_h) / 2;

    let search_x = (w - right_pad - search_w).max(x + px(120.0, scale));
    let reload_x = search_x - gap_search - reload_w;
    let addr_w = (reload_x - x).max(px(80.0, scale));

    // Address bar frame
    let addr_r = Rect {
        x,
        y: field_y,
        w: addr_w,
        h: field_h,
    };
    let addr_rad = pal.radius(pal.tok.r_input, addr_r.w, addr_r.h, scale);
    fill_box(surf, addr_r.x, addr_r.y, addr_r.w, addr_r.h, addr_rad, pal.field_bg);
    stroke_box(surf, addr_r.x, addr_r.y, addr_r.w, addr_r.h, addr_rad, t1, pal.cp_field_border);

    // Control Panel PNG icon inside address bar
    let mut cx = addr_r.x + px(4.0, scale);
    let ic_sz = px(16.0, scale).max(16) as u32;
    if let Some(ic) = icons::load_control_icon(icon_loader, ic_sz) {
        let iy = addr_r.y + (addr_r.h - ic.h as i32) / 2;
        surf.blit_icon(cx, iy, &ic);
    }
    cx += px(20.0, scale);

    // Breadcrumbs
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let text_base = addr_r.y + (addr_r.h + asc - desc) / 2;
    let crumbs: Vec<String> = st
        .crumb_targets
        .iter()
        .map(|(t, _)| tr_power(t).into_owned())
        .collect();
    for (idx, label) in crumbs.iter().enumerate() {
        let chev_w = px(18.0, scale);
        if cx + chev_w >= addr_r.x + addr_r.w - px(4.0, scale) {
            break;
        }
        icons::draw_glyph(
            surf,
            GlyphKind::ChevronRight,
            cx as f32 + chev_w as f32 * 0.5,
            addr_r.y as f32 + addr_r.h as f32 * 0.5,
            8.0 * scale,
            pal.cp_dim,
        );
        cx += chev_w;
        let pad_c = px(4.0, scale);
        let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
        let cw = (tw + pad_c * 2).min((addr_r.x + addr_r.w - px(4.0, scale) - cx).max(0));
        if cw <= 0 {
            break;
        }
        let cr = Rect {
            x: cx,
            y: addr_r.y + t1,
            w: cw,
            h: addr_r.h - t1 * 2,
        };
        let cid = HitId::Crumb(idx);
        if st.hover.as_ref() == Some(&cid) {
            let c_rad = pal.radius(4, cr.w, cr.h, scale);
            fill_box(surf, cr.x, cr.y, cr.w, cr.h, c_rad, pal.cp_menu_hover);
        }
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            cr.x + pad_c,
            text_base,
            cr.x + cr.w,
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_bar_text,
        );
        st.hits.push(HitZone {
            rect: cr,
            id: cid,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        cx += cw;
    }

    // Refresh button
    let rel_r = Rect {
        x: reload_x,
        y: field_y,
        w: reload_w,
        h: field_h,
    };
    if st.hover.as_ref() == Some(&HitId::Refresh) {
        let rel_rad = pal.radius(6, rel_r.w, rel_r.h, scale);
        fill_box(surf, rel_r.x, rel_r.y, rel_r.w, rel_r.h, rel_rad, pal.cp_menu_hover);
    }
    icons::draw_glyph(
        surf,
        GlyphKind::Refresh,
        rel_r.x as f32 + rel_r.w as f32 * 0.5,
        rel_r.y as f32 + rel_r.h as f32 * 0.5,
        11.0 * scale,
        pal.cp_glyph,
    );
    st.hits.push(HitZone {
        rect: rel_r,
        id: HitId::Refresh,
        cursor: CursorKind::Pointer,
        enabled: true,
    });

    // Search Control Panel box
    let sr = Rect {
        x: search_x,
        y: field_y,
        w: search_w,
        h: field_h,
    };
    let srad = pal.radius(pal.tok.r_input, sr.w, sr.h, scale);
    fill_box(surf, sr.x, sr.y, sr.w, sr.h, srad, pal.field_bg);
    let sborder = if st.search_focused {
        pal.accent
    } else if st.hover.as_ref() == Some(&HitId::Search) {
        pal.cp_field_hover
    } else {
        pal.cp_field_border
    };
    stroke_box(surf, sr.x, sr.y, sr.w, sr.h, srad, t1, sborder);
    let shown = if st.search_text.is_empty() {
        placeholder.as_ref()
    } else {
        st.search_text.as_str()
    };
    let scol = if st.search_text.is_empty() {
        pal.cp_dim
    } else {
        pal.cp_bar_text
    };
    let stx = sr.x + px(8.0, scale);
    let stw = text.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        stx,
        text_base,
        sr.x + sr.w - px(26.0, scale),
        shown,
        12.0,
        scale,
        FontRole::UiRegular,
        scol,
    );
    if st.search_focused {
        let caret_x = if st.search_text.is_empty() {
            stx
        } else {
            (stx + stw + t1).min(sr.x + sr.w - px(26.0, scale))
        };
        surf.fill_rect(
            caret_x,
            sr.y + px(4.0, scale),
            t1,
            sr.h - px(8.0, scale),
            pal.cp_bar_text,
        );
    }
    icons::draw_glyph(
        surf,
        GlyphKind::Search,
        (sr.x + sr.w - px(12.0, scale)) as f32,
        sr.y as f32 + sr.h as f32 * 0.5,
        11.0 * scale,
        pal.cp_dim,
    );
    st.hits.push(HitZone {
        rect: sr,
        id: HitId::Search,
        cursor: CursorKind::Text,
        enabled: true,
    });
}

fn render_menubar(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    bar_h: i32,
    menu_h: i32,
) {
    let pal = st.pal;
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let base_y = bar_h + (menu_h + asc - desc) / 2;
    let pad_x = px(7.0, scale);
    let mut x = px(4.0, scale);

    for (idx, raw_title) in ["File", "Edit", "View", "Tools"].iter().enumerate() {
        let title = tr_power(raw_title);
        let tw = text.measure_width(&title, 12.0, scale, FontRole::UiRegular);
        let mr = Rect {
            x,
            y: bar_h,
            w: tw + pad_x * 2,
            h: menu_h - scale.round().max(1.0) as i32,
        };
        let mid = HitId::Menu(idx);
        if st.hover.as_ref() == Some(&mid) {
            let mrad = pal.radius(5, mr.w, mr.h, scale);
            fill_box(surf, mr.x, mr.y, mr.w, mr.h, mrad, pal.cp_menu_hover);
        }
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            mr.x + pad_x,
            base_y,
            mr.x + mr.w,
            &title,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_text,
        );
        st.menubar_rects.push(mr);
        st.hits.push(HitZone {
            rect: mr,
            id: mid,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        x += mr.w;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_combo(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    id: HitId,
    enabled: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let hovered = enabled && st.hover.as_ref() == Some(&id);
    if rect.y + rect.h >= clip_top && rect.y <= clip_bot {
        let rad = pal.radius(pal.tok.r_input, rect.w, rect.h, scale);
        let bg = if !enabled {
            pal.cp_side
        } else if hovered {
            pal.card_hover
        } else {
            pal.field_bg
        };
        let bdr = if !enabled {
            pal.cp_rule
        } else if hovered {
            pal.border_strong
        } else {
            pal.field_border
        };
        fill_box(surf, rect.x, rect.y, rect.w, rect.h, rad, bg);
        stroke_box(surf, rect.x, rect.y, rect.w, rect.h, rad, t1, bdr);
        let arrow_w = px(26.0, scale);
        let bw = surf.width();
        let bh = surf.height();
        let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let base_y = rect.y + (rect.h + asc - desc) / 2;
        let max_tw = (rect.w - px(12.0, scale) - arrow_w).max(20);
        let shown = text.elide_right(label, max_tw, 12.0, scale, FontRole::UiRegular);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            rect.x + px(10.0, scale),
            base_y,
            rect.x + rect.w - arrow_w,
            &shown,
            12.0,
            scale,
            FontRole::UiRegular,
            if enabled {
                pal.field_text
            } else {
                pal.cp_text_disabled
            },
        );
        icons::draw_glyph(
            surf,
            GlyphKind::ChevronDown,
            (rect.x + rect.w - arrow_w / 2) as f32,
            (rect.y + rect.h / 2) as f32,
            9.0 * scale,
            if enabled {
                pal.cp_dim
            } else {
                pal.cp_glyph_off
            },
        );
    }
    st.hits.push(HitZone {
        rect,
        id,
        cursor: if enabled {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: Rect,
    label: &str,
    id: HitId,
    default_btn: bool,
    enabled: bool,
    scale: f32,
    clip_top: i32,
    clip_bot: i32,
) {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let hovered = enabled && st.hover.as_ref() == Some(&id);
    if rect.y + rect.h >= clip_top && rect.y <= clip_bot {
        let rad = pal.radius(8, rect.w, rect.h, scale);
        let (bg, bdr, fg) = if !enabled {
            (pal.cp_side, pal.cp_rule, pal.btn_disabled_text)
        } else if default_btn {
            let f = if hovered {
                mix_rgb(pal.accent, (255, 255, 255), 0.14)
            } else {
                pal.accent
            };
            (f, f, pal.accent_ink)
        } else if hovered {
            (pal.btn_hover, pal.border_strong, pal.btn_text)
        } else {
            (pal.btn_bg, pal.btn_border, pal.btn_text)
        };
        fill_box(surf, rect.x, rect.y, rect.w, rect.h, rad, bg);
        if !default_btn || !enabled {
            stroke_box(surf, rect.x, rect.y, rect.w, rect.h, rad, t1, bdr);
        }
        let role = if default_btn && enabled {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let bw = surf.width();
        let bh = surf.height();
        let tw = text.measure_width(label, 12.0, scale, role);
        let (asc, desc, _) = text.line_metrics(12.0, scale, role);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            rect.x + (rect.w - tw) / 2,
            rect.y + (rect.h + asc - desc) / 2,
            rect.x + rect.w,
            label,
            12.0,
            scale,
            role,
            fg,
        );
    }
    st.hits.push(HitZone {
        rect,
        id,
        cursor: if enabled {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        enabled,
    });
}

#[allow(clippy::too_many_arguments)]
fn render_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    page_x: i32,
    body_top: i32,
    page_w: i32,
    win_h: i32,
) {
    let sb_w = px(12.0, scale);
    let pad_x = px(20.0, scale);
    let pad_top = px(12.0, scale);
    let x = page_x + pad_x;
    let w = (page_w - pad_x * 2 - if st.content_h > st.viewport_h { sb_w + px(4.0, scale) } else { 0 }).max(200);
    let start_y = body_top + pad_top - st.scroll_y;

    let end_y = match st.page {
        Page::Plans => render_plans_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
        Page::Edit => render_edit_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
        Page::Buttons => render_buttons_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
        Page::Advanced => render_advanced_page(st, surf, text, scale, x, start_y, w, body_top, win_h),
    };

    st.content_h = (end_y - start_y) + pad_top * 2;
    let max_scroll = (st.content_h - st.viewport_h).max(0);
    if st.scroll_y > max_scroll {
        st.scroll_y = max_scroll;
    }
    let sx = page_x + page_w - sb_w;
    let min_hit_w = (14.0 * scale).round() as i32;
    st.body_sb = VScrollbar::compute(
        sx,
        body_top,
        sb_w,
        st.viewport_h,
        st.viewport_h,
        st.content_h,
        st.scroll_y,
        px(28.0, scale),
        min_hit_w,
    );
    if let Some(sb) = st.body_sb {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, st.pal.scroll_track);
        let m = px(2.0, scale).max(1);
        let tw = (sb.track_w - m * 2).max(3);
        let thumb_col = if st.sb_drag.is_some() {
            st.pal.scroll_handle_active
        } else if st.sb_hover {
            st.pal.scroll_handle_hover
        } else {
            st.pal.scroll_handle
        };
        let tr = st.pal.radius(999, tw, sb.thumb_h, scale);
        fill_box(surf, sb.track_x + m, sb.thumb_y, tw, sb.thumb_h, tr, thumb_col);
    }
}

fn plan_glyph(name: &str) -> GlyphKind {
    match name {
        "balanced" => GlyphKind::Gauge,
        "power-saver" => GlyphKind::Leaf,
        "performance" => GlyphKind::Bolt,
        "max-performance" => GlyphKind::Flame,
        _ => GlyphKind::PowerButton,
    }
}

fn plan_card_title(name: &str) -> &'static str {
    match name {
        "balanced" => "Balanced",
        "power-saver" => "Power Saver",
        "performance" => "High Performance",
        "max-performance" => "Maximum Performance",
        _ => plan_text(name),
    }
}

#[allow(clippy::too_many_arguments)]
fn measure_plan_card_h(
    text: &mut TextEngine,
    w: i32,
    description: &str,
    scale: f32,
) -> i32 {
    let pad_x = px(16.0, scale);
    let inner_w = (w - pad_x * 2).max(100);
    let desc_lines = wrap_lines(text, description, inner_w, 11.0, scale, FontRole::UiRegular).len() as i32;
    let (_, _, dlh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let dstep = dlh + px(2.0, scale);
    let top_h = px(56.0, scale);
    let bot_h = px(38.0, scale);
    (top_h + desc_lines * dstep + bot_h).max(px(136.0, scale))
}

#[allow(clippy::too_many_arguments)]
fn render_plan_card(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    rect: Rect,
    name: &str,
    description: &str,
    offered: bool,
    active: bool,
    clip_top: i32,
    clip_bot: i32,
) {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let t2 = px(2.0, scale).max(2);
    let radio_id = HitId::PlanRadio(name.to_string());
    let edit_id = HitId::PlanEdit(name.to_string());
    let hovered_card = offered
        && matches!(
            &st.hover,
            Some(HitId::PlanRadio(n) | HitId::PlanEdit(n)) if n == name
        );

    let bg = if active {
        pal.card_active
    } else if hovered_card {
        pal.card_hover
    } else {
        pal.card
    };
    let (card_bdr, bdr_w) = if active {
        (pal.accent, t2)
    } else if hovered_card {
        (pal.border_strong, t1)
    } else {
        (pal.cp_rule, t1)
    };

    if rect.y + rect.h >= clip_top && rect.y <= clip_bot {
        draw_surface_card(surf, rect, bg, card_bdr, bdr_w, pal, scale, clip_top, clip_bot);

        // Active accent left-indicator bar
        if active {
            let bar_w = px(4.0, scale).max(3);
            let bar_x = rect.x + px(7.0, scale);
            let bar_y = rect.y + px(14.0, scale);
            let bar_h = (rect.h - px(28.0, scale)).max(px(16.0, scale));
            let bar_r = pal.radius(bar_w, bar_w, bar_h, scale);
            fill_box(surf, bar_x, bar_y, bar_w, bar_h, bar_r, pal.accent);
        }

        let pad_x = px(16.0, scale);
        let pad_y = px(14.0, scale);
        let tile_sz = px(36.0, scale);
        let tile_x = rect.x + pad_x + if active { px(4.0, scale) } else { 0 };
        let tile_y = rect.y + pad_y;
        let tile_r = pal.radius(pal.tok.r_tile, tile_sz, tile_sz, scale);
        let tile_bg = if active { pal.accent_soft } else { pal.cp_side };
        let tile_bdr = if active {
            mix_rgb(pal.cp_rule, pal.accent, 0.55)
        } else {
            pal.cp_rule
        };
        fill_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, tile_bg);
        stroke_box(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, t1, tile_bdr);
        icons::draw_glyph(
            surf,
            plan_glyph(name),
            (tile_x + tile_sz / 2) as f32,
            (tile_y + tile_sz / 2) as f32,
            19.0 * scale,
            if active { pal.accent } else { pal.cp_text },
        );

        // Top-right ACTIVE / Recommended badge pills
        let mut badge_right = rect.x + rect.w - pad_x;
        if active {
            let act_lbl = tr_power("ACTIVE");
            let bw_p = text.measure_width(&act_lbl, 10.0, scale, FontRole::UiBold) + px(16.0, scale);
            badge_right -= bw_p;
            draw_badge_pill(
                surf,
                text,
                badge_right,
                tile_y + px(2.0, scale),
                &act_lbl,
                pal.accent,
                pal.accent,
                pal.accent_ink,
                pal,
                scale,
                clip_top,
                clip_bot,
            );
            badge_right -= px(6.0, scale);
        }
        if name == "balanced" {
            let rec_lbl = tr_power("Recommended");
            let rbw = text.measure_width(&rec_lbl, 10.0, scale, FontRole::UiBold) + px(16.0, scale);
            if badge_right - rbw > tile_x + tile_sz + px(80.0, scale) {
                badge_right -= rbw;
                draw_badge_pill(
                    surf,
                    text,
                    badge_right,
                    tile_y + px(2.0, scale),
                    &rec_lbl,
                    pal.accent_soft,
                    mix_rgb(pal.cp_rule, pal.accent, 0.45),
                    pal.cp_link,
                    pal,
                    scale,
                    clip_top,
                    clip_bot,
                );
            }
        }

        // Plan title + short subtitle beside icon tile
        let title_x = tile_x + tile_sz + px(12.0, scale);
        let title_max_x = (badge_right - px(6.0, scale)).max(title_x + px(60.0, scale));
        let (asc_t, _, lh_t) = text.line_metrics(13.0, scale, FontRole::UiBold);
        let ctitle = tr_power(plan_card_title(name));
        let bw = surf.width();
        let bh = surf.height();
        let shown_t = text.elide_right(&ctitle, title_max_x - title_x, 13.0, scale, FontRole::UiBold);
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            title_x,
            tile_y + asc_t,
            title_max_x,
            &shown_t,
            13.0,
            scale,
            FontRole::UiBold,
            if offered { pal.cp_text } else { pal.cp_text_disabled },
        );
        let sub_tag = tr_power(match name {
            "balanced" => "NFUA Snappy P3 \u{00b7} Zero drag lag",
            "power-saver" => "Eco CPU & 405 MHz VRAM idle",
            "performance" => "Fast gaming & heavy workloads",
            "max-performance" => "Turbo locked \u{00b7} Never dims/sleeps",
            _ => "",
        });
        if !sub_tag.is_empty() {
            let (asc_s, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
            let shown_s = text.elide_right(&sub_tag, title_max_x - title_x, 10.5, scale, FontRole::UiRegular);
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                title_x,
                tile_y + lh_t + px(2.0, scale) + asc_s,
                title_max_x,
                &shown_s,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        }

        // Description body
        let desc_y = tile_y + tile_sz + px(10.0, scale);
        let desc_w = (rect.w - pad_x * 2).max(80);
        let full_desc = if offered {
            description.to_string()
        } else {
            format!("{description} {}", tr_power("Not offered on this PC."))
        };
        draw_wrapped(
            surf,
            text,
            rect.x + pad_x,
            desc_y,
            desc_w,
            &full_desc,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
            false,
            clip_top,
            clip_bot,
        );
    }

    // Whole card clickable to switch plan (`PlanRadio`), then `"Plan settings →"` pill on bottom-right (`PlanEdit`).
    st.hits.push(HitZone {
        rect,
        id: radio_id,
        cursor: if offered { CursorKind::Pointer } else { CursorKind::Arrow },
        enabled: offered,
    });

    let edit_lbl = tr_power("Plan settings \u{2192}");
    let ew = text.measure_width(&edit_lbl, 11.0, scale, FontRole::UiBold) + px(20.0, scale);
    let eh = px(26.0, scale);
    let ex = rect.x + rect.w - px(14.0, scale) - ew;
    let ey = rect.y + rect.h - px(10.0, scale) - eh;
    let edit_rect = Rect { x: ex, y: ey, w: ew, h: eh };
    if edit_rect.y + edit_rect.h >= clip_top && edit_rect.y <= clip_bot {
        let edit_hov = offered && st.hover.as_ref() == Some(&edit_id);
        let erad = pal.pill_radius(ew, eh, scale);
        let ebg = if edit_hov { pal.btn_hover } else { pal.cp_side };
        let ebdr = if edit_hov { pal.border_strong } else { pal.cp_rule };
        fill_box(surf, edit_rect.x, edit_rect.y, edit_rect.w, edit_rect.h, erad, ebg);
        stroke_box(surf, edit_rect.x, edit_rect.y, edit_rect.w, edit_rect.h, erad, t1, ebdr);
        let (asc_e, desc_e, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
        let tw_e = text.measure_width(&edit_lbl, 11.0, scale, FontRole::UiBold);
        let bw = surf.width();
        let bh = surf.height();
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            edit_rect.x + (edit_rect.w - tw_e) / 2,
            edit_rect.y + (edit_rect.h + asc_e - desc_e) / 2,
            edit_rect.x + edit_rect.w,
            &edit_lbl,
            11.0,
            scale,
            FontRole::UiBold,
            if offered { pal.cp_link } else { pal.cp_text_disabled },
        );
    }
    st.hits.push(HitZone {
        rect: edit_rect,
        id: edit_id,
        cursor: if offered { CursorKind::Pointer } else { CursorKind::Arrow },
        enabled: offered,
    });
}

#[allow(clippy::too_many_arguments)]
fn render_plans_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let mut y = start_y;
    let on_battery = st.upower.effective_on_battery();

    // Header row: 3px accent stripe title + right-aligned (or wrapped if narrow) profile badge
    let raw_prof_lbl = profile_badge_text(st.form_factor, on_battery);
    let prof_lbl = tr_power(&raw_prof_lbl);
    let prof_est_w = text.measure_width(&prof_lbl, 11.0, scale, FontRole::UiBold) + px(24.0, scale);
    let inline_badge = w - prof_est_w - px(16.0, scale) >= px(250.0, scale);
    let hdr_w = if inline_badge {
        w - prof_est_w - px(16.0, scale)
    } else {
        w
    };
    let hdr_title = tr_power("Choose a power plan");
    let hdr_sub = tr_power(
        "Manage CPU, GPU VRAM clocks, sleep timeouts, and acoustic cooling for your PC.",
    );
    let hdr_h = draw_section_header(
        surf,
        text,
        x,
        y,
        hdr_w,
        &hdr_title,
        &hdr_sub,
        scale,
        pal,
        clip_top,
        clip_bot,
    );
    if inline_badge {
        draw_profile_badge(
            surf,
            text,
            x + w,
            y,
            prof_est_w.min(w),
            &prof_lbl,
            scale,
            pal,
            clip_top,
            clip_bot,
        );
        y += hdr_h + px(12.0, scale);
    } else {
        y += hdr_h + px(6.0, scale);
        let bh = draw_profile_badge(
            surf,
            text,
            x + w,
            y,
            w,
            &prof_lbl,
            scale,
            pal,
            clip_top,
            clip_bot,
        );
        y += bh + px(10.0, scale);
    }

    // 2x2 Hero Power Plan Cards (1 column on narrow screens)
    let active = st.plans.active.clone().unwrap_or_else(|| "balanced".into());
    let raw_descs = plan_descriptions(st.form_factor, on_battery);
    let descs: Vec<(&'static str, String)> = raw_descs
        .into_iter()
        .map(|(name, desc)| (name, tr_power(desc).into_owned()))
        .collect();
    let two_col = w >= px(620.0, scale);
    let card_gap = px(12.0, scale);
    if two_col {
        let cw = (w - card_gap) / 2;
        for pair in descs.chunks(2) {
            let h0 = measure_plan_card_h(text, cw, &pair[0].1, scale);
            let h1 = if pair.len() > 1 {
                measure_plan_card_h(text, cw, &pair[1].1, scale)
            } else {
                0
            };
            let row_h = h0.max(h1);
            for (ci, (name, desc)) in pair.iter().enumerate() {
                let cx = x + (ci as i32) * (cw + card_gap);
                let is_act = active == *name;
                render_plan_card(
                    st,
                    surf,
                    text,
                    scale,
                    Rect { x: cx, y, w: cw, h: row_h },
                    name,
                    desc,
                    true,
                    is_act,
                    clip_top,
                    clip_bot,
                );
            }
            y += row_h + card_gap;
        }
    } else {
        for (name, desc) in &descs {
            let ch = measure_plan_card_h(text, w, desc, scale);
            let is_act = active == *name;
            render_plan_card(
                st,
                surf,
                text,
                scale,
                Rect { x, y, w, h: ch },
                name,
                desc,
                true,
                is_act,
                clip_top,
                clip_bot,
            );
            y += ch + card_gap;
        }
    }

    y += px(4.0, scale);

    // ---- Quick Settings Card: Display / Sleep / Buttons / Lid / Cooling (Fitts's Law aligned!)
    y += render_quick_settings_card(st, surf, text, scale, x, y, w, &active, clip_top, clip_bot);
    y += px(12.0, scale);

    if let Some(ref err) = st.result_error {
        let err_tr = tr_error_text(err);
        let lines = wrap_lines(text, &err_tr, w - px(28.0, scale), 12.0, scale, FontRole::UiRegular);
        let (_, _, elh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let eh = (lines.len() as i32 * (elh + px(2.0, scale))).max(px(22.0, scale));
        let err_card_h = (eh + px(20.0, scale)).max(px(42.0, scale));
        let err_r = Rect { x, y, w, h: err_card_h };
        draw_surface_card(surf, err_r, pal.card, pal.cp_warn, px(1.5, scale).max(1), pal, scale, clip_top, clip_bot);
        let _ = draw_wrapped(
            surf,
            text,
            x + px(14.0, scale),
            y + px(10.0, scale),
            w - px(28.0, scale),
            &err_tr,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_warn,
            false,
            clip_top,
            clip_bot,
        );
        y += err_card_h + px(12.0, scale);
    }

    // ---- Honest Hardware Status & Quick Navigation Card
    y += render_status_and_links_card(st, surf, text, scale, x, y, w, clip_top, clip_bot);
    y
}

#[allow(clippy::too_many_arguments)]
fn render_quick_settings_card(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    active_plan: &str,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let pad_x = px(16.0, scale);
    let pad_y = px(14.0, scale);
    let inner_w = (w - pad_x * 2).max(120);
    let row_h = px(32.0, scale);
    let row_gap = px(10.0, scale);
    let laptop = st.laptop;
    let has_fan_boost = st.cooling.fan_boost_available;
    let has_vendor_fan = st.cooling.vendor_fan.available;

    let pt = power::timeouts_for_plan(Some(active_plan), None);
    let pdef = power::plan_defaults(active_plan);
    let disp_ac = pt.get("display_off").and_then(Value::as_i64).unwrap_or(pdef.display_off);
    let sleep_ac = pt.get("sleep_after").and_then(Value::as_i64).unwrap_or(pdef.sleep_after);
    let disp_bat = pt
        .get("display_off_battery")
        .and_then(Value::as_i64)
        .unwrap_or(pdef.display_off_battery);
    let sleep_bat = pt
        .get("sleep_after_battery")
        .and_then(Value::as_i64)
        .unwrap_or(pdef.sleep_after_battery);

    let btn_ac = st.settings.get("button").and_then(Value::as_str).unwrap_or("ask").to_string();
    let btn_bat = st.settings.get("button_battery").and_then(Value::as_str).unwrap_or("ask").to_string();
    let lid_ac = st.settings.get("lid").and_then(Value::as_str).unwrap_or("sleep").to_string();
    let lid_bat = st.settings.get("lid_battery").and_then(Value::as_str).unwrap_or("sleep").to_string();

    let hdr_h = px(28.0, scale);
    let src_h = if laptop { px(26.0, scale) } else { 0 };
    let num_rows = 3 + if laptop { 1 } else { 0 } + if has_fan_boost { 1 } else { 0 } + if has_vendor_fan { 1 } else { 0 };
    let card_h = pad_y * 2 + hdr_h + src_h + num_rows * row_h + (num_rows - 1).max(0) * row_gap;

    let cr = Rect { x, y, w, h: card_h };
    draw_surface_card(surf, cr, pal.card, pal.cp_rule, px(1.0, scale).max(1), pal, scale, clip_top, clip_bot);

    let gx = x + pad_x;
    let mut cy = y + pad_y;
    let pill_lbl = tr_power("All timings \u{2192}");
    let ep_w = text.measure_width(&pill_lbl, 10.0, scale, FontRole::UiBold) + px(16.0, scale);
    let plan_tr = tr_plan_text(active_plan);
    let header_title = crate::tr_tpl(
        "Display, Sleep & Button Timings ({0})",
        "Таймінги дисплея, сну й кнопок ({0})",
    )
    .replace("{0}", &plan_tr);
    draw_section_header(
        surf,
        text,
        gx,
        cy,
        (inner_w - ep_w - px(12.0, scale)).max(px(120.0, scale)),
        &header_title,
        "",
        scale,
        pal,
        clip_top,
        clip_bot,
    );

    draw_badge_pill(
        surf,
        text,
        gx + inner_w - ep_w,
        cy,
        &pill_lbl,
        pal.accent_soft,
        mix_rgb(pal.cp_rule, pal.accent, 0.35),
        pal.cp_link,
        pal,
        scale,
        clip_top,
        clip_bot,
    );
    st.hits.push(HitZone {
        rect: Rect { x: gx + inner_w - ep_w, y: cy, w: ep_w, h: px(20.0, scale) },
        id: HitId::PlanEdit(active_plan.to_string()),
        cursor: CursorKind::Pointer,
        enabled: true,
    });
    cy += hdr_h;

    let icon_col = px(28.0, scale);
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    if laptop {
        let cw = ((inner_w - px(250.0, scale) - px(12.0, scale)) / 2).clamp(px(130.0, scale), px(250.0, scale));
        let col_bat_x = gx + inner_w - cw * 2 - px(12.0, scale);
        let col_ac_x = gx + inner_w - cw;
        cy += render_source_headers(surf, text, col_bat_x, col_ac_x, cy, scale, pal, clip_top, clip_bot) - px(4.0, scale);

        let draw_two_combo_row = |st: &mut AppState,
                                  surf: &mut ShmSurface,
                                  text: &mut TextEngine,
                                  ry: i32,
                                  kind: GlyphKind,
                                  label: &str,
                                  bat_txt: &str,
                                  ac_txt: &str,
                                  bat_id: HitId,
                                  ac_id: HitId,
                                  enabled: bool| {
            if ry + row_h >= clip_top && ry <= clip_bot {
                icons::draw_glyph(surf, kind, (gx + px(10.0, scale)) as f32, (ry + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    gx + icon_col,
                    ry + (row_h + asc - desc) / 2,
                    col_bat_x - px(8.0, scale),
                    label,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.cp_text } else { pal.cp_text_disabled },
                );
            }
            draw_combo(st, surf, text, Rect { x: col_bat_x, y: ry, w: cw, h: row_h }, bat_txt, bat_id, enabled, scale, clip_top, clip_bot);
            draw_combo(st, surf, text, Rect { x: col_ac_x, y: ry, w: cw, h: row_h }, ac_txt, ac_id, enabled, scale, clip_top, clip_bot);
        };

        draw_two_combo_row(
            st, surf, text, cy,
            GlyphKind::Monitor,
            &tr_power("Turn off the display:"),
            &tr_time_text(disp_bat),
            &tr_time_text(disp_ac),
            HitId::QuickDisplayBatteryCombo,
            HitId::QuickDisplayCombo,
            true,
        );
        cy += row_h + row_gap;

        draw_two_combo_row(
            st, surf, text, cy,
            GlyphKind::Moon,
            &tr_power("Put computer to sleep:"),
            &tr_time_text(sleep_bat),
            &tr_time_text(sleep_ac),
            HitId::QuickSleepBatteryCombo,
            HitId::QuickSleepCombo,
            st.can_sleep,
        );
        cy += row_h + row_gap;

        draw_two_combo_row(
            st, surf, text, cy,
            GlyphKind::PowerButton,
            &tr_power("Power button action:"),
            &tr_power(action_text(&btn_bat)),
            &tr_power(action_text(&btn_ac)),
            HitId::QuickPowerBatteryCombo,
            HitId::QuickPowerCombo,
            true,
        );
        cy += row_h + row_gap;

        draw_two_combo_row(
            st, surf, text, cy,
            GlyphKind::Lid,
            &tr_power("When closing the lid:"),
            &tr_power(action_text(&lid_bat)),
            &tr_power(action_text(&lid_ac)),
            HitId::QuickLidBatteryCombo,
            HitId::QuickLidCombo,
            true,
        );
        cy += row_h + row_gap;
    } else {
        let cw = px(230.0, scale).min(inner_w / 2);
        let cx_combo = gx + inner_w - cw;

        let draw_one_combo_row = |st: &mut AppState,
                                  surf: &mut ShmSurface,
                                  text: &mut TextEngine,
                                  ry: i32,
                                  kind: GlyphKind,
                                  label: &str,
                                  val_txt: &str,
                                  id: HitId,
                                  enabled: bool| {
            if ry + row_h >= clip_top && ry <= clip_bot {
                icons::draw_glyph(surf, kind, (gx + px(10.0, scale)) as f32, (ry + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    gx + icon_col,
                    ry + (row_h + asc - desc) / 2,
                    cx_combo - px(10.0, scale),
                    label,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.cp_text } else { pal.cp_text_disabled },
                );
            }
            draw_combo(st, surf, text, Rect { x: cx_combo, y: ry, w: cw, h: row_h }, val_txt, id, enabled, scale, clip_top, clip_bot);
        };

        draw_one_combo_row(
            st, surf, text, cy,
            GlyphKind::Monitor,
            &tr_power("Turn off the display after:"),
            &tr_time_text(disp_ac),
            HitId::QuickDisplayCombo,
            true,
        );
        cy += row_h + row_gap;

        draw_one_combo_row(
            st, surf, text, cy,
            GlyphKind::Moon,
            &tr_power("Put the computer to sleep after:"),
            &tr_time_text(sleep_ac),
            HitId::QuickSleepCombo,
            st.can_sleep,
        );
        cy += row_h + row_gap;

        draw_one_combo_row(
            st, surf, text, cy,
            GlyphKind::PowerButton,
            &tr_power("When I press the power button:"),
            &tr_power(action_text(&btn_ac)),
            HitId::QuickPowerCombo,
            true,
        );
        cy += row_h + row_gap;
    }

    if has_fan_boost {
        let fb_mode = st.settings.get("fan_boost").and_then(Value::as_str).unwrap_or("auto");
        let checked = fb_mode == "on" || (fb_mode != "off" && st.cooling.fan_boost_active);
        let hov = st.hover.as_ref() == Some(&HitId::FanBoostCheck);
        if cy + row_h >= clip_top && cy <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Flame, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            let fb_lbl = tr_power("Fan boost (maximum cooling speed on verified hwmon control)");
            let fb_shown = text.elide_right(&fb_lbl, (inner_w - icon_col - px(60.0, scale)).max(40), 12.0, scale, FontRole::UiRegular);
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx + icon_col,
                cy + (row_h + asc - desc) / 2,
                gx + inner_w - px(52.0, scale),
                &fb_shown,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
            let sw_y = cy + (row_h - px(22.0, scale)) / 2;
            let sw_x = gx + inner_w - px(40.0, scale);
            draw_toggle_switch(surf, sw_x, sw_y, scale, checked, true, hov, pal);
        }
        st.hits.push(HitZone {
            rect: Rect { x: gx, y: cy, w: inner_w, h: row_h },
            id: HitId::FanBoostCheck,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        cy += row_h + row_gap;
    }

    if has_vendor_fan {
        let cw = px(230.0, scale).min(inner_w / 2);
        let cx_combo = gx + inner_w - cw;
        let lbl = tr_power("Laptop fan mode (lg-laptop):");
        if cy + row_h >= clip_top && cy <= clip_bot {
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx + icon_col,
                cy + (row_h + asc - desc) / 2,
                cx_combo - px(10.0, scale),
                &lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
        }
        if st.cooling.vendor_fan.writable {
            let vmode = st.settings.get("vendor_fan_mode").and_then(Value::as_str).unwrap_or("auto");
            let vlbl = tr_power(vendor_mode_label(vmode));
            draw_combo(
                st,
                surf,
                text,
                Rect { x: cx_combo, y: cy, w: cw, h: row_h },
                &vlbl,
                HitId::VendorFanCombo,
                true,
                scale,
                clip_top,
                clip_bot,
            );
        } else if cy + row_h >= clip_top && cy <= clip_bot {
            let mname = st
                .cooling
                .vendor_fan
                .mode_name
                .as_deref()
                .map(|m| tr_power(m))
                .unwrap_or_else(|| tr_power("unknown"));
            let ro = format!("{mname} ({})", tr_power("read-only"));
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                cx_combo,
                cy + (row_h + asc - desc) / 2,
                gx + inner_w,
                &ro,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        }
    }

    card_h
}

#[allow(clippy::too_many_arguments)]
fn render_status_and_links_card(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let pad_x = px(16.0, scale);
    let pad_y = px(14.0, scale);
    let inner_w = (w - pad_x * 2).max(120);
    let (info_msg, is_warn) = build_honest_text(&st.plans, &st.cooling);
    let icon_gap = px(28.0, scale);
    let lines = wrap_lines(text, &info_msg, inner_w - icon_gap, 11.5, scale, FontRole::UiRegular);
    let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let step = lh + px(2.0, scale);
    let text_h = (lines.len() as i32 * step).max(px(20.0, scale));
    let pill_h = px(28.0, scale);
    let gap = px(8.0, scale);
    let shortcuts: [(Cow<'static, str>, HitId); 4] = [
        (tr_power("Buttons & Wakeup"), HitId::SideButtons),
        (tr_power("Display & Sleep"), HitId::SideDisplay),
        (tr_power("Sound / Audio Center"), HitId::SideSound),
        (tr_power("Control Panel Home"), HitId::SideHome),
    ];
    let mut shortcut_rects: Vec<(Rect, Cow<'static, str>, HitId)> = Vec::with_capacity(4);
    let mut sx = x + pad_x;
    let mut sy = y + pad_y + text_h + px(12.0, scale);
    let max_right = x + w - pad_x;
    let mut rows_used = 1i32;
    for (lbl, id) in shortcuts {
        let bw = (text.measure_width(&lbl, 11.0, scale, FontRole::UiRegular) + px(22.0, scale))
            .min(inner_w);
        if sx > x + pad_x && sx + bw > max_right {
            sx = x + pad_x;
            sy += pill_h + gap;
            rows_used += 1;
        }
        shortcut_rects.push((Rect { x: sx, y: sy, w: bw, h: pill_h }, lbl, id));
        sx += bw + gap;
    }
    let pills_h = rows_used * pill_h + (rows_used - 1) * gap;
    let card_h = pad_y * 2 + text_h + px(14.0, scale) + pills_h;

    let cr = Rect { x, y, w, h: card_h };
    draw_surface_card(surf, cr, pal.card, pal.cp_rule, px(1.0, scale).max(1), pal, scale, clip_top, clip_bot);

    if y + card_h >= clip_top && y <= clip_bot {
        icons::draw_glyph(
            surf,
            if is_warn { GlyphKind::Warn } else { GlyphKind::Info },
            (x + pad_x + px(10.0, scale)) as f32,
            (y + pad_y + lh / 2) as f32,
            15.0 * scale,
            if is_warn { pal.cp_warn } else { pal.cp_link },
        );
        draw_wrapped(
            surf,
            text,
            x + pad_x + icon_gap,
            y + pad_y,
            inner_w - icon_gap,
            &info_msg,
            11.5,
            scale,
            FontRole::UiRegular,
            if is_warn { pal.cp_warn } else { pal.cp_dim },
            false,
            clip_top,
            clip_bot,
        );
    }

    for (rect, lbl, id) in shortcut_rects {
        draw_button(
            st,
            surf,
            text,
            rect,
            &lbl,
            id,
            false,
            true,
            scale,
            clip_top,
            clip_bot,
        );
    }

    card_h
}

// ------------------------------------------------------------------ form factor & plan texts

/// The hardware class the power plans are tuned for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormFactor {
    Desktop,
    Laptop,
}

pub const POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";
pub const DMI_CHASSIS_TYPE: &str = "/sys/class/dmi/id/chassis_type";
/// SMBIOS chassis types of battery-powered machines: Portable, Laptop, Notebook, Hand Held,
/// Sub Notebook, Convertible, Detachable.
pub const LAPTOP_CHASSIS: [u32; 7] = [8, 9, 10, 11, 14, 31, 32];

/// Desktop or laptop, from the live sysfs.
pub fn detect_form_factor() -> FormFactor {
    detect_form_factor_in(Path::new(POWER_SUPPLY_DIR), Path::new(DMI_CHASSIS_TYPE))
}

fn read_trimmed(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// A system battery (`type == Battery`, `scope != Device`) under `power_supply_dir` means a
/// laptop: wireless mice / keyboards / headsets report `scope = Device` and never count.
/// Without one, a laptop-class DMI chassis type still means a laptop.
pub fn detect_form_factor_in(power_supply_dir: &Path, dmi_chassis: &Path) -> FormFactor {
    if let Ok(rd) = std::fs::read_dir(power_supply_dir) {
        for e in rd.flatten() {
            let d = e.path();
            let is_battery = read_trimmed(&d.join("type")).is_some_and(|t| t.eq_ignore_ascii_case("Battery"));
            let device_scope = read_trimmed(&d.join("scope")).is_some_and(|s| s.eq_ignore_ascii_case("Device"));
            if is_battery && !device_scope {
                return FormFactor::Laptop;
            }
        }
    }
    let chassis = read_trimmed(dmi_chassis).and_then(|s| s.parse::<u32>().ok());
    match chassis {
        Some(c) if LAPTOP_CHASSIS.contains(&c) => FormFactor::Laptop,
        _ => FormFactor::Desktop,
    }
}

/// The detected-profile pill shown above the plan list.
pub fn profile_badge_text(ff: FormFactor, on_battery: bool) -> String {
    match (ff, on_battery) {
        (FormFactor::Desktop, _) => "Desktop Profile (AC) \u{2014} Auto-detected".into(),
        (FormFactor::Laptop, false) => "Laptop Profile \u{b7} Plugged In (AC) \u{2014} Auto-detected".into(),
        (FormFactor::Laptop, true) => {
            "Laptop Profile \u{b7} On Battery \u{2014} Auto-detected (Eco GPU/CPU floors active)".into()
        }
    }
}

/// Plan radio title in the plan list.
#[cfg(test)]
pub fn plan_row_title(name: &str) -> String {
    match name {
        "balanced" => "Balanced \u{2014} NFUA Snappy (recommended)".into(),
        "max-performance" => "Maximum performance (Zero Downclock)".into(),
        _ => plan_text(name).to_string(),
    }
}

/// What each plan does to CPU, GPU VRAM, PowerMizer, fans and battery, for this machine.
pub fn plan_descriptions(ff: FormFactor, on_battery: bool) -> [(&'static str, &'static str); 4] {
    let balanced = if ff == FormFactor::Laptop && on_battery {
        "Battery-friendly smoothness \u{2014} drops GPU VRAM to stock idle and uses eco CPU balance_power on battery, then automatically unlocks full Snappy P3 desktop clocks when plugged in."
    } else {
        "Instant zero-lag desktop without high idle power \u{2014} keeps a mid-tier GPU VRAM floor (P3, e.g. ~5001 MHz) and ~45% CPU floor on AC to eliminate 1-second 4K/high-Hz window drag lag while fans stay silent at 0%. Auto-drops to stock on laptop battery."
    };
    [
        ("balanced", balanced),
        (
            "power-saver",
            "Lowest idle power & max battery \u{2014} lets CPU drop to minimum MHz (powersave / EPP power) and GPU VRAM drop to stock 405 MHz (P8). Best for laptops on battery or quiet overnight idle.",
        ),
        (
            "performance",
            "Fast gaming & heavy work \u{2014} CPU performance governor (~65% floor, EPP performance), Snappy P3 GPU VRAM floor, and NVIDIA Adaptive boost (AMD peak profile) on AC.",
        ),
        (
            "max-performance",
            "All out, zero downclocking \u{2014} locks CPU min clock to max (Turbo ON), locks GPU to Prefer Maximum Performance + full VRAM floor (no ramp delay), never sleeps, and never dims the display.",
        ),
    ]
}

/// Right-aligned theme-aware profile pill (`right_x` is its right edge); returns its height.
#[allow(clippy::too_many_arguments)]
fn draw_profile_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    right_x: i32,
    y: i32,
    max_w: i32,
    label: &str,
    scale: f32,
    pal: Palette,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pt = 11.0;
    let (asc, desc, lh) = text.line_metrics(pt, scale, FontRole::UiBold);
    let pad_x = px(12.0, scale);
    let pad_y = px(5.0, scale);
    let h = (lh + pad_y * 2).max(px(26.0, scale));
    let avail = (max_w - pad_x * 2).max(40);
    let shown = text.elide_right(label, avail, pt, scale, FontRole::UiBold);
    let tw = text.measure_width(&shown, pt, scale, FontRole::UiBold);
    let bw_pill = (tw + pad_x * 2).min(max_w);
    let px0 = right_x - bw_pill;
    if y + h >= clip_top && y <= clip_bot {
        let rad = pal.pill_radius(bw_pill, h, scale);
        let t1 = scale.round().max(1.0) as i32;
        fill_box(surf, px0, y, bw_pill, h, rad, pal.accent_soft);
        stroke_box(
            surf,
            px0,
            y,
            bw_pill,
            h,
            rad,
            t1,
            mix_rgb(pal.cp_rule, pal.accent, 0.45),
        );
        let bw = surf.width();
        let bh = surf.height();
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            px0 + pad_x,
            y + (h + asc - desc) / 2,
            px0 + bw_pill - pad_x + 2,
            &shown,
            pt,
            scale,
            FontRole::UiBold,
            pal.cp_text,
        );
    }
    h
}

fn build_honest_text(info: &PlansInfo, cooling: &CoolingState) -> (String, bool) {
    let mut parts = Vec::new();
    let mut is_warn = false;
    if let Some(ref err) = info.error {
        parts.push(
            crate::tr_tpl(
                "power-profiles-daemon did not answer ({0}); plans still control display, sleep, lock screen, drive spindown, and cooling locally.",
                "power-profiles-daemon не відповів ({0}); схеми все одно керують дисплеєм, сном, екраном блокування, зупинкою дисків та охолодженням локально.",
            )
            .replace("{0}", err),
        );
        is_warn = true;
    } else if info.only_placeholder() {
        if !Path::new("/sys/devices/system/cpu/cpu0/cpufreq").is_dir() {
            parts.push(
                crate::tr_tpl(
                    "CPU clock speed stays at firmware speed on this PC (no CPU frequency driver; power-profiles-daemon uses its placeholder driver), while High performance and Maximum performance still control display, sleep, lock screen, drive spindown, and fan/cooling behavior cleanly.",
                    "Частота CPU залишається на рівні прошивки на цьому ПК (немає драйвера частоти CPU; power-profiles-daemon використовує драйвер-заглушку), тоді як Висока та Максимальна продуктивність усе одно керують дисплеєм, сном, блокуванням і вентиляторами.",
                )
                .to_string(),
            );
        } else {
            parts.push(
                crate::tr_tpl(
                    "power-profiles-daemon uses its placeholder driver on this PC, so CPU clock speed stays at firmware speed while High performance and Maximum performance still control display, sleep, lock screen, drive spindown, and fan/cooling behavior cleanly.",
                    "power-profiles-daemon використовує драйвер-заглушку на цьому ПК, тому частота CPU залишається на рівні прошивки, поки Висока та Максимальна продуктивність керують дисплеєм, сном, екраном блокування та охолодженням.",
                )
                .to_string(),
            );
        }
    }
    if cooling.platform_profile.available {
        let cur = cooling
            .platform_profile
            .current
            .as_deref()
            .map(|c| tr_power(c))
            .unwrap_or_else(|| tr_power("unknown"));
        let ch = if cooling.platform_profile.choices.is_empty() {
            tr_power("none").into_owned()
        } else {
            cooling.platform_profile.choices.join(", ")
        };
        parts.push(
            crate::tr_tpl(
                "Cooling profile: {0} (choices: {1}).",
                "Профіль охолодження: {0} (варіанти: {1}).",
            )
            .replace("{0}", &cur)
            .replace("{1}", &ch),
        );
    }
    parts.push(
        crate::tr_tpl(
            "Each power plan keeps its own display, sleep, lock screen, and drive spindown settings (plugged in and on battery).",
            "Кожна схема живлення зберігає власні параметри дисплея, сну, блокування екрана й зупинки дисків (від мережі та від батареї).",
        )
        .to_string(),
    );
    (parts.join(" "), is_warn)
}

#[allow(clippy::too_many_arguments)]
fn render_source_headers(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    col_bat_x: i32,
    col_ac_x: i32,
    y: i32,
    scale: f32,
    pal: Palette,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let row_h = px(22.0, scale);
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
    let base_y = y + (row_h + asc - desc) / 2;
    if y + row_h >= clip_top && y <= clip_bot {
        for (cx, kind, raw_lbl) in [
            (col_bat_x, GlyphKind::Battery, "On battery"),
            (col_ac_x, GlyphKind::Plug, "Plugged in"),
        ] {
            let lbl = tr_power(raw_lbl);
            icons::draw_glyph(
                surf,
                kind,
                (cx + px(10.0, scale)) as f32,
                (y + row_h / 2) as f32,
                15.0 * scale,
                pal.accent,
            );
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                cx + px(24.0, scale),
                base_y,
                cx + px(170.0, scale),
                &lbl,
                11.5,
                scale,
                FontRole::UiBold,
                pal.cp_dim,
            );
        }
    }
    row_h + px(8.0, scale)
}

#[allow(clippy::too_many_arguments)]
fn render_edit_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let plan_name = tr_plan_text(&st.edit_draft.plan);
    let heading = crate::tr_tpl("Edit Plan Settings: {0}", "Зміна параметрів схеми: {0}")
        .replace("{0}", &plan_name);
    let sub = tr_power(
        "Choose the display and sleep timeouts that you want this power plan to apply.",
    );
    let mut y = start_y;
    y += draw_section_header(
        surf,
        text,
        x,
        y,
        w,
        &heading,
        &sub,
        scale,
        pal,
        clip_top,
        clip_bot,
    );
    y += px(14.0, scale);

    let pad_x = px(16.0, scale);
    let pad_y = px(14.0, scale);
    let inner_w = (w - pad_x * 2).max(140);
    let row_h = px(32.0, scale);
    let row_gap = px(10.0, scale);
    let icon_col = px(28.0, scale);
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    // ---- Card 1: Display & Sleep Timings
    let sleep_warn = if !st.can_sleep {
        let can_val = power::can("suspend");
        Some(
            crate::tr_tpl(
                "This PC cannot sleep (logind CanSuspend = {0}).",
                "Цей ПК не підтримує сплячий режим (logind CanSuspend = {0}).",
            )
            .replace("{0}", &can_val),
        )
    } else {
        None
    };
    let warn_h = if let Some(ref msg) = sleep_warn {
        let lines = wrap_lines(text, msg, inner_w, 11.5, scale, FontRole::UiRegular);
        let (_, _, wlh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        lines.len() as i32 * (wlh + px(2.0, scale)) + px(8.0, scale)
    } else {
        0
    };
    let rows_n = 2 + if st.has_method { 1 } else { 0 };
    let sec1_h = px(28.0, scale);
    let src_h = if st.laptop { px(30.0, scale) } else { 0 };
    let card1_h = pad_y * 2 + sec1_h + src_h + rows_n * row_h + (rows_n - 1) * row_gap + warn_h;
    draw_surface_card(
        surf,
        Rect { x, y, w, h: card1_h },
        pal.card,
        pal.cp_rule,
        t1,
        pal,
        scale,
        clip_top,
        clip_bot,
    );

    let gx = x + pad_x;
    let mut cy = y + pad_y;
    let sec1_title = tr_power("Display & Sleep Timings");
    draw_section_header(
        surf,
        text,
        gx,
        cy,
        inner_w,
        &sec1_title,
        "",
        scale,
        pal,
        clip_top,
        clip_bot,
    );
    cy += sec1_h;

    if st.laptop {
        let cw = ((inner_w - px(250.0, scale) - px(12.0, scale)) / 2)
            .clamp(px(140.0, scale), px(250.0, scale));
        let col_bat_x = gx + inner_w - cw * 2 - px(12.0, scale);
        let col_ac_x = gx + inner_w - cw;
        cy += render_source_headers(surf, text, col_bat_x, col_ac_x, cy, scale, pal, clip_top, clip_bot);

        // Display off row
        if cy + row_h >= clip_top && cy <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Monitor, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            let lbl = tr_power("Turn off the display:");
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx + icon_col,
                cy + (row_h + asc - desc) / 2,
                col_bat_x - px(8.0, scale),
                &lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
        }
        let d_bat = tr_time_text(st.edit_draft.display_off_battery);
        let d_ac = tr_time_text(st.edit_draft.display_off);
        draw_combo(st, surf, text, Rect { x: col_bat_x, y: cy, w: cw, h: row_h }, &d_bat, HitId::EditDisplayBatteryCombo, true, scale, clip_top, clip_bot);
        draw_combo(st, surf, text, Rect { x: col_ac_x, y: cy, w: cw, h: row_h }, &d_ac, HitId::EditDisplayCombo, true, scale, clip_top, clip_bot);
        cy += row_h + row_gap;

        // Sleep row
        let can_sleep = st.can_sleep;
        if cy + row_h >= clip_top && cy <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Moon, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, if can_sleep { pal.cp_text } else { pal.cp_text_disabled });
            let lbl = tr_power("Put the computer to sleep:");
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx + icon_col,
                cy + (row_h + asc - desc) / 2,
                col_bat_x - px(8.0, scale),
                &lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                if can_sleep { pal.cp_text } else { pal.cp_text_disabled },
            );
        }
        let s_bat = tr_time_text(st.edit_draft.sleep_after_battery);
        let s_ac = tr_time_text(st.edit_draft.sleep_after);
        draw_combo(st, surf, text, Rect { x: col_bat_x, y: cy, w: cw, h: row_h }, &s_bat, HitId::EditSleepBatteryCombo, can_sleep, scale, clip_top, clip_bot);
        draw_combo(st, surf, text, Rect { x: col_ac_x, y: cy, w: cw, h: row_h }, &s_ac, HitId::EditSleepCombo, can_sleep, scale, clip_top, clip_bot);
        cy += row_h + row_gap;

        if st.has_method {
            if cy + row_h >= clip_top && cy <= clip_bot {
                icons::draw_glyph(surf, GlyphKind::Sun, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                let lbl = tr_power("Turn the display off by:");
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    gx + icon_col,
                    cy + (row_h + asc - desc) / 2,
                    col_bat_x - px(8.0, scale),
                    &lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_text,
                );
            }
            let mtxt = tr_power(method_label(&st.edit_draft.display_method));
            draw_combo(
                st,
                surf,
                text,
                Rect { x: col_bat_x, y: cy, w: cw * 2 + px(12.0, scale), h: row_h },
                &mtxt,
                HitId::EditMethodCombo,
                true,
                scale,
                clip_top,
                clip_bot,
            );
        }
    } else {
        let cw = px(220.0, scale).min(inner_w / 2);
        let cx_combo = gx + inner_w - cw;

        if cy + row_h >= clip_top && cy <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Monitor, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            let lbl = tr_power("Turn off the display:");
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx + icon_col,
                cy + (row_h + asc - desc) / 2,
                cx_combo - px(10.0, scale),
                &lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
        }
        let d_txt = tr_time_text(st.edit_draft.display_off);
        draw_combo(st, surf, text, Rect { x: cx_combo, y: cy, w: cw, h: row_h }, &d_txt, HitId::EditDisplayCombo, true, scale, clip_top, clip_bot);
        cy += row_h + row_gap;

        let can_sleep = st.can_sleep;
        if cy + row_h >= clip_top && cy <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Moon, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, if can_sleep { pal.cp_text } else { pal.cp_text_disabled });
            let lbl = tr_power("Put the computer to sleep:");
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx + icon_col,
                cy + (row_h + asc - desc) / 2,
                cx_combo - px(10.0, scale),
                &lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                if can_sleep { pal.cp_text } else { pal.cp_text_disabled },
            );
        }
        let s_txt = tr_time_text(st.edit_draft.sleep_after);
        draw_combo(st, surf, text, Rect { x: cx_combo, y: cy, w: cw, h: row_h }, &s_txt, HitId::EditSleepCombo, can_sleep, scale, clip_top, clip_bot);
        cy += row_h + row_gap;

        if st.has_method {
            let mw = (inner_w - px(210.0, scale)).clamp(cw, px(440.0, scale));
            let mx_combo = gx + inner_w - mw;
            if cy + row_h >= clip_top && cy <= clip_bot {
                icons::draw_glyph(surf, GlyphKind::Sun, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                let lbl = tr_power("Turn the display off by:");
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    gx + icon_col,
                    cy + (row_h + asc - desc) / 2,
                    mx_combo - px(10.0, scale),
                    &lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_text,
                );
            }
            let mtxt = tr_power(method_label(&st.edit_draft.display_method));
            draw_combo(st, surf, text, Rect { x: mx_combo, y: cy, w: mw, h: row_h }, &mtxt, HitId::EditMethodCombo, true, scale, clip_top, clip_bot);
        }
    }

    if let Some(ref msg) = sleep_warn {
        let wy = y + card1_h - pad_y - warn_h + px(6.0, scale);
        draw_wrapped(
            surf,
            text,
            gx,
            wy,
            inner_w,
            msg,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.cp_warn,
            false,
            clip_top,
            clip_bot,
        );
    }

    y += card1_h + px(12.0, scale);

    // ---- Card 2 (Laptop): Battery Saver & Auto Refresh
    if st.laptop && (!st.plans.offered.is_empty() || power::which(&power::ppd_tool()).is_some()) {
        let offered_saver = st.plans.offered.iter().any(|p| p == "power-saver");
        let bat = &st.upower.battery;
        let now_txt = if bat.present {
            let pct_s = bat.percent.map(|p| format!("{:.0}", p)).unwrap_or_else(|| "?".into());
            let st_raw = bat.state.as_deref().unwrap_or("unknown");
            let st_s = tr_upower_state(st_raw);
            crate::tr_tpl(
                "Battery now: {0}% ({1}).",
                "Заряд батареї зараз: {0}% ({1}).",
            )
            .replace("{0}", &pct_s)
            .replace("{1}", &st_s)
        } else {
            crate::tr_tpl(
                "No battery reported by UPower.",
                "UPower не повідомляє про наявність батареї.",
            )
            .to_string()
        };
        let saver_note = if offered_saver {
            crate::tr_tpl(
                "{0} Battery saver switches to the Power saver plan while on battery and back to the plan you had when you plug in.",
                "{0} Економія заряду перемикає на схему «Енергозбереження» від батареї та повертає попередню схему після підключення до мережі.",
            )
            .replace("{0}", &now_txt)
        } else {
            crate::tr_tpl(
                "{0} Battery saver is not available: power-profiles-daemon offers no Power saver plan.",
                "{0} Економія заряду недоступна: power-profiles-daemon не надає профіль power-saver.",
            )
            .replace("{0}", &now_txt)
        };
        let note_lines = wrap_lines(text, &saver_note, inner_w, 11.5, scale, FontRole::UiRegular);
        let (_, _, nlh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let note_h = note_lines.len() as i32 * (nlh + px(2.0, scale));
        let card2_h = pad_y * 2 + px(28.0, scale) + row_h + px(8.0, scale) + note_h + px(12.0, scale) + row_h;

        draw_surface_card(
            surf,
            Rect { x, y, w, h: card2_h },
            pal.card,
            pal.cp_rule,
            t1,
            pal,
            scale,
            clip_top,
            clip_bot,
        );

        let mut cy2 = y + pad_y;
        let sec2_title = tr_power("Battery Saver & Auto Refresh");
        draw_section_header(
            surf,
            text,
            gx,
            cy2,
            inner_w,
            &sec2_title,
            "",
            scale,
            pal,
            clip_top,
            clip_bot,
        );
        cy2 += px(28.0, scale);

        let cw_s = px(160.0, scale);
        let cx_s = gx + inner_w - cw_s;
        if cy2 + row_h >= clip_top && cy2 <= clip_bot {
            icons::draw_glyph(surf, GlyphKind::Battery, (gx + px(10.0, scale)) as f32, (cy2 + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
            let lbl = tr_power("Turn battery saver on automatically at:");
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx + icon_col,
                cy2 + (row_h + asc - desc) / 2,
                cx_s - px(10.0, scale),
                &lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
        }
        let thr_txt = if st.edit_draft.saver_threshold <= 0 {
            tr_power("Never").into_owned()
        } else {
            format!("{}%", st.edit_draft.saver_threshold)
        };
        draw_combo(
            st,
            surf,
            text,
            Rect { x: cx_s, y: cy2, w: cw_s, h: row_h },
            &thr_txt,
            HitId::EditSaverCombo,
            offered_saver,
            scale,
            clip_top,
            clip_bot,
        );
        cy2 += row_h + px(8.0, scale);

        draw_wrapped(
            surf,
            text,
            gx,
            cy2,
            inner_w,
            &saver_note,
            11.5,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
            false,
            clip_top,
            clip_bot,
        );
        cy2 += note_h + px(12.0, scale);

        // Toggle row for 60 Hz auto-profile
        let checked = st.edit_draft.ac_battery_auto_profile;
        let auto_hov = st.hover.as_ref() == Some(&HitId::EditAutoProfileCheck);
        if cy2 + row_h >= clip_top && cy2 <= clip_bot {
            let auto_lbl = tr_power(
                "Auto-switch to 60 Hz & Power saver on battery (restore previous rate & plan on AC)",
            );
            let shown_a = text.elide_right(
                &auto_lbl,
                (inner_w - px(56.0, scale)).max(80),
                12.0,
                scale,
                FontRole::UiBold,
            );
            let (asc_b, desc_b, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gx,
                cy2 + (row_h + asc_b - desc_b) / 2,
                gx + inner_w - px(52.0, scale),
                &shown_a,
                12.0,
                scale,
                FontRole::UiBold,
                pal.cp_text,
            );
            let sw_x = gx + inner_w - px(40.0, scale);
            let sw_y = cy2 + (row_h - px(22.0, scale)) / 2;
            draw_toggle_switch(surf, sw_x, sw_y, scale, checked, true, auto_hov, pal);
        }
        st.hits.push(HitZone {
            rect: Rect { x: gx, y: cy2, w: inner_w, h: row_h },
            id: HitId::EditAutoProfileCheck,
            cursor: CursorKind::Pointer,
            enabled: true,
        });

        y += card2_h + px(12.0, scale);
    }

    // ---- Helpful Note & Quick Links Card
    let never_word = tr_power("Never");
    let note = crate::tr_tpl(
        "These times apply to the {0} plan (plugged in and on battery). The display turns off and the PC sleeps only after that much idle time without keyboard or mouse input; {1} keeps the screen and PC on.",
        "Ці таймінги діють для схеми «{0}» (від мережі та від батареї). Дисплей вимикається, а ПК засинає лише після такого часу бездіяльності без руху миші чи натискань клавіш; «{1}» залишає екран і ПК увімкненими.",
    )
    .replace("{0}", &plan_name)
    .replace("{1}", &never_word);
    let note_lines = wrap_lines(text, &note, inner_w, 11.5, scale, FontRole::UiRegular);
    let (_, _, nlh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let nh = note_lines.len() as i32 * (nlh + px(2.0, scale));
    let link_btn_h = px(28.0, scale);
    let rest_lbl = tr_power("Restore default settings for this plan");
    let adv_lbl = tr_power("Change advanced power settings \u{2192}");
    let rest_w = (text.measure_width(&rest_lbl, 11.5, scale, FontRole::UiRegular) + px(24.0, scale)).min(inner_w);
    let adv_w = (text.measure_width(&adv_lbl, 11.5, scale, FontRole::UiRegular) + px(24.0, scale)).min(inner_w);
    let btn_gap = px(10.0, scale);
    let btns_inline = rest_w + btn_gap + adv_w <= inner_w;
    let btns_h = if btns_inline {
        link_btn_h
    } else {
        link_btn_h * 2 + px(8.0, scale)
    };
    let note_card_h = pad_y * 2 + nh + px(12.0, scale) + btns_h;

    draw_surface_card(
        surf,
        Rect { x, y, w, h: note_card_h },
        pal.card,
        pal.cp_rule,
        t1,
        pal,
        scale,
        clip_top,
        clip_bot,
    );
    draw_wrapped(
        surf,
        text,
        gx,
        y + pad_y,
        inner_w,
        &note,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
        false,
        clip_top,
        clip_bot,
    );
    let ly = y + pad_y + nh + px(12.0, scale);
    draw_button(
        st,
        surf,
        text,
        Rect { x: gx, y: ly, w: rest_w, h: link_btn_h },
        &rest_lbl,
        HitId::EditRestoreDefaults,
        false,
        true,
        scale,
        clip_top,
        clip_bot,
    );
    let (adv_x, adv_y) = if btns_inline {
        (gx + rest_w + btn_gap, ly)
    } else {
        (gx, ly + link_btn_h + px(8.0, scale))
    };
    draw_button(
        st,
        surf,
        text,
        Rect { x: adv_x, y: adv_y, w: adv_w, h: link_btn_h },
        &adv_lbl,
        HitId::EditOpenAdvanced,
        false,
        true,
        scale,
        clip_top,
        clip_bot,
    );

    y += note_card_h;
    y += render_save_row(st, surf, text, scale, x, y, w, clip_top, clip_bot);
    y
}

#[allow(clippy::too_many_arguments)]
fn render_buttons_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let t2 = px(2.0, scale).max(2);
    let mut y = start_y;
    let b_hdr = tr_power("Power buttons, lid & wakeup security");
    let b_sub = tr_power(
        "Choose what happens when you press physical hardware buttons or wake the computer from sleep. These settings apply across all power plans.",
    );
    y += draw_section_header(
        surf,
        text,
        x,
        y,
        w,
        &b_hdr,
        &b_sub,
        scale,
        pal,
        clip_top,
        clip_bot,
    );
    y += px(14.0, scale);

    let pad_x = px(16.0, scale);
    let pad_y = px(14.0, scale);
    let inner_w = (w - pad_x * 2).max(140);
    let row_h = px(32.0, scale);
    let row_gap = px(10.0, scale);
    let icon_col = px(28.0, scale);
    let bw = surf.width();
    let bh = surf.height();
    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    // ---- Card 1: Hardware Button & Lid Actions
    let grp = tr_power(if st.laptop {
        "Power and sleep buttons and lid settings"
    } else {
        "Power and sleep buttons settings"
    });
    let sec_h = px(28.0, scale);
    let src_h = if st.laptop { px(30.0, scale) } else { 0 };
    let rows_n = if st.laptop { 3 } else { 2 };
    let card1_h = pad_y * 2 + sec_h + src_h + rows_n * row_h + (rows_n - 1) * row_gap;

    draw_surface_card(
        surf,
        Rect { x, y, w, h: card1_h },
        pal.card,
        pal.cp_rule,
        t1,
        pal,
        scale,
        clip_top,
        clip_bot,
    );

    let gx = x + pad_x;
    let mut cy = y + pad_y;
    draw_section_header(surf, text, gx, cy, inner_w, &grp, "", scale, pal, clip_top, clip_bot);
    cy += sec_h;

    if st.laptop {
        let cw = ((inner_w - px(250.0, scale) - px(12.0, scale)) / 2)
            .clamp(px(140.0, scale), px(250.0, scale));
        let col_bat_x = gx + inner_w - cw * 2 - px(12.0, scale);
        let col_ac_x = gx + inner_w - cw;
        cy += render_source_headers(surf, text, col_bat_x, col_ac_x, cy, scale, pal, clip_top, clip_bot);

        let rows = [
            (
                GlyphKind::PowerButton,
                tr_power("When I press the power button:"),
                tr_power(action_text(&st.buttons_draft.button_battery)),
                tr_power(action_text(&st.buttons_draft.button)),
                HitId::BtnPowerBatteryCombo,
                HitId::BtnPowerCombo,
            ),
            (
                GlyphKind::Moon,
                tr_power("When I press the sleep button:"),
                tr_power(action_text(&st.buttons_draft.sleep_button_battery)),
                tr_power(action_text(&st.buttons_draft.sleep_button)),
                HitId::BtnSleepBatteryCombo,
                HitId::BtnSleepCombo,
            ),
            (
                GlyphKind::Lid,
                tr_power("When I close the lid:"),
                tr_power(action_text(&st.buttons_draft.lid_battery)),
                tr_power(action_text(&st.buttons_draft.lid)),
                HitId::BtnLidBatteryCombo,
                HitId::BtnLidCombo,
            ),
        ];
        for (kind, lbl, bat_txt, ac_txt, bat_id, ac_id) in rows {
            if cy + row_h >= clip_top && cy <= clip_bot {
                icons::draw_glyph(surf, kind, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    gx + icon_col,
                    cy + (row_h + asc - desc) / 2,
                    col_bat_x - px(8.0, scale),
                    &lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_text,
                );
            }
            draw_combo(st, surf, text, Rect { x: col_bat_x, y: cy, w: cw, h: row_h }, &bat_txt, bat_id, true, scale, clip_top, clip_bot);
            draw_combo(st, surf, text, Rect { x: col_ac_x, y: cy, w: cw, h: row_h }, &ac_txt, ac_id, true, scale, clip_top, clip_bot);
            cy += row_h + row_gap;
        }
    } else {
        let cw = px(230.0, scale).min(inner_w / 2);
        let cx_combo = gx + inner_w - cw;
        let rows = [
            (
                GlyphKind::PowerButton,
                tr_power("When I press the power button:"),
                tr_power(action_text(&st.buttons_draft.button)),
                HitId::BtnPowerCombo,
            ),
            (
                GlyphKind::Moon,
                tr_power("When I press the sleep button:"),
                tr_power(action_text(&st.buttons_draft.sleep_button)),
                HitId::BtnSleepCombo,
            ),
        ];
        for (kind, lbl, val_txt, id) in rows {
            if cy + row_h >= clip_top && cy <= clip_bot {
                icons::draw_glyph(surf, kind, (gx + px(10.0, scale)) as f32, (cy + row_h / 2) as f32, 16.0 * scale, pal.cp_text);
                text.draw_line_bgra(
                    surf.pixels_mut(),
                    bw,
                    bh,
                    gx + icon_col,
                    cy + (row_h + asc - desc) / 2,
                    cx_combo - px(10.0, scale),
                    &lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_text,
                );
            }
            draw_combo(st, surf, text, Rect { x: cx_combo, y: cy, w: cw, h: row_h }, &val_txt, id, true, scale, clip_top, clip_bot);
            cy += row_h + row_gap;
        }
    }
    y += card1_h + px(12.0, scale);

    // ---- Card 2: Password protection on wakeup (Side-by-side selectable choice cards)
    let pw_opts = [
        (
            true,
            tr_power("Require a password (recommended)"),
            tr_power("When your computer wakes from sleep, no one can use it without entering your unlock password."),
        ),
        (
            false,
            tr_power("Don't require a password"),
            tr_power("When your computer wakes from sleep, anyone nearby can use it immediately without unlocking."),
        ),
    ];
    let two_col = inner_w >= px(580.0, scale);
    let col_gap = px(12.0, scale);
    let opt_w = if two_col { (inner_w - col_gap) / 2 } else { inner_w };
    let opt_pad = px(14.0, scale);
    let (_, _, lh_b) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let (_, _, lh_s) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let max_sub_h = pw_opts
        .iter()
        .map(|(_, _, sub)| {
            let ls = wrap_lines(text, sub, (opt_w - opt_pad * 2 - px(24.0, scale)).max(60), 11.0, scale, FontRole::UiRegular);
            ls.len() as i32 * (lh_s + px(2.0, scale))
        })
        .max()
        .unwrap_or(0);
    let opt_h = opt_pad * 2 + lh_b + px(6.0, scale) + max_sub_h;
    let card2_h = pad_y * 2 + px(28.0, scale) + if two_col { opt_h } else { opt_h * 2 + col_gap };

    draw_surface_card(
        surf,
        Rect { x, y, w, h: card2_h },
        pal.card,
        pal.cp_rule,
        t1,
        pal,
        scale,
        clip_top,
        clip_bot,
    );
    let pw_hdr = tr_power("Password protection on wakeup");
    draw_section_header(
        surf,
        text,
        gx,
        y + pad_y,
        inner_w,
        &pw_hdr,
        "",
        scale,
        pal,
        clip_top,
        clip_bot,
    );

    let opt_top = y + pad_y + px(28.0, scale);
    let (asc_b, _, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
    for (idx, (val, title, sub)) in pw_opts.iter().enumerate() {
        let checked = st.buttons_draft.wakeup_password == *val;
        let id = HitId::PwRadio(*val);
        let hovered = st.hover.as_ref() == Some(&id);
        let ox = if two_col {
            gx + (idx as i32) * (opt_w + col_gap)
        } else {
            gx
        };
        let oy = if two_col {
            opt_top
        } else {
            opt_top + (idx as i32) * (opt_h + col_gap)
        };
        let obg = if checked {
            pal.card_active
        } else if hovered {
            pal.card_hover
        } else {
            pal.cp_side
        };
        let (obdr, obw) = if checked {
            (pal.accent, t2)
        } else if hovered {
            (pal.border_strong, t1)
        } else {
            (pal.cp_rule, t1)
        };
        draw_surface_card(
            surf,
            Rect { x: ox, y: oy, w: opt_w, h: opt_h },
            obg,
            obdr,
            obw,
            pal,
            scale,
            clip_top,
            clip_bot,
        );
        if oy + opt_h >= clip_top && oy <= clip_bot {
            icons::draw_radio(
                surf,
                (ox + opt_pad + px(7.0, scale)) as f32,
                (oy + opt_pad + lh_b / 2) as f32,
                scale,
                checked,
                true,
                pal.accent,
                pal.radio_border,
                pal.cp_text_disabled,
                pal.radio_disabled_bg,
            );
            let tx = ox + opt_pad + px(22.0, scale);
            let shown_t = text.elide_right(title, (opt_w - opt_pad * 2 - px(24.0, scale)).max(40), 12.0, scale, FontRole::UiBold);
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                tx,
                oy + opt_pad + asc_b,
                ox + opt_w - opt_pad,
                &shown_t,
                12.0,
                scale,
                FontRole::UiBold,
                pal.cp_text,
            );
            draw_wrapped(
                surf,
                text,
                tx,
                oy + opt_pad + lh_b + px(6.0, scale),
                (opt_w - opt_pad * 2 - px(24.0, scale)).max(60),
                sub,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
                false,
                clip_top,
                clip_bot,
            );
        }
        st.hits.push(HitZone {
            rect: Rect { x: ox, y: oy, w: opt_w, h: opt_h },
            id,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
    }
    y += card2_h + px(12.0, scale);

    // ---- Card 3: Active Power Button Handler
    let by = st
        .outside
        .get("power_key_handled_by")
        .and_then(Value::as_str);
    let (handler_msg, handler_col, is_handler_warn) = match by {
        Some(power::APP) => {
            let pid = st
                .outside
                .get("inhibitor_pid")
                .and_then(Value::as_u64)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "?".into());
            (
                crate::tr_tpl(
                    "Power Options handles the power button (handler pid {0}).",
                    "«Електроживлення» обробляє кнопку живлення (PID обробника {0}).",
                )
                .replace("{0}", &pid),
                pal.cp_ok,
                false,
            )
        }
        Some(power::XFPM) => (
            crate::tr_tpl(
                "Another power manager currently handles the power button: these settings take effect once Power Options takes over.",
                "Інший менеджер живлення зараз обробляє кнопку живлення: ці параметри запрацюють, щойно «Електроживлення» перехопить керування.",
            )
            .to_string(),
            pal.cp_text,
            false,
        ),
        Some(other) => (
            crate::tr_tpl(
                "{0} holds the power button.",
                "{0} утримує кнопку живлення.",
            )
            .replace("{0}", other),
            pal.cp_text,
            false,
        ),
        None => (
            crate::tr_tpl(
                "Nothing holds the power button: pressing it now switches the PC off at once (logind's own default).",
                "Жоден процес не перехоплює кнопку живлення: її натискання зараз миттєво вимкне ПК (типова поведінка logind).",
            )
            .to_string(),
            pal.cp_warn,
            true,
        ),
    };
    let note = tr_power("\"Ask what to do\" opens the taskbar's Shut Down box. \"Shut down\" gives the 5-second notice with Cancel first. Holding the power button down for several seconds still switches the PC off in hardware.");
    let h_lines = wrap_lines(text, &handler_msg, inner_w - px(26.0, scale), 12.0, scale, FontRole::UiBold);
    let n_lines = wrap_lines(text, &note, inner_w, 11.5, scale, FontRole::UiRegular);
    let (_, _, hlh) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let (_, _, nlh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let h_msg_h = h_lines.len() as i32 * (hlh + px(2.0, scale));
    let n_msg_h = n_lines.len() as i32 * (nlh + px(2.0, scale));
    let card3_h = pad_y * 2 + px(28.0, scale) + h_msg_h + px(8.0, scale) + n_msg_h;

    draw_surface_card(
        surf,
        Rect { x, y, w, h: card3_h },
        pal.card,
        if is_handler_warn { pal.cp_warn } else { pal.cp_rule },
        t1,
        pal,
        scale,
        clip_top,
        clip_bot,
    );
    let card3_title = tr_power("Active Power Button Handler");
    draw_section_header(
        surf,
        text,
        gx,
        y + pad_y,
        inner_w,
        &card3_title,
        "",
        scale,
        pal,
        clip_top,
        clip_bot,
    );
    let my = y + pad_y + px(28.0, scale);
    if my + h_msg_h >= clip_top && my <= clip_bot {
        icons::draw_glyph(
            surf,
            if is_handler_warn { GlyphKind::Warn } else { GlyphKind::Info },
            (gx + px(10.0, scale)) as f32,
            (my + hlh / 2) as f32,
            15.0 * scale,
            handler_col,
        );
        draw_wrapped(
            surf,
            text,
            gx + px(26.0, scale),
            my,
            inner_w - px(26.0, scale),
            &handler_msg,
            12.0,
            scale,
            FontRole::UiBold,
            handler_col,
            false,
            clip_top,
            clip_bot,
        );
    }
    draw_wrapped(
        surf,
        text,
        gx,
        my + h_msg_h + px(8.0, scale),
        inner_w,
        &note,
        11.5,
        scale,
        FontRole::UiRegular,
        pal.cp_dim,
        false,
        clip_top,
        clip_bot,
    );

    y += card3_h;
    y += render_save_row(st, surf, text, scale, x, y, w, clip_top, clip_bot);
    y
}

#[allow(clippy::too_many_arguments)]
fn render_advanced_page(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    start_y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let pal = st.pal;
    let t1 = scale.round().max(1.0) as i32;
    let mut y = start_y;
    let adv_hdr = tr_power("Advanced power settings");
    let adv_sub = tr_power(
        "Select a power plan below, then click any setting value to customize timeouts, locks, buttons, or cooling.",
    );
    y += draw_section_header(
        surf,
        text,
        x,
        y,
        w,
        &adv_hdr,
        &adv_sub,
        scale,
        pal,
        clip_top,
        clip_bot,
    );
    y += px(14.0, scale);

    // Plan selector bar card
    let bar_pad = px(14.0, scale);
    let combo_h = px(32.0, scale);
    let sel_h = combo_h + px(16.0, scale);
    draw_surface_card(
        surf,
        Rect { x, y, w, h: sel_h },
        pal.card,
        pal.cp_rule,
        t1,
        pal,
        scale,
        clip_top,
        clip_bot,
    );
    let bw = surf.width();
    let bh = surf.height();
    let (asc_s, desc_s, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
    let cust_lbl = tr_power("Customizing plan:");
    let cust_w = text.measure_width(&cust_lbl, 12.0, scale, FontRole::UiBold) + px(14.0, scale);
    let combo_x = x + bar_pad + cust_w;
    if y + sel_h >= clip_top && y <= clip_bot {
        text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            x + bar_pad,
            y + (sel_h + asc_s - desc_s) / 2,
            combo_x - px(4.0, scale),
            &cust_lbl,
            12.0,
            scale,
            FontRole::UiBold,
            pal.cp_text,
        );
    }
    let active_suffix = if st.plans.active.as_deref() == Some(st.adv_plan.as_str()) {
        tr_power(" [Active]")
    } else {
        Cow::Borrowed("")
    };
    let plan_combo_label = format!("{}{}", tr_plan_text(&st.adv_plan), active_suffix);
    draw_combo(
        st,
        surf,
        text,
        Rect {
            x: combo_x,
            y: y + (sel_h - combo_h) / 2,
            w: px(300.0, scale).min((w - bar_pad * 2 - cust_w).max(px(120.0, scale))),
            h: combo_h,
        },
        &plan_combo_label,
        HitId::AdvPlanCombo,
        true,
        scale,
        clip_top,
        clip_bot,
    );
    y += sel_h + px(12.0, scale);

    // Tree rows specification
    struct TreeItem {
        key: &'static str,
        label: String,
        value: String,
        editable: bool,
    }
    struct TreeGroup {
        id: &'static str,
        title: String,
        items: Vec<TreeItem>,
    }

    let adv_active = st.adv_plan_is_active();
    let hdd_items = vec![TreeItem {
        key: "hdd_spindown",
        label: tr_power(if adv_active {
            "Turn off hard disk after"
        } else {
            "Turn off hard disk after (set when this plan is chosen)"
        })
        .into_owned(),
        value: tr_time_text(st.edit_draft.hdd_spindown),
        editable: adv_active,
    }];

    let mut display_items = vec![TreeItem {
        key: "display_off",
        label: tr_power("Turn off display after (Plugged in)").into_owned(),
        value: tr_time_text(st.edit_draft.display_off),
        editable: true,
    }];
    if st.laptop {
        display_items.push(TreeItem {
            key: "display_off_battery",
            label: tr_power("Turn off display after (On battery)").into_owned(),
            value: tr_time_text(st.edit_draft.display_off_battery),
            editable: true,
        });
    }
    display_items.push(TreeItem {
        key: "display_method",
        label: tr_power("Display power-off method").into_owned(),
        value: tr_power(if st.edit_draft.display_method == "brightness" {
            "Brightness to 0"
        } else {
            "Signal off (DPMS)"
        })
        .into_owned(),
        editable: st.has_method,
    });

    let mut sleep_items = vec![TreeItem {
        key: "sleep_after",
        label: tr_power("Sleep after (Plugged in)").into_owned(),
        value: tr_time_text(st.edit_draft.sleep_after),
        editable: st.can_sleep,
    }];
    if st.laptop {
        sleep_items.push(TreeItem {
            key: "sleep_after_battery",
            label: tr_power("Sleep after (On battery)").into_owned(),
            value: tr_time_text(st.edit_draft.sleep_after_battery),
            editable: st.can_sleep,
        });
    }
    sleep_items.push(TreeItem {
        key: "wakeup_password",
        label: tr_power("Require a password on wakeup").into_owned(),
        value: tr_power(if st.buttons_draft.wakeup_password {
            "Yes"
        } else {
            "No"
        })
        .into_owned(),
        editable: true,
    });
    sleep_items.push(TreeItem {
        key: "lock_on_idle",
        label: tr_power(if adv_active {
            "Lock screen on idle"
        } else {
            "Lock screen on idle (set when this plan is chosen)"
        })
        .into_owned(),
        value: tr_power(if st.edit_draft.lock_on_idle {
            "Yes"
        } else {
            "No"
        })
        .into_owned(),
        editable: adv_active,
    });

    let mut btn_items = vec![
        TreeItem {
            key: "button",
            label: tr_power("Power button action (Plugged in)").into_owned(),
            value: tr_power(action_text(&st.buttons_draft.button)).into_owned(),
            editable: true,
        },
        TreeItem {
            key: "sleep_button",
            label: tr_power("Sleep button action (Plugged in)").into_owned(),
            value: tr_power(action_text(&st.buttons_draft.sleep_button)).into_owned(),
            editable: true,
        },
    ];
    if st.laptop {
        btn_items.push(TreeItem {
            key: "lid",
            label: tr_power("Lid close action (Plugged in)").into_owned(),
            value: tr_power(action_text(&st.buttons_draft.lid)).into_owned(),
            editable: true,
        });
        btn_items.push(TreeItem {
            key: "lid_battery",
            label: tr_power("Lid close action (On battery)").into_owned(),
            value: tr_power(action_text(&st.buttons_draft.lid_battery)).into_owned(),
            editable: true,
        });
    }

    let cooling_items = vec![
        TreeItem {
            key: "cooling_profile",
            label: tr_power("ACPI platform profile").into_owned(),
            value: st
                .cooling
                .platform_profile
                .current
                .as_deref()
                .map(|c| tr_power(c).into_owned())
                .unwrap_or_else(|| tr_power("Not exposed").into_owned()),
            editable: st.cooling.platform_profile.available && st.cooling.platform_profile.writable,
        },
        TreeItem {
            key: "fan_boost",
            label: tr_power("Verified hwmon fan boost").into_owned(),
            value: tr_power(
                st.settings
                    .get("fan_boost")
                    .and_then(Value::as_str)
                    .unwrap_or("auto"),
            )
            .into_owned(),
            editable: st.cooling.fan_boost_available,
        },
    ];

    let mut groups = vec![
        TreeGroup {
            id: "hard_disk",
            title: tr_power("Hard disk").into_owned(),
            items: hdd_items,
        },
        TreeGroup {
            id: "display",
            title: tr_power("Display").into_owned(),
            items: display_items,
        },
        TreeGroup {
            id: "sleep",
            title: tr_power("Sleep").into_owned(),
            items: sleep_items,
        },
        TreeGroup {
            id: "buttons",
            title: tr_power("Power buttons and lid").into_owned(),
            items: btn_items,
        },
        TreeGroup {
            id: "cooling",
            title: tr_power("Cooling and fan profile").into_owned(),
            items: cooling_items,
        },
    ];
    if st.laptop {
        groups.push(TreeGroup {
            id: "battery",
            title: tr_power("Battery").into_owned(),
            items: vec![
                TreeItem {
                    key: "saver_threshold",
                    label: tr_power("Battery saver auto-threshold").into_owned(),
                    value: if st.edit_draft.saver_threshold <= 0 {
                        tr_power("Never").into_owned()
                    } else {
                        format!("{}%", st.edit_draft.saver_threshold)
                    },
                    editable: true,
                },
                TreeItem {
                    key: "ac_battery_auto_profile",
                    label: tr_power("Auto-switch to 60 Hz on battery").into_owned(),
                    value: tr_power(if st.edit_draft.ac_battery_auto_profile {
                        "On"
                    } else {
                        "Off"
                    })
                    .into_owned(),
                    editable: true,
                },
            ],
        });
    }

    let tree_row_h = px(30.0, scale);
    let mut total_rows = 0i32;
    for g in &groups {
        total_rows += 1;
        if st.adv_expanded.contains(g.id) {
            total_rows += g.items.len() as i32;
        }
    }
    let tree_h = (total_rows * tree_row_h + px(12.0, scale)).max(px(260.0, scale));
    let tree_rect = Rect {
        x,
        y,
        w,
        h: tree_h,
    };

    draw_surface_card(surf, tree_rect, pal.card, pal.cp_rule, t1, pal, scale, clip_top, clip_bot);

    let (asc, desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (asc_v, desc_v, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let mut ty = tree_rect.y + px(6.0, scale);
    let inner_left = tree_rect.x + px(4.0, scale);
    let inner_row_w = tree_rect.w - px(8.0, scale);

    for g in &groups {
        let expanded = st.adv_expanded.contains(g.id);
        let gid = HitId::AdvToggleGroup(g.id.to_string());
        let gr = Rect {
            x: inner_left,
            y: ty,
            w: inner_row_w,
            h: tree_row_h,
        };
        if gr.y + gr.h >= clip_top && gr.y <= clip_bot {
            let g_rad = pal.radius(6, gr.w, gr.h, scale);
            let row_bg = if st.hover.as_ref() == Some(&gid) {
                pal.card_hover
            } else {
                pal.cp_side
            };
            fill_box(surf, gr.x, gr.y, gr.w, gr.h, g_rad, row_bg);
            let chev_x = gr.x + px(16.0, scale);
            icons::draw_glyph(
                surf,
                if expanded { GlyphKind::ChevronDown } else { GlyphKind::ChevronRight },
                chev_x as f32,
                (gr.y + gr.h / 2) as f32,
                9.5 * scale,
                pal.accent,
            );
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gr.x + px(30.0, scale),
                gr.y + (gr.h + asc - desc) / 2,
                gr.x + gr.w - px(80.0, scale),
                &g.title,
                12.0,
                scale,
                FontRole::UiBold,
                pal.cp_text,
            );
            let cnt = if crate::is_uk() {
                let n = g.items.len() as i64;
                let unit = crate::uk_plural(n, "пункт", "пункти", "пунктів");
                format!("{n} {unit}")
            } else if g.items.len() == 1 {
                crate::tr_tpl("1 item", "1 пункт").to_string()
            } else {
                crate::tr_tpl("{0} items", "{0} пунктів").replace("{0}", &g.items.len().to_string())
            };
            let cw = text.measure_width(&cnt, 10.5, scale, FontRole::UiRegular);
            text.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                gr.x + gr.w - px(12.0, scale) - cw,
                gr.y + (gr.h + asc_v - desc_v) / 2,
                gr.x + gr.w - px(8.0, scale),
                &cnt,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        }
        st.hits.push(HitZone {
            rect: gr,
            id: gid,
            cursor: CursorKind::Pointer,
            enabled: true,
        });
        ty += tree_row_h;

        if expanded {
            for item in &g.items {
                let iid = HitId::AdvPickSetting(item.key.to_string());
                let ir = Rect {
                    x: inner_left,
                    y: ty,
                    w: inner_row_w,
                    h: tree_row_h,
                };
                let selected = st.adv_selected.as_deref() == Some(item.key);
                let hovered = item.editable && st.hover.as_ref() == Some(&iid);
                if ir.y + ir.h >= clip_top && ir.y <= clip_bot {
                    let i_rad = pal.radius(6, ir.w, ir.h, scale);
                    if selected {
                        fill_box(surf, ir.x, ir.y, ir.w, ir.h, i_rad, pal.accent_soft);
                        let bx = ir.x + px(4.0, scale);
                        fill_box(surf, bx, ir.y + px(5.0, scale), px(3.0, scale).max(2), ir.h - px(10.0, scale), 0, pal.accent);
                    } else if hovered {
                        fill_box(surf, ir.x, ir.y, ir.w, ir.h, i_rad, pal.card_hover);
                    }

                    // Right-aligned value pill
                    let val_pad_x = px(10.0, scale);
                    let pill_h = px(22.0, scale);
                    let vw = (text.measure_width(&item.value, 11.0, scale, FontRole::UiBold) + val_pad_x * 2)
                        .min(ir.w / 2);
                    let vx = ir.x + ir.w - px(10.0, scale) - vw;
                    let vy = ir.y + (ir.h - pill_h) / 2;
                    let vrad = pal.pill_radius(vw, pill_h, scale);
                    let (vbg, vbdr, vfg) = if item.editable {
                        (pal.accent_soft, mix_rgb(pal.cp_rule, pal.accent, 0.35), pal.cp_link)
                    } else {
                        (pal.cp_side, pal.cp_rule, pal.cp_dim)
                    };
                    fill_box(surf, vx, vy, vw, pill_h, vrad, vbg);
                    stroke_box(surf, vx, vy, vw, pill_h, vrad, t1, vbdr);
                    let vshown = text.elide_right(&item.value, (vw - val_pad_x * 2).max(16), 11.0, scale, FontRole::UiBold);
                    let vtw = text.measure_width(&vshown, 11.0, scale, FontRole::UiBold);
                    text.draw_line_bgra(
                        surf.pixels_mut(),
                        bw,
                        bh,
                        vx + (vw - vtw) / 2,
                        vy + (pill_h + asc_v - desc_v) / 2,
                        vx + vw - val_pad_x + 2,
                        &vshown,
                        11.0,
                        scale,
                        FontRole::UiBold,
                        vfg,
                    );

                    // Left label elided clear of pill
                    let lx = ir.x + px(38.0, scale);
                    let max_lw = (vx - px(12.0, scale) - lx).max(40);
                    let lshown = text.elide_right(&item.label, max_lw, 12.0, scale, FontRole::UiRegular);
                    text.draw_line_bgra(
                        surf.pixels_mut(),
                        bw,
                        bh,
                        lx,
                        ir.y + (ir.h + asc - desc) / 2,
                        vx - px(8.0, scale),
                        &lshown,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        if item.editable { pal.cp_text } else { pal.cp_dim },
                    );
                }
                st.hits.push(HitZone {
                    rect: ir,
                    id: iid,
                    cursor: if item.editable {
                        CursorKind::Pointer
                    } else {
                        CursorKind::Arrow
                    },
                    enabled: item.editable,
                });
                ty += tree_row_h;
            }
        }
    }

    y += tree_h + px(14.0, scale);

    if let Some(ref err) = st.result_error {
        let err_tr = tr_error_text(err);
        let (_, eh) = draw_wrapped(surf, text, x, y, w, &err_tr, 12.0, scale, FontRole::UiRegular, pal.cp_warn, false, clip_top, clip_bot);
        y += eh + px(10.0, scale);
    }

    // Bottom button row: [Restore plan defaults] ... [OK] [Cancel] [Apply]
    let btn_h = px(32.0, scale);
    let gap = px(8.0, scale);
    let rest_lbl = tr_power("Restore plan defaults");
    let ok_lbl = tr_power("OK");
    let cancel_lbl = tr_power("Cancel");
    let apply_lbl = tr_power("Apply");
    let rest_w = (text.measure_width(&rest_lbl, 12.0, scale, FontRole::UiRegular) + px(26.0, scale))
        .max(px(160.0, scale))
        .min(w);
    let ok_w = (text.measure_width(&ok_lbl, 12.0, scale, FontRole::UiBold) + px(28.0, scale))
        .max(px(82.0, scale));
    let cancel_w = (text.measure_width(&cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(28.0, scale))
        .max(px(82.0, scale));
    let apply_w = (text.measure_width(&apply_lbl, 12.0, scale, FontRole::UiRegular) + px(28.0, scale))
        .max(px(82.0, scale));
    let right_group_w = ok_w + gap + cancel_w + gap + apply_w;

    draw_button(st, surf, text, Rect { x, y, w: rest_w, h: btn_h }, &rest_lbl, HitId::AdvRestoreDefaults, false, true, scale, clip_top, clip_bot);
    let btn_y = if rest_w + gap * 2 + right_group_w <= w {
        y
    } else {
        y + btn_h + gap
    };
    let apply_x = x + w - apply_w;
    let cancel_x = apply_x - gap - cancel_w;
    let ok_x = cancel_x - gap - ok_w;
    draw_button(st, surf, text, Rect { x: ok_x, y: btn_y, w: ok_w, h: btn_h }, &ok_lbl, HitId::AdvOkBtn, true, true, scale, clip_top, clip_bot);
    draw_button(st, surf, text, Rect { x: cancel_x, y: btn_y, w: cancel_w, h: btn_h }, &cancel_lbl, HitId::AdvCancelBtn, false, true, scale, clip_top, clip_bot);
    draw_button(st, surf, text, Rect { x: apply_x, y: btn_y, w: apply_w, h: btn_h }, &apply_lbl, HitId::AdvApplyBtn, false, true, scale, clip_top, clip_bot);

    btn_y + btn_h + px(8.0, scale)
}

#[allow(clippy::too_many_arguments)]
fn render_save_row(
    st: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    clip_top: i32,
    clip_bot: i32,
) -> i32 {
    let mut cy = y + px(18.0, scale);
    if let Some(ref err) = st.result_error {
        let err_tr = tr_error_text(err);
        let (_, eh) = draw_wrapped(surf, text, x, cy, w, &err_tr, 12.0, scale, FontRole::UiRegular, st.pal.cp_warn, false, clip_top, clip_bot);
        cy += eh + px(10.0, scale);
    }
    let btn_h = px(32.0, scale);
    let gap = px(10.0, scale);
    let save_lbl = tr_power("Save changes");
    let cancel_lbl = tr_power("Cancel");
    let cancel_w = (text.measure_width(&cancel_lbl, 12.0, scale, FontRole::UiRegular) + px(28.0, scale))
        .max(px(94.0, scale));
    let save_w = (text.measure_width(&save_lbl, 12.0, scale, FontRole::UiBold) + px(28.0, scale))
        .max(px(120.0, scale));
    let cancel_x = x + w - cancel_w;
    let save_x = cancel_x - gap - save_w;

    draw_button(
        st,
        surf,
        text,
        Rect {
            x: save_x,
            y: cy,
            w: save_w,
            h: btn_h,
        },
        &save_lbl,
        HitId::SaveBtn,
        true,
        true,
        scale,
        clip_top,
        clip_bot,
    );
    draw_button(
        st,
        surf,
        text,
        Rect {
            x: cancel_x,
            y: cy,
            w: cancel_w,
            h: btn_h,
        },
        &cancel_lbl,
        HitId::CancelBtn,
        false,
        true,
        scale,
        clip_top,
        clip_bot,
    );
    cy + btn_h - y
}

fn method_label(m: &str) -> &'static str {
    if m == "brightness" {
        "Brightness to 0 (the local screen-off program; keeps the display link up, a key press turns it on)"
    } else {
        "Signal off (DPMS)"
    }
}

fn vendor_mode_label(m: &str) -> &'static str {
    match m {
        "normal" => "Normal",
        "silent" => "Low / Silent",
        "performance" => "High / Performance",
        "no-noise" => "No Noise",
        _ => "Auto (follow power plan)",
    }
}

// ------------------------------------------------------------------ Interactive window loop

fn window_root_origin(conn: &RustConnection, root: u32, win: u32) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

#[allow(clippy::too_many_arguments)]
fn show_dropdown(
    conn: &RustConnection,
    screen_num: usize,
    root: u32,
    win: u32,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    anchor: Rect,
    items: &[MenuItem],
    scale: f32,
    light: bool,
    on_expose: &mut dyn FnMut(),
) -> Option<String> {
    let (ox, oy) = window_root_origin(conn, root, win);
    show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        items,
        ox + anchor.x,
        oy + anchor.y + anchor.h,
        scale,
        None,
        Some(light),
        Some(on_expose),
    )
}

const READ_ONLY_TEXT: &str =
    "Read-only: Power Options was opened from an automation session, so nothing was changed.";

fn time_menu_items(current: i64) -> Vec<MenuItem> {
    power::time_items(Some(current))
        .into_iter()
        .map(|(v, _label)| {
            MenuItem::action(v.to_string(), tr_time_text(v)).with_mark(if v == current {
                MenuMark::Radio
            } else {
                MenuMark::None
            })
        })
        .collect()
}

fn action_menu_items(allowed: &[&str], current: &str) -> Vec<MenuItem> {
    allowed
        .iter()
        .copied()
        .filter(|a| power::possible(a))
        .map(|a| {
            MenuItem::action(a, tr_power(action_text(a))).with_mark(if a == current {
                MenuMark::Radio
            } else {
                MenuMark::None
            })
        })
        .collect()
}

pub fn run_ui(opts: UiOpts) -> i32 {
    let _ = i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();

    let ui_sock = power::ui_socket_path();
    let _ui_lock = if !opts.standalone && opts.shot.is_none() {
        if ui_sock.exists()
            && matches!(
                ipc::ask(
                    &ui_sock,
                    &format!("PAGE {}", opts.page.as_str()),
                    Duration::from_secs(2),
                ),
                ipc::AskResult::Reply(_)
            )
        {
            return 0;
        }
        match InstanceLock::acquire_app(UI_APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let r = ipc::ask(
                    &ui_sock,
                    &format!("PAGE {}", opts.page.as_str()),
                    Duration::from_secs(3),
                );
                return if matches!(r, ipc::AskResult::Reply(_)) {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("nfua-power: cannot open X11 display");
        return 1;
    };
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let def_w = (960.0 * scale).round() as u32;
    let def_h = (580.0 * scale).round() as u32;
    let min_w = (600.0 * scale).round() as u32;
    let min_h = (420.0 * scale).round() as u32;

    let geom_store = WindowGeomStore::from_path(power::config_dir().join("windows.json"));
    let saved = if opts.shot.is_none() {
        geom_store.load("main", scale)
    } else {
        None
    };
    let screen = &conn.setup().roots[screen_num];
    let (init_x, init_y, init_w, init_h) = if let Some(g) = saved {
        window_geom::clamp_client_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h)
    } else {
        let cx = ((screen.width_in_pixels as i32 - def_w as i32) / 2).max(0);
        let cy = ((screen.height_in_pixels as i32 - def_h as i32) / 2).max(0);
        window_geom::clamp_client_to_workarea(&conn, screen_num, cx, cy, def_w, def_h, min_w, min_h)
    };

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        init_x,
        init_y,
        init_w,
        init_h,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) else {
        eprintln!("nfua-power: failed to create X11 window");
        return 1;
    };

    let mut st = AppState::new(&opts);
    window_geom::set_window_title(&conn, win.window, &tr_power(st.page.title()));
    window_geom::set_wm_class(&conn, win.window, "nfua-power", "nfua-power");

    let mut icon_loader = IconLoader::new();
    icons::set_window_icon(&conn, win.window, &mut icon_loader);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("nfua-power: FreeType text engine unavailable");
            return 1;
        }
    };
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, init_w, init_h);

    // Pre-map paint (zero flash!)
    render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);

    if let Some(ref shot_path) = opts.shot {
        if let Some(parent) = shot_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let rc = match surf.save_png(shot_path) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("nfua-power --shot failed: {e}");
                1
            }
        };
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return rc;
    }

    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);

    let mut server = if !opts.standalone {
        LineServer::bind(&ui_sock).ok().flatten()
    } else {
        None
    };

    let mut clipboard = ClipboardManager::new(&conn).ok();
    let keys = PhysicalKeys::from_connection(&conn);
    // Typed text follows the active layout (group bits), so Ukrainian letters reach the search box.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut tkeys = SearchKeys::from_connection(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut theme_cache = ThemeCache::new();
    let mut style_watch = StyleWatch::new("power");
    // Shell theme / font changes arrive through inotify, so an idle window sleeps in poll(2)
    // with no timeout (0 wakeups) instead of stat-polling the files four times a second.
    let mut theme_watch = FileWatcher::new(&[
        shell_theme::theme_file(),
        shell_theme::fonts_file(),
        i18n::locale_file(),
    ])
    .ok();
    let mut theme_poll_due = theme_watch.is_none();
    // SIGTERM / SIGINT / SIGHUP leave the loop, so geometry is saved and the socket removed.
    let term = crate::daemon::TermSignals::install().ok();
    let mut running = true;
    // A menu-bar menu the user moved to with the pointer / arrow keys: reopened on the next
    // pass so the menu bar is repainted with the new title highlighted first.
    let mut pending_menu: Option<usize> = None;
    // A left-button release only counts as a click when its press also reached this window.
    // Popup menus pick their item on the press and close, so the matching release would land
    // here and click whatever lies under the picked item (e.g. collapse a tree group).
    let mut clicks = ClickTracker::default();

    while running {
        let mut dirty = false;
        let mut title_changed = false;

        // Check shell theme/font/ui_style/locale live updates
        if theme_poll_due {
            let prev_locale = i18n::current_locale();
            let locale_changed = i18n::reload_active_locale() != prev_locale;
            let theme_changed = theme_cache.refresh();
            let style_changed = style_watch.poll().needs_repaint();
            if locale_changed {
                dirty = true;
                title_changed = true;
            }
            if theme_changed || style_changed {
                text.reload_smoothing();
                st.pal = Palette::resolve_with_style(
                    &st.theme_pin,
                    st.theme_override,
                    st.style_override,
                );
                dirty = true;
            }
        }

        // Handle UI IPC socket commands
        if let Some(ref mut srv) = server {
            srv.poll_once(|line, _pid| {
                if line == "PING" {
                    return None;
                }
                if line == "QUIT" {
                    running = false;
                    return Some("OK".into());
                }
                if line == "STATE" {
                    return Some(st.state_json().to_string());
                }
                if let Some(rest) = line.strip_prefix("PAGE") {
                    let arg = rest.trim();
                    if let Some(p) = Page::from_str(arg) {
                        st.navigate(p, true);
                        title_changed = true;
                        dirty = true;
                    }
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    return Some("OK".into());
                }
                Some("ERR unknown command".into())
            });
        }

        // Drain X11 events (coalesce MotionNotify to eliminate redundant repaints)
        let mut last_motion: Option<(i32, i32)> = None;
        let mut pending_click: Option<(i32, i32)> = None;
        // Hit zones move under a still pointer after a scroll, a click or a closed popup.
        let mut rehover = false;

        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // X server gone: poll(2) would report POLLHUP at once forever (a busy spin).
                    eprintln!("nfua-power: X connection lost: {e}");
                    running = false;
                    break;
                }
            };
            match ev {
                Event::Expose(_) => dirty = true,
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.data.as_data32()[0] == win.wm_delete_window {
                        running = false;
                    }
                }
                Event::SelectionRequest(req) => {
                    if let Some(ref cb) = clipboard {
                        cb.handle_selection_request(&conn, &req);
                    }
                }
                Event::SelectionClear(ev) => {
                    if let Some(ref mut cb) = clipboard {
                        cb.handle_selection_clear(&ev);
                    }
                }
                Event::MappingNotify(m) if m.request != Mapping::POINTER => {
                    tkeys = SearchKeys::from_connection(&conn);
                }
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    tkeys = SearchKeys::from_connection(&conn);
                }
                Event::LeaveNotify(_) => {
                    let mut changed = false;
                    if st.hover.is_some() {
                        st.hover = None;
                        cursors.set(&conn, win.window, CursorKind::Arrow);
                        changed = true;
                    }
                    if st.sb_drag.is_none() && st.sb_hover {
                        st.sb_hover = false;
                        changed = true;
                    }
                    if changed {
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) => {
                    let mx = m.event_x as i32;
                    let my = m.event_y as i32;
                    if let (Some(grab), Some(sb)) = (st.sb_drag, st.body_sb) {
                        let ns = sb.drag_scroll(my, grab);
                        if ns != st.scroll_y {
                            st.scroll_y = ns;
                            dirty = true;
                        }
                    } else {
                        last_motion = Some((mx, my));
                    }
                }
                Event::ButtonPress(bp) => {
                    if bp.detail == 1 {
                        clicks.press();
                        if let Some(sb) = st.body_sb {
                            if let Some((grab, jump)) =
                                sb.on_press(bp.event_x as i32, bp.event_y as i32)
                            {
                                st.sb_drag = Some(grab);
                                st.sb_hover = true;
                                if let Some(ns) = jump {
                                    st.scroll_y = ns;
                                }
                                dirty = true;
                            }
                        }
                    } else if bp.detail == 4 || bp.detail == 5 {
                        let step = px(48.0, scale);
                        let max_s = (st.content_h - st.viewport_h).max(0);
                        if bp.detail == 4 {
                            st.scroll_y = (st.scroll_y - step).max(0);
                        } else {
                            st.scroll_y = (st.scroll_y + step).min(max_s);
                        }
                        dirty = true;
                        rehover = true;
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let is_click = clicks.release();
                    if st.sb_drag.take().is_some() {
                        let mx = br.event_x as i32;
                        let my = br.event_y as i32;
                        st.sb_hover = st.body_sb.is_some_and(|sb| sb.hit_track(mx, my));
                        dirty = true;
                    } else if is_click {
                        pending_click = Some((br.event_x as i32, br.event_y as i32));
                    }
                }
                Event::KeyPress(kp) => {
                    let alt = kp.state.contains(KeyButMask::MOD1);
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    if keys.is_keycode(kp.detail, 0xffc2) {
                        // F5
                        st.refresh();
                        dirty = true;
                    } else if alt && keys.is_keycode(kp.detail, shm_surface::XK_LEFT) {
                        st.go_back();
                        title_changed = true;
                        dirty = true;
                    } else if alt && keys.is_keycode(kp.detail, shm_surface::XK_RIGHT) {
                        st.go_forward();
                        title_changed = true;
                        dirty = true;
                    } else if ctrl && keys.is_keycode(kp.detail, b'c' as u32) {
                        if let Some(ref mut cb) = clipboard {
                            cb.set_text(&conn, win.window, st.address_string());
                        }
                    } else if keys.is_keycode(kp.detail, shm_surface::XK_ESCAPE) {
                        if st.search_focused {
                            st.search_focused = false;
                            dirty = true;
                        } else if st.page != Page::Plans {
                            st.navigate(Page::Plans, true);
                            title_changed = true;
                            dirty = true;
                        }
                    } else if st.search_focused {
                        if keys.is_keycode(kp.detail, shm_surface::XK_RETURN) {
                            st.launch_cmd(&["nfua-settings", "--control", "all"]);
                        } else if keys.is_keycode(kp.detail, 0xff08) {
                            // Backspace
                            st.search_text.pop();
                            dirty = true;
                        } else if let Some(ch) = search_char(&tkeys, kp.detail, u16::from(kp.state)) {
                            if push_search_char(&mut st.search_text, ch) {
                                dirty = true;
                            }
                        }
                    } else if keys.is_keycode(kp.detail, 0xff08) {
                        // Backspace outside search -> Up
                        st.go_up();
                        title_changed = true;
                        dirty = true;
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = last_motion {
            let next_sb_hover = st.body_sb.is_some_and(|sb| sb.hit_track(mx, my));
            if next_sb_hover != st.sb_hover {
                st.sb_hover = next_sb_hover;
                dirty = true;
            }
            let (next_hover, next_cursor) = if next_sb_hover {
                (None, CursorKind::Arrow)
            } else {
                hover_at(&st.hits, mx, my)
            };
            cursors.set(&conn, win.window, next_cursor);
            if next_hover != st.hover {
                st.hover = next_hover;
                dirty = true;
            }
        }

        let menu_hit = pending_menu
            .take()
            .and_then(|idx| st.hits.iter().find(|h| h.id == HitId::Menu(idx)).cloned());
        if menu_hit.is_some() || pending_click.is_some() {
            let hit = menu_hit.or_else(|| {
                let (cx, cy) = pending_click?;
                st.hits.iter().rev().find(|h| h.rect.contains(cx, cy)).cloned()
            });
            rehover = true;
            if let Some(HitId::Menu(idx)) = hit.as_ref().filter(|h| h.enabled).map(|h| &h.id) {
                // Show the opened menu's title highlighted while its popup is up.
                st.hover = Some(HitId::Menu(*idx));
                render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);
                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                dirty = true;
            }
            let was_search = st.search_focused;
            st.search_focused = matches!(hit.as_ref().map(|h| &h.id), Some(HitId::Search));
            if was_search != st.search_focused {
                dirty = true;
            }

            if let Some(hz) = hit {
                if hz.enabled {
                    let mut present_host = || {
                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                    };
                    match hz.id {
                        HitId::Back => {
                            st.go_back();
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Forward => {
                            st.go_forward();
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Up => {
                            st.go_up();
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Refresh => {
                            st.refresh();
                            dirty = true;
                        }
                        HitId::Recent => {
                            let items: Vec<MenuItem> = st
                                .history
                                .iter()
                                .rev()
                                .take(10)
                                .enumerate()
                                .map(|(i, p)| {
                                    MenuItem::action(
                                        format!("{i}:{}", p.as_str()),
                                        tr_power(p.title()),
                                    )
                                })
                                .collect();
                            if let Some(picked) = show_dropdown(
                                &conn,
                                screen_num,
                                win.root,
                                win.window,
                                &mut text,
                                &mut icon_loader,
                                hz.rect,
                                &items,
                                scale,
                                st.pal.light,
                                &mut present_host,
                            ) {
                                if let Some((_, pstr)) = picked.split_once(':') {
                                    if let Some(p) = Page::from_str(pstr) {
                                        st.navigate(p, true);
                                        title_changed = true;
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        HitId::Crumb(idx) => {
                            if let Some((_, target)) = st.crumb_targets.get(idx).cloned() {
                                match target {
                                    CrumbTarget::Page(p) => {
                                        st.navigate(p, true);
                                        title_changed = true;
                                        dirty = true;
                                    }
                                    CrumbTarget::Cmd(argv) => {
                                        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                                        st.launch_cmd(&refs);
                                    }
                                }
                            }
                        }
                        HitId::Menu(menu_idx) => {
                            let (ox, oy) = window_root_origin(&conn, win.root, win.window);
                            let root_rects: Vec<(i32, i32, i32, i32)> = st
                                .menubar_rects
                                .iter()
                                .map(|r| (ox + r.x, oy + r.y, r.w, r.h))
                                .collect();
                            let items = build_menubar_items(menu_idx, &st.theme_pin);
                            if let Some(&(rx, ry, _, rh)) = root_rects.get(menu_idx) {
                                match show_menubar_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icon_loader,
                                    &items,
                                    rx,
                                    ry + rh,
                                    scale,
                                    None,
                                    Some(st.pal.light),
                                    Some(&mut present_host),
                                    &root_rects,
                                    menu_idx,
                                ) {
                                    MenuOutcome::SwitchMenu(next_idx) => {
                                        // Reopen on the next pass, after the menu bar shows
                                        // the new title highlighted.
                                        pending_menu = Some(next_idx);
                                    }
                                    MenuOutcome::Picked(action) => {
                                        match action.as_str() {
                                            "close" => running = false,
                                            "copy_addr" => {
                                                if let Some(ref mut cb) = clipboard {
                                                    cb.set_text(&conn, win.window, st.address_string());
                                                }
                                            }
                                            "refresh" => {
                                                st.refresh();
                                                dirty = true;
                                            }
                                            "theme_follow" => {
                                                st.set_theme("follow");
                                                dirty = true;
                                            }
                                            "theme_dark" => {
                                                st.set_theme("dark");
                                                dirty = true;
                                            }
                                            "theme_light" => {
                                                st.set_theme("light");
                                                dirty = true;
                                            }
                                            "cp_home" => {
                                                st.launch_cmd(&["nfua-settings", "--control", "home"]);
                                            }
                                            "shortcuts" => {
                                                let title = tr_power("Power Options — Keyboard Shortcuts");
                                                let nav = tr_power("Navigation");
                                                let s_back = tr_power("Back");
                                                let s_fwd = tr_power("Forward");
                                                let s_up = tr_power("Up one level");
                                                let s_ref = tr_power("Refresh power plans & status");
                                                let s_cpy = tr_power("Copy Control Panel address");
                                                let s_ret = tr_power("Return to Power Options");
                                                dialogs::show_shortcuts_dialog(
                                                    &conn,
                                                    screen_num,
                                                    win.window,
                                                    &mut text,
                                                    scale,
                                                    st.pal.light,
                                                    &title,
                                                    &[(
                                                        nav.as_ref(),
                                                        &[
                                                            ("Alt+Left", s_back.as_ref()),
                                                            ("Alt+Right", s_fwd.as_ref()),
                                                            ("Backspace", s_up.as_ref()),
                                                            ("F5", s_ref.as_ref()),
                                                            ("Ctrl+C", s_cpy.as_ref()),
                                                            ("Esc", s_ret.as_ref()),
                                                        ],
                                                    )],
                                                    &mut present_host,
                                                );
                                                dirty = true;
                                            }
                                            "about" => {
                                                let app_name = tr_power("Power Options");
                                                let summary = tr_power("Control Panel Power Options and native logind power-button handler for NFUA OS.");
                                                let b0 = tr_power("Manages power plans, per-plan display & sleep timeouts, and wakeup password protection.");
                                                let b1 = tr_power("Holds logind key/lid block inhibitors with zero-poll XInput2 + XSync handling.");
                                                let b2 = tr_power("Supports desktop & laptop AC/Battery profiles, Battery saver, and 3-tier cooling.");
                                                let sh_nav = tr_power("Navigate history");
                                                let sh_ref = tr_power("Refresh");
                                                let sh_ret = tr_power("Return to Power Options");
                                                dialogs::show_about_dialog(
                                                    &conn,
                                                    screen_num,
                                                    win.window,
                                                    &mut text,
                                                    scale,
                                                    st.pal.light,
                                                    &AboutInfo {
                                                        app_name: app_name.as_ref(),
                                                        version: env!("CARGO_PKG_VERSION"),
                                                        summary: summary.as_ref(),
                                                        bullets: &[b0.as_ref(), b1.as_ref(), b2.as_ref()],
                                                        shortcuts: &[
                                                            ("Alt+Left / Alt+Right", sh_nav.as_ref()),
                                                            ("F5", sh_ref.as_ref()),
                                                            ("Esc", sh_ret.as_ref()),
                                                        ],
                                                        footer: "NFUA OS",
                                                    },
                                                    &mut present_host,
                                                );
                                                dirty = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                    MenuOutcome::Closed => {}
                                }
                            }
                        }
                        HitId::NavTab(pg) => {
                            if st.page != pg {
                                st.navigate(pg, true);
                                title_changed = true;
                                dirty = true;
                            }
                        }
                        HitId::SideHome => st.launch_cmd(&["nfua-settings", "--control", "home"]),
                        HitId::SideButtons => {
                            st.navigate(Page::Buttons, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::SideDisplay => {
                            st.editing_plan = None;
                            st.navigate(Page::Edit, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::SideSound => st.launch_cmd(&["nfua-sound"]),
                        HitId::PlanRadio(name) => {
                            st.choose_plan(&name);
                            dirty = true;
                        }
                        HitId::PlanEdit(name) => {
                            st.editing_plan = Some(name);
                            st.navigate(Page::Edit, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::QuickDisplayCombo
                        | HitId::QuickDisplayBatteryCombo
                        | HitId::QuickSleepCombo
                        | HitId::QuickSleepBatteryCombo => {
                            let (key, fallback_fn): (&str, fn(&power::PlanDefaults) -> i64) = match hz.id {
                                HitId::QuickDisplayCombo => ("display_off", |d| d.display_off),
                                HitId::QuickDisplayBatteryCombo => ("display_off_battery", |d| d.display_off_battery),
                                HitId::QuickSleepCombo => ("sleep_after", |d| d.sleep_after),
                                _ => ("sleep_after_battery", |d| d.sleep_after_battery),
                            };
                            let active = st.plans.active.as_deref().unwrap_or("balanced");
                            let pt = power::timeouts_for_plan(Some(active), None);
                            let cur = pt
                                .get(key)
                                .and_then(Value::as_i64)
                                .unwrap_or_else(|| fallback_fn(&power::plan_defaults(active)));
                            let items = time_menu_items(cur);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.save_quick_timeout(key, v);
                                    dirty = true;
                                }
                            }
                        }
                        HitId::QuickPowerCombo
                        | HitId::QuickPowerBatteryCombo
                        | HitId::QuickLidCombo
                        | HitId::QuickLidBatteryCombo => {
                            let (key, allowed, def_val) = match hz.id {
                                HitId::QuickPowerCombo => ("button", ACTIONS, "ask"),
                                HitId::QuickPowerBatteryCombo => ("button_battery", ACTIONS, "ask"),
                                HitId::QuickLidCombo => ("lid", LID_ACTIONS, "sleep"),
                                _ => ("lid_battery", LID_ACTIONS, "sleep"),
                            };
                            let cur = st
                                .settings
                                .get(key)
                                .and_then(Value::as_str)
                                .unwrap_or(def_val);
                            let items = action_menu_items(allowed, cur);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.save_quick_setting(key, json!(p));
                                dirty = true;
                            }
                        }
                        HitId::FanBoostCheck if st.refuse_write() => dirty = true,
                        HitId::FanBoostCheck => {
                            let fb_mode = st
                                .settings
                                .get("fan_boost")
                                .and_then(Value::as_str)
                                .unwrap_or("auto");
                            let cur = fb_mode == "on" || (fb_mode != "off" && st.cooling.fan_boost_active);
                            let next = !cur;
                            let mut vals = Map::new();
                            vals.insert("fan_boost".into(), json!(if next { "on" } else { "off" }));
                            let (ok, text_res) = power::send_settings(&vals);
                            if ok && text_res.contains("not running") && !cooling::in_automation() {
                                cooling::set_hwmon_fan_boost(next, None);
                            }
                            st.refresh();
                            dirty = true;
                        }
                        HitId::VendorFanCombo if st.refuse_write() => dirty = true,
                        HitId::VendorFanCombo => {
                            let cur = st
                                .settings
                                .get("vendor_fan_mode")
                                .and_then(Value::as_str)
                                .unwrap_or("auto");
                            let items: Vec<MenuItem> = [
                                ("auto", "Auto (follow power plan)"),
                                ("normal", "Normal"),
                                ("silent", "Low / Silent"),
                                ("performance", "High / Performance"),
                                ("no-noise", "No Noise"),
                            ]
                            .iter()
                            .map(|(k, l)| {
                                MenuItem::action(*k, tr_power(l)).with_mark(if *k == cur {
                                    MenuMark::Radio
                                } else {
                                    MenuMark::None
                                })
                            })
                            .collect();
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                let mut vals = Map::new();
                                vals.insert("vendor_fan_mode".into(), json!(p));
                                let (ok, text_res) = power::send_settings(&vals);
                                if ok && text_res.contains("not running") && !cooling::in_automation() {
                                    let target = if p == "auto" {
                                        let plan = st.plans.active.as_deref().unwrap_or("balanced");
                                        cooling::plan_to_lg_fan_mode(plan).map(|n| n.to_string())
                                    } else {
                                        Some(p.clone())
                                    };
                                    if let Some(tv) = target {
                                        let (vok, vdetail) = cooling::set_vendor_fan_mode(&tv, None);
                                        if !vok {
                                            st.result_error = Some(vdetail);
                                        }
                                    }
                                } else if !ok {
                                    st.result_error = Some(text_res);
                                }
                                st.refresh();
                                dirty = true;
                            }
                        }
                        HitId::EditDisplayCombo => {
                            let items = time_menu_items(st.edit_draft.display_off);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.display_off = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditSleepCombo => {
                            let items = time_menu_items(st.edit_draft.sleep_after);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.sleep_after = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditDisplayBatteryCombo => {
                            let items = time_menu_items(st.edit_draft.display_off_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.display_off_battery = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditSleepBatteryCombo => {
                            let items = time_menu_items(st.edit_draft.sleep_after_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.sleep_after_battery = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditMethodCombo => {
                            let items = vec![
                                MenuItem::action("dpms", tr_power(method_label("dpms"))).with_mark(
                                    if st.edit_draft.display_method == "dpms" {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                                MenuItem::action("brightness", tr_power(method_label("brightness"))).with_mark(
                                    if st.edit_draft.display_method == "brightness" {
                                        MenuMark::Radio
                                    } else {
                                        MenuMark::None
                                    },
                                ),
                            ];
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.edit_draft.display_method = p;
                                dirty = true;
                            }
                        }
                        HitId::EditSaverCombo => {
                            let mut levels: Vec<i64> = SAVER_LEVELS.iter().copied().filter(|&v| v > 0).collect();
                            if st.edit_draft.saver_threshold > 0 && !levels.contains(&st.edit_draft.saver_threshold) {
                                levels.push(st.edit_draft.saver_threshold);
                                levels.sort_unstable();
                            }
                            levels.push(0);
                            let items: Vec<MenuItem> = levels
                                .into_iter()
                                .map(|v| {
                                    let lbl = if v == 0 {
                                        tr_power("Never").into_owned()
                                    } else {
                                        format!("{v}%")
                                    };
                                    MenuItem::action(v.to_string(), lbl).with_mark(
                                        if v == st.edit_draft.saver_threshold {
                                            MenuMark::Radio
                                        } else {
                                            MenuMark::None
                                        },
                                    )
                                })
                                .collect();
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                if let Ok(v) = p.parse::<i64>() {
                                    st.edit_draft.saver_threshold = v;
                                    dirty = true;
                                }
                            }
                        }
                        HitId::EditAutoProfileCheck => {
                            st.edit_draft.ac_battery_auto_profile = !st.edit_draft.ac_battery_auto_profile;
                            dirty = true;
                        }
                        HitId::EditRestoreDefaults => {
                            st.restore_edit_defaults();
                            dirty = true;
                        }
                        HitId::EditOpenAdvanced => {
                            st.navigate(Page::Advanced, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::BtnPowerCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.button);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.button = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnSleepCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.sleep_button);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.sleep_button = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnPowerBatteryCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.button_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.button_battery = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnSleepBatteryCombo => {
                            let items = action_menu_items(ACTIONS, &st.buttons_draft.sleep_button_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.sleep_button_battery = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnLidCombo => {
                            let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.lid = p;
                                dirty = true;
                            }
                        }
                        HitId::BtnLidBatteryCombo => {
                            let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid_battery);
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.buttons_draft.lid_battery = p;
                                dirty = true;
                            }
                        }
                        HitId::PwRadio(v) => {
                            st.buttons_draft.wakeup_password = v;
                            dirty = true;
                        }
                        HitId::SaveBtn => {
                            match st.page {
                                Page::Edit => st.save_edit(true),
                                Page::Buttons => st.save_buttons(),
                                _ => {}
                            }
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::CancelBtn | HitId::AdvCancelBtn => {
                            st.navigate(Page::Plans, true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::AdvPlanCombo => {
                            let items: Vec<MenuItem> = PLANS
                                .iter()
                                .map(|&p| {
                                    let suf = if st.plans.active.as_deref() == Some(p) {
                                        tr_power(" [Active]")
                                    } else {
                                        Cow::Borrowed("")
                                    };
                                    MenuItem::action(p, format!("{}{suf}", tr_plan_text(p))).with_mark(
                                        if p == st.adv_plan {
                                            MenuMark::Radio
                                        } else {
                                            MenuMark::None
                                        },
                                    )
                                })
                                .collect();
                            if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, hz.rect, &items, scale, st.pal.light, &mut present_host) {
                                st.editing_plan = Some(p);
                                st.reload_drafts();
                                dirty = true;
                            }
                        }
                        HitId::AdvToggleGroup(gid) => {
                            if st.adv_expanded.contains(&gid) {
                                st.adv_expanded.remove(&gid);
                            } else {
                                st.adv_expanded.insert(gid);
                            }
                            dirty = true;
                        }
                        HitId::AdvPickSetting(key) => {
                            st.adv_selected = Some(key.clone());
                            let anchor = Rect {
                                x: hz.rect.x + px(220.0, scale),
                                y: hz.rect.y,
                                w: px(160.0, scale),
                                h: hz.rect.h,
                            };
                            match key.as_str() {
                                "display_off" => {
                                    let items = time_menu_items(st.edit_draft.display_off);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.display_off = v;
                                        }
                                    }
                                }
                                "display_off_battery" => {
                                    let items = time_menu_items(st.edit_draft.display_off_battery);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.display_off_battery = v;
                                        }
                                    }
                                }
                                "sleep_after" => {
                                    let items = time_menu_items(st.edit_draft.sleep_after);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.sleep_after = v;
                                        }
                                    }
                                }
                                "sleep_after_battery" => {
                                    let items = time_menu_items(st.edit_draft.sleep_after_battery);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.sleep_after_battery = v;
                                        }
                                    }
                                }
                                "wakeup_password" => {
                                    st.buttons_draft.wakeup_password = !st.buttons_draft.wakeup_password;
                                }
                                "lock_on_idle" => {
                                    st.edit_draft.lock_on_idle = !st.edit_draft.lock_on_idle;
                                }
                                "hdd_spindown" => {
                                    let items = time_menu_items(st.edit_draft.hdd_spindown);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.hdd_spindown = v;
                                        }
                                    }
                                }
                                "button" => {
                                    let items = action_menu_items(ACTIONS, &st.buttons_draft.button);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.button = p;
                                    }
                                }
                                "sleep_button" => {
                                    let items = action_menu_items(ACTIONS, &st.buttons_draft.sleep_button);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.sleep_button = p;
                                    }
                                }
                                "lid" => {
                                    let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.lid = p;
                                    }
                                }
                                "lid_battery" => {
                                    let items = action_menu_items(LID_ACTIONS, &st.buttons_draft.lid_battery);
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.buttons_draft.lid_battery = p;
                                    }
                                }
                                "ac_battery_auto_profile" => {
                                    st.edit_draft.ac_battery_auto_profile = !st.edit_draft.ac_battery_auto_profile;
                                }
                                "display_method" => {
                                    let items = vec![
                                        MenuItem::action("dpms", tr_power("Signal off (DPMS)")).with_mark(
                                            if st.edit_draft.display_method == "dpms" {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            },
                                        ),
                                        MenuItem::action("brightness", tr_power("Brightness to 0")).with_mark(
                                            if st.edit_draft.display_method == "brightness" {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            },
                                        ),
                                    ];
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        st.edit_draft.display_method = p;
                                    }
                                }
                                "saver_threshold" => {
                                    let mut levels: Vec<i64> = SAVER_LEVELS.iter().copied().filter(|&v| v > 0).collect();
                                    levels.push(0);
                                    let items: Vec<MenuItem> = levels
                                        .into_iter()
                                        .map(|v| {
                                            let lbl = if v == 0 {
                                                tr_power("Never").into_owned()
                                            } else {
                                                format!("{v}%")
                                            };
                                            MenuItem::action(v.to_string(), lbl).with_mark(
                                                if v == st.edit_draft.saver_threshold {
                                                    MenuMark::Radio
                                                } else {
                                                    MenuMark::None
                                                },
                                            )
                                        })
                                        .collect();
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host) {
                                        if let Ok(v) = p.parse::<i64>() {
                                            st.edit_draft.saver_threshold = v;
                                        }
                                    }
                                }
                                "cooling_profile" => {
                                    let cur = st.cooling.platform_profile.current.as_deref().unwrap_or("");
                                    let items: Vec<MenuItem> = st
                                        .cooling
                                        .platform_profile
                                        .choices
                                        .iter()
                                        .map(|c| {
                                            MenuItem::action(c, c).with_mark(if c == cur {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            })
                                        })
                                        .collect();
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host)
                                        .filter(|_| !st.refuse_write())
                                    {
                                        let (ok, err) = cooling::set_platform_profile(&p, None);
                                        if !ok {
                                            st.result_error = Some(err);
                                        } else {
                                            st.cooling = power::cooling_state(Some(!cooling::in_automation()));
                                        }
                                    }
                                }
                                "fan_boost" => {
                                    let cur = st.settings.get("fan_boost").and_then(Value::as_str).unwrap_or("auto");
                                    let items: Vec<MenuItem> = ["auto", "on", "off"]
                                        .iter()
                                        .map(|&v| {
                                            MenuItem::action(v, tr_power(v)).with_mark(if v == cur {
                                                MenuMark::Radio
                                            } else {
                                                MenuMark::None
                                            })
                                        })
                                        .collect();
                                    if let Some(p) = show_dropdown(&conn, screen_num, win.root, win.window, &mut text, &mut icon_loader, anchor, &items, scale, st.pal.light, &mut present_host)
                                        .filter(|_| !st.refuse_write())
                                    {
                                        let mut vals = Map::new();
                                        vals.insert("fan_boost".into(), json!(p));
                                        let _ = power::send_settings(&vals);
                                        st.refresh();
                                    }
                                }
                                _ => {}
                            }
                            dirty = true;
                        }
                        HitId::AdvRestoreDefaults => {
                            st.restore_edit_defaults();
                            dirty = true;
                        }
                        HitId::AdvApplyBtn => {
                            st.save_advanced(false);
                            dirty = true;
                        }
                        HitId::AdvOkBtn => {
                            st.save_advanced(true);
                            title_changed = true;
                            dirty = true;
                        }
                        HitId::Search => {}
                    }
                }
            }
        }

        if title_changed {
            window_geom::set_window_title(&conn, win.window, &tr_power(st.page.title()));
        }

        if dirty {
            render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);
            if rehover && pending_menu.is_none() && st.sb_drag.is_none() {
                let ptr = conn
                    .query_pointer(win.window)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .filter(|r| r.same_screen);
                let (next_hover, next_cursor) = match ptr {
                    Some(r) => hover_at(&st.hits, i32::from(r.win_x), i32::from(r.win_y)),
                    None => (None, CursorKind::Arrow),
                };
                cursors.set(&conn, win.window, next_cursor);
                if next_hover != st.hover {
                    st.hover = next_hover;
                    render_app(&mut st, &mut surf, &mut text, &mut icon_loader, scale);
                }
            }
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
        }

        if !running {
            break;
        }

        // Poll X11 fd + optional UI socket fd
        let mut pfds = vec![libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let watch_idx = theme_watch.as_ref().map(|w| {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.len() - 1
        });
        let term_idx = term.as_ref().map(|t| {
            pfds.push(libc::pollfd {
                fd: t.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            pfds.len() - 1
        });
        let wait_ms = ui_poll_timeout(pending_menu.is_some(), theme_watch.is_some());
        // SAFETY: Valid pollfd array.
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms);
        }
        if let Some(i) = term_idx {
            if pfds[i].revents & libc::POLLIN != 0 {
                if let Some(ref t) = term {
                    t.drain();
                }
            }
        }
        if crate::daemon::TermSignals::requested() {
            running = false;
        }
        theme_poll_due = theme_watch.is_none();
        if let (Some(i), Some(w)) = (watch_idx, theme_watch.as_mut()) {
            if pfds[i].revents & libc::POLLIN != 0 && !w.drain_changes().is_empty() {
                theme_poll_due = true;
            }
        }
        if !running {
            break;
        }
    }

    // Persist outer geometry before tearing down
    if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
        let max = window_geom::is_maximized(&conn, win.window);
        let _ = geom_store.save("main", SavedGeom::new(ox, oy, ow, oh, max, scale));
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    if let Some(srv) = server {
        drop(srv);
        let _ = std::fs::remove_file(&ui_sock);
    }
    drop(term);
    0
}

/// poll(2) timeout of the window loop: a pending menu-bar switch runs at once; otherwise the
/// window sleeps until X11, its socket, a signal or the theme watcher wakes it. Without an
/// inotify watcher it falls back to checking the theme files every 250 ms.
fn ui_poll_timeout(pending_menu: bool, theme_watched: bool) -> i32 {
    if pending_menu {
        0
    } else if theme_watched {
        -1
    } else {
        250
    }
}

fn build_menubar_items(menu_idx: usize, theme_pin: &str) -> Vec<MenuItem> {
    match menu_idx {
        0 => vec![MenuItem::action("close", tr_power("Close")).with_shortcut("Alt+F4")],
        1 => vec![MenuItem::action("copy_addr", tr_power("Copy address")).with_shortcut("Ctrl+C")],
        2 => vec![
            MenuItem::action("refresh", tr_power("Refresh")).with_shortcut("F5"),
            MenuItem::Separator,
            MenuItem::submenu(
                tr_power("Theme"),
                vec![
                    MenuItem::action("theme_follow", tr_power("Follow the shell")).with_mark(
                        if theme_pin == "follow" {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                    MenuItem::action("theme_dark", tr_power("Dark")).with_mark(if theme_pin == "dark" {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    }),
                    MenuItem::action("theme_light", tr_power("Light")).with_mark(if theme_pin == "light" {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    }),
                ],
            ),
        ],
        _ => vec![
            MenuItem::action("cp_home", tr_power("Control Panel")),
            MenuItem::Separator,
            MenuItem::action("shortcuts", tr_power("Keyboard Shortcuts")),
            MenuItem::action("about", tr_power("About Power Options")),
        ],
    }
}

fn plan_is_active(active: Option<&str>, plan: &str) -> bool {
    active.unwrap_or("balanced") == plan
}

/// Global (not per-plan) settings written by Advanced settings' OK / Apply. Hard disk spindown
/// and idle lock follow the ACTIVE plan, so a non-active plan picked in the combo must not
/// overwrite them (they are set from its defaults when that plan is chosen).
fn advanced_global_values(
    buttons: &ButtonsDraft,
    edit: &EditDraft,
    plan_active: bool,
    laptop: bool,
) -> Map<String, Value> {
    let mut vals = Map::new();
    vals.insert("button".into(), json!(buttons.button));
    vals.insert("sleep_button".into(), json!(buttons.sleep_button));
    vals.insert("wakeup_password".into(), json!(buttons.wakeup_password));
    if plan_active {
        vals.insert("hdd_spindown".into(), json!(edit.hdd_spindown));
        vals.insert("lock_on_idle".into(), json!(edit.lock_on_idle));
    }
    if laptop {
        vals.insert("lid".into(), json!(buttons.lid));
        vals.insert("lid_battery".into(), json!(buttons.lid_battery));
    }
    vals
}

/// Pairs left-button presses and releases seen by the main window.
#[derive(Debug, Default)]
struct ClickTracker {
    armed: bool,
}

impl ClickTracker {
    fn press(&mut self) {
        self.armed = true;
    }

    /// True when this release completes a press this window saw.
    fn release(&mut self) -> bool {
        std::mem::take(&mut self.armed)
    }
}

/// Hover target and cursor for a pointer at (`mx`, `my`): the topmost hit zone wins; disabled
/// zones keep their cursor but never highlight.
fn hover_at(hits: &[HitZone], mx: i32, my: i32) -> (Option<HitId>, CursorKind) {
    let hit = hits.iter().rev().find(|h| h.rect.contains(mx, my));
    (
        hit.filter(|h| h.enabled).map(|h| h.id.clone()),
        hit.map(|h| h.cursor).unwrap_or(CursorKind::Arrow),
    )
}

/// Printable character typed with `keycode` under `state`, in the active layout. Ctrl / Alt
/// chords are shortcuts, never text.
fn search_char(tkeys: &SearchKeys, keycode: u8, state: u16) -> Option<char> {
    // Control (bit 2) or Mod1 / Alt (bit 3).
    if state & (0x4 | 0x8) != 0 {
        return None;
    }
    xkb::keysym_to_char(tkeys.map.lookup_with_level3(keycode, state, tkeys.level3))
        .filter(|c| !c.is_control())
}

/// The shared layout-aware keymap (`nfua_common_rs::xkb`) plus the live AltGr modifier.
struct SearchKeys {
    map: xkb::CoreKeymap,
    level3: u16,
}

impl SearchKeys {
    fn from_connection(conn: &RustConnection) -> Self {
        let map = xkb::CoreKeymap::from_connection(conn);
        let level3 = xkb::level3_mask(conn, &map);
        Self { map, level3 }
    }
}

const SEARCH_MAX_CHARS: usize = 64;

/// Append one typed character, counting characters (not UTF-8 bytes, which cut Cyrillic text
/// to half the length).
fn push_search_char(text: &mut String, ch: char) -> bool {
    if text.chars().count() >= SEARCH_MAX_CHARS {
        return false;
    }
    text.push(ch);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    struct LocaleReset(String);
    impl Drop for LocaleReset {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.0);
        }
    }

    fn fake_supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        for (k, v) in files {
            std::fs::write(d.join(k), format!("{v}\n")).unwrap();
        }
    }

    #[test]
    fn test_detect_form_factor_fake_sysfs() {
        let root = std::env::temp_dir().join(format!("nfua-power-ff-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let no_dmi = root.join("missing-chassis");
        let dmi = root.join("chassis_type");

        // Desktop with a wireless mouse + keyboard battery (scope = Device) and a mains entry.
        let desk = root.join("desk");
        fake_supply(&desk, "hidpp_battery_0", &[("type", "Battery"), ("scope", "Device")]);
        fake_supply(&desk, "hid-kbd-battery", &[("type", "Battery"), ("scope", "Device")]);
        fake_supply(&desk, "AC", &[("type", "Mains"), ("online", "1")]);
        assert_eq!(detect_form_factor_in(&desk, &no_dmi), FormFactor::Desktop);
        std::fs::write(&dmi, "3\n").unwrap();
        assert_eq!(detect_form_factor_in(&desk, &dmi), FormFactor::Desktop, "chassis 3 = desktop");

        // Laptop with BAT0 (no scope file, or scope = System).
        let lap = root.join("lap");
        fake_supply(&lap, "BAT0", &[("type", "Battery")]);
        assert_eq!(detect_form_factor_in(&lap, &no_dmi), FormFactor::Laptop);
        let lap2 = root.join("lap2");
        fake_supply(&lap2, "BAT1", &[("type", "Battery"), ("scope", "System")]);
        assert_eq!(detect_form_factor_in(&lap2, &no_dmi), FormFactor::Laptop);

        // DMI chassis fallback: no system battery visible, laptop-class chassis.
        for c in LAPTOP_CHASSIS {
            std::fs::write(&dmi, format!("{c}\n")).unwrap();
            assert_eq!(detect_form_factor_in(&desk, &dmi), FormFactor::Laptop, "chassis {c}");
        }
        for c in ["1", "3", "4", "6", "7", "13", "35", "junk"] {
            std::fs::write(&dmi, format!("{c}\n")).unwrap();
            assert_eq!(detect_form_factor_in(&desk, &dmi), FormFactor::Desktop, "chassis {c}");
        }
        // No power_supply folder at all.
        assert_eq!(detect_form_factor_in(&root.join("none"), &no_dmi), FormFactor::Desktop);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_profile_badge_texts() {
        assert_eq!(profile_badge_text(FormFactor::Desktop, false), "Desktop Profile (AC) \u{2014} Auto-detected");
        assert_eq!(profile_badge_text(FormFactor::Desktop, true), "Desktop Profile (AC) \u{2014} Auto-detected");
        assert_eq!(
            profile_badge_text(FormFactor::Laptop, false),
            "Laptop Profile \u{b7} Plugged In (AC) \u{2014} Auto-detected"
        );
        assert_eq!(
            profile_badge_text(FormFactor::Laptop, true),
            "Laptop Profile \u{b7} On Battery \u{2014} Auto-detected (Eco GPU/CPU floors active)"
        );
    }

    #[test]
    fn test_plan_titles_and_descriptions_are_clear() {
        assert_eq!(plan_row_title("balanced"), "Balanced \u{2014} NFUA Snappy (recommended)");
        assert_eq!(plan_row_title("power-saver"), "Power saver");
        assert_eq!(plan_row_title("performance"), "High performance");
        assert_eq!(plan_row_title("max-performance"), "Maximum performance (Zero Downclock)");

        for (ff, bat) in [
            (FormFactor::Desktop, false),
            (FormFactor::Laptop, false),
            (FormFactor::Laptop, true),
        ] {
            let d = plan_descriptions(ff, bat);
            let names: Vec<_> = d.iter().map(|(n, _)| *n).collect();
            assert_eq!(names, ["balanced", "power-saver", "performance", "max-performance"]);
            for (name, desc) in d {
                assert!(desc.contains("CPU"), "{name}: CPU explained");
                assert!(desc.contains("GPU"), "{name}: GPU explained");
                assert!(desc.len() > 80, "{name}: a real sentence");
            }
            let get = |n: &str| d.iter().find(|(k, _)| *k == n).unwrap().1;
            assert!(get("power-saver").contains("405 MHz") && get("power-saver").contains("battery"));
            assert!(get("performance").contains("Adaptive") && get("performance").contains("EPP performance"));
            assert!(get("max-performance").contains("Prefer Maximum Performance"));
            assert!(get("max-performance").contains("Turbo ON"));
            let bal = get("balanced");
            assert!(bal.contains("battery"), "balanced mentions battery");
            if ff == FormFactor::Laptop && bat {
                assert!(bal.starts_with("Battery-friendly smoothness"));
                assert!(bal.contains("balance_power") && bal.contains("plugged in"));
            } else {
                assert!(bal.starts_with("Instant zero-lag desktop"));
                assert!(bal.contains("P3") && bal.contains("45% CPU floor") && bal.contains("fans"));
            }
        }
    }

    fn drafts(plan: &str) -> (ButtonsDraft, EditDraft) {
        (
            ButtonsDraft {
                button: "ask".into(),
                sleep_button: "nothing".into(),
                button_battery: "ask".into(),
                sleep_button_battery: "nothing".into(),
                lid: "sleep".into(),
                lid_battery: "sleep".into(),
                wakeup_password: true,
            },
            EditDraft {
                plan: plan.into(),
                display_off: 10,
                sleep_after: 30,
                display_off_battery: 5,
                sleep_after_battery: 15,
                display_method: "dpms".into(),
                saver_threshold: 20,
                ac_battery_auto_profile: false,
                hdd_spindown: 20,
                lock_on_idle: true,
            },
        )
    }

    #[test]
    fn advanced_apply_on_inactive_plan_keeps_global_disk_and_lock() {
        // Regression: Power saver active (spindown 10), Advanced settings showing Balanced,
        // Apply wrote Balanced's spindown 20 over the active plan's value.
        assert!(!plan_is_active(Some("power-saver"), "balanced"));
        assert!(plan_is_active(None, "balanced"));
        let (b, e) = drafts("balanced");
        let vals = advanced_global_values(&b, &e, false, false);
        assert!(vals.get("hdd_spindown").is_none());
        assert!(vals.get("lock_on_idle").is_none());
        assert_eq!(vals["button"], json!("ask"));
        assert!(vals.get("lid").is_none());

        let vals = advanced_global_values(&b, &e, true, true);
        assert_eq!(vals["hdd_spindown"], json!(20));
        assert_eq!(vals["lock_on_idle"], json!(true));
        assert_eq!(vals["lid_battery"], json!("sleep"));
    }

    #[test]
    fn advanced_apply_keeps_every_edit_from_one_snapshot() {
        // Regression: Apply / OK saved the timeouts first, which refreshed and reloaded the
        // drafts from disk, so a new hard disk time (and button / password / lid edits) was lost.
        let mut st = AppState::offline(&UiOpts::default());
        st.plans.active = Some("power-saver".into());
        st.edit_draft.plan = "power-saver".into();
        st.edit_draft.hdd_spindown = 45;
        st.edit_draft.display_off = 7;
        st.edit_draft.lock_on_idle = false;
        st.buttons_draft.button = "shutdown".into();
        st.buttons_draft.wakeup_password = false;
        let (timeouts, _other, globals) = st.advanced_payload();
        assert_eq!(timeouts["display_off"], json!(7));
        assert_eq!(globals["hdd_spindown"], json!(45));
        assert_eq!(globals["lock_on_idle"], json!(false));
        assert_eq!(globals["button"], json!("shutdown"));
        assert_eq!(globals["wakeup_password"], json!(false));

        // Same edits on a plan that is not active: its timeouts are saved, the global disk /
        // lock values of the active plan are left alone.
        st.edit_draft.plan = "balanced".into();
        let (timeouts, _other, globals) = st.advanced_payload();
        assert_eq!(timeouts["display_off"], json!(7));
        assert!(globals.get("hdd_spindown").is_none());
        assert_eq!(globals["button"], json!("shutdown"));
    }

    #[test]
    fn read_only_session_refuses_every_save() {
        let mut st = AppState::offline(&UiOpts::default());
        st.read_only = true;
        assert!(st.refuse_write());
        assert_eq!(st.result_error.as_deref(), Some(READ_ONLY_TEXT));
        st.read_only = false;
        st.result_error = None;
        assert!(!st.refuse_write());
        assert!(st.result_error.is_none());
    }

    fn zone(x: i32, id: HitId, enabled: bool) -> HitZone {
        HitZone {
            rect: Rect { x, y: 0, w: 10, h: 10 },
            id,
            cursor: CursorKind::Pointer,
            enabled,
        }
    }

    #[test]
    fn popup_release_never_clicks_the_window_below() {
        // Regression: picking "Balanced" in the Advanced plan combo also collapsed the
        // "Hard disk" group under the picked item, because the popup consumed the press and
        // the release reached the main window.
        let mut c = ClickTracker::default();
        assert!(!c.release(), "release after a popup pick (press went to the popup)");
        c.press();
        assert!(c.release());
        assert!(!c.release(), "one press gives one click");
    }

    #[test]
    fn hover_at_picks_topmost_enabled_zone() {
        let hits = vec![
            zone(0, HitId::Menu(0), true),
            zone(20, HitId::Menu(2), false),
            zone(0, HitId::Menu(1), true), // drawn later = on top
        ];
        assert_eq!(hover_at(&hits, 5, 5), (Some(HitId::Menu(1)), CursorKind::Pointer));
        assert_eq!(hover_at(&hits, 25, 5), (None, CursorKind::Pointer));
        assert_eq!(hover_at(&hits, 50, 5), (None, CursorKind::Arrow));
    }

    #[test]
    fn search_box_takes_ukrainian_letters() {
        // Regression: the search box only accepted ASCII keysyms of the first layout, so
        // Ukrainian typing produced nothing (single `ua` layout) or Latin letters (`us,ua`).
        let km = SearchKeys {
            map: xkb::CoreKeymap::from_parts(
                10,
                4,
                vec![
                    0x0071, 0x0051, 0x06ca, 0x06ea, // q Q й Й
                    0x0073, 0x0053, 0x06a6, 0x06b6, // s S і І
                ],
            ),
            level3: 0x80,
        };
        let g2 = 1u16 << 13;
        assert_eq!(search_char(&km, 10, 0), Some('q'));
        assert_eq!(search_char(&km, 10, g2), Some('й'));
        assert_eq!(search_char(&km, 10, g2 | 1), Some('Й'));
        assert_eq!(search_char(&km, 11, g2), Some('і'));
        // Ctrl / Alt chords are shortcuts, never text.
        assert_eq!(search_char(&km, 10, g2 | 0x4), None);
        assert_eq!(search_char(&km, 10, 0x8), None);

        let mut text = String::new();
        for _ in 0..100 {
            push_search_char(&mut text, 'ї');
        }
        assert_eq!(text.chars().count(), SEARCH_MAX_CHARS);
        assert!(!push_search_char(&mut text, 'a'));
    }

    #[test]
    fn search_box_altgr_and_single_ua_layout() {
        // AltGr (Mod5) reaches the Ukrainian `ґ` on the `г` key; Caps Lock flips letters only.
        let km = SearchKeys {
            map: xkb::CoreKeymap::from_parts(10, 6, vec![0x75, 0x55, 0x06c7, 0x06e7, 0x06ad, 0x06bd]),
            level3: 0x80,
        };
        let g2 = 1u16 << 13;
        assert_eq!(search_char(&km, 10, g2 | 0x80), Some('ґ'));
        assert_eq!(search_char(&km, 10, g2 | 0x80 | 1), Some('Ґ'));
        assert_eq!(search_char(&km, 10, g2 | 2), Some('Г'));
        assert_eq!(search_char(&km, 10, 0), Some('u'));
        // Out-of-range keycodes and an empty keymap type nothing (no panic).
        assert_eq!(search_char(&km, 3, 0), None);
        assert_eq!(search_char(&km, 250, 0), None);
        let empty = SearchKeys { map: xkb::CoreKeymap::default(), level3: 0x80 };
        assert_eq!(search_char(&empty, 10, 0), None);
    }

    #[test]
    fn idle_window_sleeps_without_timeout() {
        // Pillar 3: with the inotify theme watcher the idle window never wakes on a timer.
        assert_eq!(ui_poll_timeout(false, true), -1);
        assert_eq!(ui_poll_timeout(true, true), 0);
        assert_eq!(ui_poll_timeout(false, false), 250);
    }

    #[test]
    fn ui_render_respects_classic_and_modern_corners_and_all_pages() {
        let _guard = LOCALE_LOCK.lock().unwrap();
        let _reset = LocaleReset(i18n::active_locale());
        let _ = i18n::set_active_locale("en");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();

        for light in [false, true] {
            for style in [UiStyle::Classic, UiStyle::Modern] {
                let opts = UiOpts {
                    theme_override: Some(light),
                    style_override: Some(style),
                    ..Default::default()
                };
                let mut st = AppState::offline(&opts);
                let mut surf = ShmSurface::new_offscreen(1880, 1360);
                render_app(&mut st, &mut surf, &mut text, &mut icons, 2.0);

                // Topmost Plan card should have a sharp 0px corner in Classic and clipped rounded corner in Modern.
                let card0 = st
                    .hits
                    .iter()
                    .find_map(|h| matches!(h.id, HitId::PlanRadio(ref n) if n == "balanced").then_some(h.rect))
                    .expect("balanced hero card hit zone");
                let px_at = |x: i32, y: i32| {
                    let i = ((y as usize) * 1880 + (x as usize)) * 4;
                    let p = surf.pixels();
                    (p[i + 2], p[i + 1], p[i])
                };
                let tl = px_at(card0.x, card0.y);
                if style == UiStyle::Classic {
                    assert_ne!(tl, st.pal.cp_bg, "Classic 0px corner must be border/card, not background");
                } else {
                    assert_eq!(tl, st.pal.cp_bg, "Modern squircle corner must blend cleanly to background");
                }

                // 4 header nav tabs + 4 plan cards + 5 PlanEdit pills (4 cards + 1 quick timings) + Desktop quick combos
                assert_eq!(
                    st.hits.iter().filter(|h| matches!(h.id, HitId::NavTab(_))).count(),
                    4
                );
                assert_eq!(
                    st.hits.iter().filter(|h| matches!(h.id, HitId::PlanRadio(_))).count(),
                    4
                );
                assert_eq!(
                    st.hits.iter().filter(|h| matches!(h.id, HitId::PlanEdit(_))).count(),
                    5
                );
                for name in PLANS {
                    assert!(
                        st.hits.iter().any(|h| matches!(&h.id, HitId::PlanEdit(n) if n == name)),
                        "missing PlanEdit for {name}"
                    );
                }
                assert!(st.hits.iter().any(|h| h.id == HitId::QuickDisplayCombo));
                assert!(st.hits.iter().any(|h| h.id == HitId::QuickSleepCombo));
                assert!(st.hits.iter().any(|h| h.id == HitId::QuickPowerCombo));
            }
        }

        // Verify Laptop Quick Settings & Edit/Buttons/Advanced pages render cleanly with expected hits
        let opts = UiOpts {
            style_override: Some(UiStyle::Modern),
            ..Default::default()
        };
        let mut st = AppState::offline(&opts);
        st.laptop = true;
        st.form_factor = FormFactor::Laptop;
        let mut surf = ShmSurface::new_offscreen(1880, 1360);

        st.page = Page::Plans;
        render_app(&mut st, &mut surf, &mut text, &mut icons, 2.0);
        assert!(st.hits.iter().any(|h| h.id == HitId::QuickDisplayBatteryCombo));
        assert!(st.hits.iter().any(|h| h.id == HitId::QuickLidCombo));
        assert!(st.hits.iter().any(|h| h.id == HitId::QuickLidBatteryCombo));

        st.page = Page::Edit;
        render_app(&mut st, &mut surf, &mut text, &mut icons, 2.0);
        assert!(st.hits.iter().any(|h| h.id == HitId::EditDisplayBatteryCombo));
        assert!(st.hits.iter().any(|h| h.id == HitId::EditAutoProfileCheck));
        assert!(st.hits.iter().any(|h| h.id == HitId::SaveBtn));

        st.page = Page::Buttons;
        render_app(&mut st, &mut surf, &mut text, &mut icons, 2.0);
        assert!(st.hits.iter().any(|h| h.id == HitId::BtnLidBatteryCombo));
        assert!(st.hits.iter().any(|h| h.id == HitId::PwRadio(true)));
        assert!(st.hits.iter().any(|h| h.id == HitId::PwRadio(false)));

        st.page = Page::Advanced;
        render_app(&mut st, &mut surf, &mut text, &mut icons, 2.0);
        assert!(st.hits.iter().any(|h| h.id == HitId::AdvPlanCombo));
        assert!(st.hits.iter().any(|h| h.id == HitId::AdvOkBtn));
    }

    #[test]
    fn i18n_ukrainian_render_all_pages() {
        let _guard = LOCALE_LOCK.lock().unwrap();
        let _reset = LocaleReset(i18n::active_locale());
        i18n::set_active_locale("uk").unwrap();

        assert_eq!(tr_power("Power Options"), "Електроживлення");
        assert_eq!(tr_time_text(0), "Ніколи");
        assert_eq!(tr_time_text(1), "1 хвилина");
        assert_eq!(tr_time_text(2), "2 хвилини");
        assert_eq!(tr_time_text(5), "5 хвилин");
        assert_eq!(tr_time_text(61), "1 година 1 хвилина");

        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut icons = IconLoader::new();
        let opts = UiOpts {
            style_override: Some(UiStyle::Modern),
            ..Default::default()
        };
        let mut st = AppState::offline(&opts);
        st.laptop = true;
        st.form_factor = FormFactor::Laptop;
        st.has_method = true;
        let mut surf = ShmSurface::new_offscreen(1880, 1360);

        for pg in [Page::Plans, Page::Edit, Page::Buttons, Page::Advanced] {
            st.page = pg;
            render_app(&mut st, &mut surf, &mut text, &mut icons, 2.0);
            assert_eq!(
                st.hits.iter().filter(|h| matches!(h.id, HitId::NavTab(_))).count(),
                4
            );
        }
        assert!(st.hits.iter().any(|h| h.id == HitId::AdvOkBtn));
        assert!(st.hits.iter().any(|h| h.id == HitId::AdvApplyBtn));
        st.page = Page::Edit;
        render_app(&mut st, &mut surf, &mut text, &mut icons, 2.0);
        assert!(st.hits.iter().any(|h| h.id == HitId::EditOpenAdvanced));
        assert!(st.hits.iter().any(|h| h.id == HitId::SaveBtn));
    }
}
