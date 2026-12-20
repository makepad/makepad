// SPDX-License-Identifier: MIT OR Apache-2.0
//! Apple9 (`G16G`/`G17`) entry arena, executable launch stubs, `CDM`, `PBE`, `TEXTURE`, `SAMPLER`,
//! `CF` bindings, `PPP`, and `VDM` descriptor builders.
//!
//! Verified against MIT-licensed Mesa `src/gravity/lib/agx_apple9{,_launch,_geometry}.c`.
#![forbid(unsafe_code)]

use alloc::vec;
use alloc::vec::Vec;

use crate::apple9::isa::{
    encode_argument_word, encode_branch, encode_literal32, encode_pointer_load,
};
use crate::desc::{
    DescError, FilterMode, LinearSurfaceTarget, MipFilterMode, PixelFormat, PppCull, PppDepthBiasScissor,
    PppFragmentControl, PrimitiveTopology, SamplerDesc, Texture2dDesc, TextureLayoutKind, Winding,
};
use crate::wire::{put16, put32, put64};

/// Apple9 entry arena layout constants (`agx_apple9_layout.h`).
pub const APPLE9_ENTRY_HEADER_SIZE: usize = 0x340;
pub const APPLE9_ENTRY_BLOCK_SIZE: usize = 0xc0;
pub const APPLE9_ENTRY_CODE_OFFSET: usize = 0x80;
pub const APPLE9_ENTRY_MAX_OFFSET: u32 = (0x00ff_ffff - 0x2a) / 2;

/// Fixed launch stub sizes (`agx_apple9_launch.h`).
pub const APPLE9_GRAPHICS_LAUNCH_SIZE: usize = 256;
pub const APPLE9_COMPUTE_LAUNCH_SIZE: usize = 1024;
pub const APPLE9_GRAPHICS_ROOT_WORDS: usize = 12;
pub const APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE: usize = 1;
pub const APPLE9_COMPUTE_DIRECT_MAX_RESOURCES: usize = 18;
pub const APPLE9_COMPUTE_RESOURCE_RECORD_SIZE: usize = 0x100;
pub const APPLE9_COMPUTE_GEOMETRY_GROUPS_OFFSET: usize = 0xc0;

/// Descriptor table strides on Apple9 (`agx_apple9.h`).
pub const APPLE9_TEXTURE_TABLE_STRIDE: usize = 32;
pub const APPLE9_SAMPLER_TABLE_STRIDE: usize = 32;
pub const APPLE9_CF_BINDINGS_SIZE: usize = 0x2e0;
pub const APPLE9_PPP_RECORD_SIZE: usize = 0x100;

/// Apple9 CDM direct dispatch fixed control words (`agx_apple9.c`).
pub const APPLE9_CDM_CONFIG: u32 = 0x0088_0000;
pub const APPLE9_CDM_CONSTANT: u32 = 0x0100_0040;
pub const APPLE9_CDM_TAIL_BARRIER: u32 = 0x600f_ffff;

/// Launch stage kind (`enum agx_apple9_launch_stage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apple9LaunchStage {
    Vertex,
    Fragment,
    Compute,
}

/// Parameters for [`build_apple9_launch_stub`].
#[derive(Clone, Copy, Debug)]
pub struct Apple9LaunchParams<'a> {
    pub shader_base: u64,
    pub resource_table: u64,
    pub entry_offset: u32,
    pub publication_count: u16,
    pub frame_extent_a: u16,
    pub frame_extent_b: u16,
    pub tile_bytes: u8,
    pub samples: u8,
    pub threadgroup_memory_bytes: u32,
    pub resource_count: usize,
    pub root_words: &'a [u32],
}

fn fill_helper_table(image: &mut [u8], base: usize, slots: usize) {
    for index in 0..slots {
        let rec = &mut image[base + index * 0x10..base + (index + 1) * 0x10];
        rec.fill(0);
        rec[0] = 0x0f;
        rec[2] = 0x54;
        rec[3] = ((slots - index) * 0x10) as u8;
        rec[10] = 0x06;
        rec[12] = 0x06;
        rec[14] = 0x06;
    }
    const TERMINAL: [u8; 0x10] = [
        0xf7, 0x03, 0xaa, 0x00, 0x8f, 0x02, 0x54, 0x01,
        0x06, 0x00, 0x06, 0x00, 0x06, 0x00, 0x06, 0x00,
    ];
    image[base + slots * 0x10..base + (slots + 1) * 0x10].copy_from_slice(&TERMINAL);
    image[base + (slots + 1) * 0x10..base + (slots + 2) * 0x10].copy_from_slice(&TERMINAL);
}

/// Builds the mandatory `0x340`-byte Apple9 entry arena header placed at `USC_EXEC_BASE + 0`.
pub fn write_apple9_entry_arena_header(out: &mut [u8; APPLE9_ENTRY_HEADER_SIZE]) {
    out.fill(0);
    put32(out, 0, APPLE9_ENTRY_HEADER_SIZE as u32);
    for off in (0x40..APPLE9_ENTRY_HEADER_SIZE).step_by(2) {
        put16(out, off, 0x0006);
    }
    fill_helper_table(out, 0x100, 10);
    fill_helper_table(out, 0x200, 10);
}

/// Builds one `0xc0`-byte Apple9 shader entry block branching from `entry_va` to `body_va`.
pub fn write_apple9_entry_block(
    out: &mut [u8; APPLE9_ENTRY_BLOCK_SIZE],
    entry_va: u64,
    body_va: u64,
    compute: bool,
) -> Result<(), DescError> {
    if ((entry_va | body_va) & 1) != 0 {
        return Err(DescError::UnalignedAddress(entry_va | body_va));
    }
    let disp = (body_va as i128) - (entry_va as i128);
    if disp < -(i128::from(u32::MAX)) || disp > i128::from(u32::MAX) {
        return Err(DescError::AddressOutOfAperture(body_va));
    }
    out.fill(0);
    put32(out, 0, APPLE9_ENTRY_BLOCK_SIZE as u32);
    if compute {
        // 64-byte sentinel constant program at +0x40 (`0e 00 00 00` + 30x `06 00`).
        put32(out, 0x40, 0x0000_000e);
        for i in 0..30usize {
            put16(out, 0x44 + i * 2, 0x0006);
        }
    }
    let branch = encode_branch(true, disp as i64, 0).map_err(|_| DescError::AddressOutOfAperture(body_va))?;
    out[APPLE9_ENTRY_CODE_OFFSET..APPLE9_ENTRY_CODE_OFFSET + 10].copy_from_slice(&branch);
    put32(out, APPLE9_ENTRY_CODE_OFFSET + 10, 0x0000_000e);
    Ok(())
}

