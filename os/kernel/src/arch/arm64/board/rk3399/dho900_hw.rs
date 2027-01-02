//! Live bare-metal Rigol DHO900 peripheral bring-up:
//! - Front-panel MCU over UART0 (`0xff18_0000`, 1.5 Mbaud 8N1, 27 keys, 7 knobs, 19 LEDs, power cancel)
//! - FocalTech FT5422 capacitive touchscreen over I2C2 (`0xff12_0000`, `0x38`, `GPIO4_A6`/`GPIO4_A7`)
//! - Mali-T860 MP4 GPU (`0xff9a_0000`) power-on and identification
//! - RK3399 PCIe Gen2x2 RC (`0xf800_0000`/`0xfd00_0000`) + Xilinx XDMA (`10ee:7022`) + FPGA probe
//! - Shared `VirtioInputEvent` queue and live interactive oscilloscope state for `dho900_display` and `pal_arm64`.

use makepad_os_usb_class::rk3399::{fpga as dho900_fpga, input as dho900_input, soc as makepad_os_rk3399_soc, mali as makepad_os_mali, pcie as rk3399_pcie_xdma};
use super::{dwc3_usb::has_arg, mm_heap, mmu, pstore_console, rk3399_boot::{soc_mmio, PhysMmio}, sched_arm64, timer};
use crate::drv::irq::{Handler, MissedIrqs, DEVICES};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use dho900_fpga::{
    acq_tpu_wpu::{self as acq, CaptureConfig, FrameError, FrameSource, Levels, Timebase, Trigger, HEADER_WORDS},
    adc_spu::{
        self, reg::{ADC_CLK_COUNT, ADC_CTRL, CORE_ALIGN, DDR_STATUS, FRAME_CTRL, SCU_CTRL, SCU_MODE, SPU_CTRL},
        AdcRegs, ColdBootError, ColdBootHw, ColdBootInputs, Outcome, Step, DDR_INIT_PASS, DEFAULT_LANE_DELAY, LANES,
    },
    afe_rt1642::Rt1642,
    bus::{Fpga, FpgaBus, GpioBus as FpgaGpioBus, MmioFpga, Pin as FpgaPin, SpiBus, SpiError},
    fpga_boot::{BootConfig, BootError, FpgaLink, LinkError, REG_DNA_HI, REG_DNA_LO, REG_VERSION, VERSION_FACTORY, VERSION_MAIN},
    periph_blocks::{dvm, xadc_decode, XADC},
    pll_lmx2582::{self, PLL_TABLE},
};
use dho900_input::{
    frontpanel::{FrontPanel, Key, Knob, Leds, PanelEvent, RunLed, BAUD, to_virtio as panel_to_virtio},
    ft5422::{reg as ft_reg, Ft5422, TouchEvent, Transform, CHIP_FT5422, I2C_ADDR},
    uart::{bits as uart_bits, reg as uart_reg, Dw8250, UART0_BASE},
    GpioBus as InputGpioBus, I2cBus as InputI2cBus, I2cError, Pin as InputPin, UartBus,
};
use super::sched_arm64::KMutex;
use makepad_os_core::{
    abi::{PciAddr, PciBar, PciDeviceDesc, VirtioInputEvent, VA_MMIO_BASE},
    drv::{irq::{Progress, RouteId}, resources::{self, DeviceId, Generation}, Clock, DmaMem, Mmio},
    dtb::DtbView,
    lockdep::rank,
    safe_hw::{drain_bounded, poll_bounded},
    sync::{RankedIrqSpinLock, ServiceWake},
};
use makepad_os_rk3399_soc::{
    cru_grf::{configure_pcie_clocks, hiword, Cru, Grf, PinFunc, PllId, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, CRU_SOFTRST_CON0, GRF_BASE},
    gpio::{dho900 as board_pins, Gpio, Pin as SocPin, INTEN, INTMASK, INTTYPE_LEVEL, INT_POLARITY, PORTA_EOI, RAW_INTSTATUS},
    irq_line::IrqLine,
    i2c::{I2c, I2cBus as SocI2cBus, CLKDIV as I2C_CLKDIV, I2C2_BASE},
    mmio::MmioSpace,
    pmu::{IDLE_GPU, PD_GPU},
    spi::{Spi, SpiMode, SPI1_BASE},
    SocError,
};
use makepad_os_mali::{GpuAlloc, GpuBuf, MaliDevice, GPU_BASE as MALI_GPU_BASE};
use rk3399_pcie_xdma::{
    pcie_rc::{client, ecam_offset, APB_BASE, AXI_BASE, GRF_BASE as PCIE_GRF_BASE, MEM_BASE, XDMA_DEVICE, XDMA_VENDOR},
    xdma::{regs as xdma_regs, Bar1Bus, Completion, DmaRing, Xdma},
    EndpointBars, PcieBoard, PcieError, PcieRc, PcieResets,
};

// --- MMIO / Clock / GPIO / I2C adapters ---------------------------------------------------------

/// What `futex_wait` returns when its timeout passed.
pub(super) const ETIMEDOUT: i32 = -110;
/// And when the word had changed before it slept.
const EAGAIN: i32 = -11;

pub(super) struct KernelMmio {
    base_va: u64,
}

impl KernelMmio {
    pub(super) const fn new(pa: u64) -> Self {
        Self { base_va: VA_MMIO_BASE + pa }
    }
}

