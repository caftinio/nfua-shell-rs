//! Device and OS names (pure text handling, tested on every host).

/// `\\?\HID#VID_3367&PID_1970&MI_00#7&2a&0&0000#{378de44c-…}` →
/// `HID\VID_3367&PID_1970&MI_00\7&2a&0&0000` (its key under `SYSTEM\CurrentControlSet\Enum`).
pub fn enum_key(device_path: &str) -> Option<String> {
    let p = device_path.strip_prefix("\\\\?\\").or_else(|| device_path.strip_prefix("\\??\\"))?;
    let parts: Vec<&str> = p.split('#').collect();
    (parts.len() >= 3 && parts[..3].iter().all(|s| !s.is_empty())).then(|| parts[..3].join("\\"))
}

/// `@msmouse.inf,%hid.mousedevice%;HID-compliant mouse` → `HID-compliant mouse`.
pub fn clean_desc(s: &str) -> String {
    let s = s.trim();
    let s = if s.starts_with('@') { s.rsplit_once(';').map_or(s, |(_, v)| v) } else { s };
    s.trim().to_string()
}

/// `Endgame Gear` + `Endgame Gear OP1w 4k` → `Endgame Gear OP1w 4k`; `Razer` + `Viper` → `Razer Viper`.
pub fn join_names(manufacturer: &str, product: &str) -> String {
    let (m, p) = (manufacturer.trim(), product.trim());
    if m.is_empty() || p.to_ascii_lowercase().starts_with(&m.to_ascii_lowercase()) {
        p.to_string()
    } else if p.is_empty() {
        m.to_string()
    } else {
        format!("{m} {p}")
    }
}

/// `Windows 11 Pro 24H2`: Windows 11 builds still say "Windows 10" in `ProductName`.
pub fn os_label(product: &str, display_version: &str, build: u32) -> String {
    let mut name = if product.trim().is_empty() { "Windows".to_string() } else { product.trim().to_string() };
    if build >= 22000 {
        name = name.replace("Windows 10", "Windows 11");
    }
    if !display_version.trim().is_empty() {
        name = format!("{name} {}", display_version.trim());
    }
    name
}

/// `name` when it contains at least one ASCII alphanumeric character (so online validation does
/// not strip localized Ukrainian/CJK names to empty), else `fallback`.
pub fn ascii_or_fallback(name: &str, fallback: &str) -> String {
    let trimmed = name.trim();
    if trimmed.chars().any(|c| c.is_ascii_alphanumeric()) {
        trimmed.to_string()
    } else {
        fallback.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_paths_descriptions_and_os_names() {
        assert_eq!(
            enum_key("\\\\?\\HID#VID_3367&PID_1970&MI_00#7&2a&0&0000#{378de44c-56ef-11d1-bc8c-00a0c91405dd}").as_deref(),
            Some("HID\\VID_3367&PID_1970&MI_00\\7&2a&0&0000")
        );
        assert_eq!(enum_key("garbage"), None);
        assert_eq!(clean_desc("@msmouse.inf,%hid.mousedevice%;HID-compliant mouse"), "HID-compliant mouse");
        assert_eq!(clean_desc("Pulsar X2"), "Pulsar X2");
        assert_eq!(join_names("Endgame Gear", "Endgame Gear OP1w 4k"), "Endgame Gear OP1w 4k");
        assert_eq!(join_names("Razer", "Viper V3"), "Razer Viper V3");
        assert_eq!(join_names("", "X2"), "X2");
        assert_eq!(os_label("Windows 10 Pro", "24H2", 26100), "Windows 11 Pro 24H2");
        assert_eq!(os_label("Windows 10 Pro", "22H2", 19045), "Windows 10 Pro 22H2");
        assert_eq!(os_label("", "", 1), "Windows");
        assert_eq!(ascii_or_fallback("", "Mouse"), "Mouse");
        assert_eq!(ascii_or_fallback("Миша", "Mouse"), "Mouse");
        assert_eq!(ascii_or_fallback("マウス", "Mouse"), "Mouse");
        assert_eq!(ascii_or_fallback("  Logitech G Pro  ", "Mouse"), "Logitech G Pro");
        assert_eq!(ascii_or_fallback("", "Basic Display Adapter"), "Basic Display Adapter");
    }
}
