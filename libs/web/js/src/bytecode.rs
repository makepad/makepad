//! The stack bytecode the compiler emits and the VM runs.

use crate::atom::Atom;
use crate::value::{FuncId, StrId};

/// One instruction of the stack VM. A compact enum (`size_of::<Op>() <= 8`)
/// rather than packed bytes: compiling, patching jumps and running it under
/// the Relax JIT all stay simple.
///
/// Stack effects are written `[before] -> [after]`, top of stack last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    InitUpvalue(u16),
    ImportMeta,
    /// `import(spec)`; true: `import(spec, options)`, the options on top.
    /// Bit 0: has options argument; bit 1: deferred phase (`import.defer()`).
    DynamicImport(u8),
    // Stack and constants.
    /// Pushes constant pool entry `n`.
    PushConst(u32),
    /// `[str] -> [bigint]`: a long decimal literal, converted under fuel.
    BigIntFromStr,
    NewRegExp(u32),
    PushI32(i32),
    PushUndefined,
    PushNull,
    PushTrue,
    PushFalse,
    PushHole,
    PushThis,
    PushThisRaw,
    CheckThis,
    PushNewTarget,
    /// Pushes the running function object (a named function expression's own
    /// name).
    PushClosure,
    Pop,
    Dup,
    /// `[a b] -> [a b a b]`
    Dup2,
    Swap,
    Nop,

    // Locals, upvalues and globals. Every `Set*` leaves the value on the stack.
    GetLocal(u16),
    SetLocal(u16),
    /// As `GetLocal`, throwing a ReferenceError inside the temporal dead zone.
    GetLocalCheckTdz(u16),
    SetLocalCheckTdz(u16),
    GetUpvalue(u16),
    GetUpvalueRaw(u16),
    SetUpvalue(u16),
    /// Closes every open upvalue at local slot `n` or above.
    CloseUpvalue(u16),
    GetGlobal(Atom),
    SetGlobal(Atom),
    GetGlobalIC(u16),
    SetGlobalIC(u16),
    /// `[] -> [bool]`: checks whether a strict-mode global assignment target is
    /// currently resolvable, before the right-hand side executes.
    ResolveGlobal(Atom),
    /// `[bool value] -> [value]`: writes a pre-resolved strict global target,
    /// throwing `ReferenceError` if the target was unresolvable before RHS.
    SetGlobalResolved(Atom),
    DeleteGlobal(Atom),
    TypeofGlobal(Atom),
    /// Declares a script-level `let`/`const`/`class` binding, uninitialised.
    DeclareGlobal(Atom, bool),
    /// Declares a script-level `var`: a property of the global object.
    DeclareGlobalVar(Atom, bool),
    /// Annex B.3.3.2: the script-level `var` of a block function. Declares
    /// nothing when a global lexical binding already has the name.
    DeclareGlobalAnnexB(Atom),
    /// `[v] -> [v]`: the Annex B copy of a block function to that `var`.
    StoreAnnexBGlobal(Atom),
    /// Initialises a binding made by `DeclareGlobal`.
    InitGlobal(Atom),
    /// Pushes the `arguments` object of the running call.
    BuildArguments(bool),

    // Objects and arrays.
    NewObject,
    SetPrototype,
    /// `[v0 .. vn-1] -> [array]`; a hole value makes a sparse slot.
    NewArray(u32),
    /// `[obj] -> [value]`
    GetProp(Atom),
    /// `[obj] -> [value]` (inline-cached)
    GetPropIC(u16),
    /// `[obj] -> [callee obj]` (inline-cached method load)
    GetMethodIC(u16),
    /// `[obj value] -> [value]`
    SetProp(Atom),
    /// `[obj value] -> [value]` (inline-cached)
    SetPropIC(u16),
    DeleteProp(Atom),
    /// `[obj key] -> [value]`
    GetElem,
    /// `[obj key value] -> [value]`
    SetElem,
    DeleteElem,
    /// `[obj value] -> [obj]`: an own data property with the given flags.
    DefineProp(Atom, u8),
    /// `[obj value] -> [obj]` (inline-cached own data property definition).
    DefinePropIC(u16, u8),
    /// `[obj fn] -> [obj]`
    DefineGetter(Atom),
    DefineSetter(Atom),
    /// `[target fn] -> [target]`: a class member; kind 0 method, 1 getter,
    /// 2 setter. Not enumerable, and `fn`'s home object becomes `target`.
    DefineMethod(Atom, u8),
    /// `[] -> [value]`: a property of the home object's prototype, read with
    /// the running `this`.
    GetSuperProp(Atom),
    /// `[superclass? ctor] -> [ctor prototype]`
    MakeClass(Atom, bool),
    /// `[target_val decorator name init_arr] -> [new_target_val]`
    ApplyDecorator(u8),
    /// `[this init_arr] -> []`: calls each initializer function with `this`.
    RunDecorInitializers,

    // Operators.
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Neg,
    /// Unary plus: `ToNumber`.
    Pos,
    Inc,
    Dec,
    BitNot,
    /// `ToNumeric` of the top of the stack: the old value of a postfix
    /// `x++`, which may be a BigInt.
    ToNumeric,
    Not,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Eq,
    StrictEq,
    Neq,
    StrictNeq,
    Lt,
    Le,
    Gt,
    Ge,
    Typeof,
    Instanceof,
    In,

    // Control flow and exceptions. Conditional jumps pop their operand.
    Jump(u32),
    JumpIfFalse(u32),
    JumpIfNullish(u32),
    JumpIfNotNullish(u32),
    JumpIfTrue(u32),
    /// Enters a protected region whose handler starts at the given pc; the
    /// handler finds the thrown value on the stack.
    PushCatch(u32),
    PushFinally(u32),
    PopTry,
    Throw,
    ThrowInvalidLhs,
    /// Throws the TypeError of an assignment to a constant.
    ThrowConstAssign(Atom),

    // Calls and closures.
    MakeClosure(FuncId),
    /// `[callee this a0 .. an-1] -> [result]`
    Call(u16),
    TailCall(u16),
    /// `[callee <unused> a0 .. an-1] -> [object]`
    Construct(u16),
    /// `[a0 .. an-1] -> [this]`: calls the parent constructor and binds `this`.
    NewPrivateKey(Atom),
    DefinePrivate,
    DefinePrivateAccessor(u8),
    GetPrivate,
    SetPrivate,
    HasPrivate,
    DefineField(bool),
    SetHome,
    AttachFieldInit,
    GetSuperCtor,
    BindThisLocal(u16),
    BindThisUpvalue(u16),
    InitInstanceFields,
    SuperCall(u16),
    /// `SuperCall` with the running call's own arguments (an implicit derived
    /// constructor).
    SuperCallForward,
    Return,
    /// `[object] -> [keys]`: the enumerable string keys `for-in` visits.
    ForInInit,
    DirectEval(u16, u16),
    DirectEvalSpread(u16),
    TailDirectEval(u16, u16),
    TailDirectEvalSpread(u16),
    InitEvalEnv(u16),
    DeclareEvalVar(Atom),
    StoreAnnexBEvalVar(Atom),
    DeclareEvalGlobalVar(Atom, bool),
    GetDynamic(u16),
    SetDynamic(u16),
    TypeofDynamic(u16),
    DeleteDynamic(u16),
    IteratorRest,
    CheckDefined,
    PushKey(Atom),
    JumpIfNotUndefined(u32),
    RestArgs(u16),
    CallSpread,
    TailCallSpread,
    SuperCallSpread,
    ConstructSpread,
    CopyDataProps(u16),
    ArrayPush,
    ArrayPushHole,
    ArraySpread,
    TaggedTemplate(u32),
    ToString,
    ToPropertyKey,
    DefineComputedProp(u8),
    DefineComputedMethod(u8),
    /// `[] -> [proto|null]`: evaluates `GetSuperBase()` before `ToPropertyKey`.
    GetSuperBase,
    /// `[this key base] -> [value]` (or `[this key' base value]` when `keep`).
    GetSuperElem(bool),
    SetSuperProp(Atom),
    /// `[this key base value] -> [value]`
    SetSuperElem,
    DeleteSuper,
    SuspendStart,
    Yield,
    YieldDelegate,
    Await,
    GetAsyncIterator,
    CheckIteratorObject,
    MissingDelegateThrow,
    GetIterator,
    IteratorNext,
    IteratorClose(bool),
    /// `[keys index] -> [key]`, or jumps to the given pc when done.
    ForInNext(u32),
    /// `[obj key] -> [obj key']`: `ToPropertyKey(key)` once, after checking
    /// that `obj` is not null or undefined (`o[k] += v`, `o[k]++`).
    ToElemKey,
    /// `[value] -> [object]`: `ToObject` (the object of a `with` statement).
    ToObject,
    /// `[] -> [callee this]`: a call of a name that may resolve on a `with`
    /// object, which is then the call's `this`.
    GetDynamicCall(u16),
    /// `[] -> [env|undefined]`: resolves a name once against the `with`
    /// objects and `eval` variable environments in scope; `undefined` when
    /// none of them binds it, which leaves the static binding.
    ResolveWith(u16),
    /// `[env] -> [env value]`
    GetResolved(u16),
    /// `[env value] -> [value]`
    SetResolved(u16),

    // `using`: the operand is the local slot of the resource list.
    /// Makes an empty resource list.
    UsingInit(u16),
    /// Records the value on top of the stack as a resource (`true`: of an
    /// `await using`); the value stays.
    UsingAdd(u16, bool),
    /// Disposes the last resource and pushes its result and a tag: 0 when
    /// none was left, 1 to go on, 2 to await the result first.
    DisposeNext(u16),
    /// Pops what a disposal threw into the pending completion held in the
    /// two slots (kind, value).
    DisposeMerge(u16, u16),

    /// Fuel and garbage collection safepoint: on every loop back-edge and in
    /// every function prologue.
    CheckFuel,

    // Superinstructions (Slice 4): fused hot bytecode sequences (`size_of::<Op>() <= 8`).
    /// `[v] -> []`: `SetLocal(s); Pop`
    SetLocalPop(u16),
    /// `[] -> []`: `local[s] = ToNumeric(local[s]) + 1` (in-place, stack untouched)
    IncLocal(u16),
    /// `[] -> []`: `local[s] = ToNumeric(local[s]) - 1` (in-place, stack untouched)
    DecLocal(u16),
    /// `[] -> [local[a] local[b]]`: `GetLocal(a); GetLocal(b)`
    GetLocal2(u16, u16),
    /// `[a] -> [a + k]`: `PushI32(k); Add`
    AddI32(i32),
    /// `[a] -> [a - k]`: `PushI32(k); Sub`
    SubI32(i32),
    /// `[a] -> [a + local[s]]`: `GetLocal(s); Add`
    AddLocal(u16),
    /// `[a] -> [a - local[s]]`: `GetLocal(s); Sub`
    SubLocal(u16),
    /// `[old_lhs rhs] -> []`: `local[s] = old_lhs + rhs` (`Add; SetLocal(s); Pop`)
    AddLocalPop(u16),
    /// `[] -> [local[s].prop]`: `GetLocal(s); GetPropIC(ic)`
    GetLocalPropIC(u16, u16),
    /// `[] -> [local[arr][local[idx]]]`: `GetLocal(arr); GetLocal(idx); GetElem`
    GetLocalElem(u16, u16),
    /// `[a b] -> []`: `Lt; JumpIfFalse(target)`
    LtJumpIfFalse(u32),
    /// `[a b] -> []`: `Le; JumpIfFalse(target)`
    LeJumpIfFalse(u32),
    /// `[a b] -> []`: `Gt; JumpIfFalse(target)`
    GtJumpIfFalse(u32),
    /// `[a b] -> []`: `Ge; JumpIfFalse(target)`
    GeJumpIfFalse(u32),
    /// `[a b] -> []`: `StrictEq; JumpIfFalse(target)`
    StrictEqJumpIfFalse(u32),
    /// `[a b] -> []`: `StrictNeq; JumpIfFalse(target)`
    StrictNeqJumpIfFalse(u32),
    /// Backward loop jump with inline fuel decrement & GC safepoint check.
    JumpBack(u32),
}

