//! Online validation, schema v1. Strictly opt-in: nothing here runs unless the user presses
//! `Validate online` (or passes `--validate`), and nothing runs in the background afterwards.
//!
//! ```text
//! POST {base}/api/probe/nonce   {"schema_version":1,"client_version":"…"}
//!                            →  {"nonce":"…","expires_in":120}
//! POST {base}/api/probe/submit  <Payload>
//!                            →  {"id":"7k9m2x4p","url":"https://nfuaos.org/probe/v/7k9m2x4p"}
//! ```
//!
//! The transport is the platform's (rustls on Linux, WinHTTP on Windows); [`run`] only builds
//! the bodies and checks the answers.
//!
//! The submission origin is pinned to `https://nfuaos.org`. The only other base a client accepts
//! is a **loopback** `http://127.0.0.1:<port>` / `http://localhost:<port>` / `http://[::1]:<port>`
//! given explicitly on the command line ([`TEST_API_BASE_FLAG`]) for the mock-server tests: no
//! environment variable can send a run, or open a browser, anywhere else.

use serde::Serialize;

use crate::privacy::{sanitize_handle, Scrubber};
use crate::summary::{ClockSource, FrameSummary, InputNumbers, ProbeSummary};

pub const SCHEMA_VERSION: u32 = 1;
pub const CLIENT_VERSION: &str = "nfua-latency-probe 1.1";
pub const DEFAULT_API_BASE: &str = "https://nfuaos.org";
/// `--test-api-base http://127.0.0.1:PORT`: the mock server of the tests (loopback only).
pub const TEST_API_BASE_FLAG: &str = "--test-api-base";
/// Sustained motion a run needs before it can be validated.
pub const MIN_DURATION_S: f64 = 5.0;
/// Longest run duration the server accepts (seconds).
pub const MAX_DURATION_S: f64 = 600.0;
/// Reports a run needs before it can be validated: a short burst says little about a mouse and
/// is easy to fake, 20 000 real reports are 20 s at 1 kHz or 2.5 s at 8 kHz.
pub const MIN_PACKETS: u64 = 20_000;
/// Minimum packet share of `duration_s * polling_tier_hz` accepted by the server.
pub const MIN_PACKET_RATE_SHARE: f64 = 0.25;
/// nfuaos.org needs at least this share of the reports as measured intervals: a run whose
/// reports mostly arrived in batches has no per-report timing to publish.
pub const MIN_INTERVAL_SHARE: f64 = 0.45;

/// The production API base: always nfuaos.org.
pub fn api_base() -> String {
    DEFAULT_API_BASE.to_string()
}

/// A loopback `http://` base for the mock-server tests, or `None` for anything else.
pub fn test_api_base(v: &str) -> Option<String> {
    let v = v.trim().trim_end_matches('/');
    let rest = v.strip_prefix("http://")?;
    let host_port = rest.split_once('/').map_or(rest, |(h, _)| h);
    if host_port.len() != rest.len() || v.contains(char::is_whitespace) || v.contains('@') {
        return None;
    }
    let (host, port) = host_port.rsplit_once(':')?;
    let port_ok = !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u32>().is_ok_and(|p| (1..=65535).contains(&p));
    (port_ok && matches!(host, "127.0.0.1" | "localhost" | "[::1]")).then(|| v.to_string())
}

/// The API base of a command line: the loopback base after [`TEST_API_BASE_FLAG`] (`Err` when it
/// is not one), else nfuaos.org.
pub fn api_base_from_args(args: &[String]) -> Result<String, String> {
    match args.iter().position(|a| a == TEST_API_BASE_FLAG) {
        None => Ok(api_base()),
        Some(i) => args
            .get(i + 1)
            .and_then(|v| test_api_base(v))
            .ok_or_else(|| format!("{TEST_API_BASE_FLAG} takes a loopback http://127.0.0.1:PORT URL")),
    }
}

/// A permalink a client may hand to the browser: exactly `https://nfuaos.org/probe/v/<id>`, or
/// the same path on a loopback test base.
pub fn openable_permalink(url: &str) -> bool {
    let id = if let Some(id) = url.strip_prefix("https://nfuaos.org/probe/v/") {
        id
    } else {
        match url.split_once("/probe/v/") {
            Some((base, id)) if test_api_base(base).as_deref() == Some(base) => id,
            _ => return false,
        }
    };
    valid_id(id)
}

/// Why a run cannot be validated yet.
#[derive(Debug, Clone, PartialEq)]
pub struct NotReady {
    pub duration_s: f64,
    pub packets: u64,
    /// A recorded stream or sample numbers, not a live mouse.
    pub replay: bool,
    /// Mean reports per wakeup, when too few reports came with an interval of their own.
    pub batched: Option<f64>,
    /// Submitted duration exceeds [`MAX_DURATION_S`] (600 s).
    pub too_long: bool,
    /// Packets and submitted duration do not fit the polling tier's delivery band.
    pub rate_mismatch: bool,
}

