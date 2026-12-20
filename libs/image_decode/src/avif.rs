//! An AVIF primary image item. Resolve the item and its associated properties
//! by ID. No external data references, tracks, grids, auxiliary planes or
//! unsupported essential transformations. The AV1 subset is described below.

use super::{profile::Profile, take, Decoded, ImageError, Limits};

fn number(input: &mut &[u8], n: usize) -> Option<usize> {
    take(input, n)?.iter().try_fold(0usize, |v, &b| v.checked_mul(256)?.checked_add(usize::from(b)))
}

fn iso_box<'a>(input: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let n = number(input, 4)?;
    let name = take(input, 4)?;
    let len = match n {
        0 => input.len(),
        1 => number(input, 8)?.checked_sub(16)?,
        _ => n.checked_sub(8)?,
    };
    Some((name, take(input, len)?))
}

fn find<'a>(mut data: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    while !data.is_empty() {
        let (kind, body) = iso_box(&mut data)?;
        if kind == name {
            return Some(body);
        }
    }
    None
}

pub(super) fn sniff(mut data: &[u8]) -> bool {
    let Some((b"ftyp", brands)) = iso_box(&mut data) else { return false };
    brands.len() >= 8 && brands.len() % 4 == 0
        && (&brands[..4] == b"avif" || brands[8..].chunks_exact(4).any(|b| b == b"avif"))
}

fn is_image(mut iinf: &[u8], id: usize) -> Option<bool> {
    let size = if take(&mut iinf, 4)?[0] == 0 { 2 } else { 4 };
    for _ in 0..number(&mut iinf, size)? {
        let (b"infe", mut entry) = iso_box(&mut iinf)? else { return None };
        let id_len = match take(&mut entry, 4)?[0] {
            2 => 2,
            3 => 4,
            _ => continue,
        };
        if number(&mut entry, id_len)? == id {
            return Some(number(&mut entry, 2)? == 0 && take(&mut entry, 4)? == b"av01");
        }
    }
    None
}

/// An iloc file offset or an offset into the meta box's idat.
fn extent<'a>(file: &'a [u8], meta: &'a [u8], id: usize) -> Option<&'a [u8]> {
    let mut loc = find(meta, b"iloc")?;
    let version = take(&mut loc, 4)?[0];
    let id_len = match version { 0 | 1 => 2, 2 => 4, _ => return None };
    let sizes = number(&mut loc, 2)?;
    let [offset, length, base, index] = [12, 8, 4, 0].map(|shift| (sizes >> shift) & 15usize);
    if [offset, length, base, index].iter().any(|&v| !matches!(v, 0 | 4 | 8)) || (version == 0 && index != 0) {
        return None;
    }
    for _ in 0..number(&mut loc, id_len)? {
        let item = number(&mut loc, id_len)?;
        let method = if version == 0 { 0 } else { number(&mut loc, 2)? };
        let reference = number(&mut loc, 2)?;
        let start = number(&mut loc, base)?;
        let count = number(&mut loc, 2)?;
        if item != id {
            take(&mut loc, count * (index + offset + length))?;
            continue;
        }
        if count != 1 || reference != 0 {
            return None;
        }
        let bytes = match method { 0 => file, 1 => find(meta, b"idat")?, _ => return None };
        take(&mut loc, index)?;
        let at = start.checked_add(number(&mut loc, offset)?)?;
        let len = number(&mut loc, length)?;
        let tail = bytes.get(at..)?;
        return if len == 0 { Some(tail) } else { tail.get(..len) };
    }
    None
}

struct Item<'a> {
    width: usize,
    height: usize,
    monochrome: bool,
    coded: &'a [u8],
    colr: Option<&'a [u8]>,
}

