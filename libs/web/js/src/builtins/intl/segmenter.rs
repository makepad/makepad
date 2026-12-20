//! `Intl.Segmenter` (ECMA-402 §19): pure-Rust UAX #29 grapheme, word, and sentence
//! segmentation with UTF-16 code unit indexing (`Segments`, `%SegmentIteratorPrototype%`).

use super::locale_tag::resolve_locale;
use super::{alloc_intl, get_option, record, this_data, IntlData, SEGMENTER, SEGMENTS, SEGMENT_ITER};
use crate::atom::Atom;
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId, StrId};
use crate::vm::{JsContext, Vm};
use crate::wtf16::JsStr;
use std::rc::Rc;

#[derive(Clone)]
pub struct Segmenter {
    pub locale: String,
    pub granularity: &'static str,
}

#[derive(Clone, Debug)]
pub(crate) struct SegmentSpan {
    /// UTF-8 byte start and end in `input`; unused when it is ill-formed.
    pub byte_start: u32,
    pub byte_end: u32,
    /// UTF-16 code unit start and end in `input`.
    pub utf16_start: u32,
    pub utf16_end: u32,
    pub is_word_like: bool,
}

#[derive(Clone)]
pub struct SegmentsData {
    pub granularity: &'static str,
    /// The segmented string. Every segment data object has it as `input`.
    pub input: StrId,
    pub(crate) spans: Rc<[SegmentSpan]>,
}

#[derive(Clone)]
pub struct SegmentIteratorData {
    pub granularity: &'static str,
    pub input: StrId,
    pub(crate) spans: Rc<[SegmentSpan]>,
    pub cursor: usize,
}

pub(super) fn install(vm: &mut Vm, intl: ObjId) {
    let proto = super::install_ctor::<SEGMENTER>(vm, intl, 0);
    methods(vm, proto, &[("segment", 1, segment_method), ("resolvedOptions", 0, resolved_options)]);
    vm.define_tag(proto, "Intl.Segmenter");

    // %SegmentsPrototype%
    let segs_proto = vm.new_object();
    vm.realm.intl_protos[SEGMENTS] = segs_proto;
    methods(vm, segs_proto, &[("containing", 1, segments_containing)]);
    let iter_fn = vm.new_native_fn("[Symbol.iterator]", 0, segments_iterator, false);
    vm.define_value(segs_proto, Atom::SYM_ITERATOR, JsValue::from_obj(iter_fn), PropFlags::HIDDEN);

    // %SegmentIteratorPrototype% inherits from %IteratorPrototype%
    let iter_proto = vm.alloc_object(Some(vm.realm.iterator_proto), ObjectKind::Ordinary);
    vm.realm.intl_protos[SEGMENT_ITER] = iter_proto;
    methods(vm, iter_proto, &[("next", 0, segment_iter_next)]);
    vm.define_tag(iter_proto, "Segmenter String Iterator");
}

pub(super) fn options(cx: &mut JsContext<'_>, requested: &[String], o: Option<ObjId>) -> JsResult<Segmenter> {
    let granularity =
        get_option(cx, o, "granularity", &["grapheme", "word", "sentence"], Some("grapheme"))?.unwrap();

    let res = resolve_locale(cx.vm.default_locale, requested, &[]);
    Ok(Segmenter { locale: res.locale, granularity })
}

fn resolved_options(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Segmenter(seg) = this_data(cx, this, SEGMENTER)? else { unreachable!() };
    let props = [
        ("locale", cx.vm.new_string(&seg.locale)),
        ("granularity", cx.vm.new_string(seg.granularity)),
    ];
    Ok(record(cx.vm, &props))
}

fn segment_method(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Segmenter(seg) = this_data(cx, this, SEGMENTER)? else { unreachable!() };
    let str_id = cx.to_str_id(arg(args, 0))?;
    cx.root(JsValue::from_str_id(str_id));
    // One segment per unit at most.
    let units = cx.vm.heap.str_entry(str_id).utf16_len();
    cx.reserve_alloc(units.saturating_mul(std::mem::size_of::<SegmentSpan>()), "Invalid string length")?;
    cx.vm.charge_fuel(units as u64 / 8 + 1)?;
    let spans = match cx.vm.js_str(str_id) {
        JsStr::Utf16(units) => compute_segments_u16(units, seg.granularity),
        JsStr::Utf8(text) => compute_segments(text, seg.granularity),
    };
    cx.vm.heap.note_alloc(std::mem::size_of_val(&spans[..]));
    let data = IntlData::Segments(SegmentsData {
        granularity: seg.granularity,
        input: str_id,
        spans: spans.into(),
    });
    let proto = cx.vm.realm.intl_protos[SEGMENTS];
    Ok(JsValue::from_obj(alloc_intl(cx.vm, proto, data)))
}

