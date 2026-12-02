//! Mutation. `Mutator::mutate` picks a base input from the pool, then stacks `1 << rng.below(5)`
//! of the operations in [`Op`]. Every operation is O(len), and the output buffer and one scratch
//! buffer are reused, so the loop does not allocate in steady state.

use crate::rng::Rng;
use crate::Generate;

const INTERESTING_8: [u8; 5] = [0, 1, 0x7f, 0x80, 0xff];
const INTERESTING_16: [u64; 5] = [0, 1, 0x7fff, 0x8000, 0xffff];
const INTERESTING_32: [u64; 8] = [0, 1, 0x7fff, 0x8000, 0xffff, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff];

/// The integer shapes a length field can have: width in bytes, and big-endian or not.
const SHAPES: [(usize, bool); 5] = [(1, false), (2, false), (2, true), (4, false), (4, true)];

/// One mutation. `Generate` is last, so it can be left out when a target has no generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// M1: flip 1, 2 or 4 adjacent bits.
    FlipBits,
    /// M2: set a byte to a random value or one of 0, 1, 0x7f, 0x80, 0xff.
    SetByte,
    /// M3: overwrite a u16 or u32, LE or BE, with a boundary value.
    Interesting,
    /// M4: add or subtract 1..=35 on a u8, u16 or u32, LE or BE.
    Arith,
    /// M5: delete a range.
    Delete,
    /// M6: insert random bytes or a run of one byte.
    Insert,
    /// M7: copy a range of the input over, or into, another place.
    Copy,
    /// M8: a prefix of this input and a suffix of another from the pool.
    Splice,
    /// M9: insert or overwrite a dictionary token.
    Dict,
    /// M10: truncate.
    Truncate,
    /// M11: push a detected length or count field to its edges.
    LengthField,
    /// M12: the target's own generator, then 0 to 2 of the others.
    Generate,
}

impl Op {
    pub const ALL: [Op; 12] = [
        Op::FlipBits,
        Op::SetByte,
        Op::Interesting,
        Op::Arith,
        Op::Delete,
        Op::Insert,
        Op::Copy,
        Op::Splice,
        Op::Dict,
        Op::Truncate,
        Op::LengthField,
        Op::Generate,
    ];
}

/// An integer in the input whose value matches the bytes that remain after it, or the distance
/// to another such field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LengthField {
    pub at: usize,
    pub width: usize,
    pub big_endian: bool,
    pub value: u64,
}

/// Mutation state that is reused between inputs.
#[derive(Default)]
pub struct Mutator {
    scratch: Vec<u8>,
    fields: Vec<LengthField>,
    starts: Vec<bool>,
}

impl Mutator {
    pub fn new() -> Mutator {
        Mutator::default()
    }

    /// Builds one input into `out`: a base from `pool` (empty when the pool is), then a stack of
    /// mutations. The result is at most `max_len` bytes.
    pub fn mutate(&mut self, rng: &mut Rng, pool: &[&[u8]], dict: &[&[u8]], max_len: usize, generate: Option<Generate>, out: &mut Vec<u8>) {
        let base = if pool.is_empty() { &[][..] } else { pool[rng.below(pool.len())] };
        self.mutate_base(rng, base, pool, dict, max_len, generate, out);
    }

    /// [`Mutator::mutate`] from a `base` the caller picked (the campaign's corpus rule); `pool`
    /// is still what splices take from.
    #[allow(clippy::too_many_arguments)]
    pub fn mutate_base(&mut self, rng: &mut Rng, base: &[u8], pool: &[&[u8]], dict: &[&[u8]], max_len: usize, generate: Option<Generate>, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(base);
        out.truncate(max_len);
        let ops = if generate.is_some() { Op::ALL.len() } else { Op::ALL.len() - 1 };
        let stack = 1usize << rng.below(5);
        for _ in 0..stack {
            let op = Op::ALL[rng.below(ops)];
            self.apply(op, rng, pool, dict, max_len, generate, out);
        }
    }

