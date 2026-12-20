//! CMYK and YCCK JPEGs converted by the ICC profile they carry (ICC.1 `mft1` / `mft2` `A2B0`).
//! Colours are kept as extended linear sRGB, so a wider surface still sees what sRGB clips.

use crate::{exif, ImageError, JpgDecodeErrors, Limits};
use makepad_zune_jpeg::JpegDecoder;
use makepad_zune_png::makepad_zune_core::bytestream::ZCursor;
use makepad_zune_png::makepad_zune_core::colorspace::ColorSpace;

/// A CMYK picture in extended linear sRGB: RGBA floats, upright, top row first.
pub struct CmykPicture {
    pub width: usize,
    pub height: usize,
    pub linear_srgb: Vec<f32>,
}

impl CmykPicture {
    /// The pixels clipped to 8-bit sRGB.
    pub fn srgb8(&self) -> Vec<u8> {
        self.linear_srgb
            .chunks_exact(4)
            .flat_map(|p| {
                let byte = |v: f32| {
                    let v = v.clamp(0., 1.);
                    let v = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1. / 2.4) - 0.055 };
                    (v * 255.).round() as u8
                };
                [byte(p[0]), byte(p[1]), byte(p[2]), 255]
            })
            .collect()
    }
}

/// The CMYK or YCCK JPEG `data` through its profile; `None` for any other JPEG, and for one whose
/// profile is missing or not a lookup table this reads.
pub fn decode_cmyk_jpg(data: &[u8], limits: &Limits) -> Result<Option<CmykPicture>, ImageError> {
    let options = crate::decoder_options();
    let mut headers = JpegDecoder::new_with_options(ZCursor::new(data), options);
    headers.decode_headers().map_err(ImageError::JpgDecode)?;
    let Some(input @ (ColorSpace::CMYK | ColorSpace::YCCK)) = headers.input_colorspace() else { return Ok(None) };
    let Some(profile) = headers.icc_profile().and_then(|icc| Lut::parse(&icc)) else { return Ok(None) };
    let (width, height) = headers
        .dimensions()
        .ok_or(ImageError::JpgDecode(JpgDecodeErrors::FormatStatic("Failed to decode JPG image dimensions")))?;
    let count = limits.checked_pixel_count(width, height)?;
    let exif = headers.exif().cloned();
    // The four planes as the file holds them.
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options.jpeg_set_out_colorspace(input));
    let samples = decoder.decode().map_err(ImageError::JpgDecode)?;
    if samples.len() < count * 4 {
        return Err(ImageError::InvalidPixelAlignment(samples.len()));
    }
    let mut linear_srgb = Vec::with_capacity(count * 4);
    let mut last: Option<([u8; 4], [f32; 3])> = None;
    for p in samples.chunks_exact(4).take(count) {
        let pixel = [p[0], p[1], p[2], p[3]];
        let rgb = match last {
            Some((seen, rgb)) if seen == pixel => rgb,
            _ => {
                // Adobe stores inks inverted; YCCK is the YCbCr of the colour inks' complement.
                let inks = if input == ColorSpace::YCCK {
                    let (y, cb, cr) = (f32::from(p[0]), f32::from(p[1]) - 128., f32::from(p[2]) - 128.);
                    let channel = |v: f32| v.clamp(0., 255.) / 255.;
                    [
                        channel(y + 1.402 * cr),
                        channel(y - 0.344136 * cb - 0.714136 * cr),
                        channel(y + 1.772 * cb),
                        f32::from(255 - p[3]) / 255.,
                    ]
                } else {
                    [p[0], p[1], p[2], p[3]].map(|v| f32::from(255 - v) / 255.)
                };
                let rgb = profile.linear_srgb(inks);
                last = Some((pixel, rgb));
                rgb
            }
        };
        linear_srgb.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 1.]);
    }
    let (linear_srgb, width, height) = match exif.as_deref().and_then(exif::tiff_orientation) {
        Some(turn @ 2..=8) => exif::turn_rgba(&linear_srgb, width, height, turn),
        _ => (linear_srgb, width, height),
    };
    Ok(Some(CmykPicture { width, height, linear_srgb }))
}

