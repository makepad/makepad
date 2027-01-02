//! HTTP/3 upgrade for `https` origins that advertise `h3` in `Alt-Svc` (RFC 7838, RFC 9114 §3.1.1).
//!
//! `AltSvcTransport` learns alternatives from authenticated responses. An available TCP
//! connection serves requests while QUIC connects in the background. On a cold dial QUIC
//! gets a short head start over TCP. Only the winner sends the request. A failed handshake
//! or a GET or HEAD that fails before its response head goes over the wrapped
//! transport instead, so a blocked or silent UDP path never fails a request. Any other method
//! (a POST) goes out again only when the server provably never processed it: nothing was sent,
//! a GOAWAY left its stream out, or the stream was reset with `H3_REQUEST_REJECTED`.
//!
//! The alternative's addresses race in staggered, interleaved family order (RFC 8305 §4), so a
//! host whose IPv6 path drops UDP is still reached over IPv4 before the alternative is marked
//! broken. A certificate or protocol error ends the dial at once.
//!
//! One dial per origin publishes a multiplexed session. Its network worker owns the UDP
//! socket, reads it before admitting streams, and drains outstanding responses after GOAWAY.
#![forbid(unsafe_code)]
use super::path::Path;
use super::session::{Answer, Delivery, Effect, H3Session, Worker};
use super::{AltSvcCache, Alternative, H3Connection};
use crate::quic::{TlsClientConfig, TransportParams};
use crate::stream::{take_window, Frame, IncomingBody, OutgoingBody, StreamHead};
use crate::timing::{micros, ConnectTiming};
use crate::tls_stream::{admit, default_tls_config_for_profile, interleave_families, is_loopback_host, lookup_until};
use makepad_os_net::tls13::{TlsHelloProfile, TlsSessionCache};
use crate::{AddressSpace, CancelToken, H2Profile, Headers, NetError, NetLimits, NetTiming, NetTransport, NetworkContext, Origin, RawHttpRequest, RawHttpResponse,
    ResponseMetadata, StreamRequest, StreamResponse};
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The TLS client config for the QUIC handshake to an origin host (its SNI and verification).
pub type TlsForHost = Box<Configure>;
type Configure = dyn Fn(&str) -> TlsClientConfig + Send + Sync;
/// The addresses of an alternative's host and port.
type Resolve = dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync;

mod profile;

const TCP_DELAY: Duration = Duration::from_millis(200);

/// How long a failed alternative is first skipped; each further failure doubles it, up to
/// `BROKEN_MAX` (RFC 7838 §2.4 leaves this to the client). A retry costs one bounded handshake,
/// never a failed request.
const BROKEN_FOR: Duration = Duration::from_secs(300);
const BROKEN_MAX: Duration = Duration::from_secs(48 * 3600);
#[derive(Default)]
struct OriginSlot {
    /// The dial in flight, and the address space it was admitted for.
    dialing: Option<(CancelToken, AddressSpace)>,
    /// TCP has already won this race, even if an H1 request is
    /// occupying the last idle connection while the upgrade finishes.
    tcp_serving: bool,
    /// Sessions by the address space of their peer. One serves its own space
    /// and every space closer to the user.
    sessions: [Option<H3Session>; 3],
}

impl OriginSlot {
    /// The live session `space` may use, the furthest peer first.
    fn session(&self, space: AddressSpace) -> Option<&H3Session> {
        self.sessions[space as usize..].iter().rev().flatten().find(|s| s.accepting())
    }

    fn empty(&self) -> bool {
        self.dialing.is_none() && self.sessions.iter().all(Option::is_none)
    }
}

#[derive(Default)]
struct Sessions {
    state: Mutex<Routes>,
    /// A dial has ended, or somebody who waited for one was cancelled.
    ready: Condvar,
}

// Clearing the dial flag and waking siblings also happens when the resolver or TLS callback unwinds.
struct DialGuard {
    sessions: Arc<Sessions>,
    origin: Origin,
    stop: CancelToken,
    endpoint: Alternative,
}
impl Drop for DialGuard {
    fn drop(&mut self) {
        let mut state = lock(&self.sessions.state);
        if let Some(slot) = state.slots.get_mut(&self.origin) {
            slot.dialing = None;
            slot.tcp_serving = false;
            if slot.empty() { state.slots.remove(&self.origin); }
        }
        self.sessions.ready.notify_all();
    }
}

/// Why an HTTP/3 attempt ended without a response.
enum Attempt {
    Unavailable,
    Tcp(ConnectTiming),
    /// The request may have taken effect; the error goes to the caller.
    Fatal(NetError),
}

pub struct AltSvcTransport<T: NetTransport> {
    pub inner: T,
    /// The budget for the QUIC handshake, including all its candidate addresses.
    pub handshake_timeout: Duration,
    /// The longest an HTTP/3 exchange waits for its response head.
    pub response_timeout: Duration,
    service: Service,
}

/// The state an origin's dial may own while a request uses TCP.
#[derive(Clone, Default)]
struct Service {
    tls: Option<Arc<Configure>>,
    hello_profile: Option<TlsHelloProfile>,
    resolve: Option<Arc<Resolve>>,
    sessions: Arc<Sessions>,
    tickets: Arc<TlsSessionCache>,
}

/// What is known of the origins' alternatives. A request looks all of it up at once.
#[derive(Default)]
struct Routes {
    slots: HashMap<Origin, OriginSlot>,
    /// Only profiles with a writer persist changes, coalesced by origin.
    wake: Option<mpsc::SyncSender<()>>,
    dirty: HashSet<Origin>,
    offered: AltSvcCache,
    /// Those that failed: skipped until the instant, and how often they failed.
    broken: HashMap<Origin, (Instant, u32)>,
    last_fallback: Option<ErrorKind>,
}

