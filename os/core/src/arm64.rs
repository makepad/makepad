#![forbid(unsafe_code)]
//! ARMv8-A encodings the arm64 kernel and its offline tools share: translation-table
//! descriptors (4 KiB granule, 48-bit VA), `MAIR_EL1`/`TCR_EL1`, GICv3 affinity routing and SGI
//! encoding, generic-timer conversions, PSCI function ids, and the arm64 Linux `Image` header.
//!
//! Pure values and arithmetic only, so all of it is host-tested here; the kernel does the
//! system-register writes.

use crate::abi::{CORE_PREF_ANY, CORE_PREF_LITTLE_ONLY, CORE_PREF_PREFER_BIG, SCHED_CLASS_BACKGROUND};
use crate::hal::HalError;
use crate::ota::{OtaHeader, OtaStatus, PushKind, Sha256, OTA_FLAG_DRY_RUN, OTA_FLAG_EXPECT_ACK, OTA_FLAG_SIGNED};
use core::fmt;
use core::sync::atomic::{AtomicU8, Ordering};

// --- memory attributes --------------------------------------------------------------------------

/// `MAIR_EL1` attribute indices.
pub const ATTR_DEVICE_NGNRNE: u64 = 0;
pub const ATTR_NORMAL_NC: u64 = 1;
pub const ATTR_NORMAL_WB: u64 = 2;
pub const ATTR_DEVICE_NGNRE: u64 = 3;
/// attr0 Device-nGnRnE (0x00), attr1 Normal non-cacheable (0x44), attr2 Normal write-back
/// write-allocate (0xFF), attr3 Device-nGnRE (0x04).
pub const MAIR_EL1_VALUE: u64 = 0x00 | (0x44 << 8) | (0xFF << 16) | (0x04 << 24);

/// `TCR_EL1` for 48-bit TTBR0 and TTBR1 spaces, 4 KiB granules, inner-shareable write-back
/// walks, and the physical address size `ips` (the `ID_AA64MMFR0_EL1.PARange` field).
pub const fn tcr_el1(ips: u64) -> u64 {
    let t0sz = 16;
    let t1sz = 16 << 16;
    let irgn0 = 1 << 8;
    let orgn0 = 1 << 10;
    let sh0 = 3 << 12;
    let tg0_4k = 0 << 14;
    let irgn1 = 1 << 24;
    let orgn1 = 1 << 26;
    let sh1 = 3 << 28;
    let tg1_4k = 2 << 30;
    t0sz | irgn0 | orgn0 | sh0 | tg0_4k | t1sz | irgn1 | orgn1 | sh1 | tg1_4k | ((ips & 7) << 32)
}

/// `SCTLR_EL1` with the MMU, both caches and SP alignment checks on (plus its RES1 bits).
pub const SCTLR_EL1_MMU_ON: u64 = 0x30D0_0800 | (1 << 0) | (1 << 2) | (1 << 3) | (1 << 12);
/// `SCTLR_EL1` with the MMU and caches off: the state the boot code leaves EL1 in.
pub const SCTLR_EL1_MMU_OFF: u64 = 0x30D0_0800;

// --- descriptors ----------------------------------------------------------------------------------

pub const PAGE_SHIFT: u32 = 12;
pub const PAGE_SIZE: u64 = 1 << PAGE_SHIFT;
pub const BLOCK_2M: u64 = 2 << 20;
pub const BLOCK_1G: u64 = 1 << 30;
pub const DESC_VALID: u64 = 1 << 0;
/// Table (levels 0..2) or page (level 3).
pub const DESC_TABLE_OR_PAGE: u64 = 1 << 1;
pub const DESC_ATTR_SHIFT: u32 = 2;
/// AP[2]: read-only.
pub const DESC_AP_RO: u64 = 1 << 7;
/// AP[1]: EL0 may access. Never set: the JIT image runs at EL1 with the kernel.
pub const DESC_AP_EL0: u64 = 1 << 6;
pub const DESC_SH_INNER: u64 = 3 << 8;
pub const DESC_SH_OUTER: u64 = 2 << 8;
pub const DESC_AF: u64 = 1 << 10;
pub const DESC_NG: u64 = 1 << 11;
pub const DESC_PXN: u64 = 1 << 53;
pub const DESC_UXN: u64 = 1 << 54;
pub const DESC_ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;
/// Software bit: the frame behind this entry belongs to the mapping and is freed with it.
pub const DESC_SW_OWNED: u64 = 1 << 55;

/// What a mapping is for. Each kind fixes cacheability, access and execute permission, so W^X
/// holds by construction: no kind is both writable and executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PteFlags {
    /// Kernel code.
    KernelRx,
    /// Kernel constants.
    KernelRo,
    /// Kernel data, heap, stacks, the direct map.
    KernelRw,
    /// Device registers: Device-nGnRnE, never executable.
    DeviceMmio,
    /// Memory a non-coherent DMA master shares with the CPU (RK3399 PCIe, SDMMC, GMAC):
    /// Normal non-cacheable, so neither side needs cache maintenance.
    NormalNcDma,
    /// JIT code, read+execute view.
    JitRx,
    /// JIT code, read+write alias (never executable).
    JitRw,
}

impl PteFlags {
    /// The lower and upper attribute bits of a block or page descriptor.
    pub const fn attrs(self) -> u64 {
        let wb = (ATTR_NORMAL_WB << DESC_ATTR_SHIFT) | DESC_SH_INNER | DESC_AF;
        match self {
            Self::KernelRx | Self::JitRx => wb | DESC_AP_RO | DESC_UXN,
            Self::KernelRo => wb | DESC_AP_RO | DESC_UXN | DESC_PXN,
            Self::KernelRw | Self::JitRw => wb | DESC_UXN | DESC_PXN,
            Self::DeviceMmio => (ATTR_DEVICE_NGNRNE << DESC_ATTR_SHIFT) | DESC_AF | DESC_UXN | DESC_PXN,
            Self::NormalNcDma => (ATTR_NORMAL_NC << DESC_ATTR_SHIFT) | DESC_SH_OUTER | DESC_AF | DESC_UXN | DESC_PXN,
        }
    }
    pub const fn writable(self) -> bool {
        matches!(self, Self::KernelRw | Self::JitRw | Self::DeviceMmio | Self::NormalNcDma)
    }
    pub const fn executable(self) -> bool {
        matches!(self, Self::KernelRx | Self::JitRx)
    }
}

pub const fn table_desc(next_table_pa: u64) -> u64 {
    (next_table_pa & DESC_ADDR_MASK) | DESC_TABLE_OR_PAGE | DESC_VALID
}
pub const fn page_desc(pa: u64, flags: PteFlags) -> u64 {
    (pa & DESC_ADDR_MASK) | flags.attrs() | DESC_TABLE_OR_PAGE | DESC_VALID
}
/// A level-1 (1 GiB) or level-2 (2 MiB) block.
pub const fn block_desc(pa: u64, flags: PteFlags) -> u64 {
    (pa & DESC_ADDR_MASK) | flags.attrs() | DESC_VALID
}
pub const fn desc_pa(desc: u64) -> u64 {
    desc & DESC_ADDR_MASK
}
pub const fn desc_is_valid(desc: u64) -> bool {
    desc & DESC_VALID != 0
}
/// Writable at EL1 and executable at EL1: what W^X forbids.
pub const fn desc_is_wx(desc: u64) -> bool {
    desc_is_valid(desc) && desc & DESC_AP_RO == 0 && desc & DESC_PXN == 0
}
/// The MAIR index a descriptor uses.
pub const fn desc_attr_index(desc: u64) -> u64 {
    (desc >> DESC_ATTR_SHIFT) & 7
}
/// The table index of `va` at `level` (0..=3).
pub const fn va_index(va: u64, level: u32) -> usize {
    ((va >> (39 - 9 * level)) & 511) as usize
}
/// TTBR1 holds `va` (bits 63:48 all ones); TTBR0 holds it when they are all zeros.
pub const fn va_is_high(va: u64) -> bool {
    va >> 48 == 0xFFFF
}
pub const fn va_is_canonical(va: u64) -> bool {
    va >> 48 == 0xFFFF || va >> 48 == 0
}
/// `TLBI VAAE1IS` takes VA[55:12] even for a 16 KiB granule. Keep TTL[47:44]
/// zero so high-half addresses never specify a translation level or granule.
pub const fn tlbi_operand(va: u64) -> u64 {
    (va >> 12) & 0x0000_0FFF_FFFF_FFFF
}

/// Live translation tables (4 KiB granule, 512 entries) as `prune_empty_tables` walks them.
pub trait PruneTables {
    /// Entry `slot` of the table at `table`.
    fn entry(&self, table: u64, slot: usize) -> u64;
    /// Zeroes entry `slot` of the table at `table`.
    fn clear(&mut self, table: u64, slot: usize);
}

/// Detaches every all-zero lower-half table under `root` (level 0) whose span overlaps
/// `[start, end)`, children before their parents, and hands each to `on_detached` with the
/// first address it served. Blocks, pages and retained `PROT_NONE` leaves are entries, never
/// tables; the root and any table `keep` names (tables inside the kernel image) stay.
///
/// Nothing is freed and no TLB is touched: a core may still hold a detached table in its walk
/// cache, so the caller invalidates that address on every core and only then frees the frame.
///
/// Cost: one 512-entry scan per table the range reaches; absent subtrees are skipped.
pub fn prune_empty_tables<T: PruneTables>(tables: &mut T, root: u64, start: u64, end: u64,
    keep: impl Fn(u64) -> bool, mut on_detached: impl FnMut(u64, u64)) {
    let end = end.min(1 << 48);
    if start < end {
        prune_level(tables, root, 0, 0, start, end, &keep, &mut on_detached);
    }
}

/// Prunes below `table` (level 0 = root .. 3 = pages, serving addresses from `base`) and tells
/// whether `table` itself is now empty.
fn prune_level<T: PruneTables>(tables: &mut T, table: u64, level: u32, base: u64, start: u64, end: u64,
    keep: &dyn Fn(u64) -> bool, on_detached: &mut dyn FnMut(u64, u64)) -> bool {
    if level < 3 {
        let span = 1u64 << (39 - 9 * level);
        let first = (start.saturating_sub(base) / span) as usize;
        let last = (((end - 1 - base) / span) as usize).min(511);
        for slot in first..=last {
            let d = tables.entry(table, slot);
            if d & (DESC_VALID | DESC_TABLE_OR_PAGE) != DESC_VALID | DESC_TABLE_OR_PAGE {
                continue;
            }
            let child = desc_pa(d);
            let at = base + slot as u64 * span;
            if prune_level(tables, child, level + 1, at, start, end, keep, on_detached) && !keep(child) {
                tables.clear(table, slot);
                on_detached(child, at);
            }
        }
    }
    level > 0 && (0..512).all(|slot| tables.entry(table, slot) == 0)
}

