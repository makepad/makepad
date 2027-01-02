//! Clean-room Apple M4 (`t8132`) ACC/APSC CPU cluster DVFS driver and lock-free load governor.
//!
//! Hardware contract: `docs/hw-specs/apple-m4-cpu-dvfs.md`.
//! - `ECPU0` (`Aff1 = 0`, 6 cores): `0x2_10e2_0000`, `P1..P8` (`900..2892 MHz`, boot `P5`, idle `P1`, boost `P8`).
//! - `PCPU0` (`Aff1 = 1`, 4 cores): `0x2_11e2_0000`, `P1..P20` (`912..4464 MHz`, boot `P6`, idle `P3`, boost `P20`).
//! - Voltage scaling is hardware-autonomous via ACC/APSC; zero PMP/SPMI programming required.
//! - Lock-free, allocation-free hot path: pure atomics for busy/idle tracking + non-blocking CAS
//!   serialization when stepping `CLUSTER_PSTATE`.
//! - An idle cluster steps down one ladder rung at a time. A wakeup returns to the top rung the
//!   thermal cap allows in one step.
#![forbid(unsafe_code)]

/// Declared here because the host tests build this module: it covers the other Apple files.
#[path = "apple_service_policy.rs"]
pub mod service_policy;

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};

pub const T8132_CHIP_ID: u16 = 0x8132;

/// Verified `t8132` cluster DVFS physical bases and register spans (`/arm-io` base `0x2_0000_0000`).
pub const T8132_ECPU0_DVFS_BASE: u64 = 0x2_10e2_0000;
pub const T8132_ECPU0_DVFS_SIZE: u64 = 0x1268;
pub const T8132_PCPU0_DVFS_BASE: u64 = 0x2_11e2_0000;
pub const T8132_PCPU0_DVFS_SIZE: u64 = 0x12e8;

/// 16 KiB `Device-nGnRnE` mapping size per cluster DVFS block. Mapping strictly 16 KiB structurally
/// prevents any accidental access to legacy `+0x200f8` / `+0x440f8` offsets (SError on `t8132`).
pub const DVFS_MAP_SIZE: u32 = 0x4000;

/// Known `t8132` address traps (`/cpus/cpu*/acc-impl-reg`): must never be used as DVFS windows.
pub const T8132_ECPU0_ACC_IMPL_TRAP: u64 = 0x2_10f0_0000;
pub const T8132_PCPU0_ACC_IMPL_TRAP: u64 = 0x2_11f0_0000;

/// Register offsets relative to `dvfs_base`.
pub const REG_CLUSTER_PSTATE: u32 = 0x0020;
pub const REG_DVFS_STATUS: u32 = 0x0050;

/// `CLUSTER_PSTATE` (`+0x0020`, `u64`) control/status bits.
pub const PSTATE_FIXED_FREQ_PLL_RECLOCK: u64 = 1 << 42;
pub const PSTATE_BUSY: u64 = 1 << 31;
pub const PSTATE_SET: u64 = 1 << 25;
pub const PSTATE_M2_APSC_DIS: u64 = 1 << 23;
pub const PSTATE_APSC_BUSY: u64 = 1 << 7;
pub const PSTATE_DESIRED1_MASK: u64 = 0x1f;

/// `DVFS_STATUS` (`+0x0050`, `u32`) bitfields.
pub const STATUS_CUR_PS_SHIFT: u32 = 5;
pub const STATUS_PS_MASK: u32 = 0x1f;

/// Hardware poll timeout for `BUSY` and `APSC_BUSY` (`400 µs`).
pub const DVFS_POLL_TIMEOUT_US: u64 = 400;

/// Sustained cluster idle window before stepping down (`150 ms`).
pub const IDLE_HYSTERESIS_NS: u64 = 150_000_000;
/// Rate limit between down-step transitions (`4 ms`).
pub const MIN_DOWNSTEP_INTERVAL_NS: u64 = 4_000_000;

/// The shortest sleep a due step asks for, so a busy register never makes the service spin.
const MIN_SERVICE_SLEEP_NS: u64 = 50_000;

/// A thermal cap that holds nothing back, per mille of the top clock.
pub const UNCAPPED: u16 = 1000;

const UNMAPPED_CLUSTER: u8 = u8::MAX;
const MAX_CORES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cluster {
    Ecpu0 = 0,
    Pcpu0 = 1,
}

impl Cluster {
    pub const ALL: [Self; 2] = [Self::Ecpu0, Self::Pcpu0];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Ecpu0 => "ECPU0",
            Self::Pcpu0 => "PCPU0",
        }
    }

    pub const fn min_ps(self) -> u8 {
        1
    }

    pub const fn max_ps(self) -> u8 {
        match self {
            Self::Ecpu0 => 8,
            Self::Pcpu0 => 20,
        }
    }

    pub const fn boot_ps(self) -> u8 {
        match self {
            Self::Ecpu0 => 5,
            Self::Pcpu0 => 6,
        }
    }

    pub const fn idle_ps(self) -> u8 {
        match self {
            Self::Ecpu0 => 1,
            Self::Pcpu0 => 3,
        }
    }

    pub const fn boost_ps(self) -> u8 {
        match self {
            Self::Ecpu0 => 8,
            Self::Pcpu0 => 20,
        }
    }

    /// Cataloged P-states, slowest first: the only ones the governor asks for. The uncataloged
    /// PCPU0 `P8..P17` are passed over.
    const fn rungs(self) -> &'static [u8] {
        match self {
            Self::Ecpu0 => &[1, 2, 3, 4, 5, 6, 7, 8],
            Self::Pcpu0 => &[1, 2, 3, 4, 5, 6, 7, 18, 19, 20],
        }
    }

    /// The fastest rung within `per_mille` of the cluster's top clock, `min_ps` below them all.
    pub fn ceiling_ps(self, per_mille: u16) -> u8 {
        let top = pstate_mhz(self, self.max_ps()).unwrap_or(0);
        let limit = u64::from(top) * u64::from(per_mille.min(UNCAPPED));
        self.rungs().iter().copied().rev()
            .find(|&ps| pstate_mhz(self, ps).is_some_and(|mhz| u64::from(mhz) * 1000 <= limit))
            .unwrap_or(self.min_ps())
    }

    /// The next rung below `ps`, never below `floor`.
    fn rung_below(self, ps: u8, floor: u8) -> u8 {
        self.rungs().iter().copied().rev().find(|&rung| rung < ps).unwrap_or(floor).max(floor)
    }

    pub const fn clamp_ps(self, ps: u8) -> u8 {
        let min = self.min_ps();
        let max = self.max_ps();
        if ps < min {
            min
        } else if ps > max {
            max
        } else {
            ps
        }
    }
}

/// Maps a `t8132` `MPIDR_EL1` affinity (`Aff1`) to its DVFS cluster (`0 => ECPU0`, `1 => PCPU0`).
pub const fn cluster_for_mpidr(mpidr: u64) -> Option<Cluster> {
    match (mpidr >> 8) & 0xff {
        0 => Some(Cluster::Ecpu0),
        1 => Some(Cluster::Pcpu0),
        _ => None,
    }
}

/// Verified `t8132` P-state frequency lookup in MHz (`1`-based). Returns `None` for out-of-range
/// or uncataloged intermediate PCPU0 steps (`P8..P17`).
pub const fn pstate_mhz(cluster: Cluster, ps: u8) -> Option<u32> {
    match (cluster, ps) {
        (Cluster::Ecpu0, 1) => Some(900),
        (Cluster::Ecpu0, 2) => Some(1080),
        (Cluster::Ecpu0, 3) => Some(1476),
        (Cluster::Ecpu0, 4) => Some(1860),
        (Cluster::Ecpu0, 5) => Some(2172),
        (Cluster::Ecpu0, 6) => Some(2496),
        (Cluster::Ecpu0, 7) => Some(2808),
        (Cluster::Ecpu0, 8) => Some(2892),
        (Cluster::Pcpu0, 1) => Some(912),
        (Cluster::Pcpu0, 2) => Some(1260),
        (Cluster::Pcpu0, 3) => Some(1512),
        (Cluster::Pcpu0, 4) => Some(1800),
        (Cluster::Pcpu0, 5) => Some(2088),
        (Cluster::Pcpu0, 6) => Some(2352),
        (Cluster::Pcpu0, 7) => Some(2616),
        (Cluster::Pcpu0, 18) => Some(4104),
        (Cluster::Pcpu0, 19) => Some(4416),
        (Cluster::Pcpu0, 20) => Some(4464),
        _ => None,
    }
}

