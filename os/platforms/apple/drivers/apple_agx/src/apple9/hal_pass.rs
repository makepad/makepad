// SPDX-License-Identifier: MIT OR Apache-2.0
//! General Apple9 (`G16G`) HAL-ABI multi-draw 3D pass builder.
//!
//! Shares the exact 6-pointer root ABI (`roots[0..5]` = textures, samplers, geometry, instances,
//! uniforms, reserved), 256-byte graphics launch stubs, packed `CF` tables, 256-byte `PPP` records
//! (`viewport_flip_y`, `viewport_rect`, `scissor_rect`, `ordered_tile_access`, `uses_discard`,
//! `disable_tri_merging`), and indexed/non-indexed `VDM` draws with `makepad-os-hal-agx`.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::apple9::desc::{
    build_apple9_cf_bindings, build_apple9_launch_stub, build_apple9_ppp_record,
    pack_apple9_sampler, pack_apple9_texture_2d, push_apple9_vdm_direct_draw,
    push_apple9_vdm_indexed_draw, push_apple9_vdm_terminate, Apple9LaunchParams, Apple9LaunchStage,
    Apple9PppDrawState, Apple9VdmDrawState, Apple9VdmIndexedDrawState, APPLE9_ENTRY_BLOCK_SIZE,
    APPLE9_GRAPHICS_ROOT_WORDS,
};
use crate::apple9::makepad_shaders::Apple9CompiledShader;
use crate::apple9::payload::{build_apple9_bg_eot, DualArena};
use crate::apple9::wm_pass::Apple9WmScenePayload;
use crate::desc::{
    check_aligned_va, check_usc_va, CrIspZlsPixels, CrPppControl, DescError, LinearSurfaceTarget,
    PrimitiveTopology, RenderTargetGeometry, SamplerDesc, ScissorDesc, Texture2dDesc, TileDims,
    ZlsControlDesc, ZlsFormat,
};
use crate::payload::{PayloadError, CONTEXT_BASE};

/// One HAL-ABI draw call referencing a compiled `ShaderIR -> Apple9 ISA` pipeline.
#[derive(Clone, Debug)]
pub struct Apple9HalDraw<'a> {
    pub shader: &'a Apple9CompiledShader,
    pub geometry: &'a [u8],
    pub instances: &'a [u8],
    pub uniforms: &'a [u8],
    pub textures: &'a [Texture2dDesc],
    pub samplers: &'a [SamplerDesc],
    pub indices_u16: Option<&'a [u16]>,
    pub primitive: PrimitiveTopology,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub vertex_start: u32,
    pub viewport_flip_y: bool,
    pub viewport_rect: Option<[f32; 4]>,
    pub scissor_rect: Option<[u32; 4]>,
}

/// Emits a 6-pointer graphics root table + 256-byte launch stub into `arena`.
pub(crate) fn emit_hal_launch_stub(
    arena: &mut DualArena,
    fragment: bool,
    entry_offset: u32,
    publication_count: u16,
    tile_bytes: u8,
    roots: [u64; 6],
) -> Result<usize, PayloadError> {
    let mut root_bytes = Vec::with_capacity(APPLE9_GRAPHICS_ROOT_WORDS * 4);
    for ptr in roots {
        root_bytes.extend_from_slice(&ptr.to_le_bytes());
    }
    let root_off = arena.push_aligned(&root_bytes, 64);
    let stub = build_apple9_launch_stub(
        if fragment { Apple9LaunchStage::Fragment } else { Apple9LaunchStage::Vertex },
        &Apple9LaunchParams {
            shader_base: arena.exec_base,
            resource_table: arena.exec_va(root_off),
            entry_offset,
            publication_count,
            frame_extent_a: 0,
            frame_extent_b: 0,
            tile_bytes: if fragment { tile_bytes } else { 0 },
            samples: if fragment { 1 } else { 0 },
            threadgroup_memory_bytes: 0,
            resource_count: 0,
            root_words: &[],
        },
    )?;
    Ok(arena.push_aligned(&stub, 64))
}

