//! Live bare-metal Rigol DHO900 peripheral bring-up:
//! - Front-panel MCU over UART0 (`0xff18_0000`, 1.5 Mbaud 8N1, 27 keys, 7 knobs, 19 LEDs, power cancel)
//! - FocalTech FT5422 capacitive touchscreen over I2C2 (`0xff12_0000`, `0x38`, `GPIO4_A6`/`GPIO4_A7`)
//! - Mali-T860 MP4 GPU (`0xff9a_0000`) power-on and identification
//! - RK3399 PCIe Gen2x2 RC (`0xf800_0000`/`0xfd00_0000`) + Xilinx XDMA (`10ee:7022`) + FPGA probe
//! - Shared `VirtioInputEvent` queue and live interactive oscilloscope state for `dho900_display` and `pal_arm64`.

use super::{dho900_display, mm_heap, mmu, rk3399_boot::{soc_mmio, PhysMmio}, timer};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use dho900_fpga::{
    acq_tpu_wpu::{self as acq, CaptureConfig, FrameError, FrameSource, Levels, Timebase, Trigger, HEADER_WORDS},
    adc_spu::reg::{ADC_CLK_COUNT, ADC_CTRL, DDR_STATUS, FRAME_CTRL, SCU_CTRL, SCU_MODE, SPU_CTRL},
    bus::{Fpga, MmioFpga},
    fpga_boot::{REG_DNA_HI, REG_DNA_LO, REG_VERSION, VERSION_FACTORY, VERSION_MAIN},
    periph_blocks::{dvm, xadc_decode, XADC},
};
use dho900_input::{
    frontpanel::{FrontPanel, Key, Knob, Leds, PanelEvent, RunLed, BAUD, to_virtio as panel_to_virtio},
    ft5422::{reg as ft_reg, Ft5422, TouchEvent, Transform, I2C_ADDR},
    uart::{Dw8250, UART0_BASE},
    GpioBus as InputGpioBus, I2cBus as InputI2cBus, I2cError, Pin as InputPin, UartBus,
};
use super::sched_arm64::KMutex;
use makepad_os_core::{
    abi::{PciAddr, PciBar, PciDeviceDesc, VirtioInputEvent, VA_MMIO_BASE},
    drv::{Clock, DmaMem, Mmio},
    lockdep::rank,
    sync::RankedIrqSpinLock,
};
use makepad_os_rk3399_soc::{
    cru_grf::{configure_pcie_clocks, hiword, Cru, Grf, PinFunc, PllId, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0, CRU_SOFTRST_CON0, GRF_BASE, PMU_BASE},
    gpio::{Gpio, Pin as SocPin},
    i2c::{I2c, I2cBus as SocI2cBus, CLKDIV as I2C_CLKDIV, I2C2_BASE},
    mmio::MmioSpace,
    pmu::{IDLE_GPU, PD_GPU},
    SocError,
};
use makepad_os_mali::{GpuAlloc, GpuBuf, MaliDevice, GPU_BASE as MALI_GPU_BASE};
use rk3399_display::mali_t860::{Mali, GPU_BASE};
use rk3399_pcie_xdma::{
    pcie_rc::{client as pcie_client, APB_BASE, AXI_BASE, GRF_BASE as PCIE_GRF_BASE, MEM_BASE, XDMA_DEVICE, XDMA_VENDOR},
    xdma::{Bar1Bus, Completion, DmaRing, Xdma},
    EndpointBars, PcieBoard, PcieRc, PcieResets,
};

// --- MMIO / Clock / GPIO / I2C adapters ---------------------------------------------------------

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

// --- Non-cacheable DMA32 Buffer for XDMA C2H ----------------------------------------------------

struct KernelDmaBuf {
    va: u64,
    pa: u64,
    len: usize,
}