// --- GICv3 ----------------------------------------------------------------------------------------

/// `Aff3.Aff2.Aff1.Aff0` of an MPIDR packed as `GICR_TYPER[63:32]` holds it.
pub const fn mpidr_affinity(mpidr: u64) -> u32 {
    (((mpidr >> 32) & 0xFF) << 24 | (mpidr & 0xFF_FFFF)) as u32
}
/// The redistributor whose `GICR_TYPER` is `typer` serves the core `mpidr`.
pub const fn gicr_typer_matches(typer: u64, mpidr: u64) -> bool {
    (typer >> 32) as u32 == mpidr_affinity(mpidr)
}
pub const GICR_TYPER_LAST: u64 = 1 << 4;
pub const GICR_TYPER_VLPIS: u64 = 1 << 1;
/// Redistributor stride: two 64 KiB frames, four with virtual LPIs (GICv4).
pub const fn gicr_stride(typer: u64) -> u64 {
    if typer & GICR_TYPER_VLPIS != 0 {
        0x4_0000
    } else {
        0x2_0000
    }
}
/// `GICD_IROUTER<n>` routing an SPI to the core `mpidr` (Aff3 at 39:32, Aff2.Aff1.Aff0 at 23:0).
pub const fn gicd_irouter(mpidr: u64) -> u64 {
    (mpidr & 0xFF_0000_0000) | (mpidr & 0xFF_FFFF)
}
/// `ICC_SGI1R_EL1` sending SGI `intid` (0..=15) to the one core `mpidr`: Aff3 at 55:48, Aff2
/// at 39:32, Aff1 at 23:16, a one-bit target list for Aff0 (0..=15) at 15:0. On the RK3399 the
/// A72 cores are Aff1 = 1, so a flat target list without Aff1 would hit the wrong cluster.
pub const fn icc_sgi1r(mpidr: u64, intid: u8) -> Option<u64> {
    let aff0 = mpidr & 0xFF;
    if aff0 > 15 || intid > 15 {
        return None;
    }
    let aff1 = (mpidr >> 8) & 0xFF;
    let aff2 = (mpidr >> 16) & 0xFF;
    let aff3 = (mpidr >> 32) & 0xFF;
    Some((aff3 << 48) | (aff2 << 32) | ((intid as u64) << 24) | (aff1 << 16) | (1 << aff0))
}
/// The interrupt id of private peripheral interrupt `n`.
pub const fn ppi_intid(n: u32) -> u32 {
    16 + n
}
/// The non-secure EL1 physical timer (`CNTP`): PPI 14, interrupt id 30.
pub const TIMER_PPI_INTID: u32 = 30;

// --- generic timer --------------------------------------------------------------------------------

pub const fn ticks_to_ns(ticks: u64, hz: u64) -> u64 {
    if hz == 0 {
        return 0;
    }
    ((ticks as u128 * 1_000_000_000) / hz as u128) as u64
}
pub const fn ns_to_ticks(ns: u64, hz: u64) -> u64 {
    ((ns as u128 * hz as u128).div_ceil(1_000_000_000)) as u64
}

pub use crate::timer::{next_timer_interval_ns, DEFAULT_TICK_NS, MIN_ONESHOT_NS};

/// A nonzero positive interval for the signed 32-bit `CNTP_TVAL_EL0` down-counter.
const fn cntp_tval(ticks: u128) -> u32 {
    if ticks == 0 { 1 } else if ticks > i32::MAX as u128 { i32::MAX as u32 } else { ticks as u32 }
}
pub const fn ns_tval(ns: u64, hz: u64) -> u32 {
    cntp_tval((ns as u128 * hz as u128).div_ceil(1_000_000_000))
}
/// The `CNTP_TVAL_EL0` count for a tick of `ms`.
pub const fn tick_tval(ms: u64, hz: u64) -> u32 {
    cntp_tval((ms as u128 * hz as u128).div_ceil(1_000))
}

// --- PSCI -----------------------------------------------------------------------------------------

pub const PSCI_VERSION: u32 = 0x8400_0000;
pub const PSCI_CPU_OFF: u32 = 0x8400_0002;
pub const PSCI_CPU_ON_64: u32 = 0xC400_0003;
pub const PSCI_AFFINITY_INFO_64: u32 = 0xC400_0004;
pub const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;
pub const PSCI_SYSTEM_RESET: u32 = 0x8400_0009;
pub const PSCI_FEATURES: u32 = 0x8400_000A;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PsciError {
    NotSupported,
    InvalidParams,
    Denied,
    AlreadyOn,
    OnPending,
    InternalFailure,
    NotPresent,
    Disabled,
    InvalidAddress,
    Unknown(i64),
}

pub const fn psci_result(ret: i64) -> Result<u64, PsciError> {
    match ret {
        r if r >= 0 => Ok(r as u64),
        -1 => Err(PsciError::NotSupported),
        -2 => Err(PsciError::InvalidParams),
        -3 => Err(PsciError::Denied),
        -4 => Err(PsciError::AlreadyOn),
        -5 => Err(PsciError::OnPending),
        -6 => Err(PsciError::InternalFailure),
        -7 => Err(PsciError::NotPresent),
        -8 => Err(PsciError::Disabled),
        -9 => Err(PsciError::InvalidAddress),
        r => Err(PsciError::Unknown(r)),
    }
}

/// `(major, minor)` of a `PSCI_VERSION` result.
pub const fn psci_version(v: u64) -> (u16, u16) {
    ((v >> 16) as u16, v as u16)
}

