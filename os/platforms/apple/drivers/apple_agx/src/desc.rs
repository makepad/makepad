//! Render-target tile geometry, pixel formats, `PBE`, `ZLS`, and `ISP` descriptors.
//!
//! Bitfields and constants match Mesa `src/asahi/genxml/cmdbuf.xml` and `src/asahi/layout/formats.c`
//! (`SPDX-License-Identifier: MIT`), alongside the `AGXFastRenderTargetG16` / `AGXRenderTargetMemoryG16`
//! tile geometry math from `docs/hw-specs/apple-m4-agx-g16g.md` (§4.1).
#![forbid(unsafe_code)]

use crate::ring::{RegWrite, FAST_BLIT_REG_IDS};
use crate::uat::VaSpace;

mod pipeline;
mod texture;
pub use pipeline::*;
pub use texture::*;

pub const BASE_TILE_PX: u32 = 32;
pub const BASE_TILE_SHIFT: u32 = 5;
pub const USC_SHADER_ALIGN: u64 = 128;
pub const MAX_RT_DIM: u32 = 16_384;
pub const MAX_TEX_STRIDE_BYTES: u32 = 0x4_0000 * 16;
pub const PBE_MAX_LINEAR_STRIDE_BYTES: u32 = (1 << 21) + 4;
pub const AGX_40BIT_VA_LIMIT: u64 = 1u64 << 40;

/// Default `FastBlit` viewport float scale (`tan(60°) ≈ 1.732051f32`, `§4.1`).
pub const FAST_BLIT_DEFAULT_SCALE_BITS: u32 = 0x3fdd_b3d9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescError {
    ZeroDimension,
    DimensionTooLarge(u32),
    InvalidShift { x_shift: u32, y_shift: u32 },
    OriginOverflow { x_origin: u32, y_origin: u32 },
    Overflow,
    InvalidStride { stride: u32, min_stride: u32 },
    UnalignedAddress(u64),
    InvalidGpuVa(u64),
    AddressOutOfAperture(u64),
    AddressAboveShaderBase { addr: u64, shader_base: u64 },
    TileCountOverflow { tiles_x: u32, tiles_y: u32 },
    InvalidLayoutCode(u8),
    InvalidSampleCount(u8),
    ZeroLevels,
    InvalidLevels { first: u8, last: u8 },
    TooManyLevels(u8),
    BufferTooSmall { needed: u64, got: u64 },
    InvalidLodRange,
    InvalidAnisotropy(u8),
    InvalidRect,
    InvalidComponentCount(u8),
    InvalidChannelSwizzle(ChannelSwizzle),
    InvalidViewportCount(u8),
    EmptyPppRecord,
    EmptyUniformRange,
    UniformRangeOverflow { start_halfs: u16, size_halfs: u16 },
    InvalidGroupValue { field: &'static str, value: u32 },
    FieldOverflow { field: &'static str, value: u64 },
}

/// Hardware tile granularity (`16x16` or `32x32` over `32 px` base unit, `§4.1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileDims {
    Tile32x32,
    Tile16x16,
    Custom { x_shift: u32, y_shift: u32 },
}

impl TileDims {
    pub const fn shifts(self) -> Result<(u32, u32), DescError> {
        match self {
            Self::Tile32x32 => Ok((0, 0)),
            Self::Tile16x16 => Ok((1, 1)),
            Self::Custom { x_shift, y_shift } => {
                if x_shift > 15 || y_shift > 15 {
                    Err(DescError::InvalidShift { x_shift, y_shift })
                } else {
                    Ok((x_shift, y_shift))
                }
            }
        }
    }
}

/// Computed `AGXFastRenderTargetG16` & `AGXRenderTargetMemoryG16` tile geometry (`§4.1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderTargetGeometry {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub x_start_tile: u32,
    pub y_start_tile: u32,
    pub tiles_x: u32,
    pub tiles_y: u32,
    pub x_shift: u32,
    pub y_shift: u32,
    pub fast_rt_origin_word: u32,
    pub rtm_dimensions_word: u32,
    pub rtm_tile_counts_word: u32,
    pub reg_10018_tile_shift: u64,
    pub reg_100b0_tile_counts: u64,
}

