use crate::{
    builder::{BundleBuilder, NoCompiler, CLOSURE_FILE},
    bundle::*,
    compiler::*,
    host::BundleHost,
    invite::{base64url, decode_base64url, parse_code, parse_code_flagged, Hint, Invite, Labels, REMOTE_LABELS},
    knock::{self, Here, Knock, KnockKeys, NOTE_LEN},
    pack::*,
    proof::{BrowserProof, DeviceKey, Frames, HostProof, Mode},
    rtc::{message, LinkPhase, RtcConfig, RtcHost},
    server::{Frame, FrameReader, WebServer},
    session::{LinkOut, RemoteApp, Session, LINES, LIVE, MAX_QUEUED_BYTES},
};
use makepad_network::{digest::sha256_hash, tls::to_hex};
use makepad_webrtc::{data::DataEvent, data_browser::DataBrowser};
use std::{fs, io::{Read, Write}, net::{Ipv4Addr, TcpStream, UdpSocket}, path::{Path, PathBuf}, sync::{mpsc, Arc}, time::{Duration, Instant}};

pub(crate) static SPEC: BundleSpec = BundleSpec {
    stem: "client", format: "client-1", package: "client", wasm_path: "client.wasm", max_brotli_bytes: 1 << 20,
    fonts: &["Inter.ttf"], forbidden_fonts: LARGE_FONTS, assets: &[WIDGET_ICONS], inputs: &[FingerprintInput::Closure { dir: "app" }],
};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wasm-remote-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

/// Bytes that compress, but not to nothing.
fn filler(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len).map(|i| {
        x ^= x << 13; x ^= x >> 17; x ^= x << 5;
        if i % 3 == 0 { (x >> 8) as u8 } else { b'a' + (i % 23) as u8 }
    }).collect()
}

fn input() -> PackInput {
    PackInput {
        host_js: filler(40_000, 1), wasm: [&b"\0asm\x01\0\0\0"[..], &filler(400_000, 2)].concat(),
        fonts: vec![("makepad_widgets/resources/b.ttf".into(), filler(30_000, 3)), ("makepad_widgets/resources/a.ttf".into(), filler(50_000, 4))],
        assets: vec![("makepad_widgets/resources/icons/caret.svg".into(), b"<svg>caret</svg>".to_vec())], build_id: "test-build".into(),
    }
}

/// Everything a decoder makes of `bytes`, which may stop mid-stream.
fn unbrotli(bytes: &[u8]) -> Vec<u8> {
    let (mut out, mut buf, mut reader) = (Vec::new(), vec![0; 1 << 16], brotli::Decompressor::new(bytes, 1 << 16));
    while let Ok(n @ 1..) = reader.read(&mut buf) { out.extend_from_slice(&buf[..n]); }
    out
}

fn gunzip(bytes: &[u8]) -> Vec<u8> { makepad_fast_inflate::gzip_decompress_vec(bytes).expect("a whole gzip member") }

#[test]
fn a_bundle_round_trips_and_each_part_decodes_from_its_own_bytes() {
    let bundle = pack_mtwb(&SPEC, &input(), PackProfile::OnDemand).unwrap();
    let m = &bundle.manifest;
    let entries = parse_mtwb(&SPEC, &bundle.archive).unwrap();
    assert_eq!(entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["host.js", "client.wasm", "makepad_widgets/resources/a.ttf",
        "makepad_widgets/resources/b.ttf", "makepad_widgets/resources/icons/caret.svg"]);
    assert!(entries[1].bytes(&bundle.archive) == input().wasm && entries[2].bytes(&bundle.archive) == input().fonts[1].1);
    assert!(unbrotli(&bundle.br) == bundle.archive && gunzip(&bundle.gz) == bundle.archive);
    assert_eq!(m.parts.iter().map(|p| (p.id.as_str(), p.files)).collect::<Vec<_>>(), [("runtime", 1), ("wasm", 1), ("fonts", 2), ("icons", 1)]);
    let mut end = 0;
    for part in &m.parts {
        end += part.raw_bytes as usize;
        let prefix = unbrotli(&bundle.br[..part.br_end as usize]);
        assert!(prefix.len() >= end && prefix[..end] == bundle.archive[..end], "{}: whole from its own bytes", part.id);
        if part.gz_end as usize != bundle.gz.len() {
            // The flush leaves the stream at a byte: an empty last block and the trailer close it.
            let crc = makepad_fast_inflate::crc32(&bundle.archive[..end]).to_le_bytes();
            let closed = [&bundle.gz[..part.gz_end as usize], &[1, 0, 0, 0xff, 0xff], &crc, &(end as u32).to_le_bytes()].concat();
            assert!(gunzip(&closed) == bundle.archive[..end], "{}", part.id);
        }
    }
    assert_eq!((end, m.parts[3].br_end as usize, m.parts[3].gz_end as usize), (bundle.archive.len(), bundle.br.len(), bundle.gz.len()));
    assert_eq!(BundleManifest::from_json(&SPEC, m.to_json().as_bytes()).as_ref(), Some(m));
    let other = BundleSpec { format: "client-2", ..SPEC };
    assert!(BundleManifest::from_json(&other, m.to_json().as_bytes()).is_none(), "another format's manifest is refused");
    assert!(verify_mtwb_budget(&bundle, bundle.br.len()).is_ok() && verify_mtwb_budget(&bundle, bundle.br.len() - 1).is_err());
    for font in LARGE_FONTS {
        let mut large = input();
        large.fonts.push((format!("makepad_widgets/resources/{font}Regular.ttf"), vec![1; 16]));
        assert!(pack_mtwb(&SPEC, &large, PackProfile::OnDemand).is_err(), "{font} is refused");
    }
    for cut in [0, 7, 19, 40, bundle.archive.len() - 1] { assert!(parse_mtwb(&SPEC, &bundle.archive[..cut]).is_err()); }
}

