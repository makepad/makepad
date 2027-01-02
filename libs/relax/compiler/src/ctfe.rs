// ported from N:rustc_mir_build/src/builder/expr/as_rvalue.rs @8d1a764 (division/remainder checks)
//! Constant initializers as data. A const/static whose initializer is built from literals,
//! tuples, arrays, struct and enum constructors, references (promoted into data), other
//! constants, layout queries and calls of simple `const fn`s is evaluated here, on its type-checked body,
//! straight into the bytes of its layout -- no lowering, optimisation or code generation of
//! an initializer function that runs once. Lookup tables (unicode properties, OpenType
//! language tags) are the common case. Anything outside this subset returns None and the
//! initializer is compiled and run, or, for a target whose code cannot run here, interpreted with
//! a model of memory (jit/link.rs run_init), so the subset only decides speed, never semantics.
//! Pointers in the result address the unit's stable data, static storage, or permanent function entries.
//! A mutable argument can lend a local's bytes to a const fn without exposing a pointer to
//! interpreter storage.

#![cfg_attr(any(relax, relax_unwind), relax(hot))]

use crate::ast::{BinOp, ExprId, ExprKind, ItemKind, LitKind, Stmt, UnOp};
use crate::jit::Unit;
use crate::program::{DefId, DefKind, Prim};
use crate::typeck::{Body, Coerce, Res};
use crate::types::{TyId, TyKind};
use relax_types::ast_visit::{walk_pat, Visitor};

/// Steps (expressions evaluated) per initializer before giving up: tables are large but
/// straight-line; a runaway (deep recursion through const fns) falls back to the JIT.
const STEP_BUDGET: u32 = 4_000_000;
const CALL_DEPTH: u32 = 32;

thread_local! {
    /// the constants whose data this thread's nested evaluations are reading (const_data)
    static CONSTS_READING: std::cell::RefCell<Vec<(crate::program::DefId, Vec<TyId>)>> = Default::default();
    /// Most recent CTFE failure reason on this thread (for target-only AOT diagnostics).
    static LAST_REASON: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn last_failure() -> Option<String> {
    LAST_REASON.with(|r| r.borrow().clone())
}

/// Why the interpreter had no value either, after this evaluator's own reason.
pub(crate) fn add_failure(why: &str) {
    LAST_REASON.with(|r| {
        let mut r = r.borrow_mut();
        *r = Some(match r.take() { Some(first) => format!("{first}; {why}"), None => why.to_string() });
    });
}

/// The function a function item is reified to.
enum Reified { /** a slot's entry */ Slot(u32), /** a C function, only its name known (ahead of time) */ Foreign(DefId) }

/// The callable address and the symbol of the function of FnDef type `t`, as a reified function item has it.
pub(crate) fn fn_address(u: &mut Unit, t: TyId) -> Option<(u64, relax_backend::rir::Sym)> {
    Some(match Ctx::new(u, false).reify(t)? {
        Reified::Slot(id) => { let at = u.entry(id); (at, u.syms.intern(crate::syms::SymKind::Thunk(id), at)) }
        Reified::Foreign(d) => (u.aot_foreign_addr(d), u.aot_foreign_sym(d)),
    })
}

/// A value's bytes. Up to 16 of them (unit, scalars, thin and wide pointers) are held inline:
/// evaluating a scalar expression allocates nothing.
#[derive(Clone)]
enum Val {
    Inline { len: u8, buf: [u8; 16] },
    Heap(Box<[u8]>),
}

impl Val {
    const UNIT: Val = Val::Inline { len: 0, buf: [0; 16] };

    fn zeroed(n: usize) -> Val {
        if n <= 16 { Val::Inline { len: n as u8, buf: [0; 16] } } else { Val::Heap(vec![0u8; n].into_boxed_slice()) }
    }

    fn of(bytes: &[u8]) -> Val {
        if bytes.len() > 16 { return Val::Heap(bytes.into()); }
        let mut buf = [0u8; 16];
        buf[..bytes.len()].copy_from_slice(bytes);
        Val::Inline { len: bytes.len() as u8, buf }
    }

    fn byte(x: u8) -> Val {
        Val::Inline { len: 1, buf: (x as u128).to_le_bytes() }
    }

    fn word(x: u64) -> Val {
        Val::Inline { len: 8, buf: (x as u128).to_le_bytes() }
    }

    /// A wide pointer: address, then length or vtable.
    fn wide(a: u64, metadata: u64) -> Val {
        Val::Inline { len: 16, buf: (a as u128 | (metadata as u128) << 64).to_le_bytes() }
    }

    /// The low `n` bytes of `x` (an integer of at most 16 bytes).
    fn int(x: i128, n: usize) -> Val {
        Val::Inline { len: n as u8, buf: x.to_le_bytes() }
    }
}

impl std::ops::Deref for Val {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Val::Inline { len, buf } => &buf[..*len as usize],
            Val::Heap(b) => b,
        }
    }
}

impl std::ops::DerefMut for Val {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        match self {
            Val::Inline { len, buf } => &mut buf[..*len as usize],
            Val::Heap(b) => b,
        }
    }
}

impl From<Vec<u8>> for Val {
    fn from(v: Vec<u8>) -> Val {
        if v.len() > 16 { Val::Heap(v.into_boxed_slice()) } else { Val::of(&v) }
    }
}

impl From<Val> for Vec<u8> {
    fn from(v: Val) -> Vec<u8> {
        match v {
            Val::Inline { .. } => v.to_vec(),
            Val::Heap(b) => b.into_vec(),
        }
    }
}

enum Flow {
    Return(Val),
    Break(Option<Val>),
    Continue,
}

/// Core's wrapping and overflowing integer methods compute their low bits with a plain
/// operator: `op` in a body of `receiver`'s impl wraps.
#[derive(Clone, Copy)]
struct CoreArith {
    op: BinOp,
    receiver: TyId,
    overflowing_mul: bool,
}

#[derive(Default)]
struct Env {
    locals: Vec<Option<Val>>,
    // A borrowed parameter has no address in locals. Indexing, matching
    // and forwarding it to another const fn access the lent bytes.
    borrows: Vec<(usize, Val)>,
    arith: Option<CoreArith>,
}

impl Env {
    fn borrowed(&self, li: usize) -> bool {
        self.borrows.iter().any(|(i, _)| *i == li)
    }

    fn storage(&mut self, li: usize) -> Option<&mut Val> {
        if let Some((_, bytes)) = self.borrows.iter_mut().find(|(i, _)| *i == li) { return Some(bytes); }
        self.locals.get_mut(li)?.as_mut()
    }
}

/// Takes the values out of the locals a pattern binds.
struct Unset<'a> {
    ast: &'a crate::ast::Ast,
    b: &'a Body,
    env: &'a mut Env,
}

impl<'a> Visitor<'a> for Unset<'a> {
    fn ast(&self) -> &'a crate::ast::Ast { self.ast }
    fn pat(&mut self, p: crate::ast::PatId) {
        if let Some(local) = self.b.pat_local.get(&p.0).and_then(|&li| self.env.locals.get_mut(li as usize)) { *local = None; }
        walk_pat(self, p);
    }
}

/// A mutable argument lends its bytes. A pattern can inspect them
/// through match ergonomics without materializing a target address.
enum Scrutinee {
    Value(Val, TyId),
    Borrowed(Val, TyId),
}

/// Pattern matching reads a snapshot. A shared reference binding must point at
/// the original object, never the snapshot or a by-value temporary.
#[derive(Clone, Copy)]
struct PatPlace<'a> {
    val: &'a [u8],
    ty: TyId,
    addr: Option<u64>,
}

impl<'a> PatPlace<'a> {
    fn field(self, off: usize, size: usize, ty: TyId) -> Option<Self> {
        let val = self.val.get(off..off.checked_add(size)?)?;
        let addr = self.addr.and_then(|p| p.checked_add(off as u64));
        Some(Self { val, ty, addr })
    }
}

struct BorrowArg {
    index: usize,
    local: usize,
    ty: TyId,
}

/// The intrinsics the evaluator answers.
#[derive(Clone, Copy, PartialEq)]
enum Intrinsic {
    FabsF32, FabsF64, SliceLen, SlicePtr, StrAsBytes, SliceFromRaw, Zeroed, NullMut, Forget, BlackBox,
    Transmute, OverflowChecks, NeedsDrop, IsCopy, IsFreeze, IsPrimitiveScalar, PtrIsNull, PtrAdd, PtrSub,
    ArithOffset, PtrOffsetFrom, PtrRead, DiscriminantValue, Ctpop, Ctlz, Cttz, Bswap, Bitreverse, MulHi,
    SizeOfVal, AlignOfVal, FloatBits, SizeOf, AlignOf,
}

impl Intrinsic {
    fn named(name: &str) -> Option<Intrinsic> {
        Some(match name {
            "fabs_f32" => Intrinsic::FabsF32,
            "fabs_f64" => Intrinsic::FabsF64,
            "slice_len" => Intrinsic::SliceLen,
            "slice_ptr" => Intrinsic::SlicePtr,
            "str_as_bytes" => Intrinsic::StrAsBytes,
            "slice_from_raw" | "slice_from_raw_mut" | "str_from_raw" => Intrinsic::SliceFromRaw,
            "zeroed" => Intrinsic::Zeroed,
            "null_mut" => Intrinsic::NullMut,
            "forget" => Intrinsic::Forget,
            "black_box" => Intrinsic::BlackBox,
            "transmute" => Intrinsic::Transmute,
            "overflow_checks" => Intrinsic::OverflowChecks,
            "needs_drop" => Intrinsic::NeedsDrop,
            "is_copy" => Intrinsic::IsCopy,
            "is_freeze" => Intrinsic::IsFreeze,
            "is_primitive_scalar" => Intrinsic::IsPrimitiveScalar,
            "ptr_is_null" => Intrinsic::PtrIsNull,
            "ptr_add" | "ptr_add_mut" => Intrinsic::PtrAdd,
            "ptr_sub" => Intrinsic::PtrSub,
            "arith_offset" => Intrinsic::ArithOffset,
            "ptr_offset_from" => Intrinsic::PtrOffsetFrom,
            "ptr_read" => Intrinsic::PtrRead,
            "discriminant_value" => Intrinsic::DiscriminantValue,
            "ctpop" => Intrinsic::Ctpop,
            "ctlz" => Intrinsic::Ctlz,
            "cttz" => Intrinsic::Cttz,
            "bswap" => Intrinsic::Bswap,
            "bitreverse" => Intrinsic::Bitreverse,
            "mul_hi" => Intrinsic::MulHi,
            "size_of_val" => Intrinsic::SizeOfVal,
            "align_of_val" => Intrinsic::AlignOfVal,
            "from_bits_f32" | "from_bits_f64" | "to_bits_f32" | "to_bits_f64" => Intrinsic::FloatBits,
            "size_of" => Intrinsic::SizeOf,
            "align_of" => Intrinsic::AlignOf,
            _ => return None,
        })
    }
}

/// A `const fn` body that is one operation on its parameters in their order (core's
/// `wrapping_mul`, `<[T]>::len`): a call evaluates it on the arguments, with no frame.
#[derive(Clone, Copy)]
enum Leaf {
    /// a built-in binary operator on operands of these types
    Binary(BinOp, TyId, TyId),
    /// a call of this function and generic arguments, of this type
    Call(crate::program::DefId, crate::types::TyList, TyId),
}

/// A checked `const fn` instance: its body and what every call of it needs from its signature.
struct ConstFn {
    body: std::sync::Arc<Body>,
    block: crate::ast::BlockId,
    has_self: bool,
    param_tys: Option<Vec<TyId>>,
    arith: Option<CoreArith>,
    leaf: Option<Leaf>,
    /// the evaluation's certificate names the body once
    noted: std::cell::Cell<bool>,
}

enum CalleeKind {
    Intrinsic(Intrinsic),
    Fn(ConstFn),
}

/// A call target, resolved once per evaluation (generic arguments region-erased for a `const fn`).
struct Callee {
    def: crate::program::DefId,
    gargs: Vec<TyId>,
    kind: CalleeKind,
}

struct Ctx<'a> {
    u: &'a mut Unit,
    steps: u32,
    depth: u32,
    trace: bool,
    reason: Option<String>,
    flow: Option<Flow>,
    /// The call targets by what their call sites name: definition, generic arguments, and
    /// whether instance dispatch resolves them. They hold while `epoch` is the collect epoch.
    callees: crate::fxhash::HashMap<(crate::program::DefId, crate::types::TyList, bool), std::rc::Rc<Callee>>,
    epoch: u64,
    /// The constants this evaluation read, by path definition and arguments: their data.
    consts: crate::fxhash::HashMap<(crate::program::DefId, crate::types::TyList), u64>,
    /// Trait objects constructed by this evaluation. A failed attempt makes none.
    vtables: Vec<u64>,
    /// Complete layouts by type, direct-mapped.
    layouts: [Option<(TyId, &'static crate::layout::Layout)>; 64],
    /// Locals and argument lists of returned calls, for the next ones.
    spare_locals: Vec<Vec<Option<Val>>>,
    spare_args: Vec<Vec<Val>>,
}

impl<'a> Ctx<'a> {
    fn new(u: &'a mut Unit, trace: bool) -> Self {
        let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
        Ctx { u, steps: 0, depth: 0, trace, reason: None, flow: None, callees: Default::default(), epoch, consts: Default::default(),
            vtables: Vec::new(), layouts: [None; 64], spare_locals: Vec::new(), spare_args: Vec::new() }
    }

    fn commit_vtables(&self, parent: Option<u32>) {
        // A constant already contains the trait object, so no generated
        // instruction will set its made cell. Record the promoting slot too.
        for &addr in &self.vtables {
            self.u.syms.set_made(self.u.data_sym(addr));
        }
        if let Some(slot) = parent { self.u.note_vtable_makers(&self.vtables, slot); }
    }
}

pub(crate) fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_CTFE_TRACE").is_some())
}

/// Evaluates const/static `d` (instance `args`) into `buf` (its layout's size). Returns false
/// (nothing reliable written) when the initializer is outside the subset.
pub fn eval_into(u: &mut Unit, d: crate::program::DefId, args: &[TyId], buf: u64) -> bool {
    let Some(v) = eval_bytes(u, d, args) else {
        return false;
    };
    unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), buf as *mut u8, v.len()) };
    true
}

fn eval_bytes(u: &mut Unit, d: crate::program::DefId, args: &[TyId]) -> Option<Val> {
    let options = &u.prog.session.clone().options;
    let _mem = crate::memstat::tag(crate::memstat::Tag::Ctfe);
    LAST_REASON.with(|r| *r.borrow_mut() = None);
    if off(options) || u.ptr_bytes() != 8 {
        return None;
    }
    let init = relax_types::const_eval::const_body(&u.prog, d)?;
    let t = u.tcx.tys.subst_erasing_regions(u.tcx.const_ty(&u.prog, d)?, args);
    let epoch = u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
    let body = match check_quiet(u, d, args) {
        Ok(b) => b,
        Err(why) => {
            LAST_REASON.with(|r| *r.borrow_mut() = Some(why));
            return None;
        }
    };
    let epoch = Some(epoch);
    if let Some(f) = u.prog.exec_profile_file(body.file) { f.note(crate::exec_profile::CTFE); }
    let trace = trace_on() || u.interpreted_initializers_only();
    let mut cx = Ctx::new(u, trace);
    let mut env = Env { arith: cx.core_arith(body.def), ..Env::default() };
    let v = match cx.eval(&body, &mut env, init) {
        Some(v) => v,
        None => {
            if let Some(reason) = &cx.reason {
                LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
            }
            if trace_on() {
                eprintln!("ctfe: fallback {}: {}", cx.u.prog.def_path(d), cx.reason.as_deref().unwrap_or("unsupported initializer"));
            }
            if !cx.u.interpreted_initializers_only() {
                crate::jit::ctfe_fallback_body(cx.u, epoch, body);
            }
            return None;
        }
    };
    let size = cx.size(t) as usize;
    if v.len() != size {
        let msg = format!("value size {}, layout size {}", v.len(), size);
        LAST_REASON.with(|r| *r.borrow_mut() = Some(msg.clone()));
        if trace_on() { eprintln!("ctfe: fallback {}: {msg}", cx.u.prog.def_path(d)); }
        if !cx.u.interpreted_initializers_only() {
            crate::jit::ctfe_fallback_body(cx.u, epoch, body);
        }
        return None;
    }
    // A named initializer is the maker even when it never needed native
    // code. Reload must be able to distinguish removed and surviving makers.
    let maker = (!cx.vtables.is_empty() && options.live && !cx.u.interpreted_initializers_only()
        && matches!(cx.u.prog.def(d).kind, DefKind::Static | DefKind::Const | DefKind::AssocConst))
        .then(|| cx.u.fn_id(crate::jit::FnKey::Inst(d, args.to_vec())));
    cx.commit_vtables(maker);
    Some(v)
}

/// Evaluates the inline const block `bl` of the (instantiated) body `body` to the bytes of its
/// value of type `t`; None outside the subset (lowering then runs the block).
pub fn eval_const_block(u: &mut Unit, body: &Body, bl: crate::ast::BlockId, t: TyId) -> Option<Vec<u8>> {
    if off(&u.prog.session.clone().options) || u.ptr_bytes() != 8 {
        return None;
    }
    let trace = trace_on() || u.interpreted_initializers_only();
    let mut cx = Ctx::new(u, trace);
    let pos = cx.u.prog.files[body.file as usize].ast.block(bl).lo;
    if let Some(v) = cx.offset_of(body, pos, bl) {
        return (v.len() == cx.size(t) as usize).then(|| v.into());
    }
    let mut env = Env { arith: cx.core_arith(body.def), ..Env::default() };
    let v = cx.block(body, &mut env, bl).or_else(|| {
        if let Some(reason) = &cx.reason {
            LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
        }
        None
    })?;
    if v.len() != cx.size(t) as usize { return None; }
    cx.commit_vtables(None);
    Some(v.into())
}

/// Evaluates a `const fn` call directly via pure CTFE (used for `global_asm!` `const` operands).
#[cfg(any(test, feature = "cross-backends"))]
pub(crate) fn eval_const_fn_call(
    u: &mut Unit,
    d: crate::program::DefId,
    gargs: Vec<TyId>,
    args: Vec<Vec<u8>>,
    ret: TyId,
) -> Option<Vec<u8>> {
    let trace = trace_on() || u.interpreted_initializers_only();
    LAST_REASON.with(|r| *r.borrow_mut() = None);
    let mut cx = Ctx::new(u, trace);
    let gargs = cx.u.tcx.tys.mk_list(&gargs);
    let r = cx.call_const_fn(d, gargs, false, args.into_iter().map(Val::from).collect(), ret, &mut Env::default(), &[]);
    if r.is_none() {
        if let Some(reason) = &cx.reason {
            LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
        }
    }
    let v = r?;
    cx.commit_vtables(None);
    Some(v.into())
}

/// Builds the byte representation of a fieldless struct or enum variant (for `global_asm!` operands).
#[cfg(feature = "cross-backends")]
pub(crate) fn eval_unit_adt(u: &mut Unit, ty: TyId, vi: u32) -> Option<Vec<u8>> {
    let mut cx = Ctx::new(u, false);
    cx.build_adt(ty, vi, Vec::new()).map(Vec::from)
}

/// Is `pos` of file `file` in an `offset_of!` expansion? Its inline const is answered from the
/// layout (Ctx::offset_of), in a const and in a fn body alike.
pub(crate) fn in_offset_of(prog: &crate::program::Program, file: u32, pos: u32) -> bool {
    let file = &prog.files[file as usize];
    let expansions = file.part_at(pos).map_or(&file.exp_map, |p| &p.exp_map);
    let Some((_, (_, end, call))) = crate::origin_table::OSegRef::from(expansions).floor(pos) else { return false };
    if pos >= end { return false; }
    let invocation = file.bytes(call, u32::MAX);
    let Some(bang) = invocation.iter().position(|c| *c == b'!') else { return false };
    std::str::from_utf8(&invocation[..bang]).ok().and_then(|s| s.rsplit("::").next()).is_some_and(|s| s.trim() == "offset_of")
}

/// An already validated promoted rvalue. Reification uses fn_pointer's permanent JIT entries.
pub fn eval_promoted(u: &mut Unit, body: &Body, e: ExprId, t: TyId) -> Option<Vec<u8>> {
    eval_promoted_for(u, body, e, t, None)
}

pub(crate) fn eval_promoted_for(u: &mut Unit, body: &Body, e: ExprId, t: TyId, parent: Option<u32>) -> Option<Vec<u8>> {
    if off(&u.prog.session.clone().options) || u.ptr_bytes() != 8 { return None; }
    let trace = trace_on() || u.interpreted_initializers_only();
    LAST_REASON.with(|r| *r.borrow_mut() = None);
    let mut cx = Ctx::new(u, trace);
    let mut env = Env { arith: cx.core_arith(body.def), ..Env::default() };
    let v = match cx.eval(body, &mut env, e) {
        Some(v) => v,
        None => {
            if let Some(reason) = &cx.reason {
                LAST_REASON.with(|r| *r.borrow_mut() = Some(reason.clone()));
            }
            return None;
        }
    };
    if v.len() != cx.size(t) as usize { return None; }
    cx.commit_vtables(parent);
    Some(v.into())
}

/// A successful N01 body is complete: constant queries resolve synchronously or unwind.
/// A body with errors or deferred misses names its first one.
fn check_quiet(u: &mut Unit, d: crate::program::DefId, args: &[TyId]) -> Result<std::sync::Arc<Body>, String> {
    let _o = crate::clock::origin("ctfe");
    let b = std::sync::Arc::new(crate::typeck::instantiate_body(
        &crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &crate::tcx::EvalState::new()),
        &u.prog, &u.tcx, d, args));
    if let Some(e) = b.errors.first().or(b.deferred_misses.first().map(|(_, m)| m)) {
        return Err(format!("{}: {e}", u.prog.def_path(d)));
    }
    Ok(b)
}

/// RELAX_CTFE=check: evaluate here AND compile and run the initializer, compare the two values
/// by type (pointers by what they point to, padding ignored); a difference is reported.
pub fn check_mode(options: &crate::options::Options) -> bool {
    options.ctfe == crate::options::Ctfe::Check
}

