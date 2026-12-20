#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::display_list::FilterOp;
use crate::gpu_policy::{
    GpuLimits, GpuServiceStats, OriginGpuStats, SanitizedAdapterInfo, Web3dApi,
};
use crate::gpu_surface::{GpuSurfaceRegistry, SurfaceLeaseToken};
use crate::gpu_types::{
    CanvasSurfaceDesc, GpuBufferDesc, GpuBufferId, GpuCanvasBacking, GpuCanvasSurface, GpuCommand,
    GpuCompileId, GpuComputePipelineDesc, GpuComputePipelineId, GpuDeviceEvent, GpuDeviceId,
    GpuRenderPipelineDesc, GpuRenderPipelineId, GpuShaderId, GpuSurfaceId, GpuTexDataLayout,
    GpuTextureCopyOp, GpuTextureDesc, GpuTextureFormat, GpuTextureId, GpuTextureWriteDst, ReadbackTarget,
    WebGlProgramCompileReq, WebGlProgramReflection, WebGlShaderVersion, WgslModuleReflection,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuError {
    ContextLost(String),
    OutOfMemory(String),
    QuotaExceeded(String),
    Validation(String),
    ShaderCompile(String),
    Unsupported(String),
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContextLost(m) => write!(f, "GPU context lost: {m}"),
            Self::OutOfMemory(m) => write!(f, "GPU out of memory: {m}"),
            Self::QuotaExceeded(m) => write!(f, "GPU quota exceeded: {m}"),
            Self::Validation(m) => write!(f, "GPU validation error: {m}"),
            Self::ShaderCompile(m) => write!(f, "GPU shader compile error: {m}"),
            Self::Unsupported(m) => write!(f, "GPU unsupported operation: {m}"),
        }
    }
}

impl std::error::Error for GpuError {}

/// Renderer startup data. No device, surface or permission travels with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuInitInfo {
    pub adapter_info: SanitizedAdapterInfo,
    pub limits: GpuLimits,
    pub supports_shader_f16: bool,
    pub blends_float32: bool,
}

impl GpuInitInfo {
    pub fn from_backend(backend: &dyn GpuBackend) -> Self {
        Self {
            adapter_info: backend.adapter_info(),
            limits: backend.limits(),
            supports_shader_f16: backend.supports_shader_f16(),
            blends_float32: backend.blends_float32(),
        }
    }
}

// --- Host surfaces and 2D canvases on the GPU: plain data, as every device argument ---

/// How a canvas draw goes onto what is there: `globalCompositeOperation`. The blend modes
/// composite source-over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuCompositeOp {
    #[default]
    SourceOver, SourceIn, SourceOut, SourceAtop, DestinationOver, DestinationIn, DestinationOut, DestinationAtop,
    Lighter, Copy, Xor, Multiply, Screen, Overlay, Darken, Lighten, ColorDodge, ColorBurn, HardLight, SoftLight,
    Difference, Exclusion, Hue, Saturation, Color, Luminosity, Clear,
}

/// What limits a canvas draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuCanvas2dClip {
    #[default]
    None,
    /// Device pixels `[x, y, width, height]`.
    Rect([u32; 4]),
    /// A single-channel coverage texture of the canvas's size.
    Mask(GpuTextureId),
}

/// `shadowOffsetX/Y`, `shadowBlur` and `shadowColor`, in device pixels and straight alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuCanvas2dShadow {
    pub offset: [f32; 2],
    pub blur: f32,
    pub color: [f32; 4],
}

/// The drawing state one canvas op runs under.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuCanvas2dDraw {
    /// `[a, b, c, d, e, f]` from the op's own space to device pixels.
    pub transform: [f32; 6],
    pub clip: GpuCanvas2dClip,
    pub global_alpha: f32,
    pub composite: GpuCompositeOp,
    /// `filter`: applied in order to what the op draws, before it is composited.
    pub filters: Vec<FilterOp>,
    pub shadow: Option<GpuCanvas2dShadow>,
}

impl Default for GpuCanvas2dDraw {
    fn default() -> Self {
        Self {
            transform: [1., 0., 0., 1., 0., 0.], clip: GpuCanvas2dClip::None, global_alpha: 1.0,
            composite: GpuCompositeOp::SourceOver, filters: Vec::new(), shadow: None,
        }
    }
}

/// A local decoded video draw. The frame and its native lease stay in the
/// producer's process. Serialized canvas commands can name only brokered frames.
pub struct GpuCanvas2dVideo<'a> {
    pub frame: &'a crate::media::VideoFrameSurface,
    pub source_rect: [f32; 4],
    pub dest_rect: [f32; 4],
    pub smoothing: bool,
    pub origin_clean: bool,
    pub draw: &'a GpuCanvas2dDraw,
}

/// What `drawImage` samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuCanvas2dSource {
    /// One frame of a host surface (a video, a canvas of another document), pinned when
    /// script made the call. The draw samples that frame however much later the GPU runs it.
    Lease(SurfaceLeaseToken),
    /// A canvas of this device as it is when the op's turn comes. It may be the target
    /// itself: the op then reads what was there before it writes.
    Canvas(GpuSurfaceId),
    /// A texture of this device, such as an uploaded bitmap.
    Texture(GpuTextureId),
}

/// One step on a 2D canvas whose pixels live on the GPU. The canvas keeps its pixels from one
/// batch to the next; a batch runs in order.
#[derive(Clone, Debug, PartialEq)]
pub enum GpuCanvas2dOp {
    /// Replaces device pixels `[x, y, width, height]` with straight-alpha RGBA8 rows, top
    /// first, in the canvas's colour space: `putImageData`, and a canvas moving from CPU
    /// memory to the GPU. No state applies.
    PutPixels { rect: [u32; 4], rgba8: Arc<Vec<u8>> },
    /// Fills the rectangle `[x, y, width, height]` with one straight-alpha colour.
    /// `clearRect` is this with `composite: Clear`.
    FillRect { rect: [f32; 4], color: [f32; 4], draw: GpuCanvas2dDraw },
    /// `drawImage`: the part `source_rect` of the source, as displayed, into `dest_rect`.
    /// `smoothing` is `imageSmoothingEnabled`. A source script may not read taints the
    /// canvas: `origin_clean` is what the caller knows, and a host that resolves a lease
    /// holds it to the grant.
    DrawImage {
        source: GpuCanvas2dSource,
        source_rect: [f32; 4],
        dest_rect: [f32; 4],
        smoothing: bool,
        origin_clean: bool,
        draw: GpuCanvas2dDraw,
    },
}

/// Which source channels an upload keeps, as WebGL's `format` names them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuUploadChannels {
    #[default]
    Rgba,
    /// Alpha becomes one.
    Rgb,
    Rg,
    Red,
    Alpha,
    Luminance,
    LuminanceAlpha,
}

