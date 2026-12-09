#![forbid(unsafe_code)]

//! Safe (`#![forbid(unsafe_code)]`) wrapper over `makepad-hal` sessions, command submission,
//! synchronous pipeline/frame/readback/share waits, and `HalEvent::DeviceLost` propagation.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use makepad_hal::buffers::{CmdWriter, EventStore};
use makepad_hal::codec::ArenaSink;
use makepad_hal::events::HalEvent;
use makepad_hal::types::{
    backend_id, dialect as hal_dialect, format as hal_fmt, info_flags, open_flags,
    readback, target, Attr, BufferReadRange, Dispatch, FrameMeta, Id as HalId, OpenReq, Pass, Range, StrId, TextureCopyParams,
};
use makepad_hal::{hal_open, hal_submit, HalInfo};
use makepad_web_types::{GpuDeviceEvent, GpuError};

use crate::bind_state::{CopyBack, MergeBack};
use crate::buffer::HeadlessBufferStore;
use crate::pipeline::{PendingDispatch, PreparedDraw};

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
        formats: ((1u64 << hal_fmt::COUNT) - 1) | (1u64 << hal_fmt::RGBA8_SRGB),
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
        _ => "hal-headless",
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

/// One isolated HAL session belonging to a `HalGpuDevice`.
pub struct HalSession {
    info: HalInfo,
    pub writer: CmdWriter,
    transport: SessionTransport,
    next_buf: u32,
    next_tex: u32,
    next_pipe: u32,
    next_req: u32,
    next_frame: u64,
    pub device_lost: Option<String>,
    pub pending_events: Vec<GpuDeviceEvent>,
    ready_pipelines: HashMap<HalId, Result<(), String>>,
    completed_frames: HashMap<u64, ()>,
    shared_textures: HashMap<HalId, u64>,
    readbacks: HashMap<u32, (u32, Vec<u8>)>,
    buffer_reads: HashMap<u32, (u32, Vec<Vec<u8>>)>,
    /// Writable storage views the prepared render pass writes: copied back into their
    /// buffers once its frame completed, or merged where they overlap (see `draws`).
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
            next_tex: 1,
            next_pipe: 1,
            next_req: 1,
            next_frame: 1,
            device_lost: None,
            pending_events: Vec::new(),
            ready_pipelines: HashMap::new(),
            completed_frames: HashMap::new(),
            shared_textures: HashMap::new(),
            readbacks: HashMap::new(),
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
        let idx = self.next_tex;
        self.next_tex = self.next_tex.wrapping_add(1).max(1);
        HalId::new(idx, 1)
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
        let ready_pipelines = &mut self.ready_pipelines;
        let completed_frames = &mut self.completed_frames;
        let shared_textures = &mut self.shared_textures;
        let readbacks = &mut self.readbacks;
        let buffer_reads = &mut self.buffer_reads;

