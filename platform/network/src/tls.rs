//! Native TLS uses makepad-os-net by default. Its client prefers TLS 1.3
//! and accepts TLS 1.2 with ECDHE and AES-GCM or ChaCha20-Poly1305.
//! Its server accepts P-256 identities, including PEM chains, and supports
//! TLS 1.2 ECDHE-ECDSA clients. With default features disabled the platform
//! provides TLS (SecureTransport, OpenSSL or Schannel). Serving RSA private
//! keys requires the OpenSSL backend.
//!
//! The identity is three files in one directory: `tls-key.x963` (the P-256
//! key as 04||X||Y||d, readable only by its owner), `tls-cert.der` (the
//! self-signed certificate built by [`x509`]) and `tls-fingerprint.txt`
//! (lowercase hex SHA-256 of the certificate: the pin clients record).
//!
//! Clients connect with [`crate::SocketStream::connect_capture`], which runs
//! the client stack without CA validation and returns the server
//! certificate (DER). Fleet clients check it against the fleet root
//! (`crate::fleet::id`); the remote tunnel pins it ssh-style with
//! [`KnownHosts`] (first contact; a change is refused).
//!
//! [`crate::SocketStream::connect_capture_resuming`] opens a second
//! connection that resumes an earlier one's TLS session (FTPS data
//! channels need it). Schannel does not resume sessions of servers without
//! the extended master secret (RFC 7627); that connection fails with
//! `Unsupported` rather than going on unresumed.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::digest::sha256_hash;

#[cfg(any(
    makepad_os, feature = "pure-rust-tls", feature = "makepados",
    target_os = "linux", target_os = "macos", target_os = "ios", target_os = "tvos",
    target_os = "windows",
))]
#[path = "tls_engine.rs"]
pub(crate) mod engine;
#[cfg(any(
    makepad_os, feature = "pure-rust-tls", feature = "makepados",
    target_os = "linux", target_os = "macos", target_os = "ios", target_os = "tvos",
    target_os = "windows",
))]
pub use engine::TlsEngine;

#[cfg(all(test, not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")), any(target_os = "linux", target_os = "macos", target_os = "windows")))]
#[path = "tls_interop.rs"]
mod interop;

pub const KEY_FILE: &str = "tls-key.x963";
pub const CERT_FILE: &str = "tls-cert.der";
pub const FINGERPRINT_FILE: &str = "tls-fingerprint.txt";

/// A P-256 private key in X9.63 form: 0x04 || X || Y || d.
pub const X963_KEY_LEN: usize = 97;

fn invalid_data(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: the byte is exclusively borrowed. A volatile store keeps the erase.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

/// PEM text and decoded DER can hold private keys, including on a parse error.
struct SecretBytes(Vec<u8>);

impl Drop for SecretBytes {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

pub mod pem {
    use super::{invalid_data, SecretBytes};
    use makepad_base64::{base64_decode, base64_encode, BASE64_STANDARD};
    use std::io;

    fn unbase64(body: &[u8]) -> io::Result<Vec<u8>> {
        // The workspace decoder also accepts URL-safe characters and embedded '='.
        // PEM uses the standard alphabet, terminal padding and zero unused bits.
        let data = body.strip_suffix(b"==").or_else(|| body.strip_suffix(b"=")).unwrap_or(body);
        let mask = match body.len() - data.len() { 2 => 15, 1 => 3, _ => 0 };
        let last = data.last().and_then(|b| BASE64_STANDARD.iter().position(|x| x == b));
        if body.len() % 4 != 0
            || !data.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
            || (mask != 0 && !last.is_some_and(|n| n & mask == 0))
        {
            return Err(invalid_data("invalid PEM base64"));
        }
        base64_decode(body).map_err(|_| invalid_data("invalid PEM base64"))
    }

    pub(super) fn blocks(
        text: &[u8], mut visit: impl FnMut(&str, &mut Vec<u8>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut lines = text.split(|b| *b == b'\n').map(|line| line.strip_suffix(b"\r").unwrap_or(line));
        while let Some(line) = lines.next() {
            let Some(label) = line.strip_prefix(b"-----BEGIN ").and_then(|s| s.strip_suffix(b"-----")) else { continue };
            if label.is_empty() || !label.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                return Err(invalid_data("invalid PEM label"));
            }
            let label = std::str::from_utf8(label).map_err(|_| invalid_data("invalid PEM label"))?;
            let end = format!("-----END {label}-----");
            let mut body = SecretBytes(Vec::new());
            loop {
                let line = lines.next().ok_or_else(|| invalid_data("missing PEM END"))?;
                if line == end.as_bytes() { break; }
                if line.starts_with(b"-----END ") { return Err(invalid_data("mismatched PEM END label")); }
                body.0.extend(line.iter().copied().filter(|b| !b.is_ascii_whitespace()));
            }
            let mut der = SecretBytes(unbase64(&body.0)?);
            visit(label, &mut der.0)?;
        }
        Ok(())
    }

    pub fn decode(text: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut result = Vec::new();
        blocks(text, |label, der| {
            result.push((label.to_owned(), std::mem::take(der)));
            Ok(())
        }).inspect_err(|_| {
            for (_, der) in &mut result { super::wipe(der); }
        })?;
        Ok(result)
    }

    pub fn encode(label: &str, der: &[u8]) -> String {
        use std::fmt::Write;
        let mut pem = format!("-----BEGIN {label}-----\n");
        let body = SecretBytes(base64_encode(der, &BASE64_STANDARD));
        for line in body.0.chunks(64) {
            pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
            pem.push('\n');
        }
        writeln!(pem, "-----END {label}-----").unwrap();
        pem
    }
}

pub fn fingerprint(cert_der: &[u8]) -> [u8; 32] {
    sha256_hash(cert_der)
}

pub fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Hex (case-insensitive, `:` separators allowed) to exactly `N` bytes.
pub fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|b| *b != b':')
        .map(|b| (b as char).to_digit(16).map(|d| d as u8))
        .collect::<Option<Vec<u8>>>()?;
    if digits.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, pair) in digits.chunks(2).enumerate() {
        out[i] = (pair[0] << 4) | pair[1];
    }
    Some(out)
}

/// Equal-time comparison for secrets and pins.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// OS randomness: `getrandom` on MakepadOS, `/dev/urandom` on unix, `ProcessPrng` on Windows.
pub fn os_random(buf: &mut [u8]) -> io::Result<()> {
    #[cfg(makepad_os)]
    {
        extern "C" {
            fn getrandom(buf: *mut core::ffi::c_void, len: usize, flags: u32) -> isize;
        }
        let mut done = 0;
        while done < buf.len() {
            // SAFETY: `buf[done..]` is valid writable memory; MakepadOS `std_shim` exports
            // `getrandom` returning filled bytes or `-errno`.
            let n = unsafe { getrandom(buf[done..].as_mut_ptr().cast(), buf.len() - done, 0) };
            if n <= 0 {
                return Err(io::Error::new(io::ErrorKind::Other, "getrandom failed"));
            }
            done += n as usize;
        }
        Ok(())
    }
    #[cfg(all(unix, not(makepad_os)))]
    {
        fs::File::open("/dev/urandom")?.read_exact(buf)
    }
    #[cfg(windows)]
    {
        #[link(name = "bcryptprimitives", kind = "raw-dylib")]
        extern "system" {
            fn ProcessPrng(data: *mut u8, len: usize) -> i32;
        }
        // Documented to always succeed (returns TRUE).
        unsafe { ProcessPrng(buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = buf;
        Err(io::Error::new(io::ErrorKind::Unsupported, "no OS randomness on this target"))
    }
}

/// Known hosts, ssh-style: the certificate fingerprint seen for each
/// `host:port` is recorded on first contact. A later different fingerprint
/// is refused until the old pin is removed or replaced: it is reported
/// loudly, appended to `<file>.log` and kept in [`fingerprint_changes`] for
/// status displays. A file that cannot be read or holds a malformed line
/// refuses every host: it never counts as first contact.
pub struct KnownHosts {
    path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FingerprintChange {
    pub host_port: String,
    pub old: [u8; 32],
    pub new: [u8; 32],
    pub unix_time: u64,
}

fn changes() -> &'static std::sync::Mutex<Vec<FingerprintChange>> {
    static CHANGES: std::sync::OnceLock<std::sync::Mutex<Vec<FingerprintChange>>> = std::sync::OnceLock::new();
    CHANGES.get_or_init(Default::default)
}

/// Every certificate change this process has refused (newest last).
pub fn fingerprint_changes() -> Vec<FingerprintChange> {
    changes().lock().unwrap().clone()
}

impl KnownHosts {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The pin recorded for `host_port`; `None` when the file or the host's
    /// line does not exist.
    pub fn get(&self, host_port: &str) -> io::Result<Option<[u8; 32]>> {
        let (_, pin) = self.read(&host_port.to_ascii_lowercase())?;
        Ok(pin)
    }

    /// The file's text and the pin it holds for `key`. Every line must be
    /// blank, a `#` comment or `<host> <64-hex fingerprint>`.
    fn read(&self, key: &str) -> io::Result<(String, Option<[u8; 32]>)> {
        let at = |kind, why: String| io::Error::new(kind, format!("known hosts {}: {why}", self.path.display()));
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(at(e.kind(), e.to_string())),
        };
        let mut pin = None;
        for (number, line) in text.lines().enumerate() {
            let mut parts = line.split_whitespace();
            let Some(host) = parts.next().filter(|host| !host.starts_with('#')) else { continue };
            let (Some(fingerprint), None) = (parts.next().and_then(from_hex::<32>), parts.next()) else {
                return Err(at(io::ErrorKind::InvalidData, format!("line {} is not `<host> <64-hex fingerprint>`", number + 1)));
            };
            if host == key {
                pin = pin.or(Some(fingerprint));
            }
        }
        Ok((text, pin))
    }

    /// Checks `fingerprint` against the pin for `host_port`, recording it on
    /// first contact. A changed one is `PermissionDenied` (after warning) and
    /// leaves the pin as it is; a pin that cannot be read or saved is an error.
    pub fn observe(&self, host_port: &str, fingerprint: &[u8; 32]) -> io::Result<()> {
        // Connections of one process share the file and its temporary.
        static FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = FILE.lock().unwrap_or_else(|p| p.into_inner());
        let key = host_port.to_ascii_lowercase();
        let (mut text, pin) = self.read(&key)?;
        let Some(old) = pin else {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("{key} {}\n", to_hex(fingerprint)));
            let saved = || {
                if let Some(parent) = self.path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let tmp = self.path.with_extension(format!("tmp{}", std::process::id()));
                fs::write(&tmp, &text)?;
                fs::rename(&tmp, &self.path)
            };
            return saved().map_err(|e: io::Error| io::Error::new(e.kind(), format!("known hosts {}: cannot record {key}: {e}", self.path.display())));
        };
        if old == *fingerprint {
            return Ok(());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        eprintln!(
            "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
             @  WARNING: THE TLS CERTIFICATE OF {key} HAS CHANGED\n\
             @  was {}\n\
             @  now {}\n\
             @  Expected after a reinstall; otherwise something on the network\n\
             @  may be impersonating it. Refused; the pin is in {}.\n\
             @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@",
            to_hex(&old),
            to_hex(fingerprint),
            self.path.display()
        );
        let log = self.path.with_extension("log");
        let line = format!("{now} {key} refused {} -> {}\n", to_hex(&old), to_hex(fingerprint));
        let _ = fs::OpenOptions::new().create(true).append(true).open(log).and_then(|mut f| f.write_all(line.as_bytes()));
        let why = format!("server certificate fingerprint changed; remove old pin to re-trust ({key} in {})", self.path.display());
        changes().lock().unwrap().push(FingerprintChange { host_port: key, old, new: *fingerprint, unix_time: now });
        Err(io::Error::new(io::ErrorKind::PermissionDenied, why))
    }
}

fn fleet_endpoints() -> &'static std::sync::RwLock<std::collections::HashSet<String>> {
    static ENDPOINTS: std::sync::OnceLock<std::sync::RwLock<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    ENDPOINTS.get_or_init(Default::default)
}

/// Marks `host:port` as a fleet endpoint: HTTP and websocket clients reach
/// it through `crate::fleet::id::connect` (the server's fleet certificate
/// checked, this machine's proof sent).
pub fn mark_fleet_endpoint(host_port: &str) {
    fleet_endpoints().write().unwrap().insert(host_port.to_ascii_lowercase());
}

pub fn is_fleet_endpoint(host_port: &str) -> bool {
    fleet_endpoints().read().unwrap().contains(&host_port.to_ascii_lowercase())
}

/// The process's one OpenSSL setup (no exit handler): what code outside this crate that calls
/// OpenSSL itself calls first.
#[cfg(all(target_os = "linux", not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))))]
pub use crate::backend::linux::socket_stream::init_openssl;

/// Compatibility for callers which link their own OpenSSL on Linux. Resolve
/// only the library the caller already loaded, without a link dependency here.
/// The Rust TLS stack never calls this.
#[cfg(all(target_os = "linux", not(makepad_os), any(feature = "pure-rust-tls", feature = "makepados")))]
pub fn init_openssl() -> io::Result<()> {
    use std::ffi::{c_char, c_int, c_void};
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    type Init = unsafe extern "C" fn(u64, *const c_void) -> c_int;
    // SAFETY: RTLD_DEFAULT searches the process. OPENSSL_init_ssl has
    // this ABI in the caller's linked libssl.
    unsafe {
        let symbol = dlsym(std::ptr::null_mut(), c"OPENSSL_init_ssl".as_ptr());
        if symbol.is_null() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "OpenSSL is not linked"));
        }
        let init = std::mem::transmute::<*mut c_void, Init>(symbol);
        if init(0x0008_0000, std::ptr::null()) != 1 { // OPENSSL_INIT_NO_ATEXIT
            return Err(io::Error::other("OpenSSL init failed"));
        }
    }
    Ok(())
}

/// MakepadOS links no OpenSSL: there is none to set up, and a caller's TLS stops here.
#[cfg(all(target_os = "linux", makepad_os))]
pub fn init_openssl() -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "MakepadOS links no OpenSSL"))
}

