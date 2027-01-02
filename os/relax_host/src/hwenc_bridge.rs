//! GPU-indexed hardware video encoders (NVIDIA NVENC, RK3399 VEPU, Apple AVE) behind the
//! `mkp_hwenc_*` host functions. The functions are registered on every machine and answer
//! "no encoder" where none is, so a screen encoder asks once and falls back to software.
//!
//! The numbers of `kind` and `format` are `makepad_os_video_codec`'s `HwBackendKind::code` and
//! `HwPixelFormat::code`.
#![deny(unsafe_code)]

// The integration harness provides the two host hooks. Linking the resident
// shim into a native test executable would also replace the process allocator.
#[cfg(test)]
use crate as shim;
#[cfg(not(test))]
use makepad_os_std_shim as shim;
use std::collections::{BTreeMap, BTreeSet};
use std::mem::MaybeUninit;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

#[cfg(not(test))]
use crate::{gpu_pm::{Demand, GpuRuntimePm, Phase, PowerRef}, topology::GpuId};
// The standalone Apple ABI harness includes this module directly.
#[cfg(test)]
#[path = "../../gpu_exec/src/topology.rs"]
pub mod topology;
#[cfg(test)]
use topology::GpuId;

// On PCI boards an image binding can outlive its source session, and
// an in-flight provider can outlive its registration in the table.
#[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
use crate::gpu_registry::{HostGpu, GPU_REGISTRY};

#[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
fn retain_adapter(gpu: GpuId) -> Result<HostGpu, i32> {
    let adapter = GPU_REGISTRY.get().and_then(|r| r.get(gpu)).ok_or(-ENODEV)?;
    adapter.try_host().map_err(|_| -EAGAIN)
}

pub const KIND_NVIDIA_NVENC: u32 = 2;
pub const KIND_RK3399_VEPU: u32 = 5;
pub const KIND_APPLE_AVE: u32 = 7;

pub const FORMAT_RGBX8888: u32 = 1;
pub const FORMAT_BGRA8888: u32 = 2;
pub const FORMAT_NV12: u32 = 3;

/// One logical picture has three independently pinned images. The tag keeps these
/// keys disjoint from legacy buffer numbers and presented physical addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesklinkSurface {
    pub gpu: GpuId,
    pub id: SurfaceId,
    pub slot: u8,
}

impl DesklinkSurface {
    // The existing u64 ABI carries tag:14, GPU:16, surface:32 and slot:2.
    const TAG: u64 = 0x34d7;

    pub fn handle(self) -> Result<u64, i32> {
        if self.slot >= 3 { return Err(-EINVAL) }
        Ok((Self::TAG << 50) | (u64::from(self.gpu.0) << 34) | (u64::from(self.id.0) << 2) | u64::from(self.slot))
    }

    pub fn from_handle(handle: u64) -> Option<Self> {
        (handle >> 50 == Self::TAG && handle & 3 != 3).then_some(Self {
            gpu: GpuId((handle >> 34) as u16), id: SurfaceId((handle >> 2) as u32), slot: (handle & 3) as u8,
        })
    }

    fn binding(handle: u64) -> u64 {
        if Self::from_handle(handle).is_some() { handle & !3 } else { handle }
    }
}

/// `mkp_hwenc_caps`'s `out_flags`: `mkp_hwenc_encode_surface` reads surfaces in place.
pub const FLAG_ZERO_COPY_SURFACE: u32 = 1 << 0;
/// `mkp_hwenc_caps`'s `out_flags`: output bitstream is Annex-B H.265/HEVC (VPS+SPS+PPS before IDR).
pub const FLAG_HEVC: u32 = 1 << 1;
/// The resident session accepts exactly the dimensions returned by `mkp_hwenc_surface_size`.
pub const FLAG_FIXED_SIZE: u32 = 1 << 2;
/// Handle zero accepts GPU-fenced BGRA scanout with separate submit and FIFO finish calls.
pub const FLAG_PIPELINED_SURFACE: u32 = 1 << 3;

pub(crate) const EPERM: i32 = 1;
pub(crate) const EAGAIN: i32 = 11;
pub(crate) const ENODEV: i32 = 19;
pub(crate) const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
pub const EOPNOTSUPP: i32 = 95;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwEncCaps {
    pub kind: u32,
    pub name: &'static str,
    pub nominal_kbps: u32,
    pub zero_copy_surface: bool,
    pub is_hevc: bool,
    pub fixed_size: Option<[u32; 2]>,
}

/// A surface a program asks the encoder to read in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwEncSurface {
    /// The program's own number for it: a provider checks that it names memory the calling
    /// domain `owner` may read before the encoder touches it.
    pub handle: u64,
    pub stride_bytes: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub bitrate_kbps: u32,
}

impl HwEncSurface {
    /// Dimensions in bytes and rows of the equal-pitch DMA rectangle. Linear NV12
    /// has one full Y plane followed immediately by the half-height UV plane.
    pub fn dma_rect(self) -> Result<(u32, u32), i32> {
        if self.width == 0 || self.height == 0 { return Err(-EINVAL) }
        match self.format {
            FORMAT_BGRA8888 | FORMAT_RGBX8888 => Ok((self.width.checked_mul(4).ok_or(-EINVAL)?, self.height)),
            // Both copy engines move whole dwords. Never round a row into padding.
            FORMAT_NV12 if self.width % 4 == 0 && self.height % 2 == 0 => {
                Ok((self.width, self.height.checked_add(self.height / 2).ok_or(-EINVAL)?))
            }
            _ => Err(-EOPNOTSUPP),
        }
    }
}

/// An owned submission. The worker waits without holding a provider lock. `-EAGAIN` leaves the
/// picture with the ticket, to be asked for again; every other answer spends it. A ticket dropped
/// before that discards its picture.
pub trait HwEncTicket: Send {
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<bool, i32>;

    /// A driver that can drain its coherent bitstream straight to the caller
    /// overrides this. The initialized prefix has exactly the returned length.
    fn finish_into(&mut self, out: &mut [MaybeUninit<u8>], scratch: &mut Vec<u8>) -> Result<(usize, bool), i32> {
        let key = self.finish(scratch)?;
        Output::Caller(out).deliver(scratch, key)
    }
}

/// One hardware video encoder. Its pictures are `0x00RRGGBB` words or a surface, its output
/// one Annex-B access unit per call (`Ok(is_keyframe)`), its errors negative error numbers.
pub trait HwEncProvider: Send {
    /// None while the hardware is absent, down or faulted.
    fn caps(&self) -> Option<HwEncCaps>;

    fn encode_rgbx(&mut self, rgbx: &[u32], width: u32, height: u32, force_key: bool, out: &mut Vec<u8>) -> Result<bool, i32>;

    fn encode_surface(&mut self, _owner: u64, _surface: HwEncSurface, _force_key: bool, _out: &mut Vec<u8>) -> Result<bool, i32> {
        Err(-EOPNOTSUPP)
    }

    fn is_pipelined_surface(&self) -> bool { false }

    fn submit_surface(&mut self, _owner: u64, _surface: HwEncSurface, _force_key: bool) -> Result<Box<dyn HwEncTicket>, i32> {
        Err(-EOPNOTSUPP)
    }

    fn surface_idle(&mut self) {}
}

/// A trusted driver installs the transfer for one domain and one source handle. A staged
/// handle is local to the destination and must still pass the provider's ownership checks.
pub trait EncoderTransfer: Send {
    fn stage(&mut self, surface: HwEncSurface) -> Result<HwEncSurface, i32>;
    /// End the synchronous read. On a busy encoder keep the staged image
    /// pinned for retry rather than issuing another DMA of the same pixels.
    fn consumed(&mut self, _surface: HwEncSurface) {}
    /// False while DMA or mapping teardown is still pending. The binding stays pinned.
    fn retire(&mut self) -> bool;
}

struct Encoder {
    provider: Box<dyn HwEncProvider>,
    access_unit: Vec<u8>,
    surface_owner: Option<u64>,
    #[cfg(not(test))]
    power: Option<Arc<GpuRuntimePm>>,
    #[cfg(not(test))]
    waking: Option<(Option<(u64, u64)>, PowerRef)>,
    #[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
    _host: Option<HostGpu>,
}

