//! Keep Fetch in charge of the wire request, including every redirect. The
//! worker takes the live body only once Fetch has approved the response head.
use makepad_web_net::{cors::check_origin, AddressSpace, CancelToken, CredentialsMode, DetailedFetchResponse,
    FetchMetadata, FetchRequest, Headers, IncomingBody, NetError, NetLimits, NetTransport, Origin, OutgoingBody,
    RawHttpRequest, RawHttpResponse, RedirectMode, RequestAuthRecord, RequestMode, ResponseMetadata,
    SharedFetchClient, StreamRequest, StreamResponse, Url};
use makepad_web_net::fetch::CacheMode;
use std::sync::Arc;
use std::cell::RefCell;
use std::time::Instant;

pub(crate) struct Exchange {
    pub cancel: CancelToken,
    pub keepalive: bool,
    pub upload: Option<IncomingBody>,
    pub last_id: Option<String>,
}

pub(crate) struct Body {
    pub reader: IncomingBody,
    pub cache: Option<Box<makepad_web_net::http_cache::StreamCacheWrite>>,
    pub auth: Option<RequestAuthRecord>,
    _link: Arc<dyn Fn() + Send + Sync>,
}

/// Told the fields of each 103 (Early Hints) answer, with the URL of the hop it answers.
pub(crate) type HopHints = Arc<dyn Fn(&Url, &Headers) + Send + Sync>;

/// The profile client owns the only cache and preflight table. Its transport
/// runs synchronously on the calling worker. Scope the body handoff to that
/// call, including across nested fetches and unwinding.
pub(crate) struct Transport<T> { pub inner: T, pub buffered: bool }

enum Operation {
    Head(HeadTransport),
    Cancellable(CancelToken),
}

thread_local! {
    static OPERATION: RefCell<Option<Operation>> = const { RefCell::new(None) };
}

fn scoped<R>(op: Operation, run: impl FnOnce() -> R) -> (R, Operation) {
    struct Restore(Option<Operation>);
    impl Drop for Restore {
        fn drop(&mut self) { OPERATION.replace(self.0.take()); }
    }
    let _restore = Restore(OPERATION.replace(Some(op)));
    (run(), OPERATION.take().unwrap())
}

/// Keep normal Fetch processing (including compressed bodies and cache
/// writes) while a page owns the buffered request and all its redirect hops.
pub(crate) fn cancellable<R>(cancel: CancelToken, run: impl FnOnce() -> R) -> R {
    scoped(Operation::Cancellable(cancel), run).0
}

impl<T: NetTransport> NetTransport for Transport<T> {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.round_trip_with_metadata(req, limits).map(|(r, _)| r)
    }

    fn round_trip_with_metadata(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        match OPERATION.take() {
            None => self.inner.round_trip_with_metadata(req, limits),
            Some(Operation::Cancellable(cancel)) => {
                let result = self.inner.round_trip_cancellable(req, limits, &cancel);
                OPERATION.replace(Some(Operation::Cancellable(cancel)));
                result
            }
            Some(Operation::Head(mut transport)) => {
                let result = transport.round_trip(&self.inner, req, limits);
                OPERATION.replace(Some(Operation::Head(transport)));
                result
            }
        }
    }
}