/// A fresh P-256 key (X9.63).
pub fn generate_p256() -> io::Result<[u8; X963_KEY_LEN]> {
    platform::generate_p256()
}

/// Raw P-256 ECDH shared secret (the 32-byte big-endian x coordinate).
/// `key` is an X9.63 private key; `peer_point` must be an uncompressed P-256
/// point (65 bytes, 0x04 || X || Y) on the curve. No KDF is applied.
pub fn ecdh_p256(key: &[u8; X963_KEY_LEN], peer_point: &[u8]) -> io::Result<[u8; 32]> {
    if peer_point.len() != 65 || peer_point[0] != 0x04 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected an uncompressed P-256 point"));
    }
    platform::ecdh_p256(key, peer_point)
}

macro_rules! aes_ecb {
    ($name:ident, $native:ident, $key_bytes:literal) => {
        /// Keyed AES block cipher in ECB mode.
        pub struct $name(platform::$native);

        impl $name {
            pub fn new(key: &[u8; $key_bytes]) -> io::Result<Self> {
                platform::$native::new(key).map(Self)
            }

            /// Encrypts whole blocks in place. A partial block returns `InvalidInput`.
            pub fn encrypt_blocks(&mut self, blocks: &mut [u8]) -> io::Result<()> {
                if blocks.len() % 16 != 0 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                // All backends can represent this length, including EVP's signed int.
                for chunk in blocks.chunks_mut(i32::MAX as usize / 16 * 16) {
                    self.0.encrypt_blocks(chunk)?;
                }
                Ok(())
            }
        }
    };
}

aes_ecb!(Aes128Ecb, NativeAes128Ecb, 16);
aes_ecb!(Aes256Ecb, NativeAes256Ecb, 32);

/// DER ECDSA-SHA256 signature by an X9.63 P-256 key.
pub fn sign_p256_sha256(key: &[u8; X963_KEY_LEN], msg: &[u8]) -> io::Result<Vec<u8>> {
    platform::sign_p256_sha256(key, msg)
}

/// Checks a DER ECDSA-SHA256 signature against an uncompressed P-256
/// public point (65 bytes, 0x04 || X || Y).
pub fn verify_p256_sha256(point: &[u8], msg: &[u8], sig_der: &[u8]) -> bool {
    if point.len() != 65 || point[0] != 0x04 {
        return false;
    }
    platform::verify_p256_sha256(point, msg, sig_der)
}

/// r||s (32 bytes each) out of a DER ECDSA-Sig-Value.
pub fn ecdsa_raw_from_der(der: &[u8]) -> Option<[u8; 64]> {
    fn read_tlv(buf: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
        if buf.len() < 2 || buf[0] != tag {
            return None;
        }
        let (len, head) = if buf[1] < 0x80 {
            (buf[1] as usize, 2)
        } else if buf[1] == 0x81 && buf.len() >= 3 {
            (buf[2] as usize, 3)
        } else {
            return None;
        };
        let body = buf.get(head..head + len)?;
        Some((body, &buf[head + len..]))
    }
    let (seq, rest) = read_tlv(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (r, after) = read_tlv(seq, 0x02)?;
    let (s, tail) = read_tlv(after, 0x02)?;
    if !tail.is_empty() {
        return None;
    }
    let mut out = [0u8; 64];
    let (lo, hi) = out.split_at_mut(32);
    for (src, dst) in [(r, lo), (s, hi)] {
        let src = match src.iter().position(|b| *b != 0) {
            Some(i) => &src[i..],
            None => &[][..],
        };
        if src.len() > 32 {
            return None;
        }
        dst[32 - src.len()..].copy_from_slice(src);
    }
    Some(out)
}

/// Minimal DER writer for one self-signed ECDSA P-256 certificate.
pub mod x509 {
    pub(super) const OID_EC_PUBLIC_KEY: &[u8] = &[0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
    pub(super) const OID_PRIME256V1: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
    pub(super) const OID_RSA: &[u8] = &[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 1];
    const OID_ECDSA_SHA256: &[u8] = &[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
    const OID_COMMON_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
    const OID_BASIC_CONSTRAINTS: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x13];
    const OID_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x0F];
    const OID_EXT_KEY_USAGE: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x25];
    const OID_SERVER_AUTH: &[u8] = &[0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];

    pub fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(content.len() + 4);
        out.push(tag);
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else {
            let bytes = (len as u32).to_be_bytes();
            let skip = bytes.iter().take_while(|b| **b == 0).count();
            out.push(0x80 | (4 - skip) as u8);
            out.extend_from_slice(&bytes[skip..]);
        }
        out.extend_from_slice(content);
        out
    }

    fn seq(parts: &[&[u8]]) -> Vec<u8> {
        tlv(0x30, &parts.concat())
    }

    /// A non-negative INTEGER from big-endian magnitude bytes.
    pub fn uint(bytes: &[u8]) -> Vec<u8> {
        let skip = bytes.iter().take_while(|b| **b == 0).count().min(bytes.len().saturating_sub(1));
        let mut content = Vec::with_capacity(bytes.len() + 1);
        let trimmed = if bytes.is_empty() { &[0u8][..] } else { &bytes[skip..] };
        if trimmed[0] & 0x80 != 0 {
            content.push(0);
        }
        content.extend_from_slice(trimmed);
        tlv(0x02, &content)
    }

    fn bit_string(bytes: &[u8]) -> Vec<u8> {
        let mut content = Vec::with_capacity(bytes.len() + 1);
        content.push(0);
        content.extend_from_slice(bytes);
        tlv(0x03, &content)
    }

    fn name(common_name: &str) -> Vec<u8> {
        let atv = seq(&[OID_COMMON_NAME, &tlv(0x0C, common_name.as_bytes())]);
        seq(&[&tlv(0x31, &atv)])
    }

    /// SubjectPublicKeyInfo for an uncompressed P-256 point (65 bytes).
    pub fn p256_spki(point: &[u8]) -> Vec<u8> {
        seq(&[&seq(&[OID_EC_PUBLIC_KEY, OID_PRIME256V1]), &bit_string(point)])
    }

    /// The TBSCertificate: v3, issuer = subject = CN, valid 2025..2099, an
    /// end-entity TLS server key (CA false, digitalSignature, serverAuth).
    pub fn tbs_certificate(serial: &[u8; 16], common_name: &str, point: &[u8]) -> Vec<u8> {
        tbs_certificate_with(serial, common_name, point, None)
    }

    /// The fleet identity extension (non-critical, private OID 2.25.<uuid>):
    /// an OCTET STRING holding the machine's fleet credential text
    /// (`crate::fleet::id`). TLS stacks ignore it; fleet clients read it.
    pub const OID_FLEET_IDENTITY: &[u8] = &[
        0x06, 0x14, 0x69, 0x81, 0xDA, 0xEB, 0xB4, 0xD9, 0x85, 0xD6, 0xB3, 0xB1, 0xCA, 0xE5, 0xBA, 0x8B, 0xAD, 0x96, 0xA3,
        0x95, 0xDC, 0x74,
    ];

    /// [`tbs_certificate`] with an optional fleet identity extension.
    pub fn tbs_certificate_with(serial: &[u8; 16], common_name: &str, point: &[u8], fleet_identity: Option<&[u8]>) -> Vec<u8> {
        let validity = seq(&[
            &tlv(0x17, b"250101000000Z"),
            &tlv(0x18, b"20991231235959Z"),
        ]);
        let fleet = fleet_identity.map(|text| seq(&[OID_FLEET_IDENTITY, &tlv(0x04, text)]));
        tbs(serial, common_name, point, &validity, fleet.as_deref())
    }

    const OID_SUBJECT_ALT_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x1D, 0x11];

    /// An RFC 5280 time (§4.1.2.5) from unix seconds: UTCTime through 2049,
    /// GeneralizedTime from 2050.
    pub fn time(unix_secs: u64) -> Vec<u8> {
        let (y, m, d) = makepad_civil_time::to_ymd((unix_secs / 86_400) as i32);
        let s = unix_secs % 86_400;
        let hms = format!("{:02}{:02}{:02}", s / 3600, s / 60 % 60, s % 60);
        if y < 2050 {
            tlv(0x17, format!("{:02}{m:02}{d:02}{hms}Z", y % 100).as_bytes())
        } else {
            tlv(0x18, format!("{y:04}{m:02}{d:02}{hms}Z").as_bytes())
        }
    }

    /// The subjectAltName extension (non-critical): dNSName [2] and
    /// iPAddress [7] entries.
    fn subject_alt_names(names: &[super::SubjectName]) -> Vec<u8> {
        let mut general_names = Vec::new();
        for name in names {
            general_names.extend(match name {
                super::SubjectName::Dns(host) => tlv(0x82, host.as_bytes()),
                super::SubjectName::Ip(std::net::IpAddr::V4(ip)) => tlv(0x87, &ip.octets()),
                super::SubjectName::Ip(std::net::IpAddr::V6(ip)) => tlv(0x87, &ip.octets()),
            });
        }
        seq(&[OID_SUBJECT_ALT_NAME, &tlv(0x04, &tlv(0x30, &general_names))])
    }

    /// The TBSCertificate of a server browsers open by name or address: an
    /// end-entity TLS server key as in [`tbs_certificate`], whose names are in
    /// a subjectAltName (browsers ignore the CN), valid from `not_before` to
    /// `not_after` (unix seconds). Apple platforms refuse a server
    /// certificate without the names or valid for over 825 days.
    pub fn tbs_certificate_for_names(
        serial: &[u8; 16],
        common_name: &str,
        point: &[u8],
        not_before: u64,
        not_after: u64,
        names: &[super::SubjectName],
    ) -> Vec<u8> {
        let validity = seq(&[&time(not_before), &time(not_after)]);
        tbs(serial, common_name, point, &validity, Some(&subject_alt_names(names)))
    }

    fn tbs(serial: &[u8; 16], common_name: &str, point: &[u8], validity: &[u8], extra_extension: Option<&[u8]>) -> Vec<u8> {
        let mut serial = *serial;
        serial[0] &= 0x7F; // positive
        serial[0] |= 0x01; // and never zero-led
        let version = tlv(0xA0, &tlv(0x02, &[2]));
        let critical = [0x01, 0x01, 0xFF];
        let basic = seq(&[OID_BASIC_CONSTRAINTS, &critical, &tlv(0x04, &seq(&[]))]);
        let key_usage = seq(&[OID_KEY_USAGE, &critical, &tlv(0x04, &[0x03, 0x02, 0x07, 0x80])]);
        let eku = seq(&[OID_EXT_KEY_USAGE, &tlv(0x04, &seq(&[OID_SERVER_AUTH]))]);
        let mut exts: Vec<&[u8]> = vec![&basic, &key_usage, &eku];
        if let Some(extra) = extra_extension {
            exts.push(extra);
        }
        let extensions = tlv(0xA3, &seq(&exts));
        seq(&[
            &version,
            &uint(&serial),
            &seq(&[OID_ECDSA_SHA256]),
            &name(common_name),
            validity,
            &name(common_name),
            &p256_spki(point),
            &extensions,
        ])
    }

    /// The signed certificate around a TBS and its DER ECDSA signature.
    pub fn certificate(tbs: &[u8], signature_der: &[u8]) -> Vec<u8> {
        seq(&[tbs, &seq(&[OID_ECDSA_SHA256]), &bit_string(signature_der)])
    }

    /// ECDSA-Sig-Value from a raw r||s (64 bytes for P-256).
    pub fn ecdsa_sig_from_raw(raw: &[u8]) -> Vec<u8> {
        let (r, s) = raw.split_at(raw.len() / 2);
        seq(&[&uint(r), &uint(s)])
    }

    /// One DER TLV: (tag, content, rest). Definite lengths up to 4 bytes.
    pub fn read_tlv(buf: &[u8]) -> Option<(u8, &[u8], &[u8])> {
        let (&tag, rest) = buf.split_first()?;
        let (&first, mut rest) = rest.split_first()?;
        let len = if first < 0x80 {
            first as usize
        } else {
            let n = (first & 0x7F) as usize;
            if n == 0 || n > 4 || rest.len() < n {
                return None;
            }
            let len = rest[..n].iter().fold(0usize, |acc, b| (acc << 8) | *b as usize);
            rest = &rest[n..];
            len
        };
        if rest.len() < len {
            return None;
        }
        Some((tag, &rest[..len], &rest[len..]))
    }

    /// What a fleet client needs from a server's leaf certificate: its
    /// P-256 public point (from the SubjectPublicKeyInfo, parsed by
    /// position, never searched for) and the fleet identity extension's
    /// content, when there is one.
    pub fn leaf_point_and_fleet_identity(der: &[u8]) -> Option<([u8; 65], Option<Vec<u8>>)> {
        let (0x30, cert, _) = read_tlv(der)? else { return None };
        let (0x30, tbs, _) = read_tlv(cert)? else { return None };
        let mut fields = Vec::new();
        let mut rest = tbs;
        while !rest.is_empty() {
            let (tag, content, next) = read_tlv(rest)?;
            fields.push((tag, content));
            rest = next;
        }
        // version [0], serial, signature alg, issuer, validity, subject, spki, ...
        let skip = usize::from(fields.first()?.0 == 0xA0);
        let (0x30, spki) = *fields.get(skip + 5)? else { return None };
        let (0x30, _alg, after) = read_tlv(spki)? else { return None };
        let (0x03, bits, _) = read_tlv(after)? else { return None };
        if bits.len() != 66 || bits[0] != 0 || bits[1] != 0x04 {
            return None;
        }
        let mut point = [0u8; 65];
        point.copy_from_slice(&bits[1..]);
        let mut fleet = None;
        if let Some((_, exts)) = fields.iter().find(|(tag, _)| *tag == 0xA3) {
            let (0x30, mut list, _) = read_tlv(exts)? else { return None };
            while !list.is_empty() {
                let (_, ext, next) = read_tlv(list)?;
                list = next;
                if let Some(value) = ext.strip_prefix(OID_FLEET_IDENTITY) {
                    if let Some((0x04, text, _)) = read_tlv(value) {
                        fleet = Some(text.to_vec());
                    }
                }
            }
        }
        Some((point, fleet))
    }

    /// RFC 5915 ECPrivateKey for a P-256 key (for OpenSSL).
    pub fn sec1_private_key(d: &[u8], point: &[u8]) -> Vec<u8> {
        seq(&[
            &tlv(0x02, &[1]),
            &tlv(0x04, d),
            &tlv(0xA0, OID_PRIME256V1),
            &tlv(0xA1, &bit_string(point)),
        ])
    }

    #[cfg(test)]
    pub(crate) fn pkcs8(rsa: bool, inner: &[u8]) -> Vec<u8> {
        let alg = if rsa { seq(&[OID_RSA, &[5, 0]]) } else { seq(&[OID_EC_PUBLIC_KEY, OID_PRIME256V1]) };
        seq(&[&uint(&[0]), &alg, &tlv(4, inner)])
    }

    #[cfg(test)]
    pub(crate) fn rsa_spki(n: &[u8], e: &[u8]) -> Vec<u8> {
        seq(&[&seq(&[OID_RSA, &[5, 0]]), &bit_string(&seq(&[&uint(n), &uint(e)]))])
    }

    /// Only the public components are compared during pairing. These
    /// placeholder private integers never enter an RSA implementation.
    #[cfg(test)]
    pub(crate) fn placeholder_pkcs1(n: &[u8], e: &[u8]) -> Vec<u8> {
        let placeholder = uint(e);
        seq(&[&uint(&[0]), &uint(n), &uint(e), &placeholder, &placeholder, &placeholder,
            &placeholder, &placeholder, &placeholder])
    }

    #[cfg(test)]
    pub(crate) fn issued_tbs(issuer: &str, dns: &str, spki: &[u8]) -> Vec<u8> {
        let san = subject_alt_names(&[super::SubjectName::Dns(dns.into())]);
        test_tbs(issuer, dns, spki, &san)
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos", target_os = "windows"), any(target_os = "linux", feature = "pure-rust-tls", feature = "makepados")))]
    pub(crate) fn ca_tbs(issuer: &str, point: &[u8]) -> Vec<u8> {
        let yes = [1, 1, 0xff];
        let ca = seq(&[OID_BASIC_CONSTRAINTS, &yes, &tlv(4, &seq(&[&yes]))]);
        test_tbs(issuer, issuer, &p256_spki(point), &ca)
    }

    #[cfg(test)]
    fn test_tbs(issuer: &str, subject: &str, spki: &[u8], extension: &[u8]) -> Vec<u8> {
        seq(&[
            &tlv(0xa0, &uint(&[2])), &uint(&[1]), &seq(&[OID_ECDSA_SHA256]), &name(issuer),
            &seq(&[&tlv(0x17, b"250101000000Z"), &tlv(0x18, b"20991231235959Z")]),
            &name(subject), spki, &tlv(0xa3, &seq(&[extension])),
        ])
    }
}

