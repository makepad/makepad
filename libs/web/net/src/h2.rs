//! One worker owns the TLS session and both HPACK contexts. A socket watcher
//! wakes it on incoming bytes, so it can also wake on a new multiplexed fetch.
use crate::{NetError, NetLimits, RawHttpRequest, RawHttpResponse};
use makepad_network::SocketStream;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

mod protocol;
use protocol::Protocol;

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
}
enum Event {
    Request(Request),
    Readable(io::Result<usize>),
}

#[derive(Clone)]
pub(crate) struct Client {
    events: mpsc::SyncSender<Event>,
    accepting: Arc<AtomicBool>,
}
impl Client {
    pub(crate) fn accepting(&self) -> bool {
        self.accepting.load(Ordering::Acquire)
    }

    pub(crate) fn start(mut socket: SocketStream) -> Result<Self, NetError> {
        let tcp = Arc::new(socket.try_clone_tcp()?);
        let readiness = tcp.clone();
        let mut protocol = Protocol::new();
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
        Ok(Self { events, accepting })
    }

    pub(crate) fn round_trip(
        &self,
        request: &RawHttpRequest,
        limits: &NetLimits,
    ) -> Result<RawHttpResponse, Failure> {
        if !self.accepting() {
            return Err(Failure::Unprocessed);
        }
        let (reply, result) = mpsc::channel();
        self.events
            .send(Event::Request(Request {
                request: request.clone(),
                limits: limits.clone(),
                reply,
            }))
            .map_err(|_| Failure::Unprocessed)?;
        result.recv().map_err(|_| {
            Failure::Error(
                io::Error::new(io::ErrorKind::UnexpectedEof, "HTTP/2 connection closed").into(),
            )
        })?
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
            protocol.frame(output, f[3], f[4], id, &f[9..9 + length])?;
            offset += 9 + length;
        }
        self.0.drain(..offset);
        Ok(())
    }
}

fn run(
    socket: &mut SocketStream,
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
                protocol.open(&mut output, r.request, r.limits, r.reply)?;
                progressed = true;
            }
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
            if let Err(err) = frames.feed(&input[..n], protocol, &mut output) {
                let _ = socket.write_all(&output);
                let _ = socket.flush();
                return Err(err);
            }
        }
    }
}
