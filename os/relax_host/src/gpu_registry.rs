//! PCI inventory for one boot. Enumeration does not map BARs or start engines.
#![forbid(unsafe_code)]

use crate::bridge::{P2pBridgeNode, P2pEndpointInfo};
use crate::gpu_bridge::{BridgeEndpoint, BridgeGpu};
use crate::display_mgr::DisplayManager;
use crate::perf_telemetry::{FrameLatencyRing, FrameLatencySample};
use crate::qos::{GpuClass, GpuQosArbiter};
use crate::topology::*;
use makepad_hal::{backend_id, dialect};
use makepad_os_amd_isa::isa::AmdArch;
use makepad_os_core::abi::{pci::{PCI_BAR_IO, PCI_BAR_UNASSIGNED}, KernelPalTable, PciDeviceDesc};
use makepad_os_core::pci::{self, ConfigAccess, PCI_CLASS_DISPLAY, PCI_VENDOR_AMD, PCI_VENDOR_INTEL, PCI_VENDOR_NVIDIA};
use makepad_os_intel_isa::isa::IntelArch;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicU32, Ordering::{Acquire, AcqRel, Relaxed}};
use std::thread::{self, Thread};

/// Boot, display, media and VM workers must all arbitrate on this inventory.
pub static GPU_REGISTRY: OnceLock<Arc<GpuRegistry>> = OnceLock::new();

// Host users and the driver's hardware lifetime share the same CAS as
// exclusive admission. In particular zero users never implies zero drivers.
const QUARANTINE: u32 = 1 << 31;
const EXCLUSIVE: u32 = 1 << 30;
const DRIVER: u32 = 1 << 29;
const UNPROVEN: u32 = 1 << 28;
const PARKED: u32 = 1 << 27;
const USERS: u32 = PARKED - 1;

struct Ownership {
    word: AtomicU32,
    wake: Mutex<Option<Thread>>,
}

impl Ownership {
    fn new() -> Self {
        Self { word: AtomicU32::new(UNPROVEN), wake: Mutex::new(None) }
    }

    fn release_vm(&self, safe: bool) {
        let old = if safe { self.word.fetch_and(!EXCLUSIVE, AcqRel) }
            else { self.word.swap(QUARANTINE, AcqRel) };
        if old & PARKED == 0 { return }
        // A worker still installing its thread will recheck ownership
        // before sleeping. Otherwise wake it after the release.
        let worker = self.wake.try_lock().ok().and_then(|w| w.clone());
        if let Some(worker) = worker { worker.unpark() }
    }
}

/// One host client, for the entire lifetime of its engine, pins or transfer.
/// Runtime power and channel readiness are still required before hardware access.
#[must_use]
pub struct HostGpu(Arc<Ownership>);

impl Drop for HostGpu {
    fn drop(&mut self) { self.0.word.fetch_sub(1, AcqRel); }
}

/// The only physical driver allowed to program this function. Between
/// initialization and a confirmed stop, its BARs and IRQs may remain live.
#[must_use]
pub struct HostDriver {
    owner: Arc<Ownership>,
    index: u32,
    phase: DriverPhase,
}

#[derive(PartialEq, Eq)]
enum DriverPhase { Claimed, Active, Parked }

impl HostDriver {
    pub fn quarantine(&self) { self.owner.word.fetch_or(QUARANTINE, AcqRel); }

    /// Direct transport probes may leave BAR mappings and IRQ handles
    /// cached in PAL. A clean host close still requires a proven stop
    /// before the function may cross into a VM.
    pub fn begin_mapping(&self) {
        self.owner.word.fetch_or(UNPROVEN, AcqRel);
    }

    pub(crate) fn activate(&mut self, index: u32) -> Result<(), String> {
        if self.index != index || self.phase == DriverPhase::Parked {
            return Err("PCI driver has no active claim on this adapter".into());
        }
        self.phase = DriverPhase::Active;
        Ok(())
    }

    /// Only after release of every display, peer, IRQ and DMA owner.
    pub(crate) fn stopped(&mut self) -> Result<(), String> {
        if self.phase != DriverPhase::Active { return Err("PCI driver has not been activated".into()); }
        self.owner.word.try_update(AcqRel, Acquire, |word| {
            (word & (DRIVER | EXCLUSIVE | QUARANTINE) == DRIVER).then_some((word & !(DRIVER | UNPROVEN)) | PARKED)
        }).map_err(|_| "PCI GPU could not park")?;
        self.phase = DriverPhase::Parked;
        Ok(())
    }

    pub(crate) fn poll_wake(&mut self) -> Result<bool, String> {
        if self.phase != DriverPhase::Parked { return Err("PCI driver is not parked".into()); }
        *self.owner.wake.lock().map_err(|_| "PCI GPU wake interrupted")? = Some(thread::current());
        // Even when waiting, complete an RMW after publishing the worker
        // so we cannot miss a concurrent VM release.
        let old = self.owner.word.try_update(AcqRel, Acquire, |word| {
            if word & EXCLUSIVE != 0 { return Some(word) }
            (word & (DRIVER | QUARANTINE | PARKED) == PARKED).then_some((word & !PARKED) | DRIVER)
        }).map_err(|_| "PCI GPU could not resume after assignment")?;
        if old & EXCLUSIVE != 0 { return Ok(false) }
        self.phase = DriverPhase::Claimed;
        Ok(true)
    }
}

