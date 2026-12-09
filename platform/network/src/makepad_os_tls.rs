//! Pure-Rust TLS 1.3 client stream for `makepad-network` backed by `makepad-os-net`
//! (embedded Root CA bundle + full X.509 WebPKI verification, zero OpenSSL dependency).

use makepad_os_net::tls13::{TlsClientConfig, TlsStream};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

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

/// Verified pure-Rust TLS 1.3 stream wrapping `makepad_os_net::tls13::TlsStream<TcpStream>`.
pub struct MakepadOsTlsStream {
    inner: TlsStream<TcpStream>,
}

/// Performs a pure-Rust TLS 1.3 client handshake over `tcp` for `host`.
pub fn connect_tls(tcp: TcpStream, host: &str, config: &TlsConfig) -> io::Result<MakepadOsTlsStream> {
    let prev_read = tcp.read_timeout().ok().flatten();
    let prev_write = tcp.write_timeout().ok().flatten();
    if let Some(limit) = config.timeout {
        let _ = tcp.set_read_timeout(Some(limit));
        let _ = tcp.set_write_timeout(Some(limit));
    }

    let mut random = [0u8; 96];
    crate::tls::os_random(&mut random)?;

    let mut client_cfg = if config.ignore_ssl_cert {
        TlsClientConfig::insecure(Some(host.to_string()))
    } else {
        TlsClientConfig::webpki(host)
    };
    client_cfg.alpn = config.alpn.clone();

    let stream = TlsStream::connect(tcp, client_cfg, &random)?;
    if config.timeout.is_some() {
        let _ = stream.get_ref().set_read_timeout(prev_read);
        let _ = stream.get_ref().set_write_timeout(prev_write);
    }
    Ok(MakepadOsTlsStream { inner: stream })
}

impl MakepadOsTlsStream {
    pub fn peer_cert_der(&self) -> Option<Vec<u8>> {
        self.inner.conn().peer_cert_der().map(|b| b.to_vec())
    }

    pub fn peer_cert_chain_der(&self) -> Vec<Vec<u8>> {
        self.inner.conn().peer_cert_chain_der().to_vec()
    }

    pub fn negotiated_alpn(&self) -> Option<&[u8]> {
        self.inner.conn().negotiated_alpn()
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.get_ref().set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.get_ref().set_write_timeout(timeout)
    }

    pub fn try_clone_tcp(&self) -> io::Result<TcpStream> {
        self.inner.get_ref().try_clone()
    }

    pub fn buffered(&self) -> usize {
        self.inner.buffered()
    }

    pub fn shutdown(&mut self) {
        let _ = self.inner.close();
        let _ = self.inner.get_ref().shutdown(Shutdown::Both);
    }
}

impl Read for MakepadOsTlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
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

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::crypto;
    use makepad_os_net::tls13::{TlsServerConfig, TlsStream as NetTlsStream};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn makepad_os_tls_loopback_capture_and_roundtrip() -> io::Result<()> {
        let mut secret = [0u8; 32];
        secret[31] = 7;
        let key = crypto::p256_key_from_secret(&secret).unwrap();
        let cert_der = crypto::build_p256_x509_cert(&key, "localhost", None);
        let expected_cert = cert_der.clone();

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let srv = thread::spawn(move || -> io::Result<()> {
            let (sock, _) = listener.accept()?;
            let mut rnd = [0u8; 96];
            crate::tls::os_random(&mut rnd)?;
            let mut tls = NetTlsStream::accept(sock, TlsServerConfig { key_x963: key, cert_der }, &rnd)?;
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
            &TlsConfig { ignore_ssl_cert: true, alpn: vec![], timeout: Some(Duration::from_secs(5)) },
        )?;
        assert_eq!(client.peer_cert_der().as_deref(), Some(expected_cert.as_slice()));
        assert_eq!(client.peer_cert_chain_der().len(), 1);
        client.write_all(b"ping-os-tls")?;
        client.flush()?;
        let mut got = [0u8; 16];
        let n = client.read(&mut got)?;
        assert_eq!(&got[..n], b"ping-os-tls");
        client.shutdown();
        srv.join().unwrap()?;
        Ok(())
    }
}
