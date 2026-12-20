//! V3D 7.1 little-endian records, docs/hw-specs/rpi5-v3d-71-gpu.md §§5.1–5.4.
//! Field widths and address alignment are checked before any record is returned.

use crate::enums::*;
use crate::{Error, Result, V3dStepping};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(32))]
pub struct GlShaderStateRecord(pub [u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct GlShaderStateAttributeRecord(pub [u8; 16]);

/// Place each 24-byte record at a 16-byte aligned GPU address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct TextureShaderState(pub [u8; 24]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(8))]
pub struct SamplerState(pub [u8; 24]);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShaderFlags {
    pub point_size: bool,
    pub clipping: bool,
    pub cs_vertex_id: bool,
    pub cs_instance_id: bool,
    pub cs_base_instance: bool,
    pub cs_base_vertex: bool,
    pub cs_draw_index: bool,
    pub vs_vertex_id: bool,
    pub vs_instance_id: bool,
    pub vs_base_instance: bool,
    pub vs_base_vertex: bool,
    pub vs_draw_index: bool,
    pub fs_writes_z: bool,
    pub disable_early_z: bool,
    pub pixel_center_w: bool,
    pub sample_rate_shading: bool,
    pub reads_primitive_id: bool,
    pub primitive_id_varying: bool,
    pub disable_scoreboard: bool,
    pub wait_first_switch: bool,
    pub disable_implicit_varyings: bool,
    pub no_prim_pack: bool,
    pub never_defer_depth: bool,
}

const fn bit(value: bool, index: u32) -> u32 {
    (value as u32) << index
}

impl ShaderFlags {
    fn encode(self, stepping: V3dStepping) -> Result<u32> {
        let cs = bit(self.point_size, 0)
            | bit(self.clipping, 1)
            | bit(self.cs_vertex_id, 2)
            | bit(self.cs_instance_id, 3)
            | bit(self.cs_base_instance, 4);
        let vs = bit(self.vs_vertex_id, 0)
            | bit(self.vs_instance_id, 1)
            | bit(self.vs_base_instance, 2);
        let depth = bit(self.fs_writes_z, 0) | bit(self.disable_early_z, 1);
        let pipeline = bit(self.pixel_center_w, 0)
            | bit(self.sample_rate_shading, 1)
            | bit(self.reads_primitive_id, 2)
            | bit(self.primitive_id_varying, 3)
            | bit(self.disable_scoreboard, 4)
            | bit(self.wait_first_switch, 5)
            | bit(self.disable_implicit_varyings, 6)
            | bit(self.no_prim_pack, 7)
            | bit(self.never_defer_depth, 8);
        let draw = bit(self.cs_base_vertex, 5)
            | bit(self.cs_draw_index, 6)
            | bit(self.vs_base_vertex, 10)
            | bit(self.vs_draw_index, 11);
        // D0 inserts two flags per vertex stage and leaves only bit 14 reserved.
        match stepping {
            V3dStepping::C0C1 if draw != 0 => Err(Error::InvalidField),
            V3dStepping::C0C1 => Ok(cs | (vs << 5) | (depth << 8) | (pipeline << 12)),
            V3dStepping::D0 => Ok(cs | draw | (vs << 7) | (depth << 12) | (pipeline << 15)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vpm {
    pub output_size: u8,
    pub min_output: u8,
    pub input_size: u8,
    /// Actual number of input segments, in 1..=16.
    pub min_input: u8,
}

impl Default for Vpm {
    fn default() -> Self {
        Self { output_size: 1, min_output: 1, input_size: 1, min_input: 1 }
    }
}

impl Vpm {
    fn encode(self) -> Result<[u8; 2]> {
        if self.output_size > 15 || self.min_output > 15 || self.input_size > 15
            || !(1..=16).contains(&self.min_input)
        {
            return Err(Error::InvalidField);
        }
        Ok([
            self.output_size | (self.min_output << 4),
            self.input_size | ((self.min_input - 1) << 4),
        ])
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShaderStage {
    pub code: u32,
    pub uniforms: u32,
    pub four_way: bool,
    pub final_section: bool,
    pub propagate_nans: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShaderState {
    pub flags: ShaderFlags,
    pub varyings: u8,
    pub cs_vpm: Vpm,
    pub vs_vpm: Vpm,
    pub fs: ShaderStage,
    pub vs: ShaderStage,
    pub cs: ShaderStage,
}

impl ShaderState {
    pub fn encode(self, stepping: V3dStepping) -> Result<GlShaderStateRecord> {
        let mut bytes = [0; 32];
        let flags = self.flags.encode(stepping)? | ((self.varyings as u32) << 24);
        bytes[..4].copy_from_slice(&flags.to_le_bytes());
        bytes[4..6].copy_from_slice(&self.cs_vpm.encode()?);
        bytes[6..8].copy_from_slice(&self.vs_vpm.encode()?);
        for (pair, stage) in bytes[8..].chunks_exact_mut(8).zip([self.fs, self.vs, self.cs]) {
            if stage.code & 7 != 0 {
                return Err(Error::InvalidField);
            }
            let code = stage.code | bit(stage.four_way, 0)
                | bit(stage.final_section, 1) | bit(stage.propagate_nans, 2);
            pair[..4].copy_from_slice(&code.to_le_bytes());
            pair[4..].copy_from_slice(&stage.uniforms.to_le_bytes());
        }
        Ok(GlShaderStateRecord(bytes))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attribute {
    pub address: u32,
    /// Number of components, in 1..=4.
    pub components: u8,
    pub ty: AttributeType,
    pub signed: bool,
    pub normalized: bool,
    pub as_int: bool,
    pub cs_values: u8,
    pub vs_values: u8,
    pub divisor: u16,
    pub stride: u32,
    pub max_index: u32,
}

impl Attribute {
    pub fn encode(self) -> Result<GlShaderStateAttributeRecord> {
        if !(1..=4).contains(&self.components) || self.cs_values > 15 || self.vs_values > 15 {
            return Err(Error::InvalidField);
        }
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&self.address.to_le_bytes());
        bytes[4] = (self.components & 3)
            | ((self.ty as u8) << 2)
            | ((self.signed as u8) << 5)
            | ((self.normalized as u8) << 6)
            | ((self.as_int as u8) << 7);
        bytes[5] = self.cs_values | (self.vs_values << 4);
        bytes[6..8].copy_from_slice(&self.divisor.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.stride.to_le_bytes());
        bytes[12..].copy_from_slice(&self.max_index.to_le_bytes());
        Ok(GlShaderStateAttributeRecord(bytes))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Texture {
    pub address: u32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub transfer: TransferFunc,
    pub reverse: bool,
    pub rb_swap: bool,
    /// Distance between array layers in bytes (a multiple of 64).
    pub array_stride: u32,
    pub width: u16,
    pub height: u16,
    pub depth: u16,
    pub format: TextureDataFormat,
    pub extended: bool,
    pub swizzle: [Swizzle; 4],
    pub max_level: u8,
    pub base_level: u8,
    pub ub_pad: u8,
    pub xor: bool,
    pub strict_uif: bool,
    pub xor_disable: bool,
    pub chroma_offset_x: bool,
    pub chroma_offset_y: bool,
    pub cb_address: u32,
    pub cr_address: u32,
}

impl Default for Texture {
    fn default() -> Self {
        Self {
            address: 0,
            flip_x: false,
            flip_y: false,
            transfer: TransferFunc::None,
            reverse: false,
            rb_swap: false,
            array_stride: 0,
            width: 1,
            height: 1,
            depth: 1,
            format: TextureDataFormat::Rgba8,
            extended: true,
            swizzle: [Swizzle::Red, Swizzle::Green, Swizzle::Blue, Swizzle::Alpha],
            max_level: 0,
            base_level: 0,
            ub_pad: 0,
            xor: false,
            strict_uif: true,
            xor_disable: true,
            chroma_offset_x: false,
            chroma_offset_y: false,
            cb_address: 0,
            cr_address: 0,
        }
    }
}

impl Texture {
    pub fn encode(self, iprev: u8) -> Result<TextureShaderState> {
        if (self.address | self.array_stride | self.cb_address | self.cr_address) & 63 != 0
            || !(1..=16384).contains(&self.width) || !(1..=16384).contains(&self.height)
            || !(1..=16384).contains(&self.depth) || self.ub_pad > 15
            || self.max_level > 15 || self.base_level > self.max_level
            || (self.xor && self.xor_disable)
        {
            return Err(Error::InvalidField);
        }
        let base = self.address | bit(self.flip_x, 0) | bit(self.flip_y, 1)
            | ((self.transfer as u32) << 2) | bit(self.reverse, 5);
        let mut swizzle = self.swizzle;
        let stride = self.array_stride >> 6;
        let layer = if iprev >= 5 {
            if stride >= 1 << 24 {
                return Err(Error::InvalidField);
            }
            (stride << 1) | bit(self.rb_swap, 0)
        } else {
            // Before 7.1.5 the low bit belongs to the stride. Redirect selectors instead.
            if self.rb_swap {
                swizzle = swizzle.map(|channel| match channel {
                    Swizzle::Red => Swizzle::Blue,
                    Swizzle::Blue => Swizzle::Red,
                    other => other,
                });
            }
            stride
        };
        let width = (self.width as u32) & 0x3fff;
        let height = (self.height as u32) & 0x3fff;
        let depth = (self.depth as u32) & 0x3fff;
        let dims = (width >> 6) | (height << 8) | (depth << 22);
        let format = (depth >> 10)
            | ((self.format as u32) << 4)
            | bit(self.extended, 11)
            | ((swizzle[0] as u32) << 12)
            | ((swizzle[1] as u32) << 15)
            | ((swizzle[2] as u32) << 18)
            | ((swizzle[3] as u32) << 21)
            | ((self.max_level as u32) << 24)
            | ((self.base_level as u32) << 28);
        let layout = self.ub_pad as u32 | bit(self.xor, 4)
            | bit(self.strict_uif, 6) | bit(self.xor_disable, 7)
            | bit(self.chroma_offset_x, 8) | bit(self.chroma_offset_y, 9);
        let planes = layout as u64
            | (((self.cb_address >> 6) as u64) << 10)
            | (((self.cr_address >> 6) as u64) << 36);
        let mut bytes = [0; 24];
        bytes[..4].copy_from_slice(&base.to_le_bytes());
        bytes[4..8].copy_from_slice(&(layer | (width << 26)).to_le_bytes());
        bytes[8..12].copy_from_slice(&dims.to_le_bytes());
        bytes[12..16].copy_from_slice(&format.to_le_bytes());
        bytes[16..].copy_from_slice(&planes.to_le_bytes());
        Ok(TextureShaderState(bytes))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sampler {
    pub mag: FilterMode,
    pub min: FilterMode,
    pub mip: FilterMode,
    pub anisotropy: bool,
    pub compare: CompareFunc,
    pub srgb_disable: bool,
    /// Unsigned 4.8 fixed point.
    pub min_lod: u16,
    /// Unsigned 4.8 fixed point.
    pub max_lod: u16,
    /// Signed 8.8 fixed point.
    pub bias: i16,
    pub wrap_s: WrapMode,
    pub wrap_t: WrapMode,
    pub wrap_r: WrapMode,
    pub wrap_i_border: bool,
    pub border_mode: BorderColorMode,
    pub max_anisotropy: u8,
    pub border: [u32; 4],
}

impl Default for Sampler {
    fn default() -> Self {
        Self {
            mag: FilterMode::Linear,
            min: FilterMode::Linear,
            mip: FilterMode::Linear,
            anisotropy: false,
            compare: CompareFunc::Never,
            srgb_disable: false,
            min_lod: 0,
            max_lod: 0,
            bias: 0,
            wrap_s: WrapMode::Clamp,
            wrap_t: WrapMode::Clamp,
            wrap_r: WrapMode::Clamp,
            wrap_i_border: false,
            border_mode: BorderColorMode::TransparentBlack,
            max_anisotropy: 0,
            border: [0; 4],
        }
    }
}

impl Sampler {
    pub fn encode(self) -> Result<SamplerState> {
        if self.max_lod > 0xfff || self.min_lod > self.max_lod || self.max_anisotropy > 3 {
            return Err(Error::InvalidField);
        }
        let filters = self.mag as u32 | ((self.min as u32) << 1) | ((self.mip as u32) << 2)
            | bit(self.anisotropy, 3) | ((self.compare as u32) << 4) | bit(self.srgb_disable, 7)
            | ((self.min_lod as u32) << 8) | ((self.max_lod as u32) << 20);
        let wrap = self.bias as u16 as u32
            | ((self.wrap_s as u32) << 16)
            | ((self.wrap_t as u32) << 19)
            | ((self.wrap_r as u32) << 22)
            | bit(self.wrap_i_border, 25)
            | ((self.border_mode as u32) << 26)
            | ((self.max_anisotropy as u32) << 29);
        let mut bytes = [0; 24];
        bytes[..4].copy_from_slice(&filters.to_le_bytes());
        bytes[4..8].copy_from_slice(&wrap.to_le_bytes());
        for (dst, word) in bytes[8..].chunks_exact_mut(4).zip(self.border) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        Ok(SamplerState(bytes))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct TmuConfigParam0(pub u32);

impl TmuConfigParam0 {
    /// Zero requests the default of four returned words.
    pub fn new(texture_va: u32, words: u8) -> Result<Self> {
        if texture_va & 15 != 0 || words > 4 {
            return Err(Error::InvalidField);
        }
        Ok(Self(texture_va | words as u32))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct TmuConfigParam1(pub u32);

impl TmuConfigParam1 {
    pub fn new(sampler_va: u32, output_32: bool, unnormalized: bool, per_pixel_mask: bool) -> Result<Self> {
        if sampler_va & 7 != 0 {
            return Err(Error::InvalidField);
        }
        Ok(Self(sampler_va | bit(output_32, 0) | bit(unnormalized, 1) | bit(per_pixel_mask, 2)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct TmuConfigParam2(pub u32);

impl Default for TmuConfigParam2 {
    fn default() -> Self {
        Self((TmuOp::Regular as u32) << 20)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TmuConfig {
    pub offset_format_8: bool,
    pub disable_auto_lod: bool,
    pub sample_number: u8,
    pub coefficient_mode: bool,
    pub gather_component: u8,
    pub gather_mode: bool,
    pub offsets: [i8; 3],
    pub op: TmuOp,
    pub lod_query: bool,
    pub dim_query: bool,
    pub write_conversion: bool,
}

impl TmuConfig {
    pub fn encode(self) -> Result<TmuConfigParam2> {
        if self.sample_number > 3 || self.gather_component > 3
            || self.offsets.iter().any(|offset| !(-8..=7).contains(offset))
        {
            return Err(Error::InvalidField);
        }
        let [s, t, r] = self.offsets.map(|offset| offset as u32 & 0xf);
        Ok(TmuConfigParam2(
            bit(self.offset_format_8, 0) | bit(self.disable_auto_lod, 1)
            | ((self.sample_number as u32) << 2) | bit(self.coefficient_mode, 4)
            | ((self.gather_component as u32) << 5) | bit(self.gather_mode, 7)
            | (s << 8) | (t << 12) | (r << 16) | ((self.op as u32) << 20)
            | bit(self.lod_query, 24) | bit(self.dim_query, 25) | bit(self.write_conversion, 26),
        ))
    }
}

#[cfg(test)]
mod tests;
