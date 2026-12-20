//! `TEXTURE` and `SAMPLER` descriptors (`cmdbuf.xml` `Texture` 24 B and `Sampler` 8 B).
//!
//! Bitfields match Mesa `src/asahi/genxml/cmdbuf.xml` (`SPDX-License-Identifier: MIT`):
//! - `Texture` (`24` B): `[3:0]` dimension, `[5:4]` layout (`Linear=0`, `Twiddled=1`, `GPU=2`,
//!   `Interchange=3`), `[12:6]` channels, `[15:13]` type, `[27:16]` 3-bit swizzles,
//!   `[41:28]` `width - 1`, `[55:42]` `height - 1`, `[63:56]` first/last level, `[64]` samples,
//!   `[101:66]` `address >> 4`, `[109:102]` flags, `[127:110]` `(stride - 16) >> 4` (linear) or
//!   `[123:110]` `depth - 1` (non-linear), and `[191:128]` extended / software word.
//! - `Sampler` (`8` B): `[19:0]` 4:6 fixed-point min/max LOD, `[22:20]` `log2(max_anisotropy)`,
//!   `[28:23]` mag/min/mip filters, `[37:29]` wrap S/T/R, `[38]` pixel coordinates,
//!   `[42:39]` compare func/enable, `[56:55]` border colour, `[57]` seamful cube maps.
#![forbid(unsafe_code)]

use super::{
    check_40bit_aligned_va, ChannelSwizzle, DescError, ImageMode, PixelFormat, SurfaceLayout,
    TextureDimension, MAX_RT_DIM, MAX_TEX_STRIDE_BYTES,
};
use crate::uat::{VaSpace, UAT_PAGE_SIZE};

/// Driver-reserved `TTBR0` VA of a zeroed 16 KiB page (`agx_abi.h` `AGX_ZERO_PAGE_ADDRESS` = `1 << 32`,
/// or any mapped zero page above page 0); null `TEXTURE` descriptors point here so stray samples read zeros.
pub const AGX_ZERO_PAGE_ADDRESS: u64 = UAT_PAGE_SIZE;

/// `TEXTURE` storage layout (`Linear` carries its row stride; non-linear uses `SurfaceLayout`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureLayoutKind {
    /// Row-major texels; rows start `stride_bytes` apart (16-byte multiple, `>= width * bpp`).
    Linear { stride_bytes: u32 },
    Twiddled,
    GpuTiled,
    Interchange,
}

impl TextureLayoutKind {
    pub const fn surface_layout(self) -> SurfaceLayout {
        match self {
            Self::Linear { .. } => SurfaceLayout::Linear,
            Self::Twiddled => SurfaceLayout::Twiddled,
            Self::GpuTiled => SurfaceLayout::Gpu,
            Self::Interchange => SurfaceLayout::Interchange,
        }
    }

    pub const fn code(self) -> u8 {
        self.surface_layout() as u8
    }
}

/// 24-byte `TEXTURE` descriptor (`cmdbuf.xml` `struct Texture`, 192 bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Texture2dDesc {
    pub address: u64,
    pub dimension: TextureDimension,
    pub layout: TextureLayoutKind,
    pub format: PixelFormat,
    pub swizzle: [ChannelSwizzle; 4],
    pub width: u32,
    pub height: u32,
    /// Array layers or depth slices; `1` for a plain 2D texture (non-linear only).
    pub depth: u32,
    pub first_level: u8,
    pub last_level: u8,
    pub samples: u8,
    pub mode: ImageMode,
    pub compressed: bool,
    pub compression: u8,
    pub srgb_2_channel: bool,
    pub page_aligned_layers: bool,
    pub extended: bool,
    pub extended_word: u64,
    /// Driver-side byte size of the backing storage (`validate` checks bounds); never placed in
    /// hardware words unless `extended` is false and buffer texture metadata is used.
    pub buffer_size_sw: u64,
}

