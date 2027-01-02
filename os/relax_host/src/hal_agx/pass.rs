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
    pub draws: u32,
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
    /// Emptied buffers for new segments.
    spare: Vec<Vec<u8>>,
    segments: Vec<Segment>,
    entry: Option<usize>,
    bulk: Option<usize>,
}

impl Arena<'_> {
    /// Room for `len` bytes at `align`: their arena offset, and the segment the caller appends
    /// exactly that many bytes to.
    fn place(&mut self, entry: bool, align: usize, len: usize) -> Result<(usize, &mut Vec<u8>), String> {
        let pad = apple_agx::apple9::isa::APPLE9_PREFETCH_PAD_BYTES;
        let open = if entry { self.entry } else { self.bulk };
        let fits = open.map(|i| (i, self.segments[i].bytes.len().next_multiple_of(align)))
            .filter(|&(i, at)| (at + len + pad) as u64 <= self.segments[i].chunk.bytes);
        let (i, at) = match fits {
            Some(fit) => fit,
            None => {
                let chunk = self.space.chunk(entry, (len + pad) as u64)?;
                self.segments.push(Segment { chunk, bytes: self.spare.pop().unwrap_or_default() });
                let i = self.segments.len() - 1;
                if entry { self.entry = Some(i) } else { self.bulk = Some(i) }
                (i, 0)
            }
        };
        let seg = &mut self.segments[i];
        seg.bytes.resize(at, 0);
        Ok((usize::try_from(seg.chunk.off + at as u64).map_err(error)?, &mut seg.bytes))
    }

    fn push_aligned(&mut self, entry: bool, align: usize, bytes: &[u8]) -> Result<usize, String> {
        let (off, out) = self.place(entry, align, bytes.len())?;
        out.extend_from_slice(bytes);
        Ok(off)
    }

    fn bulk(&mut self, align: usize, bytes: &[u8]) -> Result<usize, String> {
        self.push_aligned(false, align, bytes)
    }

    fn words(&mut self, align: usize, words: &[u32]) -> Result<usize, String> {
        let (off, out) = self.place(false, align, words.len() * 4)?;
        for word in words { out.extend_from_slice(&word.to_le_bytes()); }
        Ok(off)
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

    fn rollback(&mut self) -> Result<(), String> {
        self.space.recycle(self.segments.drain(..).map(|s| s.chunk).collect())
    }
}

/// Records a pass into `space` with the storage it keeps. The chunks of a failed one go back.
fn recording<E>(
    space: &mut dyn CommandSpace,
    lost: fn(String) -> E,
    record: impl FnOnce(&mut Arena, &mut PassScratch) -> Result<RecordedPass, E>,
) -> Result<RecordedPass, E> {
    let mut scratch = std::mem::take(space.scratch());
    let spare = std::mem::take(&mut scratch.spare);
    let mut arena = Arena { space, spare, segments: Vec::new(), entry: None, bulk: None };
    let result = record(&mut arena, &mut scratch);
    let undone = if result.is_err() { arena.rollback() } else { Ok(()) };
    scratch.spare = arena.spare;
    *arena.space.scratch() = scratch;
    undone.map_err(lost)?;
    result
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

/// The draw's viewport and clip in the target: the pass's viewport and the scissor inside it, or
/// the draw's own `viewport`, which bounds what the scissor leaves. `None` for a draw that covers
/// nothing, as with a viewport that is empty or not finite.
fn clipped(pass: &Pass, d: &Draw, viewport: Option<[f32; 4]>, target: &LinearSurfaceTarget) -> Option<([f32; 4], ScissorDesc)> {
    let (w, h) = (target.width() as f32, target.height() as f32);
    let vp = if pass.viewport.iter().all(|v| v.is_finite()) && pass.viewport[2] > 0. && pass.viewport[3] > 0. {
        pass.viewport
    } else {
        [0., 0., w, h]
    };
    let [x, y, vw, vh] = vp;
    let [sx, sy, sw, sh] = if d.scissor.iter().all(|n| n.is_finite()) { d.scissor } else { [0., 0., vw, vh] };
    let [ox, oy, ow, oh] = viewport.unwrap_or(vp);
    if ![ox, oy, ow, oh, ox + ow, oy + oh].into_iter().all(f32::is_finite) || ow <= 0. || oh <= 0. {
        return None;
    }
    let left = x.max(x + sx).max(ox).max(0.).floor() as u16;
    let top = y.max(y + sy).max(oy).max(0.).floor() as u16;
    let right = (x + vw).min(x + sx + sw).min(ox + ow).min(w).ceil() as u16;
    let bottom = (y + vh).min(y + sy + sh).min(oy + oh).min(h).ceil() as u16;
    if left >= right || top >= bottom {
        return None;
    }
    Some((viewport.unwrap_or(vp), ScissorDesc { min_x: left, max_x: right, min_y: top, max_y: bottom, min_z: 0., max_z: 1. }))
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
fn raster_state(rs: Option<&RenderStateDesc>, depth: bool, stencil: bool, stencil_ref: u8) -> Apple9RasterState {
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
            reference: stencil_ref,
        }));
    }
    raster.cull_front = rs.cull == 1;
    raster.cull_back = rs.cull == 2;
    raster.front_ccw = rs.front_face == 0;
    raster.depth_clip = rs.state_flags & UNCLIPPED_DEPTH == 0;
    raster.depth_clamp = rs.state_flags & UNCLIPPED_DEPTH != 0;
    raster
}

