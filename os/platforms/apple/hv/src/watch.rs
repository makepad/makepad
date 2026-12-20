//! EL2 Stage-2 watchpoint table, MMIO trap emulator (`ISV=1` fast path + `ISV=0` ARM64 opcode
//! fallback), Apple 24 MHz `KERNEL_CNTV` timer & FIQ/vFIQ state machine, 4-bucket IMPDEF sysreg
//! dispatcher (spec §9.5), S5L virtual UART, and lock-free SPSC trace ring.
use crate::{
    adt_live::{LivePlatformMap, MAX_CPUS},
    entry::{self, GuestFrame, EXIT_FAULT_PAUSED, EXIT_YIELD_POLL},
    hv_log,
    mmu_el2::{self, StaticS2Pool},
    smp::{self, PerCpu},
    sptm::{self, SPTM},
};
use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::Ordering;
use makepad_os_apple_core::hv_wire::{watch_flags, TraceRecord, TraceRing, WatchSpec, HV_MAX_WATCHPOINTS};
use makepad_os_apple_core::apple_hv_s2::{
    decode_arm64_ldst, decode_esr_el2, faulting_ipa, Arm64AtomicOp, Arm64MemOp, DataAbortIss,
    EsrEl2, S2Perm, Stage2Tables, SysRegIss,
};

/// 65536 u32 words = 256 KiB lock-free SPSC trace ring in BSS.
pub static TRACE_RING: TraceRing<524288> = TraceRing::new();

const PMCR0_KEY: u16 = SysRegIss::key(3, 1, 15, 0, 0);
const UPMCR0_KEY: u16 = SysRegIss::key(3, 7, 15, 0, 4);
const UPMSR_KEY: u16 = SysRegIss::key(3, 7, 15, 6, 4);
const IPI_SR_KEY: u16 = SysRegIss::key(3, 5, 15, 1, 1);

const PMCR0_CNT_MASK: u64 = 0x3_0000_00ff | (0x3_0000_00ff << 12);
const PMCR0_IMODE_MASK: u64 = 0x7 << 8;
const PMCR0_IMODE_FIQ: u64 = 0x4 << 8;
const PMCR0_IACT: u64 = 1 << 11;

pub struct SyncCell<T>(UnsafeCell<T>);
// SAFETY: boot-CPU single-writer / trap-owner synchronization (multi-core locking added in SMP slice).
unsafe impl<T> Sync for SyncCell<T> {}
impl<T> SyncCell<T> {
    pub const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }
    #[inline]
    pub fn get(&self) -> *mut T {
        self.0.get()
    }
}

pub struct WatchTable {
    entries: [Option<WatchSpec>; HV_MAX_WATCHPOINTS],
    count: usize,
}

impl WatchTable {
    pub const fn new() -> Self {
        Self { entries: [None; HV_MAX_WATCHPOINTS], count: 0 }
    }

    pub fn count(&self) -> u16 {
        self.count as u16
    }

    pub fn iter(&self) -> impl Iterator<Item = &WatchSpec> {
        self.entries.iter().flatten()
    }

    fn perm_for_flags(flags: u32) -> S2Perm {
        if flags
            & (watch_flags::RAZ_WI
                | watch_flags::SHADOW_REG
                | watch_flags::VUART_S5L
                | watch_flags::PMGR_PS_GUARD
                | watch_flags::CPU_START
                | watch_flags::NVME_RO_GUARD)
            != 0
        {
            return S2Perm::None;
        }
        let r = (flags & watch_flags::READ) != 0;
        let w = (flags
            & (watch_flags::WRITE
                | watch_flags::DART_SNOOP
                | watch_flags::DOORBELL_DUMP
                | watch_flags::SWALLOW_MATCH))
            != 0;
        match (r, w) {
            (true, true) => S2Perm::None,
            (false, true) => S2Perm::ReadOnly,  // Reads run at full native speed; only writes trap!
            (true, false) => S2Perm::WriteOnly, // Writes run at full native speed; only reads trap!
            (false, false) => S2Perm::ReadWrite,
        }
    }

    /// Recomputes exact per-16 KiB-page Stage-2 permissions across `[base, base + len)` by
    /// intersecting all active watchpoints overlapping each page (bitwise AND of `S2Perm` bits).
    fn sync_range_perms(&self, s2: &Stage2Tables, pool: &mut StaticS2Pool, base: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let page_start = base & !0x3fff;
        let Some(page_end) = base.checked_add(len).and_then(|e| e.checked_next_multiple_of(0x4000)) else {
            return false;
        };
        let mut cur = page_start;
        while cur < page_end {
            let next = cur + 0x4000;
            let mut eff_bits = S2Perm::ReadWrite as u8;
            for w in self.entries.iter().flatten() {
                let w_end = w.pa_base.saturating_add(w.len);
                if w.pa_base < next && cur < w_end {
                    eff_bits &= Self::perm_for_flags(w.flags) as u8;
                }
            }
            if s2.set_range_perm(pool, cur, 0x4000, S2Perm::from_bits(eff_bits)).is_err() {
                return false;
            }
            cur = next;
        }
        mmu_el2::tlbi_stage2_range(page_start, page_end - page_start);
        true
    }

    pub fn add(&mut self, s2: &Stage2Tables, pool: &mut StaticS2Pool, spec: WatchSpec) -> bool {
        if spec.len == 0 || spec.pa_base.checked_add(spec.len).is_none() {
            return false;
        }
        let slot = self
            .entries
            .iter()
            .position(|e| e.is_some_and(|w| w.id == spec.id))
            .or_else(|| self.entries.iter().position(|e| e.is_none()));
        let Some(idx) = slot else { return false };
        let prev = self.entries[idx];
        self.entries[idx] = Some(spec);
        if !self.sync_range_perms(s2, pool, spec.pa_base, spec.len) {
            self.entries[idx] = prev;
            return false;
        }
        if let Some(old) = prev {
            let _ = self.sync_range_perms(s2, pool, old.pa_base, old.len);
        } else {
            self.count += 1;
        }
        true
    }

    pub fn remove(&mut self, s2: &Stage2Tables, pool: &mut StaticS2Pool, id: u16) -> bool {
        if id >= 0xff00 {
            return false;
        }
        let Some(idx) = self.entries.iter().position(|e| e.is_some_and(|w| w.id == id)) else {
            return false;
        };
        let Some(old) = self.entries[idx].take() else { return false };
        self.count = self.count.saturating_sub(1);
        let _ = self.sync_range_perms(s2, pool, old.pa_base, old.len);
        true
    }

    pub fn clear(&mut self, s2: &Stage2Tables, pool: &mut StaticS2Pool, keep_system_shields: bool) {
        for i in 0..self.entries.len() {
            if let Some(w) = self.entries[i] {
                if keep_system_shields && w.id >= 0xff00 {
                    continue;
                }
                self.entries[i] = None;
                self.count = self.count.saturating_sub(1);
                let _ = self.sync_range_perms(s2, pool, w.pa_base, w.len);
            }
        }
    }

    pub fn find(&self, ipa: u64) -> Option<WatchSpec> {
        for w in self.entries.iter().flatten() {
            let end = w.pa_base.saturating_add(w.len);
            if ipa >= w.pa_base && ipa < end {
                return Some(*w);
            }
        }
        None
    }

    /// True if any active watchpoint overlaps the same 16 KiB Stage-2 page as `ipa`.
    /// Allows sibling registers sharing a 16 KiB page with a narrow watchpoint (e.g. a 4-byte
    /// PMGR PS reg or doorbell) to pass through cleanly without faulting the guest.
    pub fn page_is_watched(&self, ipa: u64) -> bool {
        let page_start = ipa & !0x3fff;
        let page_end = page_start + 0x4000;
        for w in self.entries.iter().flatten() {
            let end = w.pa_base.saturating_add(w.len);
            if w.pa_base < page_end && page_start < end {
                return true;
            }
        }
        false
    }

