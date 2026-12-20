//! Ready-to-submit offline GPU payload builders for bring-up milestones G1a, G1b, and G2.
//!
//! Each builder packs its shaders, descriptor tables, uniform buffers, and control streams into
//! one contiguous GPU-ready buffer at caller-supplied `payload_base_va` and `shader_base_va`,
//! returning the exact GPU VAs and sizes needed for `CDM` or `TA`+`3D` ring submission.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::desc::{
    check_aligned_va, check_usc_va, usc_addr_offset, CdmLaunchDesc, CdmMode, CdmStreamBuilder,
    CfBinding, CfBindingHeader, CoefficientSource, CrIspZlsPixels, CrPppControl, DescError,
    IspBackgroundDesc, LinearSurfaceTarget, PbeDescriptor, PppCull, PppCull2,
    PppDepthBiasScissor, PppFragmentControl, PppFragmentFace, PppFragmentFace2,
    PppFragmentShader, PppOutputSelect, PppRegionClip, PppStateRecord, PppVaryingCounts,
    PppViewport, PrimitiveTopology, RenderTargetGeometry, ResourceCounts, SamplerDesc, ScissorDesc,
    ShadeModel, Texture2dDesc, TileDims, UscSharedLayout, UscStreamBuilder, VdmStateDesc,
    VdmStreamBuilder, ZlsControlDesc, ZlsFormat,
};
use crate::isa::{
    build_bg_clear_shader, build_compute_fill_shader, build_eot_store_shader,
    build_textured_quad_fs, build_textured_quad_vs, IsaError,
};

mod work;
pub use work::*;
mod render;
pub use render::*;
mod pools;
pub use pools::*;

/// Errors returned while assembling an offline GPU payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadError {
    Desc(DescError),
    Isa(IsaError),
    InvalidWork,
}

impl From<DescError> for PayloadError {
    fn from(e: DescError) -> Self {
        Self::Desc(e)
    }
}

impl From<IsaError> for PayloadError {
    fn from(e: IsaError) -> Self {
        Self::Isa(e)
    }
}

/// Fill pattern for Milestone G1a (`build_compute_fill_cdm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeFillPattern {
    /// Solid 32-bit packed pixel (in target format byte order, e.g. `0xff00_00ff` for BGRA red).
    Solid(u32),
    /// Per-pixel XY gradient `(x & 0xff, y & 0xff, (x ^ y) & 0xff, 0xff)`.
    XyGradient,
}

/// Complete, contiguous GPU buffer and submission metadata for Milestone G1a (`CDM` compute fill).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputeFillPayload {
    pub bytes: Vec<u8>,
    pub base_va: u64,
    pub cdm_stream_va: u64,
    pub cdm_stream_size: u32,
    pub usc_va: u64,
    pub shader_va: u64,
    pub uniform_va: u64,
    pub global_size: [u32; 3],
    pub local_size: [u32; 3],
}