impl Op {
    /// Property or binding name that must survive with the bytecode.
    pub const fn atom(self) -> Option<Atom> {
        match self {
            Self::NewPrivateKey(a) | Self::PushKey(a) | Self::SetSuperProp(a) | Self::DeclareEvalVar(a) | Self::StoreAnnexBEvalVar(a) | Self::DeclareEvalGlobalVar(a, _) | Self::GetGlobal(a) | Self::SetGlobal(a) | Self::ResolveGlobal(a) | Self::SetGlobalResolved(a) | Self::DeleteGlobal(a) | Self::TypeofGlobal(a)
            | Self::DeclareGlobal(a, _) | Self::DeclareGlobalVar(a, _) | Self::DeclareGlobalAnnexB(a) | Self::StoreAnnexBGlobal(a) | Self::InitGlobal(a) | Self::GetProp(a)
            | Self::SetProp(a) | Self::DeleteProp(a) | Self::DefineProp(a, _) | Self::DefineGetter(a)
            | Self::DefineSetter(a) | Self::DefineMethod(a, _) | Self::GetSuperProp(a) | Self::MakeClass(a, _)
            | Self::ThrowConstAssign(a) => Some(a),
            Self::InitUpvalue(_) | Self::ImportMeta | Self::DynamicImport(_) | Self::CheckDefined | Self::IteratorRest | Self::JumpIfNotUndefined(_) | Self::RestArgs(_) | Self::CallSpread | Self::ConstructSpread | Self::SuperCallSpread | Self::CopyDataProps(_)
            | Self::ArrayPush | Self::ArrayPushHole | Self::ArraySpread | Self::TaggedTemplate(_) | Self::ToString | Self::ToPropertyKey | Self::DefineComputedProp(_) | Self::DefineComputedMethod(_) | Self::GetSuperBase | Self::GetSuperElem(_)
            | Self::SetSuperElem | Self::DeleteSuper | Self::DirectEval(_, _) | Self::DirectEvalSpread(_) | Self::InitEvalEnv(_) | Self::GetDynamic(_)
            | Self::SetDynamic(_) | Self::TypeofDynamic(_) | Self::DeleteDynamic(_) | Self::NewRegExp(_) | Self::PushConst(_) | Self::BigIntFromStr | Self::PushI32(_) | Self::PushUndefined | Self::PushNull | Self::PushTrue
            | Self::PushFalse | Self::PushHole | Self::PushThis | Self::PushThisRaw | Self::CheckThis
            | Self::PushNewTarget | Self::PushClosure | Self::Pop | Self::Dup | Self::Dup2 | Self::Swap
            | Self::Nop | Self::GetLocal(_) | Self::SetLocal(_) | Self::GetLocalCheckTdz(_)
            | Self::SetLocalCheckTdz(_) | Self::GetUpvalue(_) | Self::GetUpvalueRaw(_) | Self::SetUpvalue(_)
            | Self::CloseUpvalue(_) | Self::BuildArguments(_) | Self::NewObject | Self::SetPrototype
            | Self::NewArray(_) | Self::GetElem | Self::SetElem | Self::DeleteElem | Self::Add | Self::Sub
            | Self::Mul | Self::Div | Self::Rem | Self::Pow | Self::Neg | Self::Pos | Self::ToNumeric | Self::Inc | Self::Dec
            | Self::BitNot | Self::Not | Self::BitAnd | Self::BitOr | Self::BitXor | Self::Shl | Self::Shr
            | Self::UShr | Self::Eq | Self::StrictEq | Self::Neq | Self::StrictNeq | Self::Lt | Self::Le
            | Self::Gt | Self::Ge | Self::Typeof | Self::Instanceof | Self::In | Self::Jump(_)
            | Self::JumpIfNullish(_) | Self::JumpIfNotNullish(_) | Self::JumpIfFalse(_) | Self::JumpIfTrue(_) | Self::PushCatch(_) | Self::PushFinally(_)
            | Self::PopTry | Self::Throw | Self::ThrowInvalidLhs | Self::MakeClosure(_) | Self::Call(_) | Self::Construct(_)
            | Self::DefinePrivate | Self::DefinePrivateAccessor(_) | Self::GetPrivate | Self::SetPrivate | Self::HasPrivate | Self::DefineField(_) | Self::SetHome | Self::AttachFieldInit | Self::GetSuperCtor | Self::BindThisLocal(_) | Self::BindThisUpvalue(_) | Self::InitInstanceFields | Self::SuperCall(_) | Self::SuperCallForward | Self::Return | Self::ForInInit | Self::ForInNext(_)
            | Self::CheckFuel | Self::SuspendStart | Self::Yield | Self::YieldDelegate | Self::Await | Self::GetAsyncIterator | Self::CheckIteratorObject | Self::MissingDelegateThrow | Self::GetIterator | Self::IteratorNext | Self::IteratorClose(_)
            | Self::ToElemKey | Self::ToObject | Self::GetDynamicCall(_) | Self::ResolveWith(_) | Self::GetResolved(_)
            | Self::SetResolved(_) | Self::UsingInit(_) | Self::UsingAdd(..) | Self::DisposeNext(_)
            | Self::DisposeMerge(..)
            | Self::ApplyDecorator(_)
            | Self::RunDecorInitializers
            | Self::TailCall(_) | Self::TailCallSpread | Self::TailDirectEval(_, _) | Self::TailDirectEvalSpread(_)
            | Self::GetPropIC(_) | Self::SetPropIC(_) | Self::GetMethodIC(_)
            | Self::GetGlobalIC(_) | Self::SetGlobalIC(_) | Self::DefinePropIC(_, _)
            | Self::SetLocalPop(_) | Self::IncLocal(_) | Self::DecLocal(_)
            | Self::GetLocal2(_, _) | Self::AddI32(_) | Self::SubI32(_)
            | Self::AddLocal(_) | Self::SubLocal(_) | Self::AddLocalPop(_)
            | Self::GetLocalPropIC(_, _) | Self::GetLocalElem(_, _)
            | Self::LtJumpIfFalse(_) | Self::LeJumpIfFalse(_)
            | Self::GtJumpIfFalse(_) | Self::GeJumpIfFalse(_)
            | Self::StrictEqJumpIfFalse(_) | Self::StrictNeqJumpIfFalse(_)
            | Self::JumpBack(_) => None,
        }
    }
}

