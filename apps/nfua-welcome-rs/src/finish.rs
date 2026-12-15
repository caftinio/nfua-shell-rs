//! Unified Finish orchestrator (`normal`, `plan`, `text`, `run`, `skip_all`).
//!
//! Mirrors `nfua_welcome/finish.py`.

use crate::extras;
use crate::marker;
use crate::os_update::{self, OsUpdateChoice};
use crate::safety::{self, Refused};
use crate::starter::{self, BrowserChoice};
use crate::studio::{self, LookChoice};
use crate::system_setup::{self, SystemChoice};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Choice {
    pub look: Option<LookChoice>,
    pub extras: Option<Vec<String>>,
    pub apps: Option<Vec<String>>,
    pub browser: Option<BrowserChoice>,
    /// Step 1 "Display & Power".
    #[serde(default)]
    pub system: Option<SystemChoice>,
    /// Step 3 "Apps": open NFUA Store after Finish.
    #[serde(default)]
    pub open_store: bool,
    /// Step 3 "Apps": upgrade the NFUA OS packages on Finish.
    #[serde(default)]
    pub os_update: Option<OsUpdateChoice>,
}

pub fn normal(choice: &Choice) -> Result<Choice, String> {
    let lk = match &choice.look {
        Some(l) => Some(studio::normal(l)?),
        None => None,
    };
    let ex = match &choice.extras {
        Some(ids) => {
            let n = extras::normal(ids)?;
            if n.is_empty() { None } else { Some(n) }
        }
        None => None,
    };
    let apps = match &choice.apps {
        Some(ids) => {
            let n = starter::normal_apps(ids)?;
            if n.is_empty() { None } else { Some(n) }
        }
        None => None,
    };
    let browser = starter::normal_browser(choice.browser.as_ref())?;
    let system = match &choice.system {
        Some(sc) => Some(system_setup::normal(sc)?).filter(|n| !n.is_empty()),
        None => None,
    };
    let os_update = match &choice.os_update {
        Some(u) => Some(os_update::normal(u)?),
        None => None,
    };
    Ok(Choice {
        look: lk,
        extras: ex,
        apps,
        browser,
        system,
        open_store: choice.open_store,
        os_update,
    })
}

pub fn plan(choice: &Choice) -> Result<Value, String> {
    let c = normal(choice)?;
    let look_part = match &c.look {
        Some(l) => studio::plan(l)?,
        None => json!({ "skipped": true }),
    };
    let extras_part = if c.extras.is_some() || c.apps.is_some() || c.browser.is_some() || c.open_store {
        let mut ex = if let Some(ref ids) = c.extras {
            let mut v = extras::plan(ids)?;
            v["opens"] = json!(extras::launch_argv(ids));
            v["ids"] = json!(ids);
            let cat = extras::now();
            let hk = extras::plan_speech_hotkeys(ids, Some(&cat));
            if !hk.is_empty() {
                v["speech_hotkeys"] = json!(hk);
            }
            v
        } else {
            json!({ "ids": [], "opens": Value::Null })
        };
        if c.apps.is_some() || c.browser.is_some() {
            let sp = starter::plan_apps(
                c.apps.as_deref().unwrap_or(&[]),
                c.browser.as_ref(),
                None,
            )?;
            let queued = sp.get("queued").cloned().unwrap_or(json!([]));
            ex["apps"] = queued.clone();
            ex["apps_already"] = sp.get("already").cloned().unwrap_or(json!([]));
            if let Some(br) = sp.get("browser") {
                if !br.is_null() {
                    ex["browser"] = br.clone();
                }
            }
            if c.extras.is_none() {
                if let Some(first_argv) = queued
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|x| x.get("argv"))
                {
                    ex["opens"] = first_argv.clone();
                }
            }
            if !sp
                .get("available")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && c.extras.is_none()
                && ex.get("error").is_none()
            {
                ex["error"] = json!("NFUA Store is not installed.");
            }
        }
        if c.open_store {
            ex["open_store"] = json!(true);
            if ex.get("opens").map(|v| v.is_null()).unwrap_or(true) {
                if let Some(cmd) = safety::app_command("nfua-install") {
                    ex["opens"] = json!([cmd.to_string_lossy()]);
                } else if ex.get("error").is_none() {
                    ex["error"] = json!("NFUA Store is not installed.");
                }
            }
        }
        ex
    } else {
        json!({ "skipped": true })
    };

    let system_part = match &c.system {
        Some(sc) => system_setup::plan(sc),
        None => json!({ "skipped": true }),
    };
    let update_part = match &c.os_update {
        Some(u) => os_update::plan(u),
        None => json!({ "skipped": true }),
    };

    Ok(json!({
        "gate": safety::gate(),
        "marker": marker::path().to_string_lossy(),
        "parts": {
            "system": system_part,
            "look": look_part,
            "extras": extras_part,
            "os_update": update_part,
        }
    }))
}