impl Mmio for KernelMmio {
    fn r8(&self, off: u32) -> u8 {
        unsafe { ((self.base_va + u64::from(off)) as *const u8).read_volatile() }
    }
    fn r16(&self, off: u32) -> u16 {
        unsafe { ((self.base_va + u64::from(off)) as *const u16).read_volatile() }
    }
    fn r32(&self, off: u32) -> u32 {
        unsafe { ((self.base_va + u64::from(off)) as *const u32).read_volatile() }
    }
    fn w8(&self, off: u32, v: u8) {
        unsafe { ((self.base_va + u64::from(off)) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, off: u32, v: u16) {
        unsafe { ((self.base_va + u64::from(off)) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, off: u32, v: u32) {
        unsafe { ((self.base_va + u64::from(off)) as *mut u32).write_volatile(v) }
    }
}

pub(super) struct KernelClock;

impl Clock for KernelClock {
    fn now_ns(&self) -> u64 {
        timer::monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        timer::delay_us(ns.div_ceil(1000));
    }
}

// --- Device interrupt lines -----------------------------------------------------------------------

/// The line is not in use: not in this board's device tree, turned off, or given up.
const LINE_OFF: u8 = 0;
/// The device tree names the line; its first sleeper attaches it.
const LINE_NAMED: u8 = 1;
const LINE_ATTACHING: u8 = 2;
const LINE_LIVE: u8 = 3;

/// One device's shared peripheral interrupt and the one thread that sleeps on it.
///
/// Every wait has a timeout and ends with a look at the device, so a line that is masked, noisy
/// or miswired costs time and never progress. After `MissedIrqs::LIMIT` completions it did not
/// report, the line is retired and its device polled again, as before a thread can sleep and on
/// the fatal path.
pub(super) struct DeviceLine {
    name: &'static str,
    irq: IrqLine,
    handler: Handler,
    state: AtomicU8,
    /// Interrupts taken since boot; wraps.
    fired: AtomicU32,
    missed: MissedIrqs,
    wake: ServiceWake,
}

impl DeviceLine {
    /// `node`: the device's `unit-address` in the board's device tree, `spi` as it numbers the
    /// interrupt: INTID 32 + `spi`.
    pub(super) const fn new(name: &'static str, node: &'static str, spi: u16, handler: Handler) -> Self {
        Self {
            name, irq: IrqLine { unit: node, compatible: None, intid: 32 + spi }, handler, state: AtomicU8::new(LINE_OFF),
            fired: AtomicU32::new(0), missed: MissedIrqs::new(), wake: ServiceWake::new(),
        }
    }

    /// Only a node of this `compatible` is the device's.
    pub(super) const fn compatible(mut self, compatible: &'static str) -> Self {
        self.irq.compatible = Some(compatible);
        self
    }

    pub(super) fn intid(&self) -> u32 { u32::from(self.irq.intid) }

    /// The kernel's id for this device: the RK3399's block, by interrupt.
    fn device(&self) -> DeviceId { DeviceId(0x0004_0000 | self.intid()) }

    /// Takes the line into use if the device tree this kernel booted with agrees with the
    /// driver's number, level high. Anything else stays polled.
    fn name_in(&self, dtb: &DtbView) {
        if self.irq.named_in(dtb) {
            let _ = self.state.compare_exchange(LINE_OFF, LINE_NAMED, Ordering::AcqRel, Ordering::Relaxed);
        } else {
            kprintln!("[irq] {}: the device tree does not give it INTID {}: polled", self.name, self.intid());
        }
    }

    /// Whether this thread may sleep until the line fires; attaches it the first time. False
    /// before threads run, on a Hard-RT thread and with interrupts masked, as in a handoff or
    /// after a fault.
    pub(super) fn can_park(&self) -> bool {
        let state = self.state.load(Ordering::Acquire);
        if state == LINE_OFF || state == LINE_ATTACHING { return false; }
        if sched_arm64::thread_current() == 0 || sched_arm64::thread_is_rt() != 0 || irqs_masked() || pstore_console::faulted() {
            return false;
        }
        if state == LINE_LIVE { return true; }
        if self.state.compare_exchange(LINE_NAMED, LINE_ATTACHING, Ordering::AcqRel, Ordering::Relaxed).is_err() { return false; }
        let attached = DEVICES.attach(RouteId(self.irq.intid), self.device(), Generation(1), resources::Trigger::Level, self.handler);
        match &attached {
            Ok(_) => kprintln!("[irq] {}: INTID {} attached", self.name, self.intid()),
            Err(e) => kprintln!("[irq] {}: INTID {} refused ({:?}): polled", self.name, self.intid(), e),
        }
        self.state.store(if attached.is_ok() { LINE_LIVE } else { LINE_OFF }, Ordering::Release);
        attached.is_ok()
    }

    /// For the handler, once the source is quiet: wakes the sleeper.
    pub(super) fn fire(&self) {
        self.fired.fetch_add(1, Ordering::AcqRel);
        self.wake.notify(|word| { sched_arm64::futex_wake(word, 1); });
    }

    pub(super) fn fired(&self) -> u32 { self.fired.load(Ordering::Acquire) }

    /// How long to sleep on this line while its device has nothing to do, instead of polling it.
    /// The end of such a sleep is the look that finds a line which reports nothing: soon for one
    /// that never fired, rarely for one that did.
    pub(super) fn idle_ns(&self) -> u64 {
        const UNPROVEN_NS: u64 = 100_000_000;
        const AUDIT_NS: u64 = 10_000_000_000;
        if self.fired() == 0 { UNPROVEN_NS } else { AUDIT_NS }
    }

    /// Sleeps until the line fires, `timeout_ns` at most. `unmask` enables the device's
    /// interrupt, complete on return, and `done` then looks at the device. False when it did not
    /// sleep, because there was something to look at already. After `can_park` only.
    pub(super) fn park(&self, timeout_ns: u64, unmask: impl FnOnce(), done: impl Fn() -> bool) -> bool {
        let before = self.fired();
        let mut result = None;
        self.wake.wait_device(unmask, &done, |word, armed| result = Some(sched_arm64::futex_wait(word, armed, timeout_ns as i64)));
        if result == Some(0) {
            self.missed.delivered();
        } else {
            // The line may fire before the sleep, or while a timeout wakes this thread. The device
            // is looked at first: an interrupt it raised by then has had its chance to count.
            let timed_out = result == Some(ETIMEDOUT);
            let done = timed_out && done();
            self.waited(before, timed_out, done);
        }
        result.is_some()
    }

    /// Accounts for a wait this line's handler ends, on any word: `fired` as before it, whether
    /// it lasted its whole timeout, and whether the device was then done.
    pub(super) fn waited(&self, fired: u32, timed_out: bool, done: bool) {
        if self.fired() != fired {
            self.missed.delivered();
        } else if timed_out {
            self.timed_out(done);
        }
    }

    fn timed_out(&self, done: bool) {
        if !self.missed.timed_out(done) { return; }
        self.state.store(LINE_OFF, Ordering::Release);
        let seen = DEVICES.diagnostics_of(self.device());
        let retired = DEVICES.retire(self.device(), Generation(1)).is_ok();
        kprintln!("[irq] {}: INTID {} does not report completions, polled from now on (retired {}): {:?}", self.name, self.intid(), retired, seen);
    }
}

fn irqs_masked() -> bool {
    let daif: u64;
    // SAFETY: reads this core's interrupt masks.
    unsafe { core::arch::asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    daif & (1 << 7) != 0
}

/// Names the lines the device tree confirms. Safe mode and `mkp_irq=0` in the boot arguments
/// leave every device polled.
pub(super) fn name_device_lines(dtb: &DtbView) {
    if has_arg(dtb, "mkp_irq=0") || has_arg(dtb, "mkp_safe=1") {
        kprintln!("[irq] device interrupts left off");
        return;
    }
    for line in device_lines() { line.name_in(dtb); }
}

/// A line the guest sleeps on through the PAL: it owns the device, and its handle is the line's
/// place in `GUEST_LINES`.
struct GuestLine {
    line: &'static DeviceLine,
    /// Lets the device raise the line again; complete on return.
    arm: fn(),
    /// Whether the device has something for the guest, for a line that did not say so. The GPU's
    /// jobs are the guest's to look at.
    pending: fn() -> bool,
}

/// The GPU's job, MMU and GPU interrupts, SPI 20, 21 and 19 (INTID 52, 53 and 51), level high:
/// `gpu@ff9a0000` in the board's device tree. The guest owns the job manager.
static MALI_LINE: DeviceLine = DeviceLine::new("mali-job", "ff9a0000", 20, mali_irq);
static MALI_MMU_LINE: DeviceLine = DeviceLine::new("mali-mmu", "ff9a0000", 21, mali_mmu_irq);
static MALI_GPU_LINE: DeviceLine = DeviceLine::new("mali-gpu", "ff9a0000", 19, mali_gpu_irq);

static GUEST_LINES: [GuestLine; 5] = [
    GuestLine { line: &MALI_LINE, arm: || super::irq::unmask_line(MALI_LINE.intid()), pending: || false },
    GuestLine { line: &MALI_MMU_LINE, arm: || super::irq::unmask_line(MALI_MMU_LINE.intid()), pending: || false },
    GuestLine { line: &MALI_GPU_LINE, arm: || super::irq::unmask_line(MALI_GPU_LINE.intid()), pending: || false },
    GuestLine { line: &super::dho900_display::VOPL_LINE, arm: super::dho900_display::arm_panel_frame_start, pending: super::dho900_display::panel_frame_started },
    GuestLine { line: &UART0_LINE, arm: arm_panel_rx, pending: panel_rx_ready },
];

/// The job manager's status is the guest's to read and clear, so the line is masked at the
/// interrupt controller until it acknowledges.
#[cfg_attr(relax, makepad::irq_context)]
fn mali_irq(_: Generation) -> Progress {
    super::irq::mask_line(MALI_LINE.intid());
    MALI_LINE.fire();
    Progress::Useful(1)
}

/// A fault ends the sleep on the job interrupt: the guest looks at both there.
#[cfg_attr(relax, makepad::irq_context)]
fn mali_mmu_irq(_: Generation) -> Progress {
    super::irq::mask_line(MALI_MMU_LINE.intid());
    MALI_MMU_LINE.fire();
    MALI_LINE.fire();
    Progress::Useful(1)
}

#[cfg_attr(relax, makepad::irq_context)]
fn mali_gpu_irq(_: Generation) -> Progress {
    super::irq::mask_line(MALI_GPU_LINE.intid());
    MALI_GPU_LINE.fire();
    MALI_LINE.fire();
    Progress::Useful(1)
}

/// The handle for interrupt `source` if the guest may wait on it; attaches it.
pub(in crate::arch::arm64) fn guest_line(source: u32) -> Option<u32> {
    GUEST_LINES.iter().position(|g| g.line.intid() == source && g.line.can_park()).map(|i| i as u32)
}

/// Sleeps until the line's count differs from `last_seq`: the count, or a negative errno.
/// `-EINTR` when the device has something the line did not report.
pub(in crate::arch::arm64) fn guest_line_wait(handle: u32, last_seq: u32, timeout_ns: i64) -> i64 {
    let Some(GuestLine { line, pending, .. }) = GUEST_LINES.get(handle as usize) else { return -19 };
    let fired = || line.fired() != last_seq;
    if !fired() {
        if !line.can_park() { return -19; }
        let start = timer::monotonic_ns();
        line.park(timeout_ns as u64, || {}, || fired() || pending());
        if !fired() {
            let late = timeout_ns >= 0 && timer::monotonic_ns().saturating_sub(start) >= timeout_ns as u64;
            return if late { i64::from(ETIMEDOUT) } else { -4 };
        }
    }
    i64::from(line.fired())
}

/// Enables the line again; the write has reached the controller on return.
pub(in crate::arch::arm64) fn guest_line_ack(handle: u32) -> bool {
    let Some(guest) = GUEST_LINES.get(handle as usize).filter(|g| g.line.can_park()) else { return false };
    (guest.arm)();
    true
}

/// The front panel's UART0, SPI 99 (INTID 131), level high: `serial@ff180000`.
static UART0_LINE: DeviceLine = DeviceLine::new("uart0", "ff180000", 99, uart0_irq);

/// The receive interrupt goes off until its reader, the guest or `input_worker`, has emptied the
/// FIFO and arms it again.
#[cfg_attr(relax, makepad::irq_context)]
fn uart0_irq(_: Generation) -> Progress {
    let uart = KernelMmio::new(UART0_BASE);
    let ready = uart.r32(uart_reg::LSR) & uart_bits::LSR_DR != 0;
    // The receive timeout of an empty FIFO is only cleared by a read.
    if !ready { let _ = uart.r32(uart_reg::RBR_THR_DLL); }
    uart.w32(uart_reg::IER_DLH, 0);
    let _ = uart.r32(uart_reg::IER_DLH);
    UART0_LINE.fire();
    if kernel_reads_panel() { INPUT_WORK.wake(); }
    if ready { Progress::Useful(1) } else { Progress::Empty }
}

fn arm_panel_rx() {
    let uart = KernelMmio::new(UART0_BASE);
    uart.w32(uart_reg::IER_DLH, uart_bits::IER_RX);
    let _ = uart.r32(uart_reg::IER_DLH);
}

fn panel_rx_ready() -> bool { KernelMmio::new(UART0_BASE).r32(uart_reg::LSR) & uart_bits::LSR_DR != 0 }

/// The console's UART2, SPI 100 (INTID 132), level high: `serial@ff1a0000`.
static UART2_LINE: DeviceLine = DeviceLine::new("uart2", "ff1a0000", 100, uart2_irq);

#[cfg_attr(relax, makepad::irq_context)]
fn uart2_irq(_: Generation) -> Progress {
    let raised = super::uart8250::tx_interrupt();
    UART2_LINE.fire();
    if raised { Progress::Useful(1) } else { Progress::Empty }
}

/// From a thread, once there are threads: the console's text goes out by interrupt.
pub(super) fn attach_console_line() {
    if UART2_LINE.can_park() { super::uart8250::use_tx_irq(true); }
}

/// GPIO4, SPI 18 (INTID 50), level high: `gpio@ff790000`. Only the touch controller's pin is
/// ever unmasked in it.
static TOUCH_LINE: DeviceLine = DeviceLine::new("touch", "ff790000", 18, touch_irq);

/// The edge stays latched for `input_worker` ([`take_touch_irq_edge`]); the pin is masked until
/// it sleeps again.
#[cfg_attr(relax, makepad::irq_context)]
fn touch_irq(_: Generation) -> Progress {
    let latched = touch_edge_latched();
    mask_touch_irq(true);
    TOUCH_LINE.fire();
    INPUT_WORK.wake();
    if latched { Progress::Useful(1) } else { Progress::Empty }
}

fn device_lines() -> [&'static DeviceLine; 14] {
    [
        &MALI_LINE, &MALI_MMU_LINE, &MALI_GPU_LINE, &UART0_LINE, &UART2_LINE, &TOUCH_LINE, &super::rk3399_sd::LINE, &super::gmac_safe::LINE,
        &super::dho900_display::HDMI_LINE, &super::dho900_display::HPD_LINE, &super::dho900_display::VOPL_LINE, &super::vepu::LINE,
        &super::dwc3_usb::XHCI_LINE, &super::dwc3_gadget::GADGET_LINE,
    ]
}

/// This boot turned out to be a safe-mode one: every device goes back to polling.
pub(super) fn poll_all_devices() {
    for line in device_lines() { line.state.store(LINE_OFF, Ordering::Release); }
    super::uart8250::use_tx_irq(false);
}

struct SocGpioAdapter;

impl InputGpioBus for SocGpioAdapter {
    fn set(&mut self, pin: InputPin, high: bool) {
        Gpio::new(soc_mmio()).set_output(SocPin { bank: pin.bank, index: pin.idx }, high);
    }
    fn get(&mut self, pin: InputPin) -> bool {
        Gpio::new(soc_mmio()).read(SocPin { bank: pin.bank, index: pin.idx })
    }
}

struct SocI2c2Adapter(I2c<PhysMmio>);

impl InputI2cBus for SocI2c2Adapter {
    fn write(&mut self, addr: u8, data: &[u8]) -> Result<(), I2cError> {
        let Some((&reg, rest)) = data.split_first() else { return Ok(()) };
        self.0.write_reg(addr, reg, rest).map_err(|e| match e {
            SocError::Nak => I2cError::Nack,
            _ => I2cError::Bus,
        })
    }
    fn write_read(&mut self, addr: u8, wr: &[u8], rd: &mut [u8]) -> Result<(), I2cError> {
        let Some(&reg) = wr.first() else { return Err(I2cError::Bus) };
        self.0.read_reg(addr, reg, rd).map_err(|e| match e {
            SocError::Nak => I2cError::Nack,
            _ => I2cError::Bus,
        })
    }
}

struct Dho900PcieBoard;

impl PcieBoard for Dho900PcieBoard {
    fn set_perst(&mut self, asserted: bool) {
        // GPIO2_C2 (bank 2, pin 18), active-low PERST#: asserted => LOW, deasserted => HIGH.
        let io = soc_mmio();
        let _ = Grf::new(io).set_iomux(2, 18, PinFunc(0));
        Gpio::new(io).set_output(SocPin { bank: 2, index: 18 }, !asserted);
    }
    fn set_resets(&mut self, which: PcieResets, asserted: bool) {
        // RK3399 CRU_SOFTRST_CON8 (0x420):
        // bit 0=aclk, 1=pclk, 2=core, 3=mgmt, 4=mgmt-sticky, 5=pipe, 6=pm, 7=phy.
        let mut mask: u16 = 0;
        if which.contains(PcieResets::ACLK) { mask |= 1 << 0; }
        if which.contains(PcieResets::PCLK) { mask |= 1 << 1; }
        if which.contains(PcieResets::CORE) { mask |= 1 << 2; }
        if which.contains(PcieResets::MGMT) { mask |= 1 << 3; }
        if which.contains(PcieResets::MGMT_STICKY) { mask |= 1 << 4; }
        if which.contains(PcieResets::PIPE) { mask |= 1 << 5; }
        if which.contains(PcieResets::PM) { mask |= 1 << 6; }
        if which.contains(PcieResets::PHY) { mask |= 1 << 7; }
        if mask != 0 {
            let val = if asserted { mask } else { 0 };
            soc_mmio().write32(CRU_BASE + CRU_SOFTRST_CON0 + 8 * 4, hiword(mask, val));
        }
    }
}

/// RK3399 Normal-NC buffer shared by the USB, XDMA and GPU allocators.
/// Explicitly release only when the device has relinquished DMA ownership.
pub struct KernelDmaBuf {
    va: u64,
    pa: u64,
    len: usize,
}

impl KernelDmaBuf {
    pub(super) fn alloc(len: usize, align: usize) -> Option<Self> {
        let order = mm_heap::order_for(len, align.max(mm_heap::PAGE));
        let pa = mm_heap::alloc_frames_below(order, 1 << 32)?;
        let bytes = mm_heap::PAGE << order;
        let Ok(va) = mmu::map_dma_nc(pa, bytes as u64) else {
            mm_heap::free_frames(pa, order);
            return None;
        };
        // SAFETY: freshly allocated exclusive Normal-NC DMA buffer.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, bytes) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        Some(Self { va, pa, len: bytes })
    }

    pub(super) fn free(self) {
        mmu::unmap_dma_nc(self.va, self.len as u64);
        mm_heap::free_frames(self.pa, mm_heap::order_for(self.len, mm_heap::PAGE));
    }

    fn contains(&self, off: usize, len: usize) -> bool {
        off.checked_add(len).is_some_and(|end| end <= self.len)
    }

    #[inline]
    fn read_barrier() {
        // SAFETY: order the doorbell or ownership check before accessing NC memory.
        unsafe { core::arch::asm!("dsb osh", options(nostack, preserves_flags)) };
    }
}

impl DmaMem for KernelDmaBuf {
    fn bus(&self) -> u64 {
        self.pa
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        if !self.contains(off, dst.len()) { return; }
        Self::read_barrier();
        // SAFETY: the source is inside this Normal-NC mapping.
        unsafe { core::ptr::copy_nonoverlapping((self.va + off as u64) as *const u8, dst.as_mut_ptr(), dst.len()) };
    }
    fn write(&self, off: usize, src: &[u8]) {
        if !self.contains(off, src.len()) { return; }
        // SAFETY: the destination is inside this Normal-NC mapping.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), (self.va + off as u64) as *mut u8, src.len()) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    }
    fn r32(&self, off: usize) -> u32 {
        if off % 4 != 0 {
            let mut word = [0; 4];
            self.read(off, &mut word);
            return u32::from_le_bytes(word);
        }
        if !self.contains(off, 4) { return 0; }
        Self::read_barrier();
        // SAFETY: naturally aligned and inside this mapping.
        unsafe { ((self.va + off as u64) as *const u32).read_volatile() }
    }
    fn w32(&self, off: usize, v: u32) {
        if off % 4 != 0 { return self.write(off, &v.to_le_bytes()); }
        if !self.contains(off, 4) { return; }
        // SAFETY: naturally aligned and inside this mapping.
        unsafe { ((self.va + off as u64) as *mut u32).write_volatile(v) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    }
    fn r64(&self, off: usize) -> u64 {
        if off % 8 != 0 {
            let mut word = [0; 8];
            self.read(off, &mut word);
            return u64::from_le_bytes(word);
        }
        if !self.contains(off, 8) { return 0; }
        Self::read_barrier();
        // SAFETY: naturally aligned and inside this mapping.
        unsafe { ((self.va + off as u64) as *const u64).read_volatile() }
    }
    fn w64(&self, off: usize, v: u64) {
        if off % 8 != 0 { return self.write(off, &v.to_le_bytes()); }
        if !self.contains(off, 8) { return; }
        // SAFETY: naturally aligned and inside this mapping.
        unsafe { ((self.va + off as u64) as *mut u64).write_volatile(v) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    }
}

struct XdmaFrameSource<'a> {
    xdma: &'a mut Xdma<KernelMmio>,
    ring: &'a DmaRing<KernelDmaBuf>,
    sample_buf: &'a KernelDmaBuf,
    clock: KernelClock,
}

impl FrameSource for XdmaFrameSource<'_> {
    fn read_frame(&mut self, buf: &mut [u8]) -> Result<(), FrameError> {
        if buf.len() > self.sample_buf.len() {
            return Err(FrameError);
        }
        self.xdma
            .read_c2h(0, self.ring, self.sample_buf.bus(), buf.len(), &self.clock, Completion::Poll)
            .map_err(|_| FrameError)?;
        self.sample_buf.read(0, buf);
        Ok(())
    }
}

struct AcqEngine {
    xdma: Xdma<KernelMmio>,
    ring: DmaRing<KernelDmaBuf>,
    sample_buf: KernelDmaBuf,
    fpga: Fpga<MmioFpga<Bar1Bus<KernelMmio>>>,
    captures: u64,
    errors: u64,
}

static ACQ: KMutex<Option<AcqEngine>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
static LIVE_WAVE: RankedIrqSpinLock<([u16; 1024], usize, u64), super::Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(([32768; 1024], 0, 0));
static USER_OWNS_HW: AtomicBool = AtomicBool::new(false);

/// Hand off front-panel UART0 and Zynq FPGA/XDMA ownership to the resident userspace app
/// (`makepad-dso` / `makepad-relax`) so the kernel stops racing on UART0 RX/TX and XDMA C2H while
/// still polling FT5422 touch into the shared `pal.input_poll_events` ring.
pub fn release_to_userspace() {
    USER_OWNS_HW.store(true, Ordering::Release);
    // Both workers check ownership under their respective device locks.
    // Finish any operation already in progress before publishing the guest.
    drop(PANEL.lock());
    drop(ACQ.lock());
    CAPTURE_WORK.wake();
    INPUT_WORK.wake();
}

pub fn copy_live_ch1(out: &mut [u16; 1024]) -> (usize, u64) {
    let g = LIVE_WAVE.lock();
    let n = g.1.min(1024);
    out[..n].copy_from_slice(&g.0[..n]);
    (n, g.2)
}

// --- Shared Input Ring (for KernelPalTable::input_poll_events) ----------------------------------

const INPUT_CAP: usize = 256;

struct InputRing {
    buf: [VirtioInputEvent; INPUT_CAP],
    head: usize,
    len: usize,
}

impl InputRing {
    const fn new() -> Self {
        Self { buf: [VirtioInputEvent::new(0, 0, 0); INPUT_CAP], head: 0, len: 0 }
    }
    fn push(&mut self, ev: VirtioInputEvent) {
        if self.len == INPUT_CAP {
            self.head = (self.head + 1) % INPUT_CAP;
            self.len -= 1;
        }
        self.buf[(self.head + self.len) % INPUT_CAP] = ev;
        self.len += 1;
    }
    fn drain(&mut self, out: &mut [VirtioInputEvent]) -> usize {
        let n = out.len().min(self.len);
        for slot in out.iter_mut().take(n) {
            *slot = self.buf[self.head];
            self.head = (self.head + 1) % INPUT_CAP;
            self.len -= 1;
        }
        n
    }
}

static INPUT_RING: RankedIrqSpinLock<InputRing, super::Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(InputRing::new());

/// Counts events pushed; readers of an empty ring sleep on it.
static INPUT_SEQ: AtomicU32 = AtomicU32::new(0);

/// The events waiting, at most as many as fit. With none it sleeps for the first, `timeout_ns`
/// at most and for good below 0; 0 looks once.
pub fn poll_input_events(out: &mut [VirtioInputEvent], timeout_ns: i64) -> usize {
    let start = timer::monotonic_ns();
    loop {
        let seq = INPUT_SEQ.load(Ordering::Acquire);
        let n = INPUT_RING.lock().drain(out);
        if n != 0 || timeout_ns == 0 || out.is_empty() || sched_arm64::thread_current() == 0 { return n; }
        let left = match u64::try_from(timeout_ns) {
            Ok(timeout) => match timeout.saturating_sub(timer::monotonic_ns().saturating_sub(start)) {
                0 => return 0,
                left => left as i64,
            },
            Err(_) => -1,
        };
        match sched_arm64::futex_wait(INPUT_SEQ.as_ptr(), seq, left) {
            // Woken, or something came in between; the clock decides about a timeout.
            0 | ETIMEDOUT | EAGAIN => {}
            // The thread is wanted elsewhere: its caller asks again.
            _ => return 0,
        }
    }
}

pub(super) fn push_input_event(ev: VirtioInputEvent) {
    INPUT_RING.lock().push(ev);
    INPUT_SEQ.fetch_add(1, Ordering::Release);
    sched_arm64::futex_wake(INPUT_SEQ.as_ptr(), u32::MAX);
}

// --- Shared Live Oscilloscope UI & Hardware Telemetry State -------------------------------------

#[derive(Clone, Copy)]
pub struct ScopeUiState {
    pub ch_enabled: [bool; 4],
    pub running: bool,
    pub horiz_step: i32, // 1..=8
    pub vert_scale: i32, // 1..=6 (3 = 1.0x)
    pub trig_y: i32,     // -200..=200 px from grid center
    pub touch_active: bool,
    pub touch_x: u16,
    pub touch_y: u16,
    pub last_event_len: usize,
    pub last_event: [u8; 20],
    pub mcu_ver: u8,
    pub touch_chip: u8,
    pub gpu_id: u32,
    pub fpga_ver: u32,
    pub fpga_temp_c: i32,
    pub fpga_vcc_mv: i32,
    pub live_acq: bool,
    pub ch1_vpp_mv: i32,
    pub ch1_dc_mv: i32,
    pub chrome_dirty: bool,
}

impl ScopeUiState {
    const fn new() -> Self {
        Self {
            ch_enabled: [true, true, true, true],
            running: true,
            horiz_step: 2,
            vert_scale: 3,
            trig_y: 0,
            touch_active: false,
            touch_x: 0,
            touch_y: 0,
            last_event_len: 0,
            last_event: [0; 20],
            mcu_ver: 0,
            touch_chip: 0,
            gpu_id: 0,
            fpga_ver: 0,
            fpga_temp_c: 0,
            fpga_vcc_mv: 0,
            live_acq: false,
            ch1_vpp_mv: 0,
            ch1_dc_mv: 0,
            chrome_dirty: false,
        }
    }

    fn set_event_label(&mut self, label: &str) {
        let bytes = label.as_bytes();
        let n = bytes.len().min(self.last_event.len());
        self.last_event[..n].copy_from_slice(&bytes[..n]);
        self.last_event_len = n;
        self.chrome_dirty = true;
    }

    pub fn event_str(&self) -> &str {
        core::str::from_utf8(&self.last_event[..self.last_event_len]).unwrap_or("")
    }
}

static UI_STATE: RankedIrqSpinLock<ScopeUiState, super::Arm64, { rank::IRQ_DEV }> = RankedIrqSpinLock::new(ScopeUiState::new());

pub fn snapshot_ui_state() -> Option<ScopeUiState> {
    let mut g = UI_STATE.try_lock()?;
    let copy = *g;
    g.chrome_dirty = false;
    Some(copy)
}

// --- Hardware Driver Handles --------------------------------------------------------------------

static PANEL: KMutex<Option<FrontPanel<Dw8250<KernelMmio>>>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
static TOUCH: KMutex<Option<Ft5422<SocI2c2Adapter>>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
static PCI_EP: KMutex<Option<EndpointBars>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
static PCIE_UP: AtomicBool = AtomicBool::new(false);
static PCIE_ACTIVE: AtomicBool = AtomicBool::new(false);
const PHASE_DOWN: u32 = 0;
const PHASE_BRINGUP: u32 = 1;
const PHASE_UP: u32 = 2;
static PCIE_PHASE: AtomicU32 = AtomicU32::new(PHASE_DOWN);

fn wait_for_init(state: &AtomicU32, pending: u32, timeout_ns: u64) -> Option<u32> {
    if sched_arm64::thread_is_rt() != 0 || sched_arm64::thread_current() == 0 { return None; }
    const SLICE_NS: u64 = 100_000_000;
    let start = timer::monotonic_ns();
    poll_bounded(timer::monotonic_ns, timeout_ns, timeout_ns.div_ceil(SLICE_NS) as u32 + 1, || {
        let value = state.load(Ordering::Acquire);
        Ok((value != pending).then_some(value))
    }, || {
        let remaining = timeout_ns.saturating_sub(timer::monotonic_ns().wrapping_sub(start));
        sched_arm64::futex_wait(state.as_ptr(), pending, SLICE_NS.min(remaining) as i64);
    }).ok()
}

/// The endpoint count once the FPGA has settled. After a true power-on it boots over SPI1 first
/// (seconds); callers such as `dho900_bridge` probe once and must see the final state.
pub fn pci_device_count() -> u32 {
    // Allow the factory wait, three cold boots with link retries, and calibration.
    if wait_for_init(&FPGA_STATE, FPGA_BOOTING, 180_000_000_000) != Some(FPGA_READY) { return 0; }
    u32::from(PCI_EP.lock().is_some())
}

pub fn pci_device_info(index: u32) -> Option<PciDeviceDesc> {
    if index != 0 || sched_arm64::thread_is_rt() != 0 || FPGA_STATE.load(Ordering::Acquire) != FPGA_READY {
        return None;
    }
    let ep = (*PCI_EP.lock())?;
    let mut bars = [PciBar::default(); 6];
    if ep.bar0_len != 0 {
        bars[0] = PciBar { phys: ep.bar0, size: ep.bar0_len, flags: 0, _pad: 0 };
    }
    if ep.bar1_len != 0 {
        bars[1] = PciBar { phys: ep.bar1, size: ep.bar1_len, flags: 0, _pad: 0 };
    }
    Some(PciDeviceDesc {
        addr: PciAddr::new(0, 1, 0, 0),
        vendor_id: ep.vendor,
        device_id: ep.device,
        class: 0x05,
        subclass: 0x80,
        prog_if: 0,
        rev_id: 0,
        bars,
        ..PciDeviceDesc::default()
    })
}

pub fn pci_config_read32(index: u32, offset: u16) -> Option<u32> {
    if index != 0 || offset > 4092 || offset % 4 != 0 || FPGA_STATE.load(Ordering::Acquire) != FPGA_READY || !PCIE_UP.load(Ordering::Acquire) {
        return None;
    }
    let off = rk3399_pcie_xdma::pcie_rc::ecam_offset(1, 0, 0, u32::from(offset));
    Some(KernelMmio::new(AXI_BASE).r32(off))
}

pub fn pci_config_write32(index: u32, offset: u16, val: u32) -> bool {
    if index != 0 || offset > 4092 || offset % 4 != 0 || FPGA_STATE.load(Ordering::Acquire) != FPGA_READY || !PCIE_UP.load(Ordering::Acquire) {
        return false;
    }
    let off = rk3399_pcie_xdma::pcie_rc::ecam_offset(1, 0, 0, u32::from(offset));
    KernelMmio::new(AXI_BASE).w32(off, val);
    true
}

pub fn pci_map_bar(index: u32, bar: u8) -> Option<(u64, u64)> {
    if index != 0 || sched_arm64::thread_is_rt() != 0 || FPGA_STATE.load(Ordering::Acquire) != FPGA_READY {
        return None;
    }
    let ep = (*PCI_EP.lock())?;
    let (pa, len) = match bar {
        0 => (ep.bar0, ep.bar0_len),
        1 => (ep.bar1, ep.bar1_len),
        _ => return None,
    };
    if pa == 0 || len == 0 {
        return None;
    }
    // BAR0/BAR1 live inside 0xfa00_0000..0xfbe0_0000, already mapped in the Device-nGnRnE window!
    Some((VA_MMIO_BASE + pa, len))
}

fn sync_panel_leds(panel: &mut FrontPanel<Dw8250<KernelMmio>>, st: &ScopeUiState) {
    let mut leds = Leds(0);
    for ch in 0..4 {
        leds.set(Leds::CH[ch], st.ch_enabled[ch]);
    }
    leds.set_run_state(if st.running { RunLed::Run } else { RunLed::Stop });
    leds.set(Leds::TOUCH, true);
    panel.set_leds(leds);
}

fn init_front_panel() {
    let mut slot = PANEL.lock();
    if USER_OWNS_HW.load(Ordering::Acquire) { return; }
    let io = soc_mmio();
    let cs33_before = io.read32(CRU_BASE + CRU_CLKSEL_CON0 + 33 * 4);
    let g9_before = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 9 * 4);
    let g22_before = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 22 * 4);
    let iomux2c_before = io.read32(GRF_BASE + 0xE008);

    // Ungate UART0 clocks (CON9 bits 0..2 = sclk_uart0_src/frac, CON22 bit 0 = pclk_uart0).
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 9 * 4, hiword(0x0007, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 22 * 4, hiword(0x0001, 0));
    // Select xin24m (24 MHz) for UART0 clock (CLKSEL_CON33 bits [9:8] = 2).
    io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 33 * 4, hiword(0x0300, 0x0200));

    // Pinmux: GPIO2_C0 (16) = uart0_rx (func 1), GPIO2_C1 (17) = uart0_tx (func 1).
    let grf = Grf::new(io);
    let _ = grf.set_iomux(2, 16, PinFunc(1));
    let _ = grf.set_iomux(2, 17, PinFunc(1));

    // Probe baud rate: DHO900 panel MCU uses 1_500_000 (or 115_200 on some revs).
    let clock = KernelClock;
    let mut chosen_baud = BAUD;
    let mut ver = None;
    let mut raw_rx = [0u8; 16];
    let mut raw_n = 0usize;
    for baud in [BAUD, 115_200u32, 9_600u32] {
        let mut uart = Dw8250::new(KernelMmio::new(UART0_BASE));
        uart.init(baud);
        uart.m.w32(dho900_input::uart::reg::IER_DLH, 0);
        // Drain any stale RX FIFO bytes first.
        drain_bounded(dho900_input::uart::FIFO_DEPTH, || {
            let mut byte = [0];
            (uart.read(&mut byte) != 0).then_some(byte[0])
        }, |_| {});
        // Send VERSION_QUERY (FA 06 BB 03 AF) and check raw response.
        let q = dho900_input::frontpanel::frame(
            dho900_input::frontpanel::cmd::VERSION,
            dho900_input::frontpanel::cmd::VERSION_QUERY,
        );
        uart.write(&q);
        timer::delay_us(30_000);
        let got = uart.read(&mut raw_rx);
        if got > 0 {
            raw_n = got;
            let mut parser = dho900_input::frontpanel::Parser::default();
            for &b in &raw_rx[..got] {
                if let Some((c, d)) = parser.push(b) {
                    if c == dho900_input::frontpanel::cmd::VERSION {
                        ver = Some(d);
                        chosen_baud = baud;
                        break;
                    }
                }
            }
            if ver.is_some() {
                break;
            }
        }
    }

    let mut uart = Dw8250::new(KernelMmio::new(UART0_BASE));
    uart.init(chosen_baud);
    uart.m.w32(dho900_input::uart::reg::IER_DLH, 0);
    let lsr = uart.m.r32(dho900_input::uart::reg::LSR);
    let usr = uart.m.r32(dho900_input::uart::reg::USR);

    let mut panel = FrontPanel::new(uart);
    if ver.is_none() {
        ver = panel.firmware_version(&clock, &mut |_| {});
    }
    panel.ui_loaded();
    {
        let mut st = UI_STATE.lock();
        st.mcu_ver = ver.unwrap_or(0);
        st.chrome_dirty = true;
        let snap = *st;
        drop(st);
        sync_panel_leds(&mut panel, &snap);
    }
    let led_mask = panel.leds.0;
    *slot = Some(panel);
    kprintln!(
        "[panel] UART0 baud={} ver={:?} raw_rx={} ({:02x?}) leds={:#x} lsr={:#x} usr={:#x} iomux2c={:#x} cs33={:#x} g9={:#x} g22={:#x}",
        chosen_baud, ver, raw_n, &raw_rx[..raw_n], led_mask, lsr, usr, iomux2c_before, cs33_before, g9_before, g22_before
    );
}

fn init_touchscreen() {
    let io = soc_mmio();
    let g10 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 10 * 4);
    let g22 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 22 * 4);
    let g23 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 23 * 4);
    // Ungate I2C2 and GPIO4 (touch IRQ and reset).
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 22 * 4, hiword(0x3f00, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 10 * 4, hiword(0xffff, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 31 * 4, hiword(1 << 5, 0));
    let i2c2_clk = CRU_BASE + CRU_CLKSEL_CON0 + 62 * 4;
    io.write32(i2c2_clk, hiword(0x007f, 3));
    io.write32(i2c2_clk, hiword(0x0080, 0x0080)); // GPLL / 4 = 200 MHz
    let cs62 = io.read32(i2c2_clk);

    // Pinmux: GPIO2_A0 (0) = i2c2_sda (func 2), GPIO2_A1 (1) = i2c2_scl (func 2).
    // GPIO4_A6 (6) = TOUCH_IRQ (input, func 0), GPIO4_A7 (7) = TOUCH_RESET (output, func 0).
    let grf = Grf::new(io);
    let _ = grf.set_iomux(2, 0, PinFunc(2));
    let _ = grf.set_iomux(2, 1, PinFunc(2));
    let _ = grf.set_iomux(4, 6, PinFunc(0));
    let _ = grf.set_iomux(4, 7, PinFunc(0));
    let gpio = Gpio::new(io);
    gpio.set_input(SocPin { bank: 4, index: 6 });
    latch_touch_irq_edges(&io);

    let mut i2c = I2c::new(io, I2C2_BASE);
    let mut scl_hz = i2c.init(200_000_000, TOUCH_SCL_FAST_HZ).unwrap_or(0);
    let mut ft = Ft5422::new(SocI2c2Adapter(i2c), Transform::IDENTITY);
    let mut info = probe_touch(&mut ft);
    if !matches!(info, Ok((CHIP_FT5422, ..))) {
        // Fast mode only on a bus that answers cleanly; anything else gets standard mode.
        scl_hz = ft.i2c.0.init(200_000_000, TOUCH_SCL_STD_HZ).unwrap_or(0);
        info = probe_touch(&mut ft);
    }
    let clkdiv = io.read32(I2C2_BASE + I2C_CLKDIV);
    match info {
        Ok((chip, fw, vend, did_reset)) => {
            kprintln!(
                "[touch] FT5422 I2C2@0x38 LIVE: chip={:#x} fw={:#x} vendor={:#x} reset={} scl={}Hz clkdiv={:#x} cs62={:#x}",
                chip, fw, vend, did_reset, scl_hz, clkdiv, cs62
            );
            {
                let mut st = UI_STATE.lock();
                st.touch_chip = chip;
                st.chrome_dirty = true;
            }
            *TOUCH.lock() = Some(ft);
        }
        Err(e) => {
            kprintln!(
                "[touch] FT5422 probe failed: {:?} (scl={}Hz clkdiv={:#x} cs62={:#x} g10={:#x} g22={:#x} g23={:#x})",
                e, scl_hz, clkdiv, cs62, g10, g22, g23
            );
        }
    }
}

/// I2C2 for the touch controller: fast mode keeps a one-finger frame read near 0.35 ms;
/// standard mode is kept for a bus or controller that does not answer cleanly in it.
const TOUCH_SCL_FAST_HZ: u64 = 400_000;
const TOUCH_SCL_STD_HZ: u64 = 100_000;

/// Identifies the touch controller: a direct read first (it may still be awake from the previous
/// OS), else a reset and probe. Returns chip, firmware, vendor and whether it was reset.
fn probe_touch(ft: &mut Ft5422<SocI2c2Adapter>) -> Result<(u8, u8, u8, bool), I2cError> {
    let mut probe_direct = || -> Result<(u8, u8, u8), I2cError> {
        let mut a = [0u8];
        let mut b = [0u8];
        let mut c = [0u8];
        ft.i2c.write_read(I2C_ADDR, &[ft_reg::ID_G_CIPHER], &mut a)?;
        ft.i2c.write_read(I2C_ADDR, &[ft_reg::ID_G_FIRMID], &mut b)?;
        ft.i2c.write_read(I2C_ADDR, &[ft_reg::ID_G_FOCALTECH_ID], &mut c)?;
        Ok((a[0], b[0], c[0]))
    };
    match probe_direct() {
        Ok((chip, fw, vend)) if chip != 0 && chip != 0xff => Ok((chip, fw, vend, false)),
        _ => {
            let mut g = SocGpioAdapter;
            let clk = KernelClock;
            ft.reset_and_probe(&mut g, &clk).map(|i| (i.chip_id, i.firmware, i.vendor, true))
        }
    }
}

/// Makes the touch INT line (GPIO4_A6) a falling-edge interrupt: every controller report latches
/// in the bank's raw interrupt status, however short its pulse. It reaches the interrupt
/// controller only while `input_worker` sleeps on it, which takes the edges
/// ([`take_touch_irq_edge`]).
fn latch_touch_irq_edges(io: &PhysMmio) {
    let pin = board_pins::TOUCH_IRQ;
    let (base, bit) = (pin.base(), pin.mask());
    io.modify32(base + INTMASK, 0, bit);
    io.modify32(base + INTEN, bit, 0);
    io.modify32(base + INTTYPE_LEVEL, 0, bit);
    io.modify32(base + INT_POLARITY, bit, 0);
    io.write32(base + PORTA_EOI, bit);
    io.modify32(base + INTEN, 0, bit);
}

fn touch_edge_latched() -> bool {
    let pin = board_pins::TOUCH_IRQ;
    soc_mmio().read32(pin.base() + RAW_INTSTATUS) & pin.mask() != 0
}

/// Whether the touch controller signalled a report since the last call (clears the latch).
fn take_touch_irq_edge() -> bool {
    let edge = touch_edge_latched();
    if edge {
        let pin = board_pins::TOUCH_IRQ;
        soc_mmio().write32(pin.base() + PORTA_EOI, pin.mask());
    }
    edge
}

/// Complete on return. The handler masks, `input_worker` unmasks before it sleeps: no other pin
/// of the bank is ever unmasked, so the two never undo each other.
fn mask_touch_irq(masked: bool) {
    let io = soc_mmio();
    let pin = board_pins::TOUCH_IRQ;
    io.write32(pin.base() + INTMASK, if masked { !0 } else { !pin.mask() });
    let _ = io.read32(pin.base() + INTMASK);
}

struct KernelGpuAlloc;

impl GpuAlloc for KernelGpuAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let KernelDmaBuf { va, pa, len } = KernelDmaBuf::alloc(size, align)?;
        Some(GpuBuf { va, pa, len })
    }

    fn free_gpu(&mut self, buf: GpuBuf) {
        if buf.va == 0 || buf.pa == 0 || buf.len == 0 {
            return;
        }
        KernelDmaBuf { va: buf.va, pa: buf.pa, len: buf.len }.free();
    }

    fn read_pte(&self, buf: &GpuBuf, offset: usize) -> u64 {
        assert!(offset & 7 == 0 && offset.checked_add(8).is_some_and(|end| end <= buf.len));
        // SAFETY: CPU-owned, aligned entry in a live Normal-NC table.
        unsafe { ((buf.va + offset as u64) as *const u64).read_volatile() }
    }

    fn write_pte(&mut self, buf: &GpuBuf, offset: usize, value: u64) {
        assert!(offset & 7 == 0 && offset.checked_add(8).is_some_and(|end| end <= buf.len));
        // SAFETY: single aligned store to a CPU-owned, live Normal-NC table.
        unsafe { ((buf.va + offset as u64) as *mut u64).write_volatile(value) }
    }

    fn publish_ptes(&self) {
        // SAFETY: publish all table writes before the MMU command.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) }
    }

    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]) {
        if offset.saturating_add(dst.len()) > buf.len {
            return;
        }
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        // SAFETY: bounds checked against Normal-NC DMA32 buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (buf.va + offset as u64) as *const u8,
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
    }

    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]) {
        if offset.saturating_add(src.len()) > buf.len {
            return;
        }
        // SAFETY: bounds checked against Normal-NC DMA32 buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (buf.va + offset as u64) as *mut u8,
                src.len(),
            );
        }
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    }
}

