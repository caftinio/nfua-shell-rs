//! System Restore texts the shared catalog does not have, in Ukrainian.
//!
//! For `uk` the table below comes first; every other locale goes through the shared catalog
//! (English when it has no entry). Templates keep their `{when}` / `{desc}` placeholders.

use nfua_common_rs::i18n;

/// `(English, Українська)`.
pub const UK: &[(&str, &str)] = &[
    (
        "Restore to {when} ({desc}): programs installed after it are removed. Your files, games, logs and accounts stay. The current system is kept as an archived broken system, so you can undo.\n\nSave your work: the computer restarts once.",
        "Відновлення до {when} ({desc}): програми, встановлені після цієї точки, буде видалено. Ваші файли, ігри, журнали та облікові записи залишаться. Поточну систему буде збережено в архіві як пошкоджену, тож відновлення можна скасувати.\n\nЗбережіть свою роботу: комп'ютер перезапуститься один раз.",
    ),
    (
        "Restore to {when} ({desc}): programs installed after it are removed.\n\nSave your work: the computer restarts twice.",
        "Відновлення до {when} ({desc}): програми, встановлені після цієї точки, буде видалено.\n\nЗбережіть свою роботу: комп'ютер перезапуститься двічі.",
    ),
    (
        "The system was restored to {when}. Restart now to start it?",
        "Систему відновлено до {when}. Перезапустити зараз, щоб запустити її?",
    ),
    (
        "The restore to {when} runs when the computer starts. Restart now?",
        "Відновлення до {when} виконається під час запуску комп'ютера. Перезапустити зараз?",
    ),
    (
        "Disposable Sandbox Boot",
        "Одноразова пісочниця завантаження",
    ),
    (
        "Boot into a writable throwaway Btrfs copy of your system. The next restart returns cleanly to your untouched real system.",
        "Завантажтеся у тимчасову Btrfs-копію системи із записом. Наступне перезавантаження поверне вас до незміненої основної системи.",
    ),
    (
        "Requires a Btrfs @ root subvolume to create a disposable sandbox session.",
        "Потрібен кореневий Btrfs-підтом @ для створення одноразової пісочниці.",
    ),
    (
        "Boot into Sandbox...",
        "Увійти в пісочницю...",
    ),
    (
        "Running inside a disposable sandbox session. Changes made here are discarded on the next restart unless promoted.",
        "Запущено всередині одноразової пісочниці. Усі зміни буде скинуто після перезавантаження, якщо їх не закріпити.",
    ),
    (
        "Discard & Reboot",
        "Скинути й перезавантажити",
    ),
    (
        "Keep / Promote...",
        "Зберегти / Закріпити...",
    ),
    (
        "Start a 1-click disposable Btrfs sandbox?",
        "Запустити одноразову Btrfs-пісочницю?",
    ),
    (
        "Creates a writable @sandbox snapshot and arms a one-shot next-boot entry without changing your default boot entry. Rebooting again returns to your untouched system and cleans up the sandbox.",
        "Створить записуваний знімок @sandbox і налаштує одноразовий пункт завантаження, не змінюючи основний пункт завантаження. Наступне перезавантаження поверне вас до незміненої системи та прибере пісочницю.",
    ),
    (
        "Discard all sandbox changes and reboot to your real system?",
        "Скинути всі зміни в пісочниці та повернутися до основної системи?",
    ),
    (
        "All system changes made in this disposable sandbox will be discarded and the temporary snapshot will be cleaned up automatically on your next normal boot.",
        "Усі зміни системи в цій пісочниці буде скасовано, а тимчасовий знімок автоматично видалиться під час наступного звичайного завантаження.",
    ),
    (
        "Promote disposable sandbox to replace your real system?",
        "Закріпити пісочницю замість основної системи?",
    ),
    (
        "WARNING: Promoting this sandbox replaces your live @ root subvolume. Back up important files first. Your previous @ root will be archived as a @pre-sandbox backup so you can still roll back.",
        "УВАГА: закріплення цієї пісочниці замінить основний кореневий підтом @. Спершу зробіть резервну копію важливих файлів. Попередній підтом @ буде заархівовано як резервну копію @pre-sandbox для можливого відкату.",
    ),
    (
        "Yes, promote sandbox",
        "Так, закріпити пісочницю",
    ),
];

/// Translate `en` for `locale`.
pub fn tr_locale(locale: &str, en: &'static str) -> &'static str {
    if i18n::resolve_locale(locale).code == "uk" {
        if let Some((_, uk)) = UK.iter().find(|(e, _)| *e == en) {
            return uk;
        }
    }
    i18n::tr_locale(locale, en)
}

/// The window has full sentences for these languages; the rest get a short form built from the
/// shared catalog.
pub fn has_own_words(locale: &str) -> bool {
    matches!(i18n::resolve_locale(locale).code, "en" | "uk")
}

/// `template` for `locale` with `{when}` and `{desc}` filled in.
pub fn fill(locale: &str, template: &'static str, when: &str, desc: &str) -> String {
    tr_locale(locale, template).replace("{when}", when).replace("{desc}", desc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_string_has_a_real_ukrainian_text() {
        let mut seen = std::collections::HashSet::new();
        for (en, uk) in UK {
            assert!(seen.insert(*en), "duplicate {en}");
            assert_ne!(en, uk, "{en} is not translated");
            // Letters that exist in Russian but never in Ukrainian.
            assert!(!uk.chars().any(|c| "ыэёъЫЭЁЪ".contains(c)), "{uk}");
            // Same placeholders, same paragraph breaks.
            for ph in ["{when}", "{desc}", "\n\n"] {
                assert_eq!(en.matches(ph).count(), uk.matches(ph).count(), "{ph} in {uk}");
            }
        }
        let s = fill("uk_UA.UTF-8", UK[2].0, "09.12.2026 21:14", "x");
        assert_eq!(s, "Систему відновлено до 09.12.2026 21:14. Перезапустити зараз, щоб запустити її?");
        assert!(fill("en", UK[2].0, "a", "b").starts_with("The system was restored to a."));
    }

    #[test]
    fn every_tr_call_in_the_sources_is_in_the_table() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        let mut missing = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap();
            let mut rest = text.as_str();
            while let Some(i) = rest.find("tr(\"") {
                // `tr(` must not be the end of a longer name.
                let prev = rest[..i].chars().last();
                rest = &rest[i + 4..];
                if prev.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let Some(end) = rest.find("\")") else { break };
                let lit = &rest[..end];
                let local = UK.iter().any(|(e, _)| *e == lit);
                if !lit.contains('\\') && !local && i18n::tr_dyn_locale("uk", lit) == lit {
                    missing.push(format!("{}: {lit}", e.file_name().to_string_lossy()));
                }
            }
        }
        assert!(missing.is_empty(), "untranslated: {missing:#?}");
    }

    /// Every template used by the window is in the table, so Ukrainian never falls back to English.
    #[test]
    fn the_windows_templates_are_all_translated() {
        let ui = include_str!("ui.rs");
        let mut n = 0;
        for (en, _) in UK {
            let escaped = en.replace('\n', "\\n");
            assert!(ui.contains(&format!("\"{escaped}\"")), "unused: {en}");
            n += 1;
        }
        assert_eq!(n, UK.len());
    }
}
