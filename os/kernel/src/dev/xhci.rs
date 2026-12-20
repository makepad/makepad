//! xHCI: USB keyboards and mice, on root ports and behind hubs, as input events, and the USB
//! class devices (`makepad_os_usb_class`) on the same controllers.
//!
//! The driver is `makepad_os_core::xhci`; this file gives it the machine. Every function of
//! class `0C:03:30` is a controller: its memory decoding and bus mastering are switched on,
//! BAR 0 is mapped, its first interrupt is routed, and `Controller::start` takes it from the
//! firmware. `init` returns once the controllers run; the devices on their ports are brought
//! up afterwards by one thread per controller, which also does everything else: it sleeps on
//! the interrupt's counter (100 ms at most, for the retries that wait) and pumps the driver.
//!
//! Each controller has a ring of 256 events between its thread and `input_poll`. Before a
//! pump the thread tells the driver how much room the ring has; a report that does not fit
//! stays in its DMA buffer with its transfer not queued again, so the device holds the next
//! one: nothing is dropped. `input_poll` wakes a thread it made room for. One ring per
//! controller keeps a controller that is busy for seconds (a device being brought up) from
//! holding back the room another one needs.
//!
//! Cost: per interrupt (the controller raises at most one a millisecond) one thread wake, a
//! few register reads and the event ring's entries; per report at most 21 events, each a
//! copy under the ring's lock, and one wake of the input waiters per group. Idle, a
//! controller costs one wake per 100 ms. `input_poll` copies under the lock and never waits.
//! Nothing here runs in an interrupt handler.