/// RMW encoding for stepping `CLUSTER_PSTATE` to `ps` (`DESIRED1` bits `[4:0]`, `SET` bit `25`),
/// strictly preserving upper control bits and `DESIRED2` (`bits [15:12]`).
pub const fn encode_pstate_set(current: u64, ps: u8) -> u64 {
    let clamped = if ps == 0 {
        1
    } else if ps > 31 {
        31
    } else {
        ps
    };
    (current & !PSTATE_DESIRED1_MASK) | PSTATE_SET | (clamped as u64 & PSTATE_DESIRED1_MASK)
}

/// RMW encoding to enable hardware APSC (`M2_APSC_DIS` bit `23` cleared to `0`).
pub const fn encode_enable_apsc(current: u64) -> u64 {
    current & !PSTATE_M2_APSC_DIS
}

/// RMW encoding to clear `FIXED_FREQ_PLL_RECLOCK` (`bit 42` cleared to `0`).
pub const fn encode_clear_fixed_freq_pll_reclock(current: u64) -> u64 {
    current & !PSTATE_FIXED_FREQ_PLL_RECLOCK
}

/// Decodes `DVFS_STATUS` (`+0x0050`) into `(cur_ps, tgt_ps)`.
pub const fn decode_dvfs_status(raw: u32) -> (u8, u8) {
    let cur = ((raw >> STATUS_CUR_PS_SHIFT) & STATUS_PS_MASK) as u8;
    let tgt = (raw & STATUS_PS_MASK) as u8;
    (cur, tgt)
}

/// Resolved physical DVFS windows for `ECPU0` and `PCPU0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DvfsWindows {
    pub ecpu0: DtbMemRegion,
    pub pcpu0: DtbMemRegion,
    pub from_fdt: bool,
}

/// Rejects unaligned, too-small, or known `acc-impl-reg` address-trap bases (`0x2_10f0_0000` /
/// `0x2_11f0_0000`).
pub const fn is_valid_t8132_dvfs_window(base: u64, size: u64) -> bool {
    let page_mask = !(DVFS_MAP_SIZE as u64 - 1);
    base != 0
        && (base & 0xfff) == 0
        && size >= 0x60
        && (base & page_mask) != T8132_ECPU0_ACC_IMPL_TRAP
        && (base & page_mask) != T8132_PCPU0_ACC_IMPL_TRAP
}

/// Resolves the `t8132` cluster DVFS windows from the FDT (`makepad,apple-t8132-cpu-dvfs`,
/// validated from ADT `/arm-io/pmgr`) if present, otherwise falling back to the verified `t8132`
/// table. Returns `None` for non-`t8132` chips.
pub fn resolve_t8132_windows(dtb: &DtbView, chip: u16) -> Option<DvfsWindows> {
    if chip != T8132_CHIP_ID {
        return None;
    }
    if let Some(node) = dtb.find_by_compatible("makepad,apple-t8132-cpu-dvfs").filter(|n| n.is_enabled()) {
        if let (Some((eb, es)), Some((pb, ps))) = (node.reg_by_name("ecpu0"), node.reg_by_name("pcpu0")) {
            if is_valid_t8132_dvfs_window(eb, es) && is_valid_t8132_dvfs_window(pb, ps) && eb != pb {
                return Some(DvfsWindows {
                    ecpu0: DtbMemRegion { base: eb, size: es },
                    pcpu0: DtbMemRegion { base: pb, size: ps },
                    from_fdt: true,
                });
            }
        }
    }
    Some(DvfsWindows {
        ecpu0: DtbMemRegion { base: T8132_ECPU0_DVFS_BASE, size: T8132_ECPU0_DVFS_SIZE },
        pcpu0: DtbMemRegion { base: T8132_PCPU0_DVFS_BASE, size: T8132_PCPU0_DVFS_SIZE },
        from_fdt: false,
    })
}

/// MMIO + microsecond clock seam shared between live `t8132` hardware and host unit tests.
pub trait DvfsIo {
    fn read64(&self, off: u32) -> Result<u64, &'static str>;
    fn write64(&self, off: u32, val: u64) -> Result<(), &'static str>;
    fn read32(&self, off: u32) -> Result<u32, &'static str>;
    fn now_us(&self) -> u64;
}

fn poll_clear(io: &impl DvfsIo, mask: u64, timeout_us: u64, err: &'static str) -> Result<u64, &'static str> {
    makepad_os_core::safe_hw::poll_bounded(
        || io.now_us().wrapping_mul(1000), timeout_us * 1000, 100_000,
        || Ok(match io.read64(REG_CLUSTER_PSTATE) {
            Ok(v) if v & mask != 0 => None,
            result => Some(result),
        }),
        core::hint::spin_loop,
    ).map_err(|_| err)?
}

/// Steps a cluster to `target_ps` (clamped to `1..=cluster.max_ps()`) and returns `(cur_ps, tgt_ps)`.
pub fn step_cluster_pstate(io: &impl DvfsIo, cluster: Cluster, target_ps: u8) -> Result<(u8, u8), &'static str> {
    let ps = cluster.clamp_ps(target_ps);
    let val = poll_clear(io, PSTATE_BUSY, DVFS_POLL_TIMEOUT_US, "DVFS BUSY timeout before step")?;
    io.write64(REG_CLUSTER_PSTATE, encode_pstate_set(val, ps))?;
    let _ = poll_clear(io, PSTATE_BUSY, DVFS_POLL_TIMEOUT_US, "DVFS BUSY timeout after step")?;
    Ok(decode_dvfs_status(io.read32(REG_DVFS_STATUS)?))
}

/// Executes the exact 3-step `t8132` ACC/APSC cluster initialization sequence and steps to
/// `initial_ps` (typically `cluster.boost_ps()`). Returns `(boot_cur_ps, new_cur_ps)`.
pub fn init_cluster_hw(io: &impl DvfsIo, cluster: Cluster, initial_ps: u8) -> Result<(u8, u8), &'static str> {
    let (boot_cur, _) = decode_dvfs_status(io.read32(REG_DVFS_STATUS)?);

    // 1. Poll BUSY == 0, step to P1, poll BUSY == 0.
    let val = poll_clear(io, PSTATE_BUSY, DVFS_POLL_TIMEOUT_US, "DVFS BUSY timeout before P1")?;
    io.write64(REG_CLUSTER_PSTATE, encode_pstate_set(val, cluster.min_ps()))?;
    let _ = poll_clear(io, PSTATE_BUSY, DVFS_POLL_TIMEOUT_US, "DVFS BUSY timeout after P1")?;

    // 2. Enable APSC (clear bit 23), poll APSC_BUSY == 0, clear FIXED_FREQ_PLL_RECLOCK (bit 42).
    let val = io.read64(REG_CLUSTER_PSTATE)?;
    io.write64(REG_CLUSTER_PSTATE, encode_enable_apsc(val))?;
    let _ = poll_clear(io, PSTATE_APSC_BUSY, DVFS_POLL_TIMEOUT_US, "DVFS APSC_BUSY timeout")?;
    let val = io.read64(REG_CLUSTER_PSTATE)?;
    io.write64(REG_CLUSTER_PSTATE, encode_clear_fixed_freq_pll_reclock(val))?;

    // 3. Step to active boost P-state and read back CUR_PS.
    let (cur_ps, _) = step_cluster_pstate(io, cluster, initial_ps)?;
    Ok((boot_cur, cur_ps))
}

/// Steps a cluster back to its firmware boot default (`ECPU0 = P5`, `PCPU0 = P6`) before kexec.
pub fn teardown_cluster_hw(io: &impl DvfsIo, cluster: Cluster) -> Result<(u8, u8), &'static str> {
    step_cluster_pstate(io, cluster, cluster.boot_ps())
}

/// Snapshot of a single cluster's live DVFS state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterSnapshot {
    pub cluster: Cluster,
    pub target_ps: u8,
    pub hw_ps: u8,
    pub cur_ps: u8,
    pub busy_mask: u64,
    pub transitions: u64,
}

