//! Compile-time RegExp start-byte hints and ASCII character-class bitmaps.
//!
//! All hints are sound over-approximations for `Input::Ascii`: if a match can
//! succeed at position `pos`, `matches_at` is guaranteed to return `true` and
//! `find_candidate` will never skip past `pos`.

use super::{exec::Input, CharClass, CompiledRegExp, Node, ReOp, RegExpFlags as F};

/// Read the earliest byte into the low lane on both endiannesses. A borrow
/// from a zero lane can set a later bit, but never an earlier one.
#[inline]
fn zero_lanes(word: u64) -> u64 {
    word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080
}

#[inline]
fn memchr<const TWO: bool>(hay: &[u8], a: u8, b: u8) -> Option<usize> {
    let (a8, b8) = (u64::from_le_bytes([a; 8]), u64::from_le_bytes([b; 8]));
    let mut chunks = hay.chunks_exact(8);
    for (i, chunk) in chunks.by_ref().enumerate() {
        let word = u64::from_le_bytes(chunk.try_into().unwrap());
        let mut mask = zero_lanes(word ^ a8);
        if TWO { mask |= zero_lanes(word ^ b8); }
        if mask != 0 { return Some(i * 8 + mask.trailing_zeros() as usize / 8); }
    }
    let tail = chunks.remainder();
    tail.iter().position(|&x| x == a || (TWO && x == b)).map(|i| hay.len() - tail.len() + i)
}

#[inline]
pub(super) fn memchr_u8(hay: &[u8], needle: u8) -> Option<usize> {
    memchr::<false>(hay, needle, needle)
}

#[inline]
pub(super) fn memchr2_u8(hay: &[u8], a: u8, b: u8) -> Option<usize> {
    memchr::<true>(hay, a, b)
}

/// Compare both ends of eight candidate windows at once. Ignore the case
/// bit only for letters, so punctuation cannot alias its ASCII neighbour.
pub(crate) fn find_short(hay: &[u8], lit: &[u8], fold: bool) -> Option<usize> {
    if fold { short_impl::<true>(hay, lit) } else { short_impl::<false>(hay, lit) }
}

#[inline(never)]
fn short_impl<const FOLD: bool>(hay: &[u8], lit: &[u8]) -> Option<usize> {
    let fold = FOLD;
    if lit.is_empty() { return Some(0); }
    if let &[b] = lit {
        return if fold && b.is_ascii_alphabetic() { memchr2_u8(hay,b,b^0x20) }
            else { memchr_u8(hay,b) };
    }
    let last = lit.len()-1;
    let limit = hay.len().checked_sub(last)?;
    let matches = |s: &[u8]| if fold { s.eq_ignore_ascii_case(lit) } else { s == lit };
    let ma = if fold && lit[0].is_ascii_alphabetic() { !32 } else { u8::MAX };
    let mb = if fold && lit[last].is_ascii_alphabetic() { !32 } else { u8::MAX };
    let (a,b) = (lit[0],lit[last]);
    let (heads,_) = hay[..limit].as_chunks::<16>();
    let (tails,_) = hay[last..].as_chunks::<16>();
    for (i,(h,t)) in heads.iter().zip(tails).enumerate() {
        let mut hit = false;
        for j in 0..16 {
            hit |= ((h[j]^a) & ma) | ((t[j]^b) & mb) == 0;
        }
        if hit {
            let at = i*16;
            for j in 0..16 {
                if ((h[j]^a) & ma) | ((t[j]^b) & mb) == 0
                    && (last == 1 || matches(&hay[at+j..at+j+lit.len()])) { return Some(at+j); }
            }
        }
    }
    let start = heads.len()*16;
    hay[start..].windows(lit.len()).position(matches).map(|i| start+i)
}

#[test]
fn short_literals_match_scalar_windows_at_every_alignment() {
    let text = b"\xff@a!A_\x60A!aaaaAaa@xabcDeFgH?aXA!azzzaA!AAaA";
    let needles: &[&[u8]] = &[b"A", b"!", b"a!", b"aa", b"a_a", b"aZa", b"aaa@", b"abcdefgh", b"abcDeFgH?", b"ZZ"];
    assert_eq!(find_short(text,b"",false),Some(0));
    for &lit in needles {
        for fold in [false,true] {
            for start in 0..=text.len() {
                for end in start..=text.len() {
                    let hay = &text[start..end];
                    let expected = hay.windows(lit.len()).position(|s| if fold { s.eq_ignore_ascii_case(lit) } else { s == lit });
                    assert_eq!(find_short(hay,lit,fold),expected,"{lit:?} at {start}..{end}, fold={fold}");
                }
            }
        }
    }
}

/// Required leading condition extracted from a compiled RegExp program.
#[derive(Clone, Debug, Default)]
pub enum StartHint {
    #[default]
    None,
    /// Leading non-multiline `^`: match can ONLY start at `pos == 0`.
    AnchoredStart,
    /// First consumed byte must equal `b` (`< 128`).
    AsciiByte(u8),
    /// First consumed ASCII byte must match lowercase ASCII letter `lo` (`'a'..='z'`) case-insensitively.
    AsciiByteICase(u8),
    /// First consumed bytes must exactly match this case-sensitive ASCII prefix (`len >= 2`).
    AsciiLiteral(Box<[u8]>),
    /// First consumed ASCII byte `b < 128` must have bit `b` set in `[u64; 2]`.
    AsciiBitmap([u64; 2]),
    /// As `AsciiBitmap`, or the match may also start at the input's start
    /// (`start`) or end (`end`) without consuming there: `^\s*|\s*$`.
    AsciiBitmapOrEdge { bits: [u64; 2], start: bool, end: bool },
}