pub(crate) enum ServerKey {
    P256([u8; X963_KEY_LEN]),
    Rsa(Vec<u8>), // PKCS#1 RSAPrivateKey
}

impl Drop for ServerKey {
    fn drop(&mut self) {
        match self {
            Self::P256(key) => wipe(key),
            Self::Rsa(key) => wipe(key),
        }
    }
}

/// A PEM leaf, optional issuer certificates and the matching private key.
pub struct CertifiedKey {
    cert_der: Vec<u8>,
    intermediates: Vec<Vec<u8>>,
    key: ServerKey,
    fingerprint: [u8; 32],
}

/// Consume by position so a matching OID or point elsewhere in the certificate
/// (for example, in the issuer or an extension) cannot select the key.
fn der_field<'a>(der: &mut &'a [u8], tag: u8) -> io::Result<&'a [u8]> {
    let Some((actual, value, rest)) = x509::read_tlv(der) else { return Err(invalid_data("invalid DER field")); };
    if actual != tag { return Err(invalid_data("unexpected DER field")); }
    *der = rest;
    Ok(value)
}

fn der_only(mut der: &[u8], tag: u8) -> io::Result<&[u8]> {
    let value = der_field(&mut der, tag)?;
    if !der.is_empty() { return Err(invalid_data("trailing DER data")); }
    Ok(value)
}

fn unsupported_oid(oid: &[u8]) -> io::Error {
    // Subidentifiers are base-128, including the first (two combined arcs).
    let mut dotted = String::new();
    for arc in oid.split_inclusive(|b| b & 0x80 == 0) {
        if arc[0] == 0x80 || arc[arc.len() - 1] & 0x80 != 0 { return invalid_data("invalid OID"); }
        let offset = if dotted.is_empty() {
            let first = if arc.len() > 1 { 2 } else { (arc[0] / 40).min(2) };
            dotted.push(char::from(b'0' + first));
            i16::from(first) * 40
        } else { 0 };
        let mut digits = vec![0i16];
        for (i, b) in arc.iter().enumerate() {
            let mut carry = i16::from(b & 0x7f);
            if i + 1 == arc.len() { carry -= offset; }
            for digit in &mut digits {
                let value = *digit * 128 + carry;
                *digit = value.rem_euclid(10);
                carry = value.div_euclid(10);
            }
            while carry > 0 { digits.push(carry % 10); carry /= 10; }
        }
        while digits.len() > 1 && digits.last() == Some(&0) { digits.pop(); }
        dotted.push('.');
        dotted.extend(digits.iter().rev().map(|&d| char::from(b'0' + d as u8)));
    }
    if dotted.is_empty() { return invalid_data("empty OID"); }
    io::Error::new(io::ErrorKind::Unsupported, format!("unsupported key OID {dotted}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyType { P256, Rsa }

impl KeyType {
    fn name(self) -> &'static str {
        match self { Self::P256 => "P-256", Self::Rsa => "RSA" }
    }

    fn algorithm(mut alg: &[u8]) -> io::Result<Self> {
        let oid = der_field(&mut alg, 6)?;
        if oid == &x509::OID_RSA[2..] {
            if alg != [5, 0] { return Err(invalid_data("rsaEncryption needs NULL parameters")); }
            Ok(Self::Rsa)
        } else if oid == &x509::OID_EC_PUBLIC_KEY[2..] {
            Self::p256_curve(alg)?;
            Ok(Self::P256)
        } else {
            Err(unsupported_oid(oid))
        }
    }

    fn p256_curve(der: &[u8]) -> io::Result<()> {
        let curve = der_only(der, 6)?;
        if curve != &x509::OID_PRIME256V1[2..] { return Err(unsupported_oid(curve)); }
        Ok(())
    }
}

fn leaf_public_key(der: &[u8]) -> io::Result<(KeyType, &[u8])> {
    let mut cert = der_only(der, 0x30)?;
    let mut tbs = der_field(&mut cert, 0x30)?;
    der_field(&mut cert, 0x30)?; // signature algorithm and signature
    der_only(cert, 3)?;
    if tbs.first() == Some(&0xa0) { der_field(&mut tbs, 0xa0)?; }
    for tag in [2, 0x30, 0x30, 0x30, 0x30] { der_field(&mut tbs, tag)?; }
    let mut spki = der_field(&mut tbs, 0x30)?;
    let kind = KeyType::algorithm(der_field(&mut spki, 0x30)?)?;
    let bits = der_only(spki, 3)?.strip_prefix(&[0]).ok_or_else(|| invalid_data("invalid public key bit string"))?;
    Ok((kind, bits))
}

fn not_a_pair() -> io::Error { invalid_data("the key does not belong to this certificate") }

fn rsa_integer<'a>(der: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let value = der_field(der, 2)?;
    if value.first().is_none_or(|b| b & 0x80 != 0) { return Err(invalid_data("invalid RSA integer")); }
    let start = value.iter().position(|&b| b != 0).ok_or_else(|| invalid_data("zero RSA integer"))?;
    Ok(&value[start..])
}

fn paired_rsa(inner: &[u8], leaf: &[u8]) -> io::Result<ServerKey> {
    let mut key = der_only(inner, 0x30)?;
    let version = der_field(&mut key, 2)?;
    if version != [0] && version != [1] { return Err(invalid_data("invalid RSAPrivateKey version")); }
    let mut public = der_only(leaf, 0x30)?;
    let n = rsa_integer(&mut key)?;
    let e = rsa_integer(&mut key)?;
    if n != rsa_integer(&mut public)? || e != rsa_integer(&mut public)? { return Err(not_a_pair()); }
    if !public.is_empty() { return Err(invalid_data("trailing RSA public key fields")); }
    for _ in 0..6 { rsa_integer(&mut key)?; } // d, p, q, dP, dQ, qInv
    if version == [1] {
        let mut primes = der_field(&mut key, 0x30)?;
        if primes.is_empty() { return Err(invalid_data("missing additional RSA primes")); }
        while !primes.is_empty() {
            let mut prime = der_field(&mut primes, 0x30)?;
            for _ in 0..3 { rsa_integer(&mut prime)?; }
            if !prime.is_empty() { return Err(invalid_data("trailing RSA prime fields")); }
        }
    }
    if !key.is_empty() { return Err(invalid_data("trailing RSA private key fields")); }
    Ok(ServerKey::Rsa(inner.to_vec()))
}

fn paired_p256(inner: &[u8], leaf: &[u8]) -> io::Result<ServerKey> {
    let mut sec1 = der_only(inner, 0x30)?;
    if der_field(&mut sec1, 2)? != [1] { return Err(invalid_data("invalid ECPrivateKey version")); }
    let scalar = der_field(&mut sec1, 4)?;
    if scalar.len() != 32 || leaf.len() != 65 || leaf[0] != 4 { return Err(invalid_data("invalid P-256 key")); }
    if sec1.first() == Some(&0xa0) { KeyType::p256_curve(der_field(&mut sec1, 0xa0)?)?; }
    let mut key = ServerKey::P256([0; X963_KEY_LEN]);
    let ServerKey::P256(bytes) = &mut key else { unreachable!() };
    bytes[..65].copy_from_slice(leaf);
    bytes[65..].copy_from_slice(scalar);
    if sec1.is_empty() {
        const PROBE: &[u8] = b"TLS certificate key pair check";
        let signature = sign_p256_sha256(bytes, PROBE).map_err(|_| not_a_pair())?;
        if !verify_p256_sha256(leaf, PROBE, &signature) { return Err(not_a_pair()); }
    } else {
        let bits = der_only(der_only(sec1, 0xa1)?, 3)?;
        if bits.strip_prefix(&[0]) != Some(leaf) { return Err(not_a_pair()); }
    }
    Ok(key)
}

fn pkcs8_inner(der: &[u8]) -> io::Result<(KeyType, &[u8])> {
    let mut fields = der_only(der, 0x30)?;
    let version = der_field(&mut fields, 2)?;
    if version != [0] && version != [1] { return Err(invalid_data("invalid PKCS#8 version")); }
    let kind = KeyType::algorithm(der_field(&mut fields, 0x30)?)?;
    let inner = der_field(&mut fields, 4)?;
    if fields.first() == Some(&0xa0) { der_field(&mut fields, 0xa0)?; } // optional attributes
    if version == [1] && fields.first() == Some(&0x81) { der_field(&mut fields, 0x81)?; } // public key
    if !fields.is_empty() { return Err(invalid_data("trailing PKCS#8 fields")); }
    Ok((kind, inner))
}

impl CertifiedKey {
    fn certificate(pem: &[u8]) -> io::Result<(Vec<u8>, Vec<Vec<u8>>)> {
        let mut chain = Vec::new();
        pem::blocks(pem, |label, der| {
            if label == "CERTIFICATE" {
                if chain.contains(der) { return Err(invalid_data("duplicate certificate in chain")); }
                chain.push(std::mem::take(der));
            }
            Ok(())
        })?;
        let mut chain = chain.into_iter();
        let leaf = chain.next().ok_or_else(|| invalid_data("no certificate"))?;
        let intermediates = chain.collect::<Vec<_>>();
        if !intermediates.is_empty() && !cfg!(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")) {
            return Err(invalid_data("certificate chains are not supported; give the leaf alone"));
        }
        Ok((leaf, intermediates))
    }

    fn private_key(pem: &[u8], (leaf_type, public): (KeyType, &[u8])) -> io::Result<ServerKey> {
        let mut key = None;
        pem::blocks(pem, |label, der| {
            let (kind, inner) = match label {
                "PRIVATE KEY" => pkcs8_inner(der)?,
                "RSA PRIVATE KEY" => (KeyType::Rsa, der.as_slice()),
                "EC PRIVATE KEY" => (KeyType::P256, der.as_slice()),
                "ENCRYPTED PRIVATE KEY" => return Err(invalid_data("encrypted keys are not supported")),
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unsupported key label {label}"))),
            };
            if key.is_some() { return Err(invalid_data("multiple private keys")); }
            if kind != leaf_type {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("the key is {}, the certificate names {}", kind.name(), leaf_type.name())));
            }
            key = Some(match kind {
                KeyType::P256 => paired_p256(inner, public)?,
                KeyType::Rsa => paired_rsa(inner, public)?,
            });
            Ok(())
        })?;
        key.ok_or_else(|| invalid_data("no private key"))
    }

    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> io::Result<Self> {
        let (cert_der, intermediates) = Self::certificate(cert_pem)?;
        let key = Self::private_key(key_pem, leaf_public_key(&cert_der)?)?;
        Ok(Self { fingerprint: fingerprint(&cert_der), cert_der, intermediates, key })
    }

    /// Read the key through the same handle whose permissions we checked.
    pub fn load(cert_path: &Path, key_path: &Path) -> io::Result<Self> {
        let at = |path: &Path, e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let (cert_der, intermediates) = fs::read(cert_path).and_then(|pem| Self::certificate(&pem)).map_err(|e| at(cert_path, e))?;
        let public = leaf_public_key(&cert_der).map_err(|e| at(cert_path, e))?;
        let read_key = || {
            let mut file = fs::File::open(key_path)?;
            #[cfg(all(unix, not(makepad_os)))]
            {
                use std::os::unix::fs::PermissionsExt;
                let service_credential = std::env::var_os("CREDENTIALS_DIRECTORY")
                    .is_some_and(|dir| is_service_credential(key_path, Path::new(&dir)));
                check_key_mode(file.metadata()?.permissions().mode(), service_credential)?;
            }
            let mut pem = SecretBytes(Vec::new());
            file.read_to_end(&mut pem.0)?;
            Self::private_key(&pem.0, public)
        };
        let key = read_key().map_err(|e| at(key_path, e))?;
        Ok(Self { fingerprint: fingerprint(&cert_der), cert_der, intermediates, key })
    }

    pub fn leaf_der(&self) -> &[u8] { &self.cert_der }
    pub fn fingerprint(&self) -> [u8; 32] { self.fingerprint }

    pub(crate) fn from_identity(id: &TlsIdentity) -> Self {
        Self { cert_der: id.cert_der.clone(), intermediates: Vec::new(), fingerprint: id.fingerprint, key: ServerKey::P256(id.key) }
    }
}