/// Per-cluster lock-free load governor state.
pub struct ClusterGovernor {
    cluster: Cluster,
    busy_mask: AtomicU64,
    idle_since_ns: AtomicU64,
    last_step_ns: AtomicU64,
    target_ps: AtomicU8,
    hw_ps: AtomicU8,
    cur_ps: AtomicU8,
    transitions: AtomicU64,
    hw_busy: AtomicBool,
    /// The fastest P-state the thermal cap allows.
    ceiling_ps: AtomicU8,
    /// The service thread sleeps until this busy cluster goes idle.
    watched: AtomicBool,
    /// It did, and nobody told the service thread yet.
    went_idle: AtomicBool,
    /// When the service thread looks again after such a wake.
    look_ns: AtomicU64,
}

impl ClusterGovernor {
    pub const fn new(cluster: Cluster) -> Self {
        Self {
            cluster,
            busy_mask: AtomicU64::new(0),
            idle_since_ns: AtomicU64::new(0),
            last_step_ns: AtomicU64::new(0),
            target_ps: AtomicU8::new(cluster.boot_ps()),
            hw_ps: AtomicU8::new(cluster.boot_ps()),
            cur_ps: AtomicU8::new(cluster.boot_ps()),
            transitions: AtomicU64::new(0),
            hw_busy: AtomicBool::new(false),
            ceiling_ps: AtomicU8::new(cluster.boost_ps()),
            watched: AtomicBool::new(false),
            went_idle: AtomicBool::new(false),
            look_ns: AtomicU64::new(0),
        }
    }

    /// Applies from the next [`Self::evaluate`] on, also to a busy cluster.
    pub fn set_cap(&self, per_mille: u16) {
        self.ceiling_ps.store(self.cluster.ceiling_ps(per_mille), Ordering::Release);
    }

    fn boost_ps(&self) -> u8 {
        self.cluster.boost_ps().min(self.ceiling_ps.load(Ordering::Acquire))
    }

    fn floor_ps(&self) -> u8 {
        self.cluster.idle_ps().min(self.boost_ps())
    }

    pub fn seed_initialized(&self, target_ps: u8, cur_ps: u8, now_ns: u64) {
        let clamped = self.cluster.clamp_ps(target_ps);
        self.busy_mask.store(0, Ordering::Release);
        self.idle_since_ns.store(0, Ordering::Release);
        self.last_step_ns.store(now_ns, Ordering::Release);
        self.target_ps.store(clamped, Ordering::Release);
        self.hw_ps.store(clamped, Ordering::Release);
        self.cur_ps.store(cur_ps, Ordering::Release);
        self.hw_busy.store(false, Ordering::Release);
    }

    /// Pure atomic wakeup marker safe to call under scheduler locks (zero MMIO).
    pub fn mark_core_runnable(&self, slot: usize) {
        if slot < MAX_CORES {
            self.busy_mask.fetch_or(1u64 << slot, Ordering::Release);
            self.idle_since_ns.store(0, Ordering::Release);
        }
    }

    /// Marks `slot` busy and immediately requests boost if the cluster is currently stepped down.
    pub fn note_core_busy(&self, slot: usize, now_ns: u64) -> Option<u8> {
        if slot < MAX_CORES {
            self.busy_mask.fetch_or(1u64 << slot, Ordering::Release);
        }
        self.idle_since_ns.store(0, Ordering::Release);
        self.request_boost(now_ns)
    }

    /// Marks `slot` idle; starts the sustained-idle timer once all cores in this cluster are idle.
    pub fn note_core_idle(&self, slot: usize, now_ns: u64) {
        if slot < MAX_CORES {
            let bit = 1u64 << slot;
            let prev = self.busy_mask.fetch_and(!bit, Ordering::AcqRel);
            if prev & !bit == 0 {
                let ts = now_ns.max(1);
                let _ = self.idle_since_ns.compare_exchange(0, ts, Ordering::SeqCst, Ordering::SeqCst);
                if self.watched.load(Ordering::SeqCst) && self.watched.swap(false, Ordering::SeqCst) {
                    self.look_ns.store(ts.saturating_add(IDLE_HYSTERESIS_NS), Ordering::Release);
                    self.went_idle.store(true, Ordering::Release);
                }
            }
        }
    }

    fn request_boost(&self, now_ns: u64) -> Option<u8> {
        let boost = self.boost_ps();
        let prev = self.target_ps.swap(boost, Ordering::AcqRel);
        if prev != boost {
            self.last_step_ns.store(now_ns, Ordering::Release);
        }
        (self.hw_ps.load(Ordering::Acquire) != boost).then_some(boost)
    }

    /// Evaluates cluster load and the thermal cap, and returns `Some(ps)` only when the hardware
    /// P-state needs to change. After `IDLE_HYSTERESIS_NS` of idleness the target goes down one
    /// rung every `MIN_DOWNSTEP_INTERVAL_NS` until it reaches the idle P-state.
    pub fn evaluate(&self, now_ns: u64) -> Option<u8> {
        if self.busy_mask.load(Ordering::Acquire) != 0 {
            self.idle_since_ns.store(0, Ordering::Release);
            return self.request_boost(now_ns);
        }
        // A cap is a ceiling at once: it does not wait for the ladder.
        self.target_ps.fetch_min(self.boost_ps(), Ordering::AcqRel);
        let ts = now_ns.max(1);
        let since = match self.idle_since_ns.compare_exchange(0, ts, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => ts,
            Err(existing) => existing,
        };
        let target = self.target_ps.load(Ordering::Acquire);
        let floor = self.floor_ps();
        if target > floor
            && now_ns.saturating_sub(since) >= IDLE_HYSTERESIS_NS
            && now_ns.saturating_sub(self.last_step_ns.load(Ordering::Acquire)) >= MIN_DOWNSTEP_INTERVAL_NS
            && self.target_ps.compare_exchange(target, self.cluster.rung_below(target, floor), Ordering::AcqRel, Ordering::Acquire).is_ok()
        {
            self.last_step_ns.store(now_ns, Ordering::Release);
        }
        // A core that woke during the step wins.
        if self.busy_mask.load(Ordering::Acquire) != 0 {
            self.idle_since_ns.store(0, Ordering::Release);
            return self.request_boost(now_ns);
        }
        let want = self.target_ps.load(Ordering::Acquire);
        (self.hw_ps.load(Ordering::Acquire) != want).then_some(want)
    }

    /// When an idle cluster's next rung is due: `idle_since + 150 ms`, then one rung interval
    /// after the last step. `None` while it is busy or at its floor, so a settled cluster asks
    /// for no wakeup.
    pub fn next_step_ns(&self) -> Option<u64> {
        let since = self.idle_since_ns.load(Ordering::Acquire);
        if since == 0 || self.busy_mask.load(Ordering::Acquire) != 0 || self.target_ps.load(Ordering::Acquire) <= self.floor_ps() {
            return None;
        }
        let step = self.last_step_ns.load(Ordering::Acquire).saturating_add(MIN_DOWNSTEP_INTERVAL_NS);
        Some(since.saturating_add(IDLE_HYSTERESIS_NS).max(step))
    }

    /// When the service thread has to look next. A busy cluster names no time: its last core to
    /// go idle wakes the thread ([`LoadGovernor::take_idle_edge`]). One that keeps going idle and
    /// busy again does so once per idle window.
    pub fn next_look_ns(&self, now_ns: u64) -> Option<u64> {
        if let Some(step) = self.next_step_ns() { return Some(step); }
        if self.busy_mask.load(Ordering::Acquire) == 0 && self.target_ps.load(Ordering::Acquire) <= self.floor_ps() { return None; }
        let look = self.look_ns.load(Ordering::Acquire);
        if now_ns < look { return Some(look); }
        self.watched.store(true, Ordering::SeqCst);
        core::sync::atomic::fence(Ordering::SeqCst);
        // The core may have gone idle just before it could see that.
        self.next_step_ns()
    }