impl StartHint {
    pub(crate) fn approx_bytes(&self) -> usize {
        match self {
            Self::AsciiLiteral(b) => b.len(),
            _ => 0,
        }
    }
}

#[inline]
fn set_bit(bits: &mut [u64; 2], b: u8) {
    bits[(b >> 6) as usize] |= 1u64 << (b & 63);
}

fn class_bitmap(c: &CharClass, classes: &[CharClass], icase: bool, unicode: bool) -> [u64; 2] {
    use super::CharClassBuiltin::*;
    let mut bits = [0; 2];
    // Non-ASCII ranges may fold onto ASCII. Let the full matcher handle
    // those, Unicode properties and nested sets.
    if c.set_op != super::ClassSetOp::Union || !c.nested.is_empty() || !c.props.is_empty()
        || (icase && c.ranges.iter().any(|&(_,hi)| hi >= 128)) {
        for b in 0u8..128 {
            if c.accepts(b as u32, classes, icase, unicode) { set_bit(&mut bits,b); }
        }
        return bits;
    }
    for &(lo,hi) in &c.ranges {
        for cp in lo..=hi.min(127) {
            let b = cp as u8;
            set_bit(&mut bits,b);
            if icase && b.is_ascii_alphabetic() { set_bit(&mut bits,b^0x20); }
        }
    }
    for &kind in &c.builtins {
        let mask = match kind {
            Digit | NotDigit => [ASCII_DIGITS,0],
            Word | NotWord => ASCII_WORD_BITS,
            Space | NotSpace => [(0x1f << 9) | (1 << 32),0],
        };
        let invert = matches!(kind, NotDigit | NotWord | NotSpace);
        for i in 0..2 { bits[i] |= if invert { !mask[i] } else { mask[i] }; }
    }
    if c.negated { [!bits[0],!bits[1]] } else { bits }
}

#[test]
fn compiled_classes_agree_with_unicode_matching_on_ascii() {
    for flags in ["","i","iu","iv"] {
        for pattern in [r"\d",r"\W",r"\S",r"[^\s\w]",r"[\D0-3]",r"[a-dQ-Z_]",r"[^a-z]",r"[\u017f\u212a]",r"[\x7f-\x90]"] {
            let re = super::compile(pattern,flags).unwrap();
            let ReOp::Class { idx,icase,.. } = re.ops[0] else { panic!("{pattern}") };
            for b in 0u8..128 {
                let accepted = re.classes[idx as usize].accepts(b as u32,&re.classes,icase,re.flags.unicode_mode());
                assert_eq!(has_bit(&re.op_ascii[0],b),accepted,"/{pattern}/{flags} at {b}");
            }
        }
    }
}

/// The first ASCII units accepted by a character, literal or guarded branch.
pub(crate) fn compute_op_ascii(ops: &[ReOp], classes: &[CharClass], unicode: bool, pool: &[u8]) -> Vec<[u64; 2]> {
    let mut bits: Vec<_> = ops.iter()
        .map(|&op| match op {
            ReOp::Char { ch, icase, .. } => char_bitmap(ch, icase, unicode),
            ReOp::LitAscii { off, len, backward, icase } => {
                let i = off as usize + if backward { len as usize - 1 } else { 0 };
                char_bitmap(pool[i] as u32, icase, unicode)
            }
            ReOp::Any { dot_all: true, .. } => [u64::MAX; 2],
            ReOp::Any { dot_all: false, .. } => [!((1 << b'\n') | (1 << b'\r')), u64::MAX],
            ReOp::Class { idx, icase, .. } => class_bitmap(&classes[idx as usize],classes,icase,unicode),
            _ => [0; 2],
        })
        .collect();
    // A failed first unit would only undo the intervening capture saves.
    // A zero mask leaves the normal backtracking path in place.
    for (pc, op) in ops.iter().enumerate() {
        let ReOp::Split { first, .. } = *op else { continue };
        let mut i = first as usize;
        while matches!(ops[i], ReOp::SaveStart(_) | ReOp::SaveEnd(_)) { i += 1; }
        if matches!(ops[i], ReOp::Char { backward:false, .. } | ReOp::LitAscii { backward:false, .. }
            | ReOp::Class { backward:false, .. } | ReOp::Any { backward:false, .. }) {
            bits[pc] = bits[i];
        }
    }
    bits
}

/// Whether ASCII unit `b` is in `bits`.
#[inline(always)]
pub(crate) fn has_bit(bits: &[u64; 2], b: u8) -> bool {
    bits[usize::from(b >> 6) & 1] & (1u64 << (b & 63)) != 0
}

