// SPDX-License-Identifier: MIT OR Apache-2.0
//! Encode one Apple9 (`G16G`) tile pass. Absolute descriptor pointers use the
//! low alias (`COMMANDS`), while shader entry blocks, launch stubs, CF tables,
//! and index buffers address the executable alias (`EXEC = 1 << 40`).
#![forbid(unsafe_code)]

use apple_agx::apple9::*;
use apple_agx::payload::{CONTEXT_BASE, RenderPass, ZlsBuffer};
use apple_agx::*;
use makepad_hal::{
    buffers::{self, CmdView},
    exec,
    ledger::Kind,
    session::{LentRef, Session},
    types::*,
};
use makepad_os_agx_isa::{
    binary::{block, Interpolation},
    AgxDrawBinary, Blend, ColorTarget, TileFormat,
};
use makepad_shader::shader_output::{SamplerAddress, SamplerCoord, SamplerFilter};
use std::collections::HashMap;

use super::{
    device::{Chunk, CommandSpace, COMMANDS, EXEC},
    error, Pipeline, Resources,
};

#[path = "pass_guest.rs"]
mod guest;
pub(super) use guest::{IndexSource, record_guest};
#[cfg(test)]
pub(super) use guest::draw_bridge;

/// Recorded bytes for one command chunk.
pub(super) struct Segment {
    pub chunk: Chunk,
    pub bytes: Vec<u8>,
}

pub(super) struct RecordedPass {
    pub trace: Option<Box<super::profile::PassTrace>>,
    pub segments: Vec<Segment>,
    /// Allocation bases the pass samples or fetches, and the ones it renders into.
    pub reads: Vec<u64>,
    pub writes: Vec<u64>,
    pub render: RenderPass,
    pub depth: Option<ZlsBuffer>,
    pub stencil: Option<ZlsBuffer>,
    pub depth_clear: u32,
    pub stencil_clear: u8,
    pub dbias: u64,
    pub samplers: u64,
    pub sampler_count: u32,
    pub window: bool,
    /// Tilebuffer bytes the render scratch reserves per sample.
    pub sample_bytes: u32,
    /// The PBE descriptor: segment and byte offset, patched with the acquired scanout.
    pbe: (usize, usize),
}

impl RecordedPass {
    pub fn command_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.bytes.len() as u64).sum()
    }

    pub fn take_chunks(&mut self) -> Vec<Chunk> {
        self.segments.drain(..).map(|s| s.chunk).collect()
    }

    pub fn set_target(&mut self, target: &LinearSurfaceTarget) -> Result<(), String> {
        let pbe = pack_apple9_pbe_linear(target).map_err(error)?;
        let (seg, at) = self.pbe;
        self.segments
            .get_mut(seg)
            .and_then(|s| s.bytes.get_mut(at..at + pbe.len()))
            .ok_or("Apple9 PBE offset out of bounds")?
            .copy_from_slice(&pbe);
        Ok(())
    }
}

/// Packs one pass into command chunks. Entry blocks go to chunks in the 23-bit entry
/// window, everything else to bulk chunks. Every chunk keeps the Apple9 prefetch window
/// mapped past its last byte.
struct Arena<'a> {
    space: &'a mut dyn CommandSpace,
    segments: Vec<Segment>,
    entry: Option<usize>,
    bulk: Option<usize>,
}

impl Arena<'_> {
    fn push_aligned(&mut self, entry: bool, align: usize, bytes: &[u8]) -> Result<usize, String> {
        let pad = apple_agx::apple9::isa::APPLE9_PREFETCH_PAD_BYTES;
        if let Some(seg) = (if entry { self.entry } else { self.bulk }).map(|i| &mut self.segments[i]) {
            let at = seg.bytes.len().next_multiple_of(align);
            if (at + bytes.len() + pad) as u64 <= seg.chunk.bytes {
                seg.bytes.resize(at, 0);
                seg.bytes.extend_from_slice(bytes);
                return usize::try_from(seg.chunk.off + at as u64).map_err(error);
            }
        }
        let chunk = self.space.chunk(entry, (bytes.len() + pad) as u64)?;
        self.segments.push(Segment { chunk, bytes: bytes.to_vec() });
        let i = Some(self.segments.len() - 1);
        if entry { self.entry = i } else { self.bulk = i }
        usize::try_from(chunk.off).map_err(error)
    }

    fn bulk(&mut self, align: usize, bytes: &[u8]) -> Result<usize, String> {
        self.push_aligned(false, align, bytes)
    }

    fn words(&mut self, align: usize, words: &[u32]) -> Result<usize, String> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.bulk(align, &bytes)
    }

    fn low_va(off: usize) -> u64 {
        COMMANDS + off as u64
    }

    fn exec_va(off: usize) -> u64 {
        EXEC + off as u64
    }

    fn ctx_off(off: usize) -> u32 {
        (COMMANDS + off as u64 - CONTEXT_BASE) as u32
    }

    fn rollback(self) -> Result<(), String> {
        self.space.recycle(self.segments.into_iter().map(|s| s.chunk).collect())
    }
}

