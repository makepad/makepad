// ported from N:rustc_mir_build/src/builder/expr/as_rvalue.rs @8d1a764 (arithmetic checks; round-30 RIR design)
// ported from N:rustc_mir_transform/src/shim.rs @8d1a764
// ported from N:rustc_ty_utils/src/abi.rs @8d1a764
//! Lowering of one type-checked function instance (typeck::Body) to RIR.
//! Small aggregates live in registers as their scalar leaves; everything else
//! lives in stack slots. Locals whose address is taken live in slots.

include!("rt_abi.rs");
use crate::types::AliasTyKind;
use crate::types::{AliasTy};
use relax_types::next_solver::TraitRef;
use relax_types::consts::GenericArg;
use crate::lang_items::LangItem;
use crate::lit::{unescape_str, unescape_bytes, strip_paren, is_assignee_pattern, parse_fmt, FmtPiece, FmtSpec};
use crate::ast::*;
use crate::jit::{rt_host_notes, rt_share_note, rt_sig_note, rt_trait_key, rt_virtual_note, FnKey, RtBoundary, RtNote, ShimInstance, Unit};
use relax_types::instance::{Instance, InstanceKind, ShimKind};
use crate::layout::{Layout, Leaf};
use crate::program::{DefId, DefKind, Prim};
use relax_backend::rir::*;
use crate::typeck::{Body, Coerce, Res};
use crate::types::{TyId, TyKind};
use crate::fxhash::HashMap;

mod small_vregs;
pub use small_vregs::SmallVRegs;

mod asm;
mod match_tree;
mod simd;

// `Lcx`'s lowering, by concern (src/lower/).
mod emit;
mod places;
mod body;
mod call;
mod ret;
mod drops;
mod pat;
mod control;
mod const_lower;
mod expr;
mod arith;
mod intrinsics;
mod fmt;
mod glue;
mod host_entries;
mod coro;
pub(crate) mod mono_fold;
pub(crate) mod drop_plan;
pub(crate) mod shape;

use host_entries::*;
use coro::*;
pub use glue::{location_const, takes_caller_loc, bridge_func, bridge_func_sig, forward_func, glue_func, variant_disc, variant_key, emit_decode_tag, emit_load_disc, emit_store_disc, decode_tag_const, shim_name, shim_func};
pub use host_entries::{made_late_addr, divrem128_addr, wide_float_addrs, const_fuel_addr, cannot_unwind_addr};
pub(crate) use glue::{variant_cast_discr};
pub(crate) use ret::{ret_parts, ret_parts_in};
pub(crate) use host_entries::{intern_lazy_rt, abort_unwinding_calls, rir_writes};

#[cfg(test)]
mod tests;

/// vtable layout: [drop_in_place (0 when no drop), size, align, methods...]
pub const VT_DROP: u32 = 0;
pub const VT_SIZE: u32 = 1;
pub const VT_ALIGN: u32 = 2;
pub const VT_METHODS: u32 = 3;

/// Normalize the private slot's actual type and const substitutions before
/// publication. The resulting body belongs to the same interner as the slot.
pub(crate) fn demand_instance(prog: &crate::program::Program, tcx: &crate::tcx::Tcx,
    def: DefId, args: &[TyId]) -> Result<std::sync::Arc<Body>, String> {
    let epoch = tcx.candidate_universe();
    if epoch.map(|e| e.root) != prog.codedb_generation() || args.iter().any(|t| t.is_scratch() || !tcx.tys.contains(*t)) {
        return Err("unbound CodeDB substitutions".into());
    }
    let body = crate::typeck::try_codegen_body(prog, tcx, def, args).ok_or("CodeDB instance does not normalize")?;
    if let Some(error) = body.errors.first() { return Err(error.clone()); }
    if tcx.candidate_universe() != epoch || body.def != def || body.file != prog.def(def).file {
        return Err("CodeDB instance changed during lowering".into());
    }
    Ok(body)
}

/// Records a slot whose completed lowering calls indirectly without a call-site note.
pub(crate) fn rt_check_notes(u: &Unit, id: u32, f: &Func) {
    let indirect = f.blocks.iter().flat_map(|b| b.insts).any(|i| {
        matches!(f.ops.as_call(i), Some(CallRef { callee: Callee::Indirect(_) | Callee::CIndirect(..), .. }))
    });
    if !indirect { return; }
    for sym in &f.aux().notes {
        let Some(crate::syms::SymKind::Note(name)) = u.syms.kind(sym.id) else { continue };
        if matches!(RtNote::parse(&name),
            Some(RtNote::Virtual(..) | RtNote::All { host: false, .. } | RtNote::Sig { host: false, .. })) {
            return;
        }
    }
    let first = crate::zone_alloc::kept_with(|| u.rt_unnoted.lock().unwrap_or_else(|e| e.into_inner()).insert(id));
    if first && crate::jit::rt_trace() {
        eprintln!("relax realtime: indirect call without a call-site note in #{} {}", id, f.name());
    }
}

#[derive(Clone)]
pub enum Val {
    /// scalar leaves in registers
    L(SmallVRegs),
    /// aggregate in memory at base + offset
    M(VReg, i32),
}

#[derive(Clone)]
pub enum Place {
    Regs(SmallVRegs),
    Mem(VReg, i32),
}

/// makepad inspect's probes (inspect/probes.rs): a call of probe fn `probe_slot` lowered into slot
/// `slot`'s body before the first statement that starts on `line`, with the address of each
/// named local or parameter in scope there (`params`: (name, T) for a probe parameter `&T`).
/// Set (thread-local) around a re-lowering of the slot on the owner thread; what each point
/// found goes to PROBE_RESULTS.
#[derive(Clone)]
pub struct ProbePoint {
    pub slot: u32,
    pub line: u32,
    pub probe_slot: u32,
    pub params: Vec<(String, TyId)>,
}

/// makepad inspect's field watch (relax-inspect's watch.rs): every assignment `x.field = v` / `x.field op= v`
/// to field `field` of struct `adt` in slot `slot`'s body is followed by a call of the runtime's
/// watch hit with the field's address (`idx`: the watch). Set (thread-local) around a re-lowering of
/// the slot on the owner thread, as PROBE_POINTS; the lines it instrumented go to WATCH_RESULTS.
#[derive(Clone)]
pub struct WatchField {
    pub slot: u32,
    pub adt: DefId,
    pub field: u32,
    pub idx: u64,
    /// the runtime's hit fn: `hit(idx, field address, (kind << 32) | size, source position)`
    pub hit: u64,
}

/// Is the body lowered as `cur_fn` the body of slot `slot`? Its own, or its SPEC-V twin's
/// (`[unverified]`: jit::build_rir_lowered lowers a twin as its base slot): a probe or watch on
/// the twin -- often the only slot with code -- goes into that lowering.
fn lowers_slot(u: &Unit, slot: u32, cur_fn: u32) -> bool {
    slot == cur_fn || (slot as usize) < u.fns.len() && matches!(*u.fns[slot as usize].key(), crate::jit::FnKey::Plain(b) if b == cur_fn)
}

