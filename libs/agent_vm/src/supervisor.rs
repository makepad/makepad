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
//! Events come back through [`HostSession::try_event`], after the `wake`
//! callback given to [`HostSession::start`] was called.

use crate::proxy::EgressProxy;
use makepad_agent_vm_proto::io::read_frame;
use makepad_agent_vm_proto::{
    check_surface, encode_frame, FrameDecoder, Message, MAX_DATA_CHUNK, STREAM_CONTROL,
    SURFACE_FORMAT_RGBA8888,
};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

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
        Ok(Self {
            reader: Box::new(reader),
            writer: Box::new(stream),
            closer: Box::new(move || {
                let _ = closer.shutdown(Shutdown::Both);
            }),
        })
    }

    #[cfg(unix)]
    pub fn from_unix(stream: std::os::unix::net::UnixStream) -> io::Result<Self> {
        let (reader, closer) = (stream.try_clone()?, stream.try_clone()?);
        Ok(Self {
            reader: Box::new(reader),
            writer: Box::new(stream),
            closer: Box::new(move || {
                let _ = closer.shutdown(Shutdown::Both);
            }),
        })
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
/// Proxied data frames queued toward the guest before upstream readers wait.
const DATA_QUEUE: usize = 64;
/// Events queued toward the UI before the transport reader waits.
const EVENT_QUEUE: usize = 1024;
/// Chunks a proxied stream holds for a slow upstream before the transport
/// reader waits.
const STREAM_QUEUE: usize = 64;
/// Proxied connections one guest may have open; further ones are refused.
pub const MAX_PROXY_STREAMS: usize = 256;

/// The frames waiting to be written to the guest: commands first, then
/// proxied data.
struct OutQueue {
    state: Mutex<OutState>,
    readable: Condvar,
    writable: Condvar,
}

#[derive(Default)]
struct OutState {
    control: VecDeque<Vec<u8>>,
    data: VecDeque<Vec<u8>>,
    closed: bool,
}

impl OutQueue {
    fn new() -> Self {
        Self { state: Mutex::default(), readable: Condvar::new(), writable: Condvar::new() }
    }

    /// Queues command frames, all or none, without waiting.
    fn push_control(&self, frames: Vec<Vec<u8>>) -> Result<(), SendError> {
        let mut state = lock(&self.state);
        if state.closed {
            return Err(SendError::Closed);
        }
        if state.control.len() + frames.len() > CONTROL_QUEUE {
            return Err(SendError::Full);
        }
        state.control.extend(frames);
        self.readable.notify_one();
        Ok(())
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
        loop {
            if state.closed {
                return None;
            }
            if let Some(frame) = state.control.pop_front() {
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

struct Shared {
    out: OutQueue,
    proxy: Arc<EgressProxy>,
    streams: Mutex<HashMap<u32, StreamSlot>>,
    surface: Mutex<Option<Surface>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    closer: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn frame(stream_id: u32, message: &Message) -> Result<Vec<u8>, SendError> {
        encode_frame(stream_id, message).map_err(|_| SendError::TooLarge)
    }

    fn send_data(&self, stream_id: u32, message: &Message) -> Result<(), SendError> {
        self.out.push_data(Self::frame(stream_id, message)?)
    }

    fn shutdown(&self) {
        self.out.close();
        // Dropping the queues ends every upstream writer, which closes its
        // connection, which ends its reader.
        lock(&self.streams).clear();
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
}

impl HostSession {
    /// Takes over `transport` and starts serving the guest. `wake` is called
    /// from worker threads whenever an event is ready; it must not block.
    pub fn start(
        transport: HostTransport,
        proxy: Arc<EgressProxy>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<HostSession> {
        let HostTransport { reader, mut writer, closer } = transport;
        let shared = Arc::new(Shared {
            out: OutQueue::new(),
            proxy,
            streams: Mutex::default(),
            surface: Mutex::default(),
            wake,
            closer,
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

        Ok(HostSession { shared, events: Mutex::new(events) })
    }

    fn control(&self, stream_id: u32, message: &Message) -> Result<(), SendError> {
        self.shared.out.push_control(vec![Shared::frame(stream_id, message)?])
    }

    /// Starts an agent whose terminal talks on `stream_id`.
    pub fn spawn_agent(&self, stream_id: u32, request: &SpawnRequest) -> Result<(), SendError> {
        self.control(
            stream_id,
            &Message::SpawnAgent {
                bin: request.bin.clone(),
                args: request.args.clone(),
                env: request.env.clone(),
                cwd: request.cwd.clone(),
                cols: request.cols,
                rows: request.rows,
            },
        )
    }

    /// Sends typed bytes to an agent's terminal: all of them or, on an
    /// error, none.
    pub fn pty_input(&self, stream_id: u32, data: &[u8]) -> Result<(), SendError> {
        if data.is_empty() {
            return Ok(());
        }
        let frames = data
            .chunks(MAX_DATA_CHUNK)
            .map(|chunk| Shared::frame(stream_id, &Message::PtyIn { data: chunk.to_vec() }))
            .collect::<Result<Vec<_>, _>>()?;
        self.shared.out.push_control(frames)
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
        match self.events.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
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
fn read_loop(
    mut reader: Box<dyn Read + Send>,
    shared: &Arc<Shared>,
    events: &SyncSender<HostEvent>,
) -> Option<String> {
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
            Message::ProxyConnect { host, port } => {
                open_proxy_stream(shared, stream_id, host, port);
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
            // Host-to-guest messages have no meaning in this direction.
            Message::ControlPing { .. }
            | Message::SpawnAgent { .. }
            | Message::PtyIn { .. }
            | Message::Resize { .. }
            | Message::Signal { .. }
            | Message::ProxyConnectAck { .. } => None,
        };
        if let Some(event) = event {
            if events.send(event).is_err() {
                return None;
            }
            (shared.wake)();
        }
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
    let refuse = |reason: &str| {
        // Without waiting: a guest that does not read its acks may lose them.
        if let Ok(frame) = Shared::frame(stream_id, &Message::ProxyConnectAck { ok: false, reason: reason.to_string() }) {
            let _ = shared.out.push_control(vec![frame]);
        }
    };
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

    #[test]
    fn out_queue_sends_commands_first_and_reports_a_full_queue() {
        let queue = OutQueue::new();
        queue.push_data(vec![b'd']).unwrap();
        queue.push_control(vec![vec![b'c', b'1'], vec![b'c', b'2']]).unwrap();
        assert_eq!(queue.pop().unwrap(), b"c1", "commands go out before proxied data");
        assert_eq!(queue.pop().unwrap(), b"c2");
        assert_eq!(queue.pop().unwrap(), b"d");

        // All or none: a batch that does not fit leaves the queue as it was.
        queue.push_control(vec![vec![0]; CONTROL_QUEUE - 1]).unwrap();
        assert_eq!(queue.push_control(vec![vec![1], vec![2]]), Err(SendError::Full));
        queue.push_control(vec![vec![3]]).unwrap();
        assert_eq!(queue.push_control(vec![vec![4]]), Err(SendError::Full));
        assert_eq!(lock(&queue.state).control.len(), CONTROL_QUEUE);

        queue.close();
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.push_control(vec![vec![5]]), Err(SendError::Closed));
        assert_eq!(queue.push_data(vec![6]), Err(SendError::Closed));
    }

    #[test]
    fn surfaces_convert_to_argb_words() {
        // Two pixels a row, a stride with four bytes of padding.
        let xrgb = Surface {
            width: 2,
            height: 2,
            stride: 12,
            format: SURFACE_FORMAT_XRGB8888,
            pixels: vec![
                0x10, 0x20, 0x30, 0x00, 0x40, 0x50, 0x60, 0x00, 9, 9, 9, 9, //
                0x01, 0x02, 0x03, 0x77, 0x04, 0x05, 0x06, 0x88,
            ],
        };
        assert_eq!(xrgb.to_argb(), [0xff30_2010, 0xff60_5040, 0xff03_0201, 0xff06_0504]);
        let rgba = Surface {
            width: 1,
            height: 1,
            stride: 4,
            format: SURFACE_FORMAT_RGBA8888,
            pixels: vec![0x11, 0x22, 0x33, 0x80],
        };
        assert_eq!(rgba.to_argb(), [0x8011_2233]);
    }
}