/// Fast (< 1 ms) RK3399 PD_GPU power-on + clock ungate for userspace Mali-T860 (`hal_mali`).
pub fn init_gpu_power_only() -> bool {
    let io = soc_mmio();
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 13 * 4, hiword(0x0007, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 30 * 4, hiword(0x0f00, 0));
    io.write32(CRU_BASE + CRU_SOFTRST_CON0 + 10 * 4, hiword(0x000f, 0));
    // PD_GPU on and the GPU bus out of idle, serialized with every other PMU change.
    super::rk3399_boot::pmu_power_up_and_unidle(PD_GPU, IDLE_GPU)
}

/// Fast (< 10 us) UART0 clock + GPIO2_C0/C1 pinmux setup for userspace `dho900_bridge`.
fn init_front_panel_pins() {
    let io = soc_mmio();
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 9 * 4, hiword(0x0007, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 22 * 4, hiword(0x0001, 0));
    io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 33 * 4, hiword(0x0300, 0x0200));
    let grf = Grf::new(io);
    let _ = grf.set_iomux(2, 16, PinFunc(1));
    let _ = grf.set_iomux(2, 17, PinFunc(1));
    let mut uart = Dw8250::new(KernelMmio::new(UART0_BASE));
    uart.init(BAUD);
    uart.m.w32(dho900_input::uart::reg::IER_DLH, 0);
}

