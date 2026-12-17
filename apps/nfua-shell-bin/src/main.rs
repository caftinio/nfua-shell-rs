//! NFUA OS BusyBox-style multi-call binary (`nfua-shell-bin`).
//!
//! Links 75 NFUA OS applets (apps, shell surfaces, admin consoles, control-panel dialogs,
//! background daemons, and CLI tools) into one shared ELF executable so the Linux kernel
//! maps `.text` and `.rodata` once across every running process.

use std::env;
use std::ffi::CString;
use std::fmt;
use std::io::{self, Write};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

type AppletFn = fn() -> ExitCode;

/// The reader of our stdout/stderr went away (`head`, a closed parent such as System Check
/// mid-scan). There is nobody left to tell anything, so leave quietly and successfully.
fn exit_on_closed_pipe() -> ! {
    // SAFETY: `_exit` skips atexit/stdio flushing on purpose: the buffered output has
    // nowhere to go, and flushing it could hit the same closed pipe again.
    unsafe { libc::_exit(0) }
}

/// `println!`/`eprintln!` panic when the pipe is closed (EPIPE: Rust ignores SIGPIPE), and the
/// release build aborts on panic, so a vanished reader used to leave a core dump. True for
/// exactly that panic message from std's print macros.
fn is_closed_stdio_pipe_panic(msg: &str) -> bool {
    let msg = msg.trim_start();
    (msg.starts_with("failed printing to stdout") || msg.starts_with("failed printing to stderr"))
        && msg.contains(&format!("(os error {})", libc::EPIPE))
}

/// Turn the print macros' broken-pipe panic into a quiet exit for every applet linked here,
/// including CLI paths in crates that print with `println!` (e.g. `nfua-shell --doctor`).
/// Every other panic keeps the default report.
fn install_closed_pipe_exit() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let msg = match payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
        {
            Some(m) => m.to_string(),
            // "panicked at <file>:<line>:\n<message>"
            None => info.to_string().split_once('\n').map(|(_, m)| m.to_string()).unwrap_or_default(),
        };
        if is_closed_stdio_pipe_panic(&msg) {
            exit_on_closed_pipe();
        }
        previous(info);
    }));
}

/// Fallible write of this binary's own stdout: once the reader is gone, exit quietly. Other
/// errors are dropped (there is no better place to report them).
fn write_out(args: fmt::Arguments<'_>) {
    let mut w = io::stdout().lock();
    if let Err(e) = w.write_fmt(args).and_then(|()| w.flush()) {
        if e.kind() == io::ErrorKind::BrokenPipe {
            exit_on_closed_pipe();
        }
    }
}

/// Fallible write of a diagnostic: if stderr is gone the message is lost, but the caller still
/// returns its own exit code.
fn write_err(args: fmt::Arguments<'_>) {
    let _ = io::stderr().lock().write_fmt(args);
}

macro_rules! outln {
    ($($t:tt)*) => { write_out(format_args!("{}\n", format_args!($($t)*))) };
}

macro_rules! errln {
    ($($t:tt)*) => { write_err(format_args!("{}\n", format_args!($($t)*))) };
}

pub const APPLETS: &[&str] = &[
    "nfua-accounts",
    "nfua-actioncenter",
    "nfua-alttab",
    "nfua-arcworker",
    "nfua-archive",
    "nfua-cad",
    "nfua-calc",
    "nfua-cleanup",
    "nfua-clipboard",
    "nfua-clock",
    "nfua-commander",
    "nfua-compmgmt",
    "nfua-copydialog",
    "nfua-desktop",
    "nfua-devices",
    "nfua-devicesd",
    "nfua-devmgr",
    "nfua-diskmgmt",
    "nfua-edge-grab",
    "nfua-eventviewer",
    "nfua-evtwatch",
    "nfua-explorer",
    "nfua-filedialog",
    "nfua-firewall",
    "nfua-fmproxy",
    "nfua-fontmgr",
    "nfua-fontview",
    "nfua-greeter",
    "nfua-hwsetup",
    "nfua-import",
    "nfua-input-guard",
    "nfua-install",
    "nfua-lockscreen",
    "nfua-lockscreend",
    "nfua-msinfo",
    "nfua-network",
    "nfua-network-agent",
    "nfua-notepad",
    "nfua-osd",
    "nfua-pdf",
    "nfua-photoviewer",
    "nfua-polkit-agent",
    "nfua-power",
    "nfua-powerd",
    "nfua-presets",
    "nfua-programs",
    "nfua-project",
    "nfua-regedit",
    "nfua-resmon",
    "nfua-run",
    "nfua-search",
    "nfua-search-daemon",
    "nfua-search-ui",
    "nfua-searchd",
    "nfua-security",
    "nfua-services",
    "nfua-settings",
    "nfua-sharing",
    "nfua-shell",
    "nfua-snip",
    "nfua-sound",
    "nfua-startmenu",
    "nfua-startup",
    "nfua-steamwatch",
    "nfua-studio",
    "nfua-syscheck",
    "nfua-sysprop",
    "nfua-taskbar",
    "nfua-taskmgr",
    "nfua-tasksched",
    "nfua-terminal",
    "nfua-tray",
    "nfua-usbwriter",
    "nfua-welcome",
    "nfua-window-memory"
];

