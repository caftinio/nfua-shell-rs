//! Native OpenSSL 3 FFI (`libssl.so.3` + `libcrypto.so.3` via `dlopen`) + persistent
//! X.509 EC P-256 device certificate management for KDE Connect v7/v8 mutual TLS.
//!
//! Zero external Rust TLS crates required. Generates self-signed P-256 certs with
//! `CN=<device_id>` stored in `<config_dir>/cert.pem` + `key.pem` (`0600`), pins paired
//! peer certs in `<config_dir>/devices/<device_id>.der`, and supports both TLS Server
//! (used on outbound KDE Connect TCP connect + payload upload) and TLS Client (used on
//! inbound KDE Connect TCP accept + payload download) with mutual certificate extraction.

use std::ffi::{c_char, c_int, c_void, CString};
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use crate::model;

const SSL_FILETYPE_PEM: c_int = 1;
const SSL_VERIFY_PEER: c_int = 0x01;
const SSL_VERIFY_FAIL_IF_NO_PEER_CERT: c_int = 0x02;
const SSL_CTRL_SET_MIN_PROTO_VERSION: c_int = 123;
const TLS1_2_VERSION: libc::c_long = 0x0303;
const TLS_HANDSHAKE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);
pub const SSL_ERROR_WANT_READ: c_int = 2;
pub const SSL_ERROR_WANT_WRITE: c_int = 3;
const SSL_ERROR_ZERO_RETURN: c_int = 6;
const NID_COMMON_NAME: c_int = 13;

type VerifyCb = extern "C" fn(c_int, *mut c_void) -> c_int;

extern "C" fn accept_self_signed_peer(_preverify_ok: c_int, _ctx: *mut c_void) -> c_int {
    // KDE Connect uses self-signed X.509 certificates; verification happens immediately
    // after the handshake by checking CN == deviceId and (if paired) exact DER pin match.
    1
}

struct OpenSslFns {
    _ssl_h: *mut c_void,
    _crypto_h: *mut c_void,
    tls_server_method: unsafe extern "C" fn() -> *const c_void,
    tls_client_method: unsafe extern "C" fn() -> *const c_void,
    ctx_new: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    ctx_free: unsafe extern "C" fn(*mut c_void),
    ctx_ctrl: unsafe extern "C" fn(*mut c_void, c_int, libc::c_long, *mut c_void) -> libc::c_long,
    ctx_use_cert_file: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_int,
    ctx_use_key_file: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_int,
    ctx_set_verify: unsafe extern "C" fn(*mut c_void, c_int, Option<VerifyCb>),
    ssl_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    ssl_free: unsafe extern "C" fn(*mut c_void),
    ssl_set_fd: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    ssl_accept: unsafe extern "C" fn(*mut c_void) -> c_int,
    ssl_connect: unsafe extern "C" fn(*mut c_void) -> c_int,
    ssl_read: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
    ssl_write: unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int,
    ssl_shutdown: unsafe extern "C" fn(*mut c_void) -> c_int,
    ssl_get_error: unsafe extern "C" fn(*const c_void, c_int) -> c_int,
    ssl_pending: unsafe extern "C" fn(*const c_void) -> c_int,
    ssl_get_peer_cert: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    x509_free: unsafe extern "C" fn(*mut c_void),
    i2d_x509: unsafe extern "C" fn(*mut c_void, *mut *mut u8) -> c_int,
    x509_get_subject_name: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    x509_name_get_text_by_nid: unsafe extern "C" fn(*mut c_void, c_int, *mut c_char, c_int) -> c_int,
    x509_get_x509_pubkey: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    i2d_x509_pubkey: unsafe extern "C" fn(*mut c_void, *mut *mut u8) -> c_int,
    bio_new_mem_buf: unsafe extern "C" fn(*const c_void, c_int) -> *mut c_void,
    bio_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    pem_read_bio_x509:
        unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut c_void, *mut c_void) -> *mut c_void,
    crypto_free: unsafe extern "C" fn(*mut c_void, *const c_char, c_int),
}

