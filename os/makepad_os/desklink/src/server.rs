//! One compositor reader publishes the newest snapshot. Each viewer keeps its own reference
//! picture, so a slow socket can coalesce compositor updates without losing a reference.
use crate::encoder::VideoEncoder;
use crate::fleet_auth::FleetServerAuth;
use crate::h264_ipcm::H264IpcmEncoder;
use crate::wire::{self, ClientMsg, Inbox, ScreenInfo, ServerMsg};
use makepad_os_net::tls13::TlsStream;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SILENT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy)]
pub struct FrameReady {
    pub seq: u64,
    pub built_ns: u64,
    pub cursor: (u16, u16, u8, bool),
}

pub trait DesktopBackend: Send + Sync + 'static {
    fn screen_size(&self) -> (u32, u32);
    fn wait_frame(&self, last_seq: u64, timeout_ms: u32, pixels: &mut Vec<u32>) -> Option<FrameReady>;
    fn inject_pointer(&self, x: u16, y: u16, mods: u8);
    fn inject_button(&self, down: bool, button: u8, mods: u8);
    fn inject_key(&self, down: bool, keycode: u32, mods: u8);
    fn inject_scroll(&self, dx: i32, dy: i32, mods: u8);
    fn clock_ns(&self) -> u64;
    fn wall_secs(&self) -> u64;
    fn random32(&self) -> [u8; 32];
    fn should_stop(&self) -> bool;
    /// Name reported in `ServerMsg::Welcome.server`.
    fn server_name(&self) -> &str {
        "makepados"
    }
    /// Creates a per-session video encoder (defaults to universal CPU `H264IpcmEncoder`;
    /// MakepadOS overrides this to select hardware NVENC when an NVIDIA GPU is active).
    fn create_encoder(&self, width: u32, height: u32) -> Result<Box<dyn VideoEncoder>, String> {
        Ok(Box::new(H264IpcmEncoder::new(width, height).map_err(str::to_string)?))
    }
    /// Called on authenticated client keepalives and encoded frames.
    fn on_session_active(&self) {}
}

struct HeldInput<'a> {
    backend: &'a dyn DesktopBackend,
    keys: Vec<u32>,
    buttons: u8,
}

impl<'a> HeldInput<'a> {
    fn new(backend: &'a dyn DesktopBackend) -> Self {
        Self { backend, keys: Vec::new(), buttons: 0 }
    }

    fn mods(&self) -> u8 {
        self.keys.iter().fold(0, |mods, k| {
            mods | match k {
                52 => wire::mods::CONTROL,
                53 => wire::mods::ALT,
                54 => wire::mods::SHIFT,
                55 => wire::mods::LOGO,
                _ => 0,
            }
        })
    }

    fn key(&mut self, down: bool, code: u32, supplied: u8) {
        if down {
            if !self.keys.contains(&code) {
                self.keys.push(code);
            }
        } else if let Some(i) = self.keys.iter().position(|k| *k == code) {
            self.keys.remove(i);
        } else {
            return;
        }
        self.backend.inject_key(down, code, supplied | self.mods());
    }

    fn button(&mut self, down: bool, button: u8) {
        if button >= 8 {
            return;
        }
        let bit = 1 << button;
        if down {
            self.buttons |= bit;
        } else if self.buttons & bit != 0 {
            self.buttons &= !bit;
        } else {
            return;
        }
        self.backend.inject_button(down, button, self.mods());
    }
}

impl Drop for HeldInput<'_> {
    fn drop(&mut self) {
        for b in 0..8 {
            self.button(false, b);
        }
        while let Some(code) = self.keys.pop() {
            self.backend.inject_key(false, code, self.mods());
        }
    }
}

struct Frame {
    ready: FrameReady,
    pixels: Vec<u32>,
}

#[derive(Default)]
struct Failures {
    attempts: Vec<Instant>,
    until: Option<Instant>,
}

