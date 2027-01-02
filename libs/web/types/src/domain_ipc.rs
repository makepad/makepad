#![forbid(unsafe_code)]
//! Binary framing for `PageCommand` and `PageEvent` between the browser chrome and a page
//! session, whether that session is a thread in this process or a MakepadOS Relax Domain on the
//! other end of a shared-memory ring.
//!
//! A frame is self-contained: `MAGIC`, `VERSION`, a kind byte (command or event), then the value.
//! Everything is little-endian and fixed-width; floats travel as their bit patterns, so a decoded
//! value is bit-equal to the one encoded. Strings and lists are a `u32` count followed by their
//! bytes or items.
//!
//! Decoding trusts nothing: every read is bounds-checked, every count is checked against the
//! bytes that are left before anything is allocated, and tags, booleans and UTF-8 are validated.
//! A bad frame is an `Err(IpcError)`, never a panic: a list reserves at most 4096 elements up
//! front and grows only as verified wire items decode.
//!
//! Cost: one pass over the value in each direction.

use crate::ipc_items::{get_display_list, put_display_list};
use crate::{BorderRadii, Color, CursorKind, EdgeSizes, FontSpec, PageCommand, PageEvent, PermissionScope, Point, Rect, Size, Web3dApi, WebInputEvent};
use std::fmt;

/// First byte of every frame.
pub const MAGIC: u8 = 0xD7;
/// Wire version. A change to the frozen `makepad-web-types` contract bumps it.
pub const VERSION: u8 = 10;

const KIND_COMMAND: u8 = 0;
const KIND_EVENT: u8 = 1;
const KIND_DISPLAY_LIST: u8 = 2;

pub fn encode_display_list(list: &crate::DisplayList, out: &mut Vec<u8>) {
    header(out, KIND_DISPLAY_LIST);
    put_display_list(out, list);
}

pub fn decode_display_list(bytes: &[u8]) -> Result<crate::DisplayList, IpcError> {
    let mut budget = DecodeBudget::STANDALONE;
    decode_display_list_bounded(bytes, &mut budget)
}

pub fn decode_display_list_bounded(bytes: &[u8], budget: &mut DecodeBudget) -> Result<crate::DisplayList, IpcError> {
    let mut r = Reader::open(bytes, KIND_DISPLAY_LIST)?;
    r.budget = *budget;
    let list = get_display_list(&mut r)?;
    r.finish()?;
    *budget = r.budget;
    Ok(list)
}

/// Why a frame was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpcError {
    /// The frame ends before the value does.
    Truncated,
    /// The first byte is not `MAGIC`.
    BadMagic(u8),
    /// The frame was written by another wire version.
    UnsupportedVersion(u8),
    /// A command was decoded as an event, or the other way round.
    WrongKind { expected: u8, found: u8 },
    /// An enum tag that names no variant.
    InvalidTag { what: &'static str, tag: u8 },
    /// A boolean byte other than 0 or 1.
    InvalidBool(u8),
    /// A string that is not UTF-8.
    InvalidUtf8,
    /// A count larger than the bytes left in the frame could hold.
    LengthOverflow { what: &'static str, count: u64 },
    /// Bytes left over after the value.
    TrailingBytes(usize),
    /// A text run names a font past the end of its frame's font table.
    InvalidFontId(u32),
    /// A text run's span leaves its frame's text arena or splits a UTF-8 sequence.
    InvalidTextSpan { start: u32, len: u32 },
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IpcError::Truncated => write!(f, "frame is truncated"),
            IpcError::BadMagic(b) => write!(f, "bad frame magic 0x{b:02x}"),
            IpcError::UnsupportedVersion(v) => write!(f, "unsupported wire version {v}"),
            IpcError::WrongKind { expected, found } => {
                write!(f, "wrong frame kind {found}, expected {expected}")
            }
            IpcError::InvalidTag { what, tag } => write!(f, "invalid {what} tag {tag}"),
            IpcError::InvalidBool(b) => write!(f, "invalid boolean byte {b}"),
            IpcError::InvalidUtf8 => write!(f, "string is not UTF-8"),
            IpcError::LengthOverflow { what, count } => {
                write!(f, "{what} count {count} exceeds the frame")
            }
            IpcError::TrailingBytes(n) => write!(f, "{n} bytes after the value"),
            IpcError::InvalidFontId(id) => write!(f, "text run font id {id} is not in the font table"),
            IpcError::InvalidTextSpan { start, len } => {
                write!(f, "text span {start}+{len} is not a whole UTF-8 slice of the text arena")
            }
        }
    }
}

impl std::error::Error for IpcError {}

/// Appends one command frame to `out`.
pub fn encode_command(cmd: &PageCommand, out: &mut Vec<u8>) {
    header(out, KIND_COMMAND);
    put_command(out, cmd);
}

