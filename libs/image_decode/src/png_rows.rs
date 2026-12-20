//! Non-interlaced PNG rows for the area filter. The regular PNG decoder
//! needs a full-sized inflation buffer before it can return any samples.
//! Here the zlib output is limited by IHDR and retained for one row plus
//! the DEFLATE look-back window. The same reader bounds ICC inflation.

use super::{ImageError, PngDecodeErrors};

fn invalid() -> ImageError {
    ImageError::PngDecode(PngDecodeErrors::GenericStatic("Invalid PNG zlib stream"))
}

struct Bits<'a> {
    bytes: &'a [u8],
    value: u32,
    left: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: usize) -> Result<usize, ImageError> {
        while self.left < n {
            let (&byte, rest) = self.bytes.split_first().ok_or_else(invalid)?;
            self.bytes = rest;
            self.value |= u32::from(byte) << self.left;
            self.left += 8;
        }
        let value = self.value & ((1 << n) - 1);
        self.left -= n;
        self.value >>= n;
        Ok(value as usize)
    }
}

/// Canonical Huffman codes grouped by bit length (RFC 1951 §3.2.2).
struct Codes {
    counts: [usize; 16],
    symbols: Vec<usize>,
}

impl Codes {
    fn new(lengths: &[usize]) -> Result<Self, ImageError> {
        let mut counts = [0; 16];
        for &n in lengths {
            counts[n] += 1;
        }
        let mut free = 1usize;
        let mut symbols = Vec::with_capacity(lengths.len());
        for (n, &count) in counts.iter().enumerate().skip(1) {
            free = (free * 2).checked_sub(count).ok_or_else(invalid)?;
            symbols.extend(lengths.iter().enumerate().filter_map(|(i, &len)| (len == n).then_some(i)));
        }
        if free > 0 && symbols.len() > counts[1] {
            return Err(invalid());
        }
        Ok(Self { counts, symbols })
    }

    fn symbol(&self, bits: &mut Bits<'_>) -> Result<usize, ImageError> {
        let index = super::huffman_index(&self.counts[1..], || bits.read(1).ok()).ok_or_else(invalid)?;
        Ok(self.symbols[index])
    }

    fn tables(bits: &mut Bits<'_>, dynamic: bool) -> Result<(Self, Self), ImageError> {
        if !dynamic {
            let mut fixed = [8; 288];
            fixed[144..256].fill(9);
            fixed[256..280].fill(7);
            return Ok((Self::new(&fixed)?, Self::new(&[5; 32])?));
        }
        let literals = 257 + bits.read(5)?;
        let distances = 1 + bits.read(5)?;
        if literals > 286 {
            return Err(invalid());
        }
        let mut alphabet = [0; 19];
        let order = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
        for &i in &order[..4 + bits.read(4)?] {
            alphabet[i] = bits.read(3)?;
        }
        let codes = Self::new(&alphabet)?;
        let mut lengths = Vec::with_capacity(literals + distances);
        while lengths.len() < literals + distances {
            let (len, times) = match codes.symbol(bits)? {
                16 => (*lengths.last().ok_or_else(invalid)?, 3 + bits.read(2)?),
                17 => (0, 3 + bits.read(3)?),
                18 => (0, 11 + bits.read(7)?),
                n => (n, 1),
            };
            lengths.resize(lengths.len() + times, len);
        }
        if lengths.len() != literals + distances || lengths[256] == 0 {
            return Err(invalid());
        }
        Ok((Self::new(&lengths[..literals])?, Self::new(&lengths[literals..])?))
    }
}

const WINDOW: usize = 32768;

struct Rows<F> {
    data: Vec<u8>,
    start: usize,
    stride: usize,
    remaining: usize,
    adler: (u32, u32),
    emit: F,
}

