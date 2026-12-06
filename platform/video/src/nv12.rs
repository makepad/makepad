//! RGB <-> NV12 (4:2:0) and RGB <-> NV24 (4:4:4) in any [`VideoColor`]'s matrix and range,
//! with the fixed-point coefficients of [`VideoColor::yuv_to_rgb_fixed`] /
//! [`VideoColor::rgb_to_yuv_fixed`] (BT.709 limited range is the classic
//! integer maths). Primaries and HDR transfers are not converted here: a
//! picture that needs them is drawn by the GPU pass (`mod.draw.VideoColor`).
//!
//! NV12 layout: `height` rows of Y (one byte per pixel) followed by
//! `height/2` rows of interleaved UV (one U,V byte pair per 2x2 pixel block).
//! All helpers require even `width`/`height` and tightly packed planes
//! (stride == width).

use crate::color::VideoColor;

/// Byte size of one tightly packed NV12 frame.
pub fn nv12_frame_size(width: u32, height: u32) -> usize {
    let w = width as usize;
    let h = height as usize;
    w * h + w * (h / 2)
}

/// The visible top-left rectangle made of complete 2x2 chroma blocks.
pub(crate) fn even_size(width: u32, height: u32) -> Option<(u32, u32)> {
    let size = (width & !1, height & !1);
    (size.0 != 0 && size.1 != 0).then_some(size)
}

/// Pack two strided planes, discarding an odd final column or row.
#[cfg(any(test, all(target_os = "linux", not(makepad_os)), target_os = "windows", target_vendor = "apple"))]
pub(crate) fn tight_nv12_into(
    y: &[u8], y_stride: usize, uv: &[u8], uv_stride: usize,
    width: u32, height: u32, out: &mut Vec<u8>,
) -> Option<(u32, u32)> {
    let size = even_size(width, height)?;
    let (w, h) = (size.0 as usize, size.1 as usize);
    // Include only the active bytes on the last row. Its trailing padding is optional.
    fn plane(bytes: &[u8], stride: usize, w: usize, rows: usize) -> Option<&[u8]> {
        if stride < w { return None }
        bytes.get(..stride.checked_mul(rows - 1)?.checked_add(w)?)
    }
    let y = plane(y, y_stride, w, h)?;
    let uv = plane(uv, uv_stride, w, h / 2)?;
    let len = w.checked_mul(h.checked_add(h / 2)?)?;
    out.try_reserve_exact(len.saturating_sub(out.len())).ok()?;
    out.clear();
    for (bytes, stride) in [(y, y_stride), (uv, uv_stride)] {
        if stride == w {
            out.extend_from_slice(bytes);
        } else {
            for row in bytes.chunks(stride) {
                out.extend_from_slice(row.get(..w)?);
            }
        }
    }
    Some(size)
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Convert tightly packed RGB(x) pixels to NV12. `pixel_stride` is 3 for RGB
/// and 4 for RGBA (alpha ignored). `out` is resized to fit.
pub fn rgbx_to_nv12(rgb: &[u8], width: u32, height: u32, pixel_stride: usize, color: VideoColor, out: &mut Vec<u8>) {
    let k = color.rgb_to_yuv_fixed();
    let w = width as usize;
    let h = height as usize;
    debug_assert!(w % 2 == 0 && h % 2 == 0);
    debug_assert!(rgb.len() >= w * h * pixel_stride);
    out.clear();
    out.resize(nv12_frame_size(width, height), 0);
    let (y_plane, uv_plane) = out.split_at_mut(w * h);

    for by in 0..h / 2 {
        let uv_row = &mut uv_plane[by * w..by * w + w];
        for bx in 0..w / 2 {
            // 2x2 block: per-pixel Y, averaged chroma.
            let mut sum_u = 0i32;
            let mut sum_v = 0i32;
            for dy in 0..2 {
                let y = by * 2 + dy;
                for dx in 0..2 {
                    let x = bx * 2 + dx;
                    let p = (y * w + x) * pixel_stride;
                    let r = rgb[p] as i32;
                    let g = rgb[p + 1] as i32;
                    let b = rgb[p + 2] as i32;
                    let luma = ((k.ky[0] * r + k.ky[1] * g + k.ky[2] * b) >> 8) + k.y_offset;
                    y_plane[y * w + x] = clamp_u8(luma);
                    sum_u += (k.ku[0] * r + k.ku[1] * g + k.ku[2] * b) >> 8;
                    sum_v += (k.kv[0] * r + k.kv[1] * g + k.kv[2] * b) >> 8;
                }
            }
            uv_row[bx * 2] = clamp_u8((sum_u + 2) / 4 + 128);
            uv_row[bx * 2 + 1] = clamp_u8((sum_v + 2) / 4 + 128);
        }
    }
}

/// Convert tightly packed RGB or RGBA to NV24: one Y byte per pixel followed
/// by one interleaved U,V pair per pixel in the same row order.
pub fn rgbx_to_nv24(rgb: &[u8], width: u32, height: u32, pixel_stride: usize, color: VideoColor, out: &mut Vec<u8>) {
    let pixels = width as usize * height as usize;
    let k = color.rgb_to_yuv_fixed();
    out.resize(pixels * 3, 0);
    let (y_plane, uv_plane) = out.split_at_mut(pixels);
    let rgb = &rgb[..pixels * pixel_stride];
    for ((p, y), uv) in rgb.chunks_exact(pixel_stride).zip(y_plane).zip(uv_plane.chunks_exact_mut(2)) {
        let (r, g, b) = (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]));
        let channel = |k: [i32; 3]| (k[0] * r + k[1] * g + k[2] * b) >> 8;
        *y = clamp_u8(channel(k.ky) + k.y_offset);
        uv[0] = clamp_u8(channel(k.ku) + 128);
        uv[1] = clamp_u8(channel(k.kv) + 128);
    }
}