#[test]
fn packing_tells_only_forward_progress_and_reaches_its_total() {
    #[derive(Default)]
    struct Heard { phases: Vec<PackPhase>, steps: Vec<(u64, u64)> }
    impl PackProgress for Heard {
        fn phase(&mut self, phase: PackPhase) { self.phases.push(phase); }
        fn step(&mut self, done: u64, total: u64) { self.steps.push((done, total)); }
    }
    let mut heard = Heard::default();
    pack_mtwb_with(&SPEC, &input(), PackProfile::OnDemand, &mut heard).unwrap();
    assert_eq!(heard.phases, [PackPhase::Packing, PackPhase::Compressing]);
    assert_eq!(heard.steps[0], (1, 1));
    let compressing = &heard.steps[1..];
    let total = compressing[0].1;
    assert!(compressing.len() > 4 && compressing.iter().all(|step| step.1 == total) && compressing.last() == Some(&(total, total)), "{compressing:?}");
    assert!(compressing.windows(2).all(|pair| pair[0].0 < pair[1].0), "{compressing:?}");
}

#[test]
fn a_module_s_own_fonts_are_packed_without_the_large_faces() {
    let list = format!("asset=makepad_widgets/resources/b.ttf\nother=x\nasset=makepad_widgets/resources/{}Regular.ttf\nasset=makepad_widgets/resources/a.ttf\nasset=makepad_widgets/resources/a.ttf\n", LARGE_FONTS[0]);
    let leb = |n: usize| [n as u8 & 0x7f | 0x80, (n >> 7) as u8];
    let body = [&leb(FONT_ASSET_SECTION.len())[..], FONT_ASSET_SECTION.as_bytes(), list.as_bytes()].concat();
    let wasm = [&b"\0asm\x01\0\0\0\0"[..], &leb(body.len()), &body].concat();
    assert_eq!(font_assets(&SPEC, &wasm), ["makepad_widgets/resources/a.ttf", "makepad_widgets/resources/b.ttf"]);
}

#[test]
fn rustc_s_target_and_linker_enable_threads_together() {
    let base = r#"{"arch":"wasm32"}"#;
    assert_eq!(wasm_target_spec(base.into(), false).unwrap(), base);
    let shared = wasm_target_spec(base.into(), true).unwrap();
    assert!(shared.contains(WASM_TARGET_SPEC_FEATURES) && shared.contains("+atomics") && shared.contains("+simd128"));
    assert!(wasm_target_spec(shared, true).is_err(), "never two feature lists");
    assert!(WASM_RUSTFLAGS_THREADED.contains("--shared-memory") && !WASM_RUSTFLAGS_SINGLE_THREADED.contains("+atomics"));
}

