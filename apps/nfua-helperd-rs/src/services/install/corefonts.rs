//! Fetch the publisher archives before dpkg starts. Ubuntu's config script checks
//! these same hashes in msttcorefonts/dldir and postinst consumes the local files.
use super::{HelperError, Io, Result, Slot, Tool};
use crate::{hash, runner::Runner, store};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const PACKAGE: &str = "ttf-mscorefonts-installer";
// EXESHA256S from msttcorefonts 3.8.1ubuntu2.
const FILES: &[(&str, &str)] = &[
    (
        "andale32.exe",
        "0524fe42951adc3a7eb870e32f0920313c71f170c859b5f770d82b4ee111e970",
    ),
    (
        "arial32.exe",
        "85297a4d146e9c87ac6f74822734bdee5f4b2a722d7eaa584b7f2cbf76f478f6",
    ),
    (
        "arialb32.exe",
        "a425f0ffb6a1a5ede5b979ed6177f4f4f4fdef6ae7c302a7b7720ef332fec0a8",
    ),
    (
        "comic32.exe",
        "9c6df3feefde26d4e41d4a4fe5db2a89f9123a772594d7f59afd062625cd204e",
    ),
    (
        "courie32.exe",
        "bb511d861655dde879ae552eb86b134d6fae67cb58502e6ff73ec5d9151f3384",
    ),
    (
        "georgi32.exe",
        "2c2c7dcda6606ea5cf08918fb7cd3f3359e9e84338dc690013f20cd42e930301",
    ),
    (
        "impact32.exe",
        "6061ef3b7401d9642f5dfdb5f2b376aa14663f6275e60a51207ad4facf2fccfb",
    ),
    (
        "times32.exe",
        "db56595ec6ef5d3de5c24994f001f03b2a13e37cee27bc25c58f6f43e8f807ab",
    ),
    (
        "trebuc32.exe",
        "5a690d9bb8510be1b8b4fe49f1f2319651fe51bbe54775ddddd8ef0bd07fdac9",
    ),
    (
        "verdan32.exe",
        "c1cb61255e363166794e47664e2f21af8e3a26cb6346eb8d2ae2fa85dd5aad96",
    ),
    (
        "webdin32.exe",
        "64595b5abc1080fba8610c5c34fab5863408e806aafe84653ca8575bed17d75a",
    ),
];

const MIRRORS: &[&str] = &[
    "downloads.sourceforge.net",
    "netix.dl.sourceforge.net",
    "pilotfiber.dl.sourceforge.net",
];

fn seed(runner: &dyn Runner, dir: Option<&Path>) -> Result<()> {
    let path = dir.map_or("", |p| p.to_str().unwrap_or(""));
    let mut input = format!("{PACKAGE} msttcorefonts/dldir string {path}\n");
    if dir.is_some() {
        input.push_str(&format!(
            "{PACKAGE} msttcorefonts/accepted-mscorefonts-eula boolean true\n"
        ));
    }
    let out = runner
        .run_io(
            Tool::DebconfSetSelections,
            &[],
            Io {
                stdin: Some(&input),
                ..Io::default()
            },
        )
        .map_err(HelperError::failed)?;
    if !out.ok {
        return Err(HelperError::failed(format!(
            "Cannot set core font preferences: {}",
            out.why()
        )));
    }
    Ok(())
}

