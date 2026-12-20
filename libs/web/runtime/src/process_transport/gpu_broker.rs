#![forbid(unsafe_code)]
//! The host's canvas-2D GPU service for site processes, and its check of every GPU surface a
//! site names. A site holds only opaque handles this host issued: a frame it names resolves
//! through the host surface registry against all seven facts of its grant, and what reaches
//! the compositor is the host's own backing and lease. No native handle comes from a site.
use super::{invalid, Authority, Caller, Client, Packet, Result, WireIn, WireOut, MAX_PACKET};
use crate::embedded_navigation::FrameResponses;
use crate::{BrokerOp, CapabilityScope, ProcessIncarnation};
use makepad_web_net::Origin;
use makepad_web_types::{
    self as wt,
    gpu_surface::{GpuSurfaceRegistry, SurfaceAccess, SurfaceGrant, SurfaceOp, SurfaceOps},
    ExternalSurfaceId, FilterOp, GpuCanvas2dClip, GpuCanvas2dDraw, GpuCanvas2dOp, GpuCanvas2dShadow, GpuCanvas2dSource,
    GpuCanvasBacking, GpuCompositeOp, SurfaceLeaseToken, SurfaceSlotId,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

pub(super) const GPU_CREATE_DEVICE: u8 = 64;
pub(super) const GPU_BATCH: u8 = 65;
pub(super) const GPU_PRESENT: u8 = 66;
pub(super) const GPU_READBACK: u8 = 67;
pub(super) const GPU_CLOSE: u8 = 68;

/// Bumped on every change of these messages.
const VERSION: u16 = 1;
/// Entries of one batch and ops of one draw; a site splits more over several batches.
const MAX_ENTRIES: usize = 1 << 16;
const MAX_OPS: usize = 1 << 20;
const MAX_FILTERS: usize = 256;
// The smallest entry (`Destroy`), op (`PutPixels` of nothing) and filter (`Blur`).
const MIN_ENTRY_BYTES: usize = 9;
const MIN_OP_BYTES: usize = 21;
const MIN_FILTER_BYTES: usize = 5;
const MAX_MESSAGE_BYTES: usize = 1024;

const COMPOSITES: [GpuCompositeOp; 27] = {
    use GpuCompositeOp::*;
    [SourceOver, SourceIn, SourceOut, SourceAtop, DestinationOver, DestinationIn, DestinationOut, DestinationAtop,
        Lighter, Copy, Xor, Multiply, Screen, Overlay, Darken, Lighten, ColorDodge, ColorBurn, HardLight, SoftLight,
        Difference, Exclusion, Hue, Saturation, Color, Luminosity, Clear]
};

/// Canvas sessions keyed by process incarnation, wire and the site's context id.
#[derive(Default)]
pub(super) struct Broker {
    processes: Mutex<HashMap<u64, Arc<Mutex<Process>>>>,
    /// Processes whose endpoint threads have ended. Those threads hold this list and nothing else.
    ended: Arc<Mutex<Vec<u64>>>,
}

struct Process {
    registry: Arc<dyn GpuSurfaceRegistry>,
    wires: HashMap<u64, Wire>,
}

/// The document on one wire as the host knows it: its origin and its placement.
struct Wire {
    doc: u64,
    origin: Origin,
    // Held, the placement's allocation is never another's while this compares against it.
    placement: Option<Weak<FrameResponses>>,
    sessions: HashMap<u64, Session>,
}

struct Session {
    // Frames drop before the device that made them.
    canvases: HashMap<u64, Canvas>,
    device: Box<dyn wt::GpuDevice>,
}

struct Canvas {
    surface: wt::GpuSurfaceId,
    handle: wt::CanvasHandle,
    /// Whether script of the document may read the pixels back. Never comes back once lost.
    origin_clean: bool,
    resource_gen: u64,
    /// The surface incarnation and readability the registry holds a grant for.
    granted: Option<(u64, bool)>,
    /// The host revoked the grant: the canvas is never presented again.
    revoked: bool,
    /// The last presented frame, as the compositor gets it.
    frame: Option<wt::GpuCanvasSurface>,
}

/// What the host knows of a request's sender, as a grant and an access state it.
struct Facts {
    process: u64,
    context: u64,
    placement: u64,
    doc: u64,
    origin: String,
}

impl Facts {
    fn access(&self, op: SurfaceOp, surface_incarnation: u64, resource_gen: u64) -> SurfaceAccess<'_> {
        SurfaceAccess {
            process_incarnation: self.process, browser_context: self.context, placement_id: self.placement,
            doc_incarnation: self.doc, origin: &self.origin, op, surface_incarnation, resource_gen,
        }
    }
}

thread_local! {
    // The endpoint threads a process's requests run on end with that process.
    static SERVED: RefCell<Vec<Served>> = const { RefCell::new(Vec::new()) };
}

struct Served {
    ended: Weak<Mutex<Vec<u64>>>,
    process: u64,
}

impl Drop for Served {
    // Runs as its thread ends, where the HAL's own thread-locals may be gone: it only notes
    // the process, and its devices drop on the broker's next call.
    fn drop(&mut self) {
        if let Some(ended) = self.ended.upgrade() { lock(&ended).push(self.process); }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(|e| e.into_inner()) }

fn next_doc() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

// Handles of this service take the upper half of the host's canvas handle space, so a grant
// of its never lands on one `HostGpuSurfaceBroker::issue_canvas_handle` made.
fn issue_handle() -> wt::CanvasHandle {
    static LAST: AtomicU64 = AtomicU64::new(0);
    wt::CanvasHandle(1 << 63 | (LAST.fetch_add(1, Ordering::Relaxed) + 1))
}

fn rgba_len(width: u32, height: u32) -> Option<u64> { (u64::from(width) * u64::from(height)).checked_mul(4) }

fn unit(v: f32) -> bool { (0.0..=1.0).contains(&v) }

type Device<T> = std::result::Result<T, wt::GpuError>;

enum Request {
    Create,
    Batch(Vec<Step>),
    Present(u64),
    Readback(u64, [u32; 4]),
    Close,
}

/// One batch entry. Canvases are named by the site's own ids, also as draw sources.
enum Step {
    Create { canvas: u64, width: u32, height: u32, alpha: bool },
    Resize { canvas: u64, width: u32, height: u32 },
    Destroy { canvas: u64 },
    /// `leases`: for each lease source, its op and the host surface and revision it names.
    Draw { canvas: u64, ops: Vec<GpuCanvas2dOp>, leases: Vec<(usize, ExternalSurfaceId, u64)> },
}

impl Broker {
    /// Serves one request of a live wire. Everything it says is decoded and authorized before
    /// anything runs; a device failure is answered, a refusal fails the request.
    pub(super) fn request(&self, authority: &Authority, packet: Packet) -> Result<Vec<u8>> {
        if packet.bytes.len() > MAX_PACKET { return Err(invalid()); }
        self.prune();
        let caller = authority.caller(packet.id)?;
        let backend = authority.host.services.gpu_backend.clone().ok_or_else(invalid)?;
        let registry = backend.surface_registry().ok_or_else(invalid)?;
        let api = wt::Web3dApi::WebGpu;
        authority.authorize_once(
            CapabilityScope::GpuSurfacePool { origin: caller.origin.clone(), api, vram_quota_bytes: backend.limits().max_vram_bytes_per_origin },
            BrokerOp::Gpu { origin: caller.origin.clone(), api, bytes: 0 })?;
        let mut input = WireIn::new(&packet.bytes);
        if input.u16()? != VERSION { return Err(invalid()); }
        let context = input.u64()?;
        let request = match packet.kind {
            GPU_CREATE_DEVICE => Request::Create,
            GPU_BATCH => Request::Batch(steps(&mut input)?),
            GPU_PRESENT => Request::Present(input.u64()?),
            GPU_READBACK => Request::Readback(input.u64()?, [input.u32()?, input.u32()?, input.u32()?, input.u32()?]),
            GPU_CLOSE => Request::Close,
            _ => return Err(invalid()),
        };
        input.end()?;

        let process = self.process(authority.peer.process_incarnation.0, registry);
        let mut process = lock(&process);
        process.forget_closed(authority);
        let registry = process.registry.clone();
        let wire = process.wire(authority, &caller);
        let facts = Facts {
            process: authority.peer.process_incarnation.0, context: authority.peer.context_id.0, placement: caller.wire,
            doc: wire.doc, origin: caller.origin.to_string(),
        };
        let answer = match request {
            Request::Create => {
                // The origin is the host's, never the request's. A 2D canvas draws through WebGPU.
                if wire.sessions.contains_key(&context) || matches!(caller.origin, Origin::Opaque(_)) { return Err(invalid()); }
                match backend.create_device(&facts.origin, api) {
                    Ok(device) if device.supports_canvas2d() => {
                        wire.sessions.insert(context, Session { canvases: HashMap::new(), device });
                        Ok(done())
                    }
                    Ok(_) => Err(wt::GpuError::Unsupported("GPU canvas 2D".into())),
                    Err(e) => Err(e),
                }
            }
            Request::Batch(mut steps) => {
                let session = wire.sessions.get_mut(&context).ok_or_else(invalid)?;
                session.authorize(&mut steps, &*registry, &facts)?;
                session.execute(steps, &*registry).map(|()| done())
            }
            Request::Present(canvas) => wire.sessions.get_mut(&context).ok_or_else(invalid)?.present(canvas, &*registry, &facts)?,
            Request::Readback(canvas, rect) => wire.sessions.get_mut(&context).ok_or_else(invalid)?.readback(canvas, rect)?,
            Request::Close => {
                wire.sessions.remove(&context).ok_or_else(invalid)?.retire(&*registry);
                Ok(done())
            }
        };
        match answer {
            Ok(mut out) => out.finish(),
            Err(e) => failure(&e),
        }
    }