/// The colour conversion of an upload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuUnpackColor {
    /// The source's encoded values, unconverted (`UNPACK_COLORSPACE_CONVERSION_WEBGL: NONE`).
    None,
    #[default]
    Srgb,
    DisplayP3,
}

/// How source pixels become texels: WebGL's `UNPACK_*` state, WebGPU's destination options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuUnpack {
    pub flip_y: bool,
    pub premultiply_alpha: bool,
    pub color: GpuUnpackColor,
}

/// Copies one pinned frame of a host surface into a texture without its pixels passing
/// through the caller: `texImage2D`, `texSubImage2D` and `copyExternalImageToTexture` of a
/// video or a canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VideoTextureUploadDesc {
    /// The frame, pinned when script made the call.
    pub source: SurfaceLeaseToken,
    /// The source's content revision at the call. A lease that is not of it fails the upload:
    /// no other frame is sampled in its place.
    pub source_revision: u64,
    /// The part of the frame, as displayed, `[x, y, width, height]`.
    pub source_rect: [u32; 4],
    /// Whether script of the calling origin may read the source. A host that resolves the
    /// lease holds this to the grant.
    pub origin_clean: bool,
    /// The texture, its mip level, and the texel (and layer) the copy starts at.
    pub dst: GpuTextureWriteDst,
    /// Texels written. A size other than the source part's scales the copy.
    pub dst_size: [u32; 2],
    /// The texel format and component type the caller declared; the texture must have it.
    pub format: GpuTextureFormat,
    pub channels: GpuUploadChannels,
    pub unpack: GpuUnpack,
}

/// Process-wide or IPC-backed 3D GPU service injected into `RuntimeConfig::gpu_backend`.
pub trait GpuBackend: Send + Sync {
    fn adapter_info(&self) -> SanitizedAdapterInfo;
    fn limits(&self) -> GpuLimits;
    /// Whether shaders run `f16` natively (the WebGPU `shader-f16` feature).
    fn supports_shader_f16(&self) -> bool {
        false
    }
    /// Whether render targets of 32-bit floats blend (the WebGPU `float32-blendable` feature).
    fn blends_float32(&self) -> bool {
        false
    }
    /// Create a logical device scoped to `origin` (enforces `max_contexts_per_origin`).
    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError>;
    /// Immediately revoke/destroy all contexts & VRAM belonging to `origin` (permission revoked).
    fn destroy_origin(&self, origin: &str);
    /// Telemetry snapshot for `chrome://gpu`.
    fn stats_snapshot(&self) -> GpuServiceStats;
    /// The host registry the backend's devices resolve surface leases through. `None` for a
    /// backend that samples no host surface.
    fn surface_registry(&self) -> Option<Arc<dyn GpuSurfaceRegistry>> {
        None
    }
}

/// One isolated WebGL or WebGPU logical device. Every argument is plain data + byte slices
/// (100% IPC-serializable for out-of-process GPU sandboxing).
pub trait GpuDevice: Send {
    fn is_lost(&self) -> Option<&str>;
    fn lose_context(&mut self, reason: &str);
    fn limits(&self) -> GpuLimits;

    // --- Canvas presentation target ---
    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError>;
    /// A 2D context keeps a separate bitmap and may never need a second presentation target.
    fn create_canvas2d_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> {
        self.create_canvas_surface(desc)
    }
    fn resize_canvas_surface(&mut self, id: GpuSurfaceId, width: u32, height: u32) -> Result<(), GpuError>;
    fn destroy_canvas_surface(&mut self, id: GpuSurfaceId);
    fn present_canvas(&mut self, id: GpuSurfaceId) -> Result<GpuCanvasSurface, GpuError>;
    fn readback_texture(&mut self, tex: ReadbackTarget, rect: [u32; 4]) -> Result<Vec<u8>, GpuError>;

    // --- Buffers (always zero-initialized) ---
    fn create_buffer(&mut self, desc: GpuBufferDesc) -> Result<GpuBufferId, GpuError>;
    fn write_buffer(&mut self, id: GpuBufferId, offset: u64, data: &[u8]) -> Result<(), GpuError>;
    fn read_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError>;
    fn copy_buffer(&mut self, src: GpuBufferId, src_off: u64, dst: GpuBufferId, dst_off: u64, len: u64) -> Result<(), GpuError>;
    fn clear_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<(), GpuError>;
    fn destroy_buffer(&mut self, id: GpuBufferId);

    // --- Textures (always zero-initialized) ---
    fn create_texture(&mut self, desc: GpuTextureDesc) -> Result<GpuTextureId, GpuError>;
    fn write_texture(&mut self, dst: GpuTextureWriteDst, data: &[u8], layout: GpuTexDataLayout) -> Result<(), GpuError>;
    fn copy_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError>;
    /// Copies a resolved multisampled texture into a single-sampled texture (`blitFramebuffer`).
    fn resolve_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> {
        self.copy_texture(op)
    }
    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError>;
    fn destroy_texture(&mut self, id: GpuTextureId);