pub(super) struct Stage<'a> {
    dir: PathBuf,
    runner: &'a dyn Runner,
    seeded: bool,
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        // A stale dldir sends the next package configuration into a bad-directory loop.
        if self.seeded && seed(self.runner, None).is_err() {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn download(stage: &Stage<'_>, name: &str, digest: &str, stop: impl Fn() -> bool) -> Result<()> {
    for host in MIRRORS {
        if stop() {
            return Ok(());
        }
        let url = if *host == "downloads.sourceforge.net" {
            format!("https://{host}/corefonts/{name}")
        } else {
            format!("https://{host}/project/corefonts/the%20fonts/final/{name}")
        };
        let args = [
            "-q",
            "-fsSL",
            "--proto",
            "=https",
            "--max-redirs",
            "4",
            "--max-filesize",
            "2097152",
            "--connect-timeout",
            "3",
            "--max-time",
            "9",
            "--output",
            name,
            &url,
        ];
        let mut watch = |_: Option<&str>| stop();
        let io = Io {
            dir: Some(&stage.dir),
            download_job: true,
            watch: Some(&mut watch),
            ..Io::default()
        };
        let out = stage
            .runner
            .run_io(Tool::Curl, &args, io)
            .map_err(HelperError::failed)?;
        if out.ok && hash::sha256_file(&stage.dir.join(name)) == digest {
            return Ok(());
        }
    }
    if stop() {
        return Ok(());
    }
    Err(HelperError::failed(format!(
        "Could not download and verify {name} from the font mirrors."
    )))
}

pub(super) fn stage<'a>(s: &'a Slot<'_>) -> Result<Option<Stage<'a>>> {
    let parent = s.me.cfg.path("/run/nfua-install");
    let dir = parent.join(format!("fonts-{}", s.token));
    store::ensure_private_dir(&parent)
        .and_then(|()| std::fs::create_dir(&dir))
        .map_err(|e| HelperError::failed(format!("Cannot stage core fonts: {e}")))?;
    let mut stage = Stage {
        dir,
        runner: s.me.apt.runner.as_ref(),
        seeded: false,
    };
    let failed = AtomicBool::new(false);
    let stop = || s.cancelled() || failed.load(Ordering::Acquire);
    s.progress("download", 0.0, "Downloading Classic web fonts");
    let queue = std::sync::Mutex::new(FILES.iter());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| -> Result<()> {
        for _ in 0..4 {
            let (tx, queue, stage, failed) = (tx.clone(), &queue, &stage, &failed);
            scope.spawn(move || loop {
                let Some(&(name, digest)) = queue.lock().unwrap().next() else {
                    break;
                };
                if stop() {
                    break;
                }
                let result = download(stage, name, digest, stop);
                if result.is_err() {
                    failed.store(true, Ordering::Release);
                }
                let _ = tx.send(result.map(|()| name));
            });
        }
        drop(tx);
        for (index, result) in rx.into_iter().enumerate() {
            let name = result?;
            if !stop() {
                let n = index + 1;
                s.progress(
                    "download",
                    100.0 * n as f64 / FILES.len() as f64,
                    &format!("Verified {name} ({n}/{})", FILES.len()),
                );
            }
        }
        Ok(())
    })?;
    if s.cancelled() {
        return Ok(None);
    }
    stage.seeded = true;
    seed(stage.runner, Some(&stage.dir))?;
    Ok(Some(stage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{current_dir, ok, temp_root, MockRunner};

    #[test]
    fn mirror_retry_verifies_bytes_and_local_directory_is_reset() {
        assert_eq!(FILES.len(), 11);
        let root = temp_root("font-mirror");
        let dir = root.path("/stage");
        std::fs::create_dir(&dir).unwrap();
        let run = MockRunner::new(|tool, args| {
            if tool == Tool::Curl {
                let bytes = if args.last().unwrap().contains("netix") {
                    "valid"
                } else {
                    "bad"
                };
                std::fs::write(current_dir().unwrap().join("font.exe"), bytes).unwrap();
            }
            ok("")
        });
        let stage = Stage {
            dir: dir.clone(),
            runner: run.as_ref(),
            seeded: true,
        };
        download(&stage, "font.exe", &hash::sha256_hex(b"valid"), || false).unwrap();
        assert_eq!(run.lines().len(), 2);
        seed(stage.runner, Some(&stage.dir)).unwrap();
        drop(stage);
        assert!(!dir.exists());
        let inputs = run.stdin.lock().unwrap();
        assert!(inputs[0].contains("msttcorefonts/accepted-mscorefonts-eula boolean true"));
        assert!(inputs[0].contains(dir.to_str().unwrap()));
        assert_eq!(
            inputs[1],
            format!("{PACKAGE} msttcorefonts/dldir string \n")
        );
    }
}
