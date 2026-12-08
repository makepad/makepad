//! The RK3399's USB host: the DWC3 controllers (`rk3399_net_usb::dwc3_xhci`) in host mode,
//! driven by `makepad_os_core::xhci` with the USB class drivers (`makepad_os_usb_class`) on
//! top. The front USB-A socket is on the host controller at `fe900000`; the OTG controller at
//! `fe800000` is brought up as a host too when the device tree puts it in host mode.
//!
//! `init` runs once Ethernet serves (`ota_safe::start_usb_after_net`) and only with the bootarg
//! `mkp_usb=1`, until a live readback confirms the USB3 clock gates and power domain. It starts one kernel thread
//! per controller, pinned off core 0 (the maintenance responder's); the thread readies clocks,
//! `PD_USB3`, bus idle and reset (`usb3_prepare_and_reachable`, failing closed without one access
//! to the controller), then does the bring-up (core reset, xHCI start, about 250 ms of waits)
//! and pumps the controller. The controllers' interrupts are not routed: the thread looks
//! at the event ring every `IDLE_NS`, and every `POLL_NS` while a class device has work
//! (streams, polled endpoints, jobs from the PAL). A PAL call that queues a job wakes it at
//! once through `WAKE`. Keyboards, mice and the full HID parser feed the board's input ring.
//!
//! Cost: idle, one wake per `IDLE_NS` per controller with a few register reads; busy, as the
//! class drivers' synchronous transfers need (about 1 ms per polled endpoint without data).
//!
//! `quiesce` is for a kexec: with the other cores parked it halts and resets every controller
//! that was started, by its registers alone, so none writes memory the next kernel owns.

use super::dho900_hw::{push_input_event, KernelClock, KernelMmio};
use super::rk3399_boot::{soc_mmio, PMU_LOCK};
use super::{mm_heap, mmu, sched_arm64, timer};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::abi::VirtioInputEvent;
use makepad_os_core::drv::{DmaAlloc, DmaMem};
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hal::HalError;
use makepad_os_rk3399_soc::pmu;
use makepad_os_usb_class::{ControllerCaps, KernelUsbHost, Platform, POLL_NS};
use rk3399_net_usb::dwc3_xhci::{Dwc3, USB3_HOST_BASE, USB3_OTG_BASE};

/// The longest sleep between two looks at a controller's event ring (keyboard latency).
const IDLE_NS: u64 = 4_000_000;
/// What a pump may hand the input ring at once; the ring drops its oldest when full.
const INPUT_ROOM: usize = 256;
/// The bootarg that lets the controllers be brought up at all.
const USB_BOOTARG: &str = "mkp_usb=1";

/// The controllers, by bit: 0 the host controller, 1 the OTG controller.
const BASES: [(u64, &str); 2] = [(USB3_HOST_BASE, "fe900000"), (USB3_OTG_BASE, "fe800000")];

/// Which controllers were touched: those `quiesce` halts.
static STARTED: AtomicU32 = AtomicU32::new(0);
/// Set by `quiesce`: the threads stop without touching their controller again.
static STOP: AtomicBool = AtomicBool::new(false);
/// The threads sleep on this word; class-device jobs from the PAL bump it and wake them.
static WAKE: AtomicU32 = AtomicU32::new(0);

/// What the USB class drivers need of the arm64 kernel: the clock and the futex.
pub struct Arm64UsbPlatform;

impl Platform for Arm64UsbPlatform {
    fn now_ns() -> u64 {
        timer::monotonic_ns()
    }
    fn wait(word: &AtomicU32, seen: u32, timeout_ns: Option<u64>) {
        let timeout = timeout_ns.map_or(-1, |ns| i64::try_from(ns).unwrap_or(i64::MAX));
        sched_arm64::futex_wait(word.as_ptr(), seen, timeout);
    }
    fn wake(word: &AtomicU32) {
        sched_arm64::futex_wake(word.as_ptr(), u32::MAX);
    }
}

/// A DMA buffer below 4 GiB, mapped Normal non-cacheable: the controller and the CPU see the
/// same bytes without cache maintenance; the barriers order them against the doorbells.
pub struct UsbDmaBuf {
    va: u64,
    pa: u64,
    len: usize,
    order: usize,
}

