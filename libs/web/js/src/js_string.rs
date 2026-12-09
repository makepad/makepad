//! `JsString`: 24 bytes per arena slot. A string of up to `INLINE_STR_MAX`
//! UTF-8 bytes lives inside the slot (no `Rc` allocation); a longer one is
//! a flat `Rc<str>` or a lazy rope whose node lives in `GcHeap::ropes`.
//! Strictly iterative rope flattening, permanent string caches,
//! stack-buffered integer formatting, and zero-alloc UTF-8 string search
//! helpers (`Slice 5`, DOD-10B).

use crate::gc::{GcHeap, ROPE_NODE_BYTES, STRING_BYTES};
use crate::paged_arena::PagedArena;
use crate::value::StrId;
use crate::vm::Vm;
use std::cell::OnceCell;
use std::rc::Rc;

pub const ROPE_MIN_BYTES: usize = 32;

/// The longest string, in UTF-8 bytes, stored inside its slot: what fits
/// beside the tag and the two lengths in the slot of a flat string.
#[cfg(target_pointer_width = "64")]
pub(crate) const INLINE_STR_MAX: usize = 21;
#[cfg(not(target_pointer_width = "64"))]
pub(crate) const INLINE_STR_MAX: usize = 13;

/// The two halves of a rope string and, once read as `&str`, its text.
/// One per live `JsString::Rope`, in `GcHeap::ropes`; a sweep that finds
/// `flat` set turns the string flat and frees the node.
#[derive(Clone)]
pub(crate) struct RopeNode {
    pub(crate) left: StrId,
    pub(crate) right: StrId,
    pub(crate) flat: OnceCell<Rc<str>>,
}

/// A heap string. Its UTF-16 length is cached; it is ASCII exactly when
/// its UTF-8 and UTF-16 lengths agree, since every non-ASCII character
/// (U+FFFD standing in for a lone surrogate included) takes more UTF-8
/// bytes than UTF-16 code units. Both lengths fit a `u32` (see `len_u32`).
#[derive(Clone)]
pub(crate) enum JsString {
    /// UTF-8 text of `0..=INLINE_STR_MAX` bytes, in the slot itself.
    Inline { byte_len: u8, utf16_len: u8, bytes: [u8; INLINE_STR_MAX] },
    Flat { utf16_len: u32, text: Rc<str> },
    Rope { byte_len: u32, utf16_len: u32, rope_idx: u32 },
}

// 24 bytes on a 64-bit target (an `Rc<str>` is two words); 16 on a 32-bit one.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<JsString>() == 24 && std::mem::size_of::<Option<JsString>>() == 24);
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(std::mem::size_of::<JsString>() <= 16 && std::mem::size_of::<Option<JsString>>() <= 16);

/// A heap string's byte length as its `u32` field. Script strings stop at
/// `MAX_STRING_BYTES`; a host string of 4 GiB or more panics here rather
/// than get a truncated `length` (its UTF-16 length is never longer).
#[inline]
pub(crate) fn len_u32(byte_len: usize) -> u32 {
    u32::try_from(byte_len).expect("a JS string is shorter than 4 GiB")
}

/// The text of an inline string. Its bytes were copied from a `&str`, so
/// they are UTF-8; the check is over at most `INLINE_STR_MAX` bytes.
#[inline]
fn inline_str(bytes: &[u8; INLINE_STR_MAX], byte_len: u8) -> &str {
    std::str::from_utf8(&bytes[..byte_len as usize]).expect("inline UTF-8")
}

#[inline]
fn utf16_len_of(s: &str) -> u32 {
    let bytes = len_u32(s.len());
    if s.is_ascii() { bytes } else { len_u32(s.encode_utf16().count()) }
}

impl JsString {
    /// `s` in the slot, if it fits; `utf16_len` is its UTF-16 length.
    #[inline]
    pub(crate) fn inline(s: &str, utf16_len: u32) -> Option<Self> {
        if s.len() > INLINE_STR_MAX {
            return None;
        }
        let mut bytes = [0u8; INLINE_STR_MAX];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        Some(JsString::Inline { byte_len: s.len() as u8, utf16_len: utf16_len as u8, bytes })
    }

