//! Clean-room RDNA2 / RDNA3 / GCN5 3D render pipeline state, SPI resource descriptors (`V#`/`T#`/`S#`),
//! and PM4 draw & compute dispatch emitters.
//!
//! Reference: `os/docs/hw/amd/rdna-gcn-isa.md` (`amd.rdna-gcn-isa r1`).

use crate::pci::AmdGpuFamily;
use crate::pm4::{event_type, Pm4Buf};
use crate::regs::pm4_reg;

/// Required byte alignment for AMD uniform/constant buffer bindings.
pub const UBO_ALIGN: usize = 256;

/// Linear color render-target pixel layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorTargetFormat {
    Bgra8888Linear,
    Rgba8888Linear,
    Xrgb8888Linear,
}

impl ColorTargetFormat {
    /// Pack `[r, g, b, a]` normalized floats (`0.0..=1.0`) into one 32-bit pixel word.
    pub fn pack_clear_word(self, rgba: [f32; 4]) -> u32 {
        let q = |v: f32| -> u8 {
            let c = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
            (c * 255.0 + 0.5) as u8
        };
        let (r, g, b, a) = (q(rgba[0]), q(rgba[1]), q(rgba[2]), q(rgba[3]));
        match self {
            Self::Rgba8888Linear => u32::from_le_bytes([r, g, b, a]),
            Self::Bgra8888Linear => u32::from_le_bytes([b, g, r, a]),
            Self::Xrgb8888Linear => u32::from_le_bytes([b, g, r, 0xFF]),
        }
    }

    /// Encode `CB_COLOR0_INFO` register word (FORMAT = 8_8_8_8, NUMBER_TYPE = UNORM, COMP_SWAP).
    pub const fn cb_color_info(self) -> u32 {
        let format_8888 = 10u32 << 2; // COLOR_8_8_8_8
        let comp_swap = match self {
            Self::Rgba8888Linear => 0u32 << 8, // STD (RGBA)
            Self::Bgra8888Linear | Self::Xrgb8888Linear => 1u32 << 8, // ALT (BGRA)
        };
        let number_unorm = 0u32 << 10;
        let linear_general = 1u32 << 15;
        format_8888 | comp_swap | number_unorm | linear_general
    }
}

/// Supported sampled 2D texture formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexFormat {
    Rgba8Unorm,
    Bgra8Unorm,
    R8Unorm,
    Rg8Unorm,
    Rgba32F,
    R32F,
    R32Uint,
}

impl TexFormat {
    pub const fn bpp(self) -> u32 {
        match self {
            Self::R8Unorm => 1,
            Self::Rg8Unorm => 2,
            Self::Rgba8Unorm | Self::Bgra8Unorm | Self::R32F | Self::R32Uint => 4,
            Self::Rgba32F => 16,
        }
    }

