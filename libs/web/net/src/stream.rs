//! Pull bodies for network workers. Transport bytes have transfer framing removed.
//! A decoder can feed a pipe and report a late error after any number of chunks.
#![forbid(unsafe_code)]

use crate::{Headers, NetError, NetLimits, RawHttpRequest, RawHttpResponse, Url};
use makepad_compact_str::CompactStr;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, Weak};

type Wake = dyn Fn() + Send + Sync;

#[derive(Default)]
struct Cancellation {
    cancelled: AtomicBool,
    listeners: Mutex<Vec<Weak<Wake>>>,
}

/// Clones signal the same operation. Retain the registration while a wait can block.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<Cancellation>);

impl CancelToken {
    pub fn new() -> Self { Self::default() }

    pub fn is_cancelled(&self) -> bool { self.0.cancelled.load(Ordering::Acquire) }

    pub fn cancel(&self) {
        if self.0.cancelled.swap(true, Ordering::AcqRel) { return; }
        let listeners = std::mem::take(&mut *self.0.listeners.lock().unwrap());
        for listener in listeners {
            if let Some(wake) = listener.upgrade() { wake(); }
        }
    }

    /// Registration races safely with cancellation. Callbacks run outside the registry lock.
    #[must_use]
    pub fn on_cancel(&self, wake: impl Fn() + Send + Sync + 'static) -> Arc<dyn Fn() + Send + Sync> {
        let wake: Arc<Wake> = Arc::new(wake);
        let mut listeners = self.0.listeners.lock().unwrap();
        if self.is_cancelled() {
            drop(listeners);
            wake();
        } else {
            listeners.retain(|w| w.strong_count() != 0);
            listeners.push(Arc::downgrade(&wake));
        }
        wake
    }

    pub(crate) fn check(&self) -> Result<(), NetError> {
        if self.is_cancelled() { Err(NetError::Aborted) } else { Ok(()) }
    }
}

#[derive(Clone)]
pub(crate) enum Frame {
    Data(Arc<[u8]>),
    End(Headers),
}

/// Copy at most one window from the current chunk, advancing the consumer cursor.
pub(crate) fn take_window(chunk: &[u8], offset: &mut usize, window: usize) -> Arc<[u8]> {
    let end = offset.saturating_add(window).min(chunk.len());
    let bytes = Arc::from(&chunk[*offset..end]);
    *offset = end;
    bytes
}

type Pull = Box<dyn FnMut() -> Result<Frame, NetError> + Send>;

/// A single owner pulls nonempty chunks. Only a successful end makes trailers
/// available. Dropping an unfinished reader cancels its producer.
pub struct IncomingBody {
    pull: Option<Pull>,
    cancel: CancelToken,
    trailers: Option<Headers>,
    timing: Option<crate::NetTiming>,
    buffered_len: Option<usize>,
}

impl IncomingBody {
    pub(crate) fn new(cancel: CancelToken, pull: impl FnMut() -> Result<Frame, NetError> + Send + 'static) -> Self {
        Self { pull: Some(Box::new(pull)), cancel, trailers: None, timing: None, buffered_len: None }
    }

    /// The complete body is already available in one transport window.
    /// Live streams and truncated responses never advertise completion.
    pub fn buffered_len(&self) -> Option<usize> { self.buffered_len }

    /// The transport phases through the final response head, before pulling the body.
    pub fn head_timing(&self) -> Option<crate::NetTiming> { self.timing }

    pub(crate) fn with_timing(mut self, timing: crate::NetTiming) -> Self {
        self.timing = Some(timing);
        self
    }

    /// A single producer can queue at most `window` bytes of nonempty data.
    /// Credit is returned on pull, independently of the size of the whole transfer.
    pub fn pipe(window: usize, cancel: CancelToken) -> Result<(BodyWriter, Self), NetError> {
        check_window(window)?;
        let credit = Arc::new(AtomicUsize::new(window));
        let (send, receive) = mpsc::channel();
        let (wake, ready) = mpsc::sync_channel(1);
        let sender = send.clone();
        let notify = wake.clone();
        let registration = cancel.on_cancel(move || {
            let _ = notify.try_send(());
            let _ = sender.send(Err(NetError::Aborted));
        });
        let writer = BodyWriter { send, ready, credit: credit.clone(), cancel: cancel.clone(), finished: false };
        let body = Self::new(cancel, move || {
            let _keep = &registration;
            let frame = receive.recv().map_err(|_| NetError::PrematureEof)??;
            if let Frame::Data(bytes) = &frame {
                credit.fetch_add(bytes.len(), Ordering::Release);
                let _ = wake.try_send(());
            }
            Ok(frame)
        });
        Ok((writer, body))
    }

