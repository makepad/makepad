//! Pure-Rust TLS sockets backed by the same record engine as `TlsServer` and `TlsEngine`.

pub use crate::tls::aes128_gcm_backend;
use crate::tls::{engine::SocketPump, platform::NativeEngine, TlsEngine};
use makepad_os_net::tls13::{TlsClientConfig, TlsSessionTicket};
use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

/// Connection options for [`connect_tls`].
#[derive(Clone, Debug, Default)]
pub struct TlsConfig {
    /// When `true`, skips CA/hostname/time verification (for `connect_capture` or explicit opt-out).
    pub ignore_ssl_cert: bool,
    /// Optional ALPN protocol offers in preference order (e.g. `b"http/1.1"`).
    pub alpn: Vec<Vec<u8>>,
    /// Optional handshake timeout applied to socket read/write during the TLS handshake.
    pub timeout: Option<Duration>,
}

/// TLS over a connected TCP socket. Certificate verification is on by default.
pub struct MakepadOsTlsStream {
    inner: SocketPump,
    capture: Option<Capture>,
}

// Only an explicit capture can lend a ticket to another channel. The port can
// change (FTPS), but the host and the session's authenticated identity cannot.
struct Capture {
    host: String,
    tickets: RefCell<Vec<TlsSessionTicket>>,
}

impl Capture {
    fn take_ticket(&self, host: &str) -> io::Result<TlsSessionTicket> {
        if !self.host.eq_ignore_ascii_case(host) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "TLS session is for a different host"));
        }
        let mut tickets = self.tickets.borrow_mut();
        while let Some(ticket) = tickets.pop() {
            if ticket.usable() { return Ok(ticket); }
        }
        Err(io::Error::new(io::ErrorKind::Unsupported, "no usable TLS session ticket"))
    }
}

fn client_config(host: &str, ignore_ssl_cert: bool) -> TlsClientConfig {
    if ignore_ssl_cert {
        TlsClientConfig::insecure(Some(host.to_owned()))
    } else {
        TlsClientConfig::webpki(host)
    }
}

/// Performs a pure-Rust TLS client handshake over `tcp` for `host`.
pub fn connect_tls(tcp: TcpStream, host: &str, config: &TlsConfig) -> io::Result<MakepadOsTlsStream> {
    crate::socket_stream::validate_alpn(&config.alpn)?;
    let deadline = SocketPump::handshake_deadline(config.timeout)?;
    let mut cfg = client_config(host, config.ignore_ssl_cert);
    cfg.alpn = config.alpn.clone();
    MakepadOsTlsStream::connect(tcp, cfg, deadline)
}

impl MakepadOsTlsStream {
    fn connect(tcp: TcpStream, cfg: TlsClientConfig, deadline: Option<Instant>) -> io::Result<Self> {
        let engine = TlsEngine::start(NativeEngine::client(cfg)?, None, false, None)?;
        Ok(Self { inner: SocketPump::handshake(tcp, engine, deadline)?, capture: None })
    }

    fn keep_tickets(&mut self) {
        if let Some(session) = &mut self.capture {
            for ticket in self.inner.engine.native.conn.take_session_tickets() {
                ticket.queue(session.tickets.get_mut());
            }
        }
    }

    fn into_captured(self) -> io::Result<(SocketStream, Vec<u8>)> {
        let leaf = self.inner.engine.server_certificate_der().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "the TLS server presented no certificate")
        })?.to_vec();
        Ok((SocketStream::Tls(Box::new(self)), leaf))
    }

    pub fn peer_cert_der(&self) -> Option<Vec<u8>> {
        self.inner.engine.native.conn.peer_cert_der().map(|der| der.to_vec())
    }

    pub fn peer_cert_chain_der(&self) -> Vec<Vec<u8>> {
        self.inner.engine.native.conn.peer_cert_chain_der().to_vec()
    }

    pub fn negotiated_alpn(&self) -> Option<&[u8]> {
        self.inner.engine.native.conn.negotiated_alpn()
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.tcp().set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.tcp().set_write_timeout(timeout)
    }

    pub fn try_clone_tcp(&self) -> io::Result<TcpStream> {
        self.inner.tcp().try_clone()
    }

    pub fn buffered(&self) -> usize {
        self.inner.buffered()
    }

    pub fn shutdown(&mut self) {
        self.inner.shutdown();
    }
}

impl Read for MakepadOsTlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        // NewSessionTicket is a post-handshake message. It can arrive even
        // when the application read itself times out.
        self.keep_tickets();
        result
    }
}

impl Write for MakepadOsTlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) enum SocketStream {
    Plain(TcpStream),
    Tls(Box<MakepadOsTlsStream>),
}

impl SocketStream {
    fn tcp_connect(site: &str, host: &str, port: &str, timeout: Option<Duration>) -> io::Result<TcpStream> {
        let port = port.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad port"))?;
        let tcp = crate::lan::connect_host(site, host, port, timeout)?;
        let _ = tcp.set_nodelay(true);
        Ok(tcp)
    }

