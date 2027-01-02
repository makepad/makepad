// ported from N:rustc_middle/src/ty/instance.rs @8d1a764
// ported from N:rustc_trait_selection/src/traits/vtable.rs @8d1a764
//! The live image: executable memory, the per-function patch table with lazy
//! stubs, the host runtime (formatting, panics, faults, hang watchdog) and the
//! compile-on-first-call path.

#[path = "jit_queue.rs"]
mod queue;

pub mod cache_target;

include!("rt_abi.rs");

use relax_backend::rir::{SplitUnwindInfo, UnwindInfo};
use relax_codegen::patched::{OutlineBody, OutlinedPart};
use relax_types::next_solver::TraitRef;
use relax_types::instance::{Instance, InstanceKind, ShimKind};
use relax_types::consts::GenericArg;
use crate::lang_items::LangItem;
use crate::lower::fn_name;
use crate::program::{DefId, DefKind, Program};
use crate::tcx::Tcx;
use crate::typeck::{Body, Res};
use crate::types::{TyId, TyKind};

// JIT lowering includes promoted expressions and retries with folding disabled.
// Every such context must assemble for the receiver before the first instruction.
struct Lcx;

impl Lcx {
    fn new<'a>(u: &'a Unit, body: &'a Body, name: String, slot: u32) -> crate::lower::Lcx<'a> {
        let mut cx = crate::lower::Lcx::new(u, body, name, slot);
        if u.cache_target_only {
            use relax_backend::asm::{Format, TargetArch};
            use relax_session::options::CheckTarget;
            cx.asm_target = match u.prog.session.options.check_target {
                CheckTarget::LinuxArm64 => Some((TargetArch::Arm64, Format::Elf)),
                CheckTarget::LinuxX64 => Some((TargetArch::X64, Format::Elf)),
                _ => None,
            };
        }
        cx
    }
}

// arch backend dispatch (arm64 lane): both backends expose the same API; the OS services the
// runtime needs are in crate::os (one module per concern)
#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as x64;

#[cfg(not(target_arch = "aarch64"))]
use relax_backend::x64;

use crate::os;
use crate::owner;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

/// A slot. Its own heap data lives in the unit-lifetime slot arena, separately from the
/// front-end state a settle rebuild drops. RIR is disposable compiler state; slot call lists,
/// identities, maps, history and speculative code never pin its chunks (placement only).
/// One cache line: what a warm pool slot needs is inline, the compiler's state is boxed (`meta`).
pub struct FnEntry {
    pub code: u64,
    /// When the slot first had code in this process (Unix ns; 0 = never): installed on its first
    /// call (a lazy compile or cache link, a speculative build taken by that call), from the
    /// startup image, a seeded build ahead, an O3 install or a borrowed twin's code. The fn cannot
    /// run before it has code, so its first call is never earlier (RELAX_LIVE_LOG edit `items`).
    pub first_code_ns: AtomicU64,
    /// Fixed after naming; an unnamed startup slot gets its whole name replaced on decode.
    /// None: no name (an unnamed pool slot allocates nothing).
    pub name: Option<std::sync::Arc<str>>,
    /// The compiler's state of the slot, allocated in the slot arena on its first write
    /// (`meta_mut`). None on every warm pool slot until the compiler touches it.
    pub meta: Option<Box<FnCompilerMeta>>,
    pub code_len: u32,
    pub file: u32,
    /// Referencing Call(Fn) / FnAddr sites in every built O1 body, plus one
    /// permanent reference for an escaping entry address. Updated on the owner thread.
    pub refs: u32,
    /// bumped by every install and rollback: a O3 build of an older version is dropped
    pub version: u32,
    /// The `F_*` bits: flags read and written by any thread (`is_o3`, `set_o3`, ...).
    atomic_flags: AtomicU32,
    /// The `P_*` bits: flags of the owner thread (`is_compiled`, `set_compiled`, ...).
    flags: u16,
}

const _: () = assert!(std::mem::size_of::<FnEntry>() <= 64);

/// A slot's compiler state: what builds, tiering, speculation and live patches keep. Every field
/// is at its default on a slot the compiler never touched (`FnEntry::meta`).
pub struct FnCompilerMeta {
    pub key: FnKey,
    /// the slots this fn's lowered body calls (before inlining; set by its preparation): a
    /// callee that calls its caller back is never inlined into it (inline_cycle)
    pub calls: Box<[u32]>,
    pub(crate) build: Option<Box<FnBuildState>>,
}

/// A named slot in the unlinked walk has an identity and callees, but
/// never installs code. Allocate the live compiler's state on first write.
pub struct FnBuildState {
    pub pc_map: PcMap,
    /// Allocated in the slot arena only when code history or an inlining caller is recorded.
    pub history: Option<Box<SlotHistory>>,
    /// optimised RIR (input to inlining into callers, tier-up, recompiles)
    /// shared: O3 builds snapshot callees' RIR and optimise off the unit
    pub rir: Option<std::sync::Arc<relax_backend::rir::Func>>,
    /// One slot per site (duplicates matter). Kept when RIR is evicted/invalidated so
    /// a rebuild subtracts the old body's contributions before adding its new ones.
    rir_refs: Box<[u32]>,
    /// the last build's error (a failed build is not retried until the source changes:
    /// callers inlining it would otherwise rebuild it over and over)
    pub build_err: Option<Box<str>>,
    /// cpu ns of this slot's own RIR build (type check, lower, opt; nested builds excluded)
    /// and of its codegen -- RELAX_COMPILE_REPORT
    pub build_ns: u64,
    pub cg_ns: u64,
    /// code a speculative build made ahead of the first call, installed by that call
    pub spec: Option<Box<SpecCode>>,
    pub patch_gen: u32,
    /// SPCS (lower/shape.rs): `Some(phys)` while this slot runs exemplar `phys`'s code (its slot word
    /// follows `phys`'s: `Unit::propagate_aliases`), with no code or `CodeTables` entry of its own.
    /// Single hop: `fns[phys].alias_of` is None. Owner thread.
    pub alias_of: Option<u32>,
    /// speculation: 0 none, 1 built ahead and not called (yet), 2 built ahead and called
    pub spec_state: u8,
    /// speculation depth this slot was queued at (u8::MAX: not queued)
    pub spec_depth: u8,
    /// (instrument) the build that stored its RIR (RIR_OWN / RIR_BESIDE / RIR_TIER_UP): the inline
    /// state counter (INLINE_STATE) tells its callers' candidates apart by it
    pub rir_from: u8,
    /// While `rir` is an O2 build's full body: the slot's normal O1 RIR, the body callers below O2
    /// inline (inline_body). Kept when the full body replaces it, or built after it (once); read
    /// only while `rir` is full, so a reset of `rir` needs no reset of it.
    pub normal_rir: Option<std::sync::Arc<relax_backend::rir::Func>>,
    /// A baseline RIR's own lowering (its `Func::lowering`, moved here when it is stored): what its
    /// upgrade to normal RIR starts from. Replaced with the RIR, read only while that is baseline.
    pub lowering: Option<std::sync::Arc<relax_backend::rir::Func>>,
}

impl Default for FnCompilerMeta {
    fn default() -> Self {
        Self { key: unit::unnamed_key(), calls: Box::default(), build: None }
    }
}

impl std::ops::Deref for FnCompilerMeta {
    type Target = FnBuildState;
    fn deref(&self) -> &FnBuildState {
        self.build.as_deref().unwrap_or_else(|| &EMPTY_META.1)
    }
}

impl std::ops::DerefMut for FnCompilerMeta {
    fn deref_mut(&mut self) -> &mut FnBuildState {
        self.build.get_or_insert_with(|| crate::zone_alloc::slots_with(|| Box::new(FnBuildState::default())))
    }
}

impl Default for FnBuildState {
    fn default() -> Self {
        Self { pc_map: PcMap::default(), history: None, rir: None, rir_refs: Box::default(),
            build_err: None, build_ns: 0, cg_ns: 0, spec: None, patch_gen: 0, alias_of: None,
            spec_state: 0, spec_depth: u8::MAX, rir_from: RIR_OWN, normal_rir: None, lowering: None }
    }
}

/// What `FnEntry::meta` reads for a slot without compiler state.
static EMPTY_META: std::sync::LazyLock<(FnCompilerMeta, FnBuildState)> = std::sync::LazyLock::new(Default::default);

impl FnEntry {
    /// The slot's compiler state (the defaults when it has none).
    #[inline]
    pub fn meta(&self) -> &FnCompilerMeta {
        match &self.meta {
            Some(m) => m,
            None => &EMPTY_META.0,
        }
    }

    /// The slot's compiler state, allocated in the slot arena on first use.
    #[inline]
    pub fn meta_mut(&mut self) -> &mut FnCompilerMeta {
        self.meta.get_or_insert_with(|| crate::zone_alloc::slots_with(|| Box::new(FnCompilerMeta::default())))
    }

    /// The slot's identity (`FnKey::Glue(GLUE_UNNAMED, _)` until it is named).
    #[inline]
    pub fn key(&self) -> &FnKey {
        &self.meta().key
    }

    /// The slot's name ("" when it has none, or while a mapped pool slot's stays unread).
    /// The fault handler reads it lock-free, so a pending name is never touched.
    #[inline]
    pub fn name(&self) -> &str {
        if self.is_name_pending(Ordering::Acquire) { return ""; }
        self.name.as_deref().unwrap_or("")
    }

    #[inline]
    pub fn patch_gen(&self) -> u32 {
        self.meta.as_ref().map_or(0, |m| m.patch_gen)
    }

    #[inline]
    pub fn alias_of(&self) -> Option<u32> {
        self.meta.as_ref().and_then(|m| m.alias_of)
    }

    /// Clearing a slot without compiler state allocates none.
    #[inline]
    pub fn set_alias_of(&mut self, phys: Option<u32>) {
        if phys.is_some() || self.meta.is_some() {
            self.meta_mut().alias_of = phys;
        }
    }

    #[inline]
    fn set_atomic_flag(&self, bit: u32, on: bool, order: Ordering) -> bool {
        let old = if on { self.atomic_flags.fetch_or(bit, order) } else { self.atomic_flags.fetch_and(!bit, order) };
        old & bit != 0
    }

    #[inline]
    fn set_plain_flag(&mut self, bit: u16, on: bool) {
        if on { self.flags |= bit } else { self.flags &= !bit }
    }
}

