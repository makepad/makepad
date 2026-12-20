#![forbid(unsafe_code)]
//! Size-bounded decoding of downloadable OpenType fonts into a standalone SFNT.
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontLimits {
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_tables: usize,
    pub max_glyphs: usize,
    pub max_points_per_glyph: usize,
}

impl Default for FontLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 16 << 20,
            max_output_bytes: 16 << 20,
            max_tables: 128,
            max_glyphs: 65_535,
            max_points_per_glyph: 32_768,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontFormat {
    Sfnt,
    Woff1,
    Woff2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontDecodeError {
    TooLarge,
    Truncated,
    UnsupportedFormat,
    UnsupportedCollection,
    InvalidHeader(&'static str),
    InvalidTable(&'static str),
    DecompressFailed(&'static str),
    InvalidGlyph(&'static str),
}
impl fmt::Display for FontDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeader(s) | Self::InvalidTable(s) | Self::InvalidGlyph(s) | Self::DecompressFailed(s) => {
                f.write_str(s)
            }
            Self::TooLarge => f.write_str("font exceeds decoder limits"),
            Self::Truncated => f.write_str("truncated font"),
            Self::UnsupportedFormat => f.write_str("unsupported font format"),
            Self::UnsupportedCollection => f.write_str("unsupported font collection"),
        }
    }
}
impl std::error::Error for FontDecodeError {}

use FontDecodeError::*;
pub(crate) type Result<T> = std::result::Result<T, FontDecodeError>;
pub(crate) type Table = ([u8; 4], Vec<u8>);

/// A successful read consumes exactly the requested bytes.
#[derive(Clone, Copy)]
pub(crate) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        self.0.split_off(..n).ok_or(Truncated)
    }
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| Truncated)
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array()?))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    pub(crate) fn woff_flavor(&mut self) -> Result<u32> {
        let flavor = self.u32()?;
        if &flavor.to_be_bytes() == b"ttcf" {
            return Err(UnsupportedCollection);
        }
        if !valid_sfnt_flavor(flavor) {
            return Err(UnsupportedFormat);
        }
        Ok(flavor)
    }

    pub(crate) fn woff_sizes(&mut self, format: FontFormat, limits: &FontLimits) -> Result<(usize, usize)> {
        let count = self.u16()? as usize;
        table_count(count, limits)?;
        // WOFF2 §3.2 requires decoders to ignore the reserved value.
        if self.u16()? != 0 && format == FontFormat::Woff1 {
            return Err(InvalidHeader("WOFF reserved field"));
        }
        let size = self.u32()? as usize;
        if size > limits.max_output_bytes {
            return Err(TooLarge);
        }
        Ok((count, size))
    }
}

fn valid_sfnt_flavor(flavor: u32) -> bool {
    flavor == 0x10000 || matches!(&flavor.to_be_bytes(), b"true" | b"OTTO")
}
pub fn sniff_font_format(bytes: &[u8]) -> Option<FontFormat> {
    match bytes.get(..4)? {
        b"wOFF" => Some(FontFormat::Woff1),
        b"wOF2" => Some(FontFormat::Woff2),
        s if valid_sfnt_flavor(u32::from_be_bytes(s.try_into().ok()?)) => Some(FontFormat::Sfnt),
        _ => None,
    }
}
fn check_head(data: &[u8]) -> Result<()> {
    if data.len() < 54 || !(16..=16384).contains(&u16::from_be_bytes([data[18], data[19]])) {
        return Err(InvalidTable("invalid head table"));
    }
    Ok(())
}
fn table_count(n: usize, limits: &FontLimits) -> Result<()> {
    if n == 0 || n >= 4096 {
        return Err(InvalidHeader("invalid SFNT directory size"));
    }
    if n > limits.max_tables {
        return Err(TooLarge);
    }
    Ok(())
}
pub fn decode_webfont(bytes: &[u8], limits: &FontLimits) -> Result<Vec<u8>> {
    if bytes.len() < 12 {
        return Err(Truncated);
    }
    if bytes.len() > limits.max_input_bytes {
        return Err(TooLarge);
    }
    if bytes.starts_with(b"ttcf") {
        return Err(UnsupportedCollection);
    }
    match sniff_font_format(bytes).ok_or(UnsupportedFormat)? {
        FontFormat::Woff2 => crate::woff2::decode_woff2(bytes, limits),
        FontFormat::Woff1 => decode_woff1(bytes, limits),
        FontFormat::Sfnt => {
            if bytes.len() > limits.max_output_bytes {
                return Err(TooLarge);
            }
            let n = Reader(&bytes[4..]).u16()? as usize;
            table_count(n, limits)?;
            let dir = bytes.get(12..12 + n * 16).ok_or(Truncated)?;
            let mut tags = std::collections::HashSet::with_capacity(n);
            for rec in dir.chunks_exact(16) {
                let mut r = Reader(rec);
                let tag = r.array::<4>()?;
                if !tags.insert(tag) {
                    return Err(InvalidTable("duplicate SFNT table"));
                }
                r.take(4)?;
                let start = r.u32()? as usize;
                if start < 12 + n * 16 {
                    return Err(InvalidTable("table overlaps directory"));
                }
                let data = Reader(bytes.get(start..).ok_or(Truncated)?).take(r.u32()? as usize)?;
                if &tag == b"head" {
                    check_head(data)?;
                }
            }
            if !tags.contains(b"head") {
                return Err(InvalidTable("missing head table"));
            }
            Ok(bytes.to_vec())
        }
    }
}

