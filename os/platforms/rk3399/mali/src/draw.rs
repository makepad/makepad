//! High-level Mali-T860 frame submission: `submit_clear` (MFBD fragment clear) and
//! `submit_frame` (VERTEX -> TILER -> FRAGMENT Midgard job chain with RSD, Blend, Attributes,
//! Varyings, Uniforms, Textures, Samplers, and Viewport).

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::desc::{
    encode_ubo_entry, tag_mfbd_ptr, AttributeBuffer, AttributeMeta, BlendDescriptor, BlendMode,
    ColorTargetFormat, DrawMode, DrawPayload, FragmentJob, IndexType, MaliFormat, Mfbd,
    MfbdColorTarget, MidgardTiler, RasterState, RendererStateDescriptor, Sampler, Texture2d, VertexTilerJob,
    VertexTilerPrefix, Viewport, DESC_ALIGN,
};
use crate::jm::{FrameScratch, MaliDevice, PassInfo};
use crate::mmu::{MapFlags, PAGE_SIZE};
use crate::regs::JS_VERTEX_TILER;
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

impl MaliDrawCall<'_> {
    /// Midgard packs both invocation dimensions into 32 bits. Attribute
    /// buffer sizes are also 32-bit, even when the CPU uses 64-bit usize.
    fn varying_sizes(&self) -> Result<(u32, u32), MaliError> {
        let overflow = MaliError::InvalidArg("draw exceeds Midgard descriptor fields");
        let inst = self.instance_count.max(1);
        let vertices = self.vertex_count.max(1);
        let stride = if inst > 1 {
            let indices = self.index_buf.map_or(0, |(_, _, count)| count);
            let bits = 32 - (indices.max(vertices) - 1).leading_zeros();
            if bits + (32 - (inst - 1).leading_zeros()) > 32 {
                return Err(overflow);
            }
            vertices.checked_next_power_of_two().ok_or(overflow)?
        } else {
            vertices
        };
        let total = stride.checked_mul(inst).ok_or(overflow)?;
        Ok((total.checked_mul(16).ok_or(overflow)?, total.checked_mul(self.varying_stride).ok_or(overflow)?))
    }
}

/// Linear attachments for one MFBD. The hardware has two bits for the
/// additional render target count and one blend record per colour target.
#[derive(Clone, Copy, Debug)]
pub struct PassTargets<'a> {
    pub color: MfbdColorTarget,
    pub extra_colors: &'a [MfbdColorTarget],
    pub clear_depth: f32,
    pub clear_stencil: u8,
}

impl<'a> PassTargets<'a> {
    pub fn single(color: MfbdColorTarget) -> Self {
        Self { color, extra_colors: &[], clear_depth: 1.0, clear_stencil: 0 }
    }

    fn colors(&self) -> impl Iterator<Item = &MfbdColorTarget> {
        core::iter::once(&self.color).chain(self.extra_colors.iter())
    }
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
        let aligned = self.buf.len().checked_next_multiple_of(align).ok_or(MaliError::OutOfMemory)?;
        let end = aligned.checked_add(bytes.len()).ok_or(MaliError::OutOfMemory)?;
        self.buf.try_reserve(end - self.buf.len()).map_err(|_| MaliError::OutOfMemory)?;
        self.buf.resize(aligned, 0);
        self.buf.extend_from_slice(bytes);
        debug_assert_eq!(self.buf.len(), end);
        Ok((aligned, self.base_va + aligned as u64))
    }

    fn reserve(&mut self, len: usize, align: usize) -> Result<(usize, u64), MaliError> {
        let aligned = self.buf.len().checked_next_multiple_of(align).ok_or(MaliError::OutOfMemory)?;
        let end = aligned.checked_add(len).ok_or(MaliError::OutOfMemory)?;
        self.buf.try_reserve(end - self.buf.len()).map_err(|_| MaliError::OutOfMemory)?;
        self.buf.resize(end, 0);
        Ok((aligned, self.base_va + aligned as u64))
    }

    fn framebuffer(&mut self, mut mfbd: Mfbd, targets: PassTargets<'_>) -> Result<(u64, u64), MaliError> {
        let (off, va) = self.reserve(Mfbd::SIZE, DESC_ALIGN)?;
        mfbd.rt_count = 1 + targets.extra_colors.len() as u8;
        mfbd.clear_depth = targets.clear_depth;
        mfbd.clear_stencil = targets.clear_stencil;
        for color in targets.colors() {
            self.alloc_bytes(&color.to_bytes(), DESC_ALIGN)?;
        }
        let mut tls = [0u8; 64];
        tls[4..8].copy_from_slice(&Mfbd::SHARED_WORKGROUP_COUNT.to_le_bytes());
        mfbd.tls_base = self.alloc_bytes(&tls, DESC_ALIGN)?.1;
        mfbd.sample_locations = self.alloc_bytes(&[0x88; 64], DESC_ALIGN)?.1;
        self.patch(off, &mfbd.to_bytes());
        Ok((tag_mfbd_ptr(va, mfbd.rt_count, mfbd.has_zs_crc_ext), mfbd.tls_base))
    }

    fn patch(&mut self, off: usize, bytes: &[u8]) {
        self.buf[off..off + bytes.len()].copy_from_slice(bytes);
    }
}

