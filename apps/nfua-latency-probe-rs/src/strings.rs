//! English / Ukrainian strings of the probe.
//!
//! For `uk` the table below is used; other locales go through the shared catalog (English when
//! it has no entry). Units are words too (`Hz` → `Гц`, `s` → `с`); numbers stay as they are.

use nfua_common_rs::i18n;

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    ("Input", "Введення"),
    ("Frames", "Кадри"),
    ("System", "Система"),
    ("NFUA Latency Probe", "NFUA Проба затримок"),
    ("Kernel µs", "Ядро, мкс"),
    ("X server (delivery)", "X-сервер (доставка)"),
    ("Kernel timestamps: off", "Мітки часу ядра: вимкнено"),
    ("Pointer node not readable. Install the opt-in mouse rule (71-nfua-pointer-uaccess) for µs kernel stamps.", "Вузол миші недоступний. Встановіть правило 71-nfua-pointer-uaccess для міток ядра в мкс."),
    ("This pointer has no kernel node (XTEST, virtual or remote).", "Цей вказівник не має вузла ядра (XTEST, віртуальний або віддалений)."),
    ("XWayland shows no kernel node: move the mouse to find it among the readable pointers, or install the opt-in mouse rule (71-nfua-pointer-uaccess).", "XWayland не показує вузол ядра: рухайте мишею, щоб знайти її серед доступних вказівників, або встановіть правило 71-nfua-pointer-uaccess."),
    ("Validation discarded: the numbers changed", "Підтвердження відкинуто: числа змінилися"),
    ("Move the mouse in fast circles.", "Рухайте мишею швидкими колами."),
    ("Keep circling faster", "Кружляйте швидше"),
    ("Sustained motion", "Безперервний рух"),
    ("sustained motion", "безперервного руху"),
    ("Packets", "Пакети"),
    ("Missing", "Пропущено"),
    ("Overflow", "Переповнення"),
    ("Jitter σ", "Джитер σ"),
    ("Stability", "Стабільність"),
    ("Kernel → app", "Ядро → програма"),
    ("Events per wakeup", "Подій за пробудження"),
    ("Report intervals", "Інтервали звітів"),
    ("Log scale", "Логарифм. шкала"),
    ("Pointers", "Вказівники"),
    ("Auto (first that moves)", "Авто (перший, що рухається)"),
    ("Configured", "Налаштовано"),
    ("Reset", "Скинути"),
    ("Export proof card", "Експорт картки"),
    ("Export JSON", "Експорт JSON"),
    ("Validate online", "Підтвердити онлайн"),
    ("Validating…", "Підтвердження…"),
    ("Validated", "Підтверджено"),
    ("copied", "скопійовано"),
    ("Validation failed", "Не вдалося підтвердити"),
    ("probe fell behind, not a mouse fault", "проба не встигла, миша не винна"),
    ("missing in", "пропущено з"),
    ("reports", "звітів"),
    ("Monitor", "Монітор"),
    ("Measured", "Виміряно"),
    ("Backend", "Рушій"),
    ("Sweep", "Розгортка"),
    ("Tile", "Плитка"),
    ("Ghost", "Привид"),
    ("Late latch", "Пізнє захоплення"),
    ("Hide cursor", "Сховати курсор"),
    ("Speed", "Швидкість"),
    ("Shutter", "Витримка"),
    ("bars", "смуги"),
    ("HUD heartbeat", "Пульс для HUD"),
    ("Start proof", "Почати перевірку"),
    ("Esc exits the proof.", "Esc завершує перевірку."),
    ("Result", "Результат"),
    ("ZERO SKIP", "БЕЗ ПРОПУСКІВ"),
    ("no hardware VBlank", "немає апаратного VBlank"),
    ("Incomplete", "Неповна"),
    ("Refresh", "Оновити"),
    ("Sample 10 s", "Збирати 10 с"),
    ("Stop", "Стоп"),
    ("unknown gaps", "невідомих прогалин"),
    ("the X server stopped answering", "X-сервер перестав відповідати"),
    ("the display changed size", "змінився розмір екрана"),
    ("the proof window was minimized", "вікно перевірки згорнуто"),
    ("the proof window was hidden (occluded)", "вікно перевірки приховано (перекрито)"),
    ("Missed", "Пропущено"),
    ("Late", "Запізно"),
    ("Discarded", "Відкинуто"),
    ("Drift", "Дрейф"),
    ("Slack", "Запас"),
    ("Last skips", "Останні пропуски"),
    ("No proof yet.", "Перевірки ще не було."),
    ("A compositor is running: frames are copied, not flipped.", "Працює композитор: кадри копіюються, а не перемикаються."),
    ("Present never flipped (copy path).", "Present жодного разу не перемкнув кадр (копіювання)."),
    ("Variable refresh is on. Fix: gsync off", "Змінна частота увімкнена. Виправлення: gsync off"),
    ("TearFree is on: it adds a copy.", "TearFree увімкнено: це додає копіювання."),
    ("ForceCompositionPipeline is set in the X config.", "У конфігурації X задано ForceCompositionPipeline."),
    ("The X server gives no VBlank counter. No proof is possible here.", "X-сервер не дає лічильника VBlank. Перевірка тут неможлива."),
    ("Xorg input thread", "Потік введення Xorg"),
    ("n/a (virtual display)", "н/д (віртуальний дисплей)"),
    ("X server not found", "X-сервер не знайдено"),
    ("CCD map", "Карта CCD"),
    ("Scheduler", "Планувальник"),
    ("Kernel", "Ядро"),
    ("Timer slack", "Запас таймера"),
    ("not running", "не працює"),
    ("Saved", "Збережено"),
    ("Could not save", "Не вдалося зберегти"),
    ("Replay", "Повтор"),
    ("{0} Hz tier", "рівень {0} Гц"),
    ("Hz", "Гц"),
    ("s", "с"),
    ("µs", "мкс"),
    ("ns", "нс"),
    ("Mbps", "Мбіт/с"),
    ("px/frame", "пкс/кадр"),
    ("Kernel timestamps are exact to 1 µs and land on 125 µs USB micro-frames; controller interrupt batching adds some spread.", "Мітки ядра точні до 1 мкс і падають на мікрокадри USB по 125 мкс; групування переривань контролера додає розкид."),
    ("wait", "очікування"),
    ("µs/wake", "мкс/пробудження"),
    ("allowed", "дозволено"),
    ("max", "макс."),
    ("Frame proof", "Перевірка кадрів"),
    ("The proof could not run", "Перевірку не вдалося запустити"),
    ("X11 · Uncomposited Direct", "X11 · напряму, без композитора"),
    ("X11 · Composited", "X11 · з композитором"),
    ("Wayland / XWayland · Composited", "Wayland / XWayland · з композитором"),
    ("Display stack", "Графічний стек"),
    ("Mouse accel", "Прискорення миші"),
    ("Accel", "Прискорення"),
    ("OS", "ОС"),
    ("Mouse", "Миша"),
    ("MISS", "ПРОПУСК"),
    ("LATE", "ЗАПІЗНО"),
    ("DROP", "ВІДКИНУТО"),
    ("Mouse Polling", "Опитування миші"),
    ("Keyboard / Rapid Trigger", "Клавіатура / Rapid Trigger"),
    ("Keyboard", "Клавіатура"),
    ("Frames & Skips", "Кадри й пропуски"),
    ("Overview", "Огляд"),
    ("Start proof: every VBlank stamp is checked against the refresh period; a gap over 1.5 periods is a skip.", "Почніть перевірку: кожну мітку VBlank звіряємо з періодом оновлення; проміжок понад 1,5 періоду — це пропуск."),
    ("ms", "мс"),
    ("min", "мін."),
    ("Min event delta", "Мін. інтервал подій"),
    ("Poll rate", "Частота опитування"),
    ("Fastest tap", "Найшвидший натиск"),
    ("Mean tap", "Середній натиск"),
    ("Chatter < 5 ms", "Брязкіт < 5 мс"),
    ("Key → app", "Клавіша → програма"),
    ("Key events", "Події клавіш"),
    ("Taps", "Натиски"),
    ("No keys yet.", "Клавіш ще не було."),
    ("tap", "натиск"),
    ("CHATTER", "БРЯЗКІТ"),
    ("KEY", "КЛАВ"),
    ("MOD", "МОД"),
    ("FN", "ФН"),
    ("NAV", "НАВ"),
    ("Measuring", "Вимірювання"),
    ("Paused: focus this tab", "Пауза: перейдіть у це вікно"),
    ("Min delta", "Мін. інтервал"),
    ("fastest tap", "найшвидший натиск"),
    ("chatter", "брязкіт"),
    ("Key report intervals", "Інтервали звітів клавіатури"),
    ("Recent keys", "Останні клавіші"),
    ("first key that types", "перша клавіатура, що друкує"),
    ("Keyboard nodes are not readable: the stamps are the X server's delivery (no USB grid, so no poll tier).", "Вузли клавіатури недоступні: мітки — це доставка X-сервера (без сітки USB, тож без рівня опитування)."),
    ("No keyboard node (virtual or remote display): the stamps are the X server's delivery.", "Немає вузла клавіатури (віртуальний або віддалений дисплей): мітки — це доставка X-сервера."),
    ("How to test", "Як перевірити"),
    ("Poll rate: roll two keys (or mash). The shortest gap between two reports is one poll period.", "Частота опитування: швидко чергуйте дві клавіші або натискайте клавіші. Найкоротший проміжок між двома звітами — один період опитування."),
    ("Rapid Trigger: tap one key as fast as you can. The fastest press → release is the switch's reset speed.", "Rapid Trigger: натискайте одну клавішу якомога швидше. Найшвидше натискання → відпускання — це швидкість скидання перемикача."),
    ("Chatter: a re-press or a tap under 5 ms on one key is switch bounce.", "Брязкіт: повторне натискання чи натиск, коротший за 5 мс, на одній клавіші — це дрижання контактів."),
    ("Poll periods", "Періоди опитування"),
    ("Only timings and a key class (KEY, MOD, FN, NAV) are kept, and only while this tab has the focus. No key is ever recorded or exported.", "Зберігаються лише час і клас клавіші (КЛАВ, МОД, ФН, НАВ), і лише поки ця вкладка у фокусі. Жодна клавіша не записується й не експортується."),
    ("Skipped VBlanks", "Пропущені VBlank"),
    ("Longest stall", "Найдовша затримка"),
    ("1 % worst interval", "1 % найгірших"),
    ("Refresh period", "Період оновлення"),
    ("measured", "виміряно"),
    ("same report", "той самий звіт"),
    ("One screen for all three signals. The Mouse, Keyboard and Frames tabs hold the full numbers. Keys count only while this window has the focus.", "Один екран для всіх трьох сигналів. Повні числа — на вкладках Миша, Клавіатура й Кадри. Клавіші рахуються лише поки це вікно у фокусі."),
    ("measured USB poll tier", "виміряний рівень опитування USB"),
    ("X server delivery: no USB grid", "доставка X-сервера: без сітки USB"),
    ("at least: roll two keys to find the poll period", "щонайменше: швидко чергуйте дві клавіші, щоб знайти період"),
    ("Roll two keys or mash to start.", "Швидко чергуйте дві клавіші або натискайте клавіші."),
    ("ctxsw/s", "перем./с"),
    ("suspected", "підозрілих"),
    ("SUSPECTED", "ПІДОЗРА"),
    ("Min receipt delta", "Мін. інтервал отримання"),
    ("Delivery cadence", "Ритм доставки"),
    ("delivery cadence on receipt: no USB rate", "ритм доставки за мітками отримання, не частота USB"),
    ("same batch?", "та сама пачка?"),
];

