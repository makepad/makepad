//! One loopback origin. Two RTTs for TCP + TLS, one per exchange, two more
//! for the tail of the HTML and the slow parser-blocking script. Replies on
//! multiplexed connections have independent deadlines.
use crate::codec::hpack::{Decoder, Encoder};
use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256, Aes128Gcm};
use makepad_os_net::tls13::{TlsClientConfig, TlsHelloProfile, TlsServerConfig, TlsStream};
use makepad_web_net::{h3::{AltSvcTransport, H3Connection, H3Event}, quic::QuicEndpoint, CancelToken, H2Profile, Headers,
    HttpProtocol, NetLimits, NetTransport, RawHttpRequest, StreamRequest, TcpTransport, Url};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const RTT: Duration = Duration::from_millis(40);
const BULK: usize = 4 * 1024 * 1024;
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144, 119,
    83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 96, 96, 96, 0, 0, 0, 4, 0, 1, 246, 23, 56, 85, 0, 0, 0, 0,
    73, 69, 78, 68, 174, 66, 96, 130,
];

/// Isolate receiver CPU from kernel queues, the peer and packet scheduling.
pub fn records() {
    let source = vec![42; 16384];
    let nonce = [9; 12];
    let software = Aes128Gcm::new(&[12; 16]);
    let mut fast = software.clone();
    let Some(backend) = makepad_network::makepad_os_tls::aes128_gcm_backend() else {
        println!("no hardware AES-GCM");
        return;
    };
    fast.set_backend(backend);
    let mut encrypted = Vec::new();
    software.seal(&nonce, b"record", &source, &mut encrypted);
    for (name, cipher) in [("portable", software), ("native", fast)] {
        let mut bytes = Vec::with_capacity(source.len());
        let start = Instant::now();
        for _ in 0..BULK / source.len() {
            bytes.clear();
            assert!(cipher.open(&nonce, b"record", &encrypted, &mut bytes));
            assert_eq!(bytes, source);
        }
        println!("record_open={name} bytes={BULK} us={}", start.elapsed().as_micros());
    }
}

#[derive(Default)]
struct Log {
    tcp: usize,
    requests: Vec<(Instant, &'static str, String)>,
    html: Option<Instant>,
    loss: u64,
}

#[derive(Clone, Copy)]
struct Page {
    alt: Option<u16>,
    declares_encoding: bool,
}

pub struct Server {
    addr: SocketAddr,
    pin: [u8; 32],
    log: Arc<Mutex<Log>>,
    stopped: Arc<AtomicBool>,
    workers: Vec<JoinHandle<io::Result<()>>>,
}

impl Server {
    pub fn start(mode: &str) -> Self {
        let key = p256_key_from_secret(&[42; 32]).unwrap();
        let cert_der = build_p256_x509_cert(&key, "localhost", None);
        let pin = sha256(&cert_der);
        let cert = TlsServerConfig { cert_der, key_x963: key };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut server = Self { addr, pin, log: Arc::default(), stopped: Arc::default(), workers: Vec::new() };
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let page = Page {
            alt: matches!(mode, "h3" | "silent").then(|| udp.local_addr().unwrap().port()),
            declares_encoding: mode != "sniff",
        };
        let (log, stop, tls) = (server.log.clone(), server.stopped.clone(), cert.clone());
        server.workers.push(thread::spawn(move || {
            thread::scope(|scope| {
                for tcp in listener.incoming() {
                    if stop.load(Ordering::Acquire) { break; }
                    let (tcp, tls, log) = (tcp?, tls.clone(), log.clone());
                    log.lock().unwrap().tcp += 1;
                    scope.spawn(move || {
                        if let Err(e) = serve(tcp, tls, page, &log) {
                            if !matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe) {
                                panic!("{e}");
                            }
                        }
                    });
                }
                Ok(())
            })
        }));
        let (log, stop) = (server.log.clone(), server.stopped.clone());
        if mode == "h3" {
            server.workers.push(thread::spawn(move || {
                let mut ep = QuicEndpoint::server(udp, cert, Default::default(), Duration::from_secs(3))?;
                let mut h3 = H3Connection::default();
                let mut queue = Vec::new();
                let mut lost = 0;
                while !stop.load(Ordering::Acquire) {
                    ep.poll()?;
                    if let Some(c) = ep.connection().filter(|c| c.connected()) {
                        if lost != c.recovery().lost {
                            lost = c.recovery().lost;
                            log.lock().unwrap().loss = lost;
                        }
                        h3.start(c)?;
                        h3.poll(c)?;
                        while let Some(event) = h3.next_event() {
                            if let H3Event::Headers { id, fields } = event {
                                let path = fields.iter().find(|f| f.0 == ":path").unwrap();
                                schedule(&mut queue, id, "h3", &path.1, page, &log);
                            }
                        }
                        while let Some(part) = due(&mut queue, &log) {
                            if let Some((status, fields)) = part.head { h3.respond(c, part.id, status, &fields, part.data.is_empty())?; }
                            if !part.data.is_empty() { h3.data(c, part.id, &part.data, part.fin)?; }
                        }
                    }
                    thread::park_timeout(Duration::from_millis(1));
                }
                Ok(())
            }));
        } else if mode == "silent" {
            // Keep the port open so the OS does not return a port-unreachable error.
            server.workers.push(thread::spawn(move || {
                while !stop.load(Ordering::Acquire) { thread::park(); }
                drop(udp);
                Ok(())
            }));
        }
        server
    }