pub struct DeskLinkServer {
    backend: Arc<dyn DesktopBackend>,
    auth: Mutex<FleetServerAuth>,
    failures: Mutex<BTreeMap<[u8; 4], Failures>>,
    latest: Mutex<Option<Arc<Frame>>>,
    viewing: std::sync::atomic::AtomicUsize,
}

struct Viewer<'a>(&'a std::sync::atomic::AtomicUsize);
impl Drop for Viewer<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

impl DeskLinkServer {
    pub fn new(backend: Arc<dyn DesktopBackend>, auth: FleetServerAuth) -> Self {
        Self { backend, auth: Mutex::new(auth), failures: Mutex::new(BTreeMap::new()), latest: Mutex::new(None), viewing: 0.into() }
    }

    /// Keep a full picture copy off the compositor's thread. Reuse an unobserved snapshot's
    /// storage on the following pass. No pixel work when the desktop has no viewers.
    fn frame_pump(&self) {
        let mut pixels = Vec::new();
        let mut last = 0;
        while !self.backend.should_stop() {
            if self.viewing.load(std::sync::atomic::Ordering::Acquire) == 0 {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            if let Some(ready) = self.backend.wait_frame(last, 50, &mut pixels) {
                last = ready.seq;
                let next = Arc::new(Frame { ready, pixels });
                let old = self.latest.lock().unwrap().replace(next);
                pixels = old.and_then(|frame| Arc::try_unwrap(frame).ok()).map(|f| f.pixels).unwrap_or_default();
            }
        }
    }

    fn allowed(&self, peer: [u8; 4]) -> bool {
        let now = Instant::now();
        let mut table = self.failures.lock().unwrap();
        table.retain(|_, entry| {
            entry.attempts.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
            entry.until.is_some_and(|t| t > now) || !entry.attempts.is_empty()
        });
        !table.get(&peer).and_then(|f| f.until).is_some_and(|t| t > now)
    }

    fn failed_auth(&self, peer: [u8; 4]) {
        let now = Instant::now();
        let mut table = self.failures.lock().unwrap();
        let entry = table.entry(peer).or_default();
        entry.attempts.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        entry.attempts.push(now);
        if entry.attempts.len() >= 5 {
            entry.until = Some(now + Duration::from_secs(900));
        }
    }

    pub fn serve(self) -> io::Result<()> {
        let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], wire::DEFAULT_PORT)))?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(self);
        let pump = shared.clone();
        let pump = thread::Builder::new().name("desklink-frames".into()).spawn(move || pump.frame_pump())?;
        let mut workers: Vec<([u8; 4], JoinHandle<()>)> = Vec::new();
        let mut id = 0u32;
        println!("[s2c] ready: desklink on 8790");
        let _ = io::stdout().flush();
        while !shared.backend.should_stop() {
            let mut i = 0;
            while i < workers.len() {
                if workers[i].1.is_finished() {
                    let _ = workers.swap_remove(i).1.join();
                } else {
                    i += 1;
                }
            }
            match listener.accept() {
                Ok((sock, SocketAddr::V4(addr))) => {
                    let ip = addr.ip();
                    let peer = ip.octets();
                    if !(ip.is_private() || ip.is_link_local() || ip.is_loopback())
                        || workers.len() >= 8
                        || workers.iter().filter(|w| w.0 == peer).count() >= 4
                        || !shared.allowed(peer)
                    {
                        continue;
                    }
                    id = id.wrapping_add(1);
                    let server = shared.clone();
                    match thread::Builder::new().name("desklink-session".into()).spawn(move || {
                        if let Err(e) = server.session(sock, peer, id) {
                            eprintln!("desklink: session {id} ended: {e}");
                        }
                    }) {
                        Ok(worker) => workers.push((peer, worker)),
                        Err(e) => eprintln!("desklink: starting session: {e}"),
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if e.kind() != io::ErrorKind::WouldBlock {
                        eprintln!("desklink: accept: {e}");
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        for (_, worker) in workers {
            let _ = worker.join();
        }
        pump.join().map_err(|_| io::Error::other("frame reader panicked"))
    }

    fn session(&self, sock: TcpStream, peer: [u8; 4], id: u32) -> io::Result<()> {
        sock.set_read_timeout(Some(SILENT))?;
        sock.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut random = [0; 96];
        for part in random.chunks_exact_mut(32) {
            part.copy_from_slice(&self.backend.random32());
        }
        let cfg = self.auth.lock().unwrap().tls_server_config();
        let mut tls = TlsStream::accept(sock, cfg, &random)?;
        tls.get_ref().set_write_timeout(Some(Duration::from_millis(5)))?;
        let mut inbox = Inbox::default();
        let mut buf = vec![0; 16 << 10];
        let hello_start = Instant::now();
        let (version, authorization, mut paused) = loop {
            if hello_start.elapsed() >= SILENT || self.backend.should_stop() {
                return Ok(());
            }
            if let Some((tag, body)) = inbox.next()? {
                if let ClientMsg::Hello { version, authorization, paused, .. } = ClientMsg::decode(tag, &body)? {
                    break (version, authorization, paused);
                }
                return Err(io::Error::other("Hello expected"));
            }
            let n = tls.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            inbox.feed(&buf[..n]);
        };
        let auth = self.auth.lock().unwrap().verify_hello_auth(&authorization, peer, self.backend.wall_secs());
        if let Err(reason) = auth {
            self.failed_auth(peer);
            return send(&mut tls, ServerMsg::Refused { reason });
        }
        if version != wire::VERSION {
            return send(&mut tls, ServerMsg::Refused { reason: "Desk Link version mismatch".into() });
        }
        println!("desklink: session {id} authenticated over {:?}", tls.conn().version());
        let (w, h) = self.backend.screen_size();
        let mut encoder = self.backend.create_encoder(w, h).map_err(io::Error::other)?;
        send(
            &mut tls,
            ServerMsg::Welcome {
                version,
                session: id,
                screens: vec![ScreenInfo { name: "Desktop".into(), x: 0, y: 0, width: w, height: h }],
                screen: 0,
                stream: [w, h],
                input: true,
                input_note: String::new(),
                server: self.backend.server_name().into(),
            },
        )?;
        send(
            &mut tls,
            ServerMsg::Rate {
                fps: 60,
                kbps: encoder.kbps(),
                limit: wire::limit::FIXED,
                full_chroma: false,
                codec: encoder.codec(),
                preset: wire::pref::SHARP,
                streams: 1,
                why: encoder.name().into(),
            },
        )?;
        let mut held = HeldInput::new(self.backend.as_ref());
        self.viewing.fetch_add(1, std::sync::atomic::Ordering::Release);
        let _viewer = Viewer(&self.viewing);
        let mut force = !paused;
        let mut seq = None;
        let mut cursor = None;
        let mut access_unit = Vec::new();
        let mut number = 0u32;
        let mut last_message = Instant::now();
        let mut read_timeout = Duration::ZERO;
        while !self.backend.should_stop() && last_message.elapsed() < SILENT {
            while let Some((tag, body)) = inbox.next()? {
                let message = ClientMsg::decode(tag, &body)?;
                last_message = Instant::now();
                match message {
                    ClientMsg::Pause => {
                        paused = true;
                        force = false;
                    }
                    ClientMsg::Resume => {
                        paused = false;
                        force = true;
                    }
                    ClientMsg::RequestKeyframe | ClientMsg::SelectScreen { index: 0 } => force = true,
                    ClientMsg::Ping { client_ns } => {
                        self.backend.on_session_active();
                        send(&mut tls, ServerMsg::Pong { client_ns, server_ns: self.backend.clock_ns() })?;
                    }
                    ClientMsg::Key { down, keycode, mods } => held.key(down, keycode, mods),
                    ClientMsg::Button { down, button } => held.button(down, button),
                    ClientMsg::Pointer { x, y } => self.backend.inject_pointer(x, y, held.mods()),
                    ClientMsg::Scroll { dx, dy } => self.backend.inject_scroll(dx, dy, held.mods()),
                    ClientMsg::A11yQuery { req, .. } => send(&mut tls, ServerMsg::A11yReply { req, text: "unavailable".into() })?,
                    ClientMsg::Hello { .. } => return Err(io::Error::other("duplicate Hello")),
                    _ => {}
                }
            }
            let frame = if force {
                // A still desktop may have no future commit. Take its current frame now.
                let mut pixels = Vec::new();
                self.backend.wait_frame(u64::MAX, 0, &mut pixels).map(|ready| Arc::new(Frame { ready, pixels }))
            } else {
                self.latest.lock().unwrap().clone().filter(|f| seq.is_none_or(|s| f.ready.seq > s))
            };
            if let Some(f) = frame {
                seq = Some(f.ready.seq);
                let (x, y, shape, visible) = f.ready.cursor;
                if cursor != Some(f.ready.cursor) {
                    send(&mut tls, ServerMsg::Cursor { x, y, shape, visible })?;
                    cursor = Some(f.ready.cursor);
                }
                if force || !paused && encoder.is_dirty(&f.pixels) {
                    let (key, _) = encoder.encode_frame(&f.pixels, force, &mut access_unit);
                    let encoded = self.backend.clock_ns();
                    self.backend.on_session_active();
                    wire::write_all(
                        &mut tls,
                        &wire::encode_video(
                            number,
                            key,
                            f.ready.built_ns,
                            encoded,
                            self.backend.clock_ns(),
                            (0, 1, 0, 0),
                            encoder.codec(),
                            &access_unit,
                        ),
                    )?;
                    number = number.wrapping_add(1);
                    force = false;
                }
            }
            let timeout = Duration::from_millis(if paused { 10 } else { 2 });
            if timeout != read_timeout {
                tls.get_ref().set_read_timeout(Some(timeout))?;
                read_timeout = timeout;
            }
            match tls.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => inbox.feed(&buf[..n]),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

fn send(w: &mut dyn Write, message: ServerMsg) -> io::Result<()> {
    wire::write_all(w, &message.encode())
}

#[cfg(test)]
#[test]
fn held_input_releases_on_disconnect() {
    #[derive(Default)]
    struct Desktop(Mutex<Vec<(char, bool, u32, u8)>>);
    impl DesktopBackend for Desktop {
        fn inject_key(&self, down: bool, code: u32, mods: u8) {
            self.0.lock().unwrap().push(('k', down, code, mods));
        }
        fn inject_button(&self, down: bool, button: u8, mods: u8) {
            self.0.lock().unwrap().push(('b', down, u32::from(button), mods));
        }
        fn inject_scroll(&self, _: i32, _: i32, _: u8) {}
        fn inject_pointer(&self, _: u16, _: u16, _: u8) {}
        fn screen_size(&self) -> (u32, u32) {
            (16, 16)
        }
        fn clock_ns(&self) -> u64 {
            0
        }
        fn wall_secs(&self) -> u64 {
            0
        }
        fn random32(&self) -> [u8; 32] {
            [0; 32]
        }
        fn should_stop(&self) -> bool {
            false
        }
        fn wait_frame(&self, _: u64, _: u32, _: &mut Vec<u32>) -> Option<FrameReady> {
            None
        }
    }
    let desktop = Desktop::default();
    {
        let mut held = HeldInput::new(&desktop);
        held.key(true, 54, 0);
        held.key(true, 53, 0);
        held.key(true, 16, 2);
        held.button(true, 0);
    }
    assert_eq!(
        *desktop.0.lock().unwrap(),
        [
            ('k', true, 54, 1),
            ('k', true, 53, 5),
            ('k', true, 16, 7),
            ('b', true, 0, 5),
            ('b', false, 0, 5),
            ('k', false, 16, 5),
            ('k', false, 53, 1),
            ('k', false, 54, 0)
        ]
    );
}
