#![forbid(unsafe_code)]

//! Safe (`#![forbid(unsafe_code)]`) wrapper over `makepad-hal` sessions, command submission,
//! ordered frame completion, deferred destruction, and `HalEvent::DeviceLost` propagation.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use makepad_hal::buffers::{CmdWriter, EventStore};
use makepad_hal::codec::ArenaSink;
use makepad_hal::events::HalEvent;
use makepad_hal::types::{
    backend_id, dialect as hal_dialect, format as hal_fmt, info_flags, open_flags,
    readback, target, Attr, BufferReadRange, ColorSlot, Dispatch, FrameMeta, Id as HalId, OpenReq, Pass, Range, StrId, TextureCopyParams,
};
use makepad_hal::{hal_open, hal_submit, HalInfo};
use makepad_web_types::media::FrameLease;
use makepad_web_types::{GpuDeviceEvent, GpuError, GpuFenceToken, GpuSurfaceLease};

use crate::bind_state::{CopyBack, MergeBack};
use crate::buffer::HeadlessBufferStore;
use crate::host_frames::SurfaceRead;
use crate::pipeline::{PendingDispatch, PreparedPass};

/// Backend selection mode for `HalGpuBackend`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalBackendMode {
    /// Prefer the native offscreen GPU backend (Metal on Apple, Vulkan on Linux/Android,
    /// D3D11 on Windows), falling back cleanly to `Headless` if unavailable.
    Auto,
    /// Force the in-process `Headless` HAL backend (no GPU driver required).
    Headless,
}

const AUX_FLAGS: u32 = open_flags::OFFSCREEN_WINDOWS | open_flags::AUXILIARY;

fn open_aux(backend: u32) -> HalInfo {
    hal_open(&OpenReq { backend, flags: AUX_FLAGS, app_key: 0, dpi_hint: 0.0, parent: 0 })
}

fn close_global_session(sid: u32) {
    if sid != 0 {
        let mut w = CmdWriter::new(sid);
        w.quit();
        hal_submit(&w.buf());
    }
}

fn headless_hal_info() -> HalInfo {
    const MAX_TEX: u32 = 16_384;
    HalInfo {
        backend: backend_id::HEADLESS,
        dialect: hal_dialect::NONE,
        flags: info_flags::WINDOW_BADGES,
        formats: hal_fmt::all().fold(0, |bits, f| bits | 1u64 << f),
        msaa: 1,
        dpi: 1.0,
        max_texture: MAX_TEX,
        max_window: [MAX_TEX, MAX_TEX],
        uniform_align: 256,
        max_uniform_block: 65_536,
        ..Default::default()
    }
}

fn backend_name_for(id: u32) -> &'static str {
    match id {
        backend_id::METAL => "hal-metal",
        backend_id::VULKAN => "hal-vulkan",
        backend_id::D3D11 => "hal-d3d11",
        backend_id::GL => "hal-gl",
        backend_id::NVCHANNEL => "hal-nvchannel",
        backend_id::AGX => "hal-agx",
        backend_id::MALI => "hal-mali",
        backend_id::AMD => "hal-amd",
        backend_id::INTEL => "hal-intel",
        backend_id::HEADLESS => "hal-headless",
        _ => "hal-native",
    }
}

/// Process-wide HAL handle shared across all `HalGpuDevice` sessions.
pub struct HalHost {
    backend_id: u32,
    info: HalInfo,
    backend_name: &'static str,
    in_process_headless: bool,
    parked_session: Mutex<Option<HalInfo>>,
}

impl HalHost {
    fn new_headless() -> Self {
        Self {
            backend_id: backend_id::HEADLESS,
            info: headless_hal_info(),
            backend_name: "hal-headless",
            in_process_headless: true,
            parked_session: Mutex::new(None),
        }
    }

    pub fn new(mode: HalBackendMode) -> Self {
        if mode == HalBackendMode::Headless
            || std::env::var("MAKEPAD_HAL_BACKEND").as_deref() == Ok("headless")
        {
            return Self::new_headless();
        }
        #[cfg(target_vendor = "apple")]
        let info = {
            let info = open_aux(backend_id::AUTO);
            if info.session == 0 { open_aux(backend_id::METAL) } else { info }
        };
        #[cfg(windows)]
        let info = {
            let info = open_aux(backend_id::AUTO);
            if info.session == 0 { open_aux(backend_id::D3D11) } else { info }
        };
        #[cfg(not(any(target_vendor = "apple", windows)))]
        let info = open_aux(backend_id::AUTO);
        if info.session == 0 {
            return Self::new_headless();
        }
        let actual_backend = if info.backend == 0 {
            backend_id::HEADLESS
        } else {
            info.backend
        };
        Self {
            backend_id: actual_backend,
            info,
            backend_name: backend_name_for(actual_backend),
            in_process_headless: false,
            parked_session: Mutex::new(Some(info)),
        }
    }

