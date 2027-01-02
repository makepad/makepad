#![forbid(unsafe_code)]
//! Browser services a site reaches only through its host: WebSockets, downloads, file URLs,
//! the clipboard, permission state, media devices and on-device AI. The host checks every
//! request against what it knows of the asking document (origin, partition, the last user
//! gesture it delivered) and its own policy, never against what the request says. Each family
//! runs on its own lane, so a slow one never holds up fonts, media, storage or another family.
use super::{invalid, Authority, Caller, Client, Lane, Lanes, Packet, Replier, Result, WireIn, WireOut, MAX_PACKET};
use crate::fetch_worker::DownloadControl;
use crate::{BrokerOp, CapabilityScope, ProcessIncarnation, RuntimeEvent, SiteError};
use makepad_web_net::{self as net, Origin, SharedCookieJar, Url, WsConnection, WsEvent, WsHandshakeRequest, WsLimits, WsMessage};
use makepad_web_types::{self as wt, ClipboardHost, ClipboardPayload, ClipboardReadPolicy, MediaDeviceKind, MediaDevicePolicy};
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(super) const WS_OPEN: u8 = 80;
pub(super) const WS_SEND: u8 = 81;
pub(super) const WS_POLL: u8 = 82;
pub(super) const WS_CLOSE: u8 = 83;
pub(super) const DOWNLOAD_START: u8 = 84;
pub(super) const DOWNLOAD_CANCEL: u8 = 85;
pub(super) const CLIPBOARD_OP: u8 = 86;
pub(super) const PERM_QUERY: u8 = 87;
pub(super) const MEDIA_DEVICE_OP: u8 = 88;
pub(super) const AI_OP: u8 = 89;
pub(super) const FILE_READ: u8 = 90;

const CLIPBOARD_WRITE: u8 = 0;
const CLIPBOARD_READ: u8 = 1;
const CLIPBOARD_POLL: u8 = 2;

const DOWNLOAD_FETCH: u8 = 0;
const DOWNLOAD_BYTES: u8 = 1;

const ENUMERATE: u8 = 0;
const CAPTURE: u8 = 1;

const WINDOW_AI: u8 = 0;
const WEB_NN: u8 = 1;
const SPEECH: u8 = 2;

const OPEN: u8 = 0;
const TEXT: u8 = 1;
const BINARY: u8 = 2;
const ERROR: u8 = 3;
const CLOSED: u8 = 4;

/// How long a user gesture lets a document use the clipboard or start a download (HTML §6.4.3).
const ACTIVATION: Duration = Duration::from_secs(5);
// Room an event needs beyond its payload in a poll answer.
const EVENT_HEADER: usize = 64;
// A file document reads its file URLs in slices of this size.
const FILE_SLICE: usize = 1 << 20;
// Download ids of the broker, apart from those the in-process fetch worker counts.
const DOWNLOAD_IDS: u64 = 1 << 63;

type Owner = (u64, u64);
type Exchange = Arc<dyn Fn(u8, Vec<u8>) -> Result<Vec<u8>> + Send + Sync>;

/// What the host decided for a site process at launch. A site never states its own policy.
#[derive(Clone, Default)]
pub(super) struct Policy {
    clipboard_read: ClipboardReadPolicy,
    media_devices: MediaDevicePolicy,
    web_gpu: wt::WebGpuPolicy,
    web_audio: wt::WebAudioPolicy,
    user_agent: String,
    wire_profile: net::WireProfile,
    max_ws_message_bytes: usize,
}

impl Policy {
    pub(super) fn new(config: &crate::RuntimeConfig) -> Self {
        Self {
            clipboard_read: config.clipboard_read_policy,
            media_devices: config.media_device_policy,
            web_gpu: config.web_gpu_policy,
            web_audio: config.web_audio_policy,
            user_agent: config.effective_user_agent().to_owned(),
            wire_profile: config.wire_profile,
            max_ws_message_bytes: config.max_ws_message_bytes.min(config.max_js_heap_bytes),
        }
    }
}

struct Socket {
    owner: Owner,
    connection: WsConnection,
    // Events taken from the connection that did not fit the last answer.
    held: VecDeque<WsEvent>,
    parked: Option<Replier>,
    cookies: Option<(Arc<SharedCookieJar>, Url, Origin)>,
}