fn init_mali_gpu() {
    if !init_gpu_power_only() {
        kprintln!("[gpu] power or bus idle handshake failed");
        return;
    }
    let clock = KernelClock;
    match MaliDevice::init(KernelMmio::new(MALI_GPU_BASE), &clock, KernelGpuAlloc) {
        Ok(mut dev) => {
            let info = dev.info;
            kprintln!(
                "[gpu] Mali-T860 LIVE: id={:#x} r{}p{} shaders={} (mask {:#x}) l2={:#x} tiler={:#x} as={:#x} js={:#x} va={}b pa={}b",
                info.gpu_id, info.revision.0, info.revision.1, info.shader_cores(),
                info.shader_present, info.l2_present, info.tiler_present, info.as_present, info.js_present,
                info.va_bits(), info.pa_bits()
            );
            {
                let mut st = UI_STATE.lock();
                st.gpu_id = info.gpu_id;
                st.chrome_dirty = true;
            }
            match dev.probe_write_value(&clock) {
                Ok(()) => kprintln!("[gpu] SILICON PROOF 1 PASS: WRITE_VALUE zeroed 0xDEAD_BEEF_CAFE_BABE through 4-level LPAE MMU!"),
                Err(e) => {
                    let mm = &dev.mmio;
                    kprintln!(
                        "[gpu] SILICON PROOF 1 FAIL: {:?} | GPU_STAT={:#x} GPU_IRQ={:#x} JOB_IRQ={:#x} MMU_IRQ={:#x} AS0_TT={:#x} AS0_MA={:#x} AS0_ST={:#x} JS2_HD={:#x} JS2_CFG={:#x} JS2_ST={:#x}",
                        e,
                        mm.r32(makepad_os_mali::regs::gpu::GPU_STATUS),
                        mm.r32(makepad_os_mali::regs::gpu::GPU_IRQ_RAWSTAT),
                        mm.r32(makepad_os_mali::regs::job::JOB_IRQ_RAWSTAT),
                        mm.r32(makepad_os_mali::regs::mmu::MMU_IRQ_RAWSTAT),
                        mm.r64(makepad_os_mali::regs::mmu::as_reg(0, makepad_os_mali::regs::mmu::AS_TRANSTAB_LO)),
                        mm.r64(makepad_os_mali::regs::mmu::as_reg(0, makepad_os_mali::regs::mmu::AS_MEMATTR_LO)),
                        mm.r32(makepad_os_mali::regs::mmu::as_reg(0, makepad_os_mali::regs::mmu::AS_STATUS)),
                        mm.r64(makepad_os_mali::regs::job::js_reg(2, makepad_os_mali::regs::job::JS_HEAD_LO)),
                        mm.r32(makepad_os_mali::regs::job::js_reg(2, makepad_os_mali::regs::job::JS_CONFIG)),
                        mm.r32(makepad_os_mali::regs::job::js_reg(2, makepad_os_mali::regs::job::JS_STATUS)),
                    );
                }
            }
            // Detach AS0 but leave the PMU domain and clocks on for userspace.
            if let Err(e) = dev.try_shutdown(&clock) {
                kprintln!("[gpu] probe shutdown failed, DMA buffers retained: {:?}", e);
            }
        }
        Err(e) => {
            kprintln!("[gpu] Mali-T860 init err: {:?}", e);
        }
    }
}

