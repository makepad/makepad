//! MIR syntax: rustc_middle/src/mir/syntax.rs:40,305,692,1178,1358.
//! Every node is `Copy`: what does not fit inline lives in the body's `MirArena` (arena.rs) and is
//! named by a u32 id or a `Run`. Generic arguments are lists interned in `Types`.
use super::*;
use crate::consts::GenericArg;
use crate::program::Sym;
use crate::types::List;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MirPhase {
    Built,
    Analysis(AnalysisPhase),
    Runtime(RuntimePhase),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AnalysisPhase {
    Initial,
    PostCleanup,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuntimePhase {
    Initial,
    PostCleanup,
    Optimized,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutability {
    Not,
    Mut,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variance {
    Covariant,
    Contravariant,
    Invariant,
    Bivariant,
}

/// rustc_middle/src/mir/syntax.rs:1187. Field carries its instantiated type. `Place` (an 8-byte
/// local + projection id pair) lives in `place_table.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlaceElem {
    Deref,
    Field(FieldIdx, TyId),
    Index(Local),
    /// `offset.get(min_length)` is the index; made by `PlaceElem::constant_index`.
    ConstantIndex { offset: ElemPos, min_length: u64, from_end: bool },
    /// `from.get(to)` is the first index; made by `PlaceElem::subslice`.
    Subslice { from: ElemPos, to: u64, from_end: bool },
    Downcast(Option<Sym>, VariantIdx),
    OpaqueCast(TyId),
    Subtype(TyId),
}
const _: () = assert!(std::mem::size_of::<PlaceElem>() == 16);
impl PlaceElem {
    pub fn constant_index(offset: u64, min_length: u64, from_end: bool) -> Self {
        Self::try_constant_index(offset, min_length, from_end).expect("a pattern index is near an end of its sequence")
    }
    /// None for an index no pattern names (see `ElemPos`).
    pub fn try_constant_index(offset: u64, min_length: u64, from_end: bool) -> Option<Self> {
        Some(PlaceElem::ConstantIndex { offset: ElemPos::new(offset, min_length)?, min_length, from_end })
    }
    pub fn subslice(from: u64, to: u64, from_end: bool) -> Self {
        Self::try_subslice(from, to, from_end).expect("a subslice pattern starts near an end of its sequence")
    }
    /// None for a start no pattern names (see `ElemPos`).
    pub fn try_subslice(from: u64, to: u64, from_end: bool) -> Option<Self> {
        Some(PlaceElem::Subslice { from: ElemPos::new(from, to)?, to, from_end })
    }
}

/// An element position in 4 bytes, exact for arrays of any u64 length. A pattern reaches an element
/// by the patterns written before or after it, fewer than 2^31 of them (a source file is below 4 GB),
/// so a position is stored as its distance from the start or, with the top bit set, back from the
/// `end` stored beside it. Each (position, end) has one encoding, so equal elements compare equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ElemPos(u32);
impl ElemPos {
    const FROM_END: u32 = 1 << 31;
    /// None when `pos` is 2^31 or more from both the start and `end`.
    pub fn new(pos: u64, end: u64) -> Option<Self> {
        if pos < Self::FROM_END as u64 {
            return Some(Self(pos as u32));
        }
        let back = end.checked_sub(pos)?;
        (back < Self::FROM_END as u64).then(|| Self(back as u32 | Self::FROM_END))
    }
    /// The position, given the `end` it was made with.
    #[inline]
    pub fn get(self, end: u64) -> u64 {
        if self.0 & Self::FROM_END == 0 { self.0 as u64 } else { end - (self.0 & !Self::FROM_END) as u64 }
    }
}
#[derive(Clone, Copy, Debug)]
pub enum Operand {
    Copy(Place),
    Move(Place),
    Constant(ConstOpId),
    /// rustc_middle/src/mir/syntax.rs:1329: a session flag, not a constant (differs per crate).
    RuntimeChecks(RuntimeChecks),
}
/// rustc_middle/src/mir/syntax.rs:1574.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuntimeChecks {
    UbChecks,
    ContractChecks,
    OverflowChecks,
}
const _: () = assert!(std::mem::size_of::<Operand>() == 12);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstOperand {
    pub span: Span,
    pub user_ty: Option<UserTypeAnnotationIndex>,
    pub const_: Const,
}
/// rustc_middle/src/mir/consts.rs:211-237. Every constant carries its MIR type, including
/// unevaluated/promoted ones, whose regions are renumbered independently of the declaration
/// (or the promoted body's return type).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Const {
    /// A type-system constant (const generic parameter or valtree) used as an operand
    /// (consts.rs:219-221).
    Ty(TyId, crate::consts::Const),
    Val(ConstValue, TyId),
    Unevaluated { def: DefId, args: List<GenericArg>, promoted: Option<PromotedId>, ty: TyId },
}
const _: () = assert!(std::mem::size_of::<Const>() <= 32);
impl Const {
    /// rustc_middle/src/mir/consts.rs:258-273. A valtree's inner type wins over the outer one.
    pub fn ty(&self, tys: &crate::types::Types) -> TyId {
        match *self {
            Const::Ty(ty, ct) => match tys.const_kind(ct) {
                crate::consts::ConstKind::Value(value) => value.ty,
                _ => ty,
            },
            Const::Val(_, ty) | Const::Unevaluated { ty, .. } => ty,
        }
    }
}
/// rustc_middle/src/mir/consts.rs:34; allocation identity preserves provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstValue {
    Scalar(Scalar),
    ZeroSized,
    Slice { alloc: AllocId, meta: u64 },
    Indirect { alloc: AllocId, offset: u64 },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scalar {
    Int(ScalarInt),
    Ptr { provenance: CtfeProvenance, offset: u64 },
}
impl Scalar {
    #[inline]
    pub fn int(bits: u128, size: u8) -> Self { Scalar::Int(ScalarInt::new(bits, size)) }
}
/// An integer of `size` bytes, its bits kept as bytes: a u128 would align every constant to 16.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScalarInt { bits: [u8; 16], pub size: u8 }
impl ScalarInt {
    #[inline]
    pub fn new(bits: u128, size: u8) -> Self { Self { bits: bits.to_ne_bytes(), size } }
    #[inline]
    pub fn bits(self) -> u128 { u128::from_ne_bytes(self.bits) }
}

/// rustc_middle/src/mir/syntax.rs:155,196,246.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BorrowKind {
    Shared,
    Fake(FakeBorrowKind),
    Mut { kind: MutBorrowKind },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeBorrowKind {
    Shallow,
    Deep,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutBorrowKind {
    Default,
    TwoPhaseBorrow,
    ClosureCapture,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawPtrKind {
    Const,
    Mut,
    FakeForPtrMetadata,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerCoercion {
    /// rustc_middle/src/ty/adjustment.rs:14: a fn item to a fn pointer of the given safety.
    ReifyFnPointer(crate::types::Safety),
    UnsafeFnPointer,
    /// adjustment.rs:21: a non-capturing closure to a fn pointer of the given safety.
    ClosureFnPointer(crate::types::Safety),
    MutToConstPointer,
    ArrayToPointer,
    Unsize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoercionSource {
    AsCast,
    Implicit,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastKind {
    PointerExposeProvenance,
    PointerWithExposedProvenance,
    PtrToPtr,
    FnPtrToPtr,
    PointerCoercion(PointerCoercion, CoercionSource),
    IntToInt,
    FloatToInt,
    FloatToFloat,
    IntToFloat,
    Transmute,
}
/// rustc_middle/src/mir/syntax.rs:1358 (1.97.1: no Len/NullaryOp/ShallowInitBox; bounds checks use
/// a constant length or `UnOp::PtrMetadata`, runtime flags are `Operand::RuntimeChecks`).
#[derive(Clone, Copy, Debug)]
pub enum Rvalue {
    Use(Operand),
    Repeat(Operand, RepeatLenId),
    Ref(Region, BorrowKind, Place),
    ThreadLocalRef(DefId),
    RawPtr(RawPtrKind, Place),
    Cast(CastKind, Operand, TyId),
    BinaryOp(BinOp, (Operand, Operand)),
    UnaryOp(UnOp, Operand),
    Discriminant(Place),
    Aggregate(AggregateId, Run<Operand>),
    CopyForDeref(Place),
}
const _: () = assert!(std::mem::size_of::<Rvalue>() <= 28);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Not,
    Neg,
    PtrMetadata,
}
/// rustc_middle/src/mir/syntax.rs:1616. Overflow forms return (T, bool); Cmp returns Ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    AddUnchecked,
    AddWithOverflow,
    Sub,
    SubUnchecked,
    SubWithOverflow,
    Mul,
    MulUnchecked,
    MulWithOverflow,
    Div,
    Rem,
    BitXor,
    BitAnd,
    BitOr,
    Shl,
    ShlUnchecked,
    Shr,
    ShrUnchecked,
    Eq,
    Lt,
    Le,
    Ne,
    Ge,
    Gt,
    Cmp,
    Offset,
}
/// Closure identity is (file, expression); its owning def is Body.source.owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClosureId {
    pub file: u32,
    pub expr: u32,
}
#[derive(Clone, Copy, Debug)]
pub enum AggregateKind {
    Array(TyId),
    Tuple,
    Adt(DefId, VariantIdx, List<GenericArg>, Option<UserTypeAnnotationIndex>, Option<FieldIdx>),
    /// The closure-like aggregates carry their full generic arguments in the layout of
    /// `closure_args` (rustc: GenericArgsRef with the synthetic tail).
    Closure(ClosureId, List<GenericArg>),
    Coroutine(ClosureId, List<GenericArg>),
    CoroutineClosure(ClosureId, List<GenericArg>),
    RawPtr(TyId, Mutability),
}

/// rustc_middle/src/mir/syntax.rs:305,515.
#[derive(Clone, Copy, Debug)]
pub struct Statement {
    pub source_info: SourceInfo,
    pub kind: StatementKind,
}
const _: () = assert!(std::mem::size_of::<Statement>() <= 32);
#[derive(Clone, Copy, Debug)]
pub enum StatementKind {
    Assign(Place, RvalueId),
    FakeRead(FakeReadId),
    SetDiscriminant { place: Place, variant_index: VariantIdx },
    StorageLive(Local),
    StorageDead(Local),
    PlaceMention(Place),
    AscribeUserType(Place, UserProjectionId, Variance),
    Intrinsic(NonDivergingIntrinsic),
    ConstEvalCounter,
    Nop,
    /// rustc_middle/src/mir/syntax.rs:450: marks where `place` would be dropped under the
    /// Edition 2024 temporary rules; a lint-only no-op.
    BackwardIncompatibleDropHint { place: Place, reason: BackwardIncompatibleDropReason },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackwardIncompatibleDropReason {
    Edition2024,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeReadCause {
    ForMatchGuard,
    ForMatchedPlace(Option<ClosureId>),
    ForGuardBinding,
    ForLet(Option<ClosureId>),
    ForIndex,
}
#[derive(Clone, Copy, Debug)]
pub struct FakeRead {
    pub cause: FakeReadCause,
    pub place: Place,
}
#[derive(Clone, Copy, Debug)]
pub enum NonDivergingIntrinsic {
    Assume(Operand),
    CopyNonOverlapping(CopyNonOverlappingId),
}
#[derive(Clone, Copy, Debug)]
pub struct CopyNonOverlapping {
    pub src: Operand,
    pub dst: Operand,
    pub count: Operand,
}

/// rustc_middle/src/mir/syntax.rs:692. Call signatures are derived from func's type by borrowck.
#[derive(Clone, Copy, Debug)]
pub struct Terminator {
    pub source_info: SourceInfo,
    pub kind: TerminatorKind,
}
const _: () = assert!(std::mem::size_of::<Terminator>() <= 32);
#[derive(Clone, Copy, Debug)]
pub enum TerminatorKind {
    Goto {
        target: BasicBlock,
    },
    SwitchInt {
        discr: Operand,
        targets: SwitchId,
    },
    UnwindResume,
    UnwindTerminate(UnwindTerminateReason),
    Return,
    Unreachable,
    Drop(DropId),
    Call(CallId),
    TailCall(TailCallId),
    Assert(AssertId),
    Yield(YieldId),
    CoroutineDrop,
    FalseEdge {
        real_target: BasicBlock,
        imaginary_target: BasicBlock,
    },
    FalseUnwind {
        real_target: BasicBlock,
        unwind: UnwindAction,
    },
    InlineAsm(InlineAsmUnsupported),
}
#[derive(Clone, Copy, Debug)]
pub struct DropTerm {
    pub place: Place,
    pub target: BasicBlock,
    pub unwind: UnwindAction,
    pub replace: bool,
}
#[derive(Clone, Copy, Debug)]
pub struct CallTerm {
    pub func: Operand,
    pub args: Run<Operand>,
    pub destination: Place,
    pub target: Option<BasicBlock>,
    pub unwind: UnwindAction,
    pub call_source: CallSource,
    pub fn_span: Span,
    /// One span per argument, or none.
    pub arg_spans: Run<Span>,
}
#[derive(Clone, Copy, Debug)]
pub struct TailCallTerm {
    pub func: Operand,
    pub args: Run<Operand>,
    pub fn_span: Span,
    pub arg_spans: Run<Span>,
}
#[derive(Clone, Copy, Debug)]
pub struct AssertTerm {
    pub cond: Operand,
    pub expected: bool,
    pub msg: AssertKind,
    pub target: BasicBlock,
    pub unwind: UnwindAction,
}
#[derive(Clone, Copy, Debug)]
pub struct YieldTerm {
    pub value: Operand,
    pub resume: BasicBlock,
    pub resume_arg: Place,
    pub drop: Option<BasicBlock>,
}
/// Parallel runs; unlike rustc_middle/src/mir/syntax.rs:994, otherwise is explicit.
/// The validator checks their lengths and the uniqueness of values.
#[derive(Clone, Copy, Debug)]
pub struct SwitchTargets {
    pub values: Run<u128>,
    pub targets: Run<BasicBlock>,
    pub otherwise: BasicBlock,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindAction {
    Continue,
    Unreachable,
    Terminate(UnwindTerminateReason),
    Cleanup(BasicBlock),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindTerminateReason {
    Abi,
    InCleanup,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallSource {
    OverloadedOperator,
    MatchCmp,
    Misc,
    Use,
    Normal,
}
#[derive(Clone, Copy, Debug)]
pub struct InlineAsmUnsupported;
/// rustc_middle/src/mir/syntax.rs:1055; operands are retained for panic diagnostics and CTFE.
#[derive(Clone, Copy, Debug)]
pub enum AssertKind {
    BoundsCheck { len: Operand, index: Operand },
    Overflow(BinOp, Operand, Operand),
    OverflowNeg(Operand),
    DivisionByZero(Operand),
    RemainderByZero(Operand),
    ResumedAfterReturn(CoroutineKind),
    ResumedAfterPanic(CoroutineKind),
    MisalignedPointerDereference { required: Operand, found: Operand },
    NullPointerDereference,
}
