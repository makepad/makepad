//! Texture headers and samplers: the two 32-byte descriptors a sampled texture is found by.
//!
//! A stage program samples through a handle: a texture header's index in the header pool in
//! bits 19:0 and a sampler's index in the sampler pool from bit 20 (`handle`). `Push3d::set_pools`
//! tells the engine where the pools are. This module packs and unpacks one entry of each.
//!
//! The Blackwell classes read version 2 block-linear and pitch headers. The
//! fields, by bit of the 256-bit entry (bit `n` is bit `n % 32` of word `n / 32`):
//!
//! ```text
//! 31:5    address bits 31:5            56:32   address bits 56:32
//! 80:64   pitch bits 21:5 (linear)    69:67   log2 GOBs high per block (block-linear)
//! 91      depth texture                95:92   last mip level
//! 98:96   x source   101:99 y   104:102 z   107:105 w
//! 111:108 data type  118:112 components    119 pack components     127:124 header version
//! 144:128 width - 1  145 normalized coordinates  149 sRGB          153:150 texture type
//! 156     border source                176:160 height - 1
//! 227:224 view's first mip level       231:228 its last            235:232 sample count
//! ```
//!
//! A sampler (eight words): word 0 holds the address modes of u, v and p in bits 2:0, 5:3 and
//! 8:6, the depth comparison in bit 9 and its function in 12:10; word 1 the magnification
//! filter in bits 2:0, the minification filter in 5:4 and the mip filter in 7:6; word 2 the
//! level clamps (unsigned 4.8 fixed point) in bits 11:0 and 23:12; words 4..=7 the border
//! colour, R, G, B, A as f32.
//!
//! The border source says where a coordinate past the edge reads: 1 the sampler's border
//! colour, 0 the texture itself, whose outer ring of stored texels is then its border. With 0
//! the silicon reads stored texel (1, 1) for (0, 0), and every other texel one right and one
//! down with it, so every header here sets 1.
//!
//! Each 2D image has one level sampled with normalized coordinates. In block-linear
//! layout the row pitch follows from width and texel size, as it does for the renderer.

use crate::surface::{blocklinear_pitch, gob_height_log2, Surface3d, SurfaceFormat, SurfaceLayout, DEPTH_GOB_HEIGHT_LOG2, GOB_BYTES, MAX_GOB_HEIGHT_LOG2};
use crate::{GpuPtr, NvError};

/// Bytes of a pool entry, header or sampler.
pub const TIC_BYTES: usize = 32;
pub const TSC_BYTES: usize = 32;
/// A handle's header index is 20 bits, its sampler index 12.
pub const TIC_MAX_ENTRIES: u32 = 1 << 20;
pub const TSC_MAX_ENTRIES: u32 = 1 << 12;
/// A texture's sides are 17-bit fields of the side less one.
pub const TIC_MAX_SIDE: u32 = 1 << 17;
/// Rows start on a multiple of this, and so does the texture.
pub const TIC_PITCH_ALIGN: u32 = 32;

const HEADER_VERSION_PITCH_V2: u32 = 2;
const HEADER_VERSION_BLOCKLINEAR_V2: u32 = 3;
const DATA_TYPE_UNORM: u32 = 0;
const DATA_TYPE_FLOAT: u32 = 2;
const COMPONENTS_A8B8G8R8: u32 = 8;
const COMPONENTS_R16_G16_B16_A16: u32 = 3;
const COMPONENTS_R32_G32_B32_A32: u32 = 1;
const COMPONENTS_R32: u32 = 15;
const TEXTURE_TYPE_TWO_D: u32 = 1;
const TEXTURE_TYPE_TWO_D_NO_MIPMAP: u32 = 7;
/// Word 4: the border is the sampler's colour, not the texture's outer texels.
const BORDER_SOURCE_SAMPLER: u32 = 1 << 28;

/// The word a program hands to a sample: header `tic`, sampler `tsc`.
pub const fn handle(tic: u32, tsc: u32) -> u32 {
    (tic & (TIC_MAX_ENTRIES - 1)) | (tsc & (TSC_MAX_ENTRIES - 1)) << 20
}

