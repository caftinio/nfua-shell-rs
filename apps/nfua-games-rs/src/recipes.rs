//! Per-game prebake recipes: settings a game needs on disk *before* it starts.
//!
//! Overwatch (Steam app `2357570`, or a Battle.net / local install) starts in DirectX 11 under
//! Proton, which stutters badly. It ignores `-d3d12` on the command line; it needs:
//!
//! 1. GE-Proton as its compatibility tool (Steam: `config/config.vdf` →
//!    `CompatToolMapping` → `"2357570"`; local installs pick GE-Proton at setup), and
//! 2. `[Render.13]` in `Documents/Overwatch/Settings/Settings_v0.ini` inside its prefix:
//!    `GraphicsAPI = "Dx12"` plus Borderless Windowed (`FullscreenWindow = "1"`,
//!    `FullscreenWindowEnabled = "0"`, `WindowedFullscreen = "1"`), which avoids the
//!    NVIDIA X11 DX12 Exclusive Fullscreen Alt+Tab swapchain FPS drop and crash.
//!
//! Everything here takes explicit paths (a Steam root, a prefix), so the tests run on
//! temporary folders. The callers apply the automation gate: in a gated session they only
//! call [`run_prebake`] with `dry_run = true`, which reads but never writes.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::library::Game;
use crate::vdf::{self, VdfNode};

/// Steam app id of Overwatch.
pub const OVERWATCH_APPID: &str = "2357570";

/// The warning shown when no GE-Proton is installed (non-fatal: the game still starts).
pub const GE_MISSING: &str =
    "GE-Proton is not installed — install GE-Proton from NFUA App Store for best stability";

/// The chip / line shown in "Will apply on Play".
pub const PREBAKE_ITEM: &str = "Auto-prebake: GE-Proton + DirectX 12 + Borderless Windowed (Settings_v0.ini)";
/// The same line when GE-Proton is missing (only Settings_v0.ini can be prebaked).
pub const PREBAKE_ITEM_NO_GE: &str = "Auto-prebake: DirectX 12 + Borderless Windowed (Settings_v0.ini) · GE-Proton missing";

const INI_SECTION: &str = "Render.13";
const INI_ENTRIES: [(&str, &str); 4] = [
    ("GraphicsAPI", "Dx12"),
    ("FullscreenWindow", "1"),
    ("FullscreenWindowEnabled", "0"),
    ("WindowedFullscreen", "1"),
];
const INI_SUMMARY: &str = "DirectX 12 + Borderless Windowed";
const SETTINGS_REL: &str = "Documents/Overwatch/Settings/Settings_v0.ini";
const MAPPING_PATH: [&str; 5] = ["InstallConfigStore", "Software", "Valve", "Steam", "CompatToolMapping"];
/// Steam's priority for a per-game choice made in a game's Properties.
const PER_GAME_PRIORITY: &str = "250";

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// True for Overwatch: Steam app `2357570`, or any name / program path that says "overwatch"
/// (`Overwatch`, `Overwatch®`, `Overwatch 2`, `Overwatch.exe`, any case).
pub fn is_overwatch(steam_app_id: Option<&str>, names: &[&str]) -> bool {
    steam_app_id.map(str::trim) == Some(OVERWATCH_APPID)
        || names.iter().any(|n| n.to_lowercase().contains("overwatch"))
}

/// [`is_overwatch`] for a library entry.
pub fn is_overwatch_game(g: &Game) -> bool {
    let app = (matches!(g.source.as_str(), "steam" | "shortcut") && !g.appid.is_empty()).then_some(g.appid.as_str());
    let mut names: Vec<&str> = vec![g.name.as_str(), g.exe.as_str()];
    names.extend(g.launch.iter().map(String::as_str));
    if g.source != "steam" {
        names.push(g.id.as_str());
    }
    is_overwatch(app, &names)
}

// ---------------------------------------------------------------------------
// Settings_v0.ini
// ---------------------------------------------------------------------------

fn section_name(line: &str) -> Option<&str> {
    let t = line.trim().trim_start_matches('\u{feff}').trim();
    t.strip_prefix('[')?.strip_suffix(']').map(str::trim)
}

fn key_value(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once('=')?;
    Some((k.trim().trim_start_matches('\u{feff}'), v.trim()))
}

fn value_matches(value: &str, want: &str) -> bool {
    value.trim().trim_matches('"').trim().eq_ignore_ascii_case(want)
}

/// `existing` with `[Render.13]` holding DirectX 12 + Borderless Windowed (`GraphicsAPI = "Dx12"`,
/// `FullscreenWindow = "1"`, `FullscreenWindowEnabled = "0"`, `WindowedFullscreen = "1"`);
/// `None` when every required entry is already set.
/// Every other line keeps its bytes; the file's own line ending (CRLF or LF) is used for new lines.
pub fn dx12_ini_text(existing: &str) -> Option<String> {
    let eol = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = existing.split_inclusive('\n').collect();
    let ending = |l: &str| -> &'static str {
        if l.ends_with("\r\n") {
            "\r\n"
        } else if l.ends_with('\n') {
            "\n"
        } else {
            ""
        }
    };

    let mut out = String::with_capacity(existing.len() + 128);
    let mut in_section = false;
    let mut header_at: Option<usize> = None; // byte offset in `out` just after the header line
    let mut seen = [false; INI_ENTRIES.len()];
    let mut changed = false;
    for l in &lines {
        if let Some(name) = section_name(l) {
            in_section = name.eq_ignore_ascii_case(INI_SECTION);
            out.push_str(l);
            if in_section && header_at.is_none() {
                if ending(l).is_empty() {
                    out.push_str(eol);
                }
                header_at = Some(out.len());
            }
            continue;
        }
        if in_section {
            if let Some((k, v)) = key_value(l) {
                if let Some((idx, &(canon_k, want_v))) = INI_ENTRIES
                    .iter()
                    .enumerate()
                    .find(|(_, (key, _))| k.eq_ignore_ascii_case(key))
                {
                    if seen[idx] {
                        // A duplicate key inside [Render.13] would be ambiguous: dropped.
                        changed = true;
                        continue;
                    }
                    seen[idx] = true;
                    if !value_matches(v, want_v) {
                        let indent: String = l.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                        let end = ending(l);
                        out.push_str(&format!(
                            "{indent}{canon_k} = \"{want_v}\"{}",
                            if end.is_empty() { eol } else { end }
                        ));
                        changed = true;
                        continue;
                    }
                }
            }
        }
        out.push_str(l);
    }

    let mut missing = String::new();
    for (idx, &(canon_k, want_v)) in INI_ENTRIES.iter().enumerate() {
        if !seen[idx] {
            missing.push_str(&format!("{canon_k} = \"{want_v}\"{eol}"));
        }
    }
    if !missing.is_empty() {
        match header_at {
            Some(at) => out.insert_str(at, &missing),
            None => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push_str(eol);
                }
                if !out.trim().is_empty() {
                    out.push_str(eol);
                }
                out.push_str(&format!("[{INI_SECTION}]{eol}{missing}"));
            }
        }
        changed = true;
    }
    changed.then_some(out)
}