impl Socket {
    /// The events that fit one answer, or `None` when there are none. Set-Cookie fields of
    /// the handshake go to the jar and never to the site.
    fn drain(&mut self) -> Option<(Result<Vec<u8>>, bool)> {
        let mut events = Vec::new();
        let mut size = 16;
        while let Some(event) = self.held.pop_front().or_else(|| self.connection.try_recv()) {
            let extra = EVENT_HEADER + match &event {
                WsEvent::Open { protocol, extensions, .. } => protocol.len() + extensions.len(),
                WsEvent::Message(WsMessage::Text(text)) => text.len(),
                WsEvent::Message(WsMessage::Binary(bytes)) => bytes.len(),
                WsEvent::Error(error) => error.len(),
                WsEvent::Closed { reason, .. } => reason.len(),
            };
            if size + extra > MAX_PACKET && !events.is_empty() {
                self.held.push_front(event);
                break;
            }
            size += extra;
            events.push(event);
        }
        if events.is_empty() { return None; }
        let mut out = WireOut::default();
        out.u64(self.connection.buffered_amount() as u64).u32(events.len() as u32);
        let mut closed = false;
        for event in events {
            match event {
                WsEvent::Open { protocol, extensions, set_cookies } => {
                    if let Some((jar, url, top)) = &self.cookies {
                        let mut store = jar.lock().unwrap_or_else(|e| e.into_inner());
                        for field in &set_cookies { store.set_cookie_from_response(url, top, field); }
                        drop(store);
                        jar.flush_soon();
                    }
                    out.u8(OPEN).str(&protocol).str(&extensions);
                }
                WsEvent::Message(WsMessage::Text(text)) => { out.u8(TEXT).str(&text); }
                WsEvent::Message(WsMessage::Binary(bytes)) => { out.u8(BINARY).bytes(&bytes); }
                WsEvent::Error(error) => { out.u8(ERROR).str(&error); }
                WsEvent::Closed { code, reason, was_clean } => {
                    closed = true;
                    out.u8(CLOSED).u16(code).str(&reason).bool(was_clean);
                }
            }
        }
        Some((out.finish(), closed))
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    sockets: HashMap<u64, Socket>,
    downloads: HashMap<u64, (u64, DownloadControl)>,
    // A document's clipboard read by its own id, to the id the host asked under.
    reads: HashMap<(u64, u64, u64), u64>,
}

impl State {
    fn issue(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// The host side of the browser services. One instance serves every site process of a
/// browser context.
#[derive(Default)]
pub(super) struct Broker {
    state: Arc<Mutex<State>>,
    // Downloads belong to the context and outlive the process that asked for them.
    downloads: Lanes,
    // Keys the device ids an origin sees, so two origins cannot link a device.
    devices: RandomState,
}

impl Broker {
    pub(super) fn call(&self, authority: &Arc<Authority>, caller: Caller, packet: Packet, reply: Replier) {
        let lane = match packet.kind {
            WS_OPEN | WS_SEND | WS_POLL | WS_CLOSE => Lane::WebSockets,
            DOWNLOAD_START | DOWNLOAD_CANCEL => Lane::Downloads,
            FILE_READ => Lane::Files,
            CLIPBOARD_OP => Lane::Clipboard,
            PERM_QUERY => Lane::Permissions,
            MEDIA_DEVICE_OP => Lane::MediaDevices,
            AI_OP => Lane::Ai,
            _ => return reply.send(Err(invalid())),
        };
        let authority2 = authority.clone();
        // A job that cannot run is dropped, which answers its request.
        let _ = authority.lanes.submit(lane, move || authority2.host.browser.run(&authority2, &caller, packet, reply));
    }

    fn run(&self, authority: &Arc<Authority>, caller: &Caller, packet: Packet, reply: Replier) {
        let bytes = &packet.bytes;
        let result = match packet.kind {
            WS_OPEN => self.ws_open(authority, caller, bytes),
            WS_SEND => self.ws_send(caller, bytes),
            WS_POLL => return self.ws_poll(caller, bytes, reply),
            WS_CLOSE => self.ws_close(caller, bytes),
            DOWNLOAD_START => return self.download(authority, caller, bytes, reply),
            DOWNLOAD_CANCEL => self.cancel_download(caller, bytes),
            FILE_READ => read_file(authority, caller, bytes),
            CLIPBOARD_OP => self.clipboard(authority, caller, bytes),
            PERM_QUERY => permission(authority, caller, bytes),
            MEDIA_DEVICE_OP => self.media_devices(authority, caller, bytes),
            AI_OP => ai(authority, caller, bytes),
            _ => Err(invalid()),
        };
        reply.send(result);
    }

    /// Drops what one closed document held: its sockets and clipboard reads.
    pub(super) fn retire_wire(&self, process: ProcessIncarnation, wire: u64) {
        self.retire(|(p, w)| p == process.0 && w == wire);
    }

    /// Drops what a dead process held. Downloads it started keep running for the host.
    pub(super) fn retire_process(&self, process: ProcessIncarnation) {
        self.retire(|(p, _)| p == process.0);
    }

    fn retire(&self, owned: impl Fn(Owner) -> bool) {
        let mut state = self.state.lock().unwrap();
        let sockets: Vec<_> = state.sockets.extract_if(|_, socket| owned(socket.owner)).collect();
        state.reads.retain(|&(process, wire, _), _| !owned((process, wire)));
        drop(state);
        // Closing aborts each connection; a waiting poll fails as it drops.
        drop(sockets);
    }

    fn owned_socket<'a>(state: &'a mut State, caller: &Caller, id: u64) -> Result<&'a mut Socket> {
        state.sockets.get_mut(&id).filter(|s| s.owner == owner(caller)).ok_or(SiteError::Disconnected)
    }

