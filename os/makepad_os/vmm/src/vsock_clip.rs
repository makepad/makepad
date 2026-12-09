//! Port 5002: [`ClipboardBridge`], the host clipboard as the guest may see it (plan §3.4).
//!
//! Wire: `MKPC` v1, byte-for-byte the codec of `libs/agent_vm_proto/src/clipboard.rs` and
//! `os/makepad_os/wm/src/clipboard_vsock.rs` (little-endian, 36-byte header):
//!
//! ```text
//! magic "MKPC" | version u16 = 1 | tag u8 | flags u8 | generation u64 | content_hash u64 |
//! origin_nonce u64 | payload_len u32 | payload
//! ```
//!
//! On top of the wire, the bridge holds the VM to stricter bounds than the codec's 16 MiB:
//! at most [`CLIPBOARD_MAX_BYTES`] of data per frame (refused from the header alone, before
//! the payload is buffered), only [`MIME_TEXT`] and [`MIME_PNG`], only the clipboard (not the
//! primary selection), and the user's [`ClipboardPolicy`]:
//!
//! - `HostToGuestOnly` (the default): host copies reach the guest as `Data`; every frame the
//!   guest starts (`Announce`, `RequestData`, `Data`, `Clear`) is answered with `Reject`, so
//!   the guest can neither read nor overwrite the host's clipboard.
//! - `Bidirectional` (the user's opt-in for one VM): the full round trip.
//! - `Disabled`: nothing in either direction.
//!
//! Echoes: a frame carrying the bridge's own `origin_nonce`, and content equal to what was
//! last synced in either direction, are dropped, so a copy never loops host <-> guest.

use std::sync::{Arc, Mutex};

use crate::vsock_bridge::{lock, Notify, Service};