impl Encoder {
    fn new(provider: Box<dyn HwEncProvider>) -> Self {
        Self {
            provider, access_unit: Vec::new(), surface_owner: None,
            #[cfg(not(test))]
            power: None,
            #[cfg(not(test))]
            waking: None,
            #[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
            _host: None,
        }
    }

    #[cfg(not(test))]
    fn acquire(&mut self, stream: Option<(u64, u64)>) -> Result<Option<PowerRef>, i32> {
        let Some(pm) = &self.power else { return Ok(None) };
        let demand = self.waking.take().map(|(_, r)| r).unwrap_or_else(|| pm.acquire(Demand::Encoder));
        if demand.ready() { return Ok(Some(demand)) }
        if pm.phase() == Phase::Faulted { return Err(-ENODEV) }
        self.waking = Some((stream.map(|(owner, handle)| (owner, DesklinkSurface::binding(handle))), demand));
        Err(-EAGAIN)
    }

    fn encode(&mut self, out: Output<'_>,
        work: impl FnOnce(&mut dyn HwEncProvider, &mut Vec<u8>) -> Result<bool, i32>,
    ) -> Result<(usize, bool), i32> {
        if let Output::Owned(unit) = out {
            unit.clear();
            let key = work(self.provider.as_mut(), unit)?;
            return Ok((unit.len(), key));
        }
        self.access_unit.clear();
        let is_key = work(self.provider.as_mut(), &mut self.access_unit)?;
        out.deliver(&mut self.access_unit, is_key)
    }
}

enum Output<'a> {
    Caller(&'a mut [MaybeUninit<u8>]),
    Owned(&'a mut Vec<u8>),
}

impl Output<'_> {
    fn deliver(self, unit: &mut Vec<u8>, key: bool) -> Result<(usize, bool), i32> {
        let len = unit.len();
        match self {
            Self::Caller(out) => { out.get_mut(..len).ok_or(-ENOSPC)?.write_copy_of_slice(unit); }
            Self::Owned(out) => std::mem::swap(out, unit),
        }
        Ok((len, key))
    }
}

struct Entry {
    caps: Option<HwEncCaps>,
    pipelined: bool,
    encoder: Arc<Mutex<Encoder>>,
}

impl Entry {
    fn new(encoder: Encoder) -> Self {
        Self {
            caps: encoder.provider.caps(), pipelined: encoder.provider.is_pipelined_surface(),
            encoder: Arc::new(Mutex::new(encoder)),
        }
    }
}

type Transfer = Arc<Mutex<Box<dyn EncoderTransfer>>>;

struct Binding {
    source: GpuId,
    slots: Option<[u64; 3]>,
    peer: Option<(GpuId, Transfer)>,
    retiring: bool,
    active: Arc<()>,
    #[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
    _adapters: [Option<HostGpu>; 2],
}

#[derive(Clone)]
struct Route {
    gpu: GpuId,
    local_handle: u64,
    encoder: Arc<Mutex<Encoder>>,
    pipelined: bool,
    transfer: Option<Transfer>,
    _active: Option<Arc<()>>,
}

/// A ticket nobody came for in this long belongs to a client that is gone.
const UNCLAIMED: Duration = Duration::from_secs(5);

struct Pending {
    submitted: Instant,
    owner: u64,
    route: Route,
    synchronous: bool,
    // Keep the entry in FIFO order and the device pinned while a worker owns the ticket.
    ticket: Option<Box<dyn HwEncTicket>>,
    access_unit: Vec<u8>,
    #[cfg(not(test))]
    _demand: Option<PowerRef>,
}

fn try_use<T>(lock: &Mutex<T>) -> Result<MutexGuard<'_, T>, i32> {
    match lock.try_lock() {
        Ok(value) => Ok(value),
        Err(TryLockError::Poisoned(err)) => Ok(err.into_inner()),
        Err(TryLockError::WouldBlock) => Err(-EAGAIN),
    }
}

impl Route {
    fn pipelines(&self, surface: HwEncSurface) -> bool {
        self.pipelined && self.transfer.is_none() && self.local_handle == 0 && surface.format == FORMAT_BGRA8888
    }

    fn submit(self, owner: u64, surface: HwEncSurface, hevc: Option<bool>, force_key: bool,
        synchronous: bool) -> Result<u64, i32>
    {
        if !self.pipelines(surface) { return Err(-EOPNOTSUPP) }
        let slot = self.encoder.clone();
        reap_unclaimed(&slot, UNCLAIMED);
        let mut encoder = try_use(&slot)?;
        let id = {
            let mut r = registry();
            if r.pending.values().any(|p| Arc::ptr_eq(&p.route.encoder, &slot)
                && (p.owner != owner || synchronous || p.synchronous)) {
                return Err(-EAGAIN);
            }
            r.last_ticket = r.last_ticket.checked_add(1).filter(|&id| id <= i64::MAX as u64).ok_or(-ENOSPC)?;
            r.last_ticket
        };
        #[cfg(not(test))]
        let demand = encoder.acquire(Some((owner, surface.handle)))?;
        accepts(encoder.provider.caps().ok_or(-ENODEV)?, surface, hevc)?;
        let local = HwEncSurface { handle: self.local_handle, ..surface };
        let ticket = encoder.provider.submit_surface(owner, local, force_key)?;
        encoder.surface_owner = Some(owner);
        registry().pending.insert(id, Pending {
            submitted: Instant::now(), owner, route: self, synchronous, ticket: Some(ticket),
            access_unit: std::mem::take(&mut encoder.access_unit),
            #[cfg(not(test))]
            _demand: demand,
        });
        Ok(id)
    }

    fn encode(self, owner: u64, surface: HwEncSurface, hevc: Option<bool>, force_key: bool,
        out: Output<'_>) -> Result<(usize, bool), i32>
    {
        if self.pipelines(surface) {
            let id = self.submit(owner, surface, hevc, force_key, true)?;
            return finish_surface(owner, id, out);
        }
        let mut encoder = try_use(&self.encoder)?;
        #[cfg(not(test))]
        let _demand = encoder.acquire(Some((owner, surface.handle)))?;
        encoder.encode(out, |provider, au| {
            let caps = provider.caps().ok_or(-ENODEV)?;
            accepts(caps, surface, hevc)?;
            let mut transfer = self.transfer.as_ref().map(|t| try_use(t)).transpose()?;
            let local = match &mut transfer {
                Some(bridge) => bridge.stage(surface)?,
                None => HwEncSurface { handle: self.local_handle, ..surface },
            };
            let result = provider.encode_surface(owner, local, force_key, au);
            if result != Err(-EAGAIN) {
                if let Some(bridge) = &mut transfer { bridge.consumed(surface) }
            }
            result
        })
    }
}

/// Whether the encoder takes this picture. A desktop picture (handle zero) of another size is
/// `-EAGAIN`: the desktop was resized after it was queued. The caller leaves it out and keeps its
/// keyframe request, and opens the encoder again with the first picture of the new size.
fn accepts(caps: HwEncCaps, surface: HwEncSurface, hevc: Option<bool>) -> Result<(), i32> {
    if !caps.zero_copy_surface || hevc.is_some_and(|h| h != caps.is_hevc) { return Err(-EOPNOTSUPP) }
    // NVENC's fixed dimensions describe the BGRA front. An owned NV12
    // image uses a separate session validated against the allocation.
    if caps.fixed_size.is_none_or(|size| size == [surface.width, surface.height])
        || (caps.kind == KIND_NVIDIA_NVENC && surface.format == FORMAT_NV12 && surface.handle != 0) {
        return Ok(());
    }
    Err(if surface.handle == 0 { -EAGAIN } else { -EOPNOTSUPP })
}

#[derive(Default)]
pub struct HwEncRegistry {
    providers: BTreeMap<GpuId, Entry>,
    scanout: Option<GpuId>,
    surfaces: BTreeMap<(u64, u64), Binding>,
    pending: BTreeMap<u64, Pending>,
    last_ticket: u64,
}

impl HwEncRegistry {
    fn primary(&self) -> Option<(GpuId, &Entry)> {
        let (&id, entry) = match self.scanout {
            Some(id) => self.providers.get_key_value(&id).filter(|(_, e)| e.caps.is_some())?,
            None => self.providers.iter().find(|(_, e)| e.caps.is_some())?,
        };
        Some((id, entry))
    }

