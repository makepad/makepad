//! Compression Streams with a continuous DEFLATE dictionary across writes.
#![forbid(unsafe_code)]
use crate::js_host::{arg, HostClass};
use crate::transform_stream_js::{create, Algorithm, QueueStrategy};
use makepad_fast_inflate::{Adler32, Crc32, DecompressError, ZlibCompressor};
use makepad_js::{error::JsResult, vm::Vm, JsContext, JsValue};
use std::collections::VecDeque;
use std::sync::OnceLock;

const WINDOW: usize = 1 << 15;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Format { Gzip, GzipMembers, Zlib, HttpDeflate, Raw }

pub(crate) enum Codec {
    Encode(Encoder),
    Decode(Box<Decoder>),
}

pub(crate) struct Encoder {
    format: Format,
    compressor: Box<ZlibCompressor>,
    staged: Vec<u8>,
    skip_header: usize,
    header_sent: bool,
    crc: Crc32,
    size: u32,
}

pub(crate) fn new_codec(cx: &mut JsContext, a: &[JsValue], decode: bool) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("Stream constructor requires new")); }
    let format = match &*cx.to_string(arg(a, 0))? {
        "gzip" => Format::Gzip,
        "deflate" => Format::Zlib,
        "deflate-raw" => Format::Raw,
        _ => return Err(cx.vm.type_error("Unsupported compression format")),
    };
    let (class, state) = if decode {
        (HostClass::DecompressionStream, Codec::Decode(Box::new(Decoder::new(format))))
    } else {
        (HostClass::CompressionStream, Codec::Encode(Encoder::new(format)))
    };
    create(cx, class, Algorithm::Codec(state), QueueStrategy::default(), QueueStrategy::count(0.))
}

impl Codec {
    /// One bounded output chunk. A nonempty suffix waits for readable demand.
    pub(crate) fn process(&mut self, vm: &mut Vm, chunk: Option<JsValue>, offset: usize)
        -> JsResult<(Option<JsValue>, Option<usize>)> {
        let bytes = match chunk {
            Some(v) => {
                let Some(input) = vm.as_bytes_view(v).and_then(|b| b.get(offset..)) else {
                    return Err(vm.type_error("Expected a BufferSource"));
                };
                Some(input)
            }
            None => None,
        };
        let (mut out, left) = match (self, bytes) {
            (Self::Encode(e), Some(input)) => {
                let n = input.len().min(WINDOW);
                (e.process(Some(&input[..n])), input.len() - n)
            }
            (Self::Encode(e), None) => (e.process(None), 0),
            (Self::Decode(d), Some(mut input)) => {
                let Ok(out) = d.push(&mut input) else { return Err(vm.type_error("Invalid compressed stream")); };
                (out, input.len())
            }
            (Self::Decode(d), None) => {
                d.finish().map_err(|_| vm.type_error("Truncated compressed stream"))?;
                return Ok((None, None));
            }
        };
        let next = if left > 0 { Some(offset + bytes.unwrap().len() - left) } else { None };
        if out.is_empty() { return Ok((None, next)); }
        out.shrink_to_fit();
        vm.check_alloc(out.len())?;
        Ok((Some(JsValue::from_obj(vm.new_uint8_array(out))), next))
    }
}

impl Encoder {
    fn new(format: Format) -> Self {
        Self {
            format, compressor: Box::new(ZlibCompressor::new(6)), staged: Vec::new(),
            skip_header: if format == Format::Zlib { 0 } else { 2 }, header_sent: false,
            crc: Crc32::new(), size: 0,
        }
    }