impl<'a> Item<'a> {
    fn parse(file: &'a [u8]) -> Option<Self> {
        if !sniff(file) {
            return None;
        }
        let meta = find(file, b"meta")?.strip_prefix(&[0; 4])?;
        let mut primary = find(meta, b"pitm")?;
        let id_len = match take(&mut primary, 4)?[0] { 0 => 2, 1 => 4, _ => return None };
        let id = number(&mut primary, id_len)?;
        if id == 0 || !is_image(find(meta, b"iinf")?, id)? {
            return None;
        }
        let coded = extent(file, meta, id)?;
        let iprp = find(meta, b"iprp")?;
        let mut mapping = find(iprp, b"ipma")?;
        let flags = take(&mut mapping, 4)?;
        let entry_len = if flags[0] == 0 { 2 } else { 4 };
        let wide = flags[3] & 1 != 0;
        let mut ids = Vec::new();
        for _ in 0..number(&mut mapping, 4)? {
            let item = number(&mut mapping, entry_len)?;
            let n = number(&mut mapping, 1)?;
            if item != id {
                take(&mut mapping, n * (1 + usize::from(wide)))?;
                continue;
            }
            for _ in 0..n {
                let v = number(&mut mapping, 1 + usize::from(wide))?;
                let essential = if wide { 0x8000 } else { 0x80 };
                if v != 0 {
                    ids.push((v & (essential - 1), v & essential != 0));
                }
            }
            break;
        }
        ids.sort_unstable();
        let mut properties = find(iprp, b"ipco")?;
        let mut pos = 0;
        let (mut size, mut mono, mut colr) = (None, None, None);
        for (index, required) in ids {
            if index <= pos {
                return None;
            }
            while pos + 1 < index {
                iso_box(&mut properties)?;
                pos += 1;
            }
            let (kind, mut prop) = iso_box(&mut properties)?;
            pos += 1;
            match kind {
                b"ispe" => {
                    take(&mut prop, 4)?;
                    size = Some((number(&mut prop, 4)?, number(&mut prop, 4)?));
                }
                b"av1C" => {
                    let config = take(&mut prop, 4)?;
                    if config[0] != 0x81 || config[1] >> 5 != 0 || config[2] & 0x60 != 0 {
                        return None;
                    }
                    mono = Some(config[2] & 16 != 0);
                }
                b"colr" => colr = Some(prop),
                b"pixi" => {}
                _ if required => return None,
                _ => {}
            }
        }
        let (width, height) = size?;
        Some(Self { width, height, monochrome: mono?, coded, colr })
    }

    fn frame(&self) -> Option<Intra<'a>> {
        let mut bytes = self.coded;
        let (mut sequence, mut frame) = (None, None);
        while !bytes.is_empty() {
            let head = take(&mut bytes, 1)?[0];
            if head & 0x81 != 0 || (head & 4 != 0 && number(&mut bytes, 1)? != 0) {
                return None;
            }
            let size = if head & 2 == 0 { bytes.len() } else { leb128(&mut bytes)? };
            let payload = take(&mut bytes, size)?;
            match head >> 3 {
                1 if sequence.is_none() => sequence = Some(payload),
                2 | 5 | 15 => {}
                6 if sequence.is_some() && frame.is_none() => frame = Some(payload),
                _ => return None,
            }
        }
        // Main profile, reduced still-picture header, eight-bit samples.
        let mut seq = Bits { bytes: sequence?, pos: 0 };
        if seq.get(5)? != 3 {
            return None;
        }
        seq.get(5)?;
        let wb = seq.get(4)? + 1;
        let hb = seq.get(4)? + 1;
        if seq.get(wb)? + 1 != self.width || seq.get(hb)? + 1 != self.height {
            return None;
        }
        let block = if seq.get(1)? == 0 { 64 } else { 128 };
        let filter_intra = seq.get(1)? != 0;
        seq.get(1)?;
        if seq.get(4)? != 0 || (seq.get(1)? != 0) != self.monochrome {
            return None; // super-resolution, CDEF, restoration or high bit depth
        }
        let mut matrix = 2;
        if seq.get(1)? != 0 {
            seq.get(16)?;
            matrix = seq.get(8)?;
        }
        let full = seq.get(1)? != 0;
        if !self.monochrome {
            seq.get(3)?;
        }
        if seq.get(2)? != 1 || seq.get((8 - seq.pos % 8) % 8)? != 0 || seq.pos / 8 != seq.bytes.len() {
            return None; // no film grain, trailing one and zero padding
        }
        let frame = frame?;
        if self.monochrome {
            if self.width > 8 || self.height > 8 || filter_intra || !mono_dc(frame) {
                return None;
            }
            return Some(Intra { block, matrix, full, samples: &[128, 128, 128] });
        }
        // The workspace AV1 decoder supports an intra DC stream with one
        // Y/Cb/Cr literal per superblock. Match only that bitstream syntax,
        // never interpret arbitrary entropy-coded AV1 tiles as literals.
        let samples = frame.strip_prefix(&[0x80, 0, 0, 0, 0])?.strip_suffix(&[0])?;
        let count = self.width.div_ceil(block) * self.height.div_ceil(block);
        if samples.len() != 3 * count || !matches!(matrix, 1 | 2 | 5 | 6 | 9) {
            return None;
        }
        Some(Intra { block, matrix, full, samples })
    }
}