        events.pump_hal_events(timeout_ns, |_, ev, held| match ev {
            HalEvent::PipelineReady { pipeline } => { ready_pipelines.insert(pipeline, Ok(())); }
            HalEvent::PipelineFailed { pipeline, log } => {
                ready_pipelines.insert(pipeline, Err(String::from_utf8_lossy(log).into_owned()));
            }
            HalEvent::PipelineLayoutFailed { log, .. } => {
                pending_events.push(GpuDeviceEvent::ValidationError(
                    String::from_utf8_lossy(log).into_owned(),
                ));
            }
            HalEvent::FrameDone { frame, .. } => { completed_frames.insert(frame, ()); }
            HalEvent::TextureShared { texture, handle } => { shared_textures.insert(texture, handle); }
            HalEvent::Readback { req, status, .. } => {
                let bytes = held.first().map(|h| h.to_vec()).unwrap_or_default();
                readbacks.insert(req, (status, bytes));
            }
            HalEvent::BufferLeases { req, status, .. } => {
                let slices = held.iter().map(|h| h.to_vec()).collect();
                buffer_reads.insert(req, (status, slices));
            }
            HalEvent::DeviceLost { generation, .. } => {
                let reason = format!("HAL GPU device lost (generation {generation})");
                if device_lost.is_none() {
                    *device_lost = Some(reason.clone());
                    pending_events.push(GpuDeviceEvent::DeviceLost { reason });
                }
            }
            _ => {}
        });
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
                return Err(GpuError::ContextLost(format!("timed out waiting for HAL {label}")));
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
                SessionTransport::GlobalHal(_) => self.writer.buffer_update(id, offset, data),
                SessionTransport::Headless(store) => store.update(id, offset, data),
            }
        }
    }

    pub fn clear_buffer(&mut self, id: HalId, offset: u64, len: u64) {
        if len > 0 {
            match &mut self.transport {
                SessionTransport::GlobalHal(_) => self.writer.buffer_clear(id, offset, len),
                SessionTransport::Headless(store) => store.clear(id, offset, len),
            }
        }
    }

    pub fn copy_buffer(&mut self, src: HalId, dst: HalId, src_off: u64, dst_off: u64, len: u64) {
        if len > 0 {
            match &mut self.transport {
                SessionTransport::GlobalHal(_) => self.writer.buffer_copy(src, dst, src_off, dst_off, len),
                SessionTransport::Headless(store) => store.copy(src, dst, src_off, dst_off, len),
            }
        }
    }

    pub fn destroy_buffer(&mut self, id: HalId) {
        match &mut self.transport {
            SessionTransport::GlobalHal(_) => self.writer.buffer_destroy(id),
            SessionTransport::Headless(store) => store.destroy(id),
        }
    }

    pub fn create_texture(&mut self, usage: u16, format: u32, w: u32, h: u32, depth: u32, mips: u32) -> HalId {
        let id = self.alloc_texture_id();
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.texture_create(id, usage, format, w, h, [depth as u16, mips as u16], Attr::default());
        }
        id
    }

    pub fn update_texture(&mut self, id: HalId, mip: u16, rect: [u32; 4], layer: u32, data: &[u8]) {
        if !data.is_empty() && matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.texture_update(id, mip, rect, layer, data);
        }
    }

    /// A subresource upload: array layer `layer` of level `mip`, or for a volume slice `layer`
    /// of level 0, which HAL takes as a 3D box (it has no upload of a volume's other levels).
    pub fn update_subresource(&mut self, id: HalId, volume: bool, mip: u32, rect: [u32; 4], layer: u32, data: &[u8]) {
        if !volume || mip > 0 {
            self.update_texture(id, mip as u16, rect, layer, data);
        } else if !data.is_empty() && matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.texture_update_3d_owned(id, rect, [layer as u16, 1], data.to_vec());
        }
    }

    pub fn copy_texture(&mut self, src: HalId, dst: HalId, params: TextureCopyParams) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.texture_copy_params(src, dst, params);
        }
    }

    pub fn generate_mips(&mut self, id: HalId) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.texture_generate_mips(id);
        }
    }

    pub fn destroy_texture(&mut self, id: HalId) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.texture_destroy(id);
        }
    }

    pub fn create_pipeline_sync(&mut self, dialect: u32, blob: &[u8]) -> Result<HalId, GpuError> {
        let id = self.alloc_pipeline_id();
        if matches!(self.transport, SessionTransport::Headless(_)) {
            return Ok(id);
        }
        self.writer.pipeline_create(id, dialect, Attr::default(), blob);
        self.flush();
        let res = self.wait_until("pipeline compile", |s| s.ready_pipelines.remove(&id))?;
        match res {
            Ok(()) => Ok(id),
            Err(log) => Err(GpuError::ShaderCompile(log)),
        }
    }

    pub fn destroy_pipeline(&mut self, id: HalId) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) {
            self.writer.pipeline_destroy(id);
        }
    }

    pub fn wait_frame(&mut self, frame_id: u64) -> Result<(), GpuError> {
        self.flush();
        if matches!(self.transport, SessionTransport::Headless(_)) {
            return Ok(());
        }
        self.wait_until("frame completion", |s| s.completed_frames.remove(&frame_id))
    }

    pub fn share_texture(&mut self, id: HalId) -> Result<u64, GpuError> {
        if matches!(self.transport, SessionTransport::Headless(_)) {
            return Ok(0);
        }
        self.writer.texture_share(id);
        self.flush();
        self.wait_until("texture share", |s| s.shared_textures.remove(&id))
    }

    pub fn readback_texture(&mut self, id: HalId, rect: [u32; 4]) -> Result<(u32, Vec<u8>), GpuError> {
        if matches!(self.transport, SessionTransport::Headless(_)) {
            return Ok((readback::NO_RASTER, Vec::new()));
        }
        let req = self.next_req_id();
        self.writer.texture_readback(id, req, rect);
        self.flush();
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
            return Err(GpuError::Validation(format!("HAL buffer readback failed (status {status})")));
        }
        Ok(slices.remove(0))
    }

    /// Encodes and submits a validated render pass frame and waits for completion.
    pub fn submit_render_pass_frame(
        &mut self,
        pass: Pass,
        primary_target: HalId,
        prepared: Vec<PreparedDraw>,
    ) -> Result<(), GpuError> {
        let copy_backs = std::mem::take(&mut self.render_copy_backs);
        let merges = std::mem::take(&mut self.render_merges);
        if matches!(self.transport, SessionTransport::Headless(_)) {
            self.writer.clear();
            return Ok(());
        }
        let frame_id = self.next_frame_id();
        self.writer.frame_begin(frame_id, FrameMeta::default());
        self.writer.pass(pass);
        for mut pd in prepared {
            if !pd.textures.is_empty() {
                pd.draw.tex = self.writer.put_ids(&pd.textures);
            }
            if !pd.storage.is_empty() {
                pd.draw.storage_buffers = self.writer.put_ids(&pd.storage);
            }
            if let Some(range) = pd.inst_range {
                pd.draw.inst_ranges = self.writer.put_pairs(&[range]);
            }
            for (slot, bytes) in &pd.inline_uniforms {
                if (*slot as usize) < 4 && !bytes.is_empty() {
                    pd.draw.uniforms[*slot as usize] = self.writer.put_uniform_bytes(bytes);
                }
            }
            if let Some(mut ext) = pd.ext {
                if pd.ubufs_extra.iter().any(|u| !u.is_none()) {
                    ext.ubufs_extra = self.writer.put_ids(&pd.ubufs_extra);
                }
                if !pd.samplers.is_empty() {
                    ext.samplers = self.writer.put_items(&pd.samplers);
                }
                self.writer.draw_ext(pd.draw, ext);
            } else {
                self.writer.draw(pd.draw);
            }
        }
        self.writer.frame_end(primary_target, target::TEXTURE);
        self.wait_frame(frame_id)?;
        for c in copy_backs {
            self.copy_buffer(c.view, c.dst, 0, c.offset, c.len);
        }
        for m in merges {
            self.merge_back(m)?;
        }
        Ok(())
    }

    /// Encodes and submits a validated compute pass frame and waits for completion.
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
        self.wait_frame(frame_id)
    }
}

impl Drop for HalSession {
    fn drop(&mut self) {
        if matches!(self.transport, SessionTransport::GlobalHal(_)) && self.info.session != 0 {
            self.writer.quit();
            self.flush();
        }
    }
}