    // All three formats carry the same DEFLATE blocks. Keep the compressor's
    // zlib wrapper for deflate, or replace its two-byte header and Adler trailer.
    fn process(&mut self, bytes: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(input) = bytes {
            // The compressor prepares a 64 KiB output block on every call.
            // Coalesce tiny writes without changing its dictionary or flush.
            if self.staged.is_empty() && input.len() >= WINDOW / 2 {
                self.compressor.write(input, &mut out);
            } else {
                self.staged.extend_from_slice(input);
                if self.staged.len() >= WINDOW / 2 {
                    self.compressor.write(&self.staged, &mut out);
                    self.staged.clear();
                }
            }
            if self.format == Format::Gzip {
                self.crc.update(input);
                self.size = self.size.wrapping_add(input.len() as u32);
            }
        } else {
            if !self.staged.is_empty() { self.compressor.write(&self.staged, &mut out); }
            self.compressor.finish(&mut out);
            if self.format != Format::Zlib { out.truncate(out.len() - 4); }
        }
        let skip = self.skip_header.min(out.len());
        out.drain(..skip);
        self.skip_header -= skip;
        if self.format == Format::Gzip {
            if !self.header_sent {
                out.splice(..0, [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]);
                self.header_sent = true;
            }
            if bytes.is_none() {
                out.extend_from_slice(&self.crc.sum().to_le_bytes());
                out.extend_from_slice(&self.size.to_le_bytes());
            }
        }
        out
    }
}

// Each step commits one complete field or literal/match. Across an input
// boundary retain at most one incomplete token (15 + 5 + 15 + 13 bits).
#[derive(Clone, Copy)]
struct Bits<'a> {
    input: &'a [u8],
    word: u64,
    count: u32,
}

#[derive(Debug)]
enum Fault { NeedInput, Invalid }
use Fault::{Invalid, NeedInput};

impl Bits<'_> {
    fn read(&mut self, n: u32) -> Result<u32, Fault> {
        while self.count < n {
            let (&b, rest) = self.input.split_first().ok_or(NeedInput)?;
            self.word |= (b as u64) << self.count;
            self.count += 8;
            self.input = rest;
        }
        let value = self.word & ((1u64 << n) - 1);
        self.word >>= n;
        self.count -= n;
        Ok(value as u32)
    }

    fn align(&mut self) {
        // No lookahead past the byte containing the current field.
        self.word = 0;
        self.count = 0;
    }
}

/// Canonical Huffman codes in increasing order of length and symbol.
struct Codes {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Codes {
    fn new(lengths: &[u8], allow_single: bool) -> Result<Self, Fault> {
        let mut counts = [0; 16];
        for &len in lengths {
            if len != 0 { counts[len as usize] += 1; }
        }
        let mut slots = 1i32;
        let mut offsets = [0; 16];
        let mut total = 0;
        for i in 1..16 {
            slots = slots * 2 - counts[i] as i32;
            if slots < 0 { return Err(Invalid); }
            offsets[i] = total;
            total += counts[i] as usize;
        }
        // A literal-only block can have no distance codes at all.
        if slots != 0 && !(allow_single && total == counts[1] as usize) { return Err(Invalid); }
        let mut symbols = vec![0; total];
        for (symbol, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let offset = &mut offsets[len as usize];
                symbols[*offset] = symbol as u16;
                *offset += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn read(&self, bits: &mut Bits<'_>) -> Result<u16, Fault> {
        let (mut code, mut first, mut base) = (0, 0, 0);
        for &n in &self.counts[1..] {
            code = code * 2 + bits.read(1)?;
            if code < first + n as u32 {
                return Ok(self.symbols[base + (code - first) as usize]);
            }
            first = (first + n as u32) * 2;
            base += n as usize;
        }
        Err(Invalid)
    }
}

fn fixed_codes() -> &'static (Codes, Codes) {
    static FIXED: OnceLock<(Codes, Codes)> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut lengths = [8; 288];
        lengths[144..256].fill(9);
        lengths[256..280].fill(7);
        (Codes::new(&lengths, false).unwrap(), Codes::new(&[5; 32], false).unwrap())
    })
}

#[derive(Clone, Copy)]
enum Stage {
    Gzip(usize), ExtraLen, Extra(usize), Name, Comment, HeaderCrc, Zlib,
    Block, StoredLen, Stored(usize), Dynamic,
    CodeLengths { at: usize, count: usize, literals: usize, total: usize },
    Lengths { literals: usize, total: usize },
    Compressed, Trailer, Size, Done,
}

