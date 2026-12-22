//! Bare-metal Rigol DHO924S hardware C-ABI bridge for JITted `makepad-dso`.
//!
//! Exports and registers the `extern "C"` host symbols consumed by `makepad-dso`:
//! - `__mkp_dho900_configure`: configures Zynq FPGA timebase, WPU gain, TPU edge trigger & auto mode
//! - `__mkp_dho900_capture`: arms SCU, performs XDMA C2H DMA scatter-gather readout, unpacks CH1..CH4
//! - `__mkp_dho900_panel_read`: non-blocking read of raw bytes from Front-Panel MCU UART0
//! - `__mkp_dho900_panel_write`: write raw bytes (LEDs / power-cancel / UI-loaded) to UART0
//!
//! and the boot controls of its Safe Mode screen: `__mkp_dho900_boot_flags`,
//! `__mkp_dho900_recover` and `__mkp_dho900_reboot_to_stock`.
//!
//! `dso-acquisition` owns the XDMA engine and the FPGA (`ACQ_BRIDGE`) for its whole capture,
//! up to 150 ms. `app-main` never takes that lock: `configure` publishes the settings to a
//! wait-free mailbox (`PENDING_CFG`), and the acquisition thread applies them before its next
//! capture.
//!
//! `init` returns at once: the FPGA attach (seconds after a cold power-on, while the FPGA boots)
//! runs on `dho900-fpga-attach`, and `configure` and `capture` answer `-EAGAIN` until it is done.
//!
//! The HDMI head belongs to the kernel's HDMI worker; `dho900-hdmi` carries its state and mode
//! requests between the worker and `hal_mali::HDMI_LINK` through the PAL display page
//! (`rk3399_display::multi_head::HdmiExchange`).

#[path = "dho900_cfg_mailbox.rs"]
mod cfg_mailbox;

use crate::hal_mali::{PalClock, PalMmio, HDMI_LINK};
use cfg_mailbox::{AcqConfig, Attach, AttachState, PendingAcqConfig, EINVAL, EIO, ENODEV, EPERM};
use dho900_fpga::acq_tpu_wpu::{
    self as acq, CaptureConfig, CaptureError, FrameError, FrameSource, Levels, Timebase, Trigger,
    HEADER_WORDS,
};
use dho900_fpga::adc_spu::{
    self,
    reg::{
        ADC_CTRL, ADC_GAIN, CORE_ALIGN, DDR_STATUS, FRAME_CTRL, SCU_CTRL, SCU_MODE, SPU_CTRL,
    },
    AdcRegs,
};
use dho900_fpga::bus::{Fpga, MmioFpga};
use dho900_fpga::fpga_boot::{REG_VERSION, VERSION_MAIN};
use dho900_input::uart::Dw8250;
#[cfg(target_arch = "aarch64")]
use dho900_input::uart::UART0_BASE;
use dho900_input::UartBus;
use makepad_os_core::abi::{KernelPalTable, PciDeviceDesc, CORE_PREF_LITTLE_ONLY, DMA_FLAG_BELOW_4G, SCHED_CLASS_BACKGROUND};
use makepad_os_core::drv::{Clock, DmaMem};
use makepad_os_std_shim as shim;
use rk3399_display::multi_head::{HdmiExchange, HdmiFrame, HdmiMailbox};
use rk3399_pcie_xdma::pcie_rc::{XDMA_DEVICE, XDMA_VENDOR};
use rk3399_pcie_xdma::xdma::{Bar1Bus, Completion, DmaRing, Xdma};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

#[inline]
fn dma_barrier() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: ensures Normal-NC DMA writes/reads complete before/after XDMA scatter-gather transfers.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

/// Physically contiguous 32-bit DMA buffer allocated through `KernelPalTable::dma_alloc`.
struct PalDmaBuf {
    pal: &'static KernelPalTable,
    va: u64,
    pa: u64,
    len: usize,
}

impl PalDmaBuf {
    fn alloc(pal: &'static KernelPalTable, min_bytes: usize) -> Option<Self> {
        let bytes = min_bytes.max(4096).next_multiple_of(4096);
        let mut va = 0u64;
        let mut pa = 0u64;
        let rc = (pal.dma_alloc)(bytes, DMA_FLAG_BELOW_4G, &mut va, &mut pa);
        if rc != 0 || va == 0 || pa == 0 {
            return None;
        }
        dma_barrier();
        Some(Self { pal, va, pa, len: bytes })
    }
}