pub(super) struct Linkage {
    cf_table: [u8; APPLE9_CF_BINDINGS_SIZE],
    cf_count: u32,
    samplers: Vec<[u8; APPLE9_SAMPLER_TABLE_STRIDE]>,
    smooth_components: u8,
    flat_components: u8,
    linear_components: u8,
    outputs: u8,
    /// The CF slot the fragment shader iterates for `FragCoord.z`.
    frag_coord_z: Option<u8>,
}

impl Linkage {
    fn varyings(bin: &AgxDrawBinary) -> Result<Self, String> {
        let outputs = u8::try_from(bin.vertex_output_words()).map_err(error)?;
        let mut entries = Vec::new();
        let (mut smooth, mut flat, mut linear) = (0u8, 0u8, 0u8);
        for c in &bin.coefficients {
            if c.coefficient == 0 {
                continue;
            }
            let (shade, counter) = match c.interpolation {
                Interpolation::Flat => (Apple9ShadeModel::FlatVertex0, &mut flat),
                Interpolation::Linear => (Apple9ShadeModel::Linear, &mut linear),
                Interpolation::Perspective => (Apple9ShadeModel::Perspective, &mut smooth),
            };
            *counter = counter.checked_add(c.count).ok_or("varying count overflow")?;
            entries.push(Apple9CfEntry {
                uv_slot: c.uv_slot,
                cf_slot: c.coefficient,
                count: c.count,
                shade,
            });
        }
        let frag_coord_z = bin.frag_coord_z;
        let (cf_table, cf_count) =
            build_apple9_cf_bindings(&entries, u16::from(outputs), frag_coord_z).map_err(error)?;

        Ok(Self {
            cf_table,
            cf_count,
            samplers: Vec::new(),
            smooth_components: smooth,
            flat_components: flat,
            linear_components: linear,
            outputs,
            frag_coord_z,
        })
    }

    pub fn new(bin: &AgxDrawBinary) -> Result<Self, String> {
        let mut link = Self::varyings(bin)?;
        link.samplers.reserve(bin.textures.len());
        for tex in &bin.textures {
            let t = tex.sampler;
            let wrap = match t.address {
                SamplerAddress::Repeat => AddressMode::Repeat,
                SamplerAddress::ClampToEdge => AddressMode::ClampToEdge,
                SamplerAddress::ClampToZero => AddressMode::ClampToBorder,
                SamplerAddress::MirroredRepeat => AddressMode::MirrorRepeat,
            };
            let filter = match t.filter {
                SamplerFilter::Nearest => FilterMode::Nearest,
                SamplerFilter::Linear => FilterMode::Linear,
            };
            let desc = SamplerDesc {
                min_filter: filter,
                mag_filter: filter,
                wrap_s: wrap,
                wrap_t: wrap,
                wrap_r: wrap,
                max_anisotropy: t.anisotropy.max(1),
                pixel_coordinates: t.coord == SamplerCoord::Pixel,
                ..Default::default()
            };
            link.samplers.push(pack_apple9_sampler(&desc).map_err(error)?);
        }
        Ok(link)
    }
}

/// The tilebuffer encoding of a colour target format.
pub(super) fn tile_format(format: PixelFormat) -> Result<TileFormat, String> {
    use PixelFormat::*;
    Ok(match format {
        B8G8R8A8Unorm | X8R8G8B8Unorm | R8G8B8A8Unorm | B8G8R8A8Srgb | R8G8B8A8Srgb => TileFormat::Unorm8,
        X2R10G10B10Unorm | R10G10B10A2Unorm => TileFormat::Rgb10A2,
        R8Unorm => TileFormat::R8,
        R8G8Unorm => TileFormat::Rg8,
        R16G16B16A16Float => TileFormat::F16x4,
        R32Float => TileFormat::F32,
        R32G32B32A32Float => TileFormat::F32x4,
        R32Uint => return Err("AGX renders no integer colour targets".into()),
    })
}