const _: () = assert!(std::mem::size_of::<Op>() <= 8);

#[derive(Clone, Debug)]
pub enum ConstEntry {
    RegExp(std::rc::Rc<crate::regexp::CompiledRegExp>),
    Num(f64),
    Str(StrId),
    BigInt(crate::value::BigIntId),
}

/// A function's source text: bytes `start..end` of a string shared by every
/// function compiled from the same source.
#[derive(Clone, Copy, Debug)]
pub struct FnSourceRef {
    pub text: StrId,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpvalueDesc {
    /// Captures a local of the enclosing function (else one of its upvalues).
    pub is_local: bool,
    pub index: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuncKind {
    /// The top-level code of a script.
    Script,
    Module,
    Normal,
    Arrow,
    /// A method, getter or setter: callable, never a constructor.
    Method,
    ClassConstructor,
    DerivedConstructor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingKind {
    Param,
    Var,
    Let,
    Const,
    /// A function declaration: assignable, initialised at block entry.
    Function,
    /// A named function expression's own name: writes are ignored.
    FuncName,
    /// A compiler temporary; never found by name.
    Temp,
}

impl BindingKind {
    /// Has a temporal dead zone.
    pub fn is_lexical(self) -> bool {
        matches!(self, BindingKind::Let | BindingKind::Const)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalBinding {
    pub name: Atom,
    pub kind: BindingKind,
    pub is_local: bool,
    pub index: u16,
    pub env_depth: u16,
    /// Bound by a simple `catch (e)` clause with no enclosing lexical conflict
    /// in the same variable scope (Annex B §B.3.4).
    pub is_simple_catch: bool,
}

/// An object environment a dynamic name lookup visits: a sloppy function's
/// eval variable environment, or the object of a `with` statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicEnv {
    pub desc: UpvalueDesc,
    pub is_with: bool,
}

#[derive(Clone, Debug)]
pub struct DirectEvalSite {
    pub module_id: Option<crate::module::ModuleId>,
    pub class_initializer: bool,
    pub allow_super_call: bool,
    pub bindings: Vec<EvalBinding>,
    pub envs: Vec<DynamicEnv>,
    pub has_own_eval_env: bool,
    /// Index in `envs` of the eval variable environment of the calling
    /// function, where the evaluated code's `var`s go.
    pub own_eval_env_index: Option<u16>,
    pub in_function: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarFallback {
    Global,
    Local { slot: u16, kind: BindingKind },
    Upvalue { index: u16, kind: BindingKind },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicVar {
    pub name: Atom,
    pub envs: Vec<DynamicEnv>,
    pub fallback: VarFallback,
}

/// A compiled function. Hot fields live inline (`<= 128` bytes); what only
/// cold paths read sits behind `cold`, absent when all of it is empty.
pub struct FunctionBytecode {
    pub ops: Box<[Op]>,
    /// Property/global names indexed by `*IC(u16)` instructions.
    pub ic_atoms: Box<[Atom]>,
    /// Precomputed deduplicated dynamic atoms referenced by this function
    /// (excluding predefined & inline-index atoms), for O(unique atoms) GC marking.
    pub gc_atoms: Box<[Atom]>,
    pub consts: Box<[ConstEntry]>,
    pub upvalue_descs: Box<[UpvalueDesc]>,
    /// Functions this one instantiates with `MakeClosure`.
    pub children: Box<[FuncId]>,
    pub cold: Option<Box<ColdFuncMeta>>,
    pub name: Atom,
    /// The name as a string value: a closure's `name` property.
    pub name_str: StrId,
    pub source_name: StrId,
    pub formal_length: u16,
    pub param_count: u16,
    pub local_count: u16,
    pub kind: FuncKind,
    /// `FN_*` bits.
    pub flags: u8,
}

const _: () = assert!(std::mem::size_of::<FunctionBytecode>() <= 128);

pub const FN_GENERATOR: u8 = 1 << 0;
pub const FN_ASYNC: u8 = 1 << 1;
pub const FN_STRICT: u8 = 1 << 2;
pub const FN_ARROW: u8 = 1 << 3;
/// The call keeps its actual argument list (for `arguments` and the
/// implicit derived constructor).
pub const FN_USES_ARGUMENTS: u8 = 1 << 4;
/// A script compiled by direct or indirect `eval`.
pub const FN_EVAL: u8 = 1 << 5;

/// In a `ColdFuncMeta::callee_spans` end: the span indexes `callee_pool`
/// rather than the source text `callee_src`.
pub const CALLEE_IN_POOL: u32 = 1 << 31;

/// What a function needs only off the dispatch loop: its source text and
/// line table, call-site names for errors, and the rarer `RareFuncMeta`.
#[derive(Default)]
pub struct ColdFuncMeta {
    /// What `Function.prototype.toString` returns.
    pub source: Option<FnSourceRef>,
    pub line_table: Box<[(u32, u32)]>,
    /// `(pc, start, end)` of the callee text of each named call instruction,
    /// ascending by its index in `ops`: what a "not a function" error names.
    /// Bytes of `callee_src`, or of `callee_pool` when `end` has
    /// `CALLEE_IN_POOL`.
    pub callee_spans: Box<[(u32, u32, u32)]>,
    /// The source text the callee spans index: the callee as written.
    pub callee_src: Option<StrId>,
    /// Callee names that differ from their source text (`'a'.f` names
    /// `"a".f`), back to back.
    pub callee_pool: Box<str>,
    pub module_id: Option<crate::module::ModuleId>,
    pub rare: Option<Box<RareFuncMeta>>,
    /// A stub's deferred body (`lazy.rs`); `None` once compiled.
    pub lazy: Option<Box<crate::lazy::LazyBody>>,
}

/// Metadata few functions have: templates, eval, `with`, mapped
/// `arguments`, strict islands and derived constructors.
#[derive(Default)]
pub struct RareFuncMeta {
    pub this_slot: Option<u16>,
    pub template_sites: Box<[(Vec<Option<StrId>>, Vec<StrId>)]>,
    pub eval_sites: Box<[DirectEvalSite]>,
    pub dynamic_vars: Box<[DynamicVar]>,
    /// Parameter indices a sloppy mapped `arguments` object aliases.
    pub mapped_params: Box<[u16]>,
    /// Bytecode PC ranges `[lo, hi)` that execute in strict mode inside a
    /// sloppy enclosing function (e.g. class heritage and computed keys).
    pub strict_ranges: Box<[(u32, u32)]>,
    /// The upvalue holding the variable environment `DeclareEvalVar` fills.
    pub eval_var_env_upvalue: u16,
}

impl RareFuncMeta {
    fn is_empty(&self) -> bool {
        self.this_slot.is_none()
            && self.template_sites.is_empty()
            && self.eval_sites.is_empty()
            && self.dynamic_vars.is_empty()
            && self.mapped_params.is_empty()
            && self.strict_ranges.is_empty()
            && self.eval_var_env_upvalue == 0
    }

    fn bytes(&self) -> usize {
        use std::mem::size_of_val;
        std::mem::size_of::<Self>()
            + size_of_val(&*self.template_sites)
            + self.template_sites.iter().map(|(c, r)| size_of_val(&c[..]) + size_of_val(&r[..])).sum::<usize>()
            + size_of_val(&*self.eval_sites)
            + self.eval_sites.iter().map(|e| size_of_val(&e.bindings[..]) + size_of_val(&e.envs[..])).sum::<usize>()
            + size_of_val(&*self.dynamic_vars)
            + self.dynamic_vars.iter().map(|v| size_of_val(&v.envs[..])).sum::<usize>()
            + size_of_val(&*self.mapped_params)
            + size_of_val(&*self.strict_ranges)
    }
}

impl ColdFuncMeta {
    /// Boxes `self` with `rare` (boxed only when not empty), or `None` when
    /// every field is empty.
    pub fn boxed(mut self, rare: RareFuncMeta) -> Option<Box<Self>> {
        self.rare = (!rare.is_empty()).then(|| Box::new(rare));
        let empty = self.source.is_none()
            && self.line_table.is_empty()
            && self.callee_spans.is_empty()
            && self.module_id.is_none()
            && self.rare.is_none()
            && self.lazy.is_none();
        (!empty).then(|| Box::new(self))
    }
}

impl FunctionBytecode {
    #[inline]
    pub fn is_generator(&self) -> bool {
        self.flags & FN_GENERATOR != 0
    }
    #[inline]
    pub fn is_async(&self) -> bool {
        self.flags & FN_ASYNC != 0
    }
    #[inline]
    pub fn strict(&self) -> bool {
        self.flags & FN_STRICT != 0
    }
    #[inline]
    pub fn is_arrow(&self) -> bool {
        self.flags & FN_ARROW != 0
    }
    #[inline]
    pub fn uses_arguments(&self) -> bool {
        self.flags & FN_USES_ARGUMENTS != 0
    }
    #[inline]
    pub fn is_eval(&self) -> bool {
        self.flags & FN_EVAL != 0
    }

    #[inline]
    fn rare(&self) -> Option<&RareFuncMeta> {
        self.cold.as_deref()?.rare.as_deref()
    }

    /// A stub's deferred body: `Some` until its first call compiles it.
    #[inline]
    pub fn lazy(&self) -> Option<&crate::lazy::LazyBody> {
        self.cold.as_deref()?.lazy.as_deref()
    }

    /// What `Function.prototype.toString` returns.
    pub fn source(&self) -> Option<FnSourceRef> {
        self.cold.as_deref()?.source
    }
    pub fn module_id(&self) -> Option<crate::module::ModuleId> {
        self.cold.as_deref()?.module_id
    }
    pub fn line_table(&self) -> &[(u32, u32)] {
        self.cold.as_deref().map_or(&[], |c| &c.line_table)
    }
    /// The text the source callee spans index, kept alive by the function.
    pub fn callee_src(&self) -> Option<StrId> {
        self.cold.as_deref()?.callee_src
    }
    pub fn this_slot(&self) -> Option<u16> {
        self.rare()?.this_slot
    }
    pub fn template_sites(&self) -> &[(Vec<Option<StrId>>, Vec<StrId>)] {
        self.rare().map_or(&[], |r| &r.template_sites)
    }
    pub fn eval_sites(&self) -> &[DirectEvalSite] {
        self.rare().map_or(&[], |r| &r.eval_sites)
    }
    pub fn dynamic_vars(&self) -> &[DynamicVar] {
        self.rare().map_or(&[], |r| &r.dynamic_vars)
    }
    /// Parameter indices a sloppy mapped `arguments` object aliases.
    pub fn mapped_params(&self) -> &[u16] {
        self.rare().map_or(&[], |r| &r.mapped_params)
    }
    pub fn strict_ranges(&self) -> &[(u32, u32)] {
        self.rare().map_or(&[], |r| &r.strict_ranges)
    }
    pub fn eval_var_env_upvalue(&self) -> u16 {
        self.rare().map_or(0, |r| r.eval_var_env_upvalue)
    }

    /// Heap bytes behind `cold`.
    pub(crate) fn cold_bytes(&self) -> usize {
        use std::mem::size_of_val;
        self.cold.as_deref().map_or(0, |c| {
            std::mem::size_of::<ColdFuncMeta>()
                + size_of_val(&*c.line_table)
                + size_of_val(&*c.callee_spans)
                + c.callee_pool.len()
                + c.rare.as_deref().map_or(0, RareFuncMeta::bytes)
                + c.lazy.as_deref().map_or(0, crate::lazy::LazyBody::bytes)
        })
    }

    /// The source line of the instruction at `pc`.
    pub fn line_at(&self, pc: usize) -> u32 {
        let mut line = 0;
        for &(start, l) in self.line_table() {
            if start as usize > pc {
                break;
            }
            line = l;
        }
        line
    }

    /// The source form of the callee of the call instruction at `pc`.
    pub fn callee_at<'a>(&'a self, pc: usize, heap: &'a crate::gc::GcHeap) -> Option<&'a str> {
        let cold = self.cold.as_deref()?;
        let i = cold.callee_spans.binary_search_by_key(&(pc as u32), |e| e.0).ok()?;
        let (_, start, end) = cold.callee_spans[i];
        if end & CALLEE_IN_POOL != 0 {
            cold.callee_pool.get(start as usize..(end & !CALLEE_IN_POOL) as usize)
        } else {
            heap.str(cold.callee_src?).get(start as usize..end as usize)
        }
    }

    pub fn is_constructor(&self) -> bool {
        !self.is_async() && !self.is_generator() && matches!(self.kind, FuncKind::Normal | FuncKind::ClassConstructor | FuncKind::DerivedConstructor)
    }
}

/// Fuel and recursion budget, so hostile page script can never hang the host.
#[derive(Clone, Copy, Debug)]
pub struct JsBudget {
    /// Safepoints (loop back-edges and calls) one entry from the host may
    /// pass before it is aborted with `JsException::BudgetExceeded`.
    pub ops_remaining: u64,
    pub max_call_depth: usize,
    pub max_heap_bytes: usize,
    /// Instruction and backtracking budget per RegExp execution.
    pub max_regex_steps: u64,
}

impl Default for JsBudget {
    fn default() -> Self {
        JsBudget {
            ops_remaining: 50_000_000,
            max_call_depth: 512,
            max_heap_bytes: 256 * 1024 * 1024,
            max_regex_steps: 2_000_000,
        }
    }
}
