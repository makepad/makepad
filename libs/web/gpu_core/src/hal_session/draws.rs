#![forbid(unsafe_code)]

//! Render pass draw preparation: validated draws (indirect ones resolved to direct draws),
//! vertex streams repacked from CPU shadows that GPU writes left stale read back first, the
//! first vertex and instance reaching a shader that reads its indices, and the writable
//! storage views copied back after the frame, merged where they overlap.

use std::collections::HashMap;

use makepad_hal::types::{buffer_kind, draw_ext_flags, Draw, DrawExt, Id as HalId, Inst};
use makepad_web_types::{
    GpuBufferId, GpuBufferUsage, GpuError, GpuIndexFormat, GpuLimits, GpuPrimitiveTopology, GpuRenderPassCmd,
    GpuRenderPipelineId, GpuResourceBinding, GpuTextureId, GpuVertexBufferLayout,
};

use super::{HalSession, SessionTransport};
use crate::bind_state::{merge_view_writes, render_binds, validate_bindings, DrawBinds, MergeBack, PassBindings, PassViews};
use crate::buffer::{validate_draw_bounds, validate_draw_indexed_bounds, BoundVertexBuffer, BufferEntry};
use crate::pipeline::{build_draw_ext, PreparedDraw, PreparedPass, RenderPipelineEntry};
use crate::texture::{ensure_all_texture_mips_initialized, TextureEntry};
use crate::vertex_repack::VaoRepackCache;

impl HalSession {
    /// The direct draw an indirect draw's arguments describe: `[vertexCount, instanceCount,
    /// firstVertex, firstInstance]` or `[indexCount, instanceCount, firstIndex, baseVertex,
    /// firstInstance]` (u32 words, `baseVertex` an i32) at `offset` of `buffer`. `None`: the
    /// draw is a no-op, its `firstInstance` nonzero without `indirect-first-instance`.
    fn resolve_indirect_draw(
        &mut self,
        buffers: &HashMap<GpuBufferId, BufferEntry>,
        buffer: GpuBufferId,
        offset: u64,
        indexed: bool,
        allow_first_instance: bool,
    ) -> Result<Option<GpuRenderPassCmd>, GpuError> {
        let e = buffers.get(&buffer)
            .ok_or_else(|| GpuError::Validation("unknown indirect draw buffer".into()))?;
        let len = if indexed { 20 } else { 16 };
        if !e.usage.contains(GpuBufferUsage::INDIRECT)
            || offset % 4 != 0
            || offset.checked_add(len).is_none_or(|end| end > e.size)
        {
            return Err(GpuError::Validation("invalid indirect draw buffer/offset".into()));
        }
        // The GPU may have written a storage buffer; otherwise the CPU shadow is current.
        let bytes = match &e.cpu_shadow {
            Some(sh) if e.shadow_valid && !e.usage.contains(GpuBufferUsage::STORAGE) => {
                sh[offset as usize..(offset + len) as usize].to_vec()
            }
            _ => self.read_buffer(e.hal_id, offset, len)?,
        };
        let w: Vec<u32> = bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let first_instance = if indexed { w[4] } else { w[3] };
        if first_instance != 0 && !allow_first_instance {
            return Ok(None);
        }
        Ok(Some(if indexed {
            GpuRenderPassCmd::DrawIndexed {
                index_count: w[0], instance_count: w[1], first_index: w[2], base_vertex: w[3] as i32, first_instance,
            }
        } else {
            GpuRenderPassCmd::Draw { vertex_count: w[0], instance_count: w[1], first_vertex: w[2], first_instance }
        }))
    }

    /// Reads a buffer the GPU wrote back into its CPU shadow, which vertex repacking and index
    /// validation read.
    fn refresh_shadow(&mut self, buffers: &mut HashMap<GpuBufferId, BufferEntry>, id: GpuBufferId) -> Result<(), GpuError> {
        let Some(e) = buffers.get(&id) else { return Ok(()) };
        if !e.shadow_stale() || e.size == 0 {
            return Ok(());
        }
        let bytes = self.read_buffer(e.hal_id, 0, e.size)?;
        if let Some(e) = buffers.get_mut(&id) {
            e.refresh_shadow(&bytes);
        }
        Ok(())
    }

