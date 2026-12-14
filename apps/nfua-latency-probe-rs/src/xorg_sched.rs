//! Where Xorg's `InputThread` runs: CPU, CCD, policy and runqueue wait per wakeup.
//!
//! Read-only and world-readable only: `/proc/<pid>/{comm,cmdline}` to find the X server of our
//! `DISPLAY` (root-owned `environ` is never read), then for each thread `comm`, `stat` (fields
//! parsed after the last `)`, so names with spaces and parentheses are safe), `status` and
//! `schedstat`. The CCD of a CPU is its L3 id (`cache/index3/id`): on a 5950X with SMT off
//! CCD0 = 0–7 and CCD1 = 8–15; a single-L3 CPU shows one domain.
//!
//! Sampled at 1 Hz and only while the System tab is visible.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

/// `DISPLAY` → `:N`.
pub fn display_number(display: &str) -> Option<String> {
    let after = display.rsplit_once(':')?.1;
    let n = after.split('.').next()?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| format!(":{n}"))
}

/// The X server process serving `display` (`:N`).
pub fn find_xorg(proc_root: &Path, display: &str) -> Option<u32> {
    let want = display_number(display)?;
    let mut found = None;
    for e in fs::read_dir(proc_root).ok()?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let comm = fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        if !matches!(comm.trim(), "Xorg" | "X" | "Xvfb" | "Xephyr") {
            continue;
        }
        let cmd = fs::read(e.path().join("cmdline")).unwrap_or_default();
        if cmd.split(|&b| b == 0).any(|a| a == want.as_bytes()) {
            found = Some(found.map_or(pid, |p: u32| p.min(pid)));
        }
    }
    found
}

/// Fields of `/proc/<pid>/task/<tid>/stat` that matter here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatFields {
    pub state: char,
    pub prio: i64,
    pub nice: i64,
    /// Field 39: CPU last run on.
    pub cpu: u32,
    /// Field 40.
    pub rt_priority: u32,
    /// Field 41.
    pub policy: u32,
}

