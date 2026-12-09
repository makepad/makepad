//! The RK3399's USB host: the DWC3 controllers (`rk3399_net_usb::dwc3_xhci`) in host mode,
//! driven by `makepad_os_core::xhci` with the USB class drivers (`makepad_os_usb_class`) on
//! top. The front USB-A socket is on the host controller at `fe900000`; the OTG controller at
//! `fe800000` is brought up as a host too when the device tree puts it in host mode.
//!
//! Boot probes the front port for the store and the later Ethernet-start path launches any
//! remaining host. The bootarg `mkp_usb=0` disables both. Each controller has one kernel thread
//! pinned off core 0 (the maintenance responder's); the thread readies clocks,
//! `PD_USB3`, bus idle and reset (`usb3_prepare`, failing closed without one access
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
use super::{mm_heap, mmu, sched_arm64, timer};
use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::abi::{UsbBlkDeviceInfo, UsbDeviceSummary, VirtioInputEvent, USB_BOUND_MSC};
use makepad_os_core::drv::{DmaAlloc, DmaMem, Mmio};
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hal::HalError;
use makepad_os_rk3399_soc::{cru_grf::{CRU_BASE, CRU_CLKGATE_CON0, CRU_SOFTRST_CON0, GRF_BASE, PMU_BASE}, mmio::MmioSpace, pmu::{self, Usb3PhyMode}};
use makepad_os_usb_class::{ControllerCaps, KernelUsbHost, Platform, POLL_NS};
use rk3399_net_usb::dwc3_xhci::{Dwc3, HostInitOptions, UsbError, USB3_HOST_BASE, USB3_OTG_BASE};

/// The longest sleep between two looks at a controller's event ring (keyboard latency).
const IDLE_NS: u64 = 4_000_000;
/// What a pump may hand the input ring at once; the ring drops its oldest when full.
const INPUT_ROOM: usize = 256;
const PENDING: u32 = 0;
const CONNECTED: u32 = 1;
const NO_DEVICE: u32 = 2;
const FAILED: u32 = 3;
static FRONT_PROBE_STATE: AtomicU32 = AtomicU32::new(PENDING);
static LAUNCHED: AtomicU32 = AtomicU32::new(0);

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
    fn assert_lock_context() {
        assert_eq!(sched_arm64::thread_is_rt(), 0, "Hard-RT violation: acquired UsbMutex on RT core");
    }
    fn now_ns() -> u64 {
        timer::monotonic_ns()
    }
    fn wait(word: &AtomicU32, seen: u32, timeout_ns: Option<u64>) {
        if sched_arm64::thread_current() == 0 {
            let deadline = timer::monotonic_ns().saturating_add(timeout_ns.unwrap_or(100_000).min(100_000));
            while word.load(Ordering::Acquire) == seen && timer::monotonic_ns() < deadline {
                core::hint::spin_loop();
            }
            return;
        }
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

fn has_arg(dtb: &DtbView, token: &str) -> bool {
    dtb.chosen_bootargs().is_some_and(|args| args.split_ascii_whitespace().any(|arg| arg == token))
}

fn usb_disabled(dtb: &DtbView) -> bool { has_arg(dtb, "mkp_usb=0") }

/// Read only PMU, CRU, GRF and device-tree state, even when controller probing is disabled.
pub fn log_usb_diag(dtb: &DtbView) {
    let io = super::rk3399_boot::soc_mmio();
    kprintln!("[usb] PMU PWRDN_ST={:#x} BUS_IDLE_ST={:#x} BUS_IDLE_ACK={:#x}",
        io.read32(PMU_BASE + pmu::PMU_PWRDN_ST), io.read32(PMU_BASE + pmu::PMU_BUS_IDLE_ST), io.read32(PMU_BASE + pmu::PMU_BUS_IDLE_ACK));
    for n in [6, 12, 13, 30] {
        kprintln!("[usb] CRU CLKGATE_CON{}={:#x}", n, io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * n));
    }
    for n in [9, 16, 18, 20] {
        kprintln!("[usb] CRU SOFTRST_CON{}={:#x}", n, io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * n));
    }
    for n in 0..4 {
        kprintln!("[usb] GRF USB20_PHY1_CON{}={:#x}", n, io.read32(GRF_BASE + pmu::GRF_USB20_PHY1_CON0 + 4 * n));
    }
    kprintln!("[usb] GRF USB3OTG1_CON0={:#x} USB3OTG1_CON1={:#x} USB3PHY1_CON0={:#x} USB3PHY1_STATUS1={:#x} tcphy1_pipe_ready={}",
        io.read32(GRF_BASE + 0x2440), io.read32(GRF_BASE + pmu::GRF_USB3OTG1_CON1),
        io.read32(GRF_BASE + pmu::GRF_USB3PHY1_CON0), io.read32(GRF_BASE + pmu::GRF_USB3PHY1_STATUS1), pmu::tcphy1_pipe_ready(&io));
    if let Some(node) = dtb.top_level("vcc5v0-host-regulator") {
        kprintln!("[usb] vcc5v0-host-regulator enabled={} fixed={} always-on={} boot-on={} gpio={}",
            node.is_enabled(), node.is_compatible("regulator-fixed"), node.prop("regulator-always-on").is_some(),
            node.prop("regulator-boot-on").is_some(), node.prop("gpio").is_some());
    } else { kprintln!("[usb] vcc5v0-host-regulator absent"); }
    if let Some(node) = host_node(dtb, "fe900000") {
        kprintln!("[usb] usb@fe900000 enabled={} reg={:?} dr_mode={:?} maximum-speed={:?} dis_u2_susphy={}",
            node.is_enabled(), node.reg(0), node.prop("dr_mode").and_then(|p| p.as_str()),
            node.prop("maximum-speed").and_then(|p| p.as_str()), node.prop("snps,dis_u2_susphy_quirk").is_some());
    } else { kprintln!("[usb] usb@fe900000 absent"); }
}

