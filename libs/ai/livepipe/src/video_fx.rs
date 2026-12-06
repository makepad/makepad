//! Worker-side conversions for a live portrait or matte stream.

use jpeg_encoder::ColorType;
use makepad_zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use makepad_zune_jpeg::JpegDecoder;

/// Preserve aspect ratio on the model's 16-pixel grid. Until the camera
/// reports its dimensions, use the party camera's 4:3 landscape default.
pub fn live_size(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let aligned = |n: u32| (n / 16 * 16).max(16);
    let (w, h) = if width == 0 || height == 0 { (4, 3) } else { (width, height) };
    let long = aligned(max_side);
    let short = aligned((u64::from(w.min(h)) * u64::from(max_side) / u64::from(w.max(h))) as u32);
    if w >= h { (long, short) } else { (short, long) }
}

/// Keep at least one source-image step in every diffusion preset.
pub fn map_fx_intensity(intensity: f32) -> (u32, f32) {
    let x = if intensity.is_finite() { intensity.clamp(0.25, 0.85) } else { 0.60 };
    if x <= 0.45 {
        (3, 0.35 + (x - 0.25) / (0.45 - 0.25) * 0.15)
    } else if x <= 0.68 {
        (3, 0.60)
    } else {
        (4, 0.62 + (x - 0.68) / (0.85 - 0.68) * 0.11)
    }
}

/// Use the party's whole-word filter for a participant's style request.
pub fn kind_wish(wish: &str) -> bool {
    const SKIPPED: &[&str] = &[
        "nude", "naked", "nsfw", "sexy", "porn", "gore", "blood", "bloody", "corpse", "kill", "murder", "gun", "weapon",
        "knife", "wound", "ugly", "fat", "hate", "racist", "nazi", "drunk", "drugs", "vomit",
    ];
    !wish.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|word| SKIPPED.contains(&word))
}

pub fn wrap_portrait_prompt(style: &str) -> String {
    format!("Redraw this picture: {style}. Keep the people, their faces, poses and the framing.")
}

fn packed_len(w: u32, h: u32, channels: usize) -> Option<usize> {
    (w as usize).checked_mul(h as usize)?.checked_mul(channels)
}

/// Tightly packed luma followed by interleaved UV. Odd dimensions use a
/// final partial 2x2 chroma block, with both bytes of the pair present.
fn nv12_layout(w: u32, h: u32) -> Option<(usize, usize, usize)> {
    let y_len = packed_len(w, h, 1)?;
    let stride = (w.div_ceil(2) as usize).checked_mul(2)?;
    let total = y_len.checked_add(stride.checked_mul(h.div_ceil(2) as usize)?)?;
    Some((y_len, stride, total))
}

/// Sample the packed NV12 source directly at the output resolution. Both
/// conversion functions reuse the output allocation and clear it on invalid input.
pub fn nv12_to_rgb_scaled(nv12: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, out: &mut Vec<u8>) {
    out.clear();
    let Some((y_len, uv_stride, total)) = nv12_layout(sw, sh) else { return };
    let Some(len) = packed_len(dw, dh, 3) else { return };
    if sw == 0 || sh == 0 || len == 0 || nv12.len() != total || out.try_reserve_exact(len).is_err() { return; }
    for y in 0..dh {
        let sy = (u64::from(y) * u64::from(sh) / u64::from(dh)) as usize;
        let luma = sy * sw as usize;
        let chroma = y_len + sy / 2 * uv_stride;
        for x in 0..dw {
            let sx = (u64::from(x) * u64::from(sw) / u64::from(dw)) as usize;
            let uv = chroma + (sx & !1);
            out.extend_from_slice(&crate::yuv_to_rgb(nv12[luma + sx].into(), nv12[uv].into(), nv12[uv + 1].into()));
        }
    }
}

/// BT.601 studio-range luma, with chroma averaged across each 2x2 block.
pub fn rgb_to_nv12(rgb: &[u8], w: u32, h: u32, out: &mut Vec<u8>) {
    out.clear();
    let Some((y_len, uv_stride, total)) = nv12_layout(w, h) else { return };
    if total == 0 || packed_len(w, h, 3) != Some(rgb.len()) || out.try_reserve_exact(total).is_err() { return; }
    out.resize(total, 0);
    let (luma, chroma) = out.split_at_mut(y_len);
    let (w, h) = (w as usize, h as usize);
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let (mut sum_u, mut sum_v, mut count) = (0, 0, 0);
            for row in y..(y + 2).min(h) {
                for col in x..(x + 2).min(w) {
                    let i = row * w + col;
                    let (r, g, b) = (i32::from(rgb[3 * i]), i32::from(rgb[3 * i + 1]), i32::from(rgb[3 * i + 2]));
                    luma[i] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                    sum_u += -38 * r - 74 * g + 112 * b;
                    sum_v += 112 * r - 94 * g - 18 * b;
                    count += 1;
                }
            }
            let uv = y / 2 * uv_stride + x;
            // Shift into the positive studio range before rounding.
            let chroma_sample = |sum| ((sum + count * (128 * 256 + 128)) / (count * 256)) as u8;
            chroma[uv] = chroma_sample(sum_u);
            chroma[uv + 1] = chroma_sample(sum_v);
        }
    }
}

