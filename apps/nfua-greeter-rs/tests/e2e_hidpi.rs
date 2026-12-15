//! HiDPI captures of the real greeter binary on a private hidden 4K `Xvfb` (`:170`..`:179`):
//! 100 % / 150 % / 200 % all resolve to the requested scale and keep the NFUA 3x3 emblem
//! pixel-exact (nine filled squares, 90-degree corners, integer edges).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW};

struct Xvfb(Child);

impl Drop for Xvfb {
    fn drop(&mut self) {
        // Own child only, by PID; SIGTERM lets Xvfb remove its lock file.
        let pid = self.0.id() as libc::pid_t;
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

fn spawn_xvfb_4k() -> (String, Xvfb) {
    // Tests in this binary run in parallel: pick and start a display one at a time.
    static ALLOC: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _alloc = ALLOC.lock().unwrap_or_else(|e| e.into_inner());
    for d in (170u32..=179).rev() {
        if Path::new(&format!("/tmp/.X{d}-lock")).exists()
            || Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
        {
            continue;
        }
        let disp = format!(":{d}");
        let child = Command::new("prlimit")
            .args(["--core=1:1", "Xvfb", &disp, "-screen", "0", "3840x2160x24"])
            .args(["-nolisten", "tcp", "-dpi", "192"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb");
        let guard = Xvfb(child);
        let dl = Instant::now() + Duration::from_secs(5);
        while !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
            assert!(Instant::now() < dl, "Xvfb {disp} did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The display is ours only if the lock names our Xvfb; otherwise another server got
        // there first and ours has exited.
        let owner = std::fs::read_to_string(format!("/tmp/.X{d}-lock")).ok().and_then(|s| s.trim().parse::<u32>().ok());
        if owner != Some(guard.0.id()) {
            continue;
        }
        return (disp, guard);
    }
    panic!("no free hidden display in :170..:179");
}

fn round_px(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

#[test]
fn hidpi_captures_keep_scale_and_pixel_exact_logo() {
    let (disp, _xvfb) = spawn_xvfb_4k();
    let home = env::temp_dir().join(format!("nfua-greeter-hidpi-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_nfua-greeter-rs"));

    for scale in [1.0f32, 1.5, 2.0] {
        let shot = home.join(format!("clock-{scale}.png"));
        let mut out_cmd = Command::new("prlimit");
        out_cmd
            .arg("--core=1:1")
            .arg(&bin)
            .args(["--demo", "clock", "--time", "2026-12-09 10:24", "--shot"])
            .arg(&shot)
            .env_clear()
            .env("DISPLAY", &disp)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("cfg"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("PATH", "/usr/bin:/bin");
        nfua_common_rs::test_env::command_with_scale(&mut out_cmd, &scale.to_string())
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let out = out_cmd.output().expect("run greeter --demo");
        assert!(out.status.success(), "scale {scale}: greeter --demo failed");
        let rep: serde_json::Value = serde_json::from_slice(&out.stdout).expect("shot JSON");
        let got = rep["scale"].as_f64().unwrap_or(0.0) as f32;
        assert!((got - scale).abs() < 0.01, "requested {scale}, rendered at {got}");

        let img = image::open(&shot).expect("decode shot").to_rgb8();
        assert_eq!((img.width(), img.height()), (3840, 2160), "native 4K capture, no resizing");
        let at = |x: i32, y: i32| {
            let p = img.get_pixel(x as u32, y as u32);
            (p[0], p[1], p[2])
        };
        let (lx, ly, lsz) = (round_px(28.0, scale), round_px(24.0, scale), round_px(26.0, scale));
        let gap = (lsz / 14).max(1);
        let sq = ((lsz - 2 * gap) / 3).max(1);
        let total = sq * 3 + gap * 2;
        let (x0, y0) = (lx + (lsz - total) / 2, ly + (lsz - total) / 2);
        for r in 0..3 {
            for c in 0..3 {
                let col = if r == 1 && c == 1 { NFUA_LOGO_YELLOW } else { NFUA_LOGO_BLUE };
                let (sx, sy) = (x0 + c * (sq + gap), y0 + r * (sq + gap));
                // Every pixel of every square is the exact fill colour: square, sharp, unblended.
                for y in sy..sy + sq {
                    for x in sx..sx + sq {
                        assert_eq!(at(x, y), col, "scale {scale}: logo square ({r},{c}) pixel ({x},{y})");
                    }
                }
                // Just outside each corner the emblem colour must not bleed (no AA fringe).
                for (ox, oy) in [(sx - 1, sy - 1), (sx + sq, sy - 1), (sx - 1, sy + sq), (sx + sq, sy + sq)] {
                    assert_ne!(at(ox, oy), col, "scale {scale}: fringe at ({ox},{oy})");
                }
            }
        }
    }
    let _ = fs::remove_dir_all(&home);
}