impl KernelDmaBuf {
    fn alloc(len: usize) -> Option<Self> {
        let order = mm_heap::order_for(len, 4096);
        let bytes = 4096usize << order;
        let pa = mm_heap::alloc_frames_below(order, 1 << 32)?;
        let Ok(va) = mmu::map_dma_nc(pa, bytes as u64) else {
            mm_heap::free_frames(pa, order);
            return None;
        };
        // SAFETY: freshly allocated exclusive Normal-NC DMA buffer.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, bytes) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        Some(Self { va, pa, len: bytes })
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
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        // SAFETY: caller bounds within Normal-NC DMA buffer.
        unsafe { core::ptr::copy_nonoverlapping((self.va + off as u64) as *const u8, dst.as_mut_ptr(), dst.len()) };
    }
    fn write(&self, off: usize, src: &[u8]) {
        // SAFETY: caller bounds within Normal-NC DMA buffer.
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), (self.va + off as u64) as *mut u8, src.len()) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    }
    fn r32(&self, off: usize) -> u32 {
        unsafe { ((self.va + off as u64) as *const u32).read_volatile() }
    }
    fn w32(&self, off: usize, v: u32) {
        unsafe { ((self.va + off as u64) as *mut u32).write_volatile(v) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
    }
    fn r64(&self, off: usize) -> u64 {
        unsafe { ((self.va + off as u64) as *const u64).read_volatile() }
    }
    fn w64(&self, off: usize, v: u64) {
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
static LAST_ACQ_NS: AtomicU64 = AtomicU64::new(0);
static USER_OWNS_HW: AtomicBool = AtomicBool::new(false);

/// Hand off front-panel UART0 and Zynq FPGA/XDMA ownership to the resident userspace app
/// (`makepad-dso` / `makepad-jit`) so the kernel stops racing on UART0 RX/TX and XDMA C2H while
/// still polling FT5422 touch into the shared `pal.input_poll_events` ring.
pub fn release_to_userspace() {
    USER_OWNS_HW.store(true, Ordering::Release);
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

pub fn poll_input_events(out: &mut [VirtioInputEvent]) -> usize {
    INPUT_RING.lock().drain(out)
}

pub(super) fn push_input_event(ev: VirtioInputEvent) {
    INPUT_RING.lock().push(ev);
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

pub fn snapshot_ui_state() -> ScopeUiState {
    let mut g = UI_STATE.lock();
    let copy = *g;
    g.chrome_dirty = false;
    copy
}

// --- Hardware Driver Handles --------------------------------------------------------------------

static PANEL: KMutex<Option<FrontPanel<Dw8250<KernelMmio>>>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
static TOUCH: KMutex<Option<Ft5422<SocI2c2Adapter>>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
static LAST_POLL_NS: AtomicU64 = AtomicU64::new(0);
static PCI_EP: KMutex<Option<EndpointBars>, { rank::KMUTEX_HW_BUS }> = KMutex::new(None);
static PCIE_UP: AtomicBool = AtomicBool::new(false);

pub fn pci_device_count() -> u32 {
    u32::from(PCI_EP.lock().is_some())
}

pub fn pci_device_info(index: u32) -> Option<PciDeviceDesc> {
    if index != 0 {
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
    if index != 0 || !PCIE_UP.load(Ordering::Acquire) {
        return None;
    }
    let off = rk3399_pcie_xdma::pcie_rc::ecam_offset(1, 0, 0, u32::from(offset));
    Some(KernelMmio::new(AXI_BASE).r32(off))
}

pub fn pci_config_write32(index: u32, offset: u16, val: u32) -> bool {
    if index != 0 || !PCIE_UP.load(Ordering::Acquire) {
        return false;
    }
    let off = rk3399_pcie_xdma::pcie_rc::ecam_offset(1, 0, 0, u32::from(offset));
    KernelMmio::new(AXI_BASE).w32(off, val);
    true
}

pub fn pci_map_bar(index: u32, bar: u8) -> Option<(u64, u64)> {
    if index != 0 {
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
        let mut junk = [0u8; 64];
        while uart.read(&mut junk) != 0 {}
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
    *PANEL.lock() = Some(panel);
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

    let mut i2c = I2c::new(io, I2C2_BASE);
    let _ = i2c.init(200_000_000, 100_000);
    let clkdiv = io.read32(I2C2_BASE + I2C_CLKDIV);
    let mut ft = Ft5422::new(SocI2c2Adapter(i2c), Transform::IDENTITY);
    // Try direct read first (controller may already be awake from Linux); reset if NACK/zero.
    let mut probe_direct = || -> Result<(u8, u8, u8), I2cError> {
        let mut a = [0u8];
        let mut b = [0u8];
        let mut c = [0u8];
        ft.i2c.write_read(I2C_ADDR, &[ft_reg::ID_G_CIPHER], &mut a)?;
        ft.i2c.write_read(I2C_ADDR, &[ft_reg::ID_G_FIRMID], &mut b)?;
        ft.i2c.write_read(I2C_ADDR, &[ft_reg::ID_G_FOCALTECH_ID], &mut c)?;
        Ok((a[0], b[0], c[0]))
    };
    let info = match probe_direct() {
        Ok((chip, fw, vend)) if chip != 0 && chip != 0xff => Ok((chip, fw, vend, false)),
        _ => {
            let mut g = SocGpioAdapter;
            let clk = KernelClock;
            ft.reset_and_probe(&mut g, &clk).map(|i| (i.chip_id, i.firmware, i.vendor, true))
        }
    };
    match info {
        Ok((chip, fw, vend, did_reset)) => {
            kprintln!(
                "[touch] FT5422 I2C2@0x38 LIVE: chip={:#x} fw={:#x} vendor={:#x} reset={} clkdiv={:#x} cs62={:#x}",
                chip, fw, vend, did_reset, clkdiv, cs62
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
                "[touch] FT5422 probe failed: {:?} (clkdiv={:#x} cs62={:#x} g10={:#x} g22={:#x} g23={:#x})",
                e, clkdiv, cs62, g10, g22, g23
            );
        }
    }
}

struct KernelGpuAlloc;

impl GpuAlloc for KernelGpuAlloc {
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf> {
        let align = align.max(4096);
        let order = mm_heap::order_for(size.max(4096), align);
        let bytes = 4096usize << order;
        let pa = mm_heap::alloc_frames_below(order, 1 << 32)?;
        let Ok(va) = mmu::map_dma_nc(pa, bytes as u64) else {
            mm_heap::free_frames(pa, order);
            return None;
        };
        // SAFETY: freshly allocated exclusive Normal-NC DMA32 buffer.
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, bytes) };
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        Some(GpuBuf { va, pa, len: bytes })
    }

    fn free_gpu(&mut self, buf: GpuBuf) {
        if buf.va == 0 || buf.pa == 0 || buf.len == 0 {
            return;
        }
        let order = mm_heap::order_for(buf.len, 4096);
        mmu::unmap_dma_nc(buf.va, buf.len as u64);
        mm_heap::free_frames(buf.pa, order);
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
    let io = soc_mmio();
    let pwrdn_st0 = io.read32(PMU_BASE + 0x18);
    let idle_st0 = io.read32(PMU_BASE + 0x64);
    let g13 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 13 * 4);
    let g24 = io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 24 * 4);
    let rst10 = io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 10 * 4);

    let ok = init_gpu_power_only();
    let pwr_ok = io.read32(PMU_BASE + 0x18) & (1 << 15) == 0;
    let idle_ok = (io.read32(PMU_BASE + 0x64) | io.read32(PMU_BASE + 0x68)) & (1 << 0) == 0;
    kprintln!(
        "[gpu] pre-init pwr={} idle={} pwrdn={:#x}->{:#x} idle_st={:#x}->{:#x} g13={:#x}->{:#x} g30={:#x} rst10={:#x}",
        pwr_ok,
        idle_ok,
        pwrdn_st0,
        io.read32(PMU_BASE + 0x18),
        idle_st0,
        io.read32(PMU_BASE + 0x64),
        g13,
        io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 13 * 4),
        io.read32(CRU_BASE + CRU_CLKGATE_CON0 + 30 * 4),
        rst10
    );
    let _ = g24;

    if !ok {
        return;
    }
    let _ = Mali::new(KernelMmio::new(GPU_BASE));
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
            // Leave Mali powered on and AS0 clean for makepad-jit (`hal_mali`) once `[net]` is live;
            // never run experimental MFBD/shader probes or power-off in early boot.
        }
        Err(e) => {
            kprintln!("[gpu] Mali-T860 init err: {:?} (pwrdn_st={:#x} g13={:#x} g24={:#x})", e, io.read32(PMU_BASE + 0x18), g13, g24);
        }
    }
}

