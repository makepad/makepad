//! High-level Mali-T860 frame submission: `submit_clear` (MFBD fragment clear) and
//! `submit_frame` (VERTEX -> TILER -> FRAGMENT Midgard job chain with RSD, Blend, Attributes,
//! Varyings, Uniforms, Textures, Samplers, and Viewport).

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::desc::{
    encode_ubo_entry, tag_mfbd_ptr, AttributeBuffer, AttributeMeta, BlendDescriptor, BlendMode,
    ColorTargetFormat, DrawMode, DrawPayload, FragmentJob, IndexType, MaliFormat, Mfbd,
    MfbdColorTarget, MidgardTiler, RendererStateDescriptor, Sampler, Texture2d, VertexTilerJob,
    VertexTilerPrefix, Viewport, DESC_ALIGN,
};
use crate::jm::MaliDevice;
use crate::mmu::{MapFlags, PAGE_SIZE};
use crate::regs::{JS_FRAGMENT, JS_VERTEX_TILER};
use crate::{GpuAlloc, GpuBuf, MaliError};

/// Compiled Midgard shader stage binary uploaded into GPU memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaliStageCode {
    /// 16-byte aligned GPU VA of the uploaded Midgard instruction stream.
    pub code_va: u64,
    /// First 4-bit Midgard bundle tag (`0x3=TEX, 0x5=LDST, 0x8..0xB=ALU_4..16`).
    pub first_tag: u8,
    /// Number of 128-bit vec4 work registers (`1..=16`).
    pub work_reg_count: u8,
    /// Number of 128-bit vec4 push-uniform registers (`0..=8`).
    pub uniform_reg_count: u8,
    pub uses_discard: bool,
    pub reads_fragcoord: bool,
}

/// Complete description of one Mali-T860 draw call within a render pass.
#[derive(Clone, Copy, Debug)]
pub struct MaliDrawCall<'a> {
    pub vertex_shader: MaliStageCode,
    pub fragment_shader: MaliStageCode,
    pub draw_mode: DrawMode,
    pub vertex_count: u32,
    pub instance_count: u32,
    pub draw_start: u32,
    /// Optional index buffer `(gpu_va, index_type, index_count)`.
    pub index_buf: Option<(u64, IndexType, u32)>,
    /// Vertex and instance attribute buffers (stream 0 geometry, stream 1 instances, ...).
    pub attributes: &'a [AttributeBuffer],
    pub attribute_meta: &'a [AttributeMeta],
    /// Varying descriptors shared between vertex `ST_VARY` and fragment `LD_VARY` (excluding
    /// `gl_Position`, which has its own dedicated `position_varying` buffer).
    pub varying_meta: &'a [AttributeMeta],
    /// Byte stride per vertex of the generic varying buffer (0 if no generic varyings).
    pub varying_stride: u32,
    /// Push uniform block GPU VA (`r16..r23`), or `0` if none.
    pub push_uniforms_va: u64,
    /// Uniform buffer bindings `(256-byte-aligned gpu_va, size_bytes)`.
    pub ubos: &'a [(u64, usize)],
    /// Linear 2D textures sampled by this draw.
    pub textures: &'a [Texture2d],
    /// Samplers bound to this draw.
    pub samplers: &'a [Sampler],
    pub blend: BlendMode,
    /// Optional scissor/viewport override; defaults to fullscreen `(width, height)`.
    pub viewport: Option<Viewport>,
}

/// Bump allocator inside a single contiguous GPU descriptor buffer.
struct Arena {
    buf: GpuBuf,
    cursor: usize,
}

impl Arena {
    fn new(buf: GpuBuf) -> Self {
        Self { buf, cursor: 0 }
    }