/// `FnEntry`'s atomic flags: per flag its bit, its read (`$get(order)`), its write (`$set(on,
/// order)`) and, where a caller needs the old value, its swap (`$swap(on, order) -> old`).
macro_rules! fn_atomic_flags {
    ($($(#[$doc:meta])* $bit:ident = $n:literal, $get:ident, $set:ident $(, $swap:ident)?;)*) => {
        impl FnEntry {
            $(
                $(#[$doc])*
                const $bit: u32 = 1 << $n;
                #[inline]
                pub fn $get(&self, order: Ordering) -> bool { self.atomic_flags.load(order) & Self::$bit != 0 }
                #[inline]
                pub fn $set(&self, on: bool, order: Ordering) { self.set_atomic_flag(Self::$bit, on, order); }
                $(
                    #[inline]
                    pub fn $swap(&self, on: bool, order: Ordering) -> bool { self.set_atomic_flag(Self::$bit, on, order) }
                )?
            )*
        }
    };
}

/// `FnEntry`'s owner-thread flags: per flag its bit, its read (`$get()`) and its write (`$set(on)`).
macro_rules! fn_plain_flags {
    ($($(#[$doc:meta])* $bit:ident = $n:literal, $get:ident, $set:ident;)*) => {
        impl FnEntry {
            $(
                $(#[$doc])*
                const $bit: u16 = 1 << $n;
                #[inline]
                pub fn $get(&self) -> bool { self.flags & Self::$bit != 0 }
                #[inline]
                pub fn $set(&mut self, on: bool) { self.set_plain_flag(Self::$bit, on); }
            )*
        }
    };
}

fn_atomic_flags! {
    /// That first code came through the lazy stub, so its time is the first call's; else it came
    /// ahead of any call (the first call is at or after it, or never was).
    F_FIRST_BY_CALL = 0, is_first_by_call, set_first_by_call, swap_first_by_call;
    /// entry() is also used by concurrent lowering (vtables), so it publishes the
    /// extra reference atomically; sync_entry_ref folds it into refs under the lock.
    F_ENTRY_REF = 1, is_entry_ref, set_entry_ref;
    /// a pipelined build is optimising / generating this slot off the unit (compile_split)
    F_INFLIGHT = 2, is_inflight, set_inflight;
    /// Explicit trace/hint seed (spec_seed): use baseline even if its build starts after present;
    /// its result built ahead never expires (note_spec_built).
    F_BASELINE_HINT = 3, is_baseline_hint, set_baseline_hint;
    /// a Relax core fn called by `// relax: hot` code: compiled like it (marked_hot)
    F_HOT_HINT = 4, is_hot_hint, set_hot_hint;
    /// Cache tier for installs in a fork child, where no O2 queue is consulted.
    F_CACHED_O2 = 5, is_cached_o2, set_cached_o2;
    /// O3 code is installed (built or linked): O2 builds must not replace it
    F_O3 = 6, is_o3, set_o3;
    /// An installed non-profiled O3 body that may still graduate through PGO.
    F_O3_BASELINE = 7, is_o3_baseline, set_o3_baseline, swap_o3_baseline;
    /// its installed code is baseline code (note_base) that has not kept running yet (base_running)
    F_BASE_CODE = 8, is_base_code, set_base_code, swap_base_code;
    /// SPEC-V: the body was built (and may run) without a clean borrow-check verdict: baseline code,
    /// `noalias` dropped, no promotion and no inlining into verified code until the verdict is clean
    /// (`Unit::refresh_verified`).
    F_UNVERIFIED = 9, is_unverified, set_unverified, swap_unverified;
    /// Relaxed Rust D3: the slot's RIR was lowered with its verdict's run-time disjoint-index checks.
    F_D3_LOWERED = 10, is_d3_lowered, set_d3_lowered;
    /// a startup-image slot (or a callee its image code inlined): it ran in an earlier session, so
    /// before its first install here it is not never-run code (O3's walk builds its RIR, and keeps
    /// no call to it waiting for a first run that only a lazy install makes)
    F_RAN_BEFORE = 11, is_ran_before, set_ran_before;
    /// SPEC-V: its unverified-mode twin got code (a body whose callers ran unverified code)
    F_TWIN_RAN = 12, is_twin_ran, set_twin_ran, swap_twin_ran;
    /// A live patch replaced its body (`set_patched`): its patch flag is set, so the copies inlined
    /// before call the slot, and it is never inlined again (callee_attrs).
    F_PATCHED = 13, is_patched, set_patched, swap_patched;
    /// A mapped pool slot whose name stays in the page until the slot installs code
    /// (`Unit::name_pool_slots`). Cleared once, after the name is written.
    F_NAME_PENDING = 14, is_name_pending, set_name_pending;
    /// Inspect holds this slot at a particular tier or has installed edits.
    F_INSTRUMENTED = 15, is_instrumented, set_instrumented;
}

fn_plain_flags! {
    P_COMPILED = 0, is_compiled, set_compiled;
    P_ENTRY_REF_COUNTED = 1, is_entry_ref_counted, set_entry_ref_counted;
    P_BUILDING = 2, is_building, set_building;
    /// SPEC-V: a body with no code of its own whose slot word holds its twin's code until its own
    /// build (background) is installed (`Unit::borrow_twin`). Owner thread.
    P_BORROWED = 3, is_borrowed, set_borrowed;
}

impl FnEntry {
    /// Clears `P_BORROWED`; true: it was set.
    #[inline]
    pub fn take_borrowed(&mut self) -> bool {
        let was = self.is_borrowed();
        self.set_borrowed(false);
        was
    }
}

/// Per slot, what its builds took from other slots, each kind on its own list (sorted, each slot
/// once, on the kept heap). A body inlined is a copy: its slot keeps the host on its copy record
/// too (`SlotHistory::inlined_into`). An answer read from a callee (nounwind, nocapture) is no
/// copy: only these lists name it, so a caller of thousands of callees that cannot unwind is not
/// on thousands of copy records.
#[derive(Default)]
pub struct DepGraph {
    /// the slots whose body the caller's RIR or code inlined (never an answer alone)
    pub inlined: crate::fxhash::HashMap<u32, Vec<u32>>,
    // Writers have exclusive access. An immutable reader takes the pending
    // batch once, publishing the merged maps for all subsequent readers.
    linked_facts: std::sync::Mutex<LinkedFacts>,
    summaries: std::sync::OnceLock<SummaryDeps>,
    /// the bodies whose summary (`IpSummary`) the caller's O3 build stood on: the callees it
    /// kept calls to with a fact, and every body those summaries were made from
    pub ip_summary: crate::fxhash::HashMap<u32, Vec<u32>>,
    /// A live session's backstop for hosts linked from the disk cache or the startup image whose
    /// nounwind answers reach, through callees not compiled this session, into a workspace file:
    /// that file's path hash (`file_path_hash`) -> the hosts (sorted). Empty in a run without
    /// edits and for code built this session.
    pub summary_file_hosts: crate::fxhash::HashMap<u64, Vec<u32>>,
}

#[derive(Default)]
pub(crate) struct SummaryDeps {
    /// the callees whose nounwind answer was true when the caller was built, kept as calls
    pub(crate) nounwind: crate::fxhash::HashMap<u32, Vec<Callee>>,
    /// the bodies read for a callee's nocapture answer (every body the answer read)
    pub(crate) nocapture: crate::fxhash::HashMap<u32, Vec<Callee>>,
}

#[derive(Default)]
struct LinkedFacts {
    previous: SummaryDeps,
    rows: Vec<FactRow>,
    inputs: Vec<Callee>,
}

struct FactRow {
    host: u32,
    start: usize,
    nounwind: usize,
    nocapture: usize,
}

impl LinkedFacts {
    fn fold(self, u: &Unit) -> SummaryDeps {
        let Self { mut previous, mut rows, inputs } = self;
        rows.sort_unstable_by_key(|r| r.host);
        let _keep = crate::zone_alloc::kept();
        for group in rows.chunk_by(|a, b| a.host == b.host) {
            let host = group[0].host;
            for (map, unwind) in [(&mut previous.nounwind, true), (&mut previous.nocapture, false)] {
                let mut deps = group.iter().flat_map(|r| {
                    let mid = r.start + r.nounwind;
                    if unwind { &inputs[r.start..mid] } else { &inputs[mid..mid + r.nocapture] }
                }).map(|&c| u.resolve_callee(c)).filter(|&c| c.as_slot() != Some(host)).peekable();
                if deps.peek().is_none() { continue; }
                let row = map.entry(host).or_default();
                row.extend(deps);
                row.sort_unstable();
                row.dedup();
            }
        }
        previous
    }
}

impl DepGraph {
    /// A source file's identity in `summary_file_hosts`: the same for every session and process.
    pub fn file_path_hash(path: &str) -> u64 {
        let mut h = relax_session::sip::Sip128::new();
        h.str(path);
        h.finish128() as u64
    }

    fn record<T: Ord + Copy + From<u32>>(map: &mut crate::fxhash::HashMap<u32, Vec<T>>, caller: u32, deps: impl IntoIterator<Item = T>) {
        let mut deps = deps.into_iter().filter(|&d| d != T::from(caller)).peekable();
        if deps.peek().is_none() {
            return;
        }
        let _k = crate::zone_alloc::kept();
        let e = map.entry(caller).or_default();
        for d in deps {
            if let Err(k) = e.binary_search(&d) {
                e.insert(k, d);
            }
        }
    }

    pub fn record_inlined(&mut self, caller: u32, deps: impl IntoIterator<Item = u32>) {
        Self::record(&mut self.inlined, caller, deps);
    }

    fn summaries_mut(&mut self) -> &mut SummaryDeps {
        if let Some(deps) = self.summaries.get_mut() { return deps; }
        &mut self.linked_facts.get_mut().unwrap_or_else(|e| e.into_inner()).previous
    }

    pub fn record_nounwind(&mut self, caller: u32, deps: impl IntoIterator<Item = u32>) {
        Self::record(&mut self.summaries_mut().nounwind, caller, deps.into_iter().map(Callee::from_slot));
    }

    pub fn record_nocapture(&mut self, caller: u32, deps: impl IntoIterator<Item = u32>) {
        Self::record(&mut self.summaries_mut().nocapture, caller, deps.into_iter().map(Callee::from_slot));
    }

    pub fn record_ip_summary(&mut self, caller: u32, deps: impl IntoIterator<Item = u32>) {
        Self::record(&mut self.ip_summary, caller, deps);
    }

    pub fn record_summary_files(&mut self, caller: u32, file_hashes: impl IntoIterator<Item = u64>) {
        let _k = crate::zone_alloc::kept();
        for h in file_hashes {
            let e = self.summary_file_hosts.entry(h).or_default();
            if let Err(k) = e.binary_search(&caller) {
                e.insert(k, caller);
            }
        }
    }

    pub fn inlined_of(&self, caller: u32) -> &[u32] {
        self.inlined.get(&caller).map_or(&[], |v| &v[..])
    }

    pub fn ip_summary_of(&self, caller: u32) -> &[u32] {
        self.ip_summary.get(&caller).map_or(&[], |v| &v[..])
    }

    pub fn summary_hosts_for_file(&self, file_hash: u64) -> &[u32] {
        self.summary_file_hosts.get(&file_hash).map_or(&[], |v| &v[..])
    }

    /// Heap bytes of (inlined, nounwind, nocapture with ip_summary, summary_file_hosts): a memory
    /// report's.
    pub(crate) fn mem_bytes(&self, deps: &SummaryDeps) -> (usize, usize, usize, usize) {
        fn of<K, T>(m: &crate::fxhash::HashMap<K, Vec<T>>) -> usize {
            m.capacity() * (std::mem::size_of::<(K, Vec<u32>)>() + 1) + m.values().map(|v| v.capacity() * 4).sum::<usize>()
        }
        (of(&self.inlined), of(&deps.nounwind), of(&deps.nocapture) + of(&self.ip_summary), of(&self.summary_file_hosts))
    }
}

/// Slots per `IpSummaryTable` segment (32 KiB of words).
const IP_SEG_SHIFT: usize = 12;
const IP_SEG_LEN: usize = 1 << IP_SEG_SHIFT;
/// `IpSummaryTable` word: the range is in the word's top two bytes (lo, hi; both below 256).
const IP_WORD_INLINE_RANGE: u64 = 1 << 11;
/// `IpSummaryTable` word: the range is in the side map.
const IP_WORD_WIDE_RANGE: u64 = 1 << 12;

/// A specialization belongs to its Unit and expires together with the
/// corresponding IP facts. Most units never populate this sparse table.
#[derive(Default)]
pub struct ContractSummaryTable {
    entries: std::sync::OnceLock<std::sync::RwLock<crate::fxhash::HashMap<u32, std::sync::Arc<relax_backend::rir::ContractWitness>>>>,
}

impl ContractSummaryTable {
    fn get(&self, slot: u32) -> Option<std::sync::Arc<relax_backend::rir::ContractWitness>> {
        self.entries.get()?.read().unwrap_or_else(|e| e.into_inner()).get(&slot).cloned()
    }

    fn set(&self, slot: u32, witness: relax_backend::rir::ContractWitness) -> std::sync::Arc<relax_backend::rir::ContractWitness> {
        let _keep = crate::zone_alloc::kept();
        let witness = std::sync::Arc::new(witness);
        self.entries.get_or_init(Default::default).write().unwrap_or_else(|e| e.into_inner()).insert(slot, witness.clone());
        witness
    }
}

/// The unit's callee summaries (`IpSummary`), one word per function slot: what an O3 build
/// reads for the calls it keeps (jit/optimize.rs `collect_ip_summaries`), kept until the slot's
/// RIR is replaced (`invalidate`) or a live patch lands (`clear_all`). A word: bits 0..=7 the
/// flags (0: no summary), 8..=10 the range's width (0 none, 1..=4: 1, 2, 4, 8 bytes), bit 11 /
/// 12 where the range is, 16..=47 the nocapture mask, 48..=55 / 56..=63 an inline range's lo /
/// hi. Untouched segments are not allocated; everything it allocates is on the kept heap (an
/// O3 job's arena ends with the job, the unit does not).
pub struct IpSummaryTable {
    pub contracts: ContractSummaryTable,
    segs: std::sync::RwLock<Vec<Option<Box<[AtomicU64; IP_SEG_LEN]>>>>,
    /// the ranges that do not fit a word (hi above 255)
    wide_ranges: std::sync::RwLock<crate::fxhash::HashMap<u32, (u64, u64)>>,
    /// per summarised slot, the callees whose summary gave its own a fact (sorted). Only ever
    /// grows until `clear_all`: a summary made again from a newer RIR may have stood on other
    /// bodies than the one a caller already read, and a caller's dependencies (`closure`) must
    /// cover both.
    inputs: std::sync::RwLock<crate::fxhash::HashMap<u32, Vec<u32>>>,
    /// counts `clear_all`s: a collection that read bodies before one stores nothing after it
    generation: AtomicU64,
}

impl Default for IpSummaryTable {
    fn default() -> Self {
        Self::new()
    }
}

impl IpSummaryTable {
    pub fn new() -> Self {
        IpSummaryTable { contracts: Default::default(), segs: Default::default(), wide_ranges: Default::default(), inputs: Default::default(), generation: AtomicU64::new(0) }
    }

    /// The summary stored for `slot`, None when there is none. A wide range whose entry is gone
    /// or whose word moved meanwhile (a concurrent `invalidate`) is left out.
    pub fn get(&self, slot: u32) -> Option<relax_backend::rir::IpSummary> {
        use relax_backend::rir::{IpSummary, IP_HAS_RANGE};
        let segs = self.segs.read().unwrap_or_else(|e| e.into_inner());
        let cell = &segs.get(slot as usize >> IP_SEG_SHIFT)?.as_ref()?[slot as usize & (IP_SEG_LEN - 1)];
        let w = cell.load(Ordering::Acquire);
        if w == 0 {
            return None;
        }
        let mut s = IpSummary { flags: (w & 0xff) as u16, nocapture_mask: (w >> 16) as u32, ..IpSummary::UNKNOWN };
        let bytes = match (w >> 8) & 7 {
            1 => 1,
            2 => 2,
            3 => 4,
            4 => 8,
            _ => 0,
        };
        let range = if w & IP_WORD_INLINE_RANGE != 0 {
            Some(((w >> 48) & 0xff, w >> 56))
        } else if w & IP_WORD_WIDE_RANGE != 0 {
            let r = self.wide_ranges.read().unwrap_or_else(|e| e.into_inner()).get(&slot).copied();
            r.filter(|_| cell.load(Ordering::Acquire) == w)
        } else {
            None
        };
        match range {
            Some((lo, hi)) if bytes != 0 => {
                s.ret_bytes = bytes;
                s.ret_lo = lo;
                s.ret_hi = hi;
            }
            _ => s.flags &= !IP_HAS_RANGE,
        }
        Some(s)
    }

    /// Stores `s` for `slot` (one without `IP_VALID` removes the slot's). A wide range is in the
    /// side map before the word that names it is; a slot stored over has no summary while its
    /// range changes (a reader's two loads of one word then bracket one range, also when the new
    /// word equals the old).
    pub fn set(&self, slot: u32, s: relax_backend::rir::IpSummary) {
        if !s.is_valid() {
            return self.invalidate(slot);
        }
        let _k = crate::zone_alloc::kept();
        let mut w = (s.flags as u64 & 0xff & !(relax_backend::rir::IP_HAS_RANGE as u64)) | ((s.nocapture_mask as u64) << 16);
        let mut wide = None;
        if let Some((bytes, lo, hi)) = s.return_range() {
            let code = match bytes {
                1 => 1u64,
                2 => 2,
                4 => 3,
                _ => 4,
            };
            w |= relax_backend::rir::IP_HAS_RANGE as u64 | (code << 8);
            if hi <= 0xff {
                w |= IP_WORD_INLINE_RANGE | (lo << 48) | (hi << 56);
            } else {
                w |= IP_WORD_WIDE_RANGE;
                wide = Some((lo, hi));
            }
        }
        let (seg, at) = (slot as usize >> IP_SEG_SHIFT, slot as usize & (IP_SEG_LEN - 1));
        {
            let segs = self.segs.read().unwrap_or_else(|e| e.into_inner());
            if segs.get(seg).is_none_or(|x| x.is_none()) {
                drop(segs);
                let mut segs = self.segs.write().unwrap_or_else(|e| e.into_inner());
                if segs.len() <= seg {
                    segs.resize_with(seg + 1, || None);
                }
                if segs[seg].is_none() {
                    let words: Box<[AtomicU64]> = (0..IP_SEG_LEN).map(|_| AtomicU64::new(0)).collect();
                    segs[seg] = words.try_into().ok();
                }
            }
        }
        {
            let segs = self.segs.read().unwrap_or_else(|e| e.into_inner());
            if let Some(Some(words)) = segs.get(seg) {
                words[at].store(0, Ordering::Release);
            }
        }
        match wide {
            Some(r) => {
                self.wide_ranges.write().unwrap_or_else(|e| e.into_inner()).insert(slot, r);
            }
            None => self.drop_wide(slot),
        }
        let segs = self.segs.read().unwrap_or_else(|e| e.into_inner());
        if let Some(Some(words)) = segs.get(seg) {
            words[at].store(w, Ordering::Release);
        }
    }

    fn drop_wide(&self, slot: u32) {
        if !self.wide_ranges.read().unwrap_or_else(|e| e.into_inner()).is_empty() {
            self.wide_ranges.write().unwrap_or_else(|e| e.into_inner()).remove(&slot);
        }
    }

    /// Removes `slot`'s summary (its RIR was replaced: `Unit::set_rir`): the word first, then
    /// its wide range.
    pub fn invalidate(&self, slot: u32) {
        if let Some(entries) = self.contracts.entries.get() {
            entries.write().unwrap_or_else(|e| e.into_inner()).remove(&slot);
        }
        {
            let segs = self.segs.read().unwrap_or_else(|e| e.into_inner());
            let Some(Some(words)) = segs.get(slot as usize >> IP_SEG_SHIFT) else { return };
            if words[slot as usize & (IP_SEG_LEN - 1)].swap(0, Ordering::AcqRel) == 0 {
                return;
            }
        }
        self.drop_wide(slot);
    }

    /// Removes every summary and what each was made from (a live patch: a summary may have
    /// stood, through other summaries, on a body that changed). Cost: the allocated segments.
    pub fn clear_all(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(entries) = self.contracts.entries.get() {
            entries.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
        for seg in self.segs.read().unwrap_or_else(|e| e.into_inner()).iter().flatten() {
            for w in seg.iter() {
                w.store(0, Ordering::Release);
            }
        }
        self.wide_ranges.write().unwrap_or_else(|e| e.into_inner()).clear();
        self.inputs.write().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// How many times the table was cleared (`clear_all`).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// `slot`'s summary stood on the summaries of `deps`.
    pub fn note_inputs(&self, slot: u32, deps: &[u32]) {
        if deps.iter().all(|&d| d == slot) {
            return;
        }
        let _k = crate::zone_alloc::kept();
        let mut g = self.inputs.write().unwrap_or_else(|e| e.into_inner());
        let e = g.entry(slot).or_default();
        for &d in deps {
            if d != slot {
                if let Err(k) = e.binary_search(&d) {
                    e.insert(k, d);
                }
            }
        }
    }

    /// `roots` and every slot their summaries stood on, through `note_inputs` (sorted, each
    /// once): the bodies a build that read the roots' summaries depends on.
    pub fn closure(&self, roots: impl IntoIterator<Item = u32>) -> Vec<u32> {
        let g = self.inputs.read().unwrap_or_else(|e| e.into_inner());
        let mut seen: crate::fxhash::HashSet<u32> = Default::default();
        let mut work: Vec<u32> = roots.into_iter().filter(|&r| seen.insert(r)).collect();
        let mut out = work.clone();
        while let Some(s) = work.pop() {
            for &d in g.get(&s).map_or(&[][..], |v| &v[..]) {
                if seen.insert(d) {
                    out.push(d);
                    work.push(d);
                }
            }
        }
        out.sort_unstable();
        out
    }
}

impl Unit {
    /// The slots whose body a build of `id` inlined, directly (the disk cache's copy list).
    #[allow(dead_code)] // (the disk cache's records read these: lane MEM-2)
    pub(crate) fn direct_inlined_deps(&self, id: u32) -> &[u32] {
        self.fact_deps.inlined_of(id)
    }

    pub(crate) fn summary_deps(&self) -> &SummaryDeps {
        self.fact_deps.summaries.get_or_init(|| {
            let log = std::mem::take(&mut *self.fact_deps.linked_facts.lock().unwrap_or_else(|e| e.into_inner()));
            log.fold(self)
        })
    }

    /// The callees whose nounwind answer a build of `id` stood on, directly.
    #[allow(dead_code)] // (the disk cache's records read these: lane MEM-2)
    pub(crate) fn direct_nounwind_deps(&self, id: u32) -> &[Callee] {
        self.summary_deps().nounwind.get(&id).map_or(&[], |v| &v[..])
    }

    /// The bodies a build of `id` read for a callee's nocapture answer.
    #[allow(dead_code)]
    pub(crate) fn direct_nocapture_deps(&self, id: u32) -> &[Callee] {
        self.summary_deps().nocapture.get(&id).map_or(&[], |v| &v[..])
    }

    /// The slots a build of `id` took an answer from without a copy (nounwind, then nocapture,
    /// then the bodies behind the callee summaries it read).
    #[allow(dead_code)]
    pub(crate) fn direct_summary_deps_callees(&self, id: u32) -> impl Iterator<Item = Callee> + '_ {
        self.direct_nounwind_deps(id).iter().copied().chain(self.direct_nocapture_deps(id).iter().copied()).chain(self.fact_deps.ip_summary_of(id).iter().copied().map(Callee::from_slot))
    }

    /// Code of `id` linked from the disk cache or the startup image stands on these answers, as
    /// its build did: they are on the record again without touching a copy record. In a live
    /// session `summary_file_hashes` (the workspace files its nounwind answers reach) are kept for
    /// the callees not compiled this session (reload::hosts_of).
    #[allow(dead_code)]
    pub(crate) fn restore_linked_summary_deps<T: Copy + Into<Callee>>(&mut self, id: u32, nounwind: &[T], nocapture: &[T], summary_file_hashes: &[u64]) {
        if !nounwind.is_empty() || !nocapture.is_empty() {
            let _keep = crate::zone_alloc::kept();
            let log = self.fact_deps.linked_facts.get_mut().unwrap_or_else(|e| e.into_inner());
            if log.rows.is_empty() {
                if let Some(deps) = self.fact_deps.summaries.take() { log.previous = deps; }
            }
            log.rows.push(FactRow { host: id, start: log.inputs.len(), nounwind: nounwind.len(), nocapture: nocapture.len() });
            log.inputs.extend(nounwind.iter().chain(nocapture).map(|&c| -> Callee { c.into() }));
        }
        if self.prog.session.options.live && !summary_file_hashes.is_empty() {
            self.fact_deps.record_summary_files(id, summary_file_hashes.iter().copied());
        }
    }
}

impl FnEntry {
    /// Reading an untouched slot's history never allocates.
    pub fn history(&self) -> &SlotHistory {
        static EMPTY: SlotHistory = SlotHistory::EMPTY;
        self.meta.as_ref().and_then(|m| m.history.as_deref()).unwrap_or(&EMPTY)
    }
}

#[path = "bmemo.rs"]
pub(crate) mod bmemo;

#[path = "settle_rebuild.rs"]
pub(crate) mod settle_rebuild;

/// Heaps (MEMSAFE.DESIGN.md: placement only, never lifetime -- every block is freed by its owner's
/// Drop). KEPT (system heap, built and grown under `zone_alloc::kept`): the Unit box, code tables,
/// fns/fn_map, consts, const_readers, body_deps, statics, sites/site_ix, rt/rs,
/// syms, start_order, vtables, locations, lit_data, provided*, slots, missing_stubs, patch_log,
/// forwards, kept_old/kept_at, tier-1 state, stats, errors and the scalars/addresses. COMPILER arena: prog, tcx, lay, bodies,
/// old_bodies, coro_*, spec_cached, the unwind/unpin/cycle/core-path memos, const_failed, cache,
/// front, ctfe_fn_bodies, query_errors, reload_*, closure_owners.
pub struct Unit {
    /// Private snapshot identity decoder. It has no native code, symbols or runtime registration.
    pub(crate) staging: bool,
    /// Only domain workers take this, for one crate's environment and preparation.
    pub(crate) domain_load: std::sync::Arc<std::sync::Mutex<()>>,
    /// Probe indices and slot numbers are local to the unit that compiled them.
    pub(crate) instruments: std::sync::OnceLock<std::sync::Arc<crate::inspect::patches::Instruments>>,
    pub hydrate: std::sync::Arc<HydrateGate>,
    /// The receivers the unmarked pool thunks share (`x64::write_receiver_thunk`), each in the
    /// code window: one per stretch of thunks a `b` reaches, permanent for the Unit.
    pub(crate) thunk_receivers: std::sync::Mutex<Vec<std::ops::Range<u64>>>,
    /// Reverse identities for the append-only CodeDB front. Moved with its Program at attachment.
    sparse_bindings: Option<Box<crate::cache::pool_bind::SparseBindings>>,
    pub(crate) hydrate_fail_stub: u64,
    /// the run's session: never replaced (a settle rebuild replaces `prog`), so any thread reads it
    /// without a front read (`unit_session`)
    pub session: std::sync::Arc<crate::Session>,
    pub query_errors: relax_types::infer::diagnostics::DiagCtxt,
    /// retired (retire_unit): an auxiliary unit going away mid-run (the proc-macro world);
    /// dropping it leaves the process-wide machinery (background borrowck, O3) alone
    pub retired: bool,
    /// Short-lived jobs reuse their compile inputs until the entire unit is released.
    /// Reclaiming individual bodies there only adds rebuild work to the load path.
    pub keep_compile_state: bool,
    /// An auxiliary unit (the proc-macro world): never the runtime's unit while a program's is
    /// (`adopt_runtime_unit`).
    pub aux: bool,
    /// Cached `global_allocator_static_of(&self.prog, self.aux)` keyed by `(root_crate, defs_len)`.
    /// Bypassed whenever `crate::reload::program_edits() != 0`.
    global_allocator_cache: std::sync::Mutex<Option<(u32, usize, Option<DefId>)>>,
    /// no-codegen mode: the unit's window of the precompiled slot pools (first global slot,
    /// slots), taken at its first slot (`nc_window`)
    nc_window: std::sync::OnceLock<(u32, u32)>,
    /// which slot's code holds a pc, and how its frames unwind (a leaf lock: panics, unwinding
    /// and faults read it on their own thread, without a unit call)
    pub code: std::sync::Arc<std::sync::RwLock<CodeTables>>,
    pub prog: Program,
    pub tcx: Tcx,
    /// provided crates (provided.rs): crate index -> its shims
    pub provided: Vec<(u32, crate::provided::ProvidedCrate)>,
    /// Whether the boot program binds a crate with a run op (`ProvidedCrate::runs_in_program`):
    /// only then is a domain's #[global_allocator] probed and routed to, and only then do the
    /// allocator shims check its blocks (core::heap `__rg_checked_*`). Fixed at `Unit::new`:
    /// code made unchecked stays so, and a crate bound later (`bind_added_provided`) does not
    /// route a domain through it.
    pub routes_allocator: bool,
    /// Loader static address ranges, built on the first unattributed constant pointer.
    pub(crate) provided_static_index: std::sync::OnceLock<crate::provided::SharedStaticIndex>,
    /// Path lookup for host drop shims shared by the record and bulk linkers.
    pub(crate) provided_drops: std::sync::OnceLock<crate::fxhash::HashMap<String, u64>>,
    /// their opaque types: drop shim address (0: no drop)
    pub provided_types: HashMap<DefId, u64>,
    /// their handle structs' field offsets as rustc lays them out, in declaration order (the
    /// `#[relax_api(handle)]` entry): the fields JIT code may reach there (provided_handle_field)
    pub provided_offsets: HashMap<DefId, &'static [u64]>,
    /// Why a provided type stayed opaque, recorded at binding and read only on a refusal.
    pub provided_layout_reasons: HashMap<DefId, String>,
    /// whether the two stds lay out String / Vec alike (provided::std_same): worked out on the
    /// first projection into an opaque handle's field that is neither plain data nor a handle
    provided_std_same: std::sync::OnceLock<Option<crate::provided::StdSame>>,
    /// types whose values cross the provided-crate boundary (provided::crossing_types): worked out
    /// on the first query (`provided_shared`), which only a provided-crate misuse makes
    provided_shared: std::sync::OnceLock<std::collections::HashSet<TyId>>,
    pub lay: crate::layout::Layouts,
    /// slots: created on any thread (fn_id from lowering), build state changed on the owner thread
    pub fns: crate::conc::AppendVec<FnEntry>,
    pub fn_map: crate::conc::MemoMap<FnKey, u32>,
    /// canonical drop plans (lower/drop_plan.rs): the plans `FnKey::Glue(GLUE_DROP_PLAN_BASE | plan, ())`
    /// slots name, and each planned type's canonical drop glue key
    pub drop_plans: crate::lower::drop_plan::DropPlanTable,
    /// SPCS reverse alias index: exemplar slot -> the slots running its code (`FnEntry::alias_of`).
    /// Kept with the slots (a settle rebuild keeps it). Owner thread.
    pub aliased_by: crate::fxhash::HashMap<u32, Vec<u32>>,
    /// SPCS: each generic definition's parameter usage summary (lower/shape.rs `param_summary`),
    /// made at the first compile of one of its instances. Moved out by a settle rebuild.
    pub param_summaries: crate::conc::MemoMap<DefId, std::sync::Arc<crate::lower::shape::MonoParamSummary>>,
    /// SPCS: the exemplar slot of each instance shape (lower/shape.rs). Owner thread; moved out by
    /// a settle rebuild.
    pub shape_pool: crate::lower::shape::ShapePool,
    /// the reload index of slots by definition / parent / file: built from the slots on the
    /// first query (a reload), kept current from then on; a run without a reload never builds it
    reload_slots: relax_session::sync::Mutex<Option<ReloadSlots>>,
    pub(crate) reload_rir: Option<std::collections::HashSet<u32>>,
    /// A patch's builds (live sessions, gate.rs): per slot, the digest of the RIR its new code was
    /// built from, noted at that code's install. The slot's own RIR may be gone by then (the RIR
    /// sweep drops a compiled slot's between the build and the install), and a digest read from it
    /// would name another build's anyway.
    pub(crate) built_digests: std::collections::HashMap<u32, std::sync::Arc<crate::gate::CodeDigest>>,
    pub(crate) reload_errors: std::collections::HashSet<u32>,
    pub(crate) reload_specs: std::collections::HashSet<u32>,
    /// the slots in flight (Fn::inflight)
    pub(crate) flights: std::collections::HashMap<u32, Flight>,
    pub(crate) flight_names: crate::fxhash::HashMap<u32, &'static str>,
    /// serialises slot creation (one entry per key, dense ids)
    fn_create: relax_session::sync::Mutex<unit::LazySlotCode>,
    pub consts: crate::fxhash::HashMap<(DefId, Vec<TyId>), u64>,
    /// hot reload: const -> the slots whose build read its value (folded into their code), so an
    /// edit of the const recompiles them (reload.rs)
    pub const_readers: relax_session::sync::Mutex<crate::fxhash::HashMap<DefId, Vec<u32>>>,
    /// per slot: the slots whose optimised RIR its RIR took in this run -- inlined bodies and
    /// callees answering nounwind true (a false answer assumes nothing of the body). Grows
    /// over rebuilds, never shrinks: code made from an earlier RIR names them too. The disk
    /// cache's dependency certificates are its transitive closure (cache.rs).
    pub body_deps: crate::fxhash::HashMap<u32, Vec<u32>>,
    /// What each slot's builds took from other slots, by kind (`DepGraph`): the bodies they
    /// inlined, the callees whose nounwind answer they stood on, and the bodies read for a
    /// callee's nocapture answer (tail_nocapture_facts, o3_nocapture_facts). A live edit of a
    /// callee builds the slots that stood on an answer of it again (reload::hosts_of) without
    /// their being on its copy record (`inlined_into`). Grows as `body_deps` does.
    pub fact_deps: DepGraph,
    /// The callee summaries O3 builds read (`IpSummaryTable`): made from the slots' RIR on
    /// demand, dropped per slot when its RIR is replaced and whole at a live patch.
    pub ip_summaries: IpSummaryTable,
    pub statics: OwnerStatics,
    /// Immutable data objects of static initializers that have a cache snapshot.
    rt_static_initials: crate::fxhash::HashMap<DefId, u64>,
    /// the certificates of the constants' and statics' values of this run (ConstCert; by
    /// constant and arguments, a static with none): an evaluation that reads one takes it in.
    /// A value with none here (made before any was kept, or by code) counts as made by code.
    pub const_certs: crate::fxhash::HashMap<(DefId, Vec<TyId>), ConstCert>,
    /// Cache keys (`KIND_CONST`) of fast-path cached values whose `ConstCert` decoding was
    /// deferred until a later CTFE evaluation actually reads them via `cert_note_value`.
    pub const_cert_keys: crate::fxhash::HashMap<(DefId, Vec<TyId>), u128>,
    /// `#[thread_local]` statics: where each thread's copy lives (thread_local_place)
    pub tls_places: crate::fxhash::HashMap<DefId, TlsPlace>,
    static_tls_layout: os::tls::StaticTlsLayout,
    /// the link sections laid out so far, by output section (sections.rs)
    pub(crate) sections: crate::fxhash::HashMap<String, crate::sections::Section>,
    /// While `place_data` populates `Cache::data_addr`, section member initializers are deferred
    /// here and drained immediately afterward so `init_static` hits `const_value_preplaced`.
    pub(crate) defer_section_inits: bool,
    pub(crate) pending_section_inits: Vec<(DefId, TyId, u64, u64)>,
    /// Non-section statics whose preplaced `place_data` object was matched during `words`
    /// without computing `tcx.const_ty` / `layout_of`: `(def, data_key, initial_addr, buf, size)`.
    pub(crate) pending_preplaced_statics: Vec<(DefId, u128, u64, u64, u64)>,
    pub sites: std::sync::Arc<relax_session::sync::Mutex<Vec<Site>>>,
    /// one site per (file, position, message): every inlined copy of a panic location is one
    /// site and one symbol, whatever the compile order (one constant pool word)
    site_ix: relax_session::sync::Mutex<crate::fxhash::HashMap<String, crate::fxhash::HashMap<(u32, u32), u64>>>,
    /// std's runtime-panic entry, scoped to this unit's program.
    panic_hook: std::sync::atomic::AtomicUsize,
    /// std's end of a panic of its program that a catch_unwind of rustc's ended (caller_panic_ended)
    payload_end: std::sync::atomic::AtomicUsize,
    /// std's default panic hook for this unit's program (relax_std_default_hook), 0 until asked
    std_default_hook: std::sync::atomic::AtomicUsize,
    pub rt: Rt,
    /// the runtime entries as symbols (what compiled code calls; see syms.rs)
    pub rs: RtSyms,
    /// every run-dependent value compiled code uses (syms.rs)
    pub syms: crate::syms::Syms,
    /// the disk cache of compiled code (cache.rs; RELAX_CACHE)
    pub cache: Option<Box<crate::cache::CacheCell>>,
    /// The main thread's installs before the first present, whose cache entries are encoded
    /// after it (Cache::defer_record), in install order. The front is the first
    /// install still awaiting admission. Whatever reads or replaces the cache's entries, or changes the sources
    /// the keys come from, drains them first (flush_cache_records).
    pending_cache_records: std::collections::VecDeque<Option<crate::cache::pool_record::Pending>>,
    /// Absolute position of the queue front, even across a concurrent flush.
    pending_cache_base: u64,
    /// Successful lazy calls, including the first use of a speculative build.
    /// The cache writer reads this after the per-slot flag is set.
    pool_calls: AtomicU64,
    /// Allocated only for a resident with a live writer.
    pool_writer: std::sync::OnceLock<Box<crate::lockfree::Sleepers>>,
    /// slots installed in the first seconds after main, in order (the disk cache's startup
    /// manifest for the next run)
    pub start_order: Vec<u32>,
    /// End of the observed boot, including post-present misses repaired before embedded O3 prewarm.
    pub(crate) observed_startup_len: usize,
    /// End of the imported recipe (observed prefix plus any static prediction).
    pub(crate) pool_order_len: usize,
    /// The last completed primary walk. Child packages have their own manifests.
    pub(crate) primary_reached: Vec<u32>,
    pub bodies: crate::fxhash::HashMap<u32, std::sync::Arc<Body>>,
    /// hot reload: checked bodies of older file versions, by (slot, file): closures those
    /// versions made are lowered from them (put_body)
    pub old_bodies: crate::fxhash::HashMap<(u32, u32), std::sync::Arc<Body>>,
    /// hot reload, for the report of a closure whose owner's body is gone: per replaced file
    /// version, what the edit that replaced it did with its closure owners (preserve_closure_bodies);
    /// the newest PRESERVE_LOG_VERSIONS versions'
    pub(crate) preserve_log: std::collections::VecDeque<(u32, PreserveLog)>,
    /// coroutine poll functions lowered to find their state layout (coro_frame): the build of
    /// the slot takes this RIR, so the layout callers saw and the code agree. Only a lowering that
    /// met no layout so far is here (PARTIAL_LAYOUTS): one that did is lowered again
    pub coro_rir: crate::conc::MemoMap<u32, relax_backend::rir::Func>,
    /// coroutine types whose body is being lowered for its layout (on the owner thread)
    pub coro_busy: relax_session::sync::Mutex<Vec<TyId>>,
    /// coroutine types lowered whose saved storage came from the layout so far of others (their
    /// blockers, busy or waiting themselves): no frame yet, lowered again once every blocker is
    /// framed (coro_wake); empty outside coro_frame. Shared, as coro_busy: a lowering ahead on a
    /// helper thread stops at one (frame_missing).
    pub coro_waiting: relax_session::sync::Mutex<Vec<(TyId, Vec<TyId>)>>,
    /// slots queued for speculation whose code the disk cache has: their worker links it and
    /// skips the type check ahead (a warm run checked ~11k bodies ahead it never used)
    pub spec_cached: crate::conc::MemoMap<u32, ()>,
    /// drop_may_unwind answers
    pub unwind_drop_cache: crate::conc::MemoMap<TyId, bool>,
    /// Principal keys and fn-pointer note strings shared by lowering workers.
    rt_note_names: crate::conc::MemoMap<RtNameKey, String>,
    /// Slots whose lowered body contains an indirect call without a call-site note.
    pub(crate) rt_unnoted: relax_session::sync::Mutex<crate::fxhash::HashSet<u32>>,
    /// (concrete type, dyn type) -> vtable address
    pub vtables: crate::conc::MemoMap<(TyId, TyId), u64>,
    /// vtable address -> the slots whose code makes trait objects with it: an unsizing coercion
    /// this run lowered, or code linked from the disk cache that names it (note_vtable_maker).
    /// What an impl's removal checks (reload.rs); code placed from the startup image is not here.
    pub vtable_makers: relax_session::sync::Mutex<crate::fxhash::HashMap<u64, Vec<u32>>>,
    /// static `Location` data per (file as `file!()` names it, line, col) (#[track_caller] arguments)
    pub locations: relax_session::sync::Mutex<crate::fxhash::HashMap<(String, u32, u32), u64>>,
    /// constants whose evaluation failed (reported once, not re-run per use)
    pub const_failed: std::collections::HashSet<(DefId, Vec<TyId>)>,
    /// `makepad check` (eval_items): the check-mode interpreter's verdicts on the checked crates'
    /// constants and statics, computed ahead on the pool; check_initializer takes each
    pub interp_ahead: std::collections::HashMap<DefId, relax_types::const_eval::interp::Checked>,
    pub core_path_cache: crate::conc::MemoMap<String, Option<DefId>>,
    /// `T: Unpin` answers (noalias on `&mut T` params needs it)
    unpin_cache: crate::conc::MemoMap<TyId, bool>,
    pub errors: Vec<String>,
    pub core_crate: u32,
    /// This unit's std cfg, not the session target: proc macros share the session
    /// but compile native core/std and must keep the native runtime helpers.
    pub(crate) web_target: bool,
    /// Bare-metal AOT kernel target: strictly target-only CTFE (never executes host JIT
    /// initializers), symbolic foreign symbols, target allocator and panic handler.
    pub(crate) aot_target: bool,
    /// A target JIT cache is built without running initializers or resolving
    /// foreign addresses against the machine building it.
    pub(crate) cache_target_only: bool,
    /// Root crate of an AOT kernel build (for locating `#[global_allocator]` / `#[panic_handler]`).
    pub(crate) aot_root_crate: Option<u32>,
    /// Auto-loaded `#![no_std]` integer-only `compiler_builtins` crate for AOT kernels.
    pub(crate) aot_builtins_crate: Option<u32>,
    /// Target `#[panic_handler]` function definition for AOT kernels.
    pub(crate) aot_panic_handler: Option<DefId>,
    /// Optional target `#[alloc_error_handler]` function definition for AOT kernels.
    pub(crate) aot_alloc_error_handler: Option<DefId>,
    /// Synthetic non-zero sentinel addresses for `ForeignFn` / `ForeignStatic` in AOT CTFE.
    pub(crate) aot_foreign_addrs: relax_session::sync::Mutex<crate::fxhash::HashMap<u64, String>>,
    // memory
    exec_base: u64,
    pub(crate) exec_size: u64,
    /// where every slot's thunk, stub, table word and tier record are (segments, reserved as ids reach them)
    pub slots: Box<relax_backend::rir::SlotTable>,
    pub(crate) lazy_entry: u64,
    pub enter: u64,
    pub leave: u64,
    /// Code before this stays executable when the run ends (`end_code`): `enter` and `leave`, how a
    /// thread found in the ended code gets out. (0: no code of its own: no-codegen mode)
    pub(crate) glue_end: u64,
    /// `end_code` ran
    pub(crate) code_ended: std::sync::Arc<AtomicBool>,
    /// Set once its code ended: the program's waits end with it (domain_threads.rs `waits`).
    #[cfg(windows)]
    pub(crate) end_event: os::win32::HANDLE,
    /// bump allocators of code / read-only data / static memory (lock-free: lowering threads
    /// allocate too)
    code_next: AtomicU64,
    /// where code_next stops (`code_bump`): the window's end, less CODE_TAIL
    code_end: u64,
    /// the code window's sealed band, right after the entry glue (`Unit::sealed_window`): where
    /// its next sealed pool batch goes, up to `sealed_end` (0: no band)
    sealed_next: AtomicU64,
    sealed_end: u64,
    /// Space in forward branch range of the thunks when prelink fills the band below them.
    sealed_upper: std::sync::OnceLock<Option<(AtomicU64, u64)>>,
    /// the code window's bytes by what they are for (`code_bump`, WIN_NAMES)
    window_use: [AtomicU64; WIN_KINDS],
    /// code installed into slots that had none (`install_code_refs`): with the thunks, the glue and
    /// the startup image, what the window's lean point measures (`code_lean`)
    first_code: AtomicU64,
    /// the code window is lean (`code_lean`): only slots that have no code get code
    lean: AtomicBool,
    /// installs refused since: a rebuild of a slot that has code (`install_unchecked`), an O3 build
    lean_refused: AtomicU64,
    /// the report the lean point printed (`code_lean`)
    lean_report: std::sync::OnceLock<String>,
    /// branch veneers in the code area by target (`Unit::veneer`): the last one placed for each
    pub(crate) veneers: relax_session::sync::Mutex<HashMap<u64, u64>>,
    /// the slots' entry thunks between their table word and their body word (init_slot_target:
    /// the live harness's entry marks, an aux unit's plain thunks), in address order: (start,
    /// len, slot, marked). A profile, backtrace or fault report names them (`entry_thunk_at`)
    entry_thunks: relax_session::sync::Mutex<Vec<(u64, u32, u32, bool)>>,
    /// invalidatable code (invalid.rs): per group, its own page-aligned chunks of the code area
    pub(crate) code_groups: relax_session::sync::Mutex<crate::invalid::CodeGroups>,
    /// the O3 code chunk (`emit_hot`): next free byte, end
    hot_code: relax_session::sync::Mutex<(u64, u64)>,
    data_next: AtomicU64,
    /// (bytes, align) of str / byte-string / C-string literals and promoted constants -> their
    /// one read-only copy
    lit_data: relax_session::sync::Mutex<crate::fxhash::HashMap<(Vec<u8>, u64), u64>>,
    data_end: u64,
    /// immutable data range (consts, literals): loads from it fold at compile time
    pub ro_base: u64,
    rw_next: AtomicU64,
    rw_end: u64,
    pub opt: relax_codegen::opt::OptCfg,
    pub env: x64::Env,
    pub stats: Stats,
    pub patch_log: Vec<(u32, u32)>, // (slot, generation)
    pub patch_gen: u32,
    /// file version -> the patch generation that made it (invalid.rs: code built later from a
    /// version's source is that generation's code)
    pub file_gen: crate::fxhash::HashMap<u32, u32>,
    /// every forwarder ever installed (install_forward), by its code address: (the slot it jumps
    /// to, whether it is its lineage's cell). A slot forwards while its code is one of them, so a
    /// rollback that brings an earlier code back brings that code's role back with it.
    pub(crate) forwards: crate::fxhash::HashMap<u64, (u32, bool)>,
    /// the closures an applied patch left on code of a text the program no longer has while their
    /// parent stays the program's (reload: the closure and async rebind blocks, by complement):
    /// slot -> (the patch gen that kept it, why; a later keep leaves the first gen). A layout patch
    /// is refused while such code can still run: a frame in it, over it or a stored value of it
    /// (reload::retired_text, invalid::frame_in, reload::kept_stored). Dropped when its parent's
    /// patch is rolled back; otherwise kept to the end of the run (nothing knows when its last
    /// value died). One entry per kept closure.
    pub(crate) kept_old: crate::fxhash::HashMap<u32, (u32, &'static str)>,
    /// the same closures as their types name them: (file, expression)
    pub(crate) kept_at: crate::fxhash::HashSet<(u32, u32)>,
    /// the installed patch groups that gave a struct its new layout, oldest first: the closures an
    /// earlier group superseded keep code of the layout before (I3), so rolling that group back
    /// under one of them is a restart (reload::rollback)
    pub(crate) layout_groups: Vec<u32>,
    /// the owners of the interned closure types (preserve_closure_bodies)
    pub(crate) closure_owners: ClosureOwners,
    /// the end of this unit's last variable in the per-thread block (`tls_alloc`)
    pub tls_next: u32,
    /// the sandbox of the code this unit runs confined (sandbox.rs): its twins, thunk table,
    /// data image and arenas
    pub sandbox: crate::sandbox::State,
    /// panicking stand-ins for foreign fns this host lacks, by symbol
    missing_stubs: relax_session::sync::Mutex<HashMap<String, u64>>,
    /// the program's global_asm!, placed on the first foreign lookup: the symbols it defines,
    /// and why a left-out crate's are not (global_asm.rs)
    pub(crate) global_asm: std::sync::OnceLock<crate::global_asm::Placed>,
    /// tier-up policy (None: O1 only) and its per-slot records / hot glue
    pub tier1: Option<Tier1Cfg>,
    /// Walk turns log edges until the first compile, patch or owner idle turn.
    linked_copies: Vec<(Callee, u32)>,
    pub(crate) ident_lineages: crate::cache::IdentLineageRegistry,
    pub(crate) ident_def_index: Option<crate::cache::IdentDefIndex>,
    linked_guards: Vec<(u32, u32)>,
    linked_kept: Vec<(u32, u32)>,
    has_copies: Vec<AtomicBool>,
    copy_index: CopyIndex,
    defer_link_edges: bool,
    patched_slots: usize,
    /// O3 code that kept a call to a callee it could not or would not inline (never ran yet, its
    /// body not there or still building): callee -> those O3 functions, built again once the
    /// callee proves hot itself -- its own O3 build installs (kept_callee_hot). A call the program
    /// rarely makes stays a call: rebuilding every such caller when the callee's body came or it
    /// first ran made an app's warm runs build ~180 O3 fns again, the big ones several times.
    kept_users: HashMap<u32, Vec<u32>>,
    /// O3 rebuilds per slot for that reason (bounded)
    retiers: HashMap<u32, u8>,
    frequency_profiles: HashMap<u32, FrequencyProfile>,
    /// what the indirect calls of a slot's O3 build of unverified code were seen to call
    /// (devirt_record_unverified): for its verified rebuild
    devirt_unverified: HashMap<u32, (Vec<IcKey>, &'static [IndirectSiteIc])>,
    pub(crate) hot_entry: u64,
    /// state the type checks ahead share with this unit (no owner thread call needed to reach it)
    pub front: std::sync::Arc<FrontShared>,
    /// Unique export namespace; unit addresses and function slots can be reused.
    pub wasm_export_id: usize,
    /// Instantiated const-fn bodies retained by the data evaluator at their declaration epoch.
    pub ctfe_fn_bodies: relax_session::sync::Mutex<crate::fxhash::HashMap<(DefId, Vec<TyId>), (u64, std::sync::Arc<Body>)>>,
    /// tier-up builds in progress that are not run-ahead O3's stand-ins: run-ahead O3 gives way
    /// to them, read without a lock (ahead_o3_busy_now)
    pub(crate) tier_regular_active: std::sync::atomic::AtomicUsize,
    /// the resident set run-ahead O3's threads last read, and when (wall ns): one read per
    /// AHEAD_RSS_SAMPLE_NS for all of them (ahead_o3_resident)
    pub(crate) ahead_rss_cached: AtomicU64,
    pub(crate) ahead_rss_ns: AtomicU64,
    /// when (wall ns) run-ahead O3 last looked at the foreground's processor time
    /// (ahead_o3_foreground_busy)
    pub(crate) ahead_fg_checked_ns: AtomicU64,
    /// (tests) times a batch of stand-ins took the code tables' write lock (ahead_o3_keep_batch)
    #[cfg(test)]
    pub(crate) ahead_code_write_locks: std::sync::atomic::AtomicUsize,

    /// this unit's own address (boxed): shared lowering reaches the unit-changing paths
    /// (constant evaluation) through it on the owner thread, as the runtime does through UNIT
    self_ptr: UnitPtr,
}

/// Tiers (CodeKind::tier).
pub mod tier;

/// Origins (CodeKind::origin).
pub mod origin;

thread_local! {
    /// The kind of the code this thread installs next (set by the install path that knows it:
    /// `code_as`); index_code records it with the body.
    static CODE_AS: std::cell::Cell<Option<CodeKind>> = const { std::cell::Cell::new(None) };
}

// ------------------------------------------------------------ OS memory

use relax_session::clock::cpu_ns;

pub use crate::clock::wall_ns;
static TLS_KEY: AtomicU64 = AtomicU64::new(u64::MAX);

/// Bytes of a thread-local block reserved by `tls_block_alloc`: no thread writes a block beyond it.
static TLS_USED: AtomicU32 = AtomicU32::new(TLS_FIRST_FREE);

/// The next free byte of every thread's block, for every unit of the run: one block per thread
/// holds the variables of all of them (the program's, a macro world's), so no two share bytes. Each
/// unit placing its own from TLS_FIRST_FREE put the program's `next_keys::KEYS` on the bytes a macro
/// world had written on the main thread before the program ran (its `proc_macro::CALL_SITE`): the
/// program's first HashMap read an Option that was neither. A run's end starts it over, as static
/// TLS's (os::tls); the threads that stay meet the next run with a fresh block (`fresh_thread`).
static TLS_NEXT: AtomicU32 = AtomicU32::new(TLS_FIRST_FREE);

/// Thread-local blocks no thread uses (zeroed), for the next thread's `rt_tls_block`.
static SPARE_TLS_BLOCKS: crate::stack::Spares<u64> = crate::stack::Spares::new();

/// Runs that ended in this process.
static RUNS_ENDED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// [`RUNS_ENDED`] when this thread last entered the program's code.
    static RUNS_SEEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// This thread exits: the program's thread-local destructors run (tls_exit). (const, no
    /// destructor: readable at every point of the thread's exit)
    static THREAD_EXIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Read the domain of an existing JIT thread without creating an OS TLS key
/// or a block on a native compiler worker.
pub(crate) fn cached_domain_base() -> u64 {
    let b = TLS_BLOCK_COPY.try_with(|c| c.get()).unwrap_or(0);
    // SAFETY: set_tls_block publishes this thread's block and clears it before
    // release. Its first word is the domain base, including in foreign scopes.
    if b == 0 { 0 } else { unsafe { *(b as *const u64) } }
}

/// The OS key holding each thread's block (one per process).
fn tls_key() -> u64 {
    let k = TLS_KEY.load(Ordering::Acquire);
    if k != u64::MAX {
        return k;
    }
    static CREATE: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
    let _g = CREATE.lock().unwrap_or_else(|e| e.into_inner());
    if TLS_KEY.load(Ordering::Acquire) == u64::MAX {
        TLS_KEY.store(os::tls::key_create(tls_exit), Ordering::Release);
    }
    TLS_KEY.load(Ordering::Acquire)
}

thread_local! {
    /// The thread's fault stack (os::fault::this_thread's pointer; 1 while it is being made, 0
    /// none): freed when the thread ends (every program thread has one -- they leaked, 80 KB and
    /// two mappings per thread, until a thread-spawning program ran out of mappings).
    static ALTSTACK: AltStack = const { AltStack(std::cell::Cell::new(0)) };
    /// This thread's stack (recorded by ensure_altstack; (0, 0): unknown).
    static STACK_BOUNDS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// inside our fault handler on this thread: a second fault there is fatal, never handled again
    static IN_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// the last fault this thread ran again after a trap fill's transit (pc, fill): the same
    /// instruction faulting again for the same fill is a fault of its own (`transit_retry`)
    static TRANSIT_RETRIED: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// host code that may fault and holds nothing a fault could leave behind (no lock, no
    /// half-made value): the sandbox's arena-checked memory helpers (FaultSafe)
    static FAULT_SAFE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// the fault the handler contained, recorded with no allocation or lock; made into a
    /// PanicInfo (policy, report, poisoned note) at the recovery point (`materialize_fault`)
    static FAULT_REC: std::cell::UnsafeCell<FaultRec> = const { std::cell::UnsafeCell::new(FaultRec::EMPTY) };
}

// ------------------------------------------------------------ global runtime state

/// The runtime's default unit: the program's (`call_jit` into it, `set_runtime_unit`), or the
/// macro world's before the program runs. A thread that is not inside a `call_jit` (one native
/// code started, one JIT code spawned before its entry) reaches it; read through `cur_unit`.
/// An auxiliary unit (the proc-macro world) never replaces the program's here: the global used
/// to follow every `call_jit_in`, so a macro expansion while the program ran (a lazily parsed
/// body after an edit) pointed the other threads' lazy stubs at the macro world -- `makepad
/// test`'s parallel tests compiled their slots in the wrong unit (AppendVec index out of bounds).
pub(crate) static mut UNIT: *mut Unit = std::ptr::null_mut();

thread_local! {
    /// The unit whose code this thread runs (`call_jit_in` sets it for the call): its lazy stubs,
    /// panics and faults belong to that unit, whatever other threads run.
    static CUR_UNIT: std::cell::Cell<*mut Unit> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Live auxiliary units (proc-macro worlds): threads spawned by code inside one resolve their
/// `rt_thread_run` entry against it via `Unit::owns_code`.
static AUX_UNITS_ANY: AtomicBool = AtomicBool::new(false);

static AUX_UNITS: relax_session::sync::Mutex<Vec<usize>> = relax_session::sync::Mutex::new(Vec::new());

/// Tokens identify calls, never a process-wide arm/disarm generation.
/// RELAX_CHECK_TIMES: where the check's constant evaluation goes (CPU ns): the check-mode
/// interpreter, the value's evaluation to data, the initializers compiled and run, the rest of
/// eval_init (layout, storage, final checks), the cache records (check.rs eval_items prints them).
pub(crate) static INIT_NS: [AtomicU64; 5] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

static WATCHDOG_ID: AtomicU64 = AtomicU64::new(1);

/// What a test's watch counts as progress, process-wide: [0] a compile finished or a build was
/// installed, [1] a process was spawned or a program thread started or ended (`note_progress`).
static TEST_PROGRESS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

static WATCHDOG_CALLS: relax_session::sync::Mutex<Vec<std::sync::Arc<WatchdogCall>>> = relax_session::sync::Mutex::new(Vec::new());
static WATCHDOG_WAKE: relax_session::sync::Condvar = relax_session::sync::Condvar::new();

/// The run-watchdog thread is the run's: it ends with the run, and the next run's first watch starts it again.
static WATCHDOG_START: std::sync::Once = std::sync::Once::new();

crate::memo_local! {
    static WATCHDOG_STACK: std::cell::RefCell<Vec<std::sync::Arc<WatchdogCall>>>;
}

thread_local! {
    // The signal handler must not borrow a RefCell interrupted during enter/leave.
    // The stack and worker registry own the pointed-to call until this is reset.
    static WATCHDOG_CURRENT: std::cell::Cell<*const WatchdogCall> = const { std::cell::Cell::new(std::ptr::null()) };
    // A timeout caught by an inner guard propagates until its owning guard leaves.
    static WATCHDOG_EXPIRED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Set when the app is asked to quit: its shutdown's waits are not frame hitches.
pub static QUIT_SEEN: AtomicBool = AtomicBool::new(false);

/// Installs before this wall time go to the startup manifest (run.rs sets it at main), as do
/// all installs before the first present.
pub static ORDER_UNTIL_NS: AtomicU64 = AtomicU64::new(0);

/// How many of those installs came while the startup image's window was open (until the first
/// present and the burst after it: postframe::image_window_open): the next start prelinks them.
pub static ORDER_PRESENT_LEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The position in that order of the first install after the first present: from there on, an
/// install no call reached (first_by_call: a seeded or speculative install, a worker's link
/// ahead) is not a startup slot (startup_set_called), however long the window stays open.
static ORDER_AT_PRESENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);

/// The positions in the install order (Unit::start_order) of the slots this run's startup image
/// installed (prelink_startup): [start, end).
static PRELINKED_ORDER: [std::sync::atomic::AtomicUsize; 2] = [std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0)];

/// The counted slots this run's startup image installed ahead of any call (prelink_startup).
static PRELINKED_AHEAD: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());

/// The slots the seed walk installed ahead from the manifest's startup part (spec_seed_manifest):
/// judged by their calls as the image's slots are (take_not_called, prelinked_not_called), but
/// not kept in the next image by the union of recent startups (prelinked_ahead): a slot seeded
/// that no call reached is no startup slot, and never joins an image.
static SEEDED: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());

/// The slots a walk of the whole program found without code (note_walked) and those the running code
/// snapshot linked as its margin (note_margin): that they have code says nothing of what runs
/// (prelinked_not_called).
static WALKED: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());

/// How many slots the next image of an embedded run takes at most only because its code calls them
/// (add_called): an image is built in memory, and a call to a slot left out waits for the front.
pub static MARGIN_SLOTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);

/// Those of them and of the seeded ones no call had reached when the startup image's window
/// closed (taken by the next tick, or by the manifest's first write when no tick took it):
/// startup_set_called.
static NOT_CALLED_AT_PRESENT: relax_session::sync::Mutex<Option<Vec<u32>>> = relax_session::sync::Mutex::new(None);

/// How many of NOT_CALLED_AT_PRESENT are the image's own (the first ones): not_called_at_present.
static NOT_CALLED_IMAGE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static NOT_CALLED_TAKEN: AtomicBool = AtomicBool::new(false);

// The installer's own counters: the verbose [installahead] line at the run's end.
static INSTALL_AHEAD_ENABLED: AtomicBool = AtomicBool::new(false);

static INSTALL_AHEAD_INSTALLED: AtomicU64 = AtomicU64::new(0);

/// of them, from the manifest's startup part before the window closed (SEEDED)
static INSTALL_AHEAD_STARTUP: AtomicU64 = AtomicU64::new(0);

static INSTALL_AHEAD_SKIPPED: AtomicU64 = AtomicU64::new(0);
static INSTALL_AHEAD_BAILS: AtomicU64 = AtomicU64::new(0);
static INSTALL_AHEAD_LAZY: AtomicU64 = AtomicU64::new(0);
static INSTALL_AHEAD_BATCHES: AtomicU64 = AtomicU64::new(0);
static INSTALL_AHEAD_MAIN_YIELDS: AtomicU64 = AtomicU64::new(0);
static INSTALL_AHEAD_INDEX: AtomicU64 = AtomicU64::new(0);
static INSTALL_AHEAD_FIRST_MAIN: AtomicU64 = AtomicU64::new(u64::MAX);
static INSTALL_AHEAD_OWNER_NS: AtomicU64 = AtomicU64::new(0);
static INSTALL_AHEAD_CPU_NS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Explicit scope of a manifest install, including links reached recursively from it. The
    /// tail already names the callees; this scope must not seed a second speculation walk.
    static INSTALLING_MANIFEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// O3 jobs that panicked outside their build's recovery (slot left at O1)
pub static TIER1_PANICS: AtomicU64 = AtomicU64::new(0);

/// optimize_tree runs of O3 candidates built off the owner that panicked: [0] panics, [1] the
/// preemption/bail payloads (control flow, not bugs). Each is dropped as a failed build (its
/// candidate stays without an optimised body); a panic used to be dropped without a word, which
/// hid piano_render's out-of-range unroll check (GAPB2).
pub static O3_OPT_PANICS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// slots whose optimize_tree panic was printed (once per slot)
static O3_OPT_PANICKED: relax_session::sync::Mutex<std::collections::BTreeSet<u32>> = relax_session::sync::Mutex::new(std::collections::BTreeSet::new());

#[cfg(unix)]
mod fork_locks;

thread_local! {
    /// saved host context of this thread's innermost `enter` (sp); 0 = no recovery point
    static CTX: std::cell::UnsafeCell<[u64; 2]> = const { std::cell::UnsafeCell::new([0; 2]) };
    /// stack of format buffers: format!/write! to non-Formatter targets push one
    // (the outer buffer is kept-heap: program thread state)
    static FMT: ExitCell<Vec<String>> = ExitCell::new(crate::zone_alloc::kept_with(|| vec![String::new()]));
    /// the last popped buffer (valid until the next pop)
    static FMT_POPPED: ExitCell<String> = const { ExitCell::new(String::new()) };
    static PANIC: ExitCell<Option<PanicInfo>> = const { ExitCell::new(None) };
    /// "file:line:col" of a panic raised through panic_impl (std's own panics)
    static PANIC_LOC: ExitCell<String> = const { ExitCell::new(String::new()) };
}

crate::memo_local! {
    /// source location of the last panic caught inside the compiler (one-line diagnostics)
    static ICE_LOC: std::cell::RefCell<String>;
}

/// Installs (once) the process's one panic hook. It records every panic's position on its thread
/// (lifeline::note_panic_at: no allocation, no lock) and stays silent for panics that become
/// compile errors: inside a build (`IceScope`, this thread only), in a request served on the
/// owner, and on ahead helpers. Every other panic prints as usual -- including the owner's own
/// panics outside a request (a dead owner hangs every requester). Nothing ever swaps it.
pub(crate) fn install_ice_hook() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Relaxed) || DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    let prev = std::panic::take_hook();
    // the hook lives as long as the process: the program's heap
    let _kept = crate::zone_alloc::kept();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(l) = info.location() {
            crate::lifeline::note_panic_at(l.file(), l.line());
        }
        // a build on this thread: the panic becomes its compile error (the report carries the position)
        if ICE_SCOPE.try_with(|c| c.get()).unwrap_or(0) > 0 {
            // RELAX_ICE_BT=1: the compiler's own backtrace of a build's internal error
            if std::env::var_os("RELAX_ICE_BT").is_some() {
                eprintln!("relax ICE in build: {}\n{}", info, std::backtrace::Backtrace::force_capture());
                eprintln!("{}", crate::inspect::report_stack());
            }
            return;
        }
        if owner::is_owner() && owner::serving_request() {
            if let Some(l) = info.location() {
                let s = format!(" (at {}:{})", l.file(), l.line());
                let _ = ICE_LOC.try_with(|c| *c.borrow_mut() = s);
            }
            // RELAX_ICE_BT=1: the compiler's own backtrace of an internal error
            if std::env::var_os("RELAX_ICE_BT").is_some() {
                eprintln!("relax ICE: {}\n{}", info, std::backtrace::Backtrace::force_capture());
                eprintln!("{}", crate::inspect::report_stack());
            }
            return;
        }
        // speculative work on an ahead helper: its panics are caught and the locked build redoes
        // (and reports) that body, so they are not diagnostics
        // (the pthread name: std::thread::current() aborts on a thread whose locals are destroyed,
        // and a program's thread-local destructor may panic there)
        if crate::pool::current_job_label() == Some("JIT ahead") { return; }
        prev(info);
    }));
}

