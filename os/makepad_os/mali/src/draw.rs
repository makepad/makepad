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

/// Locations of the serialized jobs for linking the chain and reading fault diagnostics.
#[derive(Default)]
pub struct MaliFrameDescScratch {
    pub vt_jobs: Vec<(u64, u32)>,
}

/// CPU-side bump allocator building Midgard descriptors into a single L1-cached shadow buffer,
/// uploaded to GPU DMA memory in ONE contiguous transfer (1 barrier instead of ~1,200!).
struct ShadowArena<'a> {
    buf: &'a mut Vec<u8>,
    base_va: u64,
}

impl<'a> ShadowArena<'a> {
    fn new(buf: &'a mut Vec<u8>, base_va: u64) -> Self {
        buf.clear();
        Self { buf, base_va }
    }

    fn alloc_bytes(&mut self, bytes: &[u8], align: usize) -> Result<(usize, u64), MaliError> {
        let aligned = (self.buf.len() + align - 1) & !(align - 1);
        let end = aligned.checked_add(bytes.len()).ok_or(MaliError::OutOfMemory)?;
        self.buf.resize(aligned, 0);
        self.buf.extend_from_slice(bytes);
        debug_assert_eq!(self.buf.len(), end);
        Ok((aligned, self.base_va + aligned as u64))
    }

    fn reserve(&mut self, len: usize, align: usize) -> Result<(usize, u64), MaliError> {
        let aligned = (self.buf.len() + align - 1) & !(align - 1);
        let end = aligned.checked_add(len).ok_or(MaliError::OutOfMemory)?;
        self.buf.resize(end, 0);
        Ok((aligned, self.base_va + aligned as u64))
    }

    fn patch(&mut self, off: usize, bytes: &[u8]) {
        self.buf[off..off + bytes.len()].copy_from_slice(bytes);
    }
}

impl<M: Mmio, A: GpuAlloc> MaliDevice<M, A> {
    /// Ensure `[pa, pa + len)` is identity-mapped in AS0; returns `true` if a new mapping was added.
    pub fn ensure_fb_mapped(&mut self, pa: u64, len: usize) -> Result<bool, MaliError> {
        if self.scratch.mapped_fbs.iter().any(|&(p, l)| p == pa && l >= len) {
            return Ok(false);
        }
        // Map framebuffer GPU-cached (`AS_MEMATTR[1] = 0x88`); JS0's `CFG_END_FLUSH_CLEAN_INVALIDATE`
        // flushes Mali's 256 KiB L2 back to DRAM before `JOB_IRQ_DONE` so VOPL scans fresh pixels.
        self.mmu.map_range_identity(&mut self.alloc, pa, len, MapFlags::GPU_CACHED_RW)?;
        self.scratch.mapped_fbs.retain(|&(p, _)| p != pa);
        self.scratch.mapped_fbs.push((pa, len));
        Ok(true)
    }

