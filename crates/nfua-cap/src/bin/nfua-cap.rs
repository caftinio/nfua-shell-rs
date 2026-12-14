//! `nfua-cap` CLI — probe host confinement features, validate `.nfuacap`
//! manifests, and run Tier-2 opt-in sandboxed commands (`nfua-cap exec`).

use std::env;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use nfua_cap::manifest::{load_profile, CapTier, Manifest};
use nfua_cap::{apply_manifest, probe_host};

fn usage() {
    eprintln!(
        "nfua-cap — NFUA OS capability confinement tool\n\
         \n\
         USAGE:\n\
         \tnfua-cap probe [--json]\n\
         \tnfua-cap validate <manifest.nfuacap>\n\
         \tnfua-cap exec [--profile <name> | --manifest <path>] [--allow-ro <path>]... [--allow-rw <path>]... [--unconfined] -- <cmd> [args...]"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
        return ExitCode::from(2);
    };

    match cmd {
        "probe" => cmd_probe(&args[1..]),
        "validate" => cmd_validate(&args[1..]),
        "exec" => cmd_exec(&args[1..]),
        "-h" | "--help" | "help" => {
            usage();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("nfua-cap: unknown subcommand '{other}'");
            usage();
            ExitCode::from(2)
        }
    }
}

fn cmd_probe(args: &[String]) -> ExitCode {
    let json = args.iter().any(|a| a == "--json");
    let info = probe_host();
    if json {
        match serde_json::to_string_pretty(&info) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("nfua-cap: serialize error: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!(
            "landlock_abi={} seccomp_filter={} peerpidfd={} lsms={}",
            info.landlock_abi
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into()),
            info.seccomp_filter,
            info.peerpidfd,
            info.active_lsms.join(",")
        );
    }
    ExitCode::SUCCESS
}

fn cmd_validate(args: &[String]) -> ExitCode {
    let Some(path) = args.first() else {
        eprintln!("nfua-cap validate: missing manifest path");
        return ExitCode::from(2);
    };
    match Manifest::from_file(path) {
        Ok(m) => {
            println!("OK: {} (v{}, tier={:?})", m.name, m.version, m.tier);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("INVALID: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_exec(args: &[String]) -> ExitCode {
    let mut profile_name: Option<String> = None;
    let mut manifest_path: Option<PathBuf> = None;
    let mut extra_ro: Vec<String> = Vec::new();
    let mut extra_rw: Vec<String> = Vec::new();
    let mut unconfined = false;
    let mut cmd_start: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                cmd_start = Some(i + 1);
                break;
            }
            "--profile" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("nfua-cap exec: --profile requires a value");
                    return ExitCode::from(2);
                };
                profile_name = Some(val.clone());
            }
            "--manifest" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("nfua-cap exec: --manifest requires a path");
                    return ExitCode::from(2);
                };
                manifest_path = Some(PathBuf::from(val));
            }
            "--allow-ro" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("nfua-cap exec: --allow-ro requires a path");
                    return ExitCode::from(2);
                };
                extra_ro.push(val.clone());
            }
            "--allow-rw" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("nfua-cap exec: --allow-rw requires a path");
                    return ExitCode::from(2);
                };
                extra_rw.push(val.clone());
            }
            "--unconfined" => {
                unconfined = true;
            }
            other => {
                eprintln!("nfua-cap exec: unexpected flag '{other}' (use '-- <cmd>')");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(start) = cmd_start else {
        eprintln!("nfua-cap exec: missing '-- <cmd>' separator");
        return ExitCode::from(2);
    };
    let cmd_slice = &args[start..];
    let Some((program, prog_args)) = cmd_slice.split_first() else {
        eprintln!("nfua-cap exec: empty command after '--'");
        return ExitCode::from(2);
    };

    if unconfined {
        eprintln!("nfua-cap: WARNING running '{program}' UNCONFINED by explicit user override");
    } else {
        let mut manifest = if let Some(path) = manifest_path {
            match Manifest::from_file(&path) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("nfua-cap exec: {e}");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            let name = profile_name.as_deref().unwrap_or("optin-default");
            match load_profile(name) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("nfua-cap exec: {e}");
                    return ExitCode::FAILURE;
                }
            }
        };

        manifest.landlock.read_only.extend(extra_ro);
        manifest.landlock.read_write.extend(extra_rw);

        if manifest.tier != CapTier::Unconfined {
            if let Err(e) = apply_manifest(&manifest) {
                eprintln!("nfua-cap exec: failed to apply confinement: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    let err = Command::new(program).args(prog_args).exec();
    eprintln!("nfua-cap exec: failed to exec '{program}': {err}");
    ExitCode::from(127)
}
