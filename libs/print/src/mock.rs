//! All printer simulations are private loopback listeners with ephemeral ports.

use crate::*;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!("print-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
}

#[test]
fn registry_round_trip_and_invalid_update() {
    let dir = TempDir::new();
    let mut registry = PrinterRegistry {
        default_printer: Some("laser".into()),
        printers: vec![PrinterInfo {
            id: "laser".into(), name: "Color \"A\" \\ A4\nÉ".into(),
            uri: "ipps://127.0.0.1/ipp/print".into(),
            fallback_uri: Some("ipp://127.0.0.1/ipp/print".into()),
            default_paper: PaperSize::Photo4x6, default_duplex: DuplexMode::LongEdge,
            default_color: ColorMode::Monochrome, pinned_cert_sha256: Some("ab".repeat(32)),
            ..PrinterInfo::default()
        }],
    };
    registry.save(&dir.0).unwrap();
    let loaded = PrinterRegistry::load(&dir.0).unwrap();
    assert_eq!(registry, loaded);
    registry.printers[0].uri.push_str("\r\nFoo: x");
    assert!(registry.save(&dir.0).is_err());
    assert_eq!(PrinterRegistry::load(&dir.0).unwrap(), loaded);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

use crate::ipp::{self, Attribute, Group, IppValue as Value, Job, Message};
use makepad_os_net::{crypto, tls13::{TlsServerConfig, TlsStream}};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

struct MockPrinter {
    listener: TcpListener,
}

impl MockPrinter {
    fn new() -> Self {
        Self { listener: TcpListener::bind("127.0.0.1:0").unwrap() }
    }

    fn uri(&self, scheme: &str) -> String {
        let path = if scheme == "socket" { "" } else { "/ipp/print" };
        format!("{scheme}://{}{path}", self.listener.local_addr().unwrap())
    }

    fn accept(&self) -> TcpStream {
        let (s, peer) = self.listener.accept().unwrap();
        assert!(peer.ip().is_loopback());
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        s
    }

    fn receive(&self, operation: u16) -> Request<TcpStream> {
        Request::read(self.accept(), operation)
    }

    fn client(&self, dir: &TempDir) -> IppClient<NetworkTransport> {
        IppClient::new(NetworkTransport::new(&self.uri("ipp"), &dir.0).unwrap())
    }
}

struct Request<S> {
    stream: S,
    message: Message,
    data: Vec<u8>,
    chunks: Vec<usize>,
    auth: Option<String>,
    complete: bool,
}

impl<S: Read + Write> Request<S> {
    fn read(stream: S, operation: u16) -> Self {
        let mut reader = BufReader::new(stream);
        let mut size = None;
        let mut chunked = false;
        let mut auth = None;
        let mut expect = false;
        let mut lines = reader.by_ref().lines();
        assert_eq!(lines.next().unwrap().unwrap(), "POST /ipp/print HTTP/1.1");
        for line in &mut lines {
            let line = line.unwrap();
            if line.is_empty() { break; }
            let (key, value) = line.split_once(": ").unwrap();
            match key {
                "Content-Length" => size = Some(value.parse::<usize>().unwrap()),
                "Transfer-Encoding" => { assert_eq!(value, "chunked"); chunked = true; }
                "Authorization" => auth = Some(value.to_string()),
                "Content-Type" => assert_eq!(value, "application/ipp"),
                "Expect" => { assert_eq!(value, "100-continue"); expect = true; }
                _ => {}
            }
        }
        if expect { reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap(); }
        let mut data = Vec::new();
        let mut chunks = Vec::new();
        let mut complete = false;
        if chunked {
            assert!(size.is_none());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 { break; }
                let n = usize::from_str_radix(line.trim_end(), 16).unwrap();
                if n == 0 { complete = true; }
                let offset = data.len();
                data.resize(offset + n, 0);
                reader.read_exact(&mut data[offset..]).unwrap();
                let mut crlf = [0; 2];
                reader.read_exact(&mut crlf).unwrap();
                assert_eq!(&crlf, b"\r\n");
                if complete { break; }
                chunks.push(n);
            }
        } else {
            data.resize(size.unwrap(), 0);
            reader.read_exact(&mut data).unwrap();
            complete = true;
        }
        let (message, offset) = Message::decode(&data).unwrap();
        assert_eq!(message.code, operation);
        assert_eq!(message.groups[0].attributes[0].name, "attributes-charset");
        assert_eq!(message.groups[0].attributes[1].name, "attributes-natural-language");
        assert_eq!(message.groups[0].attributes[2].name, "printer-uri");
        if chunked { assert_eq!(chunks[0], offset); }
        Self { stream: reader.into_inner(), message, data: data.split_off(offset), chunks, auth, complete }
    }

    fn reply(mut self, code: u16, groups: Vec<Group>) {
        assert!(self.complete);
        let message = Message {
            version: self.message.version, code, request_id: self.message.request_id, groups,
        };
        let data = message.encode().unwrap();
        self.stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/ipp\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        for part in data.chunks(127) {
            write!(self.stream, "{:x}\r\n", part.len()).unwrap();
            self.stream.write_all(part).unwrap();
            self.stream.write_all(b"\r\n").unwrap();
        }
        self.stream.write_all(b"0\r\n\r\n").unwrap();
        self.stream.flush().unwrap();
    }
}

