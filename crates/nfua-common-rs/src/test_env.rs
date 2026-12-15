//! Process-wide environment isolation guards for HiDPI scale tests.
//!
//! Always compiled (not `#[cfg(test)]`) so downstream workspace crates can import
//! `nfua_common_rs::ScaleTestGuard` directly in unit and integration tests without
//! duplicating locks or leaking `GPUI_X11_SCALE_FACTOR` / `NFUA_SCALE_FACTOR`
//! across parallel test threads.

use std::env;
use std::ffi::{OsStr, OsString};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};

/// Scale-related environment variables cleared by [`ScaleTestGuard::new`].
pub const SCALE_ENV_VARS: &[&str] = &[
    "GPUI_X11_SCALE_FACTOR",
    "NFUA_SCALE_FACTOR",
    "NFUA_SCALE",
    "GDK_SCALE",
    "GDK_DPI_SCALE",
    "QT_SCALE_FACTOR",
    "QT_SCREEN_SCALE_FACTORS",
    "QT_AUTO_SCREEN_SCALE_FACTOR",
    "QT_ENABLE_HIGHDPI_SCALING",
];

/// Scale-related environment variables stripped from subprocess [`Command`]s by [`clear_scale_env`].
pub const SUBPROCESS_SCALE_ENV_VARS: &[&str] = &[
    "GPUI_X11_SCALE_FACTOR",
    "NFUA_SCALE_FACTOR",
    "NFUA_SCALE",
    "GDK_SCALE",
    "GDK_DPI_SCALE",
    "QT_SCALE_FACTOR",
    "QT_AUTO_SCREEN_SCALE_FACTOR",
    "QT_SCREEN_SCALE_FACTORS",
    "XFT_DPI",
];

/// Strip ambient scale environment variables from a child [`Command`] so host
/// session exports (such as `GPUI_X11_SCALE_FACTOR=2`) cannot override test scales.
pub fn clear_scale_env(cmd: &mut Command) -> &mut Command {
    for &key in SUBPROCESS_SCALE_ENV_VARS {
        cmd.env_remove(key);
    }
    cmd
}

/// Clear ambient scale variables on `cmd` and set `NFUA_SCALE_FACTOR=scale`.
pub fn command_with_scale<'a>(cmd: &'a mut Command, scale: &str) -> &'a mut Command {
    clear_scale_env(cmd).env("NFUA_SCALE_FACTOR", scale)
}

