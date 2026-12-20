//! `PPP`, `USC`, `VDM`, and `CDM` descriptor and control-stream encoders.
//!
//! Bitfields and stream layouts match Mesa `src/asahi/genxml/cmdbuf.xml`, `src/asahi/lib/agx_ppp.h`,
//! `src/asahi/lib/agx_usc.h`, and `src/asahi/libagx/libagx_dgc.h` (`SPDX-License-Identifier: MIT`).
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use super::{check_aligned_va, DescError};

/// Encodes `value` into `length` bits in hardware `groups(group_size)` format (`agx_pack_header.h`).
///
/// `0` is not representable and clamps to `1` group; `1 << length` groups encodes as `0`.
pub fn encode_groups(
    field: &'static str,
    value: u32,
    group_size: u32,
    length: u32,
) -> Result<u32, DescError> {
    if value == 0 {
        return Ok(1);
    }
    let groups = value.div_ceil(group_size);
    let max_groups = 1u32 << length;
    if groups == max_groups {
        Ok(0)
    } else if groups > max_groups {
        Err(DescError::InvalidGroupValue { field, value })
    } else {
        Ok(groups)
    }
}

/// Encoded sampler state register allocation (`cmdbuf.xml` `enum Sampler states`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SamplerStatesCount {
    Zero = 0,
    Compact4 = 1,
    Compact8 = 2,
    Compact12 = 3,
    Compact16 = 4,
    Extended8 = 6,
    Extended16 = 7,
}

impl SamplerStatesCount {
    pub fn from_count(count: u8, extended: bool) -> Result<Self, DescError> {
        if count > 17 {
            return Err(DescError::FieldOverflow {
                field: "sampler_state_register_count",
                value: u64::from(count),
            });
        }
        Ok(match (count, extended) {
            (0, _) => Self::Zero,
            (1..=8, true) => Self::Extended8,
            (9..=17, true) => Self::Extended16,
            (1..=4, false) => Self::Compact4,
            (5..=8, false) => Self::Compact8,
            (9..=12, false) => Self::Compact12,
            (13..=17, false) => Self::Compact16,
            _ => unreachable!(),
        })
    }
}

/// Shared 32-bit resource-count word (`Counts`, `Fragment Shader Word 0`,
/// `VDM State Vertex Shader Word 0`, and lower bits of `CDM Launch Word 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourceCounts {
    pub uniform_regs_half: u16,
    pub texture_state_regs: u16,
    pub sampler_state_regs: u8,
    pub extended_samplers: bool,
    pub preshader_regs_half: u16,
    pub cf_binding_count: u8,
}

impl ResourceCounts {
    pub fn encode_word(&self) -> Result<u32, DescError> {
        if self.cf_binding_count > 0x7f {
            return Err(DescError::FieldOverflow {
                field: "counts.cf_binding_count",
                value: u64::from(self.cf_binding_count),
            });
        }
        let unif = encode_groups("counts.uniform", u32::from(self.uniform_regs_half), 64, 3)?;
        let tex = encode_groups("counts.texture", u32::from(self.texture_state_regs), 8, 5)?;
        let samp = SamplerStatesCount::from_count(self.sampler_state_regs, self.extended_samplers)?;
        let pre = encode_groups("counts.preshader", u32::from(self.preshader_regs_half), 16, 4)?;
        Ok((unif << 1)
            | (tex << 4)
            | (u32::from(samp as u8) << 9)
            | (pre << 12)
            | (u32::from(self.cf_binding_count) << 16))
    }
}

/// Converts a 64-bit GPU VA into a 32-bit offset relative to `shader_base` (`agx_usc_addr`).
pub fn usc_addr_offset(addr: u64, shader_base: u64, align_mask: u64) -> Result<u32, DescError> {
    check_aligned_va(addr, align_mask)?;
    if addr < shader_base {
        return Err(DescError::AddressAboveShaderBase { addr, shader_base });
    }
    let delta = addr - shader_base;
    u32::try_from(delta).map_err(|_| DescError::AddressOutOfAperture(addr))
}

// ============================================================================
// PPP (Per-Primitive Pipeline) State & Varying Linkage
// ============================================================================

/// `PPP Header` bitmask (`cmdbuf.xml` `struct PPP Header`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PppHeaderFlags(pub u32);