fn lock<V>(m: &Mutex<V>) -> MutexGuard<'_, V> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Requests that may go out again over TCP after reaching an HTTP/3 server, as the TCP pool
/// replays them on a dropped keep-alive connection.
fn replayable(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

impl<T: NetTransport> AltSvcTransport<T> {
    /// Use the TCP path's certificate policy. A local pin also requires a loopback alternative.
    pub fn new(inner: T) -> Self {
        Self { inner, handshake_timeout: Duration::from_millis(1500), response_timeout: Duration::MAX, service: Service::default() }
    }

    pub fn with_tls(inner: T, tls: impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) -> Self {
        let mut transport = Self::new(inner);
        transport.service.tls = Some(Arc::new(tls));
        transport
    }

    pub fn with_tls_profile(mut self, profile: TlsHelloProfile) -> Self {
        if self.service.hello_profile != Some(profile) {
            self.service.sessions = Arc::default();
            self.service.hello_profile = Some(profile);
        }
        self
    }

    /// Resolves alternatives' host names with `resolve` instead of the system resolver.
    pub fn with_resolver(mut self, resolve: impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static) -> Self {
        self.service.resolve = Some(Arc::new(resolve));
        self
    }

    /// The live `h3` alternative a request to `origin` would try now, if any.
    pub fn alternative(&self, origin: &Origin) -> Option<Alternative> {
        lock(&self.service.sessions.state).available(origin).cloned()
    }

    /// Why the last HTTP/3 attempt fell back to the wrapped transport.
    pub fn last_fallback(&self) -> Option<ErrorKind> {
        lock(&self.service.sessions.state).last_fallback
    }
}

impl Routes {
    fn available(&self, origin: &Origin) -> Option<&Alternative> {
        if self.broken.get(origin).is_some_and(|(until, _)| Instant::now() < *until) {
            return None;
        }
        self.offered.get(origin, now_secs())
    }

    fn retire(&mut self, origin: &Origin) {
        if let Some(slot) = self.slots.get_mut(origin) {
            slot.sessions.iter_mut().flat_map(Option::take).for_each(|session| session.retire());
            if let Some((stop, _)) = &slot.dialing { stop.cancel(); } else { self.slots.remove(origin); }
        }
    }

    fn update(&mut self, origin: &Origin, value: &str) {
        let now = now_secs();
        let previous = self.offered.get(origin, now).cloned();
        let stored = self.offered.stored(origin).cloned();
        let evicted = self.offered.update(origin, value, now);
        let same = previous.zip(self.offered.get(origin, now)).is_some_and(|(a, b)| a.same_endpoint(b));
        if !same {
            self.broken.remove(origin);
            self.retire(origin);
        }
        if let Some(old) = &evicted {
            self.broken.remove(old);
            self.retire(old);
        }
        if let Some(wake) = &self.wake {
            let changed = stored.as_ref() != self.offered.stored(origin);
            if changed { self.dirty.insert(origin.clone()); }
            let evicted = evicted.map(|old| self.dirty.insert(old)).is_some();
            if changed || evicted { let _ = wake.try_send(()); }
        }
    }

    fn mark_broken(&mut self, origin: &Origin, cause: io::ErrorKind) {
        self.last_fallback = Some(cause);
        // The address policy of one initiator says nothing about the path.
        if cause == ErrorKind::PermissionDenied { return; }
        if self.broken.get(origin).is_some_and(|(until, _)| *until > Instant::now()) { return; }
        let failures = self.broken.get(origin).map_or(0, |b| b.1).saturating_add(1);
        let wait = BROKEN_FOR.saturating_mul(1 << (failures - 1).min(16)).min(BROKEN_MAX);
        self.broken.insert(origin.clone(), (Instant::now() + wait, failures));
        self.retire(origin);
        if crate::diag::diag_enabled() {
            crate::diag::emit(format_args!("h3-fallback origin={origin} cause={cause:?} broken_for={}s", wait.as_secs()));
        }
    }
}

impl DialGuard {
    fn finish(&self, result: Result<&H3Session, ErrorKind>) -> bool {
        let mut state = lock(&self.sessions.state);
        if self.stop.is_cancelled() || !state.available(&self.origin).is_some_and(|a| a.same_endpoint(&self.endpoint)) {
            return false;
        }
        match result {
            Ok(session) => {
                state.broken.remove(&self.origin);
                let space = AddressSpace::of(session.peer_ip());
                state.slots.get_mut(&self.origin).unwrap().sessions[space as usize] = Some(session.clone());
            }
            Err(kind) => state.mark_broken(&self.origin, kind),
        }
        true
    }
}

impl Service {
    fn record(&self, origin: &Origin, headers: &Headers) {
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("alt-svc") {
                lock(&self.sessions.state).update(origin, value);
            }
        }
    }

    fn session(
        &self, origin: &Origin, host: &str, url: &crate::Url, limits: &NetLimits, timeout: Duration,
        tcp: Option<&crate::TcpTransport>, dial: Option<&mut ConnectTiming>, cancel: Option<&CancelToken>,
    ) -> Result<(H3Session, bool), Attempt> {
        let _hook = cancel.map(|cancel| {
            let sessions = self.sessions.clone();
            cancel.on_cancel(move || {
                // Not between a waiter's look at the token and its wait.
                drop(lock(&sessions.state));
                sessions.ready.notify_all();
            })
        });
        let space = crate::tls_stream::initiator().unwrap_or(AddressSpace::Local);
        loop {
            let mut state = lock(&self.sessions.state);
            check(cancel)?;
            let endpoint = state.available(origin).ok_or(Attempt::Unavailable)?;
            if let Some(slot) = state.slots.get(origin) {
                if let Some(session) = slot.session(space) {
                    return Ok((session.clone(), true));
                }
                // A dial admitted for a space at least as far from the user
                // can answer this request; another one is waited out first.
                if let Some((_, admit)) = slot.dialing {
                    if (admit >= space && slot.tcp_serving) || tcp.is_some_and(|tcp| tcp.ready(origin, space)) {
                        return Err(Attempt::Unavailable);
                    }
                    drop(self.sessions.ready.wait(state).unwrap_or_else(|e| e.into_inner()));
                    continue;
                }
            }
            let guard = DialGuard {
                sessions: self.sessions.clone(), origin: origin.clone(), stop: CancelToken::new(), endpoint: endpoint.clone(),
            };
            let warm = tcp.is_some_and(|tcp| tcp.ready(origin, space));
            let slot = state.slots.entry(origin.clone()).or_default();
            slot.dialing = Some((guard.stop.clone(), space));
            slot.tcp_serving = warm;
            drop(state);
            let Origin::Tuple { port, .. } = origin else { return Err(Attempt::Unavailable) };
            if let (Some(tcp), Some(policy)) = (tcp, crate::tls_stream::DialPolicy::capture()) {
                return self.race(guard, policy, host.to_owned(), *port, url, limits, timeout, tcp, warm, dial, cancel);
            }
            // An opaque transport cannot race a handshake, and a thread-local
            // resolver must be called on the thread that installed it.
            let stop = guard.stop.clone();
            let _abort = cancel.map(|token| token.on_cancel(move || stop.cancel()));
            match self.dial(host, *port, &guard.endpoint, limits, timeout, dial, Some(&guard.stop)) {
                Ok((session, worker)) => {
                    if let Err(error) = worker.spawn() {
                        guard.finish(Err(error.kind()));
                        return Err(Attempt::Unavailable);
                    }
                    if !guard.finish(Ok(&session)) { check(cancel)?; return Err(Attempt::Unavailable); }
                    return Ok((session, false));
                }
                Err(cause) => {
                    check(cancel)?;
                    guard.finish(Err(cause.kind()));
                    return Err(Attempt::Unavailable);
                }
            }
        }
    }

    /// The first ready transport carries the only application request. A TCP
    /// win leaves the QUIC worker free to finish warming this origin. A QUIC
    /// win interrupts a TCP connect or TLS handshake that is still in progress.
    fn race(
        &self, guard: DialGuard, policy: crate::tls_stream::DialPolicy, host: String, port: u16,
        url: &crate::Url, limits: &NetLimits, timeout: Duration,
        tcp: &crate::TcpTransport, warm: bool, dial: Option<&mut ConnectTiming>, cancel: Option<&CancelToken>,
    ) -> Result<(H3Session, bool), Attempt> {
        let origin = guard.origin.clone();
        let (send, ready) = mpsc::channel();
        let tcp_cancel = CancelToken::new();
        let quic_cancel = guard.stop.clone();
        let abort = tcp_cancel.clone();
        let service = self.clone();
        let net = limits.clone();
        let start = Instant::now();
        let task = std::thread::Builder::new().name("http3-session".into()).spawn(move || {
            let mut timing = ConnectTiming::default();
            let result = policy.enter(|| service.dial(&host, port, &guard.endpoint, &net, timeout, Some(&mut timing), Some(&guard.stop)));
            match result {
                Ok((session, worker)) => {
                    if !guard.finish(Ok(&session)) { return; }
                    drop(guard);
                    drop(service);
                    abort.cancel();
                    let _ = send.send((session, timing));
                    drop(send);
                    worker.run();
                }
                Err(error) => {
                    guard.finish(Err(error.kind()));
                }
            }
        });
        if let Err(error) = task {
            eprintln!("web: HTTP/3 worker unavailable: {error}");
            return Err(Attempt::Unavailable);
        }
        if warm { return Err(Attempt::Unavailable); }
        let _hook = cancel.map(|token| {
            let tcp = tcp_cancel.clone();
            token.on_cancel(move || { tcp.cancel(); quic_cancel.cancel(); })
        });
        let winner = |(session, timing)| {
            if let Some(dial) = dial { *dial = timing; }
            Ok((session, false))
        };
        match ready.recv_timeout(TCP_DELAY.saturating_sub(start.elapsed())) {
            Ok(connected) => { check(cancel)?; return winner(connected); }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                check(cancel)?;
                return Err(Attempt::Unavailable);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        check(cancel)?;
        match tcp.preconnect(url, limits, &tcp_cancel) {
            Ok(timing) => {
                // Once TCP has won, sibling requests can use its pool even
                // if the first response has already closed the connection.
                if let Some(slot) = lock(&self.sessions.state).slots.get_mut(&origin) {
                    if !tcp_cancel.is_cancelled() { slot.tcp_serving = true; }
                }
                self.sessions.ready.notify_all();
                check(cancel)?;
                Err(timing.map_or(Attempt::Unavailable, Attempt::Tcp))
            }
            Err(e) => {
                let quic = ready.recv_timeout(timeout.saturating_sub(start.elapsed()));
                check(cancel)?;
                match quic {
                    Ok(connected) => winner(connected),
                    Err(_) => Err(Attempt::Fatal(e)),
                }
            }
        }
    }

    /// A QUIC connection to the first of the alternative's addresses that completes the
    /// handshake, within `handshake_timeout` in all. `dial` takes the lookup and the QUIC
    /// handshake (which carries TLS 1.3; failed addresses included) apart.
    fn dial(
        &self, host: &str, port: u16, alt: &Alternative, limits: &NetLimits, timeout: Duration, dial: Option<&mut ConnectTiming>,
        cancel: Option<&CancelToken>,
    ) -> io::Result<(H3Session, Worker)> {
        let name = alt.host.trim_start_matches('[').trim_end_matches(']');
        let started = Instant::now();
        let deadline = started + timeout;
        let addrs = match &self.resolve {
            Some(resolve) => resolve(name, alt.port)?,
            None => lookup_until(name, alt.port, Some(deadline.min(started + limits.connect_timeout.min(timeout))), cancel)?,
        };
        let addrs = interleave_families(admit(addrs)?);
        let resolved = Instant::now();
        let conn = self.dial_addrs(host, port, is_loopback_host(name), &addrs, deadline, limits, cancel)?;
        if let Some(dial) = dial {
            dial.dns_us = micros(resolved.duration_since(started));
            dial.tls_us = micros(resolved.elapsed());
        }
        Ok(conn)
    }

    fn dial_addrs(
        &self, host: &str, port: u16, local_name: bool, addrs: &[SocketAddr], deadline: Instant, limits: &NetLimits,
        cancel: Option<&CancelToken>,
    ) -> io::Result<(H3Session, Worker)> {
        let candidates = addrs.iter().map(|&addr| {
            let mut tls = self.tls.as_ref().map_or_else(
                || default_tls_config_for_profile(host, local_name && addr.ip().is_loopback(), self.hello_profile.unwrap_or_default()),
                |config| {
                    let mut tls = config(host);
                    if let Some(profile) = self.hello_profile {
                        tls.hello_profile = profile;
                    }
                    if tls.hello_profile == TlsHelloProfile::Chromium {
                        crate::tls_stream::apply_browser_tls_compress(&mut tls);
                    }
                    tls
                },
            );
            let key = crate::tls_stream::session(host, port, &mut tls, &self.tickets, true);
            let profile = tls.hello_profile;
            (addr, tls, TransportParams::browser_for_profile(profile), (profile, key))
        });
        let (mut path, events, (profile, key)) = Path::connect(candidates, deadline, cancel)?;
        if cancel.is_some_and(CancelToken::is_cancelled) { return Err(ErrorKind::Interrupted.into()); }
        let mut h3 = H3Connection::browser_for_profile(limits.clone(), profile);
        h3.start(&mut path.conn)?;
        Ok(H3Session::prepare(path, events, h3, key))
    }

}

impl<T: NetTransport> AltSvcTransport<T> {
    /// The head of an HTTP/3 response to `req`, with its body to come and what it took to connect.
    fn attempt(
        &self, origin: &Origin, req: &RawHttpRequest, limits: &NetLimits, timed: bool, delivery: Delivery<'_>,
        hints: Option<&crate::stream::EarlyHints>,
    ) -> Result<(Answer, Connected), Attempt> {
        crate::http::validate_request(req, &crate::http::request_limits(limits)).map_err(Attempt::Fatal)?;
        let host = req.url.host().map(|h| h.to_string()).unwrap_or_default();
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let safe = replayable(&req.method);
        let cancel = delivery.cancel();
        let mut retried = false;
        loop {
            let mut dial = ConnectTiming::default();
            let (session, reused) = self.service.session(origin, host, &req.url, limits, self.handshake_timeout,
                self.inner.tcp_connector(), timed.then_some(&mut dial), cancel)?;
            match session.exchange(req, limits, limits.header_timeout.min(self.response_timeout), delivery, hints) {
                Ok(answer) => return Ok((answer, Connected { dial, reused, peer_ip: session.peer_ip() })),
                Err(_) if cancel.is_some_and(CancelToken::is_cancelled) => return Err(Attempt::Fatal(NetError::Aborted)),
                Err(e) if e.effect == Effect::None || (e.effect == Effect::Unknown && safe && matches!(e.err, NetError::Io(_))) => {
                    session.retire();
                    if !reused || retried {
                        // A replacement may have been advertised (and connected)
                        // while this request was waiting for its response.
                        let mut state = lock(&self.service.sessions.state);
                        if state.slots.get(origin).is_some_and(|slot| slot.sessions.iter().flatten().any(|s| s.same_session(&session))) {
                            let cause = match e.err { NetError::Io(error) => error.kind(), _ => ErrorKind::Other };
                            state.mark_broken(origin, cause);
                        }
                        return Err(Attempt::Unavailable);
                    }
                    retried = true;
                }
                Err(e) => return Err(Attempt::Fatal(e.err)),
            }
        }
    }
}

/// How an exchange got its connection.
struct Connected {
    dial: ConnectTiming,
    reused: bool,
    peer_ip: std::net::IpAddr,
}

fn check(cancel: Option<&CancelToken>) -> Result<(), Attempt> {
    cancel.map_or(Ok(()), CancelToken::check).map_err(Attempt::Fatal)
}

impl<T: NetTransport> AltSvcTransport<T> {
    /// HTTP/3 when the origin has a live alternative, else the wrapped transport. With `metadata`
    /// the phases of whichever transport answered are reported, and no clock is read without.
    fn route(
        &self, req: &RawHttpRequest, limits: &NetLimits,
        mut metadata: Option<&mut ResponseMetadata>, mut on_chunk: Option<&mut dyn FnMut(&[u8])>, cancel: Option<&CancelToken>,
    ) -> Result<RawHttpResponse, NetError> {
        let inner = |metadata: Option<&mut ResponseMetadata>, on_chunk: Option<&mut dyn FnMut(&[u8])>| match metadata {
            Some(meta) => {
                let (res, measured) = match (on_chunk, cancel) {
                    (Some(callback), _) => self.inner.round_trip_streaming(req, limits, callback)?,
                    (None, Some(cancel)) => self.inner.round_trip_cancellable(req, limits, cancel)?,
                    (None, None) => self.inner.round_trip_with_metadata(req, limits)?,
                };
                *meta = measured;
                Ok(res)
            }
            None => self.inner.round_trip(req, limits),
        };
        if req.url.scheme() != "https" {
            return inner(metadata, on_chunk);
        }
        let origin = req.url.origin();
        let mut tcp_dial = None;
        if self.alternative(&origin).is_some() {
            match self.attempt(&origin, req, limits, metadata.is_some(), Delivery::Buffered(cancel), None) {
                Ok((Answer { status, headers, body: mut arriving, .. }, connected)) => {
                    self.service.record(&origin, &headers);
                    let mut body = Vec::new();
                    while let Some(bytes) = arriving.next()? {
                        if let Some(callback) = &mut on_chunk { callback(&bytes); }
                        body.extend(bytes);
                    }
                    if let (Some(meta), Some((_, timing))) = (metadata, arriving.end.take()) {
                        meta.timing = timing;
                        meta.timing.set_connect(connected.dial, connected.reused);
                        meta.peer_ip = Some(connected.peer_ip);
                    }
                    return Ok(RawHttpResponse { status, status_text: Some(Default::default()), headers, body });
                }
                Err(Attempt::Tcp(timing)) => tcp_dial = Some(timing),
                Err(Attempt::Unavailable) => {}
                Err(Attempt::Fatal(e)) => return Err(e),
            }
        }
        let res = inner(metadata.as_deref_mut(), on_chunk)?;
        if let (Some(meta), Some(dial)) = (metadata, tcp_dial) { meta.timing.set_connect(dial, false); }
        self.service.record(&origin, &res.headers);
        Ok(res)
    }
    pub(crate) fn timed(
        &self, req: &RawHttpRequest, limits: &NetLimits, on_chunk: Option<&mut dyn FnMut(&[u8])>, cancel: Option<&CancelToken>,
    ) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        let started = Instant::now();
        let mut meta = ResponseMetadata::default();
        let res = self.route(req, limits, Some(&mut meta), on_chunk, cancel)?;
        // A failed HTTP/3 attempt before a TCP answer is part of what the request waited.
        meta.timing.total_us = micros(started.elapsed());
        Ok((res, meta))
    }
}