static SCALE_ENV_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard that serializes HiDPI scale environment mutations across parallel test
/// threads, clears ambient scale variables, applies optional overrides, and restores
/// exact prior values on [`Drop`] (including when a test unwinds on panic).
#[must_use = "ScaleTestGuard restores environment variables immediately when dropped"]
pub struct ScaleTestGuard {
    saved: Vec<(OsString, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl ScaleTestGuard {
    /// Acquire the global scale-env lock, snapshot all [`SCALE_ENV_VARS`], and remove
    /// them from the process environment until this guard is dropped.
    pub fn new() -> Self {
        let lock = SCALE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut saved = Vec::with_capacity(SCALE_ENV_VARS.len());
        for &key in SCALE_ENV_VARS {
            saved.push((OsString::from(key), env::var_os(key)));
            env::remove_var(key);
        }
        Self { saved, _lock: lock }
    }

    /// Snapshot `key` if not already saved, then set `key = val` for this guard's lifetime.
    pub fn set(&mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> &mut Self {
        let key_ref = key.as_ref();
        self.snapshot_key(key_ref);
        env::set_var(key_ref, val);
        self
    }

    /// Builder-style variant of [`Self::set`] for single-expression test setup.
    pub fn with(mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> Self {
        self.set(key, val);
        self
    }

    /// Snapshot `key` if not already saved, then remove `key` for this guard's lifetime.
    pub fn remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        let key_ref = key.as_ref();
        self.snapshot_key(key_ref);
        env::remove_var(key_ref);
        self
    }

    fn snapshot_key(&mut self, key: &OsStr) {
        if !self.saved.iter().any(|(k, _)| k.as_os_str() == key) {
            self.saved.push((key.to_os_string(), env::var_os(key)));
        }
    }
}

impl Default for ScaleTestGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ScaleTestGuard {
    fn drop(&mut self) {
        for (key, prev) in self.saved.iter().rev() {
            match prev {
                Some(val) => env::set_var(key, val),
                None => env::remove_var(key),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn scale_test_guard_isolates_overrides_and_restores_on_drop_and_panic() {
        let orig_gpui = env::var_os("GPUI_X11_SCALE_FACTOR");
        let orig_nfua = env::var_os("NFUA_SCALE_FACTOR");
        let orig_qt = env::var_os("QT_ENABLE_HIGHDPI_SCALING");

        // Simulate a host desktop session exporting GPUI_X11_SCALE_FACTOR=2.
        env::set_var("GPUI_X11_SCALE_FACTOR", "2");
        env::set_var("NFUA_SCALE_FACTOR", "1.5");
        env::set_var("QT_ENABLE_HIGHDPI_SCALING", "1");

        {
            let mut guard = ScaleTestGuard::new();
            for &key in SCALE_ENV_VARS {
                assert_eq!(env::var_os(key), None, "{key} should be cleared");
            }
            guard.set("NFUA_SCALE_FACTOR", "1.25");
            guard.set("NFUA_SCALE_TEST_EXTRA", "custom");
            assert_eq!(env::var("NFUA_SCALE_FACTOR").as_deref(), Ok("1.25"));
            assert_eq!(env::var("NFUA_SCALE_TEST_EXTRA").as_deref(), Ok("custom"));
            // Leaked GPUI_X11_SCALE_FACTOR=2 is masked, so detect_scale_strict honours 1.25.
            assert_eq!(crate::shm_surface::detect_scale_strict(None, 0), 1.25);
        }

        // Exact prior values restored, and custom key removed.
        assert_eq!(env::var("GPUI_X11_SCALE_FACTOR").as_deref(), Ok("2"));
        assert_eq!(env::var("NFUA_SCALE_FACTOR").as_deref(), Ok("1.5"));
        assert_eq!(env::var("QT_ENABLE_HIGHDPI_SCALING").as_deref(), Ok("1"));
        assert_eq!(env::var_os("NFUA_SCALE_TEST_EXTRA"), None);

        // Even across a panic, Drop restores GPUI_X11_SCALE_FACTOR=2 and the next guard
        // recovers cleanly from the poisoned mutex.
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _guard = ScaleTestGuard::new().with("NFUA_SCALE_FACTOR", "1.75");
            assert_eq!(env::var_os("GPUI_X11_SCALE_FACTOR"), None);
            panic!("simulated test failure");
        }));
        assert!(panicked.is_err());
        assert_eq!(env::var("GPUI_X11_SCALE_FACTOR").as_deref(), Ok("2"));
        assert_eq!(env::var("NFUA_SCALE_FACTOR").as_deref(), Ok("1.5"));

        {
            let _recovered = ScaleTestGuard::new();
            assert_eq!(env::var_os("GPUI_X11_SCALE_FACTOR"), None);
        }
        assert_eq!(env::var("GPUI_X11_SCALE_FACTOR").as_deref(), Ok("2"));

        // Restore process env to its pre-test state.
        for (key, orig) in [
            ("GPUI_X11_SCALE_FACTOR", orig_gpui),
            ("NFUA_SCALE_FACTOR", orig_nfua),
            ("QT_ENABLE_HIGHDPI_SCALING", orig_qt),
        ] {
            match orig {
                Some(v) => env::set_var(key, v),
                None => env::remove_var(key),
            }
        }
    }

    #[test]
    fn clear_scale_env_and_command_with_scale_isolate_subprocess_env() {
        let mut cmd = Command::new("true");
        cmd.env("GPUI_X11_SCALE_FACTOR", "2")
            .env("NFUA_SCALE", "1.5")
            .env("QT_SCALE_FACTOR", "2")
            .env("XFT_DPI", "192");
        clear_scale_env(&mut cmd);

        for &key in SUBPROCESS_SCALE_ENV_VARS {
            let entry = cmd.get_envs().find(|(k, _)| *k == OsStr::new(key));
            assert_eq!(entry, Some((OsStr::new(key), None)), "{key} must be env_remove'd");
        }

        command_with_scale(&mut cmd, "1.25");
        let gpui = cmd.get_envs().find(|(k, _)| *k == OsStr::new("GPUI_X11_SCALE_FACTOR"));
        let nfua = cmd.get_envs().find(|(k, _)| *k == OsStr::new("NFUA_SCALE_FACTOR"));
        assert_eq!(gpui, Some((OsStr::new("GPUI_X11_SCALE_FACTOR"), None)));
        assert_eq!(nfua, Some((OsStr::new("NFUA_SCALE_FACTOR"), Some(OsStr::new("1.25")))));
    }

    fn collect_test_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_test_rs(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn workspace_tests_isolate_gpui_when_setting_nfua_scale_factor() {
        let ws_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root");

        let mut test_files = Vec::new();
        for top in ["apps", "crates"] {
            let Ok(crates) = std::fs::read_dir(ws_root.join(top)) else {
                continue;
            };
            for crate_dir in crates.flatten() {
                let tests_dir = crate_dir.path().join("tests");
                if tests_dir.is_dir() {
                    collect_test_rs(&tests_dir, &mut test_files);
                }
            }
        }

        let mut violations = Vec::new();
        for path in test_files {
            let Ok(src) = std::fs::read_to_string(&path) else {
                continue;
            };
            let lines: Vec<&str> = src.lines().collect();
            for (idx, line) in lines.iter().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("//") {
                    continue;
                }
                if line.contains(".env(\"NFUA_SCALE_FACTOR\"") {
                    let start = idx.saturating_sub(20);
                    let window = &lines[start..=idx];
                    let has_guard = window.iter().any(|l| {
                        l.contains("command_with_scale")
                            || l.contains("clear_scale_env")
                            || l.contains("env_remove(\"GPUI_X11_SCALE_FACTOR\")")
                    });
                    if !has_guard {
                        let rel = path.strip_prefix(ws_root).unwrap_or(&path);
                        violations.push(format!("{}:{}", rel.display(), idx + 1));
                    }
                }
            }
        }

        assert!(
            violations.is_empty(),
            "Found .env(\"NFUA_SCALE_FACTOR\" without command_with_scale / clear_scale_env / env_remove(\"GPUI_X11_SCALE_FACTOR\"):\n{}",
            violations.join("\n")
        );
    }
}
