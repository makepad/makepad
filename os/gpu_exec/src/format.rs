//! Texel encodings and the fixed-function rules shared by all backends.

use super::*;

/// Round to the nearest binary16, ties to even. Every NaN becomes the
/// canonical quiet NaN of its sign, so no payload reaches guest memory.
pub fn half_bits(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = (bits >> 16) as u16 & 0x8000;
    let magnitude = bits & 0x7fff_ffff;
    sign | match magnitude {
        0..=0x387f_ffff => (f32::from_bits(magnitude) * 16_777_216.).round_ties_even() as u16,
        0x3880_0000..=0x477f_efff => ((magnitude + 0xfff + (magnitude >> 13 & 1) - 0x3800_0000) >> 13) as u16,
        0x477f_f000..=0x7f80_0000 => 0x7c00,
        _ => 0x7e00,
    }
}

/// Exact for every finite value, including subnormals.
pub fn half_value(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let (exponent, fraction) = (u32::from(bits >> 10 & 31), u32::from(bits & 0x3ff));
    let magnitude = match exponent {
        0 => (fraction as f32 / 16_777_216.).to_bits(),
        31 => 0x7f80_0000 | fraction << 13,
        _ => (exponent + 112) << 23 | fraction << 13,
    };
    f32::from_bits(sign | magnitude)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Rgba8,
    Bgra8,
    Rgba16F,
    D32F,
}

impl ImageFormat {
    pub const fn bytes_per_texel(self) -> u32 {
        match self {
            Self::Rgba8 | Self::Bgra8 | Self::D32F => 4,
            Self::Rgba16F => 8,
        }
    }

    pub const fn is_depth(self) -> bool { matches!(self, Self::D32F) }

    /// Unorm targets clamp the source of a blend. Float targets keep its range.
    pub(crate) fn clamp(self, color: [f32; 4]) -> [f32; 4] {
        match self {
            Self::Rgba8 | Self::Bgra8 => color.map(|v| v.clamp(0., 1.)),
            Self::Rgba16F | Self::D32F => color,
        }
    }

    pub(crate) fn encode(self, color: [f32; 4], texel: &mut [u8]) {
        match self {
            Self::Rgba8 | Self::Bgra8 => {
                let mut bytes = color.map(|v| (v.clamp(0., 1.) * 255. + 0.5) as u8);
                if self == Self::Bgra8 { bytes.swap(0, 2); }
                texel.copy_from_slice(&bytes);
            }
            Self::Rgba16F => {
                for (dst, v) in texel.chunks_exact_mut(2).zip(color) { dst.copy_from_slice(&half_bits(v).to_le_bytes()); }
            }
            Self::D32F => texel.copy_from_slice(&color[0].to_le_bytes()),
        }
    }

    pub(crate) fn decode(self, texel: &[u8]) -> [f32; 4] {
        match self {
            Self::Rgba8 => std::array::from_fn(|i| f32::from(texel[i]) / 255.),
            Self::Bgra8 => [2, 1, 0, 3].map(|i| f32::from(texel[i]) / 255.),
            Self::Rgba16F => std::array::from_fn(|i| half_value(u16::from_le_bytes([texel[2 * i], texel[2 * i + 1]]))),
            Self::D32F => [f32::from_le_bytes([texel[0], texel[1], texel[2], texel[3]]), 0., 0., 1.],
        }
    }
}

/// Samples of an attachment, stored next to each other in a texel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Samples {
    #[default]
    One,
    Four,
}

impl Samples {
    pub const fn count(self) -> u32 {
        match self { Self::One => 1, Self::Four => 4 }
    }

    /// The standard positions, in 1/256 of a pixel from its top left corner.
    pub const fn positions(self) -> &'static [[i64; 2]] {
        match self {
            Self::One => &[[128, 128]],
            Self::Four => &[[96, 32], [224, 96], [32, 160], [160, 224]],
        }
    }
}

/// The fragment's depth is the left operand, the stored depth the right one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompareOp {
    Never,
    #[default]
    Less,
    Equal,
    LessOrEqual,
    Greater,
    NotEqual,
    GreaterOrEqual,
    Always,
}