crate::memo_local! {
    pub static PROBE_POINTS: std::cell::RefCell<Vec<ProbePoint>>;
    pub static PROBE_RESULTS: std::cell::RefCell<Vec<(u32, Result<(), String>)>>;
    pub static WATCH_FIELDS: std::cell::RefCell<Vec<WatchField>>;
    /// (slot, source position) of every write the watches instrumented
    pub static WATCH_RESULTS: std::cell::RefCell<Vec<(u32, u64)>>;
}

/// A place matched by a slice pattern (see Lcx::slice_pat).
/// A recorded method resolution with this instance's generic args.
struct MonoMethod {
    def: DefId,
    derefs: usize,
    autoref: u8,
    args: Vec<TyId>,
}

struct SlicePat {
    base: VReg,
    /// dynamic length (slices); None for arrays (length `n`)
    len: Option<VReg>,
    n: u64,
    elem: TyId,
    stride: u32,
    rest: Option<usize>,
    fixed: usize,
}

#[derive(Clone)]
enum LocalSt {
    Regs(SmallVRegs),
    Slot(VReg),
}

/// What a lowering of any body uses, recycled from one body to the next on its thread. Empty
/// between bodies: an entry names this body's registers, types and answers.
#[derive(Default)]
struct LcxTables {
    // One entry per local of the body.
    locals: Vec<Option<LocalSt>>,
    addr_taken: Vec<bool>,
    foreign: Vec<bool>,
    drop_flags: Vec<Option<VReg>>,
    decl_depth: Vec<Option<usize>>,

    layouts: HashMap<TyId, &'static Layout>,
    /// Repeated uses of a type need the same cleanup decision.
    drop_types: HashMap<TyId, bool>,
    /// Trait dispatch is fully monomorphized here; repeated calls in this body share it.
    trait_methods: HashMap<(DefId, crate::types::TyList), crate::instance::Instance>,
    /// cleanup pad blocks by (drop action key, next block); the Resume block under the empty key
    pad_cache: HashMap<Vec<u64>, u32>,
    /// drop flags of evaluated operands not yet consumed (guard_operand), ascending: on an exit
    /// they drop before the statement's temporaries (rustc: an operand's drop is scheduled in the
    /// scope of the expression using it, nested inside the statement's temporary scope)
    guard_flags: Vec<u32>,
    loops: Vec<LoopCx>,
    /// drop scopes: locals (index) that own a value needing drop, innermost last
    scope_locals: Vec<u32>,
    /// Temporaries living to the end of a scope and their optional drop flags.
    scope_temps: Vec<(VReg, TyId, Option<VReg>)>,
    /// Per temporary, how many locals in its own scope were declared before it.
    scope_temp_pos: Vec<usize>,
    scope_marks: Vec<ScopeMark>,
    /// rvalue temporaries to drop at the end of the current statement (with a drop flag
    /// when parts may have been moved out)
    stmt_temps: Vec<(VReg, TyId, Option<VReg>)>,
    /// instructions run at function entry (drop flag initialisation)
    entry_inits: Vec<Inst>,
    /// a coroutine body's slots whose type holds a coroutine by value, in creation order: (the
    /// slot, the address it was made with, the scope depth its storage lives to; None: a
    /// temporary of the statement that made it). Where that storage ends, lowering emits
    /// `Inst::StorageDead` (rustc's StorageDead), which the coroutine transform reads to leave the
    /// slot out of the frame where nothing reaches it any more
    sd: Vec<(u32, VReg, Option<usize>)>,

    /// The capacity each growing table above has in the kept allocator (`reset`).
    kept: [usize; 13],
}

impl LcxTables {
    /// Empties the tables for the next body. A table this body grew has its buffer in the
    /// allocator of the lowering's phase: a kept one of that size replaces it, of at most
    /// MAX_KEPT entries, so one giant body leaves no giant table behind.
    fn reset(&mut self) {
        const MAX_KEPT: usize = 896;
        // The arrays by local grow only on checkout, in the kept allocator.
        const MAX_LOCALS_BYTES: usize = 256 * 1024;
        let bytes = self.locals.capacity() * std::mem::size_of::<Option<LocalSt>>()
            + self.addr_taken.capacity() + self.foreign.capacity()
            + self.drop_flags.capacity() * std::mem::size_of::<Option<VReg>>()
            + self.decl_depth.capacity() * std::mem::size_of::<Option<usize>>();
        if bytes > MAX_LOCALS_BYTES {
            self.locals = Vec::new();
            self.addr_taken = Vec::new();
            self.foreign = Vec::new();
            self.drop_flags = Vec::new();
            self.decl_depth = Vec::new();
        } else {
            self.locals.clear();
            self.addr_taken.clear();
            self.foreign.clear();
            self.drop_flags.clear();
            self.decl_depth.clear();
        }
        let mut capacities = self.kept.iter_mut();
        macro_rules! recycle {
            ($($table:ident: $new:expr;)*) => { $(
                self.$table.clear();
                let kept = capacities.next().expect("a capacity per table");
                if self.$table.capacity() > *kept {
                    self.$table = $new(self.$table.capacity().min(MAX_KEPT));
                    *kept = self.$table.capacity();
                }
            )* };
        }
        recycle! {
            layouts: new_map;
            drop_types: new_map;
            trait_methods: new_map;
            pad_cache: new_map;
            guard_flags: Vec::with_capacity;
            loops: Vec::with_capacity;
            scope_locals: Vec::with_capacity;
            scope_temps: Vec::with_capacity;
            scope_temp_pos: Vec::with_capacity;
            scope_marks: Vec::with_capacity;
            stmt_temps: Vec::with_capacity;
            entry_inits: Vec::with_capacity;
            sd: Vec::with_capacity;
        }
    }
}

fn new_map<K, V>(n: usize) -> HashMap<K, V> { HashMap::with_capacity_and_hasher(n, Default::default()) }

crate::memo_local! {
    static LCX_SCRATCH: std::cell::Cell<Option<Box<LcxTables>>>;
}

/// Each active lowering owns its tables, including during recursive constant evaluation.
/// Some until it drops, which hands them back also when the lowering unwinds.
struct LcxScratch(Option<Box<LcxTables>>);

impl LcxScratch {
    /// The tables of a body with `n` locals, its outermost scope open.
    fn take(n: usize) -> Self {
        crate::zone_alloc::kept_with(|| {
            let mut s = LCX_SCRATCH.try_with(|slot| slot.take()).ok().flatten().unwrap_or_default();
            s.locals.resize(n, None);
            s.addr_taken.resize(n, false);
            s.foreign.resize(n, false);
            s.drop_flags.resize(n, None);
            s.decl_depth.resize(n, None);
            s.scope_marks.push(ScopeMark::default());
            Self(Some(s))
        })
    }
}

impl std::ops::Deref for LcxScratch {
    type Target = LcxTables;
    #[inline]
    fn deref(&self) -> &LcxTables { self.0.as_deref().expect("tables of an active lowering") }
}