/// Single-pass RFC 1950/1951/1952 decoder. Compression Streams accepts a
/// single gzip member. HTTP uses the same decoder with member chaining.
pub(crate) struct Decoder {
    format: Format,
    stage: Stage,
    word: u64,
    count: u32,
    flags: u8,
    crc: Crc32,
    adler: Adler32,
    size: u32,
    last: bool,
    max_distance: usize,
    window: VecDeque<u8>,
    lengths: Vec<u8>,
    precode: Option<Codes>,
    codes: Option<(Codes, Codes)>,
}

impl Decoder {
    pub(crate) fn new(format: Format) -> Self {
        let stage = match format {
            Format::Gzip | Format::GzipMembers => Stage::Gzip(0),
            Format::Zlib | Format::HttpDeflate => Stage::Zlib,
            Format::Raw => Stage::Block,
        };
        Self {
            format, stage, word: 0, count: 0, flags: 0, crc: Crc32::new(),
            adler: Adler32::new(), size: 0, last: false, max_distance: WINDOW, window: VecDeque::new(),
            lengths: Vec::new(), precode: None, codes: None,
        }
    }

    pub(crate) fn finish(&self) -> Result<(), DecompressError> {
        if matches!(self.stage, Stage::Done) { Ok(()) } else { Err(DecompressError::BadData) }
    }

    /// Call until the input slice is empty, then supply another slice or
    /// finish. Only the 32 KiB dictionary survives between output chunks.
    pub(crate) fn push(&mut self, input: &mut &[u8]) -> Result<Vec<u8>, DecompressError> {
        let mut bits = Bits { input: *input, word: self.word, count: self.count };
        let mut out = Vec::new();
        let mut summed = false;
        loop {
            if matches!(self.stage, Stage::Done) {
                if bits.input.is_empty() { break; }
                if self.format != Format::GzipMembers { return Err(DecompressError::BadData); }
                if !out.is_empty() { break; }
                *self = Self::new(self.format);
            }
            // Finish any tokens left in the final byte, even when the caller
            // has no more input. At most eight 258-byte matches fit here.
            if !bits.input.is_empty() && out.len() > WINDOW - 8 * 258 { break; }
            // Update the rolling checksum before consuming the trailer.
            if matches!(self.stage, Stage::Trailer) && !out.is_empty() {
                self.checksum(&out);
                summed = true;
            }
            let mut cursor = bits;
            match self.step(&mut cursor, &mut out) {
                Ok(()) => bits = cursor,
                Err(Invalid) => return Err(DecompressError::BadData),
                Err(NeedInput) => {
                    for &b in bits.input {
                        bits.word |= (b as u64) << bits.count;
                        bits.count += 8;
                    }
                    bits.input = &[];
                    break;
                }
            }
        }
        self.word = bits.word;
        self.count = bits.count;
        *input = bits.input;
        if !out.is_empty() {
            if !summed { self.checksum(&out); }
            let discard = (self.window.len() + out.len()).saturating_sub(WINDOW);
            self.window.drain(..discard);
            self.window.extend(out.iter().copied());
        }
        Ok(out)
    }

    fn checksum(&mut self, out: &[u8]) {
        match self.format {
            Format::Gzip | Format::GzipMembers => {
                self.crc.update(out);
                self.size = self.size.wrapping_add(out.len() as u32);
            }
            Format::Zlib | Format::HttpDeflate => self.adler.update(out),
            Format::Raw => {}
        }
    }

    fn next_gzip_field(&mut self) -> Stage {
        for (flag, stage) in [(4, Stage::ExtraLen), (8, Stage::Name), (16, Stage::Comment), (2, Stage::HeaderCrc)] {
            if self.flags & flag != 0 {
                self.flags &= !flag;
                return stage;
            }
        }
        self.crc = Crc32::new();
        Stage::Block
    }

    fn end_block(&self, bits: &mut Bits<'_>) -> Stage {
        if !self.last { return Stage::Block; }
        bits.align();
        if self.format == Format::Raw { Stage::Done } else { Stage::Trailer }
    }

