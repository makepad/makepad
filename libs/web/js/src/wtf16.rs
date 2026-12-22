#![forbid(unsafe_code)]
//! Surrogate-preserving UTF-16 helpers for ECMAScript strings.
//!
//! Well-formed strings (no unpaired surrogates) stay pure UTF-8 `Rc<str>` in
//! `GcHeap::strings` with zero extra storage or runtime cost. Only strings
//! containing at least one unpaired UTF-16 surrogate (`0xD800..=0xDFFF`) carry
//! their exact UTF-16 code units in `GcHeap::ill_formed`, while keeping a
//! lossy UTF-8 mirror in `GcHeap::strings` for host `&str` APIs.

use crate::error::JsResult;
use crate::value::{JsValue, StrId};
use crate::vm::{JsContext, Vm};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

#[inline]
pub(crate) const fn is_high_surrogate(u: u16) -> bool {
    u >= 0xD800 && u <= 0xDBFF
}

#[inline]
pub(crate) const fn is_low_surrogate(u: u16) -> bool {
    u >= 0xDC00 && u <= 0xDFFF
}

#[inline]
pub(crate) const fn is_surrogate(u: u16) -> bool {
    u >= 0xD800 && u <= 0xDFFF
}

#[inline]
pub(crate) const fn combine_surrogates(hi: u16, lo: u16) -> u32 {
    0x10000 + (((hi as u32) - 0xD800) << 10) + ((lo as u32) - 0xDC00)
}

/// Whether `units` is well-formed UTF-16 (every leading surrogate is paired
/// with a trailing surrogate and no trailing surrogate stands alone).
pub(crate) fn is_well_formed_utf16(units: &[u16]) -> bool {
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if is_high_surrogate(u) {
            if !units.get(i + 1).is_some_and(|&n| is_low_surrogate(n)) {
                return false;
            }
            i += 2;
        } else if is_low_surrogate(u) {
            return false;
        } else {
            i += 1;
        }
    }
    true
}

/// A borrowed view of a JS string: either well-formed UTF-8 (fast path) or
/// ill-formed UTF-16 code units containing at least one lone surrogate.
#[derive(Clone, Copy)]
pub(crate) enum JsStr<'a> {
    Utf8(&'a str),
    Utf16(&'a [u16]),
}

impl<'a> JsStr<'a> {
    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        match self {
            Self::Utf8(s) => s.is_empty(),
            Self::Utf16(u) => u.is_empty(),
        }
    }

    #[inline]
    pub(crate) fn utf16_len(self) -> usize {
        match self {
            Self::Utf8(s) => crate::object::utf16_len(s),
            Self::Utf16(u) => u.len(),
        }
    }

    pub(crate) fn to_utf16(self) -> Cow<'a, [u16]> {
        match self {
            Self::Utf8(s) => Cow::Owned(s.encode_utf16().collect()),
            Self::Utf16(u) => Cow::Borrowed(u),
        }
    }

    pub(crate) fn push_to_utf16(self, out: &mut Vec<u16>) {
        match self {
            Self::Utf8(s) => out.extend(s.encode_utf16()),
            Self::Utf16(u) => out.extend_from_slice(u),
        }
    }

    pub(crate) fn eq_str(self, other: Self) -> bool {
        match (self, other) {
            (Self::Utf8(a), Self::Utf8(b)) => a == b,
            (Self::Utf16(a), Self::Utf16(b)) => a == b,
            // Invariant W0: a well-formed string can never equal an ill-formed one.
            _ => false,
        }
    }

    pub(crate) fn cmp_utf16(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::Utf8(a), Self::Utf8(b)) => {
                // UTF-8 bytes order like UTF-16 units, except that a surrogate
                // pair (lead byte F0 and up) sorts below U+E000..=U+FFFF (EE, EF).
                let (a, b) = (a.as_bytes(), b.as_bytes());
                match a.iter().zip(b).find(|(x, y)| x != y) {
                    Some((&x, &y)) if x.min(y) >= 0xEE => (x < 0xF0).cmp(&(y < 0xF0)).then(x.cmp(&y)),
                    Some((x, y)) => x.cmp(y),
                    None => a.len().cmp(&b.len()),
                }
            }
            (Self::Utf16(a), Self::Utf16(b)) => a.cmp(b),
            (Self::Utf8(a), Self::Utf16(b)) => a.encode_utf16().cmp(b.iter().copied()),
            (Self::Utf16(a), Self::Utf8(b)) => a.iter().copied().cmp(b.encode_utf16()),
        }
    }

    pub(crate) fn hash_utf16<H: Hasher>(self, state: &mut H) {
        match self {
            Self::Utf8(s) => {
                0u8.hash(state);
                s.hash(state);
            }
            Self::Utf16(u) => {
                1u8.hash(state);
                u.hash(state);
            }
        }
    }

    /// Decodes UTF-16 code points (paired surrogates as scalar values, lone
    /// surrogates as `0xD800..=0xDFFF`).
    pub(crate) fn code_points(self) -> Vec<u32> {
        match self {
            Self::Utf8(s) => s.chars().map(|c| c as u32).collect(),
            Self::Utf16(u) => {
                let mut out = Vec::with_capacity(u.len());
                for point in char::decode_utf16(u.iter().copied()) {
                    out.push(point.map_or_else(|e| e.unpaired_surrogate() as u32, u32::from));
                }
                out
            }
        }
    }
}