    /// What the AGX HAL says of itself, over buffers in this process.
    #[cfg(test)]
    pub(crate) fn agx_in_process() -> Self {
        let formats = [hal_fmt::RGBA8, hal_fmt::BGRA8, hal_fmt::R8, hal_fmt::RG8, hal_fmt::RGBA16F, hal_fmt::R32UINT, hal_fmt::DEPTH32F].iter().fold(0, |bits, f| bits | 1u64 << f);
        let info = HalInfo { backend: backend_id::AGX, dialect: hal_dialect::AGX, formats, ..headless_hal_info() };
        Self { backend_id: backend_id::AGX, info, backend_name: backend_name_for(backend_id::AGX), in_process_headless: true,
            parked_session: Mutex::new(None) }
    }

    pub fn backend_id(&self) -> u32 {
        self.backend_id
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    pub fn dialect(&self) -> u32 {
        self.info.dialect
    }

    pub fn info(&self) -> HalInfo {
        self.info
    }

    pub fn open_session(&self) -> Result<HalSession, GpuError> {
        if self.in_process_headless {
            return Ok(HalSession::new_headless(self.info));
        }
        if let Some(info) = self.parked_session.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Ok(HalSession::new_global(info));
        }
        let info = open_aux(backend_id::AUTO);
        if info.session == 0 {
            return Err(GpuError::ContextLost(
                "failed to open makepad-hal session".into(),
            ));
        }
        Ok(HalSession::new_global(info))
    }
}

impl Drop for HalHost {
    fn drop(&mut self) {
        if let Some(info) = self.parked_session.lock().unwrap_or_else(|e| e.into_inner()).take() {
            close_global_session(info.session);
        }
    }
}

enum SessionTransport {
    GlobalHal(EventStore),
    Headless(HeadlessBufferStore),
}

/// HAL copies the command and upload slices before returning. The three
/// writers can therefore rotate even if a fourth pass arrives before the
/// first FrameDone. Resources referenced by those passes live independently.
pub const IN_FLIGHT_FRAMES: usize = 3;

enum Retirement {
    Buffer(HalId),
    Texture(HalId),
    Pipeline(HalId),
    Presentation(GpuSurfaceLease),
    Read(SurfaceRead),
    Picture(FrameLease),
    Signal(u64),
}

/// The HAL keeps the last generation even after a texture is gone.
/// Reuse bounds its table by the concurrently held textures.
#[derive(Default)]
struct TextureIds {
    live: Vec<u32>,
    available: Vec<HalId>,
}

impl TextureIds {
    fn take(&mut self) -> HalId {
        if let Some(id) = self.available.pop() {
            self.live[id.index as usize - 1] = id.gen;
            return id;
        }
        self.live.push(1);
        HalId::new(self.live.len() as u32, 1)
    }

    fn release(&mut self, id: HalId) -> bool {
        let Some(index) = id.index.checked_sub(1) else { return false };
        let Some(generation) = self.live.get_mut(index as usize) else { return false };
        if *generation == 0 || *generation != id.gen { return false; }
        *generation = 0;
        if let Some(next) = id.gen.checked_add(1) {
            self.available.push(HalId::new(id.index, next));
        }
        true
    }
}

/// One isolated HAL session belonging to a `HalGpuDevice`.
pub struct HalSession {
    info: HalInfo,
    pub writer: CmdWriter,
    transport: SessionTransport,
    next_buf: u32,
    textures: TextureIds,
    next_pipe: u32,
    next_req: u32,
    next_frame: u64,
    pub device_lost: Option<String>,
    pub pending_events: Vec<GpuDeviceEvent>,
    // Registered until collected or destroyed. Replies may arrive in any order.
    pending_pipelines: HashMap<HalId, Option<Result<(), String>>>,
    staging: [CmdWriter; IN_FLIGHT_FRAMES - 1],
    submitted: GpuFenceToken,
    completed: GpuFenceToken,
    retirements: VecDeque<(GpuFenceToken, Retirement)>,
    transfers_pending: bool,
    blocking_pumps: u64,
    shared_textures: HashMap<HalId, u64>,
    /// The texture a share waits on, and whether the device gave it up instead of sharing it.
    awaited_share: Option<(HalId, bool)>,
    imported_textures: HashMap<HalId, bool>,
    readbacks: HashMap<u32, (u32, Vec<u8>)>,
    /// What a session without a driver answers every texture readback with.
    #[cfg(test)]
    pub(crate) texels: Option<(u32, Vec<u8>)>,
    /// The image copies it was asked for.
    #[cfg(test)]
    pub(crate) copies: Vec<(HalId, HalId, TextureCopyParams)>,
    buffer_reads: HashMap<u32, (u32, Vec<Vec<u8>>)>,
    /// Writable storage views the prepared render pass writes: copied back into their
    /// buffers in submission order, or merged where they overlap (see `draws`).
    render_copy_backs: Vec<CopyBack>,
    render_merges: Vec<MergeBack>,
}