// --- PCIe link and FPGA boot --------------------------------------------------------------------

/// Sleep through millisecond waits during FPGA boot or panel and HDMI setup.
pub(super) struct SleepClock;

impl Clock for SleepClock {
    fn now_ns(&self) -> u64 {
        timer::monotonic_ns()
    }
    fn wait(&self, ns: u64) {
        if ns < 1_000_000 { return timer::delay_us(ns.div_ceil(1000)); }
        sleep_us(ns.div_ceil(1000));
    }
}

/// Sleeps, or spins where no thread can sleep: before threads run, on a Hard-RT one, with
/// interrupts masked and after a fault.
pub(super) fn sleep_us(us: u64) {
    static NEVER_WOKEN: AtomicU32 = AtomicU32::new(0);
    if sched_arm64::thread_current() == 0 || sched_arm64::thread_is_rt() != 0 || irqs_masked() || pstore_console::faulted() {
        return timer::delay_us(us);
    }
    let end = timer::monotonic_ns().saturating_add(us.saturating_mul(1000));
    loop {
        let now = timer::monotonic_ns();
        if now >= end { return; }
        sched_arm64::futex_wait(NEVER_WOKEN.as_ptr(), 0, (end - now) as i64);
    }
}

/// FPGA bring-up progress. `pci_device_count()` holds its callers while the FPGA boots.
static FPGA_STATE: AtomicU32 = AtomicU32::new(FPGA_IDLE);
const FPGA_IDLE: u32 = 0;
const FPGA_BOOTING: u32 = 1;
const FPGA_READY: u32 = 2;
const FPGA_FAILED: u32 = 3;
/// BAR0 (XDMA) and BAR1 (FPGA registers) of the published endpoint, 0 while the link is down.
static BAR0_PA: AtomicU64 = AtomicU64::new(0);
static BAR1_PA: AtomicU64 = AtomicU64::new(0);

fn fpga_finish(ok: bool) {
    FPGA_STATE.store(if ok { FPGA_READY } else { FPGA_FAILED }, Ordering::Release);
    sched_arm64::futex_wake(FPGA_STATE.as_ptr(), u32::MAX);
}

/// BAR1 of the current endpoint as the FPGA register bus (all ones while the link is down).
struct Bar1Fpga;

impl FpgaBus for Bar1Fpga {
    fn rd(&mut self, reg: u32) -> u32 {
        match BAR1_PA.load(Ordering::Acquire) {
            0 => u32::MAX,
            pa => KernelMmio::new(pa).r32(reg),
        }
    }
    fn wr(&mut self, reg: u32, v: u32) {
        let pa = BAR1_PA.load(Ordering::Acquire);
        if pa != 0 {
            KernelMmio::new(pa).w32(reg, v);
        }
    }
}

fn link_l0_up() -> bool {
    let apb = KernelMmio::new(APB_BASE);
    (apb.r32(client::BASIC_STATUS1) & client::LINK_STATUS_MASK) == client::LINK_STATUS_UP
        && (apb.r32(client::DEBUG_OUT_0) & client::LTSSM_MASK) == client::LTSSM_L0
}

/// Requires the PCIe data link to remain up in L0 without interruption for 100 ms (within 500 ms)
/// before issuing downstream configuration cycles that would fault the SoC if the link drops.
fn wait_stable_l0() -> bool {
    let start = timer::monotonic_ns();
    let mut stable_since: Option<u64> = None;
    loop {
        let now = timer::monotonic_ns();
        if link_l0_up() {
            let since = *stable_since.get_or_insert(now);
            if now.saturating_sub(since) >= 100_000_000 {
                return true;
            }
        } else {
            stable_since = None;
        }
        if now.saturating_sub(start) >= 500_000_000 {
            return false;
        }
        SleepClock.wait(5_000_000);
    }
}

/// Guards ECAM accesses to `AXI_BASE` so a mid-training or dropped link never hangs the SoC.
struct LinkGuardedAxi(KernelMmio);

