//! Bring-up of the Rockchip RK3399 (Rigol DHO900) after the MMU is on: device tree checks,
//! the device window, the fan, the console, the memory map (TrustZone and `ramoops` carved
//! out), the direct map, frames and heap, the GIC and the tick, the TSADC's hardware thermal
//! shutdown, the other five cores, the boot store, and the `KernelPalTable`.

use super::{boot_prof, store_mmap};
use super::rk3399_sd::{self, SdBootContext};
use super::{irq::{self, PlatformIrq}, psci::{self, BringUp}};
#[path = "usb_store.rs"]
mod usb_store;

use super::{dwc3_usb, mm_heap, mmu, ota_safe, pal_arm64, timer, uart8250, MAX_CPUS};
use alloc::{boxed::Box, vec, vec::Vec};
use core::arch::asm;
use makepad_os_core::abi::{BOOT_FLAG_SAFE_MODE, USB_BLK_WRITE_ALLOW, USB_BLK_WRITE_FLUSH, USB_BLK_WRITE_PROTECTED, VA_HHDM_BASE, VA_MMIO_BASE};
use makepad_os_core::arm64::{heap_ram_store_bytes, initrd_is_store, ram_store_bytes, redact_bootargs, BootNetwork, HEAP_RAM_STORE_MAX, KEXEC_MAX_BYTES, KEXEC_SLOTS, PteFlags, TIMER_PPI_INTID};
use makepad_os_core::block_cache::{CacheStats, CachedBlockDevice};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::{CoreRole, HalError, IrqController};
use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE, STORE_MIN_BLOCKS};
use makepad_os_core::lockdep::rank;
use super::sched_arm64::{KMutex, KMutexGuard};
use makepad_os_rk3399_soc::cru_grf::Cru;
use makepad_os_rk3399_soc::dwmmc::{DwMmc, FastPathOptions, ParmTable, SdBlockDevice};
use makepad_os_rk3399_soc::mmio::{poll_until, MmioSpace};
use makepad_os_rk3399_soc::{boot_control, ext4_pinned::Ext4PinnedFileDevice, SocError, SocResult};
use makepad_os_usb_class::registry;
use makepad_os_rk3399_soc::{i2c::{rk808, I2c, I2C0_BASE}, rk808_rtc};
use makepad_os_rk3399_soc::opp::{bring_up_dho924s, GpuClockPlan, OppTarget};
use makepad_os_rk3399_soc::tsadc_pwm_wdt::{arm_decision, tsadc_reset_from_id, ArmDecision, ShutdownMode,
    Tsadc, Watchdog, CHAN_CPU, CHAN_GPU, SHUTDOWN_MC, TSADC_SRST_DEFAULT, TSADC_SRST_PCLK};

pub const RK3399_COMPATIBLE: &str = "rockchip,rk3399";
/// The SoC's peripheral window (PCIe, GIC, every APB/AHB block): mapped Device-nGnRnE.
pub const DEVICE_WINDOW_PA: u64 = 0xF800_0000;
pub const DEVICE_WINDOW_LEN: u64 = 0x0800_0000;
/// Carve-outs the kernel never hands out, whatever the device tree says: the TrustZone
/// (BL31/OP-TEE) region and the loader's `ramoops` crash log.
const GIC_ITS_LPI_0: DtbMemRegion = DtbMemRegion { base: 0x0240_0000, size: 0x0010_0000 };
const GIC_ITS_LPI_1: DtbMemRegion = DtbMemRegion { base: 0x0a30_0000, size: 0x0018_0000 };
pub const TRUSTZONE: DtbMemRegion = DtbMemRegion { base: 0x0840_0000, size: 0x01E0_0000 };
pub const RAMOOPS: DtbMemRegion = DtbMemRegion { base: 0x0011_0000, size: 0x000E_0000 };
/// The early identity map holds the device tree in two 2 MiB blocks from its 2 MiB boundary.
const DTB_WINDOW: u64 = 4 << 20;
const DTB_MAGIC: u32 = 0xD00D_FEED;
const TICK_MS: u64 = 4;

fn halt() -> ! {
    loop {
        // SAFETY: nothing to do on this core.
        unsafe { asm!("wfe", options(nomem, nostack)) }
    }
}

/// The tree's length, from its header at `pa` (identity-mapped): `None` unless the magic is
/// there and the whole tree lies inside the early window.
fn dtb_len(pa: u64) -> Option<usize> {
    if pa == 0 || pa % 8 != 0 || pa >= 1 << 32 {
        return None;
    }
    let word = |at: u64| u32::from_be(unsafe { ((pa + at) as *const u32).read_volatile() });
    if word(0) != DTB_MAGIC {
        return None;
    }
    let total = word(4) as u64;
    let window_end = (pa & !((2 << 20) - 1)) + DTB_WINDOW;
    (total >= 40 && pa + total <= window_end.min(1 << 32)).then_some(total as usize)
}

/// The console's UART from `/chosen/stdout-path` (through `/aliases`), else UART2.
fn console_uart_pa(dtb: &DtbView) -> u64 {
    let path = dtb.chosen_stdout_path().and_then(|p| {
        if p.starts_with('/') {
            Some(p)
        } else {
            dtb.top_level("aliases")?.prop(p)?.as_str()
        }
    });
    path.and_then(|p| p.rsplit_once('@'))
        .and_then(|(_, unit)| u64::from_str_radix(unit, 16).ok())
        .filter(|pa| (DEVICE_WINDOW_PA..DEVICE_WINDOW_PA + DEVICE_WINDOW_LEN).contains(pa))
        .unwrap_or(uart8250::UART2_PA)
}

/// Kernel-owned volatile binding of `makepad_os_rk3399_soc::mmio::MmioSpace`: physical address
/// `pa` is reached at `pa + va_offset` inside the mapped Device-nGnRnE window. Kept in the
/// kernel so `makepad_os_rk3399_soc` compiles with `#![forbid(unsafe_code)]`.
#[derive(Clone, Copy, Debug)]
pub struct PhysMmio {
    pub va_offset: u64,
    /// Generic-timer frequency in Hz (`CNTFRQ_EL0`; 24 MHz on the RK3399).
    pub timer_hz: u64,
}

impl PhysMmio {
    /// # Safety
    /// Every physical register address later passed to it must be mapped as device memory at
    /// `pa + va_offset`.
    pub const unsafe fn new(va_offset: u64, timer_hz: u64) -> Self {
        Self { va_offset, timer_hz }
    }