    fn surface_size(&self, hevc: bool) -> Option<[u32; 2]> {
        self.primary()?.1.caps
            .filter(|caps| caps.zero_copy_surface && caps.is_hevc == hevc)
            .map(|caps| caps.fixed_size.unwrap_or([4096, 4096]))
    }

    fn bind(&mut self, owner: u64, handle: u64, source: GpuId,
        peer: Option<(GpuId, Box<dyn EncoderTransfer>)>) -> Result<(), i32>
    {
        if handle >> 50 == DesklinkSurface::TAG { return Err(-EINVAL) }
        self.insert(owner, handle, source, None, || peer)
    }

    fn insert(&mut self, owner: u64, handle: u64, source: GpuId, slots: Option<[u64; 3]>,
        make_peer: impl FnOnce() -> Option<(GpuId, Box<dyn EncoderTransfer>)>) -> Result<(), i32>
    {
        if owner == 0 { return Err(-EPERM) }
        if self.surfaces.contains_key(&(owner, handle)) { return Err(-EAGAIN) }
        #[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
        let producer = retain_adapter(source)?;
        let peer = make_peer();
        if peer.as_ref().is_some_and(|(gpu, _)| *gpu == source) { return Err(-EINVAL) }
        self.surfaces.insert((owner, handle), Binding {
            source, slots, retiring: false, active: Arc::new(()),
            #[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
            _adapters: [Some(producer), peer.as_ref().map(|(gpu, _)| retain_adapter(*gpu)).transpose()?],
            peer: peer.map(|(gpu, transfer)| (gpu, Arc::new(Mutex::new(transfer)))),
        });
        Ok(())
    }

    fn route(&self, owner: u64, surface: HwEncSurface, hevc: Option<bool>) -> Result<Route, i32> {
        if owner == 0 { return Err(-EPERM) }
        if self.providers.is_empty() { return Err(-ENODEV) }
        // These caps may predate a resize, so they settle no desktop picture's size: the encoder's
        // own do, under its lock.
        let pick = |entry: &Entry| {
            entry.caps.filter(|&c| accepts(c, surface, hevc) != Err(-EOPNOTSUPP)).map(|_| (entry.encoder.clone(), entry.pipelined))
        };
        let handle = surface.handle;
        let Some(binding) = self.surfaces.get(&(owner, DesklinkSurface::binding(handle))) else {
            // Handle zero is the desktop, even when other adapters have encoders.
            // No other legacy handle can disambiguate two address spaces.
            if handle >> 50 == DesklinkSurface::TAG || (handle != 0 && self.providers.len() > 1) {
                return Err(-EPERM);
            }
            let (gpu, entry) = self.primary().ok_or(-ENODEV)?;
            let (encoder, pipelined) = pick(entry).ok_or(-EOPNOTSUPP)?;
            return Ok(Route { gpu, local_handle: handle, encoder, pipelined, transfer: None, _active: None });
        };
        if binding.retiring { return Err(-EAGAIN) }
        let local_handle = match binding.slots {
            Some(slots) => slots[usize::from(DesklinkSurface::from_handle(handle).ok_or(-EINVAL)?.slot)],
            None => handle,
        };
        // A tile bound to a peer must keep that encoder's reference frames and
        // complete any pending DMA even if its producer gains a local encoder.
        if binding.slots.is_none() || binding.peer.is_none() {
            if let Some((encoder, pipelined)) = self.providers.get(&binding.source).and_then(pick) {
                return Ok(Route { gpu: binding.source, local_handle, encoder, pipelined, transfer: None, _active: Some(binding.active.clone()) });
            }
        }
        let (gpu, transfer) = binding.peer.as_ref().ok_or(-EOPNOTSUPP)?;
        let (encoder, pipelined) = self.providers.get(gpu).and_then(pick).ok_or(-EOPNOTSUPP)?;
        Ok(Route { gpu: *gpu, local_handle, encoder, pipelined, transfer: Some(transfer.clone()), _active: Some(binding.active.clone()) })
    }

