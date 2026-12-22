//! The 3D engine's methods and their encoder, `Push3d`.
//!
//! The numbers are the 3D class's own, transcribed from its public class header for
//! Blackwell B (`0xCE97`). Blackwell A (`0xCD97`) and Ada A (`0xC997`) give every method and
//! field used here the same number, so one table serves the three classes
//! `regs::THREED_CLASSES` lists (`threed_method_offsets_match_header_literals` pins each).
//!
//! `Push3d` writes methods on subchannel 0 into a `PushBuf`; `NvDevice::submit_3d` (channel 0)
//! and `submit_3d_on` (a domain's channel) send it. Nothing here touches the device: an
//! encoder call costs its method words and nothing else.
//!
//! Hardware state and layout requirements follow `nvidia.gb202-compute-3d` section 3.
//! The model and the hardware consume these same methods.

use crate::pushbuf::{PushBuf, SUBCH_3D};
use crate::surface::{Surface3d, SurfaceLayout};
use crate::GpuPtr;

// --- Vertex streams' sizes (these classes bound a stream by its size, not by a limit address) ---
pub const fn nvce97_set_vertex_stream_size_a(j: u32) -> u32 {
    0x0600 + j * 8
}
pub const fn nvce97_set_vertex_stream_size_b(j: u32) -> u32 {
    0x0604 + j * 8
}

// --- Colour target `j`: nine words from `_A` on ---
pub const fn nvce97_set_color_target_a(j: u32) -> u32 {
    0x0800 + j * 64
}
pub const fn nvce97_set_color_target_b(j: u32) -> u32 {
    0x0804 + j * 64
}
/// In pitch layout this takes the row pitch in bytes; in block-linear, the row in texels.
pub const fn nvce97_set_color_target_width(j: u32) -> u32 {
    0x0808 + j * 64
}
pub const fn nvce97_set_color_target_height(j: u32) -> u32 {
    0x080C + j * 64
}
pub const fn nvce97_set_color_target_format(j: u32) -> u32 {
    0x0810 + j * 64
}
pub const fn nvce97_set_color_target_memory(j: u32) -> u32 {
    0x0814 + j * 64
}
pub const fn nvce97_set_color_target_third_dimension(j: u32) -> u32 {
    0x0818 + j * 64
}
pub const fn nvce97_set_color_target_array_pitch(j: u32) -> u32 {
    0x081C + j * 64
}
pub const fn nvce97_set_color_target_layer(j: u32) -> u32 {
    0x0820 + j * 64
}
pub const NVCE97_CT_FORMAT_DISABLED: u32 = 0x00;
pub const NVCE97_CT_FORMAT_RF32_GF32_BF32_AF32: u32 = 0xC0;
pub const NVCE97_CT_FORMAT_RF16_GF16_BF16_AF16: u32 = 0xCA;
pub const NVCE97_CT_FORMAT_A8R8G8B8: u32 = 0xCF;
pub const NVCE97_CT_FORMAT_A8B8G8R8: u32 = 0xD5;
/// `SET_COLOR_TARGET_MEMORY`: block height in bits 7:4 (log2 GOBs), layout in bit 12.
pub const NVCE97_CT_MEMORY_BLOCK_HEIGHT_SHIFT: u32 = 4;
pub const NVCE97_CT_MEMORY_LAYOUT_PITCH: u32 = 1 << 12;

// --- Viewport `j` ---
pub const fn nvce97_set_viewport_scale_x(j: u32) -> u32 {
    0x0A00 + j * 32
}
pub const fn nvce97_set_viewport_scale_y(j: u32) -> u32 {
    0x0A04 + j * 32
}
pub const fn nvce97_set_viewport_scale_z(j: u32) -> u32 {
    0x0A08 + j * 32
}
pub const fn nvce97_set_viewport_offset_x(j: u32) -> u32 {
    0x0A0C + j * 32
}
pub const fn nvce97_set_viewport_offset_y(j: u32) -> u32 {
    0x0A10 + j * 32
}
pub const fn nvce97_set_viewport_offset_z(j: u32) -> u32 {
    0x0A14 + j * 32
}
/// `X0` in bits 15:0, `WIDTH` in 31:16 (and `Y0`, `HEIGHT`).
pub const fn nvce97_set_viewport_clip_horizontal(j: u32) -> u32 {
    0x0C00 + j * 16
}
pub const fn nvce97_set_viewport_clip_vertical(j: u32) -> u32 {
    0x0C04 + j * 16
}
pub const fn nvce97_set_viewport_clip_min_z(j: u32) -> u32 {
    0x0C08 + j * 16
}
pub const fn nvce97_set_viewport_clip_max_z(j: u32) -> u32 {
    0x0C0C + j * 16
}

// --- Clears ---
/// `XMIN` in bits 15:0, `XMAX` in 31:16 (and `YMIN`, `YMAX`).
pub const NVCE97_SET_CLEAR_RECT_HORIZONTAL: u32 = 0x0D6C;
pub const NVCE97_SET_CLEAR_RECT_VERTICAL: u32 = 0x0D70;
pub const fn nvce97_set_color_clear_value(i: u32) -> u32 {
    0x0D80 + i * 4
}
pub const NVCE97_SET_Z_CLEAR_VALUE: u32 = 0x0D90;
pub const NVCE97_SET_CLEAR_SURFACE_CONTROL: u32 = 0x10F8;
pub const NVCE97_CLEAR_SURFACE_CONTROL_USE_CLEAR_RECT: u32 = 1 << 4;
pub const NVCE97_CLEAR_SURFACE_CONTROL_USE_SCISSOR0: u32 = 1 << 8;
pub const NVCE97_CLEAR_SURFACE_CONTROL_USE_VIEWPORT_CLIP0: u32 = 1 << 12;
pub const NVCE97_CLEAR_SURFACE: u32 = 0x19D0;
pub const NVCE97_CLEAR_SURFACE_Z_ENABLE: u32 = 1 << 0;
pub const NVCE97_CLEAR_SURFACE_STENCIL_ENABLE: u32 = 1 << 1;
pub const NVCE97_CLEAR_SURFACE_R_ENABLE: u32 = 1 << 2;
pub const NVCE97_CLEAR_SURFACE_G_ENABLE: u32 = 1 << 3;
pub const NVCE97_CLEAR_SURFACE_B_ENABLE: u32 = 1 << 4;
pub const NVCE97_CLEAR_SURFACE_A_ENABLE: u32 = 1 << 5;
/// Which of `SET_CT_SELECT`'s targets, in bits 9:6.
pub const NVCE97_CLEAR_SURFACE_MRT_SELECT_SHIFT: u32 = 6;

// --- Draws ---
pub const NVCE97_SET_PRIMITIVE_TOPOLOGY_CONTROL: u32 = 0x1948;
pub const NVCE97_SET_PRIMITIVE_TOPOLOGY: u32 = 0x1970;
/// With separate topology the low four bits are zero. `INSTANCE_ID` in 6:5 (first,
/// subsequent or unchanged), `INSTANCE_ITERATE_ENABLE` in bit 9 (draw `SET_DRAW_CONTROL_B`
/// instances, ids from the first).
pub const NVCE97_SET_DRAW_CONTROL_A: u32 = 0x0260;
/// The instance count of an iterated draw.
pub const NVCE97_SET_DRAW_CONTROL_B: u32 = 0x0264;
/// The first index, then the count, of an indexed draw: the `_B` word draws.
pub const NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_A: u32 = 0x0268;
pub const NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_B: u32 = 0x026C;
/// The first vertex, then the count, of a draw of the vertex streams: the `_B` word draws.
pub const NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_A: u32 = 0x0270;
pub const NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_B: u32 = 0x0274;
pub const NVCE97_DRAW_CONTROL_A_TOPOLOGY_MASK: u32 = 0xF;
pub const NVCE97_DRAW_CONTROL_A_INSTANCE_ID_SHIFT: u32 = 5;
pub const NVCE97_DRAW_CONTROL_A_INSTANCE_ID_FIRST: u32 = 0;
pub const NVCE97_DRAW_CONTROL_A_INSTANCE_ITERATE_ENABLE: u32 = 1 << 9;
pub const NVCE97_SET_VERTEX_ARRAY_START: u32 = 0x0D74;
pub const NVCE97_DRAW_VERTEX_ARRAY: u32 = 0x0D78;
/// One word draws one instance: `START_INDEX` in bits 15:0, `COUNT` in 27:16, `TOPOLOGY` in
/// 31:28. `_FIRST` starts at the base instance, each `_SUBSEQUENT` draws the next one.
pub const NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST: u32 = 0x1214;
pub const NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_SUBSEQUENT: u32 = 0x1218;
pub const NVCE97_DRAW_INSTANCE_COUNT_SHIFT: u32 = 16;
pub const NVCE97_DRAW_INSTANCE_TOPOLOGY_SHIFT: u32 = 28;
pub const NVCE97_DRAW_INSTANCE_MAX_START: u32 = 0xFFFF;
pub const NVCE97_DRAW_INSTANCE_MAX_COUNT: u32 = 0xFFF;
pub const NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX: u32 = 0x1438;
pub const NVCE97_END: u32 = 0x1614;
pub const NVCE97_BEGIN: u32 = 0x1618;
pub const NVCE97_BEGIN_OP_TRIANGLES: u32 = 4;
/// `BEGIN.INSTANCE_ID` (bits 27:26): the next instance rather than the first.
pub const NVCE97_BEGIN_INSTANCE_ID_SUBSEQUENT: u32 = 1 << 26;
/// The index buffer's bytes: the upper 8 bits, then the lower 32.
pub const NVCE97_SET_INDEX_BUFFER_SIZE_A: u32 = 0x0238;
pub const NVCE97_SET_INDEX_BUFFER_SIZE_B: u32 = 0x023C;
/// Added to every index of an indexed draw.
pub const NVCE97_SET_GLOBAL_BASE_VERTEX_INDEX: u32 = 0x1434;
/// The index buffer's address: the upper 8 bits, then the lower 32.
pub const NVCE97_SET_INDEX_BUFFER_A: u32 = 0x17C8;
pub const NVCE97_SET_INDEX_BUFFER_B: u32 = 0x17CC;
/// `INDEX_SIZE` (bits 1:0): the bytes of one index.
pub const NVCE97_SET_INDEX_BUFFER_E: u32 = 0x17D8;
pub const NVCE97_INDEX_SIZE_TWO_BYTES: u32 = 1;
pub const NVCE97_INDEX_SIZE_FOUR_BYTES: u32 = 2;
/// The first index of a long-form indexed draw; `DRAW_INDEX_BUFFER` takes its count, between
/// `BEGIN` and `END`.
pub const NVCE97_SET_INDEX_BUFFER_F: u32 = 0x17DC;
pub const NVCE97_DRAW_INDEX_BUFFER: u32 = 0x17E0;
/// One word draws one instance from the index buffer, with the fields of
/// `DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST` (`FIRST` in bits 15:0 counts indices). The
/// method says the index size: 32-bit or 16-bit indices.
pub const NVCE97_DRAW_INDEX_BUFFER32_BEGIN_END_INSTANCE_FIRST: u32 = 0x17E4;
pub const NVCE97_DRAW_INDEX_BUFFER16_BEGIN_END_INSTANCE_FIRST: u32 = 0x17E8;
pub const NVCE97_DRAW_INDEX_BUFFER32_BEGIN_END_INSTANCE_SUBSEQUENT: u32 = 0x17F0;
pub const NVCE97_DRAW_INDEX_BUFFER16_BEGIN_END_INSTANCE_SUBSEQUENT: u32 = 0x17F4;

// --- Scissor `j`, the surface clip, the window ---
pub const fn nvce97_set_scissor_enable(j: u32) -> u32 {
    0x0E00 + j * 16
}
/// `XMIN` in bits 15:0, `XMAX` (one past the last column) in 31:16.
pub const fn nvce97_set_scissor_horizontal(j: u32) -> u32 {
    0x0E04 + j * 16
}
pub const fn nvce97_set_scissor_vertical(j: u32) -> u32 {
    0x0E08 + j * 16
}
/// `X` in bits 15:0, `WIDTH` in 31:16 (and `Y`, `HEIGHT`).
pub const NVCE97_SET_SURFACE_CLIP_HORIZONTAL: u32 = 0x0FF4;
pub const NVCE97_SET_SURFACE_CLIP_VERTICAL: u32 = 0x0FF8;
pub const NVCE97_SET_VIEWPORT_Z_CLIP: u32 = 0x0D7C;
pub const NVCE97_VIEWPORT_Z_CLIP_RANGE_ZERO_TO_POSITIVE_W: u32 = 1;
pub const NVCE97_SET_WINDOW_ORIGIN: u32 = 0x13AC;
pub const NVCE97_WINDOW_ORIGIN_MODE_UPPER_LEFT: u32 = 0;
pub const NVCE97_SET_VIEWPORT_SCALE_OFFSET: u32 = 0x192C;
pub const NVCE97_SET_VIEWPORT_CLIP_CONTROL: u32 = 0x193C;
pub const NVCE97_VIEWPORT_CLIP_CONTROL_MIN_Z_ZERO_MAX_Z_ONE: u32 = 1 << 0;
pub const NVCE97_SET_ANTI_ALIAS_ENABLE: u32 = 0x1534;
pub const NVCE97_SET_ANTI_ALIAS: u32 = 0x15D0;
pub const NVCE97_ANTI_ALIAS_SAMPLES_MODE_1X1: u32 = 0;