impl<T: NetTransport> NetTransport for AltSvcTransport<T> {
    /// A preconnect to an origin with a live `h3` alternative runs the same QUIC and TCP race a
    /// request would, minus the request: the winner stays in its pool.
    fn warm_connection(&self, url: &crate::Url, hint: crate::ConnectionHint, limits: &NetLimits, cancel: &CancelToken) -> Result<(), NetError> {
        crate::http::check_hint(url, cancel)?;
        let origin = url.origin();
        if self.h3_warm(&origin, crate::tls_stream::initiator().unwrap_or(AddressSpace::Local)) {
            return Ok(());
        }
        if hint == crate::ConnectionHint::Preconnect && url.scheme() == "https" && self.alternative(&origin).is_some() {
            let host = url.host().map(|h| h.to_string()).unwrap_or_default();
            let host = host.trim_start_matches('[').trim_end_matches(']');
            match self.service.session(&origin, host, url, limits, self.handshake_timeout, self.inner.tcp_connector(), None, Some(cancel)) {
                Ok(_) | Err(Attempt::Tcp(_)) => return Ok(()),
                Err(Attempt::Fatal(error)) => return Err(error),
                Err(Attempt::Unavailable) => cancel.check()?,
            }
        }
        self.inner.warm_connection(url, hint, limits, cancel)
    }