    pub fn url(&self) -> String { format!("https://{}/start", self.addr) }

    pub fn transport(&self) -> AltSvcTransport<TcpTransport> {
        let pin = self.pin;
        let tls = move |name: &str| TlsClientConfig::pinned(Some(name.to_string()), pin);
        let tcp = TcpTransport::with_tls(tls).with_h2_profile(H2Profile::Chromium);
        AltSvcTransport::with_tls(tcp, tls).with_tls_profile(TlsHelloProfile::Chromium)
    }

    pub fn bulk(&self, mode: &str) {
        let client = self.transport();
        let get = |path| {
            let req = RawHttpRequest {
                method: "GET".into(), url: Url::parse(&format!("https://{}{path}", self.addr)).unwrap(), headers: vec![], body: vec![],
            };
            client.round_trip_with_metadata(&req, &NetLimits::default()).unwrap()
        };
        let (_, warmup) = makepad_web_net::diag::capture_diag(|| {
            get("/start");
            get("/next");
        });
        for line in warmup.iter().filter(|s| s.contains("h3-socket")) { println!("{line}"); }
        let expected = if mode == "h2" { HttpProtocol::Http2 } else { HttpProtocol::Http3 };
        let mut lost = 0;
        for _ in 0..3 {
            let (response, meta) = get("/bulk");
            let timing = meta.timing;
            assert_eq!(timing.protocol, expected);
            assert_eq!(response.body.len(), BULK);
            assert!(response.body.iter().all(|&b| b == 42));
            let loss = self.log.lock().unwrap().loss;
            println!("bulk={mode} bytes={BULK} total_us={} ttfb_us={} download_us={} server_packets_lost={}",
                timing.total_us, timing.ttfb_us, timing.download_us, loss - lost);
            lost = loss;
        }
        let url = Url::parse(&format!("https://{}/bulk", self.addr)).unwrap();
        for _ in 0..3 {
            let req = StreamRequest::new("GET", url.clone());
            let mut reader = client.round_trip_stream(req, CancelToken::new()).unwrap().body;
            let head = reader.head_timing().unwrap();
            assert!(head.connection_reused);
            assert_eq!(head.protocol, expected);
            let start = Instant::now();
            let (mut bytes, mut chunks) = (0, 0);
            while let Some(chunk) = reader.next_chunk().unwrap() {
                assert!(chunk.iter().all(|&b| b == 42));
                bytes += chunk.len();
                chunks += 1;
            }
            let elapsed = start.elapsed().as_micros();
            assert_eq!(bytes, BULK);
            let loss = self.log.lock().unwrap().loss;
            println!("pull={mode} bytes={bytes} chunks={chunks} download_us={elapsed} server_packets_lost={}", loss - lost);
            lost = loss;
        }
    }

