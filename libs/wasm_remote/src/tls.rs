//! HTTPS on the local network: a certificate this machine signs for itself, and the connection
//! under both servers.
//!
//! No browser knows the certificate, so each asks its person once whether to go on. Then the page
//! is a secure one: WebGPU, worker threads, and in Safari compiled code at all. The answer holds
//! for that one certificate, so it is kept across restarts and replaced only when it must be.

use makepad_network::tls;
use makepad_os_net::{crypto::{build_p256_x509_cert_with_san, p256_key_from_secret}, tls13::{TlsServerConfig, TlsStream}, x509::{self, SubjectPublicKey}};
use std::{fs, io::{self, Read, Write}, net::{Ipv4Addr, Shutdown, TcpStream}, path::{Path, PathBuf}, sync::{Arc, Condvar, Mutex}, thread::JoinHandle, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

const DAY: u64 = 86_400;
/// Apple's clients refuse a certificate valid for longer than 398 days.
const VALID: u64 = 390 * DAY;
/// This long before its end a certificate is replaced.
const RENEW: u64 = 30 * DAY;
/// 2026-12-26, when this was written. A clock that shows an earlier time is not set: MakepadOS
/// counts from 2026-01-01 until the network tells it the time.
const CLOCK_SET: u64 = 1_798_243_200;
/// How old the last look at the names and the clock may be.
const CHECKED: Duration = Duration::from_secs(2);
const KEY_FILE: &str = "key.bin";
const CERT_FILE: &str = "cert.der";

/// What browsers reach this machine by, besides `localhost` and 127.0.0.1.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names { pub dns: Vec<String>, pub ips: Vec<Ipv4Addr> }

/// This machine's own certificate. Its key and the certificate are two files in one folder.
pub struct SelfSigned {
    dir: PathBuf,
    title: String,
    names: Box<dyn Fn() -> Names + Send + Sync>,
    held: Mutex<Held>,
}

struct Held { config: TlsServerConfig, checked: Option<Instant> }

impl SelfSigned {
    /// The certificate kept in `dir`, or a new one. `names` is asked again as time goes by.
    /// `title` is what a browser shows as its name. A folder that keeps nothing is told on
    /// stderr: the certificate then lasts as long as the process.
    pub fn open(dir: &Path, title: &str, names: impl Fn() -> Names + Send + Sync + 'static) -> io::Result<Self> {
        let kept = fs::read(dir.join(KEY_FILE)).ok().filter(|_| tls::check_private_file(&dir.join(KEY_FILE)).is_ok())
            .and_then(|key| <[u8; 97]>::try_from(key).ok())
            .filter(|key| p256_key_from_secret(key[65..].try_into().unwrap()).as_ref() == Some(key));
        let key_x963 = match kept {
            Some(key) => key,
            None => {
                let key = loop {
                    let mut secret = [0; 32];
                    tls::os_random(&mut secret)?;
                    if let Some(key) = p256_key_from_secret(&secret) { break key }
                };
                tell(dir, fs::create_dir_all(dir).and_then(|()| tls::write_private(&dir.join(KEY_FILE), &key)));
                key
            }
        };
        let cert_der = fs::read(dir.join(CERT_FILE)).unwrap_or_default();
        let held = Mutex::new(Held { config: TlsServerConfig { key_x963, cert_der }, checked: None });
        Ok(Self { dir: dir.into(), title: title.into(), names: Box::new(names), held })
    }

    /// The certificate as a file a system can take in (DER).
    pub(crate) fn certificate(&self) -> Vec<u8> { self.config().cert_der }

    /// What a connection that opens now is given.
    pub(crate) fn config(&self) -> TlsServerConfig {
        let mut held = self.held.lock().unwrap();
        if held.checked.is_none_or(|at| at.elapsed() >= CHECKED) {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_secs());
            self.renew(&mut held.config, &(self.names)(), now);
            held.checked = Some(Instant::now());
        }
        held.config.clone()
    }

    fn renew(&self, config: &mut TlsServerConfig, names: &Names, now: u64) {
        if serves(config, names, now) { return }
        let dns: Vec<&str> = names.dns.iter().map(String::as_str).chain(["localhost"]).collect();
        let ips: Vec<[u8; 4]> = names.ips.iter().chain([&Ipv4Addr::LOCALHOST]).map(Ipv4Addr::octets).collect();
        // Browsers go by their own clocks: while this one is not set, it is at least that late.
        let from = now.max(CLOCK_SET) - DAY;
        config.cert_der = build_p256_x509_cert_with_san(&config.key_x963, &self.title, &dns, &ips, from, from + DAY + VALID);
        let path = self.dir.join(CERT_FILE);
        let next = path.with_extension("next");
        tell(&self.dir, fs::write(&next, &config.cert_der).and_then(|()| fs::rename(&next, &path)));
    }

    #[cfg(test)]
    pub(crate) fn config_at(&self, names: &Names, now: u64) -> TlsServerConfig {
        let mut held = self.held.lock().unwrap();
        self.renew(&mut held.config, names, now);
        held.config.clone()
    }
}