impl Mmio for LinkGuardedAxi {
    fn r8(&self, off: u32) -> u8 {
        if link_l0_up() { self.0.r8(off) } else { u8::MAX }
    }
    fn r16(&self, off: u32) -> u16 {
        if link_l0_up() { self.0.r16(off) } else { u16::MAX }
    }
    fn r32(&self, off: u32) -> u32 {
        if link_l0_up() { self.0.r32(off) } else { u32::MAX }
    }
    fn w8(&self, off: u32, v: u8) {
        if link_l0_up() { self.0.w8(off, v); }
    }
    fn w16(&self, off: u32, v: u16) {
        if link_l0_up() { self.0.w16(off, v); }
    }
    fn w32(&self, off: u32, v: u32) {
        if link_l0_up() { self.0.w32(off, v); }
    }
}

/// The root complex and the XDMA endpoint behind it; the endpoint is published to `PCI_EP`
/// exactly while the link is up.
struct FpgaPcie {
    rc: PcieRc<KernelMmio, LinkGuardedAxi, KernelMmio, Dho900PcieBoard, SleepClock>,
    last_err: Option<PcieError>,
}

impl FpgaPcie {
    fn new() -> Self {
        let rc = PcieRc::new(KernelMmio::new(APB_BASE), LinkGuardedAxi(KernelMmio::new(AXI_BASE)), KernelMmio::new(PCIE_GRF_BASE), Dho900PcieBoard, SleepClock);
        Self { rc, last_err: None }
    }
}

impl FpgaLink for FpgaPcie {
    fn bring_up(&mut self) -> Result<(), LinkError> {
        PCIE_PHASE.store(PHASE_BRINGUP, Ordering::Release);
        PCIE_ACTIVE.store(true, Ordering::Release);
        if let Err(e) = self.rc.bring_up() {
            self.last_err = Some(e);
            return Err(LinkError);
        }
        if !wait_stable_l0() {
            self.last_err = Some(PcieError::LinkTimeout {
                ltssm: KernelMmio::new(APB_BASE).r32(client::DEBUG_OUT_0) & client::LTSSM_MASK,
            });
            return Err(LinkError);
        }
        match self.rc.probe_endpoint() {
            Ok(bars) if bars.bar0 >= MEM_BASE && bars.bar1 >= MEM_BASE => {
                *PCI_EP.lock() = Some(bars);
                BAR0_PA.store(bars.bar0, Ordering::Release);
                BAR1_PA.store(bars.bar1, Ordering::Release);
                PCIE_UP.store(true, Ordering::Release);
                PCIE_PHASE.store(PHASE_UP, Ordering::Release);
                Ok(())
            }
            other => {
                self.last_err = other.err();
                Err(LinkError)
            }
        }
    }
    fn teardown(&mut self) {
        PCIE_UP.store(false, Ordering::Release);
        PCIE_PHASE.store(PHASE_BRINGUP, Ordering::Release);
        BAR0_PA.store(0, Ordering::Release);
        BAR1_PA.store(0, Ordering::Release);
        *PCI_EP.lock() = None;
        self.rc.teardown();
        PCIE_ACTIVE.store(false, Ordering::Release);
        PCIE_PHASE.store(PHASE_DOWN, Ordering::Release);
    }
    fn read_reg(&mut self, reg: u32) -> u32 {
        if self.rc.regs_live() && link_l0_up() { Bar1Fpga.rd(reg) } else { u32::MAX }
    }
}

/// Stops XDMA, confirms every channel is idle and bus mastering is off, and resets the root
/// complex before a kexec. Returns `false` if handoff interrupted bring-up or DMA/bus mastering
/// fails to quiesce (caller falls back to SoC reset). Runs after `psci::park_secondaries()`.
pub fn quiesce_pcie_for_handoff() -> bool {
    let phase = PCIE_PHASE.swap(PHASE_DOWN, Ordering::AcqRel);
    let bar0 = BAR0_PA.swap(0, Ordering::AcqRel);
    BAR1_PA.store(0, Ordering::Release);
    let was_up = PCIE_UP.swap(false, Ordering::AcqRel);
    let was_active = PCIE_ACTIVE.swap(false, Ordering::AcqRel);
    if phase == PHASE_DOWN && !was_up && !was_active && FPGA_STATE.load(Ordering::Acquire) == FPGA_IDLE {
        return true;
    }
    if phase != PHASE_UP || !link_l0_up() {
        // Bring-up/teardown was interrupted or link dropped: reset RC/PHY locally without ECAM/XDMA.
        FpgaPcie::new().rc.teardown();
        return false;
    }
    let mut dma_idle = false;
    if bar0 >= MEM_BASE {
        if let Ok(xdma_dev) = Xdma::probe(KernelMmio::new(bar0)) {
            let (h2c, c2h) = xdma_dev.channels();
            let xdma = KernelMmio::new(bar0);
            for ch in 0..u32::from(h2c) {
                xdma.w32(xdma_regs::H2C_CHANNEL + ch * xdma_regs::CH_STRIDE + xdma_regs::CH_CONTROL, 0);
            }
            for ch in 0..u32::from(c2h) {
                xdma.w32(xdma_regs::C2H_CHANNEL + ch * xdma_regs::CH_STRIDE + xdma_regs::CH_CONTROL, 0);
            }
            dma_idle = poll_bounded(timer::monotonic_ns, 20_000_000, 400, || {
                let h2c_busy = (0..u32::from(h2c)).any(|ch| {
                    xdma.r32(xdma_regs::H2C_CHANNEL + ch * xdma_regs::CH_STRIDE + xdma_regs::CH_STATUS) & xdma_regs::STAT_BUSY != 0
                });
                let c2h_busy = (0..u32::from(c2h)).any(|ch| {
                    xdma.r32(xdma_regs::C2H_CHANNEL + ch * xdma_regs::CH_STRIDE + xdma_regs::CH_STATUS) & xdma_regs::STAT_BUSY != 0
                });
                Ok((!h2c_busy && !c2h_busy).then_some(()))
            }, || timer::delay_us(50)).is_ok();
        }
    }
    let master_off = if link_l0_up() {
        // Command register: memory decoding (bit 1) and bus mastering (bit 2) off.
        let command = ecam_offset(1, 0, 0, 0x04);
        let ecam = KernelMmio::new(AXI_BASE);
        ecam.w32(command, 0);
        (ecam.r32(command) & 0x06) == 0
    } else {
        false
    };
    // Link training off, PERST# held, controller and PHY in reset: register writes, no locks.
    FpgaPcie::new().rc.teardown();
    dma_idle && master_off
}

/// SPI1 to the Zynq's boot monitor, chip select 0.
struct Spi1Monitor(Spi<PhysMmio>);

impl SpiBus for Spi1Monitor {
    fn write(&mut self, bytes: &[u8]) -> Result<(), SpiError> {
        self.0.write(0, bytes).map_err(|_| SpiError)
    }
}

impl Spi1Monitor {
    /// clk_spi1 = GPLL / 8 (U-Boot leaves it at CPLL / 16, 4.25 MHz), pins GPIO1_A7/B0/B1/B2 on
    /// function 2, mode 0 at 10 MHz. Returns the SCLK rate reached.
    fn open() -> Option<(Self, u64)> {
        const GPLL_DIV: u16 = 8;
        let io = soc_mmio();
        let gpll_hz = Cru::new(&io).pll_status(PllId::Gpll).hz;
        io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 59 * 4, hiword(0xff00, 0x8000 | (GPLL_DIV - 1) << 8));
        let grf = Grf::new(io);
        for idx in [7, 8, 9, 10] {
            grf.set_iomux(1, idx, PinFunc(2)).ok()?;
        }
        let mut spi = Spi::new(io, SPI1_BASE);
        let hz = spi.configure(gpll_hz / u64::from(GPLL_DIV), 10_000_000, SpiMode::Mode0).ok()?;
        Some((Self(spi), hz))
    }
}

/// The FPGA-side GPIO lines (LMX2582 three-wire bus, RT1642 SPI).
struct FpgaGpio(Gpio<PhysMmio>);

impl FpgaGpioBus for FpgaGpio {
    fn set(&mut self, pin: FpgaPin, high: bool) {
        self.0.write(SocPin { bank: pin.bank, index: pin.idx }, high);
    }
    fn get(&mut self, pin: FpgaPin) -> bool {
        self.0.read(SocPin { bank: pin.bank, index: pin.idx })
    }
}

impl FpgaGpio {
    /// The PLL and AFE lines as GPIOs in their idle states (U-Boot leaves them unconfigured).
    fn open() -> Self {
        let io = soc_mmio();
        let (grf, gpio) = (Grf::new(io), Gpio::new(io));
        for p in board_pins::PINS.iter().filter(|p| p.name.starts_with("pll_") || p.name.starts_with("afe_")) {
            let _ = grf.set_iomux(p.pin.bank, p.pin.index, PinFunc(0));
            gpio.apply_board(core::slice::from_ref(p));
        }
        Self(gpio)
    }
}

enum WarmProbe {
    Ready,
    NeedBoot { link_seen: bool },
}

/// Trains the link and checks what the FPGA runs. `Ready` when it is ready (main image, DDR and
/// sample clock up), as after every warm restart: nothing more to do then.
fn fpga_try_warm(link: &mut FpgaPcie) -> WarmProbe {
    let io = soc_mmio();
    configure_pcie_clocks(&io);
    let npll_hz = Cru::new(&io).pll_status(PllId::Npll).hz;
    if !(594_000_000..=606_000_000).contains(&npll_hz) {
        kprintln!("[pcie] WARNING: NPLL={} Hz (expected 600 MHz for 100 MHz PHY refclk)", npll_hz);
    }
    if link.bring_up().is_err() {
        kprintln!("[pcie] bring_up failed: {:?}", link.last_err);
        link.teardown();
        return WarmProbe::NeedBoot { link_seen: false };
    }
    if let (Some(info), Some(bars)) = (link.rc.link(), link.rc.bars()) {
        kprintln!("[pcie] link UP: Gen{} x{}", info.gen, info.lanes);
        kprintln!(
            "[pcie] endpoint {:04x}:{:04x} LIVE: BAR0={:#x} (+{} KiB) BAR1={:#x} (+{} KiB)",
            bars.vendor, bars.device, bars.bar0, bars.bar0_len >> 10, bars.bar1, bars.bar1_len >> 10
        );
    }
    let (ver, clk, align, scu_m) = (
        Bar1Fpga.rd(REG_VERSION),
        Bar1Fpga.rd(ADC_CLK_COUNT),
        Bar1Fpga.rd(CORE_ALIGN),
        Bar1Fpga.rd(SCU_MODE),
    );
    let mut ddr = Bar1Fpga.rd(DDR_STATUS);
    let ready = ver == VERSION_MAIN
        && pll_lmx2582::check_adc_clock(clk)
        && (align & 0x1010) == 0x1010
        && (scu_m & (1 << 23)) != 0
        && rk3399_pcie_xdma::mmio::poll(&SleepClock, 1_000_000_000, 1_000_000, || {
            ddr = Bar1Fpga.rd(DDR_STATUS);
            ddr & DDR_INIT_PASS != 0
        });
    if ready {
        WarmProbe::Ready
    } else {
        kprintln!("[fpga] not ready (ver={:#x} ddr={:#x} adc_clk={} align={:#x} scu_m={:#x}): booting the main image", ver, ddr, clk, align, scu_m);
        WarmProbe::NeedBoot { link_seen: true }
    }
}