    // --- Safe Shaders & Pipelines (untrusted source compiled + validated here!) ---
    fn supports_noperspective(&self) -> bool { false }
    /// True for rasterizers that source flat attributes from a primitive's first vertex.
    fn first_provoking_vertex(&self) -> bool { true }
    /// Whether a `Stencil8` view of a depth-stencil texture can be sampled as unsigned integers.
    fn samples_stencil(&self) -> bool { false }
    fn compile_webgl_shader(&mut self, _source: &str, _stage: crate::GpuShaderStage, _is_webgl2: bool) -> Result<(), GpuError> {
        Ok(())
    }
    fn compile_webgl_shader_with_exts(&mut self, source: &str, stage: crate::GpuShaderStage, is_webgl2: bool, _glsl_exts: u32) -> Result<(), GpuError> {
        self.compile_webgl_shader(source, stage, is_webgl2)
    }
    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError>;
    fn compile_webgl_program_with_exts(
        &mut self,
        req: WebGlProgramCompileReq,
        _vs_glsl_exts: u32,
        _fs_glsl_exts: u32,
    ) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        self.compile_webgl_program(req)
    }
    /// Starts checking a shader. Without a background compiler there is nothing to start,
    /// and the caller compiles directly.
    fn begin_webgl_shader(&mut self, _source: &str, _stage: crate::GpuShaderStage, _is_webgl2: bool, _glsl_exts: u32) -> Option<GpuCompileId> {
        None
    }
    /// Starts a program, which fails unless the `shaders` still compiling turn out valid.
    fn begin_webgl_program(
        &mut self, _req: &WebGlProgramCompileReq, _vs_glsl_exts: u32, _fs_glsl_exts: u32, _shaders: [Option<GpuCompileId>; 2],
    ) -> Option<GpuCompileId> {
        None
    }
    /// Collects a shader compile, waiting for it if it still runs.
    fn finish_webgl_shader(&mut self, _id: GpuCompileId) -> Result<(), GpuError> {
        Err(GpuError::Unsupported("background shader compiles".into()))
    }
    /// Collects a program compile, waiting for it if it still runs.
    fn finish_webgl_program(&mut self, _id: GpuCompileId) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        Err(GpuError::Unsupported("background shader compiles".into()))
    }
    fn cancel_webgl_compile(&mut self, _id: GpuCompileId) {}
    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError>;
    fn destroy_shader(&mut self, id: GpuShaderId);
    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError>;
    /// Validates and starts compiling a pipeline. The handle can be recorded immediately,
    /// but must be finished before submission. A synchronous device has nothing left to do.
    fn begin_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> {
        self.create_render_pipeline(desc)
    }
    /// Waits for compilation if necessary. A failed handle is retired by the device.
    fn finish_render_pipeline(&mut self, _id: GpuRenderPipelineId) -> Result<(), GpuError> { Ok(()) }
    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId);
    fn create_compute_pipeline(&mut self, desc: GpuComputePipelineDesc) -> Result<GpuComputePipelineId, GpuError>;
    fn destroy_compute_pipeline(&mut self, id: GpuComputePipelineId);

    // --- Host surfaces and 2D canvases ---
    /// Whether 2D canvas ops run on this device.
    fn supports_canvas2d(&self) -> bool { false }
    /// Runs `ops` in order on the 2D canvas `target`.
    fn canvas2d_execute(&mut self, _target: GpuSurfaceId, _ops: &[GpuCanvas2dOp]) -> Result<(), GpuError> {
        Err(GpuError::Unsupported("GPU canvas 2D".into()))
    }
    /// False leaves the bitmap untouched so the caller can draw the same
    /// picture through its ordinary pixel path.
    fn canvas2d_video(&mut self, _target: GpuSurfaceId, _video: &GpuCanvas2dVideo<'_>) -> Result<bool, GpuError> {
        Ok(false)
    }
    /// Copies a pinned frame of a host surface into a texture.
    fn upload_video_texture(&mut self, _desc: VideoTextureUploadDesc) -> Result<(), GpuError> {
        Err(GpuError::Unsupported("host surface texture upload".into()))
    }

    // --- Submission & non-blocking event poll ---
    fn submit(&mut self, commands: &[GpuCommand]) -> Result<(), GpuError>;
    fn poll(&mut self) -> Vec<GpuDeviceEvent>;
}

// --- In-memory, `#![forbid(unsafe_code)]` MockGpuBackend for unit & integration tests ---

#[derive(Clone, Debug, PartialEq)]
pub struct MockTextureWrite {
    pub dst: GpuTextureWriteDst,
    pub layout: GpuTexDataLayout,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct MockGpuRecord {
    pub created_devices: Vec<(GpuDeviceId, String, Web3dApi)>,
    pub destroyed_origins: Vec<String>,
    pub buffer_writes: Vec<(GpuBufferId, u64, Vec<u8>)>,
    pub texture_writes: Vec<MockTextureWrite>,
    pub texture_copies: Vec<GpuTextureCopyOp>,
    pub mipmap_generations: Vec<GpuTextureId>,
    pub canvas2d_ops: Vec<(GpuSurfaceId, GpuCanvas2dOp)>,
    pub video_uploads: Vec<VideoTextureUploadDesc>,
    pub webgl_programs: Vec<WebGlProgramCompileReq>,
    pub wgsl_modules: Vec<String>,
    pub render_pipelines: Vec<GpuRenderPipelineDesc>,
    pub peak_pending_render_pipelines: usize,
    pub destroyed_render_pipelines: Vec<GpuRenderPipelineId>,
    pub compute_pipelines: Vec<GpuComputePipelineDesc>,
    pub submitted_commands: Vec<GpuCommand>,
}

struct MockDeviceSlot {
    origin: String,
    lost_reason: Arc<Mutex<Option<String>>>,
}

struct MockBackendShared {
    adapter_info: SanitizedAdapterInfo,
    limits: GpuLimits,
    next_device_id: u64,
    next_frame_id: u64,
    device_lost_count: u64,
    devices: HashMap<GpuDeviceId, MockDeviceSlot>,
    vram_by_origin: BTreeMap<String, u64>,
    next_webgl_reflection: Option<Result<WebGlProgramReflection, GpuError>>,
    next_wgsl_reflection: Option<Result<WgslModuleReflection, GpuError>>,
    next_render_pipeline_error: Option<GpuError>,
    background_compiles: bool,
    record: MockGpuRecord,
}

/// Pure-Rust, thread-safe mock [`GpuBackend`] for testing `webgl`, `webgpu`, and `runtime`
/// without any HAL driver dependency.
#[derive(Clone)]
pub struct MockGpuBackend {
    shared: Arc<Mutex<MockBackendShared>>,
}

impl Default for MockGpuBackend {
    fn default() -> Self { Self::new() }
}

impl MockGpuBackend {
    pub fn new() -> Self { Self::with_limits(GpuLimits::DEFAULT) }

    pub fn with_limits(limits: GpuLimits) -> Self {
        Self {
            shared: Arc::new(Mutex::new(MockBackendShared {
                adapter_info: SanitizedAdapterInfo::DEFAULT,
                limits,
                next_device_id: 1,
                next_frame_id: 1,
                device_lost_count: 0,
                devices: HashMap::new(),
                vram_by_origin: BTreeMap::new(),
                next_webgl_reflection: None,
                next_wgsl_reflection: None,
                next_render_pipeline_error: None,
                background_compiles: false,
                record: MockGpuRecord::default(),
            })),
        }
    }

    pub fn snapshot_record(&self) -> MockGpuRecord {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.clone()
    }

    pub fn clear_record(&self) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record = MockGpuRecord::default();
    }

    pub fn set_next_webgl_reflection(&self, res: Result<WebGlProgramReflection, GpuError>) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).next_webgl_reflection = Some(res);
    }

    pub fn set_next_wgsl_reflection(&self, res: Result<WgslModuleReflection, GpuError>) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).next_wgsl_reflection = Some(res);
    }

    /// Makes WebGL compiles background work that stays unfinished until something waits
    /// for it.
    pub fn set_background_compiles(&self) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).background_compiles = true;
    }

    /// The next `create_render_pipeline` of any device fails with `err`.
    pub fn fail_next_render_pipeline(&self, err: GpuError) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).next_render_pipeline_error = Some(err);
    }
}