fn tell(dir: &Path, kept: io::Result<()>) {
    if let Err(error) = kept { eprintln!("web remote: {} keeps no certificate, so browsers will ask again: {error}", dir.display()); }
}

/// Whether the certificate is this key's, names all of `names` and is good for a while yet.
/// Only a clock that is set can say it is out of date.
fn serves(config: &TlsServerConfig, names: &Names, now: u64) -> bool {
    let Ok(cert) = x509::parse_cert(&config.cert_der) else { return false };
    matches!(cert.pub_key, SubjectPublicKey::P256(point) if point[..] == config.key_x963[..65])
        && names.dns.iter().map(String::as_str).chain(["localhost"]).all(|name| x509::verify_hostname(&cert, name).is_ok())
        && names.ips.iter().chain([&Ipv4Addr::LOCALHOST]).all(|ip| cert.san_ips.contains(&ip.octets()))
        && (now < CLOCK_SET || (cert.not_before..cert.not_after.saturating_sub(RENEW)).contains(&now))
}

/// Bytes a [`SocketReader`] takes ahead of its session.
const INBOUND_LIMIT: usize = 128 << 10;

/// What wakes a live link's thread. Whoever has news sets it under `news`, then notifies `ready`.
#[derive(Default)]
pub(crate) struct Wake {
    news: Mutex<News>,
    ready: Condvar,
    /// The socket reader waits here while `inbound` is full.
    room: Condvar,
}

#[derive(Default)]
struct News {
    /// Bytes the socket reader took and the session has not.
    inbound: Vec<u8>,
    /// How the socket reader ended: `Some(Ok(()))` at the browser's end of stream.
    ended: Option<io::Result<()>>,
    /// The app has something to send, or closed the link.
    outbound: bool,
    /// The session is over: the socket reader stops.
    closed: bool,
}

impl Wake {
    pub(crate) fn outbound(&self) {
        self.news.lock().unwrap().outbound = true;
        self.ready.notify_one();
    }

    /// What the socket reader took, as much as fits in `out`; `WouldBlock` when that is nothing
    /// yet, and after its end what ended it.
    fn take(&self, out: &mut [u8]) -> io::Result<usize> {
        let mut news = self.news.lock().unwrap();
        if news.inbound.is_empty() {
            return match &news.ended {
                None => Err(io::ErrorKind::WouldBlock.into()),
                Some(Ok(())) => Ok(0),
                Some(Err(e)) => Err(io::Error::new(e.kind(), e.to_string())),
            }
        }
        let n = out.len().min(news.inbound.len());
        out[..n].copy_from_slice(&news.inbound[..n]);
        news.inbound.drain(..n);
        drop(news);
        self.room.notify_one();
        Ok(n)
    }

    /// Sleeps until there is something to read or to send, or `deadline`.
    pub(crate) fn wait(&self, deadline: Instant) {
        let idle = |news: &mut News| news.inbound.is_empty() && news.ended.is_none() && !news.outbound;
        let news = self.news.lock().unwrap();
        let (mut news, _) = self.ready.wait_timeout_while(news, deadline.saturating_duration_since(Instant::now()), idle).unwrap();
        news.outbound = false;
    }
}

/// The TCP connection under a [`Wire`]. Reads block on the socket until `split` is set; from then
/// on a [`SocketReader`] takes what arrives and reads here never block, so one thread owns the
/// TLS state and waits for both directions at once.
pub(crate) struct Link { tcp: TcpStream, split: Option<Arc<Wake>>, until: Option<Instant> }