/// What a draw's fragment export writes into a target of `format`, as the other HAL backends
/// blend: a render state's attachment 0 when the pipeline has one, else `Draw::BLEND` with the
/// pipeline's `pipeline_blend` bits on a blendable format (any format for `ADD`).
pub(super) fn color_target(pipe: &Pipeline, draw_flags: u32, format: PixelFormat) -> Result<ColorTarget, String> {
    let tile = tile_format(format)?;
    if let Some(rs) = &pipe.render_state {
        let blend = (rs.blend_enable[0] != 0).then(|| Blend::from_hal(rs.blend_params[0])).transpose()?;
        return Ok(ColorTarget { format: tile, blend, write_mask: rs.color_write_mask[0] & 0xf });
    }
    let (add, max) = (pipe.blend & pipeline_blend::ADD != 0, pipe.blend & pipeline_blend::MAX != 0);
    let blendable = matches!(format, PixelFormat::B8G8R8A8Unorm | PixelFormat::X8R8G8B8Unorm | PixelFormat::R8G8B8A8Unorm
        | PixelFormat::R8G8B8A8Srgb | PixelFormat::R16G16B16A16Float);
    let on = draw_flags & Draw::BLEND != 0 && pipe.blend & pipeline_blend::RAW == 0 && (add || blendable);
    let blend = on.then_some(if max { Blend::MAX } else if add { Blend::ADD } else { Blend::PREMULTIPLIED });
    Ok(ColorTarget { format: tile, blend, write_mask: 0xf })
}

fn clipped(pass: &Pass, d: &Draw, target: &LinearSurfaceTarget) -> Option<([f32; 4], ScissorDesc)> {
    let (w, h) = (target.width() as f32, target.height() as f32);
    let vp = if pass.viewport.iter().all(|v| v.is_finite()) && pass.viewport[2] > 0. && pass.viewport[3] > 0. {
        pass.viewport
    } else {
        [0., 0., w, h]
    };
    let [x, y, vw, vh] = vp;
    let [sx, sy, sw, sh] = if d.scissor.iter().all(|n| n.is_finite()) { d.scissor } else { [0., 0., vw, vh] };
    let left = x.max(x + sx).max(0.).floor() as u16;
    let top = y.max(y + sy).max(0.).floor() as u16;
    let right = (x + vw).min(x + sx + sw).min(w).ceil() as u16;
    let bottom = (y + vh).min(y + sy + sh).min(h).ceil() as u16;
    if left >= right || top >= bottom {
        return None;
    }
    Some((vp, ScissorDesc { min_x: left, max_x: right, min_y: top, max_y: bottom, min_z: 0., max_z: 1. }))
}

/// Why a pass cannot record with a depth attachment `depth` pixels in size, or `None` when it
/// covers the target: its GPU-tiled ZLS planes then hold every tile the pass stores. A smaller
/// one would take stores past its planes. A window's pass (`color[0]` none) that is smaller has
/// the size the window had before a resize reached the app: stale (an empty reason), so the
/// window keeps its last frame until the app's next one, which has the new size.
fn depth_short_of(pass: &Pass, (width, height): (u32, u32), target: &LinearSurfaceTarget) -> Option<String> {
    if width >= target.width() && height >= target.height() {
        return None;
    }
    Some(if pass.color[0].is_none() { String::new() } else { "AGX depth attachment is smaller than the color target".into() })
}

#[allow(clippy::too_many_arguments)]
fn emit_launch_stub(
    arena: &mut Arena,
    stage: Apple9LaunchStage,
    entry_offset: u32,
    publication_count: u16,
    scratch_bytes: u16,
    roots_exec_va: u64,
    tile_bytes: u8,
) -> Result<u32, String> {
    let is_frag = stage == Apple9LaunchStage::Fragment;
    let stub = build_apple9_launch_stub(
        stage,
        &Apple9LaunchParams {
            shader_base: EXEC,
            resource_table: roots_exec_va,
            entry_offset,
            publication_count,
            frame_extent_a: scratch_bytes,
            frame_extent_b: scratch_bytes,
            tile_bytes: if is_frag { tile_bytes } else { 0 },
            samples: if is_frag { 1 } else { 0 },
            threadgroup_memory_bytes: 0,
            resource_count: 0,
            root_words: &[],
        },
    )
    .map_err(error)?;
    let off = arena.bulk(64, &stub)?;
    u32::try_from(off).map_err(error)
}

/// The ZLS plane layout of `zls_plane`.
const ZLS_TILING: ZlsTiling = ZlsTiling::Gpu;