/// A four-ink to three-channel `A2B` table: input curves, a grid and output curves.
struct Lut {
    inputs: [Vec<f32>; 4],
    grid: usize,
    clut: Vec<f32>,
    outputs: [Vec<f32>; 3],
    pcs: Pcs,
}

#[derive(Clone, Copy)]
enum Pcs {
    /// `mft1`: L, a and b over one byte each.
    Lab8,
    /// `mft2` in a version 2 profile: L is 100 at `0xff00`.
    Lab16,
    Xyz16,
}

impl Lut {
    fn parse(icc: &[u8]) -> Option<Lut> {
        let word = |at: usize| {
            icc.get(at..at.checked_add(4)?).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
        };
        if icc.get(16..20)? != b"CMYK" {
            return None;
        }
        let at = (0..word(128)?)
            .map(|i| 132 + i * 12)
            .take_while(|&at| at + 12 <= icc.len())
            .find(|&at| &icc[at..at + 4] == b"A2B0")
            .and_then(|at| word(at + 4))?;
        let tag = icc.get(at..)?;
        let wide = match tag.get(..4)? {
            b"mft1" => false,
            b"mft2" => true,
            _ => return None,
        };
        let pcs = match (icc.get(20..24)?, wide) {
            (b"Lab ", false) => Pcs::Lab8,
            (b"Lab ", true) => Pcs::Lab16,
            (b"XYZ ", true) => Pcs::Xyz16,
            _ => return None,
        };
        let (&ins, &outs, &grid) = (tag.get(8)?, tag.get(9)?, tag.get(10)?);
        let grid = usize::from(grid);
        if ins != 4 || outs != 3 || grid < 2 {
            return None;
        }
        let half = |at: usize| tag.get(at..at + 2).map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])));
        let (input_len, output_len, mut next) = if wide { (half(48)?, half(50)?, 52) } else { (256usize, 256usize, 48usize) };
        if input_len < 2 || output_len < 2 {
            return None;
        }
        let mut table = |len: usize| -> Option<Vec<f32>> {
            let bytes = tag.get(next..next.checked_add(len.checked_mul(if wide { 2 } else { 1 })?)?)?;
            next += bytes.len();
            Some(if wide {
                bytes.chunks_exact(2).map(|b| f32::from(u16::from_be_bytes([b[0], b[1]])) / 65535.).collect()
            } else {
                bytes.iter().map(|&b| f32::from(b) / 255.).collect()
            })
        };
        let inputs = [table(input_len)?, table(input_len)?, table(input_len)?, table(input_len)?];
        let clut = table(grid.checked_pow(4)?.checked_mul(3)?)?;
        let outputs = [table(output_len)?, table(output_len)?, table(output_len)?];
        Some(Lut { inputs, grid, clut, outputs, pcs })
    }

    /// Inks of `0..=1` (cyan, magenta, yellow, black) as extended linear sRGB.
    fn linear_srgb(&self, inks: [f32; 4]) -> [f32; 3] {
        fn curve(table: &[f32], x: f32) -> f32 {
            let at = x.clamp(0., 1.) * (table.len() - 1) as f32;
            let low = at as usize;
            let high = (low + 1).min(table.len() - 1);
            table[low] + (table[high] - table[low]) * at.fract()
        }
        let mut low = [0usize; 4];
        let mut part = [0f32; 4];
        for i in 0..4 {
            let at = curve(&self.inputs[i], inks[i]) * (self.grid - 1) as f32;
            low[i] = (at as usize).min(self.grid - 2);
            part[i] = at - low[i] as f32;
        }
        let mut pcs = [0f32; 3];
        for corner in 0..16usize {
            // The first ink varies slowest.
            let (mut index, mut weight) = (0, 1.);
            for i in 0..4 {
                let up = corner >> i & 1;
                index = index * self.grid + low[i] + up;
                weight *= if up == 1 { part[i] } else { 1. - part[i] };
            }
            for (channel, value) in pcs.iter_mut().enumerate() {
                *value += weight * self.clut[index * 3 + channel];
            }
        }
        let pcs: [f32; 3] = std::array::from_fn(|i| curve(&self.outputs[i], pcs[i]));
        let [x, y, z] = match self.pcs {
            Pcs::Lab8 => lab_to_xyz(pcs[0] * 100., pcs[1] * 255. - 128., pcs[2] * 255. - 128.),
            Pcs::Lab16 => {
                let v = pcs.map(|v| v * 65535.);
                lab_to_xyz(v[0] * 100. / 65280., v[1] / 256. - 128., v[2] / 256. - 128.)
            }
            Pcs::Xyz16 => pcs.map(|v| v * 65535. / 32768.),
        };
        // XYZ adapted to D50 (the profile connection space) to linear sRGB.
        [
            3.1338561 * x - 1.6168667 * y - 0.4906146 * z,
            -0.9787684 * x + 1.9161415 * y + 0.0334540 * z,
            0.0719453 * x - 0.2289914 * y + 1.4052427 * z,
        ]
    }
}

