//! Step 3: optional components through NFUA Store (`nfua-install`), photo import (`nfua-import`),
//! built-in app launchers, and speech/dictation hotkey binding.
//!
//! Mirrors `nfua_welcome/extras.py`.

use crate::safety::{self, Refused};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const SELECT_FLAG: &str = "--select";
pub const SPEECH_CHANNEL: &str = "xfce4-keyboard-shortcuts";

const SPEECH_SCAN_PREFIXES: &[&str] = &[
    "/commands/custom/",
    "/commands/default/",
    "/xfwm4/custom/",
    "/xfwm4/default/",
];
const VOICE_HOTKEYS: &[(&str, &str)] = &[("<Super>c", "nfua-voice"), ("Menu", "nfua-voice")];
const DICTATE_HOTKEYS: &[(&str, &str)] = &[
    ("<Super>h", "nfua-dictate"),
    ("Scroll_Lock", "nfua-dictate"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtraComponent {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub steps: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtraBundle {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parts: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtrasState {
    pub available: bool,
    pub components: Vec<ExtraComponent>,
    pub bundles: Vec<ExtraBundle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn now() -> ExtrasState {
    let Some(cmd) = safety::app_command("nfua-install") else {
        return ExtrasState {
            available: false,
            components: Vec::new(),
            bundles: Vec::new(),
            error: Some("NFUA Store is not installed.".to_string()),
        };
    };
    let cs = cmd.to_string_lossy().into_owned();
    let Ok(r) = safety::run(&[&cs, "--extras", "--json"], 60, true) else {
        return ExtrasState {
            available: true,
            components: Vec::new(),
            bundles: Vec::new(),
            error: Some("NFUA Store gave no list.".to_string()),
        };
    };
    if r.code != 0 {
        let err = r.stderr.trim();
        let msg = if err.is_empty() {
            format!("exit {}", r.code)
        } else {
            err.to_string()
        };
        return ExtrasState {
            available: true,
            components: Vec::new(),
            bundles: Vec::new(),
            error: Some(format!(
                "NFUA Store gave no list: {}",
                safety::clip_str(&msg, 200)
            )),
        };
    }
    match serde_json::from_str::<Value>(&r.stdout) {
        Ok(j) => {
            let components: Vec<ExtraComponent> = j
                .get("components")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let bundles: Vec<ExtraBundle> = j
                .get("bundles")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            ExtrasState {
                available: true,
                components: components.into_iter().filter(|c| !c.id.is_empty()).collect(),
                bundles: bundles.into_iter().filter(|b| !b.id.is_empty()).collect(),
                error: None,
            }
        }
        Err(e) => ExtrasState {
            available: true,
            components: Vec::new(),
            bundles: Vec::new(),
            error: Some(format!("NFUA Store gave no list: {e}")),
        },
    }
}

pub fn normal(ids: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for raw in ids {
        for tok in raw.split(|c: char| c == ',' || c.is_whitespace()) {
            let i = tok.trim();
            if i.is_empty() {
                continue;
            }
            if !i
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            {
                return Err(format!("not a component id: {i:?}"));
            }
            if !out.iter().any(|x| x == i) {
                out.push(i.to_string());
            }
        }
    }
    Ok(out)
}

pub fn plan(ids: &[String]) -> Result<Value, String> {
    let ids = normal(ids)?;
    if ids.is_empty() {
        return Ok(json!({ "nothing": true }));
    }
    let Some(cmd) = safety::app_command("nfua-install") else {
        return Ok(json!({ "error": "NFUA Store is not installed." }));
    };
    let cs = cmd.to_string_lossy().into_owned();
    let mut argv: Vec<&str> = vec![&cs, "--extras"];
    for id in &ids {
        argv.push(id.as_str());
    }
    argv.push("--json");
    let Ok(r) = safety::run(&argv, 60, true) else {
        return Ok(json!({ "error": "NFUA Store did not answer." }));
    };
    if r.code != 0 {
        let msg = if !r.stderr.trim().is_empty() {
            r.stderr.trim().to_string()
        } else {
            format!("exit {}", r.code)
        };
        return Ok(json!({
            "error": format!("NFUA Store gave no plan: {}", safety::clip_str(&msg, 200))
        }));
    }
    match serde_json::from_str::<Value>(&r.stdout) {
        Ok(v) => Ok(v),
        Err(e) => Ok(json!({ "error": format!("NFUA Store gave no plan: {e}") })),
    }
}

pub fn can_select() -> bool {
    let Some(cmd) = safety::app_command("nfua-install") else {
        return false;
    };
    let cs = cmd.to_string_lossy().into_owned();
    safety::run(&[&cs, "--help"], 20, true)
        .map(|r| r.code == 0 && r.stdout.contains(SELECT_FLAG))
        .unwrap_or(false)
}

pub fn launch_argv(ids: &[String]) -> Option<Vec<String>> {
    let cmd = safety::app_command("nfua-install")?;
    let mut argv = vec![
        cmd.to_string_lossy().into_owned(),
        "--page".to_string(),
        "extras".to_string(),
    ];
    let ids = normal(ids).ok()?;
    if !ids.is_empty() && can_select() {
        argv.push(SELECT_FLAG.to_string());
        argv.extend(ids);
    }
    Some(argv)
}

pub fn launch(ids: &[String]) -> Result<Value, Refused> {
    safety::require()?;
    let ids = match normal(ids) {
        Ok(v) => v,
        Err(e) => return Ok(json!({ "ok": false, "argv": Value::Null, "handed": false, "error": e })),
    };
    if ids.is_empty() {
        return Ok(json!({ "ok": true, "argv": Value::Null, "handed": false }));
    }
    let Some(argv) = launch_argv(&ids) else {
        return Ok(json!({
            "ok": false,
            "argv": Value::Null,
            "handed": false,
            "error": "NFUA Store is not installed."
        }));
    };
    let handed = argv.iter().any(|a| a == SELECT_FLAG);
    match safety::spawn_detached(&argv) {
        Ok(()) => Ok(json!({ "ok": true, "argv": argv, "handed": handed })),
        Err(e) => Ok(json!({ "ok": false, "argv": argv, "handed": false, "error": e })),
    }
}

/// Safely launch a built-in NFUA OS binary (gated & stand-in checked).
pub fn open_tool(bin: &str, fallback_bin: Option<&str>, args: &[&str], label: &str) -> Value {
    if let Err(e) = safety::require() {
        return json!({ "ok": false, "argv": Value::Null, "error": e.0 });
    }
    let cmd = safety::app_command(bin).or_else(|| fallback_bin.and_then(safety::app_command));
    let Some(cmd) = cmd else {
        return json!({ "ok": false, "argv": Value::Null, "error": format!("{label} is not installed.") });
    };
    let mut argv = vec![cmd.to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|s| (*s).to_string()));
    match safety::spawn_detached(&argv) {
        Ok(()) => json!({ "ok": true, "argv": argv }),
        Err(e) => json!({ "ok": false, "argv": argv, "error": e }),
    }
}

fn canon_accel(accel: &str) -> String {
    let compact: String = accel.chars().filter(|c| !c.is_whitespace()).collect();
    let mut mods: HashSet<&'static str> = HashSet::new();
    let mut rest = compact.as_str();
    while let Some(after_lt) = rest.strip_prefix('<') {
        let Some(gt) = after_lt.find('>') else {
            break;
        };
        let m = &after_lt[..gt];
        match m.to_ascii_lowercase().as_str() {
            "super" | "mod4" => {
                mods.insert("Super");
            }
            "primary" | "control" | "ctrl" => {
                mods.insert("Primary");
            }
            "alt" | "mod1" => {
                mods.insert("Alt");
            }
            "shift" => {
                mods.insert("Shift");
            }
            _ => {}
        }
        rest = &after_lt[gt + 1..];
    }
    let mut out = String::new();
    for m in ["Primary", "Shift", "Alt", "Super"] {
        if mods.contains(m) {
            out.push('<');
            out.push_str(m);
            out.push('>');
        }
    }
    if rest.len() == 1 {
        out.push_str(&rest.to_ascii_lowercase());
    } else {
        out.push_str(rest);
    }
    out
}

fn runs_command(value: &str, cmd: &str) -> bool {
    value.split_whitespace().any(|w| {
        if w.contains('=') && !w.starts_with('/') {
            return false;
        }
        Path::new(w)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == cmd)
            .unwrap_or(false)
    })
}

pub fn speech_hotkeys_for(ids: &[String], cat: Option<&ExtrasState>) -> Vec<(String, String)> {
    let Ok(ids) = normal(ids) else {
        return Vec::new();
    };
    if ids.is_empty() {
        return Vec::new();
    }
    let mut expanded: Vec<String> = Vec::new();
    for cid in &ids {
        if let Some(c) = cat {
            if let Some(b) = c.bundles.iter().find(|b| b.id == *cid) {
                for part in &b.parts {
                    if !part.starts_with("apt:") && !expanded.contains(part) {
                        expanded.push(part.clone());
                    }
                }
            }
        }
        if !expanded.contains(cid) {
            expanded.push(cid.clone());
        }
    }
    let mut want_voice = false;
    let mut want_dictate = false;
    for cid in &expanded {
        let low = cid.to_ascii_lowercase();
        let mods: HashSet<String> = cat
            .and_then(|c| c.components.iter().find(|x| x.id == *cid))
            .map(|comp| {
                comp.steps
                    .iter()
                    .filter_map(|s| {
                        s.get("module")
                            .and_then(|m| m.as_str())
                            .map(|m| m.to_ascii_lowercase())
                    })
                    .collect()
            })
            .unwrap_or_default();
        if low == "voice" || low == "speech" {
            want_voice = true;
            want_dictate = true;
        } else if low == "nfua-voice" || mods.contains("nfua-voice") {
            want_voice = true;
        }
        if low == "dictate" || low == "nfua-dictate" || mods.contains("nfua-dictate") {
            want_dictate = true;
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if want_voice {
        for &(k, c) in VOICE_HOTKEYS {
            if seen.insert(k) {
                out.push((k.to_string(), c.to_string()));
            }
        }
    }
    if want_dictate {
        for &(k, c) in DICTATE_HOTKEYS {
            if seen.insert(k) {
                out.push((k.to_string(), c.to_string()));
            }
        }
    }
    out
}

fn xfconf_shortcuts() -> Option<HashMap<String, (String, String)>> {
    let r = safety::run(&["xfconf-query", "-c", SPEECH_CHANNEL, "-lv"], 5, true).ok()?;
    if r.code != 0 {
        return None;
    }
    let mut bindings = HashMap::new();
    for line in r.stdout.lines() {
        let Some((prop, val_raw)) = line.split_once(' ') else {
            continue;
        };
        let val = val_raw.trim();
        if val.is_empty() {
            continue;
        }
        for prefix in SPEECH_SCAN_PREFIXES {
            if let Some(rest) = prop.strip_prefix(prefix) {
                if !rest.contains('/') && rest != "override" {
                    bindings
                        .entry(canon_accel(rest))
                        .or_insert_with(|| (prop.to_string(), val.to_string()));
                }
                break;
            }
        }
    }
    Some(bindings)
}

pub fn plan_speech_hotkeys(ids: &[String], cat: Option<&ExtrasState>) -> Vec<Value> {
    let wanted = speech_hotkeys_for(ids, cat);
    if wanted.is_empty() {
        return Vec::new();
    }
    let Some(now_map) = xfconf_shortcuts() else {
        return wanted
            .into_iter()
            .map(|(k, c)| json!({ "keys": k, "command": c, "do": "skipped", "why": "no Xfce settings service" }))
            .collect();
    };
    let mut out = Vec::new();
    for (accel, cmd) in wanted {
        let prop = format!("/commands/custom/{accel}");
        match now_map.get(&canon_accel(&accel)) {
            None => out.push(json!({ "keys": accel, "command": cmd, "do": "bind", "prop": prop })),
            Some((hit_prop, hit_val))
                if hit_prop.starts_with("/commands/") && runs_command(hit_val, &cmd) =>
            {
                out.push(json!({ "keys": accel, "command": cmd, "do": "keep", "now": hit_val, "prop": hit_prop }));
            }
            Some((hit_prop, hit_val)) => {
                out.push(json!({ "keys": accel, "command": cmd, "do": "taken", "now": hit_val, "prop": hit_prop }));
            }
        }
    }
    out
}

fn xfconf_set(prop: &str, value: &str, kind: &str) -> Result<safety::RunResult, Refused> {
    let exists = safety::run(&["xfconf-query", "-c", SPEECH_CHANNEL, "-p", prop], 5, true)
        .map(|r| r.code == 0)
        .unwrap_or(false);
    if exists {
        safety::run(
            &["xfconf-query", "-c", SPEECH_CHANNEL, "-p", prop, "-s", value],
            5,
            false,
        )
    } else {
        safety::run(
            &[
                "xfconf-query",
                "-c",
                SPEECH_CHANNEL,
                "-p",
                prop,
                "-n",
                "-t",
                kind,
                "-s",
                value,
            ],
            5,
            false,
        )
    }
}

pub fn bind_speech_hotkeys(ids: &[String], cat: Option<&ExtrasState>) -> Result<Value, Refused> {
    safety::require()?;
    let items = plan_speech_hotkeys(ids, cat);
    let mut bound = Vec::new();
    let mut kept = Vec::new();
    let mut taken = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();

    for item in items {
        let do_what = item.get("do").and_then(|v| v.as_str()).unwrap_or("");
        match do_what {
            "bind" => {
                let prop = item.get("prop").and_then(|v| v.as_str()).unwrap_or("");
                let cmd = item.get("command").and_then(|v| v.as_str()).unwrap_or("");
                let r1 = xfconf_set(prop, cmd, "string")?;
                if r1.code == 0 {
                    let sn = format!("{prop}/startup-notify");
                    let r2 = xfconf_set(&sn, "false", "bool")?;
                    if r2.code == 0 {
                        bound.push(item);
                    } else {
                        let mut f = item;
                        f["error"] = json!(if !r2.stderr.trim().is_empty() {
                            r2.stderr.trim().to_string()
                        } else {
                            format!("exit {}", r2.code)
                        });
                        failed.push(f);
                    }
                } else {
                    let mut f = item;
                    f["error"] = json!(if !r1.stderr.trim().is_empty() {
                        r1.stderr.trim().to_string()
                    } else {
                        format!("exit {}", r1.code)
                    });
                    failed.push(f);
                }
            }
            "keep" => kept.push(item),
            "taken" => taken.push(item),
            _ => skipped.push(item),
        }
    }
    let ok = failed.is_empty();
    Ok(json!({
        "ok": ok,
        "bound": bound,
        "kept": kept,
        "taken": taken,
        "skipped": skipped,
        "failed": failed,
    }))
}
