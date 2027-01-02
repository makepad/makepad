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
use std::fmt::Write;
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
    Rope {
        byte_len: u32,
        utf16_len: u32,
        rope_idx: u32,
        // The immutable edges fit in the two spare words on 64-bit.
        #[cfg(target_pointer_width = "64")]
        children: [StrId; 2],
    },
}

// 24 bytes on a 64-bit target (an `Rc<str>` is two words); 16 on a 32-bit one.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<JsString>() == 24 && std::mem::size_of::<Option<JsString>>() == 24);
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(std::mem::size_of::<JsString>() == 16 && std::mem::size_of::<Option<JsString>>() == 16);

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
    pub fn unflattened_rope(&self, ropes: &PagedArena<RopeNode>, check_flat: bool) -> Option<[StrId; 2]> {
        match *self {
            #[cfg(target_pointer_width = "64")]
            Self::Rope { children, .. } if !check_flat => Some(children),
            Self::Rope { rope_idx, .. } => {
                let node = ropes.get_live(rope_idx);
                (!check_flat || node.flat.get().is_none()).then_some([node.left, node.right])
            }
            _ => None,
        }
    }

    /// The text, flattening a rope into its node on first access.
    #[inline]
    pub fn as_str<'a>(&'a self, heap: &'a GcHeap) -> &'a str {
        match self {
            JsString::Inline { byte_len, bytes, .. } => inline_str(bytes, *byte_len),
            JsString::Flat { text, .. } => text,
            JsString::Rope { byte_len, rope_idx, .. } => {
                let node = heap.ropes.get_live(*rope_idx);
                match node.flat.get() {
                    Some(text) => text,
                    None => flatten_iterative(node, *byte_len as usize, heap),
                }
            }
        }
    }

    /// The text's UTF-8.
    #[inline]
    fn as_bytes<'a>(&'a self, heap: &'a GcHeap) -> &'a [u8] {
        match self {
            JsString::Inline { byte_len, bytes, .. } => &bytes[..*byte_len as usize],
            _ => self.as_str(heap).as_bytes(),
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
    heap: &GcHeap,
) -> &'a Rc<str> {
    node.flat.get_or_init(|| {
        heap.any_rope_flattened.set(true);
        let mut buf = String::with_capacity(byte_len);
        let mut stack = Vec::with_capacity(32);
        stack.push(node.right);
        stack.push(node.left);
        while let Some(id) = stack.pop() {
            match heap.strings.get(id.0).expect("live rope child") {
                JsString::Inline { byte_len, bytes, .. } => buf.push_str(inline_str(bytes, *byte_len)),
                JsString::Flat { text, .. } => buf.push_str(text),
                JsString::Rope { rope_idx, .. } => {
                    let child = heap.ropes.get_live(*rope_idx);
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
/// shared `Rc<str>`. Making one of a string never allocates.
#[derive(Clone)]
pub enum StrBuf {
    Inline(u8, [u8; INLINE_STR_MAX]),
    Shared(Rc<str>),
}

const _: () = assert!(std::mem::size_of::<StrBuf>() == std::mem::size_of::<JsString>());

impl StrBuf {
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            StrBuf::Inline(len, bytes) => inline_str(bytes, *len),
            StrBuf::Shared(text) => text,
        }
    }

    /// `Number::toString(10)` of `n`, formatted on the stack: allocates only
    /// for a text longer than `INLINE_STR_MAX`, as `-1.2345678901234567e-300`.
    pub(crate) fn from_number(n: f64) -> Self {
        // Zero prints without its sign.
        let n = if n == 0.0 { 0.0 } else { n };
        let mut text = StackText { len: 0, bytes: [0; 32] };
        let fits = if n.is_infinite() {
            text.write_str(if n > 0.0 { "Infinity" } else { "-Infinity" })
        } else if n == 0.0 || n.is_nan() || (1e-6..1e21).contains(&n.abs()) {
            write!(text, "{n}")
        } else {
            write!(text, "{n:e}")
        };
        fits.expect("a double prints in 25 bytes");
        let text = text.as_str();
        match text.split_once('e') {
            // JavaScript signs a positive exponent; at most 25 bytes again.
            Some((digits, exponent)) if n.abs() >= 1e21 => {
                let mut signed = StackText { len: 0, bytes: [0; 32] };
                write!(signed, "{digits}e+{exponent}").expect("a double prints in 25 bytes");
                Self::from(signed.as_str())
            }
            _ => Self::from(text),
        }
    }
}

/// The text of a number, on the stack.
struct StackText {
    len: usize,
    bytes: [u8; 32],
}

impl StackText {
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).expect("formatted UTF-8")
    }
}

impl std::fmt::Write for StackText {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        self.bytes.get_mut(self.len..end).ok_or(std::fmt::Error)?.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Allocates only for a text longer than `INLINE_STR_MAX` bytes.
impl From<&str> for StrBuf {
    #[inline]
    fn from(s: &str) -> Self {
        let mut bytes = [0u8; INLINE_STR_MAX];
        match bytes.get_mut(..s.len()) {
            Some(head) => {
                head.copy_from_slice(s.as_bytes());
                StrBuf::Inline(s.len() as u8, bytes)
            }
            None => StrBuf::Shared(Rc::from(s)),
        }
    }
}

impl From<StrBuf> for Rc<str> {
    #[inline]
    fn from(s: StrBuf) -> Self {
        match s {
            StrBuf::Inline(..) => Rc::from(s.as_str()),
            StrBuf::Shared(text) => text,
        }
    }
}

impl std::ops::Deref for StrBuf {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for StrBuf {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for StrBuf {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl std::fmt::Debug for StrBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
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
        self.insert_string(JsString::Rope {
            byte_len, utf16_len, rope_idx,
            #[cfg(target_pointer_width = "64")]
            children: [left, right],
        })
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
    pub fn is_ill_formed(&self, id: StrId) -> bool {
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
        self.str_entry(id).as_str(self)
    }

    /// The UTF-8 of `str`.
    #[inline]
    pub(crate) fn str_bytes(&self, id: StrId) -> &[u8] {
        self.str_entry(id).as_bytes(self)
    }

    /// The short string `a + b` in its slot, or None for a longer one.
    #[inline]
    pub(crate) fn concat_inline(&mut self, a: StrId, b: StrId) -> Option<StrId> {
        let utf16_len = self.str_entry(a).utf16_len() + self.str_entry(b).utf16_len();
        let (a, b) = (self.str_bytes(a), self.str_bytes(b));
        let mut bytes = [0u8; INLINE_STR_MAX];
        let (head, tail) = bytes.get_mut(..a.len() + b.len())?.split_at_mut(a.len());
        head.copy_from_slice(a);
        tail.copy_from_slice(b);
        let byte_len = (a.len() + b.len()) as u8;
        Some(self.insert_string(JsString::Inline { byte_len, utf16_len: utf16_len as u8, bytes }))
    }

    /// A string's text as an owned `Rc<str>`: shared for a flat string or
    /// a flattened rope, a new allocation for an inline one.
    pub fn str_rc(&self, id: StrId) -> Rc<str> {
        match self.str_entry(id) {
            JsString::Flat { text, .. } => text.clone(),
            JsString::Inline { byte_len, bytes, .. } => Rc::from(inline_str(bytes, *byte_len)),
            s @ JsString::Rope { .. } => {
                let _ = s.as_str(self);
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

// Keep each loop at the input's native integer width, including on wasm32.
macro_rules! decimal_digits {
    ($buf:ident, $magnitude:expr, $negative:expr) => {{
        let mut mag = $magnitude;
        let mut pos = $buf.len();
        loop {
            pos -= 1;
            $buf[pos] = b'0' + (mag % 10) as u8;
            mag /= 10;
            if mag == 0 {
                break;
            }
        }
        if $negative {
            pos -= 1;
            $buf[pos] = b'-';
        }
        std::str::from_utf8(&$buf[pos..]).expect("ascii digits")
    }};
}

/// Formats `n` in base 10 into a stack buffer with zero heap allocations.
#[inline]
pub(crate) fn format_i32_buf(n: i32, buf: &mut [u8; 16]) -> &str {
    decimal_digits!(buf, n.unsigned_abs(), n < 0)
}

#[inline]
pub(crate) fn format_i64_buf(n: i64, buf: &mut [u8; 24]) -> &str {
    decimal_digits!(buf, n.unsigned_abs(), n < 0)
}

#[inline]
pub(crate) fn format_usize_buf(n: usize, buf: &mut [u8; 20]) -> &str {
    decimal_digits!(buf, n, false)
}

impl Vm {
    /// UTF-8 bytes and UTF-16 units share the same empty and ASCII strings.
    #[inline]
    pub(crate) fn cached_string<T: Copy + Into<usize>>(&self, units: &[T]) -> Option<StrId> {
        match units {
            [] => Some(self.empty_str),
            [unit] => self.ascii_chars.get((*unit).into()).copied(),
            _ => None,
        }
    }

    /// A string value of `s`; no heap allocation for one that fits inline.
    /// Panics when `s` is 4 GiB or longer (`len_u32`).
    pub fn new_string(&mut self, s: &str) -> crate::value::JsValue {
        let id = self.cached_string(s.as_bytes()).unwrap_or_else(|| self.heap.alloc_str(s));
        crate::value::JsValue::from_str_id(id)
    }

    /// Reuse repeated host names within a collection interval. The index is
    /// only a hint, and a collision simply replaces the previous name.
    pub fn name_string(&mut self, name: &str) -> crate::value::JsValue {
        let [first, .., last] = name.as_bytes() else { return self.new_string(name) };
        let hash = name.len() ^ (usize::from(*first) << 2) ^ usize::from(*last);
        let slot = hash % self.heap.recent_names.len();
        if let Some(id) = self.heap.recent_names[slot] {
            if self.heap.str(id) == name { return crate::value::JsValue::from_str_id(id); }
        }
        let id = self.heap.alloc_str(name);
        self.heap.recent_names[slot] = Some(id);
        crate::value::JsValue::from_str_id(id)
    }

    /// As `new_string`, sharing the caller's allocation when the text does
    /// not fit inline.
    pub fn new_string_rc(&mut self, s: Rc<str>) -> crate::value::JsValue {
        let id = self.cached_string(s.as_bytes()).unwrap_or_else(|| self.heap.alloc_string(s));
        crate::value::JsValue::from_str_id(id)
    }

    /// One UTF-16 code unit of a string as a string value (zero-alloc for ASCII).
    pub fn string_char_at(&mut self, s: StrId, index: usize) -> Option<crate::value::JsValue> {
        if !self.heap.is_ill_formed(s) && self.heap.str_entry(s).is_ascii() {
            let b = *self.heap.str(s).as_bytes().get(index)?;
            return Some(crate::value::JsValue::from_str_id(self.ascii_chars[b as usize]));
        }
        let unit = self.heap.code_unit_at(s, index)?;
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
        note_scan(1);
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

/// `str::find`; a one-byte needle searches with `memchr`.
#[inline]
pub(crate) fn find_str(hay: &str, needle: &str) -> Option<usize> {
    match needle.as_bytes() {
        &[b] => hay.find(b as char),
        _ => hay.find(needle),
    }
}

/// `str::rfind`; a one-byte needle searches with `memchr`.
#[inline]
fn rfind_str(hay: &str, needle: &str) -> Option<usize> {
    match needle.as_bytes() {
        &[b] => hay.rfind(b as char),
        _ => hay.rfind(needle),
    }
}

/// The UTF-16 units between two marks of a `UnitIndex`.
const UNIT_STRIDE: usize = 128;

/// Non-ASCII strings with a `UnitIndex`: enough for a loop over two or three.
const UNIT_INDEXES: usize = 4;

/// Where the UTF-16 units of a non-ASCII string lie in its UTF-8. Marks go as
/// far as the reads went, so reads in any order scan the string once between
/// them, and up to one stride each.
pub(crate) struct UnitIndex {
    id: StrId,
    /// Entry `k`: first byte and first unit of the char holding unit
    /// `k * UNIT_STRIDE`.
    marks: Vec<(u32, u32)>,
    /// The char a read ended at, where the next one often goes on.
    last: (u32, u32),
}

impl UnitIndex {
    /// Adds a mark; false at the end of `s`.
    fn extend(&mut self, s: &str) -> bool {
        let &(byte, unit) = self.marks.last().expect("the first mark");
        let target = self.marks.len() * UNIT_STRIDE;
        let mut unit = unit as usize;
        for (i, c) in s[byte as usize..].char_indices() {
            note_scan(1);
            if unit + c.len_utf16() > target {
                self.marks.push((byte + i as u32, unit as u32));
                return true;
            }
            unit += c.len_utf16();
        }
        false
    }

    /// `utf16_offset_to_utf8(s, unit)`.
    fn byte_of(&mut self, s: &str, unit: usize) -> Result<usize, usize> {
        while self.marks.len() <= unit / UNIT_STRIDE && self.extend(s) {}
        let mark = self.marks[(unit / UNIT_STRIDE).min(self.marks.len() - 1)];
        let (byte, first) = if (mark.1..=unit as u32).contains(&self.last.1) { self.last } else { mark };
        let (byte, first) = (byte as usize, first as usize);
        let found = utf16_offset_to_utf8(&s[byte..], unit - first).map(|b| byte + b).map_err(|b| byte + b);
        if let Ok(at) = found {
            if at < s.len() { self.last = (at as u32, unit as u32); }
        }
        found
    }

    /// The unit that starts at `byte`, a char boundary of `s`.
    fn unit_of(&mut self, s: &str, byte: usize) -> usize {
        while self.marks.last().is_some_and(|m| m.0 as usize <= byte) && self.extend(s) {}
        let (from, unit) = self.marks[self.marks.partition_point(|m| m.0 as usize <= byte) - 1];
        let between = &s[from as usize..byte];
        note_scan(between.len());
        unit as usize + crate::object::utf16_len(between)
    }
}

impl GcHeap {
    fn with_unit_index<R>(&mut self, id: StrId, read: impl FnOnce(&mut UnitIndex, &str) -> R) -> R {
        let mut index = match self.unit_indexes.iter().position(|index| index.id == id) {
            Some(i) => self.unit_indexes.remove(i),
            None => UnitIndex { id, marks: vec![(0, 0)], last: (0, 0) },
        };
        let result = read(&mut index, self.str(id));
        self.unit_indexes.truncate(UNIT_INDEXES - 1);
        self.unit_indexes.insert(0, index);
        result
    }

    /// `utf16_offset_to_utf8` of a string that is not ill-formed.
    pub(crate) fn unit_to_byte(&mut self, id: StrId, unit: usize) -> Result<usize, usize> {
        let s = self.str_entry(id);
        if s.is_ascii() {
            Ok(unit.min(s.byte_len()))
        } else if unit >= s.utf16_len() {
            Ok(s.byte_len())
        } else if unit < UNIT_STRIDE {
            utf16_offset_to_utf8(self.str(id), unit)
        } else {
            self.with_unit_index(id, |index, s| index.byte_of(s, unit))
        }
    }

    /// The UTF-16 offset of the char boundary `byte`, by `unit_to_byte`.
    fn byte_to_unit(&mut self, id: StrId, byte: usize) -> usize {
        if self.str_entry(id).is_ascii() {
            byte
        } else if byte < UNIT_STRIDE {
            crate::object::utf16_len(&self.str(id)[..byte])
        } else {
            self.with_unit_index(id, |index, s| index.unit_of(s, byte))
        }
    }

    /// The UTF-16 unit `index` of any string.
    pub(crate) fn code_unit_at(&mut self, id: StrId, index: usize) -> Option<u16> {
        if self.is_ill_formed(id) {
            return self.ill_formed[&id.0].get(index).copied();
        }
        let mut units = [0; 2];
        match self.unit_to_byte(id, index) {
            Ok(at) => self.str(id)[at..].chars().next().map(|c| c.encode_utf16(&mut units)[0]),
            Err(end) => self.str(id)[..end].chars().next_back().map(|c| c.encode_utf16(&mut units)[1]),
        }
    }

    /// The code point that starts at UTF-16 unit `index` of any string.
    pub(crate) fn code_point_at(&mut self, id: StrId, index: usize) -> Option<u32> {
        let first = self.code_unit_at(id, index)?;
        if crate::wtf16::is_high_surrogate(first) {
            if let Some(low) = self.code_unit_at(id, index + 1).filter(|&low| crate::wtf16::is_low_surrogate(low)) {
                return Some(crate::wtf16::combine_surrogates(first, low));
            }
        }
        Some(first as u32)
    }

    /// `indexOf` from UTF-16 unit `from` on, of strings not ill-formed.
    pub(crate) fn find_str(&mut self, hay: StrId, needle: StrId, from: usize) -> Option<usize> {
        let (hay_entry, needle_entry) = (self.str_entry(hay), self.str_entry(needle));
        if needle_entry.byte_len() == 0 { return (from <= hay_entry.utf16_len()).then_some(from); }
        if hay_entry.is_ascii() && !needle_entry.is_ascii() || from > hay_entry.utf16_len() { return None; }
        let (Ok(start) | Err(start)) = self.unit_to_byte(hay, from);
        let at = start + find_str(&self.str(hay)[start..], self.str(needle))?;
        Some(self.byte_to_unit(hay, at))
    }

    /// `lastIndexOf` from UTF-16 unit `from` back, of strings not ill-formed.
    pub(crate) fn rfind_str(&mut self, hay: StrId, needle: StrId, from: usize) -> Option<usize> {
        let (hay_entry, needle_entry) = (self.str_entry(hay), self.str_entry(needle));
        let needle_bytes = needle_entry.byte_len();
        if needle_bytes == 0 { return Some(from.min(hay_entry.utf16_len())); }
        if hay_entry.is_ascii() && !needle_entry.is_ascii() { return None; }
        let last = from.min(hay_entry.utf16_len().checked_sub(needle_entry.utf16_len())?);
        let start = match self.unit_to_byte(hay, last) { Ok(at) => at, Err(end) => end - 4 };
        let text = self.str(hay);
        let mut end = (start + needle_bytes).min(text.len());
        while !text.is_char_boundary(end) { end -= 1; }
        let at = rfind_str(&text[..end], self.str(needle))?;
        Some(self.byte_to_unit(hay, at))
    }

    /// `startsWith` at UTF-16 unit `from`, of strings not ill-formed.
    pub(crate) fn starts_with_at(&mut self, hay: StrId, needle: StrId, from: usize) -> bool {
        if self.str(needle).is_empty() { return true; }
        self.unit_to_byte(hay, from).is_ok_and(|at| self.str(hay)[at..].starts_with(self.str(needle)))
    }

    /// `endsWith` up to UTF-16 unit `end`, of strings not ill-formed.
    pub(crate) fn ends_with_at(&mut self, hay: StrId, needle: StrId, end: usize) -> bool {
        if self.str(needle).is_empty() { return true; }
        self.unit_to_byte(hay, end).is_ok_and(|at| self.str(hay)[..at].ends_with(self.str(needle)))
    }
}

/// Counts the chars UTF-16 indexing walked over, for the tests of its cost.
#[inline]
fn note_scan(_chars: usize) {
    #[cfg(test)]
    SCANNED.with(|n| n.set(n.get() + _chars));
}

#[cfg(test)]
thread_local! {
    pub(crate) static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanned<R>(run: impl FnOnce() -> R) -> (R, usize) {
        SCANNED.with(|n| n.set(0));
        let result = run();
        (result, SCANNED.with(std::cell::Cell::get))
    }

    /// Every way to index a long non-ASCII string agrees with its UTF-16
    /// units and scans it once, plus at most one stride per read.
    #[test]
    fn non_ascii_indexing_is_linear() {
        let text: String = (0..12_000).map(|i| ["漢", "😀", "a", "é"][(i * i + i / 7) % 4]).collect();
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut rt = crate::JsRuntime::new();
        let id = rt.vm.heap.alloc_str(&text);
        rt.set_global("s", crate::JsValue::from_str_id(id));

        let sum: f64 = units.iter().map(|&u| u as f64).sum();
        let (got, forward) = scanned(|| {
            rt.eval("let n = 0; for (let i = 0; i < s.length; i++) n += s.charCodeAt(i); n", "walk.js").unwrap()
        });
        assert_eq!(got.as_number(), Some(sum));
        assert!(forward <= 6 * units.len(), "{forward} chars walked over {} units", units.len());

        let reads = 4_000;
        let ((), random) = scanned(|| {
            for k in 0..reads {
                let i = (k * 7919) % units.len();
                assert_eq!(rt.vm.heap.code_unit_at(id, i), Some(units[i]), "unit {i}");
            }
        });
        assert!(random <= text.chars().count() + reads * (UNIT_STRIDE + 2), "{random} chars walked for {reads} reads");
        assert_eq!(rt.vm.heap.code_unit_at(id, units.len()), None);

        let (got, search) = scanned(|| {
            rt.eval("let hits = 0; for (let i = -1; (i = s.indexOf('漢', i + 1)) !== -1;) hits += s[i] === '漢'; hits", "find.js").unwrap()
        });
        let hits = text.matches('漢').count();
        assert_eq!(got.as_number(), Some(hits as f64));
        assert!(search <= 12 * UNIT_STRIDE * hits, "{search} chars walked for {hits} hits");
    }

    #[test]
    fn unit_offsets_split_pairs_like_utf16() {
        let text = "漢😀a".repeat(90);
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut rt = crate::JsRuntime::new();
        let id = rt.vm.heap.alloc_str(&text);
        rt.set_global("s", crate::JsValue::from_str_id(id));
        for (start, end) in [(0, 2), (1, 2), (2, 3), (129, 258), (130, 259), (258, 259), (300, 360), (359, 400)] {
            let got = rt.eval(&format!("s.slice({start}, {end})"), "slice.js").unwrap().as_str_id().unwrap();
            assert_eq!(*rt.vm.js_str(got).to_utf16(), units[start..end.min(units.len())], "{start}..{end}");
        }
        let got = rt.eval(
            "[s.codePointAt(257), s.codePointAt(258), s.lastIndexOf('😀', 300), s.startsWith('😀', 301), s.endsWith('漢', 301), s.indexOf('b', 200)].join()",
            "points.js",
        ).unwrap();
        let point = |i: usize| char::decode_utf16(units[i..].iter().copied()).next().unwrap().map_or_else(|e| e.unpaired_surrogate() as u32, u32::from);
        assert_eq!(rt.to_rust_string(got).unwrap(), format!("{},{},297,true,true,-1", point(257), point(258)));
    }
}