/// The core an unpinned thread is queued on, from each eligible OS core's `(index, load, big)`:
/// the least loaded; on a tie a big core; then any core but core 0. Core 0 runs the maintenance
/// responder (Ethernet OTA and the watchdog), so a worker never queues ahead of it there while a
/// sibling idles. `None` when no core is eligible.
pub fn pick_os_core(cores: impl IntoIterator<Item = (usize, usize, bool)>) -> Option<usize> {
    cores.into_iter().min_by_key(|&(c, load, big)| (load, !big, c == 0)).map(|(c, _, _)| c)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreSnap {
    pub index: usize,
    pub big: bool,
    pub runnable: usize,
    pub top_prio: u8,
    pub higher_or_eq_load: usize,
}

pub fn pick_os_core_v2(cores: impl IntoIterator<Item = CoreSnap>, prio: u8, pref: u8) -> Option<usize> {
    use core::cmp::Reverse;
    let cores = cores.into_iter();
    let load_key = |c: &CoreSnap| (c.index == 0, c.higher_or_eq_load, !c.big, c.runnable, c.index);
    let best = if pref == CORE_PREF_LITTLE_ONLY as u8 {
        cores.filter(|c| !c.big).min_by_key(|c| (c.index == 0, c.higher_or_eq_load, c.runnable, c.index))
    } else if pref == CORE_PREF_PREFER_BIG as u8 {
        cores.min_by_key(|c| {
            let available_big = c.big && c.higher_or_eq_load == 0;
            if available_big {
                (false, Reverse(c.top_prio), (c.index == 0, 0, false, c.runnable, c.index))
            } else {
                (true, Reverse(0), load_key(c))
            }
        })
    } else if prio >= SCHED_CLASS_BACKGROUND as u8 {
        cores.min_by_key(|c| (c.index == 0, c.big, c.higher_or_eq_load, c.runnable, c.index))
    } else {
        cores.min_by_key(load_key)
    };
    best.map(|c| c.index)
}

/// Promote waiting runnable threads by one priority class per 16 ms (four ticks).
/// IDLE reaches UI priority after 64 ms and BACKGROUND after 48 ms.
pub const AGING_STEP_NS: u64 = 16_000_000;

pub const fn effective_prio(base_prio: u8, waited_ns: u64) -> u8 {
    let boost = waited_ns / AGING_STEP_NS;
    if boost >= base_prio as u64 { 0 } else { base_prio - boost as u8 }
}

/// Whether a thread that became ready ends the slice of the one running on its core. A wait that
/// came due (`timed`) also does so among equals: a sleeper is never a slice late for its time.
pub const fn ready_preempts(running_prio: u8, prio: u8, timed: bool) -> bool {
    prio < running_prio || (timed && prio == running_prio)
}

/// One voluntary yield lets a peer run once, even a lower-priority lock
/// holder. The concession belongs to this CPU's next selection only.
pub fn pick_ready_thread(yielded: &mut Option<u64>, ready: impl Iterator<Item = (u64, u8)>) -> Option<usize> {
    let defer = yielded.take();
    ready.enumerate().min_by_key(|&(_, (id, prio))| (defer == Some(id), prio)).map(|(pos, _)| pos)
}

/// A foreground worker that spilled to a little core can return to an idle
/// performance core after a full slice. Only an explicit preference preempts.
pub fn should_promote_to_big(cores: impl Iterator<Item = CoreSnap>, prio: u8, pref: u8, used_slice: bool) -> bool {
    let mut big = cores.filter(|c| c.big);
    if pref == CORE_PREF_PREFER_BIG as u8 {
        big.any(|c| c.top_prio > prio)
    } else {
        used_slice && pref == CORE_PREF_ANY as u8 && prio < SCHED_CLASS_BACKGROUND as u8
            && big.any(|c| c.index != 0 && c.runnable == 0)
    }
}

const fn prefers_big(prio: u8, pref: u8) -> bool {
    pref == CORE_PREF_PREFER_BIG as u8 || (pref == CORE_PREF_ANY as u8 && prio < SCHED_CLASS_BACKGROUND as u8)
}

/// A fully idle nonboot CPU in the preferred cluster already has the
/// best possible load. Break such ties with the last CPU for locality.
pub const fn reuse_idle_cpu(index: usize, big: bool, prio: u8, pref: u8) -> bool {
    index != 0 && big == prefers_big(prio, pref)
}

/// Protect a single foreground dispatch to a performance core. Count only
/// equal-or-higher priority competitors for an explicit big-core preference.
pub const fn may_steal_to_core(thief_big: bool, donor_big: bool, donor_load: usize,
                              cand_prio: u8, cand_pref: u8) -> bool {
    let prefers_big = prefers_big(cand_prio, cand_pref);
    if thief_big {
        prefers_big
    } else {
        !(donor_big && prefers_big && donor_load < 2)
    }
}

/// Where a thread may be switched out at the end of a PAL call or at a safe point in the kernel.
/// A refusal leaves the request pending for the next of these, or for the busy core's tick.
#[derive(Clone, Copy, Debug)]
pub struct SwitchPoint {
    /// The core runs a thread, not its dispatcher.
    pub thread: bool,
    pub rt: bool,
    /// Nested `defer_preemption` guards.
    pub preempt_off: u32,
    /// Sleeping mutexes the thread holds: others would wait for it to be scheduled again.
    pub held_mutexes: u64,
    /// The caller ran with the scheduler's interrupts unmasked.
    pub irqs_on: bool,
}

impl SwitchPoint {
    pub const fn may_switch(self) -> bool {
        self.thread && !self.rt && self.preempt_off == 0 && self.held_mutexes == 0 && self.irqs_on
    }
}

/// `SPSR.M[0]`: the handler stack pointer (`SP_ELx`) instead of the thread's `SP_EL0`.
const SPSR_HANDLER_SP: u64 = 1;

/// The PAL veneer's last instructions, `tail`, only drop back to the caller's stack and return to
/// it. An interrupt there ends them in its own frame, which then is one of the caller's code:
/// `(elr, spsr)`. `None` anywhere else.
pub fn finish_pal_tail(elr: u64, spsr: u64, lr: u64, tail: core::ops::Range<u64>) -> Option<(u64, u64)> {
    (tail.contains(&elr) && lr >> 48 == 0).then_some((lr, spsr & !SPSR_HANDLER_SP))
}

/// How far a lendable core is in the hands of Hard-RT, whatever job it is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RtPhase {
    /// OS threads may run here.
    OsJit = 0,
    /// Promised to a job. OS threads are leaving and none comes.
    Draining = 1,
    /// The core itself found its last OS thread gone.
    Reserved = 2,
    Running = 3,
    /// The job is off the core and its stack.
    Quiesced = 4,
    /// The core is putting its OS state back.
    Rejoin = 5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainRefusal {
    /// Core 0 keeps the machine's own services.
    BootCore,
    /// Already on its way to or from a job.
    Busy,
    /// A thread that may run nowhere else lives here.
    PinnedThread,
}

/// One core's [`RtPhase`]. Changes are made under the scheduler's lock: the drain by whoever
/// admits the job, every later step by the core itself. Reads need no lock.
pub struct RtCore(AtomicU8);

impl RtCore {
    pub const fn new() -> Self { Self(AtomicU8::new(RtPhase::OsJit as u8)) }

    pub fn phase(&self) -> RtPhase {
        match self.0.load(Ordering::Acquire) {
            0 => RtPhase::OsJit,
            1 => RtPhase::Draining,
            2 => RtPhase::Reserved,
            3 => RtPhase::Running,
            4 => RtPhase::Quiesced,
            _ => RtPhase::Rejoin,
        }
    }

    fn step(&self, from: RtPhase, to: RtPhase) -> bool {
        self.0.compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }

    /// Admission. Afterwards the caller moves the queue away and interrupts the core.
    pub fn drain(&self, core: usize, pinned_thread: bool) -> Result<(), DrainRefusal> {
        if core == 0 { return Err(DrainRefusal::BootCore); }
        if self.phase() != RtPhase::OsJit { return Err(DrainRefusal::Busy); }
        if pinned_thread { return Err(DrainRefusal::PinnedThread); }
        if self.step(RtPhase::OsJit, RtPhase::Draining) { Ok(()) } else { Err(DrainRefusal::Busy) }
    }

    /// By the drained core's dispatcher, on its own stack. `queue_empty`: nothing waits for it.
    pub fn evacuated(&self, queue_empty: bool) -> bool {
        queue_empty && self.step(RtPhase::Draining, RtPhase::Reserved)
    }

    /// The job is about to run.
    pub fn start(&self) -> bool { self.step(RtPhase::Reserved, RtPhase::Running) }

    /// The job left the core for good.
    pub fn quiesce(&self) -> bool { self.step(RtPhase::Running, RtPhase::Quiesced) }

    /// Runs `restore`, then takes OS threads again.
    pub fn rejoin(&self, restore: impl FnOnce()) -> bool {
        self.step(RtPhase::Quiesced, RtPhase::Rejoin) && {
            restore();
            self.step(RtPhase::Rejoin, RtPhase::OsJit)
        }
    }
}

impl Default for RtCore {
    fn default() -> Self { Self::new() }
}

// --- arm64 Linux `Image` header ------------------------------------------------------------------

pub const IMAGE_HEADER_LEN: usize = 64;
pub const IMAGE_MAGIC: u32 = 0x644D_5241; // "ARM\x64"
pub const IMAGE_MAGIC_OFFSET: usize = 0x38;
/// Where a MakepadOS kernel names its PAL version, in a reserved word loaders ignore.
pub const IMAGE_PAL_OFFSET: usize = 0x20;
const IMAGE_PAL_TAG: u32 = u32::from_le_bytes(*b"MPAL");

/// The header word that names PAL `version`.
pub const fn image_pal_word(version: u32) -> u64 {
    (IMAGE_PAL_TAG as u64) << 32 | version as u64
}

/// The PAL version a kernel image provides, `None` for one built before its header named it.
pub fn image_pal(image: &[u8]) -> Option<u32> {
    let word = u64::from_le_bytes(image.get(IMAGE_PAL_OFFSET..IMAGE_PAL_OFFSET + 8)?.try_into().ok()?);
    (word >> 32 == u64::from(IMAGE_PAL_TAG)).then_some(word as u32)
}

/// Little-endian, 4 KiB pages, may be placed anywhere in RAM.
pub const IMAGE_FLAGS_4K_ANYWHERE: u64 = 0xA;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageHeader {
    pub code0: u32,
    pub text_offset: u64,
    /// Bytes from the start of the image to the end of its BSS.
    pub image_size: u64,
    pub flags: u64,
}

impl ImageHeader {
    pub fn parse(bytes: &[u8]) -> Result<Self, HalError> {
        if bytes.len() < IMAGE_HEADER_LEN {
            return Err(HalError::InvalidArg);
        }
        let u64_at = |o: usize| u64::from_le_bytes(bytes[o..o + 8].try_into().unwrap_or([0; 8]));
        let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap_or([0; 4]));
        if u32_at(IMAGE_MAGIC_OFFSET) != IMAGE_MAGIC {
            return Err(HalError::Corrupt);
        }
        Ok(Self { code0: u32_at(0), text_offset: u64_at(8), image_size: u64_at(16), flags: u64_at(24) })
    }

    pub fn encode(&self) -> [u8; IMAGE_HEADER_LEN] {
        let mut h = [0u8; IMAGE_HEADER_LEN];
        h[0..4].copy_from_slice(&self.code0.to_le_bytes());
        h[8..16].copy_from_slice(&self.text_offset.to_le_bytes());
        h[16..24].copy_from_slice(&self.image_size.to_le_bytes());
        h[24..32].copy_from_slice(&self.flags.to_le_bytes());
        h[IMAGE_MAGIC_OFFSET..IMAGE_MAGIC_OFFSET + 4].copy_from_slice(&IMAGE_MAGIC.to_le_bytes());
        h
    }

    /// `code0` is an unconditional branch (`b`), as the boot protocol jumps to offset 0.
    pub const fn code0_is_branch(&self) -> bool {
        self.code0 >> 26 == 0b000101
    }

    /// The byte offset `code0` branches to.
    pub const fn branch_target(&self) -> i64 {
        let imm26 = (self.code0 & 0x03FF_FFFF) as i64;
        let signed = if imm26 & (1 << 25) != 0 { imm26 - (1 << 26) } else { imm26 };
        signed * 4
    }
}

/// The `b` instruction from offset 0 to `target` bytes on.
pub const fn branch_to(target: i64) -> u32 {
    0x1400_0000 | ((target / 4) as u32 & 0x03FF_FFFF)
}

pub use crate::ota_phrase::{canonicalize_ota_key_text, is_valid_ota_key_text, parse_ota_key, OtaKeyText};

/// Network identity and optional maintenance key supplied by the loader. Only Makepad options participate
/// in validation, so an arbitrarily long Linux command line needs no allocation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BootNetwork {
    pub ipv4: crate::abi::NetBootCfg,
    pub mac: [u8; 6],
    /// Its text: only the board that uses it derives the key.
    pub ota_key: Option<OtaKeyText>,
    pub net_timeout_ns: u64,
}

impl fmt::Debug for BootNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootNetwork")
            .field("ipv4", &self.ipv4)
            .field("net_timeout_ns", &self.net_timeout_ns)
            .field("mac", &self.mac)
            .field("ota_key", &self.ota_key)
            .finish()
    }
}

impl BootNetwork {
    pub const DEFAULT: Self = Self {
        ipv4: crate::abi::NetBootCfg { ip: crate::abi::NET_GUEST_IP, prefix: 24, ..crate::abi::NetBootCfg::ABSENT },
        mac: crate::abi::NET_GUEST_MAC,
        ota_key: None,
        net_timeout_ns: 0,
    };

    pub fn parse(args: &str) -> Option<Self> {
        Self::from_bootargs(args)
    }

    pub fn from_bootargs(args: &str) -> Option<Self> {
        let mut network = Self::DEFAULT;
        let mut words = [0; crate::abi::NetBootCfg::MAX_FILE_LEN];
        let mut len = 0;
        let mut have_mac = false;
        for token in args.split_ascii_whitespace().filter_map(|s| s.strip_prefix("mkp_")) {
            if token == "ota_key" { return None; }
            if let Some(value) = token.strip_prefix("ota_key=") {
                if network.ota_key.is_some() {
                    return None;
                }
                network.ota_key = Some(canonicalize_ota_key_text(value)?);
            } else if let Some(value) = token.strip_prefix("net_timeout=") {
                network.net_timeout_ns = if value.bytes().all(|b| b.is_ascii_digit()) {
                    value.parse::<u64>().unwrap_or(0).saturating_mul(1_000_000_000)
                } else { 0 };
            } else if let Some(value) = token.strip_prefix("mac=") {
                if have_mac || value.len() != 17 {
                    return None;
                }
                have_mac = true;
                let mut octets = value.split(':');
                for octet in &mut network.mac {
                    let part = octets.next()?;
                    if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return None;
                    }
                    *octet = u8::from_str_radix(part, 16).ok()?;
                }
                if network.mac == [0; 6] || network.mac[0] & 1 != 0 {
                    return None;
                }
            } else if token.starts_with("ip=") || token.starts_with("gw=") {
                let end = len + token.len();
                words.get_mut(len..end)?.copy_from_slice(token.as_bytes());
                *words.get_mut(end)? = b' ';
                len = end + 1;
            }
        }
        if len != 0 {
            network.ipv4 = crate::abi::NetBootCfg::parse(&words[..len])?;
        }
        Some(network)
    }
}