impl PppHeaderFlags {
    pub const FRAGMENT_CONTROL: u32 = 1 << 0;
    pub const FRAGMENT_CONTROL_2: u32 = 1 << 1;
    pub const FRAGMENT_FRONT_FACE: u32 = 1 << 2;
    pub const FRAGMENT_FRONT_FACE_2: u32 = 1 << 3;
    pub const FRAGMENT_FRONT_STENCIL: u32 = 1 << 4;
    pub const FRAGMENT_BACK_FACE: u32 = 1 << 5;
    pub const FRAGMENT_BACK_FACE_2: u32 = 1 << 6;
    pub const FRAGMENT_BACK_STENCIL: u32 = 1 << 7;
    pub const DEPTH_BIAS_SCISSOR: u32 = 1 << 8;
    pub const REGION_CLIP: u32 = 1 << 10;
    pub const VIEWPORT: u32 = 1 << 11;
    pub const W_CLAMP: u32 = 1 << 16;
    pub const OUTPUT_SELECT: u32 = 1 << 17;
    pub const VARYING_COUNTS_32: u32 = 1 << 18;
    pub const VARYING_COUNTS_16: u32 = 1 << 19;
    pub const CULL: u32 = 1 << 21;
    pub const CULL_2: u32 = 1 << 22;
    pub const FRAGMENT_SHADER: u32 = 1 << 23;
    pub const OCCLUSION_QUERY: u32 = 1 << 24;
    pub const OCCLUSION_QUERY_2: u32 = 1 << 25;
    pub const OUTPUT_UNKNOWN: u32 = 1 << 26;
    pub const OUTPUT_SIZE: u32 = 1 << 27;
    pub const VARYING_WORD_2: u32 = 1 << 28;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PassType {
    Opaque = 0,
    Translucent = 1,
    PunchThrough = 2,
    TranslucentPunchThrough = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VisibilityMode {
    None = 0,
    Counting = 2,
    Boolean = 3,
}

/// `Fragment control` (`cmdbuf.xml`, 4 bytes). Bit 9 (`Unk 1`) is hardware-required (`exact="true"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PppFragmentControl {
    pub visibility_mode: VisibilityMode,
    pub scissor_enable: bool,
    pub depth_bias_enable: bool,
    pub stencil_test_enable: bool,
    pub two_sided_stencil: bool,
    pub tag_write_disable: bool,
    pub sample_mask_after_ds: bool,
    pub disable_tri_merging: bool,
    pub pass_type: PassType,
}

impl Default for PppFragmentControl {
    fn default() -> Self {
        Self {
            visibility_mode: VisibilityMode::None,
            scissor_enable: true,
            depth_bias_enable: false,
            stencil_test_enable: false,
            two_sided_stencil: false,
            tag_write_disable: false,
            sample_mask_after_ds: false,
            disable_tri_merging: false,
            pass_type: PassType::Opaque,
        }
    }
}

impl PppFragmentControl {
    pub const fn word(&self) -> u32 {
        (1 << 9)
            | ((self.visibility_mode as u32) << 14)
            | ((self.scissor_enable as u32) << 16)
            | ((self.depth_bias_enable as u32) << 17)
            | ((self.stencil_test_enable as u32) << 18)
            | ((self.two_sided_stencil as u32) << 19)
            | ((self.tag_write_disable as u32) << 21)
            | ((self.sample_mask_after_ds as u32) << 25)
            | ((self.disable_tri_merging as u32) << 26)
            | ((self.pass_type as u32) << 29)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ZsFunc {
    Never = 0,
    Less = 1,
    Equal = 2,
    Lequal = 3,
    Greater = 4,
    NotEqual = 5,
    Gequal = 6,
    Always = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PolygonMode {
    Fill = 0,
    Line = 1,
    Point = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjectType {
    Triangle = 0,
    Line = 1,
    PointSpriteUv10 = 2,
    PointSpriteUv01 = 4,
}

/// `Fragment face` (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PppFragmentFace {
    pub stencil_reference: u8,
    /// 4:4 fixed-point minus 1 (`1.0` -> `15`).
    pub line_width_fixed: u8,
    pub polygon_mode: PolygonMode,
    pub disable_depth_write: bool,
    pub depth_function: ZsFunc,
}

impl Default for PppFragmentFace {
    fn default() -> Self {
        Self {
            stencil_reference: 0,
            line_width_fixed: 15,
            polygon_mode: PolygonMode::Fill,
            disable_depth_write: true,
            depth_function: ZsFunc::Always,
        }
    }
}

impl PppFragmentFace {
    pub const fn word(&self) -> u32 {
        (self.stencil_reference as u32)
            | ((self.line_width_fixed as u32) << 8)
            | ((self.polygon_mode as u32) << 18)
            | ((self.disable_depth_write as u32) << 21)
            | ((self.depth_function as u32) << 24)
    }
}

/// `Fragment face 2` (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PppFragmentFace2 {
    pub disable_depth_write: bool,
    pub conservative_depth: u8,
    pub depth_function: ZsFunc,
    pub object_type: ObjectType,
}

impl Default for PppFragmentFace2 {
    fn default() -> Self {
        Self {
            disable_depth_write: true,
            conservative_depth: 3, // Unchanged
            depth_function: ZsFunc::Always,
            object_type: ObjectType::Triangle,
        }
    }
}

impl PppFragmentFace2 {
    pub const fn word(&self) -> u32 {
        ((self.disable_depth_write as u32) << 21)
            | (((self.conservative_depth as u32) & 0x3) << 22)
            | ((self.depth_function as u32) << 24)
            | ((self.object_type as u32) << 28)
    }
}

/// `Depth bias/Scissor` PPP selector word (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PppDepthBiasScissor {
    pub scissor_index: u16,
    pub depth_bias_index: u16,
}

impl PppDepthBiasScissor {
    pub const fn word(&self) -> u32 {
        (self.scissor_index as u32) | ((self.depth_bias_index as u32) << 16)
    }
}

/// 16-byte `Scissor` descriptor (`cmdbuf.xml` `struct Scissor`, pointed to by `isp_scissor_base`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScissorDesc {
    pub min_x: u16,
    pub max_x: u16,
    pub min_y: u16,
    pub max_y: u16,
    pub min_z: f32,
    pub max_z: f32,
}

impl ScissorDesc {
    pub fn from_rect(width: u16, height: u16) -> Self {
        Self { min_x: 0, max_x: width, min_y: 0, max_y: height, min_z: 0.0, max_z: 1.0 }
    }

    pub fn encode_words(&self) -> Result<[u32; 4], DescError> {
        if self.min_x > self.max_x || self.min_y > self.max_y {
            return Err(DescError::InvalidRect);
        }
        Ok([
            u32::from(self.max_x) | (u32::from(self.min_x) << 16),
            u32::from(self.max_y) | (u32::from(self.min_y) << 16),
            self.min_z.to_bits(),
            self.max_z.to_bits(),
        ])
    }
}

/// `Region clip` sub-block (`cmdbuf.xml`, 8 bytes; coordinates in 32×32 tiles).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PppRegionClip {
    pub min_x_tiles: u16,
    pub max_x_tiles: u16,
    pub min_y_tiles: u16,
    pub max_y_tiles: u16,
    pub enable: bool,
}

impl PppRegionClip {
    pub fn from_pixels(width: u32, height: u32) -> Result<Self, DescError> {
        if width == 0 || height == 0 {
            return Err(DescError::ZeroDimension);
        }
        let max_x = width.div_ceil(32) as u16;
        let max_y = height.div_ceil(32) as u16;
        Ok(Self { min_x_tiles: 0, max_x_tiles: max_x, min_y_tiles: 0, max_y_tiles: max_y, enable: true })
    }

    pub fn words(&self) -> Result<[u32; 2], DescError> {
        if self.max_x_tiles == 0
            || self.max_y_tiles == 0
            || self.min_x_tiles >= self.max_x_tiles
            || self.min_y_tiles >= self.max_y_tiles
            || self.max_x_tiles > 512
            || self.max_y_tiles > 512
        {
            return Err(DescError::InvalidRect);
        }
        let w0 = u32::from(self.max_x_tiles - 1)
            | (u32::from(self.min_x_tiles) << 16)
            | (u32::from(self.enable) << 31);
        let w1 = u32::from(self.max_y_tiles - 1) | (u32::from(self.min_y_tiles) << 16);
        Ok([w0, w1])
    }
}

/// `Viewport` sub-block (`cmdbuf.xml`, 24 bytes: Translate X, Scale X, Translate Y, Scale Y, Translate Z, Scale Z).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PppViewport {
    pub translate: [f32; 3],
    pub scale: [f32; 3],
}