impl GpuBackend for MockGpuBackend {
    fn adapter_info(&self) -> SanitizedAdapterInfo {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).adapter_info
    }

    fn limits(&self) -> GpuLimits {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).limits
    }

    fn supports_shader_f16(&self) -> bool {
        true
    }

    fn blends_float32(&self) -> bool {
        true
    }

    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError> {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let active: Vec<GpuDeviceId> = s
            .devices
            .iter()
            .filter_map(|(&id, slot)| {
                let lost = slot.lost_reason.lock().unwrap_or_else(|e| e.into_inner()).is_some();
                if slot.origin == origin && !lost { Some(id) } else { None }
            })
            .collect();
        if active.len() as u32 >= s.limits.max_contexts_per_origin {
            if let Some(&evict_id) = active.iter().min_by_key(|id| id.0) {
                let evicted = s.devices.get(&evict_id).map(|slot| {
                    *slot.lost_reason.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some("Too many active WebGL/WebGPU contexts".to_string());
                });
                if evicted.is_some() {
                    s.device_lost_count += 1;
                }
            }
        }
        let id = GpuDeviceId(s.next_device_id);
        s.next_device_id += 1;
        let lost_reason = Arc::new(Mutex::new(None));
        s.devices.insert(id, MockDeviceSlot { origin: origin.to_string(), lost_reason: Arc::clone(&lost_reason) });
        s.record.created_devices.push((id, origin.to_string(), api));
        let limits = s.limits;
        drop(s);
        Ok(Box::new(MockGpuDevice {
            id,
            origin: origin.to_string(),
            limits,
            shared: Arc::clone(&self.shared),
            shared_lost: lost_reason,
            cached_lost: None,
            next_id: 1,
            surfaces: HashMap::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            shaders: HashMap::new(),
            compiles: HashMap::new(),
            pipeline_compiles: HashMap::new(),
            render_pipelines: HashMap::new(),
            compute_pipelines: HashMap::new(),
            pending_events: Vec::new(),
        }))
    }

    fn destroy_origin(&self, origin: &str) {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        s.record.destroyed_origins.push(origin.to_string());
        let mut newly_lost = 0u64;
        for slot in s.devices.values() {
            if slot.origin == origin {
                let mut reason = slot.lost_reason.lock().unwrap_or_else(|e| e.into_inner());
                if reason.is_none() {
                    *reason = Some("Origin 3D permission revoked".to_string());
                    newly_lost += 1;
                }
            }
        }
        s.device_lost_count += newly_lost;
        s.vram_by_origin.remove(origin);
    }

    fn stats_snapshot(&self) -> GpuServiceStats {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut per_origin: BTreeMap<String, OriginGpuStats> = BTreeMap::new();
        for slot in s.devices.values() {
            if slot.lost_reason.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
                let e = per_origin.entry(slot.origin.clone()).or_insert_with(|| OriginGpuStats {
                    origin: slot.origin.clone(),
                    ..OriginGpuStats::default()
                });
                e.active_contexts += 1;
            }
        }
        for (origin, &bytes) in &s.vram_by_origin {
            let e = per_origin.entry(origin.clone()).or_insert_with(|| OriginGpuStats {
                origin: origin.clone(),
                ..OriginGpuStats::default()
            });
            e.vram_bytes = bytes;
        }
        let origins: Vec<OriginGpuStats> = per_origin.into_values().collect();
        GpuServiceStats {
            backend_name: "mock".to_string(),
            total_contexts: origins.iter().map(|o| o.active_contexts).sum(),
            total_vram_bytes: origins.iter().map(|o| o.vram_bytes).sum(),
            device_lost_count: s.device_lost_count,
            origins,
        }
    }
}

struct MockBuffer { data: Vec<u8> }
struct MockTexture { desc: GpuTextureDesc, bytes: u64 }

/// In-memory logical [`GpuDevice`] created by [`MockGpuBackend`].
pub struct MockGpuDevice {
    id: GpuDeviceId,
    origin: String,
    limits: GpuLimits,
    shared: Arc<Mutex<MockBackendShared>>,
    shared_lost: Arc<Mutex<Option<String>>>,
    cached_lost: Option<String>,
    next_id: u64,
    surfaces: HashMap<GpuSurfaceId, CanvasSurfaceDesc>,
    buffers: HashMap<GpuBufferId, MockBuffer>,
    textures: HashMap<GpuTextureId, MockTexture>,
    shaders: HashMap<GpuShaderId, bool>,
    compiles: HashMap<GpuCompileId, WebGlProgramCompileReq>,
    pipeline_compiles: HashMap<GpuRenderPipelineId, Result<GpuRenderPipelineDesc, GpuError>>,
    render_pipelines: HashMap<GpuRenderPipelineId, GpuRenderPipelineDesc>,
    compute_pipelines: HashMap<GpuComputePipelineId, GpuComputePipelineDesc>,
    pending_events: Vec<GpuDeviceEvent>,
}

impl MockGpuDevice {
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn sync_lost(&mut self) -> Result<(), GpuError> {
        if self.cached_lost.is_none() {
            if let Some(reason) = self.shared_lost.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                self.pending_events.push(GpuDeviceEvent::DeviceLost { reason: reason.clone() });
                self.cached_lost = Some(reason);
            }
        }
        if let Some(reason) = &self.cached_lost {
            return Err(GpuError::ContextLost(reason.clone()));
        }
        Ok(())
    }

    fn reserve_vram(&self, bytes: u64) -> Result<(), GpuError> {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let next = s.vram_by_origin.get(&self.origin).copied().unwrap_or(0).saturating_add(bytes);
        if next > self.limits.max_vram_bytes_per_origin {
            return Err(GpuError::QuotaExceeded(format!("origin VRAM limit {} exceeded", self.limits.max_vram_bytes_per_origin)));
        }
        s.vram_by_origin.insert(self.origin.clone(), next);
        Ok(())
    }

    fn release_vram(&self, bytes: u64) {
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(used) = s.vram_by_origin.get_mut(&self.origin) {
            *used = used.saturating_sub(bytes);
        }
    }
}

impl Drop for MockGpuDevice {
    fn drop(&mut self) {
        let freed: u64 = self.buffers.values().map(|b| b.data.len() as u64).sum::<u64>()
            + self.textures.values().map(|t| t.bytes).sum::<u64>();
        self.release_vram(freed);
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).devices.remove(&self.id);
    }
}