/// HAL stencil ops (`RenderStateDesc`): Keep, Zero, Replace, Invert, IncClamp, DecClamp, IncWrap, DecWrap.
fn stencil_op(op: u8) -> Apple9StencilOp {
    match op {
        1 => Apple9StencilOp::Zero,
        2 => Apple9StencilOp::Replace,
        3 => Apple9StencilOp::Invert,
        4 => Apple9StencilOp::IncrementClamp,
        5 => Apple9StencilOp::DecrementClamp,
        6 => Apple9StencilOp::IncrementWrap,
        7 => Apple9StencilOp::DecrementWrap,
        _ => Apple9StencilOp::Keep,
    }
}

/// Depth and stencil only apply with the matching attachment. The HAL and the ZLS compare
/// functions share the Never..Always order.
fn raster_state(rs: Option<&RenderStateDesc>, depth: bool, stencil: bool) -> Apple9RasterState {
    let mut raster = Apple9RasterState::default();
    let Some(rs) = rs else { return raster };
    use render_state_flags::*;
    if depth && rs.state_flags & DEPTH_TEST != 0 {
        raster.depth_compare = rs.depth_compare & 7;
        raster.depth_write = rs.state_flags & DEPTH_WRITE != 0;
    }
    if stencil && rs.state_flags & STENCIL_TEST != 0 {
        raster.stencil = Some([rs.stencil_front, rs.stencil_back].map(|[compare, fail, depth_fail, pass]| Apple9StencilFace {
            compare: compare & 7,
            fail: stencil_op(fail),
            depth_fail: stencil_op(depth_fail),
            pass: stencil_op(pass),
            read_mask: rs.stencil_read_mask,
            write_mask: rs.stencil_write_mask,
            reference: 0,
        }));
    }
    raster.cull_front = rs.cull == 1;
    raster.cull_back = rs.cull == 2;
    raster.front_ccw = rs.front_face == 0;
    raster.depth_clip = rs.state_flags & UNCLIPPED_DEPTH == 0;
    raster.depth_clamp = rs.state_flags & UNCLIPPED_DEPTH != 0;
    raster
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record(
    resources: &Resources,
    space: &mut dyn CommandSpace,
    session: &mut Session,
    view: &CmdView,
    stream: &[u8],
    pass: &Pass,
    target: &LinearSurfaceTarget,
    target_hazard: u64,
    window: bool,
    deps: &mut Vec<LentRef>,
    frame: u64,
    now: u64,
    trace: Option<Box<super::profile::PassTrace>>,
) -> Result<RecordedPass, String> {
    let mut arena = Arena { space, segments: Vec::new(), entry: None, bulk: None };
    let result = record_into(&mut arena, resources, session, view, stream, pass, target, target_hazard, window, deps, frame, now, trace);
    if result.is_err() { arena.rollback()?; }
    result
}

#[allow(clippy::too_many_arguments)]
fn record_into(
    arena: &mut Arena,
    resources: &Resources,
    session: &mut Session,
    view: &CmdView,
    stream: &[u8],
    pass: &Pass,
    target: &LinearSurfaceTarget,
    target_hazard: u64,
    window: bool,
    deps: &mut Vec<LentRef>,
    frame: u64,
    now: u64,
    mut trace: Option<Box<super::profile::PassTrace>>,
) -> Result<RecordedPass, String> {
    if pass.kind != pass_kind::DRAW
        || pass.views > 1
        || pass.samples > 1
        || pass.color[1..].iter().any(|id| !id.is_none())
        || pass.layer[0] != 0
        || pass.color_mip[0] != 0
        || pass.color_extra.len != 0
        || pass.view_rects.len != 0
    {
        return Err("unsupported AGX color pass or attachment".into());
    }
    let sid = session.id;
    let depth_texture = if pass.depth.is_none() {
        None
    } else {
        let t = resources.textures.get(&(sid, pass.depth)).ok_or("missing AGX depth attachment")?;
        let planes = t.zls.ok_or("AGX depth attachment is not a depth format")?;
        if let Some(stale) = depth_short_of(pass, (t.desc.width, t.desc.height), target) {
            return Err(stale);
        }
        session.ledger.touch(Kind::Texture, pass.depth.index, pass.depth.gen, frame, now);
        Some((t.hazard, planes))
    };
    let background = if pass.load[0] == pass_load::LOAD && !window {
        Apple9Background::Load
    } else {
        Apple9Background::Clear(pass.clear[0])
    };
    let mut encoder = Encoder::new(arena, target, background, target_hazard, window)?;
    encoder.pass.depth_clear = pass.clear_depth.to_bits();
    encoder.pass.stencil_clear = pass.clear_stencil as u8;
    if let Some((va, planes)) = depth_texture {
        // Named depth textures are always stored: a later pass or a sampler may read them.
        let z_load = pass.load[4] == pass_load::LOAD;
        let s_load = pass.effective_stencil_load() == pass_load::LOAD;
        let op = |load: bool| if load { ZlsLoadOp::Load } else { ZlsLoadOp::Ignore };
        let control = |format, load| ZlsControlDesc {
            format, load: op(load), store: ZlsStoreOp::Store, z_tiling: ZLS_TILING, s_tiling: ZLS_TILING,
            z_compress: false, s_compress: false,
        }.encode_word();
        encoder.pass.render.zls_ctrl = control(ZlsFormat::Z32Float, z_load)
            | planes.stencil.map_or(0, |_| control(ZlsFormat::S8, s_load));
        encoder.pass.depth = Some(planes.depth);
        encoder.pass.stencil = planes.stencil;
        encoder.pass.writes.insert(0, va);
    }
    let mut pipe_entries = HashMap::new();
    let draws = view
        .draws
        .get(
            pass.draws.off as usize
                ..pass.draws.off.checked_add(pass.draws.len).ok_or("draw overflow")? as usize,
        )
        .ok_or("draw range outside packet")?;
    for draw in draws {
        let Some((viewport, scissor)) = clipped(pass, draw, target) else { continue };
        if draw.index[1] == 0 {
            continue;
        }
        let pipe = resources.pipelines.get(&(sid, draw.pipeline)).ok_or("missing AGX pipeline")?;
        session.ledger.touch(Kind::Pipeline, draw.pipeline.index, draw.pipeline.gen, frame, now);
        for id in [draw.vb, draw.ib, draw.inst.id]
            .into_iter()
            .chain(draw.ubufs)
            .filter(|id| !id.is_none())
        {
            session.ledger.touch(Kind::Buffer, id.index, id.gen, frame, now);
        }
        let bin = &pipe.bin;
        let color = color_target(pipe, draw.flags, target.format())?;
        let fs_body = pipe.fragment(&color).ok_or("missing AGX fragment variant")?;
        let pipe_key = (draw.pipeline.index, draw.pipeline.gen, fs_body);
        if let Some(trace) = trace.as_mut() {
            trace.draw(pipe, !pipe_entries.contains_key(&pipe_key), draw, &scissor);
        }
        let entries = if let Some(&cached) = pipe_entries.get(&pipe_key) {
            cached
        } else {
            let entries = arena.entries(pipe.code.va, fs_body, &pipe.link)?;
            pipe_entries.insert(pipe_key, entries);
            entries
        };

        let mut sizes = Vec::with_capacity(bin.textures.len());
        let mut tex_bytes = Vec::with_capacity(bin.textures.len() * APPLE9_TEXTURE_TABLE_STRIDE);
        for t in &bin.textures {
            let id = buffers::id_at(view.arena, draw.tex, t.slot.into());
            let texture = match exec::lent_state(session, sid, id) {
                exec::LentState::Own => {
                    if !id.is_none() {
                        session.ledger.touch(Kind::Texture, id.index, id.gen, frame, now);
                    }
                    resources.textures.get(&(sid, id)).map(|t| (sid, id, t))
                }
                exec::LentState::Lent(lent) => {
                    deps.push(lent);
                    resources.lent_texture(&lent).map(|t| (lent.child, lent.tex, t))
                }
                exec::LentState::Dead => None,
            };
            if let (Some(trace), Some((reader, id, _))) = (trace.as_mut(), texture) {
                trace.read(t.slot.into(), reader, id);
            }
            if let Some((_, _, t)) = texture { encoder.pass.reads.push(t.hazard); }
            let desc = texture.map_or(Texture2dDesc::null(), |(_, _, t)| t.desc);
            sizes.push([desc.width, desc.height]);
            tex_bytes.extend_from_slice(&pack_apple9_texture_2d(&desc).map_err(error)?);
        }
        let tex_table_va = arena.table(&tex_bytes)?;
        let samp_table_va = if pipe.link.samplers.is_empty() {
            0
        } else {
            let samp_bytes: Vec<u8> = pipe.link.samplers.iter().flatten().copied().collect();
            Arena::low_va(arena.bulk(64, &samp_bytes)?)
        };

        let uniform = |r| exec::uniform_slice(stream, r, super::UNIFORM_ALIGN).ok_or("invalid AGX uniform range");
        let mut blocks: [Vec<u32>; block::COUNT] = Default::default();
        let words = |b: &[u8]| b.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect();
        blocks[block::PASS as usize] = words(uniform(pass.uniforms)?);
        for (i, r) in draw.uniforms.iter().enumerate() {
            blocks[1 + i] = words(uniform(*r)?);
        }
        for (i, id) in draw.ubufs.iter().enumerate() {
            if !id.is_none() {
                let b = resources.buffers.get(&(sid, *id)).ok_or("missing uniform buffer")?;
                blocks[block::UBUF0 as usize + i] = words(b.host().ok_or("AGX uniform blocks need UNIFORM buffers")?);
            }
        }
        let mut bank = vec![0u32; bin.uniform_words as usize];
        bin.pack_uniforms(&blocks.each_ref().map(Vec::as_slice), &sizes, &mut bank)?;
        let uniform_va = if bank.is_empty() { 0 } else { Arena::low_va(arena.words(64, &bank)?) };

        let geometry = resources.buffers.get(&(sid, draw.vb));
        if bin.geometry_words != 0 && geometry.is_none() {
            return Err("missing AGX geometry".into());
        }
        let vb = geometry.and_then(|b| b.gpu()).map_or(0, |a| a.va);
        if let Some(a) = geometry.and_then(|b| b.gpu()) { encoder.pass.reads.push(a.va); }
        let vertices = geometry.and_then(|b| b.size.checked_div(u64::from(bin.geometry_words) * 4));
        let [first, count] = draw.index;
        let indexed = !draw.ib.is_none() && draw.flags & Draw::NON_INDEXED == 0;
        let index = if indexed {
            let ib = resources.buffers.get(&(sid, draw.ib)).ok_or("missing AGX indices")?;
            let wide = draw.flags & Draw::INDEX_U32 != 0;
            let width: u64 = if wide { 4 } else { 2 };
            let begin = u64::from(first) * width;
            let len = u64::from(count) * width;
            let range = ib.gpu().filter(|a| a.va >= EXEC && begin + len <= ib.size).ok_or("invalid AGX indices")?;
            // The uploads' bounds stand in for a scan of each draw's slice.
            if vertices.is_some_and(|available| u64::from(ib.indices.max(begin, begin + len, wide)) >= available) {
                return Err("AGX index exceeds geometry".into());
            }
            encoder.pass.reads.push(range.va);
            Some((
                width as u8,
                range.va + begin,
                u32::try_from(len).ok().filter(|n| *n <= u32::MAX - 3).ok_or("AGX index span overflow")?,
            ))
        } else {
            if vertices.is_some_and(|available| u64::from(first) + u64::from(count) > available) {
                return Err("AGX draw exceeds geometry".into());
            }
            None
        };

        let packet = DrawPacket {
            bin, link: &pipe.link, entries, color, viewport, flip_y: true, scissor,
            scissor_index: encoder.scissor(scissor)?,
            raster: raster_state(pipe.render_state.as_ref(), encoder.pass.depth.is_some(), encoder.pass.stencil.is_some()),
            index, first, count,
        };

        let runs = (draw.inst_ranges.len == 0)
            .then_some([draw.inst.off, draw.inst.count])
            .into_iter()
            .chain(buffers::read_pairs(view.arena, draw.inst_ranges));
        let mut instance_count = 0u64;
        for [start, instances] in runs.filter(|r| r[1] != 0) {
            instance_count += u64::from(instances);
            let instance = if bin.instance_words == 0 {
                0
            } else {
                let b = resources.buffers.get(&(sid, draw.inst.id)).ok_or("missing AGX instances")?;
                let a = b.gpu().ok_or("AGX instances need a GPU buffer")?;
                let stride = u64::from(bin.instance_words) * 4;
                if (u64::from(start) + u64::from(instances))
                    .checked_mul(stride)
                    .is_none_or(|n| n > b.size)
                {
                    return Err("AGX instance range exceeds buffer".into());
                }
                encoder.pass.reads.push(a.va);
                a.va + u64::from(start) * stride
            };
            encoder.emit(arena, &packet, [tex_table_va, samp_table_va, vb, instance, uniform_va], instances)?;
        }
        if let Some(trace) = trace.as_mut() { trace.instances(instance_count); }
    }

    encoder.pass.trace = trace;
    encoder.finish(arena)
}

/// Both frontends supply host-resolved bindings. Only this encoder writes Apple9
/// launch stubs, graphics roots, scissor indices and VDM commands.
struct Encoder<'a> {
    target: &'a LinearSurfaceTarget,
    pass: RecordedPass,
    scissors: Vec<u32>,
    vdm: Vec<u32>,
}