pub(crate) fn fetch<T: NetTransport>(client: &SharedFetchClient<Transport<T>>, request: FetchRequest,
    meta: FetchMetadata, exchange: &mut Exchange, force_preflight: bool, cache_mode: CacheMode,
    redirects: Option<&crate::csp::RedirectCheck>, hints: Option<HopHints>) -> Result<(DetailedFetchResponse, Option<Body>), NetError> {
    let asked = request.url.clone();
    let space = if request.mode == RequestMode::Navigate { AddressSpace::Local }
        else { request.origin.as_ref().map_or(AddressSpace::Public, |o| client.address_spaces().of(o)) };
    let transport = HeadTransport {
        origin: request.origin.clone(), space,
        no_cors: request.mode == RequestMode::NoCors,
        cross_origin: request.origin.as_ref().is_some_and(|o| !o.same_origin(&asked.origin())),
        credentials: request.credentials, force_preflight, follow: request.redirect == RedirectMode::Follow,
        cancel: exchange.cancel.clone(), last_id: exchange.last_id.clone(), hints,
        hop: Hop { upload: exchange.upload.take(), preflight: None, body: None, auth: None },
    };
    let (result, op) = scoped(Operation::Head(transport), || client.fetch_stream_head(
        request, meta, cache_mode, &|next| {
            if redirects.is_some_and(|check| !check.allows(&asked, next)) { return false; }
            // The next hop can be a cache hit with no transport call.
            OPERATION.with_borrow_mut(|op| {
                let Some(Operation::Head(t)) = op else { return false };
                t.cross_origin |= t.origin.as_ref().is_some_and(|o| !o.same_origin(&next.origin()));
                if let Some(previous) = t.hop.body.take() {
                    t.hop.auth = previous.auth;
                    if let Some(auth) = &mut t.hop.auth {
                        if auth.redirect(next.clone(), true).is_err() { return false; }
                    }
                }
                true
            })
        }));
    let (detail, pending) = result?;
    let Operation::Head(mut transport) = op else { unreachable!() };
    let Some(mut body) = transport.hop.body.take() else { return Ok((detail, None)) };
    if let Some(auth) = &mut body.auth { auth.expose_response(true)?; }
    if transport.no_cors && transport.cross_origin && body.reader.trailers().is_some() {
        if let Some(auth) = &mut body.auth {
            auth.integrity(&body.reader, !transport.cancel.is_cancelled())?;
            auth.cache(false)?;
        }
        return Ok((detail, None));
    }
    body.cache = pending;
    Ok((detail, Some(body)))
}

struct Hop {
    upload: Option<IncomingBody>,
    preflight: Option<Url>,
    body: Option<Body>,
    auth: Option<RequestAuthRecord>,
}

struct HeadTransport {
    origin: Option<Origin>,
    no_cors: bool,
    cross_origin: bool,
    space: AddressSpace,
    credentials: CredentialsMode,
    force_preflight: bool,
    follow: bool,
    cancel: CancelToken,
    last_id: Option<String>,
    hints: Option<HopHints>,
    hop: Hop,
}

fn header<'a>(req: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

impl HeadTransport {
    fn send(&self, transport: &impl NetTransport, req: &RawHttpRequest, limits: &NetLimits, upload: Option<IncomingBody>,
        preflight: bool) -> Result<(RawHttpResponse, Option<Body>, ResponseMetadata), NetError> {
        if self.cancel.is_cancelled() { return Err(NetError::Aborted); }
        let mut wire = StreamRequest::new(req.method.clone(), req.url.clone());
        // A pull crosses the worker boundary and runs a JS checkpoint.
        // Let live bodies return a download-sized window of ready data.
        wire.window = crate::fetch_worker::DOWNLOAD_CHUNK_BYTES;
        wire.limits = limits.clone();
        wire.headers = req.headers.clone();
        if !preflight {
            if let Some(id) = self.last_id.as_deref().filter(|s| !s.is_empty()) {
                wire.headers.push(("Last-Event-ID".into(), id.into()));
            }
            if let Some(hints) = &self.hints {
                let (hints, hop) = (hints.clone(), req.url.clone());
                wire.on_early_hints = Some(Arc::new(move |headers: &Headers| hints(&hop, headers)));
            }
        }
        wire.body = match upload {
            Some(reader) => OutgoingBody::Stream(reader),
            None => OutgoingBody::Bytes(Arc::from(req.body.as_slice())),
        };
        let replay = wire.body.replayability();
        // Closing a redirect or OPTIONS body must not abort the next hop.
        let token = CancelToken::new();
        let child = token.clone();
        let link = self.cancel.on_cancel(move || child.cancel());
        let started = Instant::now();
        let StreamResponse { head, body } = transport.round_trip_stream(wire, token)?;
        if self.cancel.is_cancelled() { return Err(NetError::Aborted); }
        let us = started.elapsed().as_micros().min(u32::MAX as u128) as u32;
        let timing = body.head_timing().unwrap_or(makepad_web_net::NetTiming {
            total_us: us, ttfb_us: us, ..Default::default()
        });
        let meta = ResponseMetadata { peer_ip: head.peer_ip, timing };
        let response = RawHttpResponse { status: head.status, status_text: head.status_text, headers: head.headers, body: Vec::new() };
        if let Some(peer) = meta.peer_ip {
            if AddressSpace::of(peer) < self.space { return Err(NetError::Cors); }
        }
        if preflight { return Ok((response, None, meta)); }
        if self.follow && matches!(response.status, 301 | 302 | 303 | 307 | 308)
            && response.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("location")) {
            // Fetch disallows retrying a one-shot body before the POST rewrite,
            // except for a 303 which explicitly discards that body.
            if matches!(replay, makepad_web_net::Replayability::OneShot) && response.status != 303 {
                return Err(NetError::InvalidHttp("cannot redirect a stream upload"));
            }
            replay.for_redirect(&req.method, response.status)?;
        }
        Ok((response, Some(Body { reader: body, auth: None, cache: None, _link: link }), meta))
    }
}

