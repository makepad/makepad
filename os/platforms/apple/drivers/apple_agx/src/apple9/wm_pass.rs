// SPDX-License-Identifier: MIT OR Apache-2.0
//! Single-pass multi-draw Apple9 (`G16G`) 3D scene compositor payload builder for MakepadOS WM.
//!
//! Composes a list of painter's-order operations (`FillRect`, opaque `BlitTex`, constant-alpha
//! blended `BlitTex`, and per-texel-alpha blended `BlitTex` for cursors) into a single `TA` + `3D`
//! render pass with hardware tilebuffer blending (`PPP grp+0x50` bit `29` ordered tile access).
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::apple9::desc::{
    build_apple9_cf_bindings_linear, build_apple9_ppp_record, pack_apple9_sampler,
    pack_apple9_texture_2d, push_apple9_vdm_direct_draw, push_apple9_vdm_terminate,
    Apple9PppDrawState, Apple9VdmDrawState, APPLE9_ENTRY_BLOCK_SIZE,
};
use crate::apple9::hal_pass::{Apple9HalDraw, InstalledHalShader};
use crate::apple9::isa::{
    build_apple9_solid_quad_fs, build_apple9_textured_blend_fs, build_apple9_textured_quad_fs,
    build_apple9_wm_quad_vs,
};
use crate::apple9::makepad_shaders::Apple9CompiledShader;
use crate::apple9::payload::{build_apple9_bg_eot, emit_graphics_stage, DualArena};
use crate::desc::{
    check_aligned_va, check_usc_va, CrIspZlsPixels, CrPppControl, DescError, IspBackgroundDesc,
    LinearSurfaceTarget, PrimitiveTopology, RenderTargetGeometry, SamplerDesc, ScissorDesc,
    Texture2dDesc, TileDims, ZlsControlDesc, ZlsFormat,
};
use crate::payload::{PayloadError, CONTEXT_BASE};

/// One painter's-order 2D compositing operation in screen-pixel coordinates `(0..w, 0..h)`.
#[derive(Clone, Copy, Debug)]
pub enum Apple9WmDrawOp {
    /// Solid opaque colored rectangle (`rgba` in `0.0..=1.0`).
    FillRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        rgba: [f32; 4],
    },
    /// Linear 2D texture rectangle, optionally blended over the tilebuffer (`alpha < 1.0` or
    /// `use_tex_alpha = true`).
    BlitTex {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        u0: f32,
        v0: f32,
        u1: f32,
        v1: f32,
        texture: Texture2dDesc,
        sampler: SamplerDesc,
        alpha: f32,
        use_tex_alpha: bool,
    },
}

/// Complete, contiguous Apple9 `TA` + `3D` scene payload for a multi-draw WM desktop frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Apple9WmScenePayload {
    pub bytes: Vec<u8>,
    pub base_va: u64,
    pub vdm_stream_va: u64,
    pub vdm_stream_size: u32,
    pub scissor_va: u64,
    pub pbe_va: u64,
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
    pub draw_count: u32,
}

fn push_quad_vertices(
    out: &mut Vec<u8>,
    target_w: f32,
    target_h: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    tl: [f32; 4],
    tr: [f32; 4],
    bl: [f32; 4],
    br: [f32; 4],
) {
    let x0 = (x / target_w) * 2.0 - 1.0;
    let y0 = (y / target_h) * 2.0 - 1.0;
    let x1 = ((x + w) / target_w) * 2.0 - 1.0;
    let y1 = ((y + h) / target_h) * 2.0 - 1.0;
    let verts: [[f32; 8]; 4] = [
        [x0, y0, 0.0, 1.0, tl[0], tl[1], tl[2], tl[3]],
        [x1, y0, 0.0, 1.0, tr[0], tr[1], tr[2], tr[3]],
        [x0, y1, 0.0, 1.0, bl[0], bl[1], bl[2], bl[3]],
        [x1, y1, 0.0, 1.0, br[0], br[1], br[2], br[3]],
    ];
    for v in &verts {
        for f in v {
            out.extend_from_slice(&f.to_le_bytes());
        }
    }
}

