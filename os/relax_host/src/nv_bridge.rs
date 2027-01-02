//! Slice 3B inside MakepadOS: the NVIDIA driver (`makepad-os-nv`) over `KernelPalTable` v4,
//! and the guest half of the KVM gate (`/s3b/verify` on the disk).
//!
//! `/s3b/hw` containing `gb202-m1a` selects the isolated PAL v19 bare-metal
//! trial. It leaves the kernel diagnostic services running after teardown.
//! `gb202-m1d` adds a single RM-managed offscreen CE copy proof to that
//! trial. Both modes return to the diagnostic console after teardown.
//! Other gates share the binary. `/s3b/verify` on the disk: Layer A, the Mock-Blackwell of
//! `makepad-kvm --mock-nv` with the synthetic firmware. `/s3b/hw` (`tools/nv_vfio_bringup.sh`):
//! Layer B, a real GB20x passed through, with the signed GSP image the script put at
//! `/lib/firmware/nvidia/gsp_gb20x.bin` or the combined `gsp_ga10x.bin`.
//!
//! `PalNvTransport` is the whole hardware seam: configuration space, BAR0 (uncached) and BAR1
//! (write-combining) as the kernel mapped them, coherent DMA, and MSI-X entries the kernel
//! routes to the boot core. The same driver binary runs on the Mock-Blackwell of
//! `makepad-kvm --mock-nv` and, in Layer B, on a real GB202.
//!
//! Slice 3F (`/s3f/verify` on the disk, `s3f_main`): MKPSASS1 kernel containers in the store,
//! command buffers and VRAM graphs behind one doorbell, a framebuffer shader shown on the
//! screen, and the GPU as a domain resource. Relax domains reach it through the `mkp_gpu_*`
//! host functions (twelve since Slice 4B's `mkp_gpu_channel_id`); every buffer and kernel
//! belongs to the domain that made it (its static block's base, `relax_domain_base()`), each
//! domain has a VRAM quota, and a domain that crashes is reclaimed (`reclaim_domain_gpu`).
//!
//! Slice 4B (`/s4b/verify`, `gpu_iso_main` in `main.rs`): on the Mock-Blackwell every domain's
//! GPU work runs on a hardware channel of its own, in a GPU address space of its own that maps
//! only its buffers (writable) and its kernels' code (read-only: GPU W^X). A kernel that reaches
//! for anything else stops its own channel on a GPU MMU fault; the driver's channel 0 (the
//! compositor, the copies) and every other domain's channel run on. `mkp_gpu_wait_fence` sleeps
//! without the bridge's lock, so a domain's wait never holds up another domain or the window
//! manager.
//!
//! A GB202's sessions share one graphics queue, one copy queue and one address space
//! (`shared_graphics_queue`): a fault of one stops them all until `restart_display` has booted
//! the device again. Only a VM's guest has a channel of its own there.

#[cfg(feature = "selftest")]
use crate::domains::{self, UnitPtr};
#[cfg(feature = "selftest")]
use crate::{ensure, step};
use makepad_os_relax_host::topology::GpuId;
use makepad_os_relax_host::hwenc_bridge::{self, HwEncCaps, HwEncProvider, HwEncSurface, HwEncTicket};
use makepad_os_core::abi::{KernelPalTable, PciDeviceDesc, PixelFormat};
#[cfg(feature = "selftest")]
use makepad_os_core::gpu_types::GpuCmdEncoder;
#[cfg(feature = "selftest")]
use makepad_os_core::pci::{PCI_CMD_MEM_SPACE, PCI_COMMAND};
use makepad_os_core::pci::PCI_VENDOR_NVIDIA;
use makepad_os_nv::disp_gb202::{DisplayInventory, DisplayPolicy};
use makepad_os_nv::FirmwareMode;
use makepad_os_nv::ScanoutState;
#[cfg(feature = "selftest")]
use makepad_os_nv::cmd::{NvCmdBuffer, NvGraph};
use makepad_os_nv::eng3d::Push3d;
#[cfg(feature = "selftest")]
use makepad_os_nv::eng3d::{Blend, Compare, Cull, RasterState, Stage, StageCode, VertexStream};
#[cfg(feature = "selftest")]
use makepad_os_nv::gfx_bin::NvDrawBinary;
#[cfg(feature = "selftest")]
use makepad_os_nv::gsp_boot::synthetic_firmware;
use makepad_os_nv::gsp_boot::{crc32, inspect_fw_elf, parse_gb202_bundle, GspFirmwareBundle};
use makepad_os_nv::{ce, PcieTopology, VideoBoostJob};
#[cfg(feature = "selftest")]
use makepad_os_nv::kernel_bin::{NvKernelBinary, ParamSlotKind, ParamSlotDesc, MKPSASS_MAX_SLOTS};
#[cfg(feature = "selftest")]
use makepad_os_nv::launch::{
    canary_sass, f32_bytes, fb_gradient_params, fb_gradient_pixel, fb_gradient_sass, hostile_poke_kernel_binary, rms_norm_cpu_ref, rms_norm_params, rms_norm_sass, silu_mul_cpu_ref,
    silu_mul_params, silu_mul_sass, vec_add_inputs, vec_add_ir, vec_add_params, wm_blend_rect_params, wm_blend_rect_sass, wm_fill_rect_params, wm_fill_rect_sass, wm_sdf_card_sass,
    FB_MARKERS, WM_KERNEL_WG,
};
#[cfg(feature = "selftest")]
use makepad_os_nv::mmu::{GmmuAperture, GpuPageSize};
use makepad_os_nv::nvenc::{Nv12VramSurface, NvencConfig, NvencSession, NvencTicket};
use makepad_os_nv::pushbuf::PushBuf;
use makepad_os_nv::regs::FirmwareAbiKind;
#[cfg(feature = "selftest")]
use makepad_os_nv::regs::{NV_PMC_BOOT_0, NV_PMC_BOOT_42, NV_USERMODE_NOTIFY_CHANNEL_PENDING, THREED_CLASSES};
use makepad_os_nv::surface::{Surface3d, SurfaceFormat, SwapChain, MAX_SURFACE_DIM, SWAP_BUFS};
#[cfg(feature = "selftest")]
use makepad_os_nv::tic::{self, Tic};
use makepad_os_nv::transport::{volatile_read_bytes, volatile_write_bytes};
#[cfg(feature = "selftest")]
use makepad_os_nv::{ChannelPriority, GpuArch, GspBootMode, NvKernel, PipelineId};
use makepad_os_nv::{DmaAlloc, DomainChannelId, GpuPtr, NvConfig, NvDevice, NvError, NvTransport, PinnedId, PinnedInfo};
#[cfg(feature = "selftest")]
use makepad_os_nv_sass::{compile_ir, CompileOptions, CompiledSass};
#[cfg(feature = "selftest")]
use makepad_os_std_shim as shim;
#[cfg(feature = "selftest")]
use makepad_shader::makepad_live_id::LiveId;
#[cfg(feature = "selftest")]
use makepad_shader::shader_ir_compute::ComputeLayout;
#[cfg(feature = "selftest")]
use relax_compiler::domain;
#[cfg(feature = "selftest")]
use relax_compiler::jit::{self, FnKey, Unit};
#[cfg(feature = "selftest")]
use relax_compiler::owner;
#[cfg(feature = "selftest")]
use relax_compiler::program::{DefId, Program};
#[cfg(feature = "selftest")]
use relax_compiler::tcx::Tcx;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
#[cfg(feature = "selftest")]
use std::panic::AssertUnwindSafe;
#[cfg(feature = "selftest")]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, TryLockError};

const ETIMEDOUT: i64 = 110;
/// The device the mock gate expects: GB202 as the Mock-Blackwell presents it.
#[cfg(feature = "selftest")]
const MOCK_DEVICE: (u16, u16) = (PCI_VENDOR_NVIDIA, 0x2B85);
/// A hardware gate marker can explicitly request the isolated GB202 trial.
pub const HW_VERIFY: &str = "/s3b/hw";

#[derive(Clone, Copy)]
enum Gb202Trial { M1a, M1d, M2, M3, M4a, M4b }

impl Gb202Trial {
    fn selected() -> Option<Self> {
        match std::fs::read_to_string(HW_VERIFY).ok()?.trim() {
            "gb202-m1a" => Some(Self::M1a),
            "gb202-m1d" => Some(Self::M1d),
            #[cfg(feature = "gb202-m4b-trial")]
            "gb202-m2" => Some(Self::M4b),
            #[cfg(all(feature = "gb202-m4a-trial", not(feature = "gb202-m4b-trial")))]
            "gb202-m2" => Some(Self::M4a),
            #[cfg(all(feature = "gb202-nvenc-trial", not(any(feature = "gb202-m4a-trial", feature = "gb202-m4b-trial"))))]
            "gb202-m2" => Some(Self::M3),
            #[cfg(not(any(feature = "gb202-nvenc-trial", feature = "gb202-m4a-trial", feature = "gb202-m4b-trial")))]
            "gb202-m2" => Some(Self::M2),
            "gb202-m2-disp" => Some(Self::M2),
            "gb202-nvenc" => Some(Self::M3),
            "gb202-m4a" => Some(Self::M4a),
            "gb202-m4b" => Some(Self::M4b),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::M1a => "GB202 M1-a",
            Self::M1d => "GB202 M1-d",
            Self::M2 => "GB202 M2",
            Self::M3 => "GB202 M3",
            Self::M4a => "GB202 M4-a",
            Self::M4b => "GB202 M4-b",
        }
    }
}
const HW_FIRMWARE: &str = "/lib/firmware/nvidia/gsp_gb20x.bin";
const HW_COMBINED_FIRMWARE: &str = "/lib/firmware/nvidia/gsp_ga10x.bin";
const HW_GB202_RM_FIRMWARE: &str = "/lib/firmware/nvidia/gb202/gsp-570.144.bin";
const HW_GB202_FMC_FIRMWARE: &str = "/lib/firmware/nvidia/gb202/fmc-570.144.bin";
const HW_GB202_BOOTLOADER_FIRMWARE: &str = "/lib/firmware/nvidia/gb202/bootloader-570.144.bin";
#[cfg(feature = "selftest")]
const CANARY: u32 = 0x1337_BEEF;
#[cfg(feature = "selftest")]
const LEAK_CYCLES: usize = 5;

/// One NVIDIA display controller, with its BARs mapped.
pub struct PalNvTransport {
    // Every GSP, NVENC, compute, peer and Venus client borrows this transport.
    // The BAR claim therefore outlives even the last channel teardown.
    #[cfg(feature = "gpu-pci")]
    host: Option<makepad_os_relax_host::gpu_registry::HostDriver>,
    #[cfg(feature = "cpu-gop")]
    cpu: Option<Box<makepad_os_nv::SimNvTransport>>,
    pal: &'static KernelPalTable,
    index: u32,
    desc: PciDeviceDesc,
    bar0: (u64, u64),
    bar1: (u64, u64),
    /// The BAR0 offset of the channel's doorbell once a device was booted on this transport
    /// (`u32::MAX` before), and how many times it was rung: what the gate counts submissions by.
    #[cfg(feature = "selftest")]
    doorbell_offset: AtomicU32,
    #[cfg(feature = "selftest")]
    doorbells: AtomicU64,
    dma_pages: AtomicU64,
}

pub fn find_all_nv_gpus(pal: &'static KernelPalTable) -> Vec<(u32, PciDeviceDesc)> {
    if pal.version < 4 { return Vec::new() }
    (0..(pal.pci_device_count)()).filter_map(|index| {
        let mut desc = PciDeviceDesc::default();
        ((pal.pci_device_info)(index, &mut desc) == 0
            && desc.vendor_id == PCI_VENDOR_NVIDIA && desc.class == 0x03).then_some((index, desc))
    }).collect()
}

impl PalNvTransport {
    /// The selftest gates' transport: a monitor-owned mock under makepad-kvm only.
    #[cfg(feature = "selftest")]
    fn open_mock(pal: &'static KernelPalTable) -> Result<Self, NvError> {
        if pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0 {
            return Err(NvError::InvalidArg("mock NVIDIA transport requires makepad-kvm"));
        }
        Self::open(pal)
    }

    /// Compatibility path for the primary NVIDIA channel and the bring-up gates.
    /// Called only for a monitor-owned mock or after firmware preflight.
    pub fn open(pal: &'static KernelPalTable) -> Result<Self, NvError> {
        #[cfg(feature = "gpu-pci")]
        if let Some(adapter) = crate::GPU_REGISTRY.get().and_then(|r| r.primary_nvidia()) {
            return Self::open_at(pal, adapter.index);
        }
        let (index, _) = find_all_nv_gpus(pal).into_iter().next().ok_or(NvError::NoDevice)?;
        Self::open_at(pal, index)
    }

    pub fn open_at(pal: &'static KernelPalTable, index: u32) -> Result<Self, NvError> {
        let mut desc = PciDeviceDesc::default();
        if pal.version < 4 || (pal.pci_device_info)(index, &mut desc) != 0
            || desc.vendor_id != PCI_VENDOR_NVIDIA || desc.class != 0x03
        {
            return Err(NvError::NoDevice);
        }
        #[cfg(feature = "gpu-pci")]
        let host = crate::GpuRegistry::driver_for(pal, index, &desc).map_err(|_| NvError::NoDevice)?;
        let map = |bar: u8, wc: u32| -> Result<(u64, u64), NvError> {
            let (mut va, mut size) = (0u64, 0u64);
            let r = (pal.pci_map_bar)(index, bar, wc, &mut va, &mut size);
            if r < 0 || va == 0 {
                return Err(NvError::Pci(r));
            }
            Ok((va, size))
        };
        #[cfg(feature = "gpu-pci")]
        host.begin_mapping();
        let bar0 = map(0, 0)?;
        let bar1 = map(1, 1)?;
        Ok(Self {
            #[cfg(feature = "gpu-pci")]
            host: Some(host),
            #[cfg(feature = "cpu-gop")]
            cpu: None,
            pal,
            index,
            desc,
            bar0,
            bar1,
            #[cfg(feature = "selftest")]
            doorbell_offset: AtomicU32::new(u32::MAX),
            #[cfg(feature = "selftest")]
            doorbells: AtomicU64::new(0),
            dma_pages: AtomicU64::new(0),
        })
    }

    /// Counts the rings of `dev`'s doorbell from now on.
    #[cfg(feature = "selftest")]
    fn watch_doorbell(&self, dev: &NvDevice<'_, PalNvTransport>) {
        self.doorbell_offset.store(dev.info().usermode_offset + NV_USERMODE_NOTIFY_CHANNEL_PENDING, Ordering::Relaxed);
    }

    #[cfg(feature = "selftest")]
    fn doorbells(&self) -> u64 {
        self.doorbells.load(Ordering::Relaxed)
    }

    /// Interrupts entry `entry` has taken (0 before its first).
    #[cfg(feature = "selftest")]
    fn irq_count(&self, entry: u16) -> Result<u32, NvError> {
        let handle = self.enable_irq(entry)?;
        self.irq_seq(handle)
    }

    fn read_config(&self, index: u32, offset: u16) -> Result<u32, NvError> {
        let mut v = 0;
        match (self.pal.pci_config_read32)(index, offset, &mut v) {
            0 => Ok(v),
            r => Err(NvError::Pci(r)),
        }
    }

    fn bar1_span(&self, offset: u64, len: usize) -> Result<*mut u8, NvError> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.bar1.1 => Ok((self.bar1.0 + offset) as *mut u8),
            _ => Err(NvError::InvalidArg("an access past BAR1")),
        }
    }
}

#[cfg(feature = "gpu-pci")]
impl Drop for PalNvTransport {
    fn drop(&mut self) {
        let Some(host) = &self.host else { return };
        use makepad_os_core::pci::{PCI_COMMAND, PCI_CMD_BUS_MASTER};
        if self.dma_pages.load(Ordering::Acquire) != 0
            || !self.pci_cfg_read32(PCI_COMMAND).is_ok_and(|v| v & u32::from(PCI_CMD_BUS_MASTER) == 0) {
            host.quarantine();
        }
    }
}

impl NvTransport for PalNvTransport {
    fn pci_desc(&self) -> PciDeviceDesc {
        self.desc
    }
    fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.pci_cfg_read32(offset); }
        self.read_config(self.index, offset)
    }
    fn pcie_topology(&self) -> PcieTopology {
        self.try_pcie_topology().unwrap_or_default()
    }
    fn try_pcie_topology(&self) -> Result<PcieTopology, NvError> {
        PcieTopology::observe(&self.desc, (self.pal.pci_device_count)(), |index| {
            let mut d = PciDeviceDesc::default();
            match (self.pal.pci_device_info)(index, &mut d) {
                0 => Ok(d),
                rc => Err(NvError::Pci(rc)),
            }
        }, |index, offset| self.read_config(index, offset))
    }
    fn pci_cfg_write32(&self, offset: u16, val: u32) -> Result<(), NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.pci_cfg_write32(offset, val); }
        match (self.pal.pci_config_write32)(self.index, offset, val) {
            0 => Ok(()),
            r => Err(NvError::Pci(r)),
        }
    }
    fn bar0_read32(&self, offset: u32) -> u32 {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.bar0_read32(offset); }
        if offset % 4 != 0 || u64::from(offset) + 4 > self.bar0.1 {
            return u32::MAX;
        }
        unsafe { ((self.bar0.0 + u64::from(offset)) as *const u32).read_volatile() }
    }
    fn bar0_write32(&self, offset: u32, val: u32) {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.bar0_write32(offset, val); }
        if offset % 4 == 0 && u64::from(offset) + 4 <= self.bar0.1 {
            unsafe { ((self.bar0.0 + u64::from(offset)) as *mut u32).write_volatile(val) };
            #[cfg(feature = "selftest")]
            if offset == self.doorbell_offset.load(Ordering::Relaxed) {
                self.doorbells.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    fn bar1_read(&self, offset: u64, dst: &mut [u8]) -> Result<(), NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.bar1_read(offset, dst); }
        let p = self.bar1_span(offset, dst.len())?;
        unsafe { volatile_read_bytes(p, dst) };
        Ok(())
    }
    fn bar1_write(&self, offset: u64, src: &[u8]) -> Result<(), NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.bar1_write(offset, src); }
        let p = self.bar1_span(offset, src.len())?;
        unsafe { volatile_write_bytes(p, src) };
        // Write-combined stores reach the device before anything the driver does next.
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn dma_alloc(&self, bytes: usize, flags: u32) -> Result<DmaAlloc, NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.dma_alloc(bytes, flags); }
        let (mut va, mut dma) = (0u64, 0u64);
        if (self.pal.dma_alloc)(bytes, flags, &mut va, &mut dma) < 0 || va == 0 {
            return Err(NvError::DmaOutOfMemory);
        }
        let pages = bytes.max(1).div_ceil(self.pal.page_size as usize);
        self.dma_pages.fetch_add(pages as u64, Ordering::Relaxed);
        Ok(DmaAlloc { va: va as *mut u8, dma, len: pages * self.pal.page_size as usize })
    }
    fn dma_sync(&self, alloc: &DmaAlloc, off: usize, len: usize) {
        if let Err(err) = self.try_dma_sync(alloc, off, len) {
            console(&format!("dma_sync failed: {err}"));
        }
    }
    fn try_dma_sync(&self, alloc: &DmaAlloc, off: usize, len: usize) -> Result<(), NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.try_dma_sync(alloc, off, len); }
        if len == 0 { return Ok(()); }
        if self.pal.version < 19 { return Err(NvError::InvalidArg("GB202 requires PAL dma_sync")); }
        let va = (alloc.va as u64).checked_add(off as u64).ok_or(NvError::InvalidArg("DMA sync address wraps"))?;
        match (self.pal.dma_sync)(va, len, 0) {
            0 => Ok(()),
            rc => Err(NvError::Pci(rc)),
        }
    }
    fn dma_free(&self, alloc: DmaAlloc) {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.dma_free(alloc); }
        let r = (self.pal.dma_free)(alloc.va as u64);
        if r < 0 {
            println!("[nv] dma_free {:#x}: error {r}", alloc.va as u64);
        } else {
            self.dma_pages.fetch_sub(alloc.len as u64 / self.pal.page_size, Ordering::Relaxed);
        }
    }
    fn enable_irq(&self, entry: u16) -> Result<u32, NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.enable_irq(entry); }
        let mut handle = 0;
        match (self.pal.pci_enable_irq)(self.index, entry, &mut handle) {
            0 => Ok(handle),
            r => Err(NvError::Pci(r)),
        }
    }
    fn wait_irq(&self, handle: u32, last_seq: u32, timeout_ms: u32) -> Result<u32, NvError> {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.wait_irq(handle, last_seq, timeout_ms); }
        match (self.pal.pci_irq_wait)(handle, last_seq, i64::from(timeout_ms) * 1_000_000) {
            r if r >= 0 => Ok(r as u32),
            r if r == -ETIMEDOUT => Err(NvError::GspTimeout("irq")),
            r => Err(NvError::Pci(r as i32)),
        }
    }
    fn monotonic_ns(&self) -> u64 {
        (self.pal.monotonic_ns)()
    }
    fn delay_us(&self, us: u64) {
        #[cfg(feature = "cpu-gop")]
        if let Some(cpu) = &self.cpu { return cpu.delay_us(us); }
        let word = 0u32;
        let _ = (self.pal.futex_wait)(&word, 0, (us.saturating_mul(1000)).min(i64::MAX as u64) as i64);
    }
}

fn console(line: &str) {
    println!("[nv] {line}");
}

fn e(err: NvError) -> String {
    err.to_string()
}

struct HardwareFirmwareBundle {
    rm: Vec<u8>,
    fmc: Vec<u8>,
    bootloader: Vec<u8>,
    abi: FirmwareAbiKind,
}

impl HardwareFirmwareBundle {
    fn images(&self) -> GspFirmwareBundle<'_> {
        GspFirmwareBundle { rm: &self.rm, fmc: &self.fmc, bootloader: &self.bootloader }
    }
}

fn hardware_firmware_bundle() -> Result<HardwareFirmwareBundle, String> {
    let read = |path: &str| std::fs::read(path).map_err(|err| format!("{path}: {err}"));
    let rm = read(HW_GB202_RM_FIRMWARE)?;
    let fmc = read(HW_GB202_FMC_FIRMWARE)?;
    let bootloader = read(HW_GB202_BOOTLOADER_FIRMWARE)?;
    let parsed = parse_gb202_bundle(GspFirmwareBundle { rm: &rm, fmc: &fmc, bootloader: &bootloader }).map_err(e)?;
    let abi = parsed.rm.abi;
    for (name, image) in [("RM", &rm), ("FMC", &fmc), ("bootloader", &bootloader)] {
        console(&format!("GB202 570.144 {name} container verified, {} bytes, crc32={:#010x}", image.len(), crc32(image)));
    }
    Ok(HardwareFirmwareBundle { rm, fmc, bootloader, abi })
}

/// Explicit diagnostic only. This trial leaves no resident display device.
pub fn run_gb202_m1a_probe(pal: &'static KernelPalTable) -> Result<(), String> {
    run_gb202_probe(pal, Gb202Trial::M1a)
}

fn run_gb202_probe(pal: &'static KernelPalTable, mode: Gb202Trial) -> Result<(), String> {
    static TRIAL: AtomicBool = AtomicBool::new(false);
    if TRIAL.swap(true, Ordering::AcqRel) { return Err("GB202 trial already running".into()); }
    let name = mode.name();
    let result = (|| {
        if pal.version < 19 || pal.page_size != 4096 || pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM != 0 {
            return Err(format!("{name} requires bare metal, 4 KiB pages and PAL v19"));
        }
        if primary_nv().tx.get().is_some() || bridge().is_some() { return Err("NVIDIA device already in use".into()); }
        let fw = hardware_firmware_bundle()?;
        console(&format!("{name} starting {:?}", fw.abi));
        let tx = PalNvTransport::open(pal).map_err(e)?;
        let cfg = NvConfig { log_sink: Some(console), ..NvConfig::bare_metal() };
        let trial = match mode {
            Gb202Trial::M1a => makepad_os_nv::run_gb202_m1a_trial(&tx, fw.images(), cfg),
            Gb202Trial::M1d => makepad_os_nv::run_gb202_m1d_trial(&tx, fw.images(), cfg),
            Gb202Trial::M2 => makepad_os_nv::run_gb202_m2_trial(&tx, fw.images(), cfg),
            Gb202Trial::M3 => makepad_os_nv::run_gb202_m3_trial(&tx, fw.images(), cfg),
            Gb202Trial::M4a => makepad_os_nv::run_gb202_m4a_trial(&tx, fw.images(), cfg),
            Gb202Trial::M4b => makepad_os_nv::run_gb202_m4b_trial(&tx, fw.images(), cfg),
        };
        let live = tx.dma_pages.load(Ordering::Acquire);
        if live != 0 {
            return Err(format!("GB202 retained {live} DMA pages after trial, error={:?}", trial.err()));
        }
        match mode {
            Gb202Trial::M1a => {}
            Gb202Trial::M1d => console("[nv-m1d] zero DMA pages live"),
            Gb202Trial::M2 => console("[nv-m2] zero DMA pages live"),
            Gb202Trial::M3 | Gb202Trial::M4a => console("[nv-enc] zero DMA pages live"),
            Gb202Trial::M4b => console("[nv-gr] zero DMA pages live"),
        }
        trial.map_err(e)?;
        Ok(())
    })();
    TRIAL.store(false, Ordering::Release);
    match (mode, &result) {
        (Gb202Trial::M1a, Ok(())) => console("GB202 M1-a PASS, cooperative halt, WPR2 clear, PCI Command restored, zero DMA pages live"),
        (Gb202Trial::M1d, Ok(())) => console("GB202 M1-d PASS: 65536/65536 bytes matched (H2D->D2D->D2H), fence OK"),
        (Gb202Trial::M2, Ok(())) => console("GB202 M2 PASS: seamless display flip + GOP restore, fence OK"),
        (Gb202Trial::M3, Ok(())) => console("GB202 M3 PASS: 0xcfb7 H.264 IDR+P encoded, status OK, Annex-B verified"),
        (Gb202Trial::M4a, Ok(())) => console("GB202 M4-a PASS: 3440x1440@60 Level 5.2 multi-frame 0xcfb7 stream encoded, status OK, Annex-B verified"),
        (Gb202Trial::M4b, Ok(())) => console("GB202 M4-b PASS: GR0 0xcec0 SM120 + 0xce97 3D + BGRA->NV12->0xcfb7 verified"),
        (_, Err(why)) => console(&format!("{name} FAIL: {why}")),
    }
    result
}

/// Returning from the resident entry point would reboot bare metal. Leave
/// the kernel's console and authenticated recovery thread in control after
/// either verdict, including an unwind through the trial's DMA guard.
fn gb202_diagnostic(pal: &'static KernelPalTable, trial: Gb202Trial) -> ! {
    use std::io::Write;
    let name = trial.name();
    if std::panic::catch_unwind(|| match trial {
        Gb202Trial::M1a => { let _ = run_gb202_m1a_probe(pal); }
        Gb202Trial::M1d | Gb202Trial::M2 | Gb202Trial::M3 | Gb202Trial::M4a | Gb202Trial::M4b => { let _ = run_gb202_probe(pal, trial); }
    }).is_err() {
        console(&format!("{name} FAIL, trial panicked"));
    }
    console(&format!("{name} finished, retaining diagnostic console"));
    let _ = std::io::stdout().flush();
    loop { std::thread::park(); }
}

/// Dispatch an explicit `/s3b/hw` GB202 hardware trial even in non-`selftest`
/// bare-metal builds (returns immediately if no trial marker is selected).
pub(crate) fn run_hw_trial_if_selected(pal: &'static KernelPalTable) {
    if let Some(trial) = Gb202Trial::selected() {
        if pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM != 0 {
            console(&format!("{} requires bare metal", trial.name()));
            return;
        }
        gb202_diagnostic(pal, trial);
    }
}

fn hardware_firmware() -> Result<(Vec<u8>, FirmwareAbiKind), String> {
    let firmware = match std::fs::read(HW_FIRMWARE) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound =>
            std::fs::read(HW_COMBINED_FIRMWARE).map_err(|err| format!("{HW_COMBINED_FIRMWARE}: {err}"))?,
        Err(err) => return Err(format!("{HW_FIRMWARE}: {err}")),
    };
    // The hardware gate maps BARs and enables memory decoding before its
    // driver test, so preflight the same bytes before opening the transport.
    let info = inspect_fw_elf(&firmware).map_err(e)?;
    console(&format!(
        "firmware inspect: {} image bytes, {} {} bytes, {:?}, {} sections, crc32 {:#010x}, bare-metal profile {}",
        info.image_bytes,
        info.signature_section,
        info.signature_bytes,
        info.abi,
        info.section_count,
        info.image_crc32,
        if info.bare_metal_supported { "locked" } else { "none" }
    ));
    if !info.bare_metal_supported {
        return Err("unsupported GSP firmware, no locked GB20x profile".into());
    }
    if info.abi == makepad_os_nv::regs::ABI_PROFILE_R570_144.kind {
        return Err("GB202 570.144 requires the three-image trial, display is not admitted".into());
    }
    Ok((firmware, info.abi))
}

#[cfg(feature = "selftest")]
pub use selftest_s3b::nv_main;

#[cfg(feature = "selftest")]
mod selftest_s3b {
use super::*;

/// A deterministic byte pattern (xorshift).
pub(super) fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// What differs between the mock gate and the hardware gate.
struct Gate {
    hw: bool,
    firmware: Option<Vec<u8>>,
    cfg: NvConfig,
    vec_add_n: u32,
    names: [&'static str; 6],
}

impl Gate {
    fn mock() -> Gate {
        Gate {
            hw: false,
            firmware: None,
            cfg: NvConfig { log_sink: Some(console), ..NvConfig::mock() },
            vec_add_n: 4096,
            names: [
                "s3b_pci_ecam_mcfg_and_bars_ok",
                "s3b_msix_kvm_irq_and_gsp_fmc_boot_ok",
                "s3b_gmmu_4level_and_ce_dma_roundtrip_ok",
                // The mock gate checks the canary and vec_add in one step.
                "s3b_sass_compile_qmdv5_doorbell_vec_add_ok",
                "s3b_sass_compile_qmdv5_doorbell_vec_add_ok",
                "s3b_dma_teardown_zero_leak_and_rt_zero_ipis_ok",
            ],
        }
    }

    fn hw() -> Result<Gate, String> {
        let (firmware, _) = hardware_firmware()?;
        Ok(Gate {
            hw: true,
            firmware: Some(firmware),
            cfg: NvConfig { log_sink: Some(console), ..NvConfig::bare_metal() },
            vec_add_n: 65537,
            names: [
                "hw_pci_bar_msix_ok",
                "hw_gsp_fmc_init_done_ok",
                "hw_gmmu_ce_dma_roundtrip_ok",
                "hw_qmdv5_sass_canary_ok",
                "hw_qmdv5_splash_vec_add_ok",
                "hw_dma_teardown_zero_leak_and_rt_zero_ipis_ok",
            ],
        })
    }

    fn boot<'a>(&self, tx: &'a PalNvTransport) -> Result<NvDevice<'a, PalNvTransport>, NvError> {
        NvDevice::probe_and_boot_with(tx, self.firmware.as_deref(), self.cfg)
    }
}

/// The canary: one thread stores `CANARY` to `out`; returns what came back.
fn run_canary(dev: &mut NvDevice<'_, PalNvTransport>, sass: &CompiledSass) -> Result<u32, String> {
    let kernel = dev.upload_sass(sass).map_err(e)?;
    let out = dev.alloc_vram(256, 256).map_err(e)?;
    let mut got = [0u8; 4];
    let run = (|| -> Result<(), NvError> {
        let f = dev.memset32(out, 0, 64)?;
        dev.wait_fence(f, dev.config().rpc_timeout_ms)?;
        let f = dev.launch_kernel(&kernel, [1, 1, 1], &out.0.to_le_bytes())?;
        dev.wait_fence(f, dev.config().rpc_timeout_ms)?;
        dev.dma_d2h(&mut got, out)
    })();
    dev.free_vram(out).map_err(e)?;
    dev.free_kernel(kernel).map_err(e)?;
    run.map_err(e)?;
    Ok(u32::from_le_bytes(got))
}

/// Compiles the canary, runs it and keeps it for the teardown cycles.
fn canary_step(d: &mut NvDevice<'_, PalNvTransport>, keep: &mut Option<CompiledSass>) -> Result<String, String> {
    let sass = canary_sass(CANARY).map_err(e)?;
    let got = run_canary(d, &sass)?;
    ensure(got == CANARY, || format!("the canary stored {got:#010x}"))?;
    *keep = Some(sass);
    Ok(format!("canary {got:#010x} through QMDV05, cbuf0 and the doorbell"))
}

/// `vec_add` compiled here from its shader IR, `n` elements, checked bit-exact.
fn run_vec_add(d: &mut NvDevice<'_, PalNvTransport>, n: u32) -> Result<String, String> {
    let (module, entry, layout) = vec_add_ir().map_err(e)?;
    let sass = compile_ir(&module, entry, &layout, CompileOptions::default())?;
    let (a, b) = vec_add_inputs(n);
    let bytes = 4 * u64::from(n);
    let kernel = d.upload_sass(&sass).map_err(e)?;
    let mut bufs = Vec::new();
    let mut out = vec![0u8; bytes as usize];
    let run = (|| -> Result<(), NvError> {
        for _ in 0..3 {
            bufs.push(d.alloc_vram(bytes, 256)?);
        }
        d.dma_h2d(bufs[0], &f32_bytes(&a))?;
        d.dma_h2d(bufs[1], &f32_bytes(&b))?;
        let params = vec_add_params(&layout, bufs[2], bufs[0], bufs[1], n)?;
        let groups = n.div_ceil(kernel.desc.workgroup[0].max(1));
        let f = d.launch_kernel(&kernel, [groups, 1, 1], &params)?;
        d.wait_fence(f, d.config().rpc_timeout_ms)?;
        d.dma_d2h(&mut out, bufs[2])
    })();
    for p in bufs {
        d.free_vram(p).map_err(e)?;
    }
    d.free_kernel(kernel).map_err(e)?;
    run.map_err(e)?;
    for i in 0..n as usize {
        let got = u32::from_le_bytes(out[4 * i..4 * i + 4].try_into().unwrap());
        let want = (a[i] + b[i]).to_bits();
        ensure(got == want, || format!("c[{i}] = {got:#010x}, a + b = {want:#010x}"))?;
    }
    Ok(format!("vec_add compiled in the guest ({} SM120 words, no .cubin), n={n} bit-exact", sass.words.len()))
}

pub fn nv_main(pal: &'static KernelPalTable, hw: bool) -> bool {
    if let Some(trial) = hw.then(Gb202Trial::selected).flatten() {
        if pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM != 0 {
            console(&format!("{} requires bare metal", trial.name()));
            return false;
        }
        gb202_diagnostic(pal, trial);
    }
    let gate = if hw {
        match Gate::hw() {
            Ok(gate) => gate,
            Err(why) => {
                println!("[FAIL] hw_pci_bar_msix_ok: {why}");
                return false;
            }
        }
    } else {
        Gate::mock()
    };
    let gate = &gate;
    let transport = if gate.hw { PalNvTransport::open(pal) } else { PalNvTransport::open_mock(pal) };
    let tx = match transport {
        Ok(tx) => tx,
        Err(err) => {
            println!("[FAIL] {}: {err}", gate.names[0]);
            return false;
        }
    };
    let tx = &tx;
    let mut dev: Option<NvDevice<'_, PalNvTransport>> = None;
    let dev = &mut dev;
    let mut found = (0u16, 0u16, 0u32);
    let mut sm_count = 0;

    let pci_ok = step(
        gate.names[0],
        AssertUnwindSafe(|| {
            let d = tx.desc;
            let cmd = tx.pci_cfg_read32(PCI_COMMAND).map_err(e)?;
            tx.pci_cfg_write32(PCI_COMMAND, (cmd & 0xFFFF) | u32::from(PCI_CMD_MEM_SPACE)).map_err(e)?;
            let (boot0, boot42) = (tx.bar0_read32(NV_PMC_BOOT_0), tx.bar0_read32(NV_PMC_BOOT_42));
            let arch = GpuArch::from_boot42(boot42).map_err(e)?;
            found = (d.vendor_id, d.device_id, boot42);
            ensure(gate.hw || (d.vendor_id, d.device_id) == MOCK_DEVICE, || format!("found {:04x}:{:04x}", d.vendor_id, d.device_id))?;
            ensure(arch == GpuArch::BlackwellGb20x, || format!("boot42 {boot42:#x} is {arch:?}"))?;
            ensure(tx.bar0.1 >= 16 << 20 && tx.bar1.1 >= 16 << 20, || format!("BAR0 {} KiB, BAR1 {} KiB", tx.bar0.1 >> 10, tx.bar1.1 >> 10))?;
            ensure(d.msix_cap != 0 && d.msix_table_size >= 2, || format!("MSI-X cap {:#x} with {} entries", d.msix_cap, d.msix_table_size))?;
            Ok(format!(
                "{:04x}:{:04x} at {:02x}:{:02x}.{} boot0={boot0:#010x} boot42={boot42:#010x} BAR0 {} MiB UC, BAR1 {} MiB WC, MSI-X {} entries, ReBAR cap {:#x}",
                d.vendor_id,
                d.device_id,
                d.addr.bus,
                d.addr.dev,
                d.addr.func,
                tx.bar0.1 >> 20,
                tx.bar1.1 >> 20,
                d.msix_table_size,
                d.rebar_cap
            ))
        }),
    );

    let gsp_ok = pci_ok
        && step(
            gate.names[1],
            AssertUnwindSafe(|| {
                let d = gate.boot(tx).map_err(e)?;
                let info = d.info().clone();
                let stats = d.rpc_stats();
                *dev = Some(d);
                sm_count = info.sm_count;
                ensure(info.boot_mode == GspBootMode::BlackwellFmc, || format!("boot mode {:?}", info.boot_mode))?;
                ensure((info.cc_major, info.cc_minor) == (12, 0), || format!("cc {}.{}", info.cc_major, info.cc_minor))?;
                let gsp_irqs = tx.irq_count(0).map_err(e)?;
                let fence_irqs = tx.irq_count(1).map_err(e)?;
                ensure(gsp_irqs > 0, || "GSP_INIT_DONE came without an MSI-X interrupt".into())?;
                ensure(fence_irqs > 0, || "the first fence came without an MSI-X interrupt".into())?;
                Ok(format!(
                    "GSP-FMC up: {} MiB VRAM, {} SMs, cc {}.{}, compute {:#x} copy {:#x} gpfifo {:#x}, chid {} token {:#x}; {stats:?}; MSI-X entry 0 {gsp_irqs}, entry 1 {fence_irqs} interrupts",
                    info.vram_bytes >> 20,
                    info.sm_count,
                    info.cc_major,
                    info.cc_minor,
                    info.compute_class,
                    info.copy_class,
                    info.gpfifo_class,
                    info.chid,
                    info.work_submit_token
                ))
            }),
        );

    let dma_ok = gsp_ok
        && step(
            gate.names[2],
            AssertUnwindSafe(|| {
                let d = dev.as_mut().ok_or("no device")?;
                const LEN: usize = 64 << 10;
                let src = pattern(LEN, 0x5EED_3B);
                let irqs_before = tx.irq_count(1).map_err(e)?;
                let mut bufs = Vec::new();
                let mut back = vec![0u8; LEN];
                let run = (|| -> Result<(), NvError> {
                    for _ in 0..2 {
                        bufs.push(d.alloc_vram(LEN as u64, 4096)?);
                    }
                    d.dma_h2d(bufs[0], &src)?;
                    let f = d.dma_d2d(bufs[1], bufs[0], LEN as u64)?;
                    d.wait_fence(f, d.config().rpc_timeout_ms)?;
                    d.dma_d2h(&mut back, bufs[1])
                })();
                let probe_va = bufs.get(1).map_or(0, |p| p.0 + 0x1234);
                let walk = d.gpu_va_walk(probe_va);
                let tables = d.gmmu_table_pages();
                for p in bufs {
                    d.free_vram(p).map_err(e)?;
                }
                run.map_err(e)?;
                let irqs = tx.irq_count(1).map_err(e)?.wrapping_sub(irqs_before);
                let bad = src.iter().zip(&back).position(|(x, y)| x != y);
                ensure(bad.is_none(), || format!("byte {} differs after H2D -> D2D -> D2H", bad.unwrap_or(0)))?;
                let Some((aperture, phys, size, _)) = walk else { return Err("the VRAM copy's VA does not walk".into()) };
                ensure(aperture == GmmuAperture::VidMem && size == GpuPageSize::Page2M, || format!("VRAM walks to {aperture:?} {size:?}"))?;
                ensure(irqs >= 3, || format!("{irqs} fence interrupts for 3 submissions"))?;
                Ok(format!("64 KiB H2D -> D2D -> D2H byte-exact; {tables} GMMU tables (PD3/PD2/PD1/PD0/PT), VRAM va {probe_va:#x} -> {aperture:?} {phys:#x} {size:?}; {irqs} MSI-X fence interrupts"))
            }),
        );

    let mut canary = None;
    let sass_ok = dma_ok
        && if gate.hw {
            step(gate.names[3], AssertUnwindSafe(|| canary_step(dev.as_mut().ok_or("no device")?, &mut canary)))
                && step(gate.names[4], AssertUnwindSafe(|| run_vec_add(dev.as_mut().ok_or("no device")?, gate.vec_add_n)))
        } else {
            step(
                gate.names[3],
                AssertUnwindSafe(|| {
                    let d = dev.as_mut().ok_or("no device")?;
                    let vec_add = run_vec_add(d, gate.vec_add_n)?;
                    Ok(format!("{vec_add}; {}", canary_step(d, &mut canary)?))
                }),
            )
        };

    let frames_at_start = (pal.free_frames)();
    let leak_ok = sass_ok
        && step(
            gate.names[5],
            AssertUnwindSafe(|| {
                let d = dev.take().ok_or("no device")?;
                d.shutdown().map_err(e)?;
                let canary = canary.as_ref().ok_or("no canary")?;
                let mut warm = 0;
                for cycle in 0..LEAK_CYCLES {
                    let mut d = gate.boot(tx).map_err(|err| format!("cycle {cycle}: {err}"))?;
                    let src = pattern(16 << 10, cycle as u64 + 7);
                    let mut back = vec![0u8; src.len()];
                    let buf = d.alloc_vram(src.len() as u64, 4096).map_err(e)?;
                    let copied = d.dma_h2d(buf, &src).and_then(|_| d.dma_d2h(&mut back, buf));
                    d.free_vram(buf).map_err(e)?;
                    copied.map_err(e)?;
                    ensure(back == src, || format!("cycle {cycle}: the round trip differs"))?;
                    let got = run_canary(&mut d, canary)?;
                    ensure(got == CANARY, || format!("cycle {cycle}: the canary stored {got:#010x}"))?;
                    ensure(d.vram_live_allocs() == 0, || format!("cycle {cycle}: {} VRAM blocks live", d.vram_live_allocs()))?;
                    d.shutdown().map_err(|err| format!("cycle {cycle} shutdown: {err}"))?;
                    if cycle == 0 {
                        warm = (pal.free_frames)();
                    }
                }
                let after = (pal.free_frames)();
                let delta = warm as i64 - after as i64;
                let rt_ipis = (pal.rt_core_ipi_count)();
                ensure(delta == 0, || format!("{delta} frames leaked over {} cycles after the first", LEAK_CYCLES - 1))?;
                ensure(rt_ipis == 0, || format!("the realtime core took {rt_ipis} interrupts"))?;
                Ok(format!(
                    "{LEAK_CYCLES} boot/DMA/launch/shutdown cycles; free frames {frames_at_start} -> {warm} after the first, {after} after the last (delta 0); 0 realtime-core IPIs"
                ))
            }),
        );

    if let Some(d) = dev.take() {
        if let Err(err) = d.shutdown() {
            println!("[nv] shutdown after a failed step: {err}");
        }
    }
    let passed = pci_ok && gsp_ok && dma_ok && sass_ok && leak_ok;
    if passed && gate.hw {
        let (vendor, device, _) = found;
        println!(
            "MAKEPADOS_SLICE3B_HW_PASS: pci={vendor:04x}:{device:04x} arch=gb202 cc=12.0 sm={sm_count} gsp=ok ce=ok qmdv5=ok vec_add=0ulp rms_norm=n/a dma_leak=0 rt_no_ipi=ok"
        );
    } else if passed {
        println!("MAKEPADOS_SLICE3B_PASS: pci=10de:2b85 msix=ok gsp_rpc=ok gmmu=4lvl ce_dma=ok qmdv5=ok sass_exec=ok dma_leak=0 rt_no_ipi=ok");
    }
    passed
}
}

// =============================================================================================
// Slice 3F: the GPU as a domain resource
// =============================================================================================

#[cfg(feature = "selftest")]
const GPU_APP_ROOT: &str = "/apps/gpu_app/src/main.rs";
#[cfg(feature = "selftest")]
const GPU_APP_FOLDER: &str = "/apps/gpu_app";
#[cfg(feature = "selftest")]
const GPU_CRASH_ROOT: &str = "/apps/gpu_crash/src/main.rs";
#[cfg(feature = "selftest")]
const GPU_CRASH_FOLDER: &str = "/apps/gpu_crash";
/// The smallest stack the kernel gives a thread: what the crashing domain runs into.
#[cfg(feature = "selftest")]
const CRASH_STACK: usize = 256 << 10;
/// VRAM one domain may hold (its buffers and its kernels' code) unless the image sets another.
#[cfg(feature = "selftest")]
pub const GPU_DOMAIN_QUOTA: u64 = 2 << 20;
/// The unit a domain's VRAM is counted in: a GPU page (`GpuPageSize::Page4K`), so no page of
/// one domain's address space ever holds another's bytes.
const QUOTA_GRAIN: u64 = 4096;
/// The gradient's seed on the gate's screen (`r = (x ^ seed) & 0xff`).
#[cfg(feature = "selftest")]
const FB_SEED: u32 = 0x5A;
/// Where `gpu_app` puts its 128 x 64 emerald banner.
#[cfg(feature = "selftest")]
const BANNER: (u32, u32, u32, u32) = (256, 208, 128, 64);
#[cfg(feature = "selftest")]
const INLINE_SEM_PAYLOAD: u64 = 0xCAFE_0001;
#[cfg(feature = "selftest")]
const TEARDOWN_CYCLES: usize = 3;

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EFAULT: i32 = 14;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ETIMEDOUT_I32: i32 = 110;
#[cfg(feature = "selftest")]
const ENOSPC: i32 = 28;
/// The most bytes one present (or the compositor's scanout) moves through pinned memory at a
/// time: a 2 MiB block, which the DMA allocator always has, on a screen of any size.
#[cfg(feature = "selftest")]
pub const PRESENT_STRIP_BYTES: usize = 2 << 20;

/// What `mkp_gpu_info` writes: the GPU and the screen a domain draws to (40 bytes, no padding).
#[cfg(feature = "selftest")]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuDeviceInfoAbi {
    pub vram_bytes: u64,
    pub sm_count: u32,
    pub cc_major: u32,
    pub cc_minor: u32,
    pub compute_class: u32,
    pub copy_class: u32,
    pub fb_width: u32,
    pub fb_height: u32,
    /// `PixelFormat` as u32: 1 RGBX, 2 BGRX (0: no screen).
    pub fb_format: u32,
}

#[cfg(feature = "selftest")]
const _: () = assert!(core::mem::size_of::<GpuDeviceInfoAbi>() == 40);

/// A VRAM buffer of a domain.
struct DomainAlloc {
    owner: u64,
    ptr: GpuPtr,
    len: u64,
}

/// Keep the quota owner even after the channel closes and the display still holds a surface.
struct HalAllocation {
    owner: u64,
    kind: AllocKind,
    ptr: GpuPtr,
    len: u64,
    origin: DomainChannelId,
    owned: bool,
    mapped: bool,
    reading: bool,
    quarantined: bool,
    kernel_fence: u64,
    display_held: bool,
    readers: BTreeSet<DomainChannelId>,
}

struct HalSession {
    ch: DomainChannelId,
    quota: u64,
    used: u64,
    // Lower half for frame uploads, upper half for the per-owner worker.
    staging: Option<PinnedInfo>,
    worker_copy: u64,
}

enum Retire {
    Mapping(u32),
    Channel(Option<PinnedId>),
}

struct Retirement {
    domain: u64,
    kernel: u64,
    deadline_ms: u64,
    resource: Retire,
}

/// One FIFO per hardware channel identity. Reopening an owner cannot
/// redirect an outstanding fence to its new channel.
#[derive(Default)]
struct RetireQueue(BTreeMap<DomainChannelId, VecDeque<Retirement>>);

/// Raw kernels are launched directly on their domain channel, outside the graph registry.
#[cfg(feature = "selftest")]
struct DomainPipe {
    owner: u64,
    kernel: NvKernel,
    slots: Vec<ParamSlotDesc>,
    param_size: u32,
}

/// A window's swap chain (Slice 6A): three colour targets of `owner`. It draws into the back one
/// on its own channel; channel 0 reads the front one (`present_swap`).
struct DomainSwap {
    owner: u64,
    chain: SwapChain<SWAP_BUFS>,
    /// Allocation handles in the same order as the surfaces.
    bufs: [u32; SWAP_BUFS],
}

/// A domain's own hardware channel and GPU address space, made at its first buffer or kernel.
struct DomainCtx {
    ch: DomainChannelId,
    /// The newest fence its dispatches were given (0: none yet).
    last_fence: u64,
    /// Last channel-zero present or raw DMA touching this owner. A later
    /// dispatch can reach every owned page and must follow that transfer.
    #[cfg(feature = "selftest")]
    transfer_fence: u64,
    /// Where its channel stopped on a GPU MMU fault; it takes no more work after that.
    fault_va: Option<u64>,
}

/// The booted device and what every domain holds on it.
pub(crate) struct GpuBridgeState {
    pal: &'static KernelPalTable,
    dev: NvDevice<'static, PalNvTransport>,
    boosts: Option<mpsc::SyncSender<BoostJob>>,
    // GR0 retains register state between consecutive chunks of a long frame.
    continuing: Option<u64>,
    #[cfg(feature = "cpu-gop")]
    gop_pixels: Vec<u8>,
    /// Buffers, kernels and swap chains share one handle space, so a handle never names two.
    allocs: BTreeMap<u32, DomainAlloc>,
    #[cfg(feature = "selftest")]
    pipes: BTreeMap<u32, DomainPipe>,
    swaps: BTreeMap<u32, DomainSwap>,
    next_handle: u32,
    hal_sessions: BTreeMap<u64, HalSession>,
    hal_allocs: BTreeMap<u32, HalAllocation>,
    retire: RetireQueue,
    hal_start_free: u64,
    #[cfg(feature = "selftest")]
    quota: u64,
    /// The pinned buffer a present lands in (kept and grown, never per present).
    #[cfg(feature = "selftest")]
    staging: Option<PinnedInfo>,
    /// Calls refused because the handle was another domain's, and allocations past a quota.
    #[cfg(feature = "selftest")]
    refused_eperm: u64,
    #[cfg(feature = "selftest")]
    refused_enomem: u64,
    /// The window manager's GPU compositor (Slice 4A), when the image set one up.
    #[cfg(feature = "selftest")]
    compositor: Option<selftest_s4::GpuCompositor>,
    screen: Option<ScreenPresenter>,
    output_step: output_change::OutputStep,
    mode_change: output_change::ModeChange,
    /// Lazy hardware NVENC H.264 encoder session used by Desk Link when an NVIDIA GPU is active.
    nvenc_sess: Option<NvencSession>,
    /// Each domain's channel, by its static block's base (Slice 4B).
    domains: BTreeMap<u64, DomainCtx>,
    // Serializes multi-step raw syscalls only with the same owner. Never lock
    // one of these mutexes while holding GPU_BRIDGE.
    #[cfg(feature = "selftest")]
    raw_calls: BTreeMap<u64, Arc<Mutex<()>>>,
    #[cfg(feature = "selftest")]
    pending_dma: BTreeMap<u64, selftest_raw_gpu::PendingDma>,
    /// VRAM kept out of the heap, `(address, bytes)`: the buffers and kernel code of a domain
    /// whose channel RM refused to free at its reclaim. That channel may still run and write
    /// them, so no other domain ever gets them: they go with the device at its shutdown.
    quarantined_vram: Vec<(GpuPtr, u64)>,
    /// Frames' reads of a domain's buffer while that domain's own channel was still drawing
    /// (`domain_ready` said no and the frame did not wait).
    #[cfg(feature = "selftest")]
    unready_reads: u64,
}

// SAFETY: the device holds raw pointers to its DMA buffers and BAR mappings, which stay valid
// for its whole life and are not tied to the thread that booted it. The state is only ever
// reached through the adapter's mutex, so one thread at a time uses it.
unsafe impl Send for GpuBridgeState {}

/// One transport and channel namespace per PCI function. The original gate API
/// implicitly selects the NVIDIA adapter that owns the boot framebuffer.
struct NvAdapter {
    id: GpuId,
    index: Option<u32>,
    tx: OnceLock<PalNvTransport>,
    state: Mutex<Option<GpuBridgeState>>,
}

impl NvAdapter {
    const fn new(id: GpuId, index: Option<u32>) -> Self {
        Self { id, index, tx: OnceLock::new(), state: Mutex::new(None) }
    }

    fn lock(&'static self) -> MutexGuard<'static, Option<GpuBridgeState>> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn boot(&'static self, pal: &'static KernelPalTable) -> Result<(), String> {
        let mut state = self.lock();
        if state.is_some() { return Ok(()) }
        let tx = match self.tx.get() {
            Some(tx) => tx,
            None => {
                let tx = match self.index {
                    Some(index) => PalNvTransport::open_at(pal, index),
                    None => PalNvTransport::open(pal),
                }.map_err(e)?;
                self.tx.get_or_init(|| tx)
            }
        };
        let dev = NvDevice::probe_and_boot_with(tx, None, s3f_cfg()).map_err(e)?;
        #[cfg(feature = "selftest")]
        tx.watch_doorbell(&dev);
        *state = Some(GpuBridgeState::new(pal, dev));
        Ok(())
    }
}

fn primary_nv() -> &'static NvAdapter {
    #[cfg(feature = "gpu-pci")]
    if let Some(registry) = crate::GPU_REGISTRY.get() {
        static ADAPTERS: OnceLock<(usize, Vec<NvAdapter>)> = OnceLock::new();
        let (primary, slots) = ADAPTERS.get_or_init(|| {
            let slots: Vec<_> = registry.adapters.iter().filter(|a| a.driver == crate::Driver::Nvidia)
                .map(|a| NvAdapter::new(a.identity.id, Some(a.index))).collect();
            let primary = registry.primary_nvidia()
                .and_then(|a| slots.iter().position(|s| s.id == a.identity.id)).unwrap_or_default();
            (primary, slots)
        });
        if let Some(slot) = slots.get(*primary) { return slot }
    }
    static LEGACY: NvAdapter = NvAdapter::new(GpuId(0), None);
    &LEGACY
}

pub(crate) fn bridge() -> MutexGuard<'static, Option<GpuBridgeState>> {
    primary_nv().lock()
}

/// Only capture the device opener here. The VM worker owns channel creation.
#[cfg(feature = "gpu-pci")]
pub(crate) fn guest_factory() -> Result<makepad_os_nv::gpu_exec::NvGuestFactory<'static, PalNvTransport>,
    makepad_os_nv::gpu_exec::exec::GpuError>
{
    use makepad_os_nv::gpu_exec::exec::GpuError;
    primary_nv().lock().as_mut().ok_or(GpuError::Unsupported)?.dev.guest_factory()
}

/// Trusted resident GPU workers only. These Rust entry points are linked with the host,
/// never registered as raw app syscalls. Compilation runs off the adapter lock.
pub(crate) mod compute {
    use super::{e, primary_nv, NvDevice, NvError, PalNvTransport};
    use makepad_os_nv::gpu_exec::{exec::{GpuContext, GpuError, NativeKernel}, DomainCmd, NvGpuContext, NvIsaBackend};
    use makepad_os_nv::kernel_bin::{NvKernelBinary, MKPSASS_ARCH_SM120, MKPSASS_VERSION};
    use makepad_os_nv::DomainChannelId;
    use makepad_os_nv_sass::{NvSassShaderCache, NV_SASS_COMPILER_ABI};
    use makepad_shader::shader_ir::{FuncId, IrModule, IrStage};
    use makepad_shader::shader_ir_compute::{compute_target_layout, ComputeLayout, ComputeTarget};
    use makepad_shader::{shader_output::ShaderOutput, shader_types::ShaderTypes};
    use std::sync::{Arc, Mutex, OnceLock, TryLockError};

    type Device = NvDevice<'static, PalNvTransport>;

    /// A dedicated adapter's owner retains the device for shutdown after context destruction.
    #[no_mangle]
    pub fn mkp_nv_compute_open(device: &Arc<Mutex<Device>>, budget: u64) -> Result<Box<dyn GpuContext>, GpuError> {
        // The context registers its channel and pinned pages in the device's tables.
        let _kept = relax_compiler::zone_alloc::kept();
        Ok(Box::new(NvGpuContext::new(device.clone(), budget)?))
    }

    /// Borrow the already-booted display device for one nonblocking driver operation. No
    /// waits, compilation, file access or recursive bridge calls inside the callback.
    pub fn try_primary<R>(op: impl FnOnce(&mut Device) -> Result<R, NvError>) -> Result<Option<R>, NvError> {
        let mut state = match primary_nv().state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => return Err(NvError::NoDevice),
        };
        let st = state.as_mut().ok_or(NvError::NoDevice)?;
        let result = op(&mut st.dev);
        st.dispatch_boost();
        result.map(Some)
    }

    /// Submit on the worker's own domain. Retry the whole slice on contention or ring pressure.
    /// Poll the returned fence with `try_primary` and `domain_completed_fence`.
    #[no_mangle]
    pub fn mkp_nv_compute_submit(domain: DomainChannelId, cmds: &[DomainCmd<'_>]) -> Result<Option<u64>, NvError> {
        let _kept = relax_compiler::zone_alloc::kept();
        try_primary(|dev| dev.try_submit_domain_cmds(domain, cmds)).map(Option::flatten)
    }

    fn cache() -> &'static NvSassShaderCache {
        static CACHE: OnceLock<NvSassShaderCache> = OnceLock::new();
        CACHE.get_or_init(|| {
            let abi = (u32::from(MKPSASS_VERSION) << 16) | NV_SASS_COMPILER_ABI;
            NvSassShaderCache::in_memory(abi, u32::from(MKPSASS_ARCH_SM120))
        })
    }

    pub fn binary(output: &ShaderOutput, ir: &mut IrModule, entry: FuncId, types: &dyn ShaderTypes)
        -> Result<NvKernelBinary, String> {
        let compile = |ir: &IrModule| {
            let sass = NvIsaBackend.compile_sass(ir, entry)?;
            NvKernelBinary::from_compiled_sass(&sass, &[]).map_err(e)
        };
        // The shared shader key hashes the whole IR but omits the selected entry and
        // workgroup. Bypass ambiguous modules and check the launch shape on every hit.
        let mut entries = ir.functions.iter().enumerate().filter(|(_, f)| f.entry.as_ref().is_some_and(|e| e.stage == IrStage::Compute));
        if entries.next().map(|(i, _)| i) != Some(entry as usize) || entries.next().is_some() {
            return compile(ir)
        }
        let workgroup = ir.workgroup;
        let bytes = cache().compile_or_lookup(output, ir, types, |_, ir, _| compile(ir)?.encode().map_err(e))?;
        let binary = NvKernelBinary::decode(&bytes).map_err(e)?;
        if binary.desc.workgroup == workgroup { return Ok(binary) }
        compile(ir)
    }

    /// Use the returned layout to pack parameters and load the kernel once per context.
    #[no_mangle]
    pub fn mkp_nv_compute_compile(output: &ShaderOutput, ir: &mut IrModule, entry: FuncId, types: &dyn ShaderTypes)
        -> Result<(NativeKernel, ComputeLayout), String> {
        // The SASS cache keeps every compiled kernel for the process.
        let _kept = relax_compiler::zone_alloc::kept();
        let layout = compute_target_layout(ir, ComputeTarget::Ptx)?;
        let bin = binary(output, ir, entry, types)?;
        Ok((NvIsaBackend.native_kernel(&bin.desc, Arc::from(bin.code_bytes)), layout))
    }
}

#[cfg(feature = "gpu-pci")]
impl makepad_os_relax_host::display_mgr::NvDisplayAccess for &'static NvAdapter {
    type Transport = PalNvTransport;

    fn with_device<R>(&mut self, f: impl FnOnce(&mut NvDevice<'_, PalNvTransport>) -> R) -> Option<R> {
        let mut guard = self.state.try_lock().ok()?;
        let st = guard.as_mut()?;
        if st.screen.is_some() { return None }
        Some(f(&mut st.dev))
    }
}

#[cfg(feature = "gpu-pci")]
pub(crate) fn attach_primary_display(displays: &mut makepad_os_relax_host::display_mgr::DisplayManager) {
    let adapter = primary_nv();
    let Some(gpu) = crate::GPU_REGISTRY.get().and_then(|r| r.primary_nvidia()) else { return };
    if !gpu.identity.owns_gop_fb { return }
    let mode = {
        let Ok(guard) = adapter.state.try_lock() else { return };
        let Some(st) = guard.as_ref() else { return };
        let fb = &st.pal.fb;
        if st.screen.is_some() || fb.width == 0 || fb.height == 0 { return }
        makepad_os_nv::FirmwareMode { w: fb.width, h: fb.height, format: st.screen_format() }
    };
    displays.add_driver(makepad_os_relax_host::display_mgr::NvDisplayDriver::new(adapter.id, mode, adapter));
    displays.reconcile();
}

fn with_bridge<R>(f: impl FnOnce(&mut GpuBridgeState) -> Result<R, String>) -> Result<R, String> {
    let mut guard = bridge();
    let st = guard.as_mut().ok_or("the GPU bridge is not up")?;
    f(st)
}

#[cfg(feature = "selftest")]
fn errno(what: &'static str) -> impl Fn(i32) -> String {
    move |errno| format!("{what}: errno {errno}")
}

pub(crate) fn nv_errno(err: NvError) -> i32 {
    match err {
        NvError::InvalidArg(_) => -EINVAL,
        NvError::Mmu(_) => -EFAULT,
        NvError::VramOutOfMemory | NvError::DmaOutOfMemory => -ENOMEM,
        NvError::GspTimeout(_) => -ETIMEDOUT_I32,
        _ => -EIO,
    }
}

/// `bytes` in whole quota grains; None when that does not fit a u64 (a request no quota holds).
#[cfg(feature = "selftest")]
fn grain(bytes: u64) -> Option<u64> {
    bytes.checked_next_multiple_of(QUOTA_GRAIN)
}

/// `w x h` at `(x, y)` lies on the screen, which the image can write.
#[cfg(any(feature = "selftest", feature = "cpu-gop"))]
fn fb_rect_ok(pal: &KernelPalTable, x: u32, y: u32, w: u32, h: u32) -> bool {
    let fb = &pal.fb;
    fb.present == 1
        && fb.bpp == 32
        && pal.fb_va != 0
        && PixelFormat::from_u32(fb.format) != PixelFormat::Unknown
        && fb.stride_pixels >= fb.width
        && u64::from(fb.stride_pixels) * u64::from(fb.height) * 4 <= fb.size
        && w > 0
        && h > 0
        && u64::from(x) + u64::from(w) <= u64::from(fb.width)
        && u64::from(y) + u64::from(h) <= u64::from(fb.height)
}

#[cfg(feature = "selftest")]
fn fb_pixel(pal: &KernelPalTable, x: u32, y: u32) -> u32 {
    let at = pal.fb_va + (u64::from(y) * u64::from(pal.fb.stride_pixels) + u64::from(x)) * 4;
    unsafe { (at as *const u32).read_volatile() }
}

impl GpuBridgeState {
    fn note_eperm(&mut self) {
        #[cfg(feature = "selftest")]
        { self.refused_eperm += 1; }
    }

    fn note_enomem(&mut self) {
        #[cfg(feature = "selftest")]
        { self.refused_enomem += 1; }
    }

    fn new(pal: &'static KernelPalTable, dev: NvDevice<'static, PalNvTransport>) -> Self {
        let hal_start_free = dev.free_vram_bytes();
        GpuBridgeState {
            pal,
            boosts: (dev.info().boot_mode == makepad_os_nv::GspBootMode::BlackwellFmc
                && pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0).then(BoostJob::worker),
            dev,
            continuing: None,
            #[cfg(feature = "cpu-gop")]
            gop_pixels: Vec::new(),
            allocs: BTreeMap::new(),
            #[cfg(feature = "selftest")]
            pipes: BTreeMap::new(),
            swaps: BTreeMap::new(),
            next_handle: 1,
            hal_sessions: BTreeMap::new(),
            hal_allocs: BTreeMap::new(),
            retire: RetireQueue::default(),
            hal_start_free,
            #[cfg(feature = "selftest")]
            quota: GPU_DOMAIN_QUOTA,
            #[cfg(feature = "selftest")]
            staging: None,
            #[cfg(feature = "selftest")]
            refused_eperm: 0,
            #[cfg(feature = "selftest")]
            refused_enomem: 0,
            #[cfg(feature = "selftest")]
            compositor: None,
            screen: None,
            output_step: Default::default(),
            mode_change: Default::default(),
            nvenc_sess: None,
            domains: BTreeMap::new(),
            #[cfg(feature = "selftest")]
            raw_calls: BTreeMap::new(),
            #[cfg(feature = "selftest")]
            pending_dma: BTreeMap::new(),
            quarantined_vram: Vec::new(),
            #[cfg(feature = "selftest")]
            unready_reads: 0,
        }
    }

    /// `owner`'s channel, made on its first buffer or kernel; `-EFAULT` once it faulted.
    fn ensure_domain(&mut self, owner: u64) -> Result<DomainChannelId, i32> {
        if let Some(ctx) = self.domains.get(&owner) {
            return if ctx.fault_va.is_some() { Err(-EFAULT) } else { Ok(ctx.ch) };
        }
        let ch = self.dev.create_domain_channel().map_err(nv_errno)?;
        self.domains.insert(owner, DomainCtx {
            ch,
            last_fence: 0,
            #[cfg(feature = "selftest")]
            transfer_fence: 0,
            fault_va: None,
        });
        Ok(ch)
    }

    /// Takes the device's events and records `owner`'s fault (logged once): where its channel
    /// stopped, if it did.
    fn domain_fault(&mut self, owner: u64) -> Option<u64> {
        let _ = self.dev.poll_events();
        let shared = self.dev.shared_graphics_queue();
        let ctx = self.domains.get_mut(&owner)?;
        if ctx.fault_va.is_none() {
            if let Some(va) = self.dev.domain_fault_va(ctx.ch) {
                ctx.fault_va = Some(va);
                if shared {
                    console(&format!("domain {owner:#x} stopped: the GPU queue it shares with every other domain faulted"));
                } else {
                    let chid = self.dev.domain_chid(ctx.ch).unwrap_or(u32::MAX);
                    console(&format!("domain {owner:#x} chid={chid} GPU MMU fault at {va:#x} (isolated)"));
                }
            }
        }
        ctx.fault_va
    }

    /// Waits until `owner`'s channel has done everything it was given (at once for a channel
    /// that stopped on a fault: it touches no memory any more).
    #[cfg(feature = "selftest")]
    fn drain_domain(&mut self, owner: u64) -> Result<(), NvError> {
        let Some(ch) = self.domains.get(&owner).map(|c| c.ch) else { return Ok(()) };
        if self.domain_fault(owner).is_some() {
            return Ok(());
        }
        match self.dev.drain_domain_channel(ch) {
            Err(NvError::Mmu(_)) => {
                self.domain_fault(owner);
                Ok(())
            }
            r => r,
        }
    }

    #[cfg(feature = "selftest")]
    fn release_domain(&mut self, owner: u64) -> bool {
        let Some(ctx) = self.domains.remove(&owner) else { return true };
        match self.dev.release_domain_channel(ctx.ch) {
            Ok(()) => true,
            Err(err) => {
                console(&format!("domain {owner:#x}: RM did not free its GPU channel: {err}"));
                false
            }
        }
    }

    fn handle(&mut self) -> u32 {
        let mut h = self.next_handle;
        let used = |st: &Self, h: u32| {
            let has_pipe = {
                #[cfg(feature = "selftest")]
                { st.pipes.contains_key(&h) }
                #[cfg(not(feature = "selftest"))]
                { false }
            };
            st.allocs.contains_key(&h) || st.hal_allocs.contains_key(&h) || has_pipe || st.swaps.contains_key(&h)
        };
        while h == 0 || used(self, h) {
            h = h.wrapping_add(1);
        }
        self.next_handle = h.wrapping_add(1);
        h
    }

    /// VRAM `owner` holds: its buffers and its kernels' code.
    #[cfg(feature = "selftest")]
    fn domain_bytes(&self, owner: u64) -> u64 {
        let buffers: u64 = self.allocs.values().filter(|a| a.owner == owner).map(|a| a.len).sum();
        let code = self.pipes.values().filter(|p| p.owner == owner).fold(0u64, |n, p| n.saturating_add(grain(p.kernel.code_len as u64).unwrap_or(u64::MAX)));
        buffers.saturating_add(code)
    }

    #[cfg(feature = "selftest")]
    fn charge(&mut self, owner: u64, bytes: u64) -> Result<(), i32> {
        if self.domain_bytes(owner).saturating_add(bytes) > self.quota {
            self.note_enomem();
            return Err(-ENOMEM);
        }
        Ok(())
    }

    fn owned_alloc(&mut self, owner: u64, handle: u32) -> Result<(GpuPtr, u64), i32> {
        match self.allocs.get(&handle) {
            None => Err(-ENOENT),
            Some(a) if a.owner != owner => {
                self.note_eperm();
                Err(-EPERM)
            }
            Some(a) => Ok((a.ptr, a.len)),
        }
    }

    #[cfg(feature = "selftest")]
    fn owned_pipe(&mut self, owner: u64, handle: u32) -> Result<(), i32> {
        match self.pipes.get(&handle) {
            None => Err(-ENOENT),
            Some(p) if p.owner != owner => {
                self.note_eperm();
                Err(-EPERM)
            }
            Some(_) => Ok(()),
        }
    }

    /// A zeroed VRAM buffer of `bytes` (in quota grains) for `owner`: no domain reads what
    /// another left behind.
    #[cfg(feature = "selftest")]
    fn alloc(&mut self, owner: u64, bytes: u64, align: u64, kind: AllocKind) -> Result<(u32, GpuPtr), i32> {
        if bytes == 0 || !align.is_power_of_two() {
            return Err(-EINVAL);
        }
        let Some(len) = grain(bytes) else {
            self.note_enomem();
            return Err(-ENOMEM);
        };
        self.charge(owner, len)?;
        let ch = self.ensure_domain(owner)?;
        let ptr = kind.allocate(&mut self.dev, len, align.max(QUOTA_GRAIN)).map_err(nv_errno)?;
        let zeroed = u32::try_from(len / 4).map_err(|_| -EINVAL).and_then(|words| self.dev.memset32(ptr, 0, words).map_err(nv_errno));
        let waited = zeroed.and_then(|f| {
            let t = self.dev.config().rpc_timeout_ms;
            self.dev.wait_fence(f, t).map_err(nv_errno)
        });
        // Mapped writable into the domain's own address space only.
        let mapped = waited.and_then(|()| self.dev.map_domain_vram(ch, ptr, len, true).map_err(nv_errno));
        if let Err(errno) = mapped {
            let _ = self.dev.free_vram(ptr);
            return Err(errno);
        }
        let handle = self.handle();
        self.allocs.insert(handle, DomainAlloc { owner, ptr, len });
        Ok((handle, ptr))
    }

    #[cfg(feature = "selftest")]
    fn free(&mut self, owner: u64, handle: u32) -> Result<(), i32> {
        self.owned_alloc(owner, handle)?;
        // The GPU may still use it: the domain's work and channel 0's finish first.
        self.drain_domain(owner).and_then(|()| self.dev.drain()).map_err(nv_errno)?;
        let a = self.allocs.remove(&handle).ok_or(-ENOENT)?;
        self.free_unlinked(a)
    }

    #[cfg(feature = "selftest")]
    fn free_unlinked(&mut self, a: DomainAlloc) -> Result<(), i32> {
        self.forget_graph_reading(a.ptr);
        let unmapped = match self.domains.get(&a.owner) {
            Some(ctx) => self.dev.unmap_domain_vram(ctx.ch, a.ptr, a.len).map_err(nv_errno),
            None => Ok(()),
        };
        if let Err(errno) = unmapped {
            self.quarantined_vram.push((a.ptr, a.len));
            return Err(errno);
        }
        self.dev.free_vram(a.ptr).map_err(nv_errno)
    }

    /// One grid of `owner`'s kernel. `values` holds one value per parameter slot, in the
    /// container's slot order; a buffer slot must point into one of `owner`'s buffers.
    #[cfg(feature = "selftest")]
    fn dispatch(&mut self, owner: u64, handle: u32, grid: [u32; 3], values: &[u64]) -> Result<u64, i32> {
        self.owned_pipe(owner, handle)?;
        if grid.contains(&0) {
            return Err(-EINVAL);
        }
        let pipe = self.pipes.get(&handle).ok_or(-ENOENT)?;
        if values.len() != pipe.slots.len() {
            return Err(-EINVAL);
        }
        let mut block = vec![0u8; pipe.param_size as usize];
        for (slot, &value) in pipe.slots.iter().zip(values) {
            if slot.kind != ParamSlotKind::ParamScalar {
                let inside = self.allocs.values().any(|a| a.owner == owner && value >= a.ptr.0 && value - a.ptr.0 < a.len);
                if !inside {
                    self.note_eperm();
                    return Err(-EPERM);
                }
            }
            let at = slot.offset as usize;
            let dst = block.get_mut(at..at + slot.size as usize).ok_or(-EINVAL)?;
            match slot.size {
                8 => dst.copy_from_slice(&value.to_le_bytes()),
                4 => dst.copy_from_slice(&(value as u32).to_le_bytes()),
                _ => return Err(-EINVAL),
            }
        }
        let kernel = pipe.kernel.clone();
        // On the domain's own channel: what its page tables do not map, it cannot reach.
        if self.domain_fault(owner).is_some() {
            return Err(-EFAULT);
        }
        let ch = self.ensure_domain(owner)?;
        let fence = self.dev.launch_kernel_on(ch, &kernel, grid, &block).map_err(nv_errno)?;
        if let Some(ctx) = self.domains.get_mut(&owner) {
            ctx.last_fence = fence;
        }
        Ok(fence)
    }

    /// Whether `owner`'s `fence` is done: `-EFAULT` once its channel stopped on a fault,
    /// `-EINVAL` for a fence it was never given.
    #[cfg(feature = "selftest")]
    fn domain_fence_done(&mut self, owner: u64, fence: u64) -> Result<bool, i32> {
        let (ch, last) = self.domains.get(&owner).map(|c| (c.ch, c.last_fence)).ok_or(-EINVAL)?;
        if fence > last {
            return Err(-EINVAL);
        }
        if self.domain_fault(owner).is_some() {
            return Err(-EFAULT);
        }
        Ok(self.dev.domain_completed_fence(ch).map_err(nv_errno)? >= fence)
    }

    /// Takes every buffer and kernel `owner` holds, and its channel; returns how many buffers
    /// and kernels. Their VRAM goes back to the heap once the channel is gone; if RM refused to
    /// free the channel it goes into `quarantined_vram` instead, for no one to get again.
    #[cfg(feature = "selftest")]
    fn reclaim(&mut self, owner: u64) -> (usize, usize) {
        // A fault it stopped on is recorded (and logged) before its channel goes.
        self.domain_fault(owner);
        // The channel first, with the one wait its work gets: it unmaps everything the domain's
        // address space still maps.
        let _ = self.drain_domain(owner);
        let stopped = self.release_domain(owner);
        // Channel 0 may still read the domain's buffers (the compositor's blits).
        let kernel_safe = match self.dev.drain() {
            Ok(()) => true,
            Err(err) => {
                console(&format!("reclaim {owner:#x}: channel 0 did not drain: {err}"));
                self.dev.fault_va().is_some()
            }
        };
        self.reclaim_blocks(owner, stopped, kernel_safe)
    }

    #[cfg(feature = "selftest")]
    fn release_pending_dma(&mut self, owner: u64) -> Result<(), i32> {
        if let Some(dma) = self.pending_dma.remove(&owner) {
            if self.dev.completed_fence() >= dma.fence || self.dev.fault_va().is_some() {
                if let Some(id) = dma.staging { self.dev.release_pinned(id).map_err(nv_errno)?; }
                if let Some((ptr, _)) = dma.unpublished { self.dev.free_vram(ptr).map_err(nv_errno)?; }
            } else {
                self.quarantined_vram.extend(dma.unpublished);
                console("raw DMA did not retire; its memory stays with the device until shutdown");
            }
        }
        Ok(())
    }

    #[cfg(feature = "selftest")]
    fn reclaim_blocks(&mut self, owner: u64, stopped: bool, kernel_safe: bool) -> (usize, usize) {
        if let Err(errno) = self.release_pending_dma(owner) {
            console(&format!("reclaim {owner:#x}: DMA cleanup failed ({errno})"));
        }
        // Its swap chains go; their targets are buffers of its like any other.
        self.swaps.retain(|_, s| s.owner != owner);
        let allocs: Vec<u32> = self.allocs.iter().filter(|(_, a)| a.owner == owner).map(|(&h, _)| h).collect();
        let pipes: Vec<u32> = self.pipes.iter().filter(|(_, p)| p.owner == owner).map(|(&h, _)| h).collect();
        let (blocks, mut bytes) = (self.quarantined_vram.len(), 0u64);
        for h in &allocs {
            if let Some(a) = self.allocs.remove(h) {
                #[cfg(feature = "selftest")]
                self.forget_graph_reading(a.ptr);
                if !stopped || !kernel_safe {
                    self.quarantined_vram.push((a.ptr, a.len));
                    bytes += a.len;
                } else if let Err(err) = self.dev.free_vram(a.ptr) {
                    console(&format!("reclaim {owner:#x}: buffer {h}: {err}"));
                }
            }
        }
        for h in &pipes {
            if let Some(p) = self.pipes.remove(h) {
                if !stopped {
                    // The unreleased channel may still fetch this code.
                    let len = grain(p.kernel.code_len as u64).unwrap_or(u64::MAX);
                    self.quarantined_vram.push((p.kernel.program_va, len));
                    bytes = bytes.saturating_add(len);
                } else if let Err(err) = self.dev.free_kernel(p.kernel) {
                    console(&format!("reclaim {owner:#x}: kernel {h}: {err}"));
                }
            }
        }
        if !stopped {
            console(&format!("reclaim {owner:#x}: its GPU channel may still run: {} VRAM blocks ({bytes} bytes) quarantined until the device shuts down", self.quarantined_vram.len() - blocks));
        }
        (allocs.len(), pipes.len())
    }

    /// The window manager's compositor, everything the domains still hold, the staging buffer,
    /// then the device.
    #[cfg(feature = "selftest")]
    fn shutdown(mut self) -> Result<(), String> {
        let screen = ScreenDevice::Owned(&mut self).close().map_err(e);
        let nvenc = match self.nvenc_sess.take() {
            Some(sess) => self.dev.destroy_nvenc_session(sess).map_err(e),
            None => Ok(()),
        };
        let composed = self.shutdown_compositor();
        for owner in self.hal_sessions.keys().copied().collect::<Vec<_>>() {
            if let Err(err) = self.release_hal_session(owner) {
                console(&format!("shutdown: HAL session {owner:#x}: {err}"));
            }
        }
        self.advance_fences();
        self.reclaim_all();
        let staged = match self.staging.take() {
            Some(s) => self.dev.free_pinned(s.id).map_err(e),
            None => Ok(()),
        };
        if !self.quarantined_vram.is_empty() {
            let bytes = self.quarantined_vram.iter().fold(0u64, |n, q| n.saturating_add(q.1));
            console(&format!("shutdown: {} quarantined VRAM blocks ({bytes} bytes, the first at {:#x}) go with the device", self.quarantined_vram.len(), self.quarantined_vram[0].0 .0));
        }
        // The device goes down whatever failed before: its shutdown halts the GSP, and only
        // then is the quarantined VRAM (it goes with the heap) no channel's to write.
        let down = self.dev.shutdown().map_err(e);
        screen.and(nvenc).and(composed).and(staged).and(down)
    }

    /// Reclaims every domain that still holds a buffer, a kernel or a channel; returns how many
    /// buffers and kernels they held.
    #[cfg(feature = "selftest")]
    fn reclaim_all(&mut self) -> usize {
        let owners: BTreeSet<u64> = self.allocs.values().map(|a| a.owner).chain(self.pipes.values().map(|p| p.owner)).chain(self.domains.keys().copied()).collect();
        let mut held = 0;
        for owner in owners {
            let (a, p) = self.reclaim(owner);
            if a + p > 0 {
                console(&format!("shutdown: domain {owner:#x} still held {a} buffers and {p} kernels"));
            }
            held += a + p;
        }
        held
    }
}

// =============================================================================================
// Slice 6A: swap chains, and the 3D methods of a domain
// =============================================================================================

impl GpuBridgeState {
    /// The colour format the screen takes as it is.
    fn screen_format(&self) -> SurfaceFormat {
        if PixelFormat::from_u32(self.pal.fb.format) == PixelFormat::Rgbx8888 {
            SurfaceFormat::Rgba8
        } else {
            SurfaceFormat::Bgra8
        }
    }

    fn owned_swap(&mut self, owner: u64, handle: u32) -> Result<(), i32> {
        match self.swaps.get(&handle) {
            None => Err(-ENOENT),
            Some(s) if s.owner != owner => {
                self.note_eperm();
                Err(-EPERM)
            }
            Some(_) => Ok(()),
        }
    }

    /// A swap chain of `w x h` for `owner`, in the screen's format: three zeroed targets charged
    /// to its quota and mapped in its address space only, and a 3D object on its channel (made
    /// here when it has none).
    #[cfg(feature = "selftest")]
    fn swap_create(&mut self, owner: u64, w: u32, h: u32) -> Result<u32, i32> {
        if w == 0 || h == 0 || w > MAX_SURFACE_DIM || h > MAX_SURFACE_DIM {
            return Err(-EINVAL);
        }
        let format = self.screen_format();
        let bytes = Surface3d::blocklinear_bytes(w, h, format);
        let mut blocks = Vec::with_capacity(SWAP_BUFS);
        let ready = (|| {
            for _ in 0..SWAP_BUFS {
                blocks.push(self.alloc(owner, bytes, 4096, AllocKind::Image)?);
            }
            let surface = |i: usize| Surface3d::color_blocklinear(blocks[i].1, w, h, format).map_err(nv_errno);
            let chain = SwapChain::from_buffers([surface(0)?, surface(1)?, surface(2)?]).map_err(nv_errno)?;
            let ch = self.ensure_domain(owner)?;
            self.dev.ensure_domain_3d(ch).map_err(nv_errno)?;
            Ok(chain)
        })();
        match ready {
            Ok(chain) => {
                let handle = self.handle();
                let bufs = std::array::from_fn(|i| blocks[i].0);
                self.swaps.insert(handle, DomainSwap { owner, chain, bufs });
                Ok(handle)
            }
            Err(errno) => {
                for (h, _) in blocks { let _ = self.free(owner, h); }
                Err(errno)
            }
        }
    }

    /// Frees the swap targets after the domain's and channel 0's work on them.
    #[cfg(feature = "selftest")]
    fn swap_destroy(&mut self, owner: u64, handle: u32) -> Result<(), i32> {
        self.owned_swap(owner, handle)?;
        let swap = self.swaps.remove(&handle).ok_or(-ENOENT)?;
        swap.bufs.into_iter().fold(Ok(()), |result, h| result.and(self.free(owner, h)))
    }

    /// The target `owner` draws its next frame into. None when it has to skip this frame: its
    /// last one is still rendering, or channel 0 still reads that buffer. Never waits.
    pub(crate) fn swap_acquire(&mut self, owner: u64, handle: u32) -> Result<Option<Surface3d>, i32> {
        self.owned_swap(owner, handle)?;
        let ch = self.ensure_domain(owner)?;
        if self.domain_fault(owner).is_some() {
            return Err(-EFAULT);
        }
        let (render_done, reader_done) = (self.dev.domain_completed_fence(ch).map_err(nv_errno)?, self.dev.completed_fence());
        // Native scanout defers the presenter while a flip is pending. Reclaim
        // superseded renders even then, before looking for a back buffer.
        if self.screen_window_owner() == Some(owner) {
            self.discard_superseded(ch, render_done).map_err(nv_errno)?;
        }
        let swap = self.swaps.get_mut(&handle).ok_or(-ENOENT)?;
        swap.chain.poll(render_done);
        #[cfg(feature = "selftest")]
        if !self.hal_sessions.contains_key(&owner) {
            // The raw compositor gate exercises a strict ring and its reader fences.
            return Ok(swap.chain.acquire_back(reader_done).copied());
        }
        Ok(swap.chain.acquire_available(reader_done, |i| {
            self.hal_allocs.get(&swap.bufs[i]).is_some_and(|a| a.owned && !a.display_held && !a.reading && a.kernel_fence <= reader_done && !a.quarantined)
        }).copied())
    }

    /// 3D methods of `owner`, on its own channel: they reach only what its address space
    /// maps. Returns the fence. Waits only when its 3D ring wraps before the GPU is done with
    /// what the ring holds.
    #[cfg(feature = "selftest")]
    fn submit_3d(&mut self, owner: u64, methods: &PushBuf) -> Result<u64, i32> {
        let ch = self.ensure_domain(owner)?;
        let f = self.dev.submit_3d_on(ch, methods).map_err(nv_errno)?;
        if let Some(ctx) = self.domains.get_mut(&owner) {
            ctx.last_fence = ctx.last_fence.max(f);
        }
        Ok(f)
    }

    /// The frame drawn into the acquired target completes at `fence`. False: an earlier frame
    /// is still pending, so this one is skipped; the caller goes on to its next and nothing
    /// here waits.
    pub(crate) fn swap_commit(&mut self, owner: u64, handle: u32, fence: u64) -> Result<bool, i32> {
        self.owned_swap(owner, handle)?;
        let swap = self.swaps.get_mut(&handle).ok_or(-ENOENT)?;
        Ok(swap.chain.commit(fence).is_ok())
    }

}

// The raw guest present call and the firmware presenter both write packed GOP rows.
// Never hold this mutex while waiting for the GPU or while taking GPU_BRIDGE.
static GOP_PIXEL_WRITER: Mutex<()> = Mutex::new(());

/// Serialize boot splash writes with presenter snapshots and firmware framebuffer writes.
/// This leaf lock must never span a GPU wait or acquisition of GPU_BRIDGE.
pub(crate) fn with_gop_pixel_writer<R>(f: impl FnOnce() -> R) -> R {
    let _writer = GOP_PIXEL_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

#[cfg(feature = "selftest")]
#[derive(Clone, Copy)]
enum PresentSource {
    Buffer { owner: u64, handle: u32, pitch: u32, w: u32, h: u32 },
    Swap(u32),
    Image(Surface3d),
    // A diagnostic owns this allocation until its present returns.
    Gate { ptr: GpuPtr, pitch: u32, w: u32, h: u32 },
}

#[cfg(feature = "selftest")]
enum PresentStep {
    NoFront,
    Wait(Option<DomainChannelId>, u64),
    Copy { staging: PinnedInfo, pages: Arc<makepad_os_nv::GpuBuf<'static, PalNvTransport>>, fence: u64, w: u32, h: u32 },
}

#[cfg(feature = "selftest")]
impl GpuBridgeState {
    fn return_present_staging(&mut self, staging: PinnedInfo) -> Result<(), NvError> {
        if self.staging.is_none_or(|old| old.len < staging.len) {
            if let Some(old) = self.staging.replace(staging) { self.dev.release_pinned(old.id)?; }
        } else {
            self.dev.release_pinned(staging.id)?;
        }
        Ok(())
    }

    /// Validate the source again on each retry. Selection, submission and marking the
    /// swap reader happen under the same lock, so no renderer or free can slip between.
    fn issue_present(&mut self, source: PresentSource, x: u32, y: u32) -> Result<PresentStep, i32> {
        let (ptr, pitch, w, h, image) = match source {
            PresentSource::Buffer { owner, handle, pitch, w, h } => {
                let (ptr, len) = self.owned_alloc(owner, handle)?;
                let row = u64::from(w) * 4;
                let span = h.checked_sub(1).and_then(|n| (u64::from(n) * u64::from(pitch)).checked_add(row));
                if row > u64::from(pitch) || span.is_none_or(|n| n > len) { return Err(-EINVAL); }
                let ch = self.domains.get(&owner).ok_or(-ENOENT)?.ch;
                let f = self.dev.domain_last_fence(ch).ok_or(-ENOENT)?;
                if self.dev.domain_completed_fence(ch).map_err(nv_errno)? < f && self.domain_fault(owner).is_none() {
                    return Ok(PresentStep::Wait(Some(ch), f));
                }
                (ptr, pitch, w, h, None)
            }
            PresentSource::Swap(h) => {
                let s = self.swaps.get_mut(&h).ok_or(-ENOENT)?;
                let ch = self.domains.get(&s.owner).ok_or(-ENOENT)?.ch;
                s.chain.poll(self.dev.domain_completed_fence(ch).map_err(nv_errno)?);
                let Some(front) = s.chain.front() else { return Ok(PresentStep::NoFront) };
                (front.ptr, front.pitch, front.w, front.h, Some(*front))
            }
            PresentSource::Image(s) => (s.ptr, s.pitch, s.w, s.h, Some(s)),
            PresentSource::Gate { ptr, pitch, w, h } => (ptr, pitch, w, h, None),
        };
        if !fb_rect_ok(self.pal, x, y, w, h) { return Err(-EINVAL); }
        let row = w.checked_mul(4).ok_or(-EINVAL)?;
        let bytes = row as usize * h as usize;
        let staging = match self.staging.take() {
            Some(s) if s.len >= bytes => s,
            old => {
                if let Some(s) = old { self.dev.release_pinned(s.id).map_err(nv_errno)?; }
                self.dev.alloc_pinned(bytes, 0).map_err(nv_errno)?
            }
        };
        let submission = (|| {
            let pages = self.dev.screen_readback(staging.id)?;
            let mut pb = PushBuf::new();
            if let Some(image) = image {
                ce::ce_copy_bl_to_pitch(&mut pb, ce::BlockLinearCopy::image(&image, staging.gpu_va.0, row)?);
            } else {
                ce::ce_copy_2d(&mut pb, ptr.0, pitch, staging.gpu_va.0, row, row, h)?;
            }
            let f = self.dev.try_kernel_copy(pb)?;
            Ok::<_, NvError>((pages, f))
        })();
        match submission {
            Ok((pages, Some(fence))) => {
                match source {
                    PresentSource::Swap(handle) => self.swaps.get_mut(&handle).unwrap().chain.mark_read(fence),
                    PresentSource::Buffer { owner, .. } => self.domains.get_mut(&owner).unwrap().transfer_fence = fence,
                    PresentSource::Gate { .. } | PresentSource::Image(_) => {}
                }
                Ok(PresentStep::Copy { staging, pages, fence, w, h })
            }
            other => {
                self.return_present_staging(staging).map_err(nv_errno)?;
                other.map(|_| PresentStep::Wait(None, self.dev.last_fence())).map_err(nv_errno)
            }
        }
    }
}

#[cfg(feature = "selftest")]
fn present_region(source: PresentSource, x: u32, y: u32) -> Result<bool, i32> {
    let (pal, staging, pages, fence_value, w, h) = loop {
        let (pal, step) = {
            let mut guard = bridge();
            let st = guard.as_mut().ok_or(-ENODEV)?;
            let before = st.dev.fence_waits();
            let step = st.issue_present(source, x, y);
            WAITS_UNDER_BRIDGE.fetch_add(st.dev.fence_waits() - before, Ordering::Relaxed);
            (st.pal, step?)
        };
        match step {
            PresentStep::NoFront => return Ok(false),
            PresentStep::Wait(ch, f) => ScreenDevice::Published.wait(ch, f).map_err(nv_errno)?,
            PresentStep::Copy { staging, pages, fence, w, h } => break (pal, staging, pages, fence, w, h),
        }
    };
    let waited = ScreenDevice::Published.wait(None, fence_value);
    let shown = waited.and_then(|()| {
        let _writer = GOP_PIXEL_WRITER.lock().unwrap_or_else(|e| e.into_inner());
        let row_bytes = w as usize * 4;
        for r in 0..h as usize {
            let dst = pal.fb_va as usize + 4 * ((y as usize + r) * pal.fb.stride_pixels as usize + x as usize);
            let row = unsafe { std::slice::from_raw_parts_mut(dst as *mut u8, row_bytes) };
            pages.buf.read(r * row_bytes, row)?;
        }
        fence(Ordering::SeqCst);
        #[cfg(feature = "selftest")]
        crate::wm_bridge::mirror_gop_if_active();
        Ok(())
    });
    let mut guard = bridge();
    if let Some(st) = guard.as_mut() {
        // A reboot may already have reused the numeric pinned id in another device.
        if st.dev.screen_readback(staging.id).is_ok_and(|p| Arc::ptr_eq(&p, &pages))
            && (st.dev.completed_fence() >= fence_value || st.dev.fault_va().is_some()) {
            st.return_present_staging(staging).map_err(nv_errno)?;
        }
        // An unreached fence keeps its destination pinned until shutdown.
    }
    shown.map(|()| true).map_err(nv_errno)
}

#[cfg(feature = "selftest")]
fn present_swap(handle: u32, x: u32, y: u32) -> Result<bool, String> {
    present_region(PresentSource::Swap(handle), x, y).map_err(errno("presenting a swap chain"))
}

#[cfg(feature = "selftest")]
fn present_gate(ptr: GpuPtr, pitch: u32, x: u32, y: u32, w: u32, h: u32) -> Result<(), String> {
    let strip = (PRESENT_STRIP_BYTES / (w as usize * 4)).max(1) as u32;
    for start in (0..h).step_by(strip as usize) {
        let source = PresentSource::Gate { ptr: GpuPtr(ptr.0 + u64::from(start) * u64::from(pitch)), pitch, w, h: (h - start).min(strip) };
        present_region(source, x, y + start).map_err(errno("presenting a diagnostic surface"))?;
    }
    Ok(())
}

/// A diagnostic's direct target can still be a CE source when its present timed out.
#[cfg(feature = "selftest")]
fn release_gate_target(st: &mut GpuBridgeState, ptr: GpuPtr, len: u64) -> Result<(), String> {
    if st.dev.completed_fence() < st.dev.last_fence() && st.dev.fault_va().is_none() {
        st.quarantined_vram.push((ptr, len));
        return Ok(());
    }
    st.dev.free_vram(ptr).map_err(e)
}

/// A trusted screen producer retries on its next frame if the bridge is occupied. Polling
/// here serves the display even on a tick where the producer has nothing to submit.
#[cfg(feature = "selftest")]
pub(crate) fn try_screen_frame<R>(
    action: impl FnOnce(&mut ScreenPresenter, &mut NvDevice<'_, PalNvTransport>) -> Result<Option<R>, NvError>,
) -> Result<Option<R>, NvError> {
    let Some(mut guard) = try_bridge() else { return Ok(None) };
    let st = guard.as_mut().ok_or(NvError::NoDevice)?;
    let before = st.dev.fence_waits();
    let mut gop_work = None;
    let result = (|| {
        let screen = st.screen.as_ref().ok_or(NvError::NoDevice)?;
        if Arc::strong_count(&screen.gop_writer) != 1 { return Ok(None) }
        st.poll_presenter()?;
        let screen = st.screen.as_mut().ok_or(NvError::NoDevice)?;
        if screen.gop_ready {
            let pages = st.dev.screen_readback(screen.staging.ok_or(NvError::NoDevice)?.id)?;
            gop_work = Some((screen.gop_writer.clone(), pages, FirmwarePresenter(st.pal)));
            screen.gop_ready = false;
            return Ok(None);
        }
        action(screen, &mut st.dev)
    })();
    WAITS_UNDER_BRIDGE.fetch_add(st.dev.fence_waits() - before, Ordering::Relaxed);
    if let Some((writer, pages, gop)) = gop_work {
        let _writer = writer.lock().unwrap_or_else(|e| e.into_inner());
        drop(guard);
        gop.present(|at, row| pages.buf.read(at, row))?;
    }
    result
}

/// Plain GOP output, also available when no GPU channel or VRAM target could be created.
/// Rows are in the boot framebuffer's native packed pixel order and omit its stride padding.
#[cfg(any(feature = "selftest", feature = "cpu-gop"))]
#[derive(Clone, Copy)]
pub(crate) struct FirmwarePresenter(&'static KernelPalTable);

#[cfg(any(feature = "selftest", feature = "cpu-gop"))]
impl FirmwarePresenter {
    pub(crate) fn present(&self, mut write_row: impl FnMut(usize, &mut [u8]) -> Result<(), NvError>) -> Result<(), NvError> {
        let _writer = GOP_PIXEL_WRITER.lock().unwrap_or_else(|e| e.into_inner());
        let pal = self.0;
        let row_bytes = pal.fb.width as usize * 4;
        for y in 0..pal.fb.height as usize {
            let at = pal.fb_va as usize + y * pal.fb.stride_pixels as usize * 4;
            let row = unsafe { std::slice::from_raw_parts_mut(at as *mut u8, row_bytes) };
            write_row(y * row_bytes, row)?;
        }
        fence(Ordering::SeqCst);
        #[cfg(feature = "selftest")]
        crate::wm_bridge::mirror_gop_if_active();
        Ok(())
    }
}

/// Surfaces and retiring scratch buffers carried over from a previous `DirectWindow` owner
/// until the new owner's first display flip actually latches on hardware.
#[derive(Default)]
struct WindowHandoff {
    /// Previously submitted/latched swap allocations (`display_held == true`) from the prior
    /// owner. Released ONLY after `latch_seq` completes (`dev.flip_completed() >= latch_seq`).
    held: Vec<(u32, Surface3d)>,
    /// Display flip sequence of the new owner's first accepted flip (`None` until
    /// `dev.poll_scanout(Some(...))` returns `Some(seq)`).
    latch_seq: Option<u64>,
    /// Prior owner scratch allocations waiting for their origin channel (and `s.copy_fence`)
    /// to finish before `retire_hal_alloc`.
    retiring_scratches: Vec<(u64, u32, DomainChannelId, u64)>,
}

/// A selected full-screen window lends its own completed surfaces to the display.
struct DirectWindow {
    owner: u64,
    window: makepad_hal::Id,
    scratch_handle: u32,
    scratch: Surface3d,
    scratch_acquired: bool,
    scratch_pending: Option<(DomainChannelId, u64)>,
    scratch_copying: bool,
    copying_handle: Option<u32>,
    logged_mismatch: bool,
    frames: VecDeque<WindowFlip>,
    submitted: u64,
    beat_ns: u64,
    last_vblank_ns: Option<u64>,
    /// Present after `transfer_screen_window*` until prior owner buffers & scratches retire.
    handoff: Option<WindowHandoff>,
}

#[derive(Default)]
struct WindowHandback {
    held: Vec<u32>,
    handback_seq: Option<u64>,
    /// Generalized from `Option<...>` to `Vec<...>` so a `deselect_screen_window` occurring
    /// before a prior handoff's scratch retires never overwrites or leaks it.
    retiring_scratches: Vec<(u64, u32, DomainChannelId, u64)>,
}

#[derive(Clone, Copy)]
struct WindowFlip {
    handle: u32,
    channel: DomainChannelId,
    render_fence: u64,
    surface: Surface3d,
    sequence: Option<u64>,
}

fn zero_hal_block(methods: &mut PushBuf, ptr: GpuPtr, len: u64) {
    for offset in (0..len).step_by(makepad_os_nv::ce::CE_MAX_LINE as usize) {
        let bytes = (len - offset).min(u64::from(makepad_os_nv::ce::CE_MAX_LINE));
        makepad_os_nv::ce::ce_memset32(methods, ptr.0 + offset, 0, (bytes / 4) as u32);
    }
}

#[cfg(feature = "selftest")]
pub(crate) fn select_screen_window(owner: u64, window: makepad_hal::Id, beat_ns: u64) -> Result<(), String> {
    let _lifecycle = SCREEN_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    let mut device = ScreenDevice::Published;
    let (ptr, len, mode, ch) = device.section(|st| {
        let mode = st.direct_window_mode()?;
        let len = AllocKind::Image.reserve(mode.byte_len())?;
        let sess = st.hal_sessions.get_mut(&owner)
            .ok_or(NvError::InvalidArg("direct window owner has no open GPU session"))?;
        if len > sess.quota - sess.used { return Err(NvError::VramOutOfMemory) }
        let ptr = st.dev.alloc_surface_vram(len, QUOTA_GRAIN)?;
        sess.used += len;
        Ok((ptr, len, mode, sess.ch))
    }).map_err(e)?;
    let zero = loop {
        let step = device.section(|st| {
            let mut methods = PushBuf::new();
            zero_hal_block(&mut methods, ptr, len);
            Ok((st.dev.try_kernel_copy(methods)?, st.dev.last_fence()))
        });
        match step {
            Ok((Some(f), _)) => break Ok(f),
            Ok((None, busy)) => if let Err(err) = device.wait(None, busy) { break Err(err) },
            Err(err) => break Err(err),
        }
    };
    let zero_issued = zero.as_ref().ok().copied();
    let cleared = zero.and_then(|f| device.wait(None, f).map(|()| f));
    device.section(|st| {
        let setup = cleared.and_then(|zero_fence| {
            st.direct_window_mode()?;
            if st.hal_channel(owner)? != ch { return Err(NvError::InvalidArg("direct window owner closed before selection completed")) }
            let scratch = Surface3d::color_blocklinear(ptr, mode.w, mode.h, mode.format)?;
            st.dev.map_domain_vram(ch, ptr, len, true)?;
            Ok((scratch, zero_fence))
        });
        let (scratch, zero_fence) = match setup {
            Ok(v) => v,
            Err(err) => {
                let can_free = zero_issued.is_none_or(|f| st.dev.completed_fence() >= f || st.dev.fault_va().is_some());
                if can_free {
                    st.dev.free_vram(ptr)?;
                    if let Some(s) = st.hal_sessions.get_mut(&owner).filter(|s| s.ch == ch) { s.used -= len; }
                } else {
                    st.quarantined_vram.push((ptr, len));
                }
                return Err(err);
            }
        };
        let scratch_handle = st.handle();
        st.hal_allocs.insert(scratch_handle, HalAllocation {
            owner, kind: AllocKind::Image, ptr, len, origin: ch, owned: true, mapped: true, reading: false, quarantined: false,
            kernel_fence: zero_fence, display_held: false, readers: BTreeSet::new(),
        });
        st.grant_screen_quota(owner);
        st.screen.as_mut().unwrap().window = Some(DirectWindow {
            owner, window, scratch_handle, scratch, scratch_acquired: false, scratch_pending: None,
            scratch_copying: false, copying_handle: None, logged_mismatch: false,
            frames: VecDeque::with_capacity(SWAP_BUFS), submitted: 0, beat_ns, last_vblank_ns: None, handoff: None,
        });
        Ok(())
    }).map_err(e)
}

/// Locks `SCREEN_LIFECYCLE`, allocates & zeroes `to_owner`'s scratch outside `GPU_BRIDGE`
/// (`WAITS_UNDER_BRIDGE == 0`), then commits via `transfer_screen_window_with_scratch`.
#[allow(dead_code)]
pub(crate) fn transfer_screen_window(
    from_owner: u64,
    to_owner: u64,
    to_window: makepad_hal::Id,
    to_swap: Option<u32>,
    beat_ns: u64,
) -> Result<(), String> {
    let _lifecycle = SCREEN_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    let mut device = ScreenDevice::Published;
    let (ptr, len, mode, ch) = device.section(|st| {
        if from_owner == to_owner {
            return Err(NvError::InvalidArg("direct window transfer requires distinct owners"));
        }
        let mode = st.transfer_window_mode(from_owner)?;
        let len = AllocKind::Image.reserve(mode.byte_len())?;
        let sess = st.hal_sessions.get_mut(&to_owner)
            .ok_or(NvError::InvalidArg("direct window transfer target has no open GPU session"))?;
        if len > sess.quota - sess.used { return Err(NvError::VramOutOfMemory) }
        let ptr = st.dev.alloc_surface_vram(len, QUOTA_GRAIN)?;
        sess.used += len;
        Ok((ptr, len, mode, sess.ch))
    }).map_err(e)?;
    let zero = loop {
        let step = device.section(|st| {
            let mut methods = PushBuf::new();
            zero_hal_block(&mut methods, ptr, len);
            Ok((st.dev.try_kernel_copy(methods)?, st.dev.last_fence()))
        });
        match step {
            Ok((Some(f), _)) => break Ok(f),
            Ok((None, busy)) => if let Err(err) = device.wait(None, busy) { break Err(err) },
            Err(err) => break Err(err),
        }
    };
    let zero_issued = zero.as_ref().ok().copied();
    let cleared = zero.and_then(|f| device.wait(None, f).map(|()| f));
    device.section(|st| {
        let setup = cleared.and_then(|zero_fence| {
            let cur_mode = st.transfer_window_mode(from_owner)?;
            if (cur_mode.w, cur_mode.h, cur_mode.format) != (mode.w, mode.h, mode.format) {
                return Err(NvError::InvalidArg("display mode changed during transfer"));
            }
            if st.hal_channel(to_owner)? != ch {
                return Err(NvError::InvalidArg("direct window transfer target closed before completion"));
            }
            st.dev.map_domain_vram(ch, ptr, len, true)?;
            Ok(zero_fence)
        });
        let zero_fence = match setup {
            Ok(f) => f,
            Err(err) => {
                let can_free = zero_issued.is_none_or(|f| st.dev.completed_fence() >= f || st.dev.fault_va().is_some());
                if can_free {
                    st.dev.free_vram(ptr)?;
                    if let Some(s) = st.hal_sessions.get_mut(&to_owner).filter(|s| s.ch == ch) { s.used -= len; }
                } else {
                    st.quarantined_vram.push((ptr, len));
                }
                return Err(err);
            }
        };
        let scratch_handle = st.handle();
        st.hal_allocs.insert(scratch_handle, HalAllocation {
            owner: to_owner, kind: AllocKind::Image, ptr, len, origin: ch, owned: true, mapped: true, reading: false, quarantined: false,
            kernel_fence: zero_fence, display_held: false, readers: BTreeSet::new(),
        });
        if let Err(err) = st.transfer_screen_window_with_scratch(from_owner, to_owner, to_window, to_swap, scratch_handle, beat_ns) {
            let _ = st.retire_hal_alloc(to_owner, scratch_handle);
            return Err(err);
        }
        Ok(())
    }).map_err(e)
}

#[cfg(feature = "selftest")]
pub(crate) fn window_flip_progress() -> Result<Option<(bool, u64, u64, u64)>, String> {
    try_screen_frame(|s, dev| {
        let submitted = s.window.as_ref().map_or(0, |w| w.submitted);
        Ok(Some((dev.scanout_state() == ScanoutState::Live, submitted, s.front_sent, dev.flip_completed())))
    }).map_err(e)
}

/// The trusted presenter owns the compositor targets. A selected window keeps its own
/// mappings and lends only its completed front to the display engine.
pub(crate) struct ScreenPresenter {
    window: Option<DirectWindow>,
    handback: Option<WindowHandback>,
    chain: SwapChain<SWAP_BUFS>,
    channel: DomainChannelId,
    /// Multiple chain buffers can be display readers if a submitted flip is late. Reserve a
    /// separate render target at startup so fallback never allocates on a frame.
    #[cfg(feature = "selftest")]
    scratch: Surface3d,
    state: ScanoutState,
    firmware_only: bool,
    acquired: Option<Surface3d>,
    reader_done: u64,
    front_sent: u64,
    /// A frame in flight, retained until its render fence completes and its present is issued.
    pending: Option<(Surface3d, u64)>,
    /// Channel zero reads the completed image and writes all fallback destinations in one submission.
    copy_fence: u64,
    staging: Option<PinnedInfo>,
    gop_queued: bool,
    gop_ready: bool,
    #[cfg(feature = "selftest")]
    gop_writer: Arc<Mutex<()>>,
    last_frame: Surface3d,
    copied_bytes: u64,
}

impl ScreenPresenter {
    fn copy_to_gop(staging: Option<PinnedInfo>, methods: &mut PushBuf, image: &Surface3d) -> Result<(), NvError> {
        let dst = staging.ok_or(NvError::InvalidArg("native scanout has no firmware copy buffer"))?;
        let row = image.w * 4;
        if row as usize * image.h as usize > dst.len {
            return Err(NvError::InvalidArg("firmware copy exceeds staging"));
        }
        ce::ce_copy_bl_to_pitch(methods, ce::BlockLinearCopy::image(image, dst.gpu_va.0, row)?);
        Ok(())
    }

    fn update_state(&mut self, state: ScanoutState) {
        if self.state != state {
            console(match state {
                ScanoutState::Unknown => "first display latch late; presenting to GOP and the probe surface",
                ScanoutState::Degraded => "display latch stopped; copying completed frames to the possible scanout surfaces",
                _ => "display latched the selected surface",
            });
            self.state = state;
        }
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn acquire(&mut self) -> Option<Surface3d> {
        if self.window.is_some() || self.handback.is_some() || self.pending.is_some() || self.copy_fence != 0 || self.acquired.is_some() {
            return None;
        }
        self.acquired = match self.state {
            ScanoutState::Unknown | ScanoutState::Degraded => Some(self.scratch),
            _ => self.chain.acquire_back(self.reader_done).copied(),
        };
        self.acquired
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn try_draw(&self, dev: &mut NvDevice<'_, PalNvTransport>, methods: &PushBuf) -> Result<Option<u64>, NvError> {
        if self.acquired.is_none() {
            return Err(NvError::InvalidArg("screen render without an acquired target"));
        }
        dev.try_submit_3d_on(self.channel, methods)
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn commit(&mut self, target: Surface3d, fence: u64) -> Result<(), NvError> {
        if self.acquired != Some(target) {
            return Err(NvError::InvalidArg("screen render target is no longer available"));
        }
        if target != self.scratch {
            self.chain.commit(fence)?;
        }
        self.acquired = None;
        self.pending = Some((target, fence));
        Ok(())
    }

    /// Advance the render and display timelines without waiting. A completed frame remains
    /// pending if the display or the fallback copy channel is busy.
    fn poll(&mut self, dev: &mut NvDevice<'_, PalNvTransport>) -> Result<(), NvError> {
        dev.poll_events()?;
        if dev.domain_fault_va(self.channel).is_some() {
            return Err(NvError::Mmu("the screen render channel stopped"));
        }
        if self.window.is_some() { return Ok(()) }
        if self.copy_fence != 0 {
            if dev.fault_va().is_some() { return Err(NvError::Mmu("the screen copy channel stopped")) }
            if dev.completed_fence() < self.copy_fence { return Ok(()) }
            self.copy_fence = 0;
            self.gop_ready = std::mem::take(&mut self.gop_queued);
            if self.gop_ready {
                self.copied_bytes += u64::from(self.last_frame.w) * u64::from(self.last_frame.h) * 4;
                return Ok(());
            }
        }
        let render_done = dev.domain_completed_fence(self.channel)?;
        self.chain.poll(render_done);
        let ready = self.pending.filter(|(_, f)| *f <= render_done).map(|p| p.0);
        let old_state = self.state;
        let mut submitted = None;
        if !self.firmware_only && matches!(old_state, ScanoutState::Firmware | ScanoutState::Live) {
            let (state, done, flip) = dev.poll_scanout(ready.as_ref())?;
            self.state = state;
            self.reader_done = done;
            submitted = flip;
        } else if old_state == ScanoutState::Degraded && self.pending.is_none() && self.acquired.is_none()
            && dev.scanout_state() == ScanoutState::Live {
            // Fallback may have copied a scratch frame into every buffer. Re-establish
            // exactly which chain buffer the reader owns before handing the back out.
            if let Some(front) = self.chain.front() {
                let (state, done, flip) = dev.poll_scanout(Some(front))?;
                if let Some(seq) = flip {
                    self.chain.mark_read(seq + 1);
                    self.front_sent = seq;
                    self.last_frame = *self.chain.front().unwrap();
                    if let Some(hb) = self.handback.as_mut() { hb.handback_seq.get_or_insert(seq); }
                    self.reader_done = done;
                    self.state = state;
                }
            }
        }
        if old_state != self.state {
            console(match self.state {
                ScanoutState::Unknown => "first display latch late; presenting to GOP and the probe surface",
                ScanoutState::Degraded => "display latch stopped; copying completed frames to the possible scanout surfaces",
                _ => "display latched the compositor surface",
            });
        }
        if self.handback.is_none() && self.pending.is_none() && old_state != self.state && matches!(self.state, ScanoutState::Unknown | ScanoutState::Degraded) {
            self.pending = Some((self.last_frame, render_done));
        }
        let Some((front, _)) = self.pending.filter(|(_, f)| *f <= render_done) else { return Ok(()) };
        if !self.firmware_only && matches!(self.state, ScanoutState::Live | ScanoutState::Firmware) {
            let Some(seq) = submitted else { return Ok(()) };
            self.chain.mark_read(seq + 1);
            self.front_sent = seq;
        } else {
            let count = match self.state {
                ScanoutState::Degraded => SWAP_BUFS,
                ScanoutState::Unknown => 1,
                _ => 0,
            };
            let gop = self.state != ScanoutState::Degraded;
            let Some(f) = self.queue_copy(dev, front, count, gop)? else { return Ok(()) };
            self.copy_fence = f;
            self.gop_queued = gop;
        }
        self.pending = None;
        self.last_frame = front;
        Ok(())
    }

    fn queue_copy(&self, dev: &mut NvDevice<'_, PalNvTransport>, front: Surface3d, chain_count: usize, gop: bool) -> Result<Option<u64>, NvError> {
        let mut methods = PushBuf::new();
        for dst in &self.chain.buffers()[..chain_count] {
            if dst.ptr != front.ptr { front.copy_to(&mut methods, dst)?; }
        }
        if gop {
            Self::copy_to_gop(self.staging, &mut methods, &front)?;
        }
        dev.try_kernel_copy(methods)
    }

}

// Opening and retiring the trusted presenter can wait for several engines. Serialize only
// these two lifecycle operations; a render tick and every HAL owner keep using the bridge.
static SCREEN_LIFECYCLE: Mutex<()> = Mutex::new(());

enum ScreenDevice<'a> {
    Published,
    // At shutdown the caller has already removed the whole bridge state from GPU_BRIDGE.
    #[cfg(feature = "selftest")]
    Owned(&'a mut GpuBridgeState),
    #[cfg(not(feature = "selftest"))]
    _Marker(std::marker::PhantomData<&'a ()>),
}

impl ScreenDevice<'_> {
    fn section<R>(&mut self, work: impl FnOnce(&mut GpuBridgeState) -> Result<R, NvError>) -> Result<R, NvError> {
        match self {
            #[cfg(feature = "selftest")]
            Self::Owned(st) => work(st),
            #[cfg(not(feature = "selftest"))]
            Self::_Marker(_) => unreachable!(),
            Self::Published => {
                let mut guard = bridge();
                let st = guard.as_mut().ok_or(NvError::NoDevice)?;
                let before = st.dev.fence_waits();
                let result = work(st);
                WAITS_UNDER_BRIDGE.fetch_add(st.dev.fence_waits() - before, Ordering::Relaxed);
                result
            }
        }
    }

    fn wait(&mut self, channel: Option<DomainChannelId>, fence: u64) -> Result<(), NvError> {
        if fence == 0 { return Ok(()) }
        let tx = primary_nv().tx.get().ok_or(NvError::NoDevice)?;
        let (irq, timeout) = self.section(|st| Ok((st.dev.fence_irq_handle(), st.dev.config().rpc_timeout_ms)))?;
        let deadline = tx.monotonic_ns() + u64::from(timeout) * 1_000_000;
        loop {
            let snapshot = tx.fence_snapshot(irq)?;
            let done = self.section(|st| {
                st.dev.poll_events()?;
                let (done, fault) = match channel {
                    Some(ch) => (st.dev.domain_completed_fence(ch)?, st.dev.domain_fault_va(ch)),
                    None => (st.dev.completed_fence(), st.dev.fault_va()),
                };
                if done < fence && fault.is_some() { return Err(NvError::Mmu("the screen channel stopped")); }
                Ok(done >= fence)
            })?;
            if done { return Ok(()) }
            let left = deadline.saturating_sub(tx.monotonic_ns());
            if left == 0 { return Err(NvError::GspTimeout("a screen fence")); }
            tx.wait_fence_event(snapshot, left.div_ceil(1_000_000).min(u64::from(u32::MAX)) as u32)?;
        }
    }

    #[cfg(feature = "selftest")]
    fn open(&mut self) -> Result<Option<FirmwarePresenter>, NvError> {
        let (pal, format, existing) = self.section(|st| {
            st.dev.poll_events()?;
            Ok((st.pal, st.screen_format(), st.screen.as_ref().map(|s| st.dev.domain_fault_va(s.channel).is_some())))
        })?;
        let gop = FirmwarePresenter(pal);
        if let Some(faulted) = existing {
            if !faulted { return Ok(None) }
            console("render channel faulted; returning the screen to the firmware");
            self.close()?;
            return Ok(Some(gop));
        }
        let (w, h) = (pal.fb.width, pal.fb.height);
        if !fb_rect_ok(pal, 0, 0, w, h) { return Err(NvError::InvalidArg("no packed 32-bit boot framebuffer")) }
        if matches!(self.section(|st| Ok(st.dev.scanout_state()))?, ScanoutState::Unknown | ScanoutState::Degraded) {
            return Err(NvError::InvalidArg("display still owns buffers from its previous session"));
        }
        let Some(tx) = primary_nv().tx.get() else { return Ok(Some(gop)) };
        let (ch, initial) = match self.section(|st| st.dev.issue_domain_channel()) {
            Ok(binding) => binding,
            Err(err) => {
                console(&format!("screen render channel unavailable ({err}); using CPU GOP"));
                return Ok(Some(gop));
            }
        };
        let mode = FirmwareMode { w, h, format };
        let bytes = Surface3d::blocklinear_bytes(w, h, format).next_multiple_of(4096);
        let mut allocated = Vec::new();
        let build = (|| {
            self.wait(Some(ch), initial)?;
            let bind = self.section(|st| st.dev.issue_domain_3d(ch))?.ok_or(NvError::InvalidArg("idle screen channel has no bind space"))?;
            self.wait(Some(ch), bind)?;
            self.section(|st| {
                st.dev.finish_domain_3d(ch)?;
                let mut surface = || {
                    let ptr = st.dev.alloc_surface_vram(bytes, 4096)?;
                    allocated.push(ptr);
                    st.dev.map_domain_vram(ch, ptr, bytes, true)?;
                    Surface3d::color_blocklinear(ptr, w, h, format)
                };
                let (a, b, c, scratch) = (surface()?, surface()?, surface()?, surface()?);
                let chain = SwapChain::from_buffers([a, b, c])?;
                Ok((a, chain, scratch))
            }).and_then(|(a, chain, scratch)| {
                let row_bytes = w as usize * 4;
                let staging = self.section(|st| st.dev.alloc_pinned(row_bytes * h as usize, 0))?;
                let mut issued = false;
                let snapshot = (|| {
                    let pages = self.section(|st| st.dev.screen_readback(staging.id))?;
                    {
                        let _writer = GOP_PIXEL_WRITER.lock().unwrap_or_else(|e| e.into_inner());
                        for y in 0..h as usize {
                            let src = pal.fb_va as usize + y * pal.fb.stride_pixels as usize * 4;
                            // SAFETY: fb_rect_ok checked the complete firmware mapping above.
                            let row = unsafe { std::slice::from_raw_parts(src as *const u8, row_bytes) };
                            pages.buf.write(y * row_bytes, row)?;
                        }
                    }
                    pages.buf.sync_range(0, staging.len)?;
                    let mut copy = PushBuf::new();
                    ce::ce_copy_pitch_to_bl(&mut copy, ce::BlockLinearCopy::image(&a, staging.gpu_va.0, w * 4)?);
                    let fence = self.section(|st| st.dev.try_kernel_copy(copy))?
                        .ok_or(NvError::InvalidArg("no space for the firmware snapshot"))?;
                    issued = true;
                    self.wait(None, fence)
                })();
                if let Err(err) = snapshot {
                    if !issued { self.section(|st| st.dev.release_pinned(staging.id))?; }
                    else {
                        // COPY4 may still reference both the image and the pinned snapshot.
                        self.section(|st| { st.quarantined_vram.push((a.ptr, bytes)); Ok(()) })?;
                        allocated.retain(|ptr| *ptr != a.ptr);
                    }
                    return Err(err);
                }
                Ok((chain, a, scratch, staging))
            })
        })();
        let (chain, probe, scratch, staging) = match build {
            Ok(built) => built,
            Err(err) => {
                self.section(|st| {
                    let retired = st.dev.release_domain_channel(ch);
                    for ptr in allocated {
                        if retired.is_ok() { st.dev.free_vram(ptr)?; }
                        else { st.quarantined_vram.push((ptr, bytes)); }
                    }
                    Ok(())
                })?;
                console(&format!("screen initialization failed ({err}); using CPU GOP"));
                return Ok(Some(gop));
            }
        };
        let (state, firmware_only) = self.section(|st| {
            let setup = st.dev.ensure_scanout_with_events(mode, true);
            if let Err(err) = &setup { console(&format!("display setup refused ({err}); using GOP")); }
            Ok((st.dev.scanout_state(), setup.is_err()))
        })?;
        let mut screen = ScreenPresenter { window: None, handback: None, chain, channel: ch, scratch, state, firmware_only, acquired: None, reader_done: 0, front_sent: 0,
            pending: None, copy_fence: 0, staging: Some(staging), gop_queued: false, gop_ready: false, gop_writer: Arc::new(Mutex::new(())), last_frame: probe, copied_bytes: 0 };
        if !firmware_only {
            let probe = (|| {
                let target = screen.acquire().ok_or(NvError::InvalidArg("no initial display target"))?;
                screen.commit(target, 0)?;
                while screen.state == ScanoutState::Firmware {
                    self.section(|st| screen.poll(&mut st.dev))?;
                    if screen.state == ScanoutState::Firmware { tx.delay_us(100); }
                }
                Ok::<_, NvError>(())
            })();
            if let Err(err) = probe {
                console(&format!("screen probe failed ({err}); restoring GOP"));
                self.retire(screen, pal)?;
                return Ok(Some(gop));
            }
        }
        self.section(|st| { st.screen = Some(screen); Ok(()) })?;
        Ok(None)
    }

    #[cfg(feature = "selftest")]
    fn close(&mut self) -> Result<(), NvError> {
        let (screen, pal) = self.section(|st| Ok((st.screen.take(), st.pal)))?;
        if let Some(screen) = screen { self.retire(screen, pal)?; }
        Ok(())
    }

    #[cfg(feature = "selftest")]
    fn retire(&mut self, screen: ScreenPresenter, pal: &'static KernelPalTable) -> Result<(), NvError> {
        // Once detached, no new GOP writer can start. Let an existing one complete
        // without the bridge before issuing a final copy into the same staging pages.
        drop(screen.gop_writer.lock().unwrap_or_else(|e| e.into_inner()));
        let render = self.section(|st| Ok(st.dev.domain_last_fence(screen.channel).unwrap_or(0)))?;
        let _ = self.wait(Some(screen.channel), render);
        let done = self.section(|st| st.dev.domain_completed_fence(screen.channel))?;
        let last = if let Some(w) = &screen.window {
            // Dropping the lifecycle lock's bridge sections lets the guest close.
            // Only a display-held swap surface is guaranteed to survive that close.
            w.frames.iter().rev().find(|f| f.sequence.is_some()).map(|f| f.surface)
                .or_else(|| w.handoff.as_ref().and_then(|ho| ho.held.last().map(|&(_, surf)| surf)))
                .or_else(|| screen.chain.front().copied()).unwrap_or(screen.chain.buffers()[0])
        } else {
            screen.pending.filter(|(_, fence)| *fence <= done).map_or(screen.last_frame, |p| p.0)
        };
        // A latched guest flip superseded every compositor scanout. Until a
        // hand-back is submitted, only the guest targets may still be scanned.
        let guest_latched = screen.window.as_ref().is_some_and(|w|
            w.frames.iter().any(|f| f.sequence.is_some_and(|n| n <= screen.reader_done))
                || w.handoff.as_ref().is_some_and(|ho| !ho.held.is_empty()));
        let mut copy_fence = screen.copy_fence;
        let copied = (|| {
            loop {
                let (issued, busy) = self.section(|st| Ok((screen.queue_copy(&mut st.dev, last, 0, true)?, st.dev.last_fence())))?;
                if let Some(f) = issued { copy_fence = f; break }
                self.wait(None, busy)?;
            }
            self.wait(None, copy_fence)?;
            let pages = self.section(|st| st.dev.screen_readback(screen.staging.ok_or(NvError::NoDevice)?.id))?;
            FirmwarePresenter(pal).present(|at, row| pages.buf.read(at, row))
        })();
        let restored = loop {
            match self.section(|st| st.dev.poll_release_scanout()) {
                Ok(Some(safe)) => break Ok(safe),
                Ok(None) => primary_nv().tx.get().expect("booted screen transport").delay_us(100),
                Err(err) => break Err(err),
            }
        };
        self.section(|st| {
            let copy_safe = st.dev.completed_fence() >= copy_fence || st.dev.fault_va().is_some();
            let retired = st.dev.release_domain_channel(screen.channel);
            let render_safe = retired.is_ok() && copy_safe;
            let display_safe = matches!(restored, Ok(true));
            let mut result = copied.and(restored.map(|_| ())).and(retired);
            let mut scratches: Vec<(u64, u32)> = Vec::new();
            if let Some(window) = screen.window {
                scratches.push((window.owner, window.scratch_handle));
                if let Some(h) = window.copying_handle {
                    result = result.and(st.release_display_alloc(h, false));
                }
                for frame in window.frames {
                    result = result.and(st.release_display_alloc(frame.handle, frame.sequence.is_some() && !display_safe));
                }
                if let Some(ho) = window.handoff {
                    for (h, _) in ho.held {
                        result = result.and(st.release_display_alloc(h, !display_safe));
                    }
                    for (old_owner, h, _, _) in ho.retiring_scratches {
                        scratches.push((old_owner, h));
                    }
                }
            }
            if let Some(hb) = screen.handback {
                for h in hb.held { result = result.and(st.release_display_alloc(h, !display_safe)); }
                for (old_owner, h, _, _) in hb.retiring_scratches {
                    scratches.push((old_owner, h));
                }
            }
            for (owner, h) in scratches {
                if let Some(a) = st.hal_allocs.get(&h).filter(|a| a.owned && a.owner == owner) {
                    let ch = a.origin;
                    let outstanding = st.dev.domain_last_fence(ch).unwrap_or(0);
                    if st.dev.domain_fault_va(ch).is_some() || st.dev.domain_completed_fence(ch).is_ok_and(|done| done >= outstanding) {
                        result = result.and(st.retire_hal_alloc(owner, h));
                    } else {
                        // The guest channel still owns its mapping until session teardown.
                        result = result.and(st.release_display_alloc(h, true));
                    }
                }
            }
            if let Some(staging) = screen.staging.filter(|_| copy_safe) {
                result = result.and(st.dev.release_pinned(staging.id));
            }
            for (i, buf) in screen.chain.buffers().iter().chain([&screen.scratch]).enumerate() {
                if render_safe && (i == SWAP_BUFS || display_safe || guest_latched || (i > 0 && screen.state == ScanoutState::Unknown)) {
                    result = result.and(st.dev.free_vram(buf.ptr));
                } else {
                    st.quarantined_vram.push((buf.ptr, buf.byte_len()));
                }
            }
            result
        })
    }
}

/// A plain GOP presenter is returned when render resources are unavailable.
#[cfg(feature = "selftest")]
pub(crate) fn open_screen() -> Result<Option<FirmwarePresenter>, String> {
    let _lifecycle = SCREEN_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    ScreenDevice::Published.open().map_err(e)
}

#[cfg(feature = "selftest")]
pub(crate) fn close_screen() -> Result<(), String> {
    let _lifecycle = SCREEN_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    ScreenDevice::Published.close().map_err(e)
}

// =============================================================================================
// Slice 6C: what the HAL's channel backend (`hal_nv`) asks of the bridge
// =============================================================================================

/// The bridge if no one holds it, for a caller under the HAL's lock: it never sleeps for the
/// bridge, and it calls only the functions below that say they never wait.
pub(crate) fn try_bridge() -> Option<MutexGuard<'static, Option<GpuBridgeState>>> {
    match primary_nv().state.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The transport of the bridge's device, once a gate opened it.
pub(crate) fn transport() -> Option<&'static PalNvTransport> {
    primary_nv().tx.get()
}

pub(crate) static WAITS_UNDER_BRIDGE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub enum WaitChan { Kernel, Domain(u64) }

#[derive(Clone, Copy)]
pub struct Wait {
    pub chan: WaitChan,
    pub fence: u64,
    pub deadline_ms: u64,
}

pub enum Step<T> { Done(T), Wait(Wait) }

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AllocKind { Buffer, Image, SampledTexture }

impl AllocKind {
    fn reserve(self, bytes: u64) -> Result<u64, NvError> {
        match self {
            Self::Buffer => bytes.max(QUOTA_GRAIN).checked_next_power_of_two(),
            Self::Image | Self::SampledTexture => bytes.checked_next_multiple_of(QUOTA_GRAIN),
        }.ok_or(NvError::VramOutOfMemory)
    }

    fn allocate(self, dev: &mut NvDevice<'_, PalNvTransport>, bytes: u64, align: u64) -> Result<GpuPtr, NvError> {
        match self {
            Self::Buffer => dev.alloc_vram(bytes, align),
            Self::Image | Self::SampledTexture => dev.alloc_surface_vram(bytes, align),
        }
    }
}

pub enum WriteKind {
    /// An unpublished TIC pool or a slot that has never been bound.
    FreshTic,
    Ordered,
}

pub enum ReadSource {
    Swap(u64),
    /// The HAL pins this completed child slot while the worker copies its rows.
    Embedded { handle: u64, w: u32, h: u32, fence: u64, _pin: Arc<()> },
}

pub enum HalOp {
    Open { owner: u64 },
    Alloc { owner: u64, bytes: u64, kind: AllocKind },
    Code { owner: u64, vertex: Vec<u8>, fragment: Vec<u8> },
    Write { owner: u64, handle: u64, at: u64, bytes: Vec<u8>, kind: WriteKind },
    Share { owner: u64, from: u64, handle: u64 },
    Unshare { owner: u64, handle: u64 },
    Swap { owner: u64, w: u32, h: u32 },
    SwapFree { owner: u64, swap: u64 },
    Free { owner: u64, handle: u64 },
    Close { owner: u64 },
    ReadFront { owner: u64, source: ReadSource },
}

// Operation handles are 64-bit. The device table issues 32-bit handles shared with the
// raw ABI. Reject high bits before lookup so a stale or invalid handle cannot alias one.
fn hal_handle(value: u64) -> Result<u32, NvError> {
    u32::try_from(value).map_err(|_| NvError::InvalidArg("invalid GPU handle"))
}

impl HalOp {
    fn owner(&self) -> u64 {
        match *self {
            Self::Open { owner, .. } | Self::Alloc { owner, .. } | Self::Code { owner, .. }
            | Self::Write { owner, .. } | Self::Share { owner, .. } | Self::Unshare { owner, .. }
            | Self::Swap { owner, .. } | Self::SwapFree { owner, .. } | Self::Free { owner, .. }
            | Self::Close { owner } | Self::ReadFront { owner, .. } => owner,
        }
    }
}

pub struct HalOpened {
    pub chid: u32,
    pub staging: PinnedId,
    pub quota: u64,
}

pub enum HalOut {
    Opened(HalOpened),
    Alloc(u32, GpuPtr),
    Code([(u32, GpuPtr); 2]),
    Shared(GpuPtr),
    Swap(u32),
    Front(Option<(u32, u32, Vec<u8>)>),
    Unit,
}

// Independently fenced COPY4 bands. The worker's half can queue four
// full-width BGRA rows even at the maximum supported surface width.
const WORKER_BASE: usize = crate::hal_nv::STAGING_BYTES;
const WORKER_BAND: usize = WORKER_BASE / 4;

pub struct HalTask {
    op: HalOp,
    progress: HalProgress,
}

#[derive(Default)]
struct HalProgress {
    stage: u8,
    waiting: Option<Wait>,
    // Unpublished resources. A failed operation gives them all back or quarantines
    // them when an uncompleted submission can still reach them.
    blocks: Vec<(GpuPtr, u64)>,
    mapped_blocks: usize,
    copy_fence: u64,
    sent: usize,
    ring: crate::hal_nv::StagingRing,
    front: Option<(Surface3d, u32)>,
    rgba: Vec<u8>,
}

impl HalTask {
    pub(crate) fn new(op: HalOp) -> Self {
        Self { op, progress: HalProgress::default() }
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn waiting_mut(&mut self) -> &mut Option<Wait> {
        &mut self.progress.waiting
    }
}

impl GpuBridgeState {
    /// The calls that entered a fence wait so far (`NvDevice::fence_waits`).
    pub(crate) fn fence_waits(&self) -> u64 {
        self.dev.fence_waits()
    }

    /// The interrupt a completed fence raises (`NvDevice::fence_irq_handle`).
    pub(crate) fn fence_irq(&self) -> Option<u32> {
        // The CPU interpreter executes submissions synchronously. Its test
        // clock advances on a wait and cannot block a worker.
        #[cfg(feature = "cpu-gop")]
        if cpu_gop::cpu_gop_active() { return None }
        self.dev.fence_irq_handle()
    }

    /// VRAM blocks, pinned buffers, domain channels and page-table pages live, and the VRAM
    /// blocks in quarantine: what a session's close gives back.
    pub(crate) fn hal_live(&self) -> [usize; 5] {
        [self.dev.vram_live_allocs(), self.dev.pinned_live_count(), self.dev.domain_channel_count(), self.dev.gmmu_table_pages(), self.quarantined_vram.len()]
    }

    pub(crate) fn fence_timeout_ms(&self) -> u32 {
        self.dev.config().rpc_timeout_ms
    }

    pub(crate) fn free_host_bytes(&self) -> u64 {
        (self.pal.free_frames)() * 4096
    }

    pub(crate) fn hal_device(&self) -> makepad_hal::HalInfo {
        use makepad_os_nv::GpuArch;
        let gpu = self.dev.info();
        let mut info = makepad_hal::HalInfo {
            vendor_id: u32::from(gpu.pci.vendor_id),
            device_kind: if self.dev.abi_profile().kind == FirmwareAbiKind::MockBlackwell {
                makepad_hal::device_kind::VIRTUAL
            } else {
                makepad_hal::device_kind::DISCRETE
            },
            working_set: gpu.vram_bytes,
            ..Default::default()
        };
        info.set_device_name(match gpu.arch {
            GpuArch::Ampere => "NVIDIA Ampere",
            GpuArch::Hopper => "NVIDIA Hopper",
            GpuArch::Ada => "NVIDIA Ada",
            GpuArch::BlackwellGb10x | GpuArch::BlackwellGb20x => "NVIDIA Blackwell",
        });
        info
    }

    pub(crate) fn hal_quota(&self, host: bool) -> u64 {
        let share = self.hal_start_free / 4;
        if host { share.max(4 << 20) } else { share.min(self.dev.free_vram_bytes()) }
    }

    /// The session on the display draws every window's picture and, at a resize, has the old
    /// surfaces beside the new: it may use half of the heap. It keeps that when another one
    /// takes the display, as what it holds may be past its first quota.
    fn grant_screen_quota(&mut self, owner: u64) {
        let share = self.hal_start_free / 2;
        if let Some(sess) = self.hal_sessions.get_mut(&owner) {
            sess.quota = sess.quota.max(share);
        }
    }

    pub(crate) fn hal_budget(&self, owner: u64) -> Option<(u64, u64)> {
        self.hal_sessions.get(&owner).map(|s| (s.quota, s.used))
    }

    fn hal_channel(&self, owner: u64) -> Result<DomainChannelId, NvError> {
        self.hal_sessions.get(&owner).map(|s| s.ch).ok_or(NvError::InvalidArg("no such HAL session"))
    }

    fn hal_owned(&self, owner: u64, handle: u32) -> Result<&HalAllocation, NvError> {
        let ch = self.hal_channel(owner)?;
        self.hal_allocs.get(&handle).filter(|a| a.owned && a.origin == ch)
            .ok_or(NvError::InvalidArg("the allocation is not owned by this session"))
    }

    fn hal_wait(&self, chan: WaitChan, fence: u64) -> Wait {
        let now = (self.pal.monotonic_ns)() / 1_000_000;
        Wait { chan, fence, deadline_ms: now.saturating_add(u64::from(self.fence_timeout_ms())) }
    }

    pub fn wait_reached(&mut self, w: &Wait) -> Result<bool, NvError> {
        fence(Ordering::Acquire);
        match w.chan {
            WaitChan::Kernel => {
                if self.dev.completed_fence() >= w.fence { return Ok(true); }
                self.dev.poll_events()?;
                if self.dev.fault_va().is_some() { return Err(NvError::Mmu("the kernel channel stopped")); }
            }
            WaitChan::Domain(owner) => {
                let ch = self.hal_channel(owner)?;
                if self.dev.domain_completed_fence(ch)? >= w.fence { return Ok(true); }
                if self.domain_fault(owner).is_some() { return Err(NvError::Mmu("the HAL channel stopped")); }
            }
        }
        Ok(false)
    }

    fn wait_expired(&mut self, op: &HalOp, w: &Wait) -> NvError {
        let owner = op.owner();
        if !matches!(op, HalOp::Share { .. }) && matches!(w.chan, WaitChan::Domain(id) if id == owner) {
            if let Err(err) = self.release_hal_session(owner) {
                console(&format!("HAL session {owner:#x} timeout recovery: {err}"));
            }
        }
        NvError::GspTimeout("a HAL fence")
    }

    /// The worker calls this once per owner each turn. Each outstanding copy owns its
    /// staging and unpublished memory until the fence completes.
    pub fn hal_step(&mut self, task: &mut HalTask) -> Result<Step<HalOut>, NvError> {
        let before = self.dev.fence_waits();
        self.advance_fences();
        let result = self.advance_hal_task(&task.op, &mut task.progress);
        match &result {
            Ok(Step::Wait(w)) => task.progress.waiting = Some(*w),
            _ => {
                let owner = task.op.owner();
                self.finish_hal_scratch(owner, &mut task.progress);
                // Do not let another worker operation overwrite staging after
                // a failed copy, even when the owner id is immediately reused.
                let failed_write = task.progress.copy_fence != 0 && (matches!(task.op, HalOp::Write { .. })
                    || self.dev.completed_fence() < task.progress.copy_fence);
                let opening = matches!(task.op, HalOp::Open { .. }) && task.progress.stage > 0;
                if result.is_err() && (failed_write || opening) {
                    let _ = self.release_hal_session(owner);
                }
                self.advance_fences();
            }
        }
        WAITS_UNDER_BRIDGE.fetch_add(self.dev.fence_waits() - before, Ordering::Relaxed);
        result
    }

    fn finish_hal_scratch(&mut self, owner: u64, p: &mut HalProgress) {
        let safe = self.dev.completed_fence() >= p.copy_fence || self.dev.fault_va().is_some();
        if let Some((_, h)) = p.front {
            if let Some(a) = self.hal_allocs.get_mut(&h) { a.reading = false; }
        }
        let ch = self.hal_channel(owner).ok();
        for (i, (ptr, len)) in p.blocks.drain(..).enumerate() {
            let unmapped = i >= p.mapped_blocks || ch.is_some_and(|ch| self.dev.unmap_domain_vram(ch, ptr, len).is_ok());
            if safe && unmapped {
                if let Err(err) = self.dev.free_vram(ptr) { console(&format!("HAL allocation rollback: {err}")); }
                if let Some(sess) = self.hal_sessions.get_mut(&owner) { sess.used -= len; }
            } else {
                self.quarantined_vram.push((ptr, len));
            }
        }
    }

    fn advance_hal_task(&mut self, op: &HalOp, p: &mut HalProgress) -> Result<Step<HalOut>, NvError> {
        let owner = op.owner();
        if let Some(w) = p.waiting.take() {
            match self.wait_reached(&w) {
                Ok(true) => {}
                Ok(false) if (self.pal.monotonic_ns)() / 1_000_000 < w.deadline_ms => return Ok(Step::Wait(w)),
                Ok(false) => return Err(self.wait_expired(op, &w)),
                Err(err) => return Err(err),
            }
        }
        if matches!(op, HalOp::Open { .. }) {
            let host = owner == crate::hal_nv::owner_of(makepad_hal::session::HOST);
            return self.open_hal_session(owner, crate::hal_nv::STAGING_BYTES, host, p);
        }
        if matches!(op, HalOp::Close { .. }) && !self.hal_sessions.contains_key(&owner) {
            return Ok(Step::Done(HalOut::Unit));
        }
        let ch = self.hal_channel(owner)?;
        match op {
            HalOp::Alloc { .. } | HalOp::Code { .. } | HalOp::Swap { .. } => self.allocate_hal_resources(op, p),
            HalOp::Write { handle, at, bytes, kind, .. } => {
                let handle = hal_handle(*handle)?;
                let a = self.hal_owned(owner, handle)?;
                if at.checked_add(bytes.len() as u64).is_none_or(|end| end > a.len) {
                    return Err(NvError::InvalidArg("write outside a HAL allocation"));
                }
                let dst = a.ptr.0 + at;
                let staging = self.hal_sessions[&owner].staging.ok_or(NvError::NoDevice)?;
                let done = self.dev.domain_completed_fence(ch)?;
                while p.sent < bytes.len() {
                    let n = (bytes.len() - p.sent).min(WORKER_BAND);
                    let Some(at) = p.ring.room(n, done) else { break };
                    let offset = WORKER_BASE + at;
                    self.dev.pinned_write(staging.id, offset, &bytes[p.sent..p.sent + n])?;
                    let copies = [(offset as u64, GpuPtr(dst + p.sent as u64), n as u64)];
                    let Some(f) = self.dev.try_upload_batch_on(ch, staging.id, &copies, matches!(kind, WriteKind::Ordered))? else {
                        let f = self.dev.domain_last_fence(ch).ok_or(NvError::NoDevice)?;
                        return Ok(Step::Wait(self.hal_wait(WaitChan::Domain(owner), f)));
                    };
                    p.ring.commit(at, at + n, f);
                    p.sent += n;
                    p.copy_fence = f;
                    self.domains.get_mut(&owner).unwrap().last_fence = f;
                }
                if p.copy_fence > done {
                    let f = if p.sent == bytes.len() { p.copy_fence } else { p.ring.oldest().unwrap() };
                    return Ok(Step::Wait(self.hal_wait(WaitChan::Domain(owner), f)));
                }
                Ok(Step::Done(HalOut::Unit))
            }
            HalOp::Share { from, handle, .. } => {
                let handle = hal_handle(*handle)?;
                let a = self.hal_owned(*from, handle)?;
                if a.kind != AllocKind::SampledTexture { return Err(NvError::InvalidArg("only sampled textures can be lent")); }
                if a.origin == ch { return Err(NvError::InvalidArg("a session cannot borrow its own allocation")); }
                let (ptr, len) = (a.ptr, a.len);
                if a.readers.contains(&ch) {
                    // A renewed loan can retain a mapping awaiting retirement.
                    if let Some(queue) = self.retire.0.get_mut(&ch) {
                        queue.retain(|r| !matches!(r.resource, Retire::Mapping(h) if h == handle));
                    }
                } else {
                    // prepare_borrows ordered this mapping after its atlas upload.
                    self.dev.map_domain_vram(ch, ptr, len, false)?;
                    self.hal_alloc_mut(handle)?.readers.insert(ch);
                }
                Ok(Step::Done(HalOut::Shared(ptr)))
            }
            HalOp::Unshare { handle, .. } => {
                let handle = hal_handle(*handle)?;
                if self.hal_allocs.get(&handle).is_some_and(|a| a.readers.contains(&ch)) {
                    self.defer(ch, 0, Retire::Mapping(handle))?;
                }
                Ok(Step::Done(HalOut::Unit))
            }
            HalOp::Free { handle, .. } => {
                let handle = hal_handle(*handle)?;
                self.retire_hal_alloc(owner, handle)?;
                Ok(Step::Done(HalOut::Unit))
            }
            HalOp::SwapFree { swap, .. } => {
                let swap = hal_handle(*swap)?;
                let bufs = self.swaps.get(&swap).filter(|s| s.owner == owner)
                    .ok_or(NvError::InvalidArg("not this session's swap"))?.bufs;
                for h in bufs { self.retire_hal_alloc(owner, h)?; }
                self.swaps.remove(&swap);
                Ok(Step::Done(HalOut::Unit))
            }
            HalOp::Close { .. } => {
                self.release_hal_session(owner)?;
                Ok(Step::Done(HalOut::Unit))
            }
            HalOp::ReadFront { source, .. } => self.read_hal_front(owner, source, p),
            HalOp::Open { .. } => unreachable!(),
        }
    }

    fn open_hal_session(&mut self, owner: u64, bytes: usize, host: bool, p: &mut HalProgress) -> Result<Step<HalOut>, NvError> {
        if p.stage == 0 {
            if self.domains.contains_key(&owner) { return Err(NvError::InvalidArg("a HAL owner already has a channel")); }
            let (ch, first) = self.dev.issue_domain_channel()?;
            let quota = self.hal_quota(host);
            self.hal_sessions.insert(owner, HalSession { ch, quota, staging: None, used: 0, worker_copy: 0 });
            self.domains.insert(owner, DomainCtx {
                ch,
                last_fence: first,
                #[cfg(feature = "selftest")]
                transfer_fence: 0,
                fault_va: None,
            });
            p.stage = 1;
            if first != 0 { return Ok(Step::Wait(self.hal_wait(WaitChan::Domain(owner), first))); }
        }
        let ch = self.hal_channel(owner)?;
        if p.stage == 1 {
            let Some(f) = self.dev.issue_domain_3d(ch)? else {
                return Ok(Step::Wait(self.hal_wait(WaitChan::Domain(owner), self.dev.domain_last_fence(ch).ok_or(NvError::NoDevice)?)));
            };
            p.stage = 2;
            if f != 0 { return Ok(Step::Wait(self.hal_wait(WaitChan::Domain(owner), f))); }
        }
        self.dev.finish_domain_3d(ch)?;
        let chid = self.dev.domain_chid(ch).ok_or(NvError::NoDevice)?;
        let staging = self.dev.alloc_pinned(2 * bytes, 0)?;
        self.hal_sessions.get_mut(&owner).unwrap().staging = Some(staging);
        self.dev.map_domain_pinned(ch, staging.id)?;
        Ok(Step::Done(HalOut::Opened(HalOpened { chid, staging: staging.id, quota: self.hal_sessions[&owner].quota })))
    }

    fn issue_hal_copy(&mut self, owner: u64, methods: PushBuf, p: &mut HalProgress, at: usize, bytes: usize) -> Result<bool, NvError> {
        let Some(f) = self.dev.try_kernel_copy(methods)? else { return Ok(false) };
        self.hal_sessions.get_mut(&owner).unwrap().worker_copy = f;
        if bytes != 0 { p.ring.commit(at, at + bytes, f); }
        p.copy_fence = f;
        p.sent += bytes;
        Ok(true)
    }

    fn allocate_hal_resources(&mut self, op: &HalOp, p: &mut HalProgress) -> Result<Step<HalOut>, NvError> {
        let owner = op.owner();
        let ch = self.hal_channel(owner)?;
        let kind = match op {
            HalOp::Alloc { kind, .. } => *kind,
            HalOp::Swap { .. } => AllocKind::Image,
            _ => AllocKind::Buffer,
        };
        if p.blocks.is_empty() {
            let (sizes, count) = match op {
                HalOp::Alloc { bytes, .. } => ([*bytes; SWAP_BUFS], 1),
                HalOp::Code { vertex, fragment, .. } => ([vertex.len() as u64, fragment.len() as u64, 0], 2),
                HalOp::Swap { w, h, .. } => {
                    if *w == 0 || *h == 0 || *w > MAX_SURFACE_DIM || *h > MAX_SURFACE_DIM { return Err(NvError::InvalidArg("invalid swap dimensions")); }
                    ([Surface3d::blocklinear_bytes(*w, *h, self.screen_format()); SWAP_BUFS], SWAP_BUFS)
                }
                _ => unreachable!(),
            };
            let mut required = 0u64;
            let mut lengths = sizes;
            for len in &mut lengths[..count] {
                if *len == 0 { return Err(NvError::InvalidArg("zero-byte HAL allocation")); }
                *len = kind.reserve(*len)?;
                required = required.checked_add(*len).ok_or(NvError::VramOutOfMemory)?;
            }
            let sess = &self.hal_sessions[&owner];
            if required > sess.quota - sess.used {
                // Free already returned to the producer. Keep the charge until
                // retirement and retry the allocation only under quota pressure.
                if required <= sess.quota {
                    if let Some(first) = self.retire.0.get(&ch).and_then(|queue| queue.front()) {
                        let (chan, fence) = if first.kernel > self.dev.completed_fence() {
                            (WaitChan::Kernel, first.kernel)
                        } else { (WaitChan::Domain(owner), first.domain) };
                        return Ok(Step::Wait(Wait { chan, fence, deadline_ms: first.deadline_ms }));
                    }
                }
                self.note_enomem();
                return Err(NvError::VramOutOfMemory);
            }
            for &len in &lengths[..count] {
                let ptr = kind.allocate(&mut self.dev, len, QUOTA_GRAIN)?;
                self.hal_sessions.get_mut(&owner).unwrap().used += len;
                p.blocks.push((ptr, len));
            }
        }
        let done = self.dev.completed_fence();
        let code = match op {
            HalOp::Code { vertex, fragment, .. } => [vertex.as_slice(), fragment.as_slice()],
            _ => [&[][..], &[][..]],
        };
        let total = code[0].len().checked_add(code[1].len()).ok_or(NvError::DmaOutOfMemory)?;
        while p.copy_fence == 0 || p.sent < total {
            let n = WORKER_BAND.min(total - p.sent);
            let Some(at) = p.ring.room(n, done) else { break };
            let mut methods = PushBuf::new();
            if p.copy_fence == 0 {
                for &(ptr, len) in &p.blocks { zero_hal_block(&mut methods, ptr, len); }
            }
            if n != 0 {
                let staging = self.hal_sessions[&owner].staging.ok_or(NvError::NoDevice)?;
                let mut skip = p.sent;
                let mut staged = 0;
                for (i, data) in code.into_iter().enumerate() {
                    if skip >= data.len() { skip -= data.len(); continue }
                    let len = (n - staged).min(data.len() - skip);
                    let offset = WORKER_BASE + at + staged;
                    self.dev.pinned_write(staging.id, offset, &data[skip..skip + len])?;
                    ce::ce_copy(&mut methods, staging.gpu_va.0 + offset as u64, p.blocks[i].0.0 + skip as u64, len as u64);
                    staged += len;
                    if staged == n { break }
                    skip = 0;
                }
            }
            if !self.issue_hal_copy(owner, methods, p, at, n)? {
                return Ok(Step::Wait(self.hal_wait(WaitChan::Kernel, self.dev.last_fence())));
            }
        }
        if p.copy_fence > done {
            let f = if p.sent == total { p.copy_fence } else { p.ring.oldest().unwrap() };
            return Ok(Step::Wait(self.hal_wait(WaitChan::Kernel, f)));
        }
        let chain = if let HalOp::Swap { w, h, .. } = op {
            let surface = |ptr| Surface3d::color_blocklinear(ptr, *w, *h, self.screen_format());
            Some(SwapChain::from_buffers([surface(p.blocks[0].0)?, surface(p.blocks[1].0)?, surface(p.blocks[2].0)?])?)
        } else { None };
        for &(ptr, len) in &p.blocks {
            self.dev.map_domain_vram(ch, ptr, len, !matches!(op, HalOp::Code { .. }))?;
            p.mapped_blocks += 1;
        }
        let mut handles = [(0, GpuPtr(0)); SWAP_BUFS];
        for (out, (ptr, len)) in handles.iter_mut().zip(p.blocks.drain(..)) {
            let handle = self.handle();
            self.hal_allocs.insert(handle, HalAllocation { owner, kind, ptr, len, origin: ch, owned: true, mapped: true, reading: false, quarantined: false, kernel_fence: p.copy_fence, display_held: false, readers: BTreeSet::new() });
            *out = (handle, ptr);
        }
        let out = if let Some(chain) = chain {
            let handle = self.handle();
            self.swaps.insert(handle, DomainSwap { owner, chain, bufs: handles.map(|(h, _)| h) });
            HalOut::Swap(handle)
        } else if matches!(op, HalOp::Code { .. }) { HalOut::Code([handles[0], handles[1]]) }
        else { HalOut::Alloc(handles[0].0, handles[0].1) };
        Ok(Step::Done(out))
    }

    fn retire_hal_alloc(&mut self, owner: u64, handle: u32) -> Result<(), NvError> {
        let a = self.hal_owned(owner, handle)?;
        self.defer(a.origin, a.kernel_fence, Retire::Mapping(handle))?;
        self.hal_alloc_mut(handle)?.owned = false;
        Ok(())
    }

    fn hal_alloc_mut(&mut self, handle: u32) -> Result<&mut HalAllocation, NvError> {
        self.hal_allocs.get_mut(&handle).ok_or_else(|| {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) { console(&format!("missing HAL allocation {handle}")); }
            NvError::InvalidArg("missing HAL allocation")
        })
    }

    fn release_display_alloc(&mut self, handle: u32, quarantine: bool) -> Result<(), NvError> {
        if let Ok(a) = self.hal_alloc_mut(handle) {
            a.display_held = false;
            if quarantine && !a.quarantined {
                a.quarantined = true;
                let block = (a.ptr, a.len);
                self.quarantined_vram.push(block);
            }
        }
        self.release_unused_alloc(handle)
    }

    fn release_unused_alloc(&mut self, handle: u32) -> Result<(), NvError> {
        if let Some(a) = self.hal_allocs.get(&handle).filter(|a| !a.mapped && !a.display_held && a.readers.is_empty()) {
            let charged = if a.quarantined {
                true
            } else if a.kernel_fence > self.dev.completed_fence() && self.dev.fault_va().is_none() {
                self.quarantined_vram.push((a.ptr, a.len));
                true
            } else {
                self.dev.recycle_vram(a.ptr)?;
                false
            };
            let a = self.hal_allocs.remove(&handle).unwrap();
            if !charged {
                if let Some(sess) = self.hal_sessions.get_mut(&a.owner).filter(|s| s.ch == a.origin) { sess.used -= a.len; }
            }
        }
        Ok(())
    }

    fn release_hal_session(&mut self, owner: u64) -> Result<(), NvError> {
        self.end_frame(owner);
        self.deselect_screen_window(owner)?;
        let Some(sess) = self.hal_sessions.remove(&owner) else { return Ok(()) };
        self.domains.remove(&owner);
        self.swaps.retain(|_, s| s.owner != owner);
        // A channel release unmaps all its remaining loans and owned extents.
        let mut kernel = sess.worker_copy;
        for a in self.hal_allocs.values_mut().filter(|a| a.origin == sess.ch) {
            a.owned = false;
            kernel = kernel.max(a.kernel_fence);
        }
        self.retire.0.remove(&sess.ch);
        self.defer(sess.ch, kernel, Retire::Channel(sess.staging.map(|s| s.id)))
    }

    fn defer(&mut self, ch: DomainChannelId, kernel: u64, resource: Retire) -> Result<(), NvError> {
        let domain = self.dev.domain_last_fence(ch).ok_or(NvError::NoDevice)?;
        let deadline_ms = self.hal_wait(WaitChan::Kernel, kernel).deadline_ms;
        self.retire.0.entry(ch).or_default().push_back(Retirement { domain, kernel, deadline_ms, resource });
        Ok(())
    }

    fn reclaim_retired(&mut self, ch: DomainChannelId, resource: Retire) -> Result<(), NvError> {
        match resource {
            Retire::Mapping(handle) => {
                let Some(a) = self.hal_allocs.get_mut(&handle) else { return Ok(()) };
                if a.origin != ch && !a.readers.contains(&ch) { return Ok(()) }
                self.dev.unmap_domain_vram(ch, a.ptr, a.len)?;
                if a.origin == ch { a.mapped = false; } else { a.readers.remove(&ch); }
                self.release_unused_alloc(handle)
            }
            Retire::Channel(staging) => {
                // A failed RM release leaves all references in place.
                self.dev.release_domain_channel(ch)?;
                let mut released = Vec::new();
                for (&h, a) in &mut self.hal_allocs {
                    if a.origin == ch { a.mapped = false; }
                    if a.readers.remove(&ch) || a.origin == ch { released.push(h); }
                }
                for h in released { self.release_unused_alloc(h)?; }
                if let Some(id) = staging { self.dev.release_pinned(id)?; }
                Ok(())
            }
        }
    }

    /// The bridge has one writer. Each turn examines only the active FIFOs
    /// and their completed prefixes, without waiting or taking another lock.
    pub(crate) fn advance_fences(&mut self) -> bool {
        if self.retire.0.is_empty() { return false }
        let kernel = self.dev.completed_fence();
        let now = (self.pal.monotonic_ns)() / 1_000_000;
        let mut retire = std::mem::take(&mut self.retire);
        retire.0.retain(|&ch, queue| {
            let done = self.dev.domain_completed_fence(ch).unwrap_or(0);
            let fault = self.dev.domain_fault_va(ch).is_some();
            while let Some(r) = queue.front() {
                let stopped = fault && !self.shared_graphics_queue();
                if r.kernel > kernel || (r.domain > done && !stopped) {
                    if now < r.deadline_ms && !fault && self.dev.fault_va().is_none() { break }
                    console("HAL retirement fence lost, retaining GPU mappings until teardown");
                    return false;
                }
                if let Err(err) = self.reclaim_retired(ch, queue.pop_front().unwrap().resource) {
                    console(&format!("HAL retirement failed, retaining unreleased resources: {err}"));
                }
            }
            !queue.is_empty()
        });
        self.retire = retire;
        !self.retire.0.is_empty()
    }

    fn read_hal_front(&mut self, owner: u64, source: &ReadSource, p: &mut HalProgress) -> Result<Step<HalOut>, NvError> {
        if p.front.is_none() {
            let ch = self.hal_channel(owner)?;
            let (front, h) = match *source {
                ReadSource::Embedded { handle, w, h, fence, .. } => {
                    let handle = hal_handle(handle)?;
                    let a = self.hal_owned(owner, handle)?;
                    let image = Surface3d::image(a.ptr, w, h, SurfaceFormat::Bgra8)?;
                    if a.kind != AllocKind::SampledTexture || image.byte_len() > a.len || a.quarantined {
                        return Err(NvError::InvalidArg("invalid embedded window allocation"));
                    }
                    if self.dev.domain_completed_fence(ch)? < fence {
                        return Ok(Step::Wait(self.hal_wait(WaitChan::Domain(owner), fence)));
                    }
                    (image, handle)
                }
                ReadSource::Swap(handle) => {
                    let handle = hal_handle(handle)?;
                    // A scratch render does not rotate the swap. Order the readback on
                    // channel zero after the copy that makes the new front visible.
                    if self.screen.as_ref().and_then(|s| s.window.as_ref()).is_some_and(|w| w.owner == owner && w.scratch_pending.is_some()) {
                        self.advance_window_scanout(owner)?;
                        if let Some((_, f)) = self.screen.as_ref().and_then(|s| s.window.as_ref()).and_then(|w| w.scratch_pending) {
                            let wait = if self.dev.domain_completed_fence(ch)? < f { self.hal_wait(WaitChan::Domain(owner), f) }
                                else { self.hal_wait(WaitChan::Kernel, self.dev.last_fence()) };
                            return Ok(Step::Wait(wait));
                        }
                    }
                    let done = self.dev.domain_completed_fence(ch)?;
                    let swap = self.swaps.get_mut(&handle).filter(|s| s.owner == owner).ok_or(NvError::InvalidArg("not this session's swap"))?;
                    swap.chain.poll(done);
                    let Some(front) = swap.chain.front().copied() else { return Ok(Step::Done(HalOut::Front(None))) };
                    let h = swap.bufs.into_iter().find(|h| self.hal_allocs.get(h).is_some_and(|a| a.ptr == front.ptr))
                        .ok_or(NvError::InvalidArg("missing readback surface"))?;
                    (front, h)
                }
            };
            p.rgba.try_reserve_exact(front.w as usize * front.h as usize * 4).map_err(|_| NvError::DmaOutOfMemory)?;
            self.hal_alloc_mut(h)?.reading = true;
            p.front = Some((front, h));
        }
        let (front, h) = p.front.unwrap();
        let staging = self.hal_sessions[&owner].staging.ok_or(NvError::NoDevice)?;
        let pitch = 4 * front.w as usize;
        let done = self.dev.completed_fence();
        while let Some(range) = p.ring.retired(done) {
            let start = p.rgba.len();
            p.rgba.resize(start + range.len(), 0);
            let band = &mut p.rgba[start..];
            self.dev.pinned_read(staging.id, WORKER_BASE + range.start, band)?;
            if matches!(front.format, SurfaceFormat::Bgra8) {
                band.chunks_exact_mut(4).for_each(|t| t.swap(0, 2));
            }
        }
        while p.sent < pitch * front.h as usize {
            let row = (p.sent / pitch) as u32;
            let lines = (front.h - row).min((WORKER_BAND / pitch) as u32);
            let n = lines as usize * pitch;
            let Some(at) = p.ring.room(n, done) else { break };
            let mut copy = ce::BlockLinearCopy::image(&front, staging.gpu_va.0 + (WORKER_BASE + at) as u64, pitch as u32)?;
            copy.origin_y = row;
            copy.height_lines = lines;
            let mut methods = PushBuf::new();
            ce::ce_copy_bl_to_pitch(&mut methods, copy);
            if !self.issue_hal_copy(owner, methods, p, at, n)? {
                return Ok(Step::Wait(self.hal_wait(WaitChan::Kernel, self.dev.last_fence())));
            }
            self.hal_alloc_mut(h)?.kernel_fence = p.copy_fence;
        }
        if let Some(first) = p.ring.oldest() {
            return Ok(Step::Wait(self.hal_wait(WaitChan::Kernel, first)));
        }
        Ok(Step::Done(HalOut::Front(Some((front.w, front.h, std::mem::take(&mut p.rgba))))))
    }

    // --- These never wait: what a frame calls under the HAL's lock ---

    /// The last fence `owner`'s channel completed and where it stopped on a fault, if it did;
    /// None while it has no channel. Never waits.
    pub(crate) fn hal_poll(&mut self, owner: u64) -> Option<(u64, Option<u64>)> {
        let fault = self.domain_fault(owner);
        let ch = self.domains.get(&owner)?.ch;
        Some((self.dev.domain_completed_fence(ch).unwrap_or(0), fault))
    }

    pub(crate) fn shared_graphics_queue(&self) -> bool {
        self.dev.shared_graphics_queue()
    }

    pub(crate) fn hal_debug_state(&self, owner: u64) -> Option<String> {
        let dev = self.dev.debug_state()?;
        let (last, done) = self.domains.get(&owner).map_or((0, 0), |ctx| {
            (
                self.dev.domain_last_fence(ctx.ch).unwrap_or(0),
                self.dev.domain_completed_fence(ctx.ch).unwrap_or(0),
            )
        });
        Some(format!("{dev} dom=({done}/{last})"))
    }

    /// Bytes into a staging buffer, in place. Never waits.
    pub(crate) fn hal_stage(&mut self, staging: PinnedId, offset: usize, bytes: &[u8]) -> Result<(), i32> {
        self.dev.pinned_write(staging, offset, bytes).map_err(nv_errno)
    }

    /// Staging offsets, destinations and lengths, in FIFO order. One domain
    /// fence covers the entire batch. Busy leaves every copy unsubmitted.
    pub(crate) fn hal_upload(&mut self, owner: u64, staging: PinnedId, copies: &[(u64, GpuPtr, u64)], wait_gr: bool) -> Result<Option<u64>, i32> {
        self.hal_channel(owner).map_err(nv_errno)?;
        let ctx = self.domains.get_mut(&owner).ok_or(-ENOENT)?;
        let fence = self.dev.try_upload_batch_on(ctx.ch, staging, copies, wait_gr).map_err(nv_errno)?;
        if let Some(value) = fence { ctx.last_fence = ctx.last_fence.max(value); }
        Ok(fence)
    }

    pub(crate) fn cursor_available(&self) -> bool {
        self.native_display() && self.dev.cursor_available()
    }

    pub(crate) fn cursor_window(&self, owner: u64) -> Option<makepad_hal::Id> {
        if self.dev.output() != makepad_os_nv::OutputMode::Physical || self.output_changing() { return None }
        self.screen.as_ref()?.window.as_ref().filter(|w| w.owner == owner).map(|w| w.window)
    }

    pub(crate) fn capture_cursor(&mut self, owner: u64, staging: PinnedId, at: usize, image: &Surface3d) -> Result<Option<u64>, i32> {
        self.hal_channel(owner).map_err(nv_errno)?;
        let ctx = self.domains.get_mut(&owner).ok_or(-ENOENT)?;
        let fence = self.dev.try_capture_cursor(ctx.ch, staging, at, image).map_err(nv_errno)?;
        if let Some(value) = fence { ctx.last_fence = ctx.last_fence.max(value); }
        Ok(fence)
    }

    pub(crate) fn cursor_image(&self, staging: PinnedId, at: usize, image: &Surface3d, hotspot: [f32; 2]) -> Result<makepad_os_nv::disp_gb202::CursorImage, i32> {
        self.dev.cursor_image(staging, at, image, hotspot).map_err(nv_errno)
    }

    pub(crate) fn update_cursor(&mut self, update: makepad_os_nv::disp_gb202::CursorUpdate<'_>, pos: [i32; 2], visible: bool) -> Result<bool, NvError> {
        self.dev.try_cursor_update(update, pos, visible)
    }

    pub(crate) fn clear_cursor(&mut self) {
        if self.cursor_available() {
            if let Err(error) = self.dev.try_cursor_update(makepad_os_nv::disp_gb202::CursorUpdate::Clear, [0; 2], false) {
                console(&format!("cursor disable failed ({error})"));
            }
        }
    }

    pub(crate) fn hal_upload_rect(&mut self, owner: u64, staging: PinnedId, offset: usize, image: &Surface3d, rect: [u32; 4]) -> Result<Option<u64>, i32> {
        self.hal_channel(owner).map_err(nv_errno)?;
        let ctx = self.domains.get_mut(&owner).ok_or(-ENOENT)?;
        let fence = self.dev.try_upload_image_on(ctx.ch, staging, offset as u64, image, rect).map_err(nv_errno)?;
        if let Some(value) = fence { ctx.last_fence = ctx.last_fence.max(value); }
        Ok(fence)
    }

    pub(crate) fn end_frame(&mut self, owner: u64) {
        if self.continuing == Some(owner) { self.continuing = None; }
    }

    /// The words of 3D methods one `hal_submit` takes at most on `owner`'s channel.
    pub(crate) fn hal_submit_words(&self, owner: u64) -> Result<usize, i32> {
        let ch = self.domains.get(&owner).map(|c| c.ch).ok_or(-ENOENT)?;
        self.dev.domain_3d_submit_words(ch).map_err(nv_errno)
    }

    /// 3D methods on `owner`'s own channel behind one doorbell (`NvDevice::try_submit_3d_on`).
    /// `Ok(None)`: no room until the GPU is done with earlier work. Never waits.
    pub(crate) fn hal_submit(&mut self, owner: u64, methods: &PushBuf, more: bool) -> Result<Option<u64>, i32> {
        if self.continuing.is_some_and(|active| active != owner) { return Ok(None) }
        let ch = self.domains.get(&owner).map(|c| c.ch).ok_or(-ENOENT)?;
        let fence = self.dev.try_submit_3d_on(ch, methods).map_err(nv_errno)?;
        if let Some(f) = fence {
            self.continuing = (more && self.native_display()).then_some(owner);
            let ctx = self.domains.get_mut(&owner).unwrap();
            ctx.last_fence = ctx.last_fence.max(f);
        }
        Ok(fence)
    }

    /// The frames `owner`'s swap chains have shown, each chain told what its channel has
    /// completed first. Never waits.
    pub(crate) fn hal_flips(&mut self, owner: u64) -> u64 {
        let Some(ch) = self.domains.get(&owner).map(|c| c.ch) else { return 0 };
        let done = self.dev.domain_completed_fence(ch).unwrap_or(0);
        let mut flips = 0;
        for swap in self.swaps.values_mut().filter(|s| s.owner == owner) {
            swap.chain.poll(done);
            flips += swap.chain.flips();
        }
        flips
    }

    /// Current direct-scanout mode `(w, h, format)` if a live `ScreenPresenter` is open.
    pub(crate) fn screen_mode(&self) -> Option<(u32, u32, SurfaceFormat)> {
        let s = self.screen.as_ref()?;
        if s.state != ScanoutState::Live || self.dev.scanout_state() != ScanoutState::Live {
            return None;
        }
        let mode = s.chain.buffers()[0];
        Some((mode.w, mode.h, mode.format))
    }

    pub(crate) fn screen_beat_ns(&self) -> u64 {
        const DEFAULT_BEAT_NS: u64 = 16_666_667;
        self.dev.scanout_interval_ns().unwrap_or(DEFAULT_BEAT_NS)
    }

    /// The output's refresh as timed, 0 while its frames have not been: never assumed.
    pub(crate) fn screen_refresh_hz(&self) -> f64 {
        self.dev.scanout_interval_ns().filter(|&ns| ns != 0).map_or(0.0, |ns| 1e9 / ns as f64)
    }

    /// The monitor and the modes it can be switched to, where the driver reads them.
    pub(crate) fn display_inventory(&self) -> Option<DisplayInventory> {
        self.dev.display_inventory()
    }

    /// Most recently submitted GPU-completed scanout front surface in VRAM, for zero-copy
    /// hardware NVENC capture (`FORMAT_BGRA8888`, `handle == 0`).
    pub(crate) fn active_scanout_front(&self) -> Option<Surface3d> {
        let s = self.screen.as_ref()?;
        if s.state != ScanoutState::Live || self.dev.scanout_state() != ScanoutState::Live {
            return None;
        }
        if let Some(w) = &s.window {
            if let Some(surf) = w.frames.iter().rev().find(|f| {
                f.sequence.is_some()
                    || self.dev.domain_completed_fence(f.channel).is_ok_and(|d| d >= f.render_fence)
            }).map(|f| f.surface) {
                return Some(surf);
            }
        }
        Some(s.last_frame)
    }

    /// Graphics work is already in GR submission order. Only the producer's
    /// final detile needs an explicit CE acquire before NV12 conversion.
    fn latest_submitted_scanout_front(&self) -> Option<(Surface3d, u64)> {
        let s = self.screen.as_ref()?;
        if s.state != ScanoutState::Live || self.dev.scanout_state() != ScanoutState::Live {
            return None;
        }
        let latest = match &s.window {
            Some(w) => w.frames.back().map(|f| (f.surface, f.channel, f.render_fence)),
            None => s.pending.map(|(surface, fence)| (surface, s.channel, fence)),
        };
        if let Some((surface, channel, fence)) = latest {
            if let Some(seq) = self.dev.nvenc_wait_ce_seq(channel, fence) {
                return Some((surface, seq));
            }
        }
        self.active_scanout_front().map(|front| (front, 0))
    }

    /// Owner currently holding `ScreenPresenter.window`, if any.
    pub(crate) fn screen_window_owner(&self) -> Option<u64> {
        self.screen.as_ref()?.window.as_ref().map(|w| w.owner)
    }

    fn direct_window_mode(&self) -> Result<Surface3d, NvError> {
        let s = self.screen.as_ref().ok_or(NvError::NoDevice)?;
        if s.state != ScanoutState::Live || self.dev.scanout_state() != ScanoutState::Live ||
            s.window.is_some() || s.handback.is_some() || s.pending.is_some() || s.acquired.is_some() ||
            s.copy_fence != 0 || s.gop_queued || s.gop_ready {
            return Err(NvError::InvalidArg("display unavailable for direct window scanout"));
        }
        Ok(s.chain.buffers()[0])
    }

    fn transfer_window_mode(&self, from_owner: u64) -> Result<Surface3d, NvError> {
        let s = self.screen.as_ref().ok_or(NvError::NoDevice)?;
        if s.state != ScanoutState::Live || self.dev.scanout_state() != ScanoutState::Live ||
            s.handback.is_some() || s.pending.is_some() || s.acquired.is_some() ||
            s.copy_fence != 0 || s.gop_queued || s.gop_ready {
            return Err(NvError::InvalidArg("display unavailable for direct window transfer"));
        }
        let Some(prev) = s.window.as_ref() else {
            return Err(NvError::InvalidArg("no active direct window to transfer"));
        };
        if prev.owner != from_owner || prev.scratch_acquired || prev.scratch_pending.is_some() ||
            prev.scratch_copying || prev.copying_handle.is_some() {
            return Err(NvError::InvalidArg("current direct window is not eligible for transfer"));
        }
        Ok(s.chain.buffers()[0])
    }

    fn validate_scratch(
        &self,
        owner: u64,
        ch: DomainChannelId,
        scratch_handle: u32,
        mode: Surface3d,
    ) -> Result<Surface3d, NvError> {
        let sa = self.hal_owned(owner, scratch_handle)?;
        if sa.origin != ch || sa.kind != AllocKind::Image {
            return Err(NvError::InvalidArg("direct window scratch must be an owned image"));
        }
        if sa.len < Surface3d::blocklinear_bytes(mode.w, mode.h, mode.format) {
            return Err(NvError::InvalidArg("direct window scratch smaller than display mode"));
        }
        if sa.display_held || sa.quarantined || !sa.readers.is_empty() {
            return Err(NvError::InvalidArg("direct window scratch is busy or quarantined"));
        }
        if sa.kernel_fence > self.dev.completed_fence() && self.dev.fault_va().is_none() {
            return Err(NvError::InvalidArg("direct window scratch zeroing has not completed"));
        }
        if self.swaps.values().any(|sw| sw.bufs.contains(&scratch_handle)) {
            return Err(NvError::InvalidArg("direct window scratch aliases a swap buffer"));
        }
        Surface3d::color_blocklinear(sa.ptr, mode.w, mode.h, mode.format)
    }

    /// The frames a display that takes this swap chain over has to show, and the completed
    /// render fence they were found at. A frame committed before the take-over was not queued
    /// for the display (`queue_window_flip`), so one that still renders is among them.
    fn validate_initial_swap(
        &self,
        owner: u64,
        ch: DomainChannelId,
        swap_h: u32,
        mode: Surface3d,
    ) -> Result<(u64, VecDeque<WindowFlip>), NvError> {
        let sw = self.swaps.get(&swap_h).filter(|sw| sw.owner == owner)
            .ok_or(NvError::InvalidArg("direct window swap not owned by session"))?;
        let sm = sw.chain.buffers()[0];
        if (sm.w, sm.h, sm.format) != (mode.w, mode.h, mode.format) {
            return Err(NvError::InvalidArg("direct window swap does not match display mode"));
        }
        let done = self.dev.domain_completed_fence(ch)?;
        let mut chain = sw.chain.clone();
        chain.poll(done);
        if chain.front().is_none() {
            return Err(NvError::InvalidArg("direct window swap has no completed front"));
        }
        let frames = chain.unread().map(|(surface, fence)| {
            let handle = sw.bufs.into_iter().find(|h| {
                self.hal_allocs.get(h).is_some_and(|a| {
                    a.ptr == surface.ptr && a.owner == owner && a.origin == ch && a.owned && !a.display_held && !a.quarantined
                })
            }).ok_or(NvError::InvalidArg("direct window swap frame allocation unavailable"))?;
            Ok(WindowFlip { handle, channel: ch, render_fence: fence.unwrap_or(done), surface, sequence: None })
        }).collect::<Result<_, NvError>>()?;
        Ok((done, frames))
    }

    /// Non-blocking initial direct-window selection using a pre-allocated, pre-zeroed
    /// `scratch_handle` owned by `owner` (from `HalOp::Alloc`). If `initial_swap` is
    /// `Some(swap)` with a completed front matching the display mode, queues & polls it
    /// immediately. Never waits.
    pub(crate) fn select_screen_window_with_scratch(
        &mut self,
        owner: u64,
        window: makepad_hal::Id,
        initial_swap: Option<u32>,
        scratch_handle: u32,
        beat_ns: u64,
    ) -> Result<(), NvError> {
        // Phase 1: Fail-closed validation (zero mutation before all checks pass).
        let mode = self.direct_window_mode()?;
        let ch = self.hal_channel(owner)?;
        if self.dev.domain_fault_va(ch).is_some() {
            return Err(NvError::InvalidArg("direct window owner channel faulted"));
        }
        let scratch = self.validate_scratch(owner, ch, scratch_handle, mode)?;
        let initial = match initial_swap {
            Some(sw_h) => Some((sw_h, self.validate_initial_swap(owner, ch, sw_h, mode)?)),
            None => None,
        };

        // Phase 2: Atomic installation.
        let frames = initial.map_or_else(VecDeque::new, |(sw_h, (done, frames))| self.take_swap_frames(sw_h, done, frames));
        let has_initial = !frames.is_empty();
        self.grant_screen_quota(owner);
        self.screen.as_mut().unwrap().window = Some(DirectWindow {
            owner,
            window,
            scratch_handle,
            scratch,
            scratch_acquired: false,
            scratch_pending: None,
            scratch_copying: false,
            copying_handle: None,
            logged_mismatch: false,
            frames,
            submitted: 0,
            beat_ns,
            last_vblank_ns: None,
            handoff: None,
        });
        if has_initial {
            self.poll_window_flip()?;
        }
        Ok(())
    }

    /// Non-blocking atomic handoff of direct scanout from `from_owner` to `(to_owner, to_window)`
    /// using a pre-allocated, pre-zeroed `scratch_handle` owned by `to_owner`.
    /// Never waits and never flips `s.chain.front()`.
    pub(crate) fn transfer_screen_window_with_scratch(
        &mut self,
        from_owner: u64,
        to_owner: u64,
        to_window: makepad_hal::Id,
        to_swap: Option<u32>,
        scratch_handle: u32,
        beat_ns: u64,
    ) -> Result<(), NvError> {
        // Phase 1: Fail-closed validation (zero mutation before all checks pass).
        if from_owner == to_owner {
            return Err(NvError::InvalidArg("direct window transfer requires distinct owners"));
        }
        let mode = self.transfer_window_mode(from_owner)?;
        let to_ch = self.hal_channel(to_owner)?;
        if self.dev.domain_fault_va(to_ch).is_some() {
            return Err(NvError::InvalidArg("direct window transfer target channel faulted"));
        }
        let scratch = self.validate_scratch(to_owner, to_ch, scratch_handle, mode)?;
        let initial = match to_swap {
            Some(sw_h) => Some((sw_h, self.validate_initial_swap(to_owner, to_ch, sw_h, mode)?)),
            None => None,
        };

        // Phase 2: Atomic swap & retirement setup (infallible under GPU_BRIDGE).
        self.clear_cursor();
        let prev = self.screen.as_mut().unwrap().window.take().unwrap();
        let mut held: Vec<(u32, Surface3d)> = Vec::new();
        let mut retiring_scratches: Vec<(u64, u32, DomainChannelId, u64)> = Vec::new();
        if let Some(prev_ho) = prev.handoff {
            held.extend(prev_ho.held);
            retiring_scratches.extend(prev_ho.retiring_scratches);
        }
        let mut unsent: Vec<u32> = Vec::new();
        for f in prev.frames {
            if f.sequence.is_some() {
                held.push((f.handle, f.surface));
            } else {
                unsent.push(f.handle);
            }
        }
        if let Some(a) = self.hal_allocs.get(&prev.scratch_handle) {
            let fence = self.dev.domain_last_fence(a.origin).unwrap_or(0);
            retiring_scratches.push((prev.owner, prev.scratch_handle, a.origin, fence));
        }
        if let Some(&(_, surf)) = held.last() {
            self.screen.as_mut().unwrap().last_frame = surf;
        }
        let handoff = (!held.is_empty() || !retiring_scratches.is_empty()).then_some(WindowHandoff {
            held,
            latch_seq: None,
            retiring_scratches,
        });

        let new_frames = initial.map_or_else(VecDeque::new, |(sw_h, (done, frames))| self.take_swap_frames(sw_h, done, frames));

        self.grant_screen_quota(to_owner);
        self.screen.as_mut().unwrap().window = Some(DirectWindow {
            owner: to_owner,
            window: to_window,
            scratch_handle,
            scratch,
            scratch_acquired: false,
            scratch_pending: None,
            scratch_copying: false,
            copying_handle: None,
            logged_mismatch: false,
            frames: new_frames,
            submitted: 0,
            beat_ns,
            last_vblank_ns: None,
            handoff,
        });

        for h in unsent {
            self.release_display_alloc(h, false)?;
        }
        self.poll_window_flip()
    }

    /// The display holds the frames `validate_initial_swap` found from here on.
    fn take_swap_frames(&mut self, swap: u32, done: u64, frames: VecDeque<WindowFlip>) -> VecDeque<WindowFlip> {
        self.swaps.get_mut(&swap).unwrap().chain.poll(done);
        for f in &frames {
            self.hal_allocs.get_mut(&f.handle).unwrap().display_held = true;
        }
        frames
    }

    fn take_ready_scratches(
        dev: &mut NvDevice<'static, PalNvTransport>,
        hal_allocs: &BTreeMap<u32, HalAllocation>,
        copy_fence: u64,
        scratches: &mut Vec<(u64, u32, DomainChannelId, u64)>,
    ) -> Vec<(u64, u32, DomainChannelId)> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < scratches.len() {
            let (old_owner, h, old_ch, fence) = scratches[i];
            let gone_or_unowned = hal_allocs
                .get(&h)
                .is_none_or(|a| !a.owned || a.owner != old_owner || a.origin != old_ch);
            let done = gone_or_unowned
                || ((dev.domain_completed_fence(old_ch).is_ok_and(|d| d >= fence)
                    || dev.domain_fault_va(old_ch).is_some())
                    && (dev.completed_fence() >= copy_fence || dev.fault_va().is_some()));
            if done {
                scratches.swap_remove(i);
                if !gone_or_unowned {
                    ready.push((old_owner, h, old_ch));
                }
            } else {
                i += 1;
            }
        }
        ready
    }

    pub(crate) fn acquire_window_target(&mut self, owner: u64, window: makepad_hal::Id, swap: u32) -> Result<Option<Surface3d>, i32> {
        if let Some(back) = self.swap_acquire(owner, swap)? { return Ok(Some(back)) }
        let Some(s) = &mut self.screen else { return Ok(None) };
        let Some(w) = s.window.as_mut().filter(|w| (w.owner, w.window) == (owner, window)) else { return Ok(None) };
        let mode = self.swaps.get(&swap).ok_or(-ENOENT)?.chain.buffers()[0];
        if matches!(s.state, ScanoutState::Degraded | ScanoutState::Unknown) && s.copy_fence == 0 &&
            !w.scratch_acquired && w.scratch_pending.is_none() && !w.scratch_copying &&
            (mode.w, mode.h, mode.format) == (w.scratch.w, w.scratch.h, w.scratch.format) {
            w.scratch_acquired = true;
            return Ok(Some(w.scratch));
        }
        Ok(None)
    }

    // A partially submitted frame may resume after the presenter was closed or deselected.
    pub(crate) fn window_target_active(&self, owner: u64, swap: u32, surface: Surface3d) -> bool {
        self.swaps.get(&swap).is_some_and(|s| s.owner == owner && s.chain.buffers().contains(&surface)) ||
            self.screen.as_ref().and_then(|s| s.window.as_ref())
                .is_some_and(|w| w.owner == owner && w.scratch_acquired && w.scratch == surface)
    }

    pub(crate) fn swap_cancel(&mut self, owner: u64, surface: Surface3d) {
        if let Some(w) = self.screen.as_mut().and_then(|s| s.window.as_mut()).filter(|w| w.owner == owner && w.scratch == surface) {
            w.scratch_acquired = false;
        }
    }

    pub(crate) fn commit_window_target(&mut self, owner: u64, window: makepad_hal::Id, swap: u32, surface: Surface3d, fence: u64) -> Result<bool, NvError> {
        if let Some(w) = self.screen.as_mut().and_then(|s| s.window.as_mut()).filter(|w| (w.owner, w.window) == (owner, window) && w.scratch == surface) {
            if !w.scratch_acquired { return Ok(false) }
            let ch = self.hal_sessions.get(&owner).ok_or(NvError::NoDevice)?.ch;
            w.scratch_acquired = false;
            w.scratch_pending = Some((ch, fence));
            return Ok(true);
        }
        let committed = self.swap_commit(owner, swap, fence);
        #[cfg(feature = "cpu-gop")]
        if committed == Ok(true) {
            if let Some(cpu) = primary_nv().tx.get().and_then(|tx| tx.cpu.as_deref()) {
                // A software submission executes synchronously. Check the actual channel
                // fence before exposing the image, including a possible shader fault.
                let ch = self.hal_channel(owner)?;
                self.dev.poll_events()?;
                if self.dev.domain_fault_va(ch).is_some() || self.dev.domain_completed_fence(ch)? < fence {
                    return Err(NvError::Mmu("software render did not retire"));
                }
                let base = self.dev.bar1_offset(surface.ptr).ok_or(NvError::InvalidArg("software surface outside VRAM"))?;
                cpu.with_hw(|_, mem| {
                    let src = mem.vram.get(base as usize..).ok_or(NvError::InvalidArg("software window outside VRAM"))?;
                    read_software_pixels(surface, src, &mut self.gop_pixels)?;
                    cpu_gop::present(self.pal, &self.gop_pixels, 0, Surface3d { pitch: surface.w * 4, layout: makepad_os_nv::surface::SurfaceLayout::Pitch, ..surface })
                })?;
            }
        }
        if committed == Ok(true) && self.queue_window_flip(owner, window, swap, surface, fence)? {
            self.poll_window_flip()?;
        }
        Ok(committed == Ok(true))
    }

    /// Take the display hold before offering the queue to the presenter.
    fn queue_window_flip(&mut self, owner: u64, window: makepad_hal::Id, swap: u32, surface: Surface3d, render_fence: u64) -> Result<bool, NvError> {
        let Some(w) = self.screen.as_mut().and_then(|s| s.window.as_mut()).filter(|w| (w.owner, w.window) == (owner, window)) else { return Ok(false) };
        let mode = w.scratch;
        if (surface.w, surface.h, surface.format) == (mode.w, mode.h, mode.format) {
            if let Some(chain) = self.swaps.get(&swap).filter(|s| s.owner == owner) {
                for handle in chain.bufs {
                    if let Some(a) = self.hal_allocs.get_mut(&handle).filter(|a| a.ptr == surface.ptr && a.owner == owner && a.owned) {
                        a.display_held = true;
                        w.frames.push_back(WindowFlip { handle, channel: a.origin, surface, render_fence, sequence: None });
                        return Ok(true);
                    }
                }
            }
        }
        if !w.logged_mismatch {
            w.logged_mismatch = true;
            console("selected window no longer has a matching display surface; returning to the compositor");
        }
        self.deselect_screen_window(owner)?;
        Ok(false)
    }

    fn deselect_screen_window(&mut self, owner: u64) -> Result<(), NvError> {
        if self.screen_window_owner() != Some(owner) { return Ok(()) }
        self.clear_cursor();
        let s = self.screen.as_mut().unwrap();
        let w = s.window.take().unwrap();
        // last_frame must remain readable even if the guest closes before the next tick.
        s.last_frame = w.frames.iter().rev().find(|f| f.sequence.is_some()).map(|f| f.surface)
            .or_else(|| w.handoff.as_ref().and_then(|ho| ho.held.last().map(|&(_, surf)| surf)))
            .or_else(|| s.chain.front().copied()).unwrap_or(s.chain.buffers()[0]);
        let hb = s.handback.get_or_insert_with(WindowHandback::default);
        if let Some(ho) = w.handoff {
            hb.held.extend(ho.held.into_iter().map(|(h, _)| h));
            hb.retiring_scratches.extend(ho.retiring_scratches);
        }
        hb.held.extend(w.frames.iter().filter(|f| f.sequence.is_some()).map(|f| f.handle));
        if let Some(a) = self.hal_allocs.get(&w.scratch_handle) {
            // Includes work issued before a partial frame was cancelled. A resumed
            // submit checks window_target_active before touching a revoked target.
            let fence = self.dev.domain_last_fence(a.origin).unwrap_or(0);
            hb.retiring_scratches.push((owner, w.scratch_handle, a.origin, fence));
        }
        for h in w.copying_handle.into_iter().chain(w.frames.into_iter().filter(|f| f.sequence.is_none()).map(|f| f.handle)) {
            self.release_display_alloc(h, false)?;
        }
        self.poll_window_handback()
    }

    fn poll_window_handback(&mut self) -> Result<(), NvError> {
        let Some(s) = self.screen.as_mut() else { return Ok(()) };
        let Some(hb) = s.handback.as_mut() else { return Ok(()) };
        let mut release = Vec::new();
        if hb.handback_seq.is_some_and(|n| self.dev.flip_completed() >= n) {
            release = std::mem::take(&mut hb.held);
        } else if !hb.held.is_empty() && hb.handback_seq.is_none() && s.state == ScanoutState::Live &&
            s.copy_fence == 0 && s.pending.is_none() && s.acquired.is_none() {
            let target = s.chain.front().copied().unwrap_or(s.chain.buffers()[0]);
            let (state, done, flip) = self.dev.poll_scanout(Some(&target))?;
            s.reader_done = done;
            if state == ScanoutState::Live {
                if let Some(seq) = flip {
                    hb.handback_seq = Some(seq);
                    s.front_sent = seq;
                    s.chain.mark_read(seq + 1);
                    s.last_frame = target;
                }
            }
            s.update_state(state);
        }
        let s = self.screen.as_mut().unwrap();
        let copy_fence = s.copy_fence;
        let hb = s.handback.as_mut().unwrap();
        let retire = Self::take_ready_scratches(&mut self.dev, &self.hal_allocs, copy_fence, &mut hb.retiring_scratches);
        if hb.held.is_empty() && hb.retiring_scratches.is_empty() { s.handback = None; }
        for h in release { self.release_display_alloc(h, false)?; }
        for (old_owner, h, old_ch) in retire {
            if self.hal_allocs.get(&h).is_some_and(|a| a.owned && a.owner == old_owner && a.origin == old_ch) {
                self.retire_hal_alloc(old_owner, h)?;
            }
        }
        Ok(())
    }

    fn poll_presenter(&mut self) -> Result<(), NvError> {
        let s = self.screen.as_mut().ok_or(NvError::NoDevice)?;
        s.poll(&mut self.dev)?;
        self.poll_window_flip()?;
        self.poll_window_handback()
    }

    pub(crate) fn advance_window_scanout(&mut self, owner: u64) -> Result<(), NvError> {
        if self.screen.as_ref().is_some_and(|s| s.handback.is_some() || s.window.as_ref().is_some_and(|w| w.owner == owner)) {
            self.poll_presenter()?;
        }
        Ok(())
    }

    pub(crate) fn window_scanout_interval(&self, owner: u64) -> Option<u64> {
        let s = self.screen.as_ref()?;
        let w = s.window.as_ref().filter(|w| w.owner == owner)?;
        let pending = w.scratch_pending.is_some() || w.scratch_copying || s.copy_fence != 0 ||
            w.handoff.is_some() || w.frames.len() > 1 ||
            w.frames.front().is_some_and(|f| f.sequence.is_none_or(|n| n > s.reader_done));
        pending.then(|| {
            let beat = w.beat_ns.max(1);
            if self.dev.scanout_wakes_on_latch() {
                // A stopped display can skip both its semaphore and its IRQ.
                // Check the latch deadline even if no further work arrives.
                beat.saturating_mul(makepad_os_nv::disp::LATCH_BOUND_PERIODS).saturating_add(1)
            } else {
                // Follow the last observed refresh phase when there is no
                // hardware wake source (including virtual displays).
                w.last_vblank_ns.map_or(beat, |last| beat - (self.pal.monotonic_ns)().saturating_sub(last) % beat)
            }
        })
    }

    pub(crate) fn last_vblank_ns(&self) -> Option<u64> {
        self.screen.as_ref()?.window.as_ref()?.last_vblank_ns
    }

    /// The submitted prefix belongs to the display. Of the following renders
    /// on this FIFO channel, keep the newest completed one and any still in flight.
    fn discard_superseded(&mut self, ch: DomainChannelId, render_done: u64) -> Result<(), NvError> {
        let Some(w) = self.screen.as_ref().and_then(|s| s.window.as_ref()) else { return Ok(()) };
        let Some(first) = w.frames.iter().position(|f| f.sequence.is_none()) else { return Ok(()) };
        let ready = w.frames.iter().skip(first).take_while(|f| f.channel == ch && f.render_fence <= render_done).count();
        for _ in 1..ready {
            let w = self.screen.as_mut().unwrap().window.as_mut().unwrap();
            let old = w.frames.remove(first).unwrap();
            self.release_display_alloc(old.handle, false)?;
        }
        Ok(())
    }

    /// The guest renders on its own channel. Only a later display latch releases
    /// a scanned target; a fallback copy instead releases its source at the CE fence.
    fn poll_window_flip(&mut self) -> Result<(), NvError> {
        let Some(s) = self.screen.as_mut() else { return Ok(()) };
        let Some(w) = s.window.as_ref() else { return Ok(()) };
        let owner = w.owner;
        let Some(ch) = self.hal_sessions.get(&owner).map(|s| s.ch) else { return self.deselect_screen_window(owner) };
        let Ok(render_done) = self.dev.domain_completed_fence(ch) else { return self.deselect_screen_window(owner) };
        if self.dev.domain_fault_va(ch).is_some() { return self.deselect_screen_window(owner) }
        let (state, done, _) = self.dev.poll_scanout(None)?;
        if done > s.reader_done && w.frames.iter().any(|f| f.sequence == Some(done)) {
            s.window.as_mut().unwrap().last_vblank_ns = Some((self.pal.monotonic_ns)());
        }
        s.reader_done = done;
        // A late latch may recover during a fallback render or copy. Finish that
        // frame before re-establishing the direct reader and releasing buffers.
        let recovering = s.state == ScanoutState::Degraded && state == ScanoutState::Live;
        if !recovering { s.update_state(state); }
        let w = s.window.as_mut().unwrap();
        if s.copy_fence != 0 {
            if self.dev.fault_va().is_some() { return Err(NvError::Mmu("the screen copy channel stopped")) }
            if self.dev.completed_fence() < s.copy_fence { return Ok(()) }
            s.copy_fence = 0;
            w.scratch_copying = false;
            s.gop_ready |= std::mem::take(&mut s.gop_queued);
            if let Some(h) = w.copying_handle.take() { return self.release_display_alloc(h, false) }
        }
        // Retire carried-over buffers and scratches from a prior direct-window owner once
        // the new owner's first accepted flip has latched (and s.copy_fence == 0).
        let mut release_handoff = Vec::new();
        let mut retire_scratches = Vec::new();
        if let Some(ho) = w.handoff.as_mut() {
            if (s.state == ScanoutState::Live || recovering) && ho.latch_seq.is_some_and(|n| done >= n) {
                release_handoff = std::mem::take(&mut ho.held);
                ho.latch_seq = None;
            }
            retire_scratches = Self::take_ready_scratches(&mut self.dev, &self.hal_allocs, s.copy_fence, &mut ho.retiring_scratches);
            if ho.held.is_empty() && ho.retiring_scratches.is_empty() {
                w.handoff = None;
            }
        }
        for (h, _) in release_handoff {
            self.release_display_alloc(h, false)?;
        }
        for (old_owner, h, old_ch) in retire_scratches {
            if self.hal_allocs.get(&h).is_some_and(|a| a.owned && a.owner == old_owner && a.origin == old_ch) {
                self.retire_hal_alloc(old_owner, h)?;
            }
        }
        let s = self.screen.as_mut().unwrap();
        let w = s.window.as_mut().unwrap();
        let can_flip = s.state == ScanoutState::Live ||
            (recovering && !w.scratch_acquired && w.scratch_pending.is_none());
        if can_flip && w.frames.get(1).and_then(|f| f.sequence).is_some_and(|n| done >= n) {
            let h = w.frames.pop_front().unwrap().handle;
            self.release_display_alloc(h, false)?;
        }
        self.discard_superseded(ch, render_done)?;
        let s = self.screen.as_mut().unwrap();
        let w = s.window.as_mut().unwrap();
        let unsent = w.frames.iter().position(|f| f.sequence.is_none());
        let ready = unsent.filter(|&i| w.frames[i].channel == ch && render_done >= w.frames[i].render_fence);
        if can_flip {
            // At most one outstanding flip. Offer the newest ready surface in
            // this same poll when the previous flip latches.
            if s.front_sent > done { return Ok(()) }
            let index = unsent.filter(|&i| w.frames[i].channel == ch).or_else(|| (recovering && w.frames.front().is_some_and(|f| f.sequence.is_some())).then_some(0));
            let Some(i) = index else { return Ok(()) };
            let frame = &mut w.frames[i];
            let (state, done, flip) = self.dev.poll_rendered_scanout(&frame.surface, ch, frame.render_fence)?;
            s.reader_done = done;
            if let Some(seq) = flip {
                if frame.sequence.is_none() { w.submitted += 1; }
                frame.sequence = Some(seq);
                s.front_sent = seq;
                s.last_frame = frame.surface;
                if let Some(ho) = w.handoff.as_mut() {
                    ho.latch_seq.get_or_insert(seq);
                }
            }
            s.update_state(state);
            if state == ScanoutState::Live { return Ok(()) }
        }
        let w = s.window.as_mut().unwrap();
        if !matches!(s.state, ScanoutState::Unknown | ScanoutState::Degraded) || s.gop_ready { return Ok(()) }
        // An older queued swap precedes any render into scratch.
        let (src, handle) = if let Some(i) = ready {
            (w.frames[i].surface, w.frames[i].handle)
        } else if unsent.is_none() && w.scratch_pending.is_some_and(|(channel, f)| channel == ch && render_done >= f) {
            (w.scratch, w.scratch_handle)
        } else { return Ok(()) };
        let mut methods = PushBuf::new();
        let mut copied = 0;
        for frame in w.frames.iter().filter(|f| f.sequence.is_some() && f.surface.ptr != src.ptr) {
            copied += src.byte_len();
            src.copy_to(&mut methods, &frame.surface)?;
        }
        for (_, surf) in w.handoff.iter().flat_map(|ho| ho.held.iter()).filter(|(_, surf)| surf.ptr != src.ptr) {
            copied += src.byte_len();
            src.copy_to(&mut methods, surf)?;
        }
        let gop = s.state == ScanoutState::Unknown;
        if gop {
            copied += u64::from(src.w) * u64::from(src.h) * 4;
            ScreenPresenter::copy_to_gop(s.staging, &mut methods, &src)?;
        }
        if methods.words.is_empty() {
            if let Some(i) = ready {
                w.frames.remove(i);
                return self.release_display_alloc(handle, false);
            }
            w.scratch_pending = None;
            return Ok(());
        }
        if let Some(f) = self.dev.try_kernel_copy(methods)? {
            if let Some(i) = ready {
                w.frames.remove(i);
                w.copying_handle = Some(handle);
            } else {
                w.scratch_pending = None;
                w.scratch_copying = true;
            }
            s.copy_fence = f;
            s.gop_queued = gop;
            s.last_frame = src;
            s.copied_bytes += copied;
            for h in w.frames.iter().filter(|dst| dst.sequence.is_some()).map(|dst| dst.handle)
                .chain(w.handoff.iter().flat_map(|ho| ho.held.iter().map(|&(h, _)| h)))
                .chain([handle])
            {
                if let Some(a) = self.hal_allocs.get_mut(&h) { a.kernel_fence = f; }
            }
        }
        Ok(())
    }
}

// =============================================================================================
// Slice 4A: the window manager's GPU compositor
// =============================================================================================

#[cfg(feature = "selftest")]
pub(crate) use selftest_s4::{
    compositor_active, gpu_buffer_of, gpu_iso_view, s4a_gpu_down, s4a_gpu_up, s4b_gpu_down,
    s4b_gpu_up, s4b_gpu_wx_probe, wm_compose, wm_gpu_counts, GpuIsoView, WmComposeOp, WmGpuCounts,
    WmSrc, WM_OP_BLIT_CHROME, WM_OP_BLIT_SURFACE, WM_OP_FILL,
};

#[cfg(feature = "selftest")]
mod selftest_s4 {
use super::selftest_s3f_s6b::{persist_kernel, store_container, GateKernel};
use super::*;

/// A window's content where its surface shows nothing (the value of
/// `os/wm/src/compositor.rs`).
const WM_CONTENT_EMPTY: u32 = 0x0018_1818;
/// The scene's operation kinds (`os/wm/src/surface.rs`).
pub(crate) const WM_OP_FILL: u32 = 1;
pub(crate) const WM_OP_BLIT_SURFACE: u32 = 2;
pub(crate) const WM_OP_BLIT_CHROME: u32 = 3;

/// Where the pixels of one compositor operation come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WmSrc {
    /// None (a fill, or a window with nothing to show: `CONTENT_EMPTY` is drawn).
    Empty,
    /// A domain's VRAM buffer as its surface recorded it (`commit_gpu`): checked against the
    /// bridge's books again every frame, under the bridge's lock.
    Vram { owner: u64, handle: u32, va: u64, pitch: u32 },
    /// This frame's upload atlas from `offset`, rows `pitch` bytes apart (a CPU surface's
    /// pixels, or the window manager's chrome).
    Atlas { offset: u64, pitch: u32 },
}

/// One operation of a scene, its source resolved by `wm_bridge`. Rectangles in screen pixels.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WmComposeOp {
    pub kind: u32,
    pub src: WmSrc,
    pub src_x: u32,
    pub src_y: u32,
    pub dst_x: u32,
    pub dst_y: u32,
    pub width: u32,
    pub height: u32,
    pub color: u32,
    pub alpha: u32,
}

/// The compositor's running counts (`mkp_wm_gpu_stats`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WmGpuCounts {
    pub frames_composed: u64,
    pub graph_replays: u64,
    pub graph_rebuilds: u64,
    pub doorbells: u64,
    pub gpu_surface_blits: u64,
    pub blend_dispatches: u64,
    pub fill_dispatches: u64,
    pub vram_live_allocs: u64,
}

/// The graph of the current scene and what it reads.
struct CachedGraph {
    hash: Option<u64>,
    graph: NvGraph,
    /// The domain buffers it reads: freeing one invalidates the cached commands.
    reads: Vec<u64>,
    gpu_blits: u64,
    blends: u64,
    fills: u64,
}

/// Which engine an operation runs on: work on one engine is ordered, a switch between them
/// needs a barrier.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Engine {
    Copy,
    Compute,
}

/// The composited desktop in VRAM, the pinned memory a frame moves through, the two kernels,
/// and the graph of the current scene.
pub(super) struct GpuCompositor {
    fb_w: u32,
    fb_h: u32,
    vram_fb: GpuPtr,
    /// CPU surfaces' pixels and the chrome of a frame, written by the CPU before the replay.
    atlas: PinnedInfo,
    /// Where the graph's last copy puts the frame for the CPU to read back.
    scanout: PinnedInfo,
    /// The whole frame fits `scanout` (the graph copies it); else the dirty rows go in strips.
    scanout_in_graph: bool,
    fill: (PipelineId, ComputeLayout),
    blend: (PipelineId, ComputeLayout),
    graph: Option<CachedGraph>,
    counts: WmGpuCounts,
    /// The resolved operations of the frame being composed (kept, not made per frame).
    resolved: Vec<WmComposeOp>,
}

/// `a` and `b` (`x, y, w, h`) overlap.
fn rects_meet(a: [u32; 4], b: [u32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

/// Inserts a barrier where one is needed before an operation on `engine` that writes (and
/// a blend also reads) `rect`: after work of the other engine, or after compute work that
/// touched the same pixels.
struct Hazards {
    engine: Option<Engine>,
    written: Vec<[u32; 4]>,
}

impl Hazards {
    fn before(&mut self, cb: &mut NvCmdBuffer, engine: Engine, rect: [u32; 4]) {
        let need = match self.engine {
            None => false,
            Some(e) if e != engine => true,
            Some(_) => engine == Engine::Compute && self.written.iter().any(|&w| rects_meet(w, rect)),
        };
        if need {
            cb.barrier_all();
            self.written.clear();
        }
        self.engine = Some(engine);
        self.written.push(rect);
    }
}

/// The byte just past what a `w x h` read at `(x, y)` of rows `pitch` apart touches (in u64:
/// no sum of the u32 inputs wraps).
fn read_span(x: u32, y: u32, w: u32, h: u32, pitch: u32) -> Option<u64> {
    let last_row = (u64::from(y) + u64::from(h)).checked_sub(1)?;
    last_row.checked_mul(u64::from(pitch))?.checked_add((u64::from(x) + u64::from(w)) * 4)
}

impl GpuBridgeState {
    /// Rebuild before another replay. The compositor owns and retires the old
    /// graph in its usual replacement path, including if this VA is reused.
    pub(super) fn forget_graph_reading(&mut self, ptr: GpuPtr) {
        if let Some(graph) = self.compositor.as_mut().and_then(|c| c.graph.as_mut()) {
            if graph.reads.contains(&ptr.0) { graph.hash = None; }
        }
    }

    /// The compositor set up for a `fb_w x fb_h` screen with its two kernels (decoded from
    /// their containers).
    fn init_compositor(&mut self, fb_w: u32, fb_h: u32, fill: &GateKernel, blend: &GateKernel) -> Result<String, String> {
        ensure(self.compositor.is_none(), || "the compositor is up already".into())?;
        let fb_bytes = u64::from(fb_w) * u64::from(fb_h) * 4;
        ensure(fb_w > 0 && fb_h > 0 && fb_w <= 1 << 14 && fb_h <= 1 << 14, || format!("a {fb_w}x{fb_h} screen"))?;
        let mut ids: Vec<PipelineId> = Vec::new();
        let mut made = || -> Result<GpuCompositor, String> {
            let mut pipe = |dev: &mut NvDevice<'static, PalNvTransport>, k: &GateKernel| -> Result<(PipelineId, ComputeLayout), String> {
                let kernel = dev.upload_kernel_binary(&k.bin).map_err(e)?;
                let id = dev.register_kernel(kernel);
                ids.push(id);
                Ok((id, k.layout.clone()))
            };
            let fill = pipe(&mut self.dev, fill)?;
            let blend = pipe(&mut self.dev, blend)?;
            let vram_fb = self.dev.alloc_vram(fb_bytes, 4096).map_err(e)?;
            let atlas = match self.dev.alloc_pinned(PRESENT_STRIP_BYTES, 0) {
                Ok(a) => a,
                Err(err) => {
                    let _ = self.dev.free_vram(vram_fb);
                    return Err(e(err));
                }
            };
            let scanout = match self.dev.alloc_pinned(PRESENT_STRIP_BYTES, 0) {
                Ok(s) => s,
                Err(err) => {
                    let _ = self.dev.free_pinned(atlas.id);
                    let _ = self.dev.free_vram(vram_fb);
                    return Err(e(err));
                }
            };
            Ok(GpuCompositor {
                fb_w,
                fb_h,
                vram_fb,
                atlas,
                scanout,
                scanout_in_graph: fb_bytes <= PRESENT_STRIP_BYTES as u64,
                fill,
                blend,
                graph: None,
                counts: WmGpuCounts::default(),
                resolved: Vec::with_capacity(128),
            })
        };
        let c = match made() {
            Ok(c) => c,
            Err(why) => {
                for id in ids {
                    let _ = self.dev.unregister_kernel(id);
                }
                return Err(why);
            }
        };
        let detail = format!(
            "a {fb_w}x{fb_h} desktop in VRAM at {:#x}, a {} KiB upload atlas and a {} KiB scanout buffer pinned, scanout {}",
            c.vram_fb.0,
            c.atlas.len >> 10,
            c.scanout.len >> 10,
            if c.scanout_in_graph { "in the graph" } else { "in strips" }
        );
        self.compositor = Some(c);
        Ok(detail)
    }

    /// The compositor's graph, kernels, VRAM and pinned memory, all given back (nothing when it
    /// is not up).
    pub(super) fn shutdown_compositor(&mut self) -> Result<(), String> {
        let Some(mut c) = self.compositor.take() else { return Ok(()) };
        if self.unready_reads > 0 {
            console(&format!("compositor: {} reads of a domain's buffer over {} frames found its channel still drawing (read as it was, no frame waited)", self.unready_reads, c.counts.frames_composed));
        }
        let mut r: Result<(), String> = Ok(());
        let mut keep = |what: &str, x: Result<(), NvError>| {
            if let Err(err) = x {
                if r.is_ok() {
                    r = Err(format!("compositor shutdown: {what}: {err}"));
                }
            }
        };
        if let Some(g) = c.graph.take() {
            keep("the graph", self.dev.free_graph(g.graph));
        }
        keep("wm_fill_rect", self.dev.unregister_kernel(c.fill.0));
        keep("wm_blend_rect", self.dev.unregister_kernel(c.blend.0));
        keep("the desktop", self.dev.free_vram(c.vram_fb));
        keep("the atlas", self.dev.free_pinned(c.atlas.id));
        keep("the scanout buffer", self.dev.free_pinned(c.scanout.id));
        r
    }

    /// One frame: `ops` in painter's order with `atlas` (the chrome and the CPU surfaces'
    /// pixels) into the desktop in VRAM, by replaying the scene's graph (one doorbell) or
    /// building it when the scene changed; then the `dirty` rectangle (`x, y, w, h`) of the
    /// result read back into `out` (rows `w * 4` bytes apart).
    fn wm_compose(&mut self, ops: &[WmComposeOp], atlas: &[u8], dirty: [u32; 4], out: &mut Vec<u8>) -> Result<(), i32> {
        let mut c = self.compositor.take().ok_or(-ENODEV)?;
        let bells = primary_nv().tx.get().map_or(0, |tx| tx.doorbells());
        let r = self.compose_with(&mut c, ops, atlas, dirty, out);
        c.counts.doorbells += primary_nv().tx.get().map_or(0, |tx| tx.doorbells()) - bells;
        self.compositor = Some(c);
        r
    }

    /// Whether everything `owner`'s own channel was given is done (it draws on another channel,
    /// with fences of its own) and it did not stop on a GPU MMU fault. A look, never a wait: a
    /// frame asks this under the bridge's lock, where a wait for one domain's work would hold
    /// up the desktop and every other domain's GPU call for as long as that domain likes. Cost:
    /// one read of its semaphore; GSP-RM's events are taken only when its newest fence is not
    /// done (to tell a fault from work in flight).
    fn domain_ready(&mut self, owner: u64) -> bool {
        let Some((ch, last, faulted)) = self.domains.get(&owner).map(|c| (c.ch, c.last_fence, c.fault_va.is_some())) else { return true };
        if faulted {
            return false;
        }
        if self.dev.domain_completed_fence(ch).is_ok_and(|done| done >= last) {
            return true;
        }
        self.domain_fault(owner);
        false
    }

    /// Whether `owner`'s channel stopped on a GPU MMU fault, as far as the bridge has seen.
    fn domain_stopped(&self, owner: u64) -> bool {
        self.domains.get(&owner).is_some_and(|c| c.fault_va.is_some())
    }

    fn compose_with(&mut self, c: &mut GpuCompositor, ops: &[WmComposeOp], atlas: &[u8], dirty: [u32; 4], out: &mut Vec<u8>) -> Result<(), i32> {
        let [dx, dy, dw, dh] = dirty;
        if atlas.len() > c.atlas.len {
            return Err(-ENOSPC);
        }
        if dx.checked_add(dw).is_none_or(|r| r > c.fb_w) || dy.checked_add(dh).is_none_or(|b| b > c.fb_h) {
            return Err(-EINVAL);
        }
        // 1. Every source checked; a domain buffer gone since its commit shows CONTENT_EMPTY.
        c.resolved.clear();
        for op in ops {
            let fits = op.width > 0 && op.height > 0 && op.dst_x.checked_add(op.width).is_some_and(|r| r <= c.fb_w) && op.dst_y.checked_add(op.height).is_some_and(|b| b <= c.fb_h);
            if !fits || op.alpha > 255 || !matches!(op.kind, WM_OP_FILL | WM_OP_BLIT_SURFACE | WM_OP_BLIT_CHROME) {
                return Err(-EINVAL);
            }
            let empty = WmComposeOp { kind: WM_OP_FILL, src: WmSrc::Empty, color: WM_CONTENT_EMPTY, alpha: 255, ..*op };
            let resolved = match op.src {
                _ if op.kind == WM_OP_FILL => WmComposeOp { src: WmSrc::Empty, ..*op },
                WmSrc::Empty => empty,
                WmSrc::Vram { owner, handle, va, pitch } => {
                    let live = self.domains.contains_key(&owner) && self.allocs.get(&handle).is_some_and(|a| {
                        a.owner == owner && a.ptr.0 == va && pitch % 4 == 0 && read_span(op.src_x, op.src_y, op.width, op.height, pitch).is_some_and(|end| end <= a.len)
                    });
                    let ready = live && self.domain_ready(owner);
                    if !live || self.domain_stopped(owner) {
                        empty
                    } else {
                        // A domain still drawing keeps its window: the frame reads its buffer
                        // as it is (its last picture, where the work in flight has not written
                        // yet) instead of waiting for it or blanking it. A blank would also be
                        // a new scene: a graph built for it and another when the work is done.
                        if !ready {
                            self.unready_reads += 1;
                        }
                        *op
                    }
                }
                WmSrc::Atlas { offset, pitch } => {
                    let inside = pitch % 4 == 0 && read_span(op.src_x, op.src_y, op.width, op.height, pitch).and_then(|n| n.checked_add(offset)).is_some_and(|end| end <= atlas.len() as u64);
                    if !inside {
                        return Err(-EINVAL);
                    }
                    *op
                }
            };
            c.resolved.push(resolved);
        }
        // 2. This frame's pixels where the graph reads them.
        if !atlas.is_empty() {
            self.dev.pinned_write(c.atlas.id, 0, atlas).map_err(nv_errno)?;
        }
        // 3. The graph: everything its commands bake in goes into the hash.
        let mut hash = fnv(fnv(FNV_OFFSET, u64::from(c.fb_w) << 32 | u64::from(c.fb_h)), c.resolved.len() as u64);
        for op in &c.resolved {
            let (tag, addr, pitch) = match op.src {
                WmSrc::Empty => (0, 0, 0),
                WmSrc::Vram { va, pitch, .. } => (1, va, pitch),
                WmSrc::Atlas { offset, pitch } => (2, offset, pitch),
            };
            for v in [u64::from(op.kind) << 32 | tag, addr, u64::from(pitch) << 32 | u64::from(op.color), u64::from(op.src_x) << 32 | u64::from(op.src_y), u64::from(op.dst_x) << 32 | u64::from(op.dst_y), u64::from(op.width) << 32 | u64::from(op.height), u64::from(op.alpha)] {
                hash = fnv(hash, v);
            }
        }
        if c.graph.as_ref().is_some_and(|g| g.hash == Some(hash)) {
            c.counts.graph_replays += 1;
        } else {
            if let Some(old) = c.graph.take() {
                self.dev.free_graph(old.graph).map_err(nv_errno)?;
            }
            let built = self.build_graph(c, hash).map_err(|err| {
                console(&format!("compositor: the scene's graph was not built: {err}"));
                nv_errno(err)
            })?;
            c.graph = Some(built);
            c.counts.graph_rebuilds += 1;
        }
        let g = c.graph.as_ref().ok_or(-EIO)?;
        let f = self.dev.launch_graph(&g.graph).map_err(nv_errno)?;
        let t = self.dev.config().rpc_timeout_ms;
        self.dev.wait_fence(f, t).map_err(nv_errno)?;
        c.counts.frames_composed += 1;
        c.counts.gpu_surface_blits += g.gpu_blits;
        c.counts.blend_dispatches += g.blends;
        c.counts.fill_dispatches += g.fills;
        // 4. The dirty rectangle back for the CPU.
        let row = dw as usize * 4;
        out.clear();
        out.resize(row * dh as usize, 0);
        if row == 0 || dh == 0 {
            return Ok(());
        }
        let pitch = c.fb_w as usize * 4;
        if c.scanout_in_graph {
            for r in 0..dh as usize {
                let at = (dy as usize + r) * pitch + dx as usize * 4;
                self.dev.pinned_read(c.scanout.id, at, &mut out[r * row..(r + 1) * row]).map_err(nv_errno)?;
            }
        } else {
            let per_strip = (c.scanout.len / row).clamp(1, dh as usize) as u32;
            let mut done = 0u32;
            while done < dh {
                let n = (dh - done).min(per_strip);
                let src = c.vram_fb.0 + (u64::from(dy + done) * u64::from(c.fb_w) + u64::from(dx)) * 4;
                let mut cb = NvCmdBuffer::new();
                cb.barrier_all();
                cb.copy_2d(GpuPtr(src), pitch as u32, c.scanout.gpu_va, row as u32, row as u32, n);
                let f = self.dev.submit_cmd_buffer(&cb).map_err(nv_errno)?;
                self.dev.wait_fence(f, t).map_err(nv_errno)?;
                let at = done as usize * row;
                self.dev.pinned_read(c.scanout.id, 0, &mut out[at..at + n as usize * row]).map_err(nv_errno)?;
                done += n;
            }
        }
        Ok(())
    }

    /// The scene in `c.resolved` as one graph: full-width fills on the copy engine, other fills
    /// with `wm_fill_rect`, opaque blits as 2D copies, translucent ones with `wm_blend_rect`,
    /// barriers where the engine changes or compute work meets pixels compute wrote, and last
    /// the desktop to the scanout buffer.
    fn build_graph(&mut self, c: &GpuCompositor, hash: u64) -> Result<CachedGraph, NvError> {
        let (fb_w, fb, pitch) = (c.fb_w, c.vram_fb, c.fb_w * 4);
        let at = |x: u32, y: u32| GpuPtr(fb.0 + (u64::from(y) * u64::from(fb_w) + u64::from(x)) * 4);
        let grid = |w: u32, h: u32| [w.div_ceil(WM_KERNEL_WG), h.div_ceil(WM_KERNEL_WG), 1];
        let mut cb = NvCmdBuffer::new();
        // A graph that reads a domain's buffer starts with a barrier: whatever channel 0 ran
        // before it (that buffer's zeroing, an upload) is done before the first read.
        if c.resolved.iter().any(|op| matches!(op.src, WmSrc::Vram { .. })) {
            cb.barrier_all();
        }
        let mut hz = Hazards { engine: None, written: Vec::new() };
        let (mut reads, mut gpu_blits, mut blends, mut fills) = (Vec::new(), 0u64, 0u64, 0u64);
        for op in &c.resolved {
            let rect = [op.dst_x, op.dst_y, op.width, op.height];
            let src = match op.src {
                WmSrc::Empty => None,
                WmSrc::Vram { va, pitch, .. } => {
                    if !reads.contains(&va) {
                        reads.push(va);
                    }
                    if op.kind == WM_OP_BLIT_SURFACE {
                        gpu_blits += 1;
                    }
                    Some((va, pitch))
                }
                WmSrc::Atlas { offset, pitch } => Some((c.atlas.gpu_va.0 + offset, pitch)),
            };
            match (op.kind, src) {
                (WM_OP_FILL, _) | (_, None) if op.dst_x == 0 && op.width == fb_w => {
                    hz.before(&mut cb, Engine::Copy, rect);
                    cb.memset32(at(0, op.dst_y), op.color, op.width * op.height);
                }
                (WM_OP_FILL, _) | (_, None) => {
                    hz.before(&mut cb, Engine::Compute, rect);
                    let params = wm_fill_rect_params(&c.fill.1, fb, op.dst_x, op.dst_y, fb_w, op.width, op.height, op.color)?;
                    cb.dispatch_params(c.fill.0, grid(op.width, op.height), &params);
                    fills += 1;
                }
                (_, Some((base, src_pitch))) if op.alpha == 255 => {
                    hz.before(&mut cb, Engine::Copy, rect);
                    let from = base + u64::from(op.src_y) * u64::from(src_pitch) + u64::from(op.src_x) * 4;
                    cb.copy_2d(GpuPtr(from), src_pitch, at(op.dst_x, op.dst_y), pitch, op.width * 4, op.height);
                }
                (_, Some((base, src_pitch))) => {
                    // The blend reads what is under it: whatever wrote there is done first.
                    if hz.engine.is_some() {
                        cb.barrier_all();
                        hz.written.clear();
                    }
                    hz.engine = Some(Engine::Compute);
                    hz.written.push(rect);
                    let params = wm_blend_rect_params(&c.blend.1, GpuPtr(base), fb, op.src_x, op.src_y, src_pitch / 4, op.dst_x, op.dst_y, fb_w, op.width, op.height, op.alpha)?;
                    cb.dispatch_params(c.blend.0, grid(op.width, op.height), &params);
                    blends += 1;
                }
            }
        }
        if c.scanout_in_graph {
            cb.barrier_all();
            cb.copy_2d(fb, pitch, c.scanout.gpu_va, pitch, pitch, c.fb_h);
        }
        if cb.is_empty() {
            return Err(NvError::InvalidArg("a scene with nothing to draw"));
        }
        let graph = self.dev.instantiate_graph(&cb)?;
        Ok(CachedGraph { hash: Some(hash), graph, reads, gpu_blits, blends, fills })
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// `hash` with the 8 little-endian bytes of `v` folded in (FNV-1a).
fn fnv(hash: u64, v: u64) -> u64 {
    v.to_le_bytes().iter().fold(hash, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3))
}

/// Whether the window manager's frames are composed on the GPU.
pub(crate) fn compositor_active() -> bool {
    bridge().as_ref().is_some_and(|st| st.compositor.is_some())
}

/// The GPU address and length of `owner`'s buffer `handle` (`-EPERM`: another domain's;
/// `-ENOENT`: none; `-ENODEV`: no compositor).
pub(crate) fn gpu_buffer_of(owner: u64, handle: u32) -> Result<(u64, u64), i32> {
    let mut guard = bridge();
    let st = guard.as_mut().filter(|st| st.compositor.is_some()).ok_or(-ENODEV)?;
    st.owned_alloc(owner, handle).map(|(ptr, len)| (ptr.0, len))
}

/// One frame of the window manager on the GPU (see `GpuBridgeState::wm_compose`).
pub(crate) fn wm_compose(ops: &[WmComposeOp], atlas: &[u8], dirty: [u32; 4], out: &mut Vec<u8>) -> Result<(), i32> {
    let mut guard = bridge();
    let st = guard.as_mut().ok_or(-ENODEV)?;
    st.wm_compose(ops, atlas, dirty, out)
}

/// The compositor's counts, with the VRAM blocks live now; None without a compositor.
pub(crate) fn wm_gpu_counts() -> Option<WmGpuCounts> {
    let guard = bridge();
    let st = guard.as_ref()?;
    let c = st.compositor.as_ref()?;
    Some(WmGpuCounts { vram_live_allocs: st.dev.vram_live_allocs() as u64, ..c.counts })
}

/// Slice 4A's GPU: the device booted on the mock, the compositor's kernels and `fb_gradient`
/// put in the store as MKPSASS1 containers (the latter also in `demo_gpu`'s and
/// `demo_gpu_crash`'s folders, where they read it) and read back, the compositor set up for
/// the screen.
pub(crate) fn s4a_gpu_up(pal: &'static KernelPalTable) -> Result<String, String> {
    let tx: &'static PalNvTransport = match primary_nv().tx.get() {
        Some(tx) => tx,
        None => {
            let tx = PalNvTransport::open_mock(pal).map_err(e)?;
            primary_nv().tx.get_or_init(|| tx)
        }
    };
    ensure(bridge().is_none(), || "the GPU bridge is up already".into())?;
    let fb = &pal.fb;
    ensure(fb.present == 1 && pal.fb_va != 0 && fb.width > 0 && fb.height > 0, || "no screen to compose for".into())?;
    let dev = NvDevice::probe_and_boot_with(tx, None, s3f_cfg()).map_err(e)?;
    #[cfg(feature = "selftest")]
    tx.watch_doorbell(&dev);
    *bridge() = Some(GpuBridgeState::new(pal, dev));
    let key = |n: &str| format!("/gpu/kernels/{n}.mkpsass");
    let (fs, fl) = wm_fill_rect_sass().map_err(e)?;
    let (bs, bl) = wm_blend_rect_sass().map_err(e)?;
    let (gs, gl) = fb_gradient_sass().map_err(e)?;
    let (fill, fill_n) = persist_kernel(pal, "wm_fill_rect", &fs, fl, &["dst", "dst_x", "dst_y", "dst_stride", "width", "height", "color"], &[key("wm_fill_rect")])?;
    let (blend, blend_n) = persist_kernel(pal, "wm_blend_rect", &bs, bl, &["src", "dst", "src_x", "src_y", "src_stride", "dst_x", "dst_y", "dst_stride", "width", "height", "alpha"], &[key("wm_blend_rect")])?;
    let grad_keys = [key("fb_gradient"), "/apps/demo_gpu/fb_gradient.mkpsass".to_string(), "/apps/demo_gpu_crash/fb_gradient.mkpsass".to_string()];
    let (grad, grad_n) = persist_kernel(pal, "fb_gradient", &gs, gl, &["fb", "width", "height", "stride", "seed", "is_rgbx"], &grad_keys)?;
    let order: Vec<&str> = grad.bin.slots.iter().map(|s| s.name.as_str()).collect();
    // demo_gpu and demo_gpu_crash pass fb_gradient's parameters in this order.
    ensure(order == ["fb", "width", "height", "stride", "seed", "is_rgbx"], || format!("fb_gradient's slots are {order:?}, not the fb, width, height, stride, seed, is_rgbx the apps pass"))?;
    let comp = with_bridge(|st| st.init_compositor(fb.width, fb.height, &fill, &blend))?;
    Ok(format!("MKPSASS1 in the store: wm_fill_rect {fill_n} B, wm_blend_rect {blend_n} B, fb_gradient {grad_n} B (and in the apps' folders); {comp}"))
}

/// Slice 4A's GPU down: the compositor's graph, kernels, desktop and pinned memory freed, then
/// whatever a domain still held; the VRAM blocks and pinned buffers live after that (both 0 when
/// nothing leaked), and then the device shut down.
pub(crate) fn s4a_gpu_down() -> Result<(usize, usize), String> {
    gpu_down().map(|(vram, pinned, _)| (vram, pinned))
}

/// The GPU bridge down, every step taken whatever an earlier one returned (the first error is
/// kept): the compositor, every domain's buffers, kernels and channel, the staging buffer, the
/// local memory; the VRAM blocks, pinned buffers and domain channels live after that; then the
/// device shut down, which always halts the GSP.
fn gpu_down() -> Result<(usize, usize, usize), String> {
    let _lifecycle = SCREEN_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    let mut st = bridge().take().ok_or("the GPU bridge is not up")?;
    let mut r: Result<(), String> = Ok(());
    let mut keep = |x: Result<(), String>| {
        if let Err(why) = x {
            if r.is_ok() {
                r = Err(why);
            }
        }
    };
    keep(st.shutdown_compositor());
    let held = st.reclaim_all();
    keep(if held == 0 { Ok(()) } else { Err(format!("the domains still held {held} buffers and kernels at the end")) });
    if let Some(s) = st.staging.take() {
        keep(st.dev.free_pinned(s.id).map_err(e));
    }
    keep(st.dev.release_local_mem().map_err(e));
    let live = (st.dev.vram_live_allocs(), st.dev.pinned_live_count(), st.dev.domain_channel_count());
    keep(st.shutdown());
    r.map(|()| live)
}

/// The slot order `demo_gpu_ui` passes `wm_sdf_card`'s parameters in.
const SDF_CARD_SLOTS: [&str; 7] = ["fb", "width", "height", "stride", "accent", "progress", "pulse"];
/// What `hostile_poke` stores, wherever it is pointed.
pub(crate) const HOSTILE_POKE: u32 = 0xDEAD_BEEF;

/// Slice 4B's GPU: Slice 4A's (the device, the compositor on channel 0, its kernels and
/// `fb_gradient` in the store), and `wm_sdf_card` (in `demo_gpu_ui`'s folder) and the hostile
/// probe `hostile_poke` (in `demo_gpu_hostile`'s) as MKPSASS1 containers in the store.
pub(crate) fn s4b_gpu_up(pal: &'static KernelPalTable) -> Result<String, String> {
    let s4a = s4a_gpu_up(pal)?;
    let key = |n: &str| format!("/gpu/kernels/{n}.mkpsass");
    let (cs, cl) = wm_sdf_card_sass().map_err(e)?;
    let (card, card_n) = persist_kernel(pal, "wm_sdf_card", &cs, cl, &SDF_CARD_SLOTS, &[key("wm_sdf_card"), "/apps/demo_gpu_ui/wm_sdf_card.mkpsass".to_string()])?;
    let order: Vec<&str> = card.bin.slots.iter().map(|s| s.name.as_str()).collect();
    ensure(order == SDF_CARD_SLOTS, || format!("wm_sdf_card's slots are {order:?}, not the {SDF_CARD_SLOTS:?} demo_gpu_ui passes"))?;
    let poke = hostile_poke_kernel_binary(HOSTILE_POKE).map_err(e)?;
    let (poke, poke_n) = store_container(pal, &poke, &[key("hostile_poke"), "/apps/demo_gpu_hostile/hostile_poke.mkpsass".to_string()])?;
    let kinds: Vec<(ParamSlotKind, u32)> = poke.slots.iter().map(|s| (s.kind, s.size)).collect();
    ensure(kinds == [(ParamSlotKind::ParamScalar, 8)], || format!("hostile_poke's slots are {kinds:?}, not one 8-byte scalar"))?;
    let chid0 = with_bridge(|st| Ok(st.dev.info().chid))?;
    ensure(chid0 == 0, || format!("the driver's own channel is {chid0}, not 0"))?;
    Ok(format!("{s4a}; wm_sdf_card {card_n} B and hostile_poke {poke_n} B (one 8-byte scalar slot) in the store; the compositor on channel 0"))
}

/// Slice 4B's GPU down (as `s4a_gpu_down`): the VRAM blocks, pinned buffers and domain channels
/// live before the device's shutdown (all 0 when nothing leaked).
pub(crate) fn s4b_gpu_down() -> Result<(usize, usize, usize), String> {
    gpu_down()
}

/// Checkpoint 7, GPU W^X: a channel and address space of its own, `canary_sass(0xDEAD_BEEF)`'s
/// code mapped read-only at its VRAM address and launched to store there. The channel stops on
/// a GPU MMU fault at exactly that address, channel 0 does not, the code in VRAM is unchanged,
/// and the channel and the code are given back to the last VRAM block.
pub(crate) fn s4b_gpu_wx_probe() -> Result<String, String> {
    with_bridge(|st| {
        let (vram0, chans0) = (st.dev.vram_live_allocs(), st.dev.domain_channel_count());
        let bin = hostile_poke_kernel_binary(HOSTILE_POKE).map_err(e)?;
        let ch = st.dev.create_domain_channel().map_err(e)?;
        let kernel = match st.dev.upload_kernel_binary(&bin) {
            Ok(k) => k,
            Err(err) => {
                let _ = st.dev.destroy_domain_channel(ch);
                return Err(e(err));
            }
        };
        let run = (|| -> Result<String, String> {
            let code = grain(kernel.code_len as u64).ok_or("a kernel too large")?;
            st.dev.map_domain_vram(ch, kernel.program_va, code, false).map_err(e)?;
            let walk = st.dev.domain_va_walk(ch, kernel.program_va.0);
            ensure(walk.is_some_and(|(ap, _, _, writable)| ap == GmmuAperture::VidMem && !writable), || format!("the code maps as {walk:?}, not read-only VRAM"))?;
            let chid = st.dev.domain_chid(ch).unwrap_or(u32::MAX);
            let pdb = st.dev.domain_pdb_dma(ch).unwrap_or(0);
            ensure(chid != 0 && pdb != st.dev.pdb_dma(), || format!("the probe's channel {chid} and page directory {pdb:#x} are channel 0's"))?;
            let f = st.dev.launch_kernel_on(ch, &kernel, [1, 1, 1], &kernel.program_va.0.to_le_bytes()).map_err(e)?;
            let t = st.dev.config().rpc_timeout_ms;
            let waited = st.dev.wait_domain_fence(ch, f, t);
            ensure(matches!(waited, Err(NvError::Mmu(_))), || format!("the store into read-only code ended in {waited:?}, not a GPU MMU fault"))?;
            let fault = st.dev.domain_fault_va(ch);
            ensure(fault == Some(kernel.program_va.0), || format!("the fault is at {fault:x?}, not the code's {:#x}", kernel.program_va.0))?;
            ensure(st.dev.fault_va().is_none(), || "channel 0 stopped with the probe's channel".into())?;
            let mut back = vec![0u8; kernel.code_len];
            st.dev.dma_d2h(&mut back, kernel.program_va).map_err(e)?;
            ensure(back == bin.code_bytes, || "the code in VRAM changed".into())?;
            Ok(format!("chid {chid} (page directory {pdb:#x}): STG {HOSTILE_POKE:#x} into its own read-only code at {:#x} stopped its channel on a GPU MMU fault there; channel 0 runs on, the {} code bytes unchanged", kernel.program_va.0, kernel.code_len))
        })();
        let destroyed = st.dev.destroy_domain_channel(ch).map_err(e);
        let freed = match &destroyed {
            Ok(()) => st.dev.free_kernel(kernel).map_err(e),
            Err(_) => {
                // RM still holds the channel, which maps this code: nobody else gets it.
                st.quarantined_vram.push((kernel.program_va, kernel.code_len as u64));
                Ok(())
            }
        };
        let detail = run?;
        destroyed?;
        freed?;
        let (vram1, chans1) = (st.dev.vram_live_allocs(), st.dev.domain_channel_count());
        ensure(vram1 == vram0 && chans1 == chans0, || format!("after the probe {vram1} VRAM blocks and {chans1} domain channels live, {vram0} and {chans0} before"))?;
        Ok(format!("{detail}; channel destroyed, VRAM blocks back to {vram1}, domain channels back to {chans1}"))
    })
}

/// A domain's channel as the gate sees it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GpuDomainView {
    pub owner: u64,
    pub chid: u32,
    pub pdb: u64,
    pub fault_va: Option<u64>,
}

/// The GPU's isolation as the gate sees it: channel 0 (its id, page directory, fault), every
/// domain's channel, the VRAM blocks live and the compositor's desktop in VRAM.
#[derive(Clone, Debug)]
pub(crate) struct GpuIsoView {
    pub chid0: u32,
    pub pdb0: u64,
    pub fault0: Option<u64>,
    pub domains: Vec<GpuDomainView>,
    pub vram_live_allocs: usize,
    pub desktop_va: Option<u64>,
}

impl GpuIsoView {
    pub fn domain(&self, owner: u64) -> Option<GpuDomainView> {
        self.domains.iter().copied().find(|d| d.owner == owner)
    }
}

/// None when the bridge is not up. Every domain's events are taken first.
pub(crate) fn gpu_iso_view() -> Option<GpuIsoView> {
    let mut guard = bridge();
    let st = guard.as_mut()?;
    let owners: Vec<u64> = st.domains.keys().copied().collect();
    let domains = owners
        .into_iter()
        .filter_map(|owner| {
            let fault_va = st.domain_fault(owner);
            let ch = st.domains.get(&owner)?.ch;
            Some(GpuDomainView { owner, chid: st.dev.domain_chid(ch)?, pdb: st.dev.domain_pdb_dma(ch)?, fault_va })
        })
        .collect();
    Some(GpuIsoView {
        chid0: st.dev.info().chid,
        pdb0: st.dev.pdb_dma(),
        fault0: st.dev.fault_va(),
        domains,
        vram_live_allocs: st.dev.vram_live_allocs(),
        desktop_va: st.compositor.as_ref().map(|c| c.vram_fb.0),
    })
}
}

#[cfg(feature = "selftest")]
pub use selftest_raw_gpu::reclaim_domain_gpu;
#[cfg(feature = "selftest")]
use selftest_raw_gpu::{
    mkp_gpu_alloc, mkp_gpu_channel_id, mkp_gpu_dispatch, mkp_gpu_domain_bytes, mkp_gpu_download,
    mkp_gpu_free, mkp_gpu_info, mkp_gpu_load_kernel, mkp_gpu_present_vram_to_fb,
    mkp_gpu_unload_kernel, mkp_gpu_upload, mkp_gpu_wait_fence,
};

#[cfg(feature = "selftest")]
mod selftest_raw_gpu {
use super::*;

/// A raw syscall holds its owner's mutex across its steps. Each device section
/// checks the same registration so that shutdown/reboot cannot redirect a late
/// completion (including cleanup of numeric handles) into another device.
struct RawDomain {
    owner: u64,
    calls: Arc<Mutex<()>>,
}

/// At most one unfinished raw copy per owner. The next transfer waits for this
/// specific fence before allocating any more scratch.
pub(super) struct PendingDma {
    pub(super) fence: u64,
    pub(super) staging: Option<PinnedId>,
    pub(super) unpublished: Option<(GpuPtr, u64)>,
}

impl RawDomain {
    fn section<R>(&self, work: impl FnOnce(&mut GpuBridgeState) -> Result<R, i32>) -> Result<R, i32> {
        let mut guard = bridge();
        let st = guard.as_mut().ok_or(-ENODEV)?;
        if !st.raw_calls.get(&self.owner).is_some_and(|calls| Arc::ptr_eq(calls, &self.calls)) {
            return Err(-ENODEV);
        }
        let before = st.dev.fence_waits();
        let result = work(st);
        WAITS_UNDER_BRIDGE.fetch_add(st.dev.fence_waits() - before, Ordering::Relaxed);
        result
    }

    fn channel(&self) -> Result<DomainChannelId, i32> {
        let (ch, initial) = self.section(|st| {
            if let Some(ctx) = st.domains.get(&self.owner) {
                return if ctx.fault_va.is_some() { Err(-EFAULT) } else { Ok((ctx.ch, 0)) };
            }
            let (ch, initial) = st.dev.issue_domain_channel().map_err(nv_errno)?;
            st.domains.insert(self.owner, DomainCtx { ch, last_fence: initial, transfer_fence: 0, fault_va: None });
            Ok((ch, initial))
        })?;
        if let Err(err) = ScreenDevice::Published.wait(Some(ch), initial) {
            self.section(|st| { st.release_domain(self.owner); Ok(()) })?;
            return Err(nv_errno(err));
        }
        Ok(ch)
    }

    fn drain_domain(&self) -> Result<(), i32> {
        let pending = self.section(|st| {
            Ok(st.domains.get(&self.owner).map(|ctx| (ctx.ch, ctx.last_fence)))
        })?;
        if let Some((ch, last)) = pending {
            match ScreenDevice::Published.wait(Some(ch), last) {
                Err(NvError::Mmu(_)) => self.section(|st| { st.domain_fault(self.owner); Ok(()) })?,
                result => result.map_err(nv_errno)?,
            }
        }
        Ok(())
    }

    fn finish_previous_copy(&self) -> Result<(), i32> {
        let pending = self.section(|st| Ok(st.pending_dma.get(&self.owner).map(|dma| dma.fence)))?;
        if let Some(f) = pending {
            let idle = ScreenDevice::Published.wait(None, f);
            self.section(|st| {
                if st.dev.completed_fence() < f && st.dev.fault_va().is_none() {
                    return Err(idle.err().map_or(-EIO, nv_errno));
                }
                st.release_pending_dma(self.owner)?;
                idle.map_err(nv_errno)
            })?;
        }
        Ok(())
    }

    /// Channel zero owns the staging pages until this copy's fence retires.
    /// The caller can use `issued` to roll back unpublished VRAM on error.
    fn copy(&self, ptr: GpuPtr, data: RawCopy<'_>, issued: &mut u64) -> Result<(), i32> {
        let len = match &data {
            RawCopy::Zero(bytes) => *bytes,
            RawCopy::Upload(bytes) => bytes.len() as u64,
            RawCopy::Download(bytes) => bytes.len() as u64,
        };
        let mut methods = PushBuf::new();
        let mut staging = None;
        if matches!(data, RawCopy::Zero(_)) {
            makepad_os_nv::ce::ce_memset32(&mut methods, ptr.0, 0, (len / 4) as u32);
        } else {
            let (s, pages) = self.section(|st| {
                let s = st.dev.alloc_pinned(len as usize, 0).map_err(nv_errno)?;
                match st.dev.screen_readback(s.id) {
                    Ok(pages) => Ok((s, pages)),
                    Err(err) => { let _ = st.dev.release_pinned(s.id); Err(nv_errno(err)) }
                }
            })?;
            staging = Some((s, pages));
        }
        let copied = (|| {
            if let Some((s, pages)) = &staging {
                let (src, dst) = match &data {
                    RawCopy::Upload(bytes) => {
                        pages.buf.write(0, bytes).map_err(nv_errno)?;
                        (s.gpu_va, ptr)
                    }
                    RawCopy::Download(_) => (ptr, s.gpu_va),
                    RawCopy::Zero(_) => unreachable!(),
                };
                makepad_os_nv::ce::ce_copy(&mut methods, src.0, dst.0, len);
            }
            loop {
                let fence = self.section(|st| {
                    let ctx = st.domains.get_mut(&self.owner).ok_or(-ENOENT)?;
                    if let Some(f) = st.dev.try_kernel_copy(methods.clone()).map_err(nv_errno)? {
                        ctx.transfer_fence = f;
                        *issued = f;
                        Ok(f)
                    } else { Ok(st.dev.last_fence()) }
                })?;
                ScreenDevice::Published.wait(None, fence).map_err(nv_errno)?;
                if *issued != 0 { break }
            }
            if let (RawCopy::Download(dst), Some((_, pages))) = (data, &staging) {
                pages.buf.read(0, dst).map_err(nv_errno)?;
            }
            Ok(())
        })();
        let staging = staging.map(|(s, _)| s.id);
        self.section(|st| {
            if st.dev.completed_fence() < *issued && st.dev.fault_va().is_none() {
                st.pending_dma.insert(self.owner, PendingDma { fence: *issued, staging, unpublished: None });
            } else if let Some(id) = staging {
                st.dev.release_pinned(id).map_err(nv_errno)?;
            }
            Ok(())
        })?;
        copied
    }

    /// Initialize private VRAM before it is mapped or given a handle. The owner
    /// lock reserves the quota across both the initial bind and the DMA.
    fn allocate(&self, bytes: u64, align: u64, kernel: Option<&NvKernelBinary>) -> Result<(u32, GpuPtr), i32> {
        if bytes == 0 || !align.is_power_of_two() { return Err(-EINVAL) }
        let len = self.section(|st| {
            let len = grain(bytes).ok_or_else(|| { st.note_enomem(); -ENOMEM })?;
            st.charge(self.owner, len)?;
            Ok(len)
        })?;
        self.finish_previous_copy()?;
        let ch = self.channel()?;
        let ptr = self.section(|st| st.dev.alloc_vram(len, align.max(QUOTA_GRAIN)).map_err(nv_errno))?;
        let mut issued = 0;
        // The entire mapped page is visible to the domain, including the tail
        // after the final instruction.
        let mut code = Vec::new();
        let data = match kernel {
            Some(bin) => {
                code.extend_from_slice(&bin.code_bytes);
                code.resize(len as usize, 0);
                RawCopy::Upload(&code)
            }
            None => RawCopy::Zero(len),
        };
        let copied = self.copy(ptr, data, &mut issued);
        self.section(|st| {
            let mapped = copied.and_then(|()| st.dev.map_domain_vram(ch, ptr, len, kernel.is_none()).map_err(nv_errno));
            if let Err(errno) = mapped {
                if st.dev.completed_fence() >= issued || st.dev.fault_va().is_some() {
                    st.dev.free_vram(ptr).map_err(nv_errno)?;
                } else {
                    st.pending_dma.get_mut(&self.owner).ok_or(-EIO)?.unpublished = Some((ptr, len));
                }
                return Err(errno);
            }
            let handle = st.handle();
            if let Some(bin) = kernel {
                let kernel = NvKernel { program_va: ptr, code_len: bin.code_bytes.len(), desc: bin.desc.clone() };
                st.pipes.insert(handle, DomainPipe { owner: self.owner, kernel, slots: bin.slots.clone(), param_size: bin.desc.param_size });
            } else {
                st.allocs.insert(handle, DomainAlloc { owner: self.owner, ptr, len });
            }
            Ok((handle, ptr))
        })
    }

    fn buffer(&self, handle: u32, offset: u64, len: usize) -> Result<GpuPtr, i32> {
        self.section(|st| {
            let (ptr, size) = st.owned_alloc(self.owner, handle)?;
            if !span_ok(offset, len, size) { return Err(-EINVAL) }
            Ok(GpuPtr(ptr.0 + offset))
        })
    }

    fn free(&self, handle: u32) -> Result<(), i32> {
        self.section(|st| st.owned_alloc(self.owner, handle))?;
        self.drain_domain()?;
        // Unlink before capturing the fence so even a concurrent compositor can
        // submit no new read. Restore the handle for retry if the wait fails.
        let (a, last) = self.section(|st| Ok((st.allocs.remove(&handle).ok_or(-ENOENT)?, st.dev.last_fence())))?;
        let idle = ScreenDevice::Published.wait(None, last);
        self.section(|st| {
            if let Err(err) = idle {
                if st.dev.fault_va().is_none() {
                    st.allocs.insert(handle, a);
                    return Err(nv_errno(err));
                }
            }
            st.free_unlinked(a)
        })
    }

    fn unload_kernel(&self, handle: u32) -> Result<(), i32> {
        self.section(|st| st.owned_pipe(self.owner, handle))?;
        self.drain_domain()?;
        self.section(|st| {
            let ch = st.domains.get(&self.owner).ok_or(-ENOENT)?.ch;
            let p = st.pipes.get(&handle).ok_or(-ENOENT)?;
            let len = grain(p.kernel.code_len as u64).ok_or(-EINVAL)?;
            st.dev.unmap_domain_vram(ch, p.kernel.program_va, len).map_err(nv_errno)?;
            let p = st.pipes.remove(&handle).unwrap();
            st.dev.free_kernel(p.kernel).map_err(nv_errno)
        })
    }

    fn reclaim(&self) -> Result<(usize, usize), i32> {
        // RM may stop a hung domain after its bounded wait. A refused release
        // quarantines everything that channel could still address.
        let _ = self.drain_domain();
        let (stopped, last) = self.section(|st| {
            st.domain_fault(self.owner);
            let stopped = st.release_domain(self.owner);
            Ok((stopped, st.dev.last_fence()))
        })?;
        // The channel is unlinked: new presents and compositor reads cannot
        // select it. Only the captured channel-zero work can still touch it.
        let idle = ScreenDevice::Published.wait(None, last);
        self.section(|st| {
            let safe = idle.is_ok() || st.dev.completed_fence() >= last || st.dev.fault_va().is_some();
            let counts = st.reclaim_blocks(self.owner, stopped, safe);
            st.raw_calls.remove(&self.owner);
            Ok(counts)
        })
    }
}

enum RawCopy<'a> {
    Zero(u64),
    Upload(&'a [u8]),
    Download(&'a mut [u8]),
}

fn raw_call<R>(owner: u64, work: impl FnOnce(&RawDomain) -> Result<R, i32>) -> Result<R, i32> {
    let calls = {
        let mut guard = bridge();
        let st = guard.as_mut().ok_or(-ENODEV)?;
        st.raw_calls.entry(owner).or_default().clone()
    };
    let raw = RawDomain { owner, calls };
    let _call = raw.calls.lock().unwrap_or_else(|e| e.into_inner());
    work(&raw)
}

/// Release a domain that has ended. There is nothing to drain for CPU-only domains.
pub fn reclaim_domain_gpu(owner: u64) -> (usize, usize) {
    hwenc_bridge::reap_owner(owner);
    if !bridge().as_ref().is_some_and(|st| st.domains.contains_key(&owner) || st.raw_calls.contains_key(&owner)) {
        return (0, 0);
    }
    raw_call(owner, RawDomain::reclaim).unwrap_or_default()
}

fn for_domain<R>(work: impl FnOnce(&RawDomain) -> Result<R, i32>) -> Result<R, i32> {
    let owner = domain::relax_domain_base();
    if owner == 0 { return Err(-EPERM) }
    raw_call(owner, work)
}

fn status(r: Result<(), i32>) -> i32 {
    r.err().unwrap_or(0)
}

// --- the domains' functions -------------------------------------------------------------------
//
// A domain's memory is read before the bridge's lock is taken and written after it is let go:
// a bad pointer faults the domain, never a thread that holds the GPU.
// The bridge's tables outlive the calling domain, so each entry allocates in the kept phase.

/// The GPU and the screen. 0, or a negative errno.
pub(super) extern "C" fn mkp_gpu_info(out: *mut GpuDeviceInfoAbi) -> i32 {
    if out.is_null() {
        return -EFAULT;
    }
    let info = {
        let guard = bridge();
        let Some(st) = guard.as_ref() else { return -ENODEV };
        let i = st.dev.info();
        let fb = &st.pal.fb;
        let screen = fb.present == 1 && st.pal.fb_va != 0;
        GpuDeviceInfoAbi {
            vram_bytes: i.vram_bytes,
            sm_count: i.sm_count,
            cc_major: i.cc_major,
            cc_minor: i.cc_minor,
            compute_class: i.compute_class,
            copy_class: i.copy_class,
            fb_width: if screen { fb.width } else { 0 },
            fb_height: if screen { fb.height } else { 0 },
            fb_format: if screen { fb.format } else { 0 },
        }
    };
    unsafe { out.write_unaligned(info) };
    0
}

/// A zeroed VRAM buffer of `bytes` for the calling domain, within its quota (`-ENOMEM` past
/// it): `*out_handle` names it, `*out_gpu_va` is its GPU address. 0, or a negative errno.
pub(super) extern "C" fn mkp_gpu_alloc(bytes: u64, align: u64, out_handle: *mut u32, out_gpu_va: *mut u64) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if out_handle.is_null() || out_gpu_va.is_null() {
        return -EFAULT;
    }
    match for_domain(|raw| raw.allocate(bytes, align, None)) {
        Ok((handle, ptr)) => {
            unsafe {
                out_handle.write_unaligned(handle);
                out_gpu_va.write_unaligned(ptr.0);
            }
            0
        }
        Err(errno) => errno,
    }
}

/// Frees one of the calling domain's buffers (`-EPERM`: another domain's).
pub(super) extern "C" fn mkp_gpu_free(handle: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    status(for_domain(|raw| raw.free(handle)))
}

fn span_ok(offset: u64, len: usize, buf_len: u64) -> bool {
    offset.checked_add(len as u64).is_some_and(|end| end <= buf_len)
}

/// `len` bytes at `src` into the buffer at `offset`.
pub(super) extern "C" fn mkp_gpu_upload(handle: u32, offset: u64, src: *const u8, len: usize) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if len == 0 {
        return 0;
    }
    if src.is_null() {
        return -EFAULT;
    }
    if len as u64 > GPU_DOMAIN_QUOTA {
        return -EINVAL;
    }
    let data = unsafe { std::slice::from_raw_parts(src, len) }.to_vec();
    status(for_domain(|raw| {
        let ptr = raw.buffer(handle, offset, len)?;
        raw.drain_domain()?;
        raw.finish_previous_copy()?;
        raw.copy(ptr, RawCopy::Upload(&data), &mut 0)
    }))
}

/// `len` bytes of the buffer at `offset` to `dst`.
pub(super) extern "C" fn mkp_gpu_download(handle: u32, offset: u64, dst: *mut u8, len: usize) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if len == 0 {
        return 0;
    }
    if dst.is_null() {
        return -EFAULT;
    }
    let got = for_domain(|raw| {
        let ptr = raw.buffer(handle, offset, len)?;
        raw.drain_domain()?;
        raw.finish_previous_copy()?;
        let mut bytes = vec![0; len];
        raw.copy(ptr, RawCopy::Download(&mut bytes), &mut 0)?;
        Ok(bytes)
    });
    match got {
        Ok(data) => {
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dst, len) };
            0
        }
        Err(errno) => errno,
    }
}

/// An MKPSASS1 container (`bin_len` bytes at `bin_ptr`), checked and loaded for the calling
/// domain: `*out_pipe` names it.
pub(super) extern "C" fn mkp_gpu_load_kernel(bin_ptr: *const u8, bin_len: usize, out_pipe: *mut u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if bin_ptr.is_null() || out_pipe.is_null() {
        return -EFAULT;
    }
    if bin_len as u64 > GPU_DOMAIN_QUOTA {
        return -EINVAL;
    }
    let bytes = unsafe { std::slice::from_raw_parts(bin_ptr, bin_len) }.to_vec();
    let bin = match NvKernelBinary::decode(&bytes) {
        Ok(bin) => bin,
        Err(_) => return -EINVAL,
    };
    match for_domain(|raw| raw.allocate(bin.code_bytes.len() as u64, QUOTA_GRAIN, Some(&bin))) {
        Ok((handle, _)) => {
            unsafe { out_pipe.write_unaligned(handle) };
            0
        }
        Err(errno) => errno,
    }
}

/// Unloads one of the calling domain's kernels once the GPU is done with it.
pub(super) extern "C" fn mkp_gpu_unload_kernel(pipe: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    status(for_domain(|raw| raw.unload_kernel(pipe)))
}

/// A `gx x gy x gz` grid of the calling domain's kernel `pipe`. `params` holds `params_len`
/// bytes: one little-endian u64 per parameter slot, in the container's slot order (a buffer's
/// GPU address, which must lie in one of the caller's buffers, or a scalar's bits).
/// `*out_fence` is what `mkp_gpu_wait_fence` waits for.
pub(super) extern "C" fn mkp_gpu_dispatch(pipe: u32, gx: u32, gy: u32, gz: u32, params: *const u8, params_len: usize, out_fence: *mut u64) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if out_fence.is_null() || (params_len > 0 && params.is_null()) {
        return -EFAULT;
    }
    if params_len % 8 != 0 || params_len / 8 > MKPSASS_MAX_SLOTS {
        return -EINVAL;
    }
    let raw = if params_len == 0 { Vec::new() } else { unsafe { std::slice::from_raw_parts(params, params_len) }.to_vec() };
    let values: Vec<u64> = raw.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
    loop {
        let issued = for_domain(|raw| raw.section(|st| {
            let owner = raw.owner;
            let read = st.domains.get(&owner).map_or(0, |ctx| ctx.transfer_fence);
            if st.dev.completed_fence() < read { return Ok(Step::Wait(st.hal_wait(WaitChan::Kernel, read))); }
            st.dispatch(owner, pipe, [gx, gy, gz], &values).map(Step::Done)
        }));
        match issued {
            Ok(Step::Wait(w)) => {
                if let Err(err) = ScreenDevice::Published.wait(None, w.fence) { return nv_errno(err); }
            }
            Ok(Step::Done(f)) => {
                unsafe { out_fence.write_unaligned(f) };
                return 0;
            }
            Err(errno) => return errno,
        }
    }
}

/// Waits up to `timeout_ms` for `fence` of the calling domain's channel. 0, `-ETIMEDOUT`,
/// `-EFAULT` (its channel stopped on a GPU MMU fault), or another negative errno. The bridge's
/// lock is held only to look: the wait sleeps on the fence interrupt without it, at most 50 ms
/// at a time, so a domain's wait holds up no other domain and no frame of the window manager.
pub(super) extern "C" fn mkp_gpu_wait_fence(fence: u64, timeout_ms: u32) -> i32 {
    let owner = domain::relax_domain_base();
    if owner == 0 {
        return -EPERM;
    }
    let Some(tx) = primary_nv().tx.get() else { return -ENODEV };
    let deadline = tx.monotonic_ns().saturating_add(u64::from(timeout_ms) * 1_000_000);
    loop {
        let snapshot = {
            let mut guard = bridge();
            let Some(st) = guard.as_mut() else { return -ENODEV };
            let irq = st.dev.fence_irq_handle();
            // The interrupt's count before the look: a completion after the look wakes the
            // sleep below at once.
            let snapshot = match tx.fence_snapshot(irq) {
                Ok(snapshot) => snapshot,
                Err(err) => return nv_errno(err),
            };
            match st.domain_fence_done(owner, fence) {
                Ok(true) => return 0,
                Ok(false) => {}
                Err(errno) => return errno,
            }
            snapshot
        };
        let now = tx.monotonic_ns();
        if now >= deadline {
            return -ETIMEDOUT_I32;
        }
        let left = ((deadline - now) / 1_000_000).clamp(1, 50) as u32;
        if let Err(err) = tx.wait_fence_event(snapshot, left) { return nv_errno(err) }
    }
}

/// `width x height` pixels of the calling domain's buffer (rows `src_pitch` bytes apart, in
/// the screen's pixel order) to the screen at `(dst_x, dst_y)`.
pub(super) extern "C" fn mkp_gpu_present_vram_to_fb(handle: u32, src_pitch: u32, dst_x: u32, dst_y: u32, width: u32, height: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    let owner = domain::relax_domain_base();
    if owner == 0 { return -EPERM; }
    let source = PresentSource::Buffer { owner, handle, pitch: src_pitch, w: width, h: height };
    status(present_region(source, dst_x, dst_y).map(|_| ()))
}

/// VRAM the calling domain holds (0 outside a domain).
pub(super) extern "C" fn mkp_gpu_domain_bytes() -> u64 {
    let _kept = relax_compiler::zone_alloc::kept();
    for_domain(|raw| raw.section(|st| Ok(st.domain_bytes(raw.owner)))).unwrap_or(0)
}

/// The hardware channel the calling domain's GPU work runs on (`-ENODEV` before its first
/// buffer or kernel).
pub(super) extern "C" fn mkp_gpu_channel_id() -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    let chid = for_domain(|raw| raw.section(|st| {
        let ch = st.domains.get(&raw.owner).ok_or(-ENODEV)?.ch;
        st.dev.domain_chid(ch).and_then(|c| i32::try_from(c).ok()).ok_or(-ENODEV)
    }));
    chid.unwrap_or_else(|errno| errno)
}
}

impl GpuBridgeState {
    /// Channel 0's NVENC session for `w x h` pictures, taken out of the state for one encode
    /// (the caller puts it back); a session of another size is replaced.
    fn take_nvenc_session(&mut self, w: u32, h: u32) -> Result<NvencSession, i32> {
        if !self.dev.can_submit_nvenc() {
            return Err(-ENODEV);
        }
        if self.nvenc_sess.as_ref().is_none_or(|s| s.config.width != w || s.config.height != h) {
            if let Some(old) = self.nvenc_sess.take() {
                let _ = self.dev.destroy_nvenc_session(old);
            }
            self.nvenc_sess = Some(self.dev.create_nvenc_session(NvencConfig::h264_default(w, h)).map_err(nv_errno)?);
        }
        self.nvenc_sess.take().ok_or(-ENODEV)
    }

    /// `owner`'s buffer `surface.handle` as the NV12 picture NVENC reads in place: the luma
    /// plane, then the chroma plane, rows `NVENC_PITCH_ALIGN`-aligned. `-EAGAIN` while a
    /// dispatch of the owner may still write it.
    fn nvenc_surface_of(&mut self, owner: u64, surface: HwEncSurface) -> Result<Nv12VramSurface, i32> {
        if surface.format != hwenc_bridge::FORMAT_NV12 {
            return Err(-hwenc_bridge::EOPNOTSUPP);
        }
        NvencConfig::h264_default(surface.width, surface.height).validate().map_err(nv_errno)?;
        let handle = u32::try_from(surface.handle).map_err(|_| -ENOENT)?;
        let (ptr, len) = self.owned_alloc(owner, handle)?;
        let nv12 = Nv12VramSurface::from_vram_base(ptr, surface.width, surface.height);
        let chroma_bytes = u64::from(nv12.uv_pitch) * u64::from(surface.height / 2);
        if surface.stride_bytes != nv12.y_pitch || nv12.uv_va.0 - ptr.0 + chroma_bytes > len {
            return Err(-EINVAL);
        }
        if let Some(ch) = self.domains.get(&owner).map(|ctx| ctx.ch) {
            let pending = self.dev.domain_last_fence(ch).ok_or(-ENOENT)?;
            if self.dev.domain_completed_fence(ch).map_err(nv_errno)? < pending && self.domain_fault(owner).is_none() {
                return Err(-EAGAIN);
            }
        }
        Ok(nv12)
    }
}

/// Channel 0's NVENC engine as the machine's hardware H.264 encoder (`hwenc_bridge`). It
/// reports no encoder until a booted NVIDIA GPU with an NVENC class is up, and none again
/// after the GPU is taken down or channel 0 faults.
struct NvencProvider {
    adapter: &'static NvAdapter,
}

struct BoostJob(VideoBoostJob<'static, PalNvTransport>);

// SAFETY: PalNvTransport is thread-safe. The job holds the GSP link's Arc,
// which serializes access and loses its guard before device teardown.
unsafe impl Send for BoostJob {}

impl BoostJob {
    fn worker() -> mpsc::SyncSender<Self> {
        // A job drains every request coalesced on the device's GSP link.
        let (send, jobs) = mpsc::sync_channel::<Self>(1);
        let thread = std::thread::Builder::new().name("nv-boost".into()).spawn(move || {
            for job in jobs { let _ = job.0.run(); }
        });
        if let Err(err) = thread { console(&format!("the GPU boost thread did not start: {err}")); }
        send
    }
}

impl GpuBridgeState {
    fn boost(&self, job: VideoBoostJob<'static, PalNvTransport>) {
        if let Some(worker) = &self.boosts {
            // Full means another job for this same link is already pending.
            if let Err(mpsc::TrySendError::Disconnected(_)) = worker.try_send(BoostJob(job)) {
                console("GPU boost worker disconnected");
            }
        }
    }

    pub(crate) fn dispatch_boost(&mut self) {
        if let Some(job) = self.dev.take_perf_boost_job() { self.boost(job); }
    }
}

struct ScanoutTicket {
    adapter: &'static NvAdapter,
    /// None once spent.
    ticket: Option<NvencTicket<'static, PalNvTransport>>,
}

// SAFETY: PalNvTransport is thread-safe. The ticket's Arc pins coherent DMA,
// and the worker exclusively owns completion and readback for its slot.
unsafe impl Send for ScanoutTicket {}

impl HwEncTicket for ScanoutTicket {
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<bool, i32> {
        let mut ticket = self.ticket.take().ok_or(-EINVAL)?;
        // The ticket is spent whatever the answer, so none may ask the caller to try again.
        let errno = |e| match nv_errno(e) { e if e == -EAGAIN => -EIO, e => e };
        let result = ticket.wait_bitstream(out);
        let mut guard = self.adapter.lock();
        let st = guard.as_mut().ok_or(-ENODEV)?;
        if let Err(err) = result {
            st.dev.nvenc_abort(ticket);
            st.dev.poll_events().map_err(errno)?;
            return Err(errno(err));
        }
        st.dev.nvenc_finish(ticket).map_err(errno)
    }
}

impl HwEncProvider for NvencProvider {
    fn caps(&self) -> Option<HwEncCaps> {
        let guard = self.adapter.lock();
        let st = guard.as_ref()?;
        let screen = st.screen_mode().map(|(w, h, _)| [w, h]);
        (st.dev.can_submit_nvenc() && st.dev.fault_va().is_none()).then(|| HwEncCaps {
            kind: hwenc_bridge::KIND_NVIDIA_NVENC,
            name: "NVIDIA NVENC H.264",
            nominal_kbps: if screen.is_some() { makepad_os_nv::nvenc_gb202::DEFAULT_BITRATE_KBPS } else { NvencConfig::h264_default(0, 0).kbps },
            zero_copy_surface: true,
            is_hevc: false,
            fixed_size: screen,
        })
    }

    fn encode_rgbx(&mut self, rgbx: &[u32], width: u32, height: u32, force_key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
        let mut guard = self.adapter.lock();
        let st = guard.as_mut().ok_or(-ENODEV)?;
        let mut sess = st.take_nvenc_session(width, height)?;
        let res = st.dev.nvenc_encode_rgbx(&mut sess, rgbx, force_key, out);
        st.nvenc_sess = Some(sess);
        res.map(|frame| frame.is_idr).map_err(nv_errno)
    }

    fn is_pipelined_surface(&self) -> bool {
        self.adapter.lock().as_ref().is_some_and(|st| st.native_display() && st.dev.can_submit_nvenc())
    }

    fn submit_surface(&mut self, _owner: u64, surface: HwEncSurface, force_key: bool) -> Result<Box<dyn HwEncTicket>, i32> {
        if surface.format != hwenc_bridge::FORMAT_BGRA8888 || surface.handle != 0 {
            return Err(-hwenc_bridge::EOPNOTSUPP);
        }
        let mut guard = self.adapter.lock();
        let st = guard.as_mut().ok_or(-ENODEV)?;
        // Between two outputs the screen shows no window's picture.
        if st.native_display() && st.screen_window_owner().is_none() { return Err(-EAGAIN) }
        let (front, wait_ce_seq) = st.latest_submitted_scanout_front().ok_or(-EAGAIN)?;
        // A virtual display resize can flip `front` while a previous-size frame is still in flight.
        if (front.w, front.h) != (surface.width, surface.height) {
            return Err(-EAGAIN);
        }
        let mut ticket = st.dev.nvenc_submit_bgra_vram(
            front.ptr, front.pitch, front.w, front.h, force_key, surface.bitrate_kbps, wait_ce_seq,
        ).map_err(nv_errno)?.ok_or(-EAGAIN)?;
        if let Some(boost) = ticket.take_boost() { st.boost(boost); }
        Ok(Box::new(ScanoutTicket { adapter: self.adapter, ticket: Some(ticket) }))
    }

    fn surface_idle(&mut self) {
        if let Some(st) = self.adapter.lock().as_mut() {
            if let Some(stop) = st.dev.nvenc_stop() { st.boost(stop); }
        }
    }

    fn encode_surface(&mut self, owner: u64, surface: HwEncSurface, force_key: bool, out: &mut Vec<u8>) -> Result<bool, i32> {
        let mut guard = self.adapter.lock();
        let st = guard.as_mut().ok_or(-ENODEV)?;
        let nv12 = st.nvenc_surface_of(owner, surface)?;
        let mut sess = st.take_nvenc_session(surface.width, surface.height)?;
        let res = st.dev.nvenc_encode_vram_nv12(&mut sess, nv12, force_key, out);
        st.nvenc_sess = Some(sess);
        res.map(|frame| frame.is_idr).map_err(nv_errno)
    }
}

/// Returns 1 when a booted NVIDIA GPU with an NVENC hardware encoder class is available
/// (`mkp_hwenc_caps` under the name stores built before it call).
#[cfg(feature = "selftest")]
extern "C" fn mkp_nvenc_available() -> i32 {
    i32::from(hwenc_bridge::caps().is_some_and(|caps| caps.kind == hwenc_bridge::KIND_NVIDIA_NVENC))
}

#[cfg(feature = "selftest")]
pub(crate) fn register_gpu_symbols() -> Result<(), String> {
    let symbols: [(&'static str, usize); 14] = [
        ("mkp_gpu_info", mkp_gpu_info as *const () as usize),
        ("mkp_gpu_alloc", mkp_gpu_alloc as *const () as usize),
        ("mkp_gpu_free", mkp_gpu_free as *const () as usize),
        ("mkp_gpu_upload", mkp_gpu_upload as *const () as usize),
        ("mkp_gpu_download", mkp_gpu_download as *const () as usize),
        ("mkp_gpu_load_kernel", mkp_gpu_load_kernel as *const () as usize),
        ("mkp_gpu_unload_kernel", mkp_gpu_unload_kernel as *const () as usize),
        ("mkp_gpu_dispatch", mkp_gpu_dispatch as *const () as usize),
        ("mkp_gpu_wait_fence", mkp_gpu_wait_fence as *const () as usize),
        ("mkp_gpu_present_vram_to_fb", mkp_gpu_present_vram_to_fb as *const () as usize),
        ("mkp_gpu_domain_bytes", mkp_gpu_domain_bytes as *const () as usize),
        ("mkp_gpu_channel_id", mkp_gpu_channel_id as *const () as usize),
        ("mkp_nvenc_available", mkp_nvenc_available as *const () as usize),
        // the same function and signature as `mkp_hwenc_encode_frame`
        ("mkp_nvenc_encode_frame", hwenc_bridge::mkp_hwenc_encode_frame as *const () as usize),
    ];
    for (name, addr) in symbols {
        if !shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the host function {name}"));
        }
    }
    register_hwenc_provider();
    hwenc_bridge::register_symbols()
}

/// Makes NVENC the machine's hardware H.264 encoder. Never called under the bridge's lock.
pub(crate) fn register_hwenc_provider() {
    let adapter = primary_nv();
    hwenc_bridge::register_provider_at(adapter.id, Box::new(NvencProvider { adapter }));
}

fn s3f_cfg() -> NvConfig {
    NvConfig { log_sink: Some(console), ..NvConfig::mock() }
}

/// Read a software VRAM snapshot in contiguous 16-byte sectors for the CPU
/// framebuffer or a diagnostic comparison. Native display never reads pixels.
#[cfg(any(feature = "selftest", feature = "cpu-gop"))]
fn read_software_pixels(surface: Surface3d, src: &[u8], pixels: &mut Vec<u8>) -> Result<(), NvError> {
    if surface.format.bytes_per_texel() != 4 || surface.byte_len() > src.len() as u64 {
        return Err(NvError::InvalidArg("invalid software window"));
    }
    let stride = surface.w as usize * 4;
    pixels.resize(stride * surface.h as usize, 0);
    for (y, row) in pixels.chunks_exact_mut(stride).enumerate() {
        for (x, sector) in row.chunks_mut(16).enumerate() {
            let at = surface.texel_offset(4 * x as u32, y as u32) as usize;
            sector.copy_from_slice(&src[at..at + sector.len()]);
        }
    }
    Ok(())
}

// --- the Slice 3F / 6A / 6B / 6C gates -----------------------------------------------------------

#[cfg(feature = "selftest")]
pub use selftest_s3f_s6b::{s3f_main, s6a_main, s6b_main};
#[cfg(feature = "selftest")]
pub(crate) use selftest_s3f_s6b::{s6c_deferred_free, s6c_expired_header, s6c_raw_progress};

#[cfg(feature = "selftest")]
mod selftest_s3f_s6b {
use super::selftest_s3b::pattern;
use super::*;

/// One of the gate's kernels: its container as stored and read back, and its layout (what
/// its parameter blocks are packed by).
pub(super) struct GateKernel {
    name: &'static str,
    pub(super) bin: NvKernelBinary,
    pub(super) layout: ComputeLayout,
}

/// The four kernels, in the order `KERNEL_NAMES` lists them.
struct GateKernels {
    rms: GateKernel,
    silu: GateKernel,
    add: GateKernel,
    fb: GateKernel,
}

fn named(names: &[&'static str]) -> Vec<(&'static str, LiveId)> {
    names.iter().map(|&n| (n, LiveId::from_str(n))).collect()
}

/// Compiles `sass` into its MKPSASS1 container, puts it in the store under every key in
/// `keys` and reads the first back through the file system; the container decoded from what
/// came back.
pub(super) fn persist_kernel(pal: &KernelPalTable, name: &'static str, sass: &CompiledSass, layout: ComputeLayout, slots: &[&'static str], keys: &[String]) -> Result<(GateKernel, usize), String> {
    let bin = NvKernelBinary::from_compiled_sass(sass, &named(slots)).map_err(e)?;
    let (decoded, len) = store_container(pal, &bin, keys)?;
    Ok((GateKernel { name, bin: decoded, layout }, len))
}

/// Puts the container `bin` in the store under every key in `keys` and reads the first back
/// through the file system; the container decoded from what came back, and its length.
pub(super) fn store_container(pal: &KernelPalTable, bin: &NvKernelBinary, keys: &[String]) -> Result<(NvKernelBinary, usize), String> {
    let bytes = bin.encode().map_err(e)?;
    for key in keys {
        let r = (pal.store_put)(key.as_ptr(), key.len(), bytes.as_ptr(), bytes.len());
        ensure(r == 0, || format!("store_put {key}: error {r}"))?;
        shim::invalidate_ram_path(key);
    }
    let back = std::fs::read(&keys[0]).map_err(|err| format!("{}: {err}", keys[0]))?;
    ensure(back == bytes, || format!("{} read back {} bytes, not the {} put", keys[0], back.len(), bytes.len()))?;
    let decoded = NvKernelBinary::decode(&back).map_err(|err| format!("{}: {err}", keys[0]))?;
    ensure(decoded == *bin, || format!("{} decodes to another kernel", keys[0]))?;
    // Fail-closed: one flipped bit of code, and the CRC refuses the container.
    let mut bad = back.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0x40;
    ensure(NvKernelBinary::decode(&bad).is_err(), || format!("{}: a flipped bit was accepted", keys[0]))?;
    Ok((decoded, bytes.len()))
}

fn build_gate_kernels(pal: &KernelPalTable) -> Result<(GateKernels, String), String> {
    let key = |n: &str| format!("/gpu/kernels/{n}.mkpsass");
    let (rs, rl) = rms_norm_sass().map_err(e)?;
    let (ss, sl) = silu_mul_sass().map_err(e)?;
    let (module, entry, al) = vec_add_ir().map_err(e)?;
    let asass = compile_ir(&module, entry, &al, CompileOptions::default())?;
    let (fs, fl) = fb_gradient_sass().map_err(e)?;
    let (rms, rn) = persist_kernel(pal, "rms_norm", &rs, rl, &["x", "w", "y", "dim", "inv_dim", "eps"], &[key("rms_norm")])?;
    let (silu, sn) = persist_kernel(pal, "silu_mul", &ss, sl, &["gate", "up", "out", "n"], &[key("silu_mul")])?;
    // The domains read their copies from their own folders: /gpu/kernels is outside them.
    let add_keys = [key("vec_add"), format!("{GPU_APP_FOLDER}/vec_add.mkpsass"), format!("{GPU_CRASH_FOLDER}/vec_add.mkpsass")];
    let (add, an) = persist_kernel(pal, "vec_add", &asass, al, &["a", "b", "c", "n"], &add_keys)?;
    let (fb, fnb) = persist_kernel(pal, "fb_gradient", &fs, fl, &["fb", "width", "height", "stride", "seed", "is_rgbx"], &[key("fb_gradient")])?;
    let order: Vec<&str> = add.bin.slots.iter().map(|s| s.name.as_str()).collect();
    // gpu_app passes vec_add's parameters in this order.
    ensure(order == ["c", "a", "b", "n"], || format!("vec_add's slots are {order:?}, not the c, a, b, n gpu_app passes"))?;
    let detail = format!("{} {rn} B, {} {sn} B, {} {an} B, {} {fnb} B", rms.name, silu.name, add.name, fb.name);
    Ok((GateKernels { rms, silu, add, fb }, detail))
}

/// Deterministic inputs of the three-stage pipeline, and its CPU reference.
struct Ml {
    rows: u32,
    dim: u32,
    x: Vec<f32>,
    w: Vec<f32>,
    up: Vec<f32>,
    bias: Vec<f32>,
}

impl Ml {
    fn new(rows: u32, dim: u32, seed: u32) -> Ml {
        let n = (rows * dim) as usize;
        let f = |i: usize, k: u32| ((i as u32).wrapping_mul(2_654_435_761).wrapping_add(seed * k) >> 8) as f32 / (1 << 24) as f32 * 4.0 - 2.0;
        Ml {
            rows,
            dim,
            x: (0..n).map(|i| f(i, 3)).collect(),
            w: (0..dim as usize).map(|i| 0.5 + f(i, 5).abs() * 0.5).collect(),
            up: (0..n).map(|i| f(i, 7)).collect(),
            bias: (0..n).map(|i| f(i, 11) * 0.25).collect(),
        }
    }

    fn reference(&self) -> Vec<f32> {
        let y = rms_norm_cpu_ref(&self.x, &self.w, self.rows as usize, self.dim as usize, 1e-5);
        let s = silu_mul_cpu_ref(&y, &self.up);
        s.iter().zip(&self.bias).map(|(a, b)| a + b).collect()
    }
}

fn max_err(got: &[u8], want: &[f32]) -> f32 {
    got.chunks(4).zip(want).map(|(b, w)| (f32::from_le_bytes(b.try_into().unwrap()) - w).abs()).fold(0.0, f32::max)
}

/// rms_norm, silu_mul and vec_add loaded from their containers into the registry.
fn register_ml(d: &mut NvDevice<'_, PalNvTransport>, k: &GateKernels) -> Result<[PipelineId; 3], String> {
    let mut ids = Vec::new();
    for g in [&k.rms, &k.silu, &k.add] {
        match d.upload_kernel_binary(&g.bin) {
            Ok(kernel) => ids.push(d.register_kernel(kernel)),
            Err(err) => {
                for id in ids {
                    let _ = d.unregister_kernel(id);
                }
                return Err(format!("{}: {err}", g.name));
            }
        }
    }
    Ok([ids[0], ids[1], ids[2]])
}

/// Checkpoint 14: the pipeline as one command buffer (rms_norm, a barrier, silu_mul releasing
/// an inline semaphore, an acquire of it, vec_add reading its bias from pinned memory, a copy
/// to pinned memory) behind one doorbell.
fn ml_pipeline(tx: &PalNvTransport, d: &mut NvDevice<'_, PalNvTransport>, k: &GateKernels, ids: [PipelineId; 3]) -> Result<String, String> {
    let ml = Ml::new(4, 128, 1);
    let n = ml.rows * ml.dim;
    let bytes = 4 * u64::from(n);
    let mut vram = Vec::new();
    let mut pinned = Vec::new();
    let run = (|| -> Result<String, String> {
        for b in [bytes, 4 * u64::from(ml.dim), bytes, bytes, bytes, bytes] {
            vram.push(d.alloc_vram(b, 256).map_err(e)?);
        }
        let [x, w, up, y, s, c] = [vram[0], vram[1], vram[2], vram[3], vram[4], vram[5]];
        d.dma_h2d(x, &f32_bytes(&ml.x)).map_err(e)?;
        d.dma_h2d(w, &f32_bytes(&ml.w)).map_err(e)?;
        d.dma_h2d(up, &f32_bytes(&ml.up)).map_err(e)?;
        for b in [bytes as usize, bytes as usize, 64] {
            pinned.push(d.alloc_pinned(b, 0).map_err(e)?);
        }
        let (bias, out, sem) = (pinned[0], pinned[1], pinned[2]);
        d.pinned_write(bias.id, 0, &f32_bytes(&ml.bias)).map_err(e)?;
        d.pinned_write(sem.id, 0, &[0u8; 64]).map_err(e)?;
        let mut cb = NvCmdBuffer::new();
        cb.dispatch_params(ids[0], [ml.rows, 1, 1], &rms_norm_params(&k.rms.layout, x, w, y, ml.dim, 1e-5).map_err(e)?);
        cb.barrier_all();
        cb.dispatch_signaling(ids[1], [n.div_ceil(64), 1, 1], &silu_mul_params(&k.silu.layout, y, up, s, n).map_err(e)?, sem.gpu_va, INLINE_SEM_PAYLOAD);
        cb.sem_acquire_geq(sem.gpu_va, INLINE_SEM_PAYLOAD);
        cb.dispatch_params(ids[2], [n.div_ceil(256), 1, 1], &vec_add_params(&k.add.layout, c, s, bias.gpu_va, n).map_err(e)?);
        cb.barrier_all();
        cb.copy_buffer(out.gpu_va, c, bytes);
        ensure(cb.error().is_none(), || format!("the command buffer recorded an error: {:?}", cb.error()))?;
        let before = tx.doorbells();
        let f = d.submit_cmd_buffer(&cb).map_err(e)?;
        d.wait_fence(f, d.config().rpc_timeout_ms).map_err(e)?;
        let rung = tx.doorbells() - before;
        ensure(rung == 1, || format!("{} commands rang the doorbell {rung} times", cb.len()))?;
        let mut word = [0u8; 8];
        d.pinned_read(sem.id, 0, &mut word).map_err(e)?;
        let sem_word = u64::from_le_bytes(word);
        ensure(sem_word == INLINE_SEM_PAYLOAD, || format!("silu_mul's QMD released {sem_word:#x}, not {INLINE_SEM_PAYLOAD:#x}"))?;
        let mut got = vec![0u8; bytes as usize];
        d.pinned_read(out.id, 0, &mut got).map_err(e)?;
        let err = max_err(&got, &ml.reference());
        ensure(err <= 1e-5, || format!("rms_norm -> silu_mul -> vec_add against the CPU: max error {err}"))?;
        Ok(format!(
            "{} commands ({}x{} rms_norm -> silu_mul {n} with inline semaphore {INLINE_SEM_PAYLOAD:#x} -> vec_add + pinned bias -> copy to pinned) behind 1 doorbell, max error {err:e}",
            cb.len(),
            ml.rows,
            ml.dim
        ))
    })();
    for p in vram {
        d.free_vram(p).map_err(e)?;
    }
    for p in pinned {
        d.free_pinned(p.id).map_err(e)?;
    }
    run
}

/// Checkpoint 15 (and every teardown cycle): the pipeline captured once into a VRAM graph and
/// replayed `replays` times with fresh inputs, one doorbell each.
fn graph_replays(tx: &PalNvTransport, d: &mut NvDevice<'_, PalNvTransport>, k: &GateKernels, ids: [PipelineId; 3], replays: u32) -> Result<String, String> {
    let ml = Ml::new(2, 96, 1);
    let n = ml.rows * ml.dim;
    let bytes = 4 * u64::from(n);
    let mut vram = Vec::new();
    let run = (|| -> Result<String, String> {
        for b in [bytes, 4 * u64::from(ml.dim), bytes, bytes, bytes, bytes, bytes] {
            vram.push(d.alloc_vram(b, 256).map_err(e)?);
        }
        let [x, w, up, y, s, bias, c] = [vram[0], vram[1], vram[2], vram[3], vram[4], vram[5], vram[6]];
        d.dma_h2d(w, &f32_bytes(&ml.w)).map_err(e)?;
        d.dma_h2d(up, &f32_bytes(&ml.up)).map_err(e)?;
        d.dma_h2d(bias, &f32_bytes(&ml.bias)).map_err(e)?;
        let mut cb = NvCmdBuffer::new();
        cb.dispatch_params(ids[0], [ml.rows, 1, 1], &rms_norm_params(&k.rms.layout, x, w, y, ml.dim, 1e-5).map_err(e)?);
        cb.barrier_all();
        cb.dispatch_params(ids[1], [n.div_ceil(64), 1, 1], &silu_mul_params(&k.silu.layout, y, up, s, n).map_err(e)?);
        cb.barrier_all();
        cb.dispatch_params(ids[2], [n.div_ceil(256), 1, 1], &vec_add_params(&k.add.layout, c, s, bias, n).map_err(e)?);
        let graph = d.instantiate_graph(&cb).map_err(e)?;
        let replayed = (|| -> Result<(f32, u32), String> {
            ensure(d.pipeline_graph_refs(ids[0]) == Some(1), || "the graph holds no reference on rms_norm".into())?;
            ensure(d.unregister_kernel(ids[1]).is_err(), || "a kernel a live graph replays was unregistered".into())?;
            let mut worst = 0f32;
            for replay in 0..replays {
                let fresh = Ml { x: Ml::new(ml.rows, ml.dim, 10 + replay).x, ..Ml::new(ml.rows, ml.dim, 1) };
                d.dma_h2d(x, &f32_bytes(&fresh.x)).map_err(e)?;
                let before = tx.doorbells();
                let f = d.launch_graph(&graph).map_err(e)?;
                d.wait_fence(f, d.config().rpc_timeout_ms).map_err(e)?;
                let rung = tx.doorbells() - before;
                ensure(rung == 1, || format!("replay {replay} rang the doorbell {rung} times"))?;
                let mut got = vec![0u8; bytes as usize];
                d.dma_d2h(&mut got, c).map_err(e)?;
                let err = max_err(&got, &fresh.reference());
                ensure(err <= 1e-5, || format!("replay {replay}: max error {err}"))?;
                worst = worst.max(err);
            }
            Ok((worst, graph.pushbuf_dwords()))
        })();
        d.free_graph(graph).map_err(e)?;
        let (worst, dwords) = replayed?;
        ensure(d.pipeline_graph_refs(ids[0]) == Some(0), || "freeing the graph left a reference on rms_norm".into())?;
        Ok(format!("3 dispatches captured into a {dwords}-dword VRAM pushbuffer, {replays} replays with fresh inputs, 1 doorbell each, max error {worst:e}"))
    })();
    for p in vram {
        d.free_vram(p).map_err(e)?;
    }
    run
}

/// Checkpoint 16: the framebuffer shader fills a screen-sized VRAM image in 16 x 16 CTAs; the
/// copy engine blits it (2D) to pinned memory and the rows go to the screen. Every pixel on
/// the screen is checked against the CPU's.
fn fb_shader(k: &GateKernels) -> Result<String, String> {
    let (pal, kernel, image) = with_bridge(|st| {
        let pal = st.pal;
        let (w, h) = (pal.fb.width, pal.fb.height);
        ensure(fb_rect_ok(pal, 0, 0, w, h), || format!("no screen to draw on: {:?}, mapped at {:#x}", pal.fb, pal.fb_va))?;
        let kernel = st.dev.upload_kernel_binary(&k.fb.bin).map_err(e)?;
        match st.dev.alloc_vram(u64::from(w) * u64::from(h) * 4, 4096) {
            Ok(image) => Ok((pal, kernel, image)),
            Err(err) => {
                st.dev.free_kernel(kernel).map_err(e)?;
                Err(e(err))
            }
        }
    })?;
    let (w, h) = (pal.fb.width, pal.fb.height);
    let is_rgbx = PixelFormat::from_u32(pal.fb.format) == PixelFormat::Rgbx8888;
    let grid = [w.div_ceil(16), h.div_ceil(16), 1];
    let run = (|| -> Result<(), String> {
        let params = fb_gradient_params(&k.fb.layout, image, w, h, w, FB_SEED, is_rgbx).map_err(e)?;
        let f = with_bridge(|st| st.dev.launch_kernel(&kernel, grid, &params).map_err(e))?;
        ScreenDevice::Published.wait(None, f).map_err(e)?;
        present_gate(image, w * 4, 0, 0, w, h)
    })();
    with_bridge(|st| {
        release_gate_target(st, image, u64::from(w) * u64::from(h) * 4)?;
        st.dev.free_kernel(kernel).map_err(e)
    })?;
    run?;
    let mut wrong = 0usize;
    let mut first = None;
    for y in 0..h {
        for x in 0..w {
            let (got, want) = (fb_pixel(pal, x, y), fb_gradient_pixel(x, y, w, h, FB_SEED, is_rgbx));
            if got != want {
                wrong += 1;
                first.get_or_insert((x, y, got, want));
            }
        }
    }
    ensure(wrong == 0, || format!("{wrong} pixels differ from the CPU's; the first {first:x?}"))?;
    let probe = |x, y| fb_pixel(pal, x, y);
    Ok(format!(
        "{w}x{h} {} in [{}, {}, 1] CTAs of 16x16, VRAM -> CE 2D blit -> pinned -> GOP, all {} pixels exact; corners {:#08x} {:#08x} {:#08x} {:#08x}",
        if is_rgbx { "RGBX" } else { "BGRX" },
        grid[0],
        grid[1],
        u64::from(w) * u64::from(h),
        probe(16, 16),
        probe(w - 16, 16),
        probe(16, h - 16),
        probe(w - 16, h - 16)
    ))
}

/// The unit `gpu_app` and `gpu_crash` are compiled in, the way `domains` makes its units.
struct GpuUnit {
    unit: Box<Unit>,
    _session: Arc<relax_compiler::Session>,
    app: u32,
    crash: u32,
}

fn build_gpu_unit() -> Result<GpuUnit, String> {
    std::env::set_var("RELAX_STD", "/std");
    std::env::set_var("HOME", "/tmp");
    std::env::set_var("RELAX_CACHE_DIR", "/tmp/relax");
    relax_compiler::pmhost::install();
    jit::CHECK_FIRST.store(false, Ordering::Relaxed);
    let session = Arc::new(relax_compiler::Session::default());
    let cfg = relax_compiler::cfg::CfgSet::host(&session, &[]);
    let mut prog = Program::new(&session);
    let (core, base_deps) = relax_compiler::load_std_crates(&session, &mut prog)?;
    let app = prog.load_crate_deferred("gpu_app", GPU_APP_ROOT, 2021, cfg.clone(), base_deps.clone())?;
    let crash = prog.load_crate_deferred("gpu_crash", GPU_CRASH_ROOT, 2021, cfg, base_deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() {
        return Err(format!("the GPU apps do not load:\n{}", prog.errors.join("\n")));
    }
    let mut tcx = Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    // A module load finds the running unit through this.
    unsafe { jit::set_runtime_unit(&mut *unit as *mut Unit) };
    if jit::FAULTS_FATAL.load(Ordering::Relaxed) {
        return Err("faults in compiled code are set to end the image, so a domain's crash cannot be contained".to_string());
    }
    Ok(GpuUnit { unit, _session: session, app, crash })
}

/// The compiled entry of `main` at the root of crate `krate`.
fn main_of(unit: &mut Unit, krate: u32) -> Result<u64, String> {
    let def = (0..unit.prog.defs.len())
        .map(|i| DefId(i as u32))
        .find(|&d| unit.prog.def(d).krate == krate && unit.prog.name(d) == "main")
        .ok_or_else(|| format!("crate {krate} defines no `main`"))?;
    Ok(owner::call(owner::Class::Program, || {
        let f = unit.fn_id(FnKey::Inst(def, vec![]));
        unit.entry(f)
    }))
}

/// One domain's `main` on a thread of its own, held to `folder`: `Ok` when it returned, the
/// crash (`kind`, message, fault address) when it did not.
fn run_domain(name: &str, stack: usize, folder: &'static str, up: *mut Unit, base: u64, entry: u64) -> Result<Result<(), (String, String, u64)>, String> {
    let up = UnitPtr(up);
    domains::on_thread(name, stack, Some(folder), move || {
        let up = up;
        unsafe { jit::call_jit_in(up.0, base, entry, 0) }.map(|_| ()).map_err(|panic| (panic.kind, panic.message, panic.fault_addr))
    })
}

/// Checkpoint 17: `gpu_app` runs vec_add and shows its banner through the domain functions;
/// `gpu_crash` is refused another domain's buffer and an allocation past its quota, runs its
/// stack into the guard page and is reclaimed; another domain's buffer survives all of it.
fn domain_gpu(gu: &mut GpuUnit) -> Result<String, String> {
    let app_entry = main_of(&mut gu.unit, gu.app)?;
    let crash_entry = main_of(&mut gu.unit, gu.crash)?;
    let up: *mut Unit = &mut *gu.unit;
    let pal = with_bridge(|st| Ok(st.pal))?;
    let is_rgbx = PixelFormat::from_u32(pal.fb.format) == PixelFormat::Rgbx8888;

    // A buffer of a third domain (a static block with no thread): what gpu_crash reaches for.
    let victim_owner = domain::create(unsafe { &*up });
    let victim_bytes = pattern(4096, 0x3F17);
    let victim = with_bridge(|st| {
        let (h, ptr) = st.alloc(victim_owner, victim_bytes.len() as u64, 256, AllocKind::Buffer).map_err(|errno| format!("the third domain's buffer: errno {errno}"))?;
        st.dev.dma_h2d(ptr, &victim_bytes).map_err(e)?;
        Ok((h, ptr))
    })?;

    let result = (|| -> Result<String, String> {
        let app_base = domain::create(unsafe { &*up });
        let app = run_domain("domain-gpu_app", 1 << 20, GPU_APP_FOLDER, up, app_base, app_entry);
        let left = reclaim_domain_gpu(app_base);
        domain::destroy(app_base);
        match app? {
            Ok(()) => {}
            Err((kind, message, _)) => return Err(format!("gpu_app ended in a {kind}: {message}")),
        }
        ensure(left == (0, 0), || format!("gpu_app returned holding {} buffers and {} kernels", left.0, left.1))?;
        let (bx, by, bw, bh) = BANNER;
        let emerald = makepad_os_nv::launch::pack_pixel(FB_MARKERS[1].0, FB_MARKERS[1].1, FB_MARKERS[1].2, is_rgbx);
        for (x, y) in [(bx, by), (bx + bw / 2, by + bh / 2), (bx + bw - 1, by + bh - 1)] {
            let got = fb_pixel(pal, x, y);
            ensure(got == emerald, || format!("the banner's pixel ({x}, {y}) is {got:#08x}, not emerald {emerald:#08x}"))?;
        }
        let beside = fb_pixel(pal, bx - 1, by);
        let want = fb_gradient_pixel(bx - 1, by, pal.fb.width, pal.fb.height, FB_SEED, is_rgbx);
        ensure(beside == want, || format!("the pixel left of the banner is {beside:#08x}, not the gradient's {want:#08x}"))?;

        let (eperm0, enomem0, vram0) = with_bridge(|st| Ok((st.refused_eperm, st.refused_enomem, st.dev.vram_live_allocs())))?;
        let crash_base = domain::create(unsafe { &*up });
        let crash = run_domain("domain-gpu_crash", CRASH_STACK, GPU_CRASH_FOLDER, up, crash_base, crash_entry);
        let reclaimed = reclaim_domain_gpu(crash_base);
        let (held, eperm, enomem, vram) = with_bridge(|st| Ok((st.domain_bytes(crash_base), st.refused_eperm - eperm0, st.refused_enomem - enomem0, st.dev.vram_live_allocs())))?;
        domain::destroy(crash_base);
        let (kind, message, fault) = match crash? {
            Ok(()) => return Err("gpu_crash returned instead of crashing".into()),
            Err(crash) => crash,
        };
        ensure(fault != 0, || format!("gpu_crash ended in a {kind} with no fault address: {message}"))?;
        ensure(eperm >= 1, || "gpu_crash was never refused another domain's buffer".into())?;
        ensure(enomem >= 1, || "gpu_crash was never refused an allocation past its quota".into())?;
        ensure(reclaimed == (2, 1), || format!("the crash left {} buffers and {} kernels to reclaim, not 2 and 1", reclaimed.0, reclaimed.1))?;
        ensure(held == 0 && vram == vram0, || format!("after the reclaim gpu_crash holds {held} bytes; {vram} VRAM blocks live, {vram0} before it ran"))?;
        let mut back = vec![0u8; victim_bytes.len()];
        with_bridge(|st| st.dev.dma_d2h(&mut back, victim.1).map_err(e))?;
        ensure(back == victim_bytes, || "the third domain's buffer changed".into())?;
        Ok(format!(
            "gpu_app: vec_add 1024 bit-exact and a {bw}x{bh} emerald banner at ({bx}, {by}) through mkp_gpu_*; gpu_crash: {eperm} cross-domain frees -EPERM, {enomem} over-quota alloc -ENOMEM, {kind} at {fault:#x}, reclaimed {} buffers and {} kernel, VRAM blocks back to {vram}",
            reclaimed.0, reclaimed.1
        ))
    })();
    let freed = with_bridge(|st| st.free(victim_owner, victim.0).map_err(|errno| format!("freeing the third domain's buffer: errno {errno}")));
    domain::destroy(victim_owner);
    let detail = result?;
    freed?;
    Ok(detail)
}

/// Checkpoint 18: the bridge's device down, then boot / graph / shutdown cycles; the free
/// frames after the last are where they were after the first.
fn teardown_cycles(pal: &'static KernelPalTable, tx: &'static PalNvTransport, k: &GateKernels) -> Result<String, String> {
    let st = bridge().take().ok_or("the GPU bridge is not up")?;
    let pinned = st.dev.pinned_live_count();
    st.shutdown()?;
    let frames_at_start = (pal.free_frames)();
    let mut warm = 0;
    for cycle in 0..TEARDOWN_CYCLES {
        let mut d = NvDevice::probe_and_boot_with(tx, None, s3f_cfg()).map_err(|err| format!("cycle {cycle}: {err}"))?;
        tx.watch_doorbell(&d);
        let ran = register_ml(&mut d, k).and_then(|ids| {
            let r = graph_replays(tx, &mut d, k, ids, 1);
            for id in ids {
                d.unregister_kernel(id).map_err(e)?;
            }
            r
        });
        let live = (d.vram_live_allocs(), d.pinned_live_count(), d.pipeline_count());
        d.shutdown().map_err(|err| format!("cycle {cycle} shutdown: {err}"))?;
        ran.map_err(|why| format!("cycle {cycle}: {why}"))?;
        ensure(live == (0, 0, 0), || format!("cycle {cycle}: {live:?} VRAM blocks, pinned buffers and kernels live at shutdown"))?;
        if cycle == 0 {
            warm = (pal.free_frames)();
        }
    }
    let after = (pal.free_frames)();
    let delta = warm as i64 - after as i64;
    let rt_ipis = (pal.rt_core_ipi_count)();
    ensure(delta == 0, || format!("{delta} frames leaked over {} cycles after the first", TEARDOWN_CYCLES - 1))?;
    ensure(rt_ipis == 0, || format!("the realtime core took {rt_ipis} interrupts"))?;
    Ok(format!(
        "bridge down ({pinned} pinned staging buffer freed); {TEARDOWN_CYCLES} boot/graph/shutdown cycles, free frames {frames_at_start} -> {warm} after the first, {after} after the last (delta 0), 0 VRAM blocks live at each shutdown; 0 realtime-core IPIs"
    ))
}

pub fn s3f_main(pal: &'static KernelPalTable) -> bool {
    let tx: &'static PalNvTransport = match primary_nv().tx.get() {
        Some(tx) => tx,
        None => match PalNvTransport::open_mock(pal) {
            Ok(tx) => primary_nv().tx.get_or_init(|| tx),
            Err(err) => {
                println!("[FAIL] s3f_gsp_abi_profile_and_mkpsass_store_ok: {err}");
                return false;
            }
        },
    };
    let mut kernels: Option<GateKernels> = None;
    let kernels = &mut kernels;
    let mut ml_ids: Option<[PipelineId; 3]> = None;
    let ml_ids = &mut ml_ids;

    let abi_ok = step(
        "s3f_gsp_abi_profile_and_mkpsass_store_ok",
        AssertUnwindSafe(|| {
            let fw = synthetic_firmware(64);
            let info = inspect_fw_elf(&fw).map_err(e)?;
            console(&format!(
                "firmware inspect: {} bytes of image, {} of signature, {:?}, {} sections, crc32 {:#010x}, bare-metal profile {}",
                info.image_bytes,
                info.signature_bytes,
                info.abi,
                info.section_count,
                info.image_crc32,
                if info.bare_metal_supported { "locked" } else { "none" }
            ));
            ensure(info.abi == FirmwareAbiKind::MockBlackwell && !info.bare_metal_supported, || format!("the synthetic image inspects as {:?}, bare-metal {}", info.abi, info.bare_metal_supported))?;
            let dev = NvDevice::probe_and_boot_with(tx, None, s3f_cfg()).map_err(e)?;
            tx.watch_doorbell(&dev);
            let abi = dev.abi_profile();
            let ok = abi.kind == FirmwareAbiKind::MockBlackwell && !abi.silicon_headers_locked;
            let wpr = abi.wpr_meta_revision;
            *bridge() = Some(GpuBridgeState::new(pal, dev));
            ensure(ok, || format!("the device booted with the {:?} profile", abi.kind))?;
            let (k, detail) = build_gate_kernels(pal)?;
            *kernels = Some(k);
            register_gpu_symbols()?;
            Ok(format!("GSP-RM booted through the mock ABI profile (WPR meta revision {wpr}); MKPSASS1 in the store and read back byte-exact, a flipped bit refused: {detail}; 12 mkp_gpu_* host functions"))
        }),
    );

    let ml_ok = abi_ok
        && step(
            "s3f_cmd_encoder_ml_pipeline_and_inline_sem_ok",
            AssertUnwindSafe(|| {
                let k = kernels.as_ref().ok_or("no kernels")?;
                with_bridge(|st| {
                    let ids = register_ml(&mut st.dev, k)?;
                    *ml_ids = Some(ids);
                    ml_pipeline(tx, &mut st.dev, k, ids)
                })
            }),
        );

    let graph_ok = ml_ok
        && step(
            "s3f_nv_graph_single_doorbell_replay_ok",
            AssertUnwindSafe(|| {
                let k = kernels.as_ref().ok_or("no kernels")?;
                let ids = ml_ids.take().ok_or("no pipelines")?;
                with_bridge(|st| {
                    let r = graph_replays(tx, &mut st.dev, k, ids, 3);
                    for id in ids {
                        st.dev.unregister_kernel(id).map_err(e)?;
                    }
                    let left = st.dev.pipeline_count();
                    let detail = r?;
                    ensure(left == 0, || format!("{left} kernels still registered"))?;
                    Ok(detail)
                })
            }),
        );

    let fb_ok = graph_ok
        && step(
            "s3f_gpu_compute_fb_shader_2d_blit_gop_ok",
            AssertUnwindSafe(|| {
                let k = kernels.as_ref().ok_or("no kernels")?;
                fb_shader(k)
            }),
        );

    let mut gpu_unit: Option<GpuUnit> = None;
    let domain_ok = fb_ok
        && step(
            "s3f_jit_domain_gpu_bridge_and_crash_reclaim_ok",
            AssertUnwindSafe(|| {
                let gu = gpu_unit.insert(build_gpu_unit()?);
                domain_gpu(gu)
            }),
        );

    let leak_ok = domain_ok
        && step(
            "s3f_teardown_zero_leak_and_rt_zero_ipis_ok",
            AssertUnwindSafe(|| {
                let k = kernels.as_ref().ok_or("no kernels")?;
                teardown_cycles(pal, tx, k)
            }),
        );

    // A domain's thread that did start may have left code of this unit on a stack the image
    // still unwinds through: the unit is never dropped.
    std::mem::forget(gpu_unit);
    if let Some(st) = bridge().take() {
        if let Err(why) = st.shutdown() {
            println!("[nv] shutdown after a failed step: {why}");
        }
    }
    let passed = abi_ok && ml_ok && graph_ok && fb_ok && domain_ok && leak_ok;
    if passed {
        println!(
            "MAKEPADOS_SLICE3F_PASS: gsp_abi=ok mkpsass=ok cmd_graph=ok ml_pipeline=ok gpu_fb={}x{} domain_cap=ok crash_reclaim=0leak dma_leak=0 rt_no_ipi=ok",
            pal.fb.width, pal.fb.height
        );
    }
    passed
}

// =============================================================================================
// Slice 6A gate: 3D objects, scissored clears, a swap chain read while it is drawn
// =============================================================================================

/// The two domains of the gate (owners with no thread of their own: static-block bases no
/// real domain has).
const S6A_DRAW_OWNER: u64 = 0x6A00_0000_0000_1000;
const S6A_COMPUTE_OWNER: u64 = 0x6A00_0000_0000_2000;
/// The clear step's target, where it is shown, and its scissor.
const S6A_CLEAR: (u32, u32) = (120, 64);
const S6A_CLEAR_AT: (u32, u32) = (16, 16);
const S6A_SCISSOR: [u32; 4] = [24, 12, 64, 32];
const S6A_CLEAR_BASE: (u8, u8, u8) = (0x1E, 0x40, 0xAF);
const S6A_CLEAR_INSET: (u8, u8, u8) = (0xF5, 0x9E, 0x0B);
/// The swap chain, where it is shown, and how many frames the renderer draws at least.
const S6A_SWAP: (u32, u32) = (320, 240);
const S6A_SWAP_AT: (u32, u32) = (160, 160);
/// Four colours over three buffers: a buffer's next
/// frame never has the colour of the frame it holds, so a half-drawn buffer is two colours.
const S6A_SWAP_COLOURS: [(u8, u8, u8); 4] = [(0x10, 0xB9, 0x81), (0xE1, 0x1D, 0x48), (0x0E, 0xA5, 0xE9), (0xDA, 0xAF, 0x20)];
const S6A_FRAMES: u32 = 240;
/// The fronts the compositor shows while the renderer still draws, at least.
const S6A_LIVE_FRONTS: u32 = 48;
/// How long the renderer and the compositor of the gate may take together.
const S6A_SWAP_TIMEOUT_NS: u64 = 120_000_000_000;

pub(super) fn rgb_f32(c: (u8, u8, u8)) -> [f32; 4] {
    [f32::from(c.0) / 255.0, f32::from(c.1) / 255.0, f32::from(c.2) / 255.0, 1.0]
}

/// The screen pixel a clear to `c` gives, in a target of the screen's format.
fn s6a_pixel(c: (u8, u8, u8), is_rgbx: bool) -> u32 {
    makepad_os_nv::launch::pack_pixel(c.0, c.1, c.2, is_rgbx) | 0xFF00_0000
}

/// Raster state for clears: the whole target, or `scissor` of it.
pub(super) fn s6a_raster(target: &Surface3d, scissor: Option<[u32; 4]>) -> RasterState {
    RasterState { viewport: [0.0, 0.0, target.w as f32, target.h as f32], scissor, cull: Cull::None, depth_test: false, depth_write: false, depth_func: Compare::Always, blend: None, color_mask: 0xF }
}

/// One half of a frame: the top or the bottom half of `target` cleared to `c`.
pub(super) fn s6a_half(target: &Surface3d, c: (u8, u8, u8), bottom: bool) -> PushBuf {
    let half = target.h / 2;
    let (y, rows) = if bottom { (half, target.h - half) } else { (0, half) };
    let mut pb = PushBuf::new();
    let mut p = Push3d::new(&mut pb);
    p.set_targets(&[target], None);
    p.set_clear_rect([0, y, target.w, rows]);
    p.clear(Some((0, rgb_f32(c))), None);
    pb
}

/// The screen's pixel at `(x, y)` and the first pixel of `w x h` there that differs from it
/// (None: the rectangle is one solid colour).
fn s6a_solid(pal: &KernelPalTable, x: u32, y: u32, w: u32, h: u32) -> (u32, Option<(u32, u32, u32)>) {
    let first = fb_pixel(pal, x, y);
    for py in y..y + h {
        for px in x..x + w {
            let got = fb_pixel(pal, px, py);
            if got != first {
                return (first, Some((px, py, got)));
            }
        }
    }
    (first, None)
}

/// Checkpoint 1: the 3D class allocated and bound on channel 0 and on one domain's channel; a
/// domain that only computes has none.
fn s6a_objects(tx: &PalNvTransport, st: &mut GpuBridgeState) -> Result<String, String> {
    let class = st.dev.info().threed_class.ok_or("the GPU lists no 3D class the driver knows")?;
    ensure(class == THREED_CLASSES[0], || format!("the driver picked 3D class {class:#06x}, not the best one the device lists"))?;
    ensure(!st.dev.has_3d(), || "channel 0 has a 3D object before anyone asked".into())?;
    ensure(matches!(st.dev.submit_3d(&PushBuf::new()), Err(NvError::InvalidArg(_))), || "3D methods were taken with no 3D object".into())?;
    let before = tx.doorbells();
    st.dev.ensure_3d().map_err(e)?;
    let bound = tx.doorbells() - before;
    st.dev.ensure_3d().map_err(e)?;
    ensure(st.dev.has_3d() && bound == 1 && tx.doorbells() - before == 1, || format!("the bind took {bound} doorbells, a second ensure {}", tx.doorbells() - before - bound))?;
    let t = st.dev.config().rpc_timeout_ms;
    // Subchannel 0 carries the 3D class and the fence's host methods: both still work.
    let f = st.dev.submit_3d(&PushBuf::new()).map_err(e)?;
    st.dev.wait_fence(f, t).map_err(e)?;

    let draws = st.ensure_domain(S6A_DRAW_OWNER).map_err(errno("the drawing domain's channel"))?;
    let computes = st.ensure_domain(S6A_COMPUTE_OWNER).map_err(errno("the computing domain's channel"))?;
    st.dev.ensure_domain_3d(draws).map_err(e)?;
    ensure(st.dev.domain_has_3d(draws) && !st.dev.domain_has_3d(computes), || "the 3D object is not on the drawing domain's channel alone".into())?;
    ensure(matches!(st.dev.submit_3d_on(computes, &PushBuf::new()), Err(NvError::InvalidArg(_))), || "the computing domain's channel took 3D methods".into())?;
    let f = st.dev.submit_3d_on(draws, &PushBuf::new()).map_err(e)?;
    st.dev.wait_domain_fence(draws, f, t).map_err(e)?;
    st.dev.set_channel_priority(Some(draws), ChannelPriority::High).map_err(e)?;
    // The computing domain goes: nothing of a 3D object to free on it.
    let chid = st.dev.domain_chid(draws).unwrap_or(u32::MAX);
    let left = st.reclaim(S6A_COMPUTE_OWNER);
    ensure(left == (0, 0) && st.dev.domain_channel_count() == 1, || format!("the computing domain left {left:?}; {} domain channels", st.dev.domain_channel_count()))?;
    Ok(format!("3D class {class:#06x} allocated under channel 0 and domain channel {chid}, bound on subchannel 0 with one doorbell each; the compute-only domain allocated none"))
}

/// Checkpoint 2: a full clear and a scissored clear of a colour target in the screen's format
/// and of a block-linear depth target, read back texel by texel and shown on the screen.
fn s6a_clear() -> Result<String, String> {
    let ((w, h), (at_x, at_y), [sx, sy, sw, sh]) = (S6A_CLEAR, S6A_CLEAR_AT, S6A_SCISSOR);
    let (pal, format, color_at, depth_at) = with_bridge(|st| {
        let pal = st.pal;
        let format = st.screen_format();
        ensure(fb_rect_ok(pal, at_x, at_y, w, h), || format!("no screen to show the clear on: {:?}", pal.fb))?;
        let color_at = st.dev.alloc_surface_vram(Surface3d::blocklinear_bytes(w, h, format), 4096).map_err(e)?;
        match st.dev.alloc_surface_vram(Surface3d::blocklinear_bytes(w, h, SurfaceFormat::Depth32F), 4096) {
            Ok(depth_at) => Ok((pal, format, color_at, depth_at)),
            Err(err) => {
                st.dev.free_vram(color_at).map_err(e)?;
                Err(e(err))
            }
        }
    })?;
    let is_rgbx = PixelFormat::from_u32(pal.fb.format) == PixelFormat::Rgbx8888;
    let run = (|| -> Result<String, String> {
        let color = Surface3d::color_blocklinear(color_at, w, h, format).map_err(e)?;
        let depth = Surface3d::image(depth_at, w, h, SurfaceFormat::Depth32F).map_err(e)?;
        let (px, z) = with_bridge(|st| {
            let t = st.dev.config().rpc_timeout_ms;
            // Every byte starts as 0xEE, so what a clear did not write shows.
            for s in [&color, &depth] {
                let f = st.dev.memset32(s.ptr, 0xEEEE_EEEE, (s.byte_len() / 4) as u32).map_err(e)?;
                st.dev.wait_fence(f, t).map_err(e)?;
            }
            let mut pb = PushBuf::new();
            let mut p = Push3d::new(&mut pb);
            p.set_targets(&[&color], Some(&depth));
            p.set_raster(&s6a_raster(&color, None));
            p.clear(Some((0, rgb_f32(S6A_CLEAR_BASE))), Some(1.0));
            p.set_clear_rect(S6A_SCISSOR);
            p.clear(Some((0, rgb_f32(S6A_CLEAR_INSET))), Some(0.25));
            let f = st.dev.submit_3d(&pb).map_err(e)?;
            st.dev.wait_fence(f, t).map_err(e)?;

            let mut px = vec![0u8; color.byte_len() as usize];
            st.dev.dma_d2h(&mut px, color.ptr).map_err(e)?;
            let mut z = vec![0u8; depth.byte_len() as usize];
            st.dev.dma_d2h(&mut z, depth.ptr).map_err(e)?;
            Ok((px, z))
        })?;
        let (base, inset) = (s6a_pixel(S6A_CLEAR_BASE, is_rgbx), s6a_pixel(S6A_CLEAR_INSET, is_rgbx));
        for y in 0..h {
            for x in 0..w {
                let inside = (sx..sx + sw).contains(&x) && (sy..sy + sh).contains(&y);
                let got = u32::from_le_bytes(px[color.texel_offset(x, y) as usize..][..4].try_into().unwrap());
                let want = if inside { inset } else { base };
                ensure(got == want, || format!("the colour texel ({x}, {y}) is {got:#010x}, not {want:#010x}"))?;
                let got = f32::from_le_bytes(z[depth.texel_offset(x, y) as usize..][..4].try_into().unwrap());
                let want = if inside { 0.25 } else { 1.0 };
                ensure(got == want, || format!("the depth texel ({x}, {y}) is {got}, not {want}"))?;
            }
        }
        let written = px.chunks_exact(4).filter(|t| *t != [0xEE; 4]).count();
        ensure(written == (w * h) as usize, || format!("the colour clears wrote {written} texels, expected {}", w * h))?;
        let depth_written = z.chunks_exact(4).filter(|t| *t != [0xEE; 4]).count();
        ensure(depth_written == (w * h) as usize, || format!("the depth clears wrote {depth_written} texels, not {}", w * h))?;

        present_region(PresentSource::Image(color), at_x, at_y).map_err(errno("showing the clear"))?;
        for (x, y, want) in [(0, 0, base), (w - 1, h - 1, base), (sx, sy, inset), (sx + sw - 1, sy + sh - 1, inset), (sx - 1, sy, base), (sx + sw, sy + sh - 1, base)] {
            let got = fb_pixel(pal, at_x + x, at_y + y);
            ensure(got == want, || format!("the screen's pixel of texel ({x}, {y}) is {got:#010x}, not {want:#010x}"))?;
        }
        Ok(format!(
            "{w}x{h} {} block-linear ({} bytes) and ZF32 block-linear ({} bytes): a full clear and a {sw}x{sh} scissored clear at ({sx}, {sy}), all {} colour and depth texels exact, padding untouched, shown at ({at_x}, {at_y})",
            if is_rgbx { "RGBA8" } else { "BGRA8" },
            color.byte_len(),
            depth.byte_len(),
            w * h
        ))
    })();
    with_bridge(|st| {
        release_gate_target(st, color_at, Surface3d::blocklinear_bytes(w, h, format))?;
        st.dev.free_vram(depth_at).map_err(e)
    })?;
    run
}

/// Checkpoint 3: a renderer on the drawing domain's channel clears a swap chain's back buffer
/// to colours that change every frame, each frame in two submissions (top half, then bottom half), as fast
/// as the chain lets it, until it drew `S6A_FRAMES` and the compositor showed `S6A_LIVE_FRONTS`;
/// meanwhile the compositor shows the chain's front on the screen. Every frame it shows is one
/// solid colour, and every frame drawn reached the front. Returns the detail and the half
/// frames seen (0).
fn s6a_swap(pal: &'static KernelPalTable, tx: &'static PalNvTransport) -> Result<(String, u32), String> {
    let is_rgbx = PixelFormat::from_u32(pal.fb.format) == PixelFormat::Rgbx8888;
    let ((w, h), (x, y)) = (S6A_SWAP, S6A_SWAP_AT);
    ensure(fb_rect_ok(pal, x, y, w, h), || format!("no screen to show the swap chain on: {:?}", pal.fb))?;
    let owner = S6A_DRAW_OWNER;
    let swap = with_bridge(|st| st.swap_create(owner, w, h).map_err(errno("the swap chain")))?;
    let shown = present_swap(swap, x, y)?;
    ensure(!shown, || "a swap chain with no completed frame was shown".into())?;
    let deadline = tx.monotonic_ns().saturating_add(S6A_SWAP_TIMEOUT_NS);
    let stop = Arc::new(AtomicBool::new(false));
    let live = Arc::new(AtomicU32::new(0));

    let renderer = {
        let (stop, live) = (stop.clone(), live.clone());
        std::thread::Builder::new().name("s6a-render".to_string()).spawn(move || -> Result<(u32, u64), String> {
            let (mut drawn, mut skipped) = (0u32, 0u64);
            // A multiple of four, so the last frame is the fourth colour whatever the timing.
            while (drawn < S6A_FRAMES || live.load(Ordering::Acquire) < S6A_LIVE_FRONTS || drawn % 4 != 0) && !stop.load(Ordering::Acquire) {
                let colour = S6A_SWAP_COLOURS[(drawn % 4) as usize];
                // A back buffer frees up when the compositor shows a front: it wakes `live`.
                let seen_live = live.load(Ordering::Acquire);
                let back = with_bridge(|st| {
                    let Some(back) = st.swap_acquire(owner, swap).map_err(errno("acquiring the back buffer"))? else { return Ok(None) };
                    st.submit_3d(owner, &s6a_half(&back, colour, false)).map_err(errno("the top half"))?;
                    Ok(Some(back))
                })?;
                let Some(back) = back else {
                    // Its last frame is still rendering or being read: this one is skipped.
                    skipped += 1;
                    if tx.monotonic_ns() > deadline {
                        return Err(format!("frame {drawn}: no back buffer within the time limit"));
                    }
                    let _ = (tx.pal.futex_wait)(live.as_ptr(), seen_live, 250_000);
                    continue;
                };
                // The bridge is free here and the frame is half drawn: a compositor that read
                // this buffer now would show two colours.
                tx.delay_us(50);
                with_bridge(|st| {
                    let f = st.submit_3d(owner, &s6a_half(&back, colour, true)).map_err(errno("the bottom half"))?;
                    let taken = st.swap_commit(owner, swap, f).map_err(errno("the commit"))?;
                    ensure(taken, || format!("frame {drawn}: its commit was refused with no frame pending"))
                })?;
                drawn += 1;
            }
            Ok((drawn, skipped))
        })
    }
    .map_err(|err| format!("the render thread did not start: {err}"))?;

    // The compositor: the front buffer to the screen, again and again.
    let pixels = S6A_SWAP_COLOURS.map(|c| s6a_pixel(c, is_rgbx));
    let (mut composed, mut seen, mut half) = (0u32, [0u32; 4], 0u32);
    let mut first_bad = None;
    let mut look = |composed: &mut u32, seen: &mut [u32; 4], half: &mut u32| {
        *composed += 1;
        match s6a_solid(pal, x, y, w, h) {
            (c, None) if pixels.contains(&c) => seen[pixels.iter().position(|&p| p == c).unwrap_or(0)] += 1,
            bad => {
                *half += 1;
                first_bad.get_or_insert(bad);
            }
        }
    };
    let composing = (|| -> Result<(), String> {
        while !renderer.is_finished() {
            if present_swap(swap, x, y)? {
                look(&mut composed, &mut seen, &mut half);
                live.store(composed, Ordering::Release);
                (pal.futex_wake)(live.as_ptr(), 1);
            }
            ensure(tx.monotonic_ns() <= deadline, || format!("the renderer did not finish within the time limit ({composed} frames composed)"))?;
        }
        Ok(())
    })();
    stop.store(true, Ordering::Release);
    (pal.futex_wake)(live.as_ptr(), 1);
    let rendered = renderer.join().map_err(|p| format!("the render thread panicked: {}", crate::panic_text(&*p)));
    composing?;
    let (drawn, skipped) = rendered??;
    let live_fronts = composed;
    ensure(drawn >= S6A_FRAMES && drawn % 4 == 0 && live_fronts >= S6A_LIVE_FRONTS, || format!("the renderer drew {drawn} frames (of {S6A_FRAMES} at least) while {live_fronts} fronts were shown (of {S6A_LIVE_FRONTS})"))?;

    // Its last frame (the fourth colour) completes and is shown.
    let (ch, last_fence) = with_bridge(|st| {
        let ch = st.domains.get(&owner).ok_or("the renderer lost its channel")?.ch;
        Ok((ch, st.dev.domain_last_fence(ch).ok_or("the renderer lost its fence")?))
    })?;
    ScreenDevice::Published.wait(Some(ch), last_fence).map_err(e)?;
    ensure(present_swap(swap, x, y)?, || "no front buffer after the last frame".into())?;
    look(&mut composed, &mut seen, &mut half);
    let last = s6a_solid(pal, x, y, w, h);
    ensure(last == (pixels[3], None), || format!("the last frame on the screen is {last:x?}, not solid {:#010x}", pixels[3]))?;
    let flips = with_bridge(|st| Ok(st.swaps.get(&swap).map_or(0, |s| s.chain.flips())))?;
    ensure(flips == u64::from(drawn), || format!("{flips} of the {drawn} frames drawn reached the front"))?;

    // The control, with the next frame (the first colour again, into the buffer that holds the
    // second): the detector does see half a frame when one is shown, the chain's own present
    // still shows the whole front, and a commit over a pending frame is refused.
    let (ch, back, top) = with_bridge(|st| {
        let ch = st.ensure_domain(owner).map_err(errno("the drawing domain"))?;
        let back = st.swap_acquire(owner, swap).map_err(errno("acquiring the back buffer"))?.ok_or("no back buffer with no frame pending")?;
        let front = st.swaps.get(&swap).and_then(|s| s.chain.front().copied()).ok_or("no front buffer")?;
        ensure(front.ptr != back.ptr, || "the buffer to draw into is the one being shown".into())?;
        let f = st.submit_3d(owner, &s6a_half(&back, S6A_SWAP_COLOURS[0], false)).map_err(errno("the control's top half"))?;
        Ok((ch, back, f))
    })?;
    ScreenDevice::Published.wait(Some(ch), top).map_err(e)?;
    present_region(PresentSource::Image(back), x, y).map_err(errno("showing the control frame"))?;
    let torn = s6a_solid(pal, x, y, w, h);
    ensure(present_swap(swap, x, y)?, || "the front buffer went away".into())?;
    let whole = s6a_solid(pal, x, y, w, h);
    ensure(whole == (pixels[3], None), || format!("with a frame half drawn the chain showed {whole:x?}, not its front"))?;
    let bottom = with_bridge(|st| {
        let f = st.submit_3d(owner, &s6a_half(&back, S6A_SWAP_COLOURS[0], true)).map_err(errno("the control's bottom half"))?;
        ensure(st.swap_commit(owner, swap, f).map_err(errno("the commit"))?, || "the control frame's commit was refused".into())?;
        ensure(!st.swap_commit(owner, swap, f + 1).map_err(errno("the second commit"))?, || "a second commit was taken while a frame was pending".into())?;
        Ok(f)
    })?;
    ScreenDevice::Published.wait(Some(ch), bottom).map_err(e)?;
    ensure(present_swap(swap, x, y)?, || "the control frame was not shown".into())?;
    ensure(torn.0 == pixels[0] && torn.1.is_some_and(|(_, row, c)| row == y + h / 2 && c == pixels[1]), || format!("a half-drawn buffer on the screen is {torn:x?}, not the new colour over the old from row {}", y + h / 2))?;
    look(&mut composed, &mut seen, &mut half);
    let last = s6a_solid(pal, x, y, w, h);
    ensure(last == (pixels[0], None), || format!("the control frame on the screen is {last:x?}, not solid {:#010x}", pixels[0]))?;

    ensure(half == 0, || format!("{half} of {composed} composited frames were not one solid colour; the first: {first_bad:x?}"))?;
    ensure(seen.iter().filter(|&&n| n > 0).count() >= 2, || format!("the compositor saw only one colour in {composed} frames ({seen:?})"))?;
    with_bridge(|st| st.swap_destroy(owner, swap).map_err(errno("freeing the swap chain")))?;
    Ok((
        format!(
            "{w}x{h} swap chain at ({x}, {y}): {drawn} frames of clears in alternating colours, two submissions each, all of them reached the front ({skipped} acquires skipped, none waited); {composed} fronts composited, {live_fronts} of them while the renderer drew ({seen:?} by colour), each one solid colour; a half-drawn back buffer shows as two colours and is never the front; a commit over a pending frame is refused"
        ),
        half,
    ))
}

/// Checkpoint 4: everything the gate made goes back, and the device shuts down clean (RM
/// refuses a channel freed before its 3D object).
fn s6a_teardown() -> Result<String, String> {
    let (left, vram, channels, swaps) = with_bridge(|st| {
        let left = st.reclaim(S6A_DRAW_OWNER);
        Ok((left, st.dev.vram_live_allocs(), st.dev.domain_channel_count(), st.swaps.len()))
    })?;
    ensure(left == (0, 0) && vram == 0 && channels == 0 && swaps == 0, || format!("after the reclaim: {left:?} buffers and kernels held, {vram} VRAM blocks, {channels} domain channels, {swaps} swap chains"))?;
    let st = bridge().take().ok_or("the GPU bridge is not up")?;
    st.shutdown()?;
    Ok("the drawing domain's channel and its 3D object freed child first, 0 VRAM blocks live, device down".into())
}

/// The Slice 6A gate, against `makepad-kvm --mock-nv`.
pub fn s6a_main(pal: &'static KernelPalTable) -> bool {
    let tx: &'static PalNvTransport = match primary_nv().tx.get() {
        Some(tx) => tx,
        None => match PalNvTransport::open_mock(pal) {
            Ok(tx) => primary_nv().tx.get_or_init(|| tx),
            Err(err) => {
                println!("[FAIL] s6a_threed_object_alloc_bind_ok: {err}");
                return false;
            }
        },
    };
    let obj_ok = step(
        "s6a_threed_object_alloc_bind_ok",
        AssertUnwindSafe(|| {
            let dev = NvDevice::probe_and_boot_with(tx, None, s3f_cfg()).map_err(e)?;
            tx.watch_doorbell(&dev);
            *bridge() = Some(GpuBridgeState::new(pal, dev));
            with_bridge(|st| s6a_objects(tx, st))
        }),
    );
    let clear_ok = obj_ok && step("s6a_clear_scissored_color_and_depth_ok", AssertUnwindSafe(s6a_clear));
    let mut half_frames = None;
    let swap_ok = clear_ok
        && step(
            "s6a_swapchain_front_only_alternating_clears_ok",
            AssertUnwindSafe(|| {
                let (detail, half) = s6a_swap(pal, tx)?;
                half_frames = Some(half);
                Ok(detail)
            }),
        );
    let down_ok = swap_ok && step("s6a_teardown_zero_leak_ok", AssertUnwindSafe(s6a_teardown));
    if let Some(st) = bridge().take() {
        if let Err(why) = st.shutdown() {
            println!("[nv] shutdown after a failed step: {why}");
        }
    }
    let passed = obj_ok && clear_ok && swap_ok && down_ok && half_frames == Some(0);
    if passed {
        println!("MAKEPADOS_SLICE6A_PASS: threed_obj=ok clear=ok swap=ok half_frame=0");
    }
    passed
}

// --- Slice 6B: draw shaders from their containers, against the frames a CPU worked out ---

/// The scenes on the gate's disk: `/s6b/<name>.gfx` is a draw shader's `MKPGFX1` container and
/// `/s6b/<name>.scene` what to draw with it and the frame that must come out.
const S6B_DIR: &str = "/s6b";
const S6B_SCENES: [&str; 2] = ["quad", "tex"];
/// No scene of the gate is larger than this on a side; a file that says more is refused.
const S6B_MAX_SIDE: u32 = 1024;

/// A scene file (the driver's draw tests write it, see `Scene::file` there):
///
/// ```text
/// 0  "S6BSCENE"   8  u32 width, height, vertices, instances, first instance,
///                    blend (0 none, 1 premultiplied over)
/// 32 clear colour (4 f32)   48  u32 vertex bytes, instance bytes, uniforms, textures
/// 64 vertices, instance records, uniforms (name u64, words u32, the words),
///    textures (name u64, width u32, height u32, RGBA bytes), the frame (RGBA bytes)
/// ```
struct S6bScene {
    w: u32,
    h: u32,
    vertices: u32,
    instances: u32,
    first_instance: u32,
    blend: Option<Blend>,
    clear: [f32; 4],
    geom: Vec<u8>,
    inst: Vec<u8>,
    uniforms: Vec<(LiveId, Vec<u32>)>,
    /// Name, width, height and tight RGBA bytes.
    textures: Vec<(LiveId, u32, u32, Vec<u8>)>,
    /// The frame the draw must give, tight RGBA rows.
    frame: Vec<u8>,
}

/// The bytes of a scene file still to read.
struct S6bReader<'a>(&'a [u8]);

impl<'a> S6bReader<'a> {
    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], String> {
        if n > self.0.len() {
            return Err(format!("the scene file ends inside {what} ({n} bytes wanted, {} left)", self.0.len()));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u32(&mut self, what: &str) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4, what)?.try_into().unwrap()))
    }

    fn name(&mut self, what: &str) -> Result<LiveId, String> {
        Ok(LiveId(u64::from_le_bytes(self.take(8, what)?.try_into().unwrap())))
    }
}

fn s6b_parse(bytes: &[u8]) -> Result<S6bScene, String> {
    let mut r = S6bReader(bytes);
    ensure(r.take(8, "the magic")? == b"S6BSCENE", || "not a scene file".into())?;
    let mut head = [0u32; 6];
    for v in &mut head {
        *v = r.u32("the header")?;
    }
    let [w, h, vertices, instances, first_instance, blend] = head;
    let blend = match blend {
        0 => None,
        1 => Some(Blend::PREMUL_OVER),
        other => return Err(format!("blend mode {other}")),
    };
    ensure((1..=S6B_MAX_SIDE).contains(&w) && (1..=S6B_MAX_SIDE).contains(&h), || format!("a {w} x {h} frame"))?;
    let mut clear = [0f32; 4];
    for v in &mut clear {
        *v = f32::from_bits(r.u32("the clear colour")?);
    }
    let (geom_bytes, inst_bytes, uniform_n, texture_n) = (r.u32("the header")?, r.u32("the header")?, r.u32("the header")?, r.u32("the header")?);
    let geom = r.take(geom_bytes as usize, "the vertices")?.to_vec();
    let inst = r.take(inst_bytes as usize, "the instance records")?.to_vec();
    let mut uniforms = Vec::new();
    for _ in 0..uniform_n {
        let (name, words) = (r.name("a uniform")?, r.u32("a uniform")?);
        let data = r.take(4 * words as usize, "a uniform's words")?;
        uniforms.push((name, data.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()));
    }
    let mut textures = Vec::new();
    for _ in 0..texture_n {
        let (name, tw, th) = (r.name("a texture")?, r.u32("a texture")?, r.u32("a texture")?);
        ensure((1..=S6B_MAX_SIDE).contains(&tw) && (1..=S6B_MAX_SIDE).contains(&th), || format!("a {tw} x {th} texture"))?;
        textures.push((name, tw, th, r.take((4 * tw * th) as usize, "a texture's texels")?.to_vec()));
    }
    let frame = r.take((4 * w * h) as usize, "the frame")?.to_vec();
    ensure(r.0.is_empty(), || format!("{} bytes after the frame", r.0.len()))?;
    Ok(S6bScene { w, h, vertices, instances, first_instance, blend, clear, geom, inst, uniforms, textures, frame })
}

fn s6b_load(name: &str) -> Result<(NvDrawBinary, S6bScene), String> {
    let read = |ext: &str| {
        let path = format!("{S6B_DIR}/{name}.{ext}");
        std::fs::read(&path).map_err(|err| format!("{path}: {err}"))
    };
    let bin = NvDrawBinary::decode(&read("gfx")?).map_err(|err| format!("{name}.gfx: {err}"))?;
    let scene = s6b_parse(&read("scene")?).map_err(|err| format!("{name}.scene: {err}"))?;
    let (gs, is) = (bin.geometry_stride() as usize, bin.instance_stride() as usize);
    ensure(gs != 0 && scene.geom.len() == gs * scene.vertices as usize, || format!("{name}: {} vertex bytes for {} vertices of {gs}", scene.geom.len(), scene.vertices))?;
    let records = u64::from(scene.first_instance) + u64::from(scene.instances);
    ensure(scene.inst.len() as u64 >= is as u64 * records, || format!("{name}: {} instance bytes for {records} records of {is}", scene.inst.len()))?;
    Ok((bin, scene))
}

/// The pixels where two frames of tight RGBA rows differ, as (x, y).
fn s6b_differ(got: &[u8], want: &[u8], w: u32) -> Vec<(u32, u32)> {
    let texels = got.chunks_exact(4).zip(want.chunks_exact(4)).enumerate();
    texels.filter(|(_, (g, t))| g != t).map(|(at, _)| (at as u32 % w, at as u32 / w)).collect()
}

/// Draws `scene` with the programs of `bin` through `Push3d` onto a cleared RGBA8 target and
/// reads the target back as tight RGBA rows. With `poke`, that texel's red byte has its low
/// bit flipped in VRAM after the draw. Everything it allocated is freed again.
fn s6b_render(st: &mut GpuBridgeState, bin: &NvDrawBinary, scene: &S6bScene, poke: Option<(u32, u32)>) -> Result<Vec<u8>, String> {
    let mut held = Vec::new();
    let run = s6b_render_held(st, bin, scene, poke, &mut held);
    for p in held {
        st.dev.free_vram(p).map_err(e)?;
    }
    run
}

fn s6b_render_held(st: &mut GpuBridgeState, bin: &NvDrawBinary, s: &S6bScene, poke: Option<(u32, u32)>, held: &mut Vec<GpuPtr>) -> Result<Vec<u8>, String> {
    let t = st.dev.config().rpc_timeout_ms;
    let dev = &mut st.dev;
    dev.ensure_3d().map_err(e)?;
    let mut image = |w, h| -> Result<Surface3d, String> {
        let format = SurfaceFormat::Rgba8;
        let ptr = dev.alloc_surface_vram(Surface3d::blocklinear_bytes(w, h, format), 4096).map_err(e)?;
        held.push(ptr);
        Surface3d::color_blocklinear(ptr, w, h, format).map_err(e)
    };
    let color = image(s.w, s.h)?;
    let textures = s.textures.iter().map(|(_, w, h, _)| image(*w, *h)).collect::<Result<Vec<_>, _>>()?;
    let mut put = |dev: &mut NvDevice<'static, PalNvTransport>, bytes: &[u8]| -> Result<GpuPtr, String> {
        let p = dev.alloc_vram(bytes.len() as u64, 4096).map_err(e)?;
        held.push(p);
        dev.dma_h2d(p, bytes).map_err(e)?;
        Ok(p)
    };
    let (vs, fs) = (put(dev, &bin.vertex.image())?, put(dev, &bin.fragment.image())?);
    let mut streams = vec![VertexStream { ptr: put(dev, &s.geom)?, len: s.geom.len() as u64, stride: bin.geometry_stride(), per_instance: false }];
    if bin.instance_words != 0 {
        streams.push(VertexStream { ptr: put(dev, &s.inst)?, len: s.inst.len() as u64, stride: bin.instance_stride(), per_instance: true });
    }
    // One header per texture, one sampler per handle.
    let (mut tic_pool, mut tsc_pool, mut handles) = (Vec::new(), Vec::new(), Vec::new());
    for (k, ((name, tw, _, rgba), texture)) in s.textures.iter().zip(&textures).enumerate() {
        let staging = put(dev, rgba)?;
        let mut copy = PushBuf::new();
        ce::ce_copy_pitch_to_bl(&mut copy, ce::BlockLinearCopy::image(texture, staging.0, 4 * tw).map_err(e)?);
        let f = dev.try_kernel_copy(copy).map_err(e)?.ok_or("no space for the texture upload")?;
        dev.wait_fence(f, t).map_err(e)?;
        tic_pool.extend_from_slice(&tic::entry_bytes(&Tic::from_surface(texture).encode().map_err(e)?));
        bin.bind_texture(*name, k as u32, &mut tsc_pool, &mut handles).map_err(e)?;
    }
    let uniforms: Vec<(LiveId, &[u32])> = s.uniforms.iter().map(|(n, w)| (*n, w.as_slice())).collect();
    let bank = bin.pack_cbuf0(&uniforms, &handles).map_err(e)?;
    let bank_at = if bank.is_empty() { None } else { Some(put(dev, &bank)?) };
    let pools = if tic_pool.is_empty() { None } else { Some((put(dev, &tic_pool)?, put(dev, &tsc_pool)?)) };

    let mut pb = PushBuf::new();
    let mut p = Push3d::new(&mut pb);
    p.set_targets(&[&color], None);
    p.set_raster(&RasterState { blend: s.blend, ..s6a_raster(&color, None) });
    p.clear(Some((0, s.clear)), None);
    p.set_streams(&streams, &bin.vertex_attrs());
    if let Some(at) = bank_at {
        p.set_cbuf0(Stage::Vertex, at, bank.len() as u32);
        p.set_cbuf0(Stage::Fragment, at, bank.len() as u32);
    } else {
        p.unbind_cbuf0(Stage::Vertex);
        p.unbind_cbuf0(Stage::Fragment);
    }
    if let Some((tic_at, tsc_at)) = pools {
        p.set_pools(tic_at, s.textures.len() as u32, tsc_at, handles.len() as u32);
    }
    p.set_programs(&StageCode { addr: vs, reg_count: u32::from(bin.vertex.reg_count) }, &StageCode { addr: fs, reg_count: u32::from(bin.fragment.reg_count) });
    p.draw(0, s.vertices, s.first_instance, s.instances);
    let f = dev.submit_3d(&pb).map_err(e)?;
    dev.wait_fence(f, t).map_err(e)?;

    if let Some((x, y)) = poke {
        ensure(x < s.w && y < s.h, || format!("no texel ({x}, {y}) in a {} x {} frame", s.w, s.h))?;
        let at = GpuPtr(color.ptr.0 + color.texel_offset(x, y));
        let mut texel = [0u8; 4];
        dev.dma_d2h(&mut texel, at).map_err(e)?;
        texel[0] ^= 1;
        dev.dma_h2d(at, &texel).map_err(e)?;
    }
    let mut px = vec![0u8; color.byte_len() as usize];
    dev.dma_d2h(&mut px, color.ptr).map_err(e)?;
    let mut pixels = Vec::new();
    read_software_pixels(color, &px, &mut pixels).map_err(e)?;
    Ok(pixels)
}

/// One scene drawn and compared with its frame, byte for byte.
fn s6b_scene(st: &mut GpuBridgeState, name: &str) -> Result<String, String> {
    let (bin, scene) = s6b_load(name)?;
    let got = s6b_render(st, &bin, &scene, None)?;
    let differ = s6b_differ(&got, &scene.frame, scene.w);
    if let Some(&(x, y)) = differ.first() {
        let at = 4 * (y * scene.w + x) as usize;
        return Err(format!("{} pixels differ from the CPU's frame, the first at ({x}, {y}): {:?}, not {:?}", differ.len(), &got[at..at + 4], &scene.frame[at..at + 4]));
    }
    let colours = got.chunks_exact(4).collect::<BTreeSet<_>>().len();
    Ok(format!(
        "{name}.gfx (vertex {} and fragment {} instructions, {} bank-0 bytes, {} textures): {} vertices x {} instances from record {} onto {}x{} RGBA8, all {} texels the CPU's bytes, {colours} colours",
        bin.vertex.code_bytes.len() / 16,
        bin.fragment.code_bytes.len() / 16,
        bin.cbuf0_bytes,
        scene.textures.len(),
        scene.vertices,
        scene.instances,
        scene.first_instance,
        scene.w,
        scene.h,
        scene.w * scene.h
    ))
}

/// The containers refuse what is not theirs: a flipped bit anywhere fails the checksum, and a
/// cut file is no container.
fn s6b_containers() -> Result<String, String> {
    let mut sizes = Vec::new();
    for name in S6B_SCENES {
        let path = format!("{S6B_DIR}/{name}.gfx");
        let bytes = std::fs::read(&path).map_err(|err| format!("{path}: {err}"))?;
        let bin = NvDrawBinary::decode(&bytes).map_err(|err| format!("{name}.gfx: {err}"))?;
        ensure(bin.encode().map_err(e)? == bytes, || format!("{name}.gfx does not encode back to its own bytes"))?;
        // One bit of the version, of a program header and of the last instruction.
        for at in [9, 64 + 3, bytes.len() - 9] {
            let mut bad = bytes.clone();
            bad[at] ^= 0x10;
            ensure(NvDrawBinary::decode(&bad).is_err(), || format!("{name}.gfx with byte {at} changed was taken"))?;
        }
        ensure(NvDrawBinary::decode(&bytes[..bytes.len() - 16]).is_err(), || format!("{name}.gfx without its last instruction was taken"))?;
        sizes.push(format!("{name}.gfx {} bytes", bytes.len()));
    }
    Ok(format!("{}: decoded and encoded back byte for byte; three one-bit changes and a cut file each refused", sizes.join(", ")))
}

/// The comparator's control: the quad scene drawn again with one bit of one texel changed in
/// VRAM is exactly one differing pixel, the one that was changed.
fn s6b_negative(st: &mut GpuBridgeState) -> Result<String, String> {
    let (bin, scene) = s6b_load(S6B_SCENES[0])?;
    let at = (scene.w / 2 + 1, scene.h / 3);
    let got = s6b_render(st, &bin, &scene, Some(at))?;
    let differ = s6b_differ(&got, &scene.frame, scene.w);
    ensure(differ == [at], || format!("one bit of texel {at:?} changed, and the comparison found {} differing pixels (first {:?})", differ.len(), differ.first()))?;
    Ok(format!("one bit of texel ({}, {}) changed after the draw: the comparison names that pixel and no other", at.0, at.1))
}

fn s6b_teardown() -> Result<String, String> {
    let vram = with_bridge(|st| Ok(st.dev.vram_live_allocs()))?;
    ensure(vram == 0, || format!("{vram} VRAM blocks still live after the draws"))?;
    let st = bridge().take().ok_or("the GPU bridge is not up")?;
    st.shutdown()?;
    Ok("programs, streams, textures, pools, bank and targets freed, 0 VRAM blocks live, device down".into())
}

/// The Slice 6B gate, against `makepad-kvm --mock-nv`.
pub fn s6b_main(pal: &'static KernelPalTable) -> bool {
    let tx: &'static PalNvTransport = match primary_nv().tx.get() {
        Some(tx) => tx,
        None => match PalNvTransport::open_mock(pal) {
            Ok(tx) => primary_nv().tx.get_or_init(|| tx),
            Err(err) => {
                println!("[FAIL] s6b_containers_decode_fail_closed_ok: {err}");
                return false;
            }
        },
    };
    let bin_ok = step("s6b_containers_decode_fail_closed_ok", s6b_containers);
    let quad_ok = bin_ok
        && step(
            "s6b_quad_shader_matches_cpu_reference_ok",
            AssertUnwindSafe(|| {
                let dev = NvDevice::probe_and_boot_with(tx, None, s3f_cfg()).map_err(e)?;
                tx.watch_doorbell(&dev);
                *bridge() = Some(GpuBridgeState::new(pal, dev));
                with_bridge(|st| s6b_scene(st, S6B_SCENES[0]))
            }),
        );
    let tex_ok = quad_ok && step("s6b_textured_shader_matches_cpu_reference_ok", AssertUnwindSafe(|| with_bridge(|st| s6b_scene(st, S6B_SCENES[1]))));
    let neg_ok = tex_ok && step("s6b_one_pixel_perturbation_caught_ok", AssertUnwindSafe(|| with_bridge(s6b_negative)));
    let down_ok = neg_ok && step("s6b_teardown_zero_leak_ok", AssertUnwindSafe(s6b_teardown));
    if let Some(st) = bridge().take() {
        if let Err(why) = st.shutdown() {
            println!("[nv] shutdown after a failed step: {why}");
        }
    }
    let passed = bin_ok && quad_ok && tex_ok && neg_ok && down_ok;
    if passed {
        println!("MAKEPADOS_SLICE6B_PASS: container=ok quad=bit_exact tex=bit_exact perturbation=caught");
    }
    passed
}

// --- Slice 6C: the gate's own use of the bridge, beside the HAL's channel backend ---

/// A domain of the gate's own, for the draw into a target it does not map.
pub(super) const S6C_STRAY_OWNER: u64 = 0x6C00_0000_FFFF_0001;
pub(super) const S6C_STRAY_TARGET: (u32, u32) = (64, 16);
pub(super) const S6C_FAULT_TIMEOUT_NS: u64 = 10_000_000_000;

/// Reserve the next kernel fence as a reader, then issue it only after
/// checking the synchronous Free reply and the still-live backing store.
pub(crate) fn s6c_deferred_free(owner: u64, handle: u32) -> Result<(), String> {
    let issued = with_bridge(|st| {
        let next = st.dev.last_fence() + 1;
        st.hal_alloc_mut(handle).map_err(e)?.kernel_fence = next;
        let mut free = HalTask::new(HalOp::Free { owner, handle: handle.into() });
        let waits = st.fence_waits();
        ensure(matches!(st.hal_step(&mut free), Ok(Step::Done(HalOut::Unit))) && waits == st.fence_waits()
            && st.hal_owned(owner, handle).is_err() && st.hal_allocs.get(&handle).is_some_and(|a| a.mapped),
            || "Free waited, kept a live handle or recycled a pending allocation".into())?;
        let f = st.dev.try_kernel_copy(PushBuf::new()).map_err(e)?.ok_or("no room for the retirement fence")?;
        ensure(f >= next, || "kernel fence failed to advance".into())?;
        Ok(f)
    })?;
    ScreenDevice::Published.wait(None, issued).map_err(e)?;
    with_bridge(|st| {
        st.advance_fences();
        ensure(!st.hal_allocs.contains_key(&handle), || "Free retained a completed allocation".into())
    })
}

pub(crate) fn s6c_expired_header(owner: u64, handle: u32) -> Result<(), String> {
    let ch = with_bridge(|st| st.hal_channel(owner).map_err(e))?;
    let issue = |kind| {
        let mut write = HalTask::new(HalOp::Write { owner, handle: handle.into(), at: 0, bytes: vec![0; 32], kind });
        let mut guard = bridge();
        let st = guard.as_mut().ok_or("no bridge")?;
        ensure(matches!(st.hal_step(&mut write), Ok(Step::Wait(Wait { chan: WaitChan::Domain(id), .. })) if id == owner)
            && write.progress.copy_fence != 0 && st.dev.domain_last_fence(ch) == Some(write.progress.copy_fence),
            || "header write missing from consumer FIFO".into())?;
        Ok::<_, String>(write)
    };
    let mut fresh = issue(WriteKind::FreshTic)?;
    ScreenDevice::Published.wait(Some(ch), fresh.progress.copy_fence).map_err(e)?;
    with_bridge(|st| ensure(matches!(st.hal_step(&mut fresh), Ok(Step::Done(HalOut::Unit))),
        || "new texture header was not published after its copy".into()))?;
    let mut write = issue(WriteKind::Ordered)?;
    let issued = write.progress.copy_fence;
    // Finish the physical transfer so this synthetic timeout does not leave
    // real DMA in the teardown gate's leak baseline.
    ScreenDevice::Published.wait(Some(ch), issued).map_err(e)?;
    write.progress.waiting = Some(Wait { chan: WaitChan::Domain(owner), fence: u64::MAX, deadline_ms: 0 });
    let mut guard = bridge();
    let st = guard.as_mut().ok_or("no bridge")?;
    ensure(st.hal_step(&mut write).is_err() && st.hal_budget(owner).is_none(),
        || "expired header write reopened its consumer to GPU submissions".into())
}

/// Keep Free pending on a controlled fence while another session renders. The
/// gate publishes the next raw fence in software first, then issues its benign
/// one-word copy only after the HAL frame has been checked.
pub(crate) fn s6c_raw_progress(draw: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    let owner = 0x6E02_0000_0000_0003;
    let (ready, pending) = std::sync::mpsc::channel();
    let raw = std::thread::spawn(move || -> Result<(), String> {
        let old = domain::enter(owner);
        let work = (|| {
            let (mut h, mut va) = (0, 0);
            let mut got = [255; 4];
            let bytes = [1, 3, 5, 7];
            ensure(mkp_gpu_alloc(8, 4096, &mut h, &mut va) == 0, || "raw allocation failed".into())?;
            ensure(mkp_gpu_download(h, 4, got.as_mut_ptr(), 4) == 0 && got == [0; 4], || "raw allocation was not zeroed".into())?;
            ensure(mkp_gpu_upload(h, 4, bytes.as_ptr(), 4) == 0, || "raw upload failed".into())?;
            ensure(mkp_gpu_download(h, 4, got.as_mut_ptr(), 4) == 0 && got == bytes, || "raw readback differs".into())?;
            let calls = {
                let mut guard = bridge();
                let st = guard.as_mut().ok_or("no raw bridge")?;
                let ctx = st.domains.get_mut(&owner).ok_or("no raw channel")?;
                ctx.last_fence = st.dev.domain_last_fence(ctx.ch).ok_or("no raw fence")? + 1;
                st.raw_calls[&owner].clone()
            };
            ready.send((va, calls)).map_err(|_| "raw gate ended")?;
            ensure(mkp_gpu_free(h) == 0 && mkp_gpu_domain_bytes() == 0, || "raw free failed or retained its charge".into())
        })();
        domain::enter(old);
        work
    });
    let checked = (|| {
        let (va, calls) = pending.recv().map_err(|_| "raw domain failed before Free")?;
        let drawn = draw();
        ensure(matches!(calls.try_lock(), Err(TryLockError::WouldBlock)), || "raw Free was not pending through the HAL frame".into())?;
        let mut guard = bridge();
        let st = guard.as_mut().ok_or("no raw bridge")?;
        let ctx = &st.domains[&owner];
        let f = st.dev.upload_rect_on(ctx.ch, va + 4, 4, va, 4, 4, 1).map_err(e)?;
        ensure(f == Some(ctx.last_fence), || "raw copy did not release the reserved fence".into())?;
        drawn
    })();
    let ended = raw.join().map_err(|_| "raw gate thread panicked")?;
    reclaim_domain_gpu(owner);
    ended.and(checked)
}
}

#[cfg(feature = "cpu-gop")]
mod cpu_gop;

#[cfg(feature = "cpu-gop")]
pub(crate) use cpu_gop::{boot_cpu_gop, cpu_gop_active, cpu_gop_visible};

mod native_screen;
mod output_change;

fn open_native_gb202_screen(
    dev: &mut NvDevice<'static, PalNvTransport>,
    tx: &'static PalNvTransport,
    mode: FirmwareMode,
) -> Result<ScreenPresenter, NvError> {
    let (ch, initial) = dev.issue_domain_channel()?;
    if initial != 0 {
        dev.wait_domain_fence(ch, initial, 2_000)?;
    }
    if let Some(bind) = dev.issue_domain_3d(ch)? {
        dev.wait_domain_fence(ch, bind, 2_000)?;
    }
    dev.finish_domain_3d(ch)?;

    let mut chain = dev.alloc_scanout_chain(ch, mode)?;
    let a = chain.buffers()[0];
    #[cfg(feature = "selftest")]
    let scratch = {
        let bytes = a.byte_len().next_multiple_of(4096);
        let ptr = dev.alloc_surface_vram(bytes, 4096)?;
        dev.map_domain_vram(ch, ptr, bytes, true)?;
        Surface3d { ptr, ..a }
    };

    // Hardware 0xce97 clear of initial front surface (zero BAR1 pixel writes).
    let mut pb = PushBuf::new();
    {
        let mut p3d = Push3d::new(&mut pb);
        p3d.set_targets(&[&a], None);
        p3d.clear(Some((0, [0.06, 0.07, 0.09, 1.0])), None);
    }
    let clear_fence = dev.submit_3d_on(ch, &pb)?;
    dev.wait_domain_fence(ch, clear_fence, 2_000)?;

    // The firmware's mode is kept unless the operator asks for more at boot.
    let asked = |name: &str| std::env::var(name).is_ok_and(|value| value == "1");
    dev.set_display_policy(DisplayPolicy { auto_fastest: asked("MAKEPAD_NV_AUTO_FASTEST"), frl_diagnostic: asked("MAKEPAD_NV_FRL_DIAG") });
    dev.ensure_scanout(mode)?;
    let _ = chain.acquire_back(0);
    chain.commit(clear_fence)?;
    chain.poll(clear_fence);

    let (mut state, mut done, flip) = dev.poll_scanout(Some(&a))?;
    let seq = flip.ok_or(NvError::InvalidArg("GB202 initial flip was not issued"))?;
    chain.mark_read(seq + 1);
    let deadline = tx.monotonic_ns().saturating_add(3_000_000_000);
    while state != ScanoutState::Live || done < seq {
        if tx.monotonic_ns() >= deadline {
            return Err(NvError::GspTimeout("GB202 initial display flip latch"));
        }
        tx.delay_us(100);
        let (s, d, _) = dev.poll_scanout(None)?;
        state = s;
        done = d;
    }
    console(&format!("GB202 native display latched {}x{} {:?} (seq={seq}, done={done})", mode.w, mode.h, mode.format));
    Ok(ScreenPresenter {
        window: None,
        handback: None,
        chain,
        channel: ch,
        #[cfg(feature = "selftest")]
        scratch,
        state,
        firmware_only: false,
        acquired: None,
        reader_done: done,
        front_sent: seq,
        pending: None,
        copy_fence: 0,
        staging: None,
        gop_queued: false,
        gop_ready: false,
        #[cfg(feature = "selftest")]
        gop_writer: Arc::new(Mutex::new(())),
        last_frame: a,
        copied_bytes: 0,
    })
}

fn hardware_config() -> NvConfig {
    NvConfig { log_sink: Some(console), ..NvConfig::bare_metal() }
}

/// The device with its first picture on the monitor, or down again.
fn boot_native_gb202(tx: &'static PalNvTransport, fw: &HardwareFirmwareBundle, mode: FirmwareMode)
    -> Result<(NvDevice<'static, PalNvTransport>, ScreenPresenter), String>
{
    let mut dev = NvDevice::probe_and_boot_gb202(tx, fw.images(), hardware_config()).map_err(e)?;
    match open_native_gb202_screen(&mut dev, tx, mode) {
        Ok(screen) => Ok((dev, screen)),
        Err(err) => {
            let _ = dev.shutdown();
            Err(e(err))
        }
    }
}

/// Takes the GB202 down and boots it again in the firmware's mode: a fault of the queue all its
/// sessions share clears no other way. Takes seconds, for a thread that may wait. The bridge is
/// empty meanwhile, and stays so after an error until a later call succeeds. Everything the
/// sessions held on the device is gone.
pub(crate) fn restart_display() -> Result<(), String> {
    let _lifecycle = SCREEN_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    let tx = transport().ok_or("the GPU transport is not open")?;
    let mode = native_screen::boot_mode(&tx.pal.fb, tx.pal.fb_va, &tx.desc.bars[1])?;
    let fw = hardware_firmware_bundle()?;
    let old = bridge().take();
    if let Some(st) = old {
        // The unload reports the fault it recovers from. Whether it left the GPU bootable is
        // the next boot's to find: it refuses a GPU that is not.
        if let Err(err) = st.dev.shutdown() {
            console(&format!("GPU shutdown before its restart: {err}"));
        }
    }
    let (dev, screen) = boot_native_gb202(tx, &fw, mode)?;
    let mut st = GpuBridgeState::new(tx.pal, dev);
    st.screen = Some(screen);
    *bridge() = Some(st);
    Ok(())
}

/// A physical boot must pass the same firmware preflight as the PCI test
/// before mapping a BAR. Never substitute the monitor's synthetic firmware.
pub(crate) fn boot_display(pal: &'static KernelPalTable) -> Result<(), String> {
    if pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM != 0 {
        return s6c_boot(pal).map(|_| ());
    }
    // The operator must explicitly select the diagnostic in the store.
    // Never report its successful unload as an active display.
    if let Some(trial) = Gb202Trial::selected() {
        gb202_diagnostic(pal, trial);
    }
    if bridge().is_some() { return Err("NVIDIA device already initialized".into()) }
    let gb202_bundle = if std::path::Path::new(HW_GB202_RM_FIRMWARE).is_file() {
        Some(hardware_firmware_bundle()?)
    } else {
        None
    };
    let abi = match &gb202_bundle {
        Some(fw) => fw.abi,
        None => hardware_firmware()?.1,
    };
    native_screen::require_display_profile(abi, makepad_os_nv::regs::SUPPORTED_SILICON_PROFILES)?;
    // A non-GOP GPU has no display to boot. Do not retain its transport
    // in the permanent primary slot just to discover that fact.
    #[cfg(feature = "gpu-pci")]
    if let Some(adapter) = crate::GPU_REGISTRY.get().and_then(|r| r.primary_nvidia()) {
        native_screen::boot_mode(&pal.fb, pal.fb_va, &adapter.desc.bars[1])?;
    }
    let tx = match primary_nv().tx.get() {
        Some(tx) => tx,
        None => {
            let tx = PalNvTransport::open(pal).map_err(e)?;
            primary_nv().tx.get_or_init(|| tx)
        }
    };
    let mode = native_screen::boot_mode(&pal.fb, pal.fb_va, &tx.desc.bars[1])?;
    let (dev, screen) = if let Some(fw) = gb202_bundle {
        let (dev, screen) = boot_native_gb202(tx, &fw, mode)?;
        (dev, Some(screen))
    } else {
        let (firmware, _) = hardware_firmware()?;
        let dev = NvDevice::probe_and_boot_with(tx, Some(&firmware), hardware_config()).map_err(e)?;
        (dev, None)
    };
    // Keep ownership of the booted device and its DMA even on refusal. Board
    // registration requires a latched native front. The selftest opener also
    // accepts firmware presentation and cannot supply this proof on silicon.
    let mut guard = bridge();
    let st = guard.insert(GpuBridgeState::new(pal, dev));
    st.screen = screen;
    let front = st.screen.as_ref().and_then(|s| {
        if s.firmware_only || s.gop_ready || s.gop_queued || s.copy_fence != 0 { return None }
        let surface = *s.chain.front()?;
        Some(native_screen::Front {
            surface,
            state: s.state,
            submitted: s.front_sent,
            completed: s.reader_done,
        })
    });
    native_screen::require_latched(mode, front).map_err(String::from)
}

/// Boots the device against `makepad-kvm --mock-nv` and puts the bridge up. Returns what is
/// live on it before any session (`GpuBridgeState::hal_live`).
pub(crate) fn s6c_boot(pal: &'static KernelPalTable) -> Result<[usize; 5], String> {
    if pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0 {
        return Err("the NV channel test firmware requires a virtual GPU".into());
    }
    primary_nv().boot(pal)?;
    s6c_live()
}

pub(crate) fn s6c_live() -> Result<[usize; 5], String> {
    with_bridge(|st| Ok(st.hal_live()))
}

#[cfg(feature = "selftest")]
pub use selftest_s6cd::s6d_main;
#[cfg(feature = "selftest")]
pub(crate) use selftest_s6cd::{display_gate, s6c_poke_front, s6c_shutdown, s6c_unmapped_target};

#[cfg(feature = "selftest")]
mod selftest_s6cd {
use super::selftest_s3f_s6b::{
    rgb_f32, s6a_half, s6a_raster, S6C_FAULT_TIMEOUT_NS, S6C_STRAY_OWNER, S6C_STRAY_TARGET,
};
use super::*;

/// The device down, whatever is still on it reclaimed first.
pub(crate) fn s6c_shutdown() -> Result<(), String> {
    let _lifecycle = SCREEN_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
    let state = bridge().take();
    match state {
        Some(st) => st.shutdown(),
        None => Ok(()),
    }
}

/// The comparator's control: one bit of texel `(x, y)` of the newest completed frame of
/// `owner`'s swap chain changed in VRAM (its green byte, the same byte in either byte order).
pub(crate) fn s6c_poke_front(owner: u64, x: u32, y: u32) -> Result<(), String> {
    with_bridge(|st| {
        let front = st.swaps.values().find(|s| s.owner == owner).and_then(|s| s.chain.front().copied()).ok_or("the session has no completed frame to change")?;
        ensure(x < front.w && y < front.h, || format!("no texel ({x}, {y}) in a {} x {} frame", front.w, front.h))?;
        let at = GpuPtr(front.ptr.0 + front.texel_offset(x, y));
        let offset = st.dev.bar1_offset(at).ok_or("the control texel is outside BAR1")?;
        let tx = transport().ok_or("no GPU transport")?;
        let mut texel = [0u8; 4];
        tx.bar1_read(offset, &mut texel).map_err(e)?;
        texel[1] ^= 1;
        tx.bar1_write(offset, &texel).map_err(e)
    })
}

/// A domain draws into VRAM that is not mapped in its address space: its channel stops on the
/// GPU MMU fault at that address, and nothing else does. The domain is reclaimed afterwards
/// and the target, which it never wrote, is freed.
pub(crate) fn s6c_unmapped_target() -> Result<String, String> {
    let tx = primary_nv().tx.get().ok_or("the transport is not open")?;
    let (w, h) = S6C_STRAY_TARGET;
    let bytes = Surface3d::blocklinear_bytes(w, h, SurfaceFormat::Rgba8);
    let (chid, target) = with_bridge(|st| {
        let ch = st.ensure_domain(S6C_STRAY_OWNER).map_err(errno("the stray domain's channel"))?;
        st.dev.ensure_domain_3d(ch).map_err(e)?;
        let chid = st.dev.domain_chid(ch).ok_or("the stray domain's channel has no id")?;
        let ptr = st.dev.alloc_surface_vram(bytes, 4096).map_err(e)?;
        let drawn = (|| {
            let target = Surface3d::color_blocklinear(ptr, w, h, SurfaceFormat::Rgba8).map_err(e)?;
            let mut pb = PushBuf::new();
            let mut p = Push3d::new(&mut pb);
            p.set_targets(&[&target], None);
            p.set_raster(&s6a_raster(&target, None));
            p.clear(Some((0, [1.0, 0.0, 0.0, 1.0])), None);
            let sent = st.hal_submit(S6C_STRAY_OWNER, &pb, false).map_err(errno("the draw into the unmapped target"))?;
            ensure(sent.is_some(), || "the stray domain's first submission found no room".to_string())
        })();
        if let Err(why) = drawn {
            st.reclaim(S6C_STRAY_OWNER);
            let _ = st.dev.free_vram(ptr);
            return Err(why);
        }
        Ok((chid, ptr))
    })?;
    // The fault is the GPU's to report; nothing holds the bridge while it does.
    let started = tx.monotonic_ns();
    let fault = loop {
        match with_bridge(|st| Ok(st.domain_fault(S6C_STRAY_OWNER)))? {
            Some(va) => break Ok(va),
            None if tx.monotonic_ns() - started > S6C_FAULT_TIMEOUT_NS => break Err("the draw into an unmapped target did not stop its channel".to_string()),
            None => tx.delay_us(1000),
        }
    };
    let (seen, quarantined) = with_bridge(|st| {
        let mut seen = vec![0u8; 16];
        let read = st.dev.dma_d2h(&mut seen, target).map_err(e);
        st.reclaim(S6C_STRAY_OWNER);
        let freed = st.dev.free_vram(target).map_err(e);
        read.and(freed)?;
        Ok((seen, st.quarantined_vram.len()))
    })?;
    let fault = fault?;
    ensure((target.0..target.0 + bytes).contains(&fault), || format!("the channel stopped at {fault:#x}, outside the target at {:#x}", target.0))?;
    ensure(quarantined == 0, || format!("{quarantined} VRAM blocks in quarantine after the stray domain's reclaim"))?;
    Ok(format!("chid {chid} stopped at {fault:#x} inside its unmapped {w}x{h} target, whose first texels still read {:02x?}; its channel is gone", &seen[..4]))
}

// Direct-display gate. Only setup, teardown and diagnostic reads use the blocking bridge
// accessor. A frame retries a busy bridge, GPU ring or display on a later iteration.
pub(crate) mod display_gate {
    use super::*;
    use makepad_os_nv::disp::{disp_header, picture_hash};
    use makepad_os_nv::regs::*;
    use std::time::{Duration, Instant};

    fn reg(offset: u32) -> u32 {
        primary_nv().tx.get().unwrap().bar0_read32(MOCK_DISP_DIAG_OFFSET + offset)
    }

    fn until<R>(name: &str, mut attempt: impl FnMut() -> Result<Option<R>, String>) -> Result<R, String> {
        let start = Instant::now();
        loop {
            if let Some(result) = attempt()? { return Ok(result) }
            ensure(start.elapsed() < Duration::from_secs(10), || format!("timed out waiting for {name}"))?;
            primary_nv().tx.get().unwrap().delay_us(200);
        }
    }

    fn colour(n: u8) -> (u8, u8, u8) {
        (n, n.wrapping_mul(3), n ^ 0xA5)
    }

    fn reference(pal: &KernelPalTable, frame: u8) -> Vec<u8> {
        let (r, g, b) = colour(frame);
        [b, g, r, 255].repeat(pal.fb.width as usize * pal.fb.height as usize)
    }

    fn draw(frame: u8) -> Result<(), String> {
        let (back, top) = until("an idle screen back buffer", || try_screen_frame(|s, dev| {
            let Some(back) = s.acquired.or_else(|| s.acquire()) else { return Ok(None) };
            Ok(s.try_draw(dev, &s6a_half(&back, colour(frame), false))?.map(|f| (back, f)))
        }).map_err(e))?;
        if frame == 1 {
            until("first half render", || try_screen_frame(|s, dev| Ok((dev.domain_completed_fence(s.channel)? >= top).then_some(()))).map_err(e))?;
            let before = reg(MOCK_DISP_DIAG_VBLANKS);
            until("vblank during half a render", || Ok((reg(MOCK_DISP_DIAG_VBLANKS) != before).then_some(())))?;
        }
        until("the rest of the render", || try_screen_frame(|s, dev| {
            let Some(f) = s.try_draw(dev, &s6a_half(&back, colour(frame), true))? else { return Ok(None) };
            s.commit(back, f)?;
            Ok(Some(()))
        }).map_err(e))?;
        until("the completed frame to reach the screen", || try_screen_frame(|s, _| {
            let displayed = s.state != ScanoutState::Live || s.reader_done >= s.front_sent;
            Ok((s.pending.is_none() && s.copy_fence == 0 && displayed).then_some(()))
        }).map_err(e))
    }

    fn linear(pal: &KernelPalTable) -> Vec<u8> {
        let mut out = Vec::with_capacity((pal.fb.width * pal.fb.height * 4) as usize);
        for y in 0..pal.fb.height {
            for x in 0..pal.fb.width {
                out.extend_from_slice(&(fb_pixel(pal, x, y) | 0xFF00_0000).to_le_bytes());
            }
        }
        out
    }

    fn scan(index: u32) -> (bool, u64) {
        primary_nv().tx.get().unwrap().bar0_write32(MOCK_DISP_DIAG_OFFSET + MOCK_DISP_DIAG_SCAN_INDEX, index);
        let hash = u64::from(reg(MOCK_DISP_DIAG_SCAN_HASH_HI)) << 32 | u64::from(reg(MOCK_DISP_DIAG_SCAN_HASH_LO));
        (reg(MOCK_DISP_DIAG_SCAN_FROM_VRAM) != 0, hash)
    }

    pub(crate) fn scan_count() -> u32 {
        reg(MOCK_DISP_DIAG_SCAN_COUNT)
    }

    pub(crate) fn scan_at(index: u32) -> (bool, u64) {
        scan(index)
    }

    fn latest(expected: (bool, u64)) -> Result<(), String> {
        until("the host's scanned frame hash", || {
            let count = reg(MOCK_DISP_DIAG_SCAN_COUNT);
            Ok((count > 0 && scan(count - 1) == expected).then_some(()))
        })
    }

    pub(crate) fn check_window_scan(mut pixels: makepad_hal::Pixels) -> Result<u64, String> {
        for p in pixels.rgba.chunks_exact_mut(4) {
            p.swap(0, 2);
            p[3] = 255;
        }
        let hash = picture_hash(&pixels.rgba);
        latest((true, hash))?;
        Ok(hash)
    }

    pub(crate) fn check_compositor_handback(pal: &KernelPalTable) -> Result<(), String> {
        until("the selected guest to hand back the display", || try_screen_frame(|s, _|
            Ok((s.window.is_none() && s.handback.is_none() && s.state == ScanoutState::Live).then_some(()))
        ).map_err(e))?;
        draw(43)?;
        latest((true, picture_hash(&reference(pal, 43))))
    }

    pub(crate) fn stop_window_channel() -> Result<(), String> {
        with_bridge(|st| st.dev.scanout_push_raw(&[disp_header(1, 0x0F00), 0]).map_err(e))
    }

    pub(crate) fn check_window_stalled() -> Result<(), String> {
        until("degraded display holding both guest swap targets", || try_screen_frame(|s, dev| {
            let both = s.window.as_ref().is_some_and(|w| w.frames.len() == 2 &&
                w.frames.iter().all(|f| f.sequence.is_some()) && w.frames[0].surface.ptr != w.frames[1].surface.ptr);
            Ok((s.state == ScanoutState::Degraded && dev.scanout_state() == s.state && both).then_some(()))
        }).map_err(e))
    }

    fn screen_stats() -> Result<(ScanoutState, u64, u64), String> {
        with_bridge(|st| {
            let s = st.screen.as_ref().ok_or("no presenter")?;
            Ok((s.state, s.copied_bytes, st.dev.fence_waits()))
        })
    }

    fn resources() -> Result<([usize; 5], u64, u32), String> {
        Ok((s6c_live()?, primary_nv().tx.get().unwrap().dma_pages.load(Ordering::Relaxed), reg(MOCK_DISP_DIAG_OBJECTS)))
    }

    fn boot_picture(pal: &KernelPalTable) -> Result<String, String> {
        ensure(reg(0) == MOCK_DISP_DIAG_MAGIC && reg(MOCK_DISP_DIAG_FLIPS_SUBMITTED) == 0, || "no firmware scanout at boot".into())?;
        let pitch = u64::from(pal.fb.stride_pixels) * 4;
        for y in 0..pal.fb.height {
            for x in 0..pal.fb.width {
                let rgb = 0xFF00_0000 | (x & 255) << 16 | (y & 255) << 8 | ((x ^ y) & 255);
                unsafe { ((pal.fb_va + u64::from(y) * pitch + u64::from(x) * 4) as *mut u32).write_volatile(rgb) };
            }
        }
        fence(Ordering::SeqCst);
        latest((false, picture_hash(&linear(pal))))?;
        Ok("every firmware pixel in the host scan matches the linear framebuffer".into())
    }

    fn check_plain_gop(pal: &KernelPalTable, presenter: FirmwarePresenter) -> Result<(), String> {
        for frame in [61, 62] {
            let pixels = reference(pal, frame);
            presenter.present(|at, row| {
                row.copy_from_slice(&pixels[at..at + row.len()]);
                Ok(())
            }).map_err(e)?;
            latest((false, picture_hash(&pixels)))?;
        }
        Ok(())
    }

    fn exhausted_or_faulted_render_uses_gop(pal: &KernelPalTable) -> Result<(), String> {
        // Leave room for only one target. Opening must unwind the partial chain and
        // supply a presenter that can put real pixels on the firmware surface.
        let (before, held) = with_bridge(|st| {
            let size = Surface3d::blocklinear_bytes(pal.fb.width, pal.fb.height, st.screen_format()).next_multiple_of(4096);
            let mut held = Vec::new();
            while let Ok(ptr) = st.dev.alloc_surface_vram(size, 4096) { held.push(ptr); }
            st.dev.free_vram(held.pop().ok_or("no room for one screen target")?).map_err(e)?;
            Ok((st.dev.free_vram_bytes(), held))
        })?;
        let open = open_screen();
        with_bridge(|st| {
            let after = st.dev.free_vram_bytes();
            for ptr in held { st.dev.free_vram(ptr).map_err(e)?; }
            ensure(before == after, || format!("failed screen open leaked {} bytes", before.saturating_sub(after)))
        })?;
        let presenter = open?.ok_or("expected CPU GOP after the second target failed")?;
        check_plain_gop(pal, presenter)?;

        ensure(open_screen()?.is_none(), || "expected an initialized GPU screen presenter".into())?;
        until("the render that faults", || try_screen_frame(|s, dev| {
            let back = s.acquire().ok_or(NvError::InvalidArg("no back for the faulty render"))?;
            // Its render channel has no mapping at this target. The last completed
            // picture remains intact and its unfinished frame must never be shown.
            dev.unmap_domain_vram(s.channel, back.ptr, back.byte_len().next_multiple_of(4096))?;
            let f = s.try_draw(dev, &s6a_half(&back, colour(9), false))?.ok_or(NvError::InvalidArg("empty render channel was busy"))?;
            s.commit(back, f)?;
            Ok(Some(()))
        }).map_err(e))?;
        until("the presenter's render fault", || match try_screen_frame(|_, _| Ok(None::<()>)) {
            Err(NvError::Mmu(_)) => Ok(Some(())),
            Ok(_) => Ok(None),
            Err(err) => Err(e(err)),
        })?;
        let presenter = open_screen()?.ok_or("faulted render channel did not return GOP")?;
        check_plain_gop(pal, presenter)
    }

    fn live(pal: &KernelPalTable) -> Result<(), String> {
        let baseline = resources()?;
        ensure(open_screen()?.is_none(), || "expected an initialized GPU screen presenter".into())?;
        let check = |holds, text: &str| if holds { Ok(text.to_string()) } else { Err(text.to_string()) };
        let probe = picture_hash(&linear(pal));
        latest((true, probe))?;
        if !step("s6d_takeover_first_flip_latches_ok", || check(reg(MOCK_DISP_DIAG_FLIPS_LATCHED) == 1 && reg(MOCK_DISP_DIAG_SCANOUT_FROM_VRAM) == 1 && reg(MOCK_DISP_DIAG_CORE_ALLOCS) == 0, "the firmware picture latched from VRAM on the window alone")) { return Err("takeover".into()) }
        let (_, bytes, waits) = screen_stats()?;
        let (latched, ce, rpcs) = (reg(MOCK_DISP_DIAG_FLIPS_LATCHED), reg(MOCK_DISP_DIAG_CE_LAUNCHES), reg(MOCK_DISP_DIAG_RPCS));
        let start_scan = reg(MOCK_DISP_DIAG_SCAN_COUNT);
        let mut hashes = Vec::new();
        let started = Instant::now();
        for n in 1..=60 {
            draw(n)?;
            hashes.push(picture_hash(&reference(pal, n)));
        }
        let (state, end_bytes, end_waits) = screen_stats()?;
        if !step("s6d_zero_copy_flip_ok", || check(state == ScanoutState::Live && reg(MOCK_DISP_DIAG_FLIPS_LATCHED) - latched == 60 &&
            end_bytes == bytes && reg(MOCK_DISP_DIAG_CE_LAUNCHES) == ce && reg(MOCK_DISP_DIAG_RPCS) == rpcs, &format!("60 latches in {} ms, zero present-copy bytes, CE launches and RPCs", started.elapsed().as_millis()))) { return Err("live counters".into()) }
        if !step("s6d_vblank_cadence_ok", || check(reg(MOCK_DISP_DIAG_MAX_LATCHES_PER_VBLANK) == 1 && reg(MOCK_DISP_DIAG_FLIPS_LATCHED) <= reg(MOCK_DISP_DIAG_VBLANKS), "one latch at most per vblank")) { return Err("cadence".into()) }
        let scanned: Vec<_> = (start_scan..reg(MOCK_DISP_DIAG_SCAN_COUNT)).map(scan).collect();
        if !step("s6d_no_half_frame_scanned_ok", || check(scanned.iter().copied().eq(hashes.into_iter().map(|hash| (true, hash))), "all 60 distinct host scans in order match the completed CPU references")) { return Err("scan history".into()) }
        if !step("s6d_no_wait_under_bridge_lock_ok", || check(waits == end_waits, "the device's fence-wait count stayed constant through all presents")) { return Err("fence waits".into()) }
        if !step("s6d_teardown_zero_leak_ok", AssertUnwindSafe(|| {
            for cycle in 0..3 {
                if cycle > 0 {
                    ensure(open_screen()?.is_none(), || "expected an initialized GPU screen presenter".into())?;
                    draw(60 + cycle)?;
                }
                close_screen()?;
                latest((false, picture_hash(&reference(pal, 60 + cycle))))?;
                ensure(resources()? == baseline, || format!("cycle {cycle}: resource baseline {baseline:?} was not restored"))?;
            }
            exhausted_or_faulted_render_uses_gop(pal)?;
            ensure(resources()? == baseline, || "plain GOP fallbacks left resources behind".into())?;
            Ok("three clean cycles; two CPU GOP frames after both partial allocation failure and a pending render fault".into())
        })) { return Err("teardown".into()) }
        Ok(())
    }

    fn fallback(pal: &KernelPalTable, case: &str) -> Result<String, String> {
        ensure(open_screen()?.is_none(), || "expected an initialized GPU screen presenter".into())?;
        let state = screen_stats()?.0;
        match case {
            "no-class" => ensure(state == ScanoutState::Unavailable(makepad_os_nv::ScanoutRefusal::NoDisplayClass), || format!("{state:?}"))?,
            "refuse-window" => ensure(state == ScanoutState::Unavailable(makepad_os_nv::ScanoutRefusal::RmRefused(NV_ERR_INVALID_STATE)), || format!("{state:?}"))?,
            "no-latch" => ensure(state == ScanoutState::Unknown, || format!("{state:?}"))?,
            "exception" => {
                draw(1)?;
                with_bridge(|st| st.dev.scanout_push_raw(&[disp_header(1, 0x0F00), 0]).map_err(e))?;
            }
            other => return Err(format!("unknown display case {other}")),
        }
        for frame in [7, 8] {
            draw(frame)?;
            let expected = reference(pal, frame);
            latest((case == "exception", picture_hash(&expected)))?;
            if case != "exception" {
                ensure(linear(pal) == expected, || format!("frame {frame}: linear framebuffer differs"))?;
            }
            if case == "no-latch" {
                with_bridge(|st| {
                    let s = st.screen.as_ref().unwrap().chain.buffers()[0];
                    let at = st.dev.bar1_offset(s.ptr).ok_or("probe outside BAR1")?;
                    let mut raw = vec![0; s.byte_len() as usize];
                    primary_nv().tx.get().unwrap().bar1_read(at, &mut raw).map_err(e)?;
                    let mut pixels = Vec::new();
                    read_software_pixels(s, &raw, &mut pixels).map_err(e)?;
                    ensure(pixels == expected, || format!("frame {frame}: the probe changed before latch"))?;
                    Ok(())
                })?;
            }
        }
        if case == "exception" {
            ensure(screen_stats()?.0 == ScanoutState::Degraded && reg(MOCK_DISP_DIAG_WIN_EXCEPTIONS) == 1, || "the isolated window exception did not degrade the presenter".into())?;
        } else if case != "no-latch" {
            ensure(reg(MOCK_DISP_DIAG_OBJECTS) == 0, || "display object left after fallback".into())?;
        }
        Ok(format!("{case}: both completed reference frames reached the display"))
    }

    fn draw_owner_solid(
        owner: u64,
        win: makepad_hal::Id,
        swap: u32,
        frame: u8,
        present: bool,
    ) -> Result<u64, String> {
        let surface = until("owner swap back buffer", || {
            with_bridge(|st| st.acquire_window_target(owner, win, swap).map_err(errno("acquire")))
        })?;
        let fence = until("owner 3D submit", || {
            with_bridge(|st| {
                let mut pb = PushBuf::new();
                let mut p = Push3d::new(&mut pb);
                p.set_targets(&[&surface], None);
                p.set_raster(&s6a_raster(&surface, None));
                p.clear(Some((0, rgb_f32(colour(frame)))), None);
                let Some(f) = st.hal_submit(owner, &pb, false).map_err(errno("submit"))? else { return Ok(None) };
                if present {
                    ensure(st.commit_window_target(owner, win, swap, surface, f).map_err(e)?, || "commit_window_target returned false".into())?;
                } else {
                    // Model two completed renders between presenter polls. A normal
                    // commit can submit a flip immediately, even in this same call.
                    ensure(st.swap_commit(owner, swap, f).map_err(errno("commit"))?, || "could not commit queued render".into())?;
                    ensure(st.queue_window_flip(owner, win, swap, surface, f).map_err(e)?, || "could not queue render".into())?;
                }
                Ok(Some(f))
            })
        })?;
        until("owner render completion", || {
            with_bridge(|st| {
                Ok(st.hal_poll(owner).is_some_and(|(done, fault)| fault.is_none() && done >= fence).then_some(()))
            })
        })?;
        Ok(fence)
    }

    fn alloc_owner_scratch(owner: u64, w: u32, h: u32, fmt: SurfaceFormat) -> Result<u32, String> {
        let HalOut::Alloc(h, _) = crate::hal_nv::checked_op(
            "transfer scratch",
            HalOp::Alloc { owner, bytes: Surface3d::blocklinear_bytes(w, h, fmt), kind: AllocKind::Image },
        )? else {
            return Err("Alloc returned no handle".into());
        };
        Ok(h)
    }

    fn assert_monotonic_scans(start_scan: u32, expected_order: &[u64]) -> Result<(), String> {
        let end_scan = scan_count();
        let mut pos = 0usize;
        let mut saw_last = false;
        for idx in start_scan..end_scan {
            let (from_vram, hash) = scan(idx);
            ensure(from_vram, || format!("scan {idx} reverted to firmware GOP"))?;
            let mut matched = false;
            for (k, &want) in expected_order.iter().enumerate().skip(pos) {
                if hash == want {
                    pos = k;
                    matched = true;
                    if k + 1 == expected_order.len() {
                        saw_last = true;
                    }
                    break;
                }
            }
            ensure(matched, || format!("scan {idx} had unexpected/out-of-order hash {hash:#x} (allowed={expected_order:x?}, pos={pos})"))?;
        }
        ensure(saw_last, || format!("scan history never reached final expected hash {:x}", expected_order.last().copied().unwrap_or(0)))
    }

    /// Gate #2: `transfer_screen_window_with_scratch` transitions `H_boot -> H_app` directly with
    /// zero intermediate compositor/black flip, `s.handback.is_none()`, `F0` released, and zero waits.
    pub(crate) fn nv_transfer_screen_window_zero_intermediate_compositor_flip(pal: &KernelPalTable) -> Result<(), String> {
        let (boot_owner, app_owner) = (0x6D10_0000_0000_0001u64, 0x6D10_0000_0000_0002u64);
        let win = makepad_hal::Id::new(0, 1);
        let baseline = s6c_live()?;
        let waits_before = WAITS_UNDER_BRIDGE.load(Ordering::Relaxed);
        ensure(open_screen()?.is_none(), || "expected GPU screen presenter".into())?;
        let run = (|| -> Result<(), String> {
            let (w, h, fmt) = with_bridge(|st| st.screen_mode().ok_or_else(|| "screen not live".to_string()))?;
            crate::hal_nv::checked_op("open boot", HalOp::Open { owner: boot_owner })?;
            crate::hal_nv::checked_op("open app", HalOp::Open { owner: app_owner })?;
            let HalOut::Swap(boot_swap) = crate::hal_nv::checked_op("boot swap", HalOp::Swap { owner: boot_owner, w, h })? else { return Err("no boot swap".into()) };
            let HalOut::Swap(app_swap) = crate::hal_nv::checked_op("app swap", HalOp::Swap { owner: app_owner, w, h })? else { return Err("no app swap".into()) };
            let boot_scratch = alloc_owner_scratch(boot_owner, w, h, fmt)?;
            let app_scratch = alloc_owner_scratch(app_owner, w, h, fmt)?;
            with_bridge(|st| st.select_screen_window_with_scratch(boot_owner, win, None, boot_scratch, 16_666_667).map_err(e))?;

            draw_owner_solid(boot_owner, win, boot_swap, 11, true)?;
            until("boot F0 latches", || with_bridge(|st| {
                st.advance_window_scanout(boot_owner).map_err(e)?;
                let s = st.screen.as_ref().unwrap();
                let ok = s.window.as_ref().is_some_and(|dw| dw.frames.front().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n));
                Ok(ok.then_some(()))
            }))?;
            let h_boot = picture_hash(&reference(pal, 11));
            latest((true, h_boot))?;
            let f0_handle = with_bridge(|st| Ok(st.screen.as_ref().unwrap().window.as_ref().unwrap().frames[0].handle))?;

            draw_owner_solid(app_owner, win, app_swap, 22, true)?;
            let h_app = picture_hash(&reference(pal, 22));
            let start_scan = scan_count();

            with_bridge(|st| {
                let before = st.dev.fence_waits();
                st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(app_swap), app_scratch, 16_666_667).map_err(e)?;
                ensure(st.dev.fence_waits() == before, || "transfer waited under GPU_BRIDGE".into())?;
                ensure(st.screen.as_ref().unwrap().handback.is_none(), || "transfer started WindowHandback".into())
            })?;

            until("app A0 latches and handoff retires", || with_bridge(|st| {
                st.advance_window_scanout(app_owner).map_err(e)?;
                let s = st.screen.as_ref().unwrap();
                let done = s.window.as_ref().is_some_and(|dw| dw.owner == app_owner && dw.handoff.is_none()
                    && dw.frames.front().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n));
                Ok(done.then_some(()))
            }))?;
            latest((true, h_app))?;
            assert_monotonic_scans(start_scan, &[h_boot, h_app])?;
            with_bridge(|st| {
                ensure(st.screen.as_ref().unwrap().handback.is_none(), || "handback not None after transfer".into())?;
                ensure(st.hal_allocs.get(&f0_handle).is_none_or(|a| !a.display_held), || "F0 still display_held after A0 latched".into())
            })?;
            ensure(WAITS_UNDER_BRIDGE.load(Ordering::Relaxed) == waits_before, || "WAITS_UNDER_BRIDGE increased".into())?;
            Ok(())
        })();
        let c1 = crate::hal_nv::checked_op("close boot", HalOp::Close { owner: boot_owner });
        let c2 = crate::hal_nv::checked_op("close app", HalOp::Close { owner: app_owner });
        let hb = check_compositor_handback(pal);
        let cs = close_screen();
        run.and(c1.map(|_| ())).and(c2.map(|_| ())).and(hb).and(cs)?;
        let after = s6c_live()?;
        ensure(after == baseline, || format!("gate #2 leaked: baseline={baseline:?} after={after:?}"))
    }

    /// Gate #3: closing `boot_owner` BEFORE `A0` latches preserves `app_owner` scanout and frees
    /// `F0` + `boot_scratch` cleanly on the latch vblank with 0 leaks.
    pub(crate) fn nv_transfer_boot_close_before_app_latch_preserves_scanout_and_frees_after_latch(pal: &KernelPalTable) -> Result<(), String> {
        let (boot_owner, app_owner) = (0x6D10_0000_0000_0003u64, 0x6D10_0000_0000_0004u64);
        let win = makepad_hal::Id::new(0, 1);
        let baseline = s6c_live()?;
        ensure(open_screen()?.is_none(), || "expected GPU screen presenter".into())?;
        let run = (|| -> Result<(), String> {
            let (w, h, fmt) = with_bridge(|st| st.screen_mode().ok_or_else(|| "screen not live".to_string()))?;
            crate::hal_nv::checked_op("open boot", HalOp::Open { owner: boot_owner })?;
            crate::hal_nv::checked_op("open app", HalOp::Open { owner: app_owner })?;
            let HalOut::Swap(boot_swap) = crate::hal_nv::checked_op("boot swap", HalOp::Swap { owner: boot_owner, w, h })? else { return Err("no boot swap".into()) };
            let HalOut::Swap(app_swap) = crate::hal_nv::checked_op("app swap", HalOp::Swap { owner: app_owner, w, h })? else { return Err("no app swap".into()) };
            let boot_scratch = alloc_owner_scratch(boot_owner, w, h, fmt)?;
            let app_scratch = alloc_owner_scratch(app_owner, w, h, fmt)?;
            with_bridge(|st| st.select_screen_window_with_scratch(boot_owner, win, None, boot_scratch, 16_666_667).map_err(e))?;

            draw_owner_solid(boot_owner, win, boot_swap, 13, true)?;
            until("boot F0 latches", || with_bridge(|st| {
                st.advance_window_scanout(boot_owner).map_err(e)?;
                let ok = st.screen.as_ref().unwrap().window.as_ref().is_some_and(|dw| dw.frames.front().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n));
                Ok(ok.then_some(()))
            }))?;
            let h_boot = picture_hash(&reference(pal, 13));
            let f0_handle = with_bridge(|st| Ok(st.screen.as_ref().unwrap().window.as_ref().unwrap().frames[0].handle))?;

            draw_owner_solid(app_owner, win, app_swap, 24, true)?;
            let h_app = picture_hash(&reference(pal, 24));
            let start_scan = scan_count();

            // Transfer WITHOUT waiting for A0 latch, then close boot_owner immediately!
            with_bridge(|st| st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(app_swap), app_scratch, 16_666_667).map_err(e))?;
            crate::hal_nv::checked_op("close boot pre-latch", HalOp::Close { owner: boot_owner })?;

            with_bridge(|st| {
                let s = st.screen.as_ref().unwrap();
                ensure(s.window.as_ref().is_some_and(|dw| dw.owner == app_owner), || "boot close deselected app_owner".into())?;
                ensure(s.handback.is_none(), || "boot close started WindowHandback".into())?;
                if s.window.as_ref().unwrap().handoff.is_some() {
                    ensure(st.hal_allocs.get(&f0_handle).is_some_and(|a| a.display_held && !a.owned), || "F0 not retained as display_held while scanning".into())?;
                }
                Ok(())
            })?;

            until("A0 latches and frees F0", || with_bridge(|st| {
                st.advance_window_scanout(app_owner).map_err(e)?;
                let done = st.screen.as_ref().unwrap().window.as_ref().is_some_and(|dw| dw.handoff.is_none())
                    && !st.hal_allocs.contains_key(&f0_handle);
                Ok(done.then_some(()))
            }))?;
            latest((true, h_app))?;
            assert_monotonic_scans(start_scan, &[h_boot, h_app])?;
            Ok(())
        })();
        let _ = crate::hal_nv::checked_op("close boot cleanup", HalOp::Close { owner: boot_owner });
        let c2 = crate::hal_nv::checked_op("close app", HalOp::Close { owner: app_owner });
        let hb = check_compositor_handback(pal);
        let cs = close_screen();
        run.and(c2.map(|_| ())).and(hb).and(cs)?;
        let after = s6c_live()?;
        ensure(after == baseline, || format!("gate #3 leaked: baseline={baseline:?} after={after:?}"))
    }

    /// Gate #4: transferring while `boot_owner` has both `F0` (latched) and `F1` (submitted, unlatched)
    /// succeeds with 0 waits, holds both `F0` and `F1`, scans `H_boot0 -> H_boot1 -> H_app`, and releases
    /// both only after `A0` latches.
    pub(crate) fn nv_transfer_with_in_flight_boot_flip_waits_for_next_vsync_without_wait(pal: &KernelPalTable) -> Result<(), String> {
        let (boot_owner, app_owner) = (0x6D10_0000_0000_0005u64, 0x6D10_0000_0000_0006u64);
        let win = makepad_hal::Id::new(0, 1);
        let baseline = s6c_live()?;
        ensure(open_screen()?.is_none(), || "expected GPU screen presenter".into())?;
        let run = (|| -> Result<(), String> {
            let (w, h, fmt) = with_bridge(|st| st.screen_mode().ok_or_else(|| "screen not live".to_string()))?;
            crate::hal_nv::checked_op("open boot", HalOp::Open { owner: boot_owner })?;
            crate::hal_nv::checked_op("open app", HalOp::Open { owner: app_owner })?;
            let HalOut::Swap(boot_swap) = crate::hal_nv::checked_op("boot swap", HalOp::Swap { owner: boot_owner, w, h })? else { return Err("no boot swap".into()) };
            let HalOut::Swap(app_swap) = crate::hal_nv::checked_op("app swap", HalOp::Swap { owner: app_owner, w, h })? else { return Err("no app swap".into()) };
            let boot_scratch = alloc_owner_scratch(boot_owner, w, h, fmt)?;
            let app_scratch = alloc_owner_scratch(app_owner, w, h, fmt)?;
            with_bridge(|st| st.select_screen_window_with_scratch(boot_owner, win, None, boot_scratch, 16_666_667).map_err(e))?;

            // Latch F0 first, pre-render A0, then submit F1 and immediately transfer before F1 latches.
            draw_owner_solid(boot_owner, win, boot_swap, 15, true)?;
            until("boot F0 latches", || with_bridge(|st| {
                st.advance_window_scanout(boot_owner).map_err(e)?;
                let ok = st.screen.as_ref().unwrap().window.as_ref().is_some_and(|dw| dw.frames.front().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n));
                Ok(ok.then_some(()))
            }))?;
            let h_boot0 = picture_hash(&reference(pal, 15));
            draw_owner_solid(app_owner, win, app_swap, 26, true)?;
            let h_app = picture_hash(&reference(pal, 26));
            let start_scan = scan_count();

            // Two renders finish before the next presenter poll. Only the
            // latest may follow F0 to the display.
            draw_owner_solid(boot_owner, win, boot_swap, 18, false)?;
            let skipped = with_bridge(|st| Ok(st.screen.as_ref().unwrap().window.as_ref().unwrap().frames.back().unwrap().handle))?;
            draw_owner_solid(boot_owner, win, boot_swap, 16, false)?;
            let h_boot1 = picture_hash(&reference(pal, 16));
            let (held_count, latch_seq_initial) = with_bridge(|st| {
                st.advance_window_scanout(boot_owner).map_err(e)?;
                ensure(!st.hal_allocs[&skipped].display_held, || "the superseded frame kept its display hold".into())?;
                ensure(st.dev.scanout_wakes_on_latch() && st.window_scanout_interval(boot_owner) ==
                    Some(16_666_667 * makepad_os_nv::disp::LATCH_BOUND_PERIODS + 1),
                    || "pending flip did not arm a latch IRQ and its missed-latch watchdog".into())?;
                ensure(st.last_vblank_ns().is_some(), || "first latch did not record vblank".into())?;
                let before = st.dev.fence_waits();
                st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(app_swap), app_scratch, 16_666_667).map_err(e)?;
                ensure(st.dev.fence_waits() == before, || "transfer with in-flight flip waited".into())?;
                let ho = st.screen.as_ref().unwrap().window.as_ref().unwrap().handoff.as_ref().ok_or("missing handoff")?;
                Ok((ho.held.len(), ho.latch_seq))
            })?;
            ensure(held_count >= 1, || "handoff held no prior boot surface".into())?;
            if held_count == 2 {
                ensure(latch_seq_initial.is_none(), || "latch_seq was set before in-flight F1 finished".into())?;
            }

            until("A0 latches after F1 and handoff clears", || with_bridge(|st| {
                st.advance_window_scanout(app_owner).map_err(e)?;
                let done = st.screen.as_ref().unwrap().window.as_ref().is_some_and(|dw| dw.handoff.is_none()
                    && dw.frames.front().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n));
                Ok(done.then_some(()))
            }))?;
            latest((true, h_app))?;
            assert_monotonic_scans(start_scan, &[h_boot0, h_boot1, h_app])?;
            Ok(())
        })();
        let c1 = crate::hal_nv::checked_op("close boot", HalOp::Close { owner: boot_owner });
        let c2 = crate::hal_nv::checked_op("close app", HalOp::Close { owner: app_owner });
        let hb = check_compositor_handback(pal);
        let cs = close_screen();
        run.and(c1.map(|_| ())).and(c2.map(|_| ())).and(hb).and(cs)?;
        let after = s6c_live()?;
        ensure(after == baseline, || format!("gate #4 leaked: baseline={baseline:?} after={after:?}"))
    }

    /// Gate #5: closing `boot_owner` then immediately closing `app_owner` BEFORE `A0` latches moves
    /// `F0` and both scratches into `WindowHandback`, hands back to compositor cleanly, zero leak.
    pub(crate) fn nv_transfer_app_close_before_first_latch_falls_back_cleanly_zero_leak(pal: &KernelPalTable) -> Result<(), String> {
        let (boot_owner, app_owner) = (0x6D10_0000_0000_0007u64, 0x6D10_0000_0000_0008u64);
        let win = makepad_hal::Id::new(0, 1);
        let baseline = s6c_live()?;
        ensure(open_screen()?.is_none(), || "expected GPU screen presenter".into())?;
        let run = (|| -> Result<(), String> {
            let (w, h, fmt) = with_bridge(|st| st.screen_mode().ok_or_else(|| "screen not live".to_string()))?;
            crate::hal_nv::checked_op("open boot", HalOp::Open { owner: boot_owner })?;
            crate::hal_nv::checked_op("open app", HalOp::Open { owner: app_owner })?;
            let HalOut::Swap(boot_swap) = crate::hal_nv::checked_op("boot swap", HalOp::Swap { owner: boot_owner, w, h })? else { return Err("no boot swap".into()) };
            let HalOut::Swap(app_swap) = crate::hal_nv::checked_op("app swap", HalOp::Swap { owner: app_owner, w, h })? else { return Err("no app swap".into()) };
            let boot_scratch = alloc_owner_scratch(boot_owner, w, h, fmt)?;
            let app_scratch = alloc_owner_scratch(app_owner, w, h, fmt)?;
            with_bridge(|st| st.select_screen_window_with_scratch(boot_owner, win, None, boot_scratch, 16_666_667).map_err(e))?;

            draw_owner_solid(boot_owner, win, boot_swap, 17, true)?;
            until("boot F0 latches", || with_bridge(|st| {
                st.advance_window_scanout(boot_owner).map_err(e)?;
                let ok = st.screen.as_ref().unwrap().window.as_ref().is_some_and(|dw| dw.frames.front().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n));
                Ok(ok.then_some(()))
            }))?;
            draw_owner_solid(app_owner, win, app_swap, 28, true)?;

            with_bridge(|st| st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(app_swap), app_scratch, 16_666_667).map_err(e))?;
            crate::hal_nv::checked_op("close boot", HalOp::Close { owner: boot_owner })?;
            crate::hal_nv::checked_op("close app pre-latch", HalOp::Close { owner: app_owner })?;
            check_compositor_handback(pal)
        })();
        let _ = crate::hal_nv::checked_op("close boot cleanup", HalOp::Close { owner: boot_owner });
        let _ = crate::hal_nv::checked_op("close app cleanup", HalOp::Close { owner: app_owner });
        let cs = close_screen();
        run.and(cs)?;
        let after = s6c_live()?;
        ensure(after == baseline, || format!("gate #5 leaked: baseline={baseline:?} after={after:?}"))
    }

    /// Gate #6: invalid transfers (wrong dimensions, same owner, foreign swap, swap-aliasing scratch,
    /// unzeroed scratch) all return `Err(NvError::InvalidArg(_))` without mutating `boot_owner`.
    pub(crate) fn nv_transfer_rejects_mismatched_size_or_unzeroed_scratch_without_mutating_boot(pal: &KernelPalTable) -> Result<(), String> {
        let (boot_owner, app_owner) = (0x6D10_0000_0000_0009u64, 0x6D10_0000_0000_000Au64);
        let win = makepad_hal::Id::new(0, 1);
        let baseline = s6c_live()?;
        ensure(open_screen()?.is_none(), || "expected GPU screen presenter".into())?;
        let run = (|| -> Result<(), String> {
            let (w, h, fmt) = with_bridge(|st| st.screen_mode().ok_or_else(|| "screen not live".to_string()))?;
            crate::hal_nv::checked_op("open boot", HalOp::Open { owner: boot_owner })?;
            crate::hal_nv::checked_op("open app", HalOp::Open { owner: app_owner })?;
            let HalOut::Swap(boot_swap) = crate::hal_nv::checked_op("boot swap", HalOp::Swap { owner: boot_owner, w, h })? else { return Err("no boot swap".into()) };
            let HalOut::Swap(small_swap) = crate::hal_nv::checked_op("small swap", HalOp::Swap { owner: app_owner, w: (w / 2).max(1), h: (h / 2).max(1) })? else { return Err("no small swap".into()) };
            let HalOut::Swap(app_swap) = crate::hal_nv::checked_op("app swap", HalOp::Swap { owner: app_owner, w, h })? else { return Err("no app swap".into()) };
            let boot_scratch = alloc_owner_scratch(boot_owner, w, h, fmt)?;
            let app_scratch = alloc_owner_scratch(app_owner, w, h, fmt)?;
            with_bridge(|st| st.select_screen_window_with_scratch(boot_owner, win, None, boot_scratch, 16_666_667).map_err(e))?;

            draw_owner_solid(boot_owner, win, boot_swap, 19, true)?;
            until("boot F0 latches", || with_bridge(|st| {
                st.advance_window_scanout(boot_owner).map_err(e)?;
                let ok = st.screen.as_ref().unwrap().window.as_ref().is_some_and(|dw| dw.frames.front().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n));
                Ok(ok.then_some(()))
            }))?;
            draw_owner_solid(app_owner, win, small_swap, 29, true)?;
            draw_owner_solid(app_owner, win, app_swap, 30, true)?;

            with_bridge(|st| {
                // (a) Mismatched dimensions
                ensure(matches!(st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(small_swap), app_scratch, 16_666_667), Err(NvError::InvalidArg(_))), || "(a) wrong swap size accepted".into())?;
                // (b) Same owner
                ensure(matches!(st.transfer_screen_window_with_scratch(boot_owner, boot_owner, win, Some(boot_swap), boot_scratch, 16_666_667), Err(NvError::InvalidArg(_))), || "(b) same owner accepted".into())?;
                // (c) Swap owned by wrong session
                ensure(matches!(st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(boot_swap), app_scratch, 16_666_667), Err(NvError::InvalidArg(_))), || "(c) foreign swap accepted".into())?;
                // (d) Scratch aliasing a swap buffer
                let swap_buf_h = st.swaps[&app_swap].bufs[0];
                ensure(matches!(st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(app_swap), swap_buf_h, 16_666_667), Err(NvError::InvalidArg(_))), || "(d) swap-aliasing scratch accepted".into())?;
                // (e) Unzeroed scratch (kernel_fence above completed_fence)
                let saved_fence = st.hal_allocs[&app_scratch].kernel_fence;
                st.hal_allocs.get_mut(&app_scratch).unwrap().kernel_fence = u64::MAX;
                let unzeroed = st.transfer_screen_window_with_scratch(boot_owner, app_owner, win, Some(app_swap), app_scratch, 16_666_667);
                st.hal_allocs.get_mut(&app_scratch).unwrap().kernel_fence = saved_fence;
                ensure(matches!(unzeroed, Err(NvError::InvalidArg(_))), || "(e) unzeroed scratch accepted".into())?;
                ensure(st.screen_window_owner() == Some(boot_owner), || "failed transfer mutated boot_owner".into())
            })?;

            // Boot owner continues flipping cleanly after all rejected attempts.
            draw_owner_solid(boot_owner, win, boot_swap, 20, true)?;
            until("boot F2 latches", || with_bridge(|st| {
                st.advance_window_scanout(boot_owner).map_err(e)?;
                Ok(st.screen.as_ref().unwrap().window.as_ref().is_some_and(|dw| dw.submitted >= 2
                    && dw.frames.back().and_then(|f| f.sequence).is_some_and(|n| st.dev.flip_completed() >= n)).then_some(()))
            }))?;
            latest((true, picture_hash(&reference(pal, 20))))?;
            Ok(())
        })();
        let c1 = crate::hal_nv::checked_op("close boot", HalOp::Close { owner: boot_owner });
        let c2 = crate::hal_nv::checked_op("close app", HalOp::Close { owner: app_owner });
        let hb = check_compositor_handback(pal);
        let cs = close_screen();
        run.and(c1.map(|_| ())).and(c2.map(|_| ())).and(hb).and(cs)?;
        let after = s6c_live()?;
        ensure(after == baseline, || format!("gate #6 leaked: baseline={baseline:?} after={after:?}"))
    }

    fn transfer_suite(pal: &'static KernelPalTable) -> Result<(), String> {
        let run_case = |name: &str, f: fn(&KernelPalTable) -> Result<(), String>| -> Result<(), String> {
            f(pal)?;
            println!("[PASS] {name}");
            Ok(())
        };
        run_case("nv_transfer_screen_window_zero_intermediate_compositor_flip", nv_transfer_screen_window_zero_intermediate_compositor_flip)?;
        run_case("nv_transfer_boot_close_before_app_latch_preserves_scanout_and_frees_after_latch", nv_transfer_boot_close_before_app_latch_preserves_scanout_and_frees_after_latch)?;
        run_case("nv_transfer_with_in_flight_boot_flip_waits_for_next_vsync_without_wait", nv_transfer_with_in_flight_boot_flip_waits_for_next_vsync_without_wait)?;
        run_case("nv_transfer_app_close_before_first_latch_falls_back_cleanly_zero_leak", nv_transfer_app_close_before_first_latch_falls_back_cleanly_zero_leak)?;
        run_case("nv_transfer_rejects_mismatched_size_or_unzeroed_scratch_without_mutating_boot", nv_transfer_rejects_mismatched_size_or_unzeroed_scratch_without_mutating_boot)?;
        crate::hal_nv::hal_nv_resolve_blend_matrix_and_additive_boot_handoff(pal)?;
        println!("[PASS] hal_nv_resolve_blend_matrix_and_additive_boot_handoff");
        Ok(())
    }

    pub(super) fn run(pal: &'static KernelPalTable, case: &str) -> Result<(), String> {
        s6c_boot(pal)?;
        if !step("s6d_firmware_scanout_before_takeover_ok", AssertUnwindSafe(|| boot_picture(pal))) { return Err("firmware scanout".into()) }
        match case {
            "firmware" => Ok(()),
            "normal" => live(pal),
            "transfer" => transfer_suite(pal),
            _ => {
                let name = match case {
                    "no-class" => "s6d_no_display_class_falls_back_ok",
                    "refuse-window" => "s6d_rm_refusal_falls_back_ok",
                    "no-latch" => "s6d_first_flip_never_latches_dual_present_ok",
                    "exception" => "s6d_window_exception_degrades_ok",
                    _ => return Err(format!("unknown gate scenario {case}")),
                };
                if step(name, AssertUnwindSafe(|| fallback(pal, case))) { Ok(()) } else { Err(name.into()) }
            }
        }
    }
}

pub fn s6d_main(pal: &'static KernelPalTable) -> bool {
    let run = std::fs::read_to_string("/s6d/verify").map_err(|why| why.to_string()).and_then(|case| display_gate::run(pal, case.trim()));
    let down = s6c_shutdown();
    match run.and(down) {
        Ok(()) => { println!("MAKEPADOS_SLICE6D_PASS"); true }
        Err(why) => { println!("[FAIL] s6d: {why}"); false }
    }
}
}