impl GpuDevice for MockGpuDevice {
    fn samples_stencil(&self) -> bool { true }
    fn is_lost(&self) -> Option<&str> {
        if let Some(reason) = &self.cached_lost {
            return Some(reason.as_str());
        }
        if self.shared_lost.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return Some("Context lost");
        }
        None
    }

    fn lose_context(&mut self, reason: &str) {
        self.pipeline_compiles.clear();
        if self.cached_lost.is_none() {
            self.cached_lost = Some(reason.to_string());
            *self.shared_lost.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason.to_string());
            self.shared.lock().unwrap_or_else(|e| e.into_inner()).device_lost_count += 1;
            self.pending_events.push(GpuDeviceEvent::DeviceLost { reason: reason.to_string() });
        }
    }

    fn limits(&self) -> GpuLimits { self.limits }

    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> {
        self.sync_lost()?;
        if desc.width > self.limits.max_texture_dim_2d || desc.height > self.limits.max_texture_dim_2d {
            return Err(GpuError::Validation("canvas surface exceeds max_texture_dim_2d".into()));
        }
        let id = GpuSurfaceId(self.alloc_id());
        self.surfaces.insert(id, desc);
        Ok(id)
    }

    fn resize_canvas_surface(&mut self, id: GpuSurfaceId, width: u32, height: u32) -> Result<(), GpuError> {
        self.sync_lost()?;
        if width > self.limits.max_texture_dim_2d || height > self.limits.max_texture_dim_2d {
            return Err(GpuError::Validation("canvas resize exceeds max_texture_dim_2d".into()));
        }
        let surface = self.surfaces.get_mut(&id).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        surface.width = width;
        surface.height = height;
        Ok(())
    }

    fn destroy_canvas_surface(&mut self, id: GpuSurfaceId) { self.surfaces.remove(&id); }

    fn present_canvas(&mut self, id: GpuSurfaceId) -> Result<GpuCanvasSurface, GpuError> {
        self.sync_lost()?;
        let desc = *self.surfaces.get(&id).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        let frame_id = {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let fid = s.next_frame_id;
            s.next_frame_id += 1;
            fid
        };
        let byte_len = (desc.width as usize).saturating_mul(desc.height as usize).saturating_mul(4);
        Ok(GpuCanvasSurface {
            frame_id,
            width: desc.width,
            height: desc.height,
            backing: GpuCanvasBacking::CpuRgba8 { pixels: Arc::new(vec![0u8; byte_len]), flip_y: false },
            lease: None,
        })
    }

    fn readback_texture(&mut self, tex: ReadbackTarget, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> {
        self.sync_lost()?;
        let (max_w, max_h) = match tex {
            ReadbackTarget::Canvas(id) => {
                let s = self.surfaces.get(&id).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
                (s.width, s.height)
            }
            ReadbackTarget::Texture { id, .. } => {
                let t = self.textures.get(&id).ok_or_else(|| GpuError::Validation("unknown texture".into()))?;
                (t.desc.width, t.desc.height)
            }
        };
        if rect[0].saturating_add(rect[2]) > max_w || rect[1].saturating_add(rect[3]) > max_h {
            return Err(GpuError::Validation("readback rect out of bounds".into()));
        }
        Ok(vec![0u8; (rect[2] as usize).saturating_mul(rect[3] as usize).saturating_mul(4)])
    }

    fn create_buffer(&mut self, desc: GpuBufferDesc) -> Result<GpuBufferId, GpuError> {
        self.sync_lost()?;
        if desc.size > self.limits.max_buffer_size {
            return Err(GpuError::QuotaExceeded("buffer exceeds max_buffer_size".into()));
        }
        if self.buffers.len() as u32 >= self.limits.max_buffers_per_origin {
            return Err(GpuError::QuotaExceeded("buffer count exceeds limit".into()));
        }
        self.reserve_vram(desc.size)?;
        let id = GpuBufferId(self.alloc_id());
        self.buffers.insert(id, MockBuffer { data: vec![0u8; desc.size as usize] });
        Ok(id)
    }

    fn write_buffer(&mut self, id: GpuBufferId, offset: u64, data: &[u8]) -> Result<(), GpuError> {
        self.sync_lost()?;
        let buf = self.buffers.get_mut(&id).ok_or_else(|| GpuError::Validation("unknown buffer".into()))?;
        let start = offset as usize;
        let end = start.checked_add(data.len()).ok_or_else(|| GpuError::Validation("buffer write overflow".into()))?;
        if end > buf.data.len() {
            return Err(GpuError::Validation("buffer write out of bounds".into()));
        }
        buf.data[start..end].copy_from_slice(data);
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.buffer_writes.push((id, offset, data.to_vec()));
        Ok(())
    }

    fn read_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> {
        self.sync_lost()?;
        let buf = self.buffers.get(&id).ok_or_else(|| GpuError::Validation("unknown buffer".into()))?;
        let start = offset as usize;
        let end = start.checked_add(len as usize).ok_or_else(|| GpuError::Validation("buffer read overflow".into()))?;
        if end > buf.data.len() {
            return Err(GpuError::Validation("buffer read out of bounds".into()));
        }
        Ok(buf.data[start..end].to_vec())
    }

    fn copy_buffer(&mut self, src: GpuBufferId, src_off: u64, dst: GpuBufferId, dst_off: u64, len: u64) -> Result<(), GpuError> {
        let bytes = self.read_buffer(src, src_off, len)?;
        self.write_buffer(dst, dst_off, &bytes)
    }

    fn clear_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<(), GpuError> {
        self.sync_lost()?;
        let buf = self.buffers.get_mut(&id).ok_or_else(|| GpuError::Validation("unknown buffer".into()))?;
        let start = offset as usize;
        let end = start.checked_add(len as usize).ok_or_else(|| GpuError::Validation("buffer clear overflow".into()))?;
        if end > buf.data.len() {
            return Err(GpuError::Validation("buffer clear out of bounds".into()));
        }
        buf.data[start..end].fill(0);
        Ok(())
    }

    fn destroy_buffer(&mut self, id: GpuBufferId) {
        if let Some(buf) = self.buffers.remove(&id) {
            self.release_vram(buf.data.len() as u64);
        }
    }

    fn create_texture(&mut self, desc: GpuTextureDesc) -> Result<GpuTextureId, GpuError> {
        self.sync_lost()?;
        if desc.width == 0 || desc.height == 0 || desc.depth_or_array_layers == 0 {
            return Err(GpuError::Validation("texture dimension cannot be zero".into()));
        }
        if desc.width > self.limits.max_texture_dim_2d || desc.height > self.limits.max_texture_dim_2d {
            return Err(GpuError::Validation("texture exceeds max_texture_dim_2d".into()));
        }
        if self.textures.len() as u32 >= self.limits.max_textures_per_origin {
            return Err(GpuError::QuotaExceeded("texture count exceeds limit".into()));
        }
        let bpp = u64::from(desc.format.bytes_per_pixel().unwrap_or(1));
        let bytes = u64::from(desc.width)
            .saturating_mul(u64::from(desc.height))
            .saturating_mul(u64::from(desc.depth_or_array_layers))
            .saturating_mul(bpp);
        self.reserve_vram(bytes)?;
        let id = GpuTextureId(self.alloc_id());
        self.textures.insert(id, MockTexture { desc, bytes });
        Ok(id)
    }

    fn write_texture(&mut self, dst: GpuTextureWriteDst, data: &[u8], layout: GpuTexDataLayout) -> Result<(), GpuError> {
        self.sync_lost()?;
        if !self.textures.contains_key(&dst.texture) {
            return Err(GpuError::Validation("unknown texture".into()));
        }
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.texture_writes.push(MockTextureWrite {
            dst,
            layout,
            data: data.to_vec(),
        });
        Ok(())
    }

    fn copy_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> {
        self.sync_lost()?;
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.texture_copies.push(op);
        Ok(())
    }

    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError> {
        self.sync_lost()?;
        if !self.textures.contains_key(&id) {
            return Err(GpuError::Validation("unknown texture".into()));
        }
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.mipmap_generations.push(id);
        Ok(())
    }

    fn destroy_texture(&mut self, id: GpuTextureId) {
        if let Some(tex) = self.textures.remove(&id) {
            self.release_vram(tex.bytes);
        }
    }

    fn supports_canvas2d(&self) -> bool { true }

    /// Records the batch when every op of it is sound, and nothing of it otherwise.
    fn canvas2d_execute(&mut self, target: GpuSurfaceId, ops: &[GpuCanvas2dOp]) -> Result<(), GpuError> {
        self.sync_lost()?;
        let canvas = *self.surfaces.get(&target).ok_or_else(|| GpuError::Validation("unknown canvas surface".into()))?;
        for op in ops {
            match op {
                GpuCanvas2dOp::PutPixels { rect: [x, y, width, height], rgba8 } => {
                    let inside = x.checked_add(*width).is_some_and(|right| right <= canvas.width)
                        && y.checked_add(*height).is_some_and(|bottom| bottom <= canvas.height);
                    if !inside || rgba8.len() as u64 != u64::from(*width) * u64::from(*height) * 4 {
                        return Err(GpuError::Validation("canvas pixels do not fit their rectangle".into()));
                    }
                }
                GpuCanvas2dOp::FillRect { .. } => {}
                GpuCanvas2dOp::DrawImage { source, .. } => {
                    let known = match source {
                        GpuCanvas2dSource::Lease(_) => true,
                        GpuCanvas2dSource::Canvas(id) => self.surfaces.contains_key(id),
                        GpuCanvas2dSource::Texture(id) => self.textures.contains_key(id),
                    };
                    if !known { return Err(GpuError::Validation("unknown canvas draw source".into())); }
                }
            }
        }
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.record.canvas2d_ops.extend(ops.iter().map(|op| (target, op.clone())));
        Ok(())
    }

    fn upload_video_texture(&mut self, desc: VideoTextureUploadDesc) -> Result<(), GpuError> {
        self.sync_lost()?;
        let texture = &self.textures.get(&desc.dst.texture).ok_or_else(|| GpuError::Validation("unknown texture".into()))?.desc;
        if texture.format != desc.format {
            return Err(GpuError::Validation("upload format is not the texture's".into()));
        }
        let fits = |at: u32, len: u32, size: u32| {
            desc.dst.mip_level < texture.mip_level_count.max(1)
                && at.checked_add(len).is_some_and(|end| end <= (size >> desc.dst.mip_level).max(1))
        };
        if !fits(desc.dst.origin[0], desc.dst_size[0], texture.width) || !fits(desc.dst.origin[1], desc.dst_size[1], texture.height)
            || desc.dst.origin[2] >= texture.depth_or_array_layers.max(1) {
            return Err(GpuError::Validation("upload leaves the texture".into()));
        }
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.video_uploads.push(desc);
        Ok(())
    }

    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        self.sync_lost()?;
        if req.vertex_source.trim().is_empty() || req.fragment_source.trim().is_empty() {
            return Err(GpuError::ShaderCompile("empty GLSL shader source".into()));
        }
        let version = if req.is_webgl2 && req.vertex_source.contains("#version 300 es") {
            WebGlShaderVersion::Es300
        } else {
            WebGlShaderVersion::Es100
        };
        let override_res = {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            s.record.webgl_programs.push(req);
            s.next_webgl_reflection.take()
        };
        let reflection = match override_res {
            Some(Ok(r)) => r,
            Some(Err(e)) => return Err(e),
            None => WebGlProgramReflection { version, frag_output_mask: 0b0001, ..WebGlProgramReflection::default() },
        };
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, true);
        Ok((id, reflection))
    }

    fn begin_webgl_shader(&mut self, _source: &str, _stage: crate::GpuShaderStage, _is_webgl2: bool, _glsl_exts: u32) -> Option<GpuCompileId> {
        let background = self.shared.lock().unwrap_or_else(|e| e.into_inner()).background_compiles;
        background.then(|| GpuCompileId(self.alloc_id()))
    }

    fn begin_webgl_program(
        &mut self, req: &WebGlProgramCompileReq, _vs_glsl_exts: u32, _fs_glsl_exts: u32, _shaders: [Option<GpuCompileId>; 2],
    ) -> Option<GpuCompileId> {
        let id = self.begin_webgl_shader("", crate::GpuShaderStage::VERTEX, req.is_webgl2, 0)?;
        self.compiles.insert(id, req.clone());
        Some(id)
    }

    fn finish_webgl_shader(&mut self, _id: GpuCompileId) -> Result<(), GpuError> {
        self.sync_lost()
    }

    fn finish_webgl_program(&mut self, id: GpuCompileId) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        let req = self.compiles.remove(&id).ok_or_else(|| GpuError::Validation("unknown program compile".into()))?;
        self.compile_webgl_program(req)
    }

    fn cancel_webgl_compile(&mut self, id: GpuCompileId) {
        self.compiles.remove(&id);
    }

    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError> {
        self.sync_lost()?;
        if source.trim().is_empty() {
            return Err(GpuError::ShaderCompile("empty WGSL shader source".into()));
        }
        let override_res = {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            s.record.wgsl_modules.push(source.to_string());
            s.next_wgsl_reflection.take()
        };
        let reflection = match override_res {
            Some(Ok(r)) => r,
            Some(Err(e)) => return Err(e),
            None => WgslModuleReflection::default(),
        };
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, true);
        Ok((id, reflection))
    }

    fn destroy_shader(&mut self, id: GpuShaderId) { self.shaders.remove(&id); }

    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> {
        let id = self.begin_render_pipeline(desc)?;
        self.finish_render_pipeline(id)?;
        Ok(id)
    }

    fn begin_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> {
        self.sync_lost()?;
        if !self.shaders.contains_key(&desc.shader) {
            return Err(GpuError::Validation("unknown shader for render pipeline".into()));
        }
        let id = GpuRenderPipelineId(self.alloc_id());
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let result = shared.next_render_pipeline_error.take().map_or(Ok(desc), Err);
        if shared.background_compiles {
            self.pipeline_compiles.insert(id, result);
            let peak = &mut shared.record.peak_pending_render_pipelines;
            *peak = (*peak).max(self.pipeline_compiles.len());
        } else {
            let desc = result?;
            shared.record.render_pipelines.push(desc.clone());
            self.render_pipelines.insert(id, desc);
        }
        Ok(id)
    }

    fn finish_render_pipeline(&mut self, id: GpuRenderPipelineId) -> Result<(), GpuError> {
        if let Some(result) = self.pipeline_compiles.remove(&id) {
            self.sync_lost()?;
            let desc = result?;
            self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.render_pipelines.push(desc.clone());
            self.render_pipelines.insert(id, desc);
        }
        Ok(())
    }

    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId) {
        if self.pipeline_compiles.remove(&id).is_some() || self.render_pipelines.remove(&id).is_some() {
            self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.destroyed_render_pipelines.push(id);
        }
    }

    fn create_compute_pipeline(&mut self, desc: GpuComputePipelineDesc) -> Result<GpuComputePipelineId, GpuError> {
        self.sync_lost()?;
        if !self.shaders.contains_key(&desc.shader) {
            return Err(GpuError::Validation("unknown shader for compute pipeline".into()));
        }
        let id = GpuComputePipelineId(self.alloc_id());
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.compute_pipelines.push(desc.clone());
        self.compute_pipelines.insert(id, desc);
        Ok(id)
    }

    fn destroy_compute_pipeline(&mut self, id: GpuComputePipelineId) { self.compute_pipelines.remove(&id); }

    fn submit(&mut self, commands: &[GpuCommand]) -> Result<(), GpuError> {
        self.sync_lost()?;
        for cmd in commands {
            match cmd {
                GpuCommand::RenderPass { commands, .. } if !self.pipeline_compiles.is_empty() => {
                    for cmd in commands {
                        if let crate::gpu_types::GpuRenderPassCmd::SetPipeline(id) = cmd {
                            if self.pipeline_compiles.contains_key(id) {
                                return Err(GpuError::Validation("unfinished render pipeline".into()));
                            }
                        }
                    }
                }
                GpuCommand::CopyBufferToBuffer { src, src_offset, dst, dst_offset, size } => {
                    self.copy_buffer(*src, *src_offset, *dst, *dst_offset, *size)?;
                }
                GpuCommand::ClearBuffer { buffer, offset, size } => {
                    self.clear_buffer(*buffer, *offset, *size)?;
                }
                GpuCommand::SignalFence(fence_id) => {
                    self.pending_events.push(GpuDeviceEvent::SubmissionComplete { fence_id: *fence_id });
                }
                _ => {}
            }
            self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.submitted_commands.push(cmd.clone());
        }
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
    use crate::gpu_types::{
        GpuBufferUsage, GpuColorAttachment, GpuColorTargetState, GpuCullMode, GpuFrontFace,
        GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderTarget, GpuStoreOp,
        GpuTextureAspect, GpuTextureFormat, GpuTextureUsage,
    };

    #[test]
    fn mock_device_takes_canvas_batches_and_host_surface_uploads_whole_or_not_at_all() {
        use crate::gpu_surface::SurfaceSlotId;
        let backend = MockGpuBackend::new();
        assert!(backend.surface_registry().is_none(), "the mock samples no host surface of its own");
        let mut dev = backend.create_device("https://a.test", Web3dApi::WebGl2).unwrap();
        assert!(dev.supports_canvas2d());
        let canvas = dev.create_canvas_surface(CanvasSurfaceDesc { width: 8, height: 4, ..CanvasSurfaceDesc::default() }).unwrap();
        let lease = SurfaceLeaseToken {
            context_id: 1, process_incarnation: 2,
            slot: SurfaceSlotId { surface_id: GpuSurfaceId(77), surface_incarnation: 3, slot_index: 0 }, frame_seq: 9, backing_alloc: 5,
        };
        let draw = |source| GpuCanvas2dOp::DrawImage {
            source, source_rect: [0., 0., 8., 4.], dest_rect: [1., 1., 4., 2.], smoothing: true, origin_clean: true,
            draw: GpuCanvas2dDraw { filters: vec![FilterOp::Blur(2.0), FilterOp::ColorMatrix([0.5; 20])], ..Default::default() },
        };
        let pixels = |len| GpuCanvas2dOp::PutPixels { rect: [6, 2, 2, 2], rgba8: Arc::new(vec![9; len]) };
        let clear = GpuCanvas2dOp::FillRect {
            rect: [0., 0., 8., 4.], color: [0.; 4], draw: GpuCanvas2dDraw { composite: GpuCompositeOp::Clear, ..Default::default() },
        };
        let batch = [clear, pixels(16), draw(GpuCanvas2dSource::Lease(lease)), draw(GpuCanvas2dSource::Canvas(canvas))];
        dev.canvas2d_execute(canvas, &batch).unwrap();
        let recorded = backend.snapshot_record().canvas2d_ops;
        assert_eq!(recorded, batch.clone().map(|op| (canvas, op)), "in order, the self-copy last");

        let refused = |dev: &mut Box<dyn GpuDevice>, target, ops: &[GpuCanvas2dOp]| match dev.canvas2d_execute(target, ops) {
            Err(GpuError::Validation(why)) => why,
            other => panic!("{other:?}"),
        };
        assert_eq!(refused(&mut dev, GpuSurfaceId(99), &batch), "unknown canvas surface");
        assert_eq!(refused(&mut dev, canvas, &[batch[0].clone(), pixels(15)]), "canvas pixels do not fit their rectangle");
        let outside = GpuCanvas2dOp::PutPixels { rect: [7, 2, 2, 2], rgba8: Arc::new(vec![9; 16]) };
        assert_eq!(refused(&mut dev, canvas, &[outside]), "canvas pixels do not fit their rectangle");
        assert_eq!(refused(&mut dev, canvas, &[draw(GpuCanvas2dSource::Texture(GpuTextureId(404)))]), "unknown canvas draw source");
        assert_eq!(backend.snapshot_record().canvas2d_ops.len(), 4, "a refused batch records none of its ops");

        let texture = dev.create_texture(GpuTextureDesc {
            width: 8, height: 8, mip_level_count: 2, format: GpuTextureFormat::Rgba8Unorm,
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST), ..GpuTextureDesc::default()
        }).unwrap();
        let upload = VideoTextureUploadDesc {
            source: lease, source_revision: 9, source_rect: [0, 0, 640, 360], origin_clean: true,
            dst: GpuTextureWriteDst { texture, mip_level: 1, origin: [2, 0, 0], aspect: GpuTextureAspect::All }, dst_size: [2, 4],
            format: GpuTextureFormat::Rgba8Unorm, channels: GpuUploadChannels::Rgb,
            unpack: GpuUnpack { flip_y: true, premultiply_alpha: true, color: GpuUnpackColor::None },
        };
        dev.upload_video_texture(upload).unwrap();
        assert_eq!(backend.snapshot_record().video_uploads, [upload], "every field reaches the device as given");
        for bad in [
            VideoTextureUploadDesc { dst_size: [3, 4], ..upload },
            VideoTextureUploadDesc { dst: GpuTextureWriteDst { mip_level: 2, ..upload.dst }, ..upload },
            VideoTextureUploadDesc { dst: GpuTextureWriteDst { origin: [0, 0, 1], ..upload.dst }, ..upload },
            VideoTextureUploadDesc { format: GpuTextureFormat::Rgba16Float, ..upload },
            VideoTextureUploadDesc { dst: GpuTextureWriteDst { texture: GpuTextureId(404), ..upload.dst }, ..upload },
        ] {
            assert!(matches!(dev.upload_video_texture(bad), Err(GpuError::Validation(_))), "{bad:?}");
        }
        assert_eq!(backend.snapshot_record().video_uploads.len(), 1);

        dev.lose_context("test");
        assert!(matches!(dev.canvas2d_execute(canvas, &batch), Err(GpuError::ContextLost(_))));
        assert!(matches!(dev.upload_video_texture(upload), Err(GpuError::ContextLost(_))));
    }

    #[test]
    fn web_types_mock_backend_roundtrip() {
        let backend = MockGpuBackend::new();
        let dyn_backend: &dyn GpuBackend = &backend;
        assert_eq!(dyn_backend.adapter_info(), SanitizedAdapterInfo::DEFAULT);
        assert_eq!(dyn_backend.limits(), GpuLimits::DEFAULT);

        let mut dev = dyn_backend.create_device("https://threejs.org", Web3dApi::WebGl2).expect("create device");
        assert!(dev.is_lost().is_none());

        let surf = dev
            .create_canvas_surface(CanvasSurfaceDesc { width: 64, height: 32, ..CanvasSurfaceDesc::default() })
            .expect("create surface");
        let frame = dev.present_canvas(surf).expect("present");
        assert_eq!((frame.width, frame.height), (64, 32));
        assert_eq!(dev.readback_texture(ReadbackTarget::Canvas(surf), [0, 0, 4, 4]).unwrap(), vec![0u8; 64]);

        let b1 = dev
            .create_buffer(GpuBufferDesc { size: 16, usage: GpuBufferUsage::VERTEX.union(GpuBufferUsage::COPY_SRC), label: Some("vbo".into()) })
            .expect("create b1");
        assert_eq!(dev.read_buffer(b1, 0, 16).unwrap(), vec![0u8; 16]);
        dev.write_buffer(b1, 4, &[1, 2, 3, 4]).expect("write b1");
        let b2 = dev
            .create_buffer(GpuBufferDesc { size: 16, usage: GpuBufferUsage::COPY_DST, label: None })
            .expect("create b2");
        dev.copy_buffer(b1, 4, b2, 0, 4).expect("copy");
        assert_eq!(dev.read_buffer(b2, 0, 4).unwrap(), vec![1, 2, 3, 4]);
        dev.clear_buffer(b2, 0, 4).expect("clear");
        assert_eq!(dev.read_buffer(b2, 0, 4).unwrap(), vec![0, 0, 0, 0]);

        let tex = dev
            .create_texture(GpuTextureDesc {
                width: 8, height: 8, format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
                ..GpuTextureDesc::default()
            })
            .expect("create texture");
        dev.write_texture(
            GpuTextureWriteDst { texture: tex, mip_level: 0, origin: [0, 0, 0], aspect: GpuTextureAspect::All },
            &vec![255u8; 8 * 8 * 4],
            GpuTexDataLayout {
                offset: 0, bytes_per_row: Some(32), rows_per_image: Some(8),
                width: 8, height: 8, depth_or_array_layers: 1, flip_y: false, premultiply_alpha: false,
            },
        )
        .expect("write texture");
        let (shader, refl) = dev
            .compile_webgl_program(WebGlProgramCompileReq {
                vertex_source: "void main() { gl_Position = vec4(0.0); }".into(),
                fragment_source: "void main() { gl_FragColor = vec4(1.0); }".into(),
                explicit_attrib_locations: vec![],
                is_webgl2: true,
            })
            .expect("compile program");
        assert_eq!(refl.version, WebGlShaderVersion::Es100);
        let pipe = dev
            .create_render_pipeline(GpuRenderPipelineDesc {
                shader, fragment_shader: None, vertex_entry: "main".into(), fragment_entry: Some("main".into()),
                vertex_constants: vec![], fragment_constants: vec![], vertex_buffers: vec![],
                topology: GpuPrimitiveTopology::TriangleList, strip_index_format: None,
                front_face: GpuFrontFace::Ccw, cull_mode: GpuCullMode::None, unclipped_depth: false,
                depth_stencil: None, color_targets: vec![Some(GpuColorTargetState::default())],
                sample_count: 1, sample_mask: !0, alpha_to_coverage: false, is_webgl: true, depth_slots: 0, label: None,
            })
            .expect("create pipeline");
        dev.submit(&[
            GpuCommand::RenderPass {
                color_attachments: vec![GpuColorAttachment {
                    view_format: None,
                    target: GpuRenderTarget::Canvas(surf), resolve_target: None,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]), store_op: GpuStoreOp::Store,
                }],
                depth_stencil_attachment: None,
                commands: vec![
                    GpuRenderPassCmd::SetPipeline(pipe),
                    GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 },
                ],
                label: Some("triangle".into()),
            },
            GpuCommand::SignalFence(42),
        ])
        .expect("submit");
        assert_eq!(dev.poll(), vec![GpuDeviceEvent::SubmissionComplete { fence_id: 42 }]);

        let rec = backend.snapshot_record();
        assert_eq!(rec.buffer_writes.len(), 2);
        assert_eq!(rec.texture_writes.len(), 1);
        assert_eq!(rec.submitted_commands.len(), 2);

        dyn_backend.destroy_origin("https://threejs.org");
        assert!(dev.is_lost().is_some());
        assert!(matches!(dev.submit(&[]), Err(GpuError::ContextLost(_))));
        assert!(dev.poll().iter().any(|e| matches!(e, GpuDeviceEvent::DeviceLost { .. })));
    }
}