    /// `s` in the slot when it fits, else flat in a new `Rc<str>`.
    #[inline]
    pub(crate) fn from_str_meta(s: &str, utf16_len: u32) -> Self {
        Self::inline(s, utf16_len).unwrap_or_else(|| JsString::Flat { utf16_len, text: Rc::from(s) })
    }

    /// `rc`'s text in the slot when it fits (dropping `rc`), else flat
    /// sharing `rc`.
    #[inline]
    pub(crate) fn from_rc_meta(rc: Rc<str>, utf16_len: u32) -> Self {
        Self::inline(&rc, utf16_len).unwrap_or(JsString::Flat { utf16_len, text: rc })
    }

    #[inline]
    pub fn from_rc(rc: Rc<str>) -> Self {
        let utf16_len = utf16_len_of(&rc);
        Self::from_rc_meta(rc, utf16_len)
    }

    #[inline] pub fn byte_len(&self) -> usize {
        match self {
            JsString::Inline { byte_len, .. } => *byte_len as usize,
            JsString::Flat { text, .. } => text.len(),
            JsString::Rope { byte_len, .. } => *byte_len as usize,
        }
    }
    #[inline] pub fn utf16_len(&self) -> usize {
        match self {
            JsString::Inline { utf16_len, .. } => *utf16_len as usize,
            JsString::Flat { utf16_len, .. } | JsString::Rope { utf16_len, .. } => *utf16_len as usize,
        }
    }
    #[inline] pub fn is_empty(&self) -> bool { self.byte_len() == 0 }
    #[inline] pub fn is_ascii(&self) -> bool { self.byte_len() == self.utf16_len() }

    /// Heap bytes the string's text holds beyond its slot: none inline.
    #[inline]
    pub(crate) fn text_bytes(&self) -> usize {
        match self {
            JsString::Inline { .. } => 0,
            JsString::Flat { text, .. } => text.len(),
            JsString::Rope { .. } => ROPE_NODE_BYTES,
        }
    }

    /// The rope's halves while it is unflattened: once flat, the GC lets
    /// them go.
    #[inline]
    pub fn unflattened_rope(&self, ropes: &PagedArena<RopeNode>) -> Option<(StrId, StrId)> {
        let JsString::Rope { rope_idx, .. } = self else { return None };
        let node = ropes.get_live(*rope_idx);
        node.flat.get().is_none().then_some((node.left, node.right))
    }

    /// The text, flattening a rope into its node on first access.
    #[inline]
    pub fn as_str<'a>(&'a self, strings: &'a PagedArena<JsString>, ropes: &'a PagedArena<RopeNode>) -> &'a str {
        match self {
            JsString::Inline { byte_len, bytes, .. } => inline_str(bytes, *byte_len),
            JsString::Flat { text, .. } => text,
            JsString::Rope { byte_len, rope_idx, .. } => {
                let node = ropes.get_live(*rope_idx);
                match node.flat.get() {
                    Some(text) => text,
                    None => flatten_iterative(node, *byte_len as usize, strings, ropes),
                }
            }
        }
    }

    /// The same string, flat or inline: a rope must have been flattened
    /// already.
    pub(crate) fn flattened_clone(&self, ropes: &PagedArena<RopeNode>) -> JsString {
        match self {
            JsString::Inline { .. } | JsString::Flat { .. } => self.clone(),
            JsString::Rope { utf16_len, rope_idx, .. } => JsString::Flat {
                utf16_len: *utf16_len,
                text: ropes.get_live(*rope_idx).flat.get().expect("flattened rope").clone(),
            },
        }
    }
}