/// Exactly 32 bytes encoded as hexadecimal: a digest, a session or a raw key.
pub fn parse_hex32(text: &str) -> Option<[u8; 32]> {
    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes: &[u8; 64] = text.as_bytes().try_into().ok()?;
    let mut key = [0; 32];
    for (out, pair) in key.iter_mut().zip(bytes.chunks_exact(2)) {
        *out = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    Some(key)
}

/// Formats the command line directly into the console, preserving whitespace and masking
/// every occurrence, even if an option is duplicated or its value is malformed.
pub fn redact_bootargs(args: &str) -> impl fmt::Display + '_ {
    struct Redacted<'a>(&'a str);
    impl fmt::Display for Redacted<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut rest = self.0;
            while let Some((before, value)) = rest.split_once("mkp_ota_key=") {
                f.write_str(before)?;
                f.write_str("mkp_ota_key=<redacted>")?;
                let end = value.bytes().position(|b| b.is_ascii_whitespace()).unwrap_or(value.len());
                rest = &value[end..];
            }
            f.write_str(rest)
        }
    }
    Redacted(args)
}

pub fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
    let mut inner_pad = [0x36; 64];
    let mut outer_pad = [0x5c; 64];
    for i in 0..key.len() {
        inner_pad[i] ^= key[i];
        outer_pad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(&inner_pad);
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(&outer_pad);
    outer.update(&inner.finalize());
    outer.finalize()
}

/// The RK3399 maintenance profile authenticates the fixed wire prefix and the payload
/// digest. The CRC covers the finished tag and is excluded from the HMAC input.
fn ota_header_tag(key: &[u8; 32], header: &OtaHeader) -> [u8; 32] {
    const DOMAIN: &[u8] = b"MKP-OTA-HMAC-V1";
    let wire = header.to_bytes();
    let mut msg = [0; DOMAIN.len() + 20 + 32];
    msg[..DOMAIN.len()].copy_from_slice(DOMAIN);
    msg[DOMAIN.len()..DOMAIN.len() + 20].copy_from_slice(&wire[..20]);
    msg[DOMAIN.len() + 20..].copy_from_slice(&wire[24..56]);
    hmac_sha256(key, &msg)
}

pub fn sign_ota_header(key: &[u8; 32], header: &mut OtaHeader) {
    header.flags |= OTA_FLAG_SIGNED;
    let tag = ota_header_tag(key, header);
    header.signature[..32].copy_from_slice(&tag);
    header.signature[32..].fill(0);
    header.header_crc32 = header.compute_crc32();
}

pub fn verify_ota_header_hmac(key: &[u8; 32], header: &OtaHeader) -> bool {
    let tag = ota_header_tag(key, header);
    let mut difference = 0u8;
    for i in 0..32 {
        difference |= (tag[i] ^ header.signature[i]) | header.signature[i + 32];
    }
    // Keep the full reduction observable so it cannot become a first-mismatch comparison.
    (core::hint::black_box(difference) == 0) & (header.flags & OTA_FLAG_SIGNED != 0)
}

/// Authorization at both chunk admission and final dispatch. A caller must separately
/// verify the framing CRC and the SHA-256 of the bytes it will actually use.
pub fn authorize_ota_header(key: Option<&[u8; 32]>, header: &OtaHeader) -> Result<(), OtaStatus> {
    if header.flags & !(OTA_FLAG_EXPECT_ACK | OTA_FLAG_DRY_RUN | OTA_FLAG_SIGNED) != 0 {
        return Err(OtaStatus::BadSignature);
    }
    if header.flags & OTA_FLAG_SIGNED != 0 {
        return if key.is_some_and(|k| verify_ota_header_hmac(k, header)) { Ok(()) } else { Err(OtaStatus::BadSignature) };
    }
    match header.push_kind() {
        Some(PushKind::Ping) => Ok(()),
        Some(PushKind::KernelKexec) if header.flags & OTA_FLAG_DRY_RUN != 0 => Ok(()),
        Some(PushKind::KernelKexec | PushKind::Reboot | PushKind::ReadPstore | PushKind::StoreRead | PushKind::RebootStock) => Err(OtaStatus::BadSignature),
        _ => Err(OtaStatus::UnsupportedKind),
    }
}

/// Format a diagnostic into the responder's storage. Stop at the last complete UTF-8
/// character when the buffer fills, even in the middle of a thread name.
pub fn format_snapshot(buf: &mut [u8], write: impl FnOnce(&mut dyn fmt::Write) -> fmt::Result) -> usize {
    struct SliceWriter<'a> { buf: &'a mut [u8], pos: usize }
    impl fmt::Write for SliceWriter<'_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let n = s.floor_char_boundary(self.buf.len() - self.pos);
            self.buf[self.pos..self.pos + n].copy_from_slice(&s.as_bytes()[..n]);
            self.pos += n;
            if n == s.len() { Ok(()) } else { Err(fmt::Error) }
        }
    }
    let mut out = SliceWriter { buf, pos: 0 };
    let _ = write(&mut out);
    out.pos
}

/// A byte ring under the caller's lock. A short snapshot returns the newest bytes in order.
pub struct ConsoleRing<const N: usize> {
    bytes: [u8; N],
    next: usize,
    used: usize,
}

impl<const N: usize> ConsoleRing<N> {
    pub const fn new() -> Self {
        assert!(N != 0);
        Self { bytes: [0; N], next: 0, used: 0 }
    }

    pub fn append(&mut self, data: &[u8]) {
        let data = &data[data.len().saturating_sub(N)..];
        let first = data.len().min(N - self.next);
        self.bytes[self.next..self.next + first].copy_from_slice(&data[..first]);
        self.bytes[..data.len() - first].copy_from_slice(&data[first..]);
        self.next = (self.next + data.len()) % N;
        self.used = (self.used + data.len()).min(N);
    }

    pub fn snapshot(&self, out: &mut [u8]) -> usize {
        let n = self.used.min(out.len());
        let start = (self.next + N - n) % N;
        let first = n.min(N - start);
        out[..first].copy_from_slice(&self.bytes[start..start + first]);
        out[first..n].copy_from_slice(&self.bytes[..n - first]);
        n
    }
}

pub const KEXEC_SLOTS: [u64; 3] = [0x4020_0000, 0x4420_0000, 0x4820_0000];
pub const KEXEC_MAX_BYTES: usize = 32 << 20;

/// The Image may contain a BSS larger than the file. Reserve its entire footprint.
pub fn kexec_image_size(image: &[u8]) -> Option<u64> {
    let h = ImageHeader::parse(image).ok()?;
    (h.text_offset == 0
        && h.code0_is_branch()
        && (64..image.len() as i64).contains(&h.branch_target())
        && (image.len() as u64..=KEXEC_MAX_BYTES as u64).contains(&h.image_size)
        && h.flags & 1 == 0)
        .then_some(h.image_size)
}

/// Candidate slots must be covered by reserved usable RAM and disjoint from all live spans.
/// Arithmetic overflow or three conflicting occupants leaves no destination.
pub fn kexec_slot(size: u64, available: &[crate::dtb::DtbMemRegion], occupied: &[crate::dtb::DtbMemRegion]) -> Option<u64> {
    if size == 0 || size > KEXEC_MAX_BYTES as u64 {
        return None;
    }
    KEXEC_SLOTS.into_iter().find(|&pa| {
        let end = pa + size;
        available.iter().any(|r| r.base <= pa && r.base.checked_add(r.size).is_some_and(|e| end <= e))
            && occupied.iter().all(|r| r.base.checked_add(r.size).is_some_and(|e| r.size == 0 || r.base >= end || e <= pa))
    })
}

/// The stable RAM store's size by installed RAM: 256 MiB from 1 GiB, 64 MiB from 512 MiB, else
/// the smallest store. A carve-out the frame allocator never sees holds the whole size.
pub const fn ram_store_bytes(ram_bytes: u64) -> u64 {
    if ram_bytes >= 1 << 30 {
        256 << 20
    } else if ram_bytes >= 512 << 20 {
        64 << 20
    } else {
        crate::store::STORE_MIN_BLOCKS * crate::store::STORE_BLOCK_SIZE as u64
    }
}

/// The largest RAM store the kernel heap backs when no carve-out was made: one allocation of
/// 64 MiB, buddy order 14 of 4 KiB pages, inside the heap's largest order (15, 128 MiB).
pub const HEAP_RAM_STORE_MAX: u64 = 64 << 20;

/// The size of a heap-backed RAM store: [`ram_store_bytes`] capped at [`HEAP_RAM_STORE_MAX`].
pub const fn heap_ram_store_bytes(ram_bytes: u64) -> u64 {
    let size = ram_store_bytes(ram_bytes);
    if size > HEAP_RAM_STORE_MAX { HEAP_RAM_STORE_MAX } else { size }
}

/// Whether an initrd starting with `head` (its first two blocks) is a `makepad-store` image: a
/// superblock's `MKPSTR01` magic in block 0 or 1. A Linux initramfs a stock device tree still
/// names is not one, and the RAM store gets its own carve-out beside it.
pub fn initrd_is_store(head: &[u8]) -> bool {
    use crate::store::{STORE_BLOCK_SIZE, STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B};
    [STORE_SUPERBLOCK_A, STORE_SUPERBLOCK_B].iter().any(|&slot| {
        let at = slot as usize * STORE_BLOCK_SIZE;
        head.get(at..at + 8) == Some(&crate::abi::STORE_MAGIC[..])
    })
}

/// DWMAC1000 alternate descriptor size (ATDS). Ring termination belongs in RDES1/TDES0.
#[repr(C, align(32))]
pub struct GmacDesc(pub [u32; 8]);