/// The prefix of ASCII bytes in this class. For one or two excluded
/// characters, scan a word at a time until a delimiter.
#[inline]
pub(super) fn run_len(bits: &[u64; 2], hay: &[u8]) -> usize {
    let (lo,hi) = (!bits[0],!bits[1]);
    if lo | hi == 0 { return hay.len(); }
    if hay.len() >= 8 {
        if lo == 0 || hi == 0 {
            let mask = lo | hi;
            let base = if lo == 0 { 64 } else { 0 };
            let a = base + mask.trailing_zeros() as u8;
            let rest = mask & (mask-1);
            if rest == 0 { return memchr_u8(hay,a).unwrap_or(hay.len()); }
            if rest.is_power_of_two() {
                return memchr2_u8(hay,a,base+rest.trailing_zeros() as u8).unwrap_or(hay.len());
            }
        } else if lo.is_power_of_two() && hi.is_power_of_two() {
            return memchr2_u8(hay,lo.trailing_zeros() as u8,64+hi.trailing_zeros() as u8).unwrap_or(hay.len());
        }
    }
    hay.iter().position(|&b| !has_bit(bits,b)).unwrap_or(hay.len())
}

#[test]
fn class_runs_stop_at_the_first_excluded_byte() {
    let text: Vec<u8> = (0..128).map(|i| (i*61%128) as u8).collect();
    for stop in [b"".as_slice(), b"\0", b"!", b"z", b"\n\r", b"Zz", b"\0\x7f", b"a;z"] {
        let mut bits = [0;2];
        for &b in &text {
            if !stop.contains(&b) { set_bit(&mut bits,b); }
        }
        for start in 0..=text.len() {
            for n in [0,1,7,8,9,15,16,text.len()] {
                let end = (start+n).min(text.len());
                let hay = &text[start..end];
                let count = hay.iter().take_while(|b| !stop.contains(b)).count();
                assert_eq!(run_len(&bits,hay),count,"{stop:?} at {start}..{end}");
            }
        }
    }
}

fn char_bitmap(ch: u32, icase: bool, unicode: bool) -> [u64; 2] {
    let mut bits = [0u64; 2];
    if ch < 128 {
        let b = ch as u8;
        set_bit(&mut bits, b);
        if icase && b.is_ascii_alphabetic() {
            set_bit(&mut bits, b ^ 0x20);
        }
        return bits;
    }
    if icase {
        for b in 0u8..128 {
            if super::exec::equal(b as u32, ch, true, unicode) {
                set_bit(&mut bits, b);
            }
        }
    }
    bits
}

/// Where a match can start: at a unit in `bits`, at the input's start
/// (`start`) or at its end (`end`).
#[derive(Clone, Copy, Default)]
struct FirstSet { bits: [u64; 2], start: bool, end: bool }

/// The units a match entering the program at `pc` can begin with, over
/// every path to its first consumed unit; `None` when some path can match
/// (or do what this does not model) without consuming one. Zero-width
/// checks only narrow a path, so skipping them keeps the set sound.
fn first_set(ops: &[ReOp], op_ascii: &[[u64; 2]], pc: usize) -> Option<FirstSet> {
    let mut set = FirstSet::default();
    let mut seen = vec![false; ops.len()];
    let mut pending = vec![pc];
    while let Some(mut pc) = pending.pop() {
        while !std::mem::replace(seen.get_mut(pc)?, true) {
            match ops[pc] {
                ReOp::SaveStart(_)
                | ReOp::SaveEnd(_)
                | ReOp::ClearCaps { .. }
                | ReOp::SavePos(_)
                | ReOp::LoopInit { .. }
                | ReOp::WordBoundary { .. }
                | ReOp::LineStart { multiline: true } => pc += 1,
                ReOp::Jump(t) => pc = t as usize,
                ReOp::Assert { end_pc, .. } => pc = end_pc as usize,
                ReOp::LineStart { multiline: false } => { set.start = true; break; }
                ReOp::LineEnd { multiline } => {
                    // Only the end, or a line terminator under `m`.
                    if multiline { set_bit(&mut set.bits, b'\n'); set_bit(&mut set.bits, b'\r'); }
                    set.end = true;
                    break;
                }
                ReOp::Char { backward: false, .. } | ReOp::LitAscii { backward: false, .. }
                | ReOp::Any { backward: false, .. } | ReOp::Class { backward: false, .. } => {
                    let bits = op_ascii[pc];
                    set.bits = [set.bits[0] | bits[0], set.bits[1] | bits[1]];
                    break;
                }
                ReOp::Run { min, .. } | ReOp::RunPossessive { min, .. } | ReOp::RunCapture { min, .. } => {
                    // The body's first unit; with no minimum also what follows it.
                    if min == 0 { pending.push(pc + 2); }
                    pc += 1;
                }
                ReOp::Split { first, second } => {
                    pending.push(second as usize);
                    pc = first as usize;
                }
                _ => return None,
            }
        }
    }
    Some(set)
}

