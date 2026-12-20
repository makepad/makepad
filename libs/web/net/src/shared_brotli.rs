#![forbid(unsafe_code)]

//! Brotli (RFC 7932) with a raw prefix dictionary (RFC 9841), the stream inside a `dcb` body.
//!
//! A distance counts back through the output as far as `min(output, window)`, then through the
//! prefix dictionary from its end, and past that it names a word of RFC 7932's static dictionary.

use crate::NetError::{self, InvalidEncoding, ResponseTooLarge};
use brotli_decompressor::dictionary::{
    kBrotliDictionary, kBrotliDictionaryOffsetsByLength, kBrotliDictionarySizeBitsByLength,
};
use brotli_decompressor::transform::{kNumTransforms, TransformDictionaryWord};

/// The stream's bits, least significant first.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    held: u64,
    count: u32,
}

impl<'a> Bits<'a> {
    /// Holds 32 bits or more, unless the input ends first.
    fn fill(&mut self) {
        if self.count >= 32 {
            return;
        }
        let rest = &self.data[self.at..];
        let (word, len) = match rest.first_chunk::<4>() {
            Some(word) => (u32::from_le_bytes(*word), 4),
            None => (rest.iter().rev().fold(0, |word, b| word << 8 | u32::from(*b)), rest.len()),
        };
        self.held |= u64::from(word) << self.count;
        self.count += len as u32 * 8;
        self.at += len;
    }

    fn drop(&mut self, n: u32) -> Result<(), NetError> {
        self.count = self.count.checked_sub(n).ok_or(InvalidEncoding)?;
        self.held >>= n;
        Ok(())
    }

    /// The next `n` bits, 24 at most.
    fn take(&mut self, n: u32) -> Result<usize, NetError> {
        self.fill();
        let value = self.held & ((1 << n) - 1);
        self.drop(n)?;
        Ok(value as usize)
    }

    /// Skips to a byte boundary; the padding is zero.
    fn align(&mut self) -> Result<(), NetError> {
        if self.take(self.count % 8)? == 0 { Ok(()) } else { Err(InvalidEncoding) }
    }

    /// The next `n` whole bytes.
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], NetError> {
        self.align()?;
        self.at -= self.count as usize / 8;
        (self.held, self.count) = (0, 0);
        let bytes = self.data[self.at..].get(..n).ok_or(InvalidEncoding)?;
        self.at += n;
        Ok(bytes)
    }
}

const FAST_BITS: u32 = 9;
/// No code this short: decode bit by bit.
const LONG: u16 = u16::MAX;