/// Convert tightly packed RGB8 (3 bytes/pixel) to NV12.
pub fn rgb8_to_nv12(rgb: &[u8], width: u32, height: u32, color: VideoColor, out: &mut Vec<u8>) {
    rgbx_to_nv12(rgb, width, height, 3, color, out);
}

/// Convert tightly packed RGBA8 (4 bytes/pixel, alpha ignored) to NV12.
pub fn rgba8_to_nv12(rgba: &[u8], width: u32, height: u32, color: VideoColor, out: &mut Vec<u8>) {
    rgbx_to_nv12(rgba, width, height, 4, color, out);
}

/// NV12 → packed BGRA u32 (`0xAARRGGBB`, i.e. b,g,r,a in memory), ONE
/// pass, no intermediate RGB plane. The VJ's reverse/scratch tier converts
/// hundreds of megabytes a second on giant screen-capture frames; the
/// two-pass rgb8-then-repack shape it used before doubled the memory
/// traffic and cost roughly half of its per-frame budget.
pub fn nv12_to_bgra_u32(nv12: &[u8], width: u32, height: u32, color: VideoColor, out: &mut Vec<u32>) {
    let f = color.yuv_to_rgb_fixed();
    let k = f.k;
    let w = width as usize;
    let h = height as usize;
    debug_assert!(w % 2 == 0 && h % 2 == 0);
    debug_assert!(nv12.len() >= nv12_frame_size(width, height));
    out.clear();
    out.resize(w * h, 0);
    let (y_plane, uv_plane) = nv12.split_at(w * h);
    for y in 0..h {
        let uv_row = &uv_plane[(y / 2) * w..(y / 2) * w + w];
        let y_row = &y_plane[y * w..y * w + w];
        let out_row = &mut out[y * w..y * w + w];
        for x in 0..w {
            let c = y_row[x] as i32 - f.y_offset;
            let d = uv_row[(x / 2) * 2] as i32 - 128;
            let e = uv_row[(x / 2) * 2 + 1] as i32 - 128;
            let r = (k[0][0] * c + k[0][1] * d + k[0][2] * e + 128) >> 8;
            let g = (k[1][0] * c + k[1][1] * d + k[1][2] * e + 128) >> 8;
            let b = (k[2][0] * c + k[2][1] * d + k[2][2] * e + 128) >> 8;
            out_row[x] = 0xff00_0000
                | ((clamp_u8(r) as u32) << 16)
                | ((clamp_u8(g) as u32) << 8)
                | clamp_u8(b) as u32;
        }
    }
}

