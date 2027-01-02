//! Hand-built MIR over a real (tiny) program, for the pre-borrowck passes: const checking, qualifs,
//! promotion and CFG simplification. The MIR builder (S3) is not needed: bodies are written block by
//! block, naming the program's items (consts, const fns, statics, types with and without `Drop`).
use crate::mir::build::pattern::tests::{named, program};
use crate::mir::place_table::fixture;
use crate::mir::*;
use crate::program::{DefId, Program};
use crate::tcx::{Tcx, TypingEnv};
use crate::types::{List, TyKind};

/// Items every fixture program has.
pub(crate) const PRELUDE: &str = r#"
#[lang = "sized"] pub trait Sized {}
#[lang = "sync"] pub unsafe auto trait Sync {}
#[lang = "drop"] pub trait Drop { fn drop(&mut self); }
#[lang = "unsafe_cell"] pub struct UnsafeCell<T>(T);
pub struct D; impl Drop for D { fn drop(&mut self) {} }
pub struct Pair(D, u8);
pub struct Cell(UnsafeCell<u8>);
pub union U { a: u8, b: D }
pub const C: u8 = 1;
pub const CELL: Cell = Cell(UnsafeCell(1));
pub const fn cf() -> u8 { 1 }
pub fn nf() -> u8 { 1 }
#[rustc_promotable] pub const fn promotable() -> u8 { 2 }
pub trait Tr { fn m(&self) -> u8; }
impl Tr for u8 { fn m(&self) -> u8 { 1 } }
pub static S: u8 = 1;
pub static mut SM: u8 = 1;
pub const fn kf() {}
pub const K: u8 = 0;
"#;

pub(crate) struct Fx {
    pub prog: Program,
    pub tcx: Tcx,
    pub env: TypingEnv,
}

impl Fx {
    pub fn new(extra: &str) -> Fx {
        let (prog, tcx) = program(&format!("{extra}\n{PRELUDE}"));
        let env = TypingEnv::fully_monomorphized(&prog);
        Fx { prog, tcx, env }
    }
    pub fn def(&self, name: &str) -> DefId {
        named(&self.prog, name)
    }
    pub fn adt(&self, name: &str) -> TyId {
        let d = self.def(name);
        self.tcx.tys.intern(TyKind::Adt(d, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY))
    }
    pub fn fn_ty(&self, name: &str) -> TyId {
        let d = self.def(name);
        self.tcx.tys.intern(TyKind::FnDef(d, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY))
    }
    pub fn u8(&self) -> TyId {
        self.tcx.tys.prim(crate::program::Prim::U8)
    }
    pub fn ref_ty(&self, mutable: bool, ty: TyId) -> TyId {
        self.tcx.tys.intern(TyKind::Ref(mutable, ty, crate::types::RegionId::ERASED))
    }
    pub fn array(&self, elem: TyId, n: u64) -> TyId {
        self.tcx.tys.intern(TyKind::Array(elem, self.tcx.tys.const_usize(n)))
    }
}

pub(crate) fn decl(ty: TyId, kind: LocalKind) -> LocalDecl {
    LocalDecl { ty, mutability: Mutability::Mut, user_ty: Vec::new(), source_info: SourceInfo::default(), kind, local_info: LocalInfo::Boring }
}

pub(crate) fn local(i: u32) -> Place {
    Place::local(Local(i))
}
pub(crate) fn copy(i: u32) -> Operand {
    Operand::Copy(local(i))
}
pub(crate) fn mv(i: u32) -> Operand {
    Operand::Move(local(i))
}
pub(crate) fn int(ty: TyId, bits: u128) -> Operand {
    konst(Const::Val(ConstValue::Scalar(Scalar::int(bits, 1)), ty))
}
pub(crate) fn konst(c: Const) -> Operand {
    fixture::with(|a| a.constant(ConstOperand { span: Span::default(), user_ty: None, const_: c }))
}
pub(crate) fn item_const(def: DefId, ty: TyId) -> Operand {
    konst(Const::Unevaluated { def, args: List::EMPTY, promoted: None, ty })
}
pub(crate) fn zst(ty: TyId) -> Operand {
    konst(Const::Val(ConstValue::ZeroSized, ty))
}

