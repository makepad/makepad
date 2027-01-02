//! Synchronous discovery before the resident image is published. Drivers
//! receive the translated device tree and can bind to the shared PAL rings.
use super::{property, rp1, sdhci, Reply, Tag};
use crate::arch::arm64::{boot_prof, mmu, raw_net, sched_arm64};
use makepad_os_core::{abi::{PciDeviceDesc, VirtioInputEvent}, arm64::PteFlags, dtb::DtbView, hal::HalError};

pub trait Devices: Sync {
    fn poll_input(&self, events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64;
    fn pci_count(&self) -> u32;
    fn pci_info(&self, index: u32) -> Option<PciDeviceDesc>;
    fn read_config(&self, index: u32, offset: u16) -> Option<u32>;
    fn write_config(&self, index: u32, offset: u16, value: u32) -> bool;
    fn map_bar(&self, index: u32, bar: u8) -> Option<(u64, u64)>;
    fn wait_ready(&self);
    fn release(&self);
}

/// `link`: the Ethernet link came up at, changed to, or went down to (0) this many Mbit/s.
type Probe = fn(dtb: &DtbView, attach: fn([u8; 6]), transmit: fn(&mut [u8]) -> Option<usize>,
    receive: fn(&[u8]) -> bool, link: fn(u32)) -> Option<&'static dyn Devices>;
type GpuProbe = fn(dtb: &DtbView, set_clock_hz: fn(u32) -> Option<u32>,
    vc_memory: fn(u32) -> Option<(u32, u32)>);
struct Driver<P> {
    probe: P,
    // Acknowledge the device before returning true. Must be IRQ-safe.
    interrupt: fn(u32) -> bool,
}
const RP1: Option<Driver<Probe>> = Some(Driver { probe: rp1::probe, interrupt: rp1::handle_irq });
const V3D: Option<Driver<GpuProbe>> = None;

static DEVICES: makepad_os_core::sync::IrqSpinLock<Option<&'static dyn Devices>, crate::arch::arm64::Arm64> =
    makepad_os_core::sync::IrqSpinLock::new(None);

pub fn init(dtb: &DtbView) -> Result<(), HalError> {
    if let Some(Driver { probe, .. }) = RP1 {
        // Map the firmware window only. The driver checks link, BAR and DMA
        // translations before touching a device or publishing its operations.
        let pa = 0x1f_0000_0000;
        mmu::map_range(mmu::mmio_va(pa), pa, 4 << 20, PteFlags::DeviceMmio)?;
        let devices = probe(dtb, raw_net::init_raw_bridge, raw_net::pop_raw_tx, raw_net::push_raw_rx, raw_net::set_link_mbps);
        *DEVICES.lock() = devices;
    }
    if let Some(Driver { probe, .. }) = V3D {
        probe(dtb, |hz| property(Tag::SetClockRate { id: 5, hz })?.value(),
            |id| match property(Tag::VcMemory(id))? {
                Reply::Memory { base, size } => Some((base, size)),
                _ => None,
            });
    }
    Ok(())
}

pub fn handle_irq(id: u32) -> bool {
    sdhci::handle_irq(id) || RP1.is_some_and(|d| (d.interrupt)(id)) || V3D.is_some_and(|d| (d.interrupt)(id))
}

fn devices() -> Option<&'static dyn Devices> { *DEVICES.lock() }

pub fn poll_input_events(events: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
    sched_arm64::yield_if_requested();
    devices().map_or(0, |d| d.poll_input(events, timeout_ns))
}
pub fn pci_device_count() -> u32 { devices().map_or(0, Devices::pci_count) }
pub fn pci_device_info(i: u32) -> Option<PciDeviceDesc> { devices()?.pci_info(i) }
pub fn pci_config_read32(i: u32, off: u16) -> Option<u32> { devices()?.read_config(i, off) }
pub fn pci_config_write32(i: u32, off: u16, val: u32) -> bool { devices().is_some_and(|d| d.write_config(i, off, val)) }
pub fn pci_map_bar(i: u32, bar: u8) -> Option<(u64, u64)> { devices()?.map_bar(i, bar) }
pub fn wait_ready() {
    if let Some(d) = devices() { d.wait_ready(); }
    boot_prof::mark(boot_prof::Mark::UsbWaitDone);
}
pub fn release_to_userspace() {
    if let Some(d) = devices() { d.release(); }
}
