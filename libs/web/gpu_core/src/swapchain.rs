#![forbid(unsafe_code)]

//! Three presentation slots. Ownership precedes any writes, including the
//! render pass itself. A separate drawing buffer is private to the producer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use makepad_hal::types::{
    format as hal_fmt, pass_load, readback, usage as hal_usage, ColorSlot, Id as HalId, Pass, TextureCopyParams,
};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuCanvasBacking, GpuCanvasSurface, GpuError, GpuFenceToken, GpuLimits, GpuSurfaceBroker,
    GpuSurfaceId, GpuSurfaceLease, LeaseError, SurfaceLeaseToken, SurfacePlaneLayout, SurfaceProducerKind,
    SurfaceSlotId, SurfaceSlotSpec,
};

use crate::hal_session::HalSession;
use crate::surface_broker::HalSurfaceBroker;
use crate::texture::map_texture_format;

const RING_SLOTS: usize = 3;

struct SwapchainSlot {
    color_tex: HalId,
    shared_handle: u64,
}

/// The quota guarantees all three slots. Static 2D canvases typically export
/// just one frame, so create the other textures only when readers overlap.
struct SpareSlots {
    first: u64,
    incarnation: u64,
    count: usize,
    shareable: bool,
}

struct Ring {
    slots: [SwapchainSlot; RING_SLOTS],
    spares: Option<SpareSlots>,
    private_color: Option<HalId>,
    depth: Option<HalId>,
    id: GpuSurfaceId,
}

enum RingOwner {
    New(SurfaceProducerKind),
    Resize(GpuSurfaceId, bool),
}

/// A transient presentation limit, mapped to the device's existing quota error.
fn gpu_error(err: LeaseError) -> GpuError {
    match err {
        LeaseError::Backpressure => GpuError::QuotaExceeded("canvas swapchain busy".into()),
        LeaseError::DeviceLost | LeaseError::ProcessRevoked(_) | LeaseError::ContextRevoked(_) =>
            GpuError::ContextLost(format!("surface revoked: {err:?}")),
        _ => GpuError::Validation(format!("surface lease: {err:?}")),
    }
}

pub struct CanvasSwapchain {
    pub desc: CanvasSurfaceDesc,
    pub hal_color_format: u32,
    pub hal_depth_format: Option<u32>,
    slots: [SwapchainSlot; RING_SLOTS],
    spares: Option<SpareSlots>,
    broker: HalSurfaceBroker,
    id: GpuSurfaceId,
    draw: Option<SurfaceLeaseToken>,
    private_color: Option<HalId>,
    pub depth_tex: Option<HalId>,
    /// The color slot and the depth/stencil image can be used separately.
    pub needs_clear: bool,
    pub initialized_depth_stencil: u8,
    /// Origin quota reservation, including capacity for outstanding presentations.
    pub vram_bytes: u64,
}

impl CanvasSwapchain {
    pub(crate) fn allocation_bytes(desc: CanvasSurfaceDesc) -> Result<u64, GpuError> {
        Ok(ring_bytes(desc, map_texture_format(desc.format)?, Self::depth_format(desc)))
    }

    fn depth_format(desc: CanvasSurfaceDesc) -> Option<u32> {
        if desc.stencil { Some(hal_fmt::DEPTH24_STENCIL8) } else if desc.depth { Some(hal_fmt::DEPTH32F) } else { None }
    }

    pub fn create(session: &mut HalSession, desc: CanvasSurfaceDesc) -> Result<Self, GpuError> {
        let broker = HalSurfaceBroker::new(session, 1, 1);
        Self::with_broker(session, desc, broker, SurfaceProducerKind::WebGl)
    }

    pub fn with_broker(session: &mut HalSession, mut desc: CanvasSurfaceDesc, broker: HalSurfaceBroker,
        producer: SurfaceProducerKind) -> Result<Self, GpuError> {
        desc.width = desc.width.max(1);
        desc.height = desc.height.max(1);
        let color = map_texture_format(desc.format)?;
        let depth = Self::depth_format(desc);
        let ring = alloc_ring(session, &broker, desc, color, depth, RingOwner::New(producer))?;
        Ok(Self {
            desc, hal_color_format: color, hal_depth_format: depth, slots: ring.slots,
            spares: ring.spares, broker, id: ring.id, draw: None, private_color: ring.private_color, depth_tex: ring.depth,
            needs_clear: true, initialized_depth_stencil: 0, vram_bytes: ring_bytes(desc, color, depth),
        })
    }

