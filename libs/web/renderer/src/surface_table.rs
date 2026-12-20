#![forbid(unsafe_code)]
//! The host surfaces a compositor draws for its placements ([`SurfaceTable`]): a `<video>`'s
//! pictures, a canvas's or a GPU context's frames, a child document's composited picture. A
//! scene names each by an opaque [`ExternalSurfaceId`] the host issued, and nothing else.
//!
//! Every brokered use is resolved against the host's registry ([`GpuSurfaceRegistry`]) with the
//! identity the placement's channel authenticated ([`PlacementAuth`]): its process, browser
//! context, placement and document, its origin, the operation, the surface incarnation its
//! scene names, and the revision of the frame the table holds. The frame is handed out only
//! when all of them fit the grant and the grant stands at that very frame. Anything else
//! resolves to nothing and is counted ([`SurfaceTableStats::unauthorized_resolutions`]).
//! A page store also receives pictures the host already owns. Those carry the decoder or
//! swapchain's actual guard, not a grant. Their table is private to the document and does
//! not accept or resolve broker tokens.
//!
//! A frame that leaves a surface (the next one took its place, the surface closed, its
//! process died, the device was lost) is let go by the GPU's word alone
//! ([`VideoTextureRing`], [`SurfaceRetirement`]): once no recording names its textures it is
//! stamped with the last submitted frame serial, and it is released when the GPU has
//! completed that serial. Nothing else releases it: not a full queue, a closed window or a
//! stalled GPU. A surface whose earlier frames still wait takes no new one instead; the frame
//! is handed back and the one shown stays.
//!
//! Cost: a resolution is two map lookups and the registry's check. A publish is O(1). A
//! poll is O(frames waiting), and there are none while the GPU keeps up.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use makepad_widgets::{Cx, Texture};

use crate::image_store::{WebCanvasFrame, WebTexture, WebVideoFrame, WebVideoTextures};
use crate::wt::gpu_surface::{GpuSurfaceRegistry, SurfaceAccess, SurfaceDenied, SurfaceGrant, SurfaceLeaseToken, SurfaceOp};
use crate::wt::ExternalSurfaceId;

/// Frames a surface may have waiting for the GPU before it takes no new one.
pub const FRAMES_BEHIND: usize = crate::wt::media::VIDEO_TEXTURES_IN_FLIGHT;

/// What the GPU was given and what it has finished, in a `Cx`'s frame serials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSerials {
    pub submitted: u64,
    pub completed: u64,
}

impl FrameSerials {
    /// The serials now. Polls the backend without waiting.
    pub fn of(cx: &mut Cx) -> Self {
        let submitted = cx.frame_submission_serial();
        Self { submitted, completed: cx.frame_completion_serial() }
    }
}

/// Something the GPU may still read after its owner let go of it.
pub trait InFlight {
    /// The unpadded coded picture size, when the producer specifies its layout.
    fn video_coded_bytes(&self) -> Option<u64> { None }

    /// Uploads sample a copy. Only a picture backed by the producer's memory
    /// needs a receipt before that memory can be recycled.
    fn needs_receipt(&self) -> bool { true }

    /// Whether no recording names its textures any more: no frame submitted from now on can
    /// read it.
    fn unrecorded(&self) -> bool;

    /// The last possible read is covered by this completed submission.
    fn retired(&self, _receipt: u64, _completed: u64) {}
}

/// What became of every frame the rings of one queue took.
#[derive(Default)]
struct Ledger {
    taken: Cell<u64>,
    returned: Cell<u64>,
    forced: Cell<u64>,
    /// Frames their surfaces show now.
    shown: Cell<u64>,
}

/// A frame from the moment a ring takes it until it is let go.
struct Held<F> {
    frame: F,
    /// A recording sampled it: submitted frames may read it.
    drawn: bool,
    /// The GPU completed every frame that could.
    completed: bool,
    ledger: Rc<Ledger>,
    video: Option<VideoCharge>,
}

impl<F> Drop for Held<F> {
    fn drop(&mut self) {
        self.ledger.returned.set(self.ledger.returned.get() + 1);
        if self.drawn && !self.completed { self.ledger.forced.set(self.ledger.forced.get() + 1); }
    }
}

/// One frame in its surface's count of waiting ones.
struct Counted(Rc<Cell<usize>>);