impl Texture2dDesc {
    /// Single-level, single-sample 2D texture with the format's own read swizzle.
    pub fn new(
        address: u64,
        width: u32,
        height: u32,
        format: PixelFormat,
        layout: TextureLayoutKind,
        buffer_size_sw: u64,
    ) -> Result<Self, DescError> {
        let desc = Self {
            address,
            dimension: TextureDimension::Dim2d,
            layout,
            format,
            swizzle: format.texture_swizzle(),
            width,
            height,
            depth: 1,
            first_level: 0,
            last_level: 0,
            samples: 1,
            mode: ImageMode::Normal,
            compressed: false,
            compression: 0,
            srgb_2_channel: false,
            page_aligned_layers: false,
            extended: false,
            extended_word: 0,
            buffer_size_sw,
        };
        desc.validate()?;
        Ok(desc)
    }

    /// Null descriptor: a 1×1 twiddled view of the zero page forcing `(0, 0, 0, 0)` swizzle.
    pub const fn null() -> Self {
        use ChannelSwizzle::Zero;
        Self {
            address: AGX_ZERO_PAGE_ADDRESS,
            dimension: TextureDimension::Dim2d,
            layout: TextureLayoutKind::Twiddled,
            format: PixelFormat::B8G8R8A8Unorm,
            swizzle: [Zero, Zero, Zero, Zero],
            width: 1,
            height: 1,
            depth: 1,
            first_level: 0,
            last_level: 0,
            samples: 1,
            mode: ImageMode::Normal,
            compressed: false,
            compression: 0,
            srgb_2_channel: false,
            page_aligned_layers: false,
            extended: false,
            extended_word: 0,
            buffer_size_sw: UAT_PAGE_SIZE,
        }
    }

    /// Validates dimensions, 16-byte / 40-bit address, stride, mip levels, samples, and span.
    pub fn validate(&self) -> Result<(), DescError> {
        for dim in [self.width, self.height, self.depth] {
            if dim == 0 {
                return Err(DescError::ZeroDimension);
            }
            if dim > MAX_RT_DIM {
                return Err(DescError::DimensionTooLarge(dim));
            }
        }
        if self.first_level > self.last_level {
            return Err(DescError::InvalidLevels { first: self.first_level, last: self.last_level });
        }
        if self.last_level > 15 {
            return Err(DescError::TooManyLevels(self.last_level + 1));
        }
        match self.samples {
            1 | 2 | 4 => {}
            other => return Err(DescError::InvalidSampleCount(other)),
        }
        if self.compression > 3 {
            return Err(DescError::FieldOverflow { field: "texture.compression", value: u64::from(self.compression) });
        }
        check_40bit_aligned_va(self.address, 0xf)?;
        let block_bytes = u64::from(self.format.bytes_per_pixel()) * u64::from(self.samples);
        let row_bytes = u64::from(self.width) * block_bytes;
        let slice_bytes = match self.layout {
            TextureLayoutKind::Linear { stride_bytes } => {
                let stride = u64::from(stride_bytes);
                if stride < row_bytes
                    || stride_bytes < 16
                    || (stride_bytes & 0xf) != 0
                    || stride_bytes > MAX_TEX_STRIDE_BYTES
                {
                    return Err(DescError::InvalidStride { stride: stride_bytes, min_stride: row_bytes as u32 });
                }
                if self.depth != 1 && !self.extended {
                    return Err(DescError::FieldOverflow { field: "texture.depth(linear)", value: u64::from(self.depth) });
                }
                stride * u64::from(self.height)
            }
            TextureLayoutKind::Twiddled => {
                // `ail_initialize_twiddled` (`src/asahi/layout/layout.c`): cacheline-aligned POT mip levels.
                let pot_w = self.width.next_power_of_two();
                let pot_h = self.height.next_power_of_two();
                let mut total = 0u64;
                for lvl in 0..=self.last_level {
                    let lw = u64::from((pot_w >> lvl).max(1));
                    let lh = u64::from((pot_h >> lvl).max(1));
                    let lvl_bytes = (lw * lh * block_bytes).next_multiple_of(64);
                    total = total.checked_add(lvl_bytes).ok_or(DescError::Overflow)?;
                }
                if self.page_aligned_layers { total.next_multiple_of(UAT_PAGE_SIZE) } else { total }
            }
            TextureLayoutKind::GpuTiled | TextureLayoutKind::Interchange => {
                let mut total = 0u64;
                for lvl in 0..=self.last_level {
                    let lw = u64::from((self.width >> lvl).max(1));
                    let lh = u64::from((self.height >> lvl).max(1));
                    let lvl_bytes = lw * lh * block_bytes;
                    let padded = if self.last_level > 0 { lvl_bytes.next_multiple_of(64) } else { lvl_bytes };
                    total = total.checked_add(padded).ok_or(DescError::Overflow)?;
                }
                if self.page_aligned_layers { total.next_multiple_of(UAT_PAGE_SIZE) } else { total }
            }
        };
        let needed = slice_bytes.checked_mul(u64::from(self.depth)).ok_or(DescError::Overflow)?;
        if self.buffer_size_sw < needed {
            return Err(DescError::BufferTooSmall { needed, got: self.buffer_size_sw });
        }
        let space = VaSpace::classify(self.address).ok_or(DescError::InvalidGpuVa(self.address))?;
        let last_byte = self.address.checked_add(self.buffer_size_sw - 1).ok_or(DescError::Overflow)?;
        if last_byte >= crate::desc::AGX_40BIT_VA_LIMIT {
            return Err(DescError::AddressOutOfAperture(last_byte));
        }
        if VaSpace::classify(last_byte) != Some(space) {
            return Err(DescError::InvalidGpuVa(last_byte));
        }
        Ok(())
    }