impl Drop for HostDriver {
    fn drop(&mut self) {
        if self.phase == DriverPhase::Active { self.quarantine(); }
        let claim = if self.phase == DriverPhase::Parked { PARKED } else { DRIVER };
        self.owner.word.fetch_and(!claim, AcqRel);
    }
}

/// A read-only readiness probe can be cancelled by dropping this guard.
/// Call begin immediately before the first mutating PAL operation.
#[must_use]
pub struct VmGpuReservation {
    owner: Option<Arc<Ownership>>,
    index: u32,
}

impl VmGpuReservation {
    pub fn index(&self) -> u32 { self.index }

    pub fn begin(mut self) -> ExclusiveVm {
        ExclusiveVm { owner: self.owner.take().expect("reserved PCI GPU"), index: self.index, safe: false }
    }
}

impl Drop for VmGpuReservation {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() { owner.release_vm(true); }
    }
}

/// Exclusive through interrupt and BAR revocation, DMA detach and reset.
/// Losing the worker, the PAL response or either proof quarantines the GPU.
#[must_use]
pub struct ExclusiveVm {
    owner: Arc<Ownership>,
    index: u32,
    safe: bool,
}

impl ExclusiveVm {
    pub fn index(&self) -> u32 { self.index }

    /// Both facts must be confirmed by the kernel. A rejected assignment
    /// with a verified clean rollback also satisfies this contract.
    pub fn finish(mut self, reset: bool, dma_detached: bool) -> bool {
        self.safe = reset && dma_detached;
        self.safe
    }
}

impl Drop for ExclusiveVm {
    fn drop(&mut self) { self.owner.release_vm(self.safe); }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    Amd(AmdArch),
    Intel(IntelArch),
    Nvidia,
    Unsupported,
}

impl Driver {
    pub fn backend(self) -> u32 {
        match self {
            Self::Amd(_) => backend_id::AMD,
            Self::Intel(_) => backend_id::INTEL,
            Self::Nvidia => backend_id::NVCHANNEL,
            Self::Unsupported => backend_id::NONE,
        }
    }

    fn dialect(self) -> (u32, u16) {
        match self {
            Self::Amd(arch) => (dialect::AMDGPU, arch.arch_code()),
            Self::Intel(arch) => (dialect::INTEL_XE, arch.arch_code()),
            Self::Nvidia => (dialect::SASS, 0),
            Self::Unsupported => (dialect::NONE, 0),
        }
    }
}

/// The boot owner lends its live device. No second GSP instance or BAR mapping.
#[derive(Clone, Copy)]
pub struct NvEndpoint {
    gpu: GpuId,
    visit: fn(GpuId, &mut dyn FnMut(&mut dyn BridgeGpu)),
}

impl BridgeEndpoint for NvEndpoint {
    fn try_visit(&mut self, f: &mut dyn FnMut(&mut dyn BridgeGpu)) { (self.visit)(self.gpu, f) }
}

pub struct GpuAdapter {
    /// Immutable PCI inventory. Use live_identity for engine capabilities.
    pub identity: GpuIdentity,
    pub index: u32,
    pub desc: PciDeviceDesc,
    pub driver: Driver,
    pub qos: GpuQosArbiter,
    bridges: Vec<P2pBridgeNode>,
    path_known: bool,
    pub supports_pm: bool,
    sole_function: bool,
    ownership: Arc<Ownership>,
    probed: OnceLock<(GpuIdentity, Option<NvEndpoint>)>,
}

impl GpuAdapter {
    pub(crate) fn record_config(&mut self, header: u8, command: u16) {
        if !self.path_known || header != 0 { return }
        self.sole_function = true;
        // A 3D-only function with bus mastering off has no firmware
        // scanout. A VGA controller needs a confirmed head and engine stop.
        if self.desc.subclass == 2 && command & pci::PCI_CMD_BUS_MASTER == 0 {
            let _ = self.ownership.word.compare_exchange(UNPROVEN, 0, AcqRel, Acquire);
        }
    }

    pub fn host_available(&self) -> bool {
        self.ownership.word.load(Acquire) & (EXCLUSIVE | QUARANTINE) == 0
    }