    fn ws_open(&self, authority: &Arc<Authority>, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut input = WireIn::new(bytes);
        let url = Url::parse(input.str()?).map_err(|_| invalid())?;
        let protocols = (0..input.count(4)?).map(|_| input.str().map(str::to_owned)).collect::<Result<Vec<_>>>()?;
        input.end()?;
        if !matches!(url.scheme(), "ws" | "wss") { return Err(invalid()); }
        let http = Url::parse(&url.as_str().replacen("ws", "http", 1)).map_err(|_| invalid())?;
        if net::is_blocked_port(&http) { return Err(invalid()); }
        let space = authority.admit_network(&caller.origin, &http)?;
        // The host writes the handshake: the document's own origin and the cookies of its
        // partition, HttpOnly ones included, never what the site would claim.
        let top = caller.top_level();
        let jar = authority.host.services.shared_cookies.clone();
        let cookie = jar.as_ref().map(|jar| jar.lock().unwrap_or_else(|e| e.into_inner()).cookie_header_for_request(&http, &top));
        let request = WsHandshakeRequest { url, origin: Some(caller.origin.clone()), protocols, cookie,
            user_agent: authority.policy.user_agent.clone(), wire_profile: authority.policy.wire_profile, random_bytes: crate::web_apis::system_random };
        let mut limits = WsLimits::default();
        limits.max_message_bytes = limits.max_message_bytes.min(authority.policy.max_ws_message_bytes).min(MAX_PACKET - EVENT_HEADER - 16);
        let transport = Dial {
            inner: authority.host.services.ws_transport.clone().unwrap_or_else(|| Arc::new(net::SocketWsTransport::default())),
            space,
        };
        let id = self.state.lock().unwrap().issue();
        let state = Arc::downgrade(&self.state);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let Some(state) = state.upgrade() else { return };
            let mut state = state.lock().unwrap();
            let Some(socket) = state.sockets.get_mut(&id).filter(|s| s.parked.is_some()) else { return };
            let Some((answer, closed)) = socket.drain() else { return };
            let parked = socket.parked.take();
            let gone = closed.then(|| state.sockets.remove(&id));
            drop(state);
            if let Some(parked) = parked { parked.send(answer); }
            drop(gone);
        });
        let connection = WsConnection::spawn(transport, request, limits, Some(wake))
            .map_err(|e| SiteError::InvalidMessage(e.to_string()))?;
        let cookies = jar.map(|jar| (jar, http, top));
        self.state.lock().unwrap().sockets.insert(id, Socket { owner: owner(caller), connection, held: VecDeque::new(), parked: None, cookies });
        WireOut::default().u64(id).finish()
    }

    fn ws_send(&self, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut input = WireIn::new(bytes);
        let id = input.u64()?;
        let message = match input.u8()? {
            TEXT => WsMessage::Text(input.str()?.to_owned()),
            BINARY => WsMessage::Binary(input.bytes()?.to_vec()),
            _ => return Err(invalid()),
        };
        input.end()?;
        let mut state = self.state.lock().unwrap();
        let socket = Self::owned_socket(&mut state, caller, id)?;
        socket.connection.send(message).map_err(|_| SiteError::Disconnected)?;
        WireOut::default().u64(socket.connection.buffered_amount() as u64).finish()
    }

    fn ws_poll(&self, caller: &Caller, bytes: &[u8], reply: Replier) {
        let mut answers = Vec::new();
        let mut state = self.state.lock().unwrap();
        let result = (|| -> Result<_> {
            let mut input = WireIn::new(bytes);
            let id = input.u64()?;
            input.end()?;
            let socket = Self::owned_socket(&mut state, caller, id)?;
            Ok((id, socket.drain()))
        })();
        let gone = match result {
            Ok((id, Some((answer, closed)))) => {
                answers.push((reply, answer));
                closed.then(|| state.sockets.remove(&id))
            }
            Ok((id, None)) => {
                let socket = state.sockets.get_mut(&id).unwrap();
                let empty = WireOut::default().u64(socket.connection.buffered_amount() as u64).u32(0).finish();
                if let Some(older) = socket.parked.replace(reply) { answers.push((older, empty)); }
                None
            }
            Err(e) => {
                answers.push((reply, Err(e)));
                None
            }
        };
        drop(state);
        drop(gone);
        for (reply, answer) in answers { reply.send(answer); }
    }

    fn ws_close(&self, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut input = WireIn::new(bytes);
        let id = input.u64()?;
        let code = if input.bool()? { Some(input.u16()?) } else { None };
        let reason = input.str()?.to_owned();
        input.end()?;
        let mut state = self.state.lock().unwrap();
        Self::owned_socket(&mut state, caller, id)?.connection.close(code, reason);
        Ok(Vec::new())
    }

    fn download(&self, authority: &Arc<Authority>, caller: &Caller, bytes: &[u8], reply: Replier) {
        let started = (|| -> Result<_> {
            let mut input = WireIn::new(bytes);
            let source = input.u8()?;
            let url = Url::parse(input.str()?).map_err(|_| invalid())?;
            let hint = input.str()?.to_owned();
            let body = match source {
                DOWNLOAD_FETCH => None,
                DOWNLOAD_BYTES => Some((input.str()?.to_owned(), input.bytes()?.to_vec())),
                _ => return Err(invalid()),
            };
            input.end()?;
            let sink = authority.host.services.download_sink.clone().ok_or(SiteError::Disconnected)?;
            // A download needs a gesture the host delivered, so a page cannot drop files unasked.
            if !caller.activated_within(ACTIVATION) { return Err(SiteError::Disconnected); }
            authority.authorize_once(CapabilityScope::Downloads { origin: caller.origin.clone() },
                BrokerOp::Download { origin: caller.origin.clone() })?;
            let space = match body {
                None if matches!(url.scheme(), "http" | "https") => Some(authority.admit_network(&caller.origin, &url)?),
                None => return Err(invalid()),
                Some(_) => None,
            };
            let mut state = self.state.lock().unwrap();
            let id = DOWNLOAD_IDS | state.issue();
            let control = DownloadControl::for_id(id);
            state.downloads.insert(id, (caller.peer.process_incarnation.0, control.clone()));
            Ok((id, control, sink, url, hint, body, space))
        })();
        let (id, control, sink, url, hint, body, space) = match started {
            Ok(started) => started,
            Err(e) => return reply.send(Err(e)),
        };
        reply.send(WireOut::default().u64(id).finish());
        let (transport, state) = (authority.net.clone(), self.state.clone());
        let job = move || {
            let send = |event| sink(event, &control);
            let name = |disposition: Option<&str>, mime: &str| crate::PageSession::download_name(disposition, Some(hint.clone()), mime, &url)
                .unwrap_or_else(|| "download".into());
            match (body, space) {
                (Some((mime, bytes)), _) => {
                    let _ = send(RuntimeEvent::DownloadStarted { id, url: url.to_string(), referrer: None, filename: name(None, &mime),
                        mime, total_bytes: Some(bytes.len() as u64) })
                        && send(RuntimeEvent::DownloadChunk { id, bytes })
                        && send(RuntimeEvent::DownloadFinished { id });
                }
                (None, Some(space)) => fetch_download(&*transport, space, id, &url, &control, &send, name),
                (None, None) => {}
            }
            state.lock().unwrap().downloads.remove(&id);
        };
        if self.downloads.submit(Lane::Downloads, job).is_err() {
            self.state.lock().unwrap().downloads.remove(&id);
        }
    }

    fn cancel_download(&self, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut input = WireIn::new(bytes);
        let id = input.u64()?;
        input.end()?;
        let state = self.state.lock().unwrap();
        let (_, control) = state.downloads.get(&id).filter(|(process, _)| *process == caller.peer.process_incarnation.0)
            .ok_or(SiteError::Disconnected)?;
        control.cancel();
        Ok(Vec::new())
    }

    fn clipboard(&self, authority: &Arc<Authority>, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let host = authority.host.services.clipboard_host.as_ref().ok_or(SiteError::Disconnected)?;
        let origin = caller.origin.to_string();
        let secure = secure_context(&caller.origin);
        let mut input = WireIn::new(bytes);
        let op = input.u8()?;
        let mut out = WireOut::default();
        // A refusal travels as text, for the DOMException the page sees.
        let answer = |out: &mut WireOut, result: std::result::Result<(), String>| {
            match result {
                Ok(()) => out.bool(true),
                Err(error) => out.bool(false).str(&error),
            };
        };
        match op {
            CLIPBOARD_WRITE => {
                let payload = read_payload(&mut input)?;
                input.end()?;
                let result = if !secure || !caller.activated_within(ACTIVATION) {
                    Err("Clipboard write needs a user gesture in a secure context".into())
                } else {
                    authority.authorize_once(CapabilityScope::Clipboard { origin: caller.origin.clone(), allow_read: false, allow_write: true },
                        BrokerOp::Clipboard { origin: caller.origin.clone(), write: true })?;
                    payload.checked().and_then(|payload| host.write(&origin, payload))
                };
                answer(&mut out, result);
            }
            CLIPBOARD_READ => {
                let page_id = input.u64()?;
                input.end()?;
                let result = if authority.policy.clipboard_read == ClipboardReadPolicy::DenyAll || !secure
                    || !caller.activated_within(ACTIVATION) {
                    Err("Clipboard read needs a user gesture in a secure context".into())
                } else {
                    authority.authorize_once(CapabilityScope::Clipboard { origin: caller.origin.clone(), allow_read: true, allow_write: false },
                        BrokerOp::Clipboard { origin: caller.origin.clone(), write: false })?;
                    let id = self.state.lock().unwrap().issue();
                    // The host's clipboard may take its time; sockets share the broker's lock.
                    host.request_read(&origin, id).map(|()| { self.state.lock().unwrap().reads.insert(read_key(caller, page_id), id); })
                };
                answer(&mut out, result);
            }
            CLIPBOARD_POLL => {
                let page_id = input.u64()?;
                input.end()?;
                let key = read_key(caller, page_id);
                let id = *self.state.lock().unwrap().reads.get(&key).ok_or(SiteError::Disconnected)?;
                match host.poll_read(id) {
                    None => { out.u8(0); }
                    Some(answer) => {
                        self.state.lock().unwrap().reads.remove(&key);
                        match answer {
                            Ok(payload) => write_payload(out.u8(1), &payload),
                            Err(error) => { out.u8(2).str(&error); }
                        }
                    }
                }
            }
            _ => return Err(invalid()),
        }
        out.finish()
    }

    fn media_devices(&self, authority: &Arc<Authority>, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut input = WireIn::new(bytes);
        let op = input.u8()?;
        input.end()?;
        match op {
            ENUMERATE => {
                let origin = caller.origin.to_string();
                let open = authority.policy.media_devices == MediaDevicePolicy::AllowAllForTests;
                let devices = match &authority.host.services.media_device_host {
                    Some(host) if secure_context(&caller.origin) || open => host.enumerate_raw_devices(),
                    _ => Vec::new(),
                };
                let devices: Vec<_> = devices.into_iter().filter(|d| d.kind != MediaDeviceKind::Display).collect();
                let mut out = WireOut::default();
                out.u32(devices.len() as u32);
                for device in devices {
                    // Labels only after the user let the origin use that kind of device.
                    let granted = open || authority.host.services.media_device_host.as_ref()
                        .and_then(|host| host.cached_permission(&origin, device.kind)).is_some_and(|scope| scope.is_granted());
                    let keyed = |raw: &str| format!("{:016x}", self.devices.hash_one((&origin, raw)));
                    out.u8(device_kind(device.kind)).str(&keyed(&device.raw_device_id)).str(&keyed(&device.raw_group_id))
                        .str(if granted { device.label.as_str() } else { "" }).bool(device.is_default);
                }
                out.finish()
            }
            // Capture frames travel with the media broker's surfaces.
            CAPTURE => Err(SiteError::Disconnected),
            _ => Err(invalid()),
        }
    }
}

