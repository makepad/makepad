//! The host end of the protocol: one [`HostSession`] per running guest.
//!
//! The session owns the transport. Toward the guest it sends the commands
//! the UI gives (spawn, input, resize, signal). From the guest it takes PTY
//! output, exit reports and surfaces for the UI, and `ProxyConnect` streams,
//! each of which it hands to the [`EgressProxy`] and then pumps.
//!
//! The guest is untrusted. Every frame it sends is decoded by the protocol
//! crate's bounded decoder; surfaces are checked before use; proxied streams
//! are capped; nothing the guest sends can make the host wait forever while
//! holding a lock or grow a queue without bound.
//!
//! Threading: the UI thread calls only the non-blocking methods. They put
//! frames on a bounded queue and report [`SendError::Full`] instead of
//! waiting; the caller keeps what was refused and retries on a later frame.
//! Events come back through [`HostSession::try_event`] (and the session's own
//! through [`HostSession::try_session_event`]), after the `wake` callback
//! given to [`HostSession::start`] was called.
//!
//! The resume gate (Plan §4.2), for a clone of a soft VM template
//! ([`HostSession::start_with_resume_gate`]): every queued
//! [`HostSession::send_resume_seed`] closes it until the guest's `ResumeAck`
//! for that generation, on the control stream, reports a seeded RNG. Until
//! then no mount, agent or input goes out ([`SendError::Full`]; see
//! [`HostSession::awaiting_resume`]; the gate is checked and the command
//! queued under one lock, so none slips in behind a seed), the guest's
//! `ProxyConnect` is refused and its `AccelOpen` answered with a fallback.
//!
//! Accelerated tool runs: an `AccelOpen` on a stream id from
//! [`STREAM_ACCEL_BASE`] up (proxied connections stay below it) goes to the
//! [`AccelHandler`], which answers through the run's own [`AccelSink`]; with
//! no handler the guest runs the real tool. A run's queued output is purged
//! when the guest cancels it, so a later run on its id never sees it. The
//! reader thread never waits to answer the guest (fallbacks, refusals): past
//! a full command queue its answers take room kept for them, and a guest
//! that leaves even that unread is not reading at all: the session closes.
//!
//! Non-PTY execs, on stream ids from `STREAM_EXEC_BASE` up, are
//! [`crate::exec_client`]'s: their own methods and events on this session.

use crate::exec_client::{on_guest_frame, ExecTable};
use crate::proxy::EgressProxy;
use makepad_agent_vm_proto::io::read_frame;
use makepad_agent_vm_proto::{
    check_surface, encode_frame, AccelEventKind, FrameDecoder, Message, MAX_DATA_CHUNK,
    STREAM_ACCEL_BASE, STREAM_CONTROL, STREAM_PROXY_BASE, SURFACE_FORMAT_RGBA8888,
};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The host's end of the byte stream to the guest.
pub struct HostTransport {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Shuts the stream down both ways, so a blocked read returns.
    pub closer: Box<dyn Fn() + Send + Sync>,
}

impl HostTransport {
    pub fn from_tcp(stream: TcpStream) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        let (reader, closer) = (stream.try_clone()?, stream.try_clone()?);
        Ok(Self { reader: Box::new(reader), writer: Box::new(stream), closer: Box::new(move || drop(closer.shutdown(Shutdown::Both))) })
    }

    #[cfg(unix)]
    pub fn from_unix(stream: std::os::unix::net::UnixStream) -> io::Result<Self> {
        let (reader, closer) = (stream.try_clone()?, stream.try_clone()?);
        Ok(Self { reader: Box::new(reader), writer: Box::new(stream), closer: Box::new(move || drop(closer.shutdown(Shutdown::Both))) })
    }
}

/// Why a command was not queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// The queue toward the guest is full; retry on a later frame.
    Full,
    /// The session ended.
    Closed,
    /// The command does not fit a frame.
    TooLarge,
}

/// Command frames the UI may have queued toward the guest.
const CONTROL_QUEUE: usize = 4096;
/// Command frames queued at most once the reader's answers to the guest
/// (one per stream that may be open) take the room kept for them.
const ANSWER_QUEUE: usize = CONTROL_QUEUE + MAX_PROXY_STREAMS + MAX_ACCEL_STREAMS;
/// Proxied data frames queued toward the guest before upstream readers wait.
const DATA_QUEUE: usize = 64;
/// Events queued toward the UI before the transport reader waits.
const EVENT_QUEUE: usize = 1024;
/// Chunks a proxied stream holds for a slow upstream before the transport
/// reader waits.
const STREAM_QUEUE: usize = 64;
/// Proxied connections one guest may have open; further ones are refused.
pub const MAX_PROXY_STREAMS: usize = 256;
/// Accelerated runs one guest may have open; further ones fall back to the
/// real tool in the guest (the accel's own session cap).
pub const MAX_ACCEL_STREAMS: usize = 64;
/// Why the gate refuses a guest request before the resume handshake.
pub const NOT_RESUMED: &str = "session not resumed";

/// An accel run's frames name the stream id they go out on: all of them go
/// once the guest lets go of the id or opens it anew.
type RunTag = Option<u32>;

/// The frames waiting to be written to the guest: commands first, then
/// proxied data.
struct OutQueue {
    state: Mutex<OutState>,
    readable: Condvar,
    writable: Condvar,
}