    /// Checks a canvas frame a site put in a scene. A frame naming a host surface must name a
    /// canvas this service presented for the same process, document, origin and placement, at
    /// the revision and lease the registry holds; it is replaced by the host's own frame. The
    /// site's own CPU pixels pass when their size matches, without any lease they name.
    pub(super) fn resolve(&self, authority: &Authority, wire: u64, surface: &mut wt::GpuCanvasSurface) -> Result<()> {
        let handle = match &surface.backing {
            GpuCanvasBacking::CpuRgba8 { pixels, .. } => {
                if rgba_len(surface.width, surface.height) != Some(pixels.len() as u64) { return Err(invalid()); }
                surface.lease = None;
                return Ok(());
            }
            // From a site this can only be a handle the host issued; any other is refused.
            GpuCanvasBacking::SharedNative { handle, .. } => wt::CanvasHandle(*handle),
        };
        self.prune();
        let caller = authority.caller(wire)?;
        let token = surface.lease_token().ok_or_else(invalid)?;
        let process = lock(&self.processes).get(&authority.peer.process_incarnation.0).cloned().ok_or_else(invalid)?;
        let mut process = lock(&process);
        let registry = process.registry.clone();
        let wire = process.wire(authority, &caller);
        let facts = Facts {
            process: authority.peer.process_incarnation.0, context: authority.peer.context_id.0, placement: caller.wire,
            doc: wire.doc, origin: caller.origin.to_string(),
        };
        let access = facts.access(SurfaceOp::Present, token.slot.surface_incarnation, surface.frame_id);
        let lease = registry.resolve(ExternalSurfaceId::Canvas(handle), &access).map_err(|_| invalid())?;
        let frame = wire.sessions.values().flat_map(|s| s.canvases.values()).find(|c| c.handle == handle)
            .and_then(|c| c.frame.as_ref()).filter(|f| lease == token && f.lease_token() == Some(lease)).ok_or_else(invalid)?;
        *surface = frame.clone();
        Ok(())
    }

    /// Drops what a dead process held: its grants at once, then its sessions. Memory a
    /// submitted frame still reads stays with its lease until the frame's fence completes.
    pub(super) fn retire_process(&self, process: ProcessIncarnation) {
        let Some(held) = lock(&self.processes).remove(&process.0) else { return };
        let mut held = lock(&held);
        held.registry.revoke_process(process.0);
        let wires = std::mem::take(&mut held.wires);
        for wire in wires.into_values() { wire.retire(&*held.registry); }
    }

    fn prune(&self) {
        let ended = std::mem::take(&mut *lock(&self.ended));
        for process in ended { self.retire_process(ProcessIncarnation(process)); }
    }

    fn process(&self, process: u64, registry: Arc<dyn GpuSurfaceRegistry>) -> Arc<Mutex<Process>> {
        let ended = Arc::downgrade(&self.ended);
        let _ = SERVED.try_with(|served| {
            let mut served = served.borrow_mut();
            served.retain(|s| s.ended.strong_count() > 0);
            if !served.iter().any(|s| s.process == process && s.ended.ptr_eq(&ended)) { served.push(Served { ended, process }); }
        });
        lock(&self.processes).entry(process)
            .or_insert_with(|| Arc::new(Mutex::new(Process { registry, wires: HashMap::new() }))).clone()
    }
}

impl Process {
    fn forget_closed(&mut self, authority: &Authority) {
        let closed: Vec<u64> = {
            let live = authority.tabs.lock().unwrap();
            self.wires.keys().filter(|wire| !live.contains_key(wire)).copied().collect()
        };
        for wire in closed {
            if let Some(wire) = self.wires.remove(&wire) { wire.retire(&*self.registry); }
        }
    }

    /// The wire as it is now. Another origin or placement on it is another document: what the
    /// last one held goes, with its grants.
    fn wire(&mut self, authority: &Authority, caller: &Caller) -> &mut Wire {
        let placement = authority.placements.for_wire(caller.wire);
        let same = |wire: &Wire| wire.origin == caller.origin && match (&wire.placement, &placement) {
            (Some(held), Some(now)) => std::ptr::eq(held.as_ptr(), Arc::as_ptr(now)),
            (None, None) => true,
            _ => false,
        };
        if self.wires.get(&caller.wire).is_some_and(|wire| !same(wire)) {
            if let Some(old) = self.wires.remove(&caller.wire) { old.retire(&*self.registry); }
        }
        self.wires.entry(caller.wire).or_insert_with(|| Wire {
            doc: next_doc(), origin: caller.origin.clone(), placement: placement.as_ref().map(Arc::downgrade),
            sessions: HashMap::new(),
        })
    }
}

impl Wire {
    fn retire(self, registry: &dyn GpuSurfaceRegistry) {
        for session in self.sessions.into_values() { session.retire(registry); }
    }
}

impl Session {
    // Grants go before the device and frames behind them drop.
    fn retire(self, registry: &dyn GpuSurfaceRegistry) {
        for canvas in self.canvases.values() { registry.revoke(ExternalSurfaceId::Canvas(canvas.handle)); }
    }

    fn canvas(&mut self, canvas: u64) -> std::result::Result<&mut Canvas, wt::GpuError> {
        self.canvases.get_mut(&canvas).ok_or_else(|| wt::GpuError::Validation("unknown canvas".into()))
    }

    /// Checks every canvas a batch names, in order, and resolves each lease source through the
    /// registry for sampling. A source script may not read back taints what it is drawn into.
    fn authorize(&self, steps: &mut [Step], registry: &dyn GpuSurfaceRegistry, facts: &Facts) -> Result<()> {
        let mut known: HashSet<u64> = self.canvases.keys().copied().collect();
        for step in steps {
            let present = match step {
                Step::Create { canvas, .. } => known.insert(*canvas),
                Step::Resize { canvas, .. } => known.contains(canvas),
                Step::Destroy { canvas } => known.remove(canvas),
                Step::Draw { canvas, ops, leases } => {
                    let sources = ops.iter().all(|op| match op {
                        GpuCanvas2dOp::DrawImage { source: GpuCanvas2dSource::Canvas(id), .. } => known.contains(&id.0),
                        _ => true,
                    });
                    for &(index, surface, resource_gen) in leases.iter() {
                        let Some(GpuCanvas2dOp::DrawImage { source: GpuCanvas2dSource::Lease(token), origin_clean, .. }) = ops.get_mut(index)
                            else { return Err(invalid()) };
                        let access = |op| facts.access(op, token.slot.surface_incarnation, resource_gen);
                        if registry.resolve(surface, &access(SurfaceOp::Sample)) != Ok(*token) { return Err(invalid()); }
                        *origin_clean &= registry.resolve(surface, &access(SurfaceOp::Readback)).is_ok();
                    }
                    sources && known.contains(canvas)
                }
            };
            if !present { return Err(invalid()); }
        }
        Ok(())
    }