fn init_pcie_fpga_inner(start_kernel_acq: bool) {
    let io = soc_mmio();
    let pwrdn = io.read32(PMU_BASE + 0x18);
    let idle = io.read32(PMU_BASE + 0x64);
    let cs17 = CRU_BASE + CRU_CLKSEL_CON0 + 17 * 4;
    let cs18 = CRU_BASE + CRU_CLKSEL_CON0 + 18 * 4;
    let g12 = CRU_BASE + CRU_CLKGATE_CON0 + 12 * 4;
    let g20 = CRU_BASE + CRU_CLKGATE_CON0 + 20 * 4;
    let npll_hz = Cru::new(&io).pll_status(PllId::Npll).hz;
    let cs17_before = io.read32(cs17);
    let cs18_before = io.read32(cs18);
    configure_pcie_clocks(&io);
    let rst8 = io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 8 * 4);
    kprintln!(
        "[pcie] pre-probe: npll_hz={} cs17={:#x}->{:#x} cs18={:#x}->{:#x} pmu_pwrdn={:#x} idle={:#x} g12={:#x} g20={:#x} rst8={:#x}",
        npll_hz, cs17_before, io.read32(cs17), cs18_before, io.read32(cs18), pwrdn, idle, io.read32(g12), io.read32(g20), rst8
    );
    if !(594_000_000..=606_000_000).contains(&npll_hz) {
        kprintln!("[pcie] WARNING: NPLL={} Hz (expected 600 MHz for 100 MHz PHY refclk)", npll_hz);
    }

    let apb = KernelMmio::new(APB_BASE);
    let axi = KernelMmio::new(AXI_BASE);
    let grf = KernelMmio::new(PCIE_GRF_BASE);
    let mut rc = PcieRc::new(apb, axi, grf, Dho900PcieBoard, KernelClock);

    // Check if the FPGA PCIe link is already trained from before kexec.
    let mut link_info = None;
    if rst8 & 0x7f == 0 {
        let st1 = rc.apb.r32(pcie_client::BASIC_STATUS1);
        let dbg0 = rc.apb.r32(pcie_client::DEBUG_OUT_0);
        kprintln!("[pcie] existing RC state: BASIC_STATUS1={:#x} DEBUG_OUT_0={:#x}", st1, dbg0);
    }

    match rc.bring_up() {
        Ok(info) => {
            link_info = Some(info);
            kprintln!("[pcie] link UP: Gen{} x{}", info.gen, info.lanes);
        }
        Err(e) => {
            kprintln!(
                "[pcie] bring_up failed: {:?} grf_st1={:#x} cs17={:#x} cs18={:#x} g12={:#x} g20={:#x} rst8={:#x}",
                e, io.read32(PCIE_GRF_BASE + 0xe2a4), io.read32(cs17), io.read32(cs18),
                io.read32(g12), io.read32(g20), io.read32(CRU_BASE + CRU_SOFTRST_CON0 + 8 * 4)
            );
        }
    }
    if link_info.is_none() {
        return;
    }

    match rc.probe_endpoint() {
        Ok(bars) => {
            kprintln!(
                "[pcie] endpoint {:04x}:{:04x} LIVE: BAR0={:#x} (+{} KiB) BAR1={:#x} (+{} KiB)",
                bars.vendor, bars.device, bars.bar0, bars.bar0_len >> 10, bars.bar1, bars.bar1_len >> 10
            );
            *PCI_EP.lock() = Some(bars);
            PCIE_UP.store(true, Ordering::Release);

            if !start_kernel_acq {
                return;
            }

            if bars.vendor == XDMA_VENDOR && bars.device == XDMA_DEVICE && bars.bar0 >= MEM_BASE && bars.bar1 >= MEM_BASE {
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
                        if let (Some(desc), Some(wb), Some(sample_buf)) = (
                            KernelDmaBuf::alloc(4096),
                            KernelDmaBuf::alloc(4096),
                            KernelDmaBuf::alloc(65536),
                        ) {
                            if let Ok(ring) = DmaRing::new(desc, wb) {
                                let mut fpga = Fpga::new(MmioFpga(Bar1Bus::new(KernelMmio::new(bars.bar1))));
                                let clock = KernelClock;
                                // Seed shadows from live registers so RMW preserves calibration state.
                                fpga.sh.set(SPU_CTRL, spu_c);
                                fpga.sh.set(FRAME_CTRL, frm_c | 0x2000_0000);
                                fpga.sh.set(ADC_CTRL, adc_c);
                                fpga.sh.set(SCU_CTRL, scu_c);
                                fpga.sh.set(SCU_MODE, (scu_m & !((1 << 26) | (1 << 24))) | (1 << 23));
                                fpga.wr(SCU_MODE, (scu_m & !((1 << 26) | (1 << 24))) | (1 << 23));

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
                                *ACQ.lock() = Some(engine);
                                LAST_ACQ_NS.store(timer::monotonic_ns(), Ordering::Release);
                            }
                        }
                    }
                }
            }
        }
        Err(e) => {
            kprintln!("[pcie] probe_endpoint failed: {:?}", e);
        }
    }
}