impl Counted {
    fn new(count: &Rc<Cell<usize>>) -> Self {
        count.set(count.get() + 1);
        Self(count.clone())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

struct Waiting<F> {
    held: Held<F>,
    /// The last submitted serial, read once no recording named the frame: every frame that
    /// could read it has this serial or an earlier one.
    receipt: Option<u64>,
    _surface: Counted,
}

struct Shared<F> {
    waiting: RefCell<Vec<Waiting<F>>>,
    finished: RefCell<Vec<Waiting<F>>>,
    ledger: Rc<Ledger>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetirementStats {
    /// Frames surfaces took, and frames let go.
    pub taken: u64,
    pub returned: u64,
    /// Frames shown now, and frames that wait for the GPU.
    pub shown: u64,
    pub waiting: u64,
    /// Frames let go while a submitted frame could still read them.
    pub forced_evictions: u64,
    /// Frames taken that are neither held nor were let go.
    pub leaked_leases: u64,
}

/// The frames that left their surfaces while the GPU could still read them. It outlives the
/// surfaces, their table and the window: keep it with what lives as long as the GPU device
/// does (a `Cx` global) and poll it on every beat while frames wait.
pub struct SurfaceRetirement<F>(Rc<Shared<F>>);

impl<F> Default for SurfaceRetirement<F> {
    fn default() -> Self {
        Self(Rc::new(Shared { waiting: RefCell::default(), finished: RefCell::default(), ledger: Rc::default() }))
    }
}

impl<F> Clone for SurfaceRetirement<F> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<F> SurfaceRetirement<F> {
    /// Frames that wait for the GPU.
    pub fn waiting(&self) -> usize {
        self.0.waiting.borrow().len()
    }

    pub fn stats(&self) -> RetirementStats {
        let ledger = &self.0.ledger;
        let (taken, returned, shown, waiting) = (ledger.taken.get(), ledger.returned.get(), ledger.shown.get(), self.waiting() as u64);
        RetirementStats {
            taken, returned, shown, waiting, forced_evictions: ledger.forced.get(),
            leaked_leases: taken.saturating_sub(returned + shown + waiting),
        }
    }
}

impl<F: InFlight> SurfaceRetirement<F> {
    /// A GPU completion can release these pictures. Recordings must be
    /// replaced by a draw first, so they alone do not keep an idle UI awake.
    pub(crate) fn needs_beat(&self) -> bool {
        self.0.waiting.borrow().iter().any(|frame| frame.receipt.is_some() || frame.held.frame.unrecorded())
    }

    /// Lets go of the frames whose receipt the GPU has completed. Never waits. Returns how
    /// many still wait: poll again on a later beat while any do, also when nothing repaints.
    pub fn poll(&self, serials: FrameSerials) -> usize {
        let mut done = self.0.finished.take();
        let left = {
            let mut waiting = self.0.waiting.borrow_mut();
            let mut next = 0;
            while next < waiting.len() {
                let frame = &mut waiting[next];
                if frame.receipt.is_none() && frame.held.frame.unrecorded() { frame.receipt = Some(serials.submitted); }
                if frame.receipt.is_some_and(|receipt| receipt <= serials.completed) {
                    frame.held.completed = true;
                    done.push(waiting.swap_remove(next));
                } else {
                    next += 1;
                }
            }
            waiting.len()
        };
        // Letting a frame go may run its decoder's code: outside the queue's borrow.
        for frame in done.drain(..) {
            frame.held.frame.retired(frame.receipt.unwrap(), serials.completed);
        }
        self.0.finished.replace(done);
        left
    }
}

/// One surface's frames: the one shown, and a count of its earlier ones the GPU has not
/// finished with.
pub struct VideoTextureRing<F: InFlight> {
    shown: Option<Held<F>>,
    queue: SurfaceRetirement<F>,
    waiting: Rc<Cell<usize>>,
    behind: usize,
    held_back: bool,
}

impl<F: InFlight> VideoTextureRing<F> {
    /// A ring that takes no new frame while `behind` of its frames wait for the GPU.
    pub fn new(queue: &SurfaceRetirement<F>, behind: usize) -> Self {
        Self { shown: None, queue: queue.clone(), waiting: Rc::default(), behind: behind.max(1), held_back: false }
    }

    /// Whether the surface may show another frame.
    pub fn admits(&mut self, serials: FrameSerials) -> bool {
        if self.waiting.get() >= self.behind { self.queue.poll(serials); }
        let behind = self.waiting.get() >= self.behind;
        if behind != std::mem::replace(&mut self.held_back, behind) {
            if behind {
                makepad_widgets::log!("web renderer: the GPU has not completed the frames of {} surface pictures; the surface keeps its picture until it does", self.waiting.get());
            } else {
                makepad_widgets::log!("web renderer: the GPU caught up; the surface shows new pictures again");
            }
        }
        !behind
    }

    /// Shows `frame` in place of the one shown. `Err` hands it back untouched: the GPU is
    /// behind on this surface's earlier frames, and the one shown stays.
    pub fn show(&mut self, frame: F, serials: FrameSerials) -> Result<(), F> {
        if !self.admits(serials) { return Err(frame); }
        self.put(frame);
        Ok(())
    }

    fn put(&mut self, frame: F) {
        self.clear();
        let ledger = self.queue.0.ledger.clone();
        ledger.taken.set(ledger.taken.get() + 1);
        ledger.shown.set(ledger.shown.get() + 1);
        self.shown = Some(Held { frame, drawn: false, completed: false, ledger, video: None });
    }

    fn put_on_surface(&mut self, frame: F, surface: ExternalSurfaceId, counters: &Rc<SurfaceCounters>) {
        self.put(frame);
        if matches!(surface, ExternalSurfaceId::Video(_)) {
            let held = self.shown.as_mut().unwrap();
            held.video = Some(VideoCharge::new(counters, held.frame.video_coded_bytes()));
        }
    }

    pub fn shown(&self) -> Option<&F> {
        self.shown.as_ref().map(|held| &held.frame)
    }

    /// The shown frame's memory was drawn again: `frame` describes it from now on. The
    /// description before comes back; `None` (and `frame` is dropped) when nothing is shown.
    fn redrawn(&mut self, frame: F) -> Option<F> {
        Some(std::mem::replace(&mut self.shown.as_mut()?.frame, frame))
    }

    /// A recording samples the shown frame: frames submitted from now on may read it.
    pub fn mark_drawn(&mut self) {
        if let Some(held) = &mut self.shown { held.drawn = held.frame.needs_receipt(); }
    }

    /// The shown frame leaves the surface. One no recording sampled is let go at once; any
    /// other waits for the GPU.
    pub fn clear(&mut self) {
        let Some(held) = self.shown.take() else { return };
        let ledger = &self.queue.0.ledger;
        ledger.shown.set(ledger.shown.get() - 1);
        if !held.drawn { return; }
        self.queue.0.waiting.borrow_mut().push(Waiting { held, receipt: None, _surface: Counted::new(&self.waiting) });
    }

    /// This surface's frames that wait for the GPU.
    pub fn waiting(&self) -> usize {
        self.waiting.get()
    }
}

impl<F: InFlight> Drop for VideoTextureRing<F> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A placement as its channel authenticated it. None of it is taken from a scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacementAuth<'a> {
    pub process_incarnation: u64,
    pub browser_context: u64,
    pub placement_id: u64,
    pub doc_incarnation: u64,
    pub origin: &'a str,
}

/// One frame of a surface: its picture, and the registry's names for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leased<P> {
    /// The frame or content revision.
    pub resource_gen: u64,
    pub lease: SurfaceLeaseToken,
    pub picture: P,
}

impl<P: InFlight> InFlight for Leased<P> {
    fn video_coded_bytes(&self) -> Option<u64> { self.picture.video_coded_bytes() }