impl std::ops::DerefMut for LcxScratch {
    #[inline]
    fn deref_mut(&mut self) -> &mut LcxTables { self.0.as_deref_mut().expect("tables of an active lowering") }
}

impl Drop for LcxScratch {
    fn drop(&mut self) {
        let Some(mut s) = self.0.take() else { return };
        crate::zone_alloc::kept_with(|| s.reset());
        let _ = LCX_SCRATCH.try_with(|slot| slot.set(Some(s)));
    }
}

/// What few bodies need, made by its first write (`Lcx::rare_mut`).
#[derive(Default)]
struct RareLcx {
    d3_slots: HashMap<(u32, u32, u32), u32>,
    closure_storage: HashMap<u32, crate::layout::ClosureStorage>,
    /// the layouts answered so far (jit.rs frame_missing) by type, with the coroutines whose frame
    /// each is missing; and the slots whose size came from one. A coroutine body publishes its
    /// frame only when none of its saved slots did (finish).
    partial_tys: HashMap<TyId, Vec<TyId>>,
    partial_slots: HashMap<u32, Vec<TyId>>,
    /// the coroutines whose layout so far this coroutine body's own upvars hold (always saved)
    partial_upvars: Vec<TyId>,
    /// a type -> whether it holds a coroutine by value
    holds_coro_memo: HashMap<TyId, bool>,
    /// an async fn's pattern parameter's bindings, declared right after the parameter's whole
    /// argument rather than at their own number (typeck numbers them after every parameter):
    /// binding local -> (the argument's local, its order among the pattern's bindings)
    decl_after: HashMap<u32, (u32, u32)>,
    /// environment drop flags (env, offset) of by-value captures before body ownership
    capture_flag: HashMap<u32, (VReg, i32)>,
    /// integer SIMD values evaluated at compile time: (slot base, offset) -> their bytes
    simd_consts: HashMap<(u32, i32), Vec<u8>>,
    /// or-pattern -> vreg holding the index of the alternative that matched (set by test_pat,
    /// read by bind_pat_place: bindings come from the matching alternative)
    or_sel: HashMap<u32, VReg>,
    /// or-pattern alternatives fixed at compile time (a guarded arm tried one alternative
    /// combination at a time, rustc's per-candidate guard evaluation)
    or_force: HashMap<u32, usize>,
    /// moves out of the scrutinee recorded while binding a guarded arm: they happen only once
    /// the guard holds (rustc binds by reference for the guard, by value after it)
    defer_moves: Option<Vec<PendingMove>>,
    /// temporary drop flag -> parts moved out of that temporary (path, flag)
    temp_moved: HashMap<u32, Vec<(Vec<(u32, u32)>, VReg)>>,
    /// operands of `&` in extending position, mapped to the initializing let's scope
    extend_ops: HashMap<u32, usize>,
    /// `super let` statements (by statement index) in extending position, mapped to the scope of
    /// the `let` that extends them (rustc region.rs `extended_super_lets`)
    extended_super_lets: HashMap<u32, usize>,
    /// per local: field paths moved out of it, each with a flag (1 = moved out); the local's
    /// drop skips moved subtrees (partial moves)
    field_moved: HashMap<u32, Vec<(Vec<(u32, u32)>, VReg)>>,
    /// makepad inspect: probe points of this body (and whether each was placed), and the `let`
    /// locals in scope while lowering (innermost last)
    probe_pts: Vec<(ProbePoint, bool)>,
    watch_fields: Vec<WatchField>,
    probe_scope: Vec<u32>,
    /// RELAX_SHAPE_VERIFY: the direct calls erased so far (the key at its shapes, the call's own).
    shape_calls: Vec<(FnKey, FnKey)>,
}

/// drop_tree's leaf-by-leaf state (drop_tree_top)
#[derive(Clone)]
struct TreeCx {
    entries: Vec<(Vec<(u32, u32)>, VReg)>,
    addr: VReg,
    t: TyId,
    /// leaves before this index are not emitted (a pad: they were dropped already)
    skip: usize,
    counter: usize,
    /// where unwinding goes after the remaining leaves
    outer: Option<u32>,
    building: bool,
}

/// The exact live span of an awaited future's slot (`lower_await`): written from
/// `(init_blk, init_inst)`, polled from `suspends[point].1`, dropped on Ready through
/// `(dead_blk, dead_inst)` (starting at `ok_blk`), and suspended at `suspends[point].0`.
#[derive(Clone, Copy)]
struct AwaitSpan {
    slot: VReg,
    point: usize,
    init_blk: u32,
    init_inst: usize,
    ok_blk: u32,
    dead_blk: u32,
    dead_inst: usize,
}

/// The error of a poll function whose running code left suspended values its new lowering cannot
/// take over: an edit that meets it asks for a restart.
pub(crate) const ANOTHER_STATE: &str = "hold the state their code saved, and its new code saves another -- restart the app";

/// The state digest of a coroutine that saves something its lowering cannot name by its place in the
/// source and its type: no state is taken for it.
pub(crate) const UNNAMED_STATE: [u8; 32] = [0; 32];

/// Whether a value suspended in state `a` can go on in code that saves `b`.
pub(crate) fn same_coro_state(a: &[u8; 32], b: &[u8; 32]) -> bool { a == b && *a != UNNAMED_STATE }

/// A type's key in the state digest a pool records, the same in every run of the same sources: its
/// stable hash, and the text of each closure or coroutine in it (stable::type_hash names those by
/// their place alone, which an edit can leave as it was).
fn state_ty_key(u: &Unit, t: TyId) -> Option<u128> {
    fn closures(u: &Unit, t: TyId, h: &mut crate::sip::Sip128, depth: u32) -> Option<()> {
        if depth > 64 { return None; }
        let tys = &u.tcx.tys;
        let all = |l: crate::types::TyList, h: &mut crate::sip::Sip128| tys.list(l).iter().try_for_each(|&a| closures(u, a, h, depth + 1));
        match *tys.kind(t) {
            TyKind::Closure(file, e, args) => {
                h.u64(crate::cache::closure_text_only_fp(u, file, e)?);
                closures(u, args.parent_args, h, depth + 1)?;
                closures(u, args.tupled_upvars_ty, h, depth + 1)
            }
            TyKind::Adt(_, args, _) | TyKind::FnDef(_, args, _) | TyKind::Tuple(args) => all(args, h),
            TyKind::Ref(_, x, _) | TyKind::Ptr(_, x) | TyKind::Slice(x) | TyKind::Array(x, _) => closures(u, x, h, depth + 1),
            TyKind::FnPtr(ps, r, ..) => { all(ps, h)?; closures(u, r, h, depth + 1) }
            TyKind::Dyn(_, args, binds, ..) => {
                all(args, h)?;
                tys.list(binds).iter().try_for_each(|b| closures(u, b.1, h, depth + 1))
            }
            TyKind::Alias(_, a) => all(a.args, h),
            _ => Some(()),
        }
    }
    if u.tcx.tys.has_error(t) { return None; }
    let mut h = crate::sip::Sip128::new();
    h.u128(crate::stable::type_hash(&u.prog, &u.tcx, t));
    closures(u, t, &mut h, 0)?;
    Some(h.finish128())
}

