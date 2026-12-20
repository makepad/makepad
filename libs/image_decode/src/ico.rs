#![forbid(unsafe_code)]
//! ICO files (`favicon.ico`): the directory's entries ranked best first, each a PNG or a DIB
//! whose 1-bpp AND mask makes the transparency of a picture without alpha. An entry that does
//! not read gives way to the next one, as browsers do.

use crate::{checked_pixel_count, decode_bmp, decode_png, detect_image_format, BmpDecoderErrors, Decoded, ImageError, Limits};

/// An entry's rank from its directory hints: more pixels first, then more bits per pixel.
fn prefer_score(width: u32, height: u32, bit_count: u32) -> u64 {
    u64::from(width) * u64::from(height) * 64 + u64::from(bit_count.min(63))
}

/// The directory's entries that lie inside the file, as `(offset, len)`, best first; entries
/// that rank alike keep their directory order.
fn ranked_entries(data: &[u8]) -> Vec<(usize, usize)> {
    let count = data.get(4..6).map_or(0, |c| usize::from(u16::from_le_bytes([c[0], c[1]])));
    let mut entries: Vec<(usize, usize, u64)> = (0..count)
        .map_while(|i| data.get(6 + i * 16..6 + i * 16 + 16))
        .filter_map(|e| {
            let width = if e[0] == 0 { 256 } else { u32::from(e[0]) };
            let height = if e[1] == 0 { 256 } else { u32::from(e[1]) };
            let bit_count = u32::from(u16::from_le_bytes([e[6], e[7]]));
            let len = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
            let offset = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
            let inside = len > 0 && offset.checked_add(len).is_some_and(|end| end <= data.len());
            inside.then_some((offset, len, prefer_score(width, height, bit_count)))
        })
        .collect();
    entries.sort_by(|a, b| b.2.cmp(&a.2));
    entries.into_iter().map(|(offset, len, _)| (offset, len)).collect()
}

/// `read` on each entry's payload, best first: the first that reads, else the best entry's
/// error (`UnsupportedFormat` when the directory has no entry inside the file).
fn first_entry<T>(data: &[u8], mut read: impl FnMut(&[u8]) -> Result<T, ImageError>) -> Result<T, ImageError> {
    let mut best_error = None;
    for (offset, len) in ranked_entries(data) {
        match read(&data[offset..offset + len]) {
            Ok(value) => return Ok(value),
            Err(err) => {
                best_error.get_or_insert(err);
            }
        }
    }
    Err(best_error.unwrap_or(ImageError::UnsupportedFormat))
}

/// Decodes the best entry of an ICO file that reads.
pub fn decode_ico(data: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    first_entry(data, |payload| decode_entry(payload, limits))
}

/// The size [`decode_ico`] decodes to, guaranteed to select the exact same entry.
pub(crate) fn ico_size(data: &[u8]) -> Result<(usize, usize), ImageError> {
    let decoded = decode_ico(data, &Limits::DEFAULT)?;
    Ok((decoded.width, decoded.height))
}

fn decode_entry(payload: &[u8], limits: &Limits) -> Result<Decoded, ImageError> {
    if detect_image_format(payload) == Some("png") {
        return decode_png(payload, limits);
    }
    let dib = Dib::read(payload)?;
    limits.checked_pixel_count(dib.width, dib.height)?;
    let bmp = dib.to_bmp(payload)?;
    let mut decoded = decode_bmp(&bmp, limits)?;
    if let Some(rgba) = decoded.frames.first_mut() {
        dib.apply_alpha(&bmp[14..], rgba);
        if dib.uncompressed() && payload.len() < dib.and_mask_offset() {
            // Leave any missing pixels of the last stored row transparent,
            // even if the icon had no alpha values of its own.
            let y = dib.stored_row(dib.height - 1);
            let missing = (dib.and_mask_offset() - payload.len()).div_ceil(4);
            let end = (y + 1) * dib.width * 4;
            rgba[end - missing * 4..end].fill(0);
        }
    }
    Ok(decoded)
}