impl RenderTargetGeometry {
    pub fn compute(x: u32, y: u32, width: u32, height: u32, tile_dims: TileDims) -> Result<Self, DescError> {
        if width == 0 || height == 0 {
            return Err(DescError::ZeroDimension);
        }
        if width > MAX_RT_DIM {
            return Err(DescError::DimensionTooLarge(width));
        }
        if height > MAX_RT_DIM {
            return Err(DescError::DimensionTooLarge(height));
        }
        let (x_shift, y_shift) = tile_dims.shifts()?;
        let x_end = x.checked_add(width).and_then(|v| v.checked_add(BASE_TILE_PX - 1)).ok_or(DescError::Overflow)?;
        let y_end = y.checked_add(height).and_then(|v| v.checked_add(BASE_TILE_PX - 1)).ok_or(DescError::Overflow)?;

        let x_start_tile = x >> BASE_TILE_SHIFT;
        let y_start_tile = y >> BASE_TILE_SHIFT;
        let x_origin_shifted = u64::from(x_start_tile).checked_shl(x_shift).ok_or(DescError::Overflow)?;
        let y_origin_shifted = u64::from(y_start_tile).checked_shl(y_shift).ok_or(DescError::Overflow)?;
        if x_origin_shifted > 0xffff || y_origin_shifted > 0xffff {
            return Err(DescError::OriginOverflow {
                x_origin: x_origin_shifted.min(u64::from(u32::MAX)) as u32,
                y_origin: y_origin_shifted.min(u64::from(u32::MAX)) as u32,
            });
        }
        let x_origin_shifted = x_origin_shifted as u32;
        let y_origin_shifted = y_origin_shifted as u32;

        let tiles_x = (x_end >> BASE_TILE_SHIFT) - x_start_tile;
        let tiles_y = (y_end >> BASE_TILE_SHIFT) - y_start_tile;
        let x_tiles_shifted = u64::from(tiles_x).checked_shl(x_shift).ok_or(DescError::Overflow)?;
        let y_tiles_shifted = u64::from(tiles_y).checked_shl(y_shift).ok_or(DescError::Overflow)?;
        if x_tiles_shifted > 0x3ff || y_tiles_shifted > 0x3ff || tiles_x > 0xfff || tiles_y > 0xfff {
            return Err(DescError::TileCountOverflow { tiles_x, tiles_y });
        }
        let x_tiles_shifted = x_tiles_shifted as u32;
        let y_tiles_shifted = y_tiles_shifted as u32;

        Ok(Self {
            x,
            y,
            width,
            height,
            x_start_tile,
            y_start_tile,
            tiles_x,
            tiles_y,
            x_shift,
            y_shift,
            fast_rt_origin_word: (x_origin_shifted << 16) | y_origin_shifted,
            rtm_dimensions_word: ((height - 1) << 16) | (width - 1),
            rtm_tile_counts_word: ((tiles_y - 1) << 12) | (tiles_x - 1),
            reg_10018_tile_shift: u64::from(x_shift | (y_shift << 4)),
            reg_100b0_tile_counts: (u64::from(x_tiles_shifted) << 16) | u64::from(y_tiles_shifted),
        })
    }
}

/// Hardware channel selector (`cmdbuf.xml` `enum Channel`).
///
/// `TEXTURE` descriptors encode 3-bit channels (`0..=5`); `PBE` descriptors encode 2-bit
/// channels (`0..=3`, i.e., `R..=A`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ChannelSwizzle {
    R = 0,
    G = 1,
    B = 2,
    A = 3,
    One = 4,
    Zero = 5,
}

/// Texture / PBE channel layout code (`cmdbuf.xml` `enum Channels`, 7-bit field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ChannelsFormat {
    R8 = 0x00,
    R16 = 0x09,
    R8G8 = 0x0a,
    R5G6B5 = 0x0b,
    R4G4B4A4 = 0x0c,
    A1R5G5B5 = 0x0d,
    R5G5B5A1 = 0x0e,
    R32 = 0x21,
    R16G16 = 0x23,
    R11G11B10 = 0x25,
    R10G10B10A2 = 0x26,
    R9G9B9E5 = 0x27,
    R8G8B8A8 = 0x28,
    R32G32 = 0x31,
    R16G16B16A16 = 0x32,
    R32G32B32A32 = 0x38,
}

/// Texture / PBE numeric interpretation (`cmdbuf.xml` `enum Texture Type`, 3-bit field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TextureType {
    Unorm = 0,
    Snorm = 1,
    Uint = 2,
    Sint = 3,
    Float = 4,
    Xr = 5,
}

/// Texture / PBE dimensionality (`cmdbuf.xml` `enum Texture dimension`, 4-bit field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TextureDimension {
    Dim1d = 0,
    Dim1dArray = 1,
    Dim2d = 2,
    Dim2dArray = 3,
    Dim2dMs = 4,
    Dim3d = 5,
    Cube = 6,
    CubeArray = 7,
    Dim2dMsArray = 8,
}

/// Surface storage layout (`cmdbuf.xml` `enum Layout`, 2-bit field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SurfaceLayout {
    Linear = 0,
    Twiddled = 1,
    Gpu = 2,
    Interchange = 3,
}

/// Image sparse/counter mode (`cmdbuf.xml` `enum Image Mode`, 2-bit field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ImageMode {
    Normal = 0,
    NonSparseCounters = 1,
    SparseNoCounters = 2,
    Sparse = 3,
}