#[test]
fn the_sources_are_the_named_checkout_s_then_the_running_one_s() {
    let dir = temp("workspace");
    let (named, built, compiled_in) = (dir.join("named"), dir.join("built"), dir.join("compiled-in"));
    let holds = |root: &Path| [&named, &built, &compiled_in].contains(&&root.to_owned());
    let find = |name: Option<&Path>, jit, exe: &Path| locate_workspace_root_from(&SPEC, name, jit, Some(exe), &compiled_in, &holds);
    let (inside, outside) = (built.join("target/release/app"), dir.join("installed/app"));
    assert_eq!(find(Some(&named), true, &inside).as_ref(), Some(&named));
    assert_eq!(find(Some(&dir), false, &inside).as_ref(), Some(&built), "a name that holds no checkout is passed over");
    assert_eq!(find(None, true, &inside).as_ref(), Some(&compiled_in), "the runner's own checkout says nothing of the app's");
    assert_eq!(find(None, false, &outside).as_ref(), Some(&compiled_in));
    fs::create_dir_all(dir.join("installed/web")).unwrap();
    fs::write(dir.join("installed/web").join(SPEC.meta_file()), b"{}").unwrap();
    assert_eq!(find(None, false, &outside), None, "a packaged app has no sources");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn the_checkout_gives_the_runtime_the_icons_and_the_fonts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (fonts, assets) = gather_resources(&SPEC, &root, b"\0asm\x01\0\0\0").unwrap();
    assert_eq!(fonts.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["makepad_widgets/resources/Inter.ttf"]);
    assert!(!assets.is_empty() && assets.iter().all(|(path, _)| path.starts_with("makepad_widgets/resources/icons/") && path.ends_with(".svg")));
    let names = makepad_web_pack::js::export_references(&host_runtime(&root, true).unwrap()).unwrap();
    assert!(names.contains("__makepad_cannot_block"));
    assert!(host_runtime(&root, false).unwrap().contains("function start_peer_app"));
}

#[test]
fn a_bundle_appears_only_with_its_manifest() {
    let dir = temp("commit");
    let mut store = BundleStore::with_dirs(&SPEC, vec![dir.clone()]);
    let first = pack_mtwb(&SPEC, &input(), PackProfile::OnDemand).unwrap();
    let mut changed = input();
    changed.host_js.push(b'!');
    let mut second = pack_mtwb(&SPEC, &changed, PackProfile::OnDemand).unwrap();
    second.manifest.source_fingerprint = Some("5f".repeat(32));
    let staged = stage_bundle(&SPEC, &dir, &first).unwrap();
    assert!(matches!(store.status(), BundleStatus::NotReady(NotReadyReason::NotBuilt)));
    staged.commit().unwrap();
    assert!(matches!(store.status(), BundleStatus::Ready(b) if b.manifest == first.manifest));
    drop(stage_bundle(&SPEC, &dir, &second).unwrap());
    assert!(matches!(store.status(), BundleStatus::Ready(b) if b.manifest == first.manifest), "a build cut short leaves the one before");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 4, "and none of its files");

    // A folder in the way of the last file: no manifest names a half-replaced bundle.
    let gz = dir.join(SPEC.wire_file(BundleEncoding::Gz));
    fs::remove_file(&gz).unwrap();
    fs::create_dir_all(gz.join("in-the-way")).unwrap();
    assert!(write_bundle_atomic(&SPEC, &dir, &second).is_err());
    assert!(!dir.join(SPEC.meta_file()).exists() && matches!(store.status(), BundleStatus::NotReady(_)));
    fs::remove_dir_all(&gz).unwrap();
    write_bundle_atomic(&SPEC, &dir, &second).unwrap();
    assert!(matches!(store.status_checked(Some(&"5f".repeat(32))), BundleStatus::Ready(_)));
    assert!(matches!(store.status_checked(Some(&"60".repeat(32))), BundleStatus::Stale { bundle, .. } if bundle.manifest == second.manifest));
    // A device keeps only what browsers are sent; the archive is read from its Gzip form.
    fs::write(dir.join(CLOSURE_FILE), "7").unwrap();
    keep_wire_forms(&SPEC, &dir).unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "the manifest, Brotli and Gzip");
    assert!(matches!(store.status(), BundleStatus::Ready(b) if b.manifest == second.manifest && b.wire(BundleEncoding::Br) == Some(&second.br)));
    assert!(read_archive(&SPEC, &dir).unwrap() == second.archive);
    // A damaged archive is no bundle.
    fs::write(dir.join(SPEC.archive_file()), b"cut").unwrap();
    assert!(matches!(store.status(), BundleStatus::NotReady(NotReadyReason::Corrupt)));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn the_fingerprint_follows_what_the_web_links_and_nothing_else() {
    let root = temp("fingerprint");
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write("Cargo.toml", "[workspace]\n");
    write("app/Cargo.toml", "[package]\nname = \"client\"\n[dependencies]\nshared = { path = \"../shared\" }\n\
        [target.'cfg(not(target_arch = \"wasm32\"))'.dependencies]\nnative = { path = \"../native\" }\n");
    for dir in ["app", "shared", "native", "unrelated"] { write(&format!("{dir}/src/lib.rs"), dir); }
    for dir in ["shared", "native", "unrelated"] { write(&format!("{dir}/Cargo.toml"), &format!("[package]\nname = \"{dir}\"\n")); }
    let now = || SourceFingerprintCache::new(&SPEC, None).compute_now(&root).unwrap();
    let mut last = now();
    assert_eq!(last, now());
    for (path, matters) in [("app/src/lib.rs", true), ("shared/src/lib.rs", true), ("native/src/lib.rs", false), ("unrelated/src/lib.rs", false), ("platform/src/os/web/web.js", true)] {
        write(path, "edited");
        let next = now();
        assert_eq!(next != last, matters, "{path}");
        last = next;
    }
    assert_ne!(last, SourceFingerprintCache::new(&SPEC, None).with_build_mode("other").compute_now(&root).unwrap(), "another build mode is another bundle");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn the_relax_build_runs_the_checkout_s_own_host() {
    assert_eq!(Compiler::select(None, Err(std::env::VarError::NotPresent)), Ok(Compiler::Relax));
    assert_eq!(Compiler::select(Some(Compiler::Rustc), Ok("relax".into())), Ok(Compiler::Rustc));
    assert!(Compiler::select(None, Ok("unknown".into())).is_err());
    let (root, dir) = (Path::new("checkout"), Path::new("checkout/target/client"));
    let host = root.join("target/host/makepad");
    for threaded in [true, false] {
        let command = build_command(&SPEC, root, dir, &Target::Relax { host: host.clone(), threaded });
        assert_eq!((command.get_program(), command.get_current_dir()), (host.as_os_str(), Some(root)));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!((args[0].to_str(), args[1]), (Some("wasm-aot"), dir.join("relax/client.wasm").as_os_str()));
        let threads = command.get_envs().find(|(key, _)| *key == "RELAX_WEB_THREADS").unwrap().1;
        assert_eq!(threads.unwrap(), if threaded { "1" } else { "0" });
    }
}

/// Answers what it is sent, on the channel it came by; a line `live` is answered by a picture.
struct Echo { left: mpsc::Sender<()> }
struct EchoSession { out: LinkOut, left: mpsc::Sender<()> }

impl RemoteApp for Echo {
    fn open(&self, out: LinkOut) -> Option<Box<dyn Session>> { Some(Box::new(EchoSession { out, left: self.left.clone() })) }
}
impl Session for EchoSession {
    fn message(&mut self, channel: u8, bytes: &[u8]) {
        if bytes == b"live" { self.out.latest(LIVE, filler(130_000, 9)) } else { self.out.send(channel, bytes.to_vec()); }
    }
}
impl Drop for EchoSession { fn drop(&mut self) { let _ = self.left.send(()); } }

/// A host with one packed bundle, which nothing here can build again.
fn host(name: &str) -> (Arc<BundleHost>, PackedBundle, PathBuf) {
    let dir = temp(name);
    let bundle = pack_mtwb(&SPEC, &input(), PackProfile::OnDemand).unwrap();
    write_bundle_atomic(&SPEC, &dir, &bundle).unwrap();
    let driver = Arc::new(NoCompiler { workspace: None, mode: "", why: "there is no compiler here" });
    let builder = BundleBuilder::new(&SPEC, dir.clone(), Arc::new(|_| {}), driver, true);
    (BundleHost::new("Test app", false, BundleStore::with_dirs(&SPEC, vec![dir.clone()]), builder), bundle, dir)
}

fn ask(port: u16, request: &str) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(request.replace('\n', "\r\n").as_bytes()).unwrap();
    let mut all = Vec::new();
    stream.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").expect("a response head") + 4;
    (String::from_utf8(all[..end].to_vec()).unwrap(), all[end..].to_vec())
}