thread_local! {
    /// builds running on this thread (build_rir_mode, compile_slot_locked's compile_fn, the split
    /// front's prepare_rir_from, a lowering ahead): their panics are compile errors, silent
    static ICE_SCOPE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod ice_scope_tests;

/// A fault in JIT code on a thread without a recovery point: report and abort.
/// `makepad run`: a hardware fault in program code ends the process (as a rustc
/// build of the program would). Containing it (unwinding at the recovery point) skips the
/// cleanups of the frames between the fault and that point -- a fault has no landing pad -- so
/// RefCell borrows, locks and half-made values stay behind and later errors look unrelated.
/// `makepad live` / `makepad test` keep containing faults but mark the process poisoned.
pub static FAULTS_FATAL: AtomicBool = AtomicBool::new(false);

/// Set by the first contained fault: what happened where (reported with every later error).
static POISONED: relax_session::sync::Mutex<Option<String>> = relax_session::sync::Mutex::new(None);

thread_local! {
    /// A program thread's outermost recovery point (`run_thread_body`): where it goes when the run
    /// ends under it and no `call_jit` is left around it. (const, no destructor: readable in the
    /// fault handler at every point of the thread's life)
    static END_CTX: std::cell::UnsafeCell<[u64; 2]> = const { std::cell::UnsafeCell::new([0; 2]) };
    /// The return addresses between the fault that ended the run on this thread and the recovery
    /// point it went to (written in the handler, read at that point: `note_abandoned_frames`), and
    /// whether the walk came up to the entry glue: then its last one is the return into the glue.
    static END_WALK: std::cell::UnsafeCell<([u64; 16], usize, bool)> = const { std::cell::UnsafeCell::new(([0; 16], 0, false)) };
}

/// Host functions a run's end left without returning: a frame of native code between JIT frames.
/// Empty is what keeps the next run safe from a lock such a frame held; the end's report names them.
static ABANDONED_FRAMES: relax_session::sync::Mutex<Vec<(String, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// A program's `enter`, for the calls native code makes into it (`app_call`). A program unit's entry
/// glue stays mapped for the life of the process, any of them does.
static APP_ENTER: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// In an `app_call` on this thread: the thread's recovery point as that call found it (a newer
    /// one is nearer, this one is further than the call's own).
    static APP_CALL_OVER: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
}

static APP_CALLERS: [AppCaller; 256] = [const { AppCaller { thread: AtomicU64::new(0), waiting: std::sync::atomic::AtomicUsize::new(0), in_call: AtomicU64::new(0) } }; 256];

/// A kick needs the thread alive: its place goes under this lock.
static APP_CALLERS_KICK: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());

thread_local! {
    static APP_CALLER: AppCallerPlace = const { AppCallerPlace(std::cell::Cell::new(std::ptr::null())) };
}

/// The `leave` of the runs that ended: a thread can come back from a native call long after its
/// run's Unit went. One copy for the process (the glue holds no address), on pages no run's end
/// touches.
static ENDED_LEAVE: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The runtime's copy of this thread's block pointer (the OS key's value, kept in step by
    /// `set_tls_block`): `tls_block` reads it with one thread-local load. The OS key read
    /// costs a pthread_getspecific / TlsGetValue plus the last-error save around it, and the
    /// runtime asks for the block on every JIT entry (`domain::current`, twice per
    /// catch_unwind).
    static TLS_BLOCK_COPY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The frame pointer of the function this is written in (frame pointers are kept on every target
/// Relax runs on). A macro, not a fn: the register is the frame of the function the asm is in,
/// and `#[inline(always)]` does not promise which one that is (the JIT's first tier inlines
/// nothing): a fn of its own gave its own frame, popped by the time its caller used it.
macro_rules! own_frame_pointer {
    () => {{
        let fp: u64;
        #[cfg(target_arch = "x86_64")]
        unsafe { std::arch::asm!("mov {}, rbp", out(reg) fp, options(nomem, nostack, preserves_flags)) };
        #[cfg(target_arch = "aarch64")]
        unsafe { std::arch::asm!("mov {}, x29", out(reg) fp, options(nomem, nostack, preserves_flags)) };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        { fp = 0; }
        fp
    }};
}

thread_local! {
    /// (steps so far, the step at which the evaluation stops, the constant's own steps while a
    /// promoted of it counts: const_fuel_promoted) of the constant being evaluated on this thread;
    /// each evaluation counts separately (rustc: one interpreter each)
    static CONST_FUEL: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, u64::MAX, 0)) };
}

/// The step count of a constant evaluation's native code (ctfe_twin.rs) and of rustc's
/// interpreter (relax_types const_eval interp) for each constant both evaluated (tests).
/// (its path, the interpreter's steps, the native steps)
#[cfg(test)]
pub(crate) static CONST_STEPS: relax_session::sync::Mutex<Vec<(String, u64, u64)>> = relax_session::sync::Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    /// the interpreter's steps for the constant whose native run follows (check_initializer)
    static INTERP_STEPS: std::cell::Cell<Option<(DefId, u64)>> = const { std::cell::Cell::new(None) };
}

/// A panic site's file with its NUL, one copy per path for the process (bounded by the files).
fn site_file(path: &str) -> &'static [u8] {
    static FILES: relax_session::sync::Mutex<Option<HashMap<String, &'static [u8]>>> = relax_session::sync::Mutex::new(None);
    let mut files = FILES.lock().unwrap_or_else(|e| e.into_inner());
    let files = files.get_or_insert_with(HashMap::new);
    if let Some(&b) = files.get(path) {
        return b;
    }
    let mut b = path.as_bytes().to_vec();
    b.push(0);
    let b: &'static [u8] = Box::leak(b.into_boxed_slice());
    files.insert(path.to_string(), b);
    b
}

thread_local! {
    /// the recovery context (`*ctx_ptr()`, the sp `enter` saved) of the unwind whose cleanup
    /// is running on this thread; 0 = none. A panic raised while it runs, under the same
    /// recovery point, is a panic during cleanup: rustc aborts (panic_in_cleanup).
    static CLEANING: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// the cleanup running (CLEANING) is a sandboxed module's: its landing was in a twin's code
    static CLEANING_TWIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// the walk that starts next is cut at a module's edge: it walks past the twins' landings to
    /// the first frame of host code (a panic was raised in a module's cleanup)
    static CUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// (the stub's symbol, for the two asm blocks below: their targets only)
#[cfg(all(unix, any(target_arch = "x86_64", target_arch = "aarch64"), target_vendor = "apple"))]
macro_rules! native_raise_sym {
    () => {
        "_relax_native_raise_stub"
    };
}

#[cfg(all(unix, any(target_arch = "x86_64", target_arch = "aarch64"), not(target_vendor = "apple")))]
macro_rules! native_raise_sym {
    () => {
        "relax_native_raise_stub"
    };
}

thread_local! {
    static RETHROW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static UNWINDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LAND_REGS: std::cell::UnsafeCell<[u64; REG_WORDS]> = const { std::cell::UnsafeCell::new([0; REG_WORDS]) };
}

static PROGRAM_ARGS: relax_session::sync::Mutex<Vec<Vec<u8>>> = relax_session::sync::Mutex::new(Vec::new());

/// (argc, argv) built for each domain that asked, by block base (the process's own: dom0's)
static ARGV: relax_session::sync::Mutex<Vec<(u64, usize, usize)>> = relax_session::sync::Mutex::new(Vec::new());

/// Entry of a thread the program starts: runs `entry(arg)` (a Relax fn pointer) with a
/// recovery point, so a panic or fault ends this thread with a report instead of the process.
/// `makepad run`: a compile error reached at run time is no panic -- rustc would have rejected
/// the program -- so it ends the process once reported, from any thread and through
/// catch_unwind (a spawned thread's error used to unwind that thread only, and a main thread
/// waiting on it hung). `makepad test` / `makepad live` keep it a per-test / recoverable failure.
pub static COMPILE_ERRORS_FATAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `makepad run --check-first` (opt-in, non-lazy Gandalf): every app fn is borrow-checked before
/// its first code is installed (Unit::refused_by_check); a rejected body gets the error stub.
/// Off by default: the run never waits for the checker, which reports in the background.
pub static CHECK_FIRST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `makepad run` in a live session (run.rs): a call of code that does not compile -- a type error
/// in a dependency's body is found when that body is first called -- parks the calling thread at
/// the call (park_compile_error) instead of panicking and ending the run: the error is reported
/// as a compile error, a live edit that fixes it resumes the call, stopping is the user's choice.
/// The failed slot gets no error stub (install_error): it stays lazy, so every call of it parks.
pub static PARK_COMPILE_ERRORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

thread_local! {
    /// (owner thread) the slot a program thread's lazy call is compiling now (u32::MAX: none):
    /// its failure parks that call (install_error); a failure of any other slot meanwhile (an
    /// inline candidate, a constant's code) is that slot's error stub as before
    static PARK_SLOT: std::cell::Cell<u32> = const { std::cell::Cell::new(u32::MAX) };
}

thread_local! {
    /// The innermost recovery point on this thread, or null outside a catch.
    static RECOVERY: std::cell::Cell<*const Recovery> = const { std::cell::Cell::new(std::ptr::null()) };
}

#[cfg(test)]
thread_local! {
    pub(crate) static LAZY_COMPILE_HOOK: std::cell::Cell<Option<(u32, fn())>> = const { std::cell::Cell::new(None) };
}

// ------------------------------------------------------------ compiler stack

// A compile runs on the program's thread (lazy compile from a stub), and constant evaluation
// runs program code inside it, which compiles again: base/src/stack.rs grows the stack onto
// fresh segments (rustc's ensure_sufficient_stack).
use crate::stack::ensure_sufficient_stack;

/// Where the OS cannot run a handler on a looping thread (Windows: no signals), the watching
/// thread redirects it into this glue (x64::hang_tramp in front of rt_hang); 0 = none.
pub(crate) static HANG_TRAMP: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod containment_tests;

static MADE: relax_session::sync::Mutex<Vec<(usize, u64, u64)>> = relax_session::sync::Mutex::new(Vec::new());

#[cfg(test)]
mod type_cycle_tests;

// files load lazily (a platform file with its #[link] blocks may be parsed after an
// earlier miss), so each call reads the files that came since the last
static SCANNED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Unit {
    pub fn new(prog: Program, tcx: Tcx, core_crate: u32) -> Box<Unit> {
        // (here for its path: tools/run/fixture/process_statics.tsv; the body is in jit/unit.rs)
        static ONCE: std::sync::Once = std::sync::Once::new();
        Unit::new_with(prog, tcx, core_crate, &ONCE)
    }
}

/// One slot as the global function pool's modules read it: its identity and the code installed
/// for it when the view was taken (plans/global-fn-cache-and-realtime-linker.md, A0.2).
#[derive(Clone, Copy, Debug)]
pub struct SlotView<'a> {
    pub id: u32,
    pub key: &'a FnKey,
    pub name: &'a str,
    pub file: u32,
    /// the installed code's start (0: none) and length
    pub code: u64,
    pub code_len: u32,
    /// bumped by every install and rollback
    pub version: u32,
    pub patch_gen: u32,
    pub compiled: bool,
    /// the installed code's tier and origin (tier::UNKNOWN with no code)
    pub kind: CodeKind,
}

impl Unit {
    /// The code backend this unit's cache serves (legacy v1 with no cache). Owner thread, as every
    /// cache read.
    pub fn pool_backend(&self) -> crate::cache::PoolBackendMode {
        self.cache.as_ref().map_or(crate::cache::PoolBackendMode::LegacyV1, |c| c.pool_backend())
    }

    /// Slot `id`, read-only (None: no such slot). Takes the code tables' read lock.
    pub fn slot_view(&self, id: u32) -> Option<SlotView<'_>> {
        if id as usize >= self.fns.len() {
            return None;
        }
        let f = &self.fns[id as usize];
        let kind = match f.code {
            0 => CodeKind::default(),
            start => self.code.read().unwrap_or_else(|e| e.into_inner()).kind_of(start),
        };
        Some(SlotView { id, key: f.key(), name: &f.name(), file: f.file, code: f.code, code_len: f.code_len, version: f.version,
            patch_gen: f.patch_gen(), compiled: f.is_compiled(), kind })
    }
}

impl Unit {
    /// Address of a foreign fn or static (dlsym; loads the program's #[link] libraries
    /// on a miss).
    pub fn foreign_addr(&self, d: DefId) -> Option<u64> {
        if self.cache_target_only { return None; }
        let link = self.link_name(d);
        // the wasm32 web target imports only what web32.rs gives in the offset ABI; anything
        // else is missing there, as in a browser
        if self.prog.ptr_bytes == 4 {
            if let Some(a) = crate::web32::symbol(link.as_bytes()) {
                return Some(a as u64);
            }
            return (self.prog.def(d).kind == DefKind::ForeignFn).then(|| self.missing_foreign_stub(d));
        }
        // dlsym / GetProcAddress answer the symbols the loader provides to programs (loader_symbol) first
        if let Some(a) = lookup_interposer(&link) {
            return Some(a);
        }
        // the program's own global_asm! labels
        if !self.prog.global_asms.is_empty() {
            if let Some(&a) = crate::global_asm::symbols(self).get(&link) {
                return Some(a);
            }
        }
        if let Some(a) = loader_symbol(link.as_bytes()) {
            return Some(a as u64);
        }
        // the program's own C (--allow-c) before any image the host loaded (run.rs native_definition)
        if let Some(a) = crate::run::native_definition(&link) {
            return Some(a);
        }
        if let Some(a) = process_symbol(&link) { return Some(a); }
        // no-codegen mode: only what the host exports (no libraries loaded at run time); a
        // symbol it lacks is reported with its crate, and calling it panics
        if self.prog.session.options.no_codegen {
            if self.prog.def(d).kind == DefKind::ForeignFn {
                static SAID: relax_session::sync::Mutex<Vec<String>> = relax_session::sync::Mutex::new(Vec::new());
                let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
                if !said.contains(&link) {
                    let krate = self.prog.crates.get(self.prog.def(d).krate as usize).map(|c| self.prog.syms.str(c.name).to_string()).unwrap_or_default();
                    eprintln!("relax run: no-codegen mode: crate `{}` uses extern `{}`, which the host binary does not export (calls to it panic)", krate, link);
                    crate::zone_alloc::kept_with(|| said.push(link.clone()));
                }
                return Some(self.missing_foreign_stub(d));
            }
            return None;
        }
        // A previous owner lookup already emitted the missing-function trampoline.
        // Only reuse it off-owner: a new file may have added a #[link] library.
        if lowering_ahead_active() && self.prog.def(d).kind == DefKind::ForeignFn {
            if let Some(&a) = self.missing_stubs.lock().unwrap_or_else(|e| e.into_inner()).get(&link) {
                return Some(a);
            }
        }
        // Library initializers and their once-only load stay on the ordinary path.
        lower_ahead_needs_unit();
        self.load_link_libs();
        let name = format!("{}\0", link);
        let mut p = unsafe { os::proc::find(name.as_ptr()) };
        if p.is_null() {
            // an import library's binding (Windows): its DLL, loaded on this first use
            p = unsafe { os::proc::find_imported(name.as_ptr()) };
        }
        if p.is_null() {
            p = unsafe { os::proc::find_system(name.as_ptr()) };
        }
        if !p.is_null() {
            return Some(p as u64);
        }
        if self.prog.def(d).kind == DefKind::ForeignFn {
            // a fn this host lacks (another platform's API behind a cfg the graph keeps):
            // calls compile, and panic with a one-line report only when one runs
            return Some(self.missing_foreign_stub(d));
        }
        None
    }
}

/// The thread that runs the program's main (run.rs), and its compile intervals (wall ns, owner
/// thread waits included) for RELAX_MAIN_COMPILE_LOG: app time vs compile time on the main thread.
pub static MAIN_TID: AtomicU64 = AtomicU64::new(0);

/// Functions compiled so far (= Stats::compiled), readable off the unit: progress
/// reports (run.rs `--report-to`) poll it while the owner thread is busy.
pub static COMPILED_FNS: AtomicU64 = AtomicU64::new(0);

/// Of COMPILED_FNS, the speculative ones (the ahead workers' builds of code nobody called yet):
/// the monitor's settle counts the others, the compiles the program asked for.
pub static SPEC_FNS: AtomicU64 = AtomicU64::new(0);

/// O3 installs (read off the unit: run.rs's monitor)
pub static TIER1_INSTALLS: AtomicU64 = AtomicU64::new(0);

static TIER1_FINISHED: AtomicU64 = AtomicU64::new(0);

/// The disk cache opened with no code store: no code entry can be linked in this run (run.rs).
pub static CODE_CACHE_EMPTY: AtomicBool = AtomicBool::new(false);

pub static MAIN_COMPILES: relax_session::sync::Mutex<Vec<MainCompile>> = relax_session::sync::Mutex::new(Vec::new());

/// Whether the main thread's compiles are kept for RELAX_MAIN_COMPILE_LOG (its only reader):
/// otherwise every lazy call on main grew MAIN_COMPILES for the whole run (a large app: 18 MB after
/// 2 min, pinning compiler-arena chunks across the settle rebuild).
pub fn main_compile_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_MAIN_COMPILE_LOG").is_some())
}

/// RELAX_MAIN_COMPILE_LOG: per slot the wall time it was made at (ns; 0: before the log's start).
pub static SLOT_BORN: relax_session::sync::Mutex<Vec<u64>> = relax_session::sync::Mutex::new(Vec::new());

/// RELAX_MAIN_COMPILE_LOG: per slot its first lowering ahead: when it was ready (wall ns; 0: none),
/// by whom (1 a helper, 2 the thread about to build it), its RIR instructions, and when a build
/// first took it (0: never).
pub static SLOT_LOWERED: relax_session::sync::Mutex<Vec<(u64, u8, u32, u64)>> = relax_session::sync::Mutex::new(Vec::new());

/// RELAX_MAIN_COMPILE_LOG: each ahead check's last attempt: when it claimed the body, when it had
/// the front read, its thread CPU in the check, and when it published (wall ns).
static CHECK_TIMES: relax_session::sync::Mutex<Option<crate::fxhash::HashMap<AheadKey, [u64; 4]>>> = relax_session::sync::Mutex::new(None);

thread_local! {
    /// prepare_rir_from's nesting on this thread (1: a build's own preparation; more: a candidate's
    /// or a fact's, inside it)
    static PREP_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// the main thread's compile being recorded (only between compile_slot_on_stack's ends)
    static MAIN_REC: std::cell::Cell<Option<MainCompile>> = const { std::cell::Cell::new(None) };
    /// owner: the record of the request being served (its requester's MAIN_REC; null: none)
    static MAIN_REC_AT: std::cell::Cell<*const std::cell::Cell<Option<MainCompile>>> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// Real-time threads lazily compiling (a lazy stub hit; each one is reported).
pub static RT_LAZY: AtomicU64 = AtomicU64::new(0);

pub static RT_LAZY_NS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// std::relax::realtime_thread() marked this thread real-time.
    static RT_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A real-time thread is live in this process: from then on the queue's tier-up builds run at the
/// OS's idle policy, below the real-time thread and the app (jit_queue::idle_tiers). For the rest of
/// the run: a thread without CAP_SYS_NICE cannot leave that policy again.
static RT_LIVE: AtomicBool = AtomicBool::new(false);

/// The thread names RELAX_RT_THREADS=name,.. lists.
fn rt_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| crate::zone_alloc::kept_with(|| std::env::var("RELAX_RT_THREADS").map(|v| v.split(',').filter(|n| !n.is_empty()).map(|n| n.to_string()).collect()).unwrap_or_default()))
}

/// RELAX_TEST_COMPILE_PANIC=<name part>: the owner panics while it finishes the lazy compile
/// of a fn whose name contains it (tools/run/fixture/compile_panic.sh: a native panic in the
/// compile a JIT call started reaches rt_compile, which must not unwind into JIT frames).
/// RELAX_TEST_HOT_BUILD_ERROR=<name part>: in a process a live edit ran in, the build of a fn
/// whose name contains it fails with an internal compiler error, as a closure whose owner's body
/// is gone does (tools/run/fixture/hot_fail.py).
/// RELAX_TEST_REPLACEMENT_BUILD_ERROR=<name part>: in a restarted run (no edit in it), the
/// build of such a fn fails the same way: the JIT's error in the restart's own run
/// (tools/run/fixture/hot_fail.py).
unsafe fn test_hot_build_error(up: *mut Unit, id: u32) -> Result<(), String> {
    static WANT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    static WANT_REPLACEMENT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    if let Some(w) = WANT.get_or_init(|| std::env::var("RELAX_TEST_HOT_BUILD_ERROR").ok().filter(|w| !w.is_empty())) {
        if (&*up).fns[id as usize].name().contains(w.as_str()) && crate::hot_failure::edit_ran() {
            return Err(format!("internal compiler error: RELAX_TEST_HOT_BUILD_ERROR: forced for `{w}`"));
        }
    }
    if let Some(w) = WANT_REPLACEMENT.get_or_init(|| std::env::var("RELAX_TEST_REPLACEMENT_BUILD_ERROR").ok().filter(|w| !w.is_empty())) {
        if (&*up).fns[id as usize].name().contains(w.as_str()) && !crate::hot_failure::edit_ran() && crate::hot_failure::replacement() {
            return Err(format!("internal compiler error: RELAX_TEST_REPLACEMENT_BUILD_ERROR: forced for `{w}`"));
        }
    }
    Ok(())
}

/// RELAX_TEST_HOT_COMPILE_PANIC=<name part>: in a process a live edit ran in, a program thread's
/// lazy call of a fn whose name contains it panics in the compiler, so the call gets a stub that
/// panics (compile_failed_stub): a failed hot load, and its warm restart (a fresh process, no edit)
/// gets past it (tools/run/fixture/hot_fail.py).
unsafe fn test_hot_compile_panic(up: *mut Unit, id: u32) {
    static WANT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    if let Some(w) = WANT.get_or_init(|| std::env::var("RELAX_TEST_HOT_COMPILE_PANIC").ok().filter(|w| !w.is_empty())) {
        let name = owner::call(owner::Class::Program, || (&*up).fns[id as usize].name().to_string());
        if name.contains(w.as_str()) && crate::hot_failure::edit_ran() {
            panic!("RELAX_TEST_HOT_COMPILE_PANIC: forced compiler panic in the lazy call of `{name}`");
        }
    }
}

/// os/progsig.rs's compile guard: a signal for a program handler waits for the compile's end.
#[cfg(unix)]
use os::progsig::{adopt as adopt_thread, compiling};

thread_local! {
    /// The innermost host activity of this thread is a compile (`compile_slot`); `call_jit_in`
    /// clears it for the JIT code it runs.
    static COMPILE_INNERMOST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// RELAX_TEST_SIGNAL_IN_COMPILE=<name part>,<signal>,<to>[,block]: the first compile on a
/// program thread of a fn whose name contains <name part> sends <signal> from inside the compile
/// (os/progsig.rs `test_send`: `self`, `process`, `raw-self`, `rt3-self`); with `block` that
/// compile never ends. The signal tests' one hook, and a hand repro of a signal in a compile.
/// On Windows, `<name part>,<code>` raises a continuable exception with that decimal or hex code.
unsafe fn test_signal_in_compile(up: *mut Unit, id: u32) {
    #[cfg(unix)]
    {
        static WANT: std::sync::OnceLock<Option<(String, i32, String, bool)>> = std::sync::OnceLock::new();
        static FIRED: AtomicBool = AtomicBool::new(false);
        let want = WANT.get_or_init(|| crate::zone_alloc::kept_with(|| {
            let v = std::env::var("RELAX_TEST_SIGNAL_IN_COMPILE").ok()?;
            let mut p = v.split(',');
            let (part, sig, to) = (p.next()?.to_string(), p.next()?.parse().ok()?, p.next()?.to_string());
            Some((part, sig, to, p.next() == Some("block")))
        }));
        let Some((part, sig, to, block)) = want else { return };
        if FIRED.load(Ordering::Relaxed) || !os::progsig::on_program_thread() {
            return;
        }
        let name = owner::call(owner::Class::Program, || (&*up).fns[id as usize].name().to_string());
        if name.contains(part.as_str()) && !FIRED.swap(true, Ordering::AcqRel) {
            os::progsig::test_send(*sig, to, *block, &name);
        }
    }
    #[cfg(windows)]
    {
        static WANT: std::sync::OnceLock<Option<(String, u32)>> = std::sync::OnceLock::new();
        static FIRED: AtomicBool = AtomicBool::new(false);
        let want = WANT.get_or_init(|| crate::zone_alloc::kept_with(|| {
            let v = std::env::var("RELAX_TEST_SIGNAL_IN_COMPILE").ok()?;
            let (part, code) = v.split_once(',')?;
            let code = match code.strip_prefix("0x") {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => code.parse().ok()?,
            };
            Some((part.to_string(), code))
        }));
        let Some((part, code)) = want else { return };
        if FIRED.load(Ordering::Relaxed) || !os::progexc::on_program_thread() {
            return;
        }
        let name = owner::call(owner::Class::Program, || (&*up).fns[id as usize].name().to_string());
        if name.contains(part.as_str()) && !FIRED.swap(true, Ordering::AcqRel) {
            os::win32::RaiseException(*code, 0, 0, std::ptr::null());
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (up, id);
}

/// RELAX_TEST_COMPILE_STACK=<name part>,<KB>: the compile of a fn whose name contains <name part>
/// uses <KB> of stack where its own work would (past the stack check), so a test does not depend
/// on how deep a type check goes. The stack tests' hook.
unsafe fn test_stack_in_compile(up: *mut Unit, id: u32) {
    static WANT: std::sync::OnceLock<Option<(String, usize)>> = std::sync::OnceLock::new();
    let want = WANT.get_or_init(|| crate::zone_alloc::kept_with(|| {
        let v = std::env::var("RELAX_TEST_COMPILE_STACK").ok()?;
        let (part, kb) = v.split_once(',')?;
        Some((part.to_string(), kb.parse().ok()?))
    }));
    let Some((part, kb)) = want else { return };
    #[inline(never)]
    fn down(n: usize) -> usize {
        let page = std::hint::black_box([n as u8; 1024]);
        if n == 0 { page[0] as usize } else { down(n - 1) + std::hint::black_box(page[n % 1024]) as usize }
    }
    if (&*up).fns[id as usize].name().contains(part.as_str()) {
        std::hint::black_box(down(*kb));
    }
}

unsafe fn test_compile_panic(up: *mut Unit, id: u32) {
    static WANT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    if let Some(w) = WANT.get_or_init(|| std::env::var("RELAX_TEST_COMPILE_PANIC").ok().filter(|w| !w.is_empty())) {
        let name = (&*up).fns[id as usize].name();
        if name.contains(w.as_str()) {
            panic!("RELAX_TEST_COMPILE_PANIC: forced owner panic finishing the compile of `{}`", name);
        }
    }
}

/// Lazy compiles after the app asked to quit: count, wall ns (the quit waits for them). The exit
/// summary reports them; RELAX_QUIT_LOG=<path> also lists each (ms, thread, slot).
pub static QUIT_COMPILES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn quit_compile_note(u: &Unit, id: u32, w0: u64) {
    let dt = wall_ns().saturating_sub(w0);
    QUIT_COMPILES[0].fetch_add(1, Ordering::Relaxed);
    QUIT_COMPILES[1].fetch_add(dt, Ordering::Relaxed);
    static LOG: std::sync::OnceLock<Option<relax_session::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let log = LOG.get_or_init(|| std::env::var_os("RELAX_QUIT_LOG").and_then(|p| crate::zone_alloc::kept_with(|| std::fs::OpenOptions::new().create(true).append(true).open(p).ok().map(relax_session::sync::Mutex::new))));
    if let Some(f) = log {
        use std::io::Write;
        let line = format!("{:.3} {} {}\n", dt as f64 / 1e6, crate::os::thread::name(me()), u.fns[id as usize].name());
        let _ = f.lock().unwrap_or_else(|e| e.into_inner()).write_all(line.as_bytes());
    }
}

/// Deferred cache records not encoded yet (written on the owner; read by the run monitor, which
/// drains them: `records_due`)
static PENDING_RECORDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The parked calls' errors reported so far (slot, error): a call that parks again on the same
/// error does not report it again.
static PARK_NOTED: relax_session::sync::Mutex<Vec<(u32, Box<str>)>> = relax_session::sync::Mutex::new(Vec::new());

/// `makepad check`: every failed build (slot, full error), collected while the check compiles.
pub static CHECK_FAILURES: relax_session::sync::Mutex<Option<Vec<(u32, String)>>> = relax_session::sync::Mutex::new(None);

/// RELAX_PERF_MAP=1: append `addr size name [tier]` (tier: B / O1 / O2 / O3) to /tmp/perf-<pid>.map so `perf report` names
/// JIT code (Linux perf's JIT symbol convention).
pub(crate) fn perf_map_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_PERF_MAP").is_ok())
}

pub(crate) fn perf_map(addr: u64, len: usize, name: &str) {
    static MAP: std::sync::OnceLock<Option<relax_session::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let f = MAP.get_or_init(|| {
        if std::env::var("RELAX_PERF_MAP").is_err() {
            return None;
        }
        std::fs::File::create(format!("/tmp/perf-{}.map", std::process::id())).ok().map(relax_session::sync::Mutex::new)
    });
    if let Some(m) = f {
        use std::io::Write;
        if let Ok(mut g) = m.lock() {
            let _ = writeln!(g, "{:x} {:x} {}", addr, len, name);
        }
    }
}

/// Stack frame bytes of each slot's latest code (O1, O3): the compile report's frame
/// columns (kernel-worker threads have 2 MiB stacks; Relax frames larger than rustc's
/// overflowed them)
pub static FRAMES: relax_session::sync::Mutex<Vec<(u32, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// slot bytes of each slot's latest code (O1, O3) next to FRAMES
pub static FRAME_SLOTS: relax_session::sync::Mutex<Vec<(u32, u32)>> = relax_session::sync::Mutex::new(Vec::new());

fn sig_dir() -> Option<std::ffi::OsString> {
    static D: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&D, "RELAX_CODE_SIG_DIR").map(std::ffi::OsString::from)
}

fn reloc_sig_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_RELOC_SIG").is_some())
}

fn dump_canon() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| crate::zone_alloc::kept_with(|| std::env::var("RELAX_DUMP_CANON").ok())).as_deref()
}

fn code_sig(id: u32, f: &relax_backend::rir::Func, code: &[u8], alloc: u64, o3: bool) {
    static F: std::sync::OnceLock<Option<relax_session::sync::Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    if let Some(m) = F.get_or_init(|| {
        let f = std::env::var("RELAX_CODE_SIG").ok().and_then(|p| std::fs::File::create(p).ok()).map(relax_session::sync::Mutex::new);
        relax_backend::regalloc::SIG_ON.store(f.is_some(), Ordering::Relaxed);
        f
    }) {
        use std::io::Write;
        // the optimised RIR, absolute addresses (which differ between builds) masked
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let d = canon_slots(f.dump());
        let d = match crate::syms::unit() {
            Some(u) => crate::syms::canon_dump(u, &d),
            None => d,
        };
        if let Some(w) = dump_canon() {
            if f.name.ends_with(w) {
                eprintln!("== CANON {}\n{}", f.name, d);
            }
        }
        let b = d.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let mut j = i;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i {
                if j - i <= 6 {
                    for &c in &b[i..j] {
                        h = (h ^ c as u64).wrapping_mul(0x100_0000_01b3);
                    }
                }
                i = j;
            } else {
                h = (h ^ b[i] as u64).wrapping_mul(0x100_0000_01b3);
                i += 1;
            }
        }
        let mut name = match crate::syms::unit() {
            Some(u) => sig_name(u, id),
            None => f.name.clone(),
        };
        if o3 {
            name.push_str(" [O3]");
        } else if f.baseline {
            name.push_str(" [baseline]");
        }
        // RELAX_CODE_SIG_DIR=<dir>: each signed RIR too, as <dir>/<name hash>-<RIR hash>.rir (first line
        // the stable name): two runs' dirs diff function by function
        if let Some(dir) = sig_dir() {
            let nh = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, c| (h ^ c as u64).wrapping_mul(0x100_0000_01b3));
            let _ = std::fs::write(std::path::Path::new(&dir).join(format!("{:016x}-{:016x}.rir", nh, h)), format!("{}\n{}", name, d));
        }
        let _ = writeln!(m.lock().unwrap(), "{}\t{}\t{:016x}{:016x}", name, code.len(), h, alloc);
    }
}

fn debug_env() -> &'static (Option<String>, Option<String>) {
    static E: std::sync::OnceLock<(Option<String>, Option<String>)> = std::sync::OnceLock::new();
    E.get_or_init(|| crate::zone_alloc::kept_with(|| (std::env::var("RELAX_DUMP_RIR").ok(), std::env::var("RELAX_INL_TRACE").ok())))
}

fn dump_ship() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| crate::zone_alloc::kept_with(|| std::env::var("RELAX_DUMP_SHIP").ok())).as_deref()
}