/// Supported pixel formats for scanout, rendering, and texture sampling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    B8G8R8A8Unorm,
    X8R8G8B8Unorm,
    X2R10G10B10Unorm,
    R10G10B10A2Unorm,
    R8G8B8A8Unorm,
    B8G8R8A8Srgb,
    R8G8B8A8Srgb,
    R32G32B32A32Float,
    R16G16B16A16Float,
    R32Float,
    R32Uint,
    /// One 8-bit unorm channel (font/SDF atlases, video luma planes).
    R8Unorm,
    /// Two 8-bit unorm channels (interleaved video chroma planes).
    R8G8Unorm,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::R32G32B32A32Float => 16,
            Self::R16G16B16A16Float => 8,
            Self::R8Unorm => 1,
            Self::R8G8Unorm => 2,
            _ => 4,
        }
    }

    /// `cmdbuf.xml` 7-bit `Channels` code (`src/asahi/layout/formats.c`).
    pub const fn channels(self) -> ChannelsFormat {
        match self {
            Self::B8G8R8A8Unorm
            | Self::X8R8G8B8Unorm
            | Self::R8G8B8A8Unorm
            | Self::B8G8R8A8Srgb
            | Self::R8G8B8A8Srgb => ChannelsFormat::R8G8B8A8,
            Self::X2R10G10B10Unorm | Self::R10G10B10A2Unorm => ChannelsFormat::R10G10B10A2,
            Self::R32G32B32A32Float => ChannelsFormat::R32G32B32A32,
            Self::R16G16B16A16Float => ChannelsFormat::R16G16B16A16,
            Self::R32Float | Self::R32Uint => ChannelsFormat::R32,
            Self::R8Unorm => ChannelsFormat::R8,
            Self::R8G8Unorm => ChannelsFormat::R8G8,
        }
    }

    pub const fn texture_type(self) -> TextureType {
        match self {
            Self::R32G32B32A32Float | Self::R16G16B16A16Float | Self::R32Float => TextureType::Float,
            Self::R32Uint => TextureType::Uint,
            _ => TextureType::Unorm,
        }
    }

    pub const fn is_srgb(self) -> bool {
        matches!(self, Self::B8G8R8A8Srgb | Self::R8G8B8A8Srgb)
    }

    /// Texture read swizzle (`cmdbuf.xml` `Texture.Swizzle {R,G,B,A}`): maps memory components
    /// to logical `(R, G, B, A)`.
    pub const fn texture_swizzle(self) -> [ChannelSwizzle; 4] {
        use ChannelSwizzle::{A, B, G, One, R, Zero};
        match self {
            Self::R8G8B8A8Unorm
            | Self::R8G8B8A8Srgb
            | Self::R10G10B10A2Unorm
            | Self::R32G32B32A32Float
            | Self::R16G16B16A16Float => [R, G, B, A],
            Self::R32Float | Self::R32Uint | Self::R8Unorm => [R, Zero, Zero, One],
            Self::R8G8Unorm => [R, G, Zero, One],
            Self::B8G8R8A8Unorm | Self::B8G8R8A8Srgb => [B, G, R, A],
            Self::X8R8G8B8Unorm | Self::X2R10G10B10Unorm => [B, G, R, One],
        }
    }

    /// `PBE` write swizzle (`cmdbuf.xml` `PBE.Swizzle {R,G,B,A}`, 2-bit channels `0..=3`):
    /// maps logical color channels onto memory lanes.
    pub const fn pbe_swizzle(self) -> [ChannelSwizzle; 4] {
        use ChannelSwizzle::{A, B, G, R};
        match self {
            Self::R8G8B8A8Unorm
            | Self::R8G8B8A8Srgb
            | Self::R10G10B10A2Unorm
            | Self::R32G32B32A32Float
            | Self::R16G16B16A16Float
            | Self::R32Float
            | Self::R32Uint
            | Self::R8Unorm
            | Self::R8G8Unorm => [R, G, B, A],
            Self::B8G8R8A8Unorm
            | Self::B8G8R8A8Srgb
            | Self::X8R8G8B8Unorm
            | Self::X2R10G10B10Unorm => [B, G, R, A],
        }
    }
}

/// IEEE 754 binary16 bits of `v`, rounded to nearest even: overflow saturates to infinity,
/// NaN stays a quiet NaN and values below the smallest subnormal flush to signed zero.
pub fn f16_bits(v: f32) -> u16 {
    let x = v.to_bits();
    let sign = ((x >> 16) & 0x8000) as u16;
    let (exp, man) = (((x >> 23) & 0xff) as i32, x & 0x7f_ffff);
    if exp == 0xff {
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 112;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    let (half, rem, mid) = if e > 0 {
        (((e as u32) << 10) | (man >> 13), man & 0x1fff, 0x1000)
    } else if e >= -10 {
        // Subnormal: the implicit one joins the mantissa, scaled to units of 2^-24.
        let (m, shift) = (man | 0x80_0000, (14 - e) as u32);
        (m >> shift, m & ((1 << shift) - 1), 1 << (shift - 1))
    } else {
        return sign;
    };
    // A carry out of the mantissa steps the exponent, up to infinity.
    sign | (half + u32::from(rem > mid || (rem == mid && half & 1 != 0))) as u16
}

/// Packs one `RGB10A2` pixel (`bits[9:0] = R`, `[19:10] = G`, `[29:20] = B`, `[31:30] = A`).
pub const fn pack_rgb10a2(r10: u16, g10: u16, b10: u16, a2: u8) -> Option<u32> {
    if r10 > 0x3ff || g10 > 0x3ff || b10 > 0x3ff || a2 > 0x3 {
        return None;
    }
    Some((r10 as u32) | ((g10 as u32) << 10) | ((b10 as u32) << 20) | ((a2 as u32) << 30))
}

/// Validated linear scanout framebuffer target (`§4.1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinearSurfaceTarget {
    gpu_va: u64,
    width: u32,
    height: u32,
    stride_bytes: u32,
    format: PixelFormat,
}

impl LinearSurfaceTarget {
    pub fn new(
        gpu_va: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: PixelFormat,
    ) -> Result<Self, DescError> {
        if width == 0 || height == 0 {
            return Err(DescError::ZeroDimension);
        }
        if width > MAX_RT_DIM {
            return Err(DescError::DimensionTooLarge(width));
        }
        if height > MAX_RT_DIM {
            return Err(DescError::DimensionTooLarge(height));
        }
        if (gpu_va & 0x3fff) != 0 {
            return Err(DescError::UnalignedAddress(gpu_va));
        }
        let min_stride = width
            .checked_mul(format.bytes_per_pixel())
            .ok_or(DescError::Overflow)?;
        if stride_bytes < min_stride || (stride_bytes & 0xf) != 0 || stride_bytes >= PBE_MAX_LINEAR_STRIDE_BYTES {
            return Err(DescError::InvalidStride { stride: stride_bytes, min_stride });
        }
        let space_start = VaSpace::classify(gpu_va).ok_or(DescError::InvalidGpuVa(gpu_va))?;
        let extent = u64::from(height - 1)
            .checked_mul(u64::from(stride_bytes))
            .and_then(|r| r.checked_add(u64::from(min_stride)))
            .ok_or(DescError::Overflow)?;
        let last_byte = gpu_va
            .checked_add(extent.saturating_sub(1))
            .ok_or(DescError::Overflow)?;
        let space_end = VaSpace::classify(last_byte).ok_or(DescError::InvalidGpuVa(last_byte))?;
        if space_start != space_end {
            return Err(DescError::InvalidGpuVa(last_byte));
        }
        Ok(Self { gpu_va, width, height, stride_bytes, format })
    }