    /// Writes one buffer's overlapping writable views back after the frame: each view's
    /// changed bytes over the buffer's contents (see `bind_state::merge_view_writes`).
    pub(super) fn merge_back(&mut self, m: MergeBack) -> Result<(), GpuError> {
        let current = self.read_buffer(m.dst, m.offset, m.len)?;
        let mut written = Vec::with_capacity(m.views.len());
        for c in &m.views {
            written.push(((c.offset - m.offset) as usize, self.read_buffer(c.view, 0, c.len)?));
        }
        let merged = merge_view_writes(&m.snapshot, current, &written);
        self.update_buffer(m.dst, m.offset, &merged);
        Ok(())
    }

    /// Validates, repacks, and collects all draws for a render pass of `pass_samples` samples.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_render_pass_draws<'cmd>(
        &mut self,
        limits: GpuLimits,
        views: &mut PassViews,
        pass_samples: u32,
        draws_this_submit: &mut u32,
        render_pipelines: &HashMap<GpuRenderPipelineId, RenderPipelineEntry>,
        buffers: &mut HashMap<GpuBufferId, BufferEntry>,
        textures: &mut HashMap<GpuTextureId, TextureEntry>,
        vao_cache: &mut VaoRepackCache,
        commands: &'cmd [GpuRenderPassCmd],
    ) -> Result<PreparedPass<'cmd>, GpuError> {
        let mut prepared = PreparedPass::default();
        let mut active_pipe: Option<GpuRenderPipelineId> = None;
        let mut bound_vbs: HashMap<u32, BoundVertexBuffer> = HashMap::new();
        let mut constant_attribs: HashMap<u32, [f32; 4]> = HashMap::new();
        let mut bound_ib: Option<(GpuBufferId, GpuIndexFormat, u64, u64)> = None;
        let (mut bound, mut epoch): (&[GpuResourceBinding], u32) = (&[], 0);
        let mut binds: Option<(GpuRenderPipelineId, u32, DrawBinds)> = None;
        let mut dynamic = DynamicState { scissor: [f32::NAN; 4], ..Default::default() };
        vao_cache.begin_pass();
        self.render_copy_backs.clear();
        self.render_merges.clear();

        for cmd in commands {
            // Bindings borrow the pass's own commands (not a resolved indirect draw).
            if let GpuRenderPassCmd::SetBindings(bindings) = cmd {
                for tid in validate_bindings(bindings, buffers, textures)? {
                    ensure_all_texture_mips_initialized(textures, self, tid)?;
                }
                bound = bindings;
                epoch += 1;
                continue;
            }
            // How far an indirect or indexed WebGPU draw reads is in its buffers alone: past a
            // buffer's end it is no error, and draws nothing.
            let lenient = !matches!(cmd, GpuRenderPassCmd::Draw { .. });
            let resolved;
            let cmd = match *cmd {
                GpuRenderPassCmd::DrawIndirect { indirect_buffer, indirect_offset, allow_first_instance } => {
                    match self.resolve_indirect_draw(buffers, indirect_buffer, indirect_offset, false, allow_first_instance)? {
                        Some(c) => resolved = c,
                        None => continue,
                    }
                    &resolved
                }
                GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer, indirect_offset, allow_first_instance } => {
                    match self.resolve_indirect_draw(buffers, indirect_buffer, indirect_offset, true, allow_first_instance)? {
                        Some(c) => resolved = c,
                        None => continue,
                    }
                    &resolved
                }
                _ => cmd,
            };
            match cmd {
                GpuRenderPassCmd::SetPipeline(pid) => {
                    let p = render_pipelines.get(pid)
                        .ok_or_else(|| GpuError::Validation("unknown render pipeline".into()))?;
                    if self.pending_pipelines.contains_key(&p.hal_id) {
                        return Err(GpuError::Validation("unfinished render pipeline".into()));
                    }
                    if !p.desc.is_webgl && p.desc.sample_count.max(1) != pass_samples.max(1) {
                        return Err(GpuError::Validation(format!(
                            "render pipeline sampleCount {} does not match the render pass sample count {}",
                            p.desc.sample_count.max(1), pass_samples.max(1)
                        )));
                    }
                    active_pipe = Some(*pid);
                }
                GpuRenderPassCmd::SetBindings(_) => {}
                GpuRenderPassCmd::SetVertexBuffer { slot, buffer, offset, size } => {
                    self.refresh_shadow(buffers, *buffer)?;
                    let e = buffers.get(buffer)
                        .ok_or_else(|| GpuError::Validation("unknown vertex buffer".into()))?;
                    if *offset > e.size {
                        return Err(GpuError::Validation("vertex buffer offset exceeds size".into()));
                    }
                    let bound_size = size.unwrap_or(e.size - *offset);
                    if offset.checked_add(bound_size).is_none_or(|end| end > e.size) {
                        return Err(GpuError::Validation("vertex buffer range exceeds size".into()));
                    }
                    bound_vbs.insert(*slot, BoundVertexBuffer { buffer: *buffer, offset: *offset, size: bound_size });
                }
                GpuRenderPassCmd::SetConstantVertexAttrib { location, values } => {
                    constant_attribs.insert(*location, *values);
                }
                GpuRenderPassCmd::SetIndexBuffer { buffer, format, offset, size } => {
                    self.refresh_shadow(buffers, *buffer)?;
                    let e = buffers.get(buffer)
                        .ok_or_else(|| GpuError::Validation("unknown index buffer".into()))?;
                    if *offset > e.size {
                        return Err(GpuError::Validation("index buffer offset exceeds size".into()));
                    }
                    // AGX fetches indices from the memory of index buffers only.
                    if self.is_agx() && e.usage.contains(GpuBufferUsage::STORAGE) { return Err(crate::agx::no_copies()); }
                    let bound_size = size.unwrap_or(e.size - *offset);
                    if offset.checked_add(bound_size).is_none_or(|end| end > e.size) {
                        return Err(GpuError::Validation("index buffer range exceeds size".into()));
                    }
                    bound_ib = Some((*buffer, *format, *offset, bound_size));
                }
                GpuRenderPassCmd::SetViewport { x, y, width, height, min_depth, max_depth } => {
                    dynamic.vp_override = Some([*x, *y, *width, *height]);
                    dynamic.depth_range = Some([*min_depth, *max_depth]);
                }
                GpuRenderPassCmd::SetScissorRect { x, y, width, height } => {
                    dynamic.scissor = [*x as f32, *y as f32, *width as f32, *height as f32];
                }
                GpuRenderPassCmd::SetBlendConstant(c) => dynamic.blend_color = Some(*c),
                GpuRenderPassCmd::BeginOcclusionQuery { set, index } => {
                    let e = buffers.get(set).ok_or_else(|| GpuError::Validation("unknown occlusion query set".into()))?;
                    if u64::from(*index).checked_add(1).is_none_or(|n| n * 8 > e.size) {
                        return Err(GpuError::Validation(format!("occlusion query {index} lies past its set")));
                    }
                    dynamic.occlusion = Some((e.hal_id, *index));
                }
                GpuRenderPassCmd::EndOcclusionQuery => dynamic.occlusion = None,
                GpuRenderPassCmd::SetStencilReference(r) => dynamic.stencil_ref = Some(*r & 0xff),
                GpuRenderPassCmd::SetWireframe(lines) => dynamic.wireframe = *lines,
                GpuRenderPassCmd::Draw { vertex_count, instance_count, first_vertex, first_instance } => {
                    *draws_this_submit += 1;
                    if *draws_this_submit > limits.max_draws_per_frame {
                        return Err(GpuError::QuotaExceeded("max_draws_per_frame exceeded".into()));
                    }
                    let pid = active_pipe.ok_or_else(|| GpuError::Validation("draw without pipeline".into()))?;
                    let p = render_pipelines.get(&pid).expect("validated pipeline");
                    match validate_draw_bounds(
                        &p.desc.vertex_buffers, &bound_vbs, buffers,
                        *vertex_count, *first_vertex, *instance_count, *first_instance, &constant_attribs,
                    ) {
                        Err(GpuError::Validation(_)) if lenient && !p.desc.is_webgl => continue,
                        checked => checked?,
                    }
                    if *vertex_count == 0 || *instance_count == 0 { continue; }
                    let ix = ShaderIndices::of(p, *first_vertex, *vertex_count, *first_instance, *instance_count);
                    let (vb_hal, inst_hal, draw_first_v) = if !p.desc.vertex_buffers.is_empty() {
                        let ((vs, vc), (is, ic)) = (ix.vertices, ix.instances);
                        let (v, i) = self.repack_and_upload_vbs(
                            vao_cache, p.vertex_sig, p.float_inputs, &p.desc.vertex_buffers, &bound_vbs, buffers,
                            &constant_attribs, vs, vc, is, ic,
                        )?;
                        (v, i, ix.draw_first_vertex)
                    } else {
                        (HalId::NONE, HalId::NONE, *first_vertex)
                    };
                    let (inst, inst_range) = ix.instances(p, inst_hal);
                    let draw = Draw {
                        pipeline: p.hal_id, vb: vb_hal, ib: HalId::NONE,
                        index: [draw_first_v, *vertex_count], inst, flags: Draw::NON_INDEXED,
                        ..Default::default()
                    };
                    let b = self.draw_binds(&mut prepared.bindings, &mut binds, pid, p, bound, epoch, buffers, textures, views)?;
                    prepared.draws.push(dynamic.prepared(draw, p, b, 0, inst_range));
                }
                GpuRenderPassCmd::DrawIndexed { index_count, instance_count, first_index, base_vertex, first_instance } => {
                    *draws_this_submit += 1;
                    if *draws_this_submit > limits.max_draws_per_frame {
                        return Err(GpuError::QuotaExceeded("max_draws_per_frame exceeded".into()));
                    }
                    let pid = active_pipe.ok_or_else(|| GpuError::Validation("drawIndexed without pipeline".into()))?;
                    let (ib_id, ib_fmt, ib_off, ib_size) = bound_ib
                        .ok_or_else(|| GpuError::Validation("drawIndexed without index buffer".into()))?;
                    let p = render_pipelines.get(&pid).expect("validated pipeline");
                    let strip = matches!(p.desc.topology, GpuPrimitiveTopology::LineStrip | GpuPrimitiveTopology::TriangleStrip);
                    let max_v = match validate_draw_indexed_bounds(
                        &p.desc.vertex_buffers, &bound_vbs, buffers,
                        ib_id, ib_fmt, ib_off, ib_size,
                        *first_index, *index_count, *base_vertex, *instance_count, *first_instance,
                        strip, &constant_attribs,
                    ) {
                        Err(GpuError::Validation(_)) if lenient && !p.desc.is_webgl => continue,
                        checked => checked?,
                    };
                    let Some(max_v) = max_v else { continue; };
                    // Indexed vertices are repacked from 0 (the shader's vertex index is the index).
                    let ix = ShaderIndices::of(p, 0, max_v.saturating_add(1), *first_instance, *instance_count);
                    let (vb_hal, inst_hal) = if !p.desc.vertex_buffers.is_empty() {
                        let (is, ic) = ix.instances;
                        self.repack_and_upload_vbs(
                            vao_cache, p.vertex_sig, p.float_inputs, &p.desc.vertex_buffers, &bound_vbs, buffers,
                            &constant_attribs, 0, max_v + 1, is, ic,
                        )?
                    } else {
                        (HalId::NONE, HalId::NONE)
                    };
                    let ib_hal = buffers[&ib_id].hal_id;
                    let elem_size = if ib_fmt == GpuIndexFormat::Uint32 { 4u64 } else { 2u64 };
                    let effective_first = *first_index + (ib_off / elem_size) as u32;
                    let (inst, inst_range) = ix.instances(p, inst_hal);
                    let flags = if ib_fmt == GpuIndexFormat::Uint32 { Draw::INDEX_U32 } else { 0 };
                    let draw = Draw {
                        pipeline: p.hal_id, vb: vb_hal, ib: ib_hal,
                        index: [effective_first, *index_count], inst, flags,
                        ..Default::default()
                    };
                    let b = self.draw_binds(&mut prepared.bindings, &mut binds, pid, p, bound, epoch, buffers, textures, views)?;
                    prepared.draws.push(dynamic.prepared(draw, p, b, *base_vertex, inst_range));
                }
                // Resolved into direct draws above.
                GpuRenderPassCmd::DrawIndirect { .. } | GpuRenderPassCmd::DrawIndexedIndirect { .. } => {}
            }
        }
        let (plain, merged) = views.take_copy_backs();
        self.render_copy_backs = plain;
        if !matches!(self.transport, SessionTransport::Headless(_)) {
            for (dst, offset, len, backs) in merged {
                // The range before the pass: what a view's write is told apart from.
                let snapshot = self.read_buffer(dst, offset, len)?;
                self.render_merges.push(MergeBack { dst, offset, len, snapshot, views: backs });
            }
        }
        Ok(prepared)
    }

    /// The HAL resources a draw of `pid` binds from `bound`, reused while neither changes.
    #[allow(clippy::too_many_arguments)]
    fn draw_binds<'cmd, 'c>(
        &mut self,
        out: &mut PassBindings<'cmd>,
        cache: &'c mut Option<(GpuRenderPipelineId, u32, DrawBinds)>,
        pid: GpuRenderPipelineId,
        p: &RenderPipelineEntry,
        bound: &'cmd [GpuResourceBinding],
        epoch: u32,
        buffers: &mut HashMap<GpuBufferId, BufferEntry>,
        textures: &HashMap<GpuTextureId, TextureEntry>,
        views: &mut PassViews,
    ) -> Result<&'c DrawBinds, GpuError> {
        let hit = cache.as_ref().is_some_and(|(c, e, _)| *c == pid && *e == epoch);
        if !hit {
            let b = render_binds(out, self, p.layout.as_ref(), p.desc.is_webgl, bound, buffers, textures, views)?;
            *cache = Some((pid, epoch, b));
        }
        Ok(&cache.as_ref().expect("draw binds cached").2)
    }

    #[allow(clippy::too_many_arguments)]
    fn repack_and_upload_vbs(
        &mut self,
        vao_cache: &mut VaoRepackCache,
        vertex_sig: u64,
        float_inputs: u32,
        layouts: &[GpuVertexBufferLayout],
        bound_vbs: &HashMap<u32, BoundVertexBuffer>,
        buffers: &HashMap<GpuBufferId, BufferEntry>,
        constant_attribs: &HashMap<u32, [f32; 4]>,
        vertex_start: u32,
        vertex_count: u32,
        instance_start: u32,
        instance_count: u32,
    ) -> Result<(HalId, HalId), GpuError> {
        let (entry, evicted) = vao_cache.get_or_repack(
            vertex_sig, float_inputs, layouts, bound_vbs, buffers, constant_attribs,
            vertex_start, vertex_count, instance_start, instance_count,
        )?;
        for dead in evicted {
            self.destroy_buffer(dead);
        }
        if entry.vb_hal_id.is_none() && !entry.output.vertex_words.is_empty() {
            let bytes = entry.output.vertex_bytes();
            let id = self.create_buffer(buffer_kind::VERTEX, bytes.len() as u64);
            self.update_buffer(id, 0, &bytes);
            entry.vb_hal_id = Some(id);
        }
        if entry.inst_hal_id.is_none() && !entry.output.instance_words.is_empty() {
            let bytes = entry.output.instance_bytes();
            let id = self.create_buffer(buffer_kind::INSTANCE, bytes.len() as u64);
            self.update_buffer(id, 0, &bytes);
            entry.inst_hal_id = Some(id);
        }
        Ok((entry.vb_hal_id.unwrap_or(HalId::NONE), entry.inst_hal_id.unwrap_or(HalId::NONE)))
    }
}