/// Prepared entry blocks + CF table for one `Apple9CompiledShader` inside an `arena`.
pub(crate) struct InstalledHalShader {
    pub vs_entry: u32,
    pub fs_entry: u32,
    pub cf_off: u32,
    pub cf_count: u32,
    pub scalar_outputs: u8,
}

impl InstalledHalShader {
    /// Installs `shader`'s VS/FS binaries into reserved entry blocks and builds its CF table.
    pub(crate) fn install(
        arena: &mut DualArena,
        vs_block: usize,
        fs_block: usize,
        shader: &Apple9CompiledShader,
    ) -> Result<Self, PayloadError> {
        let scalar_outputs = 4u8
            .saturating_add(shader.smooth_components)
            .saturating_add(shader.flat_components)
            .saturating_add(shader.linear_components);
        let (cf_bytes, cf_count) =
            build_apple9_cf_bindings(shader.cf_entries, u16::from(scalar_outputs), None)?;
        let cf_off = arena.push_aligned(&cf_bytes, 64) as u32;
        let vs_off = arena.push_aligned(&shader.vs_padded(), 64);
        let vs_entry = arena.install_entry(vs_block, vs_off, false)?;
        let fs_off = arena.push_aligned(&shader.fs_padded(), 64);
        let fs_entry = arena.install_entry(fs_block, fs_off, false)?;
        Ok(Self { vs_entry, fs_entry, cf_off, cf_count, scalar_outputs })
    }

    /// Emits resource tables, launch stubs, PPP record, and VDM command for one `Apple9HalDraw`.
    pub(crate) fn emit_draw(
        &self,
        arena: &mut DualArena,
        vdm_words: &mut Vec<u32>,
        target: &LinearSurfaceTarget,
        draw: &Apple9HalDraw<'_>,
    ) -> Result<(), PayloadError> {
        let tex_va = if draw.textures.is_empty() {
            0
        } else {
            let mut tbl = Vec::with_capacity(draw.textures.len() * 32);
            for t in draw.textures {
                tbl.extend_from_slice(&pack_apple9_texture_2d(t)?);
            }
            let off = arena.push_aligned(&tbl, 64);
            arena.low_va(off)
        };
        let samp_va = if draw.samplers.is_empty() {
            0
        } else {
            let mut tbl = Vec::with_capacity(draw.samplers.len() * 32);
            for s in draw.samplers {
                tbl.extend_from_slice(&pack_apple9_sampler(s)?);
            }
            let off = arena.push_aligned(&tbl, 64);
            arena.low_va(off)
        };
        let geom_va = if draw.geometry.is_empty() {
            0
        } else {
            let off = arena.push_aligned(draw.geometry, 64);
            arena.low_va(off)
        };
        let inst_va = if draw.instances.is_empty() {
            0
        } else {
            let off = arena.push_aligned(draw.instances, 64);
            arena.low_va(off)
        };
        let unif_va = if draw.uniforms.is_empty() {
            0
        } else {
            let off = arena.push_aligned(draw.uniforms, 64);
            arena.low_va(off)
        };
        let roots = [tex_va, samp_va, geom_va, inst_va, unif_va, 0];
        let vs_launch_off = emit_hal_launch_stub(
            arena,
            false,
            self.vs_entry,
            draw.shader.vs_publication_count,
            0,
            roots,
        )?;
        let fs_launch_off = emit_hal_launch_stub(
            arena,
            true,
            self.fs_entry,
            draw.shader.fs_publication_count,
            4,
            roots,
        )?;
        let ppp = build_apple9_ppp_record(&Apple9PppDrawState {
            smooth_components: draw.shader.smooth_components,
            flat_components: draw.shader.flat_components,
            linear_components: draw.shader.linear_components,
            scalar_outputs: self.scalar_outputs,
            cf_table_offset: self.cf_off,
            cf_binding_count: self.cf_count,
            fragment_launch_offset: fs_launch_off as u32,
            tile_bytes: 4,
            width: target.width(),
            height: target.height(),
            ordered_tile_access: draw.shader.ordered_tile_access,
            uses_discard: draw.shader.uses_discard,
            disable_tri_merging: draw.shader.disable_tri_merging,
            viewport_flip_y: draw.viewport_flip_y,
            viewport_rect: draw.viewport_rect,
            scissor_rect: draw.scissor_rect,
            scissor_index: 0,
            ..Default::default()
        })?;
        let ppp_off = arena.push_aligned(&ppp, 64);
        let ppp_ctx = (arena.low_va(ppp_off) - CONTEXT_BASE) as u32;

        if let Some(indices) = draw.indices_u16 {
            let ib_bytes: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
            let ib_off = arena.push_aligned(&ib_bytes, 64);
            push_apple9_vdm_indexed_draw(
                vdm_words,
                &Apple9VdmIndexedDrawState {
                    ppp_context_offset: ppp_ctx,
                    vertex_launch_offset: vs_launch_off as u32,
                    scalar_outputs: self.scalar_outputs,
                    primitive: draw.primitive,
                    index_buffer_va: arena.exec_va(ib_off),
                    index_size: 2,
                    index_extent: ib_bytes.len() as u32,
                    index_count: indices.len() as u32,
                    instance_count: draw.instance_count,
                    base_vertex: draw.vertex_start as i32,
                    primitive_restart: false,
                    restart_index: 0xffff,
                },
            )?;
        } else {
            push_apple9_vdm_direct_draw(
                vdm_words,
                &Apple9VdmDrawState {
                    ppp_context_offset: ppp_ctx,
                    vertex_launch_offset: vs_launch_off as u32,
                    scalar_outputs: self.scalar_outputs,
                    primitive: draw.primitive,
                    vertex_count: draw.vertex_count,
                    instance_count: draw.instance_count,
                    vertex_start: draw.vertex_start,
                },
            )?;
        }
        Ok(())
    }
}