/// Computes a sound `StartHint` from the entry point of a compiled RegExp program.
pub(crate) fn compute_start_hint(ops: &[ReOp], op_ascii: &[[u64; 2]], pool: &[u8]) -> StartHint {
    let mut pc = 0;
    while let Some(&op) = ops.get(pc) {
        match op {
            ReOp::SaveStart(_) | ReOp::SaveEnd(_) | ReOp::ClearCaps { .. }
            | ReOp::SavePos(_) | ReOp::LoopInit { .. }
            | ReOp::WordBoundary { .. } | ReOp::LineStart { multiline: true } => pc += 1,
            ReOp::Assert { end_pc, .. } => pc = end_pc as usize,
            ReOp::LineStart { multiline: false } => return StartHint::AnchoredStart,
            ReOp::Run { min, .. } | ReOp::RunPossessive { min, .. } | ReOp::RunCapture { min, .. } if min > 0 => {
                // Only the first unit is mandatory at this offset. The
                // following instruction starts after the entire run.
                if let ReOp::Char { ch: ch @ 0..=127, icase, .. } = ops[pc + 1] {
                    let b = ch as u8;
                    return if icase && b.is_ascii_alphabetic() {
                        StartHint::AsciiByteICase(b.to_ascii_lowercase())
                    } else { StartHint::AsciiByte(b) };
                }
                return StartHint::AsciiBitmap(op_ascii[pc + 1]);
            }
            ReOp::LitAscii { off, len, backward: false, icase } => {
                let i = off as usize;
                let b = pool[i];
                if icase {
                    return if b.is_ascii_alphabetic() { StartHint::AsciiByteICase(b.to_ascii_lowercase()) }
                        else { StartHint::AsciiByte(b) };
                }
                return StartHint::AsciiLiteral(pool[i..i+usize::from(len).min(32)].into());
            }
            ReOp::Char { ch, backward: false, icase } if ch < 128 => {
                let b = ch as u8;
                if icase && b.is_ascii_alphabetic() { return StartHint::AsciiByteICase(b.to_ascii_lowercase()); }
                // A short prefix also rejects sticky misses without a search.
                let lit: Vec<_> = ops[pc..].iter().take(32).map_while(|op| match *op {
                    ReOp::Char { ch, backward: false, icase: false } if ch < 128 => Some(ch as u8),
                    _ => None,
                }).collect();
                return if lit.len() > 1 { StartHint::AsciiLiteral(lit.into_boxed_slice()) } else { StartHint::AsciiByte(b) };
            }
            ReOp::Class { .. } | ReOp::Char { .. } | ReOp::Any { .. } => {
                let bits = op_ascii[pc];
                return if bits == [u64::MAX; 2] { StartHint::None } else { StartHint::AsciiBitmap(bits) };
            }
            _ => break,
        }
    }
    match first_set(ops, op_ascii, pc) {
        Some(FirstSet { bits, .. }) if bits == [u64::MAX; 2] => StartHint::None,
        Some(FirstSet { bits, start: false, end: false }) => StartHint::AsciiBitmap(bits),
        Some(FirstSet { bits, start, end }) => StartHint::AsciiBitmapOrEdge { bits, start, end },
        None => StartHint::None,
    }
}

/// Tests whether `bytes` at `pos` satisfies `hint` (used for `/y` sticky fast reject).
#[inline]
pub(crate) fn matches_at(hint: &StartHint, bytes: &[u8], pos: usize) -> bool {
    match hint {
        StartHint::None => true,
        StartHint::AnchoredStart => pos == 0,
        StartHint::AsciiByte(b) => bytes.get(pos) == Some(b),
        StartHint::AsciiByteICase(lo) => bytes.get(pos).is_some_and(|&x| (x | 0x20) == *lo),
        StartHint::AsciiLiteral(lit) => bytes.get(pos..).is_some_and(|tail| tail.starts_with(lit)),
        StartHint::AsciiBitmap(bits) => bytes.get(pos).is_some_and(|&x| {
            let b = x as usize;
            (bits[b >> 6] & (1u64 << (b & 63))) != 0
        }),
        StartHint::AsciiBitmapOrEdge { bits, start, end } => {
            (*start && pos == 0) || (*end && pos == bytes.len()) || bytes.get(pos).is_some_and(|&x| has_bit(bits, x))
        }
    }
}

/// Finds the earliest position `>= start` in `bytes` that satisfies `hint`.
#[inline]
pub(crate) fn find_candidate(hint: &StartHint, bytes: &[u8], start: usize) -> Option<usize> {
    match hint {
        StartHint::None => (start <= bytes.len()).then_some(start),
        StartHint::AnchoredStart => (start == 0).then_some(0),
        StartHint::AsciiByte(b) => memchr_u8(bytes.get(start..)?, *b).map(|off| start + off),
        StartHint::AsciiByteICase(lo) => {
            memchr2_u8(bytes.get(start..)?, *lo, lo.to_ascii_uppercase()).map(|off| start + off)
        }
        StartHint::AsciiLiteral(lit) => find_short(bytes.get(start..)?,lit,false).map(|i| start+i),
        StartHint::AsciiBitmap(bits) => bytes
            .get(start..)?
            .iter()
            .position(|&x| {
                let b = x as usize;
                (bits[b >> 6] & (1u64 << (b & 63))) != 0
            })
            .map(|off| start + off),
        StartHint::AsciiBitmapOrEdge { bits, start: at_start, end } => {
            if *at_start && start == 0 {
                return Some(0);
            }
            let found = bytes.get(start..)?.iter().position(|&x| has_bit(bits, x)).map(|off| start + off);
            found.or((*end).then_some(bytes.len()))
        }
    }
}