pub fn text(p: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let empty = json!({});
    let parts = p.get("parts").unwrap_or(&empty);

    // Display & Power (absent in plans from before this step existed: nothing printed)
    if let Some(sys) = parts.get("system") {
        let steps = sys.get("steps").and_then(|v| v.as_array()).filter(|a| !a.is_empty());
        match steps {
            None => lines.push("Display & Power: left as it is.".to_string()),
            Some(steps) => {
                lines.push("Display & Power:".to_string());
                for s in steps {
                    if let Some(w) = s.get("what").and_then(|v| v.as_str()) {
                        lines.push(format!("  - {w}"));
                    }
                }
            }
        }
    }

    // Look
    let lk = parts.get("look").unwrap_or(&empty);
    let lk_skipped = lk.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false);
    let lk_nothing = lk.get("nothing").and_then(|v| v.as_bool()).unwrap_or(false);
    if lk_skipped || lk_nothing {
        lines.push("Look: left as it is.".to_string());
    } else if lk.get("error").is_some()
        && lk.get("ui_style").is_none()
        && lk.get("live_wallpaper").is_none()
        && lk.get("wallpaper").is_none()
        && lk.get("taskbar_alignment").is_none()
        && lk.get("startmenu_layout").is_none()
        && lk.get("folder_icons").is_none()
        && lk.get("icon_style").is_none()
        && lk.get("corner_radius").is_none()
    {
        let err = lk.get("error").and_then(|v| v.as_str()).unwrap_or("");
        lines.push(format!("Look: {err}"));
    } else {
        let has_changes = lk
            .get("changes")
            .and_then(|v| v.as_object())
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        if has_changes {
            lines.push("Look (through NFUA Studio; Studio's Roll back undoes it):".to_string());
            if let Some(ch_map) = lk.get("changes").and_then(|v| v.as_object()) {
                let mut keys: Vec<&String> = ch_map.keys().collect();
                keys.sort();
                for part in keys {
                    if let Some(inner) = ch_map[part].as_object() {
                        let mut ik: Vec<&str> = inner.keys().map(String::as_str).collect();
                        ik.sort();
                        let joined = if ik.is_empty() {
                            "changed".to_string()
                        } else {
                            ik.join(", ")
                        };
                        lines.push(format!("  - {part}: {joined}"));
                    } else {
                        lines.push(format!("  - {part}"));
                    }
                }
            }
        } else {
            lines.push("Look:".to_string());
        }
        if let Some(err) = lk.get("error").and_then(|v| v.as_str()) {
            lines.push(format!("  ! {err}"));
        }
        if let Some(us) = lk.get("ui_style") {
            let val = us.get("value").and_then(|v| v.as_str()).unwrap_or("classic");
            let label = studio::UI_STYLES
                .iter()
                .find(|s| s.id == val)
                .map(|s| s.title)
                .unwrap_or(val);
            lines.push(format!(
                "  - Shell UI style: {label} (theme.json -> ui_style={val})"
            ));
        }
        if let Some(lw) = lk.get("live_wallpaper") {
            let val = lw.get("value").and_then(|v| v.as_str()).unwrap_or("off");
            let label = studio::LIVE_WALLPAPERS
                .iter()
                .find(|s| s.id == val)
                .map(|s| s.title)
                .unwrap_or(val);
            lines.push(format!(
                "  - live wallpaper: {label} (desktop/config.json -> wallpaper.live={val})"
            ));
        }
        if let Some(wp) = lk.get("wallpaper") {
            let val = wp.get("value").and_then(|v| v.as_str()).unwrap_or("");
            let name = std::path::Path::new(val)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| val.to_string());
            lines.push(format!(
                "  - desktop picture: {name} (desktop/config.json -> wallpaper.mode=picture)"
            ));
        }
        if let Some(tb) = lk.get("taskbar_alignment") {
            let val = tb.get("value").and_then(|v| v.as_str()).unwrap_or("left");
            let label = studio::TASKBAR_ALIGNMENTS
                .iter()
                .find(|(id, _)| *id == val)
                .map(|(_, t)| *t)
                .unwrap_or(val);
            lines.push(format!(
                "  - Taskbar alignment: {label} (taskbar/config.json -> alignment={val})"
            ));
        }
        if let Some(sm) = lk.get("startmenu_layout") {
            let val = sm.get("value").and_then(|v| v.as_str()).unwrap_or("classic");
            let label = studio::START_MENU_LAYOUTS
                .iter()
                .find(|(id, _)| *id == val)
                .map(|(_, t)| *t)
                .unwrap_or(val);
            lines.push(format!(
                "  - Start menu style: {label} (startmenu/config.json -> layout={val})"
            ));
        }
        if let Some(fi) = lk.get("folder_icons") {
            let val = fi.get("value").and_then(|v| v.as_str()).unwrap_or("classic");
            let label = studio::FOLDER_STYLES
                .iter()
                .find(|f| f.id == val)
                .map(|f| f.title)
                .unwrap_or(val);
            if fi.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
                lines.push(format!(
                    "  - folder style: {label} (nfua-explorer --set folder_icons={val})"
                ));
            } else {
                lines.push(format!(
                    "  - folder style: {label} (skipped: NFUA Explorer is not installed)"
                ));
            }
        }
        if let Some(ic) = lk.get("icon_style") {
            let val = ic.get("value").and_then(|v| v.as_str()).unwrap_or("line");
            let label = if val == "line" {
                "Rounded (line)"
            } else {
                "Sharp"
            };
            if ic.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
                lines.push(format!(
                    "  - Settings icons: {label} (nfua-settings --set icon_style={val})"
                ));
            } else {
                lines.push(format!(
                    "  - Settings icons: {label} (skipped: NFUA Settings is not installed)"
                ));
            }
        }
        if let Some(cr) = lk.get("corner_radius") {
            let val = cr.get("value").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let label = studio::CORNER_RADII
                .iter()
                .find(|r| r.value == val)
                .map(|r| r.title.to_string())
                .unwrap_or_else(|| format!("{val} px"));
            if cr.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
                lines.push(format!(
                    "  - Corners: {label} (frames/config.json -> corner_radius={val}; nfua-wm --reload)"
                ));
            } else {
                lines.push(format!(
                    "  - Corners: {label} ({val} px; skipped: NFUA Frames is not installed)"
                ));
            }
        }
    }

    // Extras
    let ex = parts.get("extras").unwrap_or(&empty);
    if ex.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false) {
        lines.push("Components: none picked.".to_string());
    } else if let Some(err) = ex.get("error").and_then(|v| v.as_str()) {
        lines.push(format!("Components: {err}"));
    } else {
        let has_ids = ex
            .get("ids")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        let has_apps = ex
            .get("apps")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
            || ex
                .get("apps_already")
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false)
            || ex.get("browser").map(|v| !v.is_null()).unwrap_or(false);
        let has_store = ex.get("open_store").and_then(|v| v.as_bool()).unwrap_or(false);
        if has_ids {
            lines.push(
                "Components (NFUA Store opens; it asks before it installs anything):"
                    .to_string(),
            );
        } else if has_apps {
            lines.push(
                "Apps & Browser (NFUA Store confirms before installing anything):".to_string(),
            );
        } else if has_store {
            lines.push("NFUA Store: open after Finish.".to_string());
        }
        if let Some(apt) = ex.get("apt").and_then(|v| v.as_array()) {
            let pkgs: Vec<&str> = apt.iter().filter_map(|x| x.as_str()).collect();
            if !pkgs.is_empty() {
                lines.push(format!("  - packages: {}", pkgs.join(", ")));
            }
        }
        if let Some(steps) = ex.get("steps").and_then(|v| v.as_array()) {
            for s in steps {
                let n = s.get("name").and_then(|v| v.as_str()).unwrap_or("");
                lines.push(format!("  - then: {n}"));
            }
        }
        if let Some(already) = ex.get("already").and_then(|v| v.as_array()) {
            for a in already {
                if let Some(s) = a.as_str() {
                    lines.push(format!("  - already there: {s}"));
                }
            }
        }
        if let Some(unavail) = ex.get("unavailable").and_then(|v| v.as_array()) {
            for u in unavail {
                if let Some(s) = u.as_str() {
                    lines.push(format!("  - not available: {s}"));
                }
            }
        }
        if let Some(hks) = ex.get("speech_hotkeys").and_then(|v| v.as_array()) {
            for hk in hks {
                let do_w = hk.get("do").and_then(|v| v.as_str()).unwrap_or("");
                let keys = hk.get("keys").and_then(|v| v.as_str()).unwrap_or("");
                let cmd = hk.get("command").and_then(|v| v.as_str()).unwrap_or("");
                match do_w {
                    "bind" => lines.push(format!("  - bind shortcut {keys} -> {cmd}")),
                    "keep" => lines.push(format!("  - keep shortcut {keys} ({cmd})")),
                    "taken" => {
                        let now_v = hk
                            .get("now")
                            .and_then(|v| v.as_str())
                            .unwrap_or("another shortcut");
                        lines.push(format!(
                            "  - shortcut {keys} already used by {now_v} (left alone)"
                        ));
                    }
                    _ => {}
                }
            }
        }
        if let Some(apps) = ex.get("apps").and_then(|v| v.as_array()) {
            for a in apps {
                let t = a.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let s = a.get("source").and_then(|v| v.as_str()).unwrap_or("");
                lines.push(format!("  - open in NFUA Store: {t} ({s})"));
            }
        }
        if let Some(apps_al) = ex.get("apps_already").and_then(|v| v.as_array()) {
            for a in apps_al {
                let t = a.get("title").and_then(|v| v.as_str()).unwrap_or("");
                lines.push(format!("  - already installed: {t}"));
            }
        }
        if let Some(br) = ex.get("browser").and_then(|v| v.as_object()) {
            let btitle = br.get("title").and_then(|v| v.as_str()).unwrap_or("Browser");
            if let Some(acts) = br.get("actions").and_then(|v| v.as_array()) {
                for act in acts {
                    let kind = act.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    if kind == "default" {
                        let desk = act.get("desktop").and_then(|v| v.as_str()).unwrap_or("");
                        lines.push(format!(
                            "  - set {btitle} as default web browser ({desk})"
                        ));
                    } else if kind == "pin" {
                        lines.push(format!("  - pin {btitle} to the taskbar"));
                    }
                }
            }
            if let Some(notes) = br.get("notes").and_then(|v| v.as_array()) {
                for n in notes {
                    if let Some(s) = n.as_str() {
                        lines.push(format!("  - {s}"));
                    }
                }
            }
        }
        if has_store && (has_ids || has_apps) {
            lines.push("  - open NFUA Store after Finish".to_string());
        }
    }

    // NFUA OS update
    if let Some(up) = parts.get("os_update") {
        if up.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false) {
            lines.push("NFUA OS update: not now.".to_string());
        } else {
            lines.push("NFUA OS update (last, through App Installer's signed package helper):".to_string());
            if let Some(steps) = up.get("steps").and_then(|v| v.as_array()) {
                for s in steps.iter().filter_map(|v| v.as_str()) {
                    lines.push(format!("  - {s}"));
                }
            }
            if let Some(reds) = up.get("red").and_then(|v| v.as_array()) {
                for r in reds.iter().filter_map(|v| v.as_str()) {
                    lines.push(format!("  ! {r}"));
                }
            }
            if up.get("helper").and_then(|v| v.as_bool()) == Some(false) {
                lines.push("  ! App Installer's system helper is not installed: the update will be skipped.".to_string());
            }
        }
    }
    lines
}