impl PppViewport {
    /// Maps `[-1, 1]` in X/Y onto `[x, x + width] × [y, y + height]` and keeps depth `[0, 1]`.
    pub fn from_rect(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            translate: [x + width * 0.5, y + height * 0.5, 0.0],
            scale: [width * 0.5, height * 0.5, 1.0],
        }
    }

    pub fn words(&self) -> [u32; 6] {
        let [tx, ty, tz] = self.translate;
        let [sx, sy, sz] = self.scale;
        [tx, sx, ty, sy, tz, sz].map(f32::to_bits)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Winding {
    Cw,
    Ccw,
}

/// `Cull` sub-block (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PppCull {
    pub cull_front: bool,
    pub cull_back: bool,
    /// `PPP Vertex` (`1..=3`, default `1` = vertex 0).
    pub flat_shading_vertex: u8,
    pub depth_clip: bool,
    pub depth_clamp: bool,
    pub primitive_msaa: bool,
    pub front_face: Winding,
    pub rasterizer_discard: bool,
}

impl Default for PppCull {
    fn default() -> Self {
        Self {
            cull_front: false,
            cull_back: false,
            flat_shading_vertex: 1,
            depth_clip: true,
            depth_clamp: false,
            primitive_msaa: false,
            front_face: Winding::Ccw,
            rasterizer_discard: false,
        }
    }
}

impl PppCull {
    pub fn word(&self) -> Result<u32, DescError> {
        if !(1..=3).contains(&self.flat_shading_vertex) {
            return Err(DescError::FieldOverflow {
                field: "ppp_cull.flat_shading_vertex",
                value: u64::from(self.flat_shading_vertex),
            });
        }
        Ok((self.cull_front as u32)
            | ((self.cull_back as u32) << 1)
            | (u32::from(self.flat_shading_vertex) << 7)
            | ((self.depth_clip as u32) << 10)
            | ((self.depth_clamp as u32) << 11)
            | ((self.primitive_msaa as u32) << 15)
            | ((matches!(self.front_face, Winding::Ccw) as u32) << 16)
            | ((self.rasterizer_discard as u32) << 17))
    }
}

/// `Cull 2` sub-block (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PppCull2 {
    pub clamp_w: bool,
    pub draw_clipped_edges: bool,
    pub needs_primitive_id: bool,
    pub rasterizer_discard: bool,
}

impl Default for PppCull2 {
    fn default() -> Self {
        Self {
            clamp_w: true,
            draw_clipped_edges: false,
            needs_primitive_id: false,
            rasterizer_discard: false,
        }
    }
}

impl PppCull2 {
    pub const fn word(&self) -> u32 {
        ((self.clamp_w as u32) << 5)
            | ((self.draw_clipped_edges as u32) << 9)
            | ((self.needs_primitive_id as u32) << 12)
            | ((self.rasterizer_discard as u32) << 17)
    }
}

/// `Output Select` sub-block (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PppOutputSelect {
    pub clip_distance_mask: u16,
    pub varyings: bool,
    pub point_size: bool,
    pub viewport_target: bool,
    pub render_target: bool,
    pub frag_coord_z: bool,
    pub barycentric_coords: bool,
}

impl PppOutputSelect {
    pub const fn word(&self) -> u32 {
        (self.clip_distance_mask as u32)
            | ((self.varyings as u32) << 16)
            | ((self.point_size as u32) << 18)
            | ((self.viewport_target as u32) << 19)
            | ((self.render_target as u32) << 20)
            | ((self.frag_coord_z as u32) << 21)
            | ((self.barycentric_coords as u32) << 22)
    }
}

/// `Varying Counts` sub-block (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PppVaryingCounts {
    pub smooth: u8,
    pub flat: u8,
    pub linear: u8,
}

impl PppVaryingCounts {
    pub const fn word(&self) -> u32 {
        (self.smooth as u32) | ((self.flat as u32) << 8) | ((self.linear as u32) << 16)
    }
}

/// `Fragment Shader Word 0..3` sub-block (`cmdbuf.xml`, 16 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PppFragmentShader {
    pub counts: ResourceCounts,
    /// Fragment `USC` control stream offset relative to `shader_base` (64-byte aligned).
    pub usc_offset: u32,
    /// Coefficient binding table offset relative to `shader_base` (4-byte aligned, or `0`).
    pub cf_bindings_offset: u32,
    pub word3: u32,
}

impl PppFragmentShader {
    pub fn words(&self) -> Result<[u32; 4], DescError> {
        if (self.usc_offset & 0x3f) != 0 {
            return Err(DescError::UnalignedAddress(u64::from(self.usc_offset)));
        }
        if (self.cf_bindings_offset & 0x3) != 0 {
            return Err(DescError::UnalignedAddress(u64::from(self.cf_bindings_offset)));
        }
        Ok([
            self.counts.encode_word()?,
            self.usc_offset,
            self.cf_bindings_offset,
            self.word3,
        ])
    }
}

/// `Shade model` for coefficient bindings (`cmdbuf.xml` `enum Shade model`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ShadeModel {
    FlatVertex0 = 0,
    FlatVertex2 = 2,
    Linear = 3,
    FlatVertex1 = 6,
    Perspective = 7,
}

/// `Coefficient source` (`cmdbuf.xml` `enum Coefficient source`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CoefficientSource {
    Varying = 0,
    FragcoordZ = 1,
    PointCoord = 2,
    PrimitiveId = 3,
    BarycentricCoord = 5,
}

/// `CF binding header` (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CfBindingHeader {
    pub num_32bit_slots: u8,
    pub num_cf_regs: u8,
}

impl CfBindingHeader {
    pub const fn word(&self) -> u32 {
        (self.num_32bit_slots as u32) | ((self.num_cf_regs as u32) << 8)
    }
}

/// `CF binding` (`cmdbuf.xml`, 4 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CfBinding {
    /// Number of components (`1..=4`).
    pub components: u8,
    pub shade_model: ShadeModel,
    pub source: CoefficientSource,
    /// Slot index in the UVS output block (`0` for W, `1..` for user varyings).
    pub base_slot: u8,
    /// Destination coefficient register (`cf0..cfN`).
    pub base_cf_reg: u8,
}

impl CfBinding {
    pub fn word(&self) -> Result<u32, DescError> {
        if self.components == 0 || self.components > 4 {
            return Err(DescError::InvalidComponentCount(self.components));
        }
        Ok(u32::from(self.components - 1)
            | (u32::from(self.shade_model as u8) << 2)
            | (u32::from(self.source as u8) << 5)
            | (u32::from(self.base_slot) << 8)
            | (u32::from(self.base_cf_reg) << 16))
    }
}

