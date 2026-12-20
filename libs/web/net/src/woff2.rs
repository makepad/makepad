//! WOFF2 directory, Brotli stream and OpenType table reconstruction.
use crate::font::{assemble_sfnt, FontDecodeError::*, FontFormat, FontLimits, Reader, Result};
use std::collections::BTreeMap;

impl Reader<'_> {
    fn ushort255(&mut self) -> Result<u16> {
        match self.u8()? {
            253 => self.u16(),
            254 => Ok(506 + u16::from(self.u8()?)),
            255 => Ok(253 + u16::from(self.u8()?)),
            n => Ok(u16::from(n)),
        }
    }
    fn base128(&mut self) -> Result<usize> {
        let mut acc = 0u32;
        for i in 0..5 {
            let b = self.u8()?;
            if (i == 0 && b == 0x80) || acc & 0xfe00_0000 != 0 {
                break;
            }
            acc = (acc << 7) | u32::from(b & 127);
            if b & 128 == 0 {
                return Ok(acc as usize);
            }
        }
        Err(InvalidTable("invalid UIntBase128"))
    }
}

#[derive(Clone, Copy)]
struct Entry {
    tag: [u8; 4],
    orig: usize,
    len: usize,
    transformed: bool,
}

fn directory(r: &mut Reader, n: usize, limit: usize) -> Result<(Vec<Entry>, usize)> {
    let mut entries = Vec::with_capacity(n);
    let mut seen = std::collections::HashSet::with_capacity(n);
    let mut expected = 0usize;
    for _ in 0..n {
        let flag = r.u8()?;
        let tag = if flag & 63 == 63 { r.array()? } else { known_tag(flag & 63)? };
        if !seen.insert(tag) {
            return Err(InvalidTable("duplicate WOFF2 tag"));
        }
        let orig = r.base128()?;
        let transformed = match (&tag, flag >> 6) {
            (b"glyf" | b"loca", 0) | (b"hmtx", 1) => true,
            (b"glyf" | b"loca", 3) => false,
            (b"glyf" | b"loca", _) => return Err(InvalidTable("unknown outline transform")),
            (_, 0) => false,
            _ => return Err(InvalidTable("unknown table transform")),
        };
        let len = if transformed { r.base128()? } else { orig };
        if &tag == b"loca" && transformed && len != 0 {
            return Err(InvalidTable("nonempty loca transform"));
        }
        expected = expected.checked_add(len).filter(|v| *v <= limit).ok_or(TooLarge)?;
        entries.push(Entry { tag, orig, len, transformed });
    }
    let transformed = |tag: &[u8; 4]| entries.iter().find(|e| &e.tag == tag).is_some_and(|e| e.transformed);
    if transformed(b"glyf") != transformed(b"loca") {
        return Err(InvalidTable("unpaired outline transforms"));
    }
    Ok((entries, expected))
}