/// A server identity: the key, its self-signed certificate and the pin.
pub struct TlsIdentity {
    pub key: [u8; X963_KEY_LEN],
    pub cert_der: Vec<u8>,
    pub fingerprint: [u8; 32],
    pub dir: PathBuf,
}

/// A name a browser-facing certificate is good for
/// ([`TlsIdentity::load_or_create_for_names`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubjectName {
    Dns(String),
    Ip(std::net::IpAddr),
}

impl SubjectName {
    fn record(&self) -> String {
        match self {
            SubjectName::Dns(host) => format!("dns {host}"),
            SubjectName::Ip(ip) => format!("ip {ip}"),
        }
    }
}

/// Days a browser-facing certificate is valid: under the 398 that browsers
/// and Apple platforms accept for a server certificate.
pub const BROWSER_CERT_DAYS: u64 = 397;
/// A browser-facing certificate this close to its end is made anew.
const BROWSER_CERT_RENEW_DAYS: u64 = 30;
/// What a browser-facing certificate was made for: its end and its names.
pub const NAMES_FILE: &str = "tls-names.txt";

impl TlsIdentity {
    /// Loads the identity in `dir`, creating the key and certificate the
    /// first time. The fingerprint stays the same as long as the files do.
    pub fn load_or_create(dir: &Path, common_name: &str) -> io::Result<Self> {
        let key = load_or_create_key(dir)?;
        let cert_path = dir.join(CERT_FILE);
        let point = &key[..65];
        let cert_der = match fs::read(&cert_path) {
            Ok(der) if contains(&der, point) => der,
            _ => {
                let mut serial = [0u8; 16];
                os_random(&mut serial)?;
                let tbs = x509::tbs_certificate(&serial, common_name, point);
                let signature = platform::sign_p256_sha256(&key, &tbs)?;
                let der = x509::certificate(&tbs, &signature);
                write_atomic(&cert_path, &der)?;
                der
            }
        };
        Self::with_cert(dir, key, cert_der)
    }

    /// The identity in `dir` of a server that browsers open by address or
    /// name (a page served from a box on a LAN): its certificate names each
    /// of `names` in a subjectAltName and is valid for [`BROWSER_CERT_DAYS`],
    /// from a day before it was made. The key stays as long as its file does;
    /// the certificate is made anew when the names change or it is within 30
    /// days of its end ([`NAMES_FILE`] records both), and the fingerprint
    /// changes with it.
    pub fn load_or_create_for_names(dir: &Path, common_name: &str, names: &[SubjectName]) -> io::Result<Self> {
        let key = load_or_create_key(dir)?;
        let cert_path = dir.join(CERT_FILE);
        let names_path = dir.join(NAMES_FILE);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let wanted: Vec<String> = names.iter().map(SubjectName::record).collect();
        let recorded = fs::read_to_string(&names_path).unwrap_or_default();
        let mut lines = recorded.lines();
        let not_after = lines.next().and_then(|l| l.strip_prefix("not_after ")).and_then(|t| t.parse::<u64>().ok());
        let same_names = lines.eq(wanted.iter().map(String::as_str));
        let fresh = not_after.is_some_and(|end| end > now + BROWSER_CERT_RENEW_DAYS * 86_400);
        let cert_der = match fs::read(&cert_path) {
            Ok(der) if same_names && fresh && contains(&der, &key[..65]) => der,
            _ => {
                let mut serial = [0u8; 16];
                os_random(&mut serial)?;
                let not_before = now.saturating_sub(86_400);
                let not_after = not_before + BROWSER_CERT_DAYS * 86_400;
                let tbs = x509::tbs_certificate_for_names(&serial, common_name, &key[..65], not_before, not_after, names);
                let signature = platform::sign_p256_sha256(&key, &tbs)?;
                let der = x509::certificate(&tbs, &signature);
                write_atomic(&cert_path, &der)?;
                let mut record = format!("not_after {not_after}\n");
                for line in &wanted {
                    record.push_str(line);
                    record.push('\n');
                }
                write_atomic(&names_path, record.as_bytes())?;
                der
            }
        };
        Self::with_cert(dir, key, cert_der)
    }

    fn with_cert(dir: &Path, key: [u8; X963_KEY_LEN], cert_der: Vec<u8>) -> io::Result<Self> {
        let fingerprint = fingerprint(&cert_der);
        let fp_path = dir.join(FINGERPRINT_FILE);
        let fp_text = format!("{}\n", to_hex(&fingerprint));
        if fs::read_to_string(&fp_path).ok().as_deref() != Some(fp_text.as_str()) {
            write_atomic(&fp_path, fp_text.as_bytes())?;
        }
        Ok(Self { key, cert_der, fingerprint, dir: dir.to_path_buf() })
    }

    /// A certificate made in memory for `key` (self-signed, a fresh serial),
    /// carrying `fleet_identity` in the fleet extension: a fleet machine's
    /// TLS identity is its fleet key ([`crate::fleet::id`]), so the
    /// handshake itself proves the machine's credential. `dir` is unused
    /// state (an empty path).
    pub fn in_memory(key: [u8; X963_KEY_LEN], common_name: &str, fleet_identity: Option<&[u8]>) -> io::Result<Self> {
        let mut serial = [0u8; 16];
        os_random(&mut serial)?;
        let tbs = x509::tbs_certificate_with(&serial, common_name, &key[..65], fleet_identity);
        let signature = platform::sign_p256_sha256(&key, &tbs)?;
        let cert_der = x509::certificate(&tbs, &signature);
        let fingerprint = fingerprint(&cert_der);
        Ok(Self { key, cert_der, fingerprint, dir: PathBuf::new() })
    }

    pub fn fingerprint_hex(&self) -> String {
        to_hex(&self.fingerprint)
    }
}

/// The key in `dir` (made the first time, readable only by its owner); a new
/// key drops the certificate made for the old one.
fn load_or_create_key(dir: &Path) -> io::Result<[u8; X963_KEY_LEN]> {
    fs::create_dir_all(dir)?;
    restrict_dir(dir)?;
    let key_path = dir.join(KEY_FILE);
    let key = match fs::read(&key_path) {
        Ok(bytes) => key_from_bytes(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let key = platform::generate_p256()?;
            write_private(&key_path, &key)?;
            let _ = fs::remove_file(dir.join(CERT_FILE));
            key
        }
        Err(e) => return Err(e),
    };
    check_private_file(&key_path)?;
    Ok(key)
}

pub fn key_from_bytes(bytes: &[u8]) -> io::Result<[u8; X963_KEY_LEN]> {
    if bytes.len() != X963_KEY_LEN || bytes[0] != 0x04 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "TLS key file is not a P-256 X9.63 key"));
    }
    let mut key = [0u8; X963_KEY_LEN];
    key.copy_from_slice(bytes);
    Ok(key)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

/// Writes a secret readable only by its owner (unix mode 0600; on Windows
/// the directory's ACL, set by the installer, governs).
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Refuses a secret file that others can read (multi-user unix); no-op on single-user MakepadOS and elsewhere.
pub fn check_private_file(path: &Path) -> io::Result<()> {
    #[cfg(all(unix, not(makepad_os)))]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        check_private_mode(mode).map_err(|e| io::Error::new(e.kind(), format!("{} {e}", path.display())))?;
    }
    let _ = path;
    Ok(())
}

#[cfg(all(unix, not(makepad_os)))]
fn check_private_mode(mode: u32) -> io::Result<()> {
    if mode & 0o077 != 0 {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("is readable by others (mode {:o}); chmod 600 it", mode & 0o777)))
    } else {
        Ok(())
    }
}

/// The key is one the service manager handed this unit: a file directly in
/// its credentials directory. Access there is the manager's, by ACL, so the
/// group bits show the ACL's mask and not a group that can read the key.
#[cfg(all(unix, not(makepad_os)))]
fn is_service_credential(key_path: &Path, credentials_dir: &Path) -> bool {
    credentials_dir.is_absolute() && key_path.parent() == Some(credentials_dir)
}

#[cfg(all(unix, not(makepad_os)))]
fn check_key_mode(mode: u32, service_credential: bool) -> io::Result<()> {
    if service_credential && mode & 0o007 == 0 {
        Ok(())
    } else {
        check_private_mode(mode)
    }
}

fn restrict_dir(dir: &Path) -> io::Result<()> {
    #[cfg(all(unix, not(makepad_os)))]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir)?.permissions().mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    let _ = dir;
    Ok(())
}

/// A listening identity, ready to accept TLS connections.
pub struct TlsServer {
    cert_der: Vec<u8>,
    fingerprint: [u8; 32],
    config: platform::ServerConfig,
}

impl TlsServer {
    pub fn new(mut identity: TlsIdentity) -> io::Result<Self> {
        let certified = CertifiedKey::from_identity(&identity);
        wipe(&mut identity.key);
        Self::from_certified_key(certified)
    }

    pub fn from_certified_key(certified: CertifiedKey) -> io::Result<Self> {
        let CertifiedKey { cert_der, key, intermediates, fingerprint } = certified;
        #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
        let config = platform::ServerConfig::new(&cert_der, &key, intermediates)?;
        #[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
        let config = {
            debug_assert!(intermediates.is_empty());
            platform::ServerConfig::new(&cert_der, &key)?
        };
        Ok(Self { cert_der, fingerprint, config })
    }

    pub fn leaf_der(&self) -> &[u8] { &self.cert_der }
    pub fn fingerprint(&self) -> [u8; 32] { self.fingerprint }

    /// Runs the server handshake on an accepted connection. Set a read
    /// timeout on `tcp` first so a silent peer cannot hold it open.
    pub fn accept(&self, tcp: TcpStream) -> io::Result<TlsStream> {
        self.accept_with_deadline(tcp, None)
    }

    /// Share the request's existing deadline with the TLS handshake.
    pub fn accept_until(&self, tcp: TcpStream, deadline: Instant) -> io::Result<TlsStream> {
        self.accept_with_deadline(tcp, Some(deadline))
    }

    fn accept_with_deadline(&self, tcp: TcpStream, deadline: Option<Instant>) -> io::Result<TlsStream> {
        let _ = tcp.set_nodelay(true);
        Ok(TlsStream { inner: self.config.accept(tcp, deadline)? })
    }
}

/// Server side of one TLS connection.
pub struct TlsStream {
    inner: platform::ServerStream,
}

