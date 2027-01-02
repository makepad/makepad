//! The rear USB-B port as a USB device: the DWC3 at `0xfe80_0000` in peripheral mode,
//! driven by `makepad_os_dwc3_gadget`.
//!
//! Nothing is powered, clocked or spawned until an app first connects. One kernel thread
//! off core 0 then owns the controller. It sleeps on `WAKE`, which the controller's interrupt,
//! an app's call and a forwarded device bump. Without the interrupt it polls while the port is
//! on: every millisecond with traffic, every 4 ms on a quiet bus, every 20 ms without a host.
//! Waits of the bring-up and the driver sleep instead of spinning.
//!
//! Apps reach only the port's queues (`call`), under a sleeping mutex held for a copy of at
//! most `CALL_MAX` bytes and never across a register access or a wait.
//!
//! A device on the front port can take the place of the port's own functions: the front
//! thread's class drivers let go of it (`usb_class::passthrough`) and this thread forwards it
//! (`dwc3_gadget::passthrough`). Each packet's completion wakes the thread that waits for it;
//! without the interrupts both look again every 50 us while packets move.
//!
//! The front USB-A host is the other controller, on the other PHY. The two share the USB3
//! power domain and bus, which `usb3_prepare` only ever turns on. A device tree that makes
//! this port a host keeps it one, and the gadget answers `ENODEV`.

use super::dho900_hw::{DeviceLine, KernelClock, KernelDmaBuf, KernelMmio};
use super::dwc3_usb::{Arm64UsbPlatform, UsbDma};
use super::sched_arm64::{self, KMutex};
use super::timer;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::drv::{irq::Progress, resources::Generation, Clock, DmaAlloc};
use makepad_os_core::hal::HalError;
use makepad_os_core::lockdep::rank;
use makepad_os_dwc3_gadget::dwc3_dev::{events_pending, halt, mask_events, Dwc3Device, Dwc3Dma, OTG_BASE};
use makepad_os_dwc3_gadget::gadget::{Error, IsoPacket, IsoStatus, Result as GadgetResult};
use makepad_os_dwc3_gadget::otg0;
use makepad_os_dwc3_gadget::passthrough::FrontUsbHost;
use makepad_os_dwc3_gadget::port::{self, FrontDeviceInfo, FrontHub, GadgetPort, GadgetWorker, OnDemand, PortAccess, Protection};
use makepad_os_dwc3_gadget::usb2::{SetupPacket, Speed};
use makepad_os_rk3399_soc::pmu;
use makepad_os_core::safe_hw::UsbError;
use makepad_os_core::usb::UsbSpeed;
use makepad_os_usb_class::passthrough::{self as front, PassDevice};
use makepad_os_usb_class::{registry, Platform};

/// This port's number in `usb3_prepare` and `usb3_reachable`.
const CONTROLLER: usize = 1;
/// The front port's, whose devices this port can forward.
const FRONT_CONTROLLER: u8 = 0;
/// Between two looks while forwarded packets move.
const TRAFFIC_NS: u64 = 50_000;
const _: () = assert!(Protection::OsStore as u8 == registry::PROTECTED_STORE && Protection::UplinkNet as u8 == registry::PROTECTED_UPLINK);

static PORT: KMutex<Option<GadgetPort>, { rank::KMUTEX_USB }> = KMutex::new(None);
/// The device tree leaves the port to the gadget.
static AVAILABLE: AtomicBool = AtomicBool::new(false);
static LAUNCHED: AtomicBool = AtomicBool::new(false);
/// The controller's registers were in use, so `quiesce` must halt it.
static STARTED: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static WAKE: AtomicU32 = AtomicU32::new(0);
/// Moves with each packet that matches the trigger rule.
static MATCHED: AtomicU32 = AtomicU32::new(0);

fn packet_matched() {
    MATCHED.fetch_add(1, Ordering::Release);
    Arm64UsbPlatform::wake(&MATCHED);
}

