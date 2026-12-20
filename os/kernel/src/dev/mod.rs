//! The devices the micro-HAL drives itself: the serial line, the console, the boot framebuffer, the VirtIO
//! block, network and input devices (and a look at the VirtIO GPU), the NVMe SSD, the 2.5 GbE NIC, the xHCI controllers with
//! the USB class devices on them (`makepad_os_usb_class`) and, for self-test builds, the
//! hypervisor's exit port. PCI Express functions are found and routed
//! here; the other ones are driven from the JIT image (`pci`).
//!
//! The rest of the kernel names no network or input driver: it calls `net` and `input`, which
//! go to the device this machine has. The store picks its block device in `crate::store`.

pub mod console;
pub mod font8x16;
#[cfg(feature = "gb202-host-rehearsal")]
mod gb202_host;
pub mod gop;
pub mod input;
pub mod intel_nic;
pub mod mmio;
pub mod net;
pub mod nvme;
pub mod pci;
#[cfg(feature = "selftest")]
pub mod qemu_exit;
pub mod r8125;
pub mod serial;
pub(crate) mod tpm2;
pub mod virtio_blk;
pub mod virtio_gpu;
pub mod virtio_input;
pub mod virtio_net;
pub mod xhci;

use crate::arch::x86_64::apic::PlatformIrqController;
use crate::arch::x86_64::idt;
use crate::mm::vmm;
use makepad_os_core::abi::{BootInfo, VIRTIO_ID_BLK, VIRTIO_ID_INPUT, VIRTIO_MMIO_SLOT_LEN};
use makepad_os_core::drv::resources::{AccessWidth, DeviceDesc, IrqSpec, MmioRegion, ProgressContract, Sharing, Trigger};
use makepad_os_core::hal::{HalError, IrqController, PageFlags};
use makepad_os_core::virtio::{reg, MmioBus};

/// Writes a crash-slot image (`crate::crash_harvest::capture`) to the crash extent on the
/// store's disk: `slot_offset_blocks` 4 KiB blocks in, then flushed. Polled, lock-free and
/// terminal: call it with interrupts off and every other core parked. False when no extent was
/// published or the device did not take the write.
pub fn fatal_flush_crash_slot(slot_offset_blocks: u64, data: &[u8]) -> bool {
    if virtio_blk::crash_extent_published() {
        return virtio_blk::fatal_write_crash_slot(slot_offset_blocks, data);
    }
    nvme::crash_extent_published() && nvme::fatal_write_crash_slot(slot_offset_blocks, data)
}

/// One VirtIO-MMIO register block, mapped uncached.
#[derive(Clone, Copy)]
pub struct VirtioMmio {
    base: u64,
}

impl VirtioMmio {
    /// The register block of the first device of kind `device_id` in `BootInfo`, with its
    /// interrupt line.
    fn find(bi: &BootInfo, device_id: u32) -> Result<(Self, u32), HalError> {
        let desc = bi.virtio_device(device_id).ok_or(HalError::NotFound)?;
        let base = vmm::map_mmio(desc.phys_base, VIRTIO_MMIO_SLOT_LEN as usize, PageFlags::CACHE_UC)?;
        Ok((Self { base }, desc.gsi))
    }

    const fn at(base: u64) -> Self {
        Self { base }
    }
}

impl MmioBus for VirtioMmio {
    fn read32(&self, offset: u64) -> u32 {
        unsafe { ((self.base + offset) as *const u32).read_volatile() }
    }
    fn write32(&self, offset: u64, value: u32) {
        unsafe { ((self.base + offset) as *mut u32).write_volatile(value) }
    }
    fn read_config8(&self, offset: u64) -> u8 {
        unsafe { ((self.base + reg::CONFIG + offset) as *const u8).read_volatile() }
    }
}

/// Routes interrupt line `gsi` to `handler` on the boot core and unmasks it.
fn hook_irq(gsi: u32, handler: fn()) -> Result<(), HalError> {
    if !idt::register_irq(gsi, handler) {
        return Err(HalError::AlreadyMapped);
    }
    PlatformIrqController.enable(gsi);
    Ok(())
}

/// The VirtIO devices attached by contract (`crate::drv`), validated together: a machine
/// description that gives two of them one register window or one interrupt line starts neither.
fn virtio_contracts(bi: &BootInfo) -> bool {
    let found = [
        (virtio_blk::DEVICE, VIRTIO_ID_BLK, virtio_blk::SERVICE_NS),
        (virtio_input::DEVICE, VIRTIO_ID_INPUT, virtio_input::SERVICE_NS),
    ]
    .map(|(id, kind, service_ns)| bi.virtio_device(kind).map(|d| (id, d.phys_base, d.gsi, service_ns)));
    let mmio = found.map(|f| [MmioRegion {
        base: f.map_or(0, |f| f.1), len: VIRTIO_MMIO_SLOT_LEN as u64, width: AccessWidth::Bits32, sharing: Sharing::Exclusive,
    }]);
    // The IOAPIC routes lines without a firmware override edge-triggered, active high.
    let irqs = found.map(|f| [IrqSpec { controller: 0, source: f.map_or(0, |f| f.2), trigger: Trigger::Edge, sharing: Sharing::Exclusive }]);
    let mut descs = [0, 1].map(|i| DeviceDesc {
        id: found[i].map_or(virtio_blk::DEVICE, |f| f.0),
        parent: None,
        mmio: &mmio[i],
        irqs: &irqs[i],
        dma: Some(crate::drv::dma::IDENTITY_WINDOW),
        power: &[crate::drv::power::PLATFORM],
        progress: ProgressContract::Interrupt { irq: 0, max_service_ns: found[i].map_or(1, |f| f.3) },
    });
    let mut n = 0;
    for i in 0..found.len() {
        if found[i].is_some() {
            descs.swap(n, i);
            n += 1;
        }
    }
    n == 0 || crate::drv::plan::<2>("virtio", &descs[..n]).is_some()
}