#[derive(Default)]
struct OutState {
    control: VecDeque<(RunTag, Vec<u8>)>,
    data: VecDeque<Vec<u8>>,
    closed: bool,
    /// The tag of the frame the writer is writing (until it asks for the next).
    writing: RunTag,
}

impl OutQueue {
    fn new() -> Self {
        Self { state: Mutex::default(), readable: Condvar::new(), writable: Condvar::new() }
    }

    /// Queues command frames of `run`, all or none, without waiting, while
    /// at most `limit` are queued.
    fn push_control(&self, frames: Vec<Vec<u8>>, run: RunTag, limit: usize) -> Result<(), SendError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(SendError::Closed);
        }
        if state.control.len() + frames.len() > limit {
            return Err(SendError::Full);
        }
        state.control.extend(frames.into_iter().map(|frame| (run, frame)));
        self.readable.notify_one();
        Ok(())
    }

    /// Drops the accel frames on `stream_id` not yet written; `false` when
    /// one of them is being written right now (it cannot be taken back).
    fn purge(&self, stream_id: u32) -> bool {
        let mut state = lock(&self.state);
        state.control.retain(|(tag, _)| *tag != Some(stream_id));
        state.writing != Some(stream_id)
    }

    /// Queues a data frame, waiting while the queue is full.
    fn push_data(&self, frame: Vec<u8>) -> Result<(), SendError> {
        let mut state = lock(&self.state);
        while !state.closed && state.data.len() >= DATA_QUEUE {
            state = self.writable.wait(state).unwrap_or_else(|p| p.into_inner());
        }
        if state.closed {
            return Err(SendError::Closed);
        }
        state.data.push_back(frame);
        self.readable.notify_one();
        Ok(())
    }

    /// The next frame to write; `None` once the queue is closed.
    fn pop(&self) -> Option<Vec<u8>> {
        let mut state = lock(&self.state);
        state.writing = None;
        loop {
            if state.closed {
                return None;
            }
            if let Some((tag, frame)) = state.control.pop_front() {
                state.writing = tag;
                return Some(frame);
            }
            if let Some(frame) = state.data.pop_front() {
                self.writable.notify_one();
                return Some(frame);
            }
            state = self.readable.wait(state).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.control.clear();
        state.data.clear();
        self.readable.notify_all();
        self.writable.notify_all();
    }

    fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }
}

/// One picture of a guest surface, checked against its own numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Surface {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub pixels: Vec<u8>,
}

impl Surface {
    /// The pixels as `0xAARRGGBB` words, row by row without padding: what a
    /// BGRA texture takes. Alpha is opaque for XRGB surfaces.
    pub fn to_argb(&self) -> Vec<u32> {
        let (width, stride) = (self.width as usize, self.stride as usize);
        let rgba = self.format == SURFACE_FORMAT_RGBA8888;
        let mut out = Vec::with_capacity(width * self.height as usize);
        for row in 0..self.height as usize {
            let line = &self.pixels[row * stride..row * stride + width * 4];
            for px in line.chunks_exact(4) {
                let (r, g, b, a) = if rgba { (px[0], px[1], px[2], px[3]) } else { (px[2], px[1], px[0], 255) };
                out.push(u32::from_be_bytes([a, r, g, b]));
            }
        }
        out
    }
}

/// What the guest reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostEvent {
    /// Bytes an agent's terminal produced.
    PtyOut { stream_id: u32, data: Vec<u8> },
    /// An agent ended.
    Exit { stream_id: u32, code: i32, signal: i32 },
    Pong { seq: u64, uptime_ms: u64 },
    /// A new surface is ready for [`HostSession::take_surface`].
    Surface,
    /// The transport ended; `error` is `None` for a clean close.
    Closed { error: Option<String> },
}

/// What the guest reported about the session itself, on the control stream.
/// Each one answers something the host did (or is the template's one
/// announcement); unasked-for reports are dropped, and the queue is bounded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    /// The guest's PID 1 is idle before any mount: a template may be taken.
    TemplateReady,
    /// The answer to the `ResumeSeed` of `generation`; with `rng_ok` it
    /// opened the gate.
    ResumeAck { generation: u64, clock_ok: bool, rng_ok: bool },
    /// The answer to a requested GPU render node check.
    GpuAck { ok: bool, reason: String },
    /// The answer to a [`HostSession::mount_workspace`].
    MountAck { ok: bool, reason: String },
}

/// A guest shim's request to run a tool through `softvm.accel`.
pub type AccelOpenRequest = makepad_agent_vm_proto::AccelOpen;

/// Runs the guest's accelerated tools (the soft VM backend's `AccelRunner`).
/// Called on the transport's reader thread: no method may block.
pub trait AccelHandler: Send + Sync {
    /// A run on `stream_id`; its events go out through `sink`. `false`
    /// refuses it, and the guest runs the real tool.
    fn open(&self, stream_id: u32, request: AccelOpenRequest, sink: AccelSink) -> bool;
    /// The guest wrote `bytes` more of the run's stdout.
    fn credit(&self, stream_id: u32, bytes: u32);
    /// The run is over for the guest (its reader went away, or the session
    /// ended): stop it.
    fn cancel(&self, stream_id: u32);
}