fn owner(caller: &Caller) -> Owner { (caller.peer.process_incarnation.0, caller.wire) }

fn read_key(caller: &Caller, page_id: u64) -> (u64, u64, u64) { (caller.peer.process_incarnation.0, caller.wire, page_id) }

/// Secure Contexts §3.1 for a document's origin; an opaque origin is not one.
fn secure_context(origin: &Origin) -> bool {
    matches!(origin, Origin::Tuple { .. }) && Url::parse(&origin.to_string()).is_ok_and(|url| net::is_potentially_trustworthy(&url))
}

fn device_kind(kind: MediaDeviceKind) -> u8 {
    match kind {
        MediaDeviceKind::AudioInput => 0,
        MediaDeviceKind::VideoInput => 1,
        MediaDeviceKind::AudioOutput => 2,
        MediaDeviceKind::Display => 3,
    }
}

fn read_payload(input: &mut WireIn) -> Result<ClipboardPayload> {
    let mut flavour = || -> Result<Option<&[u8]>> { if input.bool()? { input.bytes().map(Some) } else { Ok(None) } };
    let text = flavour()?.map(|b| String::from_utf8(b.to_vec()).map_err(|_| invalid())).transpose()?;
    let html = flavour()?.map(|b| String::from_utf8(b.to_vec()).map_err(|_| invalid())).transpose()?;
    let png = flavour()?.map(<[u8]>::to_vec);
    Ok(ClipboardPayload { text, html, png })
}

fn write_payload(out: &mut WireOut, payload: &ClipboardPayload) {
    for flavour in [payload.text.as_ref().map(String::as_bytes), payload.html.as_ref().map(String::as_bytes), payload.png.as_deref()] {
        out.bool(flavour.is_some());
        if let Some(bytes) = flavour { out.bytes(bytes); }
    }
}

struct Dial {
    inner: Arc<dyn net::WsTransport>,
    space: net::AddressSpace,
}

impl net::WsTransport for Dial {
    fn connect(&self, url: &Url, timeout: Duration) -> std::result::Result<Box<dyn net::WsStream>, net::WsError> {
        net::with_initiator(self.space, || self.inner.connect(url, timeout))
    }
    fn connect_profiled(&self, url: &Url, timeout: Duration, profile: net::H2Profile) -> std::result::Result<Box<dyn net::WsStream>, net::WsError> {
        net::with_initiator(self.space, || self.inner.connect_profiled(url, timeout, profile))
    }
    fn allow_http1_fallback(&self) -> bool { self.inner.allow_http1_fallback() }
}

fn fetch_download(transport: &dyn net::NetTransport, space: net::AddressSpace, id: u64, url: &Url, control: &DownloadControl,
    send: &dyn Fn(RuntimeEvent) -> bool, name: impl Fn(Option<&str>, &str) -> String) {
    let cancel = net::CancelToken::new();
    let failed = |error: String| { send(RuntimeEvent::DownloadFailed { id, error }); };
    let response = match net::with_initiator(space, || transport.round_trip_stream(net::StreamRequest::new("GET", url.clone()), cancel.clone())) {
        Ok(response) => response,
        Err(e) => return failed(e.to_string()),
    };
    if !(200..300).contains(&response.head.status) { return failed(format!("HTTP {}", response.head.status)); }
    let header = |name: &str| response.head.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let mime = header("content-type").and_then(|v| v.split(';').next()).unwrap_or("").trim().to_ascii_lowercase();
    let total_bytes = header("content-length").and_then(|v| v.trim().parse().ok());
    let filename = name(header("content-disposition"), &mime);
    if !send(RuntimeEvent::DownloadStarted { id, url: url.to_string(), referrer: None, filename, mime, total_bytes }) {
        return cancel.cancel();
    }
    let mut body = response.body;
    loop {
        if control.is_canceled() {
            cancel.cancel();
            return failed("canceled".into());
        }
        match body.next_chunk() {
            Ok(Some(chunk)) => if !send(RuntimeEvent::DownloadChunk { id, bytes: chunk.to_vec() }) { return cancel.cancel() },
            Ok(None) => { send(RuntimeEvent::DownloadFinished { id }); return; }
            Err(e) => return failed(e.to_string()),
        }
    }
}

