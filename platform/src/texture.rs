#[cfg(target_arch = "wasm32")]
use crate::os::web::CxOsTexture;
use {
    crate::{
        cx::Cx, id_pool::*, makepad_error_log::*, makepad_math::*, makepad_script::*, script::vm::*, HostBuf,
    },
    std::{
        rc::Rc,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        },
    },
};

/// Upload decoded images as mipmapped textures (`VecMipBGRAu8_32`) so minifying them on low-DPI
/// screens uses a mip chain instead of aliasing into a blocky look. Only helps when the source
/// has detail over the display size. Override with `MAKEPAD_IMAGE_MIPMAPS`.
pub fn image_cache_use_mipmaps() -> bool {
    if let Ok(v) = std::env::var("MAKEPAD_IMAGE_MIPMAPS") {
        return matches!(v.trim(), "1" | "true" | "on" | "yes");
    }
    // The Linux desktop HAL builds the mip chain on its Vulkan queue; MakepadOS
    // drivers (AGX/NV/V3D) accept single-level 2D image textures only.
    cfg!(all(target_os = "linux", not(makepad_os)))
}

/// A shared, reusable texture handle. GPU storage is allocated lazily by rendering.
///
/// [`Texture::release`] retires the current allocation, including through every
/// clone of this handle. The handle and its format/CPU pixels remain valid; the
/// next upload or render allocates fresh storage. Render contents are lost and
/// `InitWith` clears again. Release after removing retained readers/producers:
/// a retained pass that still uses this handle may allocate it again.
///
/// Lifetime serials belong to one `Cx` and count submitted HAL packets or WebGL
/// passes, not Draw events. Native completion comes from HAL `FrameDone`; WebGL
/// polls the browser's nonblocking fence bridge. The completed prefix covers
/// every earlier submission, including work discarded after device loss.
///
/// Native allocation bytes and pending retirements belong to the HAL ledger.
/// The browser owns WebGL allocations and does not report their sizes to Rust.
#[derive(Debug, Clone, PartialEq)]
pub struct Texture(Rc<PoolId>);

#[cfg(all(target_os = "linux", not(makepad_os)))]
#[derive(Debug)]
pub(crate) struct WeakTexture(std::rc::Weak<PoolId>);

#[cfg(all(target_os = "linux", not(makepad_os)))]
impl WeakTexture {
    pub(crate) fn upgrade(&self) -> Option<Texture> {
        self.0.upgrade().map(Texture)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Copy)]
pub struct TextureId(pub(crate) usize, u64);

/// A request accepted by one `Cx`. Tickets are never reused by that context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadbackTicket(pub u64);

/// Capture the pending producer, or copy the last rendered allocation when
/// there is no dirty producer. `next_render` explicitly waits for the next
/// execution of the attachment's pass (it does not request a repaint).
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadbackRequest {
    pub next_render: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadbackError {
    UnsupportedBackend,
    UnsupportedFormat,
    InvalidSize,
    NotRendered,
    /// The context has [`TEXTURE_READBACK_MAX_REQUESTS`] outstanding tickets.
    /// No ticket is accepted; retain the request and retry after taking results.
    Backpressure,
    Cancelled,
    AllocationChanged,
    DeviceLost,
    Failed,
}

impl std::fmt::Display for ReadbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "texture readback: {self:?}")
    }
}
impl std::error::Error for ReadbackError {}

/// How a backend's raw pixels are laid out (window grabs hand them on
/// unconverted; a texture readback is normalised, see [`TextureReadback`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // which ones a build makes depends on its backends
pub(crate) enum ReadbackChannelOrder { Bgra, Rgba }

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the web makes no raw grabs
pub(crate) enum ReadbackOrigin {
    /// Metal's raw window grab (`remote::deliver_grab_pixels`).
    TopLeft,
    #[cfg_attr(target_os = "android", allow(dead_code))] // constructed by the readbacks that arrive bottom-up
    BottomLeft,
}

/// The attachment's pixels in packed rows, top to bottom, with no padding.
/// BGRA8 attachments return RGBA8; other accepted formats retain their native
/// texel layout (see [`Texture::read_back`]). The alpha convention is the
/// attachment's. An error is a terminal result for the ticket, with no payload.
#[derive(Debug)]
pub struct TextureReadback {
    pub ticket: ReadbackTicket,
    pub allocation_generation: u64,
    /// Actual producing submission, in this Cx's renderer serial domain.
    pub producer_serial: u64,
    pub width: usize,
    pub height: usize,
    pub data: Result<crate::HostBuf, ReadbackError>,
}

/// Per-context admitted staging/result byte bound. Requests that cannot fit
/// wait with tickets in first-come, first-served order, uncharged until room
/// frees. Later requests cannot overtake a waiter. An oversized request is
/// admitted alone when no bytes are reserved.
pub const TEXTURE_READBACK_MAX_BYTES: usize = 32 * 1024 * 1024;
pub const TEXTURE_READBACK_MAX_REQUESTS: usize = 256;

/// Per-context requests and admitted reservations. Requests of any size that
/// cannot fit wait with tickets in first-come, first-served order; later
/// requests queue behind them. Waiting tickets reserve no bytes until admitted.
#[derive(Clone, Copy, Debug, Default)]
pub struct TextureReadbackUsage {
    pub requests: usize,
    /// Uncharged tickets of any size waiting for room or behind an earlier
    /// waiter, in first-come, first-served order.
    pub waiting: usize,
    /// Admitted staging/result capacity, including requests awaiting a producer,
    /// in-flight copies and undelivered results.
    pub reserved_bytes: usize,
}

pub(crate) struct ReadbackSlot {
    pub legacy: bool,
    pub texture: Texture,
    pub pass: Option<crate::draw_pass::DrawPassId>,
    pub pass_generation: Option<u64>,
    pub next_render: bool,
    /// A shared image written outside this Cx (see `Texture::read_back`): no
    /// producer serial exists for it, the copy takes what it holds.
    pub external: bool,
    pub previous_serial: u64,
    pub pending: bool,
    pub cancelled: bool,
    /// The reservation is charged until this slot's result is taken.
    pub admitted: bool,
    pub reserved_bytes: usize,
    pub result: TextureReadback,
    pub receive: Option<crate::makepad_network::mpsc::Receiver<Result<crate::HostBuf, ReadbackError>>>,
}

#[derive(Default)]
pub(crate) struct TextureReadbacks {
    pub next_ticket: u64,
    pub slots: Vec<ReadbackSlot>,
    pub reserved_bytes: usize,
    /// Legacy captures refused a ticket, retained until a later frame admits them.
    pub legacy_waiting: Vec<Texture>,
    pub legacy_retry: crate::event::NextFrame,
}

/// A one-shot completion sender. Capacity is reserved per ticket; unrelated
/// completions can never fill it. A dropped sender becomes an explicit error
/// when the owning renderer polls the receiver.
pub(crate) struct ReadbackCompletion(
    pub crate::makepad_network::mpsc::SyncSender<Result<crate::HostBuf, ReadbackError>>,
);

impl ReadbackCompletion {
    pub fn finish(self, result: Result<crate::HostBuf, ReadbackError>) {
        // There is exactly one producer and one message in this channel. The
        // only possible send failure is teardown of the owning Cx.
        let _ = self.0.try_send(result);
        crate::thread::SignalToUI::set_ui_signal();
    }
}

pub(crate) struct ReadbackWork {
    #[cfg(target_arch = "wasm32")]
    pub ticket: ReadbackTicket,
    pub texture_id: TextureId,
    pub width: usize,
    pub height: usize,
    #[cfg(target_arch = "wasm32")]
    pub reserved_bytes: usize,
    pub completion: ReadbackCompletion,
}

impl Cx {
    pub(crate) fn defer_render_texture_capture(&mut self, texture: &Texture) {
        if !self.textures.1.readbacks.legacy_waiting.contains(texture) {
            crate::log!("render texture capture: context readback request limit reached; texture {:?} waits", texture.texture_id());
            self.textures.1.readbacks.legacy_waiting.push(texture.clone());
        }
        if self.textures.1.readbacks.legacy_retry == crate::event::NextFrame::default() {
            self.textures.1.readbacks.legacy_retry = self.new_next_frame();
        }
    }

    /// Admit waiting tickets in slot order. Returns whether a copy can issue
    /// without a producer repaint, so callers outside the poll path can poll it.
    pub(crate) fn admit_waiting_readbacks(&mut self) -> bool {
        let mut copy_ready = false;
        for index in 0..self.textures.1.readbacks.slots.len() {
            let state = &self.textures.1.readbacks;
            let slot = &state.slots[index];
            if !slot.pending || slot.admitted { continue; }
            let fits = if slot.reserved_bytes > TEXTURE_READBACK_MAX_BYTES { state.reserved_bytes == 0 }
                else { slot.reserved_bytes <= TEXTURE_READBACK_MAX_BYTES.saturating_sub(state.reserved_bytes) };
            if !fits { break; }
            let painted = self.textures[slot.texture.texture_id()].producer_serial > slot.previous_serial;
            let state = &mut self.textures.1.readbacks;
            let slot = &mut state.slots[index];
            slot.admitted = true;
            if painted { slot.pass = None; }
            state.reserved_bytes += slot.reserved_bytes;
            copy_ready |= slot.pass.is_none();
        }
        copy_ready
    }

    pub(crate) fn validate_pending_readbacks(&mut self) {
        let mut latest = None;
        for index in 0..self.textures.1.readbacks.slots.len() {
            let slot = &self.textures.1.readbacks.slots[index];
            if !slot.pending { continue; }
            let id = slot.texture.texture_id();
            let texture = &self.textures[id];
            let error = if texture.allocation_generation > slot.result.allocation_generation
                || (texture.allocation_generation == slot.result.allocation_generation && texture.alloc.is_none()) {
                Some(ReadbackError::AllocationChanged)
            } else if let Some(pass) = slot.pass {
                let valid = self.passes.0.pool.get(pass.0).is_some_and(|entry| Some(entry.generation) == slot.pass_generation)
                    && !self.passes.0.is_free(pass.0)
                    && self.passes[pass].color_textures.iter().any(|attachment| attachment.texture.texture_id() == id);
                if !valid { Some(ReadbackError::Cancelled) }
                // A pass that is neither dirty nor incomplete has nothing more to paint: no new
                // picture will answer the request. The texture holds the pass's latest picture, so the
                // request reads that one instead (never rendered at all: NotRendered). An incomplete
                // pass (kept its picture while a pipeline compiles) paints again when it is ready,
                // and the request waits for that.
                else if !slot.next_render && !self.passes[pass].paint_dirty && !self.passes[pass].incomplete && texture.producer_serial == slot.previous_serial {
                    if texture.producer_serial == 0 { Some(ReadbackError::NotRendered) } else { latest = Some(index); None }
                } else { None }
            } else { None };
            if let Some(error) = error {
                let slot = &mut self.textures.1.readbacks.slots[index];
                slot.pending = false;
                slot.result.data = Err(error);
            } else if latest == Some(index) {
                self.textures.1.readbacks.slots[index].pass = None;
            }
        }
    }