/// A canonical prefix code of up to 15 bits.
struct Code {
    /// By the next `FAST_BITS` bits: the symbol above its 4-bit code length, or `LONG`.
    fast: [u16; 1 << FAST_BITS],
    /// How many codes have each length, and the symbols in code order.
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Code {
    /// The one symbol, coded in no bits.
    fn single(symbol: usize) -> Self {
        Self { fast: [(symbol as u16) << 4; 1 << FAST_BITS], counts: [0; 16], symbols: Vec::new() }
    }

    /// The code in which `symbols` (symbol, length) is complete.
    fn new(mut symbols: Vec<(u8, u16)>) -> Self {
        symbols.sort_unstable();
        let mut code = Self { fast: [LONG; 1 << FAST_BITS], counts: [0; 16], symbols: Vec::with_capacity(symbols.len()) };
        let (mut next, mut last) = (0u32, 0);
        for (len, symbol) in symbols {
            next <<= len - last;
            last = len;
            code.counts[usize::from(len)] += 1;
            code.symbols.push(symbol);
            if u32::from(len) <= FAST_BITS {
                let start = next.reverse_bits() >> (32 - u32::from(len));
                for slot in code.fast[start as usize..].iter_mut().step_by(1 << len) {
                    *slot = symbol << 4 | u16::from(len);
                }
            }
            next += 1;
        }
        code
    }

    fn read(&self, bits: &mut Bits) -> Result<usize, NetError> {
        bits.fill();
        let fast = self.fast[bits.held as usize & ((1 << FAST_BITS) - 1)];
        if fast != LONG {
            bits.drop(u32::from(fast & 15))?;
            return Ok(usize::from(fast >> 4));
        }
        let (mut code, mut first, mut index) = (0, 0, 0);
        for len in 1..16 {
            code = code << 1 | (bits.held >> (len - 1)) as usize & 1;
            let count = usize::from(self.counts[len]);
            if code < first + count {
                bits.drop(len as u32)?;
                return Ok(usize::from(self.symbols[index + code - first]));
            }
            index += count;
            first = (first + count) << 1;
        }
        Err(InvalidEncoding)
    }
}

/// RFC 7932 §3.4 and §3.5: a prefix code over `alphabet` symbols.
fn read_code(bits: &mut Bits, alphabet: usize) -> Result<Code, NetError> {
    const ORDER: [u16; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    let skip = bits.take(2)?;
    if skip == 1 {
        let count = bits.take(2)? + 1;
        let mut symbols = [0; 4];
        for i in 0..count {
            let symbol = bits.take(usize::BITS - (alphabet - 1).leading_zeros())?;
            if symbol >= alphabet || symbols[..i].contains(&symbol) {
                return Err(InvalidEncoding);
            }
            symbols[i] = symbol;
        }
        let lengths: &[u8] = match count {
            1 => return Ok(Code::single(symbols[0])),
            2 => &[1, 1],
            3 => &[1, 2, 2],
            _ if bits.take(1)? == 1 => &[1, 2, 3, 3],
            _ => &[2, 2, 2, 2],
        };
        return Ok(Code::new(lengths.iter().zip(symbols).map(|(len, symbol)| (*len, symbol as u16)).collect()));
    }
    let mut lengths = Vec::new();
    let mut space = 32;
    for symbol in &ORDER[skip..] {
        let len = match bits.take(2)? {
            0 => continue,
            1 => 4,
            2 => 3,
            _ if bits.take(1)? == 0 => 2,
            _ if bits.take(1)? == 0 => 1,
            _ => 5,
        };
        lengths.push((len, *symbol));
        space -= 32 >> len;
        if space <= 0 {
            break;
        }
    }
    let code = match lengths.as_slice() {
        [(_, symbol)] => Code::single(usize::from(*symbol)),
        _ if space == 0 => Code::new(lengths),
        _ => return Err(InvalidEncoding),
    };
    let mut symbols = Vec::new();
    let (mut at, mut space, mut previous) = (0, 1 << 15, 8);
    // The symbol being repeated and how often it has been so far.
    let mut repeat = (0, 0);
    while at < alphabet && space > 0 {
        let symbol = code.read(bits)?;
        let (len, run) = match symbol {
            16 | 17 => {
                let (len, extra) = if symbol == 16 { (previous, 2) } else { (0, 3) };
                let before = if repeat.0 == symbol { repeat.1 } else { 0 };
                let total = (before.max(2) - 2 << extra) + bits.take(extra)? + 3;
                repeat = (symbol, total);
                (len, total - before)
            }
            len => {
                repeat = (0, 0);
                if len != 0 {
                    previous = len;
                }
                (len, 1)
            }
        };
        if run > alphabet - at {
            return Err(InvalidEncoding);
        }
        if len != 0 {
            symbols.extend((at..at + run).map(|symbol| (len as u8, symbol as u16)));
            space -= run as i32 * (1 << 15 >> len);
        }
        at += run;
    }
    if space == 0 { Ok(Code::new(symbols)) } else { Err(InvalidEncoding) }
}

/// A count from 1 to 256 (RFC 7932 §9.2, `NBLTYPES` and `NTREES`).
fn read_count(bits: &mut Bits) -> Result<usize, NetError> {
    if bits.take(1)? == 0 {
        return Ok(1);
    }
    let n = bits.take(3)?;
    Ok((1 << n) + bits.take(n as u32)? + 1)
}

/// A value whose code `code` has `extra[code]` further bits, the first code standing for `base`.
fn read_ranged(bits: &mut Bits, extra: &[u8], code: usize, base: usize) -> Result<usize, NetError> {
    let before: usize = extra[..code].iter().map(|n| 1 << n).sum();
    Ok(base + before + bits.take(u32::from(extra[code]))?)
}

const BLOCK_EXTRA: [u8; 26] = [2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 7, 8, 9, 10, 11, 12, 13, 24];
const INSERT_EXTRA: [u8; 24] = [0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 12, 14, 24];
const COPY_EXTRA: [u8; 24] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 7, 8, 9, 10, 24];
/// Where each 64 insert-and-copy symbols start in the two tables above (RFC 7932 §5).
const COMMAND_CELLS: [(usize, usize); 11] =
    [(0, 0), (0, 8), (0, 0), (0, 8), (8, 0), (8, 8), (0, 16), (16, 0), (8, 16), (16, 8), (16, 16)];

/// The block type of one category (literals, commands or distances).
struct Blocks {
    types: usize,
    /// The codes of type and length; `None` with one type.
    codes: Option<(Code, Code)>,
    current: usize,
    previous: usize,
    left: usize,
}

impl Blocks {
    fn read(bits: &mut Bits) -> Result<Self, NetError> {
        let types = read_count(bits)?;
        let mut blocks = Self { types, codes: None, current: 0, previous: 1, left: 1 << 24 };
        if types > 1 {
            let codes = (read_code(bits, types + 2)?, read_code(bits, BLOCK_EXTRA.len())?);
            let length = codes.1.read(bits)?;
            blocks.left = read_ranged(bits, &BLOCK_EXTRA, length, 1)?;
            blocks.codes = Some(codes);
        }
        Ok(blocks)
    }