pub(crate) fn decode_woff2(bytes: &[u8], limits: &FontLimits) -> Result<Vec<u8>> {
    let mut h = Reader(bytes);
    if &h.array::<4>()? != b"wOF2" {
        return Err(UnsupportedFormat);
    }
    let flavor = h.woff_flavor()?;
    if h.u32()? as usize != bytes.len() {
        return Err(InvalidHeader("inconsistent WOFF2 length"));
    }
    let (n, _) = h.woff_sizes(FontFormat::Woff2, limits)?;
    let compressed = h.u32()? as usize;
    h.take(4)?;
    let meta = h.u32()? as usize;
    let meta_len = h.u32()? as usize;
    h.take(4)?;
    let private = h.u32()? as usize;
    let private_len = h.u32()? as usize;
    let (entries, expected) = directory(&mut h, n, limits.max_output_bytes)?;
    let comp = h.take(compressed)?;
    // Optional blocks follow the previous block in order, with only zero alignment padding.
    let padding = |r: &mut Reader, offset: usize| -> Result<()> {
        let end = bytes.len() - r.0.len();
        if offset != end.next_multiple_of(4) || r.take(offset - end)?.iter().any(|&b| b != 0) {
            return Err(InvalidHeader("invalid WOFF2 block layout"));
        }
        Ok(())
    };
    for (offset, len) in [(meta, meta_len), (private, private_len)] {
        if (offset == 0) != (len == 0) {
            return Err(InvalidHeader("inconsistent optional block"));
        }
        if offset != 0 {
            padding(&mut h, offset)?;
            h.take(len)?;
        }
    }
    if !h.0.is_empty() {
        if private != 0 {
            return Err(InvalidHeader("data after private block"));
        }
        padding(&mut h, bytes.len())?;
    }
    if comp.first().is_some_and(|b| b & 0x7f == 0x11) {
        return Err(DecompressFailed("large Brotli window"));
    }
    let tables = crate::decode::brotli(comp, expected)
        .map_err(|_| DecompressFailed("invalid WOFF2 Brotli stream"))?;
    if tables.len() != expected {
        return Err(InvalidTable("inconsistent Brotli stream length"));
    }
    let mut stream = Reader(&tables);
    let mut raw = BTreeMap::new();
    let mut transformed = BTreeMap::new();
    for e in entries {
        let data = stream.take(e.len)?;
        if e.transformed {
            transformed.insert(e.tag, (data, e.orig));
        } else {
            raw.insert(e.tag, data);
        }
    }
    let field = |tag: &[u8; 4], off: usize| -> Result<u16> {
        let t = *raw.get(tag).ok_or(InvalidTable("missing outline dependency"))?;
        Reader(t.get(off..).ok_or(Truncated)?).u16()
    };
    let mut rebuilt = Vec::new();
    let mut derived = None;
    if let Some((glyf, _)) = transformed.get(b"glyf") {
        let glyphs = field(b"maxp", 4)?;
        let index = field(b"head", 50)?;
        let (g, l, x) = outlines(glyf, glyphs, index, limits)?;
        if l.len() != transformed[b"loca"].1 {
            return Err(InvalidTable("inconsistent loca size"));
        }
        rebuilt.extend([(*b"glyf", g), (*b"loca", l)]);
        derived = Some(x);
    }
    if let Some((mtx, _)) = transformed.get(b"hmtx") {
        let glyphs = field(b"maxp", 4)? as usize;
        let metrics = field(b"hhea", 34)? as usize;
        if metrics == 0 || metrics > glyphs || glyphs > limits.max_glyphs {
            return Err(InvalidTable("invalid metric count"));
        }
        // Transformed hmtx origLength can include padding. The counts and flags
        // determine the exact sizes of the reconstructed table and its input.
        let x = match derived {
            Some(x) => x,
            None => raw_xmins(
                raw.get(b"glyf").ok_or(InvalidTable("missing glyf"))?,
                raw.get(b"loca").ok_or(InvalidTable("missing loca"))?,
                glyphs,
                field(b"head", 50)?,
            )?,
        };
        rebuilt.push((*b"hmtx", horizontal_metrics(mtx, metrics, &x)?));
    }
    rebuilt.extend(raw.into_iter().map(|(tag, data)| (tag, data.to_vec())));
    assemble_sfnt(flavor, rebuilt, limits)
}

fn raw_xmins(glyf: &[u8], loca: &[u8], glyphs: usize, format: u16) -> Result<Vec<i16>> {
    let mut r = Reader(loca);
    let mut offset = || match format {
        0 => Ok(2 * usize::from(r.u16()?)),
        1 => Ok(r.u32()? as usize),
        _ => Err(InvalidTable("invalid loca format")),
    };
    let mut start = offset()?;
    let mut x = Vec::with_capacity(glyphs);
    for _ in 0..glyphs {
        let end = offset()?;
        let data = glyf.get(start..end).ok_or(InvalidTable("invalid loca offsets"))?;
        x.push(if data.is_empty() {
            0
        } else {
            if data.len() < 10 {
                return Err(InvalidGlyph("truncated raw glyph header"));
            }
            i16::from_be_bytes([data[2], data[3]])
        });
        start = end;
    }
    Ok(x)
}

