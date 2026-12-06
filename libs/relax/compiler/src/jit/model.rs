//! The unit's core types: function keys and slots, runtime tables, the unit and its statistics.

use super::*;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum FnKey {
    Shim(ShimInstance),
    Inst(DefId, Vec<TyId>),
    /// (file, closure expr, parent fn slot)
    Closure(u32, u32, u32),
    /// compiler-generated helper for a type: (kind, type); GLUE_DROP = drop in place. A u32, as
    /// a variant index is: a constructor's kind is GLUE_CTOR + its variant index
    Glue(u32, TyId),
    /// the sandboxed twin of a slot (sandbox.rs): the same RIR compiled with every memory
    /// access confined to the calling module's arena, calls and fn values redirected to twins
    Sandbox(u32),
    /// SPEC-V: the unverified-mode twin of a slot: the same body built as unverified code (baseline,
    /// no `noalias`, its own aliasing-prone calls going to twins too). Unverified code calls it
    /// instead of the slot when it passes `&mut` next to another pointer-holding argument, so a
    /// call that breaks the borrow rules never runs code compiled under the `noalias` assumption.
    Plain(u32),
    /// the constant-evaluation twin of a slot (ctfe_twin.rs): its body as lowered, counting
    /// rustc's const-eval steps, its calls going to twins; baseline only, never cached, inlined
    /// or tiered up
    Ctfe(u32),
}

/// Round 23: the erased nightly Instance identity survives slot interning and caching.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ShimInstance {
    pub kind: ShimKind,
    pub args: Vec<TyId>,
}

pub const GLUE_DROP: u32 = 0;

/// A canonical drop plan's index in `Unit::drop_plans` (lower/drop_plan.rs). Process-local: never
/// written to the disk cache or the startup image (they write the plan's structure).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct DropPlanId(pub u32);

/// Bit 31 marks a canonical drop plan's glue slot: `FnKey::Glue(GLUE_DROP_PLAN_BASE | plan, ())`
/// (lower/drop_plan.rs). A constructor's kind (GLUE_CTOR + a variant index below 2^30) never has it.
pub const GLUE_DROP_PLAN_BASE: u32 = 0x8000_0000;

/// Whether glue kind `kind` is a canonical drop plan's.
#[inline]
pub const fn is_drop_plan_glue(kind: u32) -> bool {
    kind & GLUE_DROP_PLAN_BASE != 0
}

/// Whether glue kind `kind` drops in place: a type's own drop glue or a canonical drop plan's.
#[inline]
pub const fn is_drop_glue(kind: u32) -> bool {
    kind == GLUE_DROP || is_drop_plan_glue(kind)
}

/// The plan a drop plan glue kind names.
#[inline]
pub const fn drop_plan_id(kind: u32) -> DropPlanId {
    DropPlanId(kind & !GLUE_DROP_PLAN_BASE)
}

/// The glue kind of plan `id`.
#[inline]
pub const fn drop_plan_glue(id: DropPlanId) -> u32 {
    GLUE_DROP_PLAN_BASE | id.0
}

pub const GLUE_CLONE: u32 = 4;

/// `dyn Fn` entry for a callable without state (fn item, fn pointer, capture-free closure):
/// `fn(env, args..) -> R` forwarding to it

/// a #[track_caller] fn as a value: forwards with its definition site as the location

/// a tuple-struct / tuple-variant constructor used as a fn value: GLUE_CTOR + variant index,
/// for the constructor's fn pointer type `fn(fields..) -> Adt`
pub const GLUE_CTOR: u32 = 16;

/// a slot of the startup image whose identity is still encoded (cache/image.rs, `name_slot`), or
/// whose key did not decode: never built
pub const GLUE_UNNAMED: u32 = 15;

/// SPEC-V: a body's standing with the borrow checker.
pub(crate) enum Verdict {
    Clean,
    /// rejected (the checker's errors)
    Failed(Vec<crate::borrowck::event::GandalfEvent>),
    /// not checked yet
    Pending,
    /// the checker ended without a verdict (it does not cover this body): never verified
    Unverifiable(String),
}

/// Uninstalled speculative code; boxed so slots without it only retain one pointer.
#[derive(Clone)]
pub struct SpecCode {
    pub code: Vec<u8>,
    pub map: Vec<(u32, u64)>,
    pub relocs: Vec<relax_backend::rir::RelocAt>,
    /// Whether the disk cache records it: false for code that came from the cache.
    pub record: bool,
    /// code from the cache: the digests its entry recorded (gate.rs)
    pub(crate) digest: Option<std::sync::Arc<crate::gate::CodeDigest>>,
    /// built here from baseline RIR
    pub(crate) baseline: bool,
    /// run-ahead O3's first code: its cache record, made as it was built and written only once a
    /// call installs it (code nobody ran gets no entry: a later launch would take it for code
    /// that ran)
    pub(crate) held: Option<std::sync::Arc<crate::cache::PendingRecord>>,
    /// code run-ahead O3 linked from the disk cache: what its link has yet to do
    pub(crate) deferred: Option<Box<LinkedAhead>>,
}