/// Decodes exactly one command frame.
pub fn decode_command(bytes: &[u8]) -> Result<PageCommand, IpcError> {
    let mut budget = DecodeBudget::STANDALONE;
    decode_command_bounded(bytes, &mut budget)
}

pub fn decode_command_bounded(bytes: &[u8], budget: &mut DecodeBudget) -> Result<PageCommand, IpcError> {
    let mut r = Reader::open(bytes, KIND_COMMAND)?;
    r.budget = *budget;
    let cmd = get_command(&mut r)?;
    r.finish()?;
    *budget = r.budget;
    Ok(cmd)
}

/// Appends one event frame to `out`.
pub fn encode_event(evt: &PageEvent, out: &mut Vec<u8>) {
    header(out, KIND_EVENT);
    put_event(out, evt);
}

/// Decodes exactly one event frame.
pub fn decode_event(bytes: &[u8]) -> Result<PageEvent, IpcError> {
    let mut budget = DecodeBudget::STANDALONE;
    decode_event_bounded(bytes, &mut budget)
}

pub fn decode_event_bounded(bytes: &[u8], budget: &mut DecodeBudget) -> Result<PageEvent, IpcError> {
    let mut r = Reader::open(bytes, KIND_EVENT)?;
    r.budget = *budget;
    let evt = get_event(&mut r)?;
    r.finish()?;
    *budget = r.budget;
    Ok(evt)
}

// ---- writing ----

fn header(out: &mut Vec<u8>, kind: u8) {
    out.extend_from_slice(&[MAGIC, VERSION, kind]);
}

pub(crate) fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