impl<F: FnMut(&[u8]) -> Result<(), ImageError>> Rows<F> {
    fn write(&mut self, byte: u8) -> Result<(), ImageError> {
        self.remaining = self.remaining.checked_sub(1).ok_or_else(invalid)?;
        self.data.push(byte);
        if self.data.len() - self.start == self.stride {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ImageError> {
        let row = &self.data[self.start..];
        // Adler-32 can accumulate at most 5552 bytes without overflowing u32.
        for part in row.chunks(5552) {
            for &byte in part {
                self.adler.0 += u32::from(byte);
                self.adler.1 += self.adler.0;
            }
            self.adler.0 %= 65521;
            self.adler.1 %= 65521;
        }
        (self.emit)(row)?;
        if self.data.len() >= 2 * WINDOW {
            let first = self.data.len() - WINDOW;
            self.data.copy_within(first.., 0);
            self.data.truncate(WINDOW);
        }
        self.start = self.data.len();
        Ok(())
    }

    fn block(&mut self, bits: &mut Bits<'_>) -> Result<(), ImageError> {
        let kind = bits.read(2)?;
        if kind == 3 {
            return Err(invalid());
        }
        if kind == 0 {
            bits.read(bits.left)?;
            let len = bits.read(16)?;
            if len ^ bits.read(16)? != 65535 {
                return Err(invalid());
            }
            for _ in 0..len {
                self.write(bits.read(8)? as u8)?;
            }
            return Ok(());
        }
        let (literals, distances) = Codes::tables(bits, kind == 2)?;
        loop {
            let len = match literals.symbol(bits)? {
                b @ 0..=255 => {
                    self.write(b as u8)?;
                    continue;
                }
                256 => return Ok(()),
                n @ 257..=264 => n - 254,
                n @ 265..=284 => {
                    let extra = (n - 261) / 4;
                    3 + ((4 + (n - 265) % 4) << extra) + bits.read(extra)?
                }
                285 => 258,
                _ => return Err(invalid()),
            };
            let distance = match distances.symbol(bits)? {
                n @ 0..=3 => n + 1,
                n @ 4..=29 => {
                    let extra = n / 2 - 1;
                    1 + ((2 + n % 2) << extra) + bits.read(extra)?
                }
                _ => return Err(invalid()),
            };
            if distance > self.data.len() {
                return Err(invalid());
            }
            for _ in 0..len {
                self.write(self.data[self.data.len() - distance])?;
            }
        }
    }
}

fn inflate(data: &[u8], stride: usize, limit: usize, emit: impl FnMut(&[u8]) -> Result<(), ImageError>) -> Result<usize, ImageError> {
    let (&[cmf, flags], payload) = data.split_first_chunk().ok_or_else(invalid)?;
    let (bytes, &checksum) = payload.split_last_chunk().ok_or_else(invalid)?;
    if cmf & 15 != 8 || cmf >> 4 > 7 || flags & 32 != 0 || u16::from_be_bytes([cmf, flags]) % 31 != 0 {
        return Err(invalid());
    }
    let mut bits = Bits { bytes, value: 0, left: 0 };
    let mut rows = Rows { data: Vec::with_capacity(2 * WINDOW + stride), start: 0, stride, remaining: limit, adler: (1, 0), emit };
    loop {
        let last = bits.read(1)? != 0;
        rows.block(&mut bits)?;
        if last {
            break;
        }
    }
    if rows.start != rows.data.len() {
        rows.flush()?;
    }
    if !bits.bytes.is_empty() || u32::from_be_bytes(checksum) != rows.adler.1 << 16 | rows.adler.0 {
        return Err(invalid());
    }
    Ok(limit - rows.remaining)
}

pub(super) fn icc(chunk: &[u8]) -> Option<Vec<u8>> {
    let name = chunk.iter().position(|&b| b == 0)?;
    if !(1..=79).contains(&name) {
        return None;
    }
    let body = chunk.get(name + 1..)?.strip_prefix(&[0])?;
    let mut out = Vec::new();
    let mut declared = 0;
    // ICC profile size is encoded in the first four bytes. Reject expansion
    // beyond the web decoded byte ceiling or beyond the declared length.
    inflate(body, WINDOW, super::WEB_MAX_IMAGE_DECODED_BYTES, |block| {
        if out.is_empty() {
            declared = u32::from_be_bytes(*block.first_chunk().ok_or_else(invalid)?) as usize;
        }
        if out.len() + block.len() > declared {
            return Err(invalid());
        }
        out.extend_from_slice(block);
        Ok(())
    }).ok()?;
    (out.len() == declared).then_some(out)
}

fn paeth(left: u8, top: u8, diagonal: u8) -> u8 {
    let a = i16::from(top) - i16::from(diagonal);
    let b = i16::from(left) - i16::from(diagonal);
    let c = (a + b).abs();
    if a.abs() <= b.abs().min(c) { left } else if b.abs() <= c { top } else { diagonal }
}

fn unfilter(row: &[u8], previous: &mut [u8], bpp: usize) -> Result<(), ImageError> {
    let (&filter, bytes) = row.split_first().ok_or_else(invalid)?;
    if bytes.len() != previous.len() {
        return Err(invalid());
    }
    let mut above_left = [0; 8];
    for (i, &delta) in bytes.iter().enumerate() {
        let left = if i < bpp { 0 } else { previous[i - bpp] };
        let top = previous[i];
        let predict = match filter {
            0 => 0,
            1 => left,
            2 => top,
            3 => ((u16::from(left) + u16::from(top)) / 2) as u8,
            4 => paeth(left, top, above_left[i % bpp]),
            _ => return Err(invalid()),
        };
        above_left[i % bpp] = top;
        previous[i] = delta.wrapping_add(predict);
    }
    Ok(())
}

pub(super) fn downscale(data: &[u8], max_dim: u32, limits: &super::Limits, keep_samples: bool)
    -> Result<Option<super::BoundedFrame>, ImageError>
{
    use super::bounded::{Filter, Scale};
    let header = data.get(8..33).ok_or_else(invalid)?;
    if &header[..8] != b"\0\0\0\rIHDR" || header[18..20] != [0, 0] {
        return Err(invalid());
    }
    let width = u32::from_be_bytes(header[8..12].try_into().unwrap()) as usize;
    let height = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
    let scale = Scale::new(width, height, max_dim, limits)?;
    if scale.width == width && scale.height == height || header[20] != 0 {
        return Ok(None);
    }
    let (bits, color) = (header[16], header[17]);
    if !matches!(bits, 8 | 16) {
        return Ok(None);
    }
    let channels = match color {
        0 | 3 => 1,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => return Err(invalid()),
    };
    let step = usize::from(bits / 8);
    let bpp = channels * step;
    let mut chunks = &data[33..];
    let mut idat = Vec::new();
    let mut palette = &[][..];
    let mut alpha = &[][..];
    let mut exif = None;
    let mut raw_profile = false;
    loop {
        let (head, rest) = chunks.split_first_chunk::<8>().ok_or_else(invalid)?;
        let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        let body = rest.get(..len).ok_or_else(invalid)?;
        chunks = rest.get(len.checked_add(4).ok_or_else(invalid)?..).ok_or_else(invalid)?;
        match &head[4..] {
            b"PLTE" => palette = body,
            b"tRNS" => alpha = body,
            b"eXIf" if idat.is_empty() => exif = Some(body),
            b"zTXt" | b"tEXt" | b"iTXt" if idat.is_empty() =>
                raw_profile |= body.get(..17).is_some_and(|s| s.eq_ignore_ascii_case(b"Raw profile type ")),
            b"acTL" => return Ok(None),
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" if len == 0 => break,
            _ if head[4] & 32 == 0 => return Err(invalid()),
            _ => {}
        }
    }
    if color == 3 && (palette.is_empty() || palette.len() % 3 != 0 || bits != 8) {
        return Err(invalid());
    }
    let stride = width * bpp + 1;
    let mut previous = vec![0; stride - 1];
    let mut filter = Filter::new(scale);
    let mut samples = (keep_samples && scale.width * scale.height <= limits.max_decoded_bytes / 8)
        .then(|| Filter::<u16>::new(scale));
    let expected = height * stride;
    let mut colors = vec![0; width * 4];
    let profile = super::profile::Profile::read(data);
    let actual = inflate(&idat, stride, expected, |row| {
        unfilter(row, &mut previous, bpp)?;
        for (src, dst) in previous.chunks_exact(bpp).zip(colors.chunks_exact_mut(4)) {
            let v = src[0];
            let transparent = alpha.len() == channels * 2 && (0..channels).all(|c| {
                let key = [alpha[c * 2], alpha[c * 2 + 1]];
                if step == 1 { key == [0, src[c]] } else { key == src[c * 2..c * 2 + 2] }
            });
            let a = if transparent { 0 } else { 255 };
            let pixel = match color {
                0 => [v, v, v, a],
                2 => [v, src[step], src[step * 2], a],
                3 => {
                    let i = usize::from(v);
                    let rgb = palette.get(i * 3..i * 3 + 3).ok_or_else(invalid)?;
                    [rgb[0], rgb[1], rgb[2], alpha.get(i).copied().unwrap_or(255)]
                }
                4 => [v, v, v, src[step]],
                _ => [v, src[step], src[step * 2], src[step * 3]],
            };
            if let Some(samples) = &mut samples {
                let deep = if step == 1 { pixel.map(|v| u16::from(v) * 257) } else {
                    let channel = |i: usize| u16::from_be_bytes([src[i * 2], src[i * 2 + 1]]);
                    let a = u16::from(a) * 257;
                    match color {
                        0 => [channel(0), channel(0), channel(0), a],
                        2 => [channel(0), channel(1), channel(2), a],
                        4 => [channel(0), channel(0), channel(0), channel(1)],
                        _ => [channel(0), channel(1), channel(2), channel(3)],
                    }
                };
                samples.span(1, deep);
            }
            dst.copy_from_slice(&pixel);
        }
        if let Some(profile) = &profile {
            profile.convert(&mut colors);
        }
        for pixel in colors.chunks_exact(4) {
            filter.span(1, [pixel[0], pixel[1], pixel[2], pixel[3]]);
        }
        Ok(())
    })?;
    if actual != expected {
        return Err(invalid());
    }
    let orientation = if raw_profile && exif.is_none() { u16::from(super::extract_exif_orientation(data)) }
        else { exif.and_then(super::tiff_orientation).unwrap_or(1) };
    let intrinsic = if orientation >= 5 { (height, width) } else { (width, height) };
    let source_rgba16 = samples.map(|samples| {
        let rgba = samples.samples();
        if orientation == 1 { rgba } else { super::exif::turn_rgba(&rgba, scale.width, scale.height, orientation).0 }
    });
    Ok(Some(super::BoundedFrame {
        image: super::apply_exif_orientation(filter.finish(), orientation), intrinsic,
        samples: source_rgba16.map(super::SourceSamples::Rgba16),
    }))
}