    pub(crate) fn readback_pass_submitted(&mut self, pass: crate::draw_pass::DrawPassId, serial: u64) {
        for color in &self.passes[pass].color_textures {
            self.textures[color.texture.texture_id()].producer_serial = serial;
        }
    }

    pub(crate) fn take_readback_work(&mut self, pass: Option<crate::draw_pass::DrawPassId>) -> Vec<ReadbackWork> {
        let mut work = Vec::new();
        for index in 0..self.textures.1.readbacks.slots.len() {
            let slot = &self.textures.1.readbacks.slots[index];
            if !slot.pending || !slot.admitted || slot.pass != pass { continue; }
            let id = slot.texture.texture_id();
            let texture = &self.textures[id];
            let error = if texture.allocation_generation != slot.result.allocation_generation {
                Some(ReadbackError::AllocationChanged)
            } else if texture.alloc.as_ref().is_none_or(|alloc| alloc.width != slot.result.width || alloc.height != slot.result.height)
                || (texture.producer_serial == 0 && !slot.external) || (pass.is_some() && texture.producer_serial <= slot.previous_serial) {
                Some(ReadbackError::NotRendered)
            } else { None };
            let serial = texture.producer_serial;
            let slot = &mut self.textures.1.readbacks.slots[index];
            slot.pending = false;
            if let Some(error) = error {
                slot.result.data = Err(error);
                crate::thread::SignalToUI::set_ui_signal();
                continue;
            }
            slot.result.producer_serial = serial;
            let (send, receive) = crate::makepad_network::mpsc::sync_channel(1);
            slot.receive = Some(receive);
            work.push(ReadbackWork {
                #[cfg(target_arch = "wasm32")]
                ticket: slot.result.ticket,
                texture_id: id, width: slot.result.width, height: slot.result.height,
                #[cfg(target_arch = "wasm32")]
                reserved_bytes: slot.reserved_bytes, completion: ReadbackCompletion(send) });
        }
        work
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn fail_pending_readbacks(&mut self, error: ReadbackError) {
        for slot in &mut self.textures.1.readbacks.slots {
            if slot.pending { slot.pending = false; slot.result.data = Err(error); }
        }
        crate::thread::SignalToUI::set_ui_signal();
    }
}

impl TextureId {
    /// The pool generation of the slot this id names.
    pub(crate) fn generation(self) -> u64 {
        self.1
    }

    pub(crate) fn from_pool_slot(index: usize, generation: u64) -> Self {
        Self(index, generation)
    }
}

impl Default for TextureId {
    /// Returns a sentinel `TextureId` that does not correspond to any allocated texture.
    /// Used for audio-only players that carry no video output.
    fn default() -> Self {
        TextureId(usize::MAX, 0)
    }
}

impl Texture {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    pub(crate) fn downgrade(&self) -> WeakTexture {
        WeakTexture(Rc::downgrade(&self.0))
    }
    pub fn readers(&self) -> usize {
        Rc::strong_count(&self.0)
    }
    pub fn texture_id(&self) -> TextureId {
        TextureId(self.0.id, self.0.generation)
    }

    /// Whether the GPU has completed the last pass that drew into this texture
    /// (false before one did): another GPU user may read its pixels now (an
    /// encoder taking a shared texture by its handle). Polls completions.
    pub fn gpu_drawn(&self, cx: &mut Cx) -> bool {
        let serial = cx.textures[self.texture_id()].producer_serial;
        serial != 0 && cx.frame_completion_serial() >= serial
    }

    /// Queue a full colour render attachment without waiting for the GPU.
    /// RenderBGRAu8 returns RGBA8 bytes. On the HAL, RenderRGBAf16 and
    /// RenderRGBAf32 return little-endian floats in RGBA order (8 and 16 bytes
    /// per texel); RenderRGf16 returns two half-floats (4 bytes), RenderRf16
    /// and RenderRf32 one float (2 and 4 bytes), RenderRu32 one little-endian
    /// u32 (4 bytes), and RenderRu8 one byte. Rows are tightly packed.
    /// The browser bridge supports only RenderBGRAu8.
    ///
    /// The request follows its pending producer, or issues only an ordered
    /// copy when already rendered. On the HAL a SharedBGRAu8 image that no pass of
    /// this Cx renders (another process or renderer writes it: a hosted app's
    /// frame) is copied as it is now, whatever `next_render` says; its result
    /// carries `producer_serial` 0. Other formats return UnsupportedFormat.
    ///
    /// Tickets pin this handle. Requests of any size that cannot fit the room
    /// under [`TEXTURE_READBACK_MAX_BYTES`] wait with tickets, uncharged, in
    /// first-come, first-served order; later requests cannot overtake them.
    /// Oversized requests are admitted alone when no bytes are reserved.
    /// Backpressure means [`TEXTURE_READBACK_MAX_REQUESTS`] tickets are already
    /// outstanding (or the ticket counter overflowed). It accepts no ticket:
    /// retain the request and retry after taking results.
    /// Every accepted ticket yields exactly one result, including cancellation,
    /// allocation changes and device errors. Poll
    /// `Cx::try_take_texture_readbacks` on Event::Signal. No redraw is needed
    /// for a copy of an existing allocation.
    pub fn read_back(&self, cx: &mut Cx, request: ReadbackRequest) -> Result<ReadbackTicket, ReadbackError> {
        let id = self.texture_id();
        let producer = cx.passes.id_iter().find(|pass| {
            !cx.passes.0.is_free(pass.0) && cx.passes[*pass].color_textures.iter()
                .any(|attachment| attachment.texture.texture_id() == id)
        });
        let external = cfg!(not(target_arch = "wasm32")) && producer.is_none() && cx.textures[id].format.is_shared();
        let format = &cx.textures[id].format;
        if cfg!(target_arch = "wasm32") && !matches!(format, TextureFormat::RenderBGRAu8 { .. }) {
            return Err(ReadbackError::UnsupportedFormat);
        }
        let (size, bytes_per_texel) = match format {
            TextureFormat::RenderBGRAu8 { size, .. }
            | TextureFormat::RenderRf32 { size, .. }
            | TextureFormat::RenderRGf16 { size, .. }
            | TextureFormat::RenderRu32 { size, .. } => (Some(size), 4),
            TextureFormat::RenderRGBAf16 { size, .. } => (Some(size), 8),
            TextureFormat::RenderRGBAf32 { size, .. } => (Some(size), 16),
            TextureFormat::RenderRf16 { size, .. } => (Some(size), 2),
            TextureFormat::RenderRu8 { size, .. } => (Some(size), 1),
            _ if external => (None, 4),
            _ => return Err(ReadbackError::UnsupportedFormat),
        };
        let pending_pass = producer.filter(|pass| request.next_render || cx.passes[*pass].paint_dirty);
        if request.next_render && producer.is_none() && !external {
            return Err(ReadbackError::NotRendered);
        }
        let (width, height) = match size {
            Some(TextureSize::Fixed { width, height }) => (*width, *height),
            None | Some(TextureSize::Auto) => {
                if let Some(pass) = pending_pass {
                    let dpi = cx.passes[pass].dpi_factor.unwrap_or(1.0);
                    let rect = cx.get_pass_rect(pass, dpi).ok_or(ReadbackError::InvalidSize)?;
                    ((rect.size.x * dpi) as usize, (rect.size.y * dpi) as usize)
                } else {
                    let alloc = cx.textures[id].alloc.as_ref().ok_or(ReadbackError::NotRendered)?;
                    (alloc.width, alloc.height)
                }
            }
        };
        if width == 0 || height == 0 || width > i32::MAX as usize || height > i32::MAX as usize {
            return Err(ReadbackError::InvalidSize);
        }
        let row = width.checked_mul(bytes_per_texel).ok_or(ReadbackError::InvalidSize)?;
        // Covers row padding through 4 KiB on native staging textures. Drivers
        // with a larger mapped pitch fail explicitly before copying memory.
        let reserved_bytes = row.checked_add(4095).and_then(|row| (row & !4095).checked_mul(height))
            .ok_or(ReadbackError::InvalidSize)?;
        let texture = &cx.textures[id];
        let reallocate = !external && texture.alloc != texture.format.as_render_alloc(width, height);
        if pending_pass.is_none() && (reallocate || (texture.producer_serial == 0 && !external)) {
            return Err(ReadbackError::NotRendered);
        }
        let generation = texture.allocation_generation.saturating_add(u64::from(reallocate));
        let producer_serial = if pending_pass.is_some() { 0 } else { texture.producer_serial };
        let previous_serial = texture.producer_serial;
        let pass_generation = pending_pass.map(|pass| cx.passes.0.pool[pass.0].generation);
        let state = &mut cx.textures.1.readbacks;
        let oversized = reserved_bytes > TEXTURE_READBACK_MAX_BYTES;
        let fits = if oversized { state.reserved_bytes == 0 }
            else { reserved_bytes <= TEXTURE_READBACK_MAX_BYTES.saturating_sub(state.reserved_bytes) };
        let waiting = state.slots.iter().any(|slot| slot.pending && !slot.admitted) || !fits;
        if state.slots.len() >= TEXTURE_READBACK_MAX_REQUESTS {
            return Err(ReadbackError::Backpressure);
        }
        let ticket = ReadbackTicket(state.next_ticket.checked_add(1).ok_or(ReadbackError::Backpressure)?);
        if oversized {
            if waiting {
                crate::log!("texture readback {width}x{height}: {} MiB is over the {} MiB per-context bound; waiting with {} MiB reserved by other readbacks; later requests queue behind it", reserved_bytes as f64 / (1024.0 * 1024.0), TEXTURE_READBACK_MAX_BYTES / (1024 * 1024), state.reserved_bytes as f64 / (1024.0 * 1024.0));
            } else {
                crate::log!("texture readback {width}x{height}: {} MiB is over the {} MiB per-context bound; admitted alone", reserved_bytes as f64 / (1024.0 * 1024.0), TEXTURE_READBACK_MAX_BYTES / (1024 * 1024));
            }
        }
        state.next_ticket = ticket.0;
        if !waiting { state.reserved_bytes += reserved_bytes; }
        state.slots.push(ReadbackSlot {
            legacy: false,
            texture: self.clone(), pass: pending_pass, pending: true, cancelled: false,
            pass_generation, next_render: request.next_render, external, previous_serial,
            admitted: !waiting, reserved_bytes, receive: None,
            result: TextureReadback {
                ticket, allocation_generation: generation, producer_serial, width, height,
                data: Err(ReadbackError::NotRendered),
            },
        });
        cx.poll_texture_readbacks();
        Ok(ticket)
    }
}

#[derive(Default)]
pub struct CxTexturePool(pub(crate) IdPool<CxTexture>, pub(crate) TextureLifetime);

#[derive(Default)]
pub(crate) struct FrameSerials {
    pub(crate) submitted: AtomicU64,
    pub(crate) completed: AtomicU64,
}

impl FrameSerials {