/// O(the segment), whatever the length of `input`.
fn make_segment_data(vm: &mut Vm, granularity: &str, input: StrId, span: &SegmentSpan) -> JsValue {
    let seg_str = if let Some(units) = vm.heap.ill_formed.get(&input.0).cloned() {
        vm.new_string_utf16(&units[span.utf16_start as usize..span.utf16_end as usize])
    } else {
        let text = vm.heap.str_buf(input);
        vm.new_string(&text[span.byte_start as usize..span.byte_end as usize])
    };
    let inp_val = JsValue::from_str_id(input);
    let idx_val = JsValue::from_f64(span.utf16_start as f64);
    if granularity == "word" {
        record(
            vm,
            &[
                ("segment", seg_str),
                ("index", idx_val),
                ("input", inp_val),
                ("isWordLike", JsValue::from_bool(span.is_word_like)),
            ],
        )
    } else {
        record(vm, &[("segment", seg_str), ("index", idx_val), ("input", inp_val)])
    }
}

fn segments_containing(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Segments(segs) = this_data(cx, this, SEGMENTS)? else { unreachable!() };
    let n = cx.to_integer(arg(args, 0))?;
    if !n.is_finite() || n < 0.0 || n >= cx.vm.heap.str_entry(segs.input).utf16_len() as f64 {
        return Ok(JsValue::UNDEFINED);
    }
    let idx = n as u32;
    let pos = segs.spans.partition_point(|s| s.utf16_end <= idx);
    let Some(span) = segs.spans.get(pos) else {
        return Ok(JsValue::UNDEFINED);
    };
    Ok(make_segment_data(cx.vm, segs.granularity, segs.input, span))
}

fn segments_iterator(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::Segments(segs) = this_data(cx, this, SEGMENTS)? else { unreachable!() };
    let data = IntlData::SegmentIterator(SegmentIteratorData {
        granularity: segs.granularity,
        input: segs.input,
        spans: segs.spans,
        cursor: 0,
    });
    let proto = cx.vm.realm.intl_protos[SEGMENT_ITER];
    Ok(JsValue::from_obj(alloc_intl(cx.vm, proto, data)))
}

fn segment_iter_next(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = super::this_id(cx, this, SEGMENT_ITER)?;
    let next_item = {
        let ObjectKind::Intl(obj) = &mut cx.vm.heap.obj_mut(id).kind else { unreachable!() };
        let IntlData::SegmentIterator(it) = &mut obj.data else { unreachable!() };
        if it.cursor >= it.spans.len() {
            None
        } else {
            let span = it.spans[it.cursor].clone();
            it.cursor += 1;
            Some((it.granularity, it.input, span))
        }
    };
    let (value, done) = match next_item {
        Some((gran, input, span)) => (make_segment_data(cx.vm, gran, input, &span), false),
        None => (JsValue::UNDEFINED, true),
    };
    Ok(record(cx.vm, &[("value", value), ("done", JsValue::from_bool(done))]))
}

/// Fallback segmentation over ill-formed UTF-16 code units (lone surrogates stay intact as 1-unit segments).
fn compute_segments_u16(units: &[u16], granularity: &str) -> Vec<SegmentSpan> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < units.len() {
        let len = if (0xD800..=0xDBFF).contains(&units[i])
            && units.get(i + 1).is_some_and(|&u| (0xDC00..=0xDFFF).contains(&u))
        {
            2
        } else {
            1
        };
        let is_word = granularity == "word"
            && len == 1
            && char::from_u32(units[i] as u32).is_some_and(|c| c.is_alphanumeric());
        spans.push(SegmentSpan {
            byte_start: 0,
            byte_end: 0,
            utf16_start: i as u32,
            utf16_end: (i + len) as u32,
            is_word_like: is_word,
        });
        i += len;
    }
    spans
}

