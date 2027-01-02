//! RK3399 boot-card clock selection, fast-path qualification, store diagnostics and the polled
//! crash slot writer.

use super::{mm_heap, rk3399_boot::{soc_mmio, PhysMmio}, boot_store::{StoreDev, STORE}, sd_idmac_mem};
use super::dho900_hw::{self, DeviceLine};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_rk3399_soc::dwmmc::{
    BMOD, BMOD_DE, BYTCNT, CMD, CMD_DATA_EXPECTED, CMD_START, CMD_UPDATE_CLOCK_ONLY, CTRL, CTRL_INT_ENABLE, IDINTEN,
    IDSTS, IDSTS_CES, IDSTS_FBE, INTMASK, INT_CMD_DONE, INT_DATA_ERRORS, INT_DTO, INT_HLE, INT_RE, INT_RTO, INT_RXDR,
    INT_TXDR, RINTSTS,
};
use makepad_os_core::drv::{irq::Progress, resources::Generation};
use makepad_os_core::sync::IrqSpinLock;
use makepad_os_core::{block_cache::CachedBlockDevice, crash_slot::CRASH_EXTENT_BLOCKS, dtb::DtbView, hal::HalError,
    store::{BlockDevice, ExtentEntry, Store, STORE_BLOCK_SIZE}};
use makepad_os_rk3399_soc::{
    boot_control, SocError, SocResult, mmio::MmioSpace,
    cru_grf::{sdmmc_clock_from_gpll, sdmmc_clock_xin24m, Cru, PllId, SdmmcClock, CRU_BASE, CRU_SDMMC_CON0,
        CRU_SDMMC_CON1, SDMMC_SCLK_HS_TARGET_HZ, SDMMC_SCLK_TARGET_HZ},
    dwmmc::{dho900_card, qualify_fast_paths, CardInfo, DwMmc, FastPathOptions, ParmTable, SdBlockDevice, Verdict, SDMMC_BASE, SD_DS_HZ, SECTOR},
    ext4_pinned::Ext4PinnedFileDevice,
};

static SDMMC_CIU_HZ: AtomicU64 = AtomicU64::new(12_000_000);
const STORE_CACHE_MAX_BYTES: usize = 64 << 20;

pub(super) struct SdBootContext {
    pub(super) table: ParmTable,
    pub(super) host: DwMmc<PhysMmio>,
}

pub(super) fn parse_fast_path_options(bootargs: &str) -> FastPathOptions {
    FastPathOptions::from_bootargs(bootargs)
}

pub(super) fn sd_host() -> DwMmc<PhysMmio> {
    DwMmc::new(soc_mmio(), SDMMC_BASE, SDMMC_CIU_HZ.load(Ordering::Acquire))
}

pub(super) fn probe_if_enabled(dtb: &DtbView, opts: FastPathOptions) -> Option<(DwMmc<PhysMmio>, CardInfo, ParmTable)> {
    // The first driver to run with the device tree at hand, before any thread can sleep.
    dho900_hw::name_device_lines(dtb);
    let node = dtb.find_node(|n| n.unit_addr == "fe320000" && n.is_compatible("rockchip,rk3399-dw-mshc"))?;
    if !node.is_enabled() { return None; }
    match probe_sd(opts) {
        Ok(sd) => Some(sd),
        Err(e) => { kprintln!("[sd] boot control unavailable: {:?}", e); None }
    }
}

/// The baseline clock rungs, best first: GPLL divided down, then the 24 MHz crystal.
fn baseline_ladder(gpll_hz: u64) -> [Option<SdmmcClock>; 2] {
    [sdmmc_clock_from_gpll(gpll_hz, SDMMC_SCLK_TARGET_HZ), Some(sdmmc_clock_xin24m())]
}

/// A host fed by clock rung `clk` with the default phases, ready for `init_card`.
fn host_at(cru: &Cru<&PhysMmio>, clk: SdmmcClock) -> SocResult<DwMmc<PhysMmio>> {
    // Best-effort clock gate before switching CRU rungs; `init_card` resets the controller right after.
    if let Err(e) = sd_host().disable_clock() {
        kprintln!("[sd] clock gate before reinit failed: {:?}", e);
    }
    cru.set_sdmmc_clock(clk)?;
    cru.set_sdmmc_default_phases();
    SDMMC_CIU_HZ.store(clk.ciu_hz, Ordering::Release);
    Ok(sd_host())
}

