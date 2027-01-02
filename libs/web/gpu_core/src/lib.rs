#![forbid(unsafe_code)]

//! Safe HAL-backed 3D GPU core (`HalGpuBackend` / `HalGpuDevice`) implementing
//! `makepad_web_types::{GpuBackend, GpuDevice}` with mandatory zero-initialization,
//! O(N/256) index validation, generation-cached VAO repacking, per-origin VRAM & context
//! quotas, 3-slot zero-copy canvas swapchain export, and IPC wire framing.

pub mod agx;
pub mod bind_layout;
pub mod bind_state;
pub mod buffer;
mod canvas2d;
mod compile_jobs;
pub mod compute_pass;
pub mod hal_session;
pub mod host_frames;
pub mod ipc_stub;
pub mod pipeline;
pub mod spirv;
pub mod probe;
pub mod quota;
pub mod surface_broker;
pub mod swapchain;
pub mod texture;
pub mod texture_copy;
pub mod vertex_repack;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use makepad_hal::types::{format as hal_fmt, readback, Id as HalId};
use makepad_shader::shader_backend::ShaderBackend;
use makepad_web_gpu_shader::{
    compile_webgl_program_with_exts, validate_webgl_shader, validate_webgl_shader_with_exts,
    validate_wgsl_module, CompiledWebGlProgram, ShaderCompileLimits, ShaderTargetDialect,
};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuBackend, GpuBlendComponent, GpuBlendFactor, GpuBlendState, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCanvas2dOp, GpuCanvasSurface,
    GpuColorAttachment, GpuColorTargetState, GpuColorWrite, GpuCommand, GpuCompileId, GpuComputePassCmd,
    GpuComputePipelineDesc, GpuComputePipelineId, GpuCullMode, GpuDepthStencilAttachment, GpuDevice, GpuDeviceEvent,
    GpuDeviceId, GpuError, GpuFrontFace, GpuLimits, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId,
    GpuServiceStats, GpuShaderId, GpuShaderStage, GpuSurfaceId, GpuTexDataLayout,
    GpuTextureAspect, GpuTextureCopyOp, GpuTextureDesc, GpuTextureFormat,
    GpuTextureId, GpuTextureWriteDst, ReadbackTarget,
    GpuRenderTarget, GpuSurfaceBroker, SurfaceProducerKind, SanitizedAdapterInfo, VideoTextureUploadDesc, Web3dApi, WebGlProgramCompileReq, WebGlProgramReflection,
    WgslModuleReflection,
};

pub use canvas2d::{Canvas2dStats, PlanarPicture};
pub use hal_session::HalBackendMode;
pub use host_frames::{HostFrame, HostFrameKey, HostFrames, YuvColor, YuvMatrix};
pub use pipeline::{PrecompiledComputeShader, PrecompiledRenderShader};
pub use probe::{ComputePassProbe, RenderPassProbe};
pub use quota::QuotaTracker;
pub use surface_broker::HalSurfaceBroker;
pub use vertex_repack::{RepackOutput, VaoRepackCache};

use bind_state::ViewCharge;
use buffer::{map_buffer_kind, BufferEntry};
use compile_jobs::{CompilePool, PendingCompile};
use compute_pass::{prepare_compute_pass, run_compute_segments};
use hal_session::HalHost;
use surface_broker::DeviceSession;
use pipeline::{
    build_hal_compute_pipeline, build_hal_render_pipeline, check_workgroup_limits, hal_dialect_to_shader_target,
    vertex_layout_signature, ComputePipelineEntry, RenderPipelineEntry, ShaderEntry, WgslShader,
};
use probe::{with_probes, SharedProbes};
use swapchain::CanvasSwapchain;
use texture::{
    build_render_pass_desc, ensure_texture_subresource_initialized,
    estimate_texture_bytes, mip_extent, texture_hal_format, unpack_texture_slice,
    validate_texture_size, TextureEntry, ASPECT_DEPTH, ASPECT_STENCIL,
};
use texture_copy::{check_buffer_copy, check_readback, merge_stencil, readback_subresource, CopyDir};

