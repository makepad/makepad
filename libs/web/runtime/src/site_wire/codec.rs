#![forbid(unsafe_code)]
//! Little-endian, length-delimited site messages. Collections grow only as elements
//! decode. Display lists and page input use the same validated codec as the renderer.
use super::*;
use std::sync::Arc;
use makepad_compact_str::CompactStr;
use makepad_web_types::domain_ipc;

type Error = SiteError;
type Result<T> = std::result::Result<T, Error>;

pub const SITE_WIRE_MAGIC: u8 = 0x53;
/// Existing nested record formats remain byte-for-byte compatible.
pub const SITE_WIRE_VERSION: u8 = 3;
/// Only WebMCP requests, responses and change events use the v6 extension.
pub const WEBMCP_WIRE_VERSION: u8 = 6;
/// Scene-only frames, commits and scroll synchronisation use the v7 extension.
pub const SCENE_WIRE_VERSION: u8 = 7;
/// Renderer init records with an additional VP8 capability.
pub const RENDERER_INIT_WIRE_VERSION: u8 = 10;

pub const WIRE_KIND_COMMAND: u8 = 0;
pub const WIRE_KIND_EVENT: u8 = 1;
pub const WIRE_KIND_STORAGE_REQUEST: u8 = 2;
pub const WIRE_KIND_STORAGE_REPLY: u8 = 3;
pub const WIRE_KIND_REPLY: u8 = 4;
pub const WIRE_KIND_BROKER_REQUEST: u8 = 5;
pub const WIRE_KIND_BROKER_REPLY: u8 = 6;
pub const WIRE_KIND_GPU_LEASE_EVENT: u8 = 7;

/// Bit 0: message references an out-of-band shared-memory bulk payload descriptor.
pub const WIRE_FLAG_BULK_DESCRIPTOR: u8 = 1 << 0;
/// Bit 1: a list frame requests dispatch of locally scrolled wheels.
const WIRE_FLAG_OBSERVE_WHEEL: u8 = 1 << 1;
/// Bit 2: this v7 event needs its companion commit to show new pixels.
const WIRE_FLAG_SCENE_COMPANION: u8 = 1 << 2;
/// Bit 3: an observed wheel target at the appended point can now cancel.
const WIRE_FLAG_CANCELABLE_WHEEL: u8 = 1 << 3;
pub const WIRE_KNOWN_FLAGS: u8 = WIRE_FLAG_BULK_DESCRIPTOR | WIRE_FLAG_OBSERVE_WHEEL | WIRE_FLAG_SCENE_COMPANION
    | WIRE_FLAG_CANCELABLE_WHEEL;

/// Maximum encoded bytes accepted for a single inline site wire frame (64 MiB).
pub const MAX_WIRE_MESSAGE_BYTES: usize = 64 << 20;
/// Maximum encoded bytes accepted for a single `PutImageEncoded` compressed payload (32 MiB).
pub const MAX_ENCODED_IMAGE_WIRE_BYTES: usize = 32 << 20;
/// Maximum recursion depth while decoding nested containers (`WireNode`, `WireValue`, etc.).
pub const MAX_WIRE_NESTING_DEPTH: u8 = 64;
/// Maximum collection header allocations per single decoded frame (defeats empty-Vec amplification).
pub const MAX_WIRE_COLLECTIONS_PER_FRAME: usize = 65_536;

pub const WIRE_KIND_RENDERER_INIT: u8 = 8;
pub const WIRE_KIND_SCENE_COMMIT: u8 = 13;
pub const WIRE_KIND_SYNC_SCROLLS: u8 = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BulkHeader {
    pub version: u16,
    pub backing_alloc: u64,
    pub byte_len: u64,
    pub checksum_crc32c: u32,
}

fn invalid(reason: &str) -> Error { SiteError::InvalidMessage(reason.to_owned()) }

/// What one frame may decode into: collection headers, and bytes of collection elements.
#[derive(Clone, Copy)]
struct FrameBudget {
    collections: usize,
    allocation_bytes: usize,
}

const FRAME_BUDGET: FrameBudget = FrameBudget { collections: MAX_WIRE_COLLECTIONS_PER_FRAME, allocation_bytes: MAX_WIRE_MESSAGE_BYTES };
/// A scene is one frame of many small tables. Their count is bounded by the frame's bytes, a
/// header taking eight, and what they decode into by the scene limits. Past either, a site
/// sends the scene as a first part and patches.
const SCENE_BUDGET: FrameBudget = FrameBudget {
    collections: MAX_WIRE_MESSAGE_BYTES / 8,
    allocation_bytes: wt::SceneLimits::DEFAULT.max_table_bytes,
};

struct Decoder<'a> {
    input: &'a [u8],
    depth: u8,
    collections_left: usize,
    allocation_left: usize,
}

impl Decoder<'_> {
    fn enter(&mut self) -> Result<()> {
        if self.depth >= MAX_WIRE_NESTING_DEPTH { return Err(invalid("nesting depth")); }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) { self.depth -= 1; }

    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.enter()?;
        let result = read(self);
        self.leave();
        result
    }

    fn length(&mut self, min_item_bytes: usize) -> Result<usize> {
        self.collections_left = self.collections_left.checked_sub(1).ok_or_else(|| invalid("collection budget"))?;
        let n = usize::get(self)?;
        if n.saturating_mul(min_item_bytes) > self.input.len() { return Err(invalid("count exceeds remaining bytes")); }
        Ok(n)
    }

    /// Takes `bytes` of decoded memory from the frame's budget before they are allocated.
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.allocation_left = self.allocation_left.checked_sub(bytes).ok_or_else(|| invalid("collection memory"))?;
        Ok(())
    }
}

fn take<'a>(input: &mut Decoder<'a>, len: usize) -> Result<&'a [u8]> {
    let (field, rest) = input.input.split_at_checked(len).ok_or_else(|| invalid("truncated field"))?;
    input.input = rest;
    Ok(field)
}

