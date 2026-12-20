//! One compositor reader publishes the newest snapshot. Each viewer keeps its own reference
//! picture, so a slow socket can coalesce compositor updates without losing a reference.
//!
//! Every thread sleeps until its event: the acceptor in `accept`, the frame reader in the
//! backend's `wait_frame` (on `Frames::changed` while no session watches), each session's
//! socket reader in its socket's `read`, and each session on its `Wake` (bytes from the viewer,
//! a newer frame, a pointer another session moved, the viewer's silence deadline).
use crate::encoder::{EncodeInput, HwPixelFormat, VideoEncoder};
use crate::fleet_auth::FleetServerAuth;
use crate::h264_ipcm::H264IpcmEncoder;
use crate::wire::{self, ClientMsg, Inbox, ScreenInfo, ServerMsg};
use makepad_os_net::tls13::TlsStream;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SILENT: Duration = Duration::from_secs(6);
/// `DesktopBackend::should_stop` notifies nobody: the frame reader, whose waits all end within
/// this, looks at it and wakes the other threads.
const STOP_CHECK: Duration = Duration::from_secs(1);
/// Ciphertext a session's socket reader holds for it at most; then it stops reading and TCP
/// holds the viewer back.
const INBOUND_LIMIT: usize = 256 << 10;
/// After a failed `accept` (the network going away), the next one waits this long.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
pub struct FrameReady {
    pub seq: u64,
    pub built_ns: u64,
    pub cursor: (u16, u16, u8, bool),
}

/// Where a composited frame lives when a hardware encoder can read it in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSurface {
    /// What the machine's encoder knows the surface by (a VRAM buffer handle, a DMA address).
    pub handle: u64,
    pub stride_bytes: u32,
    pub format: HwPixelFormat,
    /// The `seq` of the frame whose pixels the surface holds: this frame's, or an earlier one's
    /// when only the cursor moved since. A surface is dirty by this count, so a frame that only
    /// moves the cursor encodes nothing.
    pub pixels_seq: u64,
}

impl FrameSurface {
    pub fn input(self) -> EncodeInput<'static> {
        EncodeInput::ZeroCopySurface { handle: self.handle, stride_bytes: self.stride_bytes, format: self.format }
    }
}

pub trait DesktopBackend: Send + Sync + 'static {
    fn screen_size(&self) -> (u32, u32);
    /// The newest frame after `last_seq` (`u64::MAX`: the current frame, whatever its count),
    /// its pixels copied into `pixels`.
    fn wait_frame(&self, last_seq: u64, timeout_ms: u32, pixels: &mut Vec<u32>) -> Option<FrameReady>;
    /// `wait_frame` for a desktop whose frames a hardware encoder reads in place: such a
    /// desktop returns the frame's surface and copies no pixels. The surface holds the frame
    /// until the desktop's next one.
    fn wait_frame_surface(&self, last_seq: u64, timeout_ms: u32, pixels: &mut Vec<u32>) -> Option<(FrameReady, Option<FrameSurface>)> {
        self.wait_frame(last_seq, timeout_ms, pixels).map(|ready| (ready, None))
    }
    fn inject_pointer(&self, x: u16, y: u16, mods: u8);
    fn inject_button(&self, down: bool, button: u8, mods: u8);
    fn inject_key(&self, down: bool, keycode: u32, mods: u8);
    fn inject_scroll(&self, dx: i32, dy: i32, mods: u8);
    /// Software displays can move the pointer independently of a new scanout. A session reads
    /// it when it wakes; every session wakes when one injects a pointer move.
    fn live_cursor(&self) -> Option<(u16, u16, u8, bool)> { None }
    fn clock_ns(&self) -> u64;
    fn wall_secs(&self) -> u64;
    fn random32(&self) -> [u8; 32];
    fn should_stop(&self) -> bool;
    /// Name reported in `ServerMsg::Welcome.server`.
    fn server_name(&self) -> &str {
        "makepados"
    }
    /// Creates a per-session video encoder (defaults to universal CPU `H264IpcmEncoder`;
    /// MakepadOS overrides this to select the machine's hardware H.264 encoder).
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
    /// Empty when the frame came as a surface.
    pixels: Vec<u32>,
    surface: Option<FrameSurface>,
}