    fn alloc_bytes<A: GpuAlloc>(
        &mut self,
        alloc: &mut A,
        bytes: &[u8],
        align: usize,
    ) -> Result<(usize, u64), MaliError> {
        let aligned = (self.cursor + align - 1) & !(align - 1);
        let end = aligned.checked_add(bytes.len()).ok_or(MaliError::OutOfMemory)?;
        if end > self.buf.len {
            return Err(MaliError::OutOfMemory);
        }
        alloc.write_buf(&self.buf, aligned, bytes);
        self.cursor = end;
        Ok((aligned, self.buf.pa + aligned as u64))
    }

    fn reserve(&mut self, len: usize, align: usize) -> Result<(usize, u64), MaliError> {
        let aligned = (self.cursor + align - 1) & !(align - 1);
        let end = aligned.checked_add(len).ok_or(MaliError::OutOfMemory)?;
        if end > self.buf.len {
            return Err(MaliError::OutOfMemory);
        }
        self.cursor = end;
        Ok((aligned, self.buf.pa + aligned as u64))
    }
}

impl<M: Mmio, A: GpuAlloc> MaliDevice<M, A> {
    /// Submit a hardware-accelerated clear pass (`JOB_TYPE_FRAGMENT` targeting a linear
    /// `BGRA8888`/`XRGB8888` framebuffer via Midgard v5 `MFBD`) on `JS0` and wait for `DONE`.
    pub fn submit_clear(
        &mut self,
        clock: &impl Clock,
        fb_pa: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: ColorTargetFormat,
        clear_rgba: [f32; 4],
    ) -> Result<(), MaliError> {
        if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
            return Err(MaliError::InvalidArg("invalid framebuffer dimensions"));
        }
        let fb_bytes = (stride_bytes as usize)
            .checked_mul(height as usize)
            .ok_or(MaliError::InvalidArg("framebuffer size overflow"))?;
        if fb_bytes == 0 {
            return Err(MaliError::InvalidArg("zero-size framebuffer"));
        }

        // Identity-map target framebuffer in AS0 so GPU fragment writeback hits scanout RAM.
        self.map_identity_and_flush(clock, fb_pa, fb_bytes, MapFlags::DMA_RW)?;

        // Allocate descriptor page for MFBD + ColorTarget + FragmentJob.
        let desc_buf = self.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        if let Err(e) = self.map_identity_and_flush(clock, desc_buf.pa, desc_buf.len, MapFlags::DMA_RW) {
            self.alloc.free_gpu(desc_buf);
            return Err(e);
        }

        let mfbd = Mfbd::new(width as u16, height as u16, MidgardTiler::disabled());
        let rt = MfbdColorTarget::new_linear(fb_pa, stride_bytes, format, Some(clear_rgba));

        let mut arena = Arena::new(desc_buf);
        let (_, mfbd_va) = arena.alloc_bytes(&mut self.alloc, &mfbd.to_bytes(), DESC_ALIGN)?;
        // ColorTarget immediately follows MFBD at offset +0x80 (64-byte aligned).
        let (_, _rt_va) = arena.alloc_bytes(&mut self.alloc, &rt.to_bytes(), DESC_ALIGN)?;
        let tagged_fbd = tag_mfbd_ptr(mfbd_va, 1, false);

        let frag_job = FragmentJob::new(1, width, height, tagged_fbd);
        let (frag_off, frag_va) = arena.alloc_bytes(&mut self.alloc, &frag_job.to_bytes(), DESC_ALIGN)?;