/// Where a sampled component comes from (the header's source codes).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicSource {
    Zero = 0,
    R = 2,
    G = 3,
    B = 4,
    A = 5,
    One = 7,
}

impl TicSource {
    fn from_bits(v: u32) -> Option<TicSource> {
        Some(match v {
            0 => TicSource::Zero,
            2 => TicSource::R,
            3 => TicSource::G,
            4 => TicSource::B,
            5 => TicSource::A,
            7 => TicSource::One,
            _ => return None,
        })
    }
}

/// Storage components before the component-source swizzle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicFormat {
    Rgba8,
    Rgba16F,
    Rgba32F,
    Depth32F,
}

impl From<SurfaceFormat> for TicFormat {
    fn from(format: SurfaceFormat) -> Self {
        match format {
            SurfaceFormat::Bgra8 | SurfaceFormat::Rgba8 => Self::Rgba8,
            SurfaceFormat::Rgba16F => Self::Rgba16F,
            SurfaceFormat::Rgba32F => Self::Rgba32F,
            SurfaceFormat::Depth32F => Self::Depth32F,
        }
    }
}

impl TicFormat {
    pub const fn bytes_per_texel(self) -> u32 {
        match self {
            Self::Rgba8 | Self::Depth32F => 4,
            Self::Rgba16F => 8,
            Self::Rgba32F => 16,
        }
    }

    fn fields(self) -> (u32, u32, bool) {
        match self {
            Self::Rgba8 => (DATA_TYPE_UNORM, COMPONENTS_A8B8G8R8, false),
            Self::Rgba16F => (DATA_TYPE_FLOAT, COMPONENTS_R16_G16_B16_A16, false),
            Self::Rgba32F => (DATA_TYPE_FLOAT, COMPONENTS_R32_G32_B32_A32, false),
            Self::Depth32F => (DATA_TYPE_FLOAT, COMPONENTS_R32, true),
        }
    }
}

/// A one-level 2D texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tic {
    pub ptr: GpuPtr,
    pub format: TicFormat,
    pub layout: SurfaceLayout,
    /// Row stride in bytes, in whole GOBs for block-linear images.
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
    /// What the sample's x, y, z and w read.
    pub swizzle: [TicSource; 4],
    pub srgb: bool,
}

fn bad(why: &'static str) -> NvError {
    NvError::InvalidArg(why)
}

impl Tic {
    /// R, G, B, A as stored.
    pub const RGBA: [TicSource; 4] = [TicSource::R, TicSource::G, TicSource::B, TicSource::A];

    pub const BGRA: [TicSource; 4] = [TicSource::B, TicSource::G, TicSource::R, TicSource::A];

    pub fn from_surface(s: &Surface3d) -> Self {
        let swizzle = if s.format == SurfaceFormat::Bgra8 { Self::BGRA } else { Self::RGBA };
        Self { ptr: s.ptr, width: s.w, height: s.h, pitch: s.pitch, format: s.format.into(), layout: s.layout, swizzle, srgb: false }
    }

    pub fn rgba8(ptr: GpuPtr, pitch: u32, width: u32, height: u32) -> Tic {
        Self::pitch(ptr, pitch, width, height, TicFormat::Rgba8)
    }

    pub fn pitch(ptr: GpuPtr, pitch: u32, width: u32, height: u32, format: TicFormat) -> Tic {
        Tic { ptr, pitch, width, height, format, layout: SurfaceLayout::Pitch, swizzle: Tic::RGBA, srgb: false }
    }

    pub fn blocklinear(ptr: GpuPtr, width: u32, height: u32, format: TicFormat) -> Tic {
        let log2 = if format == TicFormat::Depth32F { DEPTH_GOB_HEIGHT_LOG2 } else { gob_height_log2(height) };
        let layout = SurfaceLayout::BlockLinear { gob_height_log2: log2 };
        let pitch = blocklinear_pitch(width.min(TIC_MAX_SIDE), format.bytes_per_texel());
        Tic { ptr, pitch, width, height, format, layout, swizzle: Tic::RGBA, srgb: false }
    }