    /// Encoded `(data_format, num_format, dst_sel)` tuple for `SQ_IMG_RSRC` (`T#`).
    pub const fn img_format_bits(self) -> (u32, u32, u32) {
        // dst_sel: 4=R, 5=G, 6=B, 7=A, 0=0.0, 1=1.0
        const SEL_RGBA: u32 = 4 | (5 << 3) | (6 << 6) | (7 << 9);
        const SEL_BGRA: u32 = 6 | (5 << 3) | (4 << 6) | (7 << 9);
        const SEL_R001: u32 = 4 | (0 << 3) | (0 << 6) | (1 << 9);
        const SEL_RG01: u32 = 4 | (5 << 3) | (0 << 6) | (1 << 9);
        match self {
            Self::Rgba8Unorm => (10, 0, SEL_RGBA), // IMG_DATA_FORMAT_8_8_8_8, UNORM
            Self::Bgra8Unorm => (10, 0, SEL_BGRA),
            Self::R8Unorm => (1, 0, SEL_R001),     // IMG_DATA_FORMAT_8, UNORM
            Self::Rg8Unorm => (3, 0, SEL_RG01),    // IMG_DATA_FORMAT_8_8, UNORM
            Self::Rgba32F => (14, 7, SEL_RGBA),    // IMG_DATA_FORMAT_32_32_32_32, FLOAT
            Self::R32F => (4, 7, SEL_R001),        // IMG_DATA_FORMAT_32, FLOAT
            Self::R32Uint => (4, 4, SEL_R001),     // IMG_DATA_FORMAT_32, UINT
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Nearest = 0,
    Linear = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapMode {
    Repeat = 0,
    ClampToEdge = 1,
    ClampToBorder = 2,
    MirroredRepeat = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Opaque,
    PremultipliedAlpha,
    StraightAlpha,
    Additive,
}

impl BlendMode {
    /// Encode `CB_BLEND0_CONTROL` register word.
    pub const fn cb_blend_control(self) -> u32 {
        // Blend factors: ZERO=0, ONE=1, SRC_ALPHA=4, ONE_MINUS_SRC_ALPHA=5; COMB_ADD=0.
        const ENABLE: u32 = 1 << 30;
        const SEPARATE_ALPHA: u32 = 1 << 29;
        const fn pack(c_src: u32, c_dst: u32, a_src: u32, a_dst: u32) -> u32 {
            ENABLE
                | SEPARATE_ALPHA
                | (c_src & 0x1F)
                | ((c_dst & 0x1F) << 8)
                | ((a_src & 0x1F) << 16)
                | ((a_dst & 0x1F) << 24)
        }
        match self {
            Self::Opaque => 0,
            Self::PremultipliedAlpha => pack(1, 5, 1, 5), // ONE, 1-SRC_A
            Self::StraightAlpha => pack(4, 5, 1, 5),      // SRC_A, 1-SRC_A
            Self::Additive => pack(1, 1, 1, 1),           // ONE, ONE
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexType {
    Uint16,
    Uint32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawMode {
    Points = 1,
    Lines = 2,
    Triangles = 4,
    TriangleStrip = 6,
}

/// 128-bit AMD SPI buffer resource descriptor (`V#` / `SQ_BUF_RSRC`, 4 dwords).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SqBufRsrc {
    pub words: [u32; 4],
}

impl SqBufRsrc {
    /// Build a raw untyped 32-bit buffer descriptor (`V#`) for `MUBUF` / `SMEM` loads.
    pub fn raw(family: AmdGpuFamily, base_va: u64, num_bytes: u32, stride_bytes: u16) -> Self {
        let dw0 = base_va as u32;
        let dw1 = ((base_va >> 32) as u32 & 0xFFFF) | (u32::from(stride_bytes & 0x3FFF) << 16);
        let dw2 = num_bytes;
        // DST_SEL = XYZW (4,5,6,7)
        let dst_sel = 4u32 | (5 << 3) | (6 << 6) | (7 << 9);
        let dw3 = match family {
            AmdGpuFamily::Gfx9Vega => {
                // GFX9: DATA_FORMAT=32 (4) [18:15], NUM_FORMAT=UINT (4) [14:12]
                dst_sel | (4 << 12) | (4 << 15)
            }
            _ => {
                // GFX10.3 / GFX11 / GFX11.5 / GFX12: FORMAT=BUF_FMT_32_UINT (4) [18:12], OOB_SELECT=3 [29:28]
                dst_sel | (4 << 12) | (3 << 28)
            }
        };
        Self { words: [dw0, dw1, dw2, dw3] }
    }
}

/// 256-bit AMD SPI linear 2D texture resource descriptor (`T#` / `SQ_IMG_RSRC`, 8 dwords).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SqImgRsrc {
    pub words: [u32; 8],
}

impl SqImgRsrc {
    /// Build a linear 2D image resource descriptor (`T#`) for `MIMG` sampling.
    pub fn linear_2d(
        family: AmdGpuFamily,
        base_va: u64,
        width: u32,
        height: u32,
        pitch_pixels: u32,
        format: TexFormat,
    ) -> Self {
        let (data_fmt, num_fmt, dst_sel) = format.img_format_bits();
        let w_m1 = width.saturating_sub(1) & 0x3FFF;
        let h_m1 = height.saturating_sub(1) & 0x3FFF;
        let pitch_m1 = pitch_pixels.saturating_sub(1) & 0x3FFF;
        let base256 = base_va >> 8;

        let dw0 = base256 as u32;
        let dw1 = match family {
            AmdGpuFamily::Gfx9Vega => {
                ((base256 >> 32) as u32 & 0xFF) | (data_fmt << 20) | (num_fmt << 26)
            }
            _ => {
                // GFX10.3/11 unified IMG_FORMAT in bits [28:20]
                ((base256 >> 32) as u32 & 0xFF) | (((data_fmt & 0x3F) | ((num_fmt & 0x7) << 6)) << 20)
            }
        };
        let dw2 = w_m1 | (h_m1 << 14);
        // TYPE = 9 (SQ_RSRC_IMG_2D) in bits [31:28], DST_SEL in [11:0]
        let dw3 = dst_sel | (9u32 << 28);
        let dw4 = pitch_m1;
        Self { words: [dw0, dw1, dw2, dw3, dw4, 0, 0, 0] }
    }
}

/// 128-bit AMD SPI texture sampler descriptor (`S#` / `SQ_IMG_SAMP`, 4 dwords).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SqImgSamp {
    pub words: [u32; 4],
}

impl SqImgSamp {
    pub fn new(filter: FilterMode, wrap_u: WrapMode, wrap_v: WrapMode) -> Self {
        let wrap_code = |w: WrapMode| -> u32 {
            match w {
                WrapMode::Repeat => 0,
                WrapMode::MirroredRepeat => 1,
                WrapMode::ClampToEdge => 2,
                WrapMode::ClampToBorder => 3,
            }
        };
        let f = match filter {
            FilterMode::Nearest => 0u32,
            FilterMode::Linear => 1u32,
        };
        let dw0 = wrap_code(wrap_u) | (wrap_code(wrap_v) << 3) | (wrap_code(wrap_v) << 6);
        let dw1 = 0;
        let dw2 = (f << 20) | (f << 22); // XY_MAG_FILTER | XY_MIN_FILTER
        let dw3 = 0; // border color transparent black
        Self { words: [dw0, dw1, dw2, dw3] }
    }
}

/// Byte offsets from the draw table pointer in s0..s1, shared with the ISA emitter.
/// A 64-byte V# header precedes groups of eight T# records and eight S# records.
pub mod draw_desc {
    pub const MAX_TEXTURES: usize = 64;
    pub const UNIFORM: usize = 0;
    const HEADER: usize = 64;
    const V_BYTES: usize = 16;
    pub const MAX_VERTEX_BUFS: usize = HEADER / V_BYTES - 1;
    pub const SLOTS_PER_GROUP: usize = 8;
    const T_BYTES: usize = 32;
    const S_BYTES: usize = 16;
    const GROUP_BYTES: usize = SLOTS_PER_GROUP * (T_BYTES + S_BYTES);

    pub const fn vertex(slot: usize) -> usize {
        (slot + 1) * V_BYTES
    }

    const fn group_base(slot: usize) -> usize {
        HEADER + slot / SLOTS_PER_GROUP * GROUP_BYTES
    }

    pub const fn texture(slot: usize) -> usize {
        group_base(slot) + slot % SLOTS_PER_GROUP * T_BYTES
    }

    pub const fn sampler(slot: usize) -> usize {
        group_base(slot) + SLOTS_PER_GROUP * T_BYTES + slot % SLOTS_PER_GROUP * S_BYTES
    }

    pub const fn table_bytes(slots: usize) -> usize {
        HEADER + slots.div_ceil(SLOTS_PER_GROUP) * GROUP_BYTES
    }
}

/// Linear 2D color render target bound to `CB_COLOR0_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderTarget {
    pub gpu_va: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: ColorTargetFormat,
}

/// Viewport transform & hardware scissor rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub min_z: f32,
    pub max_z: f32,
    pub scissor_min_x: u16,
    pub scissor_min_y: u16,
    pub scissor_max_x: u16,
    pub scissor_max_y: u16,
}

impl Viewport {
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
            min_z: 0.0,
            max_z: 1.0,
            scissor_min_x: 0,
            scissor_min_y: 0,
            scissor_max_x: width.min(u32::from(u16::MAX)) as u16,
            scissor_max_y: height.min(u32::from(u16::MAX)) as u16,
        }
    }
}