    pub(crate) fn submit(&self) -> u64 {
        // Submission has one writer (the renderer/UI thread); only completion
        // callbacks write concurrently, to the separate completed atomic.
        let serial = self.submitted.load(Ordering::Relaxed).saturating_add(1);
        self.submitted.store(serial, Ordering::Release);
        serial
    }

    pub(crate) fn complete(&self, serial: u64) {
        self.completed.fetch_max(
            serial.min(self.submitted.load(Ordering::Acquire)),
            Ordering::Release,
        );
    }
}

#[derive(Default)]
pub(crate) struct TextureLifetime {
    pub(crate) serials: Arc<FrameSerials>,
    /// Serials of the latest passes the HAL completed with draws left out (`FramePartial`).
    pub(crate) partial: std::collections::VecDeque<u64>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) retired: Vec<RetiredTexture>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) post_upload_discard: Vec<TextureId>,
    pub(crate) readbacks: TextureReadbacks,
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct RetiredTexture {

    pub(crate) serial: u64,
    pub(crate) bytes: u64,
    pub(crate) os: CxOsTexture,
}

impl CxTexturePool {
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn id_at_index(&self, index: usize) -> Option<TextureId> {
        let slot = self.0.pool.get(index)?;
        (!self.0.is_free(index)).then_some(TextureId(index, slot.generation))
    }

    // Allocates a new texture in the pool, potentially reusing an existing texture slot.
    ///
    /// This method attempts to find a compatible texture slot for reuse. If found, it preserves
    /// the old os-specific resources for proper cleanup. If not, it allocates a new slot.
    ///
    /// # Arguments
    /// * `requested_format` - The format of the texture to be allocated.
    ///
    /// # Returns
    /// A `Texture` instance representing the allocated or reused texture.
    ///
    /// # Note
    /// When a texture slot is reused, the old platofrm-specific resources are stored in the `previous_platform_resource` field
    /// of the new `CxTexture`. This allows for proper resource management and cleanup in the corresponding platform.
    #[track_caller]
    pub fn alloc(&mut self, requested_format: TextureFormat) -> Texture {
        let is_video = requested_format.is_video();
        let cx_texture = CxTexture {
            format: requested_format,
            alloc: None,
            origin: crate::gpu_ledger::GpuOrigin::here(),
            ..Default::default()
        };

        let (new_id, _previous_item) = self.0.alloc_with_reuse_filter(
            |item| {
                // Check for compatibility, intentionally not using `is_compatible_with` to avoid passing the whole format and cloning vec contents
                is_video == item.item.format.is_video()
            },
            cx_texture,
        );

        #[cfg(target_arch = "wasm32")]
        if let Some(previous_item) = _previous_item {
            // We know this index is valid because it was just reused
            self.0.pool[new_id.id].item.previous_platform_resource = Some(previous_item.os);
        }

        Texture(Rc::new(new_id))
    }
}

impl std::ops::Index<TextureId> for CxTexturePool {
    type Output = CxTexture;
    fn index(&self, index: TextureId) -> &Self::Output {
        let d = &self.0.pool[index.0];
        if d.generation != index.1 {
            error!(
                "Texture id generation wrong {} {} {}",
                index.0, d.generation, index.1
            )
        }
        &d.item
    }
}

impl std::ops::IndexMut<TextureId> for CxTexturePool {
    fn index_mut(&mut self, index: TextureId) -> &mut Self::Output {
        let d = &mut self.0.pool[index.0];
        if d.generation != index.1 {
            error!(
                "Texture id generation wrong {} {} {}",
                index.0, d.generation, index.1
            )
        }
        &mut d.item
    }
}

#[derive(Clone, Debug)]
pub enum TextureSize {
    Auto,
    Fixed { width: usize, height: usize },
}

impl TextureSize {
    fn width_height(&self, w: usize, h: usize) -> (usize, usize) {
        match self {
            TextureSize::Auto => (w, h),
            TextureSize::Fixed { width, height } => (*width, *height),
        }
    }
}

/// Block-compressed formats of [`TextureFormat::VecMipCompressed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressedTextureFormat {
    /// BC7 UNORM (desktop Metal on Apple silicon, Vulkan, D3D).
    Bc7,
    /// BC5 UNORM: two channels (red, green), e.g. a normal map's X and Y.
    /// Sampled wherever BC7 is (both come with BC support), so it has no
    /// `GpuInfo` flag of its own.
    Bc5,
    /// ASTC 4x4 LDR UNORM (Apple GPUs, mobile).
    Astc4x4,
}

impl CompressedTextureFormat {
    fn pixel(self) -> TexturePixel {
        match self {
            CompressedTextureFormat::Bc7 => TexturePixel::Bc7,
            CompressedTextureFormat::Bc5 => TexturePixel::Bc5,
            CompressedTextureFormat::Astc4x4 => TexturePixel::Astc4x4,
        }
    }

    /// Bytes of one mip level of `width` x `height` texels.
    pub fn level_bytes(width: usize, height: usize) -> usize {
        width.max(1).div_ceil(4) * height.max(1).div_ceil(4) * 16
    }
}

/// Wrap mode stored on vec textures. Metal/Vulkan/D3D take address from the
/// shader sampler; OpenGL (and other per-texture wrap backends) read this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextureWrap {
    #[default]
    ClampToEdge,
    Repeat,
}

/// Sampled, linear, single-level 3D texture formats. Bytes are ordered R or RGBA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeFormat { R8Unorm, Rgba8Unorm }