/// The sampler a draw binds for a SPIR-V program. Textures have one level, so its LOD range and mip
/// filter select nothing.
fn draw_sampler(s: &HalSamplerDesc) -> SamplerDesc {
    let wrap = |address| match address {
        1 => AddressMode::Repeat,
        2 => AddressMode::MirrorRepeat,
        _ => AddressMode::ClampToEdge,
    };
    let filter = |bit: u8| if s.filter_flags & bit != 0 { FilterMode::Linear } else { FilterMode::Nearest };
    SamplerDesc {
        mag_filter: filter(1),
        min_filter: filter(2),
        wrap_s: wrap(s.address_u),
        wrap_t: wrap(s.address_v),
        wrap_r: wrap(s.address_w),
        max_anisotropy: 1 << s.max_anisotropy.clamp(1, 16).ilog2(),
        ..Default::default()
    }
}

/// The VDM primitive of a render state's `topology`. A SPIR-V program (`spirv`) with one that is
/// no triangle is an error: the PPP record rasterizes those alone.
fn primitive(topology: Option<u8>, spirv: bool) -> Result<PrimitiveTopology, String> {
    match topology {
        Some(4) => Ok(PrimitiveTopology::TriangleStrip),
        Some(t) if spirv && t != 3 => Err(format!("AGX draws triangles only, not topology {t}")),
        _ => Ok(PrimitiveTopology::TriangleList),
    }
}

/// What a pass gathers on its way into command chunks. Its [`CommandSpace`] keeps the storage
/// from pass to pass, so only a pass larger than those before it allocates.
#[derive(Default)]
pub(super) struct PassScratch {
    draw: DrawScratch,
    stream: Stream,
    /// The launch entries the pass has made, by pipeline and fragment body.
    entries: HashMap<(u32, u32, u64), Entries>,
    /// The same for a guest's programs, by program and blend.
    programs: HashMap<(u32, makepad_os_agx_isa::gpu_exec::Blend), (Linkage, Entries)>,
    /// The pass's extended draw state, by draw index.
    exts: HashMap<u32, DrawExt>,
    spare: Vec<Vec<u8>>,
}

/// Segment buffers kept for the next passes: a frame's worth. Past these a pass allocates.
const SPARE_BUFFERS: usize = 32;
/// The largest one kept, a standard bulk chunk.
const SPARE_BYTES: usize = 1 << 18;

impl PassScratch {
    /// The chunks of a pass whose bytes are in them. Its buffers stay here.
    pub fn reclaim<'a>(&'a mut self, pass: &'a mut RecordedPass) -> impl Iterator<Item = Chunk> + 'a {
        // Last first, so the next pass finds each buffer in the role it grew for.
        pass.segments.drain(..).rev().map(|Segment { chunk, mut bytes }| {
            if self.spare.len() < SPARE_BUFFERS && bytes.capacity() <= SPARE_BYTES {
                bytes.clear();
                self.spare.push(bytes);
            }
            chunk
        })
    }

