//! Compile-time RegExp start-byte hints and ASCII character-class bitmaps.
//!
//! All hints are sound over-approximations for `Input::Ascii`: if a match can
//! succeed at position `pos`, `matches_at` is guaranteed to return `true` and
//! `find_candidate` will never skip past `pos`.

use super::{CharClass, ReOp};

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

/// Precomputes `(case_sensitive, case_insensitive)` 128-bit ASCII acceptance
/// bitmaps for every `CharClass` in a compiled program.
pub(crate) fn compute_class_ascii(classes: &[CharClass], unicode: bool) -> Vec<([u64; 2], [u64; 2])> {
    classes
        .iter()
        .map(|cc| {
            let mut cs = [0u64; 2];
            let mut ci = [0u64; 2];
            for b in 0u8..128 {
                if cc.accepts(b as u32, classes, false, unicode) {
                    set_bit(&mut cs, b);
                }
                if cc.accepts(b as u32, classes, true, unicode) {
                    set_bit(&mut ci, b);
                }
            }
            (cs, ci)
        })
        .collect()
}

fn char_hint(ch: u32, icase: bool, unicode: bool) -> StartHint {
    if !icase {
        return if ch < 128 { StartHint::AsciiByte(ch as u8) } else { StartHint::AsciiBitmap([0, 0]) };
    }
    if ch < 128 {
        let b = ch as u8;
        return if b.is_ascii_alphabetic() {
            StartHint::AsciiByteICase(b.to_ascii_lowercase())
        } else {
            StartHint::AsciiByte(b)
        };
    }
    let mut bits = [0u64; 2];
    for b in 0u8..128 {
        if super::exec::equal(b as u32, ch, true, unicode) {
            set_bit(&mut bits, b);
        }
    }
    StartHint::AsciiBitmap(bits)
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

fn first_bitmap(
    ops: &[ReOp],
    class_ascii: &[([u64; 2], [u64; 2])],
    unicode: bool,
    mut pc: usize,
    depth: u8,
) -> Option<[u64; 2]> {
    if depth > 4 {
        return None;
    }
    for _ in 0..32 {
        match *ops.get(pc)? {
            ReOp::SaveStart(_)
            | ReOp::SaveEnd(_)
            | ReOp::ClearCaps { .. }
            | ReOp::SavePos(_)
            | ReOp::LoopInit { .. }
            | ReOp::WordBoundary { .. }
            | ReOp::LineStart { .. }
            | ReOp::LineEnd { .. } => pc += 1,
            ReOp::Jump(t) => pc = t as usize,
            ReOp::Assert { end_pc, .. } => pc = end_pc as usize,
            ReOp::Run { min, .. } if min >= 1 => {
                return match *ops.get(pc + 1)? {
                    ReOp::Char { ch, backward: false, icase } => Some(char_bitmap(ch, icase, unicode)),
                    ReOp::Class { idx, backward: false, icase } => {
                        let pair = class_ascii[idx as usize];
                        Some(if icase { pair.1 } else { pair.0 })
                    }
                    _ => None,
                };
            }
            ReOp::Char { ch, backward: false, icase } => return Some(char_bitmap(ch, icase, unicode)),
            ReOp::Class { idx, backward: false, icase } => {
                let pair = class_ascii[idx as usize];
                return Some(if icase { pair.1 } else { pair.0 });
            }
            ReOp::Split { first, second } => {
                let a = first_bitmap(ops, class_ascii, unicode, first as usize, depth + 1)?;
                let b = first_bitmap(ops, class_ascii, unicode, second as usize, depth + 1)?;
                return Some([a[0] | b[0], a[1] | b[1]]);
            }
            _ => return None,
        }
    }
    None
}

/// Computes a sound `StartHint` from the entry point of a compiled RegExp program.
pub(crate) fn compute_start_hint(
    ops: &[ReOp],
    class_ascii: &[([u64; 2], [u64; 2])],
    unicode: bool,
) -> StartHint {
    let mut pc = 0usize;
    for _ in 0..32 {
        let Some(&op) = ops.get(pc) else { return StartHint::None };
        match op {
            ReOp::SaveStart(_)
            | ReOp::SaveEnd(_)
            | ReOp::ClearCaps { .. }
            | ReOp::SavePos(_)
            | ReOp::LoopInit { .. }
            | ReOp::WordBoundary { .. }
            | ReOp::LineStart { multiline: true }
            | ReOp::LineEnd { .. } => pc += 1,
            ReOp::Jump(t) => pc = t as usize,
            ReOp::Assert { end_pc, .. } => pc = end_pc as usize,
            ReOp::LineStart { multiline: false } => return StartHint::AnchoredStart,
            ReOp::Run { min, .. } if min >= 1 => {
                return match ops.get(pc + 1).copied() {
                    Some(ReOp::Char { ch, backward: false, icase }) => char_hint(ch, icase, unicode),
                    Some(ReOp::Class { idx, backward: false, icase }) => {
                        let bits = if icase { class_ascii[idx as usize].1 } else { class_ascii[idx as usize].0 };
                        if bits == [u64::MAX, u64::MAX] { StartHint::None } else { StartHint::AsciiBitmap(bits) }
                    }
                    _ => StartHint::None,
                };
            }
            ReOp::Char { ch, backward: false, icase: false } if ch < 128 => {
                let mut lit = vec![ch as u8];
                let mut scan_pc = pc + 1;
                for _ in 0..64 {
                    if lit.len() >= 32 {
                        break;
                    }
                    match ops.get(scan_pc).copied() {
                        Some(ReOp::Char { ch: c2, backward: false, icase: false }) if c2 < 128 => {
                            lit.push(c2 as u8);
                            scan_pc += 1;
                        }
                        Some(ReOp::SaveStart(_) | ReOp::SaveEnd(_)) => scan_pc += 1,
                        Some(ReOp::Jump(t)) => scan_pc = t as usize,
                        _ => break,
                    }
                }
                return if lit.len() == 1 {
                    StartHint::AsciiByte(lit[0])
                } else {
                    StartHint::AsciiLiteral(lit.into_boxed_slice())
                };
            }
            ReOp::Char { ch, backward: false, icase } => return char_hint(ch, icase, unicode),
            ReOp::Class { idx, backward: false, icase } => {
                let bits = if icase { class_ascii[idx as usize].1 } else { class_ascii[idx as usize].0 };
                return if bits == [u64::MAX, u64::MAX] { StartHint::None } else { StartHint::AsciiBitmap(bits) };
            }
            ReOp::Split { .. } => {
                return match first_bitmap(ops, class_ascii, unicode, pc, 0) {
                    Some(bits) if bits != [u64::MAX, u64::MAX] => StartHint::AsciiBitmap(bits),
                    _ => StartHint::None,
                };
            }
            _ => return StartHint::None,
        }
    }
    StartHint::None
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
    }
}