fn strings(name: &str, tag: u8, values: &[&str]) -> Attribute {
    Attribute { name: name.into(), values: values.iter().map(|s| Value::String(tag, (*s).into())).collect() }
}

fn office() -> Group {
    Group { tag: 4, attributes: vec![
        Attribute::text("printer-name", 0x42, "Office"),
        Attribute::new("printer-state", Value::Enum(3)),
        Attribute::new("printer-is-accepting-jobs", Value::Boolean(true)),
        Attribute::text("document-format-supported", 0x49, "application/pdf"),
        Attribute { name: "operations-supported".into(), values: vec![Value::Enum(5), Value::Enum(6)] },
        Attribute::new("color-supported", Value::Boolean(true)),
        strings("sides-supported", 0x44, &["one-sided", "two-sided-long-edge", "two-sided-short-edge"]),
        strings("media-supported", 0x44, &["iso_a4_210x297mm", "na_letter_8.5x11in", "na_index-4x6_4x6in"]),
        Attribute::new("page-ranges-supported", Value::Boolean(true)),
        strings("marker-names", 0x42, &["K", "C", "M", "Y"]),
        strings("marker-colors", 0x42, &["#000000", "#00ffff", "#ff00ff", "#ffff00"]),
        strings("marker-types", 0x44, &["toner", "toner", "toner", "toner"]),
        Attribute { name: "marker-levels".into(), values: [74, 18, 19, 100].map(Value::Integer).to_vec() },
    ] }
}

fn status(id: i32, state: i32) -> Group {
    Group { tag: 2, attributes: vec![
        Attribute::new("job-id", Value::Integer(id)),
        Attribute::new("job-state", Value::Enum(state)),
        Attribute::new("job-impressions-completed", Value::Integer(3)),
        Attribute::new("job-media-sheets-completed", Value::Integer(2)),
    ] }
}