#[derive(Clone, Copy)]
struct Entries { vertex: u32, fragment: u32, cf: u32 }

struct DrawPacket<'a> {
    bin: &'a AgxDrawBinary,
    link: &'a Linkage,
    entries: Entries,
    color: ColorTarget,
    viewport: [f32; 4],
    flip_y: bool,
    scissor: ScissorDesc,
    scissor_index: u16,
    raster: Apple9RasterState,
    index: Option<(u8, u64, u32)>,
    first: u32,
    count: u32,
}

impl Arena<'_> {
    fn entries(&mut self, vertex: u64, fragment: u64, link: &Linkage) -> Result<Entries, String> {
        let mut entry = |body: u64| -> Result<u32, String> {
            let block = self.push_aligned(true, 64, &[0; APPLE9_ENTRY_BLOCK_SIZE])?;
            let entry = block + APPLE9_ENTRY_CODE_OFFSET;
            let mut bytes = [0u8; APPLE9_ENTRY_BLOCK_SIZE];
            write_apple9_entry_block(&mut bytes, Arena::exec_va(entry), body, false).map_err(error)?;
            let seg = &mut self.segments[self.entry.unwrap()];
            let at = (block as u64 - seg.chunk.off) as usize;
            seg.bytes[at..at + APPLE9_ENTRY_BLOCK_SIZE].copy_from_slice(&bytes);
            u32::try_from(entry).map_err(error)
        };
        let vertex = entry(vertex)?;
        let fragment = entry(fragment)?;
        let cf = u32::try_from(self.bulk(64, &link.cf_table)?).map_err(error)?;
        Ok(Entries { vertex, fragment, cf })
    }

    fn table(&mut self, bytes: &[u8]) -> Result<u64, String> {
        if bytes.is_empty() { return Ok(0); }
        Ok(Self::low_va(self.bulk(64, bytes)?))
    }
}