// ============================================================================
// Pure-Rust UAX #29 Segmentation Engine (Grapheme / Word / Sentence)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gcb {
    Cr, Lf, Control, Extend, Zwj, Ri, SpacingMark, L, V, T, Lv, Lvt, ExtPict, Other,
}

fn gcb_class(c: char) -> Gcb {
    let u = c as u32;
    match u {
        0x000D => Gcb::Cr,
        0x000A => Gcb::Lf,
        0x200D => Gcb::Zwj,
        0x1F1E6..=0x1F1FF => Gcb::Ri,
        0x0000..=0x0009 | 0x000B..=0x000C | 0x000E..=0x001F | 0x007F..=0x009F | 0x00AD
        | 0x061C | 0x200B | 0x200E..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F | 0xFEFF => Gcb::Control,
        // Hangul Jamo & Syllables
        0x1100..=0x115F | 0xA960..=0xA97C => Gcb::L,
        0x1160..=0x11A7 | 0xD7B0..=0xD7C6 => Gcb::V,
        0x11A8..=0x11FF | 0xD7CB..=0xD7FB => Gcb::T,
        0xAC00..=0xD7A3 => {
            if (u - 0xAC00) % 28 == 0 { Gcb::Lv } else { Gcb::Lvt }
        }
        // Combining marks, variation selectors, skin-tone modifiers, Indic viramas & vowel signs
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2
        | 0x05C4..=0x05C5 | 0x05C7 | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670
        | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8 | 0x06EA..=0x06ED
        | 0x0900..=0x0902 | 0x093A | 0x093C | 0x0941..=0x0948 | 0x094D | 0x0951..=0x0957
        | 0x0962..=0x0963 | 0x0981 | 0x09BC | 0x09BE | 0x09C1..=0x09C4 | 0x09CD | 0x09D7
        | 0x0B82 | 0x0BBE | 0x0BC0 | 0x0BCD | 0x0BD7 | 0x0C00 | 0x0C3E..=0x0C40
        | 0x0C46..=0x0C48 | 0x0C4A..=0x0C4D | 0x0C55..=0x0C56 | 0x0E31 | 0x0E34..=0x0E3A
        | 0x0E47..=0x0E4E | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200C | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0xFF9E..=0xFF9F | 0x1F3FB..=0x1F3FF
        | 0xE0020..=0xE007F | 0xE0100..=0xE01EF => Gcb::Extend,
        // Common Indic SpacingMarks
        0x0903 | 0x093B | 0x093E..=0x0940 | 0x0949..=0x094C | 0x094E..=0x094F
        | 0x0982..=0x0983 | 0x09BF..=0x09C0 | 0x09C7..=0x09C8 | 0x09CB..=0x09CC
        | 0x0BBF | 0x0BC1..=0x0BC2 | 0x0BC6..=0x0BC8 | 0x0BCA..=0x0BCC
        | 0x0C01..=0x0C03 | 0x0C41..=0x0C44 | 0x0E33 => Gcb::SpacingMark,
        // Extended Pictographic (emoji blocks)
        0x2600..=0x27BF | 0x1F000..=0x1FAFF => Gcb::ExtPict,
        _ => Gcb::Other,
    }
}