mod draws;

impl HalSession {
    fn with_transport(info: HalInfo, transport: SessionTransport) -> Self {
        Self {
            info,
            writer: CmdWriter::new(info.session),
            transport,
            next_buf: 1,
            textures: TextureIds::default(),
            next_pipe: 1,
            next_req: 1,
            next_frame: 1,
            device_lost: None,
            pending_events: Vec::new(),
            pending_pipelines: HashMap::new(),
            staging: std::array::from_fn(|_| CmdWriter::new(info.session)),
            submitted: GpuFenceToken(0),
            completed: GpuFenceToken(0),
            retirements: VecDeque::new(),
            transfers_pending: false,
            blocking_pumps: 0,
            shared_textures: HashMap::new(),
            awaited_share: None,
            imported_textures: HashMap::new(),
            readbacks: HashMap::new(),
            #[cfg(test)]
            texels: None,
            #[cfg(test)]
            copies: Vec::new(),
            buffer_reads: HashMap::new(),
            render_copy_backs: Vec::new(),
            render_merges: Vec::new(),
        }
    }

    fn new_global(info: HalInfo) -> Self {
        let store = EventStore::new(info.session, 256, 256 * 1024);
        Self::with_transport(info, SessionTransport::GlobalHal(store))
    }

    fn new_headless(info: HalInfo) -> Self {
        Self::with_transport(info, SessionTransport::Headless(HeadlessBufferStore::default()))
    }

    pub fn info(&self) -> HalInfo {
        self.info
    }

    pub fn is_headless(&self) -> bool {
        self.info.backend == backend_id::HEADLESS || self.info.dialect == hal_dialect::NONE
    }

    pub fn alloc_buffer_id(&mut self) -> HalId {
        let idx = self.next_buf;
        self.next_buf = self.next_buf.wrapping_add(1).max(1);
        HalId::new(idx, 1)
    }

    pub fn alloc_texture_id(&mut self) -> HalId {
        self.textures.take()
    }

    /// The surface broker already submitted the destroys on the owning
    /// session after the last compositor reader released its lease.
    pub(crate) fn recycle_destroyed_textures(&mut self, ids: &mut Vec<HalId>) {
        for id in ids.drain(..) { self.textures.release(id); }
    }

    pub fn alloc_pipeline_id(&mut self) -> HalId {
        let idx = self.next_pipe;
        self.next_pipe = self.next_pipe.wrapping_add(1).max(1);
        HalId::new(idx, 1)
    }

    pub fn next_req_id(&mut self) -> u32 {
        let id = self.next_req;
        self.next_req = self.next_req.wrapping_add(1).max(1);
        id
    }

    pub fn next_frame_id(&mut self) -> u64 {
        let id = self.next_frame;
        self.next_frame += 1;
        id
    }

    pub fn flush(&mut self) {
        if !self.writer.is_empty() {
            if matches!(self.transport, SessionTransport::GlobalHal(_)) {
                let buf = self.writer.buf();
                hal_submit(&buf);
            }
            self.writer.clear();
        }
    }