    pub const fn gpu_va(&self) -> u64 { self.gpu_va }
    pub const fn width(&self) -> u32 { self.width }
    pub const fn height(&self) -> u32 { self.height }
    pub const fn stride_bytes(&self) -> u32 { self.stride_bytes }
    pub const fn format(&self) -> PixelFormat { self.format }
}

/// 24-byte `PBE` (Pixel BackEnd) descriptor (`cmdbuf.xml` `struct PBE`, 192 bits).
///
/// Word layout (little-endian `u64` view):
/// - `w0[3:0]` Dimension, `w0[5:4]` Layout, `w0[12:6]` Channels, `w0[15:13]` Type,
///   `w0[23:16]` 2-bit Swizzles R/G/B/A, `w0[37:24]` `width - 1`, `w0[51:38]` `height - 1`,
///   `w0[53]` rotate 90, `w0[54]` flip vertical, `w0[56]` samples (`0` => 2, `1` => 4),
///   `w0[58]` mipmapped, `w0[59]` compressed, `w0[61:60]` mode.
/// - `w1[35:0]` (`bits[99:64]`): `buffer_va >> 4` (16-byte aligned, `< 1 TiB`),
///   `w1[39:36]` level, `w1[60:40]` `stride_bytes - 4` (when `Linear`) or `w1[43:40]` `levels - 1`
///   + `w1[57:44]` `layers - 1` + `w1[60]` `page_aligned_layers` (when non-linear),
///   `w1[61]` `srgb`, `w1[63]` `extended`.
/// - `w2` (`bits[191:128]`): extended / compression / software-offset word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PbeDescriptor {
    pub buffer_va: u64,
    pub dimension: TextureDimension,
    pub format: PixelFormat,
    pub swizzle: [ChannelSwizzle; 4],
    pub layout: SurfaceLayout,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub level: u8,
    pub levels: u8,
    pub layers: u16,
    pub samples: u8,
    pub srgb: bool,
    pub rotate_90: bool,
    pub flip_vertical: bool,
    pub page_aligned_layers: bool,
    pub extended_word: u64,
    pub extended: bool,
    /// Driver-side byte offset in the backing buffer (`buffer_offset_sw` when unextended).
    pub buffer_offset_sw: u32,
}

impl PbeDescriptor {
    /// Unextended linear 2D `PBE` descriptor for a scanout or render target.
    pub const fn for_linear_target(target: &LinearSurfaceTarget) -> Self {
        Self {
            buffer_va: target.gpu_va,
            dimension: TextureDimension::Dim2d,
            format: target.format,
            swizzle: target.format.pbe_swizzle(),
            layout: SurfaceLayout::Linear,
            width: target.width,
            height: target.height,
            stride_bytes: target.stride_bytes,
            level: 0,
            levels: 1,
            layers: 1,
            samples: 1,
            srgb: target.format.is_srgb(),
            rotate_90: false,
            flip_vertical: false,
            page_aligned_layers: false,
            extended_word: 0,
            extended: false,
            buffer_offset_sw: 0,
        }
    }

    /// Encodes the 24-byte hardware descriptor as `[u32; 6]` little-endian words.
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