    pub fn surface_id(&self) -> GpuSurfaceId { self.id }

    pub fn broker(&self) -> &HalSurfaceBroker { &self.broker }

    fn acquire_draw(&mut self, session: &mut HalSession) -> Result<SurfaceLeaseToken, LeaseError> {
        if let Some(draw) = self.draw { return Ok(draw); }
        if let Some(spares) = &mut self.spares {
            if spares.count < RING_SLOTS {
                if let Some(draw) = self.broker.try_acquire_for_producer(self.id, self.broker.process)? {
                    self.draw = Some(draw);
                    return Ok(draw);
                }
                let index = spares.count;
                let id = SurfaceSlotId { surface_id: self.id, surface_incarnation: spares.incarnation, slot_index: index as u16 };
                let spec = slot_spec(self.desc, self.hal_color_format, spares.first + index as u64);
                let slot = alloc_slot(session, self.desc, self.hal_color_format, &mut spares.shareable);
                session.flush();
                self.broker.register(std::slice::from_ref(&spec), std::iter::once(slot.color_tex));
                if let Err(err) = self.broker.add_slot(id, self.broker.process, spec.clone()) {
                    self.broker.discard_unpublished(spec.backing_alloc..spec.backing_alloc + 1);
                    session.destroy_texture(slot.color_tex);
                    session.flush();
                    return Err(err);
                }
                self.broker.publish_slots(session, id, &[spec], std::iter::once(slot.shared_handle),
                    self.desc.premultiplied_alpha, !self.desc.alpha);
                self.slots[index] = slot;
                spares.count += 1;
            }
        }
        let draw = self.broker.acquire_for_producer(self.id, self.broker.process)?;
        self.draw = Some(draw);
        Ok(draw)
    }

    pub(crate) fn begin_draw(&mut self, session: &mut HalSession, limits: GpuLimits) -> Result<(), GpuError> {
        if self.private_color.is_some() { return Ok(()); }
        match self.acquire_draw(session) {
            Ok(_) => Ok(()),
            // A slow consumer may stall presentation, but drawing and readPixels
            // still need a writable target. Coalesce into one private attachment
            // until the next successful present, then resume direct rendering.
            // Not on AGX, where the present's copy of it would run on the CPU.
            Err(LeaseError::Backpressure) if !session.is_agx() => {
                let bytes = attachment_bytes(self.desc, self.hal_color_format);
                self.broker.reserve_attachment(bytes, limits)?;
                self.private_color = Some(session.create_texture(
                    hal_usage::RENDER_TARGET | hal_usage::SAMPLED, self.hal_color_format,
                    self.desc.width, self.desc.height, 1, 1,
                ));
                self.vram_bytes += bytes;
                Ok(())
            }
            Err(err) => Err(gpu_error(err)),
        }
    }

    /// Takes the slot of the next frame before anything is written for it. A busy ring
    /// answers as `present` does, and nothing is allocated to draw into meanwhile.
    pub(crate) fn reserve_present(&mut self, session: &mut HalSession) -> Result<(), GpuError> {
        self.acquire_draw(session).map(drop).map_err(gpu_error)
    }

    pub fn active_color_tex(&self) -> HalId {
        self.private_color.or_else(|| self.draw.map(|t| self.slots[t.slot.slot_index as usize].color_tex))
            .unwrap_or(HalId::NONE)
    }

    pub fn ring_bytes(&self, width: u32, height: u32) -> u64 {
        ring_bytes(CanvasSurfaceDesc { width, height, ..self.desc }, self.hal_color_format, self.hal_depth_format)
    }

    pub fn resize(&mut self, session: &mut HalSession, width: u32, height: u32) -> Result<(), GpuError> {
        let desc = CanvasSurfaceDesc { width: width.max(1), height: height.max(1), ..self.desc };
        let ring = alloc_ring(session, &self.broker, desc, self.hal_color_format, self.hal_depth_format, RingOwner::Resize(self.id, self.spares.is_some()))?;
        if let Some(draw) = self.draw.take() {
            // The producer no longer writes this old-incarnation attachment.
            let _ = self.broker.abort_producer_slot(draw);
        }
        self.destroy_attachments(session);
        self.desc = desc;
        self.slots = ring.slots;
        self.spares = ring.spares;
        self.private_color = ring.private_color;
        self.depth_tex = ring.depth;
        self.needs_clear = true;
        self.initialized_depth_stencil = 0;
        self.vram_bytes = self.ring_bytes(desc.width, desc.height);
        Ok(())
    }