    /// Runs an authorized batch in order. A failing step ends it; the steps before it stay.
    fn execute(&mut self, steps: Vec<Step>, registry: &dyn GpuSurfaceRegistry) -> Device<()> {
        for step in steps {
            match step {
                Step::Create { canvas, width, height, alpha } => {
                    let surface = self.device.create_canvas_surface(wt::CanvasSurfaceDesc {
                        width, height, format: wt::GpuTextureFormat::Bgra8Unorm, alpha, depth: false, antialias: false,
                        premultiplied_alpha: false, ..Default::default()
                    })?;
                    self.canvases.insert(canvas, Canvas {
                        surface, handle: issue_handle(), origin_clean: true, resource_gen: 0, granted: None, revoked: false, frame: None,
                    });
                }
                Step::Resize { canvas, width, height } => {
                    let surface = self.canvas(canvas)?.surface;
                    self.device.resize_canvas_surface(surface, width, height)?;
                }
                Step::Destroy { canvas } => {
                    if let Some(canvas) = self.canvases.remove(&canvas) {
                        registry.revoke(ExternalSurfaceId::Canvas(canvas.handle));
                        self.device.destroy_canvas_surface(canvas.surface);
                    }
                }
                Step::Draw { canvas, mut ops, .. } => {
                    for op in &mut ops {
                        if let GpuCanvas2dOp::DrawImage { source: GpuCanvas2dSource::Canvas(id), origin_clean, .. } = op {
                            let from = self.canvas(id.0)?;
                            *origin_clean &= from.origin_clean;
                            *id = from.surface;
                        }
                    }
                    let taints = ops.iter().any(|op| matches!(op, GpuCanvas2dOp::DrawImage { origin_clean: false, .. }));
                    let target = self.canvas(canvas)?.surface;
                    self.device.canvas2d_execute(target, &ops)?;
                    if taints { self.canvas(canvas)?.origin_clean = false; }
                }
            }
        }
        Ok(())
    }

    /// Presents a canvas under its opaque handle: the first frame, or one after a resize or
    /// taint, is granted with all seven facts; later frames publish their revision and lease.
    /// The answer names the handle, revision, size and lease, never the backing.
    fn present(&mut self, canvas: u64, registry: &dyn GpuSurfaceRegistry, facts: &Facts) -> Result<Device<WireOut>> {
        let Some(entry) = self.canvases.get_mut(&canvas) else { return Err(invalid()) };
        if entry.revoked { return Err(invalid()); }
        let frame = match self.device.present_canvas(entry.surface) {
            Ok(frame) => frame,
            Err(e) => return Ok(Err(e)),
        };
        let Some(lease) = frame.lease_token() else {
            return Ok(Err(wt::GpuError::Unsupported("a canvas frame without a lease cannot be shared".into())));
        };
        let resource_gen = entry.resource_gen.checked_add(1).ok_or_else(invalid)?;
        let surface = ExternalSurfaceId::Canvas(entry.handle);
        let standing = (lease.slot.surface_incarnation, entry.origin_clean);
        if entry.granted.is_some() && registry.publish(surface, resource_gen, Some(lease)).is_err() {
            // The host took the grant back.
            entry.revoked = true;
            entry.frame = None;
            return Err(invalid());
        }
        if entry.granted != Some(standing) {
            registry.grant(surface, SurfaceGrant {
                process_incarnation: facts.process, browser_context: facts.context, placement_id: facts.placement,
                doc_incarnation: facts.doc, origin: facts.origin.clone(),
                ops: SurfaceOps { present: true, sample: true, readback: entry.origin_clean },
                surface_incarnation: standing.0, resource_gen, lease: Some(lease),
            });
            entry.granted = Some(standing);
        }
        let (width, height) = (frame.width, frame.height);
        let flip_y = match frame.backing {
            GpuCanvasBacking::SharedNative { flip_y, .. } | GpuCanvasBacking::CpuRgba8 { flip_y, .. } => flip_y,
        };
        entry.resource_gen = resource_gen;
        entry.frame = Some(frame);
        let mut out = done();
        out.u64(entry.handle.0).u64(resource_gen).u32(width).u32(height).bool(flip_y);
        put_lease(&mut out, &lease);
        Ok(Ok(out))
    }