impl HeadTransport {
    fn round_trip(&mut self, transport: &impl NetTransport, req: &RawHttpRequest, limits: &NetLimits)
        -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        if req.method == "OPTIONS" && header(req, "access-control-request-method").is_some() {
            let (response, _, meta) = self.send(transport, req, limits, None, true)?;
            self.hop.preflight = Some(req.url.clone());
            return Ok((response, meta));
        }
        if self.force_preflight && self.hop.preflight.take().as_ref() != Some(&req.url) {
            if let Some(origin) = header(req, "origin").filter(|origin| *origin != req.url.origin().to_string()) {
                let mut headers = vec![("Access-Control-Request-Method".into(), req.method.clone()),
                    ("Accept".into(), "*/*".into())];
                for (k, v) in &req.headers {
                    if ["origin", "user-agent", "accept-language", "sec-fetch-mode", "sec-fetch-site", "sec-fetch-dest"]
                        .iter().any(|name| k.eq_ignore_ascii_case(name)) {
                        headers.push((k.clone(), v.clone()));
                    }
                }
                let preflight = RawHttpRequest { method: "OPTIONS".into(), url: req.url.clone(), headers, body: vec![] };
                let (response, _, _) = self.send(transport, &preflight, limits, None, true)?;
                if !(200..300).contains(&response.status) { return Err(NetError::Cors); }
                let origin = if origin == "null" { Origin::opaque() } else { self.origin.clone().ok_or(NetError::Cors)? };
                check_origin(&response.headers, &origin, self.credentials)?;
            }
        }
        let mut auth = self.hop.auth.take().unwrap_or_else(|| RequestAuthRecord::new(req.url.clone()));
        auth.dispatch(!self.cancel.is_cancelled())?;
        let upload = self.hop.upload.take();
        let (mut response, mut body, meta) = self.send(transport, req, limits, upload, false)?;
        // Offline transports have no endpoint. Do not invent a peer for them.
        if let (Some(peer), Some(body)) = (meta.peer_ip, &mut body) {
            auth.endpoint(peer, AddressSpace::of(peer) >= self.space)?;
            auth.connection(false, !self.cancel.is_cancelled())?;
            body.auth = Some(auth);
        }
        // An opaque body is never streamed to script. Fetch must run ORB on
        // the actual decoded representation, not a head's empty placeholder.
        let redirect = matches!(response.status, 301 | 302 | 303 | 307 | 308)
            && response.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("location"));
        if self.no_cors && self.cross_origin && !redirect && req.method != "HEAD"
            && !matches!(response.status, 101 | 103 | 204 | 205 | 304) {
            if let Some(body) = &mut body {
                response.body = body.reader.collect_bounded(limits.max_body_bytes)?;
            }
        }
        // A 304 uses the previously verified body in the profile cache.
        if response.status != 304 {
            self.hop.body = body;
        }
        Ok((response, meta))
    }
}