/// Fast greedy `Run` loop for a single-property `\p{...}` / `\P{...}` class:
/// hoists the Unicode inversion list out of the loop and caches the last
/// matched interval `(lo, hi)` so sequential ranges avoid binary search.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_run_single_prop(
    re: &super::CompiledRegExp,
    body: ReOp,
    input: &super::exec::Input<'_>,
    unicode: bool,
    mut pos: usize,
    min: u32,
    max: u32,
    fuel: &mut u64,
) -> Result<Option<(u32, usize, usize)>, super::exec::ExecError> {
    let ReOp::Class { idx, backward: false, icase: false } = body else { return Ok(None) };
    let cc = &re.classes[idx as usize];
    if cc.set_op != super::ClassSetOp::Union
        || !cc.ranges.is_empty()
        || !cc.builtins.is_empty()
        || !cc.nested.is_empty()
        || cc.props.len() != 1
    {
        return Ok(None);
    }
    let (prop, prop_neg) = cc.props[0];
    let want_in = !(prop_neg ^ cc.negated);
    let bounds = prop.bounds();
    let mut count = 0u32;
    let mut floor = pos;
    let (mut cur_lo, mut cur_hi, mut cur_ok) = (1u32, 0u32, false);
    while count < max {
        *fuel = fuel.checked_sub(1).ok_or(super::exec::ExecError::BudgetExceeded)?;
        let Some((cp, next)) = input.read(pos, false, unicode) else {
            break;
        };
        let ok = if cp >= cur_lo && cp < cur_hi {
            cur_ok
        } else {
            let i = bounds.partition_point(|&b| b <= cp);
            cur_lo = if i == 0 { 0 } else { bounds[i - 1] };
            cur_hi = bounds.get(i).copied().unwrap_or(u32::MAX);
            cur_ok = (i % 2 == 1) == want_in;
            cur_ok
        };
        if !ok {
            break;
        }
        pos = next;
        count += 1;
        if count == min {
            floor = pos;
        }
    }
    Ok(Some((count, floor, pos)))
}

/// UTF-16 widths. Saturation of the upper bound means unbounded.
#[derive(Clone, Copy, Default)]
struct Width { min: usize, max: usize }

/// Outside assertions the cursor moves only forward. A mandatory absolute
/// anchor anywhere in a sequence therefore constrains the whole match.
#[derive(Default)]
struct Extent { width: Width, start: bool, end: bool }

#[derive(Default)]
struct LiteralRun<'a> {
    nodes: &'a [Node],
    offset: Width,
    fold: bool,
}

/// Walk the syntax tree once. Alternatives contribute their range of widths
/// but no literal. Only a mandatory first iteration can supply a literal.
fn measure<'a>(node: &'a Node, flags: F, offset: Width, required: bool, best: &mut LiteralRun<'a>) -> Extent {
    let unicode = flags.unicode_mode();
    let fold = flags.has(F::IGNORE_CASE);
    match node {
        Node::Seq(nodes) => {
            let mut out = Extent::default();
            let mut run = 0;
            let mut start = offset;
            for (i, n) in nodes.iter().enumerate() {
                let at = Width { min: offset.min.saturating_add(out.width.min), max: offset.max.saturating_add(out.width.max) };
                if required && matches!(n, Node::Char(c) if !fold || *c < 128) {
                    if run == 0 { start = at; }
                    run += 1;
                    if run > best.nodes.len() {
                        *best = LiteralRun { nodes: &nodes[i+1-run..=i], offset: start, fold };
                    }
                } else { run = 0; }
                let part = measure(n, flags, at, required, best);
                out.width.min = out.width.min.saturating_add(part.width.min);
                out.width.max = out.width.max.saturating_add(part.width.max);
                out.start |= part.start;
                out.end |= part.end;
            }
            out
        }
        Node::Alt(branches) => {
            let mut out = Extent { width: Width { min: usize::MAX, max: 0 }, start: true, end: true };
            for n in branches {
                let part = measure(n, flags, offset, false, best);
                out.width.min = out.width.min.min(part.width.min);
                out.width.max = out.width.max.max(part.width.max);
                out.start &= part.start;
                out.end &= part.end;
            }
            out
        }
        Node::Repeat { body, min, max, .. } => {
            let w = measure(body, flags, offset, required && *min > 0, best);
            Extent {
                width: Width {
                    min: w.width.min.saturating_mul(*min as usize),
                    max: w.width.max.saturating_mul(max.map_or(usize::MAX, |m| m as usize)),
                },
                start: *min != 0 && w.start, end: *min != 0 && w.end,
            }
        }
        Node::Group(_, n) => measure(n, flags, offset, required, best),
        Node::Modifiers { add, remove, body } => measure(body, F((flags.0 | add) & !remove), offset, required, best),
        Node::Anchor(c) if !flags.has(F::MULTILINE) => Extent { start: *c == '^', end: *c == '$', ..Extent::default() },
        Node::Anchor(_) | Node::Assert { .. } => Extent::default(),
        Node::Strings(_) | Node::Ref(_) => Extent { width: Width { min: 0, max: usize::MAX }, ..Extent::default() },
        Node::Char(ch) if !fold || *ch < 128 => {
            let units = if *ch > 0xffff { 2 } else { 1 };
            Extent { width: Width { min: units, max: units }, ..Extent::default() }
        }
        Node::Char(_) | Node::Class(_) | Node::Dot => Extent {
            width: Width { min: 1, max: if unicode { 2 } else { 1 } }, ..Extent::default()
        },
    }
}

#[derive(Clone, Debug)]
enum Needle {
    Ascii(Box<[u8]>),
    Wide(Box<[u16]>),
}