fn probe_sd(opts: FastPathOptions) -> SocResult<(DwMmc<PhysMmio>, CardInfo, ParmTable)> {
    let io = soc_mmio();
    let cru = Cru::new(&io);
    let gpll = cru.pll_status(PllId::Gpll);
    kprintln!("[sd] initial con16={:#x} con0={:#x} con1={:#x} gpll={} Hz", cru.clksel(16)?,
        io.read32(CRU_BASE + CRU_SDMMC_CON0), io.read32(CRU_BASE + CRU_SDMMC_CON1), gpll.hz);
    let mut last = SocError::NoDevice;
    for clk in baseline_ladder(gpll.hz).into_iter().flatten() {
        let mut host = host_at(&cru, clk)?;
        let attempt = (|| {
            let card = host.init_card(SD_DS_HZ)?;
            let table = host.read_parm_table()?;
            table.verify_dho900()?;
            boot_control::verify_dho900_for_boot_control(&table)?;
            Ok((card, table))
        })();
        match attempt {
            Ok((mut card, mut table)) => {
                if clk.mux == 1 {
                    if opts.allow_dma { sd_idmac_mem::init(); }
                    let hs = sdmmc_clock_from_gpll(gpll.hz, SDMMC_SCLK_HS_TARGET_HZ);
                    match qualify_fast_paths(&mut host, &cru, clk, hs, sd_idmac_mem::lease_for_selftest(), opts) {
                        Ok((r, refreshed_table)) => {
                            SDMMC_CIU_HZ.store(r.ciu_hz, Ordering::Release);
                            if r.dma == Verdict::Ok && host.dma_attached() { sd_idmac_mem::mark_qualified(); }
                            kprintln!("[sd] fast paths: dma={:?} hs={:?} card={} kHz ciu={} kHz reinit={} ri_missing={} golden_crc={:08x}",
                                r.dma, r.hs, r.card_hz / 1000, r.ciu_hz / 1000, r.reinit, host.stats().ri_missing, r.golden_crc);
                            card = host.card.ok_or(SocError::NoDevice)?;
                            if let Some(refreshed) = refreshed_table { table = refreshed; }
                        }
                        Err(e) => {
                            kprintln!("[sd] fast path qualification failed: {:?} diag={:?}", e, host.last_error);
                            last = e;
                            continue;
                        }
                    }
                }
                kprintln!("[sd] card {} kHz (sclk={} kHz con16={:#x} con0={:#x} con1={:#x})", host.card_hz() / 1000,
                    host.ciu_hz() * 2 / 1000, cru.clksel(16)?, io.read32(CRU_BASE + CRU_SDMMC_CON0), io.read32(CRU_BASE + CRU_SDMMC_CON1));
                kprintln!("[sd] PARM verified ({} MiB)", card.sectors >> 11);
                let mut boot_host = sd_host();
                boot_host.card = Some(card);
                STORE.lock().sd_boot = Some(SdBootContext { table: table.clone(), host: boot_host });
                return Ok((host, card, table));
            }
            Err(e) => {
                kprintln!("[sd] clock rung {} kHz failed: {:?} diag={:?}", clk.ciu_hz / 1000, e, host.last_error);
                last = e;
            }
        }
    }
    Err(last)
}

fn store_cache_budget() -> usize {
    use makepad_os_core::block_cache::CACHE_SLAB_BYTES;
    let usable = mm_heap::total_frame_count() as usize * mm_heap::PAGE;
    (usable / 8).min(STORE_CACHE_MAX_BYTES) / CACHE_SLAB_BYTES * CACHE_SLAB_BYTES
}

pub(super) fn cached_sd<D: BlockDevice>(dev: D) -> CachedBlockDevice<D> {
    SEEN_DEMOTIONS.store(0, Ordering::Relaxed);
    let cache = CachedBlockDevice::new(dev, store_cache_budget(), false)
        .with_insert_max_bytes(32 << 10);
    kprintln!("[store] block cache {} MiB, caching transfers up to 32 KiB", cache.capacity_bytes() >> 20);
    cache
}