/// What a cache lookup says besides the code (cache.rs `last_*`), kept with code linked ahead of
/// any call until its first call installs it: that install then does what a call's own lookup
/// does. Done at the link, a slot nobody called took O3 code's part in the tiering (cached_tier1:
/// the O3 code that kept calls to it was built again as if it were hot).
#[derive(Clone)]
pub(crate) struct LinkedAhead {
    pub(super) callees: Vec<u32>,
    /// O3 code: the slots it inlined and the callees its build kept as calls
    pub(crate) tier1: Option<(Vec<u32>, Vec<u32>)>,
    pub(super) o2: bool,
    pub(super) provisional: Option<u8>,
}

impl SpecCode {
    pub(super) fn new(code: &[u8], map: &[(u32, u64)], relocs: &[relax_backend::rir::RelocAt], record: bool) -> Box<Self> {
        crate::zone_alloc::slots_with(|| Box::new(Self {
            code: code.to_vec(), map: map.to_vec(), relocs: relocs.to_vec(), record, digest: None, baseline: false, held: None, deferred: None,
        }))
    }
}

/// Unit-lifetime state needed only by slots with replaced code or inlining callers.
#[derive(Default)]
pub struct SlotHistory {
    /// previous code versions (for rollback), newest last
    pub prev: Vec<(u64, u32, PcMap, u32)>,
    /// code replaced by O3 code, an invalidation or a restore (frames may still run in it): for
    /// pc lookups, with the patch group that made it (the landing check's `made`)
    pub retired: Vec<(u64, u32, PcMap, u32)>,
    /// slots that inlined this function (recompiled when it is patched)
    pub inlined_into: Vec<u32>,
    /// a live session: the slots whose copy version code that reads this slot's patch flag also
    /// reads (sorted; `note_guard_reads`): they move when the flag is set (`set_patched`)
    pub copy_hosts: Vec<u32>,
}

impl FnEntry {
    /// The slots this body's RIR references (placement census).
    pub(crate) fn rir_refs(&self) -> &[u32] {
        &self.rir_refs
    }
}

pub struct Rt {
    pub fmt_str: u64,
    pub fmt_int: u64,
    pub fmt_float: u64,
    pub fmt_print: u64,
    pub panic_site: u64,
    pub panic_bounds: u64,
    pub str_eq: u64,
    pub fmod: u64,
    pub fmodf: u64,
    /// `panic_impl(msg, msg_len, file, file_len, line, col) -> !` (core::panicking)
    pub panic_impl: u64,
    /// `thread_run(entry: fn(*mut u8), arg) -> u64`: runs `entry(arg)` under a recovery point
    /// on the calling thread; 0 = returned, 1 = panicked/faulted (report printed)
    pub thread_run: u64,
    /// `catch_panic(f: fn(*mut u8), data, caught: bool) -> u64` (core::intrinsics_rt::
    /// catch_panic): runs `f(data)` under a recovery point on this thread (nested in any outer
    /// one); `caught`: std's catch_unwind, whose panic the program handles (rt_catch_panic);
    /// 1 = it panicked or faulted (the stack reset to here), 0 = returned
    pub catch_panic: u64,
    /// `args() -> (argc, argv)`: the program's C argv (NUL-terminated strings, argv[argc] = null)
    pub args: u64,
    pub memcpy: u64,
    /// libc memmove / memset (intrinsics_mem::copy / write_bytes)
    pub memmove: u64,
    pub memset: u64,
    pub fmt_push: u64,
    pub fmt_pop: u64,
    /// `Term::Resume`'s target: the panic trampoline in front of rt_resume_unwind
    pub resume: u64,
    /// land(regs, fp, sp, pc) glue: continues in a frame's landing stub
    pub land: u64,
    /// `panicking() -> u64`: 1 while this thread unwinds a panic (std::thread::panicking)
    pub panicking: u64,
    /// `rethrow()`: the next panic on this thread continues one already reported (resume_unwind)
    pub rethrow: u64,
}