/// Complete `PPP` state record (`cmdbuf.xml` + `agx_ppp.h`): `PPP Header` followed by enabled
/// sub-blocks in hardware bit order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PppStateRecord {
    pub fragment_control: Option<PppFragmentControl>,
    pub fragment_control_2: Option<PppFragmentControl>,
    pub fragment_front_face: Option<PppFragmentFace>,
    pub fragment_front_face_2: Option<PppFragmentFace2>,
    pub fragment_back_face: Option<PppFragmentFace>,
    pub fragment_back_face_2: Option<PppFragmentFace2>,
    pub depth_bias_scissor: Option<PppDepthBiasScissor>,
    pub region_clip: Option<PppRegionClip>,
    pub viewport: Option<PppViewport>,
    pub w_clamp: Option<f32>,
    pub output_select: Option<PppOutputSelect>,
    pub varying_counts_32: Option<PppVaryingCounts>,
    pub varying_counts_16: Option<PppVaryingCounts>,
    pub cull: Option<PppCull>,
    pub cull_2: Option<PppCull2>,
    pub fragment_shader: Option<PppFragmentShader>,
    pub output_size: Option<u32>,
}

impl PppStateRecord {
    /// Computes the `PPP Header` word (always encoding `viewport_count = 1`, field value `0`).
    pub fn header(&self) -> PppHeaderFlags {
        let mut h = 0u32;
        if self.fragment_control.is_some() { h |= PppHeaderFlags::FRAGMENT_CONTROL; }
        if self.fragment_control_2.is_some() { h |= PppHeaderFlags::FRAGMENT_CONTROL_2; }
        if self.fragment_front_face.is_some() { h |= PppHeaderFlags::FRAGMENT_FRONT_FACE; }
        if self.fragment_front_face_2.is_some() { h |= PppHeaderFlags::FRAGMENT_FRONT_FACE_2; }
        if self.fragment_back_face.is_some() { h |= PppHeaderFlags::FRAGMENT_BACK_FACE; }
        if self.fragment_back_face_2.is_some() { h |= PppHeaderFlags::FRAGMENT_BACK_FACE_2; }
        if self.depth_bias_scissor.is_some() { h |= PppHeaderFlags::DEPTH_BIAS_SCISSOR; }
        if self.region_clip.is_some() { h |= PppHeaderFlags::REGION_CLIP; }
        if self.viewport.is_some() { h |= PppHeaderFlags::VIEWPORT; }
        if self.w_clamp.is_some() { h |= PppHeaderFlags::W_CLAMP; }
        if self.output_select.is_some() { h |= PppHeaderFlags::OUTPUT_SELECT; }
        if self.varying_counts_32.is_some() { h |= PppHeaderFlags::VARYING_COUNTS_32; }
        if self.varying_counts_16.is_some() { h |= PppHeaderFlags::VARYING_COUNTS_16; }
        if self.cull.is_some() { h |= PppHeaderFlags::CULL; }
        if self.cull_2.is_some() { h |= PppHeaderFlags::CULL_2; }
        if self.fragment_shader.is_some() { h |= PppHeaderFlags::FRAGMENT_SHADER; }
        if self.output_size.is_some() { h |= PppHeaderFlags::OUTPUT_SIZE; }
        PppHeaderFlags(h)
    }

    pub fn encode_words(&self) -> Result<Vec<u32>, DescError> {
        let header = self.header().0;
        if header == 0 {
            return Err(DescError::EmptyPppRecord);
        }
        let mut words = Vec::with_capacity(32);
        words.push(header);
        if let Some(fc) = &self.fragment_control { words.push(fc.word()); }
        if let Some(fc2) = &self.fragment_control_2 { words.push(fc2.word()); }
        if let Some(ff) = &self.fragment_front_face { words.push(ff.word()); }
        if let Some(ff2) = &self.fragment_front_face_2 { words.push(ff2.word()); }
        if let Some(bf) = &self.fragment_back_face { words.push(bf.word()); }
        if let Some(bf2) = &self.fragment_back_face_2 { words.push(bf2.word()); }
        if let Some(dbs) = &self.depth_bias_scissor { words.push(dbs.word()); }
        if let Some(rc) = &self.region_clip { words.extend(rc.words()?); }
        if let Some(vp) = &self.viewport {
            words.push(0); // Viewport control
            words.extend(vp.words());
        }
        if let Some(wc) = self.w_clamp { words.push(wc.to_bits()); }
        if let Some(osel) = &self.output_select { words.push(osel.word()); }
        if let Some(vc32) = &self.varying_counts_32 { words.push(vc32.word()); }
        if let Some(vc16) = &self.varying_counts_16 { words.push(vc16.word()); }
        if let Some(cull) = &self.cull { words.push(cull.word()?); }
        if let Some(cull2) = &self.cull_2 { words.push(cull2.word()); }
        if let Some(fs) = &self.fragment_shader { words.extend(fs.words()?); }
        if let Some(osize) = self.output_size { words.push(osize); }
        Ok(words)
    }

    pub fn encode_bytes(&self) -> Result<Vec<u8>, DescError> {
        Ok(words_to_le_bytes(&self.encode_words()?))
    }
}

// ============================================================================
// USC (Unified Shader Core) Control Stream
// ============================================================================

/// `USC Shared` layout (`cmdbuf.xml` `enum Shared layout`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum UscSharedLayout {
    VertexCompute = 0x24,
    Tile32x32 = 0x2f,
    Tile32x16 = 0x3f,
    Tile16x16 = 0x36,
}

/// `USC Control` builder (`cmdbuf.xml` lines 640-735).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UscStreamBuilder {
    bytes: Vec<u8>,
}