/// Milestone G1a: builds a complete `CDM` compute stream + `USC` control stream + uniform buffer +
/// verified AGX compute fill shader targeting `target`.
pub fn build_compute_fill_cdm(
    target: &LinearSurfaceTarget,
    pattern: ComputeFillPattern,
    payload_base_va: u64,
    shader_base_va: u64,
    emit_unk_g14x: bool,
) -> Result<ComputeFillPayload, PayloadError> {
    check_aligned_va(payload_base_va, 127)?;
    check_usc_va(shader_base_va)?;

    let xy_gradient = matches!(pattern, ComputeFillPattern::XyGradient);
    let solid_pixel = match pattern {
        ComputeFillPattern::Solid(px) => px,
        ComputeFillPattern::XyGradient => 0,
    };

    let mut arena = GpuArena::new(payload_base_va);
    let shader_bytes = build_compute_fill_shader(xy_gradient)?.finish_aligned_128();
    let shader_va = arena.push_aligned(&shader_bytes, 128);
    let shader_off = usc_addr_offset(shader_va, shader_base_va, 127)?;

    // Uniforms: u0_u1 = fb_va, u2 = width, u3 = height, u4 = stride_pixels, u5 = solid_pixel.
    let stride_pixels = target.stride_bytes() >> 2;
    let mut uniform_bytes = Vec::with_capacity(24);
    uniform_bytes.extend_from_slice(&target.gpu_va().to_le_bytes());
    uniform_bytes.extend_from_slice(&target.width().to_le_bytes());
    uniform_bytes.extend_from_slice(&target.height().to_le_bytes());
    uniform_bytes.extend_from_slice(&stride_pixels.to_le_bytes());
    uniform_bytes.extend_from_slice(&solid_pixel.to_le_bytes());
    let uniform_va = arena.push_aligned(&uniform_bytes, 16);

    let mut usc = UscStreamBuilder::new();
    usc.push_uniform(0, 12, uniform_va)?;
    usc.push_shared_vertex_compute(0)?;
    usc.push_shader(shader_off, false, 3)?;
    // Solid fill reaches r4 (10 half-regs), XY gradient reaches r5 (12 half-regs): 2 groups of 8 = 16.
    usc.push_registers(16, false, 0, 0)?;
    let usc_bytes = usc.finish_no_preshader();
    let usc_va = arena.push_aligned(&usc_bytes, 64);
    let usc_off = usc_addr_offset(usc_va, shader_base_va, 63)?;

    let local_size = [16u32, 16, 1];
    let global_size = [
        target.width().next_multiple_of(local_size[0]),
        target.height().next_multiple_of(local_size[1]),
        1,
    ];
    let mut cdm = CdmStreamBuilder::new();
    cdm.push_launch(&CdmLaunchDesc {
        counts: ResourceCounts { uniform_regs_half: 12, ..ResourceCounts::default() },
        usc_offset: usc_off,
        mode: CdmMode::Direct,
        global_size,
        local_size,
        indirect_va: 0,
        emit_unk_g14x,
    })?;
    cdm.push_barrier_all();
    let cdm_bytes = cdm.finish_bytes();
    let cdm_stream_size = cdm_bytes.len() as u32;
    let cdm_stream_va = arena.push_aligned(&cdm_bytes, 16);

    Ok(ComputeFillPayload {
        bytes: arena.finish(),
        base_va: payload_base_va,
        cdm_stream_va,
        cdm_stream_size,
        usc_va,
        shader_va,
        uniform_va,
        global_size,
        local_size,
    })
}

/// Complete, contiguous GPU buffer and `3D` pass state for Milestone G1b (`bg` clear + `eot` store).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clear3dPayload {
    pub vdm_stream_va: u64,
    pub scissor_va: u64,
    pub bytes: Vec<u8>,
    pub base_va: u64,
    pub bg: IspBackgroundDesc,
    pub eot: IspBackgroundDesc,
    pub pbe_va: u64,
    pub clear_color_va: u64,
    pub bg_shader_va: u64,
    pub eot_shader_va: u64,
    pub geom: RenderTargetGeometry,
    pub zls_ctrl_word: u64,
    pub isp_zls_pixels_word: u32,
    pub ppp_ctrl_word: u32,
    pub isp_merge_upper_x_bits: u32,
    pub isp_merge_upper_y_bits: u32,
    pub utile_width_px: u16,
    pub utile_height_px: u16,
    pub sample_size_bytes: u8,
}

/// Milestone G1b: builds the verified `bg` clear shader + `eot` `imgwblk` store shader + `PBE`
/// descriptor + `USC` control streams for a hardware 3D clear pass.
pub fn build_clear_3d_pass(
    target: &LinearSurfaceTarget,
    clear_rgba: [f32; 4],
    payload_base_va: u64,
    shader_base_va: u64,
) -> Result<Clear3dPayload, PayloadError> {
    check_aligned_va(payload_base_va, 127)?;
    check_usc_va(shader_base_va)?;

    let mut arena = GpuArena::new(payload_base_va);
    let bg_eot = build_bg_eot_bundle(
        &mut arena,
        target,
        clear_rgba,
        shader_base_va,
    )?;

    let geom = RenderTargetGeometry::compute(0, 0, target.width(), target.height(), TileDims::Tile32x32)?;
    let zls_ctrl_word = ZlsControlDesc::memoryless(ZlsFormat::Z32Float).encode_word();
    let isp_zls_pixels_word = CrIspZlsPixels { width: target.width(), height: target.height() }.encode_word()?;
    let ppp_ctrl_word = CrPppControl::default().encode_word();
    let tan_60 = f32::from_bits(0x3fdd_b3d9);

    let scissor = ScissorDesc::from_rect(target.width() as u16, target.height() as u16).encode_words()?;
    let scissor_va = arena.push_aligned(&words_to_bytes(&scissor), 16);
    let vdm_stream_va = arena.push_aligned(&VdmStreamBuilder::new().finish_bytes(), 16);
    Ok(Clear3dPayload {
        vdm_stream_va,
        scissor_va,
        bytes: arena.finish(),
        base_va: payload_base_va,
        bg: bg_eot.bg,
        eot: bg_eot.eot,
        pbe_va: bg_eot.pbe_va,
        clear_color_va: bg_eot.clear_color_va,
        bg_shader_va: bg_eot.bg_shader_va,
        eot_shader_va: bg_eot.eot_shader_va,
        geom,
        zls_ctrl_word,
        isp_zls_pixels_word,
        ppp_ctrl_word,
        isp_merge_upper_x_bits: (tan_60 / target.width() as f32).to_bits(),
        isp_merge_upper_y_bits: (tan_60 / target.height() as f32).to_bits(),
        utile_width_px: 32,
        utile_height_px: 32,
        sample_size_bytes: 8,
    })
}