impl<'a> Encoder<'a> {
    fn new(arena: &mut Arena, target: &'a LinearSurfaceTarget, background: Apple9Background,
        hazard: u64, window: bool) -> Result<Self, String>
    {
        let head = arena.space.chunk(true, apple_agx::uat::UAT_PAGE_SIZE)?;
        // Keep the chunk in the rollback list even if encoding the background fails.
        let i = arena.segments.len();
        arena.segments.push(Segment { chunk: head, bytes: Vec::new() });
        let clear = build_apple9_clear_3d_pass_at(target, background, COMMANDS, EXEC, head.off as usize).map_err(error)?;
        if (clear.bytes.len() + apple_agx::apple9::isa::APPLE9_PREFETCH_PAD_BYTES) as u64 > head.bytes {
            return Err("AGX pass header exceeds its entry chunk".into());
        }
        let pbe = (i, (clear.pbe_va - clear.base_va) as usize);
        let render = RenderPass::from_apple9_clear(&clear);
        arena.segments[i].bytes = clear.bytes;
        arena.entry = Some(i);
        let mut pass = RecordedPass {
            trace: None, segments: Vec::new(), reads: Vec::new(), writes: Vec::new(), render,
            depth: None, stencil: None, depth_clear: 0, stencil_clear: 0,
            dbias: 0, samplers: 0, sampler_count: 0, window,
            sample_bytes: u32::from(apple9_tile_bytes(target.format())).next_multiple_of(8),
            pbe,
        };
        if background == Apple9Background::Load { pass.reads.push(hazard); }
        if !window { pass.writes.push(hazard); }
        Ok(Self { target, pass, scissors: Vec::new(), vdm: Vec::new() })
    }