fn print_mac(name: &str, mac: [u8; 6]) {
    kprintln!("[{}] {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", name, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
}

/// Brings up the devices `BootInfo` lists and the ones on the PCIe bus. A missing device is not
/// an error: the kernel runs with what the machine has. The NIC is started only on a machine
/// without a VirtIO network device, and the one that came up is the kernel's network device
/// from here on (`net`).
pub fn init(bi: &BootInfo) {
    crate::arch::x86_64::iommu::init(bi);
    pci::init(bi);
    // Cover the optional device probes as well as the resident image.
    if bi.net.watchdog_secs() != 0 {
        crate::arch::x86_64::watchdog::system_arm(bi.net.watchdog_secs());
    }
    #[cfg(feature = "gb202-host-rehearsal")]
    gb202_host::run(&bi.fb);
    match tpm2::init(bi) {
        Ok(()) => kprintln!("[tpm2] CRB ready"),
        Err(HalError::NotFound | HalError::Unsupported) => {}
        Err(e) => kprintln!("[tpm2] not started: {:?}", e),
    }
    if !crate::mm::dma::usable() {
        // Every driver below gives its device physical addresses to read and write. With an
        // IOMMU translating them, none may start: the kernel runs on its console and RAM disk.
        kprintln!("[dev] an IOMMU keeps translating device addresses: no device driver is started");
        net::select(net::NONE);
        return;
    }
    let contracted = virtio_contracts(bi);
    match if contracted { virtio_blk::init(bi) } else { Err(HalError::NotFound) } {
        Ok(blocks) => kprintln!("[virtio-blk] {} MiB in {} blocks of 4 KiB", blocks >> 8, blocks),
        Err(HalError::NotFound) => {}
        Err(e) => kprintln!("[virtio-blk] not started: {:?}", e),
    }
    let mut net_device = net::NONE;
    match virtio_net::init(bi) {
        Ok(mac) => {
            print_mac("virtio-net", mac);
            net_device = net::VIRTIO;
        }
        Err(HalError::NotFound) => {}
        Err(e) => kprintln!("[virtio-net] not started: {:?}", e),
    }
    match if contracted { virtio_input::init(bi) } else { Err(HalError::NotFound) } {
        Ok(()) => kprintln!("[virtio-input] up"),
        Err(HalError::NotFound) => {}
        Err(e) => kprintln!("[virtio-input] not started: {:?}", e),
    }
    match virtio_gpu::init() {
        Ok(d) => kprintln!("[virtio-gpu] display {}x{}{}", d.width, d.height, if d.enabled { "" } else { " (off)" }),
        Err(HalError::NotFound) => {}
        Err(e) => kprintln!("[virtio-gpu] not started: {:?}", e),
    }
    if !cfg!(feature = "loader-store") {
        match nvme::init() {
            Ok(s) => kprintln!("[nvme] {} namespaces, {} MiB, {}", s.namespaces, s.blocks_4k >> 8, if s.writable { "writable" } else { "read-only" }),
            Err(HalError::NotFound) => {}
            Err(e) => kprintln!("[nvme] not started: {:?}", e),
        }
    }
    if net_device == net::NONE {
        match r8125::init() {
            Ok(mac) => {
                print_mac("r8125", mac);
                net_device = net::R8125;
            }
            Err(HalError::NotFound) => {}
            Err(e) => kprintln!("[r8125] not started: {:?}", e),
        }
    }
    if net_device == net::NONE {
        match intel_nic::init() {
            Ok(mac) => {
                print_mac("intel-nic", mac);
                net_device = net::INTEL;
            }
            Err(HalError::NotFound) => {}
            Err(e) => kprintln!("[intel-nic] not started: {:?}", e),
        }
    }
    // Without a NIC the network goes to a USB Ethernet adapter, whenever one is plugged in.
    net::select(if net_device == net::NONE { net::USB_ETH } else { net_device });
    if cfg!(feature = "ethernet-recovery") {
        kprintln!("[maintenance] PCI Ethernet recovery, USB deferred until next kernel");
        return;
    }
    match xhci::init() {
        Ok(controllers) => kprintln!("[xhci] {} controllers started", controllers),
        Err(HalError::NotFound) => {}
        Err(e) => kprintln!("[xhci] not started: {:?}", e),
    }
}

/// Stops every device from touching memory or raising interrupts. A kexec calls this before it
/// hands the machine on: the next kernel reuses the frames these devices were given. The PCIe
/// drivers stop their own devices first (the SSD with a clean shutdown), then the VirtIO
/// devices are reset, and last every claimed PCIe function loses bus mastering.
pub fn quiesce() {
    xhci::quiesce();
    intel_nic::quiesce();
    r8125::quiesce();
    nvme::quiesce();
    virtio_input::quiesce();
    virtio_net::quiesce();
    virtio_blk::quiesce();
    pci::quiesce();
}