    /// Applies one mutation to `out`. An operation that does not fit the input (a bit flip on an
    /// empty input, a splice with an empty pool) leaves it unchanged.
    #[allow(clippy::too_many_arguments)]
    pub fn apply(&mut self, op: Op, rng: &mut Rng, pool: &[&[u8]], dict: &[&[u8]], max_len: usize, generate: Option<Generate>, out: &mut Vec<u8>) {
        let len = out.len();
        match op {
            Op::FlipBits => {
                if len == 0 {
                    return;
                }
                let width = [1, 2, 4][rng.below(3)];
                let bits = len * 8;
                let start = rng.below(bits);
                for bit in start..(start + width).min(bits) {
                    out[bit / 8] ^= 1 << (bit % 8);
                }
            }
            Op::SetByte => {
                if len == 0 {
                    return;
                }
                let at = rng.below(len);
                out[at] = if rng.one_in(2) { rng.byte() } else { INTERESTING_8[rng.below(INTERESTING_8.len())] };
            }
            Op::Interesting => {
                let width = if rng.one_in(2) { 2 } else { 4 };
                if len < width {
                    return;
                }
                let at = rng.below(len - width + 1);
                let value = if width == 2 { INTERESTING_16[rng.below(INTERESTING_16.len())] } else { INTERESTING_32[rng.below(INTERESTING_32.len())] };
                write_uint(out, at, width, rng.one_in(2), value);
            }
            Op::Arith => {
                let width = [1, 2, 4][rng.below(3)];
                if len < width {
                    return;
                }
                let at = rng.below(len - width + 1);
                let big_endian = rng.one_in(2);
                let delta = 1 + rng.below(35) as u64;
                let value = read_uint(out, at, width, big_endian);
                let value = if rng.one_in(2) { value.wrapping_add(delta) } else { value.wrapping_sub(delta) };
                write_uint(out, at, width, big_endian, value);
            }
            Op::Delete => {
                if len == 0 {
                    return;
                }
                let at = rng.below(len);
                let span = span(rng);
                let count = 1 + rng.below((len - at).min(span));
                out.drain(at..at + count);
            }
            Op::Insert => {
                let room = max_len.saturating_sub(len);
                if room == 0 {
                    return;
                }
                let span = span(rng);
                let count = 1 + rng.below(room.min(span));
                let at = rng.below(len + 1);
                insert_gap(out, at, count);
                if rng.one_in(2) {
                    for byte in &mut out[at..at + count] {
                        *byte = rng.byte();
                    }
                } else {
                    let byte = rng.byte();
                    out[at..at + count].fill(byte);
                }
            }
            Op::Copy => {
                if len == 0 {
                    return;
                }
                let from = rng.below(len);
                let span = span(rng);
                let count = 1 + rng.below((len - from).min(span));
                if rng.one_in(2) {
                    let to = rng.below(len);
                    let count = count.min(len - to);
                    out.copy_within(from..from + count, to);
                } else {
                    let count = count.min(max_len.saturating_sub(len));
                    if count == 0 {
                        return;
                    }
                    self.scratch.clear();
                    self.scratch.extend_from_slice(&out[from..from + count]);
                    let to = rng.below(len + 1);
                    insert_gap(out, to, count);
                    out[to..to + count].copy_from_slice(&self.scratch);
                }
            }
            Op::Splice => {
                if pool.is_empty() {
                    return;
                }
                let other = pool[rng.below(pool.len())];
                let cut = rng.below(len + 1);
                let from = rng.below(other.len() + 1);
                out.truncate(cut);
                let take = (other.len() - from).min(max_len.saturating_sub(cut));
                out.extend_from_slice(&other[from..from + take]);
            }
            Op::Dict => {
                if dict.is_empty() {
                    return;
                }
                let token = dict[rng.below(dict.len())];
                let at = rng.below(len + 1);
                if rng.one_in(2) {
                    let count = token.len().min(max_len.saturating_sub(len));
                    insert_gap(out, at, count);
                    out[at..at + count].copy_from_slice(&token[..count]);
                } else {
                    for (i, &byte) in token.iter().enumerate() {
                        if at + i < out.len() {
                            out[at + i] = byte;
                        } else if out.len() < max_len {
                            out.push(byte);
                        } else {
                            break;
                        }
                    }
                }
            }
            Op::Truncate => {
                if len == 0 {
                    return;
                }
                out.truncate(rng.below(len));
            }
            Op::LengthField => {
                find_length_fields_into(out, &mut self.fields, &mut self.starts);
                if self.fields.is_empty() {
                    return;
                }
                let field = self.fields[rng.below(self.fields.len())];
                let remaining = len - (field.at + field.width);
                let values = length_field_values(field, remaining);
                let value = values[rng.below(values.len())];
                write_uint(out, field.at, field.width, field.big_endian, value);
            }
            Op::Generate => {
                let Some(generate) = generate else {
                    return;
                };
                out.clear();
                generate(rng, out);
                out.truncate(max_len);
                for _ in 0..rng.below(3) {
                    let op = Op::ALL[rng.below(Op::ALL.len() - 1)];
                    self.apply(op, rng, pool, dict, max_len, None, out);
                }
            }
        }
        out.truncate(max_len);
    }
}

/// A range length biased to small edits: 2 to 256.
fn span(rng: &mut Rng) -> usize {
    1 << (1 + rng.below(8))
}

fn insert_gap(out: &mut Vec<u8>, at: usize, count: usize) {
    let len = out.len();
    out.resize(len + count, 0);
    out.copy_within(at..len, at + count);
}