/// `Rt` as symbols (syms.rs): what lowering and glue put into RIR.
#[derive(Clone, Copy)]
pub struct RtSyms {
    /// the start of every thread's thread-local block (offset 0): `Inst::TlsAddr` of it is the block's address
    pub tls_base: relax_backend::rir::Sym,
    /// Per-thread mask for probes while executing compiler initializers.
    pub coverage_disabled: relax_backend::rir::Sym,
    pub fmt_str: relax_backend::rir::Sym,
    pub fmt_int: relax_backend::rir::Sym,
    pub fmt_float: relax_backend::rir::Sym,
    pub fmt_print: relax_backend::rir::Sym,
    pub panic_site: relax_backend::rir::Sym,
    pub panic_bounds: relax_backend::rir::Sym,
    pub str_eq: relax_backend::rir::Sym,
    pub fmod: relax_backend::rir::Sym,
    pub fmodf: relax_backend::rir::Sym,
    pub panic_impl: relax_backend::rir::Sym,
    pub thread_run: relax_backend::rir::Sym,
    pub catch_panic: relax_backend::rir::Sym,
    pub args: relax_backend::rir::Sym,
    pub memcpy: relax_backend::rir::Sym,
    pub memmove: relax_backend::rir::Sym,
    pub memset: relax_backend::rir::Sym,
    pub fmt_push: relax_backend::rir::Sym,
    pub fmt_pop: relax_backend::rir::Sym,
    pub resume: relax_backend::rir::Sym,
    pub land: relax_backend::rir::Sym,
    pub panicking: relax_backend::rir::Sym,
    pub rethrow: relax_backend::rir::Sym,
    /// the counted build's record of an indirect call (relax_ic_record)
    pub ic_record: relax_backend::rir::Sym,
}

pub struct Site {
    pub file: u32,
    pub pos: u32,
    pub msg: String,
    /// Leaked once per site: a caught payload can outlive the unit.
    pub(super) static_msg: std::sync::OnceLock<&'static str>,
    /// The site's file (interned once per path, never freed): a panic's Location needs no compiler state.
    pub(super) file_bytes_with_nul: &'static [u8],
    pub(super) line: u32,
    pub(super) col: u32,
}

impl Site {
    /// The site's file path (with its nul), line and column: what its panic's Location says
    /// (the digest gate names a site by these, not by this run's file version).
    pub(crate) fn location(&self) -> (&'static [u8], u32, u32) {
        (self.file_bytes_with_nul, self.line, self.col)
    }
}

pub(super) const THUNK_SIZE: usize = x64::THUNK_SIZE;

pub(super) const STUB_SIZE: usize = x64::STUB_SIZE;

/// The owner fns of the interned closure types (an async fn's coroutine is one), by the closure's
/// file version. It takes in the types interned since its last look, as the type interner only
/// appends. Owners stay listed once seen, also across a settle rebuild's new interner.
#[derive(Default)]
pub(crate) struct ClosureOwners {
    pub(super) by_file: HashMap<u32, std::collections::HashSet<DefId>>,
    pub(super) seen: usize,
}

impl ClosureOwners {
    /// The owners of the closure types of `files` that exist now.
    pub(super) fn of_files(&mut self, tcx: &Tcx, prog: &Program, files: &[u32]) -> Vec<DefId> {
        let end = tcx.tys.len();
        for i in self.seen..end {
            let TyKind::Closure(file, _, a) = tcx.tys.kind(TyId(i as u32)) else { continue };
            let TyKind::FnDef(d, ..) = tcx.tys.kind(a.parent_args) else { continue };
            // A warm start that collected the edited crate again keeps the image's types, ids and
            // all (Tcx::retain_collected_prefix): a closure of the old text of a crate that now has
            // fewer definitions names an owner past this program's. No code of this program has
            // that type (one whose owner is in range at most adds an owner the caller's file check
            // drops).
            // (a body-local closure's owner is its skeleton owner: no body is opened to find it)
            let mut d = d.skeleton();
            if d.0 as usize >= prog.defs.len() { continue; }
            while prog.def(d).kind == DefKind::Closure { d = prog.def(d).parent; }
            self.by_file.entry(*file).or_default().insert(d);
        }
        self.seen = end;
        files.iter().flat_map(|f| self.by_file.get(f).into_iter().flatten().copied()).collect()
    }

    /// The unit's type interner was replaced (settle rebuild): its types are looked at from the first.
    pub(crate) fn interner_replaced(&mut self) {
        self.seen = 0;
    }
}

/// Reverse slot identities, maintained at slot creation (including lazy/background slots).
/// Keys never change when their installed code changes; old closure versions stay indexed.
#[derive(Default)]
pub(crate) struct ReloadSlots {
    pub(super) defs: HashMap<DefId, Vec<u32>>,
    pub(super) parents: HashMap<u32, Vec<u32>>,
    pub(super) files: HashMap<u32, Vec<u32>>,
}