/// `port::OP_TRIGGER_WAIT`, asleep until a packet matches.
fn wait_for_match(data: &mut [u8]) -> i64 {
    let Some(wait) = port::TriggerWait::parse(data) else { return port::EINVAL };
    let end = timer::monotonic_ns().saturating_add(wait.timeout_ns);
    loop {
        let word = MATCHED.load(Ordering::Acquire);
        let answer = port::call(&SharedPort, &FrontPort, port::OP_TRIGGER_WAIT, 0, data);
        let left = end.saturating_sub(timer::monotonic_ns());
        if answer != 0 || left == 0 { return answer; }
        Arm64UsbPlatform::wait(&MATCHED, word, Some(left));
    }
}

/// SPI 105 (INTID 137), level high: the controller `usb@fe800000`, not the wrapper node around
/// it with the same address.
pub(super) static GADGET_LINE: DeviceLine = DeviceLine::new("usb-gadget", "fe800000", 105, gadget_irq).compatible("snps,dwc3");

/// The events stay for the port's thread, masked until it has taken them.
#[cfg_attr(relax, makepad::irq_context)]
fn gadget_irq(_: Generation) -> Progress {
    let regs = KernelMmio::new(OTG_BASE);
    let raised = events_pending(&regs);
    mask_events(&regs, true);
    GADGET_LINE.fire();
    WAKE.fetch_add(1, Ordering::Release);
    Arm64UsbPlatform::wake(&WAKE);
    if raised { Progress::Useful(1) } else { Progress::Empty }
}

struct SharedPort;
impl PortAccess for SharedPort {
    fn with<R>(&self, f: impl FnOnce(&mut GadgetPort) -> R) -> R {
        f(PORT.lock().get_or_insert_with(GadgetPort::default))
    }
}

struct FrontPort;
impl FrontHub for FrontPort {
    fn list(&self) -> Vec<FrontDeviceInfo> {
        registry::pass_candidates::<Arm64UsbPlatform>(FRONT_CONTROLLER)
            .iter()
            .map(|c| FrontDeviceInfo {
                dev_id: c.summary.dev_id,
                vendor: c.summary.vendor,
                product: c.summary.product,
                class: c.kind[0],
                subclass: c.kind[1],
                protocol: c.kind[2],
                speed: c.summary.speed,
                root_port: c.summary.root_port,
                route: c.summary.route,
                depth: c.summary.depth,
                bound: c.summary.bound,
                protected: Protection::from_wire(c.protected).unwrap_or_default(),
                name: c.name,
            })
            .collect()
    }
    fn protect(&self, dev_id: u32, reason: Protection) -> i64 {
        registry::mark_protected::<Arm64UsbPlatform>(dev_id, reason as u8).into()
    }
    fn claim(&self, dev_id: u32) -> GadgetResult<Box<dyn FrontUsbHost>> {
        match PassDevice::claim(dev_id, &WAKE) {
            Ok(device) => Ok(Box::new(FrontDevice(device))),
            Err(e) => {
                kprintln!("[usb-dev] front device {} cannot be forwarded: {}", dev_id, e);
                Err(match -e {
                    registry::ENODEV => Error::Disconnected,
                    registry::EBUSY => Error::Invalid,
                    registry::ETIMEDOUT => Error::Timeout,
                    _ => Error::Hardware,
                })
            }
        }
    }
}

