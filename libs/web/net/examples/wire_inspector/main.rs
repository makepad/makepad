#![forbid(unsafe_code)]
//! A loopback-only browser protocol fixture. Run with --help for the CLI.

mod h2_capture;
mod quic_capture;
mod tls_parse;

// Keep the example's HPACK state machine identical to the client's without
// exposing this implementation detail in the networking library's API.
#[path = "../../src"]
mod codec {
    pub(super) mod hpack;
}
use makepad_web_net::NetError;

// The workspace's standalone JSON reader needs only std.
#[path = "../../../../relax/base/src/json.rs"]
pub mod json;

use json::Json;
use makepad_network::os_random;
use makepad_os_net::crypto::sha256;
use makepad_web_net::{Headers, RawHttpResponse};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

fn invalid(reason: impl Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

const HTML: &[u8] = br#"<!doctype html><meta charset="utf-8"><title>Wire Inspector</title>
<link rel="stylesheet" href="/s.css"><script defer src="/app.js"></script>
<h1>Wire Inspector</h1><img src="/px.png" alt=""><form action="/search">
<input name="q" value="rust"><button>Go</button></form><output id="result"></output>"#;
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144, 119,
    83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 96, 96, 96, 0, 0, 0, 4, 0, 1, 246, 23, 56, 85, 0, 0, 0, 0,
    73, 69, 78, 68, 174, 66, 96, 130,
];