fn masked(first: u8, payload: &[u8]) -> Vec<u8> {
    let mask = [7, 1, 9, 3];
    let mut out = vec![first];
    if payload.len() < 126 { out.push(0x80 | payload.len() as u8); } else { out.push(0xfe); out.extend((payload.len() as u16).to_be_bytes()); }
    out.extend(mask);
    out.extend(payload.iter().enumerate().map(|(i, byte)| byte ^ mask[i % 4]));
    out
}

fn server_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0; 2];
    stream.read_exact(&mut head).unwrap();
    let len = match head[1] {
        126 => { let mut len = [0; 2]; stream.read_exact(&mut len).unwrap(); u16::from_be_bytes(len) as usize }
        127 => { let mut len = [0; 8]; stream.read_exact(&mut len).unwrap(); u64::from_be_bytes(len) as usize }
        len => len.into(),
    };
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).unwrap();
    (head[0], bytes)
}

#[test]
fn the_local_server_gives_the_page_the_bundle_and_a_live_link() {
    let (host, bundle, dir) = host("server");
    let (left, gone) = mpsc::channel();
    let server = WebServer::start(host, Arc::new(Echo { left }), "client", 0).unwrap();
    let port = server.port();
    let get = |path: &str, more: &str| ask(port, &format!("GET {path} HTTP/1.1\nHost: 127.0.0.1:{port}\n{more}\n"));

    let mut total = 0;
    for path in ["/", "/open.js", "/view.js", "/remote.js"] {
        let (head, body) = get(path, "");
        assert!(head.starts_with("HTTP/1.1 200") && head.contains("Content-Security-Policy: default-src 'none'"), "{path}: {head}");
        total += body.len();
    }
    assert!(total < 15 * 1024, "the page is {total} bytes");
    assert!(String::from_utf8(get("/", "").1).unwrap().contains("data-socket=\"client\""));

    let status = String::from_utf8(get("/wasm/status", "").1).unwrap();
    assert!(status.contains(r#""ready":true"#) && status.contains(r#""build_id":"test-build""#) && status.contains(r#""updating":false"#), "{status}");
    assert!(!status.contains(dir.to_str().unwrap()));

    let (head, body) = get("/wasm/bundle.mtwb", "Accept-Encoding: gzip, br\n");
    assert!(head.contains("Content-Encoding: br") && body == bundle.br);
    let (head, body) = get("/wasm/bundle.mtwb", "Accept-Encoding: gzip, br;q=0\n");
    assert!(head.contains("Content-Encoding: gzip") && body == bundle.gz);
    let (head, body) = get("/wasm/bundle.mtwb", "");
    assert!(!head.contains("Content-Encoding") && body == bundle.archive);
    let tag = head.split("\r\n").find_map(|line| line.strip_prefix("ETag: ")).unwrap();
    assert!(get("/wasm/bundle.mtwb", &format!("If-None-Match: {tag}\n")).0.starts_with("HTTP/1.1 304"));
    let (head, body) = ask(port, &format!("HEAD /wasm/bundle.mtwb HTTP/1.1\nHost: 127.0.0.1:{port}\n\n"));
    assert!(head.contains(&format!("Content-Length: {}", bundle.archive.len())) && body.is_empty());

    // A public name pointed at this machine, and another page's WebSocket.
    assert!(ask(port, "GET /wasm/status HTTP/1.1\nHost: evil.example.com\n\n").0.starts_with("HTTP/1.1 403"));
    let upgrade = |origin: &str| format!("GET /ws/client HTTP/1.1\nHost: 127.0.0.1:{port}\nUpgrade: websocket\nConnection: keep-alive, Upgrade\n\
        Sec-WebSocket-Version: 13\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\nOrigin: {origin}\n\n");
    assert!(ask(port, &upgrade("http://evil.example.com")).0.starts_with("HTTP/1.1 403"));
    assert!(get("/ws/client", "").0.starts_with("HTTP/1.1 400"));

    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(upgrade(&format!("http://127.0.0.1:{port}")).replace('\n', "\r\n").as_bytes()).unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") { let mut byte = [0]; stream.read_exact(&mut byte).unwrap(); head.push(byte[0]); }
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with("HTTP/1.1 101") && head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "the key's answer in RFC 6455: {head}");
    // A line in two fragments with a ping between them.
    for frame in [masked(0x01, b"RU"), masked(0x89, b"hi"), masked(0x80, b"N")] { stream.write_all(&frame).unwrap(); }
    assert_eq!(server_frame(&mut stream), (0x8a, b"hi".to_vec()));
    assert_eq!(server_frame(&mut stream), (0x82, [&[LINES][..], b"RUN"].concat()));
    stream.write_all(&masked(0x82, &[&[LINES][..], b"live"].concat())).unwrap();
    assert_eq!(server_frame(&mut stream), (0x82, [&[LIVE][..], &filler(130_000, 9)].concat()));
    assert_eq!(server.viewers(), 1);
    stream.write_all(&masked(0x88, &[])).unwrap();
    assert_eq!(server_frame(&mut stream).0, 0x88);
    gone.recv_timeout(Duration::from_secs(10)).expect("the session ends with its link");
    drop(server);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn browser_frames_are_bounded_and_masked() {
    let read = |bytes: Vec<u8>| FrameReader::new(&bytes[..], 1000).next();
    assert_eq!(read(masked(0x82, &[5; 300])).unwrap(), Frame::Binary(vec![5; 300]));
    assert!(read(masked(0x82, &[5; 1001])).is_err());
    assert!(read(vec![0x82, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]).is_err(), "a claimed length reserves nothing");
    assert!(read(vec![0x82, 1, 5]).is_err(), "unmasked");
    assert!(read(masked(0x80, b"x")).is_err() && read(masked(0x09, b"x")).is_err() && read(masked(0xc2, b"x")).is_err());
    assert!(read([masked(0x02, &[1; 600]), masked(0x80, &[1; 600])].concat()).is_err(), "fragments join up to the same bound");
}

#[test]
fn a_slow_link_keeps_the_newest_picture_and_ends_when_stuck() {
    let link = LinkOut::new(Box::new(|| {}));
    for n in 0..5 { link.latest(LIVE, vec![n]); }
    assert!(link.send(LINES, b"a".to_vec()) && link.send(LINES, b"b".to_vec()));
    let next = || link.next(Duration::ZERO).unwrap();
    assert_eq!([next(), next(), next(), next()], [Some((LINES, b"a".to_vec())), Some((LINES, b"b".to_vec())), Some((LIVE, vec![4])), None]);
    assert!(link.wait_sent(Duration::ZERO), "it all went out");
    link.latest(LIVE, vec![5]);
    assert!(!link.wait_sent(Duration::ZERO));
    let taker = { let link = link.clone(); std::thread::spawn(move || link.next(Duration::from_secs(5))) };
    assert!(link.wait_sent(Duration::from_secs(5)) && taker.join().unwrap() == Ok(Some((LIVE, vec![5]))), "taking the last one wakes the app");
    assert!(!link.send(LINES, vec![0; MAX_QUEUED_BYTES + 1]) && link.is_closed() && link.next(Duration::ZERO).is_err());
}

#[test]
fn an_invite_and_its_notes_open_only_with_the_secret() {
    let secret: [u8; 16] = std::array::from_fn(|i| i as u8);
    let hint = Hint { public: "192.0.2.1:4660".parse().unwrap(), lan: Some("198.51.100.2:80".parse().unwrap()), knock: true, fingerprint: [0xe0; 32] };
    let link = Invite::new(secret).link(&REMOTE_LABELS, "https://example.com/remote/", &hint);
    let (page, code) = link.split_once('#').unwrap();
    assert!(page.starts_with("https://example.com/remote/?") && code.len() == 83);
    let (invite, read) = parse_code(&REMOTE_LABELS, &link).unwrap();
    assert_eq!(read, hint);
    let derived = invite.derive(&REMOTE_LABELS);
    // What `web/link.js` derives with the browser's own HKDF.
    assert_eq!((derived.ice_ufrag.as_str(), to_hex(&derived.knock_slot)), ("092527c90666ad2c", "2aecbaccb145d40117cb98d1904e9da4".to_owned()));
    for cut in 0..code.len() { assert!(parse_code(&REMOTE_LABELS, &code[..cut]).is_none()); }

    // Another product's labels, and a flag of its own.
    static OTHER: Labels = Labels { version: 9, invite: b"another product", ..REMOTE_LABELS };
    let flagged = invite.code_flagged(&OTHER, 4, &hint);
    assert!(matches!(parse_code_flagged(&OTHER, 4 | 8, &flagged), Some((_, read, 4)) if read == hint));
    assert!(parse_code(&OTHER, &flagged).is_none() && parse_code_flagged(&REMOTE_LABELS, 4, &flagged).is_none());
    assert_ne!(invite.derive(&OTHER).gate, derived.gate);
    let mut bytes = [0; 5];
    assert!(decode_base64url(&base64url(b"bytes"), &mut bytes).is_some() && &bytes == b"bytes" && decode_base64url("AAAAAAB", &mut bytes).is_none());

    let keys = KnockKeys::new(&derived);
    let other = KnockKeys::new(&Invite::new([9; 16]).derive(&REMOTE_LABELS));
    let sent = Knock { candidates: vec!["203.0.113.9:5000".parse().unwrap()], at_s: 7 };
    let note = knock::seal_knock(&keys, &sent, [1; 12]).unwrap();
    assert_eq!(knock::open_knock(&keys, &note), Some(sent));
    assert!(knock::open_knock(&other, &note).is_none() && knock::open_here(&keys, &note).is_none());
    assert!(knock::open_knock(&KnockKeys::at([1; 16], derived.knock_key), &note).is_none(), "a note is bound to its slot");
    let here = Here { public: hint.public, lan: hint.lan, knock: true, at_ms: 9 };
    let note = knock::seal_here(&keys, &here, [2; 12]).unwrap();
    assert_eq!(knock::open_here(&keys, &note), Some(here));
    let body = knock::wait_body(&[(vec![keys.slot], note)]);
    assert_eq!(body.len(), 3 + 16 + NOTE_LEN);
}

fn prove(gate: [u8; 32], key: &Arc<DeviceKey>, owner: Option<[u8; 65]>) -> Option<(Frames, Frames)> {
    let mut host = HostProof::new(&REMOTE_LABELS, Arc::new(DeviceKey::generate().unwrap()), Mode { byte: 1, gate: [1; 32], device: owner }, [5; 32]).unwrap();
    let mut browser = BrowserProof::new(&REMOTE_LABELS, key.clone(), Mode { byte: 1, gate, device: None }, [5; 32], "Browser").unwrap();
    let reply = host.receive(&browser.gate(&[2]).unwrap()).ok()??;
    host.receive(&browser.receive(&reply).ok()??).ok()?;
    let (here, there) = (host.done()?, browser.done()?);
    assert_eq!((here.device, here.label.as_str()), (key.public(), "Browser"));
    Some((Frames::new(&here, true, 100_000), Frames::new(&there, false, 100_000)))
}

#[test]
fn only_the_secret_and_the_first_browser_get_past_the_proof() {
    let (first, second) = (Arc::new(DeviceKey::generate().unwrap()), Arc::new(DeviceKey::generate().unwrap()));
    assert!(prove([2; 32], &first, None).is_none(), "another secret");
    assert!(prove([1; 32], &second, Some(first.public())).is_none(), "another browser");
    let (mut host, mut browser) = prove([1; 32], &first, Some(first.public())).unwrap();
    let mut whole = None;
    for part in host.seal(5, 0, 3, &[8; 40_000]) { whole = browser.open(&part).unwrap(); }
    assert_eq!(whole, Some((5, 0, 3, vec![8; 40_000])));
    let mut played = browser.seal(4, 0, 0, b"x").remove(0);
    assert!(host.open(&played).is_ok() && host.open(&played).is_err(), "nothing opens twice");
    assert!(!host.is_open() && browser.is_open(), "a refused frame ends the session");
    played[0] ^= 1;
    let pieces = host.seal_live(1, &[7; 100_000]);
    assert!(pieces.len() == 3 && pieces.iter().all(|piece| piece.len() <= 65_536));

    let keyed = |host| Frames::from_keys([1; 32], [2; 32], host, 100).unwrap();
    assert_eq!(keyed(true).open(&keyed(false).seal(1, 0, 2, b"x")[0]), Ok(Some((1, 0, 2, b"x".to_vec()))));
    assert!(keyed(true).open(&keyed(true).seal(1, 0, 2, b"x")[0]).is_err(), "each direction has its key");
}

#[test]
fn a_host_that_knows_a_browser_does_not_enrol_it_again() {
    let mode = |device| Mode { byte: 1, gate: [1; 32], device };
    let key = Arc::new(DeviceKey::generate().unwrap());
    let enter = |pin, known: bool| {
        let mut host = HostProof::new(&REMOTE_LABELS, Arc::new(DeviceKey::generate().unwrap()), mode(pin), [5; 32]).unwrap();
        let mut browser = BrowserProof::new(&REMOTE_LABELS, key.clone(), mode(None), [5; 32], "").unwrap();
        let reply = host.receive(&browser.gate(&[2]).unwrap()).unwrap().unwrap();
        let proof = browser.receive(&reply).unwrap().unwrap();
        host.receive_checking(&proof, |device| { assert_eq!(*device, key.public()); known }).map(|_| host.done().is_some())
    };
    assert_eq!(enter(None, false), Ok(true));
    assert_eq!(enter(None, true), Err("proof refused: device not admitted"));
    assert_eq!(enter(Some(key.public()), true), Ok(true), "a proof pinned to it takes it back");
}

/// A browser on this machine, down to its UDP socket.
struct Visitor { net: DataBrowser, socket: UdpSocket, epoch: Instant, frames: Option<Frames> }

impl Visitor {
    fn new(code: &str) -> (Self, Invite, Hint) {
        let (invite, hint) = parse_code(&REMOTE_LABELS, code).unwrap();
        let derived = invite.derive(&REMOTE_LABELS);
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
        let mut net = DataBrowser::new(&derived.ice_ufrag, &derived.ice_pwd, hint.fingerprint, 0).unwrap();
        net.connect(hint.public.into(), 0);
        (Self { net, socket, epoch: Instant::now(), frames: None }, invite, hint)
    }

    fn next(&mut self) -> DataEvent {
        let mut buf = [0; 2048];
        loop {
            let now = self.epoch.elapsed().as_millis() as u64;
            assert!(now < 20_000, "the host answers");
            while let Some((to, bytes)) = self.net.transmit(now) { self.socket.send_to(&bytes, to).unwrap(); }
            if let Some(event) = self.net.poll() { return event }
            if let Ok((n, from)) = self.socket.recv_from(&mut buf) { self.net.receive(from, &buf[..n], now); }
        }
    }

    /// Opens the channel and proves itself. `false` when the host ends it.
    fn enter(&mut self, invite: &Invite, hint: &Hint, key: &Arc<DeviceKey>) -> bool {
        let mode = Mode { byte: 1, gate: invite.derive(&REMOTE_LABELS).gate, device: None };
        let mut proof = BrowserProof::new(&REMOTE_LABELS, key.clone(), mode, hint.fingerprint, "Test browser").unwrap();
        assert_eq!(self.next(), DataEvent::Open);
        self.net.send(&proof.gate(&[2]).unwrap()).unwrap();
        let DataEvent::Message(reply) = self.next() else { return false };
        self.net.send(&proof.receive(&reply).unwrap().unwrap()).unwrap();
        self.frames = Some(Frames::new(&proof.done().unwrap(), false, 1 << 20));
        true
    }

    fn send(&mut self, ty: u8, rid: u32, payload: &[u8]) {
        for part in self.frames.as_mut().unwrap().seal(ty, 0, rid, payload) { self.net.send(&part).unwrap(); }
    }

    /// The next whole sealed message, or `None` at the end.
    fn message(&mut self) -> Option<(u8, u32, Vec<u8>)> {
        loop {
            match self.next() {
                DataEvent::Message(part) => if let Some((ty, _, rid, payload)) = self.frames.as_mut().unwrap().open(&part).unwrap() { return Some((ty, rid, payload)) },
                DataEvent::StreamMessage { stream, bytes } => return Some((0, stream.into(), bytes)),
                DataEvent::Closed(_) => return None,
                DataEvent::Open => {}
            }
        }
    }
}

#[test]
fn a_single_use_link_carries_the_bundle_and_the_app_peer_to_peer() {
    let (host, bundle, dir) = host("rtc");
    let ((left, gone), (changed, news)) = (mpsc::channel(), mpsc::channel());
    let config = RtcConfig { stun: &[], ..RtcConfig::new("http://127.0.0.1:9/remote/") };
    let rtc = RtcHost::start(host, Arc::new(Echo { left }), config, Box::new(move || { let _ = changed.send(()); })).unwrap();
    let until = |wanted: &dyn Fn(&LinkPhase) -> bool| loop {
        let state = rtc.state();
        if wanted(&state.phase) { return state.url }
        news.recv_timeout(Duration::from_secs(20)).expect("the link moves on");
    };
    assert_eq!(rtc.state().phase, LinkPhase::Off);
    rtc.new_link(Some(Ipv4Addr::LOCALHOST));
    let url = until(&|phase| matches!(phase, LinkPhase::Waiting { .. })).unwrap();
    let key = Arc::new(DeviceKey::generate().unwrap());
    let (mut visitor, invite, hint) = Visitor::new(&url);
    assert!(visitor.enter(&invite, &hint, &key));

    let Some((message::STATUS, _, status)) = visitor.message() else { panic!("the host tells of its bundle first") };
    let wire = bundle.manifest.br.as_ref().unwrap();
    assert!(String::from_utf8(status).unwrap().contains(&to_hex(&wire.sha256)));
    for index in 0..wire.chunks { visitor.send(message::GET, index, &[&[0][..], &wire.sha256].concat()); }
    visitor.send(message::GET, 99, &[&[0][..], &[0; 32]].concat());
    let mut got = Vec::new();
    loop {
        match visitor.message().unwrap() {
            (message::CHUNK, 99, chunk) => { assert!(chunk.is_empty(), "no other archive"); break }
            (message::CHUNK, index, chunk) => { assert_eq!(index as usize, got.len() / BUNDLE_CHUNK_BYTES as usize); got.extend(chunk) }
            (message::STATUS, ..) => {}
            other => panic!("{:?}", other.0),
        }
    }
    assert!(sha256_hash(&got) == wire.sha256 && until(&|phase| matches!(phase, LinkPhase::Connected { browser } if browser == "Test browser")).is_none(),
        "the used link is no longer shown");

    visitor.send(message::READY, 0, &[]);
    visitor.send(message::APP, LINES.into(), b"RUN");
    let app = |visitor: &mut Visitor| loop { match visitor.message().unwrap() { (message::STATUS, ..) => {} other => return other } };
    assert_eq!(app(&mut visitor), (message::APP, LINES.into(), b"RUN".to_vec()));
    visitor.send(message::APP, LINES.into(), b"live");
    for _ in 0..3 { let (ty, stream, piece) = app(&mut visitor); assert!((ty, stream) == (0, 1) && piece.len() > 30_000); }

    // The same link in another browser, and then in its own again.
    let (mut thief, invite, hint) = Visitor::new(&url);
    let entered = thief.enter(&invite, &hint, &Arc::new(DeviceKey::generate().unwrap()));
    assert!(!entered || thief.message().is_none(), "another browser gets nothing");
    let (mut again, invite, hint) = Visitor::new(&url);
    assert!(again.enter(&invite, &hint, &key) && again.message().is_some_and(|(ty, ..)| ty == message::STATUS));
    gone.recv_timeout(Duration::from_secs(10)).expect("its new connection ends the old one");

    // A new link ends the old, whoever holds it.
    rtc.new_link(Some(Ipv4Addr::LOCALHOST));
    while again.message().is_some() {}
    assert_ne!(until(&|phase| matches!(phase, LinkPhase::Waiting { .. })), Some(url));
    rtc.end_link();
    until(&|phase| *phase == LinkPhase::Off);
    let _ = fs::remove_dir_all(dir);
}
