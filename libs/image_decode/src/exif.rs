#![forbid(unsafe_code)]

//! EXIF orientation: reading the Orientation tag from a picture's bytes or its TIFF block, and
//! turning decoded pixels by it (or back).

use crate::Decoded;

/// Applies the EXIF orientation found in a still picture's raw `exif` TIFF block (as handed
/// back by the format decoders) so its pixels display upright.
pub(crate) fn orient(still: Decoded, exif: Option<&[u8]>) -> Decoded {
    apply_exif_orientation(still, exif.and_then(tiff_orientation).unwrap_or(1))
}

/// Returns the size of an image that's `width` x `height` once its EXIF orientation is applied.
pub fn get_oriented_size((width, height): (usize, usize), exif: Option<&[u8]>) -> (usize, usize) {
    match exif.and_then(tiff_orientation) {
        Some(5..=8) => (height, width),
        _ => (width, height),
    }
}

/// Reads the Orientation tag (0x0112) from a TIFF/EXIF block that begins at the
/// byte-order marker ("II" little-endian or "MM" big-endian). Returns the value
/// only when it's a valid 1-8.
pub fn tiff_orientation(tiff: &[u8]) -> Option<u16> {
    // Some sources (e.g. WebP EXIF chunks) keep the JPEG-style "Exif\0\0" prefix.
    let tiff = tiff.strip_prefix(b"Exif\0\0").unwrap_or(tiff);
    let little_endian = match tiff.get(0..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    // checked_add so an attacker-controlled near-usize::MAX offset can't overflow
    // (and panic on 32-bit builds) before the bounds check runs.
    let u16_at = |off: usize| -> Option<u16> {
        let b = tiff.get(off..off.checked_add(2)?)?;
        Some(if little_endian { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let b = tiff.get(off..off.checked_add(4)?)?;
        Some(if little_endian { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) })
    };
    if u16_at(2)? != 0x002A {
        return None;
    }
    let ifd0 = u32_at(4)? as usize;
    let count = u16_at(ifd0)? as usize;
    for n in 0..count {
        let entry = ifd0 + 2 + n * 12;
        if u16_at(entry)? == 0x0112 {
            // Orientation is a SHORT: its value sits in the first 2 bytes of the
            // entry's value field (offset 8 within the 12-byte entry).
            let v = u16_at(entry + 8)?;
            return (1..=8).contains(&v).then_some(v);
        }
    }
    None
}

/// Rotates/flips a still picture per its EXIF `orientation` (1-8) so it displays upright.
/// Orientation 1 (or anything out of range, or an animation) is returned unchanged.
pub fn apply_exif_orientation(still: Decoded, orientation: u16) -> Decoded {
    if orientation <= 1 || orientation > 8 || still.frames.len() != 1 {
        return still;
    }
    let Some((dst, dw, dh)) = orient_rgba(&still.frames[0], still.width, still.height, orientation) else { return still };
    Decoded::still(dst, dw, dh)
}

/// Turn a validated frame of any sample depth. Returns no allocation for
/// identity orientation or for a buffer that does not match the dimensions.
pub fn orient_rgba<T: Copy + Default>(src: &[T], w: usize, h: usize, orientation: u16) -> Option<(Vec<T>, usize, usize)> {
    if !(2..=8).contains(&orientation) || w == 0 || h == 0 || w.checked_mul(h)?.checked_mul(4)? != src.len() {
        return None;
    }
    Some(turn_rgba(src, w, h, orientation))
}

/// `w` x `h` RGBA pixels of any sample width turned by EXIF `orientation` (2-8): the turned
/// pixels, their width and their height. `src` holds at least `w * h * 4` samples.
pub(crate) fn turn_rgba<T: Copy + Default>(src: &[T], w: usize, h: usize, orientation: u16) -> (Vec<T>, usize, usize) {
    // Orientations 5-8 are 90°/diagonal turns, which swap width and height.
    let swap = matches!(orientation, 5..=8);
    let (dw, dh) = if swap { (h, w) } else { (w, h) };
    let mut dst = vec![T::default(); dw * dh * 4];
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = match orientation {
                2 => (w - 1 - x, y),         // mirror horizontal
                3 => (w - 1 - x, h - 1 - y), // rotate 180°
                4 => (x, h - 1 - y),         // mirror vertical
                5 => (y, x),                 // transpose
                6 => (h - 1 - y, x),         // rotate 90° CW
                7 => (h - 1 - y, w - 1 - x), // transverse
                8 => (y, w - 1 - x),         // rotate 90° CCW
                _ => (x, y),
            };
            let (d, s) = ((dy * dw + dx) * 4, (y * w + x) * 4);
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    (dst, dw, dh)
}

/// The orientation that undoes `orientation`: `apply_exif_orientation(apply_exif_orientation(p, o),
/// inverse_exif_orientation(o))` is `p` again. The quarter turns 6 and 8 undo each other; the
/// mirrors, the half turn and the two diagonal flips (2, 3, 4, 5, 7) undo themselves.
pub fn inverse_exif_orientation(orientation: u16) -> u16 {
    match orientation {
        6 => 8,
        8 => 6,
        o @ 2..=7 => o,
        _ => 1,
    }
}

/// The EXIF block a PNG carries before its image data: an `eXIf` chunk, else the hex-encoded
/// `Raw profile type exif` (or `APP1`) text chunk image tools write (whose inflated text the
/// decoder's `info` holds). EXIF after the first `IDAT` is ignored, as CSS Images 3 §5.1 says of
/// late metadata; the decoder reads to `IEND`, so the order comes from the chunks themselves.
pub(crate) fn png_header_exif(data: &[u8], info: &makepad_zune_png::PngInfo) -> Option<Vec<u8>> {
    let is_raw_profile = |k: &[u8]| k.eq_ignore_ascii_case(b"Raw profile type exif") || k.eq_ignore_ascii_case(b"Raw profile type APP1");
    let mut pos = 8usize;
    let mut raw_profile_early = false;
    loop {
        let len = u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?) as usize;
        let body = data.get(pos + 8..pos.checked_add(8)?.checked_add(len)?)?;
        match data.get(pos + 4..pos + 8)? {
            b"eXIf" => return Some(body.to_vec()),
            b"zTXt" | b"tEXt" | b"iTXt" => {
                raw_profile_early |= body.split(|&b| b == 0).next().is_some_and(is_raw_profile);
            }
            b"IDAT" | b"IEND" => break,
            _ => {}
        }
        pos = pos.checked_add(12)?.checked_add(len)?;
    }
    if !raw_profile_early {
        return None;
    }
    let raw = info.ztxt_chunk.iter().map(|c| (&c.keyword, &c.text))
        .chain(info.text_chunk.iter().map(|c| (&c.keyword, &c.text)))
        .find(|(k, _)| is_raw_profile(k))?;
    raw_profile_bytes(raw.1)
}

/// Decodes an ImageMagick raw profile: `\n<name>\n<decimal length>\n<hex digits, wrapped>`.
fn raw_profile_bytes(text: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(text).ok()?;
    let mut parts = text.split_ascii_whitespace();
    let _name = parts.next()?;
    let len: usize = parts.next()?.parse().ok()?;
    let mut out = Vec::with_capacity(len.min(1 << 20));
    let mut hi = None;
    for c in parts.flat_map(str::chars) {
        let v = c.to_digit(16)? as u8;
        match hi.take() {
            None => hi = Some(v),
            Some(h) => out.push(h << 4 | v),
        }
        if out.len() == len {
            break;
        }
    }
    (out.len() == len).then_some(out)
}

/// The EXIF orientation (1-8) an encoded still picture carries before its image data, read from
/// its headers without decoding pixels: a JPEG's APP1 `Exif` segment, a PNG's early `eXIf` or raw
/// profile text, a WebP's `EXIF` chunk. 1 when it has none (or for an animation).
pub fn extract_exif_orientation(bytes: &[u8]) -> u8 {
    let tiff = if bytes.starts_with(&[0xFF, 0xD8]) {
        jpeg_app1_exif(bytes).map(<[u8]>::to_vec)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut decoder = makepad_zune_png::PngDecoder::new(makepad_zune_png::makepad_zune_core::bytestream::ZCursor::new(bytes));
        match decoder.decode_headers() {
            Ok(()) if !decoder.is_animated() => decoder.info().and_then(|info| png_header_exif(bytes, info)),
            _ => None,
        }
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        webp_exif_chunk(bytes).map(<[u8]>::to_vec)
    } else {
        None
    };
    tiff.as_deref().and_then(tiff_orientation).unwrap_or(1) as u8
}

/// A JPEG's first APP1 segment that holds `Exif\0\0` and a TIFF block, found by walking the
/// marker segments up to the start of scan.
fn jpeg_app1_exif(bytes: &[u8]) -> Option<&[u8]> {
    let mut pos = 2;
    loop {
        if *bytes.get(pos)? != 0xFF {
            return None;
        }
        let marker = *bytes.get(pos + 1)?;
        if marker == 0xFF {
            pos += 1;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([*bytes.get(pos + 2)?, *bytes.get(pos + 3)?]) as usize;
        let seg = bytes.get(pos + 4..pos.checked_add(2)?.checked_add(len)?)?;
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return Some(&seg[6..]);
        }
        pos = pos + 2 + len;
    }
}

/// A WebP's `EXIF` chunk, found by walking its RIFF chunks.
fn webp_exif_chunk(bytes: &[u8]) -> Option<&[u8]> {
    let mut pos = 12usize;
    loop {
        let tag = bytes.get(pos..pos + 4)?;
        let len = u32::from_le_bytes(bytes.get(pos + 4..pos + 8)?.try_into().ok()?) as usize;
        let body = bytes.get(pos + 8..pos.checked_add(8)?.checked_add(len)?)?;
        if tag == b"EXIF" {
            return Some(body);
        }
        if tag == b"ANMF" || tag == b"ANIM" {
            return None;
        }
        pos = pos + 8 + len + (len & 1);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use makepad_zune_png::makepad_zune_core::{bit_depth::BitDepth, colorspace::ColorSpace, options::EncoderOptions};

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { 0xEDB8_8320 ^ (crc >> 1) } else { crc >> 1 };
            }
        }
        !crc
    }

    /// A big-endian TIFF block whose one IFD entry is `Orientation = o`.
    fn tiff(o: u16) -> Vec<u8> {
        let mut t = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
        t.extend_from_slice(&o.to_be_bytes());
        t.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        t
    }

    /// `png` with an `eXIf` chunk carrying orientation `o` spliced in before its first `IDAT`,
    /// or before `IEND` when `late`.
    pub(crate) fn with_exif(png: &[u8], o: u16, late: bool) -> Vec<u8> {
        with_chunk(png, b"eXIf", &tiff(o), late)
    }

    /// `png` with one more chunk before its first `IDAT`, or before `IEND` when `late`.
    fn with_chunk(png: &[u8], kind: &[u8; 4], body: &[u8], late: bool) -> Vec<u8> {
        let at = png.windows(4).position(|w| w == if late { b"IEND" } else { b"IDAT" }).unwrap() - 4;
        let mut chunk = (body.len() as u32).to_be_bytes().to_vec();
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(body);
        chunk.extend_from_slice(&crc32(&chunk[4..]).to_be_bytes());
        [&png[..at], &chunk, &png[at..]].concat()
    }

    #[test]
    fn exif_inverse_orientation_roundtrips_all_eight_orientations_and_png_post_idat() {
        let (w, h) = (3usize, 2usize);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 40, 255 - i as u8 * 40, i as u8, 255]).collect();
        let still = || Decoded::still(rgba.clone(), w, h);
        for o in 1..=8u16 {
            let turned = apply_exif_orientation(still(), o);
            let expect_size = if o >= 5 { (h, w) } else { (w, h) };
            assert_eq!((turned.width, turned.height), expect_size, "orientation {o} swaps axes only for 5-8");
            assert!(o == 1 || turned.frames[0] != rgba, "orientation {o} moves the pixels of an asymmetric picture");
            let back = apply_exif_orientation(turned, inverse_exif_orientation(o));
            assert_eq!((back.width, back.height, &back.frames[0]), (w, h, &rgba), "orientation {o} undone by {}", inverse_exif_orientation(o));
        }
        assert_eq!(inverse_exif_orientation(0), 1, "an out-of-range orientation inverts to the identity");

        let mut png = Vec::new();
        makepad_zune_png::PngEncoder::new(&rgba, EncoderOptions::new(w, h, ColorSpace::RGBA, BitDepth::Eight)).encode(&mut png).unwrap();
        let early = with_exif(&png, 6, false);
        let late = with_exif(&png, 6, true);
        assert_eq!(extract_exif_orientation(&png), 1, "no EXIF reads as upright");
        assert_eq!(extract_exif_orientation(&early), 6, "an eXIf before IDAT is read");
        assert_eq!(extract_exif_orientation(&late), 1, "an eXIf after IDAT is ignored");
        let decoded = crate::decode_png(&early, &crate::Limits::DEFAULT).unwrap();
        assert_eq!((decoded.width, decoded.height), (h, w), "the early eXIf turns the decoded picture");
        let decoded = crate::decode_png(&late, &crate::Limits::DEFAULT).unwrap();
        assert_eq!((decoded.width, decoded.height, &decoded.frames[0]), (w, h, &rgba), "the late eXIf leaves it as stored");
    }

    /// `text` as a zlib stream of one stored block.
    fn stored_zlib(text: &[u8]) -> Vec<u8> {
        let (a, b) = text.iter().fold((1u32, 0u32), |(a, b), &v| ((a + u32::from(v)) % 65521, (b + a + u32::from(v)) % 65521));
        let len = text.len() as u16;
        [&[0x78, 0x01, 0x01][..], &len.to_le_bytes(), &(!len).to_le_bytes(), text, &(b << 16 | a).to_be_bytes()].concat()
    }

    #[test]
    fn compressed_png_metadata_expands_within_one_allowance() {
        let grey = |w: usize, h: usize| {
            let mut png = Vec::new();
            makepad_zune_png::PngEncoder::new(&vec![0; w * h], EncoderOptions::new(w, h, ColorSpace::Luma, BitDepth::Eight)).encode(&mut png).unwrap();
            png
        };
        // The pixel data of a blank picture: a few KB that inflate to 4 MB and a little.
        let blank = grey(4096, 1024);
        let mut zeros = Vec::new();
        let mut chunks = &blank[8..];
        while let Some((head, tail)) = chunks.split_first_chunk::<8>() {
            let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
            if &head[4..] == b"IDAT" { zeros.extend_from_slice(&tail[..len]); }
            chunks = &tail[len + 4..];
        }
        assert!(zeros.len() < 100_000, "the pixels compress: {}", zeros.len());

        let hex: String = tiff(6).iter().map(|b| format!("{b:02x}")).collect();
        let profile = format!("\nexif\n{}\n{hex}\n", tiff(6).len());
        let text = |keyword: &str, stream: &[u8]| [keyword.as_bytes(), &[0, 0], stream].concat();
        let mut png = with_chunk(&grey(3, 2), b"zTXt", &text("Raw profile type exif", &stored_zlib(profile.as_bytes())), false);
        for _ in 0..8 {
            png = with_chunk(&png, b"zTXt", &text("Comment", &zeros), false);
        }
        png = with_chunk(&png, b"iCCP", &text("Profile", &zeros), false);

        let mut decoder = makepad_zune_png::PngDecoder::new(makepad_zune_png::makepad_zune_core::bytestream::ZCursor::new(&png));
        decoder.decode_headers().unwrap();
        let info = decoder.info().unwrap();
        let held: usize = info.ztxt_chunk.iter().map(|c| c.text.capacity()).sum();
        assert!((8 << 20..=16 << 20).contains(&held), "the texts within the allowance are kept, the others left out: {held}");
        assert_eq!(info.ztxt_chunk[0].text, profile.as_bytes());
        assert!(info.ztxt_chunk[0].text.capacity() < 1024, "a small text holds no more than itself");
        assert!(info.icc_profile.is_none(), "the profile shares the allowance");

        let path = std::path::Path::new("");
        assert_eq!(crate::image_size_by_data(&png, path).unwrap(), (2, 3), "its raw profile still turns it");
        let decoded = crate::decode(path, &png).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 3));
    }
}