/// Lowering state of a coroutine body (an async block / async fn poll function).
struct Coro {
    /// the coroutine type
    ct: TyId,
    /// the coroutine state (`self` of poll: upvars, flags, state word, state area)
    env: VReg,
    /// the poll's `&mut Context` (null: cancel -- the coroutine is being dropped)
    cx: VReg,
    /// offset of the state word in the state, and its width
    frame_off: i32,
    tag: Mem,
    /// size of the upvars + state word (the state area follows)
    up_size: u32,
    /// each awaited future's slot and the instructions where it is live
    await_slots: Vec<AwaitSpan>,
    /// slots made by an await's poll (its result): dead at its suspension point (rustc: the
    /// poll's result is dead before the yield)
    poll_scratch: Vec<(u32, u32, usize)>,
    /// call arguments that are a call's own memory: a result slot (sret) or the private copy of
    /// a by-value aggregate -- the callee cannot keep their address
    call_private: crate::fxhash::HashSet<VReg>,
    call_sret: crate::fxhash::HashSet<VReg>,
    /// Poll<Output> (the poll function's return type)
    poll_ret: TyId,
    /// suspension points: (block ending in the Pending return, block to resume at, block
    /// running the drops when the coroutine is dropped there)
    suspends: Vec<(u32, u32, u32)>,
    /// each suspension point's `.await`, by where its operand starts in the source
    await_at: Vec<u32>,
    /// the drop flags (new_drop_flag)
    flags: Vec<DropFlag>,
    /// the expression each slot and value was made for
    origin: Box<coro::CoroOrigin>,
    /// the shared end of the cancel paths (marks the coroutine returned, then pending_ret)
    cancel_end: Option<u32>,
    /// returns Poll::Pending (nothing else)
    pending_ret: u32,
    /// panics: polled after completion / after a panic
    after_done: u32,
    after_panic: u32,
}

/// A coroutine body's drop flag: what the source lowered when it was made, the expression that had
/// ended last by then (CoroOrigin; a temporary's own value), and what the flag says.
struct DropFlag {
    v: VReg,
    pos: u32,
    expr: u32,
    of: FlagOf,
}

/// What a drop flag says when it is set, by its owner; a path is the (variant, field) steps to a part.
enum FlagOf {
    /// the local owns a value
    Local(u32),
    /// this part of the local was moved out
    LocalPart(u32, Vec<(u32, u32)>),
    /// the temporary at this address owns a value
    Temp(VReg, TyId),
    /// so does an operand held while later ones are evaluated
    Guard(VReg, TyId),
    /// this part of the temporary with that flag was moved out
    TempPart(VReg, Vec<(u32, u32)>),
}

/// One drop of a scope exit (exit_actions): a local by its drop flag, or a temporary (by its
/// flag when it has one).
#[derive(Clone, PartialEq)]
enum DropAct {
    Local(u32),
    Temp(VReg, TyId, Option<VReg>),
}

/// A move out of a matched place (MatchRoot), recorded until a guard holds.
enum PendingMove {
    Field(u32, Vec<(u32, u32)>),
    Local(u32),
    TempPart(VReg, Vec<(u32, u32)>),
    Temp(VReg),
}

#[derive(Clone, Copy)]
enum MatchRoot {
    Local(u32),
    /// an rvalue scrutinee, or a field of one: the temporary's drop flag
    Temp(VReg),
}

/// The temporary owning a scrutinee (MatchRoot::Temp): its address and type, and the
/// scrutinee's field path in it (empty: the scrutinee is the temporary).
struct ScrutTemp {
    addr: VReg,
    ty: TyId,
    path: Vec<(u32, u32)>,
}

/// The label name of a `try` block's LoopCx: no source label has it, so only `?` finds it.
const TRY_SCOPE: u32 = u32::MAX;

struct LoopCx {
    /// (name, position of the label: hygiene); (TRY_SCOPE, 0) for a `try` block
    label: Option<(u32, u32)>,
    brk: u32,
    cont: u32,
    result: Option<(Place, TyId)>,
    /// drop-scope depth when the loop was entered (break/continue drop deeper scopes)
    scope_depth: usize,
    /// statement temporaries alive when the loop was entered (break/continue drop newer ones)
    temps_depth: usize,
}

/// Start offsets of a lexical drop scope in the body's flat stacks.
#[derive(Default)]
struct ScopeMark {
    locals: u32,
    temps: u32,
    /// Statement temporaries and tracked coroutine slots live when the scope opened.
    stmt: usize,
    sd: usize,
    /// A pre-2024 block tail's temporaries live to the enclosing scope.
    tail: Option<usize>,
}

