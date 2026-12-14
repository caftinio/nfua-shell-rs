//! URL pieces for WinHTTP.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// `https://host[:port]/path` or `http://…` → its parts; anything else is refused.
pub fn split(url: &str) -> Option<Target> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else {
        (false, url.strip_prefix("http://")?)
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if hostport.is_empty() || hostport.contains('@') || hostport.contains(char::is_whitespace) {
        return None;
    }
    let default_port = if secure { 443 } else { 80 };
    let (host, port) = if let Some(rest) = hostport.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &hostport[..=end + 1];
        let after = &rest[end + 1..];
        if after.is_empty() {
            (host, default_port)
        } else {
            let p = after.strip_prefix(':')?;
            (host, p.parse().ok()?)
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (hostport, default_port),
        }
    };
    if host.is_empty() || host == "[]" {
        return None;
    }
    Some(Target { secure, host: host.to_string(), port, path: path.to_string() })
}

/// The largest answer accepted; a longer one is an error, never a cut-off success.
pub const MAX_BODY: usize = 1 << 20;
/// Plain `http://` only to this machine (the mock server of the tests); everything else HTTPS.
pub fn allowed(t: &Target) -> bool {
    t.secure || matches!(t.host.as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

/// Appends `chunk` to `out`, or says the answer is too long.
pub fn append_capped(out: &mut Vec<u8>, chunk: &[u8]) -> Result<(), String> {
    if out.len() + chunk.len() > MAX_BODY {
        return Err(format!("server answer larger than {} KiB", MAX_BODY / 1024));
    }
    out.extend_from_slice(chunk);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_split_cleanly() {
        assert_eq!(split("https://nfuaos.org/api/probe/nonce"), Some(Target { secure: true, host: "nfuaos.org".into(), port: 443, path: "/api/probe/nonce".into() }));
        assert_eq!(split("http://127.0.0.1:8080/x"), Some(Target { secure: false, host: "127.0.0.1".into(), port: 8080, path: "/x".into() }));
        assert_eq!(split("http://a"), Some(Target { secure: false, host: "a".into(), port: 80, path: "/".into() }));
        assert_eq!(split("ftp://a/b"), None);
        assert_eq!(split("https://u@evil/x"), None);
        assert_eq!(split("https://a:notaport/"), None);
        assert_eq!(split("http://[::1]/api"), Some(Target { secure: false, host: "[::1]".into(), port: 80, path: "/api".into() }));
        assert_eq!(split("https://[::1]/api"), Some(Target { secure: true, host: "[::1]".into(), port: 443, path: "/api".into() }));
        assert_eq!(split("http://[::1]:8080/api"), Some(Target { secure: false, host: "[::1]".into(), port: 8080, path: "/api".into() }));
        assert!(allowed(&split("http://[::1]/api").unwrap()));
        assert_eq!(split("http://[::1/api"), None);
        assert_eq!(split("http://[]/api"), None);
        assert_eq!(split("http://[::1]junk/api"), None);
        assert_eq!(split("http://:80/api"), None);
    }

    #[test]
    fn plain_http_is_only_for_this_machine_and_answers_are_capped() {
        assert!(allowed(&split("https://nfuaos.org/api/probe/nonce").unwrap()));
        assert!(allowed(&split("http://127.0.0.1:8080/api").unwrap()));
        assert!(allowed(&split("http://localhost:9/api").unwrap()));
        assert!(!allowed(&split("http://nfuaos.org/api").unwrap()));
        assert!(!allowed(&split("http://127.0.0.1.evil.example/api").unwrap()));
        let mut out = Vec::new();
        append_capped(&mut out, &vec![b'x'; MAX_BODY - 1]).unwrap();
        append_capped(&mut out, b"y").unwrap();
        assert_eq!(out.len(), MAX_BODY, "exactly 1 MiB is fine");
        assert!(append_capped(&mut out, b"z").is_err(), "one byte more is an error, not a cut-off success");
        assert_eq!(out.len(), MAX_BODY);
        // What reaches ShellExecuteW: the official permalink or the loopback test server only.
        use nfua_probe_core::validate::openable_permalink;
        assert!(openable_permalink("https://nfuaos.org/probe/v/7k9m2x4p"));
        assert!(!openable_permalink("https://evil.example/probe/v/7k9m2x4p"));
        assert!(!openable_permalink("file:///C:/Windows/System32/calc.exe"));
    }
}
