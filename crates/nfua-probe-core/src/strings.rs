//! English / Ukrainian texts of the proof card and the shared messages. Units are words too
//! (`Hz` → `Гц`); numbers stay as they are.

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    ("NFUA LATENCY PROBE", "NFUA ПРОБА ЗАТРИМОК"),
    ("INPUT & FRAME PROOF", "ДОКАЗ ВВЕДЕННЯ Й КАДРІВ"),
    ("VALIDATED", "ПІДТВЕРДЖЕНО"),
    ("REPLAY", "ПОВТОР"),
    ("X11 · UNCOMPOSITED DIRECT", "X11 · НАПРЯМУ, БЕЗ КОМПОЗИТОРА"),
    ("X11 · COMPOSITED", "X11 · З КОМПОЗИТОРОМ"),
    ("WAYLAND · COMPOSITED", "WAYLAND · З КОМПОЗИТОРОМ"),
    ("WINDOWS · FLIP DIRECT", "WINDOWS · FLIP НАПРЯМУ"),
    ("KERNEL µs", "ЯДРО, МКС"),
    ("X SERVER µs", "X-СЕРВЕР, МКС"),
    ("RAW INPUT QPC", "RAW INPUT · QPC"),
    ("POLLING · STABILITY", "ОПИТУВАННЯ · СТАБІЛЬНІСТЬ"),
    ("DELIVERY LATENCY", "ЗАТРИМКА ДОСТАВКИ"),
    ("INTERVAL TAIL p99.9", "ХВІСТ ІНТЕРВАЛІВ p99.9"),
    ("INTERVAL p50 / p99", "ІНТЕРВАЛ p50 / p99"),
    ("FRAME PACING", "РІВНІСТЬ КАДРІВ"),
    ("WAKEUPS", "ПРОБУДЖЕННЯ"),
    ("REPORT INTERVALS", "ІНТЕРВАЛИ ЗВІТІВ"),
    ("on time", "вчасно"),
    ("jitter", "джитер"),
    ("late", "запізно"),
    ("EVENTS PER WAKEUP", "ПОДІЙ ЗА ПРОБУДЖЕННЯ"),
    ("SYSTEM", "СИСТЕМА"),
    ("stable", "стабільно"),
    ("{0} Hz tier", "рівень {0} Гц"),
    ("miss", "пропуск"),
    ("Kernel → app · p50", "Ядро → програма · p50"),
    ("no kernel stamps on this clock", "без міток ядра на цьому годиннику"),
    ("ev/wake", "под./пробудж."),
    ("Jitter σ", "Джитер σ"),
    ("pkts", "пак."),
    ("{0} DROP", "{0} ВТРАТ"),
    ("{0} SKIPS", "{0} ПРОПУСКІВ"),
    ("{0} OVERFLOW", "{0} ПЕРЕПОВНЕНЬ"),
    ("EV/WAKE", "ПОД./ПРОБ."),
    ("Sustained {0} s", "Безперервно {0} с"),
    ("frames", "кадрів"),
    ("p99 frame", "p99 кадру"),
    ("OS", "ОС"),
    ("Kernel", "Ядро"),
    ("CPU", "ЦП"),
    ("GPU", "ГП"),
    ("Monitor", "Монітор"),
    ("Mouse", "Миша"),
    ("Scheduler", "Планувальник"),
    ("Timer slack", "Запас таймера"),
    ("Xorg input thread", "Потік введення Xorg"),
    ("Timer resolution", "Роздільність таймера"),
    ("Power plan", "Схема живлення"),
    ("Logical cores", "Логічні ядра"),
    ("Mouse accel", "Прискорення миші"),
    ("Hz", "Гц"),
    ("µs", "мкс"),
    ("ms", "мс"),
    ("s", "с"),
    ("WAITING FOR FRAMES", "ЧЕКАЄ НА КАДРИ"),
    ("DIRECT SCANOUT", "ПРЯМИЙ ВИВІД"),
    ("COPY PATH", "КОПІЮВАННЯ"),
    ("COMPOSITED", "З КОМПОЗИТОРОМ"),
    ("COMPOSITOR STALL", "ЗАТРИМКА КОМПОЗИТОРА"),
    ("FRAME STALL", "ЗАТРИМКА КАДРУ"),
    ("NO REFRESH PERIOD", "НЕВІДОМИЙ ПЕРІОД ОНОВЛЕННЯ"),
    ("PROOF INCOMPLETE", "ПЕРЕВІРКУ НЕ ЗАВЕРШЕНО"),
    ("16-core desktop processor", "16-ядерний настільний процесор"),
    ("Desktop graphics card", "Настільна відеокарта"),
    ("Wireless gaming mouse", "Бездротова ігрова миша"),
    ("High performance", "Висока продуктивність"),
    ("ns", "нс"),
    ("WINDOWS · COMPOSITED", "WINDOWS · З КОМПОЗИТОРОМ"),
    ("UNKNOWN GAPS", "НЕВІДОМІ ПРОГАЛИНИ"),
];