/// Strictly iterative DFS flatten using an explicit `Vec<StrId>` stack.
/// Never recurses, so 100k+ deep ropes never overflow the native stack.
#[cold]
#[inline(never)]
fn flatten_iterative<'a>(
    node: &'a RopeNode,
    byte_len: usize,
    strings: &PagedArena<JsString>,
    ropes: &PagedArena<RopeNode>,
) -> &'a Rc<str> {
    node.flat.get_or_init(|| {
        let mut buf = String::with_capacity(byte_len);
        let mut stack = Vec::with_capacity(32);
        stack.push(node.right);
        stack.push(node.left);
        while let Some(id) = stack.pop() {
            match strings.get(id.0).expect("live rope child") {
                JsString::Inline { byte_len, bytes, .. } => buf.push_str(inline_str(bytes, *byte_len)),
                JsString::Flat { text, .. } => buf.push_str(text),
                JsString::Rope { rope_idx, .. } => {
                    let child = ropes.get_live(*rope_idx);
                    match child.flat.get() {
                        Some(text) => buf.push_str(text),
                        None => {
                            stack.push(child.right);
                            stack.push(child.left);
                        }
                    }
                }
            }
        }
        Rc::<str>::from(buf)
    })
}

/// A string's text held apart from the heap, so the heap can be borrowed
/// mutably while it is read: inline up to `INLINE_STR_MAX` bytes, else a
/// shared `Rc<str>`. Making one never allocates.
#[derive(Clone)]
pub(crate) enum StrBuf {
    Inline(u8, [u8; INLINE_STR_MAX]),
    Shared(Rc<str>),
}

impl std::ops::Deref for StrBuf {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        match self {
            StrBuf::Inline(len, bytes) => inline_str(bytes, *len),
            StrBuf::Shared(text) => text,
        }
    }
}

impl GcHeap {
    fn insert_string(&mut self, s: JsString) -> StrId {
        self.note_alloc(STRING_BYTES + s.text_bytes());
        let idx = self.strings.insert(s);
        self.alloc_strings.set_grow(idx as usize);
        StrId(idx)
    }

    /// A string of `s`: inline when short, else flat sharing `s`. Panics
    /// when `s` is 4 GiB or longer (`len_u32`).
    pub fn alloc_string(&mut self, s: Rc<str>) -> StrId {
        self.insert_string(JsString::from_rc(s))
    }

    /// A string of `s`, allocating only when it does not fit inline.
    pub fn alloc_str(&mut self, s: &str) -> StrId {
        let utf16_len = utf16_len_of(s);
        self.insert_string(JsString::from_str_meta(s, utf16_len))
    }

    /// A string whose UTF-16 length the caller knows; `is_ascii` must
    /// agree with it (`s.len() == utf16_len`). Panics at 4 GiB (`len_u32`).
    pub(crate) fn alloc_string_meta(&mut self, s: Rc<str>, utf16_len: u32, is_ascii: bool) -> StrId {
        len_u32(s.len());
        debug_assert_eq!(is_ascii, s.len() == utf16_len as usize, "string metadata of {s:?}");
        self.insert_string(JsString::from_rc_meta(s, utf16_len))
    }

    /// `alloc_string_meta` of a borrowed `s`: no allocation when it fits inline.
    pub(crate) fn alloc_str_meta(&mut self, s: &str, utf16_len: u32, is_ascii: bool) -> StrId {
        len_u32(s.len());
        debug_assert_eq!(is_ascii, s.len() == utf16_len as usize, "string metadata of {s:?}");
        self.insert_string(JsString::from_str_meta(s, utf16_len))
    }

    pub(crate) fn alloc_rope(&mut self, left: StrId, right: StrId, byte_len: u32, utf16_len: u32, is_ascii: bool, charge: usize) -> StrId {
        debug_assert_eq!(is_ascii, byte_len == utf16_len, "rope metadata");
        self.has_ropes = true;
        self.note_alloc(charge);
        let rope_idx = self.ropes.insert(RopeNode { left, right, flat: std::cell::OnceCell::new() });
        self.insert_string(JsString::Rope { byte_len, utf16_len, rope_idx })
    }