#[test]
fn office_validate_stream_pdf_and_track_queue() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let mut client = mock.client(&dir);
    let pdf: Arc<[u8]> = test_page(PaperSize::A4).unwrap().into();
    let expected = pdf.clone();
    let server = thread::spawn(move || {
        mock.receive(ipp::GET_PRINTER_ATTRIBUTES).reply(0, vec![office()]);
        let validate = mock.receive(ipp::VALIDATE_JOB);
        assert_eq!(validate.message.values("page-ranges"), &[Value::Range(1, 1)]);
        assert!(matches!(validate.message.values("media-col"), [Value::Collection(_)]));
        validate.reply(0, vec![]);
        let create = mock.receive(ipp::CREATE_JOB);
        assert_eq!(create.message.values("sides")[0].as_str(), Some("two-sided-long-edge"));
        create.reply(0, vec![status(7, 3)]);
        let req = mock.receive(ipp::SEND_DOCUMENT);
        assert_eq!(req.message.values("last-document"), &[Value::Boolean(true)]);
        assert_eq!(req.message.values("job-id"), &[Value::Integer(7)]);
        assert_eq!(req.message.values("document-format")[0].as_str(), Some("application/pdf"));
        assert_eq!(req.data, expected.as_ref());
        assert_eq!(&req.chunks[1..], expected.chunks(65536).map(|p| p.len()).collect::<Vec<_>>());
        req.reply(0, vec![]);
        mock.receive(ipp::GET_JOBS).reply(0, vec![status(6, 4), status(7, 5)]);
        mock.receive(ipp::GET_JOB_ATTRIBUTES).reply(0, vec![status(7, 9)]);
    });
    let caps = client.get_printer_attributes().unwrap();
    assert!(caps.color && caps.duplex_long && caps.duplex_short);
    assert_eq!(caps.state, PrinterState::Idle);
    assert_eq!(caps.markers.len(), 4);
    assert_eq!(caps.markers[1].level_pct, 18);
    assert_eq!(caps.markers[1].color_hex, "#00ffff");
    assert_eq!(caps.media[2], PaperSize::Photo4x6.keyword());
    client.expect_continue(true);
    let ticket = PrintTicket {
        page_range: PageRange::Range(vec![(1, 1)]), duplex: DuplexMode::LongEdge,
        media_source: Some("tray-1".into()), ..PrintTicket::default()
    };
    let doc = PrintDocument::PdfBytes(pdf.clone());
    let job = Job { title: "Test", ticket: &ticket, document: &doc, capabilities: &caps };
    client.validate_job(&job).unwrap();
    let mut progress = Vec::new();
    let id = client.submit(&job, &mut |sent| { progress.push(sent); true }).unwrap();
    assert_eq!(id, 7);
    assert_eq!(progress.first(), Some(&0));
    assert_eq!(progress.last().copied(), Some(pdf.len() as u64));
    let jobs = client.get_jobs().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].state, PrintJobState::Processing);
    let done = client.get_job_attributes(id).unwrap();
    assert_eq!(done.state, PrintJobState::Completed);
    assert_eq!((done.impressions_completed, done.sheets_completed), (3, 2));
    server.join().unwrap();
}

#[test]
fn budget_inkjet_print_job_rasterizes_pdf_in_both_languages() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let mut client = mock.client(&dir);
    let server = thread::spawn(move || {
        mock.receive(ipp::GET_PRINTER_ATTRIBUTES).reply(0, vec![Group { tag: 4, attributes: vec![
            strings("document-format-supported", 0x49, &["image/urf", "image/pwg-raster", "image/jpeg"]),
            strings("urf-supported", 0x44, &["W8", "RS36", "DM3"]),
            Attribute::new("pwg-raster-document-resolution-supported", Value::Resolution(36, 36, 3)),
            Attribute::text("pwg-raster-document-sheet-back", 0x44, "rotated"),
            Attribute::text("pwg-raster-document-type-supported", 0x44, "sgray_8"),
        ] }]);
        for (format, magic, offset) in [("image/pwg-raster", &b"RaS2"[..], 1800), ("image/urf", &b"UNIRAST\0"[..], 44)] {
            let req = mock.receive(ipp::PRINT_JOB);
            assert_eq!(req.message.values("document-format")[0].as_str(), Some(format));
            assert!(req.data.starts_with(magic));
            assert!(req.data.len() > offset + 100);
            assert!(!req.chunks.is_empty());
            req.reply(0, vec![status(8, 3)]);
        }
    });
    let mut caps = client.get_printer_attributes().unwrap();
    assert_eq!(caps.sheet_back, "rotated");
    let ticket = PrintTicket { paper: PaperSize::Photo4x6, duplex: DuplexMode::LongEdge, ..PrintTicket::default() };
    let document = PrintDocument::PdfBytes(test_page(ticket.paper).unwrap().into());
    for _ in 0..2 {
        let job = Job { title: "Photo", ticket: &ticket, document: &document, capabilities: &caps };
        assert_eq!(client.submit(&job, &mut |_| true).unwrap(), 8);
        caps.formats.retain(|f| f != "image/pwg-raster");
    }
    server.join().unwrap();
}