thread_local! {
    /// export_o3_rir on this thread: Some(None) while compile_tier1 runs for it, Some(Some(f))
    /// once it took the optimised RIR
    static EXPORT_O3: std::cell::RefCell<Option<Option<relax_backend::rir::Func>>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// compile_tier1 builds the first code of a `#[relax(O3, always)]` slot (compile_o3_always)
    static O3_FIRST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static O3_FIRST_AT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// ... for the real-time reach, off the owner (reach_o3): Some(walked) -- its install walked
    /// the new code (realtime_walk_out) and whether that asks for a step
    static O3_REACH: std::cell::Cell<Option<Option<bool>>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// this thread builds O2 code (o2_thread)
    static O2_BUILD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// ... before the first present: from RIR that exists, no front ends under the lock
    static O2_SNAPSHOT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// O2 slots built from snapshots (or skipped) before the first present: built in full after it
static O2_LATER: relax_session::sync::Mutex<Vec<(usize, u32)>> = relax_session::sync::Mutex::new(Vec::new());

thread_local! {
    /// a wasm export's shipping build on this thread (export_rir): normal RIR is built as O1 builds
    /// without O3 (`Func::full`: the whole O1 pipeline, Relax core's helpers inlined everywhere),
    /// its inline candidates too -- an AOT build, not a tier below a JIT's O3
    static EXPORT_FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// build_rir_body's second optimisation of an export O1 build: the size-first body a cold
    /// slot ships (wasm_export::take_size_first)
    static SIZE_FIRST_BUILD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The O1 inliner's limits: a wasm export's size-first build takes its own (wasm_export::o1_inline_limits);
/// RELAX_O1_INLINE=hint,leaf,leaf_blocks,chain overrides every O1 build (tests of the inliner's
/// callers under other limits: diff_fast, the tier fuzzer)
/// (RELAX_O1_INLINE_FN=a,b: ... only in callers whose name contains one of them: bisection)
fn o1_inline_limits(options: &crate::options::Options, caller: &str) -> relax_codegen::opt::InlineLimits {
    let lim = relax_codegen::opt::InlineLimits::tier0(options);
    let lim = if export_full() && SIZE_FIRST_BUILD.with(|c| c.get()) { crate::wasm_export::o1_inline_limits(lim, "RELAX_WASM_EXPORT_O1_INLINE", Some(crate::wasm_export::EXPORT_O1_INLINE)) } else { lim };
    static FNS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let fns = FNS.get_or_init(|| std::env::var("RELAX_O1_INLINE_FN").map(|v| v.split(',').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default());
    if !fns.is_empty() && !fns.iter().any(|p| caller.contains(p.as_str())) {
        return lim;
    }
    crate::wasm_export::o1_inline_limits(lim, "RELAX_O1_INLINE", None)
}

/// slots ever queued (each is built once; live patches rebuild through the usual paths)
static O2_SEEN: relax_session::sync::Mutex<Option<std::collections::HashSet<(usize, u32)>>> = relax_session::sync::Mutex::new(None);

/// O2 builds installed, their worker CPU ns (front + back end), dropped builds, the main
/// thread's unit-lock wait ns while the O2 worker held it, and the number of such waits
pub static O2_STATS: [AtomicU64; 5] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

pub static O2_DROPS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static O2_NOOPS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// O2 builds begun: the O2 worker's jobs (one requeued while a lazy compile of its slot runs counts
/// again) and prebuild_callees' builds
static O2_TAKEN: AtomicU64 = AtomicU64::new(0);

/// O2 takes dropped by take_prefronted, by cause (TD_*), and for failed fronts by AF_* reason
/// (own slot, a candidate's)
static O2_TAKE_DROPS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

static O2_FRONT_FAILS: [[AtomicU64; 15]; 2] = [[const { AtomicU64::new(0) }; 15], [const { AtomicU64::new(0) }; 15]];

fn o2_trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_O2_TRACE").is_some())
}

/// O2 builds cancelled or not started because the slot went on to its counted or O3 build
static O2_SUPERSEDED: AtomicU64 = AtomicU64::new(0);

static OFFERED: std::sync::OnceLock<relax_session::sync::Mutex<std::collections::HashSet<(usize, u32)>>> = std::sync::OnceLock::new();
static BASE: relax_session::sync::Mutex<BaseSlots> = relax_session::sync::Mutex::new(BaseSlots { released: false, hit: Vec::new(), twins: Vec::new() });

/// baseline slots whose cost check found them running but under the threshold (rt_hot, no unit lock): their
/// O2 builds, queued by the first O3 worker (drain_slow_base)
static SLOW_BASE: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());
/// Hot loops request stub materialization from the owner without blocking the program thread.
static PENDING_STUB_ARMS: relax_session::sync::Mutex<Vec<(usize, u32)>> = relax_session::sync::Mutex::new(Vec::new());


// (counted code goes only with an install, a patch or a reclaim: none since the last look, no
// owner request)
static FORGET_SEEN: AtomicU64 = AtomicU64::new(u64::MAX);

/// The first O3 worker's poll (no lock held): SLOW_BASE's O2 builds, and (at most once a second)
/// the parked counting entries whose counted code is gone.
fn drain_slow_base() {
    static LAST_FORGET: AtomicU64 = AtomicU64::new(0);
    let ids = std::mem::take(&mut *SLOW_BASE.lock().unwrap_or_else(|e| e.into_inner()));
    let now = wall_ns();
    let code = COMPILED_FNS.load(Ordering::Relaxed) + TIER1_INSTALLS.load(Ordering::Relaxed) + PATCH_EPOCH.load(Ordering::Relaxed) + reclaim_generation();
    let forget = now.saturating_sub(LAST_FORGET.load(Ordering::Relaxed)) >= PGO_WORK_NS
        && FORGET_SEEN.load(Ordering::Relaxed) != code
        && COUNTING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.parked);
    if forget {
        FORGET_SEEN.store(code, Ordering::Relaxed);
    }
    let up = TIER_UNIT.load(Ordering::Acquire);
    let twins = !TWIN_PENDING.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    if ids.is_empty() && !forget && !twins || up.is_null() {
        return;
    }
    if forget {
        LAST_FORGET.store(now, Ordering::Relaxed);
    }
    owner::publish(|| unsafe {
        for id in ids {
            if (id as usize) < (&*up).fns.len() {
                base_running(up, id);
            }
        }
        if forget {
            pgo_forget(&*up);
        }
        if twins {
            drain_twin_pending(up);
        }
    });
}

fn settle_div() -> u64 {
    static D: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *D.get_or_init(|| std::env::var("RELAX_SETTLE_DIV").ok().and_then(|v| v.parse().ok()).filter(|&n: &u64| n > 0).unwrap_or(128))
}

fn settle_trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_SETTLE_TRACE").is_some()) || crate::run::VERBOSE.load(Ordering::Relaxed)
}

/// slots whose tier decision is final (T_FINAL) now
static FINAL_SLOTS: AtomicU64 = AtomicU64::new(0);

/// (trace) the settle's O2 builds by the slot's stored entry: no key, no entry, baseline, O1, O2, O3
static SETTLE_ENTRY_RANKS: [AtomicU64; 6] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

static SETTLE_TIER: relax_session::sync::Mutex<SettleTier> = relax_session::sync::Mutex::new(SettleTier { seen: [u64::MAX; 2], at_final: [0; 2], quiet_since: 0, window_at: 0, final_at: 0, rounds: 0, epoch: 0 });

/// Verified O1 rebuilds (o1v): slots whose cache entry is to become verified O1 code, served by
/// the O2 worker after its O2 work and only after the first present: (unit, slot)
/// slots ever queued for a verified O1 rebuild (each once)
static O1V_SEEN: relax_session::sync::Mutex<Option<std::collections::HashSet<(usize, u32)>>> = relax_session::sync::Mutex::new(None);

/// The cache keeps the session's final verified code: slot `id` gets a verified O1 build in the
/// background whose code replaces its entry when that is below O1 (record_o1_verified) --
/// `inlined` false: its SPEC-V verdict came clean after its code was built (that code is the
/// unverified lowering: baseline, calls to twins; cached callers kept calling the twins on every
/// warm launch); true: O3 inlined it and it has no standalone code (warm launches whose lower-tier
/// callers call it compiled it). Once per slot; owner thread (a unit call).
/// Slots queued for a standalone entry (o1v_enqueue `inlined`): they have no code of their own, so
/// any entry (a stored one, or one recorded since) is all they need
static O1V_STANDALONE: relax_session::sync::Mutex<Option<std::collections::HashSet<(usize, u32)>>> = relax_session::sync::Mutex::new(None);

crate::memo_local! {
    /// CPU time of the builds nested in each running build of this thread (innermost last):
    /// phases count exclusive time, without the callees and CTFE compiles they wait for
    static BUILD_CHILD: std::cell::RefCell<Vec<u64>>;
    /// slots this thread is building (begin_build .. end_build), innermost last, with their unit
    /// (its address: an auxiliary unit's slot numbers are its own)
    static BUILD_STACK: std::cell::RefCell<Vec<(usize, u32)>>;
}

thread_local! {
    /// a speculative worker: its fronts may suspend between bodies (prepare_rir)
    static IS_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

crate::memo_local! {
    /// Slots the running compile_batch_off_lock on this thread marked in flight during its fronts.
    static BATCH_FLIGHT: std::cell::RefCell<Vec<u32>>;
}

/// Off-owner requests claim even slots whose owner front has not begun yet.
type FlightShard = relax_session::sync::Mutex<crate::fxhash::HashMap<(usize, u32), LazyFlight>>;
static INFLIGHT_ENDS: std::sync::LazyLock<[FlightShard; 16]> =
    std::sync::LazyLock::new(|| std::array::from_fn(|_| Default::default()));
thread_local! {
    static LAZY_CLAIM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
static LAZY_FRONT_REQUESTS: AtomicU64 = AtomicU64::new(0);

/// Bumped whenever a build ends (reclaim_generation).
static BUILD_GEN: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// this request left out an inline candidate open in an earlier request lower on the
    /// owner's stack: its builds depend on timing (owner frames)
    static TAINTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A fresh build made solely for persistence must respect the same
/// enclosing-request exclusion as `install_compiled_inner`.
pub(crate) fn build_request_tainted() -> bool { TAINTED.with(|t| t.get()) }

crate::memo_local! {
    /// (unit, slot) whose RIR such a request stored: dropped when it ends (its code stays)
    static TAINT_BUILT: std::cell::RefCell<Vec<(usize, u32)>>;
}

thread_local! {
    /// a compile reached from JIT code in this request was cancelled (OwnerBusy) and got a
    /// panicking stub: the request is cancelled once a Rust frame can unwind
    static BUSY_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static DONE_RIR_FNS: AtomicU64 = AtomicU64::new(0);
static DONE_RIR_BYTES: AtomicU64 = AtomicU64::new(0);
static DONE_BODY_BYTES: AtomicU64 = AtomicU64::new(0);

/// O1 optimisation run on the owner inside publishes (takes), by slot kind x RIR given (lowered
/// off the owner) or lowered on the owner x mode: (count, ns). The run summary's `publish O1` line.
static PUB_OPT: relax_session::sync::Mutex<Option<HashMap<(u32, usize), (u64, u64)>>> = relax_session::sync::Mutex::new(None);

thread_local! {
    /// (instrument) why the owner is building RIR: 1 build_rir_or_skip, 2 rir_for_fact, 3 a prepare's
    /// candidate, 4 its upgrade (the outermost wins)
    static BUILD_WHY: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

static AHEAD_O3_ON: AtomicBool = AtomicBool::new(false);

/// queued, stand-ins built, linked from the disk cache for a first call, pauses for memory, times
/// it gave way, first calls that ran a stand-in
static AHEAD_O3_STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

static AHEAD_O3: relax_session::sync::Mutex<Option<AheadO3>> = relax_session::sync::Mutex::new(None);

/// The one load monitor of all run-ahead O3 threads, and what it last said.
static AHEAD_O3_LOAD: relax_session::sync::Mutex<Option<AheadLoad>> = relax_session::sync::Mutex::new(None);

static AHEAD_O3_FG_BUSY: AtomicBool = AtomicBool::new(true);

/// The OS ids of run-ahead O3's threads.
static AHEAD_O3_TIDS: relax_session::sync::Mutex<Vec<u64>> = relax_session::sync::Mutex::new(Vec::new());

thread_local! {
    /// compile_tier1 on this thread builds a stand-in (ahead_o3_item)
    static STANDIN_BUILD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Builds of run-ahead O3 in progress (counted among the tier-ups being built).
static AHEAD_O3_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Items run-ahead O3's threads are on.
static AHEAD_O3_WORKING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One thread scans for candidates at a time.
static AHEAD_O3_SCANNING: AtomicBool = AtomicBool::new(false);

/// Before this (wall_ns) there is no scan: a whole pass over the slots found nothing to queue.
static AHEAD_O3_NEXT_SCAN: AtomicU64 = AtomicU64::new(0);

/// The threads are giving way (one stretch of it counts once).
static AHEAD_O3_GAVE_WAY: AtomicBool = AtomicBool::new(false);

/// When the threads started (wall_ns).
static AHEAD_O3_SINCE: AtomicU64 = AtomicU64::new(0);

/// Over the O3 builds: sites with a record, sites rewritten, guarded arms, targets dropped (no
/// thunk, or no inlinable body of the call's signature), sites too spread over targets to guard.
static DEVIRT_STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Questions asked, answered (the parameter is not captured), taken from an earlier build's
/// answer, and the CPU ns spent
static FLAT_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

static FLAT_NOCAP: std::sync::LazyLock<relax_session::sync::Mutex<HashMap<(u32, u32), FlatAnswer>>> = std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new()));

/// Inlining + the passes after it, from a preparation alone (no unit access: callable
/// without the lock). Returns the optimised RIR and the inlined call sites (callee, rule).
/// RELAX_BACKEND_BENCH=<reps> (makepad check): every function's RIR as it enters the opt
/// pipeline (after inlining) is kept, and the back end (opt pipeline, address modes, loop
/// rotation, code generation) is replayed on copies at the end -- a back-end timing free of
/// the front end and of machine noise from the compile order.
fn backend_bench_on() -> bool {
    static B: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *B.get_or_init(|| std::env::var_os("RELAX_BACKEND_BENCH").is_some())
}

static BENCH_CAPTURE: relax_session::sync::Mutex<Vec<(relax_backend::rir::Func, relax_codegen::opt::OptCfg, Option<relax_backend::passes::RoReader>, bool)>> = relax_session::sync::Mutex::new(Vec::new());

fn optimize_rir_inner(options: &crate::options::Options, id: u32, prep: Prep) -> Result<(relax_backend::rir::Func, Vec<(u32, usize)>), String> {
    let _census_opt = relax_codegen::exec_census::phase(4);
    let Prep { func, cfg, callees, ro, relayout, name, deferred, facts } = prep;
    debug_assert!(deferred.is_empty());
    if func.baseline {
        let mut func = func;
        if !facts.is_empty() {
            relax_codegen::opt::demote_invokes(&mut func, &|c| facts.iter().any(|x| x.0 == c && x.1));
            func.nounwind_inputs = facts;
        }
        let mut inlined = Vec::new();
        if cfg.inline && !callees.is_empty() {
            let get = |c: u32| -> Option<(*const relax_backend::rir::Func, u8)> { callees.iter().find(|x| x.0 == c).map(|x| (&*x.1 as *const relax_backend::rir::Func, x.2)) };
            let ti = relax_backend::stats::pass_clock();
            // Candidates can be baseline bodies too: conservatively keep their unwind edges.
            use relax_codegen::opt::{inline_calls, inline_calls_hop1, InlineLimits};
            inlined = if baseline_leaf_only(options) {
                inline_calls_hop1(options, &mut func, id, &get, &|_| false, &InlineLimits::baseline_leaf())
            } else {
                inline_calls(options, &mut func, id, &get, &|_| false, &InlineLimits::baseline())
            };
            relax_backend::stats::pass_time(5, ti);
            note_provisional_candidates(&mut func, &callees);
        }
        baseline_rir(options, &mut func, ro);
        // Only tail_nounwind_facts were asked: other missing answers conservatively mean false.
        verify_pass(&func, "baseline");
        if let Some(w) = debug_env().0.as_deref() {
            if dump_rir_match(&name, w) { eprintln!("{}", func.dump()); }
        }
        return Ok((func, inlined));
    }
    let queries = crate::nounwind::QueryCx::new(&callees);
    let mut capture = None;
    let result = queries.optimize(id, func, &mut |func, nounwind| {
        // the candidates' answers, and the tail-shaped invokes' (tail_nounwind_facts)
        let known = |c: u32| nounwind(c) || facts.iter().any(|x| x.0 == c && x.1);
        let nounwind: &dyn Fn(u32) -> bool = &known;
        let mut inlined = Vec::new();
        if cfg.inline {
            let get = |c: u32| -> Option<(*const relax_backend::rir::Func, u8)> { callees.iter().find(|x| x.0 == c).map(|x| (&*x.1 as *const relax_backend::rir::Func, x.2)) };
            let ti = relax_backend::stats::pass_clock();
            inlined = relax_codegen::opt::inline_calls(options, func, id, &get, nounwind, &o1_inline_limits(options, &func.name));
            relax_backend::stats::pass_time(5, ti);
        }
        static HIST_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if backend_bench_on() {
            capture = Some(func.clone());
        }
        let t_dbg = if *HIST_ON.get_or_init(|| std::env::var_os("RELAX_OPT_HIST").is_some()) { cpu_ns() } else { 0 };
        let full = !TIER1_ENABLED.load(Ordering::Relaxed) || func.full;
        opt_pipeline(options, func, ro, &cfg, relayout, full, nounwind);
        if t_dbg != 0 {
            let n: usize = func.blocks.iter().map(|b| b.insts.len()).sum();
            let bucket = match n { 0..=15 => 0, 16..=63 => 1, 64..=255 => 2, 256..=1023 => 3, 1024..=4095 => 4, _ => 5 };
            relax_codegen::opt::HIST[bucket].fetch_add(cpu_ns() - t_dbg, Ordering::Relaxed);
            relax_codegen::opt::HIST[6 + bucket].fetch_add(1, Ordering::Relaxed);
        }
        if let Some(w) = debug_env().0.as_deref() {
            if dump_rir_match(&name, w) {
                eprintln!("{}", func.dump());
            }
        }
        let tv = relax_backend::stats::pass_clock();
        let v = func.verify();
        relax_backend::stats::pass_time(13, tv);
        if let Err(e) = v {
            return Err(format!("RIR verify after opt: {}\n{}", e, func.dump()));
        }
        Ok(inlined)
    });
    let mut result = result;
    if let Ok((optimized, _)) = &mut result {
        for &(c, v) in &facts {
            match optimized.nounwind_inputs.iter_mut().find(|x| x.0 == c) {
                Some(x) => x.1 |= v,
                None => optimized.nounwind_inputs.push((c, v)),
            }
        }
        optimized.nounwind_inputs.sort_unstable();
        note_provisional_candidates(optimized, &callees);
    }
    if let (Some(mut input), Ok((optimized, _))) = (capture, &result) {
        input.nounwind_inputs = optimized.nounwind_inputs.clone();
        BENCH_CAPTURE.lock().unwrap().push((input, cfg, ro, relayout));
    }
    result
}

/// (instrument) the inline candidates prepare_rir_from took, by caller tier (baseline, O1, full) and
/// by the state of the callee RIR it took (INLINE_STATE_NAMES), and the candidates it left out
/// because their borrow-check verdict was pending: what a caller's O1 RIR depended on besides the
/// source. Verbose summary.
pub static INLINE_STATE: [AtomicU64; 30] = [const { AtomicU64::new(0) }; 30];

/// `full`: the second SROA round (after the first simplify) -- O3, or O1 when it is
/// the only tier; with O3 on, O1 runs one round (counter opt CPU -20%)
/// RELAX_COMPILE_WATCH=<seconds>: a watcher thread prints every optimisation that has been
/// running longer than that (function, instructions, thread) -- finds a compile that does not
/// finish without a debugger.
pub fn compile_watch(what: Option<(&str, usize)>) {
    match &what {
        Some((n, _)) => crate::tui::item_begin(n),
        None => crate::tui::item_end(),
    }
    static ON: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let secs = *ON.get_or_init(|| {
        let s = std::env::var("RELAX_COMPILE_WATCH").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        if s > 0 {
            { let _k = crate::zone_alloc::kept();
            let _ = crate::run_threads::spawn("run-compile-watch", move || while crate::run_threads::sleep(std::time::Duration::from_secs(s)) {
                let g = WATCH.lock().unwrap_or_else(|e| e.into_inner());
                let steps = WATCH_STEPS.load(Ordering::Relaxed);
                if steps == WATCH_PREV.swap(steps, Ordering::Relaxed) {
                    // no progress at all: ask the thread that made the last step where it is
                    WATCH_DUMP.store(true, Ordering::SeqCst);
                    let owner = owner::owner_tid();
                    let n = WATCH_ROUND.fetch_add(1, Ordering::Relaxed);
                    let target = if n % 2 == 1 && owner != 0 { owner } else { WATCH_LAST.load(Ordering::Relaxed) };
                    eprintln!("relax watch: owner thread {:#x} serving {}, last stepping thread {:#x}; asking {:#x}", owner, owner::serving_note(), WATCH_LAST.load(Ordering::Relaxed), target);
                    os::thread::kick(target);
                }
                eprintln!("relax watch: {} steps so far; now: {}", WATCH_STEPS.load(Ordering::Relaxed), g.iter().map(|x| format!("{:?} {} ({} s)", x.0, x.1 .0, x.1 .2.elapsed().as_secs())).collect::<Vec<_>>().join(" | "));
                for (t, (n, k, at, pt)) in g.iter() {
                    if at.elapsed().as_secs() >= s {
                        eprintln!("relax watch: {:?} optimising {} ({} insts) for {} s", t, n, k, at.elapsed().as_secs());
                        if at.elapsed().as_secs() >= 2 * s {
                            WATCH_DUMP.store(true, Ordering::SeqCst);
                            os::thread::kick(*pt);
                        }
                    }
                }
            });
            }
        }
        s
    });
    if secs > 0 {
        WATCH_LAST.store(os::thread::current(), Ordering::Relaxed);
        // the OS thread id: std::thread::current() panics during TLS teardown (key_dtor compiles)
        let me = os::thread::current();
        let mut g = WATCH.lock().unwrap_or_else(|e| e.into_inner());
        match what {
            Some((name, insts)) => {
                let _k = crate::zone_alloc::kept();
                WATCH_STEPS.fetch_add(1, Ordering::Relaxed);
                let e = (name.to_string(), insts, std::time::Instant::now(), os::thread::current());
                match g.iter_mut().find(|x| x.0 == me) {
                    Some(x) => x.1 = e,
                    None => g.push((me, e)),
                }
            }
            None => g.retain(|x| x.0 != me),
        }
    }
}

static WATCH: relax_session::sync::Mutex<Vec<(u64, (String, usize, std::time::Instant, u64))>> = relax_session::sync::Mutex::new(Vec::new());

/// set while the watcher signals a stuck thread for its pc (the watchdog signal's handler)
pub(crate) static WATCH_DUMP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static WATCH_STEPS: AtomicU64 = AtomicU64::new(0);
static WATCH_PREV: AtomicU64 = AtomicU64::new(u64::MAX);
static WATCH_LAST: AtomicU64 = AtomicU64::new(0);
static WATCH_ROUND: AtomicU64 = AtomicU64::new(0);

fn dump_input() -> Option<&'static str> {
    static VALUE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VALUE.get_or_init(|| crate::zone_alloc::kept_with(|| std::env::var("RELAX_DUMP_INPUT").ok())).as_deref()
}

thread_local! { static CORO_TRACE: std::cell::Cell<(usize, u64)> = const { std::cell::Cell::new((0, 0)) }; }

/// RELAX_TRACE=coro: coroutine frame lowerings, timed (CoroTrace), and layouts so far served
/// outside them
fn coro_trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_TRACE").is_ok_and(|v| v.split(',').any(|x| x == "coro")))
}

thread_local! {
    /// Layouts so far this thread served (frame_missing: a coroutine whose poll function is being
    /// lowered, its state without the saved locals). A lowering, a constant evaluation or a vtable
    /// build that saw it move was built from an incomplete layout: it publishes no code and no value.
    static PARTIAL_LAYOUTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// coro_frame's nesting on this thread
    static CORO_NEST: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// poll functions whose frame came from a lowering that met a layout so far: lowered again at
    /// the outermost coro_frame's end (coro_relower)
    static CORO_RELOWER: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    /// slots whose RIR was built from a layout so far: dropped at the outermost coro_frame's end
    static CORO_STALE: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
    /// the members of the cycle the current lowering's E0733 closed (lower.rs finish, coro_frame)
    static CORO_CYCLE: std::cell::RefCell<Vec<TyId>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// RELAX_TRACE=typeck:<fn substring>,lower:<fn substring>: print each matching phase start
/// (a debugger-free way to see where the front end is).
fn trace_on() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var("RELAX_TRACE").is_ok())
}

fn trace(phase: &str, name: &str) {
    static SPEC: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    let spec = SPEC.get_or_init(|| {
        let _k = crate::zone_alloc::kept();
        let mut v = Vec::new();
        if let Ok(s) = std::env::var("RELAX_TRACE") {
            for part in s.split(',') {
                if let Some((p, f)) = part.split_once(':') {
                    v.push((p.to_string(), f.to_string()));
                }
            }
        }
        v
    });
    for (p, f) in spec {
        if p == phase && name.contains(f.as_str()) {
            eprintln!("trace: {} {}", phase, name);
        }
    }
}

thread_local! {
    /// gate_lower runs: a lowering made ahead stays for the build it was made for
    static GATE_LOWER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The skipped modules (Rust file selection) failed builds looked into: the post-boot loader
/// loads them at the next outer compile (load_deferred).
/// (unit, outermost build of that unit on the failing thread, (skipped module, name)): misses of
/// failed builds, loaded into that unit only.
static DEFERRED_MISSING: relax_session::sync::Mutex<Vec<(usize, u32, (u32, String))>> = relax_session::sync::Mutex::new(Vec::new());

/// The message of a build that needs a skipped module: no error stub is installed for it,
/// its callers' builds fail too, and the outer compile loads the module and builds again.
/// Statics whose initializer failed for a module not loaded yet (by unit and DefId): their storage
/// stays; static_addr runs the initializer again.
static DEFERRED_STATICS: relax_session::sync::Mutex<std::collections::BTreeSet<(usize, u32)>> = relax_session::sync::Mutex::new(std::collections::BTreeSet::new());

thread_local! {
    /// A build on this thread ran into code that needs a skipped module (a static whose
    /// initializer failed for it): the builds up to the outer compile fail and are retried.
    static DEFERRED_ABORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Builds in progress on this thread (a static evaluated outside any build cannot defer).
    static BUILD_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// An evaluation on this thread met a constant whose body has type errors (refuses_tainted):
    /// the evaluations it is part of fail as already reported.
    static TAINTED_REFUSAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn deferred_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_DEFERRED_TRACE").is_some())
}

/// Skipped modules a front reader's request needed (`load_deferred`), by unit: it loads them once
/// its read has ended (`load_wanted`).
static LOAD_WANTED: std::sync::Mutex<Vec<(usize, u32)>> = std::sync::Mutex::new(Vec::new());

/// Modules the post-boot loader loaded (run.rs reports it).
pub static DEFERRED_LOADS: AtomicU64 = AtomicU64::new(0);

/// Hot-reload work in progress (a save being read, a transaction): the completion loader waits.
pub static RELOADING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The ops whose source body a build lowered instead of their shim (warn_unbound_op), by key:
/// each said once.
static UNBOUND_OPS: relax_session::sync::Mutex<Vec<Box<str>>> = relax_session::sync::Mutex::new(Vec::new());

thread_local! {
    /// SPEC-V: (the slot whose body this thread lowers for its unverified-mode twin, the twin)
    /// (lower.rs Lcx::new)
    pub(crate) static PLAIN_LOWER: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
}

unsafe fn build_rir_lowered_as(up: *mut Unit, id: u32) -> Result<relax_backend::rir::Func, String> {
    // The statics are here for their paths (tools/run/fixture/process_statics.tsv).
    let slow_typeck = {
        static SLOW: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        &SLOW
    };
    let slow_lower = {
        static SLOW: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        &SLOW
    };
    build_rir_lowered_as_body(up, id, slow_typeck, slow_lower)
}

/// Bodies the owner type-checked or lowered itself before the first present (no lowering ahead to
/// take), by row: checked ahead, checked by constant evaluation, checked on the owner, closures:
/// [count, cpu ns of check + lowering, nested builds excluded] (the first-present line)
pub(crate) static OWNER_LOWERS: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];

static INLINE_STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// The O3 optimisation of a function (backend lane): `func` is a copy of its O1
/// RIR, `get` gives the callees' RIR (snapshot). Returns the inlined callees.
fn tier1_optimize(options: &crate::options::Options, func: &mut relax_backend::rir::Func, id: u32, name: &str, snap: &[(u32, std::sync::Arc<relax_backend::rir::Func>, u8)], get: &dyn Fn(u32) -> Option<(*const relax_backend::rir::Func, u8)>, single: &dyn Fn(u32, u32) -> bool, ro: Option<relax_backend::passes::RoReader>, cfg: &relax_codegen::opt::OptCfg, nounwind: &dyn Fn(u32) -> bool, frequencies: &mut dyn FnMut(usize, &relax_backend::rir::Func) -> Option<Vec<f32>>, hot: bool, outline: OutlineRequest<'_>, rule_tally: &mut [u32; relax_codegen::opt::RULE_NAMES.len()]) -> Vec<(u32, usize)> {
    tier1_optimize_body(options, func, id, name, snap, get, single, ro, cfg, nounwind, frequencies, hot, outline, rule_tally, &INLINE_STATS)
}

/// The stamps of the last two bodies seen per slot (its body and its counted copy), by address:
/// the `Weak` keeps the address from naming another body, and a body with a `Weak` is never
/// changed in place.
static BODY_STAMPS: std::sync::LazyLock<relax_session::sync::Mutex<StampMemo>> = std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new()));

/// Each snapshot callee's last counted copy: (the body it was made from, the body with the
/// profile's counts on its blocks).
static COUNTED_COPIES: std::sync::LazyLock<relax_session::sync::Mutex<CountedCopies>> = std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new()));

static PREP_SHARED: PrepSharedCache = PrepSharedCache::new();

#[cfg(test)]
mod ahead_o3_tests;

#[cfg(test)]
mod devirt_tests;

#[cfg(test)]
mod flat_nocapture_tests;

#[cfg(test)]
mod inline_bodies_tests;

#[cfg(test)]
mod pgo_xcrate_tests;

#[cfg(test)]
mod ip_summary_tests;

/// Diagnostic sampling cadence in milliseconds. A comma-separated sequence
/// (for example 8,20,11,17) also exercises irregular/coalesced sampling.
pub(crate) fn sample_periods() -> &'static [u64] {
    static PERIODS: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();
    PERIODS.get_or_init(|| {
        let _k = crate::zone_alloc::kept();
        std::env::var("RELAX_SAMPLE_MS").ok().and_then(|s| {
            s.split(',').map(|v| v.trim().parse::<u64>().ok()
                .filter(|v| (1..=1000).contains(v))).collect::<Option<Vec<_>>>()
        }).filter(|v| !v.is_empty()).unwrap_or_else(|| vec![SAMPLE_MS])
    })
}

static EXEC_LO: AtomicU64 = AtomicU64::new(0);
static EXEC_HI: AtomicU64 = AtomicU64::new(0);

/// threads running JIT code: (thread id, call_jit nesting depth, OS sampling handle)
static SAMPLED: relax_session::sync::Mutex<Vec<(u64, u32, os::sample::Handle)>> = relax_session::sync::Mutex::new(Vec::new());

static SAMPLER: std::sync::Once = std::sync::Once::new();

/// The CPU sampler runs for a profile (RELAX_PROFILE) and for a wasm export's run (its
/// samples pick the shipping O3 set: wasm_export::sampled_hot).
/// Both settings are read once per process, so concurrent first readers cache the same answer.
#[inline]
fn sampling_on() -> bool {
    static STATE: AtomicU8 = AtomicU8::new(0);
    const OFF: u8 = 1;
    const ON: u8 = 2;
    match STATE.load(Ordering::Relaxed) {
        OFF => false,
        ON => true,
        _ => {
            let on = profile_path().is_some() || crate::wasm_export::enabled();
            STATE.store(if on { ON } else { OFF }, Ordering::Relaxed);
            on
        }
    }
}

fn sample_trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var("RELAX_SAMPLE_TRACE").is_ok())
}

/// RELAX_DUMP=<suffix>[,<suffix>..]: machine code (.bin / O3 .t1.bin) and RIR (.rir) of the fns whose
/// name ends with one of the suffixes go to <RELAX_DUMP_DIR, default /tmp>/relax_dump_<suffix, :: -> _>
/// (a SPEC-V twin's too: named `.<n>.twin` with RELAX_DUMP_EACH, else it shares the fn's files).
/// (tools: bench_rt/asmdiff.py)
fn dump_base(name: &str) -> Option<String> {
    // no suffixes = off; not an Option: a `None` would carry a stack temporary's payload bytes (zone check 2)
    static DUMP: std::sync::OnceLock<(Vec<String>, String)> = std::sync::OnceLock::new();
    let (wants, dir) = DUMP.get_or_init(|| crate::zone_alloc::kept_with(|| match std::env::var("RELAX_DUMP") {
        Ok(w) => (w.split(',').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect(), std::env::var("RELAX_DUMP_DIR").unwrap_or_else(|_| "/tmp".to_string())),
        Err(_) => (Vec::new(), String::new()),
    }));
    // a SPEC-V twin (`<fn> [unverified]`, which runs first) dumps under its fn's suffix too
    let plain = name.strip_suffix(" [unverified]").unwrap_or(name);
    let w = wants.iter().find(|w| plain.ends_with(w.as_str()))?;
    // RELAX_DUMP_EACH=1: every build its own files (instances of one generic share a name)
    static EACH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *EACH.get_or_init(|| std::env::var_os("RELAX_DUMP_EACH").is_some()) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Some(format!("{}/relax_dump_{}.{}{}", dir, w.replace("::", "_"), n, if plain.len() < name.len() { ".twin" } else { "" }));
    }
    Some(format!("{}/relax_dump_{}", dir, w.replace("::", "_")))
}

/// RELAX_PROFILE=<path>: the sampler also counts each JIT-code sample's own function (no callers) and
/// rewrites <path> every 0.5 s (and when the unit is dropped): `samples<TAB>tier<TAB>code bytes<TAB>name`, hottest first.
/// A profile of steady-state hot code for the asm-diff ranking (bench_rt/rank.py), not a timing.
fn profile_path() -> Option<&'static str> {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&P, "RELAX_PROFILE")
}

static T: std::sync::OnceLock<(std::time::Instant, u64)> = std::sync::OnceLock::new();

/// RELAX_FIELD_PROF=<path> (with RELAX_PROFILE, steady from RELAX_PROFILE_FROM_MS): every struct
/// field reached through memory in lowered code is a site; profile_write also writes <path>:
/// `samples<TAB>fn<TAB>file:line<TAB>type<TAB>field index<TAB>field<TAB>offset<TAB>size<TAB>struct
/// size<TAB>struct align<TAB>fixed layout (repr C/packed/int)`, samples = the steady samples on the
/// site's source line. A measurement of how scattered hot fields are (no timing, no counters).
pub fn field_prof_on() -> bool {
    static E: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    relax_session::phase::env_once(&E, "RELAX_FIELD_PROF").is_some()
}

/// field sites by (fn, type, field, line): one entry per distinct access per line
static FIELD_SITES: relax_session::sync::Mutex<Option<std::collections::HashMap<(String, String, u32, u32, u32), FieldSite>>> = relax_session::sync::Mutex::new(None);

/// steady samples per source position (file << 32 | byte), for RELAX_FIELD_PROF
static FIELD_HIST: relax_session::sync::Mutex<Option<std::collections::HashMap<u64, u64>>> = relax_session::sync::Mutex::new(None);

/// RELAX_PROFILE counts per fn name (a process can run several units: build scripts, proc-macro
/// hosts, the program): (samples, O3?, code bytes)
static PROFILE: relax_session::sync::Mutex<Option<std::collections::HashMap<String, (u64, bool, u32)>>> = relax_session::sync::Mutex::new(None);

/// (fn name, code start, code offset) -> samples, for the fns RELAX_DUMP names (written next to their dumps as .prof)
static PC_PROFILE: relax_session::sync::Mutex<Option<std::collections::HashMap<(String, u64, u32), u64>>> = relax_session::sync::Mutex::new(None);

/// current code start per dumped fn name (the .prof keeps the samples of that code only)
static PC_CODE: relax_session::sync::Mutex<Option<std::collections::HashMap<String, (u64, bool)>>> = relax_session::sync::Mutex::new(None);

static PROGRESS: std::sync::Once = std::sync::Once::new();

// an unchanged state is not written again (a reader sees the same file)
static WRITTEN: relax_session::sync::Mutex<String> = relax_session::sync::Mutex::new(String::new());

/// True when it wrote a changed state.
fn o3_progress_write(last: &mut std::time::Instant) -> bool {
    static PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let Some(path) = relax_session::phase::env_once(&PATH, "RELAX_O3_PROGRESS") else { return false };
    if last.elapsed() < std::time::Duration::from_millis(100) {
        return false;
    }
    *last = std::time::Instant::now();
    // (PGO: slots in their counting window are O3 builds to come)
    let pending = queue::counts()[2] + TIER_ACTIVE.lock().map_or(0, |a| a.len()) + usize::from(startup_holds_tier1())
        + COUNTING.lock().map_or(0, |c| c.iter().filter(|e| !e.parked).count());
    let line = format!("{} {}\n", pending, TIER1_INSTALLS.load(Ordering::Relaxed));
    let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    if *written == line {
        return false;
    }
    let tmp = format!("{}.tmp", path);
    if std::fs::write(&tmp, &line).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
    crate::zone_alloc::kept_with(|| *written = line);
    true
}

fn sampler_thread() {
    // The statics are here for their paths (tools/run/fixture/process_statics.tsv).
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    sampler_thread_body(&T0)
}

#[cfg(test)]
mod forget_unit_slots_tests;

/// RELAX_O3_TRACE: why and when the build in flight for a slot was queued
static TRACE_WHY: relax_session::sync::Mutex<std::collections::BTreeMap<u32, (u8, u64)>> = relax_session::sync::Mutex::new(std::collections::BTreeMap::new());

/// RELAX_O3_TRACE: builds per slot so far
static TRACE_BUILDS: relax_session::sync::Mutex<std::collections::BTreeMap<u32, u32>> = relax_session::sync::Mutex::new(std::collections::BTreeMap::new());

/// O3 is on for this process (O1 then runs the cheaper pipeline)
pub(crate) static TIER1_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static TIER_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TRAMP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// RELAX_LOOP_COUNTERS=0: no back-edge counters (loops in rarely entered functions stay at
/// their first tier; A/B)
fn loops_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_LOOP_COUNTERS").map_or(true, |v| v != "0"))
}

#[cfg(test)]
mod tier_cost_tests;