    /// Allocates a string from UTF-16 code units: folds well-formed sequences
    /// into pure UTF-8 and stores lone-surrogate sequences in `ill_formed`.
    pub(crate) fn alloc_utf16(&mut self, units: &[u16]) -> StrId {
        let utf16_len = len_u32(units.len());
        if crate::wtf16::is_well_formed_utf16(units) {
            let s = String::from_utf16(units).expect("well-formed utf16");
            let is_ascii = s.is_ascii();
            return match s.len() <= INLINE_STR_MAX {
                true => self.alloc_str_meta(&s, utf16_len, is_ascii),
                false => self.alloc_string_meta(Rc::from(s), utf16_len, is_ascii),
            };
        }
        let lossy = String::from_utf16_lossy(units);
        let id = match lossy.len() <= INLINE_STR_MAX {
            true => self.alloc_str_meta(&lossy, utf16_len, false),
            false => self.alloc_string_meta(Rc::from(lossy), utf16_len, false),
        };
        self.note_alloc(units.len().saturating_mul(2));
        self.ill_formed.insert(id.0, Rc::from(units));
        id
    }

    #[inline]
    pub(crate) fn is_ill_formed(&self, id: StrId) -> bool {
        !self.ill_formed.is_empty() && self.ill_formed.contains_key(&id.0)
    }

    #[inline]
    pub(crate) fn js_str(&self, id: StrId) -> crate::wtf16::JsStr<'_> {
        if !self.ill_formed.is_empty() {
            if let Some(units) = self.ill_formed.get(&id.0) {
                return crate::wtf16::JsStr::Utf16(units);
            }
        }
        crate::wtf16::JsStr::Utf8(self.str(id))
    }

    /// A string's text. The first read of an unflattened rope flattens it:
    /// O(its length), once.
    #[inline]
    pub fn str(&self, id: StrId) -> &str {
        self.str_entry(id).as_str(&self.strings, &self.ropes)
    }

    /// A string's text as an owned `Rc<str>`: shared for a flat string or
    /// a flattened rope, a new allocation for an inline one.
    pub fn str_rc(&self, id: StrId) -> Rc<str> {
        match self.str_entry(id) {
            JsString::Flat { text, .. } => text.clone(),
            JsString::Inline { byte_len, bytes, .. } => Rc::from(inline_str(bytes, *byte_len)),
            s @ JsString::Rope { .. } => {
                let _ = s.as_str(&self.strings, &self.ropes);
                let JsString::Flat { text, .. } = s.flattened_clone(&self.ropes) else { unreachable!() };
                text
            }
        }
    }

    /// A string's text held apart from the heap, without allocating.
    pub(crate) fn str_buf(&self, id: StrId) -> StrBuf {
        match self.str_entry(id) {
            &JsString::Inline { byte_len, bytes, .. } => StrBuf::Inline(byte_len, bytes),
            _ => StrBuf::Shared(self.str_rc(id)),
        }
    }

    #[inline]
    pub(crate) fn str_entry(&self, id: StrId) -> &JsString {
        self.strings.get(id.0).expect("live string")
    }
}

/// Populates the per-VM rooted string caches (`""`, ASCII 0..128, ints
/// 0..256), every one inline in its slot: no heap allocation.
pub(crate) fn init_string_caches(heap: &mut GcHeap) -> (StrId, [StrId; 128], [StrId; 256]) {
    let empty = heap.alloc_str_meta("", 0, true);
    let ascii: [StrId; 128] = std::array::from_fn(|b| {
        let byte = [b as u8];
        heap.alloc_str_meta(std::str::from_utf8(&byte).expect("ascii"), 1, true)
    });
    let small_ints = std::array::from_fn(|i| {
        if i < 10 {
            ascii[b'0' as usize + i]
        } else {
            let mut buf = [0u8; 16];
            let s = format_i32_buf(i as i32, &mut buf);
            heap.alloc_str_meta(s, s.len() as u32, true)
        }
    });
    (empty, ascii, small_ints)
}

/// Formats `n` in base 10 into a stack buffer with zero heap allocations.
#[inline]
pub(crate) fn format_i32_buf(n: i32, buf: &mut [u8; 16]) -> &str {
    let neg = n < 0;
    let mut mag = n.unsigned_abs();
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    std::str::from_utf8(&buf[pos..]).expect("ascii digits")
}