impl Drop for PalDmaBuf {
    fn drop(&mut self) {
        if self.va != 0 {
            let _ = (self.pal.dma_free)(self.va);
        }
    }
}

impl DmaMem for PalDmaBuf {
    fn bus(&self) -> u64 {
        self.pa
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        assert!(off.checked_add(dst.len()).is_some_and(|end| end <= self.len));
        dma_barrier();
        // SAFETY: `self.va` is a valid Normal-NC DMA mapping of `self.len` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.va + off as u64) as *const u8,
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
    }
    fn write(&self, off: usize, src: &[u8]) {
        assert!(off.checked_add(src.len()).is_some_and(|end| end <= self.len));
        // SAFETY: `self.va` is a valid Normal-NC DMA mapping of `self.len` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr(),
                (self.va + off as u64) as *mut u8,
                src.len(),
            );
        }
        dma_barrier();
    }
    fn r32(&self, off: usize) -> u32 {
        assert!(off.checked_add(4).is_some_and(|end| end <= self.len));
        dma_barrier();
        // SAFETY: `self.va + off` is 4-byte accessible within the DMA mapping.
        unsafe { ((self.va + off as u64) as *const u32).read_volatile() }
    }
    fn w32(&self, off: usize, v: u32) {
        assert!(off.checked_add(4).is_some_and(|end| end <= self.len));
        // SAFETY: `self.va + off` is 4-byte accessible within the DMA mapping.
        unsafe { ((self.va + off as u64) as *mut u32).write_volatile(v) };
        dma_barrier();
    }
    fn r64(&self, off: usize) -> u64 {
        assert!(off.checked_add(8).is_some_and(|end| end <= self.len));
        dma_barrier();
        // SAFETY: `self.va + off` is 8-byte accessible within the DMA mapping.
        unsafe { ((self.va + off as u64) as *const u64).read_volatile() }
    }
    fn w64(&self, off: usize, v: u64) {
        assert!(off.checked_add(8).is_some_and(|end| end <= self.len));
        // SAFETY: `self.va + off` is 8-byte accessible within the DMA mapping.
        unsafe { ((self.va + off as u64) as *mut u64).write_volatile(v) };
        dma_barrier();
    }
}

struct XdmaFrameSource<'a> {
    xdma: &'a mut Xdma<PalMmio>,
    ring: &'a DmaRing<PalDmaBuf>,
    sample_buf: &'a PalDmaBuf,
    clock: PalClock,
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

struct AcqBridge {
    pal: &'static KernelPalTable,
    xdma: Xdma<PalMmio>,
    ring: DmaRing<PalDmaBuf>,
    sample_buf: PalDmaBuf,
    fpga: Fpga<MmioFpga<Bar1Bus<PalMmio>>>,
    ch_mask: u8,
    points: u32,
    auto_trig: bool,
    timebase_ps: u64,
    captures: i64,
    /// The `PENDING_CFG` generation on the hardware.
    applied_gen: u32,
}

/// Held by `dso-acquisition` across a capture; `app-main` never takes it.
static ACQ_BRIDGE: Mutex<Option<AcqBridge>> = Mutex::new(None);
/// `Ready` once `ACQ_BRIDGE` holds the bridge; until then `configure` and `capture` answer
/// `-EAGAIN`, and `-ENODEV` if the attach failed.
static BRIDGE_STATE: AttachState = AttachState::new();
static ACQ_PAL: AtomicPtr<KernelPalTable> = AtomicPtr::new(core::ptr::null_mut());
/// The newest settings `configure` published, for the next capture.
static PENDING_CFG: PendingAcqConfig = PendingAcqConfig::new();
static PANEL_UART: Mutex<Option<Dw8250<PalMmio>>> = Mutex::new(None);

/// Confirmation word for the stock-boot request across the JIT C ABI.
pub const DHO900_REBOOT_STOCK_MAGIC: u64 = 0x5249_474F_4C5F_5354;