pub const CLIP_WIRE_MAGIC: [u8; 4] = *b"MKPC";
pub const CLIP_WIRE_VERSION: u16 = 1;
pub const CLIP_WIRE_HEADER_BYTES: usize = 36;
/// The bridge's cap on clipboard data in one frame (the wire allows 16 MiB).
pub const CLIPBOARD_MAX_BYTES: usize = 4 << 20;
/// Payload bytes beyond the data: entry counts, lengths and MIME names.
const FRAMING_SLACK: usize = 4096;
const MAX_ENTRIES: usize = 16;
const MAX_MIME_BYTES: usize = 128;
const MAX_REASON_BYTES: usize = 1024;
/// `flags` bit 0: the primary selection rather than the clipboard.
pub const CLIP_FLAG_PRIMARY: u8 = 1;
pub const MIME_TEXT: &str = "text/plain;charset=utf-8";
pub const MIME_PNG: &str = "image/png";

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipWireTag {
    Announce = 1,
    RequestData = 2,
    Data = 3,
    Clear = 4,
    Reject = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipWireHeader {
    pub tag: ClipWireTag,
    pub flags: u8,
    pub generation: u64,
    pub content_hash: u64,
    pub origin_nonce: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipWireMsg {
    Announce { hdr: ClipWireHeader, mimes: Vec<String> },
    RequestData { hdr: ClipWireHeader, wanted_mimes: Vec<String> },
    Data { hdr: ClipWireHeader, entries: Vec<(String, Vec<u8>)> },
    Clear { hdr: ClipWireHeader },
    Reject { hdr: ClipWireHeader, reason: String },
}

impl ClipWireMsg {
    pub fn header(&self) -> &ClipWireHeader {
        match self {
            Self::Announce { hdr, .. } | Self::RequestData { hdr, .. } | Self::Data { hdr, .. } | Self::Clear { hdr } | Self::Reject { hdr, .. } => hdr,
        }
    }
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Encodes one message. The bridge only encodes what it built within its own bounds.
pub fn encode_clip_frame(msg: &ClipWireMsg) -> Vec<u8> {
    let mut payload = Vec::new();
    match msg {
        ClipWireMsg::Announce { mimes: names, .. } | ClipWireMsg::RequestData { wanted_mimes: names, .. } => {
            payload.extend_from_slice(&(names.len() as u32).to_le_bytes());
            for name in names {
                put_bytes(&mut payload, name.as_bytes());
            }
        }
        ClipWireMsg::Data { entries, .. } => {
            payload.extend_from_slice(&(entries.len() as u32).to_le_bytes());
            for (mime, bytes) in entries {
                put_bytes(&mut payload, mime.as_bytes());
                put_bytes(&mut payload, bytes);
            }
        }
        ClipWireMsg::Clear { .. } => {}
        ClipWireMsg::Reject { reason, .. } => put_bytes(&mut payload, reason.as_bytes()),
    }
    let hdr = msg.header();
    let mut out = Vec::with_capacity(CLIP_WIRE_HEADER_BYTES + payload.len());
    out.extend_from_slice(&CLIP_WIRE_MAGIC);
    out.extend_from_slice(&CLIP_WIRE_VERSION.to_le_bytes());
    out.push(hdr.tag as u8);
    out.push(hdr.flags);
    for v in [hdr.generation, hdr.content_hash, hdr.origin_nonce] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClipParse {
    NeedMore,
    /// A message and the bytes it took.
    Frame(ClipWireMsg, usize),
    /// Not a frame the bridge takes: the stream is reset, nothing more is buffered.
    Bad(&'static str),
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        if self.0.len() < n {
            return Err("truncated clipboard payload");
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }
    fn u32(&mut self) -> Result<usize, &'static str> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
    fn bytes(&mut self, max: usize) -> Result<&'a [u8], &'static str> {
        let len = self.u32()?;
        if len > max {
            return Err("clipboard field over its bound");
        }
        self.take(len)
    }
    fn string(&mut self, max: usize) -> Result<String, &'static str> {
        String::from_utf8(self.bytes(max)?.to_vec()).map_err(|_| "clipboard string is not UTF-8")
    }
    fn count(&mut self) -> Result<usize, &'static str> {
        let n = self.u32()?;
        if n > MAX_ENTRIES { Err("too many clipboard entries") } else { Ok(n) }
    }
}

/// Reads one message from the front of `buf`, holding it to `max_data` bytes of data.
pub fn parse_clip_frame(buf: &[u8], max_data: usize) -> ClipParse {
    if buf.len() < CLIP_WIRE_HEADER_BYTES {
        return ClipParse::NeedMore;
    }
    let u64_at = |i: usize| u64::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3], buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]]);
    if buf[0..4] != CLIP_WIRE_MAGIC || u16::from_le_bytes([buf[4], buf[5]]) != CLIP_WIRE_VERSION {
        return ClipParse::Bad("not an MKPC v1 frame");
    }
    let tag = match buf[6] {
        1 => ClipWireTag::Announce,
        2 => ClipWireTag::RequestData,
        3 => ClipWireTag::Data,
        4 => ClipWireTag::Clear,
        5 => ClipWireTag::Reject,
        _ => return ClipParse::Bad("unknown clipboard tag"),
    };
    let hdr = ClipWireHeader { tag, flags: buf[7], generation: u64_at(8), content_hash: u64_at(16), origin_nonce: u64_at(24) };
    let payload_len = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]) as usize;
    if payload_len > max_data + FRAMING_SLACK {
        return ClipParse::Bad("clipboard frame over the 4 MiB cap");
    }
    let total = CLIP_WIRE_HEADER_BYTES + payload_len;
    if buf.len() < total {
        return ClipParse::NeedMore;
    }
    let mut r = Reader(&buf[CLIP_WIRE_HEADER_BYTES..total]);
    let msg = (|| {
        let names = |r: &mut Reader| -> Result<Vec<String>, &'static str> { (0..r.count()?).map(|_| r.string(MAX_MIME_BYTES)).collect() };
        Ok(match tag {
            ClipWireTag::Announce => ClipWireMsg::Announce { hdr, mimes: names(&mut r)? },
            ClipWireTag::RequestData => ClipWireMsg::RequestData { hdr, wanted_mimes: names(&mut r)? },
            ClipWireTag::Data => {
                let mut entries = Vec::new();
                let mut sum = 0usize;
                for _ in 0..r.count()? {
                    let mime = r.string(MAX_MIME_BYTES)?;
                    let bytes = r.bytes(max_data)?;
                    sum += bytes.len();
                    if sum > max_data {
                        return Err("clipboard frame over the 4 MiB cap");
                    }
                    entries.push((mime, bytes.to_vec()));
                }
                ClipWireMsg::Data { hdr, entries }
            }
            ClipWireTag::Clear => ClipWireMsg::Clear { hdr },
            ClipWireTag::Reject => ClipWireMsg::Reject { hdr, reason: r.string(MAX_REASON_BYTES)? },
        })
    })();
    match msg {
        Ok(_) if !r.0.is_empty() => ClipParse::Bad("trailing bytes in a clipboard frame"),
        Ok(msg) => ClipParse::Frame(msg, total),
        Err(why) => ClipParse::Bad(why),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipboardPolicy {
    Disabled,
    #[default]
    HostToGuestOnly,
    Bidirectional,
}

/// The host clipboard (the window manager's, in MakepadOS).
pub trait ClipboardHost: Send + Sync {
    /// Its entries: MIME type and bytes.
    fn read(&self) -> Vec<(String, Vec<u8>)>;
    /// Replaces them; an empty list clears it.
    fn write(&self, entries: &[(String, Vec<u8>)]);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClipStats {
    pub pushed_to_guest: u64,
    pub written_to_host: u64,
    pub rejected: u64,
    pub echoes_suppressed: u64,
}

struct ClipState {
    policy: ClipboardPolicy,
    nonce: u64,
    generation: u64,
    /// The latest host push: its generation and encoded frame.
    push: Option<(u64, Vec<u8>)>,
    /// The content last synced in either direction (this bridge's hash).
    last_synced: Option<u64>,
    stats: ClipStats,
}

pub struct ClipboardBridge {
    host: Arc<dyn ClipboardHost>,
    state: Mutex<ClipState>,
    pub(crate) waker: Mutex<Option<Arc<Notify>>>,
}

fn mime_allowed(mime: &str) -> bool {
    mime == MIME_TEXT || mime == MIME_PNG
}

/// The entries the VM may see: allowed types only, `wanted` ones when it names any, and
/// nothing when they add up to more than the cap.
fn shareable(entries: Vec<(String, Vec<u8>)>, wanted: &[String]) -> Vec<(String, Vec<u8>)> {
    let entries: Vec<_> = entries.into_iter().filter(|(m, _)| mime_allowed(m) && (wanted.is_empty() || wanted.contains(m))).take(MAX_ENTRIES).collect();
    if entries.iter().map(|(_, b)| b.len()).sum::<usize>() > CLIPBOARD_MAX_BYTES {
        return Vec::new();
    }
    entries
}

/// FNV-1a over the entries: tells content already synced.
fn content_hash(entries: &[(String, Vec<u8>)]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (mime, bytes) in entries {
        for chunk in [mime.as_bytes(), &[0], &(bytes.len() as u64).to_le_bytes(), bytes] {
            for &b in chunk {
                h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    h
}

impl ClipboardBridge {
    pub fn new(host: Arc<dyn ClipboardHost>, policy: ClipboardPolicy) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        // splitmix64: a nonce unlike the guest's.
        let mut z = nanos.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let state = ClipState { policy, nonce: (z ^ (z >> 31)) | 1, generation: 0, push: None, last_synced: None, stats: ClipStats::default() };
        Self { host, state: Mutex::new(state), waker: Mutex::new(None) }
    }

    pub fn policy(&self) -> ClipboardPolicy {
        lock(&self.state).policy
    }

    /// The user's toggle. Turning the bridge off drops a push the guest has not taken.
    pub fn set_policy(&self, policy: ClipboardPolicy) {
        let mut state = lock(&self.state);
        state.policy = policy;
        if policy == ClipboardPolicy::Disabled {
            state.push = None;
        }
    }

    pub fn stats(&self) -> ClipStats {
        lock(&self.state).stats
    }

    /// The `origin_nonce` this bridge stamps.
    pub fn nonce(&self) -> u64 {
        lock(&self.state).nonce
    }

    fn header(state: &ClipState, tag: ClipWireTag, content_hash: u64) -> ClipWireHeader {
        ClipWireHeader { tag, flags: 0, generation: state.generation, content_hash, origin_nonce: state.nonce }
    }

    /// The user copied on the host: what the VM may see goes to the guest as `Data`, unless
    /// the bridge is off or it is the guest's own content coming back. `true` when queued.
    pub fn host_copied(&self, entries: Vec<(String, Vec<u8>)>) -> bool {
        let entries = shareable(entries, &[]);
        let mut state = lock(&self.state);
        if state.policy == ClipboardPolicy::Disabled || entries.is_empty() {
            return false;
        }
        let hash = content_hash(&entries);
        if state.last_synced == Some(hash) {
            state.stats.echoes_suppressed += 1;
            return false;
        }
        state.last_synced = Some(hash);
        state.generation += 1;
        let msg = ClipWireMsg::Data { hdr: Self::header(&state, ClipWireTag::Data, hash), entries };
        state.push = Some((state.generation, encode_clip_frame(&msg)));
        state.stats.pushed_to_guest += 1;
        drop(state);
        if let Some(waker) = lock(&self.waker).as_ref() {
            waker.notify();
        }
        true
    }

    /// The latest host push newer than `seen`.
    fn push_since(&self, seen: u64) -> Option<(u64, Vec<u8>)> {
        lock(&self.state).push.as_ref().filter(|(generation, _)| *generation > seen).cloned()
    }

    /// One message from the guest; the reply, if any.
    pub fn on_guest_msg(&self, msg: ClipWireMsg) -> Option<ClipWireMsg> {
        let hdr = *msg.header();
        let mut state = lock(&self.state);
        let refuse = |state: &mut ClipState, reason: &str| {
            state.stats.rejected += 1;
            Some(ClipWireMsg::Reject { hdr: Self::header(state, ClipWireTag::Reject, 0), reason: reason.to_string() })
        };
        if let ClipWireMsg::Reject { .. } = msg {
            return None;
        }
        if state.policy != ClipboardPolicy::Bidirectional {
            return refuse(&mut state, "the guest may not read or set the host clipboard");
        }
        if hdr.flags & CLIP_FLAG_PRIMARY != 0 {
            return refuse(&mut state, "only the clipboard is shared, not the primary selection");
        }
        if hdr.origin_nonce == state.nonce {
            state.stats.echoes_suppressed += 1;
            return None;
        }
        match msg {
            ClipWireMsg::Announce { mimes, .. } => {
                let wanted: Vec<String> = mimes.into_iter().filter(|m| mime_allowed(m)).collect();
                (!wanted.is_empty()).then(|| ClipWireMsg::RequestData { hdr: Self::header(&state, ClipWireTag::RequestData, hdr.content_hash), wanted_mimes: wanted })
            }
            ClipWireMsg::RequestData { wanted_mimes, .. } => {
                drop(state);
                let entries = shareable(self.host.read(), &wanted_mimes);
                let state = lock(&self.state);
                Some(ClipWireMsg::Data { hdr: Self::header(&state, ClipWireTag::Data, content_hash(&entries)), entries })
            }
            ClipWireMsg::Data { entries, .. } => {
                let entries = shareable(entries, &[]);
                let hash = content_hash(&entries);
                if entries.is_empty() || state.last_synced == Some(hash) {
                    state.stats.echoes_suppressed += u64::from(!entries.is_empty());
                    return None;
                }
                state.last_synced = Some(hash);
                state.stats.written_to_host += 1;
                drop(state);
                self.host.write(&entries);
                None
            }
            ClipWireMsg::Clear { .. } => {
                state.last_synced = Some(content_hash(&[]));
                state.stats.written_to_host += 1;
                drop(state);
                self.host.write(&[]);
                None
            }
            ClipWireMsg::Reject { .. } => None,
        }
    }

    pub(crate) fn service(self: &Arc<Self>) -> Box<dyn Service> {
        Box::new(ClipboardService { bridge: self.clone(), buf: Vec::new(), seen: 0 })
    }
}

struct ClipboardService {
    bridge: Arc<ClipboardBridge>,
    buf: Vec<u8>,
    seen: u64,
}

impl Service for ClipboardService {
    fn on_data(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        self.buf.extend_from_slice(data);
        loop {
            match parse_clip_frame(&self.buf, CLIPBOARD_MAX_BYTES) {
                ClipParse::NeedMore => return Ok(()),
                ClipParse::Bad(why) => return Err(why),
                ClipParse::Frame(msg, used) => {
                    self.buf.drain(..used);
                    if let Some(reply) = self.bridge.on_guest_msg(msg) {
                        out.extend_from_slice(&encode_clip_frame(&reply));
                    }
                }
            }
        }
    }

    fn poll_out(&mut self, out: &mut Vec<u8>, _max: usize) {
        if let Some((generation, frame)) = self.bridge.push_since(self.seen) {
            self.seen = generation;
            out.extend_from_slice(&frame);
        }
    }
}
