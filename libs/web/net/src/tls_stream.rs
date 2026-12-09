//! The browser's byte stream to an origin: plain TCP, or TCP under the pure-Rust TLS 1.3 client
//! of `makepad_os_net::tls13` (RFC 8446, Web PKI with the embedded Mozilla roots, ALPN).
//!
//! There is no platform TLS and no TLS 1.2: every `https` connection is TLS 1.3 from this
//! crate's own code on every platform. A handshake that fails, a certificate error above all,
//! fails the connection; nothing is retried with weaker settings.
//!
//! The TCP connect tries the resolved addresses with both families interleaved (RFC 8305 §4:
//! the first address's family, then the other, alternating), so a dead IPv6 path costs one
//! bounded attempt instead of the whole timeout. Attempts run one after another: each but the
//! last waits at most `ATTEMPT_MAX` or its share of what is left of `timeout`.
//!
//! Cost: one DNS lookup, one TCP connect per address tried and one TLS 1.3 handshake (one
//! round trip, one X25519 exchange, a chain verification); then one AEAD pass per record.
#![forbid(unsafe_code)]
use crate::timing::{micros, ConnectTiming};
use makepad_network::os_random;
use makepad_os_net::tls13::{TlsClientConfig, TlsHelloProfile, TlsSessionCache, TlsSessionKey, TlsStream};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// The longest a connect to one address may take while other addresses are left.
const ATTEMPT_MAX: Duration = Duration::from_secs(2);
/// How long a closing TLS stream may wait to send its close_notify.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

pub(crate) fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

const MAX_CERT_UNCOMPRESSED: usize = 256 << 10;

pub(crate) fn decompress_tls_cert(alg: u16, compressed: &[u8], uncompressed_len: usize) -> Option<Vec<u8>> {
    use brotli_decompressor::{BrotliDecompressStream, BrotliResult, BrotliState, StandardAlloc};
    if !(1..=MAX_CERT_UNCOMPRESSED).contains(&uncompressed_len) { return None; }
    match alg {
        1 => {
            let mut out = vec![0; uncompressed_len];
            let (used, written) = makepad_fast_inflate::zlib_decompress(compressed, &mut out).ok()?;
            (used == compressed.len() && written == uncompressed_len).then_some(out)
        }
        2 if !compressed.first().is_some_and(|b| b & 0x7f == 0x11) => {
            let mut out = vec![0; uncompressed_len];
            let mut state = BrotliState::new_strict(StandardAlloc::default(), StandardAlloc::default(), StandardAlloc::default());
            let (mut available_in, mut available_out) = (compressed.len(), out.len());
            let (mut input_offset, mut output_offset, mut total_out) = (0, 0, 0);
            let result = BrotliDecompressStream(
                &mut available_in, &mut input_offset, compressed,
                &mut available_out, &mut output_offset, &mut out, &mut total_out, &mut state,
            );
            (matches!(result, BrotliResult::ResultSuccess) && available_in == 0 && input_offset == compressed.len()
                && output_offset == uncompressed_len && available_out == 0 && total_out == uncompressed_len).then_some(out)
        }
        _ => None,
    }
}

pub(crate) fn apply_browser_tls_compress(cfg: &mut TlsClientConfig) {
    if cfg.cert_decompressor.is_none() {
        cfg.cert_compress_algs = match cfg.hello_profile {
            TlsHelloProfile::Safari => vec![1],
            TlsHelloProfile::Chromium => vec![2],
        };
        cfg.cert_decompressor = Some(decompress_tls_cert);
    }
}

pub(crate) fn tls_hello_profile(profile: crate::H2Profile) -> TlsHelloProfile {
    match profile {
        crate::H2Profile::Safari => TlsHelloProfile::Safari,
        crate::H2Profile::Chromium => TlsHelloProfile::Chromium,
    }
}

pub(crate) fn default_tls_config(host: &str, local_route: bool) -> TlsClientConfig {
    default_tls_config_for_profile(host, local_route, TlsHelloProfile::Safari)
}