#[no_mangle]
pub extern "C" fn __mkp_dho900_reboot_to_stock(confirm_magic: u64) -> i32 {
    if leased() { return -EPERM; }
    if confirm_magic != DHO900_REBOOT_STOCK_MAGIC { return -EINVAL; }
    // SAFETY: init publishes a static kernel PAL with Release ordering.
    let Some(pal) = (unsafe { ACQ_PAL.load(Ordering::Acquire).as_ref() }) else { return -ENODEV };
    if pal.version < 11 { return -38; }
    (pal.reboot_mode)(makepad_os_core::abi::REBOOT_STOCK_ANDROID)
}

/// Confirmation word for a safe-mode recovery request across the JIT C ABI.
pub const DHO900_RECOVER_MAGIC: u64 = 0x5341_4645_5F52_4356;

/// This boot's `BOOT_FLAG_*` (`BOOT_FLAG_SAFE_MODE`, `BOOT_FLAG_ROLLBACK_READY`); 0 before init.
#[no_mangle]
pub extern "C" fn __mkp_dho900_boot_flags() -> u32 {
    // SAFETY: init publishes a static kernel PAL with Release ordering.
    unsafe { ACQ_PAL.load(Ordering::Acquire).as_ref() }.map_or(0, |pal| pal.boot_flags)
}

/// Asks the kernel for a safe-mode recovery restart: `REBOOT_RETRY_NORMAL`,
/// `REBOOT_RESET_LOCAL` or `REBOOT_ROLLBACK_KERNEL`. Restarts and does not return when it
/// worked; otherwise a negative errno with nothing changed (`-EPERM` outside safe mode or from
/// a lease's domain, `-ENOENT` with no update to roll back, `-EBADMSG` when the old kernel no
/// longer verifies).
#[no_mangle]
pub extern "C" fn __mkp_dho900_recover(mode: u32, confirm_magic: u64) -> i32 {
    use makepad_os_core::abi::{reboot_mode_check, REBOOT_RESET_LOCAL, REBOOT_RETRY_NORMAL, REBOOT_ROLLBACK_KERNEL};
    if leased() { return -EPERM; }
    if confirm_magic != DHO900_RECOVER_MAGIC || !matches!(mode, REBOOT_RETRY_NORMAL | REBOOT_RESET_LOCAL | REBOOT_ROLLBACK_KERNEL) {
        return -EINVAL;
    }
    // SAFETY: init publishes a static kernel PAL with Release ordering.
    let Some(pal) = (unsafe { ACQ_PAL.load(Ordering::Acquire).as_ref() }) else { return -ENODEV };
    if pal.version < 11 { return -38; }
    if let Err(e) = reboot_mode_check(mode, pal.boot_flags) { return e; }
    (pal.reboot_mode)(mode)
}

/// A devhub lease's domain (a thread bound to its lease's environment, and every thread it
/// starts) never drives the scope: the resident app owns the FPGA, the XDMA engine, the front
/// panel and its restarts. A lease's instance views the resident app's stream instead.
fn leased() -> bool {
    #[cfg(not(test))]
    { shim::set_domain_fs_cap::bound() }
    #[cfg(test)]
    { false }
}