pub struct Lcx<'a> {
    /// Target of inline assembly in a bare-metal build. The JIT uses its host.
    pub(crate) asm_target: Option<(relax_backend::asm::TargetArch, relax_backend::asm::Format)>,
    /// SPEC-V: this body is unverified code: calls that pass `&mut` beside another pointer-holding
    /// argument go to the callee's unverified-mode twin
    plain_calls: bool,
    /// the body of a constant-evaluation twin (ctfe_twin.rs): its source loops count rustc's
    /// const-eval steps (`back_edge`)
    ctfe_steps: bool,
    /// lowering a promoted call of such a body (`promoted_call`): its steps are its own already
    in_promoted: bool,
    /// Relaxed Rust D3: the run-time disjoint-index checks of this body's clean verdict ((earlier,
    /// later) index expressions), and the slot each earlier index is kept in (by its span).
    d3: Option<std::sync::Arc<Vec<(relax_types::mir::Span, relax_types::mir::Span)>>>,
    /// lowering a const/static initializer: borrowed temporaries live in static memory
    /// (rustc's constant promotion), not on the initializer's stack
    const_init: bool,
    // N:rustc_mir_build/src/builder/mod.rs:777-785: const owners always check overflow; a body
    // marked #[rustc_inherit_overflow_checks] checks as the program does (`inherited_checks`).
    overflow_checks: bool,
    /// a #[track_caller] fn: its implicit `&'static Location` parameter
    caller_loc: Option<VReg>,
    pub u: &'a Unit,
    /// the slot being built (closures created here are its children)
    cur_fn: u32,
    /// Re-lowering a direct edge for RELAX_SHAPE_VERIFY.
    shape_shadow: Option<Box<shape::Shadow>>,
    pub b: &'a Body,
    pub f: Func,
    cur: u32,
    pos: u32,
    scratch: LcxScratch,
    rare: Option<Box<RareLcx>>,
    /// Some(ptr) when the function returns through a hidden pointer
    sret: Option<VReg>,
    ret_ty: TyId,
    /// closure being lowered (its expr id), for parameter binding
    pub closure_of: Option<u32>,
    pub new_closures: Vec<(u32, u32)>, // (closure expr, fn id)
    pub errors: Vec<String>,
    /// Body-local answers, discarded if nested constant evaluation re-collects types.
    query_epoch: u64,
    /// while an async fn's pattern parameter is bound: its argument's local, the bindings so far
    decl_follow: Option<(u32, u32)>,
    /// fold branches on known constants (a check only); the registers a fold relied on, which must
    /// be written exactly once by the finished function (checked in lower_checked_body)
    pub(crate) fold: bool,
    pub(crate) fold_regs: std::cell::RefCell<Vec<VReg>>,
    /// owner of the place a pattern currently matches (by-value bindings move out of it)
    match_root: Option<MatchRoot>,
    /// the kind of the closure whose body this is (its env is borrowed unless FnOnce)
    closure_kind: Option<relax_types::upvar::ClosureKind>,
    /// the place expression the pattern being bound matches (a match or `if let` scrutinee):
    /// a by-value binding with no owner (`match_root` None) moves out of it
    match_scrut: Option<ExprId>,
    /// the pattern being bound is under a `&` pattern: its by-value bindings move out of a borrow
    pat_through_ref: bool,
    /// a `let` initializer (parens peeled) read whole only to match its pattern against: no move
    /// out of it but its pattern's by-value bindings (checked at the `let`)
    scrut_read: Option<ExprId>,
    /// while lowering an edition-2024 `if let` condition: the scope its scrutinee temporaries
    /// belong to (they drop with its bindings, in creation order)
    cond_rescope: Option<usize>,
    /// the next indirect call is a virtual call of a #[track_caller] trait method: it passes
    /// the caller location (the vtable holds the tracked fn itself)
    indirect_tracked: bool,
    /// drop_tree is below a packed struct: dropped parts go through an aligned copy
    drop_misaligned: bool,
    /// field path (variant, field)* from `match_root`'s local to the place the pattern being
    /// bound matches; None below a dereference (nothing can be moved out there)
    pat_path: Option<Vec<(u32, u32)>>,
    /// the place being lowered is written or mutably borrowed (DerefMut / IndexMut)
    want_mut: bool,
    /// the unreachable block opened after the last diverging expression
    dead_blk: Option<u32>,
    /// > 0 while emitting a cleanup pad or a drop: calls there are plain calls (a panic in a
    /// destructor is not unwound into the same cleanup again)
    nounwind: u32,
    /// the unwind target of calls emitted now: None = from the drop state (cleanup_pad);
    /// Some(p) = this pad (Some(None): no cleanup) -- a drop in a sequence of drops unwinds
    /// into the drops after it, never into itself
    pad_fixed: Option<Option<u32>>,
    building_pad: bool,
    /// a drop at a scope's or a temporary's exit (emit_drop_act), not one in the middle of a
    /// local's life: in a coroutine body its drop glue gets the address as the call's own
    /// memory (Coro::call_private)
    exit_drop: bool,
    /// the last cleanup pad and the drop-state hash it was made for (consecutive calls of a
    /// statement mostly share their drop state)
    last_pad: Option<(u64, u32)>,
    /// lowering a coroutine's poll function
    coro: Option<Coro>,
    tree_cx: Option<TreeCx>,

}

// Made and moved once per body: what a body can do without belongs in RareLcx, what it fills in LcxTables.
const _: () = assert!(std::mem::size_of::<Lcx>() <= 960);

/// A definition's path as source names it: an impl's item is named through its self type
/// (`ttf_parser::Face::parse`; a trait impl's `ttf_parser::<Face as Trait>::method`), not by the
/// impl's empty name (`def_path`'s `ttf_parser::::parse`). From the impl's syntax only: no
/// resolution (every new slot is named).
pub fn display_path(prog: &crate::program::Program, d: crate::program::DefId) -> String {
    use crate::program::DefKind;
    let def = prog.def(d);
    if def.parent == crate::program::NO_DEF || prog.def(def.parent).kind != DefKind::Impl {
        return prog.def_path(d);
    }
    #[cfg(test)]
    crate::cache::front_read(crate::cache::FrontRead::Impl);
    let imp = prog.def(def.parent);
    let file = &prog.files[imp.file as usize];
    let Some(ii) = file.ast.as_impl(&file.ast.item(imp.item).kind) else { return prog.def_path(d) };
    let mut s = if imp.parent == crate::program::NO_DEF { String::new() } else { display_path(prog, imp.parent) };
    if !s.is_empty() {
        s.push_str("::");
    }
    let self_ty = ty_label(file, ii.self_ty, 0);
    match &ii.trait_.get() {
        Some(t) => {
            s.push('<');
            s.push_str(&self_ty);
            s.push_str(" as ");
            s.push_str(&path_label(file, t));
            s.push('>');
        }
        None => s.push_str(&self_ty),
    }
    s.push_str("::");
    s.push_str(prog.syms.str(def.name));
    s
}

/// A path as written, without its generic arguments.
fn path_label(file: &crate::parser::ParsedFile, p: &crate::ast::Path) -> String {
    let mut s = String::new();
    for (k, seg) in file.ast.segs(p.segs).iter().enumerate() {
        if k > 0 || p.segs.global() {
            s.push_str("::");
        }
        s.push_str(file.seg_text(*seg));
    }
    s
}

/// A type as written (generic arguments and lengths left out), for names.
fn ty_label(file: &crate::parser::ParsedFile, t: crate::ast::TyId, depth: u32) -> String {
    use crate::ast::Ty;
    if depth > 6 {
        return "_".into();
    }
    match file.ast.ty(t) {
        Ty::Path(p) => path_label(file, p),
        Ty::Ref(m, _, inner) => format!("&{}{}", if *m { "mut " } else { "" }, ty_label(file, *inner, depth + 1)),
        Ty::Ptr(m, inner) => format!("*{} {}", if *m { "mut" } else { "const" }, ty_label(file, *inner, depth + 1)),
        Ty::Slice(inner) => format!("[{}]", ty_label(file, *inner, depth + 1)),
        Ty::Array(inner, _) => format!("[{}; _]", ty_label(file, *inner, depth + 1)),
        Ty::Paren(inner) => ty_label(file, *inner, depth + 1),
        Ty::Tuple(l) => format!("({})", file.ast.list(*l).iter().map(|x| ty_label(file, *x, depth + 1)).collect::<Vec<_>>().join(", ")),
        Ty::Never => "!".into(),
        Ty::DynTrait(..) => "dyn _".into(),
        _ => "_".into(),
    }
}

pub fn fn_name(u: &Unit, key: &FnKey) -> String {
    let mut out = String::new();
    fn_name_into(u, key, &mut out);
    out
}