    fn unrecorded(&self) -> bool {
        self.picture.unrecorded()
    }

    fn retired(&self, receipt: u64, completed: u64) {
        self.picture.retired(receipt, completed);
    }
}

/// Why a frame was handed back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishRefused {
    /// The registry does not take it: no such surface, or a revision that goes back.
    Denied(SurfaceDenied),
    /// The GPU is behind on the surface's earlier frames: the one shown stays.
    Backpressure,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceTableStats {
    pub resolutions: u64,
    /// Uses that resolved to nothing: an unknown, foreign, stale or revoked surface.
    pub unauthorized_resolutions: u64,
    pub published: u64,
    pub backpressured: u64,
    pub refused_publishes: u64,
    /// Shown pictures and those still waiting for a GPU receipt.
    pub video_pictures: u64,
    pub peak_video_pictures: u64,
    /// Unpadded bytes of known coded layouts, excluding opaque external textures.
    pub video_coded_bytes: u64,
    pub peak_video_coded_bytes: u64,
    pub video_unknown_size: u64,
    /// Imported pictures, counting a pair of planes once.
    pub video_gpu_imports: u64,
    /// Uploaded pictures, including successful RGBA fallbacks.
    pub video_cpu_uploads: u64,
    pub video_deferred: u64,
    /// Renderer calls to FrameLease::read_rgba8, including failed attempts.
    pub video_readback_requests: u64,
    /// Unusable inputs only. Backpressure leaves the picture due instead.
    pub video_rejected: u64,
}

#[derive(Default)]
pub(crate) struct SurfaceCounters(Cell<SurfaceTableStats>);

impl SurfaceCounters {
    fn update(&self, change: impl FnOnce(&mut SurfaceTableStats)) {
        let mut stats = self.0.get();
        change(&mut stats);
        self.0.set(stats);
    }

    pub(crate) fn video_transfer(&self, textures: &WebVideoTextures) {
        self.update(|s| match textures {
            WebVideoTextures::BiplanarGpu { .. } | WebVideoTextures::ExternalGpu { .. } => s.video_gpu_imports += 1,
            WebVideoTextures::TightNv12 { .. } | WebVideoTextures::Rgba { .. } => s.video_cpu_uploads += 1,
            WebVideoTextures::Deferred { .. } => s.video_deferred += 1,
        });
    }

    pub(crate) fn request_readback(&self) {
        self.update(|s| s.video_readback_requests += 1);
    }

    pub(crate) fn reject_video(&self) {
        self.update(|s| s.video_rejected += 1);
    }
}

/// Follow a picture into the Cx retirement queue, even after its table closes.
struct VideoCharge {
    counters: Rc<SurfaceCounters>,
    bytes: Option<u64>,
}

impl VideoCharge {
    fn new(counters: &Rc<SurfaceCounters>, bytes: Option<u64>) -> Self {
        counters.update(|stats| {
            stats.video_pictures += 1;
            stats.video_coded_bytes += bytes.unwrap_or_default();
            stats.video_unknown_size += u64::from(bytes.is_none());
            stats.peak_video_pictures = stats.peak_video_pictures.max(stats.video_pictures);
            stats.peak_video_coded_bytes = stats.peak_video_coded_bytes.max(stats.video_coded_bytes);
        });
        Self { counters: counters.clone(), bytes }
    }
}

impl Drop for VideoCharge {
    fn drop(&mut self) {
        self.counters.update(|stats| {
            stats.video_pictures -= 1;
            stats.video_coded_bytes -= self.bytes.unwrap_or_default();
            stats.video_unknown_size -= u64::from(self.bytes.is_none());
        });
    }
}

/// The authority for a table's pictures. Only a brokered table accepts surface grants.
pub trait SurfaceDomain<P: InFlight> {
    type Frame: InFlight;
    type Owner;
}

pub struct Brokered {
    registry: Arc<dyn GpuSurfaceRegistry>,
    denials: HashMap<SurfaceDenied, u64>,
}

impl<P: InFlight> SurfaceDomain<P> for Brokered {
    type Frame = Leased<P>;
    // Process, placement and document.
    type Owner = (u64, u64, u64);
}

pub(crate) struct Owned;

impl<P: InFlight> SurfaceDomain<P> for Owned {
    type Frame = P;
    type Owner = ();
}

struct Surface<P: InFlight, D: SurfaceDomain<P>> {
    owner: D::Owner,
    ring: VideoTextureRing<D::Frame>,
}

/// The surfaces a compositor may draw, by the ids its scenes name them with.
pub struct SurfaceTable<P: InFlight, D: SurfaceDomain<P> = Brokered> {
    domain: D,
    retirement: SurfaceRetirement<D::Frame>,
    surfaces: HashMap<ExternalSurfaceId, Surface<P, D>>,
    stats: Rc<SurfaceCounters>,
}

impl<P: InFlight, D: SurfaceDomain<P>> SurfaceTable<P, D> {
    fn in_domain(domain: D, retirement: &SurfaceRetirement<D::Frame>) -> Self {
        Self { domain, retirement: retirement.clone(), surfaces: HashMap::new(), stats: Rc::default() }
    }

    pub fn retirement(&self) -> &SurfaceRetirement<D::Frame> {
        &self.retirement
    }