impl VolumeFormat {
    pub(crate) fn bytes(self) -> usize {
        match self { Self::R8Unorm => 1, Self::Rgba8Unorm => 4 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VolumeCaps {
    pub max_dimension: u32,
    pub r8_unorm: bool,
    pub rgba8_unorm: bool,
}

impl VolumeCaps {
    pub fn supports(self, format: VolumeFormat) -> bool {
        match format { VolumeFormat::R8Unorm => self.r8_unorm, VolumeFormat::Rgba8Unorm => self.rgba8_unorm }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeDesc { pub extent: [u32; 3], pub format: VolumeFormat }

/// Origin and extent in texels, in x, y, z order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeRegion { pub origin: [u32; 3], pub extent: [u32; 3] }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeTextureError {
    CapabilitiesPending, UnsupportedFormat, InvalidExtent, InvalidLayout, WrongTextureKind, MissingCpuImage,
}

impl std::fmt::Display for VolumeTextureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{self:?}") }
}
impl std::error::Error for VolumeTextureError {}

/// The validated CPU backing of a volume. Construct it through `Texture::new_volume`.
#[derive(Clone)]
pub struct VolumeImage {
    pub(crate) desc: VolumeDesc,
    pub(crate) data: Option<Vec<u8>>,
    pub(crate) dirty: std::collections::VecDeque<VolumeRegion>,
}

impl VolumeImage {
    pub(crate) fn full(&self) -> VolumeRegion { VolumeRegion { origin: [0; 3], extent: self.desc.extent } }

    pub(crate) fn mark_full(&mut self) {
        self.dirty.clear();
        if self.data.is_some() { self.dirty.push_back(self.full()); }
    }

    fn write(&mut self, region: VolumeRegion, row_pitch: usize, slice_pitch: usize, src: &[u8]) -> Result<(), VolumeTextureError> {
        use VolumeTextureError::{InvalidExtent, InvalidLayout, MissingCpuImage};
        for axis in 0..3 {
            if region.origin[axis].checked_add(region.extent[axis]).is_none_or(|end| end > self.desc.extent[axis]) {
                return Err(InvalidExtent);
            }
        }
        if region.extent.contains(&0) { return Ok(()); }
        let [w, h, d] = region.extent.map(|n| n as usize);
        let bpp = self.desc.format.bytes();
        let row = w.checked_mul(bpp).ok_or(InvalidLayout)?;
        let plane = (h - 1).checked_mul(row_pitch).and_then(|n| n.checked_add(row)).ok_or(InvalidLayout)?;
        let required = (d - 1).checked_mul(slice_pitch).and_then(|n| n.checked_add(plane)).ok_or(InvalidLayout)?;
        if row_pitch < row || (d > 1 && slice_pitch < plane) || src.len() < required { return Err(InvalidLayout); }

        let full = self.full();
        if self.data.is_none() && region != full { return Err(MissingCpuImage); }
        let [width, height, _] = self.desc.extent.map(|n| n as usize);
        let [x, y, z] = region.origin.map(|n| n as usize);
        // Creation checked the complete image length. A discarded base is rebuilt only by a full write.
        let dst = self.data.get_or_insert_with(|| vec![0; row * h * d]);
        for dz in 0..d {
            for dy in 0..h {
                let target = (((z + dz) * height + y + dy) * width + x) * bpp;
                let source = dz * slice_pitch + dy * row_pitch;
                dst[target..target + row].copy_from_slice(&src[source..source + row]);
            }
        }
        if region == full { self.dirty.clear(); }
        if self.dirty.front() != Some(&full) { self.dirty.push_back(region); }
        Ok(())
    }
}

#[derive(Clone)]
pub enum TextureFormat {
    VecVolume(VolumeImage),
    Storage { format: crate::makepad_script::shader_ir_compute::StorageTextureFormat, width: usize, height: usize },
    Unknown,
    VecBGRAu8_32 {
        width: usize,
        height: usize,
        data: Option<Vec<u32>>,
        updated: TextureUpdated,
    },
    /// Cubemap faces are packed in this order: +X, -X, +Y, -Y, +Z, -Z.
    VecCubeBGRAu8_32 {
        width: usize,
        height: usize,
        data: Option<Vec<u32>>,
        updated: TextureUpdated,
    },
    /// The mip chain is shared, not copied, with its producer; a clone shares it.
    VecMipBGRAu8_32 {
        width: usize,
        height: usize,
        data: Option<HostBuf<u32>>,
        max_level: Option<usize>,
        wrap: TextureWrap,
        updated: TextureUpdated,
    },
    VecMipRGBAf32 {
        width: usize,
        height: usize,
        data: Option<Vec<f32>>,
        max_level: Option<usize>,
        updated: TextureUpdated,
    },
    /// A GPU block-compressed mip chain uploaded as is: levels concatenated,
    /// level 0 first, each level's 16-byte 4x4 blocks in raster order
    /// (`ceil(w/4) * ceil(h/4)` blocks). Only create one for a format the
    /// backend reports in `GpuInfo` (`texture_bc7`, `texture_astc4x4`).
    /// The mip chain is shared, not copied, with its producer; a clone shares it.
    VecMipCompressed {
        width: usize,
        height: usize,
        format: CompressedTextureFormat,
        data: Option<HostBuf<u8>>,
        max_level: Option<usize>,
        wrap: TextureWrap,
        updated: TextureUpdated,
    },
    /// A sampled 2D array (`texture_2d_array` in a shader; the layer is the
    /// coordinate's z, an integer). `layers` images of `width` x `height`,
    /// layer-major: each layer's mip chain as in [`TextureFormat::VecMipBGRAu8_32`]
    /// (levels 0..=max_level concatenated), then the next layer's.
    /// The mip chains are shared, not copied, with their producer; a clone shares them.
    VecArrayMipBGRAu8_32 {
        width: usize,
        height: usize,
        layers: usize,
        data: Option<HostBuf<u32>>,
        max_level: Option<usize>,
        wrap: TextureWrap,
        updated: TextureUpdated,
    },
    /// The block-compressed [`TextureFormat::VecArrayMipBGRAu8_32`]: each
    /// layer's mip chain as in [`TextureFormat::VecMipCompressed`], layer-major.
    /// The mip chains are shared, not copied, with their producer; a clone shares them.
    VecArrayMipCompressed {
        width: usize,
        height: usize,
        layers: usize,
        format: CompressedTextureFormat,
        data: Option<HostBuf<u8>>,
        max_level: Option<usize>,
        wrap: TextureWrap,
        updated: TextureUpdated,
    },
    VecRGBAf32 {
        width: usize,
        height: usize,
        data: Option<Vec<f32>>,
        updated: TextureUpdated,
    },
    VecRu8 {
        width: usize,
        height: usize,
        data: Option<Vec<u8>>,
        unpack_row_length: Option<usize>,
        updated: TextureUpdated,
    },
    VecRGu8 {
        width: usize,
        height: usize,
        data: Option<Vec<u8>>,
        unpack_row_length: Option<usize>,
        updated: TextureUpdated,
    },
    VecRf32 {
        width: usize,
        height: usize,
        data: Option<Vec<f32>>,
        updated: TextureUpdated,
    },
    DepthD32 {
        size: TextureSize,
        initial: bool,
    },
    /// Depth attachment retained for later comparison sampling. Ordinary UI
    /// depth stays attachment-only; use texture_depth().sample_compare in Splash.
    DepthD32Sampled {
        size: TextureSize,
        initial: bool,
    },
    RenderBGRAu8 {
        size: TextureSize,
        initial: bool,
    },
    RenderCubeBGRAu8 {
        size: TextureSize,
        initial: bool,
    },
    RenderRGBAf16 {
        size: TextureSize,
        initial: bool,
    },
    RenderRGBAf32 {
        size: TextureSize,
        initial: bool,
    },
    /// Single-channel float render target (R32F). Added for GPU baking
    /// passes that need real float precision (depth scratch maps) — sampled
    /// with `sample_nearest` (32-bit float filtering is not universal).
    /// Draw shaders rendering into it must declare `color_format: @Rf32`
    /// so their pipeline state matches the attachment format.
    RenderRf32 {
        size: TextureSize,
        initial: bool,
    },
    /// Two-channel half-float render target (RG16F): an octahedral normal or
    /// a screen-space velocity written as an extra MRT attachment of a scene
    /// pass. Written through a `vec2f` fragment output; no blending.
    RenderRGf16 {
        size: TextureSize,
        initial: bool,
    },
    /// Single-channel unsigned-integer render target (R32Uint): an item id
    /// buffer for outlines and picking. Written through a `u32` fragment
    /// output and read with `texel_fetch`-style nearest loads; integer
    /// targets never blend.
    RenderRu32 {
        size: TextureSize,
        initial: bool,
    },
    /// Single-channel half-float render target (R16F): a filterable data
    /// copy (an SDF brick render copy sampled with hardware bilinear).
    /// Draw shaders rendering into it declare `color_format: @Rf16`.
    RenderRf16 {
        size: TextureSize,
        initial: bool,
    },
    /// Single-channel 8-bit unorm render target (R8): small per-texel data
    /// (material slots as `slot / 255`). Draw shaders rendering into it
    /// declare `color_format: @Ru8`; read it with `texel_fetch` or
    /// `sample_nearest`.
    RenderRu8 {
        size: TextureSize,
        initial: bool,
    },

    SharedBGRAu8 {
        width: usize,
        height: usize,
        id: crate::shared_framebuf::PresentableImageId,
        initial: bool,
    },
    /// A two-plane 4:2:0 picture an encoder reads where it lies (`Cx::create_shared_nv12_texture`):
    /// a pass renders into one plane (`DrawPass::set_color_texture_face`: 0 luma at its size,
    /// 1 chroma U V at half). D3D11 alone.
    SharedNv12 {
        width: usize,
        height: usize,
        initial: bool,
    },
    /// A single YUV plane texture (Y, U, or V). Backend-managed — the render
    /// backend or platform layer creates/uploads the GPU texture directly.
    /// Used for both I420 (three R8 planes) and NV12 (R8 luma + RG8 chroma).
    VideoYuvPlane,
    /// An opaque external video texture whose contents are managed outside the
    /// normal texture upload path (e.g. Android SurfaceTexture/OES, or
    /// platform-native composited video output).
    VideoExternal,
    /// Linux GStreamer `GLMemory` RGBA texture (`TEXTURE_2D`) shared into
    /// Makepad's GL context via a sibling EGL share group. Not OES.
    VideoGlMemoryRgba,
    /// Android/Vulkan camera texture backed by an imported RGBA
    /// `AHardwareBuffer`.
    VideoRgbaHardwareBuffer,
}

impl std::fmt::Debug for TextureFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        match self {
            TextureFormat::VecVolume(v) => write!(f, "VecVolume({:?})", v.desc),
            TextureFormat::Unknown => write!(f, "TextureFormat::Unknown"),
            TextureFormat::Storage { format, width, height } => write!(f, "Storage({format:?}, {width}x{height})"),
            TextureFormat::VecBGRAu8_32 { width, height, .. } => write!(
                f,
                "TextureFormat::VecBGRAu8_32(width:{width},height:{height})"
            ),
            TextureFormat::VecCubeBGRAu8_32 { width, height, .. } => write!(
                f,
                "TextureFormat::VecCubeBGRAu8_32(width:{width},height:{height})"
            ),
            TextureFormat::VecMipBGRAu8_32 { width, height, .. } => write!(
                f,
                "TextureFormat::VecMipBGRAu8_32(width:{width},height:{height})"
            ),
            TextureFormat::VecMipRGBAf32 { width, height, .. } => write!(
                f,
                "TextureFormat::VecMipRGBAf32(width:{width},height:{height})"
            ),
            TextureFormat::VecArrayMipBGRAu8_32 { width, height, layers, .. } => write!(
                f,
                "TextureFormat::VecArrayMipBGRAu8_32(width:{width},height:{height},layers:{layers})"
            ),
            TextureFormat::VecArrayMipCompressed { width, height, layers, format, .. } => write!(
                f,
                "TextureFormat::VecArrayMipCompressed({format:?},width:{width},height:{height},layers:{layers})"
            ),
            TextureFormat::VecMipCompressed { width, height, format, .. } => write!(
                f,
                "TextureFormat::VecMipCompressed({format:?},width:{width},height:{height})"
            ),
            TextureFormat::VecRGBAf32 { width, height, .. } => write!(
                f,
                "TextureFormat::VecRGBAf32(width:{width},height:{height})"
            ),
            TextureFormat::VecRu8 { width, height, .. } => {
                write!(f, "TextureFormat::VecRu8(width:{width},height:{height})")
            }
            TextureFormat::VecRGu8 { width, height, .. } => {
                write!(f, "TextureFormat::VecRGu8(width:{width},height:{height})")
            }
            TextureFormat::VecRf32 { width, height, .. } => {
                write!(f, "TextureFormat::VecRf32(width:{width},height:{height})")
            }
            TextureFormat::DepthD32 { size, .. } => {
                write!(f, "TextureFormat::DepthD32(size:{:?})", size)
            }
            TextureFormat::DepthD32Sampled { size, .. } => {
                write!(f, "TextureFormat::DepthD32Sampled(size:{:?})", size)
            }
            TextureFormat::RenderBGRAu8 { size, .. } => {
                write!(f, "TextureFormat::RenderBGRAu8(size:{:?})", size)
            }
            TextureFormat::RenderCubeBGRAu8 { size, .. } => {
                write!(f, "TextureFormat::RenderCubeBGRAu8(size:{:?})", size)
            }
            TextureFormat::RenderRGBAf16 { size, .. } => {
                write!(f, "TextureFormat::RenderRGBAf16(size:{:?})", size)
            }
            TextureFormat::RenderRGBAf32 { size, .. } => {
                write!(f, "TextureFormat::RenderRGBAf32(size:{:?})", size)
            }
            TextureFormat::RenderRf32 { size, .. } => {
                write!(f, "TextureFormat::RenderRf32(size:{:?})", size)
            }
            TextureFormat::RenderRGf16 { size, .. } => {
                write!(f, "TextureFormat::RenderRGf16(size:{:?})", size)
            }
            TextureFormat::RenderRu32 { size, .. } => {
                write!(f, "TextureFormat::RenderRu32(size:{:?})", size)
            }
            TextureFormat::RenderRf16 { size, .. } => {
                write!(f, "TextureFormat::RenderRf16(size:{:?})", size)
            }
            TextureFormat::RenderRu8 { size, .. } => {
                write!(f, "TextureFormat::RenderRu8(size:{:?})", size)
            }
            TextureFormat::SharedBGRAu8 { width, height, .. } => write!(
                f,
                "TextureFormat::SharedBGRAu8(width:{width},height:{height})"
            ),
            TextureFormat::SharedNv12 { width, height, .. } => write!(f, "TextureFormat::SharedNv12(width:{width},height:{height})"),
            TextureFormat::VideoYuvPlane => write!(f, "TextureFormat::VideoYuvPlane"),
            TextureFormat::VideoExternal => write!(f, "TextureFormat::VideoExternal"),
            TextureFormat::VideoGlMemoryRgba => write!(f, "TextureFormat::VideoGlMemoryRgba"),
            TextureFormat::VideoRgbaHardwareBuffer => {
                write!(f, "TextureFormat::VideoRgbaHardwareBuffer")
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct TextureAnimation {
    pub width: usize,
    pub height: usize,
    pub num_frames: usize,
    pub frame_delays: Vec<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextureAlloc {
    pub category: TextureCategory,
    pub pixel: TexturePixel,
    pub width: usize,
    pub height: usize,
}

#[allow(unused)]
#[derive(Clone, Debug)]
pub enum TextureCategory {
    Vec,
    VecMip,
    VecCube,
    /// a sampled 2D array of this many layers
    VecArray(usize),
    VecVolume(u32),
    Render,
    RenderCube,
    DepthBuffer,
    DepthBufferSampled,
    Shared,
    Video,
}

impl PartialEq for TextureCategory {
    fn eq(&self, other: &TextureCategory) -> bool {
        match self {
            Self::DepthBufferSampled => matches!(other, Self::DepthBufferSampled),
            Self::Vec { .. } => {
                if let Self::Vec { .. } = other {
                    true
                } else {
                    false
                }
            }
            Self::VecMip { .. } => {
                if let Self::VecMip { .. } = other {
                    true
                } else {
                    false
                }
            }
            Self::VecVolume(d) => matches!(other, Self::VecVolume(other_depth) if other_depth == d),
            Self::VecArray(n) => matches!(other, Self::VecArray(m) if m == n),
            Self::VecCube { .. } => {
                if let Self::VecCube { .. } = other {
                    true
                } else {
                    false
                }
            }
            Self::Render { .. } => {
                if let Self::Render { .. } = other {
                    true
                } else {
                    false
                }
            }
            Self::RenderCube { .. } => {
                if let Self::RenderCube { .. } = other {
                    true
                } else {
                    false
                }
            }
            Self::Shared { .. } => {
                if let Self::Shared { .. } = other {
                    true
                } else {
                    false
                }
            }
            Self::DepthBuffer { .. } => {
                if let Self::DepthBuffer { .. } = other {
                    true
                } else {
                    false
                }
            }
            Self::Video { .. } => {
                if let Self::Video { .. } = other {
                    true
                } else {
                    false
                }
            }
        }
    }
}

/// What of a Vec texture's CPU image still has to reach the GPU.
///
/// `Partial` describes the change RELATIVE TO WHAT THE GPU ALREADY HOLDS: a
/// backend that updates its GPU storage in place may upload just that rect,
/// but one that (re)allocates the storage — first sight, a size change (the
/// slug glyph atlas grows by appending rows and marks only those dirty) —
/// has nothing to keep and must upload the whole image regardless of the
/// rect. Every backend honors that (GL `glTexImage2D`, D3D11's realloc path,
/// the HAL texture upload and WebGL allocation).
#[derive(Clone, Copy, Debug)]
pub enum TextureUpdated {
    Empty,
    Partial(RectUsize),
    Full,
}

impl TextureUpdated {
    pub fn is_empty(&self) -> bool {
        match self {
            TextureUpdated::Empty => true,
            _ => false,
        }
    }

    pub fn update(self, dirty_rect: Option<RectUsize>) -> Self {
        let new = match dirty_rect {
            Some(dirty_rect) => match self {
                TextureUpdated::Empty => TextureUpdated::Partial(dirty_rect),
                TextureUpdated::Partial(rect) => TextureUpdated::Partial(rect.union(dirty_rect)),
                TextureUpdated::Full => TextureUpdated::Full,
            },
            None => TextureUpdated::Full,
        };
        if let TextureUpdated::Partial(p) = new {
            if p.size == SizeUsize::new(0, 0) {
                return TextureUpdated::Empty;
            }
        }
        new
    }
}

#[allow(unused)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TexturePixel {
    RGBAu8,
    BGRAu8,
    RGBAf16,
    RGBAf32,
    Ru8,
    RGu8,
    Rf32,
    RGf16,
    Ru32,
    Rf16,
    D32,
    /// YUV plane pixel type. Individual planes are R8 (luma, I420 chroma) or
    /// RG8 (NV12 chroma); the actual GPU format is set at upload/wrap time.
    VideoYuvPlane,
    /// Opaque external video pixel type (e.g. Android OES, composited RGBA).
    VideoExternal,
    /// Linux GStreamer GLMemory RGBA (`TEXTURE_2D`).
    VideoGlMemoryRgba,
    /// Android/Vulkan imported RGBA hardware buffer.
    VideoRgbaHardwareBuffer,
    /// 4x4-texel, 16-byte blocks (BC7 / BC5 / ASTC 4x4 LDR, UNORM).
    Bc7,
    Bc5,
    Astc4x4,
    /// Two-plane 4:2:0 (a shared encoder picture).
    Nv12,
}

impl CxTexture {

    pub(crate) fn reset_allocation(&mut self) {
        self.allocation_generation = self.allocation_generation.saturating_add(1);
        self.producer_serial = 0;
        self.alloc = None;
        if self.format.is_vec() {
            if self.format.cpu_data_bytes() > 0 {
                self.set_updated(TextureUpdated::Full);
            }
        } else if self.format.is_render() || self.format.is_depth() {
            self.set_initial(true);
        }
    }

    #[allow(unused)]
    pub(crate) fn updated(&self) -> TextureUpdated {
        match self.format {
            TextureFormat::VecVolume(ref v) => if v.dirty.is_empty() { TextureUpdated::Empty } else { TextureUpdated::Full },
            TextureFormat::VecBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecCubeBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecMipBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecMipRGBAf32 { updated, .. } => updated,
            TextureFormat::VecMipCompressed { updated, .. } => updated,
            TextureFormat::VecArrayMipBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecArrayMipCompressed { updated, .. } => updated,
            TextureFormat::VecRGBAf32 { updated, .. } => updated,
            TextureFormat::VecRu8 { updated, .. } => updated,
            TextureFormat::VecRGu8 { updated, .. } => updated,
            TextureFormat::VecRf32 { updated, .. } => updated,
            _ => panic!(),
        }
    }

    #[allow(unused)]
    pub(crate) fn initial(&mut self) -> bool {
        match self.format {
            TextureFormat::DepthD32 { initial, .. } | TextureFormat::DepthD32Sampled { initial, .. } => initial,
            TextureFormat::RenderBGRAu8 { initial, .. } => initial,
            TextureFormat::RenderCubeBGRAu8 { initial, .. } => initial,
            TextureFormat::RenderRGBAf16 { initial, .. } => initial,
            TextureFormat::RenderRGBAf32 { initial, .. } => initial,
            TextureFormat::RenderRf32 { initial, .. } => initial,
            TextureFormat::RenderRGf16 { initial, .. } => initial,
            TextureFormat::RenderRu32 { initial, .. } => initial,
            TextureFormat::RenderRf16 { initial, .. } => initial,
            TextureFormat::RenderRu8 { initial, .. } => initial,
            TextureFormat::SharedBGRAu8 { initial, .. } => initial,
            TextureFormat::SharedNv12 { initial, .. } => initial,
            _ => panic!(),
        }
    }

    #[allow(unused)]
    pub(crate) fn set_updated(&mut self, updated: TextureUpdated) {
        if let TextureFormat::VecVolume(v) = &mut self.format {
            if updated.is_empty() { v.dirty.clear(); } else { v.mark_full(); }
            return;
        }
        *match &mut self.format {
            TextureFormat::VecBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecCubeBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecMipBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecMipRGBAf32 { updated, .. } => updated,
            TextureFormat::VecMipCompressed { updated, .. } => updated,
            TextureFormat::VecArrayMipBGRAu8_32 { updated, .. } => updated,
            TextureFormat::VecArrayMipCompressed { updated, .. } => updated,
            TextureFormat::VecRGBAf32 { updated, .. } => updated,
            TextureFormat::VecRu8 { updated, .. } => updated,
            TextureFormat::VecRGu8 { updated, .. } => updated,
            TextureFormat::VecRf32 { updated, .. } => updated,
            _ => panic!(),
        } = updated;
    }

    pub fn set_initial(&mut self, initial: bool) {
        *match &mut self.format {
            TextureFormat::DepthD32 { initial, .. } | TextureFormat::DepthD32Sampled { initial, .. } => initial,
            TextureFormat::RenderBGRAu8 { initial, .. } => initial,
            TextureFormat::RenderCubeBGRAu8 { initial, .. } => initial,
            TextureFormat::RenderRGBAf16 { initial, .. } => initial,
            TextureFormat::RenderRGBAf32 { initial, .. } => initial,
            TextureFormat::RenderRf32 { initial, .. } => initial,
            TextureFormat::RenderRGf16 { initial, .. } => initial,
            TextureFormat::RenderRu32 { initial, .. } => initial,
            TextureFormat::RenderRf16 { initial, .. } => initial,
            TextureFormat::RenderRu8 { initial, .. } => initial,
            TextureFormat::SharedBGRAu8 { initial, .. } => initial,
            TextureFormat::SharedNv12 { initial, .. } => initial,
            _ => panic!(),
        } = initial;
    }

    #[allow(unused)]
    pub(crate) fn take_updated(&mut self) -> TextureUpdated {
        let updated = self.updated();
        if !updated.is_empty() {
            self.texel_generation += 1;
        }
        self.set_updated(TextureUpdated::Empty);
        updated
    }
    #[allow(unused)]
    pub(crate) fn take_initial(&mut self) -> bool {
        let initial = self.initial();
        self.set_initial(false);
        initial
    }

    #[allow(unused)]
    pub(crate) fn alloc_vec(&mut self) -> bool {
        if let Some(alloc) = self.format.as_vec_alloc() {
            if self.alloc.is_none() || self.alloc.as_ref().unwrap() != &alloc {
                self.alloc = Some(alloc);
                return true;
            }
        }
        false
    }

    #[allow(unused)]
    pub(crate) fn alloc_shared(&mut self) -> bool {
        if let Some(alloc) = self.format.as_shared_alloc() {
            if self.alloc.is_none() || self.alloc.as_ref().unwrap() != &alloc {
                self.alloc = Some(alloc);
                return true;
            }
        }
        false
    }

    #[allow(unused)]
    pub(crate) fn alloc_render(&mut self, width: usize, height: usize) -> bool {
        if let Some(alloc) = self.format.as_render_alloc(width, height) {
            if self.alloc.is_none() || self.alloc.as_ref().unwrap() != &alloc {
                self.allocation_generation = self.allocation_generation.saturating_add(1);
                self.producer_serial = 0;
                self.alloc = Some(alloc);
                return true;
            }
        }
        false
    }

    #[allow(unused)]
    pub(crate) fn alloc_depth(&mut self, width: usize, height: usize) -> bool {
        if let Some(alloc) = self.format.as_depth_alloc(width, height) {
            if self.alloc.is_none() || self.alloc.as_ref().unwrap() != &alloc {
                self.alloc = Some(alloc);
                return true;
            }
        }
        false
    }

    #[allow(unused)]
    pub(crate) fn alloc_video(&mut self) -> bool {
        if let Some(alloc) = self.format.as_video_alloc() {
            // Video textures are sized/filled by the present path (DMA-Buf / MediaCodec).
            // Once the pixel type matches, do not treat width/height updates as a re-alloc —
            // that would re-init the GL texture every frame and detach EGLImages (NVIDIA
            // black screen / corner garbage).
            if let Some(existing) = self.alloc.as_ref() {
                if existing.pixel == alloc.pixel
                    && matches!(
                        existing.pixel,
                        TexturePixel::VideoExternal
                            | TexturePixel::VideoYuvPlane
                            | TexturePixel::VideoGlMemoryRgba
                            | TexturePixel::VideoRgbaHardwareBuffer
                    )
                {
                    return false;
                }
            }
            if self.alloc.is_none() || self.alloc.as_ref().unwrap() != &alloc {
                self.alloc = Some(alloc);
                return true;
            }
        }
        false
    }
}

impl TextureFormat {
    /// CPU pixel bytes this format currently holds (Vec capacity or shared chain length).
    pub(crate) fn cpu_data_bytes(&self) -> usize {
        match self {
            Self::VecVolume(v) => v.data.as_ref().map_or(0, Vec::capacity),
            TextureFormat::VecBGRAu8_32 { data, .. }
            | TextureFormat::VecCubeBGRAu8_32 { data, .. } => data
                .as_ref()
                .map_or(0, |data| data.capacity().saturating_mul(4)),
            TextureFormat::VecMipRGBAf32 { data, .. }
            | TextureFormat::VecRGBAf32 { data, .. }
            | TextureFormat::VecRf32 { data, .. } => data
                .as_ref()
                .map_or(0, |data| data.capacity().saturating_mul(4)),
            TextureFormat::VecRu8 { data, .. } | TextureFormat::VecRGu8 { data, .. } => {
                data.as_ref().map_or(0, |data| data.capacity())
            }
            TextureFormat::VecMipCompressed { data, .. } | TextureFormat::VecArrayMipCompressed { data, .. } => data.as_ref().map_or(0, |data| data.len() * std::mem::size_of::<u8>()),
            TextureFormat::VecMipBGRAu8_32 { data, .. } | TextureFormat::VecArrayMipBGRAu8_32 { data, .. } => data.as_ref().map_or(0, |data| data.len() * std::mem::size_of::<u32>()),
            _ => 0,
        }
    }

    /// Release any CPU pixel storage held by a `Vec*` variant, keeping format and dimensions intact.
    pub(crate) fn discard_cpu_data(&mut self) {
        match self {
            Self::VecVolume(v) => v.data = None,
            TextureFormat::VecBGRAu8_32 { data, .. }
            | TextureFormat::VecCubeBGRAu8_32 { data, .. } => *data = None,
            TextureFormat::VecMipBGRAu8_32 { data, .. }
            | TextureFormat::VecArrayMipBGRAu8_32 { data, .. } => *data = None,
            TextureFormat::VecMipRGBAf32 { data, .. }
            | TextureFormat::VecRGBAf32 { data, .. }
            | TextureFormat::VecRf32 { data, .. } => *data = None,
            TextureFormat::VecMipCompressed { data, .. }
            | TextureFormat::VecArrayMipCompressed { data, .. } => *data = None,
            TextureFormat::VecRu8 { data, .. }
            | TextureFormat::VecRGu8 { data, .. } => *data = None,
            _ => {}
        }
    }

    pub fn is_shared(&self) -> bool {
        match self {
            Self::SharedBGRAu8 { .. } | Self::SharedNv12 { .. } => true,
            _ => false,
        }
    }
    pub fn is_vec(&self) -> bool {
        match self {
            Self::VecVolume(_) => true,
            Self::VecBGRAu8_32 { .. } => true,
            Self::VecCubeBGRAu8_32 { .. } => true,
            Self::VecMipBGRAu8_32 { .. } => true,
            Self::VecMipRGBAf32 { .. } => true,
            Self::VecMipCompressed { .. } => true,
            Self::VecArrayMipBGRAu8_32 { .. } | Self::VecArrayMipCompressed { .. } => true,
            Self::VecRGBAf32 { .. } => true,
            Self::VecRu8 { .. } => true,
            Self::VecRGu8 { .. } => true,
            Self::VecRf32 { .. } => true,
            _ => false,
        }
    }

    pub fn is_render(&self) -> bool {
        match self {
            Self::Storage { .. } => true,
            Self::RenderBGRAu8 { .. } => true,
            Self::RenderCubeBGRAu8 { .. } => true,
            Self::RenderRGBAf16 { .. } => true,
            Self::RenderRGBAf32 { .. } => true,
            Self::RenderRf32 { .. } => true,
            Self::RenderRGf16 { .. } => true,
            Self::RenderRu32 { .. } => true,
            Self::RenderRf16 { .. } => true,
            Self::RenderRu8 { .. } => true,
            _ => false,
        }
    }

    pub fn is_depth(&self) -> bool {
        match self {
            Self::DepthD32 { .. } | Self::DepthD32Sampled { .. } => true,
            _ => false,
        }
    }

    pub fn is_sampled_depth(&self) -> bool {
        matches!(self, Self::DepthD32Sampled { .. })
    }

    pub fn is_video(&self) -> bool {
        matches!(
            self,
            Self::VideoYuvPlane
                | Self::VideoExternal
                | Self::VideoGlMemoryRgba
                | Self::VideoRgbaHardwareBuffer
        )
    }

    pub fn is_video_external(&self) -> bool {
        matches!(self, Self::VideoExternal)
    }

    pub fn is_video_rgba_hardware_buffer(&self) -> bool {
        matches!(self, Self::VideoRgbaHardwareBuffer)
    }

    /// Per-texture wrap. Defaults to clamp; world/albedo mip textures set Repeat
    /// so OpenGL matches the shader's `sample_*_repeat` sampler.
    pub fn wrap(&self) -> TextureWrap {
        match self {
            Self::VecMipBGRAu8_32 { wrap, .. } | Self::VecMipCompressed { wrap, .. }
            | Self::VecArrayMipBGRAu8_32 { wrap, .. } | Self::VecArrayMipCompressed { wrap, .. } => *wrap,
            _ => TextureWrap::ClampToEdge,
        }
    }

    pub fn vec_width_height(&self) -> Option<(usize, usize)> {
        match self {
            Self::VecVolume(v) => Some((v.desc.extent[0] as usize, v.desc.extent[1] as usize)),
            Self::VecBGRAu8_32 { width, height, .. } => Some((*width, *height)),
            Self::VecCubeBGRAu8_32 { width, height, .. } => Some((*width, *height)),
            Self::VecMipBGRAu8_32 { width, height, .. } => Some((*width, *height)),
            Self::VecMipRGBAf32 { width, height, .. } => Some((*width, *height)),
            Self::VecMipCompressed { width, height, .. } => Some((*width, *height)),
            Self::VecArrayMipBGRAu8_32 { width, height, .. } | Self::VecArrayMipCompressed { width, height, .. } => Some((*width, *height)),
            Self::VecRGBAf32 { width, height, .. } => Some((*width, *height)),
            Self::VecRu8 { width, height, .. } => Some((*width, *height)),
            Self::VecRGu8 { width, height, .. } => Some((*width, *height)),
            Self::VecRf32 { width, height, .. } => Some((*width, *height)),
            _ => None,
        }
    }

    /// Fixed dimensions of a render-target texture, when declared. Auto
    /// targets take their pass's size at draw time and report None here —
    /// a consumer that needs dims for layout (e.g. Image) can only size a
    /// Fixed target.
    pub fn render_fixed_width_height(&self) -> Option<(usize, usize)> {
        match self {
            Self::RenderBGRAu8 {
                size: TextureSize::Fixed { width, height },
                ..
            } => Some((*width, *height)),
            _ => None,
        }
    }

    #[allow(unused)]
    pub(crate) fn as_vec_alloc(&self) -> Option<TextureAlloc> {
        match self {
            Self::VecVolume(v) => Some(TextureAlloc {
                width: v.desc.extent[0] as usize, height: v.desc.extent[1] as usize,
                category: TextureCategory::VecVolume(v.desc.extent[2]),
                pixel: match v.desc.format { VolumeFormat::R8Unorm => TexturePixel::Ru8, VolumeFormat::Rgba8Unorm => TexturePixel::RGBAu8 },
            }),
            Self::VecBGRAu8_32 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::BGRAu8,
                category: TextureCategory::Vec,
            }),
            Self::VecCubeBGRAu8_32 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::BGRAu8,
                category: TextureCategory::VecCube,
            }),
            Self::VecMipBGRAu8_32 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::BGRAu8,
                category: TextureCategory::VecMip,
            }),
            Self::VecMipRGBAf32 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::RGBAf32,
                category: TextureCategory::VecMip,
            }),
            Self::VecRGBAf32 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::RGBAf32,
                category: TextureCategory::Vec,
            }),
            Self::VecMipCompressed { width, height, format, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: format.pixel(),
                category: TextureCategory::VecMip,
            }),
            Self::VecArrayMipBGRAu8_32 { width, height, layers, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::BGRAu8,
                category: TextureCategory::VecArray(*layers),
            }),
            Self::VecArrayMipCompressed { width, height, layers, format, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: format.pixel(),
                category: TextureCategory::VecArray(*layers),
            }),
            Self::VecRu8 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::Ru8,
                category: TextureCategory::Vec,
            }),
            Self::VecRGu8 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::RGu8,
                category: TextureCategory::Vec,
            }),
            Self::VecRf32 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::Rf32,
                category: TextureCategory::Vec,
            }),
            _ => None,
        }
    }
    #[allow(unused)]
    pub(crate) fn as_render_alloc(&self, width: usize, height: usize) -> Option<TextureAlloc> {
        match self {
            Self::Storage { format, width, height } => {
                use crate::makepad_script::shader_ir_compute::StorageTextureFormat as F;
                let pixel = match format {
                    F::R16f => TexturePixel::Rf16,
                    F::R8unorm => TexturePixel::Ru8,
                    F::R32f => TexturePixel::Rf32,
                    F::R32uint => TexturePixel::Ru32,
                    F::Rgba8unorm => TexturePixel::RGBAu8,
                    F::Bgra8unorm => TexturePixel::BGRAu8,
                    F::Rgba16f => TexturePixel::RGBAf16,
                    F::Rgba32f => TexturePixel::RGBAf32,
                    F::Rgba32uint | F::Rgba32sint | F::R32sint | F::Rg32f => return None,
                };
                Some(TextureAlloc { width: *width, height: *height, pixel, category: TextureCategory::Render })
            }
            Self::RenderBGRAu8 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::BGRAu8,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderCubeBGRAu8 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::BGRAu8,
                    category: TextureCategory::RenderCube,
                })
            }
            Self::RenderRGBAf16 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::RGBAf16,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRGBAf32 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::RGBAf32,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRf32 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::Rf32,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRGf16 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::RGf16,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRu32 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::Ru32,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRf16 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::Rf16,
                    category: TextureCategory::Render,
                })
            }
            Self::RenderRu8 { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::Ru8,
                    category: TextureCategory::Render,
                })
            }
            _ => None,
        }
    }

    #[allow(unused)]
    pub(crate) fn as_depth_alloc(&self, width: usize, height: usize) -> Option<TextureAlloc> {
        match self {
            Self::DepthD32 { size, .. } | Self::DepthD32Sampled { size, .. } => {
                let (width, height) = size.width_height(width, height);
                Some(TextureAlloc {
                    width,
                    height,
                    pixel: TexturePixel::D32,
                    category: if self.is_sampled_depth() { TextureCategory::DepthBufferSampled } else { TextureCategory::DepthBuffer },
                })
            }
            _ => None,
        }
    }

    #[allow(unused)]
    pub(crate) fn as_video_alloc(&self) -> Option<TextureAlloc> {
        match self {
            Self::VideoYuvPlane => Some(TextureAlloc {
                width: 0,
                height: 0,
                pixel: TexturePixel::VideoYuvPlane,
                category: TextureCategory::Video,
            }),
            Self::VideoExternal => Some(TextureAlloc {
                width: 0,
                height: 0,
                pixel: TexturePixel::VideoExternal,
                category: TextureCategory::Video,
            }),
            Self::VideoGlMemoryRgba => Some(TextureAlloc {
                width: 0,
                height: 0,
                pixel: TexturePixel::VideoGlMemoryRgba,
                category: TextureCategory::Video,
            }),
            Self::VideoRgbaHardwareBuffer => Some(TextureAlloc {
                width: 0,
                height: 0,
                pixel: TexturePixel::VideoRgbaHardwareBuffer,
                category: TextureCategory::Video,
            }),
            _ => None,
        }
    }

    #[allow(unused)]
    pub(crate) fn as_shared_alloc(&self) -> Option<TextureAlloc> {
        match self {
            Self::SharedBGRAu8 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::BGRAu8,
                category: TextureCategory::Shared,
            }),
            Self::SharedNv12 { width, height, .. } => Some(TextureAlloc {
                width: *width,
                height: *height,
                pixel: TexturePixel::Nv12,
                category: TextureCategory::Shared,
            }),
            _ => None,
        }
    }

    #[allow(unused)]
    fn is_compatible_with(&self, other: &Self) -> bool {
        !(self.is_video() ^ other.is_video())
    }
}