impl GmacDesc {
    pub const OWN: u32 = 1 << 31;
    pub const BUFFER: usize = 2048;

    pub fn rx(buffer: u32, last: bool) -> Self {
        Self([Self::OWN, (u32::from(last) << 15) | Self::BUFFER as u32, buffer, 0, 0, 0, 0, 0])
    }
    pub fn tx(buffer: u32, len: usize, last: bool) -> Option<Self> {
        if !(1..=Self::BUFFER).contains(&len) {
            return None;
        }
        Some(Self([Self::OWN | (3 << 28) | (u32::from(last) << 21), len as u32, buffer, 0, 0, 0, 0, 0]))
    }
    pub fn rx_length(status: u32) -> Option<usize> {
        // With automatic CRC stripping off, the length includes the Ethernet FCS.
        let len = ((status >> 16) & 0x3fff) as usize;
        (status & (Self::OWN | (1 << 15) | (3 << 8)) == 3 << 8 && (18..=Self::BUFFER).contains(&len)).then(|| len - 4)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bootargs_net_timeout_defaults_to_zero_and_parses_seconds() {
        for (args, ns) in [("", 0), ("mkp_net_timeout=120", 120_000_000_000), ("mkp_net_timeout=0", 0),
            ("mkp_net_timeout=abc", 0), ("mkp_net_timeout=", 0), ("mkp_net_timeout=-5", 0),
            ("mkp_net_timeout=18446744073709551615", u64::MAX)] {
            assert_eq!(BootNetwork::from_bootargs(args).map(|cfg| cfg.net_timeout_ns), Some(ns), "{args}");
        }
        let header = OtaHeader::for_payload(PushKind::RebootStock, 0, 1, crate::ota::REBOOT_STOCK_PAYLOAD);
        assert_eq!(authorize_ota_header(None, &header), Err(OtaStatus::BadSignature));
    }

    use super::*;

    /// Tables keyed by frame address; `set` creates the walk to an entry as the kernel does.
    struct MockTables(std::collections::BTreeMap<u64, [u64; 512]>);

    impl MockTables {
        fn alloc(&mut self) -> u64 {
            let pa = (self.0.len() as u64 + 1) * PAGE_SIZE;
            self.0.insert(pa, [0; 512]);
            pa
        }
        /// Sets the level-`level` entry for `va` and returns the table that holds it.
        fn set(&mut self, root: u64, va: u64, level: u32, desc: u64) -> u64 {
            let mut table = root;
            for l in 0..level {
                let d = self.0[&table][va_index(va, l)];
                table = if d != 0 { desc_pa(d) } else {
                    let next = self.alloc();
                    self.0.get_mut(&table).unwrap()[va_index(va, l)] = table_desc(next);
                    next
                };
            }
            self.0.get_mut(&table).unwrap()[va_index(va, level)] = desc;
            table
        }
    }

    impl PruneTables for MockTables {
        fn entry(&self, table: u64, slot: usize) -> u64 { self.0[&table][slot] }
        fn clear(&mut self, table: u64, slot: usize) { self.0.get_mut(&table).unwrap()[slot] = 0; }
    }

    #[test]
    fn prune_empty_tables_detaches_children_first_and_keeps_live_tables() {
        const NONE: [(u64, u64); 0] = [];
        let mut t = MockTables(Default::default());
        let root = t.alloc();
        let prune = |t: &mut MockTables, start: u64, end: u64, keep: &dyn Fn(u64) -> bool| {
            let mut out = std::vec::Vec::new();
            prune_empty_tables(t, root, start, end, keep, |pa, va| out.push((pa, va)));
            out
        };
        let none = |_: u64| false;
        let (a, b) = (64u64 << 30, (64u64 << 30) + (4 << 20));
        let l3a = t.set(root, a, 3, page_desc(0x8000_0000, PteFlags::JitRw));
        let l3b = t.set(root, b, 3, page_desc(0x8000_1000, PteFlags::JitRw));
        let l1 = desc_pa(t.0[&root][0]);
        let l2 = desc_pa(t.0[&l1][va_index(a, 1)]);
        assert_eq!(prune(&mut t, 0, u64::MAX, &none), NONE, "tables that hold a page stay");
        t.set(root, a, 3, 0);
        assert_eq!(prune(&mut t, b, b + PAGE_SIZE, &none), NONE, "a range that does not reach the empty table leaves it");
        assert_eq!(prune(&mut t, a, a + PAGE_SIZE, &none), [(l3a, a)], "the empty L3 goes, its L2 still holds the other");
        t.set(root, b, 3, 0);
        assert_eq!(prune(&mut t, b, b + PAGE_SIZE, &|pa| pa == l1), [(l3b, b), (l2, a)], "children first; a kept table stays");
        assert_eq!(prune(&mut t, a, a + 1, &none), [(l1, 0)], "the kept table goes once nothing keeps it");
        assert_eq!(t.0[&root], [0; 512], "the root is never detached");
        // A block and a retained PROT_NONE leaf are entries: their tables stay.
        let c = 128u64 << 30;
        let l2c = t.set(root, c, 2, block_desc(0x4000_0000, PteFlags::KernelRw));
        let l3d = t.set(root, c + (2 << 30), 3, 0x8000_2000 | DESC_TABLE_OR_PAGE);
        assert_eq!(prune(&mut t, 0, u64::MAX, &none), NONE, "blocks and retained leaves keep their tables");
        t.set(root, c, 2, 0);
        t.set(root, c + (2 << 30), 3, 0);
        let gone = prune(&mut t, 0, u64::MAX, &none);
        assert_eq!(gone.iter().map(|&(pa, _)| pa).take(2).collect::<std::vec::Vec<_>>(), [l2c, l3d]);
        assert_eq!(gone.len(), 4, "both L2s, the L3 and the L1: {gone:x?}");
        assert_eq!(prune(&mut t, 0, u64::MAX, &none), NONE, "nothing is detached twice");
    }

    #[test]
    fn pick_os_core_v2_isolates_little_only_and_preempts_big() {
        use crate::abi::{SCHED_CLASS_IDLE, SCHED_CLASS_UI};
        let ui = SCHED_CLASS_UI as u8;
        let bg = SCHED_CLASS_BACKGROUND as u8;
        let mut cores = core::array::from_fn::<_, 6, _>(|index| CoreSnap {
            index, big: index >= 4, runnable: 1, top_prio: bg, higher_or_eq_load: 0,
        });
        cores[4].top_prio = SCHED_CLASS_IDLE as u8;
        assert_eq!(pick_os_core_v2(cores, ui, CORE_PREF_PREFER_BIG as u8), Some(4));
        cores[5].runnable = 0;
        cores[5].top_prio = u8::MAX;
        assert_eq!(pick_os_core_v2(cores, ui, CORE_PREF_PREFER_BIG as u8), Some(5));
        assert_eq!(pick_os_core_v2(cores, ui, CORE_PREF_LITTLE_ONLY as u8), Some(1));
        assert_eq!(pick_os_core_v2([cores[0]], ui, CORE_PREF_LITTLE_ONLY as u8), Some(0));
        assert_eq!(pick_os_core_v2([cores[5]], ui, CORE_PREF_LITTLE_ONLY as u8), None);
        for c in &mut cores[..4] { c.higher_or_eq_load = 1; }
        assert_eq!(pick_os_core_v2(cores, bg, CORE_PREF_ANY as u8), Some(1));
    }

    #[test]
    fn pick_os_core_v2_never_dumps_ui_or_bg_onto_core0_when_siblings_exist() {
        let boot = CoreSnap { index: 0, big: false, runnable: 1, top_prio: 2, higher_or_eq_load: 0 };
        let little = CoreSnap { index: 1, big: false, runnable: 4, top_prio: 0, higher_or_eq_load: 4 };
        let big = CoreSnap { index: 4, big: true, ..little };
        for prio in [0, 1, 3, 4] {
            for pref in [CORE_PREF_ANY, CORE_PREF_PREFER_BIG, CORE_PREF_LITTLE_ONLY] {
                assert_eq!(pick_os_core_v2([boot, little], prio, pref as u8), Some(1));
                assert_eq!(pick_os_core_v2([boot], prio, pref as u8), Some(0));
                if pref != CORE_PREF_LITTLE_ONLY {
                    assert_eq!(pick_os_core_v2([boot, big], prio, pref as u8), Some(4));
                }
            }
        }
    }

    #[test]
    fn pick_os_core_v2_apple_m4_prefers_p_cores_and_fans_out_across_all_10() {
        use crate::abi::{SCHED_CLASS_INTERACTIVE, SCHED_CLASS_NORMAL};
        let ui = SCHED_CLASS_INTERACTIVE as u8;
        let norm = SCHED_CLASS_NORMAL as u8;
        // 10-core Apple M4 layout: slot 0 is boot P-core, slots 1..=6 are E-cores, slots 7..=9 are P-cores.
        let mut cores = core::array::from_fn::<_, 10, _>(|index| CoreSnap {
            index,
            big: index == 0 || index >= 7,
            runnable: 0,
            top_prio: u8::MAX,
            higher_or_eq_load: 0,
        });
        // Serial/UI threads land on sibling P-cores 7, 8, 9 first (avoiding boot-core service jitter),
        // then boot P-core 0 before spilling to E-cores.
        let mut ui_order = [0usize; 5];
        for slot in &mut ui_order {
            let picked = pick_os_core_v2(cores, ui, CORE_PREF_PREFER_BIG as u8).unwrap();
            *slot = picked;
            cores[picked].runnable += 1;
            cores[picked].top_prio = ui;
            cores[picked].higher_or_eq_load += 1;
        }
        assert_eq!(ui_order, [7, 8, 9, 0, 1]);

        // Reset: 9 normal JIT workers land on sibling P-cores 7..=9 first, then fan out across all
        // 6 E-cores (leaving boot core 0 free for maintenance unless it steals while idle).
        for c in &mut cores {
            c.runnable = 0;
            c.top_prio = u8::MAX;
            c.higher_or_eq_load = 0;
        }
        let mut jit_order = [0usize; 9];
        for slot in &mut jit_order {
            let picked = pick_os_core_v2(cores, norm, CORE_PREF_ANY as u8).unwrap();
            *slot = picked;
            cores[picked].runnable += 1;
            cores[picked].top_prio = norm;
            cores[picked].higher_or_eq_load += 1;
        }
        assert_eq!(jit_order, [7, 8, 9, 1, 2, 3, 4, 5, 6]);
        // Background / little-only stays strictly on E-cores (1..=6).
        for c in &mut cores {
            c.runnable = 0;
            c.top_prio = u8::MAX;
            c.higher_or_eq_load = 0;
        }
        assert_eq!(pick_os_core_v2(cores, SCHED_CLASS_BACKGROUND as u8, CORE_PREF_ANY as u8), Some(1));
        assert_eq!(pick_os_core_v2(cores, norm, CORE_PREF_LITTLE_ONLY as u8), Some(1));
    }

    #[test]
    fn effective_prio_ages_monotonically_to_ui_within_64ms() {
        for base in 0u8..=4 {
            for step in 0u8..=4 {
                let expected = base.saturating_sub(step);
                let start = u64::from(step) * 16_000_000;
                assert_eq!(effective_prio(base, start), expected);
                assert_eq!(effective_prio(base, start + 15_999_999), expected);
            }
            assert_eq!(effective_prio(base, u64::MAX), 0);
        }
    }

    #[test]
    fn a_yield_defers_one_choice_without_defeating_priority_or_aging() {
        let mut yielded = Some(2);
        let ready = [(1, 2), (2, 0)];
        assert_eq!(pick_ready_thread(&mut yielded, ready.into_iter()), Some(0));
        // The peer consumed its entire slice and requeued. The UI runs now.
        assert_eq!(pick_ready_thread(&mut yielded, ready.into_iter()), Some(1));
        let aged = [(3, effective_prio(4, 4 * AGING_STEP_NS)), (2, 0)];
        assert_eq!(pick_ready_thread(&mut yielded, aged.into_iter()), Some(0));
        // A stolen thread leaves no penalty here or on another CPU.
        yielded = Some(2);
        assert_eq!(pick_ready_thread(&mut yielded, core::iter::empty()), None);
        assert_eq!(pick_ready_thread(&mut yielded, ready.into_iter()), Some(1));
        yielded = Some(2);
        assert_eq!(pick_ready_thread(&mut yielded, [(2, 0)].into_iter()), Some(0));
    }

    #[test]
    fn a_saturated_normal_worker_returns_to_an_idle_performance_core() {
        let normal = crate::abi::SCHED_CLASS_NORMAL as u8;
        let any = CORE_PREF_ANY as u8;
        let free = CoreSnap { index: 4, big: true, runnable: 0, top_prio: u8::MAX, higher_or_eq_load: 0 };
        let busy = CoreSnap { runnable: 1, top_prio: SCHED_CLASS_BACKGROUND as u8, ..free };
        let little = CoreSnap { index: 2, big: false, ..free };
        let boot = CoreSnap { index: 0, ..free };
        assert!(!should_promote_to_big([free].into_iter(), normal, any, false));
        assert!(!should_promote_to_big([boot, little, busy].into_iter(), normal, any, true));
        assert!(should_promote_to_big([little, free].into_iter(), normal, any, true));
        assert!(!should_promote_to_big([free].into_iter(), normal, CORE_PREF_LITTLE_ONLY as u8, true));
        assert!(!should_promote_to_big([free].into_iter(), SCHED_CLASS_BACKGROUND as u8, any, true));
        assert!(should_promote_to_big([busy].into_iter(), normal, CORE_PREF_PREFER_BIG as u8, false));
        for prio in 0..=normal {
            assert!(!may_steal_to_core(false, true, 1, prio, any));
            assert!(may_steal_to_core(false, true, 2, prio, any));
            assert!(may_steal_to_core(false, false, 1, prio, any));
        }
        assert!(may_steal_to_core(false, true, 1, SCHED_CLASS_BACKGROUND as u8, any));
    }

    #[test]
    fn idle_reuse_matches_full_placement_across_classes() {
        let idle = |index, big| CoreSnap { index, big, runnable: 0, top_prio: u8::MAX, higher_or_eq_load: 0 };
        for prio in 0..=crate::abi::SCHED_CLASS_IDLE as u8 {
            for pref in [CORE_PREF_ANY, CORE_PREF_PREFER_BIG, CORE_PREF_LITTLE_ONLY].map(|p| p as u8) {
                for boot_big in [false, true] {
                    let cores = [idle(0, boot_big), idle(1, false), idle(4, true)];
                    let best = pick_os_core_v2(cores, prio, pref);
                    for c in cores {
                        assert_eq!(reuse_idle_cpu(c.index, c.big, prio, pref), best == Some(c.index));
                    }
                }
            }
        }
    }

    #[test]
    fn steal_never_pulls_ui_to_little_or_bg_to_big() {
        let bg = SCHED_CLASS_BACKGROUND as u8;
        assert!(!may_steal_to_core(true, false, 2, 0, CORE_PREF_LITTLE_ONLY as u8));
        assert!(!may_steal_to_core(true, false, 2, bg, CORE_PREF_ANY as u8));
        assert!(!may_steal_to_core(false, true, 1, 0, CORE_PREF_PREFER_BIG as u8));
        assert!(may_steal_to_core(false, true, 2, 0, CORE_PREF_PREFER_BIG as u8));
    }

    #[test]
    fn tlbi_operand_masks_ttbr1_ttl_bits() {
        assert_eq!(tlbi_operand(0x0000_1234_5678_9abc), 0x1_2345_6789);
        assert_eq!(tlbi_operand(0xffff_1234_5678_c000), 0x0ff1_2345_678c);
        assert_eq!(tlbi_operand(u64::MAX), (1 << 44) - 1);
    }

    #[test]
    fn cntp_tval_clamps_to_i32_max() {
        let max = i32::MAX as u32;
        for ticks in [max - 1, max, max + 1, u32::MAX] {
            assert_eq!(ns_tval(ticks as u64, 1_000_000_000), ticks.min(max));
            assert_eq!(tick_tval(ticks as u64, 1_000), ticks.min(max));
        }
        assert_eq!(ns_tval(90_000_000_000, 24_000_000), max);
        assert_eq!(tick_tval(u64::MAX, u64::MAX), max);
    }

    #[test]
    fn oneshot_timer_wakes_sub_ms_futex() {
        let now = 12_000_000;
        let hz = 24_000_000;
        let mut busy_core_timers = [DEFAULT_TICK_NS; 6];
        busy_core_timers[3] = next_timer_interval_ns(now, DEFAULT_TICK_NS, now + 250_000);
        let fired = ticks_to_ns(ns_tval(*busy_core_timers.iter().min().unwrap(), hz) as u64, hz);
        assert!(busy_core_timers[3] <= 250_000);
        assert!((250_000..600_000).contains(&fired));
        assert_eq!(next_timer_interval_ns(now, DEFAULT_TICK_NS, now + 1), MIN_ONESHOT_NS);
        assert_eq!(next_timer_interval_ns(now, DEFAULT_TICK_NS, u64::MAX), DEFAULT_TICK_NS);
        assert_eq!(ns_tval(0, hz), 1);
        assert_eq!(ns_tval(u64::MAX, u64::MAX), i32::MAX as u32);
    }

    #[test]
    fn loader_network_identity() {
        let cfg = BootNetwork::parse("earlycon=uart mkp_gw=192.0.2.1 quiet mkp_mac=02:00:00:00:00:ab mkp_ip=192.0.2.12/24").unwrap();
        assert_eq!((cfg.ipv4.ip, cfg.ipv4.gateway, cfg.ipv4.prefix), ([192, 0, 2, 12], [192, 0, 2, 1], 24));
        assert_eq!(cfg.mac, [2, 0, 0, 0, 0, 0xab]);
        assert_eq!(BootNetwork::parse("console=ttyS0"), Some(BootNetwork::DEFAULT));
        for bad in [
            "mkp_ota_key",
            "mkp_ip=192.0.2.255/24",
            "mkp_ip=198.51.100.2/24 mkp_gw=203.0.113.1",
            "mkp_mac=03:00:00:00:00:aa",
            "mkp_mac=02:00:00:00:0:00",
            "mkp_ip=192.0.2.3/24 mkp_ip=192.0.2.4/24",
        ] {
            assert!(BootNetwork::parse(bad).is_none(), "{bad}");
        }

        let hex = "aB".repeat(32);
        let args = std::format!("quiet\tmkp_ota_key={hex} console=ttyS0");
        let cfg = BootNetwork::from_bootargs(&args).unwrap();
        assert_eq!(cfg.ota_key.map(|k| k.key()), Some([0xab; 32]));
        assert_eq!(std::format!("{}", redact_bootargs(&args)), "quiet\tmkp_ota_key=<redacted> console=ttyS0");
        assert!(std::format!("{cfg:?}").contains("<redacted>"));
        assert_eq!(BootNetwork::DEFAULT.ota_key, None);
        for value in ["".into(), "0".repeat(63), "0".repeat(65), "fg".repeat(32), "é".repeat(32)] {
            let bad = std::format!("mkp_ota_key={value}");
            assert!(BootNetwork::from_bootargs(&bad).is_none());
            assert_eq!(std::format!("{}", redact_bootargs(&bad)), "mkp_ota_key=<redacted>");
        }
        let args = "quiet mkp_ota_key=abacus-ability-above-absorb-zoology-zucchini boost=on";
        let cfg = BootNetwork::from_bootargs(args).unwrap();
        assert_eq!(cfg.ota_key.unwrap().as_str(), "abacus-ability-above-absorb-zoology-zucchini");
        assert!(!std::format!("{cfg:?}").contains("abacus"));
        assert_eq!(std::format!("{}", redact_bootargs(args)), "quiet mkp_ota_key=<redacted> boost=on");
        let duplicate = std::format!("mkp_ota_key={hex}\nmkp_ota_key={hex}");
        assert!(BootNetwork::from_bootargs(&duplicate).is_none());
        assert_eq!(std::format!("{}", redact_bootargs(&duplicate)), "mkp_ota_key=<redacted>\nmkp_ota_key=<redacted>");
    }

    #[test]
    fn hmac_rfc4231_and_ota_wire_authentication() {
        // RFC 4231 cases 1 and 2. HMAC zero-pads these shorter keys to a SHA-256 block.
        let mut key = [0; 32];
        key[..20].fill(0x0b);
        assert_eq!(hmac_sha256(&key, b"Hi There"), parse_hex32("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").unwrap());
        key.fill(0);
        key[..4].copy_from_slice(b"Jefe");
        assert_eq!(hmac_sha256(&key, b"what do ya want for nothing?"), parse_hex32("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").unwrap());

        let mut header = OtaHeader::for_payload(PushKind::ReadPstore, OTA_FLAG_EXPECT_ACK, 0x10203040, b"console");
        assert!(!verify_ota_header_hmac(&key, &header));
        header.signature.fill(0xff);
        sign_ota_header(&key, &mut header);
        // Independent HMAC over the specified little-endian wire bytes.
        assert_eq!(header.signature[..32], parse_hex32("d451124515658cae366f2b812422e3c077d0d06c9d3f2d9b795c2948cd6fc509").unwrap());
        assert_eq!(header.signature[32..], [0; 32]);
        assert_eq!(header.header_crc32, header.compute_crc32());
        assert!(verify_ota_header_hmac(&key, &header));
        assert!(!verify_ota_header_hmac(&[0; 32], &header));
        assert_eq!(authorize_ota_header(None, &header), Err(OtaStatus::BadSignature));
        let wire = header.to_bytes();
        for i in (0..20).chain(24..wire.len()) {
            let mut changed = wire;
            changed[i] ^= 1;
            let mut changed = OtaHeader::from_bytes(&changed);
            changed.header_crc32 = changed.compute_crc32();
            assert!(!verify_ota_header_hmac(&key, &changed), "mutated wire byte {i}");
        }

        for (kind, flags) in [(PushKind::Ping, 0), (PushKind::KernelKexec, OTA_FLAG_DRY_RUN)] {
            let mut public = OtaHeader::for_payload(kind, flags, 1, &[]);
            assert!(authorize_ota_header(None, &public).is_ok());
            assert!(authorize_ota_header(Some(&key), &public).is_ok());
            sign_ota_header(&key, &mut public);
            assert!(authorize_ota_header(Some(&key), &public).is_ok());
            assert_eq!(authorize_ota_header(Some(&[0; 32]), &public), Err(OtaStatus::BadSignature));
        }
        let reboot = OtaHeader::for_payload(PushKind::Reboot, OTA_FLAG_DRY_RUN, 2, &[]);
        assert_eq!(authorize_ota_header(Some(&key), &reboot), Err(OtaStatus::BadSignature));
    }

    #[test]
    fn snapshot_stops_at_capacity_without_splitting_names() {
        let text = "tid=7 name=µs\n";
        for cap in 0..=text.len() {
            let mut buf = [0xff; 32];
            let len = format_snapshot(&mut buf[..cap], |out| {
                write!(out, "tid={} name=", 7)?;
                writeln!(out, "µs")
            });
            let expected = if cap == "tid=7 name=".len() + 1 { cap - 1 } else { cap };
            assert_eq!(len, expected);
            assert_eq!(&buf[..len], &text.as_bytes()[..len]);
            assert!(buf[len..].iter().all(|&b| b == 0xff));
        }
    }

    #[test]
    fn console_ring_wrap_and_short_snapshot() {
        let mut ring = ConsoleRing::<5>::new();
        let mut buf = [0; 8];
        ring.append(b"ab");
        assert_eq!(ring.snapshot(&mut buf), 2);
        ring.append(b"cdef");
        assert_eq!(ring.snapshot(&mut []), 0);
        assert_eq!(ring.snapshot(&mut buf), 5);
        assert_eq!(&buf[..5], b"bcdef");
        ring.append(b"012345678");
        ring.snapshot(&mut buf[..3]);
        assert_eq!(&buf[..3], b"678");
    }

    #[test]
    fn kexec_slot_excludes_all_overlaps_and_holes() {
        use crate::dtb::DtbMemRegion;
        let slots = KEXEC_SLOTS.map(|base| DtbMemRegion { base, size: KEXEC_MAX_BYTES as u64 });
        for i in 0..3 {
            assert_eq!(kexec_slot(8192, &slots, &slots[..i]), Some(KEXEC_SLOTS[i]));
        }
        assert_eq!(kexec_slot(8192, &slots, &slots), None);
        let edge = DtbMemRegion { base: slots[0].base + 4096, size: 1 };
        assert_eq!(kexec_slot(4096, &slots, &[edge]), Some(slots[0].base));
        assert_eq!(kexec_slot(4097, &slots[..1], &[edge]), None);
        assert_eq!(kexec_slot(64, &[], &[]), None);
        let header = ImageHeader { code0: branch_to(64), text_offset: 0, image_size: 4096, flags: IMAGE_FLAGS_4K_ANYWHERE };
        let mut image = [0; 68];
        image[..64].copy_from_slice(&header.encode());
        assert_eq!(kexec_image_size(&image), Some(4096));
        for bad in [
            ImageHeader { image_size: 0, ..header },
            ImageHeader { image_size: 64, ..header },
            ImageHeader { text_offset: 4096, ..header },
            ImageHeader { code0: branch_to(68), ..header },
        ] {
            image[..64].copy_from_slice(&bad.encode());
            assert_eq!(kexec_image_size(&image), None);
        }
    }

    #[test]
    fn enhanced_dma_ring_format() {
        assert_eq!((core::mem::size_of::<GmacDesc>(), core::mem::align_of::<GmacDesc>()), (32, 32));
        assert_eq!(GmacDesc::rx(4096, true).0[..4], [1 << 31, 0x8800, 4096, 0]);
        assert_eq!(GmacDesc::tx(8192, 60, true).unwrap().0[..4], [0xb0200000, 60, 8192, 0]);
        assert_eq!(GmacDesc::rx_length((64 << 16) | 0x300), Some(60));
        for status in [(64 << 16) | 0x100, (64 << 16) | 0x8300, 0x80000300, 0x300] {
            assert_eq!(GmacDesc::rx_length(status), None);
        }
    }

    #[test]
    fn arm64_descriptors_mair_tcr_and_wx() {
        assert_eq!(MAIR_EL1_VALUE, 0x04FF_4400, "attr0 nGnRnE, attr1 NC, attr2 WB, attr3 nGnRE");
        let tcr = tcr_el1(2); // 40-bit PA, as the A53/A72 report
        assert_eq!(tcr & 0x3F, 16, "T0SZ: 48-bit");
        assert_eq!((tcr >> 16) & 0x3F, 16, "T1SZ: 48-bit");
        assert_eq!((tcr >> 14) & 3, 0, "TG0 4 KiB");
        assert_eq!((tcr >> 30) & 3, 2, "TG1 4 KiB");
        assert_eq!((tcr >> 32) & 7, 2, "IPS");
        assert_eq!(SCTLR_EL1_MMU_ON & 0x1005, 0x1005, "M, C, I");

        let mut wx_free = true;
        for f in [PteFlags::KernelRx, PteFlags::KernelRo, PteFlags::KernelRw, PteFlags::DeviceMmio, PteFlags::NormalNcDma, PteFlags::JitRx, PteFlags::JitRw] {
            let d = page_desc(0x1234_5000, f);
            assert_eq!(desc_pa(d), 0x1234_5000, "{f:?} address");
            assert_eq!(d & 3, 3, "{f:?} is a page");
            assert_eq!(d & DESC_AP_EL0, 0, "{f:?} is EL1-only");
            assert!(d & DESC_AF != 0, "{f:?} needs no access-flag fault");
            assert_eq!(d & DESC_UXN, DESC_UXN, "{f:?} never executes at EL0");
            wx_free &= !desc_is_wx(d);
            assert_eq!(f.writable() && f.executable(), false, "{f:?} W^X by kind");
            assert_eq!(d & DESC_PXN == 0, f.executable(), "{f:?} executes at EL1 exactly when its kind is executable");
        }
        assert!(wx_free, "no kind maps writable + executable");
        assert_eq!(desc_attr_index(page_desc(0, PteFlags::NormalNcDma)), ATTR_NORMAL_NC, "DMA memory is Normal-NC");
        assert_eq!(desc_attr_index(page_desc(0, PteFlags::DeviceMmio)), ATTR_DEVICE_NGNRNE);
        assert_eq!(desc_attr_index(page_desc(0, PteFlags::KernelRw)), ATTR_NORMAL_WB);
        assert_eq!(page_desc(0, PteFlags::KernelRx) & DESC_PXN, 0, "kernel code executes");
        assert_eq!(page_desc(0, PteFlags::KernelRx) & DESC_AP_RO, DESC_AP_RO, "kernel code is read-only");
        assert!(desc_is_wx(DESC_VALID | DESC_AF), "a bare RW executable entry is flagged");
        assert_eq!(block_desc(0x4000_0000, PteFlags::KernelRw) & 3, 1, "block descriptor");
        assert_eq!(table_desc(0x8_1000), 0x8_1003);

        assert_eq!([va_index(0xFFFF_FFFF_8000_0000, 0), va_index(0xFFFF_FFFF_8000_0000, 1), va_index(0xFFFF_FFFF_8000_0000, 2)], [511, 510, 0], "kernel base");
        assert_eq!(va_index(0xFFFF_8000_0000_0000, 0), 256, "HHDM");
        assert_eq!(va_index(0x0000_0000_0028_0000, 2), 1, "the kernel's physical load address");
        assert_eq!(va_index(0x1234_5678_9000, 3), 0x189, "level 3");
        assert!(va_is_high(0xFFFF_A000_0000_0000) && !va_is_high(0x4000_0000));
        assert!(!va_is_canonical(0x0001_0000_0000_0000));
    }

    #[test]
    fn gicv3_affinity_routing_and_cross_cluster_sgi() {
        // RK3399: A53 cores are 0.0.0.0..3, A72 cores 0.0.1.0..1.
        assert_eq!(mpidr_affinity(0x8000_0101), 0x101, "MP bit ignored, Aff1.Aff0 kept");
        assert_eq!(mpidr_affinity(0x0000_00AB_0012_3456), 0xAB12_3456, "Aff3 to bits 31:24");
        assert!(gicr_typer_matches(0x0000_0100_0000_0000, 0x100), "first A72 matches frame with affinity 0x100");
        assert!(!gicr_typer_matches(0x0000_0004_0000_0000, 0x100), "not the flat index 4");
        assert_eq!(gicr_stride(0), 0x2_0000);
        assert_eq!(gicr_stride(GICR_TYPER_VLPIS), 0x4_0000);

        assert_eq!(icc_sgi1r(0x000, 1), Some((1 << 24) | 1), "core 0 of cluster 0");
        assert_eq!(icc_sgi1r(0x003, 0), Some(1 << 3), "core 3 of cluster 0");
        assert_eq!(icc_sgi1r(0x101, 2), Some((2 << 24) | (1 << 16) | (1 << 1)), "A72 core 1: Aff1 = 1 in bits 23:16");
        assert_eq!(icc_sgi1r(0x10, 0), None, "Aff0 past 15 needs range selectors");
        assert_eq!(icc_sgi1r(0, 16), None, "SGIs are 0..15");
        assert_eq!(gicd_irouter(0x0000_0002_8000_0101), 0x0000_0002_0000_0101, "IROUTER keeps affinity, drops MP and U bits");
        assert_eq!(ppi_intid(14), TIMER_PPI_INTID);

    }

    #[test]
    fn sched_unpinned_avoids_core0_when_idle_siblings_exist() {
        // The boot core spawns a worker before its pinned maintenance responder: every A53 idle.
        let idle = |loads: [usize; 4]| (0..4).map(move |c| (c, loads[c], false));
        let mut run: [std::vec::Vec<&str>; 4] = Default::default();
        let worker = pick_os_core(idle([0; 4])).unwrap();
        run[worker].push("worker");
        run[0].push("serve_ota");
        assert_eq!(worker, 1, "an idle sibling takes the worker, not core 0");
        assert_ne!(worker, 0, "placed off the spawning core, so the reschedule IPI and SEV wake it");
        assert_eq!(run[0], ["serve_ota"], "core 0's queue holds only the responder");
        assert_eq!(pick_os_core(idle([0, 1, 1, 1])), Some(0), "core 0 still takes work when it alone is idle");
        assert_eq!(pick_os_core(idle([1, 1, 0, 0])), Some(2), "the least loaded core wins first");
        let with_big = (0..4).map(|c| (c, 0, false)).chain([(4, 0, true)]);
        assert_eq!(pick_os_core(with_big), Some(4), "an idle big core still comes first");
        assert_eq!(pick_os_core([(0, 0, false)]), Some(0), "a single-core boot uses core 0");
        assert_eq!(pick_os_core([]), None, "no eligible core");
    }

    #[test]
    fn mount_fallback_fits_max_order() {
        use crate::store::{workspace_len, BlockDevice, Store, STORE_BLOCK_SIZE};
        const MAX_ORDER: u32 = 15; // the kernel heap's largest buddy order, 4 KiB pages
        let order = |bytes: u64| (bytes / 4096).next_power_of_two().trailing_zeros();
        let size = heap_ram_store_bytes(4 << 30);
        assert_eq!(size, 64 << 20, "4 GiB of RAM, no carve-out: a 64 MiB heap store");
        assert!(order(size) <= MAX_ORDER, "order {} fits the heap", order(size));
        assert!(order(ram_store_bytes(4 << 30)) > MAX_ORDER, "the uncapped 256 MiB would not fit");
        for ram in [256 << 20, 512 << 20, 1 << 30, 8 << 30] {
            assert!(order(heap_ram_store_bytes(ram)) <= MAX_ORDER, "{ram:#x} bytes of RAM");
        }

        struct Ram(std::vec::Vec<u8>);
        impl BlockDevice for Ram {
            fn block_count(&self) -> u64 { (self.0.len() / STORE_BLOCK_SIZE) as u64 }
            fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
                buf.copy_from_slice(&self.0[start as usize * STORE_BLOCK_SIZE..][..buf.len()]);
                Ok(())
            }
            fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
                self.0[start as usize * STORE_BLOCK_SIZE..][..buf.len()].copy_from_slice(buf);
                Ok(())
            }
            fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
        }
        let blocks = size / STORE_BLOCK_SIZE as u64;
        let mut ws = std::vec![0; workspace_len(blocks)];
        let store = Store::format(Ram(std::vec![0; size as usize]), &mut ws).expect("the 64 MiB store formats");
        assert_eq!(store.superblock().total_blocks, blocks, "the store spans the whole allocation");
        let disk = store.into_device();
        let mut ws = std::vec![0; workspace_len(blocks)];
        assert!(Store::mount(disk, &mut ws).is_ok(), "and mounts again");