    pub fn try_host(&self) -> Result<HostGpu, &'static str> {
        self.ownership.word.try_update(AcqRel, Acquire, |word| {
            (word & (EXCLUSIVE | QUARANTINE) == 0 && word & USERS != USERS).then(|| word + 1)
        }).map_err(|_| "PCI GPU is unavailable to the host")?;
        Ok(HostGpu(self.ownership.clone()))
    }

    pub(crate) fn try_driver(&self) -> Result<HostDriver, &'static str> {
        self.ownership.word.try_update(AcqRel, Acquire, |word| {
            (word & (EXCLUSIVE | QUARANTINE | DRIVER | PARKED) == 0).then_some(word | DRIVER)
        }).map_err(|_| "PCI GPU unavailable or already driven")?;
        Ok(HostDriver { owner: self.ownership.clone(), index: self.index, phase: DriverPhase::Claimed })
    }

    fn can_assign(&self) -> bool {
        let id = self.live_identity();
        let discrete = match self.driver {
            Driver::Amd(_) => makepad_os_amd::pci::lookup_profile(self.desc.device_id).is_some_and(|p| !p.is_apu),
            Driver::Intel(_) => makepad_os_intel::pci::lookup_profile(self.desc.device_id).is_some_and(|p| !p.is_integrated),
            Driver::Nvidia => true,
            Driver::Unsupported => false,
        };
        self.path_known && self.sole_function && discrete
            && self.desc.class == PCI_CLASS_DISPLAY && self.desc.addr.func == 0
            && id.kind == GpuKind::Discrete && !id.owns_gop_fb && !id.owns_builtin_panel
            && self.nv_endpoint().is_none()
    }

    /// Boot-time probe results. Hotplug and runtime power transitions belong
    /// to the current display topology and placement policy.
    pub fn live_identity(&self) -> &GpuIdentity {
        self.probed.get().map_or(&self.identity, |(id, _)| id)
    }

    pub fn nv_endpoint(&self) -> Option<NvEndpoint> {
        self.probed.get().and_then(|(_, endpoint)| *endpoint)
    }

    pub(crate) fn record_probe(&self, id: &GpuIdentity) {
        if matches!(self.driver, Driver::Amd(_) | Driver::Intel(_)) {
            self.probed.get_or_init(|| (id.clone(), None));
        }
    }

    /// The PCI pass knows neither usable VRAM nor the classes the firmware granted.
    /// Publish them together once the booted device can also service copy requests.
    pub fn bind_nvidia<T: makepad_os_nv::NvTransport>(&self, device: &makepad_os_nv::NvDevice<'_, T>,
        visit: fn(GpuId, &mut dyn FnMut(&mut dyn BridgeGpu))) -> Result<(), String>
    {
        use makepad_os_core::display_layout::ConnectorKind;
        let _host = self.try_host()?;
        let info = device.info();
        if self.driver != Driver::Nvidia || info.pci.addr != self.desc.addr
            || info.pci.device_id != self.desc.device_id {
            return Err("NVIDIA probe does not match PCI inventory".into());
        }
        let mut id = self.identity.clone();
        id.name = format!("NVIDIA {:?}", info.arch);
        id.vram_bytes = info.vram_bytes;
        id.compute_score = info.sm_count;
        id.supports_fp16_ai = info.compute_class != 0 && info.cc_major >= 8;
        id.supports_fp8_ai = id.supports_fp16_ai && (info.cc_major, info.cc_minor) >= (8, 9);
        id.codecs.h264_enc = device.can_submit_nvenc();
        id.codecs.zero_copy_surface_enc = id.codecs.h264_enc;
        let heads = &device.display_layout().heads;
        id.display_heads = heads.iter().flatten().count() as u8;
        id.connected_outputs = heads.iter().flatten().filter(|h| h.connected).count() as u8;
        id.owns_builtin_panel = heads.iter().flatten().any(|h| h.connected
            && matches!(h.connector, ConnectorKind::Edp | ConnectorKind::MipiDsi));
        if device.output_size().is_some() && heads[0].is_none() {
            id.display_heads += 1;
            id.connected_outputs += 1;
        }
        id.power_state = GpuPowerState::D0Active;
        let endpoint = NvEndpoint { gpu: id.id, visit };
        self.probed.set((id, Some(endpoint))).map_err(|_| "NVIDIA adapter already bound".into())
    }

    pub fn peer_info(&self) -> Option<P2pEndpointInfo<'_>> {
        self.path_known.then_some(P2pEndpointInfo {
            kind: self.identity.kind,
            segment: self.desc.addr.segment,
            rebar_bytes: self.identity.rebar_bytes,
            bridges: &self.bridges,
        })
    }
}

struct Config<'a> {
    pal: &'a KernelPalTable,
    index: u32,
    failed: Cell<bool>,
}

impl ConfigAccess for Config<'_> {
    fn read32(&self, offset: u16) -> u32 {
        let mut word = 0;
        if (self.pal.pci_config_read32)(self.index, offset, &mut word) != 0 || word == u32::MAX {
            self.failed.set(true);
            return u32::MAX;
        }
        word
    }

    fn write32(&self, offset: u16, value: u32) {
        if (self.pal.pci_config_write32)(self.index, offset, value) != 0 { self.failed.set(true) }
    }
}