impl<M: Mmio, A: GpuAlloc> MaliDevice<M, A> {
    /// Scanout occupies the DMA32 identity aperture. Other render targets
    /// already have a GPU mapping installed by the resource owner.
    pub fn ensure_fb_mapped(&mut self, va: u64, len: usize) -> Result<bool, MaliError> {
        if self.mapped_fbs.get(&va).is_some_and(|&n| n >= len) {
            return Ok(false);
        }
        if va.saturating_add(len as u64) > crate::mmu::PAGED_BASE {
            return Err(MaliError::InvalidArg("unmapped framebuffer VA"));
        }
        self.mmu.map_range_identity(&mut self.alloc, va, len, MapFlags::GPU_CACHED_RW)?;
        self.mapped_fbs.insert(va, len);
        Ok(true)
    }

    /// Resize only between jobs. An unsuccessful flush leaves the old
    /// buffer on the retirement list and prevents a new submission.
    fn ensure_scratch_buf(
        &mut self,
        clock: &impl Clock,
        slot: fn(&mut FrameScratch) -> &mut Option<GpuBuf>,
        min_bytes: usize,
        fallback: Option<usize>,
    ) -> Result<GpuBuf, MaliError> {
        if let Some(b) = *slot(&mut self.scratch) {
            if b.len >= fallback.unwrap_or(min_bytes) {
                return Ok(b);
            }
            *slot(&mut self.scratch) = None;
            self.release(clock, b)?;
        }
        let target = min_bytes.max(PAGE_SIZE).checked_next_multiple_of(PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        let b = self.alloc.alloc_pages(target)
            .or_else(|| self.alloc.alloc_pages(fallback?))
            .ok_or(MaliError::OutOfMemory)?;
        if let Err(e) = self.mmu.map_buf(&mut self.alloc, &b, MapFlags::GPU_CACHED_RW) {
            self.release(clock, b)?;
            return Err(e);
        }
        *slot(&mut self.scratch) = Some(b);
        Ok(b)
    }

    fn map_targets(&mut self, width: u32, height: u32, targets: PassTargets<'_>) -> Result<(), MaliError> {
        if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
            return Err(MaliError::InvalidArg("invalid framebuffer dimensions"));
        }
        if targets.extra_colors.len() > 3 {
            return Err(MaliError::InvalidArg("too many Midgard render targets"));
        }
        for color in targets.colors() {
            let stride = color.framebuffer_stride;
            if stride < width * 4 || stride & 15 != 0 {
                return Err(MaliError::InvalidArg("invalid color attachment stride"));
            }
            let bytes = (stride as usize).checked_mul(height as usize)
                .ok_or(MaliError::InvalidArg("framebuffer size overflow"))?;
            self.ensure_fb_mapped(color.framebuffer, bytes)?;
        }
        Ok(())
    }