    pub const fn byte_len(&self) -> u64 {
        self.layout.byte_len(self.pitch, self.height)
    }

    pub const fn texel_offset(&self, x: u32, y: u32) -> u64 {
        self.layout.texel_offset(x, y, self.pitch, self.format.bytes_per_texel())
    }

    /// The pool entry. Refuses what its fields cannot hold.
    pub fn encode(&self) -> Result<[u32; 8], NvError> {
        if self.width == 0 || self.height == 0 || self.width > TIC_MAX_SIDE || self.height > TIC_MAX_SIDE {
            return Err(bad("a texture with a side of 0 or past 17 bits"));
        }
        let bpp = self.format.bytes_per_texel();
        let (version, storage) = match self.layout {
            SurfaceLayout::Pitch => {
                if self.pitch % TIC_PITCH_ALIGN != 0 || self.pitch >> 22 != 0 || self.pitch < bpp * self.width {
                    return Err(bad("a texture row pitch not a multiple of 32, past 22 bits or shorter than its row"));
                }
                (HEADER_VERSION_PITCH_V2, self.pitch >> 5)
            }
            SurfaceLayout::BlockLinear { gob_height_log2 } => {
                if self.ptr.0 % GOB_BYTES != 0 || gob_height_log2 > MAX_GOB_HEIGHT_LOG2 || self.pitch != blocklinear_pitch(self.width, bpp) {
                    return Err(bad("invalid block-linear texture address, block height or row stride"));
                }
                (HEADER_VERSION_BLOCKLINEAR_V2, u32::from(gob_height_log2) << 3)
            }
        };
        if self.ptr.0 % u64::from(TIC_PITCH_ALIGN) != 0 || self.ptr.0 >> 57 != 0 {
            return Err(bad("a texture address not a multiple of 32 or past 57 bits"));
        }
        let (data, components, depth) = self.format.fields();
        let [x, y, z, w] = self.swizzle.map(|s| s as u32);
        Ok([
            self.ptr.0 as u32,
            (self.ptr.0 >> 32) as u32,
            storage | u32::from(depth) << 27,
            x | y << 3 | z << 6 | w << 9 | data << 12 | components << 16 | version << 28,
            (self.width - 1) | 1 << 17 | u32::from(self.srgb) << 21 | TEXTURE_TYPE_TWO_D_NO_MIPMAP << 22 | BORDER_SOURCE_SAMPLER,
            self.height - 1,
            0,
            0,
        ])
    }

    /// The texture a pool entry describes; an entry of anything else is refused by name.
    pub fn decode(e: &[u32; 8]) -> Result<Tic, &'static str> {
        if e[0] & 0x1F != 0 || e[1] >> 25 != 0 || e[2] >> 20 & 0x7F != 0 || e[3] >> 24 & 0xF != 0 || e[5] >> 17 != 0 {
            return Err("a texture header with reserved bits set");
        }
        if e[2] >> 28 != 0 || e[7] & 0xFFF != 0 {
            return Err("a mipmapped or multisampled texture");
        }
        let fields = (e[3] >> 12 & 0xF, e[3] >> 16 & 0x7F, e[2] >> 27 & 1 != 0);
        let format = [TicFormat::Rgba8, TicFormat::Rgba16F, TicFormat::Rgba32F, TicFormat::Depth32F]
            .into_iter().find(|f| f.fields() == fields).ok_or("unsupported texture format")?;
        let width = (e[4] & 0x1_FFFF) + 1;
        let (layout, pitch) = match e[3] >> 28 {
            HEADER_VERSION_PITCH_V2 => (SurfaceLayout::Pitch, (e[2] & 0x1_FFFF) << 5),
            HEADER_VERSION_BLOCKLINEAR_V2 => {
                let gob_height_log2 = (e[2] >> 3 & 7) as u8;
                if u64::from(e[0]) % GOB_BYTES != 0 || gob_height_log2 > MAX_GOB_HEIGHT_LOG2 || e[2] & 0x1_FFC7 != 0 {
                    return Err("invalid block-linear texture address or block dimensions");
                }
                (SurfaceLayout::BlockLinear { gob_height_log2 }, blocklinear_pitch(width, format.bytes_per_texel()))
            }
            _ => return Err("unsupported texture header version"),
        };
        let texture_type = e[4] >> 22 & 0xF;
        if texture_type != TEXTURE_TYPE_TWO_D && texture_type != TEXTURE_TYPE_TWO_D_NO_MIPMAP {
            return Err("a texture that is not 2D");
        }
        if e[4] >> 17 & 1 == 0 {
            return Err("a texture sampled with unnormalized coordinates");
        }
        if e[4] & BORDER_SOURCE_SAMPLER == 0 {
            return Err("a texture whose outer texels are its border: every texel reads one off on each axis");
        }
        let source = |at: u32| TicSource::from_bits(e[3] >> at & 7).ok_or("a texture component source this device does not model");
        let tic = Tic {
            ptr: GpuPtr(u64::from(e[1] & 0x1FF_FFFF) << 32 | u64::from(e[0])),
            layout, format, pitch, width,
            height: (e[5] & 0x1_FFFF) + 1,
            swizzle: [source(0)?, source(3)?, source(6)?, source(9)?],
            srgb: e[4] >> 21 & 1 != 0,
        };
        if tic.pitch < tic.format.bytes_per_texel() * tic.width {
            return Err("a texture row pitch shorter than its row");
        }
        Ok(tic)
    }
}