/// Convert tightly packed NV12 to RGB8. Invalid geometry or short input returns
/// false and a black picture. If the RGB buffer cannot be allocated, it is empty.
pub fn nv12_to_rgb8(nv12: &[u8], width: u32, height: u32, color: VideoColor, out: &mut Vec<u8>) -> bool {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    let reject = || {
        if !REPORTED.swap(true, Ordering::Relaxed) {
            let _ = writeln!(std::io::stderr().lock(), "[video] cannot convert {width}x{height} NV12 ({} bytes) to RGB8", nv12.len());
        }
        false
    };
    let (w, h) = (width as usize, height as usize);
    let Some(len) = w.checked_mul(h).and_then(|n| n.checked_mul(3)) else {
        out.clear();
        return reject();
    };
    if out.try_reserve_exact(len.saturating_sub(out.len())).is_err() {
        out.clear();
        return reject();
    }
    if even_size(width, height) != Some((width, height)) || nv12.len() < nv12_frame_size(width, height) {
        out.clear();
        out.resize(len, 0);
        return reject();
    }
    out.resize(len, 0);
    let f = color.yuv_to_rgb_fixed();
    let (y_plane, uv_plane) = nv12.split_at(w * h);
    for y in 0..h {
        let uv = &uv_plane[(y / 2) * w..(y / 2 + 1) * w];
        biplanar_row_to_rgb8(&y_plane[y * w..(y + 1) * w], uv, false, &f, &mut out[y * w * 3..(y + 1) * w * 3]);
    }
    true
}