impl NotReady {
    /// `Move mouse for 5 s to validate (2.1 / 5.0 s)` or
    /// `Need 20,000 packets to validate (12,400 / 20,000)`, in English or Ukrainian.
    pub fn message(&self, lang: &str) -> String {
        let uk = crate::strings::is_uk(lang);
        if self.replay {
            return if uk { "Записи та зразки не можна підтвердити онлайн".into() } else { "Recordings and sample runs cannot be validated online".into() };
        }
        if self.duration_s < MIN_DURATION_S {
            if uk {
                format!("Рухайте мишею 5 с для підтвердження ({} / {} с)", crate::strings::fmt_dec("uk", self.duration_s, 1), crate::strings::fmt_dec("uk", MIN_DURATION_S, 1))
            } else {
                format!("Move mouse for 5 s to validate ({:.1} / {MIN_DURATION_S:.1} s)", self.duration_s)
            }
        } else if self.packets < MIN_PACKETS {
            let need = crate::card::fmt_count(MIN_PACKETS, lang);
            let have = crate::card::fmt_count(self.packets, lang);
            if uk {
                format!("Потрібно {need} пакетів для підтвердження ({have} / {need})")
            } else {
                format!("Need {need} packets to validate ({have} / {need})")
            }
        } else if let Some(epw) = self.batched {
            if uk {
                format!("Звіти надходять пачками ({:.2} за пробудження): замало інтервалів для підтвердження", epw).replace('.', ",")
            } else {
                format!("Reports arrive in batches ({epw:.2} per wakeup): too few intervals to validate")
            }
        } else if self.too_long {
            if uk {
                "Сеанс перевищує 600 с: натисніть Скинути або 20 с Бенчмарк".into()
            } else {
                "Run exceeds 600 s limit: press Reset or start a 20s Benchmark".into()
            }
        } else {
            if uk {
                "Запустіть 20 с Бенчмарк або Скинути (пакетів більше за безперервний рух)".into()
            } else {
                "Start a 20s Benchmark or Reset to validate (live packets exceed sustained time)".into()
            }
        }
    }
}

/// The readiness line next to `Validate online` once [`gate`] passes.
pub fn ready_message(lang: &str) -> &'static str {
    if crate::strings::is_uk(lang) {
        "Готово до підтвердження онлайн"
    } else {
        "Ready to validate online"
    }
}

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message("en"))
    }
}

/// `duration_s ≥ 5`, `packets ≥ 20 000` and enough measured intervals, of a live run.
pub fn can_validate(s: &ProbeSummary) -> Result<(), NotReady> {
    gate(s, DEFAULT_API_BASE)
}

/// [`can_validate`] for `base`: a recorded stream or sample numbers are never submitted to
/// nfuaos.org, only to a test server.
pub fn gate(s: &ProbeSummary, base: &str) -> Result<(), NotReady> {
    readiness(&s.input, s.replay || s.demo, base)
}