/// Uploaded shader program entry point and hardware `SPI_SHADER_PGM_RSRC1/2` descriptors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AmdStageCode {
    pub code_va: u64,
    pub rsrc1: u32,
    pub rsrc2: u32,
    pub rsrc3: u32,
    pub vgpr_count: u16,
    pub sgpr_count: u16,
    pub lds_blocks: u16,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
    pub ps_input_ena: u32,
    pub ps_input_addr: u32,
}

/// Complete single 3D draw submission record for `AmdDevice::submit_frame`.
#[derive(Clone, Copy, Debug)]
pub struct AmdDrawCall<'a> {
    pub vertex_shader: AmdStageCode,
    pub fragment_shader: AmdStageCode,
    pub draw_mode: DrawMode,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub draw_start: u32,
    pub index_buf: Option<(u64, IndexType, u32)>,
    pub vertex_bufs: &'a [SqBufRsrc],
    pub uniform_buf: Option<SqBufRsrc>,
    pub textures: &'a [SqImgRsrc],
    pub samplers: &'a [SqImgSamp],
    pub varying_count: u8,
    pub varying_flat_mask: u32,
    pub blend: BlendMode,
    pub depth_test: bool,
    pub viewport: Viewport,
}

/// Compute user SGPRs hold the parameter VA followed by the dispatch grid.
/// Hardware appends the enabled workgroup IDs after the user SGPRs.
pub const COMPUTE_GRID_SGPR: u8 = 2;
pub const COMPUTE_USER_SGPRS: u8 = COMPUTE_GRID_SGPR + 3;