    /// Drains all available HAL events non-blockingly (or with `timeout_ns`).
    pub fn pump(&mut self, timeout_ns: u64) {
        let SessionTransport::GlobalHal(events) = &mut self.transport else { return };
        let device_lost = &mut self.device_lost;
        let pending_events = &mut self.pending_events;
        let pending_pipelines = &mut self.pending_pipelines;
        let completed = &mut self.completed;
        self.blocking_pumps += u64::from(timeout_ns != 0);
        let shared_textures = &mut self.shared_textures;
        let awaited_share = &mut self.awaited_share;
        let imported_textures = &mut self.imported_textures;
        let readbacks = &mut self.readbacks;
        let buffer_reads = &mut self.buffer_reads;

        events.pump_hal_events(timeout_ns, |_, ev, held| match ev {
            HalEvent::PipelineReady { pipeline } => {
                if let Some(slot) = pending_pipelines.get_mut(&pipeline) { *slot = Some(Ok(())); }
            }
            HalEvent::PipelineFailed { pipeline, log } => {
                if let Some(slot) = pending_pipelines.get_mut(&pipeline) {
                    *slot = Some(Err(String::from_utf8_lossy(log).into_owned()));
                }
            }
            HalEvent::PipelineLayoutFailed { log, .. } => {
                pending_events.push(GpuDeviceEvent::ValidationError(
                    String::from_utf8_lossy(log).into_owned(),
                ));
            }
            // HAL retires frames in submission order, including dropped frames.
            HalEvent::FrameDone { frame, .. } => { completed.0 = completed.0.max(frame); }
            HalEvent::TextureShared { texture, handle } => { shared_textures.insert(texture, handle); }
            // A texture the device could not make as asked is evicted rather than shared.
            HalEvent::TextureEvicted { texture } => {
                if let Some((id, gone)) = awaited_share { *gone |= *id == texture; }
            }
            HalEvent::TextureImported { texture, ok } => { imported_textures.insert(texture, ok); }
            HalEvent::Readback { req, status, .. } => {
                let bytes = held.first().map(|h| h.to_vec()).unwrap_or_default();
                readbacks.insert(req, (status, bytes));
            }
            HalEvent::BufferLeases { req, status, .. } => {
                let slices = held.iter().map(|h| h.to_vec()).collect();
                buffer_reads.insert(req, (status, slices));
            }
            HalEvent::DeviceLost { generation, .. } => {
                let reason = format!("The GPU device was lost (generation {generation})");
                if device_lost.is_none() {
                    *device_lost = Some(reason.clone());
                    pending_events.push(GpuDeviceEvent::DeviceLost { reason });
                }
            }
            _ => {}
        });
        let queued = self.writer.len();
        while self.retirements.front().is_some_and(|(fence, _)| *fence <= self.completed) {
            let (_, entry) = self.retirements.pop_front().unwrap();
            self.release(entry);
        }
        // A poll can be the last operation on an idle device.
        if self.writer.len() > queued { self.flush(); }
    }

    pub fn poll_completed_fence(&mut self) -> GpuFenceToken {
        self.pump(0);
        self.completed
    }

    /// The number of HAL event requests that permitted the driver to block.
    pub fn blocking_pumps(&self) -> u64 { self.blocking_pumps }

    fn release(&mut self, entry: Retirement) {
        match entry {
            Retirement::Buffer(id) => self.writer.buffer_destroy(id),
            Retirement::Texture(id) => {
                if self.textures.release(id) { self.writer.texture_destroy(id); }
            }
            Retirement::Pipeline(id) => self.writer.pipeline_destroy(id),
            Retirement::Presentation(lease) => drop(lease),
            Retirement::Read(read) => drop(read),
            Retirement::Picture(lease) => drop(lease),
            Retirement::Signal(fence_id) => self.pending_events.push(GpuDeviceEvent::SubmissionComplete { fence_id }),
        }
    }

    fn retire(&mut self, entry: Retirement) {
        if self.submitted <= self.completed {
            self.release(entry);
        } else {
            self.retirements.push_back((self.submitted, entry));
        }
    }