/// Builds an executable Apple9 launch stub (`256 B` graphics, `1024 B` compute).
pub fn build_apple9_launch_stub(
    stage: Apple9LaunchStage,
    params: &Apple9LaunchParams<'_>,
) -> Result<Vec<u8>, DescError> {
    let compute = stage == Apple9LaunchStage::Compute;
    let size = if compute { APPLE9_COMPUTE_LAUNCH_SIZE } else { APPLE9_GRAPHICS_LAUNCH_SIZE };
    if (params.shader_base & 1) != 0 {
        return Err(DescError::UnalignedAddress(params.shader_base));
    }
    if params.publication_count > 1022
        || (params.entry_offset & 1) != 0
        || params.entry_offset > APPLE9_ENTRY_MAX_OFFSET
    {
        return Err(DescError::FieldOverflow {
            field: "apple9.launch.entry",
            value: u64::from(params.entry_offset),
        });
    }
    if compute && (params.resource_count == 0 || params.resource_count > APPLE9_COMPUTE_DIRECT_MAX_RESOURCES) {
        return Err(DescError::FieldOverflow {
            field: "apple9.launch.resources",
            value: params.resource_count as u64,
        });
    }
    if stage == Apple9LaunchStage::Fragment
        && (params.tile_bytes > 128 || !matches!(params.samples, 1 | 2 | 4))
    {
        return Err(DescError::FieldOverflow {
            field: "apple9.launch.tile_bytes",
            value: u64::from(params.tile_bytes),
        });
    }
    if params.threadgroup_memory_bytes != 0
        && (!compute || params.threadgroup_memory_bytes < 128 || params.threadgroup_memory_bytes > 32768 || (params.threadgroup_memory_bytes & 63) != 0)
    {
        return Err(DescError::FieldOverflow {
            field: "apple9.launch.tgm",
            value: u64::from(params.threadgroup_memory_bytes),
        });
    }

    let mut out = vec![0u8; size];
    const ROOT_REG: u8 = 2;
    const PENDING_BASE: u8 = 18;
    let map_isa = |_| DescError::FieldOverflow { field: "apple9.launch.isa", value: 0 };

    out[0..8].copy_from_slice(&encode_literal32(ROOT_REG, params.resource_table as u32).map_err(map_isa)?);
    out[8..16].copy_from_slice(
        &encode_literal32(ROOT_REG + 1, (params.resource_table >> 32) as u32).map_err(map_isa)?,
    );
    let mut at = 16usize;
    let words = if compute {
        2 * (APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE + params.resource_count)
    } else {
        APPLE9_GRAPHICS_ROOT_WORDS
    };
    let roots = words / 2;

    if compute {
        if params.root_words.len() < words {
            return Err(DescError::FieldOverflow {
                field: "apple9.launch.root_words",
                value: params.root_words.len() as u64,
            });
        }
        for i in 0..words {
            let lit = encode_literal32(PENDING_BASE + i as u8, params.root_words[i]).map_err(map_isa)?;
            out[at..at + 8].copy_from_slice(&lit);
            at += 8;
        }
    } else {
        let mut i = ((roots - 1) & !1) as isize;
        while i >= 0 {
            let idx = i as usize;
            let count = if idx + 2 <= roots { 2u8 } else { 1u8 };
            let ld = encode_pointer_load(PENDING_BASE + (2 * idx) as u8, ROOT_REG, idx as u8, count).map_err(map_isa)?;
            out[at..at + 14].copy_from_slice(&ld);
            at += 14;
            i -= 2;
        }
    }

    // Allocation (8 B).
    out[at] = 0x77;
    out[at + 2] = 0x2a;
    out[at + 3] = 0x41;
    if compute && params.threadgroup_memory_bytes != 0 {
        put16(&mut out, at + 4, ((params.threadgroup_memory_bytes << 2) | 0x80) as u16);
        out[at + 6] = (params.threadgroup_memory_bytes >> 14) as u8;
    } else if stage == Apple9LaunchStage::Fragment {
        let units = (u16::from(params.tile_bytes) + 7) / 8;
        if params.samples == 4 {
            out[at + 2] = 0xaa;
            out[at + 3] = (2 * units) as u8;
            out[at + 4] = 0x43;
        } else {
            out[at + 3] = (if params.samples == 1 { 0x41 } else { 0x40 } + 2 * units) as u8;
            out[at + 4] = 0x4b;
        }
    }
    at += 8;

    // Target (10 B): 0x0177, 2 * entry_offset + 0x2a (24-bit LE), b7=2, b8=0x80.
    let entry = 2 * params.entry_offset + 0x2a;
    put16(&mut out, at, 0x0177);
    out[at + 2] = entry as u8;
    out[at + 3] = (entry >> 8) as u8;
    out[at + 4] = (entry >> 16) as u8;
    out[at + 7] = 0x02;
    out[at + 8] = 0x80;
    at += 10;

    // Frame (10 B): 0xf7, 0x00, 0x2a, ((publication_count + 1) / 2) << 7, extent_a, extent_b.
    out[at] = 0xf7;
    out[at + 2] = 0x2a;
    put16(&mut out, at + 3, ((params.publication_count + 1) / 2) << 7);
    put16(&mut out, at + 5, params.frame_extent_a);
    put16(&mut out, at + 7, params.frame_extent_b);
    at += 10;

    // Argument-word moves (4 B each): r(18 + i) -> cr(i).
    for i in 0..words {
        let mv = encode_argument_word(i as u8, PENDING_BASE + i as u8, i == 0 && !compute).map_err(map_isa)?;
        out[at..at + 4].copy_from_slice(&mv);
        at += 4;
    }

    // STOP (4 B: 0e 00 00 00).
    put16(&mut out, at, 0x000e);
    at += 4;
    if at > size {
        return Err(DescError::FieldOverflow { field: "apple9.launch.size", value: at as u64 });
    }
    Ok(out)
}

/// Validate the direct grid before allocating an executable slot.
pub fn apple9_compute_groups(global: [u32; 3], local: [u32; 3]) -> Result<[u32; 3], DescError> {
    let mut threads = 1u64;
    for d in 0..3 {
        if global[d] == 0 || local[d] == 0 || u64::from(local[d]) > 1024 / threads {
            return Err(DescError::FieldOverflow {
                field: "apple9.cdm.grid",
                value: u64::from(local[d]),
            });
        }
        threads *= u64::from(local[d]);
    }
    Ok(core::array::from_fn(|i| global[i].div_ceil(local[i])))
}

/// Direct Apple9 launches for one compute work item (§4.4.3).
#[derive(Default)]
pub struct AgxCdmEncoder {
    bytes: Vec<u8>,
}

impl AgxCdmEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a full barrier before a dispatch that consumes earlier results in
    /// this stream. The first launch already follows the work slot's trampoline.
    pub fn push(
        &mut self,
        launch_va: u64,
        global: [u32; 3],
        local: [u32; 3],
        depends_on_prior: bool,
    ) -> Result<(), DescError> {
        if (launch_va & 0x3f) != 0 {
            return Err(DescError::UnalignedAddress(launch_va));
        }
        const BASE: u64 = 1 << 40;
        if launch_va < BASE || launch_va > BASE + (1 << 32) - APPLE9_COMPUTE_LAUNCH_SIZE as u64 {
            return Err(DescError::AddressOutOfAperture(launch_va));
        }
        apple9_compute_groups(global, local)?;
        let barrier = depends_on_prior && !self.bytes.is_empty();
        let space = 40 + 4 * usize::from(barrier) + 8;
        if self.bytes.len() > u32::MAX as usize - space {
            return Err(DescError::Overflow);
        }
        self.bytes.reserve(space);
        if barrier {
            self.bytes.extend_from_slice(&APPLE9_CDM_TAIL_BARRIER.to_le_bytes());
        }
        let header = [
            APPLE9_CDM_CONFIG, APPLE9_CDM_CONSTANT,
            (launch_va >> 6) as u32, 0x4000_0000 | (launch_va >> 40) as u32,
        ];
        for word in header.into_iter().chain(global).chain(local) {
            self.bytes.extend_from_slice(&word.to_le_bytes());
        }
        Ok(())
    }

    /// End the nonempty batch with exactly one eight-byte Stream Terminate.
    pub fn finish(mut self) -> Result<Vec<u8>, DescError> {
        if self.bytes.is_empty() {
            return Err(DescError::InvalidGroupValue { field: "apple9.cdm.launches", value: 0 });
        }
        self.bytes.extend_from_slice(&0x4000_0000u64.to_le_bytes());
        Ok(self.bytes)
    }
}