fn bmp_error(message: &'static str) -> ImageError {
    ImageError::BmpDecode(BmpDecoderErrors::GenericStatic(message))
}

/// What a DIB entry's header says about its pixels and its AND mask.
struct Dib {
    width: usize,
    /// The picture's height: half the stored one, which counts the AND mask too.
    height: usize,
    /// A negative stored height: the rows (colour and mask alike) run from the top.
    top_down: bool,
    bit_count: usize,
    compression: u32,
    has_alpha_mask: bool,
    /// Where the colour (XOR) pixels begin: after the header, its bit masks and its palette.
    pixels: usize,
}

impl Dib {
    fn read(dib: &[u8]) -> Result<Dib, ImageError> {
        if dib.len() < 40 {
            return Err(bmp_error("ICO DIB header too small"));
        }
        let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
        if header_size < 40 || header_size > dib.len() {
            return Err(bmp_error("ICO DIB header has invalid size"));
        }
        let width = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
        let stored_height = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
        let height = stored_height.unsigned_abs();
        if width <= 0 || height == 0 || height % 2 != 0 {
            return Err(bmp_error("ICO DIB has invalid dimensions"));
        }
        let (width, height) = (width as usize, height as usize / 2);
        checked_pixel_count(width, height)?;
        let bit_count = usize::from(u16::from_le_bytes([dib[14], dib[15]]));
        let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
        let mut clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;
        if bit_count <= 8 && clr_used == 0 {
            clr_used = 1 << bit_count;
        }
        if bit_count <= 8 && clr_used > (1 << bit_count) {
            return Err(bmp_error("ICO DIB palette is too large"));
        }
        let palette_bytes = if bit_count <= 8 { clr_used * 4 } else { 0 };
        // A plain BITMAPINFOHEADER stores its bitfield masks between the header and pixels.
        let mask_bytes = match (header_size, compression) {
            (40, 3) => 12,
            (40, 6) => 16,
            _ => 0,
        };
        let alpha_mask = match compression {
            3 if header_size >= 56 => dib.get(52..56),
            6 => dib.get(52..56),
            _ => None,
        };
        let has_alpha_mask = alpha_mask.is_some_and(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) != 0);
        let pixels = header_size + mask_bytes + palette_bytes;
        if pixels > dib.len() {
            return Err(bmp_error("ICO DIB pixel data offset exceeds payload"));
        }
        let dib_info = Dib { width, height, top_down: stored_height < 0, bit_count, compression, has_alpha_mask, pixels };
        // A 32-bit DIB can recover an incomplete final row if every row
        // has at least one complete pixel. Never infer a missing row.
        let missing = dib_info.and_mask_offset().saturating_sub(dib.len());
        if dib_info.uncompressed() && missing != 0
            && (bit_count != 32 || compression != 0 || missing > dib_info.xor_stride() - 4) {
            return Err(bmp_error("ICO DIB pixel data is truncated"));
        }
        Ok(dib_info)
    }

    fn uncompressed(&self) -> bool {
        matches!(self.compression, 0 | 3 | 6)
    }

    fn xor_stride(&self) -> usize {
        self.width.saturating_mul(self.bit_count).div_ceil(32) * 4
    }

    fn and_stride(&self) -> usize {
        self.width.div_ceil(32) * 4
    }

    fn and_mask_offset(&self) -> usize {
        self.pixels.saturating_add(self.xor_stride().saturating_mul(self.height))
    }

    /// The stored row (colour or mask) that decoded row `y`, counted from the top, comes from.
    fn stored_row(&self, y: usize) -> usize {
        if self.top_down { y } else { self.height - 1 - y }
    }

    /// The DIB in a BMP file header, its height without the AND mask, its row order kept.
    fn to_bmp(&self, dib: &[u8]) -> Result<Vec<u8>, ImageError> {
        let len = if self.uncompressed() { dib.len().max(self.and_mask_offset()) } else { dib.len() };
        let file_size = 14usize.checked_add(len).filter(|&size| size <= u32::MAX as usize)
            .ok_or(ImageError::DimensionsTooLarge { width: dib.len(), height: 1 })?;
        let mut out = Vec::with_capacity(file_size);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(file_size as u32).to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&((14 + self.pixels) as u32).to_le_bytes());
        out.extend_from_slice(dib);
        out.resize(file_size, 0);
        let height = if self.top_down { -(self.height as i32) } else { self.height as i32 };
        out[14 + 8..14 + 12].copy_from_slice(&height.to_le_bytes());
        Ok(out)
    }

    /// Sets the decoded pixels' alpha as an icon has it: a 32-bit picture's own alpha (the BMP
    /// decoder reads a plain 32-bit pixel as opaque), else the AND mask, whose set bits are
    /// transparent. A 32-bit picture whose alpha is zero throughout takes the mask instead.
    fn apply_alpha(&self, dib: &[u8], rgba: &mut [u8]) {
        let (width, height) = (self.width, self.height);
        if !self.uncompressed() || rgba.len() != width * height * 4 {
            return;
        }
        let and_offset = self.and_mask_offset();
        let and_stride = self.and_stride();
        let mask_fits = and_offset.saturating_add(and_stride.saturating_mul(height)) <= dib.len();
        if self.bit_count == 32 {
            if self.compression == 0 {
                let stride = self.xor_stride();
                for y in 0..height {
                    let row = self.pixels + self.stored_row(y) * stride;
                    for x in 0..width {
                        rgba[(y * width + x) * 4 + 3] = dib[row + x * 4 + 3];
                    }
                }
                if rgba.chunks_exact(4).any(|p| p[3] != 0) {
                    return;
                }
            } else if self.has_alpha_mask && rgba.chunks_exact(4).any(|p| p[3] != 0) {
                return;
            }
            if !mask_fits {
                rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                return;
            }
        }
        if !mask_fits {
            return;
        }
        for y in 0..height {
            let mask_row = &dib[and_offset + self.stored_row(y) * and_stride..][..and_stride];
            for x in 0..width {
                let alpha = &mut rgba[(y * width + x) * 4 + 3];
                if mask_row[x / 8] & (0x80 >> (x & 7)) != 0 {
                    *alpha = 0;
                } else if self.bit_count == 32 {
                    *alpha = 255;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode, image_size_by_data};
    use std::path::Path;

    const SIDE: usize = 8;
    /// The colour every pixel has, as RGB.
    const RGB: [u8; 3] = [0x10, 0x20, 0x30];

    /// An ICO file of `(directory side, bits per pixel, payload)` entries, in that order.
    fn ico(entries: &[(u8, u16, &[u8])]) -> Vec<u8> {
        let mut out = vec![0, 0, 1, 0];
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        let mut offset = 6 + 16 * entries.len();
        for &(side, bit_count, payload) in entries {
            out.extend_from_slice(&[side, side, 0, 0, 1, 0]);
            out.extend_from_slice(&bit_count.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += payload.len();
        }
        entries.iter().for_each(|e| out.extend_from_slice(e.2));
        out
    }

    /// An 8x8 DIB of one colour at `bit_count` (4, 24 or 32 with `alpha`), stored bottom-up or
    /// top-down, whose AND mask makes the corners and the second pixel of the top row
    /// transparent.
    fn dib(bit_count: u16, top_down: bool, alpha: u8) -> Vec<u8> {
        let stored_height = (SIDE * 2) as i32 * if top_down { -1 } else { 1 };
        let mut out = 40u32.to_le_bytes().to_vec();
        out.extend_from_slice(&(SIDE as i32).to_le_bytes());
        out.extend_from_slice(&stored_height.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&bit_count.to_le_bytes());
        out.resize(40, 0);
        let bgr = [RGB[2], RGB[1], RGB[0]];
        let row: Vec<u8> = match bit_count {
            4 => {
                let mut palette = vec![0u8; 16 * 4];
                palette[4..7].copy_from_slice(&bgr);
                out.extend_from_slice(&palette);
                vec![0x11; SIDE / 2]
            }
            24 => bgr.repeat(SIDE),
            _ => [bgr[0], bgr[1], bgr[2], alpha].repeat(SIDE),
        };
        (0..SIDE).for_each(|_| out.extend_from_slice(&row));
        for stored in 0..SIDE {
            let y = if top_down { stored } else { SIDE - 1 - stored };
            let mut bits = if y == 0 || y == SIDE - 1 { 0x81u8 } else { 0 };
            if y == 0 {
                bits |= 0x40;
            }
            out.extend_from_slice(&[bits, 0, 0, 0]);
        }
        out
    }

    #[test]
    fn ico_dib_and_mask_sets_alpha_transparency_and_falls_back_past_corrupt_entry() {
        let path = Path::new("");
        let pixel = |rgba: &[u8], x: usize, y: usize| -> [u8; 4] { rgba[(y * SIDE + x) * 4..][..4].try_into().unwrap() };
        for (bit_count, top_down, alpha) in [(4, false, 0), (24, false, 0), (24, true, 0), (32, false, 0), (32, true, 0)] {
            let name = format!("{bit_count} bpp, top-down {top_down}");
            let file = ico(&[(SIDE as u8, bit_count, &dib(bit_count, top_down, alpha))]);
            let decoded = decode(path, &file).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!((decoded.width, decoded.height), (SIDE, SIDE), "{name}: size");
            let rgba = &decoded.frames[0];
            for (x, y) in [(0, 0), (SIDE - 1, 0), (0, SIDE - 1), (SIDE - 1, SIDE - 1), (1, 0)] {
                assert_eq!(pixel(rgba, x, y)[3], 0, "{name}: the mask makes ({x}, {y}) transparent");
            }
            assert_eq!(pixel(rgba, SIDE / 2, SIDE / 2), [RGB[0], RGB[1], RGB[2], 255], "{name}: the centre is opaque, in its colour");
            assert_eq!(pixel(rgba, 1, SIDE - 1)[3], 255, "{name}: the mask's rows run the way the colour rows do");
        }
        // A 32-bit picture with alpha of its own keeps it and ignores the mask.
        let decoded = decode(path, &ico(&[(SIDE as u8, 32, &dib(32, false, 0x80))])).unwrap();
        assert!(decoded.frames[0].chunks_exact(4).all(|p| p[3] == 0x80), "a 32-bit icon's own alpha is kept");

        let mut partial = dib(32, false, 0x80);
        let pixels_end = 40 + SIDE * SIDE * 4;
        partial.truncate(pixels_end - 7);
        let decoded = decode(path, &ico(&[(SIDE as u8, 32, &partial)])).unwrap();
        assert_eq!(pixel(&decoded.frames[0], SIDE - 3, 0)[3], 0x80);
        assert!(decoded.frames[0][(SIDE - 2) * 4..SIDE * 4].iter().all(|&b| b == 0));
        partial.truncate(pixels_end - SIDE * 4);
        assert!(decode(path, &ico(&[(SIDE as u8, 32, &partial)])).is_err());

        // The largest entry is cut off after its header: the 8x8 one below it is read instead.
        let mut cut = dib(24, false, 0);
        cut[4..8].copy_from_slice(&32i32.to_le_bytes());
        cut[8..12].copy_from_slice(&64i32.to_le_bytes());
        cut.truncate(56);
        let good = dib(24, false, 0);
        let file = ico(&[(32, 24, &cut), (SIDE as u8, 24, &good)]);
        assert_eq!(image_size_by_data(&file, path).expect("sniff falls back"), (SIDE, SIDE), "the size of the entry decoded");
        let decoded = decode(path, &file).expect("decode falls back");
        assert_eq!((decoded.width, decoded.height, pixel(&decoded.frames[0], 0, 0)[3]), (SIDE, SIDE, 0), "the 8x8 entry, its mask applied");
        assert!(matches!(decode(path, &ico(&[(32, 24, &cut)])), Err(ImageError::BmpDecode(_))), "a cut-off entry alone says why");
        assert!(matches!(decode(path, &ico(&[])), Err(ImageError::UnsupportedFormat)), "no entry at all");
    }
}