/// A slice of a file URL for a document loaded from a file, when the host allows file URLs.
/// A document of the web never reaches the file system.
fn read_file(authority: &Arc<Authority>, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut input = WireIn::new(bytes);
    let url = Url::parse(input.str()?).map_err(|_| invalid())?;
    let offset = input.u64()?;
    input.end()?;
    if !authority.host.services.allow_file_urls || url.scheme() != "file" || !authority.files.lock().unwrap().contains(&caller.wire) {
        return Err(SiteError::Disconnected);
    }
    let scope = CapabilityScope::Network { top_site: net::origin::SchemefulSite::from_origin(&caller.origin),
        origin: caller.origin.clone(), allow_file_origin: true, allow_local_network: false };
    authority.authorize_once(scope, BrokerOp::Network { origin: caller.origin.clone(), local: false, file: true })?;
    let path = std::path::PathBuf::from(crate::session::percent_decoded(url.path()));
    let mut file = std::fs::File::open(&path).map_err(|_| SiteError::Disconnected)?;
    let total = file.metadata().ok().filter(|m| m.is_file()).ok_or(SiteError::Disconnected)?.len();
    let mut slice = Vec::with_capacity(FILE_SLICE.min(total.saturating_sub(offset) as usize));
    file.seek(SeekFrom::Start(offset)).and_then(|_| file.by_ref().take(FILE_SLICE as u64).read_to_end(&mut slice))
        .map_err(|_| SiteError::Disconnected)?;
    WireOut::default().u64(total).bytes(&slice).finish()
}

/// The state a request for permission `name` would meet now, from the host's own stores.
fn permission(authority: &Arc<Authority>, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut input = WireIn::new(bytes);
    let name = input.str()?;
    input.end()?;
    let (services, policy) = (&authority.host.services, &authority.policy);
    let origin = caller.origin.to_string();
    let secure = secure_context(&caller.origin);
    let state = match name {
        "camera" | "microphone" => {
            let kind = if name == "camera" { MediaDeviceKind::VideoInput } else { MediaDeviceKind::AudioInput };
            match &services.media_device_host {
                _ if policy.media_devices == MediaDevicePolicy::AllowAllForTests => PermissionState::Granted,
                None => PermissionState::Denied,
                _ if !secure => PermissionState::Denied,
                Some(host) => match host.cached_permission(&origin, kind) {
                    Some(wt::PermissionScope::Denied) => PermissionState::Denied,
                    Some(scope) if scope.is_granted() => PermissionState::Granted,
                    _ => PermissionState::Prompt,
                },
            }
        }
        "clipboard-read" => match policy.clipboard_read {
            _ if services.clipboard_host.is_none() || !secure => PermissionState::Denied,
            ClipboardReadPolicy::DenyAll => PermissionState::Denied,
            ClipboardReadPolicy::PromptPerOrigin => PermissionState::Prompt,
            ClipboardReadPolicy::AllowAllForTests => PermissionState::Granted,
        },
        "clipboard-write" if services.clipboard_host.is_some() && secure => PermissionState::Granted,
        "clipboard-write" => PermissionState::Denied,
        "web-audio" => match policy.web_audio {
            wt::WebAudioPolicy::Disabled => PermissionState::Denied,
            wt::WebAudioPolicy::AllowAll => PermissionState::Granted,
            wt::WebAudioPolicy::PromptPerOrigin if services.web_audio_permissions.as_ref()
                .is_some_and(|store| store.is_allowed(wt::WebAudioPolicy::PromptPerOrigin, &origin)) => PermissionState::Granted,
            wt::WebAudioPolicy::PromptPerOrigin => PermissionState::Prompt,
        },
        "webgl" | "webgpu" => {
            let api = if name == "webgl" { wt::Web3dApi::WebGl2 } else { wt::Web3dApi::WebGpu };
            let store = services.web_3d_permissions.as_ref();
            match policy.web_gpu {
                _ if store.is_some_and(|s| s.is_allowed(policy.web_gpu, &origin, secure, api)) => PermissionState::Granted,
                wt::WebGpuPolicy::PromptPerOrigin if store.is_some_and(|s| s.decision_for(&origin) != wt::Web3dOriginDecision::Deny) =>
                    PermissionState::Prompt,
                _ => PermissionState::Denied,
            }
        }
        _ => PermissionState::Unsupported,
    };
    WireOut::default().u8(state as u8).finish()
}

/// Whether on-device AI is there for the document; sessions themselves stay with the host.
fn ai(authority: &Arc<Authority>, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
    let services = &authority.host.services;
    let secure = secure_context(&caller.origin);
    let mut input = WireIn::new(bytes);
    let op = input.u8()?;
    let mut out = WireOut::default();
    match op {
        WINDOW_AI => {
            let kind = match input.u8()? {
                0 => wt::ai::WindowAiTaskKind::Prompt,
                1 => wt::ai::WindowAiTaskKind::Summarizer,
                2 => wt::ai::WindowAiTaskKind::Translator,
                3 => wt::ai::WindowAiTaskKind::LanguageDetector,
                _ => return Err(invalid()),
            };
            input.end()?;
            let availability = services.window_ai.as_ref().filter(|_| secure)
                .map_or(wt::ai::WindowAiAvailability::Unavailable, |ai| ai.availability(kind, &caller.origin.to_string()));
            out.u8(match availability {
                wt::ai::WindowAiAvailability::Unavailable => 0,
                wt::ai::WindowAiAvailability::Downloadable => 1,
                wt::ai::WindowAiAvailability::Downloading => 2,
                wt::ai::WindowAiAvailability::Available => 3,
            });
        }
        WEB_NN => {
            let device = match input.u8()? {
                0 => wt::ai::WebNnDeviceType::Cpu,
                1 => wt::ai::WebNnDeviceType::Gpu,
                2 => wt::ai::WebNnDeviceType::Npu,
                _ => return Err(invalid()),
            };
            input.end()?;
            match services.web_nn.as_ref().filter(|_| secure).map(|nn| nn.capabilities(device)).filter(|caps| caps.available) {
                Some(caps) => { out.bool(true).str(&caps.backend_name).u64(caps.max_tensor_bytes).u64(caps.max_context_vram_bytes); }
                None => { out.bool(false); }
            }
        }
        SPEECH => {
            input.end()?;
            out.bool(services.speech.as_ref().is_some_and(|speech| speech.stt_available()));
        }
        _ => return Err(invalid()),
    }
    out.finish()
}

/// A permission state as the Permissions API names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionState { Granted, Prompt, Denied, Unsupported }