/// Owned literal string for tokens/AST: well-formed UTF-8 or ill-formed UTF-16.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiteralStr {
    Utf8(Rc<str>),
    Utf16(Rc<[u16]>),
}

/// Incremental string builder that stays UTF-8 unless a surrogate code unit is
/// pushed, then folds back to UTF-8 if pairs turn out well-formed.
pub(crate) enum Utf16Builder {
    Utf8(String),
    Utf16(Vec<u16>),
}

impl Utf16Builder {
    pub(crate) fn new() -> Self {
        Self::Utf8(String::new())
    }

    pub(crate) fn push_char(&mut self, c: char) {
        match self {
            Self::Utf8(s) => s.push(c),
            Self::Utf16(u) => u.extend_from_slice(c.encode_utf16(&mut [0; 2])),
        }
    }

    pub(crate) fn push_str(&mut self, text: &str) {
        match self {
            Self::Utf8(s) => s.push_str(text),
            Self::Utf16(u) => u.extend(text.encode_utf16()),
        }
    }

    /// Append a span from encode_source_utf16 without losing literal surrogates.
    pub(crate) fn push_source(&mut self, src: &str, surrogates: &[(usize, u16)], start: usize, end: usize) {
        let first = surrogates.partition_point(|&(at, _)| at < start);
        let mut pos = start;
        for &(at, unit) in &surrogates[first..] {
            if at >= end { break; }
            self.push_str(&src[pos..at]);
            self.push_code_unit(unit);
            pos = at + char::REPLACEMENT_CHARACTER.len_utf8();
        }
        self.push_str(&src[pos..end]);
    }

    pub(crate) fn push_code_unit(&mut self, unit: u16) {
        if !is_surrogate(unit) {
            if let Some(c) = char::from_u32(unit as u32) {
                self.push_char(c);
                return;
            }
        }
        match self {
            Self::Utf8(s) => {
                let mut units: Vec<u16> = s.encode_utf16().collect();
                units.push(unit);
                *self = Self::Utf16(units);
            }
            Self::Utf16(u) => u.push(unit),
        }
    }

    pub(crate) fn push_code_point(&mut self, cp: u32) {
        if let Some(c) = char::from_u32(cp) {
            self.push_char(c);
        } else if cp <= 0xFFFF {
            self.push_code_unit(cp as u16);
        }
    }

    pub(crate) fn push_js_str(&mut self, s: JsStr<'_>) {
        match s {
            JsStr::Utf8(t) => self.push_str(t),
            JsStr::Utf16(u) => match self {
                Self::Utf8(prev) => {
                    let mut units: Vec<u16> = prev.encode_utf16().collect();
                    units.extend_from_slice(u);
                    *self = Self::Utf16(units);
                }
                Self::Utf16(prev) => prev.extend_from_slice(u),
            },
        }
    }

    pub(crate) fn approx_bytes(&self) -> usize {
        match self {
            Self::Utf8(s) => s.len(),
            Self::Utf16(u) => u.len().saturating_mul(2),
        }
    }