#[test]
fn faults_auth_and_version_retry_preserve_media_and_toner_warnings() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let mut client = mock.client(&dir);
    let server = thread::spawn(move || {
        for code in [401, 426] {
            let mut req = mock.receive(ipp::GET_PRINTER_ATTRIBUTES);
            assert!(req.auth.is_none());
            write!(req.stream, "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\n\r\n").unwrap();
        }
        let req = mock.receive(ipp::GET_PRINTER_ATTRIBUTES);
        assert_eq!(req.auth.as_deref(), Some("Basic dTpw"));
        assert_eq!(req.message.version, (2, 0));
        req.reply(0x0503, vec![]);
        let req = mock.receive(ipp::GET_PRINTER_ATTRIBUTES);
        assert_eq!(req.message.version, (1, 1));
        req.reply(0, vec![Group { tag: 4, attributes: vec![
            Attribute::new("printer-state", Value::Enum(5)),
            strings("printer-state-reasons", 0x44, &["media-jam", "toner-empty"]),
            Attribute::new("printer-is-accepting-jobs", Value::Boolean(false)),
        ] }]);
        let req = mock.receive(ipp::GET_JOBS);
        assert_eq!(req.message.version, (1, 1));
        req.reply(0x0503, vec![]);
    });
    for code in [401, 426] {
        assert_eq!(client.get_printer_attributes(), Err(PrintError::Http(code)));
    }
    client.set_basic_auth("u", "p");
    let caps = client.get_printer_attributes().unwrap();
    assert_eq!(client.version(), (1, 1));
    assert_eq!(caps.state, PrinterState::Stopped);
    assert_eq!(caps.accepting_jobs, Some(false));
    assert_eq!(caps.reasons, ["media-jam", "toner-empty"]);
    assert_eq!(client.get_jobs(), Err(PrintError::Ipp(0x0503, String::new())));
    server.join().unwrap();
}

#[test]
fn interrupt_stream_and_cancel_created_job() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let mut client = mock.client(&dir);
    let server = thread::spawn(move || {
        mock.receive(ipp::CREATE_JOB).reply(0, vec![status(11, 3)]);
        let req = mock.receive(ipp::SEND_DOCUMENT);
        assert!(!req.complete);
        assert_eq!(req.data.len(), 65536);
        drop(req);
        let cancel = mock.receive(ipp::CANCEL_JOB);
        assert_eq!(cancel.message.values("job-id"), &[Value::Integer(11)]);
        cancel.reply(0, vec![]);
    });
    let file = dir.0.join("stream.pdf");
    fs::write(&file, vec![b'x'; 200_000]).unwrap();
    let ticket = PrintTicket::default();
    let caps = PrinterCapabilities {
        formats: vec!["application/pdf".into()], operations: vec![ipp::CREATE_JOB, ipp::SEND_DOCUMENT],
        ..PrinterCapabilities::default()
    };
    let doc = PrintDocument::PdfFile(file);
    let job = Job { title: "Cancel", ticket: &ticket, document: &doc, capabilities: &caps };
    assert_eq!(client.submit(&job, &mut |sent| sent == 0), Err(PrintError::Canceled));
    server.join().unwrap();
}

fn certificate(id: u8) -> TlsServerConfig {
    let mut secret = [0; 32];
    secret[31] = id;
    let key_x963 = crypto::p256_key_from_secret(&secret).unwrap();
    let cert_der = crypto::build_p256_x509_cert(&key_x963, "localhost", None);
    TlsServerConfig { key_x963, cert_der }
}