/// [`gate`] on a run's numbers, for a window's live readiness line.
pub fn readiness(n: &InputNumbers, replay: bool, base: &str) -> Result<(), NotReady> {
    let d = n.sustained_s;
    let submit_d = round(n.duration_s(), 1);
    let replay_ok = !replay || base != DEFAULT_API_BASE;
    let intervals: u64 = n.histogram.iter().map(|&v| u64::from(v)).sum();
    let enough_intervals = intervals as f64 >= (n.packets as f64 * MIN_INTERVAL_SHARE).floor();
    let too_long = submit_d.is_finite() && submit_d > MAX_DURATION_S;
    let duration_ok = d.is_finite() && d >= MIN_DURATION_S && submit_d.is_finite() && (MIN_DURATION_S..=MAX_DURATION_S).contains(&submit_d);
    let rate_ok = match n.polling_tier_hz {
        Some(tier) if tier > 0 => {
            let max_packets = submit_d * f64::from(tier) * 1.1 + 1000.0;
            let min_packets = submit_d * f64::from(tier) * MIN_PACKET_RATE_SHARE;
            let pkts = n.packets as f64;
            pkts <= max_packets && pkts >= min_packets
        }
        _ => false,
    };
    if duration_ok && n.packets >= MIN_PACKETS && replay_ok && enough_intervals && rate_ok {
        Ok(())
    } else {
        Err(NotReady {
            duration_s: if d.is_finite() { d } else { 0.0 },
            packets: n.packets,
            replay: !replay_ok,
            batched: (!enough_intervals).then(|| n.events_per_wakeup.unwrap_or(0.0)),
            too_long,
            rate_mismatch: !rate_ok,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FramesPayload {
    pub refresh_hz: f64,
    pub measured_hz: f64,
    pub frame_count: u64,
    pub dropped_frames: u64,
    pub p99_frametime_ms: Option<f64>,
    pub sync_mode: String,
}

/// The v1 submit body, field for field.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Payload {
    pub schema_version: u32,
    pub nonce: String,
    pub client_version: String,
    pub handle: String,
    pub platform: String,
    pub os_name: String,
    pub kernel: String,
    pub display_stack: Option<String>,
    pub display_label: Option<String>,
    pub clock_source: String,
    pub cpu: String,
    pub gpu: String,
    pub mouse: String,
    pub scheduler: String,
    pub timer_res_us: Option<f64>,
    pub polling_hz: u32,
    pub polling_tier_hz: Option<u32>,
    pub duration_s: f64,
    pub packets: u64,
    pub missing_packets: u64,
    pub overflow_packets: u64,
    pub stability_pct: Option<f64>,
    pub jitter_sigma_us: Option<f64>,
    pub p50_us: Option<f64>,
    pub p99_us: Option<f64>,
    pub p999_us: Option<f64>,
    pub delivery_p50_us: Option<f64>,
    pub delivery_p99_us: Option<f64>,
    pub delivery_p999_us: Option<f64>,
    pub events_per_wakeup: Option<f64>,
    pub frames: Option<FramesPayload>,
    pub histogram: Vec<u32>,
    pub wakeup_bins: Vec<u64>,
}

fn round(v: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    (v * m).round() / m
}

fn frames_payload(f: &FrameSummary) -> Option<FramesPayload> {
    if f.frame_count < 100
        || f.dropped_frames > f.frame_count
        || !f.refresh_hz.is_finite()
        || !(24.0..=1000.0).contains(&f.refresh_hz)
        || !f.measured_hz.is_finite()
        || !(1.0..=2000.0).contains(&f.measured_hz)
        || f.measured_hz < f.refresh_hz * 0.25
        || f.measured_hz > f.refresh_hz * 2.0 + 10.0
    {
        return None;
    }
    let p99 = f.p99_frametime_ms.filter(|v| v.is_finite() && *v > 0.0 && *v <= 1000.0)?;
    Some(FramesPayload {
        refresh_hz: round(f.refresh_hz, 3),
        measured_hz: round(f.measured_hz, 3),
        frame_count: f.frame_count,
        dropped_frames: f.dropped_frames,
        p99_frametime_ms: Some(round(p99, 3)),
        sync_mode: f.sync_mode.clone(),
    })
}

fn required_text(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() { "Unknown".to_string() } else { t.to_string() }
}

impl Payload {
    /// The submit body for `summary` (scrubbed again here, whatever the caller did).
    pub fn build(summary: &ProbeSummary, nonce: &str, handle: &str, scrub: &Scrubber) -> Self {
        let mut s = summary.clone();
        scrub.scrub_summary(&mut s);
        let i = &s.input;
        let us = |v: Option<u64>| v.map(|v| v as f64);
        // Delivery latency pairs kernel stamps with X11 delivery: nothing else measures it.
        let delivery = (s.clock_source == ClockSource::KernelEvdevUs
            && s.display_stack.is_some_and(|d| d.key().starts_with("x11_"))
            && i.delivery_p50_us.is_some_and(|v| v >= 1)
            && i.delivery_p99_us.is_some()
            && i.delivery_p999_us.is_some())
        .then_some(());
        Payload {
            schema_version: SCHEMA_VERSION,
            nonce: nonce.to_string(),
            client_version: CLIENT_VERSION.to_string(),
            handle: sanitize_handle(&Some(scrub.scrub(handle)).filter(|h| !h.contains(crate::privacy::MASK)).unwrap_or_default()),
            platform: s.platform.key().to_string(),
            os_name: required_text(&s.os_name),
            kernel: required_text(&s.kernel),
            display_stack: s.display_stack.map(|d| d.key().to_string()),
            display_label: s.display_stack.map(|d| d.label().to_string()),
            clock_source: s.clock_source.key().to_string(),
            cpu: required_text(&s.cpu),
            gpu: required_text(&s.gpu),
            mouse: required_text(&s.mouse),
            scheduler: s.scheduler.clone(),
            timer_res_us: s.timer_res_us.map(|v| round(v, 3)),
            polling_hz: i.polling_hz.max(0.0).round() as u32,
            polling_tier_hz: i.polling_tier_hz,
            duration_s: round(s.duration_s(), 1),
            packets: i.packets,
            missing_packets: i.missing,
            overflow_packets: i.overflow,
            stability_pct: i.stability.map(|v| round(v * 100.0, 2)),
            jitter_sigma_us: i.jitter_sigma_us.map(|v| round(v, 1)),
            p50_us: us(i.p50_us),
            p99_us: us(i.p99_us),
            p999_us: us(i.p999_us),
            delivery_p50_us: delivery.and(us(i.delivery_p50_us)),
            delivery_p99_us: delivery.and(us(i.delivery_p99_us)),
            delivery_p999_us: delivery.and(us(i.delivery_p999_us)),
            events_per_wakeup: Some(i.events_per_wakeup.filter(|v| v.is_finite()).map_or(1.0, |v| round(v.clamp(1.0, 128.0), 2))),
            frames: s.frames.as_ref().and_then(frames_payload),
            histogram: i.histogram.clone(),
            wakeup_bins: i.wakeup_bins.to_vec(),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// One HTTP answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

/// A platform's HTTPS client: `POST url` with a JSON body.
pub trait Transport {
    fn post_json(&mut self, url: &str, body: &str) -> Result<Reply, String>;
}

/// A validated run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validated {
    pub id: String,
    /// The permalink, always under `{base}/probe/v/` or `https://nfuaos.org/probe/v/`.
    pub url: String,
}

impl Validated {
    /// `nfuaos.org/probe/v/<id>` (the URL without its scheme) for cards and status lines.
    pub fn short_url(&self) -> String {
        self.url.split_once("://").map_or(self.url.clone(), |(_, rest)| rest.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ValidateError {
    NotReady(NotReady),
    /// No connection, TLS failure, timeout.
    Network(String),
    /// The server said no (status and its short reason).
    Rejected(u16, String),
    /// The server's answer is not the v1 contract.
    BadReply(String),
}

impl ValidateError {
    /// The reason in `lang`; status codes and the server's own words stay as they are.
    pub fn summary(&self, lang: &str) -> String {
        match self {
            ValidateError::NotReady(n) => n.message(lang),
            other => crate::strings::error_summary(lang, &other.to_string()),
        }
    }
}

impl std::fmt::Display for ValidateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ValidateError::NotReady(n) => write!(f, "{n}"),
            ValidateError::Network(e) => write!(f, "network: {e}"),
            ValidateError::Rejected(code, why) if why.is_empty() => write!(f, "server refused ({code})"),
            ValidateError::Rejected(code, why) => write!(f, "server refused ({code}): {why}"),
            ValidateError::BadReply(e) => write!(f, "unexpected server reply: {e}"),
        }
    }
}

/// `[a-z0-9]{4,32}`.
pub fn valid_id(id: &str) -> bool {
    (4..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// A short, printable reason out of an error body (`{"error":"…"}` or plain text).
fn reason(body: &str) -> String {
    let text = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| body.to_string());
    text.chars().filter(|c| !c.is_control()).take(120).collect::<String>().trim().to_string()
}

fn ok_json(reply: Reply) -> Result<serde_json::Value, ValidateError> {
    if !(200..300).contains(&reply.status) {
        return Err(ValidateError::Rejected(reply.status, reason(&reply.body)));
    }
    serde_json::from_str(&reply.body).map_err(|e| ValidateError::BadReply(e.to_string()))
}

/// Parse the nonce answer.
pub fn parse_nonce(body: &serde_json::Value) -> Result<String, ValidateError> {
    let nonce = body.get("nonce").and_then(|v| v.as_str()).unwrap_or_default();
    if nonce.is_empty() || nonce.len() > 256 || !nonce.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ValidateError::BadReply("no nonce".into()));
    }
    Ok(nonce.to_string())
}

/// Parse the submit answer; the URL is only trusted under the base or nfuaos.org.
pub fn parse_submit(body: &serde_json::Value, base: &str) -> Result<Validated, ValidateError> {
    let id = body.get("id").and_then(|v| v.as_str()).unwrap_or_default();
    if !valid_id(id) {
        return Err(ValidateError::BadReply("no id".into()));
    }
    let ours = format!("{base}/probe/v/{id}");
    let official = format!("{DEFAULT_API_BASE}/probe/v/{id}");
    let url = match body.get("url").and_then(|v| v.as_str()) {
        Some(u) if u == ours || u == official => u.to_string(),
        _ => ours,
    };
    Ok(Validated { id: id.to_string(), url })
}

/// The whole flow: gate → nonce → submit → permalink.
pub fn run(t: &mut dyn Transport, base: &str, summary: &ProbeSummary, handle: &str, scrub: &Scrubber) -> Result<Validated, ValidateError> {
    gate(summary, base).map_err(ValidateError::NotReady)?;
    let hello = serde_json::json!({ "schema_version": SCHEMA_VERSION, "client_version": CLIENT_VERSION }).to_string();
    let reply = t.post_json(&format!("{base}/api/probe/nonce"), &hello).map_err(ValidateError::Network)?;
    let nonce = parse_nonce(&ok_json(reply)?)?;
    let body = Payload::build(summary, &nonce, handle, scrub).to_json();
    let reply = t.post_json(&format!("{base}/api/probe/submit"), &body).map_err(ValidateError::Network)?;
    parse_submit(&ok_json(reply)?, base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::{ClockSource, DisplayStackKind, Platform};

    /// The demo numbers as if they were a live run.
    fn ready_summary() -> ProbeSummary {
        let mut s = crate::demo::summary(Platform::Linux);
        s.demo = false;
        s
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_origin_is_pinned_and_only_a_loopback_test_base_is_accepted() {
        assert_eq!(api_base(), "https://nfuaos.org");
        assert_eq!(api_base_from_args(&args(&["nfua-latency-probe"])).unwrap(), "https://nfuaos.org");
        assert_eq!(api_base_from_args(&args(&["x", "--test-api-base", "http://127.0.0.1:8080/"])).unwrap(), "http://127.0.0.1:8080");
        assert_eq!(test_api_base("http://localhost:9"), Some("http://localhost:9".into()));
        assert_eq!(test_api_base("http://[::1]:65535"), Some("http://[::1]:65535".into()));
        for bad in [
            "https://evil.example",
            "http://evil.example:80",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:80/x",
            "http://user@127.0.0.1:80",
            "http://127.0.0.1.evil.example:80",
            "file:///etc/passwd",
            "http://127.0.0.1:8 0",
        ] {
            assert_eq!(test_api_base(bad), None, "{bad}");
        }
        assert!(api_base_from_args(&args(&["x", "--test-api-base", "https://evil.example"])).is_err());
        assert!(api_base_from_args(&args(&["x", "--test-api-base"])).is_err());
    }

    #[test]
    fn only_official_permalinks_are_opened() {
        assert!(openable_permalink("https://nfuaos.org/probe/v/7k9m2x4p"));
        assert!(openable_permalink("http://127.0.0.1:8080/probe/v/7k9m2x4p"));
        for bad in [
            "http://nfuaos.org/probe/v/7k9m2x4p",
            "https://nfuaos.org.evil.example/probe/v/7k9m2x4p",
            "https://evil.example/probe/v/7k9m2x4p",
            "https://nfuaos.org/probe/v/../../x",
            "https://nfuaos.org/probe/v/ABCD",
            "https://nfuaos.org/probe/v/7k9m2x4p?x=1",
            "file:///probe/v/7k9m2x4p",
            "--help",
            "",
        ] {
            assert!(!openable_permalink(bad), "{bad}");
        }
    }

    #[test]
    fn the_gate_needs_five_seconds_and_twenty_thousand_packets() {
        let mut s = ready_summary();
        assert!(s.input.packets >= MIN_PACKETS);
        assert!(can_validate(&s).is_ok());
        s.input.sustained_s = 2.14;
        let e = can_validate(&s).unwrap_err();
        assert_eq!(e.message("en"), "Move mouse for 5 s to validate (2.1 / 5.0 s)");
        assert_eq!(e.message("uk"), "Рухайте мишею 5 с для підтвердження (2,1 / 5,0 с)");
        // Five seconds are not enough on their own: 12 400 reports of a 1 kHz mouse.
        s.input.sustained_s = 12.4;
        s.input.packets = 12_400;
        let e = can_validate(&s).unwrap_err();
        assert_eq!(e.message("en"), "Need 20,000 packets to validate (12,400 / 20,000)");
        assert_eq!(e.message("uk"), "Потрібно 20\u{a0}000 пакетів для підтвердження (12\u{a0}400 / 20\u{a0}000)");
        s.input.packets = 19_999;
        assert!(can_validate(&s).unwrap_err().message("en").contains("(19,999 / 20,000)"));
        s.input.packets = 20_000;
        assert!(can_validate(&s).is_ok(), "exactly 20 000 is enough");
        // 20 000 reports in under five seconds (an 8 kHz mouse) still wait for the time.
        s.input.packets = 40_000;
        s.input.sustained_s = 4.9;
        assert!(can_validate(&s).unwrap_err().message("en").starts_with("Move mouse for 5 s"));
        assert_eq!(ready_message("en"), "Ready to validate online");
        assert_eq!(ready_message("uk_UA.UTF-8"), "Готово до підтвердження онлайн");
        // A replayed file is not a live run.
        let mut r = ready_summary();
        r.replay = true;
        assert!(can_validate(&r).is_err());
        assert!(gate(&r, "http://127.0.0.1:9").is_ok(), "a test server may take a replay");
        assert_eq!(can_validate(&r).unwrap_err().message("en"), "Recordings and sample runs cannot be validated online");
        // Nor are the sample numbers of `--card-demo`.
        let demo = crate::demo::summary(Platform::Windows);
        assert_eq!(can_validate(&demo).unwrap_err().message("en"), "Recordings and sample runs cannot be validated online");
    }

    #[test]
    fn a_run_whose_reports_mostly_came_in_batches_is_not_submitted() {
        let mut s = ready_summary();
        // 25 000 reports over 25 s in batches of 4: 6 250 wakeup intervals, a quarter of the reports.
        s.input.run_s = Some(25.0);
        s.input.packets = 25_000;
        s.input.events_per_wakeup = Some(4.0);
        s.input.histogram = vec![0; crate::hist::COMPACT_BINS];
        s.input.histogram[63] = 6_250;
        let e = can_validate(&s).unwrap_err();
        assert_eq!(e.batched, Some(4.0));
        assert_eq!(e.message("en"), "Reports arrive in batches (4.00 per wakeup): too few intervals to validate");
        assert_eq!(e.message("uk"), "Звіти надходять пачками (4,00 за пробудження): замало інтервалів для підтвердження");
        // 45 % of the reports with an interval of their own is enough.
        s.input.histogram[63] = 11_250;
        assert!(can_validate(&s).is_ok());
    }

    #[test]
    fn live_duration_and_packet_rate_bounds_match_server() {
        // B04: slow motion + short burst -> packets=21000 > 6.0 * 1000 * 1.1 + 1000 = 7600.
        let mut s = ready_summary();
        s.input.run_s = None;
        s.input.sustained_s = 6.0;
        s.input.packets = 21_000;
        s.input.polling_tier_hz = Some(1000);
        let err = can_validate(&s).unwrap_err();
        assert!(err.rate_mismatch);
        assert!(err.message("en").contains("20s Benchmark"));
        assert!(err.message("uk").contains("Бенчмарк"));
        // Duration > 600 s is rejected before submit.
        s.input.sustained_s = 601.0;
        s.input.packets = 300_000;
        s.input.histogram[16] = 300_000;
        let err = can_validate(&s).unwrap_err();
        assert!(err.too_long);
        assert!(err.message("en").contains("600 s"));
        assert!(err.message("uk").contains("600 с"));
        // Valid 20 s live run passes.
        s.input.sustained_s = 20.0;
        s.input.packets = 20_500;
        s.input.histogram[16] = 20_500;
        assert!(can_validate(&s).is_ok());
    }

    #[test]
    fn payload_filters_invalid_frames_and_fills_required_fallbacks() {
        // B10: short/invalid frame proofs are omitted instead of causing HTTP 400.
        let mut s = ready_summary();
        s.os_name = " ".into();
        s.kernel = String::new();
        s.cpu = String::new();
        s.gpu = String::new();
        s.mouse = String::new();
        s.input.events_per_wakeup = None;
        s.frames = Some(FrameSummary {
            refresh_hz: 144.0,
            measured_hz: 144.0,
            frame_count: 42, // < 100
            dropped_frames: 1,
            p99_frametime_ms: Some(7.0),
            sync_mode: "XPresent · FLIP".into(),
        });
        let p = Payload::build(&s, "n", "", &Scrubber::default());
        assert!(p.frames.is_none(), "frame_count < 100 omitted");
        assert_eq!(p.os_name, "Unknown");
        assert_eq!(p.kernel, "Unknown");
        assert_eq!(p.cpu, "Unknown");
        assert_eq!(p.gpu, "Unknown");
        assert_eq!(p.mouse, "Unknown");
        assert_eq!(p.events_per_wakeup, Some(1.0));
        // Also omit when refresh_hz == 0, dropped > frame_count, or p99 is None/0.
        for bad in [
            FrameSummary { refresh_hz: 0.0, measured_hz: 60.0, frame_count: 500, dropped_frames: 0, p99_frametime_ms: Some(16.6), sync_mode: "GLX · SWAP".into() },
            FrameSummary { refresh_hz: 144.0, measured_hz: 144.0, frame_count: 200, dropped_frames: 201, p99_frametime_ms: Some(7.0), sync_mode: "GLX · SWAP".into() },
            FrameSummary { refresh_hz: 144.0, measured_hz: 144.0, frame_count: 200, dropped_frames: 0, p99_frametime_ms: None, sync_mode: "GLX · SWAP".into() },
            FrameSummary { refresh_hz: 144.0, measured_hz: 144.0, frame_count: 200, dropped_frames: 0, p99_frametime_ms: Some(0.0), sync_mode: "GLX · SWAP".into() },
        ] {
            s.frames = Some(bad);
            assert!(Payload::build(&s, "n", "", &Scrubber::default()).frames.is_none());
        }
        // Events per wakeup clamps cleanly into 1..=128.
        s.input.events_per_wakeup = Some(0.5);
        assert_eq!(Payload::build(&s, "n", "", &Scrubber::default()).events_per_wakeup, Some(1.0));
        s.input.events_per_wakeup = Some(256.0);
        assert_eq!(Payload::build(&s, "n", "", &Scrubber::default()).events_per_wakeup, Some(128.0));
    }

    #[test]
    fn the_payload_is_the_v1_schema_field_for_field() {
        // The accel state is local: nfuaos.org refuses any key it does not know.
        let mut sum = ready_summary();
        sum.mouse_accel = Some(crate::accel::MouseAccelState::from_libinput(Some(&[1, 0][..]), None));
        let p = Payload::build(&sum, "n0nce", "", &Scrubber::default());
        assert!(!p.to_json().contains("accel") && !p.to_json().contains("Adaptive"));
        let v: serde_json::Value = serde_json::from_str(&p.to_json()).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        let want = [
            "schema_version", "nonce", "client_version", "handle", "platform", "os_name", "kernel", "display_stack", "display_label",
            "clock_source", "cpu", "gpu", "mouse", "scheduler", "timer_res_us", "polling_hz", "polling_tier_hz", "duration_s",
            "packets", "missing_packets", "overflow_packets", "stability_pct", "jitter_sigma_us", "p50_us", "p99_us", "p999_us",
            "delivery_p50_us", "delivery_p99_us", "delivery_p999_us", "events_per_wakeup", "frames", "histogram", "wakeup_bins",
        ];
        let mut sorted_keys = keys.clone();
        sorted_keys.sort_unstable();
        let mut sorted_want = want.to_vec();
        sorted_want.sort_unstable();
        assert_eq!(sorted_keys, sorted_want);
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["client_version"], "nfua-latency-probe 1.1");
        assert_eq!(v["handle"], "Anonymous");
        assert_eq!(v["platform"], "linux");
        assert_eq!(v["display_stack"], "x11_uncomposited");
        assert_eq!(v["display_label"], "X11 · Uncomposited Direct");
        assert_eq!(v["clock_source"], "kernel_evdev_us");
        assert_eq!(v["polling_hz"], 1000);
        assert_eq!(v["duration_s"], 20.0, "the benchmark's elapsed time, not the sustained motion");
        assert_eq!(v["delivery_p50_us"], 18.0);
        assert_eq!(v["stability_pct"], 99.56);
        assert_eq!(v["jitter_sigma_us"], 109.4);
        assert_eq!(v["p999_us"], 2999.0);
        assert_eq!(v["frames"]["sync_mode"], "XPresent · FLIP");
        assert_eq!(v["frames"]["p99_frametime_ms"], 6.944);
        let mut frame_keys: Vec<&str> = v["frames"].as_object().unwrap().keys().map(String::as_str).collect();
        frame_keys.sort_unstable();
        assert_eq!(frame_keys, ["dropped_frames", "frame_count", "measured_hz", "p99_frametime_ms", "refresh_hz", "sync_mode"]);
        assert_eq!(v["histogram"].as_array().unwrap().len(), 64);
        assert_eq!(v["wakeup_bins"].as_array().unwrap().len(), 8);
        let mut win = ready_summary();
        win.platform = Platform::Windows;
        win.clock_source = ClockSource::Win32RawInputQpcUs;
        win.display_stack = Some(DisplayStackKind::WindowsDwm);
        win.input.delivery_p50_us = None;
        win.frames = None;
        let w: serde_json::Value = serde_json::from_str(&Payload::build(&win, "n", "Козак", &Scrubber::default()).to_json()).unwrap();
        assert_eq!((w["platform"].as_str(), w["clock_source"].as_str(), w["display_stack"].as_str()), (Some("windows"), Some("win32_rawinput_qpc_us"), Some("windows_dwm")));
        assert!(w["delivery_p50_us"].is_null() && w["frames"].is_null());
        assert_eq!(w["handle"], "Козак");
        // A live run without a finished benchmark submits its sustained motion time.
        let mut live = ready_summary();
        live.input.run_s = None;
        live.input.sustained_s = 18.94;
        assert_eq!(Payload::build(&live, "n", "", &Scrubber::default()).duration_s, 18.9);
    }

    #[test]
    fn delivery_latency_is_only_sent_for_kernel_stamps_on_x11() {
        let sent = |s: &ProbeSummary| {
            let p = Payload::build(s, "n", "", &Scrubber::default());
            let all = [p.delivery_p50_us, p.delivery_p99_us, p.delivery_p999_us];
            assert!(all.iter().all(Option::is_some) || all.iter().all(Option::is_none), "all three or none");
            p.delivery_p50_us.is_some()
        };
        let base = ready_summary();
        assert!(sent(&base));
        let mut s = base.clone();
        s.display_stack = Some(crate::summary::DisplayStackKind::X11Composited);
        assert!(sent(&s));
        s.display_stack = Some(crate::summary::DisplayStackKind::WaylandComposited);
        assert!(!sent(&s), "XWayland delivery is not X11 delivery");
        let mut s = base.clone();
        s.clock_source = ClockSource::Xinput2Us;
        assert!(!sent(&s));
        let mut s = base.clone();
        s.input.delivery_p50_us = Some(0);
        assert!(!sent(&s), "0 µs is not a delivery");
        let mut s = base.clone();
        s.input.delivery_p999_us = None;
        assert!(!sent(&s));
        let mut s = base;
        s.display_stack = None;
        assert!(!sent(&s));
        // The key is still there (null): 33 keys, always.
        let v: serde_json::Value = serde_json::from_str(&Payload::build(&s, "n", "", &Scrubber::default()).to_json()).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 33);
        assert!(v["delivery_p50_us"].is_null());
    }

    #[test]
    fn the_payload_is_scrubbed_even_if_the_caller_forgot() {
        let mut s = ready_summary();
        s.mouse = "dave-pc's Pulsar X2 /dev/input/event3".into();
        s.scheduler = "nfua-sched · dave".into();
        let p = Payload::build(&s, "n", "dave", &Scrubber::new(["dave-pc".to_string(), "dave".to_string()]));
        let j = p.to_json();
        assert!(!j.contains("dave") && !j.contains("/dev/input"), "{j}");
        assert_eq!(p.handle, "Anonymous", "a handle that is the user name is no handle");
        assert_eq!(p.mouse, "(redacted)'s Pulsar X2 (redacted)");
    }

    struct Fake(Vec<Reply>, Vec<(String, String)>);
    impl Transport for Fake {
        fn post_json(&mut self, url: &str, body: &str) -> Result<Reply, String> {
            self.1.push((url.to_string(), body.to_string()));
            if self.0.is_empty() {
                Err("offline".into())
            } else {
                Ok(self.0.remove(0))
            }
        }
    }

    #[test]
    fn the_flow_checks_every_answer() {
        let ok = |b: &str| Reply { status: 200, body: b.into() };
        let scrub = Scrubber::default();
        let base = "https://nfuaos.org";
        let mut t = Fake(vec![ok(r#"{"nonce":"abc","expires_in":120}"#), ok(r#"{"id":"7k9m2x4p","url":"https://nfuaos.org/probe/v/7k9m2x4p"}"#)], vec![]);
        let v = run(&mut t, base, &ready_summary(), "", &scrub).unwrap();
        assert_eq!(v, Validated { id: "7k9m2x4p".into(), url: "https://nfuaos.org/probe/v/7k9m2x4p".into() });
        assert_eq!(v.short_url(), "nfuaos.org/probe/v/7k9m2x4p");
        assert_eq!(t.1[0].0, "https://nfuaos.org/api/probe/nonce");
        assert_eq!(t.1[1].0, "https://nfuaos.org/api/probe/submit");
        assert!(t.1[1].1.contains("\"nonce\":\"abc\""));
        // A URL somewhere else is replaced by our own permalink.
        let mut t = Fake(vec![ok(r#"{"nonce":"abc"}"#), ok(r#"{"id":"abcd1234","url":"https://evil.example/x"}"#)], vec![]);
        assert_eq!(run(&mut t, base, &ready_summary(), "", &scrub).unwrap().url, "https://nfuaos.org/probe/v/abcd1234");
        // Bad ids, refusals, garbage and no network.
        let mut t = Fake(vec![ok(r#"{"nonce":"abc"}"#), ok(r#"{"id":"../../x"}"#)], vec![]);
        assert!(matches!(run(&mut t, base, &ready_summary(), "", &scrub), Err(ValidateError::BadReply(_))));
        let mut t = Fake(vec![Reply { status: 429, body: r#"{"error":"slow down"}"#.into() }], vec![]);
        assert_eq!(run(&mut t, base, &ready_summary(), "", &scrub), Err(ValidateError::Rejected(429, "slow down".into())));
        let mut t = Fake(vec![ok("<html>")], vec![]);
        assert!(matches!(run(&mut t, base, &ready_summary(), "", &scrub), Err(ValidateError::BadReply(_))));
        let mut t = Fake(vec![], vec![]);
        assert_eq!(run(&mut t, base, &ready_summary(), "", &scrub), Err(ValidateError::Network("offline".into())));
        // Not ready: no request at all, also for a test server.
        for packets in [10, 19_999] {
            let mut s = ready_summary();
            s.input.packets = packets;
            for base in [base, "http://127.0.0.1:9"] {
                let mut t = Fake(vec![], vec![]);
                assert!(matches!(run(&mut t, base, &s, "", &scrub), Err(ValidateError::NotReady(_))));
                assert!(t.1.is_empty(), "nothing is sent before the gate passes");
            }
        }
        assert!(valid_id("7k9m2x4p") && !valid_id("ABC1") && !valid_id("abc") && !valid_id("a/bc1"));
    }
}