    /// The type of the next element.
    fn next(&mut self, bits: &mut Bits) -> Result<usize, NetError> {
        if self.left == 0 {
            let (types, lengths) = self.codes.as_ref().ok_or(InvalidEncoding)?;
            let next = match types.read(bits)? {
                0 => self.previous,
                1 => (self.current + 1) % self.types,
                n => n - 2,
            };
            self.previous = std::mem::replace(&mut self.current, next);
            let length = lengths.read(bits)?;
            self.left = read_ranged(bits, &BLOCK_EXTRA, length, 1)?;
        }
        self.left -= 1;
        Ok(self.current)
    }
}

/// RFC 7932 §7.3: how many trees there are, and which one each context uses.
fn read_context_map(bits: &mut Bits, size: usize) -> Result<(usize, Vec<u8>), NetError> {
    let trees = read_count(bits)?;
    if trees == 1 {
        return Ok((1, vec![0; size]));
    }
    let max_run = if bits.take(1)? == 1 { bits.take(4)? + 1 } else { 0 };
    let code = read_code(bits, trees + max_run)?;
    let mut map: Vec<u8> = Vec::with_capacity(size);
    while map.len() < size {
        match code.read(bits)? {
            0 => map.push(0),
            n if n <= max_run => {
                let run = (1 << n) + bits.take(n as u32)?;
                if run > size - map.len() {
                    return Err(InvalidEncoding);
                }
                map.resize(map.len() + run, 0);
            }
            n => map.push((n - max_run) as u8),
        }
    }
    if bits.take(1)? == 1 {
        let mut order: Vec<u8> = (0..=255).collect();
        for tree in &mut map {
            let at = usize::from(*tree);
            *tree = order[at];
            order[..=at].rotate_right(1);
        }
    }
    Ok((trees, map))
}

/// RFC 7932 §7.1: a literal's context from its block's mode and the two bytes before it.
fn literal_context(mode: usize, p1: u8, p2: u8) -> usize {
    let signed = |b: u8| match b {
        0 => 0,
        1..=15 => 1,
        16..=63 => 2,
        64..=127 => 3,
        128..=191 => 4,
        192..=239 => 5,
        240..=254 => 6,
        255 => 7,
    };
    let context = match mode {
        0 => p1 & 63,
        1 => p1 >> 2,
        2 => {
            let last = match p1 {
                b'\t' | b'\n' | b'\r' => 4,
                0..=31 | 127 => 0,
                b' ' => 8,
                b'"' | b'\'' => 16,
                b'%' => 20,
                b'(' | b'<' | b'[' | b'{' => 24,
                b')' | b'>' | b']' | b'}' => 28,
                b',' | b':' | b';' => 32,
                b'.' => 36,
                b'=' => 40,
                b'0'..=b'9' => 44,
                b'A' | b'E' | b'I' | b'O' | b'U' => 48,
                b'A'..=b'Z' => 52,
                b'a' | b'e' | b'i' | b'o' | b'u' => 56,
                b'a'..=b'z' => 60,
                33..=126 => 12,
                128..=191 => p1 & 1,
                192..=255 => 2 | p1 & 1,
            };
            last | match p2 {
                0..=32 | 127..=223 => 0,
                b'0'..=b'9' | b'A'..=b'Z' | 224..=255 => 2,
                b'a'..=b'z' => 3,
                33..=126 => 1,
            }
        }
        _ => signed(p1) << 3 | signed(p2),
    };
    usize::from(context)
}

/// Decodes `data`, compressed against `dictionary`, into at most `limit` bytes.
pub(crate) fn decode(data: &[u8], dictionary: &[u8], limit: usize) -> Result<Vec<u8>, NetError> {
    let mut bits = Bits { data, at: 0, held: 0, count: 0 };
    let window_bits = match bits.take(1)? {
        0 => 16,
        _ => match bits.take(3)? {
            0 => match bits.take(3)? {
                0 => 17,
                1 => return Err(InvalidEncoding),
                n => 8 + n,
            },
            n => 17 + n,
        },
    };
    let mut stream = Stream { dictionary, window: (1 << window_bits) - 16, recent: [4, 11, 15, 16], out: Vec::new() };
    loop {
        let last = bits.take(1)? == 1;
        if last && bits.take(1)? == 1 {
            break;
        }
        let nibbles = match bits.take(2)? {
            3 => {
                if bits.take(1)? == 1 {
                    return Err(InvalidEncoding);
                }
                let width = bits.take(2)? as u32;
                let skipped = bits.take(8 * width)?;
                if width > 1 && skipped >> (8 * (width - 1)) == 0 {
                    return Err(InvalidEncoding);
                }
                bits.bytes(if width == 0 { 0 } else { skipped + 1 })?;
                if last { break } else { continue }
            }
            n => 4 + n as u32,
        };
        let len = bits.take(4 * nibbles)?;
        if nibbles > 4 && len >> (4 * (nibbles - 1)) == 0 {
            return Err(InvalidEncoding);
        }
        let len = len + 1;
        if len > limit - stream.out.len() {
            return Err(ResponseTooLarge);
        }
        if !last && bits.take(1)? == 1 {
            stream.out.extend_from_slice(bits.bytes(len)?);
        } else {
            stream.compressed(&mut bits, len)?;
        }
        if last {
            break;
        }
    }
    bits.align()?;
    if bits.count != 0 || bits.at != data.len() {
        return Err(InvalidEncoding);
    }
    Ok(stream.out)
}

struct Stream<'a> {
    dictionary: &'a [u8],
    window: usize,
    /// The last four distances, newest first.
    recent: [usize; 4],
    out: Vec<u8>,
}