/// After a true power-on: waits for the factory endpoint if it is still booting (up to 10 s),
/// boots the main image over SPI1, and runs the ADC start-up with PLL/AFE overlapped.
fn fpga_cold_boot(link: &mut FpgaPcie, link_seen: bool) -> bool {
    const TRIES: u32 = 3;
    const FACTORY_WAIT_NS: u64 = 10_000_000_000;
    let t0 = timer::monotonic_ns();
    let Some((mut spi, spi_hz)) = Spi1Monitor::open() else {
        kprintln!("[fpga] SPI1 setup failed: FPGA not booted");
        link.teardown();
        return false;
    };
    let mut gpio = FpgaGpio::open();
    for attempt in 1..=TRIES {
        let mut boot = BootConfig::default();
        if attempt == 1 && !link_seen {
            boot.factory_wait_ns = FACTORY_WAIT_NS;
        }
        let inputs = ColdBootInputs {
            boot,
            pll_table: &PLL_TABLE,
            pll_word_gap_ns: pll_lmx2582::WORD_GAP_NS,
            adc_init_words: &adc_spu::ADC_INIT_WORDS,
            adc_cal_mode0: None,
            ddr_taps: None,
            stored_lane_delays: [DEFAULT_LANE_DELAY; LANES],
        };
        let mut fpga = Fpga::new(Bar1Fpga);
        let (mut afe, mut adc) = (Rt1642::new(), AdcRegs::new());
        let hw = ColdBootHw { fpga: &mut fpga, spi: &mut spi, link: &mut *link, gpio: &mut gpio, clock: &SleepClock, afe: &mut afe, adc: &mut adc };
        let result = adc_spu::cold_boot(hw, &inputs);
        let ms = (timer::monotonic_ns() - t0) / 1_000_000;
        match result {
            Ok(rep) => {
                let (boots_sent, link_attempts, factory_seen_ms, boot_sent_ms, main_link_ms) = match rep.boot {
                    Some(b) => (
                        b.boots_sent,
                        b.link_attempts,
                        b.factory_seen_ns.map(|t| t.saturating_sub(t0) / 1_000_000),
                        b.boot_sent_ns.map(|t| t.saturating_sub(t0) / 1_000_000),
                        b.main_link_ns.saturating_sub(t0) / 1_000_000,
                    ),
                    None => (0, 0, None, None, 0),
                };
                let mut fallbacks = rep.steps;
                fallbacks.retain(|(_, outcome)| *outcome == Outcome::Fallback);
                kprintln!(
                    "[fpga] cold boot: main image up in {} ms (SPI1 {} Hz, {} BOOT, {} link tries; factory_seen_ms={:?} boot_sent_ms={:?} main_link_ms={} adc_cal_ms={}), adc_clk={} trim={:#x} fallbacks={:?}",
                    ms, spi_hz, boots_sent, link_attempts, factory_seen_ms, boot_sent_ms, main_link_ms, ms, rep.adc_clock, rep.trim_done, fallbacks
                );
                if fallbacks.iter().any(|(step, _)| *step == Step::LaneDelays) {
                    kprintln!("[fpga] lane eye scan (error lanes per tap): {:07x?}", rep.eye_errors);
                }
                return true;
            }
            Err((Step::FpgaBoot, e @ ColdBootError::Boot(BootError::WrongVersion { .. }))) => {
                kprintln!("[fpga] cold boot aborted after {} ms: {:?} (BOOT budget exhausted)", ms, e);
                link.teardown();
                return false;
            }
            Err((Step::FpgaBoot, e)) if attempt < TRIES => {
                kprintln!("[fpga] boot try {} failed after {} ms: {:?} (link: {:?}); again", attempt, ms, e, link.last_err);
            }
            Err((step, e)) => {
                kprintln!("[fpga] cold boot failed at {:?} after {} ms: {:?} (link: {:?})", step, ms, e, link.last_err);
                link.teardown();
                return false;
            }
        }
    }
    link.teardown();
    false
}

/// The kernel scope UI's own CH1 acquisition over XDMA C2H, once the main image runs with DDR up.
fn start_kernel_acquisition() {
    let Some(bars) = *PCI_EP.lock() else { return };
    let mut slot = ACQ.lock();
    if USER_OWNS_HW.load(Ordering::Acquire) { return; }
    if bars.vendor != XDMA_VENDOR || bars.device != XDMA_DEVICE || bars.bar0 < MEM_BASE || bars.bar1 < MEM_BASE {
        return;
    }
    let xdma_opt = match Xdma::probe(KernelMmio::new(bars.bar0)) {
        Ok(xdma) => {
            let (h2c, c2h) = xdma.channels();
            kprintln!("[xdma] probed OK: h2c={} c2h={}", h2c, c2h);
            Some(xdma)
        }
        Err(e) => {
            kprintln!("[xdma] probe failed: {:?}", e);
            None
        }
    };
    let bar1 = Bar1Bus::new(KernelMmio::new(bars.bar1));
    let ver = bar1.rd(REG_VERSION);
    let dna = u64::from(bar1.rd(REG_DNA_LO)) | (u64::from(bar1.rd(REG_DNA_HI)) << 32);
    let ddr_st = bar1.rd(DDR_STATUS);
    let adc_clk = bar1.rd(ADC_CLK_COUNT);
    let spu_c = bar1.rd(SPU_CTRL);
    let frm_c = bar1.rd(FRAME_CTRL);
    let adc_c = bar1.rd(ADC_CTRL);
    let scu_c = bar1.rd(SCU_CTRL);
    let scu_m = bar1.rd(SCU_MODE);
    let xadc_raw = bar1.rd(XADC);
    let xadc = xadc_decode(xadc_raw);
    let kind = if ver == VERSION_MAIN {
        "MAIN"
    } else if ver == VERSION_FACTORY {
        "FACTORY"
    } else {
        "UNKNOWN"
    };
    kprintln!(
        "[fpga] BAR1 LIVE: ver={:#x} ({}) dna={:#016x} ddr={:#x} adc_clk={} spu={:#x} frm={:#x} adc_c={:#x} scu=({:#x},{:#x}) xadc={:#x}",
        ver, kind, dna, ddr_st, adc_clk, spu_c, frm_c, adc_c, scu_c, scu_m, xadc_raw
    );
    {
        let mut st = UI_STATE.lock();
        st.fpga_ver = ver;
        if let Some(x) = xadc {
            st.fpga_temp_c = x.temp_c as i32;
            st.fpga_vcc_mv = (x.vccint_v * 1000.0) as i32;
        }
        st.chrome_dirty = true;
    }

    // Start live XDMA C2H acquisition engine on CH1 when MAIN FPGA + DDR + PLL are ready!
    if let Some(mut xdma) = xdma_opt {
        if ver == VERSION_MAIN && (ddr_st & (1 << 29)) != 0 {
            xdma.timeout_ns = 150_000_000;
            let buffers = [
                KernelDmaBuf::alloc(4096, 4096),
                KernelDmaBuf::alloc(4096, 4096),
                KernelDmaBuf::alloc(65536, 4096),
            ];
            if let [Some(desc), Some(wb), Some(sample_buf)] = buffers {
                if let Ok(ring) = DmaRing::new(desc, wb) {
                    let mut fpga = Fpga::new(MmioFpga(Bar1Bus::new(KernelMmio::new(bars.bar1))));
                    let clock = KernelClock;
                    // SPU_CTRL and FRAME_CTRL are write-only on Zynq silicon (reads return stale
                    // BAR1 bus data): seed clean post-cold-boot idle values as in `dho900_bridge`.
                    fpga.sh.set(SPU_CTRL, 0);
                    fpga.wr(SPU_CTRL, 0);
                    fpga.sh.set(FRAME_CTRL, 0x2000_0000);
                    fpga.wr(FRAME_CTRL, 0x2000_0000);
                    let adc_ctrl_init = (adc_c & 0xff0f_ffff) | (0xf << 20) | 1;
                    fpga.sh.set(ADC_CTRL, adc_ctrl_init);
                    fpga.wr(ADC_CTRL, adc_ctrl_init);
                    fpga.sh.set(SCU_CTRL, 0);
                    fpga.wr(SCU_CTRL, 0);
                    fpga.sh.set(SCU_MODE, 1 << 23);
                    fpga.wr(SCU_MODE, 1 << 23);

                    // Configure CH1 1 MSa/s, 1000 pts, 1.0 V/div, auto edge trigger (forced after 40 ms).
                    acq::set_timebase(
                        &mut fpga,
                        &clock,
                        &Timebase { ch_mask: 0x1, rate_hz: 1_000_000, depth: 1000, post_points: 500, k: 1 },
                    );
                    acq::set_channel_gain(&mut fpga, 0x1, 0, &acq::wpu_gain(1.0, None));
                    acq::set_trigger(
                        &mut fpga,
                        &Trigger::Edge { ch: 1, rising: true, level_nv: 0 },
                        &Levels::new(1_000_000_000),
                    );
                    acq::set_auto(&mut fpga, true, 100_000_000, 0);

                    let mut engine = AcqEngine { xdma, ring, sample_buf, fpga, captures: 0, errors: 0 };
                    // Run one immediate live capture right at boot to verify XDMA C2H DMA!
                    let ok = run_one_capture(&mut engine, true);
                    kprintln!("[acq] initial XDMA C2H CH1 capture: ok={}", ok);
                    *slot = Some(engine);
                    CAPTURE_WORK.start(capture_worker);
                }
            } else {
                // Nothing has been submitted, so every successful allocation is idle.
                for buf in buffers.into_iter().flatten() { buf.free(); }
                kprintln!("[acq] insufficient DMA memory for capture");
            }
        }
    }
}

static HW_READY: AtomicU32 = AtomicU32::new(0);

fn start_input() {
    INPUT_WORK.start(input_worker);
    HW_READY.store(1, Ordering::Release);
    sched_arm64::futex_wake(HW_READY.as_ptr(), u32::MAX);
}

/// Kernel scope UI bring-up. After a true power-on the FPGA boot runs last, with `HW_READY`
/// already set so the panel and touch work meanwhile.
pub fn init() {
    FPGA_STATE.store(FPGA_BOOTING, Ordering::Release);
    init_front_panel();
    init_touchscreen();
    init_mali_gpu();
    let mut link = FpgaPcie::new();
    let probe = fpga_try_warm(&mut link);
    let ready = matches!(probe, WarmProbe::Ready);
    let link_seen = matches!(probe, WarmProbe::NeedBoot { link_seen: true });
    start_input();
    let ok = ready || fpga_cold_boot(&mut link, link_seen);
    if ok {
        start_kernel_acquisition();
    }
    fpga_finish(ok);
}

/// Fast peripheral bring-up when booting directly into a userspace app (the stored resident):
/// skips redundant kernel Mali init/probe, slow UART0 baud probing, and kernel XDMA capture. The
/// JIT may start once `HW_READY` is set; a cold FPGA boot continues behind it, and
/// `pci_device_count()` holds `dho900_bridge` until it has finished.
pub fn init_for_app() {
    USER_OWNS_HW.store(true, Ordering::Release);
    FPGA_STATE.store(FPGA_BOOTING, Ordering::Release);
    init_front_panel_pins();
    init_touchscreen();
    let mut link = FpgaPcie::new();
    let probe = fpga_try_warm(&mut link);
    let ready = matches!(probe, WarmProbe::Ready);
    let link_seen = matches!(probe, WarmProbe::NeedBoot { link_seen: true });
    if ready {
        fpga_finish(true);
    }
    start_input();
    if !ready {
        let ok = fpga_cold_boot(&mut link, link_seen);
        fpga_finish(ok);
    }
}

/// Waits until `init()` or `init_for_app()` has populated `PCI_EP` and `TOUCH`.
pub fn wait_ready() {
    if wait_for_init(&HW_READY, 0, 10_000_000_000).is_none() {
        kprintln!("[hw] initial touch/PCIe probe timed out, continuing without waiting");
    }
}

