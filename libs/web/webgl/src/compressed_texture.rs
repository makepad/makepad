//! Compressed WebGL uploads. The GL image retains its compressed internal format.
//! Expanding each block on upload lets every backend sample the same formats.

use std::borrow::Cow;

use makepad_js::{error::JsResult, JsContext, JsValue};
use makepad_web_types::{GpuTexDataLayout, GpuTextureAspect, GpuTextureDesc, GpuTextureDimension,
    GpuTextureFormat, GpuTextureUsage, GpuTextureWriteDst};

use crate::constants as gl;
use crate::state::WebGlContext;
use crate::texture_ops::cube_face_layer;
use crate::{arg, astc, bc6h, etc2, pvrtc, with_active_ctx, with_ctx_mut};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Blocks {
    Dxt1Rgb, Dxt1Rgba, Dxt3, Dxt5, Rgtc1, Rgtc2, Etc1,
    Etc2, Etc2Punchthrough, Etc2Alpha, Eac1 { signed: bool }, Eac2 { signed: bool },
    Bc6h { signed: bool }, Bc7,
    Astc { width: u8, height: u8 },
    Pvrtc { two_bpp: bool, alpha: bool },
}

/// One texel in its storage format, from its first byte.
type Texel = [u8; 8];
/// The texels of the largest block.
type Texels = [Texel; 144];

#[derive(Clone, Copy)]
pub(crate) struct Format {
    pub name: &'static str,
    pub value: u32,
    pub extension: &'static str,
    pub storage: GpuTextureFormat,
    blocks: Blocks,
}

pub(crate) const S3TC: &str = "WEBGL_compressed_texture_s3tc";
pub(crate) const SRGB: &str = "WEBGL_compressed_texture_s3tc_srgb";
pub(crate) const RGTC: &str = "EXT_texture_compression_rgtc";
pub(crate) const ETC1: &str = "WEBGL_compressed_texture_etc1";
pub(crate) const ETC: &str = "WEBGL_compressed_texture_etc";
pub(crate) const BPTC: &str = "EXT_texture_compression_bptc";
pub(crate) const ASTC: &str = "WEBGL_compressed_texture_astc";
pub(crate) const PVRTC: &str = "WEBGL_compressed_texture_pvrtc";

const fn fmt(name: &'static str, value: u32, extension: &'static str, storage: GpuTextureFormat, blocks: Blocks) -> Format {
    Format { name, value, extension, storage, blocks }
}