    fn take_ticket(&mut self, owner: u64, id: u64) -> Result<(Box<dyn HwEncTicket>, Vec<u8>), i32> {
        let entry = self.pending.get(&id).ok_or(-EINVAL)?;
        if entry.owner != owner { return Err(-EPERM) }
        if self.pending.range(..id).any(|(_, p)| Arc::ptr_eq(&p.route.encoder, &entry.route.encoder)) {
            return Err(-EAGAIN);
        }
        let entry = self.pending.get_mut(&id).unwrap();
        Ok((entry.ticket.take().ok_or(-EAGAIN)?, std::mem::take(&mut entry.access_unit)))
    }
}

// Snapshot registration and routing under the registry lock. Each encoder serializes its own
// access unit independently. Negotiation never waits for a bridge copy or an encode.
static REGISTRY: Mutex<HwEncRegistry> = Mutex::new(HwEncRegistry {
    providers: BTreeMap::new(), scanout: None, surfaces: BTreeMap::new(),
    pending: BTreeMap::new(), last_ticket: 0,
});

fn registry() -> MutexGuard<'static, HwEncRegistry> {
    REGISTRY.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Finishes and discards the tickets a client left behind on `encoder`, such as a desktop that was
/// restarted. The first in line would otherwise block every later ticket of the encoder.
fn reap_unclaimed(encoder: &Arc<Mutex<Encoder>>, age: Duration) {
    reap(encoder, |p| p.submitted.elapsed() >= age);
}

/// The domain `owner` is gone. Finishes and discards the tickets it left behind and lets the
/// encoders it drove idle, so that neither stays powered for it.
pub fn reap_owner(owner: u64) {
    let mut encoders: Vec<Arc<Mutex<Encoder>>> = Vec::new();
    for p in registry().pending.values().filter(|p| p.owner == owner) {
        if !encoders.iter().any(|e| Arc::ptr_eq(e, &p.route.encoder)) { encoders.push(p.route.encoder.clone()); }
    }
    for encoder in &encoders { reap(encoder, |p| p.owner == owner); }
    surface_idle(owner);
}

fn reap(encoder: &Arc<Mutex<Encoder>>, stale: impl Fn(&Pending) -> bool) {
    loop {
        let (id, ticket) = {
            let mut r = registry();
            // Only the oldest can finish. One a worker waits on is not left behind.
            let Some((&id, oldest)) = r.pending.iter_mut().find(|(_, p)| Arc::ptr_eq(&p.route.encoder, encoder)) else { return };
            if oldest.ticket.is_none() || !stale(oldest) { return }
            (id, oldest.ticket.take())
        };
        if let Some(mut ticket) = ticket { let _ = ticket.finish(&mut Vec::new()); }
        let entry = registry().pending.remove(&id);
        drop(entry);
    }
}

fn finish_surface(owner: u64, id: u64, out: Output<'_>) -> Result<(usize, bool), i32> {
    let (mut ticket, mut unit) = registry().take_ticket(owner, id)?;
    unit.clear();
    let done = match out {
        Output::Caller(bytes) => ticket.finish_into(bytes, &mut unit).and_then(|(len, key)| {
            if len > bytes.len() { return Err(-ENOSPC) }
            Ok((len, key))
        }),
        Output::Owned(_) => ticket.finish(&mut unit).and_then(|key| out.deliver(&mut unit, key)),
    };
    if done == Err(-EAGAIN) {
        // The picture is still to come. A synchronous caller has no ticket to ask with again.
        let mut r = registry();
        if let Some(entry) = r.pending.get_mut(&id).filter(|entry| !entry.synchronous) {
            (entry.ticket, entry.access_unit) = (Some(ticket), unit);
            return done;
        }
    }
    drop(ticket);
    let entry = registry().pending.remove(&id).unwrap();
    if let Ok(mut encoder) = try_use(&entry.route.encoder) {
        if unit.capacity() > encoder.access_unit.capacity() { encoder.access_unit = unit }
    }
    done
}

fn surface_idle(owner: u64) {
    let slots: Vec<_> = registry().providers.values().filter(|e| e.pipelined).map(|e| e.encoder.clone()).collect();
    for slot in slots {
        let mut encoder = slot.lock().unwrap_or_else(|e| e.into_inner());
        if encoder.surface_owner == Some(owner) && !registry().pending.values().any(|p| Arc::ptr_eq(&p.route.encoder, &slot)) {
            encoder.surface_owner = None;
            encoder.provider.surface_idle();
        }
    }
}

/// The boot app is the desktop (`wm_authority::BOOT`): its root threads encode as
/// `wm_authority::ROOT_OWNER`.
pub fn allow_privileged_root(allowed: bool) {
    if allowed {
        crate::wm_authority::register(crate::wm_authority::BOOT);
    } else {
        crate::wm_authority::retire(crate::wm_authority::BOOT);
    }
}

/// Route the existing direct-scanout ABI to the GPU that owns the desktop.
pub fn set_scanout_gpu(gpu: GpuId) {
    registry().scanout = Some(gpu);
}

pub fn register_provider(provider: Box<dyn HwEncProvider>) {
    register_provider_at(GpuId(0), provider);
}

pub fn register_provider_at(gpu: GpuId, provider: Box<dyn HwEncProvider>) {
    let encoder = Encoder::new(provider);
    #[cfg(all(not(test), feature = "gpu-pci", target_arch = "x86_64"))]
    let encoder = match retain_adapter(gpu) {
        Ok(host) => Encoder { _host: Some(host), ..encoder },
        Err(_) => return,
    };
    let entry = Entry::new(encoder);
    let old = registry().providers.insert(gpu, entry);
    drop(old);
}

#[cfg(not(test))]
pub fn register_powered_provider(gpu: GpuId, provider: Box<dyn HwEncProvider>, power: Arc<GpuRuntimePm>) {
    // Power-aware providers take a demand reference for every operation.
    // Hold the adapter just for the initial capability query here.
    #[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
    let Ok(_host) = retain_adapter(gpu) else { return };
    let mut encoder = Encoder::new(provider);
    encoder.power = Some(power);
    let entry = Entry::new(encoder);
    let old = registry().providers.insert(gpu, entry);
    drop(old);
}

/// Stop the provider after unbinding its images. A worker still inside encode owns the
/// device until its access unit is complete. Retry on that worker's completion.
pub fn unregister_provider_at(gpu: GpuId) -> bool {
    let encoder = registry().providers.get(&gpu).map(|entry| entry.encoder.clone());
    if let Some(encoder) = encoder { reap_unclaimed(&encoder, UNCLAIMED); }
    let mut registry = registry();
    if registry.surfaces.values().any(|binding| {
        binding.source == gpu || binding.peer.as_ref().is_some_and(|(id, _)| *id == gpu)
    }) || registry.providers.get(&gpu).is_some_and(|entry| Arc::strong_count(&entry.encoder) != 1) {
        return false;
    }
    let removed = registry.providers.remove(&gpu);
    drop(registry);
    drop(removed);
    true
}

pub fn caps() -> Option<HwEncCaps> {
    caps_with_pipeline().map(|(caps, _)| caps)
}

fn caps_with_pipeline() -> Option<(HwEncCaps, bool)> {
    // Providers can go down independently after registration. Never hold the registry
    // lock while querying a driver's live state, or probe a suspended adapter.
    let mut next = std::ops::Bound::Unbounded;
    loop {
        let (id, cached, pipelined, encoder) = {
            let registry = registry();
            let (&id, entry) = registry.providers.range((next, std::ops::Bound::Unbounded))
                .find(|(id, _)| registry.scanout.is_none_or(|gpu| gpu == **id))?;
            (id, entry.caps, entry.pipelined, entry.encoder.clone())
        };
        let live = match try_use(&encoder) {
            #[cfg(not(test))]
            Ok(slot) if slot.power.is_some() => {
                cached.filter(|_| slot.power.as_ref().is_some_and(|pm| pm.phase() != Phase::Faulted))
            }
            Ok(slot) => slot.provider.caps(),
            Err(_) => cached,
        };
        if cached != live {
            if let Some(entry) = registry().providers.get_mut(&id) {
                if Arc::ptr_eq(&entry.encoder, &encoder) { entry.caps = live }
            }
        }
        if let Some(caps) = live { return Some((caps, pipelined)) }
        next = std::ops::Bound::Excluded(id);
    }
}

/// Whether `(owner, handle)` already has a surface binding registered.
pub fn has_surface(owner: u64, handle: u64) -> bool {
    registry().surfaces.contains_key(&(owner, DesklinkSurface::binding(handle)))
}

/// Install only after verifying that owner controls the source and the pinned destination.
pub fn bind_surface(owner: u64, handle: u64, source: GpuId,
    peer: Option<(GpuId, Box<dyn EncoderTransfer>)>) -> Result<(), i32>
{
    registry().bind(owner, handle, source, peer)
}

/// Bind provider-local handles after verifying ownership. Unbinding any slot
/// retires the ring as a unit, including tickets that reference its other slots.
pub fn bind_desklink(owner: u64, gpu: GpuId, id: SurfaceId, slots: [u64; 3]) -> Result<[DesklinkSurface; 3], i32> {
    bind_ring(owner, gpu, id, slots, || None)
}

pub(crate) fn bind_ring(owner: u64, gpu: GpuId, id: SurfaceId, slots: [u64; 3],
    make_peer: impl FnOnce() -> Option<(GpuId, Box<dyn EncoderTransfer>)>) -> Result<[DesklinkSurface; 3], i32>
{
    let keys = [0, 1, 2].map(|slot| DesklinkSurface { gpu, id, slot });
    registry().insert(owner, keys[0].handle()?, gpu, Some(slots), make_peer)?;
    Ok(keys)
}

/// One independent H.264 band. The worker that owns it can retry a busy
/// transfer without reopening the encoder or losing the source pin.
pub struct NvencTile {
    pub top: u32,
    owner: u64,
    surface: HwEncSurface,
    route: Route,
}

impl NvencTile {
    pub fn gpu(&self) -> GpuId { self.route.gpu }
    pub fn surface(&self) -> HwEncSurface { self.surface }

