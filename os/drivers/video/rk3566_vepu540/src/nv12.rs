//! Pictures for the encoder: RGB8 to NV12, and the test picture of gate H2.

use crate::encoder::{PicSize, Source, SourceFormat};
use crate::VepuError;

/// Full-range BT.601 luma, with 8 fraction bits.
fn luma([r, g, b]: [u32; 3]) -> u8 {
    (77 * r + 150 * g + 29 * b + 128 >> 8) as u8
}

/// Full-range BT.601 Cb and Cr of the sum of `1 << shift` pixels.
fn chroma([r, g, b]: [u32; 3], shift: u32) -> [u8; 2] {
    let [r, g, b] = [r as i32, g as i32, b as i32];
    let shift = 8 + shift;
    let half = 1 << (shift - 1);
    [-43 * r - 85 * g + 128 * b, 128 * r - 107 * g - 21 * b].map(|sum| ((sum + half >> shift) + 128).clamp(0, 255) as u8)
}

/// Converts packed RGB8 without padding to full-range BT.601 NV12, laid out as [`Source::nv12`]. Chroma is the
/// mean of 2x2 pixels. Writes the picture's `width * height * 3 / 2` bytes; `nv12` may be longer.
pub fn rgb8_to_nv12(rgb: &[u8], size: PicSize, nv12: &mut [u8]) -> Result<(), VepuError> {
    let (width, height) = (size.width() as usize, size.height() as usize);
    let pixels = width * height;
    if rgb.len() != pixels * 3 {
        return Err(VepuError::BadPicture("RGB length"));
    }
    if nv12.len() < pixels * 3 / 2 {
        return Err(VepuError::BadBuffer("NV12 length"));
    }
    let (y_plane, rest) = nv12.split_at_mut(pixels);
    let lines = rgb.chunks_exact(width * 6).zip(y_plane.chunks_exact_mut(width * 2)).zip(rest.chunks_exact_mut(width));
    for ((rgb, y), uv) in lines {
        let (upper, lower) = rgb.split_at(width * 3);
        let (y_upper, y_lower) = y.split_at_mut(width);
        let inputs = upper.as_chunks::<6>().0.iter().zip(lower.as_chunks::<6>().0);
        let outputs = y_upper.as_chunks_mut::<2>().0.iter_mut().zip(y_lower.as_chunks_mut::<2>().0).zip(uv.as_chunks_mut::<2>().0);
        for ((upper, lower), ((y_upper, y_lower), uv)) in inputs.zip(outputs) {
            let mut sum = [0; 3];
            for (from, to) in [(upper, y_upper), (lower, y_lower)] {
                for (pixel, y) in from.as_chunks::<3>().0.iter().zip(to) {
                    let pixel = pixel.map(u32::from);
                    *y = luma(pixel);
                    for (sum, value) in sum.iter_mut().zip(pixel) {
                        *sum += value;
                    }
                }
            }
            *uv = chroma(sum, 2);
        }
    }
    Ok(())
}

const BARS: [[u32; 3]; 8] = [
    [255, 255, 255], [255, 255, 0], [0, 255, 255], [0, 255, 0],
    [255, 0, 255], [255, 0, 0], [0, 0, 255], [0, 0, 0],
];

/// Writes the picture of gate H2 in the layout of `source`, NV12 or YUYV. The upper half has eight bars from
/// white to black, moved left by `shift` pixels (rounded down to even). The lower half has grey chroma and a
/// luma ramp of 16 steps across every 16 pixels, which shows a wrong source byte order that bars would hide.
pub fn write_test_picture(source: &Source, shift: u32, out: &mut [u8]) -> Result<(), VepuError> {
    if source.format == SourceFormat::Bgra {
        return Err(VepuError::BadPicture("the test picture is NV12 or YUYV"));
    }
    let (width, height) = (source.size.width() as usize, source.size.height() as usize);
    let stride = source.stride as usize;
    source.check_strides()?;
    if out.len() < source.visible_bytes() {
        return Err(VepuError::BadBuffer("test picture length"));
    }
    let bars = BARS.map(|rgb| (luma(rgb), chroma(rgb, 0)));
    let shift = shift as usize % width & !1;
    // An even pixel and the next one always have the same bar.
    let pair = |x: usize, line: usize| {
        if line < height / 2 {
            let (y, uv) = bars[(x + shift) % width / 2 * 16 / width];
            ([y, y], uv)
        } else {
            let step = (x % 16) as u8;
            ([step * 17, (step + 1) * 17], [128, 128])
        }
    };
    for line in 0..height {
        let row = &mut out[line * stride..];
        for x in (0..width).step_by(2) {
            let ([y0, y1], [u, v]) = pair(x, line);
            if source.format == SourceFormat::Yuyv {
                row[x * 2..][..4].copy_from_slice(&[y0, u, y1, v]);
            } else {
                row[x..][..2].copy_from_slice(&[y0, y1]);
            }
        }
    }
    if source.format == SourceFormat::Nv12 {
        for line in 0..height / 2 {
            let row = &mut out[source.chroma_offset as usize + line * stride..][..width];
            for x in (0..width).step_by(2) {
                row[x..][..2].copy_from_slice(&pair(x, line * 2).1);
            }
        }
    }
    Ok(())
}
