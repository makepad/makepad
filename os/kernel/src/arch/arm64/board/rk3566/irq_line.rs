//! Interrupts of the SoC's devices that a thread sleeps on, after the RK3399 board's `DeviceLine`.
//!
//! Every line is level-high and masked at the GIC but for the time a thread waits. The interrupt masks it
//! again and wakes the thread, which alone looks at the device and quiets it. So no device can hold up a
//! core, whatever it does, and no handler touches its registers.
//!
//! [`I2S1`] and [`PDM`] are the exceptions. Their FIFOs hold 0.67 ms and 8 ms, so `live_speaker` and `live_mic`
//! serve them in the interrupt itself and have their own guards against a line that stays up. Their threads only
//! sleep here.
//!
//! Another device needs a `static` here, its place in [`LINES`], and a [`DeviceLine::park`] in its driver where
//! that polls.
#![forbid(unsafe_code)]

use super::{headless, sdio::CardIrq};
use crate::arch::arm64::{irq, sched_arm64};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::{dtb::DtbView, sync::ServiceWake};
use makepad_os_rk3399_soc::irq_line::IrqLine;

/// The Wi-Fi chip's SDIO host: GIC_SPI 99. Its thread sleeps here for everything else too, see
/// [`DeviceLine::wake`].
pub static SDMMC1: DeviceLine = DeviceLine::new("sdmmc1", "fe2c0000", 99);

/// The USB-C port's controller, USB3_0: GIC_SPI 169.
pub static USB_OTG: DeviceLine = DeviceLine::new("usb-otg", "fcc00000", 169);
/// The eMMC's controller: GIC_SPI 19. Whoever has the card sleeps here, see `headless`.
pub static EMMC: DeviceLine = DeviceLine::new("emmc", "fe310000", 19);
/// The speaker's transmitter: GIC_SPI 53. Unmasked for as long as the speaker is on.
#[cfg(feature = "board-microduck")]
pub static I2S1: DeviceLine = DeviceLine::new("i2s1", "fe410000", 53);
/// The microphones' receiver: GIC_SPI 76. Unmasked for as long as somebody listens.
#[cfg(feature = "board-microduck")]
pub static PDM: DeviceLine = DeviceLine::new("pdm", "fe440000", 76);
/// The H.264 encoder: GIC_SPI 140. Its thread sleeps here between pictures too, see `vepu_stream`.
#[cfg(feature = "board-microduck")]
pub static VEPU540: DeviceLine = DeviceLine::new("vepu540", "fdf40000", 140);
/// The head camera's capture, VICAP: GIC_SPI 146. Its MMU shares the line and keeps its own interrupts masked.
#[cfg(feature = "board-microduck")]
pub static VICAP: DeviceLine = DeviceLine::new("vicap", "fdfe0000", 146);

static LINES: &[&DeviceLine] = &[
    &SDMMC1,
    &USB_OTG,
    &EMMC,
    #[cfg(feature = "board-microduck")]
    &I2S1,
    #[cfg(feature = "board-microduck")]
    &PDM,
    #[cfg(feature = "board-microduck")]
    &VEPU540,
    #[cfg(feature = "board-microduck")]
    &VICAP,
];

/// One shared peripheral interrupt and the one thread that sleeps on it.
///
/// Every wait has a timeout and ends with a look at the device, so a line that reports nothing costs time and
/// never progress.
pub struct DeviceLine {
    name: &'static str,
    irq: IrqLine,
    /// The interrupt controller runs.
    registered: AtomicBool,
    /// Interrupts taken, and waits whose whole time passed before the device turned out to be ready: an
    /// interrupt that did not come. Both wrap.
    fired: AtomicU32,
    missed: AtomicU32,
    wake: ServiceWake,
}

impl DeviceLine {
    /// `unit`: the address in the device's node, `spi` as device trees number it: INTID 32 + `spi`.
    pub const fn new(name: &'static str, unit: &'static str, spi: u16) -> Self {
        Self { name, irq: IrqLine { unit, compatible: None, intid: 32 + spi }, registered: AtomicBool::new(false), fired: AtomicU32::new(0), missed: AtomicU32::new(0), wake: ServiceWake::new() }
    }