    pub fn len(&self) -> usize {
        self.surfaces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }

    pub fn stats(&self) -> SurfaceTableStats {
        self.stats.0.get()
    }

    /// The GPU device was lost: every frame shown was the lost device's and leaves. The
    /// grants stand; each surface shows again with its next frame.
    pub fn device_lost(&mut self) {
        for entry in self.surfaces.values_mut() { entry.ring.clear(); }
    }

    /// Lets go of the frames the GPU has finished with; how many still wait.
    pub fn poll(&self, serials: FrameSerials) -> usize {
        self.retirement.poll(serials)
    }
}

impl<P: InFlight> SurfaceTable<P> {
    pub fn new(registry: Arc<dyn GpuSurfaceRegistry>, retirement: &SurfaceRetirement<Leased<P>>) -> Self {
        Self::in_domain(Brokered { registry, denials: HashMap::new() }, retirement)
    }

    pub fn registry(&self) -> &Arc<dyn GpuSurfaceRegistry> {
        &self.domain.registry
    }

    /// How many uses were refused for `reason`.
    pub fn denied(&self, reason: SurfaceDenied) -> u64 {
        self.domain.denials.get(&reason).copied().unwrap_or(0)
    }

    /// The host lets a site use `surface` as `grant` says. A surface made anew under an id
    /// takes the place of the one before, whose frame leaves.
    pub fn open(&mut self, surface: ExternalSurfaceId, grant: SurfaceGrant) {
        let entry = Surface {
            owner: (grant.process_incarnation, grant.placement_id, grant.doc_incarnation),
            ring: VideoTextureRing::new(&self.retirement, FRAMES_BEHIND),
        };
        self.domain.registry.grant(surface, grant);
        self.surfaces.insert(surface, entry);
    }

    /// `surface` shows `frame` from now on. `Err` hands the frame back, with nothing changed.
    pub fn publish(&mut self, surface: ExternalSurfaceId, frame: Leased<P>, serials: FrameSerials) -> Result<(), (PublishRefused, Leased<P>)> {
        let Some(entry) = self.surfaces.get_mut(&surface) else {
            self.stats.update(|s| s.refused_publishes += 1);
            return Err((PublishRefused::Denied(SurfaceDenied::UnknownSurface), frame));
        };
        // Under the lease already shown it is the same memory, drawn again: nothing leaves.
        let same = entry.ring.shown().is_some_and(|shown| shown.lease == frame.lease);
        if !same && !entry.ring.admits(serials) {
            self.stats.update(|s| s.backpressured += 1);
            return Err((PublishRefused::Backpressure, frame));
        }
        if let Err(denied) = self.domain.registry.publish(surface, frame.resource_gen, Some(frame.lease)) {
            self.stats.update(|s| s.refused_publishes += 1);
            return Err((PublishRefused::Denied(denied), frame));
        }
        if same { entry.ring.redrawn(frame); } else { entry.ring.put_on_surface(frame, surface, &self.stats); }
        self.stats.update(|s| s.published += 1);
        Ok(())
    }

    /// The picture `who` may use `surface` for `op` with, its scene naming the surface at
    /// `surface_incarnation`; `None` unless every fact of the grant fits and the grant stands
    /// at the frame held here.
    pub fn resolve(&mut self, surface: ExternalSurfaceId, who: &PlacementAuth<'_>, op: SurfaceOp, surface_incarnation: u64) -> Option<&P> {
        let checked = match self.surfaces.get(&surface).map(|entry| entry.ring.shown()) {
            None => Err(SurfaceDenied::UnknownSurface),
            Some(None) => Err(SurfaceDenied::NoLiveLease),
            Some(Some(frame)) => {
                let access = SurfaceAccess {
                    process_incarnation: who.process_incarnation, browser_context: who.browser_context,
                    placement_id: who.placement_id, doc_incarnation: who.doc_incarnation, origin: who.origin, op,
                    surface_incarnation, resource_gen: frame.resource_gen,
                };
                match self.domain.registry.resolve(surface, &access) {
                    Ok(lease) if lease == frame.lease => Ok(()),
                    Ok(_) => Err(SurfaceDenied::NoLiveLease),
                    Err(denied) => Err(denied),
                }
            }
        };
        if let Err(denied) = checked {
            self.stats.update(|s| s.unauthorized_resolutions += 1);
            *self.domain.denials.entry(denied).or_default() += 1;
            return None;
        }
        self.stats.update(|s| s.resolutions += 1);
        let ring = &mut self.surfaces.get_mut(&surface)?.ring;
        ring.mark_drawn();
        ring.shown().map(|frame| &frame.picture)
    }

    /// The surface is gone: its grant ends and its frame leaves.
    pub fn close(&mut self, surface: ExternalSurfaceId) {
        self.domain.registry.revoke(surface);
        self.surfaces.remove(&surface);
    }

    /// A site process died: every surface granted to it ends at once.
    pub fn revoke_process(&mut self, process_incarnation: u64) {
        self.domain.registry.revoke_process(process_incarnation);
        self.surfaces.retain(|_, entry| entry.owner.0 != process_incarnation);
    }

    /// A document went away, with the surfaces granted to it.
    pub fn revoke_document(&mut self, placement_id: u64, doc_incarnation: u64) {
        self.domain.registry.revoke_document(placement_id, doc_incarnation);
        self.surfaces.retain(|_, entry| (entry.owner.1, entry.owner.2) != (placement_id, doc_incarnation));
    }
}

impl<P: InFlight> SurfaceTable<P, Owned> {
    pub(crate) fn for_document(queue: &SurfaceRetirement<P>) -> Self {
        Self::in_domain(Owned, queue)
    }