impl UscStreamBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Emits `USC Uniform` (`0x1d`) or `USC Uniform High` (`0x3d`) (8 bytes).
    pub fn push_uniform(&mut self, start_halfs: u16, size_halfs: u16, buffer_va: u64) -> Result<(), DescError> {
        if size_halfs == 0 || size_halfs > 64 {
            return Err(DescError::EmptyUniformRange);
        }
        if start_halfs.checked_add(size_halfs).map_or(true, |end| end > 512) {
            return Err(DescError::UniformRangeOverflow { start_halfs, size_halfs });
        }
        check_aligned_va(buffer_va, 3)?;
        if buffer_va >= (1u64 << 40) {
            return Err(DescError::AddressOutOfAperture(buffer_va));
        }
        let tag = if (start_halfs & 0x100) != 0 { 0x3du64 } else { 0x1du64 };
        let start_lo = u64::from(start_halfs & 0xff);
        let size_enc = if size_halfs == 64 { 0u64 } else { u64::from(size_halfs) };
        let word = tag | (start_lo << 8) | (size_enc << 20) | (buffer_va << 24);
        self.bytes.extend_from_slice(&word.to_le_bytes());
        Ok(())
    }

    /// Emits `USC Texture` (`0xdd`, 8 bytes; `buffer_va` 8-byte aligned, `< 512 GiB`).
    pub fn push_texture(&mut self, start: u8, count: u8, buffer_va: u64) -> Result<(), DescError> {
        self.push_resource_table(0xdd, start, count, buffer_va)
    }

    /// Emits `USC Sampler` (`0x9d`, 8 bytes; `buffer_va` 8-byte aligned, `< 512 GiB`).
    pub fn push_sampler(&mut self, start: u8, count: u8, buffer_va: u64) -> Result<(), DescError> {
        self.push_resource_table(0x9d, start, count, buffer_va)
    }

    fn push_resource_table(&mut self, tag: u64, start: u8, count: u8, buffer_va: u64) -> Result<(), DescError> {
        if count > 0x7f {
            return Err(DescError::FieldOverflow { field: "usc.resource_count", value: u64::from(count) });
        }
        check_aligned_va(buffer_va, 7)?;
        if buffer_va >= (1u64 << 39) {
            return Err(DescError::AddressOutOfAperture(buffer_va));
        }
        let word = tag | (u64::from(start) << 8) | (u64::from(count) << 20) | (buffer_va << 24);
        self.bytes.extend_from_slice(&word.to_le_bytes());
        Ok(())
    }

    /// Emits `USC Shared` (`0x4d`, 4 bytes) for compute/vertex (`VertexCompute`, 65536 B).
    pub fn push_shared_vertex_compute(&mut self, local_mem_bytes: u32) -> Result<(), DescError> {
        let uses_shared = local_mem_bytes > 0;
        let bytes = if uses_shared { local_mem_bytes } else { 65536 };
        let groups = encode_groups("usc_shared.bytes", bytes, 256, 8)?;
        let word = 0x4du32
            | (u32::from(uses_shared) << 8)
            | (u32::from(UscSharedLayout::VertexCompute as u8) << 10)
            | (groups << 24);
        self.bytes.extend_from_slice(&word.to_le_bytes());
        Ok(())
    }

    /// Emits `USC Shared` (`0x4d`, 4 bytes) for a fragment/bg/eot tilebuffer (`32x32` default).
    pub fn push_shared_tilebuffer(
        &mut self,
        layout: UscSharedLayout,
        samples: u8,
        sample_stride_bytes: u8,
        bytes_per_threadgroup: u32,
    ) -> Result<(), DescError> {
        if !matches!(samples, 1 | 2 | 4) {
            return Err(DescError::InvalidSampleCount(samples));
        }
        if (sample_stride_bytes & 7) != 0 || sample_stride_bytes / 8 > 15 {
            return Err(DescError::FieldOverflow {
                field: "usc_shared.sample_stride",
                value: u64::from(sample_stride_bytes),
            });
        }
        let groups = encode_groups("usc_shared.bytes", bytes_per_threadgroup, 256, 8)?;
        let word = 0x4du32
            | (1 << 8)
            | (u32::from(layout as u8) << 10)
            | (samples.trailing_zeros() << 16)
            | (u32::from(sample_stride_bytes / 8) << 20)
            | (groups << 24);
        self.bytes.extend_from_slice(&word.to_le_bytes());
        Ok(())
    }

    /// Emits `USC Shader` (`0x0d`, 6 bytes). `unk_2` is `2` for fragment, `3` for vertex/compute, `0` for bg/eot.
    pub fn push_shader(&mut self, code_offset: u32, loads_varyings: bool, unk_2: u8) -> Result<(), DescError> {
        if unk_2 > 0x3f {
            return Err(DescError::FieldOverflow { field: "usc_shader.unk_2", value: u64::from(unk_2) });
        }
        let hdr = 0x0du16 | (u16::from(loads_varyings) << 8) | (u16::from(unk_2) << 10);
        self.bytes.extend_from_slice(&hdr.to_le_bytes());
        self.bytes.extend_from_slice(&code_offset.to_le_bytes());
        Ok(())
    }

    /// Emits `USC Registers` (`0x8d`, 4 bytes). `unk_1` is `1` for fragment shaders; `unk_4` is `1` for linked VS/FS.
    pub fn push_registers(&mut self, register_count: u16, is_fragment: bool, spill_size: u8, unk_4: u8) -> Result<(), DescError> {
        if spill_size > 0xf {
            return Err(DescError::FieldOverflow { field: "usc_regs.spill_size", value: u64::from(spill_size) });
        }
        let groups = encode_groups("usc_regs.count", u32::from(register_count), 8, 5)?;
        let word = 0x8du32
            | (groups << 8)
            | (u32::from(is_fragment) << 13)
            | (u32::from(spill_size) << 18)
            | (u32::from(unk_4) << 24);
        self.bytes.extend_from_slice(&word.to_le_bytes());
        Ok(())
    }

    /// Emits `USC Fragment Properties` (`0x58`, 4 bytes).
    pub fn push_fragment_properties(&mut self, early_z_testing: bool) {
        let word = 0x58u32
            | (u32::from(early_z_testing) << 8)
            | (1 << 9)
            | (0xf << 12)
            | (0x2 << 16);
        self.bytes.extend_from_slice(&word.to_le_bytes());
    }

    /// Terminates the USC control stream with `USC No Preshader` (`[0x88, 0x00]`).
    pub fn finish_no_preshader(mut self) -> Vec<u8> {
        self.bytes.extend_from_slice(&[0x88, 0x00]);
        self.bytes
    }

    /// Terminates the USC control stream with `USC Preshader` (`0x38`, 8 bytes).
    pub fn finish_preshader(mut self, preshader_offset: u32) -> Vec<u8> {
        self.bytes.extend_from_slice(&(0x38u32 | (0xc08000u32 << 8)).to_le_bytes());
        self.bytes.extend_from_slice(&preshader_offset.to_le_bytes());
        self.bytes
    }
}

// ============================================================================
// VDM (Vertex Data Master) Control Stream
// ============================================================================

/// `VDM Block Type` (`cmdbuf.xml` `enum VDM Block Type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VdmBlockType {
    PppStateUpdate = 0,
    Barrier = 1,
    VdmStateUpdate = 2,
    IndexList = 3,
    StreamLink = 4,
    Tessellate = 5,
    StreamTerminate = 6,
}