    fn destroy_attachments(&mut self, session: &mut HalSession) {
        let mut bytes = 0;
        // The broker releases allocated slots only after their last reader.
        // Unused reservations have no texture and can be returned immediately.
        if let Some(spares) = self.spares.take() {
            bytes += (RING_SLOTS - spares.count) as u64 * attachment_bytes(self.desc, self.hal_color_format);
        }
        if let (Some(tex), Some(format)) = (self.depth_tex.take(), self.hal_depth_format) {
            session.destroy_texture(tex);
            bytes += attachment_bytes(self.desc, format);
        }
        if let Some(tex) = self.private_color.take() {
            session.destroy_texture(tex);
            bytes += attachment_bytes(self.desc, self.hal_color_format);
        }
        self.broker.release_attachments(bytes);
        session.flush();
    }

    pub fn destroy_resources(&mut self, session: &mut HalSession) {
        self.draw = None;
        self.destroy_attachments(session);
        let _ = self.broker.destroy_surface(self.id, self.broker.process);
    }

    pub(crate) fn clear_color(&self, session: &mut HalSession, color: HalId) -> Result<(), GpuError> {
        let pass = Pass {
            viewport: [0.0, 0.0, self.desc.width as f32, self.desc.height as f32],
            dpi: 1.0,
            ..Default::default()
        };
        let attachment = ColorSlot { id: color, load: pass_load::CLEAR, ..Default::default() };
        session.submit_render_pass_frame(pass, &[attachment], color, Default::default())
    }

    pub fn present(&mut self, session: &mut HalSession) -> Result<GpuCanvasSurface, GpuError> {
        let token = self.acquire_draw(session).map_err(gpu_error)?;
        let slot = &self.slots[token.slot.slot_index as usize];
        let (width, height) = (self.desc.width, self.desc.height);
        let (backing, cpu) = if slot.shared_handle != 0 && !session.is_headless() {
            if self.needs_clear {
                self.clear_color(session, slot.color_tex)?;
            } else if let Some(src) = self.private_color {
                session.copy_texture(src, slot.color_tex, TextureCopyParams {
                    src_mip: 0, src_layer: 0, src_origin: [0; 3],
                    dst_mip: 0, dst_layer: 0, dst_origin: [0; 3],
                    extent: [width, height, 1],
                });
            }
            (GpuCanvasBacking::SharedNative { handle: slot.shared_handle, flip_y: false }, None)
        } else {
            let pixels = Arc::new(self.readback_rgba8(session, [0, 0, width, height])?);
            (GpuCanvasBacking::CpuRgba8 { pixels: pixels.clone(), flip_y: false }, Some((width, height, pixels)))
        };
        // The in-process shared texture is consumed on the same ordered HAL
        // queue. The CPU fallback already owns its completed readback.
        session.flush();
        self.broker.submit_frame(token, GpuFenceToken(0)).map_err(gpu_error)?;
        self.broker.frame_published(token);
        self.draw = None;
        // An empty presentation clears the slot, not the preserved color attachment.
        if !self.desc.preserve_drawing_buffer {
            self.needs_clear = true;
            self.initialized_depth_stencil = 0;
            if let Some(tex) = self.private_color.take() {
                session.destroy_texture(tex);
                session.flush();
                let bytes = attachment_bytes(self.desc, self.hal_color_format);
                self.broker.release_attachments(bytes);
                self.vram_bytes -= bytes;
            }
        }
        let lease = GpuSurfaceLease::acquire(self.broker.broker(), self.id, cpu).map_err(gpu_error)?;
        if lease.token() != token {
            return Err(gpu_error(LeaseError::NoReadyFrame));
        }
        if matches!(backing, GpuCanvasBacking::SharedNative { .. }) {
            session.retain_presentation(lease.clone());
        }
        Ok(GpuCanvasSurface { frame_id: token.frame_seq, width, height, backing, lease: Some(lease) })
    }