trait Wire: Sized {
    const MAX_ITEMS: usize = usize::MAX;
    fn put(&self, out: &mut Vec<u8>) -> Result<()>;
    fn get(input: &mut Decoder<'_>) -> Result<Self>;
    fn put_slice(slice: &[Self], out: &mut Vec<u8>) -> Result<()> {
        for value in slice { value.put(out)?; }
        Ok(())
    }
    fn get_vec(len: usize, input: &mut Decoder<'_>) -> Result<Vec<Self>> {
        if len > Self::MAX_ITEMS { return Err(invalid("too many items")); }
        input.charge(len.saturating_mul(std::mem::size_of::<Self>()))?;
        let mut values = Vec::with_capacity(len.min(4096));
        for _ in 0..len { values.push(Self::get(input)?); }
        Ok(values)
    }
}

macro_rules! numbers {
    ($($t:ty),+) => {$(
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) -> Result<()> { out.extend_from_slice(&self.to_le_bytes()); Ok(()) }
            fn get(input: &mut Decoder<'_>) -> Result<Self> {
                Ok(Self::from_le_bytes(take(input, std::mem::size_of::<Self>())?.try_into().unwrap()))
            }
        }
    )+};
}
numbers!(u16, u32, u64, i32, i64, f32, f64);

impl Wire for usize {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { (*self as u64).put(out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { u64::get(input)?.try_into().map_err(|_| invalid("index overflow")) }
}

impl Wire for u8 {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { out.push(*self); Ok(()) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok(take(input, 1)?[0]) }
    fn put_slice(slice: &[Self], out: &mut Vec<u8>) -> Result<()> { out.extend_from_slice(slice); Ok(()) }
    fn get_vec(len: usize, input: &mut Decoder<'_>) -> Result<Vec<Self>> { Ok(take(input, len)?.to_vec()) }
}

impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { (*self as u8).put(out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        match u8::get(input)? { 0 => Ok(false), 1 => Ok(true), _ => Err(invalid("boolean")) }
    }
}

fn bytes<'a>(input: &mut Decoder<'a>) -> Result<&'a [u8]> {
    let n = input.length(1)?;
    take(input, n)
}

impl<T: Wire> Wire for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { self.len().put(out)?; T::put_slice(self, out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { input.nested(|d| T::get_vec(d.length(1)?, d)) }
}

fn put_str(value: &str, out: &mut Vec<u8>) -> Result<()> {
    value.len().put(out)?;
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn string<'a>(input: &mut Decoder<'a>) -> Result<&'a str> {
    std::str::from_utf8(bytes(input)?).map_err(|_| invalid("UTF-8"))
}

impl Wire for String {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { put_str(self, out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok(string(input)?.to_owned()) }
}

/// The bytes of a `String`.
impl Wire for CompactStr {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { put_str(self, out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok(string(input)?.into()) }
}

impl Wire for Arc<str> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { put_str(self, out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok(Arc::from(string(input)?)) }
}

impl<T: Wire> Wire for Box<T> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { self.as_ref().put(out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { input.nested(T::get).map(Box::new) }
}

impl<T: Wire> Wire for Arc<T> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { self.as_ref().put(out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { input.nested(T::get).map(Arc::new) }
}

impl<T: Wire> Wire for Arc<[T]> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { self.len().put(out)?; T::put_slice(self, out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { <Vec<T> as Wire>::get(input).map(Arc::from) }
}

impl<T: Wire> Wire for Option<T> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.is_some().put(out)?;
        if let Some(value) = self { value.put(out)?; }
        Ok(())
    }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { bool::get(input)?.then(|| input.nested(T::get)).transpose() }
}

impl<T: Wire, E: Wire> Wire for std::result::Result<T, E> {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> {
        self.is_ok().put(out)?;
        match self { Ok(v) => v.put(out), Err(e) => e.put(out) }
    }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        Ok(if bool::get(input)? { Ok(T::get(input)?) } else { Err(E::get(input)?) })
    }
}

impl Wire for () {
    fn put(&self, _: &mut Vec<u8>) -> Result<()> { Ok(()) }
    fn get(_: &mut Decoder<'_>) -> Result<Self> { Ok(()) }
}

impl<A: Wire, B: Wire> Wire for (A, B) {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { self.0.put(out)?; self.1.put(out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok((A::get(input)?, B::get(input)?)) }
}

impl<A: Wire, B: Wire, C: Wire> Wire for (A, B, C) {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { self.0.put(out)?; self.1.put(out)?; self.2.put(out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok((A::get(input)?, B::get(input)?, C::get(input)?)) }
}

/// The elements back to back, without a count.
impl<T: Wire, const N: usize> Wire for [T; N] {
    fn put(&self, out: &mut Vec<u8>) -> Result<()> { T::put_slice(self, out) }
    fn get(input: &mut Decoder<'_>) -> Result<Self> {
        let mut failed = None;
        let read: [Option<T>; N] = std::array::from_fn(|_| {
            if failed.is_some() { return None; }
            T::get(input).map_err(|e| failed = Some(e)).ok()
        });
        match failed {
            Some(e) => Err(e),
            // Every element was read: none is `None`.
            None => Ok(read.map(|value| value.expect("element read"))),
        }
    }
}

// Encode the nested frame directly into the envelope.
macro_rules! page_frame {
    ($t:ty, $encode:ident, $decode:ident) => {
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) -> Result<()> {
                let start = out.len();
                0u64.put(out)?;
                domain_ipc::$encode(self, out);
                let len = (out.len() - start - 8) as u64;
                out[start..start + 8].copy_from_slice(&len.to_le_bytes());
                Ok(())
            }
            fn get(input: &mut Decoder<'_>) -> Result<Self> {
                let frame = bytes(input)?;
                let mut budget = domain_ipc::DecodeBudget {
                    collections: input.collections_left,
                    allocation_bytes: input.allocation_left,
                };
                let result = domain_ipc::$decode(frame, &mut budget);
                input.collections_left = budget.collections;
                input.allocation_left = budget.allocation_bytes;
                result.map_err(|e| invalid(&e.to_string()))
            }
        }
    };
}
page_frame!(wt::DisplayList, encode_display_list, decode_display_list_bounded);
page_frame!(wt::PageCommand, encode_command, decode_command_bounded);
page_frame!(wt::PageEvent, encode_event, decode_event_bounded);

// Fields after `; local` never travel: they decode as their default.
macro_rules! fields {
    ($name:ty, $($(#[$attr:meta])* $field:ident),+ $(; local $($local:ident),+)?) => {
        impl Wire for $name {
            fn put(&self, out: &mut Vec<u8>) -> Result<()> {  $($(#[$attr])* self.$field.put(out)?;)+ Ok(()) }
            fn get(input: &mut Decoder<'_>) -> Result<Self> {
                Ok(Self { $($(#[$attr])* $field: Wire::get(input)?,)+ $($($local: Default::default(),)+)? })
            }
        }
    };
}

macro_rules! newtype {
    ($($t:ty),+) => {$(
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) -> Result<()> { self.0.put(out) }
            fn get(input: &mut Decoder<'_>) -> Result<Self> { Ok(Self(Wire::get(input)?)) }
        }
    )+};
}

macro_rules! read_field { ($input:ident, $name:ident) => { Wire::get($input)? }; }
// As in `fields!`, a variant's fields after `; local` never travel.
macro_rules! variants {
    ($name:ty { $($tag:literal => $variant:ident $(($($member:ident),+))?
        $({$($field:ident),+ $(; local $($local:ident),+)?})?),+ $(,)? }) => {
        impl Wire for $name {
            fn put(&self, out: &mut Vec<u8>) -> Result<()> {
                match self { $(Self::$variant $(($($member),+))? $({$($field,)+ $($($local: _,)+)?})? => {
                    out.push($tag);
                    $($($member.put(out)?;)+)?
                    $($($field.put(out)?;)+)?
                }),+ }
                Ok(())
            }
            fn get(input: &mut Decoder<'_>) -> Result<Self> {
                Ok(match u8::get(input)? {
                    $($tag => Self::$variant $(($(read_field!(input, $member)),+))?
                        $({$($field: Wire::get(input)?,)+ $($($local: Default::default(),)+)?})?),+,
                    _ => return Err(invalid(concat!(stringify!($name), " tag"))),
                })
            }
        }
    };
}

mod schema;
#[cfg(test)]
mod scene_tests;
mod webmcp;
pub(crate) use webmcp::valid_webmcp_arguments;
mod resources;
pub use resources::VideoFramePacket;

fn encode(kind: u8, value: &impl Wire) -> Result<Vec<u8>> {
    encode_version(kind, value, SITE_WIRE_VERSION)
}

fn encode_version(kind: u8, value: &impl Wire, version: u8) -> Result<Vec<u8>> {
    let mut out = vec![SITE_WIRE_MAGIC, version, kind, 0];
    value.put(&mut out)?;
    if out.len() > MAX_WIRE_MESSAGE_BYTES { return Err(invalid("message too large")); }
    Ok(out)
}

/// Decodes one whole frame written in any of `versions`, the first being the one a mismatch
/// names, and returns the version found.
fn decode_frame<T: Wire>(kind: u8, flags: u8, input: &[u8], versions: &[u8], budget: FrameBudget) -> Result<(T, u8)> {
    if input.len() > MAX_WIRE_MESSAGE_BYTES { return Err(invalid("message too large")); }
    let mut d = Decoder { input, depth: 0, collections_left: budget.collections, allocation_left: budget.allocation_bytes };
    if u8::get(&mut d)? != SITE_WIRE_MAGIC { return Err(invalid("magic")); }
    let found = u8::get(&mut d)?;
    if !versions.contains(&found) { return Err(SiteError::ProtocolMismatch { expected: versions[0], found }); }
    if u8::get(&mut d)? != kind { return Err(invalid("message kind")); }
    let actual = u8::get(&mut d)?;
    if actual & !WIRE_KNOWN_FLAGS != 0 || actual != flags { return Err(invalid("flags")); }
    let value = T::get(&mut d)?;
    if !d.input.is_empty() { return Err(invalid("trailing bytes")); }
    Ok((value, found))
}

fn decode_with_flags<T: Wire>(kind: u8, flags: u8, input: &[u8], version: Option<fn(&T) -> u8>) -> Result<T> {
    let versions: &[u8] = if version.is_some() { &[SITE_WIRE_VERSION, WEBMCP_WIRE_VERSION] } else { &[SITE_WIRE_VERSION] };
    let (value, found) = decode_frame(kind, flags, input, versions, FRAME_BUDGET)?;
    if let Some(version) = version {
        let expected = version(&value);
        if expected != found { return Err(SiteError::ProtocolMismatch { expected, found }); }
    }
    Ok(value)
}

fn decode<T: Wire>(kind: u8, input: &[u8]) -> Result<T> { decode_with_flags(kind, 0, input, None) }

pub fn encode_video_frame(packet: &VideoFramePacket) -> Result<Vec<u8>> {
    encode(WIRE_KIND_GPU_LEASE_EVENT, packet)
}

pub fn decode_video_frame(bytes: &[u8]) -> Result<VideoFramePacket> {
    decode(WIRE_KIND_GPU_LEASE_EVENT, bytes)
}

/// A commit is encoded as it is and checked where it arrives.
pub fn encode_scene_commit(commit: &wt::SceneCommit) -> Result<Vec<u8>> {
    encode_version(WIRE_KIND_SCENE_COMMIT, commit, SCENE_WIRE_VERSION)
}

/// Decodes a commit inside the scene budget and checks everything it says about itself.
/// Whether it fits what is installed is for [`wt::SceneHead::admits`] and
/// [`wt::Scene::apply`]: a commit refused here or there is dropped whole.
pub fn decode_scene_commit(bytes: &[u8]) -> Result<wt::SceneCommit> {
    let (commit, _) = decode_frame::<wt::SceneCommit>(WIRE_KIND_SCENE_COMMIT, 0, bytes, &[SCENE_WIRE_VERSION], SCENE_BUDGET)?;
    commit.validate(&wt::SceneLimits::DEFAULT).map_err(|e| invalid(&e.to_string()))?;
    Ok(commit)
}

pub fn encode_sync_scrolls(sync: &wt::SyncScrolls) -> Result<Vec<u8>> {
    encode_version(WIRE_KIND_SYNC_SCROLLS, sync, SCENE_WIRE_VERSION)
}

pub fn decode_sync_scrolls(bytes: &[u8]) -> Result<wt::SyncScrolls> {
    let (sync, _) = decode_frame::<wt::SyncScrolls>(WIRE_KIND_SYNC_SCROLLS, 0, bytes, &[SCENE_WIRE_VERSION], FRAME_BUDGET)?;
    sync.validate(&wt::SceneLimits::DEFAULT).map_err(|e| invalid(&e.to_string()))?;
    Ok(sync)
}

pub fn encode_bulk_header(header: &BulkHeader) -> Result<Vec<u8>> {
    let mut out = encode(WIRE_KIND_GPU_LEASE_EVENT, header)?;
    out[3] = WIRE_FLAG_BULK_DESCRIPTOR;
    Ok(out)
}

pub fn decode_bulk_header(bytes: &[u8]) -> Result<BulkHeader> {
    let header: BulkHeader = decode_with_flags(WIRE_KIND_GPU_LEASE_EVENT, WIRE_FLAG_BULK_DESCRIPTOR, bytes, None)?;
    if header.version != 1 || header.backing_alloc == 0 || header.byte_len == 0 || usize::try_from(header.byte_len).is_err() {
        return Err(invalid("bulk descriptor"));
    }
    Ok(header)
}

pub fn encode_renderer_init(init: &crate::RendererInitConfig) -> Result<Vec<u8>> {
    if init.media_capabilities.vp8 == Default::default() {
        return encode(WIRE_KIND_RENDERER_INIT, init);
    }
    encode_version(WIRE_KIND_RENDERER_INIT, &(init.clone(), init.media_capabilities.vp8.clone()), RENDERER_INIT_WIRE_VERSION)
}

pub fn decode_renderer_init(bytes: &[u8]) -> Result<crate::RendererInitConfig> {
    if bytes.get(1) != Some(&RENDERER_INIT_WIRE_VERSION) {
        return decode(WIRE_KIND_RENDERER_INIT, bytes);
    }
    let ((mut init, vp8), _) = decode_frame::<(crate::RendererInitConfig, wt::media::CodecCapability)>(
        WIRE_KIND_RENDERER_INIT, 0, bytes, &[RENDERER_INIT_WIRE_VERSION], FRAME_BUDGET,
    )?;
    init.media_capabilities.vp8 = vp8;
    Ok(init)
}

pub fn encode_broker_request(id: crate::CapabilityId, op: &crate::BrokerOp) -> Result<Vec<u8>> {
    encode(WIRE_KIND_BROKER_REQUEST, &(id, op.clone()))
}

pub fn decode_broker_request(bytes: &[u8]) -> Result<(crate::CapabilityId, crate::BrokerOp)> {
    decode(WIRE_KIND_BROKER_REQUEST, bytes)
}

pub fn encode_broker_reply(reply: &std::result::Result<(), crate::BrokerError>) -> Result<Vec<u8>> {
    encode(WIRE_KIND_BROKER_REPLY, reply)
}

pub fn decode_broker_reply(bytes: &[u8]) -> Result<std::result::Result<(), crate::BrokerError>> {
    decode(WIRE_KIND_BROKER_REPLY, bytes)
}

fn valid_rect(rect: wt::Rect) -> bool {
    [rect.x, rect.y, rect.width, rect.height].into_iter().all(f32::is_finite)
        && rect.width >= 0. && rect.height >= 0.
}

/// Scroll synchronisation is its own v7 frame; every other command is a command frame.
pub fn encode_command(value: &SiteCommand) -> Result<Vec<u8>> {
    if let SiteCommand::SyncScrolls(sync) = value { return encode_sync_scrolls(sync); }
    encode_version(WIRE_KIND_COMMAND, value, webmcp::command_version(value))
}
pub fn decode_command(bytes: &[u8]) -> Result<SiteCommand> {
    if bytes.get(2) == Some(&WIRE_KIND_SYNC_SCROLLS) { return decode_sync_scrolls(bytes).map(SiteCommand::SyncScrolls); }
    match decode_with_flags(WIRE_KIND_COMMAND, 0, bytes, Some(webmcp::command_version))? {
        SiteCommand::SyncScrolls(_) => Err(invalid("scroll synchronisation in a command frame")),
        command => Ok(command),
    }
}
pub fn encode_reply(value: &SiteReply) -> Result<Vec<u8>> { encode_version(WIRE_KIND_REPLY, value, webmcp::reply_version(value)) }
pub fn decode_reply(bytes: &[u8]) -> Result<SiteReply> { decode_with_flags(WIRE_KIND_REPLY, 0, bytes, Some(webmcp::reply_version)) }
/// A frame's scene is not part of its event frame: see [`encode_event_scene`].
pub fn encode_event(value: &SiteEvent) -> Result<Vec<u8>> {
    let version = match value {
        SiteEvent::Frame(frame) if frame.scene_required => SCENE_WIRE_VERSION,
        _ => webmcp::event_version(value),
    };
    let mut bytes = encode_version(WIRE_KIND_EVENT, value, version)?;
    if let SiteEvent::Frame(frame) = value {
        if frame.scene_required && frame.scene.is_some() {
            bytes[3] = WIRE_FLAG_SCENE_COMPANION;
        } else if !frame.scene_required && frame.observes_wheel {
            bytes[3] = WIRE_FLAG_OBSERVE_WHEEL;
        }
        if let Some(at) = frame.cancelable_wheel {
            bytes[3] |= WIRE_FLAG_CANCELABLE_WHEEL;
            at.put(&mut bytes)?;
            if bytes.len() > MAX_WIRE_MESSAGE_BYTES { return Err(invalid("message too large")); }
        }
    }
    Ok(bytes)
}

/// The scene frame that travels beside the event frame of a `Frame` carrying a scene.
pub fn encode_event_scene(value: &SiteEvent) -> Result<Option<Vec<u8>>> {
    let SiteEvent::Frame(CommittedFrame { scene: Some(commit), .. }) = value else { return Ok(None) };
    encode_scene_commit(commit).map(Some)
}

/// Decodes an event frame and the scene frame sent beside it. A scene that is refused, or is
/// not this frame's, is returned as the tab to ask a whole scene of
/// (`SiteCommand::RequestFullScene`); the event is delivered without it.
pub fn decode_event_with_scene(event: &[u8], scene: Option<&[u8]>) -> Result<(SiteEvent, Option<u64>)> {
    let expected = event.get(3).is_some_and(|flags| flags & WIRE_FLAG_SCENE_COMPANION != 0);
    let mut event = decode_event(event)?;
    let SiteEvent::Frame(frame) = &mut event else { return Ok((event, None)) };
    let Some(scene) = scene else {
        let refused = expected.then_some(frame.tab_id);
        return Ok((event, refused));
    };
    match decode_scene_commit(scene) {
        Ok(commit) if (commit.placement_id, commit.nav_epoch, commit.doc_incarnation, commit.surface_id)
            == (frame.tab_id, frame.nav_epoch, frame.doc_incarnation, frame.surface_id) => {
            frame.scene = Some(Arc::new(commit));
            Ok((event, None))
        }
        _ => { let tab = frame.tab_id; Ok((event, Some(tab))) }
    }
}
pub fn decode_event(bytes: &[u8]) -> Result<SiteEvent> {
    let scene = matches!(bytes, [_, SCENE_WIRE_VERSION, WIRE_KIND_EVENT, ..]);
    let allowed = if scene { WIRE_FLAG_SCENE_COMPANION } else { WIRE_FLAG_OBSERVE_WHEEL };
    let flags = bytes.get(3).copied().unwrap_or_default() & (allowed | WIRE_FLAG_CANCELABLE_WHEEL);
    let event = if scene || flags != 0 {
        let version = if scene { SCENE_WIRE_VERSION } else { SITE_WIRE_VERSION };
        let (mut event, point) = if flags & WIRE_FLAG_CANCELABLE_WHEEL != 0 {
            let ((event, at), _) = decode_frame::<(SiteEvent, wt::Point)>(WIRE_KIND_EVENT, flags, bytes, &[version], FRAME_BUDGET)?;
            if !at.x.is_finite() || !at.y.is_finite() { return Err(invalid("wheel position")); }
            (event, Some(at))
        } else {
            (decode_frame(WIRE_KIND_EVENT, flags, bytes, &[version], FRAME_BUDGET)?.0, None)
        };
        let SiteEvent::Frame(frame) = &mut event else { return Err(invalid("frame flags on non-frame")); };
        // A scene-only frame carries this version even if only acknowledging
        // input. Losing a scene packet must never install the empty list.
        frame.scene_required = scene;
        frame.observes_wheel = flags & WIRE_FLAG_OBSERVE_WHEEL != 0;
        frame.cancelable_wheel = point;
        event
    } else {
        decode_with_flags(WIRE_KIND_EVENT, 0, bytes, Some(webmcp::event_version))?
    };
    let ops = match &event {
        SiteEvent::Runtime { event: RuntimeEvent::WebMcpToolsChanged { doc_incarnation, tool_count }, .. }
            if *doc_incarnation == 0 || *tool_count as usize > wt::webmcp::MAX_WEBMCP_TOOLS_PER_DOC =>
                return Err(invalid("WebMCP announcement")),
        SiteEvent::Runtime { event: RuntimeEvent::DownloadChunk { bytes, .. }, .. }
            if bytes.len() > crate::fetch_worker::DOWNLOAD_CHUNK_BYTES => return Err(invalid("download chunk length")),
        SiteEvent::Resources { ops, .. } => ops.as_slice(),
        SiteEvent::Runtime { event: RuntimeEvent::Resource(op), .. } => std::slice::from_ref(op),
        SiteEvent::Frame(f) => {
            if ![f.dpi, f.viewport.width, f.viewport.height, f.content_size.width, f.content_size.height,
                f.overscan_rect.width, f.overscan_rect.height].into_iter().all(|v| v.is_finite() && v >= 0.)
                || ![f.scroll_offset.x, f.scroll_offset.y, f.min_scroll.x, f.min_scroll.y,
                    f.overscan_rect.x, f.overscan_rect.y].into_iter().all(f32::is_finite) {
                return Err(invalid("frame geometry"));
            }
            if !valid_rect(f.clip_rect) { return Err(invalid("viewport clip")); }
            let mut last = None;
            for p in &f.embedded_surfaces {
                let r = p.clip_radii;
                if p.surface_id == wt::SurfaceId::LOCAL || !valid_rect(p.content_rect) || !valid_rect(p.visible_clip_rect)
                    || ![r.tl, r.tr, r.bl, r.br].into_iter().all(|v| v.is_finite() && v >= 0.)
                    || !p.transform_to_parent.iter().all(|v| v.is_finite())
                    || !(0.0..=1.0).contains(&p.effective_opacity)
                    || last.is_some_and(|i| i >= p.paint_order)
                    || !matches!(f.display_list.items.get(p.paint_order as usize),
                        Some(wt::DisplayItem::EmbedSurface { surface_id, .. }) if *surface_id == p.surface_id) {
                    return Err(invalid("embedded surface placement"));
                }
                last = Some(p.paint_order);
            }
            if f.opacity.iter().any(|&(i, v)| !(0.0..=1.0).contains(&v)
                || !matches!(f.display_list.items.get(i), Some(wt::DisplayItem::PushOpacity(_)))) {
                return Err(invalid("frame opacity"));
            }
            &[]
        }
        _ => &[],
    };
    for op in ops {
        if let ResourceOp::PutImageEncoded { width, height, rgba, encoded, .. } = op {
            if *width == 0 || *height == 0 || encoded.is_empty() || encoded.len() > MAX_ENCODED_IMAGE_WIRE_BYTES {
                return Err(invalid("encoded image"));
            }
            if let Some(px) = rgba { resources::check_pixels(*width, *height, true, px)?; }
        }
        if let ResourceOp::PutCanvasRgba { width, height, rgba, .. } | ResourceOp::PutImageRgba { width, height, rgba, .. } = op {
            resources::check_pixels(*width, *height, true, rgba)?;
        }
    }
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt::{BorderRadii, DisplayItem, Rect, SurfaceId};

    #[test]
    fn a_newly_cancelable_wheel_point_travels_on_list_and_scene_frames() {
        for scene_required in [false, true] {
            let point = wt::Point::new(1.5, 2.);
            let mut frame = CommittedFrame { observes_wheel: !scene_required, scene_required,
                cancelable_wheel: Some(point), ..Default::default() };
            let bytes = encode_event(&SiteEvent::Frame(frame.clone())).unwrap();
            assert!(matches!(decode_event(&bytes), Ok(SiteEvent::Frame(f)) if f.cancelable_wheel == Some(point)
                && f.observes_wheel == !scene_required && f.scene_required == scene_required));
            assert!(decode_event(&bytes[..bytes.len() - 1]).is_err());
            frame.cancelable_wheel = Some(wt::Point::new(f32::NAN, 1.));
            assert!(decode_event(&encode_event(&SiteEvent::Frame(frame)).unwrap()).is_err());
        }
    }

    #[test]
    fn observed_wheels_are_distinct_from_site_scrolls_and_only_list_frames_request_them() {
        let frame = CommittedFrame { observes_wheel: true, ..Default::default() };
        let bytes = encode_event(&SiteEvent::Frame(frame)).unwrap();
        assert!(matches!(decode_event(&bytes), Ok(SiteEvent::Frame(f)) if f.observes_wheel && !f.scene_required));
        let mut ack = encode_event(&SiteEvent::RenderAck { tab_id: 1, nav_epoch: 2, cycle_id: 3 }).unwrap();
        ack[3] = WIRE_FLAG_OBSERVE_WHEEL;
        assert!(decode_event(&ack).is_err());
        let wheel = SiteCommand::ObserveWheel { tab_id: 1, nav_epoch: 2, doc_incarnation: 3, dispatch: WheelDispatch::Start, x: 4., y: 5., dx: 6., dy: -7. };
        let decoded = decode_command(&encode_command(&wheel).unwrap()).unwrap();
        let SiteCommand::ObserveWheel { tab_id, nav_epoch, doc_incarnation, dispatch: WheelDispatch::Start, x, y, dx, dy } = decoded else { panic!() };
        assert_eq!((tab_id, nav_epoch, doc_incarnation, x, y, dx, dy), (1, 2, 3, 4., 5., 6., -7.));
        let prediction = Some((9, wt::Point::new(0., 17.)));
        let decision = SiteCommand::Wheel { tab_id, nav_epoch, doc_incarnation, wheel_seq: 8, dispatch: WheelDispatch::Chained, act: WheelAct::Step, prediction, x, y, dx, dy };
        let mut bytes = encode_command(&decision).unwrap();
        assert!(matches!(decode_command(&bytes), Ok(SiteCommand::Wheel {
            tab_id: 1, nav_epoch: 2, doc_incarnation: 3, wheel_seq: 8, dispatch: WheelDispatch::Chained,
            act: WheelAct::Step, prediction: decoded, x: 4., y: 5., dx: 6., dy: -7.,
        }) if decoded == prediction));
        bytes[4] = 32;
        bytes.drain(37..55);
        assert!(decode_command(&bytes).is_err(), "a wheel without transaction state must be refused");
        bytes[4] = 11;
        bytes.drain(13..29);
        assert!(decode_command(&bytes).is_err(), "a wheel without document identity must be refused");
        let root = SiteCommand::SyncScroll { tab_id, nav_epoch, doc_incarnation, scroll_seq: 9, x, y };
        let mut bytes = encode_command(&root).unwrap();
        assert!(matches!(decode_command(&bytes), Ok(SiteCommand::SyncScroll { doc_incarnation: 3, scroll_seq: 9, .. })));
        bytes[4] = 10;
        bytes.drain(21..29);
        assert!(decode_command(&bytes).is_err());
        let layers = SiteCommand::SyncLayerScrolls { tab_id, nav_epoch, doc_incarnation, scroll_seq: 9,
            root: Some(wt::Point::new(x, y)), layers: vec![(7, x, y)] };
        let bytes = encode_command(&layers).unwrap();
        assert!(matches!(decode_command(&bytes), Ok(SiteCommand::SyncLayerScrolls {
            doc_incarnation: 3, root: Some(p), layers, ..
        }) if p == wt::Point::new(x, y) && layers == [(7, x, y)]));
    }

    #[test]
    fn a_compact_text_has_the_bytes_of_a_string() {
        for text in ["", "GET", "caf\u{e9}", &"long ".repeat(20)] {
            let (mut compact, mut string) = (Vec::new(), Vec::new());
            CompactStr::from(text).put(&mut compact).unwrap();
            text.to_string().put(&mut string).unwrap();
            assert_eq!(compact, string);
            let mut input = Decoder { input: &string, depth: 0, collections_left: 1024, allocation_left: 1024 };
            assert_eq!(CompactStr::get(&mut input).unwrap(), text);
        }
    }

    #[test]
    fn site_wire_frames_are_owned_and_length_checked() {
        let surface_id = SurfaceId(11);
        let mut list = wt::DisplayList::default();
        list.push(DisplayItem::EmbedSurface { surface_id, rect: Rect::new(1., 2., 30., 40.), clip_radii: BorderRadii::ZERO });
        let frame = CommittedFrame { frame_rev: 5, surface_id, display_list: Arc::new(list), ..Default::default() };
        let encoded = encode_event(&SiteEvent::Frame(frame.clone())).unwrap();
        let SiteEvent::Frame(decoded) = decode_event(&encoded).unwrap() else { panic!() };
        assert_eq!((decoded.surface_id, decoded.frame_rev), (surface_id, 5));
        assert_eq!(frame.display_list, decoded.display_list);
        assert!(!Arc::ptr_eq(&frame.display_list, &decoded.display_list));
        for n in 0..encoded.len() { assert!(decode_event(&encoded[..n]).is_err()); }
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_event(&trailing).is_err());
        assert!(decode_command(&encoded).is_err());
        let resources = SiteEvent::Resources { tab_id: 1, nav_epoch: 2, frame_rev: 1, ops: vec![ResourceOp::PutImageRgba {
            handle: wt::ImageHandle(5), width: 1, height: 1, rgba: vec![0, 0, 0, 255],
        }] };
        let mut bytes = encode_event(&resources).unwrap();
        let SiteEvent::Resources { ops, .. } = decode_event(&bytes).unwrap() else { panic!() };
        assert_eq!(ops.len(), 1);
        bytes[29..37].fill(255);
        assert!(decode_event(&bytes).is_err());
        let bad_patch = CommittedFrame { opacity: vec![(0, 0.5)], ..frame.clone() };
        assert!(decode_event(&encode_event(&SiteEvent::Frame(bad_patch)).unwrap()).is_err());
        let mut bad_frame = frame;
        bad_frame.min_scroll.x = f32::NAN;
        assert!(decode_event(&encode_event(&SiteEvent::Frame(bad_frame)).unwrap()).is_err());
        let malformed = SiteEvent::Resources { tab_id: 1, nav_epoch: 2, frame_rev: 1, ops: vec![ResourceOp::PutCanvasRgba {
            handle: wt::CanvasHandle(3), width: u32::MAX, height: u32::MAX, rgba: vec![0; 4],
        }] };
        assert!(decode_event(&encode_event(&malformed).unwrap()).is_err());
        // Deterministic mutations cover tags, lengths and numeric fields without assuming
        // every mutation of a valid frame makes it invalid.
        for n in 0..encoded.len() {
            let mut mutated = encoded.clone();
            mutated[n] ^= 0xff;
            let _ = decode_event(&mutated);
        }
    }

    fn sync(nodes: &[u32]) -> wt::SyncScrolls {
        let updates = nodes.iter().map(|&scroll_node| wt::ScrollSync {
            key: wt::ScrollKey { placement_id: 4, scroll_node }, offset: wt::Point::new(-1.5, 30.25), seq: 9,
        }).collect();
        wt::SyncScrolls { placement_id: 4, doc_incarnation: 2, nav_epoch: 3, scroll_epoch: 5, scroll_seq: 9, updates }
    }

    #[test]
    fn scroll_synchronisation_is_its_own_frame_and_a_scene_request_a_command() {
        let command = SiteCommand::SyncScrolls(sync(&[0, 7]));
        let bytes = encode_command(&command).unwrap();
        assert_eq!(bytes[..4], [SITE_WIRE_MAGIC, SCENE_WIRE_VERSION, WIRE_KIND_SYNC_SCROLLS, 0]);
        assert_eq!(bytes, encode_sync_scrolls(&sync(&[0, 7])).unwrap());
        assert!(matches!(decode_command(&bytes), Ok(SiteCommand::SyncScrolls(decoded)) if decoded == sync(&[0, 7])));
        for n in 0..bytes.len() { assert!(decode_command(&bytes[..n]).is_err()); }
        // What a message says of itself is checked as it is decoded.
        assert!(decode_command(&encode_command(&SiteCommand::SyncScrolls(sync(&[7, 7]))).unwrap()).is_err());
        // Inside a command frame it would pass for a v3 record.
        let nested = encode_version(WIRE_KIND_COMMAND, &command, SITE_WIRE_VERSION).unwrap();
        assert!(decode_command(&nested).is_err());

        let request = encode_command(&SiteCommand::RequestFullScene { tab_id: 9 }).unwrap();
        assert_eq!(request, [&[SITE_WIRE_MAGIC, SITE_WIRE_VERSION, WIRE_KIND_COMMAND, 0, 26][..], &9u64.to_le_bytes()].concat());
        assert!(matches!(decode_command(&request), Ok(SiteCommand::RequestFullScene { tab_id: 9 })));
    }

    #[test]
    fn a_frames_scene_travels_beside_its_event_and_a_refused_one_names_its_tab() {
        let commit = |placement_id| Arc::new(wt::SceneCommit {
            placement_id, doc_incarnation: 2, nav_epoch: 3, surface_id: SurfaceId(4), base_scene_rev: 0, new_scene_rev: 1,
            resource_rev: 1, render_cycle: 6, ack_scroll_seq: 7, ack_wheel_seq: 8, scroll_epoch: 5,
            delta: wt::SceneDelta::Full(Arc::new(wt::Scene { viewport: wt::Size::new(30., 20.), ..Default::default() })),
        });
        let frame = |scene| SiteEvent::Frame(CommittedFrame {
            tab_id: 4, doc_incarnation: 2, nav_epoch: 3, surface_id: SurfaceId(4), frame_rev: 5, scene, ..Default::default()
        });
        // The event frame is the one a frame without a scene has.
        let event = encode_event(&frame(Some(commit(4)))).unwrap();
        assert_eq!(event, encode_event(&frame(None)).unwrap());
        assert_eq!(event[..3], [SITE_WIRE_MAGIC, SITE_WIRE_VERSION, WIRE_KIND_EVENT]);
        assert!(matches!(decode_event(&event), Ok(SiteEvent::Frame(decoded)) if decoded.scene.is_none()));
        assert_eq!(encode_event_scene(&frame(None)).unwrap(), None);
        assert_eq!(encode_event_scene(&SiteEvent::RenderAck { tab_id: 4, nav_epoch: 3, cycle_id: 1 }).unwrap(), None);
        let scene = encode_event_scene(&frame(Some(commit(4)))).unwrap().unwrap();
        assert_eq!(scene[..4], [SITE_WIRE_MAGIC, SCENE_WIRE_VERSION, WIRE_KIND_SCENE_COMMIT, 0]);

        let paired = |scene: Option<&[u8]>| match decode_event_with_scene(&event, scene).unwrap() {
            (SiteEvent::Frame(frame), refused) => (frame.scene, refused),
            other => panic!("not a frame: {other:?}"),
        };
        assert_eq!(paired(Some(&scene)), (Some(commit(4)), None));
        assert_eq!(paired(None), (None, None));
        // Truncated, of an unknown version, or another tab's: the frame arrives without it.
        assert_eq!(paired(Some(&scene[..scene.len() - 1])), (None, Some(4)));
        let mut only = frame(None);
        let SiteEvent::Frame(f) = &mut only else { unreachable!() };
        f.scene_required = true;
        let bytes = encode_event(&only).unwrap();
        assert_eq!(bytes[1], SCENE_WIRE_VERSION);
        for packet in [None, Some(&scene[..scene.len() - 1]), Some(scene.as_slice())] {
            let (decoded, ask) = decode_event_with_scene(&bytes, packet).unwrap();
            let SiteEvent::Frame(decoded) = decoded else { unreachable!() };
            assert!(decoded.scene_required);
            assert_eq!(decoded.scene.is_some(), packet == Some(scene.as_slice()));
            assert_eq!(ask, packet.filter(|p| p.len() < scene.len()).map(|_| 4));
        }
        let SiteEvent::Frame(f) = &mut only else { unreachable!() };
        f.scene = Some(commit(4));
        let expected = encode_event(&only).unwrap();
        assert_eq!(decode_event_with_scene(&expected, None).unwrap().1, Some(4), "a lost commit requests resynchronization");
        assert_eq!(decode_event_with_scene(&expected, Some(&scene)).unwrap().1, None);
        let SiteEvent::Frame(f) = &mut only else { unreachable!() };
        f.cancelable_wheel = Some(wt::Point::new(1., 2.));
        let flagged = encode_event(&only).unwrap();
        assert_eq!(decode_event_with_scene(&flagged, None).unwrap().1, Some(4));
        assert_eq!(decode_event_with_scene(&flagged, Some(&scene)).unwrap().1, None);
        let mut newer = scene.clone();
        newer[1] += 1;
        assert_eq!(paired(Some(&newer)), (None, Some(4)));
        let other = encode_event_scene(&frame(Some(commit(5)))).unwrap().unwrap();
        assert_eq!(paired(Some(&other)), (None, Some(4)));
        // A scene beside anything but a frame is not looked at; a bad event frame is still fatal.
        let ack = encode_event(&SiteEvent::RenderAck { tab_id: 4, nav_epoch: 3, cycle_id: 1 }).unwrap();
        assert!(matches!(decode_event_with_scene(&ack, Some(&scene)), Ok((SiteEvent::RenderAck { .. }, None))));
        let mut wrong = ack;
        wrong[1] = SCENE_WIRE_VERSION;
        assert!(decode_event(&wrong).is_err());
        assert!(decode_event_with_scene(&event[..event.len() - 1], Some(&scene)).is_err());
    }

    #[test]
    fn a_video_frame_keeps_its_bytes_and_its_schedule_stays_behind() {
        use wt::media::{VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoOrientation, VideoPixelLayout, VideoRotation};
        let frame = VideoFrameSurface {
            frame_id: 17, pts_ns: -4, duration_ns: 20, width: 64, height: 36,
            orientation: VideoOrientation { rotation: VideoRotation::Deg0, mirrored: false },
            color: VideoColorSpace::BT709, layout: VideoPixelLayout::GpuBiplanarNv12,
            backing: VideoFrameBacking::HostRef(11), lease: None,
        };
        let picture = encode_video_frame(&VideoFramePacket { frame: frame.clone(), lease_token: None }).unwrap();
        let op = ResourceOp::PutVideoFrame { handle: wt::VideoHandle(3), frame, schedule: Default::default() };
        let bytes = encode_event(&SiteEvent::Resources { tab_id: 1, nav_epoch: 2, frame_rev: 3, ops: vec![op] }).unwrap();
        // Header, the event's tag and three numbers, the count, the op's tag, the handle, the picture.
        let head = [&[SITE_WIRE_MAGIC, SITE_WIRE_VERSION, WIRE_KIND_EVENT, 0, 3][..], &1u64.to_le_bytes(), &2u64.to_le_bytes(),
            &3u64.to_le_bytes(), &1u64.to_le_bytes(), &[10], &3u64.to_le_bytes()].concat();
        assert_eq!(bytes, [&head[..], &picture[4..]].concat());
        let SiteEvent::Resources { ops, .. } = decode_event(&bytes).unwrap() else { panic!() };
        let [ResourceOp::PutVideoFrame { handle: wt::VideoHandle(3), frame, schedule }] = ops.as_slice() else { panic!("{ops:?}") };
        assert!(frame.frame_id == 17 && !schedule.active());
    }
}

use crate::storage_broker::{StorageError, StorageOp, StorageValue};
variants!(StorageOp { 0 => Get(key), 1 => Key(index), 2 => Length, 3 => Set(key, value), 4 => Remove(key),
    5 => Clear, 6 => Entries });
variants!(StorageValue { 0 => Text(value), 1 => Length(count), 2 => Changed(changed), 3 => Entries(entries) });
variants!(StorageError { 0 => Denied, 1 => Quota });

pub(crate) fn encode_storage_request(origin: Origin, kind: DevToolsStorageKind, op: StorageOp) -> Result<Vec<u8>> {
    encode(WIRE_KIND_STORAGE_REQUEST, &(origin,kind,op))
}
pub(crate) fn decode_storage_request(bytes: &[u8]) -> Result<(Origin, DevToolsStorageKind, StorageOp)> {
    decode(WIRE_KIND_STORAGE_REQUEST, bytes)
}
pub(crate) fn encode_storage_reply(result: std::result::Result<StorageValue, StorageError>) -> Result<Vec<u8>> {
    encode(WIRE_KIND_STORAGE_REPLY, &result)
}
pub(crate) fn decode_storage_reply(bytes: &[u8]) -> Result<std::result::Result<StorageValue, StorageError>> {
    decode(WIRE_KIND_STORAGE_REPLY, bytes)
}