    pub fn encode(&self, force_key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
        self.route.clone().encode(self.owner, self.surface, Some(false), force_key, Output::Owned(out))
            .map(|(_, key)| key)
    }
}

/// Split a picture on macroblock boundaries. Each input names the GPU-produced
/// NV12 planes for its band and their common pitch. No CPU cropping or Annex-B
/// concatenation. Each stream has its own references, rate and worker.
pub fn nvenc_tiles(owner: u64, [width, height]: [u32; 2], kbps: u32,
    inputs: &[(DesklinkSurface, u32)]) -> Result<Vec<NvencTile>, i32>
{
    let bands = u32::try_from(inputs.len()).map_err(|_| -EINVAL)?;
    if width == 0 || width % 4 != 0 || height % 2 != 0 || bands == 0 || bands > height / 16
        || (kbps != 0 && kbps < bands) {
        return Err(-EINVAL);
    }
    let mut tiles = Vec::with_capacity(inputs.len());
    let mut engines = BTreeSet::new();
    let registry = registry();
    let mut top = 0;
    let rate = |y| (u64::from(kbps.saturating_sub(bands)) * u64::from(y) / u64::from(height)) as u32;
    for (i, &(key, stride_bytes)) in inputs.iter().enumerate() {
        if stride_bytes < width { return Err(-EINVAL) }
        let next = i as u32 + 1;
        let end = if next == bands { height } else {
            ((u64::from(height / 16) * u64::from(next)) / u64::from(bands)) as u32 * 16
        };
        let surface = HwEncSurface {
            handle: key.handle()?, stride_bytes, format: FORMAT_NV12, width, height: end - top,
            bitrate_kbps: u32::from(kbps != 0) + rate(end) - rate(top),
        };
        let route = registry.route(owner, surface, Some(false))?;
        if registry.providers[&route.gpu].caps.is_none_or(|caps| caps.kind != KIND_NVIDIA_NVENC)
            || !engines.insert(route.gpu) {
            return Err(-EOPNOTSUPP);
        }
        tiles.push(NvencTile { top, owner, surface, route });
        top = end;
    }
    Ok(tiles)
}

/// A resident consumer keeps the driver's allocation instead of using the
/// fixed-capacity C ABI. For a pipelined scanout the ticket keeps the GPU awake.
pub fn encode_owned(owner: u64, surface: HwEncSurface, hevc: bool, force_key: bool,
    out: &mut Vec<u8>) -> Result<bool, i32>
{
    let route = registry().route(owner, surface, Some(hevc))?;
    route.encode(owner, surface, Some(hevc), force_key, Output::Owned(out)).map(|(_, key)| key)
}

/// Retry on the worker until true before reusing a handle or releasing its images.
pub fn unbind_surface(owner: u64, handle: u64) -> bool {
    let key = (owner, DesklinkSurface::binding(handle));
    let (_retiring, transfer) = {
        let mut registry = registry();
        let Some(binding) = registry.surfaces.get_mut(&key) else { return true };
        binding.retiring = true;
        if Arc::strong_count(&binding.active) != 1 { return false }
        (binding.active.clone(), binding.peer.as_ref().map(|(_, transfer)| transfer.clone()))
    };
    if let Some(transfer) = &transfer {
        if !try_use(transfer).is_ok_and(|mut t| t.retire()) { return false }
    }
    #[cfg(not(test))]
    for entry in registry().providers.values() {
        if let Ok(mut encoder) = try_use(&entry.encoder) {
            if encoder.waking.as_ref().is_some_and(|(stream, _)| *stream == Some(key)) {
                encoder.waking = None;
            }
        }
    }
    registry().surfaces.remove(&key);
    true
}

fn picture(w: u32, h: u32) -> Option<usize> {
    (w as usize).checked_mul(h as usize).filter(|&n| n > 0)
}

#[allow(unsafe_code)]
mod abi {
    use super::*;
    #[cfg(test)]
    use crate::{domain, zone_alloc};
    #[cfg(not(test))]
    use relax_compiler::{domain, zone_alloc};

    fn caller() -> Result<u64, i32> {
        match domain::relax_domain_base() {
            0 if crate::wm_authority::is_boot() => Ok(crate::wm_authority::ROOT_OWNER),
            0 => Err(-EPERM),
            owner => Ok(owner),
        }
    }

    fn finish(done: Result<(usize, bool), i32>, out_is_key: *mut u32) -> i64 {
        match done {
            Ok((n, is_key)) => {
                // SAFETY: the entry points checked `out_is_key` is not null; the caller owns
                // the `u32` it points to.
                unsafe { out_is_key.write_unaligned(u32::from(is_key)) };
                n as i64
            }
            Err(errno) => i64::from(errno),
        }
    }

    /// 1 when a hardware video encoder is registered and healthy, with its kind, nominal
    /// bitrate, `FLAG_*` bits and as much of its name as `name_buf[..name_cap]` holds
    /// (NUL-terminated); 0 otherwise. Any out pointer may be null.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwenc_caps(out_kind: *mut u32, out_kbps: *mut u32, out_flags: *mut u32, name_buf: *mut u8, name_cap: usize) -> i32 {
        let Some((caps, pipelined)) = caps_with_pipeline() else { return 0 };
        let mut flags = if caps.zero_copy_surface { FLAG_ZERO_COPY_SURFACE } else { 0 };
        if caps.is_hevc {
            flags |= FLAG_HEVC;
        }
        if caps.fixed_size.is_some() { flags |= FLAG_FIXED_SIZE; }
        if pipelined && caps.zero_copy_surface { flags |= FLAG_PIPELINED_SURFACE; }
        for (out, value) in [(out_kind, caps.kind), (out_kbps, caps.nominal_kbps), (out_flags, flags)] {
            if !out.is_null() {
                // SAFETY: a non-null out pointer is the caller's `u32`.
                unsafe { out.write_unaligned(value) };
            }
        }
        if !name_buf.is_null() && name_cap > 0 {
            let n = caps.name.len().min(name_cap - 1);
            // SAFETY: the caller owns `name_buf[..name_cap]`, and `n < name_cap`.
            unsafe {
                std::ptr::copy_nonoverlapping(caps.name.as_ptr(), name_buf, n);
                name_buf.add(n).write(0);
            }
        }
        1
    }

    /// Desktop surface for the requested bitstream, packed as width:height, or zero.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwenc_surface_size(hevc: u32) -> u64 {
        let Some([w, h]) = registry().surface_size(hevc != 0) else { return 0 };
        (u64::from(w) << 32) | u64::from(h)
    }

    /// Encodes one `w x h` RGBX frame (`0x00RRGGBB`) into `out[..out_cap]`. Returns bytes
    /// written (`>= 0`) or a negative error number.
    #[cfg_attr(not(test), no_mangle)]
    pub extern "C" fn mkp_hwenc_encode_frame(rgbx: *const u32, w: u32, h: u32, force_key: u32, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64 {
        // The provider keeps encoder state past this call.
        let _kept = zone_alloc::kept();
        if rgbx.is_null() || out.is_null() || out_is_key.is_null() || out_cap == 0 || out_cap > isize::MAX as usize {
            return i64::from(-EINVAL);
        }
        let Some(count) = picture(w, h) else { return i64::from(-EINVAL) };
        if count > isize::MAX as usize / 4 { return i64::from(-EINVAL) }
        // SAFETY: the caller owns `rgbx[..w * h]` and `out[..out_cap]` for the call, and the
        // two do not overlap.
        let (pixels, out) = unsafe { (std::slice::from_raw_parts(rgbx, count), std::slice::from_raw_parts_mut(out.cast(), out_cap)) };
        let Some(encoder) = registry().primary().map(|(_, entry)| entry.encoder.clone()) else {
            return i64::from(-ENODEV);
        };
        let encoded = try_use(&encoder).and_then(|mut slot| {
            #[cfg(not(test))]
            let _demand = slot.acquire(None)?;
            slot.encode(Output::Caller(out), |provider, au| provider.encode_rgbx(pixels, w, h, force_key != 0, au))
        });
        finish(encoded, out_is_key)
    }

    /// Encodes the `w x h` picture in the calling domain's surface `handle` (rows
    /// `stride_bytes` apart, pixels of `format`) in place into `out[..out_cap]`. Returns bytes
    /// written (`>= 0`) or a negative error number.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwenc_encode_surface(handle: u64, stride_bytes: u32, format: u32, w: u32, h: u32, force_key: u32, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64 {
        encode_surface(handle, stride_bytes, format, w, h, force_key, 0, None, out, out_cap, out_is_key)
    }

    /// The requested codec and rate travel with the picture under the provider lock.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwenc_encode_surface_at_rate(handle: u64, stride_bytes: u32, format: u32, w: u32, h: u32, force_key: u32, hevc: u32, kbps: u32, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64 {
        encode_surface(handle, stride_bytes, format, w, h, force_key, kbps, Some(hevc != 0), out, out_cap, out_is_key)
    }

    /// Queue a GPU-fenced scanout. A positive ticket belongs to this caller until FIFO finish.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwenc_submit_surface_at_rate(handle: u64, stride_bytes: u32, format: u32, w: u32, h: u32, force_key: u32, hevc: u32, kbps: u32) -> i64 {
        let _kept = zone_alloc::kept();
        if picture(w, h).is_none() { return i64::from(-EINVAL) }
        let surface = HwEncSurface { handle, stride_bytes, format, width: w, height: h, bitrate_kbps: kbps };
        let codec = Some(hevc != 0);
        caller().and_then(|owner| {
            let route = registry().route(owner, surface, codec)?;
            route.submit(owner, surface, codec, force_key != 0, false)
        }).map_or_else(i64::from, |id| id as i64)
    }

    /// A ticket returns -EAGAIN until the preceding picture retires, or while the encoder cannot
    /// answer yet, and may be asked again. Every other answer spends it, a timeout and a short
    /// output buffer included.
    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwenc_finish_surface(id: u64, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64 {
        let _kept = zone_alloc::kept();
        let owner = match caller() { Ok(owner) => owner, Err(e) => return i64::from(e) };
        if out.is_null() || out_is_key.is_null() || out_cap == 0 || out_cap > isize::MAX as usize {
            let _ = finish_surface(owner, id, Output::Caller(&mut []));
            return i64::from(-EINVAL);
        }
        // SAFETY: the caller owns the writable output for the duration of this call.
        let out = unsafe { std::slice::from_raw_parts_mut(out.cast(), out_cap) };
        finish(finish_surface(owner, id, Output::Caller(out)), out_is_key)
    }

    #[cfg_attr(not(test), no_mangle)]
    pub(super) extern "C" fn mkp_hwenc_surface_idle() {
        let _kept = zone_alloc::kept();
        if let Ok(owner) = caller() { surface_idle(owner) }
    }

    fn encode_surface(handle: u64, stride_bytes: u32, format: u32, w: u32, h: u32, force_key: u32, bitrate_kbps: u32, hevc: Option<bool>, out: *mut u8, out_cap: usize, out_is_key: *mut u32) -> i64 {
        let _kept = zone_alloc::kept();
        if out.is_null() || out_is_key.is_null() || out_cap == 0 || out_cap > isize::MAX as usize || picture(w, h).is_none() {
            return i64::from(-EINVAL);
        }
        if ![FORMAT_RGBX8888, FORMAT_BGRA8888, FORMAT_NV12].contains(&format) {
            return i64::from(-EINVAL);
        }
        let owner = match caller() { Ok(owner) => owner, Err(e) => return i64::from(e) };
        let surface = HwEncSurface { handle, stride_bytes, format, width: w, height: h, bitrate_kbps };
        // SAFETY: the caller owns `out[..out_cap]` for the call.
        let out = unsafe { std::slice::from_raw_parts_mut(out.cast(), out_cap) };
        let route = registry().route(owner, surface, hevc);
        finish(route.and_then(|r| r.encode(owner, surface, hevc, force_key != 0, Output::Caller(out))), out_is_key)
    }
}