    /// Apply at most one transition per service pass. A concurrent change to target_ps
    /// stays pending until the next pass, even when this transition times out.
    pub fn apply_target(&self, io: &impl DvfsIo) -> Result<bool, &'static str> {
        if self.hw_ps.load(Ordering::Acquire) == self.target_ps.load(Ordering::Acquire) {
            return Ok(false);
        }
        if self.hw_busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            return Ok(false);
        }
        let want = self.target_ps.load(Ordering::Acquire);
        let result = if want == self.hw_ps.load(Ordering::Acquire) {
            Ok(false)
        } else {
            step_cluster_pstate(io, self.cluster, want).map(|(cur, _)| {
                self.hw_ps.store(want, Ordering::Release);
                self.cur_ps.store(cur, Ordering::Release);
                self.transitions.fetch_add(1, Ordering::Relaxed);
                true
            })
        };
        self.hw_busy.store(false, Ordering::Release);
        result
    }

    pub fn snapshot(&self) -> ClusterSnapshot {
        ClusterSnapshot {
            cluster: self.cluster,
            target_ps: self.target_ps.load(Ordering::Acquire),
            hw_ps: self.hw_ps.load(Ordering::Acquire),
            cur_ps: self.cur_ps.load(Ordering::Acquire),
            busy_mask: self.busy_mask.load(Ordering::Acquire),
            transitions: self.transitions.load(Ordering::Relaxed),
        }
    }
}

/// Two-cluster (`ECPU0` + `PCPU0`) lock-free load governor with per-slot cluster routing.
pub struct LoadGovernor {
    clusters: [ClusterGovernor; 2],
    core_cluster: [AtomicU8; MAX_CORES],
}

impl LoadGovernor {
    pub const fn new() -> Self {
        Self {
            clusters: [ClusterGovernor::new(Cluster::Ecpu0), ClusterGovernor::new(Cluster::Pcpu0)],
            core_cluster: [const { AtomicU8::new(UNMAPPED_CLUSTER) }; MAX_CORES],
        }
    }

    pub fn cluster(&self, cluster: Cluster) -> &ClusterGovernor {
        &self.clusters[cluster.index()]
    }

    /// Caps both clusters at `per_mille` of their top clocks (`UNCAPPED`: no cap).
    pub fn set_thermal_cap(&self, per_mille: u16) {
        for cluster in &self.clusters {
            cluster.set_cap(per_mille);
        }
    }

    /// How long the service thread may sleep at `now_ns` without missing a step-down: the
    /// earliest cluster deadline, at most `limit_ns`.
    pub fn sleep_ns(&self, now_ns: u64, limit_ns: u64) -> u64 {
        self.clusters.iter().filter_map(|c| c.next_look_ns(now_ns))
            .map(|due| due.saturating_sub(now_ns).max(MIN_SERVICE_SLEEP_NS))
            .fold(limit_ns, u64::min)
    }

    pub fn register_core(&self, slot: usize, mpidr: u64) -> Option<Cluster> {
        if slot >= MAX_CORES {
            return None;
        }
        let cluster = cluster_for_mpidr(mpidr)?;
        self.core_cluster[slot].store(cluster as u8, Ordering::Release);
        Some(cluster)
    }

    pub fn cluster_of_slot(&self, slot: usize) -> Option<Cluster> {
        match self.core_cluster.get(slot)?.load(Ordering::Acquire) {
            0 => Some(Cluster::Ecpu0),
            1 => Some(Cluster::Pcpu0),
            _ => None,
        }
    }

    pub fn mark_core_runnable(&self, slot: usize) {
        if let Some(c) = self.cluster_of_slot(slot) {
            self.cluster(c).mark_core_runnable(slot);
        }
    }

    pub fn note_core_busy(&self, slot: usize, now_ns: u64) -> Option<(Cluster, u8)> {
        let c = self.cluster_of_slot(slot)?;
        self.cluster(c).note_core_busy(slot, now_ns).map(|ps| (c, ps))
    }

    pub fn note_core_idle(&self, slot: usize, now_ns: u64) {
        if let Some(c) = self.cluster_of_slot(slot) {
            self.cluster(c).note_core_idle(slot, now_ns);
        }
    }

    /// True once after a cluster the service thread watches went idle: it has to be woken.
    pub fn take_idle_edge(&self) -> bool {
        self.clusters.iter().fold(false, |edge, c| edge | (c.went_idle.load(Ordering::Acquire) && c.went_idle.swap(false, Ordering::AcqRel)))
    }

