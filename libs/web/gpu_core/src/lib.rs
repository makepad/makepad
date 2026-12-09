#![forbid(unsafe_code)]

//! Safe HAL-backed 3D GPU core (`HalGpuBackend` / `HalGpuDevice`) implementing
//! `makepad_web_types::{GpuBackend, GpuDevice}` with mandatory zero-initialization,
//! O(N/256) index validation, generation-cached VAO repacking, per-origin VRAM & context
//! quotas, 3-slot zero-copy canvas swapchain export, and IPC wire framing.

pub mod bind_layout;
pub mod bind_state;
pub mod buffer;
pub mod compute_pass;
pub mod hal_session;
pub mod ipc_stub;
pub mod pipeline;
pub mod probe;
pub mod quota;
pub mod swapchain;
pub mod texture;
pub mod texture_copy;
pub mod vertex_repack;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use makepad_hal::types::{format as hal_fmt, readback, Id as HalId, TextureCopyParams};
use makepad_shader::shader_backend::ShaderBackend;
use makepad_web_gpu_shader::{
    compile_webgl_program, compile_wgsl_module, ShaderCompileLimits, ShaderTargetDialect,
};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuBackend, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCanvasSurface,
    GpuColorAttachment, GpuCommand, GpuComputePassCmd, GpuComputePipelineDesc,
    GpuComputePipelineId, GpuDepthStencilAttachment, GpuDevice, GpuDeviceEvent, GpuDeviceId,
    GpuError, GpuLimits, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId,
    GpuServiceStats, GpuShaderId, GpuSurfaceId, GpuTexDataLayout, GpuTextureCopyEndpoint,
    GpuTextureCopyOp, GpuTextureDesc, GpuTextureDimension, GpuTextureId, GpuTextureWriteDst, ReadbackTarget,
    SanitizedAdapterInfo, Web3dApi, WebGlProgramCompileReq, WebGlProgramReflection,
    WgslModuleReflection,
};

pub use hal_session::HalBackendMode;
pub use pipeline::{PrecompiledComputeShader, PrecompiledRenderShader};
pub use probe::{ComputePassProbe, RenderPassProbe};
pub use quota::QuotaTracker;
pub use vertex_repack::{RepackOutput, VaoRepackCache};

use bind_state::ViewCharge;
use buffer::{map_buffer_kind, BufferEntry};
use compute_pass::{prepare_compute_pass, run_compute_segments};
use hal_session::{HalHost, HalSession};
use pipeline::{
    build_hal_compute_pipeline, build_hal_render_pipeline, check_workgroup_limits, hal_dialect_to_shader_target,
    vertex_layout_signature, ComputePipelineEntry, RenderPipelineEntry, ShaderEntry, WgslShader,
};
use probe::{with_probes, SharedProbes};
use swapchain::CanvasSwapchain;
use texture::{
    build_render_pass_desc, copy_texture_to_texture, ensure_texture_subresource_initialized,
    estimate_texture_bytes, map_texture_format, map_texture_usage, mip_extent, unpack_texture_slice,
    validate_texture_size, TextureEntry,
};
use texture_copy::{check_readback, readback_subresource};

/// Default HAL shader dialect selected for the current host target.
pub const fn default_shader_dialect() -> ShaderTargetDialect {
    #[cfg(target_vendor = "apple")]
    {
        ShaderTargetDialect::Msl
    }
    #[cfg(target_os = "windows")]
    {
        ShaderTargetDialect::Hlsl
    }
    #[cfg(not(any(target_vendor = "apple", windows)))]
    {
        ShaderTargetDialect::SpirV
    }
}

/// Default `makepad-shader` backend corresponding to [`default_shader_dialect`].
pub const fn default_shader_backend() -> ShaderBackend {
    match default_shader_dialect() {
        ShaderTargetDialect::Msl => ShaderBackend::Metal,
        ShaderTargetDialect::Hlsl => ShaderBackend::Hlsl,
        ShaderTargetDialect::GlslEs300 | ShaderTargetDialect::SpirV => ShaderBackend::Glsl,
    }
}

/// Sentinel HAL handle value used before a resource is bound to a HAL session.
pub const UNBOUND_HAL_ID: HalId = HalId::NONE;

/// Process-wide safe HAL-backed 3D GPU service implementing [`GpuBackend`].
#[derive(Clone)]
pub struct HalGpuBackend {
    host: Arc<HalHost>,
    quota: QuotaTracker,
    limits: GpuLimits,
    shader_limits: ShaderCompileLimits,
    probes: SharedProbes,
}

impl Default for HalGpuBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl HalGpuBackend {
    pub fn new() -> Self {
        Self::with_mode_and_limits(HalBackendMode::Auto, GpuLimits::DEFAULT)
    }

