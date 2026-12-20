//! An interleaved baseline JPEG scan decoded one MCU row at a time.
//! Reuse the JPEG decoder's header validation and colour metadata.
//! Progressive and multi-scan files still need its full-frame path.

use super::{bounded::{Filter, Scale}, profile::Profile, *};

#[derive(Default)]
struct Table<'a> {
    counts: [usize; 16],
    symbols: &'a [u8],
}

#[derive(Default)]
struct Plane {
    id: u8,
    h: usize,
    v: usize,
    quant: usize,
    dc: usize,
    ac: usize,
    predictor: i32,
    stride: usize,
    rows: Vec<i16>,
}

#[derive(Default)]
struct Scan<'a> {
    huffman: [Table<'a>; 8],
    quant: [&'a [u8]; 4],
    planes: Vec<Plane>,
    interval: usize,
    encoded: &'a [u8],
}

fn marker(input: &mut &[u8]) -> Option<u8> {
    let [255, b] = take(input, 2)? else { return None };
    let mut m = *b;
    while m == 255 {
        m = take(input, 1)?[0];
    }
    Some(m)
}

impl<'a> Scan<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let mut input = data.strip_prefix(&[255, 216])?;
        let mut scan = Self::default();
        loop {
            let code = marker(&mut input)?;
            let len = u16::from_be_bytes(take(&mut input, 2)?.try_into().ok()?) as usize;
            let mut segment = take(&mut input, len.checked_sub(2)?)?;
            match code {
                0xc0 => {
                    let head = take(&mut segment, 6)?;
                    if head[0] != 8 || !matches!(head[5], 1 | 3) || !scan.planes.is_empty() {
                        return None;
                    }
                    for _ in 0..head[5] {
                        let &[id, sample, q] = take(&mut segment, 3)? else { return None };
                        let (h, v) = (usize::from(sample >> 4), usize::from(sample & 15));
                        if !(1..=4).contains(&h) || !(1..=4).contains(&v) || q > 3 {
                            return None;
                        }
                        scan.planes.push(Plane { id, h, v, quant: usize::from(q), ..Plane::default() });
                    }
                    if scan.planes.iter().map(|p| p.h * p.v).sum::<usize>() > 10 {
                        return None;
                    }
                }
                0xc4 => while !segment.is_empty() {
                    let info = take(&mut segment, 1)?[0];
                    if info & !0x13 != 0 {
                        return None;
                    }
                    let counts: [u8; 16] = take(&mut segment, 16)?.try_into().ok()?;
                    let n = counts.iter().map(|&v| usize::from(v)).sum();
                    if n > 256 {
                        return None;
                    }
                    let index = usize::from((info & 3) + ((info & 16) >> 2));
                    scan.huffman[index] = Table { counts: counts.map(usize::from), symbols: take(&mut segment, n)? };
                },
                0xdb => while !segment.is_empty() {
                    let index = usize::from(take(&mut segment, 1)?[0]);
                    *scan.quant.get_mut(index)? = take(&mut segment, 64)?;
                },
                0xdd => scan.interval = u16::from_be_bytes(segment.try_into().ok()?) as usize,
                0xda => {
                    if scan.planes.is_empty() || usize::from(take(&mut segment, 1)?[0]) != scan.planes.len() {
                        return None;
                    }
                    for plane in &mut scan.planes {
                        let &[id, tables] = take(&mut segment, 2)? else { return None };
                        if id != plane.id || tables & !0x33 != 0 || scan.quant[plane.quant].contains(&0)
                            || scan.quant[plane.quant].len() != 64 {
                            return None;
                        }
                        plane.dc = usize::from(tables >> 4);
                        plane.ac = usize::from(tables & 15) + 4;
                    }
                    if segment != [0, 63, 0] {
                        return None;
                    }
                    scan.encoded = input;
                    return Some(scan);
                }
                0xe0..=0xef | 0xfe => {}
                _ => return None,
            }
        }
    }

    fn decode(mut self, width: usize, height: usize, scale: Scale, profile: Option<Profile>) -> Option<Decoded> {
        let h = self.planes.iter().map(|p| p.h).max()?;
        let v = self.planes.iter().map(|p| p.v).max()?;
        let cols = width.div_ceil(h * 8);
        for p in &mut self.planes {
            p.stride = cols * p.h * 8;
            p.rows.resize(p.stride * p.v * 8, 0);
        }
        let mut bits = Bits { input: self.encoded, value: 0, left: 0 };
        let mut restart = 0;
        let mut filter = Filter::new(scale);
        let mut row = vec![0; width * 4];
        let basis = std::array::from_fn(|x| std::array::from_fn(|k| {
            let angle = ((2 * x + 1) * k) as f32 * std::f32::consts::PI / 16.;
            0.5 * if k == 0 { std::f32::consts::FRAC_1_SQRT_2 } else { angle.cos() }
        }));
        for top in (0..height).step_by(v * 8) {
            for col in 0..cols {
                let mcu = top / (v * 8) * cols + col;
                if self.interval != 0 && mcu != 0 && mcu % self.interval == 0 {
                    bits.left = 0;
                    if marker(&mut bits.input)? != 0xd0 + restart {
                        return None;
                    }
                    restart = (restart + 1) & 7;
                    for p in &mut self.planes {
                        p.predictor = 0;
                    }
                }
                for p in &mut self.planes {
                    for y in 0..p.v {
                        for x in 0..p.h {
                            let block = bits.block(
                                &self.huffman[p.dc], &self.huffman[p.ac], self.quant[p.quant], &mut p.predictor,
                            )?;
                            let start = (y * p.stride + col * p.h + x) * 8;
                            idct(&basis, &block, &mut p.rows[start..], p.stride);
                        }
                    }
                }
            }

            for y in 0..(height - top).min(v * 8) {
                for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                    let sample = |p: &Plane| i32::from(p.rows[y * p.v / v * p.stride + x * p.h / h]);
                    let luma = sample(&self.planes[0]);
                    let color = if self.planes.len() == 1 {
                        [luma as u8; 3]
                    } else {
                        let cb = sample(&self.planes[1]) - 128;
                        let cr = sample(&self.planes[2]) - 128;
                        let channel = |delta: i32| (luma + ((delta + 32768) >> 16)).clamp(0, 255) as u8;
                        [channel(91881 * cr), channel(-22554 * cb - 46802 * cr), channel(116130 * cb)]
                    };
                    pixel[..3].copy_from_slice(&color);
                    pixel[3] = 255;
                }
                if let Some(profile) = &profile {
                    profile.convert(&mut row);
                }
                for px in row.chunks_exact(4) {
                    filter.span(1, [px[0], px[1], px[2], 255]);
                }
            }
        }
        (marker(&mut bits.input)? == 0xd9).then(|| filter.finish())
    }
}