#[derive(Clone, Debug)]
pub(crate) struct RequiredLiteral {
    units: Needle,
    min: usize,
    max: usize,
    fold: bool,
    /// Unicode folding can map long s and the Kelvin sign to ASCII.
    folds_wide: bool,
    /// Horspool shifts indexed by the low seven bits. Collisions can only
    /// shorten a shift. Short needles use a one- or two-unit scan.
    shifts: Option<Box<[u8; 128]>>,
}

pub(super) fn required_literal(tree: &Node, flags: F) -> (Option<RequiredLiteral>, bool, Option<usize>) {
    let mut run = LiteralRun::default();
    let extent = measure(tree, flags, Width::default(), true, &mut run);
    let end = (extent.end && extent.width.max != usize::MAX).then_some(extent.width.max);
    (build_literal(run), extent.start, end)
}

fn build_literal(run: LiteralRun<'_>) -> Option<RequiredLiteral> {
    if run.nodes.is_empty() { return None; }
    let mut units = Vec::new();
    for n in run.nodes {
        let Node::Char(ch) = *n else { unreachable!() };
        if ch > 0xffff {
            units.extend_from_slice(char::from_u32(ch)?.encode_utf16(&mut [0; 2]));
        } else {
            units.push(if run.fold { (ch as u8).to_ascii_lowercase() as u16 } else { ch as u16 });
        }
        // A prefix suffices. Bound comparisons per probe and store shifts in a byte.
        if units.len() >= u8::MAX as usize - 1 { break; }
    }
    let shifts = (units.len() >= 3).then(|| {
        let mut table = Box::new([units.len() as u8; 128]);
        let last = units.len() - 1;
        for (i, &u) in units[..last].iter().enumerate() {
            table[(u & 127) as usize] = (last - i) as u8;
            if run.fold { table[(u as u8).to_ascii_uppercase() as usize] = (last - i) as u8; }
        }
        table
    });
    let folds_wide = run.fold && units.iter().any(|&u| u == b'k' as u16 || u == b's' as u16);
    let units = if units.iter().all(|&u| u < 128) {
        Needle::Ascii(units.into_iter().map(|u| u as u8).collect())
    } else { Needle::Wide(units.into_boxed_slice()) };
    Some(RequiredLiteral { units, min: run.offset.min, max: run.offset.max, fold: run.fold, folds_wide, shifts })
}

impl RequiredLiteral {
    pub(crate) fn approx_bytes(&self) -> usize {
        let size = match &self.units { Needle::Ascii(s) => s.len(), Needle::Wide(u) => u.len() * 2 };
        size + self.shifts.as_ref().map_or(0, |_| 128)
    }

    pub(crate) fn matches_prefix(&self, bytes: &[u8]) -> bool {
        if self.min != 0 || self.max != 0 { return true; }
        let Needle::Ascii(lit) = &self.units else { return false };
        bytes.get(..lit.len()).is_some_and(|s| if self.fold { s.eq_ignore_ascii_case(lit) } else { s == &**lit })
    }

    fn find_bytes(&self, hay: &[u8]) -> Option<usize> {
        let Needle::Ascii(lit) = &self.units else { return None };
        if lit.len() <= 8 { return find_short(hay,lit,self.fold); }
        let last = lit.len()-1;
        let limit = hay.len().checked_sub(last)?;
        let mut at = 0;
        // Both cases share the same shift. Only a matching tail byte
        // needs a comparison of the rest of the window.
        let shifts = self.shifts.as_ref()?;
        let tail = lit[last];
        let other = if self.fold { tail.to_ascii_uppercase() } else { tail };
        while at < limit {
            let c = hay[at+last];
            if c == tail || c == other {
                let prefix = &hay[at..at+last];
                let same = if self.fold { prefix.eq_ignore_ascii_case(&lit[..last]) } else { prefix == &lit[..last] };
                if same { return Some(at); }
            }
            at += shifts[(c & 127) as usize] as usize;
        }
        None
    }

    fn find_wide<T: Copy + Into<u16>>(&self, hay: &[u16], lit: &[T], unicode: bool) -> Option<usize> {
        let fold = |u: u16| match u {
            c if !self.fold => c,
            c @ 0..=127 => (c as u8).to_ascii_lowercase() as u16,
            // The only non-ASCII characters folding to ASCII in Unicode mode.
            0x17f if unicode => b's' as u16,
            0x212a if unicode => b'k' as u16,
            c => c,
        };
        let last = lit.len()-1;
        let limit = hay.len().checked_sub(last)?;
        let mut at = 0;
        if let Some(shifts) = &self.shifts {
            while at < limit {
                let c = fold(hay[at + last]);
                if c == lit[last].into() && hay[at..at+last].iter().copied().map(fold).eq(lit[..last].iter().copied().map(Into::into)) {
                    return Some(at);
                }
                at += shifts[(c & 127) as usize] as usize;
            }
        } else {
            while at < limit {
                at += hay[at..limit].iter().position(|&c| fold(c) == lit[0].into())?;
                if last == 0 || fold(hay[at+1]) == lit[1].into() {
                    return Some(at);
                }
                at += 1;
            }
        }
        None
    }

    /// Before decoding a wide UTF-8 input, an absent ASCII needle can
    /// rule out the whole match. Unicode folding can cross that boundary.
    pub(crate) fn absent_from_utf8(&self, text: &str, unicode: bool) -> bool {
        !(unicode && self.folds_wide) && matches!(self.units, Needle::Ascii(_))
            && self.find_bytes(text.as_bytes()).is_none()
    }