/// The inspector pin applies to a local origin reached over a local route.
pub(crate) fn default_tls_config_for_profile(
    host: &str, local_route: bool, hello_profile: TlsHelloProfile,
) -> TlsClientConfig {
    let mut cfg = config_with_pin(host, local_route, || std::env::var("MAKEPAD_NATIVE_LOOPBACK_PIN_SHA256").ok());
    cfg.hello_profile = hello_profile;
    apply_browser_tls_compress(&mut cfg);
    cfg
}

fn config_with_pin(host: &str, local_route: bool, read_pin: impl FnOnce() -> Option<String>) -> TlsClientConfig {
    if local_route && is_loopback_host(host) {
        if let Some(hex) = read_pin().filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
            let mut pin = [0; 32];
            for (i, byte) in pin.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("two ASCII hex digits");
            }
            return TlsClientConfig::pinned(Some(host.into()), pin);
        }
    }
    TlsClientConfig::webpki(host)
}

fn tcp_session_cache() -> &'static TlsSessionCache {
    static CACHE: std::sync::OnceLock<TlsSessionCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(TlsSessionCache::new)
}

pub(crate) enum BrowserStream {
    Plain(TcpStream),
    PureTls13(TlsStream<TcpStream>, Option<TlsSessionKey>),
}

impl BrowserStream {
    pub(crate) fn tls_info(&self) -> (u16, u16) {
        match self {
            Self::PureTls13(tls, _) => tls.conn().cipher_suite().map_or((0, 0), |s| (0x0304, s as u16)),
            Self::Plain(_) => (0, 0),
        }
    }

    /// TLS to `host:port`, offering `protocols` in ALPN. Use Web PKI or the local inspector pin.
    pub(crate) fn connect_https(host: &str, port: u16, protocols: &[&[u8]], timeout: Duration) -> io::Result<Self> {
        Self::connect_https_timed(host, port, protocols, timeout, None)
    }

    /// `connect_https`, with the DNS, TCP and TLS phases written to `timing` when it is given.
    pub(crate) fn connect_https_timed(
        host: &str, port: u16, protocols: &[&[u8]], timeout: Duration, timing: Option<&mut ConnectTiming>,
    ) -> io::Result<Self> {
        Self::connect_https_profiled_timed(host, port, protocols, TlsHelloProfile::Safari, timeout, timing)
    }

    pub(crate) fn connect_https_profiled_timed(
        host: &str, port: u16, protocols: &[&[u8]], hello_profile: TlsHelloProfile,
        timeout: Duration, timing: Option<&mut ConnectTiming>,
    ) -> io::Result<Self> {
        Self::connect_tls_with(host, port, timeout, timing, |tcp| {
            let local = is_loopback_host(host) && tcp.peer_addr()?.ip().is_loopback();
            let mut cfg = match hello_profile {
                TlsHelloProfile::Safari => default_tls_config(host, local),
                TlsHelloProfile::Chromium => default_tls_config_for_profile(host, local, hello_profile),
            };
            cfg.alpn = protocols.iter().map(|p| p.to_vec()).collect();
            Ok(cfg)
        })
    }

    /// TLS 1.3 to `host:port` under `cfg` (its server name, verification and ALPN).
    pub(crate) fn connect_tls(host: &str, port: u16, cfg: TlsClientConfig, timeout: Duration) -> io::Result<Self> {
        Self::connect_tls_timed(host, port, cfg, timeout, None)
    }

    /// `connect_tls`, with the DNS, TCP and TLS phases written to `timing` when it is given.
    /// Without it the clock is read only for the connect deadline, as before.
    pub(crate) fn connect_tls_timed(
        host: &str, port: u16, cfg: TlsClientConfig, timeout: Duration, timing: Option<&mut ConnectTiming>,
    ) -> io::Result<Self> {
        Self::connect_tls_with(host, port, timeout, timing, |_| Ok(cfg))
    }

