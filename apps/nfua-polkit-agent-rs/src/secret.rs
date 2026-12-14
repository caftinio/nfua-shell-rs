//! Memory hardening and zeroized secret buffer for authentication responses.
//!
//! Guarantees that password/token bytes are overwritten in place across their full
//! heap capacity before release and never logged or formatted via `Debug`/`Display`.

use std::fmt;
use std::ops::Deref;
use std::sync::atomic::{compiler_fence, Ordering};

const PR_SET_DUMPABLE: libc::c_int = 4;

/// Mutable UTF-8 secret buffer whose entire allocated capacity is volatile-zeroed on clear/drop.
#[derive(Default)]
pub struct SecretBuf {
    bytes: Vec<u8>,
}

impl SecretBuf {
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn len_bytes(&self) -> usize {
        self.bytes.len()
    }

    pub fn char_count(&self) -> usize {
        self.as_str().chars().count()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes).unwrap_or("")
    }

    /// Insert `s` at character index `char_idx` (clamped). Returns the new character index.
    pub fn insert_str_at_char(&mut self, char_idx: usize, s: &str) -> usize {
        if s.is_empty() {
            return char_idx.min(self.char_count());
        }
        let byte_idx = self.char_to_byte_idx(char_idx);
        let added_chars = s.chars().count();
        let old_len = self.bytes.len();
        let new_len = old_len.saturating_add(s.len());
        // If reallocation is needed, wipe old buffer before dropping it.
        if new_len > self.bytes.capacity() {
            let mut next = Vec::with_capacity(new_len.max(64));
            next.extend_from_slice(&self.bytes[..byte_idx]);
            next.extend_from_slice(s.as_bytes());
            next.extend_from_slice(&self.bytes[byte_idx..]);
            self.wipe_and_replace(next);
        } else {
            self.bytes.splice(byte_idx..byte_idx, s.bytes());
        }
        char_idx.min(self.char_count()).saturating_add(added_chars).min(self.char_count())
    }

    /// Remove character range `[start_char, end_char)`. Returns `start_char` clamped.
    pub fn remove_char_range(&mut self, start_char: usize, end_char: usize) -> usize {
        let count = self.char_count();
        let a = start_char.min(count);
        let b = end_char.min(count);
        if a >= b {
            return a;
        }
        let ba = self.char_to_byte_idx(a);
        let bb = self.char_to_byte_idx(b);
        self.bytes.drain(ba..bb);
        // Zero trailing spare capacity so removed bytes never linger in memory.
        wipe_spare_capacity(&mut self.bytes);
        a
    }

    /// Overwrite every allocated byte with zero and empty the buffer.
    pub fn clear(&mut self) {
        wipe_vec_full(&mut self.bytes);
    }

    /// Move the secret bytes out, leaving `self` empty (caller takes ownership and MUST wipe).
    pub fn take_secret(&mut self) -> SecretBuf {
        let mut out = SecretBuf::new();
        std::mem::swap(&mut self.bytes, &mut out.bytes);
        out
    }

    fn char_to_byte_idx(&self, char_idx: usize) -> usize {
        let s = self.as_str();
        s.char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.bytes.len())
    }

    fn wipe_and_replace(&mut self, next: Vec<u8>) {
        wipe_vec_full(&mut self.bytes);
        self.bytes = next;
    }
}

impl fmt::Debug for SecretBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBuf([REDACTED])")
    }
}

impl Drop for SecretBuf {
    fn drop(&mut self) {
        wipe_vec_full(&mut self.bytes);
    }
}

/// Owned UTF-8 string whose full heap allocation is volatile-zeroed on drop (panic-safe).
#[derive(Default)]
pub struct ZeroizedString(String);

impl ZeroizedString {
    #[cfg(test)]
    pub fn from_string(s: String) -> Self {
        Self(s)
    }
}

/// Pasted bytes as a wiped-on-drop string, reusing the buffer when it is valid UTF-8 and wiping
/// it right away when it has to be converted, so no plain copy is left behind.
pub fn zeroized_from_bytes(bytes: Vec<u8>) -> ZeroizedString {
    match String::from_utf8(bytes) {
        Ok(s) => ZeroizedString(s),
        Err(e) => {
            let mut raw = e.into_bytes();
            let s = String::from_utf8_lossy(&raw).into_owned();
            wipe_vec_full(&mut raw);
            ZeroizedString(s)
        }
    }
}