    pub fn report(&self, start: Instant) {
        let log = std::mem::take(&mut *self.log.lock().unwrap());
        println!("tcp={} html_us={} wire={:?}", log.tcp, log.html.unwrap().duration_since(start).as_micros(),
            log.requests.iter().map(|(at, proto, path)| (at.duration_since(start).as_micros(), proto, path)).collect::<Vec<_>>());
        let mut paths: Vec<_> = log.requests.iter().map(|r| &r.2).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!((paths.len(), log.requests.len()), (21, 21));
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        for worker in self.workers.drain(..) {
            worker.thread().unpark();
            worker.join().unwrap().unwrap();
        }
    }
}

struct Part {
    at: Instant,
    id: u64,
    head: Option<(u16, Headers)>,
    data: Vec<u8>,
    fin: bool,
}

fn schedule(queue: &mut Vec<Part>, id: u64, proto: &'static str, path: &str, page: Page, log: &Mutex<Log>) {
    let now = Instant::now();
    log.lock().unwrap().requests.push((now, proto, path.to_string()));
    let mut fields = vec![("cache-control".into(), "no-store".into())];
    if let Some(port) = page.alt { fields.push(("alt-svc".into(), format!("h3=\":{port}\"; ma=300").into())); }
    let html = path == "/page";
    let (status, mime, body) = match path {
        "/start" | "/next" => {
            fields.push(("location".into(), if path == "/start" { "/next".into() } else { "/page".into() }));
            (302, "text/plain", Vec::new())
        }
        "/bulk" => (200, "application/octet-stream", vec![42; BULK]),
        "/page" => {
            let mut s = String::from("<!doctype html><meta charset=utf-8><title>Pipeline</title><link rel=stylesheet href=/a.css><script src=/0.js></script><link rel=stylesheet href=/b.css>");
            for i in 1..4 { s.push_str(&format!("<script src=/{i}.js></script>")); }
            s.push_str("<body><p>Page");
            for i in 0..12 { s.push_str(&format!("<img src=/{i}.png>")); }
            if page.declares_encoding { (200, "text/html;charset=utf-8", s.into_bytes()) }
            else { (200, "text/html", s.replace("<meta charset=utf-8>", "").into_bytes()) }
        }
        _ if path.ends_with(".css") => (200, "text/css", b"p { color: green }".to_vec()),
        _ if path.ends_with(".js") => (200, "text/javascript", b"window.count = (window.count || 0) + 1;".to_vec()),
        _ if path.ends_with(".png") => (200, "image/png", PNG.to_vec()),
        _ => panic!("unexpected target {path}"),
    };
    fields.push(("content-type".into(), mime.into()));
    fields.push(("content-length".into(), (body.len() + usize::from(html)).to_string().into()));
    let at = now + RTT * if path == "/0.js" { 3 } else { 1 };
    queue.push(Part { id, at, head: Some((status, fields)), data: body, fin: !html });
    if html { queue.push(Part { id, at: at + RTT * 2, head: None, data: vec![b'!'], fin: true }); }
    queue.sort_by_key(|part| std::cmp::Reverse(part.at));
}

fn due(queue: &mut Vec<Part>, log: &Mutex<Log>) -> Option<Part> {
    let part = queue.last()?;
    if part.at > Instant::now() { return None; }
    if !part.fin { log.lock().unwrap().html = Some(Instant::now()); }
    queue.pop()
}