    /// Encodes the 24-byte hardware descriptor as three 64-bit little-endian words.
    pub fn encode_u64s(&self) -> Result<[u64; 3], DescError> {
        check_40bit_aligned_va(self.buffer_va, 0xf)?;
        if self.width == 0 || self.height == 0 {
            return Err(DescError::ZeroDimension);
        }
        if self.width > MAX_RT_DIM {
            return Err(DescError::DimensionTooLarge(self.width));
        }
        if self.height > MAX_RT_DIM {
            return Err(DescError::DimensionTooLarge(self.height));
        }
        if self.levels == 0 || self.levels > 16 {
            return Err(if self.levels == 0 { DescError::ZeroLevels } else { DescError::TooManyLevels(self.levels) });
        }
        if self.level > 15 {
            return Err(DescError::FieldOverflow { field: "pbe.level", value: u64::from(self.level) });
        }
        if self.layers == 0 || self.layers > MAX_RT_DIM as u16 {
            return Err(DescError::FieldOverflow { field: "pbe.layers", value: u64::from(self.layers) });
        }
        let sample_bit = match self.samples {
            1 | 2 => 0u64,
            4 => 1u64,
            other => return Err(DescError::InvalidSampleCount(other)),
        };
        for &sw in &self.swizzle {
            if (sw as u8) > 3 {
                return Err(DescError::InvalidChannelSwizzle(sw));
            }
        }
        let bpp = self.format.bytes_per_pixel();
        let min_stride = self.width.checked_mul(bpp).ok_or(DescError::Overflow)?;
        if self.layout == SurfaceLayout::Linear {
            if self.stride_bytes < min_stride || self.stride_bytes < 4 || (self.stride_bytes & 0xf) != 0 {
                return Err(DescError::InvalidStride { stride: self.stride_bytes, min_stride });
            }
            if self.stride_bytes - 4 >= (1 << 21) {
                return Err(DescError::FieldOverflow {
                    field: "pbe.stride",
                    value: u64::from(self.stride_bytes - 4),
                });
            }
        } else if self.stride_bytes < bpp || (self.stride_bytes % bpp) != 0 {
            return Err(DescError::InvalidStride { stride: self.stride_bytes, min_stride: bpp });
        }

        let word0 = u64::from(self.dimension as u8)
            | (u64::from(self.layout as u8) << 4)
            | (u64::from(self.format.channels() as u8) << 6)
            | (u64::from(self.format.texture_type() as u8) << 13)
            | (u64::from(self.swizzle[0] as u8) << 16)
            | (u64::from(self.swizzle[1] as u8) << 18)
            | (u64::from(self.swizzle[2] as u8) << 20)
            | (u64::from(self.swizzle[3] as u8) << 22)
            | (u64::from(self.width - 1) << 24)
            | (u64::from(self.height - 1) << 38)
            | (u64::from(self.rotate_90) << 53)
            | (u64::from(self.flip_vertical) << 54)
            | (sample_bit << 56)
            | (u64::from(self.levels > 1) << 58);

        let mut word1 = (self.buffer_va >> 4) | (u64::from(self.level) << 36);
        if self.layout == SurfaceLayout::Linear {
            let stride_m4 = u64::from(self.stride_bytes - 4);
            word1 |= stride_m4 << 40;
        } else {
            word1 |= u64::from(self.levels - 1) << 40;
            word1 |= u64::from(self.layers - 1) << 44;
            word1 |= u64::from(self.page_aligned_layers) << 60;
        }
        word1 |= u64::from(self.srgb) << 61;
        word1 |= u64::from(self.extended) << 63;

        let word2 = if self.extended {
            self.extended_word
        } else {
            u64::from(self.buffer_offset_sw)
        };
        Ok([word0, word1, word2])
    }
}

/// Configurable `[NEEDS-LIVE-PROBE]` overrides for Milestone G1 `FastBlit` register lists (`§4.1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PbeProbeConfig {
    pub isp_bg_word0: u64,
    pub isp_bg_word1: u64,
    pub viewport_scale_x_bits: u32,
    pub viewport_scale_y_bits: u32,
    pub ctrl_16030: u32,
}

impl Default for PbeProbeConfig {
    fn default() -> Self {
        Self {
            isp_bg_word0: 0,
            isp_bg_word1: 0,
            viewport_scale_x_bits: FAST_BLIT_DEFAULT_SCALE_BITS,
            viewport_scale_y_bits: FAST_BLIT_DEFAULT_SCALE_BITS,
            ctrl_16030: 0,
        }
    }
}

/// Bit-exact `PBE` descriptor words + `FastBlit` `9`-register list builder (`§4.1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PbeClearDescriptor {
    pub word0: u64,
    pub word1: u64,
    pub word2: u64,
    pub isp_bg_word0: u64,
    pub isp_bg_word1: u64,
    pub geom: RenderTargetGeometry,
    pub scale_x_bits: u32,
    pub scale_y_bits: u32,
    pub ctrl_16030: u32,
}

impl PbeClearDescriptor {
    pub fn for_linear_clear(
        target: &LinearSurfaceTarget,
        clear_color_packed: u64,
        tile_dims: TileDims,
        probe: &PbeProbeConfig,
    ) -> Result<Self, DescError> {
        let [word0, word1, word2] = PbeDescriptor::for_linear_target(target).encode_u64s()?;
        let geom = RenderTargetGeometry::compute(0, 0, target.width, target.height, tile_dims)?;
        let isp_bg_word0 = if probe.isp_bg_word0 != 0 { probe.isp_bg_word0 } else { clear_color_packed };
        Ok(Self {
            word0,
            word1,
            word2,
            isp_bg_word0,
            isp_bg_word1: probe.isp_bg_word1,
            geom,
            scale_x_bits: probe.viewport_scale_x_bits,
            scale_y_bits: probe.viewport_scale_y_bits,
            ctrl_16030: probe.ctrl_16030,
        })
    }

    pub fn build_fast_blit_reg_list(&self) -> [RegWrite; 9] {
        [
            RegWrite::new64(FAST_BLIT_REG_IDS[0], self.word0),
            RegWrite::new64(FAST_BLIT_REG_IDS[1], self.word1),
            RegWrite::new64(FAST_BLIT_REG_IDS[2], self.isp_bg_word0),
            RegWrite::new64(FAST_BLIT_REG_IDS[3], self.isp_bg_word1),
            RegWrite::new64(FAST_BLIT_REG_IDS[4], u64::from(self.scale_x_bits)),
            RegWrite::new64(FAST_BLIT_REG_IDS[5], u64::from(self.scale_y_bits)),
            RegWrite::new64(FAST_BLIT_REG_IDS[6], self.geom.reg_10018_tile_shift),
            RegWrite::new64(FAST_BLIT_REG_IDS[7], self.geom.reg_100b0_tile_counts),
            RegWrite::new32(FAST_BLIT_REG_IDS[8], self.ctrl_16030),
        ]
    }
}

