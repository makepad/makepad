// SPDX-License-Identifier: MIT OR Apache-2.0
//! Ready-to-submit Apple9 (`G16G`) offline GPU payload builders for G1a (compute fill),
//! G1b (3D clear), and G2 (3D textured quad).
//!
//! Each builder lays out a self-contained buffer dual-mapped at both a low client VA
//! (`payload_base_va`, inside `CONTEXT_BASE..+4 GiB` for renders or `< 1 << 40` for compute)
//! and `exec_base_va` (`USC_EXEC_BASE = 1 << 40`).
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::apple9::desc::{
    apple9_compute_groups, build_apple9_cf_bindings_linear, build_apple9_launch_stub, build_apple9_ppp_record,
    emit_apple9_cdm_direct_dispatch, emit_apple9_vdm_direct_draw, pack_apple9_pbe_linear,
    pack_apple9_sampler, pack_apple9_texture_2d, write_apple9_entry_arena_header,
    write_apple9_entry_block, Apple9LaunchParams, Apple9LaunchStage, Apple9PppDrawState,
    Apple9VdmDrawState, APPLE9_COMPUTE_GEOMETRY_GROUPS_OFFSET,
    APPLE9_COMPUTE_DIRECT_MAX_RESOURCES, APPLE9_COMPUTE_RESOURCE_RECORD_SIZE,
    APPLE9_ENTRY_BLOCK_SIZE, APPLE9_ENTRY_CODE_OFFSET,
    APPLE9_ENTRY_HEADER_SIZE, APPLE9_ENTRY_MAX_OFFSET,
};
use crate::apple9::isa::{
    apple9_tile_bytes, build_apple9_bg_clear_shader, build_apple9_compute_fill_shader,
    build_apple9_eot_store_shader, build_apple9_textured_quad_fs, build_apple9_textured_quad_vs,
    encode_float2, encode_get_sr32_lo, encode_half_conv,
    encode_halt, encode_i2f32, encode_literal32, encode_pack_rgb10a2, encode_pack_unorm_4x8,
    encode_pub_mov4, encode_texture_sample_2d_lod0, encode_tile_access, encode_tile_fence,
    encode_tile_store, encode_wait, sr, Apple9Float2Op, Apple9Program,
};
use crate::desc::{
    check_aligned_va, check_usc_va, AddressMode, BorderColor, CrIspZlsPixels, CrPppControl, DescError, FilterMode,
    IspBackgroundDesc, LinearSurfaceTarget, PixelFormat, PrimitiveTopology, RenderTargetGeometry,
    ResourceCounts, SamplerDesc, ScissorDesc, Texture2dDesc, TextureLayoutKind, TileDims,
    VdmStreamBuilder, ZlsControlDesc, ZlsFormat,
};
use crate::payload::{
    Clear3dPayload, ComputeFillPattern, ComputeFillPayload, PayloadError, TexturedQuadPayload,
    CONTEXT_BASE,
};
use crate::wire::{put32, put64};

pub(crate) struct DualArena {
    pub(crate) low_base: u64,
    pub(crate) exec_base: u64,
    origin: usize,
    bytes: Vec<u8>,
}

impl DualArena {
    pub(crate) fn new(low_base: u64, exec_base: u64) -> Self {
        let mut hdr = [0u8; APPLE9_ENTRY_HEADER_SIZE];
        write_apple9_entry_arena_header(&mut hdr);
        Self { low_base, exec_base, origin: 0, bytes: hdr.to_vec() }
    }

    fn with_origin(low_base: u64, exec_base: u64, origin: usize) -> Result<Self, PayloadError> {
        check_aligned_va(low_base, 0x3fff)?;
        check_usc_va(exec_base)?;
        // Both mappings belong to the client address space, never the firmware half.
        if low_base.max(exec_base) > crate::uat::TTBR0_MAX_VA {
            return Err(DescError::AddressOutOfAperture(low_base.max(exec_base)).into());
        }
        if origin == 0 {
            return Ok(Self::new(low_base, exec_base));
        }
        if origin < APPLE9_ENTRY_HEADER_SIZE || (origin & 63) != 0 {
            return Err(DescError::UnalignedAddress(origin as u64).into());
        }
        // Bound the offset before arena arithmetic and narrowing entry addresses to u32.
        // The launch encoder also checks each actual entry, including the last one.
        if origin > APPLE9_ENTRY_MAX_OFFSET as usize {
            return Err(DescError::FieldOverflow { field: "apple9.arena.origin", value: origin as u64 }.into());
        }
        Ok(Self { low_base, exec_base, origin, bytes: Vec::new() })
    }

    pub(crate) fn reserve_aligned(&mut self, len: usize, align: usize) -> usize {
        let abs = (self.origin + self.bytes.len()).next_multiple_of(align);
        self.bytes.resize(abs - self.origin + len, 0);
        abs
    }

    pub(crate) fn push_aligned(&mut self, data: &[u8], align: usize) -> usize {
        let abs = (self.origin + self.bytes.len()).next_multiple_of(align);
        self.bytes.resize(abs - self.origin, 0);
        self.bytes.extend_from_slice(data);
        abs
    }

    fn slice_mut(&mut self, abs_off: usize, len: usize) -> &mut [u8] {
        let local = abs_off - self.origin;
        &mut self.bytes[local..local + len]
    }

    pub(crate) fn low_va(&self, off: usize) -> u64 {
        self.low_base + off as u64
    }

    pub(crate) fn exec_va(&self, off: usize) -> u64 {
        self.exec_base + off as u64
    }