    pub const fn intid(&self) -> u32 { self.irq.intid as u32 }

    /// Whether the device's node in the tree has this interrupt, level-high.
    pub fn is_named_in(&self, dtb: &DtbView) -> bool { self.irq.named_in(dtb) }

    /// Takes the line into use. The number is the SoC's own, so a device tree that does not have it is only
    /// reported.
    fn register_from_dtb(&self, dtb: &DtbView) {
        let confirmed = self.is_named_in(dtb);
        kprintln!("[irq] {}: INTID {}{}", self.name, self.intid(), if confirmed { "" } else { ", which the device tree does not say" });
        self.registered.store(true, Ordering::Release);
    }

    /// Whether this thread may sleep here. False before the interrupt controller and the threads run, on a
    /// real-time thread, with interrupts masked and after a fault: then the device is polled.
    pub fn can_park(&self) -> bool {
        self.registered.load(Ordering::Acquire) && sched_arm64::thread_current() != 0 && sched_arm64::thread_is_rt() == 0 && !irq::is_masked() && !headless::faulted()
    }

    /// For the interrupt, with the line masked.
    fn fire(&self) {
        self.fired.fetch_add(1, Ordering::Relaxed);
        self.wake();
    }

    /// Ends the thread's wait, or its next one, for a reason that is not the device's. What the thread is to
    /// find has to be there first.
    pub fn wake(&self) { self.wake.notify(|word| { sched_arm64::futex_wake(word, 1); }); }

    /// Interrupts taken, and those that should have come.
    pub fn counts(&self) -> (u32, u32) { (self.fired.load(Ordering::Relaxed), self.missed.load(Ordering::Relaxed)) }

    /// Sleeps until the line fires or [`DeviceLine::wake`], `timeout_ns` at most. `unmask` lets the device raise
    /// the line; `ready` then looks at it, and nobody sleeps if there is something already. Anything from
    /// before this call and since the last one's end counts too. After [`DeviceLine::can_park`] only.
    pub fn park(&self, timeout_ns: u64, unmask: impl FnOnce(), ready: impl Fn() -> bool) {
        let mut timed_out = false;
        self.wake.wait_device(|| { unmask(); irq::unmask_line(self.intid()); }, &ready, |word, armed| timed_out = wait(word, armed, timeout_ns));
        irq::mask_line(self.intid());
        if timed_out && ready() { self.missed.fetch_add(1, Ordering::Relaxed); }
    }

    /// Sleeps until [`DeviceLine::wake`], `timeout_ns` at most, and lets the device be.
    pub fn sleep(&self, timeout_ns: u64) { self.wake.wait(|word, armed| { wait(word, armed, timeout_ns); }); }
}

/// True if the time passed.
fn wait(word: *const u32, armed: u32, timeout_ns: u64) -> bool {
    const ETIMEDOUT: i32 = -110;
    sched_arm64::futex_wait(word, armed, i64::try_from(timeout_ns).unwrap_or(i64::MAX)) == ETIMEDOUT
}

impl CardIrq for DeviceLine {
    fn can_park(&self) -> bool { self.can_park() }
    fn park(&self, timeout_ns: u64, unmask: &dyn Fn(), ready: &dyn Fn() -> bool) { self.park(timeout_ns, unmask, ready) }
    fn sleep(&self, timeout_ns: u64) { self.sleep(timeout_ns) }
}

/// Once the interrupt controller runs.
pub fn register(dtb: &DtbView) {
    for line in LINES { line.register_from_dtb(dtb); }
}

/// The top half of every line: masks it and wakes its thread, or serves the sound. False for an interrupt that is none of them.
#[cfg_attr(relax, makepad::irq_context)]
pub fn handle_irq(intid: u32) -> bool {
    #[cfg(feature = "board-microduck")]
    if intid == I2S1.intid() {
        super::live_speaker::on_irq();
        return true;
    }
    #[cfg(feature = "board-microduck")]
    if intid == PDM.intid() {
        super::live_mic::on_irq();
        return true;
    }
    let Some(line) = LINES.iter().find(|line| line.intid() == intid) else { return false };
    irq::mask_line(intid);
    line.fire();
    true
}