    fn scissor(&mut self, scissor: ScissorDesc) -> Result<u16, String> {
        let index = u16::try_from(self.scissors.len() / 4).map_err(error)?;
        self.scissors.extend(scissor.encode_words().map_err(error)?);
        Ok(index)
    }

    fn emit(&mut self, arena: &mut Arena, draw: &DrawPacket, bindings: [u64; 5], instances: u32) -> Result<(), String> {
        let DrawPacket { bin, link, entries, color, viewport, flip_y, scissor, scissor_index,
            raster, index, first, count } = *draw;
        let target = self.target;
        let tile_bytes = apple9_tile_bytes(target.format());
        // Apple9 6-pointer graphics root table (`roots[0..5]`):
        // [0]=textures, [1]=samplers, [2]=geometry, [3]=instances, [4]=uniforms, [5]=0.
        let mut roots = [0u8; 64];
        for (slot, va) in bindings.into_iter().enumerate() {
            roots[slot * 8..slot * 8 + 8].copy_from_slice(&va.to_le_bytes());
        }
        let roots_exec_va = Arena::exec_va(arena.bulk(64, &roots)?);

        let vs_launch_off = emit_launch_stub(
            arena,
            Apple9LaunchStage::Vertex,
            entries.vertex,
            bin.vertex.publication_count,
            bin.vertex.scratch_bytes,
            roots_exec_va,
            0,
        )?;
        let fs_launch_off = emit_launch_stub(
            arena,
            Apple9LaunchStage::Fragment,
            entries.fragment,
            bin.fragment.publication_count,
            bin.fragment.scratch_bytes,
            roots_exec_va,
            tile_bytes,
        )?;

        let ppp = build_apple9_ppp_record(&Apple9PppDrawState {
            smooth_components: link.smooth_components,
            flat_components: link.flat_components,
            linear_components: link.linear_components,
            scalar_outputs: link.outputs,
            cf_table_offset: entries.cf,
            cf_binding_count: link.cf_count,
            fragment_launch_offset: fs_launch_off,
            tile_bytes,
            width: target.width(),
            height: target.height(),
            ordered_tile_access: color.reads_tile() || bin.fragment.uses_discard,
            uses_discard: bin.fragment.uses_discard,
            disable_tri_merging: bin.fragment.uses_discard || bin.fragment.uses_derivatives,
            viewport_flip_y: flip_y,
            viewport_rect: Some(viewport),
            scissor_rect: Some([
                u32::from(scissor.min_x),
                u32::from(scissor.min_y),
                u32::from(scissor.max_x),
                u32::from(scissor.max_y),
            ]),
            scissor_index,
            raster: Apple9RasterState { frag_coord_z: link.frag_coord_z.is_some(), ..raster },
            ..Default::default()
        })
        .map_err(error)?;
        let ppp_ctx_off = Arena::ctx_off(arena.bulk(64, &ppp)?);

        if let Some((idx_size, ib_va, idx_extent)) = index {
            push_apple9_vdm_indexed_draw(
                &mut self.vdm,
                &Apple9VdmIndexedDrawState {
                    ppp_context_offset: ppp_ctx_off,
                    vertex_launch_offset: vs_launch_off,
                    scalar_outputs: link.outputs,
                    primitive: PrimitiveTopology::TriangleList,
                    index_buffer_va: ib_va,
                    index_size: idx_size,
                    index_extent: idx_extent,
                    index_count: count,
                    instance_count: instances,
                    base_vertex: 0,
                    primitive_restart: false,
                    restart_index: if idx_size == 4 { u32::MAX } else { u32::from(u16::MAX) },
                },
            )
            .map_err(error)?;
        } else {
            push_apple9_vdm_direct_draw(
                &mut self.vdm,
                &Apple9VdmDrawState {
                    ppp_context_offset: ppp_ctx_off,
                    vertex_launch_offset: vs_launch_off,
                    scalar_outputs: link.outputs,
                    primitive: PrimitiveTopology::TriangleList,
                    vertex_count: count,
                    instance_count: instances,
                    vertex_start: first,
                },
            )
            .map_err(error)?;
        }
        Ok(())
    }