fn padded(n: usize) -> Result<usize> {
    Ok(n.checked_add(3).ok_or(TooLarge)? & !3)
}
fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0u32, |sum, s| {
        let mut word = [0; 4];
        word[..s.len()].copy_from_slice(s);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

pub(crate) fn assemble_sfnt(flavor: u32, mut tables: Vec<Table>, limits: &FontLimits) -> Result<Vec<u8>> {
    let n = tables.len();
    table_count(n, limits)?;
    tables.sort_unstable_by_key(|t| t.0);
    if tables.windows(2).any(|p| p[0].0 == p[1].0) {
        return Err(InvalidTable("duplicate table"));
    }
    let head = &mut tables.iter_mut().find(|t| &t.0 == b"head").ok_or(InvalidTable("missing head"))?.1;
    check_head(head)?;
    head[8..12].fill(0);
    let mut offset = 12 + n * 16;
    let size = tables.iter().try_fold(offset, |size, t| size.checked_add(padded(t.1.len())?).ok_or(TooLarge))?;
    if size > limits.max_output_bytes || size > u32::MAX as usize {
        return Err(TooLarge);
    }
    let mut out = vec![0; size];
    out[..4].copy_from_slice(&flavor.to_be_bytes());
    let exp = n.ilog2() as u16;
    let search = 16 << exp;
    for (i, v) in [n as u16, search, exp, (n * 16) as u16 - search].into_iter().enumerate() {
        out[4 + i * 2..6 + i * 2].copy_from_slice(&v.to_be_bytes());
    }
    let mut adjust = 0;
    for (i, (tag, data)) in tables.into_iter().enumerate() {
        let pos = 12 + i * 16;
        out[pos..pos + 4].copy_from_slice(&tag);
        out[pos + 4..pos + 8].copy_from_slice(&checksum(&data).to_be_bytes());
        out[pos + 8..pos + 12].copy_from_slice(&(offset as u32).to_be_bytes());
        out[pos + 12..pos + 16].copy_from_slice(&(data.len() as u32).to_be_bytes());
        out[offset..offset + data.len()].copy_from_slice(&data);
        if &tag == b"head" {
            adjust = offset + 8;
        }
        offset += padded(data.len())?;
    }
    let delta = 0xb1b0_afbau32.wrapping_sub(checksum(&out));
    out[adjust..adjust + 4].copy_from_slice(&delta.to_be_bytes());
    Ok(out)
}

fn decode_woff1(bytes: &[u8], limits: &FontLimits) -> Result<Vec<u8>> {
    let mut h = Reader(bytes);
    h.take(4)?;
    let flavor = h.woff_flavor()?;
    let file = bytes.get(..h.u32()? as usize).ok_or(Truncated)?;
    let (n, declared_size) = h.woff_sizes(FontFormat::Woff1, limits)?;
    let end = 44 + n * 20;
    let mut dir = Reader(file.get(44..end).ok_or(Truncated)?);
    let mut size = 12 + n * 16;
    let mut tables = Vec::with_capacity(n);
    for _ in 0..n {
        let tag = dir.array()?;
        let offset = dir.u32()? as usize;
        let comp = dir.u32()? as usize;
        let orig = dir.u32()? as usize;
        dir.take(4)?;
        size = size.checked_add(padded(orig)?).ok_or(TooLarge)?;
        if size > limits.max_output_bytes {
            return Err(TooLarge);
        }
        if offset < end || offset % 4 != 0 || comp > orig {
            return Err(InvalidTable("invalid WOFF directory"));
        }
        let src = Reader(file.get(offset..).ok_or(Truncated)?).take(comp)?;
        let data = if comp == orig {
            src.to_vec()
        } else {
            let mut buf = vec![0; orig];
            if makepad_fast_inflate::zlib_decompress(src, &mut buf) != Ok((comp, orig)) {
                return Err(DecompressFailed("invalid WOFF zlib stream"));
            }
            buf
        };
        tables.push((tag, data));
    }
    if size != declared_size {
        return Err(InvalidHeader("inconsistent SFNT size"));
    }
    assemble_sfnt(flavor, tables, limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets").join(name)).unwrap()
    }
    fn tables(sfnt: &[u8]) -> Vec<Table> {
        let n = Reader(&sfnt[4..]).u16().unwrap() as usize;
        sfnt[12..12 + n * 16]
            .chunks_exact(16)
            .map(|d| {
                let mut r = Reader(d);
                let tag = r.array().unwrap();
                r.take(4).unwrap();
                let off = r.u32().unwrap() as usize;
                (tag, sfnt[off..off + r.u32().unwrap() as usize].to_vec())
            })
            .collect()
    }
    #[test]
    fn sfnt_passthrough_and_head_validation() {
        let l = FontLimits::default();
        for f in ["resources/IBMPlexSans-Text.ttf", "resources/NewCMMath-Regular.otf"] {
            let mut sfnt = fixture(f);
            assert_eq!(decode_webfont(&sfnt, &l).unwrap(), sfnt);
            let rec = sfnt[12..].chunks_exact(16).find(|r| &r[..4] == b"head").unwrap();
            let off = Reader(&rec[8..]).u32().unwrap() as usize;
            sfnt[off + 18..off + 20].fill(0);
            assert!(decode_webfont(&sfnt, &l).is_err());
            sfnt[20..24].fill(255);
            assert!(decode_webfont(&sfnt, &l).is_err());
            assert!(decode_webfont(&sfnt[..12], &l).is_err());
            sfnt[..4].copy_from_slice(b"ttcf");
            assert_eq!(decode_webfont(&sfnt, &l), Err(UnsupportedCollection));
        }
    }
    #[test]
    fn woff1_round_trip_real_ttf_and_malformed_vectors() {
        let l = FontLimits::default();
        let sfnt = fixture("sheets/resources/Anton-Regular.ttf");
        let records = tables(&sfnt);
        let n = records.len();
        let mut w = vec![0; 44 + n * 20];
        w[..4].copy_from_slice(b"wOFF");
        w[4..8].copy_from_slice(&sfnt[..4]);
        w[12..14].copy_from_slice(&(n as u16).to_be_bytes());
        let mut size = 12 + n * 16;
        let mut compressed = None;
        for (i, (tag, data)) in records.iter().enumerate() {
            let pos = 44 + i * 20;
            let zipped = makepad_fast_inflate::zlib_compress(data, 6);
            let stored = if zipped.len() < data.len() {
                compressed = Some(w.len());
                &zipped
            } else {
                data
            };
            let off = w.len() as u32;
            w[pos..pos + 4].copy_from_slice(tag);
            for (p, v) in [(4, off), (8, stored.len() as u32), (12, data.len() as u32), (16, checksum(data))] {
                w[pos + p..pos + p + 4].copy_from_slice(&v.to_be_bytes());
            }
            w.extend(stored);
            w.resize(padded(w.len()).unwrap(), 0);
            size += padded(data.len()).unwrap();
        }
        let length = w.len() as u32;
        w[8..12].copy_from_slice(&length.to_be_bytes());
        w[16..20].copy_from_slice(&(size as u32).to_be_bytes());
        let out = decode_webfont(&w, &l).unwrap();
        assert_eq!(checksum(&out), 0xb1b0_afba);
        for ((tag, mut a), (t, mut b)) in tables(&out).into_iter().zip(records) {
            assert_eq!(tag, t);
            if &tag == b"head" {
                a[8..12].fill(0);
                b[8..12].fill(0);
            }
            assert_eq!(a, b);
        }
        for i in [14, 16, 52, compressed.unwrap()] {
            let mut bad = w.clone();
            bad[i] ^= 0xff;
            assert!(decode_webfont(&bad, &l).is_err(), "directory/stream field {i}");
        }
        for end in 0..44 {
            assert!(decode_webfont(&w[..end], &l).is_err());
        }
        assert_eq!(sniff_font_format(b"wOFf"), None);
        assert_eq!(sniff_font_format(b"wOFF"), Some(FontFormat::Woff1));
    }
}