// The cache sees the transition inside block I/O. Its owning Store can drop the index
// once the outer operation gives back its mutable borrow, before releasing STORE.
static SEEN_DEMOTIONS: AtomicU64 = AtomicU64::new(0);
static INDEX_NEEDS_FORGET: AtomicBool = AtomicBool::new(false);

// One serialized controller. Observe CMD17/18 below the block cache: a cache hit
// issues no command and a fragmented or retried store request can issue several.
struct ReadCommand {
    next_bytes: usize,
    current: Option<(usize, u64)>,
    end_ns: Option<u64>,
}

static PROBE_ACTIVE: AtomicBool = AtomicBool::new(false);
static COMMAND: IrqSpinLock<ReadCommand, super::Arm64> =
    IrqSpinLock::new(ReadCommand { next_bytes: 0, current: None, end_ns: None });

impl ReadCommand {
    fn take(&mut self) -> Option<(usize, u64)> {
        let (bytes, start) = self.current.take()?;
        let end = self.end_ns.take().unwrap_or_else(super::timer::monotonic_ns);
        Some((bytes, end.saturating_sub(start)))
    }
}

// --- the controller's interrupt -------------------------------------------------------------------
//
// `rk3399_soc::dwmmc` polls the raw interrupt status, with the controller's own interrupt output
// off. The two hooks below sit under every register access it makes: its writes tell what it is
// about to wait for, and a look at the status with none of that there sleeps until there is. The
// driver's sequence, timeouts and recovery stay as they are. What takes less time than a sleep
// is still polled.

/// SPI 65 (INTID 97), level high: the interrupt of `mmc@fe320000` in the board's device tree.
pub(super) static LINE: DeviceLine = DeviceLine::new("sdmmc", "fe320000", 65, sd_irq);

/// Nothing outstanding.
const QUIET: u8 = 0;
/// A command waits for its response.
const RESPONSE: u8 = 1;
/// The engine moves the data.
const DMA_DATA: u8 = 2;
/// The driver moves the data, a FIFO's worth at a time.
const PIO_DATA: u8 = 3;
// Written by the holder of the controller only.
static PHASE: AtomicU8 = AtomicU8::new(QUIET);
/// When the phase began, or the driver last moved data.
static PHASE_NS: AtomicU64 = AtomicU64::new(0);
static HAS_DATA: AtomicBool = AtomicBool::new(false);
static BY_DMA: AtomicBool = AtomicBool::new(false);
/// The driver sees a stalled transfer after 1 s without progress; it gets to look this often.
const LOOK_NS: u64 = 10_000_000;
/// A response and half a FIFO take less than this, and a sleep costs about as much.
const POLL_NS: u64 = 50_000;
/// Bus fault, card error summary, and the abnormal summary that lets them through.
const IDMAC_ERRORS: u32 = IDSTS_FBE | IDSTS_CES | 1 << 9;

/// The IDMAC owns the data buffer from here on.
pub(super) fn dma_begins() { BY_DMA.store(true, Ordering::Relaxed); }

/// The status bits that end the wait of `phase`.
const fn events_of(phase: u8) -> u32 {
    match phase {
        RESPONSE => INT_CMD_DONE | INT_RTO | INT_RE | INT_HLE,
        PIO_DATA => INT_RXDR | INT_TXDR | INT_DTO | INT_DATA_ERRORS,
        _ => INT_DTO | INT_DATA_ERRORS,
    }
}

#[cfg_attr(relax, makepad::irq_context)]
fn sd_irq(_: Generation) -> Progress {
    let io = soc_mmio();
    // The status bits are the driver's to clear, so the line goes low by its masks.
    io.write32(SDMMC_BASE + INTMASK, 0);
    io.write32(SDMMC_BASE + IDINTEN, 0);
    let raised = io.read32(SDMMC_BASE + INTMASK) == 0 && has_status(&io, events_of(PHASE.load(Ordering::Relaxed)));
    LINE.fire();
    if raised { Progress::Useful(1) } else { Progress::Empty }
}

