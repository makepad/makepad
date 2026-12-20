//! What one run's launch, hydration and cold demands did (`[jit-obs]`).
//!
//! Recording is relaxed atomics into fixed storage: no lock, no allocation, no output. Any
//! thread may record, also inside a frame. The identity, the memory sample, a snapshot and its
//! text are for barriers (first present, settled, exit) and explicit requests.
//! What nobody recorded reads as unset (`boot_path=unset`, `na`), never as a passing zero.

use crate::zone_alloc::ZoneMemorySnapshot;
use std::fmt::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::OnceLock;

/// An enum that indexes a counter array and prints as its names in the output.
macro_rules! named {
    ($(#[$doc:meta])* $ty:ident { $($(#[$about:meta])* $variant:ident = $name:literal,)* }) => {
        $(#[$doc])*
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $ty { $($(#[$about])* $variant,)* }

        impl $ty {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];
            pub fn name(self) -> &'static str { match self { $(Self::$variant => $name,)* } }
        }
    };
}

named! {
    /// One output line each, in this order.
    ObsGroup {
        Identity = "identity",
        Lifecycle = "lifecycle",
        Execution = "execution",
        Frontend = "frontend",
        Bindings = "bindings",
        Storage = "storage",
        Memory = "memory",
        Threading = "threading",
        Timing = "timing",
    }
}

named! {
    /// Where the run's first code came from.
    BootPath {
        LegacySnap = "legacy_snap",
        PoolV2 = "pool_v2",
        ColdCompile = "cold_compile",
    }
}

named! {
    /// How a symbol got stored code.
    SelectionReason {
        /// Installed before the program ran.
        Prelinked = "prelinked",
        /// Runs another symbol's identical body.
        Alias = "alias",
        /// Linked at its first call.
        DemandLinked = "demand_linked",
        /// Runs the stored code of its unverified twin.
        Twin = "twin",
    }
}

named! {
    /// Why a symbol's stored code was not installed, or was absent.
    RejectionReason {
        /// The launch set names the symbol without code for it.
        NotCarried = "not_carried",
        /// No earlier run executed it, so no launch set selected it.
        Unreached = "unreached",
        /// Selected, but past the end of the launch set.
        StartupLimit = "startup_limit",
        /// No slot was prepared for it.
        Unprepared = "unprepared",
        /// A crate it depends on changed.
        SourceChanged = "source_changed",
        /// A live edit changed a layout it uses.
        LayoutEdited = "layout_edited",
        /// Built for another feature epoch or ABI.
        StaleEpoch = "stale_epoch",
        /// The slot had code already.
        HadCode = "had_code",
        /// Its identity or something it references did not resolve or place.
        Unresolved = "unresolved",
        /// It has no storable key.
        NoKey = "no_key",
        /// No entry under its key.
        NoEntry = "no_entry",
        /// Its certificate no longer holds.
        CertificateStale = "certificate_stale",
        /// Its entry did not decode or link.
        LinkFailed = "link_failed",
    }
}

named! {
    /// Why execution left the direct path for the frontend.
    FallbackReason {
        /// A call reached a slot without code while the frontend was absent.
        ColdSlot = "cold_slot",
        /// The host asked for the frontend (a compile, an edit, a domain load).
        HostRequest = "host_request",
        Unprepared = "unprepared",
        NoCandidate = "no_candidate",
        ProofRejected = "proof_rejected",
        LinkFailed = "link_failed",
        StoreUnavailable = "store_unavailable",
        GenerationChanged = "generation_changed",
    }
}

named! {
    /// Durations add up over the run. `WorstStall` keeps the longest.
    ObsTiming {
        Probe = "probe_ms",
        Link = "link_ms",
        MapImage = "map_image_ms",
        Dictionary = "dictionary_ms",
        Bindings = "bindings_ms",
        Directory = "directory_ms",
        Records = "records_ms",
        Fetch = "fetch_ms",
        Data = "data_ms",
        Place = "place_ms",
        Freeze = "freeze_ms",
        Prepare = "prepare_ms",
        MapCode = "map_code_ms",
        Install = "install_ms",
        Activate = "activate_ms",
        Demand = "demand_ms",
        MaxDemand = "max_demand_ms",
        Hydrate = "hydrate_ms",
        Compile = "compile_ms",
        Publish = "publish_ms",
        FirstPresent = "first_present_ms",
        Resume = "resume_ms",
        WorstStall = "worst_stall_ms",
    }
}

/// Each counter by group, with the method that adds to it.
macro_rules! counters {
    ($($group:ident { $($(#[$doc:meta])* $name:ident $inc:ident,)* })*) => {
        struct Counters { $($($name: AtomicU64,)*)* }

        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct ObsCounters { $($($(#[$doc])* pub $name: u64,)*)* }

        impl Counters {
            const fn new() -> Self { Self { $($($name: AtomicU64::new(0),)*)* } }
            fn load(&self) -> ObsCounters { ObsCounters { $($($name: self.$name.load(Relaxed),)*)* } }
            fn clear(&self) { $($(self.$name.store(0, Relaxed);)*)* }
        }

        impl ObsCounters {
            fn write(&self, group: ObsGroup, out: &mut String) -> fmt::Result {
                match group {
                    $(ObsGroup::$group => { $(write!(out, concat!(" ", stringify!($name), "={}"), self.$name)?;)* })*
                    ObsGroup::Identity | ObsGroup::Memory => {}
                }
                Ok(())
            }
        }

        impl HydrationObs {
            $($($(#[$doc])* #[inline] pub fn $inc(&self, n: u64) { self.counters.$name.fetch_add(n, Relaxed); })*)*
        }
    };
}

counters! {
    Lifecycle {
        /// Demands made while the frontend was absent.
        frontend_requests inc_frontend_requests,
        frontend_starts inc_frontend_starts,
        frontend_completions inc_frontend_completions,
        frontend_failures inc_frontend_failures,
        /// Hydrations abandoned by their owner. Each is a failure too.
        cancelled inc_cancelled,
    }
    Execution {
        fns_compiled inc_fns_compiled,
        direct_probes inc_direct_probes,
        demand_ge_50us inc_demand_ge_50us,
        direct_installs inc_direct_installs,
        /// Mapped pool bodies, independent of which have been linked.
        mapped_o1 inc_mapped_o1,
        mapped_o3_baseline inc_mapped_o3_baseline,
        mapped_o3_pgo inc_mapped_o3_pgo,
        linked_o3_baseline inc_linked_o3_baseline,
        linked_o3_pgo inc_linked_o3_pgo,
        direct_exec_hits inc_direct_exec_hits,
        genuine_misses inc_genuine_misses,
    }
    Frontend {
        crates_visited inc_crates_visited,
        crates_deserialized inc_crates_deserialized,
        files_parsed inc_files_parsed,
        /// Definition identities encoded by the CodeDB writer or projection.
        codedb_defs_hashed inc_codedb_defs_hashed,
        expansions_replayed inc_expansions_replayed,
        queries_materialized inc_queries_materialized,
    }
    Bindings {
        dict_rows_visited inc_dict_rows_visited,
        slots_prepared inc_slots_prepared,
        keys_decoded inc_keys_decoded,
        slots_bound inc_slots_bound,
        dep_records_materialized inc_dep_records_materialized,
        /// Definition paths indexed for sparse attachment and its extensions.
        sparse_defs_indexed inc_sparse_defs_indexed,
    }
    Storage {
        codedb_logical_bytes inc_codedb_logical_bytes,
        codedb_phys_bytes inc_codedb_phys_bytes,
        pool_bytes inc_pool_bytes,
        mappings inc_mappings,
        faults inc_faults,
        dir_reads inc_dir_reads,
        frame_reads inc_frame_reads,
        decompressed_bytes inc_decompressed_bytes,
        /// Entries read from the stores CodeDB and PoolV2 replace.
        legacy_reads inc_legacy_reads,
        legacy_mappings inc_legacy_mappings,
        legacy_writes inc_legacy_writes,
    }
    Threading {
        ui_sync_io inc_ui_sync_io,
        ui_blocking_waits inc_ui_blocking_waits,
        ui_owner_waits inc_ui_owner_waits,
        pub_waits inc_pub_waits,
        rt_lazy_entries inc_rt_lazy_entries,
    }
    Timing {
        tier_stubs_emitted inc_tier_stubs_emitted,
        tier_stub_bytes inc_tier_stub_bytes,
        tier_icache_sync_us inc_tier_icache_sync_us,
        tier_promotions inc_tier_promotions,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObsIdentity {
    pub run_id: u64,
    pub app: String,
    pub target: String,
    pub source_gen: u64,
    pub pool_gen: u64,
    pub fixture_id: String,
}

/// Bytes at the last sample. None: nobody measured it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryObs {
    /// Every arena and the registered executable window returned residency.
    pub mem_valid: bool,
    /// Committed payload, the upper bound of the live and resident figures.
    pub compiler_arena_bytes: Option<u64>,
    pub compiler_arena_committed: Option<u64>,
    pub compiler_arena_live: Option<u64>,
    pub compiler_arena_rss: Option<u64>,
    pub burst_rss: Option<u64>,
    /// The kept phase uses the system heap, which some platforms cannot separate from other mappings.
    pub kept_rss: Option<u64>,
    pub slots_rss: Option<u64>,
    pub exec_rss: Option<u64>,
    pub total_process_rss: Option<u64>,
    pub peak_rss: Option<u64>,
}

impl From<&ZoneMemorySnapshot> for MemoryObs {
    fn from(zones: &ZoneMemorySnapshot) -> Self {
        let bytes = |n: usize| Some(n as u64);
        Self {
            mem_valid: zones.mem_valid,
            compiler_arena_bytes: bytes(zones.compiler.committed_bytes),
            compiler_arena_committed: bytes(zones.compiler.committed_bytes),
            compiler_arena_live: bytes(zones.compiler.live_bytes),
            compiler_arena_rss: zones.compiler.resident_bytes.and_then(bytes),
            burst_rss: zones.burst.resident_bytes.and_then(bytes),
            slots_rss: zones.slots.resident_bytes.and_then(bytes),
            ..Self::default()
        }
    }
}

impl MemoryObs {
    /// Scans the arenas' pages and reads the process's size. At a barrier only.
    pub fn sample() -> Self {
        let _kept = crate::zone_alloc::kept();
        let mut sample = Self::from(&crate::zone_alloc::memory_snapshot());
        let (rss, peak, _) = crate::memstat::process_rss();
        sample.total_process_rss = (rss != 0).then_some(rss);
        sample.peak_rss = (peak != 0).then_some(peak);
        let base = OBS.exec_base.load(std::sync::atomic::Ordering::Acquire);
        if base != 0 {
            sample.exec_rss = exec_resident(base, OBS.exec_next.load(Relaxed));
            sample.mem_valid &= sample.exec_rss.is_some();
            #[cfg(any(target_vendor = "apple", all(target_os = "linux", not(feature = "makepados"))))]
            { sample.kept_rss = crate::inspect::mem::kept_resident(); }
        }
        sample
    }

    fn write(&self, out: &mut String) -> fmt::Result {
        write!(out, " mem_valid={}", self.mem_valid)?;
        for (name, bytes) in [
            ("compiler_arena_bytes", self.compiler_arena_bytes),
            ("compiler_arena_committed", self.compiler_arena_committed),
            ("compiler_arena_live", self.compiler_arena_live),
            ("compiler_arena_rss", self.compiler_arena_rss),
            ("burst_rss", self.burst_rss),
            ("kept_rss", self.kept_rss),
            ("slots_rss", self.slots_rss),
            ("exec_rss", self.exec_rss),
            ("total_process_rss", self.total_process_rss),
            ("peak_rss", self.peak_rss),
        ] {
            match bytes {
                Some(n) => write!(out, " {name}={n}")?,
                None => write!(out, " {name}=na")?,
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn exec_resident(base: u64, end: u64) -> Option<u64> {
    extern "C" { fn mincore(addr: *mut u8, len: usize, vec: *mut u8) -> i32; }
    let page = crate::os::mem::page_size();
    if base % page != 0 || end <= base { return None; }
    let mut at = base;
    let mut pages = [0u8; 1024];
    let mut bytes = 0;
    while at < end {
        let len = (end - at).min(page * pages.len() as u64);
        // SAFETY: mincore only queries the range. Each queried page has one writable
        // byte in pages. Unmapped ranges are a failed sample, never dereferenced.
        if unsafe { mincore(at as *mut _, len as usize, pages.as_mut_ptr()) } != 0 { return None; }
        bytes += pages[..len.div_ceil(page) as usize].iter().filter(|&&b| b & 1 != 0).count() as u64 * page;
        at += len;
    }
    Some(bytes)
}

#[cfg(not(unix))]
fn exec_resident(_: u64, _: u64) -> Option<u64> { None }

/// The last verdict on a symbol's stored code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObsDecision {
    Selected(SelectionReason),
    Rejected(RejectionReason),
}

impl ObsDecision {
    const REJECTED: u8 = 0x80;

    fn byte(self) -> u8 {
        match self {
            Self::Selected(r) => r as u8 + 1,
            Self::Rejected(r) => Self::REJECTED | r as u8,
        }
    }

    fn of(byte: u8) -> Option<Self> {
        if byte & Self::REJECTED != 0 {
            return RejectionReason::ALL.get((byte & !Self::REJECTED) as usize).copied().map(Self::Rejected);
        }
        SelectionReason::ALL.get(byte.checked_sub(1)? as usize).copied().map(Self::Selected)
    }

    pub fn name(self) -> &'static str {
        match self { Self::Selected(r) => r.name(), Self::Rejected(r) => r.name() }
    }
}

/// One exit from the direct path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fallback {
    pub slot: Option<u32>,
    pub reason: FallbackReason,
    /// The slot's verdict when it fell back: why it had no code.
    pub decision: Option<ObsDecision>,
}

impl Fallback {
    const WRITTEN: u64 = 1 << 63;

    /// One word, so a reader never sees half of one.
    fn pack(self) -> u64 {
        Self::WRITTEN | (self.reason as u64) << 40 | (self.decision.map_or(0, ObsDecision::byte) as u64) << 32
            | self.slot.unwrap_or(u32::MAX) as u64
    }

    fn unpack(word: u64) -> Option<Self> {
        if word & Self::WRITTEN == 0 { return None; }
        Some(Self {
            slot: Some(word as u32).filter(|&s| s != u32::MAX),
            reason: *FallbackReason::ALL.get((word >> 40) as u8 as usize)?,
            decision: ObsDecision::of((word >> 32) as u8),
        })
    }
}

/// Fallbacks kept one by one. The first explain a stall, and the totals by reason count them all.
const FALLBACK_SLOTS: usize = 64;

pub struct HydrationObs {
    counters: Counters,
    exec_base: AtomicU64,
    exec_next: AtomicU64,
    exec_end: AtomicU64,
    boot_path: AtomicU8,
    first_present: AtomicBool,
    settled: AtomicBool,
    selections: [AtomicU64; SelectionReason::ALL.len()],
    rejections: [AtomicU64; RejectionReason::ALL.len()],
    /// The last decision by slot, reserved where the launch makes its slots.
    symbols: OnceLock<Box<[AtomicU8]>>,
    fallback_total: AtomicU64,
    fallback_reasons: [AtomicU64; FallbackReason::ALL.len()],
    fallbacks: [AtomicU64; FALLBACK_SLOTS],
    timings_ns: [AtomicU64; ObsTiming::ALL.len()],
    identity: relax_session::sync::Mutex<Option<ObsIdentity>>,
    memory: relax_session::sync::Mutex<Option<MemoryObs>>,
}

static OBS: HydrationObs = HydrationObs::new();

/// This run's record.
#[inline]
pub fn jit_obs() -> &'static HydrationObs { &OBS }

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    relax_session::reset_static(&OBS, HydrationObs::new());
}

impl HydrationObs {
    const fn new() -> Self {
        Self {
            counters: Counters::new(),
            exec_base: AtomicU64::new(0),
            exec_next: AtomicU64::new(0),
            exec_end: AtomicU64::new(0),
            boot_path: AtomicU8::new(0),
            first_present: AtomicBool::new(false),
            settled: AtomicBool::new(false),
            selections: [const { AtomicU64::new(0) }; SelectionReason::ALL.len()],
            rejections: [const { AtomicU64::new(0) }; RejectionReason::ALL.len()],
            symbols: OnceLock::new(),
            fallback_total: AtomicU64::new(0),
            fallback_reasons: [const { AtomicU64::new(0) }; FallbackReason::ALL.len()],
            fallbacks: [const { AtomicU64::new(0) }; FALLBACK_SLOTS],
            timings_ns: [const { AtomicU64::new(0) }; ObsTiming::ALL.len()],
            identity: relax_session::sync::Mutex::new(None),
            memory: relax_session::sync::Mutex::new(None),
        }
    }

    /// Only the program Unit registers its window. Do not scan unused address space.
    pub(in crate::jit) fn watch_exec(&self, base: u64, next: u64, end: u64) {
        if base != 0 && self.exec_base.load(std::sync::atomic::Ordering::Acquire) == base {
            self.exec_next.fetch_max(next, Relaxed);
            return;
        }
        self.exec_next.store(next, Relaxed);
        self.exec_end.store(end, Relaxed);
        self.exec_base.store(base, std::sync::atomic::Ordering::Release);
    }

    #[inline]
    pub(in crate::jit) fn note_exec_range(&self, start: u64, end: u64) {
        if end <= self.exec_end.load(Relaxed) && start >= self.exec_base.load(Relaxed) {
            self.exec_next.fetch_max(end, Relaxed);
        }
    }

    /// At launch.
    pub fn set_identity(&self, identity: ObsIdentity) {
        *self.identity.lock().unwrap_or_else(|e| e.into_inner()) = Some(identity);
    }

    /// The generations the run moved on to: a committed edit, a newly selected pool.
    pub fn set_generations(&self, source_gen: u64, pool_gen: u64) {
        let mut identity = self.identity.lock().unwrap_or_else(|e| e.into_inner());
        let identity = identity.get_or_insert_with(Default::default);
        (identity.source_gen, identity.pool_gen) = (source_gen, pool_gen);
    }

    /// The first launch names the path: a later unit of the process does not rename it.
    pub fn set_boot_path(&self, path: BootPath) {
        let _ = self.boot_path.compare_exchange(0, path as u8 + 1, Relaxed, Relaxed);
    }

    pub fn mark_first_present(&self) { self.first_present.store(true, Relaxed); }

    pub fn mark_settled(&self) { self.settled.store(true, Relaxed); }

    /// Room for the decisions on slots `0..slots`, at launch. The first call sizes it: a slot past
    /// the end is counted by reason only.
    pub fn reserve_symbols(&self, slots: u32) {
        self.symbols.get_or_init(|| crate::zone_alloc::kept_with(|| (0..slots).map(|_| AtomicU8::new(0)).collect()));
    }

    /// Every reserved slot that has no decision yet: `reason`.
    pub fn reject_undecided(&self, reason: RejectionReason) {
        let undecided = (0..).zip(self.symbols.get().into_iter().flatten()).filter(|(_, cell)| cell.load(Relaxed) == 0);
        self.record_rejections(undecided.map(|(slot, _)| slot), reason);
    }

    /// A slot without an identity (`u32::MAX`) is counted by reason only.
    pub fn record_decision(&self, slot: u32, decision: ObsDecision) {
        match decision {
            ObsDecision::Selected(reason) => self.record_selections([slot], reason),
            ObsDecision::Rejected(reason) => self.record_rejections([slot], reason),
        }
    }

    pub fn record_selections(&self, slots: impl IntoIterator<Item = u32>, reason: SelectionReason) {
        self.count_selections(self.decide(slots, ObsDecision::Selected(reason)), reason);
    }

    pub(in crate::jit) fn count_selections(&self, n: u64, reason: SelectionReason) {
        self.selections[reason as usize].fetch_add(n, Relaxed);
    }

    pub fn record_rejections(&self, slots: impl IntoIterator<Item = u32>, reason: RejectionReason) {
        self.count_rejections(self.decide(slots, ObsDecision::Rejected(reason)), reason);
    }

    pub(in crate::jit) fn count_rejections(&self, n: u64, reason: RejectionReason) {
        self.rejections[reason as usize].fetch_add(n, Relaxed);
    }

    fn decide(&self, slots: impl IntoIterator<Item = u32>, decision: ObsDecision) -> u64 {
        let symbols = self.symbols.get().map_or(&[][..], |s| s);
        let mut n = 0;
        for slot in slots {
            n += 1;
            if let Some(cell) = symbols.get(slot as usize) { cell.store(decision.byte(), Relaxed); }
        }
        n
    }

    /// Why `slot` has stored code, or has none.
    pub fn symbol_decision(&self, slot: u32) -> Option<ObsDecision> {
        ObsDecision::of(self.symbols.get()?.get(slot as usize)?.load(Relaxed))
    }

    pub fn record_fallback(&self, slot: Option<u32>, reason: FallbackReason) {
        self.fallback_reasons[reason as usize].fetch_add(1, Relaxed);
        let at = self.fallback_total.fetch_add(1, Relaxed);
        if let Some(cell) = self.fallbacks.get(at as usize) {
            cell.store(Fallback { slot, reason, decision: slot.and_then(|s| self.symbol_decision(s)) }.pack(), Relaxed);
        }
    }

    pub fn record_timing_ms(&self, timing: ObsTiming, ms: f64) {
        let ns = (ms * 1e6) as u64;
        let cell = &self.timings_ns[timing as usize];
        match timing {
            ObsTiming::WorstStall | ObsTiming::MaxDemand => cell.fetch_max(ns, Relaxed),
            _ => cell.fetch_add(ns, Relaxed),
        };
    }

    pub(crate) fn record_demand(&self, elapsed: std::time::Duration) {
        let ms = elapsed.as_secs_f64() * 1e3;
        self.record_timing_ms(ObsTiming::Demand, ms);
        self.record_timing_ms(ObsTiming::MaxDemand, ms);
        if elapsed.as_micros() >= 50 { self.inc_demand_ge_50us(1); }
    }

    /// Progress of a long deferred capture, without taking snapshot locks.
    pub(crate) fn dep_records_materialized(&self) -> u64 {
        self.counters.dep_records_materialized.load(Relaxed)
    }

    pub(crate) fn direct_installs(&self) -> u64 {
        self.counters.direct_installs.load(Relaxed)
    }

    /// What the next snapshots report as memory.
    pub fn record_memory(&self, memory: MemoryObs) {
        *self.memory.lock().unwrap_or_else(|e| e.into_inner()) = Some(memory);
    }

    /// Reads what was recorded. Counters still moving are each exact, not cut at one instant.
    pub fn snapshot(&self) -> ObsSnapshot {
        ObsSnapshot {
            identity: self.identity.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default(),
            boot_path: self.boot_path.load(Relaxed).checked_sub(1).and_then(|p| BootPath::ALL.get(p as usize)).copied(),
            first_present: self.first_present.load(Relaxed),
            settled: self.settled.load(Relaxed),
            counters: self.counters.load(),
            selections: counted(SelectionReason::ALL, &self.selections),
            rejections: counted(RejectionReason::ALL, &self.rejections),
            fallback_reasons: counted(FallbackReason::ALL, &self.fallback_reasons),
            first_fallbacks: self.fallbacks.iter().filter_map(|w| Fallback::unpack(w.load(Relaxed))).collect(),
            memory: self.memory.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or_default(),
            timings_ns: std::array::from_fn(|i| self.timings_ns[i].load(Relaxed)),
        }
    }

    /// Back to an unrecorded run, for a new launch in this process. The symbol table keeps its size.
    pub fn reset(&self) {
        self.counters.clear();
        self.watch_exec(0, 0, 0);
        self.boot_path.store(0, Relaxed);
        self.first_present.store(false, Relaxed);
        self.settled.store(false, Relaxed);
        for cell in self.selections.iter().chain(&self.rejections).chain(&self.fallback_reasons).chain(&self.fallbacks).chain(&self.timings_ns) {
            cell.store(0, Relaxed);
        }
        self.fallback_total.store(0, Relaxed);
        for cell in self.symbols.get().into_iter().flatten() { cell.store(0, Relaxed); }
        *self.identity.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.memory.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Samples the memory and prints the run so far, at `barrier`. Never from a frame or a demand.
    pub fn emit(&self, barrier: &str) {
        self.record_memory(MemoryObs::sample());
        eprint!("{}", self.snapshot().format(barrier));
    }
}

/// The reasons that occurred, with how often.
fn counted<R: Copy>(all: &[R], counts: &[AtomicU64]) -> Vec<(R, u64)> {
    all.iter().zip(counts).map(|(&r, n)| (r, n.load(Relaxed))).filter(|&(_, n)| n != 0).collect()
}

/// The run as recorded. Only reasons that occurred are listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObsSnapshot {
    pub identity: ObsIdentity,
    pub boot_path: Option<BootPath>,
    pub first_present: bool,
    pub settled: bool,
    pub counters: ObsCounters,
    pub selections: Vec<(SelectionReason, u64)>,
    pub rejections: Vec<(RejectionReason, u64)>,
    pub fallback_reasons: Vec<(FallbackReason, u64)>,
    pub first_fallbacks: Vec<Fallback>,
    pub memory: MemoryObs,
    timings_ns: [u64; ObsTiming::ALL.len()],
}

impl ObsSnapshot {
    pub fn timing_ms(&self, timing: ObsTiming) -> f64 { self.timings_ns[timing as usize] as f64 / 1e6 }

    /// One `[jit-obs] barrier=.. run_id=.. group=.. key=value ..` line per group. Texts are quoted and
    /// escaped, lists are `[a:1,b:2]` without spaces.
    pub fn format(&self, barrier: &str) -> String {
        let mut out = String::new();
        for &group in ObsGroup::ALL {
            let _ = write!(out, "[jit-obs] barrier={barrier:?} run_id={} group={}", self.identity.run_id, group.name());
            let _ = self.write_group(group, &mut out);
            out.push('\n');
        }
        out
    }

    fn write_group(&self, group: ObsGroup, out: &mut String) -> fmt::Result {
        match group {
            ObsGroup::Identity => {
                let i = &self.identity;
                write!(out, " app={:?} target={:?} source_gen={} pool_gen={} fixture_id={:?}", i.app, i.target, i.source_gen, i.pool_gen, i.fixture_id)?;
            }
            ObsGroup::Lifecycle => write!(out, " boot_path={} first_present={} settled={}",
                self.boot_path.map_or("unset", BootPath::name), self.first_present, self.settled)?,
            ObsGroup::Memory => self.memory.write(out)?,
            ObsGroup::Timing => for &t in ObsTiming::ALL { write!(out, " {}={:.3}", t.name(), self.timing_ms(t))?; },
            ObsGroup::Execution | ObsGroup::Frontend | ObsGroup::Bindings | ObsGroup::Storage | ObsGroup::Threading => {}
        }
        self.counters.write(group, out)?;
        if group == ObsGroup::Execution {
            write_list(out, "fallback_reasons", self.fallback_reasons.iter().map(|&(r, n)| (r.name(), n)))?;
            write_list(out, "selected", self.selections.iter().map(|&(r, n)| (r.name(), n)))?;
            write_list(out, "rejected", self.rejections.iter().map(|&(r, n)| (r.name(), n)))?;
            write_list(out, "first_fallbacks", self.first_fallbacks.iter().map(|f| (
                f.slot.map_or_else(|| "none".to_string(), |s| s.to_string()),
                format!("{}:{}", f.reason.name(), f.decision.map_or("unknown", ObsDecision::name)),
            )))?;
        }
        Ok(())
    }
}

fn write_list<K: fmt::Display, V: fmt::Display>(out: &mut String, name: &str, rows: impl Iterator<Item = (K, V)>) -> fmt::Result {
    write!(out, " {name}=[")?;
    for (i, (k, v)) in rows.enumerate() {
        write!(out, "{}{k}:{v}", if i == 0 { "" } else { "," })?;
    }
    out.write_char(']')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zone_alloc::ArenaStats;

    fn zones(resident: Option<usize>) -> ZoneMemorySnapshot {
        let arena = |n: usize, resident_bytes: Option<usize>| ArenaStats {
            mem_valid: resident_bytes.is_some(), live_bytes: n, committed_bytes: 4 * n, resident_bytes, ..Default::default()
        };
        ZoneMemorySnapshot { mem_valid: resident.is_some(), burst: arena(10, Some(20)), compiler: arena(100, resident),
            slots: arena(30, Some(40)), total: ArenaStats::default() }
    }

    fn group<'a>(text: &'a str, name: &str) -> &'a str {
        text.lines().find(|l| l.contains(&format!(" group={name} "))).unwrap()
    }

    #[test]
    fn every_group_records_formats_and_resets() {
        let obs = HydrationObs::new();
        let blank = obs.snapshot();
        let text = blank.format("start");
        assert_eq!(text.lines().count(), ObsGroup::ALL.len());
        assert!(group(&text, "lifecycle").contains(" boot_path=unset first_present=false "), "{text}");
        assert!(group(&text, "memory").contains(" mem_valid=false compiler_arena_bytes=na "), "an unsampled run proves nothing: {text}");
        assert!(group(&text, "execution").contains(" fallback_reasons=[] "), "{text}");

        obs.set_identity(ObsIdentity { run_id: 7, app: "two words".into(), target: "host".into(), fixture_id: "g1\n".into(), ..Default::default() });
        obs.set_generations(3, 4);
        obs.set_boot_path(BootPath::PoolV2);
        obs.set_boot_path(BootPath::LegacySnap);
        obs.mark_first_present();
        obs.inc_frontend_requests(2);
        obs.inc_direct_installs(5);
        assert_eq!(obs.direct_installs(), 5);
        obs.inc_crates_visited(6);
        obs.inc_slots_bound(7);
        obs.inc_legacy_reads(8);
        obs.inc_ui_blocking_waits(9);
        obs.inc_tier_promotions(10);
        obs.record_timing_ms(ObsTiming::Compile, 1.5);
        obs.record_timing_ms(ObsTiming::Compile, 2.0);
        obs.record_demand(std::time::Duration::from_micros(50));
        obs.record_demand(std::time::Duration::from_micros(49));
        obs.record_timing_ms(ObsTiming::WorstStall, 4.0);
        obs.record_timing_ms(ObsTiming::WorstStall, 3.0);
        obs.record_memory(MemoryObs::from(&zones(Some(50))));
        let snap = obs.snapshot();
        assert_eq!(snap, obs.snapshot(), "a snapshot changes nothing");
        let text = snap.format("first present");
        for (name, want) in [
            ("identity", " app=\"two words\" target=\"host\" source_gen=3 pool_gen=4 fixture_id=\"g1\\n\""),
            ("lifecycle", " boot_path=pool_v2 first_present=true settled=false frontend_requests=2 frontend_starts=0"),
            ("execution", " direct_installs=5 "),
            ("frontend", " crates_visited=6 "),
            ("bindings", " slots_bound=7 "),
            ("storage", " legacy_reads=8 "),
            ("memory", " mem_valid=true compiler_arena_bytes=400 compiler_arena_committed=400 compiler_arena_live=100 compiler_arena_rss=50 burst_rss=20 kept_rss=na slots_rss=40 exec_rss=na"),
            ("threading", " ui_blocking_waits=9 "),
            ("execution", " demand_ge_50us=1 "),
            ("timing", " demand_ms=0.099 max_demand_ms=0.050 "),
            ("timing", " compile_ms=3.500 "),
            ("timing", " worst_stall_ms=4.000 "),
            ("timing", " tier_promotions=10"),
        ] {
            let line = group(&text, name);
            assert!(line.starts_with("[jit-obs] barrier=\"first present\" run_id=7 group="), "{line}");
            assert!(line.contains(want), "{name} lacks {want:?}: {line}");
        }
        obs.reset();
        assert_eq!(obs.snapshot(), blank);
    }

    #[test]
    fn memory_is_valid_only_if_every_arena_is() {
        let lost = MemoryObs::from(&zones(None));
        assert!(!lost.mem_valid);
        assert_eq!((lost.compiler_arena_rss, lost.burst_rss), (None, Some(20)), "an unknown residency is not zero");
        let live = crate::zone_alloc::memory_snapshot();
        assert_eq!(MemoryObs::from(&live).mem_valid, live.mem_valid);
        let sampled = MemoryObs::sample();
        assert_eq!(sampled.compiler_arena_bytes, sampled.compiler_arena_committed);
        assert!(sampled.peak_rss >= sampled.total_process_rss.filter(|_| sampled.peak_rss.is_some()));
    }

    #[test]
    fn a_fallback_names_the_slot_and_why_it_had_no_code() {
        let obs = HydrationObs::new();
        obs.record_decision(1, ObsDecision::Rejected(RejectionReason::NoEntry));
        assert_eq!(obs.symbol_decision(1), None, "unreserved slots are only counted");
        obs.reserve_symbols(4);
        obs.record_selections([0, 3], SelectionReason::Prelinked);
        obs.reject_undecided(RejectionReason::Unreached);
        assert_eq!(obs.snapshot().rejections, [(RejectionReason::Unreached, 2), (RejectionReason::NoEntry, 1)]);
        assert_eq!(obs.symbol_decision(0), Some(ObsDecision::Selected(SelectionReason::Prelinked)));
        for &r in SelectionReason::ALL {
            obs.record_decision(2, ObsDecision::Selected(r));
            assert_eq!(obs.symbol_decision(2), Some(ObsDecision::Selected(r)));
        }
        for &r in RejectionReason::ALL {
            obs.record_decision(3, ObsDecision::Rejected(r));
            assert_eq!(obs.symbol_decision(3), Some(ObsDecision::Rejected(r)));
        }
        obs.record_decision(3, ObsDecision::Rejected(RejectionReason::NotCarried));
        obs.record_decision(9, ObsDecision::Rejected(RejectionReason::NoKey));
        for (slot, reason) in [(Some(3), FallbackReason::ColdSlot), (Some(9), FallbackReason::LinkFailed), (None, FallbackReason::HostRequest)] {
            obs.record_fallback(slot, reason);
        }
        let snap = obs.snapshot();
        assert_eq!(snap.first_fallbacks, [
            Fallback { slot: Some(3), reason: FallbackReason::ColdSlot, decision: Some(ObsDecision::Rejected(RejectionReason::NotCarried)) },
            Fallback { slot: Some(9), reason: FallbackReason::LinkFailed, decision: None },
            Fallback { slot: None, reason: FallbackReason::HostRequest, decision: None },
        ]);
        let text = snap.format("exit");
        let line = group(&text, "execution");
        assert!(line.contains(" fallback_reasons=[cold_slot:1,host_request:1,link_failed:1] "), "{line}");
        assert!(line.ends_with(" first_fallbacks=[3:cold_slot:not_carried,9:link_failed:unknown,none:host_request:unknown]"), "{line}");

        // Concurrent misses past the kept ones: every one is counted, none displaces an earlier one.
        std::thread::scope(|s| for _ in 0..4 {
            s.spawn(|| for _ in 0..FALLBACK_SLOTS { obs.record_fallback(Some(2), FallbackReason::ColdSlot); });
        });
        let snap = obs.snapshot();
        assert_eq!(snap.first_fallbacks.len(), FALLBACK_SLOTS);
        assert_eq!(snap.first_fallbacks[0].slot, Some(3));
        assert_eq!(snap.fallback_reasons[0], (FallbackReason::ColdSlot, 4 * FALLBACK_SLOTS as u64 + 1));
        obs.reset();
        assert_eq!((obs.snapshot().first_fallbacks.len(), obs.symbol_decision(3)), (0, None));
    }
}