    fn wait_until<T>(&mut self, label: &str, mut check: impl FnMut(&mut Self) -> Option<T>) -> Result<T, GpuError> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(reason) = &self.device_lost {
                return Err(GpuError::ContextLost(reason.clone()));
            }
            if let Some(val) = check(self) {
                return Ok(val);
            }
            if Instant::now() >= deadline {
                return Err(GpuError::ContextLost(format!("timed out waiting for the GPU: {label}")));
            }
            self.pump(2_000_000);
        }
    }

    pub fn create_buffer(&mut self, kind: u16, size: u64) -> HalId {
        let id = self.alloc_buffer_id();
        match &mut self.transport {
            SessionTransport::GlobalHal(_) => {
                self.writer.buffer_create(id, kind, size.max(4), Attr::default());
            }
            SessionTransport::Headless(store) => store.create(id, size),
        }
        id
    }

    pub fn update_buffer(&mut self, id: HalId, offset: u64, data: &[u8]) {
        if !data.is_empty() {
            match &mut self.transport {
                SessionTransport::GlobalHal(_) => { self.transfers_pending = true; self.writer.buffer_update(id, offset, data); }
                SessionTransport::Headless(store) => store.update(id, offset, data),
            }
        }
    }

    pub fn clear_buffer(&mut self, id: HalId, offset: u64, len: u64) {
        if self.is_agx() {
            // The HAL has no buffer clears. Each piece leaves before the next is written, so a
            // large buffer's zeros are never all in the command stream.
            static ZEROS: [u8; 256 << 10] = [0; 256 << 10];
            let mut at = 0;
            while at < len {
                if at > 0 { self.flush(); }
                let n = (len - at).min(ZEROS.len() as u64);
                self.update_buffer(id, offset + at, &ZEROS[..n as usize]);
                at += n;
            }
        } else if len > 0 {
            match &mut self.transport {
                SessionTransport::GlobalHal(_) => { self.transfers_pending = true; self.writer.buffer_clear(id, offset, len); }
                SessionTransport::Headless(store) => store.clear(id, offset, len),
            }
        }
    }

    pub fn copy_buffer(&mut self, src: HalId, dst: HalId, src_off: u64, dst_off: u64, len: u64) {
        if len > 0 {
            match &mut self.transport {
                SessionTransport::GlobalHal(_) => { self.transfers_pending = true; self.writer.buffer_copy(src, dst, src_off, dst_off, len); }
                SessionTransport::Headless(store) => store.copy(src, dst, src_off, dst_off, len),
            }
        }
    }

    pub fn destroy_buffer(&mut self, id: HalId) {
        match &mut self.transport {
            SessionTransport::GlobalHal(_) => {
                self.seal_transfers();
                self.retire(Retirement::Buffer(id));
            }
            SessionTransport::Headless(store) => store.destroy(id),
        }
    }

    /// Whether the session is the Apple AGX HAL's (see [`crate::agx`]).
    pub(crate) fn is_agx(&self) -> bool { self.info.dialect == hal_dialect::AGX }

    pub fn create_texture(&mut self, usage: u16, format: u32, w: u32, h: u32, depth: u32, mips: u32) -> HalId {
        let id = self.alloc_texture_id();
        // See `crate::agx`: the device refuses what would reach another level.
        let mips = if self.is_agx() { 1 } else { mips };
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.texture_create(id, usage, format, w, h, [depth as u16, mips as u16], Attr::default());
        }
        id
    }

    pub fn update_texture(&mut self, id: HalId, mip: u16, rect: [u32; 4], layer: u32, data: &[u8]) {
        if !data.is_empty() && matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.transfers_pending = true;
            self.writer.texture_update(id, mip, rect, layer, data);
        }
    }

    pub fn update_stencil_plane(&mut self, id: HalId, mip: u32, rect: [u32; 4], layer: u32, data: &[u8]) -> bool {
        if self.info.flags & info_flags::STENCIL_PLANE_UPLOAD == 0 { return false; }
        self.transfers_pending = true;
        self.writer.texture_update_stencil(id, mip as u16, rect, layer, data);
        true
    }

    /// A subresource upload: array layer `layer` of level `mip`, or for a volume slice `layer`
    /// of level 0, which HAL takes as a 3D box (it has no upload of a volume's other levels).
    pub fn update_subresource(&mut self, id: HalId, volume: bool, mip: u32, rect: [u32; 4], layer: u32, data: &[u8]) {
        if !volume || mip > 0 {
            self.update_texture(id, mip as u16, rect, layer, data);
        } else if !data.is_empty() && matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.transfers_pending = true;
            self.writer.texture_update_3d_owned(id, rect, [layer as u16, 1], data.to_vec());
        }
    }

    pub fn copy_texture(&mut self, src: HalId, dst: HalId, params: TextureCopyParams) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.transfers_pending = true;
            self.writer.texture_copy_params(src, dst, params);
            return;
        }
        #[cfg(test)]
        self.copies.push((src, dst, params));
    }

    pub fn generate_mips(&mut self, id: HalId) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.transfers_pending = true;
            self.writer.texture_generate_mips(id);
        }
    }

    pub fn destroy_texture(&mut self, id: HalId) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.seal_transfers();
            self.retire(Retirement::Texture(id));
        } else {
            self.textures.release(id);
        }
    }

    pub fn create_pipeline_sync(&mut self, dialect: u32, blob: &[u8]) -> Result<HalId, GpuError> {
        let id = self.begin_pipeline(dialect, blob);
        if let Err(e) = self.finish_pipeline(id) {
            self.destroy_pipeline(id);
            return Err(e);
        }
        Ok(id)
    }

    pub(crate) fn begin_pipeline(&mut self, dialect: u32, blob: &[u8]) -> HalId {
        let id = self.alloc_pipeline_id();
        if matches!(self.transport, SessionTransport::Headless(_)) {
            return id;
        }
        self.pending_pipelines.insert(id, None);
        self.writer.pipeline_create(id, dialect, Attr::default(), blob);
        self.flush();
        id
    }

    pub(crate) fn finish_pipeline(&mut self, id: HalId) -> Result<(), GpuError> {
        if !self.pending_pipelines.contains_key(&id) { return Ok(()); }
        let res = self.wait_until("pipeline compile", |s| s.pending_pipelines.get_mut(&id)?.take())?;
        self.pending_pipelines.remove(&id);
        match res {
            Ok(()) => Ok(()),
            // the driver's text names the backend: it is for this process's log, not for the page
            Err(log) => {
                eprintln!("[web-gpu] pipeline failed: {log}");
                Err(GpuError::ShaderCompile("the GPU driver refused the pipeline".into()))
            }
        }
    }

    pub fn destroy_pipeline(&mut self, id: HalId) {
        self.pending_pipelines.remove(&id);
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.retire(Retirement::Pipeline(id));
        }
    }

    pub(crate) fn submit_frame(&mut self, frame_id: u64) {
        self.flush();
        self.submitted = GpuFenceToken(frame_id);
        self.transfers_pending = false;
        if matches!(self.transport, SessionTransport::Headless(_)) {
            self.completed = self.submitted;
            return;
        }
        let next = ((frame_id - 1) % self.staging.len() as u64) as usize;
        std::mem::swap(&mut self.writer, &mut self.staging[next]);
    }

    /// A transfer outside a render or compute packet has no FrameDone of
    /// its own. Only add a marker when a lifetime or signal depends on it.
    fn seal_transfers(&mut self) {
        if !self.transfers_pending { return; }
        let frame = self.next_frame_id();
        self.writer.frame_begin(frame, FrameMeta::default());
        self.writer.frame_end(HalId::NONE, target::COMPUTE);
        self.submit_frame(frame);
    }

    pub(crate) fn signal_fence(&mut self, id: u64) {
        self.seal_transfers();
        self.retire(Retirement::Signal(id));
    }

    pub(crate) fn retain_presentation(&mut self, lease: GpuSurfaceLease) {
        self.seal_transfers();
        // The global HAL orders this session's write before a later UI
        // submission. Keep a second pin for early consumer drops. Producer
        // serials and UI submission serials belong to different queues.
        self.retire(Retirement::Presentation(lease));
    }

    /// Keeps a reader of another producer's frame until the work submitted so far, which
    /// samples it, has completed.
    pub(crate) fn retain_read(&mut self, read: SurfaceRead) {
        self.seal_transfers();
        self.retire(Retirement::Read(read));
    }

    pub(crate) fn retain_picture(&mut self, lease: FrameLease) {
        self.seal_transfers();
        self.retire(Retirement::Picture(lease));
    }

    /// Readers this queue still holds for work the GPU has not completed.
    pub(crate) fn pending_reads(&self) -> usize {
        self.retirements.iter().filter(|(_, entry)| matches!(entry, Retirement::Read(_) | Retirement::Picture(_))).count()
    }

    /// A lost device completes nothing more: nothing of it reads a leased frame again.
    pub(crate) fn release_reads(&mut self) {
        self.retirements.retain(|(_, entry)| !matches!(entry, Retirement::Read(_) | Retirement::Picture(_)));
    }

    /// Once the producer is gone, no slot can be reused. Native HAL
    /// teardown orders the last destroy commands behind all submitted
    /// work. Drop producer pins here, before a surviving reader takes the
    /// session, so the session cannot own a reader of its own broker.
    pub(crate) fn detach_producer(&mut self) {
        for (id, _) in self.pending_pipelines.drain() {
            self.writer.pipeline_destroy(id);
        }
        while let Some((_, entry)) = self.retirements.pop_front() {
            if !matches!(entry, Retirement::Signal(_)) { self.release(entry); }
        }
        self.flush();
    }

    pub fn begin_texture_readback(&mut self, id: HalId, rect: [u32; 4]) -> u32 {
        let req = self.next_req_id();
        if matches!(self.transport, SessionTransport::Headless(_)) {
            let answer = (readback::NO_RASTER, Vec::new());
            #[cfg(test)]
            let answer = self.texels.clone().unwrap_or(answer);
            self.readbacks.insert(req, answer);
        } else {
            self.writer.texture_readback(id, req, rect);
            self.flush();
        }
        req
    }

    pub fn poll_texture_readback(&mut self, req: u32) -> Result<Option<(u32, Vec<u8>)>, GpuError> {
        self.poll_completed_fence();
        if let Some(reason) = &self.device_lost { return Err(GpuError::ContextLost(reason.clone())); }
        match self.readbacks.remove(&req) {
            Some((readback::DEVICE_LOST, _)) => Err(GpuError::ContextLost("device lost during texture readback".into())),
            result => Ok(result),
        }
    }

    /// The handle another session imports the texture by (zero: none, as headless). `None`
    /// when the device could not make the texture shareable and gave it up.
    pub fn share_texture(&mut self, id: HalId) -> Result<Option<u64>, GpuError> {
        if matches!(self.transport, SessionTransport::Headless(_)) {
            return Ok(Some(0));
        }
        self.writer.texture_share(id);
        self.awaited_share = Some((id, false));
        self.flush();
        let answer = self.wait_until("texture share", |s| match s.shared_textures.remove(&id) {
            Some(handle) => Some(Some(handle)),
            None => (s.awaited_share == Some((id, true))).then_some(None),
        });
        self.awaited_share = None;
        // A failed shared allocation is already gone on the device.
        if matches!(answer, Ok(None)) { self.textures.release(id); }
        answer
    }

    /// A texture over an image the host owns (`texture_handle::*`). The handle stays in this
    /// process; a headless session has nothing behind the id.
    pub(crate) fn import_texture(&mut self, handle: u64, kind: u32) -> Result<HalId, GpuError> {
        self.import_textures(handle, [kind]).map(|[id]| id)
    }

    /// One round trip for all the planes, including the case in which only
    /// one of them can be imported. Never leave a partial picture installed.
    pub(crate) fn import_textures<const N: usize>(&mut self, handle: u64, kinds: [u32; N]) -> Result<[HalId; N], GpuError> {
        let ids = kinds.map(|_| self.alloc_texture_id());
        if matches!(self.transport, SessionTransport::Headless(_)) {
            return Ok(ids);
        }
        for (id, kind) in ids.into_iter().zip(kinds) { self.writer.texture_import(id, handle, kind); }
        self.flush();
        self.wait_until("texture import", |s| ids.iter().all(|id| s.imported_textures.contains_key(id)).then_some(()))?;
        let imported = ids.map(|id| self.imported_textures.remove(&id) == Some(true));
        if imported.iter().all(|&ok| ok) { return Ok(ids); }
        for (id, ok) in ids.into_iter().zip(imported) {
            if ok { self.destroy_texture(id); } else { self.textures.release(id); }
        }
        Err(GpuError::Unsupported("the GPU cannot sample the host surface".into()))
    }

    pub fn readback_texture(&mut self, id: HalId, rect: [u32; 4]) -> Result<(u32, Vec<u8>), GpuError> {
        let req = self.begin_texture_readback(id, rect);
        if let Some(result) = self.poll_texture_readback(req)? { return Ok(result); }
        // A WebGL typed-array readPixels must return populated bytes on the
        // calling site thread. Only this readback depends on its reply.
        let (status, bytes) = self.wait_until("texture readback", |s| s.readbacks.remove(&req))?;
        if status == readback::DEVICE_LOST {
            return Err(GpuError::ContextLost("device lost during texture readback".into()));
        }
        Ok((status, bytes))
    }

    pub fn read_buffer(&mut self, id: HalId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        if let SessionTransport::Headless(store) = &self.transport {
            return store.read(id, offset, len);
        }
        let req = self.next_req_id();
        self.writer.read_buffers(req, &[BufferReadRange { id, offset, len }]);
        self.flush();
        let (status, mut slices) = self.wait_until("buffer readback", |s| s.buffer_reads.remove(&req))?;
        if status == readback::DEVICE_LOST {
            return Err(GpuError::ContextLost("device lost during buffer readback".into()));
        }
        if status != readback::OK || slices.is_empty() {
            return Err(GpuError::Validation(format!("buffer readback failed (status {status})")));
        }
        Ok(slices.remove(0))
    }

    /// Encodes and submits a validated render pass frame.
    pub fn submit_render_pass_frame(
        &mut self,
        pass: Pass,
        colors: &[ColorSlot],
        primary_target: HalId,
        mut prepared: PreparedPass<'_>,
    ) -> Result<(), GpuError> {
        let copy_backs = std::mem::take(&mut self.render_copy_backs);
        let merges = std::mem::take(&mut self.render_merges);
        if matches!(self.transport, SessionTransport::Headless(_)) {
            self.writer.clear();
            return Ok(());
        }
        self.submit_draws(pass, colors, primary_target, &mut prepared)?;
        for c in copy_backs {
            self.copy_buffer(c.view, c.dst, 0, c.offset, c.len);
        }
        for m in merges {
            self.merge_back(m)?;
        }
        Ok(())
    }

    fn submit_draws(&mut self, mut pass: Pass, colors: &[ColorSlot], primary_target: HalId, prepared: &mut PreparedPass<'_>) -> Result<(), GpuError> {
        let frame_id = self.next_frame_id();
        self.writer.frame_begin(frame_id, FrameMeta::default());
        self.writer.put_pass_colors(&mut pass, colors);
        let data = &mut prepared.bindings;
        if !data.texture_mips.is_empty() {
            let ranges: Vec<_> = prepared.draws.iter().map(|d| {
                let r = self.writer.put_pairs(&data.texture_mips[d.binds.texture_mips.clone()]);
                [r.off, r.len]
            }).collect();
            pass.texture_mip_ranges = self.writer.put_pairs(&ranges);
        }
        self.writer.pass(pass);
        for pd in &mut prepared.draws {
            let b = &pd.binds;
            if !b.textures.is_empty() {
                pd.draw.tex = self.writer.put_ids(&data.textures[b.textures.clone()]);
            }
            if !b.storage.is_empty() {
                pd.draw.storage_buffers = self.writer.put_ids(&data.storage[b.storage.clone()]);
            }
            if let Some(range) = pd.inst_range {
                pd.draw.inst_ranges = self.writer.put_pairs(&[range]);
            }
            for (slot, bytes) in pd.inline_uniforms(data) {
                if (*slot as usize) < 4 && !bytes.is_empty() {
                    pd.draw.uniforms[*slot as usize] = self.writer.put_uniform_bytes(bytes);
                }
            }
            if let Some(mut ext) = pd.ext {
                if b.ubufs[4..].iter().any(|u| !u.is_none()) {
                    ext.ubufs_extra = self.writer.put_ids(&b.ubufs[4..]);
                }
                if !b.samplers.is_empty() {
                    ext.samplers = self.writer.put_items(&data.samplers[b.samplers.clone()]);
                }
                self.writer.draw_ext(pd.draw, ext);
            } else {
                self.writer.draw(pd.draw);
            }
        }
        self.writer.frame_end(primary_target, target::TEXTURE);
        self.submit_frame(frame_id);
        Ok(())
    }

    /// Encodes and submits a validated compute pass frame.
    pub fn submit_compute_pass_frame(
        &mut self,
        dispatches: Vec<PendingDispatch>,
    ) -> Result<(), GpuError> {
        if dispatches.is_empty() {
            return Ok(());
        }
        if matches!(self.transport, SessionTransport::Headless(_)) {
            self.writer.clear();
            return Ok(());
        }
        let frame_id = self.next_frame_id();
        self.writer.frame_begin(frame_id, FrameMeta::default());
        let mut hal_dispatches = Vec::with_capacity(dispatches.len());
        for d in dispatches {
            let b = self.writer.put_ids(&d.buffers);
            let t = self.writer.put_ids(&d.textures);
            let s = self.writer.put_ids(&d.sampled);
            let params = self.writer.put_bytes(&d.params);
            hal_dispatches.push(Dispatch {
                pipeline: d.pipeline,
                groups: d.groups,
                indirect_buffer: d.indirect,
                indirect_offset: d.indirect_offset,
                params,
                buffers: Range { off: b.off * 8, len: b.len * 8 },
                textures: Range { off: t.off * 8, len: t.len * 8 },
                sampled: Range { off: s.off * 8, len: s.len * 8 },
                timer: StrId::default(),
            });
        }
        self.writer
            .compute_pass(StrId::default(), StrId::default(), &hal_dispatches);
        self.writer.frame_end(HalId::NONE, target::COMPUTE);
        self.submit_frame(frame_id);
        Ok(())
    }
}