pub(crate) fn put_bool(out: &mut Vec<u8>, v: bool) {
    out.push(v as u8);
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_f32(out: &mut Vec<u8>, v: f32) {
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}

/// A count. One frame cannot carry more than `u32::MAX` of anything: a larger string or list
/// would be a frame over 4 GiB, past what one domain arena holds.
pub(crate) fn put_len(out: &mut Vec<u8>, len: usize) {
    put_u32(out, u32::try_from(len).expect("a frame field holds at most u32::MAX items"));
}

pub(crate) fn put_str(out: &mut Vec<u8>, s: &str) {
    put_len(out, s.len());
    out.extend_from_slice(s.as_bytes());
}

pub(crate) fn put_point(out: &mut Vec<u8>, p: Point) {
    put_f32(out, p.x);
    put_f32(out, p.y);
}

pub(crate) fn put_size(out: &mut Vec<u8>, s: Size) {
    put_f32(out, s.width);
    put_f32(out, s.height);
}

pub(crate) fn put_rect(out: &mut Vec<u8>, r: Rect) {
    put_f32(out, r.x);
    put_f32(out, r.y);
    put_f32(out, r.width);
    put_f32(out, r.height);
}

pub(crate) fn put_edges(out: &mut Vec<u8>, e: EdgeSizes) {
    put_f32(out, e.top);
    put_f32(out, e.right);
    put_f32(out, e.bottom);
    put_f32(out, e.left);
}

pub(crate) fn put_radii(out: &mut Vec<u8>, r: BorderRadii) {
    put_f32(out, r.tl);
    put_f32(out, r.tr);
    put_f32(out, r.br);
    put_f32(out, r.bl);
}

pub(crate) fn put_color(out: &mut Vec<u8>, c: Color) {
    out.extend_from_slice(&[c.r, c.g, c.b, c.a]);
}

pub(crate) fn put_font(out: &mut Vec<u8>, f: &FontSpec) {
    put_len(out, f.families.len());
    for family in f.families.iter() {
        put_str(out, family);
    }
    put_f32(out, f.size_px);
    put_u16(out, f.weight);
    put_bool(out, f.italic);
    put_f32(out, f.letter_spacing);
    put_f32(out, f.word_spacing);
}

fn put_input(out: &mut Vec<u8>, input: &WebInputEvent) {
    match input {
        WebInputEvent::MouseMove { x, y } => {
            put_u8(out, 0);
            put_f32(out, *x);
            put_f32(out, *y);
        }
        WebInputEvent::MouseDown { x, y, button, clicks } => {
            put_u8(out, 1);
            put_f32(out, *x);
            put_f32(out, *y);
            put_u8(out, *button);
            put_u8(out, *clicks);
        }
        WebInputEvent::MouseUp { x, y, button } => {
            put_u8(out, 2);
            put_f32(out, *x);
            put_f32(out, *y);
            put_u8(out, *button);
        }
        WebInputEvent::Wheel { x, y, dx, dy } => {
            put_u8(out, 3);
            put_f32(out, *x);
            put_f32(out, *y);
            put_f32(out, *dx);
            put_f32(out, *dy);
        }
        WebInputEvent::KeyDown { key, code, shift, ctrl, alt, meta } => {
            put_u8(out, 4);
            put_key(out, key, code, [*shift, *ctrl, *alt, *meta]);
        }
        WebInputEvent::KeyUp { key, code, shift, ctrl, alt, meta } => {
            put_u8(out, 5);
            put_key(out, key, code, [*shift, *ctrl, *alt, *meta]);
        }
        WebInputEvent::TextInput { text } => {
            put_u8(out, 6);
            put_str(out, text);
        }
        WebInputEvent::MouseLeave => put_u8(out, 8),
        WebInputEvent::Copy => put_u8(out, 9),
        WebInputEvent::Cut => put_u8(out, 10),
        WebInputEvent::Paste { text, html, png } => {
            put_u8(out, 11);
            for s in [text, html] {
                put_bool(out, s.is_some());
                if let Some(s) = s { put_str(out, s); }
            }
            put_bool(out, png.is_some());
            if let Some(png) = png {
                put_len(out, png.len());
                out.extend_from_slice(png);
            }
        }
        WebInputEvent::CompositionStart => put_u8(out, 12),
        WebInputEvent::CompositionUpdate { text } => {
            put_u8(out, 13);
            put_str(out, text);
        }
        WebInputEvent::CompositionEnd { text } => {
            put_u8(out, 14);
            put_str(out, text);
        }
        WebInputEvent::Resize { width, height, dpi } => {
            put_u8(out, 7);
            put_f32(out, *width);
            put_f32(out, *height);
            put_f32(out, *dpi);
        }
    }
}

fn put_key(out: &mut Vec<u8>, key: &str, code: &str, modifiers: [bool; 4]) {
    put_str(out, key);
    put_str(out, code);
    for modifier in modifiers {
        put_bool(out, modifier);
    }
}

fn put_command(out: &mut Vec<u8>, cmd: &PageCommand) {
    match cmd {
        PageCommand::Navigate { url } => {
            put_u8(out, 0);
            put_str(out, url);
        }
        PageCommand::LoadHtml { base_url, html } => {
            put_u8(out, 1);
            put_str(out, base_url);
            put_str(out, html);
        }
        PageCommand::Reload => put_u8(out, 2),
        PageCommand::Back => put_u8(out, 3),
        PageCommand::Forward => put_u8(out, 4),
        PageCommand::Stop => put_u8(out, 5),
        PageCommand::Input(input) => {
            put_u8(out, 6);
            put_input(out, input);
        }
        PageCommand::EvalJs { id, source } => {
            put_u8(out, 7);
            put_u64(out, *id);
            put_str(out, source);
        }
        PageCommand::SetDarkMode(dark) => {
            put_u8(out, 8);
            put_bool(out, *dark);
        }
        PageCommand::SetMuted(muted) => {
            put_u8(out, 9);
            put_bool(out, *muted);
        }
        PageCommand::MediaPermissionDecision { request_id, audio, video } => {
            put_u8(out, 10);
            put_u64(out, *request_id);
            put_u8(out, permission_scope_tag(*audio));
            put_u8(out, permission_scope_tag(*video));
        }
        PageCommand::RevokeMediaCapture { camera, mic } => {
            put_u8(out, 11);
            put_bool(out, *camera);
            put_bool(out, *mic);
        }
        PageCommand::MediaDevicesChanged => put_u8(out, 12),
    }
}

fn permission_scope_tag(scope: PermissionScope) -> u8 {
    match scope {
        PermissionScope::Denied => 0,
        PermissionScope::AllowOnce => 1,
        PermissionScope::AllowOrigin => 2,
    }
}

fn get_permission_scope(r: &mut Reader) -> Result<PermissionScope, IpcError> {
    Ok(match r.u8()? {
        0 => PermissionScope::Denied,
        1 => PermissionScope::AllowOnce,
        2 => PermissionScope::AllowOrigin,
        tag => return Err(IpcError::InvalidTag { what: "PermissionScope", tag }),
    })
}

fn put_event(out: &mut Vec<u8>, evt: &PageEvent) {
    match evt {
        PageEvent::TitleChanged(title) => {
            put_u8(out, 0);
            put_str(out, title);
        }
        PageEvent::UrlChanged(url) => {
            put_u8(out, 1);
            put_str(out, url);
        }
        PageEvent::LoadingChanged(loading) => {
            put_u8(out, 2);
            put_bool(out, *loading);
        }
        PageEvent::CursorChanged(cursor) => {
            put_u8(out, 3);
            put_u8(
                out,
                match cursor {
                    CursorKind::Default => 0,
                    CursorKind::Pointer => 1,
                    CursorKind::Text => 2,
                    CursorKind::NotAllowed => 3,
                    CursorKind::Move => 4,
                    CursorKind::Crosshair => 5,
                },
            );
        }
        PageEvent::Console { level, message } => {
            put_u8(out, 4);
            put_u8(out, *level);
            put_str(out, message);
        }
        PageEvent::EvalResult { id, ok, value } => {
            put_u8(out, 5);
            put_u64(out, *id);
            put_bool(out, *ok);
            put_str(out, value);
        }
        PageEvent::Frame(list) => {
            put_u8(out, 6);
            put_display_list(out, list);
        }
        PageEvent::Crashed(reason) => {
            put_u8(out, 7);
            put_str(out, reason);
        }
        PageEvent::Web3dBlocked { origin, api } | PageEvent::Web3dActive { origin, api } => {
            put_u8(out, if matches!(evt, PageEvent::Web3dBlocked { .. }) { 8 } else { 9 });
            put_str(out, origin);
            put_u8(out, match api { Web3dApi::WebGl1 => 0, Web3dApi::WebGl2 => 1, Web3dApi::WebGpu => 2 });
        }
    }
}

// ---- reading ----

/// Remaining collection headers and decoded vector bytes in the enclosing
/// message. Standalone domain frames have no enclosing allocation budget.
#[derive(Clone, Copy)]
pub struct DecodeBudget {
    pub collections: usize,
    pub allocation_bytes: usize,
}

impl DecodeBudget {
    const STANDALONE: Self = Self { collections: usize::MAX, allocation_bytes: usize::MAX };
}

pub(crate) struct Reader<'a> {
    budget: DecodeBudget,
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn open(bytes: &'a [u8], kind: u8) -> Result<Self, IpcError> {
        let mut r = Reader { bytes, at: 0, budget: DecodeBudget::STANDALONE };
        let magic = r.u8()?;
        if magic != MAGIC {
            return Err(IpcError::BadMagic(magic));
        }
        let version = r.u8()?;
        if version != VERSION {
            return Err(IpcError::UnsupportedVersion(version));
        }
        let found = r.u8()?;
        if found != kind {
            return Err(IpcError::WrongKind { expected: kind, found });
        }
        Ok(r)
    }

    fn finish(&self) -> Result<(), IpcError> {
        match self.bytes.len() - self.at {
            0 => Ok(()),
            left => Err(IpcError::TrailingBytes(left)),
        }
    }

    fn left(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], IpcError> {
        if n > self.left() {
            return Err(IpcError::Truncated);
        }
        let slice = &self.bytes[self.at..self.at + n];
        self.at += n;
        Ok(slice)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], IpcError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, IpcError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn bool(&mut self) -> Result<bool, IpcError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(IpcError::InvalidBool(other)),
        }
    }

    fn u16(&mut self) -> Result<u16, IpcError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, IpcError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, IpcError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(crate) fn f32(&mut self) -> Result<f32, IpcError> {
        Ok(f32::from_bits(self.u32()?))
    }

    /// A count of items that each take at least `min_item_bytes` on the wire. A count the rest of
    /// the frame cannot hold is refused here, before the caller reserves room for it.
    fn count(&mut self, what: &'static str, min_item_bytes: usize) -> Result<usize, IpcError> {
        self.budget.collections = self.budget.collections.checked_sub(1)
            .ok_or(IpcError::LengthOverflow { what: "collections", count: 1 })?;
        let count = self.u32()? as usize;
        if count.saturating_mul(min_item_bytes) > self.left() {
            return Err(IpcError::LengthOverflow { what, count: count as u64 });
        }
        Ok(count)
    }

    pub(crate) fn list_header<T>(&mut self, what: &'static str, min_item_bytes: usize) -> Result<(usize, Vec<T>), IpcError> {
        let count = self.count(what, min_item_bytes)?;
        let bytes = count.saturating_mul(std::mem::size_of::<T>());
        self.budget.allocation_bytes = self.budget.allocation_bytes.checked_sub(bytes)
            .ok_or(IpcError::LengthOverflow { what, count: count as u64 })?;
        Ok((count, Vec::with_capacity(count.min(4096))))
    }

    pub(crate) fn point(&mut self) -> Result<Point, IpcError> {
        Ok(Point { x: self.f32()?, y: self.f32()? })
    }

    pub(crate) fn size(&mut self) -> Result<Size, IpcError> {
        Ok(Size { width: self.f32()?, height: self.f32()? })
    }

    pub(crate) fn rect(&mut self) -> Result<Rect, IpcError> {
        Ok(Rect { x: self.f32()?, y: self.f32()?, width: self.f32()?, height: self.f32()? })
    }

    pub(crate) fn edges(&mut self) -> Result<EdgeSizes, IpcError> {
        Ok(EdgeSizes { top: self.f32()?, right: self.f32()?, bottom: self.f32()?, left: self.f32()? })
    }

    pub(crate) fn radii(&mut self) -> Result<BorderRadii, IpcError> {
        Ok(BorderRadii { tl: self.f32()?, tr: self.f32()?, br: self.f32()?, bl: self.f32()? })
    }

    pub(crate) fn color(&mut self) -> Result<Color, IpcError> {
        let [r, g, b, a] = self.array()?;
        Ok(Color { r, g, b, a })
    }

    pub(crate) fn font(&mut self) -> Result<FontSpec, IpcError> {
        // A family is at least its 4-byte length.
        let (count, mut families) = self.list_header::<std::sync::Arc<str>>("font families", 4)?;
        for _ in 0..count {
            families.push(self.string()?.into());
        }
        Ok(FontSpec { families: families.into(), size_px: self.f32()?, weight: self.u16()?, italic: self.bool()?, letter_spacing: self.f32()?, word_spacing: self.f32()? })
    }

    fn bytes(&mut self) -> Result<Vec<u8>, IpcError> {
        let len = self.count("bytes", 1)?;
        Ok(self.take(len)?.to_vec())
    }

    pub(crate) fn string(&mut self) -> Result<String, IpcError> {
        let len = self.count("string", 1)?;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| IpcError::InvalidUtf8)
    }
}