    /// Over HTTP/3 the peer sends no further ahead of the reader than the stream's window, and
    /// cancelling resets the stream alone. An upload that is itself a stream goes over the
    /// wrapped transport, where the socket holds it back.
    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        cancel.check()?;
        if req.url.scheme() != "https" { return self.inner.round_trip_stream(req, cancel); }
        let origin = req.url.origin();
        let start = Instant::now();
        let mut tcp_dial = None;
        if let (OutgoingBody::Bytes(upload), true) = (&req.body, self.alternative(&origin).is_some()) {
            let raw = RawHttpRequest {
                method: req.method.clone(), url: req.url.clone(), headers: req.headers.clone(), body: upload.to_vec(),
            };
            match self.attempt(&origin, &raw, &req.limits, true, Delivery::Pull(&cancel), req.on_early_hints.as_ref()) {
                Ok((Answer { status, headers, body: mut arriving, mut timing }, connected)) => {
                    timing.set_connect(connected.dial, connected.reused);
                    timing.total_us = micros(start.elapsed());
                    self.service.record(&origin, &headers);
                    let head = StreamHead { status, status_text: Some(Default::default()), headers, peer_ip: Some(connected.peer_ip) };
                    let window = req.window.max(1);
                    let (mut chunk, mut at) = (Vec::new(), 0);
                    let body = IncomingBody::new(cancel, move || {
                        if at == chunk.len() {
                            let Some(bytes) = arriving.next_window(window)? else {
                                return Ok(Frame::End(arriving.end.as_mut().map(|(trailers, _)| std::mem::take(trailers)).unwrap_or_default()));
                            };
                            (chunk, at) = (bytes, 0);
                        }
                        let bytes = take_window(&chunk, &mut at, window);
                        arriving.took(bytes.len());
                        Ok(Frame::Data(bytes))
                    });
                    return Ok(StreamResponse { head, body: body.with_timing(timing) });
                }
                Err(Attempt::Tcp(timing)) => tcp_dial = Some(timing),
                Err(Attempt::Unavailable) => {}
                Err(Attempt::Fatal(e)) => return Err(e),
            }
        }
        let mut res = self.inner.round_trip_stream(req, cancel)?;
        if let Some(mut timing) = res.body.head_timing() {
            if let Some(dial) = tcp_dial { timing.set_connect(dial, false); }
            timing.total_us = micros(start.elapsed());
            res.body = res.body.with_timing(timing);
        }
        self.service.record(&origin, &res.head.headers);
        Ok(res)
    }

    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.route(req, limits, None, None, None)
    }

    crate::http::measured_methods!(self => self);
}