/// Makes `path` hold `[Render.13] GraphicsAPI = "Dx12"`: creates the parent folders and the
/// file when missing, otherwise updates it in place (atomic write, other lines untouched).
/// `Ok(true)` = created or changed, `Ok(false)` = already Dx12.
pub fn ensure_dx12_settings_ini(path: &Path) -> Result<bool, String> {
    let existing = match fs::read(path) {
        Ok(b) => String::from_utf8(b).map_err(|_| format!("{} is not a text file", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let Some(new_text) = dx12_ini_text(&existing) else {
        return Ok(false);
    };
    let dir = path.parent().ok_or("the settings file has no folder")?;
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    atomic_write(path, new_text.as_bytes())?;
    Ok(true)
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.nfua-tmp-{}", std::process::id()));
    fs::write(&tmp, data).map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

/// Where Overwatch keeps `Settings_v0.ini` in a prefix.
///
/// `prefix` may be a Proton compat folder (`<prefix>/pfx/drive_c`), a Wine prefix
/// (`<prefix>/drive_c`) or a `pfx` folder itself. A Proton prefix that does not exist yet
/// (fresh install) gets the Proton layout. The Windows user is `steamuser` when that folder
/// exists (Proton), else `user` (a plain Wine prefix's own user) when its folder exists,
/// else the only other user folder, else `steamuser`.
pub fn settings_ini_path(prefix: &Path, user: Option<&str>) -> PathBuf {
    let root = if prefix.join("drive_c").is_dir() {
        prefix.to_path_buf()
    } else if prefix.join("pfx").is_dir() || prefix.file_name().is_none_or(|n| n != "pfx") {
        prefix.join("pfx")
    } else {
        prefix.to_path_buf()
    };
    let users = root.join("drive_c/users");
    let mut who = "steamuser".to_string();
    if !users.join("steamuser").is_dir() {
        if let Some(u) = user.filter(|u| !u.is_empty() && users.join(u).is_dir()) {
            who = u.to_string();
        } else if let Ok(rd) = fs::read_dir(&users) {
            let mut others: Vec<String> = rd
                .flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !matches!(n.to_ascii_lowercase().as_str(), "public" | "default" | "all users"))
                .collect();
            others.sort();
            if others.len() == 1 {
                who = others.remove(0);
            }
        }
    }
    users.join(who).join(SETTINGS_REL)
}

// ---------------------------------------------------------------------------
// GE-Proton for Steam
// ---------------------------------------------------------------------------

/// An installed GE-Proton build: the name Steam knows it by, and its folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeTool {
    pub name: String,
    pub dir: PathBuf,
}

/// True for a GE-Proton tool name (`GE-Proton10-34`, `GE-Proton9-27`, …).
pub fn is_ge_name(name: &str) -> bool {
    name.trim().to_ascii_lowercase().starts_with("ge-proton")
}

/// The name Steam knows a tool folder by (`compatibilitytool.vdf`), else the folder's own name.
pub fn tool_name(dir: &Path) -> String {
    let named = vdf::load_vdf(&dir.join("compatibilitytool.vdf"))
        .get_path(&["compatibilitytools", "compat_tools"])
        .and_then(VdfNode::as_map)
        .and_then(|m| m.first().map(|(k, _)| k.clone()))
        .filter(|n| !n.is_empty());
    named.unwrap_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().into_owned())
}

fn version_key(name: &str) -> Vec<u32> {
    name.split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// Every GE-Proton in `<steam_root>/compatibilitytools.d`, newest first.
pub fn ge_tools(steam_root: &Path) -> Vec<GeTool> {
    let Ok(rd) = fs::read_dir(steam_root.join("compatibilitytools.d")) else {
        return Vec::new();
    };
    let mut out: Vec<GeTool> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| p.file_name().is_some_and(|n| is_ge_name(&n.to_string_lossy())))
        .map(|dir| GeTool { name: tool_name(&dir), dir })
        .filter(|t| is_ge_name(&t.name))
        .collect();
    out.sort_by(|a, b| {
        let ka = version_key(&a.dir.file_name().unwrap_or_default().to_string_lossy());
        let kb = version_key(&b.dir.file_name().unwrap_or_default().to_string_lossy());
        kb.cmp(&ka).then_with(|| b.name.cmp(&a.name))
    });
    out
}

/// The newest installed GE-Proton.
pub fn newest_ge_proton(steam_root: &Path) -> Option<GeTool> {
    ge_tools(steam_root).into_iter().next()
}

/// The tool `app_id` is mapped to in `config.vdf` text (`None` when unset).
pub fn compat_mapping(text: &str, app_id: &str) -> Option<String> {
    let mut path: Vec<&str> = MAPPING_PATH.to_vec();
    path.extend([app_id, "name"]);
    vdf::parse_vdf(text)
        .get_path(&path)
        .and_then(VdfNode::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(String::from)
}

/// `raw` (`config.vdf`) with `CompatToolMapping → app_id` set to `tool`; every other byte stays.
pub fn set_compat_mapping(raw: &[u8], app_id: &str, tool: &str) -> Result<Vec<u8>, String> {
    if tool.is_empty() || tool.contains(['"', '\\', '\n', '{', '}']) {
        return Err("invalid compatibility tool name".into());
    }
    if !app_id.chars().all(|c| c.is_ascii_digit()) || app_id.is_empty() {
        return Err("invalid Steam app id".into());
    }
    // "0" is Steam's global default for every title: it keeps its own fallback priority ("75",
    // set and healed by the installer) and must never get the per-game "250".
    if app_id.trim_start_matches('0').is_empty() {
        return Err("the global default \"0\" is not a per-game mapping".into());
    }
    let bad = || "Steam's config.vdf could not be edited (unexpected layout)".to_string();
    let mut buf = raw.to_vec();
    let parsed = vdf::parse_vdf(&String::from_utf8_lossy(&buf));
    if parsed.get_path(&MAPPING_PATH).and_then(VdfNode::as_map).is_none() {
        // The editor adds one missing block level at a time: open CompatToolMapping with a
        // placeholder line, add the game's block, then drop the placeholder.
        const HOLD: &str = "nfua-prebake-placeholder";
        buf = vdf::edit_vdf_set_value(&buf, &MAPPING_PATH, HOLD, Some("")).ok_or_else(bad)?;
        let mut game: Vec<&str> = MAPPING_PATH.to_vec();
        game.push(app_id);
        buf = vdf::edit_vdf_set_value(&buf, &game, "name", Some(tool)).ok_or_else(bad)?;
        buf = vdf::edit_vdf_set_value(&buf, &MAPPING_PATH, HOLD, None).ok_or_else(bad)?;
    }
    let mut game: Vec<&str> = MAPPING_PATH.to_vec();
    game.push(app_id);
    for (k, v) in [("name", tool), ("config", ""), ("priority", PER_GAME_PRIORITY)] {
        buf = vdf::edit_vdf_set_value(&buf, &game, k, Some(v)).ok_or_else(bad)?;
    }
    if compat_mapping(&String::from_utf8_lossy(&buf), app_id).as_deref() != Some(tool) {
        return Err(bad());
    }
    Ok(buf)
}

/// What the GE-Proton step does (or would do).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeOutcome {
    /// The mapping is (or would be) set to `tool`; `previous` was there before.
    Set { tool: String, previous: Option<String> },
    /// Already mapped to an installed GE-Proton.
    Already(String),
    /// No GE-Proton is installed: nothing changed.
    Missing,
}

/// Every `config.vdf` Steam may read for this install, resolved to its real file (symlinks
/// followed) and without duplicates: `~/.steam/root` first (the link Steam keeps to its active
/// install), then `steam_root`, then the other usual places (`~/.steam/steam`,
/// `~/.steam/debian-installation`, `~/.local/share/Steam`). Only files that exist are listed;
/// when none does, `steam_root/config/config.vdf` alone (so the read error is reported).
pub fn steam_config_files(steam_root: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(h) = home {
        cands.push(h.join(".steam/root/config/config.vdf"));
    }
    cands.push(steam_root.join("config/config.vdf"));
    if let Some(h) = home {
        for rel in [".steam/steam", ".steam/debian-installation", ".local/share/Steam"] {
            cands.push(h.join(rel).join("config/config.vdf"));
        }
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for c in cands {
        if !c.is_file() {
            continue;
        }
        let real = fs::canonicalize(&c).unwrap_or(c);
        if !out.contains(&real) {
            out.push(real);
        }
    }
    if out.is_empty() {
        out.push(steam_root.join("config/config.vdf"));
    }
    out
}

/// One `config.vdf` and whether it still needs the per-game mapping.
struct CfgState {
    path: PathBuf,
    raw: Vec<u8>,
    needs: bool,
}

/// The per-game entry (`"<app_id>"` under `CompatToolMapping`) is the only thing that counts:
/// the global `"0"` default is never enough, because Steam applies a game's own high-priority
/// developer mapping (for Overwatch: AppID 3086180, which fails with "Invalid platform") over
/// the global default. Only an explicit per-game GE-Proton entry overrides it.
fn decide_ge(steam_root: &Path, configs: &[PathBuf], app_id: &str) -> Result<(GeOutcome, Vec<CfgState>), String> {
    let tools = ge_tools(steam_root);
    let Some(newest) = tools.first() else {
        return Ok((GeOutcome::Missing, Vec::new()));
    };
    let own;
    let configs = if configs.is_empty() {
        own = [steam_root.join("config/config.vdf")];
        &own[..]
    } else {
        configs
    };
    let mut states = Vec::new();
    let mut first_current: Option<String> = None;
    let mut first_previous: Option<Option<String>> = None;
    for cfg in configs {
        let raw = fs::read(cfg).map_err(|e| format!("Steam's config.vdf could not be read ({}: {e})", cfg.display()))?;
        let current = compat_mapping(&String::from_utf8_lossy(&raw), app_id);
        let ok = current
            .as_deref()
            .is_some_and(|cur| is_ge_name(cur) && tools.iter().any(|t| t.name.eq_ignore_ascii_case(cur)));
        if ok && first_current.is_none() {
            first_current = current.clone();
        }
        if !ok && first_previous.is_none() {
            first_previous = Some(current);
        }
        states.push(CfgState {
            path: cfg.clone(),
            raw,
            needs: !ok,
        });
    }
    let outcome = match first_previous {
        None => GeOutcome::Already(first_current.unwrap_or_default()),
        Some(previous) => GeOutcome::Set {
            tool: newest.name.clone(),
            previous,
        },
    };
    Ok((outcome, states))
}

/// What [`ensure_steam_ge_proton`] would do, without writing anything.
#[cfg(test)]
pub fn plan_steam_ge_proton(steam_root: &Path, app_id: &str) -> Result<GeOutcome, String> {
    plan_steam_ge_proton_in(steam_root, &[], app_id)
}

/// [`plan_steam_ge_proton`] over explicit `config.vdf` files (see [`steam_config_files`]);
/// an empty list means `steam_root/config/config.vdf`.
pub fn plan_steam_ge_proton_in(steam_root: &Path, configs: &[PathBuf], app_id: &str) -> Result<GeOutcome, String> {
    decide_ge(steam_root, configs, app_id).map(|(o, _)| o)
}

/// Maps `app_id` explicitly (`"priority" "250"`) to the newest installed GE-Proton in Steam's
/// `config/config.vdf`, unless that file already maps it to an installed GE-Proton. A global
/// `"0"` GE-Proton default never counts (see [`decide_ge`]). The first change keeps the
/// untouched file next to it (`config.vdf.nfua-prebake.bak`); the write is atomic. Steam must be
/// closed (it rewrites the file on exit); the caller checks that.
#[cfg(test)]
pub fn ensure_steam_ge_proton(steam_root: &Path, app_id: &str) -> Result<GeOutcome, String> {
    ensure_steam_ge_proton_in(steam_root, &[], app_id)
}

/// [`ensure_steam_ge_proton`] over every given `config.vdf` (see [`steam_config_files`]).
pub fn ensure_steam_ge_proton_in(steam_root: &Path, configs: &[PathBuf], app_id: &str) -> Result<GeOutcome, String> {
    let (outcome, states) = decide_ge(steam_root, configs, app_id)?;
    if let GeOutcome::Set { tool, .. } = &outcome {
        for st in states.iter().filter(|s| s.needs) {
            let new = set_compat_mapping(&st.raw, app_id, tool)?;
            let bak = st.path.with_file_name("config.vdf.nfua-prebake.bak");
            if !bak.exists() {
                fs::write(&bak, &st.raw).map_err(|e| format!("{}: {e}", bak.display()))?;
            }
            atomic_write(&st.path, &new)?;
        }
    }
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// The whole prebake for one start / install
// ---------------------------------------------------------------------------

/// Where to prebake.
#[derive(Debug, Clone, Default)]
pub struct PrebakeTarget {
    /// Steam app id (Steam games only: the GE-Proton mapping is a Steam setting).
    pub steam_app_id: Option<String>,
    pub steam_root: Option<PathBuf>,
    /// Steam is running: it would overwrite `config.vdf` on exit, so the mapping is not written.
    pub steam_running: bool,
    /// The `config.vdf` files to check / write (see [`steam_config_files`]); empty means
    /// `steam_root/config/config.vdf`.
    pub steam_configs: Vec<PathBuf>,
    /// Proton compat folder or Wine prefix.
    pub prefix: Option<PathBuf>,
    /// The Windows user name to try in a plain Wine prefix.
    pub user: Option<String>,
}

/// What the prebake did (or, in a dry run, would do).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrebakeReport {
    pub dry_run: bool,
    pub steps: Vec<String>,
    pub warnings: Vec<String>,
    /// Something was (or would be) written.
    pub changed: bool,
    /// The GE-Proton the game uses, when known.
    pub ge_tool: Option<String>,
}

impl PrebakeReport {
    pub fn to_json(&self) -> Value {
        json!({
            "recipe": "overwatch-dx12",
            "dry_run": self.dry_run,
            "steps": self.steps,
            "warnings": self.warnings,
            "changed": self.changed,
            "ge_proton": self.ge_tool,
        })
    }

    /// The one-line summary for "Will apply on Play" / the launch status.
    pub fn item(&self) -> &'static str {
        if self.warnings.iter().any(|w| w == GE_MISSING) {
            PREBAKE_ITEM_NO_GE
        } else {
            PREBAKE_ITEM
        }
    }
}

/// GE-Proton mapping (Steam) + `Settings_v0.ini` DirectX 12. `dry_run` reads only.
/// Every failure is a warning: the game is never blocked by a prebake step.
pub fn run_prebake(t: &PrebakeTarget, dry_run: bool) -> PrebakeReport {
    let mut r = PrebakeReport {
        dry_run,
        ..Default::default()
    };

    // 1. GE-Proton (Steam's per-game compatibility tool).
    if let Some(app) = t.steam_app_id.as_deref() {
        match t.steam_root.as_deref() {
            None => r.warnings.push("Steam was not found: the GE-Proton choice is skipped.".into()),
            Some(root) => {
                let planned = plan_steam_ge_proton_in(root, &t.steam_configs, app);
                match planned {
                    Ok(GeOutcome::Missing) => r.warnings.push(GE_MISSING.into()),
                    Ok(GeOutcome::Already(tool)) => {
                        r.steps.push(format!("Steam compatibility tool for {app}: {tool} (already set)"));
                        r.ge_tool = Some(tool);
                    }
                    Ok(GeOutcome::Set { tool, previous }) => {
                        let was = previous.map(|p| format!(" (was {p})")).unwrap_or_default();
                        let step = format!("Set Steam compatibility tool for {app} to {tool}{was} in config/config.vdf");
                        if dry_run {
                            r.steps.push(step);
                            r.changed = true;
                            r.ge_tool = Some(tool);
                        } else if t.steam_running {
                            r.warnings.push(format!(
                                "Steam is running: {tool} is chosen for this game the next time it starts with Steam closed (or pick it in the game's Properties → Compatibility)."
                            ));
                        } else {
                            match ensure_steam_ge_proton_in(root, &t.steam_configs, app) {
                                Ok(GeOutcome::Set { tool, .. }) => {
                                    r.steps.push(step);
                                    r.changed = true;
                                    r.ge_tool = Some(tool);
                                }
                                Ok(GeOutcome::Already(tool)) => r.ge_tool = Some(tool),
                                Ok(GeOutcome::Missing) => r.warnings.push(GE_MISSING.into()),
                                Err(e) => r.warnings.push(format!("GE-Proton could not be chosen: {e}")),
                            }
                        }
                    }
                    Err(e) => r.warnings.push(format!("GE-Proton could not be chosen: {e}")),
                }
            }
        }
    }

    // 2. DirectX 12 in Settings_v0.ini.
    match t.prefix.as_deref() {
        None => r.warnings.push("The game's prefix is not known yet: DirectX 12 is set at the next start.".into()),
        Some(prefix) => {
            let ini = settings_ini_path(prefix, t.user.as_deref());
            let current = fs::read_to_string(&ini).unwrap_or_default();
            let fresh = !ini.is_file();
            let shown = ini.display();
            if dx12_ini_text(&current).is_none() {
                r.steps.push(format!("{INI_SUMMARY} in [{INI_SECTION}] of {shown} (already set)"));
            } else {
                let step = if fresh {
                    format!("Create {shown} with [{INI_SECTION}] {INI_SUMMARY}")
                } else {
                    format!("Set [{INI_SECTION}] {INI_SUMMARY} in {shown}")
                };
                if dry_run {
                    r.steps.push(step);
                    r.changed = true;
                } else {
                    match ensure_dx12_settings_ini(&ini) {
                        Ok(ch) => {
                            r.steps.push(step);
                            r.changed |= ch;
                        }
                        Err(e) => r.warnings.push(format!("DirectX 12 could not be set: {e}")),
                    }
                }
            }
        }
    }
    r
}

/// Every Steam library folder listed in `<steam_root>/steamapps/libraryfolders.vdf` (and
/// `config/libraryfolders.vdf`), `steam_root` itself first.
pub fn steam_library_paths(steam_root: &Path) -> Vec<PathBuf> {
    let mut out = vec![steam_root.to_path_buf()];
    for rel in ["steamapps/libraryfolders.vdf", "config/libraryfolders.vdf"] {
        let data = vdf::load_vdf(&steam_root.join(rel));
        let Some(lf) = data.get_path(&["libraryfolders"]).and_then(VdfNode::as_map) else {
            continue;
        };
        for (_, e) in lf {
            if let Some(p) = e.get_str("path").map(str::trim).filter(|p| !p.is_empty()) {
                let p = PathBuf::from(p);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// The Steam compat folder (`…/steamapps/compatdata/<app>`) of a Steam game, also before its
/// first start (when Steam has not made it yet). In this order:
/// 1. the `steamapps` folder that holds the game's install folder
///    (`<lib>/steamapps/common/<game>` → `<lib>/steamapps/compatdata/<app>`),
/// 2. the game's library folder (`<library>/steamapps/compatdata/<app>`),
/// 3. the library in `libraryfolders.vdf` that has `steamapps/appmanifest_<app>.acf`,
/// 4. Steam's own `steamapps/compatdata/<app>`.
pub fn steam_compatdata_dir(app_id: &str, install_dir: &str, library: &str, steam_root: Option<&Path>) -> Option<PathBuf> {
    if app_id.is_empty() {
        return None;
    }
    if !install_dir.is_empty() {
        let dir = Path::new(install_dir);
        for anc in dir.ancestors().skip(1) {
            if anc.file_name().is_some_and(|n| n == "steamapps") && dir.starts_with(anc.join("common")) {
                return Some(anc.join("compatdata").join(app_id));
            }
        }
    }
    if !library.is_empty() {
        return Some(Path::new(library).join("steamapps/compatdata").join(app_id));
    }
    let root = steam_root?;
    let manifest = format!("appmanifest_{app_id}.acf");
    let lib = steam_library_paths(root)
        .into_iter()
        .find(|l| l.join("steamapps").join(&manifest).is_file())
        .unwrap_or_else(|| root.to_path_buf());
    Some(lib.join("steamapps/compatdata").join(app_id))
}

/// The user's home (`$NFUA_GAMES_HOME`, else `$HOME`), as the library scan uses it.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("NFUA_GAMES_HOME")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The prebake target of a library entry: its Steam app id (Steam games), every `config.vdf`
/// Steam may read, its prefix (the Steam compat folder, made by Steam at the first start, or a
/// local game's own prefix).
pub fn target_for_game(g: &Game, steam_root: Option<PathBuf>, steam_running: bool) -> PrebakeTarget {
    target_for_game_in(g, steam_root, steam_running, home().as_deref())
}

/// [`target_for_game`] with an explicit home folder (tests).
pub fn target_for_game_in(g: &Game, steam_root: Option<PathBuf>, steam_running: bool, home: Option<&Path>) -> PrebakeTarget {
    let steam = g.source == "steam" && !g.appid.is_empty();
    let prefix = if !g.compat.is_empty() {
        Some(PathBuf::from(&g.compat))
    } else if !g.prefix.is_empty() {
        Some(PathBuf::from(&g.prefix))
    } else if steam {
        steam_compatdata_dir(&g.appid, &g.folder, &g.library, steam_root.as_deref())
    } else if g.source == "local" && !g.folder.is_empty() && Path::new(&g.folder).join("prefix").is_dir() {
        Some(Path::new(&g.folder).join("prefix"))
    } else {
        None
    };
    let steam_configs = match (steam, steam_root.as_deref()) {
        (true, Some(root)) => steam_config_files(root, home),
        _ => Vec::new(),
    };
    PrebakeTarget {
        steam_app_id: steam.then(|| g.appid.clone()),
        steam_root: if steam { steam_root } else { None },
        steam_running,
        steam_configs,
        prefix,
        user: std::env::var("USER").ok().filter(|u| !u.is_empty()),
    }
}

// ---------------------------------------------------------------------------
// Play: close Steam when the per-game mapping still has to be written
// ---------------------------------------------------------------------------

/// How long Steam gets to exit after `steam -shutdown`.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(8);
const SHUTDOWN_POLL: Duration = Duration::from_millis(250);

/// The message when Steam does not close in time (the game is not started: it would hang).
pub fn steam_would_not_close(app_id: &str) -> String {
    format!(
        "Steam did not close within {} s, so GE-Proton could not be set for this game (Steam app {app_id}); \
         starting it now would hang on \"Invalid platform\". Close Steam (Steam menu → Exit), then press Play again.",
        SHUTDOWN_WAIT.as_secs()
    )
}

/// Steam, as the play flow sees it (the real one in the app, a fake in the tests).
pub trait SteamControl {
    /// Steam is running.
    fn running(&mut self) -> bool;
    /// Asks Steam to exit (`steam -shutdown`); returns at once.
    fn request_shutdown(&mut self) -> Result<(), String>;
    /// Waits between two checks.
    fn sleep(&mut self, d: Duration);
}

/// What has to happen before `steam://rungameid/<app>` is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayStep {
    /// The per-game mapping is in place (or cannot be written: no GE-Proton, not a Steam
    /// game): only `Settings_v0.ini` is checked, Steam is never restarted.
    Launch,
    /// The mapping is missing and Steam is closed: write it, then launch.
    WriteThenLaunch,
    /// The mapping is missing and Steam is running: close Steam, write it, then launch.
    ShutdownWriteLaunch,
}

impl PlayStep {
    pub fn as_str(self) -> &'static str {
        match self {
            PlayStep::Launch => "launch",
            PlayStep::WriteThenLaunch => "write-then-launch",
            PlayStep::ShutdownWriteLaunch => "shutdown-steam-write-then-launch",
        }
    }
}

/// The step for a target (reads only).
pub fn plan_play_step(t: &PrebakeTarget, steam_running: bool) -> PlayStep {
    let (Some(app), Some(root)) = (t.steam_app_id.as_deref(), t.steam_root.as_deref()) else {
        return PlayStep::Launch;
    };
    match plan_steam_ge_proton_in(root, &t.steam_configs, app) {
        Ok(GeOutcome::Set { .. }) if steam_running => PlayStep::ShutdownWriteLaunch,
        Ok(GeOutcome::Set { .. }) => PlayStep::WriteThenLaunch,
        _ => PlayStep::Launch,
    }
}

/// The result of [`prepare_steam_play`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayPrep {
    pub step: PlayStep,
    pub report: PrebakeReport,
    /// `steam -shutdown` was sent (never in a dry run).
    pub shutdown_requested: bool,
    /// The game may be started now (`false`: Steam did not close in time; see `message`).
    pub launch: bool,
    /// The clear, actionable reason when `launch` is `false`.
    pub message: Option<String>,
}

impl PlayPrep {
    pub fn to_json(&self) -> Value {
        json!({
            "step": self.step.as_str(),
            "shutdown_requested": self.shutdown_requested,
            "launch": self.launch,
            "message": self.message,
            "prebake": self.report.to_json(),
        })
    }
}

/// Everything before a Steam game is opened, so Steam never starts it without its per-game
/// GE-Proton mapping:
/// * mapping already there: no restart, `Settings_v0.ini` only;
/// * mapping missing, Steam closed: write it + `Settings_v0.ini`;
/// * mapping missing, Steam running: `steam -shutdown`, wait up to [`SHUTDOWN_WAIT`] for it to
///   exit, then write both. If it does not exit, nothing is written to `config.vdf` (Steam
///   would overwrite it) and `launch` is `false` with a clear message.
///
/// `dry_run` (automation sessions, `--plan`) reads only and never asks Steam to exit.
pub fn prepare_steam_play(t: &PrebakeTarget, ctl: &mut dyn SteamControl, dry_run: bool) -> PlayPrep {
    let running = ctl.running();
    let step = plan_play_step(t, running);
    let mut t = t.clone();
    t.steam_running = running;
    if dry_run {
        // A planned shutdown means the mapping is planned as with Steam closed.
        if step == PlayStep::ShutdownWriteLaunch {
            t.steam_running = false;
        }
        let mut report = run_prebake(&t, true);
        if step == PlayStep::ShutdownWriteLaunch {
            report.steps.insert(
                0,
                format!("Close Steam (steam -shutdown, up to {} s) so the per-game mapping can be written", SHUTDOWN_WAIT.as_secs()),
            );
        }
        return PlayPrep {
            step,
            report,
            shutdown_requested: false,
            launch: true,
            message: None,
        };
    }
    let mut shutdown_requested = false;
    if step == PlayStep::ShutdownWriteLaunch {
        let app = t.steam_app_id.clone().unwrap_or_default();
        let sent = ctl.request_shutdown();
        shutdown_requested = sent.is_ok();
        let mut waited = Duration::ZERO;
        let mut still = ctl.running();
        while still && sent.is_ok() && waited < SHUTDOWN_WAIT {
            ctl.sleep(SHUTDOWN_POLL);
            waited += SHUTDOWN_POLL;
            still = ctl.running();
        }
        if still {
            // config.vdf is left alone (Steam rewrites it on exit); the INI is still safe to write.
            let mut report = run_prebake(&t, false);
            report.warnings.retain(|w| !w.starts_with("Steam is running"));
            let mut msg = steam_would_not_close(&app);
            if let Err(e) = sent {
                msg = format!("Steam could not be asked to close ({e}). {msg}");
            }
            report.warnings.push(msg.clone());
            return PlayPrep {
                step,
                report,
                shutdown_requested,
                launch: false,
                message: Some(msg),
            };
        }
        t.steam_running = false;
    }
    let mut report = run_prebake(&t, false);
    if shutdown_requested {
        report.steps.insert(0, "Closed Steam (steam -shutdown) to write the per-game mapping".into());
    }
    PlayPrep {
        step,
        report,
        shutdown_requested,
        launch: true,
        message: None,
    }
}

/// The "Will apply on Play" line for a game: `(text, ge_missing)`; `None` for other games.
pub fn play_item(g: &Game, ge_installed: bool) -> Option<(&'static str, bool)> {
    if !is_overwatch_game(g) {
        return None;
    }
    Some(if ge_installed || (g.source != "steam" && is_ge_name(&g.tool)) {
        (PREBAKE_ITEM, false)
    } else {
        (PREBAKE_ITEM_NO_GE, true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-games-prebake-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    const CONFIG_VDF: &str = "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"AutoUpdateWindowEnabled\"\t\t\"0\"\n\t\t\t\t\"CompatToolMapping\"\n\t\t\t\t{\n\t\t\t\t\t\"0\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"name\"\t\t\"proton_experimental\"\n\t\t\t\t\t\t\"config\"\t\t\"\"\n\t\t\t\t\t\t\"priority\"\t\t\"75\"\n\t\t\t\t\t}\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n";

    fn fake_steam(tag: &str, tools: &[&str], config: Option<&str>) -> PathBuf {
        let root = tmp(tag);
        for t in tools {
            let d = root.join("compatibilitytools.d").join(t);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("proton"), "#!/bin/sh\n").unwrap();
            fs::write(
                d.join("compatibilitytool.vdf"),
                format!("\"compatibilitytools\"\n{{\n  \"compat_tools\"\n  {{\n    \"{t}\"\n    {{\n      \"install_path\" \".\"\n      \"display_name\" \"{t}\"\n    }}\n  }}\n}}\n"),
            )
            .unwrap();
        }
        // A non-GE tool next to them is never picked.
        fs::create_dir_all(root.join("compatibilitytools.d/Proton-Other-99")).unwrap();
        if let Some(c) = config {
            fs::create_dir_all(root.join("config")).unwrap();
            fs::write(root.join("config/config.vdf"), c).unwrap();
        }
        root
    }

    #[test]
    fn detects_overwatch_by_app_id_name_and_program() {
        assert!(is_overwatch(Some("2357570"), &["Some Title"]));
        assert!(is_overwatch(None, &["Overwatch®"]));
        assert!(is_overwatch(None, &["Overwatch 2"]));
        assert!(is_overwatch(None, &["", "C:/Games/Overwatch/_retail_/Overwatch.exe"]));
        assert!(is_overwatch(None, &["OVERWATCH.EXE"]));
        assert!(!is_overwatch(Some("570"), &["Counter Strike", "game.exe"]));
        assert!(!is_overwatch(None, &[]));

        let mut g = Game::for_tests("steam", vec!["steam".into(), "steam://rungameid/2357570".into()]);
        g.appid = "2357570".into();
        g.name = "Some Renamed Title".into();
        assert!(is_overwatch_game(&g));
        g.appid = "730".into();
        g.launch = vec!["steam".into(), "steam://rungameid/730".into()];
        assert!(!is_overwatch_game(&g));

        let mut l = Game::for_tests("local", vec!["/games/ow/launch.sh".into()]);
        l.exe = "/games/ow/game/Overwatch.exe".into();
        assert!(is_overwatch_game(&l));
        let mut o = Game::for_tests("local", vec!["/games/other/launch.sh".into()]);
        o.exe = "/games/other/game.exe".into();
        assert!(!is_overwatch_game(&o));
        assert!(play_item(&o, true).is_none());
        assert_eq!(play_item(&l, true), Some((PREBAKE_ITEM, false)));
        assert_eq!(play_item(&l, false), Some((PREBAKE_ITEM_NO_GE, true)));
    }

    #[test]
    fn fresh_settings_ini_is_created_with_dx12() {
        let d = tmp("fresh");
        let ini = settings_ini_path(&d.join("prefix"), None);
        assert!(ini.ends_with("prefix/pfx/drive_c/users/steamuser/Documents/Overwatch/Settings/Settings_v0.ini"), "{}", ini.display());
        let expected = "[Render.13]\nGraphicsAPI = \"Dx12\"\nFullscreenWindow = \"1\"\nFullscreenWindowEnabled = \"0\"\nWindowedFullscreen = \"1\"\n";
        assert_eq!(ensure_dx12_settings_ini(&ini), Ok(true));
        assert_eq!(fs::read_to_string(&ini).unwrap(), expected);
        // Idempotent.
        assert_eq!(ensure_dx12_settings_ini(&ini), Ok(false));
        assert_eq!(fs::read_to_string(&ini).unwrap(), expected);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn dx11_is_switched_and_every_other_line_survives() {
        let d = tmp("update");
        let ini = d.join("Settings_v0.ini");
        let before = "[Sound.3]\nMasterVolume = \"80.000000\"\n\n[Render.13]\nFullScreenWindow = \"0\"\nFullscreenWindowEnabled = \"1\"\ngraphicsapi = \"Dx11\"\nRenderScale = \"100\"\n\n[MovieExport.1]\nVideoFormat = \"1\"\n";
        fs::write(&ini, before).unwrap();
        assert_eq!(ensure_dx12_settings_ini(&ini), Ok(true));
        let after = fs::read_to_string(&ini).unwrap();
        assert!(after.contains("MasterVolume = \"80.000000\""));
        assert!(after.contains("RenderScale = \"100\""));
        assert!(after.contains("VideoFormat = \"1\""));
        assert!(after.contains("GraphicsAPI = \"Dx12\""));
        assert!(after.contains("FullscreenWindow = \"1\""));
        assert!(after.contains("FullscreenWindowEnabled = \"0\""));
        assert!(after.contains("WindowedFullscreen = \"1\""));
        assert_eq!(after.matches("GraphicsAPI").count(), 1);
        assert_eq!(ensure_dx12_settings_ini(&ini), Ok(false));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn ini_edits_keep_crlf_and_insert_in_the_right_place() {
        // CRLF, keys missing or exclusive-fullscreen inside an existing section.
        let crlf = "[Render.13]\r\nFullScreenWindow = \"0\"\r\n[Sound.3]\r\nGraphicsAPI = \"Dx11\"\r\n";
        let out = dx12_ini_text(crlf).unwrap();
        assert_eq!(
            out,
            "[Render.13]\r\nGraphicsAPI = \"Dx12\"\r\nFullscreenWindowEnabled = \"0\"\r\nWindowedFullscreen = \"1\"\r\nFullscreenWindow = \"1\"\r\n[Sound.3]\r\nGraphicsAPI = \"Dx11\"\r\n"
        );
        assert!(dx12_ini_text(&out).is_none());
        // CRLF, Dx11 replaced, duplicate dropped, ending kept.
        let dup = "[render.13]\r\nGraphicsAPI = \"Dx11\"\r\nGraphicsAPI = \"Dx11\"\r\n";
        assert_eq!(
            dx12_ini_text(dup).unwrap(),
            "[render.13]\r\nFullscreenWindow = \"1\"\r\nFullscreenWindowEnabled = \"0\"\r\nWindowedFullscreen = \"1\"\r\nGraphicsAPI = \"Dx12\"\r\n"
        );
        // Section missing, no trailing newline: appended after a blank line.
        assert_eq!(
            dx12_ini_text("[Sound.3]\nMasterVolume = \"80\"").unwrap(),
            "[Sound.3]\nMasterVolume = \"80\"\n\n[Render.13]\nGraphicsAPI = \"Dx12\"\nFullscreenWindow = \"1\"\nFullscreenWindowEnabled = \"0\"\nWindowedFullscreen = \"1\"\n"
        );
        // Already Dx12 + Borderless (any quoting / case).
        assert!(dx12_ini_text("[Render.13]\nGraphicsAPI = Dx12\nFullscreenWindow = 1\nFullscreenWindowEnabled = 0\nWindowedFullscreen = 1\n").is_none());
        assert!(dx12_ini_text("\u{feff}[Render.13]\r\n  graphicsapi=\"DX12\"\r\n  fullscreenwindow=\"1\"\r\n  fullscreenwindowenabled=\"0\"\r\n  windowedfullscreen=\"1\"\r\n").is_none());
    }

    #[test]
    fn wine_prefix_layouts_find_the_right_user_folder() {
        let d = tmp("wine");
        // Plain Wine prefix with its own user.
        fs::create_dir_all(d.join("wine/drive_c/users/player")).unwrap();
        fs::create_dir_all(d.join("wine/drive_c/users/Public")).unwrap();
        assert!(settings_ini_path(&d.join("wine"), Some("player")).ends_with("wine/drive_c/users/player/Documents/Overwatch/Settings/Settings_v0.ini"));
        assert!(settings_ini_path(&d.join("wine"), None).ends_with("wine/drive_c/users/player/Documents/Overwatch/Settings/Settings_v0.ini"));
        // steamuser wins when it exists.
        fs::create_dir_all(d.join("wine/drive_c/users/steamuser")).unwrap();
        assert!(settings_ini_path(&d.join("wine"), Some("player")).ends_with("users/steamuser/Documents/Overwatch/Settings/Settings_v0.ini"));
        // A Proton compat folder and its pfx folder lead to the same file.
        fs::create_dir_all(d.join("compat/pfx/drive_c/users/steamuser")).unwrap();
        assert_eq!(settings_ini_path(&d.join("compat"), None), settings_ini_path(&d.join("compat/pfx"), None));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn steam_mapping_is_set_to_newest_ge_proton_with_backup() {
        let root = fake_steam("steam", &["GE-Proton9-27", "GE-Proton10-34", "GE-Proton10-4"], Some(CONFIG_VDF));
        assert_eq!(newest_ge_proton(&root).unwrap().name, "GE-Proton10-34");
        assert_eq!(
            ensure_steam_ge_proton(&root, OVERWATCH_APPID),
            Ok(GeOutcome::Set { tool: "GE-Proton10-34".into(), previous: None })
        );
        let cfg = fs::read_to_string(root.join("config/config.vdf")).unwrap();
        assert_eq!(compat_mapping(&cfg, OVERWATCH_APPID).as_deref(), Some("GE-Proton10-34"));
        assert_eq!(compat_mapping(&cfg, "0").as_deref(), Some("proton_experimental"));
        assert!(cfg.contains("\"AutoUpdateWindowEnabled\"\t\t\"0\""));
        assert!(cfg.contains("\"priority\"\t\t\"250\""));
        assert_eq!(fs::read_to_string(root.join("config/config.vdf.nfua-prebake.bak")).unwrap(), CONFIG_VDF);
        // Second run: already set, nothing written.
        assert_eq!(ensure_steam_ge_proton(&root, OVERWATCH_APPID), Ok(GeOutcome::Already("GE-Proton10-34".into())));
        assert_eq!(fs::read_to_string(root.join("config/config.vdf")).unwrap(), cfg);

        // A non-GE choice is replaced by the newest GE-Proton; an older installed GE is kept.
        let swapped = set_compat_mapping(cfg.as_bytes(), OVERWATCH_APPID, "proton_9").unwrap();
        fs::write(root.join("config/config.vdf"), &swapped).unwrap();
        assert_eq!(
            ensure_steam_ge_proton(&root, OVERWATCH_APPID),
            Ok(GeOutcome::Set { tool: "GE-Proton10-34".into(), previous: Some("proton_9".into()) })
        );
        let older = set_compat_mapping(&fs::read(root.join("config/config.vdf")).unwrap(), OVERWATCH_APPID, "GE-Proton9-27").unwrap();
        fs::write(root.join("config/config.vdf"), &older).unwrap();
        assert_eq!(ensure_steam_ge_proton(&root, OVERWATCH_APPID), Ok(GeOutcome::Already("GE-Proton9-27".into())));
        // A GE-Proton that is no longer installed is replaced.
        let gone = set_compat_mapping(&older, OVERWATCH_APPID, "GE-Proton8-1").unwrap();
        fs::write(root.join("config/config.vdf"), &gone).unwrap();
        assert!(matches!(ensure_steam_ge_proton(&root, OVERWATCH_APPID), Ok(GeOutcome::Set { .. })));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn steam_mapping_block_is_created_when_missing_and_ge_absence_warns() {
        let no_map = "\"InstallConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"SomeKey\"\t\t\"1\"\n\t\t\t}\n\t\t}\n\t}\n}\n";
        let out = String::from_utf8(set_compat_mapping(no_map.as_bytes(), OVERWATCH_APPID, "GE-Proton10-34").unwrap()).unwrap();
        assert_eq!(compat_mapping(&out, OVERWATCH_APPID).as_deref(), Some("GE-Proton10-34"));
        assert!(!out.contains("placeholder"), "{out}");
        assert!(out.contains("\"SomeKey\"\t\t\"1\""));
        assert!(set_compat_mapping(no_map.as_bytes(), OVERWATCH_APPID, "bad\"name").is_err());
        // The global default never gets a per-game priority.
        assert!(set_compat_mapping(no_map.as_bytes(), "0", "GE-Proton10-34").is_err());
        assert!(set_compat_mapping(no_map.as_bytes(), "00", "GE-Proton10-34").is_err());

        let root = fake_steam("noge", &[], Some(CONFIG_VDF));
        assert_eq!(ensure_steam_ge_proton(&root, OVERWATCH_APPID), Ok(GeOutcome::Missing));
        assert_eq!(fs::read_to_string(root.join("config/config.vdf")).unwrap(), CONFIG_VDF);
        let r = run_prebake(
            &PrebakeTarget {
                steam_app_id: Some(OVERWATCH_APPID.into()),
                steam_root: Some(root.clone()),
                prefix: Some(root.join("steamapps/compatdata/2357570")),
                ..Default::default()
            },
            false,
        );
        assert_eq!(r.warnings, vec![GE_MISSING.to_string()]);
        assert_eq!(r.item(), PREBAKE_ITEM_NO_GE);
        assert!(r.changed);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn library_entries_map_to_their_prefix_and_plan_without_writes() {
        let root = fake_steam("target", &["GE-Proton10-34"], Some(CONFIG_VDF));
        let mut g = Game::for_tests("steam", vec!["steam".into(), "steam://rungameid/2357570".into()]);
        g.appid = OVERWATCH_APPID.into();
        g.name = "Overwatch®".into();
        g.library = root.to_string_lossy().into_owned();
        // Not started yet: the compat folder Steam will make in the game's library.
        let t = target_for_game(&g, Some(root.clone()), false);
        assert_eq!(t.steam_app_id.as_deref(), Some(OVERWATCH_APPID));
        assert_eq!(t.prefix.as_deref(), Some(root.join("steamapps/compatdata/2357570").as_path()));
        let r = run_prebake(&t, true);
        assert_eq!(r.steps.len(), 2, "{:?}", r.steps);
        assert!(!root.join("steamapps").exists());
        assert_eq!(fs::read_to_string(root.join("config/config.vdf")).unwrap(), CONFIG_VDF);

        // A local install: its own prefix, no Steam mapping.
        let mut l = Game::for_tests("local", vec![root.join("ow/launch.sh").to_string_lossy().into_owned()]);
        l.name = "Overwatch".into();
        l.folder = root.join("ow").to_string_lossy().into_owned();
        fs::create_dir_all(root.join("ow/prefix")).unwrap();
        let t = target_for_game(&l, Some(root.clone()), true);
        assert!(t.steam_app_id.is_none() && t.steam_root.is_none());
        assert_eq!(t.prefix.as_deref(), Some(root.join("ow/prefix").as_path()));
        let r = run_prebake(&t, false);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert!(root.join("ow/prefix/pfx/drive_c/users/steamuser/Documents/Overwatch/Settings/Settings_v0.ini").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dry_run_plans_every_step_and_writes_nothing() {
        let root = fake_steam("dry", &["GE-Proton10-34"], Some(CONFIG_VDF));
        let compat = root.join("steamapps/compatdata/2357570");
        let t = PrebakeTarget {
            steam_app_id: Some(OVERWATCH_APPID.into()),
            steam_root: Some(root.clone()),
            prefix: Some(compat.clone()),
            ..Default::default()
        };
        let r = run_prebake(&t, true);
        assert!(r.dry_run && r.changed);
        assert_eq!(r.steps.len(), 2, "{:?}", r.steps);
        assert!(r.steps[0].contains("GE-Proton10-34") && r.steps[0].contains("config.vdf"), "{}", r.steps[0]);
        assert!(r.steps[1].starts_with("Create ") && r.steps[1].contains("Settings_v0.ini"), "{}", r.steps[1]);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(r.ge_tool.as_deref(), Some("GE-Proton10-34"));
        assert_eq!(r.to_json()["dry_run"], json!(true));
        // Nothing touched.
        assert_eq!(fs::read_to_string(root.join("config/config.vdf")).unwrap(), CONFIG_VDF);
        assert!(!compat.exists());
        assert!(!root.join("config/config.vdf.nfua-prebake.bak").exists());

        // Steam running: the mapping is never written, the INI still is.
        let mut running = t.clone();
        running.steam_running = true;
        let r = run_prebake(&running, false);
        assert!(r.warnings.iter().any(|w| w.contains("Steam is running")), "{:?}", r.warnings);
        assert_eq!(fs::read_to_string(root.join("config/config.vdf")).unwrap(), CONFIG_VDF);
        assert!(settings_ini_path(&compat, None).is_file());

        // Real run, then a second run that changes nothing.
        let r = run_prebake(&t, false);
        assert!(r.changed && r.warnings.is_empty(), "{:?}", r);
        assert_eq!(r.item(), PREBAKE_ITEM);
        let r = run_prebake(&t, false);
        assert!(!r.changed, "{:?}", r);
        assert!(r.steps.iter().all(|s| s.ends_with("(already set)")), "{:?}", r.steps);
        let _ = fs::remove_dir_all(&root);
    }
    /// `CONFIG_VDF` with the global `"0"` default already on GE-Proton (the live setup).
    fn config_with_global_ge() -> String {
        CONFIG_VDF.replace("proton_experimental", "GE-Proton10-34")
    }

    /// A Steam whose `steam -shutdown` takes `polls` checks to close (`None`: never closes).
    struct FakeSteam {
        running: bool,
        polls: Option<u32>,
        shutdowns: u32,
        slept: Duration,
        cfg: PathBuf,
        mapped_at_shutdown: Option<bool>,
    }

    impl FakeSteam {
        fn new(running: bool, polls: Option<u32>, cfg: PathBuf) -> Self {
            FakeSteam { running, polls, shutdowns: 0, slept: Duration::ZERO, cfg, mapped_at_shutdown: None }
        }
    }

    impl SteamControl for FakeSteam {
        fn running(&mut self) -> bool {
            if self.shutdowns > 0 && self.running {
                match self.polls.as_mut() {
                    Some(0) => self.running = false,
                    Some(n) => *n -= 1,
                    None => {}
                }
            }
            self.running
        }
        fn request_shutdown(&mut self) -> Result<(), String> {
            self.shutdowns += 1;
            let text = fs::read_to_string(&self.cfg).unwrap_or_default();
            self.mapped_at_shutdown = Some(compat_mapping(&text, OVERWATCH_APPID).is_some());
            Ok(())
        }
        fn sleep(&mut self, d: Duration) {
            self.slept += d;
        }
    }

    fn ow_target(root: &Path) -> PrebakeTarget {
        PrebakeTarget {
            steam_app_id: Some(OVERWATCH_APPID.into()),
            steam_root: Some(root.to_path_buf()),
            prefix: Some(root.join("steamapps/compatdata/2357570")),
            ..Default::default()
        }
    }

    #[test]
    fn global_ge_default_does_not_satisfy_overwatch_and_explicit_entry_is_written() {
        let global = config_with_global_ge();
        let root = fake_steam("global", &["GE-Proton10-34"], Some(&global));
        assert_eq!(compat_mapping(&global, "0").as_deref(), Some("GE-Proton10-34"));
        assert_eq!(compat_mapping(&global, OVERWATCH_APPID), None);
        // "0" on GE-Proton is NOT enough: the per-game entry is planned and written.
        assert_eq!(
            plan_steam_ge_proton(&root, OVERWATCH_APPID),
            Ok(GeOutcome::Set { tool: "GE-Proton10-34".into(), previous: None })
        );
        assert_eq!(plan_play_step(&ow_target(&root), false), PlayStep::WriteThenLaunch);
        assert!(matches!(ensure_steam_ge_proton(&root, OVERWATCH_APPID), Ok(GeOutcome::Set { .. })));
        let cfg = fs::read_to_string(root.join("config/config.vdf")).unwrap();
        assert_eq!(compat_mapping(&cfg, OVERWATCH_APPID).as_deref(), Some("GE-Proton10-34"));
        let mut entry: Vec<&str> = MAPPING_PATH.to_vec();
        entry.extend([OVERWATCH_APPID, "priority"]);
        assert_eq!(vdf::parse_vdf(&cfg).get_path(&entry).and_then(VdfNode::as_str), Some("250"));
        // The global default is untouched (still its own priority).
        entry[5] = "0";
        assert_eq!(vdf::parse_vdf(&cfg).get_path(&entry).and_then(VdfNode::as_str), Some("75"));
        assert_eq!(compat_mapping(&cfg, "0").as_deref(), Some("GE-Proton10-34"));
        assert_eq!(plan_play_step(&ow_target(&root), true), PlayStep::Launch);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn every_real_config_vdf_is_found_through_symlinks_and_written() {
        let d = tmp("cfgs");
        let home = d.join("home");
        let real = home.join(".steam/debian-installation");
        let other = home.join(".local/share/Steam");
        for r in [&real, &other] {
            fs::create_dir_all(r.join("config")).unwrap();
            fs::write(r.join("config/config.vdf"), config_with_global_ge()).unwrap();
        }
        fs::create_dir_all(real.join("compatibilitytools.d/GE-Proton10-34")).unwrap();
        std::os::unix::fs::symlink(&real, home.join(".steam/root")).unwrap();
        std::os::unix::fs::symlink(&real, home.join(".steam/steam")).unwrap();
        // Found through the `.steam/steam` link: the same real file once, plus the other install.
        let files = steam_config_files(&home.join(".steam/steam"), Some(&home));
        let real_cfg = fs::canonicalize(real.join("config/config.vdf")).unwrap();
        let other_cfg = fs::canonicalize(other.join("config/config.vdf")).unwrap();
        assert_eq!(files, vec![real_cfg.clone(), other_cfg.clone()]);
        assert!(matches!(
            ensure_steam_ge_proton_in(&home.join(".steam/steam"), &files, OVERWATCH_APPID),
            Ok(GeOutcome::Set { .. })
        ));
        for f in [&real_cfg, &other_cfg] {
            assert_eq!(compat_mapping(&fs::read_to_string(f).unwrap(), OVERWATCH_APPID).as_deref(), Some("GE-Proton10-34"));
        }
        // The links stay links.
        assert!(fs::symlink_metadata(home.join(".steam/root")).unwrap().file_type().is_symlink());
        assert_eq!(
            ensure_steam_ge_proton_in(&home.join(".steam/steam"), &files, OVERWATCH_APPID),
            Ok(GeOutcome::Already("GE-Proton10-34".into()))
        );
        // No config at all: the root's own path (so the read error is reported).
        assert_eq!(steam_config_files(&d.join("none"), None), vec![d.join("none/config/config.vdf")]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn secondary_library_prefix_is_resolved_and_prebaked_with_empty_prefix() {
        let root = fake_steam("seclib", &["GE-Proton10-34"], Some(&config_with_global_ge()));
        let lib = tmp("seclib-lib").join("Dawn7/SteamLibrary");
        fs::create_dir_all(lib.join("steamapps/common/Overwatch")).unwrap();
        fs::write(lib.join("steamapps/appmanifest_2357570.acf"), "\"AppState\"\n{\n}\n").unwrap();
        fs::create_dir_all(root.join("steamapps")).unwrap();
        fs::write(
            root.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
                root.display(),
                lib.display()
            ),
        )
        .unwrap();
        let want_compat = lib.join("steamapps/compatdata/2357570");
        let want_ini = want_compat.join("pfx/drive_c/users/steamuser/Documents/Overwatch/Settings/Settings_v0.ini");

        // 1. From the install folder alone (fresh install: no compat, no prefix, no library).
        let mut g = Game::for_tests("steam", vec!["steam".into(), "steam://rungameid/2357570".into()]);
        g.appid = OVERWATCH_APPID.into();
        g.name = "Overwatch®".into();
        g.folder = lib.join("steamapps/common/Overwatch").to_string_lossy().into_owned();
        assert!(g.prefix.is_empty() && g.compat.is_empty() && g.library.is_empty());
        let t = target_for_game_in(&g, Some(root.clone()), false, None);
        assert_eq!(t.prefix.as_deref(), Some(want_compat.as_path()));
        // 2. No install folder either: libraryfolders.vdf → the library with the manifest.
        assert_eq!(steam_compatdata_dir(OVERWATCH_APPID, "", "", Some(&root)).as_deref(), Some(want_compat.as_path()));
        // 3. Not in any library: Steam's own compatdata.
        assert_eq!(steam_compatdata_dir("999", "", "", Some(&root)), Some(root.join("steamapps/compatdata/999")));

        // The prebake writes the INI there (and the explicit mapping), before Steam starts.
        let r = run_prebake(&t, false);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(
            fs::read_to_string(&want_ini).unwrap(),
            "[Render.13]\nGraphicsAPI = \"Dx12\"\nFullscreenWindow = \"1\"\nFullscreenWindowEnabled = \"0\"\nWindowedFullscreen = \"1\"\n"
        );
        assert!(!root.join("steamapps/compatdata").exists());
        let cfg = fs::read_to_string(root.join("config/config.vdf")).unwrap();
        assert_eq!(compat_mapping(&cfg, OVERWATCH_APPID).as_deref(), Some("GE-Proton10-34"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(lib.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn already_mapped_game_launches_without_restarting_steam() {
        let root = fake_steam("mapped", &["GE-Proton10-34"], None);
        fs::create_dir_all(root.join("config")).unwrap();
        let mapped = set_compat_mapping(config_with_global_ge().as_bytes(), OVERWATCH_APPID, "GE-Proton10-34").unwrap();
        fs::write(root.join("config/config.vdf"), &mapped).unwrap();
        let mut steam = FakeSteam::new(true, Some(0), root.join("config/config.vdf"));
        let p = prepare_steam_play(&ow_target(&root), &mut steam, false);
        assert_eq!(p.step, PlayStep::Launch);
        assert!(p.launch && !p.shutdown_requested && p.message.is_none(), "{p:?}");
        assert_eq!(steam.shutdowns, 0);
        assert!(steam.running);
        assert_eq!(fs::read(root.join("config/config.vdf")).unwrap(), mapped);
        assert!(settings_ini_path(&root.join("steamapps/compatdata/2357570"), None).is_file());
        assert_eq!(p.report.ge_tool.as_deref(), Some("GE-Proton10-34"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_mapping_with_running_steam_closes_steam_then_writes_then_launches() {
        let root = fake_steam("shutdown", &["GE-Proton10-34"], Some(&config_with_global_ge()));
        let cfg = root.join("config/config.vdf");
        let t = ow_target(&root);
        assert_eq!(plan_play_step(&t, true), PlayStep::ShutdownWriteLaunch);

        // Dry run (--plan, automation sessions): planned, Steam never asked, nothing written.
        let mut steam = FakeSteam::new(true, Some(3), cfg.clone());
        let p = prepare_steam_play(&t, &mut steam, true);
        assert_eq!(p.step, PlayStep::ShutdownWriteLaunch);
        assert_eq!(steam.shutdowns, 0);
        assert!(!p.shutdown_requested && p.report.dry_run);
        assert!(p.report.steps[0].starts_with("Close Steam"), "{:?}", p.report.steps);
        assert!(p.report.steps[1].contains("GE-Proton10-34"), "{:?}", p.report.steps);
        assert!(p.report.warnings.is_empty(), "{:?}", p.report.warnings);
        assert_eq!(fs::read_to_string(&cfg).unwrap(), config_with_global_ge());
        assert!(!root.join("steamapps").exists());
        assert_eq!(p.to_json()["step"], json!("shutdown-steam-write-then-launch"));

        // Real flow: shutdown first (mapping not yet written), then the write, then launch.
        let mut steam = FakeSteam::new(true, Some(3), cfg.clone());
        let p = prepare_steam_play(&t, &mut steam, false);
        assert_eq!(steam.shutdowns, 1);
        assert_eq!(steam.mapped_at_shutdown, Some(false));
        assert!(!steam.running);
        assert!(steam.slept <= SHUTDOWN_WAIT);
        assert!(p.launch && p.shutdown_requested && p.message.is_none(), "{p:?}");
        assert!(p.report.warnings.is_empty(), "{:?}", p.report.warnings);
        let text = fs::read_to_string(&cfg).unwrap();
        assert_eq!(compat_mapping(&text, OVERWATCH_APPID).as_deref(), Some("GE-Proton10-34"));
        assert!(settings_ini_path(&root.join("steamapps/compatdata/2357570"), None).is_file());
        // Next play: already mapped, no restart.
        let mut steam = FakeSteam::new(true, Some(0), cfg.clone());
        assert_eq!(prepare_steam_play(&t, &mut steam, false).step, PlayStep::Launch);
        assert_eq!(steam.shutdowns, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn steam_that_will_not_close_gives_a_clear_message_and_no_launch() {
        let root = fake_steam("stuck", &["GE-Proton10-34"], Some(&config_with_global_ge()));
        let cfg = root.join("config/config.vdf");
        let mut steam = FakeSteam::new(true, None, cfg.clone());
        let p = prepare_steam_play(&ow_target(&root), &mut steam, false);
        assert_eq!(p.step, PlayStep::ShutdownWriteLaunch);
        assert!(!p.launch);
        assert_eq!(steam.slept, SHUTDOWN_WAIT);
        let msg = p.message.clone().unwrap();
        assert!(msg.contains("did not close within 8 s") && msg.contains("press Play again"), "{msg}");
        assert!(p.report.warnings.contains(&msg));
        assert!(!p.report.warnings.iter().any(|w| w.starts_with("Steam is running")), "{:?}", p.report.warnings);
        // config.vdf untouched (Steam would overwrite it on exit); the INI is safe and written.
        assert_eq!(fs::read_to_string(&cfg).unwrap(), config_with_global_ge());
        assert!(!root.join("config/config.vdf.nfua-prebake.bak").exists());
        assert!(settings_ini_path(&root.join("steamapps/compatdata/2357570"), None).is_file());
        let _ = fs::remove_dir_all(&root);
    }
}