/// `fn_name` written into `out` (cleared first): the startup image's decode names tens of
/// thousands of slots into one scratch buffer each worker keeps.
pub fn fn_name_into(u: &Unit, key: &FnKey, out: &mut String) {
    use std::fmt::Write;
    out.clear();
    let _ = match key {
        FnKey::Inst(d, _) => { out.push_str(&display_path(&u.prog, *d)); Ok(()) }
        FnKey::Closure(_, e, p) => write!(out, "{{closure#{}}}@{}", e, p),
        FnKey::Shim(shim) => { out.push_str(&shim_name(&u.prog, &u.tcx, shim)); Ok(()) }
        FnKey::Glue(k, _) if crate::jit::is_drop_plan_glue(*k) => { out.push_str(&drop_plan::plan_name(u, crate::jit::drop_plan_id(*k))); Ok(()) }
        FnKey::Glue(k, t) => write!(out, "glue{}<{}>", k, crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t)),
        FnKey::Sandbox(b) if *b == u32::MAX => { out.push_str("sandbox:invalid-fn-pointer"); Ok(()) }
        FnKey::Sandbox(b) => write!(out, "sandbox:{}", u.fns[*b as usize].name()),
        FnKey::Plain(b) => write!(out, "{} [unverified]", u.fns[*b as usize].name()),
        FnKey::Ctfe(b) => write!(out, "ctfe:{}", u.fns[*b as usize].name()),
    };
}

/// A move-path step through `*box` (field paths are (variant, field) pairs otherwise).
const BOX_STEP: u32 = u32::MAX;
/// a move-path step into element i of a fixed-length array: (ARRAY_STEP, i)
const ARRAY_STEP: u32 = u32::MAX - 1;