impl Frame {
    /// Encodes the frame for one viewer when it is forced or differs from the viewer's
    /// reference picture: in place when it is a surface and `encoder` reads surfaces, else
    /// from pixels (a surface frame's are read into `scratch`). Some(is_keyframe) when `out`
    /// holds an access unit to send.
    fn encode(&self, backend: &dyn DesktopBackend, encoder: &mut dyn VideoEncoder, force: bool, paused: bool, scratch: &mut Vec<u32>, out: &mut Vec<u8>) -> Option<bool> {
        if let Some(surface) = self.surface.filter(|_| encoder.supports_zero_copy_surface()) {
            let input = surface.input();
            if !force && (paused || !encoder.is_input_dirty(input, surface.pixels_seq)) {
                return None;
            }
            if let Some((key, _)) = encoder.encode_input(input, surface.pixels_seq, force, out) {
                return Some(key);
            }
        }
        let pixels = if self.surface.is_some() {
            backend.wait_frame(u64::MAX, 0, scratch)?;
            &scratch[..]
        } else {
            &self.pixels[..]
        };
        if !force && (paused || !encoder.is_dirty(pixels)) {
            return None;
        }
        Some(encoder.encode_frame(pixels, force, out).0)
    }
}

/// What wakes a session thread. Whoever has news sets it under `state`, then notifies `ready`.
#[derive(Default)]
struct Wake {
    state: Mutex<Waiting>,
    ready: Condvar,
    /// The socket reader waits here while `inbound` is full.
    room: Condvar,
}

#[derive(Default)]
struct Waiting {
    /// Ciphertext the socket reader took and the session has not.
    inbound: Vec<u8>,
    /// How the socket reader ended: `Some(Ok(()))` at the viewer's end of stream.
    ended: Option<io::Result<()>>,
    /// A frame newer than the session's last came while it watched.
    frame: bool,
    /// A session moved the pointer (`DesktopBackend::live_cursor`).
    cursor: bool,
    /// The session is over: the socket reader stops.
    closed: bool,
}

impl Wake {
    fn poke(&self, news: impl FnOnce(&mut Waiting)) {
        news(&mut self.state.lock().unwrap());
        self.ready.notify_one();
    }

    /// What the socket reader took, as much as fits in `out`; `WouldBlock` when it took
    /// nothing yet, and after its end what ended it (0: the viewer's end of stream).
    fn take(&self, out: &mut [u8]) -> io::Result<usize> {
        let mut state = self.state.lock().unwrap();
        if state.inbound.is_empty() {
            return match &state.ended {
                None => Err(io::ErrorKind::WouldBlock.into()),
                Some(Ok(())) => Ok(0),
                Some(Err(e)) => Err(io::Error::new(e.kind(), e.to_string())),
            };
        }
        let n = out.len().min(state.inbound.len());
        out[..n].copy_from_slice(&state.inbound[..n]);
        state.inbound.drain(..n);
        drop(state);
        self.room.notify_one();
        Ok(n)
    }

    /// Sleeps until the session has work: bytes from the viewer (or its end), a newer frame
    /// while it `watching`, a moved pointer, the server stopping, or `deadline`.
    fn wait(&self, backend: &dyn DesktopBackend, watching: bool, deadline: Instant) {
        let state = self.state.lock().unwrap();
        let idle = |s: &mut Waiting| s.inbound.is_empty() && s.ended.is_none() && !s.cursor && !(watching && s.frame) && !backend.should_stop();
        let (mut state, _) = self.ready.wait_timeout_while(state, deadline.saturating_duration_since(Instant::now()), idle).unwrap();
        state.frame = false;
        state.cursor = false;
    }
}

/// A session's socket reader: hands the session what arrives, and holds off while
/// `INBOUND_LIMIT` bytes wait untaken.
fn read_socket(mut socket: impl Read, wake: &Wake) {
    let mut buf = vec![0; 16 << 10];
    loop {
        {
            let state = wake.state.lock().unwrap();
            if wake.room.wait_while(state, |s| s.inbound.len() >= INBOUND_LIMIT && !s.closed).unwrap().closed {
                return;
            }
        }
        let got = socket.read(&mut buf);
        let mut state = wake.state.lock().unwrap();
        match got {
            Ok(0) => state.ended = Some(Ok(())),
            Ok(n) => state.inbound.extend_from_slice(&buf[..n]),
            // The socket's read timeout: the session judges the viewer's silence by its messages.
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => continue,
            Err(e) => state.ended = Some(Err(e)),
        }
        let ended = state.ended.is_some();
        drop(state);
        wake.ready.notify_one();
        if ended {
            return;
        }
    }
}

/// A session's TCP connection under its TLS stream. Reads block on the socket until `split`
/// is set; from then on a socket reader thread takes what arrives, and reads here never block
/// (`Wake::take`): the session thread waits for input and frames alike on its `Wake`.
struct Link {
    tcp: TcpStream,
    split: Option<Arc<Wake>>,
}

impl Read for Link {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match &self.split {
            Some(wake) => wake.take(out),
            None => self.tcp.read(out),
        }
    }
}