/// Registers the host symbols, initializes the front panel and starts the FPGA attach on a
/// thread of its own; returns without waiting for the FPGA. Called once.
pub fn init(pal: &'static KernelPalTable) {
    // Always register the host symbols so JITted code links cleanly even if PCIe is absent.
    for (name, addr) in [
        ("__mkp_dho900_configure", __mkp_dho900_configure as *const () as usize),
        ("__mkp_dho900_reboot_to_stock", __mkp_dho900_reboot_to_stock as *const () as usize),
        ("__mkp_dho900_boot_flags", __mkp_dho900_boot_flags as *const () as usize),
        ("__mkp_dho900_recover", __mkp_dho900_recover as *const () as usize),
        ("__mkp_dho900_capture", __mkp_dho900_capture as *const () as usize),
        ("__mkp_dho900_panel_read", __mkp_dho900_panel_read as *const () as usize),
        ("__mkp_dho900_panel_write", __mkp_dho900_panel_write as *const () as usize),
    ] {
        if !shim::register_host_symbol(name, addr) {
            println!("[dho900-bridge] WARNING: host symbol table full registering {name}");
        }
    }

    // Front-Panel MCU UART0 (`0xff18_0000`) is already initialized at 1.5 Mbaud 8N1 by the RK3399 kernel.
    #[cfg(target_arch = "aarch64")]
    {
        let mut guard = PANEL_UART.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(Dw8250::new(PalMmio::from_pa(UART0_BASE)));
        }
    }

    ACQ_PAL.store(pal as *const KernelPalTable as *mut KernelPalTable, Ordering::Release);

    let spawned = std::thread::Builder::new().name("dho900-fpga-attach".into()).spawn(move || {
        // The little cores: the A72s keep booting the UI meanwhile.
        if pal.version >= 10 {
            (pal.thread_set_sched)(SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY);
        }
        attach_and_publish(pal);
    });
    if let Err(e) = spawned {
        println!("[dho900-bridge] cannot start dho900-fpga-attach ({e}); attaching the FPGA now");
        attach_and_publish(pal);
    }
    start_hdmi_link(pal);
}

/// Attaches the FPGA and publishes the bridge and then its state.
fn attach_and_publish(pal: &'static KernelPalTable) {
    let bridge = attach_fpga(pal);
    let state = if bridge.is_some() { Attach::Ready } else { Attach::Failed };
    *ACQ_BRIDGE.lock().unwrap_or_else(|e| e.into_inner()) = bridge;
    BRIDGE_STATE.set(state);
}