#[test]
fn ipps_pin_rotation_blocks_all_http_until_explicit_trust() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let mut client = IppClient::new(NetworkTransport::new(&mock.uri("ipps"), &dir.0).unwrap());
    let server = thread::spawn(move || {
        let first = certificate(7);
        let next = certificate(8);
        for (i, identity) in [&first, &next, &next].into_iter().enumerate() {
            let mut rnd = [0; 96];
            makepad_network::tls::os_random(&mut rnd).unwrap();
            let config = TlsServerConfig { key_x963: identity.key_x963, cert_der: identity.cert_der.clone() };
            let mut stream = TlsStream::accept(mock.accept(), config, &rnd).unwrap();
            if i == 1 {
                let mut byte = [0];
                assert!(!matches!(stream.read(&mut byte), Ok(1)));
            } else {
                Request::read(stream, ipp::GET_PRINTER_ATTRIBUTES).reply(0, vec![office()]);
            }
        }
    });
    let old = client.get_printer_attributes().unwrap().tls_fingerprint.unwrap();
    let change = client.get_printer_attributes().unwrap_err();
    let PrintError::CertChanged { host_port, old_hex, new_hex } = &change else { panic!("{change:?}") };
    assert_eq!(old_hex, &old);
    assert_ne!(old_hex, new_hex);
    let pins = makepad_network::tls::KnownHosts::new(dir.0.join("printer_known_hosts"));
    assert_eq!(makepad_network::tls::to_hex(&pins.get(host_port).unwrap().unwrap()), old);
    config::trust_change(&dir.0, &change).unwrap();
    assert!(config::trust_change(&dir.0, &change).is_err());
    let new = client.get_printer_attributes().unwrap().tls_fingerprint.unwrap();
    assert_eq!(&new, new_hex);
    server.join().unwrap();
}

#[test]
fn worker_raw_pjl_and_nonblocking_snapshots() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let printer = PrinterInfo {
        id: "raw".into(), name: "Raw".into(), uri: mock.uri("socket"),
        transport: Transport::Raw9100, ..PrinterInfo::default()
    };
    let server = thread::spawn(move || {
        let mut data = Vec::new();
        mock.accept().read_to_end(&mut data).unwrap();
        data
    });
    let (wake, ready) = mpsc::channel();
    let mut worker = PrintWorker::start(dir.0.clone(), Arc::new(move || { let _ = wake.send(()); })).unwrap();
    worker.try_send(PrintCommand::SaveRegistry(PrinterRegistry {
        printers: vec![printer], default_printer: Some("raw".into()),
    })).unwrap();
    let pdf: Arc<[u8]> = test_page(PaperSize::Letter).unwrap().into();
    worker.try_send(PrintCommand::Submit {
        id: 33, title: "Test page".into(), document: PrintDocument::PdfBytes(pdf.clone()),
        ticket: PrintTicket { printer_id: "raw".into(), ..PrintTicket::default() },
    }).unwrap();
    loop {
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let snapshot = worker.try_recv().unwrap();
        assert_eq!(snapshot.error, None);
        if let Some(job) = snapshot.jobs.first() {
            assert_eq!(job.id, 33);
            if job.state.terminal() {
                assert_eq!(job.state, PrintJobState::Completed);
                assert_eq!(job.bytes_sent, pdf.len() as u64);
                break;
            }
        }
    }
    let raw = server.join().unwrap();
    assert_eq!(raw.strip_prefix(b"\x1b%-12345X@PJL JOB\r\n@PJL ENTER LANGUAGE=PDF\r\n")
        .unwrap().strip_suffix(b"\x1b%-12345X").unwrap(), pdf.as_ref());
}

#[test]
fn printer_endpoints_and_ticket_bounds() {
    assert!(mdns::Browser::open().unwrap().is_none());
    let dir = TempDir::new();
    for bad in ["http://127.0.0.1/", "ipp://x:0/", "ipp://x:9/\r\n", "ipps://u:p@x/", "ipp://[::1]:bad/"] {
        assert!(NetworkTransport::new(bad, &dir.0).is_err());
    }
    let mut blocked = NetworkTransport::new("ipp://192.0.2.1/ipp/print", &dir.0).unwrap();
    assert!(blocked.connect().is_err());
    for ranges in [vec![], vec![(0, 1)], vec![(3, 1)], vec![(1, 2), (2, 3)]] {
        let ticket = PrintTicket { page_range: PageRange::Range(ranges), ..PrintTicket::default() };
        assert!(ticket.validate().is_err());
    }
}