    #[inline]
    fn ticks(&self) -> u64 {
        let t: u64;
        // SAFETY: reading the virtual counter has no side effects.
        unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) t, options(nomem, nostack, preserves_flags)) };
        t
    }
}

impl MmioSpace for PhysMmio {
    #[inline]
    fn read32(&self, addr: u64) -> u32 {
        // SAFETY: `new`'s contract: the register is mapped as device memory.
        unsafe { ((addr + self.va_offset) as *const u32).read_volatile() }
    }
    #[inline]
    fn write32(&self, addr: u64, value: u32) {
        rk3399_sd::observe_sd_write(addr, value);
        // SAFETY: as for `read32`.
        unsafe { ((addr + self.va_offset) as *mut u32).write_volatile(value) }
    }
    fn delay_us(&self, us: u64) {
        let hz = self.timer_hz.max(1);
        let start = self.ticks();
        let wait = us.saturating_mul(hz) / 1_000_000;
        while self.ticks().wrapping_sub(start) < wait.max(1) {
            core::hint::spin_loop();
        }
    }
    fn now_us(&self) -> u64 {
        let hz = self.timer_hz.max(1);
        ((self.ticks() as u128 * 1_000_000) / hz as u128) as u64
    }
}

pub fn soc_mmio() -> PhysMmio {
    // SAFETY: the whole device window is mapped at `VA_MMIO_BASE + pa` before any driver runs.
    unsafe { PhysMmio::new(VA_MMIO_BASE, timer::freq_hz()) }
}

/// Serializes every read-modify-write of `PMU_PWRDN_CON` and `PMU_BUS_IDLE_REQ` (plain registers,
/// not hiword-masked), whichever core or driver makes it.
pub(super) static PMU_LOCK: KMutex<(), { rank::KMUTEX_HW_BUS }> = KMutex::new(());

/// Serialized RK3399 PMU power-domain power-up and bus-idle exit (20 ms bounded polls each).
/// True iff `PMU_PWRDN_ST & pd == 0` and `(PMU_BUS_IDLE_ST | PMU_BUS_IDLE_ACK) & idle == 0`.
pub(super) fn pmu_power_up_and_unidle(pd: u32, idle: u32) -> bool {
    let _guard = PMU_LOCK.lock();
    makepad_os_rk3399_soc::pmu::power_up_and_unidle_unlocked(&soc_mmio(), pd, idle)
}

pub(super) fn usb3_prepare(ctl: usize) -> Option<makepad_os_rk3399_soc::pmu::Usb3PhyMode> {
    let mode = makepad_os_rk3399_soc::pmu::usb3_prepare_with(&soc_mmio(), ctl, pmu_power_up_and_unidle);
    if ctl == 0 && mode.is_some() { boot_prof::mark("usb_started"); }
    mode
}

// A heap-backed RAM store is one allocation: it must fit the heap's largest buddy order.
const _: () = assert!(HEAP_RAM_STORE_MAX.is_power_of_two() && (HEAP_RAM_STORE_MAX >> 12).trailing_zeros() as usize <= mm_heap::MAX_ORDER);

/// Whether the initrd at `s..e` holds a store superblock. Read through the direct map, which
/// covers it only inside a RAM bank and outside TrustZone; anything else is no store.
fn initrd_holds_store(banks: &[DtbMemRegion], s: u64, e: u64) -> bool {
    let head = 2 * STORE_BLOCK_SIZE as u64;
    if s.checked_add(head).is_none_or(|end| end > e) { return false; }
    let mapped = banks.iter().any(|b| b.base.next_multiple_of(4096) <= s && e <= (b.base + b.size) & !0xFFF);
    if !mapped || (s < TRUSTZONE.base + TRUSTZONE.size && TRUSTZONE.base < e) {
        return false;
    }
    // SAFETY: inside a bank the direct map covers (checked above), read-only.
    initrd_is_store(unsafe { core::slice::from_raw_parts((VA_HHDM_BASE + s) as *const u8, head as usize) })
}

/// Short ~2 kHz audible chirp on the DHO900 piezo beeper (`GPIO4_A3`), leaving the pin low.
pub(super) fn chirp(ms: u64) {
    use makepad_os_rk3399_soc::gpio::{dho900::BEEPER, Gpio};
    let gpio = Gpio::new(soc_mmio());
    gpio.set_output(BEEPER, false);
    let half_cycles = ms.saturating_mul(2);
    for _ in 0..half_cycles {
        gpio.write(BEEPER, true);
        timer::delay_us(250);
        gpio.write(BEEPER, false);
        timer::delay_us(250);
    }
}

/// Measure the live watchdog clock against the architectural counter. PCLK_WDT follows
/// the peripheral bus, and firmware is free to change its divider.
fn arm_watchdog() -> (Watchdog<PhysMmio>, u64) {
    use makepad_os_rk3399_soc::tsadc_pwm_wdt::{WDT_BASE, WDT_CCVR};
    let io = soc_mmio();
    let watchdog = Watchdog::new(io);
    // Longest hardware timeout during calibration, including the first reload.
    let _ = watchdog.start(1_000_000_000, 30_000);
    watchdog.kick();
    let t0 = timer::counter();
    let start = io.read32(WDT_BASE + WDT_CCVR);
    timer::delay_us(1000);
    let ticks = start.wrapping_sub(io.read32(WDT_BASE + WDT_CCVR));
    let elapsed = timer::counter().wrapping_sub(t0);
    if ticks == 0 || elapsed == 0 || !watchdog.is_running() { psci::system_reset(); }
    let hz = u64::from(ticks) * timer::freq_hz() / elapsed;
    let ms = watchdog.start(hz, 25_000).unwrap_or(0);
    watchdog.kick();
    (watchdog, ms)
}