    /// True if any active `DART_SNOOP` watchpoint covers `trad0_base` (or is a wildcard `pa_base == 0`).
    pub fn dart_snoop_matches(&self, trad0_base: u64) -> bool {
        for w in self.entries.iter().flatten() {
            if (w.flags & watch_flags::DART_SNOOP) == 0 {
                continue;
            }
            if w.pa_base == 0 {
                return true;
            }
            let end = w.pa_base.saturating_add(w.len);
            if trad0_base >= w.pa_base && trad0_base < end {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Copy)]
struct ShadowSlot {
    ipa: u64,
    val: u64,
    valid: bool,
}

impl ShadowSlot {
    const EMPTY: Self = Self { ipa: 0, val: 0, valid: false };
}

#[derive(Clone, Copy)]
pub struct SysRegShadow {
    pub key: u16,
    pub val: u64,
    pub valid: bool,
}

impl SysRegShadow {
    pub const EMPTY: Self = Self { key: 0, val: 0, valid: false };
}

/// Virtual Samsung/Apple S5L UART state (`uart0`, spec §9.4.1 & §9.5.2).
pub struct VuartState {
    ulcon: u32,
    ucon: u32,
    ufcon: u32,
    utrstat_irqs: u32,
    rx_buf: [u8; 1024],
    rx_head: usize,
    rx_tail: usize,
    aic_max_irq: u32,
    irq_asserted: bool,
    pub access_count: u32,
    pub tx_count: u32,
}

impl VuartState {
    const fn new() -> Self {
        Self {
            ulcon: 0,
            ucon: 0,
            ufcon: 0,
            utrstat_irqs: 0,
            rx_buf: [0; 1024],
            rx_head: 0,
            rx_tail: 0,
            aic_max_irq: 0,
            irq_asserted: false,
            access_count: 0,
            tx_count: 0,
        }
    }

    fn rx_len(&self) -> usize {
        self.rx_head.wrapping_sub(self.rx_tail)
    }

    fn rx_push(&mut self, bytes: &[u8], live: &LivePlatformMap) -> usize {
        let mut pushed = 0usize;
        for &b in bytes {
            if self.rx_len() >= self.rx_buf.len() - 1 {
                break;
            }
            self.rx_buf[self.rx_head & (self.rx_buf.len() - 1)] = b;
            self.rx_head = self.rx_head.wrapping_add(1);
            pushed += 1;
        }
        if pushed > 0 {
            // Assert S5L RX threshold + RX timeout status bits and raise AIC3 IRQ if enabled.
            self.utrstat_irqs |= (1 << 4) | (1 << 9);
            self.sync_aic_irq(live);
        }
        pushed
    }

    fn rx_pop(&mut self) -> u8 {
        if self.rx_head == self.rx_tail {
            return 0;
        }
        let b = self.rx_buf[self.rx_tail & (self.rx_buf.len() - 1)];
        self.rx_tail = self.rx_tail.wrapping_add(1);
        b
    }

    fn sync_aic_irq(&mut self, live: &LivePlatformMap) {
        if live.aic_base == 0 || live.uart0_irq == 0 {
            return;
        }
        let irq_ena_mask = ((self.ucon >> 13) & 1) << 5
            | ((self.ucon >> 12) & 1) << 4
            | ((self.ucon >> 9) & 1) << 9;
        let want = (self.utrstat_irqs & irq_ena_mask) != 0;
        if want == self.irq_asserted {
            return;
        }
        if self.aic_max_irq == 0 {
            if let Some(v) = entry::guarded_read(live.aic_base + u64::from(live.aic_maxnumirq_off), 4) {
                let m = (v as u32) & 0xffff;
                if m >= 32 {
                    self.aic_max_irq = m;
                }
            }
        }
        let max_irq = if self.aic_max_irq >= 32 { self.aic_max_irq } else { 0x1000 };
        let sw_set = live.aic_base + u64::from(live.aic_extint_base) + u64::from(max_irq) * 4;
        let sw_clr = sw_set + u64::from(max_irq >> 5) * 4;
        let word_off = u64::from(live.uart0_irq >> 5) * 4;
        let bit = 1u64 << (live.uart0_irq & 31);
        let reg_pa = if want { sw_set + word_off } else { sw_clr + word_off };
        if entry::guarded_write(reg_pa, 4, bit) {
            self.irq_asserted = want;
        }
    }
}

/// Soft-emulated Apple 24 MHz `KERNEL_CNTV` timer state for locked M4 (spec §3.3.2 & §9.5.2).
#[derive(Clone, Copy)]
pub struct KernelCntvState {
    seeded: bool,
    ctl: u64,
    cval: u64,
}

impl KernelCntvState {
    pub const fn new() -> Self {
        Self { seeded: false, ctl: 0, cval: 0 }
    }

    #[inline]
    pub fn read_hw_24mhz() -> u64 {
        if let Some(v) = entry::guarded_mrs_key(SysRegIss::key(3, 4, 15, 10, 6)) {
            return v;
        }
        let v: u64;
        // SAFETY: fallback architectural virtual counter if Apple CNTVCT_ALIAS_EL0 unavailable.
        unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
        v
    }

    #[inline]
    pub fn read_hw_kernel_cntvct() -> u64 {
        if let Some(v) = entry::guarded_mrs_key(SysRegIss::key(3, 4, 15, 11, 7)) {
            return v;
        }
        Self::read_hw_24mhz()
    }

    fn ensure_seeded(&mut self) {
        if !self.seeded {
            self.seeded = true;
            let now = Self::read_hw_24mhz();
            let hw_ctl = entry::guarded_mrs_key(SysRegIss::key(3, 1, 15, 0, 5));
            let hw_tval = entry::guarded_mrs_key(SysRegIss::key(3, 1, 15, 15, 4));
            if let (Some(c), Some(t)) = (hw_ctl, hw_tval) {
                self.ctl = c & 3;
                self.cval = now.wrapping_add_signed((t as u32 as i32) as i64);
            } else {
                self.ctl = 0;
                self.cval = u64::MAX;
            }
        }
    }

    fn is_pending(&self) -> bool {
        self.seeded && (self.ctl & 0b11) == 0b01 && Self::read_hw_24mhz() >= self.cval
    }

    /// Computes the architectural `CNTPCT_EL0` deadline corresponding to `self.cval`, or `None`
    /// if disabled/masked, or `Some(0)` if already expired.
    fn deadline_arch_ticks(&self) -> Option<u64> {
        if !self.seeded || (self.ctl & 0b11) != 0b01 {
            return None;
        }
        let now_24 = Self::read_hw_24mhz();
        if now_24 >= self.cval {
            return Some(0);
        }
        let delta_24 = self.cval - now_24;
        let frq = entry::cntfrq().max(1);
        let delta_arch = if frq == 24_000_000 {
            delta_24
        } else {
            ((u128::from(delta_24) * u128::from(frq) + 23_999_999) / 24_000_000) as u64
        };
        Some(entry::cntpct().saturating_add(delta_arch.max(1)))
    }
}

pub struct TrapContext {
    pub s2: Option<Stage2Tables>,
    pub pool: StaticS2Pool,
    pub watches: WatchTable,
    pub live: LivePlatformMap,
    pub last_esr: u64,
    pub last_far: u64,
    pub last_hpfar: u64,
    pub last_pc: u64,
    shadows: [ShadowSlot; 512],
    pub vuart: VuartState,
    logged_sysregs: [u32; 48],
    logged_sysregs_len: usize,
    dabt_count: u32,
}

impl TrapContext {
    pub const fn new() -> Self {
        Self {
            s2: None,
            pool: StaticS2Pool::new(),
            watches: WatchTable::new(),
            live: LivePlatformMap::empty(),
            last_esr: 0,
            last_far: 0,
            last_hpfar: 0,
            last_pc: 0,
            shadows: [ShadowSlot::EMPTY; 512],
            vuart: VuartState::new(),
            logged_sysregs: [0; 48],
            logged_sysregs_len: 0,
            dabt_count: 0,
        }
    }

    pub fn reset_guest_per_boot(&mut self) {
        self.vuart = VuartState::new();
        self.vuart.ulcon = 0x3;
        self.vuart.ucon = 0x5;
        self.logged_sysregs_len = 0;
        self.dabt_count = 0;
        smp::reset_all_cpus_per_boot(&self.live);
    }

    fn shadow_write(&mut self, ipa: u64, val: u64) {
        if let Some(s) = self.shadows.iter_mut().find(|s| s.valid && s.ipa == ipa) {
            s.val = val;
            return;
        }
        if let Some(s) = self.shadows.iter_mut().find(|s| !s.valid) {
            *s = ShadowSlot { ipa, val, valid: true };
        }
    }

    fn shadow_clear(&mut self, ipa: u64) {
        if let Some(s) = self.shadows.iter_mut().find(|s| s.valid && s.ipa == ipa) {
            s.valid = false;
        }
    }

    fn shadow_read(&self, ipa: u64) -> Option<u64> {
        self.shadows.iter().find(|s| s.valid && s.ipa == ipa).map(|s| s.val)
    }
}

/// Canonicalizes `*_GL12` / `GXF_*_EL12` aliases to their shared `*_GL1` / `GXF_*_EL1` key.
pub fn canonical_sysreg_key(key: u16) -> u16 {
    const fn k(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8) -> u16 {
        SysRegIss::key(op0, op1, crn, crm, op2)
    }
    match key {
        x if x == k(3, 6, 15, 9, 2) => k(3, 6, 15, 10, 2),  // VBAR_GL12 -> VBAR_GL1
        x if x == k(3, 6, 15, 9, 3) => k(3, 6, 15, 10, 3),  // SPSR_GL12 -> SPSR_GL1
        x if x == k(3, 6, 15, 9, 4) => k(3, 6, 15, 10, 4),  // ASPSR_GL12 -> ASPSR_GL1
        x if x == k(3, 6, 15, 9, 5) => k(3, 6, 15, 10, 5),  // ESR_GL12 -> ESR_GL1
        x if x == k(3, 6, 15, 9, 6) => k(3, 6, 15, 10, 6),  // ELR_GL12 -> ELR_GL1
        x if x == k(3, 6, 15, 9, 7) => k(3, 6, 15, 10, 7),  // FAR_GL12 -> FAR_GL1
        x if x == k(3, 6, 15, 0, 3) => k(3, 6, 15, 0, 1),   // AFSR1_GL12 -> AFSR1_GL1
        x if x == k(3, 6, 15, 15, 1) => k(3, 6, 15, 1, 2),  // GXF_CONFIG_EL12 -> EL1
        x if x == k(3, 6, 15, 15, 2) => k(3, 6, 15, 8, 1),  // GXF_ENTER_EL12 -> EL1
        x if x == k(3, 6, 15, 15, 3) => k(3, 6, 15, 8, 2),  // GXF_ABORT_EL12 -> EL1
        x if x == k(3, 4, 15, 14, 6) => k(3, 1, 15, 1, 5),  // AGTCNTRDIR_EL12 -> EL1
        other => other,
    }
}

pub static TRAP_CTX: SyncCell<TrapContext> = SyncCell::new(TrapContext::new());

pub fn emit_trace_record(rec: TraceRecord<'_>) {
    emit_record(rec);
}

pub fn vuart_stats() -> (u32, u32) {
    // SAFETY: reading monotonic counters (caller already holds `SPTM_LOCK` or is on boot CPU).
    let ctx = unsafe { &*TRAP_CTX.get() };
    (ctx.vuart.access_count, ctx.vuart.tx_count)
}

/// Pushes host console RX bytes into the virtual S5L `uart0` FIFO and asserts its AIC3 IRQ if enabled.
pub fn vuart_push_rx(bytes: &[u8]) -> usize {
    let _g = smp::SPTM_LOCK.lock();
    // SAFETY: serialized by `SPTM_LOCK`.
    let ctx = unsafe { &mut *TRAP_CTX.get() };
    ctx.vuart.rx_push(bytes, &ctx.live)
}

fn emit_record(rec: TraceRecord<'_>) {
    let mut buf = [0u8; 256];
    if let Ok(n) = rec.encode(&mut buf) {
        let _g = smp::TRACE_LOCK.lock();
        let _ = TRACE_RING.push_encoded(&buf[..n]);
    }
}

/// Real hardware `PMCR0` read with per-CPU shadowed `IMODE`/`IACT` overlay (spec §9.5.1).
/// Shared between `HVC #0x3c0..0x3df` (`sptm.rs`) and trapped `MRS S3_1_C15_C0_0`.
pub fn handle_pmcr0_read_cpu(cpu_id: usize) -> u64 {
    // SAFETY: per-CPU EL2 trap handler owns `PER_CPU[cpu_id]`.
    let p = unsafe { smp::pcpu_mut(cpu_id) };
    let mut v = entry::guarded_mrs_key(PMCR0_KEY).unwrap_or(p.pmcr0_shadow_fallback);
    if p.pmc_pending {
        v = (v & !(PMCR0_IMODE_MASK | PMCR0_IACT)) | p.pmc_saved_imode | PMCR0_IACT;
    }
    v
}

/// Real hardware `PMCR0` write preserving per-CPU counter enables while shadowing `IMODE`/`IACT`.
/// Shared between `HVC #0x380..0x39f` (`sptm.rs`) and trapped `MSR S3_1_C15_C0_0`.
pub fn handle_pmcr0_write_cpu(cpu_id: usize, val: u64) {
    // SAFETY: per-CPU EL2 trap handler owns `PER_CPU[cpu_id]`.
    let p = unsafe { smp::pcpu_mut(cpu_id) };
    p.pmcr0_shadow_fallback = val;
    p.pmcr0_guest_cnt = val & PMCR0_CNT_MASK;
    if (val & PMCR0_IACT) == 0 {
        p.pmc_pending = false;
    }
    let hw_val = if p.pmc_pending {
        val & !(PMCR0_IMODE_MASK | PMCR0_IACT)
    } else {
        val
    };
    let _ = entry::guarded_msr_key(PMCR0_KEY, hw_val);
}

fn pause_pmcr0_for_host(p: &mut PerCpu) {
    if p.pmcr0_paused {
        return;
    }
    if let Some(hw) = entry::guarded_mrs_key(PMCR0_KEY) {
        p.pmcr0_guest_cnt = hw & PMCR0_CNT_MASK;
        if p.pmcr0_guest_cnt != 0 {
            let _ = entry::guarded_msr_key(PMCR0_KEY, hw & !PMCR0_CNT_MASK);
        }
        p.pmcr0_paused = true;
    }
}

fn resume_pmcr0_for_guest(p: &mut PerCpu) {
    if !p.pmcr0_paused {
        return;
    }
    if let Some(hw) = entry::guarded_mrs_key(PMCR0_KEY) {
        if p.pmcr0_guest_cnt != 0 {
            let _ = entry::guarded_msr_key(PMCR0_KEY, (hw & !PMCR0_CNT_MASK) | p.pmcr0_guest_cnt);
        }
    }
    p.pmcr0_paused = false;
}

/// Translates a guest EL1/EL0 virtual address to IPA via `AT S1E1R`, then IPA -> PA via Stage-2,
/// preserving guest `PAR_EL1`.
fn guest_va_to_pa(ctx: &TrapContext, va: u64) -> Option<u64> {
    let par: u64;
    // SAFETY: AT S1E1R performs a read-only guest Stage-1 translation while preserving PAR_EL1.
    unsafe {
        asm!(
            "mrs {saved}, par_el1",
            "at s1e1r, {va}",
            "isb",
            "mrs {par}, par_el1",
            "msr par_el1, {saved}",
            saved = out(reg) _,
            va = in(reg) va,
            par = out(reg) par,
            options(nostack),
        );
    }
    if par & 1 != 0 {
        return None;
    }
    let ipa = (par & 0x0000_ffff_ffff_f000) | (va & 0xfff);
    if let Some(s2) = ctx.s2 {
        s2.translate(&ctx.pool, ipa).map(|t| t.pa)
    } else {
        Some(ipa)
    }
}

fn sign_extend_val(val: u64, width: u8, sf64: bool) -> u64 {
    let bits = u32::from(width) * 8;
    let shift = 64 - bits;
    let signed = ((val << shift) as i64 >> shift) as u64;
    if sf64 { signed } else { signed & 0xffff_ffff }
}

fn emulate_mmio_single(
    ctx: &mut TrapContext,
    frame: &mut GuestFrame,
    spec: WatchSpec,
    ipa: u64,
    is_write: bool,
    width: u8,
    sign_extend: bool,
    sf64: bool,
    rt: u8,
    cpu_id: usize,
) -> bool {
    let trace_val: u64;
    if is_write {
        let raw = frame.read_gpr(rt);
        let mask = if width >= 8 { u64::MAX } else { (1u64 << (width * 8)) - 1 };
        let val = raw & mask;
        trace_val = val;
        if spec.flags & watch_flags::VUART_S5L != 0 {
            let off = ipa & 0xfff;
            let first = {
                let _g = smp::SPTM_LOCK.lock();
                let is_first = ctx.vuart.access_count == 0;
                ctx.vuart.access_count = ctx.vuart.access_count.wrapping_add(1);
                match off {
                    0x00 => ctx.vuart.ulcon = val as u32,
                    0x04 => {
                        ctx.vuart.ucon = val as u32;
                        if (ctx.vuart.ucon & (1 << 13)) != 0 || ((ctx.vuart.ucon >> 2) & 3) == 1 {
                            ctx.vuart.utrstat_irqs |= 1 << 5; // TXTHRESH ready
                        }
                        if ctx.vuart.rx_len() > 0 && ((ctx.vuart.ucon & ((1 << 12) | (1 << 9))) != 0) {
                            ctx.vuart.utrstat_irqs |= (1 << 4) | (1 << 9);
                        }
                    }
                    0x08 => ctx.vuart.ufcon = val as u32,
                    0x10 => {
                        let w1c = (val as u32) & ((1 << 9) | (1 << 5) | (1 << 4));
                        ctx.vuart.utrstat_irqs &= !w1c;
                        if ctx.vuart.rx_len() > 0 && ((ctx.vuart.ucon & ((1 << 12) | (1 << 9))) != 0) {
                            ctx.vuart.utrstat_irqs |= (1 << 4) | (1 << 9);
                        }
                    }
                    0x20 => {
                        ctx.vuart.tx_count = ctx.vuart.tx_count.wrapping_add(1);
                        // SAFETY: serialized by `SPTM_LOCK`.
                        unsafe { (&mut *SPTM.get()).vuart_tx_byte((val & 0xff) as u8) };
                        if (ctx.vuart.ucon & (1 << 13)) != 0 {
                            ctx.vuart.utrstat_irqs |= 1 << 5;
                        }
                    }
                    _ => {}
                }
                ctx.vuart.sync_aic_irq(&ctx.live);
                is_first
            };
            if first {
                hv_log!("[hv] vuart first access: W off={:#x} val={:#x} pc={:#x} cpu={}", off, val, frame.elr_el2, cpu_id);
            }
        } else if spec.flags & watch_flags::CPU_START != 0 {
            let off = ipa.saturating_sub(spec.pa_base);
            if off >= 0x18 {
                if !entry::guarded_write(ipa, width, val) {
                    return false;
                }
            } else if off >= 0x08 && (off & 3) == 0 {
                let cluster = ((off - 0x08) / 4) as u32;
                smp::handle_guest_cpu_start(&ctx.live, cluster, val as u32);
            }
        } else if spec.flags & watch_flags::NVME_RO_GUARD != 0 {
            if sptm::filter_nvme_doorbell_write(&ctx.live, ipa, width, val) {
                if !entry::guarded_write(ipa, width, val) {
                    return false;
                }
            }
        } else if spec.flags & watch_flags::PMGR_PS_GUARD != 0 {
            // Allow power-ON (`TARGET_STATE == 0xf && RESET == 0`), block power-down or reset
            // while synthesizing `ACTUAL_STATE == TARGET_STATE` on read so ApplePMGR never hangs!
            let target = val & 0xf;
            let reset = (val & (1 << 31)) != 0;
            if target == 0xf && !reset {
                {
                    let _g = smp::SPTM_LOCK.lock();
                    ctx.shadow_clear(ipa);
                }
                if !entry::guarded_write(ipa, width, val) {
                    return false;
                }
            } else {
                let fake = (val & !0x8000_00f0) | (target << 4);
                let _g = smp::SPTM_LOCK.lock();
                ctx.shadow_write(ipa, fake);
            }
        } else if spec.flags & watch_flags::SHADOW_REG != 0 {
            let _g = smp::SPTM_LOCK.lock();
            ctx.shadow_write(ipa, val);
        } else {
            let swallow = (spec.flags & watch_flags::RAZ_WI != 0)
                || ((spec.flags & watch_flags::SWALLOW_MATCH != 0) && (val & spec.mask) == spec.match_val);
            if !swallow && !entry::guarded_write(ipa, width, val) {
                return false;
            }
        }
    } else {
        let val = if spec.flags & watch_flags::VUART_S5L != 0 {
            let off = ipa & 0xfff;
            let (first, v) = {
                let _g = smp::SPTM_LOCK.lock();
                let is_first = ctx.vuart.access_count == 0;
                ctx.vuart.access_count = ctx.vuart.access_count.wrapping_add(1);
                let v = match off {
                    0x00 => u64::from(ctx.vuart.ulcon),
                    0x04 => u64::from(ctx.vuart.ucon),
                    0x08 => u64::from(ctx.vuart.ufcon),
                    0x10 => {
                        let rxd = u64::from(ctx.vuart.rx_len() > 0);
                        0x6 | rxd | u64::from(ctx.vuart.utrstat_irqs)
                    }
                    0x18 => {
                        let n = ctx.vuart.rx_len();
                        if n >= 16 { 1u64 << 8 } else { n as u64 }
                    }
                    0x24 => u64::from(ctx.vuart.rx_pop()),
                    _ => 0,
                };
                if off == 0x24 && ctx.vuart.rx_len() == 0 {
                    ctx.vuart.utrstat_irqs &= !((1 << 4) | (1 << 9));
                    ctx.vuart.sync_aic_irq(&ctx.live);
                }
                (is_first, v)
            };
            if first {
                hv_log!("[hv] vuart first access: R off={:#x} pc={:#x} cpu={}", off, frame.elr_el2, cpu_id);
            }
            v
        } else if spec.flags & (watch_flags::CPU_START | watch_flags::NVME_RO_GUARD) != 0 {
            entry::guarded_read(ipa, width).unwrap_or(0)
        } else if spec.flags & (watch_flags::SHADOW_REG | watch_flags::PMGR_PS_GUARD) != 0 {
            let cached = {
                let _g = smp::SPTM_LOCK.lock();
                ctx.shadow_read(ipa)
            };
            match cached {
                Some(v) => v,
                None => entry::guarded_read(ipa, width).unwrap_or(0),
            }
        } else if spec.flags & watch_flags::RAZ_WI != 0 {
            0
        } else {
            let Some(v) = entry::guarded_read(ipa, width) else { return false };
            v
        };
        trace_val = val;
        let out_val = if sign_extend {
            sign_extend_val(val, width, sf64)
        } else if sf64 {
            val
        } else {
            val & 0xffff_ffff
        };
        frame.write_gpr(rt, out_val);
    }

    if spec.flags & watch_flags::TRACE != 0 {
        emit_record(TraceRecord::Mmio {
            ts_ticks: entry::cntpct(),
            cpu: cpu_id as u8,
            is_write,
            width,
            watch_id: spec.id,
            ipa,
            pc: frame.elr_el2,
            val: trace_val,
        });
    }

    if is_write
        && (spec.flags & watch_flags::DOORBELL_DUMP != 0)
        && spec.dump_len > 0
        && (spec.mask == 0 || (trace_val & spec.mask) == spec.match_val)
    {
        capture_doorbell_dma(&ctx.live, ipa, trace_val, spec.dump_len);
    }
    true
}

/// Captures a bounded DMA descriptor/command-buffer slice when a `DOORBELL_DUMP` MMIO write fires,
/// resolving the written value through active snooped DART tables (or direct guest DRAM PA).
fn capture_doorbell_dma(live: &LivePlatformMap, trigger_ipa: u64, written_val: u64, dump_len: u32) {
    let n = (dump_len as usize).min(192);
    // Ignore tiny boolean/count/QoS register writes (`< 0x1000`) so they never falsely match low IOVAs.
    if n == 0 || written_val < 0x1000 {
        return;
    }
    // Try raw value, shifted page/256B-aligned IOVAs, and lower-48/36-bit masked payloads
    // (e.g. RTKit 64-bit mailbox words carrying type/flags in [63:48] and DVA in [47:0]).
    let candidates = [
        written_val,
        written_val << 8,
        written_val << 12,
        written_val & 0x0000_ffff_ffff_ffff,
        written_val & 0x0000_000f_ffff_f000,
    ];
    let mut resolved: Option<(u64, u64)> = None;
    for cand in candidates {
        if cand < 0x1000 {
            continue;
        }
        if let Some((pa, _, _, _)) = sptm::translate_dart_iova(live, 0, u32::MAX, cand) {
            if sptm::is_guest_dram_pa(pa, n as u64) {
                resolved = Some((cand, pa));
                break;
            }
        }
    }
    if resolved.is_none() && sptm::is_guest_dram_pa(written_val, n as u64) {
        resolved = Some((written_val, written_val));
    }
    let Some((iova, pa)) = resolved else { return };
    let mut buf = [0u8; 192];
    for (i, dst) in buf[..n].iter_mut().enumerate() {
        let Some(b) = entry::guarded_read(pa.wrapping_add(i as u64), 1) else {
            return;
        };
        *dst = b as u8;
    }
    emit_record(TraceRecord::DmaDump {
        ts_ticks: entry::cntpct(),
        trigger_ipa,
        iova,
        pa,
        bytes: &buf[..n],
    });
}

/// Resolves the faulting guest IPA.
///
/// For Stage-2 Translation (`DFSC = 0x04..=0x07`), Access-Flag (`0x08..=0x0b`), or `S1PTW` faults,
/// `HPFAR_EL2` is architecturally guaranteed valid (ARM DDI 0487 D13.2.55). For Stage-2 Permission
/// Faults (`0x0c..=0x0f`, where `HPFAR_EL2` is `UNKNOWN`), translates `FAR_EL2` via
/// `AT S1E{0,1}{R,W}` while saving/restoring guest `PAR_EL1`.
fn resolve_fault_ipa(frame: &GuestFrame, iss: DataAbortIss) -> u64 {
    if iss.s1ptw || (0x04..=0x0b).contains(&iss.dfsc) {
        return faulting_ipa(frame.hpfar_el2, frame.far_el2);
    }
    let from_el0 = (frame.spsr_el2 & 0xf) == 0;
    let far = frame.far_el2;
    let par: u64;
    // SAFETY: AT S1E{0,1}{R,W} updates PAR_EL1 only; saved and restored across the probe.
    unsafe {
        match (from_el0, iss.is_write) {
            (false, false) => asm!(
                "mrs {s}, par_el1", "at s1e1r, {va}", "isb", "mrs {par}, par_el1", "msr par_el1, {s}",
                s = out(reg) _, va = in(reg) far, par = out(reg) par, options(nostack)
            ),
            (false, true) => asm!(
                "mrs {s}, par_el1", "at s1e1w, {va}", "isb", "mrs {par}, par_el1", "msr par_el1, {s}",
                s = out(reg) _, va = in(reg) far, par = out(reg) par, options(nostack)
            ),
            (true, false) => asm!(
                "mrs {s}, par_el1", "at s1e0r, {va}", "isb", "mrs {par}, par_el1", "msr par_el1, {s}",
                s = out(reg) _, va = in(reg) far, par = out(reg) par, options(nostack)
            ),
            (true, true) => asm!(
                "mrs {s}, par_el1", "at s1e0w, {va}", "isb", "mrs {par}, par_el1", "msr par_el1, {s}",
                s = out(reg) _, va = in(reg) far, par = out(reg) par, options(nostack)
            ),
        }
    }
    if par & 1 == 0 {
        (par & 0x0000_ffff_ffff_f000) | (far & 0xfff)
    } else {
        faulting_ipa(frame.hpfar_el2, far)
    }
}

fn handle_data_abort(ctx: &mut TrapContext, frame: &mut GuestFrame, iss: DataAbortIss, cpu_id: usize) -> u64 {
    let ipa = resolve_fault_ipa(frame, iss);
    let (found, page_watched) = {
        let _g = smp::WATCH_LOCK.lock();
        let f = ctx.watches.find(ipa);
        let pw = if f.is_some() { true } else { ctx.watches.page_is_watched(ipa) };
        (f, pw)
    };
    let log_idx = {
        let _g = smp::SPTM_LOCK.lock();
        if ctx.dabt_count < 4 {
            ctx.dabt_count += 1;
            Some(ctx.dabt_count)
        } else {
            None
        }
    };
    if let Some(n) = log_idx {
        hv_log!(
            "[hv] S2 DABT #{} cpu={} {} ipa={:#x} far={:#x} hpfar={:#x} dfsc={:#x} pc={:#x} w={:?}",
            n,
            cpu_id,
            if iss.is_write { "W" } else { "R" },
            ipa,
            frame.far_el2,
            frame.hpfar_el2,
            iss.dfsc,
            frame.elr_el2,
            found.map(|w| (w.id, w.flags))
        );
    }
    let spec = match found {
        Some(s) => s,
        None if page_watched => {
            // Sibling register on a 16 KiB page shared with a narrow watchpoint -> transparent passthrough.
            WatchSpec { id: 0, flags: 0, pa_base: ipa, len: 8, dump_len: 0, mask: 0, match_val: 0 }
        }
        None => {
            // Truly unwatched Stage-2 fault (e.g. shielded EL2 RAM) -> pause guest cleanly.
            return EXIT_FAULT_PAUSED;
        }
    };

    if iss.isv {
        if emulate_mmio_single(
            ctx,
            frame,
            spec,
            ipa,
            iss.is_write,
            iss.width,
            iss.sign_extend,
            iss.sf64,
            iss.srt,
            cpu_id,
        ) {
            frame.elr_el2 = frame.elr_el2.wrapping_add(4);
            return 0;
        }
        return EXIT_FAULT_PAUSED;
    }

    // ISV == 0 fallback: fetch guest instruction and decode load/store opcode.
    let Some(insn_pa) = guest_va_to_pa(ctx, frame.elr_el2) else {
        return EXIT_FAULT_PAUSED;
    };
    let Some(insn_u64) = entry::guarded_read(insn_pa, 4) else {
        return EXIT_FAULT_PAUSED;
    };
    let Some(mem_op) = decode_arm64_ldst(insn_u64 as u32) else {
        return EXIT_FAULT_PAUSED;
    };

    let ok = match mem_op {
        Arm64MemOp::Single { is_write, width, sign_extend, sf64, rt, writeback } => {
            let done = emulate_mmio_single(ctx, frame, spec, ipa, is_write, width, sign_extend, sf64, rt, cpu_id);
            if done {
                if let Some((rn, delta)) = writeback {
                    let base = frame.read_gpr(rn);
                    frame.write_gpr(rn, base.wrapping_add_signed(delta));
                }
            }
            done
        }
        Arm64MemOp::Pair { is_write, width, sign_extend, rt, rt2, writeback } => {
            let sf64 = width == 8 || sign_extend;
            let ok1 = emulate_mmio_single(ctx, frame, spec, ipa, is_write, width, sign_extend, sf64, rt, cpu_id);
            let ok2 = ok1
                && emulate_mmio_single(
                    ctx,
                    frame,
                    spec,
                    ipa.wrapping_add(u64::from(width)),
                    is_write,
                    width,
                    sign_extend,
                    sf64,
                    rt2,
                    cpu_id,
                );
            if ok2 {
                if let Some((rn, delta)) = writeback {
                    let base = frame.read_gpr(rn);
                    frame.write_gpr(rn, base.wrapping_add_signed(delta));
                }
            }
            ok2
        }
        Arm64MemOp::Atomic { op, width, rs, rt } => {
            let old = if spec.flags & watch_flags::RAZ_WI != 0 {
                0
            } else {
                let Some(v) = entry::guarded_read(ipa, width) else { return EXIT_FAULT_PAUSED };
                v
            };
            let arg = frame.read_gpr(rs);
            let new = match op {
                Arm64AtomicOp::Swp => arg,
                Arm64AtomicOp::Add => old.wrapping_add(arg),
                Arm64AtomicOp::Clr => old & !arg,
                Arm64AtomicOp::Eor => old ^ arg,
                Arm64AtomicOp::Set => old | arg,
            };
            let ok_w = if spec.flags & watch_flags::RAZ_WI != 0 {
                true
            } else if spec.flags & watch_flags::SHADOW_REG != 0 {
                let _g = smp::SPTM_LOCK.lock();
                ctx.shadow_write(ipa, new);
                true
            } else if spec.flags & watch_flags::NVME_RO_GUARD != 0 {
                !sptm::filter_nvme_doorbell_write(&ctx.live, ipa, width, new)
                    || entry::guarded_write(ipa, width, new)
            } else {
                entry::guarded_write(ipa, width, new)
            };
            if ok_w {
                frame.write_gpr(rt, if width == 8 { old } else { old & 0xffff_ffff });
                if spec.flags & watch_flags::TRACE != 0 {
                    emit_record(TraceRecord::Mmio {
                        ts_ticks: entry::cntpct(),
                        cpu: cpu_id as u8,
                        is_write: true,
                        width,
                        watch_id: spec.id,
                        ipa,
                        pc: frame.elr_el2,
                        val: new,
                    });
                }
            }
            ok_w
        }
    };

    if ok {
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        0
    } else {
        EXIT_FAULT_PAUSED
    }
}

/// Arms VHE EL2 physical timer (`CNTP_CVAL_EL0`) to the earlier of `p.slice_deadline` (USB poll /
/// secondary heartbeat) and this CPU's soft-emulated `KERNEL_CNTV` deadline (spec §9.5.2).
fn rearm_hv_timer_cpu(p: &PerCpu) {
    let mut target = p.slice_deadline;
    if let Some(kd) = p.kernel_cntv.deadline_arch_ticks() {
        if kd != 0 && kd < target {
            target = kd;
        }
    }
    if target == 0 {
        return;
    }
    // SAFETY: writing VHE EL2 physical timer compare value and enabling (ENABLE=1, IMASK=0).
    unsafe {
        asm!(
            "msr cntp_cval_el0, {cval}",
            "msr cntp_ctl_el0, {ctl}",
            "isb",
            cval = in(reg) target,
            ctl = in(reg) 1u64,
            options(nostack),
        );
    }
}

/// Under VHE (`E2H=1`), EL2's own physical timer is `CNTP_CVAL_EL0` / `CNTP_CTL_EL0`.
fn check_and_clear_hv_timer() -> bool {
    let ctl: u64;
    // SAFETY: reading VHE EL2 physical timer control register at EL2.
    unsafe { asm!("mrs {}, cntp_ctl_el0", out(reg) ctl, options(nomem, nostack, preserves_flags)) };
    if (ctl & 0b101) == 0b101 {
        // SAFETY: mask/disable EL2 physical timer until re-armed.
        unsafe { asm!("msr cntp_ctl_el0, {}", "isb", in(reg) 0b10u64, options(nostack)) };
        return true;
    }
    false
}

/// Starts one guest execution slice of `us` microseconds on `cpu_id`: resumes guest `PMCR0`
/// counters, arms `CNTP_CVAL_EL0` for `min(slice, kernel_cntv)`, and synchronizes `HCR_EL2.VF`.
pub fn begin_guest_slice_us_cpu(cpu_id: usize, us: u64) {
    let ticks = (entry::cntfrq().saturating_mul(us)) / 1_000_000;
    // SAFETY: executing on core `cpu_id`, exclusive owner of `PER_CPU[cpu_id]`.
    let p = unsafe { smp::pcpu_mut(cpu_id) };
    p.slice_deadline = entry::cntpct().saturating_add(ticks.max(1000));
    resume_pmcr0_for_guest(p);
    rearm_hv_timer_cpu(p);
    sync_guest_vfiq_cpu(cpu_id);
}

/// Ends one guest execution slice on `cpu_id`: disarms EL2's timer and pauses guest `PMCR0`.
pub fn end_guest_slice_cpu(cpu_id: usize) {
    // SAFETY: disables VHE EL2 physical timer on this core.
    unsafe { asm!("msr cntp_ctl_el0, {}", "isb", in(reg) 0b10u64, options(nostack)) };
    // SAFETY: executing on core `cpu_id`, exclusive owner of `PER_CPU[cpu_id]`.
    let p = unsafe { smp::pcpu_mut(cpu_id) };
    pause_pmcr0_for_host(p);
}

/// Synchronizes Apple `VM_TMR_FIQ_ENA_EL2` (`S3_5_C15_C1_3`) and `HCR_EL2.VF` (bit 6) on `cpu_id`
/// prior to returning to the guest so pending guest timers, Fast IPIs, and PMU interrupts inject a
/// virtual FIQ without triggering an EL2 FIQ storm (docs/hw-specs/apple-m4-el2-gxf-sptm.md §3.3 & §9.5.2).
pub fn sync_guest_vfiq_cpu(cpu_id: usize) -> bool {
    let (cntp_ctl, cntv_ctl, mut ena, mut hcr): (u64, u64, u64, u64);
    // SAFETY: VHE guest timer aliases and Apple VM_TMR_FIQ_ENA_EL2 at EL2.
    unsafe {
        asm!(
            "mrs {p}, S3_5_C14_C2_1",   // CNTP_CTL_EL02
            "mrs {v}, S3_5_C14_C3_1",   // CNTV_CTL_EL02
            "mrs {e}, S3_5_C15_C1_3",   // VM_TMR_FIQ_ENA_EL2
            "mrs {h}, hcr_el2",
            p = out(reg) cntp_ctl,
            v = out(reg) cntv_ctl,
            e = out(reg) ena,
            h = out(reg) hcr,
            options(nomem, nostack, preserves_flags),
        );
    }
    let p = smp::pcpu_ref(cpu_id);
    let kcntv_pend = p.kernel_cntv.is_pending();
    let p_pend = (cntp_ctl & 0b111) == 0b101;
    let v_pend = (cntv_ctl & 0b111) == 0b101;
    if p_pend { ena &= !(1 << 1); } else { ena |= 1 << 1; }
    if v_pend { ena &= !(1 << 0); } else { ena |= 1 << 0; }
    let fiq_pending = p_pend
        || v_pend
        || kcntv_pend
        || p.ipi_pending.load(Ordering::Acquire)
        || p.pmc_pending
        || p.upmc_pending;
    if fiq_pending { hcr |= 1 << 6; } else { hcr &= !(1 << 6); }
    // SAFETY: updates timer FIQ gate and HCR_EL2.VF atomically before guest eret.
    unsafe {
        asm!(
            "msr S3_5_C15_C1_3, {e}",
            "isb",
            "msr hcr_el2, {h}",
            "isb",
            e = in(reg) ena,
            h = in(reg) hcr,
            options(nostack),
        );
    }
    fiq_pending
}

/// Rescales Apple 24 MHz `KERNEL_CNTKCTL_EL1.EVNTI[7:4]` to architectural `CNTFRQ_EL0` before
/// programming `CNTKCTL_EL12` (spec §3.3.2 & §9.5.3).
fn rescale_cntkctl(val: u64) -> u64 {
    if (val & (1 << 2)) == 0 {
        return val;
    }
    let frq = entry::cntfrq();
    if frq == 0 || frq == 24_000_000 {
        return val;
    }
    let evnti_24 = (val >> 4) & 0xf;
    let period_24 = 1u128 << (evnti_24 + 1);
    let target_ticks = (period_24 * u128::from(frq) + 12_000_000) / 24_000_000;
    let mut best_i = 0u64;
    let mut best_err = u128::MAX;
    for i in 0..16u64 {
        let p = 1u128 << (i + 1);
        let err = p.abs_diff(target_ticks);
        if err < best_err {
            best_err = err;
            best_i = i;
        }
    }
    (val & !(0xf << 4)) | (best_i << 4)
}

/// Checks if a trapped sysreg belongs to Bucket A hardware passthrough (`PMC*`, `PMCR*`, energy,
/// PPM telemetry, `IPI_CR`, `ACTLR_EL1`, `CNTP/V_*_EL0`, `UPMC*`, `CTRR_LOWER/UPPER`).
fn is_bucket_a_passthrough(key: u16, is_read: bool) -> bool {
    const fn k(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8) -> u16 {
        SysRegIss::key(op0, op1, crn, crm, op2)
    }
    // Check op0=3, crn=15 PMU / energy / IPI_CR / UPMC ranges + CTRR + ACTLR + arch timers.
    let op0 = (key >> 14) & 0x3;
    let op1 = (key >> 11) & 0x7;
    let crn = (key >> 7) & 0xf;
    let crm = (key >> 3) & 0xf;
    let op2 = key & 0x7;

    if op0 == 3 && crn == 15 {
        // PMCR1..4, PMESR0..1, P-core PMU 7..10, PMSR, CPC PMU ctl (`S3_1_C15_C7_2`)
        if op1 == 1 && ((op2 == 0 && matches!(crm, 1..=10 | 13)) || (crm == 7 && op2 == 2)) {
            return true;
        }
        // RO PPM telemetry (`S3_1_C15_C13_3`)
        if is_read && op1 == 1 && crm == 13 && op2 == 3 {
            return true;
        }
        // PMC0..9 and P-core PMC12..15 (`S3_2_C15_C{0..7,9,10,12..15}_0`)
        if op1 == 2 && op2 == 0 && matches!(crm, 0..=7 | 9..=10 | 12..=15) {
            return true;
        }
        // CORE_NRG_ACC_DAT / CORE_SRM_NRG_ACC_DAT
        if op1 == 7 && op2 == 1 && (crm == 1 || crm == 3) {
            return true;
        }
        // IPI_CR_EL1
        if op1 == 5 && crm == 3 && op2 == 1 {
            return true;
        }
        // Uncore PMU UPMC* (`S3_7_C15_C*_{4,5}`)
        if op1 == 7 && (op2 == 4 || op2 == 5) {
            return true;
        }
    }
    if is_read
        && (key == k(3, 0, 11, 0, 0)
            || key == k(3, 0, 11, 0, 1)
            || key == k(3, 0, 11, 1, 2)
            || key == k(3, 0, 11, 1, 3))
    {
        return true;
    }
    if key == k(3, 0, 1, 0, 1) {
        return true; // ACTLR_EL1 <-> ACTLR_EL12
    }
    if op0 == 3 && op1 == 3 && crn == 14 && (crm == 2 || crm == 3) && op2 <= 2 {
        return true; // CNTP/CNTV_*_EL0 <-> *_EL02
    }
    false
}

/// Decodes a trapped MSR/MRS/SYS from either standard `EC=0x18` ISS or Apple's `EC=0x3f, ISS=0x20`
/// `AFSR1_EL2` payload (docs/hw-specs/apple-m4-el2-gxf-sptm.md §3.1, §3.3.2 & §9.5.1–§9.5.3).
fn handle_sysreg_trap(ctx: &mut TrapContext, frame: &mut GuestFrame, sr: SysRegIss, cpu_id: usize) -> u64 {
    let key = sr.reg_key();
    // SAFETY: executing on core `cpu_id`, exclusive owner of `PER_CPU[cpu_id]`.
    let p = unsafe { smp::pcpu_mut(cpu_id) };

    // 0. Outer-Shareable TLBI passthrough (`S1_0_C8_C{1,5}_{0,1,2}`, spec §3.1 & §9.5.3 Bucket A).
    if sr.op0 == 1 && sr.op1 == 0 && sr.crn == 8 && !sr.is_read {
        let v = frame.read_gpr(sr.rt);
        let handled = match (sr.crm, sr.op2) {
            (1, 0) => {
                // SAFETY: TLBI VMALLE1OS passthrough for guest Stage-1/IOMMU coherency.
                unsafe { asm!("sys #0, c8, c1, #0, xzr", "dsb osh", "isb", options(nostack)) };
                true
            }
            (1, 1) => {
                // SAFETY: TLBI VAE1OS passthrough.
                unsafe { asm!("sys #0, c8, c1, #1, {}", "dsb osh", "isb", in(reg) v, options(nostack)) };
                true
            }
            (1, 2) => {
                // SAFETY: TLBI ASIDE1OS passthrough.
                unsafe { asm!("sys #0, c8, c1, #2, {}", "dsb osh", "isb", in(reg) v, options(nostack)) };
                true
            }
            (5, 1) => {
                // SAFETY: TLBI RVAE1OS passthrough.
                unsafe { asm!("sys #0, c8, c5, #1, {}", "dsb osh", "isb", in(reg) v, options(nostack)) };
                true
            }
            _ => false,
        };
        if handled {
            frame.elr_el2 = frame.elr_el2.wrapping_add(4);
            return 0;
        }
    }

    // 1. Apple 24 MHz counters (`KERNEL_CNTVCT_EL0` `S3_4_C15_C11_7` & `CNTVCT_ALIAS_EL0` `S3_4_C15_C10_6`).
    //    CRITICAL (§9.5.1): NEVER RAZ `S3_4_C15_C11_7` or XNU panics with 'Non-monotonic time'!
    if key == SysRegIss::key(3, 4, 15, 11, 7) {
        if sr.is_read {
            frame.write_gpr(sr.rt, KernelCntvState::read_hw_kernel_cntvct());
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }
    if key == SysRegIss::key(3, 4, 15, 10, 6) {
        if sr.is_read {
            frame.write_gpr(sr.rt, KernelCntvState::read_hw_24mhz());
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }

    // 2. `PMCR0` (`S3_1_C15_C0_0`): real HW passthrough + shadowed `IMODE`/`IACT` (spec §9.5.1).
    if key == PMCR0_KEY {
        if sr.is_read {
            frame.write_gpr(sr.rt, handle_pmcr0_read_cpu(cpu_id));
        } else {
            handle_pmcr0_write_cpu(cpu_id, frame.read_gpr(sr.rt));
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }

    // 3. Locked-M4 Apple 24 MHz `KERNEL_CNTV` timer emulation (§3.3.2 & §9.5.2).
    if key == SysRegIss::key(3, 1, 15, 0, 5) {
        // KERNEL_CNTV_CTL_EL0
        p.kernel_cntv.ensure_seeded();
        if sr.is_read {
            let mut v = p.kernel_cntv.ctl & 3;
            if (v & 1) != 0 && KernelCntvState::read_hw_24mhz() >= p.kernel_cntv.cval {
                v |= 4; // ISTATUS
            }
            frame.write_gpr(sr.rt, v);
        } else {
            p.kernel_cntv.ctl = frame.read_gpr(sr.rt) & 3;
            rearm_hv_timer_cpu(p);
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }
    if key == SysRegIss::key(3, 1, 15, 15, 4) {
        // KERNEL_CNTV_TVAL_EL0
        p.kernel_cntv.ensure_seeded();
        let now = KernelCntvState::read_hw_24mhz();
        if sr.is_read {
            let diff = p.kernel_cntv.cval.wrapping_sub(now) as i64;
            frame.write_gpr(sr.rt, (diff as i32) as i64 as u64);
        } else {
            let tval = (frame.read_gpr(sr.rt) as u32 as i32) as i64;
            p.kernel_cntv.cval = now.wrapping_add_signed(tval);
            rearm_hv_timer_cpu(p);
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }
    if key == SysRegIss::key(3, 4, 15, 9, 6) {
        // KERNEL_CNTKCTL_EL1: shadow + rescale EVNTI to CNTFRQ_EL0 into CNTKCTL_EL12
        if sr.is_read {
            frame.write_gpr(sr.rt, p.kernel_cntkctl);
        } else {
            let v = frame.read_gpr(sr.rt);
            p.kernel_cntkctl = v;
            let scaled = rescale_cntkctl(v);
            // SAFETY: mirroring rescaled event-stream config into guest CNTKCTL_EL12 (`S3_5_C14_C1_0`).
            unsafe { asm!("msr S3_5_C14_C1_0, {}", "isb", in(reg) scaled, options(nostack)) };
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }

    // 4. Cross-cluster Fast IPI virtualization (`IPI_RR_LOCAL`, `IPI_RR_GLOBAL`, `IPI_SR`, §9.6.4).
    if key == SysRegIss::key(3, 5, 15, 0, 0) || key == SysRegIss::key(3, 5, 15, 0, 1) {
        if !sr.is_read {
            let v = frame.read_gpr(sr.rt);
            let mpidr: u64;
            // SAFETY: read-only affinity ID register.
            unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) };
            let is_global = key == SysRegIss::key(3, 5, 15, 0, 1);
            let dst_aff = if is_global {
                (v & 0xff) | ((v >> 8) & 0xff00)
            } else {
                (v & 0xff) | (mpidr & 0xff00)
            };
            if dst_aff == (mpidr & 0xffff) {
                p.ipi_pending.store(true, Ordering::Release);
            } else {
                if let Some(target_cpu) = smp::cpu_id_for_aff(&ctx.live, dst_aff) {
                    smp::pcpu_ref(target_cpu).ipi_queued.store(true, Ordering::Release);
                    // SAFETY: publish ipi_queued before triggering hardware Fast-IPI FIQ.
                    unsafe { asm!("dsb sy", options(nostack)) };
                }
                let _ = entry::guarded_msr_key(key, v);
            }
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }
    if key == IPI_SR_KEY {
        if sr.is_read {
            frame.write_gpr(sr.rt, u64::from(p.ipi_pending.load(Ordering::Acquire)));
        } else if (frame.read_gpr(sr.rt) & 1) != 0 {
            p.ipi_pending.store(false, Ordering::Release);
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }

    // 5. Bucket A hardware passthrough (`PMC0..9`, `PMCR1..4`, `PMESR*`, `PMSR`, P-core PMU,
    //    energy, PPM telemetry, `IPI_CR`, `UPMC*`, `CTRR`, `ACTLR_EL1`, `CNTP/V_*_EL0`).
    //    Falls back cleanly to coherent shadow if locked/unimplemented on this core class!
    if is_bucket_a_passthrough(key, sr.is_read) {
        if sr.is_read {
            let v = entry::guarded_mrs_key(key).unwrap_or_else(|| p.sysreg_shadow_read(key));
            frame.write_gpr(sr.rt, v);
        } else {
            let v = frame.read_gpr(sr.rt);
            if key == UPMSR_KEY && (v & 1) != 0 {
                p.upmc_pending = false;
            }
            if !entry::guarded_msr_key(key, v) {
                p.sysreg_shadow_write(key, v);
            }
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }

    // 6. Bucket B shared shadows with HVC fast paths (`SPRR`, `CLPC`, `S3_6_C15_C0_{4,5}`, `AMXIDR`).
    if key == SysRegIss::key(3, 6, 15, 2, 7) {
        // AMXIDR_EL1 (RO = 0x20, AMX v6; XNU panics on 0!)
        if sr.is_read {
            frame.write_gpr(sr.rt, 0x20);
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }
    if key == SysRegIss::key(3, 6, 15, 8, 0) {
        // GXF_STATUS_EL1 (RO = 0)
        if sr.is_read {
            frame.write_gpr(sr.rt, 0);
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }
    if key == SysRegIss::key(3, 5, 15, 10, 1) {
        // M1RACLES covert channel: RAZ/WI
        if sr.is_read {
            frame.write_gpr(sr.rt, 0);
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }
    if sptm::try_handle_shared_sysreg(frame, sr, cpu_id) {
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }

    // 7. Buckets C & D: coherent per-CPU R/W shadow for all remaining `S3_*_C15_*` / `S3_*_C11_*`
    //    (drivers perform RMW sequences on HID/AMX/GXF/CLPC/SIQ/JCTL/etc. — NEVER blindly RAZ/WI!).
    if sr.op0 == 3 && (sr.crn == 15 || sr.crn == 11) {
        let val = if sr.is_read {
            let v = p.sysreg_shadow_read(key);
            frame.write_gpr(sr.rt, v);
            v
        } else {
            let v = frame.read_gpr(sr.rt);
            p.sysreg_shadow_write(key, v);
            v
        };
        let tag = (u32::from(key) << 1) | u32::from(sr.is_read);
        let should_log = {
            let _g = smp::SPTM_LOCK.lock();
            if ctx.logged_sysregs_len < ctx.logged_sysregs.len()
                && !ctx.logged_sysregs[..ctx.logged_sysregs_len].contains(&tag)
            {
                ctx.logged_sysregs[ctx.logged_sysregs_len] = tag;
                ctx.logged_sysregs_len += 1;
                true
            } else {
                false
            }
        };
        if should_log {
            hv_log!(
                "[hv] IMPDEF cpu={} {} S3_{}_C{}_C{}_{} pc={:#x} val={:#x}",
                cpu_id,
                if sr.is_read { "MRS" } else { "MSR" },
                sr.op1,
                sr.crn,
                sr.crm,
                sr.op2,
                frame.elr_el2,
                val
            );
        }
        frame.elr_el2 = frame.elr_el2.wrapping_add(4);
        return 0;
    }

    EXIT_FAULT_PAUSED
}

/// Lower-EL exception dispatcher called directly from `hv_lower_common` in `entry.rs`.
/// Returns `0` to immediately `eret` back into the guest, or non-zero `EXIT_*` to yield to the
/// EL2 host/secondary loop.
#[no_mangle]
pub extern "C" fn hv_guest_trap(frame_ptr: *mut GuestFrame, kind: u64, cpu_id: u64) -> u64 {
    let cpu = (cpu_id as usize).min(MAX_CPUS - 1);
    // SAFETY: `frame_ptr` points to this core's exclusive GuestFrame saved by `hv_lower_common`.
    let frame = unsafe { &mut *frame_ptr };
    // SAFETY: shared `TRAP_CTX` has immutable Stage-2/watch/live fields during guest run; mutable
    // shared fields (`vuart`, `shadows`, `logged_sysregs`, `dabt_count`) are serialized by `SPTM_LOCK`.
    let ctx = unsafe { &mut *TRAP_CTX.get() };
    // SAFETY: executing on core `cpu`, exclusive owner of `PER_CPU[cpu]`.
    let p = unsafe { smp::pcpu_mut(cpu) };

    if kind == 1 || kind == 2 {
        // IRQ (1) or FIQ (2): drain ALL four physical FIQ sources so none can storm EL2 (§3.3.3).
        let _ = check_and_clear_hv_timer();
        if let Some(pmcr0) = entry::guarded_mrs_key(PMCR0_KEY) {
            if (pmcr0 & (PMCR0_IMODE_MASK | PMCR0_IACT)) == (PMCR0_IMODE_FIQ | PMCR0_IACT) {
                p.pmc_saved_imode = pmcr0 & PMCR0_IMODE_MASK;
                p.pmc_pending = true;
                let _ = entry::guarded_msr_key(PMCR0_KEY, pmcr0 & !(PMCR0_IMODE_MASK | PMCR0_IACT));
            }
        }
        if let (Some(upmcr0), Some(upmsr)) = (
            entry::guarded_mrs_key(UPMCR0_KEY),
            entry::guarded_mrs_key(UPMSR_KEY),
        ) {
            if ((upmcr0 >> 16) & 7) == 4 && (upmsr & 1) != 0 {
                let _ = entry::guarded_msr_key(UPMCR0_KEY, upmcr0 & !(7u64 << 16));
                p.upmc_pending = true;
            }
        }
        if let Some(ipi_sr) = entry::guarded_mrs_key(IPI_SR_KEY) {
            if (ipi_sr & 1) != 0 {
                if p.ipi_queued.swap(false, Ordering::AcqRel) {
                    p.ipi_pending.store(true, Ordering::Release);
                }
                let _ = entry::guarded_msr_key(IPI_SR_KEY, 1);
            }
        }
        let vfiq = sync_guest_vfiq_cpu(cpu);
        // Fast path: if an early `KERNEL_CNTV`/PMU/IPI/guest-timer FIQ fired BEFORE our slice
        // deadline, inject the virtual FIQ straight back into the guest immediately!
        if entry::cntpct() < p.slice_deadline && vfiq {
            rearm_hv_timer_cpu(p);
            return 0;
        }
        return EXIT_YIELD_POLL;
    }
    if kind == 3 {
        // SError from guest -> pause and report cleanly.
        {
            let _g = smp::SPTM_LOCK.lock();
            ctx.last_pc = frame.elr_el2;
            ctx.last_esr = frame.esr_el2;
            ctx.last_far = frame.far_el2;
            ctx.last_hpfar = frame.hpfar_el2;
        }
        emit_record(TraceRecord::GuestEvent {
            ts_ticks: entry::cntpct(),
            cpu: cpu as u8,
            kind: 3,
            pc: frame.elr_el2,
            esr: frame.esr_el2,
            far: frame.far_el2,
            hpfar: frame.hpfar_el2,
        });
        return EXIT_FAULT_PAUSED;
    }

    let rc = match decode_esr_el2(frame.esr_el2) {
        EsrEl2::DataAbortLowerEl(iss) => handle_data_abort(ctx, frame, iss, cpu),
        EsrEl2::SysReg(sr) => handle_sysreg_trap(ctx, frame, sr, cpu),
        EsrEl2::Other { ec: 0x3f, iss: 0x20 } => {
            // Apple IMPDEF MSR/MRS trap quirk: real ISS sits in AFSR1_EL2!
            let afsr = frame.afsr1_el2 as u32;
            let sr = SysRegIss {
                op0: ((afsr >> 20) & 0x3) as u8,
                op2: ((afsr >> 17) & 0x7) as u8,
                op1: ((afsr >> 14) & 0x7) as u8,
                crn: ((afsr >> 10) & 0xf) as u8,
                rt: ((afsr >> 5) & 0x1f) as u8,
                crm: ((afsr >> 1) & 0xf) as u8,
                is_read: (afsr & 1) != 0,
            };
            handle_sysreg_trap(ctx, frame, sr, cpu)
        }
        EsrEl2::WfiWfe { .. } => {
            frame.elr_el2 = frame.elr_el2.wrapping_add(4);
            if sync_guest_vfiq_cpu(cpu) {
                0
            } else {
                EXIT_YIELD_POLL
            }
        }
        EsrEl2::Hvc64 { imm16 } => {
            // Hardware already advanced ELR_EL2 by +4 on HVC (EC=0x16)!
            sptm::handle_hvc(&ctx.live, frame, imm16, cpu)
        }
        _ => EXIT_FAULT_PAUSED,
    };

    if rc == EXIT_FAULT_PAUSED {
        {
            let _g = smp::SPTM_LOCK.lock();
            ctx.last_pc = frame.elr_el2;
            ctx.last_esr = frame.esr_el2;
            ctx.last_far = frame.far_el2;
            ctx.last_hpfar = frame.hpfar_el2;
        }
        emit_record(TraceRecord::GuestEvent {
            ts_ticks: entry::cntpct(),
            cpu: cpu as u8,
            kind: ((frame.esr_el2 >> 26) & 0x3f) as u8,
            pc: frame.elr_el2,
            esr: frame.esr_el2,
            far: frame.far_el2,
            hpfar: frame.hpfar_el2,
        });
    } else if rc == 0 {
        let _ = sync_guest_vfiq_cpu(cpu);
    }
    rc
}