struct FrontDevice(PassDevice<Arm64UsbPlatform>);
impl FrontUsbHost for FrontDevice {
    fn speed(&self) -> Speed {
        match self.0.speed() {
            UsbSpeed::Low | UsbSpeed::Full => Speed::Full,
            _ => Speed::High,
        }
    }
    fn is_connected(&self) -> bool {
        self.0.is_connected()
    }
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8]) -> Result<usize, UsbError> {
        self.0.control(setup, data)
    }
    fn configure_endpoints(&mut self, config: &[u8]) -> Result<(), UsbError> {
        self.0.configure(config)
    }
    fn set_interface(&mut self, interface: u8, setting: u8) -> Result<(), UsbError> {
        self.0.set_interface(interface, setting)
    }
    fn reset_endpoint(&mut self, address: u8) -> Result<(), UsbError> {
        self.0.reset_endpoint(address)
    }
    fn poll_in(&mut self, address: u8, buf: &mut [u8]) -> Result<Option<usize>, UsbError> {
        self.0.poll_in(address, buf)
    }
    fn poll_out(&mut self, address: u8, data: &[u8]) -> Result<Option<usize>, UsbError> {
        self.0.poll_out(address, data)
    }
    fn carries_iso(&self) -> bool {
        true
    }
    fn iso_in(&mut self, address: u8, buf: &mut [u8]) -> Result<Option<IsoPacket>, UsbError> {
        let packet = self.0.iso_in(address, buf)?;
        Ok(packet.map(|p| {
            let status = match p.status {
                front::IsoStatus::Ok => IsoStatus::Ok,
                front::IsoStatus::Missed => IsoStatus::Missed,
                front::IsoStatus::Error => IsoStatus::Error,
            };
            IsoPacket { len: p.len, status, behind: p.behind }
        }))
    }
    fn iso_out(&mut self, address: u8, data: &[u8]) -> Result<bool, UsbError> {
        self.0.iso_out(address, data)
    }
}

struct GadgetDma;
impl DmaAlloc for GadgetDma {
    type Buf = KernelDmaBuf;
    fn alloc(&mut self, bytes: usize, below_4g: bool) -> Result<KernelDmaBuf, HalError> {
        UsbDma.alloc(bytes, below_4g)
    }
    fn free(&mut self, buf: KernelDmaBuf) {
        UsbDma.free(buf)
    }
}
impl Dwc3Dma for GadgetDma {
    fn dsb_osh(&self) {
        // SAFETY: a barrier has no other effect.
        unsafe { core::arch::asm!("dsb osh", options(nostack, preserves_flags)) };
    }
}

/// Gives the core away for waits long enough to be worth a switch.
struct SleepClock;
impl Clock for SleepClock {
    fn now_ns(&self) -> u64 {
        timer::monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        if ns < 1_000_000 {
            return KernelClock.wait(ns);
        }
        let end = timer::monotonic_ns().saturating_add(ns);
        loop {
            let left = end.saturating_sub(timer::monotonic_ns());
            if left == 0 {
                return;
            }
            // Nothing wakes this word: only the time passes.
            let word = AtomicU32::new(0);
            Arm64UsbPlatform::wait(&word, 0, Some(left));
        }
    }
}

/// Called once USB may start: `host` when the device tree makes this port a host.
pub fn init(host: bool) {
    AVAILABLE.store(!host, Ordering::Release);
}

/// One operation of `makepad_os_dwc3_gadget::port` for the PAL.
pub fn call(op: u32, arg: u32, data: &mut [u8]) -> i64 {
    if !AVAILABLE.load(Ordering::Acquire) || STOP.load(Ordering::Acquire) {
        return port::ENODEV;
    }
    if matches!(op, port::OP_CONNECT | port::OP_PASSTHROUGH_ATTACH) && !launch() {
        return port::EAGAIN;
    }
    if op == port::OP_TRIGGER_WAIT { return wait_for_match(data); }
    let result = port::call(&SharedPort, &FrontPort, op, arg, data);
    // Input taken out makes room for what the host still holds.
    if op == port::OP_RECEIVE && result > 0 || matches!(
        op,
        port::OP_CONNECT | port::OP_DISCONNECT | port::OP_INPUT | port::OP_PASSTHROUGH_ATTACH | port::OP_PASSTHROUGH_DETACH | port::OP_TRIGGER_RULE
    ) {
        WAKE.fetch_add(1, Ordering::Release);
        Arm64UsbPlatform::wake(&WAKE);
    }
    result
}

fn launch() -> bool {
    if LAUNCHED.swap(true, Ordering::AcqRel) {
        return true;
    }
    let spawned = sched_arm64::off_boot_core()
        .and_then(|core| sched_arm64::spawn_kernel_thread(run, core::ptr::null_mut(), Some(core)));
    if spawned.is_none() {
        LAUNCHED.store(false, Ordering::Release);
        kprintln!("[usb-dev] no thread for the port");
    }
    spawned.is_some()
}

