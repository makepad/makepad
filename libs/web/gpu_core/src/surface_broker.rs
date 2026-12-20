#![forbid(unsafe_code)]

//! HAL allocation owner for a GPU session. Slot transitions are shared with
//! in-process and IPC users in makepad-web-types.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};

use makepad_hal::{buffers::CmdWriter, hal_submit, types::Id as HalId};
use makepad_web_types::{
    GpuError, GpuLimits, GpuSurfaceBroker, InMemorySurfaceBroker, SurfaceLeaseToken, SurfaceSlotId,
    SurfaceSlotSpec,
};

use crate::host_frames::{HostFrame, HostFrameKey, HostFrames, YuvColor};
use crate::{hal_session::HalSession, QuotaTracker};

#[derive(Default)]
struct Allocations {
    textures: HashMap<u64, (HalId, u64)>,
    /// The backend's frame table and the slots of it these allocations back.
    frames: Option<HostFrames>,
    published: HashMap<u64, HostFrameKey>,
    submitting: usize,
    /// Collected on publication once all destroys have been submitted.
    destroyed: Vec<HalId>,
    // If the device goes away first, its last reader keeps the session alive.
    retired_session: Option<HalSession>,
}

/// A swapchain and all its old incarnations share one broker and one HAL session.
#[derive(Clone)]
pub struct HalSurfaceBroker {
    core: Arc<InMemorySurfaceBroker>,
    allocations: Arc<Mutex<Allocations>>,
    quota: Option<(QuotaTracker, Arc<str>)>,
    pub(crate) context: u64,
    pub(crate) process: u64,
}

impl HalSurfaceBroker {
    pub fn new(session: &HalSession, context: u64, process: u64) -> Self {
        Self::with_quota(session, context, process, None)
    }

    pub(crate) fn with_quota(session: &HalSession, context: u64, process: u64, quota: Option<(QuotaTracker, Arc<str>)>) -> Self {
        let sid = session.info().session;
        let allocations = Arc::new(Mutex::new(Allocations::default()));
        let ledger = allocations.clone();
        let charge = quota.clone();
        let core = InMemorySurfaceBroker::with_reclaimer(move |ids| {
            let mut writer = CmdWriter::new(sid);
            let mut bytes = 0;
            let mut state = ledger.lock().unwrap_or_else(|e| e.into_inner());
            for id in ids {
                if let Some((texture, size)) = state.textures.remove(id) {
                    if sid != 0 { writer.texture_destroy(texture); }
                    state.destroyed.push(texture);
                    bytes += size;
                }
                if let (Some(key), Some(frames)) = (state.published.remove(id), &state.frames) { frames.retire(key); }
            }
            state.submitting += 1;
            drop(state);
            // Readers may outlive the producer. Submit only the completed
            // retirements, without borrowing or flushing the producer's batch.
            if !writer.is_empty() { hal_submit(&writer.buf()); }
            if let Some((quota, origin)) = &charge { quota.release_vram_only(origin, bytes); }
            let mut state = ledger.lock().unwrap_or_else(|e| e.into_inner());
            state.submitting -= 1;
            if state.textures.is_empty() && state.submitting == 0 {
                let session = state.retired_session.take();
                drop(state);
                drop(session);
            }
        });
        Self { core: Arc::new(core), allocations, quota, context, process }
    }

    pub fn broker(&self) -> Arc<dyn GpuSurfaceBroker> { self.core.clone() }

    pub fn texture(&self, backing_alloc: u64) -> Option<HalId> {
        self.allocations.lock().unwrap_or_else(|e| e.into_inner()).textures.get(&backing_alloc).map(|a| a.0)
    }

    pub(crate) fn register(&self, specs: &[SurfaceSlotSpec], textures: impl Iterator<Item = HalId>) {
        let mut ledger = self.allocations.lock().unwrap_or_else(|e| e.into_inner());
        for (spec, texture) in specs.iter().zip(textures) {
            ledger.textures.insert(spec.backing_alloc, (texture, spec.vram_bytes));
        }
    }