/// Waits for the kernel's FPGA bring-up, then finds the Xilinx XDMA endpoint (`10ee:7022`),
/// maps its BARs, aligns the ADC cores and sets up live CH1. None: no FPGA to acquire from.
fn attach_fpga(pal: &'static KernelPalTable) -> Option<AcqBridge> {
    // Blocks while the kernel boots the FPGA after a cold power-on.
    let dev_count = (pal.pci_device_count)();
    let mut found_idx = None;
    for idx in 0..dev_count {
        let mut desc = PciDeviceDesc::default();
        if (pal.pci_device_info)(idx, &mut desc) == 0
            && desc.vendor_id == XDMA_VENDOR
            && desc.device_id == XDMA_DEVICE
        {
            found_idx = Some(idx);
            break;
        }
    }
    let Some(pci_idx) = found_idx else {
        println!("[dho900-bridge] Xilinx XDMA 10ee:7022 not present on PCIe ({dev_count} devices)");
        return None;
    };

    let (mut bar0_va, mut bar0_sz) = (0u64, 0u64);
    let (mut bar1_va, mut bar1_sz) = (0u64, 0u64);
    if (pal.pci_map_bar)(pci_idx, 0, 0, &mut bar0_va, &mut bar0_sz) != 0 || bar0_va == 0 {
        println!("[dho900-bridge] failed to map XDMA BAR0");
        return None;
    }
    if (pal.pci_map_bar)(pci_idx, 1, 0, &mut bar1_va, &mut bar1_sz) != 0 || bar1_va == 0 {
        println!("[dho900-bridge] failed to map Zynq FPGA BAR1");
        return None;
    }

    let mut xdma = match Xdma::probe(PalMmio::from_va(bar0_va)) {
        Ok(x) => x,
        Err(e) => {
            println!("[dho900-bridge] XDMA probe failed: {e:?}");
            return None;
        }
    };
    xdma.timeout_ns = 150_000_000;

    let bar1 = Bar1Bus::new(PalMmio::from_va(bar1_va));
    let ver = bar1.rd(REG_VERSION);
    let ddr_st = bar1.rd(DDR_STATUS);
    let adc_c = bar1.rd(ADC_CTRL);
    let core_align_live = bar1.rd(CORE_ALIGN);

    if ver != VERSION_MAIN || (ddr_st & (1 << 29)) == 0 {
        println!("[dho900-bridge] FPGA not in MAIN/DDR-ready state (ver={ver:#x}, ddr={ddr_st:#x})");
        return None;
    }

    let (Some(desc_buf), Some(wb_buf), Some(sample_buf)) = (
        PalDmaBuf::alloc(pal, 4096),
        PalDmaBuf::alloc(pal, 4096),
        PalDmaBuf::alloc(pal, 256 * 1024),
    ) else {
        println!("[dho900-bridge] failed to allocate XDMA DMA32 ring/sample buffers");
        return None;
    };
    let Ok(ring) = DmaRing::new(desc_buf, wb_buf) else {
        println!("[dho900-bridge] failed to build XDMA DmaRing");
        return None;
    };

    let mut fpga = Fpga::new(MmioFpga(Bar1Bus::new(PalMmio::from_va(bar1_va))));
    let clock = PalClock::new(pal);

    // SPU_CTRL (0x1000) and FRAME_CTRL (0x1010) are write-only on Zynq silicon (reads return
    // stale BAR1 bus data from DDR_STATUS); seed them and ADC_GAIN/SCU registers to their clean
    // post-cold-boot idle values so RMW calls never re-assert SPU_ADC_SYNC or leave segmented /
    // high-MEMSEL state behind from a prior OS boot.
    fpga.sh.set(SPU_CTRL, 0);
    fpga.wr(SPU_CTRL, 0);
    fpga.sh.set(FRAME_CTRL, 0x2000_0000);
    fpga.wr(FRAME_CTRL, 0x2000_0000);
    let adc_ctrl_init = (adc_c & 0xff0f_ffff) | (0xf << 20) | 1;
    fpga.sh.set(ADC_CTRL, adc_ctrl_init);
    fpga.wr(ADC_CTRL, adc_ctrl_init);
    fpga.sh.set(ADC_GAIN, 0x5555_5555);
    fpga.wr(ADC_GAIN, 0x5555_5555);
    fpga.sh.set(CORE_ALIGN, core_align_live);
    fpga.sh.set(SCU_CTRL, 0);
    fpga.wr(SCU_CTRL, 0);
    fpga.sh.set(SCU_MODE, 1 << 23);
    fpga.wr(SCU_MODE, 1 << 23);
    fpga.sh.set(acq::scu::REC, 0);
    fpga.wr(acq::scu::REC, 0);
    fpga.wr(acq::scu::SCAN, 0);
    for lane in 0..4 {
        fpga.wr(acq::wpu::GAIN[lane], 1024);
        fpga.wr(acq::wpu::OFFSET[lane], 0);
    }

    // Align ADC core preambles once so 4-channel pairs always unpack in [CH1, CH2, CH3, CH4]
    // order across reboots/kexecs, preserving the boot sync-delay in ADC reg 0x06 and restoring
    // ADC_CTRL bit range afterwards (matching `adc_spu::cold_boot` steps 16 & 18).
    let mut adc = AdcRegs::new();
    adc.r[0x06] = adc_spu::adc_read(&mut fpga, &clock, 0x06);
    let pre0 = adc_spu::core_alignment(&mut fpga, &clock, &mut adc);
    fpga.rmw(ADC_CTRL, |s| (s & 0xff0f_ffff) | (0xf << 20) | 1);
    clock.wait(1_000_000);

    acq::stop(&mut fpga, &clock);
    acq::set_segment(&mut fpga, 0, 1000);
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

    let (h2c, c2h) = xdma.channels();
    println!(
        "[dho900-bridge] LIVE XDMA (h2c={h2c}, c2h={c2h}) + Zynq FPGA ver={ver:#x} ddr={ddr_st:#x} align={:#x} pre0={pre0:#x}",
        fpga.rd(CORE_ALIGN)
    );
    Some(AcqBridge {
        pal,
        xdma,
        ring,
        sample_buf,
        fpga,
        ch_mask: 0x1,
        points: 1000,
        auto_trig: true,
        timebase_ps: 100_000_000,
        captures: 0,
        applied_gen: 0,
    })
}