    pub(crate) fn admits(&mut self, cx: &mut Cx, id: ExternalSurfaceId) -> bool {
        let Some(entry) = self.surfaces.get_mut(&id) else { return true };
        if (entry.ring.waiting() < FRAMES_BEHIND && !entry.ring.held_back)
            || entry.ring.admits(FrameSerials::of(cx)) { return true; }
        self.stats.update(|s| s.backpressured += 1);
        false
    }

    /// After admission, import the picture and replace the old one, on the same thread.
    pub(crate) fn put(&mut self, id: ExternalSurfaceId, frame: P) {
        let entry = self.surfaces.entry(id).or_insert_with(|| Surface {
            owner: (), ring: VideoTextureRing::new(&self.retirement, FRAMES_BEHIND),
        });
        entry.ring.put_on_surface(frame, id, &self.stats);
        self.stats.update(|s| s.published += 1);
    }

    pub(crate) fn shown(&self, id: ExternalSurfaceId) -> Option<&P> {
        self.surfaces.get(&id)?.ring.shown()
    }

    pub(crate) fn counters(&self) -> &SurfaceCounters { &self.stats }

    pub(crate) fn shown_mut(&mut self, id: ExternalSurfaceId) -> Option<(&mut P, &SurfaceCounters)> {
        Some((&mut self.surfaces.get_mut(&id)?.ring.shown.as_mut()?.frame, &self.stats))
    }

    pub(crate) fn mark_drawn(&mut self, id: ExternalSurfaceId) {
        if let Some(entry) = self.surfaces.get_mut(&id) {
            entry.ring.mark_drawn();
            self.stats.update(|s| s.resolutions += 1);
        }
    }

    /// A temporary replacement by an upload or hidden source must not
    /// start a new waiting count for reads already in flight.
    pub(crate) fn hide(&mut self, id: ExternalSurfaceId) {
        if let Some(entry) = self.surfaces.get_mut(&id) { entry.ring.clear(); }
    }

    pub(crate) fn remove(&mut self, id: ExternalSurfaceId) {
        self.surfaces.remove(&id);
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.surfaces.shrink_to_fit();
    }
}

/// What a host surface shows, on the GPU. The table's frame is the only handle to its
/// textures outside the recordings that sample them.
#[derive(Clone, Debug)]
pub enum SurfacePicture {
    Video(WebVideoFrame),
    Canvas(WebCanvasFrame),
    /// A canvas's or a GPU context's frame, or a child document's composited picture.
    Texture(WebTexture),
}

impl InFlight for SurfacePicture {
    fn video_coded_bytes(&self) -> Option<u64> {
        use crate::wt::media::{VideoFrameBacking, VideoPixelLayout};
        let Self::Video(frame) = self else { return None };
        let (w, h) = (u64::from(frame.width), u64::from(frame.height));
        let full = match &frame.textures {
            WebVideoTextures::Rgba { .. } => return Some(w * h * 4),
            WebVideoTextures::TightNv12 { .. } => return Some(w * u64::from(Texture::nv12_rows(frame.height))),
            WebVideoTextures::BiplanarGpu { full_chroma, .. } => *full_chroma,
            WebVideoTextures::ExternalGpu { .. } => return None,
            WebVideoTextures::Deferred { backing } => match (backing, frame.layout) {
                (_, VideoPixelLayout::CpuRgba8) => return Some(w * h * 4),
                (_, VideoPixelLayout::CpuNv12) => return Some(w * u64::from(Texture::nv12_rows(frame.height))),
                (_, VideoPixelLayout::GpuExternalVideo) => return None,
                (VideoFrameBacking::GpuHandle { full_chroma, .. }, _) => *full_chroma,
                _ => return None,
            },
        };
        let chroma = if full { w * h } else { w.div_ceil(2) * h.div_ceil(2) };
        let sample = if frame.layout == VideoPixelLayout::GpuBiplanarP010 { 2 } else { 1 };
        Some((w * h + 2 * chroma) * sample)
    }

    fn needs_receipt(&self) -> bool {
        match self {
            Self::Canvas(frame) => frame.import.is_some(),
            Self::Video(frame) => matches!(frame.textures, WebVideoTextures::BiplanarGpu { .. } | WebVideoTextures::ExternalGpu { .. }),
            Self::Texture(_) => true,
        }
    }

    fn unrecorded(&self) -> bool {
        let textures: [Option<&Texture>; 2] = match self {
            Self::Texture(picture) => [Some(&picture.texture), None],
            // A cached import holds exactly one texture reference until eviction.
            // The ring itself holds one. Every other reader must disappear first.
            Self::Canvas(frame) => return frame.import.as_ref().is_none_or(|cached| {
                frame.image.texture.readers() == 1 + usize::from(cached.strong_count() != 0)
            }),
            Self::Video(frame) => match &frame.textures {
                WebVideoTextures::BiplanarGpu { y, uv, .. } => [Some(y), Some(uv)],
                WebVideoTextures::ExternalGpu { tex } => [Some(tex), None],
                // The GPU reads a copy in an upload texture. The decoder's original memory
                // is no part of it and the same texture may show many successive pictures.
                WebVideoTextures::TightNv12 { .. } | WebVideoTextures::Rgba { .. } | WebVideoTextures::Deferred { .. } => return true,
            },
        };
        textures.into_iter().flatten().all(|texture| texture.readers() == 1)
    }