/// Where an [`AccelHandler`] sends one run's events. It names the run by
/// its stream id and the token of that one open, so a late send from a run
/// that ended never reaches a later run on the same id. It holds the session
/// weakly: once the session is gone every send is `Closed`.
#[derive(Clone)]
pub struct AccelSink {
    shared: Weak<Shared>,
    stream_id: u32,
    token: u64,
}

impl AccelSink {
    /// Queues one event of the run without waiting: all of it or, on
    /// `Full`, none (retry later). Output longer than a frame is split.
    /// `Done` and `Fallback` end the run; a run that ended or was cancelled
    /// answers `Closed`.
    pub fn send(&self, event: AccelEventKind) -> Result<(), SendError> {
        let (shared, stream_id) = (self.shared.upgrade().ok_or(SendError::Closed)?, self.stream_id);
        let last = matches!(event, AccelEventKind::Done(_) | AccelEventKind::Fallback);
        let chunked = |data: Vec<u8>, wrap: fn(Vec<u8>) -> AccelEventKind| {
            let chunks: Vec<&[u8]> = if data.is_empty() { vec![&[]] } else { data.chunks(MAX_DATA_CHUNK).collect() };
            chunks.into_iter().map(|c| Shared::frame(stream_id, &Message::AccelEvent(wrap(c.to_vec())))).collect::<Result<_, _>>()
        };
        let frames: Vec<Vec<u8>> = match event {
            AccelEventKind::Stdout(data) => chunked(data, AccelEventKind::Stdout)?,
            AccelEventKind::Stderr(data) => chunked(data, AccelEventKind::Stderr)?,
            event => vec![Shared::frame(stream_id, &Message::AccelEvent(event))?],
        };
        // Under the table's lock, so a cancel cannot slip between the check
        // and the queueing (and its purge finds every frame queued).
        let mut runs = lock(&shared.accel_streams);
        if !runs.holds(stream_id, self.token) {
            return Err(SendError::Closed);
        }
        shared.out.push_control(frames, Some(stream_id), CONTROL_QUEUE)?;
        if last {
            runs.open.remove(&stream_id);
        }
        Ok(())
    }

    /// Whether this run is still open.
    pub fn is_open(&self) -> bool {
        self.shared.upgrade().is_some_and(|shared| lock(&shared.accel_streams).holds(self.stream_id, self.token))
    }
}

/// The accelerated runs open on the guest's side: stream id -> the token of
/// its open. Closed once the session is.
#[derive(Default)]
struct AccelRuns {
    next_token: u64,
    open: HashMap<u32, u64>,
    closed: bool,
}

impl AccelRuns {
    fn holds(&self, stream_id: u32, token: u64) -> bool {
        self.open.get(&stream_id) == Some(&token)
    }
}

/// The resume handshake's state.
#[derive(Default)]
struct ResumeState {
    awaiting: bool,
    pending_generation: Option<u64>,
    /// The generation of the last seed queued; every next one is above it.
    last_generation: Option<u64>,
    template_ready: bool,
    pending_mounts: usize,
    pending_gpu: bool,
}

/// What to start in the guest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnRequest {
    pub bin: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Empty for the guest's default (`/workspace`).
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
}

/// A proxied stream on the host: connecting, or open with the queue its
/// upstream writer drains.
type StreamSlot = Option<SyncSender<Vec<u8>>>;

pub(crate) struct Shared {
    execs: Mutex<ExecTable>,
    out: OutQueue,
    proxy: Arc<EgressProxy>,
    streams: Mutex<HashMap<u32, StreamSlot>>,
    surface: Mutex<Option<Surface>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    closer: Box<dyn Fn() + Send + Sync>,
    resume: Mutex<ResumeState>,
    session_events: SyncSender<SessionEvent>,
    accel: Option<Arc<dyn AccelHandler>>,
    accel_streams: Mutex<AccelRuns>,
    /// Held through an `AccelOpen`'s whole dispatch (`handler.open`
    /// included) and through `shutdown`'s cancels, never by a sink: no
    /// `open` starts once the session closed.
    accel_lifecycle: Mutex<()>,
}