fn log_usb3_state(tag: &str, bit: usize, mode: Option<Usb3PhyMode>) {
    let mode_str = match mode {
        Some(Usb3PhyMode::SuperSpeed) => "superspeed",
        Some(Usb3PhyMode::Usb2Fallback) => "usb2",
        None => "unknown",
    };
    let io = super::rk3399_boot::soc_mmio();
    let gate = |n: u64| io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 4 * n);
    let reset = |n: u64| io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 4 * n);
    let grf = |reg| io.read32(GRF_BASE + reg);
    kprintln!("[usb] host{} {} ({}): pwrdn={:#x} idle={:#x} g6={:#x} g12={:#x} g30={:#x} r9={:#x} r18={:#x} r20={:#x} u2={:#x} u3phy={:#x} u3otg={:#x} pipe={:#x}",
        bit, tag, mode_str, io.read32(PMU_BASE + pmu::PMU_PWRDN_ST), pmu::bus_idle(&io),
        gate(6), gate(12), gate(30), reset(9), reset(18), reset(20), grf(pmu::GRF_USB20_PHY1_CON0),
        grf(pmu::GRF_USB3PHY1_CON0), grf(pmu::GRF_USB3OTG1_CON1), grf(pmu::GRF_USB3PHY1_STATUS1));
}

fn host_node<'a>(dtb: &DtbView<'a>, unit: &str) -> Option<makepad_os_core::dtb::DtbNode<'a>> {
    dtb.find_node(|n| n.unit_addr == unit && n.is_compatible("snps,dwc3"))
        .or_else(|| dtb.find_node(|n| n.unit_addr == unit && n.is_compatible("rockchip,rk3399-dwc3")))
}