fn lookup_applet(name: &str) -> Option<AppletFn> {
    match name {
        "nfua-accounts" | "nfua-accounts-rs" => Some(nfua_accounts_rs::__nfua_applet_main),
        "nfua-actioncenter" | "nfua-actioncenter-rs" => Some(nfua_actioncenter_rs::__nfua_applet_main),
        "nfua-alttab" | "nfua-alttab-rs" => Some(nfua_alttab_rs::__nfua_applet_main),
        "nfua-arcworker" | "nfua-arcworker-rs" => Some(nfua_arcworker_rs::__nfua_applet_main),
        "nfua-archive" | "nfua-archive-rs" => Some(nfua_archive_rs::__nfua_applet_main),
        "nfua-cad" | "nfua-cad-rs" => Some(nfua_cad_rs::__nfua_applet_main),
        "nfua-calc" | "nfua-calc-rs" => Some(nfua_calc_rs::__nfua_applet_main),
        "nfua-cleanup" | "nfua-cleanup-rs" => Some(nfua_cleanup_rs::__nfua_applet_main),
        "nfua-clipboard" | "nfua-clipboard-rs" => Some(nfua_clipboard_rs::__nfua_applet_main),
        "nfua-clock" | "nfua-clock-rs" => Some(nfua_clock_rs::__nfua_applet_main),
        "nfua-commander" | "nfua-commander-rs" => Some(nfua_commander_rs::__nfua_applet_main),
        "nfua-compmgmt" | "nfua-compmgmt-rs" => Some(nfua_compmgmt_rs::__nfua_applet_main),
        "nfua-desktop" | "nfua-desktop-rs" => Some(nfua_desktop_rs::__nfua_applet_main),
        "nfua-devices" | "nfua-devices-rs" => Some(nfua_devices_rs::__nfua_applet_main),
        "nfua-devmgr" | "nfua-devmgr-rs" => Some(nfua_devmgr_rs::__nfua_applet_main),
        "nfua-diskmgmt" | "nfua-diskmgmt-rs" | "nfua-usbwriter" | "nfua-usbwriter-rs" => Some(nfua_diskmgmt_rs::__nfua_applet_main),
        "nfua-edge-grab" | "nfua-edge-grab-rs" => Some(nfua_edge_grab_rs::__nfua_applet_main),
        "nfua-eventviewer" | "nfua-eventviewer-rs" => Some(nfua_eventviewer_rs::__nfua_applet_main),
        "nfua-explorer" | "nfua-explorer-rs" | "nfua-copydialog" => Some(nfua_explorer_rs::__nfua_applet_main),
        "nfua-filedialog" | "nfua-filedialog-rs" => Some(nfua_filedialog_rs::__nfua_applet_main),
        "nfua-firewall" | "nfua-firewall-rs" => Some(nfua_firewall_rs::__nfua_applet_main),
        "nfua-fontmgr" | "nfua-fontmgr-rs" | "nfua-fontview" => Some(nfua_fontmgr_rs::__nfua_applet_main),
        "nfua-greeter" | "nfua-greeter-rs" => Some(nfua_greeter_rs::__nfua_applet_main),
        "nfua-hwsetup" | "nfua-hwsetup-rs" => Some(nfua_hwsetup_rs::__nfua_applet_main),
        "nfua-import" | "nfua-import-rs" => Some(nfua_import_rs::__nfua_applet_main),
        "nfua-install" | "nfua-install-rs" => Some(nfua_install_rs::__nfua_applet_main),
        "nfua-lockscreen" | "nfua-lockscreen-rs" => Some(nfua_lockscreen_rs::__nfua_applet_main),
        "nfua-msinfo" | "nfua-msinfo-rs" => Some(nfua_msinfo_rs::__nfua_applet_main),
        "nfua-network-agent" | "nfua-network-agent-rs" => Some(nfua_network_agent_rs::__nfua_applet_main),
        "nfua-network" | "nfua-network-rs" => Some(nfua_network_rs::__nfua_applet_main),
        "nfua-notepad" | "nfua-notepad-rs" => Some(nfua_notepad_rs::__nfua_applet_main),
        "nfua-osd" | "nfua-osd-rs" => Some(nfua_osd_rs::__nfua_applet_main),
        "nfua-pdf" | "nfua-pdf-rs" => Some(nfua_pdf_rs::__nfua_applet_main),
        "nfua-photoviewer" | "nfua-photoviewer-rs" => Some(nfua_photoviewer_rs::__nfua_applet_main),
        "nfua-polkit-agent" | "nfua-polkit-agent-rs" => Some(nfua_polkit_agent_rs::__nfua_applet_main),
        "nfua-power" | "nfua-power-rs" => Some(nfua_power_rs::__nfua_applet_main),
        "nfua-presets" | "nfua-presets-rs" => Some(nfua_presets_rs::__nfua_applet_main),
        "nfua-programs" | "nfua-programs-rs" => Some(nfua_programs_rs::__nfua_applet_main),
        "nfua-project" | "nfua-project-rs" => Some(nfua_project_rs::__nfua_applet_main),
        "nfua-regedit" | "nfua-regedit-rs" => Some(nfua_regedit_rs::__nfua_applet_main),
        "nfua-resmon" | "nfua-resmon-rs" => Some(nfua_resmon_rs::__nfua_applet_main),
        "nfua-run" | "nfua-run-rs" => Some(nfua_run_rs::__nfua_applet_main),
        "nfua-search-ui" | "nfua-search-ui-rs" | "nfua-search" => Some(nfua_search_ui_rs::__nfua_applet_main),
        "nfua-searchd" | "nfua-searchd-rs" | "nfua-search-daemon" => Some(nfua_searchd_rs::__nfua_applet_main),
        "nfua-security" | "nfua-security-rs" => Some(nfua_security_rs::__nfua_applet_main),
        "nfua-services" | "nfua-services-rs" => Some(nfua_services_rs::__nfua_applet_main),
        "nfua-settings" | "nfua-settings-rs" => Some(nfua_settings_rs::__nfua_applet_main),
        "nfua-sharing" | "nfua-sharing-rs" => Some(nfua_sharing_rs::__nfua_applet_main),
        "nfua-shell" | "nfua-shell-rs" => Some(nfua_shell_rs::__nfua_applet_main),
        "nfua-snip" | "nfua-snip-rs" => Some(nfua_snip_rs::__nfua_applet_main),
        "nfua-sound" | "nfua-sound-rs" => Some(nfua_sound_rs::__nfua_applet_main),
        "nfua-startmenu" | "nfua-startmenu-rs" => Some(nfua_startmenu_rs::__nfua_applet_main),
        "nfua-startup" | "nfua-startup-rs" => Some(nfua_startup_rs::__nfua_applet_main),
        "nfua-studio" | "nfua-studio-rs" => Some(nfua_studio_rs::__nfua_applet_main),
        "nfua-syscheck" | "nfua-syscheck-rs" => Some(nfua_syscheck_rs::__nfua_applet_main),
        "nfua-sysprop" | "nfua-sysprop-rs" => Some(nfua_sysprop_rs::__nfua_applet_main),
        "nfua-taskbar" | "nfua-taskbar-rs" => Some(nfua_taskbar_rs::__nfua_applet_main),
        "nfua-taskmgr" | "nfua-taskmgr-rs" => Some(nfua_taskmgr_rs::__nfua_applet_main),
        "nfua-tasksched" | "nfua-tasksched-rs" => Some(nfua_tasksched_rs::__nfua_applet_main),
        "nfua-terminal" | "nfua-terminal-rs" => Some(nfua_terminal_rs::__nfua_applet_main),
        "nfua-tray" | "nfua-tray-rs" => Some(nfua_tray_rs::__nfua_applet_main),
        "nfua-welcome" | "nfua-welcome-rs" => Some(nfua_welcome_rs::__nfua_applet_main),
        "nfua-window-memory" | "nfua-window-memory-rs" => Some(nfua_window_memory_rs::__nfua_applet_main),
        "nfua-devicesd" | "nfua-devicesd-rs" => Some(|| nfua_devices_rs::devicesd_main(nfua_watchers_rs::applets::devicesd::__nfua_applet_main)),
        "nfua-evtwatch" | "nfua-evtwatch-rs" => Some(nfua_watchers_rs::applets::evtwatch::__nfua_applet_main),
        "nfua-fmproxy" | "nfua-fmproxy-rs" => Some(nfua_watchers_rs::applets::fmproxy::__nfua_applet_main),
        "nfua-input-guard" | "nfua-input-guard-rs" => Some(nfua_watchers_rs::applets::input_guard::__nfua_applet_main),
        "nfua-lockscreend" | "nfua-lockscreend-rs" => Some(nfua_watchers_rs::applets::lockscreend::__nfua_applet_main),
        "nfua-powerd" | "nfua-powerd-rs" => Some(nfua_watchers_rs::applets::powerd::__nfua_applet_main),
        "nfua-steamwatch" | "nfua-steamwatch-rs" => Some(nfua_watchers_rs::applets::steamwatch::__nfua_applet_main),
        _ => None,
    }
}