    fn finish(mut self, arena: &mut Arena) -> Result<RecordedPass, String> {
        if !self.scissors.is_empty() {
            self.pass.render.scissor = Arena::low_va(arena.words(16, &self.scissors)?);
        }
        if !self.vdm.is_empty() {
            push_apple9_vdm_terminate(&mut self.vdm);
            self.pass.render.vdm = Arena::low_va(arena.words(16, &self.vdm)?);
        }
        self.pass.reads.sort_unstable();
        self.pass.reads.dedup();
        self.pass.segments = std::mem::take(&mut arena.segments);
        Ok(self.pass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(width: u32, height: u32) -> LinearSurfaceTarget {
        LinearSurfaceTarget::new(super::super::DATA, width, height, (width * 4).next_multiple_of(16), PixelFormat::B8G8R8A8Unorm).unwrap()
    }

    #[test]
    fn a_depth_attachment_records_while_it_covers_the_target() {
        let window = Pass::default();
        let texture = Pass { color: [Id::new(3, 1), Id::NONE, Id::NONE, Id::NONE], ..Default::default() };
        let target = target(800, 600);
        for pass in [&window, &texture] {
            assert_eq!(depth_short_of(pass, (800, 600), &target), None);
            assert_eq!(depth_short_of(pass, (1600, 1200), &target), None, "a larger depth has the planes for every tile");
        }
        // a window's frame laid out before a resize reached the app: stale, the window keeps its last frame
        assert_eq!(depth_short_of(&window, (640, 600), &target).as_deref(), Some(""));
        assert_eq!(depth_short_of(&window, (800, 599), &target).as_deref(), Some(""));
        assert!(depth_short_of(&texture, (640, 600), &target).is_some_and(|e| !e.is_empty()), "a texture pass's short depth is an error");
    }
}