    pub fn readback_rgba8(
        &self,
        session: &mut HalSession,
        rect: [u32; 4],
    ) -> Result<Vec<u8>, GpuError> {
        let [x, y, rw, rh] = rect;
        if rw == 0 || rh == 0 || x.checked_add(rw).is_none_or(|r| r > self.desc.width) || y.checked_add(rh).is_none_or(|b| b > self.desc.height) {
            return Err(GpuError::Validation(
                "canvas readback rect out of bounds".into(),
            ));
        }
        if self.needs_clear {
            // A cleared buffer without alpha reads opaque black.
            return Ok([0, 0, 0, if self.desc.alpha { 0 } else { 255 }].repeat(rw as usize * rh as usize));
        }
        let (status, bytes) = session.readback_texture(self.active_color_tex(), rect)?;
        if status == readback::NO_RASTER {
            return Ok(vec![0u8; (rw as usize) * (rh as usize) * 4]);
        }
        if status != readback::OK && status != readback::NATIVE {
            return Err(GpuError::Validation(format!(
                "canvas readback failed (status {status})"
            )));
        }
        let mut out = bytes;
        // Metal/Vulkan readback::OK returns RGBA8; readback::NATIVE on BGRA8 needs R/B swap.
        if status == readback::NATIVE && self.hal_color_format == hal_fmt::BGRA8 {
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        Ok(out)
    }
}

fn attachment_bytes(desc: CanvasSurfaceDesc, format: u32) -> u64 {
    // HAL keeps four native samples alongside the resolved attachments.
    hal_fmt::level_bytes(format, desc.width.max(1), desc.height.max(1)).saturating_mul(if desc.antialias { 5 } else { 1 })
}

fn ring_bytes(desc: CanvasSurfaceDesc, color: u32, depth: Option<u32>) -> u64 {
    attachment_bytes(desc, color).saturating_mul(RING_SLOTS as u64 + u64::from(desc.preserve_drawing_buffer))
        .saturating_add(depth.map_or(0, |f| attachment_bytes(desc, f)))
}

fn slot_spec(desc: CanvasSurfaceDesc, color: u32, backing_alloc: u64) -> SurfaceSlotSpec {
    SurfaceSlotSpec {
        backing_alloc, vram_bytes: attachment_bytes(desc, color),
        width: desc.width, height: desc.height, format: desc.format,
        layout: if color == hal_fmt::BGRA8 { SurfacePlaneLayout::Bgra8 } else { SurfacePlaneLayout::Rgba8 },
    }
}

fn alloc_slot(session: &mut HalSession, desc: CanvasSurfaceDesc, color: u32, shareable: &mut bool) -> SwapchainSlot {
    let (width, height) = (desc.width, desc.height);
    let private = hal_usage::RENDER_TARGET | hal_usage::SAMPLED;
    // A backend unable to share this kind of image gives it up. Present
    // through CPU memory on this and subsequent slots instead.
    if *shareable {
        let color_tex = session.create_texture(private | hal_usage::SHARED, color, width, height, 1, 1);
        match session.share_texture(color_tex) {
            Ok(Some(shared_handle)) => return SwapchainSlot { color_tex, shared_handle },
            Ok(None) => *shareable = false,
            Err(_) => return SwapchainSlot { color_tex, shared_handle: 0 },
        }
    }
    SwapchainSlot { color_tex: session.create_texture(private, color, width, height, 1, 1), shared_handle: 0 }
}

fn alloc_ring(
    session: &mut HalSession,
    broker: &HalSurfaceBroker,
    desc: CanvasSurfaceDesc,
    color: u32,
    depth: Option<u32>,
    owner: RingOwner,
) -> Result<Ring, GpuError> {
    static NEXT_ALLOCATION: AtomicU64 = AtomicU64::new(1);
    let first = {
        let mut current = NEXT_ALLOCATION.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(RING_SLOTS as u64)
                .ok_or_else(|| gpu_error(LeaseError::Backpressure))?;
            match NEXT_ALLOCATION.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break current,
                Err(observed) => current = observed,
            }
        }
    };
    let (width, height) = (desc.width, desc.height);
    let private = hal_usage::RENDER_TARGET | hal_usage::SAMPLED;
    let lazy = matches!(owner, RingOwner::New(SurfaceProducerKind::Canvas2d) | RingOwner::Resize(_, true));
    let count = if lazy { 1 } else { RING_SLOTS };
    let mut shareable = !session.is_headless();
    let slots: [SwapchainSlot; RING_SLOTS] = std::array::from_fn(|i| {
        if i < count { alloc_slot(session, desc, color, &mut shareable) }
        else { SwapchainSlot { color_tex: HalId::NONE, shared_handle: 0 } }
    });
    let private_color = desc.preserve_drawing_buffer.then(|| {
        session.create_texture(private, color, width, height, 1, 1)
    });
    let depth = depth.map(|format| session.create_texture(private, format, width, height, 1, 1));
    session.flush();

    let specs: Vec<_> = (0..count).map(|i| slot_spec(desc, color, first + i as u64)).collect();
    // Install mappings before publication so a concurrent revocation can
    // always reach every backing it takes out of the state machine.
    broker.register(&specs, slots.iter().map(|slot| slot.color_tex));
    let result = match owner {
        RingOwner::Resize(id, _) => broker.resize_surface(id, broker.process, specs.clone()).map(|(incarnation, _)| (id, incarnation)),
        RingOwner::New(kind) => broker.create_surface(broker.context, broker.process, kind, specs.clone()),
    };
    let (id, incarnation) = result.map_err(|err| {
        broker.discard_unpublished(first..first + RING_SLOTS as u64);
        for slot in &slots[..count] { session.destroy_texture(slot.color_tex); }
        if let Some(tex) = private_color { session.destroy_texture(tex); }
        if let Some(tex) = depth { session.destroy_texture(tex); }
        session.flush();
        gpu_error(err)
    })?;
    let start = SurfaceSlotId { surface_id: id, surface_incarnation: incarnation, slot_index: 0 };
    broker.publish_slots(session, start, &specs, slots.iter().map(|slot| slot.shared_handle),
        desc.premultiplied_alpha, !desc.alpha);
    let spares = lazy.then_some(SpareSlots { first, incarnation, count, shareable });
    Ok(Ring { slots, spares, private_color, depth, id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hal_session::{HalBackendMode, HalHost};
    use makepad_web_types::SurfaceSlotState;

    fn swapchain(preserve_drawing_buffer: bool) -> (HalSession, CanvasSwapchain) {
        let mut session = HalHost::new(HalBackendMode::Headless).open_session().unwrap();
        let sw = CanvasSwapchain::create(&mut session, CanvasSurfaceDesc {
            width: 4, height: 4, preserve_drawing_buffer, antialias: false, ..Default::default()
        }).unwrap();
        (session, sw)
    }

    #[test]
    fn swapchain_applies_backpressure_instead_of_overwriting_compositor_slot() {
        for preserve in [false, true] {
            let (mut session, mut sw) = swapchain(preserve);
            let mut held: Vec<_> = (0..3).map(|_| sw.present(&mut session).unwrap()).collect();
            let id = sw.surface_id();
            let broker = sw.broker().clone();
            assert_eq!(broker.acquire_for_producer(id, 1), Err(LeaseError::Backpressure));
            assert!(matches!(sw.present(&mut session), Err(GpuError::QuotaExceeded(_))));
            assert_eq!(sw.acquire_draw(&mut session), Err(LeaseError::Backpressure));
            let original_bytes = sw.vram_bytes;
            sw.begin_draw(&mut session, GpuLimits::DEFAULT).unwrap();
            let private = sw.active_color_tex();
            assert!(sw.slots.iter().all(|slot| slot.color_tex != private));
            sw.begin_draw(&mut session, GpuLimits::DEFAULT).unwrap();
            assert_eq!(sw.active_color_tex(), private);
            assert_eq!(sw.vram_bytes, original_bytes + if preserve { 0 } else { 64 });
            assert!(matches!(sw.present(&mut session), Err(GpuError::QuotaExceeded(_))));
            assert!(broker.stats().backpressure_events >= 2);
            for (i, surface) in held.iter().enumerate() {
                let t = surface.lease_token().unwrap();
                assert_eq!(t.slot.slot_index as usize, i);
                assert!(matches!(broker.state(t.slot), Some(SurfaceSlotState::CompositorOwned { frame_seq, .. }) if frame_seq == t.frame_seq));
            }
            drop(held.pop());
            let ready = broker.acquire_for_producer(id, 1).unwrap();
            assert_eq!(ready.slot.slot_index, 2);
            broker.submit_frame(ready, GpuFenceToken(0)).unwrap();
            let next = sw.present(&mut session).unwrap().lease_token().unwrap();
            assert_eq!(sw.vram_bytes, original_bytes);
            assert_eq!(ready.slot, next.slot);
            assert!(next.frame_seq > ready.frame_seq);
            assert_eq!(broker.stats().coalesced_frames, 1);
            sw.destroy_resources(&mut session);
            assert_eq!(broker.stats().live_allocations, held.len());
            drop(held);
            assert_eq!(broker.stats().live_allocations, 0);
        }
    }

    #[test]
    fn swapchain_resizes_reuse_submitted_destroys_without_reusing_a_reader() {
        let (mut session, mut sw) = swapchain(false);
        let held = sw.present(&mut session).unwrap();
        let token = held.lease_token().unwrap();
        let retained = sw.broker().texture(token.backing_alloc).unwrap();
        let mut generations = std::collections::BTreeMap::new();
        for width in 5..105 {
            sw.resize(&mut session, width, 8).unwrap();
            for slot in &sw.slots {
                let id = slot.color_tex;
                assert_ne!(id.index, retained.index);
                if let Some(old) = generations.insert(id.index, id.gen) { assert!(id.gen > old); }
            }
        }
        // Both rings and their depth attachments can coexist with the reader.
        assert!(generations.len() <= 2 * (RING_SLOTS + 1), "{}", generations.len());
        assert_eq!(sw.broker().texture(token.backing_alloc), Some(retained));
        drop(held);
        assert_eq!(sw.broker().texture(token.backing_alloc), None);
        sw.destroy_resources(&mut session);
        assert_eq!(sw.broker().stats().live_allocations, 0);
    }

    #[test]
    fn swapchain_resize_defers_destruction_of_compositor_owned_old_incarnation() {
        let (mut session, mut sw) = swapchain(false);
        let broker = sw.broker().clone();
        let held = sw.present(&mut session).unwrap();
        let token = held.lease_token().unwrap();
        let old = sw.slots.each_ref().map(|slot| slot.color_tex);
        assert_eq!(broker.texture(token.backing_alloc), Some(old[0]));
        held.lease.as_ref().unwrap().record_gpu_read_fence(12);
        sw.resize(&mut session, 8, 8).unwrap();
        assert_eq!(broker.stats().live_allocations, 4);
        for i in [1, 2] {
            assert!(broker.state(makepad_web_types::SurfaceSlotId { slot_index: i, ..token.slot }).is_none());
        }
        let fresh = sw.present(&mut session).unwrap().lease_token().unwrap();
        assert_eq!(fresh.slot.surface_incarnation, token.slot.surface_incarnation + 1);
        assert!(sw.slots.iter().all(|slot| !old.contains(&slot.color_tex)));
        drop(held);
        assert!(broker.on_fence_complete(GpuFenceToken(11)).is_empty());
        assert_eq!(broker.texture(token.backing_alloc), Some(old[0]));
        assert_eq!(broker.on_fence_complete(GpuFenceToken(12)), vec![token.backing_alloc]);
        assert_eq!(broker.texture(token.backing_alloc), None);
        assert_eq!(broker.stats().live_allocations, 3);
        assert_eq!(broker.stats().live_vram_bytes, 3 * 8 * 8 * 4);
        sw.destroy_resources(&mut session);
        assert_eq!(broker.stats().live_allocations, 0);
    }

    #[test]
    fn last_reader_keeps_the_device_allocation_charged_until_completion() {
        use makepad_web_types::{GpuBackend, GpuDevice, Web3dApi};
        let backend = crate::HalGpuBackend::new_headless().for_surface_owner(91, 74);
        let mut dev = backend.create_hal_device("https://canvas.test", Web3dApi::WebGpu).unwrap();
        let id = dev.create_canvas_surface(CanvasSurfaceDesc {
            width: 4, height: 4, depth: false, ..Default::default()
        }).unwrap();
        let frame = dev.present_canvas(id).unwrap();
        let token = frame.lease_token().unwrap();
        assert_eq!((token.context_id, token.process_incarnation), (91, 74));
        let broker = dev.surface_broker().clone();
        frame.lease.as_ref().unwrap().record_gpu_read_fence(17);
        dev.resize_canvas_surface(id, 8, 8).unwrap();
        assert_eq!(backend.stats_snapshot().total_vram_bytes, 3 * 8 * 8 * 4 + 64);
        drop(dev);
        drop(frame);
        assert!(broker.texture(token.backing_alloc).is_some());
        assert_eq!(backend.stats_snapshot().total_vram_bytes, 64);
        assert_eq!(broker.on_fence_complete(GpuFenceToken(17)), vec![token.backing_alloc]);
        assert_eq!(backend.stats_snapshot().total_vram_bytes, 0);
    }
}