/// Convert one visible row. Padded surfaces supply only their active samples.
pub(crate) fn biplanar_row_to_rgb8(y: &[u8], uv: &[u8], full_chroma: bool, f: &crate::color::YuvToRgbFixed, out: &mut [u8]) {
    let shift = usize::from(!full_chroma);
    for (x, (&luma, rgb)) in y.iter().zip(out.chunks_exact_mut(3)).enumerate() {
        let pair = 2 * (x >> shift);
        let c = i32::from(luma) - f.y_offset;
        let d = i32::from(uv[pair]) - 128;
        let e = i32::from(uv[pair + 1]) - 128;
        for (sample, k) in rgb.iter_mut().zip(&f.k) {
            *sample = clamp_u8((k[0] * c + k[1] * d + k[2] * e + 128) >> 8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_size_requires_a_complete_chroma_block() {
        assert_eq!(even_size(5, 3), Some((4, 2)));
        assert_eq!(even_size(4, 2), Some((4, 2)));
        assert_eq!(even_size(1, 8), None);
        assert_eq!(even_size(8, 1), None);
    }

    #[test]
    fn tight_nv12_crops_strided_planes() {
        // A 5x3 picture in a surface with four luma rows before UV, and independent strides.
        let y = [1, 2, 3, 4, 5, 99, 99, 99, 6, 7, 8, 9, 10, 99, 99, 99,
                 11, 12, 13, 14, 15, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99];
        let uv = [40, 80, 41, 81, 42, 82, 50, 90, 51, 91, 52, 92];
        let mut out = Vec::new();
        assert_eq!(tight_nv12_into(&y, 8, &uv, 6, 5, 3, &mut out), Some((4, 2)));
        assert_eq!(out, [1, 2, 3, 4, 6, 7, 8, 9, 40, 80, 41, 81], "active luma rows and interleaved CbCr");
        assert_eq!(tight_nv12_into(&y, 8, &uv, 6, 4, 4, &mut out), Some((4, 4)));
        assert_eq!(&out[16..], &[40, 80, 41, 81, 50, 90, 51, 91], "second chroma row uses its own stride");
        // Tight rows, plane offset after height padding, and no padding after the final row.
        let surface: Vec<u8> = (0..32).collect();
        assert_eq!(tight_nv12_into(&surface[..24], 4, &surface[24..], 4, 4, 4, &mut out), Some((4, 4)));
        assert_eq!((&out[..16], &out[16..]), (&surface[..16], &surface[24..]));
        assert_eq!(tight_nv12_into(&y[..12], 8, &uv[..4], 6, 5, 3, &mut out), Some((4, 2)));
        assert_eq!(tight_nv12_into(&y[..11], 8, &uv, 6, 5, 3, &mut out), None, "short luma plane");
        assert_eq!(tight_nv12_into(&y, 8, &uv[..3], 6, 5, 3, &mut out), None, "short chroma plane");
        assert_eq!(tight_nv12_into(&y, 3, &uv, 6, 5, 3, &mut out), None, "overlapping luma rows");
        assert_eq!(tight_nv12_into(&y, 8, &uv, 3, 5, 3, &mut out), None, "short chroma stride");
        assert_eq!(tight_nv12_into(&y, usize::MAX, &uv, 6, 5, 3, &mut out), None, "stride overflow");
    }

    #[test]
    fn nv12_to_rgb8_converts_or_returns_black() {
        let nv12 = [16, 235, 63, 63, 235, 16, 63, 63, 128, 128, 102, 240, 99];
        let mut out = Vec::new();
        assert!(nv12_to_rgb8(&nv12[..12], 4, 2, VideoColor::BT709, &mut out));
        assert!(nv12_to_rgb8(&nv12, 4, 2, VideoColor::BT709, &mut out), "trailing bytes are allowed");
        assert_eq!(out, [0, 0, 0, 255, 255, 255, 255, 1, 0, 255, 1, 0,
                         255, 255, 255, 0, 0, 0, 255, 1, 0, 255, 1, 0]);
        for (w, h, bytes) in [(5, 2, 24), (4, 3, 24), (0, 2, 24), (4, 2, 11), (4, 2, 0)] {
            out.clear();
            out.resize(48, 255);
            assert!(!nv12_to_rgb8(&[128; 24][..bytes], w, h, VideoColor::BT709, &mut out));
            assert_eq!(out, vec![0; (w * h * 3) as usize], "{w}x{h}, {bytes} input bytes");
        }
        assert!(!nv12_to_rgb8(&[], u32::MAX - 1, u32::MAX - 1, VideoColor::BT709, &mut out));
        assert!(out.is_empty(), "unrepresentable RGB allocation");
    }

    #[test]
    fn nv24_keeps_chroma_for_each_rgb_pixel() {
        let rgb = [[0, 0, 0], [255, 0, 0], [0, 0, 255], [0, 0, 0]];
        let mut out = Vec::new();
        for stride in [3, 4] {
            let mut input = Vec::new();
            for pixel in rgb {
                input.extend_from_slice(&pixel);
                if stride == 4 { input.push(173); }
            }
            rgbx_to_nv24(&input, 2, 2, stride, VideoColor::BT709, &mut out);
            assert_eq!(out, [16, 62, 31, 16, 128, 128, 102, 239, 239, 118, 128, 128]);
            let (luma, chroma) = out.split_at(4);
            let mut decoded = [0; 12];
            for row in 0..2 {
                biplanar_row_to_rgb8(&luma[2 * row..2 * row + 2], &chroma[4 * row..4 * row + 4], true,
                    &VideoColor::BT709.yuv_to_rgb_fixed(), &mut decoded[6 * row..6 * row + 6]);
            }
            assert!(decoded.into_iter().zip(rgb.into_iter().flatten()).all(|(a, b)| a.abs_diff(b) <= 3),
                "RGB readback preserves the red and blue one-pixel edges");
        }
    }
}