/// `uk`, `uk_UA.UTF-8`, `uk-UA`, `ukr`.
pub fn is_uk(lang: &str) -> bool {
    let l = lang.trim().to_ascii_lowercase();
    l == "uk" || l == "ukr" || l.starts_with("uk_") || l.starts_with("uk-") || l.starts_with("uk.")
}

/// `en` in `lang` (English for every language without a table).
pub fn tr(lang: &str, en: &'static str) -> &'static str {
    if is_uk(lang) {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    en
}

/// Error summaries of both probes, `(English phrase, Українська)`, longest first where one
/// contains another. Only the phrase is translated: API names, numbers and diagnostic codes
/// (`0x887A0001`, `os error 13`) stay as they are.
const ERRORS_UK: &[(&str, &str)] = &[
    ("DXGI gave no frame statistics (remote session or no display output?)", "DXGI не дав статистики кадрів (віддалений сеанс або немає виходу на екран?)"),
    ("Raw input window class failed", "Збій класу вікна Raw Input"),
    ("Raw input window failed", "Збій вікна Raw Input"),
    ("no mouse input can be read", "введення миші неможливо прочитати"),
    ("cannot create the proof window", "не вдалося створити вікно перевірки"),
    ("cannot create the card bitmap", "не вдалося створити зображення картки"),
    ("no folder to save into", "немає теки для збереження"),
    ("unsupported URL", "непідтримувана адреса"),
    ("plain HTTP only to this machine", "звичайний HTTP лише до цього комп’ютера"),
    ("request too large", "запит завеликий"),
    ("timed out", "час очікування вичерпано"),
    ("XInput 2.1 or newer is needed for raw events", "для сирих подій потрібен XInput 2.1 або новіший"),
    ("XInput2 is not available", "XInput2 недоступний"),
    ("the X server refused raw input events", "X-сервер відмовив у сирих подіях введення"),
    ("X11 connection failed", "не вдалося з’єднатися з X11"),
    ("X11 connection lost", "з’єднання з X11 втрачено"),
    ("no active monitor", "немає активного монітора"),
    ("OpenGL (libGL.so.1) is not available", "OpenGL (libGL.so.1) недоступний"),
    ("cannot open the GLX display connection", "не вдалося відкрити з’єднання GLX з дисплеєм"),
    ("GLX 1.3 is not available", "GLX 1.3 недоступний"),
    ("no double-buffered GLX window configuration", "немає конфігурації вікна GLX з подвійною буферизацією"),
    ("the GLX visual is not on this screen", "візуал GLX не на цьому екрані"),
    ("cannot make a GLX context current on the proof window", "не вдалося активувати контекст GLX у вікні перевірки"),
    ("cannot start the input thread", "не вдалося запустити потік введення"),
    ("network", "мережа"),
    ("server refused", "сервер відмовив"),
    ("unexpected server reply", "неочікувана відповідь сервера"),
    // Last: any other `<API> failed (<code>)` keeps the API name and the code.
    (" failed (", ": збій ("),
];

/// An error summary in `lang`: the known phrases translated, every API name, number and
/// diagnostic code kept verbatim (a support request still finds the same code).
pub fn error_summary(lang: &str, msg: &str) -> String {
    if !is_uk(lang) {
        return msg.to_string();
    }
    let mut out = msg.to_string();
    for (en, uk) in ERRORS_UK {
        if out.contains(en) {
            out = out.replacen(en, uk, 1);
        }
    }
    out
}

/// `v` with `dec` decimals as `lang` writes it: a decimal comma in Ukrainian (`0,125`), a point
/// elsewhere. Diagnostic codes and JSON never go through this.
pub fn fmt_dec(lang: &str, v: f64, dec: usize) -> String {
    let s = format!("{v:.dec$}");
    if is_uk(lang) {
        s.replace('.', ",")
    } else {
        s
    }
}

/// Every `.` between two digits of `text` as `lang` writes a decimal (labels with numbers built
/// elsewhere, e.g. a `"1.5 ms"` from the shared timing code).
pub fn localize_decimals(lang: &str, text: &str) -> String {
    if !is_uk(lang) {
        return text.to_string();
    }
    let c: Vec<char> = text.chars().collect();
    c.iter()
        .enumerate()
        .map(|(i, &ch)| {
            let digit = |j: Option<usize>| j.and_then(|j| c.get(j)).is_some_and(char::is_ascii_digit);
            if ch == '.' && digit(i.checked_sub(1)) && digit(Some(i + 1)) {
                ','
            } else {
                ch
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Letters of Russian that Ukrainian never uses, both cases (escaped).
    const RUSSIAN_ONLY: [char; 8] = ['\u{44b}', '\u{44d}', '\u{451}', '\u{44a}', '\u{42b}', '\u{42d}', '\u{401}', '\u{42a}'];

    #[test]
    fn every_card_text_has_real_ukrainian() {
        let mut seen = std::collections::HashSet::new();
        for (en, uk) in UK {
            assert!(seen.insert(*en), "duplicate {en}");
            assert_ne!(en, uk, "{en}");
            assert!(!uk.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{uk}");
        }
        assert!(is_uk("uk_UA.UTF-8") && is_uk("uk") && !is_uk("en_US") && !is_uk("ukx"));
        assert_eq!(tr("uk", "Hz"), "Гц");
        assert_eq!(tr("en", "Hz"), "Hz");
    }

    #[test]
    fn error_summaries_translate_and_keep_their_codes() {
        let e = error_summary("uk", "Present failed (0x887A0001)");
        assert_eq!(e, "Present: збій (0x887A0001)");
        let e = error_summary("uk", "RegisterRawInputDevices failed (5): no mouse input can be read");
        assert_eq!(e, "RegisterRawInputDevices: збій (5): введення миші неможливо прочитати");
        let e = error_summary("uk", "Raw input window class failed (1410)");
        assert_eq!(e, "Збій класу вікна Raw Input (1410)");
        let e = error_summary("uk", "X11 connection lost: Broken pipe (os error 32)");
        assert!(e.starts_with("з’єднання з X11 втрачено: ") && e.ends_with("(os error 32)"), "{e}");
        assert_eq!(error_summary("en", "Present failed (0x887A0001)"), "Present failed (0x887A0001)");
        for (en, uk) in ERRORS_UK {
            assert_ne!(en, uk);
            assert!(!uk.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{uk}");
        }
    }

    #[test]
    fn decimals_follow_the_language() {
        assert_eq!(fmt_dec("uk", 0.125, 3), "0,125");
        assert_eq!(fmt_dec("uk_UA.UTF-8", 1499.96, 1), "1500,0");
        assert_eq!(fmt_dec("en", 0.125, 3), "0.125");
        assert_eq!(fmt_dec("uk", 42.0, 0), "42");
        assert_eq!(localize_decimals("uk", "p99 1.25 ms · E_X.1"), "p99 1,25 ms · E_X.1");
        assert_eq!(localize_decimals("en", "1.25 ms"), "1.25 ms");
    }

    #[test]
    fn no_russian_letters_in_the_sources() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            for (n, line) in text.lines().enumerate() {
                assert!(!line.chars().any(|c| RUSSIAN_ONLY.contains(&c)), "{}:{}", e.file_name().to_string_lossy(), n + 1);
            }
        }
    }
}