impl CompareOp {
    pub fn passes(self, fragment: f32, stored: f32) -> bool {
        match self {
            Self::Never => false,
            Self::Less => fragment < stored,
            Self::Equal => fragment == stored,
            Self::LessOrEqual => fragment <= stored,
            Self::Greater => fragment > stored,
            Self::NotEqual => fragment != stored,
            Self::GreaterOrEqual => fragment >= stored,
            Self::Always => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Blend {
    #[default]
    Replace,
    /// Premultiplied source over destination.
    Over,
    Add,
    Max,
}

impl Blend {
    pub(crate) fn apply(self, src: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
        std::array::from_fn(|i| match self {
            Self::Replace => src[i],
            Self::Over => src[i] + dst[i] * (1. - src[3]),
            Self::Add => src[i] + dst[i],
            Self::Max => src[i].max(dst[i]),
        })
    }
}

/// The images that take a pass's resolved samples when it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolve<T> {
    pub color: Option<T>,
    /// Takes sample zero, as every implementation can.
    pub depth: Option<T>,
    /// [x, y, width, height] in texels.
    pub area: [u32; 4],
}

impl Resolve<Target> {
    pub fn check(&self, color: &Target, depth: Option<&Target>) -> Result<(), GpuError> {
        let [x, y, w, h] = self.area;
        if w == 0 || h == 0 { return Err(GpuError::OutOfBounds) }
        check_range(x.into(), w.into(), color.width.into())?;
        check_range(y.into(), h.into(), color.height.into())?;
        let sources = [Some(color), depth];
        let targets = [self.color, self.depth];
        for (i, to) in targets.iter().enumerate() {
            let Some(to) = to else { continue };
            let from = sources[i].ok_or(GpuError::InvalidHandle)?;
            if (from.samples, to.samples) != (Samples::Four, Samples::One) || from.format != to.format {
                return Err(GpuError::Unsupported)
            }
            if (from.width, from.height) != (to.width, to.height) { return Err(GpuError::OutOfBounds) }
            for other in sources.into_iter().flatten().chain(targets[..i].iter().flatten()) {
                if to.overlaps(*other)? { return Err(GpuError::OutOfBounds) }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageOp {
    Copy,
    /// The mean of a color texel's samples.
    Resolve,
    Blit(FilterMode),
}

/// Two corners in each image, [x0, y0, x1, y1]. Swapped corners mirror a blit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageRegion {
    pub src: [u32; 4],
    pub dst: [u32; 4],
}

/// Order the corners of a region that lies inside an image.
fn ordered([x0, y0, x1, y1]: [u32; 4], image: &Target) -> Result<[u32; 4], GpuError> {
    let rect = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
    if x0 == x1 || y0 == y1 || rect[2] > image.width || rect[3] > image.height { return Err(GpuError::OutOfBounds) }
    Ok(rect)
}

impl ImageRegion {
    /// [x, y, width, height] in each image, for a copy that passed `check`.
    pub fn rects(&self) -> [[u32; 4]; 2] { [self.src, self.dst].map(|[x0, y0, x1, y1]| [x0, y0, x1 - x0, y1 - y0]) }

    pub fn check(&self, src: &Target, dst: &Target, op: ImageOp) -> Result<(), GpuError> {
        let (from, to) = (ordered(self.src, src)?, ordered(self.dst, dst)?);
        let depth = src.format.is_depth() || dst.format.is_depth();
        let supported = match op {
            ImageOp::Copy => src.samples == dst.samples && (src.format == dst.format
                || !depth && src.format.bytes_per_texel() == dst.format.bytes_per_texel()),
            ImageOp::Resolve => !depth && src.format == dst.format
                && (src.samples, dst.samples) == (Samples::Four, Samples::One),
            ImageOp::Blit(filter) => (src.samples, dst.samples) == (Samples::One, Samples::One)
                && (!depth || src.format == dst.format && filter == FilterMode::Nearest),
        };
        if !supported { return Err(GpuError::Unsupported) }
        let size = |r: [u32; 4]| (r[2] - r[0], r[3] - r[1]);
        if !matches!(op, ImageOp::Blit(_)) && ((from, to) != (self.src, self.dst) || size(from) != size(to)) {
            return Err(GpuError::OutOfBounds)
        }
        let apart = |a: usize| from[a + 2] <= to[a] || to[a + 2] <= from[a];
        if src.overlaps(*dst)? && (src != dst || !(apart(0) || apart(1))) { return Err(GpuError::OutOfBounds) }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_round_to_even_and_keep_subnormals_infinities_and_signs() {
        for bits in 0..=u16::MAX {
            let value = half_value(bits);
            if value.is_nan() { assert_eq!(half_bits(value), bits & 0x8000 | 0x7e00); }
            else { assert_eq!(half_bits(value), bits, "{value}"); }
        }
        for (value, bits) in [
            (1f32, 0x3c00), (-2.5, 0xc100), (65504., 0x7bff), (65519.996, 0x7bff), (65520., 0x7c00), (-1e9, 0xfc00),
            (1. + 1. / 2048., 0x3c00), (1. + 3. / 2048., 0x3c02), // ties
            (6.1035156e-5, 0x0400), (5.9604645e-8, 1), (2.9802322e-8, 0), (2.9802326e-8, 1), (-1e-30, 0x8000),
            (6.1005e-5, 0x03ff), (6.1034e-5, 0x0400),
            (f32::from_bits(0x7f80_0001), 0x7e00), (f32::from_bits(0xffff_ffff), 0xfe00),
        ] { assert_eq!(half_bits(value), bits, "{value}"); }
    }

    #[test]
    fn compare_ops_order_the_fragment_before_the_stored_depth() {
        use CompareOp::*;
        for (op, expected) in [
            (Never, [false; 3]), (Less, [true, false, false]), (Equal, [false, true, false]),
            (LessOrEqual, [true, true, false]), (Greater, [false, false, true]), (NotEqual, [true, false, true]),
            (GreaterOrEqual, [false, true, true]), (Always, [true; 3]),
        ] { assert_eq!([0.25, 0.5, 0.75].map(|z| op.passes(z, 0.5)), expected, "{op:?}"); }
    }
}