    /// Encodes the 24-byte `TEXTURE` descriptor as `[u32; 6]` little-endian words (`cmdbuf.xml`).
    pub fn encode_words(&self) -> Result<[u32; 6], DescError> {
        let [w0, w1, w2] = self.encode_u64s()?;
        Ok([
            w0 as u32,
            (w0 >> 32) as u32,
            w1 as u32,
            (w1 >> 32) as u32,
            w2 as u32,
            (w2 >> 32) as u32,
        ])
    }

    /// Encodes the 24-byte `TEXTURE` descriptor as three 64-bit little-endian words.
    pub fn encode_u64s(&self) -> Result<[u64; 3], DescError> {
        self.validate()?;
        let word0 = u64::from(self.dimension as u8)
            | (u64::from(self.layout.code()) << 4)
            | (u64::from(self.format.channels() as u8) << 6)
            | (u64::from(self.format.texture_type() as u8) << 13)
            | (u64::from(self.swizzle[0] as u8) << 16)
            | (u64::from(self.swizzle[1] as u8) << 19)
            | (u64::from(self.swizzle[2] as u8) << 22)
            | (u64::from(self.swizzle[3] as u8) << 25)
            | (u64::from(self.width - 1) << 28)
            | (u64::from(self.height - 1) << 42)
            | (u64::from(self.first_level) << 56)
            | (u64::from(self.last_level) << 60);

        let samples_bit = u64::from(self.samples == 4);
        let unk_mipmapped = u64::from(self.last_level > self.first_level);
        let mut word1 = samples_bit
            | ((self.address >> 4) << 2)
            | (unk_mipmapped << 38)
            | (u64::from(self.compressed) << 39)
            | (u64::from(self.mode as u8) << 40)
            | (u64::from(self.compression) << 42)
            | (u64::from(self.format.is_srgb()) << 44)
            | (u64::from(self.srgb_2_channel) << 45);

        match self.layout {
            TextureLayoutKind::Linear { stride_bytes } => {
                let stride_shr4 = u64::from((stride_bytes - 16) >> 4);
                word1 |= stride_shr4 << 46;
            }
            TextureLayoutKind::Twiddled | TextureLayoutKind::GpuTiled | TextureLayoutKind::Interchange => {
                word1 |= u64::from(self.depth - 1) << 46;
                word1 |= u64::from(self.page_aligned_layers) << 62;
            }
        }
        word1 |= u64::from(self.extended) << 63;

        Ok([word0, word1, self.extended_word])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FilterMode {
    Nearest = 0,
    Linear = 1,
    Bicubic = 2,
}

/// Filtering between mip levels (`cmdbuf.xml` `enum Mip filter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MipFilterMode {
    None = 0,
    Nearest = 1,
    Linear = 2,
}

/// Texture coordinate wrap mode (`cmdbuf.xml` `enum Wrap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AddressMode {
    ClampToEdge = 0,
    Repeat = 1,
    MirrorRepeat = 2,
    ClampToBorder = 3,
    ClampGl = 4,
    MirrorClampToEdge = 5,
}