pub fn boot(dtb_pa: u64, kernel_pa: u64) -> ! {
    mmu::init_kernel_layout(kernel_pa);
    // First, so a hang anywhere after this leaves its console where the stock OS can show it.
    super::pstore_console::linux_console_init();
    kprintln!("[boot] entered: kernel at {:#x}, device tree at {:#x}", kernel_pa, dtb_pa);
    timer::init();
    let Some(dtb_size) = dtb_len(dtb_pa) else { kprintln!("[boot] no device tree at {:#x}", dtb_pa); halt() };
    // SAFETY: identity-mapped read-only by the entry code, checked above.
    let blob: &'static [u8] = unsafe { core::slice::from_raw_parts(dtb_pa as *const u8, dtb_size) };
    let Ok(dtb) = DtbView::parse(blob) else { kprintln!("[boot] the device tree does not parse"); halt() };
    if !dtb.machine_is(RK3399_COMPATIBLE) {
        // No known device window: nothing here can reach the UART.
        kprintln!("[boot] not an RK3399 device tree");
        halt();
    }

    // Device window, then at once the fan: before anything that can take time or fail.
    if mmu::map_range(mmu::mmio_va(DEVICE_WINDOW_PA), DEVICE_WINDOW_PA, DEVICE_WINDOW_LEN, PteFlags::DeviceMmio).is_err() {
        halt();
    }
    uart8250::fan_on_early();
    psci::init(&dtb);
    let (watchdog, period) = arm_watchdog();
    chirp(60);
    // Anything the device tree places outside the window (nothing on the RK3399) gets pages.
    if let Some(gic) = dtb.find_node(|n| n.is_compatible("arm,gic-v3")) {
        for (base, size) in (0..2).filter_map(|i| gic.reg(i)) {
            if mmu::map_mmio(base, size).is_err() {
                halt();
            }
        }
    }
    uart8250::init(console_uart_pa(&dtb));
    kprintln!("[safety] watchdog period {} ms", period);
    let model = dtb.root().and_then(|r| r.prop("model")).and_then(|p| p.as_str()).unwrap_or("RK3399");
    kprintln!("MakepadOS arm64 on {}: kernel at {:#x} (linked at {:#x}, {} KiB), device tree at {:#x} ({} bytes)", model, kernel_pa, super::entry::kernel_link_base(), mmu::kernel_image_len() >> 10, dtb_pa, dtb_size);
    kprintln!("[safety] fan GPIO4_A5 {}", if uart8250::fan_is_on() { "on" } else { "NOT on: check the GPIO4 block" });

    // Memory: the banks into the direct map; banks minus every carve-out to the allocator.
    let banks = dtb.memory_regions();
    let initrd = dtb.chosen_initrd();
    let page = |r: DtbMemRegion| DtbMemRegion { base: r.base & !0xFFF, size: (r.base + r.size).next_multiple_of(4096) - (r.base & !0xFFF) };
    let mut cuts = [
        page(DtbMemRegion { base: kernel_pa, size: mmu::kernel_image_len() }),
        page(DtbMemRegion { base: dtb_pa, size: dtb_size as u64 }),
        TRUSTZONE,
        RAMOOPS,
        GIC_ITS_LPI_0,
        GIC_ITS_LPI_1,
        DtbMemRegion::default(), // initrd
        DtbMemRegion::default(), DtbMemRegion::default(), DtbMemRegion::default(), // kexec slots
        DtbMemRegion::default(), // stable fallback RAM store
    ];
    if let Some((s, e)) = initrd {
        cuts[6] = page(DtbMemRegion { base: s, size: e - s });
    }
    if dtb.reserved_regions().dropped != 0 { uart8250::fatal(|w| { let _ = writeln!(w,"too many reserved RAM regions"); }); }
    // Reserve only proven RAM. Loader reservations, initrd, Image/BSS and DTB can land
    // inside any slot. A hole shortens or removes that slot, including on the next boot.
    let free = dtb.usable_memory(&cuts[..7]);
    for (cut, base) in cuts[7..].iter_mut().zip(KEXEC_SLOTS) {
        for bank in free.as_slice() {
            if let Some(end) = bank.base.checked_add(bank.size) {
                if bank.base <= base && base < end {
                    *cut = DtbMemRegion { base, size: (end - base).min(KEXEC_MAX_BYTES as u64) & !4095 };
                    break;
                }
            }
        }
    }
    for b in banks.as_slice() {
        let base = b.base.next_multiple_of(4096);
        let end = (b.base + b.size) & !0xFFF;
        // TrustZone is never in the direct map, even if a bank claims it.
        for part in split_out(DtbMemRegion { base, size: end.saturating_sub(base) }, TRUSTZONE) {
            if part.size != 0 && mmu::map_range(VA_HHDM_BASE + part.base, part.base, part.size, PteFlags::KernelRw).is_err() {
                uart8250::fatal(|w| {
                    let _ = writeln!(w, "[mm] cannot map RAM {:#x}+{:#x} into the direct map", part.base, part.size);
                });
            }
        }
    }
    // Keep the entire RAM store outside every possible kexec destination, even
    // when the current kernel occupies part of one. The next boot derives the same
    // address from the DTB before its frame allocator can write anything there.
    // Only a store image in the initrd replaces it: a stock device tree may still name
    // a Linux initramfs, which must not leave the RAM store without its carve-out.
    if !initrd.is_some_and(|(s, e)| initrd_holds_store(banks.as_slice(), s, e)) {
        let size = ram_store_bytes(banks.total_bytes());
        let mut excluded = cuts;
        for (r, base) in excluded[7..10].iter_mut().zip(KEXEC_SLOTS) {
            *r = DtbMemRegion { base, size: KEXEC_MAX_BYTES as u64 };
        }
        let available = dtb.usable_memory(&excluded);
        if let Some(base) = available.as_slice().iter().filter_map(|r| {
            let end = r.base.checked_add(r.size)? & !4095;
            end.checked_sub(size).filter(|&p| p >= r.base)
        }).max() {
            cuts[10] = DtbMemRegion { base, size };
        }
    }
    let usable = dtb.usable_memory(&cuts);
    // A loader may list ramoops only under reserved-memory, outside its usable banks.
    for pa in (RAMOOPS.base..RAMOOPS.base + RAMOOPS.size).step_by(4096) {
        let va = mmu::phys_to_virt(pa);
        if mmu::translate(va) != Some(pa) && mmu::map_page(va, pa, PteFlags::KernelRw).is_err() { halt(); }
    }
    // Refuse an inconsistent loader map before formatting a crash header over live data.
    let pstore_end = RAMOOPS.base + RAMOOPS.size;
    if [cuts[0], cuts[1], cuts[6]].iter().any(|r| r.size != 0 && r.base < pstore_end && RAMOOPS.base < r.base.saturating_add(r.size)) {
        uart8250::fatal(|w| { let _ = writeln!(w, "[pstore] loader data overlaps ramoops"); });
    }
    let (epoch, elapsed) = super::pstore_console::init();
    kprintln!("[boot] epoch {} prior uptime {} ms", epoch, elapsed);
    mmu::mark_hhdm_ready();
    let frames = mm_heap::init_frames(usable.as_slice());
    kprintln!(
        "[mm] {} MiB in {} bank(s), {} MiB usable in {} range(s), {} of {} frames free; TrustZone {:#x}..{:#x} and ramoops kept out{}",
        banks.total_bytes() >> 20,
        banks.len(),
        usable.total_bytes() >> 20,
        usable.len(),
        frames,
        mm_heap::total_frame_count(),
        TRUSTZONE.base,
        TRUSTZONE.base + TRUSTZONE.size,
        if usable.dropped + banks.dropped != 0 { " (some ranges did not fit the list)" } else { "" }
    );
    if frames == 0 {
        uart8250::fatal(|w| {
            let _ = writeln!(w, "[mm] no usable memory");
        });
    }

    // Interrupts and the tick.
    psci::register_boot_core();
    match PlatformIrq::probe(&dtb, VA_MMIO_BASE) {
        Some(PlatformIrq::GicV3(gic)) => {
            irq::install_gic(&gic);
            // SAFETY: interrupts are masked on this core.
            match unsafe { gic.init() } {
                Ok(()) => {
                    gic.enable(TIMER_PPI_INTID);
                    timer::arm_tick_ms(TICK_MS);
                    // SAFETY: unmasking IRQs now the GIC and the vectors are ready.
                    unsafe { asm!("msr daifclr, #2", options(nomem, nostack)) };
                    kprintln!("[irq] GICv3: {} lines, redistributor of core 0 found by affinity; {} ms tick at {} Hz", gic.lines(), TICK_MS, timer::freq_hz());
                }
                Err(e) => kprintln!("[irq] GICv3 init failed: {:?}", e),
            }
        }
        Some(other) => {
            // Not this board's controller: bring it up masked, no tick.
            // SAFETY: interrupts are masked on this core.
            let r = unsafe { other.controller().init() };
            kprintln!("[irq] the device tree's controller is not a GICv3 ({:?}); no tick", r);
        }
        None => kprintln!("[irq] no interrupt controller in the device tree"),
    }

    // Hardware thermal shutdown, independent of any software from here on.
    let io = soc_mmio();
    let tsadc = Tsadc::new(&io);
    let mut cpu_mc = None;
    let thermal = (|| -> SocResult<()> {
        tsadc.enable_clocks();
        let cru = Cru::new(&io);
        cru.reset_deassert(TSADC_SRST_PCLK)?;
        tsadc.disarm();
        tsadc.configure_clock_750khz();
        let reset = dtb.find_node(|n| n.unit_addr == "ff260000").and_then(|n| n.prop("resets"))
            .and_then(|p| p.value.get(4..8)?.try_into().ok())
            .and_then(|cell| tsadc_reset_from_id(u32::from_be_bytes(cell))).unwrap_or(TSADC_SRST_DEFAULT);
        cru.reset_pulse(reset, 20)?;
        io.delay_us(20);
        kprintln!("[safety] TSADC before: {:?}", tsadc.diag());
        tsadc.power_up();
        let chans = [CHAN_CPU, CHAN_GPU];
        let code = tsadc.start_conversions(&chans, SHUTDOWN_MC)?;
        let _ = poll_until(&io, 30_000, || tsadc.read_mc(CHAN_CPU).is_ok() && tsadc.read_mc(CHAN_GPU).is_ok());
        let codes = [tsadc.raw_code(CHAN_CPU), tsadc.raw_code(CHAN_GPU)];
        cpu_mc = makepad_os_rk3399_soc::tsadc_pwm_wdt::code_to_mc(codes[0]);
        let gpu_mc = makepad_os_rk3399_soc::tsadc_pwm_wdt::code_to_mc(codes[1]);
        match arm_decision(&codes, code) {
            decision @ (ArmDecision::Arm | ArmDecision::ArmStuckLow) => {
                tsadc.enable_shutdown(&chans, ShutdownMode::Cru)?;
                kprintln!("[safety] TSADC shutdown armed at {} C (code {}); CPU {:?} mC GPU {:?} mC (raw={:#x}/{:#x})",
                    SHUTDOWN_MC / 1000, code, cpu_mc, gpu_mc, codes[0], codes[1]);
                if decision == ArmDecision::ArmStuckLow { kprintln!("[safety] TSADC stuck low: {:?}", tsadc.diag()); }
            }
            ArmDecision::Refuse => kprintln!("[safety] TSADC shutdown NOT armed: implausible raw={:#x}/{:#x} diag={:?}",
                codes[0], codes[1], tsadc.diag()),
        }
        Ok(())
    })();
    if let Err(e) = thermal { kprintln!("[safety] TSADC shutdown NOT armed: {:?}", e); }

    // Factory-DTB OPP bring-up (A53 1416 MHz, A72 1800 MHz, Mali 600 MHz) before SMP bring-up.
    let opp_ok = {
        let (r, opp_err) = match bring_up_dho924s(soc_mmio(), OppTarget::DHO924S) {
            Ok(r) => (r, None),
            Err((r, e)) => (r, Some(e)),
        };
        let t = &r.telemetry;
        if opp_err.is_none() && !matches!(r.gpu_plan, GpuClockPlan::KeepBootClock { .. }) {
            kprintln!(
                "[opp] A53 {}MHz@{}mV A72 {}MHz@{}mV Mali {}MHz@{}mV (CPLL={}MHz)",
                r.cpu_l_hz / 1_000_000, r.cpu_l_uv_after / 1000,
                r.cpu_b_hz / 1_000_000, r.cpu_b_uv_after / 1000,
                r.gpu_hz / 1_000_000, r.gpu_uv_after / 1000,
                t.cpll_hz / 1_000_000,
            );
        } else {
            kprintln!(
                "[opp] st={:?} RK808={:02x}{:02x} SYR827={:02x}{:02x} SYR828={:02x}{:02x} | A53 {}->{}mV {}MHz{} | A72 {}->{}mV {}MHz{} | Mali {}->{}mV {}MHz ({:?}) | CPLL={}MHz | con3={:#x}/{:#x}/{:#x}/{:#x} npll={:#x},{:#x},{:#x} | cs0..3={:#x},{:#x},{:#x},{:#x} cs4/5/6/12/13={:#x}/{:#x}/{:#x}/{:#x}/{:#x}->{:#x} cs15..22={:#x},{:#x},{:#x},{:#x},{:#x},{:#x},{:#x},{:#x} cs47/48={:#x}/{:#x} | cg0/1/3/6/13/30={:#x}/{:#x}/{:#x}/{:#x}/{:#x}/{:#x}",
                opp_err,
                r.rk808_id.0, r.rk808_id.1,
                r.syr827_id.0, r.syr827_id.1,
                r.syr828_id.0, r.syr828_id.1,
                r.cpu_l_uv_before / 1000, r.cpu_l_uv_after / 1000, r.cpu_l_hz / 1_000_000,
                if r.cpu_l_skipped { "(skip)" } else { "" },
                r.cpu_b_uv_before / 1000, r.cpu_b_uv_after / 1000, r.cpu_b_hz / 1_000_000,
                if r.cpu_b_skipped { "(skip)" } else { "" },
                r.gpu_uv_before / 1000, r.gpu_uv_after / 1000, r.gpu_hz / 1_000_000,
                r.gpu_plan,
                t.cpll_hz / 1_000_000,
                t.aplll_con3, t.apllb_con3, t.gpll_con3, t.npll_con[3],
                t.npll_con[0], t.npll_con[1], t.npll_con[2],
                t.clksel_0_3[0], t.clksel_0_3[1], t.clksel_0_3[2], t.clksel_0_3[3],
                t.clksel_4, t.clksel_5, t.clksel_6, t.clksel_12, t.clksel_13_before, t.clksel_13_after,
                t.clksel_15_22[0], t.clksel_15_22[1], t.clksel_15_22[2], t.clksel_15_22[3],
                t.clksel_15_22[4], t.clksel_15_22[5], t.clksel_15_22[6], t.clksel_15_22[7],
                t.clksel_47, t.clksel_48,
                t.clkgate_0, t.clkgate_1, t.clkgate_3, t.clkgate_6, t.clkgate_13, t.clkgate_30,
            );
        }
        opp_err.is_none()
    };

    // A completed OPP bring-up clocked I2C0 in the PMUCRU and set its pinmux and divider. One
    // that stopped early may have left it gated, and an access would stall the bus.
    if opp_ok {
        let mut i2c = I2c::new(soc_mmio(), I2C0_BASE);
        if rk808::verify_live(&mut i2c).is_ok() {
            let secs = rk808_rtc::read_utc_secs(&mut i2c).ok();
            pal_arm64::init_rtc(i2c, secs);
        }
    } else {
        kprintln!("[rtc] skipped: the OPP bring-up stopped before I2C0 was known clocked");
    }

    // The other cores.
    let (major, minor) = psci::version();
    let mut started: [Option<BringUp>; MAX_CPUS] = [None; MAX_CPUS];
    super::sched_arm64::init_bsp();
    psci::start_secondaries(&dtb, &mut started);
    for b in started.iter().flatten() {
        let role = if psci::role(b.slot) == CoreRole::HardRt { "Hard-RT" } else { "OS/JIT" };
        match (b.result, b.online) {
            (Ok(()), true) => kprintln!("[smp] core {} (MPIDR {:#05x}) online as {}", b.slot, b.mpidr, role),
            (Ok(()), false) => kprintln!("[smp] core {} (MPIDR {:#05x}) started but never reported in", b.slot, b.mpidr),
            (Err(e), _) => kprintln!("[smp] core {} (MPIDR {:#05x}): CPU_ON failed: {:?}", b.slot, b.mpidr, e),
        }
    }
    kprintln!("[smp] PSCI {}.{}: {} core(s) online", major, minor, psci::online_count());

    let args = dtb.chosen_bootargs().unwrap_or("");
    let network = match BootNetwork::from_bootargs(args) {
        Some(network) => {
            if !args.is_empty() {
                kprintln!("[boot] bootargs: {}", redact_bootargs(args));
            }
            network
        }
        None => {
            kprintln!("[net] invalid bootargs, using default identity with OTA maintenance disabled");
            BootNetwork::DEFAULT
        }
    };
    if !args.split_ascii_whitespace().any(|w| w.starts_with("mkp_ip=")) {
        // `kexec -s` (kexec_file_load) ignores `--dtb`: the next kernel gets the old kernel's own
        // tree with its bootargs removed. `kexec -c --dtb=<tree>` hands over the given tree.
        kprintln!("[net] no mkp_ip in the device tree's bootargs (loaded by `kexec -s`, which drops --dtb?): using the default network address");
    }
    let policy = Stage2Policy::from_bootargs(args);
    let initrd = initrd.filter(|&(start, end)| initrd_holds_store(banks.as_slice(), start, end));
    watchdog.kick();
    let mounted = mount_store(&dtb, initrd, rk3399_sd::parse_fast_path_options(args));
    watchdog.kick();
    match mounted {
        Ok(what) => kprintln!("[store] {}", what),
        Err(why) => {
            // Without a carve-out the heap backs it, capped to one allocation it can make.
            let size = heap_ram_store_bytes(banks.total_bytes()) as usize;
            let kib = if cuts[10].size != 0 { cuts[10].size >> 10 } else { size as u64 >> 10 };
            match mount_fallback(cuts[10], size, epoch, kernel_pa, network.ota_key.as_ref()) {
                Ok(()) => kprintln!("[store] {}. Using a {} KiB RAM store", why, kib),
                Err(e) => kprintln!("[store] {}. Could not create RAM store: {:?}", why, e),
            }
        }
    }

    let boot_ms = timer::monotonic_ns() / 1_000_000;
    kprintln!(
        "[boot] up {} ms after entry ({} ticks, heap {} KiB, {} console bytes dropped)",
        boot_ms,
        timer::ticks(),
        mm_heap::heap_bytes() >> 10,
        uart8250::dropped()
    );
    pal_arm64::init(banks.total_bytes(), epoch);
    if policy.safe_mode { pal_arm64::or_boot_flags(BOOT_FLAG_SAFE_MODE); }
    BOOT_ALIASES_READY.store(started.iter().flatten().all(|b| b.result.is_err() || b.online), core::sync::atomic::Ordering::Release);
    let args = Box::new(OtaBoot { network, policy, epoch, slots: [cuts[7], cuts[8], cuts[9]],
        dtb: DtbMemRegion { base: dtb_pa, size: dtb_size as u64 }, watchdog, boot_ms, cpu_mc });
    let args = Box::into_raw(args).cast::<u8>();
    super::uart8250::try_drain(256);
    if super::sched_arm64::spawn_kernel_thread(serve_ota, args, Some(0)).is_none() {
        // Keep the original maintenance path alive under memory pressure.
        serve_ota(args);
    }
    super::sched_arm64::idle_loop()
}