/// Complete, contiguous GPU buffer and `TA`+`3D` pass state for Milestone G2 (textured quad).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TexturedQuadPayload {
    pub bytes: Vec<u8>,
    pub base_va: u64,
    pub vdm_stream_va: u64,
    pub vdm_stream_size: u32,
    pub ppp_state_va: u64,
    pub scissor_va: u64,
    pub vertex_buffer_va: u64,
    pub texture_desc_va: u64,
    pub sampler_desc_va: u64,
    pub pbe_va: u64,
    pub cf_bindings_va: u64,
    pub vs_usc_va: u64,
    pub fs_usc_va: u64,
    pub bg: IspBackgroundDesc,
    pub eot: IspBackgroundDesc,
    pub geom: RenderTargetGeometry,
    pub zls_ctrl_word: u64,
    pub isp_zls_pixels_word: u32,
    pub ppp_ctrl_word: u32,
    pub ppp_multisamplectl: u32,
    pub isp_merge_upper_x_bits: u32,
    pub isp_merge_upper_y_bits: u32,
    pub utile_width_px: u16,
    pub utile_height_px: u16,
    pub sample_size_bytes: u8,
}

/// Milestone G2: builds the complete `VDM` + `PPP` + `USC` + `TEXTURE` + `SAMPLER` + `PBE` +
/// vertex buffer + verified VS & FS + `bg`/`eot` streams for a textured screen-space quad.
pub fn build_textured_quad_pass(
    target: &LinearSurfaceTarget,
    texture: &Texture2dDesc,
    sampler: &SamplerDesc,
    clear_rgba: [f32; 4],
    payload_base_va: u64,
    shader_base_va: u64,
) -> Result<TexturedQuadPayload, PayloadError> {
    check_aligned_va(payload_base_va, 127)?;
    check_usc_va(shader_base_va)?;
    texture.validate()?;
    sampler.validate()?;

    let mut arena = GpuArena::new(payload_base_va);

    // 1. Background clear + End-Of-Tile PBE store.
    let bg_eot = build_bg_eot_bundle(&mut arena, target, clear_rgba, shader_base_va)?;

    // 2. Quad vertices (4-vertex triangle strip: clip-space pos.xyzw + uv.xy).
    #[rustfmt::skip]
    let quad_verts: [f32; 24] = [
        -1.0, -1.0, 0.0, 1.0,  0.0, 0.0,
         1.0, -1.0, 0.0, 1.0,  1.0, 0.0,
        -1.0,  1.0, 0.0, 1.0,  0.0, 1.0,
         1.0,  1.0, 0.0, 1.0,  1.0, 1.0,
    ];
    let vbo_bytes: Vec<u8> = quad_verts.iter().flat_map(|f| f.to_le_bytes()).collect();
    let vertex_buffer_va = arena.push_aligned(&vbo_bytes, 16);
    let vs_unif_va = arena.push_aligned(&vertex_buffer_va.to_le_bytes(), 16);

    // 3. Texture & Sampler descriptors.
    let tex_words = texture.encode_words()?;
    let texture_desc_va = arena.push_aligned(&words_to_bytes(&tex_words), 8);
    let samp_words = sampler.encode_words()?;
    let sampler_desc_va = arena.push_aligned(&words_to_bytes(&samp_words), 8);

    // 4. Scissor descriptor (`isp_scissor_base`).
    let scissor_words = ScissorDesc::from_rect(target.width() as u16, target.height() as u16).encode_words()?;
    let scissor_va = arena.push_aligned(&words_to_bytes(&scissor_words), 16);

    // 5. Coefficient binding table (CF0 = 1/W linear, CF1..2 = perspective UV).
    let cf_hdr = CfBindingHeader { num_32bit_slots: 3, num_cf_regs: 3 }.word();
    let cf_w = CfBinding {
        components: 1,
        shade_model: ShadeModel::Linear,
        source: CoefficientSource::Varying,
        base_slot: 0,
        base_cf_reg: 0,
    }
    .word()?;
    let cf_uv = CfBinding {
        components: 2,
        shade_model: ShadeModel::Perspective,
        source: CoefficientSource::Varying,
        base_slot: 1,
        base_cf_reg: 1,
    }
    .word()?;
    let cf_bindings_va = arena.push_aligned(&words_to_bytes(&[cf_hdr, cf_w, cf_uv]), 16);
    let cf_bindings_off = usc_addr_offset(cf_bindings_va, shader_base_va, 3)?;

    // 6. Vertex shader + VS USC control stream.
    let vs_bytes = build_textured_quad_vs()?.finish_aligned_128();
    let vs_va = arena.push_aligned(&vs_bytes, 128);
    let vs_off = usc_addr_offset(vs_va, shader_base_va, 127)?;
    let mut vs_usc = UscStreamBuilder::new();
    vs_usc.push_uniform(0, 4, vs_unif_va)?;
    vs_usc.push_shared_vertex_compute(0)?;
    vs_usc.push_shader(vs_off, false, 3)?;
    vs_usc.push_registers(16, false, 0, 1)?;
    let vs_usc_va = arena.push_aligned(&vs_usc.finish_no_preshader(), 64);
    let vs_usc_off = usc_addr_offset(vs_usc_va, shader_base_va, 63)?;

    // 7. Fragment shader + FS USC control stream.
    let fs_bytes = build_textured_quad_fs(0, 0, target.format())?.finish_aligned_128();
    let fs_va = arena.push_aligned(&fs_bytes, 128);
    let fs_off = usc_addr_offset(fs_va, shader_base_va, 127)?;
    let mut fs_usc = UscStreamBuilder::new();
    fs_usc.push_texture(0, 1, texture_desc_va)?;
    fs_usc.push_sampler(0, 1, sampler_desc_va)?;
    fs_usc.push_shared_tilebuffer(UscSharedLayout::Tile32x32, 1, 8, 8192)?;
    fs_usc.push_shader(fs_off, true, 2)?;
    fs_usc.push_registers(8, true, 0, 1)?;
    fs_usc.push_fragment_properties(true);
    let fs_usc_va = arena.push_aligned(&fs_usc.finish_no_preshader(), 64);
    let fs_usc_off = usc_addr_offset(fs_usc_va, shader_base_va, 63)?;

    // 8. PPP State Record.
    let fs_counts = ResourceCounts {
        uniform_regs_half: 0,
        texture_state_regs: 1,
        sampler_state_regs: 1,
        extended_samplers: false,
        preshader_regs_half: 0,
        cf_binding_count: 2,
    };
    let ppp = PppStateRecord {
        fragment_control: Some(PppFragmentControl::default()),
        fragment_control_2: Some(PppFragmentControl::default()),
        fragment_front_face: Some(PppFragmentFace::default()),
        fragment_front_face_2: Some(PppFragmentFace2::default()),
        fragment_back_face: Some(PppFragmentFace::default()),
        fragment_back_face_2: Some(PppFragmentFace2::default()),
        depth_bias_scissor: Some(PppDepthBiasScissor::default()),
        region_clip: Some(PppRegionClip::from_pixels(target.width(), target.height())?),
        viewport: Some(PppViewport::from_rect(0.0, 0.0, target.width() as f32, target.height() as f32)),
        output_select: Some(PppOutputSelect { varyings: true, ..PppOutputSelect::default() }),
        varying_counts_32: Some(PppVaryingCounts { smooth: 2, flat: 0, linear: 0 }),
        varying_counts_16: Some(PppVaryingCounts::default()),
        cull: Some(PppCull::default()),
        cull_2: Some(PppCull2::default()),
        fragment_shader: Some(PppFragmentShader {
            counts: fs_counts,
            usc_offset: fs_usc_off,
            cf_bindings_offset: cf_bindings_off,
            word3: 0,
        }),
        output_size: Some(6),
        ..PppStateRecord::default()
    };
    let ppp_words = ppp.encode_words()?;
    let ppp_state_va = arena.push_aligned(&words_to_bytes(&ppp_words), 8);

    // 9. VDM control stream.
    let mut vdm = VdmStreamBuilder::new();
    vdm.push_ppp_state(ppp_state_va, ppp_words.len() as u8)?;
    vdm.push_vdm_state(&VdmStateDesc {
        vertex_shader_counts: Some(ResourceCounts { uniform_regs_half: 4, ..ResourceCounts::default() }),
        vertex_shader_usc_offset: Some(vs_usc_off),
        vertex_outputs_1: Some(6),
        vertex_outputs_2: Some(6),
        flat_shading_vertex: Some(0),
        ..VdmStateDesc::default()
    })?;
    vdm.push_draw(PrimitiveTopology::TriangleStrip, 4, 1, 0);
    let vdm_bytes = vdm.finish_bytes();
    let vdm_stream_size = vdm_bytes.len() as u32;
    let vdm_stream_va = arena.push_aligned(&vdm_bytes, 16);

    let geom = RenderTargetGeometry::compute(0, 0, target.width(), target.height(), TileDims::Tile32x32)?;
    let tan_60 = f32::from_bits(0x3fdd_b3d9);

    Ok(TexturedQuadPayload {
        bytes: arena.finish(),
        base_va: payload_base_va,
        vdm_stream_va,
        vdm_stream_size,
        ppp_state_va,
        scissor_va,
        vertex_buffer_va,
        texture_desc_va,
        sampler_desc_va,
        pbe_va: bg_eot.pbe_va,
        cf_bindings_va,
        vs_usc_va,
        fs_usc_va,
        bg: bg_eot.bg,
        eot: bg_eot.eot,
        geom,
        zls_ctrl_word: ZlsControlDesc::memoryless(ZlsFormat::Z32Float).encode_word(),
        isp_zls_pixels_word: CrIspZlsPixels { width: target.width(), height: target.height() }.encode_word()?,
        ppp_ctrl_word: CrPppControl::default().encode_word(),
        ppp_multisamplectl: 0x88,
        isp_merge_upper_x_bits: (tan_60 / target.width() as f32).to_bits(),
        isp_merge_upper_y_bits: (tan_60 / target.height() as f32).to_bits(),
        utile_width_px: 32,
        utile_height_px: 32,
        sample_size_bytes: 8,
    })
}