/// What a coordinate outside 0..1 reads (the sampler's address codes).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TscAddress {
    Wrap = 0,
    Mirror = 1,
    ClampToEdge = 2,
    /// The sampler's border colour.
    Border = 3,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TscFilter {
    Point = 1,
    Linear = 2,
}

/// A sampler of a one-level texture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tsc {
    pub address: [TscAddress; 2],
    pub mag: TscFilter,
    pub min: TscFilter,
    pub border: [f32; 4],
}

const MIP_FILTER_NONE: u32 = 1;
/// The level clamp's largest value: no clamp.
const LOD_CLAMP_MAX: u32 = 0xFFF;

impl Tsc {
    /// One filter for both directions, one address mode for both axes, a transparent border.
    pub fn new(filter: TscFilter, address: TscAddress) -> Tsc {
        Tsc { address: [address; 2], mag: filter, min: filter, border: [0.0; 4] }
    }

    pub fn encode(&self) -> [u32; 8] {
        let [u, v] = self.address.map(|a| a as u32);
        let [r, g, b, a] = self.border.map(f32::to_bits);
        [
            // The third axis clamps: a 2D sample never leaves it.
            u | v << 3 | (TscAddress::ClampToEdge as u32) << 6,
            self.mag as u32 | (self.min as u32) << 4 | MIP_FILTER_NONE << 6,
            LOD_CLAMP_MAX << 12,
            0,
            r,
            g,
            b,
            a,
        ]
    }

    /// The sampler a pool entry describes; one this device does not model is refused by name.
    pub fn decode(e: &[u32; 8]) -> Result<Tsc, &'static str> {
        let address = |at: u32| match e[0] >> at & 7 {
            0 => Ok(TscAddress::Wrap),
            1 => Ok(TscAddress::Mirror),
            2 => Ok(TscAddress::ClampToEdge),
            3 => Ok(TscAddress::Border),
            _ => Err("a sampler address mode this device does not model"),
        };
        let filter = |v: u32| match v {
            1 => Ok(TscFilter::Point),
            2 => Ok(TscFilter::Linear),
            _ => Err("a sampler filter this device does not model"),
        };
        if e[0] >> 9 & 1 != 0 {
            return Err("a sampler with a depth comparison: no depth texture is modelled");
        }
        if e[0] >> 13 != 0 || e[1] >> 8 != 0 || e[1] & 0x8 != 0 {
            return Err("a sampler with sRGB, anisotropy, a level bias or reserved bits set");
        }
        Ok(Tsc { address: [address(0)?, address(3)?], mag: filter(e[1] & 7)?, min: filter(e[1] >> 4 & 3)?, border: [e[4], e[5], e[6], e[7]].map(f32::from_bits) })
    }
}