#[derive(Clone, Copy, Debug, Default)]
pub struct Stage2Policy {
    pub strikes: u8,
    pub safe_mode: bool,
    pub chained: bool,
    pub no_app: bool,
    pub strike_test: bool,
}

impl Stage2Policy {
    fn from_bootargs(args: &str) -> Self {
        let mut policy = Self::default();
        for token in args.split_ascii_whitespace() {
            match token {
                "mkp.store_scrub=1" => store_mmap::enable_scrub(),
                "mkp_safe=1" => policy.safe_mode = true,
                "mkp_chained=1" => policy.chained = true,
                "mkp_no_app=1" => policy.no_app = true,
                "mkp_strike_test=1" => policy.strike_test = true,
                _ => if let Some(n) = token.strip_prefix("mkp_strikes=").and_then(|v| v.parse().ok()) {
                    policy.strikes = n;
                } else if let Some(kib) = token.strip_prefix("mkp.mmap_cluster_kib=").and_then(|v| v.parse().ok()) {
                    store_mmap::set_cluster_kib(kib);
                },
            }
        }
        policy.safe_mode |= policy.strikes >= 2;
        policy
    }
}

struct OtaBoot {
    policy: Stage2Policy,
    network: BootNetwork, epoch: u64, slots: [DtbMemRegion; 3], dtb: DtbMemRegion, watchdog: Watchdog<PhysMmio>, boot_ms: u64, cpu_mc: Option<i32>,
}
extern "C" fn serve_ota(arg: *mut u8) {
    let args = unsafe { Box::from_raw(arg.cast::<OtaBoot>()) };
    let OtaBoot { network, policy, epoch, slots, dtb, watchdog, boot_ms, cpu_mc } = *args;
    ota_safe::serve(network, policy, epoch, &slots, dtb, watchdog, boot_ms, cpu_mc);
}