impl Write for Link {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.tcp.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// A session's socket reader thread: dropping this ends the thread and waits for it.
struct SocketReader {
    tcp: TcpStream,
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl SocketReader {
    /// Moves `tls`'s socket reads to a thread of their own (`read_socket`).
    fn split(tls: &mut TlsStream<Link>, wake: &Arc<Wake>) -> io::Result<Self> {
        let tcp = tls.get_ref().tcp.try_clone()?;
        let (socket, reading) = (tcp.try_clone()?, wake.clone());
        let thread = thread::Builder::new().name("desklink-socket".into()).spawn(move || read_socket(socket, &reading))?;
        tls.get_mut().split = Some(wake.clone());
        Ok(Self { tcp, wake: wake.clone(), thread: Some(thread) })
    }
}

impl Drop for SocketReader {
    fn drop(&mut self) {
        self.wake.state.lock().unwrap().closed = true;
        self.wake.room.notify_one();
        // Ends a read blocked on the socket.
        let _ = self.tcp.shutdown(Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One viewer's pictures: its encoder, and what it was sent last.
struct Stream {
    encoder: Box<dyn VideoEncoder>,
    /// The encoder the last `Rate` named: name, codec, kbps.
    told: (String, u8, u32),
    /// The newest compositor frame looked at.
    seq: Option<u64>,
    cursor: Option<(u16, u16, u8, bool)>,
    /// The next frame goes out as a key frame, changed or not.
    force: bool,
    paused: bool,
    number: u32,
    access_unit: Vec<u8>,
    scratch: Vec<u32>,
}

impl Stream {
    fn new(encoder: Box<dyn VideoEncoder>, paused: bool) -> Self {
        Self { encoder, told: (String::new(), 0, 0), seq: None, cursor: None, force: !paused, paused, number: 0, access_unit: Vec::new(), scratch: Vec::new() }
    }

    fn pause(&mut self, paused: bool) {
        self.paused = paused;
        self.force = !paused;
    }

    /// The `Rate` that names the encoder in use, which it remembers as told.
    fn rate(&mut self) -> ServerMsg {
        self.told = (self.encoder.name().into(), self.encoder.codec(), self.encoder.kbps());
        ServerMsg::Rate {
            fps: 60,
            kbps: self.told.2,
            limit: wire::limit::FIXED,
            full_chroma: false,
            codec: self.told.1,
            preset: wire::pref::SHARP,
            streams: 1,
            why: self.told.0.clone(),
        }
    }

    /// Sends the cursor when it moved, and `frame` when it is forced or differs from the
    /// viewer's reference picture, after a fresh `Rate` when the encoder in use changed with it.
    fn send(&mut self, backend: &dyn DesktopBackend, frame: Option<Arc<Frame>>, w: &mut dyn Write) -> io::Result<()> {
        let current = backend.live_cursor().or_else(|| frame.as_ref().map(|f| f.ready.cursor));
        if let Some((x, y, shape, visible)) = current.filter(|_| self.cursor != current) {
            send(w, ServerMsg::Cursor { x, y, shape, visible })?;
            self.cursor = current;
        }
        let Some(f) = frame else { return Ok(()) };
        self.seq = Some(f.ready.seq);
        let Some(key) = f.encode(backend, self.encoder.as_mut(), self.force, self.paused, &mut self.scratch, &mut self.access_unit) else {
            return Ok(());
        };
        let encoded = backend.clock_ns();
        backend.on_session_active();
        if (self.encoder.name(), self.encoder.codec(), self.encoder.kbps()) != (self.told.0.as_str(), self.told.1, self.told.2) {
            let rate = self.rate();
            send(w, rate)?;
        }
        wire::write_all(
            w,
            &wire::encode_video(self.number, key, f.ready.built_ns, encoded, backend.clock_ns(), (0, 1, 0, 0), self.encoder.codec(), &self.access_unit),
        )?;
        self.number = self.number.wrapping_add(1);
        self.force = false;
        Ok(())
    }
}

#[derive(Default)]
struct Hub {
    latest: Option<Arc<Frame>>,
    /// Every authenticated session, and whether it watches (is not paused).
    sessions: Vec<(Arc<Wake>, bool)>,
}

/// The newest snapshot and the sessions it wakes.
#[derive(Default)]
struct Frames {
    hub: Mutex<Hub>,
    /// The frame reader waits here while no session watches.
    changed: Condvar,
}

impl Frames {
    /// Keep a full picture copy off the compositor's thread. Reuse an unobserved snapshot's
    /// storage on the following pass. No pixel work, and no wakeup but `STOP_CHECK`'s, while
    /// no session watches. Once `backend` stops, wakes the other threads (`port`: the
    /// acceptor's).
    fn pump(&self, backend: &dyn DesktopBackend, port: Option<u16>) {
        let mut pixels = Vec::new();
        let mut last = 0;
        loop {
            // Under the hub's lock: a session that comes, goes or changes after this wakes the wait.
            let hub = self.hub.lock().unwrap();
            if backend.should_stop() {
                break;
            }
            if !hub.sessions.iter().any(|s| s.1) {
                drop(self.changed.wait_timeout(hub, STOP_CHECK).unwrap());
                continue;
            }
            drop(hub);
            if let Some((ready, surface)) = backend.wait_frame_surface(last, STOP_CHECK.as_millis() as u32, &mut pixels) {
                last = ready.seq;
                let old = self.publish(Arc::new(Frame { ready, pixels, surface }));
                pixels = old.and_then(|frame| Arc::try_unwrap(frame).ok()).map(|f| f.pixels).unwrap_or_default();
            }
        }
        for (wake, _) in &self.hub.lock().unwrap().sessions {
            wake.poke(|_| {});
        }
        // std can neither time out nor cancel the acceptor's `accept`: a connection ends it.
        if let Some(port) = port {
            if let Err(e) = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(1)) {
                eprintln!("desklink: waking the acceptor to stop: {e}");
            }
        }
    }

    /// Makes `frame` the newest and wakes the sessions that watch. The frame it replaces.
    fn publish(&self, frame: Arc<Frame>) -> Option<Arc<Frame>> {
        let mut hub = self.hub.lock().unwrap();
        let old = hub.latest.replace(frame);
        for (wake, _) in hub.sessions.iter().filter(|s| s.1) {
            wake.poke(|w| w.frame = true);
        }
        old
    }

    fn latest_after(&self, seq: Option<u64>) -> Option<Arc<Frame>> {
        self.hub.lock().unwrap().latest.clone().filter(|f| seq.is_none_or(|s| f.ready.seq > s))
    }

    fn join(&self, wake: &Arc<Wake>, watching: bool) -> Member<'_> {
        self.hub.lock().unwrap().sessions.push((wake.clone(), watching));
        self.changed.notify_one();
        Member { frames: self, wake: wake.clone() }
    }
}

/// A session's place among the frames' sessions; it leaves on drop.
struct Member<'a> {
    frames: &'a Frames,
    wake: Arc<Wake>,
}

impl Member<'_> {
    /// Starts or stops waking the session for new frames, and the frame reader with it.
    fn watch(&self, on: bool) {
        for session in self.frames.hub.lock().unwrap().sessions.iter_mut().filter(|s| Arc::ptr_eq(&s.0, &self.wake)) {
            session.1 = on;
        }
        self.frames.changed.notify_one();
    }