pub use abi::mkp_hwenc_encode_frame;

/// Registers the `mkp_hwenc_*` host functions. They need no encoder to be up.
pub fn register_symbols() -> Result<(), String> {
    let symbols: [(&'static str, usize); 8] = [
        ("mkp_hwenc_surface_size", abi::mkp_hwenc_surface_size as *const () as usize),
        ("mkp_hwenc_submit_surface_at_rate", abi::mkp_hwenc_submit_surface_at_rate as *const () as usize),
        ("mkp_hwenc_finish_surface", abi::mkp_hwenc_finish_surface as *const () as usize),
        ("mkp_hwenc_surface_idle", abi::mkp_hwenc_surface_idle as *const () as usize),
        ("mkp_hwenc_encode_surface_at_rate", abi::mkp_hwenc_encode_surface_at_rate as *const () as usize),
        ("mkp_hwenc_caps", abi::mkp_hwenc_caps as *const () as usize),
        ("mkp_hwenc_encode_frame", abi::mkp_hwenc_encode_frame as *const () as usize),
        ("mkp_hwenc_encode_surface", abi::mkp_hwenc_encode_surface as *const () as usize),
    ];
    for (name, addr) in symbols {
        if !shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the host function {name}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    static TEST_REGISTRY: Mutex<()> = Mutex::new(());

    struct Peer;

    impl EncoderTransfer for Peer {
        fn stage(&mut self, surface: HwEncSurface) -> Result<HwEncSurface, i32> {
            assert_eq!(surface.handle, 21);
            Ok(HwEncSurface { handle: 34, ..surface })
        }

        fn retire(&mut self) -> bool { true }
    }

    struct Local;

    impl HwEncProvider for Local {
        fn caps(&self) -> Option<HwEncCaps> {
            Some(HwEncCaps { is_hevc: false, ..Scanout.caps().unwrap() })
        }
        fn encode_rgbx(&mut self, _: &[u32], _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<bool, i32> {
            Err(-EOPNOTSUPP)
        }
        fn encode_surface(&mut self, owner: u64, surface: HwEncSurface, key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
            assert_eq!((owner, surface.handle), (2, 34));
            out.push(1);
            Ok(key)
        }
    }

    #[test]
    fn desklink_prefers_local_and_only_bridges_a_bound_owner_and_handle() {
        let mut table = HwEncRegistry::default();
        table.providers.insert(GpuId(3), Entry::new(Encoder::new(Box::new(Scanout))));
        table.providers.insert(GpuId(4), Entry::new(Encoder::new(Box::new(Local))));
        table.bind(2, 21, GpuId(3), Some((GpuId(4), Box::new(Peer)))).unwrap();
        let surface = HwEncSurface {
            handle: 21, width: 3840, height: 2400, stride_bytes: 3840, format: FORMAT_NV12, bitrate_kbps: 8000,
        };
        assert_eq!(surface.dma_rect(), Ok((3840, 3600)));
        assert_eq!(HwEncSurface { width: 3838, ..surface }.dma_rect(), Err(-EOPNOTSUPP));
        assert_eq!(HwEncSurface { height: 2399, ..surface }.dma_rect(), Err(-EOPNOTSUPP));
        assert_eq!(HwEncSurface { height: u32::MAX - 1, ..surface }.dma_rect(), Err(-EINVAL));
        assert!(matches!(table.route(1, surface, None), Err(e) if e == -EPERM));
        assert!(matches!(table.route(2, HwEncSurface { handle: 22, ..surface }, None), Err(e) if e == -EPERM));
        let mut bytes = Vec::new();
        let local = table.route(2, surface, None).unwrap();
        assert!(local.transfer.is_none());
        assert_eq!(local.encode(2, surface, None, true, Output::Owned(&mut bytes)), Ok((4, true)));
        assert_eq!(u32::from_le_bytes(bytes[..].try_into().unwrap()), 8000);
        let peer = table.route(2, surface, Some(false)).unwrap();
        assert!(peer.transfer.is_some());
        assert_eq!(peer.encode(2, surface, Some(false), false, Output::Owned(&mut bytes)), Ok((1, false)));
        assert_eq!(bytes[0], 1);
    }

    struct Scanout;
    impl HwEncProvider for Scanout {
        fn caps(&self) -> Option<HwEncCaps> {
            Some(HwEncCaps { kind: KIND_APPLE_AVE, name: "test HEVC", nominal_kbps: 35000,
                zero_copy_surface: true, is_hevc: true, fixed_size: Some([3840, 2400]) })
        }

        fn encode_rgbx(&mut self, _: &[u32], _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<bool, i32> {
            Err(-EOPNOTSUPP)
        }

        fn encode_surface(&mut self, owner: u64, surface: HwEncSurface, key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
            assert_ne!(owner, 0);
            out.extend_from_slice(&surface.bitrate_kbps.to_le_bytes());
            Ok(key)
        }
    }

    struct Band(u8);

    struct Direct(u8, bool);

    impl HwEncTicket for Direct {
        fn finish(&mut self, _: &mut Vec<u8>) -> Result<bool, i32> {
            panic!("the caller's buffer should receive the bitstream directly")
        }
        fn finish_into(&mut self, out: &mut [MaybeUninit<u8>], _: &mut Vec<u8>) -> Result<(usize, bool), i32> {
            out.get_mut(..2).ok_or(-ENOSPC)?.write_copy_of_slice(&[self.0, 0]);
            Ok((2, self.1))
        }
    }

    impl HwEncProvider for Band {
        fn caps(&self) -> Option<HwEncCaps> {
            Some(HwEncCaps { kind: KIND_NVIDIA_NVENC, is_hevc: false, ..Scanout.caps().unwrap() })
        }
        fn encode_rgbx(&mut self, _: &[u32], _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<bool, i32> {
            Err(-EOPNOTSUPP)
        }
        fn is_pipelined_surface(&self) -> bool { true }
        fn submit_surface(&mut self, owner: u64, s: HwEncSurface, key: bool) -> Result<Box<dyn HwEncTicket>, i32> {
            assert_eq!((owner, s.handle), (1, 0));
            Ok(Box::new(Direct(self.0, key)))
        }
        fn encode_surface(&mut self, owner: u64, s: HwEncSurface, key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
            assert_eq!(owner, 1);
            out.extend_from_slice(&[self.0, s.handle.try_into().unwrap()]);
            Ok(key)
        }
    }

    #[test]
    fn desklink_routes_scanout_and_each_owned_slot_to_its_gpu() {
        let _test = TEST_REGISTRY.lock().unwrap();
        let (a, b) = (GpuId(2), GpuId(u16::MAX));
        register_provider_at(a, Box::new(Band(1)));
        register_provider_at(b, Box::new(Band(2)));
        set_scanout_gpu(b);
        allow_privileged_root(true);
        let mut bytes = [0; 2];
        let encode = |handle, out: &mut [u8]| abi::mkp_hwenc_encode_surface_at_rate(
            handle, 0, FORMAT_BGRA8888, 3840, 2400, 1, 0, 8000, out.as_mut_ptr(), out.len(), &mut 0,
        );
        assert_eq!(encode(0, &mut bytes), 2);
        assert_eq!(bytes, [2, 0]);
        let id = SurfaceId(u32::MAX);
        let slots = [bind_desklink(1, a, id, [11, 12, 13]).unwrap(), bind_desklink(1, b, id, [21, 22, 23]).unwrap()];
        assert_eq!(bind_desklink(1, a, id, [1, 2, 3]), Err(-EAGAIN));
        assert_eq!((DesklinkSurface { gpu: a, id, slot: 3 }).handle(), Err(-EINVAL));
        for (i, ring) in slots.iter().enumerate() {
            for &key in ring {
                let handle = key.handle().unwrap();
                assert_eq!(DesklinkSurface::from_handle(handle), Some(key));
                assert_eq!(encode(handle, &mut bytes), 2);
                assert_eq!(bytes, [1 + i as u8, 11 + 10 * i as u8 + key.slot]);
            }
        }
        let inputs = [(slots[0][2], 2048), (slots[1][1], 2048)];
        assert!(matches!(nvenc_tiles(2, [1920, 1080], 9000, &inputs), Err(e) if e == -EPERM));
        assert!(matches!(nvenc_tiles(1, [1920, 1080], 9000, &[inputs[0]; 2]), Err(e) if e == -EOPNOTSUPP));
        let tiles = nvenc_tiles(1, [1920, 1080], 9000, &inputs).unwrap();
        assert_eq!(tiles[0].top, 0);
        assert_eq!(tiles[1].top, tiles[0].surface().height);
        assert_eq!(tiles[1].top % 16, 0);
        assert_eq!(tiles[1].top + tiles[1].surface().height, 1080);
        assert_eq!(tiles.iter().map(|t| t.surface().bitrate_kbps).sum::<u32>(), 9000);
        for (tile, (gpu, expected)) in tiles.iter().zip([(a, [1, 13]), (b, [2, 22])]) {
            assert_eq!(tile.gpu(), gpu);
            let mut out = Vec::with_capacity(2);
            let ptr = out.as_ptr();
            assert_eq!(tile.encode(true, &mut out), Ok(true));
            assert_eq!(out.as_ptr(), ptr);
            assert_eq!(out, expected);
        }
        assert!(!unbind_surface(1, slots[0][0].handle().unwrap()));
        drop(tiles);
        for ring in slots {
            assert!(unbind_surface(1, ring[1].handle().unwrap()));
            assert_eq!(encode(ring[2].handle().unwrap(), &mut bytes), -i64::from(EPERM));
        }
        assert!(unregister_provider_at(a) && unregister_provider_at(b));
        registry().scanout = None;
        allow_privileged_root(false);
    }

    #[test]
    fn registered_surface_mode_and_encode_agree_on_codec_and_rate() {
        let _test = TEST_REGISTRY.lock().unwrap();
        register_provider(Box::new(Scanout));
        let mut flags = 0;
        assert_eq!(abi::mkp_hwenc_caps(std::ptr::null_mut(), std::ptr::null_mut(), &mut flags, std::ptr::null_mut(), 0), 1);
        assert_eq!(flags, FLAG_HEVC | FLAG_ZERO_COPY_SURFACE | FLAG_FIXED_SIZE);
        assert_eq!(abi::mkp_hwenc_surface_size(0), 0);
        assert_eq!(abi::mkp_hwenc_surface_size(1), (3840 << 32) | 2400);
        let mut out = [0; 4];
        let mut is_key = 0;
        allow_privileged_root(true);
        assert_eq!(abi::mkp_hwenc_submit_surface_at_rate(0, 0, FORMAT_BGRA8888, 3840, 2400, 0, 1, 35000), -i64::from(EOPNOTSUPP));
        for (hevc, key, kbps, expected) in [(0, 1, 35000, -i64::from(EOPNOTSUPP)), (1, 1, 35000, 4), (1, 0, 24000, 4)] {
            let rc = abi::mkp_hwenc_encode_surface_at_rate(0, 0, FORMAT_BGRA8888, 3840, 2400,
                key, hevc, kbps, out.as_mut_ptr(), out.len(), &mut is_key);
            assert_eq!(rc, expected);
            if rc > 0 {
                assert_eq!(is_key, key);
                assert_eq!(u32::from_le_bytes(out), kbps);
            }
        }
        allow_privileged_root(false);
        bind_surface(2, 0, GpuId(0), None).unwrap();
        let image = HwEncSurface {
            handle: 0, width: 3840, height: 2400, stride_bytes: 0, format: FORMAT_BGRA8888, bitrate_kbps: 35000,
        };
        let lease = registry().route(2, image, None).unwrap();
        assert!(!unbind_surface(2, 0));
        assert!(!unregister_provider_at(GpuId(0)));
        drop(lease);
        assert!(unbind_surface(2, 0));
        assert!(unregister_provider_at(GpuId(0)));
        assert!(caps().is_none());
    }

    /// A desktop encoder whose size follows the desktop's.
    struct Resized(Arc<Mutex<[u32; 2]>>, bool);

    impl HwEncProvider for Resized {
        fn caps(&self) -> Option<HwEncCaps> {
            Some(HwEncCaps { fixed_size: Some(*self.0.lock().unwrap()), ..Scanout.caps().unwrap() })
        }
        fn is_pipelined_surface(&self) -> bool { self.1 }
        fn encode_rgbx(&mut self, _: &[u32], _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<bool, i32> {
            Err(-EOPNOTSUPP)
        }
        fn encode_surface(&mut self, _: u64, s: HwEncSurface, key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
            assert_eq!([s.width, s.height], *self.0.lock().unwrap(), "only pictures of the desktop's size arrive");
            out.push(1);
            Ok(key)
        }
        fn submit_surface(&mut self, owner: u64, s: HwEncSurface, key: bool) -> Result<Box<dyn HwEncTicket>, i32> {
            self.encode_surface(owner, s, key, &mut Vec::new())?;
            Ok(Box::new(Direct(1, key)))
        }
    }

    /// Two viewers take turns at the desktop's size. A picture queued before a resize is left
    /// out, never an error, and a picture of the size the desktop has now is always encoded,
    /// whatever size a capability query saw last.
    #[test]
    fn a_resized_desktop_leaves_out_stale_pictures_and_encodes_the_new_size_at_once() {
        let _test = TEST_REGISTRY.lock().unwrap();
        let (small, large) = ([1500, 958], [1696, 1080]);
        for pipelined in [false, true] {
            let desktop = Arc::new(Mutex::new(small));
            register_provider(Box::new(Resized(desktop.clone(), pipelined)));
            allow_privileged_root(true);
            let encode = |[w, h]: [u32; 2], hevc: u32| {
                let mut key = 0;
                let rc = abi::mkp_hwenc_encode_surface_at_rate(0, 0, FORMAT_BGRA8888, w, h, 1, hevc, 8000, [0; 4].as_mut_ptr(), 4, &mut key);
                (rc, key)
            };
            let skipped = (-i64::from(EAGAIN), 0);
            let coded = (if pipelined { 2 } else { 1 }, 1);
            assert_eq!(encode(small, 1), coded);
            for (now, before) in [(large, small), (small, large), (large, small)] {
                *desktop.lock().unwrap() = now;
                assert_eq!(encode(before, 1), skipped);
                assert_eq!(encode(now, 1), coded, "with no capability query since the resize");
                // The next resize finds the size this query saw.
                assert_eq!(caps().unwrap().fixed_size, Some(now));
            }
            // A codec the encoder does not have is no resize.
            assert_eq!(encode(large, 0), (-i64::from(EOPNOTSUPP), 0));
            assert!(registry().pending.is_empty());
            allow_privileged_root(false);
            assert!(unregister_provider_at(GpuId(0)));
        }
    }

    #[derive(Default)]
    struct Probe {
        /// Answers of `-EAGAIN` before the next picture.
        busy: AtomicUsize,
        slots: AtomicUsize,
        queued: AtomicU64,
        idle: AtomicBool,
    }

    struct Pipeline(Arc<Probe>);

    impl HwEncProvider for Pipeline {
        fn caps(&self) -> Option<HwEncCaps> { Scanout.caps() }
        fn is_pipelined_surface(&self) -> bool { true }
        fn encode_rgbx(&mut self, _: &[u32], _: u32, _: u32, _: bool, _: &mut Vec<u8>) -> Result<bool, i32> {
            Err(-EOPNOTSUPP)
        }
        fn submit_surface(&mut self, _: u64, s: HwEncSurface, key: bool) -> Result<Box<dyn HwEncTicket>, i32> {
            if self.0.slots.load(Ordering::Acquire) == 2 { return Err(-EAGAIN) }
            self.0.slots.fetch_add(1, Ordering::AcqRel);
            Ok(Box::new(ProbeTicket(self.0.clone(), s.bitrate_kbps, key)))
        }
        fn surface_idle(&mut self) { self.0.idle.store(true, Ordering::Release) }
    }

    struct ProbeTicket(Arc<Probe>, u32, bool);

    impl HwEncTicket for ProbeTicket {
        fn finish(&mut self, out: &mut Vec<u8>) -> Result<bool, i32> {
            let encoder = REGISTRY.try_lock().unwrap().primary().unwrap().1.encoder.clone();
            assert!(encoder.try_lock().is_ok());
            if self.0.busy.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1)).is_ok() { return Err(-EAGAIN) }
            if self.1 == 35000 {
                // Submit the successor from inside the first wait to prove lock independence.
                let id = submit(24000, false);
                assert!(id > 0);
                self.0.queued.store(id as u64, Ordering::Release);
                assert_eq!(submit(16000, false), -i64::from(EAGAIN));
                assert_eq!(collect(id as u64, &mut [0; 4]).0, -i64::from(EAGAIN));
            }
            self.0.slots.fetch_sub(1, Ordering::AcqRel);
            if self.1 == 8000 { return Err(-110) }
            out.extend_from_slice(&self.1.to_le_bytes());
            Ok(self.2)
        }
    }

    fn submit(rate: u32, key: bool) -> i64 {
        abi::mkp_hwenc_submit_surface_at_rate(0, 0, FORMAT_BGRA8888, 3840, 2400, u32::from(key), 1, rate)
    }

    fn collect(id: u64, out: &mut [u8]) -> (i64, u32) {
        let mut key = 0;
        (abi::mkp_hwenc_finish_surface(id, out.as_mut_ptr(), out.len(), &mut key), key)
    }

    #[test]
    fn scanout_tickets_overlap_and_retire_in_order_without_holding_the_encoder() {
        let _test = TEST_REGISTRY.lock().unwrap();
        register_symbols().unwrap();
        let probe = Arc::new(Probe::default());
        register_provider(Box::new(Pipeline(probe.clone())));
        allow_privileged_root(true);
        let mut flags = 0;
        assert_eq!(abi::mkp_hwenc_caps(std::ptr::null_mut(), std::ptr::null_mut(), &mut flags, std::ptr::null_mut(), 0), 1);
        assert_ne!(flags & FLAG_PIPELINED_SURFACE, 0);
        let first = submit(35000, true);
        assert!(first > 0);
        let mut out = [0; 4];
        let sync = |out: &mut [u8]| abi::mkp_hwenc_encode_surface_at_rate(0, 0, FORMAT_BGRA8888,
            3840, 2400, 1, 1, 20000, out.as_mut_ptr(), out.len(), &mut 0);
        assert_eq!(sync(&mut out), -i64::from(EAGAIN));
        let surface = HwEncSurface {
            handle: 0, width: 3840, height: 2400, stride_bytes: 0, format: FORMAT_BGRA8888, bitrate_kbps: 24000,
        };
        let other = registry().route(2, surface, None).unwrap();
        assert_eq!(other.submit(2, surface, None, false, false), Err(-EAGAIN));
        assert_eq!(finish_surface(2, first as u64, Output::Caller(&mut [])), Err(-EPERM));
        abi::mkp_hwenc_surface_idle();
        assert!(!probe.idle.load(Ordering::Acquire));
        assert_eq!(collect(first as u64, &mut out), (4, 1));
        assert_eq!(u32::from_le_bytes(out), 35000);
        let second = probe.queued.load(Ordering::Acquire);
        assert!(second > first as u64);
        assert_eq!(collect(first as u64, &mut out).0, -i64::from(EINVAL));
        assert_eq!(collect(second, &mut out), (4, 0));
        assert_eq!(u32::from_le_bytes(out), 24000);

        bind_surface(1, 0, GpuId(0), None).unwrap();
        let timed_out = submit(8000, false);
        assert!(timed_out > second as i64);
        assert!(!unbind_surface(1, 0));
        assert!(!unregister_provider_at(GpuId(0)));
        assert_eq!(collect(timed_out as u64, &mut out).0, -110);
        assert!(unbind_surface(1, 0));
        // A client that went away leaves its ticket first in line until it is reaped.
        let lost = submit(4000, true);
        let encoder = registry().primary().unwrap().1.encoder.clone();
        reap_unclaimed(&encoder, UNCLAIMED);
        assert!(registry().pending.contains_key(&(lost as u64)), "a fresh ticket is its client's");
        reap_unclaimed(&encoder, Duration::ZERO);
        drop(encoder);
        assert_eq!(collect(lost as u64, &mut out).0, -i64::from(EINVAL));
        assert_eq!(probe.slots.load(Ordering::Acquire), 0);
        // An encoder that is not ready keeps the ticket for the next try, but a synchronous call's
        // is dropped with it.
        probe.busy.store(1, Ordering::Release);
        let retried = submit(4000, true);
        assert_eq!(collect(retried as u64, &mut out).0, -i64::from(EAGAIN));
        assert_eq!(collect(retried as u64, &mut out), (4, 1));
        assert_eq!(u32::from_le_bytes(out), 4000);
        // A domain that ends leaves no ticket, and its encoder idles.
        for rate in [4000, 5000] { assert!(submit(rate, true) > 0); }
        reap_owner(2);
        assert_eq!(registry().pending.len(), 2, "another domain's end");
        assert!(!unregister_provider_at(GpuId(0)), "fresh tickets are their client's");
        reap_owner(1);
        assert!(registry().pending.is_empty() && probe.idle.swap(false, Ordering::AcqRel));
        assert_eq!(probe.slots.load(Ordering::Acquire), 0);
        let short = submit(16000, true);
        assert_eq!(collect(short as u64, &mut [0; 1]).0, -i64::from(ENOSPC));
        assert_eq!(sync(&mut out), 4);
        assert_eq!(u32::from_le_bytes(out), 20000);
        abi::mkp_hwenc_surface_idle();
        assert!(probe.idle.load(Ordering::Acquire));
        assert_eq!(probe.slots.load(Ordering::Acquire), 0);
        assert!(registry().pending.is_empty());
        // A ticket left long ago keeps no provider.
        let left = submit(4000, true) as u64;
        registry().pending.get_mut(&left).unwrap().submitted = Instant::now().checked_sub(UNCLAIMED).unwrap();
        assert!(unregister_provider_at(GpuId(0)));
        assert!(registry().pending.is_empty());
        assert_eq!(probe.slots.load(Ordering::Acquire), 0);
        allow_privileged_root(false);
    }
}