fn has_status(io: &PhysMmio, events: u32) -> bool {
    // SAFETY: the mapped status registers. Read past `PhysMmio`, whose hook this runs in.
    let r = |reg: u64| unsafe { ((SDMMC_BASE + reg + io.va_offset) as *const u32).read_volatile() };
    r(RINTSTS) & events != 0 || r(IDSTS) & (IDSTS_FBE | IDSTS_CES) != 0
}

/// Before the driver reads the interrupt status: sleeps until it shows what the driver waits for.
#[inline]
pub(super) fn await_sd_status(addr: u64) {
    if addr == SDMMC_BASE + RINTSTS && PHASE.load(Ordering::Relaxed) != QUIET { sleep_until_status(); }
}

#[cold]
fn sleep_until_status() {
    // The crash slot writer takes no lock and never sleeps.
    if CRASH_SD_OWNER.load(Ordering::Relaxed) != NO_CORE { return; }
    let io = soc_mmio();
    let phase = PHASE.load(Ordering::Relaxed);
    let events = events_of(phase);
    if has_status(&io, events) { return; }
    if phase != DMA_DATA && super::timer::monotonic_ns().saturating_sub(PHASE_NS.load(Ordering::Relaxed)) < POLL_NS { return; }
    if !LINE.can_park() { return; }
    let ctrl = io.read32(SDMMC_BASE + CTRL);
    let idinten = io.read32(SDMMC_BASE + IDINTEN);
    LINE.park(LOOK_NS, || {
        io.write32(SDMMC_BASE + INTMASK, events);
        io.write32(SDMMC_BASE + IDINTEN, if BY_DMA.load(Ordering::Relaxed) { IDMAC_ERRORS } else { 0 });
        io.write32(SDMMC_BASE + CTRL, ctrl | CTRL_INT_ENABLE);
        // SAFETY: a barrier; the read-back completes the writes at the controller.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) };
        io.read32(SDMMC_BASE + CTRL);
    }, || has_status(&io, events));
    // As the driver left them for a polled wait.
    io.write32(SDMMC_BASE + INTMASK, 0);
    io.write32(SDMMC_BASE + IDINTEN, idinten);
    io.write32(SDMMC_BASE + CTRL, ctrl);
}

/// What the driver waits for after writing `value` to `reg`, if that changes it.
fn next_phase(phase: u8, reg: u64, value: u32) -> Option<u8> {
    match (reg, phase) {
        (CMD, _) if value & CMD_START != 0 => {
            HAS_DATA.store(value & CMD_DATA_EXPECTED != 0, Ordering::Relaxed);
            Some(if value & CMD_UPDATE_CLOCK_ONLY != 0 { QUIET } else { RESPONSE })
        }
        (RINTSTS, RESPONSE) => Some(match (value == INT_CMD_DONE && HAS_DATA.load(Ordering::Relaxed), BY_DMA.load(Ordering::Relaxed)) {
            (false, _) => QUIET,
            (true, true) => DMA_DATA,
            (true, false) => PIO_DATA,
        }),
        (RINTSTS, PIO_DATA) => Some(if value & INT_DTO != 0 { QUIET } else { PIO_DATA }),
        // The driver stops, aborts or resets the engine.
        (BMOD, _) if value & BMOD_DE == 0 => {
            BY_DMA.store(false, Ordering::Relaxed);
            Some(QUIET)
        }
        _ => None,
    }
}

#[inline]
pub(super) fn observe_sd_write(addr: u64, value: u32) {
    let reg = addr.wrapping_sub(SDMMC_BASE);
    if matches!(reg, CMD | RINTSTS | BMOD) {
        if let Some(phase) = next_phase(PHASE.load(Ordering::Relaxed), reg, value) {
            PHASE_NS.store(super::timer::monotonic_ns(), Ordering::Relaxed);
            PHASE.store(phase, Ordering::Relaxed);
        }
    }
    if !matches!(reg, BYTCNT | CMD | RINTSTS) || !PROBE_ACTIVE.load(Ordering::Relaxed) { return; }
    // The crash slot writer takes no lock.
    if CRASH_SD_OWNER.load(Ordering::Relaxed) != NO_CORE { return; }
    if reg == RINTSTS && value & (INT_DTO | INT_DATA_ERRORS) == 0 { return; }
    let mut cmd = COMMAND.lock();
    match reg {
        BYTCNT => cmd.next_bytes = value as usize,
        CMD => {
            if let Some((bytes, ns)) = cmd.take() { super::boot_prof::record_sd_read(bytes, ns); }
            if matches!(value & 0x3f, 17 | 18) {
                cmd.current = Some((cmd.next_bytes, super::timer::monotonic_ns()));
            }
        }
        _ if cmd.current.is_some() && cmd.end_ns.is_none() => cmd.end_ns = Some(super::timer::monotonic_ns()),
        _ => {}
    }
}