/// Emits a complete Apple9 direct `CDM` stream (`Launch` + optional `Barrier` + `Stream Terminate`).
pub fn emit_apple9_cdm_direct_dispatch(
    launch_va: u64,
    global: [u32; 3],
    local: [u32; 3],
    barrier: bool,
) -> Result<Vec<u8>, DescError> {
    let mut stream = AgxCdmEncoder { bytes: Vec::with_capacity(52) };
    stream.push(launch_va, global, local, false)?;
    if barrier {
        stream.bytes.extend_from_slice(&APPLE9_CDM_TAIL_BARRIER.to_le_bytes());
    }
    stream.finish()
}

/// Packs a 32-byte Apple9 linear 2D `PBE` descriptor (`agx_apple9_pack_pbe`).
pub fn pack_apple9_pbe_linear(target: &LinearSurfaceTarget) -> Result<[u8; APPLE9_TEXTURE_TABLE_STRIDE], DescError> {
    let base = target.gpu_va();
    let stride = target.stride_bytes();
    let min_stride = target.width().saturating_mul(target.format().bytes_per_pixel());
    if (base & 15) != 0 || (base >> 48) != 0 {
        return Err(DescError::UnalignedAddress(base));
    }
    if stride < min_stride || (stride & 15) != 0 || stride > (1 << 20) {
        return Err(DescError::InvalidStride { stride, min_stride });
    }
    let channels = u32::from(target.format().channels() as u8);
    let tex_type = u32::from(target.format().texture_type() as u8);
    let swizzle = match target.format() {
        PixelFormat::R10G10B10A2Unorm | PixelFormat::X2R10G10B10Unorm => 0xe4u32,
        fmt => {
            let sw = fmt.pbe_swizzle();
            u32::from(sw[0] as u8)
                | (u32::from(sw[1] as u8) << 2)
                | (u32::from(sw[2] as u8) << 4)
                | (u32::from(sw[3] as u8) << 6)
        }
    };
    let w = target.width() - 1;
    let h = target.height() - 1;
    let h0 = 2u32 // AGX_TEXTURE_DIMENSION_2D
        | (channels << 6)
        | (tex_type << 13)
        | (swizzle << 16)
        | (w << 24);
    let h1 = (w >> 8) | (h << 6);
    let addr = (base >> 4) | (((u64::from(stride >> 4)) - 1) << 44);
    let mut desc = [0u8; APPLE9_TEXTURE_TABLE_STRIDE];
    put32(&mut desc, 0, h0);
    put32(&mut desc, 4, h1);
    put64(&mut desc, 8, addr);
    Ok(desc)
}

/// Packs a 32-byte Apple9 2D `TEXTURE` descriptor (`agx_apple9_pack_texture`).
pub fn pack_apple9_texture_2d(tex: &Texture2dDesc) -> Result<[u8; APPLE9_TEXTURE_TABLE_STRIDE], DescError> {
    tex.validate()?;
    let (layout_bits, linear_stride) = match tex.layout {
        TextureLayoutKind::Linear { stride_bytes } => (0u32, Some(stride_bytes)),
        TextureLayoutKind::Twiddled => (1u32, None),
        TextureLayoutKind::GpuTiled => (2u32, None),
        TextureLayoutKind::Interchange => return Err(DescError::InvalidLayoutCode(3)),
    };
    let channels = u32::from(tex.format.channels() as u8);
    let tex_type = u32::from(tex.format.texture_type() as u8);
    let swizzle = tex.swizzle;
    let w = tex.width - 1;
    let h = tex.height - 1;
    let w0 = 2u32 // AGX_TEXTURE_DIMENSION_2D
        | (layout_bits << 4)
        | (channels << 6)
        | (tex_type << 13)
        | (u32::from(swizzle[0] as u8) << 16)
        | (u32::from(swizzle[1] as u8) << 19)
        | (u32::from(swizzle[2] as u8) << 22)
        | (u32::from(swizzle[3] as u8) << 25)
        | ((w & 0x0f) << 28);
    let w1 = (w >> 4) | (h << 10);
    let mut addr = (tex.address >> 4) | (u64::from(tex.format.is_srgb()) << 44);
    if let Some(stride_b) = linear_stride {
        let stride_q = if stride_b >= 16 { (stride_b - 16) >> 4 } else { 0 };
        addr |= u64::from(stride_q) << 46;
    }
    let mut desc = [0u8; APPLE9_TEXTURE_TABLE_STRIDE];
    put32(&mut desc, 0, w0);
    put32(&mut desc, 4, w1);
    put64(&mut desc, 8, addr);
    Ok(desc)
}

fn pack_lod_4_6(lod: f32) -> u32 {
    let scaled = lod * 64.0;
    if scaled <= 0.0 {
        0
    } else if scaled >= 0x380 as f32 {
        0x380
    } else {
        scaled as u32
    }
}

/// Packs a 32-byte Apple9 `SAMPLER` descriptor (`agx_apple9_pack_sampler`).
pub fn pack_apple9_sampler(samp: &SamplerDesc) -> Result<[u8; APPLE9_SAMPLER_TABLE_STRIDE], DescError> {
    samp.validate()?;
    let max_lod = pack_lod_4_6(samp.lod_max);
    let min_lod = pack_lod_4_6(samp.lod_min).min(max_lod);
    let aniso = samp.max_anisotropy.trailing_zeros();
    let w0 = min_lod
        | (max_lod << 10)
        | (aniso << 20)
        | (u32::from(samp.mag_filter == FilterMode::Linear) << 23)
        | (u32::from(samp.min_filter == FilterMode::Linear) << 25)
        | (u32::from(match samp.mip_filter {
            MipFilterMode::None => 0u8,
            MipFilterMode::Nearest => 1,
            MipFilterMode::Linear => 2,
        }) << 27)
        | ((samp.wrap_s as u32) << 29);
    let w1 = (samp.wrap_t as u32)
        | ((samp.wrap_r as u32) << 3)
        | (1u32 << 7)
        | (7u32 << 8)
        | ((samp.border_color as u32) << 29)
        | (u32::from(samp.seamful_cube_maps) << 31);
    let mut desc = [0u8; APPLE9_SAMPLER_TABLE_STRIDE];
    put32(&mut desc, 0, w0);
    put32(&mut desc, 4, w1);
    Ok(desc)
}

/// Apple9 CF binding shade model (`agx_apple9.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Apple9ShadeModel {
    FlatVertex0 = 0,
    Linear = 3,
    Perspective = 7,
}

/// One user varying CF binding entry (`uv_slot >= 4`, `cf_slot >= 1`, `count` in `1..=4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Apple9CfEntry {
    /// Absolute vertex UVS output slot (`0..3` are clip position `xyzw`; user varyings start at `4`).
    pub uv_slot: u8,
    /// Destination fragment CF slot (`0` is `1/W`; user varyings start at `1`).
    pub cf_slot: u8,
    /// Consecutive scalar components (`1..=4`).
    pub count: u8,
    pub shade: Apple9ShadeModel,
}