    /// Reads pixels back for script, only from a canvas no other origin has drawn into.
    fn readback(&mut self, canvas: u64, rect: [u32; 4]) -> Result<Device<WireOut>> {
        let Some(entry) = self.canvases.get(&canvas) else { return Err(invalid()) };
        let len = rgba_len(rect[2], rect[3]).filter(|&len| len > 0 && len <= (MAX_PACKET - 5) as u64);
        let (Some(len), true) = (len, entry.origin_clean) else { return Err(invalid()) };
        let pixels = match self.device.readback_texture(wt::ReadbackTarget::Canvas(entry.surface), rect) {
            Ok(pixels) if pixels.len() as u64 == len => pixels,
            Ok(_) => return Ok(Err(wt::GpuError::Validation("readback size".into()))),
            Err(e) => return Ok(Err(e)),
        };
        let mut out = done();
        out.bytes(&pixels);
        Ok(Ok(out))
    }
}

/// An answer that went through: status zero, then its fields.
fn done() -> WireOut {
    let mut out = WireOut::default();
    out.u8(0);
    out
}

/// A device failure: its kind from one, then its message, cut at a character boundary.
fn failure(error: &wt::GpuError) -> Result<Vec<u8>> {
    let (kind, message) = match error {
        wt::GpuError::ContextLost(m) => (1, m),
        wt::GpuError::OutOfMemory(m) => (2, m),
        wt::GpuError::QuotaExceeded(m) => (3, m),
        wt::GpuError::Validation(m) => (4, m),
        wt::GpuError::ShaderCompile(m) => (5, m),
        wt::GpuError::Unsupported(m) => (6, m),
    };
    let mut end = message.len().min(MAX_MESSAGE_BYTES);
    while !message.is_char_boundary(end) { end -= 1; }
    WireOut::default().u8(kind).str(&message[..end]).finish()
}

fn put_lease(out: &mut WireOut, lease: &SurfaceLeaseToken) {
    out.u64(lease.context_id).u64(lease.process_incarnation).u64(lease.slot.surface_id.0).u64(lease.slot.surface_incarnation)
        .u16(lease.slot.slot_index).u64(lease.frame_seq).u64(lease.backing_alloc);
}

fn lease(input: &mut WireIn<'_>) -> Result<SurfaceLeaseToken> {
    let (context_id, process_incarnation) = (input.u64()?, input.u64()?);
    let slot = SurfaceSlotId { surface_id: wt::GpuSurfaceId(input.u64()?), surface_incarnation: input.u64()?, slot_index: input.u16()? };
    Ok(SurfaceLeaseToken { context_id, process_incarnation, slot, frame_seq: input.u64()?, backing_alloc: input.u64()? })
}

fn f32s<const N: usize>(input: &mut WireIn<'_>) -> Result<[f32; N]> {
    let mut out = [0.0; N];
    for v in &mut out { *v = input.f32()?; }
    Ok(out)
}

fn u32s<const N: usize>(input: &mut WireIn<'_>) -> Result<[u32; N]> {
    let mut out = [0; N];
    for v in &mut out { *v = input.u32()?; }
    Ok(out)
}

fn steps(input: &mut WireIn<'_>) -> Result<Vec<Step>> {
    let count = input.count(MIN_ENTRY_BYTES)?;
    if count > MAX_ENTRIES { return Err(invalid()); }
    // Steps grow with what decodes, never with what a count claims.
    let mut steps = Vec::new();
    for _ in 0..count {
        steps.push(match input.u8()? {
            1 => Step::Create { canvas: input.u64()?, width: input.u32()?, height: input.u32()?, alpha: input.bool()? },
            2 => Step::Resize { canvas: input.u64()?, width: input.u32()?, height: input.u32()? },
            3 => Step::Destroy { canvas: input.u64()? },
            4 => {
                let canvas = input.u64()?;
                let count = input.count(MIN_OP_BYTES)?;
                if count > MAX_OPS { return Err(invalid()); }
                let (mut ops, mut leases) = (Vec::new(), Vec::new());
                for index in 0..count { ops.push(op(input, index, &mut leases)?); }
                Step::Draw { canvas, ops, leases }
            }
            _ => return Err(invalid()),
        });
    }
    Ok(steps)
}

fn op(input: &mut WireIn<'_>, index: usize, leases: &mut Vec<(usize, ExternalSurfaceId, u64)>) -> Result<GpuCanvas2dOp> {
    Ok(match input.u8()? {
        0 => {
            let rect = u32s::<4>(input)?;
            let rgba8 = input.bytes()?;
            if rgba_len(rect[2], rect[3]) != Some(rgba8.len() as u64) { return Err(invalid()); }
            GpuCanvas2dOp::PutPixels { rect, rgba8: Arc::new(rgba8.to_vec()) }
        }
        1 => {
            let (rect, color) = (f32s::<4>(input)?, f32s::<4>(input)?);
            if !color.iter().all(|&c| unit(c)) { return Err(invalid()); }
            GpuCanvas2dOp::FillRect { rect, color, draw: draw(input)? }
        }
        2 => {
            let source = match input.u8()? {
                0 => {
                    let surface = match (input.u8()?, input.u64()?) {
                        (0, id) => ExternalSurfaceId::Video(wt::VideoHandle(id)),
                        (1, id) => ExternalSurfaceId::Canvas(wt::CanvasHandle(id)),
                        (2, id) => ExternalSurfaceId::Embedded(wt::SurfaceId(id)),
                        _ => return Err(invalid()),
                    };
                    let resource_gen = input.u64()?;
                    leases.push((index, surface, resource_gen));
                    GpuCanvas2dSource::Lease(lease(input)?)
                }
                1 => GpuCanvas2dSource::Canvas(wt::GpuSurfaceId(input.u64()?)),
                // A session has no textures of its own to draw from.
                _ => return Err(invalid()),
            };
            GpuCanvas2dOp::DrawImage {
                source, source_rect: f32s(input)?, dest_rect: f32s(input)?, smoothing: input.bool()?, origin_clean: input.bool()?,
                draw: draw(input)?,
            }
        }
        _ => return Err(invalid()),
    })
}

// A device given a negative radius or a colour or alpha past 0..=1 would misbehave.
fn draw(input: &mut WireIn<'_>) -> Result<GpuCanvas2dDraw> {
    let transform = f32s(input)?;
    let clip = match input.u8()? {
        0 => GpuCanvas2dClip::None,
        1 => GpuCanvas2dClip::Rect(u32s(input)?),
        // A mask is a texture, and a session has none.
        _ => return Err(invalid()),
    };
    let global_alpha = input.f32()?;
    let composite = *COMPOSITES.get(usize::from(input.u8()?)).ok_or_else(invalid)?;
    let count = input.count(MIN_FILTER_BYTES)?;
    if count > MAX_FILTERS { return Err(invalid()); }
    let mut filters = Vec::new();
    for _ in 0..count {
        filters.push(match input.u8()? {
            0 => FilterOp::Blur(input.f32()?),
            1 => FilterOp::ColorMatrix(f32s(input)?),
            2 => {
                let [x, y, blur] = f32s::<3>(input)?;
                let [r, g, b, a] = [input.u8()?, input.u8()?, input.u8()?, input.u8()?];
                FilterOp::DropShadow { offset: wt::Point { x, y }, blur, color: wt::Color { r, g, b, a } }
            }
            _ => return Err(invalid()),
        });
    }
    let shadow = match input.u8()? {
        0 => None,
        1 => Some(GpuCanvas2dShadow { offset: f32s(input)?, blur: input.f32()?, color: f32s(input)? }),
        _ => return Err(invalid()),
    };
    let radii = filters.iter().all(|filter| match filter {
        FilterOp::Blur(radius) | FilterOp::DropShadow { blur: radius, .. } => *radius >= 0.0,
        FilterOp::ColorMatrix(_) => true,
    });
    let shadowed = shadow.as_ref().is_none_or(|s| s.blur >= 0.0 && s.color.iter().all(|&c| unit(c)));
    if !(unit(global_alpha) && radii && shadowed) { return Err(invalid()); }
    Ok(GpuCanvas2dDraw { transform, clip, global_alpha, composite, filters, shadow })
}

/// Site processes draw their canvases in-process. A device over this protocol needs the site
/// wire to name a presented canvas by its opaque handle (it carries a shared frame as pixels),
/// and a canvas-only device that does not also offer WebGL and WebGPU.
pub(super) fn install(_: &Client, _: &mut crate::RuntimeConfig) {}

#[cfg(test)]
mod tests {
    use super::super::{tests::test_authority, HostTransportServices};
    use super::*;
    use crate::{AuthenticatedPeer, BrowserContextId, CapabilityBroker, HostGpuSurfaceBroker, HostServiceBundle};
    use makepad_web_net::{MockTransport, Url};
    use wt::{
        GpuBackend, GpuDevice, GpuFenceToken, GpuSurfaceBroker, GpuSurfaceLease, SurfacePlaneLayout, SurfaceProducerKind,
        SurfaceSlotSpec, SurfaceSlotState,
    };

    const A: &str = "https://a.test/";
    const B: &str = "https://b.test/";
    const CONTEXT: u64 = 9;
    // The GPU process every canvas frame comes from.
    const GPU_PROCESS: u64 = 1000;
    /// The native handle space of the device's frames. No part of it may reach a site.
    const NATIVE: u64 = 0x5EC2_E7FA_CE00_0000;
    const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

    /// A mock backend whose canvas frames come through the host lease core, as HAL frames do.
    struct Leasing {
        mock: wt::MockGpuBackend,
        host: Arc<HostGpuSurfaceBroker>,
    }

    impl GpuBackend for Leasing {
        fn adapter_info(&self) -> wt::SanitizedAdapterInfo { self.mock.adapter_info() }
        fn limits(&self) -> wt::GpuLimits { self.mock.limits() }
        fn create_device(&self, origin: &str, api: wt::Web3dApi) -> Device<Box<dyn GpuDevice>> {
            Ok(Box::new(Leased { rings: HashMap::new(), inner: self.mock.create_device(origin, api)?, host: self.host.clone() }))
        }
        fn destroy_origin(&self, origin: &str) { self.mock.destroy_origin(origin) }
        fn stats_snapshot(&self) -> wt::GpuServiceStats { self.mock.stats_snapshot() }
        fn surface_registry(&self) -> Option<Arc<dyn GpuSurfaceRegistry>> { Some(self.host.registry()) }
    }

    /// A mock device with a ring of host slots behind each canvas.
    struct Leased {
        rings: HashMap<wt::GpuSurfaceId, wt::GpuSurfaceId>,
        inner: Box<dyn GpuDevice>,
        host: Arc<HostGpuSurfaceBroker>,
    }

    fn slots(width: u32, height: u32) -> Vec<SurfaceSlotSpec> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        (0..3).map(|_| SurfaceSlotSpec {
            backing_alloc: NEXT.fetch_add(1, Ordering::Relaxed), vram_bytes: u64::from(width) * u64::from(height) * 4, width, height,
            format: wt::GpuTextureFormat::Bgra8Unorm, layout: SurfacePlaneLayout::Bgra8,
        }).collect()
    }

    fn leasing(error: wt::LeaseError) -> wt::GpuError { wt::GpuError::Validation(format!("{error:?}")) }

    impl Leased {
        fn ring(&self, id: wt::GpuSurfaceId) -> Device<wt::GpuSurfaceId> {
            self.rings.get(&id).copied().ok_or_else(|| wt::GpuError::Validation("unknown canvas surface".into()))
        }
    }

    // A real device destroys its surfaces as it goes; slots still read stay until released.
    impl Drop for Leased {
        fn drop(&mut self) {
            for ring in self.rings.values() { let _ = self.host.destroy_surface(*ring, GPU_PROCESS); }
        }
    }

