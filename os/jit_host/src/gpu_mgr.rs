//! One HAL, one owner per live device. A session's location stays fixed from open to
//! close, including while another adapter is being reset or resumed.
#![forbid(unsafe_code)]

use crate::display_mgr::{AmdDisplayDriver, DisplayImage, DisplayManager, IntelDisplayDriver, PeerOutput};
use crate::gpu_bridge::{AmdBridgeGpu, BridgeEndpoint, BridgeEngines, BridgeError, BridgeGpu, BridgeRequest,
    DmaQuarantine, IntelBridgeGpu, OsGpuBridge, PeerAperture};
use crate::gpu_pm::{Demand, GpuRuntimePm, PciPower, Phase, PowerDriver, PowerRef};
use crate::gpu_registry::{Driver, GpuAdapter, GpuRegistry, NvEndpoint};
use crate::hal_amd::LiveAmdBackend;
use crate::hal_intel::LiveIntelBackend;
use crate::qos::GpuClass;
use crate::topology::*;
use crate::KernelPalTable;
use makepad_hal::buffers::CmdView;
use makepad_hal::session::{World, HOST};
use makepad_hal::{Backend, HalInfo, Id, Pixels};
use makepad_os_core::display_layout::OutputId;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Displays = Arc<Mutex<DisplayManager>>;

// Both local backends have one back buffer. Acknowledging a queued flip pins it until
// the driver's next readiness probe observes the latch. A busy manager cannot lose the frame.
#[derive(Default)]
pub(crate) struct PrimaryFlip {
    queued: Option<(u64, u32, u32, u32)>,
}

impl PrimaryFlip {
    pub(crate) fn present(&mut self, displays: &Displays, gpu: GpuId, now: u64,
        image: Option<(u64, u32, u32, u32)>) -> (bool, Option<u64>)
    {
        if let Some(frame) = image {
            if self.queued.is_some() { return (false, None) }
            self.queued = Some(frame);
        }
        let Ok(mut manager) = displays.try_lock() else { return (image.is_some(), None) };
        if let Some((addr, pitch, width, height)) = self.queued {
            if !manager.connected(gpu) {
                self.queued = None;
                return (image.is_none(), None);
            }
            match manager.present_primary(gpu, addr, pitch, width, height, now) {
                Ok(true) => self.queued = None,
                Ok(false) => {}
                Err(e) => {
                    self.queued = None;
                    eprintln!("[gpu] {gpu:?} primary flip failed: {e}");
                    return (false, None);
                }
            }
            return (image.is_some(), None);
        }
        (!manager.connected(gpu) || manager.primary_ready(gpu), manager.primary_address(gpu))
    }
}

/// A live adapter may also lend its copy engine in a short section. No asynchronous
/// job or mapping can outlive its demand reference.
pub trait Resident: Backend {
    fn describe(&self, _identity: &mut GpuIdentity) {}
    fn idle(&self) -> bool { false }
    fn visit(&mut self, _gpu: GpuId, _f: &mut dyn FnMut(&mut dyn BridgeGpu)) {}
}

impl Resident for LiveAmdBackend {
    fn describe(&self, identity: &mut GpuIdentity) {
        identity.owns_gop_fb |= self.owns_gop();
        if !self.dev.profile.is_apu { identity.vram_bytes = self.dev.vram_size }
        if let Some(gc) = self.dev.discovery.gc_info {
            identity.compute_score = gc.num_se.saturating_mul(gc.num_sa_per_se).saturating_mul(gc.num_cu_per_sh);
        }
    }

    fn idle(&self) -> bool {
        self.dev.gfx.is_idle(&self.dev.alloc) && self.dev.sdma.is_idle(&self.dev.alloc)
            && self.dev.mec().is_none_or(|m| m.is_idle(&self.dev.alloc))
            && self.dev.probe_displays().is_empty()
            && makepad_os_amd::DcnDisplay::poll_hpd_status(&self.dev.mmio, &self.dev.bases) == 0
    }