fn serve(tcp: TcpStream, tls: TlsServerConfig, page: Page, log: &Mutex<Log>) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    let idle = Duration::from_secs(4);
    tcp.set_read_timeout(Some(idle))?;
    thread::sleep(RTT * 2);
    let mut tls = TlsStream::accept_alpn(tcp, tls, &[23; 96], &[b"h2", b"http/1.1"])?;
    let mut queue = Vec::new();
    if tls.conn().negotiated_alpn() != Some(b"h2") {
        let mut line = String::new();
        let mut reader = BufReader::new(&mut tls);
        reader.read_line(&mut line)?;
        schedule(&mut queue, 0, "h1", line.split_whitespace().nth(1).unwrap(), page, log);
        while let Some(part) = queue.last() {
            thread::sleep(part.at.saturating_duration_since(Instant::now()));
            let part = due(&mut queue, log).unwrap();
            if let Some((status, fields)) = part.head {
                write!(tls, "HTTP/1.1 {status} X\r\nconnection: close\r\n")?;
                for (n, v) in fields { write!(tls, "{n}: {v}\r\n")?; }
                tls.write_all(b"\r\n")?;
            }
            tls.write_all(&part.data)?;
            tls.flush()?;
        }
        return Ok(());
    }

    let mut preface = [0; 24];
    tls.read_exact(&mut preface)?;
    let mut read = Decoder::default();
    let mut write = Encoder::default();
    write.set_max_size(4096);
    tls.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])?;
    loop {
        while let Some(part) = due(&mut queue, log) {
            let mut frame = |kind, flags, data: &[u8]| -> io::Result<()> {
                tls.write_all(&(data.len() as u32).to_be_bytes()[1..])?;
                tls.write_all(&[kind, flags])?;
                tls.write_all(&(part.id as u32).to_be_bytes())?;
                tls.write_all(data)
            };
            if let Some((status, fields)) = part.head {
                let mut headers = vec![(b":status".to_vec(), status.to_string().into_bytes())];
                headers.extend(fields.into_iter().map(|(n, v)| (n.as_bytes().to_vec(), v.as_bytes().to_vec())));
                frame(1, if part.data.is_empty() { 5 } else { 4 }, &write.encode(&headers))?;
            }
            for (index, chunk) in part.data.chunks(16384).enumerate() {
                let fin = part.fin && (index + 1) * 16384 >= part.data.len();
                frame(0, u8::from(fin), chunk)?;
            }
            tls.flush()?;
        }
        let wait = queue.last().map_or(idle, |p| p.at.saturating_duration_since(Instant::now()));
        tls.get_ref().set_read_timeout(Some(wait.max(Duration::from_micros(1))))?;
        let mut head = [0; 9];
        match tls.read(&mut head[..1]) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if queue.is_empty() { return Ok(()); }
                continue;
            }
            Err(e) => return Err(e),
        }
        tls.get_ref().set_read_timeout(Some(idle))?;
        tls.read_exact(&mut head[1..])?;
        let mut payload = vec![0; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
        tls.read_exact(&mut payload)?;
        if head[3] == 1 {
            let id = u32::from_be_bytes(head[5..].try_into().unwrap());
            let fields = read.decode(&payload[if head[4] & 32 != 0 { 5 } else { 0 }..], 65536, 256).unwrap();
            let path = &fields.iter().find(|f| f.0 == b":path").unwrap().1;
            if path == b"/bulk" {
                // Keep this throughput probe independent of a serial software
                // encryptor on the peer. Ordinary page timings use the same
                // loopback peer on either side of the comparison.
                if let Some(backend) = makepad_network::makepad_os_tls::aes128_gcm_backend() { tls.set_aes128_gcm_backend(backend); }
            }
            schedule(&mut queue, id.into(), "h2", std::str::from_utf8(path).unwrap(), page, log);
        } else if head[3] == 4 && head[4] == 0 {
            tls.write_all(&[0, 0, 0, 4, 1, 0, 0, 0, 0])?;
        }
    }
}