    impl GpuDevice for Leased {
        fn is_lost(&self) -> Option<&str> { self.inner.is_lost() }
        fn lose_context(&mut self, reason: &str) { self.inner.lose_context(reason) }
        fn limits(&self) -> wt::GpuLimits { self.inner.limits() }
        fn create_canvas_surface(&mut self, desc: wt::CanvasSurfaceDesc) -> Device<wt::GpuSurfaceId> {
            let id = self.inner.create_canvas_surface(desc)?;
            let (ring, _) = self.host.create_surface(CONTEXT, GPU_PROCESS, SurfaceProducerKind::Canvas2d, slots(desc.width, desc.height))
                .map_err(leasing)?;
            self.rings.insert(id, ring);
            Ok(id)
        }
        fn resize_canvas_surface(&mut self, id: wt::GpuSurfaceId, width: u32, height: u32) -> Device<()> {
            self.inner.resize_canvas_surface(id, width, height)?;
            self.host.resize_surface(self.ring(id)?, GPU_PROCESS, slots(width, height)).map_err(leasing)?;
            Ok(())
        }
        fn destroy_canvas_surface(&mut self, id: wt::GpuSurfaceId) {
            self.inner.destroy_canvas_surface(id);
            if let Some(ring) = self.rings.remove(&id) { let _ = self.host.destroy_surface(ring, GPU_PROCESS); }
        }
        fn present_canvas(&mut self, id: wt::GpuSurfaceId) -> Device<wt::GpuCanvasSurface> {
            let frame = self.inner.present_canvas(id)?;
            let ring = self.ring(id)?;
            let token = self.host.acquire_for_producer(ring, GPU_PROCESS).map_err(leasing)?;
            self.host.submit_frame(token, GpuFenceToken(0)).map_err(leasing)?;
            let lease = GpuSurfaceLease::acquire(self.host.clone(), ring, None).map_err(leasing)?;
            Ok(wt::GpuCanvasSurface {
                backing: GpuCanvasBacking::SharedNative { handle: NATIVE | token.backing_alloc, flip_y: false }, lease: Some(lease), ..frame
            })
        }
        fn readback_texture(&mut self, tex: wt::ReadbackTarget, rect: [u32; 4]) -> Device<Vec<u8>> { self.inner.readback_texture(tex, rect) }
        fn create_buffer(&mut self, desc: wt::GpuBufferDesc) -> Device<wt::GpuBufferId> { self.inner.create_buffer(desc) }
        fn write_buffer(&mut self, id: wt::GpuBufferId, offset: u64, data: &[u8]) -> Device<()> { self.inner.write_buffer(id, offset, data) }
        fn read_buffer(&mut self, id: wt::GpuBufferId, offset: u64, len: u64) -> Device<Vec<u8>> { self.inner.read_buffer(id, offset, len) }
        fn copy_buffer(&mut self, src: wt::GpuBufferId, src_off: u64, dst: wt::GpuBufferId, dst_off: u64, len: u64) -> Device<()> {
            self.inner.copy_buffer(src, src_off, dst, dst_off, len)
        }
        fn clear_buffer(&mut self, id: wt::GpuBufferId, offset: u64, len: u64) -> Device<()> { self.inner.clear_buffer(id, offset, len) }
        fn destroy_buffer(&mut self, id: wt::GpuBufferId) { self.inner.destroy_buffer(id) }
        fn create_texture(&mut self, desc: wt::GpuTextureDesc) -> Device<wt::GpuTextureId> { self.inner.create_texture(desc) }
        fn write_texture(&mut self, dst: wt::GpuTextureWriteDst, data: &[u8], layout: wt::GpuTexDataLayout) -> Device<()> {
            self.inner.write_texture(dst, data, layout)
        }
        fn copy_texture(&mut self, op: wt::GpuTextureCopyOp) -> Device<()> { self.inner.copy_texture(op) }
        fn generate_mipmaps(&mut self, id: wt::GpuTextureId) -> Device<()> { self.inner.generate_mipmaps(id) }
        fn destroy_texture(&mut self, id: wt::GpuTextureId) { self.inner.destroy_texture(id) }
        fn compile_webgl_program(&mut self, req: wt::WebGlProgramCompileReq) -> Device<(wt::GpuShaderId, wt::WebGlProgramReflection)> {
            self.inner.compile_webgl_program(req)
        }
        fn compile_wgsl_module(&mut self, source: &str) -> Device<(wt::GpuShaderId, wt::WgslModuleReflection)> {
            self.inner.compile_wgsl_module(source)
        }
        fn destroy_shader(&mut self, id: wt::GpuShaderId) { self.inner.destroy_shader(id) }
        fn create_render_pipeline(&mut self, desc: wt::GpuRenderPipelineDesc) -> Device<wt::GpuRenderPipelineId> {
            self.inner.create_render_pipeline(desc)
        }
        fn destroy_render_pipeline(&mut self, id: wt::GpuRenderPipelineId) { self.inner.destroy_render_pipeline(id) }
        fn create_compute_pipeline(&mut self, desc: wt::GpuComputePipelineDesc) -> Device<wt::GpuComputePipelineId> {
            self.inner.create_compute_pipeline(desc)
        }
        fn destroy_compute_pipeline(&mut self, id: wt::GpuComputePipelineId) { self.inner.destroy_compute_pipeline(id) }
        fn supports_canvas2d(&self) -> bool { self.inner.supports_canvas2d() }
        fn canvas2d_execute(&mut self, target: wt::GpuSurfaceId, ops: &[GpuCanvas2dOp]) -> Device<()> { self.inner.canvas2d_execute(target, ops) }
        fn submit(&mut self, commands: &[wt::GpuCommand]) -> Device<()> { self.inner.submit(commands) }
        fn poll(&mut self) -> Vec<wt::GpuDeviceEvent> { self.inner.poll() }
    }

    struct Rig {
        mock: wt::MockGpuBackend,
        leases: Arc<HostGpuSurfaceBroker>,
        services: Arc<HostTransportServices>,
    }

    fn rig() -> Rig { rig_with(HostServiceBundle::default()) }

    /// A host with the leasing GPU backend and the other services of `services`.
    fn rig_with(services: HostServiceBundle) -> Rig {
        let (mock, leases) = (wt::MockGpuBackend::new(), HostGpuSurfaceBroker::new());
        let backend = Arc::new(Leasing { mock: mock.clone(), host: leases.clone() });
        let services = HostServiceBundle { gpu_backend: Some(backend), ..services };
        Rig { mock, leases, services: Arc::new(HostTransportServices::new(services, None)) }
    }

    impl Rig {
        fn broker(&self) -> &Broker { &self.services.gpu }

        /// A site process with a document of `url` on each of its wires.
        fn site(&self, process: u64, wires: &[(u64, &str)]) -> Authority {
            let peer = AuthenticatedPeer { context_id: BrowserContextId(CONTEXT), process_incarnation: ProcessIncarnation(process) };
            let site = test_authority(peer, Arc::new(CapabilityBroker::new()), Arc::new(MockTransport::default()), self.services.clone());
            for &(wire, url) in wires { site.tabs.lock().unwrap().insert(wire, Url::parse(url).unwrap().origin()); }
            site
        }
    }

    fn origin(url: &str) -> String { Url::parse(url).unwrap().origin().to_string() }

    fn encode(body: impl FnOnce(&mut WireOut)) -> Vec<u8> {
        let mut out = WireOut::default();
        out.u16(VERSION).u64(1);
        body(&mut out);
        out.finish().unwrap()
    }

    /// A request of the site's canvas context 1 on `wire`.
    fn ask(rig: &Rig, site: &Authority, kind: u8, wire: u64, body: impl FnOnce(&mut WireOut)) -> Result<Vec<u8>> {
        rig.broker().request(site, Packet::new(kind, wire, encode(body)))
    }

    fn ok(answer: Result<Vec<u8>>) -> Vec<u8> {
        let answer = answer.expect("the broker refused the request");
        assert_eq!(answer.first(), Some(&0), "the device failed: {answer:?}");
        answer
    }

    fn refused(rig: &Rig, site: &Authority, what: &str, body: impl FnOnce(&mut WireOut)) {
        assert!(ask(rig, site, GPU_BATCH, 1, body).is_err(), "{what} is refused");
    }

