//! One presenter for the physical heads and optional virtual desktop. The HAL may also drive
//! it inline from its GPU pump. No frame path waits for a VBlank, a copy engine or another GPU.
#![forbid(unsafe_code)]

use crate::gpu_bridge::{BridgeEndpoint, BridgeEngines, BridgeError, BridgeFrame, BridgeImage, DmaQuarantine, LinearSurface, OsGpuBridge};
use crate::gpu_exec::bridge::{BridgePixelFormat, ConsumerAccess, FLIP_STALL_NS};
use crate::gpu_exec::topology::GpuId;
use makepad_os_core::display_layout::{
    reconcile_outputs, ConnectorKind, Demotions, DisplayTopology, LiveOutput, ModeLadder, OutputDescriptor,
    OutputId, OutputMode, Placement, ReconcileAction, SliceRect, TopologyLayout, VirtualDisplay, Working, MAX_OUTPUTS,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HPD_INTERVAL_NS: u64 = 500_000_000;

/// The display-engine address is a GGTT offset on Intel. The copy-engine address of the
/// same allocation lives in a different address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanoutSurface {
    pub address: u64,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
    pub format: BridgePixelFormat,
    pub layout: SurfaceLayout,
}

impl ScanoutSurface {
    fn fits(self, mode: OutputMode) -> bool {
        (self.width, self.height) == (mode.width, mode.height)
            && self.width.checked_mul(self.format.bpp()).is_some_and(|n| n <= self.pitch)
    }

    fn nv_surface(self, va: u64) -> Option<Surface3d> {
        let format = crate::gpu_bridge::nv_color(self.format)?;
        Some(Surface3d {
            ptr: GpuPtr(va), w: self.width, h: self.height, pitch: self.pitch, format, layout: self.layout,
        })
    }
}

/// A flip the display engine has latched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlipStamp {
    /// When the latch was observed, on the presenter's clock: at or after the VBlank.
    pub flip_ns: u64,
    /// Hardware frame counter or latched flip sequence where only a fence is available.
    pub vblank_seq: u64,
}

/// One adapter. A busy probe leaves the previous topology intact. A release must retain
/// the previous reader until the plane is disabled or has latched a different surface.
pub trait DisplayHeadDriver {
    fn gpu_id(&self) -> GpuId;
    fn probe_outputs(&mut self) -> Option<Vec<OutputDescriptor>>;
    fn poll_hotplug(&mut self) -> bool;
    fn format(&self, _id: OutputId) -> BridgePixelFormat { BridgePixelFormat::Bgra8Unorm }
    fn supports(&self, id: OutputId, surface: ScanoutSurface) -> bool { surface.format == self.format(id) }
    fn active_mode(&self, _id: OutputId) -> Option<OutputMode> { None }
    /// An existing HAL presenter may retain the channel. Observe its latches without
    /// competing for its swapchain, cursor or firmware restore.
    fn external_latch(&mut self, _id: OutputId) -> Option<u64> { None }
    fn set_waker(&mut self, _wake: Arc<dyn Fn() + Send + Sync>) {}
    fn wakes_on_latch(&self, _id: OutputId) -> bool { false }
    fn acquire_head(&mut self, id: OutputId, mode: OutputMode) -> bool;
    fn try_flip(&mut self, id: OutputId, surface: ScanoutSurface) -> Result<bool, String>;
    /// `None` until the submitted flip is latched. `now_ns` stamps the result.
    fn poll_flip_done(&mut self, id: OutputId, now_ns: u64) -> Result<Option<FlipStamp>, String>;
    fn release_head(&mut self, id: OutputId) -> bool;
}

/// Keep an allocation alive and immutable until the presenter drops its last reference.
/// Readback, if supported, produces tightly packed rows in the surface's native format.
pub trait ScanoutBuffer: Send + Sync {
    fn pixels(&self) -> Option<Vec<u8>>;
}

#[derive(Clone)]
pub struct DisplayImage {
    pub gpu: GpuId,
    pub surface: ScanoutSurface,
    pub copy_va: u64,
    pub buffer: Arc<dyn ScanoutBuffer>,
}

impl DisplayImage {
    fn bridge_image(&self) -> Option<BridgeImage> {
        Some(match self.surface.layout {
            SurfaceLayout::Pitch => BridgeImage::Linear(LinearSurface { va: self.copy_va, pitch: self.surface.pitch }),
            SurfaceLayout::BlockLinear { .. } => BridgeImage::BlockLinear(self.surface.nv_surface(self.copy_va)?),
        })
    }
}

// The peer owns each target. A latch or asynchronous capture holds its own
// reference until the target is safe to use as a DMA destination again.
impl ScanoutBuffer for DisplayImage {
    fn pixels(&self) -> Option<Vec<u8>> { self.buffer.pixels() }
}

pub struct DirectWindow {
    pub image: DisplayImage,
    pub covers_output: bool,
    pub opaque: bool,
    pub overlay_above: bool,
}

/// The compositor supplies a finished per-head image (including any fit/letterbox).
/// Dirty rectangles are in the native-pixel composition image, before the fit.
pub struct OutputFrame {
    pub generation: u64,
    pub dirty: SliceRect,
    pub composed: DisplayImage,
    pub window: Option<DirectWindow>,
}

#[derive(Clone)]
struct Frame {
    generation: u64,
    surface: ScanoutSurface,
    buffer: Option<Arc<dyn ScanoutBuffer>>,
    read: Option<BridgeFrame>,
    direct: bool,
}

impl Frame {
    fn local(image: DisplayImage, generation: u64, direct: bool) -> Self {
        Self { generation, surface: image.surface, buffer: Some(image.buffer), read: None, direct }
    }
}

/// Borrowed until the next presenter operation. The HAL can use the address to read
/// the matching external framebuffer when it owns both sides of the swapchain.
pub struct Scanout<'a> {
    pub id: OutputId,
    pub generation: u64,
    pub surface: ScanoutSurface,
    pub direct: bool,
    frame: &'a Frame,
    peer: Option<&'a PeerOutput>,
}

impl Scanout<'_> {
    pub fn pixels(&self) -> Option<Vec<u8>> {
        let bytes = match self.frame.read {
            Some(read) => self.peer?.bridge.as_ref()?.readback(read)?,
            None => self.frame.buffer.as_ref()?.pixels()?,
        };
        let row = self.surface.width.checked_mul(self.surface.format.bpp())? as usize;
        (bytes.len() == row.checked_mul(self.surface.height as usize)?).then_some(bytes)
    }

    fn capture_job(&self) -> Option<CaptureJob> {
        let Self { id, generation, surface, .. } = *self;
        let ScanoutSurface { width, height, format, .. } = surface;
        let len = (width as usize).checked_mul(format.bpp() as usize)?.checked_mul(height as usize)?;
        let capture = move |pixels: Vec<u8>| {
            (pixels.len() == len).then_some(Capture { id, generation, width, height, format, pixels })
        };
        if let Some(read) = self.frame.read {
            let job = self.peer?.bridge.as_ref()?.readback_job(read)?;
            return Some(Box::new(move || capture(job()?)));
        }
        let buffer = self.frame.buffer.clone()?;
        Some(Box::new(move || capture(buffer.pixels()?)))
    }
}

/// A display can have a front, an armed flip, and a producer copy in flight at once.
pub struct PeerOutput {
    bridge: Option<OsGpuBridge<3>>,
    adapters: [GpuId; 2],
    producer: Box<dyn BridgeEndpoint>,
    consumer: Box<dyn BridgeEndpoint>,
    sources: Vec<(u64, DisplayImage)>,
    targets: Vec<Arc<DisplayImage>>,
    copying: Option<(BridgeFrame, usize, Option<u64>)>,
    quarantine: DmaQuarantine,
    failed: bool,
    stopped: [bool; 2],
}

impl PeerOutput {
    /// Direct scanout needs no local targets. Copy-to-local needs at least a front and
    /// a back, both pinned for the lifetime of the bridge.
    pub fn new(
        bridge: OsGpuBridge<3>, producer: Box<dyn BridgeEndpoint>, consumer: Box<dyn BridgeEndpoint>,
        targets: Vec<DisplayImage>,
    ) -> Self {
        Self {
            adapters: [bridge.producer(), bridge.consumer()], bridge: Some(bridge),
            producer, consumer, sources: Vec::with_capacity(3), targets: targets.into_iter().map(Arc::new).collect(),
            copying: None, quarantine: DmaQuarantine::default(), failed: false, stopped: [false; 2],
        }
    }

    fn accepts(&self, id: OutputId, image: &DisplayImage, driver: &dyn DisplayHeadDriver) -> bool {
        let Some(bridge) = &self.bridge else { return false };
        let layout = bridge.layout();
        let compatible = |image: &DisplayImage| {
            let s = image.surface;
            (s.width, s.height, s.format) == (layout.width, layout.height, layout.format)
                && image.bridge_image().is_some_and(|local| bridge.supports_image(image.gpu, local))
        };
        !self.failed && bridge.producer() == image.gpu && bridge.consumer().0 == id.gpu_id && compatible(image)
            && match layout.consumer_mode {
                ConsumerAccess::DirectScanout => driver.supports(id, ScanoutSurface {
                    address: 0, pitch: layout.row_pitch, width: layout.width, height: layout.height, format: layout.format, layout: SurfaceLayout::Pitch,
                }),
                ConsumerAccess::CopyToLocalVram => self.targets.len() >= 2
                    && self.targets.iter().all(|t| t.gpu == bridge.consumer() && compatible(t) && driver.supports(id, t.surface)),
                ConsumerAccess::DirectSample => false,
            }
    }

    /// The producer is serviced even when the previous flip is outstanding.
    fn service(&mut self, queued: &mut Option<(u64, DisplayImage)>, now_ns: u64, engines: &mut dyn BridgeEngines) -> Result<(), BridgeError> {
        if queued.is_none() && self.sources.is_empty() { return Ok(()) }
        let Some(bridge) = &mut self.bridge else { return Ok(()) };
        let mut result = Ok(());
        self.producer.visit_with(engines, &mut |gpu| {
            result = bridge.poll(gpu, now_ns);
            self.sources.retain(|(generation, _)| !bridge.producer_done(*generation));
            if result.is_err() { return }
            if let Some((generation, image)) = queued {
                let src = image.bridge_image().expect("validated producer layout");
                match bridge.try_submit(gpu, src, *generation, now_ns) {
                    Ok(true) => self.sources.push(queued.take().unwrap()),
                    Ok(false) => {}
                    Err(err) => result = Err(err),
                }
            }
        });
        result
    }