    fn visit(&mut self, id: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        f(&mut AmdBridgeGpu { id, device: &mut self.dev, clock: &self.clock });
    }
}

impl Resident for LiveIntelBackend {
    fn describe(&self, identity: &mut GpuIdentity) {
        identity.owns_gop_fb |= self.owns_gop();
        if self.dev.profile.is_integrated || self.dev.lmem_size == 0 {
            identity.kind = GpuKind::Integrated;
        } else {
            identity.vram_bytes = self.dev.lmem_size;
        }
    }

    fn idle(&self) -> bool {
        self.engines_idle() && self.dev.probe_displays().is_empty()
            && makepad_os_intel::IntelDisplay::poll_hpd_status(&self.dev.mmio) == 0
    }

    fn visit(&mut self, id: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        f(&mut IntelBridgeGpu { id, device: &mut self.dev, clock: &self.clock });
    }
}

fn open(pal: &'static KernelPalTable, adapter: &GpuAdapter, displays: &Displays)
    -> Result<Box<dyn Resident>, String>
{
    let id = adapter.identity.id;
    let display = displays.clone();
    let mut flip = PrimaryFlip::default();
    match adapter.driver {
        Driver::Amd(_) => {
            let mut backend = LiveAmdBackend::open_live_at(pal, adapter.index, adapter.desc)?;
            backend.shader_dialect = adapter.identity.dialect;
            let driver = AmdDisplayDriver::new(id, backend.dev.mmio, backend.dev.bases);
            let mut manager = displays.lock().map_err(|_| "display manager poisoned")?;
            manager.add_driver(driver);
            manager.reconcile();
            backend.present = Some(Box::new(move |now, fb| {
                flip.present(&display, id, now, fb.map(|b| (b.buf.pa, b.stride_bytes, b.width, b.height)))
            }));
            Ok(Box::new(backend))
        }
        Driver::Intel(_) => {
            let mut backend = LiveIntelBackend::open_live_at(pal, adapter.index, adapter.desc)?;
            backend.shader_dialect = adapter.identity.dialect;
            let driver = IntelDisplayDriver::new(id, backend.dev.mmio);
            let mut manager = displays.lock().map_err(|_| "display manager poisoned")?;
            manager.add_driver(driver);
            manager.reconcile();
            backend.present = Some(Box::new(move |now, fb| {
                flip.present(&display, id, now, fb.and_then(|b| Some((u64::from(b.ggtt_offset?), b.stride_bytes, b.width, b.height))))
            }));
            Ok(Box::new(backend))
        }
        _ => Err("adapter has no PCI display factory".into()),
    }
}

type Parked = Arc<Mutex<Option<Box<dyn Resident>>>>;

struct DisplayEndpoint {
    gpu: GpuId,
    _power: Option<PowerRef>,
}

impl BridgeEndpoint for DisplayEndpoint {
    fn try_visit(&mut self, _: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        // A standalone worker cannot drive an engine owned by the inline HAL.
    }

    fn visit_with(&mut self, engines: &mut dyn BridgeEngines, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        engines.try_visit(self.gpu, f);
    }
}

impl BridgeEngines for Vec<Slot> {
    fn try_visit(&mut self, gpu: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        if let Some(slot) = self.get_mut(usize::from(gpu.0)) {
            slot.visit(gpu, f);
        }
    }
}

struct PciDriver {
    power: PciPower,
    registry: Arc<GpuRegistry>,
    gpu: GpuId,
    parked: Parked,
    displays: Displays,
}

impl PowerDriver for PciDriver {
    fn quiesce(&mut self) -> bool {
        let device = {
            let Ok(mut parked) = self.parked.try_lock() else { return false };
            let Some(device) = parked.as_ref() else { return false };
            if !device.idle() { return false }
            let Ok(mut displays) = self.displays.try_lock() else { return false };
            displays.reconcile();
            if displays.connected(self.gpu) || !displays.remove_driver(self.gpu) { return false }
            parked.take()
        };
        // Driver Drop performs the last page-table invalidations before PAL stops DMA.
        drop(device);
        true
    }

    fn set_power_state(&mut self, state: u8) -> Result<(), String> {
        self.power.set(state)?;
        if state == 3 {
            self.displays.lock().map_err(|_| "display manager poisoned")?.device_stopped(self.gpu);
        }
        Ok(())
    }

    fn restore(&mut self) -> Result<(), String> {
        let adapter = self.registry.get(self.gpu).ok_or("lost adapter")?;
        let device = open(self.power.pal, adapter, &self.displays)?;
        *self.parked.lock().map_err(|_| "PM transfer poisoned")? = Some(device);
        Ok(())
    }
}

#[derive(Default)]
struct Slot {
    active: Option<Box<dyn Resident>>,
    external: Option<NvEndpoint>,
    parked: Parked,
    pm: Option<Arc<GpuRuntimePm>>,
    monitor: Option<PowerRef>,
    users: usize,
}

impl Slot {
    fn endpoint(&mut self, gpu: GpuId) -> Option<DisplayEndpoint> {
        let power = self.pm.as_ref().map(|pm| pm.acquire(Demand::Bridge));
        if power.as_ref().is_some_and(|p| !p.ready()) { return None }
        Some(DisplayEndpoint { gpu, _power: power })
    }

    fn visit(&mut self, gpu: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
        if let Some(device) = self.active.as_mut() {
            device.visit(gpu, f);
        } else if let Some(endpoint) = &mut self.external {
            endpoint.try_visit(f);
        } else if let Ok(mut parked) = self.parked.try_lock() {
            if let Some(device) = parked.as_mut() { device.visit(gpu, f) }
        }
    }

    fn take_ready(&mut self) -> bool {
        if self.active.is_none() {
            if let Ok(mut parked) = self.parked.try_lock() { self.active = parked.take() }
        }
        self.active.is_some()
    }

    fn park_idle(&mut self) {
        if self.pm.is_some() && self.users == 0 && self.active.is_some() {
            if let Ok(mut parked) = self.parked.try_lock() { *parked = self.active.take() }
        }
    }
}

struct Route {
    gpu: GpuId,
    class: GpuClass,
    _session: Option<PowerRef>,
    // A cold open falls back for this session. Keep the wake request through the
    // first step so a retry can use the requested adapter without waiting here.
    waking: Option<PowerRef>,
}

pub struct OsCompositeBackend {
    registry: Arc<GpuRegistry>,
    identities: Vec<GpuIdentity>,
    slots: Vec<Slot>,
    routes: BTreeMap<u32, Route>,
    primary: GpuId,
    clock: Option<extern "C" fn() -> u64>,
    topology_generation: Option<u64>,
    pub displays: Displays,
    pub policy: GpuPlacementPolicy,
    pub roles: BTreeMap<String, WorkloadRole>,
    on_battery: bool,
    pub profile: PowerProfile,
}

impl OsCompositeBackend {
    pub fn open_live(pal: &'static KernelPalTable, registry: Arc<GpuRegistry>) -> Result<Self, String> {
        let displays = registry.displays.clone();
        let mut devices = Vec::new();
        for adapter in &registry.adapters {
            if !matches!(adapter.driver, Driver::Amd(_) | Driver::Intel(_)) { continue }
            match open(pal, adapter, &displays) {
                Ok(driver) => devices.push((adapter.identity.id, driver)),
                Err(e) => eprintln!("[gpu] {} unavailable: {e}", adapter.identity.persistent_key),
            }
        }
        let mut composite = Self::from_devices(registry, devices, displays)?;
        composite.clock = Some(pal.monotonic_ns);
        for adapter in &composite.registry.adapters {
            let gpu = adapter.identity.id;
            let slot = &mut composite.slots[usize::from(gpu.0)];
            if !adapter.supports_pm || gpu == composite.primary || slot.active.is_none()
                || composite.identities[usize::from(gpu.0)].kind != GpuKind::Discrete
                || composite.identities[usize::from(gpu.0)].owns_gop_fb { continue }
            let driver = PciDriver {
                power: PciPower { pal, index: adapter.index },
                registry: composite.registry.clone(), gpu, parked: slot.parked.clone(),
                displays: composite.displays.clone(),
            };
            match GpuRuntimePm::start(driver, composite.on_battery) {
                Ok(pm) => {
                    slot.pm = Some(Arc::new(pm));
                    slot.park_idle();
                }
                Err(e) => eprintln!("[gpu] {gpu:?} remains awake: {e}"),
            }
        }
        composite.sync_outputs(true);
        Ok(composite)
    }

    pub fn from_devices(registry: Arc<GpuRegistry>, devices: Vec<(GpuId, Box<dyn Resident>)>,
        displays: Displays) -> Result<Self, String>
    {
        let mut slots: Vec<_> = registry.adapters.iter().map(|a| Slot {
            external: a.nv_endpoint(), ..Slot::default()
        }).collect();
        let mut identities: Vec<_> = registry.adapters.iter().map(|a| a.live_identity().clone()).collect();
        for id in &mut identities { id.power_state = GpuPowerState::Faulted }
        for (gpu, backend) in devices {
            let slot = slots.get_mut(usize::from(gpu.0)).ok_or("unregistered adapter")?;
            let identity = &mut identities[usize::from(gpu.0)];
            if slot.active.is_some() || backend.info().dialect != identity.dialect {
                return Err("duplicate adapter or incompatible shader dialect".into());
            }
            backend.describe(identity);
            slot.active = Some(backend);
            identity.power_state = GpuPowerState::D0Active;
        }
        let mut this = Self {
            registry, slots, identities, displays, routes: BTreeMap::new(), primary: GpuId(0),
            policy: GpuPlacementPolicy::default(), roles: BTreeMap::new(), on_battery: false,
            profile: PowerProfile::Balanced, clock: None, topology_generation: None,
        };
        this.sync_outputs(true);
        this.primary = this.resolve(WorkloadRole::Compositor, None).ok_or("no usable GPU")?;
        for (adapter, id) in this.registry.adapters.iter().zip(&this.identities) {
            if id.power_state == GpuPowerState::D0Active { adapter.record_probe(id) }
        }
        Ok(this)
    }

    fn sync_outputs(&mut self, force: bool) {
        let Ok(displays) = self.displays.try_lock() else { return };
        let revision = displays.topology_generation();
        if !force && self.topology_generation == Some(revision) { return }
        self.topology_generation = Some(revision);
        for id in &mut self.identities {
            id.connected_outputs = 0;
            id.owns_builtin_panel = false;
        }
        for head in displays.topology().outputs() {
            if let Some(id) = self.identities.get_mut(usize::from(head.id.gpu_id)) {
                use makepad_os_core::display_layout::ConnectorKind;
                id.connected_outputs += 1;
                id.owns_builtin_panel |= matches!(head.connector, ConnectorKind::Edp | ConnectorKind::MipiDsi);
            }
        }
        for (identity, slot) in self.identities.iter_mut().zip(&mut self.slots) {
            identity.display_heads = identity.display_heads.max(identity.connected_outputs);
            let Some(pm) = &slot.pm else { continue };
            if identity.connected_outputs == 0 { slot.monitor = None }
            else if slot.monitor.is_none() { slot.monitor = Some(pm.acquire(Demand::Monitor)) }
            identity.power_state = match pm.phase() {
                Phase::D0Active => GpuPowerState::D0Active,
                Phase::D0Idle => GpuPowerState::D0Idle,
                Phase::D3Cold => GpuPowerState::D3Cold,
                Phase::Faulted => GpuPowerState::Faulted,
                _ => GpuPowerState::D3Hot,
            };
        }
    }

    fn resolve(&self, role: WorkloadRole, app: Option<&str>) -> Option<GpuId> {
        resolve_gpu(role, app, &self.identities, &self.policy, self.on_battery, self.profile, 0)
    }

    /// Map a physical output on the owning worker. Neither probing nor TLB
    /// invalidation runs in submit. A cold adapter is retried after its wake.
    pub fn attach_peer(&mut self, pal: &'static KernelPalTable, producer: GpuId, output: OutputId,
        request: BridgeRequest, targets: Vec<DisplayImage>, peer: Option<PeerAperture<'_>>,
        quarantine: &mut DmaQuarantine) -> Result<(), BridgeError>
    {
        let consumer = GpuId(output.gpu_id);
        if producer == consumer || request.consumer_use != crate::bridge::ConsumerUse::DirectScanout {
            return Err(BridgeError::InvalidSurface);
        }
        let [source, target] = self.slots.get_disjoint_mut([usize::from(producer.0), usize::from(consumer.0)])
            .map_err(|_| BridgeError::WrongAdapter)?;
        let src = source.endpoint(producer).ok_or(BridgeError::WrongAdapter)?;
        let dst = target.endpoint(consumer).ok_or(BridgeError::WrongAdapter)?;
        // Take the paths from the PCI inventory, never a caller's cached topology.
        let registry = self.registry.clone();
        let peer = peer.and_then(|range| Some(PeerAperture {
            producer: registry.get(producer)?.peer_info()?,
            consumer: registry.get(consumer)?.peer_info()?,
            ..range
        }));
        // A peer probe may wait for DMA. Never pin the display manager across that work.
        let mut mapped = Err(BridgeError::WrongAdapter);
        let mut peer = peer;
        source.visit(producer, &mut |from| target.visit(consumer, &mut |to| {
            mapped = OsGpuBridge::new(pal, from, to, request, peer.take(), quarantine);
        }));
        let bridge = mapped?;
        if bridge.layout().consumer_mode == crate::bridge::ConsumerAccess::CopyToLocalVram
            && targets.len() < 2 {
            bridge.detach(quarantine);
            return Err(BridgeError::InvalidSurface);
        }
        let Ok(mut manager) = self.displays.try_lock() else {
            bridge.detach(quarantine);
            return Err(BridgeError::Map);
        };
        let output_peer = PeerOutput::new(bridge, Box::new(src), Box::new(dst), targets);
        manager.attach_peer(output, output_peer).map_err(|peer| {
            manager.retire_peer(peer);
            BridgeError::InvalidSurface
        })
    }

    pub fn drain_retired(&mut self, now: u64) {
        if let Ok(mut manager) = self.displays.try_lock() {
            manager.drain_retired_with_engines(now, &mut self.slots);
        }
    }

    fn release_displays(&mut self, now: u64) -> bool {
        self.displays.try_lock().is_ok_and(|mut manager| manager.release_all_with_engines(now, &mut self.slots))
    }

    fn service(&mut self, world: &World) {
        let now = self.clock.map_or_else(|| world.now(), |clock| clock());
        if let Ok(mut manager) = self.displays.try_lock() {
            manager.service_with_engines(now, &mut self.slots);
        }
        self.sync_outputs(false);
    }

    pub fn power(&self, gpu: GpuId) -> Option<&Arc<GpuRuntimePm>> {
        self.slots.get(usize::from(gpu.0))?.pm.as_ref()
    }

    pub fn set_on_battery(&mut self, on_battery: bool) {
        self.on_battery = on_battery;
        for pm in self.slots.iter().filter_map(|s| s.pm.as_ref()) {
            pm.set_on_battery(on_battery);
        }
    }

    pub fn session_gpu(&self, session: u32) -> Option<GpuId> {
        self.routes.get(&session).map(|r| r.gpu).or_else(|| (session == HOST).then_some(self.primary))
    }

    fn device(&self, session: u32) -> Option<&dyn Resident> {
        self.slots[usize::from(self.session_gpu(session)?.0)].active.as_deref()
    }

    fn device_mut(&mut self, session: u32) -> Option<&mut (dyn Resident + 'static)> {
        let gpu = self.session_gpu(session)?;
        self.slots[usize::from(gpu.0)].active.as_deref_mut()
    }
}

impl Backend for OsCompositeBackend {
    fn info(&self) -> HalInfo {
        self.slots[usize::from(self.primary.0)].active.as_ref().expect("resident primary").info()
    }

    fn embedded_surfaces(&self) -> makepad_hal::session::SurfaceSpec {
        self.device(HOST).expect("resident primary").embedded_surfaces()
    }

    fn session_opened(&mut self, world: &mut World, sid: u32) {
        if self.routes.contains_key(&sid) { return }
        self.sync_outputs(true);
        let key = world.session(sid).map(|s| s.app_key.to_string());
        let app = world.domain(sid).map(|d| d.app.as_str()).or(key.as_deref());
        let role = if sid == HOST { WorkloadRole::Compositor }
            else { app.and_then(|name| self.roles.get(name)).copied().unwrap_or(WorkloadRole::DesktopApp) };
        let mut gpu = if sid == HOST { self.primary } else { self.resolve(role, app).unwrap_or(self.primary) };
        let mut session = self.power(gpu).map(|pm| pm.acquire(Demand::Session));
        let mut waking = None;
        if session.as_ref().is_some_and(|r| !r.ready()) || !self.slots[usize::from(gpu.0)].take_ready() {
            waking = session.take();
            gpu = self.primary;
        }
        let class = match role {
            WorkloadRole::Compositor => GpuClass::CompositorRt,
            WorkloadRole::AiHubCompute => GpuClass::InteractiveAi,
            WorkloadRole::GuestVm => GpuClass::GuestVm,
            _ => GpuClass::InteractiveUi,
        };
        self.routes.insert(sid, Route { gpu, class, _session: session, waking });
        let slot = &mut self.slots[usize::from(gpu.0)];
        slot.users += 1;
        slot.active.as_mut().expect("routed GPU").session_opened(world, sid);
    }

    fn session_info(&self, world: &World, sid: u32) -> Option<HalInfo> {
        let device = self.device(sid)?;
        Some(device.session_info(world, sid).unwrap_or_else(|| device.info()))
    }

    fn session_closed(&mut self, world: &mut World, sid: u32) {
        let Some(route) = self.routes.remove(&sid) else { return };
        let slot = &mut self.slots[usize::from(route.gpu.0)];
        if let Some(device) = &mut slot.active { device.session_closed(world, sid) }
        slot.users -= 1;
        slot.park_idle();
    }

    fn submit(&mut self, world: &mut World, sid: u32, view: &CmdView) {
        let Some(id) = self.session_gpu(sid) else { return };
        self.service(world);
        let class = self.routes.get(&sid).map_or(GpuClass::CompositorRt, |r| r.class);
        let now = self.clock.map_or_else(|| world.now(), |clock| clock());
        if class == GpuClass::CompositorRt && !view.frames.is_empty() {
            self.registry.notify_compositor_motion(now, 0);
        }
        let qos = &self.registry.adapters[usize::from(id.0)].qos;
        if let Some(device) = &mut self.slots[usize::from(id.0)].active {
            crate::gpu_qos::submit(qos, class, now, || device.submit(world, sid, view));
        }
    }

    fn work_ahead(&mut self, world: &World, sid: u32, view: &CmdView) -> Option<Box<dyn FnOnce() + Send>> {
        self.device_mut(sid)?.work_ahead(world, sid, view)
    }

    fn step(&mut self, world: &mut World, sid: u32) {
        self.service(world);
        if let Some(route) = self.routes.get_mut(&sid) {
            if route.waking.as_ref().is_some_and(PowerRef::ready) { route.waking = None }
        }
        if let Some(device) = self.device_mut(sid) { device.step(world, sid) }
    }

    fn next_due(&self, world: &World, sid: u32) -> Option<u64> {
        let due = self.device(sid)?.next_due(world, sid);
        if sid != HOST { return due }
        let Ok(manager) = self.displays.try_lock() else { return due };
        let now = world.now();
        let clock = self.clock.map_or(now, |clock| clock());
        let next = now.saturating_add(manager.next_wake(clock).saturating_sub(clock));
        Some(due.map_or(next, |t| t.min(next)))
    }

    fn window_pixels(&mut self, world: &mut World, sid: u32, window: Option<Id>) -> Option<Pixels> {
        self.service(world);
        self.device_mut(sid)?.window_pixels(world, sid, window)
    }

    fn frame_completion(&mut self, sid: u32, notify: Arc<dyn Fn() + Send + Sync>)
        -> Result<makepad_hal::completion::Completion, String>
    {
        self.device_mut(sid).ok_or("closed GPU session")?.frame_completion(sid, notify)
    }

    fn host_gpu(&mut self) -> Option<&mut dyn makepad_hal::exec::Gpu> {
        self.device_mut(HOST)?.host_gpu()
    }

    fn before_exit(&mut self) {
        // Hal::before_exit has already removed this backend from the pump and
        // released its state lock. No thread may be touching PCI after exit.
        for slot in &self.slots {
            if let Some(pm) = &slot.pm { pm.before_exit() }
        }
        let started = Instant::now();
        loop {
            let now = self.clock.map_or(0, |clock| clock());
            if self.release_displays(now) { break }
            if started.elapsed() >= Duration::from_nanos(crate::bridge::FLIP_STALL_NS) {
                eprintln!("[gpu] scanout release unconfirmed at shutdown");
                break;
            }
            std::thread::park_timeout(Duration::from_millis(1));
        }
        for slot in &mut self.slots {
            slot.take_ready();
            if let Some(device) = &mut slot.active { device.before_exit() }
        }
    }

    fn simulate_device_loss(&mut self) {
        if let Some(device) = self.device_mut(HOST) { device.simulate_device_loss() }
    }
}

impl Drop for OsCompositeBackend {
    fn drop(&mut self) {
        // A private HAL can be dropped without the normal before_exit sequence.
        // Never hand the allocator pages a display engine may still be reading.
        let now = self.clock.map_or(0, |clock| clock());
        if !self.release_displays(now) {
            eprintln!("[gpu] retaining adapters with unconfirmed scanout release");
            std::mem::forget(std::mem::take(&mut self.slots));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_hal::{backend_id, dialect};
    use makepad_os_core::abi::PciDeviceDesc;
    use makepad_os_core::pci::{PCI_VENDOR_AMD, PCI_VENDOR_INTEL, PCI_VENDOR_NVIDIA};

    struct Fake {
        backend: u32,
        dialect: u32,
        sid: Option<u32>,
    }

    impl Resident for Fake {
        fn visit(&mut self, gpu: GpuId, f: &mut dyn FnMut(&mut dyn BridgeGpu)) {
            f(&mut crate::gpu_bridge::tests::MockGpu { id: gpu.0, ..Default::default() });
        }
    }
    impl Backend for Fake {
        fn info(&self) -> HalInfo {
            HalInfo { backend: self.backend, dialect: self.dialect, ..Default::default() }
        }
        fn session_opened(&mut self, _: &mut World, sid: u32) { self.sid = Some(sid) }
        fn session_closed(&mut self, _: &mut World, sid: u32) { assert_eq!(self.sid.take(), Some(sid)) }
        fn submit(&mut self, _: &mut World, _: u32, _: &CmdView) {}
        fn step(&mut self, _: &mut World, sid: u32) { assert_eq!(self.sid, Some(sid)) }
        fn next_due(&self, _: &World, _: u32) -> Option<u64> { self.sid.map(u64::from) }
    }

    #[test]
    fn display_contention_keeps_the_nv_session_and_bridge_resident() {
        let mut registry = GpuRegistry::default();
        let desc = PciDeviceDesc { vendor_id: PCI_VENDOR_NVIDIA, ..Default::default() };
        registry.add(0, desc, 0, 0, vec![], false, false);
        let gpu = GpuId(0);
        let resident = Fake { backend: backend_id::NVCHANNEL, dialect: dialect::SASS, sid: None };
        let displays = registry.displays.clone();
        let mut backend = OsCompositeBackend::from_devices(Arc::new(registry),
            vec![(gpu, Box::new(resident))], displays.clone()).unwrap();
        let mut world = World::new();
        backend.session_opened(&mut world, HOST);
        let mut endpoint = backend.slots[0].endpoint(gpu).unwrap();
        let mut visits = 0;
        std::thread::scope(|scope| {
            let _guard = displays.lock().unwrap();
            scope.spawn(|| {
                let view = CmdView { session: HOST, cmds: &[], arena: &[], uniforms: &[],
                    frames: &[Default::default()], passes: &[], draws: &[], layers: &[] };
                backend.submit(&mut world, HOST, &view);
                let qos = &backend.registry.adapters[0].qos;
                assert!(!qos.is_active(GpuClass::CompositorRt));
                assert!(qos.motion_active(world.now()));
                backend.step(&mut world, HOST);
                endpoint.visit_with(&mut backend.slots, &mut |engine| {
                    assert_eq!(engine.id(), gpu);
                    visits += 1;
                });
                assert_eq!(backend.info().dialect, dialect::SASS);
                assert!(backend.slots[0].parked.try_lock().unwrap().is_none());
            }).join().unwrap();
        });
        assert_eq!(visits, 1);
        backend.step(&mut world, HOST);
        backend.session_closed(&mut world, HOST);
    }

    #[test]
    fn sessions_keep_the_selected_device_and_native_dialect_until_close() {
        let mut registry = GpuRegistry::default();
        for (index, vendor_id) in [(1, PCI_VENDOR_INTEL), (2, PCI_VENDOR_AMD), (3, PCI_VENDOR_NVIDIA)] {
            let desc = PciDeviceDesc { vendor_id, ..Default::default() };
            registry.add(index, desc, 0, 0, vec![], true, false);
        }
        let drivers = registry.adapters.iter().map(|a| {
            let fake = Fake { backend: a.driver.backend(), dialect: a.identity.dialect, sid: None };
            (a.identity.id, Box::new(fake) as Box<dyn Resident>)
        }).collect();
        let mut backend = OsCompositeBackend::from_devices(Arc::new(registry), drivers, Displays::default()).unwrap();
        let mut world = World::new();
        let a = world.open_session(1, 0, false, 1.0);
        let b = world.open_session(2, 0, false, 1.0);
        let c = world.open_session(3, 0, false, 1.0);
        for (key, index) in [("1", 0), ("2", 1), ("3", 2)] {
            let pin = backend.identities[index].persistent_key.clone();
            backend.policy.per_app_gpu.insert(key.into(), GpuPreference::Pinned(pin));
        }
        backend.session_opened(&mut world, a);
        backend.session_opened(&mut world, b);
        backend.session_opened(&mut world, c);
        backend.policy.per_app_gpu.clear();
        for (sid, id, dialect) in [(a, backend_id::INTEL, dialect::INTEL_XE), (b, backend_id::AMD, dialect::AMDGPU),
            (c, backend_id::NVCHANNEL, dialect::SASS)] {
            let info = backend.session_info(&world, sid).unwrap();
            assert_eq!((info.backend, info.dialect), (id, dialect));
            backend.step(&mut world, sid);
            assert_eq!(backend.next_due(&world, sid), Some(u64::from(sid)));
            backend.session_closed(&mut world, sid);
            assert!(backend.session_info(&world, sid).is_none());
        }
    }
}