use super::mmio::{BarMmio, KClock, KDma, KDmaBuf};
use super::{input, pci};
use crate::arch::x86_64::time::{delay_us, monotonic_ns};
use crate::arch::x86_64::RankedKLock;
use crate::sched;
use crate::sched::futex::{futex_wait, futex_wake};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
#[cfg(feature = "selftest")]
use makepad_os_core::abi::BootInfo;
use makepad_os_core::abi::{VirtioInputEvent, CORE_PREF_ANY, SCHED_CLASS_UI};
use makepad_os_core::drv::{Clock, DmaAlloc, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::lockdep::rank;
use makepad_os_core::usb::MAX_REPORT_EVENTS;
use makepad_os_core::virtio::EV_SYN;
use makepad_os_core::xhci::{halt_controller, Controller, Note};
use makepad_os_usb_class::{ControllerCaps, KernelUsbHost, Platform, POLL_NS};

const MAX_CONTROLLERS: usize = 8;
const RING_LEN: usize = 256;
/// The longest sleep between two pumps: the driver's waiting retries are looked at this often.
const IDLE_NS: u64 = 100_000_000;

/// The controller's register block with its size. The driver's offsets come from the
/// controller's own registers (the capability length, the runtime and doorbell offsets, the
/// extended capability list), so every access is checked against the BAR: one outside it
/// reads as all ones, as a controller that was removed does, and writes nothing.
#[derive(Clone, Copy)]
struct Bar {
    regs: BarMmio,
    size: u32,
}

impl Bar {
    fn holds(&self, off: u32, bytes: u32) -> bool {
        off.checked_add(bytes).is_some_and(|end| end <= self.size)
    }
}

impl Mmio for Bar {
    fn r8(&self, off: u32) -> u8 {
        if self.holds(off, 1) {
            self.regs.r8(off)
        } else {
            u8::MAX
        }
    }
    fn r16(&self, off: u32) -> u16 {
        if self.holds(off, 2) {
            self.regs.r16(off)
        } else {
            u16::MAX
        }
    }
    fn r32(&self, off: u32) -> u32 {
        if self.holds(off, 4) {
            self.regs.r32(off)
        } else {
            u32::MAX
        }
    }
    fn w8(&self, off: u32, v: u8) {
        if self.holds(off, 1) {
            self.regs.w8(off, v)
        }
    }
    fn w16(&self, off: u32, v: u16) {
        if self.holds(off, 2) {
            self.regs.w16(off, v)
        }
    }
    fn w32(&self, off: u32, v: u32) {
        if self.holds(off, 4) {
            self.regs.w32(off, v)
        }
    }
}

/// The DMA pool, with a count of the buffers one controller holds: what a controller that
/// stopped gave back, and what one that would not stop keeps, is read off the count.
struct CountedDma {
    live: &'static AtomicU32,
}

impl DmaAlloc for CountedDma {
    type Buf = KDmaBuf;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<KDmaBuf, HalError> {
        let buf = KDma.alloc(bytes, below_4g)?;
        self.live.fetch_add(1, Ordering::AcqRel);
        Ok(buf)
    }
    fn free(&mut self, buf: KDmaBuf) {
        KDma.free(buf);
        self.live.fetch_sub(1, Ordering::AcqRel);
    }
}

type Ctl = Controller<Bar, CountedDma>;

/// What the USB class drivers (`makepad_os_usb_class`) need of the kernel: the clock and the
/// futex its waiters sleep on.
pub struct UsbPlatform;

impl Platform for UsbPlatform {
    #[cfg(all(target_arch = "x86_64", feature = "loader-store"))]
    fn wheel_input(id: u32, ep: u8, configured: bool, result: Result<(usize, Option<u8>), makepad_os_core::safe_hw::UsbError>) {
        match result {
            Ok((n, Some(report))) => kprintln!("[xhci] wheel {} ep {:#04x} IN {} bytes report {:#04x}", id, ep, n, report),
            Ok((_, None)) => kprintln!("[xhci] wheel {} ep {:#04x} IN 0 bytes", id, ep),
            Err(makepad_os_core::safe_hw::UsbError::Timeout) if configured => kprintln!("[xhci] wheel {} ep {:#04x} IN pending", id, ep),
            Err(error) => kprintln!("[xhci] wheel {} ep {:#04x} {} {:?}", id, ep, if configured { "IN" } else { "configure" }, error),
        }
    }
    fn assert_lock_context() {
        use makepad_os_core::hal::Arch;
        assert!(!crate::arch::x86_64::X64::in_rt_mode(), "Hard-RT violation: acquired UsbMutex on RT core");
    }
    fn now_ns() -> u64 {
        monotonic_ns()
    }
    fn wait(word: &AtomicU32, seen: u32, timeout_ns: Option<u64>) {
        futex_wait(word, seen, timeout_ns);
    }
    fn wake(word: &AtomicU32) {
        futex_wake(word, u32::MAX);
    }
}

// A controller is built on its starter's stack before it moves to the heap, and a kernel
// thread's stack is 64 KiB.
const _: () = assert!(core::mem::size_of::<Ctl>() <= 16 << 10);

/// Events between a controller's thread and `input_poll`.
struct Events {
    slots: [VirtioInputEvent; RING_LEN],
    head: usize,
    len: usize,
}

struct Unit {
    /// The started controller, until its thread takes it.
    parked: RankedKLock<Option<Box<Ctl>>, { rank::IRQ_DEV }>,
    events: RankedKLock<Events, { rank::IRQ_DEV }>,
    /// The mapped register block, for `quiesce`; 0 while there is no running controller.
    base: AtomicU64,
    size: AtomicU32,
    /// The interrupt's handle (`pci::irq_seq_word`).
    irq: AtomicU32,
    /// The controller's PCI function (`pci::stop_device`).
    function: AtomicU32,
    /// DMA buffers the controller holds.
    dma_live: AtomicU32,
    /// The thread's last pump held something back for want of room in `events`.
    starved: AtomicBool,
    /// Events that found the ring full although the driver was told its room: a bug.
    overrun: AtomicU32,
    /// Vendor and device id of the controller.
    #[cfg(feature = "selftest")]
    pci_id: AtomicU32,
    /// `dma_live` when the controller had started and no device was brought up yet.
    #[cfg(feature = "selftest")]
    dma_idle: AtomicU32,
    /// What hangs on the controller: devices, keyboards, mice, devices behind hubs (a byte each).
    #[cfg(feature = "selftest")]
    shape: AtomicU32,
}

impl Unit {
    const fn new() -> Self {
        Self {
            parked: RankedKLock::new(None),
            events: RankedKLock::new(Events { slots: [VirtioInputEvent { event_type: 0, code: 0, value: 0 }; RING_LEN], head: 0, len: 0 }),
            base: AtomicU64::new(0),
            size: AtomicU32::new(0),
            irq: AtomicU32::new(u32::MAX),
            function: AtomicU32::new(u32::MAX),
            dma_live: AtomicU32::new(0),
            starved: AtomicBool::new(false),
            overrun: AtomicU32::new(0),
            #[cfg(feature = "selftest")]
            pci_id: AtomicU32::new(0),
            #[cfg(feature = "selftest")]
            dma_idle: AtomicU32::new(0),
            #[cfg(feature = "selftest")]
            shape: AtomicU32::new(0),
        }
    }

    fn room(&self) -> usize {
        RING_LEN - self.events.lock().len
    }

    /// One event from the driver. It told the driver how much room there is, and only this
    /// unit's thread adds, so the ring has room.
    fn push(&self, event: VirtioInputEvent) {
        {
            let mut ring = self.events.lock();
            if ring.len == RING_LEN {
                self.overrun.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let at = (ring.head + ring.len) % RING_LEN;
            ring.slots[at] = event;
            ring.len += 1;
        }
        // A group of events is complete: whoever waits for input reads it now, also while
        // the pump that produced it goes on for seconds with a device it brings up.
        if event.event_type == EV_SYN {
            input::notify();
        }
    }
}

static UNITS: [Unit; MAX_CONTROLLERS] = [const { Unit::new() }; MAX_CONTROLLERS];
/// Controllers the machine has, and how many of them were started (the units in use).
static FOUND: AtomicU32 = AtomicU32::new(0);
static STARTED: AtomicU32 = AtomicU32::new(0);
/// Controllers running now.
static UP: AtomicU32 = AtomicU32::new(0);
/// A kexec stopped the controllers: their threads end.
static STOP: AtomicBool = AtomicBool::new(false);

fn started() -> &'static [Unit] {
    &UNITS[..(STARTED.load(Ordering::Acquire) as usize).min(MAX_CONTROLLERS)]
}

/// Says on the console what the driver noted: the lines a person (and the QEMU gate) reads.
fn report(index: usize, ctl: &mut Ctl, reconnect: &mut Option<(Note, u64)>) {
    let mut next = ctl.take_note();
    while let Some(note) = next {
        next = ctl.take_note();
        // A reset can remove and re-address the same route in one pump.
        // Keep the first pair, every standalone removal and every error.
        if let Note::Gone { slot } = note {
            let pair = next.filter(|n| matches!(*n, Note::Addressed { slot: other, .. } if other == slot));
            if let Some((last, repeats)) = reconnect.as_mut() {
                if pair == Some(*last) {
                    *repeats = repeats.saturating_add(1);
                    if repeats.is_power_of_two() {
                        kprintln!("[xhci] {}: slot {} disconnect and re-address repeated {} times", index, slot, repeats);
                    }
                    next = ctl.take_note();
                    continue;
                }
            }
            *reconnect = pair.map(|address| (address, 0));
        }
        match note {
            Note::Addressed { slot, route, speed, vendor, product } => {
                kprintln!("[xhci] {}: slot {} on root port {} route {:#x}: {:?} speed, id {:04x}:{:04x}", index, slot, route.root_port, route.string, speed, vendor, product)
            }
            Note::Hub { slot, ports, usb3 } => kprintln!("[xhci] hub ready: slot {}, {} ports, USB {}", slot, ports, if usb3 { 3 } else { 2 }),
            Note::Keyboard { slot, interface } => kprintln!("[xhci] hid keyboard ready: slot {} interface {}", slot, interface),
            Note::Mouse { slot, interface } => kprintln!("[xhci] hid mouse ready: slot {} interface {}", slot, interface),
            Note::Gone { slot } => kprintln!("[xhci] {}: slot {} gone", index, slot),
            Note::HubPortError { slot, port, fault } => kprintln!("[xhci] {}: hub slot {} port {} status or clear failed: {:?}", index, slot, port, fault),
            Note::Failed { route, step, fault } => kprintln!("[xhci] {}: root port {} route {:#x}: no device brought up, {:?} failed: {:?}", index, route.root_port, route.string, step, fault),
            Note::EndpointReset { slot, dci, code } => kprintln!("[xhci] {}: slot {} endpoint {} reset after completion code {}", index, slot, dci, code),
            Note::Stopped { status } => kprintln!("[xhci] controller {} stopped, status {:#x}", index, status),
        }
    }
    let lost = ctl.take_notes_lost();
    if lost != 0 {
        kprintln!("[xhci] {}: {} more notes than the driver keeps", index, lost);
    }
    let overrun = UNITS[index].overrun.swap(0, Ordering::Relaxed);
    if overrun != 0 {
        kprintln!("[xhci] {}: {} events found the ring full", index, overrun);
    }
}

/// One controller's life: pump, say what happened, sleep until its next interrupt.
fn controller_thread(index: usize) {
    let unit = &UNITS[index];
    let taken = unit.parked.lock().take();
    let Some(mut ctl) = taken else { return };
    let Some(word) = pci::irq_seq_word(unit.irq.load(Ordering::Acquire)) else { return };
    // Keys and pointer motion pass through this thread.
    sched::set_thread_sched(SCHED_CLASS_UI as u8, CORE_PREF_ANY as u8);
    let clock = KClock::new(word);
    let mut dma = CountedDma { live: &unit.dma_live };
    // The class devices (audio, MIDI, video, storage, serial, Ethernet, full HID) on this
    // controller; boot keyboards and mice stay the driver's own.
    let mut host = KernelUsbHost::<UsbPlatform>::new(index as u8, word);
    let mut reconnect = None;
    while ctl.is_running() {
        // Read before the pump: an interrupt during it ends the sleep below at once.
        let seq = word.load(Ordering::Acquire);
        if STOP.load(Ordering::Acquire) {
            return; // the machine is being handed on; the controller is halted already
        }
        // One enumeration or recovery per turn. A hub with a persistent
        // change must not prevent class I/O, stop or unplug from running.
        ctl.set_input_room(unit.room());
        let more = ctl.pump_with(&mut dma, &clock, &mut |event| unit.push(event), &mut host);
        report(index, &mut ctl, &mut reconnect);
        if !ctl.is_running() {
            break;
        }
        // The class devices' jobs, streams and polled endpoints: while any is busy the thread
        // comes back within `POLL_NS` instead of the idle period.
        let busy = {
            let mut caps = ControllerCaps { ctl: &mut ctl, dma: &mut dma, clock: &clock, input: &mut |event| unit.push(event) };
            host.service(&mut caps, &mut |event| unit.push(event), unit.room())
        };
        #[cfg(feature = "selftest")]
        {
            let s = ctl.summary();
            unit.shape.store(u32::from_le_bytes([s.devices, s.keyboards, s.mice, s.hub_children]), Ordering::Release);
        }
        if !ctl.is_running() {
            break;
        }
        let starved = ctl.input_starved();
        unit.starved.store(starved, Ordering::Release);
        // `input_poll` wakes this thread when it sees the flag. If it made the room just
        // before the flag was set, it woke nobody: look again instead of sleeping.
        if more || starved && unit.room() >= MAX_REPORT_EVENTS {
            continue;
        }
        futex_wait(word, seq, Some(if busy { POLL_NS } else { IDLE_NS }));
    }
    // The controller stopped by itself (an error of its own, or it was removed). If it did
    // not confirm that it is halted and reset it may still write the memory it was given: the
    // function loses bus mastering at once, before anything else.
    unit.base.store(0, Ordering::Release);
    let function = unit.function.load(Ordering::Acquire);
    let mut quiet = ctl.is_quiet() || ctl.halt_with(&clock, &mut host);
    // A controller that stopped by itself saw no detach: every class device goes now, its
    // waiters answered with ENODEV and its held keys owed as releases.
    host.detach_all();
    if !quiet {
        quiet = pci::stop_device(function).is_ok();
        kprintln!(
            "[xhci] controller {} did not confirm its halt: PCI function {} {}",
            index,
            function,
            if quiet { "lost bus mastering" } else { "could not be cut off, its DMA buffers are kept from reuse" }
        );
    }
    // What its keyboards and mice held down is still owed to whoever reads the input: the
    // releases go out as the ring takes them, like any other event.
    while (ctl.owes_releases() || host.owes_releases()) && !STOP.load(Ordering::Acquire) {
        let seq = word.load(Ordering::Acquire);
        ctl.set_input_room(unit.room());
        ctl.pump(&mut dma, &clock, &mut |event| unit.push(event));
        {
            let mut caps = ControllerCaps { ctl: &mut ctl, dma: &mut dma, clock: &clock, input: &mut |event| unit.push(event) };
            host.service(&mut caps, &mut |event| unit.push(event), unit.room());
        }
        let starved = ctl.owes_releases() || host.owes_releases();
        unit.starved.store(starved, Ordering::Release);
        // `input_poll` wakes this thread when it made room and sees the flag.
        if starved && unit.room() < 2 {
            futex_wait(word, seq, Some(IDLE_NS));
        }
    }
    unit.starved.store(false, Ordering::Release);
    report(index, &mut ctl, &mut reconnect);
    #[cfg(feature = "selftest")]
    unit.shape.store(0, Ordering::Release);
    (*ctl).free(&mut dma, quiet);
    UP.fetch_sub(1, Ordering::AcqRel);
    kprintln!("[xhci] controller {} is out of use, {} of its DMA buffers kept", index, unit.dma_live.load(Ordering::Acquire));
}

/// Stops a controller that will not be driven after all and gives its memory back: halted,
/// and when it does not confirm that, cut off from memory through its PCI function.
fn discard(ctl: Box<Ctl>, function: u32, dma: &mut CountedDma, clock: &KClock) {
    let mut ctl = ctl;
    let quiet = ctl.halt(clock) || pci::stop_device(function).is_ok();
    (*ctl).free(dma, quiet);
}

fn start_one(function: u32, index: usize) -> Result<(), HalError> {
    let unit = &UNITS[index];
    pci::enable_device(function, true, true)?;
    let (va, size) = pci::map_bar(function, 0, false)?;
    let irq = pci::enable_irq(function, 0)?;
    let word = pci::irq_seq_word(irq).ok_or(HalError::Io)?;
    // Safety: `va` is BAR 0 as `map_bar` mapped it, uncached and for good; `Bar` lets no
    // access past `size` through.
    let bar = Bar { regs: unsafe { BarMmio::new(va) }, size: size.min(u64::from(u32::MAX)) as u32 };
    let mut dma = CountedDma { live: &unit.dma_live };
    // A controller that did not start is not driven: it gets no memory to master and no
    // interrupt. (`start` freed its buffers if the controller confirmed its halt, and kept
    // them from reuse if not.)
    let ctl = Box::new(Controller::start(bar, &mut dma, &KClock::new(word)).inspect_err(|_| {
        let _ = pci::stop_device(function);
    })?);
    kprintln!("[xhci] controller {}: pci function {}, {} root ports, {} device slots", index, function, ctl.root_ports(), ctl.slots());
    #[cfg(feature = "selftest")]
    if let Ok(d) = pci::info(function) {
        unit.pci_id.store(u32::from(d.vendor_id) << 16 | u32::from(d.device_id), Ordering::Release);
    }
    unit.irq.store(irq, Ordering::Release);
    unit.function.store(function, Ordering::Release);
    #[cfg(feature = "selftest")]
    unit.dma_idle.store(unit.dma_live.load(Ordering::Acquire), Ordering::Release);
    unit.size.store(bar.size, Ordering::Release);
    unit.base.store(va, Ordering::Release);
    *unit.parked.lock() = Some(ctl);
    UP.fetch_add(1, Ordering::AcqRel);
    if sched::spawn(controller_thread, index, None).is_none() {
        UP.fetch_sub(1, Ordering::AcqRel);
        unit.base.store(0, Ordering::Release);
        let parked = unit.parked.lock().take();
        if let Some(ctl) = parked {
            discard(ctl, function, &mut dma, &KClock::new(word));
        }
        return Err(HalError::OutOfMemory);
    }
    Ok(())
}

/// Finds and starts the controllers; how many started. `NotFound` on a machine without one.
/// Returns when they run: their devices come up afterwards, each announced on the console.
pub fn init() -> Result<u32, HalError> {
    let mut started = 0u32;
    let mut found = 0u32;
    let mut last = HalError::NotFound;
    while let Some(function) = pci::find_class(0x0C, 0x03, Some(0x30), found) {
        found += 1;
        if started as usize == MAX_CONTROLLERS {
            kprintln!("[xhci] more than {} controllers: pci function {} is left alone", MAX_CONTROLLERS, function);
            continue;
        }
        match start_one(function, started as usize) {
            Ok(()) => {
                started += 1;
                STARTED.store(started, Ordering::Release);
            }
            Err(e) => {
                kprintln!("[xhci] pci function {} not started: {:?}", function, e);
                last = e;
            }
        }
    }
    FOUND.store(found, Ordering::Release);
    if started == 0 {
        return Err(last);
    }
    #[cfg(feature = "selftest")]
    settle();
    Ok(started)
}

/// Waits until the devices present at boot are up. Only the self-test kernel does: its tests
/// of the machine's memory count DMA buffers and free frames before and after their own work,
/// and a keyboard brought up in between would count against them. A device takes several
/// buffers, with at most a debounce or a retry (a quarter second) between two of them, so the
/// tree is taken as up once no controller took or gave back a buffer for `QUIET_NS`.
///
/// Bounded: a tree that keeps changing is left to it after `LONGEST_NS`, with a line saying so.
#[cfg(feature = "selftest")]
fn settle() {
    const QUIET_NS: u64 = 300_000_000;
    const LONGEST_NS: u64 = 5_000_000_000;
    const LOOK_NS: u64 = 10_000_000;
    static NAP: AtomicU32 = AtomicU32::new(0);
    // Buffers and devices of all controllers, as one number that moves when either does.
    let state = || started().iter().fold(0u64, |sum, unit| sum.wrapping_mul(31).wrapping_add(u64::from(unit.dma_live.load(Ordering::Acquire)) << 32 | u64::from(unit.shape.load(Ordering::Acquire))));
    let begun = monotonic_ns();
    let (mut last, mut since) = (state(), begun);
    loop {
        futex_wait(&NAP, 0, Some(LOOK_NS));
        let (now, seen) = (monotonic_ns(), state());
        if seen != last {
            (last, since) = (seen, now);
        }
        if now - since >= QUIET_NS {
            return;
        }
        if now - begun >= LONGEST_NS {
            kprintln!("[xhci] devices are still coming up after {} s: the self-tests start beside them", LONGEST_NS / 1_000_000_000);
            return;
        }
    }
}

/// A controller is up, so events can come.
pub fn input_is_up() -> bool {
    UP.load(Ordering::Acquire) != 0
}

/// Copies the oldest waiting events to `out` and returns how many: each controller's in its
/// order, the controllers one after the other. Never waits.
pub fn input_poll(out: &mut [VirtioInputEvent]) -> usize {
    let mut n = 0;
    for unit in started() {
        if n == out.len() {
            break;
        }
        let took = {
            let mut ring = unit.events.lock();
            let took = ring.len.min(out.len() - n);
            for slot in &mut out[n..n + took] {
                *slot = ring.slots[ring.head];
                ring.head = (ring.head + 1) % RING_LEN;
            }
            ring.len -= took;
            took
        };
        n += took;
        // Its thread holds a report back until there is room: there is now. The thread
        // sleeps on its interrupt's counter, so it is woken the way an interrupt wakes it.
        if took != 0 && unit.starved.load(Ordering::Acquire) {
            if let Some(word) = pci::irq_seq_word(unit.irq.load(Ordering::Acquire)) {
                word.fetch_add(1, Ordering::AcqRel);
                futex_wake(word, u32::MAX);
            }
        }
    }
    n
}

/// The clock of a context that cannot sleep.
struct SpinClock;

impl Clock for SpinClock {
    fn now_ns(&self) -> u64 {
        monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        delay_us((ns / 1000).max(1))
    }
}

/// Stops the controllers (kexec): nothing of theirs touches memory afterwards. Runs with
/// interrupts off and the other cores parked, so it reaches each controller through its
/// registers alone: run off, halted, reset. Their threads never pump again.
pub fn quiesce() {
    STOP.store(true, Ordering::Release);
    for unit in &UNITS {
        let base = unit.base.swap(0, Ordering::AcqRel);
        if base != 0 {
            // Safety: the block `start_one` mapped, which is never unmapped.
            let bar = Bar { regs: unsafe { BarMmio::new(base) }, size: unit.size.load(Ordering::Acquire) };
            halt_controller(&bar, &SpinClock);
        }
    }
}

/// The driver's self-test on the machine's own devices: `None` without a controller.
///
/// Every controller the machine has must have started and still run. On the QEMU gate's
/// machine (one emulated controller with a hub that carries a keyboard and a mouse, and a
/// second keyboard on a root port) it then asks for the gate's scripted input and checks
/// what arrives: key A down and up, a pointer motion of (10, 5), the left button down and up.
/// On the KVM gate's machine (the monitor's mock controller) it plays the mock's script
/// (`mock_selftest`).
#[cfg(feature = "selftest")]
pub fn selftest(bi: &BootInfo) -> Option<bool> {
    use makepad_os_core::usb::{BTN_LEFT, REL_X, REL_Y};
    use makepad_os_core::virtio::{EV_KEY, EV_REL};
    use makepad_os_core::xhci::mock_gate;

    const QEMU_XHCI: u32 = 0x1b36_000d;
    const MOCK_XHCI: u32 = (mock_gate::PCI_VENDOR as u32) << 16 | mock_gate::PCI_DEVICE as u32;
    const KEY_A: u16 = 30;
    /// Devices, keyboards, mice, devices behind hubs.
    const GATE_SHAPE: [u8; 4] = [4, 2, 1, 2];
    const SECOND: u64 = 1_000_000_000;
    static TICK: AtomicU32 = AtomicU32::new(0);

    let found = FOUND.load(Ordering::Acquire);
    if found == 0 {
        return None;
    }
    let units = started();
    let alive = || UP.load(Ordering::Acquire) as usize == units.len();
    if units.len() != (found as usize).min(MAX_CONTROLLERS) || !alive() {
        kprintln!("[xhci] selftest: {} controllers, {} started, {} running", found, units.len(), UP.load(Ordering::Acquire));
        return Some(false);
    }
    if units.len() == 1 && units[0].pci_id.load(Ordering::Acquire) == MOCK_XHCI {
        return Some(mock_selftest(bi, &units[0]));
    }
    let shape = |unit: &Unit| unit.shape.load(Ordering::Acquire).to_le_bytes();
    // The devices come up in the controllers' threads; the gate's machine takes about a second.
    let gate_machine = units.len() == 1 && units[0].pci_id.load(Ordering::Acquire) == QEMU_XHCI;
    let deadline = monotonic_ns() + 5 * SECOND;
    while gate_machine && shape(&units[0]) != GATE_SHAPE && monotonic_ns() < deadline {
        futex_wait(&TICK, 0, Some(SECOND / 100));
    }
    let totals = units.iter().map(shape).fold([0u32; 4], |sum, s| core::array::from_fn(|i| sum[i] + u32::from(s[i])));
    kprintln!("[xhci] selftest: {} controllers, {} devices, {} keyboards, {} mice, {} behind hubs", units.len(), totals[0], totals[1], totals[2], totals[3]);
    if !gate_machine || shape(&units[0]) != GATE_SHAPE {
        return Some(alive());
    }

    kprintln!("[xhci] selftest: waiting for scripted input");
    let (mut a_down, mut a_up, mut button_down, mut button_up, mut x, mut y) = (false, false, false, false, 0i32, 0i32);
    let deadline = monotonic_ns() + 30 * SECOND;
    let complete = loop {
        let seq = input::seq_word().load(Ordering::Acquire);
        let mut events = [VirtioInputEvent { event_type: 0, code: 0, value: 0 }; 32];
        loop {
            let n = input_poll(&mut events);
            if n == 0 {
                break;
            }
            for e in &events[..n] {
                match (e.event_type, e.code, e.value) {
                    (EV_KEY, KEY_A, 1) => a_down = true,
                    (EV_KEY, KEY_A, 0) => a_up = a_down,
                    (EV_KEY, BTN_LEFT, 1) => button_down = true,
                    (EV_KEY, BTN_LEFT, 0) => button_up = button_down,
                    (EV_REL, REL_X, dx) => x += dx,
                    (EV_REL, REL_Y, dy) => y += dy,
                    _ => {}
                }
            }
        }
        if a_up && button_up && (x, y) == (10, 5) {
            break true;
        }
        if monotonic_ns() >= deadline {
            break false;
        }
        futex_wait(input::seq_word(), seq, Some(SECOND / 10));
    };
    if !complete || !alive() {
        kprintln!("[xhci] selftest: key A down={} up={}, left button down={} up={}, motion ({}, {}) of (10, 5)", a_down, a_up, button_down, button_up, x, y);
        return Some(false);
    }
    kprintln!("MAKEPADOS_XHCI_GATE_PASS: controllers={} hub_children={} kbd=ok mouse=ok", units.len(), shape(&units[0])[3]);
    Some(true)
}

/// The keys and the pointer as the input events leave them, for `mock_selftest`.
#[cfg(feature = "selftest")]
struct Seen {
    /// Times each of `Seen::CODES` went down.
    presses: [u8; Seen::CODES.len()],
    /// Bit n: `CODES[n]` is down.
    down: u16,
    motion: (i32, i32),
    /// Events that fit no key's state: a key not in `CODES`, a second press, a release of a
    /// key that is up.
    stray: u32,
}

#[cfg(feature = "selftest")]
impl Seen {
    /// A, B, C, D, E, F, G, H, left Shift, left Ctrl, and the mouse's left button.
    const CODES: [u16; 11] = [30, 48, 46, 32, 18, 33, 34, 35, 42, 29, makepad_os_core::usb::BTN_LEFT];

    /// Takes every event that waits.
    fn take(&mut self) {
        use makepad_os_core::usb::{REL_X, REL_Y};
        use makepad_os_core::virtio::{EV_KEY, EV_REL};
        let mut events = [VirtioInputEvent { event_type: 0, code: 0, value: 0 }; 32];
        loop {
            let n = input_poll(&mut events);
            if n == 0 {
                return;
            }
            for e in &events[..n] {
                match (e.event_type, e.code) {
                    (EV_KEY, code) => match Self::CODES.iter().position(|&c| c == code) {
                        Some(i) if e.value == 1 && self.down >> i & 1 == 0 => {
                            self.presses[i] += 1;
                            self.down |= 1 << i;
                        }
                        Some(i) if e.value == 0 && self.down >> i & 1 != 0 => self.down &= !(1 << i),
                        _ => self.stray += 1,
                    },
                    (EV_REL, REL_X) => self.motion.0 += e.value,
                    (EV_REL, REL_Y) => self.motion.1 += e.value,
                    _ => {}
                }
            }
        }
    }
}

/// The self-test on the KVM gate's mock controller (`makepad-kvm --mock-xhci`): an external
/// USB 3 hub, which the controller shows as two, with a keyboard and a mouse on it. The mock
/// plays a phase of its script when its number is written to its script register, and says
/// when the driver has taken all of it. Checked here, at the far end of the input ring:
///
/// 1. key A; six keys down at once, a roll-over report and the six again (each key goes down
///    once); a motion of (10, 5); the left button; then Shift+G held while the hub is pulled:
///    both come up, no slot stays enabled, and the controller holds its idle DMA buffers again;
/// 2. the hub plugged in again: the same devices, key H, and exactly the buffers of before;
/// 3. in a kernel a kexec started (so the first kernel's controller is still running when it
///    is handed on): Ctrl+C held while the controller reports a host system error. Both come
///    up, the controller's thread ends, and every DMA buffer went back.
#[cfg(feature = "selftest")]
fn mock_selftest(bi: &BootInfo, unit: &'static Unit) -> bool {
    use makepad_os_core::xhci::mock_gate::{MAGIC, PHASE_HOST_ERROR, PHASE_INPUT_THEN_UNPLUG, PHASE_REPLUG, REG_SCRIPT, REG_SCRIPT_LEFT, REG_SLOTS_IN_USE, SHAPE};
    const SECOND: u64 = 1_000_000_000;

    let base = unit.base.load(Ordering::Acquire);
    if base == 0 {
        kprintln!("[xhci] mock selftest: the controller is not running");
        return false;
    }
    // Safety: the block `start_one` mapped, which is never unmapped. The script registers
    // are the mock's own; each access is one register read or write beside the driver's.
    let bar = Bar { regs: unsafe { BarMmio::new(base) }, size: unit.size.load(Ordering::Acquire) };
    if bar.r32(REG_SCRIPT) != MAGIC {
        kprintln!("[xhci] mock selftest: no script register");
        return false;
    }
    let shape = || unit.shape.load(Ordering::Acquire).to_le_bytes();
    let dma = || unit.dma_live.load(Ordering::Acquire);
    let idle = unit.dma_idle.load(Ordering::Acquire);
    let mut seen = Seen { presses: [0; Seen::CODES.len()], down: 0, motion: (0, 0), stray: 0 };
    // Waits, taking the input that comes, until `done` holds; false after 20 s.
    let wait = |seen: &mut Seen, what: &str, done: &dyn Fn(&Seen) -> bool| {
        let deadline = monotonic_ns() + 20 * SECOND;
        loop {
            let seq = input::seq_word().load(Ordering::Acquire);
            seen.take();
            if done(seen) {
                return true;
            }
            if monotonic_ns() >= deadline {
                kprintln!(
                    "[xhci] mock selftest: {} not reached: presses {:?} down {:#x} stray {} motion {:?}, shape {:?}, dma {} (idle {}), script left {}, slots {}",
                    what,
                    seen.presses,
                    seen.down,
                    seen.stray,
                    seen.motion,
                    shape(),
                    dma(),
                    idle,
                    if unit.base.load(Ordering::Acquire) != 0 { bar.r32(REG_SCRIPT_LEFT) } else { 0 },
                    if unit.base.load(Ordering::Acquire) != 0 { bar.r32(REG_SLOTS_IN_USE) } else { 0 }
                );
                return false;
            }
            futex_wait(input::seq_word(), seq, Some(SECOND / 20));
        }
    };

    if !wait(&mut seen, "the hub, the keyboard and the mouse", &|_| shape() == SHAPE) {
        return false;
    }
    let full = dma();
    kprintln!("[xhci] mock selftest: {} devices, {} keyboards, {} mice, {} behind hubs; {} DMA buffers ({} idle)", SHAPE[0], SHAPE[1], SHAPE[2], SHAPE[3], full, idle);

    bar.w32(REG_SCRIPT, PHASE_INPUT_THEN_UNPLUG);
    //                         A  B  C  D  E  F  G  H  Sh Ct button
    let after_unplug: [u8; 11] = [2, 1, 1, 1, 1, 1, 1, 0, 1, 0, 1];
    if !wait(&mut seen, "phase 1 (input, then the hub unplugged with Shift+G held)", &|seen| {
        bar.r32(REG_SCRIPT_LEFT) == 0 && shape() == [0; 4] && seen.presses == after_unplug && seen.down == 0 && seen.stray == 0 && seen.motion == (10, 5) && dma() == idle && bar.r32(REG_SLOTS_IN_USE) == 0
    }) {
        return false;
    }
    kprintln!("[xhci] mock selftest: input ok, six-key roll-over ok; hub unplugged with keys held: released, 0 slots, {} DMA buffers", dma());

    bar.w32(REG_SCRIPT, PHASE_REPLUG);
    let after_replug: [u8; 11] = [2, 1, 1, 1, 1, 1, 1, 1, 1, 0, 1];
    if !wait(&mut seen, "phase 2 (the hub plugged in again, key H)", &|seen| {
        bar.r32(REG_SCRIPT_LEFT) == 0 && shape() == SHAPE && seen.presses == after_replug && seen.down == 0 && seen.stray == 0 && dma() == full && bar.r32(REG_SLOTS_IN_USE) == u32::from(SHAPE[0])
    }) {
        return false;
    }
    kprintln!("[xhci] mock selftest: hub plugged in again: key H ok, {} DMA buffers as before", dma());

    // Only a kernel that has no kexec ahead of it gives its controller up: the first one
    // hands a running controller on, which is the path a kexec must get right.
    let stop_tested = bi.boot_epoch >= 1;
    if stop_tested {
        bar.w32(REG_SCRIPT, PHASE_HOST_ERROR);
        let after_stop: [u8; 11] = [2, 1, 2, 1, 1, 1, 1, 1, 1, 1, 1];
        if !wait(&mut seen, "phase 3 (a host system error with Ctrl+C held)", &|seen| {
            seen.presses == after_stop && seen.down == 0 && seen.stray == 0 && UP.load(Ordering::Acquire) == 0 && dma() == 0
        }) {
            return false;
        }
        kprintln!("[xhci] mock selftest: controller stopped with keys held: released, 0 DMA buffers kept");
    }
    kprintln!(
        "MAKEPADOS_XHCI_MOCK_GATE_PASS: epoch={} hub_children={} kbd=ok rollover=ok mouse=ok unplug_releases=ok replug=ok dma_leak=0 stop_releases={}",
        bi.boot_epoch,
        SHAPE[3],
        if stop_tested { "ok" } else { "not_run" }
    );
    true
}