    fn ready(&mut self, front: Option<&Frame>, now_ns: u64, engines: &mut dyn BridgeEngines) -> Result<Option<Frame>, BridgeError> {
        let Some(bridge) = &mut self.bridge else { return Ok(None) };
        let layout = bridge.layout();
        if layout.consumer_mode == ConsumerAccess::DirectScanout {
            return Ok(bridge.try_acquire_read(now_ns).map(|read| Frame {
                generation: read.generation, buffer: None, read: Some(read), direct: false,
                surface: ScanoutSurface {
                    address: read.surface.va, pitch: read.surface.pitch,
                    width: layout.width, height: layout.height, format: layout.format, layout: SurfaceLayout::Pitch,
                },
            }));
        }
        if self.copying.is_none() {
            let Some(index) = self.targets.iter().position(|t| {
                Arc::strong_count(t) == 1 && front.is_none_or(|f| f.surface.address != t.surface.address)
            }) else { return Ok(None) };
            let Some(read) = bridge.try_acquire_read(now_ns) else { return Ok(None) };
            self.copying = Some((read, index, None));
        }
        let (read, index, fence) = self.copying.as_mut().unwrap();
        let dst = &self.targets[*index];
        let mut done = false;
        let mut result = Ok(());
        self.consumer.visit_with(engines, &mut |gpu| {
            if let Some(seq) = *fence {
                done = bridge.poll_copy(gpu, seq);
            } else {
                let target = dst.bridge_image().expect("validated consumer layout");
                match bridge.try_copy_to_local(gpu, *read, target) {
                    Ok(submitted) => *fence = submitted,
                    Err(err) => result = Err(err),
                }
            }
        });
        result?;
        if !done { return Ok(None) }
        let frame = Frame {
            generation: read.generation, surface: dst.surface, buffer: Some(dst.clone()), read: None, direct: false,
        };
        bridge.release(read.read_seq);
        self.copying = None;
        Ok(Some(frame))
    }

    fn release(&mut self, frame: Frame) {
        if let (Some(read), Some(bridge)) = (frame.read, &mut self.bridge) {
            bridge.release(read.read_seq);
        }
    }

    fn device_stopped(&mut self, id: GpuId) {
        for (i, &gpu) in self.adapters.iter().enumerate() {
            if gpu == id {
                self.stopped[i] = true;
                self.failed = true;
            }
        }
        self.quarantine.device_stopped(id);
    }

    /// Called only after scanout has let go. Source and local targets stay pinned
    /// through both DMA fences, including when a hot-unplug races a copy.
    fn retire(&mut self, now_ns: u64, engines: &mut dyn BridgeEngines) -> bool {
        if let Some(bridge) = &mut self.bridge {
            if !self.stopped[0] && !self.sources.is_empty() {
                self.producer.visit_with(engines, &mut |gpu| {
                    let _ = bridge.poll(gpu, now_ns);
                    self.sources.retain(|(generation, _)| !bridge.producer_done(*generation));
                });
                if !self.sources.is_empty() { return false }
            }
            if let Some((_, _, Some(seq))) = self.copying.filter(|_| !self.stopped[1]) {
                let mut done = false;
                self.consumer.visit_with(engines, &mut |gpu| done = bridge.poll_copy(gpu, seq));
                if !done { return false }
            }
            if let Some((read, _, _)) = self.copying.take() { bridge.release(read.read_seq); }
            self.bridge.take().unwrap().detach(&mut self.quarantine);
            for (gpu, stopped) in self.adapters.into_iter().zip(self.stopped) {
                if stopped { self.quarantine.device_stopped(gpu); }
            }
        }
        if !self.stopped[0] { self.producer.visit_with(engines, &mut |gpu| self.quarantine.drain(gpu)); }
        if !self.stopped[1] { self.consumer.visit_with(engines, &mut |gpu| self.quarantine.drain(gpu)); }
        self.quarantine.is_empty()
    }
}

impl Drop for PeerOutput {
    fn drop(&mut self) {
        // A caller abandoning the worker before retirement must not recycle a DMA
        // source or destination. OsGpuBridge independently pins its mapped chunks.
        if !self.stopped[0] && !self.sources.is_empty() {
            eprintln!("[display] retaining in-flight peer sources");
            std::mem::forget(std::mem::take(&mut self.sources));
        }
        if !self.stopped[1] && self.copying.is_some_and(|(_, _, fence)| fence.is_some()) {
            eprintln!("[display] retaining in-flight peer copy targets");
            std::mem::forget(std::mem::take(&mut self.targets));
        }
    }
}

struct ManagedOutput {
    live: LiveOutput,
    placement: Placement,
    front: Option<Frame>,
    pending: Option<(u64, Frame)>,
    next: Option<Frame>,
    peer: Option<PeerOutput>,
    queued: Option<(u64, DisplayImage)>,
    accepted: Option<u64>,
    last_local: Option<u64>,
    releasing: bool,
    last_flip: Option<FlipStamp>,
}

impl ManagedOutput {
    fn release(&mut self, frame: Frame) {
        if let Some(peer) = &mut self.peer { peer.release(frame); }
    }

    fn readers(&self) -> impl Iterator<Item = &Frame> {
        self.front.iter().chain(self.pending.iter().map(|(_, f)| f))
    }

    fn queue(&mut self, generation: u64, image: DisplayImage, direct: bool, driver: &dyn DisplayHeadDriver) -> Result<(), String> {
        if !image.surface.fits(self.live.mode) { return Err("wrong scanout extent or pitch".into()) }
        if image.gpu.0 == self.live.id.gpu_id {
            if !driver.supports(self.live.id, image.surface) { return Err("unsupported display surface".into()) }
            self.queued = None;
            self.last_local = Some(generation);
            if let Some(old) = self.next.replace(Frame::local(image, generation, direct)) { self.release(old); }
        } else {
            if !self.peer.as_ref().is_some_and(|peer| peer.accepts(self.live.id, &image, driver)) {
                return Err("no compatible peer bridge for display".into());
            }
            self.queued = Some((generation, image));
        }
        self.accepted = Some(generation);
        Ok(())
    }

    fn service(&mut self, driver: &mut dyn DisplayHeadDriver, now_ns: u64, engines: &mut dyn BridgeEngines) -> Result<bool, String> {
        let id = self.live.id;
        let mut latched = false;
        if let Some(seq) = driver.external_latch(id) {
            if self.last_flip.is_none_or(|stamp| stamp.vblank_seq != seq) {
                self.last_flip = Some(FlipStamp { flip_ns: now_ns, vblank_seq: seq });
                latched = true;
            }
        }
        if let Some(peer) = self.peer.as_mut().filter(|p| !p.failed) {
            if let Err(e) = peer.service(&mut self.queued, now_ns, engines) {
                // Loss of the producer does not invalidate the consumer's current front.
                eprintln!("[display] {id:?}: peer DMA: {e:?}");
                peer.failed = true;
                self.queued = None;
            }
        }
        if let Some((start, _)) = self.pending.as_ref() {
            let Some(stamp) = driver.poll_flip_done(id, now_ns)? else {
                if now_ns.saturating_sub(*start) >= FLIP_STALL_NS {
                    return Err("display flip stalled".into());
                }
                return Ok(false);
            };
            self.last_flip = Some(stamp);
            let (_, frame) = self.pending.take().unwrap();
            if let Some(old) = self.front.replace(frame) { self.release(old); }
            latched = true;
        }
        if self.next.is_none() {
            if let Some(peer) = self.peer.as_mut().filter(|p| !p.failed) {
                if let Some(frame) = peer.ready(self.front.as_ref(), now_ns, engines).map_err(|e| format!("peer scanout: {e:?}"))? {
                    if self.last_local.is_some_and(|generation| generation >= frame.generation) {
                        peer.release(frame);
                    } else {
                        self.next = Some(frame);
                    }
                }
            }
        }
        if let Some(next) = &self.next {
            if driver.try_flip(id, next.surface)? {
                self.pending = Some((now_ns, self.next.take().unwrap()));
            }
        }
        Ok(latched)
    }
}

fn overlaps(a: SliceRect, b: SliceRect) -> bool {
    a.width != 0 && b.width != 0 && a.height != 0 && b.height != 0
        && a.x < b.x.saturating_add(b.width) && b.x < a.x.saturating_add(a.width)
        && a.y < b.y.saturating_add(b.height) && b.y < a.y.saturating_add(a.height)
}

/// A virtual output latches the newest complete image on its own refresh clock.
pub struct VirtualHead {
    id: OutputId,
    period_ns: u64,
    next_ns: u64,
    front: Option<Frame>,
    queued: Option<Frame>,
}

impl VirtualHead {
    fn tick(&mut self, now_ns: u64) {
        if now_ns < self.next_ns { return }
        let remainder = (now_ns - self.next_ns) % self.period_ns;
        self.next_ns = now_ns.saturating_add(self.period_ns - remainder);
        if let Some(frame) = self.queued.take() { self.front = Some(frame); }
    }
}

#[derive(Default)]
pub struct DisplayManager {
    drivers: BTreeMap<GpuId, Box<dyn DisplayHeadDriver + Send>>,
    removing: BTreeSet<GpuId>,
    topology: DisplayTopology,
    layout: TopologyLayout,
    working: Working,
    demotions: Demotions,
    outputs: Vec<ManagedOutput>,
    retired: Vec<PeerOutput>,
    virtual_head: Option<VirtualHead>,
    next_probe_ns: u64,
    primary_generation: u64,
    topology_generation: u64,
}

impl DisplayManager {
    pub fn new() -> Self { Self::default() }

    /// The newest latched flip of `id`.
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn last_flip(&self, id: OutputId) -> Option<FlipStamp> {
        self.outputs.iter().find(|o| o.live.id == id)?.last_flip
    }

    pub fn add_driver(&mut self, driver: impl DisplayHeadDriver + Send + 'static) {
        let id = driver.gpu_id();
        self.drivers.entry(id).or_insert_with(|| Box::new(driver));
    }

    /// Begin relinquishing this adapter, then advance one release poll per call. A
    /// remote display still using this producer vetoes removal before anything changes.
    pub fn remove_driver(&mut self, gpu: GpuId) -> bool {
        if self.outputs.iter().any(|o| o.live.id.gpu_id != gpu.0
            && o.peer.as_ref().is_some_and(|p| p.adapters.contains(&gpu))) {
            return false;
        }
        if self.removing.insert(gpu) {
            self.disconnect(gpu);
        }
        self.apply_changes();
        self.retired.retain_mut(|peer| !peer.adapters.contains(&gpu) || !peer.retire(0, &mut ()));
        if self.outputs.iter().any(|o| o.live.id.gpu_id == gpu.0)
            || self.retired.iter().any(|p| p.adapters.contains(&gpu)) {
            return false;
        }
        self.drivers.remove(&gpu);
        self.removing.remove(&gpu);
        true
    }

    fn disconnect(&mut self, gpu: GpuId) {
        let gone: Vec<_> = self.topology.outputs().filter(|d| d.id.gpu_id == gpu.0).map(|d| d.id).collect();
        for id in gone { self.topology.disconnect(id); }
    }