fn horizontal_metrics(data: &[u8], metrics: usize, x: &[i16]) -> Result<Vec<u8>> {
    let mut r = Reader(data);
    let flags = r.u8()?;
    if !(1..=3).contains(&flags) {
        return Err(InvalidTable("invalid hmtx flags"));
    }
    let widths = r.take(metrics * 2)?;
    let mut out = Vec::with_capacity(2 * (metrics + x.len()));
    for (i, &xmin) in x.iter().enumerate() {
        let derived = if i < metrics {
            out.extend_from_slice(&widths[2 * i..2 * i + 2]);
            flags & 1 != 0
        } else {
            flags & 2 != 0
        };
        out.extend_from_slice(&if derived { xmin } else { r.u16()? as i16 }.to_be_bytes());
    }
    if !r.0.is_empty() {
        return Err(InvalidTable("extra hmtx data"));
    }
    Ok(out)
}

fn bit(bitmap: &[u8], i: usize) -> bool {
    bitmap.get(i / 8).is_some_and(|v| v & (0x80 >> (i % 8)) != 0)
}

fn triplet(flag: u8, r: &mut Reader) -> Result<(i32, i32)> {
    let f = i32::from(flag & 127);
    let b = i32::from(r.u8()?);
    let signed = |value: i32, bit: i32| if bit == 0 { -value } else { value };
    if f < 10 {
        return Ok((0, signed(((f & 14) << 7) + b, f & 1)));
    }
    if f < 20 {
        return Ok((signed((((f - 10) & 14) << 7) + b, f & 1), 0));
    }
    let (x, y) = match f {
        20..=83 => {
            let n = f - 20;
            (1 + (n & 48) + (b >> 4), 1 + ((n & 12) << 2) + (b & 15))
        }
        84..=119 => {
            let n = (f - 84) >> 2;
            (1 + (n / 3) * 256 + b, 1 + (n % 3) * 256 + i32::from(r.u8()?))
        }
        120..=123 => {
            let mid = i32::from(r.u8()?);
            ((b << 4) + (mid >> 4), ((mid & 15) << 8) + i32::from(r.u8()?))
        }
        _ => ((b << 8) + i32::from(r.u8()?), i32::from(r.u16()?)),
    };
    Ok((signed(x, f & 1), signed(y, f & 2)))
}

fn delta(d: i32, short: u8, same: u8, out: &mut Vec<u8>) -> u8 {
    if d == 0 {
        return same;
    }
    if d.abs() <= 255 {
        out.push(d.unsigned_abs() as u8);
        short | if d > 0 { same } else { 0 }
    } else {
        // TrueType interprets coordinate deltas modulo 2^16.
        out.extend_from_slice(&(d as i16).to_be_bytes());
        0
    }
}

