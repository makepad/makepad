#![forbid(unsafe_code)]

//! Per-session recording at the transport boundary. Only complete, sanitized
//! exchanges enter a cassette. Timing is data for the caller's virtual clock,
//! never a reason to block a worker or to change platform randomness.
//!
//! Use separate recorders for separate security contexts. A cassette still
//! contains page content and should be treated as private browsing data.

use crate::{
    http, stream::{take_window, Frame}, timing::micros, CancelToken, Headers, HttpProtocol, IncomingBody,
    NetError, NetLimits, NetTiming, NetTransport, OutgoingBody, RawHttpRequest, RawHttpResponse,
    ResponseMetadata, StreamHead, StreamRequest, StreamResponse, Url,
};
use makepad_compact_str::CompactStr;
use makepad_network::digest::{sha256_hash, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

type Digest = [u8; 32];

// Only a digest of the length-delimited tuple crosses the recording boundary.
// URLs, Accept parameters and upload bytes can themselves contain credentials.
fn request_key(method: &str, url: &Url, headers: &Headers) -> Result<Sha256, NetError> {
    let mut hash = Sha256::new();
    let method = crate::fetch::checked_method(method)?;
    let target = url.without_credentials_and_fragment();
    let accept = http::joined_values(headers, "accept", ", ").unwrap_or_default();
    for field in [method, target.as_str(), accept.as_ref()] {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    Ok(hash)
}

fn finish_key(mut hash: Sha256, upload: Digest) -> Digest {
    hash.update(&upload);
    hash.finalise()
}

fn sensitive(name: &str) -> bool {
    let name = name.trim();
    http::header_name_in(name, &http::CREDENTIAL_FIELDS)
        || crate::is_forbidden_response_header(name)
        || http::header_name_in(name, &["proxy-authorization", "x-api-key", "x-csrf-token", "x-xsrf-token"])
}

// Retained only until the response ends, so echoes in other fields and the
// body can be removed too. Cookie attributes (Path, Domain, etc.) aren't keys.
#[derive(Default)]
struct Secrets(Vec<String>);

impl Secrets {
    fn observe(&mut self, headers: &Headers) {
        for (name, value) in headers {
            if !sensitive(name) { continue; }
            let value = value.trim();
            let mut add = |part: &str| {
                if !part.trim().is_empty() { self.0.push(part.trim().to_owned()); }
            };
            match name.to_ascii_lowercase().as_str() {
                "cookie" | "cookie2" => value.split(';').for_each(add),
                "set-cookie" | "set-cookie2" => add(value.split(';').next().unwrap_or("")),
                "authorization" | "proxy-authorization" => {
                    add(value.split_once(char::is_whitespace).map_or(value, |(_, token)| token));
                }
                _ => add(value),
            }
        }
    }

    // Work on octets, including non-UTF8 bodies. Same-length masks preserve
    // Content-Length and chunk boundaries, even when a token straddles pulls.
    fn scrub(&self, bytes: &mut [u8]) -> bool {
        let mut changed = false;
        let mut i = 0;
        while i < bytes.len() {
            let tail = &bytes[i..];
            let bearer = matches!(bytes[i], b'B' | b'b')
                && tail.get(..6).is_some_and(|s| s.eq_ignore_ascii_case(b"bearer"));
            let mut start = i;
            if bearer {
                start += 6;
                while bytes.get(start).is_some_and(u8::is_ascii_whitespace) { start += 1; }
                if bytes[start..].starts_with(b"%20") || bytes[start..].starts_with(b"%09") {
                    start += 3;
                } else if bytes.get(start) == Some(&b'+') {
                    start += 1;
                }
                if start == i + 6 { i += 1; continue; }
            } else if !matches!(tail, [b'e', b'y', b'A'..=b'D' | b'I'..=b'L', ..]
                | [b'e', b'w', b'k'..=b'r' | b'0'..=b'3', ..] | [b'e', b'3', b'0', ..]) {
                // Base64url for '{' followed by a quote, JSON whitespace or '}'.
                // Don't mistake JavaScript like key.value.name for a JWT.
                i += 1;
                continue;
            }
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric()
                || b"-_.~+/=%".contains(&bytes[end])) {
                end += 1;
            }
            let jwt = bytes[start..end].split(|&b| b == b'.').nth(2).is_some();
            if end > start && (bearer || jwt) {
                bytes[i..end].fill(b'*');
                changed = true;
            }
            i = end;
        }
        for secret in &self.0 {
            let mut offset = 0;
            while let Some(pos) = bytes[offset..].windows(secret.len()).position(|s| s == secret.as_bytes()) {
                offset += pos;
                bytes[offset..offset + secret.len()].fill(b'*');
                offset += secret.len();
                changed = true;
            }
        }
        changed
    }

    fn scrub_text(&self, value: &mut CompactStr) -> bool {
        let mut bytes = value.as_bytes().to_vec();
        let changed = self.scrub(&mut bytes);
        if changed { *value = String::from_utf8(bytes).unwrap_or_default().into(); }
        changed
    }

    fn scrub_headers(&self, headers: &mut Headers) -> bool {
        let before = headers.len();
        let mut changed = false;
        headers.retain_mut(|(name, value)| {
            if sensitive(name) || self.scrub_text(name) { return false; }
            changed |= self.scrub_text(value);
            true
        });
        changed || before != headers.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkTiming {
    /// Exclusive end in the recorded response body.
    pub end: usize,
    /// Elapsed time since dispatch, including backpressure from the consumer.
    pub elapsed_us: u32,
}

struct Exchange {
    key: Digest,
    head: StreamHead,
    timing: NetTiming,
    chunks: Vec<ChunkTiming>,
    body: Vec<u8>,
    trailers: Headers,
}

impl Exchange {
    fn scrub(&mut self, mut secrets: Secrets, decode_limit: usize) -> Result<bool, NetError> {
        secrets.observe(&self.head.headers);
        secrets.observe(&self.trailers);
        let encoding = http::content_coding(&self.head.headers).into_owned();
        let mut changed = secrets.scrub_headers(&mut self.head.headers);
        changed |= secrets.scrub_headers(&mut self.trailers);
        if let Some(reason) = &mut self.head.status_text {
            changed |= secrets.scrub_text(reason);
        }
        if !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity") {
            // Never save an opaque credential-bearing compressed response.
            // Keep the original framing and encoding when it is safe to do so.
            let mut decoded = crate::decode::decode_body(self.body.clone(), &encoding, decode_limit)?;
            if secrets.scrub(&mut decoded) || secrets.scrub(&mut self.body) {
                self.body = decoded;
                http::remove_fields(&mut self.head.headers, &["content-encoding", "content-length"]);
                self.chunks.clear();
                if !self.body.is_empty() {
                    self.chunks.push(ChunkTiming { end: self.body.len(), elapsed_us: self.timing.total_us });
                }
                changed = true;
            }
        } else {
            changed |= secrets.scrub(&mut self.body);
        }
        Ok(changed)
    }
}

/// A cheap snapshot of all complete exchanges in request dispatch order.
#[derive(Default, Clone)]
pub struct ReplayCassette {
    entries: Vec<Arc<Exchange>>,
}

impl ReplayCassette {
    pub fn len(&self) -> usize { self.entries.len() }
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    pub fn timing(&self, index: usize) -> Option<(NetTiming, &[ChunkTiming])> {
        self.entries.get(index).map(|e| (e.timing, e.chunks.as_slice()))
    }
}

#[derive(Default)]
struct Log {
    next: AtomicUsize,
    skipped: AtomicUsize,
    entries: Mutex<BTreeMap<usize, Arc<Exchange>>>,
}

impl Log {
    fn publish(&self, seq: usize, mut entry: Exchange, secrets: Secrets, decode_limit: usize) {
        if entry.scrub(secrets, decode_limit).is_err() {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let clean = Arc::new(entry);
        self.entries.lock().unwrap().insert(seq, clean);
    }
}

/// Network-worker wrapper. A pull only reads one upstream chunk. Partial,
/// failed and cancelled exchanges are never playable as successes.
pub struct RecordingTransport<T> {
    inner: Arc<T>,
    log: Arc<Log>,
}

impl<T> Clone for RecordingTransport<T> {
    fn clone(&self) -> Self { Self { inner: self.inner.clone(), log: self.log.clone() } }
}

impl<T: NetTransport> RecordingTransport<T> {
    pub fn new(inner: T) -> Self { Self { inner: Arc::new(inner), log: Arc::default() } }

    pub fn cassette(&self) -> ReplayCassette {
        ReplayCassette { entries: self.log.entries.lock().unwrap().values().cloned().collect() }
    }

    /// Completed responses omitted because the recording exceeded the caller's
    /// buffered body budget or couldn't safely inspect the content encoding.
    pub fn skipped(&self) -> usize { self.log.skipped.load(Ordering::Relaxed) }
}

// Hash a one-shot upload on the worker that pulls it. No tee, buffering,
// second reader or change in replayability for redirects.
fn observe_upload(source: OutgoingBody) -> (OutgoingBody, Arc<OnceLock<Digest>>) {
    let digest = Arc::new(OnceLock::new());
    let upload = match source {
        OutgoingBody::Bytes(data) => {
            let _ = digest.set(sha256_hash(&data));
            OutgoingBody::Bytes(data)
        }
        OutgoingBody::Stream(mut body) => {
            let mut hash = Sha256::new();
            let result = digest.clone();
            OutgoingBody::Stream(IncomingBody::new(body.cancel_token(), move || {
                if let Some(bytes) = body.next_chunk()? {
                    hash.update(&bytes);
                    return Ok(Frame::Data(bytes));
                }
                let _ = result.set(std::mem::take(&mut hash).finalise());
                Ok(Frame::End(body.trailers().cloned().unwrap_or_default()))
            }))
        }
    };
    (upload, digest)
}

impl<T: NetTransport> NetTransport for RecordingTransport<T> {
    http::measured_methods!(from_chunks);

    fn round_trip_streaming(&self, req: &RawHttpRequest, limits: &NetLimits, on_chunk: &mut dyn FnMut(&[u8]))
        -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        let seq = self.log.next.fetch_add(1, Ordering::Relaxed);
        let key = finish_key(request_key(&req.method, &req.url, &req.headers)?, sha256_hash(&req.body));
        let start = Instant::now();
        let mut chunks = Vec::new();
        let mut end = 0;
        let (response, meta) = self.inner.round_trip_streaming(req, limits, &mut |bytes| {
            if !bytes.is_empty() {
                end += bytes.len();
                chunks.push(ChunkTiming { end, elapsed_us: micros(start.elapsed()) });
            }
            on_chunk(bytes);
        })?;
        if end != response.body.len() || end > limits.max_body_bytes {
            self.log.skipped.fetch_add(1, Ordering::Relaxed);
        } else {
            let mut secrets = Secrets::default();
            secrets.observe(&req.headers);
            let head = StreamHead { status: response.status, status_text: response.status_text.clone(),
                headers: response.headers.clone(), peer_ip: meta.peer_ip };
            self.log.publish(seq, Exchange { key, head, timing: meta.timing, chunks,
                body: response.body.clone(), trailers: Vec::new() }, secrets, limits.max_decompressed_bytes);
        }
        Ok((response, meta))
    }

    fn round_trip_stream(&self, mut req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        cancel.check()?;
        let seq = self.log.next.fetch_add(1, Ordering::Relaxed);
        let key = request_key(&req.method, &req.url, &req.headers)?;
        let mut secrets = Secrets::default();
        secrets.observe(&req.headers);
        let limits = req.limits.clone();
        let (upload, digest) = observe_upload(req.body);
        req.body = upload;
        let start = Instant::now();
        let StreamResponse { head, mut body } = self.inner.round_trip_stream(req, cancel.clone())?;
        let ttfb_us = micros(start.elapsed());
        let log = self.log.clone();
        let mut pending = Some((key, secrets, head.clone(), Vec::<u8>::new(), Vec::new()));
        let body = IncomingBody::new(cancel, move || {
            if let Some(chunk) = body.next_chunk()? {
                if let Some((_, _, _, bytes, chunks)) = &mut pending {
                    if chunk.len() > limits.max_body_bytes - bytes.len()
                        || bytes.try_reserve(chunk.len()).is_err() || chunks.try_reserve(1).is_err() {
                        pending = None;
                    } else {
                        bytes.extend_from_slice(&chunk);
                        chunks.push(ChunkTiming { end: bytes.len(), elapsed_us: micros(start.elapsed()) });
                    }
                }
                return Ok(Frame::Data(chunk));
            }
            let trailers = body.trailers().cloned().unwrap_or_default();
            if let (Some((key, secrets, head, bytes, chunks)), Some(&upload)) = (pending.take(), digest.get()) {
                let total_us = micros(start.elapsed());
                let timing = NetTiming { ttfb_us, total_us, download_us: total_us.saturating_sub(ttfb_us),
                    transfer_bytes: bytes.len(), ..NetTiming::default() };
                log.publish(seq, Exchange { key: finish_key(key, upload), head, timing, chunks,
                    body: bytes, trailers: trailers.clone() }, secrets, limits.max_decompressed_bytes);
            } else {
                log.skipped.fetch_add(1, Ordering::Relaxed);
            }
            Ok(Frame::End(trailers))
        });
        Ok(StreamResponse { head, body })
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayMissPolicy {
    /// An absent or exhausted key is a transport error.
    #[default]
    Fail,
    /// Reuse the last recorded response to repeated requests for the same key.
    RepeatLast,
}

/// No live transport, DNS or socket handle exists on the playback path.
/// Distinct keys can be requested concurrently. Equal keys consume a FIFO.
/// Clones share a cursor. Construct another transport to replay from the start.
#[derive(Clone)]
pub struct ReplayTransport {
    cursor: Arc<Cursor>,
}

struct Cursor {
    entries: Mutex<HashMap<Digest, VecDeque<Arc<Exchange>>>>,
    policy: ReplayMissPolicy,
    hits: AtomicUsize,
}

impl ReplayTransport {
    pub fn new(cassette: ReplayCassette) -> Self {
        Self::with_miss_policy(cassette, ReplayMissPolicy::default())
    }

    pub fn with_miss_policy(cassette: ReplayCassette, policy: ReplayMissPolicy) -> Self {
        let mut entries = HashMap::<_, VecDeque<_>>::new();
        for entry in cassette.entries { entries.entry(entry.key).or_default().push_back(entry); }
        Self { cursor: Arc::new(Cursor { entries: Mutex::new(entries), policy, hits: AtomicUsize::new(0) }) }
    }

    pub fn replay_hits(&self) -> usize { self.cursor.hits.load(Ordering::Relaxed) }

    fn lookup(&self, key: Digest, limits: &NetLimits, buffered: bool) -> Result<Arc<Exchange>, NetError> {
        let mut entries = self.cursor.entries.lock().unwrap();
        let queue = entries.get_mut(&key).ok_or(NetError::NoMockRoute)?;
        let entry = queue.front().ok_or(NetError::NoMockRoute)?.clone();
        http::check_headers(&entry.head.headers, limits)?;
        http::check_headers(&entry.trailers, limits)?;
        if buffered && entry.body.len() > limits.max_body_bytes { return Err(NetError::ResponseTooLarge); }
        if queue.len() > 1 || self.cursor.policy == ReplayMissPolicy::Fail { queue.pop_front(); }
        self.cursor.hits.fetch_add(1, Ordering::Relaxed);
        Ok(entry)
    }
}

impl NetTransport for ReplayTransport {
    http::measured_methods!(from_chunks);

    fn round_trip_streaming(&self, req: &RawHttpRequest, limits: &NetLimits, on_chunk: &mut dyn FnMut(&[u8]))
        -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        http::validate_request(req, &http::request_limits(limits))?;
        let key = finish_key(request_key(&req.method, &req.url, &req.headers)?, sha256_hash(&req.body));
        let entry = self.lookup(key, limits, true)?;
        let mut start = 0;
        for chunk in &entry.chunks {
            on_chunk(&entry.body[start..chunk.end]);
            start = chunk.end;
        }
        let response = RawHttpResponse { status: entry.head.status, status_text: entry.head.status_text.clone(),
            headers: entry.head.headers.clone(), body: entry.body.clone() };
        Ok((response, ResponseMetadata { timing: entry.timing, peer_ip: entry.head.peer_ip }))
    }

    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        cancel.check()?;
        let (req, upload, limits, window) = req.split()?;
        http::validate_request(&req, &http::request_limits(&limits))?;
        let key = request_key(&req.method, &req.url, &req.headers)?;
        let digest = match upload {
            OutgoingBody::Bytes(data) => sha256_hash(&data),
            OutgoingBody::Stream(mut upload) => {
                let token = upload.cancel_token();
                let _abort = cancel.on_cancel(move || token.cancel());
                let mut hash = Sha256::new();
                while let Some(bytes) = upload.next_chunk()? { hash.update(&bytes); }
                hash.finalise()
            }
        };
        cancel.check()?;
        let entry = self.lookup(finish_key(key, digest), &limits, false)?;
        let head = entry.head.clone();
        let mut index = 0;
        let mut offset = 0usize;
        let body = IncomingBody::new(cancel, move || {
            let Some(chunk) = entry.chunks.get(index) else { return Ok(Frame::End(entry.trailers.clone())); };
            let bytes = take_window(&entry.body[..chunk.end], &mut offset, window);
            if offset == chunk.end { index += 1; }
            Ok(Frame::Data(bytes))
        });
        Ok(StreamResponse { head, body })
    }
}

// Versioned, fixed-width little-endian lengths. Check every range against the
// input before allocation and validate chunk coverage before publishing.
const MAGIC: &[u8] = b"MKPREPL1";
const INVALID: NetError = NetError::InvalidHttp("invalid replay cassette");

fn write_field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn write_headers(out: &mut Vec<u8>, headers: &Headers) {
    out.extend((headers.len() as u64).to_le_bytes());
    for (name, value) in headers {
        write_field(out, name.as_bytes());
        write_field(out, value.as_bytes());
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], NetError> {
        self.0.split_off(..n).ok_or(INVALID)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], NetError> {
        self.take(N)?.try_into().map_err(|_| INVALID)
    }

    fn size(&mut self) -> Result<usize, NetError> {
        u64::from_le_bytes(self.fixed()?).try_into().map_err(|_| INVALID)
    }

    fn field(&mut self) -> Result<&'a [u8], NetError> {
        let length = self.size()?;
        self.take(length)
    }

    fn string(&mut self) -> Result<&'a str, NetError> {
        std::str::from_utf8(self.field()?).map_err(|_| INVALID)
    }

    fn headers(&mut self, limits: &NetLimits) -> Result<Headers, NetError> {
        let count = self.size()?;
        if count > limits.max_headers { return Err(NetError::HeadersTooLarge); }
        let mut headers = Vec::new();
        for _ in 0..count {
            headers.push((self.string()?.into(), self.string()?.into()));
        }
        http::check_headers(&headers, limits)?;
        Ok(headers)
    }

    fn flag(&mut self) -> Result<bool, NetError> {
        match self.fixed()? { [0] => Ok(false), [1] => Ok(true), _ => Err(INVALID) }
    }

    fn timing(&mut self) -> Result<NetTiming, NetError> {
        let mut us = || self.fixed().map(u32::from_le_bytes);
        let timing = NetTiming {
            dns_us: us()?, tcp_us: us()?, tls_us: us()?, ttfb_us: us()?, download_us: us()?, total_us: us()?,
            conn_id: u64::from_le_bytes(self.fixed()?),
            tls_version: u16::from_le_bytes(self.fixed()?),
            tls_cipher: u16::from_le_bytes(self.fixed()?),
            connection_reused: self.flag()?,
            protocol: HttpProtocol::from_bytes(self.field()?).ok_or(INVALID)?,
            transfer_bytes: self.size()?,
        };
        Ok(timing)
    }
}