thread_local! {
    /// makepad inspect's O3 build on this thread (compile_tier1_inspect): the edit putting its
    /// probes into the root RIR (None: an inliner's plain O3 build), and whether one runs
    static INSPECT_O3: std::cell::Cell<(bool, Option<*mut (dyn FnMut(&mut relax_backend::rir::Func, &Unit) + 'static)>)> = const { std::cell::Cell::new((false, None)) };
}

static TIER_UNIT: std::sync::atomic::AtomicPtr<Unit> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

#[cfg(test)]
pub(crate) unsafe fn clear_runtime_unit_for_test(expected: *mut Unit) {
    let _ = TIER_UNIT.compare_exchange(expected, std::ptr::null_mut(), Ordering::SeqCst, Ordering::SeqCst);
    if UNIT == expected {
        UNIT = std::ptr::null_mut();
    }
}

// Protected in queue -> active order: a popped job stays pinned through snapshot, codegen
// and install (including unwinding). T_QUEUED also means already tiered, so it cannot be
// used as the settle pin. The unit lock alone does not cover off-lock O3 work.
static TIER_ACTIVE: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());

/// queued O3 builds: (slot, why: Q_*, queued at wall_ns, rate at enqueue: cost units per second, or a
/// counted window's RIR instructions per second for Q_PROFILED). The workers' ordered
/// set (OWNERARCH.DESIGN.md §5.3): program threads never take it -- a count stub (rt_hot) pushes
/// onto TIER_INBOX, which the common queue drains before selecting work.
/// rt_hot's queue (rule I-CALL: atomics only): a Treiber stack of slots through their tier records'
/// link words; the T_COUNTING -> T_QUEUED CAS puts a slot in it at most once.
static TIER_INBOX: crate::lockfree::IdStack = crate::lockfree::IdStack::new();
/// Monotonic even generator (`>= T_TRANSIENT_MIN`) for unique off-owner transient tokens in
/// `tier_rec[3]` (even: queue/recount, odd `| 1`: unfinal). Eliminates ABA across live patches.
static TIER_TOK: AtomicU64 = AtomicU64::new(T_TRANSIENT_MIN);

/// Queue activity generation, sampled by periodic housekeeping to detect idle work.
static TIER_GEN: AtomicU64 = AtomicU64::new(0);

/// SPEC-V: slots just queued hot (drain_tier_inbox) whose code is unverified or a twin's; a pool
/// worker asks for their verdicts (prioritize_hot_verdicts).
static HOT_VERDICTS: relax_session::sync::Mutex<Vec<u32>> = relax_session::sync::Mutex::new(Vec::new());

fn prep_verify() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_PREP_VERIFY").is_some())
}

fn prep_inline_stats() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_INLINE_STATS").is_ok_and(|v| v == "prep"))
}

fn tier1_install_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_O3_TRACE").is_ok())
}

fn tier1_trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_O3_TRACE").is_some())
}

static AWAIT_VERDICT: relax_session::sync::Mutex<Vec<(u32, Await)>> = relax_session::sync::Mutex::new(Vec::new());

/// the verdict/patch state the last sweep saw (a new waiting promotion resets it)
static SWEPT: AtomicU64 = AtomicU64::new(u64::MAX);

static SWEEP_STATE: relax_session::sync::Mutex<SweepState> = relax_session::sync::Mutex::new(SweepState { unit: 0, patches: 0, epoch: 0, flagged: Vec::new(), cleared: Vec::new() });

thread_local! {
    /// sweep_verdicts' own refresh_verified calls (its slots are handled by that sweep)
    static IN_SWEEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// SPEC-V repro hook: every fn body's verdict reads as pending while held (no stored verdict
/// either), so the code built meanwhile is unverified code calling twins; the release is one verdict
/// change for all of them at once (the next sweep looks at every flagged slot). 0 off, 1 held
/// (tests), 2 `RELAX_SPECV_HOLD=<ms>`: held until <ms> after the first present.
pub(crate) static SPECV_HOLD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);

/// releases of SPECV_HOLD so far (part of the sweep's state: a release makes a full sweep)
pub(crate) static SPECV_RELEASES: AtomicU64 = AtomicU64::new(0);

fn specv_hold_ms() -> Option<u64> {
    static MS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MS.get_or_init(|| std::env::var("RELAX_SPECV_HOLD").ok().and_then(|v| v.parse().ok()))
}

/// verified O1 rebuilds that met held verdicts (o1v_begin): queued again at the release
static O1V_HELD: relax_session::sync::Mutex<Vec<(usize, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// Provisional bodies (Func::pending) waiting for their completion build: (unit, slot, its pending
/// slots) -- kept here, as the slot's RIR may be dropped meanwhile (its code and entry stay
/// provisional). Only bodies this session built: a provisional entry linked from the cache is
/// valid code for its recorded inputs and starts nothing.
static PROVISIONAL: relax_session::sync::Mutex<Vec<(usize, u32, Vec<u32>)>> = relax_session::sync::Mutex::new(Vec::new());

/// (verbose run summary) provisional bodies stored, their completion builds queued, the
/// provisional bodies replaced by a complete one, preparations that left out slots whose fronts a
/// take could not make, fact answers from a body not complete, and completion builds discarded
/// (they came out provisional again)
pub static PROVISIONAL_COUNT: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// (verbose run summary) the pending slots of the discarded completion builds, by the slot's
/// state then (pend_why): PEND_WHY_NAMES
static PEND_WHY: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Completion builds queued and not finished: (unit, slot). o2_finish discards one that comes
/// out provisional again.
static COMPLETING: relax_session::sync::Mutex<Option<std::collections::HashSet<(usize, u32)>>> = relax_session::sync::Mutex::new(None);

/// Slots whose code was linked from a provisional entry (cache.rs TIER_PROVISIONAL): (unit,
/// slot) -> its level (baseline 0, O1 1, O2 2).
static LINKED_PROVISIONAL: relax_session::sync::Mutex<Option<HashMap<(usize, u32), u8>>> = relax_session::sync::Mutex::new(None);

/// (verbose run summary) builds started for slots linked from a provisional entry: verified O1
/// rebuilds (other than the completion of a body this session built) of baseline code (an
/// unverified lowering's: SPEC-V's rebuild once its verdict is in) and of code at O1 or above,
/// O2 builds over O2 code, and O2 builds over lower code (tier-ups of a hot slot, as complete
/// code gets them). The second and third are builds the provisional flag would start: none.
static LINKED_PROVISIONAL_BUILDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// SPEC-V: the verdicts moved (or a patch landed): flagged slots whose verdict is clean become
/// verified, and the promotions that waited for them run. A no-op until `lazy::RECORDED` or the patch
/// epoch changes. Any thread; the unit is read under a unit call.
pub fn sweep_verdicts() {
    // The statics are here for their paths (tools/run/fixture/process_statics.tsv).
    static SWEEP_AT: AtomicU64 = AtomicU64::new(0);
    sweep_verdicts_body(&SWEEP_AT)
}

/// SPEC-V: base slots that borrowed their twins' code (borrow_twin), twins that got code, and
/// lazy compiles that reached their front end on a program thread (inspect, tests)
pub(crate) static SPECV_BORROWS: AtomicU64 = AtomicU64::new(0);

/// ... of which got their own code since
pub(crate) static SPECV_BORROWS_OWN: AtomicU64 = AtomicU64::new(0);

pub(crate) static TWINS_RAN: AtomicU64 = AtomicU64::new(0);
pub(crate) static LAZY_FRONTS: AtomicU64 = AtomicU64::new(0);

/// SPEC-V: calls of linked code sent to a twin's base instead of the twin (twin_link_target)
pub(crate) static TWIN_RETARGETS: AtomicU64 = AtomicU64::new(0);

/// Twin calls kept, by clause: [0] at the lazy link of stored code (twin_link_target), [1] in the
/// startup image this run wrote (build_image: "base has no code" there is a base not in the image)
pub(crate) static TWIN_KEPT: [[AtomicU64; 8]; 2] = [const { [const { AtomicU64::new(0) }; 8] }; 2];

/// The lazy link's kept twin calls, (unit, caller, twin) -> clause at the link: why-tier of the twin
static TWIN_KEPT_AT: std::sync::LazyLock<relax_session::sync::Mutex<HashMap<(usize, u32, u32), TwinKept>>> = std::sync::LazyLock::new(Default::default);

/// callees built ahead of a replacement's install (inspect stats)
pub(crate) static SPECV_PREBUILT: AtomicU64 = AtomicU64::new(0);

/// SPEC-V: bases of twins given their own build (twin_base_build), and of those the ones asked for
/// at a link of the twin's stored code (twin_stored)
pub(crate) static TWIN_BASE_BUILDS: AtomicU64 = AtomicU64::new(0);

pub(crate) static TWIN_BASE_STORED: AtomicU64 = AtomicU64::new(0);

/// SPEC-V: bases of O3 twins waiting for their O2 install, then queued for O3 (twin_base_build)
static TWIN_O3_BASES: relax_session::sync::Mutex<Vec<(usize, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// RELAX_SPECV_TRACE=1: SPEC-V verdict sweeps (slots turning verified) and twins tiering up,
/// with the callers whose lowering still calls them.
pub(crate) fn specv_trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("RELAX_SPECV_TRACE").is_some())
}

/// SPEC-V: (unit, twin) -> the slots whose lowering called the twin (lower.rs records them); entries
/// go when the caller is lowered again for it (relower_twin_callers)
static TWIN_USERS: std::sync::LazyLock<relax_session::sync::Mutex<HashMap<(usize, u32), Vec<u32>>>> = std::sync::LazyLock::new(Default::default);

/// inspect why-tier: (unit, slot) -> how its last installed O3 build ended (its kept callees by
/// state and what builds it again), written at the install
static O3_BUILD_NOTES: std::sync::LazyLock<relax_session::sync::Mutex<HashMap<(usize, u32), String>>> = std::sync::LazyLock::new(Default::default);

/// SPEC-V: (unit, callee, root): O3 builds of `root` left `callee` out of the snapshot while it was
/// unverified (never inlined before its verdict): `root` is built again once it is verified
/// (sweep_verdicts, or its own install when the verdict came first)
static UNVERIFIED_LEFT: relax_session::sync::Mutex<Vec<(usize, u32, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// SPEC-V: (unit, callee, root): the installed O3 code of `root` (an unverified build) inlined
/// `callee` while it was unverified: a failed verdict of `callee` builds `root` again without it
static UNVERIFIED_IN: relax_session::sync::Mutex<Vec<(usize, u32, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// SPEC-V: unverified callers of hot twins: lowered again once their verdict is clean (sweep_verdicts)
static TWIN_AWAIT: relax_session::sync::Mutex<Vec<(usize, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// SPEC-V: callers of hot twins seen at run time (rt_loop_hot's frame walk), for the first O3 worker's
/// poll (drain_slow_base)
static TWIN_PENDING: relax_session::sync::Mutex<Vec<(usize, u32)>> = relax_session::sync::Mutex::new(Vec::new());

/// Stored decisions the periodic look recounted, reopened (queued for O3) and made final again
static RECOUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// O3 queue entries that left at their pick: their code no longer ran at the threshold's rate
/// (o3_pick_cold)
pub static TIER_LEFT: AtomicU64 = AtomicU64::new(0);

/// TIER_LEFT by what left: [0] to be counted again, [1] a loop gone cold, [2] counted code gone cold
static TIER_LEFT_BY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// (unit, slot) -> the bail_stamp of its last O3 take that gave way, whether it waits for that to
/// move (rearm_bailed), and whether that was said (once a run)
static BAILED: relax_session::sync::Mutex<Option<HashMap<(usize, u32), ([u64; 3], bool, bool)>>> = relax_session::sync::Mutex::new(None);

/// slots BAILED holds waiting (the tick's look is one load while none waits)
static BAILED_WAITING: AtomicU64 = AtomicU64::new(0);

/// (tests) the slot whose O3 takes give way at their start, as a take whose cause lasts does
#[cfg(test)]
pub(crate) static TAKE_GIVES_WAY: AtomicU32 = AtomicU32::new(u32::MAX);

/// (tests) the slot whose O3 take meets a patch: the patch epoch moves once its code is built
#[cfg(test)]
pub(crate) static TAKE_MEETS_PATCH: AtomicU32 = AtomicU32::new(u32::MAX);

/// (tests) (the slot whose O3 take waits for a slot in flight, that slot)
#[cfg(test)]
pub(crate) static TAKE_MEETS_FLIGHT: relax_session::sync::Mutex<Option<(u32, u32)>> = relax_session::sync::Mutex::new(None);

/// O3 queue pushes so far (any reason)
static TIER_PUSHES: AtomicU64 = AtomicU64::new(0);

/// O3 pushes by their rate in cost units per second (rate_units), by decade: [0] a rate of 0, [d]
/// from 10^(d-1) to under 10^d (makepad inspect `jit queue`)
static TIER_RATE_DECADES: [AtomicU32; 21] = [const { AtomicU32::new(0) }; 21];

/// the highest of those rates, and its slot
static TIER_RATE_TOP: AtomicU64 = AtomicU64::new(0);

static TIER_RATE_TOP_ID: AtomicU32 = AtomicU32::new(u32::MAX);

/// The sampler is settled: sources sample every SETTLED_MS (os::sample::set_period)
static SAMPLER_SETTLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The JIT has had SETTLED_AFTER of quiet (update_sampler_settled), for inspect cpu's jit pool line.
/// Report only: no scheduling reads it. A run that drives no budget (check, test, build scripts)
/// reads settled.
static UNSETTLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// Only program runs drive the budget, never check/test or compiler build scripts.
static BUDGET_RUN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static SAMPLER_ACTIVITY: std::sync::Mutex<Option<(u64, std::time::Instant)>> = std::sync::Mutex::new(None);

/// The settled latch's sources (update_sampler_settled: a compile, an O3 queue push or an O3 install
/// restarts its 3 s of quiet), counted per second of the run and by kind. A speculative job that builds nothing (the slot has code, or its stored
/// entry links) is no compile, and neither is a first call that links its stored code: they do not
/// restart the quiet (a warm run reaching new code links it in microseconds). The verbose exit
/// line says when the JIT first settled, or what held it open: `relax: the JIT settled ...`.
pub(crate) mod busy;

fn update_sampler_settled() -> bool {
    const SETTLED_AFTER: std::time::Duration = std::time::Duration::from_secs(3);
    static SETTLE_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let settle_on = *SETTLE_ON.get_or_init(|| std::env::var_os("RELAX_SAMPLE_MS").is_none());
    let mut activity = SAMPLER_ACTIVITY.lock().unwrap();
    let now = sampler_activity();
    let (last, active_at) = activity.get_or_insert_with(|| (now, std::time::Instant::now()));
    if *last != now {
        *last = now;
        *active_at = std::time::Instant::now();
    }
    let quiet = active_at.elapsed();
    let first = busy::SETTLED_AT.load(Ordering::Relaxed) == 0;
    if first && quiet.as_millis() as u64 > busy::QUIET_MS.load(Ordering::Relaxed) {
        busy::QUIET_MS.store(quiet.as_millis() as u64, Ordering::Relaxed);
        busy::QUIET_AT.store(crate::clock::ms_since_start() as u64, Ordering::Relaxed);
    }
    if BUDGET_RUN.load(Ordering::Acquire) {
        UNSETTLED.store(quiet < SETTLED_AFTER, Ordering::Relaxed);
    }
    let settled = settle_on && quiet >= SETTLED_AFTER;
    if settled != SAMPLER_SETTLED.load(Ordering::Relaxed) {
        SAMPLER_SETTLED.store(settled, Ordering::Relaxed);
        if settled && first {
            busy::SETTLED_AT.store((crate::clock::ms_since_start() as u64).max(1), Ordering::Relaxed);
        }
        let ms = if settled { SETTLED_MS } else { SAMPLE_MS };
        for (_, _, h) in SAMPLED.lock().unwrap().iter() {
            os::sample::set_period(h, ms);
        }
    }
    settled
}

fn tier1_stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_O3_STATS").as_deref() == Ok("1"))
}

static TIER1_STATS: relax_session::sync::Mutex<Option<Tier1Stats>> = relax_session::sync::Mutex::new(None);

/// Wall time (wall_ns) of the latest lazy or speculative compile's start or end. Used by
/// missing-RIR reconstruction and the background borrow checker, which need the front end
/// to be quiet. Worker admission separately tracks foreground demand below.
static COMPILE_LAST: AtomicU64 = AtomicU64::new(0);

static STARTUP_COMPILES: AtomicU64 = AtomicU64::new(0);

// A long compile must not look quiet merely because its start was long ago.
// Include type checking before the unit lock, and release this count on panic too.
// Only one O3 worker competes with foreground startup compiles (mini, Amp: first
// present +23% with three). Admission follows demand, not speculative work.
// A speculative tail can keep COMPILE_LAST fresh long after the hot loop starts: no O3 build,
// missing-RIR reconstruction included, waits for it.
pub(crate) static DEMAND_TOTAL: AtomicU64 = AtomicU64::new(0);
pub(crate) static SETTLE_SWEEP_ACTIVE: AtomicU32 = AtomicU32::new(0);

pub(crate) struct SettleSweepGuard;

impl SettleSweepGuard {
    pub(crate) fn enter() -> Self {
        SETTLE_SWEEP_ACTIVE.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for SettleSweepGuard {
    fn drop(&mut self) { SETTLE_SWEEP_ACTIVE.fetch_sub(1, Ordering::Relaxed); }
}

static DEMAND_COMPILES: AtomicU64 = AtomicU64::new(0);

static DEMAND_LAST: AtomicU64 = AtomicU64::new(0);

/// Wall ns during which a foreground (demand) compile ran, summed over the closed stretches, and
/// the start of the open one (tier_clock)
static DEMAND_BUSY_NS: AtomicU64 = AtomicU64::new(0);

static DEMAND_SINCE: AtomicU64 = AtomicU64::new(0);

/// The first O3 worker is in its once-a-second polls (w0_wake wakes it; a busy one is not woken
/// per entry: its 50 ms polls take the entries in batches).
static W0_IDLING: AtomicBool = AtomicBool::new(false);

/// slots queued hot (rt_hot runs without the lock; Stats reads it)
pub static TIER_QUEUED: AtomicU64 = AtomicU64::new(0);

/// RELAX_PGO_HOLD=1: counted code stays installed (no counting window ends): with
/// RELAX_O3=1 a program runs in counted code (diff_fast's counted tier)
fn pgo_hold() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELAX_PGO_HOLD").is_ok_and(|v| v == "1"))
}

/// slots running counted code
static COUNTING: relax_session::sync::Mutex<Vec<Counting>> = relax_session::sync::Mutex::new(Vec::new());

/// PGO decides O3 in this process (pgo_on of the tiering unit's options, set as it starts tiering):
/// a final slot's loop is measured against PGO_MIN_WORK too (final_loop_chunk)
static PGO_DECIDES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// counted windows that ended with too little work (parked instead of an O3 build)
pub(crate) static PGO_PARKED: AtomicU64 = AtomicU64::new(0);

/// counted builds installed, their build CPU ns, dropped (not built or not installed), not counted
/// (their normal RIR could not be built off the owner)
pub static PGO_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// of the counted builds installed, those of O3-origin slots (counted at O3, never O1)
pub static PGO_O3_COUNTED: AtomicU64 = AtomicU64::new(0);

/// final slots (a stored verdict, or settled this run) whose loop turned hot: they count again
static PGO_LOOP_UNFINALS: AtomicU64 = AtomicU64::new(0);

/// The counts each counted body's window ended with, by its counters' address (leaked words:
/// never another body's).
static SETTLED_COUNTS: std::sync::LazyLock<relax_session::sync::Mutex<HashMap<usize, std::sync::Arc<[u64]>>>> = std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new()));

static PROFILED_HEAT: relax_session::sync::Mutex<Vec<ProfiledHeat>> = relax_session::sync::Mutex::new(Vec::new());

/// Charges each Q_PROFILED slot's counted work since the last look to its tier record (in cost
/// units): counted code has block counters but no loop counters, and this keeps its heat live
/// while it waits for its build. Slots neither queued nor being built (an O3 job's pick reads the
/// record, and may park the window again: pgo_park_profiled) leave the list. O3 workers only
/// (pgo_poll); at most every PROFILED_HEAT_NS.
fn profiled_heat() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = wall_ns();
    if now.saturating_sub(LAST.load(Ordering::Relaxed)) < PROFILED_HEAT_NS {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    let Some((u, _)) = heat_unit() else { return };
    if PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
        return;
    }
    let mut queued: std::collections::HashSet<u32> = queue::tiers().iter().filter(|e| e.1 == Q_PROFILED).map(|e| e.0).collect();
    queued.extend(TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().copied());
    let mut g = PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner());
    g.retain_mut(|e| unsafe {
        if e.id as usize >= u.fns.len() || !queued.contains(&e.id) {
            return false;
        }
        let rec = tier_rec(&u.slots, e.id);
        if (*rec.add(3)).load(Ordering::Acquire) != T_QUEUED {
            return false;
        }
        let work = e.counters.iter().zip(e.weights).map(|(c, w)| c.load(Ordering::Relaxed).saturating_mul(*w as u64)).fold(0, u64::saturating_add);
        tier_charge(rec, work.saturating_sub(e.work) / WORK_PER_UNIT);
        e.work = work;
        true
    });
}

/// Profiled entries that left at their pick: (leaves, per slot its leaves). A slot that leaves
/// again and again is queued by its windows and refused by its picks (`jit`: PGO line).
static PROFILED_LEFT: relax_session::sync::Mutex<(u64, Option<HashMap<u32, u32>>)> = relax_session::sync::Mutex::new((0, None));

/// Retiers that joined one already waiting in the queue (Unit::retier_as, queue::Queue::push)
pub(crate) static RETIERS_MERGED: AtomicU64 = AtomicU64::new(0);

/// RELAX_O3_CHURN=1: every 5 s, O3 work on stderr -- builds and their CPU in the period,
/// installed / dropped / retier requests, the queue length and its oldest entry's age, and the
/// fns built most often so far (builds, CPU, retiers). For long-running apps where the O3
/// threads never settle.
fn churn_on() -> bool {
    static E: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *E.get_or_init(|| std::env::var_os("RELAX_O3_CHURN").is_some())
}

static CHURN: std::sync::LazyLock<relax_session::sync::Mutex<Churn>> = std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(Churn { per: std::collections::HashMap::new(), period_builds: 0, period_ns: 0, period_installed: 0, period_dropped: 0, last: None, start: None }));

/// slot -> wall time it was queued (oldest-entry age; RELAX_O3_CHURN only)
static CHURN_QUEUED_AT: relax_session::sync::Mutex<Option<std::collections::HashMap<u32, std::time::Instant>>> = relax_session::sync::Mutex::new(None);

/// Builds slot `id` at O3 and installs it (O3 thread). False: dropped (no RIR,
/// failed, or the slot changed meanwhile).
pub unsafe fn compile_tier1(up: *mut Unit, id: u32) -> bool {
    // The statics are here for their paths (tools/run/fixture/process_statics.tsv).
    static LOOP_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static EACH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    compile_tier1_body(up, id, &LOOP_TRACE, &EACH)
}

/// Startup admission: 0 = normal, 1 = manifest slots only, 2 = speculation released,
/// 3 = O3 released. The first-present callback only wakes the coordinator;
/// it never takes the unit lock or starts compiler work on the UI thread.
static STARTUP_PHASE: AtomicU64 = AtomicU64::new(0);

// Retain roots (not bodies) so code built during startup can seed its ordinary
// speculation after the signal even when the app makes no more lazy calls.
static STARTUP_ROOTS: relax_session::sync::Mutex<Vec<(usize, u32, u8)>> = relax_session::sync::Mutex::new(Vec::new());

static STARTUP_CACHED: relax_session::sync::Mutex<Vec<(usize, Vec<u32>, u8)>> =
    relax_session::sync::Mutex::new(Vec::new());

pub static FIRST_PRESENT_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static FIRST_PRESENT: AtomicBool = AtomicBool::new(false);
static STARTUP_AWAITS_PRESENT: AtomicBool = AtomicBool::new(false);

/// A program that never presents a frame (a test harness, a program without makepad-platform: tests,
/// benches, CLI tools): its startup ends where its main starts (startup_main), and from there on it
/// tiers as an app does after its first present. A batch program that links the platform joins them
/// when it goes quiet without starting an app (`batch_program`).
static HEADLESS: AtomicBool = AtomicBool::new(false);

// Live edits have their own admission gate: disabling speculative startup scheduling
// must not allow the watcher to mutate a program while it is booting.
static LIVE_STARTUP_DONE: AtomicBool = AtomicBool::new(false);

static LIVE_NEEDS_PRESENT: AtomicBool = AtomicBool::new(false);

/// A warm start: the startup image was prelinked and installed before main and before the watcher
/// started (run.rs, prelink_startup).
static PRELINKED_START: AtomicBool = AtomicBool::new(false);

/// When a program that never presents went quiet at its start (headless_started; wall_ns): what
/// its first present is to an app for the run monitor's settle, its mid-run startup manifest and
/// its teardown built ahead (run.rs); 0 before, and in an app.
pub(crate) static QUIET_START_NS: AtomicU64 = AtomicU64::new(0);

/// The run is a live test session (run.rs): its startup manifest waits for its first pass.
static LIVE_TESTS: AtomicBool = AtomicBool::new(false);

/// Main's wait for the JIT's own work before its program runs (a test's dependency check,
/// run.rs): u64::MAX while it lasts, then when it ended (wall_ns); 0 before.
static MAIN_HELD: AtomicU64 = AtomicU64::new(0);

/// A live test session's first pass is done (first_test_pass_done): its start ended.
static FIRST_TEST_PASS: AtomicBool = AtomicBool::new(false);

static STARTUP_THREAD: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();

/// Pipelining and speculation are on only where every compile goes through compile_slot
/// under the unit lock: `makepad run` turns them on (enable_pipelining). Drivers that build
/// without the lock (hrcheck, `makepad live` patches) leave them off. RELAX_SPEC=0: off.
static PIPELINE: AtomicBool = AtomicBool::new(false);

/// Bumped by every live patch and rollback (unit lock held): pipelined and O3 builds
/// whose snapshots predate it are dropped, as their back ends saw the old source.
static PATCH_EPOCH: AtomicU64 = AtomicU64::new(0);

/// A reload transaction is open: its new versions are committed and it releases the unit lock
/// (back ends of its compile batch) before its patch group installs -- or is refused. A O3
/// build must not install meanwhile: it may have inlined RIR built from the new versions into
/// a slot the group does not replace, code that stays if the edit is refused.
pub(crate) static PATCH_OPEN: AtomicBool = AtomicBool::new(false);

// ------------------------------------------------------------ compile-ahead policy
//
// One knob, `makepad run --ahead=<level>` / RELAX_AHEAD (RuntimeOptions::ahead), sets how much
// is compiled for code that has not run yet. Every level compiles what runs on its first call, links
// the previous run's startup image, and builds O3 for what is measurably hot. The levels are budgets
// of the one set of mechanisms below, not separate paths:
// - speculation: the callees of what was built (spec_enqueue_calls), the cached callees of what was
//   linked (spec_enqueue_cached), the previous run's post-present manifest (spec_seed_manifest);
// - the ahead helpers after the first present (they check and lower the callees the UI's builds
//   make, slot_named);
// - teardown built ahead (prepare_teardown), Gandalf's whole-app discovery (note_program), the
//   previous run's fns compiled on a worker (run.rs start_ahead);
// - the O3 queue: an entry queued long ago for code that has gone cold is counted again
//   (the common queue), so a backlog of once-busy startup code never builds unless it runs hot again.
// A large app's cold start on the old default (aot without these bounds): 27k teardown builds (85% never
// called, 4.6 s), Gandalf 4.4k app bodies (8.4 s; 13.8 s warm, 5.3k bodies), a 2k-entry O3 backlog
// at the first present, 1.8k O3 builds dropped behind their own O2 build: 2-4 cores busy for 25 s+.

static AHEAD_LEVEL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);

/// O3-only (`--o3-only`, RELAX_O3_ONLY: RuntimeOptions::o3_only): every slot's first code is its
/// O3 build (optimize.rs `o3_always`).
static O3_ONLY: AtomicBool = AtomicBool::new(false);

static SPEC_UNIT: std::sync::atomic::AtomicPtr<Unit> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// calls not speculated because they sit on a cold path
pub static SPEC_COLD_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// wall ns of split compiles on non-worker threads: [front (locked), back (unlocked),
/// relock wait, waits for in-flight builds]; and the same front/back cpu on workers
pub static SPLIT_NS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// aot: slots (unit, slot, depth) built in a UI burst whose callees are speculated after it
static AOT_DEFERRED: relax_session::sync::Mutex<Vec<(usize, u32, u8)>> = relax_session::sync::Mutex::new(Vec::new());

/// Initializers must enter through const_addr/static_addr: those reserve storage
/// and establish evaluation state before compiling. Seeding their function slot
/// directly can force a dependency back into the initializer already being built.
/// Keep them lazy, irrespective of which platform or hint source named them.
pub static SEED_INITIALIZERS_SKIPPED: AtomicU64 = AtomicU64::new(0);

pub static SEED_RECURSIVE_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// spec_seed: thread CPU of the disk-cache probes of the queued slots, slots queued
pub static SEED_PROBE_NS: AtomicU64 = AtomicU64::new(0);

pub static SEED_QUEUED: AtomicU64 = AtomicU64::new(0);

/// Teardown preparation: (slots built ahead, thread cpu ns)
pub static TEARDOWN_STATS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// The teardown-ahead thread runs (prepare_teardown)
static TEARDOWN_RUNNING: AtomicBool = AtomicBool::new(false);

/// The aot levels' ahead set is built: no speculation, O3, teardown or Gandalf work queued or
/// running, and nothing new compiled or checked for AHEAD_QUIET_NS.
static AHEAD_COMPLETE: AtomicBool = AtomicBool::new(false);

/// (activity counter at the last change, wall ns of that change)
static AHEAD_SEEN: relax_session::sync::Mutex<(u64, u64)> = relax_session::sync::Mutex::new((u64::MAX, 0));

/// O3 had to build a slot's RIR again (code linked from the disk cache has none):
/// (count, wall ns)
pub static TIER1_RIR_REBUILT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// O3 bottom-up preparation (InlineBodies::prepare): thread cpu ns, bodies simplified, bodies kept, shared preparations taken, simplified although the slot had shared ones (reads disagreed)
pub static TIER1_PREP: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// O3 snapshots: inline candidates built on the owner (count, wall ns), and the candidates whose
/// fronts the O3 thread ran off the owner first (count, cpu ns)
pub static TIER1_SNAP_BUILT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// (instrument) cpu ns of the O3 snapshot take by part: on the owner the root's preparation, the
/// candidates' ensure_rir, the take's tail (sync, singles re-check, root data) and the views
/// (o3_view, incl. recursive_fn); off it when prefronted the levels' callee scans and the assembly
pub static TIER1_TAKE_PARTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub static TIER1_SNAP_FRONTS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// O3 snapshots: inline candidates whose O1 optimisation ran on the O3 thread (count, cpu ns)
pub static TIER1_SNAP_OFF: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// (instrument) what o3_candidates_begin / o3_candidates_finish did with each candidate: begin left
/// it out (building, inflight, build error, key, unverified, no RIR, not upgradable, plain/disjoint
/// lowered again, has RIR, begin_build failed, needs a front, publish bail, other), prepared;
/// finish (epoch moved, building/error, not replacing, stored, optimisation failed). Verbose summary.
pub static CAND_SKIP: [AtomicU64; 27] = [const { AtomicU64::new(0) }; 27];

/// (instrument) O3 installs' cache records made inside the install publish: (count, owner cpu ns)
pub static O3_INSTALL_REC: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// (instrument) owner cpu ns of the O3 install publish by part (O3_OWNER_NAMES), and of the
/// candidate takes by outcome, and the O1 builds of an O3 build's root inside its take
pub static O3_OWNER: [AtomicU64; 24] = [const { AtomicU64::new(0) }; 24];

static LEFT_OUTS: relax_session::sync::Mutex<LeftOuts> = relax_session::sync::Mutex::new(LeftOuts { waits: Vec::new(), due: Vec::new(), made: None, failed: None, owner_built: None });

thread_local! {
    /// (an O3 build, run_o3) the items its fronts asked the owner's drain for (wanted_key): what a
    /// candidate it leaves out waits on (o3_left_out)
    static BUILD_WANTS: std::cell::RefCell<Option<Vec<u64>>> = const { std::cell::RefCell::new(None) };
}

/// Speculative results waiting for their first call: (slot, wall ns when built). A result
/// nobody called within RELAX_SPEC_TTL_MS (default 2000; 0 = keep forever) is dropped with its
/// RIR (expire_spec): a large app builds ~10k slots ahead that are never called, and their code + RIR
/// stayed resident for the whole run.
static SPEC_BUILT: relax_session::sync::Mutex<Vec<(u32, u64)>> = relax_session::sync::Mutex::new(Vec::new());

/// (results dropped, bytes of code + RIR freed)
pub static SPEC_EXPIRED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// speculative workers stop taking work (exit summary, Unit drop)
static SPEC_STOP: AtomicBool = AtomicBool::new(false);

/// The deferred cache records are encoded although the speculative workers are stopped: a
/// background cache write that stopped the tiers first (`stop_background_tiers`), and the exit
/// after it. Without it, `begin_exit`'s SPEC_STOP ended every drain at once, and a process whose
/// owner thread never had time to encode the records during the run (a phone's cold compile) kept
/// none of its compiled code.
pub static DRAIN_ANYWAY: AtomicBool = AtomicBool::new(false);

/// background jobs that panicked outside their build's own recovery (lock released)
pub static SPEC_PANICS: AtomicU64 = AtomicU64::new(0);

/// Speculative builds whose take gave up and that were dropped whole (spec_take_dropped), by the
/// take's reason (TD_NAMES)
pub static SPEC_TAKE_DROPS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

// ------------------------------------------------------------ allocator swaps

// Allocator epoch coordination: a program about to load a library that
// replaces the process allocator (Chromium's malloc shim, installed by a constructor of the CEF
// framework: its zone re-registration races any free on another thread) calls the loader's
// `relax_allocator_swap(0)` before and `(1)` after. Every compile job (lazy compiles on any
// thread, speculative workers, O3, ahead helpers, the sampler, the run monitor) holds a job
// guard; Before waits for running jobs and holds new ones at their start, After lets them go.
// After the swap Relax allocates from the new allocator like every library in the process
// (Chromium forwards frees of earlier pointers to their original zone).

/// The pause has drained: nothing compiles until it ends (`BG_PAUSE` alone: new jobs wait, running ones finish).
static BG_DRAINED: AtomicBool = AtomicBool::new(false);

static BG_PAUSE: AtomicBool = AtomicBool::new(false);

/// thread id (me()) of the thread that paused the jobs (0: none)
static BG_PAUSER: AtomicU64 = AtomicU64::new(0);

/// thread id (me()) of the one pause in progress (an allocator swap, a program's fork, a unit
/// retired); 0: none. Pauses take turns: a second one used to overwrite the
/// first's pauser and its resume opened the gate in the middle of the first.
static PAUSE_HOLDER: AtomicU64 = AtomicU64::new(0);

static BG_ACTIVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static BG_MX: relax_session::sync::Mutex<()> = relax_session::sync::Mutex::new(());
static BG_CV: relax_session::sync::Condvar = relax_session::sync::Condvar::new();

