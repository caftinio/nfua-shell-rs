//! Privacy scrubbing for Support Report export: strips identity, IPs, MACs, serials, UUIDs, emails, and tokens.

use std::collections::BTreeSet;
use std::env;
use std::ffi::CStr;
use std::net::{Ipv4Addr, Ipv6Addr};

const GENERIC_TOKENS: &[&str] = &[
    "user",
    "users",
    "root",
    "localhost",
    "nfua",
    "nfua-os",
    "linux",
    "desktop",
    "ubuntu",
    "debian",
    "admin",
    "guest",
    "test",
    "live",
    "system",
];

fn is_generic(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    GENERIC_TOKENS.contains(&low.as_str())
}

fn current_hostname() -> (String, String) {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return (String::new(), String::new());
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let full = String::from_utf8_lossy(&buf[..nul]).trim().to_string();
    let short = full.split('.').next().unwrap_or("").trim().to_string();
    (full, short)
}

fn identity_tokens(extra: &[&str]) -> Vec<String> {
    let mut set = BTreeSet::new();
    let uid = unsafe { libc::getuid() };
    let pw = unsafe { libc::getpwuid(uid) };
    if !pw.is_null() {
        let dir_p = unsafe { (*pw).pw_dir };
        if !dir_p.is_null() {
            let dir = unsafe { CStr::from_ptr(dir_p) }.to_string_lossy().into_owned();
            if !dir.is_empty() && dir != "/" {
                set.insert(dir);
            }
        }
        let name_p = unsafe { (*pw).pw_name };
        if !name_p.is_null() {
            let nm = unsafe { CStr::from_ptr(name_p) }.to_string_lossy().into_owned();
            if nm.len() >= 3 && !is_generic(&nm) {
                set.insert(nm);
            }
        }
    }
    for k in ["USER", "LOGNAME", "HOME"] {
        if let Ok(v) = env::var(k) {
            let t = v.trim();
            if t.len() >= 3 && t != "/" && !is_generic(t) {
                set.insert(t.to_string());
            }
        }
    }
    let (fqdn, short) = current_hostname();
    for h in [fqdn, short] {
        if h.len() >= 3 && !is_generic(&h) {
            set.insert(h);
        }
    }
    for &item in extra {
        let s = item.trim();
        if s.len() >= 3 && !is_generic(s) {
            set.insert(s.to_string());
        }
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    out
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_path_stop(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'`' | b',' | b';' | b')')
}

/// Protect PCIe slot BDFs (`0000:2b:00.0`) with sentinel placeholders.
fn hold_pci_slots(input: &str) -> (String, Vec<String>) {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut slots = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 12 <= bytes.len() {
            let left_ok = i == 0 || !is_word_byte(bytes[i - 1]);
            let right_ok = i + 12 == bytes.len() || !is_word_byte(bytes[i + 12]);
            let s = &bytes[i..i + 12];
            if left_ok
                && right_ok
                && s[0..4].iter().all(|&b| is_hex(b))
                && s[4] == b':'
                && s[5..7].iter().all(|&b| is_hex(b))
                && s[7] == b':'
                && s[8..10].iter().all(|&b| is_hex(b))
                && s[10] == b'.'
                && s[11].is_ascii_digit()
            {
                let idx = slots.len();
                slots.push(input[i..i + 12].to_string());
                out.push_str(&format!("\x00PCISLOT_{idx}\x00"));
                i += 12;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, slots)
}

fn replace_case_insensitive_path(input: &str, needle: &str, repl: &str) -> String {
    if needle.is_empty() {
        return input.to_string();
    }
    let low_in = input.to_ascii_lowercase();
    let low_n = needle.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if low_in[i..].starts_with(&low_n) {
            let mut end = i + needle.len();
            if end < bytes.len() && bytes[end] == b'/' {
                while end < bytes.len() && !is_path_stop(bytes[end]) {
                    end += 1;
                }
            }
            out.push_str(repl);
            i = end;
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_home_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/home/") {
            let mut j = i + 6;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'.' | b'_' | b'-'))
            {
                j += 1;
            }
            if j > i + 6 {
                if j < bytes.len() && bytes[j] == b'/' {
                    while j < bytes.len() && !is_path_stop(bytes[j]) {
                        j += 1;
                    }
                }
                out.push_str("<HOME>");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_media_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/run/media/") {
            let mut j = i + 11;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'.' | b'_' | b'-'))
            {
                j += 1;
            }
            if j > i + 11 {
                if j < bytes.len() && bytes[j] == b'/' {
                    while j < bytes.len() && !is_path_stop(bytes[j]) {
                        j += 1;
                    }
                }
                out.push_str("<MEDIA>");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_pem_blocks(input: &str) -> String {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    const PRIV_SUFFIX: &str = "PRIVATE KEY-----";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(BEGIN_PREFIX) {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let header_end = tail.find('\n').unwrap_or(tail.len());
        let header = tail[..header_end].trim();
        if header.ends_with(PRIV_SUFFIX) {
            let end_marker = header.replacen("-----BEGIN ", "-----END ", 1);
            if let Some(end_pos) = tail.find(&end_marker) {
                let after = end_pos + end_marker.len();
                out.push_str("<PRIVATE_KEY>");
                rest = &tail[after..];
                continue;
            }
            // Unterminated private key header: scrub through end of input to fail closed.
            out.push_str("<PRIVATE_KEY>");
            return out;
        }
        out.push_str(BEGIN_PREFIX);
        rest = &tail[BEGIN_PREFIX.len()..];
    }
    out.push_str(rest);
    out
}

fn is_b64url(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

fn scrub_jwts(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"eyJ") && (i == 0 || !is_b64url(bytes[i - 1])) {
            let mut j = i;
            while j < bytes.len() && is_b64url(bytes[j]) {
                j += 1;
            }
            let seg1 = j - i;
            if seg1 >= 6 && j < bytes.len() && bytes[j] == b'.' {
                let s2 = j + 1;
                j = s2;
                while j < bytes.len() && is_b64url(bytes[j]) {
                    j += 1;
                }
                let seg2 = j - s2;
                if seg2 >= 6 && j < bytes.len() && bytes[j] == b'.' {
                    let s3 = j + 1;
                    j = s3;
                    while j < bytes.len() && is_b64url(bytes[j]) {
                        j += 1;
                    }
                    let seg3 = j - s3;
                    if seg3 >= 6 {
                        out.push_str("<JWT>");
                        i = j;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn replace_word_case_insensitive(input: &str, needle: &str, repl: &str) -> String {
    if needle.is_empty() {
        return input.to_string();
    }
    let low_in = input.to_ascii_lowercase();
    let low_n = needle.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if low_in[i..].starts_with(&low_n) {
            let left_ok = i == 0 || !is_word_byte(bytes[i - 1]);
            let end = i + needle.len();
            let right_ok = end == bytes.len() || !is_word_byte(bytes[end]);
            if left_ok && right_ok {
                out.push_str(repl);
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_emails(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let left_ok = i == 0 || !is_word_byte(bytes[i - 1]);
        if left_ok && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'.' | b'_' | b'%' | b'+' | b'-')) {
            let mut j = i;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'.' | b'_' | b'%' | b'+' | b'-'))
            {
                j += 1;
            }
            if j > i && j < bytes.len() && bytes[j] == b'@' {
                let mut k = j + 1;
                while k < bytes.len()
                    && (bytes[k].is_ascii_alphanumeric() || matches!(bytes[k], b'.' | b'-'))
                {
                    k += 1;
                }
                let domain = &input[j + 1..k];
                if let Some(dot) = domain.rfind('.') {
                    let tld = &domain[dot + 1..];
                    if dot > 0 && tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()) {
                        out.push_str("<EMAIL>");
                        i = k;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_tokens(input: &str) -> String {
    const KEYS: &[&str] = &[
        "api_key",
        "api-key",
        "access_token",
        "access-token",
        "refresh_token",
        "refresh-token",
        "auth_token",
        "auth-token",
        "token",
        "secret",
        "password",
        "passwd",
        "cookie",
    ];
    let bytes = input.as_bytes();
    let low = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // 1. Bearer <token>
        if low[i..].starts_with("bearer ") && (i == 0 || !is_word_byte(bytes[i - 1])) {
            let mut j = i + 7;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let start_tok = j;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric()
                    || matches!(bytes[j], b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-'))
            {
                j += 1;
            }
            if j - start_tok >= 8 {
                out.push_str("<SECRET>");
                i = j;
                continue;
            }
        }

        // 2. Quoted or bare secret key [:|=] value
        let mut matched_end: Option<usize> = None;
        let has_q = bytes[i] == b'"' || bytes[i] == b'\'';
        let key_start = if has_q { i + 1 } else { i };
        let key_left_ok = has_q || i == 0 || !is_word_byte(bytes[i - 1]);
        if key_left_ok {
            for &k in KEYS {
                if low[key_start..].starts_with(k) {
                    let mut p = key_start + k.len();
                    if has_q {
                        if p < bytes.len() && bytes[p] == bytes[i] {
                            p += 1;
                        } else {
                            continue;
                        }
                    } else if p < bytes.len() && is_word_byte(bytes[p]) {
                        continue;
                    }
                    while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                        p += 1;
                    }
                    if p < bytes.len() && (bytes[p] == b':' || bytes[p] == b'=') {
                        p += 1;
                        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                            p += 1;
                        }
                        if p < bytes.len() && (bytes[p] == b'"' || bytes[p] == b'\'') {
                            let q = bytes[p];
                            let vstart = p + 1;
                            let mut vend = vstart;
                            while vend < bytes.len() && bytes[vend] != q && bytes[vend] != b'\n' {
                                vend += 1;
                            }
                            if vend < bytes.len() && bytes[vend] == q && vend - vstart >= 3 {
                                matched_end = Some(vend + 1);
                                break;
                            }
                        } else if p < bytes.len() {
                            if low[p..].starts_with("bearer ") {
                                p += 7;
                                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                                    p += 1;
                                }
                            }
                            let vstart = p;
                            while p < bytes.len()
                                && !bytes[p].is_ascii_whitespace()
                                && !matches!(bytes[p], b',' | b';' | b'"' | b'\'')
                            {
                                p += 1;
                            }
                            if p > vstart {
                                matched_end = Some(p);
                                break;
                            }
                        }
                    }
                }
            }
        }
        if let Some(end) = matched_end {
            out.push_str("<SECRET>");
            i = end;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_macs(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 17 <= bytes.len() {
            let s = &bytes[i..i + 17];
            let sep_ok = |b: u8| matches!(b, b':' | b'_' | b'-');
            let left_ok = i == 0 || !is_hex(bytes[i - 1]);
            let right_ok = i + 17 == bytes.len() || !is_hex(bytes[i + 17]);
            if left_ok
                && right_ok
                && is_hex(s[0])
                && is_hex(s[1])
                && sep_ok(s[2])
                && is_hex(s[3])
                && is_hex(s[4])
                && sep_ok(s[5])
                && is_hex(s[6])
                && is_hex(s[7])
                && sep_ok(s[8])
                && is_hex(s[9])
                && is_hex(s[10])
                && sep_ok(s[11])
                && is_hex(s[12])
                && is_hex(s[13])
                && sep_ok(s[14])
                && is_hex(s[15])
                && is_hex(s[16])
            {
                out.push_str("<MAC>");
                i += 17;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_uuids(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 36 <= bytes.len() {
            let s = &bytes[i..i + 36];
            let left_ok = i == 0 || !is_word_byte(bytes[i - 1]);
            let right_ok = i + 36 == bytes.len() || !is_word_byte(bytes[i + 36]);
            if left_ok
                && right_ok
                && s[0..8].iter().all(|&b| is_hex(b))
                && s[8] == b'-'
                && s[9..13].iter().all(|&b| is_hex(b))
                && s[13] == b'-'
                && s[14..18].iter().all(|&b| is_hex(b))
                && s[18] == b'-'
                && s[19..23].iter().all(|&b| is_hex(b))
                && s[23] == b'-'
                && s[24..36].iter().all(|&b| is_hex(b))
            {
                out.push_str("<UUID>");
                i += 36;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_serials(input: &str) -> String {
    let bytes = input.as_bytes();
    let low = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let left_ok = i == 0 || !is_word_byte(bytes[i - 1]);
        let mut label_end: Option<(usize, bool)> = None; // (end_idx, require_delim)
        if left_ok {
            if low[i..].starts_with("s/n") {
                label_end = Some((i + 3, false));
            } else if low[i..].starts_with("serial number") {
                label_end = Some((i + 13, false));
            } else if low[i..].starts_with("serial no.") {
                label_end = Some((i + 10, false));
            } else if low[i..].starts_with("serial no") {
                label_end = Some((i + 9, false));
            } else if low[i..].starts_with("serial")
                && (i + 6 >= bytes.len() || !bytes[i + 6].is_ascii_alphanumeric())
            {
                label_end = Some((i + 6, false));
            } else if low[i..].starts_with("part number") {
                label_end = Some((i + 11, false));
            } else if low[i..].starts_with("asset tag") {
                label_end = Some((i + 9, false));
            } else if low[i..].starts_with("sn")
                && (i + 2 >= bytes.len() || !bytes[i + 2].is_ascii_alphanumeric())
            {
                label_end = Some((i + 2, true));
            }
        }

        if let Some((mut p, require_delim)) = label_end {
            let mut saw_delim = false;
            let mut saw_space = false;
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                saw_space = true;
                p += 1;
            }
            if p < bytes.len() && matches!(bytes[p], b':' | b'=' | b'#') {
                saw_delim = true;
                p += 1;
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
            }
            if saw_delim || (!require_delim && saw_space) {
                let vstart = p;
                while p < bytes.len()
                    && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'_' | b'.' | b'-'))
                {
                    p += 1;
                }
                if p - vstart >= 4 {
                    out.push_str("<SERIAL>");
                    i = p;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_ips(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // 1. IPv4-mapped IPv6 (`::ffff:1.2.3.4` or `::1.2.3.4`)
        if bytes[i..].starts_with(b"::")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b':'))
        {
            let mut j = i + 2;
            if j + 5 <= bytes.len() && bytes[j..j + 5].eq_ignore_ascii_case(b"ffff:") {
                j += 5;
            }
            let ip_start = j;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
                j += 1;
            }
            if input[ip_start..j].parse::<Ipv4Addr>().is_ok() {
                out.push_str("<IP>");
                i = j;
                continue;
            }
        }

        // 2. IPv6 candidate (must contain `::` or >= 3 colons, validated via `Ipv6Addr::parse`)
        let v6_left_ok =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b':' | b'.'));
        if v6_left_ok && (is_hex(bytes[i]) || bytes[i] == b':') {
            let mut j = i;
            let mut colons = 0usize;
            while j < bytes.len() && (is_hex(bytes[j]) || bytes[j] == b':') {
                if bytes[j] == b':' {
                    colons += 1;
                }
                j += 1;
            }
            if colons >= 2 {
                let mut end = j;
                if end < bytes.len() && bytes[end] == b'%' {
                    end += 1;
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric()
                            || matches!(bytes[end], b'_' | b'.' | b'-'))
                    {
                        end += 1;
                    }
                }
                if end < bytes.len() && bytes[end] == b'/' {
                    let slash = end;
                    end += 1;
                    let dstart = end;
                    while end < bytes.len() && bytes[end].is_ascii_digit() {
                        end += 1;
                    }
                    if end == dstart || end - dstart > 3 {
                        end = slash;
                    }
                }
                let right_ok = end == bytes.len()
                    || !(bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b':' | b'.'));
                let core = &input[i..j];
                if right_ok && (core.contains("::") || colons >= 3) {
                    if let Ok(addr) = core.parse::<Ipv6Addr>() {
                        if !addr.is_loopback() {
                            out.push_str("<IPv6>");
                            i = end;
                            continue;
                        }
                    }
                }
            }
        }

        // 3. IPv4 candidate (`a.b.c.d[/mask]`)
        let v4_left_ok = i == 0 || !is_word_byte(bytes[i - 1]);
        if v4_left_ok && bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
                j += 1;
            }
            if let Ok(addr) = input[i..j].parse::<Ipv4Addr>() {
                let mut end = j;
                if end < bytes.len() && bytes[end] == b'/' {
                    let slash = end;
                    end += 1;
                    let dstart = end;
                    while end < bytes.len() && bytes[end].is_ascii_digit() {
                        end += 1;
                    }
                    if end == dstart || end - dstart > 2 {
                        end = slash;
                    }
                }
                let right_ok = end == bytes.len() || !is_word_byte(bytes[end]);
                if right_ok && !addr.is_loopback() {
                    out.push_str("<IP>");
                    i = end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Scrub usernames, `$HOME`, hostnames (short & FQDN), IPs, MACs, serials, UUIDs, emails, and tokens.
pub fn scrub(text: &str, extra_redact: &[&str]) -> String {
    let (mut out, pci_slots) = hold_pci_slots(text);

    let tokens = identity_tokens(extra_redact);
    for tok in &tokens {
        if tok.contains('/') {
            out = replace_case_insensitive_path(&out, tok, "<HOME>");
        }
    }
    out = scrub_home_paths(&out);
    out = scrub_media_paths(&out);
    for tok in &tokens {
        if !tok.contains('/') {
            out = replace_word_case_insensitive(&out, tok, "<REDACTED>");
        }
    }

    out = scrub_pem_blocks(&out);
    out = scrub_jwts(&out);
    out = scrub_emails(&out);
    out = scrub_tokens(&out);
    out = scrub_macs(&out);
    out = scrub_uuids(&out);
    out = scrub_serials(&out);
    out = scrub_ips(&out);

    for (idx, val) in pci_slots.into_iter().enumerate() {
        out = out.replace(&format!("\x00PCISLOT_{idx}\x00"), &val);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_redacts_run_media_jwt_and_pem_private_keys() {
        let sample = concat!(
            "mount=/run/media/alice/BackupDrive/secret.txt\n",
            "jwt=eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c\n",
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAA=\n",
            "-----END OPENSSH PRIVATE KEY-----\n",
            "done"
        );
        let cleaned = scrub(sample, &[]);
        assert!(!cleaned.contains("alice"), "{cleaned}");
        assert!(!cleaned.contains("BackupDrive"), "{cleaned}");
        assert!(cleaned.contains("<MEDIA>"), "{cleaned}");
        assert!(!cleaned.contains("eyJhbGci"), "{cleaned}");
        assert!(cleaned.contains("<JWT>"), "{cleaned}");
        assert!(!cleaned.contains("b3BlbnNzaC1rZXktdjE"), "{cleaned}");
        assert!(cleaned.contains("<PRIVATE_KEY>"), "{cleaned}");
        assert!(cleaned.ends_with("done"), "{cleaned}");
    }
}