pub(crate) const FORMATS: &[Format] = {
    use Blocks::*;
    use GpuTextureFormat::*;
    &[
        fmt("COMPRESSED_RGB_ETC1_WEBGL", 0x8D64, ETC1, Rgba8Unorm, Etc1),
        fmt("COMPRESSED_RGB_S3TC_DXT1_EXT", 0x83F0, S3TC, Rgba8Unorm, Dxt1Rgb),
        fmt("COMPRESSED_RGBA_S3TC_DXT1_EXT", gl::COMPRESSED_RGBA_S3TC_DXT1_EXT, S3TC, Rgba8Unorm, Dxt1Rgba),
        fmt("COMPRESSED_RGBA_S3TC_DXT3_EXT", 0x83F2, S3TC, Rgba8Unorm, Dxt3),
        fmt("COMPRESSED_RGBA_S3TC_DXT5_EXT", gl::COMPRESSED_RGBA_S3TC_DXT5_EXT, S3TC, Rgba8Unorm, Dxt5),
        fmt("COMPRESSED_SRGB_S3TC_DXT1_EXT", 0x8C4C, SRGB, Rgba8UnormSrgb, Dxt1Rgb),
        fmt("COMPRESSED_SRGB_ALPHA_S3TC_DXT1_EXT", 0x8C4D, SRGB, Rgba8UnormSrgb, Dxt1Rgba),
        fmt("COMPRESSED_SRGB_ALPHA_S3TC_DXT3_EXT", 0x8C4E, SRGB, Rgba8UnormSrgb, Dxt3),
        fmt("COMPRESSED_SRGB_ALPHA_S3TC_DXT5_EXT", 0x8C4F, SRGB, Rgba8UnormSrgb, Dxt5),
        fmt("COMPRESSED_RED_RGTC1_EXT", 0x8DBB, RGTC, R8Unorm, Rgtc1),
        fmt("COMPRESSED_SIGNED_RED_RGTC1_EXT", 0x8DBC, RGTC, R8Snorm, Rgtc1),
        fmt("COMPRESSED_RED_GREEN_RGTC2_EXT", gl::COMPRESSED_RG_RGTC2_EXT, RGTC, Rg8Unorm, Rgtc2),
        fmt("COMPRESSED_SIGNED_RED_GREEN_RGTC2_EXT", 0x8DBE, RGTC, Rg8Snorm, Rgtc2),
        fmt("COMPRESSED_R11_EAC", 0x9270, ETC, R16Float, Eac1 { signed: false }),
        fmt("COMPRESSED_SIGNED_R11_EAC", 0x9271, ETC, R16Float, Eac1 { signed: true }),
        fmt("COMPRESSED_RG11_EAC", 0x9272, ETC, Rg16Float, Eac2 { signed: false }),
        fmt("COMPRESSED_SIGNED_RG11_EAC", 0x9273, ETC, Rg16Float, Eac2 { signed: true }),
        fmt("COMPRESSED_RGB8_ETC2", 0x9274, ETC, Rgba8Unorm, Etc2),
        fmt("COMPRESSED_SRGB8_ETC2", 0x9275, ETC, Rgba8UnormSrgb, Etc2),
        fmt("COMPRESSED_RGB8_PUNCHTHROUGH_ALPHA1_ETC2", 0x9276, ETC, Rgba8Unorm, Etc2Punchthrough),
        fmt("COMPRESSED_SRGB8_PUNCHTHROUGH_ALPHA1_ETC2", 0x9277, ETC, Rgba8UnormSrgb, Etc2Punchthrough),
        fmt("COMPRESSED_RGBA8_ETC2_EAC", 0x9278, ETC, Rgba8Unorm, Etc2Alpha),
        fmt("COMPRESSED_SRGB8_ALPHA8_ETC2_EAC", 0x9279, ETC, Rgba8UnormSrgb, Etc2Alpha),
        fmt("COMPRESSED_RGBA_BPTC_UNORM_EXT", 0x8E8C, BPTC, Rgba8Unorm, Bc7),
        fmt("COMPRESSED_SRGB_ALPHA_BPTC_UNORM_EXT", 0x8E8D, BPTC, Rgba8UnormSrgb, Bc7),
        fmt("COMPRESSED_RGB_BPTC_SIGNED_FLOAT_EXT", 0x8E8E, BPTC, Rgba16Float, Bc6h { signed: true }),
        fmt("COMPRESSED_RGB_BPTC_UNSIGNED_FLOAT_EXT", 0x8E8F, BPTC, Rgba16Float, Bc6h { signed: false }),
        fmt("COMPRESSED_RGB_PVRTC_4BPPV1_IMG", 0x8C00, PVRTC, Rgba8Unorm, Pvrtc { two_bpp: false, alpha: false }),
        fmt("COMPRESSED_RGB_PVRTC_2BPPV1_IMG", 0x8C01, PVRTC, Rgba8Unorm, Pvrtc { two_bpp: true, alpha: false }),
        fmt("COMPRESSED_RGBA_PVRTC_4BPPV1_IMG", 0x8C02, PVRTC, Rgba8Unorm, Pvrtc { two_bpp: false, alpha: true }),
        fmt("COMPRESSED_RGBA_PVRTC_2BPPV1_IMG", 0x8C03, PVRTC, Rgba8Unorm, Pvrtc { two_bpp: true, alpha: true }),
        fmt("COMPRESSED_RGBA_ASTC_4x4_KHR", 0x93B0, ASTC, Rgba8Unorm, Astc { width: 4, height: 4 }),
        fmt("COMPRESSED_RGBA_ASTC_5x4_KHR", 0x93B1, ASTC, Rgba8Unorm, Astc { width: 5, height: 4 }),
        fmt("COMPRESSED_RGBA_ASTC_5x5_KHR", 0x93B2, ASTC, Rgba8Unorm, Astc { width: 5, height: 5 }),
        fmt("COMPRESSED_RGBA_ASTC_6x5_KHR", 0x93B3, ASTC, Rgba8Unorm, Astc { width: 6, height: 5 }),
        fmt("COMPRESSED_RGBA_ASTC_6x6_KHR", 0x93B4, ASTC, Rgba8Unorm, Astc { width: 6, height: 6 }),
        fmt("COMPRESSED_RGBA_ASTC_8x5_KHR", 0x93B5, ASTC, Rgba8Unorm, Astc { width: 8, height: 5 }),
        fmt("COMPRESSED_RGBA_ASTC_8x6_KHR", 0x93B6, ASTC, Rgba8Unorm, Astc { width: 8, height: 6 }),
        fmt("COMPRESSED_RGBA_ASTC_8x8_KHR", 0x93B7, ASTC, Rgba8Unorm, Astc { width: 8, height: 8 }),
        fmt("COMPRESSED_RGBA_ASTC_10x5_KHR", 0x93B8, ASTC, Rgba8Unorm, Astc { width: 10, height: 5 }),
        fmt("COMPRESSED_RGBA_ASTC_10x6_KHR", 0x93B9, ASTC, Rgba8Unorm, Astc { width: 10, height: 6 }),
        fmt("COMPRESSED_RGBA_ASTC_10x8_KHR", 0x93BA, ASTC, Rgba8Unorm, Astc { width: 10, height: 8 }),
        fmt("COMPRESSED_RGBA_ASTC_10x10_KHR", 0x93BB, ASTC, Rgba8Unorm, Astc { width: 10, height: 10 }),
        fmt("COMPRESSED_RGBA_ASTC_12x10_KHR", 0x93BC, ASTC, Rgba8Unorm, Astc { width: 12, height: 10 }),
        fmt("COMPRESSED_RGBA_ASTC_12x12_KHR", 0x93BD, ASTC, Rgba8Unorm, Astc { width: 12, height: 12 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_4x4_KHR", 0x93D0, ASTC, Rgba8UnormSrgb, Astc { width: 4, height: 4 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_5x4_KHR", 0x93D1, ASTC, Rgba8UnormSrgb, Astc { width: 5, height: 4 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_5x5_KHR", 0x93D2, ASTC, Rgba8UnormSrgb, Astc { width: 5, height: 5 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_6x5_KHR", 0x93D3, ASTC, Rgba8UnormSrgb, Astc { width: 6, height: 5 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_6x6_KHR", 0x93D4, ASTC, Rgba8UnormSrgb, Astc { width: 6, height: 6 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_8x5_KHR", 0x93D5, ASTC, Rgba8UnormSrgb, Astc { width: 8, height: 5 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_8x6_KHR", 0x93D6, ASTC, Rgba8UnormSrgb, Astc { width: 8, height: 6 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_8x8_KHR", 0x93D7, ASTC, Rgba8UnormSrgb, Astc { width: 8, height: 8 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_10x5_KHR", 0x93D8, ASTC, Rgba8UnormSrgb, Astc { width: 10, height: 5 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_10x6_KHR", 0x93D9, ASTC, Rgba8UnormSrgb, Astc { width: 10, height: 6 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_10x8_KHR", 0x93DA, ASTC, Rgba8UnormSrgb, Astc { width: 10, height: 8 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_10x10_KHR", 0x93DB, ASTC, Rgba8UnormSrgb, Astc { width: 10, height: 10 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_12x10_KHR", 0x93DC, ASTC, Rgba8UnormSrgb, Astc { width: 12, height: 10 }),
        fmt("COMPRESSED_SRGB8_ALPHA8_ASTC_12x12_KHR", 0x93DD, ASTC, Rgba8UnormSrgb, Astc { width: 12, height: 12 }),
    ]
};

pub(crate) fn format(value: u32) -> Option<Format> { FORMATS.iter().find(|f| f.value == value).copied() }

#[test]
fn etc1_partial_blocks_keep_row_order_and_opaque_alpha() {
    let f = format(0x8D64).unwrap();
    // Individual mode, two horizontal subblocks. The low selector bit
    // of texel (1, 0) picks the larger of the two positive modifiers.
    let block = [0xf0, 0x0f, 0, 1, 0, 0, 0, 16];
    assert_eq!(f.decode(&block, [5, 3, 1]), Err(gl::INVALID_VALUE));
    let data = f.decode(&[block, [0; 8]].concat(), [5, 3, 1]).unwrap();
    assert_eq!(&data[0..8], &[255, 2, 2, 255, 255, 8, 8, 255]);
    assert_eq!(&data[16..20], &[2, 2, 2, 255]);
    assert_eq!(&data[40..44], &[2, 255, 2, 255]);
}

#[test]
fn blocks_of_every_codec_decode_as_hardware_does() {
    // Format, data, size, and the first bytes of some texels, read back from a GPU.
    type Case = (u32, &'static [u8], [u32; 2], [(usize, &'static [u8]); 3]);
    const CASES: &[Case] = &[
        // The T, H and planar modes, then a transparent texel in a punchthrough block.
        (0x9274, &[0x07, 0x21, 0x3a, 0x2a, 0xc1, 0xa1, 0x01, 0x6b], [4, 4], [(1, &[51, 34, 17, 255]), (2, &[28, 147, 11, 255]), (15, &[51, 170, 34, 255])]),
        (0x9274, &[0x18, 0x05, 0xea, 0xca, 0x7a, 0x7b, 0x82, 0x79], [4, 4], [(1, &[218, 82, 150, 255]), (6, &[218, 82, 150, 255]), (15, &[48, 0, 48, 255])]),
        (0x9274, &[0xd2, 0x8f, 0xfa, 0x7e, 0xee, 0x98, 0xb9, 0x00], [4, 4], [(1, &[187, 70, 202, 255]), (6, &[172, 173, 99, 255]), (15, &[120, 255, 0, 255])]),
        (0x9276, &[0x3f, 0x8a, 0xd5, 0x7d, 0xf0, 0x29, 0xf3, 0x11], [4, 4], [(5, &[0, 0, 0, 0]), (6, &[99, 182, 255, 255]), (15, &[0, 0, 6, 255])]),
        (0x9270, &[0x07, 0x0a, 0xe9, 0x8c, 0x1d, 0xd7, 0x70, 0x99], [4, 4], [(1, &[49, 40]), (6, &[225, 39]), (15, &[1, 39])]),
        (0x9271, &[0xb4, 0x76, 0x88, 0xbf, 0x9f, 0x1e, 0xad, 0x85], [4, 4], [(1, &[2, 170]), (6, &[2, 170]), (15, &[65, 180])]),
        // Two regions, then one signed region of differences.
        (0x8E8F, &[0xa2, 0x5d, 0xf3, 0xb2, 0xa1, 0xb3, 0xfc, 0xd1, 0x7c, 0x78, 0xd7, 0xae, 0xdf, 0x09, 0x1f, 0x43], [4, 4],
            [(1, &[219, 106, 172, 29, 76, 13, 0, 60]), (6, &[105, 106, 101, 29, 27, 13, 0, 60]), (15, &[44, 107, 138, 29, 56, 13, 0, 60])]),
        (0x8E8E, &[0xc7, 0x17, 0x36, 0xb4, 0x00, 0x04, 0xeb, 0x6e, 0xec, 0x86, 0xb0, 0x34, 0x01, 0x53, 0xbd, 0xad], [4, 4],
            [(1, &[153, 37, 143, 102, 12, 36, 0, 60]), (6, &[47, 27, 122, 178, 17, 18, 0, 60]), (15, &[123, 33, 14, 42, 241, 28, 0, 60])]),
        // Two weight planes over two subsets, then three subsets of different modes.
        (0x93B3, &[0x8f, 0xcf, 0xf4, 0xf6, 0x7e, 0x8d, 0x96, 0xf3, 0x66, 0x2c, 0x36, 0xc1, 0x87, 0x81, 0x1c, 0x85], [6, 5],
            [(1, &[187, 187, 187, 233]), (16, &[126, 126, 32, 255]), (29, &[187, 187, 188, 229])]),
        (0x93DD, &[0x8e, 0xd3, 0xe7, 0x5e, 0xc4, 0xdf, 0xff, 0x1c, 0x81, 0x22, 0x4f, 0xa9, 0x2b, 0x1d, 0x4f, 0xf5], [12, 12],
            [(1, &[124, 107, 15, 255]), (70, &[100, 100, 100, 140]), (143, &[101, 87, 12, 255])]),
        // Interpolated modulation across four two-bit blocks.
        (0x8C03, &[0x38, 0x0b, 0x01, 0x92, 0x5d, 0x24, 0xd1, 0x2a, 0x9d, 0x05, 0xda, 0xa1, 0xc1, 0x27, 0xb4, 0x3b,
            0x24, 0x2a, 0x27, 0xd1, 0xfb, 0x43, 0x3c, 0xd7, 0x93, 0x88, 0xfc, 0x46, 0x91, 0x96, 0x9d, 0x7a], [16, 8],
            [(1, &[125, 182, 119, 130]), (38, &[61, 125, 212, 85]), (127, &[106, 180, 130, 172])]),
    ];
    for &(value, data, [w, h], texels) in CASES {
        let f = format(value).unwrap();
        let n = f.storage.bytes_per_pixel().unwrap() as usize;
        let image = f.decode(data, [w, h, 1]).unwrap();
        for (i, texel) in texels { assert_eq!(&image[i*n..][..n], texel, "{} texel {i}", f.name); }
        assert_eq!(f.decode(&data[1..], [w, h, 1]), Err(gl::INVALID_VALUE));
    }
    // An image smaller than two PVRTC blocks wraps around itself and ignores the padding.
    let pvrtc = format(0x8C03).unwrap();
    let small = |padding: u8| pvrtc.decode(&[&CASES[10].1[..8], &[padding; 24]].concat(), [4, 4, 1]).unwrap();
    assert_eq!(small(0), small(0xa5));
    // A zeroed block is reserved in ASTC, opaque in BC1 and BC6H, and transparent in BC7.
    assert_eq!(format(0x93B0).unwrap().zero_texel()[..4], [255, 0, 255, 255]);
    assert_eq!(format(0x83F1).unwrap().zero_texel()[..4], [0, 0, 0, 255]);
    assert_eq!(format(0x8E8F).unwrap().zero_texel(), [0, 0, 0, 0, 0, 0, 0, 0x3c]);
    assert_eq!(format(0x8E8C).unwrap().zero_texel(), [0; 8]);
}

fn channel(block: &[u8; 8], signed: bool) -> [u8; 16] {
    if !signed { return makepad_texcomp::rgtc::decode_bc4(block); }
    let a = i16::from((block[0] as i8).max(-127));
    let b = i16::from((block[1] as i8).max(-127));
    let mut table = [a, b, 0, 0, 0, 0, -127, 127];
    let steps = if a > b { 7 } else { 5 };
    for i in 1..steps { table[i as usize + 1] = ((steps - i) * a + i * b) / steps; }
    let bits = u64::from_le_bytes(*block) >> 16;
    std::array::from_fn(|i| table[((bits >> (i * 3)) & 7) as usize] as u8)
}

fn put<const N: usize>(out: &mut Texels, texels: [[u8; N]; 16]) {
    for (out, texel) in out.iter_mut().zip(texels) { out[..N].copy_from_slice(&texel); }
}

impl Format {
    /// What every texel of a zero-filled block holds. Storage starts out as such blocks.
    pub(crate) fn zero_texel(self) -> Texel {
        let mut out = [[0; 8]; 144];
        // A level of transparent black is all that zero-filled PVRTC blocks describe.
        if let Blocks::Pvrtc { alpha, .. } = self.blocks { out[0][3] = if alpha { 0 } else { 255 }; }
        else { self.decode_block(&[0; 16][..self.block_bytes()], &mut out); }
        out[0]
    }

    /// The texels one block covers.
    fn block_size(self) -> [u32; 2] {
        match self.blocks {
            Blocks::Astc { width, height } => [width.into(), height.into()],
            Blocks::Pvrtc { two_bpp: true, .. } => [8, 4],
            _ => [4, 4],
        }
    }

    fn block_bytes(self) -> usize {
        use Blocks::*;
        match self.blocks { Dxt1Rgb | Dxt1Rgba | Rgtc1 | Etc1 | Etc2 | Etc2Punchthrough | Eac1 { .. } | Pvrtc { .. } => 8, _ => 16 }
    }

    /// Dimensions at the base level, including when inferred from a smaller mip.
    pub(crate) fn valid_dimensions(self, w: u32, h: u32) -> bool {
        match self.extension {
            PVRTC => w == h && w.is_power_of_two(),
            S3TC | SRGB | RGTC | BPTC => w % 4 == 0 && h % 4 == 0,
            _ => true,
        }
    }

    fn decode_block(self, block: &[u8], out: &mut Texels) {
        use Blocks::*;
        let first: &[u8; 8] = block[..8].try_into().unwrap();
        let last: &[u8; 8] = block[block.len()-8..].try_into().unwrap();
        match self.blocks {
            // An overflowing differential endpoint is undefined in ETC1. Keep the
            // result opaque, including for blocks that would select an ETC2 mode.
            Etc1 => put(out, makepad_texcomp::etc::decode_color(first).unwrap_or([[0; 3]; 16]).map(|[r, g, b]| [r, g, b, 255])),
            Etc2 => put(out, etc2::color(first, false)),
            Etc2Punchthrough => put(out, etc2::color(first, true)),
            Etc2Alpha => {
                let (alpha, mut texels) = (makepad_texcomp::etc::decode_alpha(first), etc2::color(last, false));
                for (px, a) in texels.iter_mut().zip(alpha) { px[3] = a; }
                put(out, texels);
            }
            Eac1 { signed } => put(out, etc2::channel(first, signed).map(u16::to_le_bytes)),
            Eac2 { signed } => {
                let (r, g) = (etc2::channel(first, signed), etc2::channel(last, signed));
                put(out, std::array::from_fn::<_, 16, _>(|i| { let ([a, b], [c, d]) = (r[i].to_le_bytes(), g[i].to_le_bytes()); [a, b, c, d] }));
            }
            Bc6h { signed } => put(out, bc6h::decode(block.try_into().unwrap(), signed).map(|[r, g, b]| {
                let mut px = [0; 8];
                for (px, c) in px.chunks_exact_mut(2).zip([r, g, b, 0x3c00]) { px.copy_from_slice(&c.to_le_bytes()); }
                px
            })),
            Bc7 => put(out, makepad_texcomp::bc7::decode_block(block.try_into().unwrap())),
            Astc { width, height } => {
                let mut texels = [[0; 4]; 144];
                astc::decode(block.try_into().unwrap(), width.into(), height.into(), self.storage == GpuTextureFormat::Rgba8UnormSrgb, &mut texels);
                for (out, px) in out.iter_mut().zip(texels) { out[..4].copy_from_slice(&px); }
            }
            Rgtc1 | Rgtc2 => {
                let signed = matches!(self.storage, GpuTextureFormat::R8Snorm | GpuTextureFormat::Rg8Snorm);
                let r = channel(first, signed);
                let g = if self.blocks == Rgtc2 { channel(last, signed) } else { [0; 16] };
                put(out, std::array::from_fn(|i| [r[i], g[i]]));
            }
            Dxt1Rgb | Dxt1Rgba | Dxt3 | Dxt5 => {
                let mut color = *last;
                let a = u16::from_le_bytes([color[0], color[1]]);
                let b = u16::from_le_bytes([color[2], color[3]]);
                // BC2 and BC3 always use the four-colour BC1 palette. Order its endpoints
                // and exchange the paired indices to select that palette in the BC1 decoder.
                if matches!(self.blocks, Dxt3 | Dxt5) && a <= b {
                    color[..2].copy_from_slice(&b.to_le_bytes());
                    color[2..4].copy_from_slice(&a.to_le_bytes());
                    for byte in &mut color[4..] { *byte = if a == b { 0 } else { *byte ^ 0x55 }; }
                }
                let mut colors = makepad_texcomp::bc1::decode_block(&color);
                let alpha = match self.blocks {
                    Dxt1Rgb => Some([255; 16]),
                    Dxt3 => Some(std::array::from_fn(|i| 17 * ((block[i/2] >> (4*(i%2))) & 15))),
                    Dxt5 => Some(channel(first, false)),
                    _ => None,
                };
                if let Some(alpha) = alpha { for (px, a) in colors.iter_mut().zip(alpha) { px[3] = a; } }
                put(out, colors);
            }
            // Its texels depend on the neighbouring blocks, so `decode` takes the whole level.
            Pvrtc { .. } => {}
        }
    }

    fn decode(self, bytes: &[u8], [w,h,d]: [u32;3]) -> Result<Vec<u8>, u32> {
        let channels = self.storage.bytes_per_pixel().unwrap() as usize;
        let [block_w, block_h] = self.block_size().map(|v| v as usize);
        let (w,h,d) = (w as usize, h as usize, d as usize);
        let (bw,bh) = (w.div_ceil(block_w), h.div_ceil(block_h));
        let layer = match self.blocks {
            Blocks::Pvrtc { two_bpp, .. } if w != 0 && h != 0 => pvrtc::encoded_len(w, h, two_bpp),
            _ => bw.checked_mul(bh).and_then(|n| n.checked_mul(self.block_bytes())),
        };
        if layer.and_then(|n| n.checked_mul(d)) != Some(bytes.len()) { return Err(gl::INVALID_VALUE); }
        let len = w.checked_mul(h).and_then(|n| n.checked_mul(d)).and_then(|n| n.checked_mul(channels)).ok_or(gl::OUT_OF_MEMORY)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| gl::OUT_OF_MEMORY)?;
        data.resize(len, 0);
        if len == 0 { return Ok(data); }
        if let Blocks::Pvrtc { two_bpp, alpha } = self.blocks {
            for (bytes, out) in bytes.chunks_exact(bytes.len() / d).zip(data.chunks_exact_mut(len / d)) {
                pvrtc::decode(bytes, w, h, two_bpp, out).ok_or(gl::INVALID_VALUE)?;
            }
            if !alpha { for px in data.chunks_exact_mut(4) { px[3] = 255; } }
            return Ok(data);
        }
        let mut pixels = [[0; 8]; 144];
        for (i, block) in bytes.chunks_exact(self.block_bytes()).enumerate() {
            let (x, y, z) = (block_w*(i % bw), block_h*((i/bw) % bh), i/(bw*bh));
            self.decode_block(block, &mut pixels);
            for row in 0..block_h.min(h-y) {
                for col in 0..block_w.min(w-x) {
                    let off = ((z*h + y+row)*w + x+col)*channels;
                    data[off..off+channels].copy_from_slice(&pixels[row*block_w+col][..channels]);
                }
            }
        }
        Ok(data)
    }
}

pub(crate) fn upload<const VOLUME: bool, const SUB: bool>(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let mut i = 0;
    let mut next = || { let v = arg(args, i); i += 1; v };
    let target = cx.to_uint32(next())?;
    let level = cx.to_int32(next())?;
    let mut internal = if SUB { 0 } else { cx.to_uint32(next())? };
    let mut origin = [0; 3];
    let dims = if VOLUME {3} else {2};
    if SUB { for v in &mut origin[..dims] { *v = cx.to_int32(next())?; } }
    let mut size = [1; 3];
    for v in &mut size[..dims] { *v = cx.to_int32(next())?; }
    let border = if SUB { internal = cx.to_uint32(next())?; 0 } else { cx.to_int32(next())? };
    let source = next();
    let pbo = source.is_number() && args.len() > i && with_ctx_mut(cx, this, |_, ctx| Ok(ctx.is_webgl2))?;
    if !pbo && !source.as_obj().is_some_and(|o| cx.vm.typed_array_info(o).is_some() || cx.vm.data_view_info(o).is_some()) {
        return Err(cx.vm.type_error("compressed texture upload requires an ArrayBufferView"));
    }
    let source = crate::buffers_draw::snapshot_shared(cx, source)?;
    let offset = if pbo { cx.to_number(arg(args, i))? } else { f64::from(cx.to_uint32(arg(args, i))?) };
    let length = if args.len() > i+1 { cx.to_uint32(arg(args, i+1))? as usize } else { 0 };
    with_active_ctx(cx, this, JsValue::UNDEFINED, |vm, ctx| {
        let f = format(internal).filter(|f| ctx.enabled_extensions.contains(f.extension)).ok_or(gl::INVALID_ENUM)?;
        let valid = if VOLUME { matches!(target, gl::TEXTURE_3D | gl::TEXTURE_2D_ARRAY) }
            else { target == gl::TEXTURE_2D || cube_face_layer(target).is_some() };
        if !valid { return Err(gl::INVALID_ENUM); }
        if target == gl::TEXTURE_3D { return Err(gl::INVALID_OPERATION); }
        if level < 0 || border != 0 || size.iter().chain(&origin).any(|&v| v < 0) { return Err(gl::INVALID_VALUE); }
        let level = level as u32;
        let [w,h,d] = size.map(|v| v as u32);
        let [x,y,z] = origin.map(|v| v as u32);
        let max_dim = ctx.limits.max_texture_dim_2d;
        if level >= 32 - max_dim.leading_zeros() || w > max_dim >> level || h > max_dim >> level
            || d > ctx.limits.max_texture_array_layers { return Err(gl::INVALID_VALUE); }
        let id = ctx.bound_texture_for_target(target)?;
        let t = &ctx.textures[&id];
        let face = cube_face_layer(target).unwrap_or(0);
        let bw = w << level;
        let bh = h << level;
        if SUB {
            if f.blocks == Blocks::Etc1 { return Err(gl::INVALID_OPERATION); }
            let [block_w, block_h] = f.block_size();
            let image = t.image(level, face).ok_or(gl::INVALID_OPERATION)?;
            if image.internal != internal { return Err(gl::INVALID_OPERATION); }
            let (lw, lh) = (image.width, image.height);
            if x+w > lw || y+h > lh || z+d > t.depth_or_layers { return Err(gl::INVALID_VALUE); }
            if x%block_w != 0 || y%block_h != 0 || (w%block_w != 0 && x+w != lw) || (h%block_h != 0 && y+h != lh) { return Err(gl::INVALID_OPERATION); }
            // A PVRTC texel depends on its neighbouring blocks, so only a whole level can change.
            if f.extension == PVRTC && (w, h) != (lw, lh) { return Err(gl::INVALID_OPERATION); }
        } else {
            if t.immutable { return Err(gl::INVALID_OPERATION); }
            if cube_face_layer(target).is_some() && w != h { return Err(gl::INVALID_VALUE); }
            if !ctx.is_webgl2 && level > 0 && ((w != 0 && !w.is_power_of_two()) || (h != 0 && !h.is_power_of_two())) { return Err(gl::INVALID_VALUE); }
            if !f.valid_dimensions(bw, bh) { return Err(gl::INVALID_OPERATION); }
        }
        let bytes = if pbo {
            let b = ctx.pixel_unpack_buffer.ok_or(gl::INVALID_OPERATION)?;
            if ctx.tf_buffer_conflict(b) { return Err(gl::INVALID_OPERATION); }
            let b = &ctx.buffers[&b];
            let len = source.as_number().unwrap();
            if len < 0.0 || offset < 0.0 { return Err(gl::INVALID_VALUE); }
            let (offset, len) = (offset as u64, len as u64);
            if offset.checked_add(len).is_none_or(|end| end > b.size) { return Err(gl::INVALID_OPERATION); }
            Cow::Owned(ctx.device.read_buffer(b.gpu_id.ok_or(gl::INVALID_OPERATION)?, offset, len).map_err(|_| gl::INVALID_OPERATION)?)
        } else {
            if ctx.pixel_unpack_buffer.is_some() { return Err(gl::INVALID_OPERATION); }
            Cow::Borrowed(crate::buffers_draw::slice_array_buffer_source(vm, source, offset as usize, length)?)
        };
        let pixels = f.decode(&bytes, [w,h,d])?;
        if w == 0 || h == 0 || d == 0 { return Ok(JsValue::UNDEFINED); }
        let store = |ctx: &mut WebGlContext| {
            let (gpu, mip, layer) = if SUB {
                let image = ctx.textures[&id].image(level, if VOLUME { z } else { face }).ok_or(gl::INVALID_OPERATION)?;
                ctx.flush_if_pass_uses_texture(Some(image.id));
                (image.id, image.mip, image.layer)
            } else if !VOLUME {
                let usage = crate::texture_ops::texture_usage_for(ctx, f.storage);
                let t = ctx.textures.get_mut(&id).unwrap();
                let (image, _) = t.define_image(ctx.device.as_mut(), level, face, w, h, f.storage, internal, usage).map_err(|_| gl::OUT_OF_MEMORY)?;
                (image.id, image.mip, image.layer)
            } else {
                let t = &ctx.textures[&id];
                let old = t.gpu_id;
                let fits = old.is_some() && t.gl_internal_format == internal && (t.width >> level).max(1) == w
                    && (t.height >> level).max(1) == h && t.depth_or_layers == d && level < t.mip_levels;
                let t = ctx.textures.get_mut(&id).unwrap();
                if !fits {
                    let mips = 32 - bw.max(bh).leading_zeros();
                    let gpu = ctx.device.create_texture(GpuTextureDesc {
                        width: bw, height: bh, depth_or_array_layers: d, mip_level_count: mips, sample_count: 1,
                        dimension: GpuTextureDimension::D2, format: f.storage, usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
                        is_cubemap: false, is_array: true, label: None,
                    }).map_err(|_| gl::OUT_OF_MEMORY)?;
                    t.forget_images();
                    t.set_storage(gpu, f.storage, internal, [bw, bh, d], mips);
                    t.uninit_ds.clear();
                }
                t.define(level, 0);
                (t.gpu_id.ok_or(gl::INVALID_OPERATION)?, level, 0)
            };
            let dst = GpuTextureWriteDst { texture: gpu, mip_level: mip, origin: [x,y,layer], aspect: GpuTextureAspect::All };
            ctx.device.write_texture(dst, &pixels, GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(w*f.storage.bytes_per_pixel().unwrap()), rows_per_image: Some(h), width: w, height: h,
                depth_or_array_layers: d, flip_y: false, premultiply_alpha: false,
            }).map_err(|_| gl::INVALID_OPERATION)
        };
        if SUB { store(ctx)?; } else { ctx.redefine_images(id, store)?; }
        Ok(JsValue::UNDEFINED)
    })
}