/// A value the block `insts` defines from constants (SIMD selectors, `str_eq` lengths): an Iconst,
/// copies/int casts of one, or and/or/xor/shift/add/sub with an immediate or another
/// constant (`MASK & 0x0f` of a const generic), or a product of constants (a slice length in bytes)
fn const_of(insts: &[Inst], upto: usize, r: VReg) -> Option<i64> {
    for (at, i) in insts[..upto].iter().enumerate().rev() {
        match i {
            Inst::Iconst(d, x) if *d == r => return Some(*x),
            Inst::Mov(d, a) | Inst::Conv(Conv::IntToInt(_), d, a) if *d == r => return const_of(insts, at, *a),
            Inst::IBinI(op, _, d, a, imm) if *d == r => {
                let x = const_of(insts, at, *a)?;
                return match op {
                    IOp::And => Some(x & imm),
                    IOp::Or => Some(x | imm),
                    IOp::Xor => Some(x ^ imm),
                    IOp::Shl => Some(x.wrapping_shl(*imm as u32)),
                    IOp::Shr => Some(((x as u64) >> (*imm as u32 & 63)) as i64),
                    IOp::Add => Some(x.wrapping_add(*imm)),
                    IOp::Sub => Some(x.wrapping_sub(*imm)),
                    _ => None,
                };
            }
            Inst::IBin(op, _, d, a, b) if *d == r => {
                let (x, y) = (const_of(insts, at, *a)?, const_of(insts, at, *b)?);
                return match op {
                    IOp::And => Some(x & y),
                    IOp::Or => Some(x | y),
                    IOp::Xor => Some(x ^ y),
                    IOp::Shl => Some(x.wrapping_shl(y as u32)),
                    IOp::Shr => Some(((x as u64) >> (y as u32 & 63)) as i64),
                    IOp::Add => Some(x.wrapping_add(y)),
                    IOp::Sub => Some(x.wrapping_sub(y)),
                    IOp::Mul => Some(x.wrapping_mul(y)),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    None
}

impl<'a> Lcx<'a> {
    /// `cur_fn`: the slot this body is built for (its closures' parent).
    pub fn new(u: &'a Unit, b: &'a Body, name: String, cur_fn: u32) -> Lcx<'a> {
        // SPEC-V: unverified code (no clean verdict yet, or an unverified-mode twin) sends its
        // aliasing-prone calls to unverified-mode twins
        let plain_calls = crate::jit::PLAIN_LOWER.with(|c| c.get()).is_some_and(|p| p.0 == cur_fn) || ((cur_fn as usize) < u.fns.len() && !u.verdict_clean(cur_fn));
        let ctfe_steps = crate::ctfe_twin::lowering(cur_fn);
        let mut f = Func::new(name, b.file);
        let entry = f.block();
        let n = b.locals.len();
        let ret = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), b.ret);
        let mut rare: Option<Box<RareLcx>> = None;
        for &ce in b.min_captures.keys() { rare.get_or_insert_default().closure_storage.insert(ce, crate::layout::ClosureStorage::for_codegen(&u.prog, &u.tcx, b, ce)); }
        // this body's version is the truth for its closures' environments, also once a live edit
        // replaced the version (their generic instances may be built only then)
        u.lay.note_closure_storages(&u.prog, &u.tcx, b, rare.iter().flat_map(|r| &r.closure_storage).map(|(ce, s)| (*ce, s)));
        // the verdict's disjoint-index checks belong in verified code only (unverified code and its
        // twins run as written, SPEC-V)
        let d3 = if plain_calls || (cur_fn as usize) >= u.fns.len() { None } else { u.disjoint_checks(cur_fn) };
        let probe_pts: Vec<_> = PROBE_POINTS.try_with(|p| p.borrow().iter().filter(|x| lowers_slot(u, x.slot, cur_fn)).map(|x| (x.clone(), false)).collect()).unwrap_or_default();
        if !probe_pts.is_empty() { rare.get_or_insert_default().probe_pts = probe_pts; }
        let watch_fields: Vec<_> = WATCH_FIELDS.try_with(|p| p.borrow().iter().filter(|x| lowers_slot(u, x.slot, cur_fn)).cloned().collect()).unwrap_or_default();
        if !watch_fields.is_empty() { rare.get_or_insert_default().watch_fields = watch_fields; }
        Lcx {
            asm_target: None,
            u,
            cur_fn,
            shape_shadow: None,
            plain_calls,
            ctfe_steps,
            in_promoted: false,
            d3,
            b,
            f,
            cur: entry,
            pos: 0,
            scratch: LcxScratch::take(n),
            rare,
            sret: None,
            ret_ty: ret,
            closure_of: None,
            new_closures: Vec::new(),
            errors: Vec::new(),
            query_epoch: u.tcx.collect_epoch.load(std::sync::atomic::Ordering::Relaxed),
            decl_follow: None,
            fold: u.prog.session.options.const_fuel,
            fold_regs: std::cell::RefCell::new(Vec::new()),
            caller_loc: None,
            match_root: None,
            drop_misaligned: false,
            closure_kind: None,
            match_scrut: None,
            pat_through_ref: false,
            scrut_read: None,
            cond_rescope: None,
            indirect_tracked: false,
            pat_path: None,
            want_mut: false,
            const_init: false,
            // the crate's profile (cfg(overflow_checks): `makepad test`'s, unitgraph.rs TEST_PROFILE);
            // a run's crates, and Relax's std, build without checks
            overflow_checks: u.prog.file_crate.get(b.file as usize).and_then(|&k| u.prog.crates.get(k as usize)).is_some_and(|c| c.cfg.holds("overflow_checks")),
            dead_blk: None,
            nounwind: 0,
            pad_fixed: None,
            building_pad: false,
            exit_drop: false,
            last_pad: None,
            coro: None,
            tree_cx: None,
        }
    }

    /// The rare state of a body known to have some (a key of it was found before).
    fn rare(&self) -> &RareLcx { self.rare.as_deref().expect("rare lowering state") }

    fn rare_mut(&mut self) -> &mut RareLcx { self.rare.get_or_insert_default() }

    fn push_loop(&mut self, l: LoopCx) { self.scratch.loops.push(l) }

    /// A field of a provided crate's type is read only when its layout is the same on both
    /// sides (provided.rs `trusted`, or a handle laid out as rustc does: Unit::provided_rustc_layout);
    /// otherwise rustc's fields are the crate's business. An opaque handle's fields are decided
    /// one by one where they are projected (`project`: Unit::provided_handle_field).
    fn check_provided_field(&mut self, t: TyId) {
        if let TyKind::Adt(d, _, _) = self.u.tcx.tys.kind(t) {
            let krate = self.u.prog.def(*d).krate;
            if self.u.provided_types.contains_key(d) {
                return;
            }
            if self.u.provided.iter().any(|(k, _)| *k == krate) && !crate::provided::trusted(&self.u.prog, &self.u.tcx, krate, t, 0) && !self.u.provided_rustc_layout(*d) && !self.relax_only_instance(t) {
                let ts = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                let detail = crate::provided::option_layout_reason(&self.u.prog, &self.u.tcx, t).map_or(String::new(), |reason| format!(". {reason}"));
                self.provided_err(krate, format!("a field of `{}` is read from JIT-compiled code, but `{}` lives in a provided crate (built by rustc into the loader) and its layout is not C-shaped: call a method of the crate instead{}", ts, ts, detail));
            }
        }
    }

    /// Classify a provided static and return the loader's address when it is shared.
    fn check_provided_static(&mut self, d: DefId, t: TyId) -> Option<usize> {
        match crate::provided::static_use(self.u, d, t) {
            crate::provided::StaticUse::Shared(addr) => Some(addr),
            crate::provided::StaticUse::Refused(msg) => {
                self.provided_err(self.u.prog.def(d).krate, msg);
                None
            }
            _ => None,
        }
    }

    /// A type only JIT-compiled code makes: no bound fn's signature reaches it
    /// (provided::crossing_types), e.g. an inline shell's result or `LiveIdMap<LiveId, X>`.
    /// A provided crate's type whose values reach its rustc code (a bound fn takes or returns
    /// it) is built here only when both sides lay it out alike (`trusted`, or a handle laid out
    /// as rustc does: Unit::provided_rustc_layout); else rustc would read Relax's layout of its
    /// fields.
    fn check_provided_built(&mut self, t: TyId) {
        if let TyKind::Adt(d, _, _) = self.u.tcx.tys.kind(t) {
            let krate = self.u.prog.def(*d).krate;
            if self.u.provided.iter().any(|(k, _)| *k == krate) && !crate::provided::trusted(&self.u.prog, &self.u.tcx, krate, t, 0) && !self.u.provided_rustc_layout(*d) && !self.relax_only_instance(t) {
                let ts = crate::typeck::type_name(&self.u.prog, &self.u.tcx, t);
                let remedy = self.provided_layout_remedy(*d, t);
                self.provided_err(krate, format!("`{}` is built in JIT-compiled code, but values of it reach the rustc-built code of its provided crate (a bound fn takes or returns it) and {}", ts, remedy));
            }
        }
    }

    /// A provided crate's own fn compiled here (it has no shim) that calls std's raw ownership
    /// operations (Arc/Rc reference counts through raw pointers, Box/Arc/Rc::from_raw) works
    /// objects rustc allocated with Relax's std, whose layouts differ (KernelRef::clone was
    /// Arc::increment_strong_count on rustc's ArcInner: an app aborted), when the object's type
    /// crosses the boundary. Such a fn must be marked `#[relax_api]` (an op), so it runs on the
    /// compiled side.
    fn check_provided_ownership(&mut self, callee: u32) {
        let crate::jit::FnKey::Inst(d, args) = self.u.fns[self.cur_fn as usize].key().clone() else { return };
        let krate = self.u.prog.def(d).krate;
        if !args.is_empty() || !self.u.provided.iter().any(|(k, _)| *k == krate) {
            return;
        }
        // (a lowering ahead's temporary callee identity names its key there)
        let ckey = crate::jit::lower_ahead_fn_key(callee).unwrap_or_else(|| self.u.fns[callee as usize].key().clone());
        let crate::jit::FnKey::Inst(cd, cargs) = ckey else { return };
        let path = self.u.prog.def_path(cd);
        // a Box of a provided crate's opaque type is one owner: JIT code allocates it, rustc's
        // drop shim runs on the inner value, JIT code frees the box; wrapping and unwrapping it
        // moves no object across (the host's VM slot: take_vm / restore_vm)
        if (path.starts_with("core::boxed::") || path.starts_with("alloc::boxed::")) && cargs.first().is_some_and(|t| matches!(self.u.tcx.tys.kind(*t), TyKind::Adt(ad, a, _) if a.is_empty() && self.u.provided_types.contains_key(ad))) {
            return;
        }
        const RAW: [&str; 9] = [
            "::increment_strong_count",
            "::decrement_strong_count",
            "::from_raw",
            "::into_raw",
            "::from_raw_in",
            "::into_raw_with_allocator",
            "::increment_weak_count",
            "::decrement_weak_count",
            "::assume_init_drop",
        ];
        let std_owner = path.starts_with("alloc::") || path.starts_with("std::") || path.starts_with("core::");
        if std_owner && RAW.iter().any(|r| path.ends_with(r)) {
            // an object of a type no bound fn's signature reaches is JIT code's own, as a value of
            // it built here is (check_provided_built): rustc's side never hands one over. The
            // panic a caller-side trampoline boxed behind a `*mut u8` is freed by the caller's
            // side (script std's ScriptVmCall::resume_if_panicked): its box is of a type of the
            // crate's own (`Caught`), where a `Box<dyn Any + Send>` is shared once an op carries one.
            if cargs.first().is_some_and(|t| self.relax_only_instance(*t)) {
                return;
            }
            let key = crate::provided::key(&self.u.prog, &self.u.tcx, d);
            self.provided_err(krate, format!("`{}` calls `{}` in JIT-compiled code, but `{}` lives in a provided crate: it works an object rustc allocated with Relax's std, whose layout differs: mark it #[relax_api] (an op), or make it generic over the type JIT code allocates (an instance of a generic fn is compiled for its caller's type)", key, path, key));
        }
    }

    fn relax_only_instance(&self, t: TyId) -> bool {
        !self.u.provided_shared_contains(t)
    }

    /// Only called after a refusal: binding already recorded the layout or field-byte failure.
    fn provided_layout_remedy(&self, d: DefId, t: TyId) -> String {
        if let Some(reason) = crate::provided::option_layout_reason(&self.u.prog, &self.u.tcx, t) {
            return reason;
        }
        if self.u.tcx.adts.get(&d).is_some_and(|a| a.is_enum && a.repr_int.is_none() && a.variants.iter().any(|v| !v.fields.is_empty())) {
            return "its data variants have no primitive repr. Mark it #[repr(u8)] so both compilers lay it out alike, or use a fn of the crate".into();
        }
        let reason = self.u.provided_layout_reasons.get(&d).map(String::as_str).unwrap_or("no layout was exported by #[relax_api]");
        if !self.u.provided_types.contains_key(&d) {
            return format!("its layout remains opaque ({}). Mark it #[relax_api(handle)], or use a fn of the crate", reason);
        }
        format!("its layout remains opaque ({}). Use a fn of the crate", reason)
    }

    /// An opaque provided enum (provided.rs; rustc's layout, no tag known to Relax) cannot be
    /// matched on or built by variant in JIT-compiled code, unless its layout and field bytes
    /// agree with rustc's (`provided_rustc_layout`).
    fn check_provided_opaque_enum(&mut self, t: TyId, what: &str) {
        if let TyKind::Adt(d, a, _) = self.kind(t) {
            if a.is_empty() && self.u.provided_types.contains_key(&d) && !self.u.provided_rustc_layout(d) {
                let ts = crate::typeck::type_name(&self.u.prog, &self.u.tcx, t);
                let krate = self.u.prog.def(d).krate;
                let remedy = self.provided_layout_remedy(d, t);
                self.provided_err(krate, format!("`{}` is {} by variant in JIT-compiled code, but it lives in a provided crate (built by rustc into the loader) and {}", ts, what, remedy));
            }
        }
    }

    /// A call or fn pointer of JIT-compiled code naming a fn its provided crate keeps for the
    /// loader's code (`#[relax_api(loader = "..")]`): refused here, at the use, with the crate's
    /// text (the op to call instead, or that the fn is the loader's alone). Compiled from source,
    /// the fn would fail later and further in, at a static its body reaches.
    fn check_loader_only(&mut self, callee: u32) {
        // (a lowering ahead's temporary callee identity names its key there: it has no slot yet)
        let key = crate::jit::lower_ahead_fn_key(callee).unwrap_or_else(|| self.u.fns[callee as usize].key().clone());
        let FnKey::Inst(d, args) = key else { return };
        if !args.is_empty() {
            return;
        }
        let krate = self.u.prog.def(d).krate;
        let Some((_, pc)) = self.u.provided.iter().find(|(k, _)| *k == krate) else { return };
        if pc.loader.is_empty() {
            return;
        }
        let key = crate::provided::key(&self.u.prog, &self.u.tcx, d);
        if let Some(text) = pc.loader.get(key.as_str()) {
            let msg = format!("`{key}` of provided crate `{}` is the loader's alone (#[relax_api(loader)]): {text}", pc.name);
            self.provided_err(krate, msg);
        }
    }

    /// An error of JIT-compiled code reaching into provided crate `krate` the way it cannot
    /// (check_provided_*): also a violation row of the boundary audit when one runs.
    fn provided_err(&mut self, krate: u32, msg: String) {
        let at = self.errors.len();
        self.err(self.pos, msg);
        if crate::boundary::on() {
            if let Some(e) = self.errors.get(at) {
                crate::boundary::note_violation(self.u, krate, self.cur_fn, e);
            }
        }
    }

    fn err(&mut self, pos: u32, mut msg: String) {
        // A provided fn may have a shim but refuse binding: report that reason, not a missing mark.
        if msg.contains("lives in a provided crate") {
            if let crate::jit::FnKey::Inst(d, args) = self.u.fns[self.cur_fn as usize].key().clone() {
                let krate = self.u.prog.def(d).krate;
                if args.is_empty() {
                    if let Some((_, pc)) = self.u.provided.iter().find(|(k, _)| *k == krate) {
                        let name = self.u.prog.syms.str(self.u.prog.crates[krate as usize].name).replace('_', "-");
                        let key = crate::provided::key(&self.u.prog, &self.u.tcx, d);
                        if pc.shims.contains_key(key.as_str()) {
                            let opaque = |a| self.u.provided_types.contains_key(&a);
                            if let Some(reason) = crate::provided::unbound_reason(&self.u.prog, &self.u.tcx, krate, d, &opaque) {
                                msg.push_str(&format!(" (`{}` of {} is #[relax_api] but runs here as JIT code: {}", key, name, reason));
                                if matches!(reason, "signature not C-shaped" | "Option layout mismatch") {
                                    if let Some(t) = crate::provided::first_untrusted_signature_type(&self.u.prog, &self.u.tcx, krate, d, &opaque) {
                                        msg.push_str(&format!(": `{}` does not cross the boundary", crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t)));
                                        let path = crate::provided::untrusted_path(&self.u.prog, &self.u.tcx, krate, t);
                                        if !path.is_empty() {
                                            msg.push_str(&format!(" (at {})", path));
                                        }
                                        if let Some(detail) = crate::provided::option_layout_reason(&self.u.prog, &self.u.tcx, t) {
                                            msg.push_str(&format!(": {}", detail));
                                        }
                                    }
                                }
                                msg.push(')');
                            }
                        } else {
                            msg.push_str(&format!(
                                " (`{}` of {} runs here because it is not marked `#[relax_api]` in that crate: mark it, or call one of the crate's ops)",
                                key,
                                name
                            ));
                        }
                    }
                }
            }
        }
        let prog = &self.u.prog;
        self.errors.push(prog.record_error(self.b.file, pos, "lower", msg));
    }
}