/// Configure FPGA/ADC acquisition parameters. Returns `0` on success, `-EAGAIN` while the FPGA
/// attaches (send them again), `-ENODEV` without an FPGA.
#[no_mangle]
pub extern "C" fn __mkp_dho900_configure(
    ch_mask: u8,
    rate_hz: u64,
    points: u32,
    volts_per_div: f64,
    trig_ch: u8,
    trig_rising: u8,
    trig_level_v: f64,
    auto_trig: u8,
) -> i32 {
    if leased() { return -EPERM; }
    let mask = if ch_mask & 0x0f == 0 { 0x01 } else { ch_mask & 0x0f };
    let ratio = acq::ratio_for_mask(mask);
    let depth = points.clamp(64, 1_000_000);
    let rate = rate_hz.clamp(1_000, acq::max_rate_hz(ratio));
    let vpd = if volts_per_div.is_finite() && volts_per_div > 0.0 {
        volts_per_div
    } else {
        1.0
    };
    let scale_nv = ((vpd * 1e9) as i64).clamp(1_000_000, 100_000_000_000);
    let trig_source = trig_ch.clamp(1, 4);
    let level_nv = if trig_level_v.is_finite() {
        (trig_level_v * 1e9) as i64
    } else {
        0
    };
    let timebase_ps = (u128::from(depth) * 1_000_000_000_000u128 / (u128::from(rate) * 10))
        .clamp(1_000, 100_000_000_000_000) as u64;

    // Wait-free, even while `dso-acquisition` is inside a capture: the next capture applies it.
    // Refused while the FPGA attaches; the caller sends its settings again.
    let status = PENDING_CFG.publish_if_ready(BRIDGE_STATE.get(), AcqConfig {
        ch_mask: mask,
        rate_hz: rate,
        points: depth,
        scale_nv,
        trig_ch: trig_source,
        trig_rising: trig_rising != 0,
        level_nv,
        auto_trig: auto_trig != 0,
        timebase_ps,
    });
    if status != 0 {
        return status;
    }
    // SAFETY: `ACQ_PAL` is null or the kernel's table, which lives as long as the kernel.
    if let Some(pal) = unsafe { ACQ_PAL.load(Ordering::Acquire).as_ref() } {
        (pal.futex_wake)(PENDING_CFG.dirty_gen_ptr(), 1);
    }
    0
}

/// Puts the newest published settings on the hardware, unless they are there already. Runs on
/// `dso-acquisition`, between captures.
fn apply_pending_config(eng: &mut AcqBridge) {
    let Some((generation, cfg)) = PENDING_CFG.snapshot_if_dirty(eng.applied_gen) else {
        return;
    };
    let clock = PalClock::new(eng.pal);
    acq::stop(&mut eng.fpga, &clock);
    acq::set_segment(&mut eng.fpga, 0, cfg.points);
    acq::set_timebase(
        &mut eng.fpga,
        &clock,
        &Timebase { ch_mask: cfg.ch_mask, rate_hz: cfg.rate_hz, depth: cfg.points, post_points: cfg.points / 2, k: 1 },
    );
    let unity = acq::wpu_gain(1.0, None);
    for ch in 0..4 {
        if cfg.ch_mask & (1 << ch) != 0 {
            acq::set_channel_gain(&mut eng.fpga, cfg.ch_mask, ch, &unity);
        }
    }
    acq::set_trigger(
        &mut eng.fpga,
        &Trigger::Edge { ch: cfg.trig_ch, rising: cfg.trig_rising, level_nv: cfg.level_nv },
        &Levels::new(cfg.scale_nv),
    );
    acq::set_auto(&mut eng.fpga, cfg.auto_trig, cfg.timebase_ps, 0);

    eng.ch_mask = cfg.ch_mask;
    eng.points = cfg.points;
    eng.auto_trig = cfg.auto_trig;
    eng.timebase_ps = cfg.timebase_ps;
    eng.applied_gen = generation;
}