    pub fn topology(&self) -> &DisplayTopology { &self.topology }
    pub fn topology_generation(&self) -> u64 { self.topology_generation }
    pub fn layout(&self) -> &TopologyLayout { &self.layout }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn connected(&self, gpu: GpuId) -> bool {
        self.topology.outputs().any(|d| d.id.gpu_id == gpu.0)
    }

    pub fn configure(&mut self, apply: impl FnOnce(&mut DisplayTopology)) {
        apply(&mut self.topology);
        self.apply_changes();
    }

    pub fn set_virtual_head(&mut self, spec: Option<(OutputId, VirtualDisplay)>, now_ns: u64) -> bool {
        if spec.is_some_and(|(id, _)| self.topology.get(id).is_some())
            || !self.topology.set_virtual_display(spec.map(|(_, display)| display)) {
            return false;
        }
        self.virtual_head = spec.map(|(id, display)| VirtualHead {
            id, period_ns: 1_000_000_000_000 / u64::from(display.refresh_mhz),
            next_ns: now_ns, front: None, queued: None,
        });
        self.apply_changes();
        true
    }

    /// Probe only on startup, a hotplug event or a topology change. Keep an adapter's
    /// working pipes if its driver is temporarily busy.
    pub fn reconcile(&mut self) {
        for (gpu, driver) in &mut self.drivers {
            if self.removing.contains(gpu) { continue }
            let Some(descriptors) = driver.probe_outputs() else { continue };
            let removed: Vec<_> = self.topology.outputs()
                .filter(|old| old.id.gpu_id == gpu.0 && !descriptors.iter().any(|d| d.id == old.id))
                .map(|d| d.id).collect();
            for id in removed { self.topology.disconnect(id); }
            for d in descriptors {
                if d.id.gpu_id != gpu.0 { continue }
                if let Some(active) = driver.active_mode(d.id) {
                    if let Some(output) = self.outputs.iter_mut().find(|o| o.live.id == d.id) {
                        output.live.failed |= output.live.mode != active;
                    }
                }
                if !self.topology.connect(d) {
                    eprintln!("[display] no free output for {:?}", d.id);
                }
            }
        }
        self.apply_changes();
    }

    fn apply_changes(&mut self) {
        self.topology_generation = self.topology_generation.wrapping_add(1);
        self.demotions.keep(&self.topology);
        self.working.keep(&self.topology);
        let live: Vec<_> = self.outputs.iter().map(|output| output.live).collect();
        let plan = reconcile_outputs(&self.topology, &live, &self.demotions, &self.working);
        for action in plan.actions() {
            let id = match action {
                ReconcileAction::Keep(_) => continue,
                ReconcileAction::Release(id) | ReconcileAction::Park(id) => {
                    self.release(id);
                    continue;
                }
                ReconcileAction::Start { id, .. } | ReconcileAction::Rebuild { id, .. } => id,
            };
            let Some(desc) = self.topology.get(id).copied() else { continue };
            let id = desc.id;
            let requested = self.topology.setting(id).mode;
            let Some(driver) = self.drivers.get_mut(&GpuId(id.gpu_id)) else { continue };
            let prior = self.outputs.iter().position(|o| o.live.id.same_connector(&id));
            if let Some(i) = prior {
                let output = &mut self.outputs[i];
                output.releasing = true;
                output.live.failed = true;
                if !driver.release_head(output.live.id) { continue }
            }
            let ladder = ModeLadder::new(&desc, requested, self.working.get(&desc), self.demotions.below(&desc));
            // Fixed firmware pipes can only reacquire their original mode, even after
            // that mode has been demoted. Never invent a different raster for one.
            let fallback = driver.active_mode(id).or_else(|| desc.preferred_mode());
            let mode = ladder.rungs().iter().copied().chain(fallback).find(|&m| driver.acquire_head(id, m));
            let Some(mode) = mode else {
                if let Some(i) = prior { self.remove(i); }
                continue;
            };
            self.topology.set_current_mode(id, mode);
            let live = LiveOutput { id, fingerprint: desc.fingerprint, mode, requested, parked: false, failed: false };
            if let Some(i) = prior {
                let output = &mut self.outputs[i];
                if output.live.id == id && output.live.fingerprint == desc.fingerprint && output.live.mode == mode {
                    // A watchdog recovery retries the newest image. The old front and any
                    // pending buffer are safe to release only after release_head succeeded.
                    let retry = output.next.take().or_else(|| output.pending.take().map(|(_, f)| f)).or_else(|| output.front.take());
                    output.discard_frames();
                    output.next = retry;
                    output.live = live;
                    output.releasing = false;
                    continue;
                }
                self.remove(i);
            }
            self.outputs.push(ManagedOutput {
                live, placement: Placement::default(), front: None, pending: None, next: None,
                peer: None, queued: None, accepted: None, last_local: None, releasing: false, last_flip: None,
            });
        }
        self.layout = self.topology.layout();
        for output in &mut self.outputs {
            if let Some(p) = self.layout.placement(output.live.id) { output.placement = *p; }
        }
    }

    fn remove(&mut self, index: usize) {
        let mut output = self.outputs.swap_remove(index);
        output.discard_frames();
        if let Some(peer) = output.peer.take() { self.retired.push(peer); }
    }

    fn release(&mut self, id: OutputId) -> bool {
        let Some(i) = self.outputs.iter().position(|o| o.live.id == id) else { return true };
        self.outputs[i].releasing = true;
        self.outputs[i].live.failed = true;
        if !self.drivers.get_mut(&GpuId(id.gpu_id)).is_some_and(|d| d.release_head(id)) { return false }
        self.remove(i);
        true
    }

    pub fn attach_peer(&mut self, id: OutputId, peer: PeerOutput) -> Result<(), PeerOutput> {
        let Some(output) = self.outputs.iter_mut().find(|o| o.live.id == id && o.peer.is_none()) else { return Err(peer) };
        if !peer.bridge.as_ref().is_some_and(|b| b.consumer().0 == id.gpu_id) { return Err(peer) }
        output.peer = Some(peer);
        Ok(())
    }

    pub(crate) fn retire_peer(&mut self, peer: PeerOutput) { self.retired.push(peer) }

    /// Only after the PCI stop has been confirmed. An unplug alone is insufficient.
    pub fn device_stopped(&mut self, gpu: GpuId) {
        self.drivers.remove(&gpu);
        self.removing.remove(&gpu);
        self.disconnect(gpu);
        for i in (0..self.outputs.len()).rev() {
            if self.outputs[i].live.id.gpu_id == gpu.0 { self.remove(i); }
        }
        for peer in self.outputs.iter_mut().filter_map(|o| o.peer.as_mut()).chain(self.retired.iter_mut()) {
            peer.device_stopped(gpu);
        }
        self.apply_changes();
    }

    /// One mailbox per output. A newer complete frame supersedes an unsubmitted one.
    pub fn present(&mut self, id: OutputId, frame: OutputFrame) -> Result<bool, String> {
        let OutputFrame { generation, dirty, composed, window } = frame;
        if let Some(head) = self.virtual_head.as_mut().filter(|h| h.id == id) {
            let spec = self.topology.virtual_display().ok_or("virtual output disabled")?;
            if !composed.surface.fits(OutputMode::new(spec.width, spec.height, spec.refresh_mhz)) {
                return Err("wrong virtual display size".into());
            }
            let whole = SliceRect { x: 0, y: 0, width: spec.width, height: spec.height };
            if !overlaps(dirty, whole) || head.queued.as_ref().or(head.front.as_ref()).is_some_and(|f| f.generation >= generation) {
                return Ok(false);
            }
            head.queued = Some(Frame::local(composed, generation, false));
            return Ok(true);
        }
        let output = self.outputs.iter_mut().find(|o| o.live.id == id && !o.releasing).ok_or("display unavailable")?;
        let driver = self.drivers.get(&GpuId(id.gpu_id)).ok_or("missing display driver")?;
        if output.accepted.is_some_and(|prior| generation <= prior) || !overlaps(dirty, output.placement.slice) {
            return Ok(false);
        }
        let direct = window.filter(|w| w.opaque && w.covers_output && !w.overlay_above
            && w.image.gpu.0 == id.gpu_id && w.image.surface.fits(output.live.mode)
            && driver.supports(id, w.image.surface));
        let bypass = direct.is_some();
        let image = direct.map_or(composed, |window| window.image);
        output.queue(generation, image, bypass, driver.as_ref())?;
        Ok(true)
    }

    /// Advance each copy/flip at most once. A failed head cannot stop another head's
    /// poll or force a sibling modeset. Hotplug work is independent of frame arrivals.
    pub fn service(&mut self, now_ns: u64) {
        self.service_with_engines(now_ns, &mut ());
    }

    pub(crate) fn service_with_engines(&mut self, now_ns: u64, engines: &mut dyn BridgeEngines) {
        if let Some(head) = &mut self.virtual_head { head.tick(now_ns); }
        if now_ns >= self.next_probe_ns {
            self.next_probe_ns = now_ns.saturating_add(HPD_INTERVAL_NS);
            let mut changed = self.outputs.is_empty();
            for (gpu, driver) in &mut self.drivers {
                if !self.removing.contains(gpu) { changed |= driver.poll_hotplug(); }
            }
            if changed { self.reconcile(); }
        }
        let mut reconcile = false;
        for output in &mut self.outputs {
            if output.releasing {
                reconcile = true;
                continue;
            }
            let id = output.live.id;
            let Some(driver) = self.drivers.get_mut(&GpuId(id.gpu_id)) else { continue };
            let first = output.last_flip.is_none();
            match output.service(driver.as_mut(), now_ns, engines) {
                Ok(true) if first => {
                    if let Some(desc) = self.topology.get(id) { self.working.showed(desc, output.live.mode); }
                }
                Ok(_) => {}
                Err(err) => {
                    eprintln!("[display] {id:?}: {err}");
                    if let Some(desc) = self.topology.get(id) {
                        self.demotions.failed(desc, output.live.mode, output.front.is_some());
                    }
                    output.live.failed = true;
                    reconcile = true;
                }
            }
            if output.peer.as_ref().is_some_and(|p| p.failed) {
                output.queued = None;
                let pinned = output.readers().chain(output.next.iter()).any(|f| f.read.is_some());
                if !pinned { self.retired.push(output.peer.take().unwrap()); }
            }
        }
        if reconcile { self.apply_changes(); }
    }

    /// Worker maintenance. TLB invalidation can wait for an engine, so a HAL pump
    /// calls only service; the owner of the peer endpoints runs retirement separately.
    pub fn drain_retired(&mut self, now_ns: u64) {
        self.drain_retired_with_engines(now_ns, &mut ());
    }

    pub(crate) fn drain_retired_with_engines(&mut self, now_ns: u64, engines: &mut dyn BridgeEngines) {
        self.retired.retain_mut(|peer| !peer.retire(now_ns, engines));
    }

    pub fn release_all(&mut self, now_ns: u64) -> bool {
        self.release_all_with_engines(now_ns, &mut ())
    }