/// `r` without `cut`: up to two pieces.
fn split_out(r: DtbMemRegion, cut: DtbMemRegion) -> [DtbMemRegion; 2] {
    let (end, cut_end) = (r.base + r.size, cut.base + cut.size);
    if cut_end <= r.base || cut.base >= end {
        return [r, DtbMemRegion::default()];
    }
    let lo = DtbMemRegion { base: r.base, size: cut.base.saturating_sub(r.base) };
    let hi = if cut_end < end { DtbMemRegion { base: cut_end, size: end - cut_end } } else { DtbMemRegion::default() };
    [lo, hi]
}

// --- the boot store -------------------------------------------------------------------------------

/// A volatile block device backed by an initrd or by the kernel's own memory.
pub struct RamDisk {
    va: u64,
    blocks: u64,
    // The fallback owns its storage. The boot memory map reserves an initrd separately.
    _backing: Option<Vec<u8>>,
}

impl BlockDevice for RamDisk {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let n = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start.checked_add(n).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        // SAFETY: inside the reserved initrd or the allocation owned by this disk.
        unsafe { core::ptr::copy_nonoverlapping((self.va + start * STORE_BLOCK_SIZE as u64) as *const u8, buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        let n = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start.checked_add(n).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        // SAFETY: as above.
        let va = self.va + start * STORE_BLOCK_SIZE as u64;
        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), va as *mut u8, buf.len()) };
        mmu::dcache_clean_range(va, buf.len());
        Ok(())
    }
    fn flush(&mut self) -> Result<(), HalError> {
        Ok(())
    }
}