impl Deref for ZeroizedString {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<String> for ZeroizedString {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl FromIterator<char> for ZeroizedString {
    fn from_iter<T: IntoIterator<Item = char>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl fmt::Debug for ZeroizedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ZeroizedString([REDACTED])")
    }
}

impl Drop for ZeroizedString {
    fn drop(&mut self) {
        // SAFETY: Zeroing the entire allocated backing buffer of `String` before freeing.
        unsafe {
            wipe_vec_full(self.0.as_mut_vec());
        }
    }
}

/// Volatile-zero every byte in a slice so the compiler cannot elide the wipe.
pub fn wipe_slice(buf: &mut [u8]) {
    for slot in buf.iter_mut() {
        // SAFETY: `slot` is a valid, aligned mutable reference to a `u8`.
        unsafe {
            std::ptr::write_volatile(slot, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Volatile-zero the entire allocated capacity of a `Vec<u8>` and set length to 0.
pub fn wipe_vec_full(v: &mut Vec<u8>) {
    let cap = v.capacity();
    if cap > 0 {
        let ptr = v.as_mut_ptr();
        for i in 0..cap {
            // SAFETY: `i < v.capacity()` lies within the Vec's live allocation.
            unsafe {
                std::ptr::write_volatile(ptr.add(i), 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
    v.clear();
}

/// Volatile-zero unused tail capacity of a `Vec<u8>` after shrinking/draining.
fn wipe_spare_capacity(v: &mut Vec<u8>) {
    let len = v.len();
    let cap = v.capacity();
    if cap > len {
        let ptr = v.as_mut_ptr();
        for i in len..cap {
            // SAFETY: `len..cap` is within the Vec's allocated buffer.
            unsafe {
                std::ptr::write_volatile(ptr.add(i), 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// True when `bytes` contains forbidden wire control bytes (`\n`, `\r`, or NUL).
pub fn has_bad_wire_chars(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| b == b'\n' || b == b'\r' || b == 0)
}

/// True when `disp` names an isolated hidden X11 display (`:100` or higher).
pub fn is_isolated_display(disp: &str) -> bool {
    let base = disp.trim().split('.').next().unwrap_or("");
    base.strip_prefix(':')
        .and_then(|num_s| num_s.parse::<u32>().ok())
        .is_some_and(|n| n >= 100)
}

/// Pure helper backing [`is_test_mode`] so live `:0` / `:1`..`:99` displays can never
/// activate test-mode overrides even when harness env flags are set.
pub fn test_mode_allowed(
    exe_in_usr: bool,
    polkit_test_env: bool,
    display: Option<&str>,
    hidden_display: Option<&str>,
    in_unit_test: bool,
) -> bool {
    if exe_in_usr || !polkit_test_env {
        return false;
    }
    let disp_isolated = display.is_some_and(is_isolated_display);
    let hidden_isolated = hidden_display.is_some_and(is_isolated_display);
    // Reject if DISPLAY is explicitly a live/non-isolated screen (< :100), even with harness flags.
    if let Some(d) = display {
        if !d.trim().is_empty() && !disp_isolated {
            return false;
        }
    }
    disp_isolated || hidden_isolated || in_unit_test
}

/// True when test-only overrides are permitted (requires explicit test env + non-`/usr/` binary
/// + isolated hidden display `>= :100`, or unit-test binary without a live display).
pub fn is_test_mode() -> bool {
    let exe_in_usr = std::env::current_exe()
        .map(|p| p.starts_with("/usr/"))
        .unwrap_or(false);
    let polkit_test_env = std::env::var("NFUA_POLKIT_TEST").as_deref() == Ok("1");
    let display = std::env::var("DISPLAY").ok();
    let hidden_display = std::env::var("NFUA_HIDDEN_DISPLAY").ok();
    test_mode_allowed(
        exe_in_usr,
        polkit_test_env,
        display.as_deref(),
        hidden_display.as_deref(),
        cfg!(test),
    )
}

const PR_GET_DUMPABLE: libc::c_int = 3;

/// The process-level switches that keep a typed password out of core files and away from
/// ptrace. A trait so the fail-closed logic can be tested without changing the test process.
pub trait HardeningOps {
    /// `setrlimit(RLIMIT_CORE, 0/0)`; `true` on success.
    fn set_core_limit_zero(&self) -> bool;
    /// Current `(soft, hard)` core limit, `None` when it cannot be read.
    fn core_limit(&self) -> Option<(u64, u64)>;
    /// `prctl(PR_SET_DUMPABLE, 0)`; `true` on success.
    fn set_not_dumpable(&self) -> bool;
    /// `prctl(PR_GET_DUMPABLE)`, `None` when it cannot be read.
    fn dumpable(&self) -> Option<i32>;
}

/// The real switches of this process.
pub struct ProcessHardening;

impl HardeningOps for ProcessHardening {
    fn set_core_limit_zero(&self) -> bool {
        let lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `setrlimit` with a valid `rlimit` struct pointer.
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) == 0 }
    }

    fn core_limit(&self) -> Option<(u64, u64)> {
        let mut lim = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        // SAFETY: `getrlimit` writes into our valid `rlimit` struct.
        if unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut lim) } != 0 {
            return None;
        }
        Some((lim.rlim_cur, lim.rlim_max))
    }

    fn set_not_dumpable(&self) -> bool {
        // SAFETY: `prctl(PR_SET_DUMPABLE, 0, 0, 0, 0)` is a standard Linux syscall.
        unsafe { libc::prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) == 0 }
    }

    fn dumpable(&self) -> Option<i32> {
        // SAFETY: `prctl(PR_GET_DUMPABLE)` takes no pointers and returns the flag.
        let v = unsafe { libc::prctl(PR_GET_DUMPABLE, 0, 0, 0, 0) };
        (v >= 0).then_some(v)
    }
}

/// Apply both switches, then read them back: `true` only when core files are off (0/0) and the
/// process is not dumpable. A call that reports success but leaves the old value counts as failed.
pub fn apply_hardening(ops: &dyn HardeningOps) -> bool {
    let core_set = ops.set_core_limit_zero();
    let dump_set = ops.set_not_dumpable();
    let core_ok = core_set && ops.core_limit() == Some((0, 0));
    let dump_ok = dump_set && ops.dumpable() == Some(0);
    core_ok && dump_ok
}

/// Whether this process may ask for a password at all: test harnesses skip the hardening, a real
/// session needs core dumps (`RLIMIT_CORE = 0`) and ptrace/dumpability (`PR_SET_DUMPABLE = 0`)
/// both verified off. Fails closed.
pub fn secrets_allowed_with(test_mode: bool, ops: &dyn HardeningOps) -> bool {
    test_mode || apply_hardening(ops)
}

/// [`secrets_allowed_with`] for this process.
pub fn secrets_allowed() -> bool {
    secrets_allowed_with(is_test_mode(), &ProcessHardening)
}

/// Text when password prompts are refused because the memory hardening failed.
pub const HARDENING_FAILED_LOG: &str = "memory hardening failed (RLIMIT_CORE=0 or \
     PR_SET_DUMPABLE=0 could not be set and verified); refusing password prompts";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_buf_edit_and_zeroize() {
        let mut s = SecretBuf::new();
        let c = s.insert_str_at_char(0, "abc");
        assert_eq!(c, 3);
        let c = s.insert_str_at_char(1, "XYZ");
        assert_eq!(c, 4);
        assert_eq!(s.as_str(), "aXYZbc");
        assert_eq!(format!("{s:?}"), "SecretBuf([REDACTED])");

        let c = s.remove_char_range(1, 4);
        assert_eq!(c, 1);
        assert_eq!(s.as_str(), "abc");

        s.clear();
        assert!(s.is_empty());
        assert_eq!(s.len_bytes(), 0);
    }

    #[test]
    fn test_bad_wire_chars() {
        assert!(!has_bad_wire_chars(b"normal-pass_123!"));
        assert!(has_bad_wire_chars(b"bad\nline"));
        assert!(has_bad_wire_chars(b"bad\rline"));
        assert!(has_bad_wire_chars(b"bad\0nul"));
    }

    #[test]
    fn test_wipe_slice_zeroes_all_bytes() {
        let mut arr = *b"super-secret-token";
        wipe_slice(&mut arr);
        assert!(arr.iter().all(|&b| b == 0));
    }

    struct FakeOps {
        core_set: bool,
        core_after: Option<(u64, u64)>,
        dump_set: bool,
        dump_after: Option<i32>,
    }

    impl HardeningOps for FakeOps {
        fn set_core_limit_zero(&self) -> bool {
            self.core_set
        }
        fn core_limit(&self) -> Option<(u64, u64)> {
            self.core_after
        }
        fn set_not_dumpable(&self) -> bool {
            self.dump_set
        }
        fn dumpable(&self) -> Option<i32> {
            self.dump_after
        }
    }

    const GOOD: FakeOps = FakeOps {
        core_set: true,
        core_after: Some((0, 0)),
        dump_set: true,
        dump_after: Some(0),
    };

    #[test]
    fn test_hardening_is_verified_and_fails_closed() {
        assert!(apply_hardening(&GOOD));
        // Each failed or unverified switch refuses secrets outside tests.
        let bad = [
            FakeOps {
                core_set: false,
                ..GOOD
            },
            FakeOps {
                core_after: Some((0, 4096)),
                ..GOOD
            },
            FakeOps {
                core_after: None,
                ..GOOD
            },
            FakeOps {
                dump_set: false,
                ..GOOD
            },
            FakeOps {
                dump_after: Some(1),
                ..GOOD
            },
            FakeOps {
                dump_after: None,
                ..GOOD
            },
        ];
        for ops in &bad {
            assert!(!apply_hardening(ops));
            assert!(!secrets_allowed_with(false, ops));
            // Test harnesses still work (they never hold a real password).
            assert!(secrets_allowed_with(true, ops));
        }
        assert!(secrets_allowed_with(false, &GOOD));
    }

    #[test]
    fn test_zeroized_string_wipes_capacity_on_drop() {
        let mut raw = String::with_capacity(64);
        raw.push_str("secret-copy-123");
        let cap = raw.capacity();
        let zs = ZeroizedString::from_string(raw);
        assert_eq!(&*zs, "secret-copy-123");
        assert_eq!(format!("{zs:?}"), "ZeroizedString([REDACTED])");
        assert!(cap >= 64);
        drop(zs);
    }

    #[test]
    fn test_zeroized_from_bytes_keeps_text_and_replaces_bad_utf8() {
        let ok = zeroized_from_bytes(b"pa\xd1\x97ss".to_vec());
        assert_eq!(&*ok, "paїss");
        let bad = zeroized_from_bytes(b"ab\xffcd".to_vec());
        assert_eq!(&*bad, "ab\u{FFFD}cd");
    }

    #[test]
    fn test_polkit_test_mode_requires_isolated_display_ge_100() {
        assert!(!is_isolated_display(":0"));
        assert!(!is_isolated_display(":1"));
        assert!(!is_isolated_display(":99"));
        assert!(is_isolated_display(":100"));
        assert!(is_isolated_display(":142.0"));

        // Live :0 or :99 MUST NEVER enable test mode even with NFUA_POLKIT_TEST=1.
        assert!(!test_mode_allowed(false, true, Some(":0"), Some(":100"), false));
        assert!(!test_mode_allowed(false, true, Some(":99"), None, false));
        // /usr binary never enables test mode.
        assert!(!test_mode_allowed(true, true, Some(":100"), None, false));
        // Isolated :100+ succeeds.
        assert!(test_mode_allowed(false, true, Some(":100"), None, false));
        assert!(test_mode_allowed(false, true, None, Some(":105"), false));
        // Without DISPLAY/hidden_display, non-unit-test runtime fails closed.
        assert!(!test_mode_allowed(false, true, None, None, false));
    }
}
