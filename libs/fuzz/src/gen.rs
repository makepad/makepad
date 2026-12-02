//! Structure-aware generator helpers that targets use in their `generate` functions.

use crate::rng::Rng;

/// The fault a [`tlv`] run carries, chosen once per run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlvFault {
    /// Well-formed records only.
    None,
    /// A trailing record header of 1 or 2 bytes.
    ShortHeader,
    /// The last record's length is one past the end of the input.
    LenPastTail,
    /// The last record's length is 0xffff.
    LenMax,
    /// A record that repeats the previous record's tag.
    RepeatedTag,
    /// A record whose tag is not in the tag set.
    UnknownTag,
}

impl TlvFault {
    pub const ALL: [TlvFault; 6] = [TlvFault::None, TlvFault::ShortHeader, TlvFault::LenPastTail, TlvFault::LenMax, TlvFault::RepeatedTag, TlvFault::UnknownTag];
}

/// Appends a run of `(tag u8, len u16 LE, value)` records, tags drawn from `tags` (any byte when
/// it is empty), with one fault drawn from [`TlvFault::ALL`].
pub fn tlv(rng: &mut Rng, tags: &[u8], out: &mut Vec<u8>) {
    let fault = TlvFault::ALL[rng.below(TlvFault::ALL.len())];
    tlv_with(rng, tags, fault, out);
}

/// [`tlv`] with the fault chosen by the caller.
pub fn tlv_with(rng: &mut Rng, tags: &[u8], fault: TlvFault, out: &mut Vec<u8>) {
    let pick_tag = |rng: &mut Rng| if tags.is_empty() { rng.byte() } else { tags[rng.below(tags.len())] };
    let mut last_record = out.len();
    let mut last_tag = 0;
    for _ in 0..1 + rng.below(8) {
        let tag = pick_tag(rng);
        last_record = out.len();
        last_tag = tag;
        let len = rng.below(32);
        push_record(rng, tag, len, out);
    }
    match fault {
        TlvFault::None => {}
        TlvFault::ShortHeader => {
            out.push(pick_tag(rng));
            if rng.one_in(2) {
                out.push(rng.byte());
            }
        }
        TlvFault::LenPastTail => {
            let len = u16::from_le_bytes([out[last_record + 1], out[last_record + 2]]);
            out[last_record + 1..last_record + 3].copy_from_slice(&(len + 1).to_le_bytes());
        }
        TlvFault::LenMax => out[last_record + 1..last_record + 3].copy_from_slice(&0xffffu16.to_le_bytes()),
        TlvFault::RepeatedTag => {
            let len = rng.below(8);
            push_record(rng, last_tag, len, out);
        }
        TlvFault::UnknownTag => {
            let unknown = (0..=255u8).find(|tag| !tags.contains(tag)).unwrap_or_else(|| rng.byte());
            let len = rng.below(8);
            push_record(rng, unknown, len, out);
        }
    }
}

fn push_record(rng: &mut Rng, tag: u8, len: usize, out: &mut Vec<u8>) {
    out.push(tag);
    out.extend_from_slice(&(len as u16).to_le_bytes());
    for _ in 0..len {
        out.push(rng.byte());
    }
}

/// Appends `depth` copies of `open`, then `leaf`, then `depth` copies of `close`.
pub fn nest(open: &[u8], close: &[u8], leaf: &[u8], depth: usize, out: &mut Vec<u8>) {
    out.reserve((open.len() + close.len()) * depth + leaf.len());
    for _ in 0..depth {
        out.extend_from_slice(open);
    }
    out.extend_from_slice(leaf);
    for _ in 0..depth {
        out.extend_from_slice(close);
    }
}

/// Appends `n` copies of `unit`.
pub fn chain(unit: &[u8], n: usize, out: &mut Vec<u8>) {
    out.reserve(unit.len() * n);
    for _ in 0..n {
        out.extend_from_slice(unit);
    }
}

/// A grammar symbol: terminal bytes, or the index of a rule.
#[derive(Clone, Copy, Debug)]
pub enum Sym {
    T(&'static [u8]),
    N(usize),
}

/// One grammar rule: its alternatives. `alts[0]` is the rule's way out: once the budget is spent
/// every rule expands its `alts[0]`, so a table is valid only when the `alts[0]` chains reach
/// terminals.
#[derive(Clone, Copy, Debug)]
pub struct Rule {
    pub alts: &'static [&'static [Sym]],
}

/// Expands rule 0 into `out`. Each rule expansion spends one unit of `budget`; after that every
/// rule takes `alts[0]`. Expansion uses an explicit stack, so a deep grammar cannot overflow the
/// thread's stack. A rule index out of range, or a rule with no alternatives, expands to nothing.
pub fn grammar(rng: &mut Rng, rules: &[Rule], budget: usize, out: &mut Vec<u8>) {
    let mut stack = vec![Sym::N(0)];
    let mut spent = 0usize;
    while let Some(sym) = stack.pop() {
        match sym {
            Sym::T(bytes) => out.extend_from_slice(bytes),
            Sym::N(index) => {
                let Some(rule) = rules.get(index) else { continue };
                if rule.alts.is_empty() {
                    continue;
                }
                let alt = if spent >= budget { rule.alts[0] } else { rule.alts[rng.below(rule.alts.len())] };
                spent += 1;
                stack.extend(alt.iter().rev().copied());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static EXPR: [Rule; 2] = [
        Rule { alts: &[&[Sym::N(1)], &[Sym::T(b"("), Sym::N(0), Sym::T(b")")], &[Sym::N(0), Sym::T(b"+"), Sym::N(0)], &[Sym::T(b"f("), Sym::N(0), Sym::T(b","), Sym::N(0), Sym::T(b")")]] },
        Rule { alts: &[&[Sym::T(b"1")], &[Sym::T(b"x")]] },
    ];

    fn balanced(bytes: &[u8]) -> bool {
        let mut depth = 0i64;
        for &byte in bytes {
            match byte {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            if depth < 0 {
                return false;
            }
        }
        depth == 0
    }

    #[test]
    fn generators_frame_and_terminate() {
        let tags = [1u8, 2, 3];
        for seed in 0..50 {
            let mut out = Vec::new();
            tlv_with(&mut Rng::new(seed), &tags, TlvFault::None, &mut out);
            let mut at = 0;
            while at < out.len() {
                assert!(at + 3 <= out.len(), "seed {seed}: a whole record header at {at}");
                assert!(tags.contains(&out[at]), "seed {seed}: tag {} is from the set", out[at]);
                at += 3 + u16::from_le_bytes([out[at + 1], out[at + 2]]) as usize;
            }
            assert_eq!(at, out.len(), "seed {seed}: the records end exactly at the end");
        }

        let mut nested = Vec::new();
        nest(b"(", b")", b"x", 50, &mut nested);
        assert_eq!(nested.len(), 101);
        assert!(balanced(&nested), "nest is balanced");

        for seed in 0..50 {
            let mut out = Vec::new();
            grammar(&mut Rng::new(seed), &EXPR, 100, &mut out);
            assert!(!out.is_empty(), "seed {seed}: the grammar wrote something");
            assert!(balanced(&out), "seed {seed}: {}", String::from_utf8_lossy(&out));
        }
    }
}
