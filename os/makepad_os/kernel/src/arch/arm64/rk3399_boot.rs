//! Bring-up of the Rockchip RK3399 (Rigol DHO900) after the MMU is on: device tree checks,
//! the device window, the fan, the console, the memory map (TrustZone and `ramoops` carved
//! out), the direct map, frames and heap, the GIC and the tick, the TSADC's hardware thermal
//! shutdown, the other five cores, the boot store, and the `KernelPalTable`.

use super::irq::{self, PlatformIrq};
use super::psci::{self, BringUp};
use super::{mm_heap, mmu, ota_safe, pal_arm64, timer, uart8250, MAX_CPUS};
use alloc::boxed::Box;
use alloc::vec;
use core::arch::asm;
use makepad_os_core::abi::{VA_HHDM_BASE, VA_MMIO_BASE};
use makepad_os_core::arm64::{redact_bootargs, BootNetwork, KEXEC_MAX_BYTES, KEXEC_SLOTS, PteFlags, TIMER_PPI_INTID};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};
use makepad_os_core::hal::{CoreRole, HalError, IrqController};
use makepad_os_core::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE, STORE_MIN_BLOCKS};
use makepad_os_core::sync::TicketSpinLock;
use makepad_os_rk3399_soc::dwmmc::{dho900_card, DwMmc, ParmTable, SdBlockDevice, SDMMC_BASE, SECTOR};
use makepad_os_rk3399_soc::mmio::PhysMmio;
use makepad_os_rk3399_soc::tsadc_pwm_wdt::{ShutdownMode, Tsadc, Watchdog, CHAN_CPU, CHAN_GPU, SHUTDOWN_MC};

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
const TICK_MS: u64 = 10;
/// An upper bound of the SD controller's input clock: the card clock is never faster than
/// asked (a slower real clock only slows transfers).
const SDMMC_CIU_HZ_BOUND: u64 = 200_000_000;
const SD_TRANSFER_HZ: u64 = 25_000_000;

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

pub fn soc_mmio() -> PhysMmio {
    // SAFETY: the whole device window is mapped at `VA_MMIO_BASE + pa` before any driver runs.
    unsafe { PhysMmio::new(VA_MMIO_BASE, timer::freq_hz()) }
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
    use makepad_os_rk3399_soc::mmio::MmioSpace;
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
    timer::init();
    let Some(dtb_size) = dtb_len(dtb_pa) else { halt() };
    // SAFETY: identity-mapped read-only by the entry code, checked above.
    let blob: &'static [u8] = unsafe { core::slice::from_raw_parts(dtb_pa as *const u8, dtb_size) };
    let Ok(dtb) = DtbView::parse(blob) else { halt() };
    if !dtb.machine_is(RK3399_COMPATIBLE) {
        // No known device window: nothing here can even print.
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
    let usable = dtb.usable_memory(&cuts);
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
    let tsadc = Tsadc::new(soc_mmio());
    let mut cpu_mc = None;
    match tsadc.arm_shutdown(&[CHAN_CPU, CHAN_GPU], SHUTDOWN_MC, ShutdownMode::Cru) {
        Ok(code) => {
            timer::delay_us(1_000);
            cpu_mc = tsadc.read_mc(CHAN_CPU).ok();
            kprintln!("[safety] TSADC shutdown armed at {} C (code {}); CPU {:?} mC", SHUTDOWN_MC / 1000, code, cpu_mc);
        }
        Err(e) => kprintln!("[safety] TSADC shutdown NOT armed: {:?}", e),
    }

    // The other cores.
    let (major, minor) = psci::version();
    let mut started: [Option<BringUp>; MAX_CPUS] = [None; MAX_CPUS];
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

    // The boot store.
    match mount_store(&dtb, initrd) {
        Ok(what) => kprintln!("[store] {}", what),
        Err(why) => kprintln!("[store] none: {}", why),
    }

    let boot_ms = timer::monotonic_ns() / 1_000_000;
    kprintln!(
        "[boot] up {} ms after entry ({} ticks, heap {} KiB, {} console bytes dropped)",
        boot_ms,
        timer::ticks(),
        mm_heap::heap_bytes() >> 10,
        uart8250::dropped()
    );
    super::dho900_display::init(epoch, boot_ms, cpu_mc);
    super::dho900_hw::init();
    super::dho900_display::refresh_chrome();
    let pal = pal_arm64::build(banks.total_bytes());
    kprintln!(
        "[pal] KernelPalTable v{} at {:#x}: {} cores, {} MiB RAM, fb={}x{}@{:#x}, pci={} dev(s), {} frames free",
        pal.version, pal as *const _ as u64, pal.cpu_count, pal.total_ram_bytes >> 20,
        pal.fb.width, pal.fb.height, pal.fb_va, (pal.pci_device_count)(), mm_heap::free_frame_count()
    );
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
    ota_safe::serve(network, epoch, &cuts[7..], DtbMemRegion { base: dtb_pa, size: dtb_size as u64 }, watchdog)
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

/// The initrd as a block device (volatile: lost at reset).
pub struct RamDisk {
    va: u64,
    blocks: u64,
}

impl BlockDevice for RamDisk {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let n = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start + n > self.blocks {
            return Err(HalError::InvalidArg);
        }
        // SAFETY: inside the initrd, mapped by the direct map and kept out of the allocator.
        unsafe { core::ptr::copy_nonoverlapping((self.va + start * STORE_BLOCK_SIZE as u64) as *const u8, buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        let n = (buf.len() / STORE_BLOCK_SIZE) as u64;
        if buf.len() % STORE_BLOCK_SIZE != 0 || start + n > self.blocks {
            return Err(HalError::InvalidArg);
        }
        // SAFETY: as above.
        unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), (self.va + start * STORE_BLOCK_SIZE as u64) as *mut u8, buf.len()) };
        Ok(())
    }
    fn flush(&mut self) -> Result<(), HalError> {
        Ok(())
    }
}