/// Hardware primitive topology (`cmdbuf.xml` `enum Primitive`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PrimitiveTopology {
    Points = 0,
    Lines = 1,
    LineStrip = 3,
    LineLoop = 5,
    TriangleList = 6,
    TriangleStrip = 9,
    TriangleFan = 11,
    Quads = 14,
    QuadStrip = 15,
}

/// Hardware index element width (`cmdbuf.xml` `enum Index size`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexSize {
    U8 = 0,
    U16 = 1,
    U32 = 2,
}

/// `VDM State Update` packet fields (`cmdbuf.xml` lines 776-862).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VdmStateDesc {
    pub restart_index: Option<u32>,
    pub vertex_shader_counts: Option<ResourceCounts>,
    /// Vertex `USC` stream offset relative to `shader_base` (64-byte aligned).
    pub vertex_shader_usc_offset: Option<u32>,
    pub vertex_outputs_1: Option<u8>,
    pub vertex_outputs_2: Option<u8>,
    /// Flat shading vertex (`0..=2`), rasterizer discard flags, primitive ID generation.
    pub flat_shading_vertex: Option<u8>,
    pub rasterizer_discard: bool,
    pub generate_primitive_id: bool,
}

/// `VDM` control-stream builder (`cmdbuf.xml` lines 739-995).
#[derive(Clone, Debug, Default)]
pub struct VdmStreamBuilder {
    words: Vec<u32>,
}

impl VdmStreamBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Emits `PPP State` (`block = 0`, 8 bytes): points to a `PPPStateRecord` in GPU memory.
    pub fn push_ppp_state(&mut self, ppp_state_gpu_va: u64, size_words: u8) -> Result<(), DescError> {
        check_aligned_va(ppp_state_gpu_va, 3)?;
        if ppp_state_gpu_va >= (1u64 << 40) {
            return Err(DescError::AddressOutOfAperture(ppp_state_gpu_va));
        }
        let w0 = ((ppp_state_gpu_va >> 32) as u32 & 0xff)
            | (u32::from(size_words) << 8)
            | ((VdmBlockType::PppStateUpdate as u32) << 29);
        self.words.push(w0);
        self.words.push(ppp_state_gpu_va as u32);
        Ok(())
    }

    /// Emits `VDM State Update` (`block = 2`), padded to an 8-byte packet boundary (`decode.c`).
    pub fn push_vdm_state(&mut self, state: &VdmStateDesc) -> Result<(), DescError> {
        let start = self.words.len();
        let mut hdr = (VdmBlockType::VdmStateUpdate as u32) << 29;
        let has_outputs = state.vertex_outputs_1.is_some() || state.vertex_outputs_2.is_some();
        if state.restart_index.is_some() { hdr |= 1 << 0; }
        if state.vertex_shader_counts.is_some() { hdr |= 1 << 1; }
        if state.vertex_shader_usc_offset.is_some() { hdr |= 1 << 2; }
        if has_outputs { hdr |= 1 << 3; }
        if state.flat_shading_vertex.is_some() { hdr |= 1 << 5; }

        self.words.push(hdr);
        if let Some(restart) = state.restart_index {
            self.words.push(restart);
        }
        if let Some(counts) = &state.vertex_shader_counts {
            self.words.push(counts.encode_word()? & 0xffff);
        }
        if let Some(usc) = state.vertex_shader_usc_offset {
            if (usc & 0x3f) != 0 {
                return Err(DescError::UnalignedAddress(u64::from(usc)));
            }
            self.words.push(usc);
        }
        if has_outputs {
            let o1 = u32::from(state.vertex_outputs_1.unwrap_or(0));
            let o2 = u32::from(state.vertex_outputs_2.unwrap_or(o1 as u8));
            self.words.push(o1 | (o2 << 8));
        }
        if let Some(vtx) = state.flat_shading_vertex {
            if vtx > 2 {
                return Err(DescError::FieldOverflow { field: "vdm.flat_shading_vertex", value: u64::from(vtx) });
            }
            let unk = u32::from(vtx)
                | (u32::from(state.rasterizer_discard) << 4)
                | (u32::from(state.rasterizer_discard) << 5)
                | (u32::from(state.generate_primitive_id) << 6);
            self.words.push(unk);
        }
        if ((self.words.len() - start) & 1) != 0 {
            self.words.push(0);
        }
        Ok(())
    }

    /// Emits a non-indexed direct `Index List` draw packet (`block = 3`).
    pub fn push_draw(
        &mut self,
        topology: PrimitiveTopology,
        vertex_count: u32,
        instance_count: u32,
        start_vertex: u32,
    ) {
        let hdr = (u32::from(topology as u8) << 8)
            | (1 << 22) // Index count present
            | (1 << 23) // Instance count present
            | (1 << 24) // Start present
            | ((VdmBlockType::IndexList as u32) << 29);
        self.words.extend_from_slice(&[hdr, vertex_count, instance_count, start_vertex]);
    }

    /// Emits an indexed direct `Index List` draw packet (`block = 3`).
    pub fn push_index_list(
        &mut self,
        topology: PrimitiveTopology,
        index_size: IndexSize,
        index_buffer_va: u64,
        index_buffer_size_bytes: u32,
        index_count: u32,
        instance_count: u32,
        index_bias: u32,
        restart_enable: bool,
    ) -> Result<(), DescError> {
        check_aligned_va(index_buffer_va, 3)?;
        if index_buffer_va >= (1u64 << 40) {
            return Err(DescError::AddressOutOfAperture(index_buffer_va));
        }
        let hdr = ((index_buffer_va >> 32) as u32 & 0xff)
            | (u32::from(topology as u8) << 8)
            | (u32::from(restart_enable) << 16)
            | (u32::from(index_size as u8) << 17)
            | (1 << 20) // Index buffer size present
            | (1 << 21) // Index buffer present
            | (1 << 22) // Index count present
            | (1 << 23) // Instance count present
            | (1 << 24) // Start present
            | ((VdmBlockType::IndexList as u32) << 29);
        let aligned_size = index_buffer_size_bytes.next_multiple_of(4);
        self.words.extend_from_slice(&[
            hdr,
            index_buffer_va as u32,
            index_count,
            instance_count,
            index_bias,
            aligned_size >> 2,
        ]);
        Ok(())
    }

    /// Emits `VDM Barrier` (`block = 1`), matching `agx_vdm_barrier` (`libagx_dgc.h`).
    pub fn push_barrier(&mut self, usc_cache_inval: bool, returns: bool) {
        let word = (u32::from(usc_cache_inval) << 3)
            | (1 << 5)
            | (1 << 6)
            | (1 << 8)
            | (1 << 11)
            | (1 << 20)
            | (u32::from(returns) << 27)
            | ((VdmBlockType::Barrier as u32) << 29);
        self.words.push(word);
    }

    /// Ends the stream with `VDM Stream Link` (`block = 4`, 8 bytes).
    pub fn finish_with_link(mut self, next_stream_va: u64, with_return: bool) -> Result<Vec<u8>, DescError> {
        check_aligned_va(next_stream_va, 7)?;
        if next_stream_va >= (1u64 << 40) {
            return Err(DescError::AddressOutOfAperture(next_stream_va));
        }
        let w0 = ((next_stream_va >> 32) as u32 & 0xff)
            | (u32::from(with_return) << 28)
            | ((VdmBlockType::StreamLink as u32) << 29);
        self.words.push(w0);
        self.words.push(next_stream_va as u32);
        Ok(words_to_le_bytes(&self.words))
    }

    /// Ends the stream with `VDM Stream Terminate` (`block = 6`, 32 bytes per `cmdbuf.xml`).
    pub fn finish_bytes(mut self) -> Vec<u8> {
        self.words.push((VdmBlockType::StreamTerminate as u32) << 29);
        self.words.extend_from_slice(&[0; 7]);
        words_to_le_bytes(&self.words)
    }
}