    /// Keep the next occurrence across retries, even for an unbounded prefix.
    pub(crate) fn skip(&self, input: &Input, start: usize, found: &mut Option<usize>, unicode: bool) -> Option<usize> {
        let from = start.checked_add(self.min)?;
        let at = match *found {
            Some(at) if at >= from => at,
            _ => {
                let at = from + match input {
                    Input::Ascii(s) => self.find_bytes(s.as_bytes().get(from..)?),
                    Input::Utf16(u) => match &self.units {
                        Needle::Ascii(lit) => self.find_wide(u.get(from..)?, lit, unicode),
                        Needle::Wide(lit) => self.find_wide(u.get(from..)?, lit, unicode),
                    },
                }?;
                *found = Some(at);
                at
            }
        };
        let pos = at.saturating_sub(self.max).max(start);
        let inside = unicode && pos > start && matches!(input.unit(pos), Some(0xdc00..=0xdfff))
            && matches!(input.unit(pos-1), Some(0xd800..=0xdbff));
        Some(pos - usize::from(inside))
    }
}

const ASCII_DIGITS: u64 = ((1 << 10) - 1) << b'0';
const ASCII_WORD_BITS: [u64; 2] = [
    ASCII_DIGITS,
    (((1 << 26) - 1) << (b'A' & 63)) | (1 << (b'_' & 63)) | (((1 << 26) - 1) << (b'a' & 63)),
];

#[inline]
fn word_at(bytes: &[u8], pos: usize) -> bool {
    bytes.get(pos).is_some_and(|&b| has_bit(&ASCII_WORD_BITS,b))
}

#[inline]
pub(super) fn word_boundary(bytes: &[u8], pos: usize) -> bool {
    word_at(bytes,pos.wrapping_sub(1)) != word_at(bytes,pos)
}

/// Capture-free programs with a single possible end for each successful
/// start. Literal matchers reuse the required needle and its shift table.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum FastMatcher {
    #[default]
    None,
    AnchoredLiteral { len: usize },
    Literal { len: usize, suffix: bool, wb_start: bool, wb_end: bool },
    AsciiClassRun { first: [u64; 2], rest: [u64; 2], repeat: bool, wb_start: bool, wb_end: bool },
    AsciiTrim { bits: [u64; 2], allow_empty: bool },
}

impl FastMatcher {
    pub(super) fn compile(re: &CompiledRegExp) -> Self {
        use ReOp::*;
        let unbounded = |op| match op {
            Run { min, max: u32::MAX, .. } | RunPossessive { min, max: u32::MAX } => Some(min),
            _ => None,
        };
        let single = |op| matches!(op, Char { backward: false, .. } | Class { backward: false, .. } | Any { backward: false, .. });
        if let [Split { first: 1, second: 5 }, LineStart { multiline: false }, a, left, Jump(8),
                b, right, LineEnd { multiline: false }, Match] = re.ops[..] {
            if let Some(min @ 0..=1) = unbounded(a) {
                if single(left) && single(right) && unbounded(b) == Some(min) && re.op_ascii[3] == re.op_ascii[6] {
                    return Self::AsciiTrim { bits: re.op_ascii[3], allow_empty: min == 0 };
                }
            }
        }

        let [body @ .., Match] = &re.ops[..] else { return Self::None };
        let mut body = body;
        let anchored = matches!(body.first(), Some(LineStart { multiline: false }));
        let wb_start = matches!(body.first(), Some(WordBoundary { negated: false, .. }));
        if anchored || wb_start { body = &body[1..]; }
        let wb_end = matches!(body.last(), Some(WordBoundary { negated: false, .. }));
        if wb_end { body = &body[..body.len()-1]; }
        // A final character class can be checked directly after finding
        // the literal. Keep the mask in op_ascii with the other classes.
        let suffix = matches!(body, [_, Class { backward:false, .. }]);
        let length = match body[..body.len()-usize::from(suffix)] {
            [Char { ch: 0..=127, backward: false, .. }] => 1,
            [LitAscii { len, backward: false, .. }] => usize::from(len),
            _ => 0,
        };
        if length != 0 && re.literal.as_ref().is_some_and(|lit|
            lit.min == 0 && lit.max == 0 && matches!(&lit.units, Needle::Ascii(s) if s.len() == length)) {
            if !anchored { return Self::Literal { len: length, suffix, wb_start, wb_end }; }
            if !wb_end && !suffix { return Self::AnchoredLiteral { len: length }; }
        }
        if anchored { return Self::None; }
        let masks = &re.op_ascii[usize::from(wb_start)..];
        let (first, rest, repeat) = match *body {
            [c] if single(c) => (masks[0], [0; 2], false),
            [op, c] if unbounded(op) == Some(1) && single(c) => (masks[1], masks[1], true),
            [c, op, d] if single(c) && unbounded(op) == Some(0) && single(d) && (!wb_end || wb_start) =>
                (masks[0], masks[2], true),
            _ => return Self::None,
        };
        // For a trailing boundary, no shorter prefix can work when every
        // interior pair consists of two word characters.
        if wb_end && (0..2).any(|i| (first[i] | rest[i]) & !ASCII_WORD_BITS[i] != 0) { return Self::None; }
        Self::AsciiClassRun { first, rest, repeat, wb_start, wb_end }
    }