/// The (byte, UTF-16 unit) position of every grapheme cluster boundary.
fn grapheme_boundaries(s: &str) -> Vec<(u32, u32)> {
    let mut chars = s.char_indices();
    let Some((_, first)) = chars.next() else { return Vec::new() };
    let mut bounds: Vec<(u32, u32)> = vec![(0, 0)];
    let mut u16_pos = first.len_utf16() as u32;
    let mut prev = gcb_class(first);
    let mut ri_count = usize::from(prev == Gcb::Ri);
    let mut in_ext_pict = prev == Gcb::ExtPict;

    for (byte, c) in chars {
        let curr = gcb_class(c);
        let no_break = match (prev, curr) {
            (Gcb::Cr, Gcb::Lf) => true,
            (Gcb::Cr | Gcb::Lf | Gcb::Control, _) | (_, Gcb::Cr | Gcb::Lf | Gcb::Control) => false,
            (Gcb::L, Gcb::L | Gcb::V | Gcb::Lv | Gcb::Lvt) => true,
            (Gcb::Lv | Gcb::V, Gcb::V | Gcb::T) => true,
            (Gcb::Lvt | Gcb::T, Gcb::T) => true,
            (_, Gcb::Extend | Gcb::Zwj | Gcb::SpacingMark) => true,
            (Gcb::Zwj, Gcb::ExtPict) if in_ext_pict => true,
            (Gcb::Ri, Gcb::Ri) if ri_count % 2 == 1 => true,
            _ => false,
        };
        if !no_break {
            bounds.push((byte as u32, u16_pos));
            ri_count = usize::from(curr == Gcb::Ri);
            in_ext_pict = curr == Gcb::ExtPict;
        } else {
            if curr == Gcb::Ri {
                ri_count += 1;
            } else {
                ri_count = 0;
            }
            if curr == Gcb::ExtPict {
                in_ext_pict = true;
            } else if !matches!(curr, Gcb::Extend | Gcb::Zwj) {
                in_ext_pict = false;
            }
        }
        prev = curr;
        u16_pos += c.len_utf16() as u32;
    }
    bounds.push((s.len() as u32, u16_pos));
    bounds
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wb {
    Cr, Lf, Newline, Ws, Letter, Hebrew, Katakana, Numeric, MidNumLetQ, MidLetter, MidNum, ExtendNumLet, Cjk, Other,
}

fn is_cjk(u: u32) -> bool {
    (0x3040..=0x309F).contains(&u) // Hiragana
        || (0x4E00..=0x9FFF).contains(&u) // CJK Unified
        || (0x3400..=0x4DBF).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0x0E00..=0x0E7F).contains(&u) // Thai
        || (0x0E80..=0x0EFF).contains(&u) // Lao
}

fn wb_class(c: char) -> Wb {
    let u = c as u32;
    match c {
        '\r' => Wb::Cr,
        '\n' => Wb::Lf,
        '\x0B' | '\x0C' | '\u{0085}' | '\u{2028}' | '\u{2029}' => Wb::Newline,
        '_' => Wb::ExtendNumLet,
        '\'' | '\u{2019}' | '.' => Wb::MidNumLetQ,
        ':' | '\u{00B7}' | '\u{05F4}' | '\u{2027}' => Wb::MidLetter,
        ',' | ';' => Wb::MidNum,
        _ if c.is_whitespace() => Wb::Ws,
        _ if c.is_numeric() => Wb::Numeric,
        _ if (0x30A0..=0x30FF).contains(&u) => Wb::Katakana,
        _ if (0x0590..=0x05FF).contains(&u) && c.is_alphabetic() => Wb::Hebrew,
        _ if is_cjk(u) => Wb::Cjk,
        _ if c.is_alphabetic() => Wb::Letter,
        _ => Wb::Other,
    }
}

fn is_word_like_segment(s: &str) -> bool {
    s.chars().any(|c| c.is_alphanumeric() || is_cjk(c as u32))
}