pub struct RegistryUsbBlkIo(u32);

impl usb_store::UsbBlkIo for RegistryUsbBlkIo {
    fn read_blocks_4k(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        match registry::blk_read::<dwc3_usb::Arm64UsbPlatform>(self.0, block, buf) {
            0 => Ok(()), _ => Err(HalError::Io),
        }
    }

    fn write_blocks_4k(&mut self, block: u64, buf: &[u8], flush: bool) -> Result<(), HalError> {
        let flags = USB_BLK_WRITE_ALLOW | if flush { USB_BLK_WRITE_FLUSH } else { 0 };
        match registry::blk_write::<dwc3_usb::Arm64UsbPlatform>(self.0, block, buf, flags) {
            0 => Ok(()), _ => Err(HalError::Io),
        }
    }

    fn flush(&mut self) -> Result<(), HalError> {
        self.write_blocks_4k(0, &[], true)
    }
}

pub enum StoreDev {
    Ram(RamDisk),
    Sd(CachedBlockDevice<SdBlockDevice<PhysMmio>>),
    SdExt4(CachedBlockDevice<Ext4PinnedFileDevice<PhysMmio>>),
    UsbMsc(usb_store::UsbMscBlockDevice<RegistryUsbBlkIo>),
}

impl StoreDev {
    pub fn is_ota_writable(&self) -> bool {
        match self {
            Self::Ram(_) => true,
            Self::Sd(d) => d.inner().is_writable(),
            Self::SdExt4(d) => d.inner().is_writable(),
            Self::UsbMsc(d) => d.is_writable(),
        }
    }

    pub fn is_persistent(&self) -> bool { !matches!(self, Self::Ram(_)) }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Ram(_) => "RAM", Self::Sd(_) => "SD makepad",
            Self::SdExt4(_) => "SD ext4 pinned file", Self::UsbMsc(_) => "USB MSC",
        }
    }
}

impl BlockDevice for StoreDev {
    fn block_count(&self) -> u64 {
        match self {
            Self::Ram(d) => d.block_count(),
            Self::Sd(d) => d.block_count(),
            Self::SdExt4(d) => d.block_count(),
            Self::UsbMsc(d) => d.block_count(),
        }
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.read_blocks_checked(start, buf)
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        let result = match self {
            Self::Ram(d) => d.write_blocks(start, buf),
            Self::Sd(d) => d.write_blocks(start, buf),
            Self::SdExt4(d) => d.write_blocks(start, buf),
            Self::UsbMsc(d) => d.write_blocks(start, buf),
        };
        rk3399_sd::reconcile_store_demotion(self);
        result
    }
    fn flush(&mut self) -> Result<(), HalError> {
        match self {
            Self::Ram(d) => d.flush(),
            Self::Sd(d) => d.flush(),
            Self::SdExt4(d) => d.flush(),
            Self::UsbMsc(d) => d.flush(),
        }
    }
}