/// Do the values at `a` and `b` of type `t` mean the same? (for check_mode)
pub fn same_value(u: &mut Unit, t: TyId, a: u64, b: u64, depth: u32) -> bool {
    if depth > 16 {
        return true;
    }
    // N:rustc_ty_utils/src/layout.rs:63-75: the inspected type is the
    // normalized layout type, not the unevaluated array-length alias.
    let t = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t);
    let l = u.layout_of(t);
    let bytes = |p: u64, n: usize| unsafe { std::slice::from_raw_parts(p as *const u8, n) };
    let rd = |p: u64| unsafe { (p as *const u64).read_unaligned() };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Ptr(..) => {
            let size = l.size as usize;
            bytes(a, size) == bytes(b, size)
                || (matches!(size, 8 | 16)
                    && (size == 8 || rd(a + 8) == rd(b + 8))
                    && same_target(u, rd(a), rd(b), depth))
        }
        TyKind::Ref(_, inner, _) => {
            let (pa, pb) = (rd(a), rd(b));
            match u.tcx.tys.kind(inner).clone() {
                TyKind::Str => {
                    let (na, nb) = (rd(a + 8), rd(b + 8));
                    na == nb && (na == 0 || bytes(pa, na as usize) == bytes(pb, nb as usize))
                }
                TyKind::Slice(et) => {
                    let (na, nb) = (rd(a + 8), rd(b + 8));
                    if na != nb {
                        return false;
                    }
                    let es = u.layout_of(et).size as u64;
                    (0..na).all(|i| same_value(u, et, pa + i * es, pb + i * es, depth + 1))
                }
                TyKind::Dyn(..) => pa == pb && rd(a + 8) == rd(b + 8),
                _ => {
                    if pa == 0 || pb == 0 || u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &mut u.tcx, inner) {
                        return pa == pb;
                    }
                    pa == pb || same_value(u, inner, pa, pb, depth + 1)
                }
            }
        }
        TyKind::Array(et, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys).expect("normalized array length");
            let es = u.layout_of(et).size as u64;
            (0..n.min(1 << 24)).all(|i| same_value(u, et, a + i * es, b + i * es, depth + 1))
        }
        TyKind::Tuple(ts) => u.tcx.tys.list(ts).to_vec().into_iter().enumerate().all(|(i, ft)| {
            let off = l.fields.get(i).copied().unwrap_or(0) as u64;
            same_value(u, ft, a + off, b + off, depth + 1)
        }),
        TyKind::Adt(d, args, _) => {
            let adt = match u.tcx.adts.get(&d).cloned() {
                Some(x) => x,
                None => return bytes(a, l.size as usize) == bytes(b, l.size as usize),
            };
            if adt.is_union {
                return bytes(a, l.size as usize) == bytes(b, l.size as usize);
            }
            let vi = if adt.is_enum {
                // same tag bytes, then that variant's fields
                if let Some((toff, relax_backend::rir::Mem::Int(n, _))) = l.tag {
                    if bytes(a + toff as u64, n as usize) != bytes(b + toff as u64, n as usize) {
                        return false;
                    }
                    let mut raw = [0u8; 16];
                    raw[..n as usize].copy_from_slice(bytes(a + toff as u64, n as usize));
                    let Some(disc) = crate::lower::decode_tag_const(u, i128::from_le_bytes(raw), &l, &adt) else { return false; };
                    match adt.discriminants(&u.tcx, &u.prog).iter().position(|(_, v)| v.signed_value() == disc) {
                        Some(v) => v,
                        None => return true,
                    }
                } else {
                    0
                }
            } else {
                0
            };
            let fields = match adt.variants.get(vi) {
                Some(v) => v.fields.clone(),
                None => return true,
            };
            // (the value of a OnceLock both sides leave incomplete is uninitialized: only its state compares)
            let incomplete = !adt.is_enum && is_incomplete_once_lock(u, d, &l, a) && is_incomplete_once_lock(u, d, &l, b);
            for fi in 0..if incomplete { 1 } else { fields.len() } {
                let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args));
                let off = if adt.is_enum { l.variant_fields.get(vi).and_then(|v| v.get(fi)).copied() } else { l.fields.get(fi).copied() };
                let off = match off {
                    Some(o) => o as u64,
                    None => continue,
                };
                if !same_value(u, ft, a + off, b + off, depth + 1) {
                    return false;
                }
            }
            true
        }
        _ => bytes(a, l.size as usize) == bytes(b, l.size as usize),
    }
}

/// Two raw pointers to the same value in different data objects (check_mode): CTFE and the code
/// give io::Error's bit-packed Repr separate copies of the same SimpleMessage. The same offset in
/// objects of one length keeps the pointer's tag bits; the objects' contents then compare as values.
/// A raw pointer can dangle (MAP_FAILED, null, a function address): only data objects are read.
fn same_target(u: &mut Unit, pa: u64, pb: u64, depth: u32) -> bool {
    use crate::syms::DataKind::Typed;
    let Some((sa, la, _, _)) = u.syms.object_of(pa) else { return false };
    let Some((sb, lb, _, _)) = u.syms.object_of(pb) else { return false };
    if pa - sa != pb - sb || la != lb {
        return false;
    }
    if depth > 16 {
        return true;
    }
    if let (Typed(ta), Typed(tb)) = (u.syms.kind_at(sa), u.syms.kind_at(sb)) {
        if ta == tb {
            return u.layout_of(ta).size as u64 <= la && same_value(u, ta, sa, sb, depth + 1);
        }
    }
    let bytes = |start: u64| unsafe { std::slice::from_raw_parts(start as *const u8, la as usize) };
    let (a, b) = (bytes(sa), bytes(sb));
    if sa % 8 != sb % 8 {
        return a == b;
    }
    let prefix = a.as_ptr().align_offset(8).min(a.len());
    let (words_a, tail_a) = a[prefix..].as_chunks::<8>();
    let (words_b, tail_b) = b[prefix..].as_chunks::<8>();
    a[..prefix] == b[..prefix] && tail_a == tail_b && words_a.iter().zip(words_b).all(|(wa, wb)| {
        wa == wb || same_target(u, u64::from_ne_bytes(*wa), u64::from_ne_bytes(*wb), depth + 1)
    })
}