/// Parse a `stat` line; field `N` (1-based) is `rest[N − 3]` after the last `)`.
pub fn parse_stat(text: &str) -> Option<StatFields> {
    let rest = text.get(text.rfind(')')? + 1..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    Some(StatFields {
        state: f.first()?.chars().next()?,
        prio: f.get(15)?.parse().ok()?,
        nice: f.get(16)?.parse().ok()?,
        cpu: f.get(36)?.parse().ok()?,
        rt_priority: f.get(37)?.parse().ok()?,
        policy: f.get(38)?.parse().ok()?,
    })
}

/// `(run_ns, wait_ns, slices)` from `schedstat`.
pub fn parse_schedstat(text: &str) -> Option<(u64, u64, u64)> {
    let mut it = text.split_whitespace().map(|v| v.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// `(Cpus_allowed_list, voluntary, involuntary)` from `status`.
pub fn parse_status(text: &str) -> (String, u64, u64) {
    let mut allowed = String::new();
    let (mut vol, mut invol) = (0, 0);
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        match k {
            "Cpus_allowed_list" => allowed = v.to_string(),
            "voluntary_ctxt_switches" => vol = v.parse().unwrap_or(0),
            "nonvoluntary_ctxt_switches" => invol = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    (allowed, vol, invol)
}

pub fn policy_name(p: u32) -> &'static str {
    match p {
        0 => "SCHED_OTHER",
        1 => "SCHED_FIFO",
        2 => "SCHED_RR",
        3 => "SCHED_BATCH",
        5 => "SCHED_IDLE",
        6 => "SCHED_DEADLINE",
        7 => "SCHED_EXT",
        _ => "SCHED_?",
    }
}

/// CPU → CCD index (L3 domains numbered in order of their lowest CPU).
pub fn ccd_map(sys_root: &Path) -> BTreeMap<u32, u32> {
    let base = sys_root.join("sys/devices/system/cpu");
    let mut l3: BTreeMap<u32, String> = BTreeMap::new();
    if let Ok(rd) = fs::read_dir(&base) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(cpu) = name.strip_prefix("cpu").and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            let id = fs::read_to_string(e.path().join("cache/index3/id"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "0".into());
            l3.insert(cpu, id);
        }
    }
    let mut order: Vec<String> = Vec::new();
    let mut out = BTreeMap::new();
    for (cpu, id) in l3 {
        let idx = order.iter().position(|o| *o == id).unwrap_or_else(|| {
            order.push(id.clone());
            order.len() - 1
        });
        out.insert(cpu, idx as u32);
    }
    out
}

/// One sampled thread.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadRow {
    pub tid: u32,
    pub comm: String,
    pub stat: StatFields,
    pub ccd: Option<u32>,
    pub allowed: String,
    /// Average runqueue wait per wakeup since the last sample (µs).
    pub wait_us_per_wake: Option<f64>,
    /// Context switches per second since the last sample.
    pub ctxsw_per_s: Option<f64>,
    pub ctxsw_total: u64,
}

impl ThreadRow {
    /// `InputThread tid 1234 CPU 3 (CCD0) SCHED_OTHER nice 0 wait 4.1 µs/wake ctxsw 812/s allowed 0-15`.
    pub fn line(&self) -> String {
        self.line_with(["wait", "µs/wake", "allowed"])
    }

    /// [`Self::line`] with its three words (`wait`, `µs/wake`, `allowed`) given, for the window
    /// in another language. Field names of the kernel (`tid`, `CPU`, policy, `ctxsw`) stay.
    pub fn line_with(&self, words: [&str; 3]) -> String {
        self.line_with_ctxsw(words, None)
    }

    /// Like [`Self::line_with`], with an optional localized `ctxsw_unit` (e.g. `"перем./с"` in
    /// Ukrainian so `ctxsw 812/s` renders as `812 перем./с`).
    pub fn line_with_ctxsw(&self, words: [&str; 3], ctxsw_unit: Option<&str>) -> String {
        let [wait_w, per_wake, allowed_w] = words;
        let ccd = self.ccd.map(|c| format!(" (CCD{c})")).unwrap_or_default();
        let wait = self.wait_us_per_wake.map_or("—".to_string(), |w| format!("{w:.1}"));
        let cs = self.ctxsw_per_s.map_or("—".to_string(), |c| format!("{c:.0}"));
        let cs_field = match ctxsw_unit {
            Some(unit) => format!("{cs} {unit}"),
            None => format!("ctxsw {cs}/s"),
        };
        let prio = if self.stat.rt_priority > 0 {
            format!("rtprio {}", self.stat.rt_priority)
        } else {
            format!("nice {}", self.stat.nice)
        };
        format!(
            "{} tid {} CPU {}{} {} {} {wait_w} {} {per_wake} {cs_field} {allowed_w} {}",
            self.comm,
            self.tid,
            self.stat.cpu,
            ccd,
            policy_name(self.stat.policy),
            prio,
            wait,
            self.allowed
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct Prev {
    wait: u64,
    slices: u64,
    ctxsw: u64,
    t_ns: u64,
}

/// Keeps the previous sample for the deltas.
#[derive(Debug, Default)]
pub struct Sampler {
    prev: HashMap<u32, Prev>,
}

impl Sampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sample every thread of `pid` at `t_ns` (monotonic).
    pub fn sample(&mut self, proc_root: &Path, pid: u32, ccds: &BTreeMap<u32, u32>, t_ns: u64) -> Vec<ThreadRow> {
        let task = proc_root.join(pid.to_string()).join("task");
        let Ok(rd) = fs::read_dir(&task) else {
            return Vec::new();
        };
        let mut tids: Vec<u32> = rd.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
        tids.sort_unstable();
        let mut rows = Vec::with_capacity(tids.len());
        let mut next = HashMap::with_capacity(tids.len());
        for tid in tids {
            let dir = task.join(tid.to_string());
            let Some(stat) = fs::read_to_string(dir.join("stat")).ok().as_deref().and_then(parse_stat) else {
                continue;
            };
            let comm = fs::read_to_string(dir.join("comm")).map(|s| s.trim_end_matches('\n').to_string()).unwrap_or_default();
            let (allowed, vol, invol) = parse_status(&fs::read_to_string(dir.join("status")).unwrap_or_default());
            let ss = fs::read_to_string(dir.join("schedstat")).ok().as_deref().and_then(parse_schedstat);
            let ctxsw = vol + invol;
            let mut wait_us = None;
            let mut cs = None;
            if let Some(p) = self.prev.get(&tid) {
                if let Some((_, wait, slices)) = ss {
                    let ds = slices.saturating_sub(p.slices);
                    if ds > 0 {
                        wait_us = Some(wait.saturating_sub(p.wait) as f64 / ds as f64 / 1000.0);
                    }
                }
                let dt = t_ns.saturating_sub(p.t_ns);
                if dt > 0 {
                    cs = Some(ctxsw.saturating_sub(p.ctxsw) as f64 * 1e9 / dt as f64);
                }
            }
            if let Some((_, wait, slices)) = ss {
                next.insert(tid, Prev { wait, slices, ctxsw, t_ns });
            }
            rows.push(ThreadRow {
                tid,
                comm,
                ccd: ccds.get(&stat.cpu).copied(),
                stat,
                allowed,
                wait_us_per_wake: wait_us,
                ctxsw_per_s: cs,
                ctxsw_total: ctxsw,
            });
        }
        self.prev = next;
        rows
    }
}

/// `nfua-sched` public state, if the scheduler runs.
pub fn sched_state(root: &Path) -> Option<String> {
    let t = fs::read_to_string(root.join("run/nfua-sched-pub/state")).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.lines().take(4).collect::<Vec<_>>().join(" · "))
}

/// The `mode=` value of an [`sched_state`] text (`balanced`), for a shared card: the game
/// names and PIDs stay off it. `running` when there is no mode line.
pub fn sched_mode(state: &str) -> String {
    state
        .split(['\n', '·'])
        .find_map(|f| f.trim().strip_prefix("mode="))
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "running".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_card_gets_only_the_scheduler_mode() {
        assert_eq!(sched_mode("mode=balanced · games=1 · names=secret-game · game_pids=4242"), "balanced");
        assert_eq!(sched_mode("mode=esports\ngames=0"), "esports");
        assert_eq!(sched_mode("games=0"), "running");
    }

    fn w(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    fn stat_line(comm: &str, cpu: u32, rt: u32, policy: u32, nice: i32) -> String {
        // pid (comm) state, then fields 4..=52.
        let mut f: Vec<String> = (4..=52).map(|n| n.to_string()).collect();
        f[18 - 4] = "20".into();
        f[19 - 4] = nice.to_string();
        f[39 - 4] = cpu.to_string();
        f[40 - 4] = rt.to_string();
        f[41 - 4] = policy.to_string();
        format!("1234 ({comm}) S {}\n", f.join(" "))
    }

    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!("nfua-probe-xs-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = fs::remove_dir_all(&root);
        let p = root.join("proc");
        w(&p.join("900/comm"), "Xorg\n");
        w(&p.join("900/cmdline"), "/usr/lib/xorg/Xorg\0-core\0:1\0-seat\0seat0\0");
        w(&p.join("901/comm"), "Xorg\n");
        w(&p.join("901/cmdline"), "/usr/lib/xorg/Xorg\0:0\0vt7\0");
        w(&p.join("950/comm"), "bash\n");
        w(&p.join("950/cmdline"), "bash\0:0\0");
        let t = p.join("901/task");
        w(&t.join("901/stat"), &stat_line("Xorg", 5, 0, 0, 0));
        w(&t.join("901/comm"), "Xorg\n");
        w(&t.join("901/status"), "Name:\tXorg\nCpus_allowed_list:\t0-15\nvoluntary_ctxt_switches:\t100\nnonvoluntary_ctxt_switches:\t5\n");
        w(&t.join("901/schedstat"), "1000 2000 10\n");
        // A thread named with spaces and parentheses.
        w(&t.join("902/stat"), &stat_line("Input) (Thread x", 3, 2, 1, 0));
        w(&t.join("902/comm"), "InputThread\n");
        w(&t.join("902/status"), "Cpus_allowed_list:\t0-7\nvoluntary_ctxt_switches:\t800\nnonvoluntary_ctxt_switches:\t12\n");
        w(&t.join("902/schedstat"), "5000 40000 100\n");
        let cpu = root.join("sys/devices/system/cpu");
        for c in 0..16 {
            w(&cpu.join(format!("cpu{c}/cache/index3/id")), if c < 8 { "0\n" } else { "8\n" });
        }
        w(&cpu.join("cpufreq/policy0"), "");
        root
    }

    #[test]
    fn finds_the_server_of_our_display_only() {
        let root = fixture();
        assert_eq!(find_xorg(&root.join("proc"), ":0"), Some(901));
        assert_eq!(find_xorg(&root.join("proc"), ":0.0"), Some(901));
        assert_eq!(find_xorg(&root.join("proc"), "unix:1"), Some(900));
        assert_eq!(find_xorg(&root.join("proc"), ":7"), None);
        assert_eq!(display_number("garbage"), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fields_39_to_41_and_schedstat_deltas() {
        let root = fixture();
        let ccds = ccd_map(&root);
        assert_eq!(ccds.len(), 16);
        assert_eq!(ccds[&3], 0);
        assert_eq!(ccds[&12], 1);
        let mut s = Sampler::new();
        let rows = s.sample(&root.join("proc"), 901, &ccds, 1_000_000_000);
        assert_eq!(rows.len(), 2);
        let it = &rows[1];
        assert_eq!(it.comm, "InputThread");
        assert_eq!((it.stat.cpu, it.stat.rt_priority, it.stat.policy, it.stat.state), (3, 2, 1, 'S'));
        assert_eq!(it.ccd, Some(0));
        assert_eq!(it.wait_us_per_wake, None, "first sample has no delta");
        // One second later: 50 more wakeups that waited 205 µs in total.
        let t = root.join("proc/901/task/902");
        fs::write(t.join("schedstat"), "9000 245000 150\n").unwrap();
        fs::write(t.join("status"), "Cpus_allowed_list:\t0-7\nvoluntary_ctxt_switches:\t1600\nnonvoluntary_ctxt_switches:\t24\n").unwrap();
        let rows = s.sample(&root.join("proc"), 901, &ccds, 2_000_000_000);
        let it = &rows[1];
        assert!((it.wait_us_per_wake.unwrap() - 4.1).abs() < 1e-9);
        assert!((it.ctxsw_per_s.unwrap() - 812.0).abs() < 1e-9);
        assert_eq!(it.line(), "InputThread tid 902 CPU 3 (CCD0) SCHED_FIFO rtprio 2 wait 4.1 µs/wake ctxsw 812/s allowed 0-7");
        assert_eq!(
            it.line_with_ctxsw(["очікування", "мкс/пробудження", "дозволено"], Some("перем./с")),
            "InputThread tid 902 CPU 3 (CCD0) SCHED_FIFO rtprio 2 очікування 4.1 мкс/пробудження 812 перем./с дозволено 0-7"
        );
        assert_eq!(rows[0].line(), "Xorg tid 901 CPU 5 (CCD0) SCHED_OTHER nice 0 wait — µs/wake ctxsw 0/s allowed 0-15");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parsers_reject_garbage() {
        assert!(parse_stat("no paren").is_none());
        assert!(parse_stat("1 (x) S 1 2").is_none());
        assert!(parse_schedstat("1 2").is_none());
        assert_eq!(parse_status(""), (String::new(), 0, 0));
        assert_eq!(policy_name(7), "SCHED_EXT");
        assert_eq!(ccd_map(Path::new("/nonexistent")).len(), 0);
        assert_eq!(sched_state(Path::new("/nonexistent")), None);
    }
}