fn get_key(r: &mut Reader) -> Result<(String, String, [bool; 4]), IpcError> {
    Ok((r.string()?, r.string()?, [r.bool()?, r.bool()?, r.bool()?, r.bool()?]))
}

fn get_input(r: &mut Reader) -> Result<WebInputEvent, IpcError> {
    Ok(match r.u8()? {
        0 => WebInputEvent::MouseMove { x: r.f32()?, y: r.f32()? },
        1 => WebInputEvent::MouseDown { x: r.f32()?, y: r.f32()?, button: r.u8()?, clicks: r.u8()? },
        2 => WebInputEvent::MouseUp { x: r.f32()?, y: r.f32()?, button: r.u8()? },
        3 => WebInputEvent::Wheel { x: r.f32()?, y: r.f32()?, dx: r.f32()?, dy: r.f32()? },
        4 => {
            let (key, code, [shift, ctrl, alt, meta]) = get_key(r)?;
            WebInputEvent::KeyDown { key, code, shift, ctrl, alt, meta }
        }
        5 => {
            let (key, code, [shift, ctrl, alt, meta]) = get_key(r)?;
            WebInputEvent::KeyUp { key, code, shift, ctrl, alt, meta }
        }
        6 => WebInputEvent::TextInput { text: r.string()? },
        7 => WebInputEvent::Resize { width: r.f32()?, height: r.f32()?, dpi: r.f32()? },
        8 => WebInputEvent::MouseLeave,
        9 => WebInputEvent::Copy,
        10 => WebInputEvent::Cut,
        11 => {
            let text = if r.bool()? { Some(r.string()?) } else { None };
            let html = if r.bool()? { Some(r.string()?) } else { None };
            let png = if r.bool()? { Some(r.bytes()?) } else { None };
            WebInputEvent::Paste { text, html, png }
        }
        12 => WebInputEvent::CompositionStart,
        13 => WebInputEvent::CompositionUpdate { text: r.string()? },
        14 => WebInputEvent::CompositionEnd { text: r.string()? },
        tag => return Err(IpcError::InvalidTag { what: "WebInputEvent", tag }),
    })
}