/// Complete single compute dispatch record for `AmdDevice::submit_compute`.
#[derive(Clone, Copy, Debug)]
pub struct AmdComputeDispatch<'a> {
    pub shader: AmdStageCode,
    pub grid: [u32; 3],
    pub workgroup: [u32; 3],
    /// Extra words after the parameter VA and grid for shaders declaring more user SGPRs.
    pub user_data: &'a [u32],
    pub param_va: u64,
}

/// Emit `CB_COLOR0_*` render-target registers into `pm4`.
pub fn emit_render_target(pm4: &mut Pm4Buf, _family: AmdGpuFamily, rt: RenderTarget) {
    let base256 = rt.gpu_va >> 8;
    let pitch_pixels = (rt.stride_bytes / 4).max(rt.width);
    let pitch_tile_max = pitch_pixels.div_ceil(8).saturating_sub(1);
    let slice_tile_max = (pitch_pixels.div_ceil(8) * rt.height.div_ceil(8)).saturating_sub(1);

    pm4.set_context_reg(
        pm4_reg::CB_COLOR0_BASE,
        &[
            base256 as u32,
            pitch_tile_max,
            slice_tile_max,
            0, // CB_COLOR0_VIEW
            rt.format.cb_color_info(),
            // CB_COLOR0_ATTRIB: encode width/height for linear target inspection
            ((rt.width & 0xFFFF) | ((rt.height & 0xFFFF) << 16)),
        ],
    );
    pm4.set_context_reg(pm4_reg::CB_COLOR0_BASE_EXT, &[(base256 >> 32) as u32]);
    pm4.set_context_reg(pm4_reg::CB_TARGET_MASK, &[0x0000_000F]);
    pm4.set_context_reg(pm4_reg::CB_SHADER_MASK, &[0x0000_000F]);
    // CB_COLOR_CONTROL: MODE = CB_NORMAL (1 << 4), ROP3 = COPY (0xCC << 16)
    pm4.set_context_reg(pm4_reg::CB_COLOR_CONTROL, &[(1 << 4) | (0xCC << 16)]);
}

