//! Colour management for 8-bit surface uploads. Keep the unconverted samples
//! from decode_with available for wide-gamut canvas and WebCodecs callers.
//! The conversion takes place on straight RGB, leaving alpha untouched.

use super::*;

pub(super) struct Profile {
    // Linearized channel values for all 256 possible input samples.
    transfer: Box<[[f32; 256]; 3]>,
    to_srgb: [[f32; 3]; 3],
}

fn srgb(x: f32) -> f32 {
    if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }
}

fn encode(x: f32) -> u8 {
    let v = if x <= 0.0031308 { x * 12.92 } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 };
    (v.clamp(0., 1.) * 255.).round() as u8
}

fn curve(f: impl Fn(f32) -> f32) -> [f32; 256] {
    std::array::from_fn(|i| f(i as f32 / 255.))
}

impl Profile {
    pub fn read(data: &[u8]) -> Option<Self> {
        match detect_image_format(data)? {
            "avif" => avif::profile(data),
            "png" => {
                let mut chunks = data.get(8..)?;
                let mut icc = None;
                while let Some((head, tail)) = chunks.split_first_chunk::<8>() {
                    let len = u32::from_be_bytes(head[..4].try_into().ok()?) as usize;
                    match &head[4..] {
                        b"cICP" if len == 4 && tail.get(2..4)? == [0, 1] => return Self::cicp(tail[0], tail[1]),
                        b"iCCP" => icc = tail.get(..len),
                        b"IDAT" | b"IEND" => break,
                        _ => {}
                    }
                    chunks = tail.get(len.checked_add(4)?..)?;
                }
                Self::icc(&super::png_rows::icc(icc?)?)
            }
            "jpg" => {
                let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), decoder_options());
                decoder.decode_headers().ok()?;
                Self::icc(&decoder.icc_profile()?)
            }
            "webp" => {
                if data.get(12..16)? != b"VP8X" || data.get(20)? & 0x20 == 0 {
                    return None;
                }
                let mut decoder = WebPDecoder::new(std::io::Cursor::new(data)).ok()?;
                decoder.set_memory_limit(WEB_MAX_IMAGE_DECODED_BYTES);
                Self::icc(&decoder.icc_profile().ok()??)
            }
            _ => None,
        }
    }

    pub fn cicp(primaries: u8, transfer: u8) -> Option<Self> {
        // RGB-to-XYZ followed by XYZ-to-sRGB, all referred to D65.
        let to_srgb = match primaries {
            1 if transfer == 13 => return None,
            1 => [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
            12 => [[1.22494, -0.22494, 0.], [-0.042057, 1.042057, 0.], [-0.019638, -0.078636, 1.098274]],
            9 => [[1.660491, -0.587641, -0.072850], [-0.124550, 1.1329, -0.00835], [-0.018151, -0.100579, 1.11873]],
            _ => return None,
        };
        let samples = match transfer {
            13 => curve(srgb),
            8 => curve(|x| x),
            1 | 6 | 14 | 15 => curve(|x| if x < 0.081 { x / 4.5 } else { ((x + 0.099) / 1.099).powf(1. / 0.45) }),
            _ => return None,
        };
        Some(Self { transfer: Box::new([samples; 3]), to_srgb })
    }

    pub fn icc(icc: &[u8]) -> Option<Self> {
        if icc.get(16..24)? != b"RGB XYZ " {
            return None;
        }
        let count = word(icc, 128)? as usize;
        let entries = icc.get(132..132usize.checked_add(count.checked_mul(12)?)?)?;
        let tag = |name: &[u8; 4]| {
            let entry = entries.chunks_exact(12).find(|e| &e[..4] == name)?;
            let pos = word(entry, 4)? as usize;
            icc.get(pos..pos.checked_add(word(entry, 8)? as usize)?)
        };
        let xyz = |name: &[u8; 4]| {
            let data = tag(name)?;
            if data.get(..4)? != b"XYZ " {
                return None;
            }
            Some([fixed(data, 8)?, fixed(data, 12)?, fixed(data, 16)?])
        };
        let primaries = [xyz(b"rXYZ")?, xyz(b"gXYZ")?, xyz(b"bXYZ")?];
        // ICC PCS is adapted to D50. Use the inverse of the D50-adapted
        // linear sRGB colorants, with the file's colorants as columns.
        let to_srgb = [
            [3.133856, -1.616867, -0.490615],
            [-0.978768, 1.916142, 0.033454],
            [0.071945, -0.228991, 1.405243],
        ].map(|row| primaries.map(|col| dot(row, col)));
        let transfer = Box::new([trc(tag(b"rTRC")?)?, trc(tag(b"gTRC")?)?, trc(tag(b"bTRC")?)?]);
        Some(Self { transfer, to_srgb })
    }

    pub fn convert(&self, rgba: &mut [u8]) {
        for p in rgba.chunks_exact_mut(4) {
            let linear = std::array::from_fn(|i| self.transfer[i][usize::from(p[i])]);
            for (dst, row) in p.iter_mut().zip(self.to_srgb) {
                *dst = encode(dot(row, linear));
            }
        }
    }
}

fn dot(x: [f32; 3], y: [f32; 3]) -> f32 {
    x[0] * y[0] + x[1] * y[1] + x[2] * y[2]
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?))
}

fn fixed(bytes: &[u8], offset: usize) -> Option<f32> {
    Some(word(bytes, offset)? as i32 as f32 / 65536.)
}

fn trc(data: &[u8]) -> Option<[f32; 256]> {
    let samples = match data.get(..4)? {
        b"curv" => {
            let n = word(data, 8)? as usize;
            let lut = data.get(12..12usize.checked_add(n.checked_mul(2)?)?)?;
            let at = |i: usize| f32::from(u16::from_be_bytes([lut[2 * i], lut[2 * i + 1]]));
            match n {
                0 => curve(|x| x),
                1 => curve(|x| x.powf(at(0) / 256.)),
                _ => std::array::from_fn(|i| {
                    let pos = i as u64 * (n - 1) as u64;
                    let lo = (pos / 255) as usize;
                    let t = (pos % 255) as f32 / 255.;
                    (at(lo) * (1. - t) + at((lo + 1).min(n - 1)) * t) / 65535.
                }),
            }
        }
        b"para" => {
            let kind = u16::from_be_bytes(data.get(8..10)?.try_into().ok()?);
            let count = *[1, 3, 4, 5, 7].get(usize::from(kind))?;
            let mut params = [0.; 7];
            for (i, dst) in params.iter_mut().take(count).enumerate() {
                *dst = fixed(data, 12 + i * 4)?;
            }
            let [g, a, b, c, d, e, f] = params;
            curve(|x| match kind {
                0 => x.powf(g),
                1 | 2 => (a * x + b).max(0.).powf(g) + c,
                _ if x >= d => (a * x + b).max(0.).powf(g) + e,
                _ => c * x + f,
            })
        }
        _ => return None,
    };
    samples.iter().all(|v| v.is_finite()).then_some(samples)
}

/// Convert already decoded straight RGBA samples to the surface working space.
/// Missing, unsupported and malformed profiles leave the samples untouched.
pub fn convert_to_srgb(data: &[u8], rgba: &mut [u8]) {
    if let Some(profile) = Profile::read(data) {
        profile.convert(rgba);
    }
}