struct GlyphStreams<'a> {
    contours: Reader<'a>,
    points: Reader<'a>,
    flags: Reader<'a>,
    glyph: Reader<'a>,
    composite: Reader<'a>,
    bounds: Reader<'a>,
    instructions: Reader<'a>,
}
impl GlyphStreams<'_> {
    fn instructions(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let n = self.glyph.ushort255()?;
        out.extend_from_slice(&n.to_be_bytes());
        out.extend_from_slice(self.instructions.take(usize::from(n))?);
        Ok(())
    }
    fn simple(&mut self, n: usize, overlap: bool, limits: &FontLimits, out: &mut Vec<u8>) -> Result<[i16; 4]> {
        let mut total = 0usize;
        for _ in 0..n {
            let count = self.points.ushort255()?;
            if count == 0 {
                return Err(InvalidGlyph("empty contour"));
            }
            total += usize::from(count);
            if total > limits.max_points_per_glyph || total > u16::MAX as usize {
                return Err(TooLarge);
            }
            out.extend_from_slice(&((total - 1) as u16).to_be_bytes());
        }
        let flags = self.flags.take(total)?;
        let mut coords = Reader(self.glyph.0);
        // Instruction length follows the triplets; emit the flag and coordinate streams afterwards.
        let mut point_flags = Vec::with_capacity(total);
        let (mut xs, mut ys) = (Vec::new(), Vec::new());
        let (mut x, mut y) = (0i32, 0i32);
        let mut bbox = [i16::MAX, i16::MAX, i16::MIN, i16::MIN];
        for (i, &flag) in flags.iter().enumerate() {
            let (dx, dy) = triplet(flag, &mut coords)?;
            x += dx;
            y += dy;
            let x = i16::try_from(x).map_err(|_| InvalidGlyph("outline x overflow"))?;
            let y = i16::try_from(y).map_err(|_| InvalidGlyph("outline y overflow"))?;
            bbox = [bbox[0].min(x), bbox[1].min(y), bbox[2].max(x), bbox[3].max(y)];
            let f = u8::from(flag & 128 == 0)
                | delta(dx, 2, 16, &mut xs)
                | delta(dy, 4, 32, &mut ys)
                | if overlap && i == 0 { 0x40 } else { 0 };
            // Compress identical flags to keep short-loca fonts representable.
            point_flags.push(f);
        }
        self.glyph = coords;
        self.instructions(out)?;
        let mut flags = point_flags.as_slice();
        while let Some((&f, tail)) = flags.split_first() {
            let repeats = tail.iter().take(255).take_while(|&&v| v == f).count();
            if repeats >= 2 {
                out.extend_from_slice(&[f | 8, repeats as u8]);
            } else {
                out.push(f);
                if repeats == 1 {
                    out.push(f);
                }
            }
            flags = &tail[repeats..];
        }
        out.extend(xs);
        out.extend(ys);
        Ok(bbox)
    }
    fn composite(&mut self, glyphs: u16, out: &mut Vec<u8>) -> Result<()> {
        let mut instructions = false;
        loop {
            let flags = self.composite.u16()?;
            let gid = self.composite.u16()?;
            if gid >= glyphs {
                return Err(InvalidGlyph("component glyph out of range"));
            }
            let transform = match flags & 0xc8 {
                0 => 0,
                8 => 2,
                0x40 => 4,
                0x80 => 8,
                _ => return Err(InvalidGlyph("conflicting component transforms")),
            };
            let args = if flags & 1 != 0 { 4 } else { 2 };
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&gid.to_be_bytes());
            out.extend_from_slice(self.composite.take(args + transform)?);
            instructions |= flags & 0x100 != 0;
            if flags & 0x20 == 0 {
                break;
            }
        }
        if instructions {
            self.instructions(out)?;
        }
        Ok(())
    }
}

fn outlines(bytes: &[u8], count: u16, format: u16, limits: &FontLimits) -> Result<(Vec<u8>, Vec<u8>, Vec<i16>)> {
    let mut r = Reader(bytes);
    if r.u16()? != 0 {
        return Err(InvalidGlyph("unknown transform version"));
    }
    let options = r.u16()?;
    if options & !1 != 0 || r.u16()? != count || r.u16()? != format || format > 1 {
        return Err(InvalidGlyph("inconsistent outline header"));
    }
    let n = usize::from(count);
    if n > limits.max_glyphs {
        return Err(TooLarge);
    }
    let mut lengths = [0; 7];
    for len in &mut lengths {
        *len = r.u32()? as usize;
    }
    let mut next = lengths.into_iter().map(|len| r.take(len).map(Reader));
    let mut read = || next.next().ok_or(Truncated)?;
    let mut s = GlyphStreams {
        contours: read()?,
        points: read()?,
        flags: read()?,
        glyph: read()?,
        composite: read()?,
        bounds: read()?,
        instructions: read()?,
    };
    let overlaps = if options & 1 != 0 { r.take(n.div_ceil(8))? } else { &[] };
    if !r.0.is_empty() {
        return Err(InvalidGlyph("extra outline data"));
    }
    let bounds = s.bounds.take(n.div_ceil(32) * 4)?;
    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    let mut xmins = Vec::with_capacity(n);
    for gid in 0..=n {
        let off = glyf.len();
        if format == 0 {
            let short = u16::try_from(off / 2).map_err(|_| InvalidGlyph("short loca overflow"))?;
            loca.extend_from_slice(&short.to_be_bytes());
        } else {
            loca.extend_from_slice(&u32::try_from(off).map_err(|_| TooLarge)?.to_be_bytes());
        }
        if gid == n {
            break;
        }
        let contours = s.contours.u16()? as i16;
        let explicit = bit(bounds, gid);
        if contours == 0 {
            if explicit {
                return Err(InvalidGlyph("empty glyph with bounding box"));
            }
            xmins.push(0);
            continue;
        }
        glyf.extend_from_slice(&contours.to_be_bytes());
        glyf.extend_from_slice(&[0; 8]);
        let computed = match contours {
            1.. => s.simple(contours as usize, bit(overlaps, gid), limits, &mut glyf)?,
            -1 if explicit => {
                s.composite(count, &mut glyf)?;
                [0; 4]
            }
            _ => return Err(InvalidGlyph("invalid contour count or missing composite bounding box")),
        };
        let b = &mut glyf[off + 2..off + 10];
        if explicit {
            b.copy_from_slice(s.bounds.take(8)?);
        } else {
            for (dest, val) in b.chunks_exact_mut(2).zip(computed) {
                dest.copy_from_slice(&val.to_be_bytes());
            }
        }
        xmins.push(i16::from_be_bytes([b[0], b[1]]));
        let padded = glyf.len().checked_add(3).ok_or(TooLarge)? & !3;
        if padded > limits.max_output_bytes {
            return Err(TooLarge);
        }
        glyf.resize(padded, 0);
    }
    if [s.contours, s.points, s.flags, s.glyph, s.composite, s.bounds, s.instructions].iter().any(|r| !r.0.is_empty()) {
        return Err(InvalidGlyph("unused glyph stream data"));
    }
    Ok((glyf, loca, xmins))
}