/// Builds an Apple9 `CF` binding table for arbitrary mixed flat/linear/perspective varyings.
/// Always emits `CF0 = 1/W` (`0x0c`) as binding 0. `frag_coord_z` names the CF slot that receives
/// `FragCoord.z` (`0x12c | (dst << 16)`, last binding); z takes vertex slot 1, so the header and
/// user varying sources shift by one (§4.4.4). Returns `(table_bytes, cf_binding_count)`.
pub fn build_apple9_cf_bindings(
    entries: &[Apple9CfEntry],
    vs_output_words: u16,
    frag_coord_z: Option<u8>,
) -> Result<([u8; APPLE9_CF_BINDINGS_SIZE], u32), DescError> {
    if vs_output_words < 4 || vs_output_words > 256 {
        return Err(DescError::FieldOverflow {
            field: "apple9.cf.vs_output_words",
            value: u64::from(vs_output_words),
        });
    }
    let mut table = [0u8; APPLE9_CF_BINDINGS_SIZE];
    // Binding 0: CF0 = 1/W (linear, src=0, dst=0).
    put32(&mut table, 4, 0x0c);
    let reads_z = u32::from(frag_coord_z.is_some());
    let mut binding = 1u32;
    let mut max_cf = 1u32;
    let mut push = |word: u32| -> Result<(), DescError> {
        if 4 + 4 * (binding as usize + 1) > APPLE9_CF_BINDINGS_SIZE {
            return Err(DescError::FieldOverflow {
                field: "apple9.cf.count",
                value: u64::from(binding),
            });
        }
        put32(&mut table, 4 + binding as usize * 4, word);
        binding += 1;
        Ok(())
    };
    for &e in entries {
        if e.cf_slot == 0 {
            continue;
        }
        if !(1..=4).contains(&e.count) || e.uv_slot < 4 || u16::from(e.uv_slot) + u16::from(e.count) > vs_output_words
            || frag_coord_z.is_some_and(|z| (e.cf_slot..e.cf_slot.saturating_add(e.count)).contains(&z))
        {
            return Err(DescError::FieldOverflow {
                field: "apple9.cf.entry",
                value: u64::from(e.uv_slot),
            });
        }
        // Apple9 CF source indices exclude clip xyz (UVS 4 -> src 1), after z when it is read.
        let src = u32::from(e.uv_slot - 3) + reads_z;
        let dst = u32::from(e.cf_slot);
        push((u32::from(e.count) - 1) | (u32::from(e.shade as u8) << 2) | (src << 8) | (dst << 16))?;
        max_cf = max_cf.max(dst + u32::from(e.count));
    }
    if let Some(z) = frag_coord_z {
        if !(1..128).contains(&z) {
            return Err(DescError::FieldOverflow { field: "apple9.cf.frag_coord_z", value: u64::from(z) });
        }
        push(0x12c | (u32::from(z) << 16))?;
        max_cf = max_cf.max(u32::from(z) + 1);
    }
    let vs_slots = u32::from(vs_output_words - 3) + reads_z;
    put32(&mut table, 0, vs_slots | (max_cf << 8));
    Ok((table, binding))
}

/// Builds an Apple9 `CF` binding table for `varying_components` linear varyings (`0..=4`).
/// Returns `(table_bytes, cf_binding_count)`.
pub fn build_apple9_cf_bindings_linear(varying_components: u8) -> Result<([u8; APPLE9_CF_BINDINGS_SIZE], u32), DescError> {
    if varying_components > 4 {
        return Err(DescError::FieldOverflow {
            field: "apple9.cf.varying_components",
            value: u64::from(varying_components),
        });
    }
    if varying_components == 0 {
        return build_apple9_cf_bindings(&[], 4, None);
    }
    build_apple9_cf_bindings(
        &[Apple9CfEntry {
            uv_slot: 4,
            cf_slot: 1,
            count: varying_components,
            shade: Apple9ShadeModel::Linear,
        }],
        4 + u16::from(varying_components),
        None,
    )
}

/// Stencil update op; the value is the 3-bit field of the PPP stencil word.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Apple9StencilOp {
    #[default]
    Keep = 0,
    Zero = 1,
    Replace = 2,
    IncrementClamp = 3,
    DecrementClamp = 4,
    Invert = 5,
    IncrementWrap = 6,
    DecrementWrap = 7,
}

/// One face of the stencil test. `compare` is a `ZsFunc` value (`0` Never ..= `7` Always).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Apple9StencilFace {
    pub compare: u8,
    pub fail: Apple9StencilOp,
    pub depth_fail: Apple9StencilOp,
    pub pass: Apple9StencilOp,
    pub read_mask: u8,
    pub write_mask: u8,
    pub reference: u8,
}

impl Default for Apple9StencilFace {
    fn default() -> Self {
        Self {
            compare: 7,
            fail: Apple9StencilOp::Keep,
            depth_fail: Apple9StencilOp::Keep,
            pass: Apple9StencilOp::Keep,
            read_mask: 0xff,
            write_mask: 0xff,
            reference: 0,
        }
    }
}

impl Apple9StencilFace {
    /// `grp + 0x3c/+0x44` stencil word.
    pub const fn word(&self) -> u32 {
        (self.write_mask as u32)
            | ((self.read_mask as u32) << 8)
            | ((self.pass as u32) << 16)
            | ((self.depth_fail as u32) << 19)
            | ((self.fail as u32) << 22)
            | (((self.compare & 7) as u32) << 25)
    }
}

/// Depth, stencil and rasterizer state of one draw. The default is the 2D quad state:
/// depth always without write, no stencil, no cull, CCW front faces, depth clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Apple9RasterState {
    /// `ZsFunc` value (`0` Never ..= `7` Always).
    pub depth_compare: u8,
    pub depth_write: bool,
    /// `[front, back]`; `Some` enables the stencil test.
    pub stencil: Option<[Apple9StencilFace; 2]>,
    pub cull_front: bool,
    pub cull_back: bool,
    pub front_ccw: bool,
    pub depth_clip: bool,
    pub depth_clamp: bool,
    /// Entry of the pass depth-bias array (`RenderWork::dbias`); `Some` enables depth bias.
    pub depth_bias_index: Option<u16>,
    /// The fragment shader reads `FragCoord.z` (`grp + 0x20` bit `21`).
    pub frag_coord_z: bool,
}

impl Default for Apple9RasterState {
    fn default() -> Self {
        Self {
            depth_compare: 7,
            depth_write: false,
            stencil: None,
            cull_front: false,
            cull_back: false,
            front_ccw: true,
            depth_clip: true,
            depth_clamp: false,
            depth_bias_index: None,
            frag_coord_z: false,
        }
    }
}

