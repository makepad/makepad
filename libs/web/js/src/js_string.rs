//! `JsString` with cached UTF-16 length / ASCII flag, strictly iterative `Rope`
//! flattening, permanent string caches, stack-buffered integer formatting, and
//! zero-alloc UTF-8 string search helpers (`Slice 5`).

use crate::gc::GcHeap;
use crate::value::StrId;
use crate::vm::Vm;
use std::cell::OnceCell;
use std::rc::Rc;

pub const ROPE_MIN_BYTES: usize = 32;

/// Heap-allocated JS string: either flat UTF-8 (`flat` populated) or a lazy
/// binary `Rope` flattened iteratively on first `&str` access.
#[derive(Clone)]
pub(crate) struct JsString {
    pub(crate) byte_len: u32,
    pub(crate) utf16_len: u32,
    pub(crate) is_ascii: bool,
    flat: OnceCell<Rc<str>>,
    rope: Option<(StrId, StrId)>,
}

impl JsString {
    #[inline]
    pub fn from_rc(rc: Rc<str>) -> Self {
        let byte_len = rc.len() as u32;
        let is_ascii = rc.is_ascii();
        let utf16_len = if is_ascii { byte_len } else { rc.encode_utf16().count() as u32 };
        Self::from_rc_meta(rc, utf16_len, is_ascii)
    }

    #[inline]
    pub fn from_rc_meta(rc: Rc<str>, utf16_len: u32, is_ascii: bool) -> Self {
        let byte_len = rc.len() as u32;
        let flat = OnceCell::new();
        let _ = flat.set(rc);
        Self { byte_len, utf16_len, is_ascii, flat, rope: None }
    }

    #[inline]
    pub fn from_rope(left: StrId, right: StrId, byte_len: u32, utf16_len: u32, is_ascii: bool) -> Self {
        Self { byte_len, utf16_len, is_ascii, flat: OnceCell::new(), rope: Some((left, right)) }
    }

    #[inline] pub fn is_empty(&self) -> bool { self.byte_len == 0 }
    #[inline] pub fn byte_len(&self) -> usize { self.byte_len as usize }
    #[inline] pub fn utf16_len(&self) -> usize { self.utf16_len as usize }
    #[inline] pub fn is_ascii(&self) -> bool { self.is_ascii }
    #[inline] pub fn is_flat(&self) -> bool { self.flat.get().is_some() }

    /// Returns rope children ONLY while unflattened so GC can collect
    /// intermediate nodes as soon as a rope has been flattened.
    #[inline]
    pub fn unflattened_rope(&self) -> Option<(StrId, StrId)> {
        self.flat.get().is_none().then_some(self.rope).flatten()
    }

    /// Returns `&Rc<str>`, flattening iteratively into `self.flat` if this is a Rope.
    #[inline]
    pub fn as_rc<'a>(&'a self, arena: &'a [Option<JsString>]) -> &'a Rc<str> {
        if let Some(s) = self.flat.get() { return s; }
        self.flatten_iterative(arena)
    }

    /// Strictly iterative DFS flatten using an explicit `Vec<StrId>` stack.
    /// Never recurses, so 100k+ deep ropes never overflow the native stack.
    #[cold]
    #[inline(never)]
    fn flatten_iterative<'a>(&'a self, arena: &'a [Option<JsString>]) -> &'a Rc<str> {
        self.flat.get_or_init(|| {
            let (left, right) = self.rope.expect("unflattened JsString must hold rope children");
            let mut buf = String::with_capacity(self.byte_len as usize);
            let mut stack = Vec::with_capacity(32);
            stack.push(right);
            stack.push(left);
            while let Some(id) = stack.pop() {
                let node = arena[id.0 as usize].as_ref().expect("live rope child");
                if let Some(s) = node.flat.get() {
                    buf.push_str(s);
                } else if let Some((l, r)) = node.rope {
                    stack.push(r);
                    stack.push(l);
                }
            }
            Rc::<str>::from(buf)
        })
    }
}

struct SharedStringPool {
    empty: Rc<str>,
    ascii: [Rc<str>; 128],
    small_ints: [Rc<str>; 256],
}

thread_local! {
    static SHARED_POOL: SharedStringPool = {
        let empty: Rc<str> = Rc::from("");
        let ascii: [Rc<str>; 128] = std::array::from_fn(|b| {
            let byte = [b as u8];
            Rc::from(std::str::from_utf8(&byte).unwrap())
        });
        let small_ints: [Rc<str>; 256] = std::array::from_fn(|n| {
            if n < 10 {
                ascii[b'0' as usize + n].clone()
            } else {
                let mut buf = [0u8; 16];
                Rc::from(format_i32_buf(n as i32, &mut buf))
            }
        });
        SharedStringPool { empty, ascii, small_ints }
    };
}

/// Populates the per-VM rooted string caches (`""`, ASCII 0..128, ints 0..256)
/// reusing immutable thread-local `Rc<str>` storage with zero heap mallocs.
pub(crate) fn init_string_caches(heap: &mut GcHeap) -> (StrId, [StrId; 128], [StrId; 256]) {
    SHARED_POOL.with(|pool| {
        let empty = heap.alloc_string_meta(pool.empty.clone(), 0, true);
        let ascii = std::array::from_fn(|i| heap.alloc_string_meta(pool.ascii[i].clone(), 1, true));
        let small_ints = std::array::from_fn(|i| {
            if i < 10 {
                ascii[b'0' as usize + i]
            } else {
                let rc = pool.small_ints[i].clone();
                let len = rc.len() as u32;
                heap.alloc_string_meta(rc, len, true)
            }
        });
        (empty, ascii, small_ints)
    })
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
        crate::value::JsValue::from_str_id(self.heap.alloc_string(Rc::from(s)))
    }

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

    /// Returns a `StrId` for `i`, hitting `small_int_strs` for `0..=255` with zero allocs.
    #[inline]
    pub(crate) fn int_to_str_id(&mut self, i: i32) -> StrId {
        if (0..=255).contains(&i) {
            return self.small_int_strs[i as usize];
        }
        let mut buf = [0u8; 16];
        let s = format_i32_buf(i, &mut buf);
        let len = s.len() as u32;
        self.heap.alloc_string_meta(Rc::from(s), len, true)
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