/// One device as the document may see it: ids keyed to its origin, a label once granted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteMediaDevice {
    pub kind: MediaDeviceKind,
    pub device_id: String,
    pub group_id: String,
    pub label: String,
    pub is_default: bool,
}

/// What a WebSocket poll brought: the bytes still unsent and the events since the last poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SocketEvents {
    pub buffered_amount: u64,
    pub events: Vec<WsEvent>,
}

/// A site document's browser services through its broker channel.
#[derive(Clone)]
pub struct ServicesClient {
    exchange: Exchange,
}

impl ServicesClient {
    pub fn new(exchange: Exchange) -> Self { Self { exchange } }

    fn ask<T>(&self, kind: u8, write: impl FnOnce(&mut WireOut), read: impl FnOnce(&mut WireIn) -> Result<T>) -> Result<T> {
        let mut out = WireOut::default();
        write(&mut out);
        let bytes = (self.exchange)(kind, out.finish()?)?;
        let mut input = WireIn::new(&bytes);
        let value = read(&mut input)?;
        input.end()?;
        Ok(value)
    }

    /// Opens a WebSocket the host dials and frames; the answer is its id.
    pub fn ws_open(&self, url: &Url, protocols: &[String]) -> Result<u64> {
        self.ask(WS_OPEN, |out| {
            out.str(&url.as_str()).u32(protocols.len() as u32);
            for protocol in protocols { out.str(protocol); }
        }, |input| input.u64())
    }

    /// Queues a message; the answer is the socket's buffered amount.
    pub fn ws_send(&self, socket: u64, message: &WsMessage) -> Result<u64> {
        self.ask(WS_SEND, |out| {
            match message {
                WsMessage::Text(text) => out.u64(socket).u8(TEXT).str(text),
                WsMessage::Binary(bytes) => out.u64(socket).u8(BINARY).bytes(bytes),
            };
        }, |input| input.u64())
    }

    /// Waits for the socket's next events.
    pub fn ws_poll(&self, socket: u64) -> Result<SocketEvents> {
        self.ask(WS_POLL, |out| { out.u64(socket); }, |input| {
            let buffered_amount = input.u64()?;
            let events = (0..input.count(1)?).map(|_| -> Result<WsEvent> {
                Ok(match input.u8()? {
                    OPEN => WsEvent::Open { protocol: input.str()?.into(), extensions: input.str()?.into(), set_cookies: Vec::new() },
                    TEXT => WsEvent::Message(WsMessage::Text(input.str()?.into())),
                    BINARY => WsEvent::Message(WsMessage::Binary(input.bytes()?.into())),
                    ERROR => WsEvent::Error(input.str()?.into()),
                    CLOSED => WsEvent::Closed { code: input.u16()?, reason: input.str()?.into(), was_clean: input.bool()? },
                    _ => return Err(invalid()),
                })
            }).collect::<Result<_>>()?;
            Ok(SocketEvents { buffered_amount, events })
        })
    }

    pub fn ws_close(&self, socket: u64, code: Option<u16>, reason: &str) -> Result<()> {
        self.ask(WS_CLOSE, |out| {
            out.u64(socket).bool(code.is_some());
            if let Some(code) = code { out.u16(code); }
            out.str(reason);
        }, |_| Ok(()))
    }

    /// Asks the host to download `url` into the browser's downloads; the answer is its id.
    pub fn download_url(&self, url: &Url, filename_hint: &str) -> Result<u64> {
        self.ask(DOWNLOAD_START, |out| { out.u8(DOWNLOAD_FETCH).str(&url.as_str()).str(filename_hint); }, |input| input.u64())
    }

    /// Hands the host bytes the document holds, such as a blob, to save as a download.
    pub fn download_bytes(&self, url: &Url, filename_hint: &str, mime: &str, bytes: &[u8]) -> Result<u64> {
        self.ask(DOWNLOAD_START, |out| { out.u8(DOWNLOAD_BYTES).str(&url.as_str()).str(filename_hint).str(mime).bytes(bytes); },
            |input| input.u64())
    }

    pub fn cancel_download(&self, id: u64) -> Result<()> {
        self.ask(DOWNLOAD_CANCEL, |out| { out.u64(id); }, |_| Ok(()))
    }

    /// One slice of a file URL from `offset`, with the file's whole length.
    pub fn read_file(&self, url: &Url, offset: u64) -> Result<(u64, Vec<u8>)> {
        self.ask(FILE_READ, |out| { out.str(&url.as_str()).u64(offset); }, |input| Ok((input.u64()?, input.bytes()?.to_vec())))
    }

    pub fn permission(&self, name: &str) -> Result<PermissionState> {
        self.ask(PERM_QUERY, |out| { out.str(name); }, |input| Ok(match input.u8()? {
            0 => PermissionState::Granted,
            1 => PermissionState::Prompt,
            2 => PermissionState::Denied,
            3 => PermissionState::Unsupported,
            _ => return Err(invalid()),
        }))
    }

    pub fn media_devices(&self) -> Result<Vec<SiteMediaDevice>> {
        self.ask(MEDIA_DEVICE_OP, |out| { out.u8(ENUMERATE); }, |input| (0..input.count(14)?).map(|_| -> Result<SiteMediaDevice> {
            let kind = match input.u8()? {
                0 => MediaDeviceKind::AudioInput,
                1 => MediaDeviceKind::VideoInput,
                2 => MediaDeviceKind::AudioOutput,
                3 => MediaDeviceKind::Display,
                _ => return Err(invalid()),
            };
            Ok(SiteMediaDevice { kind, device_id: input.str()?.into(), group_id: input.str()?.into(), label: input.str()?.into(),
                is_default: input.bool()? })
        }).collect())
    }

    pub fn window_ai_availability(&self, kind: wt::ai::WindowAiTaskKind) -> Result<wt::ai::WindowAiAvailability> {
        let kind = match kind {
            wt::ai::WindowAiTaskKind::Prompt => 0,
            wt::ai::WindowAiTaskKind::Summarizer => 1,
            wt::ai::WindowAiTaskKind::Translator => 2,
            wt::ai::WindowAiTaskKind::LanguageDetector => 3,
        };
        self.ask(AI_OP, |out| { out.u8(WINDOW_AI).u8(kind); }, |input| Ok(match input.u8()? {
            0 => wt::ai::WindowAiAvailability::Unavailable,
            1 => wt::ai::WindowAiAvailability::Downloadable,
            2 => wt::ai::WindowAiAvailability::Downloading,
            3 => wt::ai::WindowAiAvailability::Available,
            _ => return Err(invalid()),
        }))
    }