struct BgEotBundle {
    bg: IspBackgroundDesc,
    eot: IspBackgroundDesc,
    pbe_va: u64,
    clear_color_va: u64,
    bg_shader_va: u64,
    eot_shader_va: u64,
}

fn build_bg_eot_bundle(
    arena: &mut GpuArena,
    target: &LinearSurfaceTarget,
    clear_rgba: [f32; 4],
    shader_base_va: u64,
) -> Result<BgEotBundle, PayloadError> {
    let pbe_words = PbeDescriptor::for_linear_target(target).encode_words()?;
    let pbe_va = arena.push_aligned(&words_to_bytes(&pbe_words), 8);

    let clear_bytes: Vec<u8> = clear_rgba.iter().flat_map(|f| f.to_le_bytes()).collect();
    let clear_color_va = arena.push_aligned(&clear_bytes, 16);

    let bg_shader = build_bg_clear_shader(target.format())?.finish_aligned_128();
    let bg_shader_va = arena.push_aligned(&bg_shader, 128);
    let bg_shader_off = usc_addr_offset(bg_shader_va, shader_base_va, 127)?;

    let eot_shader = build_eot_store_shader(target.format())?.finish_aligned_128();
    let eot_shader_va = arena.push_aligned(&eot_shader, 128);
    let eot_shader_off = usc_addr_offset(eot_shader_va, shader_base_va, 127)?;

    let mut bg_usc = UscStreamBuilder::new();
    bg_usc.push_uniform(4, 8, clear_color_va)?;
    bg_usc.push_shared_tilebuffer(UscSharedLayout::Tile32x32, 1, 8, 8192)?;
    bg_usc.push_shader(bg_shader_off, false, 0)?;
    bg_usc.push_registers(8, false, 0, 0)?;
    let bg_usc_va = arena.push_aligned(&bg_usc.finish_no_preshader(), 64);
    let bg = IspBackgroundDesc::from_va(
        bg_usc_va,
        shader_base_va,
        ResourceCounts { uniform_regs_half: 12, ..ResourceCounts::default() },
    )?;

    let mut eot_usc = UscStreamBuilder::new();
    eot_usc.push_texture(0, 1, pbe_va)?;
    eot_usc.push_shared_tilebuffer(UscSharedLayout::Tile32x32, 1, 8, 8192)?;
    eot_usc.push_shader(eot_shader_off, false, 0)?;
    eot_usc.push_registers(4, false, 0, 0)?;
    let eot_usc_va = arena.push_aligned(&eot_usc.finish_no_preshader(), 64);
    let eot = IspBackgroundDesc::from_va(
        eot_usc_va,
        shader_base_va,
        ResourceCounts { texture_state_regs: 1, ..ResourceCounts::default() },
    )?;

    Ok(BgEotBundle { bg, eot, pbe_va, clear_color_va, bg_shader_va, eot_shader_va })
}

