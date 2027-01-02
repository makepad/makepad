//! One worker owns the TLS 1.3 session (`BrowserStream`) and both HPACK contexts. The process's
//! socket reactor wakes it on incoming bytes, so it can also wake on a new multiplexed fetch.
//!
//! Every stream has the time limits of its own request. One that stands still is cancelled on the
//! wire (`RST_STREAM`), and its siblings go on.
#![forbid(unsafe_code)]
use crate::timing::micros;
use crate::stream::{take_window, CancelToken, Frame, IncomingBody, StreamHead, StreamResponse};
use crate::{Headers, Host, HttpProtocol, NetError, NetLimits, RawHttpRequest, RawHttpResponse, ResponseMetadata, Url};
use crate::tls_stream::BrowserStream;
use makepad_core_util::reactor::{Interest, SocketReactor, Waker, Watch};
use makepad_os_net::x509;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

mod protocol;
use protocol::{
    Protocol, CONTINUATION, CREDIT_BATCH, DATA, END_HEADERS, END_STREAM, FRAME_SIZE,
    FRAME_SIZE_ERROR, HEADERS, MAX_ID, PUSH_PROMISE, RST_STREAM,
};
pub(crate) use protocol::{request_fields, Tunnel};

/// HTTP/2 settings, receive windows and request framing used by a browser client.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum H2Profile {
    #[default]
    Safari,
    Chromium,
}

