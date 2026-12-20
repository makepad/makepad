#![forbid(unsafe_code)]

//! Decoded video frames as RGBA8 for the software rasterizer.

use makepad_web_types::media::{VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};

/// Converts a tightly packed 8-bit NV12 frame (`w*h` Y + `w*(h/2)` interleaved UV) to RGBA8.
pub fn nv12_to_rgba8(width: u32, height: u32, nv12: &[u8], color: VideoColorSpace) -> Option<Vec<u8>> {
    let (w, h) = (width as usize, height as usize);
    let y_len = w.checked_mul(h)?;
    if w == 0 || h == 0 || nv12.len() < y_len.checked_add(w.checked_mul(h.div_ceil(2))?)? { return None; }
    let conversion = color.nv12_conversion();
    let y_off = conversion.black;
    let [[cy, _, cr_v], [_, cg_u, cg_v], [_, cb_u, _]] = conversion.rows;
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

/// The straight RGBA8 pixels of a frame as it is shown, turned by its orientation, and their
/// width and height.
pub fn video_frame_to_display_rgba8(frame: &VideoFrameSurface) -> Option<(u32, u32, Vec<u8>)> {
    let stored = video_frame_to_rgba8(frame)?;
    let (o, w, h) = (frame.orientation, frame.width, frame.height);
    let (shown_w, shown_h) = frame.display_size();
    if o == Default::default() || stored.len() != w as usize * h as usize * 4 {
        return Some((w, h, stored));
    }
    let mut shown = vec![0; stored.len()];
    for (i, px) in stored.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = o.display_pixel(i as u32 % w, i as u32 / w, w, h);
        shown[(y * shown_w + x) as usize * 4..][..4].copy_from_slice(px);
    }
    Some((shown_w, shown_h, shown))
}

/// Extracts straight RGBA8 pixels from a `VideoFrameSurface` (`CpuRgba8`, `CpuNv12`, or lease
/// readback) as stored: `frame.width` by `frame.height`, not turned by its orientation.
pub fn video_frame_to_rgba8(frame: &VideoFrameSurface) -> Option<Vec<u8>> {
    match (&frame.backing, frame.layout) {
        (VideoFrameBacking::CpuBytes(b), VideoPixelLayout::CpuRgba8)
            if b.len() == frame.width as usize * frame.height as usize * 4 => Some(b.as_ref().clone()),
        (VideoFrameBacking::CpuBytes(b), VideoPixelLayout::CpuNv12) =>
            nv12_to_rgba8(frame.width, frame.height, b, frame.color),
        _ => frame.lease.as_ref().and_then(|l| l.read_rgba8()).map(|(_, _, rgba)| rgba),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::media::{VideoOrientation, VideoRotation::*};
    use std::sync::Arc;

    #[test]
    fn a_turned_frame_reads_as_it_is_shown() {
        let (red, blue) = ([255, 0, 0, 255], [0, 0, 255, 255]);
        // Two pixels side by side: red, then blue.
        let frame = |rotation, mirrored| VideoFrameSurface {
            frame_id: 1, pts_ns: 0, duration_ns: 0, width: 2, height: 1, orientation: VideoOrientation { rotation, mirrored },
            layout: VideoPixelLayout::CpuRgba8, color: VideoColorSpace::BT709,
            backing: VideoFrameBacking::CpuBytes(Arc::new([red, blue].concat())), lease: None,
        };
        let shown = |rotation, mirrored| video_frame_to_display_rgba8(&frame(rotation, mirrored)).unwrap();
        assert_eq!(shown(Deg0, false), (2, 1, [red, blue].concat()));
        assert_eq!(shown(Deg90, false), (1, 2, [red, blue].concat()), "red on top");
        assert_eq!(shown(Deg180, false), (2, 1, [blue, red].concat()));
        assert_eq!(shown(Deg270, false), (1, 2, [blue, red].concat()), "red at the bottom");
        assert_eq!(shown(Deg0, true), (2, 1, [blue, red].concat()));
        assert_eq!(shown(Deg90, true), (1, 2, [blue, red].concat()));
        assert_eq!(video_frame_to_rgba8(&frame(Deg90, true)), Some([red, blue].concat()), "the stored pixels stay");
    }
}