impl StoreDev {
    pub(super) fn read_blocks_checked(&mut self, start: u64, buf: &mut [u8]) -> Result<(), makepad_os_core::hal::HalError> {
        let profile = matches!(self, Self::Sd(_) | Self::SdExt4(_)) && super::boot_prof::collecting();
        if profile { PROBE_ACTIVE.store(true, Ordering::Relaxed); }
        let mut result = match self {
            Self::Ram(d) => d.read_blocks(start, buf),
            #[cfg(feature = "board-virt")]
            Self::VirtioImage(d) => d.read_blocks(start, buf),
            Self::Sd(d) => d.read_blocks(start, buf),
            Self::SdExt4(d) => d.read_blocks(start, buf),
            Self::UsbMsc(d) => d.read_blocks(start, buf),
                };
        // At most two transitions exist (HS demotion, then DMA retirement). Loop so bytes
        // copied from cache before either transition are re-read from the cleared cache.
        while reconcile_store_demotion(self) && result.is_ok() {
            result = match self {
                Self::Sd(d) => d.read_blocks(start, buf),
                Self::SdExt4(d) => d.read_blocks(start, buf),
                _ => break,
            };
        }
        if profile {
            PROBE_ACTIVE.store(false, Ordering::Relaxed);
            if let Some((bytes, ns)) = COMMAND.lock().take() { super::boot_prof::record_sd_read(bytes, ns); }
        }
        result
    }

    pub(super) fn invalidate_cache(&mut self) {
        match self {
            Self::Sd(d) => d.invalidate_all(),
            Self::SdExt4(d) => d.invalidate_all(),
            _ => {}
        }
    }

    pub(super) fn recover_sd_corrupt(&mut self) -> Result<bool, HalError> {
        // reconfigure_inner also drops the cache when the host is already at baseline.
        let result = match self {
            Self::Sd(d) => d.reconfigure_inner(|sd| sd.host.demote_to_baseline()),
            Self::SdExt4(d) => d.reconfigure_inner(|ext| ext.host_mut().demote_to_baseline()),
            _ => return Ok(false),
        };
        SEEN_DEMOTIONS.store(note_store_faults(self), Ordering::Relaxed);
        result?;
        Ok(true)
    }
}

pub(super) fn recover_store_corrupt(store: &mut Store<'_, StoreDev>) -> Result<bool, HalError> {
    let result = store.device().recover_sd_corrupt();
    // A failed clock change also invalidates the SD cache. Retire its index before returning the I/O error.
    if !matches!(result, Ok(false)) { store.forget_index(); }
    result
}

fn note_store_faults(dev: &StoreDev) -> u64 {
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    let host = match dev {
        StoreDev::Sd(d) => &d.inner().host,
        StoreDev::SdExt4(d) => d.inner().host(),
        _ => return 0,
    };
    let stats = host.stats();
    if stats.faults > LOGGED.load(Ordering::Relaxed) {
        LOGGED.store(stats.faults, Ordering::Relaxed);
        note_ephemeral_faults(host);
    }
    u64::from(stats.hs_demoted) + u64::from(stats.dma_retired)
}

pub(super) fn reconcile_store_demotion(dev: &mut StoreDev) -> bool {
    let count = note_store_faults(dev);
    if count <= SEEN_DEMOTIONS.load(Ordering::Relaxed) { return false; }
    SEEN_DEMOTIONS.store(count, Ordering::Relaxed);
    dev.invalidate_cache();
    INDEX_NEEDS_FORGET.store(true, Ordering::Relaxed);
    true
}