impl<T: NetTransport> AltSvcTransport<T> {
    /// A live HTTP/3 session `space` may use is open to `origin`.
    pub(crate) fn h3_warm(&self, origin: &Origin, space: AddressSpace) -> bool {
        lock(&self.service.sessions.state).slots.get(origin).is_some_and(|slot| slot.session(space).is_some())
    }
}

/// The sockets of web content in the running [`NetworkContext`], under one wire profile.
pub struct PageSocketTransport(pub H2Profile);

impl NetTransport for PageSocketTransport {
    fn warm_connection(&self, url: &crate::Url, hint: crate::ConnectionHint, limits: &NetLimits, cancel: &CancelToken) -> Result<(), NetError> {
        NetworkContext::current().stack(self.0).warm_connection(url, hint, limits, cancel)
    }

    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        NetworkContext::current().stream(self.0, req, cancel)
    }

    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        NetworkContext::current().stack(self.0).round_trip(req, limits)
    }

    crate::http::measured_methods!(self => NetworkContext::current().stack(self.0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h3::{client::H3_REQUEST_REJECTED, frame::GOAWAY, H3Event};
    use crate::quic::{QuicEndpoint, TlsServerConfig};
    use crate::{MockTransport, Url};
    use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    use std::net::UdpSocket;
    use std::thread::JoinHandle;

    /// What a loopback HTTP/3 server does with every request.
    #[derive(Clone, Copy)]
    enum Serve {
        Answer(&'static [u8]),
        ValidationCases,
        /// Resets the request stream with this code as soon as the request head arrives.
        Reset(u64),
    }

    #[derive(Default)]
    struct Flags {
        stop: AtomicBool,
        /// Set by a test: send a GOAWAY that leaves every further request out.
        goaway: AtomicBool,
        goaway_sent: AtomicBool,
        requests: AtomicUsize,
        /// Set by a test's early hints callback: the held final response may go.
        hinted: AtomicBool,
    }

    type Server = (SocketAddr, Arc<Flags>, JoinHandle<io::Result<()>>);

    fn identity() -> (TlsClientConfig, TlsServerConfig) {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        (TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert)), TlsServerConfig { cert_der: cert, key_x963: key })
    }

    /// A one-connection HTTP/3 server on loopback.
    fn server(serve: Serve) -> io::Result<Server> {
        let mut ep = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0")?, identity().1, Default::default(), Duration::from_secs(5))?;
        let addr = ep.local_addr()?;
        let flags = Arc::new(Flags::default());
        let f = flags.clone();
        let thread = std::thread::spawn(move || -> io::Result<()> {
            let mut settings = crate::h3::H3SettingsConfig::webtransport();
            if matches!(serve, Serve::ValidationCases) {
                settings.max_field_section_size = Some(256);
            }
            let mut h3 = H3Connection::with_settings(NetLimits::default(), settings);
            let mut announced = false;
            let mut held = None;
            while !f.stop.load(Relaxed) {
                ep.poll()?;
                if let Some(c) = ep.connection().filter(|c| c.connected()) {
                    h3.start(c)?;
                    h3.poll(c)?;
                    if let Some(id) = held.filter(|_| f.hinted.load(Relaxed)) {
                        held = None;
                        h3.respond(c, id, 200, &vec![], false)?;
                        h3.data(c, id, b"styled", true)?;
                    }
                    while let Some(event) = h3.next_event() {
                        match (event, serve) {
                            (H3Event::Headers { id, .. }, Serve::Reset(code)) => {
                                f.requests.fetch_add(1, Relaxed);
                                c.reset_stream(id, code)?;
                                c.stop_sending(id, code)?;
                            }
                            (H3Event::Headers { id, fields }, Serve::ValidationCases) => {
                                use crate::h3::{frame, qpack};
                                f.requests.fetch_add(1, Relaxed);
                                let path = fields.iter().find(|(k, _)| k == ":path").unwrap().1.as_str();
                                match path {
                                    "/bad-204" => {
                                        let fields = vec![(":status".into(), "204".into()), ("content-length".into(), "5".into())];
                                        let block = qpack::encode(&fields).map_err(io::Error::other)?;
                                        c.send_stream(id, &frame::encode(frame::HEADERS, &block)?, true)?;
                                    }
                                    "/many-headers" => {
                                        let extra = (0..4).map(|i| (format_args!("x-{i}").into(), "a".into())).collect();
                                        h3.respond(c, id, 200, &extra, true)?;
                                    }
                                    "/large-header" => {
                                        h3.respond(c, id, 200, &vec![("x-large".into(), "a".repeat(200 * 1024).into())], true)?;
                                    }
                                    "/huge-header" => {
                                        h3.respond(c, id, 200, &vec![("x-huge".into(), "0123456789".repeat(60).into())], true)?;
                                    }
                                    // The final head waits until the client has taken the hints.
                                    "/hinted" => {
                                        h3.respond(c, id, 103, &vec![("link".into(), "</app.css>; rel=preload; as=style".into())], false)?;
                                        held = Some(id);
                                    }
                                    _ => {
                                        h3.respond(c, id, 200, &vec![], false)?;
                                        h3.data(c, id, if path == "/ok" { b"healthy" } else { b"ok" }, true)?;
                                    }
                                }
                            }
                            (H3Event::Finished(id), Serve::Answer(body)) => {
                                f.requests.fetch_add(1, Relaxed);
                                h3.respond(c, id, 200, &vec![("content-length".into(), body.len().to_string().into())], false)?;
                                h3.data(c, id, body, true)?;
                            }
                            _ => {}
                        }
                    }
                    if f.goaway.load(Relaxed) && !announced {
                        announced = true;
                        // Stream 0 was answered: every later request (4, 8, ...) is left out.
                        h3.control_id(c, GOAWAY, 4)?;
                        ep.poll()?;
                        f.goaway_sent.store(true, Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        Ok((addr, flags, thread))
    }

    fn request(method: &str, path: &str) -> RawHttpRequest {
        let body = if method == "POST" { b"consent=1".to_vec() } else { vec![] };
        RawHttpRequest { method: method.into(), url: Url::parse(&format!("https://localhost{path}")).unwrap(), headers: vec![], body }
    }

    #[test]
    fn chromium_profile_propagates_to_tcp_and_quic_tls_client_hello() -> io::Result<()> {
        use crate::quic::{crypto::initial_keys, wire::{Frame, Header, Kind}};
        use crate::{H2Profile, TcpTransport};
        use std::{io::Read, net::TcpListener};

        fn vector<'a>(input: &mut &'a [u8], width: usize) -> &'a [u8] {
            let (len, rest) = input.split_at(width);
            let n = len.iter().fold(0usize, |n, &b| (n << 8) | usize::from(b));
            let (value, rest) = rest.split_at(n);
            *input = rest;
            value
        }

        fn check_hello(mut input: &[u8], grease: bool, suites: &[u16], alg: u8) {
            assert_eq!(input[0], 1, "ClientHello");
            input = &input[1..];
            let mut hello = vector(&mut input, 3);
            assert!(input.is_empty());
            hello = &hello[34..]; // legacy version and random
            vector(&mut hello, 1); // legacy session ID
            let offered: Vec<_> = vector(&mut hello, 2).chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]])).collect();
            assert_eq!(offered[0] & 0x0f0f == 0x0a0a, grease);
            assert!(offered[usize::from(grease)..].starts_with(suites), "wire suites {offered:x?}");
            vector(&mut hello, 1); // compression methods
            let mut extensions = vector(&mut hello, 2);
            let mut compression = None;
            while !extensions.is_empty() {
                let id = u16::from_be_bytes([extensions[0], extensions[1]]);
                extensions = &extensions[2..];
                let data = vector(&mut extensions, 2);
                if id == 27 { assert!(compression.replace(data).is_none()); }
            }
            assert_eq!(compression, Some([2, 0, alg].as_slice()));
        }

        for (h2, tls, alg, suites) in [
            (H2Profile::Safari, TlsHelloProfile::Safari, 1, [0xc02c, 0xc02b]),
            (H2Profile::Chromium, TlsHelloProfile::Chromium, 2, [0xc02b, 0xc02f]),
        ] {
            let profile = crate::tls_stream::tls_hello_profile(h2);
            let cfg = default_tls_config_for_profile("example.test", false, profile);
            assert_eq!(cfg.hello_profile, tls);
            assert_eq!(cfg.cert_compress_algs, [u16::from(alg)]);

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let mut req = request("GET", "/");
            req.url = Url::parse(&format!("https://{}/", listener.local_addr()?)).unwrap();
            let capture = std::thread::spawn(move || -> io::Result<Vec<u8>> {
                let (mut socket, _) = listener.accept()?;
                socket.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut header = [0; 5];
                socket.read_exact(&mut header)?;
                assert_eq!(header[0], 22);
                let mut record = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
                socket.read_exact(&mut record)?;
                Ok(record)
            });
            let tcp = TcpTransport::default().with_h2_profile(h2);
            assert!(tcp.round_trip(&req, &NetLimits::default()).is_err());
            check_hello(&capture.join().unwrap()?, true, &[0x1301, 0x1302, 0x1303, suites[0], suites[1]], alg);

            let socket = UdpSocket::bind("127.0.0.1:0")?;
            socket.set_read_timeout(Some(Duration::from_secs(2)))?;
            let transport = AltSvcTransport::new(MockTransport::default()).with_tls_profile(profile);
            let deadline = Instant::now() + Duration::from_millis(100);
            assert!(transport.service.dial_addrs("example.test", 443, true, &[socket.local_addr()?], deadline, &NetLimits::default(), None).is_err());
            // A hybrid share spans two datagrams, in pieces that come in any order.
            let (mut hello, mut received) = (Vec::new(), 0);
            while received < 4 || received != hello.len()
                || received != 4 + u32::from_be_bytes([0, hello[1], hello[2], hello[3]]) as usize {
                let mut packet = [0; 2048];
                let n = socket.recv(&mut packet)?;
                let header = Header::parse(&packet[..n], 0)?;
                assert_eq!(header.kind, Kind::Initial);
                assert_eq!(header.dcid.len(), 8);
                assert_eq!(header.scid.is_empty(), tls == TlsHelloProfile::Chromium);
                let (_, _, plain) = initial_keys(header.dcid).0.open(&packet[..header.packet_len], header.pn_offset, 0)?;
                let mut frames = plain.as_slice();
                while !frames.is_empty() {
                    if let Frame::Crypto { offset, data } = Frame::decode(&mut frames)? {
                        let at = offset as usize;
                        hello.resize(hello.len().max(at + data.len()), 0);
                        hello[at..at + data.len()].copy_from_slice(&data);
                        received += data.len();
                    }
                }
            }
            assert_eq!(hello.len() > 1200, tls == TlsHelloProfile::Chromium);
            check_hello(&hello, tls == TlsHelloProfile::Safari, &[0x1301, 0x1302, 0x1303], alg);
        }
        Ok(())
    }

    /// A transport whose TCP side answers `routes` (the first with an `Alt-Svc`) and whose
    /// n-th HTTP/3 dial goes to the n-th of `servers`. Returns it with the count of dials.
    fn transport(routes: &[(&str, &str, &'static [u8])], servers: &[&Server]) -> (AltSvcTransport<MockTransport>, Arc<AtomicUsize>) {
        let mut mock = MockTransport::default();
        for (i, (method, path, body)) in routes.iter().enumerate() {
            let mut res = RawHttpResponse::new(200, body.to_vec());
            if i == 0 {
                res.headers = vec![("alt-svc".into(), "h3=\":443\"; ma=60".into())];
            }
            mock.insert(method, &request(method, path).url, res);
        }
        let addrs: Vec<SocketAddr> = servers.iter().map(|s| s.0).collect();
        let dials = Arc::new(AtomicUsize::new(0));
        let count = dials.clone();
        let cfg = identity().0;
        let mut t = AltSvcTransport::with_tls(mock, move |_| cfg.clone()).with_resolver(move |_, _| {
            addrs.get(count.fetch_add(1, Relaxed)).map(|a| vec![*a]).ok_or_else(|| ErrorKind::NotFound.into())
        });
        t.handshake_timeout = Duration::from_secs(2);
        (t, dials)
    }

    fn stop(servers: Vec<Server>) -> io::Result<()> {
        for (_, flags, _) in &servers {
            flags.stop.store(true, Relaxed);
        }
        servers.into_iter().try_for_each(|(_, _, thread)| thread.join().unwrap())
    }

    #[test]
    fn a_replaced_alternative_is_not_poisoned_by_an_old_dial() -> io::Result<()> {
        let limits = NetLimits::default();
        let origin = request("GET", "/").url.origin();
        let (t, _) = transport(&[("GET", "/first", b"seed"), ("GET", "/second", b"fallback")], &[]);
        let (began, dialing) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let t = t.with_resolver(move |_, _| {
            began.send(()).unwrap();
            lock(&wait).recv_timeout(Duration::from_secs(2)).unwrap();
            Err(ErrorKind::NotFound.into())
        });
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        std::thread::scope(|scope| {
            let response = scope.spawn(|| t.round_trip(&request("GET", "/second"), &limits));
            dialing.recv_timeout(Duration::from_secs(2)).unwrap();
            t.service.record(&origin, &vec![("alt-svc".into(), "h3=\":8443\"".into())]);
            go.send(()).unwrap();
            assert_eq!(response.join().unwrap().unwrap().body, b"fallback");
        });
        assert_eq!(t.alternative(&origin).unwrap().port, 8443);
        assert_eq!(t.last_fallback(), None);
        Ok(())
    }

    #[test]
    fn a_session_answers_its_peers_space_and_those_closer_to_the_user_only() -> io::Result<()> {
        use crate::tls_stream::with_initiator;
        let a = server(Serve::Answer(b"h3"))?;
        let (t, _) = transport(&[("GET", "/first", b"seed"), ("GET", "/second", b"tcp")], &[]);
        let (count, addr) = (Arc::new(AtomicUsize::new(0)), a.0);
        let counted = count.clone();
        let t = t.with_resolver(move |_, _| { counted.fetch_add(1, Relaxed); Ok(vec![addr]) });
        let limits = NetLimits::default();
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let req = request("GET", "/second");
        let origin = req.url.origin();
        // A browser navigation opens the session to the loopback peer.
        assert_eq!(t.round_trip(&req, &limits).map_err(io::Error::other)?.body, b"h3");
        assert!(t.h3_warm(&origin, AddressSpace::Local) && !t.h3_warm(&origin, AddressSpace::Public));
        // A public page neither reuses it nor reaches the loopback address itself, and its
        // refusal leaves the alternative working for the local page.
        let public = with_initiator(AddressSpace::Public, || t.round_trip(&req, &limits)).map_err(io::Error::other)?;
        assert_eq!(public.body, b"tcp");
        assert!(t.alternative(&origin).is_some());
        let (local, meta) = with_initiator(AddressSpace::Local, || t.round_trip_with_metadata(&req, &limits)).map_err(io::Error::other)?;
        assert_eq!(local.body, b"h3");
        assert!(meta.timing.connection_reused);
        // One handshake, and one lookup refused before any packet left.
        assert_eq!((count.load(Relaxed), a.1.requests.load(Relaxed)), (2, 2));
        stop(vec![a])
    }

    #[test]
    fn h3_early_hints_reach_the_reader_before_the_final_head_is_sent() -> io::Result<()> {
        let a = server(Serve::ValidationCases)?;
        let (t, _) = transport(&[("GET", "/first", b"seed")], &[&a]);
        t.round_trip(&request("GET", "/first"), &NetLimits::default()).map_err(io::Error::other)?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (flags, taken) = (a.1.clone(), seen.clone());
        let mut req = StreamRequest::new("GET", request("GET", "/hinted").url);
        req.on_early_hints = Some(Arc::new(move |fields: &Headers| {
            lock(&taken).push(fields.clone());
            flags.hinted.store(true, Relaxed);
        }));
        let mut res = t.round_trip_stream(req, CancelToken::new()).map_err(io::Error::other)?;
        assert_eq!(res.head.status, 200);
        assert_eq!(*lock(&seen), [vec![("link".into(), "</app.css>; rel=preload; as=style".into())]]);
        assert_eq!(res.body.collect_bounded(64).map_err(io::Error::other)?, b"styled");
        stop(vec![a])
    }

    #[test]
    fn h3_post_multiplexes_on_live_session_and_falls_back_on_request_rejected() -> io::Result<()> {
        let limits = NetLimits::default();
        let origin = request("GET", "/").url.origin();
        let (a, b) = (server(Serve::Answer(b"over h3"))?, server(Serve::Reset(H3_REQUEST_REJECTED))?);
        let (t, dials) = transport(&[("GET", "/first", b"over tcp"), ("POST", "/save", b"saved over tcp")], &[&a]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let mut observed = Vec::new();
        let (second, fresh) = t.round_trip_streaming(&request("GET", "/second"), &limits, &mut |bytes| {
            observed.extend_from_slice(bytes);
        }).map_err(io::Error::other)?;
        assert_eq!(observed, second.body);
        assert_eq!(fresh.peer_ip, Some(a.0.ip()));
        assert_eq!((second.body.as_slice(), dials.load(Relaxed)), (b"over h3".as_slice(), 1), "the GET goes over HTTP/3 and leaves its connection idle");
        let (saved, reused) = t.round_trip_with_metadata(&request("POST", "/save"), &limits).map_err(io::Error::other)?;
        assert_eq!(reused.peer_ip, fresh.peer_ip);
        assert_eq!(saved.body, b"over h3");
        assert_eq!((dials.load(Relaxed), a.1.requests.load(Relaxed)), (1, 2), "POST reused the live GET connection");

        let (t, dials) = transport(&[("GET", "/first", b"over tcp"), ("POST", "/save", b"saved over tcp")], &[&b]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let saved = t.round_trip(&request("POST", "/save"), &limits).map_err(io::Error::other)?;
        assert_eq!(saved.body, b"saved over tcp", "a rejected POST falls back");
        assert_eq!((dials.load(Relaxed), b.1.requests.load(Relaxed)), (1, 1));
        assert_eq!(t.last_fallback(), Some(ErrorKind::ConnectionReset));
        assert!(t.alternative(&origin).is_none(), "the rejecting alternative is skipped for a while");
        assert_eq!(t.inner.requests().iter().filter(|r| r.method == "POST").count(), 1, "the POST went out once over TCP");

        // Reset with any other code, the POST may have taken effect: it fails and is not replayed.
        let c = server(Serve::Reset(0x0102))?;
        let (t, dials) = transport(&[("GET", "/first", b"over tcp"), ("POST", "/save", b"saved over tcp")], &[&c]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let failed = t.round_trip(&request("POST", "/save"), &limits);
        assert!(matches!(&failed, Err(NetError::Io(e)) if e.kind() == ErrorKind::ConnectionReset), "an ordinary reset fails the POST: {failed:?}");
        assert_eq!((dials.load(Relaxed), c.1.requests.load(Relaxed)), (1, 1));
        assert!(t.inner.requests().iter().all(|r| r.method != "POST"), "the POST was not replayed over TCP");
        assert!(t.alternative(&origin).is_some(), "a failed POST does not mark the alternative broken");
        stop(vec![a, b, c])
    }

    #[test]
    fn response_limit_and_invalid_request_preserve_live_session() -> io::Result<()> {
        let a = server(Serve::Answer(b"content"))?;
        let (t, dials) = transport(&[("GET", "/first", b"seed")], &[&a]);
        let limits = NetLimits::default();
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let small = NetLimits { max_body_bytes: 3, ..limits.clone() };
        assert!(matches!(t.round_trip(&request("GET", "/oversize"), &small), Err(NetError::ResponseTooLarge)));
        assert!(matches!(t.round_trip(&request("bad method", "/invalid"), &limits), Err(NetError::InvalidHttp(_))));
        let next = t.round_trip(&request("GET", "/next"), &limits).map_err(io::Error::other)?;
        assert_eq!(next.body, b"content");
        assert_eq!((dials.load(Relaxed), a.1.requests.load(Relaxed)), (1, 2));
        stop(vec![a])
    }

    #[test]
    fn h3_take_idle_drains_goaway_before_reuse() -> io::Result<()> {
        let limits = NetLimits::default();
        let (a, b) = (server(Serve::Answer(b"from a"))?, server(Serve::Answer(b"from b"))?);
        let (t, dials) = transport(&[("GET", "/first", b"over tcp")], &[&a, &b]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let second = t.round_trip(&request("GET", "/second"), &limits).map_err(io::Error::other)?;
        assert_eq!(second.body, b"from a");
        // The GOAWAY reaches the idle connection's socket while nothing reads it.
        a.1.goaway.store(true, Relaxed);
        let waited = Instant::now();
        while !a.1.goaway_sent.load(Relaxed) {
            assert!(waited.elapsed() < Duration::from_secs(5), "the server sends its GOAWAY");
            std::thread::sleep(Duration::from_millis(1));
        }
        let third = t.round_trip(&request("GET", "/third"), &limits).map_err(io::Error::other)?;
        assert_eq!(third.body, b"from b", "the request went to a new connection");
        assert_eq!(dials.load(Relaxed), 2, "the idle connection was read, found going away and not reused");
        assert_eq!(a.1.requests.load(Relaxed), 1, "the connection going away never saw the third request");
        assert_eq!((t.last_fallback(), t.inner.requests().len()), (None, 1), "nothing fell back to TCP");
        // The new connection has no GOAWAY: the next GET reuses it.
        let fourth = t.round_trip(&request("GET", "/fourth"), &limits).map_err(io::Error::other)?;
        assert_eq!((fourth.body.as_slice(), dials.load(Relaxed)), (b"from b".as_slice(), 2), "a healthy idle connection is reused");
        stop(vec![a, b])
    }

    fn assert_session_reused(
        t: &AltSvcTransport<MockTransport>, dials: &AtomicUsize, limits: &NetLimits,
        path: &str, body: &[u8],
    ) -> io::Result<()> {
        let req = request("GET", path);
        let res = t.round_trip(&req, limits).map_err(io::Error::other)?;
        assert_eq!((res.status, res.body.as_slice()), (200, body));
        assert_eq!(dials.load(Relaxed), 1);
        assert!(t.alternative(&req.url.origin()).is_some());
        assert_eq!((t.last_fallback(), t.inner.requests().len()), (None, 1));
        Ok(())
    }

    #[test]
    fn h3_local_message_error_surfaces_invalid_http_and_keeps_session_not_broken() -> io::Result<()> {
        let a = server(Serve::ValidationCases)?;
        let (t, dials) = transport(&[("GET", "/seed", b"seed")], &[&a]);
        let limits = NetLimits::default();
        t.round_trip(&request("GET", "/seed"), &limits).map_err(io::Error::other)?;
        let bad = t.round_trip(&request("GET", "/bad-204"), &limits);
        assert!(matches!(bad, Err(NetError::InvalidHttp("forbidden content-length"))), "{bad:?}");
        assert_session_reused(&t, &dials, &limits, "/ok", b"healthy")?;
        stop(vec![a])
    }

    #[test]
    fn h3_request_and_response_header_limits_preserve_live_session() -> io::Result<()> {
        let a = server(Serve::ValidationCases)?;
        let (t, dials) = transport(&[("GET", "/seed", b"seed")], &[&a]);
        let limits = NetLimits { max_headers: 4, max_head_bytes: 256, ..NetLimits::default() };
        t.round_trip(&request("GET", "/seed"), &limits).map_err(io::Error::other)?;
        assert_session_reused(&t, &dials, &limits, "/warm", b"ok")?;
        for method in ["GET", "POST"] {
            let mut req = request(method, "/big");
            req.headers.push(("x-big".into(), "a".repeat(300).into()));
            let result = t.round_trip(&req, &limits);
            assert!(matches!(result, Err(NetError::HeadersTooLarge)), "{method}: {result:?}");
        }
        let mut ctrl = request("GET", "/ctrl");
        ctrl.headers.push(("x-ctrl".into(), "\x01".into()));
        for req in [request("CONNECT", "/tunnel"), ctrl] {
            let result = t.round_trip(&req, &limits);
            assert!(matches!(result, Err(NetError::InvalidHttp(_))), "{result:?}");
        }
        assert_eq!(a.1.requests.load(Relaxed), 1, "local validation kept all four requests off the wire");
        assert_session_reused(&t, &dials, &limits, "/after", b"ok")?;
        let large = request("GET", "/large-header");
        let res = t.round_trip(&large, &NetLimits::default()).map_err(io::Error::other)?;
        assert_eq!(res.headers[0].1.len(), 200 * 1024);
        for path in ["/many-headers", "/huge-header"] {
            let result = t.round_trip(&request("GET", path), &limits);
            assert!(matches!(result, Err(NetError::HeadersTooLarge)), "{path}: {result:?}");
        }
        assert_session_reused(&t, &dials, &limits, "/ok", b"healthy")?;
        stop(vec![a])
    }

}
