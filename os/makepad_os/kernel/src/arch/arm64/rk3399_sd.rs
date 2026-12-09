//! RK3399 boot-card clock selection, fast-path qualification and store diagnostics.

use super::{mm_heap, rk3399_boot::{soc_mmio, PhysMmio, StoreDev, STORE}, sd_idmac_mem};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use makepad_os_rk3399_soc::dwmmc::{BYTCNT, CMD, RINTSTS, INT_DTO, INT_DATA_ERRORS};
use makepad_os_core::sync::IrqSpinLock;
use makepad_os_core::{block_cache::CachedBlockDevice, dtb::DtbView, hal::HalError, store::{BlockDevice, Store}};
use makepad_os_rk3399_soc::{
    boot_control, SocError, SocResult, mmio::MmioSpace,
    cru_grf::{sdmmc_clock_from_gpll, sdmmc_clock_xin24m, Cru, PllId, CRU_BASE, CRU_SDMMC_CON0,
        CRU_SDMMC_CON1, SDMMC_SCLK_HS_TARGET_HZ, SDMMC_SCLK_TARGET_HZ},
    dwmmc::{dho900_card, qualify_fast_paths, CardInfo, DwMmc, FastPathOptions, ParmTable, SdBlockDevice, Verdict, SDMMC_BASE, SD_DS_HZ},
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
    let node = dtb.find_node(|n| n.unit_addr == "fe320000" && n.is_compatible("rockchip,rk3399-dw-mshc"))?;
    if !node.is_enabled() { return None; }
    match probe_sd(opts) {
        Ok(sd) => Some(sd),
        Err(e) => { kprintln!("[sd] boot control unavailable: {:?}", e); None }
    }
}

fn probe_sd(opts: FastPathOptions) -> SocResult<(DwMmc<PhysMmio>, CardInfo, ParmTable)> {
    let io = soc_mmio();
    let cru = Cru::new(&io);
    let gpll = cru.pll_status(PllId::Gpll);
    kprintln!("[sd] initial con16={:#x} con0={:#x} con1={:#x} gpll={} Hz", cru.clksel(16)?,
        io.read32(CRU_BASE + CRU_SDMMC_CON0), io.read32(CRU_BASE + CRU_SDMMC_CON1), gpll.hz);
    let ladder = [sdmmc_clock_from_gpll(gpll.hz, SDMMC_SCLK_TARGET_HZ), Some(sdmmc_clock_xin24m())];
    let mut last = SocError::NoDevice;
    for clk in ladder.into_iter().flatten() {
        // Best-effort clock gate before switching CRU rungs; `init_card` resets the controller right after.
        if let Err(e) = sd_host().disable_clock() {
            kprintln!("[sd] clock gate before reinit failed: {:?}", e);
        }
        cru.set_sdmmc_clock(clk)?;
        cru.set_sdmmc_default_phases();
        SDMMC_CIU_HZ.store(clk.ciu_hz, Ordering::Release);
        let mut host = sd_host();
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

#[inline]
pub(super) fn observe_sd_write(addr: u64, value: u32) {
    let reg = addr.wrapping_sub(SDMMC_BASE);
    if !matches!(reg, BYTCNT | CMD | RINTSTS) || !PROBE_ACTIVE.load(Ordering::Relaxed) { return; }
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

/// Wait for any in-flight store / SD DMA transfer to finish and hold `STORE` across the
/// non-returning kexec/reset handoff so no secondary core is parked mid-transfer.
/// Returns `false` if a fault was recorded or the bounded 3 s deadline expires so the
/// caller falls back to a clean hardware reset instead of kicking the watchdog forever.
pub(super) fn drain_store_for_handoff() -> bool {
    const HANDOFF_DRAIN_TIMEOUT_NS: u64 = 3_000_000_000;
    let wdt = makepad_os_rk3399_soc::tsadc_pwm_wdt::Watchdog::new(soc_mmio());
    let deadline = super::timer::monotonic_ns().saturating_add(HANDOFF_DRAIN_TIMEOUT_NS);
    loop {
        if let Some(guard) = STORE.try_lock() {
            core::mem::forget(guard);
            return true;
        }
        if super::pstore_console::faulted() || super::timer::monotonic_ns() >= deadline { return false; }
        wdt.kick();
        super::sched_arm64::yield_now();
    }
}