    fn create(out: &mut WireOut, canvas: u64) { out.u8(1).u64(canvas).u32(4).u32(4).bool(true); }

    /// A batch of one draw of one op into `canvas`.
    fn one(out: &mut WireOut, canvas: u64, op: impl FnOnce(&mut WireOut)) {
        out.u32(1).u8(4).u64(canvas).u32(1);
        op(out);
    }

    /// Opens a canvas session on `wire` with the 4x4 canvases `canvases`.
    fn open(rig: &Rig, site: &Authority, wire: u64, canvases: &[u64]) {
        ok(ask(rig, site, GPU_CREATE_DEVICE, wire, |_| {}));
        ok(ask(rig, site, GPU_BATCH, wire, |out| {
            out.u32(canvases.len() as u32);
            for &canvas in canvases { create(out, canvas); }
        }));
    }

    #[derive(Clone, Copy)]
    struct Fill {
        rect: [f32; 4],
        color: [f32; 4],
        clip: u8,
        alpha: f32,
        composite: u8,
        blur: Option<f32>,
    }

    const FILL: Fill = Fill { rect: [0.0, 0.0, 4.0, 4.0], color: [1.0, 0.0, 0.0, 1.0], clip: 0, alpha: 1.0, composite: 0, blur: None };

    // Everything of a `FillRect` before its filters.
    fn fill_head(out: &mut WireOut, fill: Fill) {
        out.u8(1);
        for v in fill.rect.into_iter().chain(fill.color).chain(IDENTITY) { out.f32(v); }
        out.u8(fill.clip).f32(fill.alpha).u8(fill.composite);
    }

    fn fill(out: &mut WireOut, fill: Fill) {
        fill_head(out, fill);
        match fill.blur {
            Some(radius) => { out.u32(1).u8(0).f32(radius); }
            None => { out.u32(0); }
        }
        out.u8(0);
    }

    #[derive(Clone, Copy)]
    enum Source {
        Lease(ExternalSurfaceId, u64, SurfaceLeaseToken),
        Canvas(u64),
        Texture(u64),
    }

    fn image(out: &mut WireOut, source: Source, origin_clean: bool) {
        out.u8(2);
        match source {
            Source::Lease(surface, resource_gen, token) => {
                let (tag, id) = match surface {
                    ExternalSurfaceId::Video(handle) => (0, handle.0),
                    ExternalSurfaceId::Canvas(handle) => (1, handle.0),
                    ExternalSurfaceId::Embedded(handle) => (2, handle.0),
                };
                out.u8(0).u8(tag).u64(id).u64(resource_gen);
                put_lease(out, &token);
            }
            Source::Canvas(canvas) => { out.u8(1).u64(canvas); }
            Source::Texture(texture) => { out.u8(2).u64(texture); }
        }
        for v in [0.0, 0.0, 4.0, 4.0, 0.0, 0.0, 4.0, 4.0] { out.f32(v); }
        out.bool(true).bool(origin_clean);
        for v in IDENTITY { out.f32(v); }
        out.u8(0).f32(1.0).u8(0).u32(0).u8(0);
    }

    /// What a present answers: the frame's opaque handle, revision, size and lease.
    #[derive(Clone, Copy, Debug)]
    struct Shown {
        handle: u64,
        resource_gen: u64,
        width: u32,
        height: u32,
        lease: SurfaceLeaseToken,
    }

    fn canvas_of(shown: Shown) -> ExternalSurfaceId { ExternalSurfaceId::Canvas(wt::CanvasHandle(shown.handle)) }

    fn source(shown: Shown) -> Source { Source::Lease(canvas_of(shown), shown.resource_gen, shown.lease) }

    /// Presents `canvas`. The answer names the frame by host identity only, never by its backing.
    fn present(rig: &Rig, site: &Authority, wire: u64, canvas: u64) -> Shown {
        let answer = ok(ask(rig, site, GPU_PRESENT, wire, |out| { out.u64(canvas); }));
        let mut input = WireIn::new(&answer[1..]);
        let (handle, resource_gen) = (input.u64().unwrap(), input.u64().unwrap());
        let (width, height) = (input.u32().unwrap(), input.u32().unwrap());
        assert!(!input.bool().unwrap());
        let lease = lease(&mut input).unwrap();
        input.end().unwrap();
        assert_ne!(handle & 1 << 63, 0, "a handle of this service");
        let native = NATIVE | lease.backing_alloc;
        assert!(!answer.windows(8).any(|w| w == native.to_le_bytes()), "the device's native handle stays in the host");
        assert!(!answer.windows(4).any(|w| w == &NATIVE.to_le_bytes()[4..]), "no part of the native handle space leaves");
        Shown { handle, resource_gen, width, height, lease }
    }

    /// The frame as a site names it in a scene: by opaque handle, revision and lease.
    fn named(shown: Shown) -> wt::GpuCanvasSurface {
        wt::GpuCanvasSurface {
            frame_id: shown.resource_gen, width: shown.width, height: shown.height,
            backing: GpuCanvasBacking::SharedNative { handle: shown.handle, flip_y: false },
            lease: Some(GpuSurfaceLease::from_token(shown.lease)),
        }
    }

    fn resolves(rig: &Rig, site: &Authority, wire: u64, mut surface: wt::GpuCanvasSurface) -> Option<wt::GpuCanvasSurface> {
        rig.broker().resolve(site, wire, &mut surface).ok().map(|()| surface)
    }

    fn read(rig: &Rig, site: &Authority, canvas: u64) -> Option<Vec<u8>> {
        let answer = ask(rig, site, GPU_READBACK, 1, |out| { out.u64(canvas).u32(0).u32(0).u32(4).u32(4); }).ok()?;
        let mut input = WireIn::new(&answer);
        assert_eq!(input.u8().unwrap(), 0);
        let pixels = input.bytes().unwrap().to_vec();
        input.end().unwrap();
        Some(pixels)
    }

    #[test]
    fn raw_native_handles_from_a_site_are_refused_and_cpu_frames_must_fit() {
        let rig = rig();
        let site = rig.site(7, &[(1, A)]);
        let raw = |handle: u64, lease: Option<SurfaceLeaseToken>| wt::GpuCanvasSurface {
            frame_id: 1, width: 4, height: 4, backing: GpuCanvasBacking::SharedNative { handle, flip_y: false },
            lease: lease.map(GpuSurfaceLease::from_token),
        };
        let forged = SurfaceLeaseToken {
            context_id: CONTEXT, process_incarnation: 7,
            slot: SurfaceSlotId { surface_id: wt::GpuSurfaceId(1), surface_incarnation: 1, slot_index: 0 }, frame_seq: 1, backing_alloc: 1,
        };
        assert!(resolves(&rig, &site, 1, raw(NATIVE, None)).is_none());
        assert!(resolves(&rig, &site, 1, raw(NATIVE, Some(forged))).is_none());

        open(&rig, &site, 1, &[1]);
        let shown = present(&rig, &site, 1, 1);
        // The device's own handle, even with the frame's real lease, names nothing the host issued.
        let native = NATIVE | shown.lease.backing_alloc;
        assert!(resolves(&rig, &site, 1, raw(native, Some(shown.lease))).is_none());
        assert!(resolves(&rig, &site, 1, wt::GpuCanvasSurface { lease: None, ..named(shown) }).is_none());
        // The opaque handle at its revision and lease is replaced by the host's own frame.
        let frame = resolves(&rig, &site, 1, named(shown)).expect("the presented frame resolves");
        assert_eq!(frame.lease_token(), Some(shown.lease));
        assert!(matches!(frame.backing, GpuCanvasBacking::SharedNative { handle, .. } if handle == native));

        // A site's own pixels pass when they fit their size, without the lease they name.
        let cpu = |len: usize, width: u32, height: u32| wt::GpuCanvasSurface {
            frame_id: 1, width, height, backing: GpuCanvasBacking::CpuRgba8 { pixels: Arc::new(vec![0; len]), flip_y: false },
            lease: Some(GpuSurfaceLease::from_token(shown.lease)),
        };
        assert!(resolves(&rig, &site, 1, cpu(64, 4, 4)).expect("fitting pixels pass").lease.is_none());
        assert!(resolves(&rig, &site, 1, cpu(63, 4, 4)).is_none());
        assert!(resolves(&rig, &site, 1, cpu(0, u32::MAX, u32::MAX)).is_none());
    }