impl TlsStream {
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.inner.tcp().peer_addr()
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.tcp().set_read_timeout(timeout)
    }

    /// Check for plaintext without waiting, even if a record arrived only in
    /// part. The caller owns a blocking socket and any clones must be idle.
    pub fn try_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.buffered() != 0 {
            return self.inner.read(buf);
        }
        // On Winsock a timed TLS control write would wait and put the socket
        // back into blocking mode before the next read of a partial record.
        #[cfg(windows)]
        let timeout = self.inner.tcp().write_timeout()?;
        self.inner.tcp().set_nonblocking(true)?;
        #[cfg(windows)]
        if let Err(e) = self.inner.tcp().set_write_timeout(None) {
            self.inner.tcp().set_nonblocking(false)?;
            return Err(e);
        }
        let result = self.inner.read(buf);
        let restored = self.inner.tcp().set_nonblocking(false);
        #[cfg(windows)]
        self.inner.tcp().set_write_timeout(timeout)?;
        restored?;
        result
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.tcp().set_write_timeout(timeout)
    }

    /// A handle on the underlying socket, to shut it down from another
    /// thread or to wait for input on it.
    pub fn try_clone_tcp(&self) -> io::Result<TcpStream> {
        crate::clone_tcp(self.inner.tcp())
    }

    /// Plaintext the TLS layer holds already: a read returns it without
    /// waiting on the socket. A reader that waits for input on the socket
    /// (`try_clone_tcp`, `peek`) reads first while this is above zero.
    pub fn buffered(&self) -> usize {
        self.inner.buffered()
    }

    pub fn finish_write(&mut self) {
        self.inner.finish_write();
    }

    pub fn discard(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.tcp().read(buf)
    }

    pub fn shutdown(&mut self) {
        self.inner.shutdown();
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
#[path = "backend/apple/tls_server.rs"]
pub(crate) mod platform;

#[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
#[cfg(target_os = "linux")]
#[path = "backend/linux/tls_server.rs"]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub(crate) mod platform;

#[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
#[cfg(target_os = "windows")]
#[path = "backend/windows/tls_server.rs"]
pub(crate) mod platform;

#[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "tvos", target_os = "windows", target_os = "linux")))]
mod unsupported_aes {
    use std::{cell::Cell, io};

    pub(super) type NativeAes128Ecb = NativeAesEcb<16>;
    pub(super) type NativeAes256Ecb = NativeAesEcb<32>;

    pub(super) struct NativeAesEcb<const KEY_LEN: usize> {
        _not_sync: Cell<()>,
    }

    impl<const KEY_LEN: usize> NativeAesEcb<KEY_LEN> {
        pub(super) fn new(_: &[u8; KEY_LEN]) -> io::Result<Self> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub(super) fn encrypt_blocks(&mut self, _: &mut [u8]) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

#[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
#[cfg(target_os = "android")]
mod platform {
    //! The JIT host's registered provider (Java security on the device: backend/android.rs).
    pub(super) use super::unsupported_aes::{NativeAes128Ecb, NativeAes256Ecb};
    use crate::backend::{platform_crypto, PlatformTlsServer, PlatformTlsSession};
    use std::io::{self, Read, Write};
    use std::net::TcpStream;

    pub fn generate_p256() -> io::Result<[u8; 97]> {
        platform_crypto()?.generate_p256()
    }
    pub fn ecdh_p256(key: &[u8; 97], peer_point: &[u8]) -> io::Result<[u8; 32]> {
        platform_crypto()?.ecdh_p256(key, peer_point)
    }
    pub fn sign_p256_sha256(key: &[u8; 97], msg: &[u8]) -> io::Result<Vec<u8>> {
        platform_crypto()?.sign_p256_sha256(key, msg)
    }
    pub fn verify_p256_sha256(point: &[u8], msg: &[u8], sig: &[u8]) -> bool {
        platform_crypto().is_ok_and(|c| c.verify_p256_sha256(point, msg, sig))
    }
    pub struct ServerConfig(Box<dyn PlatformTlsServer>);
    impl ServerConfig {
        pub fn new(cert: &[u8], key: &super::ServerKey) -> io::Result<Self> {
            let super::ServerKey::P256(key) = key else {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "RSA server keys are served on Linux only"));
            };
            Ok(Self(platform_crypto()?.tls_server(cert, key)?))
        }
        /// Here `deadline` only becomes the socket's read timeout: it bounds
        /// each read of the platform's handshake, not their sum (a trickling
        /// client is held to the handshake's byte limit, not to the deadline).
        pub fn accept(&self, tcp: TcpStream, deadline: Option<std::time::Instant>) -> io::Result<ServerStream> {
            let previous = if let Some(end) = deadline {
                let remaining = end.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out")); }
                let previous = tcp.read_timeout()?;
                tcp.set_read_timeout(Some(remaining))?;
                Some(previous)
            } else { None };
            let session = self.0.accept(&tcp)?;
            if let Some(timeout) = previous { tcp.set_read_timeout(timeout)?; }
            Ok(ServerStream { tcp, session, plain: Vec::new(), at: 0, eof: false, write_finished: false })
        }
    }
    pub struct ServerStream {
        tcp: TcpStream,
        session: Box<dyn PlatformTlsSession>,
        /// decrypted bytes not read yet (from `at`)
        plain: Vec<u8>,
        at: usize,
        eof: bool,
        write_finished: bool,
    }
    impl ServerStream {
        pub fn tcp(&self) -> &TcpStream {
            &self.tcp
        }
        /// Decrypted bytes not read yet: a read returns them without the socket.
        pub fn buffered(&self) -> usize {
            self.plain.len().saturating_sub(self.at)
        }
        pub fn finish_write(&mut self) {
            if self.write_finished { return; }
            let bye = self.session.close();
            let _ = self.tcp.write_all(&bye);
            let _ = self.tcp.shutdown(std::net::Shutdown::Write);
            self.write_finished = true;
        }
        pub fn shutdown(&mut self) {
            if !self.write_finished {
                let bye = self.session.close();
                let _ = self.tcp.write_all(&bye);
                self.write_finished = true;
            }
            let _ = self.tcp.shutdown(std::net::Shutdown::Both);
        }
    }
    impl Read for ServerStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut net = [0u8; 16384];
            while self.at >= self.plain.len() {
                if self.eof {
                    return Ok(0);
                }
                let n = self.tcp.read(&mut net)?;
                if n == 0 {
                    self.eof = true;
                    return Ok(0);
                }
                let (plain, reply, closed) = self.session.unwrap(&net[..n])?;
                if !reply.is_empty() {
                    self.tcp.write_all(&reply)?;
                }
                self.eof = closed;
                self.plain = plain;
                self.at = 0;
            }
            let n = buf.len().min(self.plain.len() - self.at);
            buf[..n].copy_from_slice(&self.plain[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }
    impl Write for ServerStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let net = self.session.wrap(buf)?;
            self.tcp.write_all(&net)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.tcp.flush()
        }
    }
}

// The OS stack forbids unsafe code. Keep the CPU and symbol boundaries here
// and pass safe, connection-local callbacks to the record layer.
#[cfg(all(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"), not(relax), any(target_arch = "aarch64", target_arch = "x86_64")))]
#[path = "../../../os/relax_host/src/apple_aes.rs"]
mod native_gcm;

/// Optional whole-record AES-128-GCM for pure-Rust TLS and QUIC. The
/// portable implementation remains in charge when hardware is unavailable.
#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
pub fn aes128_gcm_backend() -> Option<makepad_os_net::crypto::Aes128GcmBackend> {
    aes_gcm_backend()
}

/// Optional whole-record AES-256-GCM, as for `aes128_gcm_backend`.
#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
pub fn aes256_gcm_backend() -> Option<makepad_os_net::aead_ext::Aes256GcmBackend> {
    aes_gcm_backend()
}

/// One hardware AES block for QUIC header protection.
#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
pub fn aes128_ecb_backend() -> Option<makepad_os_net::crypto::Aes128Ecb> {
    #[cfg(any(all(makepad_os, target_os = "linux"), all(relax, unix)))]
    if record_crypto::block().is_some() { return Some(record_crypto::ecb); }
    #[cfg(all(not(relax), any(target_arch = "aarch64", target_arch = "x86_64")))]
    if native_gcm::aes_available() { return Some(native_gcm::ecb); }
    None
}

// Code the JIT compiles has no AES instructions: the resident or the JIT host
// lends its own (os/relax_host/src/hw_aes.rs, relax-compiler host_syms.rs).
#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
fn aes_gcm_backend<const K: usize>() -> Option<makepad_os_net::crypto::AesGcmBackend<K>> {
    #[cfg(any(all(makepad_os, target_os = "linux"), all(relax, unix)))]
    if let Some(backend) = record_crypto::backend() { return Some(backend); }
    #[cfg(all(not(relax), any(target_arch = "aarch64", target_arch = "x86_64")))]
    if native_gcm::available() {
        return Some(makepad_os_net::crypto::AesGcmBackend { seal: native_gcm::seal, open: native_gcm::open });
    }
    None
}

#[cfg(all(test, feature = "pure-rust-tls", not(makepad_os), not(relax), any(target_arch = "aarch64", target_arch = "x86_64")))]
#[path = "../../../os/relax_host/src/hw_aes.rs"]
mod hw_aes;

#[cfg(any(all(target_os = "linux", makepad_os), all(relax, unix, any(feature = "pure-rust-tls", feature = "makepados")),
          all(test, feature = "pure-rust-tls", not(relax), any(target_arch = "aarch64", target_arch = "x86_64"))))]
mod record_crypto {
    use makepad_os_net::crypto::AesGcmBackend;

    type Seal = unsafe extern "C" fn(*const u8, *const u8, *const u8, usize, *mut u8, usize, *mut u8) -> i32;
    type Open = unsafe extern "C" fn(*const u8, *const u8, *const u8, usize, *mut u8, usize, *const u8) -> i32;
    #[cfg(any(makepad_os, relax))]
    type Ecb = unsafe extern "C" fn(*const u8, *mut u8) -> i32;

    #[cfg(any(makepad_os, relax))]
    unsafe extern "C" {
        fn dlsym(handle: *mut std::ffi::c_void, name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    }

    /// The versioned seal and open functions for K round keys (11: AES-128, 15: AES-256).
    #[cfg(any(makepad_os, relax))]
    fn resident<const K: usize>() -> Option<(Seal, Open)> {
        use std::ffi::c_void;
        static SYMBOLS: [std::sync::OnceLock<Option<(Seal, Open)>>; 2] = [const { std::sync::OnceLock::new() }; 2];
        let (seal, open) = match K {
            11 => (c"mkp_aes128_gcm_seal_v1", c"mkp_aes128_gcm_open_v1"),
            15 => (c"mkp_aes256_gcm_seal_v1", c"mkp_aes256_gcm_open_v1"),
            _ => return None,
        };
        // SAFETY: the resident or JIT host owns these versioned functions for its lifetime.
        // An older host returns null and the portable implementation stays in charge.
        *SYMBOLS[usize::from(K == 15)].get_or_init(|| unsafe {
            let seal = dlsym(std::ptr::null_mut(), seal.as_ptr());
            let open = dlsym(std::ptr::null_mut(), open.as_ptr());
            if seal.is_null() || open.is_null() {
                return None;
            }
            Some((std::mem::transmute::<*mut c_void, Seal>(seal), std::mem::transmute::<*mut c_void, Open>(open)))
        })
    }

    #[cfg(not(any(makepad_os, relax)))]
    fn resident<const K: usize>() -> Option<(Seal, Open)> {
        match K {
            11 => Some((super::hw_aes::mkp_aes128_gcm_seal_v1, super::hw_aes::mkp_aes128_gcm_open_v1)),
            15 => Some((super::hw_aes::mkp_aes256_gcm_seal_v1, super::hw_aes::mkp_aes256_gcm_open_v1)),
            _ => None,
        }
    }

    #[cfg(any(makepad_os, relax))]
    pub(super) fn block() -> Option<Ecb> {
        static SYMBOL: std::sync::OnceLock<Option<Ecb>> = std::sync::OnceLock::new();
        // SAFETY: the host's v1 single-block function has the Ecb signature.
        *SYMBOL.get_or_init(|| unsafe {
            let ptr = dlsym(std::ptr::null_mut(), c"mkp_aes128_ecb_v1".as_ptr());
            if ptr.is_null() { None } else { Some(std::mem::transmute::<*mut std::ffi::c_void, Ecb>(ptr)) }
        })
    }

    #[cfg(any(makepad_os, relax))]
    pub(super) fn ecb(keys: &[u128; 11], sample: &mut [u8; 16]) -> bool {
        let Some(encrypt) = block() else { return false };
        // SAFETY: 176 key bytes and a separate writable sample live for the call.
        unsafe { encrypt(keys.as_ptr().cast(), sample.as_mut_ptr()) == 1 }
    }

    pub(super) fn backend<const K: usize>() -> Option<AesGcmBackend<K>> {
        resident::<K>().map(|_| AesGcmBackend { seal, open })
    }

    fn seal<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], tag: &mut [u8; 16]) -> bool {
        let Some((seal, _)) = resident::<K>() else { return false };
        // SAFETY: disjoint borrows lend all buffers for this call only.
        unsafe { seal(keys.as_ptr().cast(), nonce.as_ptr(), aad.as_ptr(), aad.len(), data.as_mut_ptr(), data.len(), tag.as_mut_ptr()) == 1 }
    }

    fn open<const K: usize>(keys: &[u128; K], nonce: &[u8; 12], aad: &[u8], data: &mut [u8], tag: &[u8; 16]) -> Option<bool> {
        let (_, open) = resident::<K>()?;
        // SAFETY: only the payload is writable, all borrows live through this call.
        let result = unsafe { open(keys.as_ptr().cast(), nonce.as_ptr(), aad.as_ptr(), aad.len(), data.as_mut_ptr(), data.len(), tag.as_ptr()) };
        match result {
            0 => None,
            1 => Some(true),
            _ => Some(false),
        }
    }

    // Under Relax these exercise the JIT host's exports through the program's dlsym.
    #[cfg(all(test, not(makepad_os)))]
    mod tests {
        use super::backend;
        use makepad_os_net::aead_ext::Aes256Gcm;
        use makepad_os_net::crypto::Aes128Gcm;

        #[test]
        fn aes256_gcm_matches_the_portable_cipher() {
            let slow = Aes256Gcm::new(&core::array::from_fn(|i| (i * 11) as u8));
            let mut fast = slow.clone();
            fast.set_backend(backend().expect("hardware AES-GCM from the CPU or the JIT host"));
            let nonce = core::array::from_fn(|i| (i * 19) as u8);
            let aad = [23, 3, 3, 64, 17];
            for len in [0, 1, 16, 17, 127, 128, 129, 4097, 16385] {
                let plain: Vec<u8> = (0..len).map(|i| (i * 37) as u8).collect();
                let (mut expected, mut sealed) = (Vec::new(), vec![0xa7; 3]);
                slow.seal(&nonce, &aad, &plain, &mut expected);
                fast.seal(&nonce, &aad, &plain, &mut sealed);
                assert_eq!(sealed[3..], expected, "seal {len}");
                let mut opened = Vec::new();
                assert!(fast.open(&nonce, &aad, &sealed[3..], &mut opened));
                assert_eq!(opened, plain);
                *sealed.last_mut().unwrap() ^= 1;
                assert!(!fast.open(&nonce, &aad, &sealed[3..], &mut opened));
            }
        }

        fn accelerated(key: &[u8; 16]) -> Aes128Gcm {
            let mut gcm = Aes128Gcm::new(key);
            gcm.set_backend(backend().expect("hardware AES-GCM from the CPU or the JIT host"));
            gcm
        }

        #[test]
        fn nist_gcm_full_and_empty() {
            let gcm = accelerated(&[0; 16]);
            let mut out = Vec::new();
            gcm.seal(&[0; 12], &[], &[], &mut out);
            assert_eq!(out, 0x58e2fccefa7e3061367f1d57a4e7455au128.to_be_bytes());
            out.clear();
            gcm.seal(&[0; 12], &[], &[0; 16], &mut out);
            assert_eq!(out[..16], 0x0388dace60b6a392f328c2b971b2fe78u128.to_be_bytes());
            assert_eq!(out[16..], 0xab6e47d42cec13bdf53a67b21257bddfu128.to_be_bytes());
        }

        #[test]
        fn gcm_unaligned_differential() {
            let mut state = 0xb420_94c6_d07f_8c31u64;
            let mut random = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            };
            let mut lengths = (0..=17).collect::<Vec<_>>();
            lengths.extend([31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257, 4063, 4064, 4065, 16384, 16385, 65536]);
            for _ in 0..6 {
                lengths.push(u16::from_be_bytes([random(), random()]) as usize);
            }
            for len in lengths {
                let key = core::array::from_fn(|_| random());
                let nonce = core::array::from_fn(|_| random());
                let mut aad = vec![0; 1 + random() as usize % 113];
                let mut plain = vec![0; len];
                for b in aad.iter_mut().chain(&mut plain) {
                    *b = random();
                }
                let slow = Aes128Gcm::new(&key);
                let fast = accelerated(&key);
                let mut sealed = vec![0xa7; 3];
                let mut expected = sealed.clone();
                slow.seal(&nonce, &aad, &plain, &mut expected);
                fast.seal(&nonce, &aad, &plain, &mut sealed);
                assert_eq!(sealed, expected, "seal {len}");
                let mut opened = vec![0xc7];
                assert!(fast.open(&nonce, &aad, &sealed[3..], &mut opened));
                assert_eq!(&opened[1..], plain);
                opened.truncate(1);
                aad[0] ^= 1;
                assert!(!fast.open(&nonce, &aad, &sealed[3..], &mut opened));
                aad[0] ^= 1;
                *sealed.last_mut().unwrap() ^= 1;
                assert!(!fast.open(&nonce, &aad, &sealed[3..], &mut opened));
                assert_eq!(opened, [0xc7]);
            }
        }

        #[test]
        fn aes128_gcm_throughput() {
            if std::env::var_os("MAKEPAD_AES_BENCH").is_none() {
                return;
            }
            let gcm = accelerated(&[0x76; 16]);
            let plain = vec![0x4a; 16385];
            let mut sealed = Vec::with_capacity(plain.len() + 16);
            let mut opened = Vec::with_capacity(plain.len());
            let aad = [23, 3, 3, 64, 17];
            for open in [false, true] {
                let start = std::time::Instant::now();
                let mut count = 0u64;
                while start.elapsed().as_millis() < 250 {
                    if open {
                        opened.clear();
                        assert!(gcm.open(&[0; 12], &aad, &sealed, &mut opened));
                        std::hint::black_box(&opened);
                    } else {
                        sealed.clear();
                        gcm.seal(&[0; 12], &aad, &plain, &mut sealed);
                        std::hint::black_box(&sealed);
                    }
                    count += 1;
                }
                let rate = plain.len() as f64 * count as f64 / start.elapsed().as_secs_f64() / 1e6;
                eprintln!("AES-128-GCM {} {rate:.1} MB/s", if open { "open" } else { "seal" });
            }
            assert_eq!(opened, plain);
        }
    }
}