// ============================================================================
// CDM (Compute Data Master) Control Stream
// ============================================================================

/// `CDM Block Type` (`cmdbuf.xml` `enum CDM Block Type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CdmBlockType {
    Launch = 0,
    StreamLink = 1,
    StreamTerminate = 2,
    Barrier = 3,
    StreamReturn = 4,
}

/// `CDM Mode` (`cmdbuf.xml` `enum CDM Mode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CdmMode {
    Direct = 0,
    IndirectGlobal = 1,
    IndirectLocal = 2,
}

/// Compute dispatch parameters for `CDM Launch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CdmLaunchDesc {
    pub counts: ResourceCounts,
    /// Compute `USC` stream offset relative to `shader_base` (64-byte aligned).
    pub usc_offset: u32,
    pub mode: CdmMode,
    pub global_size: [u32; 3],
    pub local_size: [u32; 3],
    pub indirect_va: u64,
    /// Emit 8-byte `CDM Unk G14X` word (multi-cluster G14X/G16X+; `false` on single-cluster G16G).
    pub emit_unk_g14x: bool,
}

/// `CDM` control-stream builder (`cmdbuf.xml` lines 999-1097).
#[derive(Clone, Debug, Default)]
pub struct CdmStreamBuilder {
    words: Vec<u32>,
}

impl CdmStreamBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_launch(&mut self, launch: &CdmLaunchDesc) -> Result<(), DescError> {
        if (launch.usc_offset & 0x3f) != 0 {
            return Err(DescError::UnalignedAddress(u64::from(launch.usc_offset)));
        }
        let w0 = (launch.counts.encode_word()? & 0xffff)
            | (u32::from(launch.mode as u8) << 27)
            | ((CdmBlockType::Launch as u32) << 29);
        self.words.push(w0);
        self.words.push(launch.usc_offset);

        if launch.emit_unk_g14x {
            self.words.push(0);
            self.words.push(1 << 30);
        }

        match launch.mode {
            CdmMode::Direct => {
                self.words.extend_from_slice(&launch.global_size);
                self.words.extend_from_slice(&launch.local_size);
            }
            CdmMode::IndirectGlobal => {
                check_aligned_va(launch.indirect_va, 3)?;
                if launch.indirect_va >= (1u64 << 40) {
                    return Err(DescError::AddressOutOfAperture(launch.indirect_va));
                }
                self.words.push((launch.indirect_va >> 32) as u32 & 0xff);
                self.words.push(launch.indirect_va as u32);
                self.words.extend_from_slice(&launch.local_size);
            }
            CdmMode::IndirectLocal => {
                check_aligned_va(launch.indirect_va, 3)?;
                if launch.indirect_va >= (1u64 << 40) {
                    return Err(DescError::AddressOutOfAperture(launch.indirect_va));
                }
                self.words.push((launch.indirect_va >> 32) as u32 & 0xff);
                self.words.push(launch.indirect_va as u32);
            }
        }
        Ok(())
    }

    /// Emits `CDM Barrier` (`block = 3`, 4 bytes) with full flush/USC-invalidate flags (`libagx_dgc.h`).
    pub fn push_barrier_all(&mut self) {
        let word = 0x000f_ffffu32 | ((CdmBlockType::Barrier as u32) << 29);
        self.words.push(word);
    }

    /// Ends the stream with `CDM Stream Terminate` (`block = 2`, 8 bytes).
    pub fn finish_bytes(mut self) -> Vec<u8> {
        self.words.push((CdmBlockType::StreamTerminate as u32) << 29);
        self.words.push(0);
        words_to_le_bytes(&self.words)
    }

    pub fn current_byte_len(&self) -> usize {
        self.words.len() * 4
    }
}