fn launch(dtb: &DtbView, bit: usize) -> bool {
    let (base, unit) = BASES[bit];
    let Some(node) = host_node(dtb, unit) else { return false };
    if !node.is_enabled() || (base == USB3_OTG_BASE && node.prop("dr_mode").and_then(|p| p.as_str()) != Some("host")) {
        return false;
    }
    let Some(core) = sched_arm64::off_boot_core() else { return false };
    if LAUNCHED.fetch_or(1 << bit, Ordering::AcqRel) & (1 << bit) == 0
        && sched_arm64::spawn_kernel_thread(run, bit as *mut u8, Some(core)).is_none() {
        LAUNCHED.fetch_and(!(1 << bit), Ordering::Release);
        kprintln!("[usb] no thread for the controller at {:#x}", base);
        return false;
    }
    true
}

pub fn start_front_host_and_wait_msc(dtb: &DtbView, budget_ms: u64) -> Vec<UsbBlkDeviceInfo> {
    if launch_front_host(dtb) { wait_front_msc(budget_ms) } else { Vec::new() }
}

pub fn launch_front_host(dtb: &DtbView) -> bool {
    if has_arg(dtb, "mkp_usb_diag=1") { log_usb_diag(dtb); }
    if usb_disabled(dtb) {
        kprintln!("[usb] disabled by mkp_usb=0");
        return false;
    }
    launch(dtb, 0)
}

pub fn wait_front_msc(budget_ms: u64) -> Vec<UsbBlkDeviceInfo> {
    use makepad_os_usb_class::registry::{blk_list, device_list};
    let deadline = timer::monotonic_ns().saturating_add(budget_ms.saturating_mul(1_000_000));
    let mut blocks = Vec::new();
    let mut devices = Vec::new();
    let found = loop {
        match FRONT_PROBE_STATE.load(Ordering::Acquire) {
            FAILED | NO_DEVICE => break Vec::new(),
            CONNECTED => {
                let n = blk_list::<Arm64UsbPlatform>(&mut blocks);
                if n > blocks.len() { blocks.resize(n, UsbBlkDeviceInfo::default()); }
                let m = device_list::<Arm64UsbPlatform>(&mut devices);
                if m > devices.len() { devices.resize(m, UsbDeviceSummary::default()); }
                if n > 0 {
                    let count = blk_list::<Arm64UsbPlatform>(&mut blocks);
                    let summaries = device_list::<Arm64UsbPlatform>(&mut devices);
                    if count <= blocks.len() && summaries <= devices.len() {
                        blocks.truncate(count);
                        blocks.retain(|b| devices[..summaries].iter().any(|d|
                            d.dev_id == b.dev_id && d.controller == 0 && d.bound & USB_BOUND_MSC != 0));
                        if !blocks.is_empty() { break blocks; }
                    }
                }
            }
            _ => {}
        }
        if timer::monotonic_ns() >= deadline { break Vec::new(); }
        timer::delay_us(5_000);
    };
    super::boot_prof::mark(super::boot_prof::Mark::UsbWaitDone);
    found
}

/// Start the remaining enabled hosts after the network comes up.
pub fn init(dtb: &DtbView) {
    if usb_disabled(dtb) { return; }
    for bit in 0..BASES.len() { launch(dtb, bit); }
}

/// Halts and resets every controller that was started, by its registers: for a kexec, with
/// the other cores parked. False when one did not confirm it; the caller resets the machine.
pub fn quiesce() -> bool {
    STOP.store(true, Ordering::Release);
    let started = STARTED.load(Ordering::Acquire);
    let io = super::rk3399_boot::soc_mmio();
    BASES
        .iter()
        .enumerate()
        .filter(|&(bit, _)| started & (1 << bit) != 0)
        .fold(true, |ok, (bit, &(base, _))| {
            // A parked worker may have left OTG1 in reset during the USB2 fallback pulse.
            (pmu::usb3_reachable(&io, bit)
                && Dwc3::<KernelMmio>::quiesce_mmio(&KernelMmio::new(base), &KernelClock)) && ok
        })
}

