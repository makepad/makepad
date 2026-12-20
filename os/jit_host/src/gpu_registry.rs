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
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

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
    probed: OnceLock<(GpuIdentity, Option<NvEndpoint>)>,
}

impl GpuAdapter {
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
        for index in 0..(pal.pci_device_count)() {
            let mut desc = PciDeviceDesc::default();
            if (pal.pci_device_info)(index, &mut desc) != 0 || desc.class != PCI_CLASS_DISPLAY { continue }
            let (path, known) = upstream(pal, index);
            let cfg = Config { pal, index, failed: Cell::new(false) };
            let pm = pal.version >= 18 && pci::find_cap(&cfg, pci::PCI_CAP_ID_PM) != 0 && !cfg.failed.get();
            registry.add(index, desc, fb, budget, path, known, pm);
        }
        registry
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
            supports_pm, qos: GpuQosArbiter::default(), probed: OnceLock::new() });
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