// --- The depth target: five words from `SET_ZT_A`, three from `SET_ZT_SIZE_A` ---
pub const NVCE97_SET_ZT_A: u32 = 0x0FE0;
pub const NVCE97_SET_ZT_B: u32 = 0x0FE4;
pub const NVCE97_SET_ZT_FORMAT: u32 = 0x0FE8;
pub const NVCE97_ZT_FORMAT_ZF32: u32 = 0x0A;
/// Block height in bits 7:4 (log2 GOBs); width and depth stay one GOB.
pub const NVCE97_SET_ZT_BLOCK_SIZE: u32 = 0x0FEC;
pub const NVCE97_ZT_BLOCK_SIZE_HEIGHT_SHIFT: u32 = 4;
pub const NVCE97_SET_ZT_ARRAY_PITCH: u32 = 0x0FF0;
/// The row in texels (the depth hardware has no block width of its own).
pub const NVCE97_SET_ZT_SIZE_A: u32 = 0x1228;
pub const NVCE97_SET_ZT_SIZE_B: u32 = 0x122C;
/// `THIRD_DIMENSION` in bits 15:0; bit 16 clear: it is the array size.
pub const NVCE97_SET_ZT_SIZE_C: u32 = 0x1230;
pub const NVCE97_SET_ZT_SELECT: u32 = 0x1538;

// --- Depth, stencil, blend, cull, colour writes ---
/// `TARGET_COUNT` in bits 3:0, then the colour target of each output, three bits each from 4.
pub const NVCE97_SET_CT_SELECT: u32 = 0x121C;
pub const NVCE97_SET_DEPTH_TEST: u32 = 0x12CC;
pub const NVCE97_SET_DEPTH_WRITE: u32 = 0x12E8;
pub const NVCE97_SET_DEPTH_FUNC: u32 = 0x130C;
pub const NVCE97_DEPTH_FUNC_OGL_NEVER: u32 = 0x0200;
pub const NVCE97_SET_BLEND_STATE_PER_TARGET: u32 = 0x12E4;
/// The seven blend equation methods of target zero, at a stride of 32 bytes.
pub const NVCE97_SET_BLEND_SEPARATE_FOR_ALPHA: u32 = 0x1E00;
pub const NVCE97_SET_BLEND_COLOR_OP: u32 = 0x1E04;
pub const NVCE97_SET_BLEND_COLOR_SOURCE_COEFF: u32 = 0x1E08;
pub const NVCE97_SET_BLEND_COLOR_DEST_COEFF: u32 = 0x1E0C;
pub const NVCE97_SET_BLEND_ALPHA_OP: u32 = 0x1E10;
pub const NVCE97_SET_BLEND_ALPHA_SOURCE_COEFF: u32 = 0x1E14;
pub const NVCE97_SET_BLEND_ALPHA_DEST_COEFF: u32 = 0x1E18;
pub const fn nvce97_set_blend_per_target(i: u32) -> u32 {
    NVCE97_SET_BLEND_SEPARATE_FOR_ALPHA + i * 32
}
pub const fn nvce97_set_blend(i: u32) -> u32 {
    0x1360 + i * 4
}
pub const NVCE97_SET_STENCIL_TEST: u32 = 0x1380;
pub const NVCE97_OGL_SET_CULL: u32 = 0x1918;
pub const NVCE97_OGL_SET_FRONT_FACE: u32 = 0x191C;
pub const NVCE97_OGL_FRONT_FACE_CW: u32 = 0x0900;
pub const NVCE97_OGL_FRONT_FACE_CCW: u32 = 0x0901;
pub const NVCE97_OGL_SET_CULL_FACE: u32 = 0x1920;
pub const NVCE97_OGL_CULL_FACE_FRONT: u32 = 0x0404;
pub const NVCE97_OGL_CULL_FACE_BACK: u32 = 0x0405;
/// R in bit 0, G in bit 4, B in bit 8, A in bit 12.
pub const fn nvce97_set_ct_write(i: u32) -> u32 {
    0x1A00 + i * 4
}

// --- Vertex input ---
/// `STREAM` in bits 4:0, `SOURCE` in bit 6, `OFFSET` in 20:7, `COMPONENT_BIT_WIDTHS` in 26:21,
/// `NUMERICAL_TYPE` in 29:27.
pub const fn nvce97_set_vertex_attribute_a(i: u32) -> u32 {
    0x1160 + i * 4
}
pub const fn nvce97_set_vertex_attribute_b(i: u32) -> u32 {
    0x11A0 + i * 4
}
pub const NVCE97_VERTEX_ATTRIBUTE_SOURCE_INACTIVE: u32 = 1 << 6;
pub const NVCE97_VERTEX_ATTRIBUTE_OFFSET_SHIFT: u32 = 7;
pub const NVCE97_VERTEX_ATTRIBUTE_WIDTHS_SHIFT: u32 = 21;
pub const NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32_A32: u32 = 0x01;
pub const NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32: u32 = 0x02;
pub const NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32: u32 = 0x04;
pub const NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32: u32 = 0x12;
pub const NVCE97_VERTEX_ATTRIBUTE_TYPE_SHIFT: u32 = 27;
pub const NVCE97_VERTEX_ATTRIBUTE_TYPE_NUM_FLOAT: u32 = 7;
pub const fn nvce97_set_vertex_stream_instance_a(i: u32) -> u32 {
    0x1880 + i * 4
}
/// Four words: format (`STRIDE` in bits 11:0, `ENABLE` in bit 12), address upper and lower,
/// frequency.
pub const fn nvce97_set_vertex_stream_a_format(j: u32) -> u32 {
    0x1C00 + j * 16
}
pub const fn nvce97_set_vertex_stream_a_location_a(j: u32) -> u32 {
    0x1C04 + j * 16
}
pub const fn nvce97_set_vertex_stream_a_location_b(j: u32) -> u32 {
    0x1C08 + j * 16
}
pub const fn nvce97_set_vertex_stream_a_frequency(j: u32) -> u32 {
    0x1C0C + j * 16
}
pub const NVCE97_VERTEX_STREAM_FORMAT_ENABLE: u32 = 1 << 12;
pub const NVCE97_VERTEX_STREAM_MAX_STRIDE: u32 = 0xFFF;
/// Vertex attributes and vertex streams the class has.
pub const NVCE97_VERTEX_ATTRIBUTES: u32 = 32;
pub const NVCE97_VERTEX_STREAMS: u32 = 32;
pub const NVCE97_INACTIVE_R32_FLOAT: u32 = NVCE97_VERTEX_ATTRIBUTE_SOURCE_INACTIVE
    | NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32 << NVCE97_VERTEX_ATTRIBUTE_WIDTHS_SHIFT
    | NVCE97_VERTEX_ATTRIBUTE_TYPE_NUM_FLOAT << NVCE97_VERTEX_ATTRIBUTE_TYPE_SHIFT;

pub(crate) const NVCE97_FLUSH_PENDING_WRITES: u32 = 0x1144;
pub(crate) const NVCA6F_WFI: u32 = 0x0078;

// --- Texture pools: address upper, lower, last index ---
pub const NVCE97_SET_TEX_SAMPLER_POOL_A: u32 = 0x155C;
pub const NVCE97_SET_TEX_SAMPLER_POOL_B: u32 = 0x1560;
pub const NVCE97_SET_TEX_SAMPLER_POOL_C: u32 = 0x1564;
pub const NVCE97_SET_TEX_HEADER_POOL_A: u32 = 0x1574;
pub const NVCE97_SET_TEX_HEADER_POOL_B: u32 = 0x1578;
pub const NVCE97_SET_TEX_HEADER_POOL_C: u32 = 0x157C;
pub(crate) const NVCE97_INVALIDATE_TEXTURE_HEADER_CACHE_NO_WFI: u32 = 0x1428;
pub(crate) const NVCE97_INVALIDATE_SAMPLER_CACHE_NO_WFI: u32 = 0x1424;
pub(crate) const NVCE97_INVALIDATE_TEXTURE_DATA_CACHE_NO_WFI: u32 = 0x1288;

// --- Stage programs: pipeline slot `j` holds the stage of type `j` ---
/// `ENABLE` in bit 0, `TYPE` in bits 7:4.
pub const fn nvce97_set_pipeline_shader(j: u32) -> u32 {
    0x2000 + j * 64
}
pub const fn nvce97_set_pipeline_register_count(j: u32) -> u32 {
    0x200C + j * 64
}
pub const fn nvce97_set_pipeline_binding(j: u32) -> u32 {
    0x2010 + j * 64
}
pub const fn nvce97_set_pipeline_program_address_a(j: u32) -> u32 {
    0x2014 + j * 64
}
pub const fn nvce97_set_pipeline_program_address_b(j: u32) -> u32 {
    0x2018 + j * 64
}
pub const fn nvce97_set_pipeline_program_prefetch(j: u32) -> u32 {
    0x201C + j * 64
}
pub const NVCE97_PIPELINE_SHADER_ENABLE: u32 = 1 << 0;
pub const NVCE97_PIPELINE_SHADER_TYPE_SHIFT: u32 = 4;
pub const NVCE97_PIPELINE_SHADER_TYPE_VERTEX: u32 = 1;
pub const NVCE97_PIPELINE_SHADER_TYPE_PIXEL: u32 = 5;
/// Pipeline slots (stage types 0..=5).
pub const NVCE97_PIPELINE_SLOTS: u32 = 6;

// --- Constant buffers: selector (size, address upper, lower), then a bind per group ---
pub const NVCE97_SET_CONSTANT_BUFFER_SELECTOR_A: u32 = 0x2380;
pub const NVCE97_SET_CONSTANT_BUFFER_SELECTOR_B: u32 = 0x2384;
pub const NVCE97_SET_CONSTANT_BUFFER_SELECTOR_C: u32 = 0x2388;
/// The 17-bit selector accepts 256-byte multiples up to 64 KiB.
pub const NVCE97_CONSTANT_BUFFER_MAX_SIZE: u32 = 0x1_0000;
/// `VALID` in bit 0, `SHADER_SLOT` in bits 8:4.
pub const fn nvce97_bind_group_constant_buffer(j: u32) -> u32 {
    0x2410 + j * 32
}
pub const NVCE97_BIND_GROUP_CONSTANT_BUFFER_VALID: u32 = 1 << 0;
/// The binding groups of the vertex and the fragment stage (five groups, in stage order).
pub const NVCE97_BIND_GROUP_VERTEX: u32 = 0;
pub const NVCE97_BIND_GROUP_FRAGMENT: u32 = 4;
pub const NVCE97_BIND_GROUPS: u32 = 5;

/// Colour targets the class has.
pub const NVCE97_COLOR_TARGETS: u32 = 8;

/// `SET_CT_SELECT` for `count` outputs, output `i` going to colour target `i`.
pub const fn ct_select(count: u32) -> u32 {
    let mut v = count & 0xF;
    let mut i = 0;
    while i < NVCE97_COLOR_TARGETS {
        v |= i << (4 + 3 * i);
        i += 1;
    }
    v
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cull {
    None,
    Front,
    Back,
}

/// A depth comparison, in the class's numbering from `NEVER`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compare {
    Never = 0,
    Less = 1,
    Equal = 2,
    LessEqual = 3,
    Greater = 4,
    NotEqual = 5,
    GreaterEqual = 6,
    Always = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendOp {
    Add = 0x8006,
    Min = 0x8007,
    Max = 0x8008,
    Subtract = 0x800A,
    ReverseSubtract = 0x800B,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendFactor {
    Zero = 0x4000,
    One = 0x4001,
    SrcColor = 0x4300,
    OneMinusSrcColor = 0x4301,
    SrcAlpha = 0x4302,
    OneMinusSrcAlpha = 0x4303,
    DstAlpha = 0x4304,
    OneMinusDstAlpha = 0x4305,
    DstColor = 0x4306,
    OneMinusDstColor = 0x4307,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blend {
    pub color_op: BlendOp,
    pub src_color: BlendFactor,
    pub dst_color: BlendFactor,
    pub alpha_op: BlendOp,
    pub src_alpha: BlendFactor,
    pub dst_alpha: BlendFactor,
}

impl Blend {
    /// Premultiplied source over destination.
    pub const PREMUL_OVER: Blend = Blend {
        color_op: BlendOp::Add,
        src_color: BlendFactor::One,
        dst_color: BlendFactor::OneMinusSrcAlpha,
        alpha_op: BlendOp::Add,
        src_alpha: BlendFactor::One,
        dst_alpha: BlendFactor::OneMinusSrcAlpha,
    };

    /// Pure additive blending (`src + dst`, saturating to 1.0).
    pub const ADD: Blend = Blend {
        color_op: BlendOp::Add,
        src_color: BlendFactor::One,
        dst_color: BlendFactor::One,
        alpha_op: BlendOp::Add,
        src_alpha: BlendFactor::One,
        dst_alpha: BlendFactor::One,
    };

    /// Per-channel maximum blending (`max(src, dst)`).
    pub const MAX: Blend = Blend {
        color_op: BlendOp::Max,
        src_color: BlendFactor::One,
        dst_color: BlendFactor::One,
        alpha_op: BlendOp::Max,
        src_alpha: BlendFactor::One,
        dst_alpha: BlendFactor::One,
    };
}

/// Viewport `[x, y, w, h]` in pixels (depth 0..1), scissor `[x, y, w, h]`, and the per-draw
/// state of colour target 0. `color_mask`: R in bit 0, G in 1, B in 2, A in 3.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RasterState {
    pub viewport: [f32; 4],
    pub scissor: Option<[u32; 4]>,
    pub cull: Cull,
    pub depth_test: bool,
    pub depth_write: bool,
    pub depth_func: Compare,
    pub blend: Option<Blend>,
    pub color_mask: u8,
}

/// A vertex buffer: `len` bytes at `ptr`, one element every `stride` bytes, stepped per vertex
/// or per instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexStream {
    pub ptr: GpuPtr,
    pub len: u64,
    pub stride: u32,
    pub per_instance: bool,
}

/// One vertex attribute: `lanes` f32 (1..=4) at `offset` in an element of stream `stream`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexAttr {
    pub stream: u8,
    pub offset: u16,
    pub lanes: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

impl Stage {
    /// The stage's pipeline slot, which is its `SET_PIPELINE_SHADER.TYPE`.
    pub const fn pipeline_slot(self) -> u32 {
        match self {
            Stage::Vertex => NVCE97_PIPELINE_SHADER_TYPE_VERTEX,
            Stage::Fragment => NVCE97_PIPELINE_SHADER_TYPE_PIXEL,
        }
    }

    pub const fn bind_group(self) -> u32 {
        match self {
            Stage::Vertex => NVCE97_BIND_GROUP_VERTEX,
            Stage::Fragment => NVCE97_BIND_GROUP_FRAGMENT,
        }
    }
}

/// A stage program in VRAM: where its program header starts, and the registers it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageCode {
    pub addr: GpuPtr,
    pub reg_count: u32,
}