fn leb128(input: &mut &[u8]) -> Option<usize> {
    let mut value = 0u64;
    for shift in (0..56).step_by(7) {
        let b = take(input, 1)?[0];
        value |= u64::from(b & 127) << shift;
        if b & 128 == 0 {
            return value.try_into().ok();
        }
    }
    None
}

struct Bits<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn get(&mut self, n: usize) -> Option<usize> {
        let mut value = 0;
        for _ in 0..n {
            value = (value << 1) | usize::from((self.bytes.get(self.pos / 8)? >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(value)
    }
}

/// AV1 reduced still, monochrome lossless, one 8x8 block, no residual.
/// With no top or left references the DC predictor is the sample midpoint.
/// Reject any symbol requiring residuals or a different prediction mode.
fn mono_dc(frame: &[u8]) -> bool {
    let Some((&[flags, 0], tile)) = frame.split_first_chunk() else { return false };
    if flags & 127 != 16 || tile.is_empty() || tile.len() > 2 || tile.last() == Some(&0) {
        return false;
    }
    let mut bits = Bits { bytes: tile, pos: 0 };
    let mut range = 32768;
    let mut value = 0;
    for _ in 0..15 {
        value = (value << 1) | (1 ^ bits.get(1).unwrap_or(0));
    }
    // AV1 §8.2, first-symbol boundaries for partition, skip and keyframe
    // Y mode, all at context zero (no decoded neighbours).
    for (n, threshold, first) in [(4, 19132, true), (2, 31671, false), (13, 15588, true)] {
        let split = (((range >> 8) * ((32768 - threshold) >> 6)) >> 1) + 4 * (n - 1);
        if (value >= split) != first {
            return false;
        }
        if first {
            value -= split;
            range -= split;
        } else {
            range = split;
        }
        while range < 32768 {
            range *= 2;
            value = (value << 1) | (1 ^ bits.get(1).unwrap_or(0));
        }
    }
    true
}

struct Intra<'a> {
    block: usize,
    matrix: usize,
    full: bool,
    samples: &'a [u8],
}

impl Intra<'_> {
    fn rgba(&self, sample: &[u8]) -> [u8; 4] {
        let (kr, kb) = match self.matrix {
            1 => (0.2126, 0.0722),
            9 => (0.2627, 0.0593),
            _ => (0.299, 0.114),
        };
        let y = f32::from(sample[0]);
        let y = if self.full { y } else { (y - 16.) * (255. / 219.) };
        let chroma = |n: u8| (f32::from(n) - 128.) * if self.full { 1. } else { 255. / 224. };
        let r = y + 2. * (1. - kr) * chroma(sample[2]);
        let b = y + 2. * (1. - kb) * chroma(sample[1]);
        let g = (y - kr * r - kb * b) / (1. - kr - kb);
        [r.round() as u8, g.round() as u8, b.round() as u8, 255]
    }
}

pub(super) fn dimensions(file: &[u8]) -> Result<(usize, usize), ImageError> {
    let item = Item::parse(file).ok_or(ImageError::UnsupportedFormat)?;
    super::checked_pixel_count(item.width, item.height)?;
    Ok((item.width, item.height))
}

pub(super) fn profile(file: &[u8]) -> Option<Profile> {
    let colr = Item::parse(file)?.colr?;
    match colr.split_first_chunk::<4>()? {
        (b"nclx", data) => {
            let [0, p, 0, t, ..] = *data else { return None };
            Profile::cicp(p, t)
        }
        (b"rICC" | b"prof", data) => Profile::icc(data),
        _ => None,
    }
}

pub(super) fn decode(file: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    let item = Item::parse(file).ok_or(ImageError::UnsupportedFormat)?;
    let (width, height) = (item.width, item.height);
    let count = limits.checked_pixel_count(width, height)?;
    let frame = item.frame().ok_or(ImageError::UnsupportedFormat)?;
    let mut rgba = vec![0; count * 4];
    for (i, sample) in frame.samples.chunks_exact(3).enumerate() {
        let x = i % width.div_ceil(frame.block) * frame.block;
        let y = i / width.div_ceil(frame.block) * frame.block;
        let color = frame.rgba(sample);
        for row in y..height.min(y + frame.block) {
            let left = row * width + x;
            for dst in rgba[left * 4..(left + frame.block.min(width - x)) * 4].chunks_exact_mut(4) {
                dst.copy_from_slice(&color);
            }
        }
    }
    Ok(Decoded::still(rgba, width, height))
}