thread_local! {
    static JOB_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The threads BG_ACTIVE counts now (a compile job running, not lifted for a wait), each since
/// when: whom a pause that waits names (its log, why-hung). A row per thread that ran a job, given
/// back when the thread ends; one store per outermost job.
pub(crate) mod job_rows;

thread_local! {
    /// this thread's outermost compile job opened a `compile` span (its guard's drop ends it)
    static JOB_SPAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// this thread's job is lifted for a wait now (JobIdle): not counted in BG_ACTIVE
    static JOB_LIFTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
static PAUSE_LOOKS: (std::sync::Mutex<u32>, std::sync::Condvar) = (std::sync::Mutex::new(0), std::sync::Condvar::new());

static SWAP_T0: AtomicU64 = AtomicU64::new(0);

/// A virtual file's private copy (Relax std fs_unix.rs `virtual_fd`): an anonymous file of this
/// process, close-on-exec: Linux's memfd, elsewhere a file of the temp folder removed as soon as it
/// is made. A confined build script gets one from its broker (sandbox/script.rs), which calls this:
/// the temp folder's name never reaches the script. -1 with errno set when none can be made.
#[cfg(unix)]
pub(crate) extern "C" fn relax_anon_fd() -> i32 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        extern "C" {
            fn memfd_create(name: *const std::ffi::c_char, flags: std::ffi::c_uint) -> i32;
        }
        // MFD_CLOEXEC
        unsafe { memfd_create(c"relax-vfs".as_ptr(), 1) }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        use std::os::fd::IntoRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        loop {
            let p = dir.join(format!("relax-vfs-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&p) {
                Ok(f) => {
                    let _ = std::fs::remove_file(&p);
                    return f.into_raw_fd();
                }
                // (a name an earlier process of the same pid left: the next one)
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                // (errno: the open's)
                Err(_) => return -1,
            }
        }
    }
}

thread_local! {
    /// the certificates of the initializers this thread is evaluating, outermost first (CertGuard)
    static CONST_CERTS: std::cell::RefCell<Vec<ConstCert>> = const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// the constants whose initializers this thread is evaluating, with their arguments and
    /// owner request depth at the push, outermost first
    static CONST_STACK: std::cell::RefCell<Vec<(DefId, Vec<TyId>, u32)>> = Default::default();
}

thread_local! {
    /// const/static initializers this thread is evaluating (run_init_code)
    static CONST_EVAL_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// guarded run-time module calls this thread is inside (std::relax::guard)
    static GUARD_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

crate::memo_local! {
    static GUARD_MARKS: std::cell::RefCell<Vec<crate::modules::GuardMark>>;
}

/// (tests) 1: the next back end stops at its start, showing 2, until a test stores 0. 3: every back
/// end stops at its start (BACK_ENDS_HELD counts them) until a test stores 0.
#[cfg(test)]
static BACK_END_GATE: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
static BACK_ENDS_HELD: AtomicU32 = AtomicU32::new(0);

/// (tests) A back end stopped at BACK_END_GATE, or a speculative build that will not come to it
/// (spec_dropped: its unit, slot and why): the condvar wakes the tests' waits for the gate (the
/// back end itself spins there).
#[cfg(test)]
static BACK_END_STOPPED: (std::sync::Mutex<Vec<(usize, u32, String)>>, std::sync::Condvar) = (std::sync::Mutex::new(Vec::new()), std::sync::Condvar::new());

thread_local! {
    /// The last spec_build on this thread compiled (its back end ran), not a warm-cache link
    static SPEC_BACK_RAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// (instrument) the background job whose fronts this thread runs (PREFRONT_SITE_NAMES)
    static FRONT_SITE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// (instrument) fronts run off the owner by job: [count, cpu ns] per PREFRONT_SITE_NAMES
pub static PREFRONT_SITE: [[AtomicU64; 2]; 9] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 9];

/// Background jobs holding their fronts (FrontSite)
static FRONTS_HELD: AtomicU32 = AtomicU32::new(0);

/// Background fronts run off the owner by `take_prefronted` (count, cpu ns, of it type checks ns, distinct slots,
/// fronts that found the body checked already)
pub static PREFRONTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// (instrument) the slots fronted (PREFRONTS[3] counts them)
static PREFRONTED: std::sync::Mutex<Option<std::collections::HashSet<u32>>> = std::sync::Mutex::new(None);

thread_local! {
    /// (owner, inside a take of a build tree) TreeTake
    static TREE: std::cell::RefCell<Option<TreeScope>> = const { std::cell::RefCell::new(None) };
}

/// (instrument) build trees (build_children): trees, their takes, children prepared, children with
/// nothing to build, children left out, nodes, preparations that asked, the deepest chain
pub static TREE_STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

thread_local! {
    /// (owner, inside a take) the lowerings ahead its preparations took and finished with (an inline
    /// candidate's, made by a front of an earlier round): a take that bails after them gives them
    /// back (give_back_lowered), so the next round takes them again instead of needing their fronts
    /// once more (warm race: 600 of 1000 O2 builds dropped per session on "fronted again")
    /// (None: no take_prefronted take, and no O3 candidate's preparation, runs)
    static TAKEN_BACK: std::cell::RefCell<Option<Vec<(*mut Unit, u32, relax_backend::rir::Func)>>> = const { std::cell::RefCell::new(None) };
    /// (owner, inside an O3 snapshot's take of candidates, o3_candidates_begin) the lowerings ahead
    /// the take's prepared candidates took: copies for the take's later candidates that inline
    /// the same callees (TakenBack::copy); emptied when the take ends
    static TAKEN_KEPT: std::cell::RefCell<Vec<(*mut Unit, u32, relax_backend::rir::Func)>> = const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// this thread's last take_prefronted that dropped its build: (TD_*, AF_*, slot)
    static TAKE_DROP: std::cell::Cell<(u8, u8, u32)> = const { std::cell::Cell::new((TD_ROUNDS, AF_OK, u32::MAX)) };
}

thread_local! {
    /// (inside an O3 build's take, on the owner) the build's thread could not make a candidate's
    /// front: candidates that need fronts are left out instead of bailing the take
    static FRONTS_DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// collect_fronts nesting: a preparation inside one fails as not built when it needs a front
    static COLLECTING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// prepare_rir_from's own lowering (build_rir_inner) runs: a front it needs inside a take is
    /// noted and returned as NEEDS_FRONT instead of unwinding
    static PREP_LOWER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// ------------------------------------------------------------ front end ahead (off the unit lock)
//
// Type checking needs only the program and the type context, both shared (`&Program`, `&Tcx`,
// Sync): a thread about to build a slot type-checks its body -- and the bodies of the small core
// callees O1 will build as inline candidates -- before it takes the unit lock, so the lock
// is held for lowering only and other threads' type checks run in parallel. The bodies wait in
// definition-keyed typeck query until lowering instantiates them. Changes
// to signatures or sources (live patches, dropping the unit) take FRONT_RW for writing;
// type checks ahead hold it for reading. Declaration changes
// invalidates query results, including diagnostics. RELAX_TYCK_AHEAD=0: off.
// Helpers also lower instantiated bodies until first present.

/// Readers: type checks and lowering off the unit lock. Writers (unit lock held too): changes to the program
/// or to collected signatures / types.
pub static FRONT_RW: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// The front writes taken so far (FRONT_RW's write guards that may change the program): a
/// reader that sees the same count under its read as an earlier step saw reads the program
/// that step saw.
static FRONT_WRITES: AtomicU64 = AtomicU64::new(0);

/// RELAX_FRONT_TRACE=1: the front read holders by site (diagnostics of writer waits): each
/// hold longer than 50 ms is printed when it ends, with its site and thread.
pub(crate) fn front_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_FRONT_TRACE").is_some())
}

/// The front end's read holders now, for the waits that name them (a front write's pump, makepad
/// inspect `waits`): one row per held read, claimed lock-free (tid 0: free). A read that finds
/// every row taken is not listed (the count of those is kept), it still reads.
pub(crate) mod front_holders;

thread_local! {
    /// this thread's front reads held now (counted from before each is taken until after it was
    /// given back: front_read)
    static FRONT_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// (tests) called on this thread between the two steps of taking a front read (1: counted
    /// and listed, the lock not taken yet) and of giving it back (2: the lock given back, still
    /// counted and listed): inspect::instrument's pause_tests stops the thread there
    pub(crate) static FRONT_READ_BETWEEN: std::cell::Cell<Option<fn(u32)>> = const { std::cell::Cell::new(None) };
}

/// What type checks ahead need of a unit, reachable without its lock: the program and type
/// context (shared, Sync), slot keys, and the checked bodies waiting for their builds.
mod front_ptrs;

struct LeafLowering {
    patch: u64,
    collect: u64,
    file: u32,
    d3: bool,
    bytes: usize,
    func: std::sync::Arc<relax_backend::rir::Func>,
}

/// Code-only fronts publish the complete decoded directory at attachment. Reads of the
/// empty front (including diagnostics) leave it available for that one publication.
#[derive(Default)]
struct FrontSlotKeys(std::sync::OnceLock<std::sync::Arc<SlotDirectory>>);

struct SlotDirectory {
    keys: crate::conc::SlotKeys<FnKey>,
    /// On-demand slots publish this small column before exposing the key.
    /// Bulk hydration publishes keys directly and can leave cells unknown.
    plain: crate::conc::SlotKeys<bool>,
}

impl FrontSlotKeys {
    fn directory(&self) -> &SlotDirectory {
        self.0.get_or_init(|| std::sync::Arc::new(SlotDirectory {
            keys: crate::conc::SlotKeys::new(),
            plain: crate::conc::SlotKeys::new(),
        }))
    }

    fn for_write(&self) -> &crate::conc::SlotKeys<FnKey> { &self.directory().keys }

    fn insert(&self, id: u32, key: FnKey) {
        let dir = self.directory();
        dir.plain.insert(id, matches!(key, FnKey::Plain(_)));
        dir.keys.insert(id, key);
    }

    fn get(&self, id: &u32) -> Option<FnKey> { self.0.get()?.keys.get(id) }
    fn plain(&self, id: u32) -> Option<bool> { self.0.get()?.plain.get(&id) }

    fn mem_stats(&self, deep: impl Fn(&u32, &FnKey) -> usize) -> (usize, usize) {
        let Some(dir) = self.0.get() else { return (0, 0) };
        let (n, bytes) = dir.keys.mem_stats(deep);
        (n, bytes + dir.plain.mem_stats(|_, _| 0).1)
    }
}

pub struct FrontShared {
    leaf_lowerings: relax_session::sync::Mutex<crate::fxhash::HashMap<u32, LeafLowering>>,
    // Updated under the map lock, including eviction and retirement.
    leaf_lowering_bytes: std::sync::atomic::AtomicUsize,
    census_id: usize,
    /// The background borrow checker's name for this unit's front end (lazy::FrontSource::identity:
    /// its verdicts, queue and epochs are keyed by it). The settle rebuild hands it to the front
    /// state it makes, as it does census_id: the program is the same one (settle_rebuild::compare),
    /// so the verdicts reached and the checks queued before the rebuild stay this unit's. (Keyed by
    /// the front's address, every verdict was lost at the rebuild -- the SIMD wrappers of a fractal
    /// kernel stayed unverified, and out of their verified caller, for the rest of the run.)
    pub(crate) checker_id: usize,
    session: std::sync::Arc<crate::Session>,
    /// the unit's program and type context: read only through a front read (`FrontRead::of`)
    ptrs: front_ptrs::FrontPtrs,
    unit: std::sync::atomic::AtomicPtr<Unit>,
    core_crate: std::sync::atomic::AtomicU32,
    src_toks: std::sync::atomic::AtomicU32,
    /// set once the unit sits at its final address; cleared when it is dropped
    alive: AtomicBool,
    /// the startup links cached code (run.rs, at the cache open): the helpers check no bodies
    /// ahead, a build checks its own
    pub(crate) linked_start: AtomicBool,
    owner_verdicts: crate::conc::MemoMap<u64, std::sync::Arc<crate::cache::OwnerVerdicts>>,
    /// SPEC-V: the stored owner verdicts looked up so far, by (epoch, owner) (Unit::stored_owner_verdict)
    stored_owner: crate::conc::MemoMap<(u64, DefId), Option<crate::borrowck::lazy::StoredVerdict>>,
    /// slot -> key (the fns table moves when it grows)
    slot_keys: FrontSlotKeys,
    /// Generic instances share their definition's display path until a source edit.
    instance_names: std::sync::OnceLock<crate::conc::MemoMap<DefId, std::sync::Arc<str>>>,
    /// Stable type spellings shared by the drop plans of this front.
    pub(crate) drop_type_names: std::sync::OnceLock<crate::conc::MemoMap<TyId, std::sync::Arc<str>>>,
    /// checked bodies with the collect epoch they were checked at
    ahead: crate::conc::ShardMap<AheadKey, (u64, std::sync::Arc<Body>)>,
    /// Desktop fronts may lower a closure from this wave's published
    /// parent. Both take paths verify the epoch and the exact Arc.
    desktop_parents: std::sync::OnceLock<crate::conc::ShardMap<u32, (u64, std::sync::Arc<Body>)>>,
    /// Claims and the publish/take handoff share one short lock. No type checking under it.
    inprog: relax_session::sync::Mutex<crate::fxhash::HashSet<AheadKey>>,
    /// Instances whose build consumed their body: no new ahead checks.
    built: crate::conc::MemoMap<AheadKey, bool>,
    /// A one-use handoff from lowering helpers. Running reserves a slot; removing it lets the
    /// normal build take over without waiting. No slot's build state is owned by a helper.
    lowered: relax_session::sync::Mutex<HashMap<u32, LoweredState>>,
    /// Constants the owner evaluated, by the key lowering asked for, and statics it initialized (key
    /// (static, no args): a static's DefKind tells the two apart) (rule I-PURE: lowering ahead
    /// reads them here instead of asking the owner). Written by the owner (Unit::const_addr,
    /// Unit::static_addr), read by any thread; never trusted alone: the build taking a lowering
    /// checks each value it read against the unit's own tables (take_lowered_ahead), so a stale
    /// entry costs a bail, never a wrong constant.
    consts: std::sync::Arc<crate::conc::MemoMap<(DefId, Vec<TyId>), u64>>,
    /// `#[thread_local]` statics the owner placed (Unit::thread_local_place), read by lowering
    /// ahead as `consts` (checked at the take against Unit::tls_places)
    tls: std::sync::Arc<crate::conc::MemoMap<DefId, TlsPlace>>,
    /// What the owner evaluated once for a body (BodyConst::key: its promoted constants' data, its
    /// inline const blocks' bytes): any thread's lowering reads it here, the tiers of one instance
    /// share one value. A source change bumps the epoch in the key, so nothing stale is read.
    body_consts: std::sync::Arc<crate::conc::MemoMap<(u64, u32, u32, bool), (u64, u32)>>,
    /// Values a background build's lowering ahead needed and nobody had evaluated in this run (with
    /// the collect epoch they were named under): a warm run links its code from the disk cache, so
    /// the owner's lowerings that evaluate them in a cold run never happen, and every O3 build whose
    /// body names one (`EPS`, `usize::MAX`, `Vec::ZERO`) bailed on its own front for the whole run
    /// (a game's mirror::walk_hurt_changed / reconcile ran their warm-cache baseline code). Rule
    /// I-PURE keeps CTFE on the owner: it evaluates them between requests (const_drain_front),
    /// nobody waits for it. The same holds for a `#[thread_local]` static nobody placed in this run
    /// (Unit::thread_local_place allocates its TLS: csg_boolean's CURRENT_CANCEL getter ran
    /// baseline). Kept per front: each item names this unit's defs, types and bodies, and only this
    /// unit can evaluate it.
    consts_wanted: relax_session::sync::Mutex<Vec<(Wanted, u64)>>,
    /// Ahead checks are queued during startup and UI bursts.
    ahead_enabled: bool,
    /// bodies checked ahead after the first present: those no build took are dropped when a
    /// burst ends (ahead_helper), not kept for the rest of the run
    ahead_post: relax_session::sync::Mutex<Vec<AheadKey>>,
}

impl FrontShared {
    fn new(sess: &std::sync::Arc<crate::Session>) -> Self {
        let options = &sess.options;
        FrontShared {
            census_id: relax_codegen::exec_census::new_unit(),
            checker_id: {
                static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            session: sess.clone(),
            ptrs: front_ptrs::FrontPtrs::default(),
            unit: Default::default(),
            core_crate: Default::default(),
            src_toks: Default::default(),
            alive: AtomicBool::new(false),
            linked_start: AtomicBool::new(false),
            owner_verdicts: Default::default(),
            stored_owner: Default::default(),
            slot_keys: FrontSlotKeys::default(),
            instance_names: Default::default(),
            drop_type_names: Default::default(),
            ahead: Default::default(),
            desktop_parents: Default::default(),
            inprog: Default::default(),
            built: crate::conc::MemoMap::with_bits(16),
            lowered: Default::default(),
            leaf_lowerings: Default::default(),
            leaf_lowering_bytes: Default::default(),
            consts: std::sync::Arc::new(crate::conc::MemoMap::with_bits(12)),
            // (`makepad check` (const_fuel) only reports diagnostics: no lowering ahead -- an ahead
            // helper's lowering of main raced the exit with its layout errors, limits/issue-55878)
            tls: std::sync::Arc::new(crate::conc::MemoMap::with_bits(8)),
            body_consts: std::sync::Arc::new(crate::conc::MemoMap::with_bits(12)),
            consts_wanted: relax_session::sync::Mutex::new(Vec::new()),
            ahead_enabled: options.tyck_ahead && !options.const_fuel,
            ahead_post: Default::default(),
        }
    }
}

/// The front state of the last unit set up (diagnostics: RELAX_CODE_SIG_CANON).
static LAST_FRONT: relax_session::sync::Mutex<std::sync::Weak<FrontShared>> = relax_session::sync::Mutex::new(std::sync::Weak::new());

/// RELAX_CODE_SIG_CANON=1: `Fn(slot)` in a RIR dump becomes the slot's instance (path and
/// argument types as text), so signatures compare across runs whose slot numbering differs
/// (ahead type checking can evaluate constants in a different order).
fn canon_slots(d: String) -> String {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("RELAX_CODE_SIG_CANON").is_ok()) {
        return d;
    }
    let Some(f) = LAST_FRONT.lock().unwrap_or_else(|e| e.into_inner()).upgrade() else { return d };
    let r = front_read("canon_slots");
    let Some((prog, tcx)) = r.live(&f) else { return d };
    let name_of = |id: u32| -> Option<String> {
        Some(match f.slot_keys.get(&id)? {
            FnKey::Inst(d, a) => {
                let mut s = prog.def_path(d);
                for t in a {
                    s.push(',');
                    s.push_str(&crate::typeck::ty_to_string(false, prog, tcx, t));
                }
                s
            }
            FnKey::Closure(file, e, _) => format!("closure:{}:{}", file, e),
            FnKey::Shim(shim) => crate::lower::shim_name(prog, tcx, &shim),
            FnKey::Glue(g, t) => format!("glue{}:{}", g, crate::typeck::ty_to_string(false, prog, tcx, t)),
            FnKey::Sandbox(b) => format!("sandbox:{}", b),
            FnKey::Plain(b) => format!("plain:{}", b),
            FnKey::Ctfe(b) => format!("ctfe:{}", b),
        })
    };
    // `Fn(N)` / `CFn(N, ..)` callees and `FnAddr(VReg(v), N)`; a closure's name carries its parent's
    // slot (`{closure#314}@15917`): the slot is dropped
    let mut out = String::with_capacity(d.len());
    for line in d.lines() {
        let mut l = line.to_string();
        while let Some(i) = l.find("}@") {
            let st = i + 2;
            let en = l[st..].find(|ch: char| !ch.is_ascii_digit()).map_or(l.len(), |x| st + x);
            if en == st {
                break;
            }
            l.replace_range(i + 1..en, "");
        }
        if let Some(i) = l.find("FnAddr(VReg(") {
            if let Some(c) = l[i..].find("), ") {
                let st = i + c + 3;
                let en = l[st..].find(|ch: char| !ch.is_ascii_digit()).map_or(l.len(), |x| st + x);
                if let Some(n) = l[st..en].parse::<u32>().ok().and_then(|id| name_of(id)) {
                    l.replace_range(st..en, &n);
                }
            }
        }
        let mut res = String::new();
        let mut rest = l.as_str();
        while let Some(i) = rest.find("Fn(") {
            res.push_str(&rest[..i + 3]);
            rest = &rest[i + 3..];
            let j = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
            match rest[..j].parse::<u32>().ok().and_then(|id| name_of(id)) {
                Some(n) if j > 0 => res.push_str(&n),
                _ => res.push_str(&rest[..j]),
            }
            rest = &rest[j..];
        }
        res.push_str(rest);
        out.push_str(&res);
        out.push('\n');
    }
    out
}

/// RELAX_AHEAD_TRACE: also one line per body the helpers check after the present (its typeck
/// cpu ns), per body a build takes and per body dropped untaken at a burst's end (their precision).
fn ahead_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_AHEAD_TRACE").is_some())
}

thread_local! {
    static LOWERING_AHEAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

crate::memo_local! {
    static LOWER_AHEAD_IDS: std::cell::RefCell<AheadFnIds>;
}

thread_local! {
    /// where this thread's last lowering ahead needed the unit (O2 drop trace)
    static NEEDS_UNIT_AT: std::cell::Cell<Option<&'static std::panic::Location<'static>>> = const { std::cell::Cell::new(None) };
}

/// prefront_slot results that made nothing, by reason (AF_*)
pub static PREFRONT_FAIL: [AtomicU64; 15] = [const { AtomicU64::new(0) }; 15];

thread_local! {
    /// why this thread's last prefront_slot made nothing (AF_*): take_prefronted's drop reason
    static PREFRONT_WHY: std::cell::Cell<u8> = const { std::cell::Cell::new(AF_OK) };
}

pub(crate) static LOOK_QUEUED: AtomicU64 = AtomicU64::new(0);

/// bodies checked ahead, taken by a build, checked with errors (dropped); cpu ns of the
/// checks ahead on callers' threads and on the speculative workers; bodies lowered ahead,
/// lowered bodies a build took (the other builds lowered their own or never ran), cpu ns lowering
pub static AHEAD_STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// bodies checked ahead after the first present that no build took by the end of their burst
pub static AHEAD_DROPPED: AtomicU64 = AtomicU64::new(0);

/// bodies checked ahead after the first present whose build had begun meanwhile (checked twice)
pub static AHEAD_LATE: AtomicU64 = AtomicU64::new(0);

/// AHEAD_STATS as they stood at the first present (the helpers end there).
pub static AHEAD_AT_PRESENT: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn ahead_check_diag(u: &Unit, id: u32, reason: &str, ns: u64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("RELAX_AHEAD_MISSES").is_some()) {
        let mut trace = format!("ahead-build\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n", reason, ns, id,
            MAIN_TID.load(Ordering::Relaxed) == me(), startup_phase(),
            u.tcx.collect_epoch.load(Ordering::Relaxed), u.fns[id as usize].name());
        if reason != "hit" && reason != "ctfe" {
            BUILD_STACK.with(|s| {
                let stack = s.borrow();
                let unit = u as *const Unit as usize;
                let parent = stack.iter().rev().filter(|b| b.0 == unit).map(|b| b.1).find(|p| *p != id);
                if let Some(parent) = parent {
                    trace.push_str(&format!("ahead-parent\t{}\t{}\t{}\n", id, reason, u.fns[parent as usize].name()));
                }
            });
        }
        // The hosted app can write to fd 2 without this Rust runtime's stderr lock.
        use std::io::Write;
        let _ = std::io::stderr().lock().write_all(trace.as_bytes());
    }
}

/// The main thread's waits for a helper's check of the body it is about to build
/// (typeck_ahead_slot): [count, wall ns], and its cpu ns lowering its slots ahead, and in all of
/// typeck_ahead_slot, then its waits for a helper's lowering [count, wall ns] (first-present line)
pub(crate) static MAIN_AHEAD_WAIT: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// the main thread's lowerings ahead of its own slots before the first present, by result (AF_*)
pub(crate) static MAIN_LOWER_WHY: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];

/// Signalled when a check ahead ends (typeck_ahead_slot waits for a helper's check in flight).
static AHEAD_DONE: (relax_session::sync::Mutex<()>, relax_session::sync::Condvar) = (relax_session::sync::Mutex::new(()), relax_session::sync::Condvar::new());

/// Signalled after a lowering's entry changes or goes away; notify with the map lock released.
static LOWER_AHEAD_DONE: (relax_session::sync::Mutex<()>, relax_session::sync::Condvar) = (relax_session::sync::Mutex::new(()), relax_session::sync::Condvar::new());

/// Where O3 code starts: on a line of the CPU's instruction fetch, so a body's loops lie where its
/// own layout put them, not where the code placed before it left them. Placed 16-aligned, the
/// same O3 body ran at two speeds from launch to launch (its install order differs): on a Zen 4
/// part a 25-byte loop over a 64-byte line ran at IPC 4.5, inside one at 7.7 (zz kernels of
/// relax-bench-rt, 0.73 vs 1.27 ms). x64: 64-byte lines (the op cache's and the uop cache's fetch
/// windows); other targets 16, as before. RELAX_OPT=-hotalign: 16.
pub(crate) fn hot_align() -> u64 {
    static A: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *A.get_or_init(|| if cfg!(target_arch = "x86_64") && !relax_backend::stats::opt_env_off("-hotalign") { 64 } else { 16 })
}

/// Bytes the O3 chunks skipped to start O3 code at `hot_align` (`Unit::window_line`)
static HOT_PAD: AtomicU64 = AtomicU64::new(0);

pub(crate) static CODE_GROWTH: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// ... and the number of installs of each
pub(crate) static CODE_INSTALLS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Functions a patch or module load reached and took from the disk cache instead of compiling.
pub static CACHE_AHEAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// RELAX_GANDALF_TRACE=1: one line per body handed to the background borrow checker, with the
/// verdict a previous run stored for it ("check": none, the body is checked in this run).
fn trace_stored_verdict(prog: &Program, def: DefId, what: &str, stored: Option<&crate::borrowck::lazy::StoredVerdict>) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("RELAX_GANDALF_TRACE").is_some_and(|v| v != "0")) { return; }
    let state = match stored {
        Some(crate::borrowck::lazy::StoredVerdict::Clean) => "clean",
        Some(crate::borrowck::lazy::StoredVerdict::Unchecked(_)) => "unchecked",
        Some(crate::borrowck::lazy::StoredVerdict::Failed(_)) | None => "check",
    };
    eprintln!("gandalf-verdict: {} {} {}", what, state, prog.def_path(def));
}

#[cfg(test)]
#[path = "settle_tests.rs"]
mod settle_tests;

#[cfg(test)]
#[path = "inspect_tiers_tests.rs"]
mod inspect_tiers_tests;

#[cfg(test)]
#[path = "tier_stuck_tests.rs"]
mod tier_stuck_tests;

#[cfg(test)]
static STORED_OWNER_VERDICT_HOOK: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
#[path = "cache_race_tests.rs"]
mod cache_race_tests;

#[cfg(test)]
#[path = "code_window_tests.rs"]
mod code_window_tests;

#[cfg(test)]
#[path = "trap_fill_tests.rs"]
mod trap_fill_tests;

#[cfg(test)]
#[path = "static_race_tests.rs"]
mod static_race_tests;

#[cfg(test)]
mod own_work_tests;

#[cfg(test)]
mod front_yield_tests;

#[cfg(test)]
mod allocator_swap_tests;

#[cfg(test)]
mod sync_model_tests;

static EXEC_CHECK: AtomicBool = AtomicBool::new(false);

/// No-codegen mode (or RELAX_EXEC_CHECK=1): reports, once, whether the process has
/// executable memory that no loaded image backs -- code anything generated. Called when the run
/// ends (run.rs finish_run) and at exit.
pub fn exec_check() {
    static DONE: AtomicBool = AtomicBool::new(false);
    if EXEC_CHECK.load(Ordering::Relaxed) && !DONE.swap(true, Ordering::AcqRel) {
        exec_check_now("at exit");
    }
}

/// No-codegen mode: the windows of the precompiled slot pools the live units hold, (first global
/// slot, slots, unit), sorted by their first slot. A unit takes one at its first slot
/// (Unit::nc_window) and gives it back when it is dropped.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
static NC_WINDOWS: relax_session::sync::Mutex<Vec<(u32, u32, usize)>> = relax_session::sync::Mutex::new(Vec::new());

/// no-codegen mode's precompiled runtime glue (RELAX_NO_CODEGEN)
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
#[path = "static_glue.rs"]
mod static_glue;

fn present_files() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_PRESENT_FILES").is_some())
}

// ------------------------------------------------------------ real-time code
//
// A real-time thread (an audio device's callback) must never wait for a compile: a lazy stub there
// stalls the thread for the compile's length and the device plays garbage. The program marks the
// code such a thread runs (std::relax::realtime: the platform's audio seam marks the entry the HAL
// calls and the app's callback); everything it can reach is then compiled on the owner thread
// before the first call: direct calls, fn addresses taken, the functions non-vtable constant data
// points at (fn tables), the bodies inlined into it, and what its indirect calls can reach, read
// off the call-site notes lowering leaves on each body (RelocKind::Note): a virtual call names its
// vtable word and the principal key of its trait-object type, and takes that word of every vtable
// registered under the key, now and as the program makes more (lowered, linked from the disk cache,
// placed from the startup image); a fn-pointer call names its signature, and takes every slot code
// takes the address of or data holds under it; a host boundary takes every word of the trait
// objects and the fn pointers it hands native code. (The type walk before this followed every
// vtable of every trait-object type real-time values could hold: 394k slots on a cold run of a
// large app's test binary, 11-18.) New code installed later for a slot of the set (an O2 or O3
// build, a verdict's rebuild that calls the verified bodies instead of their SPEC-V twins) has its
// new callees and notes walked before its install. The marking thread never waits for this: the
// reach runs in bounded owner steps between the program's requests, and the mark's ticket says
// when it is done or has waited long enough (RT_WAIT: the platform hands the HAL its audio entry
// then; audio never waits longer for its code, what is still missing then compiles on its first
// call). The slots this reaches and the notes it read are recorded in the disk cache
// (rt-<crate>.set) and compiled first at the next run's mark. A lazy compile a real-time thread
// still meets is reported, compiles everything its slot reaches at once and is recorded too.

fn tls_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_TLS_TRACE").is_some())
}

fn interp_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_INTERP_TRACE").is_some())
}

pub(crate) fn rt_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_RT_TRACE").is_some())
}

static REALTIME: relax_session::sync::Mutex<Option<RealTime>> = relax_session::sync::Mutex::new(None);

/// A call-site note is known. Vtable registration checks its keys from then on.
static RT_NOTES: AtomicBool = AtomicBool::new(false);

static RT_ANY: AtomicBool = AtomicBool::new(false);

/// A fn-pointer signature is called. Installs check the addresses their code takes.
static RT_SIGS: AtomicBool = AtomicBool::new(false);

/// Matching vtables whose registration the owner still has to process.
static RT_PENDING: relax_session::sync::Mutex<Vec<u64>> = relax_session::sync::Mutex::new(Vec::new());

/// slots compiled ahead for real-time code, and the owner's wall ns spent on it
pub static RT_AHEAD: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Reach completions that found nothing new (the trace counts them).
static RT_QUIET: AtomicU64 = AtomicU64::new(0);

/// Reach steps and reach builds' publishes running on the owner now (a count:
/// realtime_before_install runs a whole reach on the owner, inside a step or not).
pub(crate) static RT_STEPS_ON: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The main thread's queue delay for its requests asked while a reach step or a reach build's
/// publish ran: [count, sum ns, max ns] since the last completion, and the run's max, count and
/// sum (the trace's line per reach).
static RT_MAIN_WAIT: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// RT_TAIL counts completions and measures ns in the audit, collecting new slots, the top tier
/// and the disk cache record.
static RT_TAIL: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// the last ticket std::relax::realtime handed out, and the newest whose reach is compiled
static RT_TICKET: AtomicU64 = AtomicU64::new(0);

static RT_DONE: AtomicU64 = AtomicU64::new(0);

/// realtime_done wakes the builds waiting for the reach (realtime_before_install)
static RT_DONE_WAKE: (std::sync::Mutex<()>, std::sync::Condvar) = (std::sync::Mutex::new(()), std::sync::Condvar::new());

thread_local! {
    /// this thread builds for the real-time walk: what it compiles is never baseline code, keeps
    /// its RIR (the set's O2 builds start from it), and its installs are the walk's own (it reads
    /// their references next)
    static RT_KEEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The reach's builds (reach_build): queued off the owner, built and installed there, given back
/// to the owner, and compiled by the owner in its steps (a link of a slot it took, a slot whose
/// build is the owner's own, a given-back one, a whole reach run on the owner).
static RT_OFF: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Given-back slots whose take bailed: fronts made on the owner and back ends sent off it again
/// (realtime_split), the owner's thread CPU ns for those fronts, back ends finished off it, and
/// back ends a thread that waited for their flight ran itself before any reach build took them (the
/// owner's front, realtime_back_for_wait; a job's poll, realtime_back_off_owner).
static RT_SPLIT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// the longest owner step of the reach so far (wall ns)
static RT_STEP_MAX: AtomicU64 = AtomicU64::new(0);

/// Why reach builds went back to the owner (RT_GIVE_NAMES), and how many gave way to a front
/// writer or a busy owner and were queued again.
static RT_GIVE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

static RT_REQUEUED: AtomicU64 = AtomicU64::new(0);

/// The reach builds' publishes on the owner: [count, wall ns, thread CPU ns] of the first look,
/// the take and the install, and the longest one (wall ns).
static RT_PUB: [[AtomicU64; 3]; 3] = [const { [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)] }; 3];

static RT_PUB_MAX: AtomicU64 = AtomicU64::new(0);