/// Single-viewport Apple9 PPP draw state (`agx_apple9_build_ppp_static` + `prepare_draw_alloc`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Apple9PppDrawState {
    /// Legacy linear varying count when `smooth`/`flat`/`linear` counts are all zero.
    pub varying_components: u8,
    /// Perspective (smooth, group 0) varying component count.
    pub smooth_components: u8,
    /// Flat (group 1) varying component count.
    pub flat_components: u8,
    /// Noperspective (linear, group 2) varying component count.
    pub linear_components: u8,
    /// Optional explicit total scalar outputs exported by VS (`4 + user slots`, including gaps).
    /// When `0`, defaults to `4 + smooth + flat + linear`.
    pub scalar_outputs: u8,
    pub cf_table_offset: u32,
    pub cf_binding_count: u32,
    pub fragment_launch_offset: u32,
    pub tile_bytes: u8,
    pub width: u32,
    pub height: u32,
    /// Set `grp + 0x50` bit `29` (`ordered_tile_access`) when the fragment shader reads the
    /// tilebuffer (alpha blending / partial write) or uses `discard` (§4.4.4).
    pub ordered_tile_access: bool,
    /// Set punch-through + disable triangle merging (`0x4400_0000 | (1 << 29)`) when fragment
    /// shader executes `COVERAGE` discard.
    pub uses_discard: bool,
    /// Disable triangle merging (`1 << 26`) when fragment derivatives (`dFdx`/`dFdy`) or
    /// implicit-LOD sampling require helper quads to remain inside one primitive.
    pub disable_tri_merging: bool,
    /// Flip clip-space Y (`sy = -height / 2`) for OpenGL/Metal/Makepad NDC (`+Y` up).
    pub viewport_flip_y: bool,
    /// Optional explicit viewport rectangle `[x, y, w, h]` in pixels; defaults to `[0, 0, width, height]`.
    pub viewport_rect: Option<[f32; 4]>,
    /// Optional tile-granular scissor clip `[min_x, min_y, max_x, max_y]` in pixels.
    pub scissor_rect: Option<[u32; 4]>,
    /// Index into the pass's `scissor_array` (`0` for default full-screen scissor).
    pub scissor_index: u16,
    pub raster: Apple9RasterState,
}

/// Builds the 256-byte canonical single-viewport Apple9 `PPP` state record.
pub fn build_apple9_ppp_record(state: &Apple9PppDrawState) -> Result<[u8; APPLE9_PPP_RECORD_SIZE], DescError> {
    if (state.fragment_launch_offset & 0x3f) != 0 || state.width == 0 || state.height == 0 {
        return Err(DescError::FieldOverflow {
            field: "apple9.ppp.fragment_launch",
            value: u64::from(state.fragment_launch_offset),
        });
    }
    let r = &state.raster;
    let [front, back] = r.stencil.unwrap_or_default();
    if let Some(c) = [r.depth_compare, front.compare, back.compare].into_iter().find(|&c| c > 7) {
        return Err(DescError::FieldOverflow { field: "apple9.ppp.compare", value: u64::from(c) });
    }
    let (smooth, flat, linear) = if state.smooth_components == 0
        && state.flat_components == 0
        && state.linear_components == 0
    {
        (0u32, 0u32, u32::from(state.varying_components))
    } else {
        (
            u32::from(state.smooth_components),
            u32::from(state.flat_components),
            u32::from(state.linear_components),
        )
    };
    let total_varyings = smooth + flat + linear;
    let scalar_outputs = if state.scalar_outputs != 0 {
        u32::from(state.scalar_outputs)
    } else {
        4 + total_varyings
    };
    let mut ppp = [0u8; APPLE9_PPP_RECORD_SIZE];
    // Static PPP header (`agx_apple9_build_ppp_static`).
    put32(&mut ppp, 0, 0x1004_0000);
    // Group 0 = smooth (perspective), Group 1 = flat, Group 2 = linear (noperspective).
    put32(&mut ppp, 4, smooth | (flat << 8) | (linear << 16));

    // Direct bind group at +0x40 (`apple9_build_direct_bind_group`).
    const G16_STATIC: &[(usize, u32)] = &[
        (0x00, 0x0080_0000), (0x10, 0x0100_0000), (0x14, 0x0000_8c19),
        (0x1c, 0x0c0a_0000), (0x20, 0x0001_0000), (0x30, 0x0100_00b4),
        (0x34, 0x0004_0200), (0x38, 0x0720_0f00), (0x3c, 0x0e00_0000),
        (0x40, 0x0720_0f00), (0x44, 0x0e00_0000), (0x4c, 0x0200_0048),
        (0x50, 0x0000_0200), (0x54, 0x07e0_0000), (0x58, 0x07e0_0000),
        (0x5c, 0x0001_ffff), (0x60, 0x0041_0000), (0x68, 0x0000_0080),
        (0x6c, 0x0020_0000), (0x70, 0x0000_0480),
    ];
    let group = &mut ppp[0x40..0xc0];
    for &(off, val) in G16_STATIC {
        put32(group, off, val);
    }
    put32(group, 0x04, 0x100 | (state.cf_binding_count << 16));
    put32(group, 0x08, state.cf_table_offset);
    put32(group, 0x14, state.fragment_launch_offset / 0x40);
    put32(group, 0x18, (scalar_outputs.saturating_sub(4) / 8).max(1));
    put32(group, 0x2c, scalar_outputs);
    put32(group, 0x20, 0x0001_0000 | (u32::from(r.frag_coord_z) << 21));

    // Fragment control: bit 17 depth bias, 18 stencil test, 19 two-sided stencil.
    let depth_control = PppFragmentControl {
        depth_bias_enable: r.depth_bias_index.is_some(),
        stencil_test_enable: r.stencil.is_some(),
        two_sided_stencil: front != back,
        ..PppFragmentControl::default()
    };
    put32(group, 0x34, depth_control.word());
    // Face: stencil reference [7:0], disable depth write bit 21, depth func [26:24].
    let depth_face = |f: &Apple9StencilFace| {
        u32::from(f.reference) | (u32::from(!r.depth_write) << 21) | (u32::from(r.depth_compare) << 24)
    };
    put32(group, 0x38, depth_face(&front));
    put32(group, 0x3c, front.word());
    put32(group, 0x40, depth_face(&back));
    put32(group, 0x44, back.word());
    let mut g50 = 0x0000_0200u32;
    if state.ordered_tile_access || state.uses_discard {
        g50 |= 1u32 << 29;
    }
    if state.uses_discard {
        g50 |= 0x4400_0000;
    }
    if state.disable_tri_merging {
        g50 |= 1u32 << 26;
    }
    put32(group, 0x50, g50);
    // face2 (+0x54/+0x58): no depth write -> (3 << 22), object_type = triangle (0).
    let face2 = (0x07e0_0000u32 & 0x0f33_ffff) | if r.depth_write { 0 } else { 3u32 << 22 };
    put32(group, 0x54, face2);
    put32(group, 0x58, face2);
    put32(group, 0x5c, if state.tile_bytes != 0 { 0x1_ffff } else { 0 });
    // Cull [1:0], provoking vertex 0 -> ((0 + 1) << 7), clip/clamp [11:10], CCW bit 16.
    let raster_control = PppCull {
        cull_front: r.cull_front,
        cull_back: r.cull_back,
        depth_clip: r.depth_clip,
        depth_clamp: r.depth_clamp,
        front_face: if r.front_ccw { Winding::Ccw } else { Winding::Cw },
        ..PppCull::default()
    };
    put32(group, 0x70, raster_control.word()?);

    // Single-viewport block at +0xc0.
    let vp = &mut ppp[0xc0..0xf0];
    put32(vp, 0x00, 0xc00);
    let (lo_x, hi_x, lo_y, hi_y) = match state.scissor_rect {
        Some([x0, y0, x1, y1]) => (
            x0 / 32,
            x1.max(1).div_ceil(32) - 1,
            y0 / 32,
            y1.max(1).div_ceil(32) - 1,
        ),
        None => (0, state.width.div_ceil(32) - 1, 0, state.height.div_ceil(32) - 1),
    };
    put32(vp, 0x04, 0x8000_0000 | (lo_x << 16) | hi_x);
    put32(vp, 0x08, (lo_y << 16) | hi_y);
    put32(vp, 0x0c, 0);
    let [vx, vy, vw, vh] = state
        .viewport_rect
        .unwrap_or([0.0, 0.0, state.width as f32, state.height as f32]);
    let half_w = vw * 0.5;
    let half_h = vh * 0.5;
    let sy = if state.viewport_flip_y { -half_h } else { half_h };
    let transforms: [f32; 6] = [vx + half_w, half_w, vy + half_h, sy, 0.0, 1.0];
    for (i, &f) in transforms.iter().enumerate() {
        put32(vp, 0x10 + i * 4, f.to_bits());
    }

    // Depth-bias / scissor index record at +0xf0.
    put32(&mut ppp, 0xf0, 0x100);
    let selector = PppDepthBiasScissor {
        scissor_index: state.scissor_index,
        depth_bias_index: r.depth_bias_index.unwrap_or(0),
    };
    put32(&mut ppp, 0xf4, selector.word());
    Ok(ppp)
}

