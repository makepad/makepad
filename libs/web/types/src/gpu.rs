#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::gpu_policy::{
    GpuLimits, GpuServiceStats, OriginGpuStats, SanitizedAdapterInfo, Web3dApi,
};
use crate::gpu_types::{
    CanvasSurfaceDesc, GpuBufferDesc, GpuBufferId, GpuCanvasBacking, GpuCanvasSurface, GpuCommand,
    GpuComputePipelineDesc, GpuComputePipelineId, GpuDeviceEvent, GpuDeviceId,
    GpuRenderPipelineDesc, GpuRenderPipelineId, GpuShaderId, GpuSurfaceId, GpuTexDataLayout,
    GpuTextureCopyOp, GpuTextureDesc, GpuTextureId, GpuTextureWriteDst, ReadbackTarget,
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

/// Process-wide or IPC-backed 3D GPU service injected into `RuntimeConfig::gpu_backend`.
pub trait GpuBackend: Send + Sync {
    fn adapter_info(&self) -> SanitizedAdapterInfo;
    fn limits(&self) -> GpuLimits;
    /// Create a logical device scoped to `origin` (enforces `max_contexts_per_origin`).
    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError>;
    /// Immediately revoke/destroy all contexts & VRAM belonging to `origin` (permission revoked).
    fn destroy_origin(&self, origin: &str);
    /// Telemetry snapshot for `chrome://gpu`.
    fn stats_snapshot(&self) -> GpuServiceStats;
}

/// One isolated WebGL or WebGPU logical device. Every argument is plain data + byte slices
/// (100% IPC-serializable for out-of-process GPU sandboxing).
pub trait GpuDevice: Send {
    fn is_lost(&self) -> Option<&str>;
    fn lose_context(&mut self, reason: &str);
    fn limits(&self) -> GpuLimits;

    // --- Canvas presentation target ---
    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError>;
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
    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError>;
    fn destroy_texture(&mut self, id: GpuTextureId);

    // --- Safe Shaders & Pipelines (untrusted source compiled + validated here!) ---
    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError>;
    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError>;
    fn destroy_shader(&mut self, id: GpuShaderId);
    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError>;
    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId);
    fn create_compute_pipeline(&mut self, desc: GpuComputePipelineDesc) -> Result<GpuComputePipelineId, GpuError>;
    fn destroy_compute_pipeline(&mut self, id: GpuComputePipelineId);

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
    pub webgl_programs: Vec<WebGlProgramCompileReq>,
    pub wgsl_modules: Vec<String>,
    pub render_pipelines: Vec<GpuRenderPipelineDesc>,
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
}

impl GpuBackend for MockGpuBackend {
    fn adapter_info(&self) -> SanitizedAdapterInfo {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).adapter_info
    }

    fn limits(&self) -> GpuLimits {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).limits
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
            None => WebGlProgramReflection { version, ..WebGlProgramReflection::default() },
        };
        let id = GpuShaderId(self.alloc_id());
        self.shaders.insert(id, true);
        Ok((id, reflection))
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
        self.sync_lost()?;
        if !self.shaders.contains_key(&desc.shader) {
            return Err(GpuError::Validation("unknown shader for render pipeline".into()));
        }
        let id = GpuRenderPipelineId(self.alloc_id());
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).record.render_pipelines.push(desc.clone());
        self.render_pipelines.insert(id, desc);
        Ok(id)
    }

    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId) { self.render_pipelines.remove(&id); }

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
                depth_stencil: None, color_targets: vec![GpuColorTargetState::default()],
                sample_count: 1, sample_mask: !0, alpha_to_coverage: false, is_webgl: true, label: None,
            })
            .expect("create pipeline");
        dev.submit(&[
            GpuCommand::RenderPass {
                color_attachments: vec![GpuColorAttachment {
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