pub(super) struct StoreSlot {
    store: Option<Store<'static, StoreDev>>,
    pub(super) sd_boot: Option<SdBootContext>,
}

impl StoreSlot {
    /// Borrow the active device for the display worker's non-blocking generation check.
    pub(super) fn as_mut(&mut self) -> Option<&mut Store<'static, StoreDev>> {
        let store = self.store.as_mut()?;
        if rk3399_sd::take_index_invalidation() { store.forget_index(); }
        Some(store)
    }
}

pub(super) static STORE: KMutex<StoreSlot, { rank::KMUTEX_STORAGE }> = KMutex::new(StoreSlot { store: None, sd_boot: None });

pub(super) fn try_cache_stats() -> Option<CacheStats> {
    let mut slot = STORE.try_lock()?;
    match slot.store.as_mut()?.device() {
        StoreDev::Sd(d) => Some(d.stats()),
        StoreDev::SdExt4(d) => Some(d.stats()),
        _ => Some(CacheStats::default()),
    }
}

static STORE_STAGE2_SRC: AtomicU8 = AtomicU8::new(0);

// Only the OTA responder owns the watchdog. Yield between attempts so a writer can finish.
fn lock_store_kicking() -> KMutexGuard<'static, StoreSlot, { rank::KMUTEX_STORAGE }> {
    let wdt = Watchdog::new(soc_mmio());
    loop {
        if let Some(guard) = STORE.try_lock() { return guard; }
        wdt.kick();
        super::sched_arm64::yield_now();
    }
}

pub fn with_sd_boot_control_kicking<T>(flush_store: bool, f: impl FnOnce(&mut DwMmc<PhysMmio>, &ParmTable) -> SocResult<T>) -> SocResult<T> {
    sd_boot_control_locked(&mut lock_store_kicking(), flush_store, f)
}

pub fn try_with_sd_boot_control<T>(flush_store: bool, f: impl FnOnce(&mut DwMmc<PhysMmio>, &ParmTable) -> SocResult<T>) -> Option<SocResult<T>> {
    let mut slot = STORE.try_lock()?;
    Some(sd_boot_control_locked(&mut slot, flush_store, f))
}

fn sd_boot_control_locked<T>(slot: &mut StoreSlot, flush_store: bool,
    f: impl FnOnce(&mut DwMmc<PhysMmio>, &ParmTable) -> SocResult<T>) -> SocResult<T> {
    let ctx = slot.sd_boot.as_mut().ok_or(SocError::NoDevice)?;
    rk3399_sd::boot_control_with_slot(slot.store.as_mut(), ctx, flush_store, f)
}

pub fn store_is_persistent() -> bool { store_stage2_src() != 0 }

pub fn store_stage2_src() -> u8 { STORE_STAGE2_SRC.load(Ordering::Acquire) }

/// Runs `f` on the mounted store.
pub fn with_store<T>(f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
    with_store_locked(&mut STORE.lock(), f)
}

pub fn with_store_kicking<T>(f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
    with_store_locked(&mut lock_store_kicking(), f)
}

pub fn with_store_kicking_unless_faulted<T>(f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Option<Result<T, HalError>> {
    let wdt = Watchdog::new(soc_mmio());
    loop {
        if let Some(mut guard) = STORE.try_lock() {
            return Some(with_store_locked(&mut guard, f));
        }
        if super::pstore_console::faulted() { return None; }
        wdt.kick();
        super::sched_arm64::yield_now();
    }
}

fn with_store_locked<T>(slot: &mut StoreSlot, f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
    let store = slot.as_mut().ok_or(HalError::NotFound)?;
    let before = (store.superblock().generation, store.source_generation());
    let result = f(store);
    store_mmap::note_store_gen(before, (store.superblock().generation, store.source_generation()));
    if store.in_transaction() {
        store.abort();
        kprintln!("[store] transaction left open; aborted");
    }
    if rk3399_sd::take_index_invalidation() { store.forget_index(); }
    if matches!(result, Err(HalError::Corrupt)) { rk3399_sd::recover_store_corrupt(store)?; }
    result
}

fn mount_on(mut dev: StoreDev) -> Result<Store<'static, StoreDev>, HalError> {
    use makepad_os_core::store::StoreSuperblock;
    // A small raw store can reside on a much larger stick. Size the bitmap workspace
    // from the newest valid superblock, rather than from the capacity of the medium.
    let mut ws = vec![0; 2 * STORE_BLOCK_SIZE];
    dev.read_blocks(0, &mut ws)?;
    let blocks = ws.chunks_exact(STORE_BLOCK_SIZE).enumerate()
        .filter_map(|(slot, block)| StoreSuperblock::decode(block, slot as u64, dev.block_count()))
        .max_by_key(|sb| sb.generation).ok_or(HalError::NotFound)?.total_blocks;
    let size = workspace_len(blocks);
    ws.try_reserve_exact(size - ws.len()).map_err(|_| HalError::OutOfMemory)?;
    ws.resize(size, 0);
    let workspace = Box::into_raw(ws.into_boxed_slice());
    // SAFETY: this box has no other owner. A successful mount borrows it for the boot's
    // lifetime. On error no borrow survives and the next candidate needs its memory back.
    match Store::mount(dev, unsafe { &mut *workspace }) {
        Ok(mut store) => {
            store.enable_index();
            Ok(store)
        }
        Err(e) => {
            unsafe { drop(Box::from_raw(workspace)); }
            Err(e)
        }
    }
}

fn install_store(slot: &mut StoreSlot, mut store: Store<'static, StoreDev>) {
    store_mmap::note_store_mounted();
    store.set_block_pins(Some(store_mmap::pin_oracle));
    slot.store = Some(store);
    boot_prof::mark("store_mounted");
}