impl Default for TextureFormat {
    fn default() -> Self {
        TextureFormat::Unknown
    }
}

impl ScriptHook for Texture {}
impl ScriptApply for Texture {}
impl ScriptNew for Texture {
    fn script_new(vm: &mut ScriptVm) -> Self {
        Self::new(vm.cx_mut())
    }
}

impl Texture {
    pub fn new(cx: &mut Cx) -> Self {
        cx.null_texture()
    }

    /// Retire GPU storage without invalidating this handle. See [`Texture`].
    /// This does not submit recorded passes or request a redraw. Reclamation is
    /// nonblocking and is collected by `Cx::frame_completion_serial` polling.
    pub fn release(&self, cx: &mut Cx) {
        cx.release_texture_allocation(self.texture_id());
    }

    /// Names this texture in the GPU ledger (`gpu top` in the inspect protocol) and as the
    /// Metal object's label, e.g. `"vj/feedback"`. Without one the owner is the enclosing
    /// [`crate::gpu_ledger::gpu_owner`] scope, else the creating file.
    pub fn label(self, cx: &mut Cx, label: &'static str) -> Self {
        cx.textures[self.texture_id()].origin.set_label(label);
        self
    }

    /// Bytes in the current backend allocation, or `None` when unallocated or
    /// externally managed/unsupported. Pending retirements are charged only to
    /// `Cx::texture_pool_bytes`, not to this handle's new allocation.
    #[cfg(target_arch = "wasm32")]
    pub fn allocated_bytes(&self, cx: &Cx) -> Option<u64> {
        cx.texture_allocation_bytes(self.texture_id())
    }