// Separable 8 by 8 inverse DCT. A constant block needs just the DC term.
fn idct(basis: &[[f32; 8]; 8], coeff: &[i32; 64], dst: &mut [i16], stride: usize) {
    if coeff[1..].iter().all(|&v| v == 0) {
        let gray = ((coeff[0].saturating_add(4) >> 3) + 128).clamp(0, 255) as i16;
        for y in 0..8 {
            dst[y * stride..y * stride + 8].fill(gray);
        }
        return;
    }
    let mut tmp = [[0f32; 8]; 8];
    for (row, block) in coeff.chunks_exact(8).enumerate() {
        for (x, weights) in basis.iter().enumerate() {
            tmp[x][row] = weights.iter().zip(block).map(|(&w, &v)| w * v as f32).sum();
        }
    }
    for (y, weights) in basis.iter().enumerate() {
        for (x, column) in tmp.iter().enumerate() {
            let v: f32 = weights.iter().zip(column).map(|(w, s)| w * s).sum();
            dst[y * stride + x] = (v + 128.).round().clamp(0., 255.) as i16;
        }
    }
}

struct Bits<'a> {
    input: &'a [u8],
    value: u8,
    left: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<usize> {
        if self.left == 0 {
            self.value = take(&mut self.input, 1)?[0];
            if self.value == 255 && take(&mut self.input, 1)?[0] != 0 {
                return None;
            }
            self.left = 8;
        }
        self.left -= 1;
        Some(usize::from((self.value >> self.left) & 1))
    }

    fn symbol(&mut self, table: &Table<'_>) -> Option<u8> {
        let index = huffman_index(&table.counts, || self.bit())?;
        table.symbols.get(index).copied()
    }

    fn signed(&mut self, n: u8) -> Option<i32> {
        if n == 0 {
            return Some(0);
        }
        let mut v = 0;
        for _ in 0..n {
            v = v * 2 + self.bit()? as i32;
        }
        Some(if v < 1 << (n - 1) { v + 1 - (1 << n) } else { v })
    }

    fn block(&mut self, dc: &Table<'_>, ac: &Table<'_>, quant: &[u8], predictor: &mut i32) -> Option<[i32; 64]> {
        let mut block = [0; 64];
        let n = self.symbol(dc)?;
        if n > 11 {
            return None;
        }
        *predictor = predictor.checked_add(self.signed(n)?)?;
        block[0] = predictor.checked_mul(i32::from(quant[0]))?;
        let mut k = 1;
        while k < 64 {
            let code = self.symbol(ac)?;
            if code == 0 {
                break;
            }
            let n = code & 15;
            if code == 240 {
                k += 16;
                if k > 64 {
                    return None;
                }
            } else {
                if n == 0 || n > 10 {
                    return None;
                }
                k += usize::from(code >> 4);
                let coeff = self.signed(n)? * i32::from(*quant.get(k)?);
                block[ZIGZAG[k]] = coeff;
                k += 1;
            }
        }
        Some(block)
    }
}