    pub fn new_headless() -> Self {
        Self::with_mode_and_limits(HalBackendMode::Headless, GpuLimits::DEFAULT)
    }

    pub fn with_limits(limits: GpuLimits) -> Self {
        Self::with_mode_and_limits(HalBackendMode::Auto, limits)
    }

    pub fn with_mode_and_limits(mode: HalBackendMode, limits: GpuLimits) -> Self {
        Self {
            host: Arc::new(HalHost::new(mode)),
            quota: QuotaTracker::new(),
            limits,
            shader_limits: ShaderCompileLimits::DEFAULT,
            probes: SharedProbes::default(),
        }
    }

    /// What the most recent render pass of this backend's devices bound.
    pub fn last_render_pass(&self) -> Option<RenderPassProbe> {
        with_probes(&self.probes, |p| p.render.clone())
    }

    /// What the most recent compute pass of this backend's devices bound.
    pub fn last_compute_pass(&self) -> Option<ComputePassProbe> {
        with_probes(&self.probes, |p| p.compute.clone())
    }

    pub fn backend_name(&self) -> &'static str {
        self.host.backend_name()
    }

    pub fn hal_dialect(&self) -> u32 {
        self.host.dialect()
    }

    pub fn shader_limits(&self) -> ShaderCompileLimits {
        self.shader_limits
    }

    /// Creates a concrete [`HalGpuDevice`] (useful for tests that register precompiled shaders).
    pub fn create_hal_device(
        &self,
        origin: &str,
        _api: Web3dApi,
    ) -> Result<HalGpuDevice, GpuError> {
        let session = self.host.open_session()?;
        let (device_id, shared_lost) = self.quota.register_device(origin, self.limits);
        Ok(HalGpuDevice {
            id: device_id,
            origin: origin.to_string(),
            limits: self.limits,
            shader_limits: self.shader_limits,
            quota: self.quota.clone(),
            shared_lost,
            cached_lost: None,
            session,
            next_id: 1,
            surfaces: HashMap::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            shaders: HashMap::new(),
            render_pipelines: HashMap::new(),
            compute_pipelines: HashMap::new(),
            vao_cache: VaoRepackCache::new(),
            pending_events: Vec::new(),
            surface_vram_bytes: 0,
            buffer_vram_bytes: 0,
            texture_vram_bytes: 0,
            draws_this_submit: 0,
            dispatches_this_submit: 0,
            probes: self.probes.clone(),
        })
    }
}

impl GpuBackend for HalGpuBackend {
    fn adapter_info(&self) -> SanitizedAdapterInfo {
        SanitizedAdapterInfo::DEFAULT
    }

    fn limits(&self) -> GpuLimits {
        self.limits
    }

    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError> {
        Ok(Box::new(self.create_hal_device(origin, api)?))
    }

    fn destroy_origin(&self, origin: &str) {
        self.quota.destroy_origin(origin);
    }

    fn stats_snapshot(&self) -> GpuServiceStats {
        self.quota.stats_snapshot(self.host.backend_name())
    }
}

/// One isolated, security-hardened WebGL/WebGPU logical device backed by a dedicated HAL session.
pub struct HalGpuDevice {
    id: GpuDeviceId,
    origin: String,
    limits: GpuLimits,
    shader_limits: ShaderCompileLimits,
    quota: QuotaTracker,
    shared_lost: Arc<Mutex<Option<String>>>,
    cached_lost: Option<String>,
    session: HalSession,
    next_id: u64,
    surfaces: HashMap<GpuSurfaceId, CanvasSwapchain>,
    buffers: HashMap<GpuBufferId, BufferEntry>,
    textures: HashMap<GpuTextureId, TextureEntry>,
    shaders: HashMap<GpuShaderId, ShaderEntry>,
    render_pipelines: HashMap<GpuRenderPipelineId, RenderPipelineEntry>,
    compute_pipelines: HashMap<GpuComputePipelineId, ComputePipelineEntry>,
    vao_cache: VaoRepackCache,
    pending_events: Vec<GpuDeviceEvent>,
    surface_vram_bytes: u64,
    buffer_vram_bytes: u64,
    texture_vram_bytes: u64,
    draws_this_submit: u32,
    dispatches_this_submit: u32,
    probes: SharedProbes,
}

impl HalGpuDevice {
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn hal_dialect(&self) -> u32 {
        self.session.info().dialect
    }

    pub fn is_headless(&self) -> bool {
        self.session.is_headless()
    }

    pub fn vao_cache(&self) -> &VaoRepackCache {
        &self.vao_cache
    }

    /// What this backend's most recent render pass bound (see [`RenderPassProbe`]).
    pub fn last_render_pass(&self) -> Option<RenderPassProbe> {
        with_probes(&self.probes, |p| p.render.clone())
    }