/// Runs the controller on its pinned worker thread.
extern "C" fn run(arg: *mut u8) {
    let bit = arg as usize;
    let Some(&(base, _)) = BASES.get(bit) else { return };
    let fail = || { if bit == 0 { FRONT_PROBE_STATE.store(FAILED, Ordering::Release); } };
    let Some(mode) = super::rk3399_boot::usb3_prepare(bit) else {
        fail();
        log_usb3_state("unreachable", bit, None);
        return;
    };
    if bit == 0 {
        log_usb3_state("ready", bit, Some(mode));
    }
    STARTED.fetch_or(1 << bit, Ordering::AcqRel);
    if STOP.load(Ordering::Acquire) {
        return;
    }
    let mut dwc = Dwc3::new(KernelMmio::new(base));
    let opts = HostInitOptions { keep_u3_susphy: mode == Usb3PhyMode::Usb2Fallback };
    let mut result = dwc.init_host_with(&KernelClock, opts);
    if let Err(e @ (UsbError::HaltTimeout | UsbError::ResetTimeout)) = result {
        if bit == 0 && mode == Usb3PhyMode::SuperSpeed {
            kprintln!("[usb] host0 superspeed init {:?}; falling back to usb2", e);
            if STOP.load(Ordering::Acquire) { return; }
            if pmu::usb3_force_usb2_fallback(&super::rk3399_boot::soc_mmio(), 0) {
                if STOP.load(Ordering::Acquire) { return; }
                result = dwc.init_host_with(&KernelClock, HostInitOptions { keep_u3_susphy: true });
            }
        }
    }
    let info = match result {
        Ok(info) => info,
        Err(e) => {
            fail();
            kprintln!("[usb] DWC3 at {:#x} did not come up as a host: {:?}", base, e);
            return;
        }
    };
    if bit == 0 {
        use rk3399_net_usb::dwc3_xhci::g;
        kprintln!("[usb] GSNPSID={:#x} GCTL={:#x} GUSB2PHYCFG={:#x} GUSB3PIPECTL={:#x}",
            info.snpsid, dwc.m.r32(g::GCTL), dwc.m.r32(g::GUSB2PHYCFG), dwc.m.r32(g::GUSB3PIPECTL));
        let deadline = timer::monotonic_ns().saturating_add(100_000_000);
        loop {
            let mut connected = false;
            for port in 0..info.max_ports {
                connected |= dwc.m.r32(dwc.portsc_reg(port)) & makepad_os_core::xhci::PORT_CCS != 0;
            }
            if connected || timer::monotonic_ns() >= deadline {
                for port in 0..info.max_ports {
                    kprintln!("[usb] port {} PORTSC={:#x}", port + 1, dwc.m.r32(dwc.portsc_reg(port)));
                }
                FRONT_PROBE_STATE.store(if connected { CONNECTED } else { NO_DEVICE }, Ordering::Release);
                break;
            }
            timer::delay_us(5_000);
        }
    }
    let mut dma = UsbDma;
    let mut ctl = match dwc.into_xhci(&mut dma, &KernelClock) {
        Ok(ctl) => Box::new(ctl),
        Err(e) => {
            fail();
            {
                kprintln!("[usb] xHCI at {:#x} did not start: {:?}", base, e);
            }
            let _ = Dwc3::<KernelMmio>::quiesce_mmio(&KernelMmio::new(base), &KernelClock);
            return;
        }
    };
    {
        kprintln!(
            "[usb] DWC3 {:#x} at {:#x}: xHCI {:#x}, {} ports, {} slots",
            info.release,
            base,
            info.hci_version,
            info.max_ports,
            info.max_slots
        );
    }
    let push = &mut |event: VirtioInputEvent| push_input_event(event);
    let mut host = KernelUsbHost::<Arm64UsbPlatform>::new(bit as u8, &WAKE);
    while ctl.is_running() {
        let seq = WAKE.load(Ordering::Acquire);
        if STOP.load(Ordering::Acquire) {
            return; // the machine is being handed on; `quiesce` halts the controller
        }
        let busy = {
            loop {
                ctl.set_input_room(INPUT_ROOM);
                if !ctl.pump_with(&mut dma, &KernelClock, &mut *push, &mut host) {
                    break;
                }
            }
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