impl Shared {
    pub(crate) fn execs(&self) -> MutexGuard<'_, ExecTable> {
        lock(&self.execs)
    }

    pub(crate) fn wake(&self) {
        (self.wake)();
    }

    pub(crate) fn frame(stream_id: u32, message: &Message) -> Result<Vec<u8>, SendError> {
        encode_frame(stream_id, message).map_err(|_| SendError::TooLarge)
    }

    fn send_data(&self, stream_id: u32, message: &Message) -> Result<(), SendError> {
        self.out.push_data(Self::frame(stream_id, message)?)
    }

    /// Queues an answer the guest is owed (a fallback, a refusal) without
    /// ever waiting, into the room kept for answers past a full command
    /// queue ([`ANSWER_QUEUE`]). A guest that left even that unread is not
    /// reading at all: the queue closes and the transport shuts down.
    /// An accel run's answer carries its tag (`run`), so it goes with the run.
    pub(crate) fn answer(&self, stream_id: u32, message: &Message, run: RunTag) {
        let Ok(frame) = Self::frame(stream_id, message) else { return };
        if self.out.push_control(vec![frame], run, ANSWER_QUEUE) == Err(SendError::Full) {
            self.out.close();
            (self.closer)(); // the reader then ends: not `shutdown`, whose lifecycle lock may be held here
        }
    }

    fn awaiting_resume(&self) -> bool {
        lock(&self.resume).awaiting
    }

    /// Updates the handshake state; a session event it returns goes to the
    /// UI (the reader waits while the bounded queue is full, holding no
    /// lock), which is woken.
    fn on_resume(&self, update: impl FnOnce(&mut ResumeState) -> Option<SessionEvent>) {
        let event = update(&mut lock(&self.resume));
        if let Some(event) = event {
            if self.session_events.send(event).is_ok() {
                (self.wake)();
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        self.out.close();
        let lost = self.execs().close();
        if lost {
            self.wake();
        }
        // Dropping the queues ends every upstream writer, which closes its
        // connection, which ends its reader.
        lock(&self.streams).clear();
        // No `open` runs while this holds the lifecycle, and none starts after.
        let lifecycle = lock(&self.accel_lifecycle);
        let runs: Vec<u32> = {
            let mut runs = lock(&self.accel_streams);
            runs.closed = true;
            runs.open.drain().map(|(stream_id, _)| stream_id).collect()
        };
        if let Some(handler) = &self.accel {
            runs.into_iter().for_each(|stream_id| handler.cancel(stream_id));
        }
        drop(lifecycle);
        (self.closer)();
    }
}

/// The host's session with one guest.
pub struct HostSession {
    shared: Arc<Shared>,
    /// Behind a lock so the session can be shared (`Arc`) between the
    /// thread that manages it and the one that reads its events; the lock
    /// is held for one `try_recv`.
    events: Mutex<Receiver<HostEvent>>,
    session_events: Mutex<Receiver<SessionEvent>>,
}

impl HostSession {
    /// Takes over `transport` and starts serving the guest. `wake` is called
    /// from worker threads whenever an event is ready; it must not block.
    /// No resume gate, no accelerated tools.
    pub fn start(
        transport: HostTransport,
        proxy: Arc<EgressProxy>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<HostSession> {
        Self::start_gated(transport, proxy, wake, false, None)
    }

    /// [`start`](Self::start) for a clone of a soft VM template: the resume
    /// gate is closed until the guest acknowledges the seed the caller sends
    /// next with [`send_resume_seed`](Self::send_resume_seed).
    pub fn start_with_resume_gate(
        transport: HostTransport,
        proxy: Arc<EgressProxy>,
        wake: Arc<dyn Fn() + Send + Sync>,
        accel: Option<Arc<dyn AccelHandler>>,
    ) -> io::Result<HostSession> {
        Self::start_gated(transport, proxy, wake, true, accel)
    }

    fn start_gated(
        transport: HostTransport,
        proxy: Arc<EgressProxy>,
        wake: Arc<dyn Fn() + Send + Sync>,
        resume_gate: bool,
        accel: Option<Arc<dyn AccelHandler>>,
    ) -> io::Result<HostSession> {
        let HostTransport { reader, mut writer, closer } = transport;
        let (session_tx, session_events) = sync_channel(EVENT_QUEUE);
        let shared = Arc::new(Shared {
            execs: Mutex::default(),
            out: OutQueue::new(),
            proxy,
            streams: Mutex::default(),
            surface: Mutex::default(),
            wake,
            closer,
            resume: Mutex::new(ResumeState { awaiting: resume_gate, ..ResumeState::default() }),
            session_events: session_tx,
            accel,
            accel_streams: Mutex::default(),
            accel_lifecycle: Mutex::default(),
        });
        let (event_tx, events) = sync_channel(EVENT_QUEUE);

        let tx_shared = shared.clone();
        std::thread::Builder::new().name("agent-vm-host-tx".to_string()).spawn(move || {
            while let Some(frame) = tx_shared.out.pop() {
                if writer.write_all(&frame).and_then(|()| writer.flush()).is_err() {
                    break;
                }
            }
            tx_shared.shutdown();
        })?;

        let rx_shared = shared.clone();
        std::thread::Builder::new().name("agent-vm-host-rx".to_string()).spawn(move || {
            let error = read_loop(reader, &rx_shared, &event_tx);
            rx_shared.shutdown();
            let _ = event_tx.send(HostEvent::Closed { error });
            (rx_shared.wake)();
        })?;

        Ok(HostSession { shared, events: Mutex::new(events), session_events: Mutex::new(session_events) })
    }

    pub(crate) fn shared(&self) -> &Shared {
        &self.shared
    }

    /// Queues one command frame.
    pub(crate) fn send_control(&self, stream_id: u32, message: &Message) -> Result<(), SendError> {
        self.control(stream_id, message)
    }

    /// Queues `frames` behind the resume gate.
    pub(crate) fn send_gated(&self, frames: Vec<Vec<u8>>) -> Result<(), SendError> {
        self.gated(frames).map(drop)
    }

    fn control(&self, stream_id: u32, message: &Message) -> Result<(), SendError> {
        self.shared.out.push_control(vec![Shared::frame(stream_id, message)?], None, CONTROL_QUEUE)
    }

    /// Queues gated `frames`: `Full` while the resume gate is closed
    /// (`Closed` once the session is). The gate is checked and the frames
    /// queued under its lock, which the caller still holds after.
    fn gated(&self, frames: Vec<Vec<u8>>) -> Result<MutexGuard<'_, ResumeState>, SendError> {
        let state = lock(&self.shared.resume);
        if state.awaiting && !self.shared.out.is_closed() {
            return Err(SendError::Full);
        }
        self.shared.out.push_control(frames, None, CONTROL_QUEUE)?;
        Ok(state)
    }

    /// Whether the resume gate is still closed.
    pub fn awaiting_resume(&self) -> bool {
        self.shared.awaiting_resume()
    }

    /// Whether the guest announced `TemplateReady`.
    pub fn template_ready(&self) -> bool {
        lock(&self.shared.resume).template_ready
    }

    /// Sends the resume seed (frame #1 of a cloned session): 64 bytes of the
    /// host's CSPRNG and its wall clock. Once queued it closes the gate (one
    /// that did not fit changes nothing); only its own `ResumeAck` (naming
    /// `generation`) opens it again, and a later seed supersedes an
    /// unanswered one. A `generation` not above every earlier seed's (whose
    /// ack could pass for this one's) is refused as `Full`, changing nothing.
    pub fn send_resume_seed(&self, entropy: [u8; 64], epoch_ns: u64, generation: u64) -> Result<(), SendError> {
        let frame = Shared::frame(STREAM_CONTROL, &Message::ResumeSeed { entropy, epoch_ns, generation })?;
        let mut state = lock(&self.shared.resume);
        if state.last_generation.is_some_and(|last| generation <= last) {
            return Err(SendError::Full);
        }
        self.shared.out.push_control(vec![frame], None, CONTROL_QUEUE)?;
        state.awaiting = true;
        (state.pending_generation, state.last_generation) = (Some(generation), Some(generation));
        Ok(())
    }

    /// Moves the guest's wall clock forward to `epoch_ns` (never back).
    pub fn send_clock_sync(&self, epoch_ns: u64) -> Result<(), SendError> {
        self.control(STREAM_CONTROL, &Message::ClockSync { epoch_ns })
    }

    /// Ask a seeded build guest to discover the virtio GPU attached at restore.
    pub fn probe_gpu(&self) -> Result<(), SendError> {
        self.request_gpu_probe(&Message::ProbeGpu)
    }

    /// Verify the assigned PCI display controller before mounting a build guest.
    pub fn probe_pci_gpu(&self, vendor: u16, device: u16) -> Result<(), SendError> {
        self.request_gpu_probe(&Message::ProbePciGpu { vendor, device })
    }

    fn request_gpu_probe(&self, request: &Message) -> Result<(), SendError> {
        let mut state = lock(&self.shared.resume);
        if state.awaiting || state.pending_gpu { return Err(SendError::Full); }
        self.control(STREAM_CONTROL, request)?;
        state.pending_gpu = true;
        Ok(())
    }

    /// Mounts the virtio-fs `tag` at `target` in the guest; the answer is a
    /// [`SessionEvent::MountAck`]. Gated.
    pub fn mount_workspace(&self, tag: &str, target: &str, read_only: bool) -> Result<(), SendError> {
        let message = Message::MountWorkspace { tag: tag.to_string(), target: target.to_string(), read_only };
        self.gated(vec![Shared::frame(STREAM_CONTROL, &message)?])?.pending_mounts += 1;
        Ok(())
    }

    /// The next session event, without waiting.
    pub fn try_session_event(&self) -> Option<SessionEvent> {
        lock(&self.session_events).try_recv().ok()
    }

    /// Accelerated runs open right now.
    pub fn accel_stream_count(&self) -> usize {
        lock(&self.shared.accel_streams).open.len()
    }

    /// Starts an agent whose terminal talks on `stream_id`. Gated.
    pub fn spawn_agent(&self, stream_id: u32, request: &SpawnRequest) -> Result<(), SendError> {
        let SpawnRequest { bin, args, env, cwd, cols, rows } = request.clone();
        self.gated(vec![Shared::frame(stream_id, &Message::SpawnAgent { bin, args, env, cwd, cols, rows })?]).map(drop)
    }

    /// Sends typed bytes to an agent's terminal: all of them or, on an
    /// error, none. Gated.
    pub fn pty_input(&self, stream_id: u32, data: &[u8]) -> Result<(), SendError> {
        if data.is_empty() {
            return Ok(());
        }
        let frames = data.chunks(MAX_DATA_CHUNK).map(|chunk| Shared::frame(stream_id, &Message::PtyIn { data: chunk.to_vec() }));
        self.gated(frames.collect::<Result<_, _>>()?).map(drop)
    }

    pub fn resize(&self, stream_id: u32, cols: u16, rows: u16) -> Result<(), SendError> {
        self.control(stream_id, &Message::Resize { cols, rows })
    }

    pub fn signal(&self, stream_id: u32, signum: i32) -> Result<(), SendError> {
        self.control(stream_id, &Message::Signal { signum })
    }

    pub fn ping(&self, seq: u64) -> Result<(), SendError> {
        self.control(STREAM_CONTROL, &Message::ControlPing { seq })
    }

    /// The next event, without waiting.
    pub fn try_event(&self) -> Option<HostEvent> {
        lock(&self.events).try_recv().ok()
    }

    /// The newest surface the guest sent since the last call. Older ones the
    /// UI did not get to are skipped, never queued.
    pub fn take_surface(&self) -> Option<Surface> {
        lock(&self.shared.surface).take()
    }

    pub fn proxy(&self) -> &Arc<EgressProxy> {
        &self.shared.proxy
    }

    /// Proxied connections open or connecting right now.
    pub fn proxy_stream_count(&self) -> usize {
        lock(&self.shared.streams).len()
    }

    pub fn is_closed(&self) -> bool {
        self.shared.out.is_closed()
    }

    /// Ends the session: the transport and every proxied connection close.
    pub fn close(&self) {
        self.shared.shutdown();
    }
}

impl Drop for HostSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Reads guest frames until the transport ends; the error that ended it, if
/// it was not a clean close.
fn read_loop(mut reader: Box<dyn Read + Send>, shared: &Arc<Shared>, events: &SyncSender<HostEvent>) -> Option<String> {
    let mut decoder = FrameDecoder::new();
    loop {
        let frame = match read_frame(&mut reader, &mut decoder) {
            Ok(Some(frame)) => frame,
            Ok(None) => return None,
            // Our own close ends the read with an error; that is no fault.
            Err(_) if shared.out.is_closed() => return None,
            Err(err) => return Some(err.to_string()),
        };
        let stream_id = frame.stream_id;
        let event = match frame.message {
            Message::PtyOut { data } => Some(HostEvent::PtyOut { stream_id, data }),
            Message::ExitStatus { code, signal } => Some(HostEvent::Exit { stream_id, code, signal }),
            Message::ControlPong { seq, uptime_ms } => Some(HostEvent::Pong { seq, uptime_ms }),
            Message::SurfaceFrame { width, height, stride, format, pixels } => {
                // A surface whose numbers do not fit its pixels is dropped.
                check_surface(width, height, stride, format, pixels.len()).ok().map(|()| {
                    *lock(&shared.surface) = Some(Surface { width, height, stride, format, pixels });
                    HostEvent::Surface
                })
            }
            Message::ProxyConnect { .. } if shared.awaiting_resume() || !(STREAM_PROXY_BASE..STREAM_ACCEL_BASE).contains(&stream_id) => {
                let reason = if shared.awaiting_resume() { NOT_RESUMED } else { "stream id outside the proxy range" };
                shared.answer(stream_id, &Message::ProxyConnectAck { ok: false, reason: reason.to_string() }, None);
                None
            }
            Message::ProxyConnect { host, port } => {
                open_proxy_stream(shared, stream_id, host, port);
                None
            }
            Message::TemplateReady if stream_id == STREAM_CONTROL => {
                shared.on_resume(|state| {
                    let first = !state.template_ready;
                    state.template_ready = true;
                    first.then_some(SessionEvent::TemplateReady)
                });
                None
            }
            Message::ResumeAck { generation, clock_ok, rng_ok } if stream_id == STREAM_CONTROL => {
                // Only the answer to the seed in flight counts.
                shared.on_resume(|state| {
                    if state.pending_generation != Some(generation) {
                        return None;
                    }
                    state.pending_generation = None;
                    state.awaiting = !rng_ok;
                    Some(SessionEvent::ResumeAck { generation, clock_ok, rng_ok })
                });
                None
            }
            Message::GpuAck { ok, reason } if stream_id == STREAM_CONTROL => {
                shared.on_resume(|state| {
                    std::mem::take(&mut state.pending_gpu).then_some(SessionEvent::GpuAck { ok, reason })
                });
                None
            }
            Message::MountAck { ok, reason } if stream_id == STREAM_CONTROL => {
                shared.on_resume(|state| {
                    state.pending_mounts = state.pending_mounts.checked_sub(1)?;
                    Some(SessionEvent::MountAck { ok, reason })
                });
                None
            }
            Message::AccelOpen(request) => {
                open_accel_run(shared, stream_id, request);
                None
            }
            Message::AccelCredit { bytes } => {
                let open = lock(&shared.accel_streams).open.contains_key(&stream_id);
                if let (true, Some(handler)) = (open, &shared.accel) {
                    handler.credit(stream_id, bytes);
                }
                None
            }
            Message::AccelCancel => {
                // The guest let go of the id and may open it anew: every
                // frame still queued on it goes, its run open here or ended.
                let mut runs = lock(&shared.accel_streams);
                shared.out.purge(stream_id);
                let removed = runs.open.remove(&stream_id);
                drop(runs);
                if let (Some(_), Some(handler)) = (removed, &shared.accel) {
                    handler.cancel(stream_id);
                }
                None
            }
            Message::ProxyData { data } => {
                // The queue is cloned out of the table first: a full queue
                // makes this thread wait, and it must not wait with the lock.
                let queue = lock(&shared.streams).get(&stream_id).cloned().flatten();
                if let Some(queue) = queue {
                    if queue.send(data).is_err() {
                        lock(&shared.streams).remove(&stream_id);
                    }
                }
                None
            }
            Message::ProxyClose => {
                lock(&shared.streams).remove(&stream_id);
                None
            }
            message @ (Message::ExecAck { .. }
            | Message::ExecOut { .. }
            | Message::ExecCredit { .. }
            | Message::ExecEof { .. }
            | Message::ExecExit { .. }) => {
                on_guest_frame(shared, stream_id, message);
                None
            }
            // Host-to-guest messages, and session reports off the control
            // stream, have no meaning here.
            _ => None,
        };
        if let Some(event) = event {
            if events.send(event).is_err() {
                return None;
            }
            (shared.wake)();
        }
    }
}

/// Hands one `AccelOpen` to the handler with the run's own sink, or answers
/// it with a fallback: off the accel stream range, behind the resume gate,
/// with no handler, past [`MAX_ACCEL_STREAMS`], or refused by the handler. A
/// second open on a stream already running is a confused guest and is
/// ignored. The whole dispatch holds the lifecycle lock, so no `open` starts
/// once the session closed, and a close waits for a running `open` and then
/// cancels its run. Whatever happens, no frame an earlier run queued on the
/// id goes out after the open; one already going out on the wire cannot be
/// taken back, and the session ends instead (a guest only reuses ids it is
/// done with, so this is never a working one). The purge, that check and
/// the admission share one hold of the run table, so no run's send (which
/// queues under it too) slips in between; locks go lifecycle, run table,
/// queue, as everywhere.
fn open_accel_run(shared: &Arc<Shared>, stream_id: u32, request: AccelOpenRequest) {
    let fallback = || shared.answer(stream_id, &Message::AccelEvent(AccelEventKind::Fallback), Some(stream_id));
    let handler = shared.accel.clone().filter(|_| stream_id >= STREAM_ACCEL_BASE && !shared.awaiting_resume());
    let lifecycle = lock(&shared.accel_lifecycle);
    let mut runs = lock(&shared.accel_streams);
    if !shared.out.purge(stream_id) {
        drop((runs, lifecycle));
        return shared.shutdown();
    }
    let Some(handler) = handler else { return fallback() };
    if runs.closed || runs.open.contains_key(&stream_id) {
        return;
    }
    if runs.open.len() >= MAX_ACCEL_STREAMS {
        return fallback();
    }
    runs.next_token += 1;
    let token = runs.next_token;
    runs.open.insert(stream_id, token);
    drop(runs);
    if handler.open(stream_id, request, AccelSink { shared: Arc::downgrade(shared), stream_id, token }) {
        return;
    }
    // Refused: the guest runs the real tool, unless the run already ended
    // from inside `open`.
    let ours = lock(&shared.accel_streams).open.remove(&stream_id).filter(|t| *t == token);
    if ours.is_some() {
        fallback();
    }
}

/// Answers one `ProxyConnect`. A refusal the table itself gives goes out at
/// once; everything else happens on the stream's own thread, so a slow
/// lookup or connect never holds up the transport.
fn open_proxy_stream(shared: &Arc<Shared>, stream_id: u32, host: String, port: u16) {
    let refusal = {
        let mut streams = lock(&shared.streams);
        if streams.contains_key(&stream_id) {
            Some("stream id already in use")
        } else if streams.len() >= MAX_PROXY_STREAMS {
            Some("too many open connections")
        } else {
            streams.insert(stream_id, None);
            None
        }
    };
    let refuse = |reason: &str| shared.answer(stream_id, &Message::ProxyConnectAck { ok: false, reason: reason.to_string() }, None);
    if let Some(reason) = refusal {
        return refuse(reason);
    }
    let thread_shared = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("agent-vm-egress".to_string())
        .spawn(move || run_proxy_stream(&thread_shared, stream_id, &host, port));
    if spawned.is_err() {
        lock(&shared.streams).remove(&stream_id);
        refuse("the host could not start the connection");
    }
}

fn run_proxy_stream(shared: &Arc<Shared>, stream_id: u32, host: &str, port: u16) {
    let stream = match shared.proxy.open(host, port) {
        Ok(stream) => stream,
        Err(reason) => {
            lock(&shared.streams).remove(&stream_id);
            let _ = shared.send_data(stream_id, &Message::ProxyConnectAck { ok: false, reason });
            (shared.wake)();
            return;
        }
    };
    let crate::proxy::EgressStream { conn, mut injector, audit } = stream;
    let crate::proxy::UpstreamConn { mut reader, mut writer, closer } = conn;
    let (queue, incoming) = sync_channel::<Vec<u8>>(STREAM_QUEUE);
    {
        let mut streams = lock(&shared.streams);
        match streams.get_mut(&stream_id) {
            Some(slot) => *slot = Some(queue),
            // The guest closed the stream while it was connecting.
            None => {
                closer();
                return;
            }
        }
    }
    (shared.wake)();

    // Guest to upstream, on its own thread. It ends when the stream leaves
    // the table (the guest closed it, or the session ended) and then closes
    // the connection, which ends the read below.
    let tx_audit = audit.clone();
    let spawned = std::thread::Builder::new().name("agent-vm-egress-tx".to_string()).spawn(move || {
        for data in incoming {
            let forwarded = match injector.as_mut() {
                Some(injector) => match injector.push(&data) {
                    Ok(bytes) => bytes,
                    Err(_) => break,
                },
                None => data,
            };
            if writer.write_all(&forwarded).is_err() {
                break;
            }
            tx_audit.add_tx(forwarded.len());
        }
        closer();
    });
    if spawned.is_err() {
        lock(&shared.streams).remove(&stream_id);
        let reason = "the host could not start the connection".to_string();
        let _ = shared.send_data(stream_id, &Message::ProxyConnectAck { ok: false, reason });
        return;
    }

    let mut alive = shared.send_data(stream_id, &Message::ProxyConnectAck { ok: true, reason: String::new() }).is_ok();
    let mut buf = vec![0u8; 16 * 1024];
    while alive {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                audit.add_rx(n);
                alive = shared.send_data(stream_id, &Message::ProxyData { data: buf[..n].to_vec() }).is_ok();
            }
        }
    }
    let _ = shared.send_data(stream_id, &Message::ProxyClose);
    lock(&shared.streams).remove(&stream_id);
    (shared.wake)();
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_agent_vm_proto::SURFACE_FORMAT_XRGB8888;

    #[cfg(unix)]
    #[test]
    fn pci_and_virtio_probes_share_one_pending_control_ack() {
        use crate::proxy::ProxyPolicy;
        use makepad_agent_vm_proto::{io::write_frame, Frame, STREAM_PTY};
        let (host, mut guest) = std::os::unix::net::UnixStream::pair().unwrap();
        let timeout = std::time::Duration::from_secs(5);
        guest.set_read_timeout(Some(timeout)).unwrap();
        let proxy = Arc::new(EgressProxy::new(ProxyPolicy::deny_all()));
        let session = HostSession::start_with_resume_gate(HostTransport::from_unix(host).unwrap(), proxy, Arc::new(|| {}), None).unwrap();
        let next = || lock(&session.session_events).recv_timeout(timeout).unwrap();
        let mut decoder = FrameDecoder::new();
        assert_eq!(session.probe_pci_gpu(0x1234, 0xabcd), Err(SendError::Full));
        session.send_resume_seed([1; 64], 1, 1).unwrap();
        assert!(matches!(read_frame(&mut guest, &mut decoder).unwrap().unwrap().message, Message::ResumeSeed { .. }));
        write_frame(&mut guest, STREAM_CONTROL, &Message::ResumeAck { generation: 1, clock_ok: true, rng_ok: true }).unwrap();
        assert!(matches!(next(), SessionEvent::ResumeAck { rng_ok: true, .. }));
        session.probe_pci_gpu(0x1234, 0xabcd).unwrap();
        let message = Message::ProbePciGpu { vendor: 0x1234, device: 0xabcd };
        assert_eq!(read_frame(&mut guest, &mut decoder).unwrap(), Some(Frame { stream_id: STREAM_CONTROL, message }));
        assert_eq!(session.probe_gpu(), Err(SendError::Full));
        write_frame(&mut guest, STREAM_PTY, &Message::GpuAck { ok: true, reason: String::new() }).unwrap();
        write_frame(&mut guest, STREAM_CONTROL, &Message::GpuAck { ok: false, reason: "missing node".into() }).unwrap();
        assert_eq!(next(), SessionEvent::GpuAck { ok: false, reason: "missing node".into() });
        session.probe_gpu().unwrap();
        assert_eq!(session.probe_pci_gpu(0x1234, 0xabcd), Err(SendError::Full));
    }

    #[test]
    fn out_queue_sends_commands_first_and_reports_a_full_queue() {
        let queue = OutQueue::new();
        queue.push_data(vec![b'd']).unwrap();
        queue.push_control(vec![vec![b'c', b'1'], vec![b'c', b'2']], None, CONTROL_QUEUE).unwrap();
        assert_eq!(queue.pop().unwrap(), b"c1", "commands go out before proxied data");
        assert_eq!(queue.pop().unwrap(), b"c2");
        assert_eq!(queue.pop().unwrap(), b"d");

        // All or none: a batch that does not fit leaves the queue as it was;
        // accel frames are purged by their stream id only.
        queue.push_control(vec![vec![7]; 2], Some(9), CONTROL_QUEUE).unwrap();
        queue.push_control(vec![vec![0]; CONTROL_QUEUE - 3], Some(10), CONTROL_QUEUE).unwrap();
        assert_eq!(queue.push_control(vec![vec![1], vec![2]], None, CONTROL_QUEUE), Err(SendError::Full));
        queue.push_control(vec![vec![3]], None, CONTROL_QUEUE).unwrap();
        assert_eq!(queue.push_control(vec![vec![4]], None, CONTROL_QUEUE), Err(SendError::Full));
        assert_eq!(lock(&queue.state).control.len(), CONTROL_QUEUE);
        queue.push_control(vec![vec![5]; ANSWER_QUEUE - CONTROL_QUEUE], None, ANSWER_QUEUE).unwrap();
        queue.purge(9);
        assert_eq!(lock(&queue.state).control.len(), ANSWER_QUEUE - 2);
        assert_eq!(queue.pop().unwrap(), [0], "stream 9's frames are gone, stream 10's stay");

        queue.close();
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.push_control(vec![vec![5]], None, CONTROL_QUEUE), Err(SendError::Closed));
        assert_eq!(queue.push_data(vec![6]), Err(SendError::Closed));
    }

    #[test]
    fn surfaces_convert_to_argb_words() {
        // Two pixels a row, a stride with four bytes of padding.
        let pixels = vec![0x10, 0x20, 0x30, 0x00, 0x40, 0x50, 0x60, 0x00, 9, 9, 9, 9, 0x01, 0x02, 0x03, 0x77, 0x04, 0x05, 0x06, 0x88];
        let xrgb = Surface { width: 2, height: 2, stride: 12, format: SURFACE_FORMAT_XRGB8888, pixels };
        assert_eq!(xrgb.to_argb(), [0xff30_2010, 0xff60_5040, 0xff03_0201, 0xff06_0504]);
        let rgba = Surface { width: 1, height: 1, stride: 4, format: SURFACE_FORMAT_RGBA8888, pixels: vec![0x11, 0x22, 0x33, 0x80] };
        assert_eq!(rgba.to_argb(), [0x8011_2233]);
    }
}
