//! NFUA OS System Restore (`nfua-restore-rs`) — 1:1 native Rust rewrite of `nfua-restore`.

mod cli;
mod config;
mod data;
mod dbus_client;
mod icons;
mod names;
pub mod sandbox_boot;
mod strings;
mod typing;
mod ui;
mod widgets;

use std::env;
use std::process;

use nfua_common_rs::i18n;

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let _ = i18n::reload_active_locale();
    let argv: Vec<String> = env::args().skip(1).collect();
    let parsed = match cli::parse(&argv) {
        Ok(p) => p,
        Err(rc) => {
            eprintln!("{}", cli::USAGE);
            process::exit(rc);
        }
    };
    if let Some(rc) = cli::run_cli(&parsed) {
        process::exit(rc);
    }
    let rc = ui::run_gui(&parsed);
    process::exit(rc);
}