/// Default HAL shader dialect selected for the current host target.
pub const fn default_shader_dialect() -> ShaderTargetDialect {
    #[cfg(target_vendor = "apple")] { ShaderTargetDialect::Msl }
    #[cfg(target_os = "windows")] { ShaderTargetDialect::Hlsl }
    #[cfg(not(any(target_vendor = "apple", windows)))] { ShaderTargetDialect::SpirV }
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
    surface_owner: Option<(u64, u64)>,
    quota: QuotaTracker,
    limits: GpuLimits,
    shader_limits: ShaderCompileLimits,
    compile_pool: Arc<CompilePool>,
    blends_float32: Arc<OnceLock<bool>>,
    frames: HostFrames,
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
            surface_owner: None,
            quota: QuotaTracker::new(),
            limits,
            shader_limits: ShaderCompileLimits::DEFAULT,
            compile_pool: Arc::new(CompilePool::new()),
            blends_float32: Arc::default(),
            frames: HostFrames::default(),
            probes: SharedProbes::default(),
        }
    }

    /// The frames of other producers this backend's devices may sample: every canvas ring of
    /// its devices, and what the host publishes (decoded video pictures).
    pub fn host_frames(&self) -> &HostFrames {
        &self.frames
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

    /// The trusted host supplies the endpoint's browser context and process
    /// incarnation before handing this backend to a renderer.
    pub fn for_surface_owner(&self, context: u64, process: u64) -> Self {
        Self { surface_owner: Some((context, process)), ..self.clone() }
    }

    /// Whether the GPU makes a pipeline that blends every 32-bit float format.
    fn probe_float32_blend(&self) -> Result<bool, GpuError> {
        if hal_dialect_to_shader_target(self.hal_dialect()).is_err() { return Ok(false); }
        let mut device = self.create_hal_device("", Web3dApi::WebGpu)?;
        let (shader, _) = device.compile_wgsl_module("struct Out { @location(0) r: f32, @location(1) rg: vec2f, @location(2) rgba: vec4f }
            @vertex fn vs() -> @builtin(position) vec4f { return vec4f(); } @fragment fn fs() -> Out { return Out(); }")?;
        let add = GpuBlendComponent { dst_factor: GpuBlendFactor::One, ..Default::default() };
        let formats = [GpuTextureFormat::R32Float, GpuTextureFormat::Rg32Float, GpuTextureFormat::Rgba32Float];
        match device.create_render_pipeline(GpuRenderPipelineDesc {
            shader, fragment_shader: None, vertex_entry: "vs".into(), fragment_entry: Some("fs".into()),
            vertex_constants: Vec::new(), fragment_constants: Vec::new(), vertex_buffers: Vec::new(),
            topology: GpuPrimitiveTopology::TriangleList, strip_index_format: None, front_face: GpuFrontFace::Ccw,
            cull_mode: GpuCullMode::None, unclipped_depth: false, depth_stencil: None,
            color_targets: formats.map(|format| Some(GpuColorTargetState {
                format, blend: Some(GpuBlendState { color: add, alpha: add }), write_mask: GpuColorWrite(15),
            })).into(),
            sample_count: 1, sample_mask: !0, alpha_to_coverage: false, is_webgl: false, depth_slots: 0, label: None,
        }) {
            Ok(_) => Ok(true),
            Err(e @ (GpuError::OutOfMemory(_) | GpuError::QuotaExceeded(_) | GpuError::ContextLost(_))) => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// Creates a concrete [`HalGpuDevice`] (useful for tests that register precompiled shaders).
    pub fn create_hal_device(
        &self,
        origin: &str,
        api: Web3dApi,
    ) -> Result<HalGpuDevice, GpuError> {
        let session = self.host.open_session()?;
        let limits = context_limits(self.limits, api, session.info());
        let (device_id, shared_lost) = self.quota.register_device(origin, limits);
        // Legacy local callers have one process and an isolated device namespace.
        let (context, process) = self.surface_owner.unwrap_or((device_id.0, 1));
        let broker = HalSurfaceBroker::with_quota(&session, context, process, Some((self.quota.clone(), origin.into())));
        broker.publish_into(self.frames.clone());
        Ok(HalGpuDevice {
            id: device_id,
            api,
            origin: origin.to_string(),
            limits,
            shader_limits: if api == Web3dApi::WebGpu { self.shader_limits } else { ShaderCompileLimits::WEBGL },
            compile_pool: self.compile_pool.clone(),
            compiles: HashMap::new(),
            pass_views: bind_state::PassViews::new(ViewCharge {
                quota: self.quota.clone(), origin: origin.to_string(), limits,
            }),
            quota: self.quota.clone(),
            shared_lost,
            cached_lost: None,
            session: DeviceSession::new(session, broker),
            next_id: 1,
            surfaces: HashMap::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            shaders: HashMap::new(),
            render_pipelines: HashMap::new(),
            compute_pipelines: HashMap::new(),
            vao_cache: VaoRepackCache::new(),
            pending_events: Vec::new(),
            buffer_vram_bytes: 0,
            texture_vram_bytes: 0,
            draws_this_submit: 0,
            dispatches_this_submit: 0,
            frames: self.frames.clone(),
            canvas2d: Default::default(),
            probes: self.probes.clone(),
        })
    }
}

/// The policy's per-origin GPU memory on a device that works in `working_set` bytes: an eighth
/// of it, from the policy's own `floor` up to 2 GiB, in power-of-two buckets so that a page
/// cannot read the device's size from it.
fn origin_vram_bucket(working_set: u64, floor: u64) -> u64 {
    let eighth = working_set / 8;
    if eighth <= floor { return floor; }
    (1u64 << eighth.ilog2()).clamp(floor, 2 << 30)
}

/// Use the same capability buckets for the adapter and the device. WebGPU still
/// negotiates its device limits separately, starting at the spec defaults.
fn context_limits(mut limits: GpuLimits, api: Web3dApi, info: makepad_hal::HalInfo) -> GpuLimits {
    let policy = GpuLimits::DEFAULT;
    if info.backend != makepad_hal::backend_id::HEADLESS {
        if info.working_set > 0 {
            if limits.max_vram_bytes_per_origin == policy.max_vram_bytes_per_origin {
                limits.max_vram_bytes_per_origin = origin_vram_bucket(info.working_set, policy.max_vram_bytes_per_origin);
            }
            limits.max_vram_bytes_per_origin = limits.max_vram_bytes_per_origin.min(info.working_set);
        }
        if info.max_buffer > 0 {
            limits.max_buffer_size = limits.max_buffer_size.min(info.max_buffer);
        }
        limits.max_buffer_size = limits.max_buffer_size.min(limits.max_vram_bytes_per_origin);
        limits.max_uniform_buffers_per_stage = limits.max_uniform_buffers_per_stage.min(bind_layout::MAX_DRAW_UBOS as u32);
        if info.max_volume_dimension > 0 {
            limits.max_texture_dim_3d = limits.max_texture_dim_3d.min(info.max_volume_dimension);
        }
        if info.max_texture > 0 {
            limits.max_texture_dim_2d = limits.max_texture_dim_2d.min(info.max_texture);
        }
        // WebGPU limits are policy ceilings. A device can provide less, and
        // sessions on the same host may report different driver limits.
        if info.session != 0 && info.flags & makepad_hal::info_flags::COMPUTE == 0 {
            limits.max_compute_invocations = 0;
            limits.max_compute_workgroup_size = [0; 3];
            limits.max_compute_workgroup_storage_size = 0;
            limits.max_compute_workgroups_per_dim = 0;
        } else {
            if info.max_workgroup_invocations > 0 {
                limits.max_compute_invocations = limits.max_compute_invocations.min(info.max_workgroup_invocations);
            }
            for (cap, size) in limits.max_compute_workgroup_size.iter_mut().zip(info.max_workgroup_size) {
                if size > 0 { *cap = (*cap).min(size); }
            }
        }
        if info.session != 0 && info.flags & makepad_hal::info_flags::DRAW_STORAGE_BUFFERS == 0 {
            limits.max_storage_buffers_per_stage = 0;
        }
    }
    if api == Web3dApi::WebGpu {
        if info.backend == makepad_hal::backend_id::HEADLESS {
            return limits;
        }
        if limits.max_draws_per_frame == policy.max_draws_per_frame {
            // Budget the fixed command, prepared draw and wire records together
            // against one buffer's allowance. Round up for vector capacity.
            let stride = (size_of::<GpuRenderPassCmd>()
                + size_of::<pipeline::PreparedDraw>() + size_of::<makepad_hal::Draw>()
                + size_of::<makepad_hal::DrawExt>()).next_power_of_two();
            let budget = limits.max_buffer_size.min(limits.max_vram_bytes_per_origin);
            let draws = (budget / stride as u64).min(u64::from(u32::MAX)) as u32;
            limits.max_draws_per_frame = limits.max_draws_per_frame.max(draws);
        }
    } else if limits.max_texture_dim_2d == policy.max_texture_dim_2d
        && limits.max_texture_array_layers == policy.max_texture_array_layers && info.max_texture >= 16_384
    {
        limits.max_texture_array_layers = 2048;
    }
    if limits.max_texture_dim_2d == policy.max_texture_dim_2d && info.max_texture >= 16_384 {
        limits.max_texture_dim_2d = 16_384;
    }
    limits
}

impl GpuBackend for HalGpuBackend {
    fn adapter_info(&self) -> SanitizedAdapterInfo {
        // Expose the family only. A device name or model id fingerprints the user.
        let info = self.host.info();
        let vendor = match info.vendor_id {
            0x106b => "apple",
            0x10de => "nvidia",
            0x1002 => "amd",
            0x8086 => "intel",
            _ => "",
        };
        SanitizedAdapterInfo { vendor, architecture: self.host.backend_name(), ..SanitizedAdapterInfo::DEFAULT }
    }

    fn limits(&self) -> GpuLimits {
        context_limits(self.limits, Web3dApi::WebGpu, self.host.info())
    }

    /// Metal runs `half` natively; the other backends' devices enable no 16-bit float shader or
    /// storage features.
    fn supports_shader_f16(&self) -> bool {
        matches!(hal_dialect_to_shader_target(self.hal_dialect()), Ok(ShaderTargetDialect::Msl))
    }

    fn blends_float32(&self) -> bool {
        if let Some(&known) = self.blends_float32.get() { return known; }
        // A GPU with no room to answer is asked again next time.
        self.probe_float32_blend().is_ok_and(|answer| *self.blends_float32.get_or_init(|| answer))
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
    api: Web3dApi,
    /// The views of the running pass, charged to `origin`.
    pass_views: bind_state::PassViews,
    origin: String,
    limits: GpuLimits,
    shader_limits: ShaderCompileLimits,
    compile_pool: Arc<CompilePool>,
    compiles: HashMap<GpuCompileId, PendingCompile>,
    quota: QuotaTracker,
    shared_lost: Arc<Mutex<Option<String>>>,
    cached_lost: Option<String>,
    session: DeviceSession,
    next_id: u64,
    surfaces: HashMap<GpuSurfaceId, CanvasSwapchain>,
    buffers: HashMap<GpuBufferId, BufferEntry>,
    textures: HashMap<GpuTextureId, TextureEntry>,
    shaders: HashMap<GpuShaderId, ShaderEntry>,
    render_pipelines: HashMap<GpuRenderPipelineId, RenderPipelineEntry>,
    compute_pipelines: HashMap<GpuComputePipelineId, ComputePipelineEntry>,
    vao_cache: VaoRepackCache,
    pending_events: Vec<GpuDeviceEvent>,
    buffer_vram_bytes: u64,
    texture_vram_bytes: u64,
    draws_this_submit: u32,
    dispatches_this_submit: u32,
    frames: HostFrames,
    canvas2d: canvas2d::Canvas2d,
    probes: SharedProbes,
}

/// What turning GLSL into a device's shaders takes, apart from the device.
#[derive(Clone, Copy)]
struct WebGlCompiler {
    dialect: u32,
    lower_volume_samples: bool,
    limits: ShaderCompileLimits,
}

impl WebGlCompiler {
    fn compile(self, req: &WebGlProgramCompileReq, vs_glsl_exts: u32, fs_glsl_exts: u32) -> Result<CompiledWebGlProgram, GpuError> {
        let target = hal_dialect_to_shader_target(self.dialect)?;
        let mut compiled = compile_webgl_program_with_exts(req, vs_glsl_exts, fs_glsl_exts, target, &self.limits)?;
        if !req.is_webgl2 && fs_glsl_exts & makepad_web_types::GLSL_EXT_EXT_DRAW_BUFFERS != 0 {
            pipeline::apply_draw_buffer_outputs(&mut compiled, &req.fragment_source, fs_glsl_exts, target, &self.limits)?;
        }
        if self.lower_volume_samples && spirv::lower_volume_samples(&mut compiled.ir)? {
            compiled.blob = makepad_web_gpu_shader::emit::emit_program(&compiled.ir, target, &compiled.interface, u32::MAX)?;
        }
        Ok(compiled)
    }
}

impl HalGpuDevice {
    pub fn surface_broker(&self) -> &HalSurfaceBroker { &self.session.broker }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn webgl_compiler(&self) -> WebGlCompiler {
        let info = self.session.info();
        let lower_volume_samples = matches!(hal_dialect_to_shader_target(info.dialect), Ok(ShaderTargetDialect::SpirV))
            && info.sampled_volume_support().is_err();
        WebGlCompiler { dialect: info.dialect, lower_volume_samples, limits: self.shader_limits }
    }

    fn add_webgl_program(&mut self, compiled: CompiledWebGlProgram) -> (GpuShaderId, WebGlProgramReflection) {
        let reflection = compiled.reflection.clone();
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, ShaderEntry::WebGl(compiled));
        (id, reflection)
    }

    fn add_compile(&mut self, compile: PendingCompile) -> GpuCompileId {
        let id = GpuCompileId(self.alloc_id());
        self.compiles.insert(id, compile);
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
        self.session.poll_completed_fence();
        if let Some(reason) = self.session.device_lost.clone() {
            self.session.release_reads();
            self.session.broker.on_device_lost();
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
        if self.session.is_agx() {
            agx::check_attachments(color_attachments, depth_stencil_attachment,
                |target| Ok(texture::target_format_samples(&self.surfaces, &self.textures, target)?.0))?;
        }
        // Resolve every canvas to an exclusively writable slot before the
        // immutable render-pass builder can take its HAL texture.
        let targets = color_attachments.iter().flat_map(|a| std::iter::once(a.target).chain(a.resolve_target))
            .chain(depth_stencil_attachment.map(|a| a.target));
        for target in targets {
            if let GpuRenderTarget::Canvas(id) = target {
                if let Some(sw) = self.surfaces.get_mut(&id) { sw.begin_draw(&mut self.session, self.limits)?; }
            }
        }
        let views = &mut self.pass_views;
        views.begin_immediate();
        let desc = build_render_pass_desc(
            self.limits,
            &self.surfaces,
            &mut self.textures,
            &mut self.session,
            views,
            color_attachments,
            depth_stencil_attachment,
        ).and_then(|desc| {
            let mut prepared = self.session.prepare_render_pass_draws(
                self.limits,
                views,
                desc.pass.samples,
                &mut self.draws_this_submit,
                &self.render_pipelines,
                &mut self.buffers,
                &mut self.textures,
                &mut self.vao_cache,
                commands,
            )?;
            if self.session.is_agx() { agx::check_draws(&prepared.draws)?; }
            let mut probe = RenderPassProbe {
                samples: desc.pass.samples,
                color: desc.colors.iter().map(|c| c.id).collect(),
                resolved: desc.resolved.clone(),
                msaa_store_copies: color_attachments.iter().zip(&desc.resolved)
                    .filter(|(a, resolved)| **resolved && a.store_op == makepad_web_types::GpuStoreOp::Store).count() as u32,
                ..Default::default()
            };
            probe.record_last_draw(&mut prepared);
            with_probes(&self.probes, |p| p.render = Some(probe));
            self.session
                .submit_render_pass_frame(desc.pass, &desc.colors, desc.primary_target, prepared)?;
            for (src, dst, params) in desc.store_copies {
                self.session.copy_texture(src, dst, params);
            }
            Ok((desc.tex_to_mark, desc.tex_to_discard, desc.canvases_used))
        });
        views.release(&mut self.session);
        let (mark, discard, canvases) = desc?;
        for (tid, mip, layer, aspects) in mark {
            if let Some(t) = self.textures.get_mut(&tid) { t.mark_aspects(mip, layer, aspects, true); }
        }
        for (tid, mip, layer, aspects) in discard {
            if let Some(t) = self.textures.get_mut(&tid) { t.mark_aspects(mip, layer, aspects, false); }
        }
        for (sid, stored) in canvases {
            if let Some(sw) = self.surfaces.get_mut(&sid) {
                sw.needs_clear = !stored;
            }
        }
        if let Some(ds) = depth_stencil_attachment {
            if let GpuRenderTarget::Canvas(sid) = ds.target {
                let sw = self.surfaces.get_mut(&sid).expect("validated canvas");
                for (op, aspect) in [(ds.depth_store_op, ASPECT_DEPTH), (ds.stencil_store_op, ASPECT_STENCIL)] {
                    match op {
                        Some(makepad_web_types::GpuStoreOp::Store) => sw.initialized_depth_stencil |= aspect,
                        Some(makepad_web_types::GpuStoreOp::Discard) => sw.initialized_depth_stencil &= !aspect,
                        None => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn execute_compute_pass(&mut self, commands: &[GpuComputePassCmd]) -> Result<(), GpuError> {
        let views = &mut self.pass_views;
        views.begin_deferred();
        let segments = prepare_compute_pass(
            &mut self.session,
            self.limits,
            views,
            &mut self.dispatches_this_submit,
            &self.compute_pipelines,
            &mut self.buffers,
            &mut self.textures,
            commands,
        );
        let result = segments.and_then(|segments| {
            let probe = ComputePassProbe::of(&segments);
            with_probes(&self.probes, |p| p.compute = Some(probe));
            run_compute_segments(&mut self.session, segments)
        });
        views.release(&mut self.session);
        result
    }
}

impl HalGpuDevice {
    fn create_swapchain(&mut self, desc: CanvasSurfaceDesc, producer: SurfaceProducerKind) -> Result<GpuSurfaceId, GpuError> {
        self.sync_lost()?;
        if desc.width > self.limits.max_texture_dim_2d || desc.height > self.limits.max_texture_dim_2d {
            return Err(GpuError::Validation("canvas surface exceeds max_texture_dim_2d".into()));
        }
        let desc = CanvasSurfaceDesc { antialias: self.api != Web3dApi::WebGpu && desc.antialias, ..desc };
        if desc.preserve_drawing_buffer && self.session.is_agx() {
            // Every present would be a copy, which the HAL makes on the CPU.
            return Err(GpuError::Unsupported("this GPU preserves no drawing buffer".into()));
        }
        if desc.antialias && self.session.info().msaa & 4 == 0 {
            return Err(GpuError::Unsupported("four-sample drawing buffer".into()));
        }
        let bytes = CanvasSwapchain::allocation_bytes(desc)?;
        if self.api != Web3dApi::WebGpu && bytes > self.limits.max_vram_bytes_per_origin {
            return Err(GpuError::OutOfMemory("drawing buffer exceeds the entire origin budget".into()));
        }
        self.quota.reserve_vram_only(&self.origin, bytes, self.limits)?;
        let broker = self.session.broker.clone();
        let sw = match CanvasSwapchain::with_broker(&mut self.session, desc, broker, producer) {
            Ok(sw) => sw,
            Err(e) => {
                self.quota.release_vram_only(&self.origin, bytes);
                return Err(e);
            }
        };
        let id = sw.surface_id();
        self.surfaces.insert(id, sw);
        Ok(id)
    }

    fn release_resources(&mut self) {
        self.canvas2d_forget();
        let mut surfaces = std::mem::take(&mut self.surfaces);
        for (_, mut sw) in surfaces.drain() {
            sw.destroy_resources(&mut self.session);
        }
        for id in self.vao_cache.drain_hal_buffers() {
            self.session.destroy_buffer(id);
        }
        let freed_vram = self.buffer_vram_bytes
            .saturating_add(self.texture_vram_bytes)
            .saturating_add(self.buffers.values().map(|b| b.view_bytes).sum());
        let pipes = (self.render_pipelines.len() + self.compute_pipelines.len()) as u32;
        self.quota.unregister_device(
            &self.origin, self.id, freed_vram,
            self.buffers.len() as u32, self.textures.len() as u32, pipes,
        );
        self.buffers.clear();
        self.textures.clear();
        self.shaders.clear();
        self.compiles.clear();
        self.render_pipelines.clear();
        self.compute_pipelines.clear();
        self.buffer_vram_bytes = 0;
        self.texture_vram_bytes = 0;
        self.session.flush();
        self.session.close_if_idle();
    }
}

impl Drop for HalGpuDevice {
    fn drop(&mut self) {
        self.release_resources();
    }
}

impl GpuDevice for HalGpuDevice {
    fn is_lost(&self) -> Option<&str> {
        if let Some(reason) = &self.cached_lost {
            return Some(reason.as_str());
        }
        if self.session.device_lost.is_some() {
            return Some("The GPU device was lost");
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
        self.release_resources();
    }

    fn limits(&self) -> GpuLimits {
        self.limits
    }

    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> {
        let producer = if self.api == Web3dApi::WebGpu { SurfaceProducerKind::WebGpu } else { SurfaceProducerKind::WebGl };
        self.create_swapchain(desc, producer)
    }

    fn create_canvas2d_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> {
        self.create_swapchain(desc, SurfaceProducerKind::Canvas2d)
    }

    fn resize_canvas_surface(&mut self, id: GpuSurfaceId, width: u32, height: u32) -> Result<(), GpuError> {
        self.sync_lost()?;
        if width > self.limits.max_texture_dim_2d || height > self.limits.max_texture_dim_2d {
            return Err(GpuError::Validation("canvas resize exceeds max_texture_dim_2d".into()));
        }
        let sw = self.surfaces.get_mut(&id)
            .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        // A resize allocates the new ring before retiring the old ring.
        // Old slots stay charged until their actual HAL destruction.
        let new_bytes = sw.ring_bytes(width, height);
        self.quota.reserve_vram_only(&self.origin, new_bytes, self.limits)?;
        if let Err(e) = sw.resize(&mut self.session, width, height) {
            self.quota.release_vram_only(&self.origin, new_bytes);
            return Err(e);
        }
        self.canvas2d_drop(id);
        Ok(())
    }

    fn destroy_canvas_surface(&mut self, id: GpuSurfaceId) {
        self.canvas2d_destroy(id);
        if let Some(mut sw) = self.surfaces.remove(&id) {
            sw.destroy_resources(&mut self.session);
        }
    }

    fn present_canvas(&mut self, id: GpuSurfaceId) -> Result<GpuCanvasSurface, GpuError> {
        self.sync_lost()?;
        self.canvas2d_resolve(id)?;
        let sw = self.surfaces.get_mut(&id)
            .ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        sw.present(&mut self.session)
    }

    fn readback_texture(&mut self, target: ReadbackTarget, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> {
        self.sync_lost()?;
        match target {
            ReadbackTarget::Canvas(sid) => {
                if let Some(pixels) = self.canvas2d_readback(sid, rect) { return pixels; }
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
            let use_shadow = !(e.usage.contains(GpuBufferUsage::STORAGE) || e.usage.contains(GpuBufferUsage::QUERY_RESOLVE))
                && e.cpu_shadow.is_some()
                && e.shadow_valid;
            (e.hal_id, use_shadow)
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
            // A storage or query-resolve buffer's shadow is stale once a pass wrote it (as in `read_buffer`).
            let current = s.shadow_valid
                && !(s.usage.contains(GpuBufferUsage::STORAGE) || s.usage.contains(GpuBufferUsage::QUERY_RESOLVE));
            let slice = s.cpu_shadow.as_ref().filter(|_| current).map(|sh| sh[src_off as usize..(src_off + len) as usize].to_vec());
            (s.hal_id, slice)
        };
        // Without buffer copies the bytes come from the CPU.
        let upload = if self.session.is_agx() && len > 0 { Some(src_bytes.clone().ok_or_else(agx::no_copies)?) } else { None };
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
        match upload {
            Some(bytes) => self.session.update_buffer(dst_hal, dst_off, &bytes),
            None => self.session.copy_buffer(src_hal, dst_hal, src_off, dst_off, len),
        }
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
        let formats = self.session.info().formats;
        let mut hal_format = texture_hal_format(desc.format, formats)?;
        if self.session.is_agx() {
            agx::check_texture(&desc)?;
            hal_format = agx::texture_format(hal_format, formats)?;
        }
        let bytes = estimate_texture_bytes(hal_format, &desc);
        self.quota.reserve_texture(&self.origin, bytes, self.limits)?;
        let texture = TextureEntry::allocate(&mut self.session, hal_format, desc, bytes, &self.limits);
        self.texture_vram_bytes = self.texture_vram_bytes.saturating_add(bytes);
        let id = GpuTextureId(self.alloc_id());
        self.textures.insert(id, texture);
        Ok(id)
    }

    fn write_texture(&mut self, dst: GpuTextureWriteDst, data: &[u8], layout: GpuTexDataLayout) -> Result<(), GpuError> {
        self.sync_lost()?;
        let extent = [layout.width, layout.height, layout.depth_or_array_layers];
        let (hal_format, stencil, packed_d24s8, written, full) = {
            let e = self.textures.get(&dst.texture)
                .ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
            if self.session.is_agx() && e.desc.format.is_depth_stencil() {
                return Err(GpuError::Unsupported("this GPU takes no depth or stencil uploads".into()));
            }
            let packed_d24s8 = dst.aspect == GpuTextureAspect::All
                && e.desc.format == GpuTextureFormat::Depth24PlusStencil8;
            if packed_d24s8 {
                if e.desc.sample_count > 1 {
                    return Err(GpuError::Validation("a multisampled texture cannot be copied to or from a buffer".into()));
                }
                e.check_region(dst.mip_level, dst.origin, extent)?;
            } else {
                check_buffer_copy(e, dst.mip_level, dst.origin, extent, dst.aspect, 0, CopyDir::Write)?;
            }
            // A stencil write into a HAL depth-stencil texel moves its stencil byte alone, unless packed WebGL upload.
            let stencil = !packed_d24s8 && e.desc.format.has_stencil() && dst.aspect != GpuTextureAspect::DepthOnly;
            let written = if stencil { ASPECT_STENCIL } else { e.aspects() };
            let full = dst.origin[0] == 0 && dst.origin[1] == 0
                && (layout.width, layout.height) == mip_extent(e.desc.width, e.desc.height, dst.mip_level);
            (e.hal_format, stencil, packed_d24s8, written, full)
        };
        if extent.contains(&0) {
            return Ok(());
        }
        if dst.mip_level > 0 && self.session.is_agx() { return Err(agx::no_levels()); }
        texture::validate_write_footprint(data, &layout, if stencil { hal_fmt::R8 } else { hal_format })?;
        let rect = [dst.origin[0], dst.origin[1], layout.width, layout.height];
        for d in 0..layout.depth_or_array_layers {
            let layer = dst.origin[2] + d;
            let sub = self.textures[&dst.texture].hal_slice(dst.mip_level, layer)?;
            // A partial write keeps the texels around it, a stencil write the depth beside it.
            let combined = stencil && self.textures.get(&dst.texture).is_some_and(|e| e.desc.format.has_depth());
            if !full || combined {
                ensure_texture_subresource_initialized(&mut self.textures, &mut self.session, dst.texture, dst.mip_level, layer)?;
            }
            let texels = if stencil {
                // Stencil bytes unpack as one-byte texels, then fill the stencil byte of the
                // texels the subresource holds (its depth, or nothing for Stencil8).
                let bytes = unpack_texture_slice(data, &layout, hal_fmt::R8, d)?;
                if combined && self.session.update_stencil_plane(sub.id, sub.mip, rect, sub.slice, &bytes) {
                    if full {
                        if let Some(t) = self.textures.get_mut(&dst.texture) { t.mark_aspects(dst.mip_level, layer, written, true); }
                    }
                    continue;
                }
                let mut texels = if combined {
                    let t = self.textures.get(&dst.texture).ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
                    let (status, texels) = readback_subresource(&mut self.session, t, dst.mip_level, layer, rect)?;
                    if status != readback::NATIVE {
                        return Err(GpuError::Unsupported(format!("writing stencil beside depth: the backend reads no depth back (status {status})")));
                    }
                    texels
                } else {
                    texture::zero_subresource_bytes(hal_format, layout.width, layout.height)?
                };
                merge_stencil(hal_format, &mut texels, &bytes)?;
                texels
            } else {
                let mut texels = unpack_texture_slice(data, &layout, hal_format, d)?;
                if packed_d24s8 {
                    // Convert GL little-endian `(depth24 << 8) | stencil` (`[s, d0, d1, d2]`) into HAL `[d0, d1, d2, s]`.
                    for px in texels.chunks_exact_mut(4) {
                        px.rotate_left(1);
                    }
                }
                texels
            };
            self.session.update_subresource(sub.id, sub.volume, sub.mip, rect, sub.slice, &texels);
            if full {
                if let Some(e) = self.textures.get_mut(&dst.texture) { e.mark_aspects(dst.mip_level, layer, written, true); }
            }
        }
        Ok(())
    }

    fn copy_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> {
        self.copy_texture_op(op, false)
    }

    fn resolve_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> {
        self.copy_texture_op(op, true)
    }

    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError> {
        self.sync_lost()?;
        let (hal_id, layers) = {
            let t = self.textures.get(&id).ok_or_else(|| GpuError::Validation("unknown texture id".into()))?;
            if t.desc.mip_level_count > 1 && self.session.is_agx() { return Err(agx::no_levels()); }
            (t.hal_id, t.desc.depth_or_array_layers.max(1))
        };
        for layer in 0..layers {
            ensure_texture_subresource_initialized(&mut self.textures, &mut self.session, id, 0, layer)?;
        }
        if hal_id == HalId::NONE {
            texture_copy::generate_slice_mips(&mut self.session, &self.textures[&id])?;
        } else {
            self.session.generate_mips(hal_id);
        }
        if let Some(t) = self.textures.get_mut(&id) { t.mark_all_initialized(); }
        Ok(())
    }

    fn destroy_texture(&mut self, id: GpuTextureId) {
        if let Some(e) = self.textures.remove(&id) {
            self.quota.release_texture(&self.origin, e.bytes);
            self.texture_vram_bytes = self.texture_vram_bytes.saturating_sub(e.bytes);
            e.destroy(&mut self.session);
        }
    }

    /// The 2D canvas kit is WGSL: a GPU without a web shader compiler leaves canvases on the CPU.
    fn supports_canvas2d(&self) -> bool {
        self.api == Web3dApi::WebGpu && !self.session.is_headless() && hal_dialect_to_shader_target(self.hal_dialect()).is_ok()
    }

    // A lost device answers as lost, as for every other op, before it answers as unable.
    fn canvas2d_execute(&mut self, target: GpuSurfaceId, ops: &[GpuCanvas2dOp]) -> Result<(), GpuError> {
        self.canvas2d_run(target, ops)
    }
    fn canvas2d_video(&mut self, target: GpuSurfaceId, video: &makepad_web_types::gpu::GpuCanvas2dVideo<'_>) -> Result<bool, GpuError> {
        self.canvas2d_draw_video(target, video)
    }

    fn upload_video_texture(&mut self, desc: VideoTextureUploadDesc) -> Result<(), GpuError> {
        self.canvas2d_upload(desc)
    }

    fn compile_webgl_shader(&mut self, source: &str, stage: GpuShaderStage, is_webgl2: bool) -> Result<(), GpuError> {
        self.sync_lost()?;
        validate_webgl_shader(source, stage, is_webgl2, &self.shader_limits)
    }

    fn supports_noperspective(&self) -> bool {
        matches!(hal_dialect_to_shader_target(self.session.info().dialect), Ok(t) if t != ShaderTargetDialect::GlslEs300)
    }

    fn first_provoking_vertex(&self) -> bool {
        matches!(hal_dialect_to_shader_target(self.session.info().dialect), Ok(t) if t != ShaderTargetDialect::GlslEs300)
    }

    fn samples_stencil(&self) -> bool {
        // The view copies the stencil plane, which the other backends do not read back.
        matches!(self.session.info().backend, makepad_hal::backend_id::METAL | makepad_hal::backend_id::VULKAN)
    }

    fn compile_webgl_shader_with_exts(&mut self, source: &str, stage: GpuShaderStage, is_webgl2: bool, glsl_exts: u32) -> Result<(), GpuError> {
        self.sync_lost()?;
        validate_webgl_shader_with_exts(source, stage, is_webgl2, glsl_exts, &self.shader_limits)
    }

    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        let exts = if req.is_webgl2 { 0 } else { makepad_web_types::GLSL_EXT_ALL_WEBGL1 };
        self.compile_webgl_program_with_exts(req, 0, exts)
    }

    fn compile_webgl_program_with_exts(
        &mut self, req: WebGlProgramCompileReq, vs_glsl_exts: u32, fs_glsl_exts: u32,
    ) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        self.sync_lost()?;
        let compiled = self.webgl_compiler().compile(&req, vs_glsl_exts, fs_glsl_exts)?;
        Ok(self.add_webgl_program(compiled))
    }

    fn begin_webgl_shader(&mut self, source: &str, stage: GpuShaderStage, is_webgl2: bool, glsl_exts: u32) -> Option<GpuCompileId> {
        self.sync_lost().ok()?;
        let (source, limits) = (source.to_string(), self.shader_limits);
        let job = self.compile_pool.spawn(move || validate_webgl_shader_with_exts(&source, stage, is_webgl2, glsl_exts, &limits));
        Some(self.add_compile(PendingCompile::Shader(job)))
    }

    fn begin_webgl_program(
        &mut self, req: &WebGlProgramCompileReq, vs_glsl_exts: u32, fs_glsl_exts: u32, shaders: [Option<GpuCompileId>; 2],
    ) -> Option<GpuCompileId> {
        self.sync_lost().ok()?;
        let (req, compiler) = (req.clone(), self.webgl_compiler());
        let shaders = shaders.map(|id| match self.compiles.get(&id?) {
            Some(PendingCompile::Shader(job)) => Some(job.clone()),
            _ => None,
        });
        let job = self.compile_pool.spawn(move || {
            if shaders.iter().flatten().any(|shader| shader.wait().is_err()) {
                return Err(GpuError::ShaderCompile("Missing compiled vertex or fragment shader".into()));
            }
            compiler.compile(&req, vs_glsl_exts, fs_glsl_exts)
        });
        Some(self.add_compile(PendingCompile::Program(job)))
    }

    fn finish_webgl_shader(&mut self, id: GpuCompileId) -> Result<(), GpuError> {
        self.sync_lost()?;
        match self.compiles.remove(&id) {
            Some(PendingCompile::Shader(job)) => job.take(),
            _ => Err(GpuError::Validation("unknown shader compile".into())),
        }
    }

    fn finish_webgl_program(&mut self, id: GpuCompileId) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        self.sync_lost()?;
        match self.compiles.remove(&id) {
            Some(PendingCompile::Program(job)) => Ok(self.add_webgl_program(job.take()?)),
            _ => Err(GpuError::Validation("unknown program compile".into())),
        }
    }

    fn cancel_webgl_compile(&mut self, id: GpuCompileId) {
        self.compiles.remove(&id);
    }

    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError> {
        self.sync_lost()?;
        let refl = validate_wgsl_module(source, hal_dialect_to_shader_target(self.session.info().dialect)?, &self.shader_limits)?;
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, ShaderEntry::Wgsl(WgslShader { source: source.to_string() }));
        Ok((id, refl))
    }

    fn destroy_shader(&mut self, id: GpuShaderId) {
        self.shaders.remove(&id);
    }

    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> {
        let id = self.begin_render_pipeline(desc)?;
        self.finish_render_pipeline(id)?;
        Ok(id)
    }

    fn begin_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> {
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
            .and_then(|b| {
                use makepad_hal::types::info_flags;
                if self.session.is_headless() { return Ok(b); }
                let flags = self.session.info().flags;
                let writes = b.layout.as_ref().is_some_and(|l| l.storage_images || l.storage_writable.contains(&true));
                if writes && flags & info_flags::FRAGMENT_STORAGE_WRITES == 0 {
                    return Err(GpuError::Unsupported("this device's fragment shaders cannot write storage buffers or images".into()));
                }
                if desc.unclipped_depth && flags & info_flags::DEPTH_CLAMP == 0 {
                    return Err(GpuError::Unsupported("this device cannot clamp depth".into()));
                }
                Ok(b)
            })
        {
            Ok(b) => b,
            Err(e) => { self.quota.release_pipeline(&self.origin); return Err(e); }
        };
        let hal_id = self.session.begin_pipeline(built.dialect, &built.blob);
        let vsig = vertex_layout_signature(&desc.vertex_buffers);
        let mut float_inputs = 0u32;
        if let Some(ShaderEntry::WebGl(shader)) = self.shaders.get(&desc.shader) {
            use makepad_web_types::GpuShaderVarType as T;
            for a in &shader.reflection.attributes {
                if matches!(a.var_type, T::Float | T::Vec2 | T::Vec3 | T::Vec4 | T::Mat2 | T::Mat3 | T::Mat4
                    | T::Mat2x3 | T::Mat2x4 | T::Mat3x2 | T::Mat3x4 | T::Mat4x2 | T::Mat4x3) {
                    let columns = match a.var_type {
                        T::Mat2 | T::Mat2x3 | T::Mat2x4 => 2,
                        T::Mat3 | T::Mat3x2 | T::Mat3x4 => 3,
                        T::Mat4 | T::Mat4x2 | T::Mat4x3 => 4,
                        _ => 1,
                    };
                    let end = a.location.saturating_add(columns * a.size.max(1)).min(u32::BITS);
                    for location in a.location..end { float_inputs |= 1 << location; }
                }
            }
        }
        let id = GpuRenderPipelineId(self.alloc_id());
        self.render_pipelines.insert(id, RenderPipelineEntry {
            hal_id, desc, render_state: built.render_state, vertex_sig: vsig, float_inputs,
            vertex_stride_words: built.vertex_stride_words,
            instance_stride_words: built.instance_stride_words,
            texture_slots: built.texture_slots,
            storage_slots: built.storage_slots,
            custom_ubo_count: built.custom_ubo_count,
            layout: built.layout,
        });
        Ok(id)
    }

    fn finish_render_pipeline(&mut self, id: GpuRenderPipelineId) -> Result<(), GpuError> {
        let entry = self.render_pipelines.get(&id)
            .ok_or_else(|| GpuError::Validation("unknown render pipeline".into()))?;
        if let Err(e) = self.session.finish_pipeline(entry.hal_id) {
            self.destroy_render_pipeline(id);
            return Err(e);
        }
        Ok(())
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
            .and_then(|b| check_workgroup_limits(b.compute_desc.workgroup, b.workgroup_storage_size, &self.limits).map(|()| b))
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
                    if let ([], Some(depth)) = (color_attachments.as_slice(), depth_stencil_attachment) {
                        self.remember_samples(*depth, commands);
                    }
                }
                GpuCommand::ComputePass { commands, .. } => self.execute_compute_pass(commands)?,
                GpuCommand::CopyBufferToBuffer { src, src_offset, dst, dst_offset, size } => {
                    self.copy_buffer(*src, *src_offset, *dst, *dst_offset, *size)?;
                }
                GpuCommand::ClearBuffer { buffer, offset, size } => self.clear_buffer(*buffer, *offset, *size)?,
                GpuCommand::CopyTexture(op) => self.copy_texture(*op)?,
                GpuCommand::GenerateMipmaps(tex) => self.generate_mipmaps(*tex)?,
                GpuCommand::SignalFence(fence_id) => {
                    self.session.signal_fence(*fence_id);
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
    fn canvas2d_shared_slots_grow_only_when_readers_overlap() {
        use makepad_hal::types::readback;
        use makepad_web_types::{GpuCanvas2dDraw, GpuCanvas2dOp, GpuCanvasBacking, GpuFenceToken, GpuSurfaceBroker};

        let backend = HalGpuBackend::new().for_surface_owner(7, 9);
        let mut dev = backend.create_hal_device("https://frames.test", Web3dApi::WebGpu).unwrap();
        assert!(!dev.is_headless(), "the pixel test requires a hardware HAL");
        let broker = dev.surface_broker().clone();
        let frames = backend.host_frames();
        let id = dev.create_canvas2d_surface(CanvasSurfaceDesc {
            width: 4, height: 4, format: GpuTextureFormat::Bgra8Unorm, depth: false,
            antialias: false, premultiplied_alpha: false, ..Default::default()
        }).unwrap();
        assert_eq!(broker.producer_kind(id), Some(SurfaceProducerKind::Canvas2d));
        assert_eq!(backend.stats_snapshot().total_vram_bytes, 3 * 64);
        assert_eq!((frames.len(), broker.stats().live_allocations, broker.stats().live_vram_bytes), (1, 1, 64));
        let mut held = Vec::new();
        let mut cold_growth = 0;
        let mut steady_growth = 0;
        for batch in 0..3 {
            for i in 0..3 {
                let red: u8 = 23 + batch * 60 + i * 19;
                dev.canvas2d_execute(id, &[GpuCanvas2dOp::FillRect {
                    rect: [0., 0., 4., 4.], color: [f32::from(red) / 255., 0., 0., 1.], draw: GpuCanvas2dDraw::default(),
                }]).unwrap();
                let start = dev.session.blocking_pumps();
                let frame = dev.present_canvas(id).unwrap();
                let waits = dev.session.blocking_pumps() - start;
                if batch == 0 { cold_growth += waits; } else { steady_growth += waits; }
                let token = frame.lease_token().unwrap();
                assert_eq!(token.slot.slot_index, u16::from(i));
                let meta = frames.get(token.into()).unwrap();
                let GpuCanvasBacking::SharedNative { handle, .. } = &frame.backing else { panic!("native sharing required") };
                assert_ne!(*handle, 0);
                assert_eq!((meta.handle, meta.revision), (*handle, token.frame_seq));
                let count = if batch == 0 { usize::from(i) + 1 } else { 3 };
                assert_eq!((frames.len(), broker.stats().live_allocations), (count, count));
                assert_eq!(broker.stats().live_vram_bytes, count as u64 * 64);
                held.push((red, frame));
            }
            assert!(matches!(dev.present_canvas(id), Err(GpuError::QuotaExceeded(_))));
            for (red, frame) in held.drain(..) {
                let token = frame.lease_token().unwrap();
                let tex = broker.texture(token.backing_alloc).unwrap();
                let (status, mut px) = dev.session.readback_texture(tex, [0, 0, 1, 1]).unwrap();
                assert!(matches!(status, readback::NATIVE | readback::OK));
                if status == readback::NATIVE { px.swap(0, 2); }
                assert_eq!(px, [red, 0, 0, 255]);
            }
        }
        assert_eq!(steady_growth, 0);
        assert_eq!(broker.stats().backpressure_events, 3);
        eprintln!("canvas2d resident=1,2,3 overlap=3 pixels=9 growth_pumps={cold_growth} steady_pumps={steady_growth}");
        let frame = dev.present_canvas(id).unwrap();
        let token = frame.lease_token().unwrap();
        let texture = broker.texture(token.backing_alloc).unwrap();
        dev.session.readback_texture(texture, [0, 0, 1, 1]).unwrap();
        frame.lease.as_ref().unwrap().record_gpu_read_fence(17);
        dev.resize_canvas_surface(id, 8, 8).unwrap();
        assert_eq!((frames.len(), broker.stats().live_vram_bytes), (2, 64 + 8 * 8 * 4));
        dev.resize_canvas_surface(id, 4, 4).unwrap();
        assert_eq!((frames.len(), broker.stats().live_vram_bytes), (2, 64 * 2));
        drop(dev);
        drop(frame);
        assert_eq!(backend.stats_snapshot().total_vram_bytes, 64);
        assert!(broker.on_fence_complete(GpuFenceToken(16)).is_empty());
        assert_eq!(broker.on_fence_complete(GpuFenceToken(17)), vec![token.backing_alloc]);
        assert_eq!(backend.stats_snapshot().total_vram_bytes, 0);
        assert_eq!((frames.len(), broker.stats().live_allocations), (0, 0));
    }

    #[test]
    fn w2c_hal_session_zero_sync_wait_frame_and_6state_leases() {
        use makepad_hal::types::readback;
        use makepad_web_types::{
            GpuCanvasBacking, GpuComputePassCmd, GpuFenceToken, GpuLoadOp, GpuResourceBinding,
            GpuStoreOp, GpuSurfaceBroker, SurfaceSlotState,
        };

        let backend = HalGpuBackend::new().for_surface_owner(7, 9);
        let mut dev = backend.create_hal_device("https://frames.test", Web3dApi::WebGpu).unwrap();
        assert!(!dev.is_headless(), "the pixel test requires a hardware HAL");
        let broker = dev.surface_broker().clone();
        let surface = dev.create_canvas_surface(CanvasSurfaceDesc {
            width: 4, height: 4, format: GpuTextureFormat::Bgra8Unorm, antialias: false, depth: false,
            ..Default::default()
        }).unwrap();
        let (shader, _) = dev.compile_wgsl_module(
            "@group(0) @binding(0) var<storage, read_write> count: u32;
             @compute @workgroup_size(1) fn main() { count = count + 1u; }"
        ).unwrap();
        let pipe = dev.create_compute_pipeline(GpuComputePipelineDesc {
            shader, entry_point: "main".into(), constants: Vec::new(), label: None,
        }).unwrap();
        let count = dev.create_buffer(GpuBufferDesc {
            size: 4, usage: GpuBufferUsage::STORAGE.union(GpuBufferUsage::MAP_READ), label: None,
        }).unwrap();
        let compute = GpuCommand::ComputePass {
            label: None,
            commands: vec![
                GpuComputePassCmd::SetPipeline(pipe),
                GpuComputePassCmd::SetBindings(vec![GpuResourceBinding::StorageBuffer {
                    group: 0, binding: 0, buffer: count, offset: 0, size: None, read_only: false,
                }]),
                GpuComputePassCmd::DispatchWorkgroups { x: 1, y: 1, z: 1 },
            ],
        };
        let mut frames_presented = 0;
        let mut signals = Vec::new();
        let mut held = Vec::new();
        let mut last_incarnation = None;
        let mut sync_wait_frame_calls = 0;
        for n in 1..=60u8 {
            let start = dev.session.blocking_pumps();
            dev.submit(&[compute.clone(), GpuCommand::RenderPass {
                label: None,
                color_attachments: vec![GpuColorAttachment {
                    target: GpuRenderTarget::Canvas(surface), resolve_target: None, view_format: None,
                    load_op: GpuLoadOp::Clear([f64::from(n) / 255.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                }],
                depth_stencil_attachment: None, commands: Vec::new(),
            }, GpuCommand::SignalFence(u64::from(n))]).unwrap();
            let after_draw = dev.session.blocking_pumps();
            let frame = dev.present_canvas(surface).unwrap();
            let token = frame.lease_token().unwrap();
            sync_wait_frame_calls += after_draw - start;
            if matches!(frame.backing, GpuCanvasBacking::SharedNative { .. }) {
                sync_wait_frame_calls += dev.session.blocking_pumps() - after_draw;
            }
            assert_eq!(token.frame_seq, u64::from(n));
            assert_eq!(frame.width, if n <= 31 { 4 } else { 8 });
            if n == 31 {
                last_incarnation = Some(token.slot.surface_incarnation);
                frame.lease.as_ref().unwrap().record_gpu_read_fence(21);
                dev.resize_canvas_surface(surface, 8, 8).unwrap();
            }
            if n > 31 { assert_eq!(Some(token.slot.surface_incarnation - 1), last_incarnation); }
            held.push((n, frame));
            if n % 3 != 0 { continue; }
            if n == 60 {
                assert!(broker.revoke_process(9).is_empty());
                assert_eq!(broker.stats().sigkill_revocations, 1);
            }
            // Read only after all three submissions, through the actual backing
            // that crossed presentation. An overwritten slot fails on its colour.
            for (red, frame) in held.drain(..) {
                let t = frame.lease_token().unwrap();
                assert!(matches!(broker.state(t.slot), Some(SurfaceSlotState::CompositorOwned { .. })));
                let tex = broker.texture(t.backing_alloc).unwrap();
                let pixels = match &frame.backing {
                    GpuCanvasBacking::CpuRgba8 { pixels, .. } => pixels[..4].to_vec(),
                    GpuCanvasBacking::SharedNative { handle, .. } => {
                        assert_ne!(*handle, 0);
                        let (status, mut px) = dev.session.readback_texture(tex, [0, 0, 1, 1]).unwrap();
                        assert!(matches!(status, readback::NATIVE | readback::OK));
                        if status == readback::NATIVE { px.swap(0, 2); }
                        px
                    }
                };
                assert_eq!(pixels, [red, 0, 0, 255]);
                frames_presented += 1;
                drop(frame);
                if red == 31 {
                    broker.on_fence_complete(GpuFenceToken(20));
                    assert_eq!(broker.texture(t.backing_alloc), Some(tex));
                    broker.on_fence_complete(GpuFenceToken(21));
                    assert_eq!(broker.texture(t.backing_alloc), None);
                }
            }
            for event in dev.poll() {
                if let GpuDeviceEvent::SubmissionComplete { fence_id } = event { signals.push(fence_id); }
            }
        }
        assert_eq!(dev.read_buffer(count, 0, 4).unwrap(), 60u32.to_le_bytes());
        assert_eq!(signals, (1..=60).collect::<Vec<_>>());
        assert_eq!(frames_presented, 60);
        assert_eq!(sync_wait_frame_calls, 0);
        assert!(dev.session.poll_completed_fence().0 >= 120);
        assert_eq!(broker.stats().live_allocations, 0);
        assert_eq!(broker.stats().live_vram_bytes, 0);
    }

    #[test]
    fn adapter_buckets_respect_device_and_policy() {
        let info = makepad_hal::HalInfo {
            backend: makepad_hal::backend_id::VULKAN,
            max_texture: 32_768,
            ..Default::default()
        };
        let policy = GpuLimits::DEFAULT;
        let desktop = context_limits(policy, Web3dApi::WebGpu, info);
        assert_eq!(desktop.max_texture_dim_2d, 16_384);
        assert_eq!(desktop.max_texture_array_layers, policy.max_texture_array_layers);
        assert!(desktop.max_draws_per_frame > policy.max_draws_per_frame);
        let tight = GpuLimits { max_texture_dim_2d: 4096, max_draws_per_frame: 8, ..policy };
        assert_eq!(context_limits(tight, Web3dApi::WebGpu, info), tight);
        let smaller = makepad_hal::HalInfo { max_texture: 8192, ..info };
        assert_eq!(context_limits(policy, Web3dApi::WebGpu, smaller).max_texture_dim_2d, 8192);
    }

    #[test]
    fn the_default_origin_vram_grows_with_the_device_in_buckets() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        let vram = |limits: GpuLimits, working_set: u64| {
            let info = makepad_hal::HalInfo { backend: makepad_hal::backend_id::METAL, working_set, ..Default::default() };
            context_limits(limits, Web3dApi::WebGpu, info).max_vram_bytes_per_origin
        };
        let policy = GpuLimits::DEFAULT;
        // A 32 GB and a 16 GB Mac, an 8 GiB card, a 4 GiB one, a 256 MiB device, one unreported.
        for (working_set, expected) in [(21 * GIB + 512 * MIB, 2 * GIB), (10 * GIB + 683 * MIB, GIB), (8 * GIB, GIB), (4 * GIB, 512 * MIB), (256 * MIB, 256 * MIB), (0, 512 * MIB)] {
            assert_eq!(vram(policy, working_set), expected, "working set {working_set}");
        }
        assert_eq!(vram(policy, 1 << 50), 2 * GIB, "the bucket stops at 2 GiB");
        // A caller's own quota is kept, within the device.
        assert_eq!(vram(GpuLimits { max_vram_bytes_per_origin: 128 * MIB, ..policy }, 32 * GIB), 128 * MIB);
        assert_eq!(vram(GpuLimits { max_vram_bytes_per_origin: 4 * GIB, ..policy }, 2 * GIB), 2 * GIB);
        assert_eq!(policy.max_buffer_size, context_limits(policy, Web3dApi::WebGpu, makepad_hal::HalInfo {
            backend: makepad_hal::backend_id::METAL, working_set: 32 * GIB, ..Default::default() }).max_buffer_size, "a larger quota changed the buffer limit");
    }

    #[test]
    fn adapter_never_promises_more_than_the_session_can_execute() {
        let info = makepad_hal::HalInfo {
            backend: makepad_hal::backend_id::VULKAN,
            session: 1, flags: makepad_hal::info_flags::COMPUTE,
            max_texture: 4096, max_volume_dimension: 512,
            max_workgroup_invocations: 128, max_workgroup_size: [128, 64, 32],
            working_set: 64 << 20, max_buffer: 32 << 20,
            ..Default::default()
        };
        let limits = context_limits(GpuLimits::DEFAULT, Web3dApi::WebGpu, info);
        assert_eq!(limits.max_texture_dim_2d, 4096);
        assert_eq!(limits.max_texture_dim_3d, 512);
        assert_eq!(limits.max_compute_invocations, 128);
        assert_eq!(limits.max_compute_workgroup_size, [128, 64, 32]);
        assert_eq!(limits.max_storage_buffers_per_stage, 0);
        assert_eq!(limits.max_vram_bytes_per_origin, 64 << 20);
        assert_eq!(limits.max_buffer_size, 32 << 20);
    }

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

            // 2D canvas ops and host surface uploads are not this device's yet: it says so
            // while it lives, and says it is lost once it is.
            use makepad_web_types::{GpuUnpack, GpuUploadChannels, SurfaceLeaseToken, SurfaceSlotId};
            let canvas = GpuSurfaceId(1);
            let upload = VideoTextureUploadDesc {
                source: SurfaceLeaseToken {
                    context_id: 1, process_incarnation: 1,
                    slot: SurfaceSlotId { surface_id: canvas, surface_incarnation: 1, slot_index: 0 }, frame_seq: 1, backing_alloc: 1,
                },
                source_revision: 1, source_rect: [0, 0, 2, 2], origin_clean: true,
                dst: GpuTextureWriteDst { texture: GpuTextureId(1), mip_level: 0, origin: [0; 3], aspect: GpuTextureAspect::All },
                dst_size: [2, 2], format: GpuTextureFormat::Rgba8Unorm, channels: GpuUploadChannels::Rgba, unpack: GpuUnpack::default(),
            };
            assert!(!dev.supports_canvas2d());
            assert!(matches!(dev.canvas2d_execute(canvas, &[]), Err(GpuError::Unsupported(_))));
            assert!(matches!(dev.upload_video_texture(upload), Err(GpuError::Unsupported(_))));
            dev.lose_context("test");
            assert!(matches!(dev.canvas2d_execute(canvas, &[]), Err(GpuError::ContextLost(_))));
            assert!(matches!(dev.upload_video_texture(upload), Err(GpuError::ContextLost(_))));
        }
    }

    #[test]
    fn integer_clears_carry_exact_bits() {
        use makepad_hal::types::format as f;
        let bits = |c: [f32; 4]| c.map(f32::to_bits);
        let u = texture::clear_slot_value(f::R32UINT, [4294967295.0, 16777217.0, 0.0, 1.0]);
        assert_eq!(bits(u), [u32::MAX, 16777217, 0, 1]);
        let i = texture::clear_slot_value(f::RGBA32SINT, [-2147483648.0, 2147483647.0, -1.0, 0.0]);
        assert_eq!(bits(i), [i32::MIN as u32, i32::MAX as u32, u32::MAX, 0]);
        assert_eq!(texture::clear_slot_value(f::RGBA8, [0.5, 1.0, 0.0, 0.25]), [0.5, 1.0, 0.0, 0.25]);
    }
}