    /// Wakes the other sessions to show the pointer this one moved.
    fn moved_pointer(&self) {
        for (wake, _) in self.frames.hub.lock().unwrap().sessions.iter().filter(|s| !Arc::ptr_eq(&s.0, &self.wake)) {
            wake.poke(|w| w.cursor = true);
        }
    }
}

impl Drop for Member<'_> {
    fn drop(&mut self) {
        self.frames.hub.lock().unwrap().sessions.retain(|s| !Arc::ptr_eq(&s.0, &self.wake));
        self.frames.changed.notify_one();
    }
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
    frames: Frames,
}

impl DeskLinkServer {
    pub fn new(backend: Arc<dyn DesktopBackend>, auth: FleetServerAuth) -> Self {
        Self { backend, auth: Mutex::new(auth), failures: Mutex::new(BTreeMap::new()), frames: Frames::default() }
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
        let port = listener.local_addr()?.port();
        let shared = Arc::new(self);
        let pump = shared.clone();
        let pump = thread::Builder::new().name("desklink-frames".into()).spawn(move || pump.frames.pump(pump.backend.as_ref(), Some(port)))?;
        let mut workers: Vec<([u8; 4], JoinHandle<()>)> = Vec::new();
        let mut id = 0u32;
        let mut failing = false;
        println!("[s2c] ready: desklink on 8790");
        let _ = io::stdout().flush();
        while !shared.backend.should_stop() {
            let accepted = listener.accept();
            if shared.backend.should_stop() {
                break;
            }
            let mut i = 0;
            while i < workers.len() {
                if workers[i].1.is_finished() {
                    let _ = workers.swap_remove(i).1.join();
                } else {
                    i += 1;
                }
            }
            match accepted {
                Ok((sock, SocketAddr::V4(addr))) => {
                    failing = false;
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
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    if !failing {
                        eprintln!("desklink: accept: {e}");
                    }
                    failing = true;
                    thread::sleep(ACCEPT_RETRY);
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
        let mut tls = TlsStream::accept(Link { tcp: sock, split: None }, cfg, &random)?;
        tls.get_ref().tcp.set_write_timeout(Some(Duration::from_millis(5)))?;
        let mut inbox = Inbox::default();
        let mut buf = vec![0; 16 << 10];
        let hello_start = Instant::now();
        let (version, authorization, paused) = loop {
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
        let mut stream = Stream::new(self.backend.create_encoder(w, h).map_err(io::Error::other)?, paused);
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
        let rate = stream.rate();
        send(&mut tls, rate)?;
        let mut held = HeldInput::new(self.backend.as_ref());
        let wake = Arc::new(Wake::default());
        let member = self.frames.join(&wake, !paused);
        let _reader = SocketReader::split(&mut tls, &wake)?;
        let mut last_message = Instant::now();
        loop {
            loop {
                match tls.read(&mut buf) {
                    Ok(0) => return Ok(()),
                    Ok(n) => inbox.feed(&buf[..n]),
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => break,
                    Err(e) => return Err(e),
                }
            }
            while let Some((tag, body)) = inbox.next()? {
                let message = ClientMsg::decode(tag, &body)?;
                last_message = Instant::now();
                match message {
                    ClientMsg::Pause => {
                        stream.pause(true);
                        member.watch(false);
                    }
                    ClientMsg::Resume => {
                        stream.pause(false);
                        member.watch(true);
                    }
                    ClientMsg::RequestKeyframe | ClientMsg::SelectScreen { index: 0 } => stream.force = true,
                    ClientMsg::Ping { client_ns } => {
                        self.backend.on_session_active();
                        send(&mut tls, ServerMsg::Pong { client_ns, server_ns: self.backend.clock_ns() })?;
                    }
                    ClientMsg::Key { down, keycode, mods } => held.key(down, keycode, mods),
                    ClientMsg::Button { down, button } => held.button(down, button),
                    ClientMsg::Pointer { x, y } => {
                        self.backend.inject_pointer(x, y, held.mods());
                        if self.backend.live_cursor().is_some() {
                            member.moved_pointer();
                        }
                    }
                    ClientMsg::Scroll { dx, dy } => self.backend.inject_scroll(dx, dy, held.mods()),
                    ClientMsg::A11yQuery { req, .. } => send(&mut tls, ServerMsg::A11yReply { req, text: "unavailable".into() })?,
                    ClientMsg::Hello { .. } => return Err(io::Error::other("duplicate Hello")),
                    _ => {}
                }
            }
            if self.backend.should_stop() || last_message.elapsed() >= SILENT {
                return Ok(());
            }
            let frame = if stream.force {
                // A still desktop may have no future commit. Take its current frame now.
                let mut pixels = Vec::new();
                self.backend.wait_frame_surface(u64::MAX, 0, &mut pixels).map(|(ready, surface)| Arc::new(Frame { ready, pixels, surface }))
            } else {
                self.frames.latest_after(stream.seq)
            };
            stream.send(self.backend.as_ref(), frame, &mut tls)?;
            wake.wait(self.backend.as_ref(), !stream.paused, last_message + SILENT);
        }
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

#[cfg(test)]
#[test]
fn surface_frames_encode_in_place_until_the_hardware_fails() {
    use crate::encoder::{HwH264Encoder, HwH264SubmitBackend};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Desktop(AtomicUsize);
    impl DesktopBackend for Desktop {
        fn inject_key(&self, _: bool, _: u32, _: u8) {}
        fn inject_button(&self, _: bool, _: u8, _: u8) {}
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
        fn wait_frame(&self, _: u64, _: u32, pixels: &mut Vec<u32>) -> Option<FrameReady> {
            self.0.fetch_add(1, Ordering::Relaxed);
            pixels.clear();
            pixels.resize(16 * 16, 0x0022_CC88);
            Some(FrameReady { seq: 0, built_ns: 0, cursor: (0, 0, 0, false) })
        }
    }

    /// Encodes surfaces only, two of them.
    struct Vepu(u32);
    impl HwH264SubmitBackend for Vepu {
        fn name(&self) -> &str {
            "RK3399 VEPU H.264"
        }
        fn kbps(&self) -> u32 {
            8_000
        }
        fn supports_zero_copy_surface(&self) -> bool {
            true
        }
        fn encode_frame(&mut self, input: EncodeInput<'_>, _: u32, _: u32, key: bool, out: &mut Vec<u8>) -> Result<(bool, usize), String> {
            assert!(matches!(input, EncodeInput::ZeroCopySurface { handle: 0x7C00_0000, stride_bytes: 64, format: HwPixelFormat::Rgbx8888 }));
            self.0 += 1;
            if self.0 > 2 {
                return Err("simulated hardware fault".into());
            }
            out.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }]);
            Ok((key, out.len()))
        }
    }

    let desktop = Desktop::default();
    let mut encoder = HwH264Encoder::new(16, 16, Vepu(0)).unwrap();
    let surface = |pixels_seq| Some(FrameSurface { handle: 0x7C00_0000, stride_bytes: 64, format: HwPixelFormat::Rgbx8888, pixels_seq });
    let frame = |seq| Frame { ready: FrameReady { seq, built_ns: 0, cursor: (0, 0, 0, false) }, pixels: Vec::new(), surface: surface(seq) };
    let (mut scratch, mut au) = (Vec::new(), Vec::new());
    let mut encode = |seq, force, paused, au: &mut Vec<u8>| frame(seq).encode(&desktop, &mut encoder, force, paused, &mut scratch, au);

    assert_eq!(encode(1, false, false, &mut au), Some(true));
    // The same compositor frame again, and a new one while paused: nothing to send.
    assert_eq!(encode(1, false, false, &mut au), None);
    assert_eq!(encode(2, false, true, &mut au), None);
    assert_eq!(encode(2, false, false, &mut au), Some(false));
    assert_eq!(au, [0, 0, 0, 1, 0x41]);
    assert_eq!(desktop.0.load(Ordering::Relaxed), 0);

    // The hardware fails on the third surface: that frame's pixels leave as an I_PCM keyframe,
    // and an unchanged desktop is clean again by its pixels.
    assert_eq!(encode(3, false, false, &mut au), Some(true));
    assert!(au.starts_with(&[0, 0, 0, 1, 0x67]));
    assert_eq!(desktop.0.load(Ordering::Relaxed), 1);
    assert_eq!(encode(4, false, false, &mut au), None);
    assert_eq!(encode(4, true, false, &mut au), Some(true));
    assert_eq!(desktop.0.load(Ordering::Relaxed), 3);
}

/// A 16x16 desktop for the tests below that shows the frames posted to it, one colour each.
#[cfg(test)]
#[derive(Default)]
struct Posted {
    shown: Mutex<Shown>,
    changed: Condvar,
    stop: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
#[derive(Default)]
struct Shown {
    /// The newest frame's seq (0: none yet) and colour.
    seq: u64,
    colour: u32,
    /// `wait_frame` calls begun, and frames they read.
    waits: usize,
    reads: usize,
}

#[cfg(test)]
impl Posted {
    fn post(&self, seq: u64, colour: u32) {
        let mut shown = self.shown.lock().unwrap();
        (shown.seq, shown.colour) = (seq, colour);
        self.changed.notify_all();
    }

    fn stop(&self) {
        let _shown = self.shown.lock().unwrap();
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.changed.notify_all();
    }

    fn wait_until(&self, done: impl Fn(&Shown) -> bool) {
        drop(self.changed.wait_while(self.shown.lock().unwrap(), |s| !done(s)).unwrap());
    }
}

#[cfg(test)]
impl DesktopBackend for Posted {
    fn screen_size(&self) -> (u32, u32) {
        (16, 16)
    }
    /// Waits for a frame newer than `last`, or the stop, and never times out: a timeout would
    /// let the reader look at the sessions again at a moment the test cannot see. A zero
    /// timeout only looks.
    fn wait_frame(&self, last: u64, timeout_ms: u32, pixels: &mut Vec<u32>) -> Option<FrameReady> {
        let mut shown = self.shown.lock().unwrap();
        shown.waits += 1;
        self.changed.notify_all();
        let nothing_new = |s: &mut Shown| (s.seq == 0 || s.seq == last) && timeout_ms > 0 && !self.should_stop();
        let mut shown = self.changed.wait_while(shown, nothing_new).unwrap();
        if shown.seq == 0 || shown.seq == last {
            return None;
        }
        shown.reads += 1;
        pixels.clear();
        pixels.resize(16 * 16, shown.colour);
        Some(FrameReady { seq: shown.seq, built_ns: 0, cursor: (0, 0, 0, false) })
    }
    fn inject_pointer(&self, _: u16, _: u16, _: u8) {}
    fn inject_button(&self, _: bool, _: u8, _: u8) {}
    fn inject_key(&self, _: bool, _: u32, _: u8) {}
    fn inject_scroll(&self, _: i32, _: i32, _: u8) {}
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
        self.stop.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The messages written to `out` since the last call.
#[cfg(test)]
fn messages(out: &mut Vec<u8>) -> Vec<ServerMsg> {
    let mut inbox = Inbox::default();
    inbox.feed(out);
    out.clear();
    let mut sent = Vec::new();
    while let Some((tag, body)) = inbox.next().unwrap() {
        sent.push(ServerMsg::decode(tag, &body).unwrap());
    }
    sent
}

#[cfg(test)]
#[test]
fn frame_reader_sleeps_until_a_session_watches() {
    let desktop = Arc::new(Posted::default());
    let frames = Arc::new(Frames::default());
    let (paused, watcher) = (Arc::new(Wake::default()), Arc::new(Wake::default()));
    let away = frames.join(&paused, false);
    desktop.post(1, 0x10);
    let pump = {
        let (frames, desktop) = (frames.clone(), desktop.clone());
        thread::spawn(move || frames.pump(desktop.as_ref(), None))
    };
    // A paused session does not start the reader; one that watches wakes it, and the frame it
    // reads wakes that session at once (a reader that read without a watcher would hold
    // frame 1 already, and wake nobody).
    let member = frames.join(&watcher, true);
    let far = Instant::now() + Duration::from_secs(10);
    watcher.wait(desktop.as_ref(), true, far);
    assert!(Instant::now() < far);
    assert_eq!(frames.latest_after(None).map(|f| f.ready.seq), Some(1));
    assert!(!paused.state.lock().unwrap().frame);

    // Paused while the reader waits for frame 2: that one it reads, and it is not sent.
    desktop.wait_until(|s| s.waits >= 2);
    member.watch(false);
    desktop.post(2, 0x20);
    desktop.wait_until(|s| s.reads >= 2);
    // Then it reads no more: not frame 3.
    desktop.post(3, 0x30);
    desktop.stop();
    // A session leaving wakes it to look at `should_stop`.
    drop(away);
    pump.join().unwrap();
    assert_eq!(desktop.shown.lock().unwrap().reads, 2);
    assert_eq!(frames.latest_after(None).map(|f| f.ready.seq), Some(2));
    assert!(!watcher.state.lock().unwrap().frame);
    drop(member);
}

#[cfg(test)]
#[test]
fn socket_reader_hands_bytes_over_bounded_then_its_end() {
    let desktop = Posted::default();
    let wake = Arc::new(Wake::default());
    let sent: Vec<u8> = (0..INBOUND_LIMIT * 3 + 5).map(|i| (i * 7) as u8).collect();
    let reader = {
        let (wake, sent) = (wake.clone(), sent.clone());
        thread::spawn(move || read_socket(&sent[..], &wake))
    };
    let (mut got, mut buf) = (Vec::new(), [0; 5000]);
    let far = Instant::now() + Duration::from_secs(10);
    loop {
        // The session sleeps until bytes or their end come; the reader holds at most one read
        // more than `INBOUND_LIMIT` and waits for room.
        wake.wait(&desktop, false, far);
        assert!(Instant::now() < far);
        assert!(wake.state.lock().unwrap().inbound.len() < INBOUND_LIMIT + (16 << 10));
        match wake.take(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) => panic!("{e}"),
        }
    }
    reader.join().unwrap();
    assert!(got == sent);
    assert_eq!(wake.take(&mut buf).unwrap(), 0);
}

#[cfg(test)]
#[test]
fn cursor_only_frames_send_the_cursor_and_no_video() {
    use crate::encoder::{HwH264Encoder, HwH264SubmitBackend};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Encodes surfaces only, and counts them.
    struct Vepu(Arc<AtomicUsize>);
    impl HwH264SubmitBackend for Vepu {
        fn name(&self) -> &str {
            "RK3399 VEPU H.264"
        }
        fn kbps(&self) -> u32 {
            8_000
        }
        fn supports_zero_copy_surface(&self) -> bool {
            true
        }
        fn encode_frame(&mut self, input: EncodeInput<'_>, _: u32, _: u32, key: bool, out: &mut Vec<u8>) -> Result<(bool, usize), String> {
            assert!(matches!(input, EncodeInput::ZeroCopySurface { .. }));
            self.0.fetch_add(1, Ordering::Relaxed);
            out.extend_from_slice(&[0, 0, 0, 1, if key { 0x65 } else { 0x41 }]);
            Ok((key, out.len()))
        }
    }

    let desktop = Posted::default();
    let at = |x| (x, 300, 1, true);
    let pixels = |seq, x| Some(Arc::new(Frame { ready: FrameReady { seq, built_ns: 0, cursor: at(x) }, pixels: vec![0x0022_CC88; 16 * 16], surface: None }));
    let mut out = Vec::new();
    let mut stream = Stream::new(Box::new(H264IpcmEncoder::new(16, 16).unwrap()), false);
    let _ = stream.rate();
    stream.send(&desktop, pixels(1, 100), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..], [ServerMsg::Cursor { x: 100, .. }, ServerMsg::Video { key: true, .. }]));
    // A newer frame with the same pixels and the pointer moved: the cursor alone.
    stream.send(&desktop, pixels(2, 140), &mut out).unwrap();
    assert_eq!(messages(&mut out), [ServerMsg::Cursor { x: 140, y: 300, shape: 1, visible: true }]);
    stream.send(&desktop, pixels(3, 140), &mut out).unwrap();
    assert!(out.is_empty());

    // A surface is dirty by the frame whose pixels it holds: no encode, and no pixel read.
    let encodes = Arc::new(AtomicUsize::new(0));
    let surface = |seq, pixels_seq, x| {
        let surface = Some(FrameSurface { handle: 0x7C00_0000, stride_bytes: 64, format: HwPixelFormat::Rgbx8888, pixels_seq });
        Some(Arc::new(Frame { ready: FrameReady { seq, built_ns: 0, cursor: at(x) }, pixels: Vec::new(), surface }))
    };
    let mut stream = Stream::new(Box::new(HwH264Encoder::new(16, 16, Vepu(encodes.clone())).unwrap()), false);
    let _ = stream.rate();
    stream.send(&desktop, surface(1, 1, 100), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..], [ServerMsg::Cursor { x: 100, .. }, ServerMsg::Video { key: true, .. }]));
    stream.send(&desktop, surface(2, 1, 140), &mut out).unwrap();
    assert_eq!(messages(&mut out), [ServerMsg::Cursor { x: 140, y: 300, shape: 1, visible: true }]);
    stream.send(&desktop, surface(3, 3, 140), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..], [ServerMsg::Video { key: false, data, .. }] if data[..] == [0, 0, 0, 1, 0x41]));
    assert_eq!(encodes.load(Ordering::Relaxed), 2);
    assert_eq!(desktop.shown.lock().unwrap().reads, 0);
}

