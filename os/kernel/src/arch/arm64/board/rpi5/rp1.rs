//! RP1 on the board: Ethernet and the two USB hosts of `makepad_os_rpi5_drivers` on the kernel's
//! memory, interrupts and threads. Contracts in docs/hw-specs/rpi5-rp1-io.md.
//!
//! Each device has one thread that owns its registers and rings. An interrupt only counts up
//! the word that thread sleeps on. RP1 latches the Ethernet interrupt, so it cannot fire again
//! before the thread has emptied the MAC and re-armed it. When a test message does not arrive
//! at boot, every device is polled.
//!
//! The board has no wake for a queued frame, so the Ethernet thread looks every `TX_NS`.
//!
//! This module needs `makepad-os-rpi5-drivers` as a dependency of `board-rpi5`. It joins the kernel
//! as `peripherals::RP1`.
use super::{peripherals::Devices, property, registers, Registers, Reply, Tag};
use crate::arch::arm64::{irq::{self, gic400::{Mip, MIP0}}, mm_heap, mmu, sched_arm64, timer, usb_platform::Arm64UsbPlatform, Arm64};
use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::{
    abi::{PciDeviceDesc, VirtioInputEvent}, drv::{Clock, DmaAlloc, DmaMem}, dtb::DtbView,
    hal::{HalError, IrqController}, lockdep::rank, safe_hw::poll_bounded, sync::RankedIrqSpinLock,
};
use makepad_os_rpi5_drivers::{
    bringup::Rp1, dma::Rp1Dma, gem_eth::{Config, Gem, NonCached}, msix::{Mode, Route, Rp1Msix},
    net::{Frames, NetService}, pcie::{Port, RootPort, Window, RC_LEN}, rp1::{Irq, APB_STRIDE, ETH},
    rp1_xhci::{self, Host},
};
use makepad_os_usb_class::{ControllerCaps, KernelUsbHost, Platform, POLL_NS};

/// The longest a frame waits to be sent, and to be received without interrupts.
const TX_NS: i64 = 1_000_000;
/// Between two looks at an idle USB host: without interrupts, and as a safety net with them.
const USB_POLL_NS: u64 = 4_000_000;
const USB_IDLE_NS: u64 = 100_000_000;
const INPUT_CAP: usize = 256;
const HOSTS: [Host; 2] = [Host::UsbH0, Host::UsbH1];

static ETH_EVENTS: AtomicU32 = AtomicU32::new(0);
static USB_EVENTS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

fn irqs() -> impl Iterator<Item = Irq> {
    HOSTS.into_iter().flat_map(Host::irqs).chain([Irq::Eth])
}

/// The word the thread behind an interrupt sleeps on.
fn events(intid: u32) -> Option<&'static AtomicU32> {
    match Route::MIP0.source(intid)? {
        Irq::Eth => Some(&ETH_EVENTS),
        irq => Some(&USB_EVENTS[Host::of(irq)? as usize]),
    }
}

pub fn handle_irq(intid: u32) -> bool {
    let Some(events) = events(intid) else { return false };
    events.fetch_add(1, Ordering::Release);
    sched_arm64::futex_wake(events.as_ptr(), 1);
    true
}

struct KernelClock;

impl Clock for KernelClock {
    fn now_ns(&self) -> u64 { timer::monotonic_ns() }
    fn wait(&self, ns: u64) { timer::delay_us(ns.div_ceil(1000)); }
}

/// Zeroed Normal-NC frames. `bus` is the CPU address, which the drivers translate for RP1.
struct DmaPages { va: u64, pa: u64, order: usize }

impl DmaPages {
    fn at(&self, off: usize, len: usize) -> Option<*mut u8> {
        // SAFETY: orders the access after earlier ones to registers and other buffers.
        unsafe { core::arch::asm!("dmb osh", options(nostack, preserves_flags)) };
        off.checked_add(len).filter(|&end| end <= self.len()).map(|_| (self.va + off as u64) as *mut u8)
    }
}

/// Accesses outside the buffer read as zero and write nothing.
impl DmaMem for DmaPages {
    fn bus(&self) -> u64 { self.pa }
    fn len(&self) -> usize { mm_heap::PAGE << self.order }
    fn read(&self, off: usize, dst: &mut [u8]) {
        let Some(src) = self.at(off, dst.len()) else { return dst.fill(0) };
        // SAFETY: `at` checked the span, and only this mapping reaches the frames.
        unsafe { core::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), dst.len()) }
    }
    fn write(&self, off: usize, src: &[u8]) {
        let Some(dst) = self.at(off, src.len()) else { return };
        // SAFETY: as in `read`.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len()) }
    }
    fn r32(&self, off: usize) -> u32 {
        // SAFETY: `at` checked the span. The device changes these words.
        self.at(off, 4).map_or(0, |at| unsafe { at.cast::<u32>().read_volatile() })
    }
    fn w32(&self, off: usize, v: u32) {
        // SAFETY: as in `r32`.
        if let Some(at) = self.at(off, 4) { unsafe { at.cast::<u32>().write_volatile(v) } }
    }
    fn r64(&self, off: usize) -> u64 { u64::from(self.r32(off)) | u64::from(self.r32(off + 4)) << 32 }
    fn w64(&self, off: usize, v: u64) {
        self.w32(off, v as u32);
        self.w32(off + 4, (v >> 32) as u32);
    }
}