fn known_tag(index: u8) -> Result<[u8; 4]> {
    const TAGS: &[u8] = concat!(
        "cmapheadhheahmtxmaxpnameOS/2postcvt fpgm",
        "glyflocaprepCFF VORGEBDTEBLCgasphdmxkern",
        "LTSHPCLTVDMXvheavmtxBASEGDEFGPOSGSUBEBSC",
        "JSTFMATHCBDTCBLCCOLRCPALSVG sbixacntavar",
        "bdatblocbslncvarfdscfeatfmtxfvargvarhsty",
        "justlcarmortmorxopbdproptrakZapfSilfGlat",
        "GlocFeatSill"
    )
    .as_bytes();
    const _: () = assert!(TAGS.len() == 63 * 4);
    let i = usize::from(index) * 4;
    TAGS.get(i..i + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or(InvalidTable("unknown tag index"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::decode_webfont;

    fn base128(mut n: usize, out: &mut Vec<u8>) {
        let mut bytes = vec![(n & 127) as u8];
        n >>= 7;
        while n > 0 {
            bytes.push((n & 127) as u8 | 128);
            n >>= 7;
        }
        out.extend(bytes.into_iter().rev());
    }
    // A standard-window Brotli stream with byte-aligned uncompressed meta-blocks.
    fn brotli(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, s) in data.chunks(65536).enumerate() {
            let shift = if i == 0 { 4 } else { 3 };
            let header = (((s.len() - 1) as u32) | (1 << 16)) << shift;
            out.extend_from_slice(&header.to_le_bytes()[..3]);
            out.extend_from_slice(s);
        }
        out.push(if data.is_empty() { 6 } else { 3 });
        out
    }
    type Record = (u8, [u8; 4], usize, Vec<u8>);
    fn pack(records: &[Record], flavor: u32) -> Vec<u8> {
        let mut out = vec![0; 48];
        out[..4].copy_from_slice(b"wOF2");
        out[4..8].copy_from_slice(&flavor.to_be_bytes());
        out[12..14].copy_from_slice(&(records.len() as u16).to_be_bytes());
        let mut size = 12 + records.len() * 16;
        let mut data = Vec::new();
        for (flag, tag, orig, bytes) in records {
            out.push(*flag);
            if flag & 63 == 63 {
                out.extend_from_slice(tag);
            }
            base128(*orig, &mut out);
            if matches!(tag, b"glyf" | b"loca") && flag >> 6 == 0 || tag == b"hmtx" && flag >> 6 == 1 {
                base128(bytes.len(), &mut out);
            }
            size += (orig + 3) & !3;
            data.extend(bytes);
        }
        let compressed = brotli(&data);
        out[16..20].copy_from_slice(&(size as u32).to_be_bytes());
        out[20..24].copy_from_slice(&(compressed.len() as u32).to_be_bytes());
        out.extend(compressed);
        let len = out.len() as u32;
        out[8..12].copy_from_slice(&len.to_be_bytes());
        out
    }
    fn transformed(index: u16) -> Vec<Record> {
        let mut head = vec![0; 54];
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        head[50..52].copy_from_slice(&index.to_be_bytes());
        let mut hhea = vec![0; 36];
        hhea[35] = 2;
        let ncontour = vec![0, 0, 0, 1, 255, 255];
        let flags = vec![1, 11, 23, 87, 123, 127];
        // Six positive triplets: (0,1),(2,0),(2,2),(4,5),(16,2),(7,8).
        let triplets = vec![1, 2, 0x11, 3, 4, 1, 0, 2, 0, 7, 0, 8, 2, 1];
        let mut composite = vec![0, 0x29, 0, 1, 0, 0, 0, 0, 0x40, 0, 1, 0x80, 0, 1, 0, 0];
        composite.extend([0x40, 0, 0, 0, 0, 0, 0x40, 0]);
        let mut bounds = vec![0x60, 0, 0, 0]; // simple and composite have explicit boxes
        for v in [-3i16, -2, 31, 20, -7, 0, 31, 20] {
            bounds.extend(v.to_be_bytes());
        }
        let streams = [ncontour, vec![6], flags, triplets, composite, bounds, vec![0xab, 0xcd, 0xef]];
        let mut glyf = vec![0, 0, 0, 1, 0, 3];
        glyf.extend(index.to_be_bytes());
        for s in &streams {
            glyf.extend((s.len() as u32).to_be_bytes());
        }
        for s in streams {
            glyf.extend(s);
        }
        glyf.push(0x40);
        vec![
            (1, *b"head", 54, head),
            (2, *b"hhea", 36, hhea),
            (4, *b"maxp", 6, vec![0, 1, 0, 0, 0, 3]),
            (10, *b"glyf", 80, glyf),
            (11, *b"loca", if index == 0 { 8 } else { 16 }, vec![]),
            (67, *b"hmtx", 10, vec![3, 0, 100, 0, 200]),
        ]
    }
    fn table<'a>(sfnt: &'a [u8], tag: &[u8; 4]) -> &'a [u8] {
        let n = Reader(&sfnt[4..]).u16().unwrap() as usize;
        let rec = sfnt[12..12 + n * 16].chunks_exact(16).find(|r| &r[..4] == tag).unwrap();
        let mut r = Reader(&rec[8..]);
        let off = r.u32().unwrap() as usize;
        &sfnt[off..off + r.u32().unwrap() as usize]
    }
    #[test]
    fn woff2_round_trip_simple_composite_instructions_and_hmtx() {
        let l = FontLimits::default();
        for index in 0..=1 {
            let w = pack(&transformed(index), 65536);
            let out = decode_webfont(&w, &l).unwrap();
            let g = table(&out, b"glyf");
            assert_eq!(&g[..16], &[0, 1, 255, 253, 255, 254, 0, 31, 0, 20, 0, 5, 0, 2, 0xab, 0xcd]);
            // Unpack our independent expected TrueType deltas; the glyph ends at offset 32.
            assert_eq!(&g[16..32], &[0x75, 0x33, 0x3f, 3, 2, 2, 4, 16, 7, 1, 2, 5, 2, 8, 0, 0]);
            assert_eq!(&g[32..42], &[255, 255, 255, 249, 0, 0, 0, 31, 0, 20]);
            assert_eq!(
                &g[42..66],
                &[0, 0x29, 0, 1, 0, 0, 0, 0, 0x40, 0, 1, 0x80, 0, 1, 0, 0, 0x40, 0, 0, 0, 0, 0, 0x40, 0]
            );
            assert_eq!(&g[66..], &[0, 1, 0xef, 0, 0, 0]);
            let expected: Vec<u8> = if index == 0 {
                [0u16, 0, 16, 36].into_iter().flat_map(u16::to_be_bytes).collect()
            } else {
                [0u32, 0, 32, 72].into_iter().flat_map(u32::to_be_bytes).collect()
            };
            assert_eq!(table(&out, b"loca"), expected);
            assert_eq!(table(&out, b"hmtx"), &[0, 100, 0, 0, 0, 200, 255, 253, 255, 249]);
            assert_eq!(
                out.chunks_exact(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).fold(0u32, u32::wrapping_add),
                0xb1b0_afba
            );
        }
        let mut null = transformed(0);
        let reference = decode_webfont(&pack(&null, 65536), &l).unwrap();
        for e in &mut null {
            if matches!(&e.1, b"glyf" | b"loca") {
                e.0 |= 0xc0;
                e.3 = table(&reference, &e.1).to_vec();
                e.2 = e.3.len();
            }
        }
        for (flags, explicit) in [(1, vec![0xff, 0xf9]), (2, vec![0, 0, 0xff, 0xfd])] {
            let mut r = null.clone();
            r[5].3 = vec![flags, 0, 100, 0, 200];
            r[5].3.extend(explicit);
            let restored = decode_webfont(&pack(&r, 65536), &l).unwrap();
            assert_eq!(table(&restored, b"hmtx"), table(&reference, b"hmtx"));
        }
        let sfnt = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets/resources/NewCMMath-Regular.otf"),
        )
        .unwrap();
        let count = Reader(&sfnt[4..]).u16().unwrap() as usize;
        let mut records = vec![];
        for rec in sfnt[12..12 + 16 * count].chunks_exact(16) {
            let tag: [u8; 4] = rec[..4].try_into().unwrap();
            let bytes = table(&sfnt, &tag);
            records.push((63, tag, bytes.len(), bytes.to_vec()));
        }
        let decoded = decode_webfont(&pack(&records, u32::from_be_bytes(*b"OTTO")), &l).unwrap();
        assert_eq!(table(&decoded, b"CFF "), table(&sfnt, b"CFF "));
        let mut tagged = transformed(0);
        let extra = [
            (44u8, *b"fdsc"), (45, *b"feat"), (46, *b"fmtx"), (47, *b"fvar"),
            (48, *b"gvar"), (60, *b"Gloc"), (61, *b"Feat"), (62, *b"Sill"),
        ];
        for (idx, tag) in extra {
            tagged.push((idx, tag, 4, vec![idx, idx + 1, idx + 2, idx + 3]));
        }
        let with_tags = decode_webfont(&pack(&tagged, 65536), &l).unwrap();
        for (idx, tag) in extra {
            assert_eq!(table(&with_tags, &tag), &[idx, idx + 1, idx + 2, idx + 3]);
        }
        assert!(known_tag(63).is_err());
    }
    #[test]
    fn woff2_reserved_field_and_transformed_lengths() {
        let limits = FontLimits::default();
        let mut records = transformed(0);
        let decode = |records: &[Record]| decode_webfont(&pack(records, 65536), &limits);
        let expected = decode(&records).unwrap();
        let mut w = pack(&records, 65536);
        w[14..16].fill(255);
        assert_eq!(decode_webfont(&w, &limits).unwrap(), expected);

        records[5].2 = 12; // Original hmtx includes two bytes of padding.
        for size in [1, 1000] {
            records[3].2 = size;
            assert_eq!(decode(&records).unwrap(), expected);
        }
        records[4].2 += 2;
        assert_eq!(decode(&records), Err(InvalidTable("inconsistent loca size")));
        records[4].2 -= 2;
        records[5].3.extend([0, 0]);
        assert_eq!(decode(&records), Err(InvalidTable("extra hmtx data")));
        records[5].3.truncate(4);
        assert_eq!(decode(&records), Err(Truncated));
    }

    #[test]
    fn woff2_block_order_alignment_and_extent() {
        let limits = FontLimits::default();
        let mut w = pack(&transformed(0), 65536);
        let expected = decode_webfont(&w, &limits).unwrap();
        let decode = |w: &mut [u8]| {
            let len = w.len() as u32;
            w[8..12].copy_from_slice(&len.to_be_bytes());
            decode_webfont(w, &limits)
        };
        let meta = w.len().next_multiple_of(4);
        w.resize(meta, 0);
        assert_eq!(decode(&mut w).unwrap(), expected);
        let mut extra = w.clone();
        extra.extend([0; 4]);
        assert!(decode_webfont(&extra, &limits).is_err());
        assert!(decode(&mut extra).is_err());

        let xml = b"<metadata/>";
        let data = brotli(xml);
        w[28..32].copy_from_slice(&(meta as u32).to_be_bytes());
        w[32..36].copy_from_slice(&(data.len() as u32).to_be_bytes());
        w[36..40].copy_from_slice(&(xml.len() as u32).to_be_bytes());
        w.extend(data);
        assert_eq!(decode(&mut w).unwrap(), expected);
        let end = w.len();
        let private = end.next_multiple_of(4);
        w.resize(private, 0);
        w[40..44].copy_from_slice(&(private as u32).to_be_bytes());
        w[44..48].copy_from_slice(&3u32.to_be_bytes());
        w.extend([1, 2, 3]);
        assert_eq!(decode(&mut w).unwrap(), expected);
        for offset in [private - 4, end, private + 4] {
            let mut bad = w.clone();
            bad[40..44].copy_from_slice(&(offset as u32).to_be_bytes());
            bad.resize(offset + 3, 0);
            assert!(decode(&mut bad).is_err());
        }
        w[end] = 1;
        assert!(decode(&mut w).is_err());
        w[end] = 0;
        w.push(0);
        assert!(decode(&mut w).is_err());
    }

    #[test]
    fn woff2_adversarial_fuzz_vectors() {
        let l = FontLimits::default();
        let records = transformed(0);
        let w = pack(&records, 65536);
        for end in 0..w.len() {
            assert!(decode_webfont(&w[..end], &l).is_err());
        }
        for (offset, bytes) in [
            (12, &[0, 0][..]),
            (12, &[255, 255]),
            (16, &[255, 255, 255, 255]),
            (49, &[128, 0]),
            (49, &[255; 5]),
            (48, &[74]),
            (48, &[138]),
            (48, &[131]),
            (48, &[195]),
            (48, &[64]),
        ] {
            let mut bad = w.clone();
            bad[offset..offset + bytes.len()].copy_from_slice(bytes);
            assert!(decode_webfont(&bad, &l).is_err());
        }
        // Shrink the declared head stream without changing the Brotli output.
        let mut bad = w.clone();
        bad[49] -= 1;
        assert!(decode_webfont(&bad, &l).is_err());
        let mut bad = records.clone();
        bad[3].3[37] = 0xfe;
        bad[3].3[36] = 0xff;
        assert!(decode_webfont(&pack(&bad, 65536), &l).is_err());
        for (off, v) in [(42, 0), (79, 0xe0), (79, 0x40)] {
            let mut bad = records.clone();
            // The bbox stream starts immediately after all component records.
            let p = if off == 79 { 36 + 6 + 1 + 6 + 14 + 24 } else { off };
            bad[3].3[p] = v;
            assert!(decode_webfont(&pack(&bad, 65536), &l).is_err());
        }
        for flags in [0, 4, 255] {
            let mut bad = records.clone();
            bad[5].3[0] = flags;
            assert!(decode_webfont(&pack(&bad, 65536), &l).is_err());
        }
        assert!(decode_webfont(&w, &FontLimits { max_points_per_glyph: 5, ..l }).is_err());
        let mut expanded = vec![0, 0, 0, 0, 0, 2, 0, 0];
        let count = u16::MAX;
        let points = [253, 255, 255];
        let flags: Vec<u8> = (0..count).map(|p| if p % 2 == 0 { 127 } else { 124 }).collect();
        let mut coords = [1u8, 0, 1, 0].repeat(count as usize);
        coords.push(0);
        let ncontour = [0, 1, 0, 0];
        let bbox = [0; 4];
        let streams: [&[u8]; 7] = [&ncontour, &points, &flags, &coords, &[], &bbox, &[]];
        for s in streams {
            expanded.extend((s.len() as u32).to_be_bytes());
        }
        for s in streams {
            expanded.extend(s);
        }
        assert!(matches!(
            outlines(&expanded, 2, 0, &FontLimits { max_points_per_glyph: 65535, ..l }),
            Err(InvalidGlyph("short loca overflow"))
        ));
        let mut truncated = Reader(&[254]);
        assert!(truncated.ushort255().is_err());
        assert_eq!(Reader(&[254, 200]).ushort255().unwrap(), 706);
        assert_eq!(Reader(&[255, 200]).ushort255().unwrap(), 453);
        for bits in 0..128 {
            let (_, _) = triplet(bits, &mut Reader(&[17, 23, 32, 55])).unwrap();
            assert!(triplet(bits, &mut Reader(&[])).is_err());
        }
    }
}