fn handle_panel_event(ev: PanelEvent, st: &mut ScopeUiState, led_dirty: &mut bool) -> u64 {
    let mut chirp_ms = 0;
    match ev {
        PanelEvent::Key { key, down: true } => {
            match key {
                Key::Ch1 => { st.ch_enabled[0] = !st.ch_enabled[0]; *led_dirty = true; st.set_event_label("KEY CH1"); }
                Key::Ch2 => { st.ch_enabled[1] = !st.ch_enabled[1]; *led_dirty = true; st.set_event_label("KEY CH2"); }
                Key::Ch3 => { st.ch_enabled[2] = !st.ch_enabled[2]; *led_dirty = true; st.set_event_label("KEY CH3"); }
                Key::Ch4 => { st.ch_enabled[3] = !st.ch_enabled[3]; *led_dirty = true; st.set_event_label("KEY CH4"); }
                Key::RunStop => { st.running = !st.running; *led_dirty = true; st.set_event_label(if st.running { "RUN" } else { "STOP" }); }
                Key::Auto | Key::Default => {
                    st.ch_enabled = [true; 4];
                    st.running = true;
                    st.horiz_step = 2;
                    st.vert_scale = 3;
                    st.trig_y = 0;
                    *led_dirty = true;
                    st.set_event_label("AUTO RESET");
                    chirp_ms = 15;
                }
                Key::Power => {
                    st.set_event_label("PWR CANCEL");
                    chirp_ms = 12;
                }
                _ => st.set_event_label("PANEL KEY"),
            }
            kprintln!("[panel] {:?}", ev);
        }
        PanelEvent::Turn { knob, dir } => {
            match knob {
                Knob::HorizontalScale => {
                    st.horiz_step = (st.horiz_step + i32::from(dir)).clamp(1, 8);
                    st.set_event_label("HORIZ SCALE");
                }
                Knob::VerticalScale => {
                    st.vert_scale = (st.vert_scale + i32::from(dir)).clamp(1, 6);
                    st.set_event_label("VERT SCALE");
                }
                Knob::TriggerLevel => {
                    st.trig_y = (st.trig_y - i32::from(dir) * 8).clamp(-200, 200);
                    st.set_event_label("TRIG LEVEL");
                }
                _ => st.set_event_label("KNOB TURN"),
            }
            kprintln!("[panel] {:?}", ev);
        }
        PanelEvent::Push { knob, down: true } => {
            if knob == Knob::TriggerLevel {
                st.trig_y = 0;
                st.set_event_label("TRIG 0V");
            }
            kprintln!("[panel] {:?}", ev);
        }
        _ => {}
    }
    chirp_ms
}

fn handle_touch_event(ev: TouchEvent, st: &mut ScopeUiState, led_dirty: &mut bool) {
    match ev {
        TouchEvent::Down { id: 0, x, y } => {
            st.touch_active = true;
            st.touch_x = x;
            st.touch_y = y;
            // Tapping the bottom CH1..CH4 badges toggles each channel + physical LED!
            if y >= 548 {
                let ch = (usize::from(x) / 256).min(3);
                st.ch_enabled[ch] = !st.ch_enabled[ch];
                *led_dirty = true;
                st.set_event_label(match ch {
                    0 => "TOUCH CH1",
                    1 => "TOUCH CH2",
                    2 => "TOUCH CH3",
                    _ => "TOUCH CH4",
                });
            } else if y >= 56 && y < 536 {
                st.trig_y = (i32::from(y) - 296).clamp(-200, 200);
                st.set_event_label("TOUCH TRIG");
            }
            kprintln!("[touch] down ({}, {})", x, y);
        }
        TouchEvent::Move { id: 0, x, y } => {
            st.touch_active = true;
            st.touch_x = x;
            st.touch_y = y;
            if y >= 56 && y < 536 {
                st.trig_y = (i32::from(y) - 296).clamp(-200, 200);
            }
        }
        TouchEvent::Up { id: 0 } => {
            st.touch_active = false;
            st.chrome_dirty = true;
        }
        _ => {}
    }
}

fn run_one_capture(eng: &mut AcqEngine, verbose: bool) -> bool {
    let clock = KernelClock;
    let cfg = CaptureConfig {
        ch_mask: 0x1,
        first: 0,
        points: 1000,
        timeout_ns: 120_000_000,
        force_after_ns: Some(30_000_000),
        poll_ns: CaptureConfig::POLL_NS,
    };
    let mut src = XdmaFrameSource {
        xdma: &mut eng.xdma,
        ring: &eng.ring,
        sample_buf: &eng.sample_buf,
        clock: KernelClock,
    };
    match acq::capture(&mut eng.fpga, &clock, &mut src, &cfg) {
        Ok(cap) => {
            eng.captures += 1;
            let unpacked = acq::unpack(&cap.frame, cfg.ch_mask, HEADER_WORDS);
            let ch1 = &unpacked[0];
            let n = ch1.len().min(1024);
            if n > 0 {
                let mut lo = u16::MAX;
                let mut hi = 0u16;
                for &w in &ch1[..n] {
                    lo = lo.min(w);
                    hi = hi.max(w);
                }
                let reading = dvm(&ch1[..n], 1_000_000_000);
                {
                    let mut w = LIVE_WAVE.lock();
                    w.0[..n].copy_from_slice(&ch1[..n]);
                    w.1 = n;
                    w.2 = eng.captures;
                }
                {
                    let mut st = UI_STATE.lock();
                    st.live_acq = true;
                    if let Some(r) = reading {
                        st.ch1_vpp_mv = (r.pk_pk_v * 1000.0) as i32;
                        st.ch1_dc_mv = (r.dc_v * 1000.0) as i32;
                    }
                    if verbose || eng.captures % 15 == 0 {
                        st.chrome_dirty = true;
                    }
                }
                if verbose {
                    kprintln!(
                        "[acq] LIVE DMA #{} trigger={:?} count={} bytes={} ch1_pts={} min={} max={} span={} first8={:x?}",
                        eng.captures, cap.source, cap.count, cap.frame.len(), n, lo, hi, hi.saturating_sub(lo), &ch1[..n.min(8)]
                    );
                }
            }
            true
        }
        Err(e) => {
            eng.errors += 1;
            if verbose {
                let info = eng.fpga.rd(acq::scu::INFO);
                let stat = eng.fpga.rd(acq::scu::STATUS);
                kprintln!("[acq] capture err {:?} (info={:#x} stat={:#x})", e, info, stat);
            }
            false
        }
    }
}

/// Each worker owns its periodic deadline. The wake word also lets a
/// device handoff interrupt a wait without going through the network loop.
struct PollWork {
    period_ns: u64,
    pending: AtomicU32,
}

impl PollWork {
    const fn new(period_ns: u64) -> Self {
        Self { period_ns, pending: AtomicU32::new(0) }
    }

    fn start(&self, worker: extern "C" fn(*mut u8)) {
        let task = sched_arm64::off_boot_core().and_then(|core| {
            sched_arm64::spawn_kernel_thread(worker, core::ptr::null_mut(), Some(core))
        });
        if task.is_none() {
            kprintln!("[hw] no off-core worker for {} ms polling", self.period_ns / 1_000_000);
        }
    }

    fn wake(&self) {
        if self.pending.swap(1, Ordering::Release) == 0 {
            sched_arm64::futex_wake(self.pending.as_ptr(), 1);
        }
    }

    /// Sleeps until `wake`, `timeout_ns` at most, unless `ready`. Whether all of it passed.
    fn sleep(&self, timeout_ns: u64, ready: impl FnOnce() -> bool) -> bool {
        self.pending.swap(0, Ordering::Acquire) == 0 && !ready()
            && sched_arm64::futex_wait(self.pending.as_ptr(), 0, timeout_ns as i64) == ETIMEDOUT
    }

    fn wait(&self, next: &mut u64) {
        loop {
            let now = timer::monotonic_ns();
            if self.pending.swap(0, Ordering::Acquire) != 0 || now >= *next {
                *next = makepad_os_core::timer::next_periodic(*next, self.period_ns, now);
                return;
            }
            sched_arm64::futex_wait(self.pending.as_ptr(), 0, (*next - now) as i64);
        }
    }
}

/// Woken by the interrupts of the touch controller and the front panel; a device without a line
/// is looked at every period.
static INPUT_WORK: PollWork = PollWork::new(4_000_000);
/// While a contact is down and the controller stays quiet, a frame is still read this often, so a
/// lost lift report cannot leave a finger down.
const TOUCH_LIFT_CHECK_NS: u64 = 20_000_000;
static CAPTURE_WORK: PollWork = PollWork::new(55_000_000);

extern "C" fn capture_worker(_: *mut u8) {
    let mut next = timer::monotonic_ns() + CAPTURE_WORK.period_ns;
    loop {
        CAPTURE_WORK.wait(&mut next);
        let mut slot = ACQ.lock();
        if USER_OWNS_HW.load(Ordering::Acquire) { return; }
        let Some(engine) = slot.as_mut() else { return };
        let running = UI_STATE.lock().running;
        if running { run_one_capture(engine, false); }
    }
}

/// Whether the kernel's own scope screen reads the front panel.
fn kernel_reads_panel() -> bool { !USER_OWNS_HW.load(Ordering::Acquire) }

/// Sleeps until the touch controller or the kernel's front panel has something. `held`: the
/// controller held its line low at the last look; `touching`: a contact is down.
fn wait_for_input(touch: bool, held: bool, touching: bool) {
    let panel = kernel_reads_panel();
    let touch_line = touch && TOUCH_LINE.can_park();
    let panel_line = panel && UART0_LINE.can_park();
    let mut timeout = u64::MAX;
    if touch {
        timeout = if held || !touch_line { INPUT_WORK.period_ns } else if touching { TOUCH_LIFT_CHECK_NS } else { TOUCH_LINE.idle_ns() };
    }
    if panel {
        timeout = timeout.min(if panel_line { UART0_LINE.idle_ns() } else { INPUT_WORK.period_ns });
    }
    let fired = (TOUCH_LINE.fired(), UART0_LINE.fired());
    // Pending wakes are taken before the lines may raise new ones, and both devices are looked at
    // once they may.
    let timed_out = INPUT_WORK.sleep(timeout, || {
        if touch_line { mask_touch_irq(false); }
        if panel_line { arm_panel_rx(); }
        touch_line && touch_edge_latched() || panel_line && panel_rx_ready()
    });
    if touch_line {
        TOUCH_LINE.waited(fired.0, timed_out, touch_edge_latched());
    }
    if panel_line && kernel_reads_panel() {
        UART0_LINE.waited(fired.1, timed_out, panel_rx_ready());
    }
}

extern "C" fn input_worker(_: *mut u8) {
    let mut touch = TOUCH.lock().take();
    let mut held = false;
    let mut read_at = timer::monotonic_ns();
    loop {
        let touching = touch.as_ref().is_some_and(|ft| ft.tracker.contacts() != 0);
        wait_for_input(touch.is_some(), held, touching);
        let mut led_dirty = false;
        let mut chirp_ms = 0;
        if !USER_OWNS_HW.load(Ordering::Acquire) {
            let mut slot = PANEL.lock();
            if let Some(panel) = slot.as_mut().filter(|_| !USER_OWNS_HW.load(Ordering::Acquire)) {
                panel.poll(&mut |e| {
                    panel_to_virtio(&e, &mut push_input_event);
                    chirp_ms = chirp_ms.max(handle_panel_event(e, &mut UI_STATE.lock(), &mut led_dirty));
                });
            }
        }

        // Touch stays active after UART0 and the FPGA pass to userspace. A frame is read when the
        // controller reports one: a latched INT edge, or INT still low.
        if let Some(ft) = touch.as_mut() {
            held = ft.pending(&mut SocGpioAdapter);
            let report = take_touch_irq_edge() | held;
            let now = timer::monotonic_ns();
            if report || ft.tracker.contacts() != 0 && now.saturating_sub(read_at) >= TOUCH_LIFT_CHECK_NS {
                read_at = now;
                let _ = ft.on_irq(&mut |event| {
                    let mut st = UI_STATE.lock();
                    if USER_OWNS_HW.load(Ordering::Acquire) {
                        st.touch_active = !matches!(event, TouchEvent::Up { .. });
                    } else {
                        handle_touch_event(event, &mut st, &mut led_dirty);
                    }
                }, &mut push_input_event);
            }
        }

        if led_dirty {
            let mut slot = PANEL.lock();
            if let Some(panel) = slot.as_mut().filter(|_| !USER_OWNS_HW.load(Ordering::Acquire)) {
                let snap = *UI_STATE.lock();
                sync_panel_leds(panel, &snap);
            }
        }
        if chirp_ms != 0 && !USER_OWNS_HW.load(Ordering::Acquire) {
            super::rk3399_boot::chirp(chirp_ms);
        }
    }
}