/// Formats `n` in base 10 into a stack buffer with zero heap allocations.
#[inline]
pub(crate) fn format_i64_buf(n: i64, buf: &mut [u8; 24]) -> &str {
    let neg = n < 0;
    let mut mag = n.unsigned_abs();
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    std::str::from_utf8(&buf[pos..]).expect("ascii digits")
}

/// Appends `Number::toString(10)` directly into `out`, avoiding temporary
/// `String` allocations on integers and special values.
#[inline]
pub(crate) fn write_number_to_buf(n: f64, out: &mut String) {
    if n.is_nan() {
        out.push_str("NaN");
        return;
    }
    if n == 0.0 {
        out.push('0');
        return;
    }
    if n.is_infinite() {
        out.push_str(if n > 0.0 { "Infinity" } else { "-Infinity" });
        return;
    }
    if n.fract() == 0.0 && n.abs() < 1e15 {
        let mut buf = [0u8; 24];
        out.push_str(format_i64_buf(n as i64, &mut buf));
        return;
    }
    out.push_str(&crate::value::number_to_string(n));
}

impl Vm {
    /// A string value of `s`; no heap allocation for one that fits inline.
    /// Panics when `s` is 4 GiB or longer (`len_u32`).
    pub fn new_string(&mut self, s: &str) -> crate::value::JsValue {
        if s.is_empty() {
            return crate::value::JsValue::from_str_id(self.empty_str);
        }
        if s.len() == 1 {
            let b = s.as_bytes()[0];
            if b < 128 {
                return crate::value::JsValue::from_str_id(self.ascii_chars[b as usize]);
            }
        }
        crate::value::JsValue::from_str_id(self.heap.alloc_str(s))
    }

    /// As `new_string`, sharing the caller's allocation when the text does
    /// not fit inline.
    pub fn new_string_rc(&mut self, s: Rc<str>) -> crate::value::JsValue {
        if s.is_empty() {
            return crate::value::JsValue::from_str_id(self.empty_str);
        }
        if s.len() == 1 {
            let b = s.as_bytes()[0];
            if b < 128 {
                return crate::value::JsValue::from_str_id(self.ascii_chars[b as usize]);
            }
        }
        crate::value::JsValue::from_str_id(self.heap.alloc_string(s))
    }

    /// One UTF-16 code unit of a string as a string value (zero-alloc for ASCII).
    pub fn string_char_at(&mut self, s: StrId, index: usize) -> Option<crate::value::JsValue> {
        if !self.heap.is_ill_formed(s) && self.heap.str_entry(s).is_ascii() {
            let b = *self.heap.str(s).as_bytes().get(index)?;
            return Some(crate::value::JsValue::from_str_id(self.ascii_chars[b as usize]));
        }
        let unit = self.js_str(s).code_unit_at(index)?;
        Some(self.new_string_utf16(&[unit]))
    }

    /// Returns a `StrId` for `i`: `small_int_strs` for `0..=255`, else an
    /// inline string (at most 11 bytes), with no heap allocation either way.
    #[inline]
    pub(crate) fn int_to_str_id(&mut self, i: i32) -> StrId {
        if (0..=255).contains(&i) {
            return self.small_int_strs[i as usize];
        }
        let mut buf = [0u8; 16];
        let s = format_i32_buf(i, &mut buf);
        self.heap.alloc_str_meta(s, s.len() as u32, true)
    }

    #[inline]
    pub(crate) fn ascii_char_val(&self, b: u8) -> crate::value::JsValue {
        debug_assert!(b < 128);
        crate::value::JsValue::from_str_id(self.ascii_chars[b as usize])
    }
}

/// Converts a UTF-16 code unit offset in a well-formed UTF-8 string `s` to a
/// UTF-8 byte offset.
/// - `Ok(byte_idx)` if `u16_off` falls on a UTF-8 char boundary (including `s.len()`).
/// - `Err(next_byte_idx)` if `u16_off` lands on the low surrogate inside a 4-byte
///   astral UTF-8 char (which starts at `next_byte_idx - 4`).
#[inline]
pub(crate) fn utf16_offset_to_utf8(s: &str, u16_off: usize) -> Result<usize, usize> {
    let mut u = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if u == u16_off {
            return Ok(byte_idx);
        }
        let step = ch.len_utf16();
        if u + step > u16_off {
            return Err(byte_idx + ch.len_utf8());
        }
        u += step;
    }
    Ok(s.len())
}