fn fixture(method: &str, path: &str, alt_port: Option<u16>) -> RawHttpResponse {
    let path = path.split('?').next().unwrap_or(path);
    let (status, mime, body): (_, _, &[u8]) = if !matches!(method, "GET" | "HEAD") {
        (405, "text/plain", b"Method not allowed")
    } else {
        match path {
            "/" => (200, "text/html; charset=utf-8", HTML),
            "/s.css" => (200, "text/css", b"body { font: 1em system-ui; }"),
            "/app.js" => (200, "text/javascript", b"fetch('/api').then(r=>r.json()).then(data=>document.getElementById('result').textContent=data.message);"),
            "/px.png" => (200, "image/png", PNG),
            "/api" => (200, "application/json", br#"{"message":"Local fetch complete"}"#),
            "/search" => (200, "text/html; charset=utf-8", b"<!doctype html><title>Search</title><p>Local form received.</p>"),
            _ => (404, "text/plain", b"Not found"),
        }
    };
    let mut res = RawHttpResponse::new(status, if method == "HEAD" { &[][..] } else { body });
    res.headers = vec![
        ("content-type".into(), mime.into()),
        ("content-length".into(), body.len().to_string().into()),
        ("cache-control".into(), "no-store".into()),
    ];
    if path == "/" && status == 200 {
        res.headers.push((
            "set-cookie".into(),
            "inspector_sid=1; Path=/; Secure; SameSite=Lax".into(),
        ));
    }
    if status == 405 {
        res.headers.push(("allow".into(), "GET, HEAD".into()));
    }
    if let Some(port) = alt_port {
        res.headers.push(("alt-svc".into(), format!("h3=\":{port}\"; ma=60").into()));
    }
    res
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Capture {
    protocol: String,
    method: String,
    path: String,
    sni: Option<String>,
    alpn: Vec<String>,
    headers: Headers,
    h3_settings: Option<BTreeMap<u64, u64>>,
}

impl Capture {
    fn from_hello(
        protocol: &str,
        hello: &tls_parse::Hello,
        method: String,
        path: String,
        headers: Headers,
    ) -> Self {
        Self {
            protocol: protocol.into(),
            method,
            path,
            headers,
            sni: hello.sni.clone(),
            alpn: hello.alpn.clone(),
            h3_settings: None,
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn tag(&self) -> &'static str {
        match self.header("user-agent") {
            Some(ua) if ua.contains("Chrome/") || ua.contains("Chromium/") => "cef",
            Some(ua) if ua.contains("Safari/") => "native",
            _ => "other",
        }
    }

    fn destination(&self) -> &str {
        let path = self.path.split('?').next().unwrap_or(&self.path);
        if path == "/search" {
            return "/search";
        }
        self.header("sec-fetch-dest").unwrap_or(match path {
            "/" => "document",
            "/s.css" => "style",
            "/app.js" => "script",
            "/px.png" => "image",
            "/api" => "empty",
            _ => "(unspecified)",
        })
    }

    fn to_json(&self) -> String {
        let alpn = self.alpn.iter().map(|p| quote(p)).collect::<Vec<_>>().join(",");
        let headers = self
            .headers
            .iter()
            .map(|(k, v)| format!("[{},{}]", quote(k), quote(v)))
            .collect::<Vec<_>>()
            .join(",");
        let settings = self.h3_settings.as_ref().map_or_else(
            || "null".into(),
            |items| {
                // QUIC varints can exceed the exact integer range of a JSON double.
                let pairs = items
                    .iter()
                    .map(|(k, v)| format!("[\"{k}\",\"{v}\"]"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("[{pairs}]")
            },
        );
        format!("{{\"protocol\":{},\"method\":{},\"path\":{},\"sni\":{},\"alpn\":[{alpn}],\"headers\":[{headers}],\"h3_settings\":{settings}}}",
            quote(&self.protocol), quote(&self.method), quote(&self.path), self.sni.as_deref().map_or_else(|| "null".into(), quote))
    }

    fn from_json(value: &Json) -> io::Result<Self> {
        let field = |key| {
            value
                .get(key)
                .ok_or_else(|| invalid(format!("missing capture field {key}")))
        };
        let headers = pairs(field("headers")?)?;
        let sni = match field("sni")? {
            Json::Null => None,
            s => Some(string(s)?),
        };
        let h3_settings = match field("h3_settings")? {
            Json::Null => None,
            s => {
                let mut out = BTreeMap::new();
                for (id, value) in pairs(s)? {
                    out.insert(id.parse().map_err(invalid)?, value.parse().map_err(invalid)?);
                }
                Some(out)
            }
        };
        Ok(Self {
            protocol: string(field("protocol")?)?,
            method: string(field("method")?)?,
            path: string(field("path")?)?,
            sni,
            alpn: array(field("alpn")?)?.iter().map(string).collect::<io::Result<_>>()?,
            headers: headers.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
            h3_settings,
        })
    }
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => write!(&mut out, "\\u{:04x}", c as u32).unwrap(),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}
fn array(value: &Json) -> io::Result<&[Json]> {
    match value {
        Json::Arr(items) => Ok(items),
        _ => Err(invalid("expected JSON array")),
    }
}
fn string(value: &Json) -> io::Result<String> {
    match value {
        Json::Str(s) => Ok(s.clone()),
        _ => Err(invalid("expected JSON string")),
    }
}
fn pairs(value: &Json) -> io::Result<Vec<(String, String)>> {
    array(value)?
        .iter()
        .map(|pair| match array(pair)? {
            [k, v] => Ok((string(k)?, string(v)?)),
            _ => Err(invalid("expected JSON string pair")),
        })
        .collect()
}
fn read_capture(path: &Path) -> io::Result<Vec<Capture>> {
    let value = json::parse(&fs::read(path)?).map_err(invalid)?;
    let records = value.get("requests").ok_or_else(|| invalid("missing requests"))?;
    array(records)?.iter().map(Capture::from_json).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn save(path: &Path, rows: &[String]) -> io::Result<()> {
    // Replace a complete snapshot atomically. In particular never open an
    // existing shared-temp-directory path for writing through a symlink.
    let mut nonce = [0; 16];
    os_random(&mut nonce)?;
    let temp = path.with_file_name(format!(".wire-inspector-{}.tmp", hex(&nonce)));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&temp)?;
    let result = (|| {
        let mut writer = io::BufWriter::new(file);
        writer.write_all(b"{\"requests\":[\n")?;
        for (i, row) in rows.iter().enumerate() {
            if i != 0 {
                writer.write_all(b",\n")?;
            }
            writer.write_all(row.as_bytes())?;
        }
        writer.write_all(b"\n]}\n")?;
        writer.flush()?;
        drop(writer);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[derive(Default)]
struct Store {
    out: Option<PathBuf>,
    sessions: Mutex<BTreeMap<PathBuf, Vec<String>>>,
}
impl Store {
    fn record(&self, request: Capture) -> io::Result<()> {
        let path = self
            .out
            .clone()
            .unwrap_or_else(|| PathBuf::from(format!("/tmp/wire_capture_{}.json", request.tag())));
        let mut sessions = self.sessions.lock().map_err(|_| invalid("capture writer stopped"))?;
        let rows = sessions.entry(path.clone()).or_default();
        rows.push(request.to_json());
        save(&path, rows)?;
        println!(
            "{} {} {} -> {}",
            request.protocol,
            quote(&request.method),
            quote(&request.path),
            path.display()
        );
        Ok(())
    }
}

fn diff(left: &[Capture], right: &[Capture], mut out: impl Write) -> io::Result<()> {
    fn index(captures: &[Capture]) -> BTreeMap<(&str, &str, &str, usize), &Capture> {
        let mut result = BTreeMap::new();
        let mut counts = BTreeMap::new();
        for r in captures {
            let key = (r.destination(), r.method.as_str(), r.path.as_str());
            let n = counts.entry(key).or_insert(0);
            *n += 1;
            result.insert((key.0, key.1, key.2, *n), r);
        }
        result
    }
    fn fields(r: Option<&&Capture>) -> BTreeMap<String, String> {
        let mut rows = BTreeMap::new();
        if let Some(r) = r {
            rows.insert("protocol".into(), r.protocol.clone());
            rows.insert("SNI".into(), r.sni.as_deref().map_or_else(|| "(absent)".into(), quote));
            rows.insert("offered ALPN".into(), format!("{:?}", r.alpn));
            if let Some(settings) = &r.h3_settings {
                rows.insert("HTTP/3 settings".into(), format!("{settings:?}"));
            }
            let mut seen = BTreeMap::new();
            for (i, (name, value)) in r.headers.iter().enumerate() {
                let key = name.to_ascii_lowercase();
                let n = seen.entry(key.clone()).or_insert(0);
                *n += 1;
                rows.insert(
                    format!("header {} #{}", quote(&key), n),
                    format!("[{}] {} {}", i + 1, quote(name), quote(value)),
                );
            }
        }
        rows
    }
    let (a, b) = (index(left), index(right));
    for (dest, method, path, n) in a.keys().chain(b.keys()).copied().collect::<BTreeSet<_>>() {
        let key = (dest, method, path, n);
        writeln!(out, "\n{} {} {} (request {n})", quote(dest), quote(method), quote(path))?;
        let (a, b) = (fields(a.get(&key)), fields(b.get(&key)));
        writeln!(out, "{:<32} | {:<48} | native", "Field", "CEF")?;
        for name in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
            let val = |map: &BTreeMap<String, String>| map.get(name).cloned().unwrap_or_else(|| "(absent)".into());
            writeln!(out, "{name:<32} | {:<48} | {}", val(&a), val(&b))?;
        }
    }
    Ok(())
}

const USAGE: &str = "wire_inspector [--quic] [--out <path.json>]\nwire_inspector --diff <cef.json> <native.json>";

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    if let [flag, left, right] = args.as_slice() {
        if flag == "--diff" {
            return diff(
                &read_capture(Path::new(left))?,
                &read_capture(Path::new(right))?,
                io::stdout().lock(),
            );
        }
    }
    let mut args = args.into_iter();
    let mut out = None;
    let mut quic = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" if out.is_none() => {
                out = Some(PathBuf::from(
                    args.next()
                        .filter(|s| !s.starts_with("--"))
                        .ok_or_else(|| invalid(USAGE))?,
                ))
            }
            "--quic" if !quic => quic = true,
            _ => return Err(invalid(USAGE)),
        }
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let cert = tls_parse::identity()?;
    let pin = hex(&sha256(&cert.cert_der));
    let udp = if quic {
        Some(UdpSocket::bind((Ipv4Addr::LOCALHOST, port))?)
    } else {
        None
    };
    let store = Arc::new(Store {
        out,
        ..Store::default()
    });
    let url = format!("https://localhost:{port}/");
    println!("{url}\nCertificate SHA-256 {pin}");
    println!("Run the browsers in the same loopback-only network environment as the inspector.");
    let cef = |switches: &str| {
        println!("CARGO_NET_OFFLINE=true MAKEPAD_CEF_SWITCHES=\"{switches}\" makepad run --ahead makepad-app-browser -- --cef {url}");
    };
    cef("--ignore-certificate-errors --disable-quic");
    if quic {
        cef(&format!("--ignore-certificate-errors --enable-quic --origin-to-force-quic-on=localhost:{port}"));
    }
    println!("CARGO_NET_OFFLINE=true MAKEPAD_NATIVE_LOOPBACK_PIN_SHA256={pin} makepad run --ahead makepad-app-browser -- --native {url}");
    if let Some(socket) = udp {
        let mut server = quic_capture::Server::new(socket, cert.clone());
        let store = store.clone();
        thread::Builder::new()
            .name("inspector-quic".into())
            .spawn(move || loop {
                if let Err(e) = server.step(|r| store.record(r)) {
                    eprintln!("UDP listener: {e}");
                    break;
                }
            })?;
    }
    // Long-lived workers allow simultaneous HTTP/1 requests and HTTP/2
    // connections. The OS accept queue holds arrivals while all workers serve.
    thread::scope(|scope| {
        let workers = thread::available_parallelism().map_or(2, |n| n.get().max(2));
        for _ in 1..workers {
            scope.spawn(|| tcp_worker(&listener, &cert, quic.then_some(port), &store));
        }
        tcp_worker(&listener, &cert, quic.then_some(port), &store)
    })
}

fn tcp_worker(
    listener: &TcpListener,
    cert: &makepad_os_net::tls13::TlsServerConfig,
    port: Option<u16>,
    store: &Store,
) -> io::Result<()> {
    for socket in listener.incoming() {
        let socket = socket?;
        if !socket.peer_addr()?.ip().is_loopback() {
            continue;
        }
        if let Err(e) = h2_capture::serve(socket, cert.clone(), port, |r| store.record(r)) {
            eprintln!("TCP connection: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::tls13::{TlsClientConfig, TlsStream};
    use makepad_web_net::{h3::AltSvcTransport, MockTransport, NetLimits, NetTransport, RawHttpRequest, Url};
    use std::io::Read;
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[test]
    fn http1_records_headers_and_serves_secure_fixture_cookie() -> io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let cert = tls_parse::identity()?;
        let mut cfg = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert.cert_der));
        cfg.alpn = vec![b"http/1.1".to_vec()];
        let tcp = TcpStream::connect(listener.local_addr()?)?;
        tcp.set_read_timeout(Some(Duration::from_secs(3)))?;
        let server = thread::spawn(move || {
            let mut rows = vec![];
            h2_capture::serve(listener.accept()?.0, cert, None, |r| {
                rows.push(r);
                Ok(())
            })?;
            Ok::<_, io::Error>(rows)
        });
        let mut tls = TlsStream::connect(tcp, cfg, &[6; 96])?;
        tls.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nX-Example: one\r\nX-Example: two\r\n\r\n")?;
        let mut response = String::new();
        tls.read_to_string(&mut response)?;
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("set-cookie: inspector_sid=1; Path=/; Secure; SameSite=Lax\r\n"));
        assert!(response.ends_with(std::str::from_utf8(HTML).unwrap()));
        let rows = server.join().unwrap()?;
        assert_eq!(
            rows[0].headers[1..],
            [("X-Example".into(), "one".into()), ("X-Example".into(), "two".into())]
        );
        assert_eq!(rows[0].sni.as_deref(), Some("localhost"));
        for path in ["/s.css", "/app.js", "/px.png", "/api", "/search?q=rust"] {
            let response = fixture("GET", path, None);
            assert_eq!(response.status, 200);
            assert!(!response.body.is_empty());
            assert!(fixture("HEAD", path, None).body.is_empty());
        }
        assert_eq!(fixture("GET", "/missing", None).status, 404);
        Ok(())
    }

    #[test]
    fn http3_serves_api_and_observes_settings_on_loopback() -> io::Result<()> {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = udp.local_addr()?;
        let cert = tls_parse::identity()?;
        let pin = sha256(&cert.cert_der);
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            let stop_ref = &stop;
            let server = scope.spawn(move || {
                let mut server = quic_capture::Server::new(udp, cert);
                let mut rows = vec![];
                while !stop_ref.load(Ordering::Acquire) {
                    server.step(|r| {
                        rows.push(r);
                        Ok(())
                    })?;
                }
                Ok::<_, io::Error>(rows)
            });
            let request = |path| RawHttpRequest {
                method: "GET".into(),
                url: Url::parse(&format!("https://localhost:{}{path}", addr.port())).unwrap(),
                headers: vec![("x-example".into(), "local".into())],
                body: vec![],
            };
            let mut mock = MockTransport::default();
            mock.insert("GET", &request("/").url, fixture("GET", "/", Some(addr.port())));
            let client =
                AltSvcTransport::with_tls(mock, move |host| TlsClientConfig::pinned(Some(host.into()), pin))
                    .with_resolver(move |_, _| Ok(vec![addr]));
            let result = client
                .round_trip(&request("/"), &NetLimits::default())
                .and_then(|_| client.round_trip(&request("/api"), &NetLimits::default()));
            stop.store(true, Ordering::Release);
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?.send_to(&[0], addr)?;
            let rows = server.join().unwrap()?;
            assert_eq!(result.map_err(invalid)?.body, fixture("GET", "/api", None).body);
            assert_eq!(rows.len(), 1);
            let r = &rows[0];
            assert_eq!(
                (&*r.protocol, &*r.path, r.header("x-example")),
                ("h3", "/api", Some("local"))
            );
            assert_eq!(r.sni.as_deref(), Some("localhost"));
            assert_eq!(r.alpn, ["h3"]);
            assert!(r.h3_settings.is_some());
            Ok(())
        })
    }

    #[test]
    fn capture_diff_identifies_missing_and_repeated_headers_after_json_round_trip() -> io::Result<()> {
        let hello = tls_parse::Hello {
            sni: Some("localhost".into()),
            alpn: vec!["h2".into()],
        };
        let mut cef = Capture::from_hello(
            "h2",
            &hello,
            "GET".into(),
            "/".into(),
            vec![
                ("Sec-CH-UA".into(), "\"Example\"".into()),
                ("X-Example".into(), "one\t\\\u{7f}".into()),
                ("X-Example".into(), "two".into()),
            ],
        );
        let mut native = cef.clone();
        native.headers.remove(0);
        cef.h3_settings = Some(BTreeMap::from([(1, (1u64 << 62) - 1)]));
        let path = std::env::temp_dir().join(format!("wire-inspector-test-{}.json", std::process::id()));
        save(&path, &[cef.to_json()])?;
        let saved = read_capture(&path);
        fs::remove_file(path)?;
        let saved = saved?;
        assert_eq!(saved, [cef]);
        let mut output = vec![];
        diff(&saved, &[native], &mut output)?;
        let table = String::from_utf8(output).unwrap();
        assert!(table
            .lines()
            .any(|row| row.contains("sec-ch-ua") && row.ends_with("(absent)")));
        assert!(table
            .lines()
            .any(|row| row.contains("x-example\" #2") && row.contains("two")));
        Ok(())
    }
}