/// (trace) The reach builds' bailed takes by the drop's cause (TD_NAMES), the front's failure
/// (PREFRONT_FAIL_NAMES), whose front (the root's own or a candidate's) and its slot's kind.
static RT_BAILS: std::sync::Mutex<std::collections::BTreeMap<(u8, u8, &'static str, &'static str), u64>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Main-thread requests a step saw after an item: [kept the owner (a ticket's due), gave it].
static RT_MAIN_ASKED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The run's gives of the owner to the main thread: [count, wall ns until the reach's next step]
static RT_GIVE_GAP: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The takes by outcome (completed, bailed) and round (the first, a later one): [count, wall ns].
static RT_TAKE: [[[AtomicU64; 2]; 2]; 2] = [const { [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 2] }; 2];

/// The publishes' phases (RT_PH_NAMES): wall ns in all.
static RT_PH_SUM: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

static RT_PUB_TOP: std::sync::Mutex<RtPubTop> = std::sync::Mutex::new(RtPubTop { wall: 0, cpu: 0, kind: 0, id: u32::MAX, round: 0, bailed: false, ph: [0; 8] });

thread_local! {
    /// (trace) The running publish's phases on this thread (wall ns); None outside a reach publish.
    static RT_PH: std::cell::Cell<Option<[u64; 8]>> = const { std::cell::Cell::new(None) };
}

/// The longest single item of a reach step by kind (wall ns, RT_KIND_NAMES).
static RT_KIND_MAX: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// The longest step item: (wall ns, kind, slot, why).
static RT_ITEM_TOP: std::sync::Mutex<(u64, usize, u32, u8)> = std::sync::Mutex::new((0, 0, u32::MAX, u8::MAX));

/// threads waiting in realtime_before_install for a ticket: a reach build queued wakes them, and
/// they run it (every worker may be waiting so)
static RT_WAITERS: AtomicU32 = AtomicU32::new(0);

/// Holes in the real-time set: real-time code replaced by code whose references the walk had not
/// compiled (realtime_installed: an install site without its walk ahead), and what the audit
/// found in installed code, including unread notes and indirect calls without a note.
static RT_HOLES: AtomicU64 = AtomicU64::new(0);

/// Armed real-time roots (std::relax::Realtime::arm guards alive).
static RT_ARMED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// How long a real-time callback waits for its code at most (RELAX_RT_WAIT_MS, default 300).
fn rt_wait_ns() -> u64 {
    static NS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *NS.get_or_init(|| std::env::var("RELAX_RT_WAIT_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(300) * 1_000_000)
}

/// (unit tests) Reach builds held out of the queue (hold_reach_builds): (unit, slot).
#[cfg(test)]
static REACH_HELD: std::sync::Mutex<Option<Vec<(usize, u32)>>> = std::sync::Mutex::new(None);

/// (unit tests) The sleeps of an O2 job polling for a slot in flight (run_o2).
#[cfg(test)]
pub(crate) static FLIGHT_SLEEPS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// (a build's own front) a constant its lowering ahead finds unevaluated
    /// is noted for the owner (FrontShared::consts_wanted)
    static WANT_CONSTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// wants this thread noted (FrontShared::consts_wanted pushes): a front that failed for one is
    /// made again after the owner's drain (prefront_slot)
    static WANT_NOTES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// RELAX_STATIC_TRACE=1: one line per static initialized (cached value, CTFE or code; CPU time)
fn static_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_STATIC_TRACE").is_some())
}

static TICK_STATE: relax_session::sync::Mutex<([u64; 8], u32)> = relax_session::sync::Mutex::new(([0; 8], 0));

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    bmemo::reset_statics();
    crate::gate::reset_statics();
    crate::lower::drop_plan::reset_statics();
    crate::lower::shape::reset_statics();
    busy::reset_statics();
    compile::reset_statics();
    queue::reset_statics();
    #[cfg(unix)]
    fork_locks::reset_statics();
    settle_rebuild::reset_statics();
    #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
    static_glue::reset_statics();
    UNIT = std::ptr::null_mut();
    reset(&TLS_NEXT, AtomicU32::new(TLS_FIRST_FREE));
    reset(&AUX_UNITS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&WATCHDOG_CALLS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&WATCHDOG_START, std::sync::Once::new());
    reset(&QUIT_SEEN, AtomicBool::new(false));
    reset(&ORDER_UNTIL_NS, AtomicU64::new(0));
    reset(&MAIN_HELD, AtomicU64::new(0));
    reset(&ORDER_PRESENT_LEN, std::sync::atomic::AtomicUsize::new(0));
    reset(&ORDER_AT_PRESENT, std::sync::atomic::AtomicUsize::new(usize::MAX));
    for p in &PRELINKED_ORDER {
        p.store(0, Ordering::Relaxed);
    }
    reset(&PRELINKED_AHEAD, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SEEDED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&WALKED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&MARGIN_SLOTS, std::sync::atomic::AtomicUsize::new(usize::MAX));
    reset(&NOT_CALLED_AT_PRESENT, relax_session::sync::Mutex::new(None));
    reset(&NOT_CALLED_IMAGE, std::sync::atomic::AtomicUsize::new(0));
    reset(&NOT_CALLED_TAKEN, AtomicBool::new(false));
    reset(&INSTALL_AHEAD_ENABLED, AtomicBool::new(false));
    for c in [&INSTALL_AHEAD_INSTALLED, &INSTALL_AHEAD_STARTUP, &INSTALL_AHEAD_SKIPPED, &INSTALL_AHEAD_BAILS, &INSTALL_AHEAD_LAZY, &INSTALL_AHEAD_BATCHES, &INSTALL_AHEAD_MAIN_YIELDS, &INSTALL_AHEAD_INDEX, &INSTALL_AHEAD_OWNER_NS, &INSTALL_AHEAD_CPU_NS] {
        c.store(0, Ordering::Relaxed);
    }
    reset(&INSTALL_AHEAD_FIRST_MAIN, AtomicU64::new(u64::MAX));
    reset(&TIER1_PANICS, AtomicU64::new(0));
    reset(&BAILED, relax_session::sync::Mutex::new(None));
    reset(&BAILED_WAITING, AtomicU64::new(0));
    reset(&O3_OPT_PANICS, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&O3_OPT_PANICKED, relax_session::sync::Mutex::new(std::collections::BTreeSet::new()));
    reset(&FAULTS_FATAL, AtomicBool::new(false));
    reset(&POISONED, relax_session::sync::Mutex::new(None));
    reset(&APP_ENTER, AtomicU64::new(0));
    reset(&PROGRAM_ARGS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&ARGV, relax_session::sync::Mutex::new(Vec::new()));
    reset(&COMPILE_ERRORS_FATAL, std::sync::atomic::AtomicBool::new(false));
    reset(&PARK_COMPILE_ERRORS, std::sync::atomic::AtomicBool::new(false));
    reset(&HANG_TRAMP, AtomicU64::new(0));
    reset(&MADE, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SCANNED, std::sync::atomic::AtomicUsize::new(0));
    reset(&MAIN_TID, AtomicU64::new(0));
    reset(&COMPILED_FNS, AtomicU64::new(0));
    reset(&SPEC_FNS, AtomicU64::new(0));
    reset(&INFLIGHT_ENDS, std::sync::LazyLock::new(|| std::array::from_fn(|_| Default::default())));
    LAZY_CLAIM.with(|c| c.set(false));
    #[cfg(test)]
    LAZY_FRONT_REQUESTS.store(0, Ordering::Relaxed);
    reset(&TIER1_INSTALLS, AtomicU64::new(0));
    reset(&TIER1_FINISHED, AtomicU64::new(0));
    reset(&CODE_CACHE_EMPTY, AtomicBool::new(false));
    reset(&MAIN_COMPILES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SLOT_BORN, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SLOT_LOWERED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&CHECK_TIMES, relax_session::sync::Mutex::new(None));
    reset(&RT_LAZY, AtomicU64::new(0));
    reset(&RT_LIVE, AtomicBool::new(false));
    reset(&RT_LAZY_NS, AtomicU64::new(0));
    reset(&QUIT_COMPILES, [const { AtomicU64::new(0) }; 2]);
    reset(&PENDING_RECORDS, std::sync::atomic::AtomicUsize::new(0));
    reset(&PARK_NOTED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&UNBOUND_OPS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&FRAMES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&FRAME_SLOTS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&O2_LATER, relax_session::sync::Mutex::new(Vec::new()));
    reset(&O2_SEEN, relax_session::sync::Mutex::new(None));
    reset(&O2_STATS, [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&O2_DROPS, [const { AtomicU64::new(0) }; 9]);
    reset(&O2_NOOPS, [const { AtomicU64::new(0) }; 3]);
    reset(&O2_TAKEN, AtomicU64::new(0));
    reset(&O2_TAKE_DROPS, [const { AtomicU64::new(0) }; 8]);
    reset(&O2_FRONT_FAILS, [[const { AtomicU64::new(0) }; 15], [const { AtomicU64::new(0) }; 15]]);
    reset(&OFFERED, std::sync::OnceLock::new());
    reset(&BASE, relax_session::sync::Mutex::new(BaseSlots { released: false, hit: Vec::new(), twins: Vec::new() }));
    reset(&PENDING_STUB_ARMS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SLOW_BASE, relax_session::sync::Mutex::new(Vec::new()));
    reset(&FORGET_SEEN, AtomicU64::new(u64::MAX));
    reset(&FINAL_SLOTS, AtomicU64::new(0));
    reset(&SETTLE_ENTRY_RANKS, [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&RECOUNTS, [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&SETTLE_TIER, relax_session::sync::Mutex::new(SettleTier { seen: [u64::MAX; 2], at_final: [0; 2], quiet_since: 0, window_at: 0, final_at: 0, rounds: 0, epoch: 0 }));
    reset(&O1V_SEEN, relax_session::sync::Mutex::new(None));
    reset(&O1V_STANDALONE, relax_session::sync::Mutex::new(None));
    reset(&DONE_RIR_FNS, AtomicU64::new(0));
    reset(&DONE_RIR_BYTES, AtomicU64::new(0));
    reset(&DONE_BODY_BYTES, AtomicU64::new(0));
    reset(&PUB_OPT, relax_session::sync::Mutex::new(None));
    reset(&BENCH_CAPTURE, relax_session::sync::Mutex::new(Vec::new()));
    reset(&WATCH, relax_session::sync::Mutex::new(Vec::new()));
    reset(&HOT_VERDICTS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&LEFT_OUTS, relax_session::sync::Mutex::new(LeftOuts { waits: Vec::new(), due: Vec::new(), made: None, failed: None, owner_built: None }));
    reset(&LOAD_WANTED, std::sync::Mutex::new(Vec::new()));
    reset(&DEFERRED_MISSING, relax_session::sync::Mutex::new(Vec::new()));
    reset(&DEFERRED_STATICS, relax_session::sync::Mutex::new(std::collections::BTreeSet::new()));
    reset(&DEFERRED_LOADS, AtomicU64::new(0));
    reset(&RELOADING, std::sync::atomic::AtomicU32::new(0));
    reset(&OWNER_LOWERS, [const { [const { AtomicU64::new(0) }; 2] }; 5]);
    reset(&PREP_SHARED, PrepSharedCache::new());
    reset(&BODY_STAMPS, std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new())));
    reset(&FLAT_NOCAP, std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new())));
    reset(&FLAT_STATS, [const { AtomicU64::new(0) }; 4]);
    reset(&DEVIRT_STATS, [const { AtomicU64::new(0) }; 5]);
    reset(&AHEAD_O3_ON, AtomicBool::new(false));
    reset(&AHEAD_O3_STATS, [const { AtomicU64::new(0) }; 6]);
    reset(&AHEAD_O3_ACTIVE, std::sync::atomic::AtomicUsize::new(0));
    reset(&AHEAD_O3_WORKING, std::sync::atomic::AtomicUsize::new(0));
    reset(&AHEAD_O3_SCANNING, AtomicBool::new(false));
    reset(&AHEAD_O3_NEXT_SCAN, AtomicU64::new(0));
    reset(&AHEAD_O3_GAVE_WAY, AtomicBool::new(false));
    reset(&AHEAD_O3_SINCE, AtomicU64::new(0));
    reset(&AHEAD_O3_LOAD, relax_session::sync::Mutex::new(None));
    reset(&AHEAD_O3_FG_BUSY, AtomicBool::new(true));
    reset(&AHEAD_O3_TIDS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&AHEAD_O3, relax_session::sync::Mutex::new(None));
    reset(&COUNTED_COPIES, std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new())));
    reset(&SETTLED_COUNTS, std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(HashMap::new())));
    reset(&EXEC_LO, AtomicU64::new(0));
    reset(&EXEC_HI, AtomicU64::new(0));
    reset(&SAMPLED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SAMPLER, std::sync::Once::new());
    reset(&T, std::sync::OnceLock::new());
    reset(&FIELD_SITES, relax_session::sync::Mutex::new(None));
    reset(&FIELD_HIST, relax_session::sync::Mutex::new(None));
    reset(&PROFILE, relax_session::sync::Mutex::new(None));
    reset(&PC_PROFILE, relax_session::sync::Mutex::new(None));
    reset(&PC_CODE, relax_session::sync::Mutex::new(None));
    reset(&PROGRESS, std::sync::Once::new());
    reset(&WRITTEN, relax_session::sync::Mutex::new(String::new()));
    reset(&TRACE_WHY, relax_session::sync::Mutex::new(std::collections::BTreeMap::new()));
    reset(&TRACE_BUILDS, relax_session::sync::Mutex::new(std::collections::BTreeMap::new()));
    reset(&TIER1_ENABLED, std::sync::atomic::AtomicBool::new(false));
    reset(&TIER_STOP, std::sync::atomic::AtomicBool::new(false));
    reset(&TRAMP, std::sync::OnceLock::new());
    reset(&TIER_UNIT, std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()));
    reset(&TIER_ACTIVE, relax_session::sync::Mutex::new(Vec::new()));
    reset(&TIER_INBOX, crate::lockfree::IdStack::new());
    reset(&TIER_TOK, AtomicU64::new(T_TRANSIENT_MIN));
    reset(&AWAIT_VERDICT, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SWEPT, AtomicU64::new(u64::MAX));
    reset(&SWEEP_STATE, relax_session::sync::Mutex::new(SweepState { unit: 0, patches: 0, epoch: 0, flagged: Vec::new(), cleared: Vec::new() }));
    reset(&SPECV_HOLD, std::sync::atomic::AtomicU8::new(u8::MAX));
    reset(&O1V_HELD, relax_session::sync::Mutex::new(Vec::new()));
    reset(&PROVISIONAL, relax_session::sync::Mutex::new(Vec::new()));
    reset(&PROVISIONAL_COUNT, [const { AtomicU64::new(0) }; 6]);
    reset(&PEND_WHY, [const { AtomicU64::new(0) }; 6]);
    reset(&COMPLETING, relax_session::sync::Mutex::new(None));
    reset(&LINKED_PROVISIONAL, relax_session::sync::Mutex::new(None));
    reset(&LINKED_PROVISIONAL_BUILDS, [const { AtomicU64::new(0) }; 4]);
    reset(&SPECV_BORROWS, AtomicU64::new(0));
    reset(&SPECV_BORROWS_OWN, AtomicU64::new(0));
    reset(&TWINS_RAN, AtomicU64::new(0));
    reset(&LAZY_FRONTS, AtomicU64::new(0));
    reset(&TWIN_RETARGETS, AtomicU64::new(0));
    reset(&TWIN_KEPT, [const { [const { AtomicU64::new(0) }; 8] }; 2]);
    reset(&TWIN_KEPT_AT, std::sync::LazyLock::new(Default::default));
    reset(&SPECV_PREBUILT, AtomicU64::new(0));
    reset(&TWIN_BASE_BUILDS, AtomicU64::new(0));
    reset(&TWIN_BASE_STORED, AtomicU64::new(0));
    reset(&TWIN_O3_BASES, relax_session::sync::Mutex::new(Vec::new()));
    reset(&TWIN_USERS, std::sync::LazyLock::new(Default::default));
    reset(&O3_BUILD_NOTES, std::sync::LazyLock::new(Default::default));
    reset(&UNVERIFIED_LEFT, relax_session::sync::Mutex::new(Vec::new()));
    reset(&UNVERIFIED_IN, relax_session::sync::Mutex::new(Vec::new()));
    reset(&TWIN_AWAIT, relax_session::sync::Mutex::new(Vec::new()));
    reset(&TWIN_PENDING, relax_session::sync::Mutex::new(Vec::new()));
    reset(&TIER_LEFT, AtomicU64::new(0));
    reset(&TIER_LEFT_BY, [const { AtomicU64::new(0) }; 3]);
    reset(&RETIERS_MERGED, AtomicU64::new(0));
    reset(&O2_SUPERSEDED, AtomicU64::new(0));
    reset(&TIER_PUSHES, AtomicU64::new(0));
    reset(&TIER_RATE_DECADES, [const { AtomicU32::new(0) }; 21]);
    reset(&TIER_RATE_TOP, AtomicU64::new(0));
    reset(&TIER_RATE_TOP_ID, AtomicU32::new(u32::MAX));
    reset(&SAMPLER_SETTLED, std::sync::atomic::AtomicBool::new(false));
    reset(&SAMPLER_ACTIVITY, std::sync::Mutex::new(None));
    reset(&TIER1_STATS, relax_session::sync::Mutex::new(None));
    reset(&STARTUP_COMPILES, AtomicU64::new(0));
    reset(&SETTLE_SWEEP_ACTIVE, AtomicU32::new(0));
    reset(&DEMAND_TOTAL, AtomicU64::new(0));
    o3_baseline::reset_statics();
    reset(&DEMAND_COMPILES, AtomicU64::new(0));
    reset(&W0_IDLING, AtomicBool::new(false));
    reset(&TIER_QUEUED, AtomicU64::new(0));
    reset(&COUNTING, relax_session::sync::Mutex::new(Vec::new()));
    reset(&PGO_DECIDES, std::sync::atomic::AtomicBool::new(false));
    reset(&PGO_PARKED, AtomicU64::new(0));
    reset(&PROFILED_LEFT, relax_session::sync::Mutex::new((0, None)));
    reset(&PGO_STATS, [const { AtomicU64::new(0) }; 4]);
    reset(&PGO_O3_COUNTED, AtomicU64::new(0));
    reset(&PGO_LOOP_UNFINALS, AtomicU64::new(0));
    reset(&PROFILED_HEAT, relax_session::sync::Mutex::new(Vec::new()));
    reset(&CHURN, std::sync::LazyLock::new(|| relax_session::sync::Mutex::new(Churn { per: std::collections::HashMap::new(), period_builds: 0, period_ns: 0, period_installed: 0, period_dropped: 0, last: None, start: None })));
    reset(&CHURN_QUEUED_AT, relax_session::sync::Mutex::new(None));
    reset(&STARTUP_PHASE, AtomicU64::new(0));
    reset(&STARTUP_ROOTS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&STARTUP_CACHED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&FIRST_PRESENT_NS, AtomicU64::new(0));
    reset(&QUIET_START_NS, AtomicU64::new(0));
    reset(&FIRST_PRESENT, AtomicBool::new(false));
    reset(&STARTUP_AWAITS_PRESENT, AtomicBool::new(false));
    reset(&HEADLESS, AtomicBool::new(false));
    reset(&LIVE_STARTUP_DONE, AtomicBool::new(false));
    reset(&FIRST_TEST_PASS, AtomicBool::new(false));
    reset(&LIVE_TESTS, AtomicBool::new(false));
    reset(&LIVE_NEEDS_PRESENT, AtomicBool::new(false));
    reset(&PRELINKED_START, AtomicBool::new(false));
    reset(&STARTUP_THREAD, std::sync::OnceLock::new());
    reset(&PIPELINE, AtomicBool::new(false));
    reset(&PATCH_OPEN, AtomicBool::new(false));
    reset(&AHEAD_LEVEL, std::sync::atomic::AtomicU8::new(1));
    reset(&O3_ONLY, AtomicBool::new(false));
    reset(&SPEC_UNIT, std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()));
    reset(&SPEC_COLD_SKIPPED, AtomicU64::new(0));
    reset(&SPLIT_NS, [const { AtomicU64::new(0) }; 6]);
    reset(&AOT_DEFERRED, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SEED_INITIALIZERS_SKIPPED, AtomicU64::new(0));
    reset(&SEED_RECURSIVE_SKIPPED, AtomicU64::new(0));
    reset(&SEED_PROBE_NS, AtomicU64::new(0));
    reset(&SEED_QUEUED, AtomicU64::new(0));
    reset(&TEARDOWN_STATS, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&TEARDOWN_RUNNING, AtomicBool::new(false));
    reset(&AHEAD_COMPLETE, AtomicBool::new(false));
    reset(&AHEAD_SEEN, relax_session::sync::Mutex::new((u64::MAX, 0)));
    reset(&TIER1_RIR_REBUILT, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&TIER1_PREP, [const { AtomicU64::new(0) }; 10]);
    reset(&TIER1_SNAP_BUILT, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&TIER1_TAKE_PARTS, [const { AtomicU64::new(0) }; 6]);
    reset(&TIER1_SNAP_FRONTS, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&TIER1_SNAP_OFF, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&CAND_SKIP, [const { AtomicU64::new(0) }; 27]);
    reset(&TREE_STATS, [const { AtomicU64::new(0) }; 8]);
    reset(&INLINE_STATE, [const { AtomicU64::new(0) }; 30]);
    reset(&O3_INSTALL_REC, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&O3_OWNER, [const { AtomicU64::new(0) }; 24]);
    reset(&SPEC_BUILT, relax_session::sync::Mutex::new(Vec::new()));
    reset(&SPEC_EXPIRED, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&SPEC_STOP, AtomicBool::new(false));
    reset(&DRAIN_ANYWAY, AtomicBool::new(false));
    reset(&SPEC_PANICS, AtomicU64::new(0));
    reset(&SPEC_TAKE_DROPS, [const { AtomicU64::new(0) }; 8]);
    reset(&BG_DRAINED, AtomicBool::new(false));
    reset(&BG_PAUSE, AtomicBool::new(false));
    reset(&BG_PAUSER, AtomicU64::new(0));
    reset(&PAUSE_HOLDER, AtomicU64::new(0));
    reset(&BG_ACTIVE, std::sync::atomic::AtomicU32::new(0));
    reset(&PREFRONT_SITE, [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 9]);
    reset(&PREFRONTS, [const { AtomicU64::new(0) }; 5]);
    reset(&PREFRONTED, std::sync::Mutex::new(None));
    reset(&LAST_FRONT, relax_session::sync::Mutex::new(std::sync::Weak::new()));
    reset(&PREFRONT_FAIL, [const { AtomicU64::new(0) }; 15]);
    reset(&LOOK_QUEUED, AtomicU64::new(0));
    reset(&AHEAD_STATS, [const { AtomicU64::new(0) }; 8]);
    reset(&AHEAD_DROPPED, AtomicU64::new(0));
    reset(&AHEAD_LATE, AtomicU64::new(0));
    reset(&AHEAD_AT_PRESENT, [const { AtomicU64::new(0) }; 8]);
    reset(&MAIN_AHEAD_WAIT, [const { AtomicU64::new(0) }; 6]);
    reset(&MAIN_LOWER_WHY, [const { AtomicU64::new(0) }; 14]);
    reset(&CODE_GROWTH, [const { AtomicU64::new(0) }; 5]);
    reset(&CODE_INSTALLS, [const { AtomicU64::new(0) }; 5]);
    reset(&HOT_PAD, AtomicU64::new(0));
    reset(&CACHE_AHEAD, std::sync::atomic::AtomicU64::new(0));
    #[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
    reset(&NC_WINDOWS, relax_session::sync::Mutex::new(Vec::new()));
    reset(&REALTIME, relax_session::sync::Mutex::new(None));
    reset(&RT_NOTES, AtomicBool::new(false));
    reset(&RT_ANY, AtomicBool::new(false));
    reset(&RT_SIGS, AtomicBool::new(false));
    reset(&RT_PENDING, relax_session::sync::Mutex::new(Vec::new()));
    reset(&RT_AHEAD, [AtomicU64::new(0), AtomicU64::new(0)]);
    reset(&RT_TAIL, [const { AtomicU64::new(0) }; 5]);
    reset(&RT_QUIET, AtomicU64::new(0));
    reset(&RT_STEPS_ON, std::sync::atomic::AtomicU32::new(0));
    reset(&RT_MAIN_WAIT, [const { AtomicU64::new(0) }; 6]);
    reset(&RT_TICKET, AtomicU64::new(0));
    reset(&RT_DONE, AtomicU64::new(0));
    reset(&RT_ARMED, std::sync::atomic::AtomicU32::new(0));
    reset(&RT_HOLES, AtomicU64::new(0));
    reset(&RT_OFF, [const { AtomicU64::new(0) }; 4]);
    reset(&RT_SPLIT, [const { AtomicU64::new(0) }; 4]);
    reset(&RT_STEP_MAX, AtomicU64::new(0));
    reset(&RT_GIVE, [const { AtomicU64::new(0) }; 6]);
    reset(&RT_REQUEUED, AtomicU64::new(0));
    reset(&RT_PUB, [const { [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)] }; 3]);
    reset(&RT_PUB_MAX, AtomicU64::new(0));
    reset(&RT_MAIN_ASKED, [const { AtomicU64::new(0) }; 2]);
    reset(&RT_GIVE_GAP, [const { AtomicU64::new(0) }; 2]);
    RT_BAILS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    reset(&RT_KIND_MAX, [const { AtomicU64::new(0) }; 10]);
    *RT_ITEM_TOP.lock().unwrap_or_else(|e| e.into_inner()) = (0, 0, u32::MAX, u8::MAX);
    reset(&RT_TAKE, [const { [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 2] }; 2]);
    reset(&RT_PH_SUM, [const { AtomicU64::new(0) }; 8]);
    *RT_PUB_TOP.lock().unwrap_or_else(|e| e.into_inner()) = RtPubTop { wall: 0, cpu: 0, kind: 0, id: u32::MAX, round: 0, bailed: false, ph: [0; 8] };
    reset(&RT_WAITERS, AtomicU32::new(0));
    reset(&TICK_STATE, relax_session::sync::Mutex::new(([0; 8], 0)));
}

// The implementation, by concern. After the macros above, which these modules use. Statics stay
// here, at the paths tools/run/fixture/process_statics.tsv names and `reset_statics` restores.
mod ahead;
pub mod o3_baseline;
pub use o3_baseline::{O3BaselineConfig, o3_baseline_counts, set_o3_baseline_config, set_o3_baseline_probes};

pub(crate) fn live_tier_queues() -> ([usize; 2], [usize; 2]) {
    let queued = queue::counts();
    let active = queue::running();
    ([queued[1], queued[2]], [active[1], active[2]])
}

/// The first settle sweep can issue O2 builds long after startup O3
/// drained. A desktop checkpoint waits for both, including any open PGO
/// windows. This is a scheduling hint. Later installs remain dirty.
pub(crate) fn desktop_tiers_drained() -> bool {
    if TIER_UNIT.load(Ordering::Acquire).is_null() { return true; }
    if !TIER_INBOX.is_empty() || queue_tier_busy() || pgo_counting() { return false; }
    let st = SETTLE_TIER.lock().unwrap_or_else(|e| e.into_inner());
    st.epoch != 0 || st.rounds != 0
}

/// An observed startup caller's alternative. The cold recorder
/// drains these on a background worker while the shared queue is serving
/// hot O2/O3 jobs. Reserve each slot on its owner at the same depth as a
/// manifest seed. An already queued build or an in-flight call wins.
pub(crate) struct PoolSeed {
    unit: usize,
    slot: u32,
}

impl PoolSeed {
    pub(crate) fn reserve(u: &mut Unit, ids: &[u32]) -> Vec<Self> {
        debug_assert!(owner::is_owner());
        if !pipelined() || !queue::takes_jobs() || SPEC_STOP.load(Ordering::Acquire) || QUIT_SEEN.load(Ordering::Acquire) {
            return Vec::new();
        }
        let depth = spec_depth_max(&u.session.options);
        let mut add = Vec::new();
        for &id in ids {
            if skip_initializer_seed(u, id) { continue; }
            let f = &mut u.fns[id as usize];
            if f.is_building() || matches!(*f.key(), FnKey::Ctfe(_)) { continue; }
            f.set_baseline_hint(true, Ordering::Relaxed);
            if f.is_compiled() || f.meta().spec.is_some() || f.is_inflight(Ordering::Acquire)
                || f.meta().build_err.is_some() || f.meta().spec_depth != u8::MAX { continue; }
            f.meta_mut().spec_depth = depth;
            relax_codegen::fncost::hint(id);
            add.push(id);
        }
        if add.is_empty() { return Vec::new(); }
        SPEC_UNIT.store(u, Ordering::Release);
        // An immutable recording never links by the legacy lookup key.
        if !u.immutable_dispatch() { mark_spec_cached(u, &add); }
        SEED_QUEUED.fetch_add(add.len() as u64, Ordering::Relaxed);
        let unit = u as *mut Unit as usize;
        crate::zone_alloc::kept_with(|| add.into_iter().map(|slot| Self { unit, slot }).collect())
    }

    /// A run thread, outside an owner request. run_spec pins this job,
    /// checks SPEC_UNIT and SPEC_STOP, and hands a yielded build back to
    /// the common queue. Its split front and finish recheck slot state.
    pub(crate) fn run(&self) -> bool {
        debug_assert!(!owner::is_owner());
        if QUIT_SEEN.load(Ordering::Acquire) || SPEC_STOP.load(Ordering::Acquire)
            || crate::run_threads::ending() || crate::preempt::is_stopped() || owner::exit_tid() != 0 { return false; }
        let _mem = crate::memstat::tag(crate::memstat::Tag::Codegen);
        run_spec(self.unit, self.slot);
        true
    }

    pub(crate) fn defer(self) {
        if !QUIT_SEEN.load(Ordering::Acquire) && !SPEC_STOP.load(Ordering::Acquire)
            && !crate::run_threads::ending() && !crate::preempt::is_stopped() && owner::exit_tid() == 0
            && SPEC_UNIT.load(Ordering::Acquire) as usize == self.unit {
            queue::spec(self.unit, self.slot);
        }
    }
}

pub use ahead::*;
mod code_mem;
pub use code_mem::*;
pub mod pool_demand;
pub mod pool_layout;
pub mod pool_link;
mod compile;
pub use compile::*;
mod devirt;
pub use devirt::*;
mod heat;
pub(crate) use heat::*;
mod host_calls;
pub use host_calls::*;
mod install;
pub(crate) use install::*;
mod link;
pub use link::*;
mod lower_ahead;
pub use lower_ahead::*;
mod model;
pub use model::*;
mod hydrate;
pub use hydrate::*;

/// A run keeps one gate, including while code-only callers hold it. Each
/// restore owns a fresh demand, completion, wake hook and CodeDB reader.
/// A waiter or a sparse selection pins its cycle across owner requests.
struct RestoreCycle(std::sync::RwLock<std::sync::Arc<hydrate::HydrateGate>>);

impl RestoreCycle {
    fn set(&self, runtime: crate::codedb::DemandRuntime) -> Result<(), crate::codedb::DemandRuntime> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).runtime.set(runtime)
    }
}

pub struct HydrateGate {
    // All cycles publish to the same atomic. Dispatch never takes the cycle lock.
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
    pub(crate) pool: std::sync::OnceLock<std::sync::Arc<crate::cache::pool_bind::Bridge>>,
    runtime: RestoreCycle,
    hot: AtomicBool,
    watch_parked: AtomicBool,
    resume: std::sync::OnceLock<std::sync::Arc<dyn Fn() + Send + Sync>>,
    projection: std::sync::Mutex<split_front::ProjectionReplay>,
}

impl HydrateGate {
    fn new(gate: hydrate::HydrateGate) -> Self {
        Self { state: gate.state.clone(), pool: Default::default(), runtime: RestoreCycle(std::sync::RwLock::new(std::sync::Arc::new(gate))),
            hot: AtomicBool::new(false), watch_parked: AtomicBool::new(false),
            resume: Default::default(), projection: Default::default() }
    }

    pub fn ready() -> Self { Self::new(hydrate::HydrateGate::ready()) }
    pub fn deferred() -> Self { Self::new(hydrate::HydrateGate::deferred()) }