    /// Ensure a persistent scratch GPU buffer holds at least `min_bytes`; returns `(buf, newly_mapped)`.
    fn ensure_scratch_buf(
        alloc: &mut A,
        mmu: &mut crate::mmu::MaliMmu,
        slot: &mut Option<GpuBuf>,
        min_bytes: usize,
    ) -> Result<(GpuBuf, bool), MaliError> {
        if let Some(b) = *slot {
            if b.len >= min_bytes {
                return Ok((b, false));
            }
            alloc.free_gpu(b);
            *slot = None;
        }
        let target = min_bytes.max(PAGE_SIZE).next_multiple_of(PAGE_SIZE);
        let b = alloc.alloc_gpu(target, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        if let Err(e) = mmu.map_buf_identity(alloc, &b, MapFlags::GPU_CACHED_RW) {
            alloc.free_gpu(b);
            return Err(e);
        }
        *slot = Some(b);
        Ok((b, true))
    }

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

        let mut need_flush = self.ensure_fb_mapped(fb_pa, fb_bytes)?;
        let (desc_buf, grew) = Self::ensure_scratch_buf(
            &mut self.alloc,
            &mut self.mmu,
            &mut self.scratch.clear_buf,
            PAGE_SIZE * 8,
        )?;
        need_flush |= grew;
        if need_flush {
            self.mmu.flush_as(&self.mmio, clock, self.as_nr, 0, crate::mmu::MAX_GPU_VA, false)?;
        }

        let mut mfbd = Mfbd::new(width as u16, height as u16, MidgardTiler::disabled());
        let rt = MfbdColorTarget::new_linear(fb_pa, stride_bytes, format, Some(clear_rgba));

        let mut shadow = core::mem::take(&mut self.scratch.desc_shadow);
        let mut arena = ShadowArena::new(&mut shadow, desc_buf.pa);
        let (mfbd_off, mfbd_va) = arena.reserve(Mfbd::SIZE, DESC_ALIGN)?;
        let (_, _rt_va) = arena.alloc_bytes(&rt.to_bytes(), DESC_ALIGN)?;
        let mut tls_desc = [0u8; 64];
        tls_desc[4..8].copy_from_slice(&Mfbd::SHARED_WORKGROUP_COUNT.to_le_bytes());
        let (_, tls_va) = arena.alloc_bytes(&tls_desc, DESC_ALIGN)?;
        let sample_locs = [0x88u8; 64];
        let (_, sample_locs_va) = arena.alloc_bytes(&sample_locs, DESC_ALIGN)?;
        mfbd.tls_base = tls_va;
        mfbd.sample_locations = sample_locs_va;
        mfbd.tiler.polygon_list_size = 4096;
        mfbd.tiler.polygon_list = desc_buf.pa + 0x1000;
        mfbd.tiler.polygon_list_body = desc_buf.pa + 0x1800;
        mfbd.tiler.heap_start = desc_buf.pa + 0x2000;
        mfbd.tiler.heap_end = desc_buf.pa + 0x6000;
        arena.patch(mfbd_off, &mfbd.to_bytes());
        let tagged_fbd = tag_mfbd_ptr(mfbd_va, 1, false);

        let frag_job = FragmentJob::new(1, width, height, tagged_fbd);
        let (frag_off, frag_va) = arena.alloc_bytes(&frag_job.to_bytes(), DESC_ALIGN)?;
        self.alloc.write_buf(&desc_buf, 0, &shadow);
        self.scratch.desc_shadow = shadow;

        self.submit_chain(clock, JS_FRAGMENT, frag_va, Some((&desc_buf, frag_off)))
    }