pub enum StoreDev {
    Ram(RamDisk),
    Sd(SdBlockDevice<PhysMmio>),
}

impl BlockDevice for StoreDev {
    fn block_count(&self) -> u64 {
        match self {
            Self::Ram(d) => d.block_count(),
            Self::Sd(d) => d.block_count(),
        }
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
        match self {
            Self::Ram(d) => d.read_blocks(start, buf),
            Self::Sd(d) => d.read_blocks(start, buf),
        }
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
        match self {
            Self::Ram(d) => d.write_blocks(start, buf),
            Self::Sd(d) => d.write_blocks(start, buf),
        }
    }
    fn flush(&mut self) -> Result<(), HalError> {
        match self {
            Self::Ram(d) => d.flush(),
            Self::Sd(d) => d.flush(),
        }
    }
}

pub static STORE: TicketSpinLock<Option<Store<'static, StoreDev>>> = TicketSpinLock::new(None);

/// Runs `f` on the mounted store.
pub fn with_store<T>(f: impl FnOnce(&mut Store<'static, StoreDev>) -> Result<T, HalError>) -> Result<T, HalError> {
    let mut guard = STORE.lock();
    let store = guard.as_mut().ok_or(HalError::NotFound)?;
    f(store)
}

fn mount_on(dev: StoreDev) -> Result<Store<'static, StoreDev>, HalError> {
    let ws: &'static mut [u8] = Box::leak(vec![0u8; workspace_len(dev.block_count())].into_boxed_slice());
    Store::mount(dev, ws)
}

/// A store in the initrd first (a `makepad-store` image the loader put in RAM), else the SD
/// card's `makepad` partition. The card is only read here: its stock partitions are checked
/// against the DHO900 layout and are never writable.
fn mount_store(dtb: &DtbView, initrd: Option<(u64, u64)>) -> Result<alloc::string::String, &'static str> {
    use alloc::format;
    if let Some((s, e)) = initrd {
        let blocks = (e - s) / STORE_BLOCK_SIZE as u64;
        if blocks >= STORE_MIN_BLOCKS && s % STORE_BLOCK_SIZE as u64 == 0 {
            match mount_on(StoreDev::Ram(RamDisk { va: mmu::phys_to_virt(s), blocks })) {
                Ok(store) => {
                    let msg = format!("RAM disk at {:#x}: generation {}, {} keys, {} extents", s, store.superblock().generation, store.kv_count(), store.extent_count());
                    *STORE.lock() = Some(store);
                    return Ok(msg);
                }
                Err(HalError::NotFound) => {}
                Err(_) => return Err("the initrd store is damaged"),
            }
        }
    }
    let sd_enabled = dtb.find_node(|n| n.unit_addr == "fe320000" && n.is_compatible("rockchip,rk3399-dw-mshc")).is_some_and(|n| n.is_enabled());
    if !sd_enabled {
        return Err("no initrd store and the SD controller is disabled");
    }
    let mut host = DwMmc::new(soc_mmio(), SDMMC_BASE, SDMMC_CIU_HZ_BOUND);
    let card = host.init_card(SD_TRANSFER_HZ).map_err(|_| "the SD card did not come up")?;
    let mut parm = vec![0u8; SECTOR];
    host.read_sectors(dho900_card::PARM_LBA, &mut parm).map_err(|_| "cannot read the PARM block")?;
    let table = ParmTable::parse(&parm, dho900_card::PARM_LBA).map_err(|_| "no PARM partition table")?;
    table.verify_dho900().map_err(|_| "the card is not the stock DHO900 layout: left alone")?;
    if table.find(dho900_card::MAKEPAD_PARTITION).is_none() {
        return Err("the card has no `makepad` partition (stock layout verified; nothing written)");
    }
    let dev = SdBlockDevice::open(host, &table, dho900_card::MAKEPAD_PARTITION, true).map_err(|_| "the makepad partition is out of range")?;
    let store = mount_on(StoreDev::Sd(dev)).map_err(|_| "the makepad partition holds no store")?;
    let msg = format!("SD card ({} MiB): makepad partition, generation {}, {} keys", card.sectors >> 11, store.superblock().generation, store.kv_count());
    *STORE.lock() = Some(store);
    Ok(msg)
}