    pub fn cancel_token(&self) -> CancelToken { self.cancel.clone() }

    pub fn next_chunk(&mut self) -> Result<Option<Arc<[u8]>>, NetError> {
        if self.trailers.is_some() { return Ok(None); }
        if self.cancel.is_cancelled() {
            self.pull = None;
            return Err(NetError::Aborted);
        }
        let mut pull = self.pull.take().ok_or(NetError::PrematureEof)?;
        let frame = pull();
        self.cancel.check()?;
        match frame? {
            Frame::Data(bytes) => {
                self.pull = Some(pull);
                Ok(Some(bytes))
            }
            Frame::End(trailers) => {
                self.trailers = Some(trailers);
                Ok(None)
            }
        }
    }

    pub fn trailers(&self) -> Option<&Headers> { self.trailers.as_ref() }

    pub fn collect_bounded(&mut self, limit: usize) -> Result<Vec<u8>, NetError> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.next_chunk()? {
            if chunk.len() > limit - bytes.len() {
                self.cancel.cancel();
                self.pull = None;
                return Err(NetError::ResponseTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// The faster branch can lead by one source chunk. Dropping either branch
    /// releases the other. Only losing both cancels the source.
    pub fn tee(self) -> (Self, Self) {
        let upstream = self.cancel.clone();
        let shared = Arc::new(Tee {
            upstream: upstream.clone(),
            state: Mutex::new(TeeState { source: Some(self), pending: None, open: [true; 2] }),
            changed: Condvar::new(),
        });
        let branch = |index: usize| {
            let cancel = CancelToken::new();
            let token = cancel.clone();
            let abort = upstream.on_cancel(move || token.cancel());
            let pair = shared.clone();
            let detach = cancel.on_cancel(move || pair.close(index));
            let pair = shared.clone();
            let token = cancel.clone();
            Self::new(cancel, move || {
                let _keep = (&abort, &detach);
                pair.pull(index, &token)
            })
        };
        (branch(0), branch(1))
    }
}

impl Drop for IncomingBody {
    fn drop(&mut self) {
        if self.pull.is_some() { self.cancel.cancel(); }
    }
}

/// Producer for a body pipe. Use `try_write` on an event loop or `write` on a
/// worker. A producer disappearing without an explicit end is a truncated body.
pub struct BodyWriter {
    send: mpsc::Sender<Result<Frame, NetError>>,
    ready: mpsc::Receiver<()>,
    credit: Arc<AtomicUsize>,
    cancel: CancelToken,
    finished: bool,
}

impl BodyWriter {
    /// Returns the accepted prefix length, zero when out of credit.
    pub fn try_write(&mut self, bytes: &[u8]) -> Result<usize, NetError> {
        self.cancel.check()?;
        let n = self.credit.load(Ordering::Acquire).min(bytes.len());
        if n != 0 {
            self.credit.fetch_sub(n, Ordering::AcqRel);
            self.send.send(Ok(Frame::Data(Arc::from(&bytes[..n])))).map_err(|_| NetError::Aborted)?;
        }
        Ok(n)
    }

    pub fn write(&mut self, mut bytes: &[u8]) -> Result<(), NetError> {
        while !bytes.is_empty() {
            let n = self.try_write(bytes)?;
            if n == 0 { self.ready.recv().map_err(|_| NetError::Aborted)?; }
            bytes = &bytes[n..];
        }
        Ok(())
    }

    pub fn finish(mut self, trailers: Headers) -> Result<(), NetError> {
        self.cancel.check()?;
        self.finished = true;
        self.send.send(Ok(Frame::End(trailers))).map_err(|_| NetError::Aborted)
    }

    pub fn fail(mut self, error: NetError) {
        self.finished = true;
        let _ = self.send.send(Err(error));
    }
}

impl Drop for BodyWriter {
    fn drop(&mut self) {
        if !self.finished { let _ = self.send.send(Err(NetError::PrematureEof)); }
    }
}

struct Tee {
    upstream: CancelToken,
    state: Mutex<TeeState>,
    changed: Condvar,
}
struct TeeState {
    source: Option<IncomingBody>,
    pending: Option<(usize, Result<Frame, NetError>)>,
    open: [bool; 2],
}

impl Tee {
    fn close(&self, index: usize) {
        let mut state = self.state.lock().unwrap();
        state.open[index] = false;
        if state.pending.as_ref().is_some_and(|(to, _)| *to == index) { state.pending = None; }
        let last = !state.open[1 - index];
        drop(state);
        self.changed.notify_all();
        if last { self.upstream.cancel(); }
    }

    fn pull(&self, index: usize, cancel: &CancelToken) -> Result<Frame, NetError> {
        let mut state = self.state.lock().unwrap();
        let mut source = loop {
            cancel.check()?;
            if state.pending.as_ref().is_some_and(|(to, _)| *to == index) {
                let (_, frame) = state.pending.take().unwrap();
                self.changed.notify_all();
                return frame;
            }
            if state.pending.is_none() {
                if let Some(source) = state.source.take() { break source; }
            }
            state = self.changed.wait(state).unwrap();
        };
        // Transfer ownership across the blocking read. Neither branch holds the
        // handoff lock during I/O or while invoking a cancellation callback.
        drop(state);
        let frame = match source.next_chunk() {
            Ok(Some(bytes)) => Ok(Frame::Data(bytes)),
            Ok(None) => Ok(Frame::End(source.trailers.take().unwrap())),
            Err(error) => Err(error),
        };
        let other = match &frame {
            Ok(frame) => Ok(frame.clone()),
            Err(error) => Err(error.for_observer()),
        };
        let mut state = self.state.lock().unwrap();
        state.source = Some(source);
        if state.open[1 - index] { state.pending = Some((1 - index, other)); }
        self.changed.notify_all();
        frame
    }
}

fn check_window(window: usize) -> Result<(), NetError> {
    if window == 0 { Err(NetError::InvalidHttp("empty body window")) } else { Ok(()) }
}

pub enum OutgoingBody {
    Bytes(Arc<[u8]>),
    Stream(IncomingBody),
}

impl Default for OutgoingBody {
    fn default() -> Self { Self::Bytes(Arc::default()) }
}

impl OutgoingBody {
    /// Save this before dispatch moves the upload into the transport.
    pub fn replayability(&self) -> Replayability {
        match self {
            Self::Bytes(bytes) => Replayability::Replayable(bytes.clone()),
            Self::Stream(_) => Replayability::OneShot,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Replayability {
    Replayable(Arc<[u8]>),
    OneShot,
}

impl Replayability {
    /// Returns the next method and body. A method rewrite discards the upload.
    pub fn for_redirect(&self, method: &str, status: u16) -> Result<(CompactStr, OutgoingBody), NetError> {
        if status == 303 && method != "HEAD" || matches!(status, 301 | 302) && method == "POST" {
            return Ok(("GET".into(), OutgoingBody::default()));
        }
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            return Err(NetError::InvalidHttp("not a redirect"));
        }
        match self {
            Self::Replayable(bytes) => Ok((method.into(), OutgoingBody::Bytes(bytes.clone()))),
            Self::OneShot => Err(NetError::InvalidHttp("upload cannot be replayed")),
        }
    }
}

/// Takes the fields of each `103 Early Hints` response (RFC 8297) as it arrives, on the thread
/// that waits for the final response: never on a connection's own worker.
pub type EarlyHints = Arc<dyn Fn(&Headers) + Send + Sync>;

pub struct StreamRequest {
    pub method: CompactStr,
    pub url: Url,
    pub headers: Headers,
    pub body: OutgoingBody,
    pub limits: NetLimits,
    /// Maximum bytes per pull, independent of the buffered collector limit.
    pub window: usize,
    /// Socket transports report the interim `103` responses here, before the final head.
    pub on_early_hints: Option<EarlyHints>,
}

impl StreamRequest {
    pub fn new(method: impl Into<CompactStr>, url: Url) -> Self {
        Self {
            method: method.into(), url, headers: Vec::new(), body: OutgoingBody::default(),
            limits: NetLimits::default(), window: 16 * 1024, on_early_hints: None,
        }
    }

    pub(crate) fn split(self) -> Result<(RawHttpRequest, OutgoingBody, NetLimits, usize), NetError> {
        check_window(self.window)?;
        let head = RawHttpRequest { method: self.method, url: self.url, headers: self.headers, body: Vec::new() };
        Ok((head, self.body, self.limits, self.window))
    }

    pub(crate) fn buffered(self, cancel: CancelToken, transport: &(impl crate::NetTransport + ?Sized)) -> Result<StreamResponse, NetError> {
        cancel.check()?;
        let (mut req, body, limits, window) = self.split()?;
        req.body = match body {
            OutgoingBody::Bytes(bytes) => bytes.to_vec(),
            OutgoingBody::Stream(mut upload) => {
                let token = upload.cancel_token();
                let _abort = cancel.on_cancel(move || token.cancel());
                upload.collect_bounded(limits.max_body_bytes)?
            }
        };
        cancel.check()?;
        let result = transport.round_trip_streaming(&req, &limits, &mut |_| {});
        cancel.check()?;
        let (response, peer_ip, mut truncated) = match result {
            Ok((response, meta)) => (response, meta.peer_ip, false),
            Err(NetError::Truncated(partial)) => (*partial, None, true),
            Err(error) => return Err(error),
        };
        let RawHttpResponse { status, status_text, headers, mut body } = response;
        crate::http::check_headers(&headers, &limits)?;
        if body.len() > limits.max_body_bytes { return Err(NetError::ResponseTooLarge); }
        if req.method != "HEAD" && !matches!(status, 204 | 304) {
            truncated |= crate::fetch::trim_to_length(&headers, &mut body)?;
        }
        let buffered_len = (!truncated && body.len() <= window).then_some(body.len());
        let mut offset = 0;
        let mut reader = IncomingBody::new(cancel, move || {
            if offset == body.len() {
                return if truncated { Err(NetError::PrematureEof) } else { Ok(Frame::End(Vec::new())) };
            }
            Ok(Frame::Data(take_window(&body, &mut offset, window)))
        });
        reader.buffered_len = buffered_len;
        Ok(StreamResponse { head: StreamHead { status, status_text, headers, peer_ip }, body: reader })
    }
}

#[derive(Clone, Debug)]
pub struct StreamHead {
    pub status: u16,
    pub status_text: Option<CompactStr>,
    pub headers: Headers,
    pub peer_ip: Option<IpAddr>,
}

pub struct StreamResponse {
    pub head: StreamHead,
    pub body: IncomingBody,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthStage {
    PreDispatch,
    Endpoint,
    Connection,
    Response,
    Integrity,
    Cache,
    Publishable,
    NotCacheable,
    Denied,
}

#[derive(Debug)]
pub struct AuthorizedHop {
    pub url: Url,
    pub endpoint: Option<IpAddr>,
    pub reused: Option<bool>,
}

/// Owned by the policy caller across hops. A decision is supplied by the
/// browser at each boundary. A denial is terminal, even on a reused connection.
#[derive(Debug)]
pub struct RequestAuthRecord {
    hops: Vec<AuthorizedHop>,
    stage: AuthStage,
}

impl RequestAuthRecord {
    pub fn new(url: Url) -> Self {
        Self {
            hops: vec![AuthorizedHop { url, endpoint: None, reused: None }],
            stage: AuthStage::PreDispatch,
        }
    }

    pub fn stage(&self) -> AuthStage { self.stage }
    pub fn hops(&self) -> &[AuthorizedHop] { &self.hops }

    fn advance(&mut self, from: AuthStage, to: AuthStage, allowed: bool) -> Result<(), NetError> {
        if self.stage != from { return Err(NetError::InvalidHttp("request policy out of order")); }
        if !allowed {
            self.stage = AuthStage::Denied;
            return Err(NetError::InvalidHttp("request blocked by policy"));
        }
        self.stage = to;
        Ok(())
    }

    pub fn dispatch(&mut self, allowed: bool) -> Result<(), NetError> {
        self.advance(AuthStage::PreDispatch, AuthStage::Endpoint, allowed)
    }

    pub fn endpoint(&mut self, ip: IpAddr, allowed: bool) -> Result<(), NetError> {
        self.advance(AuthStage::Endpoint, AuthStage::Connection, allowed)?;
        self.hops.last_mut().unwrap().endpoint = Some(ip);
        Ok(())
    }

    pub fn connection(&mut self, reused: bool, allowed: bool) -> Result<(), NetError> {
        self.advance(AuthStage::Connection, AuthStage::Response, allowed)?;
        self.hops.last_mut().unwrap().reused = Some(reused);
        Ok(())
    }

    pub fn redirect(&mut self, url: Url, allowed: bool) -> Result<(), NetError> {
        self.advance(AuthStage::Response, AuthStage::PreDispatch, allowed)?;
        self.hops.push(AuthorizedHop { url, endpoint: None, reused: None });
        Ok(())
    }

    pub fn expose_response(&mut self, allowed: bool) -> Result<(), NetError> {
        self.advance(AuthStage::Response, AuthStage::Integrity, allowed)
    }

    pub fn integrity(&mut self, body: &IncomingBody, verified: bool) -> Result<(), NetError> {
        if body.trailers().is_none() { return Err(NetError::InvalidHttp("incomplete response")); }
        self.advance(AuthStage::Integrity, AuthStage::Cache, verified)
    }

    pub fn cache(&mut self, eligible: bool) -> Result<(), NetError> {
        let outcome = if eligible { AuthStage::Publishable } else { AuthStage::NotCacheable };
        self.advance(AuthStage::Cache, outcome, true)
    }
}