fn upstream(pal: &KernelPalTable, mut index: u32) -> (Vec<P2pBridgeNode>, bool) {
    let mut path = Vec::<P2pBridgeNode>::new();
    if pal.version < 18 { return (path, false) }
    let count = (pal.pci_device_count)();
    loop {
        let mut parent = u32::MAX;
        if (pal.pci_parent_index)(index, &mut parent) != 0 { return (path, false) }
        if parent == u32::MAX {
            if let Some(root) = path.last_mut() { root.is_root_port = true }
            return (path, true);
        }
        if parent >= count || index == parent || path.iter().any(|b| b.index == parent) {
            return (path, false);
        }
        let cfg = Config { pal, index: parent, failed: Cell::new(false) };
        let acs = pci::read_acs(&cfg);
        path.push(P2pBridgeNode {
            index: parent,
            is_root_port: false,
            acs_p2p_req_redirect: acs.is_some_and(|a| a.p2p_request_redirect()),
            acs_p2p_cpl_redirect: acs.is_some_and(|a| a.p2p_completion_redirect()),
        });
        if cfg.failed.get() { return (path, false) }
        index = parent;
    }
}

#[derive(Default)]
pub struct GpuRegistry {
    pub adapters: Vec<GpuAdapter>,
    /// Both the boot channel and the composite use this head inventory.
    pub displays: Arc<Mutex<DisplayManager>>,
    /// AI yields already attributed to a recorded frame.
    recorded_yields: AtomicU32,
}

impl GpuRegistry {
    pub fn discover(pal: &'static KernelPalTable) -> Self {
        let mut registry = Self::default();
        if pal.version < 4 { return registry }
        let fb = if pal.fb.present != 0 { pal.fb.phys_base } else { 0 };
        let budget = (pal.free_frames)().saturating_mul(pal.page_size);
        let mut complete = true;
        let mut functions = BTreeMap::new();
        let count = (pal.pci_device_count)();
        for index in 0..count {
            let mut desc = PciDeviceDesc::default();
            if (pal.pci_device_info)(index, &mut desc) != 0 {
                complete = false;
                continue;
            }
            let a = desc.addr;
            *functions.entry((a.segment, a.bus, a.dev)).or_insert(0u32) += 1;
            if desc.class != PCI_CLASS_DISPLAY { continue }
            let (path, known) = upstream(pal, index);
            let cfg = Config { pal, index, failed: Cell::new(false) };
            let pm = pal.version >= 18 && pci::find_cap(&cfg, pci::PCI_CAP_ID_PM) != 0 && !cfg.failed.get();
            registry.add(index, desc, fb, budget, path, known, pm);
            let Some(adapter) = registry.adapters.last_mut().filter(|a| a.index == index) else { continue };
            if known {
                let header = cfg.read8(pci::PCI_HEADER_TYPE);
                let command = cfg.read16(pci::PCI_COMMAND);
                if !cfg.failed.get() { adapter.record_config(header, command); }
            }
        }
        registry.check_functions(complete && count == (pal.pci_device_count)(), &functions);
        registry
    }

    fn check_functions(&mut self, complete: bool, functions: &BTreeMap<(u16, u8, u8), u32>) {
        for adapter in &mut self.adapters {
            let a = adapter.desc.addr;
            adapter.sole_function &= complete && functions.get(&(a.segment, a.bus, a.dev)) == Some(&1);
        }
    }

