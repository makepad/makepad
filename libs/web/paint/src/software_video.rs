//! Decoded video frames as RGBA8 for the software rasterizer.

use makepad_web_types::media::{VideoColorMatrix, VideoColorRange, VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};

/// Converts a tightly packed 8-bit NV12 frame (`w*h` Y + `w*(h/2)` interleaved UV) to RGBA8.
pub fn nv12_to_rgba8(width: u32, height: u32, nv12: &[u8], color: VideoColorSpace) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    let y_len = w.checked_mul(h)?;
    if w == 0 || h == 0 || nv12.len() < y_len.checked_add(w.checked_mul(h.div_ceil(2))?)? { return None; }
    let (y_off, cy, cr_v, cg_u, cg_v, cb_u) = match (color.matrix, color.range) {
        (VideoColorMatrix::Bt601, VideoColorRange::Limited) => (16, 298, 409, -100, -208, 516),
        (VideoColorMatrix::Bt601, VideoColorRange::Full) => (0, 256, 359, -88, -183, 454),
        (VideoColorMatrix::Bt2020, VideoColorRange::Limited) => (16, 298, 430, -48, -167, 548),
        (VideoColorMatrix::Bt2020, VideoColorRange::Full) => (0, 256, 377, -42, -146, 481),
        (VideoColorMatrix::Bt709, VideoColorRange::Full) => (0, 256, 403, -48, -120, 475),
        (VideoColorMatrix::Bt709, VideoColorRange::Limited) => (16, 298, 459, -55, -136, 541),
    };
    let mut out = vec![255u8; y_len * 4];
    for y in 0..h {
        let uv_row = y_len + (y / 2) * w;
        for x in 0..w {
            let (yy, uv) = (i32::from(nv12[y * w + x]) - y_off, uv_row + (x & !1));
            let (u, v) = (i32::from(nv12[uv]) - 128, i32::from(nv12[(uv + 1).min(nv12.len() - 1)]) - 128);
            let (base, dst) = (cy * yy + 128, (y * w + x) * 4);
            out[dst] = ((base + cr_v * v) >> 8).clamp(0, 255) as u8;
            out[dst + 1] = ((base + cg_u * u + cg_v * v) >> 8).clamp(0, 255) as u8;
            out[dst + 2] = ((base + cb_u * u) >> 8).clamp(0, 255) as u8;
        }
    }
    Some(out)
}

/// Extracts straight RGBA8 pixels from a `VideoFrameSurface` (`CpuRgba8`, `CpuNv12`, or lease readback).
pub fn video_frame_to_rgba8(frame: &VideoFrameSurface) -> Option<Vec<u8>> {
    match (&frame.backing, frame.layout) {
        (VideoFrameBacking::CpuBytes(b), VideoPixelLayout::CpuRgba8)
            if b.len() == frame.width as usize * frame.height as usize * 4 => Some(b.as_ref().clone()),
        (VideoFrameBacking::CpuBytes(b), VideoPixelLayout::CpuNv12) =>
            nv12_to_rgba8(frame.width, frame.height, b, frame.color),
        _ => frame.lease.as_ref().and_then(|l| l.read_rgba8()).map(|(_, _, rgba)| rgba),
    }
}