    #[track_caller]
    pub fn new_with_format(cx: &mut Cx, format: TextureFormat) -> Self {
        let texture = cx.textures.alloc(format);
        texture
    }

    /// Create a sampled volume from initialized, tightly packed texels in x-fastest order.
    /// A Splash `shader.texture_3d(float)` reads level zero with `.load(vec3i)`.
    /// Its `.size()` returns the width, height and depth as a `vec3f`.
    /// R8Unorm stores a normalized red channel. Recover a byte index with `round(sample.r * 255.0)`.
    #[track_caller]
    pub fn new_volume(cx: &mut Cx, desc: VolumeDesc, texels: Vec<u8>) -> Result<Self, VolumeTextureError> {
        let caps = cx.gpu_info().volume.ok_or(VolumeTextureError::CapabilitiesPending)?;
        if !caps.supports(desc.format) { return Err(VolumeTextureError::UnsupportedFormat); }
        if desc.extent.contains(&0) || desc.extent.iter().any(|&n| n > caps.max_dimension) || desc.extent[2] > u32::from(u16::MAX) {
            return Err(VolumeTextureError::InvalidExtent);
        }
        let length = desc.extent.into_iter().try_fold(desc.format.bytes(), |n, side| n.checked_mul(side as usize));
        if length != Some(texels.len()) { return Err(VolumeTextureError::InvalidLayout); }
        let mut v = VolumeImage { desc, data: Some(texels), dirty: Default::default() };
        v.mark_full();
        Ok(Self::new_with_format(cx, TextureFormat::VecVolume(v)))
    }