/// Power, clocks and PHY role, each read back before the first controller access: a
/// register access to a gated or reset block would stall the core for good.
fn open() -> GadgetResult<Dwc3Device<KernelMmio, GadgetDma, SleepClock>> {
    let grf = KernelMmio::new(otg0::GRF_BASE);
    let ready = super::rk3399_boot::usb3_prepare(CONTROLLER).is_some()
        && otg0::prepare(&grf, &KernelMmio::new(otg0::CRU_BASE), &SleepClock)
        && pmu::usb3_reachable(&super::rk3399_boot::soc_mmio(), CONTROLLER);
    if !ready {
        kprintln!("[usb-dev] the port's power, clocks or PHY did not come up");
        return Err(Error::Hardware);
    }
    if STOP.load(Ordering::Acquire) {
        return Err(Error::Disconnected);
    }
    STARTED.store(true, Ordering::Release);
    let device = Dwc3Device::new(KernelMmio::new(OTG_BASE), GadgetDma, SleepClock);
    match &device {
        Ok(_) => kprintln!("[usb-dev] device mode at {:#x}, cable={}", OTG_BASE, otg0::cable(&grf)),
        Err(e) => kprintln!("[usb-dev] device mode at {:#x} failed: {:?}", OTG_BASE, e),
    }
    device
}

extern "C" fn run(_: *mut u8) {
    let grf = KernelMmio::new(otg0::GRF_BASE);
    let mut worker = GadgetWorker::default();
    worker.hub = Some(Box::new(FrontPort));
    worker.engine.telemetry.clock = Some(timer::monotonic_ns);
    worker.engine.telemetry.on_match = Some(packet_matched);
    let mut transport = OnDemand::new(open);
    let mut last = timer::monotonic_ns();
    while !STOP.load(Ordering::Acquire) {
        let seq = WAKE.load(Ordering::Acquire);
        worker.cable = STARTED.load(Ordering::Acquire).then(|| otg0::cable(&grf));
        let elapsed = (timer::monotonic_ns().saturating_sub(last) / 1_000_000) as u32;
        last = last.saturating_add(u64::from(elapsed) * 1_000_000);
        // The line belongs to a controller that is powered: `open` has run.
        let line = STARTED.load(Ordering::Acquire) && GADGET_LINE.can_park();
        worker.event_driven = line;
        let next = worker.turn(&SharedPort, &mut transport, elapsed);
        let Some(ms) = next else {
            Arm64UsbPlatform::wait(&WAKE, seq, None);
            continue;
        };
        if !line {
            Arm64UsbPlatform::wait(&WAKE, seq, Some((u64::from(ms) * 1_000_000).max(TRAFFIC_NS)));
            continue;
        }
        if ms == 0 {
            sched_arm64::yield_now();
            continue;
        }
        let regs = KernelMmio::new(OTG_BASE);
        let (fired, start, timeout) = (GADGET_LINE.fired(), timer::monotonic_ns(), (u64::from(ms) * 1_000_000).min(GADGET_LINE.idle_ns()));
        mask_events(&regs, false);
        Arm64UsbPlatform::wait(&WAKE, seq, Some(timeout));
        GADGET_LINE.waited(fired, timer::monotonic_ns().saturating_sub(start) >= timeout, events_pending(&regs));
    }
}

/// For a kexec, with the other cores parked: drop off the bus and stop the controller's DMA,
/// by its registers alone. False when it did not confirm; the caller resets the machine.
pub fn quiesce() -> bool {
    STOP.store(true, Ordering::Release);
    if !STARTED.load(Ordering::Acquire) {
        return true;
    }
    // A parked worker may have left the controller in its reset pulse.
    pmu::usb3_reachable(&super::rk3399_boot::soc_mmio(), CONTROLLER)
        && halt(&KernelMmio::new(OTG_BASE), &KernelClock, 20_000_000).is_ok()
}
