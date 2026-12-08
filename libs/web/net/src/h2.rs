//! One worker owns the TLS 1.3 session (`BrowserStream`) and both HPACK contexts. A socket watcher
//! wakes it on incoming bytes, so it can also wake on a new multiplexed fetch.
#![forbid(unsafe_code)]
use crate::timing::micros;
use crate::{HttpProtocol, NetError, NetLimits, NetTiming, RawHttpRequest, RawHttpResponse};
use crate::tls_stream::BrowserStream;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

mod protocol;
use protocol::Protocol;
pub(crate) use protocol::request_fields;

/// HTTP/2 settings, receive windows and request framing used by a browser client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum H2Profile {
    #[default]
    Safari,
    Chromium,
}

impl H2Profile {
    fn settings(self) -> [(u16, u32); 4] {
        match self {
            Self::Safari => [(2, 0), (3, 100), (4, self.receive_stream_window()), (9, 1)],
            Self::Chromium => [(1, self.header_table_size() as u32), (2, 0), (4, self.receive_stream_window()), (6, 262_144)],
        }
    }

    fn header_table_size(self) -> usize {
        match self {
            Self::Safari => crate::hpack::INITIAL_TABLE_SIZE,
            Self::Chromium => crate::hpack::MAX_TABLE_SIZE,
        }
    }

    fn receive_stream_window(self) -> u32 {
        match self {
            Self::Safari => 2 * 1024 * 1024,
            Self::Chromium => 6 * 1024 * 1024,
        }
    }