    /// Outer None delegates to the interpreter with the original budget.
    /// Search skips, as with start hints, are free. Charge accepted runs,
    /// assertions, final Match and any retries before committing the result.
    #[inline]
    pub(super) fn exec(&self, re: &CompiledRegExp, bytes: &[u8], start: usize, sticky: bool, fuel: &mut u64)
        -> Option<Option<(usize, usize)>>
    {
        let mut left = *fuel;
        let result = match *self {
            Self::None => return None,
            Self::AnchoredLiteral { len } => {
                if start != 0 || !re.literal.as_ref()?.matches_prefix(bytes) { return Some(None); }
                left = left.checked_sub(len as u64 + 2)?;
                Some((0, len))
            }
            Self::Literal { len, suffix, wb_start, wb_end } => {
                let lit = re.literal.as_ref()?;
                let mut at = start;
                loop {
                    if sticky {
                        if !lit.matches_prefix(&bytes[at..]) {
                            // A short or folded start hint may have passed.
                            // Charge a partial sticky miss in execution order.
                            if matches_at(&re.start_hint,bytes,at) { return None; }
                            return Some(None);
                        }
                    } else {
                        let Some(i) = lit.find_bytes(&bytes[at..]) else { break None };
                        at += i;
                    }
                    if wb_start && !word_boundary(bytes, at) {
                        if sticky { return None; }
                    } else {
                        left = left.checked_sub(len as u64 + u64::from(wb_start) + u64::from(suffix))?;
                        if suffix && !bytes.get(at+len).is_some_and(|&b| has_bit(&re.op_ascii[usize::from(wb_start)+1],b)) {
                            if sticky { break None; }
                            at += 1;
                            continue;
                        }
                        let end = at + len + usize::from(suffix);
                        left = left.checked_sub(u64::from(wb_end))?;
                        if !wb_end || word_boundary(bytes, end) {
                            left = left.checked_sub(1)?;
                            break Some((at, end));
                        }
                        if sticky { break None; }
                    }
                    at += 1;
                }
            }
            Self::AsciiClassRun { first, rest, repeat, wb_start, wb_end } => {
                let mut at = start;
                loop {
                    if sticky {
                        if !bytes.get(at).is_some_and(|&b| has_bit(&first,b)) { return Some(None); }
                    } else {
                        let Some(i) = bytes[at..].iter().position(|&b| has_bit(&first,b)) else { break None };
                        at += i;
                    }
                    if wb_start {
                        // With a trailing boundary, compilation proved every
                        // accepted byte is a word character. No interior
                        // position in the same word can begin such a match.
                        let miss = if wb_end { word_at(bytes,at.wrapping_sub(1)) } else { !word_boundary(bytes,at) };
                        if miss {
                            if sticky { return None; }
                            at += 1;
                            if wb_end {
                                let Some(i) = bytes[at..].iter().position(|&b| !has_bit(&ASCII_WORD_BITS,b)) else { break None };
                                at += i;
                            }
                            continue;
                        }
                    }
                    let mut end = at + 1;
                    if repeat {
                        let n = (bytes.len()-end).min(left.min(usize::MAX as u64) as usize);
                        end += bytes[end..end+n].iter().position(|&b| !has_bit(&rest,b)).unwrap_or(n);
                    }
                    let count = (end-at) as u64;
                    left = left.checked_sub(count + 2*u64::from(repeat) + u64::from(wb_start) + u64::from(wb_end))?;
                    if !wb_end || !word_at(bytes,end) {
                        left = left.checked_sub(1)?;
                        break Some((at, end));
                    }
                    // Each give-back retries the boundary. All fail, and
                    // the interior starts either fail the leading boundary
                    // or consume a suffix of the very same run.
                    left = left.checked_sub(2*(count-1))?;
                    if sticky { break None; }
                    at = end;
                }
            }
            Self::AsciiTrim { bits, allow_empty } => {
                let limit = left.min(usize::MAX as u64) as usize;
                if start == 0 {
                    let n = bytes.len().min(limit);
                    let end = bytes[..n].iter().position(|&b| !has_bit(&bits,b)).unwrap_or(n);
                    if allow_empty || end > 0 {
                        *fuel = left.checked_sub(end as u64 + 6)?;
                        return Some(Some((0,end)));
                    }
                    // Neither mandatory first character matched at zero.
                    left = left.checked_sub(7)?;
                    if sticky { *fuel = left; return Some(None); }
                }
                let n = (bytes.len()-start).min(limit);
                let count = if sticky {
                    if !matches_at(&re.start_hint, bytes, start) { return Some(None); }
                    let len = bytes[start..start+n].iter().position(|&b| !has_bit(&bits,b)).unwrap_or(n);
                    if start+len != bytes.len() {
                        *fuel = left.checked_sub(len as u64 + 6)?;
                        return Some(None);
                    }
                    len
                } else {
                    bytes[bytes.len()-n..].iter().rev().position(|&b| !has_bit(&bits,b)).unwrap_or(n)
                };
                if count == limit { return None; }
                if allow_empty || count > 0 {
                    left = left.checked_sub(count as u64 + 7)?;
                    Some((bytes.len()-count,bytes.len()))
                } else { None }
            }
        };
        *fuel = left;
        Some(result)
    }
}