#[test]
fn print_job_version_retry_reopens_the_file() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let mut client = mock.client(&dir);
    let path = dir.0.join("replay.pdf");
    let bytes = test_page(PaperSize::Letter).unwrap();
    fs::write(&path, &bytes).unwrap();
    let server = thread::spawn(move || {
        let first = mock.receive(ipp::PRINT_JOB);
        assert_eq!(first.message.version, (2, 0));
        assert_eq!(first.data, bytes);
        let id = first.message.request_id;
        first.reply(0x0503, vec![]);
        let second = mock.receive(ipp::PRINT_JOB);
        assert_eq!(second.message.version, (1, 1));
        assert_ne!(second.message.request_id, id);
        assert_eq!(second.data, bytes);
        second.reply(0, vec![status(4, 3)]);
    });
    let job = Job {
        title: "Retry", document: &PrintDocument::PdfFile(path), ticket: &PrintTicket::default(),
        capabilities: &PrinterCapabilities { formats: vec!["application/pdf".into()], ..PrinterCapabilities::default() },
    };
    assert_eq!(client.submit(&job, &mut |_| true).unwrap(), 4);
    server.join().unwrap();
}

#[test]
fn worker_cancels_during_create_without_uploading_the_document() {
    let dir = TempDir::new();
    let mock = MockPrinter::new();
    let printer = PrinterInfo {
        id: "local".into(), name: "Laser".into(), uri: mock.uri("ipp"), ..PrinterInfo::default()
    };
    PrinterRegistry { printers: vec![printer], ..PrinterRegistry::default() }.save(&dir.0).unwrap();
    let (wake, ready) = mpsc::channel();
    let mut worker = PrintWorker::start(dir.0.clone(), Arc::new(move || { let _ = wake.send(()); })).unwrap();
    worker.try_send(PrintCommand::Submit {
        id: 22, title: "Queued".into(), document: PrintDocument::PdfBytes(Arc::from([1u8; 100])),
        ticket: PrintTicket { printer_id: "local".into(), ..PrintTicket::default() },
    }).unwrap();
    mock.receive(ipp::GET_PRINTER_ATTRIBUTES).reply(0, vec![office()]);
    let create = mock.receive(ipp::CREATE_JOB);
    worker.try_send(PrintCommand::Cancel(22)).unwrap();
    create.reply(0, vec![status(52, 3)]);
    let cancel = mock.receive(ipp::CANCEL_JOB);
    assert_eq!(cancel.message.values("job-id"), &[Value::Integer(52)]);
    cancel.reply(0, vec![]);
    loop {
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let snapshot = worker.try_recv().unwrap();
        assert_eq!(snapshot.error, None);
        if let Some(job) = snapshot.jobs.first() {
            if job.state.terminal() {
                assert_eq!(job.state, PrintJobState::Canceled);
                assert_eq!(job.bytes_sent, 0);
                break;
            }
        }
    }
}

#[test]
fn restored_pin_can_only_be_replaced_by_confirming_its_exact_change() {
    let dir = TempDir::new();
    let key = "127.0.0.1:631";
    let saved = "11".repeat(32);
    let change = config::check_pin(&dir.0, key, &[0x22; 32], Some(&saved)).unwrap_err();
    assert!(matches!(change, PrintError::CertChanged { .. }));
    config::trust_change(&dir.0, &change).unwrap();
    config::check_pin(&dir.0, key, &[0x22; 32], None).unwrap();
    assert!(config::check_pin(&dir.0, key, &[0x33; 32], None).is_err());
    assert!(config::trust_change(&dir.0, &change).is_err());
}