    fn receive_connection_window(self) -> u32 {
        match self {
            Self::Safari => 10 * 1024 * 1024,
            Self::Chromium => 15 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
pub(crate) enum Failure {
    /// Either no HEADERS were written or the peer explicitly refused this ID.
    Unprocessed,
    Error(NetError),
}
type Reply = mpsc::Sender<Result<RawHttpResponse, Failure>>;
struct Request {
    request: RawHttpRequest,
    limits: NetLimits,
    reply: Reply,
    marks: Option<Arc<StreamMarks>>,
}
/// What the session worker measures for one timed stream. It writes these before the frame
/// that completes the response reaches the protocol, so the caller reads them after its reply.
#[derive(Default)]
struct StreamMarks {
    /// From the request's HEADERS frame to the first response HEADERS frame.
    ttfb_us: AtomicU32,
    /// From there to the frame that ends the stream.
    download_us: AtomicU32,
    /// The stream's HEADERS, CONTINUATION and DATA frames as received, frame headers included.
    wire_bytes: AtomicUsize,
}
/// A timed stream the worker is still waiting on.
struct Timed {
    id: u32,
    sent: Instant,
    head: Option<Instant>,
    marks: Arc<StreamMarks>,
}
/// Notes one received frame of a timed stream. O(timed streams), and not called without any.
fn mark(timed: &mut Vec<Timed>, kind: u8, flags: u8, id: u32, wire: usize) {
    let Some(i) = timed.iter().position(|t| t.id == id) else { return };
    let t = &mut timed[i];
    if matches!(kind, 0 | 1 | 9) {
        t.marks.wire_bytes.fetch_add(wire, Ordering::Relaxed);
    }
    if kind == 1 && t.head.is_none() {
        t.head = Some(Instant::now());
        t.marks.ttfb_us.store(micros(t.sent.elapsed()), Ordering::Relaxed);
    }
    // END_STREAM on DATA or HEADERS, or RST_STREAM.
    if (kind <= 1 && flags & 1 != 0) || kind == 3 {
        if let Some(head) = t.head {
            t.marks.download_us.store(micros(head.elapsed()), Ordering::Relaxed);
        }
        timed.swap_remove(i);
    }
}
enum Event {
    Request(Request),
    Readable(io::Result<usize>),
}

#[derive(Clone)]
pub(crate) struct Client {
    conn_id: u64,
    tls_version: u16,
    tls_cipher: u16,
    events: mpsc::SyncSender<Event>,
    accepting: Arc<AtomicBool>,
}
impl Client {
    pub(crate) fn accepting(&self) -> bool {
        self.accepting.load(Ordering::Acquire)
    }

    pub(crate) fn start(socket: BrowserStream) -> Result<Self, NetError> {
        Self::start_protocol(socket, Protocol::new())
    }

    pub(crate) fn start_with_profile(socket: BrowserStream, profile: H2Profile) -> Result<Self, NetError> {
        Self::start_protocol(socket, Protocol::with_profile(profile))
    }

    fn start_protocol(mut socket: BrowserStream, mut protocol: Protocol) -> Result<Self, NetError> {
        let (tls_version, tls_cipher) = socket.tls_info();
        let tcp = Arc::new(socket.try_clone_tcp()?);
        let readiness = tcp.clone();
        let mut preface = Vec::new();
        protocol.preface(&mut preface)?;
        socket.write_all(&preface)?;
        socket.flush()?;

        let (events, incoming) = mpsc::sync_channel(0);
        let (rearm, armed) = mpsc::channel();
        let peer = events.clone();
        let accepting = Arc::new(AtomicBool::new(true));
        let running = accepting.clone();
        thread::Builder::new()
            .name("http2-readiness".into())
            .spawn(move || {
                watch_socket(&readiness, armed, peer);
            })?;
        thread::Builder::new()
            .name("http2-session".into())
            .spawn(move || {
                let mut pending = VecDeque::new();
                let result = run(
                    &mut socket,
                    &tcp,
                    &mut protocol,
                    &mut pending,
                    incoming,
                    rearm,
                    &running,
                );
                running.store(false, Ordering::Release);
                if let Err(cause) = result {
                    for reply in protocol
                        .into_replies()
                        .chain(pending.into_iter().map(|r| r.reply))
                    {
                        // A transport failure can affect several simultaneous requests.
                        let error = match &cause {
                            NetError::InvalidHttp(msg) => NetError::InvalidHttp(msg),
                            NetError::Io(e) => io::Error::new(e.kind(), e.to_string()).into(),
                            _ => io::Error::other(cause.to_string()).into(),
                        };
                        let _ = reply.send(Err(Failure::Error(error)));
                    }
                }
                socket.shutdown();
            })?;
        Ok(Self { events, accepting, conn_id: crate::diag::next_conn_id(), tls_version, tls_cipher })
    }

    /// One request on a new stream of this session. With `timing` the worker also measures
    /// the stream's time to first byte, download time and received bytes.
    pub(crate) fn round_trip_timed(
        &self,
        request: &RawHttpRequest,
        limits: &NetLimits,
        timing: Option<&mut NetTiming>,
    ) -> Result<RawHttpResponse, Failure> {
        if !self.accepting() {
            return Err(Failure::Unprocessed);
        }
        let marks = timing.is_some().then(Arc::<StreamMarks>::default);
        let (reply, result) = mpsc::channel();
        self.events
            .send(Event::Request(Request {
                request: request.clone(),
                limits: limits.clone(),
                reply,
                marks: marks.clone(),
            }))
            .map_err(|_| Failure::Unprocessed)?;
        let response = result.recv().map_err(|_| {
            Failure::Error(
                io::Error::new(io::ErrorKind::UnexpectedEof, "HTTP/2 connection closed").into(),
            )
        })??;
        if let (Some(timing), Some(marks)) = (timing, marks) {
            timing.ttfb_us = marks.ttfb_us.load(Ordering::Relaxed);
            timing.download_us = marks.download_us.load(Ordering::Relaxed);
            timing.transfer_bytes = marks.wire_bytes.load(Ordering::Relaxed);
            timing.conn_id = self.conn_id;
            timing.tls_version = self.tls_version;
            timing.tls_cipher = self.tls_cipher;
            timing.protocol = HttpProtocol::Http2;
        }
        Ok(response)
    }

    pub(crate) fn retire(&self) {
        self.accepting.store(false, Ordering::Release);
    }
}

// Peeking never consumes ciphertext. Only one readiness notification can be
// outstanding. Socket shutdown wakes the watcher even when the peer is silent.
fn watch_socket(tcp: &TcpStream, armed: mpsc::Receiver<()>, events: mpsc::SyncSender<Event>) {
    while armed.recv().is_ok() {
        let ready = loop {
            match tcp.peek(&mut [0]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue
                }
                result => break result,
            }
        };
        let ended = !matches!(ready, Ok(1..));
        if events.send(Event::Readable(ready)).is_err() || ended {
            break;
        }
    }
}

const FRAME_SIZE: usize = 16_384;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Retain partial frame headers and payloads across reads. The largest
/// incomplete prefix is bounded by the advertised maximum frame size.
#[derive(Default)]
struct Frames(Vec<u8>);
impl Frames {
    fn feed(
        &mut self,
        data: &[u8],
        protocol: &mut Protocol,
        output: &mut Vec<u8>,
        timed: &mut Vec<Timed>,
    ) -> Result<(), NetError> {
        self.0.extend_from_slice(data);
        let mut offset = 0;
        while self.0.len() - offset >= 9 {
            let f = &self.0[offset..];
            let length = u32::from_be_bytes([0, f[0], f[1], f[2]]) as usize;
            if length > FRAME_SIZE {
                // GOAWAY(FRAME_SIZE_ERROR), last peer-initiated stream = 0.
                output.extend_from_slice(&[0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6]);
                return Err(NetError::InvalidHttp("oversized HTTP/2 frame"));
            }
            if f.len() - 9 < length {
                break;
            }
            let id = u32::from_be_bytes(f[5..9].try_into().unwrap()) & 0x7fff_ffff;
            if !timed.is_empty() {
                mark(timed, f[3], f[4], id, 9 + length);
            }
            protocol.frame(output, f[3], f[4], id, &f[9..9 + length])?;
            offset += 9 + length;
        }
        self.0.drain(..offset);
        Ok(())
    }
}

fn run(
    socket: &mut BrowserStream,
    tcp: &TcpStream,
    protocol: &mut Protocol,
    pending: &mut VecDeque<Request>,
    incoming: mpsc::Receiver<Event>,
    rearm: mpsc::Sender<()>,
    accepting: &AtomicBool,
) -> Result<(), NetError> {
    let mut input = [0; FRAME_SIZE];
    let mut frames = Frames::default();
    let mut output = Vec::new();
    let mut timed: Vec<Timed> = Vec::new();
    let mut watching = false;
    let mut last_busy = Instant::now();
    loop {
        if protocol.draining() || !accepting.load(Ordering::Acquire) {
            accepting.store(false, Ordering::Release);
            for r in pending.drain(..) {
                let _ = r.reply.send(Err(Failure::Unprocessed));
            }
            if !protocol.active() {
                socket.write_all(&output)?;
                socket.flush()?;
                return Ok(());
            }
        }
        let mut progressed = false;
        if protocol.can_open() {
            if let Some(r) = pending.pop_front() {
                let at = output.len();
                protocol.open(&mut output, r.request, r.limits, r.reply)?;
                // A stream that opened wrote its HEADERS frame at `at`: its ID is in that frame.
                if let (Some(marks), Some(f)) = (r.marks, output.get(at..at + 9)) {
                    let id = u32::from_be_bytes([f[5], f[6], f[7], f[8]]) & 0x7fff_ffff;
                    timed.push(Timed { id, sent: Instant::now(), head: None, marks });
                }
                progressed = true;
            }
        }
        if !timed.is_empty() && !protocol.active() {
            timed.clear();
        }
        progressed |= protocol.write_data(&mut output)?;
        if !output.is_empty() {
            socket.write_all(&output)?;
            socket.flush()?;
            output.clear();
        }

        let buffered = socket.buffered() != 0;
        if !buffered && !watching {
            rearm
                .send(())
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
            watching = true;
        }
        let busy = protocol.active() || !pending.is_empty();
        let event = if progressed || buffered {
            incoming.try_recv().ok()
        } else {
            // Idle PING or SETTINGS frames do not keep an unused origin alive.
            let wait = if busy {
                IO_TIMEOUT
            } else {
                IDLE_TIMEOUT.saturating_sub(last_busy.elapsed())
            };
            match incoming.recv_timeout(wait) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) if busy => {
                    return Err(io::Error::from(io::ErrorKind::TimedOut).into())
                }
                Err(_) => return Ok(()),
            }
        };
        if busy {
            last_busy = Instant::now();
        }
        let mut read = buffered;
        match event {
            Some(Event::Request(r)) => {
                if accepting.load(Ordering::Acquire) {
                    pending.push_back(r);
                } else {
                    let _ = r.reply.send(Err(Failure::Unprocessed));
                }
            }
            Some(Event::Readable(ready)) => {
                watching = false;
                ready?;
                read = true;
            }
            None => (),
        }
        if read {
            // A readable TCP socket may contain only part of a TLS record or a
            // session ticket. Yield to queued requests until plaintext is ready.
            let n = if buffered {
                socket.read(&mut input)?
            } else {
                tcp.set_nonblocking(true)?;
                let result = socket.read(&mut input);
                tcp.set_nonblocking(false)?;
                match result {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue
                    }
                    result => result?,
                }
            };
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            if let Err(err) = frames.feed(&input[..n], protocol, &mut output, &mut timed) {
                let _ = socket.write_all(&output);
                let _ = socket.flush();
                return Err(err);
            }
        }
    }
}