/// Emit a hardware render-target fast clear pass (`CB_COLOR0_CLEAR_WORD0` + `EVENT_WRITE(CB_FAST_CLEAR)`).
pub fn emit_clear_pass(
    pm4: &mut Pm4Buf,
    family: AmdGpuFamily,
    rt: RenderTarget,
    clear_rgba: [f32; 4],
) {
    emit_render_target(pm4, family, rt);
    let packed = rt.format.pack_clear_word(clear_rgba);
    pm4.set_context_reg(
        pm4_reg::CB_COLOR0_CLEAR_WORD0,
        &[packed, rt.stride_bytes],
    );
    pm4.event_write(event_type::CB_FAST_CLEAR, 4);
}

/// Emit complete PM4 state + draw commands for one [`AmdDrawCall`].
/// `desc_table_va` points to the uploaded [draw descriptor table](draw_desc).
pub fn emit_draw(
    pm4: &mut Pm4Buf,
    _family: AmdGpuFamily,
    draw: &AmdDrawCall<'_>,
    desc_table_va: u64,
) {
    // 1. Viewport & scissor.
    let vp = draw.viewport;
    let xscale = vp.width * 0.5;
    let xoffset = vp.x + xscale;
    let yscale = -vp.height * 0.5;
    let yoffset = vp.y + vp.height * 0.5;
    let zscale = vp.max_z - vp.min_z;
    let zoffset = vp.min_z;
    pm4.set_context_reg(
        pm4_reg::PA_CL_VPORT_XSCALE,
        &[
            xscale.to_bits(),
            xoffset.to_bits(),
            yscale.to_bits(),
            yoffset.to_bits(),
            zscale.to_bits(),
            zoffset.to_bits(),
        ],
    );
    let tl = u32::from(vp.scissor_min_x) | (u32::from(vp.scissor_min_y) << 16) | (1u32 << 31);
    let br = u32::from(vp.scissor_max_x) | (u32::from(vp.scissor_max_y) << 16);
    pm4.set_context_reg(pm4_reg::PA_SC_GENERIC_SCISSOR_TL, &[tl, br]);
    pm4.set_context_reg(pm4_reg::PA_SC_VPORT_SCISSOR_0_TL, &[tl, br]);

    // 2. Rasterizer, depth, and blend control.
    pm4.set_context_reg(pm4_reg::CB_BLEND0_CONTROL, &[draw.blend.cb_blend_control()]);
    let depth_cntl = if draw.depth_test {
        (1 << 1) | (1 << 2) | (3 << 4) // Z_ENABLE | Z_WRITE_ENABLE | ZFUNC=LEQUAL
    } else {
        0
    };
    pm4.set_context_reg(pm4_reg::DB_DEPTH_CONTROL, &[depth_cntl]);
    let db_shader = if draw.fragment_shader.uses_discard { 1 << 6 } else { 0 }; // KILL_ENABLE
    pm4.set_context_reg(pm4_reg::DB_SHADER_CONTROL, &[db_shader]);
    pm4.set_context_reg(pm4_reg::PA_CL_CLIP_CNTL, &[1 << 19]); // DX_CLIP_SPACE_DEF (0..1 Z)
    pm4.set_context_reg(pm4_reg::PA_SU_SC_MODE_CNTL, &[0]); // no face cull for 2D/UI quads
    pm4.set_context_reg(pm4_reg::SPI_SHADER_COL_FORMAT, &[4]); // 32_ABGR / UNORM8 export
    pm4.set_context_reg(pm4_reg::SPI_SHADER_Z_FORMAT, &[0]);

    // 3. SPI VS->PS varying linkage.
    let vs_out_export_count = draw.varying_count.saturating_sub(1);
    pm4.set_context_reg(pm4_reg::SPI_VS_OUT_CONFIG, &[u32::from(vs_out_export_count) << 1]);
    pm4.set_context_reg(
        pm4_reg::SPI_PS_INPUT_ENA,
        &[draw.fragment_shader.ps_input_ena, draw.fragment_shader.ps_input_addr],
    );
    pm4.set_context_reg(pm4_reg::SPI_BARYC_CNTL, &[0]);
    for i in 0..usize::from(draw.varying_count.min(32)) {
        let flat = ((draw.varying_flat_mask >> i) & 1) << 10;
        let cntl = (i as u32) | flat;
        pm4.set_context_reg(pm4_reg::SPI_PS_INPUT_CNTL_0 + (i as u32), &[cntl]);
    }

    // 4. Bind VS & PS shader code + descriptor table pointer in `USER_DATA_0..1`.
    let vs = draw.vertex_shader;
    pm4.set_sh_reg(
        pm4_reg::SPI_SHADER_PGM_LO_VS,
        &[
            (vs.code_va >> 8) as u32,
            (vs.code_va >> 40) as u32,
            vs.rsrc1,
            vs.rsrc2,
            desc_table_va as u32,
            (desc_table_va >> 32) as u32,
        ],
        false,
    );
    let ps = draw.fragment_shader;
    pm4.set_sh_reg(
        pm4_reg::SPI_SHADER_PGM_LO_PS,
        &[
            (ps.code_va >> 8) as u32,
            (ps.code_va >> 40) as u32,
            ps.rsrc1,
            ps.rsrc2,
            desc_table_va as u32,
            (desc_table_va >> 32) as u32,
        ],
        false,
    );

    // 5. Primitive topology, instance count, and draw call.
    pm4.set_uconfig_reg(pm4_reg::VGT_PRIMITIVE_TYPE, &[draw.draw_mode as u32]);
    pm4.num_instances(draw.instance_count.max(1));

    if let Some((idx_va, idx_ty, idx_count)) = draw.index_buf {
        pm4.index_type(idx_ty == IndexType::Uint32);
        // DI_SRC_SEL_DMA (0)
        pm4.draw_index_2(idx_count, idx_va, idx_count, 0);
    } else {
        // DI_SRC_SEL_AUTO_INDEX (2)
        pm4.draw_index_auto(draw.vertex_count, 2);
    }
}