fn encode_jpeg(data: &[u8], w: u32, h: u32, quality: u8, color: ColorType) -> Result<Vec<u8>, String> {
    let channels = if color == ColorType::Luma { 1 } else { 3 };
    if w == 0 || h == 0 || packed_len(w, h, channels) != Some(data.len()) {
        return Err(format!("invalid JPEG input: {w}x{h}, {} bytes", data.len()));
    }
    let w = u16::try_from(w).map_err(|_| "JPEG width exceeds 65535")?;
    let h = u16::try_from(h).map_err(|_| "JPEG height exceeds 65535")?;
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, quality).encode(data, w, h, color).map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn encode_jpeg_rgb(rgb: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>, String> {
    encode_jpeg(rgb, w, h, quality, ColorType::Rgb)
}

pub fn encode_jpeg_gray8(gray: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>, String> {
    encode_jpeg(gray, w, h, quality, ColorType::Luma)
}

fn decode_jpeg(bytes: &[u8], max_w: u32, max_h: u32, color: ColorSpace) -> Result<(u32, u32, Vec<u8>), String> {
    // Match the party's hard pixel limit in addition to the stream's negotiated dimensions.
    const MAX_PIXELS: usize = 16 * 1024 * 1024;
    let options = DecoderOptions::default().set_max_width(max_w as usize).set_max_height(max_h as usize)
        .jpeg_set_out_colorspace(color);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().map_err(|e| format!("JPEG header: {e:?}"))?;
    let (w, h) = decoder.dimensions().ok_or("missing JPEG dimensions")?;
    let n = w.checked_mul(h).ok_or("JPEG dimensions overflow")?;
    if n == 0 || n > MAX_PIXELS || w > max_w as usize || h > max_h as usize {
        return Err(format!("JPEG dimensions {w}x{h} exceed stream limits"));
    }
    let data = decoder.decode().map_err(|e| format!("JPEG decode: {e:?}"))?;
    let data = if color == ColorSpace::RGB && data.len() == n {
        // The decoder can retain the source's single luma channel.
        data.into_iter().flat_map(|l| [l; 3]).collect()
    } else if data.len() == n * color.num_components() {
        data
    } else {
        return Err("unexpected JPEG output channel count".into());
    };
    Ok((w as u32, h as u32, data))
}

pub fn decode_jpeg_rgb(bytes: &[u8], max_w: u32, max_h: u32) -> Result<(u32, u32, Vec<u8>), String> {
    decode_jpeg(bytes, max_w, max_h, ColorSpace::RGB)
}

pub fn decode_jpeg_gray8(bytes: &[u8], max_w: u32, max_h: u32) -> Result<(u32, u32, Vec<u8>), String> {
    decode_jpeg(bytes, max_w, max_h, ColorSpace::Luma)
}

/// Copy the coded picture losslessly, dropping application metadata,
/// thumbnails, comments (including between scans), and bytes after EOI.
pub fn strip_jpeg_metadata(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut rest = bytes.strip_prefix(&[0xff, 0xd8]).ok_or("missing JPEG SOI")?;
    let mut out = vec![0xff, 0xd8];
    let (mut in_scan, mut saw_frame, mut saw_scan) = (false, false, false);
    loop {
        if in_scan {
            let end = rest.iter().position(|&b| b == 0xff).ok_or("truncated JPEG scan")?;
            out.extend_from_slice(&rest[..end]);
            rest = &rest[end..];
        }
        rest = rest.strip_prefix(&[0xff]).ok_or("missing JPEG marker")?;
        while let Some(tail) = rest.strip_prefix(&[0xff]) { rest = tail; }
        let (&marker, tail) = rest.split_first().ok_or("truncated JPEG marker")?;
        rest = tail;
        if in_scan && matches!(marker, 0 | 0xd0..=0xd7) {
            out.extend([0xff, marker]);
            continue;
        }
        if marker == 0xd9 && saw_frame && saw_scan {
            out.extend([0xff, marker]);
            return Ok(out);
        }
        if marker == 0x01 {
            out.extend([0xff, marker]);
            continue;
        }
        if matches!(marker, 0 | 0xd0..=0xd9) { return Err("unexpected JPEG marker".into()); }
        let len = rest.get(..2).ok_or("truncated JPEG segment")?;
        let size = usize::from(u16::from_be_bytes([len[0], len[1]]));
        if size < 2 { return Err("invalid JPEG segment length".into()); }
        let segment = rest.get(..size).ok_or("truncated JPEG segment")?;
        rest = &rest[size..];
        // Keep a standard thumbnail-free JFIF header. Other APP0 contents are private.
        let jfif = marker == 0xe0 && size == 16 && segment[2..].starts_with(b"JFIF\0") && segment[14..] == [0, 0];
        if jfif || !matches!(marker, 0xe0..=0xef | 0xfe) {
            out.extend([0xff, marker]);
            out.extend_from_slice(segment);
        }
        saw_frame |= matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf);
        in_scan = marker == 0xda;
        saw_scan |= in_scan;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_ai_hub::backend::img2img_start_step;

    #[test]
    fn map_fx_intensity_never_crosses_step_zero_cliff() {
        for i in 0..=100 {
            let (steps, strength) = map_fx_intensity(i as f32 / 100.0);
            assert!(img2img_start_step(strength, steps) >= 1, "step zero at {i}%");
        }
        assert_eq!(map_fx_intensity(0.0), (3, 0.35));
        assert_eq!(map_fx_intensity(0.6), (3, 0.60));
        let (steps, strength) = map_fx_intensity(1.0);
        assert!(steps == 4 && (strength - 0.73).abs() < 0.00001);
        for x in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(map_fx_intensity(x), (3, 0.60));
        }
    }

    #[test]
    fn nv12_rgb_roundtrip_and_live_size_multiples_of_16() {
        assert_eq!(live_size(1280, 720, 512), (512, 288));
        assert_eq!(live_size(1280, 720, 320), (320, 176));
        assert_eq!(live_size(720, 1280, 320), (176, 320));
        // Two red columns and one blue: exercises the partial UV block.
        let rgb = [255, 0, 0, 255, 0, 0, 0, 0, 255].repeat(3);
        let (mut nv12, mut decoded) = (Vec::new(), Vec::new());
        rgb_to_nv12(&rgb, 3, 3, &mut nv12);
        assert_eq!(&nv12[9..], &[90, 240, 240, 110, 90, 240, 240, 110]);
        nv12_to_rgb_scaled(&nv12, 3, 3, 3, 3, &mut decoded);
        assert_eq!(rgb.len(), decoded.len());
        assert!(rgb.iter().zip(&decoded).all(|(&x, &y)| x.abs_diff(y) <= 2));
        nv12_to_rgb_scaled(&nv12, 3, 3, 6, 1, &mut decoded);
        assert!(decoded[..12].chunks_exact(3).all(|p| p[0] >= 253));
        assert!(decoded[12..].chunks_exact(3).all(|p| p[2] >= 253));
        nv12_to_rgb_scaled(&nv12[..9], 3, 3, 3, 3, &mut decoded);
        assert!(decoded.is_empty(), "a truncated UV plane cannot reuse stale output");
    }

    #[test]
    fn jpeg_frame_and_matte_respect_dimensions_and_discard_metadata() {
        let gray = encode_jpeg_gray8(&[103; 15], 5, 3, 82).unwrap();
        assert_eq!(decode_jpeg_gray8(&gray, 5, 3).unwrap(), (5, 3, vec![103; 15]));
        assert_eq!(decode_jpeg_rgb(&gray, 5, 3).unwrap().2, vec![103; 45]);
        let rgb = encode_jpeg_rgb(&[128; 45], 5, 3, 80).unwrap();
        let private = [0xff, 0xfe, 0, 6, b'n', b'o', b't', b'e'];
        let mut tagged = rgb.clone();
        tagged.splice(2..2, private);
        let eoi = tagged.len() - 2;
        tagged.splice(eoi..eoi, private);
        tagged.extend_from_slice(b"trailer");
        let clean = strip_jpeg_metadata(&tagged).unwrap();
        assert_eq!(clean, rgb);
        assert_eq!(decode_jpeg_rgb(&clean, 5, 3).unwrap().2.len(), 45);
        assert!(decode_jpeg_rgb(&clean, 4, 3).is_err());
        assert!(decode_jpeg_rgb(&clean, 5, 2).is_err());
        assert!(strip_jpeg_metadata(&rgb[..rgb.len() - 2]).is_err());
    }
}