fn set_proc_comm(name: &str) {
    // Linux PR_SET_NAME accepts up to 15 bytes + NUL.
    let truncated: String = name.bytes().take(15).map(|b| b as char).collect();
    if let Ok(c) = CString::new(truncated) {
        // SAFETY: valid NUL-terminated <= 16-byte buffer for PR_SET_NAME.
        unsafe {
            libc::prctl(libc::PR_SET_NAME, c.as_ptr(), 0, 0, 0);
        }
    }
}

fn dispatch(applet_name: &str, entry: AppletFn) -> ExitCode {
    let pid_str = std::process::id().to_string();
    env::set_var("NFUA_SHELL_APPLET", applet_name);
    env::set_var("NFUA_SHELL_APPLET_PID", &pid_str);
    set_proc_comm(applet_name);
    entry()
}

fn install_symlinks(dir: &Path, target: &Path) -> ExitCode {
    if let Err(e) = std::fs::create_dir_all(dir) {
        errln!("nfua-shell-bin: cannot create {}: {e}", dir.display());
        return ExitCode::from(1);
    }
    let mut created = 0usize;
    for &name in APPLETS {
        let link_path = dir.join(name);
        if link_path.exists() || link_path.symlink_metadata().is_ok() {
            if let Err(e) = std::fs::remove_file(&link_path) {
                errln!("nfua-shell-bin: cannot replace {}: {e}", link_path.display());
                return ExitCode::from(1);
            }
        }
        if let Err(e) = symlink(target, &link_path) {
            errln!("nfua-shell-bin: cannot symlink {} -> {}: {e}", link_path.display(), target.display());
            return ExitCode::from(1);
        }
        created += 1;
    }
    outln!("installed {created} symlinks in {} -> {}", dir.display(), target.display());
    ExitCode::SUCCESS
}