fn compute_segments(s: &str, granularity: &str) -> Vec<SegmentSpan> {
    let gbounds = grapheme_boundaries(s);
    if gbounds.is_empty() {
        return Vec::new();
    }
    if granularity == "grapheme" {
        return gbounds
            .windows(2)
            .map(|w| SegmentSpan {
                byte_start: w[0].0,
                byte_end: w[1].0,
                utf16_start: w[0].1,
                utf16_end: w[1].1,
                is_word_like: false,
            })
            .collect();
    }

    // Build grapheme cluster units with primary char class
    let clusters: Vec<(u32, u32, u32, u32, char)> = gbounds
        .windows(2)
        .map(|w| {
            let ch = s[w[0].0 as usize..].chars().next().unwrap_or(' ');
            (w[0].0, w[1].0, w[0].1, w[1].1, ch)
        })
        .collect();

    if granularity == "word" {
        let classes: Vec<Wb> = clusters.iter().map(|c| wb_class(c.4)).collect();
        let mut out = Vec::new();
        let mut start = 0usize;
        for i in 1..clusters.len() {
            let prev = classes[i - 1];
            let curr = classes[i];
            let next = classes.get(i + 1).copied();
            let prev2 = if i >= 2 { Some(classes[i - 2]) } else { None };
            let ah = |w: Wb| matches!(w, Wb::Letter | Wb::Hebrew);
            let join = match (prev, curr) {
                (Wb::Cr, Wb::Lf) => true,
                (Wb::Ws, Wb::Ws) => true,
                (a, b) if ah(a) && ah(b) => true,
                (Wb::Numeric, Wb::Numeric) => true,
                (a, Wb::Numeric) | (Wb::Numeric, a) if ah(a) => true,
                (Wb::Katakana, Wb::Katakana) => true,
                (Wb::ExtendNumLet, a) | (a, Wb::ExtendNumLet)
                    if ah(a) || matches!(a, Wb::Numeric | Wb::Katakana | Wb::ExtendNumLet) => true,
                // MidLetter / MidNumLetQ between letters (`don't`, `can't`)
                (a, Wb::MidLetter | Wb::MidNumLetQ) if ah(a) && next.is_some_and(ah) => true,
                (Wb::MidLetter | Wb::MidNumLetQ, b) if ah(b) && prev2.is_some_and(ah) => true,
                // MidNum / MidNumLetQ between digits (`3.14`, `1,000`)
                (Wb::Numeric, Wb::MidNum | Wb::MidNumLetQ) if next == Some(Wb::Numeric) => true,
                (Wb::MidNum | Wb::MidNumLetQ, Wb::Numeric) if prev2 == Some(Wb::Numeric) => true,
                _ => false,
            };
            if !join {
                let bs = clusters[start].0;
                let be = clusters[i - 1].1;
                out.push(SegmentSpan {
                    byte_start: bs,
                    byte_end: be,
                    utf16_start: clusters[start].2,
                    utf16_end: clusters[i - 1].3,
                    is_word_like: is_word_like_segment(&s[bs as usize..be as usize]),
                });
                start = i;
            }
        }
        let bs = clusters[start].0;
        let be = clusters[clusters.len() - 1].1;
        out.push(SegmentSpan {
            byte_start: bs,
            byte_end: be,
            utf16_start: clusters[start].2,
            utf16_end: clusters[clusters.len() - 1].3,
            is_word_like: is_word_like_segment(&s[bs as usize..be as usize]),
        });
        return out;
    }

    // Sentence granularity (UAX #29 SB rules)
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < clusters.len() {
        let ch = clusters[i].4;
        if ch == '\r' || ch == '\n' || ch == '\u{0085}' || ch == '\u{2028}' || ch == '\u{2029}' {
            if ch == '\r' && clusters.get(i + 1).is_some_and(|c| c.4 == '\n') {
                i += 1;
            }
            out.push(SegmentSpan {
                byte_start: clusters[start].0,
                byte_end: clusters[i].1,
                utf16_start: clusters[start].2,
                utf16_end: clusters[i].3,
                is_word_like: false,
            });
            start = i + 1;
        } else if matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | '؟') {
            // Skip repeated sentence terminators, closing quotes/parens, and trailing spaces
            let mut j = i;
            while j + 1 < clusters.len()
                && matches!(clusters[j + 1].4, '.' | '!' | '?' | '。' | '！' | '？' | '"' | '\'' | ')' | ']' | '»' | '”' | '’')
            {
                j += 1;
            }
            let after_close = j;
            while j + 1 < clusters.len() && clusters[j + 1].4.is_whitespace() && !matches!(clusters[j + 1].4, '\r' | '\n') {
                j += 1;
            }
            // Don't break inside decimal numbers (`3.14`) or `e.g.` followed directly by lower/digit without space
            let has_space = j > after_close;
            let next_ch = clusters.get(j + 1).map(|c| c.4);
            let is_cjk_term = matches!(ch, '。' | '！' | '？');
            let should_break = next_ch.is_none()
                || is_cjk_term
                || (ch != '.' && (has_space || next_ch.is_some_and(|nc| !nc.is_lowercase())))
                || (ch == '.' && has_space && next_ch.is_some_and(|nc| !nc.is_lowercase()));
            if should_break {
                out.push(SegmentSpan {
                    byte_start: clusters[start].0,
                    byte_end: clusters[j].1,
                    utf16_start: clusters[start].2,
                    utf16_end: clusters[j].3,
                    is_word_like: false,
                });
                start = j + 1;
                i = j;
            }
        }
        i += 1;
    }
    if start < clusters.len() {
        out.push(SegmentSpan {
            byte_start: clusters[start].0,
            byte_end: clusters[clusters.len() - 1].1,
            utf16_start: clusters[start].2,
            utf16_end: clusters[clusters.len() - 1].3,
            is_word_like: false,
        });
    }
    out
}