    fn step(&mut self, bits: &mut Bits<'_>, out: &mut Vec<u8>) -> Result<(), Fault> {
        use Stage::*;
        self.stage = match self.stage {
            Gzip(at) => {
                let b = bits.read(8)? as u8;
                if at < 3 && b != [0x1f, 0x8b, 8][at] { return Err(Invalid); }
                if at == 3 {
                    if b & 0xe0 != 0 { return Err(Invalid); }
                    self.flags = b;
                }
                self.crc.update(&[b]);
                if at == 9 { self.next_gzip_field() } else { Gzip(at + 1) }
            }
            ExtraLen => {
                let n = bits.read(16)? as u16;
                self.crc.update(&n.to_le_bytes());
                if n == 0 { self.next_gzip_field() } else { Extra(n as usize) }
            }
            Extra(n) => {
                let take = n.min(bits.input.len());
                if take == 0 { return Err(NeedInput); }
                self.crc.update(&bits.input[..take]);
                bits.input = &bits.input[take..];
                if n == take { self.next_gzip_field() } else { Extra(n - take) }
            }
            Name | Comment => {
                if bits.input.is_empty() { return Err(NeedInput); }
                let end = bits.input.iter().position(|&b| b == 0);
                let take = end.map_or(bits.input.len(), |i| i + 1);
                self.crc.update(&bits.input[..take]);
                bits.input = &bits.input[take..];
                if end.is_some() { self.next_gzip_field() } else { self.stage }
            }
            HeaderCrc => {
                if bits.read(16)? as u16 != self.crc.sum() as u16 { return Err(Invalid); }
                self.next_gzip_field()
            }
            Zlib => {
                let mut probe = *bits;
                let header = (probe.read(16)? as u16).swap_bytes();
                // Some HTTP servers omit the zlib wrapper. Decide once,
                // before exposing anything. JS deflate always requires it.
                if header >> 12 <= 7 && header & 0xf00 == 0x800 && header % 31 == 0 {
                    if header & 0x20 != 0 { return Err(Invalid); }
                    self.max_distance = 1 << (8 + (header >> 12));
                    self.format = Format::Zlib;
                    *bits = probe;
                } else if self.format == Format::HttpDeflate {
                    self.format = Format::Raw;
                } else { return Err(Invalid); }
                Block
            }
            Block => {
                let head = bits.read(3)?;
                self.last = head & 1 != 0;
                match head >> 1 {
                    0 => { bits.align(); StoredLen }
                    1 => { self.codes = None; Compressed }
                    2 => Dynamic,
                    _ => return Err(Invalid),
                }
            }
            StoredLen => {
                let n = bits.read(32)?;
                if n as u16 != !(n >> 16) as u16 { return Err(Invalid); }
                Stored(n as u16 as usize)
            }
            Stored(0) => self.end_block(bits),
            Stored(n) => {
                let take = n.min(bits.input.len()).min(WINDOW - out.len());
                if take == 0 { return Err(NeedInput); }
                out.extend_from_slice(&bits.input[..take]);
                bits.input = &bits.input[take..];
                Stored(n - take)
            }
            Dynamic => {
                let literals = 257 + bits.read(5)? as usize;
                let total = literals + 1 + bits.read(5)? as usize;
                let count = 4 + bits.read(4)? as usize;
                if literals > 286 { return Err(Invalid); }
                self.lengths.clear();
                self.lengths.resize(19, 0);
                CodeLengths { at: 0, count, literals, total }
            }
            CodeLengths { at, count, literals, total } => {
                const ORDER: [usize; 19] = [16,17,18,0,8,7,9,6,10,5,11,4,12,3,13,2,14,1,15];
                self.lengths[ORDER[at]] = bits.read(3)? as u8;
                if at + 1 == count {
                    self.precode = Some(Codes::new(&self.lengths, false)?);
                    self.lengths.clear();
                    Lengths { literals, total }
                } else { CodeLengths { at: at + 1, count, literals, total } }
            }
            Lengths { literals, total } => {
                let code = self.precode.as_ref().unwrap().read(bits)?;
                let (length, count) = match code {
                    16 => (*self.lengths.last().ok_or(Invalid)?, 3 + bits.read(2)? as usize),
                    17 => (0, 3 + bits.read(3)? as usize),
                    18 => (0, 11 + bits.read(7)? as usize),
                    _ => (code as u8, 1),
                };
                let end = self.lengths.len() + count;
                if end > total { return Err(Invalid); }
                self.lengths.resize(end, length);
                if end == total {
                    if self.lengths[256] == 0 { return Err(Invalid); }
                    self.codes = Some((Codes::new(&self.lengths[..literals], true)?,
                        Codes::new(&self.lengths[literals..], true)?));
                    Compressed
                } else { self.stage }
            }
            Compressed => {
                let (literals, distances) = match &self.codes { Some(c) => c, None => fixed_codes() };
                let symbol = literals.read(bits)?;
                match symbol {
                    0..=255 => { out.push(symbol as u8); Compressed }
                    256 => self.end_block(bits),
                    257..=285 => {
                        let length = match symbol {
                            257..=264 => (symbol - 254) as u32,
                            285 => 258,
                            _ => {
                                let extra = (symbol as u32 - 261) / 4;
                                3 + ((4 + (symbol as u32 - 265) % 4) << extra) + bits.read(extra)?
                            }
                        };
                        let distance = match distances.read(bits)? as u32 {
                            n @ 0..=3 => n + 1,
                            n @ 4..=29 => {
                                let extra = n / 2 - 1;
                                1 + ((2 + n % 2) << extra) + bits.read(extra)?
                            }
                            _ => return Err(Invalid),
                        };
                        self.copy_match(out, distance as usize, length as usize)?;
                        Compressed
                    }
                    _ => return Err(Invalid),
                }
            }
            Trailer => {
                let sum = bits.read(32)?;
                if self.format == Format::Zlib {
                    if sum.swap_bytes() != self.adler.sum() { return Err(Invalid); }
                    Done
                } else {
                    if sum != self.crc.sum() { return Err(Invalid); }
                    Size
                }
            }
            Size => {
                if bits.read(32)? != self.size { return Err(Invalid); }
                Done
            }
            Done => unreachable!(),
        };
        Ok(())
    }