    /// What this backend's most recent compute pass bound (see [`ComputePassProbe`]).
    pub fn last_compute_pass(&self) -> Option<ComputePassProbe> {
        with_probes(&self.probes, |p| p.compute.clone())
    }

    /// Reads `len` bytes at `offset` of a HAL buffer of this device (a buffer, or a view a
    /// pass bound, as a probe names it).
    pub fn read_hal_buffer(&mut self, id: HalId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> {
        self.sync_lost()?;
        self.session.flush();
        self.session.read_buffer(id, offset, len)
    }

    pub fn register_precompiled_render_shader(
        &mut self,
        shader: PrecompiledRenderShader,
    ) -> Result<GpuShaderId, GpuError> {
        self.sync_lost()?;
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, ShaderEntry::PrecompiledRender(shader));
        Ok(id)
    }

    pub fn register_precompiled_compute_shader(
        &mut self,
        shader: PrecompiledComputeShader,
    ) -> Result<GpuShaderId, GpuError> {
        self.sync_lost()?;
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, ShaderEntry::PrecompiledCompute(shader));
        Ok(id)
    }

    fn drain_hal_events(&mut self) {
        self.session.pump(0);
        if let Some(reason) = self.session.device_lost.clone() {
            self.quota.lose_all_devices(&reason);
            if self.cached_lost.is_none() {
                self.cached_lost = Some(reason);
            }
        }
        self.pending_events.append(&mut self.session.pending_events);
    }

    fn sync_lost(&mut self) -> Result<(), GpuError> {
        self.drain_hal_events();
        if self.cached_lost.is_none() {
            if let Some(reason) = self
                .shared_lost
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                self.pending_events
                    .push(GpuDeviceEvent::DeviceLost { reason: reason.clone() });
                self.cached_lost = Some(reason);
            }
        }
        if let Some(reason) = &self.cached_lost {
            return Err(GpuError::ContextLost(reason.clone()));
        }
        self.quota.touch_device(self.id);
        Ok(())
    }

    fn execute_render_pass(
        &mut self,
        color_attachments: &[GpuColorAttachment],
        depth_stencil_attachment: Option<&GpuDepthStencilAttachment>,
        commands: &[GpuRenderPassCmd],
    ) -> Result<(), GpuError> {
        let desc = build_render_pass_desc(
            self.limits,
            &self.surfaces,
            &mut self.textures,
            &mut self.session,
            color_attachments,
            depth_stencil_attachment,
        )?;
        let charge = self.view_charge();
        let prepared = self.session.prepare_render_pass_draws(
            self.limits,
            charge,
            desc.pass.samples,
            &mut self.draws_this_submit,
            &self.render_pipelines,
            &mut self.buffers,
            &mut self.textures,
            &mut self.vao_cache,
            commands,
        )?;
        let mut probe = RenderPassProbe {
            samples: desc.pass.samples,
            color: desc.pass.color[..color_attachments.len()].to_vec(),
            resolved: desc.resolved.clone(),
            msaa_store_copies: desc.msaa_copies.len() as u32,
            ..Default::default()
        };
        probe.record_last_draw(&prepared);
        with_probes(&self.probes, |p| p.render = Some(probe));
        self.session
            .submit_render_pass_frame(desc.pass, desc.primary_target, prepared)?;
        for (src, dst, params) in desc.msaa_copies {
            self.session.copy_texture(src, dst, params);
        }
        for (tid, mip, layer, aspects) in desc.tex_to_mark {
            if let Some(t) = self.textures.get_mut(&tid) { t.mark_aspects(mip, layer, aspects, true); }
        }
        for (tid, mip, layer, aspects) in desc.tex_to_discard {
            if let Some(t) = self.textures.get_mut(&tid) { t.mark_aspects(mip, layer, aspects, false); }
        }
        for (sid, stored) in desc.canvases_used {
            if let Some(sw) = self.surfaces.get_mut(&sid) {
                sw.needs_clear = !stored;
            }
        }
        Ok(())
    }

    /// The quota this device's view buffers are charged to.
    fn view_charge(&self) -> ViewCharge {
        ViewCharge { quota: self.quota.clone(), origin: self.origin.clone(), limits: self.limits }
    }

    fn execute_compute_pass(&mut self, commands: &[GpuComputePassCmd]) -> Result<(), GpuError> {
        let charge = self.view_charge();
        let segments = prepare_compute_pass(
            &mut self.session,
            self.limits,
            charge,
            &mut self.dispatches_this_submit,
            &self.compute_pipelines,
            &mut self.buffers,
            &mut self.textures,
            commands,
        )?;
        let probe = ComputePassProbe::of(&segments);
        with_probes(&self.probes, |p| p.compute = Some(probe));
        run_compute_segments(&mut self.session, segments)
    }
}