fn print_help() {
    outln!("nfua-shell-bin {} — NFUA OS multi-call binary ({} applets)", env!("CARGO_PKG_VERSION"), APPLETS.len());
    outln!("Usage:");
    outln!("  nfua-shell-bin <applet> [args...]");
    outln!("  nfua-shell-bin --list");
    outln!("  nfua-shell-bin --install-symlinks <dir> [--target <bin-path>]");
    outln!("  <symlink-name> [args...]");
}

fn main() -> ExitCode {
    install_closed_pipe_exit();
    let args: Vec<String> = env::args().collect();
    let argv0_base = args
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("nfua-shell-bin");

    // 1. Direct symlink invocation (e.g. /usr/bin/nfua-taskbar, /usr/bin/nfua-explorer)
    if let Some(entry) = lookup_applet(argv0_base) {
        return dispatch(argv0_base, entry);
    }

    // 2. Built-in multi-call CLI flags when invoked directly as nfua-shell-bin
    let arg1 = args.get(1).map(String::as_str);
    match arg1 {
        None | Some("--help" | "-h") => {
            print_help();
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-V") => {
            outln!("nfua-shell-bin {} ({} applets)", env!("CARGO_PKG_VERSION"), APPLETS.len());
            return ExitCode::SUCCESS;
        }
        Some("--list") => {
            for &name in APPLETS {
                outln!("{name}");
            }
            return ExitCode::SUCCESS;
        }
        Some("--install-symlinks") => {
            let Some(dir) = args.get(2) else {
                errln!("nfua-shell-bin: --install-symlinks requires a target directory");
                return ExitCode::from(2);
            };
            let target = if args.get(3).map(String::as_str) == Some("--target") {
                match args.get(4) {
                    Some(t) => std::path::PathBuf::from(t),
                    None => {
                        errln!("nfua-shell-bin: --target requires a path");
                        return ExitCode::from(2);
                    }
                }
            } else {
                env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("/usr/lib/nfua-os/nfua-shell-bin"))
            };
            return install_symlinks(Path::new(dir), &target);
        }
        Some(sub) => {
            // 3. Explicit subcommand dispatch (`nfua-shell-bin nfua-calc --status`):
            //    re-exec /proc/self/exe in-place with argv[0]=<subcommand> and args[2..]
            //    so every applet sees identical std::env::args() without shifting!
            if lookup_applet(sub).is_some() {
                let exe = env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("/proc/self/exe"));
                let err = Command::new(exe).arg0(sub).args(&args[2..]).exec();
                errln!("nfua-shell-bin: exec failed for {sub}: {err}");
                return ExitCode::from(126);
            }
        }
    }

    // 4. Direct self-reexec fallback: if a running applet called Command::new(current_exe()),
    //    its direct child inherits NFUA_SHELL_APPLET + NFUA_SHELL_APPLET_PID == getppid().
    if let (Ok(parent_applet), Ok(parent_pid_s)) = (env::var("NFUA_SHELL_APPLET"), env::var("NFUA_SHELL_APPLET_PID")) {
        if let Ok(expected_ppid) = parent_pid_s.parse::<u32>() {
            // SAFETY: getppid is always safe.
            let actual_ppid = unsafe { libc::getppid() } as u32;
            if actual_ppid == expected_ppid {
                if let Some(entry) = lookup_applet(&parent_applet) {
                    return dispatch(&parent_applet, entry);
                }
            }
        }
    }

    errln!("nfua-shell-bin: unknown applet '{}'. Run `nfua-shell-bin --list`.", arg1.unwrap_or(argv0_base));
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_print_macros_broken_pipe_panic_is_swallowed() {
        let epipe = libc::EPIPE;
        assert!(is_closed_stdio_pipe_panic(&format!(
            "failed printing to stdout: Broken pipe (os error {epipe})"
        )));
        assert!(is_closed_stdio_pipe_panic(&format!(
            "failed printing to stderr: Broken pipe (os error {epipe})"
        )));
        assert!(!is_closed_stdio_pipe_panic(
            "failed printing to stdout: No space left on device (os error 28)"
        ));
        assert!(!is_closed_stdio_pipe_panic(&format!(
            "index out of bounds (os error {epipe})"
        )));
        assert!(!is_closed_stdio_pipe_panic(""));
    }

    #[test]
    fn test_all_applets_registered_and_unique() {
        assert_eq!(APPLETS.len(), 75, "expected 75 applets, got {}", APPLETS.len());
        let mut seen = std::collections::BTreeSet::new();
        for &name in APPLETS {
            assert!(seen.insert(name), "duplicate applet name: {name}");
            assert!(lookup_applet(name).is_some(), "missing dispatch arm for {name}");
        }
        // Also check -rs suffixes resolve cleanly
        assert!(lookup_applet("nfua-taskbar-rs").is_some());
        assert!(lookup_applet("nfua-powerd-rs").is_some());
        assert!(lookup_applet("nfua-input-guard-rs").is_some());
        assert!(lookup_applet("nfua-polkit-agent-rs").is_some());
        assert!(lookup_applet("nfua-shell-rs").is_some());
        assert!(lookup_applet("nfua-archive-rs").is_some());
        assert!(lookup_applet("nfua-arcworker-rs").is_some());
    }
}