pub fn run<F>(choice: &Choice, mut on_step: F) -> Result<Value, Refused>
where
    F: FnMut(&str, &str),
{
    safety::require()?;
    let c = match normal(choice) {
        Ok(v) => v,
        Err(e) => return Ok(json!({ "ok": false, "error": e })),
    };
    let mut all_ok = true;
    let mut parts = Map::new();

    if let Some(ref sc) = c.system {
        on_step("system", "Applying display, power, mouse & sound settings...");
        let r = system_setup::apply(sc, |w| on_step("system", w))?;
        let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        all_ok &= ok;
        parts.insert("system".into(), r);
    }

    if let Some(ref lk) = c.look {
        on_step("look", "Applying the look through NFUA Studio...");
        let r = studio::apply(lk)?;
        let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        all_ok &= ok;
        parts.insert("look".into(), r);
    }

    let has_step3 = c.extras.is_some() || c.apps.is_some() || c.browser.is_some() || c.open_store;
    if has_step3 {
        on_step("extras", "Opening NFUA Store...");
        let mut r = json!({
            "ok": true,
            "ids": c.extras.clone().unwrap_or_default(),
            "apps": [],
            "handed": false,
        });
        if let Some(ref ids) = c.extras {
            let cat = extras::now();
            let hk = extras::bind_speech_hotkeys(ids, Some(&cat))?;
            let r_ex = extras::launch(ids)?;
            if let (Some(dst), Some(src)) = (r.as_object_mut(), r_ex.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
                dst.insert("ids".into(), json!(ids));
            }
            let any_hk = ["bound", "kept", "taken", "skipped", "failed"]
                .iter()
                .any(|k| {
                    hk.get(*k)
                        .and_then(|v| v.as_array())
                        .map(|a| !a.is_empty())
                        .unwrap_or(false)
                });
            if any_hk {
                r["speech_hotkeys"] = hk.clone();
                if !hk.get("ok").and_then(|v| v.as_bool()).unwrap_or(true) {
                    r["ok"] = json!(false);
                    if r.get("error").is_none() {
                        let errs: Vec<String> = hk
                            .get("failed")
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .map(|f| {
                                        format!(
                                            "{}: {}",
                                            f.get("keys").and_then(|v| v.as_str()).unwrap_or(""),
                                            f.get("error").and_then(|v| v.as_str()).unwrap_or("")
                                        )
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        r["error"] = json!(errs.join("; "));
                    }
                }
            }
        }
        if c.apps.is_some() || c.browser.is_some() {
            let st_cat = starter::now();
            if let Ok(sp) = starter::plan_apps(
                c.apps.as_deref().unwrap_or(&[]),
                c.browser.as_ref(),
                Some(&st_cat),
            ) {
                let queued = sp.get("queued").cloned().unwrap_or(json!([]));
                r["apps"] = queued.clone();
                r["apps_already"] = sp.get("already").cloned().unwrap_or(json!([]));
                if c.extras.is_none() {
                    let queued_ids: Vec<String> = queued
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.get("id").and_then(|v| v.as_str()).map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    if !queued_ids.is_empty() {
                        let lres = starter::launch_entries(&queued_ids)?;
                        r["launched_entry"] = json!(queued_ids[0]);
                        r["launched_entries"] = json!(queued_ids);
                        r["argv"] = lres.get("argv").cloned().unwrap_or(Value::Null);
                        let lok = lres.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                        r["handed"] = json!(lok);
                        if !lok {
                            r["ok"] = json!(false);
                            r["error"] = json!(lres
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("NFUA Store did not open."));
                        }
                    }
                }
                if let Some(ref br) = c.browser {
                    let br_res = starter::apply_browser_actions(br, Some(&st_cat))?;
                    let brok = br_res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    r["browser"] = br_res.clone();
                    if !brok {
                        r["ok"] = json!(false);
                        let errs: Vec<String> = br_res
                            .get("failed")
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .map(|f| {
                                        format!(
                                            "{}: {}",
                                            f.get("kind").and_then(|v| v.as_str()).unwrap_or(""),
                                            f.get("error").and_then(|v| v.as_str()).unwrap_or("")
                                        )
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let prev = r.get("error").and_then(|v| v.as_str()).unwrap_or("");
                        let merged = if prev.is_empty() {
                            errs.join("; ")
                        } else {
                            format!("{prev}; {}", errs.join("; "))
                        };
                        r["error"] = json!(merged);
                    }
                }
            }
        }
        if c.open_store {
            r["open_store"] = json!(true);
            if !r.get("handed").and_then(|v| v.as_bool()).unwrap_or(false) {
                let sres = extras::open_tool("nfua-install", None, &[], "NFUA Store");
                let sok = sres.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                r["handed"] = json!(sok);
                if let Some(argv) = sres.get("argv") {
                    r["argv"] = argv.clone();
                }
                if !sok {
                    r["ok"] = json!(false);
                    if r.get("error").is_none() {
                        r["error"] = json!(sres
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("NFUA Store did not open."));
                    }
                }
            }
        }
        let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        all_ok &= ok;
        parts.insert("extras".into(), r);
    }

    // Last: the longest part, and the one that asks for a password.
    if let Some(ref up) = c.os_update {
        on_step("os_update", "Updating NFUA OS...");
        let r = os_update::apply(up, |w| on_step("os_update", w))?;
        let ok = r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        all_ok &= ok;
        parts.insert("os_update".into(), r);
    }

    let mut summary = Map::new();
    for p in ["system", "look", "extras", "os_update"] {
        let status = match parts.get(p) {
            None => "skipped",
            Some(v) => {
                if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                    "done"
                } else {
                    "failed"
                }
            }
        };
        summary.insert(p.to_string(), json!(status));
    }
    let mut extra_m = Map::new();
    extra_m.insert("parts".into(), Value::Object(summary));
    let m = marker::write("finished", Some(extra_m)).unwrap_or_else(|_| json!({ "how": "finished" }));

    Ok(json!({
        "ok": all_ok,
        "parts": Value::Object(parts),
        "marker": m,
    }))
}

pub fn skip_all() -> Result<Value, Refused> {
    safety::require()?;
    marker::write("skipped", None).map_err(Refused)
}