impl Stream<'_> {
    /// One compressed meta-block of `len` bytes.
    fn compressed(&mut self, bits: &mut Bits, len: usize) -> Result<(), NetError> {
        let mut literals = Blocks::read(bits)?;
        let mut commands = Blocks::read(bits)?;
        let mut distances = Blocks::read(bits)?;
        let postfix = bits.take(2)? as u32;
        let direct = bits.take(4)? << postfix;
        let modes = (0..literals.types).map(|_| bits.take(2)).collect::<Result<Vec<_>, _>>()?;
        let (literal_trees, literal_map) = read_context_map(bits, 64 * literals.types)?;
        let (distance_trees, distance_map) = read_context_map(bits, 4 * distances.types)?;
        let mut codes = |n: usize, alphabet: usize| (0..n).map(|_| read_code(bits, alphabet)).collect::<Result<Vec<_>, _>>();
        let literal_codes = codes(literal_trees, 256)?;
        let command_codes = codes(commands.types, 704)?;
        let distance_codes = codes(distance_trees, 16 + direct + (48 << postfix))?;
        let end = self.out.len() + len;
        loop {
            let symbol = command_codes[commands.next(bits)?].read(bits)?;
            let (insert, copy) = COMMAND_CELLS[symbol >> 6];
            let insert = read_ranged(bits, &INSERT_EXTRA, insert + (symbol >> 3 & 7), 0)?;
            let copy = read_ranged(bits, &COPY_EXTRA, copy + (symbol & 7), 2)?;
            if insert > end - self.out.len() {
                return Err(InvalidEncoding);
            }
            for _ in 0..insert {
                let block = literals.next(bits)?;
                let (p2, p1) = match self.out.as_slice() {
                    [.., p2, p1] => (*p2, *p1),
                    [p1] => (0, *p1),
                    [] => (0, 0),
                };
                let tree = literal_map[64 * block + literal_context(modes[block], p1, p2)];
                self.out.push(literal_codes[usize::from(tree)].read(bits)? as u8);
            }
            if self.out.len() == end {
                return Ok(());
            }
            // The first 128 symbols reuse the last distance.
            let code = if symbol < 128 {
                0
            } else {
                let tree = distance_map[4 * distances.next(bits)? + copy.min(5) - 2];
                distance_codes[usize::from(tree)].read(bits)?
            };
            let distance = self.distance(bits, code, postfix, direct)?;
            self.copy(distance, copy, code != 0, end)?;
            if self.out.len() == end {
                return Ok(());
            }
        }
    }

    /// RFC 7932 §4: the distance that `code` stands for.
    fn distance(&self, bits: &mut Bits, code: usize, postfix: u32, direct: usize) -> Result<usize, NetError> {
        if code < 16 {
            const NEAR: [isize; 6] = [-1, 1, -2, 2, -3, 3];
            let distance = match code {
                0..=3 => Some(self.recent[code]),
                4..=9 => self.recent[0].checked_add_signed(NEAR[code - 4]),
                _ => self.recent[1].checked_add_signed(NEAR[code - 10]),
            };
            return distance.filter(|d| *d > 0).ok_or(InvalidEncoding);
        }
        let Some(code) = (code - 16).checked_sub(direct) else { return Ok(code - 15) };
        let extra = 1 + (code >> (postfix + 1)) as u32;
        let offset = ((2 + (code >> postfix & 1)) << extra) - 4 + bits.take(extra)?;
        Ok((offset << postfix) + (code & ((1 << postfix) - 1)) + direct + 1)
    }

    /// Copies `len` bytes from `distance` back, or the static word it names.
    fn copy(&mut self, distance: usize, len: usize, remember: bool, end: usize) -> Result<(), NetError> {
        let room = end - self.out.len();
        let reach = self.window.min(self.out.len());
        if let Some(beyond) = distance.checked_sub(reach + self.dictionary.len() + 1) {
            if !(4..=24).contains(&len) {
                return Err(InvalidEncoding);
            }
            let index_bits = kBrotliDictionarySizeBitsByLength[len];
            let (word, transform) = (beyond & ((1 << index_bits) - 1), beyond >> index_bits);
            if transform >= kNumTransforms as usize {
                return Err(InvalidEncoding);
            }
            let word = &kBrotliDictionary[kBrotliDictionaryOffsetsByLength[len] as usize + word * len..][..len];
            // A word of 24 bytes with the longest prefix and suffix fits well inside.
            let mut changed = [0; 64];
            let len = TransformDictionaryWord(&mut changed, word, len as i32, transform as i32) as usize;
            if len > room {
                return Err(InvalidEncoding);
            }
            self.out.extend_from_slice(&changed[..len]);
            return Ok(());
        }
        if len > room {
            return Err(InvalidEncoding);
        }
        if remember {
            self.recent.rotate_right(1);
            self.recent[0] = distance;
        }
        if distance > reach {
            let start = self.dictionary.len() + reach - distance;
            self.out.extend_from_slice(self.dictionary[start..].get(..len).ok_or(InvalidEncoding)?);
        } else {
            let start = self.out.len() - distance;
            let mut left = len;
            // A copy longer than its distance repeats what it has just written.
            while left > 0 {
                let run = left.min(self.out.len() - start);
                self.out.extend_from_within(start..start + run);
                left -= run;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DICTIONARY: &[u8] = b"This is a test dictionary.\n";

    /// Bytes written as hexadecimal digits.
    fn hex(digits: &str) -> Vec<u8> {
        digits.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap()).collect()
    }

    /// Two streams of the web platform tests: one mostly literals, one mostly matches.
    fn streams() -> [(Vec<u8>, String); 2] {
        [
            (hex("a198018062a44c1ddf12848caec2ca6022076e810514c9b7c3448ebc16e0150eecc1ee34333e0d"), "This is compressed test data using a test dictionary".into()),
            (hex("a1d80a002feab65417d2631f3a7910856fb001076e414ac342b4e9b0011771947ce9af81dcdec0c8c1668834035e7f8c8e466fc948abc8712c"),
                "This is a test dictionary. ".repeat(10) + "This is additional test data that also references the test dictionary content."),
        ]
    }

    #[test]
    fn matches_reach_into_the_prefix_dictionary() {
        for (stream, text) in streams() {
            assert_eq!(decode(&stream, DICTIONARY, 1000).unwrap(), text.as_bytes());
            assert!(matches!(decode(&stream, DICTIONARY, text.len() - 1), Err(ResponseTooLarge)));
            assert_ne!(decode(&stream, b"", 1000).ok().as_deref(), Some(text.as_bytes()));
            for end in 0..stream.len() {
                assert!(decode(&stream[..end], DICTIONARY, 1000).is_err(), "cut at {end}");
            }
            assert!(decode(&[stream.as_slice(), &[0]].concat(), DICTIONARY, 1000).is_err(), "bytes after the end");
            // Damage is an error or other text, never a panic.
            for bit in 0..stream.len() * 8 {
                let mut damaged = stream.clone();
                damaged[bit / 8] ^= 1 << (bit % 8);
                let _ = decode(&damaged, DICTIONARY, 1000);
            }
        }
    }

    #[test]
    fn plain_streams_decode_as_the_ordinary_decoder_does() {
        let stream = include_bytes!("../../../brotli/brotli-decompressor/src/bin/ipsum.brotli");
        let text = include_bytes!("../../../brotli/brotli-decompressor/src/bin/ipsum.raw");
        assert!(decode(stream, b"", text.len()).unwrap() == text);
    }

    #[test]
    fn distances_past_the_window_address_the_dictionary() {
        // 1100 raw bytes in a window of 1008, then a copy from two bytes before the dictionary's
        // end. One that would run past that end is refused.
        for (copy, tail) in [(2, Some(b".\n")), (4, None)] {
            let mut bits = Writer::default();
            bits.put(0b010_0001, 7); // WBITS = 10
            bits.put(0, 1);
            bits.put(0, 2);
            bits.put(1099, 16);
            bits.put(1, 1); // uncompressed
            let mut stream = bits.finish();
            stream.extend([b'.'; 1100]);
            let mut bits = Writer::default();
            bits.put(1, 2); // last, not empty
            bits.put(0, 2);
            bits.put(copy - 1, 16);
            bits.put(0, 3); // one block type each
            bits.put(0, 2 + 4 + 2); // no postfix, no direct distances, LSB6
            bits.put(0, 2); // one literal and one distance tree
            bits.single(b'.' as u32, 8);
            bits.single(128 + copy - 2, 10); // insert none, copy `copy`
            // Distance 1010 = ((2 + 1) << 8) - 4 + extra + 1: symbol 16 + 15, 8 extra bits.
            bits.single(16 + 15, 6);
            bits.put(1010 - ((3 << 8) - 4) - 1, 8);
            stream.extend(bits.finish());
            let out = decode(&stream, DICTIONARY, 2000).ok();
            assert_eq!(out.map(|out| out[1100..].to_vec()), tail.map(|t| t.to_vec()));
        }
    }

    #[derive(Default)]
    struct Writer(Vec<bool>);

    impl Writer {
        fn put(&mut self, value: u32, count: u32) {
            self.0.extend((0..count).map(|i| value >> i & 1 == 1));
        }
        /// A prefix code of one symbol.
        fn single(&mut self, symbol: u32, width: u32) {
            self.put(1, 2);
            self.put(0, 2);
            self.put(symbol, width);
        }
        fn finish(self) -> Vec<u8> {
            self.0.chunks(8).map(|byte| byte.iter().rev().fold(0, |b, bit| b << 1 | u8::from(*bit))).collect()
        }
    }
}