#[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
pub(crate) mod platform {
    use makepad_os_net::aead_ext::Aes256;
    use makepad_os_net::crypto::{self, Aes128};
    use makepad_os_net::tls13::{NegotiatedVersion, TlsCipherSuite, TlsClientConfig, TlsConn, TlsHelloProfile, TlsServerConfig};
    use super::{engine::SocketPump, TlsEngine, TlsIdentity};
    use std::io;
    use std::net::TcpStream;
    use std::time::Instant;

    #[cfg(all(makepad_os, target_arch = "aarch64"))]
    fn resident_ctr(keys: &[u128; 11], nonce: &[u8; 12], data: &mut [u8]) -> bool {
        use std::ffi::{c_char, c_void};
        type Ctr = unsafe extern "C" fn(*const u8, *const u8, *mut u8, usize) -> i32;
        unsafe extern "C" {
            fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        }
        static BACKEND: std::sync::OnceLock<Option<Ctr>> = std::sync::OnceLock::new();
        let Some(ctr) = BACKEND.get_or_init(|| {
            // SAFETY: this versioned symbol belongs to the resident for its lifetime.
            // Older hosts return null and use the portable implementation.
            unsafe {
                let sym = dlsym(std::ptr::null_mut(), c"mkp_aes128_gcm_ctr_v1".as_ptr());
                if sym.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, Ctr>(sym)) }
            }
        }) else {
            #[cfg(not(relax))]
            return super::native_gcm::xor(keys, nonce, data);
            #[cfg(relax)]
            return false;
        };
        // SAFETY: the three buffers are disjoint, live and borrowed only for this call.
        unsafe { ctr(keys.as_ptr().cast(), nonce.as_ptr(), data.as_mut_ptr(), data.len()) == 1 }
    }

    pub(super) struct NativeAes128Ecb(Aes128);
    impl NativeAes128Ecb {
        pub(super) fn new(key: &[u8; 16]) -> io::Result<Self> { Ok(Self(Aes128::new(key))) }
        pub(super) fn encrypt_blocks(&mut self, blocks: &mut [u8]) -> io::Result<()> {
            for blk in blocks.chunks_exact_mut(16) {
                let arr: [u8; 16] = blk.try_into().unwrap();
                blk.copy_from_slice(&self.0.encrypt_block(&arr));
            }
            Ok(())
        }
    }

    pub(super) struct NativeAes256Ecb(Aes256);
    impl NativeAes256Ecb {
        pub(super) fn new(key: &[u8; 32]) -> io::Result<Self> { Ok(Self(Aes256::new(key))) }
        pub(super) fn encrypt_blocks(&mut self, blocks: &mut [u8]) -> io::Result<()> {
            for blk in blocks.chunks_exact_mut(16) {
                let arr: [u8; 16] = blk.try_into().unwrap();
                blk.copy_from_slice(&self.0.encrypt_block(&arr));
            }
            Ok(())
        }
    }

    pub fn generate_p256() -> io::Result<[u8; 97]> {
        let mut seed = [0u8; 32];
        crate::blocking_http::secure_random(&mut seed)?;
        let secret = crypto::p256_secret_from(|d| {
            *d = seed;
            seed = crypto::sha256(&seed);
        });
        crypto::p256_key_from_secret(&secret)
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "P-256 key generation failed"))
    }

    pub fn ecdh_p256(key: &[u8; 97], peer_point: &[u8]) -> io::Result<[u8; 32]> {
        let d: &[u8; 32] = key[65..].try_into().unwrap();
        let pt: &[u8; 65] = peer_point.try_into().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad point"))?;
        crypto::p256_ecdh(d, pt).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid P-256 peer point"))
    }

    pub fn sign_p256_sha256(key: &[u8; 97], msg: &[u8]) -> io::Result<Vec<u8>> {
        let d: &[u8; 32] = key[65..].try_into().unwrap();
        let raw = crypto::p256_sign_rfc6979(d, msg)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid P-256 private key"))?;
        Ok(crypto::ecdsa_der_from_raw(&raw))
    }

    pub fn verify_p256_sha256(point: &[u8], msg: &[u8], sig: &[u8]) -> bool {
        let Ok(pt): Result<&[u8; 65], _> = point.try_into() else { return false };
        let Some(raw) = crypto::ecdsa_raw_from_der(sig) else { return false };
        crypto::p256_verify(pt, msg, &raw)
    }

    pub(crate) struct NativeEngine {
        pub(crate) conn: TlsConn,
    }

    /// A strict server's 256-bit suites, the fastest on this host first. Without AES
    /// instructions ChaCha20 costs far less than the constant-time portable AES.
    pub(crate) fn strict_suites(hardware_aes: bool) -> &'static [TlsCipherSuite] {
        if hardware_aes {
            &[TlsCipherSuite::Aes256GcmSha384, TlsCipherSuite::ChaCha20Poly1305Sha256]
        } else {
            &[TlsCipherSuite::ChaCha20Poly1305Sha256, TlsCipherSuite::Aes256GcmSha384]
        }
    }

    impl NativeEngine {
        fn random() -> io::Result<[[u8; 32]; 3]> {
            let mut bytes = [[0; 32]; 3];
            crate::blocking_http::secure_random(bytes.as_flattened_mut())?;
            Ok(bytes)
        }

        pub(crate) fn client(cfg: TlsClientConfig) -> io::Result<Self> {
            let [hello, x25519, p256] = Self::random()?;
            let conn = TlsConn::new_client(cfg, hello, x25519, p256)?;
            Ok(Self { conn })
        }

        pub(crate) fn strict_client() -> io::Result<Self> {
            // In-band authentication requires a fresh handshake signature
            // (CertificateVerify or TLS 1.2 ServerKeyExchange).
            let mut cfg = TlsClientConfig::insecure(None);
            cfg.hello_profile = TlsHelloProfile::Chromium;
            Self::client(cfg)
        }

        fn server(cfg: TlsServerConfig) -> io::Result<Self> {
            let [hello, x25519, p256] = Self::random()?;
            let conn = TlsConn::new_server(cfg, hello, x25519, p256)?;
            Ok(Self { conn })
        }

        pub(crate) fn strict_server(id: &TlsIdentity) -> io::Result<Self> {
            let mut engine = Self::server(TlsServerConfig { key_x963: id.key, cert_der: id.cert_der.clone() })?;
            engine.conn.prefer_server_suites(strict_suites(super::aes256_gcm_backend().is_some()));
            Ok(engine)
        }

        pub(crate) fn handshake(&mut self) -> io::Result<bool> {
            if !self.conn.handshake_done() { return Ok(false); }
            if let Some(backend) = super::aes128_gcm_backend() {
                self.conn.set_aes128_gcm_backend(backend);
            }
            if let Some(backend) = super::aes256_gcm_backend() {
                self.conn.set_aes256_gcm_backend(backend);
            }
            #[cfg(all(makepad_os, target_arch = "aarch64"))]
            self.conn.set_aes128_ctr(resident_ctr);
            #[cfg(all(not(makepad_os), not(relax), target_arch = "aarch64"))]
            self.conn.set_aes128_ctr(super::native_gcm::xor);
            Ok(true)
        }

        pub(crate) fn is_tls12(&self) -> io::Result<bool> {
            Ok(self.conn.version() == Some(NegotiatedVersion::Tls12Compat))
        }

        pub(crate) fn peer_leaf_der(&self) -> io::Result<Vec<u8>> {
            self.conn.peer_cert_der().map(<[u8]>::to_vec).ok_or_else(|| super::invalid_data("missing TLS server certificate"))
        }

        pub(crate) fn feed(&mut self, bytes: &[u8]) -> io::Result<()> {
            Ok(self.conn.feed_wire(bytes)?)
        }

        pub(crate) fn take(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
            self.conn.take_wire(out);
            Ok(())
        }

        pub(crate) fn read_plain(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.conn.read_app(buf)?;
            if n == 0 && !self.conn.peer_closed() { return Err(io::ErrorKind::WouldBlock.into()); }
            Ok(n)
        }

        pub(crate) fn write_plain(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(self.conn.write_app(bytes)?)
        }

        pub(crate) fn close(&mut self) { self.conn.close_notify(); }
    }

    pub(super) struct ServerConfig {
        cfg: TlsServerConfig,
        intermediates: Vec<Vec<u8>>,
    }

    impl ServerConfig {
        pub(super) fn new(cert: &[u8], key: &super::ServerKey, intermediates: Vec<Vec<u8>>) -> io::Result<Self> {
            let super::ServerKey::P256(key_x963) = key else {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "RSA server keys require the Linux OpenSSL backend"));
            };
            Ok(Self { cfg: TlsServerConfig { key_x963: *key_x963, cert_der: cert.to_vec() }, intermediates })
        }

        pub(super) fn accept(&self, tcp: TcpStream, deadline: Option<Instant>) -> io::Result<ServerStream> {
            let mut native = NativeEngine::server(self.cfg.clone())?;
            native.conn.set_server_intermediates(&self.intermediates)?;
            let engine = TlsEngine::start(native, None, false, None)?;
            SocketPump::handshake(tcp, engine, deadline)
        }
    }

    pub(super) type ServerStream = SocketPump;
}