fn lab_to_xyz(l: f32, a: f32, b: f32) -> [f32; 3] {
    let fy = (l + 16.) / 116.;
    let inverse = |f: f32| if f > 6. / 29. { f * f * f } else { 3. * (6f32 / 29.).powi(2) * (f - 4. / 29.) };
    [0.96422 * inverse(fy + a / 500.), inverse(fy), 0.82521 * inverse(fy - b / 200.)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CMYK profile whose grid is L = 100 without ink and L = 0 with any.
    #[test]
    fn a_cmyk_table_converts_through_lab() {
        let mut icc = vec![0; 128];
        icc[16..24].copy_from_slice(b"CMYKLab ");
        icc.extend(1u32.to_be_bytes());
        icc.extend(b"A2B0");
        icc.extend(144u32.to_be_bytes());
        icc.extend(0u32.to_be_bytes());
        icc.extend(b"mft1\0\0\0\0\x04\x03\x02\0");
        icc.resize(144 + 48, 0);
        let ramp: Vec<u8> = (0..=255).collect();
        for _ in 0..4 {
            icc.extend(&ramp);
        }
        for corner in 0..16 {
            icc.extend([if corner == 0 { 255 } else { 0 }, 128, 128]);
        }
        for _ in 0..3 {
            icc.extend(&ramp);
        }
        let lut = Lut::parse(&icc).expect("a table");
        let white = lut.linear_srgb([0.; 4]);
        assert!(white.iter().all(|v| (v - 1.).abs() < 2e-3), "{white:?}");
        let black = lut.linear_srgb([0., 0., 0., 1.]);
        assert!(black.iter().all(|v| v.abs() < 2e-3), "{black:?}");
        assert!(Lut::parse(&icc[..200]).is_none());

        // Both ways a JPEG stores the four inks, read through the profile it carries.
        use jpeg_encoder::{ColorType, Encoder};
        for color in [ColorType::Cmyk, ColorType::CmykAsYcck] {
            for (ink, grey) in [(0u8, 255u8), (255, 0)] {
                let mut jpeg = Vec::new();
                let mut encoder = Encoder::new(&mut jpeg, 100);
                encoder.add_icc_profile(&icc).unwrap();
                encoder.encode(&[0, 0, 0, ink].repeat(64), 8, 8, color).unwrap();
                let pixels = crate::decode_jpg(&jpeg, &Limits::DEFAULT).unwrap().into_first_frame();
                assert!(pixels[..3].iter().all(|&v| v.abs_diff(grey) <= 2), "{ink}: {:?}", &pixels[..4]);
                let frame = crate::decode_bounded_frame(&jpeg, 8, &Limits::WEB, true).unwrap();
                assert!(matches!(frame.samples, Some(crate::SourceSamples::Cmyk(_))));
                assert_eq!(frame.image.frames[0], pixels);
            }
        }
    }
}