    pub(crate) fn release_all_with_engines(&mut self, now_ns: u64, engines: &mut dyn BridgeEngines) -> bool {
        for i in (0..self.outputs.len()).rev() { self.release(self.outputs[i].live.id); }
        self.drain_retired_with_engines(now_ns, engines);
        if !self.outputs.is_empty() || !self.retired.is_empty() { return false }
        self.drivers.clear();
        true
    }

    /// Capture the last confirmed latch, including a direct window or a bridged image.
    /// No pending frame is exposed, and an unknown target never falls back to primary.
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn request_scanout(&self, target: Option<OutputId>) -> Option<Scanout<'_>> {
        let id = target.or_else(|| self.virtual_head.as_ref().map(|v| v.id)).or_else(|| self.topology.primary())?;
        let (frame, peer) = if let Some(head) = self.virtual_head.as_ref().filter(|h| h.id == id) {
            (head.front.as_ref()?, None)
        } else {
            let output = self.outputs.iter().find(|o| !o.releasing && o.live.id == id)?;
            (output.front.as_ref()?, output.peer.as_ref())
        };
        Some(Scanout { id, generation: frame.generation, surface: frame.surface, direct: frame.direct, frame, peer })
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    fn primary(&self, gpu: GpuId) -> Option<usize> {
        self.outputs.iter().enumerate().filter(|(_, o)| o.live.id.gpu_id == gpu.0)
            .min_by_key(|(_, o)| (!o.placement.primary, o.live.id.head)).map(|(i, _)| i)
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn primary_ready(&self, gpu: GpuId) -> bool {
        self.primary(gpu).is_some_and(|i| {
            let o = &self.outputs[i];
            !o.releasing && o.pending.is_none() && o.next.is_none()
        })
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::bounded_loop)]
    pub fn primary_address(&self, gpu: GpuId) -> Option<u64> {
        let output = &self.outputs[self.primary(gpu)?];
        self.request_scanout(Some(output.live.id)).map(|scan| scan.surface.address)
    }

    /// Inline HAL path. The backend owns both buffers and waits for primary_ready
    /// before rendering into the old front again. It calls release_primary at teardown.
    pub fn present_primary(
        &mut self, gpu: GpuId, address: u64, pitch: u32, width: u32, height: u32, now_ns: u64,
    ) -> Result<bool, String> {
        if !self.primary_ready(gpu) { return Ok(false) }
        let i = self.primary(gpu).unwrap();
        let output = &mut self.outputs[i];
        let driver = self.drivers.get_mut(&gpu).ok_or("no display driver")?;
        let id = output.live.id;
        let surface = ScanoutSurface { address, pitch, width, height, format: driver.format(id), layout: SurfaceLayout::Pitch };
        if !surface.fits(output.live.mode) { return Err("wrong framebuffer extent or pitch".into()) }
        if !driver.try_flip(id, surface)? { return Ok(false) }
        self.primary_generation = self.primary_generation.wrapping_add(1);
        output.pending = Some((now_ns, Frame {
            generation: self.primary_generation, surface, buffer: None, read: None, direct: false,
        }));
        Ok(true)
    }

    pub fn release_primary(&mut self, gpu: GpuId) -> bool {
        let Some(i) = self.primary(gpu) else { return true };
        self.release(self.outputs[i].live.id)
    }
}

impl ManagedOutput {
    fn discard_frames(&mut self) {
        if let Some(front) = self.front.take() { self.release(front); }
        if let Some((_, pending)) = self.pending.take() { self.release(pending); }
        if let Some(next) = self.next.take() { self.release(next); }
    }
}

impl Drop for DisplayManager {
    fn drop(&mut self) {
        // Normal teardown is remove_driver or worker shutdown. If an owner goes away
        // unexpectedly, an unconfirmed release cannot grant the swapchain write access.
        for output in &mut self.outputs {
            if !output.readers().any(|f| f.buffer.is_some()) { continue }
            let id = output.live.id;
            if self.drivers.get_mut(&GpuId(id.gpu_id)).is_some_and(|d| d.release_head(id)) { continue }
            eprintln!("[display] retaining unconfirmed scanout leases for {id:?}");
            for lease in output.readers().filter_map(|frame| frame.buffer.as_ref()) {
                std::mem::forget(Arc::clone(lease));
            }
        }
    }
}

/// One frame per physical output may be waiting in the input channel. A producer
/// retains a rejected frame and can replace it with a newer complete one on retry.
pub struct PresentWorker {
    requests: Arc<SyncSender<PresentRequest>>,
}

type CaptureJob = Box<dyn FnOnce() -> Option<Capture> + Send>;

pub struct Capture {
    pub id: OutputId,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub format: BridgePixelFormat,
    pub pixels: Vec<u8>,
}

enum PresentRequest {
    Frame(OutputId, OutputFrame),
    Capture(Option<OutputId>, SyncSender<Option<Capture>>),
    Hotplug,
    Wake,
}

impl PresentWorker {
    pub fn try_present(&self, id: OutputId, frame: OutputFrame) -> Result<(), OutputFrame> {
        self.requests.try_send(PresentRequest::Frame(id, frame)).map_err(|error| {
            let (TrySendError::Full(request) | TrySendError::Disconnected(request)) = error;
            let PresentRequest::Frame(_, frame) = request else { unreachable!() };
            frame
        })
    }

    pub fn hotplug(&self) -> bool { self.requests.try_send(PresentRequest::Hotplug).is_ok() }

    /// Full channel: retry. A queued request gets exactly one reply; None means no
    /// latched image, no readback support, or a busy capture worker. Retry on demand.
    pub fn request_scanout(&self, target: Option<OutputId>) -> Option<Receiver<Option<Capture>>> {
        let (send, receive) = mpsc::sync_channel(1);
        self.requests.try_send(PresentRequest::Capture(target, send)).ok()?;
        Some(receive)
    }
}

impl DisplayManager {
    pub fn next_wake(&self, now: u64) -> u64 {
        let mut due = self.next_probe_ns;
        if let Some(head) = &self.virtual_head {
            if head.queued.is_some() { due = due.min(head.next_ns); }
        }
        if !self.retired.is_empty() { due = due.min(now.saturating_add(1_000_000)); }
        for output in &self.outputs {
            let period = 1_000_000_000_000 / u64::from(output.live.mode.refresh_mhz.max(1));
            let copying = output.queued.is_some()
                || output.peer.as_ref().is_some_and(|p| !p.failed && (!p.sources.is_empty() || p.copying.is_some()));
            let retry = now.saturating_add(period / 4);
            if output.releasing {
                due = due.min(retry);
                continue;
            }
            if copying || (output.pending.is_none() && output.next.is_some()) {
                due = due.min(retry);
            }
            if let Some((start, _)) = output.pending {
                let id = output.live.id;
                let irq = self.drivers.get(&GpuId(id.gpu_id)).is_some_and(|d| d.wakes_on_latch(id));
                due = due.min(start.saturating_add(FLIP_STALL_NS))
                    .min(if irq { now.saturating_add(period) } else { retry });
            }
        }
        due
    }