    fn copy_match(&self, out: &mut Vec<u8>, distance: usize, mut length: usize) -> Result<(), Fault> {
        if distance > self.max_distance { return Err(Invalid); }
        if distance > out.len() {
            let back = distance - out.len();
            let start = self.window.len().checked_sub(back).ok_or(Invalid)?;
            let n = length.min(back);
            out.extend(self.window.range(start..start + n).copied());
            length -= n;
        }
        if length == 0 { return Ok(()); }
        if distance == 1 {
            out.resize(out.len() + length, *out.last().unwrap());
        } else {
            // Overlapping copies repeat the pattern, doubling it each pass.
            let start = out.len() - distance;
            while length > 0 {
                let n = length.min(out.len() - start);
                out.extend_from_within(start..start + n);
                length -= n;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_fast_inflate as codec;
    use makepad_web_crypto::{digest, HashAlg};

    fn decode(format: Format, compressed: &[u8], split: usize) -> Result<Vec<u8>, DecompressError> {
        let mut decoder = Decoder::new(format);
        let mut out = Vec::new();
        for mut input in compressed.chunks(split) {
            while !input.is_empty() {
                let before = input.len();
                let chunk = decoder.push(&mut input)?;
                assert!(input.len() < before);
                assert!(chunk.len() <= WINDOW && decoder.window.len() <= WINDOW);
                out.extend(chunk);
            }
        }
        decoder.finish()?;
        Ok(out)
    }

    #[test]
    fn exact_inflate_boundary() {
        let input = [0; 8193];
        for (format, compressed) in [
            (Format::Gzip, codec::gzip_compress(&input, 6)),
            (Format::Zlib, codec::zlib_compress(&input, 6)),
            (Format::Raw, codec::deflate_compress(&input, 6)),
        ] {
            assert_eq!(decode(format, &compressed, 1).unwrap(), input);
            for end in 0..compressed.len() { assert!(decode(format, &compressed[..end], 3).is_err()); }
            let mut extra = compressed;
            extra.push(0);
            assert!(decode(format, &extra, 1).is_err());
        }
    }

    #[test]
    fn streaming_matches_reference_sha256_across_splits() {
        let input: Vec<u8> = (0..100_003u32).map(|i| (i * 13 % 233) as u8).collect();
        for (format, reference) in [
            (Format::Gzip, codec::gzip_compress(&input, 6)),
            (Format::Zlib, codec::zlib_compress(&input, 6)),
            (Format::Raw, codec::deflate_compress(&input, 6)),
        ] {
            let mut encoder = Encoder::new(format);
            let mut compressed = Vec::new();
            for part in input[..97].chunks(1).chain(input[97..].chunks(4093)) {
                compressed.extend(encoder.process(Some(part)));
            }
            compressed.extend(encoder.process(None));
            assert_eq!(digest(HashAlg::Sha256, &compressed), digest(HashAlg::Sha256, &reference));
            for split in [1, 17, 100_003] {
                assert_eq!(decode(format, &compressed, split).unwrap(), input);
            }
        }
        let stored = codec::deflate_compress(&input, 0);
        assert_eq!(decode(Format::Raw, &stored, 13).unwrap(), input);
        assert_eq!(decode(Format::HttpDeflate, &stored, 1).unwrap(), input);
        assert_eq!(decode(Format::HttpDeflate, &codec::zlib_compress(&input, 6), 1).unwrap(), input);
        assert!(decode(Format::Zlib, &stored, 1).is_err());
    }

    #[test]
    fn gzip_optional_fields_checksum_and_member_boundaries() {
        let plain = b"live stream";
        let base = codec::gzip_compress(plain, 6);
        let mut gzip = base[..10].to_vec();
        gzip[3] = 2 | 4 | 8 | 16;
        gzip.extend_from_slice(b"\x03\x00xyzname\0comment\0");
        let sum = codec::crc32(&gzip) as u16;
        let check = gzip.len();
        gzip.extend_from_slice(&sum.to_le_bytes());
        gzip.extend_from_slice(&base[10..]);
        assert_eq!(decode(Format::Gzip, &gzip, 1).unwrap(), plain);
        for at in [check, gzip.len() - 8, gzip.len() - 1] {
            gzip[at] ^= 1;
            assert!(decode(Format::Gzip, &gzip, 1).is_err());
            gzip[at] ^= 1;
        }
        gzip.extend_from_slice(&base);
        assert!(decode(Format::Gzip, &gzip, 7).is_err());
        for width in [1, 7, gzip.len()] {
            assert_eq!(decode(Format::GzipMembers, &gzip, width).unwrap(), plain.repeat(2));
        }
        let mut zlib = codec::zlib_compress(plain, 6);
        *zlib.last_mut().unwrap() ^= 1;
        assert!(decode(Format::Zlib, &zlib, 1).is_err());
    }

    #[test]
    fn sha256_across_the_old_whole_body_limit() {
        // Only the hash oracle needs contiguous bytes. Exercise many reads
        // from the same input slice as well as a one-byte final write.
        let block = [0x51; WINDOW];
        let count = (64 << 20) / WINDOW;
        let mut encoder = Encoder::new(Format::Gzip);
        let mut compressed = Vec::new();
        for _ in 0..count { compressed.extend(encoder.process(Some(&block))); }
        compressed.extend(encoder.process(Some(b"X")));
        compressed.extend(encoder.process(None));
        let mut expected = block.repeat(count);
        expected.push(b'X');
        let reference = digest(HashAlg::Sha256, &expected);
        drop(expected);
        let actual = decode(Format::Gzip, &compressed, 101).unwrap();
        assert!(actual.len() > 64 << 20);
        assert_eq!(digest(HashAlg::Sha256, &actual), reference);
    }
}