    /// Update a box in place. Both pitches are in bytes. Padding after the final row is optional.
    pub fn update_volume(&self, cx: &mut Cx, region: VolumeRegion, row_pitch: usize, slice_pitch: usize, texels: &[u8]) -> Result<(), VolumeTextureError> {
        let TextureFormat::VecVolume(v) = &mut cx.textures[self.texture_id()].format else { return Err(VolumeTextureError::WrongTextureKind) };
        v.write(region, row_pitch, slice_pitch, texels)
    }

    /// A tight NV12 frame, `width` x `height` (the Y plane, then the
    /// interleaved UV rows), as one byte texture `width` x
    /// [`Texture::nv12_rows`]`(height)`: what `DrawNv12` draws as RGB.
    /// `data` is the frame's bytes (`take_vec_u8` / `put_back_vec_u8`
    /// replace them in place).
    #[track_caller]
    pub fn new_nv12(cx: &mut Cx, width: u32, height: u32, data: Vec<u8>) -> Self {
        Self::new_with_format(cx, TextureFormat::VecRu8 {
            width: width as usize,
            height: Self::nv12_rows(height) as usize,
            data: Some(data),
            unpack_row_length: None,
            updated: TextureUpdated::Full,
        })
    }

    /// The rows of an NV12 frame `height` tall: the Y plane's and the
    /// chroma plane's.
    pub fn nv12_rows(height: u32) -> u32 {
        height * 3 / 2
    }

    pub fn set_animation(&self, cx: &mut Cx, animation: Option<TextureAnimation>) {
        cx.textures[self.texture_id()].animation = animation;
    }

    /// [`Self::set_transient`]`(true)` as a builder step.
    pub fn transient(self, cx: &mut Cx) -> Self {
        self.set_transient(cx, true);
        self
    }

    /// Mark a render target as transient: every pass that renders into it rebuilds its
    /// contents, so while nothing binds or attaches it for a few seconds the platform gives its
    /// GPU storage back (the handle stays valid; the next render allocates it again). Not for
    /// textures that carry state between frames (feedback, accumulation, caches).
    pub fn set_transient(&self, cx: &mut Cx, transient: bool) {
        cx.textures[self.texture_id()].transient = transient;
    }

    /// Whether the platform may give this render target's storage back while idle (see
    /// [`Texture::set_transient`]).
    pub fn is_transient(&self, cx: &Cx) -> bool {
        cx.textures[self.texture_id()].transient
    }

    /// [`Self::set_discard_cpu_after_upload`]`(true)` as a builder step.
    pub fn discard_cpu_after_upload(self, cx: &mut Cx) -> Self {
        self.set_discard_cpu_after_upload(cx, true);
        self
    }

    /// Release a `Vec*` texture's CPU pixel buffer (`data = None`) once its upload batch has been
    /// submitted to the GPU backend, keeping the GPU allocation and dimensions intact. Do not
    /// combine with `take_vec_*` or partial rect updates unless a new full `Vec` is supplied; on
    /// `Event::GpuReset` (device loss), re-populate or recreate the texture because `Cx` no
    /// longer retains the CPU copy.
    pub fn set_discard_cpu_after_upload(&self, cx: &mut Cx, discard: bool) {
        cx.textures[self.texture_id()].discard_cpu_after_upload = discard;
    }

    /// Whether the platform releases this `Vec*` texture's CPU pixel buffer after upload (see
    /// [`Texture::set_discard_cpu_after_upload`]).
    pub fn discards_cpu_after_upload(&self, cx: &Cx) -> bool {
        cx.textures[self.texture_id()].discard_cpu_after_upload
    }

    /// Stage this `Vec*` texture's uploads: what it waits to upload (all of it once allocated, a
    /// dirty rect after) goes up in row bands within the frame's staged-upload budget
    /// ([`STAGED_UPLOAD_BYTES`]), on each frame whether it is drawn or not, so a large image
    /// lands over a few frames instead of costing one. While [`Self::upload_pending`], a draw
    /// samples a part-uploaded image: show it once that is false.
    pub fn set_staged_upload(&self, cx: &mut Cx, staged: bool) {
        let id = self.texture_id();
        cx.textures[id].staged_upload = staged;
        if staged && !cx.staged_textures.contains(&id) {
            cx.staged_textures.push(id);
        }
    }

    /// Whether some of this texture's data has not gone to the GPU yet.
    pub fn upload_pending(&self, cx: &Cx) -> bool {
        !cx.textures[self.texture_id()].updated().is_empty()
    }

    /// Content revision of an uploaded CPU-backed image. A pending write (including
    /// a partially uploaded volume) has no stable revision to reuse in a sampled result.
    pub fn uploaded_texel_generation(&self, cx: &Cx) -> Option<u64> {
        let texture = &cx.textures[self.texture_id()];
        (texture.format.is_vec() && texture.updated().is_empty()).then_some(texture.texel_generation)
    }

    /// Records that this texture holds a shrunk copy of an image (or of each frame of an
    /// animation) that's `natural_size` pixels big, so it can still be laid out at that size.
    pub fn set_natural_size(&self, cx: &mut Cx, natural_size: Option<(usize, usize)>) {
        cx.textures[self.texture_id()].natural_size = natural_size;
    }

    /// The size of the image this texture holds a shrunk copy of, if it was shrunk.
    pub fn natural_size(&self, cx: &Cx) -> Option<(usize, usize)> {
        cx.textures[self.texture_id()].natural_size
    }

    /// Mark a render target as an application-held cache (see
    /// `CxTexture::retained_render_target`).
    pub fn set_retained_render_target(&self, cx: &mut Cx, retained: bool) {
        cx.textures[self.texture_id()].retained_render_target = retained;
    }

