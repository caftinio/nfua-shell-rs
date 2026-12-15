//! Step 3 curated Starter Packs, Browser Picker, and Essentials synced with `nfua-install`.
//!
//! Mirrors `nfua_welcome/starter.py`.

use crate::safety::{self, Refused};
use nfua_common_rs::paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::path::PathBuf;

pub const WEB_MIMES: &[&str] = &[
    "x-scheme-handler/http",
    "x-scheme-handler/https",
    "text/html",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserRow {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flatpak: Option<String>,
    pub desktops: Vec<String>,
    pub installed: bool,
    pub desktop: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StarterPack {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub apps: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppItem {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub source: String,
    pub kind: String,
    #[serde(default)]
    pub prominent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flatpak: Option<String>,
    pub installed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppCategory {
    pub id: String,
    pub title: String,
    pub items: Vec<AppItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StarterState {
    pub available: bool,
    pub packs: Vec<StarterPack>,
    pub browsers: Vec<BrowserRow>,
    pub categories: Vec<AppCategory>,
    pub can_set_default: bool,
    pub can_pin: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserChoice {
    pub id: String,
    pub set_default: bool,
    pub pin: bool,
}

pub fn default_browsers() -> Vec<BrowserRow> {
    vec![
        BrowserRow {
            id: "firefox".into(),
            title: "Firefox".into(),
            summary: "Mozilla's web browser (default on NFUA OS)".into(),
            source: "Flathub / Archive".into(),
            package: Some("firefox".into()),
            flatpak: Some("org.mozilla.firefox".into()),
            desktops: vec!["firefox.desktop".into(), "org.mozilla.firefox.desktop".into()],
            installed: false,
            desktop: None,
        },
        BrowserRow {
            id: "chrome".into(),
            title: "Google Chrome".into(),
            summary: "Google's web browser".into(),
            source: "Official .deb".into(),
            package: Some("google-chrome-stable".into()),
            flatpak: None,
            desktops: vec!["google-chrome.desktop".into()],
            installed: false,
            desktop: None,
        },
        BrowserRow {
            id: "brave".into(),
            title: "Brave".into(),
            summary: "Web browser that blocks ads and trackers".into(),
            source: "Flathub".into(),
            package: None,
            flatpak: Some("com.brave.Browser".into()),
            desktops: vec!["com.brave.Browser.desktop".into(), "brave-browser.desktop".into()],
            installed: false,
            desktop: None,
        },
        BrowserRow {
            id: "chromium".into(),
            title: "Chromium".into(),
            summary: "Open-source browser Chrome is built on".into(),
            source: "Flathub".into(),
            package: None,
            flatpak: Some("org.chromium.Chromium".into()),
            desktops: vec!["org.chromium.Chromium.desktop".into(), "chromium.desktop".into()],
            installed: false,
            desktop: None,
        },
        BrowserRow {
            id: "ungoogled-chromium".into(),
            title: "Ungoogled Chromium".into(),
            summary: "Chromium without background tracking".into(),
            source: "Flathub".into(),
            package: None,
            flatpak: Some("io.github.ungoogled_software.ungoogled_chromium".into()),
            desktops: vec!["io.github.ungoogled_software.ungoogled_chromium.desktop".into()],
            installed: false,
            desktop: None,
        },
    ]
}

pub fn default_packs() -> Vec<StarterPack> {
    vec![
        StarterPack {
            id: "gamer-pack".into(),
            title: "Gamer Starter Pack".into(),
            subtitle: "Steam, Discord, Classic Web Fonts (+ Heroic / GE-Proton optional below)".into(),
            apps: vec!["steam".into(), "discord".into(), "classic-web-fonts".into()],
        },
        StarterPack {
            id: "streamer-pack".into(),
            title: "Streamer / Creator Pack".into(),
            subtitle: "OBS Studio, VLC media player, GIMP, Classic Web Fonts".into(),
            apps: vec!["obs".into(), "vlc".into(), "gimp".into(), "classic-web-fonts".into()],
        },
    ]
}

fn default_categories() -> Vec<AppCategory> {
    vec![
        AppCategory {
            id: "essentials".into(),
            title: "Essentials & Media".into(),
            items: vec![
                AppItem {
                    id: "classic-web-fonts".into(),
                    title: "Classic Web Fonts".into(),
                    summary: "Classic serif and sans-serif web document fonts (recommended)".into(),
                    source: "Recommended".into(),
                    kind: "curated".into(),
                    prominent: true,
                    package: Some("ttf-mscorefonts-installer".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "obs".into(),
                    title: "OBS Studio".into(),
                    summary: "Record and stream your screen and games".into(),
                    source: "Archive".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("obs-studio".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "vlc".into(),
                    title: "VLC media player".into(),
                    summary: "Plays almost every video and audio file".into(),
                    source: "Archive".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("vlc".into()),
                    flatpak: None,
                    installed: false,
                },
            ],
        },
        AppCategory {
            id: "gaming".into(),
            title: "Gaming & Chat".into(),
            items: vec![
                AppItem {
                    id: "steam".into(),
                    title: "Steam".into(),
                    summary: "Valve's PC game store and compatibility runtime".into(),
                    source: "Archive".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("steam-installer".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "discord".into(),
                    title: "Discord".into(),
                    summary: "Voice, video and text chat for communities and friends".into(),
                    source: "Official .deb".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("discord".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "heroic".into(),
                    title: "Heroic Games Launcher".into(),
                    summary: "Plays your Epic, GOG and Amazon games".into(),
                    source: "Flathub".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: None,
                    flatpak: Some("com.heroicgameslauncher.hgl".into()),
                    installed: false,
                },
                AppItem {
                    id: "lutris".into(),
                    title: "Lutris".into(),
                    summary: "Open game manager for multiple storefronts and emulators".into(),
                    source: "Archive".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("lutris".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "mangohud".into(),
                    title: "MangoHud".into(),
                    summary: "FPS, frame times and GPU/CPU overlay for games".into(),
                    source: "Archive".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("mangohud".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "goverlay".into(),
                    title: "GOverlay".into(),
                    summary: "Graphical settings window for MangoHud and vkBasalt".into(),
                    source: "Archive".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("goverlay".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "ge-proton".into(),
                    title: "GE-Proton".into(),
                    summary: "Custom Proton compatibility layer for Steam and games".into(),
                    source: "Official".into(),
                    kind: "ge-proton".into(),
                    prominent: false,
                    package: None,
                    flatpak: None,
                    installed: false,
                },
            ],
        },
        AppCategory {
            id: "work".into(),
            title: "Work & Power Tools".into(),
            items: vec![
                AppItem {
                    id: "libreoffice".into(),
                    title: "LibreOffice".into(),
                    summary: "Documents, spreadsheets and presentations (.docx, .xlsx, .pptx)".into(),
                    source: "Archive".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("libreoffice".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "vscode".into(),
                    title: "Visual Studio Code".into(),
                    summary: "Code editor with extensions for every language".into(),
                    source: "Official .deb".into(),
                    kind: "program".into(),
                    prominent: false,
                    package: Some("code".into()),
                    flatpak: None,
                    installed: false,
                },
                AppItem {
                    id: "gimp".into(),
                    title: "GIMP".into(),
                    summary: "Full-featured image editor for photo retouching and artwork".into(),
                    source: "Archive".into(),
                    kind: "featured".into(),
                    prominent: false,
                    package: Some("gimp".into()),
                    flatpak: None,
                    installed: false,
                },
            ],
        },
    ]
}

fn all_known_ids() -> HashSet<String> {
    let mut set = HashSet::new();
    for b in default_browsers() {
        set.insert(b.id);
    }
    for cat in default_categories() {
        for it in cat.items {
            set.insert(it.id);
        }
    }
    set
}

pub fn app_title_source(id: &str) -> Option<(String, String)> {
    for cat in default_categories() {
        for it in cat.items {
            if it.id == id {
                return Some((it.title, it.source));
            }
        }
    }
    for b in default_browsers() {
        if b.id == id {
            return Some((b.title, b.source));
        }
    }
    None
}

pub fn normal_apps(ids: &[String]) -> Result<Vec<String>, String> {
    let known = all_known_ids();
    let mut out = Vec::new();
    for raw in ids {
        for tok in raw.split(|c: char| c == ',' || c.is_whitespace()) {
            let cid = tok.trim();
            if cid.is_empty() {
                continue;
            }
            if !known.contains(cid) {
                return Err(format!("unknown catalog app id: {cid:?}"));
            }
            if !out.iter().any(|x| x == cid) {
                out.push(cid.to_string());
            }
        }
    }
    Ok(out)
}

pub fn normal_browser(choice: Option<&BrowserChoice>) -> Result<Option<BrowserChoice>, String> {
    let Some(ch) = choice else {
        return Ok(None);
    };
    let bid = ch.id.trim();
    if bid.is_empty() {
        return Ok(None);
    }
    if !default_browsers().iter().any(|b| b.id == bid) {
        return Err(format!("unknown browser id: {bid:?}"));
    }
    Ok(Some(BrowserChoice {
        id: bid.to_string(),
        set_default: ch.set_default,
        pin: ch.pin,
    }))
}

fn application_dirs() -> Vec<PathBuf> {
    if let Some(ov) = safety::test_env("NFUA_WELCOME_APP_DIRS") {
        return env::split_paths(&ov).collect();
    }
    let mut dirs = Vec::new();
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".local/share"));
    dirs.push(data_home.join("applications"));
    dirs.push(data_home.join("flatpak/exports/share/applications"));
    if !safety::in_harness() {
        let data_dirs = env::var("XDG_DATA_DIRS")
            .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
        for base in env::split_paths(&data_dirs) {
            dirs.push(base.join("applications"));
        }
        dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    } else if let Ok(data_dirs) = env::var("XDG_DATA_DIRS") {
        for base in env::split_paths(&data_dirs) {
            dirs.push(base.join("applications"));
        }
    }
    dirs
}

pub fn find_desktop(desktops: &[String]) -> Option<String> {
    let dirs = application_dirs();
    for name in desktops {
        for d in &dirs {
            if d.join(name).is_file() {
                return Some(name.clone());
            }
        }
    }
    None
}

fn probe_json(cmd: &str, args: &[&str], timeout: u64) -> Option<Value> {
    let mut argv = vec![cmd];
    argv.extend_from_slice(args);
    let r = safety::run(&argv, timeout, true).ok()?;
    if r.code != 0 || r.stdout.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&r.stdout).ok()
}

fn installed_from_catalog(
    cat_data: Option<&Value>,
    gaming_data: Option<&Value>,
    ge_data: Option<&Value>,
) -> HashMap<String, bool> {
    let mut inst: HashMap<String, bool> = HashMap::new();
    if let Some(cd) = cat_data.and_then(|v| v.as_object()) {
        if let Some(cur) = cd.get("curated").and_then(|v| v.as_array()) {
            for e in cur {
                if let Some(eid) = e.get("id").and_then(|v| v.as_str()) {
                    inst.insert(
                        eid.to_string(),
                        e.get("installed").and_then(|v| v.as_bool()).unwrap_or(false),
                    );
                }
            }
        }
        if let Some(cats) = cd.get("categories").and_then(|v| v.as_array()) {
            for c in cats {
                if let Some(apps) = c.get("apps").and_then(|v| v.as_array()) {
                    for a in apps {
                        let val = a.get("installed").and_then(|v| v.as_bool()).unwrap_or(false);
                        if let Some(pid) = a.get("program_id").and_then(|v| v.as_str()) {
                            let entry = inst.entry(pid.to_string()).or_insert(false);
                            *entry = *entry || val;
                        }
                        if let Some(name) = a.get("name").and_then(|v| v.as_str()) {
                            let entry = inst.entry(name.to_string()).or_insert(false);
                            *entry = *entry || val;
                        }
                    }
                }
            }
        }
    }
    if let Some(gd) = gaming_data.and_then(|v| v.as_array()) {
        for sec in gd {
            if let Some(progs) = sec.get("programs").and_then(|v| v.as_array()) {
                for p in progs {
                    let val = p.get("installed").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(pid) = p.get("id").and_then(|v| v.as_str()) {
                        let e = inst.entry(pid.to_string()).or_insert(false);
                        *e = *e || val;
                    }
                    if let Some(pkg) = p.get("package").and_then(|v| v.as_str()) {
                        let e = inst.entry(pkg.to_string()).or_insert(false);
                        *e = *e || val;
                    }
                }
            }
        }
    }
    if let Some(ge) = ge_data.and_then(|v| v.as_object()) {
        inst.insert(
            "ge-proton".to_string(),
            ge.get("installed").and_then(|v| v.as_bool()).unwrap_or(false),
        );
    }
    inst
}

fn is_installed_map(
    id: &str,
    package: Option<&str>,
    flatpak: Option<&str>,
    map: &HashMap<String, bool>,
) -> bool {
    if map.get(id).copied().unwrap_or(false) {
        return true;
    }
    if let Some(p) = package {
        if map.get(p).copied().unwrap_or(false) {
            return true;
        }
    }
    if let Some(f) = flatpak {
        if map.get(f).copied().unwrap_or(false) {
            return true;
        }
    }
    false
}

fn safe_program(cmd: Option<PathBuf>) -> Option<PathBuf> {
    let p = cmd?;
    safety::check_program(&p).ok()?;
    Some(p)
}

/// Probe `.desktop` entries for the featured browser trio (`chrome`, `firefox`, `brave`)
/// without requiring `nfua-install` to be present.
pub fn detect_featured_browsers() -> Vec<BrowserRow> {
    let defaults = default_browsers();
    let mut rows = Vec::with_capacity(3);
    for id in ["chrome", "firefox", "brave"] {
        if let Some(mut b) = defaults.iter().find(|r| r.id == id).cloned() {
            let desktop = find_desktop(&b.desktops);
            b.installed = desktop.is_some();
            b.desktop = desktop;
            rows.push(b);
        }
    }
    rows
}

pub fn now() -> StarterState {
    let Some(cmd) = safety::app_command("nfua-install") else {
        return StarterState {
            available: false,
            packs: Vec::new(),
            browsers: Vec::new(),
            categories: Vec::new(),
            can_set_default: false,
            can_pin: false,
            error: Some("NFUA Store is not installed.".to_string()),
        };
    };
    let cs = cmd.to_string_lossy().into_owned();
    let cat_data = probe_json(&cs, &["--catalog", "--json"], 30);
    let gaming_data = probe_json(&cs, &["--gaming", "--json"], 30);
    let ge_data = probe_json(&cs, &["--ge-proton", "--json"], 15);
    let inst_map = installed_from_catalog(cat_data.as_ref(), gaming_data.as_ref(), ge_data.as_ref());

    let mut browsers = default_browsers();
    for b in &mut browsers {
        let desktop = find_desktop(&b.desktops);
        let inst = is_installed_map(&b.id, b.package.as_deref(), b.flatpak.as_deref(), &inst_map)
            || desktop.is_some();
        b.installed = inst;
        b.desktop = desktop;
    }

    let mut categories = default_categories();
    for cat in &mut categories {
        for it in &mut cat.items {
            it.installed =
                is_installed_map(&it.id, it.package.as_deref(), it.flatpak.as_deref(), &inst_map);
        }
    }

    StarterState {
        available: true,
        packs: default_packs(),
        browsers,
        categories,
        can_set_default: safe_program(safety::which("xdg-mime")).is_some(),
        can_pin: safe_program(safety::app_command("nfua-taskbar")).is_some(),
        error: None,
    }
}

pub fn launch_entry_argv(entry_id: &str) -> Option<Vec<String>> {
    launch_entries_argv(&[entry_id.to_string()])
}

/// Build an `nfua-install` command passing one or more validated starter app IDs cleanly.
pub fn launch_entries_argv(entry_ids: &[String]) -> Option<Vec<String>> {
    let known = all_known_ids();
    let mut valid = Vec::new();
    for raw in entry_ids {
        let id = raw.trim();
        if known.contains(id) && !valid.iter().any(|x| x == id) {
            valid.push(id.to_string());
        }
    }
    if valid.is_empty() {
        return None;
    }
    let cmd = safety::app_command("nfua-install")?;
    let mut argv = vec![
        cmd.to_string_lossy().into_owned(),
        "--page".to_string(),
        "browse".to_string(),
        "--entry".to_string(),
    ];
    argv.extend(valid);
    Some(argv)
}

pub fn launch_entry(entry_id: &str) -> Result<Value, Refused> {
    launch_entries(&[entry_id.to_string()])
}

/// Open NFUA Store with ALL selected starter apps (never silently dropping apps #2..#N).
pub fn launch_entries(entry_ids: &[String]) -> Result<Value, Refused> {
    safety::require()?;
    let known = all_known_ids();
    let mut valid = Vec::new();
    for raw in entry_ids {
        let id = raw.trim();
        if !known.contains(id) {
            return Ok(json!({
                "ok": false,
                "argv": Value::Null,
                "entry": id,
                "entries": entry_ids,
                "error": format!("unknown catalog entry id: {id:?}")
            }));
        }
        if !valid.iter().any(|x| x == id) {
            valid.push(id.to_string());
        }
    }
    if valid.is_empty() {
        return Ok(json!({ "ok": true, "argv": Value::Null, "entries": [] }));
    }
    let Some(argv) = launch_entries_argv(&valid) else {
        return Ok(json!({
            "ok": false,
            "argv": Value::Null,
            "entry": valid.first(),
            "entries": valid,
            "error": "NFUA Store is not installed."
        }));
    };
    match safety::spawn_detached(&argv) {
        Ok(()) => Ok(json!({
            "ok": true,
            "argv": argv,
            "entry": valid.first(),
            "entries": valid,
        })),
        Err(e) => Ok(json!({
            "ok": false,
            "argv": argv,
            "entry": valid.first(),
            "entries": valid,
            "error": e,
        })),
    }
}

pub fn is_browser_installed(browser_id: &str, state: Option<&StarterState>) -> bool {
    if let Some(st) = state {
        if let Some(b) = st.browsers.iter().find(|r| r.id == browser_id) {
            return b.installed;
        }
    }
    default_browsers()
        .iter()
        .find(|b| b.id == browser_id)
        .and_then(|b| find_desktop(&b.desktops))
        .is_some()
}

pub fn resolve_browser_desktop(browser_id: &str, state: Option<&StarterState>) -> Option<String> {
    if let Some(st) = state {
        if let Some(b) = st.browsers.iter().find(|r| r.id == browser_id) {
            if b.desktop.is_some() {
                return b.desktop.clone();
            }
        }
    }
    default_browsers()
        .iter()
        .find(|b| b.id == browser_id)
        .and_then(|b| find_desktop(&b.desktops))
}

pub fn plan_browser_actions(
    br: &BrowserChoice,
    state: Option<&StarterState>,
) -> Value {
    let title = default_browsers()
        .into_iter()
        .find(|b| b.id == br.id)
        .map(|b| b.title)
        .unwrap_or_else(|| br.id.clone());
    let installed = is_browser_installed(&br.id, state);
    let desktop = resolve_browser_desktop(&br.id, state);
    let mut actions = Vec::new();
    let mut notes = Vec::new();

    if br.set_default {
        if let (true, Some(ref desk), Some(xdg)) =
            (installed, &desktop, safe_program(safety::which("xdg-mime")))
        {
            let mut argv = vec![
                xdg.to_string_lossy().into_owned(),
                "default".to_string(),
                desk.clone(),
            ];
            argv.extend(WEB_MIMES.iter().map(|s| (*s).to_string()));
            actions.push(json!({ "kind": "default", "desktop": desk, "argv": argv }));
        } else if installed && desktop.is_none() {
            notes.push(format!(
                "No desktop launcher found for {title} to set as default."
            ));
        } else if !installed {
            notes.push(format!(
                "After installing {title} in NFUA Store, set it as default in Settings -> Default apps."
            ));
        }
    }
    if br.pin {
        if let (true, Some(ref desk), Some(tb)) = (
            installed,
            &desktop,
            safe_program(safety::app_command("nfua-taskbar")),
        ) {
            let argv = vec![
                tb.to_string_lossy().into_owned(),
                "--pin".to_string(),
                desk.clone(),
            ];
            actions.push(json!({ "kind": "pin", "desktop": desk, "argv": argv }));
        } else if installed && safe_program(safety::app_command("nfua-taskbar")).is_none() {
            notes.push(format!(
                "Taskbar is not installed; pin {title} later from Start."
            ));
        } else if !installed {
            notes.push(format!(
                "After installing {title} in NFUA Store, pin it to the taskbar from Start."
            ));
        }
    }

    json!({
        "id": br.id,
        "title": title,
        "installed": installed,
        "desktop": desktop,
        "set_default": br.set_default,
        "pin": br.pin,
        "actions": actions,
        "notes": notes,
    })
}

pub fn plan_apps(
    app_ids: &[String],
    browser_choice: Option<&BrowserChoice>,
    state: Option<&StarterState>,
) -> Result<Value, String> {
    let owned_st;
    let st = match state {
        Some(s) => s,
        None => {
            owned_st = now();
            &owned_st
        }
    };
    let ids = normal_apps(app_ids)?;
    let br = normal_browser(browser_choice)?;
    let mut installed_set = HashSet::new();
    for cat in &st.categories {
        for it in &cat.items {
            if it.installed {
                installed_set.insert(it.id.clone());
            }
        }
    }
    for b in &st.browsers {
        if b.installed {
            installed_set.insert(b.id.clone());
        }
    }

    let mut queued = Vec::new();
    let mut already = Vec::new();
    if let Some(ref b) = br {
        if let Some((title, source)) = app_title_source(&b.id) {
            if installed_set.contains(&b.id) || is_browser_installed(&b.id, Some(st)) {
                already.push(json!({ "id": b.id, "title": title, "source": source }));
            } else {
                queued.push(json!({
                    "id": b.id,
                    "title": title,
                    "source": source,
                    "argv": launch_entry_argv(&b.id),
                }));
            }
        }
    }
    for cid in &ids {
        if br.as_ref().map(|b| b.id.as_str()) == Some(cid.as_str()) {
            continue;
        }
        let Some((title, source)) = app_title_source(cid) else {
            continue;
        };
        if installed_set.contains(cid) {
            already.push(json!({ "id": cid, "title": title, "source": source }));
        } else {
            queued.push(json!({
                "id": cid,
                "title": title,
                "source": source,
                "argv": launch_entry_argv(cid),
            }));
        }
    }
    let browser_actions = br
        .as_ref()
        .map(|b| plan_browser_actions(b, Some(st)))
        .unwrap_or(Value::Null);
    Ok(json!({
        "available": st.available,
        "queued": queued,
        "already": already,
        "browser": browser_actions,
    }))
}

pub fn apply_browser_actions(
    br: &BrowserChoice,
    state: Option<&StarterState>,
) -> Result<Value, Refused> {
    safety::require()?;
    let p = plan_browser_actions(br, state);
    let mut done = Vec::new();
    let mut failed = Vec::new();
    if let Some(acts) = p.get("actions").and_then(|v| v.as_array()) {
        for act in acts {
            let kind = act.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let argv_s: Vec<String> = act
                .get("argv")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let argv_ref: Vec<&str> = argv_s.iter().map(String::as_str).collect();
            let r = safety::run(&argv_ref, 20, false)?;
            if r.code == 0 {
                done.push(kind.to_string());
            } else {
                let err = if !r.stderr.trim().is_empty() {
                    r.stderr.trim().to_string()
                } else {
                    format!("exit {}", r.code)
                };
                failed.push(json!({ "kind": kind, "error": err }));
            }
        }
    }
    Ok(json!({
        "ok": failed.is_empty(),
        "id": p.get("id").cloned().unwrap_or(Value::Null),
        "title": p.get("title").cloned().unwrap_or(Value::Null),
        "installed": p.get("installed").cloned().unwrap_or(json!(false)),
        "done": done,
        "failed": failed,
        "notes": p.get("notes").cloned().unwrap_or(json!([])),
    }))
}