/// Zero-alloc UTF-16-indexed `indexOf` on well-formed UTF-8 strings.
pub(crate) fn find_utf8(hay: &str, hay_ascii: bool, needle: &str, needle_ascii: bool, from_u16: usize, hay_u16_len: usize) -> Option<usize> {
    if needle.is_empty() { return (from_u16 <= hay_u16_len).then_some(from_u16); }
    if hay_ascii {
        return (needle_ascii && from_u16 <= hay.len()).then(|| hay[from_u16..].find(needle).map(|rel| from_u16 + rel)).flatten();
    }
    let byte_from = match utf16_offset_to_utf8(hay, from_u16) { Ok(b) | Err(b) => b };
    let rel = hay[byte_from..].find(needle)?;
    Some(crate::object::utf16_len(&hay[..byte_from + rel]))
}

/// Zero-alloc UTF-16-indexed `lastIndexOf` on well-formed UTF-8 strings.
pub(crate) fn rfind_utf8(hay: &str, hay_ascii: bool, needle: &str, needle_ascii: bool, from_u16: usize, hay_u16_len: usize, needle_u16_len: usize) -> Option<usize> {
    if needle.is_empty() { return Some(from_u16.min(hay_u16_len)); }
    if needle_u16_len > hay_u16_len { return None; }
    if hay_ascii {
        if !needle_ascii { return None; }
        let last = from_u16.min(hay.len() - needle.len());
        return hay[..last + needle.len()].rfind(needle);
    }
    let last_start_u16 = from_u16.min(hay_u16_len - needle_u16_len);
    let max_start_byte = match utf16_offset_to_utf8(hay, last_start_u16) { Ok(b) => b, Err(next_b) => next_b - 4 };
    let mut search_end = (max_start_byte + needle.len()).min(hay.len());
    while search_end > 0 && !hay.is_char_boundary(search_end) { search_end -= 1; }
    let byte_pos = hay[..search_end].rfind(needle)?;
    Some(crate::object::utf16_len(&hay[..byte_pos]))
}

/// Zero-alloc UTF-16-indexed `startsWith` on well-formed UTF-8 strings.
pub(crate) fn starts_with_utf8(hay: &str, hay_ascii: bool, needle: &str, needle_ascii: bool, from_u16: usize) -> bool {
    if needle.is_empty() { return true; }
    if hay_ascii { return needle_ascii && from_u16 <= hay.len() && hay[from_u16..].starts_with(needle); }
    utf16_offset_to_utf8(hay, from_u16).is_ok_and(|b| hay[b..].starts_with(needle))
}

/// Zero-alloc UTF-16-indexed `endsWith` on well-formed UTF-8 strings.
pub(crate) fn ends_with_utf8(hay: &str, hay_ascii: bool, needle: &str, needle_ascii: bool, end_u16: usize) -> bool {
    if needle.is_empty() { return true; }
    if hay_ascii { return needle_ascii && end_u16 <= hay.len() && hay[..end_u16].ends_with(needle); }
    utf16_offset_to_utf8(hay, end_u16).is_ok_and(|b| hay[..b].ends_with(needle))
}

/// Converts UTF-16 slice `[start_u16..end_u16)` into UTF-8 byte bounds when
/// neither endpoint splits a surrogate pair.
#[inline]
pub(crate) fn slice_utf8_bounds(s: &str, is_ascii: bool, start_u16: usize, end_u16: usize) -> Option<(usize, usize)> {
    if is_ascii {
        let end = end_u16.min(s.len());
        return Some((start_u16.min(end), end));
    }
    let b0 = utf16_offset_to_utf8(s, start_u16).ok()?;
    let b1 = utf16_offset_to_utf8(s, end_u16).ok()?;
    Some((b0, b1))
}