/// Emit PM4 compute state + `DISPATCH_DIRECT` into `pm4`.
pub fn emit_compute_dispatch(
    pm4: &mut Pm4Buf,
    _family: AmdGpuFamily,
    dispatch: &AmdComputeDispatch<'_>,
) {
    let s = dispatch.shader;
    pm4.set_sh_reg(
        pm4_reg::COMPUTE_PGM_LO,
        &[(s.code_va >> 8) as u32, (s.code_va >> 40) as u32],
        true,
    );
    pm4.set_sh_reg(pm4_reg::COMPUTE_PGM_RSRC1, &[s.rsrc1, s.rsrc2], true);
    pm4.set_sh_reg(
        pm4_reg::COMPUTE_NUM_THREAD_X,
        &[
            dispatch.workgroup[0].max(1),
            dispatch.workgroup[1].max(1),
            dispatch.workgroup[2].max(1),
        ],
        true,
    );
    pm4.set_sh_reg(pm4_reg::COMPUTE_RESOURCE_LIMITS, &[0], true);

    // Match DISPATCH_DIRECT's minimum of one group per dimension.
    let grid = dispatch.grid.map(|n| n.max(1));
    let mut ud = [0; COMPUTE_USER_SGPRS as usize];
    ud[0] = dispatch.param_va as u32;
    ud[1] = (dispatch.param_va >> 32) as u32;
    ud[COMPUTE_GRID_SGPR as usize..].copy_from_slice(&grid);
    pm4.set_sh_reg(pm4_reg::COMPUTE_USER_DATA_0, &ud, true);
    pm4.set_sh_reg(
        pm4_reg::COMPUTE_USER_DATA_0 + u32::from(COMPUTE_USER_SGPRS),
        dispatch.user_data,
        true,
    );

    // COMPUTE_SHADER_EN (1) | PARTIAL_TG_EN (1 << 1)
    pm4.dispatch_direct(grid[0], grid[1], grid[2], 0x3);
    pm4.event_write(event_type::CS_PARTIAL_FLUSH, 4);
}