    /// Submit a hardware-accelerated clear pass (a fragment job targeting a linear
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
        let color = MfbdColorTarget::new_linear(fb_pa, stride_bytes, format, Some(clear_rgba));
        self.enqueue_clear(clock, width, height, PassTargets::single(color))?;
        self.finish_frame(clock)
    }

    pub fn enqueue_clear(
        &mut self,
        clock: &impl Clock,
        width: u32,
        height: u32,
        targets: PassTargets<'_>,
    ) -> Result<(), MaliError> {
        self.reclaim(clock)?;
        self.map_targets(width, height, targets)?;
        self.begin_pass(clock)?;
        let t_start = clock.now_ns();
        let desc_buf = self.ensure_scratch_buf(clock, |s| &mut s.clear_buf, PAGE_SIZE * 8, None)?;
        self.flush_mappings(clock)?;

        let mut mfbd = Mfbd::new(width as u16, height as u16, MidgardTiler::disabled());

        let mut shadow = core::mem::take(&mut self.scratch.desc_shadow);
        let mut arena = ShadowArena::new(&mut shadow, desc_buf.gpu_va());
        mfbd.tiler.polygon_list_size = 4096;
        mfbd.tiler.polygon_list = desc_buf.gpu_va() + 0x1000;
        mfbd.tiler.polygon_list_body = desc_buf.gpu_va() + 0x1800;
        mfbd.tiler.heap_start = desc_buf.gpu_va() + 0x2000;
        mfbd.tiler.heap_end = desc_buf.gpu_va() + 0x6000;
        let (tagged_fbd, _) = arena.framebuffer(mfbd, targets)?;

        let frag_job = FragmentJob::new(1, width, height, tagged_fbd);
        let (frag_off, frag_va) = arena.alloc_bytes(&frag_job.to_bytes(), DESC_ALIGN)?;
        self.alloc.write_buf(&desc_buf, 0, &shadow);
        self.scratch.desc_shadow = shadow;

        self.enqueue_chains(clock, None, desc_buf, frag_va, frag_off, clock.now_ns().wrapping_sub(t_start))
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
        let color = MfbdColorTarget::new_linear(fb_pa, stride_bytes, format, clear_rgba);
        self.enqueue_pass_iter(clock, width, height, PassTargets::single(color),
            draws.map(|draw| (draw, RasterState::default())))?;
        self.finish_frame(clock)
    }

    /// Enqueue draws in order, preserving the packet's borrowed resource spans.
    pub fn enqueue_pass_iter<'a>(
        &mut self,
        clock: &impl Clock,
        width: u32,
        height: u32,
        targets: PassTargets<'_>,
        draws: impl ExactSizeIterator<Item = (MaliDrawCall<'a>, RasterState)> + Clone,
    ) -> Result<(), MaliError> {
        if draws.len() == 0 {
            if targets.colors().any(|rt| rt.clear_enable) {
                return self.enqueue_clear(clock, width, height, targets);
            }
            return Ok(());
        }
        let draw_count = draws.len();
        if draw_count > usize::from(u16::MAX) / 2 {
            return Err(MaliError::InvalidArg("too many jobs for a Midgard chain"));
        }
        let mut vary_bytes = 0usize;
        for (d, _) in draws.clone() {
            if d.attributes.len() > usize::from(u16::MAX)
                || d.attribute_meta.len() > usize::from(u16::MAX)
                || d.varying_meta.len() >= usize::from(u16::MAX)
                || d.samplers.len() > usize::from(u16::MAX)
                || d.textures.len() > usize::from(u16::MAX)
                || d.ubos.len() > usize::from(u8::MAX)
            {
                return Err(MaliError::InvalidArg("draw binding count overflow"));
            }
            let (pos, generic) = d.varying_sizes()?;
            for size in [pos, generic] {
                vary_bytes = vary_bytes.checked_add(size as usize)
                    .and_then(|n| n.checked_next_multiple_of(64))
                    .ok_or(MaliError::OutOfMemory)?;
            }
        }
        let vary_want = vary_bytes.max(512 * 1024).checked_next_power_of_two().ok_or(MaliError::OutOfMemory)?;
        self.reclaim(clock)?;
        self.map_targets(width, height, targets)?;
        self.begin_pass(clock)?;
        let t_start = clock.now_ns();

        // Persistent polygon list: header + body, 4 MiB or whatever this framebuffer's bins need
        // if that is more. A buffer kept from a smaller framebuffer is reused only if it holds them.
        // + 8 MiB tiler heap (falling back to 1 MiB in tiny mock pools).
        let hierarchy_mask = MidgardTiler::HIERARCHY_DEFAULT;
        let poly_header_bytes = MidgardTiler::polygon_list_header_bytes(width, height, hierarchy_mask).max(0x800);
        let poly_body_bytes = MidgardTiler::polygon_list_body_bytes(width, height, hierarchy_mask);
        let poly_min = (poly_header_bytes as usize + poly_body_bytes as usize).next_multiple_of(PAGE_SIZE);
        let poly_want = poly_min.max(poly_header_bytes as usize + 4 * 1024 * 1024);
        let poly_buf = self.ensure_scratch_buf(clock, |s| &mut s.poly_buf, poly_want, Some(poly_min))?;
        let poly_total_bytes = poly_buf.len;
        // Zero ONLY the polygon list header (+ 4 KiB head of body) in one transfer so stale tile
        // pointers from the prior frame are cleared without touching 4 MiB of DRAM!
        let header_clear = ((poly_header_bytes as usize) + PAGE_SIZE).min(poly_buf.len);
        let mut shadow = core::mem::take(&mut self.scratch.desc_shadow);
        shadow.clear();
        shadow.try_reserve(header_clear).map_err(|_| MaliError::OutOfMemory)?;
        shadow.resize(header_clear, 0);
        self.alloc.write_buf(&poly_buf, 0, &shadow);

        let heap_buf = self.ensure_scratch_buf(clock, |s| &mut s.heap_buf, 8 * 1024 * 1024, Some(1024 * 1024))?;
        let vary_buf = self.ensure_scratch_buf(clock, |s| &mut s.vary_buf, vary_want, None)?;

        // The hardware job-index limit bounds this estimate.
        let desc_want = (draw_count * 2560 + 8192).max(64 * 1024).next_power_of_two();
        let desc_buf = self.ensure_scratch_buf(clock, |s| &mut s.desc_buf, desc_want, None)?;
        self.flush_mappings(clock)?;

        // Build ALL descriptors in L1-cached CPU `shadow`, then upload ONCE!
        let mut arena = ShadowArena::new(&mut shadow, desc_buf.gpu_va());
        let mut vary_cursor: usize = 0;

        // Emit shared MFBD + ColorTarget + TLS + sample locations.
        let tiler = MidgardTiler {
            polygon_list_size: poly_total_bytes as u32,
            hierarchy_mask,
            flags: 0,
            polygon_list: poly_buf.gpu_va(),
            polygon_list_body: poly_buf.gpu_va() + poly_header_bytes as u64,
            heap_start: heap_buf.gpu_va(),
            heap_end: heap_buf.gpu_va() + heap_buf.len as u64,
            weights: [0; 8],
        };
        let pass = PassInfo {
            desc_va: desc_buf.gpu_va(), size: [width, height], stride_bytes: targets.color.framebuffer_stride,
            hierarchy_mask, polygon_header: poly_header_bytes, polygon_body: poly_body_bytes,
            polygon_list_size: tiler.polygon_list_size,
        };
        let mfbd = Mfbd::new(width as u16, height as u16, tiler);
        let (tagged_fbd, tls_va) = arena.framebuffer(mfbd, targets)?;

        // Pre-build each draw's Vertex + Tiler jobs and link them into one JS1 chain.
        let vt_jobs = &mut self.scratch.descriptors.vt_jobs;
        vt_jobs.clear();
        vt_jobs.try_reserve(draw_count * 2).map_err(|_| MaliError::OutOfMemory)?;

        for (i, (d, raster)) in draws.enumerate() {
            if i >= draw_count {
                return Err(MaliError::InvalidArg("draw iterator changed length"));
            }
            let job_idx_v = (i * 2 + 1) as u16;
            let job_idx_t = (i * 2 + 2) as u16;
            let (pos_size, gen_size) = d.varying_sizes()?;
            let pos_va = vary_buf.gpu_va() + vary_cursor as u64;
            vary_cursor = (vary_cursor + pos_size as usize).next_multiple_of(64);
            let gen_va = if gen_size == 0 { 0 } else { vary_buf.gpu_va() + vary_cursor as u64 };
            vary_cursor = (vary_cursor + gen_size as usize).next_multiple_of(64);
            if vary_cursor > vary_buf.len {
                return Err(MaliError::InvalidArg("draw exceeds varying arena"));
            }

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
            arena.patch(vb_off, &AttributeBuffer::linear(pos_va, 16, pos_size).to_bytes());
            if gen_size > 0 {
                arena.patch(
                    vb_off + AttributeBuffer::SIZE,
                    &AttributeBuffer::linear(gen_va, d.varying_stride, gen_size).to_bytes(),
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
                let (pt_off, pt_va) = arena.reserve(d.textures.len() * 8, 64)?;
                for (k, tex) in d.textures.iter().enumerate() {
                    let (_, t_va) = arena.alloc_bytes(&tex.to_bytes(), 64)?;
                    arena.patch(pt_off + k * 8, &t_va.to_le_bytes());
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
            let (_, fs_rsd_va) = arena.alloc_bytes(&fs_rsd.with_raster_state(raster), DESC_ALIGN * 2)?;
            // MKPMAL1 exports only RT0. Disable shader writes to clear-only attachments.
            for _ in targets.extra_colors {
                arena.alloc_bytes(&[0; BlendDescriptor::SIZE], BlendDescriptor::SIZE)?;
            }

            let (index_array, index_type, index_count) = match d.index_buf {
                Some((va, ty, count)) => (va, ty, count),
                None => (0, IndexType::None, d.vertex_count),
            };

            let inst = d.instance_count.max(1);
            let inst_bits = if inst > 1 {
                let shift = u32::from(crate::desc::instance_shift(d.vertex_count));
                (shift << 16) | (shift << 24)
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
                gl_enables: DrawPayload::GL_POSITION_VARYING | inst_bits | raster.face_flags(),
                draw_start: d.draw_start,
                index_array,
                position_varying: pos_va,
                uniforms: d.push_uniforms_va,
                shader_rsd: fs_rsd_va,
                // A tiler job reads its varyings through the attribute addresses
                // (`docs/hw-specs/rk3399-mali-t860-midgard.md` section 4.4).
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
            // Derivatives need the texture pipeline too, so every tiler job enables it (section 4.1).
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

        if vt_jobs.len() != draw_count * 2 {
            return Err(MaliError::InvalidArg("draw iterator changed length"));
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

        // JS1 end-clean and JS0 start-invalidate make tiler writes visible.
        let first = vt_jobs[0];
        self.enqueue_chains(clock, Some((first, pass)), desc_buf, frag_va, frag_off, self.last_desc_ns)
    }

    /// Minimal null job probe on `JS1` verifying Job Slot 1 submission works cleanly.
    pub fn probe_null_js1(&mut self, clock: &impl Clock) -> Result<(), MaliError> {
        let buf = self.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).ok_or(MaliError::OutOfMemory)?;
        if let Err(e) = self.map_identity_and_flush(clock, buf.pa, buf.len, MapFlags::DMA_RW) {
            self.release(clock, buf)?;
            return Err(e);
        }
        let hdr = crate::desc::JobHeader::new(crate::desc::JobType::Null, 1);
        self.alloc.write_buf(&buf, 0, &hdr.to_bytes());
        let res = self.submit_chain(clock, JS_VERTEX_TILER, buf.pa, Some((&buf, 0)));
        self.release(clock, buf)?;
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::{instance_shift, pack_invocations, AttrBufferMode};

    #[test]
    fn two_passes_overlap_without_global_cache_maintenance() {
        use crate::mock::{FakeClock, MockMaliHw};
        use crate::regs::{gpu, job, JS_FRAGMENT};

        let (hw, alloc) = MockMaliHw::new(32 << 20);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();
        let code = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        dev.map_identity_and_flush(&clock, code.pa, code.len, MapFlags::SHADER_RX).unwrap();
        let stage = MaliStageCode {
            code_va: code.pa, first_tag: 8, work_reg_count: 2, uniform_reg_count: 0,
            uses_discard: false, reads_fragcoord: false,
        };
        let draw = MaliDrawCall {
            vertex_shader: stage,
            fragment_shader: MaliStageCode { uses_discard: true, ..stage }, draw_mode: DrawMode::Triangles,
            vertex_count: 3, instance_count: 1, draw_start: 0, index_buf: None,
            attributes: &[], attribute_meta: &[], varying_meta: &[], varying_stride: 0,
            push_uniforms_va: 0, ubos: &[], textures: &[], samplers: &[],
            blend: BlendMode::Opaque, viewport: None,
        };
        let first = hw.writes().len();
        for depth_compare in [7, 3] {
            let fb = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
            let rt = MfbdColorTarget::new_linear(fb.pa, 64, ColorTargetFormat::Bgra8888Linear, Some([0.; 4]));
            dev.pass_id = u32::from(depth_compare);
            dev.enqueue_pass_iter(&clock, 16, 16, PassTargets::single(rt),
                core::iter::once((draw, RasterState { depth_compare, ..RasterState::default() }))).unwrap();
        }
        dev.pass_times = Some(Vec::new());
        // Both slot completions are still unacknowledged. Reusing the
        // first arena or draining JS0 before the next JS1 violates this.
        let both = job::irq_done(JS_VERTEX_TILER) | job::irq_done(JS_FRAGMENT);
        assert_eq!(hw.get_reg(job::JOB_IRQ_RAWSTAT) & both, both);
        // The first pass is done and the last one's fragment job is left running.
        assert_eq!(dev.finish_all_but_last(&clock), (Ok(()), Ok(())));
        assert_eq!(hw.get_reg(job::JOB_IRQ_RAWSTAT) & both, job::irq_done(JS_FRAGMENT));
        assert_eq!(dev.pass_times.as_ref().unwrap().iter().map(|t| t.id).collect::<Vec<_>>(), [7]);
        dev.finish_frame(&clock).unwrap();
        assert_eq!(hw.get_reg(job::JOB_IRQ_RAWSTAT) & both, 0);
        assert_eq!(dev.pass_times.as_ref().unwrap().iter().map(|t| t.id).collect::<Vec<_>>(), [7, 3]);
        let jobs = hw.executed_jobs();
        assert_eq!(jobs.len(), 6);
        assert_eq!(jobs[2].slot, JS_FRAGMENT);
        assert_eq!(jobs[3].slot, JS_VERTEX_TILER);
        // With and without a depth test, a discarding fragment stage reads the tilebuffer (bit 14, not 12).
        let ram = hw.ram();
        let ram = ram.lock().unwrap();
        for (tiler, depth_compare) in [(&jobs[1], 7), (&jobs[4], 3)] {
            assert_eq!(tiler.job_type, crate::desc::JobType::Tiler);
            let fs_rsd = ram.read_u64_pa(tiler.gpu_va + 0x78).unwrap();
            assert_eq!(ram.read_u32_pa(fs_rsd + 0x10), Some(0x0002_4000));
            assert_eq!(ram.read_u32_pa(fs_rsd + 0x20), Some(depth_compare << 24 | 0xffff));
        }
        assert_ne!(jobs[0].gpu_va, jobs[3].gpu_va);
        assert_ne!(jobs[2].gpu_va, jobs[5].gpu_va);
        assert!(!hw.writes()[first..].contains(&(gpu::GPU_COMMAND, gpu::CMD_CLEAN_INV_CACHES)));
    }

    /// Panel and desktop passes share the scratch polygon list: it must hold the bins of
    /// whichever framebuffer is drawn, also after a smaller one sized it.
    #[test]
    fn the_polygon_list_holds_every_bin_of_the_framebuffer() {
        use crate::mock::{FakeClock, MockMaliHw};

        let mask = MidgardTiler::HIERARCHY_DEFAULT;
        for (size, bins) in [([1024, 600], 3258), ([1280, 720], 4844), ([1708, 1080], 9749), ([1920, 1080], 10902), ([3840, 2160], 43301)] {
            let [w, h] = size;
            assert_eq!(MidgardTiler::bins(w, h, mask), bins);
            assert!(MidgardTiler::polygon_list_header_bytes(w, h, mask) >= bins * 8);
            assert_eq!(MidgardTiler::polygon_list_body_bytes(w, h, mask), (bins + 1) * 512);
            assert_eq!(bins * 512 > 4 << 20, w > 1280, "4 MiB holds the panel and 720p only");
        }
        assert_eq!(MidgardTiler::bins(1920, 1080, MidgardTiler::HIERARCHY_DISABLED), 0);

        let (hw, alloc) = MockMaliHw::new(112 << 20);
        let clock = FakeClock::default();
        let mut dev = MaliDevice::init(hw.clone(), &clock, alloc).unwrap();
        let code = dev.alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE).unwrap();
        dev.map_identity_and_flush(&clock, code.pa, code.len, MapFlags::SHADER_RX).unwrap();
        let fb = dev.alloc.alloc_gpu(3840 * 2160 * 4, PAGE_SIZE).unwrap();
        let stage = MaliStageCode {
            code_va: code.pa, first_tag: 8, work_reg_count: 2, uniform_reg_count: 0,
            uses_discard: false, reads_fragcoord: false,
        };
        let draw = MaliDrawCall {
            vertex_shader: stage, fragment_shader: stage, draw_mode: DrawMode::Triangles,
            vertex_count: 3, instance_count: 1, draw_start: 0, index_buf: None,
            attributes: &[], attribute_meta: &[], varying_meta: &[], varying_stride: 0,
            push_uniforms_va: 0, ubos: &[], textures: &[], samplers: &[],
            blend: BlendMode::Opaque, viewport: None,
        };
        for [w, h] in [[1024, 600], [1280, 720], [1708, 1080], [1024, 600], [1920, 1080], [3840, 2160]] {
            let stride = (w * 4u32).next_multiple_of(64);
            dev.submit_frame(&clock, fb.pa, w, h, stride, ColorTargetFormat::Bgra8888Linear, None, &[draw]).unwrap();
        }
        assert_eq!(hw.executed_jobs().len(), 6 * 3);

        // A fault names the job and the pass: the third draw's index buffer is not mapped.
        let bad = MaliDrawCall {
            index_buf: Some((0xDEAD_0000, IndexType::Uint16, 6)),
            viewport: Some(Viewport { scissor_min_x: 7, scissor_max_y: 99, ..Viewport::fullscreen(1708, 1080) }), ..draw
        };
        let err = dev.submit_frame(&clock, fb.pa, 1708, 1080, 6848, ColorTargetFormat::Bgra8888Linear, None, &[draw, draw, bad]).unwrap_err();
        let MaliError::JobFault(fault) = err else { panic!("expected a job fault, got {err:?}") };
        let (pass, job) = (fault.pass.unwrap(), fault.job.unwrap());
        assert_eq!((pass.size, pass.stride_bytes, pass.hierarchy_mask), ([1708, 1080], 6848, 0xFF));
        assert_eq!((pass.polygon_header, pass.polygon_body), (81920, 9750 * 512));
        assert!(pass.polygon_list_size >= pass.polygon_header + pass.polygon_body);
        assert_eq!((job.index, job.chain_len, job.job_type), (5, 6, crate::desc::JobType::Tiler));
        assert_eq!((job.va > pass.desc_va, job.fault_pointer, job.last_index), (true, 0xDEAD_0000, 5));
        assert_eq!(job.scissor, [7, 0, 1707, 99]);
        assert_eq!(fault.job_fault_pointer, job.fault_pointer);

        // A last pass that faults takes nothing from the finished image before it.
        for (d, w) in [(draw, 1280), (bad, 1708)] {
            let rt = MfbdColorTarget::new_linear(fb.pa, 6848, ColorTargetFormat::Bgra8888Linear, None);
            dev.enqueue_pass_iter(&clock, w, 720, PassTargets::single(rt), core::iter::once((d, RasterState::default()))).unwrap();
        }
        let (drawn, last) = dev.finish_all_but_last(&clock);
        assert!(drawn.is_ok() && matches!(last, Err(MaliError::JobFault(_))), "{drawn:?} {last:?}");
        dev.finish_frame(&clock).unwrap();
    }

    #[test]
    fn non_power_of_two_mesh_uses_one_consistent_instance_stride() {
        for n in [3u32, 4, 6, 9, 20, 32, 174, 255, 257] {
            let shift = instance_shift(n);
            let vertex = AttributeBuffer::modulus(0x1000, 8, 8 * n, shift);
            let instance = AttributeBuffer::instanced_pot(0x2000, 16, 16 * 9, shift);
            assert_eq!(vertex.mode, AttrBufferMode::Modulus);
            assert_eq!(instance.mode, AttrBufferMode::PotDivide);
            let (last, shifts, _) = pack_invocations(n, 9);
            assert_eq!((shifts >> 22) & 63, u32::from(shift));
            assert_eq!(last & ((1 << vertex.to_bytes()[7]) - 1), n - 1);
            assert_eq!(last >> instance.to_bytes()[7], 8);
        }
    }

    #[test]
    fn multiple_color_targets_are_contiguous_and_match_mfbd_tag() {
        let rgba = [1.0, 0.5, 0.0, 1.0];
        let a = MfbdColorTarget::new_linear(0x8000, 64, ColorTargetFormat::Rgba8888Linear, Some(rgba));
        let b = MfbdColorTarget::new_linear(0x9000, 64, ColorTargetFormat::Bgra8888Linear, Some(rgba));
        let mut bytes = Vec::new();
        let mut arena = ShadowArena::new(&mut bytes, 0x1000);
        let targets = PassTargets { color: a, extra_colors: &[b], clear_depth: 0.25, clear_stencil: 19 };
        let mfbd = Mfbd::new(16, 16, MidgardTiler::disabled());
        let (tagged, tls) = arena.framebuffer(mfbd, targets).unwrap();
        assert_eq!(tagged, 0x1005);
        assert_eq!(tls, 0x1100);
        assert_eq!(&bytes[0x2c..0x30], &0x0208_1000u32.to_le_bytes());
        assert_eq!(bytes[0x30], 19);
        assert_eq!(&bytes[0x34..0x38], &0.25f32.to_le_bytes());
        assert_eq!(&bytes[0x80..0xc0], &a.to_bytes());
        assert_eq!(&bytes[0xc0..0x100], &b.to_bytes());
        assert_eq!(&bytes[0xb0..0xb4], &[255, 128, 0, 255]);
        assert_eq!(&bytes[0xf0..0xf4], &[0, 128, 255, 255]);
    }

    #[test]
    fn depth_compare_bias_sample_mask_and_cull_are_per_draw() {
        let state = RasterState {
            front_ccw: true, cull_back: true, depth_compare: 4, depth_bias: [1., -2., 0.5],
            sample_mask: 1, color_mask: 5, ..RasterState::default()
        };
        let rsd = RendererStateDescriptor::new(0x8000, 8, 1, 0);
        let words = rsd.with_raster_state(state);
        assert_eq!(state.face_flags(), 0xa0);
        assert_eq!(&words[0x18..0x1c], &(-2.0f32).to_le_bytes());
        assert_eq!(&words[0x20..0x24], &0x0400_0001u32.to_le_bytes());
        assert_eq!(words[0x4b] >> 4, 5);
        assert_eq!(&rsd.to_bytes()[0x20..0x24], &0x0700_ffffu32.to_le_bytes());
    }

    #[test]
    fn discard_reads_the_tilebuffer_whatever_the_depth_compare() {
        let mut rsd = RendererStateDescriptor::new(0x8000, 8, 1, 0);
        rsd.is_fragment = true;
        for (uses_discard, depth_compare, word4) in [
            (false, 7, 0x0001_8400u32), // force early-z | forward pixel kill
            (false, 3, 0x0001_8400),
            (true, 7, 0x0001_4000), // reads tilebuffer
            (true, 3, 0x0001_4000),
        ] {
            rsd.uses_discard = uses_discard;
            let words = rsd.with_raster_state(RasterState { depth_compare, ..RasterState::default() });
            assert_eq!(words[0x10..0x14], word4.to_le_bytes(), "discard {uses_discard}, compare {depth_compare}");
        }
    }
}