    fn cycle(&self) -> std::sync::Arc<hydrate::HydrateGate> {
        self.runtime.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn restoring(&self) -> std::sync::Arc<hydrate::HydrateGate> {
        // The linker requires exclusive access to the bridge until launch.
        let cycle = self.cycle();
        if let Some(b) = self.pool_bridge() { cycle.pool.get_or_init(|| b.clone()); }
        cycle
    }

    pub fn pool_bridge(&self) -> Option<&std::sync::Arc<crate::cache::pool_bind::Bridge>> { self.pool.get() }
    pub fn state(&self) -> HydrateState { HydrateState::from_byte(self.state.load(Ordering::Acquire)) }
    #[inline]
    pub fn is_ready(&self) -> bool { self.state() == HydrateState::Ready }
    pub fn snapshot(&self) -> HydrateSnapshot { self.cycle().snapshot() }
    pub fn first_demand(&self) -> Option<HydrateDemand> { self.cycle().first_demand() }
    pub fn is_urgent(&self) -> bool { self.cycle().is_urgent() }
    pub fn request(&self, reason: HydrateDemand) { self.cycle().request(reason); }
    // Synchronize the watcher's return to its file indices with the
    // cycle write, including a wake concurrent with retirement.
    pub(crate) fn park_watch(&self, parked: bool) -> bool {
        let cycle = self.cycle();
        self.watch_parked.store(parked, Ordering::Release);
        cycle.is_ready()
    }
    pub(crate) fn request_edit(&self, edits: Vec<(String, std::sync::Arc<[u8]>)>) { self.cycle().request_edit(edits); }
    pub(crate) fn edits(&self) -> Vec<(String, std::sync::Arc<[u8]>)> { self.cycle().edits().to_vec() }
    pub fn set_progress(&self, permille: u16, text: &str) { self.restoring().set_progress(permille, text); }
    pub fn set_on_worker_start(&self, hook: std::sync::Arc<dyn Fn() + Send + Sync>) { self.cycle().set_on_worker_start(hook); }
    pub(crate) fn worker_hook(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> { self.cycle().worker_hook() }
    pub fn set_on_urgent(&self, hook: Box<dyn Fn() + Send + Sync>) { self.cycle().set_on_urgent(hook); }
    pub(crate) fn on_restore(&self, hook: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.resume.set(hook.clone()).unwrap_or_else(|_| unreachable!());
        self.set_on_urgent(Box::new(move || hook()));
    }
    fn set_named_slots(&self, n: usize) { self.cycle().set_named_slots(n); }
    fn named_slots(&self) -> u32 { self.cycle().named_slots() }
    fn count_restored(&self) { self.cycle().count_restored(); }
    fn counts_restored(&self) -> bool { self.cycle().counts_restored() }
    // The counting stub only touches this atomic. The monitor owns the request.
    fn note_hot(&self) { self.hot.store(true, Ordering::Relaxed); }
    pub fn request_if_hot(&self) -> bool {
        if !self.hot.load(Ordering::Relaxed) || !self.hot.swap(false, Ordering::Relaxed) { return false; }
        let cycle = self.cycle();
        cycle.note_hot();
        cycle.request_if_hot()
    }
    pub fn mark_ready(&self) { self.restoring().mark_ready(); }
    pub fn mark_failed(&self, message: String) { self.cycle().mark_failed(message); }
    fn fail(&self, message: String) -> bool {
        let cycle = self.cycle();
        if matches!(cycle.state(), HydrateState::Ready | HydrateState::Failed) { return false; }
        cycle.mark_failed(message);
        true
    }
    pub fn failure_message(&self) -> Option<String> { self.cycle().failure_message() }
    pub(crate) fn runtime_missing(&self) -> bool { self.cycle().runtime_missing() }
    pub(crate) fn try_publish(&self, publish: impl FnOnce() -> bool) -> bool { self.cycle().try_publish(publish) }
    fn finish(&self, commit: impl FnOnce() -> Result<(), String>) -> Result<(), String> { self.restoring().finish(commit) }
    fn wait(&self, shutdown: impl Fn() -> bool) -> Result<(), String> { self.cycle().wait(shutdown) }
    pub fn wait_ready_for_compile(&self, main: bool, shutdown: impl Fn() -> bool) -> Result<(), String> {
        self.cycle().wait_ready_for_compile(main, shutdown)
    }
    fn wait_for_demand(&self, demand: HydrateDemand, main: bool, shutdown: impl Fn() -> bool) -> Result<(), String> {
        self.cycle().wait_for_demand(demand, main, shutdown)
    }
}
mod o2;
pub use o2::*;
mod optimize;
pub use optimize::*;
mod realtime;
pub use realtime::*;
mod runtime;
pub use runtime::*;
mod sampler;
pub use sampler::*;
mod split_front;
pub use split_front::*;
mod startup;
pub use startup::*;
#[cfg(test)]
mod test_hooks;
#[cfg(test)]
pub(crate) use test_hooks::*;
mod tier_up;
pub(crate) use tier_up::*;
mod unit;
pub(crate) use unit::*;
mod unwind;
pub use unwind::*;
mod verdicts;
pub(crate) use verdicts::*;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A unit over one `#![no_std]` source file, and the slots of its fns `fns` (in that order).
    pub(crate) fn unit_of(tag: &str, source: &str, fns: &[&str], live: bool) -> (Box<Unit>, Vec<u32>) {
        unit_of_opt(tag, source, fns, live, &[])
    }

    /// `unit_of` with RELAX_OPT tokens `opt` in its session's options. The tier-up tests drive the
    /// counted tier: PGO on (RELAX_PGO=1), as a run that opts in.
    pub(crate) fn unit_of_opt(tag: &str, source: &str, fns: &[&str], live: bool, opt: &[&str]) -> (Box<Unit>, Vec<u32>) {
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.pgo = true;
        session.options.live = live;
        session.options.opt.extend(opt.iter().map(|o| o.to_string()));
        unit_of_session(tag, source, fns, session)
    }

    pub(crate) fn unit_of_session(tag: &str, source: &str, fns: &[&str], session: crate::Session) -> (Box<Unit>, Vec<u32>) {
        let (prog, tcx, defs) = program_of(tag, source, fns, session);
        let u = Unit::new(prog, tcx, 0);
        let ids = crate::owner::call(crate::owner::Class::Program, || defs.iter().map(|&d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect());
        (u, ids)
    }

    /// The checked program of one `#![no_std]` source file, and its fns `fns` (in that order).
    pub(crate) fn program_of(tag: &str, source: &str, fns: &[&str], session: crate::Session) -> (Program, Tcx, Vec<DefId>) {
        let path = std::env::temp_dir().join(format!("relax-{tag}-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let session = std::sync::Arc::new(session);
        let mut prog = Program::new(&session);
        prog.load_crate(tag, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        std::fs::remove_file(&path).unwrap();
        let defs: Vec<DefId> = fns.iter().map(|name| (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == *name).unwrap()).collect();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (prog, tcx, defs)
    }

    #[test]
    fn lowering_ahead_reuses_a_missing_foreign_function_stub() {
        isolated_test!(lowering_ahead_reuses_a_missing_foreign_function_stub);
        crate::borrowck::lazy::disable_gandalf();
        let source = r#"#![no_std]
            extern "C" { #[link_name = "relax_absent_post"] fn post(); }
            pub fn call() { unsafe { post() } }
        "#;
        let (u, ids) = unit_of("stub_ahead", source, &["call"], false);
        let post = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "post").unwrap();
        assert!(!prefront_slot(&u.front, ids[0]));
        assert_eq!(PREFRONT_WHY.with(|w| w.get()), AF_NEEDS_UNIT);
        let addr = owner::call(owner::Class::Program, || u.foreign_addr(post).unwrap());
        assert_eq!(u.missing_stubs.lock().unwrap().get("relax_absent_post"), Some(&addr));
        assert!(prefront_slot(&u.front, ids[0]), "a stubbed call can lower off the owner");
        assert_eq!(u.missing_stubs.lock().unwrap().len(), 1);
    }

    #[test]
    fn settle_record_drain_forces_one_under_contention_and_stops_on_exit() {
        isolated_test!(settle_record_drain_forces_one_under_contention_and_stops_on_exit);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("record_drain", "#![no_std]\npub fn a() {} pub fn b() {} pub fn c() {}", &["a", "b", "c"], false);
        let root = std::env::temp_dir().join(format!("relax-record-drain-{}", std::process::id()));
        let mut tail = None;
        owner::call(owner::Class::Program, || {
            let cache = crate::cache::Cache::open_in(&u, crate::cache::Mode::On, root.clone()).unwrap();
            for (i, id) in ids.into_iter().enumerate() {
                let (code, pc, relocs, used_features) = unsafe { compile_fn_with_features(&mut *u, id) }.unwrap();
                let record = cache.defer_record(&u, id, code, relocs, pc, used_features, None).unwrap();
                u.defer_cache_record(record);
                if i == 1 { assert_eq!(u.queued_record_end(&mut tail), 2); }
            }
            assert_eq!(u.queued_record_end(&mut tail), 2, "an install cannot extend an in-flight delta");
            u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
            owner::post_queued(owner::Class::Program, || {});
            assert!(owner::program_waiting());
            // A large finite budget makes the queued request the only reason to yield.
            let budget = u64::MAX - 1;
            assert!(u.record_cache_batch(budget, false, None));
            assert_eq!(u.pending_cache_base, 0, "an ordinary batch must yield before encoding");
            assert!(u.record_cache_batch(budget, true, None));
            assert_eq!(u.pending_cache_base, 1, "the forced batch must leave the next record queued");
            assert_eq!(u.pending_cache_records.len(), 2, "a completed prefix must leave the queue");
            assert_eq!(u.queued_record_end(&mut tail), 1, "same length, only one original record remains");
            assert_eq!(u.cache.as_ref().unwrap().stats.recorded, 1);
            assert!(!u.record_cache_through(u.queued_record_end(&mut tail), u64::MAX, true, None));
            assert_eq!(u.queued_record_end(&mut tail), 0);
            assert!(!u.record_cache_through(u.queued_record_end(&mut tail), u64::MAX, true, None));
            assert_eq!(u.pending_cache_records.len(), 1);
            assert_eq!(u.cache.as_ref().unwrap().stats.recorded, 2);
        });

        SPEC_UNIT.store(&mut *u, Ordering::Release);
        DRAIN_ANYWAY.store(true, Ordering::SeqCst);
        owner::begin_exit();
        drain_records_bounded();
        owner::end_exit();
        assert_eq!(u.pending_cache_records.len(), 1, "exit must leave the remaining record queued");
        drain_records_bounded();
        SPEC_UNIT.store(std::ptr::null_mut(), Ordering::Release);
        DRAIN_ANYWAY.store(false, Ordering::SeqCst);
        assert!(u.pending_cache_records.is_empty());
        assert_eq!(u.pending_cache_base, 3);
        assert_eq!(u.cache.as_ref().unwrap().stats.recorded, 3);
        assert_eq!(u.queued_record_end(&mut tail), 0, "another flush completed the captured prefix");
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stored_slots_share_canonical_names_without_queuing_ahead() {
        isolated_test!(stored_slots_share_canonical_names_without_queuing_ahead);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, _) = unit_of("stored_slots", "#![no_std] pub fn echo<T>(x: T) -> T { x } pub struct Pair(pub u32, pub u32);", &[], false);
        queue::stop_workers(std::time::Duration::from_secs(1));
        STARTUP_PHASE.store(1, Ordering::Release);
        assert!(!u.front.linked_start.load(Ordering::Relaxed));
        owner::call(owner::Class::Program, || {
            let named = |name| (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name).unwrap();
            let echo = named("echo");
            let pair = FnKey::Inst(named("Pair"), Vec::new());
            let tys = &u.tcx.tys;
            let region = tys.intern_region(crate::types::RegionKind::ReEarlyParam(0));
            let ty = tys.intern(TyKind::Ref(false, tys.i32_, region));
            let erased = tys.erase_regions(ty);
            assert_ne!(ty, erased);
            let key = FnKey::Inst(echo, vec![erased]);
            let id = u.fn_id_for_stored_link(FnKey::Inst(echo, vec![ty]));
            let ctor = u.fn_id_for_stored_link(pair.clone());
            assert!(matches!(*u.fns[ctor as usize].key(), FnKey::Glue(GLUE_CTOR, _)));
            assert_eq!(u.fn_id(pair), ctor);
            assert_eq!(u.published_slot_key(id).as_ref(), Some(&key));
            assert_eq!(u.fn_id(key.clone()), id);
            let expected = fn_name(&u, &key);
            assert_eq!(&*u.fns[id as usize].name(), expected);
            queue::retain(|_| true);
            assert_eq!(queue::counts()[0], 0);
            let other = u.fn_id(FnKey::Inst(echo, vec![tys.u32_]));
            queue::retain(|_| true);
            assert_eq!(queue::counts()[0], 1, "an ordinary startup slot queues ahead");
            assert!(std::sync::Arc::ptr_eq(u.fns[id as usize].name.as_ref().unwrap(), u.fns[other as usize].name.as_ref().unwrap()));
            let (code, pc, relocs) = unsafe { compile_fn(&mut *u, id) }.unwrap();
            u.install(id, &code, &relocs, pc, 0).unwrap();
            assert!(u.fns[id as usize].is_compiled());
            assert_eq!(&*u.fns[id as usize].name(), expected);
        });
    }

    #[test]
    fn slot_word_fast_path_respects_restore_and_rollback() {
        isolated_test!(slot_word_fast_path_respects_restore_and_rollback);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("slot_rollback", "#![no_std]\npub fn a() {} pub fn b() {}", &["a", "b"], true);
        let (a, b) = (ids[0], ids[1]);
        let up = &mut *u as *mut Unit;
        owner::call(owner::Class::Program, || unsafe {
            assert_eq!(slot_ready_fast(&u, a), None);
            let (code, pc, relocs) = compile_fn(up, a).unwrap();
            let base = u.install(a, &code, &relocs, pc.clone(), 0).unwrap();
            let patch = u.install(a, &code, &relocs, pc.clone(), 1).unwrap();
            assert_ne!(base, patch);
            assert_eq!(slot_ready_fast(&u, a), Some(patch));
            assert!(u.rollback_gen(1).contains(&a));
            assert!(u.fns[a as usize].is_compiled());
            assert_eq!(slot_ready_fast(&u, a), Some(base), "rollback publishes the previous body");
            let first = u.install(b, &code, &relocs, pc, 1).unwrap();
            assert_eq!(slot_ready_fast(&u, b), Some(first));
            u.restore_before(b, 1);
            assert!(!u.fns[b as usize].is_compiled());
            assert_eq!(slot_ready_fast(&u, b), None, "restoring an unbuilt slot publishes its stub");
        });
    }

    #[test]
    fn flight_guard_clears_inflight_on_backwork_panic() {
        isolated_test!(flight_guard_clears_inflight_on_backwork_panic);
        crate::borrowck::lazy::disable_gandalf();
        let (u, ids) = unit_of("flight_panic", "#![no_std]\npub fn f(x: u32) -> u32 { x }", &["f"], false);
        let id = ids[0];
        // A failed timeout can leave a worker using the unit until this isolated process exits.
        let u = Box::leak(u);
        let unit = u as *mut Unit as usize;
        PIPELINE.store(true, Ordering::SeqCst);
        hold_back_ends(true);
        let builder = std::thread::spawn(move || unsafe { compile_slot_on_stack_inner(unit as *mut Unit, id) });
        let timeout = std::time::Duration::from_secs(5);
        {
            let seen = BACK_END_STOPPED.0.lock().unwrap();
            let (_seen, _) = BACK_END_STOPPED.1.wait_timeout_while(seen, timeout, |_| {
                BACK_END_GATE.load(Ordering::Acquire) != 2
            }).unwrap();
            assert_eq!(BACK_END_GATE.load(Ordering::Acquire), 2, "the lazy compile never reached its back end");
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            owner::call(owner::Class::Program, || unsafe { wait_inflight(unit as *mut Unit, id) });
            tx.send(()).unwrap();
        });
        let start = std::time::Instant::now();
        while !crate::waits::of(owner::owner_tid()).is_some_and(|w| w.kind == crate::waits::Kind::Build && w.object == id as u64) {
            assert!(start.elapsed() < timeout, "the owner did not enter wait_inflight");
            std::thread::yield_now();
        }
        BACK_END_GATE.store(4, Ordering::SeqCst);
        let panic = builder.join().expect_err("the panic must escape BackWork::run");
        let message = panic.downcast_ref::<String>().map(String::as_str).or_else(|| panic.downcast_ref::<&str>().copied());
        assert_eq!(message, Some("test panic in the held back end"));
        rx.recv_timeout(timeout).expect("the panic must wake the flight waiter");
        waiter.join().unwrap();
        assert!(!u.fns[id as usize].is_inflight(Ordering::Acquire));
        assert!(!u.flights.contains_key(&id));
    }

    #[test]
    fn desktop_worker_uses_the_current_lowering_and_the_owner_gate_identity() {
        isolated_test!(desktop_worker_uses_the_current_lowering_and_the_owner_gate_identity);
        crate::borrowck::lazy::disable_gandalf();
        let source = "#![no_std]\npub fn caller(x: u32) -> u32 { callee(x) } fn callee(x: u32) -> u32 { x }";
        let (mut u, ids) = unit_of("desktop_front", source, &["caller", "callee"], true);
        u.cache_target_only = true;
        unsafe { UNIT = &mut *u; }
        let front = &u.front;
        let (caller, callee) = (ids[0], ids[1]);
        assert!(prefront_slot(front, caller));
        let raw = {
            let read = front_read("test desktop front");
            take_desktop_lowered(read.unit_of(front), caller, true, None).unwrap()
        };
        let mut digest = crate::gate::of_func(&raw);
        assert!(matches!(&digest.own, crate::gate::Dg::Taken(b) if b.slots.contains(&callee)));
        let root = std::env::temp_dir().join(format!("relax-desktop-gate-{}", std::process::id()));
        let mut cache = crate::cache::tests::open_test_cache(&u, &root);
        let expected = crate::gate::Resolver::new(&u, &mut cache).resolve(&digest.own).unwrap();
        let gate = crate::cache::tests::open_test_cache(&u, &root).target_gate(&u);
        gate.prepare(&u, std::sync::Arc::get_mut(&mut digest).unwrap(), &mut Default::default());
        assert!(matches!(digest.own, crate::gate::Dg::Resolved(x) if x == expected));
        assert!(prefront_slot(front, callee));
        u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst);
        let read = front_read("test retired desktop front");
        assert!(take_desktop_lowered(read.unit_of(front), callee, false, Some(&gate)).is_none());
        drop(read);
        drop(cache);
        if root.exists() { std::fs::remove_dir_all(root).unwrap(); }
    }

    #[test]
    fn desktop_worker_requires_the_published_closure_parent() {
        isolated_test!(desktop_worker_requires_the_published_closure_parent);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("desktop_closure", "#![no_std] pub fn body() { let _ = || 7; }", &["body"], false);
        u.cache_target_only = true;
        let parent = ids[0];
        let FnKey::Inst(def, _) = *u.fns[parent as usize].key() else { unreachable!() };
        let file = u.prog.def(def).file;
        let expr = crate::program::closure_exprs(&u.prog, def)[0];
        let slot = u.fn_id(FnKey::Closure(file, expr, parent));
        let root = std::env::temp_dir().join(format!("relax-desktop-parent-{}", std::process::id()));
        let gate = crate::cache::tests::open_test_cache(&u, &root).target_gate(&u);
        let front = u.front.clone();
        let parents = front.desktop_parents.get_or_init(Default::default);
        assert!(prefront_slot(&front, slot));
        let (_, checked) = parents.get(&parent).unwrap();
        owner::call(owner::Class::Program, || u.put_body(parent, std::sync::Arc::new((*checked).clone())));
        let take = || {
            let read = front_read("test desktop closure");
            take_desktop_lowered(read.unit_of(&front), slot, false, Some(&gate))
        };
        assert!(take().is_none());
        assert!(prefront_slot(&front, slot));
        assert!(take().is_some());
        if root.exists() { std::fs::remove_dir_all(root).unwrap(); }
    }

    #[test]
    fn lower_ahead_digest_matches_owner_take() {
        isolated_test!(lower_ahead_digest_matches_owner_take);
        crate::borrowck::lazy::disable_gandalf();
        let source = "#![no_std]\npub fn caller(x: u32) -> u32 { callee(x) } fn callee(x: u32) -> u32 { x } pub fn covered(x: u32) -> u32 { x }";
        let (mut u, ids) = unit_of("ahead_digest", source, &["caller", "covered"], false);
        let (caller, covered) = (ids[0], ids[1]);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };
        let front = u.front.clone();
        assert!(prefront_slot(&front, caller));
        {
            let lowered = front.lowered.lock().unwrap();
            let Some(LoweredState::Ready(l)) = lowered.get(&caller) else { panic!("missing caller lowering") };
            assert!(l.func.digest.as_ref().unwrap().slots.contains(&u32::MAX), "the new callee must have a temporary ID");
        }
        let func = owner::call(owner::Class::Program, || take_lowered_ahead(&mut u, caller)).unwrap();
        let digest = func.digest.as_ref().unwrap();
        assert!(digest.slots.iter().all(|&id| (id as usize) < u.fns.len()));
        assert_eq!(digest, &crate::gate::take(&func), "the entire digest follows the resolved callee");
        let check = |f: &relax_backend::rir::Func, expected| {
            assert_eq!(f.digest.as_ref(), Some(&expected));
            let d = crate::gate::of_func(f);
            assert!(matches!(d.own, crate::gate::Dg::Taken(_)));
            assert!(d.ctx.iter().all(|(_, d, _)| !matches!(d, crate::gate::Dg::Unknown)));
        };
        crate::coverage::enable();
        assert!(prefront_slot(&front, covered));
        owner::call(owner::Class::Program, || unsafe {
            let mut reference = {
                let lowered = front.lowered.lock().unwrap();
                let Some(LoweredState::Ready(l)) = lowered.get(&covered) else { panic!("missing coverage lowering") };
                assert!(l.func.digest.is_none(), "coverage probes must precede hashing");
                l.func.clone()
            };
            crate::coverage::instrument(up, covered, &mut reference);
            assert!(reference.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, relax_backend::rir::Inst::Coverage { .. })));
            let (prep, _) = prepare_rir_from(up, covered, false, None, RirMode::Baseline).unwrap();
            check(&prep.func, crate::gate::take(&reference));

            #[cfg(not(windows))]
            {
                let krate = u.core_crate;
                crate::sandbox::add_sandboxed_crate(up, krate).unwrap();
                crate::sandbox::add_wrapper_crate(&u, krate);
                let mut reference = func.clone();
                crate::sandbox::redirect_wrapper(up, &mut reference);
                let redirected = crate::gate::take(&reference);
                assert_ne!(Some(&redirected), func.digest.as_ref(), "the wrapper must redirect a real call");
                let (prep, _) = prepare_rir_from(up, caller, false, Some(func), RirMode::Baseline).unwrap();
                check(&prep.func, redirected);
            }
        });
    }

    #[test]
    fn selective_baseline_lowering_upgrades_cold_large_fn() {
        isolated_test!(selective_baseline_lowering_upgrades_cold_large_fn);
        crate::borrowck::lazy::disable_gandalf();
        let source = format!("#![no_std]\npub fn large(out: &mut u32) {{ let mut x = *out; {} *out = x; }}", "x = x ^ 1; ".repeat(21));
        let (mut u, ids) = unit_of("cold_large", &source, &["large"], false);
        let id = ids[0];
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };
        let baseline = owner::call(owner::Class::Program, || unsafe {
            assert!(!marked_hot(&u, id) && !inline_source_wanted(&u, id, false));
            build_rir_mode(up, id, RirMode::Baseline).unwrap();
            let (code, pc, relocs) = compile_fn(up, id).unwrap();
            let at = u.install(id, &code, &relocs, pc, 0).unwrap();
            let f = &u.fns[id as usize];
            assert!(f.meta().rir.as_ref().unwrap().baseline);
            assert!(f.meta().lowering.is_none(), "cold baseline retained its lowering");
            at
        });
        assert!(unsafe { compile_tier1(up, id) }, "O3 must rebuild a large baseline with no saved lowering");
        let f = &u.fns[id as usize];
        assert!(f.is_o3(Ordering::Acquire));
        assert_ne!(baseline, f.code);
        for at in [baseline, f.code] {
            let mut out = 42u32;
            unsafe { call_jit(up, at, &mut out as *mut u32 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            assert_eq!(out, 43);
        }
    }

    /// A unit's stubs name it: a lazy call reaching another unit's function from this unit's
    /// stack (a child domain's callback or thread-local destructor on a host thread) builds the
    /// slot in the function's own unit, never in the unit the calling thread entered.
    #[test]
    fn a_lazy_stub_builds_its_own_units_slot() {
        isolated_test!(a_lazy_stub_builds_its_own_units_slot);
        crate::borrowck::lazy::disable_gandalf();
        let (mut program, ids) = unit_of("stub_program", "#![no_std]\npub fn set(out: &mut u32) { *out = 5; }\n", &["set"], false);
        let main = &mut *program as *mut Unit;
        // SAFETY: this isolated test owns both units throughout.
        unsafe { UNIT = main };
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let (prog, tcx, defs) = program_of("stub_child", "#![no_std]\npub fn set(out: &mut u32) { *out = 7; }\n", &["set"], session);
        let child = Unit::new_aux(prog, tcx, 0);
        let id = owner::call(owner::Class::Program, || child.fn_id(FnKey::Inst(defs[0], Vec::new())));
        assert_eq!(id, ids[0], "both units number the function alike");
        let mut out = 0u32;
        // SAFETY: as above; the child's thunk is its function's permanent address.
        unsafe { call_jit_in(main, program.syms.dom0(), child.slots.thunk(id), &mut out as *mut u32 as u64) }
            .unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out, 7, "the program unit's slot ran in place of the child's");
        assert!(child.fns[id as usize].is_compiled());
        assert!(!program.fns[id as usize].is_compiled(), "the child's call built the program unit's slot");
        // SAFETY: as above.
        unsafe { UNIT = std::ptr::null_mut() };
    }

    // The test crate is the unit's core crate. A field accessor keeps the actual
    // slot call in the input, unlike a slice operation lowered as an intrinsic.
    const BASE_INLINE_SRC: &str = "#![no_std]\npub struct Slice { n: usize }\npub fn caller(x: &Slice) -> usize { len(x) ^ 3 }\npub fn len(x: &Slice) -> usize { x.n }\n";

    #[test]
    fn baseline_leaf_inlines_core_len_without_upgrading_to_normal() {
        isolated_test!(baseline_leaf_inlines_core_len_without_upgrading_to_normal);
        crate::borrowck::lazy::disable_gandalf();
        for (opt, normal) in [(&[][..], false), (&["-basenoinl"][..], true)] {
            let (mut u, ids) = unit_of_opt("base_len", BASE_INLINE_SRC, &["caller", "len"], false, opt);
            let (caller, callee) = (ids[0], ids[1]);
            let up = &mut *u as *mut Unit;
            unsafe { UNIT = up };
            owner::call(owner::Class::Program, || unsafe {
                assert!(base_leaf_wanted(&u, callee));
                build_rir_mode(up, caller, RirMode::Baseline).unwrap();
                assert!(u.fns[caller as usize].meta().rir.as_ref().unwrap().baseline);
                assert_eq!(u.direct_inlined_deps(caller), [callee]);
                let e = &u.fns[callee as usize];
                if normal {
                    assert!(e.meta().rir.as_ref().is_some_and(|r| !r.baseline), "legacy baseline uses normal RIR");
                } else {
                    assert!(e.meta().rir.is_none() && e.meta().lowering.is_none(), "a raw leaf must not publish a slot build");
                    let prepare = || prepare_rir_from(up, caller, false, None, RirMode::Baseline).unwrap().0.callees.remove(0).1;
                    let raw = prepare();
                    assert!(std::sync::Arc::ptr_eq(&raw, &prepare()), "same revision reuses the lowering");
                    u.reload_rir = Some(Default::default());
                    assert!(!std::sync::Arc::ptr_eq(&raw, &prepare()), "staging bypasses the cache");
                    u.reload_rir = None;
                    bump_patch_epoch();
                    let next = prepare();
                    assert!(!std::sync::Arc::ptr_eq(&raw, &next), "a patch invalidates the lowering");
                    u.tcx.collect_epoch.fetch_add(1, Ordering::SeqCst);
                    assert!(!std::sync::Arc::ptr_eq(&next, &prepare()), "a new collect invalidates the lowering");
                    u.front.retire_memos();
                    assert!(u.front.leaf_lowerings.lock().unwrap().is_empty());
                    assert_eq!(u.front.leaf_lowering_bytes.load(Ordering::Relaxed), 0);
                }
            });
        }
    }

    #[test]
    fn baseline_leaf_inlines_vec_as_ptr_slice_len_and_option_is_some() {
        isolated_test!(baseline_leaf_inlines_vec_as_ptr_slice_len_and_option_is_some);
        crate::borrowck::lazy::disable_gandalf();
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let path = std::env::temp_dir().join(format!("relax-leaf-accessors-{}.rs", std::process::id()));
        std::fs::write(&path, "pub fn ptr(v: &Vec<u8>) -> *const u8 { v.as_ptr() }
            pub fn length(s: &[u8]) -> usize { <[u8]>::len(s) }
            pub fn some(x: &Option<u32>) -> bool { x.is_some() }").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let (prog, core, krate) = crate::load_with_std(&session, path.to_str().unwrap(), "accessors", false).unwrap();
        std::fs::remove_file(path).unwrap();
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, core);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };
        owner::call(owner::Class::Program, || unsafe {
            for caller in ["ptr", "length", "some"] {
                let def = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == caller).unwrap();
                let id = u.fn_id(FnKey::Inst(def, Vec::new()));
                let raw = source_rir(up, id).unwrap();
                raw.verify().unwrap();
                assert!(!raw.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, relax_backend::rir::Inst::Call(..))), "{caller}: {}", raw.dump());
                build_rir_mode(up, id, RirMode::Baseline).unwrap();
                let f = u.fns[id as usize].meta().rir.as_ref().unwrap();
                assert!(f.inl_slots.is_empty(), "{caller}: accessor needed inline slots {:?}", f.inl_slots);
                assert!(!f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, relax_backend::rir::Inst::Call(..))), "{caller}: {}", f.dump());
            }
        });
    }

    #[test]
    fn baseline_leaf_cache_order_independent_across_o2_and_o3() {
        isolated_test!(baseline_leaf_cache_order_independent_across_o2_and_o3);
        crate::borrowck::lazy::disable_gandalf();
        let mut reference = None;
        for tier in ["cold", "baseline", "O1", "O2", "O3"] {
            let (mut u, ids) = unit_of("leaf_order", BASE_INLINE_SRC, &["caller", "len"], false);
            let (caller, callee) = (ids[0], ids[1]);
            let up = &mut *u as *mut Unit;
            unsafe { UNIT = up };
            if tier != "cold" {
                owner::call(owner::Class::Program, || unsafe {
                    let _o2 = O2Scope::set(tier == "O2");
                    u.fns[callee as usize].set_hot_hint(tier == "O2", Ordering::Relaxed);
                    build_rir_mode(up, callee, if tier == "baseline" { RirMode::Baseline } else { RirMode::Normal }).unwrap();
                    let rir = u.fns[callee as usize].meta().rir.as_ref().unwrap();
                    assert_eq!(rir.baseline, tier == "baseline");
                    assert_eq!(rir.full, tier == "O2");
                    let (code, pc, relocs) = compile_fn(up, callee).unwrap();
                    u.install(callee, &code, &relocs, pc, 0).unwrap();
                });
                if tier == "O3" {
                    assert!(unsafe { compile_tier1(up, callee) });
                    assert!(u.fns[callee as usize].is_o3(Ordering::Acquire));
                }
            }
            let result = owner::call(owner::Class::Program, || unsafe {
                build_rir_mode(up, caller, RirMode::Baseline).unwrap();
                assert_eq!(u.direct_inlined_deps(caller), [callee], "{tier} must inline len");
                let rir = u.fns[caller as usize].meta().rir.as_ref().unwrap().dump();
                let (code, _, _) = compile_fn(up, caller).unwrap();
                (rir, code)
            });
            assert_eq!(reference.get_or_insert_with(|| result.clone()), &result, "caller -> len changed at {tier}");
        }
    }

    #[test]
    fn hot_hint_does_not_propagate_transitively_from_non_marked_o2() {
        isolated_test!(hot_hint_does_not_propagate_transitively_from_non_marked_o2);
        crate::borrowck::lazy::disable_gandalf();
        let source = "#![no_std] #[relax(O2)] pub fn root(x: u32) -> u32 { if x == 0 { cold(x) } else { mid(x) } }
            #[cold] fn cold(x: u32) -> u32 { x } fn mid(x: u32) -> u32 { leaf(x) } fn leaf(x: u32) -> u32 { x }";
        let (mut u, ids) = unit_of("hint", source, &["root", "cold", "mid", "leaf"], false);
        let up = &mut *u as *mut Unit;
        unsafe { UNIT = up };
        owner::call(owner::Class::Program, || unsafe {
            let _o2 = O2Scope::set(true);
            let hinted = |i: usize| (&*up).fns[ids[i] as usize].is_hot_hint(Ordering::Relaxed);
            let (root, _) = prepare_rir_from(up, ids[0], false, None, RirMode::Normal).unwrap();
            assert!(root.func.full && hinted(2), "the explicit mark hints its warm callee");
            assert!(!hinted(1), "the cold branch must not receive a hint");
            let (mid, _) = prepare_rir_from(up, ids[2], false, None, RirMode::Normal).unwrap();
            assert!(mid.func.full && !hinted(3), "an inherited hint must stop after one hop");
        });
    }

    #[test]
    fn concurrent_lazy_compile_waits_off_owner_without_owner_stampede() {
        isolated_test!(concurrent_lazy_compile_waits_off_owner_without_owner_stampede);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = unit_of("claim", "#![no_std] pub fn leaf(x: u32) -> u32 { x }", &["leaf"], false);
        let unit = &mut *u as *mut Unit as usize;
        let id = ids[0];
        unsafe { UNIT = unit as *mut Unit };
        PIPELINE.store(true, Ordering::SeqCst);
        CODE_CACHE_EMPTY.store(true, Ordering::SeqCst);
        // Keep the first front queued until every other caller has joined its claim.
        let (release, held) = std::sync::mpsc::channel();
        owner::post_queued(owner::Class::Program, move || { let _ = held.recv(); });
        let (tx, rx) = std::sync::mpsc::channel();
        let workers: Vec<_> = (0..16).map(|_| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                tx.send(me()).unwrap();
                unsafe { compile_slot_on_stack_inner(unit as *mut Unit, id) }
            })
        }).collect();
        drop(tx);
        let tids: Vec<_> = (0..16).map(|_| rx.recv().unwrap()).collect();
        let start = std::time::Instant::now();
        while tids.iter().filter(|&&t| crate::waits::of(t).is_some_and(|w| w.kind == crate::waits::Kind::Build && w.object == id as u64)).count() != 15 {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "cold callers did not join the claim");
            std::thread::yield_now();
        }
        assert!(!u.fns[id as usize].is_inflight(Ordering::Acquire));
        release.send(()).unwrap();
        let codes: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        let installed = u.fns[id as usize].code;
        let published = unsafe { slot_ready_fast(&u, id) }.expect("the claim must publish an entry");
        // install_compiled returns the body to its builder. With tier counters
        // enabled the published slot points at its counting stub for later calls.
        assert!(codes.contains(&installed), "the builder received the installed body");
        assert_eq!(codes.iter().filter(|&&a| a == published).count(), if published == installed { 16 } else { 15 }, "all waiters received the published slot");
        assert!((1..=2).contains(&LAZY_FRONT_REQUESTS.load(Ordering::Relaxed)));
    }

    /// With +basenoinl_all the caller takes no inline inputs, even if its callee was built
    /// (at normal RIR) before it: the disk cache's TIER_BASE records are a function of the source.
    #[test]
    fn baseline_skip_inline_cache_order_independent() {
        isolated_test!(baseline_skip_inline_cache_order_independent);
        crate::borrowck::lazy::disable_gandalf();
        let run = |callee_first: bool| {
            let (mut u, ids) = unit_of_opt("base_order", BASE_INLINE_SRC, &["caller", "len"], false, &["+basenoinl_all"]);
            let (caller, callee) = (ids[0], ids[1]);
            let up = &mut *u as *mut Unit;
            unsafe { UNIT = up };
            let out = owner::call(owner::Class::Program, || unsafe {
                if callee_first {
                    build_rir_mode(up, callee, RirMode::Normal).unwrap();
                    assert!((&*up).fns[callee as usize].meta().rir.as_ref().is_some_and(|r| !r.baseline), "the callee must have normal RIR first");
                } else {
                    assert!((&*up).fns[callee as usize].meta().rir.is_none());
                }
                let (prep, _) = prepare_rir_from(up, caller, false, None, RirMode::Baseline).unwrap();
                assert!(prep.func.baseline && !prep.cfg.inline, "callee_first={callee_first}: a baseline preparation with inlining on");
                assert!(prep.callees.is_empty() && prep.deferred.is_empty(), "callee_first={callee_first}: a baseline preparation took inline candidates");
                build_rir_mode(up, caller, RirMode::Baseline).unwrap();
                let u = &*up;
                let rir = u.fns[caller as usize].meta().rir.as_ref().unwrap();
                assert!(rir.baseline);
                assert!(u.direct_inlined_deps(caller).is_empty(), "callee_first={callee_first}: a baseline build inlined a callee");
                let rir = rir.dump();
                let (code, _, _) = compile_fn(up, caller).unwrap();
                (rir, code)
            });
            drop(u);
            out
        };
        let (cold_rir, cold_code) = run(false);
        let (warm_rir, warm_code) = run(true);
        assert_eq!(cold_rir, warm_rir, "the baseline RIR depends on the callee's build order");
        assert_eq!(cold_code, warm_code, "the baseline code depends on the callee's build order");
    }

    /// A live session's unit whose slot `a` was built as a build records it: its optimised RIR
    /// inlined `b`, kept calls to `c` (answering that it cannot unwind) and to `e` (answering that
    /// it may), and read `d`'s body for a nocapture answer. `mid` and `host` are untouched.
    /// Slots: [a, b, c, d, e, mid, host].
    pub(crate) fn dep_fixture() -> (Box<Unit>, [u32; 7]) {
        let source = "#![no_std]\npub fn a() {}\npub fn b() {}\npub fn c() {}\npub fn d() {}\npub fn e() {}\npub fn mid() {}\npub fn host() {}\n";
        let (mut u, ids) = unit_of("dep_graph", source, &["a", "b", "c", "d", "e", "mid", "host"], true);
        let ids: [u32; 7] = ids.try_into().unwrap();
        let [a, b, c, d, e, ..] = ids;
        let up = &mut *u as *mut Unit;
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let mut func = relax_backend::rir::Func::new("a".into(), 0);
            func.nounwind_inputs = vec![(c, true), (e, false)];
            store_rir(up, a, func, vec![(b, 0)], 0, RIR_OWN);
            note_fact_reads(&mut *up, a, vec![d]);
        });
        (u, ids)
    }

    #[test]
    fn deferred_copy_queries_and_mutations_see_raw_edges() {
        isolated_test!(deferred_copy_queries_and_mutations_see_raw_edges);
        let (mut u, [a, _, c, d, _, mid, host]) = dep_fixture();
        owner::call(owner::Class::Program, || {
            let _slots = crate::zone_alloc::slots();
            u.defer_copy(c.into(), c);
            assert!(!u.has_copies(c));
            u.defer_copy(c.into(), host);
            u.defer_copy(c.into(), mid);
            u.defer_copy(c.into(), host);
            assert!(u.has_copies(c) && !u.has_copies(d));
            u.retain_copies(c, |&h| h != host);
            assert_eq!(u.copies_of(c).as_ref(), [mid]);
            u.defer_copy(c.into(), a);
            u.defer_copy(d.into(), host);
            assert!(u.has_copies(d));
            assert_eq!(u.take_copies(c), [a, mid]);
            assert!(!u.has_copies(c));
            u.retain_copies(d, |_| false);
            assert!(!u.has_copies(d) && u.take_copies(d).is_empty());
        });
    }

    /// A body inlined is a copy and is on the callee's copy record; an answer read from a callee
    /// (it cannot unwind; it keeps no pointer) is on its own list and on no copy record. A
    /// caller of thousands of callees that cannot unwind had been on every one's copy record and
    /// in every code body's inlined list. (That an edit of such a callee still builds the caller
    /// again: reload::stored::tests.)
    #[test]
    fn dep_graph_separates_inlined_from_nounwind_and_nocapture() {
        isolated_test!(dep_graph_separates_inlined_from_nounwind_and_nocapture);
        let (mut u, [a, b, c, d, e, mid, host]) = dep_fixture();
        assert_eq!(u.direct_inlined_deps(a), [b], "only the body it inlined");
        assert_eq!(u.direct_nounwind_deps(a), [Callee::from_slot(c)], "only the callee that answered it cannot unwind");
        assert_eq!(u.summary_deps().nounwind[&a], [Callee::from_slot(c)]);
        assert_eq!(u.direct_nocapture_deps(a), [Callee::from_slot(d)]);
        assert_eq!(u.summary_deps().nocapture[&a], [Callee::from_slot(d)]);
        assert_eq!(u.direct_summary_deps_callees(a).collect::<Vec<_>>(), [c, d].map(Callee::from_slot));
        assert_eq!(u.copies_of(b).as_ref(), [a], "the inlined body's copy record names its host");
        for (x, what) in [(c, "a nounwind callee"), (d, "a nocapture callee"), (e, "a callee that may unwind")] {
            assert!(!u.copies_of(x).contains(&a) && !u.copy_hosts_of(x).contains(&a), "{what} holds no copy record of its caller");
        }
        // (the disk cache's certificate still reads every kind from body_deps)
        let deps = u.body_deps.get(&a).cloned().unwrap_or_default();
        assert!([b, c, d].iter().all(|x| deps.contains(x)) && !deps.contains(&e), "{deps:?}");
        // each list is sorted, holds a slot once, and never the caller itself
        u.fact_deps.record_inlined(host, [e, b, host, e, a]);
        u.fact_deps.record_inlined(host, [c, b]);
        assert_eq!(u.fact_deps.inlined_of(host), [a, b, c, e]);
        assert!(u.fact_deps.inlined_of(mid).is_empty() && u.direct_nounwind_deps(mid).is_empty() && u.direct_nocapture_deps(mid).is_empty());
        // a copy record stays sorted whatever order its hosts come in, each once
        crate::owner::call(crate::owner::Class::Program, || {
            for h in [host, mid, a, host, e] {
                note_inlined_copy(&mut u, b, h);
            }
        });
        let mut sorted = vec![a, e, mid, host];
        sorted.sort_unstable();
        assert_eq!(u.copies_of(b).as_ref(), sorted);
        // linked code's answers come back without a copy record; its files only in a live session
        let file = DepGraph::file_path_hash("src/lib.rs");
        assert_eq!(file, DepGraph::file_path_hash("src/lib.rs"));
        assert_ne!(file, DepGraph::file_path_hash("src/main.rs"));
        u.restore_linked_summary_deps(host, &[mid, c], &[d], &[file]);
        assert_eq!((u.direct_nounwind_deps(host), u.direct_nocapture_deps(host)), (&[c, mid].map(Callee::from_slot)[..], &[Callee::from_slot(d)][..]));
        assert_eq!(u.fact_deps.summary_hosts_for_file(file), [host]);
        assert!(u.copies_of(mid).is_empty() && u.copies_of(c).is_empty(), "a restore touches no copy record");
        let (i, n, k, f) = u.fact_deps.mem_bytes(u.summary_deps());
        assert!(i > 0 && n > 0 && k > 0 && f > 0);
        // the bodies behind a callee summary are a list of their own, counted with nocapture's
        u.fact_deps.record_ip_summary(mid, [e, c, mid, e]);
        assert_eq!(u.fact_deps.ip_summary_of(mid), [c, e]);
        assert!(u.fact_deps.ip_summary_of(host).is_empty());
        assert_eq!(u.direct_summary_deps_callees(mid).collect::<Vec<_>>(), [c, e].map(Callee::from_slot));
        assert!(u.fact_deps.mem_bytes(u.summary_deps()).2 > k);
        drop(u);
    }

    /// A summary whose range fits a byte pair is one word; a wider range (a `char`'s) goes to the
    /// side map and comes back whole; a slot's summary goes with its RIR (`invalidate`), all of
    /// them and their inputs with a live patch (`clear_all`).
    #[test]
    fn ip_summary_table_inline_and_wide_range_and_invalidation() {
        use relax_backend::rir::*;
        let t = IpSummaryTable::new();
        let wides = |t: &IpSummaryTable| t.wide_ranges.read().unwrap().len();
        assert_eq!((t.get(0), t.get(70_000)), (None, None), "an empty table allocates and answers nothing");
        assert!(t.segs.read().unwrap().is_empty());
        let flag = IpSummary { flags: IP_VALID | IP_PURE | IP_READONLY | IP_NOUNWIND | IP_WILLRETURN | IP_SPECULATABLE | IP_NONNULL_RET, nocapture_mask: 0x8000_0005, ..IpSummary::UNKNOWN };
        let boolean = IpSummary { flags: IP_VALID | IP_READONLY | IP_HAS_RANGE, ret_bytes: 1, ret_lo: 0, ret_hi: 1, ..IpSummary::UNKNOWN };
        let byte = IpSummary { flags: IP_VALID | IP_HAS_RANGE, ret_bytes: 8, ret_lo: 255, ret_hi: 255, ..IpSummary::UNKNOWN };
        let ch = IpSummary { flags: IP_VALID | IP_NOUNWIND | IP_HAS_RANGE, ret_bytes: 4, nocapture_mask: 1, ret_lo: 0, ret_hi: 0x10FFFF, ..IpSummary::UNKNOWN };
        let big = IpSummary { flags: IP_VALID | IP_HAS_RANGE, ret_bytes: 8, ret_lo: 1, ret_hi: u64::MAX, ..IpSummary::UNKNOWN };
        // (slots in three segments, the last one far from the others)
        t.set(3, flag);
        t.set(4, boolean);
        t.set(4095, byte);
        assert_eq!(wides(&t), 0, "flags and byte-sized ranges are in the word alone");
        t.set(4096, ch);
        t.set(70_000, big);
        assert_eq!(wides(&t), 2);
        assert_eq!((t.get(3), t.get(4), t.get(4095), t.get(4096), t.get(70_000)), (Some(flag), Some(boolean), Some(byte), Some(ch), Some(big)));
        assert_eq!((t.get(5), t.get(8192), t.get(u32::MAX)), (None, None, None), "a neighbour, an unallocated segment, a slot past every segment");
        assert_eq!(t.segs.read().unwrap().iter().filter(|x| x.is_some()).count(), 3, "only the segments written to exist");
        // a slot's new summary replaces the old one, its wide range too
        t.set(4096, boolean);
        assert_eq!((t.get(4096), wides(&t)), (Some(boolean), 1));
        t.set(4096, ch);
        // a summary that is not valid is none
        t.set(3, IpSummary::UNKNOWN);
        assert_eq!(t.get(3), None);
        t.set(3, flag);
        // what each summary stood on, and a caller's dependencies through them
        t.note_inputs(3, &[9, 4, 3, 9]);
        t.note_inputs(4, &[70_000]);
        t.note_inputs(70_000, &[3]);
        assert_eq!(t.closure([3]), [3, 4, 9, 70_000], "through a cycle, each slot once, sorted");
        assert_eq!(t.closure([9, 4096]), [9, 4096]);
        assert!(t.closure([]).is_empty());
        // one slot's RIR is replaced: its summary goes, the others and the inputs stay
        t.invalidate(4096);
        t.invalidate(4);
        t.invalidate(123_456);
        assert_eq!((t.get(4096), t.get(4), wides(&t)), (None, None, 1));
        assert_eq!((t.get(3), t.get(70_000)), (Some(flag), Some(big)));
        assert_eq!(t.closure([3]), [3, 4, 9, 70_000], "a caller that read the old summary still depends on what it stood on");
        // a live patch: nothing is left
        let before = t.generation();
        t.clear_all();
        assert_eq!(t.generation(), before + 1, "a collection that began before the patch can tell");
        assert_eq!((t.get(3), t.get(4095), t.get(70_000), wides(&t)), (None, None, None, 0));
        assert_eq!(t.closure([3]), [3]);
        t.set(4, ch);
        assert_eq!(t.get(4), Some(ch), "the table takes summaries again");
    }
}