/// How a draw's first vertex and instance reach the shader. Streams are repacked from the
/// first vertex / instance and drawn from 0, unless the shader reads that index: then the
/// stream is repacked from 0 and the draw starts at the first, which the HAL passes on as
/// the vertex start / base instance.
pub(crate) struct ShaderIndices {
    /// `(start, count)` of the vertices and instances to repack.
    pub(crate) vertices: (u32, u32),
    pub(crate) instances: (u32, u32),
    pub(crate) draw_first_vertex: u32,
    first_instance: u32,
    instance_count: u32,
    reads_instance: bool,
}

impl ShaderIndices {
    pub(crate) fn of(p: &RenderPipelineEntry, first_v: u32, count_v: u32, first_i: u32, count_i: u32) -> Self {
        let (reads_v, reads_i) = p.layout.as_ref().map_or((false, false), |l| (l.vertex_index, l.instance_index));
        let from0 = |reads: bool, first: u32, count: u32| match first.checked_add(count) {
            Some(end) if reads && first > 0 => (0, end),
            _ => (first, count),
        };
        let vertices = from0(reads_v, first_v, count_v);
        Self {
            vertices,
            instances: from0(reads_i, first_i, count_i),
            draw_first_vertex: if vertices.0 == 0 { first_v } else { 0 },
            first_instance: first_i,
            instance_count: count_i,
            reads_instance: reads_i,
        }
    }