/// Capture one live acquisition frame via XDMA C2H and unpack per-channel `u16` samples into
/// `out_samples` (`4 * cap_per_ch` slots) and `out_counts` (`4` u32s).
///
/// Returns `> 0` (hardware frame sequence counter) on success, `0` on trigger timeout, `-EAGAIN`
/// while the FPGA attaches, `-ENODEV` without an FPGA, other `< 0` on error.
#[no_mangle]
pub extern "C" fn __mkp_dho900_capture(
    ch_mask: u8,
    out_samples: *mut u16,
    cap_per_ch: u32,
    out_counts: *mut u32,
    out_forced: *mut u8,
) -> i64 {
    if leased() {
        return -i64::from(EPERM);
    }
    if out_samples.is_null() || out_counts.is_null() || cap_per_ch == 0 {
        return -i64::from(EINVAL);
    }
    let status = BRIDGE_STATE.get().status();
    if status != 0 {
        return i64::from(status);
    }
    let mut guard = ACQ_BRIDGE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(eng) = guard.as_mut() else {
        return -i64::from(ENODEV);
    };
    apply_pending_config(eng);

    let eff_mask = if ch_mask & 0x0f != 0 { ch_mask & 0x0f } else { eng.ch_mask };
    let pts = eng.points.min(cap_per_ch.saturating_add(HEADER_WORDS as u32)).max(64);
    let ratio = acq::ratio_for_mask(eff_mask);
    let need_bytes = (2 * ratio * acq::roundup8(pts)) as usize;
    if need_bytes > eng.sample_buf.len() {
        let Some(bigger) = PalDmaBuf::alloc(eng.pal, need_bytes) else {
            return -i64::from(EIO);
        };
        eng.sample_buf = bigger;
    }

    let clock = PalClock::new(eng.pal);
    let cfg = CaptureConfig {
        ch_mask: eff_mask,
        first: 0,
        points: pts,
        timeout_ns: 120_000_000,
        force_after_ns: eng.auto_trig.then(|| acq::adaptive_force_after_ns(eng.timebase_ps)),
    };
    let mut src = XdmaFrameSource {
        xdma: &mut eng.xdma,
        ring: &eng.ring,
        sample_buf: &eng.sample_buf,
        clock,
    };

    match acq::capture(&mut eng.fpga, &clock, &mut src, &cfg) {
        Ok(cap) => {
            crate::perf_telemetry::note_acq_frame((eng.pal.monotonic_ns)(), cap.forced);
            eng.captures = eng.captures.saturating_add(1).max(1);
            let unpacked = acq::unpack(&cap.frame, eff_mask, HEADER_WORDS);
            let cap_usize = cap_per_ch as usize;
            for ch in 0..4 {
                let samples = &unpacked[ch];
                let n = samples.len().min(cap_usize);
                // SAFETY: caller provides `out_samples` of `4 * cap_per_ch` u16s and `out_counts` of 4 u32s.
                unsafe {
                    if n > 0 {
                        core::ptr::copy_nonoverlapping(
                            samples.as_ptr(),
                            out_samples.add(ch * cap_usize),
                            n,
                        );
                    }
                    out_counts.add(ch).write(n as u32);
                }
            }
            if !out_forced.is_null() {
                // SAFETY: non-null caller output pointer for forced-trigger flag.
                unsafe { out_forced.write(u8::from(cap.forced)) };
            }
            eng.captures
        }
        Err(CaptureError::NoTrigger) => {
            // Settings published during the wait are on the hardware before the next arm.
            if PENDING_CFG.dirty_gen() != eng.applied_gen {
                apply_pending_config(eng);
            }
            0
        }
        Err(CaptureError::Frame) => -i64::from(EIO),
    }
}

/// Non-blocking read of raw bytes from Front-Panel MCU UART0. Returns bytes read (`>= 0`) or `< 0`.
#[no_mangle]
pub extern "C" fn __mkp_dho900_panel_read(out: *mut u8, cap: usize) -> isize {
    if leased() {
        return -(EPERM as isize);
    }
    if out.is_null() {
        return -(EINVAL as isize);
    }
    if cap == 0 {
        return 0;
    }
    let mut guard = PANEL_UART.lock().unwrap_or_else(|e| e.into_inner());
    let Some(uart) = guard.as_mut() else {
        return -(ENODEV as isize);
    };
    // SAFETY: caller guarantees `out` points to `cap` writable bytes.
    let buf = unsafe { core::slice::from_raw_parts_mut(out, cap) };
    uart.read(buf) as isize
}