const MASK_ARRAY_CAP: usize = 1 << 20;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_initializers_are_interpreted() {
        isolated_test!(target_initializers_are_interpreted);
        use crate::jit::cache_target::MakepadOsTarget;
        let dir = std::env::temp_dir().join(format!("relax-ctfe-target-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname='const_eval'\nversion='0.1.0'\nedition='2021'\n[lib]\npath='lib.rs'\n[workspace]\n").unwrap();
        std::fs::write(dir.join("lib.rs"), r#"#![no_std]
            #[repr(C)] pub struct Key { low: u64, high: u64 }
            impl Key {
                const fn of_path(path: &str) -> Self {
                    let bytes = path.as_bytes();
                    let mut h = 1u128 << 127;
                    let mut i = 0;
                    while i < bytes.len() {
                        h ^= bytes[i] as u128;
                        h = h.wrapping_mul(0x100000001b3);
                        i += 1;
                    }
                    Self { low: h as u64, high: (h >> 64) as u64 }
                }
            }
            pub fn key() -> Key {
                const KEY: Key = Key::of_path(concat!(module_path!(), "::key"));
                KEY
            }
            pub struct Tag(u8);
            impl Tag {
                const EMPTY: Self = Self(8);
                const fn bits(&self) -> u64 { ((self.0 as u64) << 40) | 0xFFFF_0000_0000_0000 }
            }
            pub struct Value(u64);
            impl Value {
                const EMPTY_BITS: u64 = Tag::EMPTY.bits();
                pub const EMPTY_VALUE: Value = Value(Self::EMPTY_BITS);
            }
            #[repr(C)] pub struct Pair { left: u16, right: u16 }
            impl Pair { const fn field(&self) -> u16 { self.right } }
            pub const FIELD: u16 = Pair { left: 3, right: 7 }.field();
            pub const DELTA: i8 = 127i8.wrapping_add(1).wrapping_sub(1);
            pub enum Outer { Nested(Inner), Empty }
            pub enum Inner { A, B }
            impl Outer {
                const fn tag(&self) -> u8 {
                    match self {
                        Self::Nested(inner) => match inner { Inner::A => 1, Inner::B => 2 },
                        Self::Empty => 0,
                    }
                }
            }
            pub const TAG: u8 = Outer::Nested(Inner::B).tag();
            const fn project(pair: &Pair) -> (&Pair, &u16) {
                match pair { Pair { right, .. } => (pair, right) }
            }
            pub const PROJECT: (&Pair, &u16) = project(&Pair { left: 3, right: 7 });
            pub struct Owned(&'static Pair);
            const fn from_owned(v: Owned) -> &'static u16 {
                match v { Owned(Pair { right, .. }) => right }
            }
            pub const INNER_REF: u16 = *from_owned(Owned(&Pair { left: 2, right: 9 }));
            const fn from_array(v: &[u16; 2]) -> &u16 {
                match v { [_, last] => last }
            }
            pub const ARRAY_REF: u16 = *from_array(&[3, 11]);
            impl Pair {
                const fn project_ptr(&self) -> *const u16 {
                    match self { Pair { right, .. } => right as *const u16 }
                }
            }
            pub const LOCAL_RAW: *const u16 = {
                let p = Pair { left: 3, right: 7 };
                p.project_ptr()
            };
            pub const LOCAL_REF: u16 = {
                let pair = Pair { left: 3, right: 7 };
                match pair { Pair { ref right, .. } => *right }
            };
            pub const MUT_REF: u16 = {
                let mut pair = Pair { left: 3, right: 7 };
                match &mut pair { Pair { right, .. } => *right }
            };
            pub const SLOPE: f64 = core::f64::consts::SQRT_2 - 1.0;
            pub const ROUNDED: f32 = ((1u64 << 63) + (1u64 << 39) + 1) as f32;
            pub const IEEE: bool = (16777216.0f32 + 1.0) - 16777216.0 == 0.0
                && (-5.5f64 % 2.0).abs() == 1.5 && 1.0f32 / -0.0 < 0.0
                && f64::NAN != f64::NAN && !(f32::NAN >= 0.0);
            pub const CASTS: bool = (300.5f32 as u8) == 255 && (-300.0f64 as i8) == -128
                && (f64::NAN as i32) == 0 && ((-1.25f32 as f64) * 2.0) as f32 == -2.5;
            pub const PRODUCT: u64 = 0xffff_ffff_ffff_ffffu64.overflowing_mul(0xd6e8_feb8_6659_fd93).0;
            pub const FLAGS: bool = (1u64 << 63).overflowing_mul(2).1 && !3u64.overflowing_mul(7).1
                && 255u8.overflowing_add(2).1 && 0u8.overflowing_sub(1).1 && 1u8.overflowing_neg().1;
            pub const SIGNED: i64 = (-3i64).overflowing_mul(2).0;
            const fn overflowing_mul(a: u64, b: u64) -> u64 { a * b }
            pub const NORMAL: u64 = overflowing_mul(1 << 63, 2);
            pub const MODE: usize = if cfg!(any(makepad_os, target_os = "ios")) { 9 } else { 4 };
            pub const COUNT: usize = match () {
                _ if cfg!(target_arch = "x86_64") => 1,
                _ if cfg!(all(target_os = "linux", target_arch = "aarch64")) => 3,
                _ => 2,
            };
            const fn copy<const N: usize>(s: &[u8]) -> [u8; N] {
                assert!(s.len() == N);
                let mut out = [0; N];
                let mut i = 0;
                while i < N {
                    out[i] = s[i];
                    i += 1;
                }
                out
            }
            pub const COPY: [u8; 3] = copy(b"abc");
            const fn suffix(s: &[u8]) -> bool {
                matches!(s, [b'<', mid @ .., b'>'] if matches!(mid, [b'x']))
            }
            pub const SUFFIX: bool = suffix(b"<x>") && !suffix(b"<>") && !suffix(b"<") && !suffix(b"<y>");
            const fn increment<const N: usize>(mut a: [u8; N]) -> [u8; N] {
                let mut i = 0;
                a[i] += { i += 1; 2 };
                a
            }
            pub const INDEX: [u8; 2] = increment([0; 2]);
            const WIDTH: usize = 2;
            type Grid = [[u16; WIDTH]; 2];
            const fn row(grid: &mut Grid, i: usize, n: u16) {
                grid[i][0] = n;
                grid[i][1] = grid[i][0] + 1;
            }
            const fn fill(grid: &mut Grid, i: usize) { row(grid, i, 5); }
            const fn table(i: usize) -> Grid {
                let mut grid: Grid = [[0; WIDTH]; 2];
                fill(&mut grid, i);
                row(&mut grid, 0, 2);
                grid
            }
            pub static GRID: Grid = table(1);
            pub const BAD_GRID: Grid = table(2);
            const fn measure(dst: &mut Option<&mut [u8]>, src: &str) -> usize {
                if let Some(buf) = dst { buf[0] = 1; }
                src.as_bytes().len()
            }
            const fn capacity(mut dst: Option<&mut [u8]>) -> usize {
                measure(&mut dst, "abc") + measure(&mut dst, "de")
            }
            pub const CAPACITY: usize = capacity(None);
            const LIMIT: i32 = 9999;
            pub static INCLUSIVE: core::ops::RangeInclusive<i32> = 1970..=LIMIT;
            pub const CONSTRUCTED: core::ops::RangeInclusive<i32> = core::ops::RangeInclusive::new(1970, LIMIT);
            pub const BOUNDS: [u8; 5] = [(1u8..2).start, (1u8..2).end, (3u8..).start, (..4u8).end, (..=5u8).end];
            pub const FULL: core::ops::RangeFull = ..;
            type Callback = fn(u32) -> u32;
            static TABLE: [Callback; 3] = [identity, identity, identity];
            pub static ALL: &[Callback] = &TABLE[..];
            pub static LEFT: &[Callback] = TABLE.split_at(1).0;
            pub static RIGHT: &[Callback] = TABLE.split_at(1).1;
            pub static MIDDLE: &[Callback] = &TABLE[1..2];
            pub static HEAD: &[Callback] = &TABLE[..=1];
            pub static TAIL: &[Callback] = &TABLE[1..=2];
            pub static EMPTY_TAIL: &[Callback] = &TABLE[3..];
            pub const REVERSED: &[Callback] = &TABLE[2..1];
            pub const PAST_END: &[Callback] = &TABLE[..4];
            pub const OVERFLOW: &[Callback] = &TABLE[..=usize::MAX];
            const fn address(grid: &mut Grid) -> *mut Grid { grid }
            pub const LOCAL_ADDRESS: *mut Grid = {
                let mut grid: Grid = [[0; WIDTH]; 2];
                address(&mut grid)
            };
            const fn wrapping_mul(a: u128, b: u128) -> u128 { a * b }
            pub const CHECKED: u128 = wrapping_mul(1 << 127, 3);
            pub const INDIRECT: u128 = CHECKED;
            const fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
                let mut at = 0;
                while at < bytes.len() {
                    hash ^= bytes[at] as u64;
                    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                    at += 1;
                }
                hash
            }
            pub const FNV: u64 = fnv(fnv(0xcbf2_9ce4_8422_2325, &[0x5a; 65536]), b"tail");
            const STEP: u32 = 3;
            const fn steps(n: u32) -> u32 {
                let mut total = 0;
                let mut i = 0;
                while i < n {
                    total += match i % 4 {
                        r if r == 0 => STEP,
                        r @ 1 if total > 1000 => r,
                        r => r + 1,
                    };
                    i += 1;
                }
                total
            }
            pub const STEPS: u32 = steps(10);
            const fn signed(text: &[u8]) -> i32 {
                let mut sum = 0;
                let mut i = 0;
                while i < text.len() {
                    let (digit, sign);
                    if text[i] == b'-' {
                        i += 1;
                        sign = -1;
                    } else {
                        sign = 1;
                    }
                    digit = (text[i] - b'0') as i32;
                    sum = sum * 10 + sign * digit;
                    i += 1;
                }
                sum
            }
            pub const DEFERRED: i32 = signed(b"4-23");
            pub struct Clock { pub hz: u32, pub n: u8 }
            const CLOCKS: [Clock; 3] = [Clock { hz: 16_000, n: 39 }, Clock { hz: 22_050, n: 28 }, Clock { hz: 48_000, n: 13 }];
            pub const RATES: [u32; 3] = {
                let [a, b, c] = CLOCKS;
                [a.hz, b.hz, c.hz]
            };
            pub const RATES_REF: &[u32] = &RATES;
            pub const ENDS: [u8; 4] = {
                let [first, middle @ .., last] = CLOCKS;
                let [Clock { n: only, .. }] = middle;
                let pick = match [1u8, 2, 3] { [1, .., 2] => 0, [_, 2, x] => x, _ => 9 };
                [first.n, only, last.n, pick]
            };
            pub enum Press { Pitch(f64), Layer(u8) }
            #[repr(C)] pub struct Ctors { pub press: fn(f64) -> Press, pub some: fn(u8) -> Option<u8> }
            pub const CTORS: Ctors = Ctors { press: Press::Pitch, some: Some };
            pub struct Resource(pub u32);
            impl Drop for Resource { fn drop(&mut self) { self.0 = 0; } }
            pub const CLEANUP: unsafe fn(*mut Resource) = core::ptr::drop_in_place::<Resource>;
            pub const TRIVIAL: unsafe fn(*mut u32) = core::ptr::drop_in_place::<u32>;
            pub fn identity(x: u32) -> u32 { x }
            pub struct Callbacks { pub callback: &'static dyn Fn(u32) -> u32 }
            pub const CALLBACKS: Callbacks = Callbacks { callback: &identity };
        "#).unwrap();
        let cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(&dir).unwrap();
        std::env::set_var("RELAX_CACHE_DIR", dir.join("cache"));
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let mut sess = crate::session_from_env(&[]).unwrap();
        MakepadOsTarget::Arm64Llsc.configure(&mut std::sync::Arc::get_mut(&mut sess).unwrap().options);
        crate::diag::enable();
        let mut loaded = crate::serve::Session::load_for_cache(&sess, &["--json".into(), "const_eval".into()]).unwrap();
        let u = &mut *loaded.unit;
        assert!(u.cache_target_only);
        crate::owner::call(crate::owner::Class::Program, || {
            let mut value = |name| {
                let d = crate::program::DefId(u.prog.defs.iter().position(|d| d.krate == loaded.root && u.prog.syms.str(d.name) == name).unwrap() as u32);
                let mut out = [0u8; 16];
                eval_into(u, d, &[], out.as_mut_ptr() as u64).then(|| u128::from_le_bytes(out))
            };
            let hash = b"const_eval::key".iter().fold(1u128 << 127, |h, &b| (h ^ b as u128).wrapping_mul(0x100000001b3));
            assert_eq!(value("KEY"), Some(hash), "{:?}", last_failure());
            assert_eq!(value("EMPTY_VALUE"), Some(0xFFFF_0800_0000_0000), "{:?}", last_failure());
            assert_eq!(value("FIELD"), Some(7), "{:?}", last_failure());
            assert_eq!(value("TAG"), Some(2), "{:?}", last_failure());
            let pair = value("PROJECT").unwrap_or_else(|| panic!("{:?}", last_failure()));
            assert_eq!((pair >> 64) as u64, pair as u64 + 2, "the original field's address");
            assert_eq!(value("INNER_REF"), Some(9), "{:?}", last_failure());
            assert_eq!(value("ARRAY_REF"), Some(11), "{:?}", last_failure());
            assert_eq!(value("LOCAL_RAW"), None, "a projection of a local receiver cannot escape");
            assert_eq!(value("LOCAL_REF"), None, "a local snapshot has no stable address");
            assert_eq!(value("MUT_REF"), None, "a mutable binding still needs the native evaluator");
            assert_eq!(value("DELTA"), Some(127));
            assert_eq!(value("SLOPE"), Some((std::f64::consts::SQRT_2 - 1.0).to_bits() as u128), "{:?}", last_failure());
            assert_eq!(value("ROUNDED"), Some(0x5f00_0001), "{:?}", last_failure());
            assert_eq!(value("IEEE"), Some(1), "{:?}", last_failure());
            assert_eq!(value("CASTS"), Some(1), "{:?}", last_failure());
            assert_eq!(value("PRODUCT"), Some(u64::MAX.wrapping_mul(0xd6e8_feb8_6659_fd93) as u128), "{:?}", last_failure());
            assert_eq!(value("FLAGS"), Some(1), "{:?}", last_failure());
            assert_eq!(value("SIGNED"), Some((-6i64) as u64 as u128), "{:?}", last_failure());
            assert_eq!(value("NORMAL"), None, "a user function with the same name still checks overflow");
            assert_eq!(value("MODE"), Some(9));
            assert_eq!(value("COUNT"), Some(3));
            assert_eq!(value("COPY"), Some(0x636261), "{:?}", last_failure());
            assert_eq!(value("SUFFIX"), Some(1), "{:?}", last_failure());
            assert_eq!(value("INDEX"), None, "preserve evaluation order of an indexed place");
            assert_eq!(value("GRID"), Some(0x0006_0005_0003_0002), "{:?}", last_failure());
            assert_eq!(value("BAD_GRID"), None, "a borrowed array still checks its indexes");
            assert_eq!(value("CAPACITY"), Some(5), "{:?}", last_failure());
            let inclusive = value("INCLUSIVE").unwrap_or_else(|| panic!("{:?}", last_failure()));
            assert_eq!(value("CONSTRUCTED"), Some(inclusive), "{:?}", last_failure());
            assert_eq!(value("BOUNDS"), Some(0x05_04_03_02_01), "{:?}", last_failure());
            assert_eq!(value("FULL"), Some(0), "{:?}", last_failure());
            let all = value("ALL").unwrap_or_else(|| panic!("{:?}", last_failure()));
            assert_eq!(all >> 64, 3);
            for (name, offset, len) in [("LEFT", 0, 1), ("RIGHT", 8, 2), ("MIDDLE", 8, 1), ("HEAD", 0, 2), ("TAIL", 8, 2), ("EMPTY_TAIL", 24, 0)] {
                let part = value(name).unwrap_or_else(|| panic!("{name}: {:?}", last_failure()));
                assert_eq!((part as u64, part >> 64), (all as u64 + offset, len), "{name}");
            }
            for name in ["REVERSED", "PAST_END", "OVERFLOW"] {
                assert_eq!(value(name), None, "{name}");
            }
            assert_eq!(value("LOCAL_ADDRESS"), None, "a borrowed local has no target address");
            assert_eq!(value("CHECKED"), None);
            assert!(last_failure().unwrap().contains("a * b"));
            assert_eq!(value("INDIRECT"), None);
            assert!(last_failure().unwrap().contains("a * b"));
            assert_eq!(value("STEPS"), Some((0..10u32).map(|i| match i % 4 { 0 => 3, r => r + 1 }).sum::<u32>() as u128), "{:?}", last_failure());
            assert_eq!(value("DEFERRED"), Some(383), "{:?}", last_failure());
            assert_eq!(value("RATES"), Some(16_000 | 22_050 << 32 | 48_000 << 64), "{:?}", last_failure());
            assert_eq!(value("ENDS"), Some(u32::from_le_bytes([39, 28, 13, 3]) as u128), "{:?}", last_failure());
            let cleanup = value("CLEANUP").unwrap_or_else(|| panic!("{:?}", last_failure()));
            let trivial = value("TRIVIAL").unwrap_or_else(|| panic!("{:?}", last_failure()));
            let ctors = value("CTORS").unwrap_or_else(|| panic!("{:?}", last_failure()));
            let resource = crate::cache::tests::snapshot_def(u, loaded.root, "Resource");
            let resource_ty = u.tcx.tys.intern(TyKind::Adt(resource, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
            for (address, ty) in [(cleanup, resource_ty), (trivial, u.tcx.tys.u32_)] {
                let id = u.fn_id(crate::jit::FnKey::Glue(crate::jit::GLUE_DROP, ty));
                assert_eq!(address as u64, u.entry(id));
            }
            // A reified tuple constructor is its constructor shim's entry, as lowering reifies it.
            let pitch = crate::cache::tests::snapshot_def(u, loaded.root, "Pitch");
            let id = u.fn_id(crate::jit::FnKey::Inst(pitch, Vec::new()));
            assert!(matches!(*u.fns[id as usize].key(), crate::jit::FnKey::Glue(crate::jit::GLUE_CTOR, _)));
            assert_eq!(ctors as u64, u.entry(id));
            let some = (0..u.fns.iter().count() as u32).find(|&i| u.entry(i) == (ctors >> 64) as u64).unwrap();
            assert!(matches!(*u.fns[some as usize].key(), crate::jit::FnKey::Glue(k, _) if k == crate::jit::GLUE_CTOR + 1));

            // A promoted `&function_item` keeps its aligned ZST address and
            // carries the permanent, relocatable method thunks in its vtable.
            let d = crate::cache::tests::snapshot_def(u, loaded.root, "CALLBACKS");
            let body = crate::typeck::codegen_body(&u.prog, &u.tcx, d, &[]);
            let e = relax_types::const_eval::const_body(&u.prog, d).unwrap();
            let ty = u.tcx.const_ty(&u.prog, d).unwrap();
            let maker = crate::cache::tests::snapshot_def(u, loaded.root, "key");
            let parent = u.fn_id(crate::jit::FnKey::Inst(maker, Vec::new()));
            let wrong = u.tcx.tys.u64_;
            assert!(eval_promoted_for(u, &body, e, wrong, Some(parent)).is_none());
            assert!(u.vtable_makers.lock().unwrap().values().all(|slots| !slots.contains(&parent)));
            let bytes = eval_promoted_for(u, &body, e, ty, Some(parent)).unwrap_or_else(|| panic!("{:?}", last_failure()));
            assert_eq!(rd_u64(&bytes, 0), Some(1));
            assert_eq!(crate::syms::value_pointer_offsets(u, ty, &bytes), Some(vec![0, 8]));
            let vt = rd_u64(&bytes, 8).unwrap();
            let sym = u.data_sym(vt);
            assert!(u.syms.is_vtable_sym(sym) && u.syms.is_made(sym));
            assert_eq!(u.vtable_makers.lock().unwrap()[&vt], [parent]);
            assert!(!crate::syms::vtable_thunks(u, vt).is_empty());

            // A promoted `&CONST` whose initializer destructures a constant array.
            let d = crate::cache::tests::snapshot_def(u, loaded.root, "RATES_REF");
            let body = crate::typeck::codegen_body(&u.prog, &u.tcx, d, &[]);
            let e = relax_types::const_eval::const_body(&u.prog, d).unwrap();
            let ty = u.tcx.const_ty(&u.prog, d).unwrap();
            let bytes = eval_promoted_for(u, &body, e, ty, Some(parent)).unwrap_or_else(|| panic!("{:?}", last_failure()));
            assert_eq!(rd_u64(&bytes, 8), Some(3));
            // SAFETY: the promoted slice points at three u32s in the unit's stable data.
            let rates = unsafe { std::slice::from_raw_parts(rd_u64(&bytes, 0).unwrap() as *const u32, 3) };
            assert_eq!(rates, [16_000, 22_050, 48_000]);

            // A loop names each body it runs once in the evaluation's certificate.
            let fnv = |hash: u64, bytes: &[u8]| bytes.iter().fold(hash, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
            let d = crate::program::DefId(u.prog.defs.iter().position(|d| d.krate == loaded.root && u.prog.syms.str(d.name) == "FNV").unwrap() as u32);
            let cert = crate::jit::CertGuard::begin(crate::jit::FnKey::Inst(d, Vec::new()));
            let mut out = [0u8; 8];
            assert!(eval_into(u, d, &[], out.as_mut_ptr() as u64), "{:?}", last_failure());
            let cert = cert.finish();
            assert_eq!(u64::from_le_bytes(out), fnv(fnv(0xcbf2_9ce4_8422_2325, &[0x5a; 65536]), b"tail"));
            assert!(cert.keys.len() <= 8, "{:?}", cert.keys);

            // Exercise the target core parser behind the cube-root constants.
            let hf64 = crate::program::DefId(u.prog.defs.iter().position(|d| {
                d.krate == u.core_crate && d.kind == DefKind::Fn && u.prog.syms.str(d.name) == "hf64"
            }).unwrap() as u32);
            let ret = u.tcx.tys.f64_;
            for (s, bits) in [("0x1.428a2f98d728bp+0", 0x3ff4_28a2_f98d_728bu64), ("-0x1.4dc30b1a1ddbap-3", 0xbfc4_dc30_b1a1_ddba)] {
                let mut arg = u.lit_data(s.as_bytes()).to_le_bytes().to_vec();
                arg.extend_from_slice(&(s.len() as u64).to_le_bytes());
                let result = eval_const_fn_call(u, hf64, Vec::new(), vec![arg], ret);
                assert_eq!(result, Some(bits.to_le_bytes().to_vec()), "{s}: {:?}", last_failure());
            }
        });
        assert!(!u.fns.iter().any(|f| f.is_compiled()));
        std::env::set_current_dir(cwd).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn zero_undefined_array_beyond_cutoff_preserves_tail_element() {
        isolated_test!(zero_undefined_array_beyond_cutoff_preserves_tail_element);
        const TAIL: usize = 1 << 20;
        let (mut u, _) = crate::jit::tests::unit_of("array_mask", r#"
            #![no_std]
            #[repr(C)] pub struct Pair { a: u8, b: u32 }
            #[repr(u8)] pub enum OptU8 { None, Some(u8) }
            pub type ArrU8 = [u8; 1048577];
            pub type ArrPair = [Pair; 1048577];
            pub type ArrOptU8Over = [OptU8; 1048577];
            pub type ArrOptU8Small = [OptU8; 2];
        "#, &[], false);
        let mut zero = |name: &str, bytes: &mut [u8]| {
            let d = crate::program::DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
            let t = u.tcx.type_of(&u.prog, d).unwrap();
            assert_eq!(u.layout_of(t).size as usize, bytes.len(), "{name} layout");
            zero_undefined(&mut u, t, bytes.as_mut_ptr() as u64);
        };
        let mut bytes = vec![0; TAIL + 1];
        bytes[TAIL] = 0x5a;
        zero("ArrU8", &mut bytes);
        assert_eq!(bytes[TAIL], 0x5a, "scalar tail");

        let mut pairs = vec![0xaa; (TAIL + 1) * 8];
        for i in [0, TAIL * 8] {
            pairs[i] = 7;
            pairs[i + 4..i + 8].copy_from_slice(&42u32.to_ne_bytes());
        }
        zero("ArrPair", &mut pairs);
        for i in [0, TAIL * 8] {
            assert_eq!(&pairs[i..i + 4], &[7, 0, 0, 0], "field a and padding at {i}");
            assert_eq!(&pairs[i + 4..i + 8], &42u32.to_ne_bytes(), "field b at {i}");
        }
        let mut enums = vec![0; (TAIL + 1) * 2];
        enums[TAIL * 2..].copy_from_slice(&[1, 0x7b]);
        zero("ArrOptU8Over", &mut enums);
        assert_eq!(&enums[TAIL * 2..], &[1, 0x7b], "active tail payload");
        let mut small = [0, 0xaa, 1, 0x7b];
        zero("ArrOptU8Small", &mut small);
        assert_eq!(small, [0, 0, 1, 0x7b], "mask follows each active variant");
    }
}

pub(crate) fn is_std_once_lock_def(u: &Unit, d: crate::program::DefId) -> bool {
    use crate::lang_items::LangItem;
    let def = u.prog.def(d);
    let krate = &u.prog.crates[def.krate as usize];
    if u.prog.syms.str(def.name) != "OnceLock" || u.prog.syms.str(krate.name) != "std" {
        return false;
    }
    if u.prog.def_path(d) != "std::sync::once::OnceLock" {
        return false;
    }
    let Some(adt) = u.tcx.adts.get(&d) else { return false };
    if adt.is_enum || adt.is_union { return false; }
    let [v] = adt.variants.as_ref() else { return false };
    let [f0, f1, f2] = v.fields.as_ref() else { return false };
    let f0_ok = matches!(u.tcx.tys.kind(f0.ty), TyKind::Adt(o, o_args, _)
        if o_args.is_empty() && u.prog.def(*o).krate == def.krate && u.prog.def_path(*o) == "std::sync::once::Once");
    let f1_ok = matches!(u.tcx.tys.kind(f1.ty), TyKind::Adt(uc, uc_args, _)
        if u.tcx.lang_items.get(LangItem::UnsafeCell) == Some(*uc)
            && matches!(u.tcx.tys.list(*uc_args), [mu_ty]
                if matches!(u.tcx.tys.kind(*mu_ty), TyKind::Adt(mu, mu_args, _)
                    if u.tcx.lang_items.get(LangItem::MaybeUninit) == Some(*mu)
                        && u.tcx.tys.list(*mu_args).len() == 1)));
    let f2_ok = matches!(u.tcx.tys.kind(f2.ty), TyKind::Adt(pd, _, _)
        if u.tcx.lang_items.get(LangItem::PhantomData) == Some(*pd));
    if !(f0_ok && f1_ok && f2_ok) { return false; }
    let std_dir = format!("{}/", crate::vfs::canonical(&crate::std_dir()).trim_end_matches('/'));
    crate::vfs::canonical(krate.root_path()).starts_with(&std_dir)
}

/// An incomplete OnceLock has never published a value.
pub(crate) fn is_incomplete_once_lock(u: &Unit, d: crate::program::DefId, l: &crate::layout::Layout, a: u64) -> bool {
    if !is_std_once_lock_def(u, d) { return false; }
    let Some(&once_off) = l.fields.first() else { return false };
    // Match State and INCOMPLETE in the target's std/std/sync/once.rs.
    let cfg = &u.prog.crates[u.prog.def(d).krate as usize].cfg;
    let once_size = if cfg.holds("target_family=wasm") && !cfg.holds("target_feature=atomics") { 1usize } else { 4usize };
    if once_off as usize + once_size > l.size as usize { return false; }
    let p = (a + once_off as u64) as *const u8;
    // SAFETY: the target's state word fits in the checked OnceLock image.
    let state = unsafe { if once_size == 1 { *p as u32 } else { (p as *const u32).read_unaligned() } };
    state == if cfg.holds("relax_standalone") { 0 } else { 3 }
}

/// Whether the mask reads a tag or OnceLock state from this particular element.
fn mask_is_value_dependent(u: &Unit, t: TyId, depth: u32) -> bool {
    if depth > 16 { return true; }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    let Ok(t) = u.tcx.try_normalize_erasing_regions(&u.prog, env, t) else { return true };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Tuple(ts) => u.tcx.tys.list(ts).iter().any(|&x| mask_is_value_dependent(u, x, depth + 1)),
        TyKind::Array(e, _) => mask_is_value_dependent(u, e, depth + 1),
        TyKind::Adt(d, args, _) => match u.tcx.adts.get(&d) {
            Some(a) if a.is_union => false,
            Some(a) if a.is_enum => true,
            Some(_) if is_std_once_lock_def(u, d) => true,
            Some(a) => a.variants.first().is_some_and(|v| {
                (0..v.fields.len()).any(|fi| {
                    let ft = u.tcx.field_ty(&u.prog, env, d, 0, fi as u32, u.tcx.tys.list(args));
                    mask_is_value_dependent(u, ft, depth + 1)
                })
            }),
            None => false,
        },
        _ => false,
    }
}

/// Marks the bytes a value of type `t` at `a` defines (mask[off..] = 1): scalars and pointers
/// whole, struct/tuple/array fields, an enum's tag and its ACTIVE variant's fields; padding and
/// inactive-variant bytes stay 0. Unions and unknown types count as fully defined.
pub fn defined_mask(u: &mut Unit, t: TyId, a: u64, mask: &mut [u8], off: usize, depth: u32) {
    // N:rustc_ty_utils/src/layout.rs:63-75, as in same_value above.
    let t = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t);
    let l = u.layout_of(t);
    let size = l.size as usize;
    let all = |mask: &mut [u8]| {
        for b in mask.iter_mut().skip(off).take(size) {
            *b = 1;
        }
    };
    if depth > 32 {
        return all(mask);
    }
    let bytes = |p: u64, n: usize| unsafe { std::slice::from_raw_parts(p as *const u8, n) };
    match u.tcx.tys.kind(t).clone() {
        TyKind::Array(et, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys).expect("normalized array length");
            let es = u.layout_of(et).size as usize;
            let avail = mask.len().saturating_sub(off);
            if n == 0 || es == 0 || avail == 0 { return; }
            let Some((n, raw_total)) = usize::try_from(n).ok().and_then(|n| Some((n, n.checked_mul(es)?))) else {
                return all(mask);
            };
            let total = raw_total.min(avail);
            if !mask_is_value_dependent(u, et, 0) {
                defined_mask(u, et, a, mask, off, depth + 1);
                if total <= es { return; }
                if mask[off..off + es].iter().all(|&b| b == 1) {
                    mask[off..off + total].fill(1);
                    return;
                }
                let mut filled = es;
                while filled < total {
                    let take = filled.min(total - filled);
                    mask.copy_within(off..off + take, off + filled);
                    filled += take;
                }
                return;
            }
            if n > MASK_ARRAY_CAP {
                mask[off..off + total].fill(1);
                return;
            }
            for i in 0..n {
                let Some(elem_off) = off.checked_add(i * es) else { break };
                if elem_off >= mask.len() { break; }
                defined_mask(u, et, a + (i * es) as u64, mask, elem_off, depth + 1);
            }
        }
        TyKind::Tuple(ts) => {
            for (i, ft) in u.tcx.tys.list(ts).to_vec().into_iter().enumerate() {
                let fo = l.fields.get(i).copied().unwrap_or(0) as usize;
                defined_mask(u, ft, a + fo as u64, mask, off + fo, depth + 1);
            }
        }
        TyKind::Adt(d, args, _) => {
            let adt = match u.tcx.adts.get(&d).cloned() {
                Some(x) if !x.is_union => x,
                _ => return all(mask),
            };
            let vi = if adt.is_enum {
                match l.tag {
                    Some((toff, relax_backend::rir::Mem::Int(n, _))) => {
                        for b in mask.iter_mut().skip(off + toff as usize).take(n as usize) {
                            *b = 1;
                        }
                        let mut raw = [0u8; 16];
                        raw[..n as usize].copy_from_slice(bytes(a + toff as u64, n as usize));
                        let Some(disc) = crate::lower::decode_tag_const(u, i128::from_le_bytes(raw), &l, &adt) else { return all(mask); };
                        match adt.discriminants(&u.tcx, &u.prog).iter().position(|(_, v)| v.signed_value() == disc) {
                            Some(v) => v,
                            None => return all(mask),
                        }
                    }
                    None => 0,
                    _ => return all(mask),
                }
            } else {
                0
            };
            let fields = match adt.variants.get(vi) {
                Some(v) => v.fields.clone(),
                None => return all(mask),
            };
            let count = if !adt.is_enum && is_incomplete_once_lock(u, d, &l, a) { 1 } else { fields.len() };
            for fi in 0..count {
                let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args));
                let fo = if adt.is_enum { l.variant_fields.get(vi).and_then(|v| v.get(fi)).copied() } else { l.fields.get(fi).copied() };
                if let Some(fo) = fo {
                    defined_mask(u, ft, a + fo as u64, mask, off + fo as usize, depth + 1);
                }
            }
        }
        _ => all(mask),
    }
}

/// rustc_const_eval interpret/validity.rs, the scalar part: a constant's final value holds only
/// valid bools and chars (arrays, tuples and structs are walked). The message on the first invalid one.
pub fn invalid_scalar(u: &mut Unit, t: TyId, a: u64, depth: u32) -> Option<String> {
    if depth > 16 { return None; }
    let t = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t);
    let l = u.layout_of(t);
    match u.tcx.tys.kind(t).clone() {
        TyKind::Bool => {
            let v = unsafe { *(a as *const u8) };
            (v > 1).then(|| format!("constructing invalid value of type bool: encountered {:#04x}, but expected a boolean", v))
        }
        TyKind::Char => {
            let v = unsafe { (a as *const u32).read_unaligned() };
            (char::from_u32(v).is_none()).then(|| format!("constructing invalid value of type char: encountered {:#x}, but expected a valid unicode scalar value (in `0..=0x10FFFF` but not in `0xD800..=0xDFFF`)", v))
        }
        TyKind::Array(et, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys)?;
            let es = u.layout_of(et).size as u64;
            for i in 0..n.min(1 << 16) {
                if let Some(m) = invalid_scalar(u, et, a + i * es, depth + 1) { return Some(m); }
            }
            None
        }
        TyKind::Tuple(ts) => {
            for (i, ft) in u.tcx.tys.list(ts).to_vec().into_iter().enumerate() {
                let fo = l.fields.get(i).copied().unwrap_or(0) as u64;
                if let Some(m) = invalid_scalar(u, ft, a + fo, depth + 1) { return Some(m); }
            }
            None
        }
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(&d).cloned()?;
            if adt.is_enum || adt.is_union { return None; }
            for fi in 0..adt.variants[0].fields.len() {
                let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, 0, fi as u32, u.tcx.tys.list(args));
                let fo = l.fields.get(fi).copied()? as u64;
                if let Some(m) = invalid_scalar(u, ft, a + fo, depth + 1) { return Some(m); }
            }
            None
        }
        _ => None,
    }
}

/// Zeroes the bytes of the value of type `t` at `a` that the value does not define (padding,
/// inactive enum payloads), as rustc's constant allocations are emitted: a constant's bytes are
/// then the same whichever way its initializer ran (evaluated here or compiled and run, whose
/// copies carry whatever the stack held) -- the disk cache keys data objects by their bytes.
pub fn zero_undefined(u: &mut Unit, t: TyId, a: u64) {
    let size = u.layout_of(t).size as usize;
    if size == 0 {
        return;
    }
    let mut mask = vec![0u8; size];
    defined_mask(u, t, a, &mut mask, 0, 0);
    let p = a as *mut u8;
    for (i, m) in mask.iter().enumerate() {
        if *m == 0 {
            unsafe { *p.add(i) = 0 };
        }
    }
}

/// RELAX_CTFE=0: every initializer is compiled and run (the reference behaviour).
/// (The evaluator models 8-byte pointer and usize words: a wasm32 program's initializers run as
/// code, web32.rs, whatever the option says.)
fn off(options: &crate::options::Options) -> bool {
    options.ctfe == crate::options::Ctfe::Off
}

fn put(v: &mut [u8], off: usize, src: &[u8]) -> Option<()> {
    v.get_mut(off..off + src.len())?.copy_from_slice(src);
    Some(())
}

fn rd_u64(v: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(v.get(off..off + 8)?.try_into().ok()?))
}