impl ReloadSlots {
    pub(super) fn insert(&mut self, key: &FnKey, id: u32) {
        match key {
            FnKey::Inst(d, _) => self.defs.entry(*d).or_default().push(id),
            FnKey::Closure(file, _, parent) => {
                self.parents.entry(*parent).or_default().push(id);
                self.files.entry(*file).or_default().push(id);
            }
            _ => {}
        }
    }
}

pub(crate) const OFF_OWNER_STATICS_MSG: &str =
    "relax: off-owner reader accessed Unit::statics (owner-only map)";

pub(crate) fn is_off_owner_statics_panic(p: &(dyn std::any::Any + Send)) -> bool {
    p.downcast_ref::<&str>().is_some_and(|s| *s == OFF_OWNER_STATICS_MSG)
        || p.downcast_ref::<String>().is_some_and(|s| s == OFF_OWNER_STATICS_MSG)
}

/// Owner-only storage for `Unit::statics`. Enforces under `debug_assertions` that no off-owner
/// front reader or lowering-ahead worker touches `Unit::statics` concurrently with owner
/// mutation (single-threaded tests, `makepad check`, and `makepad serve` hold no front read).
#[derive(Default)]
pub struct OwnerStatics(pub(super) crate::fxhash::HashMap<DefId, u64>);

impl OwnerStatics {
    #[inline]
    pub(super) fn check_access() {
        if cfg!(debug_assertions)
            && !owner::is_owner()
            && (front_reads_held() > 0 || LOWERING_AHEAD.try_with(|a| a.get()).unwrap_or(false))
        {
            eprintln!("{OFF_OWNER_STATICS_MSG}\n{}", std::backtrace::Backtrace::force_capture());
            panic!("{OFF_OWNER_STATICS_MSG}");
        }
    }
}

impl std::ops::Deref for OwnerStatics {
    type Target = crate::fxhash::HashMap<DefId, u64>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        Self::check_access();
        &self.0
    }
}

impl std::ops::DerefMut for OwnerStatics {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        Self::check_access();
        &mut self.0
    }
}

#[derive(Default)]
pub struct Stats {
    pub inline_rules: [u32; relax_codegen::opt::RULE_NAMES.len()],
    pub compiled: u32,
    pub opt_ns: u64,
    pub rir_insts: u64,
    pub typeck_ns: u64,
    pub lower_ns: u64,
    pub codegen_ns: u64,
    pub code_bytes: u64,
    /// wall time spent inside outermost compile_slot calls (on the owner thread), and when the last one
    /// ended (ns since the unit's first compile request epoch, see COMPILE_EPOCH)
    pub compile_wall_ns: u64,
    pub last_compile_end_ns: u64,
    /// per 100 ms of wall time: (compiles ended, compile wall ns) -- the startup timeline
    pub timeline: Vec<(u32, u64)>,
    /// O3 (queued: TIER_QUEUED): functions installed, dropped (failed or outdated); cpu
    /// time the O3 thread spent on and off the unit (optimise + codegen)
    pub tier1_installed: u32,
    /// O3 rebuilds after a never-run callee ran
    pub tier1_retier: u32,
    pub tier1_dropped: u32,
    /// O3 code installed from the disk cache
    pub tier1_cached: u32,
    /// O3 drops by reason
    pub tier1_drop_why: std::collections::BTreeMap<&'static str, u32>,
    pub tier1_locked_ns: u64,
    pub tier1_free_ns: u64,
    /// O3 machine code bytes installed
    pub tier1_code_bytes: u64,
    /// constant initializers evaluated to data / compiled and run; cpu of the evaluations
    pub ctfe_data: u32,
    pub ctfe_code: u32,
    pub ctfe_ns: u64,
}

/// The code address tables (JIT_THREADS.md §2.10): which slot's code holds a pc and how its
/// frames unwind. A leaf lock: installs write it for a few instructions, panics, unwinding,
/// faults and the sampler read it on their own thread.
/// What a code body is (makepad inspect names it in every frame, probe and `versions` answer):
/// the optimisation tier it was made at and where it came from. Packed into the code tables
/// beside the body's index entry (two bytes per body).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CodeKind {
    pub tier: u8,
    pub origin: u8,
}

impl CodeKind {
    pub const fn new(tier: u8, origin: u8) -> CodeKind {
        CodeKind { tier, origin }
    }
    pub fn tier_name(&self) -> &'static str {
        tier::NAMES.get(self.tier as usize).copied().unwrap_or("?")
    }
    pub fn origin_name(&self) -> &'static str {
        origin::NAMES.get(self.origin as usize).copied().unwrap_or("?")
    }
    pub(super) fn pack(self) -> u16 {
        self.tier as u16 | (self.origin as u16) << 8
    }
    pub(super) fn unpack(v: u16) -> CodeKind {
        CodeKind { tier: v as u8, origin: (v >> 8) as u8 }
    }
}