    /// The backend name and limits of WebNN on `device`, when the host offers it.
    pub fn web_nn(&self, device: wt::ai::WebNnDeviceType) -> Result<Option<(String, u64, u64)>> {
        let device = match device {
            wt::ai::WebNnDeviceType::Cpu => 0,
            wt::ai::WebNnDeviceType::Gpu => 1,
            wt::ai::WebNnDeviceType::Npu => 2,
        };
        self.ask(AI_OP, |out| { out.u8(WEB_NN).u8(device); }, |input| {
            if !input.bool()? { return Ok(None); }
            Ok(Some((input.str()?.into(), input.u64()?, input.u64()?)))
        })
    }

    pub fn speech_recognition_available(&self) -> Result<bool> {
        self.ask(AI_OP, |out| { out.u8(SPEECH); }, |input| input.bool())
    }
}

/// The clipboard of a site document: the host decides with the origin and gestures it knows.
struct BrokerClipboard(ServicesClient);

impl ClipboardHost for BrokerClipboard {
    fn write(&self, _origin: &str, payload: ClipboardPayload) -> std::result::Result<(), String> {
        self.0.ask(CLIPBOARD_OP, |out| write_payload(out.u8(CLIPBOARD_WRITE), &payload),
            |input| Ok(if input.bool()? { Ok(()) } else { Err(input.str()?.to_owned()) })).map_err(|e| e.to_string())?
    }

    fn request_read(&self, _origin: &str, request_id: u64) -> std::result::Result<(), String> {
        self.0.ask(CLIPBOARD_OP, |out| { out.u8(CLIPBOARD_READ).u64(request_id); },
            |input| Ok(if input.bool()? { Ok(()) } else { Err(input.str()?.to_owned()) })).map_err(|e| e.to_string())?
    }

    fn poll_read(&self, request_id: u64) -> Option<std::result::Result<ClipboardPayload, String>> {
        let answer = self.0.ask(CLIPBOARD_OP, |out| { out.u8(CLIPBOARD_POLL).u64(request_id); }, |input| Ok(match input.u8()? {
            0 => None,
            1 => Some(Ok(read_payload(input)?)),
            2 => Some(Err(input.str()?.to_owned())),
            _ => return Err(invalid()),
        }));
        answer.unwrap_or_else(|e| Some(Err(e.to_string())))
    }
}