    fn connect_tls_with(
        host: &str, port: u16, timeout: Duration, mut timing: Option<&mut ConnectTiming>,
        config: impl FnOnce(&TcpStream) -> io::Result<TlsClientConfig>,
    ) -> io::Result<Self> {
        let tcp = connect_tcp_timed(host, port, timeout, timing.as_deref_mut())?;
        let mut cfg = config(&tcp)?;
        let key = cfg.resumption_ticket.is_none().then(|| TlsSessionKey::for_config(host, port, &cfg)).flatten();
        if let Some(key) = &key { cfg.resumption_ticket = tcp_session_cache().take(key); }
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;
        let mut random = [0u8; 96];
        os_random(&mut random)?;
        let started = timing.is_some().then(Instant::now);
        let tls = TlsStream::connect(tcp, cfg, &random)?;
        if let (Some(timing), Some(started)) = (timing, started) {
            timing.tls_us = micros(started.elapsed());
        }
        Ok(Self::PureTls13(tls, key))
    }

    pub(crate) fn connect_plain(host: &str, port: u16, timeout: Duration) -> io::Result<Self> {
        connect_tcp_timed(host, port, timeout, None).map(Self::Plain)
    }

    pub(crate) fn connect_plain_timed(
        host: &str, port: u16, timeout: Duration, timing: Option<&mut ConnectTiming>,
    ) -> io::Result<Self> {
        connect_tcp_timed(host, port, timeout, timing).map(Self::Plain)
    }

    /// The protocol the server chose in ALPN; `None` for plain TCP or no ALPN.
    pub(crate) fn negotiated_alpn(&self) -> Option<&[u8]> {
        match self {
            Self::Plain(_) => None,
            Self::PureTls13(tls, _) => tls.conn().negotiated_alpn(),
        }
    }

    /// A second handle to the TCP socket, for readiness polling (`peek`) and non-blocking reads.
    pub(crate) fn try_clone_tcp(&self) -> io::Result<TcpStream> {
        self.tcp().try_clone()
    }

    /// Plaintext already decrypted and waiting to be read.
    pub(crate) fn buffered(&self) -> usize {
        match self {
            Self::Plain(_) => 0,
            Self::PureTls13(tls, _) => tls.buffered(),
        }
    }

    pub(crate) fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.tcp().set_read_timeout(t)
    }

    pub(crate) fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.tcp().set_write_timeout(t)
    }

    fn store_tickets(tls: &mut TlsStream<TcpStream>, key: &Option<TlsSessionKey>) {
        let tickets = tls.take_session_tickets();
        if let Some(key) = key {
            for ticket in tickets { tcp_session_cache().put(key.clone(), ticket); }
        }
    }

    /// Sends close_notify when it can within `CLOSE_WAIT`, then shuts the socket both ways.
    pub(crate) fn shutdown(&mut self) {
        if let Self::PureTls13(tls, key) = self {
            Self::store_tickets(tls, key);
            let _ = tls.get_ref().set_write_timeout(Some(CLOSE_WAIT));
            let _ = tls.close();
        }
        let _ = self.tcp().shutdown(Shutdown::Both);
    }

    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::PureTls13(tls, _) => tls.get_ref(),
        }
    }
}

impl Read for BrowserStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(buf),
            Self::PureTls13(tls, key) => {
                let read = tls.read(buf);
                Self::store_tickets(tls, key);
                read
            }
        }
    }
}

impl Write for BrowserStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::PureTls13(tls, _) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::PureTls13(tls, _) => tls.flush(),
        }
    }
}

/// `addrs` with the families alternating, starting with the first one's (RFC 8305 §4).
pub(crate) fn interleave_families(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let addrs: Vec<SocketAddr> = addrs.into_iter().collect();
    let Some(first_v6) = addrs.first().map(SocketAddr::is_ipv6) else { return addrs };
    let (mut same, mut other): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv6() == first_v6);
    let mut out = Vec::with_capacity(same.len() + other.len());
    same.reverse();
    other.reverse();
    while let Some(a) = same.pop() {
        out.push(a);
        out.extend(other.pop());
    }
    out.extend(other.into_iter().rev());
    out
}