    /// The draw's instances: with a repacked instance stream, or none. A shader that reads
    /// `instance_index` gets `firstInstance` as the HAL's base instance (one range
    /// `(first, count)` of `first + count` instances); others draw `count` from 0.
    pub(crate) fn instances(&self, p: &RenderPipelineEntry, inst_hal: HalId) -> (Inst, Option<[u32; 2]>) {
        let (first, count) = (self.first_instance, self.instance_count);
        let stream = (p.instance_stride_words > 0 && !inst_hal.is_none()).then_some(inst_hal);
        match stream {
            Some(s) if self.instances.0 == 0 && first > 0 => (Inst::buffer(s, 0, first + count), Some([first, count])),
            Some(s) => (Inst::buffer(s, 0, count), None),
            None if self.reads_instance && first > 0 => {
                // Past u32: the highest base that still draws every instance.
                let base = first.min(u32::MAX - count);
                (Inst::none(base + count), Some([base, count]))
            }
            None => (Inst::none(count), None),
        }
    }
}

/// Dynamic render state of a pass that every draw carries.
#[derive(Default)]
struct DynamicState {
    scissor: [f32; 4],
    vp_override: Option<[f32; 4]>,
    depth_range: Option<[f32; 2]>,
    blend_color: Option<[f32; 4]>,
    stencil_ref: Option<u32>,
    wireframe: bool,
    /// the query set's buffer and the query the draws count into
    occlusion: Option<(HalId, u32)>,
}

impl DynamicState {
    fn prepared(&self, mut draw: Draw, p: &RenderPipelineEntry, b: &DrawBinds, base_vertex: i32, inst_range: Option<[u32; 2]>) -> PreparedDraw {
        if self.wireframe { draw.flags |= Draw::WIREFRAME; }
        draw.scissor = self.scissor;
        draw.bounds = [f32::NAN; 4];
        draw.ubufs = [b.ubufs[0], b.ubufs[1], b.ubufs[2], b.ubufs[3]];
        let mut ext = build_draw_ext(
            b, self.blend_color, self.stencil_ref, self.vp_override, self.depth_range, base_vertex,
        );
        if let Some((set, query)) = self.occlusion {
            let e = ext.get_or_insert_with(DrawExt::default);
            e.flags |= draw_ext_flags::HAS_OCCLUSION_QUERY;
            (e.occlusion_set, e.occlusion_query) = (set, query);
        }
        let depth_range_word = p.layout.as_ref().and_then(|l| l.depth_range_word);
        PreparedDraw { draw, ext, inst_range, binds: b.clone(), depth_range_word }
    }
}