    pub(crate) fn finish(self) -> LiteralStr {
        match self {
            Self::Utf8(s) => LiteralStr::Utf8(Rc::from(s)),
            Self::Utf16(u) => {
                if is_well_formed_utf16(&u) {
                    LiteralStr::Utf8(Rc::from(String::from_utf16(&u).expect("well-formed utf16")))
                } else {
                    LiteralStr::Utf16(Rc::from(u))
                }
            }
        }
    }

    pub(crate) fn finish_value(self, vm: &mut Vm) -> JsValue {
        match self {
            Self::Utf8(s) => vm.new_string(&s),
            Self::Utf16(u) => vm.new_string_utf16(&u),
        }
    }
}

/// Encodes an ill-formed UTF-16 source string into UTF-8 for the lexer,
/// replacing each unpaired surrogate with U+FFFD and recording its byte offset
/// and original code unit in `surrogates` (sorted by byte offset).
pub(crate) fn encode_source_utf16(units: &[u16]) -> (String, Vec<(usize, u16)>) {
    let mut out = String::with_capacity(units.len());
    let mut surrogates = Vec::new();
    for point in char::decode_utf16(units.iter().copied()) {
        out.push(match point {
            Ok(c) => c,
            Err(e) => {
                surrogates.push((out.len(), e.unpaired_surrogate()));
                char::REPLACEMENT_CHARACTER
            }
        });
    }
    (out, surrogates)
}

/// Extracts `src[start..end]`, restoring any lone surrogates recorded in
/// `surrogates` whose byte offsets fall inside `start..end`.
pub(crate) fn slice_with_surrogates(src: &str, surrogates: &[(usize, u16)], start: usize, end: usize) -> LiteralStr {
    if surrogates.is_empty() {
        return LiteralStr::Utf8(Rc::from(&src[start..end]));
    }
    let mut out = Utf16Builder::new();
    out.push_source(src, surrogates, start, end);
    out.finish()
}

impl Vm {
    /// Returns the exact JavaScript code units, including any unpaired surrogates.
    pub fn str_to_utf16(&self, id: StrId) -> Cow<'_, [u16]> {
        self.js_str(id).to_utf16()
    }

    /// Allocates a JS string from UTF-16 code units, preserving lone surrogates
    /// while folding well-formed sequences back to pure UTF-8 and hitting
    /// permanent empty/ASCII caches.
    pub fn new_string_utf16(&mut self, units: &[u16]) -> JsValue {
        let id = self.cached_string(units).unwrap_or_else(|| self.heap.alloc_utf16(units));
        JsValue::from_str_id(id)
    }

    #[inline]
    pub(crate) fn js_str(&self, id: StrId) -> JsStr<'_> {
        self.heap.js_str(id)
    }

    /// The strings that `a + b` joins when one is a string and the other a string or an int32.
    #[inline]
    pub(crate) fn plain_strings(&mut self, a: JsValue, b: JsValue) -> Option<(StrId, StrId)> {
        match (a.as_str_id(), b.as_str_id()) {
            (Some(a), Some(b)) => Some((a, b)),
            (Some(a), None) => Some((a, self.int_to_str_id(b.as_int()?))),
            (None, Some(b)) => Some((self.int_to_str_id(a.as_int()?), b)),
            _ => None,
        }
    }

    /// `a + b` of `plain_strings`, unless that fails.
    pub fn jit_concat(&mut self, a: JsValue, b: JsValue) -> Option<JsValue> {
        let (a, b) = self.plain_strings(a, b)?;
        let len = self.heap.str_entry(a).byte_len() + self.heap.str_entry(b).byte_len();
        if len > crate::error::MAX_STRING_BYTES { return None; }
        self.concat_str_ids(a, b).ok()
    }

    /// Concatenates two `StrId`s while preserving lone surrogates (and pairing
    /// adjacent high+low surrogates into well-formed UTF-8). Well-formed concats
    /// of `< 32` bytes use a stack buffer: inline in the string slot up to
    /// `INLINE_STR_MAX` bytes (no allocation), else one; `>= 32` bytes build
    /// an O(1) Rope.
    pub(crate) fn concat_str_ids(&mut self, a: StrId, b: StrId) -> JsResult<JsValue> {
        let a_len = self.heap.str_entry(a).byte_len();
        if a_len == 0 {
            return Ok(JsValue::from_str_id(b));
        }
        let b_len = self.heap.str_entry(b).byte_len();
        if b_len == 0 {
            return Ok(JsValue::from_str_id(a));
        }
        if !self.heap.is_ill_formed(a) && !self.heap.is_ill_formed(b) {
            let total = a_len.saturating_add(b_len);
            self.check_string_len(total)?;
            // Adjacent expressions can repeat both halves of a join.
            // These weak entries expire before the next collection.
            for (left, right, id) in self.heap.recent_joins.into_iter().flatten() {
                if (left, right) == (a, b) { return Ok(JsValue::from_str_id(id)); }
            }
            let a_u16 = self.heap.str_entry(a).utf16_len();
            let b_u16 = self.heap.str_entry(b).utf16_len();
            let ascii = self.heap.str_entry(a).is_ascii() && self.heap.str_entry(b).is_ascii();
            let id = if total >= crate::js_string::ROPE_MIN_BYTES && total <= u32::MAX as usize {
                self.heap.alloc_rope(a, b, total as u32, (a_u16 + b_u16) as u32, ascii, a_len.min(b_len))
            } else if let Some(id) = self.heap.concat_inline(a, b) {
                id
            } else {
                let mut buf = [0u8; crate::js_string::ROPE_MIN_BYTES];
                buf[..a_len].copy_from_slice(self.heap.str_bytes(a));
                buf[a_len..total].copy_from_slice(self.heap.str_bytes(b));
                let s = std::str::from_utf8(&buf[..total]).expect("valid utf8 concat");
                self.heap.alloc_str_meta(s, (a_u16 + b_u16) as u32, ascii)
            };
            self.heap.recent_joins[1] = self.heap.recent_joins[0];
            self.heap.recent_joins[0] = Some((a, b, id));
            return Ok(JsValue::from_str_id(id));
        }
        let len = self.js_str(a).utf16_len().saturating_add(self.js_str(b).utf16_len());
        self.check_string_len(len.saturating_mul(2))?;
        let mut units = Vec::with_capacity(len);
        self.js_str(a).push_to_utf16(&mut units);
        self.js_str(b).push_to_utf16(&mut units);
        Ok(self.new_string_utf16(&units))
    }
}