pub(crate) fn read_uint(bytes: &[u8], at: usize, width: usize, big_endian: bool) -> u64 {
    let mut value = 0u64;
    for i in 0..width {
        let index = if big_endian { at + i } else { at + width - 1 - i };
        value = (value << 8) | bytes[index] as u64;
    }
    value
}

/// Writes the low `width` bytes of `value`.
pub(crate) fn write_uint(bytes: &mut [u8], at: usize, width: usize, big_endian: bool, value: u64) {
    for i in 0..width {
        let index = if big_endian { at + width - 1 - i } else { at + i };
        bytes[index] = (value >> (8 * i)) as u8;
    }
}

fn width_max(width: usize) -> u64 {
    if width >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * width)) - 1
    }
}

/// The values M11 writes into a length field: 0, 1, v-1, v+1, 2v, the remaining bytes plus one,
/// and the field's maximum, each kept to the field's width.
pub fn length_field_values(field: LengthField, remaining: usize) -> [u64; 7] {
    let max = width_max(field.width);
    let v = field.value;
    [0, 1, v.wrapping_sub(1) & max, v.wrapping_add(1) & max, v.wrapping_mul(2) & max, (remaining as u64).wrapping_add(1) & max, max]
}

/// Every u8, u16 or u32 (LE and BE) in `input` whose value equals the bytes that remain after it;
/// then every one whose value equals the distance from its end to the start of a field so found.
pub fn find_length_fields(input: &[u8]) -> Vec<LengthField> {
    let mut fields = Vec::new();
    let mut starts = Vec::new();
    find_length_fields_into(input, &mut fields, &mut starts);
    fields
}

fn find_length_fields_into(input: &[u8], fields: &mut Vec<LengthField>, starts: &mut Vec<bool>) {
    fields.clear();
    starts.clear();
    starts.resize(input.len() + 1, false);
    let len = input.len();
    for &(width, big_endian) in &SHAPES {
        if len < width {
            continue;
        }
        for at in 0..=len - width {
            let value = read_uint(input, at, width, big_endian);
            if value == (len - at - width) as u64 {
                fields.push(LengthField { at, width, big_endian, value });
                starts[at] = true;
            }
        }
    }
    // A first-pass field ends exactly at the input's end, so no field is found twice.
    for &(width, big_endian) in &SHAPES {
        if len < width {
            continue;
        }
        for at in 0..=len - width {
            let value = read_uint(input, at, width, big_endian);
            if value == 0 {
                continue;
            }
            let target = (at + width) as u64 + value;
            if target < len as u64 && starts[target as usize] {
                fields.push(LengthField { at, width, big_endian, value });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::input_seed;

    fn toy_generate(rng: &mut Rng, out: &mut Vec<u8>) {
        for _ in 0..rng.below(12) {
            out.push(b'a' + rng.below(26) as u8);
        }
    }

    fn run_inputs(seed: u64, max_len: usize) -> Vec<Vec<u8>> {
        let pool: [&[u8]; 3] = [b"hello world", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], &[5, 0, 1, 2, 3, 4]];
        let dict: [&[u8]; 2] = [b"TOKEN", b"\xff\xd8"];
        let mut mutator = Mutator::new();
        let mut out = Vec::new();
        (0..1000u64)
            .map(|k| {
                let mut rng = Rng::new(input_seed(seed, k));
                mutator.mutate(&mut rng, &pool, &dict, max_len, Some(toy_generate), &mut out);
                out.clone()
            })
            .collect()
    }

    #[test]
    fn mutation_is_a_function_of_seed_and_index() {
        let first = run_inputs(7, 64);
        let again = run_inputs(7, 64);
        assert_eq!(first, again, "the same seed builds the same inputs");
        let other = run_inputs(8, 64);
        assert_ne!(first, other, "another seed builds other inputs");
        assert!(first.iter().chain(other.iter()).all(|input| input.len() <= 64), "every input is at most max_len");
        let distinct: std::collections::BTreeSet<&Vec<u8>> = first.iter().collect();
        assert!(distinct.len() > 500, "the inputs vary: {} distinct of 1000", distinct.len());
    }

    #[test]
    fn length_fields_are_found_and_pushed_to_their_edges() {
        let input = [3u8, 0, b'a', b'b', b'c'];
        let fields = find_length_fields(&input);
        assert_eq!(fields, vec![LengthField { at: 0, width: 2, big_endian: false, value: 3 }], "the u16 LE length is the only field");

        let mut mutator = Mutator::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for seed in 0..200 {
            out.clear();
            out.extend_from_slice(&input);
            mutator.apply(Op::LengthField, &mut Rng::new(seed), &[], &[], 64, None, &mut out);
            seen.insert(read_uint(&out, 0, 2, false));
        }
        for value in [0, 2, 4, 0xffff] {
            assert!(seen.contains(&value), "M11 writes {value:#x} into the field; it wrote {seen:x?}");
        }
    }
}