pub(super) fn take_index_invalidation() -> bool {
    INDEX_NEEDS_FORGET.load(Ordering::Relaxed) && INDEX_NEEDS_FORGET.swap(false, Ordering::Relaxed)
}

pub(super) fn note_ephemeral_faults(host: &DwMmc<PhysMmio>) {
    let stats = host.stats();
    if stats.faults > 0 {
        kprintln!("[sd] fault {}: {:?}; card={} kHz dma={}", stats.faults, stats.last_fault,
            host.card_hz() / 1000, host.dma_attached());
    }
}

pub(super) fn boot_control_with_slot<T>(
    store: Option<&mut makepad_os_core::store::Store<'static, StoreDev>>,
    ctx: &mut SdBootContext,
    flush_store: bool,
    f: impl FnOnce(&mut DwMmc<PhysMmio>, &ParmTable) -> SocResult<T>,
) -> SocResult<T> {
    if let Some(store) = store {
        if flush_store { store.flush().map_err(|_| SocError::Io)?; }
        let result = match store.device() {
            StoreDev::Sd(d) => f(&mut d.inner_mut().host, &ctx.table),
            StoreDev::SdExt4(d) => f(d.inner_mut().host_mut(), &ctx.table),
            _ => {
                let result = f(&mut ctx.host, &ctx.table);
                note_ephemeral_faults(&ctx.host);
                return result;
            }
        };
        if reconcile_store_demotion(store.device()) && take_index_invalidation() {
            store.forget_index();
        }
        return result;
    }
    let result = f(&mut ctx.host, &ctx.table);
    note_ephemeral_faults(&ctx.host);
    result
}

/// Reinitialize the card at 25 MHz baseline (restoring CRU/phases) and re-verify PARM after a
/// failed SD mount so neither ext4 fallback nor RAM-fallback boot control reuses a poisoned
/// controller. Clears `sd_boot` if recovery fails.
fn reinit_after_mount_failure() -> Option<(DwMmc<PhysMmio>, ParmTable)> {
    STORE.lock().sd_boot = None;
    let baseline = FastPathOptions { allow_dma: false, allow_hs: false, inject: None };
    match probe_sd(baseline) {
        Ok((mut host, _, table)) => {
            if let Some(m) = sd_idmac_mem::lease() { let _ = host.attach_dma(m); }
            Some((host, table))
        }
        Err(e) => {
            kprintln!("[sd] mount failure recovery failed; disabling SD boot control: {:?}", e);
            None
        }
    }
}

pub(super) fn mount_sd_store(
    mut host: DwMmc<PhysMmio>,
    card: CardInfo,
    mut table: ParmTable,
    mut mount: impl FnMut(StoreDev) -> Result<alloc::string::String, makepad_os_core::hal::HalError>,
) -> Option<alloc::string::String> {
    if table.find(dho900_card::MAKEPAD_PARTITION).is_some() {
        let mut raw = sd_host();
        raw.card = Some(card);
        if let Some(m) = host.detach_dma() { let _ = raw.attach_dma(m); }
        let device = SdBlockDevice::open(raw, &table, dho900_card::MAKEPAD_PARTITION, true);
        match device.map_err(makepad_os_core::hal::HalError::from).and_then(|d| mount(StoreDev::Sd(cached_sd(d)))) {
            Ok(msg) => return Some(msg),
            Err(e) => {
                kprintln!("[store] SD makepad: {:?}", e);
                drop(host);
                let (fresh_host, fresh_table) = reinit_after_mount_failure()?;
                host = fresh_host;
                table = fresh_table;
            }
        }
    }
    if !host.dma_attached() {
        if let Some(m) = sd_idmac_mem::lease() { let _ = host.attach_dma(m); }
    }
    match Ext4PinnedFileDevice::open_verified(host, &table) {
        Ok(dev) => match mount(StoreDev::SdExt4(cached_sd(dev))) {
            Ok(msg) => return Some(msg),
            Err(e) => kprintln!("[store] SD pinned store mount: {:?}", e),
        },
        Err(e) => kprintln!("[store] SD pinned file verification: {:?}", e),
    }
    let _ = reinit_after_mount_failure();
    None
}