/// Depth/stencil tile load op (`ZLS` control, §4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZlsLoadOp {
    Clear,
    Load,
    Ignore,
}

/// Depth/stencil tile store op (`ZLS` control, §4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZlsStoreOp {
    Store,
    Discard,
}

/// Depth/stencil attachment format (`cmdbuf.xml` `enum ZLS Format`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZlsFormat {
    Z32Float,
    Z16,
    S8,
    Z24S8,
}

impl ZlsFormat {
    pub const fn has_depth(self) -> bool {
        !matches!(self, Self::S8)
    }

    pub const fn has_stencil(self) -> bool {
        matches!(self, Self::S8 | Self::Z24S8)
    }

    pub const fn hw_z_format(self) -> u64 {
        match self {
            Self::Z16 => 2,
            Self::Z32Float | Self::S8 | Self::Z24S8 => 0,
        }
    }
}

/// `ZLS` tiling mode (`cmdbuf.xml` `enum ZLS Tiling`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ZlsTiling {
    Gpu = 0,
    Twiddled = 1,
}

/// `ZLS` (Z/stencil load/store) control (`cmdbuf.xml` `struct ZLS Control`, 64-bit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZlsControlDesc {
    pub format: ZlsFormat,
    pub load: ZlsLoadOp,
    pub store: ZlsStoreOp,
    pub z_tiling: ZlsTiling,
    pub s_tiling: ZlsTiling,
    pub z_compress: bool,
    pub s_compress: bool,
}

impl ZlsControlDesc {
    pub const fn memoryless(format: ZlsFormat) -> Self {
        Self {
            format,
            load: ZlsLoadOp::Ignore,
            store: ZlsStoreOp::Discard,
            z_tiling: ZlsTiling::Gpu,
            s_tiling: ZlsTiling::Gpu,
            z_compress: false,
            s_compress: false,
        }
    }

    pub const fn is_memoryless(&self) -> bool {
        !matches!(self.load, ZlsLoadOp::Load) && matches!(self.store, ZlsStoreOp::Discard)
    }

    /// Encodes the 64-bit `ZLS Control` word per `cmdbuf.xml`.
    pub const fn encode_word(&self) -> u64 {
        let z_load = self.format.has_depth() && matches!(self.load, ZlsLoadOp::Load);
        let s_load = self.format.has_stencil() && matches!(self.load, ZlsLoadOp::Load);
        let z_store = self.format.has_depth() && matches!(self.store, ZlsStoreOp::Store);
        let s_store = self.format.has_stencil() && matches!(self.store, ZlsStoreOp::Store);
        ((self.z_tiling as u64) << 1)
            | ((self.z_compress as u64) << 2)
            | ((self.s_tiling as u64) << 3)
            | ((self.s_compress as u64) << 4)
            | ((self.z_tiling as u64) << 5)
            | ((self.z_compress as u64) << 6)
            | ((self.s_tiling as u64) << 7)
            | ((self.s_compress as u64) << 8)
            | ((s_load as u64) << 14)
            | ((z_load as u64) << 15)
            | ((s_store as u64) << 18)
            | ((z_store as u64) << 19)
            | (self.format.hw_z_format() << 25)
    }
}

/// `CR ISP ZLS Pixels` (`cmdbuf.xml`, 32-bit): `(width - 1)` at `[14:0]`, `(height - 1)` at `[29:15]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrIspZlsPixels {
    pub width: u32,
    pub height: u32,
}

impl CrIspZlsPixels {
    pub fn encode_word(self) -> Result<u32, DescError> {
        if self.width == 0 || self.height == 0 {
            return Err(DescError::ZeroDimension);
        }
        if self.width > (1 << 15) {
            return Err(DescError::DimensionTooLarge(self.width));
        }
        if self.height > (1 << 15) {
            return Err(DescError::DimensionTooLarge(self.height));
        }
        Ok((self.width - 1) | ((self.height - 1) << 15))
    }
}

/// `CR PPP Control` (`cmdbuf.xml`, 32-bit): `OpenGL` at `[0]`, `Enable W Clamp` at `[1]`,
/// `Default point size` at `[8]`, `Fixed point format` at `[9]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrPppControl {
    pub opengl: bool,
    pub enable_w_clamp: bool,
    pub default_point_size: bool,
    pub fixed_point_format: bool,
}

impl Default for CrPppControl {
    fn default() -> Self {
        Self {
            opengl: false,
            enable_w_clamp: true,
            default_point_size: false,
            fixed_point_format: true,
        }
    }
}

impl CrPppControl {
    pub const fn encode_word(self) -> u32 {
        (self.opengl as u32)
            | ((self.enable_w_clamp as u32) << 1)
            | ((self.default_point_size as u32) << 8)
            | ((self.fixed_point_format as u32) << 9)
    }
}

/// `ISP` background/EOT program metadata: shader-base-relative `USC` offset and `Counts` word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IspBackgroundDesc {
    usc_offset: u32,
    pub rsrc_spec: ResourceCounts,
}

impl IspBackgroundDesc {
    pub fn new(usc_offset: u32, rsrc_spec: ResourceCounts) -> Result<Self, DescError> {
        if (usc_offset & 0x3f) != 0 {
            return Err(DescError::UnalignedAddress(u64::from(usc_offset)));
        }
        Ok(Self { usc_offset, rsrc_spec })
    }

    pub fn from_va(
        usc_va: u64,
        shader_base_va: u64,
        rsrc_spec: ResourceCounts,
    ) -> Result<Self, DescError> {
        let usc_offset = usc_addr_offset(usc_va, shader_base_va, 63)?;
        Ok(Self { usc_offset, rsrc_spec })
    }