    pub(crate) fn install_entry(&mut self, block_off: usize, body_off: usize, compute: bool) -> Result<u32, PayloadError> {
        let entry_off = block_off + APPLE9_ENTRY_CODE_OFFSET;
        let mut block = [0u8; APPLE9_ENTRY_BLOCK_SIZE];
        write_apple9_entry_block(&mut block, self.exec_va(entry_off), self.exec_va(body_off), compute)?;
        self.slice_mut(block_off, APPLE9_ENTRY_BLOCK_SIZE).copy_from_slice(&block);
        Ok(entry_off as u32)
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

/// Milestone G1a (`Apple9` / `G16G`): builds the entry arena, compute fill shader, resource
/// record, executable launch stub, and `CDM` direct dispatch stream targeting `target`.
pub fn build_apple9_compute_fill_cdm(
    target: &LinearSurfaceTarget,
    pattern: ComputeFillPattern,
    payload_base_va: u64,
    exec_base_va: u64,
) -> Result<ComputeFillPayload, PayloadError> {
    build_apple9_compute_fill_cdm_at(target, pattern, payload_base_va, exec_base_va, 0)
}

/// Builds a compute fill payload placed at `arena_offset` bytes inside `(payload_base_va, exec_base_va)`.
///
/// Use `arena_offset == 0` for the first dispatch (emits the `0x340`-byte entry arena header at
/// offset `0`), and a distinct 64-byte-aligned `arena_offset >= 0x340` (e.g. `0x4000 * slot`) for
/// subsequent dispatches so previously executed USC instruction-cache lines are never overwritten
/// in place. The returned `bytes` slice starts at `payload_base_va + arena_offset`.
pub fn build_apple9_compute_fill_cdm_at(
    target: &LinearSurfaceTarget,
    pattern: ComputeFillPattern,
    payload_base_va: u64,
    exec_base_va: u64,
    arena_offset: usize,
) -> Result<ComputeFillPayload, PayloadError> {
    let program = build_apple9_compute_fill_shader(target.width(), target.height(), target.stride_bytes() >> 2, pattern)?;
    let global = [target.width().next_multiple_of(16), target.height().next_multiple_of(16), 1];
    let arena = DualArena::with_origin(payload_base_va, exec_base_va, arena_offset)?;
    compute_fill_payload(arena, &program, target.gpu_va(), global)
}

/// Build the resource record and matching executable literals from one set
/// of roots. Root zero is reserved for the three threadgroup counts.
pub fn build_apple9_compute_launch(
    exec_base: u64,
    entry_offset: u32,
    publication_count: u16,
    record_va: u64,
    resources: &[u64],
    groups: [u32; 3],
) -> Result<([u8; APPLE9_COMPUTE_RESOURCE_RECORD_SIZE], Vec<u8>), PayloadError> {
    if !(1..=APPLE9_COMPUTE_DIRECT_MAX_RESOURCES).contains(&resources.len())
        || groups.contains(&0) || record_va & 63 != 0
        || record_va > crate::uat::TTBR0_MAX_VA - (APPLE9_COMPUTE_RESOURCE_RECORD_SIZE - 1) as u64
        || resources.iter().any(|&va| va == 0 || va > crate::uat::TTBR0_MAX_VA)
    {
        return Err(PayloadError::InvalidWork);
    }
    let mut record = [0; APPLE9_COMPUTE_RESOURCE_RECORD_SIZE];
    let mut words = [0; 2 * (1 + APPLE9_COMPUTE_DIRECT_MAX_RESOURCES)];
    let groups_va = record_va + APPLE9_COMPUTE_GEOMETRY_GROUPS_OFFSET as u64;
    for (i, va) in core::iter::once(groups_va).chain(resources.iter().copied()).enumerate() {
        put64(&mut record, i * 8, va);
        words[2 * i] = va as u32;
        words[2 * i + 1] = (va >> 32) as u32;
    }
    for (d, count) in groups.into_iter().enumerate() {
        put32(&mut record, APPLE9_COMPUTE_GEOMETRY_GROUPS_OFFSET + d * 4, count);
    }
    let stub = build_apple9_launch_stub(Apple9LaunchStage::Compute, &Apple9LaunchParams {
        shader_base: exec_base, resource_table: record_va, entry_offset, publication_count,
        frame_extent_a: 0, frame_extent_b: 0, tile_bytes: 0, samples: 0, threadgroup_memory_bytes: 0,
        resource_count: resources.len(), root_words: &words,
    })?;
    Ok((record, stub))
}

/// Recover the relocatable inputs of an offline G1a fill. Require the exact
/// expected layout before admitting it to the persistent compute arena.
pub fn apple9_compute_fill_parts(cdm: &ComputeFillPayload, low: u64, exec: u64, origin: usize)
    -> Result<(Apple9Program, u64), PayloadError>
{
    let arena = DualArena::with_origin(low, exec, origin)?;
    let offset = |va: u64| va.checked_sub(exec).and_then(|v| usize::try_from(v).ok())
        .and_then(|v| v.checked_sub(origin)).ok_or(PayloadError::InvalidWork);
    let at = offset(cdm.uniform_va)?;
    let shader = cdm.bytes.get(offset(cdm.shader_va)?..at).ok_or(PayloadError::InvalidWork)?;
    let len = super::isa_ext::apple9_stage_stats(shader).map_err(|_| PayloadError::InvalidWork)?.body_bytes;
    let record = cdm.bytes[at..].get(..APPLE9_COMPUTE_RESOURCE_RECORD_SIZE).ok_or(PayloadError::InvalidWork)?;
    let target = u64::from_le_bytes(record[8..16].try_into().unwrap());
    let program = Apple9Program { bytes: shader[..len].to_vec(), publication_count: 0 };
    if *cdm != compute_fill_payload(arena, &program, target, cdm.global_size)? {
        return Err(PayloadError::InvalidWork);
    }
    Ok((program, target))
}

fn compute_fill_payload(mut arena: DualArena, program: &Apple9Program, fb_va: u64, global_size: [u32; 3])
    -> Result<ComputeFillPayload, PayloadError>
{
    let base_va = arena.low_va(arena.origin);
    let entry_block_off = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let shader_off = arena.push_aligned(&program.finish_with_prefetch_pad(), 64);
    let entry_offset = arena.install_entry(entry_block_off, shader_off, true)?;
    let local_size = [16, 16, 1];
    let groups = apple9_compute_groups(global_size, local_size)?;
    let record_off = arena.reserve_aligned(APPLE9_COMPUTE_RESOURCE_RECORD_SIZE, 64);
    let record_va = arena.exec_va(record_off);
    let (record, launch_stub) = build_apple9_compute_launch(arena.exec_base, entry_offset,
        program.publication_count, record_va, &[fb_va], groups)?;
    arena.slice_mut(record_off, record.len()).copy_from_slice(&record);
    let launch_off = arena.push_aligned(&launch_stub, 64);
    let launch_va = arena.exec_va(launch_off);

    let cdm_bytes = emit_apple9_cdm_direct_dispatch(launch_va, global_size, local_size, true)?;
    let cdm_stream_size = cdm_bytes.len() as u32;
    let cdm_off = arena.push_aligned(&cdm_bytes, 64);

    // Reserve a trailing 1 KiB guard so USC instruction prefetches past the launch stub stay mapped.
    let _ = arena.reserve_aligned(1024, 64);

    let cdm_stream_va = arena.low_va(cdm_off);
    let shader_va = arena.exec_va(shader_off);

    Ok(ComputeFillPayload {
        bytes: arena.finish(),
        base_va,
        cdm_stream_va,
        cdm_stream_size,
        usc_va: launch_va,
        shader_va,
        uniform_va: record_va,
        global_size,
        local_size,
    })
}

pub(crate) struct Apple9BgEotBundle {
    pub(crate) bg: IspBackgroundDesc,
    pub(crate) eot: IspBackgroundDesc,
    pub(crate) pbe_va: u64,
    pub(crate) bg_shader_va: u64,
    pub(crate) eot_shader_va: u64,
}

/// Initial tile contents of a render pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Apple9Background {
    /// Fill every pixel with an RGBA color.
    Clear([f32; 4]),
    /// Reload the target's previous contents.
    Load,
    /// Another surface, scaled to fit the target with its aspect kept and black bars around it.
    Image(LinearSurfaceTarget),
}

impl From<[f32; 4]> for Apple9Background {
    fn from(rgba: [f32; 4]) -> Self {
        Self::Clear(rgba)
    }
}

/// Nearest-sampled raw view of `target` for a background reload. sRGB targets are read as UNORM
/// so the tile receives the stored bytes unchanged.
fn apple9_load_view(target: &LinearSurfaceTarget) -> Result<(Texture2dDesc, SamplerDesc), PayloadError> {
    let format = match target.format() {
        PixelFormat::B8G8R8A8Srgb => PixelFormat::B8G8R8A8Unorm,
        PixelFormat::R8G8B8A8Srgb => PixelFormat::R8G8B8A8Unorm,
        f => f,
    };
    let stride = target.stride_bytes();
    let layout = TextureLayoutKind::Linear { stride_bytes: stride };
    let bytes = u64::from(stride) * u64::from(target.height());
    let texture = Texture2dDesc::new(target.gpu_va(), target.width(), target.height(), format, layout, bytes)?;
    let nearest = SamplerDesc { min_filter: FilterMode::Nearest, mag_filter: FilterMode::Nearest, ..SamplerDesc::default() };
    Ok((texture, nearest))
}

/// The view of `source` that fits `target`: how to sample it, and per axis the `(bias, scale)`
/// that takes a target pixel to its normalized coordinate. The bars sample the black border.
fn apple9_image_view(source: &LinearSurfaceTarget, target: &LinearSurfaceTarget)
    -> Result<(Texture2dDesc, SamplerDesc, [(f32, f32); 2]), PayloadError>
{
    let (texture, nearest) = apple9_load_view(source)?;
    let (from, to) = ([source.width(), source.height()].map(|n| n as f32), [target.width(), target.height()].map(|n| n as f32));
    if from == to { return Ok((texture, nearest, to.map(|n| (0.5, 1.0 / n)))); }
    let scale = (to[0] / from[0]).min(to[1] / from[1]);
    let sampler = SamplerDesc { min_filter: FilterMode::Linear, mag_filter: FilterMode::Linear,
        wrap_s: AddressMode::ClampToBorder, wrap_t: AddressMode::ClampToBorder,
        border_color: BorderColor::OpaqueBlack, ..SamplerDesc::default() };
    Ok((texture, sampler, core::array::from_fn(|i| {
        let drawn = from[i] * scale;
        (0.5 - (to[i] - drawn) * 0.5, 1.0 / drawn)
    })))
}

/// Background program that samples texture 0 at `(pixel + bias) * scale` and stores the packed
/// tile words of `target`.
fn build_apple9_bg_load_shader(target: &LinearSurfaceTarget, axes: [(f32, f32); 2]) -> Result<Apple9Program, PayloadError> {
    if target.format() == PixelFormat::R32Uint {
        // A float sample of an integer texel would not reproduce the stored bits.
        return Err(DescError::FieldOverflow { field: "apple9.bg_load.format", value: PixelFormat::R32Uint as u64 }.into());
    }
    let mut code = Vec::with_capacity(160);
    // r0, r1 = pixel x, y (slot 1).
    code.extend_from_slice(&encode_get_sr32_lo(0, sr::PIXEL_COORD_X, 1)?);
    code.extend_from_slice(&encode_get_sr32_lo(1, sr::PIXEL_COORD_Y, 1)?);
    code.extend_from_slice(&encode_wait(0x01)?);
    // The Apple9 sampler has no pixel-coordinate mode (§4.4.4): normalize in the shader.
    for (axis, (bias, scale)) in (0u8..).zip(axes) {
        code.extend_from_slice(&encode_literal32(2, bias.to_bits())?);
        code.extend_from_slice(&encode_literal32(3, scale.to_bits())?);
        code.extend_from_slice(&encode_i2f32(axis, axis, false, false, 0)?);
        code.extend_from_slice(&encode_float2(Apple9Float2Op::Fadd, axis, axis, 2, false, false, 0)?);
        code.extend_from_slice(&encode_float2(Apple9Float2Op::Fmul, axis, axis, 3, false, false, 0)?);
        code.extend_from_slice(&encode_pub_mov4(axis, axis, false, 0)?);
    }
    code.extend_from_slice(&encode_wait(0x01)?);
    // r4..r7 = texel (slot 2), packed into the format's tile words and stored from tile word 0
    // (sample mask 1 in r9).
    code.extend_from_slice(&encode_texture_sample_2d_lod0(4, 0, 0, 0, 2, 0)?);
    code.extend_from_slice(&encode_wait(0x02)?);
    let words: &[u8] = match target.format() {
        PixelFormat::R10G10B10A2Unorm | PixelFormat::X2R10G10B10Unorm => {
            code.extend_from_slice(&encode_pack_rgb10a2(8, 4, 5, 6, 7, 0, 0)?);
            &[8]
        }
        PixelFormat::R32Float => &[4],
        PixelFormat::R32G32B32A32Float => &[4, 5, 6, 7],
        PixelFormat::R16G16B16A16Float => {
            // NEEDS-PROBE: the high-half HALF_CONV destination on M4 hardware.
            for (dst, lo, hi) in [(8, 4, 5), (10, 6, 7)] {
                code.extend_from_slice(&encode_half_conv(dst, lo, false, false, false, true, 0)?);
                code.extend_from_slice(&encode_half_conv(dst, hi, false, true, false, true, 0)?);
            }
            &[8, 10]
        }
        _ => {
            code.extend_from_slice(&encode_pack_unorm_4x8(8, 4, 5, 6, 7, 0)?);
            &[8]
        }
    };
    code.extend_from_slice(&encode_literal32(9, 1)?);
    code.extend_from_slice(&encode_tile_access(0x600)?);
    code.extend_from_slice(&encode_tile_access(0x80c)?);
    for (i, &reg) in words.iter().enumerate() {
        // Every store but the last keeps the mask alive for the next one.
        code.extend_from_slice(&encode_tile_store(reg, 9, i + 1 < words.len(), i as u8, 0)?);
    }
    code.extend_from_slice(&encode_tile_fence(0x020c, 0)?);
    code.extend_from_slice(&encode_halt());
    Ok(Apple9Program { bytes: code, publication_count: 2 })
}

pub(crate) fn build_apple9_bg_eot(
    arena: &mut DualArena,
    bg_entry_block: usize,
    eot_entry_block: usize,
    target: &LinearSurfaceTarget,
    background: impl Into<Apple9Background>,
) -> Result<Apple9BgEotBundle, PayloadError> {
    let pbe = pack_apple9_pbe_linear(target)?;
    let pbe_off = arena.push_aligned(&pbe, 64);
    let pbe_va = arena.low_va(pbe_off);

    let (bg_prog, bg_textures, bg_samplers) = match background.into() {
        Apple9Background::Clear(rgba) => (build_apple9_bg_clear_shader(rgba, target.format())?, 0, 0),
        image @ (Apple9Background::Load | Apple9Background::Image(_)) => {
            let source = if let Apple9Background::Image(source) = &image { source } else { target };
            let (texture, sampler, axes) = apple9_image_view(source, target)?;
            let texture_off = arena.push_aligned(&pack_apple9_texture_2d(&texture)?, 64);
            let sampler_off = arena.push_aligned(&pack_apple9_sampler(&sampler)?, 64);
            (build_apple9_bg_load_shader(target, axes)?, arena.low_va(texture_off), arena.low_va(sampler_off))
        }
    };
    let bg_shader_off = arena.push_aligned(&bg_prog.finish_with_prefetch_pad(), 64);
    let bg_entry = arena.install_entry(bg_entry_block, bg_shader_off, false)?;

    let eot_prog = build_apple9_eot_store_shader(target.format())?;
    let eot_shader_off = arena.push_aligned(&eot_prog.finish_with_prefetch_pad(), 64);
    let eot_entry = arena.install_entry(eot_entry_block, eot_shader_off, false)?;

    let tile_bytes = apple9_tile_bytes(target.format());
    let bg_launch_off = emit_graphics_stage(arena, true, bg_entry, bg_prog.publication_count, tile_bytes, 1,
        bg_textures, bg_samplers, 0)?;
    let eot_launch_off =
        emit_graphics_stage(arena, true, eot_entry, eot_prog.publication_count, tile_bytes, 1, pbe_va, 0, 0)?;

    let bg = IspBackgroundDesc::from_va(
        arena.exec_va(bg_launch_off),
        arena.exec_base,
        ResourceCounts::default(),
    )?;
    let eot = IspBackgroundDesc::from_va(
        arena.exec_va(eot_launch_off),
        arena.exec_base,
        ResourceCounts::default(),
    )?;

    Ok(Apple9BgEotBundle {
        bg,
        eot,
        pbe_va,
        bg_shader_va: arena.exec_va(bg_shader_off),
        eot_shader_va: arena.exec_va(eot_shader_off),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_graphics_stage(
    arena: &mut DualArena,
    fragment: bool,
    entry_offset: u32,
    publication_count: u16,
    tile_bytes: u8,
    samples: u8,
    textures_va: u64,
    samplers_va: u64,
    table_va: u64,
) -> Result<usize, PayloadError> {
    // 64-byte root table followed by 256-byte executable launch stub.
    let mut roots = [0u8; 64];
    put64(&mut roots, 0, textures_va);
    put64(&mut roots, 8, samplers_va);
    put64(&mut roots, 16, table_va);
    let roots_off = arena.push_aligned(&roots, 64);
    let stub = build_apple9_launch_stub(
        if fragment { Apple9LaunchStage::Fragment } else { Apple9LaunchStage::Vertex },
        &Apple9LaunchParams {
            shader_base: arena.exec_base,
            resource_table: arena.exec_va(roots_off),
            entry_offset,
            publication_count,
            frame_extent_a: 0,
            frame_extent_b: 0,
            tile_bytes: if fragment { tile_bytes } else { 0 },
            samples: if fragment { samples } else { 0 },
            threadgroup_memory_bytes: 0,
            resource_count: 0,
            root_words: &[],
        },
    )?;
    Ok(arena.push_aligned(&stub, 64))
}

/// Milestone G1b (`Apple9` / `G16G`): builds the `bg` clear + `eot` `BLOCK_IMAGE_STORE` +
/// Apple9 `PBE` + `Stream Terminate` VDM stream for a hardware 3D clear pass.
pub fn build_apple9_clear_3d_pass(
    target: &LinearSurfaceTarget,
    clear_rgba: [f32; 4],
    payload_base_va: u64,
    exec_base_va: u64,
) -> Result<Clear3dPayload, PayloadError> {
    build_apple9_clear_3d_pass_at(target, clear_rgba, payload_base_va, exec_base_va, 0)
}

/// Places a clear or load pass at a byte offset within the dual-mapped command arena.
/// Keep both bases fixed. Offset zero emits the shared USC header. Other offsets
/// must be 64-byte aligned and leave the header mapped at zero. Upload `bytes`
/// at the returned `base_va` (`payload_base_va + arena_offset`).
pub fn build_apple9_clear_3d_pass_at(
    target: &LinearSurfaceTarget,
    background: impl Into<Apple9Background>,
    payload_base_va: u64,
    exec_base_va: u64,
    arena_offset: usize,
) -> Result<Clear3dPayload, PayloadError> {
    let mut arena = DualArena::with_origin(payload_base_va, exec_base_va, arena_offset)?;
    if !(CONTEXT_BASE..CONTEXT_BASE + (1u64 << 32)).contains(&payload_base_va) {
        return Err(DescError::AddressOutOfAperture(payload_base_va).into());
    }
    let base_va = arena.low_va(arena_offset);
    let bg_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let eot_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);

    let bg_eot = build_apple9_bg_eot(&mut arena, bg_block, eot_block, target, background)?;

    let scissor = ScissorDesc::from_rect(target.width() as u16, target.height() as u16).encode_words()?;
    let scissor_bytes: Vec<u8> = scissor.iter().flat_map(|w| w.to_le_bytes()).collect();
    let scissor_off = arena.push_aligned(&scissor_bytes, 16);
    let vdm_off = arena.push_aligned(&VdmStreamBuilder::new().finish_bytes(), 16);
    let _ = arena.reserve_aligned(1024, 64);
    let end = base_va + arena.bytes.len() as u64;
    if end > CONTEXT_BASE + (1u64 << 32) {
        return Err(DescError::AddressOutOfAperture(end).into());
    }

    let geom = RenderTargetGeometry::compute(0, 0, target.width(), target.height(), TileDims::Tile32x32)?;
    let tan_60 = f32::from_bits(0x3fdd_b3d9);

    Ok(Clear3dPayload {
        vdm_stream_va: arena.low_va(vdm_off),
        scissor_va: arena.low_va(scissor_off),
        bytes: arena.finish(),
        base_va,
        bg: bg_eot.bg,
        eot: bg_eot.eot,
        pbe_va: bg_eot.pbe_va,
        clear_color_va: 0,
        bg_shader_va: bg_eot.bg_shader_va,
        eot_shader_va: bg_eot.eot_shader_va,
        geom,
        zls_ctrl_word: ZlsControlDesc::memoryless(ZlsFormat::Z32Float).encode_word(),
        isp_zls_pixels_word: CrIspZlsPixels { width: target.width(), height: target.height() }.encode_word()?,
        ppp_ctrl_word: CrPppControl::default().encode_word(),
        isp_merge_upper_x_bits: (tan_60 / target.width() as f32).to_bits(),
        isp_merge_upper_y_bits: (tan_60 / target.height() as f32).to_bits(),
        utile_width_px: 32,
        utile_height_px: 32,
        sample_size_bytes: 8,
    })
}

/// Milestone G2 (`Apple9` / `G16G`): builds the full `VDM` + `PPP` + `CF` + `TEXTURE` + `SAMPLER` +
/// `PBE` + 32-byte-strided VBO + Apple9 VS/FS/`bg`/`eot` launch stubs for a screen-space textured quad.
pub fn build_apple9_textured_quad_pass(
    target: &LinearSurfaceTarget,
    texture: &Texture2dDesc,
    sampler: &SamplerDesc,
    clear_rgba: [f32; 4],
    payload_base_va: u64,
    exec_base_va: u64,
) -> Result<TexturedQuadPayload, PayloadError> {
    check_aligned_va(payload_base_va, 0x3fff)?;
    check_usc_va(exec_base_va)?;
    if !(CONTEXT_BASE..CONTEXT_BASE + (1u64 << 32)).contains(&payload_base_va) {
        return Err(PayloadError::Desc(DescError::AddressOutOfAperture(payload_base_va)));
    }

    let mut arena = DualArena::new(payload_base_va, exec_base_va);
    let bg_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let eot_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let vs_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);
    let fs_block = arena.reserve_aligned(APPLE9_ENTRY_BLOCK_SIZE, 64);

    // 1. Background clear + EOT store.
    let bg_eot = build_apple9_bg_eot(&mut arena, bg_block, eot_block, target, clear_rgba)?;

    // 2. Quad VBO: 4 vertices x 8 floats (32-byte stride: pos.xyzw, u, v, pad, pad).
    #[rustfmt::skip]
    let quad_verts: [f32; 32] = [
        -1.0, -1.0, 0.0, 1.0,  0.0, 0.0, 0.0, 0.0,
         1.0, -1.0, 0.0, 1.0,  1.0, 0.0, 0.0, 0.0,
        -1.0,  1.0, 0.0, 1.0,  0.0, 1.0, 0.0, 0.0,
         1.0,  1.0, 0.0, 1.0,  1.0, 1.0, 0.0, 0.0,
    ];
    let vbo_bytes: Vec<u8> = quad_verts.iter().flat_map(|f| f.to_le_bytes()).collect();
    let vbo_off = arena.push_aligned(&vbo_bytes, 64);
    let vertex_buffer_va = arena.low_va(vbo_off);

    // 3. Apple9 32-byte Texture & Sampler descriptors.
    let tex_desc = pack_apple9_texture_2d(texture)?;
    let tex_off = arena.push_aligned(&tex_desc, 64);
    let texture_desc_va = arena.low_va(tex_off);
    let samp_desc = pack_apple9_sampler(sampler)?;
    let samp_off = arena.push_aligned(&samp_desc, 64);
    let sampler_desc_va = arena.low_va(samp_off);

    // 4. Scissor descriptor (`isp_scissor_base`).
    let scissor_words = ScissorDesc::from_rect(target.width() as u16, target.height() as u16).encode_words()?;
    let scissor_bytes: Vec<u8> = scissor_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let scissor_off = arena.push_aligned(&scissor_bytes, 16);

    // 5. Coefficient binding table (CF0 = 1/W, CF1..2 = linear UV) in USC exec space.
    let (cf_bytes, cf_count) = build_apple9_cf_bindings_linear(2)?;
    let cf_off = arena.push_aligned(&cf_bytes, 64);

    // 6. VS & FS shaders + launch stubs.
    let vs_prog = build_apple9_textured_quad_vs()?;
    let vs_shader_off = arena.push_aligned(&vs_prog.finish_with_prefetch_pad(), 64);
    let vs_entry = arena.install_entry(vs_block, vs_shader_off, false)?;
    let vs_launch_off = emit_graphics_stage(
        &mut arena,
        false,
        vs_entry,
        vs_prog.publication_count,
        0,
        0,
        0,
        0,
        vertex_buffer_va,
    )?;

    let fs_prog = build_apple9_textured_quad_fs(target.format())?;
    let fs_shader_off = arena.push_aligned(&fs_prog.finish_with_prefetch_pad(), 64);
    let fs_entry = arena.install_entry(fs_block, fs_shader_off, false)?;
    let fs_launch_off = emit_graphics_stage(
        &mut arena,
        true,
        fs_entry,
        fs_prog.publication_count,
        4,
        1,
        texture_desc_va,
        sampler_desc_va,
        0,
    )?;

    // 7. Apple9 256-byte PPP record (in CONTEXT_BASE aperture).
    let ppp = build_apple9_ppp_record(&Apple9PppDrawState {
        varying_components: 2,
        cf_table_offset: cf_off as u32,
        cf_binding_count: cf_count,
        fragment_launch_offset: fs_launch_off as u32,
        tile_bytes: 4,
        width: target.width(),
        height: target.height(),
        ordered_tile_access: false,
        scissor_index: 0,
        ..Default::default()
    })?;
    let ppp_off = arena.push_aligned(&ppp, 64);
    let ppp_state_va = arena.low_va(ppp_off);
    let ppp_context_offset = (ppp_state_va - CONTEXT_BASE) as u32;

    // 8. Apple9 VDM direct draw stream.
    let vdm_bytes = emit_apple9_vdm_direct_draw(&Apple9VdmDrawState {
        ppp_context_offset,
        vertex_launch_offset: vs_launch_off as u32,
        scalar_outputs: 6,
        primitive: PrimitiveTopology::TriangleStrip,
        vertex_count: 4,
        instance_count: 1,
        vertex_start: 0,
    })?;
    let vdm_stream_size = vdm_bytes.len() as u32;
    let vdm_off = arena.push_aligned(&vdm_bytes, 16);

    let _ = arena.reserve_aligned(1024, 64);

    let geom = RenderTargetGeometry::compute(0, 0, target.width(), target.height(), TileDims::Tile32x32)?;
    let tan_60 = f32::from_bits(0x3fdd_b3d9);

    let vdm_stream_va = arena.low_va(vdm_off);
    let scissor_va = arena.low_va(scissor_off);
    let cf_bindings_va = arena.exec_va(cf_off);
    let vs_usc_va = arena.exec_va(vs_launch_off);
    let fs_usc_va = arena.exec_va(fs_launch_off);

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_roots_fit_before_geometry_and_preserve_high_bits() {
        let exec = 1 << 40;
        let record = exec + 0x800000;
        let roots: [u64; APPLE9_COMPUTE_DIRECT_MAX_RESOURCES] =
            core::array::from_fn(|i| 0x20_0000_0000 + i as u64 * 0x4000);
        let build = |args: &[u64]| build_apple9_compute_launch(exec, 0x440, 0, record, args, [3, 5, 7]);
        let (bytes, stub) = build(&roots).unwrap();
        assert_eq!(stub.len(), super::super::APPLE9_COMPUTE_LAUNCH_SIZE);
        assert_eq!(&bytes[..8], &(record + 0xc0).to_le_bytes());
        for (i, va) in roots.iter().enumerate() {
            assert_eq!(&bytes[8 + i * 8..16 + i * 8], &va.to_le_bytes());
        }
        assert_eq!(&bytes[0xc0..0xcc], &[3,0,0,0,5,0,0,0,7,0,0,0]);
        assert!(build(&[]).is_err());
        assert!(build(&[0x4000; APPLE9_COMPUTE_DIRECT_MAX_RESOURCES + 1]).is_err());
        assert!(build(&[crate::uat::TTBR0_MAX_VA + 1]).is_err());
    }

    #[test]
    fn last_compute_entry_checks_the_actual_branch_offset() {
        let target = LinearSurfaceTarget::new(0x20_0000_0000, 64, 64, 256, PixelFormat::B8G8R8A8Unorm).unwrap();
        let build = |at| build_apple9_compute_fill_cdm_at(&target, ComputeFillPattern::Solid(0),
            CONTEXT_BASE, 1 << 40, at);
        let last = (APPLE9_ENTRY_MAX_OFFSET as usize - APPLE9_ENTRY_CODE_OFFSET) & !63;
        assert!(build(last).is_ok());
        assert!(build(last + 64).is_err());
    }

    #[test]
    fn clear_slot_relocates_both_launches_and_the_store_target() {
        let fb = LinearSurfaceTarget::new(0x20_0000_0000, 64, 64, 256, PixelFormat::B8G8R8A8Unorm).unwrap();
        let (low, exec) = (CONTEXT_BASE + 0x1000_0000, 1 << 40);
        let clear = |offset| build_apple9_clear_3d_pass_at(&fb, [0.; 4], low, exec, offset).unwrap();
        let first = clear(0);
        assert_eq!(first, build_apple9_clear_3d_pass(&fb, [0.; 4], low, exec).unwrap());
        assert_eq!(&first.bytes[..4], &(APPLE9_ENTRY_HEADER_SIZE as u32).to_le_bytes());

        let offset = 4 << 20;
        let slot = clear(offset);
        assert_eq!(slot.base_va, low + offset as u64);
        assert_eq!(slot.bytes.len() + APPLE9_ENTRY_HEADER_SIZE, first.bytes.len());
        assert_eq!(&slot.bytes[..4], &(APPLE9_ENTRY_BLOCK_SIZE as u32).to_le_bytes());
        let delta = (offset - APPLE9_ENTRY_HEADER_SIZE) as u64;
        assert_eq!(slot.scissor_va, first.scissor_va + delta);
        assert_eq!(slot.vdm_stream_va, first.vdm_stream_va + delta);
        assert_eq!(slot.bg_shader_va, first.bg_shader_va + delta);
        assert_eq!(slot.eot_shader_va, first.eot_shader_va + delta);
        let pbe = (slot.pbe_va - slot.base_va) as usize;
        let packed = pack_apple9_pbe_linear(&fb).unwrap();
        assert_eq!(&slot.bytes[pbe..pbe + packed.len()], &packed);
        for (i, desc) in [slot.bg, slot.eot].iter().enumerate() {
            let launch = desc.usc_offset() as usize - offset;
            // Graphics roots precede the launch stub. EOT reads the low PBE address.
            let roots = launch - 64;
            let texture = u64::from_le_bytes(slot.bytes[roots..roots + 8].try_into().unwrap());
            assert_eq!(texture, if i == 0 { 0 } else { slot.pbe_va });
            let entry = offset + i * APPLE9_ENTRY_BLOCK_SIZE + APPLE9_ENTRY_CODE_OFFSET;
            let target = launch + 16 + 3 * 14 + 8;
            assert_eq!(&slot.bytes[target..target + 2], &[0x77, 0x01]);
            assert_eq!(&slot.bytes[target + 2..target + 5], &(2 * entry as u32 + 0x2a).to_le_bytes()[..3]);
        }
    }

    #[test]
    fn clear_slot_rejects_header_overlap_misalignment_and_overflow() {
        let fb = LinearSurfaceTarget::new(0x20_0000_0000, 64, 64, 256, PixelFormat::B8G8R8A8Unorm).unwrap();
        let clear = |base, offset| build_apple9_clear_3d_pass_at(&fb, [0.; 4], base, 1 << 40, offset);
        for offset in [64, APPLE9_ENTRY_HEADER_SIZE + 1] {
            assert_eq!(clear(CONTEXT_BASE, offset), Err(DescError::UnalignedAddress(offset as u64).into()));
        }
        // At 0x7fff00 BG fits in the launch target field, but EOT does not.
        for offset in [0x7fff00, 0x800000, usize::MAX & !63] {
            assert!(matches!(clear(CONTEXT_BASE, offset), Err(PayloadError::Desc(DescError::FieldOverflow { .. }))));
        }
        let last_page = CONTEXT_BASE + (1 << 32) - 0x4000;
        assert!(matches!(clear(last_page, 0x3fc0), Err(PayloadError::Desc(DescError::AddressOutOfAperture(_)))));
        let high = u64::MAX & !0x3fff;
        assert_eq!(build_apple9_clear_3d_pass_at(&fb, [0.; 4], CONTEXT_BASE, high, 0x4000),
            Err(DescError::AddressOutOfAperture(high).into()));
    }

    fn half_texel(target: &LinearSurfaceTarget) -> [(f32, f32); 2] {
        [target.width(), target.height()].map(|n| (0.5, 1.0 / n as f32))
    }

    #[test]
    fn load_background_samples_a_raw_view_of_the_target() {
        let fb = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 256, PixelFormat::B8G8R8A8Srgb).unwrap();
        let (low, exec) = (CONTEXT_BASE + 0x1000_0000, 1 << 40);
        let offset = 4 << 20;
        let pass = build_apple9_clear_3d_pass_at(&fb, Apple9Background::Load, low, exec, offset).unwrap();
        let clear = build_apple9_clear_3d_pass_at(&fb, [0.; 4], low, exec, offset).unwrap();
        assert_eq!(clear, build_apple9_clear_3d_pass_at(&fb, Apple9Background::Clear([0.; 4]), low, exec, offset).unwrap());
        assert_ne!(pass.bg_shader_va, clear.bg_shader_va);

        // The BG roots point at a UNORM texture view of the target and a nearest sampler.
        let at = |va: u64| (va - pass.base_va) as usize;
        let roots = pass.bg.usc_offset() as usize - offset - 64;
        let root = |i: usize| u64::from_le_bytes(pass.bytes[roots + i * 8..roots + i * 8 + 8].try_into().unwrap());
        let layout = TextureLayoutKind::Linear { stride_bytes: 256 };
        let view = Texture2dDesc::new(fb.gpu_va(), 64, 32, PixelFormat::B8G8R8A8Unorm, layout, 256 * 32).unwrap();
        let texture = pack_apple9_texture_2d(&view).unwrap();
        assert_eq!(&pass.bytes[at(root(0))..at(root(0)) + texture.len()], &texture);
        let nearest = SamplerDesc { min_filter: FilterMode::Nearest, mag_filter: FilterMode::Nearest, ..SamplerDesc::default() };
        let sampler = pack_apple9_sampler(&nearest).unwrap();
        assert_eq!(&pass.bytes[at(root(1))..at(root(1)) + sampler.len()], &sampler);
        assert_eq!(root(2), 0);

        let program = build_apple9_bg_load_shader(&fb, half_texel(&fb)).unwrap();
        let shader = (pass.bg_shader_va - exec) as usize - offset;
        assert_eq!(&pass.bytes[shader..shader + program.bytes.len()], &program.bytes);
        assert_eq!(program.publication_count, 2);
        let sample = encode_texture_sample_2d_lod0(4, 0, 0, 0, 2, 0).unwrap();
        assert!(program.bytes.windows(sample.len()).any(|w| w == sample));
        let coord = encode_get_sr32_lo(0, sr::PIXEL_COORD_X, 1).unwrap();
        assert!(program.bytes.starts_with(&coord));
        assert_eq!(crate::apple9::isa::validate_apple9_stage(&program.finish_with_prefetch_pad()), Ok(()));

        let rgb10 = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 256, PixelFormat::R10G10B10A2Unorm).unwrap();
        let pack = encode_pack_rgb10a2(8, 4, 5, 6, 7, 0, 0).unwrap();
        assert!(build_apple9_bg_load_shader(&rgb10, half_texel(&rgb10)).unwrap().bytes.windows(pack.len()).any(|w| w == pack));
        // Float targets reload their raw words; an integer target cannot go through a float sample.
        let float = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 256, PixelFormat::R32Float).unwrap();
        let store_r4 = encode_tile_store(4, 9, false, 0, 0).unwrap();
        assert!(build_apple9_bg_load_shader(&float, half_texel(&float)).unwrap().bytes.windows(12).any(|w| w == store_r4));
        let half = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 512, PixelFormat::R16G16B16A16Float).unwrap();
        let program = build_apple9_bg_load_shader(&half, half_texel(&half)).unwrap();
        for (reg, word) in [(8, 0), (10, 1)] {
            let store = encode_tile_store(reg, 9, word == 0, word, 0).unwrap();
            assert!(program.bytes.windows(12).any(|w| w == store), "word {word}");
        }
        let hi = encode_half_conv(8, 5, false, true, false, true, 0).unwrap();
        assert!(program.bytes.windows(6).any(|w| w == hi));
        assert_eq!(crate::apple9::isa::validate_apple9_stage(&program.finish_with_prefetch_pad()), Ok(()));
        let uint = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 256, PixelFormat::R32Uint).unwrap();
        assert!(build_apple9_clear_3d_pass_at(&uint, Apple9Background::Load, low, exec, offset).is_err());
    }

    #[test]
    fn image_background_fits_another_surface_into_the_target() {
        let surface = |va, w, h| LinearSurfaceTarget::new(va, w, h, w * 4, PixelFormat::B8G8R8A8Unorm).unwrap();
        let target = surface(0x20_0000_0000, 1920, 1080);
        // The same size is the reload program over the other surface's texels.
        let same = surface(0x21_0000_0000, 1920, 1080);
        let (view, sampler, axes) = apple9_image_view(&same, &target).unwrap();
        assert_eq!((view.address, sampler, axes), (same.gpu_va(), apple9_load_view(&target).unwrap().1, [(0.5, 1.0 / 1920.0), (0.5, 1.0 / 1080.0)]));
        // 16:10 on 16:9: full height, bars left and right, each edge of the picture on 0 and 1.
        let (_, sampler, [x, y]) = apple9_image_view(&surface(0x21_0000_0000, 3840, 2400), &target).unwrap();
        assert_eq!((sampler.min_filter, sampler.wrap_s, sampler.wrap_t), (FilterMode::Linear, AddressMode::ClampToBorder, AddressMode::ClampToBorder));
        let at = |(bias, scale): (f32, f32), pixel: f32| (pixel - 0.5 + bias) * scale;
        for (axis, edge, want) in [(x, 96.0, 0.0), (x, 1824.0, 1.0), (y, 0.0, 0.0), (y, 1080.0, 1.0)] {
            assert!((at(axis, edge) - want).abs() < 1e-5, "{axis:?} at {edge}");
        }
        assert!(at(x, 0.0) < 0.0 && at(x, 1920.0) > 1.0, "the bars lie outside the picture");
        let (low, exec) = (CONTEXT_BASE + 0x1000_0000, 1 << 40);
        let pass = build_apple9_clear_3d_pass_at(&target, Apple9Background::Image(same), low, exec, 4 << 20).unwrap();
        assert_ne!(pass, build_apple9_clear_3d_pass_at(&target, Apple9Background::Load, low, exec, 4 << 20).unwrap());
    }

    #[test]
    fn narrow_and_wide_targets_clear_their_own_tile_words() {
        use crate::apple9::isa::{apple9_tile_bytes, build_apple9_bg_clear_shader, pack_apple9_tile_words};
        let rgba = [1.0, 0.5, 0.25, 0.75];
        assert_eq!(pack_apple9_tile_words(PixelFormat::R8Unorm, rgba), ([0xff, 0, 0, 0], 1));
        assert_eq!(pack_apple9_tile_words(PixelFormat::R8G8Unorm, rgba), ([0x80ff, 0, 0, 0], 1));
        assert_eq!(pack_apple9_tile_words(PixelFormat::R16G16B16A16Float, rgba), ([0x3800_3c00, 0x3a00_3400, 0, 0], 2));
        assert_eq!(pack_apple9_tile_words(PixelFormat::R32G32B32A32Float, rgba).1, 4);
        for (format, bytes, words) in [(PixelFormat::R8Unorm, 4, 1), (PixelFormat::R8G8Unorm, 4, 1),
            (PixelFormat::B8G8R8A8Unorm, 4, 1), (PixelFormat::R16G16B16A16Float, 8, 2), (PixelFormat::R32G32B32A32Float, 16, 4)] {
            assert_eq!(apple9_tile_bytes(format), bytes);
            let program = build_apple9_bg_clear_shader(rgba, format).unwrap();
            // Only the last store ends the life of the mask register.
            let stores = (0..8u8).filter(|&w| (0..96u8).any(|r| {
                let store = encode_tile_store(r, 1, usize::from(w) + 1 < words, w, 0).unwrap();
                program.bytes.windows(12).any(|b| b == store)
            })).count();
            assert_eq!(stores, words, "{format:?}");
            assert_eq!(crate::apple9::isa::validate_apple9_stage(&program.finish_with_prefetch_pad()), Ok(()));
        }
        // The RGBA8 clear keeps its hardware-verified single-word program.
        let rgba8 = build_apple9_bg_clear_shader(rgba, PixelFormat::B8G8R8A8Unorm).unwrap();
        assert_eq!(rgba8.bytes.len(), 6 + 6 + 8 + 8 + 12 + 6 + 4);

        // An RGBA16F pass launches its BG and EOT stages with 8-byte tile samples.
        let target = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 512, PixelFormat::R16G16B16A16Float).unwrap();
        let (low, exec) = (CONTEXT_BASE + 0x1000_0000, 1 << 40);
        let pass = build_apple9_clear_3d_pass_at(&target, rgba, low, exec, 4 << 20).unwrap();
        let narrow = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 256, PixelFormat::R8G8B8A8Unorm).unwrap();
        let base = build_apple9_clear_3d_pass_at(&narrow, rgba, low, exec, 4 << 20).unwrap();
        assert_ne!(pass.bytes, base.bytes);
    }

    #[test]
    fn apple9_payloads_build_with_valid_alignments_and_entry_arena() {
        let fb = LinearSurfaceTarget::new(0x20_0000_0000, 1920, 1080, 1920 * 4, PixelFormat::B8G8R8A8Unorm).unwrap();
        let exec = 1u64 << 40;
        let cdm = build_apple9_compute_fill_cdm(&fb, ComputeFillPattern::XyGradient, 0x50_0000, exec).unwrap();
        assert!(cdm.bytes.len() <= 0x4000);
        assert_eq!(u32::from_le_bytes(cdm.bytes[0..4].try_into().unwrap()), 0x340);
        assert_eq!(cdm.usc_va & 63, 0);
        assert_eq!(cdm.cdm_stream_va & 63, 0);
        assert_eq!(cdm.cdm_stream_size, 52);

        let cdm2 = build_apple9_compute_fill_cdm_at(&fb, ComputeFillPattern::XyGradient, 0x20_c000_0000, exec, 0x4000).unwrap();
        assert_eq!(cdm2.base_va, 0x20_c000_4000);
        assert!(cdm2.bytes.len() <= 0x4000);
        assert!(cdm2.usc_va >= exec + 0x4000 && cdm2.usc_va < exec + 0x8000);
        assert!(cdm2.shader_va >= exec + 0x4000 && cdm2.shader_va < exec + 0x8000);
        assert!(cdm2.cdm_stream_va >= 0x20_c000_4000 && cdm2.cdm_stream_va < 0x20_c000_8000);
        assert_eq!(u32::from_le_bytes(cdm2.bytes[0..4].try_into().unwrap()), APPLE9_ENTRY_BLOCK_SIZE as u32);

        let cmd_base = CONTEXT_BASE + 0x1000_0000;
        let clear = build_apple9_clear_3d_pass(&fb, [0.2, 0.4, 0.8, 1.0], cmd_base, exec).unwrap();
        assert_eq!(clear.bg.usc_offset() & 63, 0);
        assert_eq!(clear.eot.usc_offset() & 63, 0);
        assert!(clear.bg.usc_offset() >= 0x400);

        let tex = Texture2dDesc::new(
            0x20_8000_0000,
            64,
            64,
            PixelFormat::R8G8B8A8Unorm,
            TextureLayoutKind::Linear { stride_bytes: 64 * 4 },
            0x4000,
        )
        .unwrap();
        let quad = build_apple9_textured_quad_pass(&fb, &tex, &SamplerDesc::default(), [0.0, 0.0, 0.0, 1.0], cmd_base, exec).unwrap();
        assert_eq!(quad.ppp_state_va & 63, 0);
        assert_eq!(quad.vs_usc_va & 63, 0);
        assert_eq!(quad.fs_usc_va & 63, 0);
        assert_eq!(quad.vdm_stream_va & 15, 0);
        assert_eq!(quad.vdm_stream_size, 148);
        // Verify PPP record header & Group 2 (linear) varying count = 2 at byte 2 (<< 16).
        let ppp_off = (quad.ppp_state_va - cmd_base) as usize;
        assert_eq!(u32::from_le_bytes(quad.bytes[ppp_off..ppp_off + 4].try_into().unwrap()), 0x1004_0000);
        assert_eq!(u32::from_le_bytes(quad.bytes[ppp_off + 4..ppp_off + 8].try_into().unwrap()), 2 << 16);
        // Verify Apple9 RenderPass preserves raw 64B-aligned bg/eot offsets without `| 4`.
        let clear_pass = crate::payload::RenderPass::from_apple9_clear(&clear);
        assert!(clear_pass.apple9_raw_bg_eot);
        assert!(clear_pass.process_empty_tiles);
        let quad_pass = crate::payload::RenderPass::from_apple9_quad(&quad);
        assert!(quad_pass.apple9_raw_bg_eot);
        assert!(!quad_pass.process_empty_tiles);
    }
}