/// Parameters for [`push_apple9_vdm_direct_draw`] and [`emit_apple9_vdm_direct_draw`].
#[derive(Clone, Copy, Debug)]
pub struct Apple9VdmDrawState {
    /// Byte offset of the 256-byte PPP record relative to `CONTEXT_BASE` (`0x10_0000_0000`).
    pub ppp_context_offset: u32,
    /// Byte offset of the vertex launch stub relative to `USC_EXEC_BASE` (`1 << 40`).
    pub vertex_launch_offset: u32,
    /// Scalar outputs exported by the vertex shader (`4 + varying_components`).
    pub scalar_outputs: u8,
    pub primitive: PrimitiveTopology,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub vertex_start: u32,
}

/// Parameters for [`push_apple9_vdm_indexed_draw`].
#[derive(Clone, Copy, Debug)]
pub struct Apple9VdmIndexedDrawState {
    /// Byte offset of the 256-byte PPP record relative to `CONTEXT_BASE` (`0x10_0000_0000`).
    pub ppp_context_offset: u32,
    /// Byte offset of the vertex launch stub relative to `USC_EXEC_BASE` (`1 << 40`).
    pub vertex_launch_offset: u32,
    /// Scalar outputs exported by the vertex shader (`4 + varying_components`).
    pub scalar_outputs: u8,
    pub primitive: PrimitiveTopology,
    /// Index buffer VA inside the 4 GiB USC aperture (`[1 << 40, (1 << 40) + (1 << 32))`).
    pub index_buffer_va: u64,
    /// Index element size in bytes (`1`, `2`, or `4`).
    pub index_size: u8,
    /// Accessible byte extent starting at `index_buffer_va`.
    pub index_extent: u32,
    pub index_count: u32,
    pub instance_count: u32,
    pub base_vertex: i32,
    pub primitive_restart: bool,
    pub restart_index: u32,
}

fn push_apple9_vdm_draw_state(
    words: &mut Vec<u32>,
    ppp_context_offset: u32,
    vertex_launch_offset: u32,
    scalar_outputs: u8,
) -> Result<(), DescError> {
    if ppp_context_offset == 0 || (ppp_context_offset & 0x3f) != 0 || (vertex_launch_offset & 0x3f) != 0 {
        return Err(DescError::FieldOverflow {
            field: "apple9.vdm.state",
            value: u64::from(ppp_context_offset),
        });
    }
    let s = u32::from(scalar_outputs);
    words.extend_from_slice(&[
        0x4000_002e, // direct vertex state, Apple9 envelope
        0x0000_0000,
        0x0100_0000, // pipeline_word
        vertex_launch_offset / 0x40,
        s | (s << 8),
        0x0000_0000, // provoking vertex 0
        0x0000_0000, // VDM padding
        0x0000_0500, // first PPP state update header
    ]);
    const DIRECT_PPP: &[(u32, u32)] = &[
        (0x00, 0x700), (0x40, 0x500), (0x5c, 0x700), (0x70, 0x500),
        (0x8c, 0xa00), (0xc0, 0x300), (0xa0, 0x200), (0xac, 0x200),
    ];
    for &(rel, ctrl) in DIRECT_PPP {
        words.push(ppp_context_offset + rel);
        words.push(ctrl);
    }
    words.push(ppp_context_offset + 0xf0);
    Ok(())
}

/// Appends one Apple9 direct-draw state + draw command (without `Stream Terminate`) to `words`.
/// Call [`push_apple9_vdm_terminate`] once after all draws in a multi-draw VDM stream (§4.4.4).
pub fn push_apple9_vdm_direct_draw(words: &mut Vec<u32>, draw: &Apple9VdmDrawState) -> Result<(), DescError> {
    if draw.vertex_count == 0 || draw.instance_count == 0 {
        return Err(DescError::FieldOverflow {
            field: "apple9.vdm.draw",
            value: u64::from(draw.vertex_count),
        });
    }
    push_apple9_vdm_draw_state(
        words,
        draw.ppp_context_offset,
        draw.vertex_launch_offset,
        draw.scalar_outputs,
    )?;
    let prim_code = u32::from(draw.primitive as u8);
    words.extend_from_slice(&[
        0x61c4_0000 | (prim_code << 8),
        draw.vertex_count,
        draw.instance_count,
        draw.vertex_start,
    ]);
    Ok(())
}

/// Appends one Apple9 indexed direct-draw state + draw command (without `Stream Terminate`) to
/// `words` (`agx_apple9_emit_direct_draw`, §4.4.4).
pub fn push_apple9_vdm_indexed_draw(
    words: &mut Vec<u32>,
    draw: &Apple9VdmIndexedDrawState,
) -> Result<(), DescError> {
    let usc_base = 1u64 << 40;
    let index_shift = match draw.index_size {
        1 => 0u32,
        2 => 1u32,
        4 => 2u32,
        other => {
            return Err(DescError::FieldOverflow {
                field: "apple9.vdm.index_size",
                value: u64::from(other),
            });
        }
    };
    if draw.index_count == 0
        || draw.instance_count == 0
        || draw.index_extent == 0
        || draw.index_buffer_va < usc_base
        || draw.index_buffer_va >= usc_base + (1u64 << 32)
    {
        return Err(DescError::FieldOverflow {
            field: "apple9.vdm.indexed",
            value: draw.index_buffer_va,
        });
    }
    push_apple9_vdm_draw_state(
        words,
        draw.ppp_context_offset,
        draw.vertex_launch_offset,
        draw.scalar_outputs,
    )?;
    let prim_code = u32::from(draw.primitive as u8);
    let ib_lo = draw.index_buffer_va as u32;
    let range_dwords = draw
        .index_extent
        .saturating_add(ib_lo & 3)
        .div_ceil(4)
        .saturating_sub(1);
    words.extend_from_slice(&[
        0x4000_0001, // publish restart comparand
        draw.restart_index,
        0x61f0_0000
            | (index_shift << 17)
            | (prim_code << 8)
            | if draw.primitive_restart { 1u32 << 16 } else { 0 },
        ib_lo,
        draw.index_count,
        draw.instance_count,
        draw.base_vertex as u32,
        range_dwords,
        1, // indexed tail word
    ]);
    Ok(())
}

/// Appends the 32-byte Apple9 `VDM Stream Terminate` (`0xc000_0000` + 7 zero words).
pub fn push_apple9_vdm_terminate(words: &mut Vec<u32>) {
    words.extend_from_slice(&[0xc000_0000, 0, 0, 0, 0, 0, 0, 0]);
}