    /// Lists this broker's presentation slots in `frames`, so that another device can sample
    /// a frame of them by its lease.
    pub(crate) fn publish_into(&self, frames: HostFrames) {
        self.allocations.lock().unwrap_or_else(|e| e.into_inner()).frames = Some(frames);
    }

    pub(crate) fn publish_slots(&self, session: &mut HalSession, start: SurfaceSlotId, specs: &[SurfaceSlotSpec],
        handles: impl Iterator<Item = u64>, premultiplied: bool, opaque: bool) {
        let mut ledger = self.allocations.lock().unwrap_or_else(|e| e.into_inner());
        // A resize can release the previous ring between registration and publication.
        if ledger.submitting == 0 { session.recycle_destroyed_textures(&mut ledger.destroyed); }
        let Some(frames) = ledger.frames.clone() else { return };
        for (index, (spec, handle)) in specs.iter().zip(handles).enumerate() {
            // Revocation can retire a slot between registration and publication.
            if !ledger.textures.contains_key(&spec.backing_alloc) { continue; }
            let slot = SurfaceSlotId { slot_index: start.slot_index + index as u16, ..start };
            let key = HostFrameKey { context_id: self.context, slot };
            ledger.published.insert(spec.backing_alloc, key);
            frames.publish(key, HostFrame {
                broker: self.core.clone(), handle, width: spec.width, height: spec.height, layout: spec.layout,
                color: YuvColor::default(), premultiplied, opaque, flip_y: false, revision: 0,
            });
        }
    }

    /// The slot of `token` now holds the frame of that sequence.
    pub(crate) fn frame_published(&self, token: SurfaceLeaseToken) {
        let frames = self.allocations.lock().unwrap_or_else(|e| e.into_inner()).frames.clone();
        if let Some(frames) = frames { frames.set_revision(token.into(), token.frame_seq); }
    }

    pub(crate) fn discard_unpublished(&self, range: std::ops::Range<u64>) {
        let mut ledger = self.allocations.lock().unwrap_or_else(|e| e.into_inner());
        for id in range { ledger.textures.remove(&id); }
    }

    pub(crate) fn reserve_attachment(&self, bytes: u64, limits: GpuLimits) -> Result<(), GpuError> {
        if let Some((quota, origin)) = &self.quota { quota.reserve_vram_only(origin, bytes, limits)?; }
        Ok(())
    }

    pub(crate) fn release_attachments(&self, bytes: u64) {
        if let Some((quota, origin)) = &self.quota { quota.release_vram_only(origin, bytes); }
    }
}

impl Deref for HalSurfaceBroker {
    type Target = InMemorySurfaceBroker;
    fn deref(&self) -> &Self::Target { &self.core }
}

/// Ownership of a closing session transfers to the broker while a compositor
/// still holds a texture. It is never necessary to wait for the renderer.
pub(crate) struct DeviceSession {
    session: Option<HalSession>,
    pub broker: HalSurfaceBroker,
}

impl DeviceSession {
    pub fn new(session: HalSession, broker: HalSurfaceBroker) -> Self {
        Self { session: Some(session), broker }
    }

    pub fn close_if_idle(&mut self) {
        self.detach_producer();
        let ledger = self.broker.allocations.lock().unwrap_or_else(|e| e.into_inner());
        if ledger.textures.is_empty() && ledger.submitting == 0 {
            drop(ledger);
            self.close();
        }
    }
}

impl Deref for DeviceSession {
    type Target = HalSession;
    fn deref(&self) -> &Self::Target { self.session.as_ref().unwrap() }
}

impl DerefMut for DeviceSession {
    fn deref_mut(&mut self) -> &mut Self::Target { self.session.as_mut().unwrap() }
}

impl Drop for DeviceSession {
    fn drop(&mut self) {
        let mut ledger = self.broker.allocations.lock().unwrap_or_else(|e| e.into_inner());
        if !ledger.textures.is_empty() || ledger.submitting != 0 {
            ledger.retired_session = self.session.take();
        }
    }
}