impl JsContext<'_> {
    /// `ToString(v)` returning the `StrId` without losing lone surrogates.
    pub fn to_str_id(&mut self, v: JsValue) -> JsResult<StrId> {
        if let Some(id) = v.as_str_id() {
            return Ok(id);
        }
        let sv = self.to_string_value(v)?;
        Ok(sv.as_str_id().expect("to_string_value returns string"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_joins_are_weak_across_collection() {
        let mut rt = crate::JsRuntime::new();
        rt.with_context(None, |cx| {
            let a = cx.vm.heap.alloc_str("a long string that will become a rope");
            let b = cx.vm.heap.alloc_str(" suffix");
            cx.root(JsValue::from_str_id(a));
            cx.root(JsValue::from_str_id(b));
            let joined = cx.vm.concat_str_ids(a, b)?;
            assert_eq!(cx.vm.concat_str_ids(a, b)?, joined);
            cx.collect_garbage();
            assert!(cx.vm.heap.recent_joins.iter().all(Option::is_none));
            let fresh = cx.vm.concat_str_ids(a, b)?.as_str_id().unwrap();
            assert_eq!(cx.vm.str_of(fresh), "a long string that will become a rope suffix");
            Ok(())
        }).unwrap();
    }

    #[test]
    fn utf16_builder_pairs_and_preserves_lone_surrogates() {
        let mut b = Utf16Builder::new();
        b.push_code_point(0xD83D);
        b.push_code_point(0xDCA9);
        assert_eq!(b.finish(), LiteralStr::Utf8(Rc::from("💩")));

        let mut b = Utf16Builder::new();
        b.push_char('a');
        b.push_code_point(0xD800);
        b.push_char('b');
        assert_eq!(b.finish(), LiteralStr::Utf16(Rc::from(&[b'a' as u16, 0xD800, b'b' as u16][..])));

        assert!(is_well_formed_utf16(&[0xD83D, 0xDCA9]));
        assert!(!is_well_formed_utf16(&[0xD83D]));
        assert!(!is_well_formed_utf16(&[0xDCA9]));
        assert!(!is_well_formed_utf16(&[0xDCA9, 0xD83D]));
    }
}