    #[test]
    fn an_opaque_id_resolves_only_for_its_own_process_wire_origin_and_placement_until_revoked() {
        let rig = rig();
        let site = rig.site(7, &[(1, A), (2, B)]);
        let other = rig.site(8, &[(1, A)]);
        let _first = site.placements.register(1, None);
        open(&rig, &site, 1, &[1]);
        open(&rig, &other, 1, &[1]);
        let shown = present(&rig, &site, 1, 1);
        assert!(resolves(&rig, &site, 1, named(shown)).is_some());
        // Another process with a document of the same origin, and another wire of the same process.
        assert!(resolves(&rig, &other, 1, named(shown)).is_none());
        assert!(resolves(&rig, &site, 2, named(shown)).is_none());
        // Another document in the placement drops what the last one was granted.
        let _second = site.placements.register(1, None);
        assert!(resolves(&rig, &site, 1, named(shown)).is_none());
        assert!(ask(&rig, &site, GPU_PRESENT, 1, |out| { out.u64(1); }).is_err());

        // So does another origin on the wire, also once the first one is back.
        open(&rig, &site, 1, &[1]);
        let shown = present(&rig, &site, 1, 1);
        assert!(resolves(&rig, &site, 1, named(shown)).is_some());
        site.tabs.lock().unwrap().insert(1, Url::parse("https://c.test/").unwrap().origin());
        assert!(resolves(&rig, &site, 1, named(shown)).is_none());
        site.tabs.lock().unwrap().insert(1, Url::parse(A).unwrap().origin());
        assert!(resolves(&rig, &site, 1, named(shown)).is_none());

        // Revoking the process takes its grants at once; its canvases are never presented again.
        open(&rig, &site, 1, &[1]);
        let shown = present(&rig, &site, 1, 1);
        assert!(resolves(&rig, &site, 1, named(shown)).is_some());
        rig.leases.revoke_process(7);
        assert!(resolves(&rig, &site, 1, named(shown)).is_none());
        assert!(ask(&rig, &site, GPU_PRESENT, 1, |out| { out.u64(1); }).is_err());
        assert!(resolves(&rig, &other, 1, named(present(&rig, &other, 1, 1))).is_some());
        // A process the capability broker revoked is refused every request.
        site.broker.revoke_process(ProcessIncarnation(7));
        assert!(ask(&rig, &site, GPU_BATCH, 1, |out| { out.u32(0); }).is_err());
    }

    #[test]
    fn a_stale_or_future_resource_gen_and_a_frame_of_a_resized_surface_are_refused() {
        let rig = rig();
        let site = rig.site(7, &[(1, A)]);
        open(&rig, &site, 1, &[1]);
        let first = present(&rig, &site, 1, 1);
        let second = present(&rig, &site, 1, 1);
        assert_eq!((first.handle, first.resource_gen + 1), (second.handle, second.resource_gen));
        assert!(resolves(&rig, &site, 1, named(first)).is_none());
        assert!(resolves(&rig, &site, 1, named(Shown { lease: first.lease, ..second })).is_none());
        assert!(resolves(&rig, &site, 1, named(Shown { resource_gen: second.resource_gen + 1, ..second })).is_none());
        assert!(resolves(&rig, &site, 1, named(second)).is_some());

        ok(ask(&rig, &site, GPU_BATCH, 1, |out| { out.u32(1).u8(2).u64(1).u32(8).u32(8); }));
        let third = present(&rig, &site, 1, 1);
        assert_eq!((third.handle, third.width, third.height), (second.handle, 8, 8));
        assert_ne!(third.lease.slot.surface_incarnation, second.lease.slot.surface_incarnation);
        assert!(resolves(&rig, &site, 1, named(second)).is_none());
        assert!(resolves(&rig, &site, 1, named(Shown { lease: second.lease, ..third })).is_none());
        assert!(resolves(&rig, &site, 1, named(third)).is_some());
    }

    #[test]
    fn oversized_truncated_and_unsound_batches_are_refused_before_any_of_them_runs() {
        let rig = rig();
        let site = rig.site(7, &[(1, A)]);
        open(&rig, &site, 1, &[1]);
        let ran = || rig.mock.snapshot_record().canvas2d_ops.len();
        let send = |bytes: Vec<u8>| rig.broker().request(&site, Packet::new(GPU_BATCH, 1, bytes));
        let good = encode(|out| one(out, 1, |out| fill(out, FILL)));
        for len in 0..good.len() { assert!(send(good[..len].to_vec()).is_err(), "a batch cut at byte {len} is refused"); }
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(send(trailing).is_err());
        let mut versioned = good.clone();
        versioned[0] ^= 1;
        assert!(send(versioned).is_err());
        let mut huge = good.clone();
        huge.resize(MAX_PACKET + 1, 0);
        assert!(send(huge).is_err());
        assert_eq!(ran(), 0);
        ok(send(good.clone()));
        assert_eq!(ran(), 1);

        refused(&rig, &site, "a step count past the bytes left", |out| { out.u32(u32::MAX); });
        refused(&rig, &site, "more steps than a batch holds", |out| {
            out.u32(MAX_ENTRIES as u32 + 1).raw(&vec![0; (MAX_ENTRIES + 1) * MIN_ENTRY_BYTES]);
        });
        refused(&rig, &site, "an op count past the bytes left", |out| { out.u32(1).u8(4).u64(1).u32(u32::MAX); });
        refused(&rig, &site, "a filter count past the bytes left", |out| one(out, 1, |out| { fill_head(out, FILL); out.u32(u32::MAX); }));
        refused(&rig, &site, "more filters than a draw holds", |out| one(out, 1, |out| {
            fill_head(out, FILL);
            out.u32(MAX_FILTERS as u32 + 1).raw(&[0; (MAX_FILTERS + 1) * MIN_FILTER_BYTES]);
        }));
        refused(&rig, &site, "pixels that do not fit their rectangle", |out| one(out, 1, |out| {
            out.u8(0).u32(0).u32(0).u32(4).u32(4).bytes(&[0; 63]);
        }));
        refused(&rig, &site, "a coordinate that is not finite", |out| one(out, 1, |out| fill(out, Fill { rect: [f32::NAN, 0.0, 4.0, 4.0], ..FILL })));
        refused(&rig, &site, "an infinite alpha", |out| one(out, 1, |out| fill(out, Fill { alpha: f32::INFINITY, ..FILL })));
        refused(&rig, &site, "an alpha past one", |out| one(out, 1, |out| fill(out, Fill { alpha: 2.0, ..FILL })));
        refused(&rig, &site, "a colour past one", |out| one(out, 1, |out| fill(out, Fill { color: [1.5, 0.0, 0.0, 1.0], ..FILL })));
        refused(&rig, &site, "a negative blur", |out| one(out, 1, |out| fill(out, Fill { blur: Some(-1.0), ..FILL })));
        refused(&rig, &site, "an unknown composite", |out| one(out, 1, |out| fill(out, Fill { composite: 27, ..FILL })));
        refused(&rig, &site, "a mask clip", |out| one(out, 1, |out| fill(out, Fill { clip: 2, ..FILL })));
        refused(&rig, &site, "a texture source", |out| one(out, 1, |out| image(out, Source::Texture(1), true)));
        refused(&rig, &site, "a canvas source the session lacks", |out| one(out, 1, |out| image(out, Source::Canvas(42), true)));
        refused(&rig, &site, "an unknown op", |out| one(out, 1, |out| { out.u8(7).raw(&[0; 32]); }));
        refused(&rig, &site, "an unknown step", |out| { out.u32(1).u8(9).raw(&[0; 32]); });
        refused(&rig, &site, "a canvas made twice", |out| { out.u32(1); create(out, 1); });
        refused(&rig, &site, "a resize of a canvas never made", |out| { out.u32(1).u8(2).u64(5).u32(4).u32(4); });
        refused(&rig, &site, "a draw into a canvas never made, after one that would run", |out| {
            out.u32(2).u8(4).u64(1).u32(1);
            fill(out, FILL);
            out.u8(4).u64(99).u32(1);
            fill(out, FILL);
        });
        refused(&rig, &site, "a draw into a canvas destroyed earlier in the batch", |out| {
            out.u32(2).u8(3).u64(1).u8(4).u64(1).u32(1);
            fill(out, FILL);
        });
        // Nothing refused ran, and the canvas is still there.
        assert_eq!(ran(), 1);
        ok(send(good));
        assert_eq!(ran(), 2);
    }