pub(crate) fn assign_kind(place: Place, rvalue: Rvalue) -> StatementKind {
    fixture::with(|a| a.assign(place, rvalue))
}
pub(crate) fn assign(place: Place, rvalue: Rvalue) -> Statement {
    stmt(assign_kind(place, rvalue))
}
pub(crate) fn fake_read(cause: FakeReadCause, place: Place) -> StatementKind {
    fixture::with(|a| a.fake_read(cause, place))
}
pub(crate) fn stmt(kind: StatementKind) -> Statement {
    Statement { source_info: SourceInfo::default(), kind }
}
pub(crate) fn term(kind: TerminatorKind) -> Terminator {
    Terminator { source_info: SourceInfo::default(), kind }
}
pub(crate) fn block(statements: Vec<Statement>, kind: TerminatorKind) -> BasicBlockData {
    BasicBlockData { statements, terminator: Some(term(kind)), is_cleanup: false }
}
pub(crate) fn cleanup_block(statements: Vec<Statement>, kind: TerminatorKind) -> BasicBlockData {
    BasicBlockData { statements, terminator: Some(term(kind)), is_cleanup: true }
}
pub(crate) fn call(func: Operand, args: Vec<Operand>, dest: Place, target: u32) -> TerminatorKind {
    let arg_spans = vec![Span::default(); args.len()];
    call_to(func, args, dest, Some(BasicBlock(target)), UnwindAction::Continue, CallSource::Normal, Span::default(), arg_spans)
}
pub(crate) fn call_to(func: Operand, args: Vec<Operand>, destination: Place, target: Option<BasicBlock>, unwind: UnwindAction, call_source: CallSource, fn_span: Span, arg_spans: Vec<Span>) -> TerminatorKind {
    fixture::with(|a| {
        let (args, arg_spans) = (a.operands(args), a.spans(arg_spans));
        a.call(CallTerm { func, args, destination, target, unwind, call_source, fn_span, arg_spans })
    })
}
pub(crate) fn drop_(place: Place, target: u32) -> TerminatorKind {
    drop_to(place, BasicBlock(target), UnwindAction::Continue, false)
}
pub(crate) fn drop_to(place: Place, target: BasicBlock, unwind: UnwindAction, replace: bool) -> TerminatorKind {
    fixture::with(|a| a.drop_term(DropTerm { place, target, unwind, replace }))
}
pub(crate) fn assert_to(term: AssertTerm) -> TerminatorKind {
    fixture::with(|a| a.assert(term))
}
pub(crate) fn yield_to(value: Operand, resume: BasicBlock, resume_arg: Place, drop: Option<BasicBlock>) -> TerminatorKind {
    fixture::with(|a| a.yield_term(YieldTerm { value, resume, resume_arg, drop }))
}
pub(crate) fn switch_to(discr: Operand, values: impl IntoIterator<Item = u128>, targets: impl IntoIterator<Item = BasicBlock>, otherwise: BasicBlock) -> TerminatorKind {
    fixture::with(|a| a.switch_int(discr, values, targets, otherwise))
}
pub(crate) fn aggregate(kind: AggregateKind, ops: Vec<Operand>) -> Rvalue {
    fixture::with(|a| a.aggregate(kind, ops))
}
pub(crate) fn aggregate_adt(fx: &Fx, name: &str, ops: Vec<Operand>) -> Rvalue {
    aggregate(AggregateKind::Adt(fx.def(name), VariantIdx(0), List::EMPTY, None, None), ops)
}
pub(crate) fn borrow(kind: BorrowKind, place: Place) -> Rvalue {
    Rvalue::Ref(Region::ERASED, kind, place)
}

/// A body of kind `kind` owned by `owner`: `_0` has type `ret`, the next `args` locals are arguments,
/// the rest `locals` are temporaries.
pub(crate) fn body(owner: DefId, kind: crate::mir::BodyKind, ret: TyId, args: &[TyId], locals: &[TyId], blocks: Vec<BasicBlockData>) -> Body {
    let mut local_decls = LocalDecls::with_capacity(1 + args.len() + locals.len());
    local_decls.push(decl(ret, LocalKind::Return));
    local_decls.extend(args.iter().map(|&ty| decl(ty, LocalKind::Arg)));
    local_decls.extend(locals.iter().map(|&ty| decl(ty, LocalKind::Temp)));
    Body {
        phase: MirPhase::Built,
        source: MirSource { owner, kind },
        basic_blocks: blocks,
        local_decls,
        source_scopes: vec![SourceScopeData { span: Span::default(), parent_scope: None }],
        span: Span::default(),
        user_type_annotations: Vec::new(),
        upvars: Vec::new(),
        allocs: AllocMap::default(),
        var_debug_info: Vec::new(),
        arg_count: args.len() as u32,
        spread_arg: None,
        promoted: Vec::new(),
        coroutine: None, arena: crate::mir::place_table::fixture::arena(),
    }
}