    /// Submit a complete hardware-accelerated Midgard render pass:
    /// `VERTEX -> TILER` chain on `JS1`, followed by `FRAGMENT` on `JS0`, targeting a linear
    /// framebuffer via Midgard v5 `MFBD`. Reuses persistent scratch buffers so steady-state
    /// frames perform zero DMA allocs, zero LPAE updates, and zero MMU flushes.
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
        self.submit_frame_iter(clock, fb_pa, width, height, stride_bytes, format, clear_rgba, draws.iter().copied())
    }

    /// Build descriptors directly from borrowed draw data in the caller's packet pools.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_frame_iter<'a>(
        &mut self,
        clock: &impl Clock,
        fb_pa: u64,
        width: u32,
        height: u32,
        stride_bytes: u32,
        format: ColorTargetFormat,
        clear_rgba: Option<[f32; 4]>,
        draws: impl ExactSizeIterator<Item = MaliDrawCall<'a>> + Clone,
    ) -> Result<(), MaliError> {
        if draws.len() == 0 {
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

        let t_start = clock.now_ns();
        let mut need_flush = self.ensure_fb_mapped(fb_pa, fb_bytes)?;

        // Persistent polygon list (header + 4 MiB body on hardware, falling back to 1 MiB in tiny mock pools)
        // + 8 MiB tiler heap (falling back to 1 MiB in tiny mock pools).
        let hierarchy_mask = MidgardTiler::HIERARCHY_DEFAULT;
        let poly_header_bytes = MidgardTiler::polygon_list_header_bytes(width, height, hierarchy_mask).max(0x800);
        let poly_big = ((poly_header_bytes as usize) + 4 * 1024 * 1024).next_multiple_of(PAGE_SIZE);
        let poly_small = ((poly_header_bytes as usize) + 1024 * 1024).next_multiple_of(PAGE_SIZE);
        let (poly_buf, g1) = Self::ensure_scratch_buf(
            &mut self.alloc,
            &mut self.mmu,
            &mut self.scratch.poly_buf,
            poly_big,
        )
        .or_else(|_| {
            Self::ensure_scratch_buf(
                &mut self.alloc,
                &mut self.mmu,
                &mut self.scratch.poly_buf,
                poly_small,
            )
        })?;
        let poly_total_bytes = poly_buf.len;
        need_flush |= g1;
        // Zero ONLY the polygon list header (+ 4 KiB head of body) in one transfer so stale tile
        // pointers from the prior frame are cleared without touching 4 MiB of DRAM!
        let header_clear = ((poly_header_bytes as usize) + PAGE_SIZE).min(poly_buf.len);
        let mut shadow = core::mem::take(&mut self.scratch.desc_shadow);
        shadow.clear();
        shadow.resize(header_clear, 0);
        self.alloc.write_buf(&poly_buf, 0, &shadow);

        let (heap_buf, g2) = Self::ensure_scratch_buf(
            &mut self.alloc,
            &mut self.mmu,
            &mut self.scratch.heap_buf,
            8 * 1024 * 1024,
        )
        .or_else(|_| {
            Self::ensure_scratch_buf(
                &mut self.alloc,
                &mut self.mmu,
                &mut self.scratch.heap_buf,
                1024 * 1024,
            )
        })?;
        need_flush |= g2;

        // Compute total varying memory required across all draws (using `next_power_of_two`
        // whenever instanced so hardware `(inst * (1 << v_shift) + v)` never exceeds `AttributeBuffer.size`!).
        let mut vary_bytes: usize = 0;
        for d in draws.clone() {
            let inst = d.instance_count.max(1) as usize;
            let stride_v = if inst > 1 {
                d.vertex_count.max(1).next_power_of_two() as usize
            } else {
                d.vertex_count.max(1) as usize
            };
            let total_verts = stride_v.saturating_mul(inst).max(1);
            let pos_bytes = (total_verts * 16).next_multiple_of(64);
            let gen_bytes = (total_verts * d.varying_stride as usize).next_multiple_of(64);
            vary_bytes = vary_bytes.saturating_add(pos_bytes).saturating_add(gen_bytes);
        }
        let vary_want = vary_bytes.max(512 * 1024).next_power_of_two();
        let (vary_buf, g3) = Self::ensure_scratch_buf(
            &mut self.alloc,
            &mut self.mmu,
            &mut self.scratch.vary_buf,
            vary_want,
        )?;
        need_flush |= g3;

        // Persistent descriptor arena: generous ~2.5 KiB per draw plus MFBD + FragmentJob.
        let desc_want = (draws.len() * 2560 + 8192).max(64 * 1024).next_power_of_two();
        let (desc_buf, g4) = Self::ensure_scratch_buf(
            &mut self.alloc,
            &mut self.mmu,
            &mut self.scratch.desc_buf,
            desc_want,
        )?;
        need_flush |= g4;

        if need_flush {
            self.mmu.flush_as(&self.mmio, clock, self.as_nr, 0, crate::mmu::MAX_GPU_VA, true)?;
        }

        // Build ALL descriptors in L1-cached CPU `shadow`, then upload ONCE!
        let mut arena = ShadowArena::new(&mut shadow, desc_buf.pa);
        let mut vary_cursor: usize = 0;

        // Emit shared MFBD + ColorTarget + TLS + sample locations.
        let tiler = MidgardTiler {
            polygon_list_size: poly_total_bytes as u32,
            hierarchy_mask,
            flags: 0,
            polygon_list: poly_buf.pa,
            polygon_list_body: poly_buf.pa + poly_header_bytes as u64,
            heap_start: heap_buf.pa,
            heap_end: heap_buf.pa + heap_buf.len as u64,
            weights: [0; 8],
        };
        let mut mfbd = Mfbd::new(width as u16, height as u16, tiler);
        let rt = MfbdColorTarget::new_linear(fb_pa, stride_bytes, format, clear_rgba);

        let (mfbd_off, mfbd_va) = arena.reserve(Mfbd::SIZE, DESC_ALIGN)?;
        let (_, _rt_va) = arena.alloc_bytes(&rt.to_bytes(), DESC_ALIGN)?;
        let mut tls_desc = [0u8; 64];
        tls_desc[4..8].copy_from_slice(&Mfbd::SHARED_WORKGROUP_COUNT.to_le_bytes());
        let (_, tls_va) = arena.alloc_bytes(&tls_desc, DESC_ALIGN)?;
        let sample_locs = [0x88u8; 64];
        let (_, sample_locs_va) = arena.alloc_bytes(&sample_locs, DESC_ALIGN)?;
        mfbd.tls_base = tls_va;
        mfbd.sample_locations = sample_locs_va;
        arena.patch(mfbd_off, &mfbd.to_bytes());
        let tagged_fbd = tag_mfbd_ptr(mfbd_va, 1, false);

        // Pre-build each draw's Vertex + Tiler jobs and link them into one JS1 chain.
        let vt_jobs = &mut self.scratch.descriptors.vt_jobs;
        vt_jobs.clear();
        vt_jobs.reserve(draws.len() * 2);

        for (i, d) in draws.enumerate() {
            let job_idx_v = (i * 2 + 1) as u16;
            let job_idx_t = (i * 2 + 2) as u16;
            let inst = d.instance_count.max(1);
            let stride_v = if inst > 1 {
                d.vertex_count.max(1).next_power_of_two()
            } else {
                d.vertex_count.max(1)
            };
            let total_verts = stride_v.saturating_mul(inst).max(1);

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

            let vp = d.viewport.unwrap_or_else(|| Viewport::fullscreen(width as u16, height as u16));
            let (_, vp_va) = arena.alloc_bytes(&vp.to_bytes(), 32)?;

            let attr_buf_va = if d.attributes.is_empty() {
                0
            } else {
                let (off, va) = arena.reserve(d.attributes.len() * AttributeBuffer::SIZE, 16)?;
                for (k, a) in d.attributes.iter().enumerate() {
                    arena.patch(off + k * AttributeBuffer::SIZE, &a.to_bytes());
                }
                va
            };
            let attr_meta_va = if d.attribute_meta.is_empty() {
                0
            } else {
                let (off, va) = arena.reserve(d.attribute_meta.len() * AttributeMeta::SIZE, 8)?;
                for (k, m) in d.attribute_meta.iter().enumerate() {
                    arena.patch(off + k * AttributeMeta::SIZE, &m.to_bytes());
                }
                va
            };

            let vary_buf_count = if gen_size > 0 { 2 } else { 1 };
            let (vb_off, vary_bufs_va) = arena.reserve(vary_buf_count * AttributeBuffer::SIZE, 16)?;
            arena.patch(vb_off, &AttributeBuffer::linear(pos_va, 16, total_verts * 16).to_bytes());
            if gen_size > 0 {
                arena.patch(
                    vb_off + AttributeBuffer::SIZE,
                    &AttributeBuffer::linear(gen_va, d.varying_stride, total_verts * d.varying_stride).to_bytes(),
                );
            }

            let (vm_off, vary_meta_va) = arena.reserve((1 + d.varying_meta.len()) * AttributeMeta::SIZE, 8)?;
            arena.patch(
                vm_off,
                &AttributeMeta::new(0, MaliFormat::Rgba32F, crate::desc::swizzle::RGBA, 0).to_bytes(),
            );
            for (k, m) in d.varying_meta.iter().enumerate() {
                arena.patch(vm_off + (1 + k) * AttributeMeta::SIZE, &m.to_bytes());
            }

            let textures_va = if d.textures.is_empty() {
                0
            } else {
                let mut ptrs = [0u64; 16];
                let n = d.textures.len().min(ptrs.len());
                for (k, tex) in d.textures[..n].iter().enumerate() {
                    let (_, t_va) = arena.alloc_bytes(&tex.to_bytes(), 64)?;
                    ptrs[k] = t_va;
                }
                let (pt_off, pt_va) = arena.reserve(n * 8, 64)?;
                for (k, &p) in ptrs[..n].iter().enumerate() {
                    arena.patch(pt_off + k * 8, &p.to_le_bytes());
                }
                pt_va
            };

            let samplers_va = if d.samplers.is_empty() {
                0
            } else {
                let (off, va) = arena.reserve(d.samplers.len() * Sampler::SIZE, 32)?;
                for (k, s) in d.samplers.iter().enumerate() {
                    arena.patch(off + k * Sampler::SIZE, &s.to_bytes());
                }
                va
            };

            let ubos_va = if d.ubos.is_empty() {
                0
            } else {
                let (off, va) = arena.reserve(d.ubos.len() * 8, 8)?;
                for (k, &(uva, sz)) in d.ubos.iter().enumerate() {
                    arena.patch(off + k * 8, &encode_ubo_entry(uva, sz).to_le_bytes());
                }
                va
            };

            let mut vs_rsd = RendererStateDescriptor::new(
                d.vertex_shader.code_va,
                d.vertex_shader.first_tag,
                d.vertex_shader.work_reg_count,
                d.vertex_shader.uniform_reg_count,
            );
            vs_rsd.sampler_count = d.samplers.len() as u16;
            vs_rsd.texture_count = d.textures.len() as u16;
            vs_rsd.attribute_count = d.attribute_meta.len() as u16;
            vs_rsd.varying_count = (1 + d.varying_meta.len()) as u16;
            vs_rsd.uniform_buffer_count = d.ubos.len() as u8;
            let (_, vs_rsd_va) = arena.alloc_bytes(&vs_rsd.to_bytes(), DESC_ALIGN * 2)?;

            let mut fs_rsd = RendererStateDescriptor::new(
                d.fragment_shader.code_va,
                d.fragment_shader.first_tag,
                d.fragment_shader.work_reg_count,
                d.fragment_shader.uniform_reg_count,
            );
            fs_rsd.is_fragment = true;
            fs_rsd.sampler_count = d.samplers.len() as u16;
            fs_rsd.texture_count = d.textures.len() as u16;
            fs_rsd.attribute_count = (1 + d.varying_meta.len()) as u16;
            fs_rsd.varying_count = (1 + d.varying_meta.len()) as u16;
            fs_rsd.uniform_buffer_count = d.ubos.len() as u8;
            fs_rsd.uses_discard = d.fragment_shader.uses_discard;
            fs_rsd.reads_fragcoord = d.fragment_shader.reads_fragcoord;
            fs_rsd.blend = BlendDescriptor::new(d.blend);
            let (_, fs_rsd_va) = arena.alloc_bytes(&fs_rsd.to_bytes(), DESC_ALIGN * 2)?;

            let (index_array, index_type, index_count) = match d.index_buf {
                Some((va, ty, count)) => (va, ty, count),
                None => (0, IndexType::None, d.vertex_count),
            };

            let inst = d.instance_count.max(1);
            let padded_v = crate::desc::padded_vertex_count(d.vertex_count.max(1));
            let inst_bits = if inst > 1 {
                (u32::from(crate::desc::pack_padded_u8(padded_v)) << 16)
                    | (u32::from(crate::desc::pack_padded_u8(padded_v)) << 24)
            } else {
                0
            };

            let vs_prefix = VertexTilerPrefix::new(
                d.vertex_count,
                inst,
                DrawMode::None,
                IndexType::None,
                d.vertex_count,
            );
            let vs_payload = DrawPayload {
                gl_enables: DrawPayload::GL_POSITION_VARYING | inst_bits,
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
                fbd: tls_va,
                textures: textures_va,
                samplers: samplers_va,
                uniform_buffers: ubos_va,
                primitive_size: 1.0,
            };
            let mut vs_job = VertexTilerJob::vertex(job_idx_v, vs_prefix, vs_payload);
            vs_job.header.enable_texture_mapper = !d.textures.is_empty();

            let tiler_inv_verts = d.vertex_count.max(index_count);
            let tiler_prefix = VertexTilerPrefix::new(
                tiler_inv_verts,
                inst,
                d.draw_mode,
                index_type,
                index_count,
            );
            let tiler_payload = DrawPayload {
                gl_enables: DrawPayload::GL_POSITION_VARYING | inst_bits,
                draw_start: d.draw_start,
                index_array,
                position_varying: pos_va,
                uniforms: d.push_uniforms_va,
                shader_rsd: fs_rsd_va,
                // PROVEN T50: Midgard Tiler reads fragment varyings from job+0x80/0x88 (attributes/attribute_meta)!
                attributes: vary_bufs_va,
                attribute_meta: vary_meta_va,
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
            if i > 0 {
                // Chain each tiler job on the previous tiler job (`dep2`) to preserve strict draw
                // order WITHOUT `barrier = true` draining all 4 shader cores between every draw!
                tiler_job.header.dep2 = (i * 2) as u16;
            }
            // Enable T-pipe on all Fragment/Tiler jobs so both texture sampling AND hardware dFdx/dFdy run!
            tiler_job.header.enable_texture_mapper = true;

            for job in [vs_job, tiler_job] {
                let (off, va) = arena.alloc_bytes(&job.to_bytes(), DESC_ALIGN)?;
                if let Some(&(_, prev_off)) = vt_jobs.last() {
                    // Midgard JobHeader.next_job at byte 0x18.
                    arena.patch(prev_off as usize + 0x18, &va.to_le_bytes());
                }
                vt_jobs.push((va, u32::try_from(off).map_err(|_| MaliError::OutOfMemory)?));
            }
        }

        // Emit JS0 (Fragment) job into the same descriptor buffer BEFORE our single upload!
        let mut frag_job = FragmentJob::new(1, width, height, tagged_fbd);
        frag_job.header.invalidate_cache = true;
        let (frag_off, frag_va) = arena.alloc_bytes(&frag_job.to_bytes(), DESC_ALIGN)?;

        // Guard against descriptor buffer overflow (grow cleanly if a giant pass exceeded estimate).
        if shadow.len() > desc_buf.len {
            self.scratch.desc_shadow = shadow;
            return Err(MaliError::OutOfMemory);
        }
        // Single DMA write + barrier for the entire frame's descriptors!
        self.alloc.write_buf(&desc_buf, 0, &shadow);
        self.scratch.desc_shadow = shadow;
        let t_desc = clock.now_ns();
        self.last_desc_ns = t_desc.wrapping_sub(t_start);

        // Submit JS1 (Vertex + Tiler) chain and wait for completion.
        let (first_va, first_off) = vt_jobs[0];
        let c0 = self.mmio.r64(crate::regs::gpu::CYCLE_COUNT_LO);
        if let Err(mut err) = self.submit_chain(clock, JS_VERTEX_TILER, first_va, Some((&desc_buf, first_off as usize))) {
            // Find the exact job in the JS1 chain whose written-back exception_status faulted.
            if let MaliError::JobFault(ref mut fi) = err {
                for &(va, off) in &self.scratch.descriptors.vt_jobs {
                    let mut hdr_bytes = [0u8; crate::desc::JobHeader::SIZE];
                    self.alloc.read_buf(&desc_buf, off as usize, &mut hdr_bytes);
                    if let Some(h) = crate::desc::JobHeader::from_bytes(&hdr_bytes) {
                        if crate::regs::JsStatus::from_raw(h.exception_status).is_fault() {
                            fi.job_exception_status = h.exception_status;
                            fi.job_fault_pointer = if h.fault_pointer != 0 { h.fault_pointer } else { va };
                            break;
                        }
                    }
                }
            }
            return Err(err);
        }
        let c1 = self.mmio.r64(crate::regs::gpu::CYCLE_COUNT_LO);
        let t_js1 = clock.now_ns();
        self.last_js1_ns = t_js1.wrapping_sub(t_desc);
        self.last_js1_cycles = c1.wrapping_sub(c0);

        // Clean/invalidate L2 between JS1 and JS0 so fragment units see fresh tiler/varying data.
        let _ = self.clean_invalidate_caches(clock);
        let t_flush = clock.now_ns();
        self.last_flush_ns = t_flush.wrapping_sub(t_js1);

        // Submit JS0 (Fragment) job and wait for completion.
        let c2 = self.mmio.r64(crate::regs::gpu::CYCLE_COUNT_LO);
        let res = self.submit_chain(clock, JS_FRAGMENT, frag_va, Some((&desc_buf, frag_off)));
        let c3 = self.mmio.r64(crate::regs::gpu::CYCLE_COUNT_LO);
        let t_js0 = clock.now_ns();
        self.last_js0_ns = t_js0.wrapping_sub(t_flush);
        self.last_js0_cycles = c3.wrapping_sub(c2);
        res
    }

    /// Minimal `JOB_TYPE_NULL` probe on `JS1` verifying Job Slot 1 submission works cleanly.
    pub fn probe_null_js1(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let buf = self.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        if let Err(e) = self.map_identity_and_flush(clock, buf.pa, buf.len, MapFlags::DMA_RW) {
            self.alloc.free_gpu(buf);
            return Err(e);
        }
        let hdr = crate::desc::JobHeader::new(crate::desc::JobType::Null, 1);
        self.alloc.write_buf(&buf, 0, &hdr.to_bytes());
        let res = self.submit_chain(clock, JS_VERTEX_TILER, buf.pa, Some((&buf, 0)));
        if !matches!(res, Err(MaliError::GpuHung(_))) {
            self.alloc.free_gpu(buf);
        }
        res
    }
}