fn words_to_le_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppp_record_matches_cmdbuf_xml() {
        let ppp = PppStateRecord {
            fragment_control: Some(PppFragmentControl::default()),
            depth_bias_scissor: Some(PppDepthBiasScissor::default()),
            region_clip: Some(PppRegionClip::from_pixels(1920, 1080).unwrap()),
            viewport: Some(PppViewport::from_rect(0.0, 0.0, 1920.0, 1080.0)),
            output_select: Some(PppOutputSelect { varyings: true, ..PppOutputSelect::default() }),
            varying_counts_32: Some(PppVaryingCounts { smooth: 2, flat: 0, linear: 0 }),
            varying_counts_16: Some(PppVaryingCounts::default()),
            cull: Some(PppCull::default()),
            cull_2: Some(PppCull2::default()),
            fragment_shader: Some(PppFragmentShader {
                counts: ResourceCounts {
                    uniform_regs_half: 0,
                    texture_state_regs: 1,
                    sampler_state_regs: 1,
                    extended_samplers: false,
                    preshader_regs_half: 0,
                    cf_binding_count: 1,
                },
                usc_offset: 0x100,
                cf_bindings_offset: 0x200,
                word3: 0,
            }),
            output_size: Some(6),
            ..PppStateRecord::default()
        };
        let words = ppp.encode_words().unwrap();
        let expected_hdr = PppHeaderFlags::FRAGMENT_CONTROL
            | PppHeaderFlags::DEPTH_BIAS_SCISSOR
            | PppHeaderFlags::REGION_CLIP
            | PppHeaderFlags::VIEWPORT
            | PppHeaderFlags::OUTPUT_SELECT
            | PppHeaderFlags::VARYING_COUNTS_32
            | PppHeaderFlags::VARYING_COUNTS_16
            | PppHeaderFlags::CULL
            | PppHeaderFlags::CULL_2
            | PppHeaderFlags::FRAGMENT_SHADER
            | PppHeaderFlags::OUTPUT_SIZE;
        assert_eq!(words[0], expected_hdr);
        assert_eq!(words[1], (1 << 9) | (1 << 16)); // Fragment control: unk_1 | scissor_enable
        assert_eq!(words[2], 0); // Depth bias/scissor
        assert_eq!(words[3], (60 - 1) | (1 << 31)); // Region clip X: max_x-1=59, enable=1
        assert_eq!(words[4], 34 - 1); // Region clip Y: max_y-1=33
        assert_eq!(words[5], 0); // Viewport control
        // Viewport: Translate X, Scale X, Translate Y, Scale Y, Translate Z, Scale Z
        assert_eq!(words[6..12], [960.0f32, 960.0, 540.0, 540.0, 0.0, 1.0].map(f32::to_bits));
        assert_eq!(words[12], 1 << 16); // Output select: varyings
        assert_eq!(words[13], 2); // Varying counts 32: 2 smooth
        assert_eq!(words[14], 0); // Varying counts 16
        assert_eq!(words[16], (1 << 5)); // Cull 2: clamp_w
        assert_eq!(words[18], 0x100); // Fragment shader word 1
        assert_eq!(words[19], 0x200); // Fragment shader word 2
        assert_eq!(words[21], 6); // Output size
        assert_eq!(words.len(), 22);
    }

    #[test]
    fn usc_stream_encodes_exact_tags_and_addresses() {
        let mut usc = UscStreamBuilder::new();
        usc.push_uniform(4, 8, 0x1000_0040).unwrap();
        usc.push_texture(0, 1, 0x1000_0100).unwrap();
        usc.push_sampler(0, 1, 0x1000_0200).unwrap();
        usc.push_shared_vertex_compute(0).unwrap();
        usc.push_shader(0x400, true, 2).unwrap();
        usc.push_registers(8, true, 0, 1).unwrap();
        usc.push_fragment_properties(true);
        let bytes = usc.finish_no_preshader();
        // 8 + 8 + 8 + 4 + 6 + 4 + 4 + 2 = 44 bytes
        assert_eq!(bytes.len(), 44);
        assert_eq!(bytes[0], 0x1d); // Uniform
        assert_eq!(bytes[8], 0xdd); // Texture
        assert_eq!(bytes[16], 0x9d); // Sampler
        assert_eq!(bytes[24], 0x4d); // Shared
        assert_eq!(bytes[28], 0x0d); // Shader
        assert_eq!(&bytes[30..34], &0x400u32.to_le_bytes());
        assert_eq!(bytes[34], 0x8d); // Registers
        assert_eq!(bytes[38], 0x58); // Fragment properties
        assert_eq!(&bytes[42..44], &[0x88, 0x00]); // No preshader
    }

    #[test]
    fn vdm_and_cdm_streams_match_cmdbuf_xml() {
        let mut vdm = VdmStreamBuilder::new();
        vdm.push_ppp_state(0x5000_0000, 22).unwrap();
        vdm.push_vdm_state(&VdmStateDesc {
            vertex_shader_counts: Some(ResourceCounts {
                uniform_regs_half: 8,
                ..ResourceCounts::default()
            }),
            vertex_shader_usc_offset: Some(0x80),
            vertex_outputs_1: Some(6),
            vertex_outputs_2: Some(6),
            flat_shading_vertex: Some(0),
            ..VdmStateDesc::default()
        })
        .unwrap();
        vdm.push_draw(PrimitiveTopology::TriangleStrip, 4, 1, 0);
        let bytes = vdm.finish_bytes();
        let words: Vec<u32> = bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        assert_eq!(words[0], (22 << 8) | (0 << 29)); // PPP State Update (block 0)
        assert_eq!(words[1], 0x5000_0000);
        assert_eq!(words[2], 0b10_1110 | (2 << 29)); // VDM State Update (block 2)
        // VDM State padded to 8 bytes: hdr + word0 + word1 + outputs + unk + pad = 6 words
        assert_eq!(words[7], 0);
        // Draw: TriangleStrip=9, count+instances+start present, block=3
        assert_eq!(words[8], (9 << 8) | (1 << 22) | (1 << 23) | (1 << 24) | (3 << 29));
        assert_eq!(&words[9..12], &[4, 1, 0]);
        // Stream Terminate: block=6, 8 words (32 bytes)
        assert_eq!(words[12], 6 << 29);
        assert_eq!(&words[13..20], &[0; 7]);

        let mut cdm = CdmStreamBuilder::new();
        cdm.push_launch(&CdmLaunchDesc {
            counts: ResourceCounts { uniform_regs_half: 12, ..ResourceCounts::default() },
            usc_offset: 0x100,
            mode: CdmMode::Direct,
            global_size: [1920, 1080, 1],
            local_size: [16, 16, 1],
            indirect_va: 0,
            emit_unk_g14x: false,
        })
        .unwrap();
        cdm.push_barrier_all();
        let cbytes = cdm.finish_bytes();
        let cwords: Vec<u32> = cbytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        assert_eq!(cwords[1], 0x100);
        assert_eq!(&cwords[2..5], &[1920, 1080, 1]);
        assert_eq!(&cwords[5..8], &[16, 16, 1]);
        assert_eq!(cwords[8], 0x000f_ffff | (3 << 29)); // Barrier
        assert_eq!(cwords[9], 2 << 29); // Stream Terminate
        assert_eq!(cwords[10], 0);

        // Odd-word barrier (1 word) followed by 5-word VDM State still pads packet to 6 words.
        let mut odd_vdm = VdmStreamBuilder::new();
        odd_vdm.push_barrier(true, false);
        odd_vdm
            .push_vdm_state(&VdmStateDesc {
                vertex_shader_counts: Some(ResourceCounts::default()),
                vertex_shader_usc_offset: Some(0x80),
                vertex_outputs_1: Some(6),
                vertex_outputs_2: Some(6),
                flat_shading_vertex: Some(0),
                ..VdmStateDesc::default()
            })
            .unwrap();
        // 1 (barrier) + 6 (padded vdm_state) + 8 (terminate) = 15 words = 60 bytes
        assert_eq!(odd_vdm.finish_bytes().len(), 60);
    }
}