        let res = self.submit_chain(clock, JS_FRAGMENT, frag_va, Some((&desc_buf, frag_off)));
        self.alloc.free_gpu(desc_buf);
        res
    }

    /// Submit a complete hardware-accelerated Midgard render pass:
    /// `VERTEX -> TILER` chain on `JS1`, followed by `FRAGMENT` on `JS0`, targeting a linear
    /// framebuffer via Midgard v5 `MFBD`.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_frame(
        &mut self,
        clock: &impl Clock,
        fb_pa: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: ColorTargetFormat,
        clear_rgba: Option<[f32; 4]>,
        draws: &[MaliDrawCall<'_>],
    ) -> Result<(), MaliError> {
        if draws.is_empty() {
            let color = clear_rgba.unwrap_or([0.0, 0.0, 0.0, 1.0]);
            return self.submit_clear(clock, fb_pa, width, height, stride_bytes, format, color);
        }
        if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
            return Err(MaliError::InvalidArg("invalid framebuffer dimensions"));
        }
        let fb_bytes = (stride_bytes as usize)
            .checked_mul(height as usize)
            .ok_or(MaliError::InvalidArg("framebuffer size overflow"))?;
        if fb_bytes == 0 {
            return Err(MaliError::InvalidArg("zero-size framebuffer"));
        }

        // 1. Identity-map framebuffer.
        self.mmu.map_range_identity(&mut self.alloc, fb_pa, fb_bytes, MapFlags::DMA_RW)?;

        // 2. Allocate temporary buffers: tiler polygon list + heap, varying pool, descriptor arena.
        let mut temp_bufs: Vec<GpuBuf> = Vec::new();
        let res = self.submit_frame_inner(
            clock,
            fb_pa,
            width,
            height,
            stride_bytes,
            format,
            clear_rgba,
            draws,
            &mut temp_bufs,
        );
        for b in temp_bufs {
            self.alloc.free_gpu(b);
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_frame_inner(
        &mut self,
        clock: &impl Clock,
        fb_pa: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: ColorTargetFormat,
        clear_rgba: Option<[f32; 4]>,
        draws: &[MaliDrawCall<'_>],
        temp_bufs: &mut Vec<GpuBuf>,
    ) -> Result<(), MaliError> {
        // Polygon list buffer (header + body) + tiler heap.
        let hierarchy_mask = MidgardTiler::HIERARCHY_DEFAULT;
        let poly_header_bytes = MidgardTiler::polygon_list_header_bytes(width, height, hierarchy_mask).max(4096);
        let poly_total_bytes = (poly_header_bytes as usize) + 16 * 1024;
        let poly_buf = self
            .alloc
            .alloc_gpu(poly_total_bytes, PAGE_SIZE)
            .ok_or(MaliError::OutOfMemory)?;
        temp_bufs.push(poly_buf);
        self.mmu.map_buf_identity(&mut self.alloc, &poly_buf, MapFlags::DMA_RW)?;

        let heap_bytes = 64 * 1024;
        let heap_buf = self
            .alloc
            .alloc_gpu(heap_bytes, PAGE_SIZE)
            .ok_or(MaliError::OutOfMemory)?;
        temp_bufs.push(heap_buf);
        self.mmu.map_buf_identity(&mut self.alloc, &heap_buf, MapFlags::DMA_RW)?;

        // Compute total varying memory required across all draws (16 B per vertex for gl_Position
        // plus generic varying stride per vertex).
        let mut vary_bytes: usize = 0;
        for d in draws {
            let total_verts = (d.vertex_count as usize)
                .saturating_mul(d.instance_count.max(1) as usize)
                .max(1);
            let pos_bytes = (total_verts * 16).next_multiple_of(64);
            let gen_bytes = (total_verts * d.varying_stride as usize).next_multiple_of(64);
            vary_bytes = vary_bytes.saturating_add(pos_bytes).saturating_add(gen_bytes);
        }
        let vary_alloc_size = vary_bytes.max(PAGE_SIZE).next_multiple_of(PAGE_SIZE);
        let vary_buf = self
            .alloc
            .alloc_gpu(vary_alloc_size, PAGE_SIZE)
            .ok_or(MaliError::OutOfMemory)?;
        temp_bufs.push(vary_buf);
        self.mmu.map_buf_identity(&mut self.alloc, &vary_buf, MapFlags::DMA_RW)?;

        // Descriptor arena: ~1 KiB per draw plus MFBD + FragmentJob.
        let desc_alloc_size = (draws.len() * 1536 + 4096).next_multiple_of(PAGE_SIZE);
        let desc_buf = self
            .alloc
            .alloc_gpu(desc_alloc_size, PAGE_SIZE)
            .ok_or(MaliError::OutOfMemory)?;
        temp_bufs.push(desc_buf);
        self.mmu.map_buf_identity(&mut self.alloc, &desc_buf, MapFlags::DMA_RW)?;

        // Flush AS0 once for all newly mapped frame buffers.
        self.mmu.flush_as(&self.mmio, clock, self.as_nr, 0, crate::mmu::MAX_GPU_VA, false)?;

        let mut arena = Arena::new(desc_buf);
        let mut vary_cursor: usize = 0;

        // Emit shared MFBD + ColorTarget.
        let tiler = MidgardTiler {
            polygon_list_size: poly_total_bytes as u32,
            hierarchy_mask,
            flags: 0,
            polygon_list: poly_buf.pa,
            polygon_list_body: poly_buf.pa + poly_header_bytes as u64,
            heap_start: heap_buf.pa,
            heap_end: heap_buf.pa + heap_buf.len as u64,
            weights: [0; 6],
        };
        let mfbd = Mfbd::new(width as u16, height as u16, tiler);
        let rt = MfbdColorTarget::new_linear(fb_pa, stride_bytes, format, clear_rgba);

        let (_, mfbd_va) = arena.alloc_bytes(&mut self.alloc, &mfbd.to_bytes(), DESC_ALIGN)?;
        let (_, _rt_va) = arena.alloc_bytes(&mut self.alloc, &rt.to_bytes(), DESC_ALIGN)?;
        let tagged_fbd = tag_mfbd_ptr(mfbd_va, 1, false);

        // Pre-build each draw's Vertex + Tiler jobs and link them into one JS1 chain.
        let mut vt_jobs: Vec<(usize, u64, VertexTilerJob)> = Vec::with_capacity(draws.len() * 2);

        for (i, d) in draws.iter().enumerate() {
            let job_idx_v = (i * 2 + 1) as u16;
            let job_idx_t = (i * 2 + 2) as u16;
            let total_verts = d.vertex_count.max(1).saturating_mul(d.instance_count.max(1));

            // Allocate position_varying and generic varying slices in vary_buf.
            let pos_size = (total_verts as usize * 16).next_multiple_of(64);
            let pos_va = vary_buf.pa + vary_cursor as u64;
            vary_cursor += pos_size;

            let gen_size = (total_verts as usize * d.varying_stride as usize).next_multiple_of(64);
            let gen_va = if gen_size > 0 {
                let va = vary_buf.pa + vary_cursor as u64;
                vary_cursor += gen_size;
                va
            } else {
                0
            };

            // Viewport descriptor.
            let vp = d.viewport.unwrap_or_else(|| Viewport::fullscreen(width as u16, height as u16));
            let (_, vp_va) = arena.alloc_bytes(&mut self.alloc, &vp.to_bytes(), 32)?;

            // Attribute buffers & metadata.
            let attr_buf_va = if d.attributes.is_empty() {
                0
            } else {
                let mut raw = Vec::with_capacity(d.attributes.len() * AttributeBuffer::SIZE);
                for a in d.attributes {
                    raw.extend_from_slice(&a.to_bytes());
                }
                arena.alloc_bytes(&mut self.alloc, &raw, 16)?.1
            };
            let attr_meta_va = if d.attribute_meta.is_empty() {
                0
            } else {
                let mut raw = Vec::with_capacity(d.attribute_meta.len() * AttributeMeta::SIZE);
                for m in d.attribute_meta {
                    raw.extend_from_slice(&m.to_bytes());
                }
                arena.alloc_bytes(&mut self.alloc, &raw, 8)?.1
            };

            // Varying buffers: slot 0 = position_varying (vec4f), slot 1 = generic varyings.
            let mut vary_bufs = Vec::with_capacity(2 * AttributeBuffer::SIZE);
            vary_bufs.extend_from_slice(
                &AttributeBuffer::linear(pos_va, 16, total_verts * 16).to_bytes(),
            );
            if gen_size > 0 {
                vary_bufs.extend_from_slice(
                    &AttributeBuffer::linear(gen_va, d.varying_stride, total_verts * d.varying_stride)
                        .to_bytes(),
                );
            }
            let (_, vary_bufs_va) = arena.alloc_bytes(&mut self.alloc, &vary_bufs, 16)?;

            // Vertex varying metadata: slot 0 is gl_Position (RGBA32F @ offset 0 of buffer 0),
            // followed by generic varyings referencing buffer 1.
            let mut vs_vary_meta_bytes =
                Vec::with_capacity((1 + d.varying_meta.len()) * AttributeMeta::SIZE);
            vs_vary_meta_bytes.extend_from_slice(
                &AttributeMeta::new(0, MaliFormat::Rgba32F, crate::desc::swizzle::RGBA, 0).to_bytes(),
            );
            for m in d.varying_meta {
                vs_vary_meta_bytes.extend_from_slice(&m.to_bytes());
            }
            let (_, vary_meta_va) = arena.alloc_bytes(&mut self.alloc, &vs_vary_meta_bytes, 8)?;

            // Textures (Midgard uses an indirect array of u64 pointers to Texture2d descriptors).
            let textures_va = if d.textures.is_empty() {
                0
            } else {
                let mut ptr_table = Vec::with_capacity(d.textures.len() * 8);
                for tex in d.textures {
                    let (_, t_va) = arena.alloc_bytes(&mut self.alloc, &tex.to_bytes(), 64)?;
                    ptr_table.extend_from_slice(&t_va.to_le_bytes());
                }
                arena.alloc_bytes(&mut self.alloc, &ptr_table, 64)?.1
            };

            // Samplers.
            let samplers_va = if d.samplers.is_empty() {
                0
            } else {
                let mut raw = Vec::with_capacity(d.samplers.len() * Sampler::SIZE);
                for s in d.samplers {
                    raw.extend_from_slice(&s.to_bytes());
                }
                arena.alloc_bytes(&mut self.alloc, &raw, 32)?.1
            };

            // Uniform buffers.
            let ubos_va = if d.ubos.is_empty() {
                0
            } else {
                let mut raw = Vec::with_capacity(d.ubos.len() * 8);
                for &(va, sz) in d.ubos {
                    raw.extend_from_slice(&encode_ubo_entry(va, sz).to_le_bytes());
                }
                arena.alloc_bytes(&mut self.alloc, &raw, 8)?.1
            };

            // Vertex RSD & Fragment RSD.
            let mut vs_rsd = RendererStateDescriptor::new(
                d.vertex_shader.code_va,
                d.vertex_shader.first_tag,
                d.vertex_shader.work_reg_count,
                d.vertex_shader.uniform_reg_count,
            );
            vs_rsd.attribute_count = d.attribute_meta.len() as u16;
            vs_rsd.varying_count = (1 + d.varying_meta.len()) as u16;
            vs_rsd.uniform_buffer_count = d.ubos.len() as u8;
            let (_, vs_rsd_va) = arena.alloc_bytes(&mut self.alloc, &vs_rsd.to_bytes(), DESC_ALIGN)?;

            let mut fs_rsd = RendererStateDescriptor::new(
                d.fragment_shader.code_va,
                d.fragment_shader.first_tag,
                d.fragment_shader.work_reg_count,
                d.fragment_shader.uniform_reg_count,
            );
            fs_rsd.sampler_count = d.samplers.len() as u16;
            fs_rsd.texture_count = d.textures.len() as u16;
            fs_rsd.varying_count = (1 + d.varying_meta.len()) as u16;
            fs_rsd.uniform_buffer_count = d.ubos.len() as u8;
            fs_rsd.uses_discard = d.fragment_shader.uses_discard;
            fs_rsd.reads_fragcoord = d.fragment_shader.reads_fragcoord;
            fs_rsd.blend = BlendDescriptor::new(d.blend);
            let (_, fs_rsd_va) = arena.alloc_bytes(&mut self.alloc, &fs_rsd.to_bytes(), DESC_ALIGN)?;

            let (index_array, index_type, index_count) = match d.index_buf {
                Some((va, ty, count)) => (va, ty, count),
                None => (0, IndexType::None, d.vertex_count),
            };

            let vs_prefix = VertexTilerPrefix::new(
                d.vertex_count,
                d.instance_count.max(1),
                DrawMode::None,
                IndexType::None,
                d.vertex_count,
            );
            let vs_payload = DrawPayload {
                gl_enables: DrawPayload::GL_POSITION_VARYING,
                draw_start: d.draw_start,
                index_array: 0,
                position_varying: pos_va,
                uniforms: d.push_uniforms_va,
                shader_rsd: vs_rsd_va,
                attributes: attr_buf_va,
                attribute_meta: attr_meta_va,
                varyings: vary_bufs_va,
                varying_meta: vary_meta_va,
                viewport: vp_va,
                occlusion_query: 0,
                fbd: 0,
                textures: 0,
                samplers: 0,
                uniform_buffers: ubos_va,
                primitive_size: 1.0,
            };
            let vs_job = VertexTilerJob::vertex(job_idx_v, vs_prefix, vs_payload);

            let tiler_prefix = VertexTilerPrefix::new(
                d.vertex_count,
                d.instance_count.max(1),
                d.draw_mode,
                index_type,
                index_count,
            );
            let tiler_payload = DrawPayload {
                gl_enables: DrawPayload::GL_FRONT_FACE_CCW | DrawPayload::GL_POSITION_VARYING,
                draw_start: d.draw_start,
                index_array,
                position_varying: pos_va,
                uniforms: d.push_uniforms_va,
                shader_rsd: fs_rsd_va,
                attributes: 0,
                attribute_meta: 0,
                varyings: vary_bufs_va,
                varying_meta: vary_meta_va,
                viewport: vp_va,
                occlusion_query: 0,
                fbd: tagged_fbd,
                textures: textures_va,
                samplers: samplers_va,
                uniform_buffers: ubos_va,
                primitive_size: 1.0,
            };
            let mut tiler_job = VertexTilerJob::tiler(job_idx_t, job_idx_v, tiler_prefix, tiler_payload);
            tiler_job.header.enable_texture_mapper = !d.textures.is_empty();

            let (vs_off, vs_va) = arena.reserve(VertexTilerJob::SIZE, DESC_ALIGN)?;
            let (t_off, t_va) = arena.reserve(VertexTilerJob::SIZE, DESC_ALIGN)?;
            vt_jobs.push((vs_off, vs_va, vs_job));
            vt_jobs.push((t_off, t_va, tiler_job));
        }

        // Link `next_job` pointers across the entire JS1 Vertex+Tiler chain and write to RAM.
        for idx in 0..vt_jobs.len() {
            let next_va = if idx + 1 < vt_jobs.len() { vt_jobs[idx + 1].1 } else { 0 };
            vt_jobs[idx].2.header.next_job = next_va;
            let (off, _, job) = &vt_jobs[idx];
            self.alloc.write_buf(&desc_buf, *off, &job.to_bytes());
        }

        // Submit JS1 (Vertex + Tiler) chain and wait for completion.
        let (first_off, first_va, _) = vt_jobs[0];
        self.submit_chain(clock, JS_VERTEX_TILER, first_va, Some((&desc_buf, first_off)))?;

        // Emit and submit JS0 (Fragment) job referencing the shared MFBD.
        let mut frag_job = FragmentJob::new(1, width, height, tagged_fbd);
        frag_job.header.invalidate_cache = true;
        let (frag_off, frag_va) = arena.alloc_bytes(&mut self.alloc, &frag_job.to_bytes(), DESC_ALIGN)?;
        self.submit_chain(clock, JS_FRAGMENT, frag_va, Some((&desc_buf, frag_off)))
    }
}