impl HalSession {
    pub fn close(&mut self) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) && self.info.session != 0 {
            self.writer.quit();
            self.flush();
        }
        self.transport = SessionTransport::Headless(HeadlessBufferStore::default());
    }
}

impl Drop for HalSession {
    fn drop(&mut self) {
        self.close();
    }
}

#[test]
fn texture_slots_are_reused_only_after_retirement_and_with_fresh_generations() {
    let mut session = HalSession::new_headless(headless_hal_info());
    session.submitted = GpuFenceToken(1);
    let first = session.alloc_texture_id();
    session.retire(Retirement::Texture(first));
    let second = session.alloc_texture_id();
    assert_ne!(first.index, second.index);
    let (fence, entry) = session.retirements.pop_front().unwrap();
    session.completed = fence;
    session.release(entry);
    let mut current = session.alloc_texture_id();
    assert_eq!(current.index, first.index);
    assert!(current.gen > first.gen);
    assert!(!session.textures.release(first));
    for _ in 0..1000 {
        session.retire(Retirement::Texture(current));
        assert!(!session.textures.release(current));
        let next = session.alloc_texture_id();
        assert_eq!(next.index, first.index);
        assert_eq!(next.gen, current.gen + 1);
        current = next;
    }
    assert_eq!(session.textures.live.len(), 2);
    assert!(session.textures.release(second));
    session.textures.live[current.index as usize - 1] = u32::MAX;
    assert!(session.textures.release(HalId::new(current.index, u32::MAX)));
    assert_eq!(session.alloc_texture_id().index, second.index);
    assert_ne!(session.alloc_texture_id().index, current.index);
}