fn get_command(r: &mut Reader) -> Result<PageCommand, IpcError> {
    Ok(match r.u8()? {
        0 => PageCommand::Navigate { url: r.string()? },
        1 => PageCommand::LoadHtml { base_url: r.string()?, html: r.string()? },
        2 => PageCommand::Reload,
        3 => PageCommand::Back,
        4 => PageCommand::Forward,
        5 => PageCommand::Stop,
        6 => PageCommand::Input(get_input(r)?),
        7 => PageCommand::EvalJs { id: r.u64()?, source: r.string()? },
        8 => PageCommand::SetDarkMode(r.bool()?),
        9 => PageCommand::SetMuted(r.bool()?),
        10 => PageCommand::MediaPermissionDecision {
            request_id: r.u64()?,
            audio: get_permission_scope(r)?,
            video: get_permission_scope(r)?,
        },
        11 => PageCommand::RevokeMediaCapture { camera: r.bool()?, mic: r.bool()? },
        12 => PageCommand::MediaDevicesChanged,
        tag => return Err(IpcError::InvalidTag { what: "PageCommand", tag }),
    })
}

fn get_event(r: &mut Reader) -> Result<PageEvent, IpcError> {
    Ok(match r.u8()? {
        0 => PageEvent::TitleChanged(r.string()?),
        1 => PageEvent::UrlChanged(r.string()?),
        2 => PageEvent::LoadingChanged(r.bool()?),
        3 => PageEvent::CursorChanged(match r.u8()? {
            0 => CursorKind::Default,
            1 => CursorKind::Pointer,
            2 => CursorKind::Text,
            3 => CursorKind::NotAllowed,
            4 => CursorKind::Move,
            5 => CursorKind::Crosshair,
            tag => return Err(IpcError::InvalidTag { what: "CursorKind", tag }),
        }),
        4 => PageEvent::Console { level: r.u8()?, message: r.string()? },
        5 => PageEvent::EvalResult { id: r.u64()?, ok: r.bool()?, value: r.string()? },
        6 => PageEvent::Frame(get_display_list(r)?),
        7 => PageEvent::Crashed(r.string()?),
        tag @ (8 | 9) => {
            let origin = r.string()?;
            let api = match r.u8()? {
                0 => Web3dApi::WebGl1,
                1 => Web3dApi::WebGl2,
                2 => Web3dApi::WebGpu,
                tag => return Err(IpcError::InvalidTag { what: "Web3dApi", tag }),
            };
            if tag == 8 { PageEvent::Web3dBlocked { origin, api } } else { PageEvent::Web3dActive { origin, api } }
        }
        tag => return Err(IpcError::InvalidTag { what: "PageEvent", tag }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BackdropFilterData, ClipShape, DecorationStyle, DisplayItem, DisplayList, FillGradientData, FilterOp,
        FontTableId, GradientFill, GradientKind, GradientStop, PushFilterData, TextDecoration, TextSpan,
    };

    #[test]
    fn hostile_counts_reserve_bounded() {
        fn check<T>(what: &'static str, min_bytes: usize) {
            let count = 4097;
            let mut field = Vec::new();
            put_len(&mut field, count);
            field.resize(4 + count * min_bytes, 0);
            let mut reader = Reader { bytes: &field, at: 0, budget: DecodeBudget::STANDALONE };
            let (declared, items) = reader.list_header::<T>(what, min_bytes).unwrap();
            assert_eq!(declared, count, "{what} retains its full length");
            assert!(items.capacity() <= 4096, "{what} initial reservation");
        }
        check::<DisplayItem>("display items", 1);
        check::<FilterOp>("filter ops", 5);
        check::<String>("font families", 4);
        check::<FontSpec>("fonts", 19);

        let mut list = DisplayList::default();
        list.items.resize(4097, DisplayItem::PopClip);
        let event = PageEvent::Frame(list);
        let mut bytes = Vec::new();
        encode_event(&event, &mut bytes);
        assert_eq!(decode_event(&bytes), Ok(event), "valid items beyond the reservation decode");
    }

    #[test]
    fn round_trip_gradient_clip_filter_and_decoration_frame() {
        let rect = Rect::new(1.0, 3.0, 18.0, 12.0);
        let center = Point::new(2.0, 4.0);
        let size = Size::new(5.0, 7.0);
        let radii = BorderRadii::all(2.5);
        let mut list = DisplayList::default();
        for kind in [GradientKind::Linear { angle_deg: 35.0 }, GradientKind::Radial { center, radii: size },
            GradientKind::Conic { center, from_deg: -25.0 }] {
            list.items.push(DisplayItem::from(FillGradientData {
                rect, radii, tile: Rect::new(-1.0, 2.0, 3.0, 4.0), pitch: size,
                fill: GradientFill { kind, stops: vec![GradientStop { offset: 0.25, color: Color::WHITE }], repeating: true },
            }));
        }
        for shape in [ClipShape::Ellipse { center, radii: size },
            ClipShape::Polygon { points: vec![center, Point::new(1.0, 0.0), Point::new(3.0, 0.0)], even_odd: true }] {
            list.items.extend([DisplayItem::push_clip_shape(shape), DisplayItem::PopClip]);
        }
        let ops = vec![FilterOp::Blur(1.5), FilterOp::ColorMatrix(std::array::from_fn(|i| i as f32 * 0.25)),
            FilterOp::DropShadow { offset: center, blur: 3.0, color: Color::BLACK }];
        let run = list.text_run(center, 8.0, "a", &FontSpec::default(), Color::WHITE, TextDecoration { underline: true,
            overline: true, line_through: true, color: Color::BLACK, style: DecorationStyle::Wavy, thickness: Some(1.25),
            underline_offset: Some(-2.0) });
        list.items.extend([
            DisplayItem::from(PushFilterData { bounds: rect, ops: ops.clone() }),
            run,
            DisplayItem::PopFilter,
            DisplayItem::from(BackdropFilterData { rect, radii, ops }),
        ]);
        let event = PageEvent::Frame(list);
        let mut bytes = Vec::new();
        encode_event(&event, &mut bytes);
        assert_eq!(bytes[1], VERSION);
        assert_eq!(decode_event(&bytes), Ok(event));
    }

    #[test]
    fn font_spec_round_trips_v5() {
        assert_eq!(VERSION, 10, "wire version 10 adds the viewport's scrollbars");
        let font = FontSpec { families: FontSpec::families_from_strs(&["Serif One", "serif"]), size_px: 13.5, weight: 650, italic: true,
            letter_spacing: -0.75, word_spacing: 4.25 };
        let mut bytes = Vec::new();
        put_font(&mut bytes, &font);
        assert_eq!(Reader { bytes: &bytes, at: 0, budget: DecodeBudget::STANDALONE }.font(), Ok(font.clone()));
        assert_eq!(Reader { bytes: &bytes[..bytes.len() - 1], at: 0, budget: DecodeBudget::STANDALONE }.font(), Err(IpcError::Truncated), "a v4 font is two fields short");
        let mut list = DisplayList::default();
        list.push_text_run(Point::ZERO, 0.0, "a b", &font, Color::BLACK, TextDecoration::default());
        list.push(DisplayItem::DrawVideo { rect: Rect::new(10.0, 20.0, 640.0, 360.0), video: crate::VideoHandle(99) });
        let event = PageEvent::Frame(list);
        let mut frame = Vec::new();
        encode_event(&event, &mut frame);
        assert_eq!(decode_event(&frame), Ok(event));
    }

    #[test]
    fn mask_ops_round_trip_v5() {
        use crate::{BlendMode, FormControlData, FormControlKind};
        let rect = Rect::new(1.0, 2.0, 3.0, 4.0);
        let control = |face, accent| DisplayItem::from(FormControlData { rect, kind: FormControlKind::Checkbox { checked: true }, font_size: 13.0,
            disabled: false, face, accent, ink: Color::rgba(4, 5, 6, 7) });
        let mut items = vec![DisplayItem::PushMask { bounds: rect }, DisplayItem::MaskSource { luminance: true },
            DisplayItem::MaskSource { luminance: false }, DisplayItem::PopMask, control(false, Some(Color::rgb(1, 2, 3))), control(true, None)];
        for blend in BlendMode::ALL {
            items.extend([DisplayItem::PushGroup { blend, isolate: blend != BlendMode::Hue }, DisplayItem::PopGroup]);
        }
        let event = PageEvent::Frame(DisplayList { items, ..Default::default() });
        let mut frame = Vec::new();
        encode_event(&event, &mut frame);
        assert_eq!(decode_event(&frame), Ok(event));
        // The last group is `luminosity`, mode 15: one past it is no blend mode.
        let last = frame.windows(2).rposition(|pair| pair == [26, 15]).expect("the last PushGroup");
        frame[last + 1] = 16;
        assert_eq!(decode_event(&frame), Err(IpcError::InvalidTag { what: "BlendMode", tag: 16 }));
    }

    #[test]
    fn domain_ipc_roundtrip_preserves_display_list_arena_and_rejects_out_of_bounds_or_non_utf8_spans() {
        let serif = FontSpec { families: FontSpec::families_from_strs(&["Serif One", "serif"]), size_px: 13.5, weight: 650,
            italic: true, letter_spacing: -0.75, word_spacing: 4.25 };
        let mono = FontSpec { families: FontSpec::families_from_strs(&["Mono"]), ..FontSpec::default() };
        let underline = TextDecoration { underline: true, color: Color::BLACK, ..TextDecoration::default() };
        let words = ["héllo", "日本語", "🦀 crab", "plain"];
        // Returns the list and the bytes its runs would take if each carried its string and font.
        let build = |runs: usize| {
            let mut list = DisplayList::new(Size::new(800.0, 600.0), Size::new(800.0, 4000.0), Color::WHITE);
            let mut duplicated = 0;
            for i in 0..runs {
                let (text, font) = (words[i % words.len()], if i % 3 == 0 { &mono } else { &serif });
                let mut font_bytes = Vec::new();
                put_font(&mut font_bytes, font);
                duplicated += 4 + text.len() + font_bytes.len();
                let decoration = if i % 5 == 0 { underline } else { TextDecoration::default() };
                list.push_text_run(Point::new(4.0, i as f32 * 18.0), 400.0, text, font, Color::rgb(1, 2, 3), decoration);
            }
            (list, duplicated)
        };
        let frame_of = |list: &DisplayList| {
            let mut bytes = Vec::new();
            encode_event(&PageEvent::Frame(list.clone()), &mut bytes);
            bytes
        };
        let (page, duplicated) = build(240);
        let frame = frame_of(&page);
        let Ok(PageEvent::Frame(decoded)) = decode_event(&frame) else { panic!("a valid frame decodes") };
        assert_eq!(decoded, page, "items, fonts and arena survive exactly");
        assert_eq!(decoded.fonts.len(), 2);
        assert!(decoded.text_runs().map(|run| run.text).eq((0..240).map(|i| words[i % words.len()])));
        assert!(frame.len() < duplicated, "{} B frame vs {duplicated} B of per-run strings and fonts", frame.len());

        // Spans and font ids the tables cannot back are refused, not clamped.
        let (list, _) = build(8);
        let frame = frame_of(&list);
        let with_run = |span: TextSpan, font: u32| {
            let mut list = list.clone();
            let DisplayItem::TextRun { span: s, font_id, .. } = &mut list.items[0] else { unreachable!() };
            (*s, *font_id) = (span, FontTableId(font));
            decode_event(&frame_of(&list))
        };
        let arena = list.text_arena.len() as u32;
        assert_eq!(with_run(TextSpan { start: 0, len: 1 }, 2), Err(IpcError::InvalidFontId(2)));
        assert_eq!(with_run(TextSpan { start: 0, len: 1 }, u32::MAX), Err(IpcError::InvalidFontId(u32::MAX)));
        let empty_fonts = {
            let mut list = DisplayList::default();
            list.text_arena.push_str("hi");
            list.items.push(DisplayItem::TextRun {
                pos: Point::ZERO, max_width: 0.0, span: TextSpan { start: 0, len: 2 },
                font_id: FontTableId(0), color: Color::BLACK, decoration: None,
            });
            decode_event(&frame_of(&list))
        };
        assert_eq!(empty_fonts, Err(IpcError::InvalidFontId(0)));
        // `é` takes bytes 1..3 of the arena, so 2 splits it.
        for (start, len) in [(u32::MAX, 1), (1, u32::MAX), (arena, 1), (arena + 1, 0), (0, arena + 1), (2, 1), (0, 2), (2, 0)] {
            assert_eq!(with_run(TextSpan { start, len }, 0), Err(IpcError::InvalidTextSpan { start, len }));
        }
        assert!(with_run(TextSpan { start: arena, len: 0 }, 1).is_ok(), "an empty span at the end is valid");

        let mask_frame = frame_of(&DisplayList {
            items: vec![DisplayItem::from(crate::SvgMaskData {
                bounds: Rect::ZERO, bbox: Rect::ZERO, svg: crate::SvgHandle(1), mask_id: "m".into(), luminance: None,
            })],
            ..Default::default()
        });
        let mut bad_mask = mask_frame;
        let last = bad_mask.len() - 1;
        bad_mask[last] = 3;
        assert_eq!(decode_event(&bad_mask), Err(IpcError::InvalidTag { what: "MaskLuminance", tag: 3 }));

        // A frame cut anywhere (inside the font table, the arena or an item) is an error, never a panic.
        for cut in 0..frame.len() {
            assert!(decode_event(&frame[..cut]).is_err(), "cut at {cut}");
        }
        let at = frame.windows(list.text_arena.len()).position(|w| w == list.text_arena.as_bytes()).unwrap();
        let mut bad = frame.clone();
        bad[at - 4..at].copy_from_slice(&(arena + 1).to_le_bytes());
        assert!(decode_event(&bad).is_err(), "an arena longer than declared runs into the items");
        bad[at - 4..at].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode_event(&bad), Err(IpcError::LengthOverflow { what: "string", count: u32::MAX as u64 }));
        let mut bad = frame.clone();
        bad[at + 1] = 0xFF;
        assert_eq!(decode_event(&bad), Err(IpcError::InvalidUtf8), "a non-UTF-8 arena is refused");
        let mut bad = frame.clone();
        // The font count follows the 3-byte header, the event tag, 20 bytes of geometry and
        // 18 of scrollbars without colors.
        bad[42..46].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode_event(&bad), Err(IpcError::LengthOverflow { what: "fonts", count: u32::MAX as u64 }));
    }
    #[test]
    fn compositor_metadata_roundtrips_and_rejects_bad_slots_and_curves() {
        use crate::display_list::*;
        let mut list = DisplayList::default();
        list.items.push(DisplayItem::PushOpacity(0.5));
        list.items.push(DisplayItem::PopOpacity);
        list.layer_slots.push(CompositorLayerSlot { node: 17, item: 0, property: CompositorLayerProp::Opacity });
        let easing = [0., 0., 1., 1.];
        let key = |offset| CompositorKeyframe { offset, easing, value: CompositorValue::Opacity(offset) };
        list.compositor_anims.push(CompositorAnimTrack {
            id: 1, node: 17, elapsed_ms: -12., duration_ms: 500., iterations: None, reverse: false, alternate: true,
            playback_rate: 1., easing, keyframes: vec![key(0.), key(1.)],
            timeline: TimelineBinding::ViewTimeline { scroller_node: 0, horizontal: false, start_px: -35., end_px: 200. },
        });
        let round_trip = |list: &DisplayList| {
            let mut bytes = Vec::new();
            encode_display_list(list, &mut bytes);
            decode_display_list(&bytes)
        };
        assert_eq!(round_trip(&list), Ok(list.clone()));
        list.scrollbars = crate::Scrollbars { tracks: [crate::ScrollTrack::Never, crate::ScrollTrack::Always], thickness: 6.,
            colors: Some([Color::WHITE, Color::TRANSPARENT]), left: true, gutters: Size::new(6., 0.), reversed: [true, false] };
        assert_eq!(round_trip(&list), Ok(list.clone()));
        for bad in [f32::NAN, f32::INFINITY, -1.] {
            let mut list = list.clone();
            list.scrollbars.thickness = bad;
            assert!(round_trip(&list).is_err(), "a bar {bad} px broad");
        }
        list.layer_slots[0].item = 2;
        assert!(round_trip(&list).is_err());
        list.layer_slots[0].item = 0;
        list.compositor_anims[0].easing[0] = f32::NAN;
        assert!(round_trip(&list).is_err());
    }
}