/// Builds a complete single-pass multi-draw Apple9 (`G16G`) 3D render pass executing arbitrary
/// `ShaderIR -> Apple9 ISA` compiled Makepad draws through the 6-pointer HAL ABI.
pub fn build_apple9_hal_draw_pass(
    target: &LinearSurfaceTarget,
    clear_rgba: [f32; 4],
    draws: &[Apple9HalDraw<'_>],
    payload_base_va: u64,
    exec_base_va: u64,
) -> Result<Apple9WmScenePayload, PayloadError> {
    check_aligned_va(payload_base_va, 0x3fff)?;
    check_usc_va(exec_base_va)?;
    if payload_base_va < CONTEXT_BASE || payload_base_va >= CONTEXT_BASE + (1u64 << 32) {
        return Err(PayloadError::Desc(DescError::AddressOutOfAperture(payload_base_va)));
    }

    let mut arena = DualArena::new(payload_base_va, exec_base_va);
    let bg_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let eot_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);

    // Deduplicate unique shader binaries by name so every distinct pipeline reserves one VS+FS pair
    // right at the start of the entry arena (well within `APPLE9_ENTRY_MAX_OFFSET`).
    let mut unique_shaders: Vec<&Apple9CompiledShader> = Vec::new();
    let mut draw_shader_idx: Vec<usize> = Vec::with_capacity(draws.len());
    for d in draws {
        if let Some(pos) = unique_shaders.iter().position(|s| s.name == d.shader.name) {
            draw_shader_idx.push(pos);
        } else {
            draw_shader_idx.push(unique_shaders.len());
            unique_shaders.push(d.shader);
        }
    }
    let mut shader_blocks: Vec<(usize, usize)> = Vec::with_capacity(unique_shaders.len());
    for _ in &unique_shaders {
        let vs_b = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
        let fs_b = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
        shader_blocks.push((vs_b, fs_b));
    }

    let bg_eot = build_apple9_bg_eot(&mut arena, bg_block, eot_block, target, clear_rgba)?;
    let scissor_words = ScissorDesc::from_rect(target.width() as u16, target.height() as u16).encode_words()?;
    let scissor_bytes: Vec<u8> = scissor_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let scissor_off = arena.push_aligned(&scissor_bytes, 16);

    let mut installed = Vec::with_capacity(unique_shaders.len());
    for (shader, (vs_b, fs_b)) in unique_shaders.iter().zip(shader_blocks.into_iter()) {
        installed.push(InstalledHalShader::install(&mut arena, vs_b, fs_b, shader)?);
    }

    let mut vdm_words = Vec::with_capacity(draws.len() * 36 + 8);
    for (draw, &idx) in draws.iter().zip(draw_shader_idx.iter()) {
        installed[idx].emit_draw(&mut arena, &mut vdm_words, target, draw)?;
    }
    push_apple9_vdm_terminate(&mut vdm_words);

    let vdm_bytes: Vec<u8> = vdm_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let vdm_off = arena.push_aligned(&vdm_bytes, 16);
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
        vdm_stream_size: vdm_bytes.len() as u32,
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
        draw_count: draws.len() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple9::makepad_shaders::{DRAW_COLOR_PREMUL, PANEL_STRAIGHT, TEXTURE_REPLACE};
    use crate::desc::{PixelFormat, TextureLayoutKind};

    #[test]
    fn hal_draw_pass_builds_all_three_makepad_shaders_cleanly() {
        let target = LinearSurfaceTarget::new(
            0x20_0000_0000,
            1920,
            1080,
            1920 * 4,
            PixelFormat::B8G8R8A8Unorm,
        )
        .unwrap();
        let quad_geom: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let geom_bytes: Vec<u8> = quad_geom.iter().flat_map(|f| f.to_le_bytes()).collect();
        let inst_color: [f32; 8] = [100.0, 100.0, 200.0, 120.0, 0.2, 0.6, 0.9, 1.0];
        let inst_color_bytes: Vec<u8> = inst_color.iter().flat_map(|f| f.to_le_bytes()).collect();
        let screen_unif: [f32; 2] = [1920.0, 1080.0];
        let screen_bytes: Vec<u8> = screen_unif.iter().flat_map(|f| f.to_le_bytes()).collect();
        let panel_tint: [f32; 4] = [0.15, 0.45, 0.85, 1.0];
        let panel_tint_bytes: Vec<u8> = panel_tint.iter().flat_map(|f| f.to_le_bytes()).collect();
        let radius_bytes = 0.22f32.to_le_bytes();
        let indices: [u16; 6] = [0, 1, 2, 2, 1, 3];
        let tex = Texture2dDesc::new(
            0x21_0000_0000,
            64,
            64,
            PixelFormat::R8G8B8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: 256 },
            0x4000,
        )
        .unwrap();
        let samp = SamplerDesc::default();
        let draws = [
            Apple9HalDraw {
                shader: &DRAW_COLOR_PREMUL,
                geometry: &geom_bytes,
                instances: &inst_color_bytes,
                uniforms: &screen_bytes,
                textures: &[],
                samplers: &[],
                indices_u16: Some(&indices),
                primitive: PrimitiveTopology::TriangleList,
                vertex_count: 6,
                instance_count: 1,
                vertex_start: 0,
                viewport_flip_y: true,
                viewport_rect: None,
                scissor_rect: None,
            },
            Apple9HalDraw {
                shader: &TEXTURE_REPLACE,
                geometry: &geom_bytes,
                instances: &[],
                uniforms: &[],
                textures: core::slice::from_ref(&tex),
                samplers: core::slice::from_ref(&samp),
                indices_u16: Some(&indices),
                primitive: PrimitiveTopology::TriangleList,
                vertex_count: 6,
                instance_count: 1,
                vertex_start: 0,
                viewport_flip_y: true,
                viewport_rect: Some([400.0, 120.0, 512.0, 512.0]),
                scissor_rect: None,
            },
            Apple9HalDraw {
                shader: &PANEL_STRAIGHT,
                geometry: &geom_bytes,
                instances: &panel_tint_bytes,
                uniforms: &radius_bytes,
                textures: &[],
                samplers: &[],
                indices_u16: Some(&indices),
                primitive: PrimitiveTopology::TriangleList,
                vertex_count: 6,
                instance_count: 1,
                vertex_start: 0,
                viewport_flip_y: true,
                viewport_rect: Some([600.0, 300.0, 640.0, 400.0]),
                scissor_rect: None,
            },
        ];
        let pass = build_apple9_hal_draw_pass(
            &target,
            [0.08, 0.1, 0.14, 1.0],
            &draws,
            0x10_0400_0000,
            1u64 << 40,
        )
        .unwrap();
        assert_eq!(pass.draw_count, 3);
        assert!(pass.bytes.len() <= 0x10_0000);
        // Verify the VDM stream contains 3 indexed draws (`0x4000_0001` restart publish) + terminate.
        let vdm_off = (pass.vdm_stream_va - pass.base_va) as usize;
        let vdm = &pass.bytes[vdm_off..vdm_off + pass.vdm_stream_size as usize];
        let words: Vec<u32> = vdm
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let indexed_count = words.iter().filter(|&&w| w == 0x4000_0001).count();
        assert_eq!(indexed_count, 3);
        assert_eq!(words[words.len() - 8], 0xc000_0000);
    }

    #[test]
    fn hal_draw_pass_builds_full_ten_shader_splash_ui_suite_cleanly() {
        use crate::apple9::splash_shaders::{
            SPLASH_BACKDROP, SPLASH_BUTTON, SPLASH_CARD, SPLASH_CURSOR, SPLASH_PLASMA,
            SPLASH_ROTARY, SPLASH_SCOPE, SPLASH_SLIDER, SPLASH_TEXT, SPLASH_TOGGLE,
        };
        let target = LinearSurfaceTarget::new(
            0x20_0000_0000,
            1920,
            1080,
            1920 * 4,
            PixelFormat::B8G8R8A8Unorm,
        )
        .unwrap();
        let quad_geom: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let geom: Vec<u8> = quad_geom.iter().flat_map(|f| f.to_le_bytes()).collect();
        let indices: [u16; 6] = [0, 1, 2, 2, 1, 3];
        let zeros96 = [0u8; 96];
        let unif20 = [0u8; 20];
        let atlas = Texture2dDesc::new(
            0x21_0000_0000,
            512,
            512,
            PixelFormat::R8G8B8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: 512 * 4 },
            512 * 512 * 4,
        )
        .unwrap();
        let samp = SamplerDesc::default();
        let mk = |shader, inst_bytes: usize, unif_bytes: usize, textured: bool| Apple9HalDraw {
            shader,
            geometry: &geom,
            instances: &zeros96[..inst_bytes],
            uniforms: &unif20[..unif_bytes],
            textures: if textured { core::slice::from_ref(&atlas) } else { &[] },
            samplers: if textured { core::slice::from_ref(&samp) } else { &[] },
            indices_u16: Some(&indices),
            primitive: PrimitiveTopology::TriangleList,
            vertex_count: 6,
            instance_count: 1,
            vertex_start: 0,
            viewport_flip_y: true,
            viewport_rect: None,
            scissor_rect: None,
        };
        let draws = [
            mk(&SPLASH_BACKDROP, 0, 16, false),
            mk(&SPLASH_CARD, 96, 8, false),
            mk(&SPLASH_BUTTON, 80, 8, false),
            mk(&SPLASH_SLIDER, 64, 8, false),
            mk(&SPLASH_ROTARY, 48, 8, false),
            mk(&SPLASH_TOGGLE, 48, 8, false),
            mk(&SPLASH_PLASMA, 32, 16, false),
            mk(&SPLASH_SCOPE, 32, 16, false),
            mk(&SPLASH_TEXT, 48, 20, true),
            mk(&SPLASH_CURSOR, 16, 8, false),
        ];
        let pass = build_apple9_hal_draw_pass(
            &target,
            [0.03, 0.04, 0.07, 1.0],
            &draws,
            0x10_1000_0000,
            1u64 << 40,
        )
        .unwrap();
        assert_eq!(pass.draw_count, 10);
        assert!(pass.bytes.len() <= 0x4_0000);
    }
}