const fn hi_lo(va: u64) -> [u32; 2] {
    [(va >> 32) as u32, va as u32]
}

/// `lo` in bits 15:0, `hi` in 31:16.
const fn pack16(lo: u32, hi: u32) -> u32 {
    (lo & 0xFFFF) | (hi & 0xFFFF) << 16
}

/// Encodes 3D methods into a pushbuffer, on subchannel 0.
pub struct Push3d<'a> {
    pb: &'a mut PushBuf,
}

impl<'a> Push3d<'a> {
    pub fn new(pb: &'a mut PushBuf) -> Push3d<'a> {
        Push3d { pb }
    }

    fn m(&mut self, method: u32, data: &[u32]) {
        self.pb.inc(SUBCH_3D, method, data);
    }

    /// Bind the native object and install its substitute page for unbound streams.
    pub fn init_state_gb202(&mut self, zero_page_va: GpuPtr) {
        self.pb.set_object(SUBCH_3D, crate::regs::BLACKWELL_B);
        self.init_state();
        self.m(0x0F84, &hi_lo(zero_page_va.0)); // SET_VERTEX_STREAM_SUBSTITUTE_A/B
    }

    /// Initialize a newly bound 3D object. State survives pushbuffer boundaries.
    pub fn init_state(&mut self) {
        self.m(0x16A8, &[0x0003_0003]); // CHECK_SPH_VERSION
        self.m(0x1794, &[0x0002_0002]); // CHECK_AAM_VERSION
        self.m(0x0D94, &[1]); // SET_SHADER_CACHE_CONTROL (ICACHE_PREFETCH_ENABLE)
        self.m(0x07AC, &[1]); // SET_TEXTURE_HEADER_VERSION (V2)
        self.m(0x1234, &[0]); // SET_SAMPLER_BINDING (INDEPENDENTLY)
        self.m(0x1558, &[1]); // SET_RENDER_ENABLE_C (MODE_TRUE)
        self.m(0x194C, &[0]); // SET_WINDOW_CLIP_ENABLE (FALSE)
        self.m(0x197C, &[0]); // SET_CLIP_ID_TEST (FALSE)
        self.m(NVCE97_SET_WINDOW_ORIGIN, &[NVCE97_WINDOW_ORIGIN_MODE_UPPER_LEFT]);
        self.m(0x0DF8, &[0, 0]); // SET_WINDOW_OFFSET_X, _Y
        self.m(0x1924, &[0]); // SET_VIEWPORT_PIXEL (CENTER_AT_HALF_INTEGERS)
        self.m(NVCE97_SET_VIEWPORT_SCALE_OFFSET, &[1]);
        self.m(NVCE97_SET_VIEWPORT_Z_CLIP, &[NVCE97_VIEWPORT_Z_CLIP_RANGE_ZERO_TO_POSITIVE_W]);
        self.m(NVCE97_SET_VIEWPORT_CLIP_CONTROL, &[0x0000_0019]);
        self.m(0x0A18, &[0x6420]); // SET_VIEWPORT_COORDINATE_SWIZZLE(0): identity
        self.m(NVCE97_SET_CLEAR_SURFACE_CONTROL, &[NVCE97_CLEAR_SURFACE_CONTROL_USE_CLEAR_RECT]);
        self.m(NVCE97_SET_ANTI_ALIAS_ENABLE, &[1]);
        self.m(NVCE97_SET_ANTI_ALIAS, &[NVCE97_ANTI_ALIAS_SAMPLES_MODE_1X1]);
        self.m(0x1138, &[1]); // SET_POST_PS_INITIAL_COVERAGE
        self.m(0x113C, &[0]); // SET_FILL_VIA_TRIANGLE
        self.m(0x0DB4, &[0]); // SET_POLY_SMOOTH
        self.m(0x11F0, &[0]); // SET_OFFSET_RENDER_TARGET_INDEX
        self.m(0x0FAC, &[1]); // SET_CT_MRT_ENABLE
        self.m(0x0F90, &[1]); // SET_SINGLE_CT_WRITE_CONTROL
        self.m(0x135C, &[0]); // SET_SINGLE_ROP_CONTROL
        self.m(0x0218, &[0x10]); // ROP prefetch reads: EVICT_NORMAL
        self.m(0x10FC, &[0x10]); // ROP noninterlocked reads: EVICT_NORMAL
        self.m(0x1290, &[0x10]); // ROP interlocked reads: EVICT_NORMAL
        self.m(NVCE97_SET_CT_SELECT, &[ct_select(0)]);
        self.m(0x19E0, &[0; NVCE97_COLOR_TARGETS as usize]); // SET_COLOR_COMPRESSION(0..7)
        for j in 0..NVCE97_COLOR_TARGETS {
            self.m(nvce97_set_color_target_format(j), &[NVCE97_CT_FORMAT_DISABLED, 0]);
        }
        self.m(0x19CC, &[0]); // SET_Z_COMPRESSION
        self.m(0x111C, &[0]); // SET_STENCIL_COMPRESSION
        self.m(0x07F8, &[0]); // SET_ZT_READ_ONLY (Z/S writable)
        self.m(0x1208, &[0]); // SET_ZT_SPARSE (ENABLE_FALSE)
        self.m(0x1590, &[0x3F]); // SET_ACTIVE_ZCULL_REGION (NONE)
        self.m(0x179C, &[0]); // SET_ZT_LAYER (0)
        self.m(NVCE97_SET_DEPTH_TEST, &[0]);
        self.m(NVCE97_SET_DEPTH_WRITE, &[0]);
        self.m(NVCE97_SET_DEPTH_FUNC, &[NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::Less as u32]);
        self.m(NVCE97_SET_STENCIL_TEST, &[0]);
        self.m(0x1968, &[0]); // SET_ZCULL
        self.m(0x196C, &[0]); // SET_ZCULL_BOUNDS
        self.m(0x19BC, &[0]); // SET_DEPTH_BOUNDS_TEST
        self.m(NVCE97_SET_ZT_SELECT, &[0]);
        self.m(NVCE97_OGL_SET_CULL, &[0, NVCE97_OGL_FRONT_FACE_CCW, NVCE97_OGL_CULL_FACE_BACK]);
        self.m(0x12EC, &[0]); // SET_ALPHA_TEST
        self.m(0x2600, &[1]); // SET_COLOR_CLAMP
        self.m(0x13A8, &[0]); // SET_PS_SATURATE
        self.m(NVCE97_SET_BLEND_STATE_PER_TARGET, &[1]);
        self.m(0x19C0, &[1]); // SET_BLEND_FLOAT_OPTION
        self.m(0x0FDC, &[1]); // SET_BLEND_OPT_CONTROL
        self.m(0x1140, &[0x10]); // SET_BLEND_PER_FORMAT_ENABLE
        self.m(nvce97_set_blend(0), &[0; NVCE97_COLOR_TARGETS as usize]);
        self.m(nvce97_set_ct_write(0), &[0x1111; NVCE97_COLOR_TARGETS as usize]);
        self.m(0x15CC, &[0]); // SET_RT_LAYER
        self.m(0x077C, &[0xFF00_0000]); // SET_SHADER_LOCAL_MEMORY_WINDOW
        self.m(NVCE97_SET_PRIMITIVE_TOPOLOGY_CONTROL, &[1]);
        self.m(0x114C, &[0]); // SET_MESH_CONTROL
        for b in 0..NVCE97_VERTEX_STREAMS {
            self.m(nvce97_set_vertex_stream_a_format(b), &[0]);
        }
        for i in 0..16u32 {
            self.m(nvce97_set_scissor_enable(i), &[0]);
        }
        self.m(0x1450, &[(96 << 16) | 8, (0x1000 << 16) | 0x80]); // PS_WARP/REGISTER_WATERMARKS
        self.m(0x0360, &[0x2016_4010, 0x0000_0020]); // SET_SUBTILING_PERF_KNOB_A/B
        self.m(0x0280, &[
            0xA23E_B139, 0xFB72_EA61, 0xD950_C843, 0x88FA_C4E5,
            0x1AB3_E1B6, 0xA98F_EDC2, 0x2107_654B, 0xE053_9773,
            0x698B_ADCF, 0x7103_2547, 0xDEF0_5397, 0x5678_9ABC,
            0x0000_1234,
        ]); // SET_VARIABLE_PIXEL_RATE_SAMPLE_ORDER(0..12)
        self.m(0x0240, &[0x0003_3333; 8]); // SET_ROOT_TABLE_VISIBILITY(0..7)
        self.m(0x02D0, &[0x3F]); // SET_ROOT_TABLE_PREFETCH
        self.m(NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX, &[0]);
        for slot in 0..NVCE97_PIPELINE_SLOTS {
            self.m(nvce97_set_pipeline_shader(slot), &[slot << NVCE97_PIPELINE_SHADER_TYPE_SHIFT]);
        }
        for group in 0..NVCE97_BIND_GROUPS {
            self.m(nvce97_bind_group_constant_buffer(group), &[0]);
        }
    }

    /// Finish ROP writes before sampling the preceding pass. Keep the data in L2.
    pub fn pass_barrier(&mut self) {
        self.m(NVCE97_FLUSH_PENDING_WRITES, &[0]);
        self.m(NVCA6F_WFI, &[0]);
        self.m(NVCE97_INVALIDATE_TEXTURE_DATA_CACHE_NO_WFI, &[0]);
    }

    /// The clear rectangle is independent of the raster scissor.
    pub fn set_clear_rect(&mut self, [x, y, w, h]: [u32; 4]) {
        let end = |at: u32, len: u32| at.saturating_add(len).min(0xFFFF);
        self.m(NVCE97_SET_CLEAR_RECT_HORIZONTAL, &[pack16(x.min(0xFFFF), end(x, w)), pack16(y.min(0xFFFF), end(y, h))]);
    }

    pub fn clear_subrect(&mut self, xmin: u32, ymin: u32, xmax: u32, ymax: u32, rgba: [f32; 4]) {
        self.set_clear_rect([xmin, ymin, xmax.saturating_sub(xmin), ymax.saturating_sub(ymin)]);
        self.clear(Some((0, rgba)), None);
    }

    pub fn set_pipeline_prefetch(&mut self, stage: Stage, total_bytes: usize) {
        let slot = stage.pipeline_slot();
        let blocks = (total_bytes.div_ceil(256).min(127)) as u32;
        self.m(nvce97_set_pipeline_program_prefetch(slot), &[blocks]);
    }

    pub fn invalidate_shader_caches(&mut self) {
        self.m(0x0DA4, &[0x0000_1011]); // INVALIDATE_SHADER_CACHES_NO_WFI (CONSTANT | GLOBAL_DATA | INSTRUCTION)
    }

    pub fn invalidate_tex_caches(&mut self) {
        self.m(NVCE97_INVALIDATE_TEXTURE_HEADER_CACHE_NO_WFI, &[0]);
        self.m(NVCE97_INVALIDATE_SAMPLER_CACHE_NO_WFI, &[0]);
        self.m(NVCE97_INVALIDATE_TEXTURE_DATA_CACHE_NO_WFI, &[0]);
    }

    /// Bind up to eight colour targets and depth. The surface clip and the default
    /// clear rectangle cover their common extent.
    pub fn set_targets(&mut self, color: &[&Surface3d], depth: Option<&Surface3d>) {
        debug_assert!(color.len() <= NVCE97_COLOR_TARGETS as usize, "more colour targets than the class has");
        let color = &color[..color.len().min(NVCE97_COLOR_TARGETS as usize)];
        for (i, s) in color.iter().enumerate() {
            let [hi, lo] = hi_lo(s.ptr.0);
            let format = s.format.color_target_format().unwrap_or(NVCE97_CT_FORMAT_DISABLED);
            debug_assert!(format != NVCE97_CT_FORMAT_DISABLED, "a depth surface bound as a colour target");
            // Pitch layout: WIDTH is the row pitch in bytes. Block-linear: the row in texels,
            // and the layer's size in words.
            let (width, memory, array_pitch) = match s.layout {
                SurfaceLayout::Pitch => (s.pitch, NVCE97_CT_MEMORY_LAYOUT_PITCH, 0),
                SurfaceLayout::BlockLinear { gob_height_log2 } => (s.pitch / s.format.bytes_per_texel(), u32::from(gob_height_log2) << NVCE97_CT_MEMORY_BLOCK_HEIGHT_SHIFT, (s.byte_len() >> 2) as u32),
            };
            self.m(nvce97_set_color_target_a(i as u32), &[hi, lo, width, s.h, format, memory, 1, array_pitch, 0]);
        }
        // An MRT pass may leave additional slots active, including on another domain.
        for i in color.len() as u32..NVCE97_COLOR_TARGETS {
            self.m(nvce97_set_color_target_format(i), &[NVCE97_CT_FORMAT_DISABLED, 0]);
        }
        self.m(NVCE97_SET_CT_SELECT, &[ct_select(color.len() as u32)]);
        match depth {
            Some(d) => {
                let [hi, lo] = hi_lo(d.ptr.0);
                let block = match d.layout {
                    SurfaceLayout::BlockLinear { gob_height_log2 } => u32::from(gob_height_log2) << NVCE97_ZT_BLOCK_SIZE_HEIGHT_SHIFT,
                    SurfaceLayout::Pitch => 0,
                };
                debug_assert!(d.format.is_depth() && d.layout != SurfaceLayout::Pitch, "the depth target is a block-linear depth surface");
                self.m(NVCE97_SET_ZT_A, &[hi, lo, d.format.zt_format().unwrap_or(NVCE97_ZT_FORMAT_ZF32), block, (d.byte_len() >> 2) as u32]);
                self.m(NVCE97_SET_ZT_SIZE_A, &[d.pitch / d.format.bytes_per_texel(), d.h, 1]);
                self.m(NVCE97_SET_ZT_SELECT, &[1]);
            }
            None => self.m(NVCE97_SET_ZT_SELECT, &[0]),
        }
        let sizes = color.iter().map(|s| (s.w, s.h)).chain(depth.map(|d| (d.w, d.h)));
        let (w, h) = sizes.reduce(|a, b| (a.0.min(b.0), a.1.min(b.1))).unwrap_or((0, 0));
        self.m(NVCE97_SET_SURFACE_CLIP_HORIZONTAL, &[pack16(0, w), pack16(0, h)]);
        self.set_clear_rect([0, 0, w, h]);
    }

    /// Clears colour output `color.0` to `color.1` (R, G, B, A, all four channels) and the
    /// depth target to `depth`, inside the surface clip and clear rectangle. One
    /// `CLEAR_SURFACE` does both. At most 9 words.
    pub fn clear(&mut self, color: Option<(u8, [f32; 4])>, depth: Option<f32>) {
        let mut flags = 0;
        if let Some((output, rgba)) = color {
            self.m(nvce97_set_color_clear_value(0), &rgba.map(f32::to_bits));
            flags |= NVCE97_CLEAR_SURFACE_R_ENABLE | NVCE97_CLEAR_SURFACE_G_ENABLE | NVCE97_CLEAR_SURFACE_B_ENABLE | NVCE97_CLEAR_SURFACE_A_ENABLE;
            flags |= (u32::from(output) & 0xF) << NVCE97_CLEAR_SURFACE_MRT_SELECT_SHIFT;
        }
        if let Some(z) = depth {
            self.m(NVCE97_SET_Z_CLEAR_VALUE, &[z.to_bits()]);
            flags |= NVCE97_CLEAR_SURFACE_Z_ENABLE;
        }
        if flags != 0 {
            self.m(NVCE97_CLEAR_SURFACE, &[flags]);
        }
    }

    /// Raster scissor, culling, depth, target zero blend and write mask. A negative
    /// Y scale maps clip Y = +1 to the top of the upper-left-origin viewport.
    pub fn set_raster(&mut self, s: &RasterState) {
        let [x, y, w, h] = s.viewport;
        let scale_offset = [w * 0.5, -h * 0.5, 1.0, x + w * 0.5, y + h * 0.5, 0.0];
        self.m(nvce97_set_viewport_scale_x(0), &scale_offset.map(f32::to_bits));
        let px = |v: f32| v.clamp(0.0, 65535.0) as u32;
        // Hardware clips by an unsigned rectangle, independently of the signed scale.
        let top = if h < 0. { y + h } else { y };
        self.m(nvce97_set_viewport_clip_horizontal(0), &[pack16(px(x), px(w)), pack16(px(top), px(h.abs())), 0f32.to_bits(), 1f32.to_bits()]);
        match s.scissor {
            Some([sx, sy, sw, sh]) => {
                let end = |at: u32, len: u32| at.saturating_add(len).min(0x4000);
                self.m(nvce97_set_scissor_enable(0), &[1, pack16(sx.min(0x4000), end(sx, sw)), pack16(sy.min(0x4000), end(sy, sh))]);
            }
            None => self.m(nvce97_set_scissor_enable(0), &[0]),
        }
        let face = if s.cull == Cull::Front { NVCE97_OGL_CULL_FACE_FRONT } else { NVCE97_OGL_CULL_FACE_BACK };
        self.m(NVCE97_OGL_SET_CULL, &[u32::from(s.cull != Cull::None), NVCE97_OGL_FRONT_FACE_CCW, face]);
        self.m(NVCE97_SET_DEPTH_TEST, &[u32::from(s.depth_test)]);
        self.m(NVCE97_SET_DEPTH_WRITE, &[u32::from(s.depth_write)]);
        self.m(NVCE97_SET_DEPTH_FUNC, &[NVCE97_DEPTH_FUNC_OGL_NEVER + s.depth_func as u32]);
        self.set_target_blend(0, s.blend);
        let bit = |n: u8| u32::from(s.color_mask >> n & 1);
        self.m(nvce97_set_ct_write(0), &[bit(0) | bit(1) << 4 | bit(2) << 8 | bit(3) << 12]);
    }

    pub fn set_target_blend(&mut self, target: u32, blend: Option<Blend>) {
        debug_assert!(target < NVCE97_COLOR_TARGETS);
        if let Some(b) = blend {
            self.m(nvce97_set_blend_per_target(target), &[1, b.color_op as u32, b.src_color as u32, b.dst_color as u32, b.alpha_op as u32, b.src_alpha as u32, b.dst_alpha as u32]);
        }
        self.m(nvce97_set_blend(target), &[u32::from(blend.is_some())]);
    }

    /// Vertex streams `0..streams.len()` and the 32 vertex attributes: `attrs` first, each
    /// `lanes` f32, the rest inactive. 9 words per vertex stream, 10 per instance stream.
    pub fn set_streams(&mut self, streams: &[VertexStream], attrs: &[VertexAttr]) {
        debug_assert!(streams.len() <= NVCE97_VERTEX_STREAMS as usize && attrs.len() <= NVCE97_VERTEX_ATTRIBUTES as usize);
        for (j, s) in streams.iter().take(NVCE97_VERTEX_STREAMS as usize).enumerate() {
            let j = j as u32;
            let [hi, lo] = hi_lo(s.ptr.0);
            debug_assert!(s.stride <= NVCE97_VERTEX_STREAM_MAX_STRIDE, "a vertex stride past 12 bits");
            let stream = [(s.stride & NVCE97_VERTEX_STREAM_MAX_STRIDE) | NVCE97_VERTEX_STREAM_FORMAT_ENABLE, hi, lo, 1];
            self.m(nvce97_set_vertex_stream_a_format(j), &stream[..3 + usize::from(s.per_instance)]);
            self.m(nvce97_set_vertex_stream_size_a(j), &hi_lo(s.len));
            self.m(nvce97_set_vertex_stream_instance_a(j), &[u32::from(s.per_instance)]);
        }
        let mut words = [NVCE97_INACTIVE_R32_FLOAT; NVCE97_VERTEX_ATTRIBUTES as usize];
        for (word, a) in words.iter_mut().zip(attrs) {
            let widths = match a.lanes {
                1 => NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32,
                2 => NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32,
                3 => NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32,
                _ => NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32_A32,
            };
            debug_assert!((1..=4).contains(&a.lanes) && u32::from(a.stream) < NVCE97_VERTEX_STREAMS && a.offset < 1 << 14);
            *word = u32::from(a.stream) & 0x1F
                | (u32::from(a.offset) & 0x3FFF) << NVCE97_VERTEX_ATTRIBUTE_OFFSET_SHIFT
                | widths << NVCE97_VERTEX_ATTRIBUTE_WIDTHS_SHIFT
                | NVCE97_VERTEX_ATTRIBUTE_TYPE_NUM_FLOAT << NVCE97_VERTEX_ATTRIBUTE_TYPE_SHIFT;
        }
        self.m(nvce97_set_vertex_attribute_a(0), &words);
    }

    /// Constant bank 0 of `stage`, backed by whole 256-byte blocks. 6 words.
    pub fn set_cbuf0(&mut self, stage: Stage, ptr: GpuPtr, bytes: u32) {
        debug_assert!((1..=NVCE97_CONSTANT_BUFFER_MAX_SIZE).contains(&bytes));
        let [hi, lo] = hi_lo(ptr.0);
        self.m(NVCE97_SET_CONSTANT_BUFFER_SELECTOR_A, &[bytes.next_multiple_of(256), hi, lo]);
        self.m(nvce97_bind_group_constant_buffer(stage.bind_group()), &[NVCE97_BIND_GROUP_CONSTANT_BUFFER_VALID]);
    }

    /// Clear a stage's bank when switching to a program without constants.
    pub fn unbind_cbuf0(&mut self, stage: Stage) {
        self.m(nvce97_bind_group_constant_buffer(stage.bind_group()), &[0]);
    }

    /// The texture header pool (`tic_n` entries at `tic`) and the sampler pool (`tsc_n` at
    /// `tsc`). Invalidate both descriptor caches and texture data after rebinding.
    pub fn set_pools(&mut self, tic: GpuPtr, tic_n: u32, tsc: GpuPtr, tsc_n: u32) {
        let [hi, lo] = hi_lo(tsc.0);
        self.m(NVCE97_SET_TEX_SAMPLER_POOL_A, &[hi, lo, tsc_n.saturating_sub(1)]);
        let [hi, lo] = hi_lo(tic.0);
        self.m(NVCE97_SET_TEX_HEADER_POOL_A, &[hi, lo, tic_n.saturating_sub(1)]);
        self.invalidate_tex_caches();
    }

    /// The vertex and fragment programs, each bound to its stage's constant-buffer group.
    /// Prefetch the first 256-byte block at the program header of each. 18 words.
    pub fn set_programs(&mut self, vs: &StageCode, fs: &StageCode) {
        for (stage, code) in [(Stage::Vertex, vs), (Stage::Fragment, fs)] {
            let slot = stage.pipeline_slot();
            self.m(nvce97_set_pipeline_shader(slot), &[NVCE97_PIPELINE_SHADER_ENABLE | slot << NVCE97_PIPELINE_SHADER_TYPE_SHIFT]);
            let [hi, lo] = hi_lo(code.addr.0);
            self.m(nvce97_set_pipeline_program_address_a(slot), &[hi, lo, 1]);
            self.m(nvce97_set_pipeline_register_count(slot), &[code.reg_count, stage.bind_group()]);
        }
    }

    /// `SET_DRAW_CONTROL_A` for an iterated triangle-list draw: ids from the first instance.
    const ITERATED_TRIANGLES: u32 = NVCE97_DRAW_CONTROL_A_INSTANCE_ID_FIRST << NVCE97_DRAW_CONTROL_A_INSTANCE_ID_SHIFT | NVCE97_DRAW_CONTROL_A_INSTANCE_ITERATE_ENABLE;

    /// Draws `count` vertices from `first` as triangles, `instances` times from instance
    /// `first_instance`: 10 words whatever the counts are.
    pub fn draw(&mut self, first: u32, count: u32, first_instance: u32, instances: u32) {
        if count == 0 || instances == 0 {
            return;
        }
        self.m(NVCE97_SET_PRIMITIVE_TOPOLOGY, &[NVCE97_BEGIN_OP_TRIANGLES]);
        self.m(NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX, &[first_instance]);
        self.m(NVCE97_SET_DRAW_CONTROL_A, &[Self::ITERATED_TRIANGLES, instances]);
        self.m(NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_A, &[first, count]);
    }

    /// The index buffer of the indexed draws that follow: `len` bytes at `ptr` of 32-bit
    /// indices (`u32_indices`) or 16-bit ones, each a vertex of stream 0 (base vertex 0).
    /// 10 words.
    pub fn set_index_buffer(&mut self, ptr: GpuPtr, len: u64, u32_indices: bool) {
        self.m(NVCE97_SET_INDEX_BUFFER_A, &hi_lo(ptr.0));
        self.m(NVCE97_SET_INDEX_BUFFER_SIZE_A, &hi_lo(len));
        self.m(NVCE97_SET_INDEX_BUFFER_E, &[if u32_indices { NVCE97_INDEX_SIZE_FOUR_BYTES } else { NVCE97_INDEX_SIZE_TWO_BYTES }]);
        self.m(NVCE97_SET_GLOBAL_BASE_VERTEX_INDEX, &[0]);
    }

    /// Draws `count` indices from index `first` of the index buffer (`set_index_buffer`) as
    /// triangles, `instances` times from instance `first_instance`: 9 words whatever the
    /// counts are, the control words and the index range behind one header.
    /// The index size is `set_index_buffer`'s: `_wide` only says what the caller set there.
    pub fn draw_indexed(&mut self, first: u32, count: u32, _wide: bool, first_instance: u32, instances: u32) {
        if count == 0 || instances == 0 {
            return;
        }
        self.m(NVCE97_SET_PRIMITIVE_TOPOLOGY, &[NVCE97_BEGIN_OP_TRIANGLES]);
        self.m(NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX, &[first_instance]);
        self.m(NVCE97_SET_DRAW_CONTROL_A, &[Self::ITERATED_TRIANGLES, instances, first, count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pushbuf::{decode_header, decode_methods};
    use crate::regs::{ADA_A, BLACKWELL_A, BLACKWELL_B, THREED_CLASSES};
    use crate::surface::SurfaceFormat;
    use crate::tic::{Tic, TicFormat};

    /// The float curve atlas of the text: 2048 x 128 texels, 32 KiB a row.
    #[test]
    fn float_texture_header_words() {
        let got = Tic::pitch(GpuPtr(0x1_0234_5680), 32768, 2048, 128, TicFormat::Rgba32F).encode().unwrap();
        assert_eq!(got, [0x0234_5680, 1, 0x400, 0x2001_2b1a, 0x11c2_07ff, 127, 0, 0]);
        assert_eq!((got[3] >> 12 & 0xF, got[3] >> 16 & 0x7F), (2, 1), "float RGBA32 components");
        assert!(Tic::pitch(GpuPtr(0x4000), 512, 100, 40, TicFormat::Rgba32F).encode().is_err(), "a row shorter than its texels");
    }

    #[test]
    fn threed_method_offsets_match_header_literals() {
        // The classes, best first.
        assert_eq!((ADA_A, BLACKWELL_A, BLACKWELL_B), (0xC997, 0xCD97, 0xCE97));
        assert_eq!(THREED_CLASSES, [0xCE97, 0xCD97, 0xC997]);
        assert_eq!(SUBCH_3D, 0);

        // Every method, against the number the class header gives it. Indexed methods at index
        // 0, 1 and their last.
        let methods: &[(&str, u32, u32)] = &[
            ("SET_VERTEX_STREAM_SIZE_A(0)", nvce97_set_vertex_stream_size_a(0), 0x0600),
            ("SET_VERTEX_STREAM_SIZE_B(0)", nvce97_set_vertex_stream_size_b(0), 0x0604),
            ("SET_VERTEX_STREAM_SIZE_A(1)", nvce97_set_vertex_stream_size_a(1), 0x0608),
            ("SET_VERTEX_STREAM_SIZE_B(31)", nvce97_set_vertex_stream_size_b(31), 0x06FC),
            ("SET_COLOR_TARGET_A(0)", nvce97_set_color_target_a(0), 0x0800),
            ("SET_COLOR_TARGET_B(0)", nvce97_set_color_target_b(0), 0x0804),
            ("SET_COLOR_TARGET_WIDTH(0)", nvce97_set_color_target_width(0), 0x0808),
            ("SET_COLOR_TARGET_HEIGHT(0)", nvce97_set_color_target_height(0), 0x080C),
            ("SET_COLOR_TARGET_FORMAT(0)", nvce97_set_color_target_format(0), 0x0810),
            ("SET_COLOR_TARGET_MEMORY(0)", nvce97_set_color_target_memory(0), 0x0814),
            ("SET_COLOR_TARGET_THIRD_DIMENSION(0)", nvce97_set_color_target_third_dimension(0), 0x0818),
            ("SET_COLOR_TARGET_ARRAY_PITCH(0)", nvce97_set_color_target_array_pitch(0), 0x081C),
            ("SET_COLOR_TARGET_LAYER(0)", nvce97_set_color_target_layer(0), 0x0820),
            ("SET_COLOR_TARGET_A(1)", nvce97_set_color_target_a(1), 0x0840),
            ("SET_COLOR_TARGET_LAYER(7)", nvce97_set_color_target_layer(7), 0x09E0),
            ("SET_VIEWPORT_SCALE_X(0)", nvce97_set_viewport_scale_x(0), 0x0A00),
            ("SET_VIEWPORT_SCALE_Y(0)", nvce97_set_viewport_scale_y(0), 0x0A04),
            ("SET_VIEWPORT_SCALE_Z(0)", nvce97_set_viewport_scale_z(0), 0x0A08),
            ("SET_VIEWPORT_OFFSET_X(0)", nvce97_set_viewport_offset_x(0), 0x0A0C),
            ("SET_VIEWPORT_OFFSET_Y(0)", nvce97_set_viewport_offset_y(0), 0x0A10),
            ("SET_VIEWPORT_OFFSET_Z(0)", nvce97_set_viewport_offset_z(0), 0x0A14),
            ("SET_VIEWPORT_SCALE_X(1)", nvce97_set_viewport_scale_x(1), 0x0A20),
            ("SET_VIEWPORT_CLIP_HORIZONTAL(0)", nvce97_set_viewport_clip_horizontal(0), 0x0C00),
            ("SET_VIEWPORT_CLIP_VERTICAL(0)", nvce97_set_viewport_clip_vertical(0), 0x0C04),
            ("SET_VIEWPORT_CLIP_MIN_Z(0)", nvce97_set_viewport_clip_min_z(0), 0x0C08),
            ("SET_VIEWPORT_CLIP_MAX_Z(0)", nvce97_set_viewport_clip_max_z(0), 0x0C0C),
            ("SET_VIEWPORT_CLIP_HORIZONTAL(1)", nvce97_set_viewport_clip_horizontal(1), 0x0C10),
            ("SET_CLEAR_RECT_HORIZONTAL", NVCE97_SET_CLEAR_RECT_HORIZONTAL, 0x0D6C),
            ("SET_CLEAR_RECT_VERTICAL", NVCE97_SET_CLEAR_RECT_VERTICAL, 0x0D70),
            ("SET_VERTEX_ARRAY_START", NVCE97_SET_VERTEX_ARRAY_START, 0x0D74),
            ("DRAW_VERTEX_ARRAY", NVCE97_DRAW_VERTEX_ARRAY, 0x0D78),
            ("SET_VIEWPORT_Z_CLIP", NVCE97_SET_VIEWPORT_Z_CLIP, 0x0D7C),
            ("SET_COLOR_CLEAR_VALUE(0)", nvce97_set_color_clear_value(0), 0x0D80),
            ("SET_COLOR_CLEAR_VALUE(3)", nvce97_set_color_clear_value(3), 0x0D8C),
            ("SET_Z_CLEAR_VALUE", NVCE97_SET_Z_CLEAR_VALUE, 0x0D90),
            ("SET_SCISSOR_ENABLE(0)", nvce97_set_scissor_enable(0), 0x0E00),
            ("SET_SCISSOR_HORIZONTAL(0)", nvce97_set_scissor_horizontal(0), 0x0E04),
            ("SET_SCISSOR_VERTICAL(0)", nvce97_set_scissor_vertical(0), 0x0E08),
            ("SET_SCISSOR_ENABLE(1)", nvce97_set_scissor_enable(1), 0x0E10),
            ("SET_ZT_A", NVCE97_SET_ZT_A, 0x0FE0),
            ("SET_ZT_B", NVCE97_SET_ZT_B, 0x0FE4),
            ("SET_ZT_FORMAT", NVCE97_SET_ZT_FORMAT, 0x0FE8),
            ("SET_ZT_BLOCK_SIZE", NVCE97_SET_ZT_BLOCK_SIZE, 0x0FEC),
            ("SET_ZT_ARRAY_PITCH", NVCE97_SET_ZT_ARRAY_PITCH, 0x0FF0),
            ("SET_SURFACE_CLIP_HORIZONTAL", NVCE97_SET_SURFACE_CLIP_HORIZONTAL, 0x0FF4),
            ("SET_SURFACE_CLIP_VERTICAL", NVCE97_SET_SURFACE_CLIP_VERTICAL, 0x0FF8),
            ("SET_CLEAR_SURFACE_CONTROL", NVCE97_SET_CLEAR_SURFACE_CONTROL, 0x10F8),
            ("SET_VERTEX_ATTRIBUTE_A(0)", nvce97_set_vertex_attribute_a(0), 0x1160),
            ("SET_VERTEX_ATTRIBUTE_A(15)", nvce97_set_vertex_attribute_a(15), 0x119C),
            ("SET_VERTEX_ATTRIBUTE_B(0)", nvce97_set_vertex_attribute_b(0), 0x11A0),
            ("SET_VERTEX_ATTRIBUTE_A(31)", nvce97_set_vertex_attribute_a(31), 0x11DC),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST", NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST, 0x1214),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_SUBSEQUENT", NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_SUBSEQUENT, 0x1218),
            ("SET_CT_SELECT", NVCE97_SET_CT_SELECT, 0x121C),
            ("SET_ZT_SIZE_A", NVCE97_SET_ZT_SIZE_A, 0x1228),
            ("SET_ZT_SIZE_B", NVCE97_SET_ZT_SIZE_B, 0x122C),
            ("SET_ZT_SIZE_C", NVCE97_SET_ZT_SIZE_C, 0x1230),
            ("SET_DEPTH_TEST", NVCE97_SET_DEPTH_TEST, 0x12CC),
            ("SET_DEPTH_WRITE", NVCE97_SET_DEPTH_WRITE, 0x12E8),
            ("SET_DEPTH_FUNC", NVCE97_SET_DEPTH_FUNC, 0x130C),
            ("SET_BLEND_SEPARATE_FOR_ALPHA", NVCE97_SET_BLEND_SEPARATE_FOR_ALPHA, 0x1E00),
            ("SET_BLEND_COLOR_OP", NVCE97_SET_BLEND_COLOR_OP, 0x1E04),
            ("SET_BLEND_COLOR_SOURCE_COEFF", NVCE97_SET_BLEND_COLOR_SOURCE_COEFF, 0x1E08),
            ("SET_BLEND_COLOR_DEST_COEFF", NVCE97_SET_BLEND_COLOR_DEST_COEFF, 0x1E0C),
            ("SET_BLEND_ALPHA_OP", NVCE97_SET_BLEND_ALPHA_OP, 0x1E10),
            ("SET_BLEND_ALPHA_SOURCE_COEFF", NVCE97_SET_BLEND_ALPHA_SOURCE_COEFF, 0x1E14),
            ("SET_BLEND_ALPHA_DEST_COEFF", NVCE97_SET_BLEND_ALPHA_DEST_COEFF, 0x1E18),
            ("SET_BLEND_PER_TARGET_SEPARATE_FOR_ALPHA(7)", nvce97_set_blend_per_target(7), 0x1EE0),
            ("SET_BLEND_STATE_PER_TARGET", NVCE97_SET_BLEND_STATE_PER_TARGET, 0x12E4),
            ("SET_PRIMITIVE_TOPOLOGY_CONTROL", NVCE97_SET_PRIMITIVE_TOPOLOGY_CONTROL, 0x1948),
            ("SET_PRIMITIVE_TOPOLOGY", NVCE97_SET_PRIMITIVE_TOPOLOGY, 0x1970),
            ("SET_PIPELINE_PROGRAM_PREFETCH(1)", nvce97_set_pipeline_program_prefetch(1), 0x205C),
            ("SET_PIPELINE_PROGRAM_PREFETCH(5)", nvce97_set_pipeline_program_prefetch(5), 0x215C),
            ("SET_BLEND(0)", nvce97_set_blend(0), 0x1360),
            ("SET_BLEND(7)", nvce97_set_blend(7), 0x137C),
            ("SET_STENCIL_TEST", NVCE97_SET_STENCIL_TEST, 0x1380),
            ("SET_WINDOW_ORIGIN", NVCE97_SET_WINDOW_ORIGIN, 0x13AC),
            ("SET_GLOBAL_BASE_INSTANCE_INDEX", NVCE97_SET_GLOBAL_BASE_INSTANCE_INDEX, 0x1438),
            ("SET_ANTI_ALIAS_ENABLE", NVCE97_SET_ANTI_ALIAS_ENABLE, 0x1534),
            ("SET_ZT_SELECT", NVCE97_SET_ZT_SELECT, 0x1538),
            ("SET_TEX_SAMPLER_POOL_A", NVCE97_SET_TEX_SAMPLER_POOL_A, 0x155C),
            ("SET_TEX_SAMPLER_POOL_B", NVCE97_SET_TEX_SAMPLER_POOL_B, 0x1560),
            ("SET_TEX_SAMPLER_POOL_C", NVCE97_SET_TEX_SAMPLER_POOL_C, 0x1564),
            ("SET_TEX_HEADER_POOL_A", NVCE97_SET_TEX_HEADER_POOL_A, 0x1574),
            ("SET_TEX_HEADER_POOL_B", NVCE97_SET_TEX_HEADER_POOL_B, 0x1578),
            ("SET_TEX_HEADER_POOL_C", NVCE97_SET_TEX_HEADER_POOL_C, 0x157C),
            ("SET_ANTI_ALIAS", NVCE97_SET_ANTI_ALIAS, 0x15D0),
            ("END", NVCE97_END, 0x1614),
            ("BEGIN", NVCE97_BEGIN, 0x1618),
            ("SET_INDEX_BUFFER_SIZE_A", NVCE97_SET_INDEX_BUFFER_SIZE_A, 0x0238),
            ("SET_DRAW_CONTROL_A", NVCE97_SET_DRAW_CONTROL_A, 0x0260),
            ("SET_DRAW_CONTROL_B", NVCE97_SET_DRAW_CONTROL_B, 0x0264),
            ("DRAW_INDEX_BUFFER_BEGIN_END_A", NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_A, 0x0268),
            ("DRAW_INDEX_BUFFER_BEGIN_END_B", NVCE97_DRAW_INDEX_BUFFER_BEGIN_END_B, 0x026C),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_A", NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_A, 0x0270),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_B", NVCE97_DRAW_VERTEX_ARRAY_BEGIN_END_B, 0x0274),
            ("SET_INDEX_BUFFER_SIZE_B", NVCE97_SET_INDEX_BUFFER_SIZE_B, 0x023C),
            ("SET_GLOBAL_BASE_VERTEX_INDEX", NVCE97_SET_GLOBAL_BASE_VERTEX_INDEX, 0x1434),
            ("DRAW_INDEX_BUFFER32_BEGIN_END_INSTANCE_FIRST", NVCE97_DRAW_INDEX_BUFFER32_BEGIN_END_INSTANCE_FIRST, 0x17E4),
            ("DRAW_INDEX_BUFFER16_BEGIN_END_INSTANCE_FIRST", NVCE97_DRAW_INDEX_BUFFER16_BEGIN_END_INSTANCE_FIRST, 0x17E8),
            ("DRAW_INDEX_BUFFER32_BEGIN_END_INSTANCE_SUBSEQUENT", NVCE97_DRAW_INDEX_BUFFER32_BEGIN_END_INSTANCE_SUBSEQUENT, 0x17F0),
            ("DRAW_INDEX_BUFFER16_BEGIN_END_INSTANCE_SUBSEQUENT", NVCE97_DRAW_INDEX_BUFFER16_BEGIN_END_INSTANCE_SUBSEQUENT, 0x17F4),
            ("SET_INDEX_BUFFER_A", NVCE97_SET_INDEX_BUFFER_A, 0x17C8),
            ("SET_INDEX_BUFFER_B", NVCE97_SET_INDEX_BUFFER_B, 0x17CC),
            ("SET_INDEX_BUFFER_E", NVCE97_SET_INDEX_BUFFER_E, 0x17D8),
            ("SET_INDEX_BUFFER_F", NVCE97_SET_INDEX_BUFFER_F, 0x17DC),
            ("DRAW_INDEX_BUFFER", NVCE97_DRAW_INDEX_BUFFER, 0x17E0),
            ("SET_VERTEX_STREAM_INSTANCE_A(0)", nvce97_set_vertex_stream_instance_a(0), 0x1880),
            ("SET_VERTEX_STREAM_INSTANCE_A(15)", nvce97_set_vertex_stream_instance_a(15), 0x18BC),
            ("SET_VERTEX_STREAM_INSTANCE_A(31)", nvce97_set_vertex_stream_instance_a(31), 0x18FC),
            ("OGL_SET_CULL", NVCE97_OGL_SET_CULL, 0x1918),
            ("OGL_SET_FRONT_FACE", NVCE97_OGL_SET_FRONT_FACE, 0x191C),
            ("OGL_SET_CULL_FACE", NVCE97_OGL_SET_CULL_FACE, 0x1920),
            ("SET_VIEWPORT_SCALE_OFFSET", NVCE97_SET_VIEWPORT_SCALE_OFFSET, 0x192C),
            ("SET_VIEWPORT_CLIP_CONTROL", NVCE97_SET_VIEWPORT_CLIP_CONTROL, 0x193C),
            ("CLEAR_SURFACE", NVCE97_CLEAR_SURFACE, 0x19D0),
            ("SET_CT_WRITE(0)", nvce97_set_ct_write(0), 0x1A00),
            ("SET_CT_WRITE(7)", nvce97_set_ct_write(7), 0x1A1C),
            ("SET_VERTEX_STREAM_A_FORMAT(0)", nvce97_set_vertex_stream_a_format(0), 0x1C00),
            ("SET_VERTEX_STREAM_A_LOCATION_A(0)", nvce97_set_vertex_stream_a_location_a(0), 0x1C04),
            ("SET_VERTEX_STREAM_A_LOCATION_B(0)", nvce97_set_vertex_stream_a_location_b(0), 0x1C08),
            ("SET_VERTEX_STREAM_A_FREQUENCY(0)", nvce97_set_vertex_stream_a_frequency(0), 0x1C0C),
            ("SET_VERTEX_STREAM_A_FORMAT(1)", nvce97_set_vertex_stream_a_format(1), 0x1C10),
            ("SET_PIPELINE_SHADER(0)", nvce97_set_pipeline_shader(0), 0x2000),
            ("SET_PIPELINE_REGISTER_COUNT(0)", nvce97_set_pipeline_register_count(0), 0x200C),
            ("SET_PIPELINE_BINDING(0)", nvce97_set_pipeline_binding(0), 0x2010),
            ("SET_PIPELINE_PROGRAM_ADDRESS_A(0)", nvce97_set_pipeline_program_address_a(0), 0x2014),
            ("SET_PIPELINE_PROGRAM_ADDRESS_B(0)", nvce97_set_pipeline_program_address_b(0), 0x2018),
            ("SET_PIPELINE_SHADER(1)", nvce97_set_pipeline_shader(1), 0x2040),
            ("SET_PIPELINE_SHADER(5)", nvce97_set_pipeline_shader(5), 0x2140),
            ("SET_PIPELINE_PROGRAM_ADDRESS_B(5)", nvce97_set_pipeline_program_address_b(5), 0x2158),
            ("SET_CONSTANT_BUFFER_SELECTOR_A", NVCE97_SET_CONSTANT_BUFFER_SELECTOR_A, 0x2380),
            ("SET_CONSTANT_BUFFER_SELECTOR_B", NVCE97_SET_CONSTANT_BUFFER_SELECTOR_B, 0x2384),
            ("SET_CONSTANT_BUFFER_SELECTOR_C", NVCE97_SET_CONSTANT_BUFFER_SELECTOR_C, 0x2388),
            ("BIND_GROUP_CONSTANT_BUFFER(0)", nvce97_bind_group_constant_buffer(0), 0x2410),
            ("BIND_GROUP_CONSTANT_BUFFER(1)", nvce97_bind_group_constant_buffer(1), 0x2430),
            ("BIND_GROUP_CONSTANT_BUFFER(4)", nvce97_bind_group_constant_buffer(4), 0x2490),
        ];
        for &(name, got, want) in methods {
            assert_eq!(got, want, "{name} is {want:#06x} in the class header, {got:#06x} here");
            assert!(got % 4 == 0 && (0x100..0x4000).contains(&got), "{name} is no 3D method number");
        }
        let mut numbers: Vec<u32> = methods.iter().map(|m| m.1).collect();
        numbers.sort_unstable();
        numbers.dedup();
        assert_eq!(numbers.len(), methods.len(), "two methods share a number");

        // The fields and enumerants the encoder writes.
        let fields: &[(&str, u32, u32)] = &[
            ("SET_COLOR_TARGET_FORMAT_V_DISABLED", NVCE97_CT_FORMAT_DISABLED, 0x00),
            ("SET_COLOR_TARGET_FORMAT_V_RF32_GF32_BF32_AF32", NVCE97_CT_FORMAT_RF32_GF32_BF32_AF32, 0xC0),
            ("SET_COLOR_TARGET_FORMAT_V_RF16_GF16_BF16_AF16", NVCE97_CT_FORMAT_RF16_GF16_BF16_AF16, 0xCA),
            ("SET_COLOR_TARGET_FORMAT_V_A8R8G8B8", NVCE97_CT_FORMAT_A8R8G8B8, 0xCF),
            ("SET_COLOR_TARGET_FORMAT_V_A8B8G8R8", NVCE97_CT_FORMAT_A8B8G8R8, 0xD5),
            ("SET_COLOR_TARGET_MEMORY_BLOCK_HEIGHT 7:4", NVCE97_CT_MEMORY_BLOCK_HEIGHT_SHIFT, 4),
            ("SET_COLOR_TARGET_MEMORY_LAYOUT_PITCH 12:12", NVCE97_CT_MEMORY_LAYOUT_PITCH, 0x1000),
            ("SET_ZT_FORMAT_V_ZF32", NVCE97_ZT_FORMAT_ZF32, 0x0A),
            ("SET_ZT_BLOCK_SIZE_HEIGHT 7:4", NVCE97_ZT_BLOCK_SIZE_HEIGHT_SHIFT, 4),
            ("SET_CLEAR_SURFACE_CONTROL_USE_CLEAR_RECT 4:4", NVCE97_CLEAR_SURFACE_CONTROL_USE_CLEAR_RECT, 0x10),
            ("SET_CLEAR_SURFACE_CONTROL_USE_SCISSOR0 8:8", NVCE97_CLEAR_SURFACE_CONTROL_USE_SCISSOR0, 0x100),
            ("SET_CLEAR_SURFACE_CONTROL_USE_VIEWPORT_CLIP0 12:12", NVCE97_CLEAR_SURFACE_CONTROL_USE_VIEWPORT_CLIP0, 0x1000),
            ("CLEAR_SURFACE_Z_ENABLE 0:0", NVCE97_CLEAR_SURFACE_Z_ENABLE, 0x01),
            ("CLEAR_SURFACE_STENCIL_ENABLE 1:1", NVCE97_CLEAR_SURFACE_STENCIL_ENABLE, 0x02),
            ("CLEAR_SURFACE_R_ENABLE 2:2", NVCE97_CLEAR_SURFACE_R_ENABLE, 0x04),
            ("CLEAR_SURFACE_G_ENABLE 3:3", NVCE97_CLEAR_SURFACE_G_ENABLE, 0x08),
            ("CLEAR_SURFACE_B_ENABLE 4:4", NVCE97_CLEAR_SURFACE_B_ENABLE, 0x10),
            ("CLEAR_SURFACE_A_ENABLE 5:5", NVCE97_CLEAR_SURFACE_A_ENABLE, 0x20),
            ("CLEAR_SURFACE_MRT_SELECT 9:6", NVCE97_CLEAR_SURFACE_MRT_SELECT_SHIFT, 6),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST_COUNT 27:16", NVCE97_DRAW_INSTANCE_COUNT_SHIFT, 16),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST_TOPOLOGY 31:28", NVCE97_DRAW_INSTANCE_TOPOLOGY_SHIFT, 28),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST_START_INDEX 15:0", NVCE97_DRAW_INSTANCE_MAX_START, 0xFFFF),
            ("DRAW_VERTEX_ARRAY_BEGIN_END_INSTANCE_FIRST_COUNT 27:16 (mask)", NVCE97_DRAW_INSTANCE_MAX_COUNT, 0xFFF),
            ("BEGIN_OP_TRIANGLES", NVCE97_BEGIN_OP_TRIANGLES, 0x04),
            ("SET_DRAW_CONTROL_A_TOPOLOGY 3:0", NVCE97_DRAW_CONTROL_A_TOPOLOGY_MASK, 0xF),
            ("SET_DRAW_CONTROL_A_INSTANCE_ID 6:5", NVCE97_DRAW_CONTROL_A_INSTANCE_ID_SHIFT, 5),
            ("SET_DRAW_CONTROL_A_INSTANCE_ID_FIRST", NVCE97_DRAW_CONTROL_A_INSTANCE_ID_FIRST, 0),
            ("SET_DRAW_CONTROL_A_INSTANCE_ITERATE_ENABLE 9:9", NVCE97_DRAW_CONTROL_A_INSTANCE_ITERATE_ENABLE, 0x200),
            ("BEGIN_INSTANCE_ID_SUBSEQUENT 27:26", NVCE97_BEGIN_INSTANCE_ID_SUBSEQUENT, 0x0400_0000),
            ("SET_VIEWPORT_Z_CLIP_RANGE_ZERO_TO_POSITIVE_W", NVCE97_VIEWPORT_Z_CLIP_RANGE_ZERO_TO_POSITIVE_W, 0x01),
            ("SET_WINDOW_ORIGIN_MODE_UPPER_LEFT", NVCE97_WINDOW_ORIGIN_MODE_UPPER_LEFT, 0x00),
            ("SET_VIEWPORT_CLIP_CONTROL_MIN_Z_ZERO_MAX_Z_ONE 0:0", NVCE97_VIEWPORT_CLIP_CONTROL_MIN_Z_ZERO_MAX_Z_ONE, 0x01),
            ("SET_ANTI_ALIAS_SAMPLES_MODE_1X1", NVCE97_ANTI_ALIAS_SAMPLES_MODE_1X1, 0x00),
            ("SET_DEPTH_FUNC_V_OGL_NEVER", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::Never as u32, 0x0200),
            ("SET_DEPTH_FUNC_V_OGL_LESS", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::Less as u32, 0x0201),
            ("SET_DEPTH_FUNC_V_OGL_EQUAL", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::Equal as u32, 0x0202),
            ("SET_DEPTH_FUNC_V_OGL_LEQUAL", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::LessEqual as u32, 0x0203),
            ("SET_DEPTH_FUNC_V_OGL_GREATER", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::Greater as u32, 0x0204),
            ("SET_DEPTH_FUNC_V_OGL_NOTEQUAL", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::NotEqual as u32, 0x0205),
            ("SET_DEPTH_FUNC_V_OGL_GEQUAL", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::GreaterEqual as u32, 0x0206),
            ("SET_DEPTH_FUNC_V_OGL_ALWAYS", NVCE97_DEPTH_FUNC_OGL_NEVER + Compare::Always as u32, 0x0207),
            ("SET_BLEND_COLOR_OP_V_OGL_FUNC_ADD", BlendOp::Add as u32, 0x8006),
            ("SET_BLEND_COLOR_OP_V_OGL_MIN", BlendOp::Min as u32, 0x8007),
            ("SET_BLEND_COLOR_OP_V_OGL_MAX", BlendOp::Max as u32, 0x8008),
            ("SET_BLEND_COLOR_OP_V_OGL_FUNC_SUBTRACT", BlendOp::Subtract as u32, 0x800A),
            ("SET_BLEND_COLOR_OP_V_OGL_FUNC_REVERSE_SUBTRACT", BlendOp::ReverseSubtract as u32, 0x800B),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_ZERO", BlendFactor::Zero as u32, 0x4000),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_ONE", BlendFactor::One as u32, 0x4001),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_SRC_COLOR", BlendFactor::SrcColor as u32, 0x4300),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_ONE_MINUS_SRC_COLOR", BlendFactor::OneMinusSrcColor as u32, 0x4301),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_SRC_ALPHA", BlendFactor::SrcAlpha as u32, 0x4302),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_ONE_MINUS_SRC_ALPHA", BlendFactor::OneMinusSrcAlpha as u32, 0x4303),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_DST_ALPHA", BlendFactor::DstAlpha as u32, 0x4304),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_ONE_MINUS_DST_ALPHA", BlendFactor::OneMinusDstAlpha as u32, 0x4305),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_DST_COLOR", BlendFactor::DstColor as u32, 0x4306),
            ("SET_BLEND_COLOR_SOURCE_COEFF_V_OGL_ONE_MINUS_DST_COLOR", BlendFactor::OneMinusDstColor as u32, 0x4307),
            ("OGL_SET_FRONT_FACE_V_CW", NVCE97_OGL_FRONT_FACE_CW, 0x0900),
            ("OGL_SET_FRONT_FACE_V_CCW", NVCE97_OGL_FRONT_FACE_CCW, 0x0901),
            ("OGL_SET_CULL_FACE_V_FRONT", NVCE97_OGL_CULL_FACE_FRONT, 0x0404),
            ("OGL_SET_CULL_FACE_V_BACK", NVCE97_OGL_CULL_FACE_BACK, 0x0405),
            ("SET_VERTEX_ATTRIBUTE_A_SOURCE_INACTIVE 6:6", NVCE97_VERTEX_ATTRIBUTE_SOURCE_INACTIVE, 0x40),
            ("SET_VERTEX_ATTRIBUTE_A_OFFSET 20:7", NVCE97_VERTEX_ATTRIBUTE_OFFSET_SHIFT, 7),
            ("SET_VERTEX_ATTRIBUTE_A_COMPONENT_BIT_WIDTHS 26:21", NVCE97_VERTEX_ATTRIBUTE_WIDTHS_SHIFT, 21),
            ("SET_VERTEX_ATTRIBUTE_A_COMPONENT_BIT_WIDTHS_R32_G32_B32_A32", NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32_A32, 0x01),
            ("SET_VERTEX_ATTRIBUTE_A_COMPONENT_BIT_WIDTHS_R32_G32_B32", NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32_B32, 0x02),
            ("SET_VERTEX_ATTRIBUTE_A_COMPONENT_BIT_WIDTHS_R32_G32", NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32_G32, 0x04),
            ("SET_VERTEX_ATTRIBUTE_A_COMPONENT_BIT_WIDTHS_R32", NVCE97_VERTEX_ATTRIBUTE_WIDTHS_R32, 0x12),
            ("SET_VERTEX_ATTRIBUTE_A_NUMERICAL_TYPE 29:27", NVCE97_VERTEX_ATTRIBUTE_TYPE_SHIFT, 27),
            ("SET_VERTEX_ATTRIBUTE_A_NUMERICAL_TYPE_NUM_FLOAT", NVCE97_VERTEX_ATTRIBUTE_TYPE_NUM_FLOAT, 0x07),
            ("SET_VERTEX_STREAM_A_FORMAT_ENABLE 12:12", NVCE97_VERTEX_STREAM_FORMAT_ENABLE, 0x1000),
            ("SET_VERTEX_STREAM_A_FORMAT_STRIDE 11:0", NVCE97_VERTEX_STREAM_MAX_STRIDE, 0xFFF),
            ("SET_PIPELINE_SHADER_ENABLE 0:0", NVCE97_PIPELINE_SHADER_ENABLE, 0x01),
            ("SET_PIPELINE_SHADER_TYPE 7:4", NVCE97_PIPELINE_SHADER_TYPE_SHIFT, 4),
            ("SET_PIPELINE_SHADER_TYPE_VERTEX", NVCE97_PIPELINE_SHADER_TYPE_VERTEX, 0x01),
            ("SET_PIPELINE_SHADER_TYPE_PIXEL", NVCE97_PIPELINE_SHADER_TYPE_PIXEL, 0x05),
            ("SET_CONSTANT_BUFFER_SELECTOR_A_SIZE maximum", NVCE97_CONSTANT_BUFFER_MAX_SIZE, 65_536),
            ("BIND_GROUP_CONSTANT_BUFFER_VALID 0:0", NVCE97_BIND_GROUP_CONSTANT_BUFFER_VALID, 0x01),
        ];
        for &(name, got, want) in fields {
            assert_eq!(got, want, "{name} is {want:#x} in the class header, {got:#x} here");
        }
        // SET_CT_SELECT: TARGET_COUNT 3:0, TARGET0 6:4 .. TARGET7 27:25, output i to target i.
        assert_eq!(ct_select(1), 0x0FAC_6881);
        assert_eq!(ct_select(0) & 0xF, 0);
        assert_eq!((0..8).map(|i| ct_select(8) >> (4 + 3 * i) & 7).collect::<Vec<u32>>(), [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!((Stage::Vertex.pipeline_slot(), Stage::Fragment.pipeline_slot()), (1, 5), "pipeline slot = stage type");
        assert_eq!((Stage::Vertex.bind_group(), Stage::Fragment.bind_group()), (0, 4));
        assert_eq!((SurfaceFormat::Rgba8.color_target_format(), SurfaceFormat::Bgra8.color_target_format()), (Some(0xD5), Some(0xCF)));
        assert_eq!((SurfaceFormat::Rgba16F.color_target_format(), SurfaceFormat::Depth32F.zt_format()), (Some(0xCA), Some(0x0A)));
        assert_eq!((SurfaceFormat::Depth32F.color_target_format(), SurfaceFormat::Rgba8.zt_format()), (None, None));
    }

    fn methods(pb: &PushBuf) -> Vec<(u32, u32)> {
        let m = decode_methods(&pb.words).unwrap();
        assert!(m.iter().all(|w| w.0 == SUBCH_3D), "a 3D method off subchannel 0");
        m.into_iter().map(|w| (w.1, w.2)).collect()
    }

    #[test]
    fn gb202_depth_rop_and_cache_methods() {
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).init_state_gb202(GpuPtr(0x1000));
        assert_eq!(pb.words.len(), 320);
        let init = methods(&pb);
        assert_eq!(init[0], (0, 0xCE97));
        assert_eq!(init[init.len() - 2..], [(0x0F84, 0), (0x0F88, 0x1000)]);
        for pair in [(0x196C, 0), (0x19BC, 0), (0x0218, 0x10), (0x10FC, 0x10), (0x1290, 0x10)] {
            assert!(init.contains(&pair), "missing GB202 initialization {pair:#x?}");
        }

        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.invalidate_tex_caches();
        p.invalidate_shader_caches();
        p.pass_barrier();
        assert_eq!(methods(&pb), [(0x1428, 0), (0x1424, 0), (0x1288, 0), (0x0DA4, 0x1011), (0x1144, 0), (0x0078, 0), (0x1288, 0)]);
    }

    #[test]
    fn push3d_target_viewport_scissor_blend_encode_exact() {
        let color = Surface3d::color_blocklinear(GpuPtr(0x80_1234_5600), 640, 480, SurfaceFormat::Bgra8).unwrap();
        let depth = Surface3d::depth(GpuPtr(0x81_0000_0200), 640, 480, 4).unwrap();
        assert_eq!((color.pitch, depth.pitch, depth.byte_len()), (2560, 2560, 40 * 4 * 8192));

        // Both pitches in texels, layer strides in words. Reset every unused format.
        let targets = |pb: &PushBuf, count: usize| {
            let mut m = methods(pb);
            let spare: Vec<_> = (count as u32..8).flat_map(|i| [(0x0810 + i * 64, 0), (0x0814 + i * 64, 0)]).collect();
            assert_eq!(m.drain(9 * count..9 * count + spare.len()).collect::<Vec<_>>(), spare);
            m
        };
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_targets(&[&color], Some(&depth));
        assert_eq!(pb.words.len(), 51);
        assert_eq!(
            targets(&pb, 1),
            vec![
                (0x0800, 0x80),        // SET_COLOR_TARGET_A(0): address upper
                (0x0804, 0x1234_5600), // _B: address lower
                (0x0808, 640),         // WIDTH
                (0x080C, 480),         // HEIGHT
                (0x0810, 0xCF),        // FORMAT: A8R8G8B8, bytes B G R A
                (0x0814, 0x40),        // MEMORY: 16 GOBs high
                (0x0818, 1),           // THIRD_DIMENSION
                (0x081C, 327_680),     // ARRAY_PITCH
                (0x0820, 0),           // LAYER
                (0x121C, 0x0FAC_6881), // SET_CT_SELECT: one output, to target 0
                (0x0FE0, 0x81),        // SET_ZT_A
                (0x0FE4, 0x0000_0200), // SET_ZT_B
                (0x0FE8, 0x0A),        // SET_ZT_FORMAT: ZF32
                (0x0FEC, 0x40),        // SET_ZT_BLOCK_SIZE: 16 GOBs high
                (0x0FF0, 327_680),     // SET_ZT_ARRAY_PITCH: the layer in words
                (0x1228, 640),         // SET_ZT_SIZE_A: the row in texels
                (0x122C, 480),         // SET_ZT_SIZE_B
                (0x1230, 1),           // SET_ZT_SIZE_C: one layer
                (0x1538, 1),           // SET_ZT_SELECT
                (0x0FF4, 640 << 16),   // SET_SURFACE_CLIP_HORIZONTAL: x 0, width 640
                (0x0FF8, 480 << 16),   // SET_SURFACE_CLIP_VERTICAL
                (0x0D6C, 640 << 16),   // SET_CLEAR_RECT_HORIZONTAL
                (0x0D70, 480 << 16),   // SET_CLEAR_RECT_VERTICAL
            ]
        );
        // No depth target, two colour targets: the clip is the smaller one's.
        let small = Surface3d::color_blocklinear(GpuPtr(0x80_2000_0000), 320, 200, SurfaceFormat::Rgba8).unwrap();
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_targets(&[&color, &small], None);
        let m = targets(&pb, 2);
        assert_eq!(m.len(), 9 + 9 + 1 + 1 + 2 + 2);
        assert_eq!(m[9..15], [(0x0840, 0x80), (0x0844, 0x2000_0000), (0x0848, 320), (0x084C, 200), (0x0850, 0xD5), (0x0854, 0x40)]);
        assert_eq!(m[18..], [(0x121C, 0x0FAC_6882), (0x1538, 0), (0x0FF4, 320 << 16), (0x0FF8, 200 << 16), (0x0D6C, 320 << 16), (0x0D70, 200 << 16)]);

        // Viewport, scissor, cull, depth, blend, colour mask.
        let state = RasterState {
            viewport: [16.0, 32.0, 640.0, 480.0],
            scissor: Some([10, 20, 300, 200]),
            cull: Cull::Back,
            depth_test: true,
            depth_write: true,
            depth_func: Compare::LessEqual,
            blend: Some(Blend::PREMUL_OVER),
            color_mask: 0b0111,
        };
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_raster(&state);
        assert_eq!(pb.words.len(), 38);
        assert_eq!(
            methods(&pb),
            vec![
                (0x0A00, 320f32.to_bits()),   // SET_VIEWPORT_SCALE_X(0): width / 2
                (0x0A04, (-240f32).to_bits()), // SCALE_Y: -height / 2, clip y = +1 at the top row
                (0x0A08, 1f32.to_bits()),     // SCALE_Z
                (0x0A0C, 336f32.to_bits()),   // OFFSET_X: x + width / 2
                (0x0A10, 272f32.to_bits()),   // OFFSET_Y
                (0x0A14, 0f32.to_bits()),     // OFFSET_Z
                (0x0C00, 16 | 640 << 16),     // SET_VIEWPORT_CLIP_HORIZONTAL(0): x0, width
                (0x0C04, 32 | 480 << 16),     // _VERTICAL: y0, height
                (0x0C08, 0f32.to_bits()),     // MIN_Z
                (0x0C0C, 1f32.to_bits()),     // MAX_Z
                (0x0E00, 1),                  // SET_SCISSOR_ENABLE(0)
                (0x0E04, 10 | 310 << 16),     // _HORIZONTAL: xmin, xmax
                (0x0E08, 20 | 220 << 16),     // _VERTICAL: ymin, ymax
                (0x1918, 1),                  // OGL_SET_CULL
                (0x191C, 0x0901),             // OGL_SET_FRONT_FACE: CCW
                (0x1920, 0x0405),             // OGL_SET_CULL_FACE: BACK
                (0x12CC, 1),                  // SET_DEPTH_TEST
                (0x12E8, 1),                  // SET_DEPTH_WRITE
                (0x130C, 0x0203),             // SET_DEPTH_FUNC: LEQUAL
                (0x1E00, 1),                  // SET_BLEND_SEPARATE_FOR_ALPHA
                (0x1E04, 0x8006),             // COLOR_OP: add
                (0x1E08, 0x4001),             // COLOR_SOURCE_COEFF: one
                (0x1E0C, 0x4303),             // COLOR_DEST_COEFF: 1 - source alpha
                (0x1E10, 0x8006),             // ALPHA_OP
                (0x1E14, 0x4001),             // ALPHA_SOURCE_COEFF
                (0x1E18, 0x4303),             // ALPHA_DEST_COEFF
                (0x1360, 1),                  // SET_BLEND(0)
                (0x1A00, 0x0111),             // SET_CT_WRITE(0): R, G, B
            ]
        );
        // A signed Y extent inverts the transform, retaining the same clip.
        let mut inverted = PushBuf::new();
        Push3d::new(&mut inverted).set_raster(&RasterState { viewport: [16., 512., 640., -480.], ..state });
        let mut expected = methods(&pb);
        expected[1] = (0x0A04, 240f32.to_bits());
        assert_eq!(methods(&inverted), expected);

        // Everything off: no scissor, no cull, no blend.
        let off = RasterState { scissor: None, cull: Cull::None, depth_test: false, depth_write: false, depth_func: Compare::Always, blend: None, color_mask: 0xF, ..state };
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_raster(&off);
        assert_eq!(pb.words.len(), 28);
        let m = methods(&pb);
        assert_eq!(m[10..], [(0x0E00, 0), (0x1918, 0), (0x191C, 0x0901), (0x1920, 0x0405), (0x12CC, 0), (0x12E8, 0), (0x130C, 0x0207), (0x1360, 0), (0x1A00, 0x1111)]);
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_raster(&RasterState { scissor: Some([10, 20000, u32::MAX, 1]), ..off });
        assert_eq!(methods(&pb)[10..13], [(0x0E00, 1), (0x0E04, 0x4000_000A), (0x0E08, 0x4000_4000)]);

        // Clears: colour and depth behind one CLEAR_SURFACE.
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).clear(Some((0, [1.0, 0.5, 0.25, 1.0])), Some(1.0));
        assert_eq!(pb.words.len(), 9);
        assert_eq!(methods(&pb), vec![(0x0D80, 1f32.to_bits()), (0x0D84, 0.5f32.to_bits()), (0x0D88, 0.25f32.to_bits()), (0x0D8C, 1f32.to_bits()), (0x0D90, 1f32.to_bits()), (0x19D0, 0x3D)]);
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).clear(Some((2, [0.0; 4])), None);
        assert_eq!(methods(&pb).last(), Some(&(0x19D0, 0x3C | 2 << 6)));
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).clear(None, Some(0.0));
        assert_eq!(methods(&pb), vec![(0x0D90, 0), (0x19D0, 1)]);
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).clear(None, None);
        assert!(pb.words.is_empty());

        // Streams and attributes, bank 0, pools, programs.
        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_streams(
            &[VertexStream { ptr: GpuPtr(0x80_0010_0000), len: 96, stride: 16, per_instance: false }, VertexStream { ptr: GpuPtr(0x80_0020_0000), len: 0x1_0000_0040, stride: 64, per_instance: true }],
            &[VertexAttr { stream: 0, offset: 0, lanes: 2 }, VertexAttr { stream: 1, offset: 12, lanes: 4 }, VertexAttr { stream: 1, offset: 28, lanes: 3 }, VertexAttr { stream: 1, offset: 40, lanes: 1 }],
        );
        let m = methods(&pb);
        assert_eq!(pb.words.len(), 9 + 10 + 33);
        assert_eq!(
            m[..13],
            [
                (0x1C00, 16 | 0x1000),  // SET_VERTEX_STREAM_A_FORMAT(0): stride, enabled
                (0x1C04, 0x80),         // _LOCATION_A
                (0x1C08, 0x0010_0000),  // _LOCATION_B
                (0x0600, 0),            // SET_VERTEX_STREAM_SIZE_A(0)
                (0x0604, 96),           // _SIZE_B
                (0x1880, 0),            // SET_VERTEX_STREAM_INSTANCE_A(0)
                (0x1C10, 64 | 0x1000),  // stream 1
                (0x1C14, 0x80),
                (0x1C18, 0x0020_0000),
                (0x1C1C, 1),
                (0x0608, 1),
                (0x060C, 0x40),
                (0x1884, 1),
            ]
        );
        let float = 7 << 27;
        assert_eq!(m[13..17], [(0x1160, float | 0x04 << 21), (0x1164, float | 0x01 << 21 | 12 << 7 | 1), (0x1168, float | 0x02 << 21 | 28 << 7 | 1), (0x116C, float | 0x12 << 21 | 40 << 7 | 1)]);
        assert!(m[17..].iter().enumerate().all(|(k, &w)| w == (0x1170 + 4 * k as u32, 0x3A40_0040)), "the other 28 attributes are inactive");
        assert_eq!(m.last(), Some(&(0x11DC, 0x3A40_0040)));

        let mut pb = PushBuf::new();
        let mut p = Push3d::new(&mut pb);
        p.set_cbuf0(Stage::Fragment, GpuPtr(0x80_0030_0100), 0x380);
        p.set_pools(GpuPtr(0x80_0040_0000), 64, GpuPtr(0x80_0050_0000), 16);
        p.set_programs(&StageCode { addr: GpuPtr(0x80_0060_0000), reg_count: 12 }, &StageCode { addr: GpuPtr(0x80_0070_0000), reg_count: 9 });
        assert_eq!(pb.words.len(), 6 + 14 + 18);
        assert_eq!(
            methods(&pb),
            vec![
                (0x2380, 0x400),        // SET_CONSTANT_BUFFER_SELECTOR_A: size
                (0x2384, 0x80),         // _B: address upper
                (0x2388, 0x0030_0100),  // _C: address lower
                (0x2490, 1),            // BIND_GROUP_CONSTANT_BUFFER(4): valid, slot 0
                (0x155C, 0x80),         // SET_TEX_SAMPLER_POOL_A
                (0x1560, 0x0050_0000),
                (0x1564, 15),           // _C: last index
                (0x1574, 0x80),         // SET_TEX_HEADER_POOL_A
                (0x1578, 0x0040_0000),
                (0x157C, 63),
                (0x1428, 0),
                (0x1424, 0),
                (0x1288, 0),
                (0x2040, 0x11),         // SET_PIPELINE_SHADER(1): enabled, VERTEX
                (0x2054, 0x80),         // SET_PIPELINE_PROGRAM_ADDRESS_A(1)
                (0x2058, 0x0060_0000),
                (0x205C, 1),
                (0x204C, 12),           // SET_PIPELINE_REGISTER_COUNT(1)
                (0x2050, 0),            // SET_PIPELINE_BINDING(1): group 0
                (0x2140, 0x51),         // SET_PIPELINE_SHADER(5): enabled, PIXEL
                (0x2154, 0x80),
                (0x2158, 0x0070_0000),
                (0x215C, 1),
                (0x214C, 9),
                (0x2150, 4),            // group 4
            ]
        );

        // An instanced draw: 10 words whatever the instance count, the instances iterated
        // with ids from the first, triangles.
        let control = 1 << 9;
        for instances in [1, 1000, u32::MAX] {
            let mut pb = PushBuf::new();
            Push3d::new(&mut pb).draw(6, 70_000, 3, instances);
            assert_eq!(pb.words.len(), 10, "{instances} instances");
            assert_eq!(methods(&pb), vec![(0x1970, 4), (0x1438, 3), (0x0260, control), (0x0264, instances), (0x0270, 6), (0x0274, 70_000)]);
        }
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).draw(0, 0, 0, 5);
        Push3d::new(&mut pb).draw(0, 3, 0, 0);
        assert!(pb.words.is_empty(), "an empty draw encodes nothing");

        // The start state: 315 words, ending with no stage program and no constant buffer bound.
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).init_state();
        assert_eq!(pb.words.len(), 315);
        let m = methods(&pb);
        for pair in [(0x13AC, 0), (0x1534, 1), (0x0A18, 0x6420), (0x193C, 0x19), (0x1948, 1), (0x12E4, 1)] {
            assert!(m.contains(&pair), "missing {pair:#x?}");
        }
        assert!(m.contains(&(0x10F8, 0x10)) && m.contains(&(0x192C, 1)) && m.contains(&(0x0D7C, 1)) && m.contains(&(0x121C, 0x0FAC_6880)));
        assert_eq!((0..8).map(|i| m.iter().filter(|w| *w == &(0x1A00 + 4 * i, 0x1111)).count()).sum::<usize>(), 8);
        assert_eq!(m[m.len() - 11..m.len() - 5], [(0x2000, 0x00), (0x2040, 0x10), (0x2080, 0x20), (0x20C0, 0x30), (0x2100, 0x40), (0x2140, 0x50)]);
        assert_eq!(m[m.len() - 5..], [(0x2410, 0), (0x2430, 0), (0x2450, 0), (0x2470, 0), (0x2490, 0)]);
    }

    #[test]
    fn push3d_draw_indexed_words_match_header() {
        // The class header's numbers, as literals: the 32-bit and 16-bit one-word draws are
        // FIRST 0x17e4 / 0x17e8 and SUBSEQUENT 0x17f0 / 0x17f4 (0x17e8 is the 16-bit FIRST, not
        // the 32-bit SUBSEQUENT), with the vertex-array word's fields.
        // The index buffer: address, bytes, index size, base vertex 0. 10 words.
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_index_buffer(GpuPtr(0x12_3456_7000), 0x1_0000_0600, true);
        assert_eq!(pb.words.len(), 10);
        assert_eq!(methods(&pb), vec![(0x17C8, 0x12), (0x17CC, 0x3456_7000), (0x0238, 1), (0x023C, 0x600), (0x17D8, 2), (0x1434, 0)]);
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).set_index_buffer(GpuPtr(0x8000), 12, false);
        assert_eq!(methods(&pb)[4], (0x17D8, 1), "16-bit indices are INDEX_SIZE_TWO_BYTES");

        // 1000 instances from instance 3: 9 words, the control words and the index range
        // behind one incrementing header over 0x0260..0x026c; any count, either index size.
        for (wide, instances) in [(true, 1000), (false, 1), (true, u32::MAX)] {
            let mut pb = PushBuf::new();
            Push3d::new(&mut pb).draw_indexed(70_000, 5000, wide, 3, instances);
            assert_eq!(pb.words.len(), 9);
            assert_eq!(decode_header(pb.words[4]).1, 4, "one header, four words");
            assert_eq!(methods(&pb), vec![(0x1970, 4), (0x1438, 3), (0x0260, 1 << 9), (0x0264, instances), (0x0268, 70_000), (0x026C, 5000)]);
        }
        let mut pb = PushBuf::new();
        Push3d::new(&mut pb).draw_indexed(0, 0, true, 0, 5);
        Push3d::new(&mut pb).draw_indexed(0, 3, false, 0, 0);
        assert!(pb.words.is_empty(), "an empty draw encodes nothing");
    }
}