/// Takes the store for good if nobody is in it, for a handoff: no transfer starts after this.
/// Before the other cores are parked, since a holder parked inside a transfer never lets go.
pub(super) fn take_store_for_handoff() -> bool {
    STORE.try_acquire_fatal()
}

// --- the crash slot -------------------------------------------------------------------------------
//
// At boot `publish_crash_extent` turns the store's crash extent into card sectors. At a fatal
// error `fatal_write_crash_slot` writes the slot with PIO on a host of its own: never the
// store's host, its lock or its DMA lease, whose holder may be stopped mid-transfer.

/// The DW-MMC register window.
const SDMMC_REGS: u64 = 0x4000;
const SECTORS_PER_BLOCK: u64 = (STORE_BLOCK_SIZE / SECTOR) as u64;
const NO_CORE: u32 = u32::MAX;
/// Accesses already under way on other cores land within this after the controller is claimed.
const CRASH_SD_SETTLE_US: u64 = 2_000;

/// The core writing the crash slot, `NO_CORE` until one claims the controller.
static CRASH_SD_OWNER: AtomicU32 = AtomicU32::new(NO_CORE);
/// Crash extent blocks with a card sector, 0 while not armed; published last.
static CRASH_BLOCKS: AtomicU64 = AtomicU64::new(0);
/// The card sector of each crash extent block.
static CRASH_LBA: [AtomicU64; CRASH_EXTENT_BLOCKS as usize] = [const { AtomicU64::new(0) }; CRASH_EXTENT_BLOCKS as usize];
/// The card the extent was published for (CID halves, sectors), checked again after the re-init.
static CRASH_CARD: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Stops this core for good once another core has claimed the controller for the crash slot,
/// if `addr` is one of the controller's registers: a holder stopped mid-transfer never touches
/// the controller again. One compare per MMIO access until then.
#[inline]
pub(super) fn fence_sd_access(addr: u64) {
    let reg = addr.wrapping_sub(SDMMC_BASE);
    if reg >= SDMMC_REGS { return; }
    if CRASH_SD_OWNER.load(Ordering::Relaxed) != NO_CORE {
        park_unless_crash_writer();
    }
}

#[cold]
fn park_unless_crash_writer() {
    if CRASH_SD_OWNER.load(Ordering::Acquire) == super::core_index() as u32 { return; }
    loop {
        // SAFETY: masks this core's interrupts and waits; the writer owns the controller until
        // the watchdog resets the SoC.
        unsafe { core::arch::asm!("msr daifset, #0xf", "wfe", options(nomem, nostack)) };
    }
}

/// The card under `dev` when it is a writable store on the SD card: the only kind a crash slot
/// can reach with the controller alone.
fn crash_card(dev: &StoreDev) -> Option<CardInfo> {
    match dev {
        StoreDev::Sd(d) if d.inner().is_writable() => d.inner().host.card,
        StoreDev::SdExt4(d) if d.inner().is_writable() => d.inner().host().card,
        _ => None,
    }
}

pub(super) fn holds_crash_slot(dev: &StoreDev) -> bool {
    crash_card(dev).is_some()
}

/// The card sector of store block `block`: through the partition, or through the pinned file's
/// runs, which may split a store extent anywhere.
fn store_block_lba(dev: &StoreDev, block: u64) -> Option<u64> {
    match dev {
        StoreDev::Sd(d) => {
            let (first, end) = d.inner().lba_range();
            let lba = block.checked_mul(SECTORS_PER_BLOCK)?.checked_add(first)?;
            (lba.checked_add(SECTORS_PER_BLOCK)? <= end).then_some(lba)
        }
        StoreDev::SdExt4(d) => {
            let runs = d.inner().extents();
            let run = runs[..runs.partition_point(|r| r.logical_block <= block)].last()?;
            let offset = block - run.logical_block;
            if offset >= run.block_count { return None; }
            run.physical_lba.checked_add(offset * SECTORS_PER_BLOCK)
        }
        _ => None,
    }
}