    pub(crate) fn add(&mut self, index: u32, desc: PciDeviceDesc, fb: u64, budget: u64,
        bridges: Vec<P2pBridgeNode>, path_known: bool, supports_pm: bool)
    {
        let Ok(id) = u16::try_from(self.adapters.len()) else {
            eprintln!("[gpu] PCI {index} exceeds GPU id space");
            return;
        };
        let (vendor, driver, integrated, name, aperture) = match desc.vendor_id {
            PCI_VENDOR_AMD => {
                let p = makepad_os_amd::pci::lookup_profile(desc.device_id)
                    .unwrap_or_else(|| makepad_os_amd::pci::fallback_profile(desc.device_id));
                (GpuVendor::Amd, Driver::Amd(crate::hal_amd::arch_for_family(p.family)),
                    p.is_apu, p.name, 0)
            }
            PCI_VENDOR_INTEL => {
                let p = makepad_os_intel::pci::lookup_profile(desc.device_id)
                    .unwrap_or_else(|| makepad_os_intel::pci::fallback_profile(desc.device_id));
                (GpuVendor::Intel, Driver::Intel(crate::hal_intel::arch_for_gen(p.gen)),
                    p.is_integrated, p.name, 2)
            }
            PCI_VENDOR_NVIDIA => (GpuVendor::Nvidia, Driver::Nvidia, false, "NVIDIA", 1),
            other => (GpuVendor::Other(other), Driver::Unsupported, false, "PCI display", 0),
        };
        let addr = PciAddr { segment: desc.addr.segment, bus: desc.addr.bus,
            device: desc.addr.dev, function: desc.addr.func };
        let bar = desc.bars[aperture];
        let rebar = if desc.rebar_cap != 0 && bar.phys != 0 && bar.size > 256 << 20
            && bar.flags & (PCI_BAR_UNASSIGNED | PCI_BAR_IO) == 0 { bar.size } else { 0 };
        let owns_gop_fb = fb != 0 && desc.bars.iter().any(|b| b.phys != 0
            && b.flags & (PCI_BAR_UNASSIGNED | PCI_BAR_IO) == 0 && fb.wrapping_sub(b.phys) < b.size);
        let (base, code) = driver.dialect();
        // Keep the standard dialect for the first ISA of each vendor. A different ISA
        // needs its own compiler slot, even though its binary container is the same.
        let dialect = self.adapters.iter().find(|a| a.driver == driver)
            .map(|a| a.identity.dialect).unwrap_or_else(|| {
                if self.adapters.iter().any(|a| a.identity.dialect == base) {
                    base | (u32::from(code) << 16)
                } else { base }
            });
        let identity = GpuIdentity {
            id: GpuId(id), pci_addr: Some(addr), pci_index: Some(index),
            persistent_key: pci_persistent_key(addr, desc.vendor_id, desc.device_id),
            parent_bridge_index: bridges.first().map(|b| b.index),
            vendor, vendor_id: desc.vendor_id, device_id: desc.device_id,
            kind: if integrated { GpuKind::Integrated } else { GpuKind::Discrete },
            dialect, name: name.into(), vram_bytes: 0, shared_mem_budget_bytes: budget,
            rebar_bytes: rebar,
            acs_p2p_capable: path_known && bridges.iter().all(|b|
                !b.acs_p2p_req_redirect && !b.acs_p2p_cpl_redirect),
            display_heads: u8::from(owns_gop_fb), owns_builtin_panel: false, owns_gop_fb, connected_outputs: u8::from(owns_gop_fb),
            codecs: CodecCaps::default(), compute_score: 0, supports_fp16_ai: false,
            supports_fp8_ai: false, power_state: if driver == Driver::Unsupported {
                GpuPowerState::Faulted
            } else { GpuPowerState::D0Idle },
        };
        self.adapters.push(GpuAdapter { identity, index, desc, driver, bridges, path_known,
            sole_function: false, ownership: Arc::new(Ownership::new()),
            supports_pm, qos: GpuQosArbiter::default(), probed: OnceLock::new() });
    }

    /// Physical PCI indices are sparse and distinct from dense HAL GPU IDs.
    pub fn pci(&self, index: u32) -> Option<&GpuAdapter> {
        self.adapters.iter().find(|a| a.index == index)
    }

    pub fn host_available(&self, index: u32) -> bool {
        self.pci(index).is_some_and(GpuAdapter::host_available)
    }