        let mut image = std::vec![0u8; 2 * STORE_BLOCK_SIZE];
        assert!(!initrd_is_store(&image), "a zeroed initrd is no store");
        image[..6].copy_from_slice(b"070701"); // a cpio initramfs
        assert!(!initrd_is_store(&image), "a Linux initramfs is no store");
        image[STORE_BLOCK_SIZE..][..8].copy_from_slice(b"MKPSTR01");
        assert!(initrd_is_store(&image), "superblock B alone marks a store");
        assert!(!initrd_is_store(&image[..12]), "a short head is no store");
    }

    #[test]
    fn timer_psci_and_image_header() {
        let hz = 24_000_000;
        assert_eq!(ticks_to_ns(24, hz), 1_000);
        assert_eq!(ticks_to_ns(24_000_000 * 3600 * 24 * 365, hz), 31_536_000_000_000_000, "a year without overflow");
        assert_eq!(ns_to_ticks(1_000, hz), 24);
        assert_eq!(ns_to_ticks(1, hz), 1, "rounded up");
        assert_eq!(tick_tval(10, hz), 240_000, "a 10 ms tick");
        assert_eq!(tick_tval(1_000_000, hz), i32::MAX as u32, "clamped to the signed 32-bit counter");
        assert_eq!(ticks_to_ns(5, 0), 0);

        assert_eq!(psci_result(0), Ok(0));
        assert_eq!(psci_result(-4), Err(PsciError::AlreadyOn));
        assert_eq!(psci_result(-9), Err(PsciError::InvalidAddress));
        assert_eq!(psci_result(-42), Err(PsciError::Unknown(-42)));
        assert_eq!(psci_version(0x0001_0000), (1, 0));

        let h = ImageHeader { code0: branch_to(64), text_offset: 0, image_size: 0x30_0000, flags: IMAGE_FLAGS_4K_ANYWHERE };
        let bytes = h.encode();
        assert_eq!(&bytes[0x38..0x3C], b"ARM\x64", "magic");
        assert_eq!(ImageHeader::parse(&bytes), Ok(h), "round trip");
        assert!(h.code0_is_branch(), "code0 is b");
        assert_eq!(h.branch_target(), 64);
        assert_eq!(ImageHeader { code0: branch_to(-8), ..h }.branch_target(), -8, "backward branch");
        let mut bad = bytes;
        bad[0x38] = b'X';
        assert_eq!(ImageHeader::parse(&bad), Err(HalError::Corrupt));
        assert_eq!(ImageHeader::parse(&bytes[..40]), Err(HalError::InvalidArg));
        assert_eq!(image_pal(&bytes), None, "an older image names no PAL");
        let mut named = bytes;
        named[IMAGE_PAL_OFFSET..IMAGE_PAL_OFFSET + 8].copy_from_slice(&image_pal_word(26).to_le_bytes());
        assert_eq!((image_pal(&named), image_pal(&named[..36])), (Some(26), None));
        assert_eq!(ImageHeader::parse(&named), Ok(h), "loaders read the same header");
    }

    #[test]
    fn a_thread_is_switched_out_only_where_it_holds_nothing() {
        let free = SwitchPoint { thread: true, rt: false, preempt_off: 0, held_mutexes: 0, irqs_on: true };
        assert!(free.may_switch());
        for refused in [
            SwitchPoint { thread: false, ..free },
            SwitchPoint { rt: true, ..free },
            SwitchPoint { preempt_off: 1, ..free },
            SwitchPoint { held_mutexes: 1 << 63, ..free },
            SwitchPoint { irqs_on: false, ..free },
        ] {
            assert!(!refused.may_switch(), "{refused:?}");
        }
    }

    #[test]
    fn an_interrupt_in_the_pal_tail_returns_to_the_caller() {
        const TAIL: core::ops::Range<u64> = 0xffff_0000_0000_1000..0xffff_0000_0000_1008;
        const GUEST: u64 = 0x40_0000;
        // EL1h and VHE EL2h, before the stack switch; EL1t after it. Masks and flags stay.
        for (elr, spsr, want) in [(TAIL.start, 0x6000_0005, 0x6000_0004), (TAIL.start, 0x89, 0x88), (TAIL.start + 4, 0x4, 0x4)] {
            assert_eq!(finish_pal_tail(elr, spsr, GUEST, TAIL), Some((GUEST, want)));
        }
        assert_eq!(finish_pal_tail(TAIL.start - 4, 5, GUEST, TAIL), None, "x30 is not the caller's yet");
        assert_eq!(finish_pal_tail(TAIL.end, 5, GUEST, TAIL), None);
        assert_eq!(finish_pal_tail(GUEST, 4, GUEST, TAIL), None);
        assert_eq!(finish_pal_tail(TAIL.start, 5, TAIL.start, TAIL), None, "a kernel caller");
    }

    #[test]
    fn a_due_sleeper_ends_the_slice_of_an_equal() {
        assert!(ready_preempts(2, 1, false) && ready_preempts(2, 1, true));
        assert!(ready_preempts(2, 2, true) && !ready_preempts(2, 2, false));
        assert!(!ready_preempts(1, 2, true) && !ready_preempts(1, 2, false));
    }

    #[test]
    fn a_core_is_evacuated_before_hard_rt_and_rejoins_after_it() {
        let core = RtCore::new();
        assert_eq!(core.drain(0, false), Err(DrainRefusal::BootCore));
        assert_eq!(core.drain(4, true), Err(DrainRefusal::PinnedThread));
        assert_eq!(core.phase(), RtPhase::OsJit, "a refusal changes nothing");
        assert_eq!(core.drain(4, false), Ok(()));
        assert_eq!(core.drain(4, false), Err(DrainRefusal::Busy));
        // No job before the core itself reports its queue empty.
        assert!(!core.start() && !core.evacuated(false) && !core.start());
        assert_eq!(core.phase(), RtPhase::Draining);
        assert!(core.evacuated(true) && !core.evacuated(true));
        assert!(!core.quiesce() && core.start());
        assert_eq!(core.drain(4, false), Err(DrainRefusal::Busy));
        assert!(!core.rejoin(|| panic!("the job still runs")));
        assert!(core.quiesce());
        assert!(core.rejoin(|| assert_eq!(core.phase(), RtPhase::Rejoin)));
        assert_eq!(core.phase(), RtPhase::OsJit);
        assert_eq!(core.drain(4, false), Ok(()));
    }
}