/// Translate `en` for the active locale. The probe's own Ukrainian comes first: the shared
/// catalog may know a word in another sense ("Frames" of a window).
pub fn tr(en: &'static str) -> &'static str {
    tr_in(i18n::current_locale(), en)
}

/// The active language's code (`uk`, `en`, …), for texts built outside the table.
pub fn lang() -> &'static str {
    i18n::resolve_locale(i18n::current_locale()).code
}

/// [`tr`] for an explicit language, so the layout tests can measure both languages without
/// switching the process-wide locale.
pub fn tr_in(lang: &str, en: &'static str) -> &'static str {
    if i18n::resolve_locale(lang).code == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    i18n::tr_locale(lang, en)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Four letters that exist in Russian but never in Ukrainian, both cases (escaped, so this
    /// file passes its own check).
    const RUSSIAN_ONLY: [char; 8] = ['\u{44b}', '\u{44d}', '\u{451}', '\u{44a}', '\u{42b}', '\u{42d}', '\u{401}', '\u{42a}'];

    #[test]
    fn every_string_has_a_real_ukrainian_text() {
        let mut seen = std::collections::HashSet::new();
        for (en, uk) in UK {
            assert!(seen.insert(*en), "duplicate {en}");
            assert_ne!(en, uk, "{en} is not translated");
            assert!(!uk.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{uk}");
        }
        assert_eq!(tr_in("uk", "Frames"), "Кадри");
        assert_eq!(tr_in("en", "Frames"), "Frames");
    }

    #[test]
    fn no_russian_letters_anywhere_in_the_sources() {
        for sub in ["src", "tests"] {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(sub);
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let text = std::fs::read_to_string(e.path()).unwrap();
                for (n, line) in text.lines().enumerate() {
                    assert!(!line.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{}:{}: {line}", e.file_name().to_string_lossy(), n + 1);
                }
            }
        }
    }

    #[test]
    fn every_tr_call_in_the_sources_is_in_the_table() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut missing = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            // `tr` in the window, `t` in the label builders that take a translator.
            for call in ["tr(\"", "t(\""] {
                let mut rest = text.as_str();
                while let Some(i) = rest.find(call) {
                    // The call must not be the end of a longer name.
                    let prev = rest[..i].chars().last();
                    rest = &rest[i + call.len()..];
                    if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let Some(end) = rest.find("\")") else { break };
                    let lit = &rest[..end];
                    if !lit.contains('\\') && !UK.iter().any(|(e, _)| *e == lit) {
                        missing.push(format!("{}: {lit}", e.file_name().to_string_lossy()));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:#?}");
    }
}