/// Arms `fatal_write_crash_slot` for `extent` of the store on `dev`: the card sector of each of
/// its blocks, and the card's identity. Returns how many runs of consecutive sectors it spans.
pub(super) fn publish_crash_extent(dev: &StoreDev, extent: &ExtentEntry) -> Result<usize, &'static str> {
    let card = crash_card(dev).ok_or("the store is not writable on the SD card")?;
    let blocks = usize::try_from(extent.block_count).ok().filter(|&n| n != 0 && n <= CRASH_LBA.len())
        .ok_or("the extent is not a crash extent")?;
    let mut runs = 0;
    let mut next = None;
    for (i, slot) in CRASH_LBA[..blocks].iter().enumerate() {
        let lba = extent.start_block.checked_add(i as u64).and_then(|b| store_block_lba(dev, b))
            .filter(|lba| lba.checked_add(SECTORS_PER_BLOCK).is_some_and(|end| end <= card.sectors))
            .ok_or("a block has no sector on the card")?;
        if next != Some(lba) { runs += 1; }
        next = Some(lba + SECTORS_PER_BLOCK);
        slot.store(lba, Ordering::Relaxed);
    }
    for (slot, v) in CRASH_CARD.iter().zip([card.cid as u64, (card.cid >> 64) as u64, card.sectors]) {
        slot.store(v, Ordering::Relaxed);
    }
    CRASH_BLOCKS.store(blocks as u64, Ordering::Release);
    Ok(runs)
}

/// Brings the controller and the card up from whatever state they were left in: the
/// controller and its IDMAC reset, the CRU on a baseline rung with the default phases, and the
/// card through CMD0 again at the default speed, as at probe. An IDMAC read, a half-sent
/// multi-block write or a high-speed setup of a stopped holder ends there. `None` unless the
/// card is the one the extent was published for.
fn reinit_for_crash_slot(io: &PhysMmio) -> Option<DwMmc<PhysMmio>> {
    let cru = Cru::new(io);
    let [lo, hi, sectors] = [0, 1, 2].map(|i| CRASH_CARD[i].load(Ordering::Relaxed));
    let cid = u128::from(lo) | u128::from(hi) << 64;
    for clk in baseline_ladder(cru.pll_status(PllId::Gpll).hz).into_iter().flatten() {
        let Ok(mut host) = host_at(&cru, clk) else { continue };
        if let Ok(card) = host.init_card(SD_DS_HZ) {
            return (card.cid == cid && card.sectors == sectors).then_some(host);
        }
    }
    None
}

/// Writes `data`, whole 4 KiB blocks, `slot_offset_blocks` into the crash extent and returns
/// once the card has programmed it. Fatal path only, once per boot, interrupts masked: no
/// lock, no allocation, no DMA, every wait bounded by the driver's timeouts and the watchdog.
///
/// Claiming the controller parks every other core at its next controller access
/// (`fence_sd_access`), and a short settle lets accesses already issued land before the
/// re-init (`reinit_for_crash_slot`) resets what they left behind.
pub(super) fn fatal_write_crash_slot(slot_offset_blocks: u64, data: &[u8]) -> bool {
    let armed = CRASH_BLOCKS.load(Ordering::Acquire);
    let blocks = (data.len() / STORE_BLOCK_SIZE) as u64;
    if armed == 0 || data.len() % STORE_BLOCK_SIZE != 0 || slot_offset_blocks.checked_add(blocks).is_none_or(|end| end > armed) {
        return false;
    }
    let me = super::core_index() as u32;
    if CRASH_SD_OWNER.compare_exchange(NO_CORE, me, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return false;
    }
    let io = soc_mmio();
    io.delay_us(CRASH_SD_SETTLE_US);
    let Some(mut host) = reinit_for_crash_slot(&io) else { return false };
    let lba = |i: u64| CRASH_LBA[(slot_offset_blocks + i) as usize].load(Ordering::Relaxed);
    let mut i = 0;
    while i < blocks {
        let first = lba(i);
        let mut run = 1;
        while i + run < blocks && lba(i + run) == first + run * SECTORS_PER_BLOCK {
            run += 1;
        }
        let bytes = &data[i as usize * STORE_BLOCK_SIZE..(i + run) as usize * STORE_BLOCK_SIZE];
        if host.write_sectors(first, bytes).is_err() {
            return false;
        }
        i += run;
    }
    true
}