/// Builds a single-pass multi-draw Apple9 (`G16G`) 3D scene pass clearing `target` to `clear_rgba`
/// and executing every visible operation in `ops` in painter's order.
pub fn build_apple9_wm_scene_pass(
    target: &LinearSurfaceTarget,
    clear_rgba: [f32; 4],
    ops: &[Apple9WmDrawOp],
    payload_base_va: u64,
    exec_base_va: u64,
) -> Result<Apple9WmScenePayload, PayloadError> {
    build_apple9_wm_scene_pass_with_hal(target, clear_rgba, ops, &[], payload_base_va, exec_base_va)
}

/// Builds a single-pass multi-draw Apple9 (`G16G`) 3D WM scene pass with optional interleaved
/// `ShaderIR -> Apple9 ISA` HAL draws (`(after_op_index, draw)` where `after_op_index` is the
/// count of preceding active WM ops, or `usize::MAX` for end-of-pass).
pub fn build_apple9_wm_scene_pass_with_hal(
    target: &LinearSurfaceTarget,
    clear_rgba: [f32; 4],
    ops: &[Apple9WmDrawOp],
    hal_draws: &[(usize, Apple9HalDraw<'_>)],
    payload_base_va: u64,
    exec_base_va: u64,
) -> Result<Apple9WmScenePayload, PayloadError> {
    check_aligned_va(payload_base_va, 0x3fff)?;
    check_usc_va(exec_base_va)?;
    if payload_base_va < CONTEXT_BASE || payload_base_va >= CONTEXT_BASE + (1u64 << 32) {
        return Err(PayloadError::Desc(DescError::AddressOutOfAperture(payload_base_va)));
    }

    let mut arena = DualArena::new(payload_base_va, exec_base_va);
    // Reserve entry blocks right after the 0x340 header (well inside APPLE9_ENTRY_MAX_OFFSET).
    let bg_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let eot_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let vs_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let solid_fs_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let opaque_tex_fs_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let const_blend_fs_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let tex_alpha_fs_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);

    let mut hal_unique: Vec<&Apple9CompiledShader> = Vec::new();
    let mut hal_shader_idx: Vec<usize> = Vec::with_capacity(hal_draws.len());
    for (_, d) in hal_draws {
        if let Some(pos) = hal_unique.iter().position(|s| s.name == d.shader.name) {
            hal_shader_idx.push(pos);
        } else {
            hal_shader_idx.push(hal_unique.len());
            hal_unique.push(d.shader);
        }
    }
    let mut hal_blocks: Vec<(usize, usize)> = Vec::with_capacity(hal_unique.len());
    for _ in &hal_unique {
        let vs_b = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
        let fs_b = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
        hal_blocks.push((vs_b, fs_b));
    }

    // 1. Background clear + End-of-Tile PBE store.
    let bg_eot = build_apple9_bg_eot(&mut arena, bg_block, eot_block, target, clear_rgba)?;

    // 2. Scissor descriptor (`isp_scissor_base`, full-screen default slot 0).
    let scissor_words = ScissorDesc::from_rect(target.width() as u16, target.height() as u16).encode_words()?;
    let scissor_bytes: Vec<u8> = scissor_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let scissor_off = arena.push_aligned(&scissor_bytes, 16);

    // 3. Shared CF binding table (CF0 = 1/W, CF1..4 = 4 linear varyings matching WM quad VS).
    let (cf_bytes, cf_count) = build_apple9_cf_bindings_linear(4)?;
    let cf_off = arena.push_aligned(&cf_bytes, 64);

    // 4. Shared shaders & entry blocks.
    let vs_prog = build_apple9_wm_quad_vs()?;
    let vs_shader_off = arena.push_aligned(&vs_prog.finish_with_prefetch_pad(), 64);
    let vs_entry = arena.install_entry(vs_block, vs_shader_off, false)?;

    let solid_fs_prog = build_apple9_solid_quad_fs(target.format())?;
    let solid_fs_off = arena.push_aligned(&solid_fs_prog.finish_with_prefetch_pad(), 64);
    let solid_fs_entry = arena.install_entry(solid_fs_block, solid_fs_off, false)?;

    let opaque_fs_prog = build_apple9_textured_quad_fs(target.format())?;
    let opaque_fs_off = arena.push_aligned(&opaque_fs_prog.finish_with_prefetch_pad(), 64);
    let opaque_fs_entry = arena.install_entry(opaque_tex_fs_block, opaque_fs_off, false)?;

    let const_blend_prog = build_apple9_textured_blend_fs(target.format(), false)?;
    let const_blend_off = arena.push_aligned(&const_blend_prog.finish_with_prefetch_pad(), 64);
    let const_blend_entry = arena.install_entry(const_blend_fs_block, const_blend_off, false)?;

    let tex_alpha_prog = build_apple9_textured_blend_fs(target.format(), true)?;
    let tex_alpha_off = arena.push_aligned(&tex_alpha_prog.finish_with_prefetch_pad(), 64);
    let tex_alpha_entry = arena.install_entry(tex_alpha_fs_block, tex_alpha_off, false)?;

    let mut hal_installed = Vec::with_capacity(hal_unique.len());
    for (shader, (vs_b, fs_b)) in hal_unique.iter().zip(hal_blocks.into_iter()) {
        hal_installed.push(InstalledHalShader::install(&mut arena, vs_b, fs_b, shader)?);
    }

    // 5. Build single contiguous vertex buffer for all visible ops (4 x 32 B = 128 B per quad).
    let (tw, th) = (target.width() as f32, target.height() as f32);
    let mut vbo = Vec::with_capacity(ops.len() * 128);
    let mut active_ops = Vec::with_capacity(ops.len());
    for &op in ops {
        match op {
            Apple9WmDrawOp::FillRect { x, y, w, h, rgba } => {
                if w <= 0.0 || h <= 0.0 {
                    continue;
                }
                push_quad_vertices(&mut vbo, tw, th, x, y, w, h, rgba, rgba, rgba, rgba);
                active_ops.push(op);
            }
            Apple9WmDrawOp::BlitTex { x, y, w, h, u0, v0, u1, v1, alpha, .. } => {
                if w <= 0.0 || h <= 0.0 || alpha <= 0.0 {
                    continue;
                }
                push_quad_vertices(
                    &mut vbo,
                    tw,
                    th,
                    x,
                    y,
                    w,
                    h,
                    [u0, v0, alpha, 0.0],
                    [u1, v0, alpha, 0.0],
                    [u0, v1, alpha, 0.0],
                    [u1, v1, alpha, 0.0],
                );
                active_ops.push(op);
            }
        }
    }

    let vbo_va = if vbo.is_empty() {
        0
    } else {
        let off = arena.push_aligned(&vbo, 64);
        arena.low_va(off)
    };
    let vs_launch_off = emit_graphics_stage(
        &mut arena,
        false,
        vs_entry,
        vs_prog.publication_count,
        0,
        0,
        0,
        0,
        vbo_va,
    )?;

    // Shared launch stub + PPP record for all solid-color rectangle fills.
    let solid_fs_launch_off = emit_graphics_stage(
        &mut arena,
        true,
        solid_fs_entry,
        solid_fs_prog.publication_count,
        4,
        1,
        0,
        0,
        0,
    )?;
    let solid_ppp = build_apple9_ppp_record(&Apple9PppDrawState {
        varying_components: 4,
        cf_table_offset: cf_off as u32,
        cf_binding_count: cf_count,
        fragment_launch_offset: solid_fs_launch_off as u32,
        tile_bytes: 4,
        width: target.width(),
        height: target.height(),
        ordered_tile_access: false,
        scissor_index: 0,
        ..Default::default()
    })?;
    let solid_ppp_off = arena.push_aligned(&solid_ppp, 64);
    let solid_ppp_ctx = (arena.low_va(solid_ppp_off) - CONTEXT_BASE) as u32;

    // 6. Emit per-op PPP/bindings and append all draws to one VDM stream (interleaving HAL draws).
    let mut vdm_words = Vec::with_capacity((active_ops.len() + hal_draws.len()) * 32 + 8);
    let mut hal_emitted = alloc::vec![false; hal_draws.len()];
    for (idx, op) in active_ops.iter().enumerate() {
        for (h_i, &(insert_at, ref draw)) in hal_draws.iter().enumerate() {
            if !hal_emitted[h_i] && insert_at == idx {
                hal_installed[hal_shader_idx[h_i]].emit_draw(&mut arena, &mut vdm_words, target, draw)?;
                hal_emitted[h_i] = true;
            }
        }
        let ppp_context_offset = match *op {
            Apple9WmDrawOp::FillRect { .. } => solid_ppp_ctx,
            Apple9WmDrawOp::BlitTex { texture, sampler, alpha, use_tex_alpha, .. } => {
                let tex_desc = pack_apple9_texture_2d(&texture)?;
                let tex_off = arena.push_aligned(&tex_desc, 64);
                let tex_va = arena.low_va(tex_off);
                let samp_desc = pack_apple9_sampler(&sampler)?;
                let samp_off = arena.push_aligned(&samp_desc, 64);
                let samp_va = arena.low_va(samp_off);
                let blended = use_tex_alpha || alpha < 0.999;
                let (fs_entry, fs_pub) = if use_tex_alpha {
                    (tex_alpha_entry, tex_alpha_prog.publication_count)
                } else if blended {
                    (const_blend_entry, const_blend_prog.publication_count)
                } else {
                    (opaque_fs_entry, opaque_fs_prog.publication_count)
                };
                let fs_launch_off = emit_graphics_stage(
                    &mut arena,
                    true,
                    fs_entry,
                    fs_pub,
                    4,
                    1,
                    tex_va,
                    samp_va,
                    0,
                )?;
                let ppp = build_apple9_ppp_record(&Apple9PppDrawState {
                    varying_components: 4,
                    cf_table_offset: cf_off as u32,
                    cf_binding_count: cf_count,
                    fragment_launch_offset: fs_launch_off as u32,
                    tile_bytes: 4,
                    width: target.width(),
                    height: target.height(),
                    ordered_tile_access: blended,
                    scissor_index: 0,
                    ..Default::default()
                })?;
                let ppp_off = arena.push_aligned(&ppp, 64);
                (arena.low_va(ppp_off) - CONTEXT_BASE) as u32
            }
        };
        push_apple9_vdm_direct_draw(
            &mut vdm_words,
            &Apple9VdmDrawState {
                ppp_context_offset,
                vertex_launch_offset: vs_launch_off as u32,
                scalar_outputs: 8,
                primitive: PrimitiveTopology::TriangleStrip,
                vertex_count: 4,
                instance_count: 1,
                vertex_start: (idx as u32) * 4,
            },
        )?;
    }
    for (h_i, (_, draw)) in hal_draws.iter().enumerate() {
        if !hal_emitted[h_i] {
            hal_installed[hal_shader_idx[h_i]].emit_draw(&mut arena, &mut vdm_words, target, draw)?;
        }
    }
    push_apple9_vdm_terminate(&mut vdm_words);
    let vdm_bytes: Vec<u8> = vdm_words.into_iter().flat_map(u32::to_le_bytes).collect();
    let vdm_stream_size = vdm_bytes.len() as u32;
    let vdm_off = arena.push_aligned(&vdm_bytes, 16);

    // Reserve 1 KiB guard past last executable stub / descriptor for USC prefetch.
    let _ = arena.reserve_aligned(1024, 64);

    let geom = RenderTargetGeometry::compute(0, 0, target.width(), target.height(), TileDims::Tile32x32)?;
    let tan_60 = f32::from_bits(0x3fdd_b3d9);

    let vdm_stream_va = arena.low_va(vdm_off);
    let scissor_va = arena.low_va(scissor_off);
    let bytes = arena.finish();
    if payload_base_va + bytes.len() as u64 > CONTEXT_BASE + (1u64 << 32) {
        return Err(PayloadError::Desc(DescError::AddressOutOfAperture(
            payload_base_va + bytes.len() as u64,
        )));
    }

    Ok(Apple9WmScenePayload {
        bytes,
        base_va: payload_base_va,
        vdm_stream_va,
        vdm_stream_size,
        scissor_va,
        pbe_va: bg_eot.pbe_va,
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
        draw_count: (active_ops.len() + hal_draws.len()) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::{PixelFormat, TextureLayoutKind};

    #[test]
    fn apple9_wm_scene_packs_multi_draw_and_blending_flags() {
        let fb = LinearSurfaceTarget::new(0x20_0000_0000, 1920, 1080, 1920 * 4, PixelFormat::B8G8R8A8Unorm).unwrap();
        let tex = Texture2dDesc::new(
            0x20_8000_0000,
            640,
            480,
            PixelFormat::X8R8G8B8Unorm,
            TextureLayoutKind::Linear { stride_bytes: 640 * 4 },
            640 * 480 * 4,
        )
        .unwrap();
        let cursor = Texture2dDesc::new(
            0x20_9000_0000,
            12,
            18,
            PixelFormat::B8G8R8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: 12 * 4 },
            12 * 18 * 4,
        )
        .unwrap();
        let ops = [
            Apple9WmDrawOp::FillRect { x: 0.0, y: 24.0, w: 960.0, h: 1056.0, rgba: [0.2, 0.6, 1.0, 1.0] },
            Apple9WmDrawOp::BlitTex {
                x: 4.0, y: 46.0, w: 640.0, h: 480.0, u0: 0.0, v0: 0.0, u1: 1.0, v1: 1.0,
                texture: tex, sampler: SamplerDesc::default(), alpha: 1.0, use_tex_alpha: false,
            },
            Apple9WmDrawOp::BlitTex {
                x: 200.0, y: 120.0, w: 640.0, h: 480.0, u0: 0.0, v0: 0.0, u1: 1.0, v1: 1.0,
                texture: tex, sampler: SamplerDesc::default(), alpha: 216.0 / 255.0, use_tex_alpha: false,
            },
            Apple9WmDrawOp::BlitTex {
                x: 960.0, y: 540.0, w: 12.0, h: 18.0, u0: 0.0, v0: 0.0, u1: 1.0, v1: 1.0,
                texture: cursor, sampler: SamplerDesc::default(), alpha: 1.0, use_tex_alpha: true,
            },
        ];
        let cmd_base = CONTEXT_BASE + 0x1000_0000;
        let exec = 1u64 << 40;
        let scene = build_apple9_wm_scene_pass(&fb, [0.125, 0.188, 0.25, 1.0], &ops, cmd_base, exec).unwrap();
        assert_eq!(scene.draw_count, 4);
        // 4 draws * 29 u32 words each + 8 terminator words = 124 u32 words = 496 bytes.
        assert_eq!(scene.vdm_stream_size, (4 * 29 + 8) * 4);
        let vdm_off = (scene.vdm_stream_va - cmd_base) as usize;
        let vdm_word = |i: usize| u32::from_le_bytes(scene.bytes[vdm_off + i * 4..vdm_off + i * 4 + 4].try_into().unwrap());
        // Verify vertex_start increments by 4 per quad (0, 4, 8, 12) and only ONE 0xc000_0000 terminator at end.
        for d in 0..4usize {
            assert_eq!(vdm_word(d * 29 + 25), 0x61c4_0900); // TriangleStrip (9)
            assert_eq!(vdm_word(d * 29 + 26), 4);
            assert_eq!(vdm_word(d * 29 + 28), (d as u32) * 4);
            // Verify PPP grp+0x50 bit 29 (ordered_tile_access): false for ops 0,1; true for ops 2,3!
            let ppp_ctx = vdm_word(d * 29 + 8);
            let ppp_off = (CONTEXT_BASE + u64::from(ppp_ctx) - cmd_base) as usize;
            let grp50 = u32::from_le_bytes(scene.bytes[ppp_off + 0x90..ppp_off + 0x94].try_into().unwrap());
            assert_eq!((grp50 >> 29) & 1, u32::from(d >= 2), "op {d} ordered_tile_access");
        }
        assert_eq!(vdm_word(4 * 29), 0xc000_0000);
        // Verify RenderPass conversion sets apple9_raw_bg_eot & process_empty_tiles.
        let rp = crate::payload::RenderPass::from_apple9_wm_scene(&scene);
        assert!(rp.apple9_raw_bg_eot);
        assert!(rp.process_empty_tiles);
    }
}