pub(super) fn install(client: &Client, config: &mut crate::RuntimeConfig) {
    let client = client.clone();
    let services = ServicesClient::new(Arc::new(move |kind, bytes| client.call(kind, bytes)));
    config.clipboard_host = Some(Arc::new(BrokerClipboard(services)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::font_broker::{FontPack, HostFontSource, FONT_LOOKUP};
    use super::super::tests::test_authority;
    use super::super::HostTransportServices;
    use crate::{AuthenticatedPeer, BrowserContextId, CapabilityBroker};
    use std::sync::mpsc;
    use std::time::Instant;

    struct Fonts;

    impl HostFontSource for Fonts {
        fn generation(&self) -> u64 { 1 }
        fn pack(&self) -> FontPack { FontPack { generation: 1, bundled: Vec::new(), script: [Vec::new(), Vec::new()], fallbacks: Vec::new(), families: Vec::new() } }
        fn lookup(&self, _: &str, _: u16, _: bool) -> Option<Vec<super::super::BrokerFace>> { Some(Vec::new()) }
        fn watch(&self, _: Arc<dyn Fn() + Send + Sync>) {}
    }

    // A clipboard that holds every write until the test lets it go.
    struct SlowClipboard {
        entered: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
        memory: wt::MemoryClipboardHost,
    }

    impl ClipboardHost for SlowClipboard {
        fn write(&self, origin: &str, payload: ClipboardPayload) -> std::result::Result<(), String> {
            let _ = self.entered.lock().unwrap().send(());
            let _ = self.release.lock().unwrap().recv_timeout(Duration::from_secs(5));
            self.memory.write(origin, payload)
        }
        fn request_read(&self, origin: &str, id: u64) -> std::result::Result<(), String> { self.memory.request_read(origin, id) }
        fn poll_read(&self, id: u64) -> Option<std::result::Result<ClipboardPayload, String>> { self.memory.poll_read(id) }
    }

    fn authority(services: crate::HostServiceBundle, policy: Policy) -> Arc<Authority> {
        let host = Arc::new(HostTransportServices::new(services, None).with_font_source(Arc::new(Fonts)));
        let peer = AuthenticatedPeer { context_id: BrowserContextId(2), process_incarnation: ProcessIncarnation(17) };
        let mut authority = test_authority(peer, Arc::new(CapabilityBroker::new()), Arc::new(net::MockTransport::default()), host);
        authority.policy = policy;
        let authority = Arc::new(authority);
        for (wire, url) in [(1, "https://a.test/"), (2, "https://b.test/"), (3, "http://plain.test/")] {
            authority.tabs.lock().unwrap().insert(wire, Url::parse(url).unwrap().origin());
        }
        authority
    }

    fn exchange(authority: &Arc<Authority>, wire: u64) -> Exchange {
        let authority = authority.clone();
        Arc::new(move |kind, bytes| {
            let (send, answer) = mpsc::sync_channel(1);
            authority.dispatch(Packet::new(kind, wire, bytes), Replier::new(move |r| { let _ = send.send(r); }));
            answer.recv_timeout(Duration::from_secs(5)).map_err(|_| SiteError::Timeout)?
        })
    }

    fn gesture(authority: &Authority, wire: u64) { authority.activation.lock().unwrap().insert(wire, Instant::now()); }

    #[test]
    fn a_slow_service_never_holds_up_fonts_and_the_clipboard_follows_gestures_and_origins() {
        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let clipboard = Arc::new(SlowClipboard { entered: Mutex::new(entered), release: Mutex::new(release_rx),
            memory: wt::MemoryClipboardHost::new(ClipboardPayload::text("host text")) });
        let services = crate::HostServiceBundle { clipboard_host: Some(clipboard.clone()), ..Default::default() };
        let authority = authority(services, Policy { clipboard_read: ClipboardReadPolicy::AllowAllForTests, ..Policy::default() });
        let site = BrokerClipboard(ServicesClient::new(exchange(&authority, 1)));
        assert!(site.write("https://forged.test", ClipboardPayload::text("x")).is_err(), "a write needs a host-seen gesture");
        gesture(&authority, 1);

        // The write blocks in the host's clipboard; a font lookup on the same channel still answers.
        let writer = std::thread::spawn(move || site.write("ignored", ClipboardPayload::text("from a")));
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        let mut lookup = WireOut::default();
        lookup.str("Arial").u16(400).bool(false);
        let font = exchange(&authority, 1)(FONT_LOOKUP, lookup.finish().unwrap()).unwrap();
        assert_eq!(font[0], 1, "the family settled");
        assert!(started.elapsed() < Duration::from_secs(2), "fonts never wait for the clipboard");
        assert!(!writer.is_finished());
        release.send(()).unwrap();
        assert_eq!(writer.join().unwrap(), Ok(()));

        // A read answers once, under the document's own id; another document cannot poll it.
        let site = BrokerClipboard(ServicesClient::new(exchange(&authority, 1)));
        site.request_read("ignored", 7).unwrap();
        assert_eq!(BrokerClipboard(ServicesClient::new(exchange(&authority, 2))).poll_read(7).map(|r| r.is_err()), Some(true));
        assert_eq!(site.poll_read(7), Some(Ok(ClipboardPayload::text("from a"))));
        let insecure = BrokerClipboard(ServicesClient::new(exchange(&authority, 3)));
        gesture(&authority, 3);
        assert!(insecure.request_read("https://a.test", 8).is_err(), "an insecure document never reads");
        assert!(exchange(&authority, 9)(CLIPBOARD_OP, vec![CLIPBOARD_POLL]).is_err(), "an unknown wire is refused");
    }

    #[test]
    fn permissions_devices_and_files_answer_from_host_state_for_the_host_known_origin() {
        struct Devices;
        impl wt::MediaDeviceHost for Devices {
            fn enumerate_raw_devices(&self) -> Vec<wt::RawMediaDeviceInfo> {
                [(MediaDeviceKind::VideoInput, "cam"), (MediaDeviceKind::AudioInput, "mic")].map(|(kind, label)| wt::RawMediaDeviceInfo {
                    raw_device_id: format!("raw-{label}"), raw_group_id: "group".into(), kind, label: label.into(), is_default: true,
                    capabilities: Default::default() }).into()
            }
            fn cached_permission(&self, origin: &str, kind: MediaDeviceKind) -> Option<wt::PermissionScope> {
                (origin == "https://a.test" && kind == MediaDeviceKind::VideoInput).then_some(wt::PermissionScope::AllowOrigin)
            }
            fn set_origin_permission(&self, _: &str, _: MediaDeviceKind, _: wt::PermissionScope) {}
            fn open_video_capture(&self, _: &wt::VideoCaptureParams, _: Arc<dyn Fn() + Send + Sync>)
                -> std::result::Result<Box<dyn wt::VideoCaptureHandle>, String> { Err("none".into()) }
            fn open_audio_capture(&self, _: &wt::AudioCaptureParams, _: Arc<dyn Fn() + Send + Sync>)
                -> std::result::Result<Box<dyn wt::AudioCaptureHandle>, String> { Err("none".into()) }
            fn open_audio_output(&self) -> Option<Box<dyn wt::LiveAudioOutputSink>> { None }
            fn on_capture_state_changed(&self, _: wt::ActiveCaptureState) {}
        }
        let services = crate::HostServiceBundle { media_device_host: Some(Arc::new(Devices)), ..Default::default() };
        let authority = authority(services, Policy::default());
        let [a, b, plain] = [1, 2, 3].map(|wire| ServicesClient::new(exchange(&authority, wire)));
        assert_eq!(a.permission("camera").unwrap(), PermissionState::Granted);
        assert_eq!(b.permission("camera").unwrap(), PermissionState::Prompt, "a grant stays with its origin");
        assert_eq!(plain.permission("camera").unwrap(), PermissionState::Denied, "an insecure document is never asked");
        assert_eq!(a.permission("clipboard-read").unwrap(), PermissionState::Denied, "no clipboard in this context");
        assert_eq!(a.permission("geolocation").unwrap(), PermissionState::Unsupported);

        let (seen_a, seen_b) = (a.media_devices().unwrap(), b.media_devices().unwrap());
        assert_eq!(seen_a.iter().map(|d| d.label.as_str()).collect::<Vec<_>>(), ["cam", ""], "labels only for granted kinds");
        assert!(seen_b.iter().all(|d| d.label.is_empty()));
        assert_ne!(seen_a[0].device_id, seen_b[0].device_id, "two origins cannot link a device");
        assert!(seen_a.iter().all(|d| !d.device_id.contains("raw")));
        assert!(plain.media_devices().unwrap().is_empty());
        assert!(ServicesClient::new(exchange(&authority, 1)).ask(MEDIA_DEVICE_OP, |out| { out.u8(CAPTURE); }, |_| Ok(())).is_err());

        // A web document never reaches a file URL, whatever the host allows.
        assert!(a.read_file(&Url::parse("file:///etc/hosts").unwrap(), 0).is_err());
        assert_eq!(a.window_ai_availability(wt::ai::WindowAiTaskKind::Prompt).unwrap(), wt::ai::WindowAiAvailability::Unavailable);
        assert_eq!(a.web_nn(wt::ai::WebNnDeviceType::Gpu).unwrap(), None);
        assert!(!a.speech_recognition_available().unwrap());
    }

    #[test]
    fn downloads_need_a_gesture_and_outlive_the_process_that_asked() {
        let (events, received) = mpsc::channel();
        let sink: crate::DownloadSink = Arc::new(move |event, _| events.send(event).is_ok());
        let services = crate::HostServiceBundle { download_sink: Some(sink), ..Default::default() };
        let authority = authority(services, Policy::default());
        let site = ServicesClient::new(exchange(&authority, 1));
        let blob = Url::parse("blob:https://a.test/0b1c").unwrap();
        assert!(site.download_bytes(&blob, "notes.txt", "text/plain", b"hello").is_err(), "no gesture, no download");
        gesture(&authority, 1);
        let id = site.download_bytes(&blob, "notes.txt", "text/plain", b"hello").unwrap();
        assert!(id & DOWNLOAD_IDS != 0);
        authority.host.retire_process(ProcessIncarnation(17));
        let collected: Vec<_> = (0..3).map(|_| received.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
        assert!(matches!(&collected[0], RuntimeEvent::DownloadStarted { filename, total_bytes: Some(5), .. } if filename == "notes.txt"));
        assert!(matches!(&collected[1], RuntimeEvent::DownloadChunk { bytes, .. } if bytes == b"hello"));
        assert!(matches!(&collected[2], RuntimeEvent::DownloadFinished { id: done } if *done == id));
        assert!(ServicesClient::new(exchange(&authority, 2)).download_url(&Url::parse("https://a.test/f").unwrap(), "").is_err());
    }
}