struct DmaFrames;

impl DmaAlloc for DmaFrames {
    type Buf = DmaPages;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<DmaPages, HalError> {
        let order = mm_heap::order_for(bytes, mm_heap::PAGE);
        let pa = if below_4g { mm_heap::alloc_frames_below(order, 1 << 32) } else { mm_heap::alloc_frames(order) };
        let pa = pa.ok_or(HalError::OutOfMemory)?;
        let len = mm_heap::PAGE << order;
        let va = mmu::map_dma_nc(pa, len as u64).inspect_err(|_| mm_heap::free_frames(pa, order))?;
        // SAFETY: fresh frames, mapped here for this owner alone.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, len) };
        Ok(DmaPages { va, pa, order })
    }
    fn free(&mut self, buf: DmaPages) {
        mmu::unmap_dma_nc(buf.va, buf.len() as u64);
        mm_heap::free_frames(buf.pa, buf.order);
    }
}

/// Key events of both USB hosts. A full ring drops its oldest.
struct Ring { buf: [VirtioInputEvent; INPUT_CAP], head: usize, len: usize }

struct Input {
    ring: RankedIrqSpinLock<Ring, Arm64, { rank::IRQ_DEV }>,
    pushed: AtomicU32,
}

static INPUT: Input = Input {
    ring: RankedIrqSpinLock::new(Ring { buf: [VirtioInputEvent::new(0, 0, 0); INPUT_CAP], head: 0, len: 0 }),
    pushed: AtomicU32::new(0),
};

impl Input {
    fn push(&self, event: VirtioInputEvent) {
        {
            let mut ring = self.ring.lock();
            if ring.len == INPUT_CAP {
                ring.head = (ring.head + 1) % INPUT_CAP;
                ring.len -= 1;
            }
            let at = (ring.head + ring.len) % INPUT_CAP;
            ring.buf[at] = event;
            ring.len += 1;
        }
        self.pushed.fetch_add(1, Ordering::Release);
        sched_arm64::futex_wake(self.pushed.as_ptr(), u32::MAX);
    }

    fn drain(&self, out: &mut [VirtioInputEvent]) -> usize {
        let mut ring = self.ring.lock();
        let n = out.len().min(ring.len);
        for slot in &mut out[..n] {
            *slot = ring.buf[ring.head];
            ring.head = (ring.head + 1) % INPUT_CAP;
        }
        ring.len -= n;
        n
    }
}

impl Devices for Input {
    fn poll_input(&self, out: &mut [VirtioInputEvent], timeout_ns: i64) -> i64 {
        let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
        loop {
            let seen = self.pushed.load(Ordering::Acquire);
            let n = self.drain(out);
            if n != 0 || timeout_ns == 0 || out.is_empty() { return n as i64; }
            let left = end.map_or(-1, |end| end.saturating_sub(timer::monotonic_ns()) as i64);
            if left == 0 { return 0; }
            match sched_arm64::futex_wait(self.pushed.as_ptr(), seen, left) {
                0 | -11 => {} // woken, or a push came first
                -110 => return 0, // ETIMEDOUT
                e => return i64::from(e),
            }
        }
    }
    // RP1 stays with the kernel. No PCI function is handed out.
    fn pci_count(&self) -> u32 { 0 }
    fn pci_info(&self, _: u32) -> Option<PciDeviceDesc> { None }
    fn read_config(&self, _: u32, _: u16) -> Option<u32> { None }
    fn write_config(&self, _: u32, _: u16, _: u32) -> bool { false }
    fn map_bar(&self, _: u32, _: u8) -> Option<(u64, u64)> { None }
    fn wait_ready(&self) {}
    fn release(&self) {}
}

struct Queues {
    transmit: fn(&mut [u8]) -> Option<usize>,
    receive: fn(&[u8]) -> bool,
    link: fn(u32),
}