// SAFETY: OpenSSL 3 library function pointers are immutable and thread-safe once loaded.
unsafe impl Send for OpenSslFns {}
unsafe impl Sync for OpenSslFns {}

static OPENSSL: OnceLock<Result<OpenSslFns, String>> = OnceLock::new();

fn openssl() -> Result<&'static OpenSslFns, String> {
    OPENSSL
        .get_or_init(|| unsafe {
            let crypto_h = libc::dlopen(c"libcrypto.so.3".as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL);
            if crypto_h.is_null() {
                return Err("libcrypto.so.3 not available".into());
            }
            let ssl_h = libc::dlopen(c"libssl.so.3".as_ptr(), libc::RTLD_LAZY);
            if ssl_h.is_null() {
                libc::dlclose(crypto_h);
                return Err("libssl.so.3 not available".into());
            }
            macro_rules! sym {
                ($h:expr, $name:expr, $ty:ty) => {{
                    let p = libc::dlsym($h, $name.as_ptr());
                    if p.is_null() {
                        return Err(format!("missing OpenSSL symbol {:?}", $name));
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }
            let peer_sym = {
                let p = libc::dlsym(ssl_h, c"SSL_get1_peer_certificate".as_ptr());
                if !p.is_null() {
                    p
                } else {
                    let p2 = libc::dlsym(ssl_h, c"SSL_get_peer_certificate".as_ptr());
                    if p2.is_null() {
                        return Err("missing SSL_get1_peer_certificate".into());
                    }
                    p2
                }
            };
            Ok(OpenSslFns {
                _ssl_h: ssl_h,
                _crypto_h: crypto_h,
                tls_server_method: sym!(
                    ssl_h,
                    c"TLS_server_method",
                    unsafe extern "C" fn() -> *const c_void
                ),
                tls_client_method: sym!(
                    ssl_h,
                    c"TLS_client_method",
                    unsafe extern "C" fn() -> *const c_void
                ),
                ctx_new: sym!(
                    ssl_h,
                    c"SSL_CTX_new",
                    unsafe extern "C" fn(*const c_void) -> *mut c_void
                ),
                ctx_free: sym!(ssl_h, c"SSL_CTX_free", unsafe extern "C" fn(*mut c_void)),
                ctx_ctrl: sym!(
                    ssl_h,
                    c"SSL_CTX_ctrl",
                    unsafe extern "C" fn(*mut c_void, c_int, libc::c_long, *mut c_void) -> libc::c_long
                ),
                ctx_use_cert_file: sym!(
                    ssl_h,
                    c"SSL_CTX_use_certificate_file",
                    unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_int
                ),
                ctx_use_key_file: sym!(
                    ssl_h,
                    c"SSL_CTX_use_PrivateKey_file",
                    unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_int
                ),
                ctx_set_verify: sym!(
                    ssl_h,
                    c"SSL_CTX_set_verify",
                    unsafe extern "C" fn(*mut c_void, c_int, Option<VerifyCb>)
                ),
                ssl_new: sym!(
                    ssl_h,
                    c"SSL_new",
                    unsafe extern "C" fn(*mut c_void) -> *mut c_void
                ),
                ssl_free: sym!(ssl_h, c"SSL_free", unsafe extern "C" fn(*mut c_void)),
                ssl_set_fd: sym!(
                    ssl_h,
                    c"SSL_set_fd",
                    unsafe extern "C" fn(*mut c_void, c_int) -> c_int
                ),
                ssl_accept: sym!(
                    ssl_h,
                    c"SSL_accept",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                ssl_connect: sym!(
                    ssl_h,
                    c"SSL_connect",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                ssl_read: sym!(
                    ssl_h,
                    c"SSL_read",
                    unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int
                ),
                ssl_write: sym!(
                    ssl_h,
                    c"SSL_write",
                    unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int
                ),
                ssl_shutdown: sym!(
                    ssl_h,
                    c"SSL_shutdown",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                ssl_get_error: sym!(
                    ssl_h,
                    c"SSL_get_error",
                    unsafe extern "C" fn(*const c_void, c_int) -> c_int
                ),
                ssl_pending: sym!(
                    ssl_h,
                    c"SSL_pending",
                    unsafe extern "C" fn(*const c_void) -> c_int
                ),
                ssl_get_peer_cert: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*const c_void) -> *mut c_void,
                >(peer_sym),
                x509_free: sym!(crypto_h, c"X509_free", unsafe extern "C" fn(*mut c_void)),
                i2d_x509: sym!(
                    crypto_h,
                    c"i2d_X509",
                    unsafe extern "C" fn(*mut c_void, *mut *mut u8) -> c_int
                ),
                x509_get_subject_name: sym!(
                    crypto_h,
                    c"X509_get_subject_name",
                    unsafe extern "C" fn(*const c_void) -> *mut c_void
                ),
                x509_name_get_text_by_nid: sym!(
                    crypto_h,
                    c"X509_NAME_get_text_by_NID",
                    unsafe extern "C" fn(*mut c_void, c_int, *mut c_char, c_int) -> c_int
                ),
                x509_get_x509_pubkey: sym!(
                    crypto_h,
                    c"X509_get_X509_PUBKEY",
                    unsafe extern "C" fn(*const c_void) -> *mut c_void
                ),
                i2d_x509_pubkey: sym!(
                    crypto_h,
                    c"i2d_X509_PUBKEY",
                    unsafe extern "C" fn(*mut c_void, *mut *mut u8) -> c_int
                ),
                bio_new_mem_buf: sym!(
                    crypto_h,
                    c"BIO_new_mem_buf",
                    unsafe extern "C" fn(*const c_void, c_int) -> *mut c_void
                ),
                bio_free: sym!(
                    crypto_h,
                    c"BIO_free",
                    unsafe extern "C" fn(*mut c_void) -> c_int
                ),
                pem_read_bio_x509: sym!(
                    crypto_h,
                    c"PEM_read_bio_X509",
                    unsafe extern "C" fn(
                        *mut c_void,
                        *mut *mut c_void,
                        *mut c_void,
                        *mut c_void,
                    ) -> *mut c_void
                ),
                crypto_free: sym!(
                    crypto_h,
                    c"CRYPTO_free",
                    unsafe extern "C" fn(*mut c_void, *const c_char, c_int)
                ),
            })
        })
        .as_ref()
        .map_err(|e| e.clone())
}

unsafe fn extract_x509_info(fns: &OpenSslFns, x509: *mut c_void) -> (Vec<u8>, Vec<u8>, Option<String>) {
    // 1. Certificate DER
    let mut der_ptr: *mut u8 = std::ptr::null_mut();
    let der_len = (fns.i2d_x509)(x509, &mut der_ptr);
    let cert_der = if der_len > 0 && !der_ptr.is_null() {
        let slice = std::slice::from_raw_parts(der_ptr, der_len as usize).to_vec();
        (fns.crypto_free)(der_ptr.cast(), std::ptr::null(), 0);
        slice
    } else {
        Vec::new()
    };

    // 2. SubjectPublicKeyInfo DER (hashed by both phone and desktop for pairing key)
    let pubkey = (fns.x509_get_x509_pubkey)(x509);
    let spki_der = if !pubkey.is_null() {
        let mut pk_ptr: *mut u8 = std::ptr::null_mut();
        let pk_len = (fns.i2d_x509_pubkey)(pubkey, &mut pk_ptr);
        if pk_len > 0 && !pk_ptr.is_null() {
            let slice = std::slice::from_raw_parts(pk_ptr, pk_len as usize).to_vec();
            (fns.crypto_free)(pk_ptr.cast(), std::ptr::null(), 0);
            slice
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // 3. Common Name (deviceId)
    let subj = (fns.x509_get_subject_name)(x509);
    let cn = if !subj.is_null() {
        let mut buf = [0u8; 256];
        let n = (fns.x509_name_get_text_by_nid)(
            subj,
            NID_COMMON_NAME,
            buf.as_mut_ptr().cast(),
            buf.len() as c_int,
        );
        if n > 0 {
            let end = (n as usize).min(buf.len() - 1);
            Some(String::from_utf8_lossy(&buf[..end]).into_owned())
        } else {
            None
        }
    } else {
        None
    };

    (cert_der, spki_der, cn)
}

/// Parsed X.509 certificate DER, SPKI DER, and optional Common Name.
pub type PemCertInfo = (Vec<u8>, Vec<u8>, Option<String>);

pub fn parse_pem_cert_info(pem_bytes: &[u8]) -> Result<PemCertInfo, String> {
    let fns = openssl()?;
    unsafe {
        let bio = (fns.bio_new_mem_buf)(pem_bytes.as_ptr().cast(), pem_bytes.len() as c_int);
        if bio.is_null() {
            return Err("BIO_new_mem_buf failed".into());
        }
        let x509 = (fns.pem_read_bio_x509)(
            bio,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        (fns.bio_free)(bio);
        if x509.is_null() {
            return Err("failed to parse X.509 PEM certificate".into());
        }
        let info = extract_x509_info(fns, x509);
        (fns.x509_free)(x509);
        Ok(info)
    }
}

#[derive(Debug, Clone)]
pub struct CertBundle {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    #[allow(dead_code)]
    pub cert_der: Vec<u8>,
    pub spki_der: Vec<u8>,
    pub fingerprint: String,
}

/// Ensure persistent self-signed X.509 EC P-256 certificate + key exist for `device_id`.
pub fn ensure_identity_cert(dir: &Path, device_id: &str) -> Result<CertBundle, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create cert dir failed: {e}"))?;
    // The private key is written by `openssl` with the process umask before we chmod it, so
    // the folder itself must keep other local users out (it holds key.pem + pinned certs).
    if let Ok(md) = fs::symlink_metadata(dir) {
        if md.is_dir() && md.permissions().mode() & 0o077 != 0 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");

    // Serialize concurrent cert generation across threads/processes to eliminate TOCTOU races.
    let lock_path = dir.join(".cert.lock");
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| format!("open cert lock failed: {e}"))?;
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: Valid open file descriptor locked exclusively for the scope of cert init.
        if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "flock cert lock failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    let need_gen = !(cert_path.exists()
        && key_path.exists()
        && matches!(
            fs::read(&cert_path).ok().and_then(|b| parse_pem_cert_info(&b).ok()),
            Some((der, spki, Some(cn))) if !der.is_empty() && !spki.is_empty() && cn == device_id
        ));

    if need_gen {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_cert = dir.join(format!(".cert.pem.tmp.{pid}.{seq}"));
        let tmp_key = dir.join(format!(".key.pem.tmp.{pid}.{seq}"));
        // Pre-create private temp files with O_CREAT|O_EXCL and strict mode 0o600 before openssl writes.
        let _ = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_key)
            .map_err(|e| format!("create private tmp key failed: {e}"))?;
        let _ = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_cert)
            .map_err(|e| format!("create private tmp cert failed: {e}"))?;
        let subj = format!("/CN={device_id}/O=NFUA OS/OU=Phone Link");
        let status = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-sha256",
                "-days",
                "3650",
                "-subj",
                &subj,
                "-keyout",
            ])
            .arg(&tmp_key)
            .arg("-out")
            .arg(&tmp_cert)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| {
                let _ = fs::remove_file(&tmp_key);
                let _ = fs::remove_file(&tmp_cert);
                format!("openssl req failed: {e}")
            })?;
        if !status.status.success() {
            let _ = fs::remove_file(&tmp_key);
            let _ = fs::remove_file(&tmp_cert);
            let err = String::from_utf8_lossy(&status.stderr);
            return Err(format!("openssl cert generation failed: {}", err.trim()));
        }
        let _ = fs::set_permissions(&tmp_key, fs::Permissions::from_mode(0o600));
        let _ = fs::set_permissions(&tmp_cert, fs::Permissions::from_mode(0o644));
        fs::rename(&tmp_key, &key_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_key);
            let _ = fs::remove_file(&tmp_cert);
            format!("rename key.pem: {e}")
        })?;
        fs::rename(&tmp_cert, &cert_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_cert);
            format!("rename cert.pem: {e}")
        })?;
    }
    drop(lock_file);

    let pem_bytes = fs::read(&cert_path).map_err(|e| format!("read cert.pem: {e}"))?;
    let (cert_der, spki_der, _) = parse_pem_cert_info(&pem_bytes)?;
    let fingerprint = model::format_fingerprint(&model::sha256(&cert_der));
    Ok(CertBundle {
        cert_path,
        key_path,
        cert_der,
        spki_der,
        fingerprint,
    })
}