fn mount_fallback(reserved: DtbMemRegion, size: usize, epoch: u64, kernel_pa: u64, key: Option<&[u8; 32]>) -> Result<(), HalError> {
    let (va, blocks, backing) = if reserved.size != 0 {
        (mmu::phys_to_virt(reserved.base), reserved.size / STORE_BLOCK_SIZE as u64, None)
    } else {
        let mut backing = Vec::new();
        backing.try_reserve_exact(size).map_err(|_| HalError::OutOfMemory)?;
        backing.resize(size, 0u8);
        (backing.as_mut_ptr() as u64, (size / STORE_BLOCK_SIZE) as u64, Some(backing))
    };
    let dev = StoreDev::Ram(RamDisk { va, blocks, _backing: backing });
    let ws = Box::leak(vec![0; workspace_len(blocks)].into_boxed_slice());
    if let Some(key) = key.filter(|_| reserved.size != 0) {
        let probe = StoreDev::Ram(RamDisk { va, blocks, _backing: None });
        let mut scratch = vec![0; workspace_len(blocks)];
        if Store::mount(probe, &mut scratch).ok().is_some_and(|mut s| {
            (KEXEC_SLOTS.contains(&kernel_pa) && ota_safe::boot_ticket(&mut s, epoch, kernel_pa, Some(key)).is_some())
                || makepad_os_core::self_update::SelfUpdateRecord::read_authenticated(&mut s, key).is_ok()
        }) {
            let mut store = Store::mount(dev, ws)?;
            store.enable_index();
            install_store(&mut STORE.lock(), store);
            return Ok(());
        }
    }
    let mut store = Store::format(dev, ws)?;
    store.enable_index();
    install_store(&mut STORE.lock(), store);
    Ok(())
}

fn mount_boot_device(dev: StoreDev) -> Result<alloc::string::String, HalError> {
    let kind = dev.kind_name();
    let mut store = mount_on(dev)?;
    let writable = store.device().is_ota_writable();
    let msg = alloc::format!("{}: generation {}, {} keys, writable={}", kind, store.superblock().generation, store.kv_count(), writable);
    let src = match store.device() {
        StoreDev::Ram(_) => 0, StoreDev::UsbMsc(_) => 1, StoreDev::Sd(_) | StoreDev::SdExt4(_) => 2,
    };
    let mut slot = STORE.lock();
    install_store(&mut slot, store);
    STORE_STAGE2_SRC.store(src, Ordering::Release);
    Ok(msg)
}

fn mount_store(dtb: &DtbView, initrd: Option<(u64, u64)>, sd_opts: FastPathOptions) -> Result<alloc::string::String, &'static str> {
    let usb_launched = initrd.is_none() && dwc3_usb::launch_front_host(dtb);
    let sd = rk3399_sd::probe_if_enabled(dtb, sd_opts);
    boot_prof::mark(boot_prof::Mark::SdProbeDone);
    if let Some((s, e)) = initrd {
        let blocks = (e - s) / STORE_BLOCK_SIZE as u64;
        if blocks >= STORE_MIN_BLOCKS && s % STORE_BLOCK_SIZE as u64 == 0 {
            let disk = RamDisk { va: mmu::phys_to_virt(s), blocks, _backing: None };
            match mount_boot_device(StoreDev::Ram(disk)) {
                Ok(msg) => {
                    if dtb.chosen_bootargs().is_some_and(|args| args.split_ascii_whitespace().any(|a| a == "mkp_usb_diag=1")) {
                        dwc3_usb::log_usb_diag(dtb);
                    }
                    return Ok(msg);
                }
                Err(e) => kprintln!("[store] initrd: {:?}", e),
            }
        }
    }
    let usb = if usb_launched { dwc3_usb::wait_front_msc(usb_store::USB_MOUNT_BUDGET_MS) }
        else if initrd.is_some() { dwc3_usb::start_front_host_and_wait_msc(dtb, usb_store::USB_MOUNT_BUDGET_MS) }
        else { Vec::new() };
    for info in usb {
        let device = usb_store::UsbMscBlockDevice::open_partition(RegistryUsbBlkIo(info.dev_id), info.blocks,
            boot_control::DHO900_USB_STORE_TYPE_GUID, info.flags & USB_BLK_WRITE_PROTECTED == 0);
        match device.and_then(|dev| mount_boot_device(StoreDev::UsbMsc(dev))) {
            Ok(msg) => return Ok(msg),
            Err(e) => kprintln!("[store] USB device {}: {:?}", info.dev_id, e),
        }
    }
    if let Some((host, card, table)) = sd {
        if let Some(msg) = rk3399_sd::mount_sd_store(host, card, table, mount_boot_device) {
            return Ok(msg);
        }
    }
    Err("no boot store mounted")
}

// The early RX identity alias of a RAM-loaded kernel commonly sits inside the
// 1..2 GiB JIT host window. Keep its original descriptors for the MMU-off
// handoff (including the low DTB alias). Only the BSP edits these descriptors,
// once before admitting JIT work, then after every secondary is offline.
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
static BOOT_ALIASES_READY: AtomicBool = AtomicBool::new(false);
static SAVED_BLOCKS: super::RacyCell<[u64; 512]> = super::RacyCell::new([0; 512]);

fn invalidate_early_aliases() {
    unsafe { asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack)) };
}

pub fn release_boot_aliases() {
    if !BOOT_ALIASES_READY.load(Ordering::Acquire) { return; }
    unsafe {
        // l2_lo[1] covers exactly VA_JIT_HOST_BASE..VA_JIT_HOST_END.
        for (i, saved) in (*SAVED_BLOCKS.get()).iter_mut().enumerate() {
            let p = core::ptr::addr_of_mut!((*mmu::BOOT_TABLES.get()).l2_lo[1][i]);
            let entry = p.read_volatile();
            if entry & 3 == 1 { *saved = entry; p.write_volatile(0); }
        }
        invalidate_early_aliases();
    }
}

pub fn restore_boot_aliases() {
    unsafe {
        for (i, &saved) in (*SAVED_BLOCKS.get()).iter().enumerate() {
            if saved != 0 { core::ptr::addr_of_mut!((*mmu::BOOT_TABLES.get()).l2_lo[1][i]).write_volatile(0); }
        }
        invalidate_early_aliases();
        for (i, &saved) in (*SAVED_BLOCKS.get()).iter().enumerate() {
            if saved != 0 { core::ptr::addr_of_mut!((*mmu::BOOT_TABLES.get()).l2_lo[1][i]).write_volatile(saved); }
        }
        invalidate_early_aliases();
    }
}