    pub fn try_host(&self, index: u32) -> Result<HostGpu, &'static str> {
        self.pci(index).ok_or("PCI GPU not in inventory")?.try_host()
    }

    pub fn driver_for(pal: &'static KernelPalTable, index: u32, desc: &PciDeviceDesc)
        -> Result<HostDriver, String>
    {
        let registry = GPU_REGISTRY.get_or_init(|| Arc::new(Self::discover(pal)));
        let adapter = registry.pci(index).filter(|a| a.desc == *desc).ok_or("PCI GPU inventory changed")?;
        Ok(adapter.try_driver()?)
    }

    fn offscreen(&self, adapter: &GpuAdapter) -> bool {
        use GpuClass::*;
        GPU_REGISTRY.get().is_none_or(|boot| std::ptr::eq(self, &**boot))
            && adapter.can_assign()
            && ![CompositorRt, InteractiveUi, RealtimeAi, InteractiveAi, BackgroundAi, GuestVm]
                .into_iter().any(|class| adapter.qos.is_active(class))
            && self.displays.try_lock().is_ok_and(|d| !d.connected(adapter.identity.id))
    }

    /// Keep a spare 3D-only function cold until the host actually needs
    /// it. The parked factory owns no registers, mappings or DMA state.
    pub(crate) fn defer_driver(&self, adapter: &GpuAdapter) -> Option<HostDriver> {
        if adapter.desc.subclass != 2 || !self.offscreen(adapter) { return None }
        adapter.ownership.word.try_update(AcqRel, Acquire, |word| {
            (word & !EXCLUSIVE == 0).then_some(word | PARKED)
        }).ok()?;
        Some(HostDriver { owner: adapter.ownership.clone(), index: adapter.index, phase: DriverPhase::Parked })
    }

    /// Software eligibility only. The kernel must still verify the current
    /// PCI function, MMIO, interrupt routing, reset and DMA isolation.
    pub fn exclusive_available(&self, index: u32) -> bool {
        self.pci(index).is_some_and(|a| a.ownership.word.load(Acquire) & !PARKED == 0 && self.offscreen(a))
    }

    pub fn try_exclusive_vm(self: &Arc<Self>, index: u32) -> Result<VmGpuReservation, &'static str> {
        let adapter = self.pci(index).ok_or("PCI GPU not in inventory")?;
        adapter.ownership.word.try_update(AcqRel, Acquire, |word| {
            (word & !PARKED == 0).then_some(word | EXCLUSIVE)
        }).map_err(|_| "PCI GPU busy, unproven or quarantined")?;
        let reservation = VmGpuReservation { owner: Some(adapter.ownership.clone()), index };
        // After the CAS no host probe or PM wake can race these checks.
        if !self.offscreen(adapter) { return Err("PCI GPU is not independently assignable and offscreen"); }
        Ok(reservation)
    }

    fn active_qos(&self) -> impl Iterator<Item = &GpuQosArbiter> {
        self.adapters.iter().filter(|a| a.driver != Driver::Unsupported).map(|a| &a.qos)
    }

    pub fn notify_compositor_motion(&self, now_ns: u64, deadline_ns: u64) {
        crate::gpu_qos::notify_compositor_motion(self.active_qos(), now_ns, deadline_ns);
    }

    /// Records a finished compositor frame: adds what AI work did during it, and counts a miss
    /// on every arbiter whose deadline it passed.
    pub fn record_compositor_frame(&self, ring: &FrameLatencyRing, mut sample: FrameLatencySample) {
        let done = if sample.t_flip_ns != 0 { sample.t_flip_ns } else { sample.t_gpu_done_ns };
        let mut yields = 0u32;
        for qos in self.active_qos() {
            if done != 0 { qos.compositor_frame_done(done); }
            yields = yields.wrapping_add(qos.ai_yield_count());
            sample.ai_active |= [GpuClass::RealtimeAi, GpuClass::InteractiveAi, GpuClass::BackgroundAi]
                .into_iter().any(|class| qos.is_active(class));
        }
        sample.ai_yields = yields.wrapping_sub(self.recorded_yields.swap(yields, Relaxed));
        ring.record(&sample);
    }

    pub fn get(&self, gpu: GpuId) -> Option<&GpuAdapter> { self.adapters.get(usize::from(gpu.0)) }

    pub fn primary_nvidia(&self) -> Option<&GpuAdapter> {
        self.adapters.iter().filter(|a| a.driver == Driver::Nvidia)
            .min_by_key(|a| !a.identity.owns_gop_fb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::abi::PciBar;

    const PCI: u32 = 7;

    fn inventory(subclass: u8, header: u8, command: u16, fb: u64) -> GpuRegistry {
        let mut registry = GpuRegistry::default();
        let mut desc = PciDeviceDesc { class: PCI_CLASS_DISPLAY, subclass, vendor_id: PCI_VENDOR_NVIDIA,
            device_id: 0x2b85, ..Default::default() };
        desc.addr.bus = 3;
        desc.bars[1] = PciBar { phys: 1 << 30, size: 1 << 29, ..Default::default() };
        registry.add(PCI, desc, fb, 0, vec![], true, true);
        registry.adapters[0].record_config(header, command);
        registry
    }

    fn headless() -> Arc<GpuRegistry> {
        let mut registry = inventory(2, 0, 0, 0);
        registry.check_functions(true, &BTreeMap::from([((0, 3, 0), 1)]));
        Arc::new(registry)
    }

    #[test]
    fn only_a_proven_single_offscreen_function_can_be_reserved() {
        for mut registry in [
            inventory(2, 0, 0, 1 << 30),
            inventory(0, 0, 0, 0),
            inventory(2, pci::PCI_HEADER_MULTI_FUNCTION, 0, 0),
            inventory(2, 0, pci::PCI_CMD_BUS_MASTER, 0),
        ] {
            registry.check_functions(true, &BTreeMap::from([((0, 3, 0), 1)]));
            let registry = Arc::new(registry);
            assert!(!registry.exclusive_available(PCI));
            assert!(registry.defer_driver(&registry.adapters[0]).is_none());
            assert!(registry.try_exclusive_vm(PCI).is_err());
            assert!(registry.host_available(PCI));
        }
        for (complete, count) in [(false, 1), (true, 2), (true, 0)] {
            let mut registry = inventory(2, 0, 0, 0);
            registry.check_functions(complete, &BTreeMap::from([((0, 3, 0), count)]));
            assert!(Arc::new(registry).try_exclusive_vm(PCI).is_err());
        }
        let registry = headless();
        assert!(registry.try_exclusive_vm(0).is_err(), "dense GPU ID is not a PCI index");
        let locked = registry.displays.lock().unwrap();
        assert!(registry.try_exclusive_vm(PCI).is_err());
        drop(locked);
        use makepad_os_core::display_layout::{ConnectorKind, OutputDescriptor, OutputId, OutputMode};
        let id = OutputId { gpu_id: 0, head: 0, display_id: 1 };
        let mut output = OutputDescriptor::new(id, ConnectorKind::Other, 1);
        output.push_mode(OutputMode::new(1024, 768, 60_000));
        registry.displays.lock().unwrap().configure(|t| assert!(t.connect(output)));
        assert!(registry.try_exclusive_vm(PCI).is_err());
        assert!(registry.defer_driver(&registry.adapters[0]).is_none());
        registry.displays.lock().unwrap().configure(|t| assert!(t.disconnect(id)));
        let qos = &registry.adapters[0].qos;
        qos.begin(GpuClass::RealtimeAi, 0);
        assert!(registry.try_exclusive_vm(PCI).is_err());
        qos.end(GpuClass::RealtimeAi);
        assert!(registry.exclusive_available(PCI));
    }

    #[test]
    fn host_shares_probe_cancellation_and_clean_reassignment() {
        let registry = headless();
        let a = registry.try_host(PCI).unwrap();
        let b = registry.try_host(PCI).unwrap();
        drop(a);
        assert!(registry.host_available(PCI));
        assert!(registry.try_exclusive_vm(PCI).is_err());
        drop(b);
        {
            let probe = registry.try_exclusive_vm(PCI).unwrap();
            assert_eq!(probe.index(), PCI);
            let desc = registry.pci(probe.index()).unwrap().desc;
            assert_eq!((desc.vendor_id, desc.device_id), (PCI_VENDOR_NVIDIA, 0x2b85));
            assert!(!registry.host_available(PCI));
            assert!(registry.try_host(PCI).is_err());
            assert!(registry.adapters[0].try_driver().is_err());
        }
        assert!(registry.host_available(PCI));
        for _ in 0..2 {
            let exclusive = registry.try_exclusive_vm(PCI).unwrap().begin();
            assert_eq!(exclusive.index(), PCI);
            assert!(registry.try_exclusive_vm(PCI).is_err());
            assert!(registry.try_host(PCI).is_err());
            assert!(exclusive.finish(true, true));
            assert!(registry.host_available(PCI));
        }
    }

    #[test]
    fn a_direct_mapping_requires_a_stop_before_assignment_but_allows_host_reopen() {
        let registry = headless();
        let gpu = registry.pci(PCI).unwrap();
        let driver = gpu.try_driver().unwrap();
        drop(driver);
        assert!(registry.exclusive_available(PCI));
        let driver = gpu.try_driver().unwrap();
        driver.begin_mapping();
        drop(driver);
        assert!(registry.host_available(PCI));
        assert!(registry.try_exclusive_vm(PCI).is_err());
        let mut next = gpu.try_driver().unwrap();
        next.activate(PCI).unwrap();
        next.stopped().unwrap();
        assert!(registry.exclusive_available(PCI));
    }

    #[test]
    fn incomplete_reset_dma_detach_or_abandoned_lease_quarantines_only_its_gpu() {
        for proof in [Some((false, true)), Some((true, false)), Some((false, false)), None] {
            let mut registry = inventory(2, 0, 0, 0);
            let mut desc = registry.adapters[0].desc;
            desc.addr.bus = 4;
            desc.bars[1].phys += 1 << 30;
            registry.add(PCI + 1, desc, 0, 0, vec![], true, false);
            registry.adapters[1].record_config(0, 0);
            registry.check_functions(true, &BTreeMap::from([((0, 3, 0), 1), ((0, 4, 0), 1)]));
            let registry = Arc::new(registry);
            let exclusive = registry.try_exclusive_vm(PCI).unwrap().begin();
            match proof {
                Some((reset, detached)) => assert!(!exclusive.finish(reset, detached)),
                None => drop(exclusive),
            }
            assert!(!registry.host_available(PCI));
            assert!(registry.try_host(PCI).is_err());
            assert!(registry.try_exclusive_vm(PCI).is_err());
            assert!(registry.adapters[0].try_driver().is_err());
            assert!(registry.exclusive_available(PCI + 1));
        }
    }

    #[test]
    fn only_a_proven_driver_stop_can_yield_the_function_and_resume_it() {
        let registry = Arc::new(inventory(0, 0, pci::PCI_CMD_BUS_MASTER, 0));
        let gpu = &registry.adapters[0];
        let mut driver = gpu.try_driver().unwrap();
        driver.activate(PCI).unwrap();
        assert!(gpu.try_driver().is_err());
        assert!(registry.try_exclusive_vm(PCI).is_err());
        let sibling = gpu.try_host().unwrap();
        driver.stopped().unwrap();
        assert!(registry.try_exclusive_vm(PCI).is_err());
        drop(sibling);
        assert!(gpu.try_driver().is_err(), "only the parked driver may restore this function");
        let exclusive = registry.try_exclusive_vm(PCI).unwrap().begin();
        assert!(!driver.poll_wake().unwrap());
        assert!(exclusive.finish(true, true));
        assert!(gpu.try_driver().is_err());
        assert!(driver.poll_wake().unwrap());
        driver.activate(PCI).unwrap();
        drop(driver);
        assert!(!gpu.host_available());
        assert!(registry.try_exclusive_vm(PCI).is_err());
    }

    #[test]
    fn a_vm_already_running_at_host_open_wakes_the_waiter_even_on_quarantine() {
        use std::{sync::mpsc::channel, time::Duration};
        for clean in [true, false] {
            let registry = headless();
            let vm = registry.try_exclusive_vm(PCI).unwrap().begin();
            let mut driver = registry.defer_driver(&registry.adapters[0]).unwrap();
            let (send, receive) = channel();
            let worker = thread::spawn(move || {
                assert!(!driver.poll_wake().unwrap());
                send.send(Ok(false)).unwrap();
                loop {
                    thread::park();
                    let result = driver.poll_wake();
                    if result != Ok(false) {
                        send.send(result).unwrap();
                        break;
                    }
                }
            });
            assert_eq!(receive.recv().unwrap(), Ok(false));
            assert_eq!(vm.finish(clean, true), clean);
            let wake = receive.recv_timeout(Duration::from_millis(300));
            worker.thread().unpark();
            worker.join().unwrap();
            let wake = wake.expect("PM worker was never notified");
            if clean { assert_eq!(wake, Ok(true)) }
            else { assert!(wake.is_err()) }
            assert_eq!(registry.host_available(PCI), clean);
        }
    }

    #[test]
    fn competing_host_and_vm_admission_cannot_both_win() {
        let registry = headless();
        let barrier = std::sync::Barrier::new(2);
        thread::scope(|scope| {
            let host = scope.spawn(|| {
                let mut won = Vec::new();
                for _ in 0..32 {
                    barrier.wait();
                    let lease = registry.try_host(PCI);
                    barrier.wait();
                    won.push(lease.is_ok());
                }
                won
            });
            let mut won = Vec::new();
            for _ in 0..32 {
                barrier.wait();
                let lease = registry.try_exclusive_vm(PCI);
                barrier.wait();
                won.push(lease.is_ok());
            }
            for (host, vm) in host.join().unwrap().into_iter().zip(won) {
                assert_ne!(host, vm);
            }
        });
        assert!(registry.exclusive_available(PCI));
    }

    #[test]
    fn distinct_isa_compilers_coexist_and_identical_ones_share_a_slot() {
        let mut registry = GpuRegistry::default();
        for (index, device_id) in [(0, 0x15dd), (1, 0x744c), (2, 0x744c)] {
            let desc = PciDeviceDesc { vendor_id: PCI_VENDOR_AMD, device_id, ..Default::default() };
            registry.add(index, desc, 0, 0, vec![], false, false);
        }
        let slots = &registry.adapters;
        assert_eq!(slots[0].identity.dialect, dialect::AMDGPU);
        assert_ne!(slots[0].identity.dialect, slots[1].identity.dialect);
        assert_eq!(slots[1].identity.dialect, slots[2].identity.dialect);
        assert!(slots[0].peer_info().is_none());
    }

    #[test]
    fn compositor_pacing_reaches_every_driven_adapter_and_its_frames() {
        let mut registry = GpuRegistry::default();
        for (index, vendor_id) in [(0, PCI_VENDOR_AMD), (1, PCI_VENDOR_NVIDIA)] {
            registry.add(index, PciDeviceDesc { vendor_id, ..Default::default() }, 0, 0, vec![], false, false);
        }
        let now = 1_000_000_000;
        registry.notify_compositor_motion(now, now + 1_000_000);
        for adapter in &registry.adapters {
            assert!(!adapter.qos.try_begin(GpuClass::BackgroundAi, now));
        }
        let ring = FrameLatencyRing::new();
        let sample = FrameLatencySample { t_submit_ns: now, t_flip_ns: now + 2_000_000, ..Default::default() };
        registry.record_compositor_frame(&ring, sample);
        registry.record_compositor_frame(&ring, sample);
        assert_eq!(ring.summary().ai_yield_total, 2, "each yield is counted in one frame");
        assert_eq!(registry.adapters[0].qos.compositor_miss_count(), 2);
    }

    #[test]
    fn headless_and_display_controllers_keep_dense_ids_and_one_gop_owner() {
        let mut registry = GpuRegistry::default();
        for index in [2, 5, 9] {
            let mut desc = PciDeviceDesc { class: PCI_CLASS_DISPLAY, subclass: 2,
                vendor_id: PCI_VENDOR_NVIDIA, ..Default::default() };
            desc.addr.bus = index as u8;
            desc.bars[1] = PciBar { phys: u64::from(index) << 30, size: 1 << 29, ..Default::default() };
            registry.add(index, desc, (5 << 30) + 4096, 0, vec![], true, false);
        }
        assert_eq!(registry.get(GpuId(2)).unwrap().index, 9);
        let primary = registry.primary_nvidia().unwrap();
        assert_eq!(primary.identity.id, GpuId(1));
        assert_eq!(primary.identity.dialect, dialect::SASS);
        assert_eq!(registry.adapters.iter().filter(|a| a.identity.owns_gop_fb).count(), 1);
        assert!(!registry.adapters[0].identity.owns_gop_fb);
    }
}