impl ReplayCassette {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend((self.entries.len() as u64).to_le_bytes());
        for entry in &self.entries {
            out.extend(entry.key);
            out.extend(entry.head.status.to_le_bytes());
            out.push(entry.head.status_text.is_some() as u8);
            if let Some(reason) = &entry.head.status_text { write_field(&mut out, reason.as_bytes()); }
            let peer = entry.head.peer_ip.map(|ip| ip.to_string()).unwrap_or_default();
            write_field(&mut out, peer.as_bytes());
            write_headers(&mut out, &entry.head.headers);
            let t = entry.timing;
            for us in [t.dns_us, t.tcp_us, t.tls_us, t.ttfb_us, t.download_us, t.total_us] {
                out.extend(us.to_le_bytes());
            }
            out.extend(t.conn_id.to_le_bytes());
            out.extend(t.tls_version.to_le_bytes());
            out.extend(t.tls_cipher.to_le_bytes());
            out.push(t.connection_reused as u8);
            write_field(&mut out, t.protocol.as_str().as_bytes());
            out.extend((t.transfer_bytes as u64).to_le_bytes());
            write_field(&mut out, &entry.body);
            out.extend((entry.chunks.len() as u64).to_le_bytes());
            for chunk in &entry.chunks {
                out.extend((chunk.end as u64).to_le_bytes());
                out.extend(chunk.elapsed_us.to_le_bytes());
            }
            write_headers(&mut out, &entry.trailers);
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NetError> {
        Self::from_bytes_with_limits(bytes, &NetLimits::default())
    }

    pub fn from_bytes_with_limits(bytes: &[u8], limits: &NetLimits) -> Result<Self, NetError> {
        let mut input = Reader(bytes.strip_prefix(MAGIC).ok_or(INVALID)?);
        let mut entries = Vec::new();
        for _ in 0..input.size()? {
            let key = input.fixed()?;
            let status = u16::from_le_bytes(input.fixed()?);
            if status > 999 || status == 101 { return Err(INVALID); }
            let status_text = input.flag()?.then(|| input.string()).transpose()?.map(CompactStr::from);
            if status_text.as_ref().is_some_and(|s| s.len() > limits.max_head_bytes
                || s.contains(['\n', '\r', '\0'])) { return Err(INVALID); }
            let peer = input.string()?;
            let peer_ip = if peer.is_empty() { None } else { Some(peer.parse().map_err(|_| INVALID)?) };
            let headers = input.headers(limits)?;
            let head = StreamHead { status, status_text, headers, peer_ip };
            let timing = input.timing()?;
            let body = input.field()?;
            if body.len() > limits.max_body_bytes { return Err(NetError::ResponseTooLarge); }
            let mut chunks = Vec::new();
            let mut last = ChunkTiming { end: 0, elapsed_us: 0 };
            for _ in 0..input.size()? {
                let end = input.size()?;
                let elapsed_us = u32::from_le_bytes(input.fixed()?);
                if end <= last.end || end > body.len() || elapsed_us < last.elapsed_us { return Err(INVALID); }
                last = ChunkTiming { end, elapsed_us };
                chunks.push(last);
            }
            if last.end != body.len() { return Err(INVALID); }
            let trailers = input.headers(limits)?;
            let mut entry = Exchange { key, head, timing, body: body.to_vec(), chunks, trailers };
            if entry.scrub(Secrets::default(), limits.max_decompressed_bytes)? { return Err(INVALID); }
            entries.push(Arc::new(entry));
        }
        if !input.0.is_empty() { return Err(INVALID); }
        Ok(Self { entries })
    }
}