impl Frames for Queues {
    fn transmit(&mut self, out: &mut [u8]) -> Option<usize> { (self.transmit)(out) }
    fn receive(&mut self, frame: &[u8]) {
        // The queue counts what it drops.
        (self.receive)(frame);
    }
    fn link(&mut self, mbps: u32) {
        kprintln!("[eth] link {} Mbit/s", mbps);
        (self.link)(mbps);
    }
}

fn spawn<T: Send>(entry: extern "C" fn(*mut u8), state: T) -> bool {
    let Ok(state) = mm_heap::try_box(state) else { return false };
    let state = Box::into_raw(state);
    if sched_arm64::spawn_kernel_thread(entry, state.cast(), None).is_some() { return true; }
    // SAFETY: no thread took ownership.
    drop(unsafe { Box::from_raw(state) });
    false
}

/// Opens the MIP and GIC lines the drivers use, if the device tree routes MIP0 as documented.
fn open_lines(dtb: &DtbView) -> Result<(), HalError> {
    let mip = Mip::discover(dtb)[0].ok_or(HalError::NotFound)?;
    let mut vectors = 0;
    for irq in irqs() {
        let vector = irq as u32;
        let message = Route::MIP0.intid(irq).map(|id| (Route::MIP0.doorbell, vector, u32::from(id)));
        if message.is_none() || mip.message(vector) != message { return Err(HalError::Unsupported); }
        vectors |= 1 << vector;
    }
    let gic = irq::gic().ok_or(HalError::NotFound)?;
    mip.configure(&registers(MIP0.pa, 0xc0)?, &gic, vectors)?;
    irqs().filter_map(|irq| Route::MIP0.intid(irq)).for_each(|id| gic.enable(id.into()));
    Ok(())
}

fn close_lines() {
    let Some(gic) = irq::gic() else { return };
    irqs().filter_map(|irq| Route::MIP0.intid(irq)).for_each(|id| gic.disable(id.into()));
}

/// Interrupts must be on: the test message is taken like any other.
fn bring_up(dtb: &DtbView) -> Result<(Registers, Rp1Msix<Registers>), HalError> {
    let node = dtb.find_node(|n| n.is_compatible("brcm,bcm2712-pcie") && n.is_enabled()
        && n.reg_translated(0).is_some_and(|(pa, len)| pa == Port::Pcie2.base() && len >= RC_LEN.into()))
        .ok_or(HalError::NotFound)?;
    let windows = |name| node.prop(name).map_or(Vec::new(), |p| Window::from_dtb(p.value).collect());
    let mut root = RootPort::new(Port::Pcie2, registers(Port::Pcie2.base(), RC_LEN as usize)?);
    let lines = open_lines(dtb);
    let route = lines.is_ok().then_some(Route::MIP0);
    let Rp1 { bars, mut msix, irq_error } = Rp1::probe(&mut root, &windows("ranges"), &windows("dma-ranges"), route,
        |pa, len| registers(pa, len as usize)).inspect_err(|_| close_lines())?;
    if msix.mode() == Mode::Msix {
        for irq in irqs() { msix.enable(irq); }
        let seen = ETH_EVENTS.load(Ordering::Acquire);
        msix.prove(Irq::Eth, &KernelClock, || ETH_EVENTS.load(Ordering::Acquire) != seen);
    }
    if msix.mode() == Mode::Polling { close_lines(); }
    kprintln!("[rp1] BAR0 {:#x} BAR1 {:#x} {:?} (lines {:?}, table {:?})", bars.bar0.cpu, bars.bar1.cpu, msix.mode(), lines, irq_error);
    Ok((registers(bars.bar1.cpu, bars.bar1.len as usize)?, msix))
}

pub fn probe(
    dtb: &DtbView, attach: fn([u8; 6]), transmit: fn(&mut [u8]) -> Option<usize>, receive: fn(&[u8]) -> bool, link: fn(u32),
) -> Option<&'static dyn Devices> {
    // The board also works without RP1, so nothing here stops the boot.
    let (bar1, msix) = bring_up(dtb).inspect_err(|e| kprintln!("[rp1] {:?}", e)).ok()?;
    let mode = msix.mode();
    for host in HOSTS {
        let regs = bar1.sub_window(host.bar1_offset() as usize, rp1_xhci::WINDOW_SIZE as usize)?;
        if !spawn(run_usb, Usb { host, regs, mode }) { kprintln!("[usb] {:?}: no thread", host); }
    }
    match start_eth(bar1, msix, Queues { transmit, receive, link }) {
        Ok(mac) => {
            attach(mac);
            kprintln!("[eth] MAC {:02x?}", mac);
        }
        Err(e) => kprintln!("[eth] {:?}", e),
    }
    Some(&INPUT)
}

struct Ethernet {
    net: NetService<Registers, DmaPages>,
    msix: Rp1Msix<Registers>,
    queues: Queues,
}