/// A TCP connection to the first of `host`'s addresses that answers within `timeout` in all,
/// with Nagle off (requests and HTTP/2 frames go out whole). `timing` takes the DNS lookup and
/// the connect (failed attempts included) apart.
fn connect_tcp_timed(
    host: &str, port: u16, timeout: Duration, mut timing: Option<&mut ConnectTiming>,
) -> io::Result<TcpStream> {
    let started = Instant::now();
    let deadline = started + timeout;
    let addrs = interleave_families((host, port).to_socket_addrs()?);
    if let Some(timing) = timing.as_deref_mut() {
        timing.dns_us = micros(started.elapsed());
    }
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address for host");
    for (i, addr) in addrs.iter().enumerate() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
        }
        let remaining = (addrs.len() - i) as u32;
        let budget = if remaining == 1 { left } else { (left / remaining).min(ATTEMPT_MAX) };
        match TcpStream::connect_timeout(addr, budget.max(Duration::from_millis(1))) {
            Ok(tcp) => {
                tcp.set_nodelay(true)?;
                if let Some(timing) = timing {
                    timing.tcp_us = micros(started.elapsed()).saturating_sub(timing.dns_us);
                }
                return Ok(tcp);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::tls13::TlsVerifyMode;

    #[test]
    fn browser_certificate_codecs_require_exact_input_and_output() {
        use makepad_os_net::tls13::{decompress_certificate, TlsError};
        let plain = b"hello\n";
        for (profile, alg, compressed) in [
            (TlsHelloProfile::Safari, 1u16, makepad_fast_inflate::zlib_compress(plain, 6)),
            (TlsHelloProfile::Chromium, 2, b"\x8f\x02\x80hello\n\x03".to_vec()),
        ] {
            let mut cfg = TlsClientConfig::insecure(None);
            cfg.hello_profile = profile;
            apply_browser_tls_compress(&mut cfg);
            assert_eq!(cfg.cert_compress_algs, [alg]);
            let message = |data: &[u8], len: usize| {
                let mut body = alg.to_be_bytes().to_vec();
                body.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
                body.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
                body.extend_from_slice(data);
                body
            };
            let decode = |data: &[u8], len| decompress_certificate(&message(data, len), &cfg, MAX_CERT_UNCOMPRESSED);
            assert_eq!(decode(&compressed, plain.len()).unwrap(), plain);
            assert_eq!(decode(&compressed, plain.len() + 1), Err(TlsError::BadCertificate));
            assert_eq!(decode(&compressed, plain.len() - 1), Err(TlsError::BadCertificate));
            let mut trailing = compressed;
            trailing.push(0);
            assert_eq!(decode(&trailing, plain.len()), Err(TlsError::BadCertificate));
            assert_eq!(decode(&trailing, MAX_CERT_UNCOMPRESSED + 1), Err(TlsError::DecodeError));
        }
    }

    #[test]
    fn loopback_pin_ignored_for_non_loopback_hosts() {
        for (host, local) in [("example.test", true), ("localhost.example.test", true), ("localhost.", true),
            ("127.0.0.2", true), ("[::1]", true), ("localhost", false)] {
            let cfg = config_with_pin(host, local, || panic!("pin consulted for {host}, local route = {local}"));
            assert!(matches!(cfg.verify, TlsVerifyMode::WebPki { .. }));
        }
        for host in ["localhost", "LOCALhost", "127.0.0.1", "::1"] {
            let cfg = config_with_pin(host, true, || Some("aB".repeat(32)));
            assert_eq!(cfg.server_name.as_deref(), Some(host));
            assert!(matches!(cfg.verify, TlsVerifyMode::PinnedSha256(pin) if pin == [0xab; 32]));
        }
        for invalid in [None, Some("ab".repeat(31)), Some("zz".repeat(32)), Some("é".repeat(32))] {
            assert!(matches!(config_with_pin("localhost", true, || invalid).verify, TlsVerifyMode::WebPki { .. }));
        }
    }
}