#[cfg(test)]
#[test]
fn stream_tells_the_viewer_when_its_encoder_changes() {
    use crate::encoder::{HwH264Encoder, HwH264SubmitBackend};

    /// H.265 hardware whose second submission fails.
    struct Hevc(u32);
    impl HwH264SubmitBackend for Hevc {
        fn name(&self) -> &str {
            "NVIDIA NVENC H.265"
        }
        fn codec(&self) -> u8 {
            wire::pref::HEVC
        }
        fn kbps(&self) -> u32 {
            20_000
        }
        fn encode_frame(&mut self, _: EncodeInput<'_>, _: u32, _: u32, key: bool, out: &mut Vec<u8>) -> Result<(bool, usize), String> {
            self.0 += 1;
            if self.0 == 2 {
                return Err("simulated hardware fault".into());
            }
            out.extend_from_slice(&[0, 0, 0, 1, if key { 0x40 } else { 0x02 }]);
            Ok((key, out.len()))
        }
    }

    let desktop = Posted::default();
    let frame = |seq, colour| Some(Arc::new(Frame { ready: FrameReady { seq, built_ns: 0, cursor: (0, 0, 0, false) }, pixels: vec![colour; 16 * 16], surface: None }));
    let mut out = Vec::new();
    let mut stream = Stream::new(Box::new(HwH264Encoder::new(16, 16, Hevc(0)).unwrap()), false);
    assert!(matches!(stream.rate(), ServerMsg::Rate { kbps: 20_000, codec: wire::pref::HEVC, .. }));
    stream.send(&desktop, frame(1, 0x11), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..], [ServerMsg::Cursor { .. }, ServerMsg::Video { frame: 0, key: true, codec: wire::pref::HEVC, .. }]));
    // The hardware fails: the viewer hears of I_PCM before its key frame...
    stream.send(&desktop, frame(2, 0x22), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..],
        [ServerMsg::Rate { kbps: 0, codec: wire::pref::H264, why, .. }, ServerMsg::Video { frame: 1, key: true, codec: wire::pref::H264, .. }] if why == "H.264 I_PCM"));
    // ...and of the hardware again before its IDR.
    stream.send(&desktop, frame(3, 0x33), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..],
        [ServerMsg::Rate { kbps: 20_000, codec: wire::pref::HEVC, why, .. }, ServerMsg::Video { frame: 2, key: true, codec: wire::pref::HEVC, .. }] if why == "NVIDIA NVENC H.265"));
    stream.send(&desktop, frame(4, 0x44), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..], [ServerMsg::Video { key: false, codec: wire::pref::HEVC, .. }]));
    // A keyframe request (after a lost packet) makes a key frame of an unchanged picture.
    stream.force = true;
    stream.send(&desktop, frame(5, 0x44), &mut out).unwrap();
    assert!(matches!(&messages(&mut out)[..], [ServerMsg::Video { key: true, codec: wire::pref::HEVC, .. }]));
    stream.send(&desktop, frame(6, 0x44), &mut out).unwrap();
    assert!(out.is_empty());
}