pub fn pinned_cert_path(dir: &Path, device_id: &str) -> PathBuf {
    let safe_id: String = device_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    dir.join("certs").join(format!("{safe_id}.der"))
}

pub fn save_pinned_cert(dir: &Path, device_id: &str, der: &[u8]) -> Result<(), String> {
    if der.is_empty() {
        return Err("refusing to pin empty peer certificate".into());
    }
    let p = pinned_cert_path(dir, device_id);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("der.tmp");
    fs::write(&tmp, der).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

pub fn load_pinned_cert(dir: &Path, device_id: &str) -> Option<Vec<u8>> {
    fs::read(pinned_cert_path(dir, device_id))
        .ok()
        .filter(|b| !b.is_empty())
}

pub fn remove_pinned_cert(dir: &Path, device_id: &str) {
    let _ = fs::remove_file(pinned_cert_path(dir, device_id));
}

/// Mutual-TLS wrapped `TcpStream` backed by `libssl.so.3`.
pub struct TlsStream {
    ssl: *mut c_void,
    ctx: *mut c_void,
    stream: TcpStream,
    peer_cert_der: Vec<u8>,
    peer_spki_der: Vec<u8>,
    peer_cn: Option<String>,
}

// SAFETY: A `TlsStream` owns its `SSL*`, `SSL_CTX*`, and `TcpStream` exclusively
// and is never shared across threads simultaneously.
unsafe impl Send for TlsStream {}

impl TlsStream {
    fn setup(stream: TcpStream, bundle: &CertBundle, is_server: bool) -> Result<Self, String> {
        Self::setup_with_timeout(stream, bundle, is_server, TLS_HANDSHAKE_DEADLINE)
    }

    pub(crate) fn setup_with_timeout(
        stream: TcpStream,
        bundle: &CertBundle,
        is_server: bool,
        timeout: std::time::Duration,
    ) -> Result<Self, String> {
        let fns = openssl()?;
        let cert_c = CString::new(bundle.cert_path.to_string_lossy().as_bytes())
            .map_err(|_| "invalid cert path".to_string())?;
        let key_c = CString::new(bundle.key_path.to_string_lossy().as_bytes())
            .map_err(|_| "invalid key path".to_string())?;

        unsafe {
            let method = if is_server {
                (fns.tls_server_method)()
            } else {
                (fns.tls_client_method)()
            };
            let ctx = (fns.ctx_new)(method);
            if ctx.is_null() {
                return Err("SSL_CTX_new failed".into());
            }
            if (fns.ctx_ctrl)(ctx, SSL_CTRL_SET_MIN_PROTO_VERSION, TLS1_2_VERSION, std::ptr::null_mut()) != 1 {
                (fns.ctx_free)(ctx);
                return Err("SSL_CTX_set_min_proto_version(TLS1.2) failed".into());
            }
            if (fns.ctx_use_cert_file)(ctx, cert_c.as_ptr(), SSL_FILETYPE_PEM) != 1 {
                (fns.ctx_free)(ctx);
                return Err("SSL_CTX_use_certificate_file failed".into());
            }
            if (fns.ctx_use_key_file)(ctx, key_c.as_ptr(), SSL_FILETYPE_PEM) != 1 {
                (fns.ctx_free)(ctx);
                return Err("SSL_CTX_use_PrivateKey_file failed".into());
            }
            let verify_flags = if is_server {
                SSL_VERIFY_PEER | SSL_VERIFY_FAIL_IF_NO_PEER_CERT
            } else {
                SSL_VERIFY_PEER
            };
            (fns.ctx_set_verify)(ctx, verify_flags, Some(accept_self_signed_peer));

            let ssl = (fns.ssl_new)(ctx);
            if ssl.is_null() {
                (fns.ctx_free)(ctx);
                return Err("SSL_new failed".into());
            }
            let raw_fd = stream.as_raw_fd();
            if (fns.ssl_set_fd)(ssl, raw_fd) != 1 {
                (fns.ssl_free)(ssl);
                (fns.ctx_free)(ctx);
                return Err("SSL_set_fd failed".into());
            }

            // Enforce a strict total wall-clock deadline across non-blocking TLS handshake rounds.
            let _ = stream.set_nonblocking(true);
            let deadline = std::time::Instant::now() + timeout;
            loop {
                let rc = if is_server {
                    (fns.ssl_accept)(ssl)
                } else {
                    (fns.ssl_connect)(ssl)
                };
                if rc == 1 {
                    break;
                }
                let err = (fns.ssl_get_error)(ssl, rc);
                let events = match err {
                    SSL_ERROR_WANT_READ => libc::POLLIN,
                    SSL_ERROR_WANT_WRITE => libc::POLLOUT,
                    _ => {
                        (fns.ssl_free)(ssl);
                        (fns.ctx_free)(ctx);
                        return Err(format!("TLS handshake failed (SSL_get_error={err})"));
                    }
                };
                let now = std::time::Instant::now();
                if now >= deadline {
                    (fns.ssl_free)(ssl);
                    (fns.ctx_free)(ctx);
                    return Err("TLS handshake timed out".into());
                }
                let rem_ms = (deadline - now).as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd: raw_fd,
                    events,
                    revents: 0,
                };
                let prc = libc::poll(&mut pfd, 1, rem_ms);
                if prc == 0 {
                    (fns.ssl_free)(ssl);
                    (fns.ctx_free)(ctx);
                    return Err("TLS handshake timed out".into());
                }
                if prc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    (fns.ssl_free)(ssl);
                    (fns.ctx_free)(ctx);
                    return Err("TLS handshake poll failed".into());
                }
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                    && (pfd.revents & events) == 0
                {
                    (fns.ssl_free)(ssl);
                    (fns.ctx_free)(ctx);
                    return Err("TLS handshake peer closed".into());
                }
            }
            let _ = stream.set_nonblocking(false);

            let peer_x509 = (fns.ssl_get_peer_cert)(ssl);
            if peer_x509.is_null() {
                (fns.ssl_shutdown)(ssl);
                (fns.ssl_free)(ssl);
                (fns.ctx_free)(ctx);
                return Err("peer did not present an X.509 certificate".into());
            }
            let (peer_cert_der, peer_spki_der, peer_cn) = extract_x509_info(fns, peer_x509);
            (fns.x509_free)(peer_x509);
            if peer_cert_der.is_empty() || peer_spki_der.is_empty() {
                (fns.ssl_shutdown)(ssl);
                (fns.ssl_free)(ssl);
                (fns.ctx_free)(ctx);
                return Err("peer certificate missing DER or SPKI".into());
            }

            Ok(Self {
                ssl,
                ctx,
                stream,
                peer_cert_der,
                peer_spki_der,
                peer_cn,
            })
        }
    }

    /// Upgrade an accepted or dialed TCP stream as TLS Server (mutual auth required).
    pub fn accept(stream: TcpStream, bundle: &CertBundle) -> Result<Self, String> {
        Self::setup(stream, bundle, true)
    }

    /// Upgrade an accepted or dialed TCP stream as TLS Client (presenting our cert).
    pub fn connect(stream: TcpStream, bundle: &CertBundle) -> Result<Self, String> {
        Self::setup(stream, bundle, false)
    }

    pub fn raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.stream.local_addr()
    }

    pub fn set_nonblocking(&self, nb: bool) -> io::Result<()> {
        self.stream.set_nonblocking(nb)
    }

    pub fn peer_cert_der(&self) -> &[u8] {
        &self.peer_cert_der
    }

    pub fn peer_spki_der(&self) -> &[u8] {
        &self.peer_spki_der
    }

    pub fn peer_common_name(&self) -> Option<&str> {
        self.peer_cn.as_deref()
    }

    pub fn pending(&self) -> usize {
        let Ok(fns) = openssl() else { return 0 };
        unsafe { (fns.ssl_pending)(self.ssl).max(0) as usize }
    }

    /// Non-blocking aware read returning `Ok(0)` on clean EOF, `Err(WouldBlock)` if no data ready.
    pub fn read_nb(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let fns = openssl().map_err(io::Error::other)?;
        let max_len = buf.len().min(i32::MAX as usize) as c_int;
        let rc = unsafe { (fns.ssl_read)(self.ssl, buf.as_mut_ptr().cast(), max_len) };
        if rc > 0 {
            return Ok(rc as usize);
        }
        let err = unsafe { (fns.ssl_get_error)(self.ssl, rc) };
        match err {
            SSL_ERROR_WANT_READ | SSL_ERROR_WANT_WRITE => {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
            SSL_ERROR_ZERO_RETURN => Ok(0),
            _ => {
                if rc == 0 {
                    Ok(0)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("SSL_read error {err}"),
                    ))
                }
            }
        }
    }

    /// Write all bytes (briefly polling the socket on `WANT_WRITE`/`WANT_READ` if non-blocking).
    pub fn write_all_nb(&mut self, mut data: &[u8]) -> io::Result<()> {
        let fns = openssl().map_err(io::Error::other)?;
        while !data.is_empty() {
            let chunk = data.len().min(i32::MAX as usize) as c_int;
            let rc = unsafe { (fns.ssl_write)(self.ssl, data.as_ptr().cast(), chunk) };
            if rc > 0 {
                data = &data[rc as usize..];
                continue;
            }
            let err = unsafe { (fns.ssl_get_error)(self.ssl, rc) };
            if err == SSL_ERROR_WANT_WRITE || err == SSL_ERROR_WANT_READ {
                let mut pfd = libc::pollfd {
                    fd: self.stream.as_raw_fd(),
                    events: if err == SSL_ERROR_WANT_WRITE {
                        libc::POLLOUT
                    } else {
                        libc::POLLIN
                    },
                    revents: 0,
                };
                let prc = unsafe { libc::poll(&mut pfd, 1, 5000) };
                if prc <= 0 {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "TLS write timeout"));
                }
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("SSL_write error {err}"),
            ));
        }
        Ok(())
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_nb(buf)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all_nb(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for TlsStream {
    fn drop(&mut self) {
        if let Ok(fns) = openssl() {
            unsafe {
                let _ = (fns.ssl_shutdown)(self.ssl);
                (fns.ssl_free)(self.ssl);
                (fns.ctx_free)(self.ctx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn test_cert_generation_and_mutual_tls_handshake() {
        let base = std::env::temp_dir().join(format!(
            "nfua-phonelink-tls-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        let id_a = "0123456789abcdef0123456789abcdef";
        let id_b = "fedcba9876543210fedcba9876543210";

        let bundle_a = ensure_identity_cert(&dir_a, id_a).expect("cert a");
        let bundle_b = ensure_identity_cert(&dir_b, id_b).expect("cert b");
        assert!(!bundle_a.cert_der.is_empty());
        assert!(!bundle_a.spki_der.is_empty());
        assert_eq!(bundle_a.fingerprint.len(), 95); // 32 hex pairs + 31 colons
        // The folder holding key.pem must be private (openssl writes the key with the umask).
        let dir_mode = fs::metadata(&dir_a).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "cert dir mode {dir_mode:o}");
        let key_mode = fs::metadata(&bundle_a.key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(key_mode, 0o600, "key mode {key_mode:o}");

        // Mutual TLS loopback test
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let b_srv = bundle_a.clone();
        let srv = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut tls = TlsStream::accept(sock, &b_srv).expect("TLS accept");
            assert_eq!(tls.peer_common_name(), Some(id_b));
            let mut buf = [0u8; 64];
            let n = tls.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"hello-kdeconnect\n");
            tls.write_all(b"pong-kdeconnect\n").unwrap();
            (tls.peer_cert_der().to_vec(), tls.peer_spki_der().to_vec())
        });

        let client_sock = TcpStream::connect(addr).unwrap();
        let mut client_tls = TlsStream::connect(client_sock, &bundle_b).expect("TLS connect");
        assert_eq!(client_tls.peer_common_name(), Some(id_a));
        assert_eq!(client_tls.peer_cert_der(), bundle_a.cert_der.as_slice());
        client_tls.write_all(b"hello-kdeconnect\n").unwrap();
        let mut resp = [0u8; 64];
        let n = client_tls.read(&mut resp).unwrap();
        assert_eq!(&resp[..n], b"pong-kdeconnect\n");

        let (seen_b_der, seen_b_spki) = srv.join().unwrap();
        assert_eq!(seen_b_der, bundle_b.cert_der);
        assert_eq!(seen_b_spki, bundle_b.spki_der);

        // Verification key matches identically on both peers
        let ts = 1700000000u64;
        let k_a = model::pairing_verification_key(&bundle_a.spki_der, &seen_b_spki, ts);
        let k_b = model::pairing_verification_key(&bundle_b.spki_der, client_tls.peer_spki_der(), ts);
        assert_eq!(k_a, k_b);
        assert_eq!(k_a.len(), 8);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_concurrent_ensure_identity_cert_is_race_free() {
        let dir = std::env::temp_dir().join(format!("nfua-pl-tls-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let id = model::new_device_id();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let d = dir.clone();
            let id_c = id.clone();
            handles.push(std::thread::spawn(move || ensure_identity_cert(&d, &id_c).unwrap()));
        }
        let bundles: Vec<CertBundle> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for b in &bundles[1..] {
            assert_eq!(b.cert_der, bundles[0].cert_der, "all concurrent callers must converge on one cert");
            assert_eq!(b.fingerprint, bundles[0].fingerprint);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_tls_handshake_wall_clock_deadline_aborts_silent_peer() {
        let dir = std::env::temp_dir().join(format!("nfua-pl-tls-deadline-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let id = model::new_device_id();
        let bundle = ensure_identity_cert(&dir, &id).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let holder = std::thread::spawn(move || {
            // Accept and stay silent without sending TLS ClientHello/ServerHello.
            let _silent = listener.accept().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(600));
        });
        let cli = TcpStream::connect(addr).unwrap();
        let t0 = std::time::Instant::now();
        let res = TlsStream::setup_with_timeout(
            cli,
            &bundle,
            false,
            std::time::Duration::from_millis(150),
        );
        assert!(res.is_err(), "silent peer must time out at handshake deadline");
        assert!(t0.elapsed() < std::time::Duration::from_millis(500));
        let _ = holder.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