/// Colour returned by [`AddressMode::ClampToBorder`] outside the texture (`cmdbuf.xml` `enum Border colour`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BorderColor {
    TransparentBlack = 0,
    OpaqueBlack = 1,
    OpaqueWhite = 2,
    Custom = 3,
}

/// Depth comparison operator (`cmdbuf.xml` `enum Compare func`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CompareFunc {
    Lequal = 0,
    Gequal = 1,
    Less = 2,
    Greater = 3,
    Equal = 4,
    NotEqual = 5,
    Always = 6,
    Never = 7,
}

/// 8-byte `SAMPLER` descriptor (`cmdbuf.xml` `struct Sampler`, 64 bits).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerDesc {
    pub min_filter: FilterMode,
    pub mag_filter: FilterMode,
    pub mip_filter: MipFilterMode,
    pub wrap_s: AddressMode,
    pub wrap_t: AddressMode,
    pub wrap_r: AddressMode,
    pub lod_min: f32,
    pub lod_max: f32,
    /// `1`, `2`, `4`, `8`, or `16`; `1` disables anisotropic filtering.
    pub max_anisotropy: u8,
    pub pixel_coordinates: bool,
    pub compare_func: CompareFunc,
    pub compare_enable: bool,
    pub border_color: BorderColor,
    pub seamful_cube_maps: bool,
}

impl Default for SamplerDesc {
    fn default() -> Self {
        Self {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Linear,
            mip_filter: MipFilterMode::None,
            wrap_s: AddressMode::ClampToEdge,
            wrap_t: AddressMode::ClampToEdge,
            wrap_r: AddressMode::ClampToEdge,
            lod_min: 0.0,
            lod_max: 14.0,
            max_anisotropy: 1,
            pixel_coordinates: false,
            compare_func: CompareFunc::Lequal,
            compare_enable: false,
            border_color: BorderColor::TransparentBlack,
            seamful_cube_maps: false,
        }
    }
}

impl SamplerDesc {
    pub fn validate(&self) -> Result<(), DescError> {
        if self.lod_min.is_nan() || self.lod_max.is_nan() || self.lod_min > self.lod_max {
            return Err(DescError::InvalidLodRange);
        }
        if !matches!(self.max_anisotropy, 1 | 2 | 4 | 8 | 16) {
            return Err(DescError::InvalidAnisotropy(self.max_anisotropy));
        }
        Ok(())
    }

    /// Encodes the 8-byte `SAMPLER` descriptor (`cmdbuf.xml`).
    pub fn encode_word(&self) -> Result<u64, DescError> {
        self.validate()?;
        let min_lod = pack_lod(self.lod_min);
        let max_lod = pack_lod(self.lod_max);
        let aniso_log2 = u64::from(self.max_anisotropy.trailing_zeros());
        Ok(u64::from(min_lod)
            | (u64::from(max_lod) << 10)
            | (aniso_log2 << 20)
            | (u64::from(self.mag_filter as u8) << 23)
            | (u64::from(self.min_filter as u8) << 25)
            | (u64::from(self.mip_filter as u8) << 27)
            | (u64::from(self.wrap_s as u8) << 29)
            | (u64::from(self.wrap_t as u8) << 32)
            | (u64::from(self.wrap_r as u8) << 35)
            | (u64::from(self.pixel_coordinates) << 38)
            | (u64::from(self.compare_func as u8) << 39)
            | (u64::from(self.compare_enable) << 42)
            | (u64::from(self.border_color as u8) << 55)
            | (u64::from(self.seamful_cube_maps) << 57))
    }

