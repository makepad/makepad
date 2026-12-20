use crate::{config, PrintError, PrinterInfo, Result};
use makepad_network::{lan, tls, SocketStream};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown};
use std::path::{Path, PathBuf};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const CHUNK: usize = 64 * 1024;

/// A new bidirectional HTTP stream for each operation. USB implementations
/// may return a channel borrowed from their interface pool.
pub trait IppStream: Read + Write {}
impl<T: Read + Write> IppStream for T {}

pub trait IppTransport {
    fn uri(&self) -> &str;
    fn connect(&mut self) -> Result<Box<dyn IppStream + '_>>;
    fn tls_fingerprint(&self) -> Option<String> { None }
}

pub(crate) struct Endpoint {
    pub authority: String,
    pub path: String,
    pub secure: bool,
    pub raw: bool,
    host: String,
    port: u16,
}

impl Endpoint {
    pub fn parse(uri: &str) -> Result<Self> {
        let invalid = || PrintError::Invalid("Invalid printer URI".into());
        if uri.bytes().any(|b| b <= b' ' || b >= 127 || matches!(b, b'#' | b'\\')) {
            return Err(invalid());
        }
        let (scheme, address) = uri.split_once("://").ok_or_else(invalid)?;
        let raw = scheme == "socket";
        if !matches!(scheme, "ipp" | "ipps" | "socket") { return Err(invalid()); }
        let (authority, path) = address.split_once('/').unwrap_or((address, ""));
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (host, rest) = v6.split_once(']').ok_or_else(invalid)?;
            host.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
            (host, if rest.is_empty() { None } else { Some(rest.strip_prefix(':').ok_or_else(invalid)?) })
        } else {
            let (host, port) = authority.split_once(':').map_or((authority, None), |(h, p)| (h, Some(p)));
            if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)) {
                return Err(invalid());
            }
            (host, port)
        };
        let port = port.map(str::parse::<u16>).transpose().map_err(|_| invalid())?
            .unwrap_or(if raw { 9100 } else { 631 });
        if port == 0 || (raw && !path.is_empty()) { return Err(invalid()); }
        let name = if host.contains(':') { format!("[{host}]") } else { host.to_ascii_lowercase() };
        Ok(Self {
            host: host.into(), port, authority: format!("{name}:{port}"),
            path: format!("/{path}"), secure: scheme == "ipps", raw,
        })
    }

    fn check(&self) -> Result<()> {
        // With LAN disabled, even name resolution is off limits for printers.
        let loopback = self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !loopback && (cfg!(test) || !lan::allowed()) {
            return Err(PrintError::Invalid("Printer network access disabled".into()));
        }
        lan::check_host("printer", &self.host)?;
        Ok(())
    }
}

pub struct NetworkTransport {
    uri: String,
    endpoint: Endpoint,
    config_dir: PathBuf,
    expected: Option<String>,
    observed: Option<String>,
}

impl NetworkTransport {
    pub fn new(uri: &str, config_dir: &Path) -> Result<Self> {
        let endpoint = Endpoint::parse(uri)?;
        if endpoint.raw { return Err(PrintError::Invalid("Expected IPP or IPPS URI".into())); }
        Ok(Self { uri: uri.into(), endpoint, config_dir: config_dir.into(), expected: None, observed: None })
    }

    pub fn for_printer(printer: &PrinterInfo, dir: &Path) -> Result<Self> {
        let mut transport = Self::new(&printer.uri, dir)?;
        transport.expected = printer.pinned_cert_sha256.clone();
        Ok(transport)
    }
}

impl IppTransport for NetworkTransport {
    fn uri(&self) -> &str { &self.uri }
    fn tls_fingerprint(&self) -> Option<String> { self.observed.clone() }

    fn connect(&mut self) -> Result<Box<dyn IppStream + '_>> {
        let e = &self.endpoint;
        e.check()?;
        let port = e.port.to_string();
        let stream = if e.secure {
            let (stream, der) = SocketStream::connect_capture(&e.host, &port)?;
            if der.is_empty() {
                return Err(PrintError::Invalid("Printer did not provide a certificate".into()));
            }
            let pin = tls::fingerprint(&der);
            config::check_pin(&self.config_dir, &e.authority, &pin, self.expected.as_deref())?;
            self.observed = Some(tls::to_hex(&pin));
            stream
        } else {
            SocketStream::connect_timeout(&e.host, &port, false, false, TIMEOUT)?
        };
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        Ok(Box::new(stream))
    }
}

/// Report completed payload bytes. Returning false aborts the stream before
/// the next chunk and prevents a partial job from being marked complete.
pub type Progress<'a> = dyn FnMut(u64) -> bool + 'a;
pub type Body<'a> = dyn FnMut(&mut dyn Write) -> Result<()> + 'a;

struct Payload<'a> {
    stream: &'a mut dyn Write,
    progress: &'a mut Progress<'a>,
    sent: u64,
    canceled: bool,
    chunked: bool,
}

impl Write for Payload<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() { return Ok(0); }
        if self.canceled { return Err(io::Error::other("Print canceled")); }
        let n = data.len().min(CHUNK);
        if self.chunked {
            write!(self.stream, "{n:x}\r\n")?;
        }
        self.stream.write_all(&data[..n])?;
        if self.chunked { self.stream.write_all(b"\r\n")?; }
        self.sent += n as u64;
        self.canceled = !(self.progress)(self.sent);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> { self.stream.flush() }
}

pub(crate) fn upload(
    stream: &mut dyn Write, body: &mut Body<'_>, progress: &mut Progress<'_>, chunked: bool,
) -> Result<()> {
    let mut payload = Payload { stream, progress, sent: 0, canceled: false, chunked };
    // Small writes (e.g. RLE scanlines) coalesce. Full chunks bypass the buffer.
    let mut buffered = io::BufWriter::with_capacity(CHUNK, &mut payload);
    let result = body(&mut buffered).and_then(|_| Ok(buffered.flush()?));
    let _ = buffered.into_parts();
    if payload.canceled { return Err(PrintError::Canceled); }
    result
}

/// Raw JetDirect. With PJL disabled, the caller supplies the complete printer language stream.
pub fn raw9100(uri: &str, pjl: bool, body: &mut Body<'_>, progress: &mut Progress<'_>) -> Result<()> {
    let endpoint = Endpoint::parse(uri)?;
    if !endpoint.raw { return Err(PrintError::Invalid("Expected socket URI".into())); }
    endpoint.check()?;
    if !progress(0) { return Err(PrintError::Canceled); }
    let mut stream = lan::connect_host("raw printer", &endpoint.host, endpoint.port, Some(TIMEOUT))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    if pjl { stream.write_all(b"\x1b%-12345X@PJL JOB\r\n@PJL ENTER LANGUAGE=PDF\r\n")?; }
    upload(&mut stream, body, progress, false)?;
    if pjl { stream.write_all(b"\x1b%-12345X")?; }
    stream.shutdown(Shutdown::Write)?;
    io::copy(&mut stream, &mut io::sink())?;
    Ok(())
}
