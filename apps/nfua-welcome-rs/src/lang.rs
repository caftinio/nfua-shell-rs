//! Global 111-language picker and gated persistence backed by `nfua_common_rs::i18n`.
//!
//! Exposes all 111 supported global locales (Ukrainian, English, and 109 other
//! languages; Russian is strictly excluded), quick top-language pills, search
//! filtering, and agent-session / fence-guarded `persist_active_locale()` calls.

use crate::safety::{self, Refused};
use nfua_common_rs::i18n::{self, LocaleMeta, MsgKey, LOCALES};
#[cfg(test)]
use std::path::Path;

/// Quick top-language pills shown directly in Welcome.
#[cfg(test)]
pub const QUICK_LOCALE_CODES: [&str; 7] = ["en", "uk", "de", "fr", "es", "pl", "ja"];

/// Return all supported global locales from `nfua_common_rs::i18n::LOCALES`.
pub fn all_locales() -> &'static [LocaleMeta] {
    LOCALES
}

/// Return the 7 quick top-language entries in display order.
#[cfg(test)]
pub fn quick_locales() -> Vec<&'static LocaleMeta> {
    QUICK_LOCALE_CODES
        .iter()
        .filter_map(|code| i18n::find_locale(code))
        .collect()
}

/// Filter `LOCALES` by BCP-47 code, native autonym, or English display name (Unicode case-insensitive).
pub fn filter_locales(query: &str) -> Vec<&'static LocaleMeta> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return LOCALES.iter().collect();
    }
    LOCALES
        .iter()
        .filter(|m| {
            m.code.to_lowercase().contains(&q)
                || m.english_name.to_lowercase().contains(&q)
                || m.native_name.to_lowercase().contains(&q)
        })
        .collect()
}

/// Resolve a locale tag without touching disk (used for read-only / preview mode).
pub fn preview_locale(code: &str) -> Option<&'static LocaleMeta> {
    i18n::try_resolve_locale(code)
}

/// Translate `key` for an explicit canonical locale tag (falls back to `"en"`).
#[inline]
pub fn tr(lang: &str, key: MsgKey) -> &'static str {
    i18n::t_for(lang, key)
}

/// Fence-checked helper to write a validated non-Russian locale tag to `path`.
#[cfg(test)]
pub fn save_locale_fenced(path: &Path, code: &str) -> Result<&'static LocaleMeta, Refused> {
    let meta = i18n::try_resolve_locale(code)
        .ok_or_else(|| Refused(format!("unsupported locale: {code:?}")))?;
    safety::check_write(path)?;
    i18n::save_locale_to(path, meta.code).map_err(Refused)?;
    Ok(meta)
}

/// Validate `code`, enforce the automation / read-only gate and test fence, and
/// persist the active locale via `nfua_common_rs::i18n::persist_active_locale()`.
pub fn persist_locale(code: &str) -> Result<&'static LocaleMeta, Refused> {
    safety::require()?;
    let meta = i18n::try_resolve_locale(code)
        .ok_or_else(|| Refused(format!("unsupported locale: {code:?}")))?;
    let path = i18n::locale_file();
    safety::check_write(&path)?;
    i18n::persist_active_locale(meta.code).map_err(Refused)?;
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_111_locales_and_zero_russian() {
        let all = all_locales();
        assert_eq!(all.len(), 111, "must expose all 111 global languages");

        let quick: Vec<&str> = quick_locales().iter().map(|m| m.native_name).collect();
        assert_eq!(
            quick,
            vec![
                "English",
                "Українська",
                "Deutsch",
                "Français",
                "Español",
                "Polski",
                "日本語",
            ]
        );

        for m in all {
            let code_low = m.code.to_ascii_lowercase();
            assert!(!code_low.starts_with("ru"), "excluded locale code: {}", m.code);
            assert!(
                !m.english_name.to_ascii_lowercase().contains("russian"),
                "excluded english_name: {}",
                m.english_name
            );
            assert!(
                !m.native_name.to_lowercase().contains("рус"),
                "excluded native_name: {}",
                m.native_name
            );
        }
        assert!(preview_locale("ru").is_none());
        assert!(preview_locale("ru-RU").is_none());
        assert!(preview_locale("ru_RU.UTF-8").is_none());
    }

    #[test]
    fn filter_locales_matches_code_native_and_english() {
        assert_eq!(filter_locales("").len(), 111);
        assert!(filter_locales("ukrain").iter().any(|m| m.code == "uk"));
        assert!(filter_locales("Українська").iter().any(|m| m.code == "uk"));
        assert!(filter_locales("україн").iter().any(|m| m.code == "uk"));
        assert!(filter_locales("日本語").iter().any(|m| m.code == "ja"));
        assert!(filter_locales("pt-BR").iter().any(|m| m.code == "pt-BR"));
        assert!(filter_locales("russian").is_empty());
    }
}