impl Drop for HalGpuDevice {
    fn drop(&mut self) {
        let mut surfaces = std::mem::take(&mut self.surfaces);
        for (_, mut sw) in surfaces.drain() {
            sw.destroy_resources(&mut self.session);
        }
        for id in self.vao_cache.drain_hal_buffers() {
            self.session.destroy_buffer(id);
        }
        let freed_vram = self.buffer_vram_bytes
            .saturating_add(self.texture_vram_bytes)
            .saturating_add(self.surface_vram_bytes)
            .saturating_add(self.buffers.values().map(|b| b.view_bytes).sum());
        let pipes = (self.render_pipelines.len() + self.compute_pipelines.len()) as u32;
        self.quota.unregister_device(
            &self.origin, self.id, freed_vram,
            self.buffers.len() as u32, self.textures.len() as u32, pipes,
        );
    }
}

impl GpuDevice for HalGpuDevice {
    fn is_lost(&self) -> Option<&str> {
        if let Some(reason) = &self.cached_lost {
            return Some(reason.as_str());
        }
        if self.session.device_lost.is_some() {
            return Some("HAL GPU device lost");
        }
        if self.shared_lost.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return Some("Context lost");
        }
        None
    }

    fn lose_context(&mut self, reason: &str) {
        if self.cached_lost.is_none() {
            self.cached_lost = Some(reason.to_string());
            self.quota.record_device_lost(self.id, reason);
            self.pending_events.push(GpuDeviceEvent::DeviceLost { reason: reason.to_string() });
        }
    }

    fn limits(&self) -> GpuLimits {
        self.limits
    }

    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> {
        self.sync_lost()?;
        if desc.width > self.limits.max_texture_dim_2d || desc.height > self.limits.max_texture_dim_2d {
            return Err(GpuError::Validation("canvas surface exceeds max_texture_dim_2d".into()));
        }
        let mut sw = CanvasSwapchain::create(&mut self.session, desc)?;
        if let Err(e) = self.quota.reserve_vram_only(&self.origin, sw.vram_bytes, self.limits) {
            sw.destroy_resources(&mut self.session);
            return Err(e);
        }
        self.surface_vram_bytes = self.surface_vram_bytes.saturating_add(sw.vram_bytes);
        let id = GpuSurfaceId(self.alloc_id());
        self.surfaces.insert(id, sw);
        Ok(id)
    }

    fn resize_canvas_surface(&mut self, id: GpuSurfaceId, width: u32, height: u32) -> Result<(), GpuError> {
        self.sync_lost()?;
        if width > self.limits.max_texture_dim_2d || height > self.limits.max_texture_dim_2d {
            return Err(GpuError::Validation("canvas resize exceeds max_texture_dim_2d".into()));
        }
        let sw = self.surfaces.get_mut(&id)
            .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        let (old_bytes, new_bytes) = sw.resize(&mut self.session, width, height)?;
        self.quota.release_vram_only(&self.origin, old_bytes);
        self.surface_vram_bytes = self.surface_vram_bytes.saturating_sub(old_bytes);
        self.quota.reserve_vram_only(&self.origin, new_bytes, self.limits)?;
        self.surface_vram_bytes = self.surface_vram_bytes.saturating_add(new_bytes);
        Ok(())
    }

    fn destroy_canvas_surface(&mut self, id: GpuSurfaceId) {
        if let Some(mut sw) = self.surfaces.remove(&id) {
            let bytes = sw.vram_bytes;
            sw.destroy_resources(&mut self.session);
            self.quota.release_vram_only(&self.origin, bytes);
            self.surface_vram_bytes = self.surface_vram_bytes.saturating_sub(bytes);
        }
    }

    fn present_canvas(&mut self, id: GpuSurfaceId) -> Result<GpuCanvasSurface, GpuError> {
        self.sync_lost()?;
        let sw = self.surfaces.get_mut(&id)
            .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        sw.present(&mut self.session)
    }

    fn readback_texture(&mut self, target: ReadbackTarget, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> {
        self.sync_lost()?;
        match target {
            ReadbackTarget::Canvas(sid) => {
                let sw = self.surfaces.get(&sid)
                    .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
                sw.readback_rgba8(&mut self.session, rect)
            }
            ReadbackTarget::Texture { id, mip_level, array_layer } => {
                let t = self.textures.get(&id).ok_or_else(|| GpuError::Validation("unknown texture".into()))?;
                check_readback(t, mip_level, array_layer, rect)?;
                ensure_texture_subresource_initialized(
                    &mut self.textures, &mut self.session, id, mip_level, array_layer,
                )?;
                let t = self.textures.get(&id)
                    .ok_or_else(|| GpuError::Validation("unknown texture".into()))?;
                let hal_format = t.hal_format;
                let (status, bytes) = readback_subresource(&mut self.session, t, mip_level, array_layer, rect)?;
                if status == readback::NO_RASTER {
                    let bpp = hal_fmt::texel_bytes(hal_format) as usize;
                    return Ok(vec![0u8; rect[2] as usize * rect[3] as usize * bpp]);
                }
                if status != readback::OK && status != readback::NATIVE {
                    return Err(GpuError::Validation(format!("texture readback failed (status {status})")));
                }
                Ok(bytes)
            }
        }
    }

    fn create_buffer(&mut self, desc: GpuBufferDesc) -> Result<GpuBufferId, GpuError> {
        self.sync_lost()?;
        if desc.size > self.limits.max_buffer_size {
            return Err(GpuError::QuotaExceeded(format!(
                "buffer size {} exceeds max_buffer_size {}", desc.size, self.limits.max_buffer_size
            )));
        }
        let charge = desc.size.max(4);
        self.quota.reserve_buffer(&self.origin, charge, self.limits)?;
        let hal_id = self.session.create_buffer(map_buffer_kind(desc.usage), charge);
        self.session.clear_buffer(hal_id, 0, charge);
        let entry = match BufferEntry::new(hal_id, desc.size, desc.usage) {
            Ok(e) => e,
            Err(e) => {
                self.session.destroy_buffer(hal_id);
                self.quota.release_buffer(&self.origin, charge);
                return Err(e);
            }
        };
        self.buffer_vram_bytes = self.buffer_vram_bytes.saturating_add(charge);
        let id = GpuBufferId(self.alloc_id());
        self.buffers.insert(id, entry);
        Ok(id)
    }

    fn write_buffer(&mut self, id: GpuBufferId, offset: u64, data: &[u8]) -> Result<(), GpuError> {
        self.sync_lost()?;
        let hal_id = {
            let e = self.buffers.get_mut(&id)
                .ok_or_else(|| GpuError::Validation("unknown buffer id".into()))?;
            if offset.checked_add(data.len() as u64).is_none_or(|end| end > e.size) {
                return Err(GpuError::Validation("write_buffer out of bounds".into()));
            }
            e.write_shadow(offset, data);
            e.hal_id
        };
        self.session.update_buffer(hal_id, offset, data);
        Ok(())
    }

    fn read_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> {
        self.sync_lost()?;
        let (hal_id, use_shadow) = {
            let e = self.buffers.get(&id)
                .ok_or_else(|| GpuError::Validation("unknown buffer id".into()))?;
            if offset.checked_add(len).is_none_or(|end| end > e.size) {
                return Err(GpuError::Validation("read_buffer out of bounds".into()));
            }
            (e.hal_id, !e.usage.contains(GpuBufferUsage::STORAGE) && e.cpu_shadow.is_some() && e.shadow_valid)
        };
        if len == 0 { return Ok(Vec::new()); }
        if use_shadow {
            let sh = self.buffers[&id].cpu_shadow.as_ref().unwrap();
            return Ok(sh[offset as usize..(offset + len) as usize].to_vec());
        }
        self.session.read_buffer(hal_id, offset, len)
    }

    fn copy_buffer(&mut self, src: GpuBufferId, src_off: u64, dst: GpuBufferId, dst_off: u64, len: u64) -> Result<(), GpuError> {
        self.sync_lost()?;
        let (src_hal, src_bytes) = {
            let s = self.buffers.get(&src)
                .ok_or_else(|| GpuError::Validation("unknown source buffer".into()))?;
            if src_off.checked_add(len).is_none_or(|end| end > s.size) {
                return Err(GpuError::Validation("copy_buffer source out of bounds".into()));
            }
            // A storage buffer's shadow is stale once a shader wrote it (as in `read_buffer`).
            let current = s.shadow_valid && !s.usage.contains(GpuBufferUsage::STORAGE);
            let slice = s.cpu_shadow.as_ref().filter(|_| current).map(|sh| sh[src_off as usize..(src_off + len) as usize].to_vec());
            (s.hal_id, slice)
        };
        let dst_hal = {
            let d = self.buffers.get_mut(&dst)
                .ok_or_else(|| GpuError::Validation("unknown destination buffer".into()))?;
            if dst_off.checked_add(len).is_none_or(|end| end > d.size) {
                return Err(GpuError::Validation("copy_buffer destination out of bounds".into()));
            }
            // Without the source's bytes on the CPU, the GPU copy is the only current data.
            match src_bytes {
                Some(bytes) => d.write_shadow(dst_off, &bytes),
                None => { d.shadow_valid = len == 0 && d.shadow_valid; d.generation += 1; }
            }
            d.hal_id
        };
        self.session.copy_buffer(src_hal, dst_hal, src_off, dst_off, len);
        Ok(())
    }

    fn clear_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<(), GpuError> {
        self.sync_lost()?;
        let hal_id = {
            let e = self.buffers.get_mut(&id)
                .ok_or_else(|| GpuError::Validation("unknown buffer id".into()))?;
            if offset.checked_add(len).is_none_or(|end| end > e.size) {
                return Err(GpuError::Validation("clear_buffer out of bounds".into()));
            }
            e.clear_shadow(offset, len);
            e.hal_id
        };
        self.session.clear_buffer(hal_id, offset, len);
        Ok(())
    }

    fn destroy_buffer(&mut self, id: GpuBufferId) {
        if let Some(e) = self.buffers.remove(&id) {
            let charge = e.size.max(4);
            self.session.destroy_buffer(e.hal_id);
            if let Some((widened, _)) = e.widened_u16_hal { self.session.destroy_buffer(widened); }
            for (view, _) in e.views.into_values() { self.session.destroy_buffer(view); }
            self.quota.release_buffer(&self.origin, charge);
            self.quota.release_vram_only(&self.origin, e.view_bytes);
            self.buffer_vram_bytes = self.buffer_vram_bytes.saturating_sub(charge);
        }
    }

    fn create_texture(&mut self, desc: GpuTextureDesc) -> Result<GpuTextureId, GpuError> {
        self.sync_lost()?;
        validate_texture_size(&desc, &self.limits)?;
        let mips = desc.mip_level_count.max(1);
        let hal_format = map_texture_format(desc.format)?;
        let bytes = estimate_texture_bytes(hal_format, &desc);
        self.quota.reserve_texture(&self.origin, bytes, self.limits)?;
        let hal_id = self.session.create_texture(
            map_texture_usage(&desc), hal_format, desc.width, desc.height, desc.depth_or_array_layers, mips,
        );
        self.texture_vram_bytes = self.texture_vram_bytes.saturating_add(bytes);
        let id = GpuTextureId(self.alloc_id());
        self.textures.insert(id, TextureEntry::new(hal_id, hal_format, desc, bytes));
        Ok(id)
    }

    fn write_texture(&mut self, dst: GpuTextureWriteDst, data: &[u8], layout: GpuTexDataLayout) -> Result<(), GpuError> {
        self.sync_lost()?;
        let (hal_id, hal_format, bw, bh, mips, layers, volume) = {
            let e = self.textures.get(&dst.texture)
                .ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
            let volume = e.desc.dimension == GpuTextureDimension::D3;
            (e.hal_id, e.hal_format, e.desc.width, e.desc.height, e.desc.mip_level_count.max(1), e.desc.depth_or_array_layers.max(1), volume)
        };
        if dst.mip_level >= mips {
            return Err(GpuError::Validation("write_texture mip_level out of bounds".into()));
        }
        let (mw, mh) = mip_extent(bw, bh, dst.mip_level);
        if dst.origin[0].saturating_add(layout.width) > mw
            || dst.origin[1].saturating_add(layout.height) > mh
            || dst.origin[2].saturating_add(layout.depth_or_array_layers.max(1)) > layers
        {
            return Err(GpuError::Validation("write_texture region out of bounds".into()));
        }
        let full = dst.origin[0] == 0 && dst.origin[1] == 0 && layout.width == mw && layout.height == mh;
        for d in 0..layout.depth_or_array_layers.max(1) {
            let layer = dst.origin[2] + d;
            if !full {
                ensure_texture_subresource_initialized(
                    &mut self.textures, &mut self.session, dst.texture, dst.mip_level, layer,
                )?;
            }
            let unpacked = unpack_texture_slice(data, &layout, hal_format, d)?;
            self.session.update_subresource(
                hal_id, volume, dst.mip_level, [dst.origin[0], dst.origin[1], layout.width, layout.height], layer, &unpacked,
            );
            if full {
                if let Some(e) = self.textures.get_mut(&dst.texture) { e.mark_initialized(dst.mip_level, layer); }
            }
        }
        Ok(())
    }

    fn copy_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> {
        self.sync_lost()?;
        let [ew, eh, ed] = op.extent;
        if let (
            GpuTextureCopyEndpoint::Texture { texture, mip_level, origin, aspect },
            GpuTextureCopyEndpoint::Buffer { buffer, offset, bytes_per_row, rows_per_image },
        ) = (op.src, op.dst)
        {
            return self.copy_texture_to_buffer(
                texture, mip_level, origin, aspect, buffer, offset, bytes_per_row, rows_per_image, op.extent,
            );
        }
        // A zero-sized copy is a no-op.
        if ew == 0 || eh == 0 || ed == 0 { return Ok(()); }
        match (op.src, op.dst) {
            (
                GpuTextureCopyEndpoint::Texture { texture: st, mip_level: sm, origin: so, .. },
                GpuTextureCopyEndpoint::Texture { texture: dt, mip_level: dm, origin: do_, .. },
            ) => copy_texture_to_texture(&mut self.textures, &mut self.session, st, sm, so, dt, dm, do_, op.extent),
            (
                GpuTextureCopyEndpoint::Buffer { buffer, offset, bytes_per_row, rows_per_image },
                GpuTextureCopyEndpoint::Texture { texture, mip_level, origin, aspect },
            ) => {
                let sz = self.buffers.get(&buffer).map_or(0, |b| b.size);
                let bytes = self.read_buffer(buffer, 0, sz)?;
                self.write_texture(
                    GpuTextureWriteDst { texture, mip_level, origin, aspect },
                    &bytes,
                    GpuTexDataLayout {
                        offset, bytes_per_row, rows_per_image,
                        width: ew, height: eh, depth_or_array_layers: ed,
                        flip_y: false, premultiply_alpha: false,
                    },
                )
            }
            (
                GpuTextureCopyEndpoint::Canvas(sid),
                GpuTextureCopyEndpoint::Texture { texture, mip_level, origin, .. },
            ) => {
                let sw = self.surfaces.get(&sid).ok_or_else(|| GpuError::Validation("unknown canvas".into()))?;
                let (src_hal, cleared) = (sw.active_color_tex(), sw.needs_clear);
                let dst = self.textures.get(&texture)
                    .ok_or_else(|| GpuError::Validation("unknown dst texture".into()))?;
                let (dst_hal, dst_format) = (dst.hal_id, dst.hal_format);
                if cleared {
                    // The canvas reads as cleared (new, presented, or its pass discarded it).
                    let zeros = texture::zero_subresource_bytes(dst_format, ew, eh)?;
                    self.session.update_texture(dst_hal, mip_level as u16, [origin[0], origin[1], ew, eh], origin[2], &zeros);
                } else {
                    self.session.copy_texture(src_hal, dst_hal, TextureCopyParams {
                        src_mip: 0, src_layer: 0, src_origin: [0; 3],
                        dst_mip: mip_level, dst_layer: origin[2], dst_origin: [origin[0], origin[1], 0],
                        extent: [ew, eh, 1],
                    });
                }
                if let Some(t) = self.textures.get_mut(&texture) { t.mark_initialized(mip_level, origin[2]); }
                Ok(())
            }
            _ => Err(GpuError::Unsupported("unsupported copy_texture endpoint pair".into())),
        }
    }

    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError> {
        self.sync_lost()?;
        let (hal_id, layers) = {
            let t = self.textures.get(&id).ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
            (t.hal_id, t.desc.depth_or_array_layers.max(1))
        };
        for layer in 0..layers {
            ensure_texture_subresource_initialized(&mut self.textures, &mut self.session, id, 0, layer)?;
        }
        self.session.generate_mips(hal_id);
        if let Some(t) = self.textures.get_mut(&id) { t.mark_all_initialized(); }
        Ok(())
    }

    fn destroy_texture(&mut self, id: GpuTextureId) {
        if let Some(e) = self.textures.remove(&id) {
            self.session.destroy_texture(e.hal_id);
            self.quota.release_texture(&self.origin, e.bytes);
            self.texture_vram_bytes = self.texture_vram_bytes.saturating_sub(e.bytes);
        }
    }

    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        self.sync_lost()?;
        let compiled = compile_webgl_program(&req, hal_dialect_to_shader_target(self.session.info().dialect), &self.shader_limits)?;
        let refl = compiled.reflection.clone();
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, ShaderEntry::WebGl(compiled));
        Ok((id, refl))
    }

    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError> {
        self.sync_lost()?;
        let compiled = compile_wgsl_module(source, None, &[], hal_dialect_to_shader_target(self.session.info().dialect), &self.shader_limits)?;
        let refl = compiled.reflection.clone();
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, ShaderEntry::Wgsl(WgslShader { module: compiled, source: source.to_string() }));
        Ok((id, refl))
    }

    fn destroy_shader(&mut self, id: GpuShaderId) {
        self.shaders.remove(&id);
    }

    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> {
        self.sync_lost()?;
        self.quota.reserve_pipeline(&self.origin, self.limits)?;
        let fragment = match desc.fragment_shader.filter(|f| *f != desc.shader) {
            Some(fid) => match self.shaders.get(&fid) {
                Some(f) => Some(f),
                None => {
                    self.quota.release_pipeline(&self.origin);
                    return Err(GpuError::Validation("unknown fragment shader id".into()));
                }
            },
            None => None,
        };
        let built = match self.shaders.get(&desc.shader)
            .ok_or_else(|| GpuError::Validation("unknown shader id".into()))
            .and_then(|s| build_hal_render_pipeline(s, fragment, &desc, self.session.info().dialect, &self.shader_limits))
        {
            Ok(b) => b,
            Err(e) => { self.quota.release_pipeline(&self.origin); return Err(e); }
        };
        let hal_id = match self.session.create_pipeline_sync(built.dialect, &built.blob) {
            Ok(id) => id,
            Err(e) => { self.quota.release_pipeline(&self.origin); return Err(e); }
        };
        let vsig = vertex_layout_signature(&desc.vertex_buffers);
        let id = GpuRenderPipelineId(self.alloc_id());
        self.render_pipelines.insert(id, RenderPipelineEntry {
            hal_id, desc, render_state: built.render_state, vertex_sig: vsig,
            vertex_stride_words: built.vertex_stride_words,
            instance_stride_words: built.instance_stride_words,
            texture_slots: built.texture_slots,
            storage_slots: built.storage_slots,
            custom_ubo_count: built.custom_ubo_count,
            layout: built.layout,
        });
        Ok(id)
    }

    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId) {
        if let Some(e) = self.render_pipelines.remove(&id) {
            self.session.destroy_pipeline(e.hal_id);
            self.quota.release_pipeline(&self.origin);
        }
    }

    fn create_compute_pipeline(&mut self, desc: GpuComputePipelineDesc) -> Result<GpuComputePipelineId, GpuError> {
        self.sync_lost()?;
        self.quota.reserve_pipeline(&self.origin, self.limits)?;
        let built = match self.shaders.get(&desc.shader)
            .ok_or_else(|| GpuError::Validation("unknown compute shader id".into()))
            .and_then(|s| build_hal_compute_pipeline(s, &desc, self.session.info().dialect, &self.shader_limits))
            .and_then(|b| check_workgroup_limits(b.compute_desc.workgroup, &self.limits).map(|()| b))
        {
            Ok(b) => b,
            Err(e) => { self.quota.release_pipeline(&self.origin); return Err(e); }
        };
        let hal_id = match self.session.create_pipeline_sync(built.dialect, &built.blob) {
            Ok(id) => id,
            Err(e) => { self.quota.release_pipeline(&self.origin); return Err(e); }
        };
        let id = GpuComputePipelineId(self.alloc_id());
        self.compute_pipelines.insert(id, ComputePipelineEntry {
            hal_id, desc, compute_desc: built.compute_desc,
            buffer_count: built.buffer_count, texture_count: built.texture_count, sampled_count: built.sampled_count,
            layout: built.layout,
        });
        Ok(id)
    }

    fn destroy_compute_pipeline(&mut self, id: GpuComputePipelineId) {
        if let Some(e) = self.compute_pipelines.remove(&id) {
            self.session.destroy_pipeline(e.hal_id);
            self.quota.release_pipeline(&self.origin);
        }
    }

    fn submit(&mut self, commands: &[GpuCommand]) -> Result<(), GpuError> {
        self.sync_lost()?;
        self.draws_this_submit = 0;
        self.dispatches_this_submit = 0;
        for cmd in commands {
            match cmd {
                GpuCommand::RenderPass { color_attachments, depth_stencil_attachment, commands, .. } => {
                    self.execute_render_pass(color_attachments, depth_stencil_attachment.as_ref(), commands)?;
                }
                GpuCommand::ComputePass { commands, .. } => self.execute_compute_pass(commands)?,
                GpuCommand::CopyBufferToBuffer { src, src_offset, dst, dst_offset, size } => {
                    self.copy_buffer(*src, *src_offset, *dst, *dst_offset, *size)?;
                }
                GpuCommand::ClearBuffer { buffer, offset, size } => self.clear_buffer(*buffer, *offset, *size)?,
                GpuCommand::CopyTexture(op) => self.copy_texture(*op)?,
                GpuCommand::GenerateMipmaps(tex) => self.generate_mipmaps(*tex)?,
                GpuCommand::SignalFence(fence_id) => {
                    self.session.flush();
                    self.pending_events.push(GpuDeviceEvent::SubmissionComplete { fence_id: *fence_id });
                }
            }
        }
        self.session.flush();
        Ok(())
    }

    fn poll(&mut self) -> Vec<GpuDeviceEvent> {
        let _ = self.sync_lost();
        std::mem::take(&mut self.pending_events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hal_host_auto_and_headless_open_via_hal_ops() {
        for mode in [HalBackendMode::Headless, HalBackendMode::Auto] {
            let backend = HalGpuBackend::with_mode_and_limits(mode, GpuLimits::DEFAULT);
            let mut dev = backend
                .create_hal_device("https://hal-lib-test.example", Web3dApi::WebGl2)
                .expect("create device");
            let buf = dev
                .create_buffer(GpuBufferDesc {
                    size: 16,
                    usage: GpuBufferUsage::STORAGE
                        .union(GpuBufferUsage::COPY_DST)
                        .union(GpuBufferUsage::MAP_READ),
                    label: None,
                })
                .expect("create buffer");
            dev.write_buffer(buf, 0, &[1, 2, 3, 4]).expect("write buffer");
            assert_eq!(dev.read_buffer(buf, 0, 4).expect("read buffer"), vec![1, 2, 3, 4]);
        }
    }
}