    /// Run independently of the compositor. Idle presenters sleep until hotplug,
    /// a message, or the next virtual refresh. Active polls never hold device locks
    /// over the wait.
    pub fn spawn(mut self) -> Result<PresentWorker, String> {
        let (requests, receive) = mpsc::sync_channel(MAX_OUTPUTS);
        let requests = Arc::new(requests);
        let weak = Arc::downgrade(&requests);
        let wake = Arc::new(move || {
            // A full mailbox already guarantees a service turn. No IRQ waiter
            // may keep this worker alive after its last client goes away.
            if let Some(requests) = weak.upgrade() { let _ = requests.try_send(PresentRequest::Wake); }
        });
        for driver in self.drivers.values_mut() { driver.set_waker(wake.clone()); }
        let (readbacks, jobs) = mpsc::sync_channel::<(CaptureJob, SyncSender<Option<Capture>>)>(MAX_OUTPUTS);
        std::thread::Builder::new().name("makepad-os-capture".into()).spawn(move || {
            for (job, reply) in jobs {
                let _ = reply.try_send(job());
                wake(); // A peer target held by this capture can accept another copy.
            }
        }).map_err(|e| e.to_string())?;
        std::thread::Builder::new().name("makepad-os-present".into()).spawn(move || {
            self.reconcile();
            if let Some(head) = &mut self.virtual_head { head.next_ns = 0; }
            let clock = Instant::now();
            loop {
                let now = clock.elapsed().as_nanos() as u64;
                self.service(now);
                self.drain_retired(now);
                let due = self.next_wake(now);
                let wait = Duration::from_nanos(due.saturating_sub(clock.elapsed().as_nanos() as u64));
                match receive.recv_timeout(wait) {
                    Ok(PresentRequest::Frame(id, frame)) => {
                        if let Err(error) = self.present(id, frame) { eprintln!("[display] {id:?}: {error}"); }
                    }
                    Ok(PresentRequest::Hotplug) => self.reconcile(),
                    Ok(PresentRequest::Wake) => {}
                    Ok(PresentRequest::Capture(id, send)) => {
                        if let Some(job) = self.request_scanout(id).and_then(|s| s.capture_job()) {
                            if readbacks.try_send((job, send.clone())).is_ok() { continue }
                        }
                        let _ = send.try_send(None);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            // Return firmware planes before unmapping. A stopped adapter must be
            // reported with device_stopped before retiring its final outstanding DMA.
            let started = clock.elapsed();
            while !self.release_all(clock.elapsed().as_nanos() as u64) {
                if clock.elapsed() - started >= Duration::from_nanos(FLIP_STALL_NS) {
                    eprintln!("[display] retaining scanout resources after incomplete shutdown");
                    return;
                }
                std::thread::park_timeout(Duration::from_millis(1));
            }
        }).map_err(|e| e.to_string())?;
        Ok(PresentWorker { requests })
    }
}

// AMD and Intel keep the firmware's trained raster. The only state changed on a
// flip is the base address, so reject incompatible pitches before touching MMIO.
use makepad_os_amd::{DcnDisplay, RegBases};
use makepad_os_core::drv::Mmio;
use makepad_os_intel::IntelDisplay;

pub trait FirmwarePipe: Sized + Send {
    type Registers: Send;
    fn probe(mmio: &impl Mmio, regs: &Self::Registers) -> Vec<Self>;
    fn hpd(mmio: &impl Mmio, regs: &Self::Registers) -> u32;
    fn disabled(&self, mmio: &impl Mmio, regs: &Self::Registers) -> bool;
    fn live(&mut self, mmio: &impl Mmio, regs: &Self::Registers) -> bool;
    fn aligned(address: u64) -> bool;
    fn index(&self) -> u8;
    fn raster(&self) -> ScanoutSurface;
    fn submit(&mut self, mmio: &impl Mmio, regs: &Self::Registers, addr: u64) -> Result<(), String>;
    /// `None` while the flip waits, else the pipe's frame counter.
    fn done(&mut self, mmio: &impl Mmio, regs: &Self::Registers) -> Result<Option<u32>, String>;
}

impl FirmwarePipe for DcnDisplay {
    type Registers = RegBases;

    fn probe(mmio: &impl Mmio, regs: &RegBases) -> Vec<Self> { Self::probe_all_active(mmio, regs) }
    fn hpd(mmio: &impl Mmio, regs: &RegBases) -> u32 { Self::poll_hpd_status(mmio, regs).into() }
    fn disabled(&self, mmio: &impl Mmio, regs: &RegBases) -> bool {
        use makepad_os_amd::regs::dcn;
        let dw = dcn::pipe_dw(self.index(), dcn::OTG0_CONTROL_DW);
        mmio.r32(RegBases::reg(regs.dcn_seg0, dw)) & dcn::OTG_MASTER_EN == 0
    }
    fn aligned(address: u64) -> bool { address & 0xff == 0 }
    fn live(&mut self, mmio: &impl Mmio, regs: &RegBases) -> bool { matches!(self.done(mmio, regs), Ok(Some(_))) }
    fn index(&self) -> u8 { self.state.pipe_index }

    fn raster(&self) -> ScanoutSurface {
        let s = self.state;
        ScanoutSurface {
            address: s.primary_addr, pitch: s.pitch_pixels * 4, width: s.width, height: s.height,
            format: BridgePixelFormat::Bgra8Unorm, layout: SurfaceLayout::Pitch,
        }
    }

    fn submit(&mut self, mmio: &impl Mmio, regs: &RegBases, addr: u64) -> Result<(), String> {
        self.submit_flip(mmio, regs, addr).map_err(|e| format!("DCN flip: {e:?}"))
    }

    fn done(&mut self, mmio: &impl Mmio, regs: &RegBases) -> Result<Option<u32>, String> {
        self.poll_flip_done(mmio, regs).map_err(|e| format!("DCN latch: {e:?}"))
    }
}

impl FirmwarePipe for IntelDisplay {
    type Registers = ();

    fn probe(mmio: &impl Mmio, _: &()) -> Vec<Self> { Self::probe_all_active(mmio) }
    fn hpd(mmio: &impl Mmio, _: &()) -> u32 { Self::poll_hpd_status(mmio) }
    fn disabled(&self, mmio: &impl Mmio, _: &()) -> bool {
        use makepad_os_intel::regs::disp;
        let reg = |base| mmio.r32(disp::pipe_reg(base, self.index()));
        reg(disp::PIPE_CONF_A) & disp::PIPECONF_ENABLE == 0 || reg(disp::PLANE_CTL_1_A) & disp::PLANE_CTL_ENABLE == 0
    }
    fn aligned(address: u64) -> bool { address <= u64::from(u32::MAX) && address & 0xfff == 0 }
    fn live(&mut self, mmio: &impl Mmio, _: &()) -> bool {
        self.live_surface(mmio) == self.state.primary_ggtt_offset && matches!(self.done(mmio, &()), Ok(Some(_)))
    }
    fn index(&self) -> u8 { self.state.pipe_index }

    fn raster(&self) -> ScanoutSurface {
        let s = self.state;
        ScanoutSurface {
            address: s.primary_ggtt_offset.into(), pitch: s.stride_bytes, width: s.width, height: s.height,
            layout: SurfaceLayout::Pitch,
            format: if s.is_rgbx { BridgePixelFormat::Rgba8Unorm } else { BridgePixelFormat::Bgra8Unorm },
        }
    }

    fn submit(&mut self, mmio: &impl Mmio, _: &(), addr: u64) -> Result<(), String> {
        let offset = u32::try_from(addr).map_err(|_| "GGTT offset out of range")?;
        self.submit_flip(mmio, offset).map_err(|e| format!("Intel flip: {e:?}"))
    }

    fn done(&mut self, mmio: &impl Mmio, _: &()) -> Result<Option<u32>, String> {
        self.poll_flip_done(mmio).map_err(|e| format!("Intel latch: {e:?}"))
    }
}

struct Pipe<P> {
    display: P,
    firmware: ScanoutSurface,
    touched: bool,
    restoring: bool,
    submitted: Option<u64>,
    changed: bool,
}

pub struct PipeDriver<M, P: FirmwarePipe> {
    gpu: GpuId,
    mmio: M,
    regs: P::Registers,
    pipes: BTreeMap<u8, Pipe<P>>,
    hpd: u32,
}

pub type AmdDisplayDriver<M> = PipeDriver<M, DcnDisplay>;
pub type IntelDisplayDriver<M> = PipeDriver<M, IntelDisplay>;

impl<M: Mmio> AmdDisplayDriver<M> {
    pub fn new(gpu: GpuId, mmio: M, bases: RegBases) -> Self {
        Self { gpu, mmio, regs: bases, pipes: BTreeMap::new(), hpd: 0 }
    }
}

impl<M: Mmio> IntelDisplayDriver<M> {
    pub fn new(gpu: GpuId, mmio: M) -> Self {
        Self { gpu, mmio, regs: (), pipes: BTreeMap::new(), hpd: 0 }
    }
}

fn firmware_output(gpu: GpuId, head: u8, width: u32, height: u32) -> OutputDescriptor {
    let id = OutputId { gpu_id: gpu.0, head, display_id: 1 << head };
    // These firmware probes supply dimensions but no EDID or pixel clock. Use the
    // existing 60 Hz fallback for policy only. The latch itself is hardware paced.
    let fingerprint = (u64::from(width) << 32) | u64::from(height);
    let mut desc = OutputDescriptor::new(id, ConnectorKind::Other, fingerprint);
    desc.push_mode(OutputMode::new(width, height, 60_000));
    desc
}

fn pipe_output(gpu: GpuId, head: u8, raster: ScanoutSurface) -> OutputDescriptor {
    let mut desc = firmware_output(gpu, head, raster.width, raster.height);
    desc.fingerprint = desc.fingerprint.wrapping_mul(0x0000_0100_0000_01b3)
        ^ (u64::from(raster.pitch) << 8) ^ u64::from(raster.format.bit());
    desc
}

impl<M: Mmio + Send, P: FirmwarePipe> DisplayHeadDriver for PipeDriver<M, P> {
    fn gpu_id(&self) -> GpuId { self.gpu }

    fn probe_outputs(&mut self) -> Option<Vec<OutputDescriptor>> {
        self.hpd = P::hpd(&self.mmio, &self.regs);
        let mut outputs = Vec::new();
        for mut display in P::probe(&self.mmio, &self.regs) {
            let head = display.index();
            let raster = display.raster();
            outputs.push(pipe_output(self.gpu, head, raster));
            if let Some(pipe) = self.pipes.get_mut(&head) {
                // Preserve pending flips on a sibling hotplug. If the firmware
                // changed this raster, never restore its old, possibly shorter
                // framebuffer. Require proof the plane has left both readers.
                pipe.changed = (ScanoutSurface { address: pipe.firmware.address, ..raster }) != pipe.firmware;
                if !pipe.changed { continue }
                if pipe.touched && (raster.address == pipe.display.raster().address
                    || Some(raster.address) == pipe.submitted || !display.live(&self.mmio, &self.regs)) {
                    continue;
                }
            }
            self.pipes.insert(head, Pipe {
                display, firmware: raster, touched: false, restoring: false, submitted: None, changed: false,
            });
        }
        self.pipes.retain(|head, pipe| {
            if outputs.iter().any(|o| o.id.head == *head) { return true }
            if pipe.display.disabled(&self.mmio, &self.regs) { return false }
            // An all-ones MMIO read is not proof that the display engine stopped.
            outputs.push(pipe_output(self.gpu, *head, pipe.firmware));
            true
        });
        Some(outputs)
    }

    fn poll_hotplug(&mut self) -> bool {
        self.hpd != P::hpd(&self.mmio, &self.regs) || self.pipes.values().any(|p| p.changed)
    }

    fn format(&self, id: OutputId) -> BridgePixelFormat {
        self.pipes[&id.head].firmware.format
    }

    fn supports(&self, id: OutputId, surface: ScanoutSurface) -> bool {
        P::aligned(surface.address) && self.pipes.get(&id.head).is_some_and(|pipe| {
            !pipe.changed && (ScanoutSurface { address: pipe.firmware.address, ..surface }) == pipe.firmware
        })
    }

    fn acquire_head(&mut self, id: OutputId, mode: OutputMode) -> bool {
        self.pipes.get(&id.head).is_some_and(|p| p.firmware.fits(mode) && !p.restoring && !p.changed)
    }

    fn try_flip(&mut self, id: OutputId, surface: ScanoutSurface) -> Result<bool, String> {
        if !self.supports(id, surface) { return Err("display surface does not match the firmware raster".into()) }
        let pipe = self.pipes.get_mut(&id.head).ok_or("missing display pipe")?;
        if pipe.restoring { return Ok(false) }
        pipe.display.submit(&self.mmio, &self.regs, surface.address)?;
        pipe.touched = true;
        pipe.submitted = Some(surface.address);
        Ok(true)
    }

    fn poll_flip_done(&mut self, id: OutputId, now_ns: u64) -> Result<Option<FlipStamp>, String> {
        let pipe = self.pipes.get_mut(&id.head).ok_or("missing display pipe")?;
        if pipe.changed { return Ok(None) }
        let done = pipe.display.done(&self.mmio, &self.regs)?;
        Ok(done.map(|frame| FlipStamp { flip_ns: now_ns, vblank_seq: frame.into() }))
    }

    fn release_head(&mut self, id: OutputId) -> bool {
        let Some(pipe) = self.pipes.get_mut(&id.head) else { return true };
        if !pipe.touched { return true }
        if pipe.changed { return false }
        if !pipe.restoring {
            pipe.restoring = pipe.display.submit(&self.mmio, &self.regs, pipe.firmware.address).is_ok();
            return false;
        }
        if !matches!(pipe.display.done(&self.mmio, &self.regs), Ok(Some(_))) { return false }
        pipe.restoring = false;
        pipe.touched = false;
        pipe.submitted = None;
        true
    }
}

use makepad_os_nv::surface::{Surface3d, SurfaceFormat, SurfaceLayout};
use makepad_os_nv::{FirmwareMode, GpuPtr, NvDevice, NvTransport};

use makepad_os_core::display_layout::{DisplayHead, MAX_HEADS};
use makepad_os_nv::disp_gb202::DisplayInventory;

/// One nonblocking visit. The transport is optional and only used outside the
/// adapter lock, by a dedicated presenter's interrupt waiter.
pub trait NvDisplayAccess {
    type Transport: NvTransport;
    fn with_device<R>(&mut self, f: impl FnOnce(&mut NvDevice<'_, Self::Transport>) -> R) -> Option<R>;
    fn transport(&self) -> Option<&'static dyn NvTransport> { None }
}

struct LatchIrq {
    transport: &'static dyn NvTransport,
    handle: u32,
    arm: SyncSender<u32>,
}

impl LatchIrq {
    fn start(transport: &'static dyn NvTransport, handle: u32, wake: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
        let (arm, receive) = mpsc::sync_channel(1);
        let timeout = FLIP_STALL_NS.div_ceil(1_000_000) as u32;
        let worker = std::thread::Builder::new().name("makepad-os-latch".into()).spawn(move || {
            for seq in receive {
                match transport.wait_irq(handle, seq, timeout) {
                    Ok(_) | Err(makepad_os_nv::NvError::GspTimeout(_)) => wake(),
                    Err(err) => {
                        eprintln!("[display] latch IRQ lost: {err:?}");
                        break;
                    }
                }
            }
        });
        if let Err(err) = worker {
            eprintln!("[display] latch waiter unavailable: {err}");
            return None;
        }
        Some(Self { transport, handle, arm })
    }

    fn snapshot(&self) -> Option<u32> { self.transport.irq_seq(self.handle).ok() }
}

pub struct NvDisplayDriver<A> {
    gpu: GpuId,
    firmware: FirmwareMode,
    access: A,
    shared_primary: bool,
    pitch_scanout: bool,
    active: [Option<(OutputId, OutputMode)>; MAX_HEADS],
    flips: [NvFlip; MAX_HEADS],
    primary_clock: (Option<(u32, u32)>, Option<u64>),
    reprobe: bool,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    irq: Option<LatchIrq>,
}

#[derive(Clone, Copy)]
enum NvFlip {
    Idle,
    Pending(u64),
    // A failed restore can consume the channel. A later "no channel" answer
    // cannot prove that the window stopped reading its last surface.
    Unconfirmed,
}

impl<A: NvDisplayAccess> NvDisplayDriver<A> {
    pub fn new(gpu: GpuId, firmware: FirmwareMode, access: A) -> Self {
        Self {
            gpu, firmware, access, shared_primary: false, pitch_scanout: false,
            active: [None; MAX_HEADS], flips: [NvFlip::Idle; MAX_HEADS],
            primary_clock: (None, None), reprobe: true, wake: None, irq: None,
        }
    }

    /// The boot desktop already owns the primary window and its render/flip fences.
    /// Other heads have independent window channels on the same adapter.
    pub fn alongside_primary(gpu: GpuId, firmware: FirmwareMode, access: A) -> Self {
        Self { shared_primary: true, ..Self::new(gpu, firmware, access) }
    }

    fn mode(&self, id: OutputId) -> Option<FirmwareMode> {
        let active = self.active_mode(id)?;
        Some(FirmwareMode { w: active.width, h: active.height, format: self.firmware.format })
    }

    fn target(&self, id: OutputId, surface: ScanoutSurface) -> Option<Surface3d> {
        if self.shared_primary && id.head == 0 { return None }
        // The GB202 window requires a canonical block-linear VRAM target.
        // Only the simulated window additionally accepts pitch surfaces.
        if !self.pitch_scanout && surface.layout == SurfaceLayout::Pitch { return None }
        let mode = self.mode(id)?;
        let target = surface.nv_surface(surface.address)?;
        mode.matches_surface(&target).then_some(target)
    }

    fn arm(&mut self, snapshot: Option<u32>) {
        if let (Some(irq), Some(seq)) = (&self.irq, snapshot) {
            // A full mailbox already has a wait armed on an earlier counter.
            if let Err(TrySendError::Disconnected(_)) = irq.arm.try_send(seq) { self.irq = None; }
        }
    }
}

fn nv_output(gpu: GpuId, head: &DisplayHead, inventory: Option<&DisplayInventory>,
    edid: Option<&makepad_os_core::edid::ParsedEdid>, interval: Option<u64>) -> (OutputDescriptor, OutputMode)
{
    let id = OutputId { gpu_id: gpu.0, head: head.head_id, display_id: head.display_id };
    let mut active = OutputMode::from(&head.mode);
    if let Some(listed) = inventory {
        let m = listed.active;
        active = OutputMode::new(m.width, m.height, m.refresh_mhz);
    }
    if active.refresh_mhz == 0 {
        active.refresh_mhz = interval.filter(|&ns| ns > 0)
            .map_or(60_000, |ns| ((1_000_000_000_000u64 + ns / 2) / ns) as u32);
    }
    let fingerprint = (u64::from(active.width) << 32) | u64::from(active.height);
    let mut desc = if let Some(edid) = edid {
        OutputDescriptor::from_edid(id, head.connector, edid, fingerprint)
    } else {
        let mut d = OutputDescriptor::new(id, head.connector, fingerprint);
        d.name = head.name;
        d.name_len = head.name_len;
        d.scale_pct = head.scale_pct;
        d
    };
    desc.owns_gop_fb = id.head == 0;
    desc.push_mode(active);
    if let Some(listed) = inventory {
        if listed.fingerprint != 0 { desc.fingerprint = listed.fingerprint; }
        let len = listed.monitor.len().min(desc.name.len());
        desc.name[..len].copy_from_slice(&listed.monitor.as_bytes()[..len]);
        desc.name_len = len as u8;
        for &m in &listed.modes {
            desc.push_mode(OutputMode {
                preferred: listed.native == Some(m), ..OutputMode::new(m.width, m.height, m.refresh_mhz)
            });
        }
    }
    (desc, active)
}

impl<A: NvDisplayAccess> DisplayHeadDriver for NvDisplayDriver<A> {
    fn gpu_id(&self) -> GpuId { self.gpu }

    fn probe_outputs(&mut self) -> Option<Vec<OutputDescriptor>> {
        let gpu = self.gpu;
        let firmware = self.firmware;
        let shared = self.shared_primary;
        let result = self.access.with_device(|dev| {
            let aux = !shared && dev.abi_profile().display_aux_confirmed();
            if aux && dev.poll_display_hotplug().is_err() { return None }
            let layout = dev.display_layout().clone();
            let inventory = dev.display_inventory();
            let clock = (dev.output_size(), dev.scanout_interval_ns());
            let mut active = [None; MAX_HEADS];
            let mut outputs = Vec::new();
            for head in layout.heads.iter().flatten().filter(|h| h.connected && h.active) {
                let primary = head.head_id == 0;
                let edid = if aux { dev.read_display_edid(head.display_id).ok() } else { None };
                let (d, mode) = nv_output(gpu, head, inventory.as_ref().filter(|_| primary),
                    edid.as_ref(), clock.1.filter(|_| primary));
                active[usize::from(head.head_id)] = Some((d.id, mode));
                outputs.push(d);
            }
            if outputs.is_empty() && !aux {
                let mut d = firmware_output(gpu, 0, firmware.w, firmware.h);
                d.owns_gop_fb = true;
                active[0] = Some((d.id, d.preferred_mode()?));
                outputs.push(d);
            }
            let pitch_scanout = dev.abi_profile().kind == makepad_os_nv::regs::FirmwareAbiKind::MockBlackwell;
            Some((outputs, active, clock, pitch_scanout))
        }).flatten();
        self.reprobe = result.is_none();
        let (outputs, active, clock, pitch_scanout) = result?;
        self.active = active;
        self.pitch_scanout = pitch_scanout;
        self.primary_clock = clock;
        Some(outputs)
    }

    fn poll_hotplug(&mut self) -> bool {
        if self.reprobe { return true }
        let shared = self.shared_primary;
        let clock = self.primary_clock;
        self.reprobe = self.access.with_device(|dev| {
            clock != (dev.output_size(), dev.scanout_interval_ns())
                || (!shared && dev.abi_profile().display_aux_confirmed() && dev.poll_display_hotplug().unwrap_or(false))
        }).unwrap_or(false);
        self.reprobe
    }

    fn active_mode(&self, id: OutputId) -> Option<OutputMode> {
        let (known, mode) = self.active.get(usize::from(id.head)).copied().flatten()?;
        (known == id).then_some(mode)
    }

    fn format(&self, _id: OutputId) -> BridgePixelFormat {
        match self.firmware.format {
            SurfaceFormat::Rgba8 => BridgePixelFormat::Rgba8Unorm,
            _ => BridgePixelFormat::Bgra8Unorm,
        }
    }

    fn supports(&self, id: OutputId, surface: ScanoutSurface) -> bool {
        self.target(id, surface).is_some()
    }

    fn set_waker(&mut self, wake: Arc<dyn Fn() + Send + Sync>) { self.wake = Some(wake); }

    fn wakes_on_latch(&self, id: OutputId) -> bool { id.head == 0 && self.irq.is_some() }

    fn external_latch(&mut self, id: OutputId) -> Option<u64> {
        if !self.shared_primary || id.head != 0 { return None }
        self.access.with_device(|dev| (dev.output() == makepad_os_nv::OutputMode::Physical).then(|| dev.flip_completed()))
            .flatten().filter(|&n| n != 0)
    }

    fn acquire_head(&mut self, id: OutputId, mode: OutputMode) -> bool {
        if self.active_mode(id) != Some(mode) { return false }
        if self.shared_primary && id.head == 0 { return true }
        let Some(firmware) = self.mode(id) else { return false };
        let wake = self.wake.as_ref().zip(self.access.transport()).filter(|_| id.head == 0);
        let Some(Ok(irq)) = self.access.with_device(|dev| {
            dev.ensure_head_scanout(id.head, firmware, wake.is_some())?;
            Ok::<_, makepad_os_nv::NvError>(dev.fence_irq_handle().filter(|_| dev.scanout_wakes_on_latch()))
        }) else {
            self.reprobe = true;
            return false;
        };
        if let (Some((notify, transport)), Some(irq)) = (wake, irq) {
            if self.irq.is_none() { self.irq = LatchIrq::start(transport, irq, notify.clone()); }
        }
        true
    }

    fn try_flip(&mut self, id: OutputId, surface: ScanoutSurface) -> Result<bool, String> {
        let target = self.target(id, surface).ok_or("incompatible NVIDIA scanout surface or head")?;
        let i = usize::from(id.head);
        if !matches!(self.flips[i], NvFlip::Idle) { return Ok(false) }
        let snapshot = self.irq.as_ref().filter(|_| i == 0).and_then(LatchIrq::snapshot);
        let Some(result) = self.access.with_device(|dev| dev.try_flip_head(id.head, &target)) else { return Ok(false) };
        let Some(seq) = result.map_err(|e| format!("NVIDIA flip: {e:?}"))? else { return Ok(false) };
        self.flips[i] = NvFlip::Pending(seq);
        self.arm(snapshot);
        Ok(true)
    }

    fn poll_flip_done(&mut self, id: OutputId, now_ns: u64) -> Result<Option<FlipStamp>, String> {
        let i = usize::from(id.head);
        let Some(NvFlip::Pending(seq)) = self.flips.get(i).copied() else { return Ok(None) };
        let snapshot = self.irq.as_ref().filter(|_| i == 0).and_then(LatchIrq::snapshot);
        let Some(result) = self.access.with_device(|dev| dev.poll_head_scanout(id.head, None)) else { return Ok(None) };
        let (_, done, _) = result.map_err(|e| format!("NVIDIA latch: {e:?}"))?;
        if done < seq {
            self.arm(snapshot);
            return Ok(None);
        }
        self.flips[i] = NvFlip::Idle;
        Ok(Some(FlipStamp { flip_ns: now_ns, vblank_seq: done }))
    }

    fn release_head(&mut self, id: OutputId) -> bool {
        if self.shared_primary && id.head == 0 { return true }
        let Some(flip) = self.flips.get_mut(usize::from(id.head)) else { return false };
        if matches!(flip, NvFlip::Unconfirmed) { return false }
        let Some(restored) = self.access.with_device(|dev| {
            if let NvFlip::Pending(seq) = *flip {
                let (_, done, _) = dev.poll_head_scanout(id.head, None)?;
                if done < seq { return Ok(None) }
                *flip = NvFlip::Idle;
            }
            if id.head == 0 { dev.poll_release_scanout() } else { dev.release_head_scanout(id.head).map(Some) }
        }) else { return false };
        match restored {
            Ok(Some(true)) => true,
            Ok(None) => false,
            result => {
                eprintln!("[display] {id:?} NVIDIA release unconfirmed: {result:?}");
                *flip = NvFlip::Unconfirmed;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu_bridge::{tests::{test_bridge, MockGpu}, BridgeGpu, BridgeRequest};
    use crate::gpu_exec::bridge::ConsumerUse;
    use makepad_os_core::display_layout::VirtualPanels;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Mock {
        plugged: u8,
        changed: bool,
        stall: u8,
        opened: [u32; 2],
        released: [u32; 2],
        flips: [u32; 2],
    }

    struct Driver(Arc<Mutex<Mock>>);

    impl DisplayHeadDriver for Driver {
        fn gpu_id(&self) -> GpuId { GpuId(3) }

        fn probe_outputs(&mut self) -> Option<Vec<OutputDescriptor>> {
            let mask = self.0.lock().unwrap().plugged;
            Some((0..2).filter(|i| mask & (1 << i) != 0).map(|i| firmware_output(self.gpu_id(), i, 64, 64)).collect())
        }

        fn poll_hotplug(&mut self) -> bool { std::mem::take(&mut self.0.lock().unwrap().changed) }

        fn acquire_head(&mut self, id: OutputId, mode: OutputMode) -> bool {
            if mode != OutputMode::new(64, 64, 60_000) { return false }
            self.0.lock().unwrap().opened[id.head as usize] += 1;
            true
        }

        fn try_flip(&mut self, id: OutputId, _: ScanoutSurface) -> Result<bool, String> {
            self.0.lock().unwrap().flips[id.head as usize] += 1;
            Ok(true)
        }

        fn poll_flip_done(&mut self, id: OutputId, now_ns: u64) -> Result<Option<FlipStamp>, String> {
            let latched = self.0.lock().unwrap().stall & (1 << id.head) == 0;
            Ok(latched.then_some(FlipStamp { flip_ns: now_ns, vblank_seq: 1 }))
        }

        fn release_head(&mut self, id: OutputId) -> bool {
            self.0.lock().unwrap().released[id.head as usize] += 1;
            true
        }
    }

    struct Color(u8);

    impl ScanoutBuffer for Color {
        fn pixels(&self) -> Option<Vec<u8>> { Some(vec![self.0; 64 * 64 * 4]) }
    }

    fn image(color: u8) -> DisplayImage {
        let surface = ScanoutSurface {
            address: u64::from(color) * 4096, pitch: 256, width: 64, height: 64,
            format: BridgePixelFormat::Bgra8Unorm, layout: SurfaceLayout::Pitch,
        };
        DisplayImage { gpu: GpuId(3), surface, copy_va: surface.address, buffer: Arc::new(Color(color)) }
    }

    fn frame(generation: u64, x: u32) -> OutputFrame {
        OutputFrame {
            generation, dirty: SliceRect { x, y: 1, width: 1, height: 2 },
            composed: image(generation as u8), window: None,
        }
    }

    #[test]
    fn nv_inventory_keeps_real_connectors_and_the_active_timing() {
        use makepad_os_nv::disp_gb202::ScanoutMode;
        let head = DisplayHead {
            head_id: 0, display_id: 0x40, connector: ConnectorKind::Hdmi, connected: true, active: true,
            mode: makepad_os_core::edid::DisplayMode {
                hactive: 1920, vactive: 1080, hfp: 280, vfp: 45, pixel_hz: 297_000_000, ..Default::default()
            },
            rect: Default::default(), scale_pct: 150, vrr: None, brightness_pct: None, name: [0; 13], name_len: 0,
        };
        let native = ScanoutMode::of(&head.mode);
        let active = ScanoutMode { refresh_mhz: 59_940, frame_period_ns: 16_683_350, ..native };
        let inventory = DisplayInventory {
            active, native: Some(native), modes: vec![active, native], connector: "HDMI".into(),
            bus: String::new(), monitor: "panel".into(), fingerprint: 42,
        };
        let (first, mode) = nv_output(GpuId(3), &head, Some(&inventory), None, None);
        assert_eq!(first.id, OutputId { gpu_id: 3, display_id: 0x40, head: 0 });
        assert!(first.owns_gop_fb);
        assert_eq!((first.fingerprint, first.name_str(), first.scale_pct), (42, "panel", 150));
        assert_eq!(mode.refresh_mhz, 59_940);
        assert_eq!(first.preferred_mode().unwrap().refresh_mhz, 120_000);
        let other = DisplayHead { head_id: 1, display_id: 0x80, connector: ConnectorKind::DisplayPort, ..head };
        let (second, mode) = nv_output(GpuId(3), &other, None, None, None);
        assert_eq!(second.id, OutputId { gpu_id: 3, display_id: 0x80, head: 1 });
        assert!(!second.owns_gop_fb);
        assert_eq!(mode.refresh_mhz, 120_000);
    }

    #[cfg(feature = "cpu-gop")]
    #[test]
    fn nv_two_heads_latch_block_linear_surfaces_independently() {
        use makepad_os_nv::{mock_disp::MockDispConfig, mock_disp_aux::mock_edid, mock_hw::MockConfig, NvConfig, SimNvTransport};
        struct Access<'a>(NvDevice<'a, SimNvTransport>);
        impl NvDisplayAccess for Access<'_> {
            type Transport = SimNvTransport;
            fn with_device<R>(&mut self, f: impl FnOnce(&mut NvDevice<'_, SimNvTransport>) -> R) -> Option<R> {
                Some(f(&mut self.0))
            }
        }
        let cfg = MockDispConfig {
            fb_phys: 0x1_0000_0000, fb_in_vram: false, w: 64, h: 64, pitch: 256,
            format: makepad_os_nv::disp::WINDOW_FORMAT_X8R8G8B8, refresh_hz: 50, fw_window: 0,
        };
        let tx = SimNvTransport::new(MockConfig { disp: Some(cfg), ..MockConfig::default() });
        let fb = tx.dma_alloc(2 * 64 * 256, 0).unwrap();
        assert_eq!(fb.dma, cfg.fb_phys);
        let other = MockDispConfig { fw_window: 2, fb_phys: fb.dma + 64 * 256, refresh_hz: 100, ..cfg };
        tx.with_hw(|hw, _| hw.display().unwrap().add_head(other, 2, &mock_edid(&other, b"second")));
        let vblank = || tx.with_hw(|hw, mem| hw.display().unwrap().vblank(mem));
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let mode = FirmwareMode { w: 64, h: 64, format: SurfaceFormat::Bgra8 };
        let mut allocate = || {
            let ptr = dev.alloc_vram(Surface3d::blocklinear_bytes(64, 64, mode.format), 4096).unwrap();
            let target = Surface3d::color_blocklinear(ptr, 64, 64, mode.format).unwrap();
            ScanoutSurface { address: ptr.0, layout: target.layout, pitch: target.pitch, ..image(0).surface }
        };
        let (a, b) = (allocate(), allocate());
        let mut driver = NvDisplayDriver::new(GpuId(3), mode, Access(dev));
        let outputs = driver.probe_outputs().unwrap();
        assert_eq!(outputs.len(), 2);
        let (left, right) = (outputs[0].id, outputs[1].id);
        assert_ne!(driver.active_mode(left), driver.active_mode(right));
        assert_eq!(outputs[1].name_str(), "second");
        for id in [left, right] {
            assert!(driver.acquire_head(id, driver.active_mode(id).unwrap()));
        }
        let linear = ScanoutSurface { layout: SurfaceLayout::Pitch, ..a };
        assert!(driver.supports(right, linear));
        driver.pitch_scanout = false;
        assert!(!driver.supports(right, linear));
        assert!(!driver.supports(right, ScanoutSurface { pitch: a.pitch + 64, ..a }));
        assert!(driver.try_flip(left, a).unwrap());
        assert!(driver.try_flip(right, b).unwrap());
        assert!(!driver.try_flip(right, a).unwrap());
        assert!(driver.poll_flip_done(left, 1).unwrap().is_none());
        vblank();
        assert_eq!(driver.poll_flip_done(right, 2).unwrap().unwrap().vblank_seq, 1);
        assert!(driver.try_flip(right, a).unwrap());
        vblank();
        assert_eq!(driver.poll_flip_done(right, 3).unwrap().unwrap().vblank_seq, 2);
        assert_eq!(driver.poll_flip_done(left, 3).unwrap().unwrap().vblank_seq, 1);
        assert!(!driver.release_head(left));
        vblank();
        assert!(driver.release_head(left));
        // Without a further VBlank, no second-head buffer may be retired by the presenter.
        assert!(!driver.release_head(right));
        assert!(!driver.release_head(right));
        driver.access.0.shutdown().unwrap();
        tx.dma_free(fb);
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn idle_output_skip_and_flip_stall_rebuilds_only_stalled_head() {
        let state = Arc::new(Mutex::new(Mock { plugged: 3, stall: 1, ..Mock::default() }));
        let mut manager = DisplayManager::new();
        manager.add_driver(Driver(state.clone()));
        manager.reconcile();
        let left = manager.layout().placements()[0].id;
        let right = manager.layout().placements()[1].id;
        assert!(manager.present(left, frame(1, 63)).unwrap());
        assert!(!manager.present(right, frame(1, 63)).unwrap());
        manager.service(0);
        assert_eq!(state.lock().unwrap().flips, [1, 0]);
        assert!(!manager.present(left, frame(2, 64)).unwrap());
        assert!(manager.present(right, frame(2, 64)).unwrap());
        assert!(!manager.present(right, frame(2, 64)).unwrap());
        manager.service(1);
        manager.service(FLIP_STALL_NS - 1);
        assert_eq!(state.lock().unwrap().opened, [1, 1]);
        assert!(manager.request_scanout(Some(left)).is_none());
        assert_eq!(manager.request_scanout(Some(right)).unwrap().generation, 2);
        manager.service(FLIP_STALL_NS);
        assert_eq!(state.lock().unwrap().opened, [2, 1]);
        assert_eq!(state.lock().unwrap().released, [1, 0]);
        state.lock().unwrap().stall = 0;
        manager.service(FLIP_STALL_NS + 1);
        manager.service(FLIP_STALL_NS + 2);
        assert_eq!(manager.request_scanout(None).unwrap().generation, 1);
        assert_eq!(state.lock().unwrap().flips, [2, 1]);

        {
            let mut s = state.lock().unwrap();
            s.plugged = 2;
            s.changed = true;
        }
        manager.service(FLIP_STALL_NS * 2);
        assert_eq!(state.lock().unwrap().opened, [2, 1]);
        assert_eq!(state.lock().unwrap().released, [2, 0]);
        assert_eq!(manager.request_scanout(None).unwrap().id, right);
        assert!(manager.request_scanout(Some(left)).is_none());
    }

    #[test]
    fn direct_window_hands_back_on_overlay_and_capture_follows_latch() {
        let state = Arc::new(Mutex::new(Mock { plugged: 1, ..Mock::default() }));
        let mut manager = DisplayManager::new();
        manager.add_driver(Driver(state));
        manager.reconcile();
        let output = manager.topology().primary().unwrap();
        for (generation, overlay) in [(1, false), (2, true)] {
            let mut f = frame(generation, 1);
            f.window = Some(DirectWindow { image: image(9), covers_output: true, opaque: true, overlay_above: overlay });
            assert!(manager.present(output, f).unwrap());
            manager.service(generation * 2);
            assert!(!manager.primary_ready(GpuId(3)));
            assert_eq!(manager.request_scanout(None).map(|s| s.generation), (generation > 1).then_some(generation - 1));
            manager.service(generation * 2 + 1);
            let captured = manager.request_scanout(None).unwrap();
            assert_eq!(captured.direct, !overlay);
            assert_eq!(captured.pixels().unwrap(), vec![if overlay { 2 } else { 9 }; 64 * 64 * 4]);
        }
    }

    #[test]
    fn primary_flip_survives_a_busy_presenter_and_arms_once() {
        let state = Arc::new(Mutex::new(Mock { plugged: 1, ..Mock::default() }));
        let mut manager = DisplayManager::new();
        manager.add_driver(Driver(state.clone()));
        manager.reconcile();
        let displays = Arc::new(Mutex::new(manager));
        let mut flip = crate::gpu_mgr::PrimaryFlip::default();
        let gpu = GpuId(3);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = displays.lock().unwrap();
                barrier.wait();
                barrier.wait();
            });
            barrier.wait();
            let queued = flip.present(&displays, gpu, 1, Some((4096, 256, 64, 64))).0;
            barrier.wait();
            assert!(queued);
        });
        assert!(!flip.present(&displays, gpu, 2, None).0);
        displays.lock().unwrap().service(3);
        assert_eq!(flip.present(&displays, gpu, 4, None), (true, Some(4096)));
        assert_eq!(state.lock().unwrap().flips, [1, 0]);
    }

    #[test]
    fn primary_buffers_follow_hardware_latch_and_release_before_driver_removal() {
        let state = Arc::new(Mutex::new(Mock { plugged: 3, stall: 1, ..Mock::default() }));
        let mut manager = DisplayManager::new();
        manager.add_driver(Driver(state.clone()));
        manager.reconcile();
        let gpu = GpuId(3);
        assert!(manager.present_primary(gpu, 4096, 256, 64, 64, 0).unwrap());
        manager.service(1);
        assert_eq!(manager.primary_address(gpu), None);
        assert!(!manager.present_primary(gpu, 8192, 256, 64, 64, 2).unwrap());
        state.lock().unwrap().stall = 0;
        manager.service(3);
        assert_eq!(manager.primary_address(gpu), Some(4096));
        let head = manager.topology().primary().unwrap();
        assert_eq!(manager.last_flip(head), Some(FlipStamp { flip_ns: 3, vblank_seq: 1 }));
        assert!(manager.present_primary(gpu, 8192, 256, 64, 64, 4).unwrap());
        assert_eq!(manager.primary_address(gpu), Some(4096));
        manager.service(5);
        assert_eq!(manager.primary_address(gpu), Some(8192));
        assert!(manager.remove_driver(gpu));
        assert_eq!(state.lock().unwrap().released, [1, 1]);
        assert!(!manager.connected(gpu));
    }

    impl BridgeEndpoint for Arc<Mutex<MockGpu>> {
        fn try_visit(&mut self, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
            if let Ok(mut gpu) = self.try_lock() { f(&mut *gpu); }
        }
    }

    fn attach(manager: &mut DisplayManager, id: OutputId, targets: Vec<DisplayImage>)
        -> (Arc<Mutex<MockGpu>>, Arc<Mutex<MockGpu>>)
    {
        let mut source = MockGpu::default();
        let mut sink = MockGpu { id: id.gpu_id, scanout: targets.is_empty(), ..MockGpu::default() };
        let bridge = test_bridge(&mut source, &mut sink, BridgeRequest {
            width: 64, height: 64, format: BridgePixelFormat::Bgra8Unorm, consumer_use: ConsumerUse::DirectScanout,
        });
        let source = Arc::new(Mutex::new(source));
        let sink = Arc::new(Mutex::new(sink));
        let peer = PeerOutput::new(bridge, Box::new(source.clone()), Box::new(sink.clone()), targets);
        assert!(manager.attach_peer(id, peer).is_ok());
        (source, sink)
    }

    fn remote(generation: u64, x: u32) -> OutputFrame {
        let mut f = frame(generation, x);
        f.composed.gpu = GpuId(0);
        f
    }

    #[test]
    fn peer_dma_overlaps_pending_flip_and_unplug_retains_the_in_flight_source() {
        let state = Arc::new(Mutex::new(Mock { plugged: 1, stall: 1, ..Mock::default() }));
        let mut manager = DisplayManager::new();
        manager.add_driver(Driver(state.clone()));
        manager.reconcile();
        let id = manager.topology().primary().unwrap();
        let (source, sink) = attach(&mut manager, id, Vec::new());
        let mut tiled = remote(1, 0);
        tiled.composed.surface.layout = SurfaceLayout::BlockLinear { gob_height_log2: 1 };
        assert!(manager.present(id, tiled).is_err());
        assert!(!manager.present(id, remote(1, 64)).unwrap());
        manager.service(0);
        assert_eq!(source.lock().unwrap().submitted, 0);
        assert!(manager.present(id, remote(2, 0)).unwrap());
        manager.service(1);
        source.lock().unwrap().done = 1;
        manager.service(2);
        assert_eq!(state.lock().unwrap().flips, [1, 0]);
        let next = remote(3, 0);
        let pinned = Arc::downgrade(&next.composed.buffer);
        assert!(manager.present(id, next).unwrap());
        manager.service(3);
        assert_eq!(source.lock().unwrap().submitted, 2);
        assert!(manager.request_scanout(None).is_none());
        state.lock().unwrap().stall = 0;
        manager.service(4);
        assert_eq!(manager.request_scanout(None).unwrap().generation, 2);
        state.lock().unwrap().plugged = 0;
        manager.reconcile();
        manager.service(5);
        manager.drain_retired(5);
        assert!(pinned.upgrade().is_some());
        assert_eq!(sink.lock().unwrap().maps, 3);
        source.lock().unwrap().done = 2;
        manager.service(6);
        manager.drain_retired(6);
        assert!(pinned.upgrade().is_none());
        assert_eq!(source.lock().unwrap().maps, 0);
        assert_eq!(sink.lock().unwrap().maps, 0);
    }

    #[test]
    fn peer_local_copy_waits_for_both_engines_and_alternates_targets() {
        let state = Arc::new(Mutex::new(Mock { plugged: 1, ..Mock::default() }));
        let mut manager = DisplayManager::new();
        manager.add_driver(Driver(state.clone()));
        manager.reconcile();
        let id = manager.topology().primary().unwrap();
        let (source, sink) = attach(&mut manager, id, vec![image(8), image(9)]);
        let mut capture = None;
        for generation in 1..=2 {
            let now = generation * 10;
            assert!(manager.present(id, remote(generation, 1)).unwrap());
            manager.service(now);
            assert_eq!(sink.lock().unwrap().submitted, generation - 1);
            source.lock().unwrap().done = generation;
            manager.service(now + 1);
            assert_eq!(sink.lock().unwrap().submitted, generation);
            manager.service(now + 2);
            assert_eq!(state.lock().unwrap().flips[0], generation as u32 - 1);
            sink.lock().unwrap().done = generation;
            manager.service(now + 3);
            manager.service(now + 4);
            let scan = manager.request_scanout(None).unwrap();
            assert_eq!(scan.generation, generation);
            assert_eq!(scan.surface.address, (generation + 7) * 4096);
            if generation == 1 { capture = scan.capture_job(); }
        }
        // The second target is on screen. The first is no longer the front, but
        // the capture worker has not read it yet. Do not copy over either.
        assert!(manager.present(id, remote(3, 1)).unwrap());
        manager.service(30);
        source.lock().unwrap().done = 3;
        manager.service(31);
        assert_eq!(sink.lock().unwrap().submitted, 2);
        let saved = capture.unwrap()().unwrap();
        assert_eq!((saved.generation, saved.pixels[0]), (1, 8));
        manager.service(32);
        assert_eq!(sink.lock().unwrap().submitted, 3);
        sink.lock().unwrap().done = 3;
        manager.service(33);
        manager.service(34);
        assert_eq!(manager.request_scanout(None).unwrap().generation, 3);
        assert!(manager.remove_driver(GpuId(id.gpu_id)));
        assert_eq!(source.lock().unwrap().maps, 0);
        assert_eq!(sink.lock().unwrap().maps, 0);
    }

    #[test]
    fn virtual_head_keeps_newest_completed_frame_on_its_own_clock() {
        let mut manager = DisplayManager::new();
        let id = OutputId { gpu_id: 3, display_id: 7, head: 0 };
        let spec = VirtualDisplay { width: 64, height: 64, refresh_mhz: 100_000, panels: VirtualPanels::Off };
        assert!(manager.set_virtual_head(Some((id, spec)), 0));
        assert!(manager.present(id, frame(1, 0)).unwrap());
        manager.service(0);
        assert!(manager.present(id, frame(2, 0)).unwrap());
        assert!(manager.present(id, frame(3, 0)).unwrap());
        manager.service(9_999_999);
        assert_eq!(manager.request_scanout(None).unwrap().generation, 1);
        manager.service(10_000_000);
        assert_eq!(manager.request_scanout(Some(id)).unwrap().pixels().unwrap()[0], 3);
    }
}