/// Write raw bytes (LEDs / power-cancel / UI-loaded) to Front-Panel MCU UART0.
#[no_mangle]
pub extern "C" fn __mkp_dho900_panel_write(data: *const u8, len: usize) -> isize {
    if leased() {
        return -(EPERM as isize);
    }
    if data.is_null() && len > 0 {
        return -(EINVAL as isize);
    }
    if len == 0 {
        return 0;
    }
    let mut guard = PANEL_UART.lock().unwrap_or_else(|e| e.into_inner());
    let Some(uart) = guard.as_mut() else {
        return -(ENODEV as isize);
    };
    // SAFETY: caller guarantees `data` points to `len` readable bytes.
    let slice = unsafe { core::slice::from_raw_parts(data, len) };
    let sent = uart.write(slice);
    drop(guard);
    if sent < len {
        eprintln!("[dho900-bridge] panel UART TX stalled after {sent}/{len} bytes");
    }
    sent as isize
}

// PAL futex keys must be in the guest address range. Pixels and the display page are
// DMA mappings, so the two wake words live in this image for its entire lifetime.
static HDMI_COMMAND: AtomicU32 = AtomicU32::new(0);
static HDMI_DISPLAY: OnceLock<(&'static KernelPalTable, &'static HdmiMailbox)> = OnceLock::new();

fn notify_display(pal: &KernelPalTable) {
    HDMI_COMMAND.fetch_add(1, Ordering::Release);
    (pal.futex_wake)(HDMI_COMMAND.as_ptr(), 1);
}

/// Single consumer, the GPU worker. Ownership lasts until JS0 retirement.
pub fn hdmi_acquire() -> Option<HdmiFrame> {
    HDMI_DISPLAY.get()?.1.acquire()
}

pub fn hdmi_finish(frame: HdmiFrame, present: bool) {
    let Some(&(pal, page)) = HDMI_DISPLAY.get() else { return };
    page.finish(frame, present);
    notify_display(pal);
}

fn display_page(pal: &'static KernelPalTable) -> Option<&'static HdmiMailbox> {
    let fb = &pal.fb;
    let visible = u64::from(fb.stride_pixels).checked_mul(u64::from(fb.height))?.checked_mul(4)?;
    let address = pal.fb_va.checked_add(visible)?;
    let page = address as *const HdmiMailbox;
    if fb.present != 1 || fb.bpp != 32 || pal.fb_va == 0 || !page.is_aligned()
        || fb.size != visible.checked_add(core::mem::size_of::<HdmiMailbox>() as u64)?
    {
        return None;
    }
    // SAFETY: the RK3399 kernel reserves the additional page beyond the scanout rows
    // for this aligned mailbox and initializes it before handing off the PAL table.
    let page = unsafe { &*page };
    page.compatible().then_some(page)
}

fn start_hdmi_link(pal: &'static KernelPalTable) {
    let Some(page) = display_page(pal) else {
        println!("[dho900-hdmi] no compatible display mailbox");
        return;
    };
    if HDMI_DISPLAY.set((pal, page)).is_err() { return; }
    page.report_key.store(HDMI_LINK.wake.as_ptr() as u64, Ordering::Release);
    page.request_key.store(HDMI_COMMAND.as_ptr() as u64, Ordering::Release);
    let mut nonce = [0u8; 8];
    if (pal.getrandom)(nonce.as_mut_ptr(), nonce.len()) < nonce.len() {
        nonce = ((pal.monotonic_ns)() ^ 0x9e37_79b9_7f4a_7c15).to_le_bytes();
    }
    let spawned = std::thread::Builder::new().name("dho900-hdmi".into()).spawn(move || {
        if pal.version >= 10 {
            (pal.thread_set_sched)(SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY);
        }
        let mut exchange = HdmiExchange::new(u64::from_le_bytes(nonce));
        loop {
            let woken = HDMI_LINK.wake.load(Ordering::Acquire);
            let joined = exchange.joined();
            if exchange.turn(&HDMI_LINK, page, (pal.monotonic_ns)()) {
                notify_display(pal);
            }
            if exchange.joined() && !joined {
                println!("[dho900-hdmi] the kernel's HDMI worker answered: HDMI head reported");
            }
            if page.report_pending() { continue; }
            let wait = exchange.deadline_ns().map_or(-1, |deadline| deadline.saturating_sub((pal.monotonic_ns)()) as i64);
            (pal.futex_wait)(HDMI_LINK.wake.as_ptr(), woken, wait);
        }
    });
    if let Err(e) = spawned {
        println!("[dho900-hdmi] cannot start ({e}): HDMI head not reported");
    }
}