#[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "linux",
    target_os = "windows",
    target_os = "android"
)))]
mod platform {
    pub(super) use super::unsupported_aes::{NativeAes128Ecb, NativeAes256Ecb};
    use std::io;
    use std::net::TcpStream;

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "TLS server is not available on this target")
    }
    pub fn generate_p256() -> io::Result<[u8; 97]> {
        Err(unsupported())
    }
    pub fn ecdh_p256(_key: &[u8; 97], _peer_point: &[u8]) -> io::Result<[u8; 32]> {
        Err(unsupported())
    }
    pub fn sign_p256_sha256(_key: &[u8; 97], _msg: &[u8]) -> io::Result<Vec<u8>> {
        Err(unsupported())
    }
    pub fn verify_p256_sha256(_point: &[u8], _msg: &[u8], _sig: &[u8]) -> bool {
        false
    }
    pub struct ServerConfig;
    impl ServerConfig {
        pub fn new(_cert: &[u8], _key: &super::ServerKey) -> io::Result<Self> {
            Err(unsupported())
        }
        pub fn accept(&self, _tcp: TcpStream, _deadline: Option<std::time::Instant>) -> io::Result<ServerStream> {
            Err(unsupported())
        }
    }
    pub struct ServerStream(TcpStream);
    impl ServerStream {
        pub fn tcp(&self) -> &TcpStream {
            &self.0
        }
        pub fn buffered(&self) -> usize {
            0
        }
        pub fn finish_write(&mut self) {}
        pub fn shutdown(&mut self) {}
    }
    impl io::Read for ServerStream {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(unsupported())
        }
    }
    impl io::Write for ServerStream {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(unsupported())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn non_strict_server_and_client_handshake() {
        let identity = engine::tests::identity();
        let server = TlsServer::new(identity).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let timeout = Duration::from_secs(5);
        let peer = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut peer = server.accept_until(tcp, Instant::now() + timeout).unwrap();
            #[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
            assert_eq!(peer.inner.engine.native.negotiated_cipher_suite(), 0x1302);
            #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
            assert_eq!(peer.inner.engine.native.conn.cipher_suite(), Some(makepad_os_net::tls13::TlsCipherSuite::Aes128GcmSha256));
            peer.write_all(b"ok").unwrap();
            peer.flush().unwrap();
        });
        let mut client = crate::SocketStream::connect_timeout("127.0.0.1", &port, true, true, timeout).unwrap();
        client.set_read_timeout(Some(timeout)).unwrap();
        let mut response = [0; 2];
        client.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"ok");
        peer.join().unwrap();
    }

    #[test]
    fn pem_blocks_decode_and_refuse() {
        let two = b"outside\n-----BEGIN ONE-----\n YW Jj\t\n-----END ONE-----\n\
                    outside\r\n-----BEGIN TWO-----\r\nZA==\r\n-----END TWO-----\r\noutside";
        assert_eq!(pem::decode(two).unwrap(), [("ONE".into(), b"abc".to_vec()), ("TWO".into(), b"d".to_vec())], "labels and contents in order");
        let data: Vec<u8> = (0..=128).collect();
        let text = pem::encode("DATA", &data);
        assert_eq!(text.lines().skip(1).take(2).map(str::len).collect::<Vec<_>>(), [64, 64], "full PEM lines have 64 columns");
        assert_eq!(pem::decode(text.as_bytes()).unwrap(), [("DATA".into(), data)], "wrapped PEM round trip");
        assert!(pem::decode(b"-----BEGIN ONE-----\nYQ==").is_err(), "missing END");
        assert!(pem::decode(b"-----BEGIN ONE-----\nYQ==\n-----END TWO-----").is_err(), "mismatched END");
        for bad in ["ab!d", "-_==", "Y=AA", "YQ", "YR=="] {
            let text = format!("-----BEGIN ONE-----\n{bad}\n-----END ONE-----");
            assert!(pem::decode(text.as_bytes()).is_err(), "invalid base64 syntax {bad}");
        }
    }

    #[test]
    fn hex_round_trip_and_rejects() {
        let bytes = [0u8, 1, 0xab, 0xff];
        assert_eq!(to_hex(&bytes), "0001abff");
        assert_eq!(from_hex::<4>("0001ABFF"), Some(bytes));
        assert_eq!(from_hex::<4>("00:01:ab:ff"), Some(bytes));
        assert_eq!(from_hex::<4>("0001abf"), None);
        assert_eq!(from_hex::<4>("0001abfg"), None);
    }

    #[test]
    fn der_lengths_and_integers() {
        assert_eq!(x509::tlv(0x04, &[0; 3]), vec![0x04, 3, 0, 0, 0]);
        let long = x509::tlv(0x04, &[0; 300]);
        assert_eq!(&long[..4], &[0x04, 0x82, 0x01, 0x2C]);
        assert_eq!(x509::uint(&[0, 0, 0x80]), vec![0x02, 2, 0x00, 0x80]);
        assert_eq!(x509::uint(&[0, 0, 0x7f]), vec![0x02, 1, 0x7f]);
        assert_eq!(x509::uint(&[0, 0]), vec![0x02, 1, 0x00]);
    }

    #[test]
    fn certificate_times() {
        assert_eq!(x509::time(0), x509::tlv(0x17, b"700101000000Z"));
        // a leap day, and a time of day
        assert_eq!(x509::time(951_831_907), x509::tlv(0x17, b"000229134507Z"));
        // RFC 5280: GeneralizedTime from 2050 on
        assert_eq!(x509::time(2_524_608_000), x509::tlv(0x18, b"20500101000000Z"));
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod server_tests {
    use super::*;
    use std::net::TcpListener;

    fn temp_dir(name: &str) -> PathBuf {
        let mut nonce = [0u8; 8];
        os_random(&mut nonce).unwrap();
        let dir = std::env::temp_dir().join(format!("makepad-tls-{name}-{}", to_hex(&nonce)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(all(target_os = "linux", feature = "pure-rust-tls", not(makepad_os)))]
    #[test]
    fn rust_clients_to_tls12_only_openssl_server() -> io::Result<()> {
        use crate::blocking_http::{self, Request};
        use makepad_os_net::roots::RootStore;
        use makepad_os_net::tls13::{NegotiatedVersion, TlsClientConfig, TlsStream, TlsVerifyMode};
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};

        struct Server {
            dir: PathBuf,
            child: Option<Child>,
        }
        impl Drop for Server {
            fn drop(&mut self) {
                if let Some(child) = &mut self.child {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = fs::remove_dir_all(&self.dir);
            }
        }

        let mut server = Server { dir: temp_dir("tls12"), child: None };
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let host = addr.ip().to_string();
        let id = TlsIdentity::load_or_create_for_names(&server.dir, "localhost", &[SubjectName::Ip(addr.ip())])?;
        let private = x509::sec1_private_key(&id.key[65..], &id.key[..65]);
        write_private(&server.dir.join("key.pem"), pem::encode("EC PRIVATE KEY", &private).as_bytes())?;
        fs::write(server.dir.join("cert.pem"), pem::encode("CERTIFICATE", &id.cert_der))?;
        let log = server.dir.join("server.log");
        drop(listener);
        let child = Command::new("openssl").current_dir(&server.dir)
            .args(["s_server", "-accept", &addr.to_string(), "-naccept", "4", "-tls1_2", "-www", "-state",
                "-cert", "cert.pem", "-key", "key.pem", "-alpn", "http/1.1",
                "-groups", "P-256", "-cipher", "ECDHE-ECDSA-AES256-GCM-SHA384"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(fs::File::create(&log)?).spawn();
        if matches!(&child, Err(e) if e.kind() == io::ErrorKind::NotFound) {
            eprintln!("openssl unavailable for TLS 1.2 interop");
            return Ok(());
        }
        let mut output = BufReader::new(server.child.insert(child?).stdout.take().unwrap());
        assert!(output.by_ref().lines().map_while(Result::ok).any(|s| s.starts_with("ACCEPT")),
            "OpenSSL did not start: {}", fs::read_to_string(&log)?);

        // The public HTTP client uses the embedded roots. Require unknown_ca
        // from the certificate check to prove it reached TLS 1.2 Certificate.
        let timeout = Duration::from_secs(5);
        let req = Request::get(format!("https://{addr}/")).limits(blocking_http::Limits {
            connect_timeout: timeout, idle_timeout: timeout, ..Default::default()
        });
        assert_eq!(blocking_http::request_no_redirect(req).unwrap_err(), blocking_http::Error::Connect);

        fn exchange(mut stream: impl Read + Write) -> io::Result<()> {
            stream.write_all(b"GET / HTTP/1.0\r\n\r\n")?;
            stream.flush()?;
            let mut page = String::new();
            stream.read_to_string(&mut page)?;
            assert!(page.starts_with("HTTP/1.0 200") && page.contains("TLSv1.2"));
            Ok(())
        }
        let connect = || -> io::Result<TcpStream> {
            let tcp = TcpStream::connect_timeout(&addr, timeout)?;
            tcp.set_read_timeout(Some(timeout))?;
            tcp.set_write_timeout(Some(timeout))?;
            Ok(tcp)
        };
        let client = TlsEngine::client(engine::tests::identity(), Some(id.fingerprint))?;
        let mut pump = engine::SocketPump::handshake(connect()?, client, Some(Instant::now() + timeout))?;
        assert!(pump.engine.native.is_tls12()?);
        assert_eq!(pump.engine.server_certificate_der(), Some(id.cert_der.as_slice()));
        exchange(&mut pump)?;
        assert_eq!(pump.engine.feed_ciphertext(&[22]).unwrap_err().to_string(), "TLS renegotiation refused");
        drop(pump);

        let (socket, leaf) = crate::SocketStream::connect_capture(&host, &addr.port().to_string())?;
        assert_eq!(leaf, id.cert_der);
        socket.set_read_timeout(Some(timeout))?;
        exchange(socket)?;

        // Exercise the HTTP client's TLS stream with a per-connection test root.
        let mut roots = RootStore::empty();
        roots.add_cert_der(&id.cert_der).unwrap();
        let mut cfg = TlsClientConfig::webpki(host);
        cfg.verify = TlsVerifyMode::WebPki { roots: roots.into(), now_utc_secs: None };
        cfg.alpn.push(b"http/1.1".to_vec());
        let mut random = [0; 96];
        os_random(&mut random)?;
        let tls = TlsStream::connect(connect()?, cfg, &random)?;
        assert_eq!(tls.conn().version(), Some(NegotiatedVersion::Tls12Compat));
        assert_eq!(tls.conn().negotiated_alpn(), Some(&b"http/1.1"[..]));
        exchange(tls)?;
        let log = fs::read_to_string(log)?;
        assert!(log.contains("alert number 48") || log.contains("alert read:fatal:unknown CA"), "{log}");
        Ok(())
    }

    #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
    #[test]
    fn pem_chain_is_served_leaf_first() -> io::Result<()> {
        let issuer = generate_p256()?;
        let key = generate_p256()?;
        let sign = |tbs: Vec<u8>| -> io::Result<Vec<u8>> {
            Ok(x509::certificate(&tbs, &sign_p256_sha256(&issuer, &tbs)?))
        };
        let ca = sign(x509::ca_tbs("issuer", &issuer[..65]))?;
        let leaf = sign(x509::issued_tbs("issuer", "leaf.example", &x509::p256_spki(&key[..65])))?;
        let chain = pem::encode("CERTIFICATE", &leaf) + &pem::encode("CERTIFICATE", &ca);
        let private = pem::encode("EC PRIVATE KEY", &x509::sec1_private_key(&key[65..], &key[..65]));
        let server = TlsServer::from_certified_key(CertifiedKey::from_pem(chain.as_bytes(), private.as_bytes())?)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port().to_string();
        let peer = std::thread::spawn(move || {
            let (tcp, _) = listener.accept()?;
            server.accept_until(tcp, Instant::now() + Duration::from_secs(5))?.write_all(b"ok")
        });
        let (mut client, chain) = crate::SocketStream::connect_capture_chain("127.0.0.1", &port)?;
        assert_eq!(chain, [leaf, ca]);
        let mut bytes = [0; 2];
        client.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"ok");
        peer.join().unwrap()
    }

    #[test]
    fn certified_key_p256_forms_and_pairs() {
        let key = generate_p256().unwrap();
        let id = TlsIdentity::in_memory(key, "leaf", None).unwrap();
        let cert = pem::encode("CERTIFICATE", &id.cert_der);
        let sec1 = x509::sec1_private_key(&key[65..], &key[..65]);
        let without_point = |scalar: &[u8]| x509::tlv(0x30, &[x509::uint(&[1]), x509::tlv(4, scalar)].concat());
        let bare = without_point(&key[65..]);
        let pkcs8 = pem::encode("PRIVATE KEY", &x509::pkcs8(false, &sec1));
        for text in [&pkcs8, &pem::encode("EC PRIVATE KEY", &sec1), &pem::encode("EC PRIVATE KEY", &bare)] {
            let loaded = CertifiedKey::from_pem(cert.as_bytes(), text.as_bytes()).unwrap();
            assert_eq!(loaded.leaf_der(), &id.cert_der, "loaded the leaf unchanged");
            assert_eq!(loaded.fingerprint(), id.fingerprint, "all key forms give the leaf's fingerprint");
        }
        let refused = |cert: &str, key: &str| {
            CertifiedKey::from_pem(cert.as_bytes(), key.as_bytes()).err().expect("expected refusal")
        };
        let other = generate_p256().unwrap();
        let other_sec1 = x509::sec1_private_key(&other[65..], &other[..65]);
        for wrong in [pem::encode("PRIVATE KEY", &x509::pkcs8(false, &other_sec1)), pem::encode("EC PRIVATE KEY", &without_point(&other[65..]))] {
            assert_eq!(refused(&cert, &wrong).to_string(), "the key does not belong to this certificate", "reject a different pair with or without its public point");
        }
        assert_eq!(refused(&format!("{cert}{cert}"), &pkcs8).to_string(), "duplicate certificate in chain", "refuse duplicate leaves");
        assert_eq!(refused("", &pkcs8).to_string(), "no certificate", "require a leaf");
        assert_eq!(refused(&cert, &pem::encode("ENCRYPTED PRIVATE KEY", &[])).to_string(), "encrypted keys are not supported", "diagnose an encrypted key");
        assert!(refused(&cert, &pem::encode("OTHER", &[])).to_string().contains("OTHER"), "name unknown labels");
        let n = &key[1..33];
        let e = 65537u32.to_be_bytes();
        let tbs = x509::issued_tbs("issuer", "leaf.example", &x509::rsa_spki(n, &e));
        let rsa_leaf = x509::certificate(&tbs, &sign_p256_sha256(&key, &tbs).unwrap());
        let rsa_cert = pem::encode("CERTIFICATE", &rsa_leaf);
        assert_eq!(refused(&rsa_cert, &pkcs8).to_string(), "the key is P-256, the certificate names RSA", "the subject key type comes from SPKI");
        #[cfg(any(target_os = "macos", target_os = "windows", makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
        {
            let rsa = pem::encode("RSA PRIVATE KEY", &x509::placeholder_pkcs1(n, &e));
            let parsed = CertifiedKey::from_pem(rsa_cert.as_bytes(), rsa.as_bytes()).expect("RSA pairs on every OS");
            let err = TlsServer::from_certified_key(parsed).err().expect("RSA serving requires Linux");
            assert_eq!(err.kind(), io::ErrorKind::Unsupported, "RSA parsed and was refused at server creation");
            #[cfg(any(makepad_os, feature = "pure-rust-tls", feature = "makepados"))]
            assert_eq!(err.to_string(), "RSA server keys require the Linux OpenSSL backend");
            #[cfg(not(any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
            assert_eq!(err.to_string(), "RSA server keys are served on Linux only", "diagnose the backend limitation");
        }
        #[cfg(all(unix, not(makepad_os)))]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = temp_dir("pem");
            let (cert_path, key_path) = (dir.join("leaf.pem"), dir.join("key.pem"));
            fs::write(&cert_path, &cert).unwrap();
            write_private(&key_path, pkcs8.as_bytes()).unwrap();
            assert_eq!(CertifiedKey::load(&cert_path, &key_path).unwrap().fingerprint(), id.fingerprint, "load owner-only key");
            fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
            let error = CertifiedKey::load(&cert_path, &key_path).err().expect("refuse exposed key");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "reject mode 0644");
            assert_eq!(fs::metadata(&key_path).unwrap().permissions().mode() & 0o777, 0o644, "load never changes permissions");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(all(unix, not(makepad_os)))]
    #[test]
    fn service_credentials_pass_the_key_check() {
        for mode in [0o600, 0o400] {
            assert!(check_key_mode(mode, false).is_ok(), "accept owner-only key mode {mode:04o}");
        }
        for mode in [0o440, 0o640, 0o604] {
            assert!(check_key_mode(mode, false).is_err(), "refuse ordinary key mode {mode:04o} with group or other access");
        }
        for mode in [0o440, 0o400] {
            assert!(check_key_mode(mode, true).is_ok(), "accept service credential mode {mode:04o}");
        }
        for mode in [0o444, 0o644] {
            assert!(check_key_mode(mode, true).is_err(), "refuse world-readable service credential mode {mode:04o}");
        }

        let dir = Path::new("/run/credentials/u.service");
        let key = dir.join("key");
        assert!(is_service_credential(&key, dir), "recognize a key directly in the credentials directory");
        assert!(is_service_credential(&key, Path::new("/run/credentials/u.service/")), "allow a trailing slash on the directory");
        assert!(!is_service_credential(&dir.join("sub/key"), dir), "exclude nested keys");
        assert!(!is_service_credential(Path::new("/srv/site/tls/key"), dir), "exclude keys outside the credentials directory");
        assert!(!is_service_credential(dir, dir), "exclude the credentials directory itself");
        assert!(!is_service_credential(Path::new("creds/key"), Path::new("creds")), "require an absolute credentials directory");
    }

    #[test]
    fn identity_is_stable_and_private() {
        let dir = temp_dir("identity");
        let a = TlsIdentity::load_or_create(&dir, "makepad tunnel test").unwrap();
        let b = TlsIdentity::load_or_create(&dir, "makepad tunnel test").unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(
            fs::read_to_string(dir.join(FINGERPRINT_FILE)).unwrap().trim(),
            a.fingerprint_hex()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(KEY_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A browser-facing identity names its addresses in a subjectAltName, is valid for under
    /// 398 days, keeps its certificate while the names stay, and makes a new one (same key)
    /// when they change.
    #[test]
    fn browser_identity_names_and_renewal() {
        let dir = temp_dir("names");
        let ip: std::net::IpAddr = "192.0.2.7".parse().unwrap();
        let names = [SubjectName::Ip(ip), SubjectName::Dns("party.example".into())];
        let a = TlsIdentity::load_or_create_for_names(&dir, "party test", &names).unwrap();
        let (point, _) = x509::leaf_point_and_fleet_identity(&a.cert_der).unwrap();
        assert_eq!(&point[..], &a.key[..65]);
        let (_, cert, _) = x509::read_tlv(&a.cert_der).unwrap();
        let (_, tbs, _) = x509::read_tlv(cert).unwrap();
        let mut fields = Vec::new();
        let mut rest = tbs;
        while let Some((tag, content, next)) = x509::read_tlv(rest) {
            fields.push((tag, content));
            rest = next;
        }
        // version, serial, algorithm, issuer, validity
        let (_, validity) = fields[4];
        let (start_tag, start, after) = x509::read_tlv(validity).unwrap();
        let (end_tag, end, _) = x509::read_tlv(after).unwrap();
        assert_eq!((start_tag, end_tag), (0x17, 0x17));
        let day = |t: &[u8]| {
            let n = |i: usize| std::str::from_utf8(&t[i..i + 2]).unwrap().parse::<u32>().unwrap();
            makepad_civil_time::from_ymd(2000 + n(0) as i32, n(2), n(4))
        };
        assert_eq!((day(end) - day(start)) as u64, BROWSER_CERT_DAYS, "validity in days");
        let (_, exts) = fields.iter().find(|(tag, _)| *tag == 0xA3).unwrap();
        assert!(contains(exts, &[0x87, 4, 192, 0, 2, 7]), "the IP is a subjectAltName iPAddress");
        assert!(contains(exts, b"\x82\x0dparty.example"), "the host is a subjectAltName dNSName");
        let again = TlsIdentity::load_or_create_for_names(&dir, "party test", &names).unwrap();
        assert_eq!(again.fingerprint, a.fingerprint, "same names: the same certificate");
        let moved = TlsIdentity::load_or_create_for_names(&dir, "party test", &names[..1]).unwrap();
        assert_ne!(moved.fingerprint, a.fingerprint, "other names: a new certificate");
        assert_eq!(moved.key, a.key, "the key stays");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_hosts_record_then_refuse_a_change() {
        let dir = temp_dir("known");
        let path = dir.join("known_nodes");
        let known = KnownHosts::new(path.clone());
        let kind = |r: io::Result<()>| r.map_err(|e| e.kind());
        assert_eq!(kind(known.observe("10.77.0.5:8123", &[1; 32])), Ok(()), "first contact");
        assert_eq!(known.get("10.77.0.5:8123").unwrap(), Some([1; 32]));
        assert_eq!(kind(known.observe("10.77.0.5:8123", &[1; 32])), Ok(()), "the same again");
        assert_eq!(kind(known.observe("10.77.0.6:8123", &[2; 32])), Ok(()), "another host");
        // A change is refused, reported and logged; the record stays.
        assert_eq!(kind(known.observe("10.77.0.5:8123", &[3; 32])), Err(io::ErrorKind::PermissionDenied));
        assert_eq!(known.get("10.77.0.5:8123").unwrap(), Some([1; 32]));
        assert_eq!(known.get("10.77.0.6:8123").unwrap(), Some([2; 32]));
        assert!(fs::read_to_string(dir.join("known_nodes.log")).unwrap().contains("refused"));
        assert!(fingerprint_changes().iter().any(|c| c.host_port == "10.77.0.5:8123" && c.new == [3; 32]));
        // A damaged file is not first contact, for any host, and is left alone.
        for damaged in [&b"10.77.0.5:8123 0101\n"[..], b"10.77.0.5:8123\n", b"\xff\xfe\n"] {
            fs::write(&path, damaged).unwrap();
            for host in ["10.77.0.5:8123", "10.77.0.7:8123"] {
                assert_eq!(kind(known.observe(host, &[3; 32])), Err(io::ErrorKind::InvalidData), "{damaged:?}");
            }
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
        // Nor is one that cannot be read.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(known.observe("10.77.0.7:8123", &[3; 32]).is_err(), "unreadable");
        fs::remove_dir(&path).unwrap();
        // A first contact that cannot be saved is an error.
        fs::create_dir(path.with_extension(format!("tmp{}", std::process::id()))).unwrap();
        assert!(known.observe("10.77.0.7:8123", &[3; 32]).is_err(), "unwritable");
        assert_eq!(known.get("10.77.0.7:8123").unwrap(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sign_and_verify_round_trip() {
        let key = generate_p256().unwrap();
        let sig = sign_p256_sha256(&key, b"statement").unwrap();
        assert!(verify_p256_sha256(&key[..65], b"statement", &sig));
        assert!(!verify_p256_sha256(&key[..65], b"statemenT", &sig));
        let other = generate_p256().unwrap();
        assert!(!verify_p256_sha256(&other[..65], b"statement", &sig));
        let mut bad = sig.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(!verify_p256_sha256(&key[..65], b"statement", &bad));
        assert!(!verify_p256_sha256(&key[..65], b"statement", b"junk"));
        let raw = ecdsa_raw_from_der(&sig).unwrap();
        assert_eq!(x509::ecdsa_sig_from_raw(&raw), sig);
    }

    #[test]
    fn ecdh_agreement_and_invalid_points() {
        let a = generate_p256().unwrap();
        let b = generate_p256().unwrap();
        let c = generate_p256().unwrap();
        let shared = ecdh_p256(&a, &b[..65]).unwrap();
        assert_eq!(shared, ecdh_p256(&b, &a[..65]).unwrap());
        assert_ne!(shared, ecdh_p256(&a, &c[..65]).unwrap());
        assert!(ecdh_p256(&a, &[]).is_err());
        assert!(ecdh_p256(&a, &b[..64]).is_err());
        assert!(ecdh_p256(&a, &b[..66]).is_err());
        let mut bad = b[..65].to_vec();
        bad[0] = 0x02;
        assert!(ecdh_p256(&a, &bad).is_err());
        // Correct encoding, but (0, 0) is not on P-256.
        bad.fill(0);
        bad[0] = 0x04;
        assert!(ecdh_p256(&a, &bad).is_err());
    }

    #[test]
    fn ecdh_fixed_vector() {
        // Generated with Python cryptography on Linux (SECP256R1, ECDH).
        // Private scalars: 0x123456789abcdef and 0xfedcba987654321.
        let a: [u8; X963_KEY_LEN] = from_hex(concat!(
            "043988322ab9f52c7f11d5d1aa92a2ac0b00275bcad8e934682257323fda6724828",
            "55b7389f116c19c0014311c3d57dc02001e3a0ec8bd90c797732034aacd9918",
            "0000000000000000000000000000000000000000000000000123456789abcdef",
        )).unwrap();
        let b: [u8; X963_KEY_LEN] = from_hex(concat!(
            "0453c5a47b0f3273d7333320d3dc363b241a99928781b9d8827d9660a01dcdf9e9",
            "8024c87efd5c1388f0a6c3d274467f4824d89218ce12550c298f6a9b393efe20",
            "0000000000000000000000000000000000000000000000000fedcba987654321",
        )).unwrap();
        let expected: [u8; 32] = from_hex(
            "af63d94b658133fdfcf48a473d136e30e075bc1eb943a38f55c7a445367ffe5a",
        ).unwrap();
        assert_eq!(ecdh_p256(&a, &b[..65]).unwrap(), expected);
        assert_eq!(ecdh_p256(&b, &a[..65]).unwrap(), expected);
    }

    /// A server that writes with a short send timeout to a client that reads slowly, retrying
    /// each `WouldBlock`/`TimedOut` as the remote desktop link's `write_all` does: every byte arrives once, in
    /// order (Windows: a send that ran into SO_SNDTIMEO had sent part of a record that was then
    /// sent again, and the client's next record failed to decrypt).
    #[test]
    fn send_timeouts_keep_the_stream_intact() {
        let dir = temp_dir("timeouts");
        let identity = TlsIdentity::load_or_create(&dir, "makepad tunnel test").unwrap();
        let server = TlsServer::new(identity).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        const TOTAL: usize = 48 << 20;
        let pattern = |i: usize| (i as u32).wrapping_mul(2654435761).to_le_bytes()[1];
        let handle = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut s = server.accept(tcp).unwrap();
            s.set_write_timeout(Some(Duration::from_millis(1))).unwrap();
            assert_eq!(s.try_read(&mut [0]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
            let chunk: Vec<u8> = (0..TOTAL).map(pattern).collect();
            let (mut done, mut stalls) = (0usize, 0u64);
            while done < TOTAL {
                let end = (done + 300_000).min(TOTAL);
                match s.write(&chunk[done..end]) {
                    Ok(n) => done += n,
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => stalls += 1,
                    Err(e) => panic!("write: {e}"),
                }
            }
            loop {
                match s.flush() {
                    Ok(()) => break,
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => stalls += 1,
                    Err(e) => panic!("flush: {e}"),
                }
            }
            stalls
        });
        let (mut client, _) = crate::SocketStream::connect_capture("127.0.0.1", &port).unwrap();
        let mut got = 0usize;
        let mut buf = vec![0u8; 64 << 10];
        let mut reads = 0u64;
        while got < TOTAL {
            let n = client.read(&mut buf).unwrap();
            assert!(n > 0, "closed after {got} bytes");
            for (k, b) in buf[..n].iter().enumerate() {
                assert_eq!(*b, pattern(got + k), "byte {} differs", got + k);
            }
            got += n;
            reads += 1;
            // a reader that falls behind now and then: the server's socket fills up
            if reads % 64 == 0 {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let stalls = handle.join().unwrap();
        assert!(stalls > 0, "the server never ran into its send timeout: the test proves nothing");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The OS server stack against the OS client stack, with the pin.
    #[test]
    fn pinned_round_trip_and_wrong_pin() {
        let dir = temp_dir("server");
        let identity = TlsIdentity::load_or_create(&dir, "makepad tunnel test").unwrap();
        let pin = identity.fingerprint;
        let certificate = identity.cert_der.clone();
        let server = TlsServer::new(identity).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let handle = std::thread::spawn(move || {
            let mut outcomes = Vec::new();
            for _ in 0..2 {
                let (tcp, _) = listener.accept().unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                match server.accept(tcp) {
                    Ok(mut s) => {
                        // A client that rejects the pin after the handshake
                        // (OpenSSL, WinRT) closes here: no data arrives.
                        let mut buf = [0u8; 5];
                        let served = s.read_exact(&mut buf).is_ok()
                            && s.write_all(&buf).is_ok()
                            && s.write_all(&vec![0x42u8; 300_000]).is_ok()
                            && s.flush().is_ok();
                        outcomes.push(served);
                    }
                    Err(_) => outcomes.push(false),
                }
            }
            outcomes
        });
        let (mut client, chain) = crate::SocketStream::connect_capture_chain("127.0.0.1", &port).unwrap();
        assert_eq!(chain.first(), Some(&certificate), "chain capture returns the server leaf first");
        assert_eq!(fingerprint(&chain[0]), pin, "the captured fingerprint is the server certificate's");
        client.write_all(b"hello").unwrap();
        let mut echo = [0u8; 5];
        client.read_exact(&mut echo).unwrap();
        assert_eq!(&echo, b"hello");
        let mut big = vec![0u8; 300_000];
        client.read_exact(&mut big).unwrap();
        assert!(big.iter().all(|b| *b == 0x42));

        let (mut second, again) = crate::SocketStream::connect_capture("127.0.0.1", &port).unwrap();
        assert_eq!(again, certificate);
        assert_eq!(fingerprint(&again), pin);
        second.shutdown();
        let outcomes = handle.join().unwrap();
        assert!(outcomes[0]);
        let _ = fs::remove_dir_all(&dir);
    }
}