    /// Where the kept storage is.
    #[cfg(test)]
    pub fn storage(&self) -> Vec<usize> {
        let (d, s) = (&self.draw, &self.stream);
        let mut at = vec![d.sizes.as_ptr() as usize, d.textures.as_ptr() as usize, d.samplers.as_ptr() as usize,
            d.params.as_ptr() as usize, d.bank.as_ptr() as usize, s.scissors.as_ptr() as usize, s.vdm.as_ptr() as usize,
            s.reads.as_ptr() as usize, self.spare.as_ptr() as usize];
        at.extend(d.blocks.iter().map(|b| b.as_ptr() as usize));
        at.extend(self.spare.iter().map(|b| b.as_ptr() as usize));
        at
    }
}

/// The words and reads that all draws of a pass add to.
#[derive(Default)]
struct Stream {
    scissors: Vec<u32>,
    vdm: Vec<u32>,
    reads: Vec<u64>,
}

/// What one draw gathers before its tables go to the arena.
struct DrawScratch {
    sizes: Vec<[u32; 2]>,
    textures: Vec<u8>,
    /// A guest's samplers and uniform bytes, or a SPIR-V program's samplers. Any other HAL
    /// pipeline has its samplers packed.
    samplers: Vec<u8>,
    params: Vec<u8>,
    blocks: [Vec<u32>; block::COUNT],
    bank: Vec<u32>,
}

impl Default for DrawScratch {
    fn default() -> Self {
        Self { sizes: Vec::new(), textures: Vec::new(), samplers: Vec::new(), params: Vec::new(),
            blocks: std::array::from_fn(|_| Vec::new()), bank: Vec::new() }
    }
}

impl DrawScratch {
    /// Forgets the draw before: a block this draw does not set reads as empty.
    fn begin(&mut self) {
        self.sizes.clear();
        self.textures.clear();
        self.samplers.clear();
        self.params.clear();
        self.blocks.iter_mut().for_each(Vec::clear);
    }

    fn block(&mut self, index: usize, bytes: &[u8]) {
        let words = &mut self.blocks[index];
        words.clear();
        words.extend(bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())));
    }

    fn pack(&mut self, bin: &AgxDrawBinary) -> Result<&[u32], String> {
        self.bank.clear();
        self.bank.resize(bin.uniform_words as usize, 0);
        bin.pack_uniforms(&self.blocks.each_ref().map(Vec::as_slice), &self.sizes, &mut self.bank)?;
        Ok(&self.bank)
    }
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
    recording(space, |e| e, |arena, scratch|
        record_into(arena, scratch, resources, session, view, stream, pass, target, target_hazard, window, deps, frame, now, trace))
}