/// An entry as the bytes of its pool slot.
pub fn entry_bytes(e: &[u32; 8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (k, w) in e.iter().enumerate() {
        out[4 * k..4 * k + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

pub fn entry_words(b: &[u8; 32]) -> [u32; 8] {
    core::array::from_fn(|k| u32::from_le_bytes(b[4 * k..4 * k + 4].try_into().unwrap()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets bits `hi:lo` of a 256-bit entry, by the bit numbers the class header gives.
    fn field(e: &mut [u32; 8], hi: u32, lo: u32, v: u32) {
        for bit in lo..=hi {
            if v >> (bit - lo) & 1 != 0 {
                e[(bit / 32) as usize] |= 1 << (bit % 32);
            }
        }
    }

    #[test]
    fn blocklinear_tic_v2_describes_the_renderers_texels() {
        let ptr = GpuPtr(0x1_2345_6000);
        for (format, surface, word2, word3) in [
            (TicFormat::Rgba8, SurfaceFormat::Rgba8, 32, 0x3008_0b1a),
            (TicFormat::Rgba16F, SurfaceFormat::Rgba16F, 32, 0x3003_2b1a),
            (TicFormat::Rgba32F, SurfaceFormat::Rgba32F, 32, 0x3001_2b1a),
            (TicFormat::Depth32F, SurfaceFormat::Depth32F, 0x0800_0008, 0x300f_2b1a),
        ] {
            let t = Tic::blocklinear(ptr, 101, 193, format);
            let s = if surface.is_depth() {
                Surface3d::depth(ptr, 101, 193, DEPTH_GOB_HEIGHT_LOG2).unwrap()
            } else {
                Surface3d::color_blocklinear(ptr, 101, 193, surface).unwrap()
            };
            assert_eq!(Tic::from_surface(&s), t);
            let words = t.encode().unwrap();
            assert_eq!(words, [0x2345_6000, 1, word2, word3, 0x11c2_0064, 192, 0, 0]);
            assert_eq!(Tic::decode(&words), Ok(t));
            assert_eq!((t.pitch, t.byte_len(), t.texel_offset(100, 192)), (s.pitch, s.byte_len(), s.texel_offset(100, 192)));
            assert!(Tic { pitch: t.pitch + 64, ..t }.encode().is_err());
        }
        let t = Tic { swizzle: Tic::BGRA, ..Tic::blocklinear(ptr, 17, 15, TicFormat::Rgba8) };
        let words = t.encode().unwrap();
        assert_eq!((words[2], words[3], t.pitch), (8, 0x3008_0a9c, 128));
        assert_eq!(Tic::decode(&words), Ok(t));
        for (word, bits) in [(0, 32), (2, 1), (2, 1 << 6), (2, 6 << 3)] {
            let mut bad = words;
            bad[word] |= bits;
            assert!(Tic::decode(&bad).is_err());
        }
    }

    #[test]
    fn tic_tsc_golden_words_and_decode_refusals() {
        // The header, field by field at the class header's bit numbers.
        let tic = Tic { swizzle: [TicSource::B, TicSource::G, TicSource::R, TicSource::One], srgb: true, ..Tic::rgba8(GpuPtr(0x1_2345_6780), 512, 100, 40) };
        let mut want = [0u32; 8];
        field(&mut want, 31, 5, 0x2345_6780 >> 5);
        field(&mut want, 56, 32, 1);
        field(&mut want, 80, 64, 512 >> 5);
        field(&mut want, 98, 96, 4);
        field(&mut want, 101, 99, 3);
        field(&mut want, 104, 102, 2);
        field(&mut want, 107, 105, 7);
        field(&mut want, 111, 108, 0);
        field(&mut want, 118, 112, 8);
        field(&mut want, 127, 124, 2);
        field(&mut want, 144, 128, 99);
        field(&mut want, 145, 145, 1);
        field(&mut want, 149, 149, 1);
        field(&mut want, 153, 150, 7);
        field(&mut want, 156, 156, 1);
        field(&mut want, 176, 160, 39);
        let got = tic.encode().unwrap();
        assert_eq!(got, want, "the header's words");
        assert_eq!(got, [0x2345_6780, 1, 16, 0x2008_0e9c, 0x11e2_0063, 39, 0, 0]);
        assert_eq!(Tic::decode(&got), Ok(tic), "a header decodes to what was encoded");
        assert_eq!(entry_words(&entry_bytes(&got)), got);
        let plain = Tic::rgba8(GpuPtr(0x4000), 64, 16, 16);
        assert_eq!(Tic::decode(&plain.encode().unwrap()), Ok(plain));

        // What the fields cannot hold is refused before it is written.
        for (what, t) in [
            ("no width", Tic { width: 0, ..plain }),
            ("a side past 17 bits", Tic { height: TIC_MAX_SIDE + 1, pitch: 64, ..plain }),
            ("a pitch off the 32-byte grid", Tic { pitch: 100, ..plain }),
            ("a pitch shorter than the row", Tic { pitch: 32, ..plain }),
            ("an address off the 32-byte grid", Tic { ptr: GpuPtr(0x4010), ..plain }),
        ] {
            assert!(t.encode().is_err(), "{what} was encoded");
        }
        // What the mock does not model is refused when read: each case sets bits of one field.
        let base = plain.encode().unwrap();
        let cases: [(&str, u32, u32, u32); 9] = [
            ("unknown header version", 127, 124, 4),
            ("a depth texture", 91, 91, 1),
            ("a second mip level", 95, 92, 1),
            ("signed-normalized data", 111, 108, 1),
            ("another component layout", 118, 112, 1),
            ("a texture type that is not 2D", 153, 150, 8),
            ("a view from mip level 1", 227, 224, 1),
            ("four samples", 235, 232, 2),
            ("a reserved bit", 120, 120, 1),
        ];
        for (what, hi, lo, v) in cases {
            let mut e = base;
            field(&mut e, hi, lo, v);
            assert!(Tic::decode(&e).is_err(), "{what} decoded");
        }
        let mut e = base;
        e[4] &= !(1 << 17);
        assert!(Tic::decode(&e).is_err(), "unnormalized coordinates decoded");
        let mut e = base;
        e[4] &= !(1 << 28);
        assert!(Tic::decode(&e).is_err(), "a texture that is its own border decoded");

        // The sampler.
        let tsc = Tsc { address: [TscAddress::Wrap, TscAddress::Border], mag: TscFilter::Linear, min: TscFilter::Point, border: [0.25, 0.5, 0.75, 1.0] };
        let got = tsc.encode();
        // u wrap (0), v border (3 << 3), p clamp (2 << 6); mag linear (2), min point (1 << 4),
        // no mip filter (1 << 6); the largest level clamp in bits 23:12.
        assert_eq!(got, [0x98, 0x52, 0x00FF_F000, 0, 0.25f32.to_bits(), 0.5f32.to_bits(), 0.75f32.to_bits(), 1f32.to_bits()]);
        assert_eq!(Tsc::decode(&got), Ok(tsc));
        let nearest = Tsc::new(TscFilter::Point, TscAddress::ClampToEdge);
        assert_eq!(nearest.encode()[..2], [0x92, 0x51]);
        assert_eq!(Tsc::decode(&nearest.encode()), Ok(nearest));
        for (what, word, bits) in [("a depth comparison", 0, 1 << 9), ("address mode 4", 0, 4), ("filter 3", 1, 1), ("sRGB", 0, 1 << 13), ("a level bias", 1, 1 << 12)] {
            let mut e = nearest.encode();
            e[word] ^= bits;
            assert!(Tsc::decode(&e).is_err(), "{what} decoded");
        }

        // A handle: the header's index below, the sampler's from bit 20.
        assert_eq!(handle(5, 3), 0x0030_0005);
        assert_eq!(handle(TIC_MAX_ENTRIES - 1, TSC_MAX_ENTRIES - 1), u32::MAX);
    }
}