impl<'a> Ctx<'a> {
    fn kind(&self, t: TyId) -> TyKind {
        self.u.tcx.tys.kind(t).clone()
    }
    fn layout(&mut self, t: TyId) -> &'static crate::layout::Layout {
        let slot = t.0 as usize % self.layouts.len();
        if let Some((cached, l)) = self.layouts[slot] {
            if cached == t { return l; }
        }
        // A layout that still misses a coroutine's saved locals is asked again.
        let (l, partial) = self.u.layout_of_served(t);
        if partial.is_empty() { self.layouts[slot] = Some((t, l)); }
        l
    }
    fn size(&mut self, t: TyId) -> u32 {
        self.layout(t).size
    }
    /// Integer width and signedness of a primitive (bool 1 unsigned, char 4 unsigned)
    fn int_of(&self, t: TyId) -> Option<(usize, bool)> {
        match self.u.tcx.tys.kind(t) {
            TyKind::Int(p) => {
                let (b, s) = self.u.tcx.tys.int_info(*p);
                Some((b as usize, s))
            }
            TyKind::Bool => Some((1, false)),
            TyKind::Char => Some((4, false)),
            _ => None,
        }
    }

    /// Whether `d` is one of core's wrapping or overflowing integer methods, whose body
    /// computes the low bits with a plain operator (the carry separately).
    fn core_arith(&self, d: crate::program::DefId) -> Option<CoreArith> {
        let def = self.u.prog.def(d);
        if def.krate != self.u.core_crate || def.kind != DefKind::AssocFn { return None; }
        let method = self.u.prog.name(d);
        let op = match method {
            "wrapping_add" | "overflowing_add" => BinOp::Add,
            "wrapping_sub" | "overflowing_sub" | "overflowing_neg" => BinOp::Sub,
            "wrapping_mul" | "overflowing_mul" => BinOp::Mul,
            _ => return None,
        };
        let receiver = self.u.tcx.impl_self(&self.u.prog, def.parent)?;
        Some(CoreArith { op, receiver, overflowing_mul: method == "overflowing_mul" })
    }

    /// The value of `e` after the coercion recorded on it.
    fn eval(&mut self, b: &Body, env: &mut Env, e: ExprId) -> Option<Val> {
        let result = self.eval_coerced(b, env, e);
        if result.is_none() && self.flow.is_none() && self.trace && self.reason.is_none() {
            let file = &self.u.prog.files[b.file as usize];
            let ex = file.ast.expr(e);
            let source: String = String::from_utf8_lossy(file.bytes(ex.lo, file.ast.expr_hi(e))).chars().take(200).collect();
            let call = match ex.kind() {
                ExprKind::Call(f, _) => match self.kind(b.ty(f)) {
                    TyKind::FnDef(d, _, _) => Some(d),
                    _ => None,
                },
                ExprKind::MethodCall { .. } => b.methods.get(&e.0).map(|m| m.def),
                _ => None,
            };
            self.reason = Some(format!("{}: {:?}, call {:?}, coercion {:?}, source {:?}", self.u.prog.def_path(b.def), ex.kind(), call.map(|d| self.u.prog.def_path(d)), b.coerce(e.0), source));
        }
        result
    }

    fn eval_coerced(&mut self, b: &Body, env: &mut Env, e: ExprId) -> Option<Val> {
        self.steps += 1;
        if self.steps > STEP_BUDGET {
            if self.trace { self.reason = Some("expression step budget exhausted".into()); }
            return None;
        }
        let v = self.eval_raw(b, env, e)?;
        match b.coerce(e.0) {
            None | Some(Coerce::MutToConst | Coerce::UnsafeFn | Coerce::RefToRaw(_)) => Some(v),
            Some(Coerce::ReifyFn) => self.fn_pointer(b.ty(e)),
            Some(Coerce::ClosureFn) => {
                // the closure's FnOnce instance, as lowering reifies it (lower.rs Coerce::ClosureFn,
                // rustc_codegen_ssa/src/mir/rvalue.rs:536-550): its body takes the environment first
                let instance = crate::instance::Instance::resolve_closure(&self.u.tcx, &self.u.prog, b.ty(e), relax_types::upvar::ClosureKind::FnOnce);
                let id = self.u.instance_fn_id(instance);
                Some(Val::word(self.u.entry(id)))
            }
            Some(Coerce::Unsize) => {
                // &[T; N] -> &[T]: the thin pointer gets N
                let n = match self.kind(b.ty(e)) {
                    TyKind::Ref(_, a, _) | TyKind::Ptr(_, a) => match self.kind(a) {
                        TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => n.try_to_target_usize(&self.u.tcx.tys).unwrap(),
                        _ => return None,
                    },
                    _ => return None,
                };
                if v.len() != 8 {
                    return None;
                }
                Some(Val::wide(rd_u64(&v, 0)?, n))
            }
            Some(Coerce::ToDyn(src, dy)) => {
                // A direct shared borrow already has the data pointer. For a
                // function item this is its ZST address, never its entry point.
                let TyKind::Ref(false, pointee, _) = self.kind(b.ty(e)) else { return None };
                let typing = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                let normalize = |ty| self.u.tcx.try_normalize_erasing_regions(&self.u.prog, typing, ty).ok();
                let (src, dy) = (normalize(src)?, normalize(dy)?);
                if v.len() != 8 || normalize(pointee)? != src || !self.u.tcx.tys.is_concrete(src)
                    || !self.u.tcx.tys.is_concrete(dy) { return None; }
                let vt = self.u.vtable(src, dy).ok()?;
                self.vtables.push(vt);
                Some(Val::wide(rd_u64(&v, 0)?, vt))
            }
            Some(_) => None,
        }
    }

    fn eval_raw(&mut self, b: &Body, env: &mut Env, e: ExprId) -> Option<Val> {
        let t = b.ty(e);
        let file = b.file as usize;
        let kind = self.u.prog.files[file].ast.expr(e).kind();
        match kind {
            ExprKind::Closure(_) => match self.kind(t) {
                TyKind::Closure(_, _, crate::types::ClosureArgs { tupled_upvars_ty: captures, .. }) if matches!(self.kind(captures), TyKind::Tuple(ref ts) if ts.is_empty()) => Some(Val::UNIT),
                _ => None,
            },
            ExprKind::Paren(x) => self.eval(b, env, x),
            ExprKind::Lit(k) => self.lit(b, e, k, t),
            ExprKind::Mac(r) => {
                let prog = &self.u.prog;
                let f = &prog.files[file];
                let m = f.ast.row(r);
                match f.seg_text(*f.ast.segs(m.path.segs).last()?) {
                    "cfg" => {
                        let cfg = &prog.crates[prog.file_crate[file] as usize].cfg;
                        let on = crate::cfg::eval_tokens(prog.src(b.file), m.toks.lo as usize, m.toks.hi as usize, cfg);
                        Some(Val::byte(on as u8))
                    }
                    "matches" if m.args != crate::ast::NO_MAC_ARGS => {
                        let args = f.ast.mac_arg(m.args);
                        let scrut = *f.ast.list(args.exprs).first()?;
                        let (pat, guard) = (args.pat.get()?, args.guard.get());
                        let sv = self.scrutinee(b, env, scrut)?;
                        if !self.match_pat(b, env, pat, &sv)? { return Some(Val::byte(0)); }
                        match guard {
                            Some(g) => self.eval(b, env, g),
                            None => Some(Val::byte(1)),
                        }
                    }
                    // lower::fmt::lower_mac also omits these and their arguments.
                    "debug_assert" | "debug_assert_eq" | "debug_assert_ne" | "debug_assert_matches" => Some(Val::UNIT),
                    _ => None,
                }
            }
            ExprKind::Unary(op, x) => {
                if b.binops.contains_key(&e.0) || b.methods.contains_key(&e.0) {
                    return None;
                }
                // Rust permits the minimum signed value as a negated literal, although
                // its positive magnitude does not fit the signed type.
                if op == UnOp::Neg {
                    if let Some((n, true)) = self.int_of(t) {
                        let literal = crate::lit::strip_paren(&self.u.prog.files[file].ast, x);
                        if matches!(self.u.prog.files[file].ast.expr(literal).kind(), ExprKind::Lit(LitKind::Int)) {
                            let (lo, hi) = self.u.prog.files[file].ast.expr_span(literal);
                            let text = std::str::from_utf8(self.u.prog.files[file].bytes(lo, hi)).ok()?;
                            let magnitude = crate::const_fold::parse_int_lit(text)?;
                            if magnitude > 1u128 << (n * 8 - 1) { return None; }
                            return Some(Val::int(magnitude.wrapping_neg() as i128, n));
                        }
                    }
                }
                let v = self.eval(b, env, x)?;
                match op {
                    UnOp::Neg => match self.kind(t) {
                        TyKind::Int(_) => {
                            let (n, s) = self.int_of(t)?;
                            let x = load_int(&v, n, s);
                            let r = if s { (x as i128).checked_neg()? } else { return None };
                            if !fits(r, n, s) {
                                return None;
                            }
                            Some(Val::int(r, n))
                        }
                        TyKind::Float(p) => {
                            if p == crate::program::Prim::F32 {
                                let x = f32::from_bits(u32::from_le_bytes(v.get(..4)?.try_into().ok()?));
                                Some(Val::of(&(-x).to_bits().to_le_bytes()))
                            } else {
                                let x = f64::from_bits(u64::from_le_bytes(v.get(..8)?.try_into().ok()?));
                                Some(Val::of(&(-x).to_bits().to_le_bytes()))
                            }
                        }
                        _ => None,
                    },
                    UnOp::Not => match self.kind(t) {
                        TyKind::Bool => Some(Val::byte((v.first()? ^ 1) & 1)),
                        TyKind::Int(_) => {
                            let mut v = v;
                            v.iter_mut().for_each(|x| *x = !*x);
                            Some(v)
                        }
                        _ => None,
                    },
                    UnOp::Deref => {
                        if !matches!(self.kind(b.ty(x)), TyKind::Ref(..)) { return None; }
                        // `*r` of a reference into data: the pointee's bytes
                        let n = self.size(t) as usize;
                        let p = rd_u64(&v, 0)?;
                        if p == 0 {
                            return None;
                        }
                        Some(Val::of(unsafe { std::slice::from_raw_parts(p as *const u8, n) }))
                    }
                }
            }
            ExprKind::Binary(op, x, y) => {
                if b.binops.contains_key(&e.0) {
                    return None;
                }
                self.binary(b, env, op, x, y)
            }
            ExprKind::Assign(x, y) | ExprKind::AssignOp(_, x, y) => {
                // Assignment (and primitive compound assignment) evaluates the RHS first.
                // Only interpreter-owned storage, never a pointer into target data.
                let mut v = self.eval(b, env, y)?;
                let (li, off) = self.local_place(b, env, x)?;
                let xt = b.ty(x);
                let size = self.size(xt) as usize;
                // Scalars and pointers have no drop glue to ask the type system about.
                let plain = matches!(self.u.tcx.tys.kind(xt), TyKind::Int(_) | TyKind::Bool | TyKind::Float(_) | TyKind::Char | TyKind::Ref(..) | TyKind::Ptr(..));
                if !plain && self.u.tcx.needs_drop(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), xt) { return None; }
                if let ExprKind::AssignOp(op, _, _) = kind {
                    if b.binops.contains_key(&e.0) { return None; }
                    // An overloaded compound assignment can retain left-to-right
                    // evaluation after monomorphization. Naming a plain local as
                    // the destination has no effects to reorder.
                    if !b.args.is_empty() && !matches!(b.res.get(&x.0), Some(Res::Local(_))) { return None; }
                    let lhs = env.storage(li)?.get(off..off + size)?;
                    v = self.binary_values(op, lhs, xt, &v, b.ty(y))?;
                }
                if v.len() != size { return None; }
                if env.locals.len() <= li { env.locals.resize(li + 1, None); }
                if off == 0 && !env.borrowed(li) && size == self.size(b.locals.get(li)?.ty) as usize {
                    env.locals[li] = Some(v);
                } else {
                    put(env.storage(li)?, off, &v)?;
                }
                Some(Val::UNIT)
            }
            ExprKind::Cast(x, _) => {
                if let Some(v) = self.variant_cast(b, x, t) {
                    return v;
                }
                let v = self.eval(b, env, x)?;
                // A coercion cast already carries the target metadata after
                // eval_coerced (for example an array's slice length).
                if matches!(b.coerce(x.0), Some(Coerce::Unsize | Coerce::ToDyn(..))) {
                    return (v.len() == self.size(t) as usize).then_some(v);
                }
                self.cast(&v, b.ty(x), t)
            }
            ExprKind::Tuple(xs) => {
                let l = self.layout(t);
                let mut out = Val::zeroed(l.size as usize);
                for i in 0..xs.len() {
                    let x = self.u.prog.files[file].ast.list(xs)[i];
                    let v = self.eval(b, env, x)?;
                    put(&mut out, *l.fields.get(i)? as usize, &v)?;
                }
                Some(out)
            }
            ExprKind::Array(xs) => {
                let (et, n) = match self.kind(t) {
                    TyKind::Array(et, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => (et, n.try_to_target_usize(&self.u.tcx.tys).unwrap()),
                    _ => return None,
                };
                if n as usize != xs.len() {
                    return None;
                }
                let es = self.size(et) as usize;
                let mut out = Vec::with_capacity(es * xs.len());
                for i in 0..xs.len() {
                    let x = self.u.prog.files[file].ast.list(xs)[i];
                    let v = self.eval(b, env, x)?;
                    if v.len() != es {
                        return None;
                    }
                    out.extend_from_slice(&v);
                }
                Some(out.into())
            }
            ExprKind::Repeat(x, _) => {
                let n = match self.kind(t) {
                    TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => n.try_to_target_usize(&self.u.tcx.tys).unwrap() as usize,
                    _ => return None,
                };
                let v = self.eval(b, env, x)?;
                if v.len().checked_mul(n)? > 1 << 28 {
                    return None;
                }
                Some(v.repeat(n).into())
            }
            ExprKind::Range(start, end, inclusive) => {
                use crate::lang_items::LangItem;
                let TyKind::Adt(d, _, _) = self.kind(t) else { return None };
                let item = match (start.is_some(), end.is_some(), inclusive) {
                    (true, true, false) => LangItem::Range,
                    (true, true, true) => LangItem::RangeInclusiveStruct,
                    (true, false, false) => LangItem::RangeFrom,
                    (false, true, false) => LangItem::RangeTo,
                    (false, true, true) => LangItem::RangeToInclusive,
                    (false, false, false) => LangItem::RangeFull,
                    _ => return None,
                };
                if self.u.tcx.lang_items.by_def.get(&d) != Some(&item) { return None; }
                let mut vals = Vec::new();
                for bound in [start.get(), end.get()].into_iter().flatten() {
                    vals.push((vals.len() as u32, self.eval(b, env, bound)?));
                }
                // RangeInclusive::new starts with exhausted = false.
                if item == LangItem::RangeInclusiveStruct { vals.push((2, Val::byte(0))); }
                self.build_adt(t, 0, vals)
            }
            ExprKind::Struct(row) if !self.u.prog.files[file].ast.row(row).rest() => {
                let row = *self.u.prog.files[file].ast.row(row);
                let (fields, base) = (row.fields(), row.base);
                let d = match b.res.get(&e.0) {
                    Some(Res::Def(d)) => *d,
                    _ => return None,
                };
                let vi = if self.u.prog.def(d).kind == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
                let mut vals = Vec::new();
                for fe in &self.u.prog.files[file].ast.list(fields).to_vec() {
                    let txt = self.u.prog.files[file].text(fe.name).to_string();
                    let name = if txt.as_bytes().first()?.is_ascii_digit() {
                        txt.parse::<u32>().ok()? | 0x8000_0000
                    } else {
                        self.u.prog.syms.get(&txt)?
                    };
                    let fi = self.field_index(t, vi, name)?;
                    let v = self.eval(b, env, fe.expr)?;
                    vals.push((fi, v));
                }
                if let Some(base) = base.get() {
                    // Explicit fields are evaluated before the update base (Reference
                    // expressions/struct-expr); only omitted fields are copied from it.
                    if b.ty(base) != t { return None; }
                    let v = self.eval(b, env, base)?;
                    let (adt, args) = match self.kind(t) {
                        TyKind::Adt(d, args, _) => (d, args),
                        _ => return None,
                    };
                    let a = self.u.tcx.adts.get(&adt)?;
                    if a.is_enum || a.is_union { return None; }
                    let nf = a.variants.first()?.fields.len();
                    for fi in 0..nf as u32 {
                        if vals.iter().any(|(i, _)| *i == fi) { continue; }
                        let ft = self.u.tcx.field_ty(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), adt, 0, fi, self.u.tcx.tys.list(args));
                        let off = self.struct_field_off(t, fi)? as usize;
                        let size = self.size(ft) as usize;
                        vals.push((fi, Val::of(v.get(off..off + size)?)));
                    }
                }
                self.build_adt(t, vi, vals)
            }
            ExprKind::Path(_) => match b.res.get(&e.0).copied() {
                Some(Res::Local(li)) => env.locals.get(li as usize)?.clone(),
                Some(Res::ConstParam(i)) => self.const_param_bytes(b, i),
                Some(Res::Def(d)) => {
                    let k = self.u.prog.def(d).kind;
                    match k {
                        DefKind::Const | DefKind::AssocConst => {
                            let args = b.res_args.get(&e.0).copied().unwrap_or_default();
                            let a = self.const_read(d, args)?;
                            let n = self.size(t) as usize;
                            Some(Val::of(unsafe { std::slice::from_raw_parts(a as *const u8, n) }))
                        }
                        DefKind::Static => {
                            // Mutable/interior-mutable static reads need a full interpreter.
                            let def = self.u.prog.def(d);
                            if !matches!(self.u.prog.files[def.file as usize].ast.item(def.item).kind, ItemKind::Static(false, _, e) if e.is_some())
                                || !self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t) { return None; }
                            let a = self.u.ctfe_static_addr(d)?;
                            // Only completed static initializers have a captured value.
                            // An address may already exist during a cyclic initialization.
                            let sym = self.u.static_sym_at(a)?;
                            let n = self.size(t) as usize;
                            self.u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).get(&sym.id)?.get(..n).map(Val::of)
                        }
                        // a fn item, including a tuple constructor (`Some`, `E::V`): zero-sized;
                        // reification resolves its entry, a constructor's shim (fn_pointer)
                        DefKind::Fn | DefKind::AssocFn | DefKind::ForeignFn | DefKind::Variant | DefKind::Struct
                            if matches!(self.kind(t), TyKind::FnDef(..)) => Some(Val::UNIT),
                        // a unit struct / fieldless variant
                        DefKind::Variant | DefKind::Struct if matches!(self.kind(t), TyKind::Adt(..)) => {
                            let vi = if k == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
                            self.build_adt(t, vi, Vec::new())
                        }
                        _ => None,
                    }
                }
                _ => None,
            },
            ExprKind::MethodCall(recv, row) => {
                let args = self.u.prog.files[file].ast.row(row).args;
                let m = b.methods.get(&e.0)?;
                let mut snapshot = None;
                let (mut rv, rt) = match (m.derefs, m.autoref) {
                    (0, 0) => (self.eval(b, env, recv)?, b.ty(recv)),
                    (0, 1) => {
                        let rt = b.ty(recv);
                        // `<[T]>::len` of an owned array reads only the unsizing's metadata: the
                        // array's length. The local lends no address; its projections are checked.
                        if self.u.tcx.lang_items.by_def.get(&m.def) == Some(&crate::lang_items::LangItem::SliceLen)
                            && self.local_place(b, env, recv).is_some()
                        {
                            let typing = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                            let rt = self.u.tcx.try_normalize_erasing_regions(&self.u.prog, typing, rt).unwrap_or(rt);
                            if let TyKind::Array(_, n) = self.kind(rt) {
                                return Some(Val::word(n.try_to_target_usize(&self.u.tcx.tys)?));
                            }
                        }
                        let p = match self.borrow(b, env, recv) {
                            Some(p) => p,
                            None if self.owned_local_place(b, recv)
                                && !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, rt)
                                && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), rt) =>
                            {
                                // Shared `&self` borrow of a Freeze local during a const method call:
                                // snapshot its current bytes into unit data (cannot mutate while borrowed).
                                let v = self.eval(b, env, recv)?;
                                let l = self.layout(rt);
                                if l.uninhabited || v.len() != l.size as usize { return None; }
                                let a = if l.size == 0 {
                                    l.align.max(1) as u64
                                } else {
                                    self.u.data(&v, l.align.max(8) as u64, crate::syms::DataKind::Typed(rt))
                                };
                                if l.size != 0 { snapshot = Some(a..=a.checked_add(l.size as u64)?); }
                                Val::word(a)
                            }
                            None => return None,
                        };
                        (p, rt)
                    }
                    (1, 1) if !b.ov_deref(recv.0, 0).is_some() => {
                        let TyKind::Ref(_, inner, _) = self.kind(b.ty(recv)) else { return None };
                        (self.eval(b, env, recv)?, inner)
                    }
                    _ => return None,
                };
                // Array receivers use slice methods through a shared unsizing borrow.
                if m.autoref == 1 {
                    if let TyKind::Array(_, n) = self.kind(rt) {
                        let sig = self.u.tcx.fn_sig(&self.u.prog, m.def)?;
                        let st = self.u.tcx.tys.subst_erasing_regions(*sig.params(&self.u.tcx.tys).first()?, self.u.tcx.tys.list(m.args));
                        if matches!(self.kind(st), TyKind::Ref(_, p, _) if matches!(self.kind(p), TyKind::Slice(_))) {
                            let n = n.try_to_target_usize(&self.u.tcx.tys)?;
                            if rv.len() != 8 { return None; }
                            rv = Val::wide(rd_u64(&rv, 0)?, n);
                        }
                    }
                }
                let (def, gargs) = (m.def, m.args);
                let mut vals = self.spare_args.pop().unwrap_or_default();
                vals.push(rv);
                for k in 0..args.len() {
                    let a = self.u.prog.files[file].ast.list(args)[k];
                    vals.push(self.eval(b, env, a)?);
                }
                let result = self.call_const_fn(def, gargs, false, vals, t, env, &[])?;
                if let Some(range) = snapshot {
                    // A reference used during the call may point into the copy
                    // of a local receiver. No such pointer can leave the call.
                    for off in crate::syms::value_pointer_offsets(self.u, t, &result)? {
                        if range.contains(&rd_u64(&result, off as usize)?) { return None; }
                    }
                }
                Some(result)
            }
            ExprKind::Call(f, args) => {
                if b.legacy_args.contains_key(&e.0) || b.call_derefs(e.0).is_some() {
                    return None;
                }
                let fx = crate::lit::strip_paren(&self.u.prog.files[file].ast, f);
                if let Some(Res::Def(d)) = b.res.get(&fx.0).copied() {
                    let k = self.u.prog.def(d).kind;
                    if matches!(k, DefKind::Variant | DefKind::Struct) {
                        // tuple struct / tuple variant constructor
                        let vi = if k == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
                        let mut vals = Vec::new();
                        for i in 0..args.len() {
                            let a = self.u.prog.files[file].ast.list(args)[i];
                            vals.push((i as u32, self.eval(b, env, a)?));
                        }
                        return self.build_adt(t, vi, vals);
                    }
                }
                match self.kind(b.ty(f)) {
                    TyKind::FnDef(d0, gargs0, _) => {
                        let mut vals = self.spare_args.pop().unwrap_or_default();
                        let mut borrows = Vec::new();
                        for k in 0..args.len() {
                            let a = self.u.prog.files[file].ast.list(args)[k];
                            if let Some((local, ty)) = self.borrow_argument(b, env, a) {
                                if borrows.iter().any(|a: &BorrowArg| a.local == local) { return None; }
                                borrows.push(BorrowArg { index: vals.len(), local, ty });
                                vals.push(Val::UNIT);
                            } else {
                                vals.push(self.eval(b, env, a)?);
                            }
                        }
                        self.call_const_fn(d0, gargs0, true, vals, t, env, &borrows)
                    }
                    _ => None,
                }
            }
            ExprKind::AddrOf(raw, mutbl, x) => {
                let x = crate::lit::strip_paren(&self.u.prog.files[file].ast, x);
                if let Some(Res::Def(d)) = b.res.get(&x.0).copied() {
                    match self.u.prog.def(d).kind {
                        DefKind::Static => {
                            let a = self.u.ctfe_static_addr(d)?;
                            return Some(Val::word(a));
                        }
                        DefKind::ForeignStatic if self.u.aot_target => {
                            let a = self.u.aot_foreign_addr(d);
                            return Some(Val::word(a));
                        }
                        _ => {}
                    }
                }
                if self.owned_local_place(b, x) { return None; }
                let xt = b.ty(x);
                let is_freeze = self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), xt);
                if !mutbl && is_freeze {
                    return self.borrow(b, env, x);
                }
                if raw && !mutbl {
                    return self.borrow(b, env, x);
                }
                // a promoted rvalue (or a constant's place): its bytes in data, by address
                let l = self.layout(xt);
                let v = self.eval(b, env, x)?;
                if v.len() != l.size as usize || l.uninhabited {
                    return None;
                }
                if l.size == 0 {
                    return Some(Val::word(l.align.max(1) as u64));
                }
                // Interior-mutable or mutable promoted values need writable memory, as in lowering.
                let a = self.u.rw_data_obj(l.size as u64, l.align.max(8) as u64, crate::syms::DataKind::Typed(xt));
                unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), a as *mut u8, v.len()) };
                Some(Val::word(a))
            }
            ExprKind::ConstBlock(bl) => {
                let pos = self.u.prog.files[b.file as usize].ast.expr(e).lo;
                self.offset_of(b, pos, bl).or_else(|| self.block(b, env, bl))
            }
            ExprKind::Block(bl, l) if l.is_none() => self.block(b, env, bl),
            ExprKind::Unsafe(bl) => self.block(b, env, bl),
            ExprKind::Return(val) => {
                let v = match val.get() {
                    Some(x) => self.eval(b, env, x)?,
                    None => Val::UNIT,
                };
                self.flow = Some(Flow::Return(v));
                None
            }
            ExprKind::Break(label, val) => {
                if label.is_some() { return None; }
                let v = match val.get() {
                    Some(x) => Some(self.eval(b, env, x)?),
                    None => None,
                };
                self.flow = Some(Flow::Break(v));
                None
            }
            ExprKind::Continue(label) => {
                if label.is_some() { return None; }
                self.flow = Some(Flow::Continue);
                None
            }
            ExprKind::Loop(body, label) => {
                if label.is_some() { return None; }
                loop {
                    self.steps += 1;
                    if self.steps > STEP_BUDGET {
                        if self.trace { self.reason = Some("expression step budget exhausted".into()); }
                        return None;
                    }
                    if self.block(b, env, body).is_none() {
                        match self.flow.take() {
                            Some(Flow::Continue) => continue,
                            Some(Flow::Break(v)) => return Some(v.unwrap_or(Val::UNIT)),
                            Some(Flow::Return(v)) => {
                                self.flow = Some(Flow::Return(v));
                                return None;
                            }
                            None => return None,
                        }
                    }
                }
            }
            ExprKind::While(row) => {
                let crate::ast::WhileRow { cond, body, label } = *self.u.prog.files[file].ast.row(row);
                if label.is_some() {
                    return None;
                }
                loop {
                    self.steps += 1;
                    if self.steps > STEP_BUDGET {
                        if self.trace { self.reason = Some("expression step budget exhausted".into()); }
                        return None;
                    }
                    let cond_kind = self.u.prog.files[file].ast.expr(cond).kind();
                    let matched = match cond_kind {
                        ExprKind::Let(pat, scrut) => {
                            let sv = self.scrutinee(b, env, scrut)?;
                            self.match_pat(b, env, pat, &sv)?
                        }
                        _ => *self.eval(b, env, cond)?.first()? & 1 == 1,
                    };
                    if !matched {
                        break;
                    }
                    if self.block(b, env, body).is_none() {
                        match self.flow.take() {
                            Some(Flow::Continue) => continue,
                            Some(Flow::Break(None)) => break,
                            Some(Flow::Break(Some(_))) => return None,
                            Some(Flow::Return(v)) => {
                                self.flow = Some(Flow::Return(v));
                                return None;
                            }
                            None => return None,
                        }
                    }
                }
                Some(Val::UNIT)
            }
            ExprKind::If(c, then, els) => {
                let cond_kind = self.u.prog.files[file].ast.expr(c).kind();
                let take_then = match cond_kind {
                    ExprKind::Let(pat, scrut) => {
                        let sv = self.scrutinee(b, env, scrut)?;
                        self.match_pat(b, env, pat, &sv)?
                    }
                    _ => *self.eval(b, env, c)?.first()? & 1 == 1,
                };
                if take_then {
                    self.block(b, env, then)
                } else {
                    match els.get() {
                        Some(x) => self.eval(b, env, x),
                        None => Some(Val::UNIT),
                    }
                }
            }
            ExprKind::Match(scrut, arms) => {
                let sv = self.scrutinee(b, env, scrut)?;
                for k in 0..arms.len() {
                    let arm = self.u.prog.files[file].ast.list(arms)[k];
                    // Only a matched pattern binds, so only a failed guard has bindings to take back.
                    let Some(guard) = arm.guard.get() else {
                        if self.match_pat(b, env, arm.pat, &sv)? { return self.eval(b, env, arm.body); }
                        continue;
                    };
                    let saved = env.locals.clone();
                    if self.match_pat(b, env, arm.pat, &sv)? {
                        let g = self.eval(b, env, guard)?;
                        if *g.first()? & 1 == 1 { return self.eval(b, env, arm.body); }
                    }
                    env.locals = saved;
                }
                None
            }
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) if b.field_idx.get(&e.0).is_some_and(|f| f.0 != 0) => {
                // A const method may read a field through its shared receiver.
                // Project the borrow as for &receiver.field, without reading a
                // raw pointer, invoking Deref, or copying the whole receiver.
                let TyKind::Ref(false, inner, _) = self.kind(b.ty(x)) else { return None };
                if !self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), inner) {
                    return None;
                }
                let addr = rd_u64(&self.borrow(b, env, e)?, 0)?;
                let n = self.size(t) as usize;
                if n == 0 { return Some(Val::UNIT); }
                let (base, len, _, false) = self.u.syms.object_of(addr)? else { return None };
                if addr.checked_sub(base)?.checked_add(n as u64)? > len { return None; }
                // SAFETY: this range belongs to an immutable data object of the live unit.
                Some(Val::of(unsafe { std::slice::from_raw_parts(addr as *const u8, n) }))
            }
            ExprKind::TupleField(x, i) => {
                let xt = b.ty(x);
                let v = self.eval(b, env, x)?;
                let off = match self.kind(xt) {
                    TyKind::Tuple(_) => *self.layout(xt).fields.get(i as usize)?,
                    TyKind::Adt(..) => self.struct_field_off(xt, i)?,
                    _ => return None,
                } as usize;
                let n = self.size(t) as usize;
                Some(Val::of(v.get(off..off + n)?))
            }
            ExprKind::Field(x, _) => {
                let (_, fi) = *b.field_idx.get(&e.0)?;
                let xt = b.ty(x);
                let v = self.eval(b, env, x)?;
                let off = self.struct_field_off(xt, fi)? as usize;
                let n = self.size(t) as usize;
                Some(Val::of(v.get(off..off + n)?))
            }
            ExprKind::Index(a, i) => {
                if b.ov_index.contains_key(&e.0) || b.ty(i) != self.u.tcx.tys.usize_ {
                    return None;
                }
                let derefs = b.index_derefs(e.0);
                if derefs == 1 && self.borrow_argument(b, env, a).is_some() {
                    let (li, off) = self.local_place(b, env, e)?;
                    let size = self.size(t) as usize;
                    return Some(Val::of(env.storage(li)?.get(off..off.checked_add(size)?)?));
                }
                let av = self.eval(b, env, a)?;
                let iv = self.eval(b, env, i)?;
                let idx = rd_u64(&iv, 0)? as usize;
                let es = self.size(t) as usize;
                let at = b.ty(a);
                match (derefs, self.kind(at)) {
                    (0, TyKind::Array(_, n)) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => {
                        let n = n.try_to_target_usize(&self.u.tcx.tys).unwrap();
                        if idx >= n as usize {
                            return None;
                        }
                        Some(Val::of(av.get(idx * es..(idx + 1) * es)?))
                    }
                    (1, TyKind::Ref(_, inner, _)) => {
                        let (p, n) = match self.kind(inner) {
                            TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys).is_some() => (rd_u64(&av, 0)?, n.try_to_target_usize(&self.u.tcx.tys).unwrap()),
                            TyKind::Slice(_) => (rd_u64(&av, 0)?, rd_u64(&av, 8)?),
                            _ => return None,
                        };
                        if idx as u64 >= n || p == 0 {
                            return None;
                        }
                        Some(Val::of(unsafe { std::slice::from_raw_parts((p as usize + idx * es) as *const u8, es) }))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn block(&mut self, b: &Body, env: &mut Env, bl: crate::ast::BlockId) -> Option<Val> {
        let file = b.file as usize;
        let stmts = self.u.prog.files[file].ast.block(bl).stmts();
        let n = stmts.len();
        for k in 0..n {
            match self.u.prog.files[file].ast.list(stmts)[k] {
                Stmt::Let(r) if self.u.prog.files[file].ast.row(r).init.is_some() => {
                    let crate::ast::LetStmt { pat, init, else_, .. } = self.u.prog.files[file].ast.row(r).clone();
                    let x = init.get().unwrap();
                    let v = self.eval(b, env, x)?;
                    if !self.match_pat(b, env, pat, &Scrutinee::Value(v, b.ty(x)))? {
                        let else_bl = else_.get()?;
                        self.block(b, env, else_bl)?;
                        return None;
                    }
                }
                // `let x;`: no value until its assignment, whatever an earlier turn of a loop left there
                Stmt::Let(r) => {
                    let ast = &self.u.prog.files[file].ast;
                    let mut unset = Unset { ast, b, env };
                    unset.pat(ast.row(r).pat);
                }
                Stmt::Expr(false, x) if k + 1 == n => return self.eval(b, env, x),
                Stmt::Expr(_, x) => { self.eval(b, env, x)?; }
                Stmt::Item(_) | Stmt::Empty => {}
                _ => return None,
            }
        }
        // no tail: unit
        Some(Val::UNIT)
    }

    fn const_param_bytes(&mut self, b: &Body, i: u32) -> Option<Val> {
        let TyKind::Const(v) = b.args.get(i as usize).map(|a| self.kind(*a))? else { return None };
        let value = v.try_to_value(&self.u.tcx.tys)?;
        let scalar = value.valtree.try_to_leaf(&self.u.tcx.tys)?;
        let n = self.size(value.ty) as usize;
        let bits = scalar.to_bits(scalar.size());
        Some(Val::of(bits.to_le_bytes().get(..n)?))
    }

    fn enum_variant_index(&mut self, val: &[u8], ty: TyId) -> Option<u32> {
        let TyKind::Adt(d, _, _) = self.kind(ty) else { return None };
        let adt = self.u.tcx.adts.get(&d)?.clone();
        if !adt.is_enum { return Some(0); }
        let l = self.layout(ty);
        if l.uninhabited { return None; }
        match l.tag {
            Some((toff, relax_backend::rir::Mem::Int(tn, ts))) => {
                let raw = load_int(val.get(toff as usize..(toff + tn as u32) as usize)?, tn as usize, ts);
                let disc = crate::lower::decode_tag_const(self.u, raw, l, &adt)?;
                adt.discriminants(&self.u.tcx, &self.u.prog)
                    .iter()
                    .position(|(_, v)| v.signed_value() == disc)
                    .map(|i| i as u32)
            }
            None => match l.enc {
                crate::layout::TagEnc::Single(vi) => Some(vi),
                _ => None,
            },
            _ => None,
        }
    }

    fn value_eq(&self, a: &[u8], b_bytes: &[u8], ty: TyId) -> Option<bool> {
        match self.kind(ty) {
            TyKind::Ref(_, inner, _) if matches!(self.kind(inner), TyKind::Str) => {
                let (pa, la) = (rd_u64(a, 0)?, rd_u64(a, 8)? as usize);
                let (pb, lb) = (rd_u64(b_bytes, 0)?, rd_u64(b_bytes, 8)? as usize);
                if la != lb { return Some(false); }
                if la == 0 { return Some(true); }
                let sa = unsafe { std::slice::from_raw_parts(pa as *const u8, la) };
                let sb = unsafe { std::slice::from_raw_parts(pb as *const u8, lb) };
                Some(sa == sb)
            }
            _ => Some(a == b_bytes),
        }
    }

    /// Unsized slices are places. Keep the pointer and length for the matcher,
    /// including when the scrutinee is an explicit dereference such as *bytes.
    fn scrutinee(&mut self, b: &Body, env: &mut Env, e: ExprId) -> Option<Scrutinee> {
        if let Some((li, ty)) = self.borrow_argument(b, env, e) {
            return Some(Scrutinee::Borrowed(env.storage(li)?.clone(), ty));
        }
        let ty = b.ty(e);
        let value = if matches!(self.kind(ty), TyKind::Slice(_)) { self.borrow(b, env, e)? } else { self.eval(b, env, e)? };
        Some(Scrutinee::Value(value, ty))
    }

    fn pat_deref(&mut self, val: &[u8], ty: TyId) -> Option<(Val, TyId, Option<u64>)> {
        let TyKind::Ref(mutable, inner, _) = self.kind(ty) else { return None };
        let p = rd_u64(val, 0)?;
        if p == 0 { return None; }
        if matches!(self.kind(inner), TyKind::Slice(_)) {
            return (!mutable && val.len() == 16).then(|| (Val::of(val), inner, None));
        }
        if val.len() != 8 || self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, inner) { return None; }
        let layout = self.layout(inner);
        let n = layout.size as usize;
        if n == 0 { return Some((Val::UNIT, inner, None)); }
        // A static can be read by value. Give reference bindings an address
        // only in immutable unit data, never a symbolic address on the target.
        let (base, len, stable) = match self.u.syms.object_of(p) {
            Some((base, len, align, writable)) => (base, len, !writable && align >= layout.align as u64),
            None => {
                let (base, _, len) = self.u.syms.static_span_containing(p)?;
                (base, len, false)
            }
        };
        if p.checked_sub(base)?.checked_add(n as u64)? > len { return None; }
        let addr = (!mutable && stable && p % (layout.align.max(1) as u64) == 0).then_some(p);
        // SAFETY: this range belongs to a data object of the live unit.
        Some((Val::of(unsafe { std::slice::from_raw_parts(p as *const u8, n) }), inner, addr))
    }

    fn match_pat(&mut self, b: &Body, env: &mut Env, pat: crate::ast::PatId, scrut: &Scrutinee) -> Option<bool> {
        let (val, ty) = match scrut {
            Scrutinee::Value(val, ty) => (val, *ty),
            Scrutinee::Borrowed(bytes, inner) => {
                if b.pat_derefs.get(&pat.0) != Some(&1) { return None; }
                // A reference binding would need a place that survives the
                // match. Fail closed if this arm would expose such a binding.
                let mut binds = Vec::new();
                let place = PatPlace { val: bytes, ty: *inner, addr: None };
                let matched = self.match_pat_body(b, env, pat, place, &mut binds)?;
                return binds.is_empty().then_some(matched);
            }
        };
        // A plain binding, the usual `let` and parameter: no list of bindings to build.
        if let crate::ast::Pat::Ident { by_ref: false, sub, .. } = *self.u.prog.files[b.file as usize].ast.pat(pat) {
            if sub.is_none() && !b.pat_derefs.contains_key(&pat.0) && !b.pat_bind_ref.contains_key(&pat.0) {
                if let Some(&li) = b.pat_local.get(&pat.0) {
                    let li = li as usize;
                    if env.locals.len() <= li { env.locals.resize(li + 1, None); }
                    env.locals[li] = Some(Val::of(val));
                    return Some(true);
                }
            }
        }
        let mut binds = Vec::new();
        let matched = self.match_pat_inner(b, env, pat, PatPlace { val, ty, addr: None }, &mut binds)?;
        if matched {
            for (li, v) in binds {
                if env.locals.len() <= li { env.locals.resize(li + 1, None); }
                env.locals[li] = Some(v);
            }
        }
        Some(matched)
    }

    fn match_pat_inner(
        &mut self,
        b: &Body,
        env: &mut Env,
        pat: crate::ast::PatId,
        place: PatPlace<'_>,
        binds: &mut Vec<(usize, Val)>,
    ) -> Option<bool> {
        // Apply match-ergonomics auto-derefs recorded on this pattern.
        let derefs = b.pat_derefs.get(&pat.0).copied().unwrap_or(0);
        if derefs == 0 { return self.match_pat_body(b, env, pat, place, binds); }
        let (mut value, mut ty, mut addr) = self.pat_deref(place.val, place.ty)?;
        for _ in 1..derefs {
            (value, ty, addr) = self.pat_deref(&value, ty)?;
        }
        self.match_pat_body(b, env, pat, PatPlace { val: &value, ty, addr }, binds)
    }

    fn match_pat_body(
        &mut self,
        b: &Body,
        env: &mut Env,
        pat: crate::ast::PatId,
        place: PatPlace<'_>,
        binds: &mut Vec<(usize, Val)>,
    ) -> Option<bool> {
        use crate::ast::Pat;
        let PatPlace { val, ty, addr } = place;
        let file = b.file as usize;
        let p = *self.u.prog.files[file].ast.pat(pat);
        match p {
            Pat::Wild | Pat::Rest => Some(true),
            Pat::Paren(inner) => self.match_pat_inner(b, env, inner, place, binds),
            Pat::Or(list) => {
                for sub in self.u.prog.files[file].ast.list(list).to_vec() {
                    let mut sub_binds = Vec::new();
                    if self.match_pat_inner(b, env, sub, place, &mut sub_binds)? {
                        binds.extend(sub_binds);
                        return Some(true);
                    }
                }
                Some(false)
            }
            Pat::Ident { by_ref, sub, .. } => {
                if let Some(&li) = b.pat_local.get(&pat.0) {
                    if by_ref || b.pat_bind_ref.contains_key(&pat.0) {
                        let addr = addr?;
                        let TyKind::Ref(false, target, _) = self.kind(b.locals.get(li as usize)?.ty) else { return None };
                        if sub.is_some() || target != ty || val.is_empty()
                            || !self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), ty) { return None; }
                        let l = self.layout(ty);
                        if l.size as usize != val.len() || addr % (l.align.max(1) as u64) != 0 { return None; }
                        binds.push((li as usize, Val::word(addr)));
                        return Some(true);
                    }
                    if let Some(sp) = sub.get() {
                        if !self.match_pat_inner(b, env, sp, place, binds)? {
                            return Some(false);
                        }
                    }
                    binds.push((li as usize, Val::of(val)));
                    return Some(true);
                }
                self.match_pat_res(b, pat, val, ty)
            }
            Pat::Path(_) => self.match_pat_res(b, pat, val, ty),
            Pat::Lit(expr) => {
                let lv = self.eval(b, env, expr)?;
                self.value_eq(val, &lv, ty)
            }
            Pat::Range(lo, hi, inclusive) => {
                let (n, s) = self.int_of(ty)?;
                let x = load_int(val, n, s);
                if let Some(le) = lo.get() {
                    let lv = load_int(&self.eval(b, env, le)?, n, s);
                    if if s { x < lv } else { (x as u128) < (lv as u128) } { return Some(false); }
                }
                if let Some(he) = hi.get() {
                    let hv = load_int(&self.eval(b, env, he)?, n, s);
                    let ok = match (s, inclusive) {
                        (true, true) => x <= hv,
                        (true, false) => x < hv,
                        (false, true) => (x as u128) <= (hv as u128),
                        (false, false) => (x as u128) < (hv as u128),
                    };
                    if !ok { return Some(false); }
                }
                Some(true)
            }
            Pat::Ref(_, inner) => {
                let (out, ty, addr) = self.pat_deref(val, ty)?;
                self.match_pat_inner(b, env, inner, PatPlace { val: &out, ty, addr }, binds)
            }
            Pat::Slice(ps) => {
                if let TyKind::Array(elem, n) = self.kind(ty) {
                    // An array value holds its elements inline: each subpattern matches
                    // its element's bytes, and a rest binding takes the middle subarray.
                    let n = usize::try_from(n.try_to_target_usize(&self.u.tcx.tys)?).ok()?;
                    let stride = self.size(elem) as usize;
                    if val.len() != n.checked_mul(stride)? { return None; }
                    let ast = &self.u.prog.files[file].ast;
                    let pats = ast.list(ps).to_vec();
                    let rest = pats.iter().position(|&p| crate::typeck::is_rest_pat(ast, p));
                    let fixed = pats.len() - usize::from(rest.is_some());
                    if fixed > n || (rest.is_none() && fixed != n) { return None; }
                    for (i, &sp) in pats.iter().enumerate() {
                        let (index, count, part_ty) = match rest {
                            Some(r) if i == r => {
                                if matches!(self.u.prog.files[file].ast.pat(sp), Pat::Rest) { continue; }
                                (r, n - fixed, b.pty(sp))
                            }
                            Some(r) if i > r => (n - (pats.len() - i), 1, elem),
                            _ => (i, 1, elem),
                        };
                        let part = place.field(index * stride, count * stride, part_ty)?;
                        if !self.match_pat_inner(b, env, sp, part, binds)? { return Some(false); }
                    }
                    return Some(true);
                }
                let TyKind::Slice(elem) = self.kind(ty) else { return None };
                let (stride, _) = self.int_of(elem)?;
                let (base, n) = (rd_u64(val, 0)?, usize::try_from(rd_u64(val, 8)?).ok()?);
                let ast = &self.u.prog.files[file].ast;
                let pats = ast.list(ps).to_vec();
                let rest = pats.iter().position(|&p| crate::typeck::is_rest_pat(ast, p));
                let fixed = pats.len() - usize::from(rest.is_some());
                if n < fixed || (rest.is_none() && n != fixed) { return Some(false); }

                // Validate the entire view once, including a suffix starting inside
                // a literal. An empty suffix can legally be one past the object.
                let bytes = n.checked_mul(stride)?;
                if base == 0 || bytes > isize::MAX as usize { return None; }
                if bytes != 0 {
                    let (start, len, _, mutable) = self.u.syms.object_of(base)?;
                    if mutable || (base - start).checked_add(bytes as u64)? > len { return None; }
                }
                for (i, &sp) in pats.iter().enumerate() {
                    let index = if rest.is_some_and(|r| i > r) { n - (pats.len() - i) } else { i };
                    let at = base.checked_add((index * stride) as u64)?;
                    let pat = *self.u.prog.files[file].ast.pat(sp);
                    if matches!(pat, Pat::Rest) { continue; }
                    if let Pat::Ident { by_ref, sub, .. } = pat {
                        if by_ref || b.pat_bind_ref.contains_key(&sp.0) {
                            let li = *b.pat_local.get(&sp.0)? as usize;
                            let TyKind::Ref(false, target, _) = self.kind(b.locals.get(li)?.ty) else { return None };
                            let ptr = if rest == Some(i) && target == ty {
                                Val::wide(at, (n - fixed) as u64)
                            } else if sub.is_some() || target != elem {
                                return None;
                            } else {
                                Val::word(at)
                            };
                            binds.push((li, ptr));
                            continue;
                        }
                    }
                    if rest == Some(i) { return None; }
                    // SAFETY: the length check places every fixed element inside the
                    // immutable data object for the lifetime of this evaluation.
                    let part = unsafe { std::slice::from_raw_parts(at as *const u8, stride) };
                    let part = PatPlace { val: part, ty: elem, addr: Some(at) };
                    if !self.match_pat_inner(b, env, sp, part, binds)? { return Some(false); }
                }
                Some(true)
            }
            Pat::Tuple(ps) => {
                let TyKind::Tuple(ts) = self.kind(ty) else { return None };
                let ts = self.u.tcx.tys.list(ts).to_vec();
                let pats = self.u.prog.files[file].ast.list(ps).to_vec();
                let l = self.layout(ty);
                let rest_pos = pats.iter().position(|p| matches!(self.u.prog.files[file].ast.pat(*p), Pat::Rest));
                let (before, after) = match rest_pos {
                    Some(rp) => (&pats[..rp], &pats[rp + 1..]),
                    None => (pats.as_slice(), &[][..]),
                };
                if rest_pos.is_none() && pats.len() != ts.len() { return None; }
                if before.len() + after.len() > ts.len() { return None; }
                for (i, &sp) in before.iter().enumerate() {
                    let off = *l.fields.get(i)? as usize;
                    let ft = ts[i];
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, place.field(off, fsz, ft)?, binds)? { return Some(false); }
                }
                let start = ts.len() - after.len();
                for (j, &sp) in after.iter().enumerate() {
                    let i = start + j;
                    let off = *l.fields.get(i)? as usize;
                    let ft = ts[i];
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, place.field(off, fsz, ft)?, binds)? { return Some(false); }
                }
                Some(true)
            }
            Pat::TupleStruct(row) => {
                let pats = self.u.prog.files[file].ast.list(self.u.prog.files[file].ast.row(row).fields).to_vec();
                let TyKind::Adt(adt_def, args, _) = self.kind(ty) else { return None };
                let adt = self.u.tcx.adts.get(&adt_def)?.clone();
                if adt.is_union { return None; }
                let place = if adt.repr_packed != 0 { PatPlace { addr: None, ..place } } else { place };
                let vi = match b.pat_res.get(&pat.0).copied() {
                    Some(Res::Def(d)) if self.u.prog.def(d).kind == DefKind::Variant => self.u.prog.def(d).sub,
                    _ => 0,
                };
                if adt.is_enum && self.enum_variant_index(val, ty)? != vi {
                    return Some(false);
                }
                let nf = adt.variants.get(vi as usize)?.fields.len();
                let rest_pos = pats.iter().position(|p| matches!(self.u.prog.files[file].ast.pat(*p), Pat::Rest));
                let (before, after) = match rest_pos {
                    Some(rp) => (&pats[..rp], &pats[rp + 1..]),
                    None => (pats.as_slice(), &[][..]),
                };
                if rest_pos.is_none() && pats.len() != nf { return None; }
                if before.len() + after.len() > nf { return None; }
                let l = self.layout(ty);
                let field_off = |fi: usize| -> Option<usize> {
                    if adt.is_enum { l.variant_fields.get(vi as usize)?.get(fi).map(|&o| o as usize) }
                    else { l.fields.get(fi).map(|&o| o as usize) }
                };
                let tenv = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                for (i, &sp) in before.iter().enumerate() {
                    let off = field_off(i)?;
                    let ft = self.u.tcx.field_ty(&self.u.prog, tenv, adt_def, vi, i as u32, self.u.tcx.tys.list(args));
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, place.field(off, fsz, ft)?, binds)? { return Some(false); }
                }
                let start = nf - after.len();
                for (j, &sp) in after.iter().enumerate() {
                    let i = start + j;
                    let off = field_off(i)?;
                    let ft = self.u.tcx.field_ty(&self.u.prog, tenv, adt_def, vi, i as u32, self.u.tcx.tys.list(args));
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, sp, place.field(off, fsz, ft)?, binds)? { return Some(false); }
                }
                Some(true)
            }
            Pat::Struct(row) => {
                let fields = self.u.prog.files[file].ast.list(self.u.prog.files[file].ast.row(row).fields()).to_vec();
                let TyKind::Adt(adt_def, args, _) = self.kind(ty) else { return None };
                let adt = self.u.tcx.adts.get(&adt_def)?.clone();
                if adt.is_union { return None; }
                let place = if adt.repr_packed != 0 { PatPlace { addr: None, ..place } } else { place };
                let vi = match b.pat_res.get(&pat.0).copied() {
                    Some(Res::Def(d)) if self.u.prog.def(d).kind == DefKind::Variant => self.u.prog.def(d).sub,
                    _ => 0,
                };
                if adt.is_enum && self.enum_variant_index(val, ty)? != vi {
                    return Some(false);
                }
                let l = self.layout(ty);
                let tenv = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                for fp in fields {
                    let txt = self.u.prog.files[file].text(fp.name).to_string();
                    let name = if txt.as_bytes().first()?.is_ascii_digit() {
                        txt.parse::<u32>().ok()? | 0x8000_0000
                    } else {
                        self.u.prog.syms.get(&txt)?
                    };
                    let fi = self.field_index(ty, vi, name)? as usize;
                    let off = if adt.is_enum { *l.variant_fields.get(vi as usize)?.get(fi)? as usize } else { *l.fields.get(fi)? as usize };
                    let ft = self.u.tcx.field_ty(&self.u.prog, tenv, adt_def, vi, fi as u32, self.u.tcx.tys.list(args));
                    let fsz = self.size(ft) as usize;
                    if !self.match_pat_inner(b, env, fp.pat, place.field(off, fsz, ft)?, binds)? { return Some(false); }
                }
                Some(true)
            }
            _ => None,
        }
    }

    fn match_pat_res(&mut self, b: &Body, pat: crate::ast::PatId, val: &[u8], ty: TyId) -> Option<bool> {
        match b.pat_res.get(&pat.0).copied()? {
            Res::Def(d) => match self.u.prog.def(d).kind {
                DefKind::Variant => Some(self.enum_variant_index(val, ty)? == self.u.prog.def(d).sub),
                DefKind::Struct => Some(true),
                DefKind::Const | DefKind::AssocConst => {
                    let args = b.res_args.get(&(pat.0 | crate::typeck::PAT_KEY)).copied().unwrap_or_default();
                    let a = self.const_read(d, args)?;
                    let n = self.size(ty) as usize;
                    let cv = unsafe { std::slice::from_raw_parts(a as *const u8, n) };
                    self.value_eq(val, cv, ty)
                }
                _ => None,
            },
            Res::ConstParam(i) => {
                let cv = self.const_param_bytes(b, i)?;
                self.value_eq(val, &cv, ty)
            }
            _ => None,
        }
    }

    fn owned_local_place(&self, b: &Body, e: ExprId) -> bool {
        match self.u.prog.files[b.file as usize].ast.expr(e).kind() {
            ExprKind::Path(_) => matches!(b.res.get(&e.0), Some(Res::Local(_))),
            ExprKind::Paren(x) => self.owned_local_place(b, x),
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => b.field_idx.get(&e.0).is_none_or(|f| f.0 == 0) && self.owned_local_place(b, x),
            ExprKind::Index(x, _) => b.index_derefs(e.0) == 0 && self.owned_local_place(b, x),
            _ => false,
        }
    }

    /// A shared receiver's address, retaining slice metadata through field projections.
    /// Owned locals (whose pointers could escape), overloaded derefs and raw-pointer
    /// derefs stay outside the subset.
    fn borrow(&mut self, b: &Body, env: &mut Env, e: ExprId) -> Option<Val> {
        if self.owned_local_place(b, e) { return None; }
        match self.u.prog.files[b.file as usize].ast.expr(e).kind() {
            ExprKind::Paren(x) => return self.borrow(b, env, x),
            ExprKind::Unary(UnOp::Deref, x) if matches!(self.kind(b.ty(x)), TyKind::Ref(..)) => return self.eval(b, env, x),
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let (derefs, fi) = b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                let (ptr, t) = match (derefs, self.kind(b.ty(x))) {
                    (0, _) => (self.borrow(b, env, x)?, b.ty(x)),
                    (1, TyKind::Ref(_, inner, _)) if !b.ov_deref(x.0, 0).is_some() => (self.eval(b, env, x)?, inner),
                    _ => return None,
                };
                let off = match self.kind(t) {
                    TyKind::Tuple(_) => *self.layout(t).fields.get(fi as usize)?,
                    TyKind::Adt(..) => self.struct_field_off(t, fi)?,
                    _ => return None,
                };
                let a = rd_u64(&ptr, 0)?.checked_add(off as u64)?;
                let et = b.ty(e);
                if self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, et) {
                    if !matches!(self.kind(et), TyKind::Slice(_) | TyKind::Str) || ptr.len() != 16 { return None; }
                    return Some(Val::wide(a, rd_u64(&ptr, 8)?));
                }
                return Some(Val::word(a));
            }
            ExprKind::Path(_) => {
                if let Some(Res::Def(d)) = b.res.get(&e.0).copied() {
                    if self.u.prog.def(d).kind == DefKind::Static {
                        let a = self.u.ctfe_static_addr(d)?;
                        return Some(Val::word(a));
                    }
                }
            }
            ExprKind::Index(x, index) => {
                if b.ov_index.contains_key(&e.0) { return None; }
                let derefs = b.index_derefs(e.0);
                let (ptr, t) = match (derefs, self.kind(b.ty(x))) {
                    (0, _) => (self.borrow(b, env, x)?, b.ty(x)),
                    (1, TyKind::Ref(_, inner, _)) => (self.eval(b, env, x)?, inner),
                    _ => return None,
                };
                let (et, n) = match self.kind(t) {
                    TyKind::Array(et, n) => (et, n.try_to_target_usize(&self.u.tcx.tys)?),
                    TyKind::Slice(et) => (et, rd_u64(&ptr, 8)?),
                    _ => return None,
                };
                let key = self.eval(b, env, index)?;
                let base = rd_u64(&ptr, 0)?;
                let stride = self.size(et) as u64;
                let address = |i: u64| base.checked_add(i.checked_mul(stride)?);
                let ty = b.ty(index);
                if ty == self.u.tcx.tys.usize_ {
                    let i = rd_u64(&key, 0)?;
                    if i >= n { return None; }
                    return Some(Val::word(address(i)?));
                }
                // A built-in range borrows a slice. Keep both words, including
                // when the slice is a field of an aggregate such as split_at's pair.
                use crate::lang_items::LangItem;
                let TyKind::Adt(d, args, _) = self.kind(ty) else { return None };
                let item = *self.u.tcx.lang_items.by_def.get(&d)?;
                if item != LangItem::RangeFull && self.u.tcx.tys.list(args) != [self.u.tcx.tys.usize_] { return None; }
                let layout = self.layout(ty);
                let bound = |i: usize| rd_u64(&key, *layout.fields.get(i)? as usize);
                let (lo, hi) = match item {
                    LangItem::RangeFull => (0, n),
                    LangItem::Range => (bound(0)?, bound(1)?),
                    LangItem::RangeFrom => (bound(0)?, n),
                    LangItem::RangeTo => (0, bound(0)?),
                    LangItem::RangeToInclusive => (0, bound(0)?.checked_add(1)?),
                    LangItem::RangeInclusiveStruct => {
                        let end = bound(1)?.checked_add(1)?;
                        let exhausted = *key.get(*layout.fields.get(2)? as usize)?;
                        (if exhausted == 0 { bound(0)? } else { end }, end)
                    }
                    _ => return None,
                };
                if lo > hi || hi > n { return None; }
                return Some(Val::wide(address(lo)?, hi - lo));
            }
            _ => {}
        }
        let t = b.ty(e);
        if self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, t)
            || !self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), t) { return None; }
        let v = self.eval(b, env, e)?;
        let l = self.layout(t);
        if l.uninhabited || v.len() != l.size as usize { return None; }
        let a = if l.size == 0 { l.align.max(1) as u64 }
            else { self.u.data(&v, l.align.max(8) as u64, crate::syms::DataKind::Typed(t)) };
        Some(Val::word(a))
    }

    // Either &mut local or the implicit reborrow of a borrowed parameter.
    fn borrow_argument(&self, b: &Body, env: &Env, e: ExprId) -> Option<(usize, TyId)> {
        let TyKind::Ref(true, ty, _) = self.kind(b.ty(e)) else { return None };
        if !matches!(self.kind(ty), TyKind::Array(..) | TyKind::Adt(..)) || b.coerce(e.0).is_some() { return None; }
        let ast = &self.u.prog.files[b.file as usize].ast;
        let e = crate::lit::strip_paren(ast, e);
        let (place, reborrow) = match ast.expr(e).kind() {
            ExprKind::AddrOf(false, true, x) => (crate::lit::strip_paren(ast, x), false),
            ExprKind::Path(_) => (e, true),
            _ => return None,
        };
        let &Res::Local(li) = b.res.get(&place.0)? else { return None };
        let li = li as usize;
        (env.borrowed(li) == reborrow).then_some((li, ty))
    }

    fn local_place(&mut self, b: &Body, env: &mut Env, e: ExprId) -> Option<(usize, usize)> {
        match self.u.prog.files[b.file as usize].ast.expr(e).kind() {
            ExprKind::Paren(x) => self.local_place(b, env, x),
            ExprKind::Path(_) => match b.res.get(&e.0) {
                Some(Res::Local(li)) if !env.borrowed(*li as usize) => Some((*li as usize, 0)),
                _ => None,
            },
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let (derefs, fi) = b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                if derefs != 0 { return None; }
                let t = b.ty(x);
                let off = match self.kind(t) {
                    TyKind::Tuple(_) => *self.layout(t).fields.get(fi as usize)?,
                    TyKind::Adt(..) => self.struct_field_off(t, fi)?,
                    _ => return None,
                };
                let (li, base) = self.local_place(b, env, x)?;
                Some((li, base.checked_add(off as usize)?))
            }
            ExprKind::Index(x, index) => {
                if b.ov_index.contains_key(&e.0) || b.ty(index) != self.u.tcx.tys.usize_ { return None; }
                let (li, base, ty) = match b.index_derefs(e.0) {
                    0 => {
                        let (li, base) = self.local_place(b, env, x)?;
                        (li, base, b.ty(x))
                    }
                    1 => {
                        let (li, ty) = self.borrow_argument(b, env, x)?;
                        (li, 0, ty)
                    }
                    _ => return None,
                };
                let typing = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                let ty = self.u.tcx.try_normalize_erasing_regions(&self.u.prog, typing, ty).ok()?;
                let TyKind::Array(et, n) = self.kind(ty) else { return None };
                let n = n.try_to_target_usize(&self.u.tcx.tys)?;
                let i = rd_u64(&self.eval(b, env, index)?, 0)?;
                if i >= n { return None; }
                Some((li, base.checked_add((i as usize).checked_mul(self.size(et) as usize)?)?))
            }
            _ => None,
        }
    }

    /// Relax's offset_of! expands to an inline const taking a raw field address of a
    /// MaybeUninit<T>, then subtracting its base address. Recognize that entire typed
    /// computation and answer from the layout. Do not materialize uninitialized bytes or
    /// make general pointer-to-integer casts legal in CTFE (rustc's offset_of is a builtin).
    fn offset_of(&mut self, b: &Body, pos: u32, bl: crate::ast::BlockId) -> Option<Val> {
        // Only the macro expansion, never a user-written pointer-to-integer const.
        if !in_offset_of(&self.u.prog, b.file, pos) { return None; }
        let ast = &self.u.prog.files[b.file as usize].ast;
        let [Stmt::Let(r1), Stmt::Let(r2), Stmt::Let(r3), Stmt::Expr(false, tail)] = ast.stmts(bl) else { return None };
        let (crate::ast::LetStmt { pat: up, init: ui, else_: ue, .. },
             crate::ast::LetStmt { pat: bp, init: bi, else_: be, .. },
             crate::ast::LetStmt { pat: fp, init: fi, else_: fe, .. }) = (ast.row(*r1), ast.row(*r2), ast.row(*r3));
        let (Some(ui), Some(bi), Some(fi), None, None, None) = (&ui.get(), &bi.get(), &fi.get(), ue.get(), be.get(), fe.get()) else { return None };
        for pat in [up, bp, fp] {
            if !matches!(ast.pat(*pat), crate::ast::Pat::Ident { by_ref: false, mutbl: false, sub, .. } if sub.is_none()) || b.pat_bind_ref.contains_key(&pat.0) { return None; }
        }
        let (ul, base, field) = (*b.pat_local.get(&up.0)?, *b.pat_local.get(&bp.0)?, *b.pat_local.get(&fp.0)?);
        let TyKind::Adt(mu, _, _) = self.kind(b.ty(*ui)) else { return None };
        if self.u.tcx.lang_items.get(crate::lang_items::LangItem::MaybeUninit) != Some(mu) { return None; }
        let ExprKind::Call(f, args) = ast.expr(*ui).kind() else { return None };
        let TyKind::FnDef(d, _, _) = self.kind(b.ty(f)) else { return None };
        if !args.is_empty() || self.u.prog.def(d).krate != self.u.core_crate || self.u.prog.name(d) != "uninit" { return None; }
        let ExprKind::MethodCall(recv, mrow) = ast.expr(*bi).kind() else { return None };
        let args = ast.row(mrow).args;
        let m = b.methods.get(&bi.0)?;
        if !args.is_empty() || b.res.get(&recv.0) != Some(&Res::Local(ul)) || m.derefs != 0 || m.autoref != 1
            || self.u.prog.def(m.def).krate != self.u.core_crate || self.u.prog.name(m.def) != "as_ptr" { return None; }
        let ExprKind::Unsafe(fb) = ast.expr(*fi).kind() else { return None };
        let [Stmt::Expr(false, addr)] = ast.stmts(fb) else { return None };
        let ExprKind::AddrOf(true, false, place) = ast.expr(*addr).kind() else { return None };
        // The tail is exactly `unsafe { <*const _>::cast::<u8>(field).offset_from_unsigned(base as *const u8) }`.
        let ExprKind::Unsafe(tb) = ast.expr(*tail).kind() else { return None };
        let [Stmt::Expr(false, dist)] = ast.stmts(tb) else { return None };
        let ExprKind::MethodCall(recv, mrow) = ast.expr(*dist).kind() else { return None };
        let m = b.methods.get(&dist.0)?;
        if self.u.prog.def(m.def).krate != self.u.core_crate || self.u.prog.name(m.def) != "offset_from_unsigned" { return None; }
        let [origin] = ast.list(ast.row(mrow).args) else { return None };
        let ExprKind::Call(cast, cargs) = ast.expr(recv).kind() else { return None };
        let TyKind::FnDef(cd, _, _) = self.kind(b.ty(cast)) else { return None };
        if self.u.prog.def(cd).krate != self.u.core_crate || self.u.prog.name(cd) != "cast" { return None; }
        let [fv] = ast.list(cargs) else { return None };
        if b.res.get(&fv.0) != Some(&Res::Local(field)) { return None; }
        let ExprKind::Cast(value, _) = ast.expr(*origin).kind() else { return None };
        if b.res.get(&value.0) != Some(&Res::Local(base)) { return None; }
        for e in [recv, *origin] {
            if !matches!(self.kind(b.ty(e)), TyKind::Ptr(false, p) if matches!(self.kind(p), TyKind::Int(crate::program::Prim::U8))) { return None; }
        }
        let offset = self.place_offset(b, place, base)? as u64;
        Some(Val::word(offset))
    }

    fn place_offset(&mut self, b: &Body, e: ExprId, base: u32) -> Option<u32> {
        let kind = self.u.prog.files[b.file as usize].ast.expr(e).kind();
        let (x, fi) = match kind {
            ExprKind::Paren(x) => return self.place_offset(b, x, base),
            ExprKind::Unary(UnOp::Deref, x) if b.res.get(&x.0) == Some(&Res::Local(base)) => return Some(0),
            ExprKind::Field(x, _) => {
                let (derefs, fi) = b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                if derefs != 0 { return None; }
                (x, fi)
            }
            ExprKind::TupleField(x, fi) => {
                if b.field_idx.get(&e.0).is_some_and(|f| f.0 != 0) { return None; }
                (x, fi)
            }
            _ => return None,
        };
        let t = b.ty(x);
        if self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, t) { return None; }
        let offset = match self.kind(t) {
            TyKind::Tuple(_) => *self.layout(t).fields.get(fi as usize)?,
            TyKind::Adt(..) => self.struct_field_off(t, fi)?,
            _ => return None,
        };
        self.place_offset(b, x, base)?.checked_add(offset)
    }

    fn fn_pointer(&mut self, t: TyId) -> Option<Val> {
        Some(Val::word(match self.reify(t)? {
            Reified::Slot(id) => self.u.entry(id),
            Reified::Foreign(d) => self.u.aot_foreign_addr(d),
        }))
    }

    fn reify(&mut self, t: TyId) -> Option<Reified> {
        // rustc_const_eval/src/interpret/cast.rs: InterpCx::cast reifies FnDef constants.
        // Unit::entry is a permanent callable address, including before the body is compiled.
        let TyKind::FnDef(d, args, _) = self.kind(t) else { return None };
        let instance = self.u.tcx.resolve_instance_raw(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, self.u.tcx.tys.list(args)).ok()?;
        // Both trivial and nontrivial drop glue use the same entry as lowered calls.
        if let crate::instance::InstanceKind::Shim(crate::instance::ShimKind::DropGlue(..)) = instance.def {
            return Some(Reified::Slot(self.u.instance_fn_id(instance)));
        }
        let crate::instance::InstanceKind::Item(d) = instance.def else { return None; };
        let args = instance.compact_args(&self.u.tcx);
        // Foreign symbols and track_caller shims have different entry conventions.
        if self.u.prog.def(d).kind == DefKind::ForeignFn {
            return self.u.aot_target.then_some(Reified::Foreign(d));
        }
        if self.u.tcx.fn_sig(&self.u.prog, d).is_some_and(|s| s.track_caller()) { return None; }
        Some(Reified::Slot(self.u.fn_id(crate::jit::FnKey::Inst(d, args))))
    }

    fn lit(&mut self, b: &Body, e: ExprId, k: LitKind, t: TyId) -> Option<Val> {
        let file = b.file as usize;
        let (lo, hi) = self.u.prog.files[file].ast.expr_span(e);
        let text = std::str::from_utf8(self.u.prog.files[file].bytes(lo, hi)).ok()?;
        match k {
            LitKind::Int | LitKind::Float => match self.kind(t) {
                TyKind::Float(p) => {
                    let num: String = text.chars().filter(|c| *c != '_').collect();
                    let num = num.trim_end_matches("f32").trim_end_matches("f64");
                    if num.starts_with("0x") || num.starts_with("0o") || num.starts_with("0b") {
                        return None;
                    }
                    if p == crate::program::Prim::F32 {
                        Some(Val::of(&num.parse::<f32>().ok()?.to_bits().to_le_bytes()))
                    } else {
                        Some(Val::of(&num.parse::<f64>().ok()?.to_bits().to_le_bytes()))
                    }
                }
                TyKind::Int(_) => {
                    let (n, s) = self.int_of(t)?;
                    let v = crate::const_fold::parse_int_lit(text)?;
                    // A positive literal must fit. Negated signed minimum literals are
                    // handled at the unary expression, before evaluating the operand.
                    let max = if s { u128::MAX >> (129 - n * 8) } else { u128::MAX >> (128 - n * 8) };
                    if v > max {
                        return None;
                    }
                    Some(Val::int(v as i128, n))
                }
                _ => None,
            },
            LitKind::Bool(x) => Some(Val::byte(x as u8)),
            LitKind::Char => {
                let s = crate::lit::unescape_str(text);
                let mut it = s.chars();
                let c = it.next()?;
                if it.next().is_some() {
                    return None;
                }
                Some(Val::of(&(c as u32).to_le_bytes()))
            }
            LitKind::Byte => {
                let v = crate::lit::unescape_bytes(text);
                if v.len() != 1 {
                    return None;
                }
                Some(Val::byte(v[0]))
            }
            LitKind::Str | LitKind::RawStr => {
                if !matches!(self.kind(t), TyKind::Ref(_, s, _) if matches!(self.kind(s), TyKind::Str)) {
                    return None;
                }
                let s = crate::lit::unescape_str(text);
                let a = self.u.lit_data(s.as_bytes());
                Some(Val::wide(a, s.len() as u64))
            }
            LitKind::ByteStr => {
                let v = crate::lit::unescape_bytes(text);
                match self.kind(t) {
                    TyKind::Ref(_, a, _) if matches!(self.kind(a), TyKind::Array(_, n) if n.try_to_target_usize(&self.u.tcx.tys) == Some(v.len() as u64)) => {}
                    _ => return None,
                }
                let a = self.u.lit_data(&v);
                Some(Val::word(a))
            }
            LitKind::CStr => {
                let mut v = crate::lit::unescape_bytes(text);
                if v.contains(&0) { return None; }
                v.push(0);
                Some(Val::wide(self.u.lit_data(&v), v.len() as u64))
            }
        }
    }

    fn binary(&mut self, b: &Body, env: &mut Env, op: BinOp, x: ExprId, y: ExprId) -> Option<Val> {
        // short-circuit logic
        if matches!(op, BinOp::And | BinOp::Or) {
            let a = *self.eval(b, env, x)?.first()? & 1;
            if (op == BinOp::And && a == 0) || (op == BinOp::Or && a == 1) {
                return Some(Val::byte(a));
            }
            let c = *self.eval(b, env, y)?.first()? & 1;
            return Some(Val::byte(c));
        }
        let xt = b.ty(x);
        let av = self.eval(b, env, x)?;
        let bv = self.eval(b, env, y)?;
        self.binary_of(op, &av, xt, &bv, b.ty(y), env.arith)
    }

    /// A built-in binary operator's value on its operands' values, in the body of `arith`'s
    /// method when there is one.
    fn binary_of(&mut self, op: BinOp, av: &[u8], xt: TyId, bv: &[u8], yt: TyId, arith: Option<CoreArith>) -> Option<Val> {
        self.binary_values(op, av, xt, bv, yt).or_else(|| {
            // Relax core uses ordinary arithmetic for the low bits. Its
            // overflowing methods compute the carry separately.
            let arith = arith?;
            if arith.op != op || xt != yt || !matches!(self.kind(xt), TyKind::Int(_)) { return None; }
            let (n, signed) = self.int_of(xt)?;
            // Signed overflowing_mul multiplies the same-width unsigned bit patterns.
            if arith.receiver != xt && !(arith.overflowing_mul && !signed && self.int_of(arith.receiver) == Some((n, true))) {
                return None;
            }
            if av.len() != n || bv.len() != n { return None; }
            let a = load_int(&av, n, signed);
            let rhs = load_int(&bv, n, signed);
            let r = match op {
                BinOp::Add => a.wrapping_add(rhs),
                BinOp::Sub => a.wrapping_sub(rhs),
                _ => a.wrapping_mul(rhs),
            };
            Some(Val::int(r, n))
        })
    }

    fn binary_values(&mut self, op: BinOp, av: &[u8], xt: TyId, bv: &[u8], yt: TyId) -> Option<Val> {
        let cmp = |r: bool| Some(Val::byte(r as u8));
        if let TyKind::Float(p) = self.kind(xt) {
            if xt != yt { return None; }
            // Round at the operand width, and keep IEEE comparisons (including NaN).
            macro_rules! float {
                ($ty:ty) => {{
                    let x = <$ty>::from_le_bytes(av.try_into().ok()?);
                    let y = <$ty>::from_le_bytes(bv.try_into().ok()?);
                    let r = match op {
                        BinOp::Eq => return cmp(x == y),
                        BinOp::Ne => return cmp(x != y),
                        BinOp::Lt => return cmp(x < y),
                        BinOp::Le => return cmp(x <= y),
                        BinOp::Gt => return cmp(x > y),
                        BinOp::Ge => return cmp(x >= y),
                        BinOp::Add => x + y,
                        BinOp::Sub => x - y,
                        BinOp::Mul => x * y,
                        BinOp::Div => x / y,
                        BinOp::Rem => x % y,
                        _ => return None,
                    };
                    // Do not bake the producer CPU's arithmetic NaN into the cache.
                    let r = if r.is_nan() { <$ty>::NAN } else { r };
                    Some(Val::of(&r.to_le_bytes()))
                }};
            }
            return match p {
                Prim::F32 => float!(f32),
                Prim::F64 => float!(f64),
                _ => None,
            };
        }
        let (n, s) = self.int_of(xt)?;
        let (nq, sq) = self.int_of(yt)?;
        if av.len() != n || bv.len() != nq { return None; }
        if n == 16 {
            let pu = u128::from_le_bytes(av.try_into().ok()?);
            let pi = pu as i128;
            if matches!(op, BinOp::Shl | BinOp::Shr) {
                let qi = load_int(bv, nq, sq);
                if qi < 0 || qi >= 128 { return None; }
                let sh = qi as u32;
                let r = match (op, s) {
                    (BinOp::Shl, _) => (pu << sh).to_le_bytes(),
                    (BinOp::Shr, true) => (pi >> sh).to_le_bytes(),
                    (BinOp::Shr, false) => (pu >> sh).to_le_bytes(),
                    _ => unreachable!(),
                };
                return Some(Val::of(&r));
            }
            if nq != 16 { return None; }
            let qu = u128::from_le_bytes(bv.try_into().ok()?);
            let qi = qu as i128;
            let bytes = match (op, s) {
                (BinOp::Eq, _) => return cmp(pu == qu),
                (BinOp::Ne, _) => return cmp(pu != qu),
                (BinOp::Lt, true) => return cmp(pi < qi),
                (BinOp::Lt, false) => return cmp(pu < qu),
                (BinOp::Le, true) => return cmp(pi <= qi),
                (BinOp::Le, false) => return cmp(pu <= qu),
                (BinOp::Gt, true) => return cmp(pi > qi),
                (BinOp::Gt, false) => return cmp(pu > qu),
                (BinOp::Ge, true) => return cmp(pi >= qi),
                (BinOp::Ge, false) => return cmp(pu >= qu),
                (BinOp::Add, true) => pi.checked_add(qi)?.to_le_bytes(),
                (BinOp::Add, false) => pu.checked_add(qu)?.to_le_bytes(),
                (BinOp::Sub, true) => pi.checked_sub(qi)?.to_le_bytes(),
                (BinOp::Sub, false) => pu.checked_sub(qu)?.to_le_bytes(),
                (BinOp::Mul, true) => pi.checked_mul(qi)?.to_le_bytes(),
                (BinOp::Mul, false) => pu.checked_mul(qu)?.to_le_bytes(),
                (BinOp::Div, true) => pi.checked_div(qi)?.to_le_bytes(),
                (BinOp::Div, false) => pu.checked_div(qu)?.to_le_bytes(),
                (BinOp::Rem, true) => pi.checked_rem(qi)?.to_le_bytes(),
                (BinOp::Rem, false) => pu.checked_rem(qu)?.to_le_bytes(),
                (BinOp::BitAnd, _) => (pu & qu).to_le_bytes(),
                (BinOp::BitOr, _) => (pu | qu).to_le_bytes(),
                (BinOp::BitXor, _) => (pu ^ qu).to_le_bytes(),
                (BinOp::And | BinOp::Or | BinOp::Shl | BinOp::Shr, _) => unreachable!(),
            };
            return Some(Val::of(&bytes));
        }
        if n > 16 {
            return None;
        }
        let p = load_int(av, n, s);
        let q = load_int(bv, nq, sq);
        let (pi, qi) = (p as i128, q as i128);
        // N:rustc_mir_build/src/builder/expr/as_rvalue.rs:533-589: both / and %
        // reject MIN/-1 regardless of the body's overflow policy.
        if s && matches!(op, BinOp::Div | BinOp::Rem) && qi == -1 && pi == -(1i128 << (n * 8 - 1)) { return None; }
        let r: i128 = match op {
            BinOp::Eq => return cmp(p == q),
            BinOp::Ne => return cmp(p != q),
            BinOp::Lt => return cmp(if s { pi < qi } else { p < q }),
            BinOp::Le => return cmp(if s { pi <= qi } else { p <= q }),
            BinOp::Gt => return cmp(if s { pi > qi } else { p > q }),
            BinOp::Ge => return cmp(if s { pi >= qi } else { p >= q }),
            BinOp::Add => pi.checked_add(qi)?,
            BinOp::Sub => pi.checked_sub(qi)?,
            BinOp::Mul => pi.checked_mul(qi)?,
            BinOp::Div => {
                if qi == 0 {
                    return None;
                }
                pi.checked_div(qi)?
            }
            BinOp::Rem => {
                if qi == 0 || (s && pi == -(1i128 << (n * 8 - 1)) && qi == -1) {
                    return None;
                }
                pi.checked_rem(qi)?
            }
            BinOp::BitAnd => pi & qi,
            BinOp::BitOr => pi | qi,
            BinOp::BitXor => pi ^ qi,
            BinOp::Shl | BinOp::Shr => {
                if qi < 0 || qi >= (n * 8) as i128 {
                    return None;
                }
                if op == BinOp::Shl {
                    // bits shifted out are dropped (only the shift amount can overflow)
                    let m = if n >= 16 { u128::MAX } else { (1u128 << (n * 8)) - 1 };
                    (((p as u128) << qi) & m) as i128
                } else if s {
                    pi >> qi
                } else {
                    ((p as u128) >> qi) as i128
                }
            }
            BinOp::And | BinOp::Or => unreachable!(),
        };
        let r = if matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr) { wrap(r, n, s) } else { r };
        if !fits(r, n, s) {
            return None;
        }
        Some(Val::int(r, n))
    }

    /// A fieldless variant's path cast to an integer: its discriminant (lower::variant_cast_discr),
    /// the explicit discriminant constant read as any constant is, plus the variant's offset. No
    /// enum value is built, so no layout is asked for. None: not such a cast.
    fn variant_cast(&mut self, b: &Body, x: ExprId, t: TyId) -> Option<Option<Val>> {
        if !matches!(self.kind(t), TyKind::Int(_)) {
            return None;
        }
        let ast = &self.u.prog.files[b.file as usize].ast;
        let x = crate::lit::strip_paren(ast, x);
        if !matches!(ast.expr(x).kind(), ExprKind::Path(_)) {
            return None;
        }
        let Some(&Res::Def(d)) = b.res.get(&x.0) else { return None };
        let (explicit, offset, rt) = crate::lower::variant_cast_discr(self.u, d, b.ty(x))?;
        let (n, signed) = self.int_of(rt)?;
        let base = match explicit {
            Some(c) => match self.const_data(c, Vec::new()) {
                Some(a) => load_int(unsafe { std::slice::from_raw_parts(a as *const u8, n) }, n, signed),
                None => return Some(None),
            },
            None => 0,
        };
        let repr = Val::int(base.wrapping_add(offset as i128), n);
        Some(self.cast(&repr, rt, t))
    }

    fn cast(&mut self, v: &[u8], from: TyId, to: TyId) -> Option<Val> {
        let (fk, tk) = (self.kind(from), self.kind(to));
        match (&fk, &tk) {
            (TyKind::FnDef(..), TyKind::FnPtr(..) | TyKind::Ptr(..)) => self.fn_pointer(from),
            (TyKind::Int(_), TyKind::Ptr(_, inner)) if !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, *inner) => {
                let (n, s) = self.int_of(from)?;
                Some(Val::int(load_int(v, n, s), 8))
            }
            (TyKind::Ptr(..) | TyKind::Ref(..) | TyKind::FnPtr(..), TyKind::Ptr(..)) if self.size(from) == self.size(to) => Some(Val::of(v)),
            (TyKind::Ptr(..), TyKind::Ptr(_, inner)) if v.len() == 16 && !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, *inner) => Some(Val::of(v.get(..8)?)),
            (TyKind::Int(_) | TyKind::Bool | TyKind::Char, TyKind::Int(_)) => {
                let (n, s) = self.int_of(from)?;
                let x = load_int(v, n, s);
                let (m, _) = self.int_of(to)?;
                Some(Val::int(x, m))
            }
            (TyKind::Int(_), TyKind::Float(p)) => {
                let (n, signed) = self.int_of(from)?;
                if v.len() != n { return None; }
                let x = load_int(v, n, signed);
                // Converting an integer via f64 can round twice on the way to f32.
                match p {
                    Prim::F32 => Some(Val::of(&(if signed { x as f32 } else { x as u128 as f32 }).to_le_bytes())),
                    Prim::F64 => Some(Val::of(&(if signed { x as f64 } else { x as u128 as f64 }).to_le_bytes())),
                    _ => None,
                }
            }
            (TyKind::Float(Prim::F32), TyKind::Float(Prim::F64)) => {
                let x = f32::from_le_bytes(v.try_into().ok()?);
                Some(Val::of(&(if x.is_nan() { f64::NAN } else { x as f64 }).to_le_bytes()))
            }
            (TyKind::Float(Prim::F64), TyKind::Float(Prim::F32)) => {
                let x = f64::from_le_bytes(v.try_into().ok()?);
                Some(Val::of(&(if x.is_nan() { f32::NAN } else { x as f32 }).to_le_bytes()))
            }
            (TyKind::Float(p), TyKind::Int(_)) => {
                let x = match p {
                    Prim::F32 => f32::from_le_bytes(v.try_into().ok()?) as f64,
                    Prim::F64 => f64::from_le_bytes(v.try_into().ok()?),
                    _ => return None,
                };
                let (n, signed) = self.int_of(to)?;
                // Rust's casts truncate, saturate to the destination width and map NaN to zero.
                let shift = 128 - n * 8;
                let i = if signed {
                    let max = i128::MAX >> shift;
                    (x as i128).clamp(!max, max)
                } else {
                    (x as u128).min(u128::MAX >> shift) as i128
                };
                Some(Val::int(i, n))
            }
            (TyKind::Int(_), TyKind::Char) => {
                // only `u8 as char` is a valid cast
                let (n, s) = self.int_of(from)?;
                if n != 1 || s {
                    return None;
                }
                Some(Val::of(&(v[0] as u32).to_le_bytes()))
            }
            (TyKind::Adt(d, _, _), TyKind::Int(_)) => {
                // a fieldless enum's discriminant
                let adt = self.u.tcx.adts.get(d).cloned()?;
                if !adt.is_enum || adt.variants.iter().any(|x| !x.fields.is_empty()) {
                    return None;
                }
                let l = self.layout(from);
                if l.uninhabited { return None; }
                let disc = match l.tag {
                    Some((toff, relax_backend::rir::Mem::Int(tn, ts))) => {
                        let raw = load_int(v.get(toff as usize..(toff + tn as u32) as usize)?, tn as usize, ts);
                        crate::lower::decode_tag_const(self.u, raw, &l, &adt)?
                    }
                    None => match l.enc {
                        crate::layout::TagEnc::Single(vi) => adt.discriminant_for_variant(&self.u.tcx, &self.u.prog, vi)?.signed_value(),
                        _ => return None,
                    },
                    _ => return None,
                };
                let (m, _) = self.int_of(to)?;
                Some(Val::int(disc, m))
            }
            _ if fk == tk => Some(Val::of(v)),
            _ => None,
        }
    }

    /// `const_data` of the constant a path names, asked once per evaluation: reading the
    /// value again adds nothing to the evaluation's certificate.
    fn const_read(&mut self, d: crate::program::DefId, args: crate::types::TyList) -> Option<u64> {
        if let Some(&a) = self.consts.get(&(d, args)) { return Some(a); }
        let a = self.const_data(d, self.u.tcx.tys.list(args).to_vec())?;
        self.consts.insert((d, args), a);
        Some(a)
    }

    /// The address of constant `d`'s value: already evaluated, or evaluated here. Never
    /// compiles anything: a constant outside the subset fails the evaluation that uses it,
    /// which then runs as code, the way it did before (its own const uses resolved there).
    fn const_data(&mut self, d: crate::program::DefId, args: Vec<TyId>) -> Option<u64> {
        let u = &mut *self.u;
        let (d, args) = if u.prog.def(d).kind == DefKind::AssocConst && u.prog.def(u.prog.def(d).parent).kind == DefKind::Trait {
            let instance = u.tcx.resolve_instance_raw(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, &args).expect("established instance dispatch");
            let relax_types::instance::InstanceKind::Item(d) = instance.def else { panic!("non-item associated const") };
            (d, instance.compact_args(&u.tcx))
        } else {
            (d, args)
        };
        // (the body around an inline const or a promoted value reads what they read)
        let reader = crate::jit::building_slot(u);
        if let Some(r) = reader { crate::jit::note_const_value(u, d, &args, r); }
        if let Some(&a) = u.consts.get(&(d, args.clone())) {
            crate::jit::cert_note_value(u, d, &args);
            return Some(a);
        }
        if crate::jit::refuses_tainted(u, d) { return None; }
        if u.const_failed.contains(&(d, args.clone())) || self.depth >= CALL_DEPTH {
            return None;
        }
        // Nested CTFE used to bypass the persistent value cache even when the
        // outer initializer came from a warm program.
        if let Some(a) = unsafe { crate::cache::const_value(u as *mut Unit, d, &args) } {
            crate::jit::warm_inputs(u, d, &args);
            if let Some(r) = reader { crate::jit::note_const_value(u, d, &args, r); }
            u.put_const(d, args, a);
            return Some(a);
        }
        let t = u.tcx.tys.subst_erasing_regions(u.tcx.const_ty(&u.prog, d)?, &args);
        // a constant that reads itself, directly or through others, is outside the subset (the
        // code path reports the cycle); each nested evaluation has a Ctx of its own, so
        // `depth` alone does not bound this recursion
        // (and nesting is bounded: each nested evaluation has a Ctx of its own, so `depth` alone does not
        // stop `C<T>` reading `C<Option<T>>` reading ...)
        let limit = u.prog.crates[u.prog.def(d).krate as usize].recursion_limit as usize;
        if CONSTS_READING.try_with(|c| c.borrow().len() >= limit || c.borrow().iter().any(|(cd, ca)| *cd == d && *ca == args)).unwrap_or(false) {
            return None;
        }
        struct Pop;
        impl Drop for Pop { fn drop(&mut self) { let _ = CONSTS_READING.try_with(|c| { c.borrow_mut().pop(); }); } }
        let _ = CONSTS_READING.try_with(|c| c.borrow_mut().push((d, args.clone())));
        self.depth += 1;
        let cert = crate::jit::CertGuard::begin(crate::jit::FnKey::Inst(d, args.clone()));
        let (buf, ok) = if self.u.interpreted_initializers_only() {
            // (without code to fall back to, a constant that needs memory is interpreted on its own)
            let l = self.u.layout_of(t);
            let buf = self.u.data(&vec![0u8; l.size.max(1) as usize], l.align.max(8) as u64, crate::syms::DataKind::Typed(t));
            let ok = {
                let _pop = Pop;
                self.u.ctfe_eval_into(d, &args, buf)
            };
            (buf, ok)
        } else {
            let bytes = { let _pop = Pop; eval_bytes(self.u, d, &args) };
            // Allocate into the unit's data arena only once CTFE succeeds so fallbacks do not
            // permanently consume bump-allocated data memory or register phantom symbols.
            match bytes {
                Some(bytes) => {
                    let l = self.u.layout_of(t);
                    let buf = if bytes.is_empty() {
                        self.u.data(&[0u8], l.align.max(8) as u64, crate::syms::DataKind::Typed(t))
                    } else {
                        self.u.data(&bytes, l.align.max(8) as u64, crate::syms::DataKind::Typed(t))
                    };
                    (buf, true)
                }
                None => (0, false),
            }
        };
        self.depth -= 1;
        if !ok {
            if self.trace && self.reason.is_none() { self.reason = last_failure(); }
            return None;
        }
        self.u.syms.set_data_name(buf, crate::jit::const_name(self.u, d, &args));
        let cert = cert.finish();
        zero_undefined(self.u, t, buf);
        self.u.syms.set_data_kind(buf, crate::syms::DataKind::Typed(t));
        if let Some(mut cache) = self.u.cache.take() {
            cache.record_const(self.u, d, &args, buf, &cert);
            self.u.cache = Some(cache);
        }
        let u = &mut *self.u;
        crate::zone_alloc::kept_with(|| u.const_certs.insert((d, args.clone()), cert));
        crate::jit::note_const_inputs(u, d, &args);
        if let Some(r) = reader { crate::jit::note_const_value(u, d, &args, r); }
        self.u.put_const(d, args, buf);
        Some(buf)
    }

    fn field_index(&self, t: TyId, vi: u32, name: u32) -> Option<u32> {
        if let TyKind::Adt(d, _, _) = self.u.tcx.tys.kind(t) {
            let a = self.u.tcx.adts.get(d)?;
            let v = a.variants.get(vi as usize)?;
            for (i, f) in v.fields.iter().enumerate() {
                if f.name == name {
                    return Some(i as u32);
                }
            }
        }
        None
    }

    fn struct_field_off(&mut self, t: TyId, fi: u32) -> Option<u32> {
        let adt = match self.kind(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).cloned()?,
            _ => return None,
        };
        if adt.is_enum {
            return None;
        }
        if adt.is_union {
            return Some(0);
        }
        self.layout(t).fields.get(fi as usize).copied()
    }

    /// A struct / enum value of variant `vi` with the given field values (unset bytes zero).
    fn build_adt(&mut self, t: TyId, vi: u32, vals: Vec<(u32, Val)>) -> Option<Val> {
        let adt = match self.kind(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).cloned()?,
            _ => return None,
        };
        let l = self.layout(t);
        if l.uninhabited {
            return None;
        }
        let mut out = Val::zeroed(l.size as usize);
        if adt.is_union {
            if vals.len() != 1 {
                return None;
            }
            put(&mut out, 0, &vals[0].1)?;
            return Some(out);
        }
        let nf = adt.variants.get(vi as usize)?.fields.len();
        if vals.len() != nf {
            // every field must be given (no `..base`, no partial values)
            return None;
        }
        for (fi, v) in vals {
            let off = if adt.is_enum { *l.variant_fields.get(vi as usize)?.get(fi as usize)? } else { *l.fields.get(fi as usize)? };
            put(&mut out, off as usize, &v)?;
        }
        if adt.is_enum {
            // the tag (lower::emit_store_disc)
            if let Some((toff, relax_backend::rir::Mem::Int(tn, _))) = l.tag {
                let tv = match l.enc {
                    crate::layout::TagEnc::Direct => Some(adt.tag_for_variant(&self.u.tcx, &self.u.prog, vi)?.val),
                    crate::layout::TagEnc::Single(_) => None,
                    crate::layout::TagEnc::Niche { untagged, lo, start, .. } => {
                        if vi == untagged {
                            None
                        } else {
                            Some(start.wrapping_add((vi - lo) as u128))
                        }
                    }
                };
                if let Some(tv) = tv {
                    put(&mut out, toff as usize, &tv.to_le_bytes()[..tn as usize])?;
                }
            } else if l.tag.is_some() {
                return None;
            }
        }
        Some(out)
    }

    /// The target a call names (`d` with `gargs`, through instance dispatch when `resolve`):
    /// an intrinsic the evaluator answers, or a checked `const fn` instance.
    fn callee(&mut self, d: crate::program::DefId, mut gargs: Vec<TyId>) -> Option<Callee> {
        let def = self.u.prog.def(d);
        if def.kind == DefKind::ForeignFn && self.u.is_intrinsic(d) {
            let intrinsic = Intrinsic::named(self.u.prog.name(d))?;
            return Some(Callee { def: d, gargs, kind: CalleeKind::Intrinsic(intrinsic) });
        }
        if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
            return None;
        }
        let ast = &self.u.prog.files[def.file as usize].ast;
        match &ast.item(def.item).kind {
            ItemKind::Fn(sig, _, _) if ast.fn_sig(*sig).konst && !ast.fn_sig(*sig).variadic => {}
            _ => return None,
        }
        // const fn bodies are checked once per unit (each constant's evaluation used to check
        // them again: AtomicU32::new 1,187 times in uizoo); a check that failed or waited for a
        // constant is not kept
        gargs.iter_mut().for_each(|t| *t = self.u.tcx.tys.erase_regions(*t));
        let key = (d, gargs);
        let epoch = self.u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
        let cached = self.u.ctfe_fn_bodies.lock().unwrap_or_else(|e| e.into_inner()).get(&key).filter(|x| x.0 == epoch).map(|x| x.1.clone());
        let body = match cached {
            Some(b) => b,
            None => {
                let b = match check_quiet(self.u, d, &key.1) {
                    Ok(b) => b,
                    Err(why) => {
                        if self.trace { self.reason = Some(why); }
                        return None;
                    }
                };
                self.u.ctfe_fn_bodies.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), (epoch, b.clone()));
                b
            }
        };
        let block = body.body?;
        let has_self = body.locals.first().is_some_and(|l| l.pat == u32::MAX && self.u.prog.syms.str(l.name) == "self");
        let param_tys = self.u.tcx.fn_sig(&self.u.prog, d)
            .map(|sig| sig.params(&self.u.tcx.tys).iter().map(|&pt| self.u.tcx.tys.subst_erasing_regions(pt, &key.1)).collect());
        let arith = self.core_arith(body.def);
        let leaf = self.leaf_of(&body, block, has_self);
        Some(Callee { def: d, gargs: key.1, kind: CalleeKind::Fn(ConstFn { body, block, has_self, param_tys, arith, leaf, noted: std::cell::Cell::new(false) }) })
    }

    /// The operation `body` is (Leaf): its block's only expression, through `unsafe` and plain
    /// blocks, is a built-in binary operator or a call whose operands are the parameters, as
    /// bound by plain patterns, in their order.
    fn leaf_of(&self, body: &Body, block: crate::ast::BlockId, has_self: bool) -> Option<Leaf> {
        let ast = &self.u.prog.files[body.file as usize].ast;
        let mut params = Vec::with_capacity(body.param_pats.len() + 1);
        if has_self { params.push(0); }
        for p in &body.param_pats {
            let crate::ast::Pat::Ident { by_ref: false, sub, .. } = *ast.pat(*p) else { return None };
            if sub.is_some() || body.pat_derefs.contains_key(&p.0) || body.pat_bind_ref.contains_key(&p.0) { return None; }
            params.push(*body.pat_local.get(&p.0)?);
        }
        let mut bl = block;
        let tail = loop {
            let &[Stmt::Expr(false, x)] = ast.list(ast.block(bl).stmts()) else { return None };
            let inner = crate::lit::strip_paren(ast, x);
            if body.coerce(x.0).is_some() || body.coerce(inner.0).is_some() { return None; }
            match ast.expr(inner).kind() {
                ExprKind::Unsafe(next) => bl = next,
                ExprKind::Block(next, label) if label.is_none() => bl = next,
                _ => break inner,
            }
        };
        let is_param = |e: ExprId, i: usize| matches!(ast.expr(e).kind(), ExprKind::Path(_)) && body.coerce(e.0).is_none()
            && matches!(body.res.get(&e.0), Some(&Res::Local(li)) if params.get(i) == Some(&li));
        match ast.expr(tail).kind() {
            ExprKind::Binary(op, x, y) if !matches!(op, BinOp::And | BinOp::Or) && !body.binops.contains_key(&tail.0)
                && params.len() == 2 && is_param(x, 0) && is_param(y, 1) => Some(Leaf::Binary(op, body.ty(x), body.ty(y))),
            ExprKind::Call(f, args) if !body.legacy_args.contains_key(&tail.0) && body.call_derefs(tail.0).is_none() => {
                let TyKind::FnDef(d, gargs, _) = self.kind(body.ty(f)) else { return None };
                // (a constructor's call builds a value: eval_raw)
                if let Some(&Res::Def(c)) = body.res.get(&crate::lit::strip_paren(ast, f).0) {
                    if matches!(self.u.prog.def(c).kind, DefKind::Variant | DefKind::Struct) { return None; }
                }
                let args = ast.list(args);
                // (a mutable reference may borrow caller storage: call_const_fn's `borrows`)
                let operand = |(i, &a): (usize, &ExprId)| is_param(a, i) && !matches!(self.u.tcx.tys.kind(body.ty(a)), TyKind::Ref(true, ..));
                (args.len() == params.len() && args.iter().enumerate().all(operand)).then_some(Leaf::Call(d, gargs, body.ty(tail)))
            }
            _ => None,
        }
    }

    /// A leaf `const fn`'s value on its arguments (Leaf): the checks its frame makes of them,
    /// then its operation.
    fn leaf_call(&mut self, leaf: Leaf, f: &ConstFn, mut args: Vec<Val>, t: TyId) -> Option<Val> {
        let param_tys = f.param_tys.as_ref()?;
        for (i, v) in args.iter().enumerate() {
            let ty = if f.has_self && i == 0 { f.body.locals.first()?.ty } else { *param_tys.get(i)? };
            if v.len() != self.size(ty) as usize { return None; }
        }
        if let Some(pf) = self.u.prog.exec_profile_file(f.body.file) { pf.note(crate::exec_profile::CTFE); }
        let r = match leaf {
            Leaf::Binary(op, xt, yt) => {
                let r = self.binary_of(op, &args[0], xt, &args[1], yt, f.arith);
                args.clear();
                self.spare_args.push(args);
                r
            }
            Leaf::Call(d, gargs, ty) => {
                let saved_flow = self.flow.take();
                self.depth += 1;
                let r = self.call_const_fn(d, gargs, true, args, ty, &mut Env::default(), &[]);
                self.depth -= 1;
                self.flow = saved_flow;
                r
            }
        }?;
        (r.len() == self.size(t) as usize).then_some(r)
    }

    /// A call of a `const fn` over the subset, including by-value and shared receivers. The
    /// call site names `d` with `gargs`; `resolve`: instance dispatch picks the target.
    fn call_const_fn(&mut self, d: crate::program::DefId, gargs: crate::types::TyList, resolve: bool, mut args: Vec<Val>, t: TyId,
        caller: &mut Env, borrows: &[BorrowArg]) -> Option<Val> {
        let epoch = self.u.tcx.collect_epoch.load(std::sync::atomic::Ordering::SeqCst);
        if epoch != self.epoch {
            self.callees.clear();
            self.epoch = epoch;
        }
        let known = self.callees.get(&(d, gargs, resolve)).cloned();
        let (target, target_args) = match &known {
            Some(c) => (c.def, Vec::new()),
            None if resolve => {
                let instance = self.u.tcx.resolve_instance_raw(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, self.u.tcx.tys.list(gargs)).expect("established instance dispatch");
                // (an intrinsic resolves to its own instance kind: the ones the evaluator
                // knows are answered, size_of and align_of among them)
                let (relax_types::instance::InstanceKind::Item(target) | relax_types::instance::InstanceKind::Intrinsic(target)) = instance.def else { return None };
                if self.u.prog.def(target).kind == DefKind::Closure { return None; }
                (target, instance.compact_args(&self.u.tcx))
            }
            None => (d, self.u.tcx.tys.list(gargs).to_vec()),
        };
        if self.depth >= CALL_DEPTH {
            if self.trace { self.reason = Some(format!("const call depth exhausted in {}", self.u.prog.def_path(target))); }
            return None;
        }
        let callee = match known {
            Some(c) => c,
            None => {
                let c = std::rc::Rc::new(self.callee(target, target_args)?);
                self.callees.insert((d, gargs, resolve), c.clone());
                c
            }
        };
        let f = match &callee.kind {
            CalleeKind::Intrinsic(intrinsic) => {
                if !borrows.is_empty() { return None; }
                let r = self.intrinsic(*intrinsic, &callee.gargs, &args, t);
                args.clear();
                self.spare_args.push(args);
                return r;
            }
            CalleeKind::Fn(f) => f,
        };
        let body = &f.body;
        // (the value is made of this body too: the certificate of the evaluation names it)
        if !f.noted.replace(true) {
            crate::jit::cert_note_body(|| crate::jit::FnKey::Inst(callee.def, callee.gargs.clone()));
        }
        if f.has_self && !borrows.is_empty() { return None; }
        if body.param_pats.len() + usize::from(f.has_self) != args.len() {
            return None;
        }
        if let (Some(leaf), true) = (f.leaf, borrows.is_empty()) {
            // (traced, a failure's reason names the body's expression: the body runs for it)
            let traced = self.trace.then(|| args.clone());
            match (self.leaf_call(leaf, f, args, t), traced) {
                (Some(v), _) => return Some(v),
                (None, Some(again)) => args = again,
                (None, None) => return None,
            }
        }
        let mut locals = self.spare_locals.pop().unwrap_or_default();
        locals.resize(body.locals.len(), None);
        let mut env = Env { locals, borrows: Vec::new(), arith: f.arith };
        let mut values = args.drain(..);
        if f.has_self {
            let v = values.next()?;
            if v.len() != self.size(body.locals[0].ty) as usize { return None; }
            env.locals[0] = Some(v);
        }
        let param_tys = f.param_tys.as_ref()?;
        let param_offset = usize::from(f.has_self);
        for (idx, (p, v)) in body.param_pats.iter().zip(values).enumerate() {
            let pty = *param_tys.get(idx + param_offset)?;
            if let Some(a) = borrows.iter().find(|a| a.index == idx) {
                let TyKind::Ref(true, ty, _) = self.kind(pty) else { return None };
                // Array bounds in a signature can still be unevaluated constants.
                let typing = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
                let ty = self.u.tcx.try_normalize_erasing_regions(&self.u.prog, typing, ty).ok()?;
                let actual = self.u.tcx.try_normalize_erasing_regions(&self.u.prog, typing, a.ty).ok()?;
                // Late-bound regions inside an ADT can still differ from the
                // caller's inference regions. They never affect the bytes.
                if !self.u.tcx.tys.eq_mod_regions(ty, actual) || body.pat_bind_ref.contains_key(&p.0) {
                    if self.trace {
                        let name = |ty| crate::typeck::type_name(&self.u.prog, &self.u.tcx, ty);
                        self.reason = Some(format!("{}: incompatible mutable parameter {idx} ({}, {})",
                            self.u.prog.def_path(callee.def), name(ty), name(actual)));
                    }
                    return None;
                }
                let crate::ast::Pat::Ident { by_ref: false, sub, .. } = *self.u.prog.files[body.file as usize].ast.pat(*p) else { return None };
                if sub.get().is_some() { return None; }
                let li = *body.pat_local.get(&p.0)? as usize;
                let bytes = caller.storage(a.local)?;
                if bytes.len() != self.size(ty) as usize {
                    if self.trace { self.reason = Some(format!("{}: mutable argument {idx} has {} bytes, expected {}", self.u.prog.def_path(callee.def), bytes.len(), self.size(ty))); }
                    return None;
                }
                env.borrows.push((li, std::mem::replace(bytes, Val::UNIT)));
                continue;
            }
            if v.len() != self.size(pty) as usize {
                if self.trace { self.reason = Some(format!("{}: argument {idx} has {} bytes, expected {}", self.u.prog.def_path(callee.def), v.len(), self.size(pty))); }
                return None;
            }
            if !self.match_pat(body, &mut env, *p, &Scrutinee::Value(v, pty))? {
                return None;
            }
        }
        if let Some(f) = self.u.prog.exec_profile_file(body.file) { f.note(crate::exec_profile::CTFE); }
        let saved_flow = self.flow.take();
        self.depth += 1;
        let r = self.block(body, &mut env, f.block);
        self.depth -= 1;
        for (a, (_, bytes)) in borrows.iter().zip(env.borrows) {
            *caller.storage(a.local)? = bytes;
        }
        let ret = match (r, self.flow.take()) {
            (Some(v), None) => Some(v),
            (None, Some(Flow::Return(v))) => Some(v),
            _ => None,
        };
        self.flow = saved_flow;
        env.locals.clear();
        self.spare_locals.push(env.locals);
        self.spare_args.push(args);
        let r = ret?;
        if r.len() != self.size(t) as usize {
            return None;
        }
        Some(r)
    }

    /// An intrinsic's value from its generic and value arguments; None: outside the subset.
    fn intrinsic(&mut self, intrinsic: Intrinsic, gargs: &[TyId], args: &[Val], t: TyId) -> Option<Val> {
        match intrinsic {
            Intrinsic::FabsF32 | Intrinsic::FabsF64 if args.len() == 1 => {
                let n = if intrinsic == Intrinsic::FabsF32 { 4 } else { 8 };
                if args[0].len() != n || self.size(t) as usize != n { return None; }
                let mut bits = args[0].clone();
                bits[n - 1] &= 0x7f;
                Some(bits)
            }
            Intrinsic::SliceLen if args.len() == 1 => Some(Val::of(args[0].get(8..16)?)),
            Intrinsic::SlicePtr if args.len() == 1 => Some(Val::of(args[0].get(..8)?)),
            Intrinsic::StrAsBytes if args.len() == 1 && args[0].len() == 16 => Some(args[0].clone()),
            Intrinsic::SliceFromRaw if args.len() == 2 && args[0].len() == 8 && args[1].len() == 8 => {
                Some(Val::wide(rd_u64(&args[0], 0)?, rd_u64(&args[1], 0)?))
            }
            Intrinsic::Zeroed if args.is_empty() => {
                let sz = self.size(t) as usize;
                Some(Val::zeroed(sz))
            }
            Intrinsic::NullMut if args.is_empty() => Some(Val::word(0)),
            Intrinsic::Forget if args.len() == 1 => Some(Val::UNIT),
            Intrinsic::BlackBox if args.len() == 1 => Some(args[0].clone()),
            Intrinsic::Transmute if args.len() == 1 && args[0].len() == self.size(t) as usize => Some(args[0].clone()),
            Intrinsic::OverflowChecks if args.is_empty() => Some(Val::byte(1)),
            Intrinsic::NeedsDrop if args.is_empty() => {
                let ty = *gargs.first()?;
                let nd = self.u.tcx.needs_drop(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), ty);
                Some(Val::byte(nd as u8))
            }
            Intrinsic::IsCopy if args.is_empty() => {
                let ty = *gargs.first()?;
                let c = self.u.is_copy(ty);
                Some(Val::byte(c as u8))
            }
            Intrinsic::IsFreeze if args.is_empty() => {
                let ty = *gargs.first()?;
                let f = self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), ty);
                Some(Val::byte(f as u8))
            }
            Intrinsic::IsPrimitiveScalar if args.is_empty() => {
                let ty = *gargs.first()?;
                let p = matches!(self.kind(ty), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char);
                Some(Val::byte(p as u8))
            }
            Intrinsic::PtrIsNull if args.len() == 1 && args[0].len() >= 8 => {
                Some(Val::byte((rd_u64(&args[0], 0)? == 0) as u8))
            }
            Intrinsic::PtrAdd | Intrinsic::PtrSub | Intrinsic::ArithOffset if args.len() == 2 => {
                let elem = *gargs.first()?;
                let es = self.size(elem) as u64;
                let base = rd_u64(&args[0], 0)?;
                let count = rd_u64(&args[1], 0)?;
                let addr = match intrinsic {
                    Intrinsic::PtrSub => base.wrapping_sub(count.wrapping_mul(es)),
                    Intrinsic::ArithOffset => base.wrapping_add_signed((count as i64).wrapping_mul(es as i64)),
                    _ => base.wrapping_add(count.wrapping_mul(es)),
                };
                Some(Val::word(addr))
            }
            Intrinsic::PtrOffsetFrom if args.len() == 2 => {
                let elem = *gargs.first()?;
                let es = self.size(elem) as i64;
                if es == 0 { return None; }
                let p = rd_u64(&args[0], 0)? as i64;
                let origin = rd_u64(&args[1], 0)? as i64;
                Some(Val::word(((p.wrapping_sub(origin)) / es) as u64))
            }
            Intrinsic::PtrRead if args.len() == 1 => {
                let p = rd_u64(&args[0], 0)?;
                if p == 0 { return None; }
                let n = self.size(t) as usize;
                Some(Val::of(unsafe { std::slice::from_raw_parts(p as *const u8, n) }))
            }
            Intrinsic::DiscriminantValue if args.len() == 1 => {
                let elem = *gargs.first()?;
                let p = rd_u64(&args[0], 0)?;
                if p == 0 { return None; }
                let n = self.size(elem) as usize;
                let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, n) };
                let disc = match self.kind(elem) {
                    TyKind::Adt(ad, _, _) => {
                        let adt = self.u.tcx.adts.get(&ad)?.clone();
                        if !adt.is_enum {
                            0i64
                        } else {
                            let vi = self.enum_variant_index(bytes, elem)?;
                            adt.discriminant_for_variant(&self.u.tcx, &self.u.prog, vi)?.signed_value() as i64
                        }
                    }
                    _ => 0i64,
                };
                Some(Val::word(disc as u64))
            }
            Intrinsic::Ctpop | Intrinsic::Ctlz | Intrinsic::Cttz | Intrinsic::Bswap | Intrinsic::Bitreverse if args.len() == 1 => {
                let ty = *gargs.first()?;
                let (n, _) = self.int_of(ty)?;
                if args[0].len() != n { return None; }
                let mut raw = [0u8; 16];
                raw[..n].copy_from_slice(&args[0]);
                let v = u128::from_le_bytes(raw);
                let bits = (n * 8) as u32;
                match intrinsic {
                    Intrinsic::Ctpop => Some(Val::of(&v.count_ones().to_le_bytes())),
                    Intrinsic::Ctlz => Some(Val::of(&(v.leading_zeros() - (128 - bits)).to_le_bytes())),
                    Intrinsic::Cttz => Some(Val::of(&v.trailing_zeros().min(bits).to_le_bytes())),
                    Intrinsic::Bswap => {
                        let mut out = args[0].clone();
                        out.reverse();
                        Some(out)
                    }
                    _ => {
                        let rev = v.reverse_bits() >> (128 - bits);
                        Some(Val::int(rev as i128, n))
                    }
                }
            }
            Intrinsic::MulHi if args.len() == 2 => {
                let ty = *gargs.first()?;
                let (n, signed) = self.int_of(ty)?;
                if n != 8 || args[0].len() != 8 || args[1].len() != 8 { return None; }
                let a = rd_u64(&args[0], 0)?;
                let b = rd_u64(&args[1], 0)?;
                let hi = if signed {
                    (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64
                } else {
                    (((a as u128) * (b as u128)) >> 64) as u64
                };
                Some(Val::word(hi))
            }
            Intrinsic::SizeOfVal | Intrinsic::AlignOfVal if args.len() == 1 => {
                let ty = *gargs.first()?;
                let align = intrinsic == Intrinsic::AlignOfVal;
                let v: u64 = match self.kind(ty) {
                    TyKind::Slice(et) => {
                        let l = self.layout(et);
                        if align { l.align as u64 }
                        else { rd_u64(&args[0], 8)?.checked_mul(crate::layout::round_up(l.size, l.align) as u64)? }
                    }
                    TyKind::Str => {
                        if align { 1 } else { rd_u64(&args[0], 8)? }
                    }
                    _ if !self.u.lay.is_unsized(&crate::layout::LayoutCx::new(&self.u.prog), &mut self.u.tcx, ty) => {
                        let l = self.layout(ty);
                        if align { l.align as u64 } else { crate::layout::round_up(l.size, l.align) as u64 }
                    }
                    _ => return None,
                };
                Some(Val::word(v))
            }
            Intrinsic::FloatBits if args.len() == 1 && args[0].len() == self.size(t) as usize => Some(args[0].clone()),
            // (a type of 4 GiB or more: its exact size; a SizeOverflow is the JIT path's error)
            Intrinsic::SizeOf if args.is_empty() && self.u.is_too_big(*gargs.first()?) => Some(Val::word(self.u.saturated_size(*gargs.first()?)?)),
            Intrinsic::SizeOf if args.is_empty() => {
                let l = self.layout(*gargs.first()?);
                Some(Val::word(crate::layout::round_up(l.size, l.align) as u64))
            }
            Intrinsic::AlignOf if args.is_empty() => Some(Val::word(self.layout(*gargs.first()?).align as u64)),
            _ => None,
        }
    }
}

fn load_int(v: &[u8], n: usize, signed: bool) -> i128 {
    let mut b = [0u8; 16];
    b[..n.min(v.len())].copy_from_slice(&v[..n.min(v.len())]);
    let raw = u128::from_le_bytes(b);
    if signed && n < 16 && (raw >> (n * 8 - 1)) & 1 == 1 {
        (raw | (u128::MAX << (n * 8))) as i128
    } else {
        raw as i128
    }
}

/// x reduced to n bytes, read back with the signedness (bit operations never overflow)
fn wrap(x: i128, n: usize, signed: bool) -> i128 {
    if n >= 16 {
        return x;
    }
    let bits = (n * 8) as u32;
    let low = x as u128 & ((1u128 << bits) - 1);
    if signed && low >> (bits - 1) & 1 == 1 { (low | u128::MAX << bits) as i128 } else { low as i128 }
}

fn fits(x: i128, n: usize, signed: bool) -> bool {
    if n >= 16 {
        return signed || x >= 0;
    }
    let bits = (n * 8) as u32;
    if signed {
        x >= -(1i128 << (bits - 1)) && x < (1i128 << (bits - 1))
    } else {
        x >= 0 && x < (1i128 << bits)
    }
}