    /// Updates `slot`'s activity state and evaluates both clusters so an active core's tick can
    /// step down a sleeping sibling cluster once its `150 ms` idle window elapses.
    pub fn on_tick(&self, slot: usize, active: bool, now_ns: u64) -> [Option<u8>; 2] {
        if let Some(c) = self.cluster_of_slot(slot) {
            if active {
                let _ = self.cluster(c).note_core_busy(slot, now_ns);
            } else {
                self.cluster(c).note_core_idle(slot, now_ns);
            }
        }
        [self.clusters[0].evaluate(now_ns), self.clusters[1].evaluate(now_ns)]
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
mod live {
    use super::*;
    use crate::arch::arm64::{apple_aic, apple_boot::{apple_hw::Regs, apple_jit, apple_wdt}, irq, timer};
    use core::fmt::Write;
    use core::sync::atomic::AtomicU16;

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static CLUSTER_VA: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    static GOV: LoadGovernor = LoadGovernor::new();

    struct RegsIo(Regs);

    impl DvfsIo for RegsIo {
        fn read64(&self, off: u32) -> Result<u64, &'static str> {
            self.0.read64(off)
        }
        fn write64(&self, off: u32, val: u64) -> Result<(), &'static str> {
            self.0.write64(off, val)
        }
        fn read32(&self, off: u32) -> Result<u32, &'static str> {
            self.0.read(off)
        }
        fn now_us(&self) -> u64 {
            timer::monotonic_ns() / 1000
        }
    }

    fn cluster_io(cluster: Cluster) -> Option<RegsIo> {
        let va = CLUSTER_VA[cluster.index()].load(Ordering::Acquire);
        (va != 0).then(|| RegsIo(Regs::from_va(va, DVFS_MAP_SIZE)))
    }

    /// The thermal cap in per mille of each cluster's top clock. Published before `init` too.
    static THERMAL_CAP: AtomicU16 = AtomicU16::new(UNCAPPED);

    /// The thermal governor's current cap (`None`: none). Any thread. The next service pass
    /// applies it.
    pub fn set_thermal_cap(per_mille: Option<u16>) {
        let cap = per_mille.unwrap_or(UNCAPPED);
        if THERMAL_CAP.swap(cap, Ordering::AcqRel) != cap { apple_jit::wake_svc(); }
    }

    /// Wakes the service thread for a cluster that went idle on core `slot`, which holds no
    /// scheduler lock. The thread may be this very core's, about to sleep: it interrupts itself.
    fn tell_service(slot: usize) {
        if !GOV.take_idle_edge() { return; }
        apple_jit::wake_svc();
        if slot == 0 { apple_aic::send_ipi_slot(slot, irq::SGI_KICK); }
    }

    /// The pinned service thread is the sole runtime MMIO writer. Scheduler callbacks
    /// only publish desired states. A change during an apply is retried next service pass.
    /// Evaluating here steps an idle cluster down although its cores take no scheduler tick.
    pub fn service() {
        if !ACTIVE.load(Ordering::Acquire) { return; }
        GOV.set_thermal_cap(THERMAL_CAP.load(Ordering::Acquire));
        let now_ns = timer::monotonic_ns();
        for cluster in Cluster::ALL {
            if let Some(io) = cluster_io(cluster) {
                let _ = GOV.cluster(cluster).evaluate(now_ns);
                let _ = GOV.cluster(cluster).apply_target(&io);
            }
        }
    }

    /// The service thread's next futex timeout: `limit_ns`, or less when a cluster's next
    /// step-down is due sooner. The timeout is a one-shot deadline, so no tick is needed.
    pub fn service_sleep_ns(limit_ns: u64) -> u64 {
        if !ACTIVE.load(Ordering::Acquire) { return limit_ns; }
        // A transition the hardware was too busy for is tried again soon.
        let retry = Cluster::ALL.iter().any(|&c| { let s = GOV.cluster(c).snapshot(); s.hw_ps != s.target_ps });
        GOV.sleep_ns(timer::monotonic_ns(), if retry { limit_ns.min(MIN_DOWNSTEP_INTERVAL_NS) } else { limit_ns })
    }

    fn fmt_ps(out: &mut dyn Write, cluster: Cluster, ps: u8) {
        if let Some(mhz) = pstate_mhz(cluster, ps) {
            let _ = write!(out, "P{ps} ({mhz} MHz)");
        } else {
            let _ = write!(out, "P{ps}");
        }
    }

    /// Initializes `t8132` ECPU0 + PCPU0 ACC/APSC DVFS and boosts both clusters to peak
    /// (`P8` / `P20`) for boot and active workloads. No-op on non-`t8132` SoCs.
    pub fn init(dtb: &DtbView, chip: u16, boot_mpidr: u64, log: &mut dyn Write) -> bool {
        let Some(win) = resolve_t8132_windows(dtb, chip) else {
            return false;
        };
        let now_ns = timer::monotonic_ns();
        let specs = [(Cluster::Ecpu0, win.ecpu0), (Cluster::Pcpu0, win.pcpu0)];
        let mut ready = 0usize;
        for (cluster, region) in specs {
            let regs = match Regs::map(region.base, DVFS_MAP_SIZE) {
                Ok(r) => r,
                Err(e) => {
                    let _ = writeln!(log, "[dvfs] {} map {:#x} failed: {e}", cluster.name(), region.base);
                    continue;
                }
            };
            let io = RegsIo(regs);
            match init_cluster_hw(&io, cluster, cluster.boost_ps()) {
                Ok((boot_ps, cur_ps)) => {
                    CLUSTER_VA[cluster.index()].store(regs.va(), Ordering::Release);
                    GOV.cluster(cluster).seed_initialized(cluster.boost_ps(), cur_ps, now_ns);
                    ready += 1;
                    let _ = write!(
                        log,
                        "[dvfs] {} @{:#x}{}: ",
                        cluster.name(),
                        region.base,
                        if win.from_fdt { " (pmgr)" } else { "" }
                    );
                    fmt_ps(log, cluster, boot_ps);
                    let _ = write!(log, " -> target P{}, active ", cluster.boost_ps());
                    fmt_ps(log, cluster, cur_ps);
                    let _ = writeln!(log);
                }
                Err(e) => {
                    let _ = writeln!(log, "[dvfs] {} init failed: {e}", cluster.name());
                }
            }
        }
        if ready > 0 {
            let _ = GOV.register_core(0, boot_mpidr);
            ACTIVE.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub fn register_core(slot: usize, mpidr: u64) {
        if !ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let _ = GOV.register_core(slot, mpidr);
    }

    pub fn mark_core_runnable(slot: usize) {
        if !ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        GOV.mark_core_runnable(slot);
    }

    pub fn note_core_busy(slot: usize, now_ns: u64) {
        if !ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        let _ = GOV.note_core_busy(slot, now_ns);
    }

    pub fn note_core_idle(slot: usize, now_ns: u64) {
        if !ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        GOV.note_core_idle(slot, now_ns);
        tell_service(slot);
    }

    pub fn on_sched_tick(slot: usize, active: bool, now_ns: u64) {
        if !ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        let _ = GOV.on_tick(slot, active, now_ns);
        tell_service(slot);
    }

    pub fn snapshots() -> Option<[ClusterSnapshot; 2]> {
        ACTIVE
            .load(Ordering::Acquire)
            .then(|| [GOV.cluster(Cluster::Ecpu0).snapshot(), GOV.cluster(Cluster::Pcpu0).snapshot()])
    }

    /// Reads live hardware `DVFS_STATUS` (`+0x50`) for `(ECPU0, PCPU0)` as `(cur_ps, tgt_ps)`.
    pub fn read_live_status() -> Option<[(u8, u8); 2]> {
        if !ACTIVE.load(Ordering::Acquire) {
            return None;
        }
        let mut out = [(0u8, 0u8); 2];
        for cluster in Cluster::ALL {
            let io = cluster_io(cluster)?;
            let raw = io.read32(REG_DVFS_STATUS).ok()?;
            let (cur, tgt) = decode_dvfs_status(raw);
            GOV.cluster(cluster).cur_ps.store(cur, Ordering::Release);
            out[cluster.index()] = (cur, tgt);
        }
        Some(out)
    }

    /// Writes a compact one-line live hardware DVFS readback for USB-C / boot logs.
    pub fn log_live_status(out: &mut dyn Write) {
        let Some([(ec, et), (pc, pt)]) = read_live_status() else {
            return;
        };
        let _ = write!(out, "[dvfs] live: ECPU0 cur=");
        fmt_ps(out, Cluster::Ecpu0, ec);
        let _ = write!(out, " tgt=P{et}  PCPU0 cur=");
        fmt_ps(out, Cluster::Pcpu0, pc);
        let _ = writeln!(out, " tgt=P{pt}");
    }

    /// Stops governor transitions and restores `ECPU0 -> P5` / `PCPU0 -> P6` before warm kexec.
    pub fn teardown_for_kexec(log: &mut dyn Write) {
        if !ACTIVE.swap(false, Ordering::AcqRel) {
            return;
        }
        for cluster in Cluster::ALL {
            let Some(io) = cluster_io(cluster) else {
                continue;
            };
            // Keep the claim through handoff, even if an old service pass saw ACTIVE.
            let busy = &GOV.cluster(cluster).hw_busy;
            if makepad_os_core::safe_hw::poll_bounded(timer::monotonic_ns, 5_000_000, 500_000, || {
                Ok(busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok())
            }, core::hint::spin_loop).is_err() {
                let _ = writeln!(log, "[kexec] DVFS {} still busy", cluster.name());
                apple_wdt::reboot_now(1);
            }
            match teardown_cluster_hw(&io, cluster) {
                Ok((cur, _)) => {
                    GOV.cluster(cluster).hw_ps.store(cluster.boot_ps(), Ordering::Release);
                    GOV.cluster(cluster).cur_ps.store(cur, Ordering::Release);
                    let _ = write!(log, "[kexec] DVFS {} restored to boot default: ", cluster.name());
                    fmt_ps(log, cluster, cur);
                    let _ = writeln!(log);
                }
                Err(e) => {
                    let _ = writeln!(log, "[kexec] DVFS {} restore failed: {e}", cluster.name());
                    apple_wdt::reboot_now(1);
                }
            }
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub use live::{
    init, log_live_status, mark_core_runnable, note_core_busy, note_core_idle, on_sched_tick,
    read_live_status, register_core, service, service_sleep_ns, set_thermal_cap, snapshots,
    teardown_for_kexec,
};

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::RefCell;

    struct MockDvfsIo {
        pstate: RefCell<u64>,
        cur_ps: RefCell<u8>,
        tgt_ps: RefCell<u8>,
        busy_reads_left: RefCell<u32>,
        apsc_busy_reads_left: RefCell<u32>,
        now_us: RefCell<u64>,
        writes: RefCell<alloc::vec::Vec<(u32, u64)>>,
        reads: RefCell<alloc::vec::Vec<u32>>,
        clamp_cur_ps: Option<u8>,
    }

    impl MockDvfsIo {
        fn new(initial_pstate: u64, boot_ps: u8) -> Self {
            Self {
                pstate: RefCell::new(initial_pstate),
                cur_ps: RefCell::new(boot_ps),
                tgt_ps: RefCell::new(boot_ps),
                busy_reads_left: RefCell::new(0),
                apsc_busy_reads_left: RefCell::new(0),
                now_us: RefCell::new(0),
                writes: RefCell::new(alloc::vec::Vec::new()),
                reads: RefCell::new(alloc::vec::Vec::new()),
                clamp_cur_ps: None,
            }
        }
    }

    impl DvfsIo for MockDvfsIo {
        fn read64(&self, off: u32) -> Result<u64, &'static str> {
            assert_eq!(off, REG_CLUSTER_PSTATE, "unexpected 64-bit DVFS offset {off:#x}");
            self.reads.borrow_mut().push(off);
            *self.now_us.borrow_mut() += 5;
            let mut val = *self.pstate.borrow();
            let mut busy = self.busy_reads_left.borrow_mut();
            if *busy > 0 {
                *busy -= 1;
                val |= PSTATE_BUSY;
            } else {
                val &= !PSTATE_BUSY;
            }
            let mut apsc_busy = self.apsc_busy_reads_left.borrow_mut();
            if *apsc_busy > 0 {
                *apsc_busy -= 1;
                val |= PSTATE_APSC_BUSY;
            } else {
                val &= !PSTATE_APSC_BUSY;
            }
            Ok(val)
        }

        fn write64(&self, off: u32, val: u64) -> Result<(), &'static str> {
            assert_eq!(off, REG_CLUSTER_PSTATE, "unexpected write offset {off:#x}");
            self.writes.borrow_mut().push((off, val));
            let prev = *self.pstate.borrow();
            if val & PSTATE_SET != 0 {
                let ps = (val & PSTATE_DESIRED1_MASK) as u8;
                *self.tgt_ps.borrow_mut() = ps;
                *self.cur_ps.borrow_mut() = self.clamp_cur_ps.map_or(ps, |cap| ps.min(cap));
                *self.busy_reads_left.borrow_mut() = 2;
            }
            if (prev & PSTATE_M2_APSC_DIS) != 0 && (val & PSTATE_M2_APSC_DIS) == 0 {
                *self.apsc_busy_reads_left.borrow_mut() = 2;
            }
            *self.pstate.borrow_mut() = val & !PSTATE_SET;
            Ok(())
        }

        fn read32(&self, off: u32) -> Result<u32, &'static str> {
            assert_eq!(off, REG_DVFS_STATUS, "unexpected 32-bit DVFS offset {off:#x}");
            self.reads.borrow_mut().push(off);
            let cur = u32::from(*self.cur_ps.borrow()) & STATUS_PS_MASK;
            let tgt = u32::from(*self.tgt_ps.borrow()) & STATUS_PS_MASK;
            Ok((cur << STATUS_CUR_PS_SHIFT) | tgt)
        }

        fn now_us(&self) -> u64 {
            *self.now_us.borrow()
        }
    }

    #[test]
    fn t8132_pstate_rmw_preserves_upper_bits_and_desired2() {
        // Upper control bits [63:43], [41:32], [30:26], [24], [22:16], DESIRED2 [15:12] = 0xa, [11:8] = 0x5.
        let orig = 0xdead_be00_0000_0000u64
            | PSTATE_FIXED_FREQ_PLL_RECLOCK
            | PSTATE_M2_APSC_DIS
            | (0x0000_03a5_0000_0000)
            | (0x1f << 26)
            | (1 << 24)
            | (0x55 << 16)
            | (0xa << 12)
            | (0x5 << 8)
            | 6;

        let p1 = encode_pstate_set(orig, 1);
        assert_eq!(p1 & PSTATE_DESIRED1_MASK, 1);
        assert_ne!(p1 & PSTATE_SET, 0);
        assert_eq!((p1 >> 12) & 0xf, 0xa, "DESIRED2 must remain intact");
        assert_eq!(p1 & !(PSTATE_DESIRED1_MASK | PSTATE_SET), orig & !PSTATE_DESIRED1_MASK);

        let apsc = encode_enable_apsc(p1);
        assert_eq!(apsc & PSTATE_M2_APSC_DIS, 0);
        assert_eq!(apsc ^ p1, PSTATE_M2_APSC_DIS);

        let pll = encode_clear_fixed_freq_pll_reclock(apsc);
        assert_eq!(pll & PSTATE_FIXED_FREQ_PLL_RECLOCK, 0);
        assert_eq!(pll ^ apsc, PSTATE_FIXED_FREQ_PLL_RECLOCK);

        let p20 = encode_pstate_set(pll, 20);
        assert_eq!(p20 & PSTATE_DESIRED1_MASK, 20);
        assert_eq!((p20 >> 12) & 0xf, 0xa, "DESIRED2 still untouched after boost");
        assert_eq!(p20 >> 43, orig >> 43, "upper bits [63:43] preserved");

        // Clamping edge cases.
        assert_eq!(encode_pstate_set(0, 0) & PSTATE_DESIRED1_MASK, 1);
        assert_eq!(encode_pstate_set(0, 99) & PSTATE_DESIRED1_MASK, 31);
        assert_eq!(Cluster::Ecpu0.clamp_ps(0), 1);
        assert_eq!(Cluster::Ecpu0.clamp_ps(20), 8);
        assert_eq!(Cluster::Pcpu0.clamp_ps(0), 1);
        assert_eq!(Cluster::Pcpu0.clamp_ps(31), 20);
    }

    #[test]
    fn t8132_dvfs_status_decode_and_mhz_lookup() {
        assert_eq!(decode_dvfs_status((18 << 5) | 20), (18, 20));
        assert_eq!(decode_dvfs_status((8 << 5) | 8), (8, 8));
        assert_eq!(decode_dvfs_status((0x1f << 5) | 0x1f), (31, 31));

        let expected_e = [
            (1, Some(900)), (2, Some(1080)), (3, Some(1476)), (4, Some(1860)),
            (5, Some(2172)), (6, Some(2496)), (7, Some(2808)), (8, Some(2892)),
            (0, None), (9, None),
        ];
        for (ps, mhz) in expected_e {
            assert_eq!(pstate_mhz(Cluster::Ecpu0, ps), mhz, "ECPU0 P{ps}");
        }

        let expected_p = [
            (0, None), (1, Some(912)), (2, Some(1260)), (3, Some(1512)),
            (4, Some(1800)), (5, Some(2088)), (6, Some(2352)), (7, Some(2616)),
            (12, None), (18, Some(4104)), (19, Some(4416)), (20, Some(4464)), (21, None),
        ];
        for (ps, mhz) in expected_p {
            assert_eq!(pstate_mhz(Cluster::Pcpu0, ps), mhz, "PCPU0 P{ps}");
        }

        assert_eq!(cluster_for_mpidr(0x000), Some(Cluster::Ecpu0));
        assert_eq!(cluster_for_mpidr(0x005), Some(Cluster::Ecpu0));
        assert_eq!(cluster_for_mpidr(0x100), Some(Cluster::Pcpu0));
        assert_eq!(cluster_for_mpidr(0x103), Some(Cluster::Pcpu0));
        assert_eq!(cluster_for_mpidr(0x200), None);
    }

    #[test]
    fn t8132_init_and_teardown_sequence_mock_mmio() {
        let sentinel = 0xaa55_0000_0000_0000u64
            | PSTATE_FIXED_FREQ_PLL_RECLOCK
            | PSTATE_M2_APSC_DIS
            | (0x9 << 12) // DESIRED2
            | 6;
        let mut io = MockDvfsIo::new(sentinel, 6);
        // Simulate hardware APSC clamping peak P20 -> all-core P18 in CUR_PS.
        io.clamp_cur_ps = Some(18);
        let (boot_ps, active_ps) = init_cluster_hw(&io, Cluster::Pcpu0, Cluster::Pcpu0.boost_ps()).unwrap();
        assert_eq!((boot_ps, active_ps), (6, 18));

        let writes = io.writes.borrow();
        assert_eq!(writes.len(), 4, "exact 4 RMW writes: P1, APSC enable, clear bit42, target P20");
        assert!(writes.iter().all(|&(off, _)| off == REG_CLUSTER_PSTATE));
        // 1. P1 with SET
        assert_eq!(writes[0].1 & PSTATE_DESIRED1_MASK, 1);
        assert_ne!(writes[0].1 & PSTATE_SET, 0);
        // 2. Enable APSC (bit 23 cleared)
        assert_eq!(writes[1].1 & PSTATE_M2_APSC_DIS, 0);
        // 3. Clear bit 42
        assert_eq!(writes[2].1 & PSTATE_FIXED_FREQ_PLL_RECLOCK, 0);
        // 4. Boost to P20 with SET, preserving upper sentinel & DESIRED2
        assert_eq!(writes[3].1 & PSTATE_DESIRED1_MASK, 20);
        assert_ne!(writes[3].1 & PSTATE_SET, 0);
        assert_eq!((writes[3].1 >> 12) & 0xf, 0x9);
        assert_eq!(writes[3].1 >> 48, 0xaa55);
        drop(writes);

        // Kexec teardown steps PCPU0 back to boot default P6.
        let (restored_cur, restored_tgt) = teardown_cluster_hw(&io, Cluster::Pcpu0).unwrap();
        assert_eq!((restored_cur, restored_tgt), (6, 6));

        // ECPU0 init -> P8, kexec teardown -> P5.
        let e_io = MockDvfsIo::new(sentinel, 5);
        let (e_boot, e_cur) = init_cluster_hw(&e_io, Cluster::Ecpu0, Cluster::Ecpu0.boost_ps()).unwrap();
        assert_eq!((e_boot, e_cur), (5, 8));
        assert_eq!(teardown_cluster_hw(&e_io, Cluster::Ecpu0).unwrap(), (5, 5));

        // Stuck BUSY triggers bounded 400 us timeout rather than hanging.
        let stuck = MockDvfsIo::new(PSTATE_BUSY, 5);
        *stuck.busy_reads_left.borrow_mut() = 1000;
        assert!(step_cluster_pstate(&stuck, Cluster::Ecpu0, 8).is_err());
    }

    #[test]
    fn t8132_dvfs_rejects_acc_impl_reg_address_trap_and_resolves_fdt() {
        assert!(!is_valid_t8132_dvfs_window(T8132_ECPU0_ACC_IMPL_TRAP, 0x4000));
        assert!(!is_valid_t8132_dvfs_window(T8132_PCPU0_ACC_IMPL_TRAP, 0x4000));
        assert!(!is_valid_t8132_dvfs_window(0, 0x4000));
        assert!(!is_valid_t8132_dvfs_window(T8132_ECPU0_DVFS_BASE, 0x40));
        assert!(is_valid_t8132_dvfs_window(T8132_ECPU0_DVFS_BASE, T8132_ECPU0_DVFS_SIZE));
        assert!(is_valid_t8132_dvfs_window(T8132_PCPU0_DVFS_BASE, T8132_PCPU0_DVFS_SIZE));

        // Build a minimal v17 FDT with and without a `makepad,apple-t8132-cpu-dvfs` node.
        fn build_fdt(dvfs_regs: Option<[(u64, u64); 2]>) -> alloc::vec::Vec<u8> {
            let mut blob = alloc::vec![0u8; 56];
            let mut names = alloc::vec::Vec::new();
            let prop = |blob: &mut alloc::vec::Vec<u8>, names: &mut alloc::vec::Vec<u8>, name: &str, value: &[u8]| {
                for word in [3u32, value.len() as u32, names.len() as u32] {
                    blob.extend(word.to_be_bytes());
                }
                names.extend(name.bytes().chain([0]));
                blob.extend(value);
                blob.resize(blob.len().next_multiple_of(4), 0);
            };
            blob.extend([1u32.to_be_bytes(), [0; 4]].concat());
            prop(&mut blob, &mut names, "#address-cells", &2u32.to_be_bytes());
            prop(&mut blob, &mut names, "#size-cells", &2u32.to_be_bytes());
            if let Some([(eb, es), (pb, ps)]) = dvfs_regs {
                blob.extend(1u32.to_be_bytes());
                blob.extend(b"cpu-dvfs\0\0\0\0");
                prop(&mut blob, &mut names, "compatible", b"makepad,apple-t8132-cpu-dvfs\0");
                let regs: alloc::vec::Vec<u8> = [eb, es, pb, ps].into_iter().flat_map(u64::to_be_bytes).collect();
                prop(&mut blob, &mut names, "reg", &regs);
                prop(&mut blob, &mut names, "reg-names", b"ecpu0\0pcpu0\0");
                blob.extend(2u32.to_be_bytes());
            }
            blob.extend([2u32, 9].into_iter().flat_map(u32::to_be_bytes));
            let strings = blob.len() as u32;
            blob.extend(&names);
            let header = [0xd00dfeed, blob.len() as u32, 56, strings, 40, 17, 16, 0, names.len() as u32, strings - 56];
            for (dst, word) in blob.chunks_exact_mut(4).zip(header) {
                dst.copy_from_slice(&word.to_be_bytes());
            }
            blob
        }

        let fdt_with = build_fdt(Some([(T8132_ECPU0_DVFS_BASE, T8132_ECPU0_DVFS_SIZE), (T8132_PCPU0_DVFS_BASE, T8132_PCPU0_DVFS_SIZE)]));
        let dtb_with = DtbView::parse(&fdt_with).unwrap();
        let w = resolve_t8132_windows(&dtb_with, T8132_CHIP_ID).unwrap();
        assert!(w.from_fdt);
        assert_eq!((w.ecpu0.base, w.pcpu0.base), (T8132_ECPU0_DVFS_BASE, T8132_PCPU0_DVFS_BASE));
        assert_eq!(resolve_t8132_windows(&dtb_with, 0x8103), None, "non-t8132 chips stay untouched");

        // FDT carrying acc-impl-reg trap falls back safely to the verified t8132 table.
        let fdt_trap = build_fdt(Some([(T8132_ECPU0_ACC_IMPL_TRAP, 0x4000), (T8132_PCPU0_ACC_IMPL_TRAP, 0x4000)]));
        let w_trap = resolve_t8132_windows(&DtbView::parse(&fdt_trap).unwrap(), T8132_CHIP_ID).unwrap();
        assert!(!w_trap.from_fdt);
        assert_eq!((w_trap.ecpu0.base, w_trap.pcpu0.base), (T8132_ECPU0_DVFS_BASE, T8132_PCPU0_DVFS_BASE));

        // Legacy FDT without cpu-dvfs node falls back cleanly to the verified t8132 table.
        let fdt_none = build_fdt(None);
        let w_none = resolve_t8132_windows(&DtbView::parse(&fdt_none).unwrap(), T8132_CHIP_ID).unwrap();
        assert!(!w_none.from_fdt);
        assert_eq!((w_none.ecpu0.base, w_none.pcpu0.base), (T8132_ECPU0_DVFS_BASE, T8132_PCPU0_DVFS_BASE));
    }

    #[test]
    fn service_retries_pending_transition_after_busy_or_timeout() {
        let gov = LoadGovernor::new();
        let cluster = gov.cluster(Cluster::Ecpu0);
        cluster.seed_initialized(8, 8, 1_000_000);
        cluster.target_ps.store(1, Ordering::Release);
        let io = MockDvfsIo::new(0, 8);
        cluster.hw_busy.store(true, Ordering::Release);
        assert_eq!(cluster.apply_target(&io), Ok(false));
        assert!(io.reads.borrow().is_empty());
        cluster.hw_busy.store(false, Ordering::Release);
        *io.busy_reads_left.borrow_mut() = 1000;
        assert_eq!(cluster.apply_target(&io), Err("DVFS BUSY timeout before step"));
        assert!(!cluster.hw_busy.load(Ordering::Acquire));
        assert_eq!(cluster.snapshot().hw_ps, 8);
        assert!(io.writes.borrow().is_empty());
        *io.busy_reads_left.borrow_mut() = 0;
        assert_eq!(cluster.apply_target(&io), Ok(true));
        assert_eq!(cluster.snapshot().hw_ps, 1);
        assert_eq!(io.writes.borrow().len(), 1);
    }

    #[test]
    fn governor_hysteresis_busy_boost_sustained_idle_low_instant_wakeup() {
        let gov = LoadGovernor::new();
        // Register 10-core M4 layout: slot 0 + slots 7..=9 on PCPU0, slots 1..=6 on ECPU0.
        assert_eq!(gov.register_core(0, 0x100), Some(Cluster::Pcpu0));
        for slot in 1..=6 {
            assert_eq!(gov.register_core(slot, (slot - 1) as u64), Some(Cluster::Ecpu0));
        }
        for (i, slot) in (7..=9).enumerate() {
            assert_eq!(gov.register_core(slot, 0x101 + i as u64), Some(Cluster::Pcpu0));
        }

        let e_io = MockDvfsIo::new(0, 8);
        let p_io = MockDvfsIo::new(0, 20);
        gov.cluster(Cluster::Ecpu0).seed_initialized(8, 8, 1_000_000);
        gov.cluster(Cluster::Pcpu0).seed_initialized(20, 20, 1_000_000);

        // Both clusters start boosted; PCPU0 has busy work on core 7 while ECPU0 is idle.
        assert_eq!(gov.note_core_busy(7, 2_000_000), None, "PCPU0 already at P20");
        // ECPU0 idle for 0 ms..149 ms stays boosted (no premature step-down).
        for ms in [2u64, 50, 100, 151] {
            let t = ms * 1_000_000;
            let [e_req, p_req] = gov.on_tick(0, false, t);
            assert_eq!(e_req, None, "ECPU0 stays at P8 before 150ms idle (t={ms}ms)");
            assert_eq!(p_req, None, "PCPU0 stays at P20 while core 7 is busy");
        }

        // From t = 152 ms (150 ms after first idle sample at t = 2 ms), ECPU0 walks down to P1 while PCPU0 stays at P20.
        for (i, ps) in (1..=7).rev().enumerate() {
            let [e_req, p_req] = gov.on_tick(0, false, 152_000_000 + i as u64 * MIN_DOWNSTEP_INTERVAL_NS);
            assert_eq!(e_req, Some(ps), "ECPU0 steps down one rung at a time");
            assert_eq!(p_req, None, "PCPU0 remains boosted while core 7 is active");
            assert_eq!(gov.cluster(Cluster::Ecpu0).apply_target(&e_io), Ok(true));
        }
        assert_eq!(gov.cluster(Cluster::Ecpu0).snapshot().hw_ps, 1);
        assert_eq!(gov.cluster(Cluster::Ecpu0).snapshot().cur_ps, 1);

        // Subsequent idle ticks emit zero redundant MMIO writes.
        let writes_before = e_io.writes.borrow().len();
        let [e_req2, _] = gov.on_tick(0, false, 300_000_000);
        assert_eq!(e_req2, None);
        assert_eq!(gov.cluster(Cluster::Ecpu0).apply_target(&e_io), Ok(false));
        assert_eq!(e_io.writes.borrow().len(), writes_before);

        // Instant wakeup: E-core 3 receives work -> immediate ramp back to P8 (2892 MHz) at 0 ms latency!
        assert_eq!(gov.note_core_busy(3, 301_000_000), Some((Cluster::Ecpu0, 8)));
        assert_eq!(gov.cluster(Cluster::Ecpu0).apply_target(&e_io), Ok(true));
        assert_eq!(gov.cluster(Cluster::Ecpu0).snapshot().hw_ps, 8);

        // Now core 7 goes idle too: PCPU0 counts 150 ms from t=310 ms and walks down to P3 (1512 MHz) from t=460 ms.
        gov.note_core_idle(7, 310_000_000);
        assert_eq!(gov.on_tick(0, false, 459_000_000)[1], None, "PCPU0 stays P20 at 149 ms idle");
        for (i, ps) in [19, 18, 7, 6, 5, 4, 3].into_iter().enumerate() {
            let t = 460_000_000 + i as u64 * MIN_DOWNSTEP_INTERVAL_NS;
            assert_eq!(gov.on_tick(0, false, t)[1], Some(ps), "PCPU0 passes over the uncataloged P8..P17");
            assert_eq!(gov.cluster(Cluster::Pcpu0).apply_target(&p_io), Ok(true));
            assert_eq!(gov.on_tick(0, false, t + 1_000_000)[1], None, "one rung per interval");
        }
        assert_eq!(gov.cluster(Cluster::Pcpu0).snapshot().hw_ps, 3);

        // Instant PCPU0 wakeup on UI thread landing on core 8 -> immediate P20 (4464 MHz)!
        assert_eq!(gov.note_core_busy(8, 490_000_000), Some((Cluster::Pcpu0, 20)));
        assert_eq!(gov.cluster(Cluster::Pcpu0).apply_target(&p_io), Ok(true));
        assert_eq!(gov.cluster(Cluster::Pcpu0).snapshot().hw_ps, 20);
        assert_eq!(gov.cluster(Cluster::Pcpu0).snapshot().transitions, 8);

        // `mark_core_runnable` cancels an impending 150 ms down-step without touching MMIO.
        gov.note_core_idle(8, 500_000_000);
        assert_eq!(gov.on_tick(0, false, 640_000_000)[1], None);
        gov.mark_core_runnable(8);
        assert_eq!(gov.on_tick(0, false, 660_000_000)[1], None, "runnable wakeup prevents down-step");
        assert_eq!([Cluster::ALL[0].name(), Cluster::ALL[1].name()], ["ECPU0", "PCPU0"]);
    }

    #[test]
    fn thermal_cap_is_a_ceiling_for_boost_ladder_and_floor() {
        assert_eq!([1000, 600, 250, 0].map(|cap| Cluster::Pcpu0.ceiling_ps(cap)), [20, 7, 1, 1]);
        assert_eq!([1000, 600, 250, 0].map(|cap| Cluster::Ecpu0.ceiling_ps(cap)), [8, 3, 1, 1]);
        assert_eq!(Cluster::Pcpu0.ceiling_ps(u16::MAX), 20);

        let gov = ClusterGovernor::new(Cluster::Pcpu0);
        let io = MockDvfsIo::new(0, 20);
        gov.seed_initialized(20, 20, 1);
        assert_eq!(gov.note_core_busy(0, 10), None);
        // A busy cluster comes down in one step and does not boost past the cap.
        gov.set_cap(600);
        assert_eq!(gov.evaluate(20), Some(7));
        assert_eq!(gov.apply_target(&io), Ok(true));
        assert_eq!(gov.note_core_busy(0, 30), None);
        // An emergency cap below the idle P-state is the floor too, and needs no idle window.
        gov.note_core_idle(0, 40);
        gov.set_cap(250);
        assert_eq!(gov.evaluate(50), Some(1));
        assert_eq!(gov.next_step_ns(), None);
        assert_eq!(gov.apply_target(&io), Ok(true));
        // Cooled down: an idle cluster stays low, a wakeup boosts at once.
        gov.set_cap(UNCAPPED);
        assert_eq!(gov.evaluate(60), None);
        assert_eq!(gov.note_core_busy(0, 70), Some(20));
    }

    #[test]
    fn one_deadline_per_step_and_none_once_settled() {
        const MS: u64 = 1_000_000;
        let gov = LoadGovernor::new();
        let cluster = gov.cluster(Cluster::Pcpu0);
        gov.set_thermal_cap(UNCAPPED);
        gov.cluster(Cluster::Ecpu0).seed_initialized(1, 1, 1);
        cluster.seed_initialized(20, 20, 1);
        cluster.note_core_busy(0, 5 * MS);
        assert_eq!(cluster.next_step_ns(), None, "a busy cluster needs no wakeup");
        assert_eq!(gov.sleep_ns(5 * MS, 1000 * MS), 1000 * MS);

        cluster.note_core_idle(0, 10 * MS);
        assert_eq!(cluster.next_step_ns(), Some(160 * MS), "idle_since + 150 ms");
        assert_eq!(gov.sleep_ns(10 * MS, 1000 * MS), 150 * MS);
        assert_eq!(gov.sleep_ns(10 * MS, MS), MS, "the service's own period is shorter");
        assert_eq!(gov.sleep_ns(200 * MS, MS), MIN_SERVICE_SLEEP_NS, "an overdue step never spins");

        // Sleeping from deadline to deadline, with no tick in between, walks the whole ladder.
        let (mut now, mut wakes) = (10 * MS, 0);
        while let Some(due) = cluster.next_step_ns() {
            assert!(due > now);
            now = due;
            wakes += 1;
            assert!(cluster.evaluate(now).is_some());
        }
        assert_eq!((cluster.snapshot().target_ps, wakes, now), (3, 7, 160 * MS + 6 * MIN_DOWNSTEP_INTERVAL_NS));
        assert_eq!(gov.sleep_ns(now, 1000 * MS), 1000 * MS, "a settled cluster lets the core sleep");
    }

    #[test]
    fn a_busy_cluster_names_no_time_and_its_last_idle_core_wakes_the_service() {
        const MS: u64 = 1_000_000;
        let gov = LoadGovernor::new();
        gov.cluster(Cluster::Ecpu0).seed_initialized(1, 1, 1);
        gov.cluster(Cluster::Pcpu0).seed_initialized(20, 20, 1);
        for slot in [7, 8] {
            gov.register_core(slot, 0x100 + slot as u64 - 6);
            gov.note_core_busy(slot, MS);
        }
        assert_eq!(gov.sleep_ns(MS, u64::MAX), u64::MAX, "nothing to look at while it is busy");
        gov.note_core_idle(7, 10 * MS);
        assert!(!gov.take_idle_edge(), "another core still runs");
        gov.note_core_idle(8, 20 * MS);
        assert!(gov.take_idle_edge() && !gov.take_idle_edge(), "the last one tells, once");
        assert_eq!(gov.sleep_ns(20 * MS, u64::MAX), 150 * MS, "the first step down");
        // Work that comes and goes wakes nobody again within the window.
        for at in [30, 50, 70] {
            gov.note_core_busy(8, at * MS);
            assert_eq!(gov.sleep_ns(at * MS, u64::MAX), (170 - at) * MS);
            gov.note_core_idle(8, (at + 10) * MS);
            assert!(!gov.take_idle_edge());
        }
        gov.note_core_busy(8, 160 * MS);
        assert_eq!(gov.sleep_ns(170 * MS, u64::MAX), u64::MAX, "busy again at the look: back to waiting for the edge");
        gov.note_core_idle(8, 180 * MS);
        assert!(gov.take_idle_edge());
    }
}