fn start_eth(bar1: Registers, msix: Rp1Msix<Registers>, queues: Queues) -> Result<[u8; 6], HalError> {
    let Some(Reply::Mac(mac)) = property(Tag::MacAddress) else { return Err(HalError::NotFound) };
    let regs = bar1.sub_window(ETH as usize, APB_STRIDE as usize).ok_or(HalError::InvalidArg)?;
    let gem = Gem::start(regs, &mut DmaFrames, &KernelClock, Config::detect(mac, &regs), NonCached)?;
    gem.set_mode(msix.mode());
    let net = NetService::new(gem, &KernelClock);
    if spawn(run_eth, Ethernet { net, msix, queues }) { Ok(mac) } else { Err(HalError::OutOfMemory) }
}

extern "C" fn run_eth(arg: *mut u8) {
    // SAFETY: spawn transferred the state to this thread.
    let mut eth = unsafe { Box::from_raw(arg.cast::<Ethernet>()) };
    let (mut failed, mut bus_errors) = (false, 0);
    loop {
        let seen = ETH_EVENTS.load(Ordering::Acquire);
        let result = eth.net.poll(&KernelClock, &mut eth.queues);
        if eth.net.bus_errors() != bus_errors {
            if bus_errors == 0 { kprintln!("[eth] DMA bus error"); }
            bus_errors = eth.net.bus_errors();
        }
        match result {
            Ok(true) => {
                sched_arm64::yield_if_requested();
                continue;
            }
            Ok(false) => eth.msix.acknowledge(Irq::Eth),
            // The next pass serves the rings, and the next link poll tries the PHY again.
            Err(e) if !failed => {
                failed = true;
                kprintln!("[eth] PHY {:?}", e);
            }
            Err(_) => {}
        }
        sched_arm64::futex_wait(ETH_EVENTS.as_ptr(), seen, TX_NS);
    }
}

struct Usb { host: Host, regs: Registers, mode: Mode }

extern "C" fn run_usb(arg: *mut u8) {
    // SAFETY: spawn transferred the state to this thread.
    let Usb { host: port, regs, mode } = *unsafe { Box::from_raw(arg.cast::<Usb>()) };
    let wake = &USB_EVENTS[port as usize];
    let mut dma = Rp1Dma::new(DmaFrames);
    let mut ctl = match rp1_xhci::start(regs, &mut dma, &KernelClock, mode) {
        Ok(ctl) => Box::new(ctl),
        Err(e) => {
            kprintln!("[usb] {:?} did not start: {:?}", port, e);
            return;
        }
    };
    kprintln!("[usb] {:?}: {} ports, {} slots, {:?}", port, ctl.root_ports(), ctl.slots(), mode);
    let push = &mut |event| INPUT.push(event);
    let mut host = KernelUsbHost::<Arm64UsbPlatform>::new(port as u8, wake);
    let idle = if mode == Mode::Msix { USB_IDLE_NS } else { USB_POLL_NS };
    while ctl.is_running() {
        let seen = wake.load(Ordering::Acquire);
        // A hot ring must still give the class drivers a turn.
        let pending = poll_bounded(timer::monotonic_ns, POLL_NS, INPUT_CAP as u32, || {
            ctl.set_input_room(INPUT_CAP);
            Ok((!ctl.pump_with(&mut dma, &KernelClock, &mut *push, &mut host)).then_some(()))
        }, || {}).is_err();
        let mut caps = ControllerCaps { ctl: &mut ctl, dma: &mut dma, clock: &KernelClock, input: &mut *push };
        let busy = host.service(&mut caps, &mut |event| INPUT.push(event), INPUT_CAP);
        Arm64UsbPlatform::wait(wake, seen, Some(if pending || busy { POLL_NS } else { idle }));
    }
    // The controller stopped by itself. Waiters get ENODEV and held keys are released.
    let quiet = ctl.is_quiet() || ctl.halt_with(&KernelClock, &mut host);
    host.detach_all();
    while ctl.owes_releases() || host.owes_releases() {
        let seen = wake.load(Ordering::Acquire);
        ctl.set_input_room(INPUT_CAP);
        ctl.pump(&mut dma, &KernelClock, &mut *push);
        let mut caps = ControllerCaps { ctl: &mut ctl, dma: &mut dma, clock: &KernelClock, input: &mut *push };
        host.service(&mut caps, &mut |event| INPUT.push(event), INPUT_CAP);
        Arm64UsbPlatform::wait(wake, seen, Some(POLL_NS));
    }
    (*ctl).free(&mut dma, quiet);
    kprintln!("[usb] {:?} is out of use{}", port, if quiet { "" } else { ", its DMA buffers are kept" });
}