    #[test]
    fn lease_sources_resolve_through_the_registry_for_sampling_and_what_script_may_not_read_taints() {
        let rig = rig();
        let site = rig.site(7, &[(1, A)]);
        let other = rig.site(8, &[(1, A)]);
        open(&rig, &site, 1, &[1, 2, 3, 4]);
        open(&rig, &other, 1, &[1]);
        let shown = present(&rig, &site, 1, 1);
        let theirs = present(&rig, &other, 1, 1);
        let draw = |canvas: u64, op: &dyn Fn(&mut WireOut)| ask(&rig, &site, GPU_BATCH, 1, |out| one(out, canvas, op));
        let revision = shown.resource_gen;
        let foreign = [
            ("a lease of another frame", Source::Lease(canvas_of(shown), revision, SurfaceLeaseToken { frame_seq: shown.lease.frame_seq + 1, ..shown.lease })),
            ("another revision", Source::Lease(canvas_of(shown), revision + 1, shown.lease)),
            ("a handle never issued", Source::Lease(ExternalSurfaceId::Canvas(wt::CanvasHandle(shown.handle + 1)), revision, shown.lease)),
            ("the handle as a video", Source::Lease(ExternalSurfaceId::Video(wt::VideoHandle(shown.handle)), revision, shown.lease)),
            ("the device's native handle",
                Source::Lease(ExternalSurfaceId::Canvas(wt::CanvasHandle(NATIVE | shown.lease.backing_alloc)), revision, shown.lease)),
            ("a frame of another process", source(theirs)),
        ];
        for (what, from) in foreign {
            assert!(draw(2, &|out| image(out, from, true)).is_err(), "{what} is refused");
        }
        assert!(rig.mock.snapshot_record().canvas2d_ops.is_empty());

        // The frame samples, and stays readable, as canvas 1 is clean.
        ok(draw(2, &|out| image(out, source(shown), true)));
        let ops = rig.mock.snapshot_record().canvas2d_ops;
        let [(_, GpuCanvas2dOp::DrawImage { source: GpuCanvas2dSource::Lease(token), origin_clean, .. })] = &ops[..] else {
            panic!("one draw from the lease ran: {ops:?}");
        };
        assert_eq!((*token, *origin_clean), (shown.lease, true));
        assert_eq!(read(&rig, &site, 2).map(|pixels| pixels.len()), Some(64));

        // Script said canvas 1 was not clean to draw: canvas 3 is tainted and never read back.
        ok(draw(3, &|out| image(out, Source::Canvas(1), false)));
        assert!(read(&rig, &site, 3).is_none());
        // Its frames are granted for showing and sampling, never for reading back.
        let tainted = present(&rig, &site, 1, 3);
        let doc = lock(&lock(&rig.broker().processes)[&7]).wires[&1].doc;
        let facts = Facts { process: 7, context: CONTEXT, placement: 1, doc, origin: origin(A) };
        let registry = rig.leases.registry();
        let use_as = |op| registry.resolve(canvas_of(tainted), &facts.access(op, tainted.lease.slot.surface_incarnation, tainted.resource_gen));
        assert_eq!(use_as(SurfaceOp::Present), Ok(tainted.lease));
        assert_eq!(use_as(SurfaceOp::Sample), Ok(tainted.lease));
        assert_eq!(use_as(SurfaceOp::Readback), Err(wt::SurfaceDenied::Op));
        // Drawn into canvas 4, it taints canvas 4 whatever the site says.
        ok(draw(4, &|out| image(out, source(tainted), true)));
        let ops = rig.mock.snapshot_record().canvas2d_ops;
        assert!(matches!(ops.last(), Some((_, GpuCanvas2dOp::DrawImage { origin_clean: false, .. }))));
        assert!(read(&rig, &site, 4).is_none());
        assert_eq!(read(&rig, &site, 1).map(|pixels| pixels.len()), Some(64));
    }

    #[test]
    fn a_dead_process_drops_its_sessions_on_the_next_call_while_frames_still_read_keep_their_memory() {
        let rig = Arc::new(rig());
        let site = Arc::new(rig.site(7, &[(1, A)]));
        let origins = || rig.mock.stats_snapshot().origins.into_iter().map(|o| o.origin).collect::<Vec<_>>();
        // A process's requests run on its endpoint thread, which ends with the process.
        let (shown, held) = {
            let (rig, site) = (rig.clone(), site.clone());
            std::thread::spawn(move || {
                open(&rig, &site, 1, &[1]);
                let shown = present(&rig, &site, 1, 1);
                (shown, resolves(&rig, &site, 1, named(shown)).expect("a live process's frame resolves"))
            }).join().unwrap()
        };
        assert_eq!(*lock(&rig.broker().ended), [7]);
        assert_eq!(origins(), [origin(A)]);
        assert_eq!(rig.leases.live_grants(), 1);
        // The next call, from any process, retires the dead one: its grants, then its device.
        let other = rig.site(8, &[(1, B)]);
        ok(ask(&rig, &other, GPU_CREATE_DEVICE, 1, |_| {}));
        assert_eq!(rig.leases.live_grants(), 0);
        assert_eq!(origins(), [origin(B)]);
        assert!(resolves(&rig, &site, 1, named(shown)).is_none());
        // The frame the compositor still reads keeps its backing until it lets go.
        let slot = held.lease_token().unwrap().slot;
        assert!(matches!(rig.leases.state(slot), Some(SurfaceSlotState::CompositorOwned { .. })));
        drop(held);
        assert_eq!(rig.leases.state(slot), None);
        // Retired through the transport, a process goes at once.
        rig.broker().retire_process(ProcessIncarnation(8));
        assert!(origins().is_empty());
    }

    #[test]
    fn a_dead_process_ends_its_media_streams_and_gpu_sessions_at_once() {
        use super::super::media_broker::tests::{live, playing, Backend, Log};
        let log = Arc::new(Mutex::new(Log::default()));
        let rig = rig_with(HostServiceBundle { media_backend: Some(Arc::new(Backend(log.clone()))), ..Default::default() });
        let (site, other) = (rig.site(7, &[(1, A), (2, A)]), rig.site(8, &[(1, B)]));
        let origins = || rig.mock.stats_snapshot().origins.into_iter().map(|o| o.origin).collect::<Vec<_>>();
        open(&rig, &site, 1, &[1]);
        open(&rig, &other, 1, &[1]);
        let (shown, theirs) = (present(&rig, &site, 1, 1), present(&rig, &other, 1, 1));
        let streams = [(1, playing(&site, &log, 1)), (2, playing(&site, &log, 2))];
        let (kept, picture) = playing(&other, &log, 1);
        assert_eq!(rig.leases.live_grants(), 2);

        rig.services.retire_process(ProcessIncarnation(7));
        let ended = log.lock().unwrap();
        assert_eq!((ended.closed, ended.taps_cleared), (2, 2), "both of its decoder sessions closed, taps first");
        drop(ended);
        for (wire, (stream, picture)) in streams {
            assert!(rig.services.media.resolve(&site, wire, &mut picture.clone()).is_err(), "its host frames are gone");
            assert!(!live(&site, wire, stream), "and its streams");
        }
        assert!(resolves(&rig, &site, 1, named(shown)).is_none());
        assert_eq!((origins(), rig.leases.live_grants()), (vec![origin(B)], 1), "its device and grants are gone");
        // The other process plays and draws on.
        assert!(live(&other, 1, kept) && rig.services.media.resolve(&other, 1, &mut picture.clone()).is_ok());
        assert!(resolves(&rig, &other, 1, named(theirs)).is_some());
        assert_eq!(log.lock().unwrap().closed, 2);
    }
}