    pub fn connect(
        host: &str,
        port: &str,
        use_tls: bool,
        ignore_ssl_cert: bool,
        timeout: Option<Duration>,
        protocols: &[&[u8]],
    ) -> io::Result<Self> {
        let deadline = SocketPump::handshake_deadline(timeout.filter(|_| use_tls))?;
        let tcp = Self::tcp_connect("socket stream", host, port, timeout)?;
        if !use_tls { return Ok(Self::Plain(tcp)); }
        let mut cfg = client_config(host, ignore_ssl_cert);
        cfg.alpn = protocols.iter().map(|p| p.to_vec()).collect();
        Ok(Self::Tls(Box::new(MakepadOsTlsStream::connect(tcp, cfg, deadline)?)))
    }

    pub fn negotiated_alpn(&self) -> Option<&[u8]> {
        match self {
            Self::Plain(_) => None,
            Self::Tls(tls) => tls.negotiated_alpn(),
        }
    }

    pub fn into_tls(self, host: &str, ignore_ssl_cert: bool, timeout: Option<Duration>) -> io::Result<Self> {
        let Self::Plain(tcp) = self else { return Ok(self); };
        let cfg = TlsConfig { ignore_ssl_cert, timeout, ..TlsConfig::default() };
        Ok(Self::Tls(Box::new(connect_tls(tcp, host, &cfg)?)))
    }

    fn capture(host: &str, port: &str, resume: Option<&Self>) -> io::Result<MakepadOsTlsStream> {
        let mut cfg = TlsClientConfig::insecure(Some(host.to_owned()));
        let mut leaf = None;
        if let Some(previous) = resume {
            let (session, der) = match previous {
                Self::Tls(tls) => tls.capture.as_ref().zip(tls.inner.engine.server_certificate_der()),
                Self::Plain(_) => None,
            }.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no captured TLS session to resume"))?;
            cfg.resumption_ticket = Some(session.take_ticket(host)?);
            // A resumed handshake proves possession of the session secret
            // instead of sending a new Certificate message.
            leaf = Some(der.to_vec());
        }
        let tcp = Self::tcp_connect("fleet tls", host, port, Some(Duration::from_secs(5)))?;
        let deadline = SocketPump::handshake_deadline(Some(Duration::from_secs(20)))?;
        let engine = TlsEngine::start(NativeEngine::client(cfg)?, leaf, resume.is_none(), None)?;
        let inner = SocketPump::handshake(tcp, engine, deadline)?;
        if resume.is_some() && !inner.engine.native.conn.resumed() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "the server did not resume the TLS session"));
        }
        let capture = Capture { host: host.to_owned(), tickets: RefCell::default() };
        let mut tls = MakepadOsTlsStream { inner, capture: Some(capture) };
        tls.keep_tickets();
        Ok(tls)
    }

    pub fn connect_capture(host: &str, port: &str) -> io::Result<(Self, Vec<u8>)> {
        Self::capture(host, port, None)?.into_captured()
    }

    pub fn connect_capture_resuming(host: &str, port: &str, session_of: &Self) -> io::Result<(Self, Vec<u8>)> {
        Self::capture(host, port, Some(session_of))?.into_captured()
    }

    pub fn connect_capture_chain(host: &str, port: &str) -> io::Result<(Self, Vec<Vec<u8>>)> {
        let tls = Self::capture(host, port, None)?;
        let chain = tls.peer_cert_chain_der();
        Ok((Self::Tls(Box::new(tls)), chain))
    }

    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => tls.inner.tcp(),
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.tcp().set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.tcp().set_write_timeout(timeout)
    }

    pub fn try_clone_tcp(&self) -> io::Result<TcpStream> {
        self.tcp().try_clone()
    }

    pub fn buffered(&self) -> usize {
        match self {
            Self::Plain(_) => 0,
            Self::Tls(tls) => tls.buffered(),
        }
    }

    pub fn shutdown(&mut self) {
        match self {
            Self::Plain(tcp) => { let _ = tcp.shutdown(Shutdown::Both); }
            Self::Tls(tls) => tls.shutdown(),
        }
    }
}