/// Indices (pattern index, field index) for tuple-like patterns with `..`.
fn seq_indices(ast: &Ast, v: &[PatId], n: usize) -> Vec<(usize, u32)> {
    let mut rest = None;
    for (i, p) in v.iter().enumerate() {
        if let Pat::Rest = ast.pat(*p) {
            rest = Some(i);
        }
    }
    let mut out = Vec::new();
    match rest {
        None => {
            for i in 0..v.len() {
                out.push((i, i as u32));
            }
        }
        Some(r) => {
            for i in 0..r {
                out.push((i, i as u32));
            }
            let after = v.len() - r - 1;
            for j in 0..after {
                out.push((r + 1 + j, (n - after + j) as u32));
            }
        }
    }
    out
}

pub fn extend_const(v: i64, it: IntTy) -> i64 {
    match (it.bits, it.signed) {
        (8, true) => v as i8 as i64,
        (8, false) => v as u8 as i64,
        (16, true) => v as i16 as i64,
        (16, false) => v as u16 as i64,
        (32, true) => v as i32 as i64,
        (32, false) => v as u32 as i64,
        _ => v,
    }
}

unsafe fn read_raw(addr: u64, m: Mem) -> u64 {
    let p = addr as *const u8;
    match m {
        Mem::Int(1, _) => *p as u64,
        Mem::Int(2, _) => (p as *const u16).read_unaligned() as u64,
        Mem::Int(4, _) | Mem::F32 => (p as *const u32).read_unaligned() as u64,
        _ => (p as *const u64).read_unaligned(),
    }
}

fn strip_num(text: &str) -> String {
    let mut s = String::new();
    for c in text.chars() {
        if c != '_' {
            s.push(c);
        }
    }
    for suf in ["f32", "f64"] {
        if let Some(x) = s.strip_suffix(suf) {
            return x.to_string();
        }
    }
    // integer-typed suffixes never reach floats; strip anyway
    s
}