impl Read for Link {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some(wake) = &self.split { return wake.take(out) }
        if let Some(until) = self.until {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() { return Err(io::ErrorKind::TimedOut.into()) }
            self.tcp.set_read_timeout(Some(left))?;
        }
        self.tcp.read(out)
    }
}

impl Write for Link {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> { self.tcp.write(data) }
    fn flush(&mut self) -> io::Result<()> { self.tcp.flush() }
}

/// A browser's connection, in the clear or under TLS.
pub(crate) enum Wire { Plain(Link), Tls(Box<TlsStream<Link>>) }

impl Wire {
    pub(crate) fn plain(tcp: TcpStream) -> Self { Self::Plain(Link { tcp, split: None, until: None }) }

    /// The server's side of a TLS handshake that ends within `limit`.
    pub(crate) fn accept(tcp: TcpStream, identity: &SelfSigned, limit: Duration) -> io::Result<Self> {
        let mut random = [0; 96];
        tls::os_random(&mut random)?;
        let link = Link { tcp, split: None, until: Some(Instant::now() + limit) };
        let mut stream = TlsStream::accept_alpn_with_gcm(link, identity.config(), &random, &[b"http/1.1"], tls::aes128_gcm_backend(), tls::aes256_gcm_backend())?;
        stream.get_mut().until = None;
        Ok(Self::Tls(Box::new(stream)))
    }

    fn link_mut(&mut self) -> &mut Link { match self { Self::Plain(link) => link, Self::Tls(tls) => tls.get_mut() } }
    pub(crate) fn tcp(&self) -> &TcpStream { match self { Self::Plain(link) => &link.tcp, Self::Tls(tls) => &tls.get_ref().tcp } }

    /// Tells the browser that nothing more comes, where the protocol has a word for it.
    pub(crate) fn finish(&mut self) { if let Self::Tls(tls) = self { let _ = tls.close(); } }
}

impl Read for Wire {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> { match self { Self::Plain(link) => link.read(out), Self::Tls(tls) => tls.read(out) } }
}

impl Write for Wire {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> { match self { Self::Plain(link) => link.write(data), Self::Tls(tls) => tls.write(data) } }
    fn flush(&mut self) -> io::Result<()> { match self { Self::Plain(link) => link.flush(), Self::Tls(tls) => tls.flush() } }
}

/// The thread that reads a live link's socket. Dropping this ends it and waits for it.
pub(crate) struct SocketReader { tcp: TcpStream, wake: Arc<Wake>, thread: Option<JoinHandle<()>> }

impl SocketReader {
    /// Moves `wire`'s socket reads to a thread of their own.
    pub(crate) fn split(wire: &mut Wire, wake: &Arc<Wake>) -> io::Result<Self> {
        let tcp = wire.tcp().try_clone()?;
        let (socket, reading) = (tcp.try_clone()?, wake.clone());
        let thread = std::thread::Builder::new().name("web remote in".into()).spawn(move || read_socket(socket, &reading))?;
        wire.link_mut().split = Some(wake.clone());
        Ok(Self { tcp, wake: wake.clone(), thread: Some(thread) })
    }
}

impl Drop for SocketReader {
    fn drop(&mut self) {
        self.wake.news.lock().unwrap().closed = true;
        self.wake.room.notify_one();
        // Ends a read that waits for the browser.
        let _ = self.tcp.shutdown(Shutdown::Both);
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

fn read_socket(mut socket: TcpStream, wake: &Wake) {
    let mut buf = vec![0; 16 << 10];
    loop {
        let news = wake.news.lock().unwrap();
        if wake.room.wait_while(news, |news| news.inbound.len() >= INBOUND_LIMIT && !news.closed).unwrap().closed { return }
        let got = socket.read(&mut buf);
        let mut news = wake.news.lock().unwrap();
        match got {
            Ok(0) => news.ended = Some(Ok(())),
            Ok(n) => news.inbound.extend_from_slice(&buf[..n]),
            // The socket's read timeout: the session judges a silent browser.
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => continue,
            Err(e) => news.ended = Some(Err(e)),
        }
        let ended = news.ended.is_some();
        drop(news);
        wake.ready.notify_one();
        if ended { return }
    }
}