    pub fn encode_words(&self) -> Result<[u32; 2], DescError> {
        let word = self.encode_word()?;
        Ok([word as u32, (word >> 32) as u32])
    }
}

/// 4:6 fixed-point LOD clamp (`agx_pack_header.h` `__gen_pack_lod`, range `[0.0, 14.0]`).
fn pack_lod(lod: f32) -> u16 {
    let scaled = lod * 64.0;
    if scaled <= 0.0 {
        0
    } else if scaled >= 0x380 as f32 {
        0x380
    } else {
        scaled as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_descriptor_matches_cmdbuf_xml() {
        let layout = TextureLayoutKind::Linear { stride_bytes: 1024 };
        let tex = Texture2dDesc::new(
            0x0000_0012_3456_7840,
            256,
            128,
            PixelFormat::B8G8R8A8Unorm,
            layout,
            1024 * 128,
        )
        .unwrap();
        let [w0, w1, w2] = tex.encode_u64s().unwrap();
        let expected_w0 = 2u64 // Dim2d
            | (0u64 << 4) // Linear
            | (0x28u64 << 6) // R8G8B8A8
            | (0u64 << 13) // Unorm
            | (2u64 << 16) // B
            | (1u64 << 19) // G
            | (0u64 << 22) // R
            | (3u64 << 25) // A
            | (255u64 << 28) // width - 1
            | (127u64 << 42); // height - 1
        let expected_w1 = ((0x0000_0012_3456_7840u64 >> 4) << 2)
            | (u64::from((1024u32 - 16) >> 4) << 46);
        assert_eq!(w0, expected_w0);
        assert_eq!(w1, expected_w1);
        assert_eq!(w2, 0);

        let null = Texture2dDesc::null();
        let [nw0, nw1, nw2] = null.encode_u64s().unwrap();
        assert_eq!((nw0 >> 4) & 3, 1); // Twiddled
        assert_eq!((nw0 >> 16) & 0xfff, (5 << 9) | (5 << 6) | (5 << 3) | 5); // all Zero (5)
        assert_eq!((nw1 >> 2) & 0xf_ffff_ffff, AGX_ZERO_PAGE_ADDRESS >> 4);
        assert_eq!(nw2, 0);
    }

    #[test]
    fn texture_validation_guards() {
        let layout = TextureLayoutKind::Linear { stride_bytes: MAX_TEX_STRIDE_BYTES + 16 };
        assert!(matches!(
            Texture2dDesc::new(0x6000_0000, 16, 16, PixelFormat::B8G8R8A8Unorm, layout, 1 << 30),
            Err(DescError::InvalidStride { .. })
        ));
        let layout = TextureLayoutKind::Linear { stride_bytes: 64 };
        assert_eq!(
            Texture2dDesc::new(0x6000_0000, 16, 16, PixelFormat::B8G8R8A8Unorm, layout, 64 * 15),
            Err(DescError::BufferTooSmall { needed: 64 * 16, got: 64 * 15 })
        );
        let tex = Texture2dDesc::new(0x6000_0000, 16, 16, PixelFormat::B8G8R8A8Unorm, layout, 4096).unwrap();
        assert_eq!(Texture2dDesc { depth: 0, ..tex }.validate(), Err(DescError::ZeroDimension));
        assert_eq!(
            Texture2dDesc { first_level: 2, last_level: 1, ..tex }.validate(),
            Err(DescError::InvalidLevels { first: 2, last: 1 })
        );
        assert_eq!(Texture2dDesc { samples: 0, ..tex }.validate(), Err(DescError::InvalidSampleCount(0)));
        assert_eq!(Texture2dDesc { address: 0x6000_0008, ..tex }.validate(), Err(DescError::UnalignedAddress(0x6000_0008)));
        let edge = crate::desc::AGX_40BIT_VA_LIMIT - 0x1000;
        assert_eq!(
            Texture2dDesc { address: edge, buffer_size_sw: 0x2000, ..tex }.validate(),
            Err(DescError::AddressOutOfAperture(edge + 0x1fff))
        );

        let tw_base = Texture2dDesc {
            layout: TextureLayoutKind::Twiddled,
            buffer_size_sw: 256 * 256 * 4,
            ..Texture2dDesc::new(
                0x6000_0000,
                256,
                256,
                PixelFormat::R8G8B8A8Unorm,
                TextureLayoutKind::Twiddled,
                256 * 256 * 4,
            )
            .unwrap()
        };
        assert_eq!(
            Texture2dDesc { last_level: 1, ..tw_base }.validate(),
            Err(DescError::BufferTooSmall { needed: 256 * 256 * 4 + 128 * 128 * 4, got: 256 * 256 * 4 })
        );
        assert_eq!(
            Texture2dDesc { samples: 4, ..tw_base }.validate(),
            Err(DescError::BufferTooSmall { needed: 256 * 256 * 4 * 4, got: 256 * 256 * 4 })
        );
    }

    #[test]
    fn sampler_descriptor_matches_cmdbuf_xml() {
        let samp = SamplerDesc {
            min_filter: FilterMode::Linear,
            mag_filter: FilterMode::Nearest,
            mip_filter: MipFilterMode::Linear,
            wrap_s: AddressMode::Repeat,
            wrap_t: AddressMode::MirrorRepeat,
            wrap_r: AddressMode::ClampToBorder,
            lod_min: 1.0,
            lod_max: f32::INFINITY,
            max_anisotropy: 8,
            pixel_coordinates: true,
            compare_func: CompareFunc::Less,
            compare_enable: true,
            border_color: BorderColor::OpaqueWhite,
            seamful_cube_maps: true,
        };
        let word = samp.encode_word().unwrap();
        assert_eq!(word & 0x3ff, 64); // 1.0 * 64
        assert_eq!((word >> 10) & 0x3ff, 0x380); // +inf clamped to 14.0
        assert_eq!((word >> 20) & 0x7, 3); // log2(8)
        assert_eq!((word >> 23) & 0x3, 0); // mag Nearest
        assert_eq!((word >> 25) & 0x3, 1); // min Linear
        assert_eq!((word >> 27) & 0x3, 2); // mip Linear
        assert_eq!((word >> 29) & 0x7, 1); // wrap_s Repeat
        assert_eq!((word >> 32) & 0x7, 2); // wrap_t MirrorRepeat
        assert_eq!((word >> 35) & 0x7, 3); // wrap_r ClampToBorder
        assert_eq!((word >> 38) & 1, 1); // pixel_coordinates
        assert_eq!((word >> 39) & 0x7, 2); // Less
        assert_eq!((word >> 42) & 1, 1); // compare_enable
        assert_eq!((word >> 55) & 0x3, 2); // OpaqueWhite
        assert_eq!((word >> 57) & 1, 1); // seamful_cube_maps

        assert_eq!(SamplerDesc { lod_min: 5.0, lod_max: 4.0, ..samp }.validate(), Err(DescError::InvalidLodRange));
        assert_eq!(SamplerDesc { lod_min: f32::NAN, ..samp }.validate(), Err(DescError::InvalidLodRange));
        assert_eq!(SamplerDesc { max_anisotropy: 3, ..samp }.validate(), Err(DescError::InvalidAnisotropy(3)));
    }
}