    fn retired(&self, receipt: u64, completed: u64) {
        if receipt == 0 { return; }
        match self {
            Self::Video(frame) => {
                if let Some(lease) = &frame.lease { lease.record_gpu_read_fence(receipt); }
            }
            Self::Canvas(frame) => {
                if let Some(lease) = &frame.lease {
                    lease.record_submitted_read(crate::wt::GpuFenceToken(receipt));
                    lease.on_fence_complete(crate::wt::GpuFenceToken(completed));
                }
            }
            Self::Texture(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wt::gpu_surface::{SurfaceOps, SurfaceSlotId};
    use crate::wt::{CanvasHandle, GpuSurfaceId, SurfaceId, VideoHandle};
    use std::sync::Mutex;

    /// A picture that tells when it is let go, and whether recordings name it.
    struct Pic {
        id: u32,
        recorded: Rc<Cell<bool>>,
        gone: Rc<RefCell<Vec<u32>>>,
    }

    impl InFlight for Pic {
        fn unrecorded(&self) -> bool {
            !self.recorded.get()
        }
    }

    impl Drop for Pic {
        fn drop(&mut self) {
            self.gone.borrow_mut().push(self.id);
        }
    }

    #[derive(Default)]
    struct Pics {
        recorded: Rc<Cell<bool>>,
        gone: Rc<RefCell<Vec<u32>>>,
    }

    impl Pics {
        fn pic(&self, id: u32) -> Pic {
            Pic { id, recorded: self.recorded.clone(), gone: self.gone.clone() }
        }

        fn frame(&self, id: u32) -> Leased<Pic> {
            Leased { resource_gen: u64::from(id), lease: lease(u64::from(id)), picture: self.pic(id) }
        }

        fn gone(&self) -> Vec<u32> {
            let mut gone = self.gone.borrow().clone();
            gone.sort_unstable();
            gone
        }
    }

    fn at(submitted: u64, completed: u64) -> FrameSerials {
        FrameSerials { submitted, completed }
    }

    fn lease(frame_seq: u64) -> SurfaceLeaseToken {
        SurfaceLeaseToken {
            context_id: 1, process_incarnation: 7,
            slot: SurfaceSlotId { surface_id: GpuSurfaceId(4), surface_incarnation: 5, slot_index: (frame_seq % 3) as u16 },
            frame_seq, backing_alloc: 70 + frame_seq,
        }
    }

    /// The registry's contract with nothing behind it: grants checked by [`SurfaceGrant::verify`].
    #[derive(Default)]
    struct Grants(Mutex<HashMap<ExternalSurfaceId, SurfaceGrant>>);

    impl GpuSurfaceRegistry for Grants {
        fn grant(&self, surface: ExternalSurfaceId, grant: SurfaceGrant) {
            self.0.lock().unwrap().insert(surface, grant);
        }
        fn publish(&self, surface: ExternalSurfaceId, resource_gen: u64, lease: Option<SurfaceLeaseToken>) -> Result<(), SurfaceDenied> {
            let mut grants = self.0.lock().unwrap();
            let grant = grants.get_mut(&surface).ok_or(SurfaceDenied::UnknownSurface)?;
            if resource_gen < grant.resource_gen { return Err(SurfaceDenied::ResourceGen); }
            (grant.resource_gen, grant.lease) = (resource_gen, lease);
            Ok(())
        }
        fn resolve(&self, surface: ExternalSurfaceId, access: &SurfaceAccess<'_>) -> Result<SurfaceLeaseToken, SurfaceDenied> {
            self.0.lock().unwrap().get(&surface).ok_or(SurfaceDenied::UnknownSurface)?.verify(access)
        }
        fn revoke(&self, surface: ExternalSurfaceId) {
            self.0.lock().unwrap().remove(&surface);
        }
        fn revoke_process(&self, process_incarnation: u64) {
            self.0.lock().unwrap().retain(|_, grant| grant.process_incarnation != process_incarnation);
        }
        fn revoke_document(&self, placement_id: u64, doc_incarnation: u64) {
            self.0.lock().unwrap().retain(|_, grant| (grant.placement_id, grant.doc_incarnation) != (placement_id, doc_incarnation));
        }
    }

    const ORIGIN: &str = "https://a.test";
    const SITE: PlacementAuth<'static> = PlacementAuth { process_incarnation: 7, browser_context: 1, placement_id: 30, doc_incarnation: 2, origin: ORIGIN };
    const VIDEO: ExternalSurfaceId = ExternalSurfaceId::Video(VideoHandle(11));
    const CANVAS: ExternalSurfaceId = ExternalSurfaceId::Canvas(CanvasHandle(12));
    const CHILD: ExternalSurfaceId = ExternalSurfaceId::Embedded(SurfaceId(13));

    fn grant(process_incarnation: u64, doc_incarnation: u64) -> SurfaceGrant {
        SurfaceGrant {
            process_incarnation, browser_context: 1, placement_id: 30, doc_incarnation, origin: ORIGIN.into(),
            ops: SurfaceOps { present: true, sample: true, readback: false }, surface_incarnation: 5, resource_gen: 0, lease: None,
        }
    }

    fn table(retirement: &SurfaceRetirement<Leased<Pic>>) -> (SurfaceTable<Pic>, Arc<Grants>) {
        let grants = Arc::new(Grants::default());
        (SurfaceTable::new(grants.clone(), retirement), grants)
    }

    #[test]
    fn surface_table_hands_a_picture_only_to_the_use_its_grant_covers() {
        let (pics, retirement) = (Pics::default(), SurfaceRetirement::default());
        let (mut table, grants) = table(&retirement);
        table.open(VIDEO, grant(7, 2));
        assert_eq!(table.resolve(VIDEO, &SITE, SurfaceOp::Present, 5).map(|pic| pic.id), None, "no frame yet");
        assert_eq!(table.denied(SurfaceDenied::NoLiveLease), 1);
        assert!(table.publish(VIDEO, pics.frame(12), at(0, 0)).is_ok());
        let shows = |table: &mut SurfaceTable<Pic>, who: &PlacementAuth<'_>, op, incarnation| table.resolve(VIDEO, who, op, incarnation).map(|pic| pic.id);
        assert_eq!(shows(&mut table, &SITE, SurfaceOp::Present, 5), Some(12));
        assert_eq!(shows(&mut table, &SITE, SurfaceOp::Sample, 5), Some(12));

        use SurfaceDenied::*;
        let refused = [
            (PlacementAuth { process_incarnation: 8, ..SITE }, SurfaceOp::Present, 5, Process),
            (PlacementAuth { browser_context: 2, ..SITE }, SurfaceOp::Present, 5, BrowserContext),
            (PlacementAuth { placement_id: 31, ..SITE }, SurfaceOp::Present, 5, Placement),
            (PlacementAuth { doc_incarnation: 3, ..SITE }, SurfaceOp::Present, 5, Placement),
            (PlacementAuth { origin: "https://b.test", ..SITE }, SurfaceOp::Present, 5, Origin),
            (PlacementAuth { origin: "null", ..SITE }, SurfaceOp::Present, 5, Origin),
            (SITE, SurfaceOp::Readback, 5, Op),
            (SITE, SurfaceOp::Present, 4, SurfaceIncarnation),
        ];
        for (who, op, incarnation, why) in refused {
            let before = table.denied(why);
            assert_eq!(shows(&mut table, &who, op, incarnation), None, "{who:?} {op:?} {incarnation}");
            assert_eq!(table.denied(why), before + 1, "{why:?}");
        }
        // An id nobody issued, and the same number under another kind of surface.
        assert!(table.resolve(ExternalSurfaceId::Video(VideoHandle(99)), &SITE, SurfaceOp::Present, 5).is_none());
        assert!(table.resolve(ExternalSurfaceId::Canvas(CanvasHandle(11)), &SITE, SurfaceOp::Present, 5).is_none());
        assert_eq!(table.denied(UnknownSurface), 2);
        // The grant moved on to a frame the table does not hold: the held one is stale.
        grants.publish(VIDEO, 13, Some(lease(13))).expect("the registry takes the revision");
        assert_eq!(shows(&mut table, &SITE, SurfaceOp::Present, 5), None);
        assert_eq!(table.denied(ResourceGen), 1);
        // A frame of an older revision is handed back; the newer one brings them in step.
        let (why, old) = table.publish(VIDEO, pics.frame(9), at(0, 0)).unwrap_err();
        assert_eq!((why, old.picture.id), (PublishRefused::Denied(ResourceGen), 9));
        assert!(table.publish(VIDEO, pics.frame(13), at(0, 0)).is_ok());
        assert_eq!(shows(&mut table, &SITE, SurfaceOp::Present, 5), Some(13));

        let stats = table.stats();
        assert_eq!((stats.resolutions, stats.unauthorized_resolutions, stats.published, stats.refused_publishes), (3, 12, 2, 1));
    }

    #[test]
    fn surface_table_revocation_ends_every_use_at_once() {
        let (pics, retirement) = (Pics::default(), SurfaceRetirement::default());
        let (mut table, _) = table(&retirement);
        table.open(VIDEO, grant(7, 2));
        table.open(CANVAS, grant(7, 3));
        table.open(CHILD, grant(8, 2));
        for (surface, id) in [(VIDEO, 1), (CANVAS, 2), (CHILD, 3)] {
            assert!(table.publish(surface, pics.frame(id), at(0, 0)).is_ok());
        }
        let other_doc = PlacementAuth { doc_incarnation: 3, ..SITE };
        let other_process = PlacementAuth { process_incarnation: 8, ..SITE };
        assert_eq!(table.resolve(CANVAS, &other_doc, SurfaceOp::Present, 5).map(|pic| pic.id), Some(2));
        assert_eq!(table.resolve(CHILD, &other_process, SurfaceOp::Present, 5).map(|pic| pic.id), Some(3));
        // A document of the same process cannot use its sibling's surface.
        assert!(table.resolve(CANVAS, &SITE, SurfaceOp::Present, 5).is_none());

        table.revoke_document(30, 3);
        assert!(table.resolve(CANVAS, &other_doc, SurfaceOp::Present, 5).is_none());
        table.revoke_process(8);
        assert!(table.resolve(CHILD, &other_process, SurfaceOp::Present, 5).is_none());
        // A frame the dead process still had on its way is handed back.
        let (why, late) = table.publish(CHILD, pics.frame(4), at(0, 0)).unwrap_err();
        assert_eq!((why, late.picture.id), (PublishRefused::Denied(SurfaceDenied::UnknownSurface), 4));
        drop(late);
        assert!(table.resolve(VIDEO, &SITE, SurfaceOp::Present, 5).is_some(), "the surface of the live document stands");
        table.close(VIDEO);
        assert!(table.resolve(VIDEO, &SITE, SurfaceOp::Present, 5).is_none());
        assert_eq!((table.len(), table.stats().unauthorized_resolutions), (0, 4));

        // The pictures that were drawn wait for the GPU; the one never used went at once.
        assert_eq!((pics.gone(), retirement.waiting()), (vec![4], 3));
        assert_eq!(table.poll(at(5, 4)), 3, "stamped at serial 5, which the GPU has not completed");
        assert_eq!(table.poll(at(6, 5)), 0);
        assert_eq!(pics.gone(), [1, 2, 3, 4]);
        let stats = retirement.stats();
        assert_eq!((stats.taken, stats.returned, stats.forced_evictions, stats.leaked_leases), (3, 3, 0, 0));
    }

    #[test]
    fn video_ring_lets_a_frame_go_only_after_the_gpu_completed_what_could_read_it() {
        let (pics, queue) = (Pics::default(), SurfaceRetirement::default());
        let mut ring = VideoTextureRing::new(&queue, FRAMES_BEHIND);
        assert!(ring.show(pics.pic(1), at(0, 0)).is_ok());
        // Never sampled: no frame can read it, so the next picture frees it at once.
        assert!(ring.show(pics.pic(2), at(0, 0)).is_ok());
        assert_eq!((pics.gone(), queue.waiting()), (vec![1], 0));

        ring.mark_drawn();
        pics.recorded.set(true);
        assert!(ring.show(pics.pic(3), at(10, 9)).is_ok());
        assert_eq!((ring.shown().map(|pic| pic.id), ring.waiting()), (Some(3), 1));
        // A recording still names it: frames not yet submitted may read it. No stamp.
        assert_eq!(queue.poll(at(50, 50)), 1);
        assert!(!queue.needs_beat(), "a live recording must not keep an idle window awake");
        // The recording is gone at serial 52: the frames up to 52 may have read it.
        pics.recorded.set(false);
        assert!(queue.needs_beat(), "the first receipt must be collected");
        assert_eq!(queue.poll(at(52, 50)), 1);
        assert!(queue.needs_beat(), "waiting for a submitted read");
        assert_eq!(queue.poll(at(60, 51)), 1, "later submissions do not move the stamp, and 51 is not 52");
        assert_eq!(pics.gone(), [1]);
        assert_eq!(queue.poll(at(60, 52)), 0);
        assert!(!queue.needs_beat(), "idle after the last GPU receipt");
        assert_eq!((pics.gone(), ring.waiting()), (vec![1, 2], 0));

        let stats = queue.stats();
        assert_eq!((stats.taken, stats.returned, stats.shown, stats.forced_evictions, stats.leaked_leases), (3, 2, 1, 0, 0));
    }

    #[test]
    fn video_ring_keeps_its_picture_while_the_gpu_is_behind_and_evicts_nothing() {
        let (pics, queue) = (Pics::default(), SurfaceRetirement::default());
        let mut ring = VideoTextureRing::new(&queue, 2);
        // The GPU is stalled at serial 0 while pictures keep coming.
        for id in 1..=3 {
            assert!(ring.show(pics.pic(id), at(u64::from(id), 0)).is_ok());
            ring.mark_drawn();
        }
        assert_eq!(ring.waiting(), 2);
        for id in 4..=9 {
            let back = ring.show(pics.pic(id), at(u64::from(id), 0)).unwrap_err();
            assert_eq!(back.id, id, "handed back untouched");
        }
        assert_eq!((ring.shown().map(|pic| pic.id), ring.waiting(), queue.waiting()), (Some(3), 2, 2));
        assert_eq!(pics.gone(), [4, 5, 6, 7, 8, 9], "only what was handed back is gone");
        // The GPU catches up: the surface takes pictures again.
        assert!(ring.show(pics.pic(10), at(20, 20)).is_ok());
        assert_eq!((pics.gone(), ring.waiting()), ((1..=9).filter(|id| *id != 3).collect::<Vec<_>>(), 1));
        assert_eq!(queue.stats().forced_evictions, 0);
    }

    #[test]
    fn surface_table_teardown_with_work_pending_leaks_and_forces_nothing() {
        let (pics, retirement) = (Pics::default(), SurfaceRetirement::default());
        let drawn = |table: &mut SurfaceTable<Pic>, surface, id| {
            assert!(table.publish(surface, pics.frame(id), at(u64::from(id), 0)).is_ok());
            assert!(table.resolve(surface, &SITE, SurfaceOp::Present, 5).is_some());
        };
        // A window closes with frames on the GPU: its table goes, the frames wait.
        let (mut window, _) = table(&retirement);
        window.open(VIDEO, grant(7, 2));
        window.open(CANVAS, grant(7, 2));
        drawn(&mut window, VIDEO, 1);
        drawn(&mut window, VIDEO, 2);
        drawn(&mut window, CANVAS, 3);
        drop(window);
        assert_eq!((pics.gone(), retirement.waiting()), (Vec::new(), 3));

        // The device is lost under another table: its shown frames leave, its grants stand.
        let (mut other, _) = table(&retirement);
        other.open(VIDEO, grant(7, 2));
        drawn(&mut other, VIDEO, 4);
        other.device_lost();
        assert!(other.resolve(VIDEO, &SITE, SurfaceOp::Present, 5).is_none());
        assert_eq!(retirement.waiting(), 4);
        drawn(&mut other, VIDEO, 5);
        // The GPU stalls: polling releases nothing, however often.
        for _ in 0..3 {
            assert_eq!(retirement.poll(at(9, 0)), 4);
        }
        assert_eq!(pics.gone(), Vec::<u32>::new());
        // The reset completes every frame the lost device dropped.
        assert_eq!(retirement.poll(at(9, 9)), 0);
        assert_eq!(pics.gone(), [1, 2, 3, 4]);
        // The process dies with a frame shown and drawn.
        other.revoke_process(7);
        assert_eq!(retirement.poll(at(12, 9)), 1);
        assert_eq!(retirement.poll(at(12, 12)), 0);
        let stats = retirement.stats();
        assert_eq!(stats, RetirementStats { taken: 5, returned: 5, shown: 0, waiting: 0, forced_evictions: 0, leaked_leases: 0 });
    }

    #[test]
    fn surface_table_a_picture_drawn_again_in_place_retires_nothing() {
        let (pics, retirement) = (Pics::default(), SurfaceRetirement::default());
        let (mut table, _) = table(&retirement);
        table.open(CHILD, grant(7, 2));
        // A child document's kept target: one lease, a new revision each time it is redrawn.
        for rev in 1..=20u32 {
            let frame = Leased { resource_gen: u64::from(rev), lease: lease(1), picture: pics.pic(rev) };
            assert!(table.publish(CHILD, frame, at(u64::from(rev), 0)).is_ok(), "revision {rev}");
            assert_eq!(table.resolve(CHILD, &SITE, SurfaceOp::Present, 5).map(|pic| pic.id), Some(rev));
        }
        assert_eq!((retirement.waiting(), table.stats().backpressured), (0, 0));
        assert_eq!(retirement.stats().taken, 1);
    }
}