    /// Give a 2D render target a mip chain, rebuilt from what each pass
    /// rendered into level 0 (see `CxTexture::render_mips`): a picture
    /// sampled minified with gradients or a level. Off by default: plain
    /// `sample` of an unminified target reads level 0 either way.
    pub fn set_render_mips(&self, cx: &mut Cx, mips: bool) {
        cx.textures[self.texture_id()].render_mips = mips;
    }

    /// Mark an append-only data texture that grows by rows (see
    /// `CxTexture::append_rows`). Off by default.
    pub fn set_append_rows(&self, cx: &mut Cx, append_rows: bool) {
        cx.textures[self.texture_id()].append_rows = append_rows;
    }

    /// Says that texels a draw already samples only change when `epoch` does,
    /// like in a glyph atlas that only reuses its slots after a reset.
    pub fn set_content_epoch(&self, cx: &mut Cx, epoch: u64) {
        cx.textures[self.texture_id()].content_epoch = Some(epoch);
    }

    pub fn animation<'a>(&self, cx: &'a mut Cx) -> &'a Option<TextureAnimation> {
        &cx.textures[self.texture_id()].animation
    }

    pub fn get_format<'a>(&self, cx: &'a mut Cx) -> &'a mut TextureFormat {
        &mut cx.textures[self.texture_id()].format
    }

    /// The texels the backend allocated for this texture (a render target
    /// after its first pass), `None` before any allocation: a cache that
    /// sizes its UVs by a declared size can check the two agree.
    pub fn allocated_size(&self, cx: &Cx) -> Option<(usize, usize)> {
        cx.textures[self.texture_id()].alloc.as_ref().map(|a| (a.width, a.height))
    }

    pub fn take_vec_u32(&self, cx: &mut Cx) -> Vec<u32> {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let data = match &mut cx_texture.format {
            TextureFormat::VecBGRAu8_32 { data, .. } => data,
            _ => panic!("incorrect texture format for u32 image data"),
        };
        data.take().expect("image data already taken")
    }

    pub fn swap_vec_u32(&self, cx: &mut Cx, vec: &mut Vec<u32>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecBGRAu8_32 { data, updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for u32 image data"),
        };
        if data.is_none() {
            *data = Some(vec![]);
        }
        if let Some(data) = data {
            std::mem::swap(data, vec)
        }
        *updated = updated.update(None);
    }

    /// Replace the pixel data and dimensions of a BGRA u32 texture.
    /// Unlike `put_back_vec_u32`, this also updates width and height,
    /// making it safe for image sources that change resolution (e.g.
    /// animated images with varying frame sizes, or lazily-loaded images
    /// replacing a placeholder).
    pub fn set_data_u32(
        &self,
        cx: &mut Cx,
        new_width: usize,
        new_height: usize,
        new_data: Vec<u32>,
    ) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (width, height, data, updated) = match &mut cx_texture.format {
            TextureFormat::VecBGRAu8_32 {
                width,
                height,
                data,
                updated,
            } => (width, height, data, updated),
            _ => panic!("incorrect texture format for u32 image data"),
        };
        *width = new_width;
        *height = new_height;
        *data = Some(new_data);
        *updated = updated.update(None);
    }

    pub fn put_back_vec_u32(&self, cx: &mut Cx, new_data: Vec<u32>, dirty_rect: Option<RectUsize>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecBGRAu8_32 { data, updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for u32 image data"),
        };
        //assert!(data.is_none(), "image data not taken or already put back");
        *data = Some(new_data);
        *updated = updated.update(dirty_rect);
    }

    pub fn take_vec_u8(&self, cx: &mut Cx) -> Vec<u8> {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let data = match &mut cx_texture.format {
            TextureFormat::VecRu8 { data, .. } => data,
            TextureFormat::VecRGu8 { data, .. } => data,
            _ => panic!("incorrect texture format for u32 image data"),
        };
        data.take().expect("image data already taken")
    }

    pub fn put_back_vec_u8(&self, cx: &mut Cx, new_data: Vec<u8>, dirty_rect: Option<RectUsize>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecRu8 { data, updated, .. } => (data, updated),
            TextureFormat::VecRGu8 { data, updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for u8 image data"),
        };
        assert!(data.is_none(), "image data not taken or already put back");
        *data = Some(new_data);
        *updated = updated.update(dirty_rect);
    }

    pub fn take_vec_f32(&self, cx: &mut Cx) -> Vec<f32> {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let data = match &mut cx_texture.format {
            TextureFormat::VecRf32 { data, .. } => data,
            TextureFormat::VecMipRGBAf32 { data, .. } => data,
            TextureFormat::VecRGBAf32 { data, .. } => data,
            _ => panic!("Not the correct texture desc for f32 image data"),
        };
        data.take().expect("image data already taken")
    }

    pub fn put_back_vec_f32(&self, cx: &mut Cx, new_data: Vec<f32>, dirty_rect: Option<RectUsize>) {
        let cx_texture = &mut cx.textures[self.texture_id()];
        let (data, updated) = match &mut cx_texture.format {
            TextureFormat::VecRf32 { data, updated, .. } => (data, updated),
            TextureFormat::VecMipRGBAf32 { data, updated, .. } => (data, updated),
            TextureFormat::VecRGBAf32 { data, updated, .. } => (data, updated),
            _ => panic!("incorrect texture format for f32 image data"),
        };
        assert!(data.is_none(), "image data not taken or already put back");
        *data = Some(new_data);
        *updated = updated.update(dirty_rect);
    }
}

#[derive(Default)]
pub struct CxTexture {
    pub(crate) format: TextureFormat,
    pub(crate) alloc: Option<TextureAlloc>,
    pub(crate) allocation_generation: u64,
    pub(crate) producer_serial: u64,
    /// Goes up whenever an update of its texels goes up to the GPU.
    pub(crate) texel_generation: u64,
    /// Set by `Texture::set_content_epoch`, and `None` when its texels can change without us knowing.
    pub(crate) content_epoch: Option<u64>,
    pub(crate) animation: Option<TextureAnimation>,
    pub(crate) natural_size: Option<(usize, usize)>,
    /// A render target the application keeps as a cache: a software backend
    /// never releases its framebuffer for idleness or budget while the
    /// handle lives (GPU backends keep every target anyway).
    pub(crate) retained_render_target: bool,
    /// A render target that carries a mip chain, rebuilt from level 0 after
    /// every pass that renders into it (for shaders that minify it: a plain
    /// `sample`, `sample_grad`, `sample_lod`). Every GPU backend builds the
    /// levels on the GPU after the pass.
    pub(crate) render_mips: bool,
    /// An append-only data texture that grows by rows (the SLUG glyph
    /// atlas): a backend that updates rows in place may allocate spare rows
    /// below the uploaded ones so growth reuses the allocation. Its shaders
    /// address texels absolutely and never by `size()`. Every other texture
    /// is allocated at exactly its size, so `size()` is the size uploaded.
    pub(crate) append_rows: bool,
    #[cfg(target_arch = "wasm32")]
    pub os: CxOsTexture,
    #[cfg(target_arch = "wasm32")]
    pub previous_platform_resource: Option<CxOsTexture>,
    /// who created it and when it was last used (the GPU ledger)
    pub(crate) origin: crate::gpu_ledger::GpuOrigin,
    /// A render target whose contents are rebuilt by every pass that renders into it: the
    /// platform gives its GPU storage back once nothing bound or attached it for a while
    /// (the backend's idle policy); the next pass allocates it again.
    pub(crate) transient: bool,
    /// Release `Vec*` CPU pixel data (`data = None`) once the upload batch has been submitted.
    pub(crate) discard_cpu_after_upload: bool,
    /// Uploads go up in row bands within each frame's budget ([`Texture::set_staged_upload`]).
    pub(crate) staged_upload: bool,
}

/// The bytes staged uploads ([`Texture::set_staged_upload`]) send in one frame, all such
/// textures together: about a millisecond of copying into upload memory on a laptop.
pub const STAGED_UPLOAD_BYTES: usize = 4 << 20;

impl Cx {
    /// Whether a staged texture still waits to upload: the loop keeps beating until it is up.
    pub(crate) fn staged_uploads_pending(&self) -> bool {
        self.staged_textures.iter().any(|id| {
            self.textures.0.is_live_generation(id.0, id.generation()) && !self.textures[*id].updated().is_empty()
        })
    }

    /// The staged textures still alive and staged, in the order they were staged.
    pub(crate) fn take_staged_textures(&mut self) -> Vec<TextureId> {
        let mut ids = std::mem::take(&mut self.staged_textures);
        ids.retain(|id| self.textures.0.is_live_generation(id.0, id.generation()) && self.textures[*id].staged_upload);
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::{TextureFormat, TextureUpdated, TextureWrap};

    #[test]
    fn frame_serials_are_monotonic_and_completion_is_bounded() {
        use super::FrameSerials;
        use std::sync::atomic::Ordering;
        let serials = FrameSerials::default();
        assert_eq!(serials.submitted.load(Ordering::Acquire), 0);
        serials.complete(100);
        assert_eq!(serials.completed.load(Ordering::Acquire), 0);
        assert_eq!(serials.submit(), 1);
        assert_eq!(serials.submit(), 2);
        serials.complete(2);
        serials.complete(1); // A late callback cannot move the frontier back.
        assert_eq!(serials.completed.load(Ordering::Acquire), 2);
        assert_eq!(serials.submit(), 3);
        serials.complete(u64::MAX);
        assert_eq!(serials.completed.load(Ordering::Acquire), 3);
        serials.submitted.store(u64::MAX, Ordering::Release);
        assert_eq!(serials.submit(), u64::MAX);
        serials.complete(u64::MAX);
        assert_eq!(serials.completed.load(Ordering::Acquire), u64::MAX);
    }

    #[test]
    fn mip_format_reports_wrap() {
        let clamp = TextureFormat::VecMipBGRAu8_32 {
            width: 4,
            height: 4,
            data: None,
            max_level: Some(2),
            wrap: TextureWrap::ClampToEdge,
            updated: TextureUpdated::Full,
        };
        let repeat = TextureFormat::VecMipBGRAu8_32 {
            width: 4,
            height: 4,
            data: None,
            max_level: Some(2),
            wrap: TextureWrap::Repeat,
            updated: TextureUpdated::Full,
        };
        assert_eq!(clamp.wrap(), TextureWrap::ClampToEdge);
        assert_eq!(repeat.wrap(), TextureWrap::Repeat);
        assert_eq!(
            TextureFormat::VecBGRAu8_32 {
                width: 1,
                height: 1,
                data: None,
                updated: TextureUpdated::Full,
            }
            .wrap(),
            TextureWrap::ClampToEdge
        );
    }

    #[test]
    fn image_cache_mipmaps_default_excludes_makepados() {
        if std::env::var_os("MAKEPAD_IMAGE_MIPMAPS").is_none() {
            assert_eq!(
                super::image_cache_use_mipmaps(),
                cfg!(all(target_os = "linux", not(makepad_os)))
            );
        }
    }
}