struct GpuArena {
    base_va: u64,
    bytes: Vec<u8>,
}

impl GpuArena {
    fn new(base_va: u64) -> Self {
        Self { base_va, bytes: Vec::new() }
    }

    fn push_aligned(&mut self, data: &[u8], align: usize) -> u64 {
        let aligned = self.bytes.len().next_multiple_of(align);
        self.bytes.resize(aligned, 0);
        let va = self.base_va + self.bytes.len() as u64;
        self.bytes.extend_from_slice(data);
        va
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::{PixelFormat, TextureLayoutKind};

    #[test]
    fn compute_fill_payload_aligns_and_encodes_streams() {
        let fb = LinearSurfaceTarget::new(0x1_0000_4000, 1920, 1080, 1920 * 4, PixelFormat::B8G8R8A8Unorm).unwrap();
        let solid = build_compute_fill_cdm(&fb, ComputeFillPattern::Solid(0xff11_2233), 0x2000_0000, 0x2000_0000, false).unwrap();
        assert_eq!(solid.shader_va & 127, 0);
        assert_eq!(solid.usc_va & 63, 0);
        assert_eq!(solid.uniform_va & 15, 0);
        assert_eq!(solid.cdm_stream_va & 15, 0);
        assert_eq!(solid.global_size, [1920, 1088, 1]);
        assert_eq!(solid.local_size, [16, 16, 1]);

        let grad = build_compute_fill_cdm(&fb, ComputeFillPattern::XyGradient, 0x2000_0000, 0x2000_0000, true).unwrap();
        assert!(grad.bytes.len() > solid.bytes.len());
    }

    #[test]
    fn clear_3d_and_textured_quad_payloads_build_cleanly() {
        let fb = LinearSurfaceTarget::new(0x1_0000_4000, 1920, 1080, 1920 * 4, PixelFormat::B8G8R8A8Unorm).unwrap();
        let clear = build_clear_3d_pass(&fb, [1.0, 0.25, 0.0, 1.0], 0x2000_0000, 0x2000_0000).unwrap();
        assert_eq!(clear.bg.tagged_usc_word() & 63, 4);
        assert_eq!(clear.eot.tagged_usc_word() & 63, 4);
        assert!(clear.bg.tagged_usc_word() < 0x1000);
        assert!(clear.eot.tagged_usc_word() < 0x1000);
        assert_eq!(clear.geom.tiles_x, 60);
        assert_eq!(clear.geom.tiles_y, 34);

        let tex = Texture2dDesc::new(
            0x1_1000_0000,
            256,
            256,
            PixelFormat::R8G8B8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: 1024 },
            256 * 1024,
        )
        .unwrap();
        let quad = build_textured_quad_pass(&fb, &tex, &SamplerDesc::default(), [0.0, 0.0, 0.0, 1.0], 0x2000_0000, 0x2000_0000).unwrap();
        assert_eq!(quad.vdm_stream_va & 15, 0);
        assert_eq!(quad.ppp_state_va & 7, 0);
        assert_eq!(quad.scissor_va & 15, 0);
        assert_eq!(quad.vs_usc_va & 63, 0);
        assert_eq!(quad.fs_usc_va & 63, 0);
        assert!(quad.vdm_stream_size > 32);
    }
}
