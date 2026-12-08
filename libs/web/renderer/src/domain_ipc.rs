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
//! A bad frame is an `Err(IpcError)`, never a panic and never a large allocation: a list reserves
//! at most 4096 elements up front and grows as its items decode.
//!
//! Cost: one pass over the value in each direction.

use crate::ipc_items::{get_display_list, put_display_list};
use crate::wt::{BorderRadii, Color, CursorKind, EdgeSizes, FontSpec, PageCommand, PageEvent, PermissionScope, Point, Rect, Size, Web3dApi, WebInputEvent};
use std::fmt;

/// First byte of every frame.
pub const MAGIC: u8 = 0xD7;
/// Wire version. A change to the frozen `makepad-web-types` contract bumps it.
pub const VERSION: u8 = 6;

const KIND_COMMAND: u8 = 0;
const KIND_EVENT: u8 = 1;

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
    let mut r = Reader::open(bytes, KIND_COMMAND)?;
    let cmd = get_command(&mut r)?;
    r.finish()?;
    Ok(cmd)
}

/// Appends one event frame to `out`.
pub fn encode_event(evt: &PageEvent, out: &mut Vec<u8>) {
    header(out, KIND_EVENT);
    put_event(out, evt);
}

/// Decodes exactly one event frame.
pub fn decode_event(bytes: &[u8]) -> Result<PageEvent, IpcError> {
    let mut r = Reader::open(bytes, KIND_EVENT)?;
    let evt = get_event(&mut r)?;
    r.finish()?;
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

fn put_u32(out: &mut Vec<u8>, v: u32) {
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
    for family in &f.families {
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

pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn open(bytes: &'a [u8], kind: u8) -> Result<Self, IpcError> {
        let mut r = Reader { bytes, at: 0 };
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

    fn u32(&mut self) -> Result<u32, IpcError> {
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
        let count = self.u32()? as usize;
        if count.saturating_mul(min_item_bytes) > self.left() {
            return Err(IpcError::LengthOverflow { what, count: count as u64 });
        }
        Ok(count)
    }

    pub(crate) fn list_header<T>(&mut self, what: &'static str, min_item_bytes: usize) -> Result<(usize, Vec<T>), IpcError> {
        let count = self.count(what, min_item_bytes)?;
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
        let (count, mut families) = self.list_header("font families", 4)?;
        for _ in 0..count {
            families.push(self.string()?);
        }
        Ok(FontSpec { families, size_px: self.f32()?, weight: self.u16()?, italic: self.bool()?, letter_spacing: self.f32()?, word_spacing: self.f32()? })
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
    use crate::wt::{ClipShape, DecorationStyle, DisplayItem, DisplayList, FilterOp, GradientFill, GradientKind, GradientStop, TextDecoration};

    #[test]
    fn hostile_counts_reserve_bounded() {
        fn check<T>(what: &'static str, min_bytes: usize) {
            let count = 4097;
            let mut field = Vec::new();
            put_len(&mut field, count);
            field.resize(4 + count * min_bytes, 0);
            let mut reader = Reader { bytes: &field, at: 0 };
            let (declared, items) = reader.list_header::<T>(what, min_bytes).unwrap();
            assert_eq!(declared, count, "{what} retains its full length");
            assert!(items.capacity() <= 4096, "{what} initial reservation");
        }
        check::<DisplayItem>("display items", 1);
        check::<FilterOp>("filter ops", 5);
        check::<String>("font families", 4);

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
            list.items.push(DisplayItem::FillGradient {
                rect, radii, tile: Rect::new(-1.0, 2.0, 3.0, 4.0), pitch: size,
                fill: GradientFill { kind, stops: vec![GradientStop { offset: 0.25, color: Color::WHITE }], repeating: true },
            });
        }
        for shape in [ClipShape::Ellipse { center, radii: size },
            ClipShape::Polygon { points: vec![center, Point::new(1.0, 0.0), Point::new(3.0, 0.0)], even_odd: true }] {
            list.items.extend([DisplayItem::PushClipShape(shape), DisplayItem::PopClip]);
        }
        let ops = vec![FilterOp::Blur(1.5), FilterOp::ColorMatrix(std::array::from_fn(|i| i as f32 * 0.25)),
            FilterOp::DropShadow { offset: center, blur: 3.0, color: Color::BLACK }];
        list.items.extend([
            DisplayItem::PushFilter { bounds: rect, ops: ops.clone() },
            DisplayItem::TextRun {
                pos: center, max_width: 8.0, text: "a".into(), font: FontSpec::default(), color: Color::WHITE,
                decoration: TextDecoration { underline: true, overline: true, line_through: true, color: Color::BLACK,
                    style: DecorationStyle::Wavy, thickness: Some(1.25), underline_offset: Some(-2.0) },
            },
            DisplayItem::PopFilter,
            DisplayItem::BackdropFilter { rect, radii, ops },
        ]);
        let event = PageEvent::Frame(list);
        let mut bytes = Vec::new();
        encode_event(&event, &mut bytes);
        assert_eq!(bytes[1], VERSION);
        assert_eq!(decode_event(&bytes), Ok(event));
    }

    #[test]
    fn font_spec_round_trips_v5() {
        assert_eq!(VERSION, 6, "wire version 6 adds DisplayItem::DrawVideo (tag 28)");
        let font = FontSpec { families: vec!["Serif One".into(), "serif".into()], size_px: 13.5, weight: 650, italic: true,
            letter_spacing: -0.75, word_spacing: 4.25 };
        let mut bytes = Vec::new();
        put_font(&mut bytes, &font);
        assert_eq!(Reader { bytes: &bytes, at: 0 }.font(), Ok(font.clone()));
        assert_eq!(Reader { bytes: &bytes[..bytes.len() - 1], at: 0 }.font(), Err(IpcError::Truncated), "a v4 font is two fields short");
        let event = PageEvent::Frame(DisplayList { items: vec![
            DisplayItem::TextRun { pos: Point::ZERO, max_width: 0.0, text: "a b".into(), font, color: Color::BLACK, decoration: Default::default() },
            DisplayItem::DrawVideo { rect: Rect::new(10.0, 20.0, 640.0, 360.0), video: crate::wt::VideoHandle(99) },
        ], ..Default::default() });
        let mut frame = Vec::new();
        encode_event(&event, &mut frame);
        assert_eq!(decode_event(&frame), Ok(event));
    }

    #[test]
    fn mask_ops_round_trip_v5() {
        use crate::wt::{BlendMode, FormControlKind};
        let rect = Rect::new(1.0, 2.0, 3.0, 4.0);
        let control = |face, accent| DisplayItem::FormControl { rect, kind: FormControlKind::Checkbox { checked: true }, font_size: 13.0,
            disabled: false, face, accent, ink: Color::rgba(4, 5, 6, 7) };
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
}