#[allow(clippy::too_many_arguments)]
fn record_into(
    arena: &mut Arena,
    scratch: &mut PassScratch,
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
    let PassScratch { draw: scratch, stream: words, entries: pipe_entries, exts, .. } = scratch;
    pipe_entries.clear();
    exts.clear();
    for ext in buffers::read_draw_exts(view.arena, pass.draw_exts) { exts.entry(ext.draw_index).or_insert(ext); }
    let mut encoder = Encoder::new(arena, words, target, background, target_hazard, window)?;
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
    let draws = view
        .draws
        .get(
            pass.draws.off as usize
                ..pass.draws.off.checked_add(pass.draws.len).ok_or("draw overflow")? as usize,
        )
        .ok_or("draw range outside packet")?;
    for (at, draw) in (0u32..).zip(draws) {
        let ext = exts.get(&at).copied().unwrap_or_default();
        let has = |flag| ext.flags & flag != 0;
        let own_viewport = has(draw_ext_flags::HAS_VIEWPORT).then_some(ext.viewport_override);
        let Some((viewport, scissor)) = clipped(pass, draw, own_viewport, target) else { continue };
        if draw.index[1] == 0 {
            continue;
        }
        let pipe = resources.pipelines.get(&(sid, draw.pipeline)).ok_or("missing AGX pipeline")?;
        session.ledger.touch(Kind::Pipeline, draw.pipeline.index, draw.pipeline.gen, frame, now);
        for id in [draw.vb, draw.ib, draw.inst.id]
            .into_iter()
            .chain(draw.ubufs)
            .chain(buffers::read_ids(view.arena, ext.ubufs_extra))
            .filter(|id| !id.is_none())
        {
            session.ledger.touch(Kind::Buffer, id.index, id.gen, frame, now);
        }
        let bin = &pipe.bin;
        let topology = primitive(pipe.render_state.as_ref().map(|rs| rs.topology), bin.spirv.is_some())?;
        if bin.spirv.is_some() && has(draw_ext_flags::HAS_DEPTH_RANGE) && ext.depth_range != [0., 1.] {
            return Err("AGX draws have no depth range".into());
        }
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

        scratch.begin();
        for t in &bin.textures {
            let source = bin.spirv.as_ref().map(|slots| slots[usize::from(t.slot)]);
            let index = source.map_or(t.slot, |s| s.texture);
            let id = buffers::id_at(view.arena, draw.tex, index.into());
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
                trace.read(index.into(), reader, id);
            }
            if let Some((_, _, t)) = texture {
                if source.is_some() && t.zls.is_some() { return Err("AGX cannot sample depth textures".into()); }
                encoder.stream.reads.push(t.hazard);
            }
            if let Some(source) = source {
                let desc = match source.sampler {
                    Some(i) => buffers::read_samplers(view.arena, ext.samplers).nth(i.into()).ok_or("missing AGX sampler")?,
                    None => HalSamplerDesc::default(),
                };
                scratch.samplers.extend(pack_apple9_sampler(&draw_sampler(&desc)).map_err(error)?);
            }
            let desc = texture.map_or(Texture2dDesc::null(), |(_, _, t)| t.desc);
            scratch.sizes.push([desc.width, desc.height]);
            scratch.textures.extend_from_slice(&pack_apple9_texture_2d(&desc).map_err(error)?);
        }
        let tex_table_va = arena.table(&scratch.textures)?;
        let samplers = if bin.spirv.is_some() { &scratch.samplers[..] } else { pipe.link.samplers.as_flattened() };
        let samp_table_va = arena.table(samplers)?;

        let uniform = |r| exec::uniform_slice(stream, r, super::UNIFORM_ALIGN).ok_or("invalid AGX uniform range");
        scratch.block(block::PASS as usize, uniform(pass.uniforms)?);
        for (i, r) in draw.uniforms.iter().enumerate() {
            scratch.block(1 + i, uniform(*r)?);
        }
        let custom = draw.ubufs.into_iter().chain(buffers::read_ids(view.arena, ext.ubufs_extra));
        for (i, id) in custom.enumerate().take(block::COUNT - block::UBUF0 as usize) {
            if !id.is_none() {
                let b = resources.buffers.get(&(sid, id)).ok_or("missing uniform buffer")?;
                scratch.block(block::UBUF0 as usize + i, b.host().ok_or("AGX uniform blocks need UNIFORM buffers")?);
            }
        }
        let bank = scratch.pack(bin)?;
        let uniform_va = if bank.is_empty() { 0 } else { Arena::low_va(arena.words(64, bank)?) };

        let geometry = resources.buffers.get(&(sid, draw.vb));
        if bin.geometry_words != 0 && geometry.is_none() {
            return Err("missing AGX geometry".into());
        }
        let vb = geometry.and_then(|b| b.gpu()).map_or(0, |a| a.va);
        if let Some(a) = geometry.and_then(|b| b.gpu()) { encoder.stream.reads.push(a.va); }
        let vertices = geometry.and_then(|b| b.size.checked_div(u64::from(bin.geometry_words) * 4));
        let [first, count] = draw.index;
        let base_vertex = if has(draw_ext_flags::HAS_BASE_VERTEX) { ext.base_vertex } else { 0 };
        let indexed = !draw.ib.is_none() && draw.flags & Draw::NON_INDEXED == 0;
        let index = if indexed {
            let ib = resources.buffers.get(&(sid, draw.ib)).ok_or("missing AGX indices")?;
            let wide = draw.flags & Draw::INDEX_U32 != 0;
            let width: u64 = if wide { 4 } else { 2 };
            let begin = u64::from(first) * width;
            let len = u64::from(count) * width;
            let range = ib.gpu().filter(|a| a.va >= EXEC && begin + len <= ib.size).ok_or("invalid AGX indices")?;
            // The marker that restarts a strip fetches no vertex, and a strip of nothing else
            // fetches none.
            let restart = topology == PrimitiveTopology::TriangleStrip;
            if let Some(available) = vertices {
                // Neither end can overflow: a buffer's vertices are far fewer than i64 counts.
                let base = i64::from(base_vertex);
                let available = i64::try_from(available).map_err(error)?;
                if !ib.indices.inside(begin, begin + len, wide, restart, -base..available - base) {
                    return Err("AGX index exceeds geometry".into());
                }
            }
            encoder.stream.reads.push(range.va);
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
            raster: raster_state(pipe.render_state.as_ref(), encoder.pass.depth.is_some(), encoder.pass.stencil.is_some(),
                if has(draw_ext_flags::HAS_STENCIL_REF) { ext.stencil_ref as u8 } else { 0 }),
            index, first, count, topology, base_vertex,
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
                encoder.stream.reads.push(a.va);
                a.va + u64::from(start) * stride
            };
            encoder.emit(arena, &packet, [tex_table_va, samp_table_va, vb, instance, uniform_va], instances)?;
        }
        if let Some(trace) = trace.as_mut() { trace.instances(instance_count); }
    }

    encoder.pass.trace = trace;
    encoder.finish(arena)
}