impl DmaMem for UsbDmaBuf {
    fn bus(&self) -> u64 {
        self.pa
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        if off.checked_add(dst.len()).is_none_or(|end| end > self.len) {
            return;
        }
        dsb();
        // Safety: inside the buffer, checked above.
        unsafe { core::ptr::copy_nonoverlapping((self.va + off as u64) as *const u8, dst.as_mut_ptr(), dst.len()) };
    }
    fn write(&self, off: usize, src: &[u8]) {
        if off.checked_add(src.len()).is_none_or(|end| end > self.len) {
            return;
        }
        // Safety: inside the buffer, checked above.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), (self.va + off as u64) as *mut u8, src.len()) };
        dsb();
    }
    fn r32(&self, off: usize) -> u32 {
        if off.checked_add(4).is_none_or(|end| end > self.len) {
            return 0;
        }
        // Safety: inside the buffer; the driver keeps its words aligned.
        unsafe { ((self.va + off as u64) as *const u32).read_volatile() }
    }
    fn w32(&self, off: usize, v: u32) {
        if off.checked_add(4).is_none_or(|end| end > self.len) {
            return;
        }
        // Safety: as `r32`.
        unsafe { ((self.va + off as u64) as *mut u32).write_volatile(v) };
        dsb();
    }
    fn r64(&self, off: usize) -> u64 {
        if off.checked_add(8).is_none_or(|end| end > self.len) {
            return 0;
        }
        // Safety: as `r32`.
        unsafe { ((self.va + off as u64) as *const u64).read_volatile() }
    }
    fn w64(&self, off: usize, v: u64) {
        if off.checked_add(8).is_none_or(|end| end > self.len) {
            return;
        }
        // Safety: as `r32`.
        unsafe { ((self.va + off as u64) as *mut u64).write_volatile(v) };
        dsb();
    }
}