impl H2Profile {
    fn settings(self, max_head_bytes: usize) -> [(u16, u32); 4] {
        match self {
            Self::Safari => [(2, 0), (3, 100), (4, self.receive_stream_window()), (9, 1)],
            Self::Chromium => [(1, self.header_table_size() as u32), (2, 0), (4, self.receive_stream_window()), (6, u32::try_from(max_head_bytes).unwrap_or(u32::MAX))],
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
    /// The peer does not answer for the request's origin on a session it shares with another.
    Misdirected,
    /// Either no HEADERS were written or the peer explicitly refused this ID.
    Unprocessed,
    Error(NetError),
}
type Outcome = Result<RawHttpResponse, Failure>;
enum Reply {
    Complete(mpsc::Sender<Outcome>),
    Streaming {
        result: mpsc::Sender<Outcome>,
        chunks: mpsc::Sender<Arc<[u8]>>,
        received: usize,
        /// Pull readers receive the head on `result`, then DATA on `chunks`,
        /// then the trailers or a late failure on `result`. Only they owe credit.
        unread: Option<u32>,
        /// The reader also takes each `103` head on `result`, ahead of the final one.
        hints: bool,
    },
    Tunnel,
}
impl From<mpsc::Sender<Outcome>> for Reply {
    fn from(result: mpsc::Sender<Outcome>) -> Self {
        Self::Complete(result)
    }
}
impl Reply {
    fn is_tunnel(&self) -> bool {
        matches!(self, Self::Tunnel)
    }

    fn pulled(&self) -> bool {
        matches!(self, Self::Streaming { unread: Some(_), .. })
    }

    /// Never runs the reader's callback here: the session's worker only queues the fields.
    fn send_hints(&self, headers: Headers) {
        if let Self::Streaming { result, hints: true, .. } = self {
            let _ = result.send(Ok(RawHttpResponse { status: 103, status_text: None, headers, body: Vec::new() }));
        }
    }

    fn send_head(&self, response: &mut RawHttpResponse) {
        if let Self::Streaming { result, unread: Some(_), .. } = self {
            let _ = result.send(Ok(RawHttpResponse {
                status: response.status, status_text: response.status_text.take(),
                headers: std::mem::take(&mut response.headers), body: Vec::new(),
            }));
        }
    }

    fn body_len(&self, body: &[u8]) -> usize {
        match self {
            Self::Streaming { received, .. } => *received,
            _ => body.len(),
        }
    }

    fn append(&mut self, body: &mut Vec<u8>, bytes: &[u8]) {
        if bytes.is_empty() { return; }
        if let Self::Streaming { chunks, received, unread, .. } = self {
            // Never wait on a sibling's reader. The response limit or the advertised
            // stream window bounds how much can be waiting on this channel.
            *received += bytes.len();
            if let Some(unread) = unread { *unread += bytes.len() as u32; }
            let _ = chunks.send(Arc::from(bytes));
        } else {
            body.extend_from_slice(bytes);
        }
    }

    fn send(&self, response: Outcome) -> Result<(), mpsc::SendError<Outcome>> {
        match self {
            Self::Complete(result) | Self::Streaming { result, .. } => result.send(response),
            Self::Tunnel => Ok(()),
        }
    }
}
struct Request {
    deadline: Option<Instant>,
    cancel: Option<CancelToken>,
    request: RawHttpRequest,
    limits: NetLimits,
    reply: Reply,
    marks: Arc<StreamMarks>,
}
/// What the session worker notes of one stream. It writes these before the frame that completes
/// the response reaches the protocol, so the caller reads them after its reply.
#[derive(Default)]
struct StreamMarks {
    id: AtomicU32,
    /// From the request's HEADERS frame to the first response HEADERS frame.
    ttfb_us: AtomicU32,
    /// From there to the frame that ends the stream.
    download_us: AtomicU32,
    /// The stream's HEADERS, CONTINUATION and DATA frames as received, frame headers included.
    wire_bytes: AtomicUsize,
    /// What the stream waited for too long, if that is how it ended.
    expired: OnceLock<&'static str>,
}
impl StreamMarks {
    fn receive(&self, result: &mpsc::Receiver<Outcome>) -> Outcome {
        result.recv().unwrap_or_else(|_| {
            // GOAWAY may retire the worker while a new request is in its
            // inbox. Only a request without a stream ID is safe to retry.
            if self.id.load(Ordering::Acquire) == 0 { return Err(Failure::Unprocessed); }
            Err(Failure::Error(io::Error::new(io::ErrorKind::UnexpectedEof, "HTTP/2 connection closed").into()))
        }).map_err(|failure| match self.expired.get() {
            Some(&what) => Failure::Error(io::Error::new(io::ErrorKind::TimedOut, what).into()),
            None => failure,
        })
    }
}

/// A partly received or informational header block is not the final head.
#[derive(Clone, Copy)]
enum Waiting { Head, Body, Reader }

/// A stream the worker is still waiting on.
struct Awaited {
    id: u32,
    sent: Instant,
    head: Option<Instant>,
    /// Last request write until the final head, then last body progress.
    moved: Instant,
    header_timeout: Duration,
    idle_timeout: Duration,
    waiting: Waiting,
    marks: Arc<StreamMarks>,
}
impl Awaited {
    /// The instant to give up at; none when that is beyond what the clock can tell.
    fn deadline(&self) -> Option<Instant> {
        self.moved.checked_add(match self.waiting {
            Waiting::Head => self.header_timeout,
            Waiting::Body => self.idle_timeout,
            Waiting::Reader => return None,
        })
    }
}
/// Notes one received frame of a stream. O(open streams).
fn mark(awaited: &mut [Awaited], kind: u8, flags: u8, id: u32, wire: usize) -> Option<usize> {
    let i = awaited.iter().position(|t| t.id == id)?;
    let t = &mut awaited[i];
    if matches!(kind, DATA | HEADERS | CONTINUATION) {
        t.marks.wire_bytes.fetch_add(wire, Ordering::Relaxed);
        if !matches!(t.waiting, Waiting::Head) { t.moved = Instant::now(); }
    }
    if kind == HEADERS && t.head.is_none() {
        t.head = Some(Instant::now());
        t.marks.ttfb_us.store(micros(t.sent.elapsed()), Ordering::Relaxed);
    }
    if (matches!(kind, DATA | HEADERS) && flags & END_STREAM != 0) || kind == RST_STREAM
        || kind == CONTINUATION && flags & END_HEADERS != 0 {
        if let Some(head) = t.head {
            t.marks.download_us.store(micros(head.elapsed()), Ordering::Relaxed);
        }
    }
    Some(i)
}
/// What the clients of a session share: the way to its worker.
struct Session { events: mpsc::Sender<Event> }
impl Drop for Session {
    fn drop(&mut self) { let _ = self.events.send(Event::Close); }
}
/// The worker's own hold on the socket, to wait for it.
struct Readiness {
    /// Goes before the socket that it watches.
    watch: Watch,
    tcp: TcpStream,
}
enum Event {
    Request(Request),
    Cancel(Arc<StreamMarks>),
    Taken { id: u32, bytes: u32 },
    /// The socket has something to read, or has ended.
    Readable,
    /// The last client is gone, and the session is idle: the worker says goodbye.
    Close,
}

/// Whom a session's peer proved to be in a full Web PKI handshake: the host it was dialed as, and
/// the leaf certificate, whose other names it may answer for as well.
struct Identity { host: String, leaf: Vec<u8> }

#[derive(Clone)]
pub(crate) struct Client {
    identity: Option<Arc<Identity>>,
    conn_id: u64,
    peer_ip: IpAddr,
    tls_version: u16,
    tls_cipher: u16,
    accepting: Arc<AtomicBool>,
    session: Arc<Session>,
}
impl Client {
    pub(crate) fn peer_ip(&self) -> IpAddr { self.peer_ip }

    pub(crate) fn conn_id(&self) -> u64 { self.conn_id }

    /// The session of a peer verified as `host` under the Web PKI by its certificate `leaf`.
    pub(crate) fn verified(mut self, host: &str, leaf: Vec<u8>) -> Self {
        self.identity = Some(Arc::new(Identity { host: host.into(), leaf }));
        self
    }

    /// Whether the peer's verified certificate is also good for `host` at `now`.
    pub(crate) fn vouches_for(&self, host: &str, now: u64) -> bool {
        let Some(identity) = &self.identity else { return false };
        x509::parse_cert(&identity.leaf).is_ok_and(|leaf| {
            (leaf.not_before..=leaf.not_after).contains(&now) && x509::verify_hostname(&leaf, host).is_ok()
        })
    }

    /// Whether `status` answers for a session dialed as another host than `url`'s: such a `421`
    /// speaks of the session, not of the resource.
    pub(crate) fn refuses(&self, url: &Url, status: u16) -> bool {
        let (421, Some(Host::Domain(host)), Some(identity)) = (status, url.host(), &self.identity) else { return false };
        !identity.host.eq_ignore_ascii_case(host)
    }

    pub(crate) fn accepting(&self) -> bool {
        self.accepting.load(Ordering::Acquire)
    }

    pub(crate) fn start(socket: BrowserStream) -> Result<Self, NetError> {
        Self::start_protocol(socket, Protocol::new(), NetLimits::default().max_head_bytes)
    }

    pub(crate) fn start_with_profile(socket: BrowserStream, profile: H2Profile, max_head_bytes: usize) -> Result<Self, NetError> {
        Self::start_protocol(socket, Protocol::with_profile(profile), max_head_bytes)
    }

    fn start_protocol(mut socket: BrowserStream, mut protocol: Protocol, max_head_bytes: usize) -> Result<Self, NetError> {
        let (tls_version, tls_cipher) = socket.tls_info();
        let peer_ip = socket.peer_ip()?;
        let tcp = socket.try_clone_tcp()?;
        let mut preface = Vec::new();
        protocol.preface(&mut preface, max_head_bytes)?;
        socket.write_all(&preface)?;
        socket.flush()?;

        let (events, incoming) = mpsc::channel();
        let peer = events.clone();
        let watch = SocketReactor::shared()?.watch(&tcp, Waker::notify(move || { let _ = peer.send(Event::Readable); }));
        let readiness = Readiness { watch, tcp };
        let accepting = Arc::new(AtomicBool::new(true));
        let running = accepting.clone();
        thread::Builder::new()
            .name("http2-session".into())
            .spawn(move || {
                let mut pending = VecDeque::new();
                let result = run(
                    &mut socket,
                    readiness,
                    &mut protocol,
                    &mut pending,
                    incoming,
                    &running,
                );
                running.store(false, Ordering::Release);
                if let Err(cause) = result {
                    for reply in protocol
                        .into_replies()
                        .chain(pending.into_iter().map(|r| r.reply))
                    {
                        let _ = reply.send(Err(Failure::Error(cause.for_observer())));
                    }
                }
                socket.shutdown();
            })?;
        Ok(Self { identity: None, accepting, session: Arc::new(Session { events }), conn_id: crate::diag::next_conn_id(), peer_ip, tls_version, tls_cipher })
    }

    /// One request on a new stream of this session. `metadata` takes what the worker measured:
    /// the stream's time to first byte, download time and received bytes.
    pub(crate) fn round_trip_timed(
        &self,
        request: &RawHttpRequest,
        limits: &NetLimits,
        metadata: Option<&mut ResponseMetadata>,
        on_chunk: &mut Option<&mut dyn FnMut(&[u8])>,
        cancel: Option<&CancelToken>,
    ) -> Result<RawHttpResponse, Failure> {
        if !self.accepting() {
            return Err(Failure::Unprocessed);
        }
        let marks = Arc::<StreamMarks>::default();
        let (sender, result) = mpsc::channel();
        let (reply, chunks) = if let Some(callback) = on_chunk {
            let (chunks, arriving) = mpsc::channel();
            (Reply::Streaming { result: sender, chunks, received: 0, unread: None, hints: false }, Some((callback, arriving)))
        } else {
            (Reply::Complete(sender), None)
        };
        self.session.events
            .send(Event::Request(Request {
                deadline: Instant::now().checked_add(limits.header_timeout),
                cancel: cancel.cloned(),
                request: request.clone(),
                limits: limits.clone(),
                reply,
                marks: marks.clone(),
            }))
            .map_err(|_| Failure::Unprocessed)?;
        let _registration = cancel.map(|c| self.interrupt(c, &marks));
        // The request thread alone runs the observer and assembles the final
        // response. Dropping Reply closes the channel after the last chunk.
        let mut body = Vec::new();
        if let Some((callback, chunks)) = chunks {
            while let Ok(chunk) = chunks.recv() {
                let seen = body.len();
                body.extend_from_slice(&chunk);
                chunks.try_iter().for_each(|chunk| body.extend_from_slice(&chunk));
                callback(&body[seen..]);
            }
        }
        let mut response = marks.receive(&result)?;
        // An observer that saw the refusal's body cannot take another answer's.
        if body.is_empty() && self.refuses(&request.url, response.status) { return Err(Failure::Misdirected); }
        if !body.is_empty() { response.body = body; }
        if let Some(meta) = metadata {
            meta.peer_ip = Some(self.peer_ip);
            self.record(&marks, &mut meta.timing);
        }
        Ok(response)
    }

    // Tag the exchange even while it waits for a stream ID. Sending a
    // cancellation must never block the caller or close the TLS socket.
    fn interrupt(&self, cancel: &CancelToken, marks: &Arc<StreamMarks>) -> Arc<dyn Fn() + Send + Sync> {
        let (events, tag) = (self.session.events.clone(), marks.clone());
        cancel.on_cancel(move || { let _ = events.send(Event::Cancel(tag.clone())); })
    }

    fn record(&self, marks: &StreamMarks, timing: &mut crate::NetTiming) {
        timing.ttfb_us = marks.ttfb_us.load(Ordering::Relaxed);
        timing.download_us = marks.download_us.load(Ordering::Relaxed);
        timing.transfer_bytes = marks.wire_bytes.load(Ordering::Relaxed);
        timing.conn_id = self.conn_id;
        timing.tls_version = self.tls_version;
        timing.tls_cipher = self.tls_cipher;
        timing.protocol = HttpProtocol::Http2;
    }

    pub(crate) fn round_trip_stream(
        &self, request: &RawHttpRequest, limits: &NetLimits, window: usize, cancel: CancelToken, timing: &mut crate::NetTiming,
        hints: Option<&crate::stream::EarlyHints>,
    ) -> Result<StreamResponse, Failure> {
        if !self.accepting() { return Err(Failure::Unprocessed); }
        let marks = Arc::<StreamMarks>::default();
        let (sender, result) = mpsc::channel();
        let (chunks, arriving) = mpsc::channel();
        let reply = Reply::Streaming { result: sender, chunks, received: 0, unread: Some(0), hints: hints.is_some() };
        self.session.events.send(Event::Request(Request {
            deadline: Instant::now().checked_add(limits.header_timeout),
            cancel: Some(cancel.clone()),
            request: request.clone(), limits: limits.clone(), reply, marks: marks.clone(),
        })).map_err(|_| Failure::Unprocessed)?;
        let registration = self.interrupt(&cancel, &marks);
        let response = loop {
            match (marks.receive(&result), hints) {
                (Ok(early), Some(hints)) if early.status == 103 => hints(&early.headers),
                (response, _) => break response,
            }
        };
        cancel.check().map_err(Failure::Error)?;
        let RawHttpResponse { status, status_text, headers, .. } = response?;
        if self.refuses(&request.url, status) {
            // Ends this stream alone: the request goes on elsewhere.
            let _ = self.session.events.send(Event::Cancel(marks));
            return Err(Failure::Misdirected);
        }
        let head = StreamHead { status, status_text, headers, peer_ip: Some(self.peer_ip) };
        self.record(&marks, timing);
        // DATA may already be buffered by the time the caller sees the head.
        timing.download_us = 0;
        timing.transfer_bytes = crate::timing::header_bytes(&head.headers);
        let id = marks.id.load(Ordering::Relaxed);
        let client = self.clone();
        let (mut partial, mut taken) = (None, 0);
        let body = IncomingBody::new(cancel, move || {
            let _keep = &registration;
            let (chunk, mut offset) = if let Some(rest) = partial.take() {
                rest
            } else {
                let arrived = arriving.try_recv().or_else(|_| {
                    if taken != 0 {
                        let _ = client.session.events.send(Event::Taken { id, bytes: std::mem::take(&mut taken) });
                    }
                    arriving.recv()
                });
                let Ok(next) = arrived else {
                    return match marks.receive(&result) {
                        Ok(end) => Ok(Frame::End(end.headers)),
                        Err(Failure::Error(error)) => Err(error),
                        Err(Failure::Unprocessed | Failure::Misdirected) => Err(NetError::PrematureEof),
                    };
                };
                (next, 0)
            };
            // Move a whole DATA frame directly to the reader. Retain the
            // frame only when the requested window splits it.
            let bytes = if chunk.len() <= window {
                chunk
            } else {
                let bytes = take_window(&chunk, &mut offset, window);
                if offset < chunk.len() { partial = Some((chunk, offset)); }
                bytes
            };
            taken += bytes.len() as u32;
            if taken >= CREDIT_BATCH {
                let _ = client.session.events.send(Event::Taken { id, bytes: std::mem::take(&mut taken) });
            }
            Ok(Frame::Data(bytes))
        });
        Ok(StreamResponse { head, body })
    }

    pub(crate) fn retire(&self) {
        self.accepting.store(false, Ordering::Release);
    }
}

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Retain partial frame headers and payloads across reads. The largest
/// incomplete prefix is bounded by the advertised maximum frame size.
#[derive(Default)]
struct Frames {
    partial: Vec<u8>,
    /// The protocol takes a frame of any kind next: the peer's SETTINGS have come, and no header
    /// block is open.
    between: bool,
}
impl Frames {
    fn feed(
        &mut self,
        data: &[u8],
        protocol: &mut Protocol,
        output: &mut Vec<u8>,
        awaited: &mut Vec<Awaited>,
    ) -> Result<(), NetError> {
        self.partial.extend_from_slice(data);
        let mut offset = 0;
        while self.partial.len() - offset >= 9 {
            let f = &self.partial[offset..];
            let length = u32::from_be_bytes([0, f[0], f[1], f[2]]) as usize;
            if length > FRAME_SIZE {
                // GOAWAY(FRAME_SIZE_ERROR), last peer-initiated stream = 0.
                protocol::send_goaway(output, 0, FRAME_SIZE_ERROR)?;
                return Err(NetError::InvalidHttp("oversized HTTP/2 frame"));
            }
            if f.len() - 9 < length {
                break;
            }
            let id = frame_stream(f).unwrap();
            let index = mark(awaited, f[3], f[4], id, 9 + length);
            protocol.frame(output, f[3], f[4], id, &f[9..9 + length])?;
            // END_STREAM can precede the final CONTINUATION. Keep the deadline
            // until the protocol actually releases this stream.
            if let Some(i) = index {
                if let Some(waiting) = protocol.waiting_for(id) {
                    if matches!(awaited[i].waiting, Waiting::Head) && !matches!(waiting, Waiting::Head) {
                        awaited[i].moved = Instant::now();
                    }
                    awaited[i].waiting = waiting;
                } else {
                    awaited.swap_remove(i);
                }
            }
            // HEADERS, PUSH_PROMISE or CONTINUATION without END_HEADERS.
            self.between = !(matches!(f[3], HEADERS | PUSH_PROMISE | CONTINUATION) && f[4] & END_HEADERS == 0);
            offset += 9 + length;
        }
        self.partial.drain(..offset);
        Ok(())
    }
}

/// The stream of the first frame in `output`, if there is one.
fn frame_stream(output: &[u8]) -> Option<u32> {
    let id = output.get(5..9)?;
    Some(u32::from_be_bytes(id.try_into().unwrap()) & MAX_ID)
}

/// Cancels the streams that stood still for too long, on the wire and for those who wait.
fn expire(
    awaited: &mut Vec<Awaited>, frames: &Frames, protocol: &mut Protocol, output: &mut Vec<u8>,
) -> Result<(), NetError> {
    let now = Instant::now();
    while let Some(i) = awaited.iter().position(|t| t.deadline().is_some_and(|at| at <= now)) {
        // The peer broke off where nothing else can follow: no other stream can move either.
        if !frames.between { return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP/2 peer stalled").into()); }
        let t = awaited.swap_remove(i);
        let _ = t.marks.expired.set(if matches!(t.waiting, Waiting::Head) { "no response head in time" } else { "the response stalled" });
        protocol.cancel(output, t.id)?;
    }
    Ok(())
}

fn run(
    socket: &mut BrowserStream,
    readiness: Readiness,
    protocol: &mut Protocol,
    pending: &mut VecDeque<Request>,
    incoming: mpsc::Receiver<Event>,
    accepting: &AtomicBool,
) -> Result<(), NetError> {
    let mut input = [0; FRAME_SIZE];
    let mut frames = Frames::default();
    let mut output = Vec::new();
    let mut awaited: Vec<Awaited> = Vec::new();
    // Once ready, drain to WouldBlock. The next turn can accept work and
    // service deadlines between records without arming the socket's watch.
    enum Input { Arm, Watching, Ready }
    let mut input_state = if socket.buffered() != 0 { Input::Ready } else { Input::Arm };
    let mut last_busy = Instant::now();
    let mut queue_deadline = None;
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
        // A peer may forbid new streams while all open streams wait
        // for their readers. A queued request still has its own deadline.
        if pending.is_empty() {
            queue_deadline = None;
        } else if queue_deadline.is_some_and(|at| at <= Instant::now()) {
            let now = Instant::now();
            pending.retain(|r| {
                if r.deadline.is_none_or(|at| at > now) { return true; }
                let cause = io::Error::new(io::ErrorKind::TimedOut, "no HTTP/2 stream available in time");
                let _ = r.reply.send(Err(Failure::Error(cause.into())));
                false
            });
            queue_deadline = pending.iter().filter_map(|r| r.deadline).min();
        }
        let mut progressed = false;
        if protocol.can_open() {
            if let Some(r) = pending.pop_front() {
                // A cancellation can be queued behind the SETTINGS event
                // which just freed a stream. Check before writing HEADERS.
                if r.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                    let _ = r.reply.send(Err(Failure::Error(NetError::Aborted)));
                    continue;
                }
                let at = output.len();
                let NetLimits { header_timeout, idle_progress_timeout: idle_timeout, .. } = r.limits;
                protocol.open(&mut output, r.request, r.limits, r.reply)?;
                // A stream that opened wrote its HEADERS frame at `at`.
                if let Some(id) = frame_stream(&output[at..]) {
                    let now = Instant::now();
                    r.marks.id.store(id, Ordering::Release);
                    awaited.push(Awaited { id, sent: now, head: None, moved: now, header_timeout, idle_timeout, waiting: Waiting::Head, marks: r.marks });
                }
                progressed = true;
            }
        }
        if !protocol.active() {
            awaited.clear();
        }
        let at = output.len();
        progressed |= protocol.write_data(&mut output)?;
        if let Some(id) = frame_stream(&output[at..]) {
            if let Some(t) = awaited.iter_mut().find(|t| t.id == id) { t.moved = Instant::now(); }
        }
        expire(&mut awaited, &frames, protocol, &mut output)?;
        if !output.is_empty() {
            socket.write_all(&output)?;
            socket.flush()?;
            output.clear();
        }

        if matches!(input_state, Input::Arm) {
            readiness.watch.arm(Interest::Read)?;
            input_state = Input::Watching;
        }
        let busy = protocol.active() || !pending.is_empty();
        let event = if progressed || matches!(input_state, Input::Ready) {
            incoming.try_recv().ok()
        } else {
            // Idle PING or SETTINGS frames do not keep an unused origin alive.
            let wait = if busy {
                let next = awaited.iter().filter_map(Awaited::deadline).chain(queue_deadline).min();
                next.map_or(Duration::MAX, |at| at.saturating_duration_since(Instant::now()))
            } else {
                IDLE_TIMEOUT.saturating_sub(last_busy.elapsed())
            };
            match incoming.recv_timeout(wait) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) if busy => None,
                Err(_) => return Ok(()),
            }
        };
        if protocol.active() || (busy && progressed) {
            last_busy = Instant::now();
        }
        match event {
            Some(Event::Request(r)) => {
                if accepting.load(Ordering::Acquire) {
                    queue_deadline = queue_deadline.into_iter().chain(r.deadline).min();
                    crate::http::queue_request(pending, r, |r| &r.request);
                } else {
                    let _ = r.reply.send(Err(Failure::Unprocessed));
                }
            }
            Some(Event::Cancel(tag)) => {
                if let Some(i) = pending.iter().position(|r| Arc::ptr_eq(&r.marks, &tag)) {
                    let _ = pending.remove(i).unwrap().reply.send(Err(Failure::Error(NetError::Aborted)));
                } else {
                    let id = tag.id.load(Ordering::Relaxed);
                    if let Some(i) = awaited.iter().position(|t| t.id == id) { awaited.swap_remove(i); }
                    protocol.cancel(&mut output, id)?;
                }
            }
            Some(Event::Taken { id, bytes }) => {
                protocol.taken(&mut output, id, bytes)?;
                if let Some(t) = awaited.iter_mut().find(|t| t.id == id) {
                    t.waiting = protocol.waiting_for(id).unwrap_or(Waiting::Body);
                    t.moved = Instant::now();
                }
            }
            Some(Event::Readable) => input_state = Input::Ready,
            Some(Event::Close) => return Ok(()),
            None => (),
        }
        if matches!(input_state, Input::Ready) {
            // A readable TCP socket may contain only part of a TLS record or a
            // session ticket. Yield to queued requests until plaintext is ready.
            let n = if socket.buffered() != 0 {
                socket.read(&mut input)?
            } else {
                readiness.tcp.set_nonblocking(true)?;
                let result = socket.read(&mut input);
                readiness.tcp.set_nonblocking(false)?;
                match result {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        input_state = Input::Arm;
                        continue
                    }
                    result => result?,
                }
            };
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            if let Err(err) = frames.feed(&input[..n], protocol, &mut output, &mut awaited) {
                let _ = socket.write_all(&output);
                let _ = socket.flush();
                return Err(err);
            }
        }
    }
}