    pub const fn usc_offset(&self) -> u32 {
        self.usc_offset
    }

    /// Tagged `bg.usc` / `eot.usc` value (`usc_offset | 4`, matching Mesa `decode.c` / `hk_queue.c`).
    pub const fn tagged_usc_word(&self) -> u64 {
        (self.usc_offset | 4) as u64
    }
}

pub(crate) fn check_aligned_va(va: u64, align_mask: u64) -> Result<(), DescError> {
    if (va & align_mask) != 0 {
        return Err(DescError::UnalignedAddress(va));
    }
    if VaSpace::classify(va).is_none() {
        return Err(DescError::InvalidGpuVa(va));
    }
    Ok(())
}

pub(crate) fn check_40bit_aligned_va(va: u64, align_mask: u64) -> Result<(), DescError> {
    check_aligned_va(va, align_mask)?;
    if va >= AGX_40BIT_VA_LIMIT {
        return Err(DescError::AddressOutOfAperture(va));
    }
    Ok(())
}

/// `USC` shader code must sit at a 128-byte-aligned GPU VA (`§4.2`).
pub(crate) fn check_usc_va(va: u64) -> Result<(), DescError> {
    check_aligned_va(va, USC_SHADER_ALIGN - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_geometry_math_and_overflow_guards() {
        let g = RenderTargetGeometry::compute(0, 0, 1920, 1080, TileDims::Tile32x32).unwrap();
        assert_eq!((g.tiles_x, g.tiles_y), (60, 34));
        assert_eq!(g.fast_rt_origin_word, 0);
        assert_eq!(g.rtm_dimensions_word, (1079 << 16) | 1919);
        assert_eq!(g.rtm_tile_counts_word, (33 << 12) | 59);
        assert_eq!(g.reg_100b0_tile_counts, (60 << 16) | 34);

        let g16 = RenderTargetGeometry::compute(64, 96, 128, 64, TileDims::Tile16x16).unwrap();
        assert_eq!((g16.x_start_tile, g16.y_start_tile), (2, 3));
        assert_eq!(g16.fast_rt_origin_word, ((2 << 1) << 16) | (3 << 1));
        assert_eq!(g16.reg_10018_tile_shift, 0x11);
        assert_eq!(g16.reg_100b0_tile_counts, (8 << 16) | 4);

        assert!(matches!(
            RenderTargetGeometry::compute(0x20_0000, 0, 1, 1, TileDims::Tile32x32),
            Err(DescError::OriginOverflow { .. })
        ));
        assert!(matches!(
            RenderTargetGeometry::compute(0, 0, 16, 16, TileDims::Custom { x_shift: 16, y_shift: 0 }),
            Err(DescError::InvalidShift { .. })
        ));
        assert_eq!(RenderTargetGeometry::compute(0, 0, 0, 100, TileDims::Tile32x32), Err(DescError::ZeroDimension));
    }

    #[test]
    fn pbe_descriptor_matches_cmdbuf_xml_bit_for_bit() {
        // 1920x1080 linear BGRA8888 at 0x1_0000_4000, stride 7680.
        let fb = LinearSurfaceTarget::new(0x1_0000_4000, 1920, 1080, 1920 * 4, PixelFormat::B8G8R8A8Unorm).unwrap();
        let pbe = PbeDescriptor::for_linear_target(&fb);
        let [w0, w1, w2] = pbe.encode_u64s().unwrap();

        let expected_w0 = 2u64 // Dimension::Dim2d
            | (0u64 << 4) // Layout::Linear
            | (0x28u64 << 6) // ChannelsFormat::R8G8B8A8
            | (0u64 << 13) // TextureType::Unorm
            | (2u64 << 16) // swizzle_r = B (2)
            | (1u64 << 18) // swizzle_g = G (1)
            | (0u64 << 20) // swizzle_b = R (0)
            | (3u64 << 22) // swizzle_a = A (3)
            | (1919u64 << 24) // width - 1
            | (1079u64 << 38); // height - 1
        let expected_w1 = (0x1_0000_4000u64 >> 4)
            | (u64::from(1920u32 * 4 - 4) << 40);
        assert_eq!(w0, expected_w0);
        assert_eq!(w1, expected_w1);
        assert_eq!(w2, 0);

        let words = pbe.encode_words().unwrap();
        assert_eq!(words[0], expected_w0 as u32);
        assert_eq!(words[1], (expected_w0 >> 32) as u32);
        assert_eq!(words[2], expected_w1 as u32);
        assert_eq!(words[3], (expected_w1 >> 32) as u32);
        assert_eq!(words[4], 0);
        assert_eq!(words[5], 0);

        // Twiddled RGBA8888 sRGB with 4 levels, 2 layers, 4 samples.
        let mut tw = pbe;
        tw.format = PixelFormat::R8G8B8A8Srgb;
        tw.swizzle = PixelFormat::R8G8B8A8Srgb.pbe_swizzle();
        tw.layout = SurfaceLayout::Twiddled;
        tw.levels = 4;
        tw.layers = 2;
        tw.samples = 4;
        tw.srgb = true;
        tw.page_aligned_layers = true;
        let [tw0, tw1, _] = tw.encode_u64s().unwrap();
        assert_eq!((tw0 >> 4) & 3, 1); // Twiddled
        assert_eq!((tw0 >> 16) & 0xff, 0b11_10_01_00); // RGBA
        assert_eq!((tw0 >> 56) & 1, 1); // Samples=4
        assert_eq!((tw0 >> 58) & 1, 1); // unk_mipmapped
        assert_eq!((tw1 >> 40) & 0xf, 3); // levels - 1
        assert_eq!((tw1 >> 44) & 0x3fff, 1); // layers - 1
        assert_eq!((tw1 >> 60) & 1, 1); // page_aligned_layers
        assert_eq!((tw1 >> 61) & 1, 1); // srgb

        // 40-bit aperture overflow and invalid 3-bit swizzles are rejected.
        let high_fb = LinearSurfaceTarget::new(0x100_0000_4000, 64, 64, 256, PixelFormat::B8G8R8A8Unorm).unwrap();
        assert_eq!(
            PbeClearDescriptor::for_linear_clear(&high_fb, 0, TileDims::Tile32x32, &PbeProbeConfig::default()),
            Err(DescError::AddressOutOfAperture(0x100_0000_4000))
        );
        let mut bad_sw = pbe;
        bad_sw.swizzle[3] = ChannelSwizzle::One;
        assert_eq!(bad_sw.encode_words(), Err(DescError::InvalidChannelSwizzle(ChannelSwizzle::One)));
    }

    #[test]
    fn zls_control_and_cr_words() {
        let zls = ZlsControlDesc {
            format: ZlsFormat::Z32Float,
            load: ZlsLoadOp::Load,
            store: ZlsStoreOp::Store,
            z_tiling: ZlsTiling::Twiddled,
            s_tiling: ZlsTiling::Gpu,
            z_compress: true,
            s_compress: false,
        };
        assert!(!zls.is_memoryless());
        assert_eq!(
            zls.encode_word(),
            (1 << 1) | (1 << 2) | (1 << 5) | (1 << 6) | (1 << 15) | (1 << 19)
        );
        assert!(ZlsControlDesc::memoryless(ZlsFormat::Z24S8).is_memoryless());
        assert_eq!(ZlsControlDesc::memoryless(ZlsFormat::Z16).encode_word(), 2 << 25);

        assert_eq!(CrIspZlsPixels { width: 1920, height: 1080 }.encode_word(), Ok(1919 | (1079 << 15)));
        assert_eq!(CrPppControl::default().encode_word(), (1 << 1) | (1 << 9));
    }

    #[test]
    fn pack_rgb10a2_checks_fields() {
        assert_eq!(pack_rgb10a2(0x3ff, 0, 0, 0), Some(0x0000_03ff));
        assert_eq!(pack_rgb10a2(0, 0x3ff, 0, 0), Some(0x000f_fc00));
        assert_eq!(pack_rgb10a2(0, 0, 0x3ff, 0), Some(0x3ff0_0000));
        assert_eq!(pack_rgb10a2(0, 0, 0, 0x3), Some(0xc000_0000));
        assert_eq!(pack_rgb10a2(0x400, 0, 0, 0), None);
        assert_eq!(pack_rgb10a2(0, 0, 0, 4), None);
    }

    #[test]
    fn f16_bits_round_to_nearest_even() {
        for (v, bits) in [(0.0f32, 0x0000u16), (-0.0, 0x8000), (1.0, 0x3c00), (-2.0, 0xc000), (0.5, 0x3800),
            (65504.0, 0x7bff), (65520.0, 0x7c00), (f32::INFINITY, 0x7c00), (f32::NEG_INFINITY, 0xfc00),
            (2.0f32.powi(-14), 0x0400), (2.0f32.powi(-24), 0x0001), (2.0f32.powi(-26), 0x0000),
            (1.0 + 2.0f32.powi(-11), 0x3c00), (1.0 + 3.0 * 2.0f32.powi(-11), 0x3c02), (0.1, 0x2e66)] {
            assert_eq!(f16_bits(v), bits, "{v}");
        }
        assert_eq!(f16_bits(f32::NAN) & 0x7e00, 0x7e00);
    }

    #[test]
    fn one_and_two_channel_unorm_formats_are_native() {
        for (format, bpp, channels, swizzle) in [
            (PixelFormat::R8Unorm, 1, ChannelsFormat::R8, [ChannelSwizzle::R, ChannelSwizzle::Zero, ChannelSwizzle::Zero, ChannelSwizzle::One]),
            (PixelFormat::R8G8Unorm, 2, ChannelsFormat::R8G8, [ChannelSwizzle::R, ChannelSwizzle::G, ChannelSwizzle::Zero, ChannelSwizzle::One]),
        ] {
            assert_eq!((format.bytes_per_pixel(), format.channels(), format.texture_type()), (bpp, channels, TextureType::Unorm));
            assert_eq!(format.texture_swizzle(), swizzle);
            assert_eq!(format.pbe_swizzle(), [ChannelSwizzle::R, ChannelSwizzle::G, ChannelSwizzle::B, ChannelSwizzle::A]);
            assert!(!format.is_srgb());
            // A 1000-texel row needs 1000 or 2000 bytes, 16-byte aligned: no RGBA8 widening.
            let stride = (1000 * bpp).next_multiple_of(16);
            assert!(LinearSurfaceTarget::new(0x1_0000_4000, 1000, 8, stride, format).is_ok());
            assert!(LinearSurfaceTarget::new(0x1_0000_4000, 1000, 8, stride - 16, format).is_err());
        }
        assert_eq!((ChannelsFormat::R8 as u8, ChannelsFormat::R8G8 as u8), (0x00, 0x0a));
    }
}