/// A pass without draws: `background` is all of `target`.
pub(super) fn fill(space: &mut dyn CommandSpace, target: &LinearSurfaceTarget, background: Apple9Background) -> Result<RecordedPass, String> {
    recording(space, |e| e, |arena, scratch|
        Encoder::new(arena, &mut scratch.stream, target, background, target.gpu_va(), true)?.finish(arena))
}

/// Both frontends supply host-resolved bindings. Only this encoder writes Apple9
/// launch stubs, graphics roots, scissor indices and VDM commands.
struct Encoder<'a> {
    target: &'a LinearSurfaceTarget,
    pass: RecordedPass,
    stream: &'a mut Stream,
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
    topology: PrimitiveTopology,
    /// Added to each index of an indexed draw.
    base_vertex: i32,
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
    fn new(arena: &mut Arena, stream: &'a mut Stream, target: &'a LinearSurfaceTarget, background: Apple9Background,
        hazard: u64, window: bool) -> Result<Self, String>
    {
        stream.scissors.clear();
        stream.vdm.clear();
        stream.reads.clear();
        let head = arena.space.chunk(true, apple_agx::uat::UAT_PAGE_SIZE)?;
        // Keep the chunk in the rollback list even if encoding the background fails.
        let i = arena.segments.len();
        arena.segments.push(Segment { chunk: head, bytes: arena.spare.pop().unwrap_or_default() });
        let clear = build_apple9_clear_3d_pass_at(target, background, COMMANDS, EXEC, head.off as usize).map_err(error)?;
        if (clear.bytes.len() + apple_agx::apple9::isa::APPLE9_PREFETCH_PAD_BYTES) as u64 > head.bytes {
            return Err("AGX pass header exceeds its entry chunk".into());
        }
        let pbe = (i, (clear.pbe_va - clear.base_va) as usize);
        let render = RenderPass::from_apple9_clear(&clear);
        arena.segments[i].bytes.extend_from_slice(&clear.bytes);
        arena.entry = Some(i);
        let mut pass = RecordedPass {
            trace: None, segments: Vec::new(), reads: Vec::new(), writes: Vec::new(), render,
            depth: None, stencil: None, depth_clear: 0, stencil_clear: 0,
            dbias: 0, samplers: 0, sampler_count: 0, window, draws: 0,
            sample_bytes: u32::from(apple9_tile_bytes(target.format())).next_multiple_of(8),
            pbe,
        };
        if background == Apple9Background::Load { stream.reads.push(hazard); }
        if !window { pass.writes.push(hazard); }
        Ok(Self { target, pass, stream })
    }

    fn scissor(&mut self, scissor: ScissorDesc) -> Result<u16, String> {
        let index = u16::try_from(self.stream.scissors.len() / 4).map_err(error)?;
        self.stream.scissors.extend(scissor.encode_words().map_err(error)?);
        Ok(index)
    }

    fn emit(&mut self, arena: &mut Arena, draw: &DrawPacket, bindings: [u64; 5], instances: u32) -> Result<(), String> {
        let DrawPacket { bin, link, entries, color, viewport, flip_y, scissor, scissor_index,
            raster, index, first, count, topology, base_vertex } = *draw;
        self.pass.draws += 1;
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
                &mut self.stream.vdm,
                &Apple9VdmIndexedDrawState {
                    ppp_context_offset: ppp_ctx_off,
                    vertex_launch_offset: vs_launch_off,
                    scalar_outputs: link.outputs,
                    primitive: topology,
                    index_buffer_va: ib_va,
                    index_size: idx_size,
                    index_extent: idx_extent,
                    index_count: count,
                    instance_count: instances,
                    base_vertex,
                    primitive_restart: topology == PrimitiveTopology::TriangleStrip,
                    restart_index: if idx_size == 4 { u32::MAX } else { u32::from(u16::MAX) },
                },
            )
            .map_err(error)?;
        } else {
            push_apple9_vdm_direct_draw(
                &mut self.stream.vdm,
                &Apple9VdmDrawState {
                    ppp_context_offset: ppp_ctx_off,
                    vertex_launch_offset: vs_launch_off,
                    scalar_outputs: link.outputs,
                    primitive: topology,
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
        if !self.stream.scissors.is_empty() {
            self.pass.render.scissor = Arena::low_va(arena.words(16, &self.stream.scissors)?);
        }
        if !self.stream.vdm.is_empty() {
            push_apple9_vdm_terminate(&mut self.stream.vdm);
            self.pass.render.vdm = Arena::low_va(arena.words(16, &self.stream.vdm)?);
        }
        self.stream.reads.sort_unstable();
        self.stream.reads.dedup();
        self.pass.reads = self.stream.reads.as_slice().into();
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
    fn a_draw_reuses_the_storage_and_none_of_the_contents_of_the_one_before() {
        let mut scratch = DrawScratch::default();
        let words = |n: u32| (0..n).flat_map(|i| (i + 1).to_le_bytes()).collect::<Vec<_>>();
        scratch.begin();
        scratch.sizes.extend([[4, 2]; 3]);
        scratch.textures.extend([7; 96]);
        for i in 0..block::COUNT { scratch.block(i, &words(16)); }
        let storage = |s: &DrawScratch| (s.sizes.as_ptr() as usize, s.textures.as_ptr() as usize, s.blocks.each_ref().map(|b| b.as_ptr() as usize));
        let warm = storage(&scratch);
        scratch.begin();
        assert!(scratch.sizes.is_empty() && scratch.textures.is_empty() && scratch.blocks.iter().all(Vec::is_empty));
        scratch.block(0, &words(3));
        scratch.block(0, &words(2));
        assert_eq!(scratch.blocks[0], [1, 2]);
        assert_eq!(storage(&scratch), warm);
    }

    #[test]
    fn a_viewport_that_is_empty_or_not_finite_draws_nothing() {
        let (pass, target) = (Pass { viewport: [0., 0., 64., 32.], ..Default::default() }, target(64, 32));
        let draw = Draw { scissor: [0., 0., 64., 32.], ..Default::default() };
        let clip = |viewport| clipped(&pass, &draw, Some(viewport), &target);
        let (viewport, scissor) = clip([5.5, 4., 10., 8.]).unwrap();
        assert_eq!(viewport, [5.5, 4., 10., 8.]);
        assert_eq!([scissor.min_x, scissor.max_x, scissor.min_y, scissor.max_y], [5, 16, 4, 12]);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for lane in 0..4 {
                let mut viewport = [0., 0., 64., 32.];
                viewport[lane] = bad;
                assert!(clip(viewport).is_none(), "{viewport:?}");
            }
        }
        // Rounding outward would give the first a pixel column.
        for empty in [[5.5, 0., 0., 10.], [0., 5.5, 10., 0.], [20., 0., -10., 10.], [0., 20., 10., -10.], [f32::MAX, 0., f32::MAX, 10.]] {
            assert!(clip(empty).is_none(), "{empty:?}");
        }
    }

    #[test]
    fn a_web_program_draws_only_the_topologies_the_ppp_record_has() {
        assert_eq!(primitive(Some(3), true), Ok(PrimitiveTopology::TriangleList));
        assert_eq!(primitive(Some(4), true), Ok(PrimitiveTopology::TriangleStrip));
        for unknown in [0, 1, 2, 5, 255] { assert!(primitive(Some(unknown), true).is_err(), "{unknown}"); }
        // A native pipeline without a topology of its own draws a list.
        for native in [None, Some(0), Some(3), Some(5)] { assert_eq!(primitive(native, false), Ok(PrimitiveTopology::TriangleList)); }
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