fn dsb() {
    // Safety: a barrier only.
    unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// Every DWC3 buffer comes from the low 4 GiB: the RK3399's USB masters have 32-bit addresses.
pub struct UsbDma;

impl DmaAlloc for UsbDma {
    type Buf = UsbDmaBuf;
    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<UsbDmaBuf, HalError> {
        let order = mm_heap::order_for(bytes.max(1), 4096);
        let len = 4096usize << order;
        let pa = mm_heap::alloc_frames_below(order, 1 << 32).ok_or(HalError::OutOfMemory)?;
        let Ok(va) = mmu::map_dma_nc(pa, len as u64) else {
            mm_heap::free_frames(pa, order);
            return Err(HalError::OutOfMemory);
        };
        // Safety: a fresh mapping of frames nobody else holds.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, len) };
        dsb();
        Ok(UsbDmaBuf { va, pa, len, order })
    }
    fn free(&mut self, buf: UsbDmaBuf) {
        mmu::unmap_dma_nc(buf.va, buf.len as u64);
        mm_heap::free_frames(buf.pa, buf.order);
    }
}

/// Starts a thread, off core 0, for each DWC3 controller the device tree enables as a host,
/// when the bootargs carry `mkp_usb=1`.
pub fn init(dtb: &DtbView) {
    if !dtb.chosen_bootargs().is_some_and(|a| a.split_ascii_whitespace().any(|t| t == USB_BOOTARG)) {
        kprintln!("[usb] deferred (pass {} after verifying live CRU gates)", USB_BOOTARG);
        return;
    }
    let Some(core) = sched_arm64::off_boot_core() else {
        kprintln!("[usb] no OS core besides core 0: not started");
        return;
    };
    for (bit, &(base, unit)) in BASES.iter().enumerate() {
        let node = dtb
            .find_node(|n| n.unit_addr == unit && n.is_compatible("snps,dwc3"))
            .or_else(|| dtb.find_node(|n| n.unit_addr == unit && n.is_compatible("rockchip,rk3399-dwc3")));
        let Some(node) = node else { continue };
        if !node.is_enabled() {
            continue;
        }
        // The host controller is a host whatever it says; the OTG one only when told so.
        let mode = node.prop("dr_mode").and_then(|p| p.as_str());
        if base == USB3_OTG_BASE && mode != Some("host") {
            continue;
        }
        if sched_arm64::spawn_kernel_thread(run, bit as *mut u8, Some(core)).is_none() {
            kprintln!("[usb] no thread for the controller at {:#x}", base);
        }
    }
}

/// Halts and resets every controller that was started, by its registers: for a kexec, with
/// the other cores parked. False when one did not confirm it; the caller resets the machine.
pub fn quiesce() -> bool {
    STOP.store(true, Ordering::Release);
    let started = STARTED.load(Ordering::Acquire);
    BASES
        .iter()
        .enumerate()
        .filter(|&(bit, _)| started & (1 << bit) != 0)
        .fold(true, |ok, (_, &(base, _))| Dwc3::<KernelMmio>::quiesce_mmio(&KernelMmio::new(base), &KernelClock) && ok)
}

/// Clocks, `PD_USB3`, bus idle and AXI reset of controller `bit` readied and read back (PMU
/// changes under `PMU_LOCK`). False, with no access to the controller made, when one did not take.
fn usb3_prepare_and_reachable(bit: usize) -> bool {
    pmu::usb3_prepare_and_reachable(&soc_mmio(), &PMU_LOCK, bit)
}

extern "C" fn run(arg: *mut u8) {
    let _kernel = sched_arm64::critical_section();
    let bit = arg as usize;
    let Some(&(base, _)) = BASES.get(bit) else { return };
    if !usb3_prepare_and_reachable(bit) {
        kprintln!("[usb] PD_USB3 unreachable for the controller at {:#x}: left untouched", base);
        return;
    }
    STARTED.fetch_or(1 << bit, Ordering::AcqRel);
    if STOP.load(Ordering::Acquire) {
        return;
    }
    let mut dwc = Dwc3::new(KernelMmio::new(base));
    let info = match dwc.init_host(&KernelClock) {
        Ok(info) => info,
        Err(e) => {
            kprintln!("[usb] DWC3 at {:#x} did not come up as a host: {:?}", base, e);
            return;
        }
    };
    let mut dma = UsbDma;
    let mut ctl = match dwc.into_xhci(&mut dma, &KernelClock) {
        Ok(ctl) => Box::new(ctl),
        Err(e) => {
            kprintln!("[usb] xHCI at {:#x} did not start: {:?}", base, e);
            let _ = Dwc3::<KernelMmio>::quiesce_mmio(&KernelMmio::new(base), &KernelClock);
            return;
        }
    };
    kprintln!(
        "[usb] DWC3 {:#x} at {:#x}: xHCI {:#x}, {} ports, {} slots",
        info.release,
        base,
        info.hci_version,
        info.max_ports,
        info.max_slots
    );
    let push = &mut |event: VirtioInputEvent| push_input_event(event);
    let mut host = KernelUsbHost::<Arm64UsbPlatform>::new(bit as u8, &WAKE);
    while ctl.is_running() {
        let seq = WAKE.load(Ordering::Acquire);
        if STOP.load(Ordering::Acquire) {
            return; // the machine is being handed on; `quiesce` halts the controller
        }
        loop {
            ctl.set_input_room(INPUT_ROOM);
            if !ctl.pump_with(&mut dma, &KernelClock, &mut *push, &mut host) {
                break;
            }
        }
        let busy = {
            let mut caps = ControllerCaps { ctl: &mut ctl, dma: &mut dma, clock: &KernelClock, input: &mut *push };
            host.service(&mut caps, &mut |event| push_input_event(event), INPUT_ROOM)
        };
        Arm64UsbPlatform::wait(&WAKE, seq, Some(if busy { POLL_NS } else { IDLE_NS }));
    }
    // The controller stopped by itself: every class device goes, its waiters answered with
    // ENODEV, and what its keyboards held down goes out as releases.
    let quiet = ctl.is_quiet() || ctl.halt_with(&KernelClock, &mut host);
    host.detach_all();
    while (ctl.owes_releases() || host.owes_releases()) && !STOP.load(Ordering::Acquire) {
        ctl.set_input_room(INPUT_ROOM);
        ctl.pump(&mut dma, &KernelClock, &mut *push);
        let mut caps = ControllerCaps { ctl: &mut ctl, dma: &mut dma, clock: &KernelClock, input: &mut *push };
        host.service(&mut caps, &mut |event| push_input_event(event), INPUT_ROOM);
    }
    if !quiet {
        kprintln!("[usb] controller at {:#x} did not confirm its halt: its DMA buffers are kept", base);
    }
    (*ctl).free(&mut dma, quiet);
    kprintln!("[usb] controller at {:#x} is out of use", base);
}