/// Emits a complete, 32-byte-terminated Apple9 direct-draw `VDM` stream (`agx_apple9_emit_direct_draw`).
pub fn emit_apple9_vdm_direct_draw(draw: &Apple9VdmDrawState) -> Result<Vec<u8>, DescError> {
    let mut words = Vec::with_capacity(38);
    push_apple9_vdm_direct_draw(&mut words, draw)?;
    push_apple9_vdm_terminate(&mut words);
    Ok(words.into_iter().flat_map(u32::to_le_bytes).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_launch_and_cdm_match_mit_tests() {
        let roots = [0x0102_0304u32, 0x0204_0608, 0x0306_090c, 0x0408_0c10];
        let stub = build_apple9_launch_stub(
            Apple9LaunchStage::Compute,
            &Apple9LaunchParams {
                shader_base: 1 << 40,
                resource_table: (1 << 40) + 0x1000,
                entry_offset: 0x3c0,
                publication_count: 0,
                frame_extent_a: 0,
                frame_extent_b: 0,
                tile_bytes: 0,
                samples: 0,
                threadgroup_memory_bytes: 0,
                resource_count: 1,
                root_words: &roots,
            },
        )
        .unwrap();
        assert_eq!(stub.len(), APPLE9_COMPUTE_LAUNCH_SIZE);
        // Verify root literals at +16..+48
        for (i, &w) in roots.iter().enumerate() {
            assert_eq!(&stub[16 + 8 * i..24 + 8 * i], &encode_literal32(18 + i as u8, w).unwrap());
        }
        // Call target at 16 + 32 + 8 = 56: 0x0177, 2*0x3c0 + 0x2a = 0x7aa, b7=2, b8=0x80.
        assert_eq!(&stub[56..66], &[0x77, 0x01, 0xaa, 0x07, 0x00, 0x00, 0x00, 0x02, 0x80, 0x00]);
        // CDM direct dispatch at (1 << 40) + 0x1000
        let cdm = emit_apple9_cdm_direct_dispatch((1 << 40) + 0x1000, [64, 64, 1], [16, 16, 1], true).unwrap();
        assert_eq!(cdm.len(), 52);
        let w = |i: usize| u32::from_le_bytes(cdm[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(w(0), 0x0088_0000);
        assert_eq!(w(1), 0x0100_0040);
        assert_eq!(w(2), 0x1000 >> 6);
        assert_eq!(w(3), 0x4000_0001);
        assert_eq!([w(4), w(5), w(6)], [64, 64, 1]);
        assert_eq!([w(7), w(8), w(9)], [16, 16, 1]);
        assert_eq!(w(10), 0x600f_ffff);
        assert_eq!(w(11), 0x4000_0000);
        assert_eq!(w(12), 0);
    }

    #[test]
    fn cdm_batch_orders_dependent_launches_and_terminates_once() {
        let mut stream = AgxCdmEncoder::new();
        for i in 0..16u32 {
            let launch = (1 << 40) + 0x4000 + u64::from(i) * 1024;
            stream.push(launch, [64, 64, i + 1], [16, 16, 1], i != 5).unwrap();
        }
        let bytes = stream.finish().unwrap();
        assert_eq!(bytes.len(), 16 * 40 + 14 * 4 + 8);
        let mut words = bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap()));
        for i in 0..16u32 {
            if i != 0 && i != 5 {
                assert_eq!(words.next(), Some(0x600f_ffff));
            }
            for word in [
                0x0088_0000, 0x0100_0040, 0x100 + i * 16, 0x4000_0001,
                64, 64, i + 1, 16, 16, 1,
            ] {
                assert_eq!(words.next(), Some(word));
            }
        }
        assert_eq!(words.next(), Some(0x4000_0000));
        assert_eq!(words.next(), Some(0));
        assert_eq!(words.next(), None);
    }

    #[test]
    fn cdm_rejected_launch_leaves_no_barrier_or_partial_record() {
        assert!(AgxCdmEncoder::new().finish().is_err());
        let mut stream = AgxCdmEncoder::new();
        let va = (1 << 40) + 0x4000;
        let grid = [32, 32, 1];
        stream.push(va, grid, grid, false).unwrap();
        assert_eq!(stream.push(va + 1, grid, grid, true), Err(DescError::UnalignedAddress(va + 1)));
        let outside = va + (1 << 32);
        assert_eq!(stream.push(outside, grid, grid, true), Err(DescError::AddressOutOfAperture(outside)));
        assert!(stream.push(va, [0, 32, 1], grid, true).is_err());
        assert!(stream.push(va, grid, [32, 32, 2], true).is_err());
        assert_eq!(stream.finish().unwrap(), emit_apple9_cdm_direct_dispatch(va, grid, grid, false).unwrap());
    }

    #[test]
    fn apple9_pbe_linear_encodes_stride_at_bit_44() {
        let target = LinearSurfaceTarget::new(0x20_0000_0000, 1920, 1080, 1920 * 4, PixelFormat::B8G8R8A8Unorm).unwrap();
        let pbe = pack_apple9_pbe_linear(&target).unwrap();
        let addr_word = u64::from_le_bytes(pbe[8..16].try_into().unwrap());
        assert_eq!(addr_word & ((1 << 44) - 1), 0x20_0000_0000 >> 4);
        assert_eq!((addr_word >> 44) & 0xffff, ((1920 * 4) >> 4) - 1);
    }

    #[test]
    fn general_cf_ppp_discard_and_indexed_vdm_match_mit_spec() {
        let (cf, count) = build_apple9_cf_bindings(
            &[
                Apple9CfEntry { uv_slot: 4, cf_slot: 1, count: 2, shade: Apple9ShadeModel::Perspective },
                Apple9CfEntry { uv_slot: 6, cf_slot: 3, count: 4, shade: Apple9ShadeModel::FlatVertex0 },
            ],
            10,
            None,
        )
        .unwrap();
        assert_eq!(count, 3);
        let r32 = |buf: &[u8], off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        assert_eq!(r32(&cf, 0), 7 | (7 << 8));
        assert_eq!(r32(&cf, 4), 0x0c);
        assert_eq!(r32(&cf, 8), 1 | (7 << 2) | (1 << 8) | (1 << 16));
        assert_eq!(r32(&cf, 12), 3 | (0 << 2) | (3 << 8) | (3 << 16));

        let ppp = build_apple9_ppp_record(&Apple9PppDrawState {
            smooth_components: 2,
            flat_components: 4,
            linear_components: 0,
            cf_table_offset: 0x400,
            cf_binding_count: count,
            fragment_launch_offset: 0x800,
            tile_bytes: 4,
            width: 1920,
            height: 1080,
            ordered_tile_access: true,
            uses_discard: true,
            disable_tri_merging: true,
            viewport_flip_y: true,
            scissor_rect: Some([32, 64, 160, 192]),
            scissor_index: 2,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(r32(&ppp, 4), 2 | (4 << 8));
        assert_eq!(r32(&ppp, 0x40 + 0x50), 0x0000_0200 | (1 << 29) | 0x4400_0000);
        assert_eq!(r32(&ppp, 0xc0 + 0x04), 0x8000_0000 | (1 << 16) | 4);
        assert_eq!(r32(&ppp, 0xc0 + 0x08), (2 << 16) | 5);
        assert_eq!(f32::from_bits(r32(&ppp, 0xc0 + 0x1c)), -540.0);
        assert_eq!(r32(&ppp, 0xf4), 2);

        let mut words = Vec::new();
        push_apple9_vdm_indexed_draw(
            &mut words,
            &Apple9VdmIndexedDrawState {
                ppp_context_offset: 0x1000,
                vertex_launch_offset: 0x400,
                scalar_outputs: 10,
                primitive: PrimitiveTopology::TriangleList,
                index_buffer_va: (1u64 << 40) + 0x2000,
                index_size: 2,
                index_extent: 12,
                index_count: 6,
                instance_count: 2,
                base_vertex: 0,
                primitive_restart: false,
                restart_index: 0xffff,
            },
        )
        .unwrap();
        push_apple9_vdm_terminate(&mut words);
        assert_eq!(words[25], 0x4000_0001);
        assert_eq!(words[26], 0xffff);
        assert_eq!(words[27], 0x61f0_0000 | (1 << 17) | ((PrimitiveTopology::TriangleList as u32) << 8));
        assert_eq!(words[28], 0x2000);
        assert_eq!(words[29], 6);
        assert_eq!(words[30], 2);
        assert_eq!(words[32], 2); // ceil(12/4) - 1 = 2
        assert_eq!(words[33], 1);
        assert_eq!(words[34], 0xc000_0000);
    }

    fn r32(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
    }

    fn ppp(raster: Apple9RasterState) -> Result<[u8; APPLE9_PPP_RECORD_SIZE], DescError> {
        build_apple9_ppp_record(&Apple9PppDrawState {
            fragment_launch_offset: 0x800,
            tile_bytes: 4,
            width: 256,
            height: 128,
            scissor_index: 2,
            raster,
            ..Default::default()
        })
    }

    #[test]
    fn ppp_default_raster_is_the_quad_state() {
        let g = |off: usize| r32(&ppp(Apple9RasterState::default()).unwrap(), 0x40 + off);
        assert_eq!(g(0x20), 0x0001_0000);
        assert_eq!(g(0x34), 0x200 | (1 << 16));
        for off in [0x38, 0x40] {
            assert_eq!(g(off), (7 << 24) | (1 << 21));
        }
        for off in [0x3c, 0x44] {
            assert_eq!(g(off), 0x0000_ffff | (7 << 25));
        }
        for off in [0x54, 0x58] {
            assert_eq!(g(off), 0x07e0_0000);
        }
        assert_eq!(g(0x70), (1 << 7) | (1 << 10) | (1 << 16));
        assert_eq!(r32(&ppp(Apple9RasterState::default()).unwrap(), 0xf4), 2);
    }

    #[test]
    fn ppp_raster_encodes_depth_stencil_cull_bias_and_frag_coord_z() {
        let front = Apple9StencilFace {
            compare: 2,
            fail: Apple9StencilOp::Zero,
            depth_fail: Apple9StencilOp::Replace,
            pass: Apple9StencilOp::IncrementWrap,
            read_mask: 0x0f,
            write_mask: 0xf0,
            reference: 0x55,
        };
        let back = Apple9StencilFace {
            compare: 5,
            fail: Apple9StencilOp::Invert,
            depth_fail: Apple9StencilOp::DecrementClamp,
            pass: Apple9StencilOp::DecrementWrap,
            read_mask: 0x33,
            write_mask: 0x44,
            reference: 0x66,
        };
        let raster = Apple9RasterState {
            depth_compare: 1,
            depth_write: true,
            stencil: Some([front, back]),
            cull_front: false,
            cull_back: true,
            front_ccw: false,
            depth_clip: false,
            depth_clamp: true,
            depth_bias_index: Some(3),
            frag_coord_z: true,
        };
        let rec = ppp(raster).unwrap();
        let g = |off: usize| r32(&rec, 0x40 + off);
        assert_eq!(g(0x20), 0x0001_0000 | (1 << 21));
        assert_eq!(g(0x34), 0x200 | (1 << 16) | (1 << 17) | (1 << 18) | (1 << 19));
        assert_eq!(g(0x38), 0x55 | (1 << 24));
        assert_eq!(g(0x40), 0x66 | (1 << 24));
        assert_eq!(g(0x3c), 0xf0 | (0x0f << 8) | (6 << 16) | (2 << 19) | (1 << 22) | (2 << 25));
        assert_eq!(g(0x44), 0x44 | (0x33 << 8) | (7 << 16) | (4 << 19) | (5 << 22) | (5 << 25));
        assert_eq!(g(0x54), 0x0720_0000);
        assert_eq!(g(0x58), 0x0720_0000);
        assert_eq!(g(0x70), 2 | (1 << 7) | (1 << 11));
        assert_eq!(r32(&rec, 0xf4), 2 | (3 << 16));

        // Matching faces stay one-sided.
        let one_sided = ppp(Apple9RasterState { stencil: Some([front; 2]), ..Apple9RasterState::default() }).unwrap();
        assert_eq!(r32(&one_sided, 0x40 + 0x34), 0x200 | (1 << 16) | (1 << 18));
        assert_eq!(r32(&one_sided, 0x40 + 0x38), 0x55 | (1 << 21) | (7 << 24));
        let cull_front = ppp(Apple9RasterState { cull_front: true, ..Apple9RasterState::default() }).unwrap();
        assert_eq!(r32(&cull_front, 0x40 + 0x70), 1 | (1 << 7) | (1 << 10) | (1 << 16));

        let bad = Apple9StencilFace { compare: 8, ..front };
        assert!(ppp(Apple9RasterState { depth_compare: 8, ..raster }).is_err());
        assert!(ppp(Apple9RasterState { stencil: Some([front, bad]), ..raster }).is_err());
    }

    #[test]
    fn cf_frag_coord_z_binding_shifts_user_sources_and_header() {
        let entries =
            [Apple9CfEntry { uv_slot: 4, cf_slot: 1, count: 2, shade: Apple9ShadeModel::Perspective }];
        let (cf, count) = build_apple9_cf_bindings(&entries, 6, Some(3)).unwrap();
        assert_eq!(count, 3);
        assert_eq!(r32(&cf, 0), (6 - 3 + 1) | (4 << 8));
        assert_eq!(r32(&cf, 4), 0x0c);
        assert_eq!(r32(&cf, 8), 1 | (7 << 2) | (2 << 8) | (1 << 16));
        assert_eq!(r32(&cf, 12), 0x12c | (3 << 16));
        assert_eq!(r32(&cf, 16), 0);

        let (cf, count) = build_apple9_cf_bindings(&[], 4, Some(1)).unwrap();
        assert_eq!(count, 2);
        assert_eq!(r32(&cf, 0), 2 | (2 << 8));
        assert_eq!(r32(&cf, 8), 0x12c | (1 << 16));
        for z in [0, 1, 2, 128] {
            assert!(build_apple9_cf_bindings(&entries, 6, Some(z)).is_err(), "z slot {z}");
        }
    }

    #[test]
    fn rgba16f_pbe_and_texture_descriptors_use_float_channels() {
        let fp16 = PixelFormat::R16G16B16A16Float;
        let target = LinearSurfaceTarget::new(0x20_0000_0000, 64, 32, 64 * 8, fp16).unwrap();
        let pbe = r32(&pack_apple9_pbe_linear(&target).unwrap(), 0);
        let channels = u32::from(crate::desc::ChannelsFormat::R16G16B16A16 as u8);
        assert_eq!(pbe & 0xffff, 2 | (channels << 6) | (4 << 13));
        assert_eq!((pbe >> 16) & 0xff, 0xe4);
        let layout = TextureLayoutKind::Linear { stride_bytes: 64 * 8 };
        let tex = Texture2dDesc::new(0x6000_0000, 64, 32, fp16, layout, 64 * 8 * 32).unwrap();
        let w0 = r32(&pack_apple9_texture_2d(&tex).unwrap(), 0);
        assert_eq!(w0 & 0xffff, 2 | (channels << 6) | (4 << 13));
        assert_eq!((w0 >> 16) & 0xfff, 0o3210);
    }
}