// JPEG zig-zag order, walking the diagonals of an 8x8 coefficient block.
const ZIGZAG: [usize; 64] = {
    let mut order = [0; 64];
    let mut k = 0;
    let mut diagonal = 0;
    while diagonal < 15 {
        let mut x = 0;
        while x < 8 {
            if x <= diagonal && diagonal - x < 8 {
                let y = diagonal - x;
                order[k] = if diagonal % 2 == 0 { y * 8 + x } else { x * 8 + y };
                k += 1;
            }
            x += 1;
        }
        diagonal += 1;
    }
    order
};

pub(super) fn downscale(data: &[u8], max_dim: u32, limits: &Limits, keep_samples: bool)
    -> Result<Option<BoundedFrame>, ImageError>
{
    let mut headers = JpegDecoder::new_with_options(ZCursor::new(data), decoder_options());
    headers.decode_headers().map_err(ImageError::JpgDecode)?;
    let (width, height) = headers.dimensions().ok_or(ImageError::EmptyData)?;
    let scale = Scale::new(width, height, max_dim, limits)?;
    // The CMYK profile produces linear sRGB. Use that result for both surfaces.
    if keep_samples && matches!(headers.input_colorspace(), Some(ColorSpace::CMYK | ColorSpace::YCCK)) {
        if let Some(picture) = decode_cmyk_jpg(data, limits)? {
            let intrinsic = (picture.width, picture.height);
            let image = bound_rgba(picture.width as u32, picture.height as u32, picture.srgb8(), max_dim, limits)?;
            let samples = ((image.width, image.height) == intrinsic && picture.linear_srgb.len() <= limits.max_decoded_bytes / 4)
                .then_some(SourceSamples::Cmyk(picture));
            return Ok(Some(BoundedFrame { image, intrinsic, samples }));
        }
    }
    if scale.width == width && scale.height == height
        || !matches!(headers.input_colorspace(), Some(ColorSpace::YCbCr | ColorSpace::Luma)) {
        return Ok(None);
    }
    let Some(scan) = Scan::parse(data) else { return Ok(None) };
    let profile = headers.icc_profile().and_then(|bytes| Profile::icc(&bytes));
    let image = scan.decode(width, height, scale, profile)
        .ok_or(ImageError::JpgDecode(JpgDecodeErrors::FormatStatic("Invalid baseline JPEG scan")))?;
    let exif = headers.exif().map(Vec::as_slice);
    Ok(Some(BoundedFrame { image: orient(image, exif), intrinsic: get_oriented_size((width, height), exif), samples: None }))
}