static HW_READY: AtomicBool = AtomicBool::new(false);

pub fn init() {
    init_front_panel();
    init_touchscreen();
    init_mali_gpu();
    init_pcie_fpga_inner(true);
    LAST_POLL_NS.store(timer::monotonic_ns(), Ordering::Release);
    HW_READY.store(true, Ordering::Release);
}

/// Fast peripheral bring-up when booting directly into a userspace app (`/sys/makepad-jit.elf`):
/// skips redundant kernel Mali init/probe, slow UART0 baud probing, and kernel XDMA capture.
pub fn init_for_app() {
    USER_OWNS_HW.store(true, Ordering::Release);
    init_front_panel_pins();
    init_touchscreen();
    init_pcie_fpga_inner(false);
    LAST_POLL_NS.store(timer::monotonic_ns(), Ordering::Release);
    HW_READY.store(true, Ordering::Release);
}

/// Waits until `init()` or `init_for_app()` has populated `PCI_EP` and `TOUCH`.
pub fn wait_ready() {
    while !HW_READY.load(Ordering::Acquire) {
        super::sched_arm64::yield_if_requested();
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
                        "[acq] LIVE DMA #{} forced={} count={} bytes={} ch1_pts={} min={} max={} span={} first8={:x?}",
                        eng.captures, cap.forced, cap.count, cap.frame.len(), n, lo, hi, hi.saturating_sub(lo), &ch1[..n.min(8)]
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

/// Polls front-panel UART0, FT5422 touchscreen, and live XDMA C2H FPGA acquisition without blocking Ethernet OTA.
pub fn poll() {
    if !HW_READY.load(Ordering::Acquire) {
        return;
    }
    let now = timer::monotonic_ns();
    if now.saturating_sub(LAST_POLL_NS.load(Ordering::Relaxed)) < 4_000_000 {
        return;
    }
    LAST_POLL_NS.store(now, Ordering::Relaxed);

    let user_owns = USER_OWNS_HW.load(Ordering::Acquire);
    let mut led_dirty = false;
    // 1. Poll front-panel MCU (keys, knobs, auto-cancel power) only while the kernel owns HW;
    //    once userspace (`makepad-dso`) starts, it owns UART0 directly via `__mkp_dho900_panel_*`.
    if !user_owns {
        let mut evs = Vec::new();
        if let Some(panel) = PANEL.lock().as_mut() {
            panel.poll(&mut |e| {
                panel_to_virtio(&e, &mut push_input_event);
                evs.push(e);
            });
        }
        for e in evs {
            let chirp_ms = handle_panel_event(e, &mut UI_STATE.lock(), &mut led_dirty);
            if chirp_ms != 0 { super::rk3399_boot::chirp(chirp_ms); }
        }
    }

    // 2. Poll FT5422 touchscreen when TOUCH_IRQ is low (or actively touching). Always stays active
    //    so `pal.input_poll_events` streams multi-touch events into `makepad-dso` / `hal_mali`.
    if let Some(ft) = TOUCH.lock().as_mut() {
        let mut g = SocGpioAdapter;
        let touching_now = UI_STATE.lock().touch_active;
        if ft.pending(&mut g) || touching_now {
            let mut evs: Vec<TouchEvent> = Vec::new();
            let _ = ft.on_irq(&mut |e| evs.push(e), &mut push_input_event);
            if !evs.is_empty() {
                let mut st = UI_STATE.lock();
                if user_owns {
                    for e in evs {
                        st.touch_active = !matches!(e, TouchEvent::Up { .. });
                    }
                } else {
                    for e in evs {
                        handle_touch_event(e, &mut st, &mut led_dirty);
                    }
                }
            }
        }
    }

    if user_owns {
        return;
    }

    if led_dirty {
        if let Some(panel) = PANEL.lock().as_mut() {
            let snap = *UI_STATE.lock();
            sync_panel_leds(panel, &snap);
        }
    }

    // 3. Stream live CH1 ADC waveforms over XDMA C2H at ~15-20 Hz while running!
    let running = UI_STATE.lock().running;
    if running && now.saturating_sub(LAST_ACQ_NS.load(Ordering::Relaxed)) >= 55_000_000 {
        LAST_ACQ_NS.store(now, Ordering::Relaxed);
        if let Some(eng) = ACQ.lock().as_mut() {
            let _ = run_one_capture(eng, false);
        }
    }
    let _ = dho900_display::WIDTH;
}