/// Finds the earliest position `>= start` in `bytes` that satisfies `hint`.
#[inline]
pub(crate) fn find_candidate(hint: &StartHint, bytes: &[u8], start: usize) -> Option<usize> {
    match hint {
        StartHint::None => (start <= bytes.len()).then_some(start),
        StartHint::AnchoredStart => (start == 0).then_some(0),
        StartHint::AsciiByte(b) => bytes.get(start..)?.iter().position(|&x| x == *b).map(|off| start + off),
        StartHint::AsciiByteICase(lo) => {
            bytes.get(start..)?.iter().position(|&x| (x | 0x20) == *lo).map(|off| start + off)
        }
        StartHint::AsciiLiteral(lit) => {
            let len = lit.len();
            if start.checked_add(len).is_none_or(|end| end > bytes.len()) {
                return None;
            }
            let first = lit[0];
            let tail = &lit[1..];
            let limit = bytes.len() - tail.len();
            let mut p = start;
            while p < limit {
                let off = bytes[p..limit].iter().position(|&x| x == first)?;
                let at = p + off;
                if &bytes[at + 1..at + len] == tail {
                    return Some(at);
                }
                p = at + 1;
            }
            None
        }
        StartHint::AsciiBitmap(bits) => bytes
            .get(start..)?
            .iter()
            .position(|&x| {
                let b = x as usize;
                (bits[b >> 6] & (1u64 << (b & 63))) != 0
            })
            .map(|off| start + off),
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