impl Read for SocketStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(buf),
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for SocketStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::crypto;
    use makepad_os_net::tls13::{TlsServerConfig, TlsStream as NetTlsStream};
    use std::net::TcpListener;
    use std::thread;

    fn server_config() -> TlsServerConfig {
        let mut secret = [0u8; 32];
        secret[31] = 7;
        let key = crypto::p256_key_from_secret(&secret).unwrap();
        let cert_der = crypto::build_p256_x509_cert(&key, "localhost", None);
        TlsServerConfig { key_x963: key, cert_der }
    }

    #[test]
    fn makepad_os_tls_loopback_capture_and_roundtrip() -> io::Result<()> {
        let config = server_config();
        let expected_cert = config.cert_der.clone();

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let srv = thread::spawn(move || -> io::Result<()> {
            let (sock, _) = listener.accept()?;
            let mut rnd = [0u8; 96];
            crate::os_random(&mut rnd)?;
            let mut tls = NetTlsStream::accept_alpn(sock, config, &rnd, &[b"h2", b"http/1.1"])?;
            assert_eq!(tls.conn().negotiated_alpn(), Some(&b"h2"[..]));
            let mut buf = [0u8; 16];
            let n = tls.read(&mut buf)?;
            tls.write_all(&buf[..n])?;
            tls.close()?;
            Ok(())
        });

        let tcp = TcpStream::connect(addr)?;
        let mut client = connect_tls(
            tcp,
            "localhost",
            &TlsConfig {
                ignore_ssl_cert: true,
                alpn: vec![b"http/1.1".to_vec(), b"h2".to_vec()],
                timeout: Some(Duration::from_secs(5)),
            },
        )?;
        assert_eq!(client.peer_cert_der().as_deref(), Some(expected_cert.as_slice()));
        assert_eq!(client.peer_cert_chain_der().len(), 1);
        assert_eq!(client.negotiated_alpn(), Some(&b"h2"[..]));
        assert_eq!(client.try_clone_tcp()?.read_timeout()?, None);
        assert_eq!(client.try_clone_tcp()?.write_timeout()?, None);
        client.write_all(b"ping-os-tls")?;
        client.flush()?;
        let mut got = [0u8; 16];
        let n = client.read(&mut got)?;
        assert_eq!(&got[..n], b"ping-os-tls");
        client.shutdown();
        srv.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn socket_stream_requires_trust_and_a_matching_session() -> io::Result<()> {
        let config = server_config();
        let expected_cert = config.cert_der.clone();
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port().to_string();
        let host = "127.0.0.1";
        let srv = thread::spawn(move || -> io::Result<()> {
            let mut rnd = [0u8; 96];
            crate::os_random(&mut rnd)?;
            let (sock, _) = listener.accept()?;
            assert!(NetTlsStream::accept_alpn(sock, config.clone(), &rnd, &[b"h2"]).is_err());
            crate::os_random(&mut rnd)?;
            let (sock, _) = listener.accept()?;
            NetTlsStream::accept(sock, config, &rnd)?.close()
        });

        assert!(crate::SocketStream::connect_tls_alpn(host, &port, &[b"h2"]).is_err());
        let (mut client, leaf) = crate::SocketStream::connect_capture(host, &port)?;
        assert_eq!(leaf, expected_cert);
        assert_eq!(client.read(&mut [0])?, 0);
        srv.join().unwrap()?;
        for (name, kind) in [("localhost", io::ErrorKind::InvalidInput), (host, io::ErrorKind::Unsupported)] {
            let err = crate::SocketStream::connect_capture_resuming(name, &port, &client)
                .err().expect("resumed without a matching ticket");
            assert_eq!(err.kind(), kind);
        }
        Ok(())
    }

    #[test]
    fn capture_resuming_refuses_a_fresh_handshake() -> io::Result<()> {
        use makepad_os_net::tls13::TlsCipherSuite;
        use makepad_os_net::tls13_verify::HashBuf;

        let config = server_config();
        let host = "127.0.0.1";
        let listener = TcpListener::bind((host, 0))?;
        let port = listener.local_addr()?.port().to_string();
        let srv = thread::spawn(move || -> io::Result<()> {
            for _ in 0..2 {
                let (sock, _) = listener.accept()?;
                let mut rnd = [0; 96];
                crate::os_random(&mut rnd)?;
                let tls = NetTlsStream::accept(sock, config.clone(), &rnd)?;
                assert!(!tls.conn().resumed());
            }
            Ok(())
        });

        let (control, _) = SocketStream::connect_capture(host, &port)?;
        let SocketStream::Tls(tls) = &control else { panic!("capture returned plaintext") };
        let tickets = &tls.capture.as_ref().unwrap().tickets;
        // A ticket unknown to this server. It can still complete a full
        // handshake with the same leaf, which is insufficient for FTPS.
        tickets.borrow_mut().push(TlsSessionTicket {
            ticket: b"old session".to_vec(),
            psk: HashBuf::from_slice(&[7; 32]),
            suite: TlsCipherSuite::Aes128GcmSha256,
            age_add: 0,
            lifetime_secs: 60,
            received_at: Instant::now(),
            received_unix_ms: None,
            alpn: None,
        });
        let err = SocketStream::connect_capture_resuming(host, &port, &control)
            .err().expect("accepted a full handshake as a resumed one");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(tickets.borrow().is_empty(), "offered ticket was retained for reuse");
        srv.join().unwrap()
    }
}
