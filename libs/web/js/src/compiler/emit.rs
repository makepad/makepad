//! Lowering to register code. The compiler walks the AST in evaluation order
//! and emits stack-shaped operations (`VOp`); a virtual operand stack turns
//! each into three-address register instructions as it arrives.
//!
//! A frame's registers are the locals (`0..L`: parameters, declared names,
//! temporaries), `C` constant registers and then the operand stack, depth `d`
//! living in register `L + C + d`. While compiling, constant and operand
//! registers are tagged; the encoder maps them once `L` and `C` are known.
//! A call's window is at the top of the operand stack, so everything below it
//! (the constants too) survives the call.
//!
//! An operand stack entry is not always in its own register: a local, a
//! constant or `this` is read in place by the instruction that consumes it
//! (`x + 1` is one `AddI8`; `x == null` compares with the constant register
//! that holds `null` in every frame of the function). That is safe because a deferred local read is
//! copied to its own register before anything can change the local:
//! - before every write of the local by this function (`x + (x = 2)`);
//! - before any instruction that may run code, when a nested function, a
//!   mapped `arguments` object or `eval` can reach the local;
//! - at every jump and label, where all entries are made canonical.
//!
//! A `SetLocal` right after the instruction that produced the value
//! retargets that instruction (`x = a + b` is one `Add x, a, b`), and a
//! comparison followed by a conditional jump becomes one fused branch.
//!
//! `try` regions become a static table: a region is open from its start to
//! its end, minus the exits (`break`, `continue`, `return`) that leave it;
//! each exit closes the region's open range and the range reopens after the
//! exit's jump.

use crate::ast::*;
use crate::atom::Atom;
use crate::bytecode::GlobalDecl;
use crate::fast_hash::{FastHashMap, FastHashSet};
use crate::reg_bytecode::{
    self as rb, array_append, bit_imm, class_op, convert, dispose_op, dynamic_op, dynamic_pair, global_read, global_write,
    inc_dec, method_kind, private_op, special, super_elem, suspend, throw_error, unary_misc, using_op, ExceptionHandler, Format,
    Insn, Opcode, Operand, RegOp, NO_REG,
};
use crate::value::JsValue;

/// Tag of an operand stack register: `VREG | depth`.
pub(super) const VREG: u32 = 1 << 20;
/// The frame's one scratch register, above the operand stack.
const SCRATCH: u32 = 1 << 21;
/// Tag of a constant register.
const KREG: u32 = 1 << 22;
const REG_MASK: u32 = VREG - 1;
/// Constant registers a frame has at most. Each costs a copy per call, so a
/// function with many distinct constants loads the rest where it uses them.
const MAX_CONST_REGS: usize = 16;
/// A jump whose target is not known yet.
const NO_TARGET: u32 = u32::MAX;

/// A stack-shaped operation. Effects are written `[before] -> [after]`, top
/// of stack last; every `Set*` leaves the value on the stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VOp {
    // Constants and stack shuffles.
    /// Pushes constant `n` (`Emitter::consts`).
    PushConst(u32),
    /// `[str] -> [bigint]`: a long decimal literal, converted under fuel.
    BigIntFromStr,
    /// Pushes a new RegExp of pattern `n` (`Emitter::regexps`).
    NewRegExp(u32),
    PushI32(i32),
    PushUndefined,
    PushNull,
    PushTrue,
    PushFalse,
    PushHole,
    PushThis,
    PushThisRaw,
    /// `[v] -> [v]`, throwing when `v` is an uninitialised `this`.
    CheckThis,
    PushNewTarget,
    /// The running function object (a named function expression's own name).
    PushClosure,
    Pop,
    Dup,
    /// `[a b] -> [a b a b]`
    Dup2,
    Swap,
    /// `[a b] -> [b]`
    Nip,
    // Locals, upvalues and globals.
    GetLocal(u16),
    SetLocal(u16),
    /// `x++` / `x--` on an initialised local whose value is unused.
    IncLocal(u16),
    DecLocal(u16),
    /// `[] -> [old]`: `x++` (`true`) / `x--` on an initialised local.
    PostUpdate(u16, bool),
    GetLocalCheckTdz(u16),
    SetLocalCheckTdz(u16),
    GetUpvalue(u16),
    GetUpvalueRaw(u16),
    SetUpvalue(u16),
    InitUpvalue(u16),
    /// Closes every open upvalue at local slot `n` or above.
    CloseUpvalue(u16),
    GetGlobal(Atom),
    SetGlobal(Atom),
    GetGlobalIC(u16),
    SetGlobalIC(u16),
    /// `[] -> [bool]`: whether a strict global assignment target resolves
    /// before the right-hand side runs.
    ResolveGlobal(Atom),
    /// `[bool value] -> [value]`
    SetGlobalResolved(Atom),
    DeleteGlobal(Atom),
    TypeofGlobal(Atom),
    StoreAnnexBGlobal(Atom),
    StoreAnnexBEvalVar(Atom),
    InitGlobal(Atom),
    BuildArguments(bool),
    /// Stands for the object until a `ForwardCall` makes it; `true` when it will be unmapped.
    LazyArguments(bool),
    // Objects and arrays.
    NewObject,
    /// `[obj proto] -> [obj]`
    SetPrototype,
    /// `[v0 .. vn-1] -> [array]`
    NewArray(u32),
    GetProp(Atom),
    GetPropIC(u16),
    /// `[obj] -> [callee obj]`
    GetMethodIC(u16),
    /// `[obj value] -> [value]`
    SetProp(Atom),
    SetPropIC(u16),
    /// `[value] -> [value]`, storing on the frame's receiver.
    SetThisPropIC(u16),
    DeleteProp(Atom),
    /// `[obj key] -> [value]`
    GetElem,
    /// `[obj key value] -> [value]`
    SetElem,
    DeleteElem,
    /// `[obj value] -> [obj]`: an own enumerable, writable, configurable property.
    DefineProp(Atom),
    DefinePropIC(u16),
    /// `[target fn] -> [target]`: a method (0), getter (1) or setter (2);
    /// `0x80` makes it enumerable.
    DefineMethod(Atom, u8),
    /// `[target key fn] -> [target]`
    DefineComputedMethod(u8),
    /// `[obj key value] -> [obj]`; `true` names an anonymous function value.
    DefineComputedProp(bool),
    /// `[this] -> [value]`
    GetSuperProp(Atom),
    /// `[this value] -> [value]`
    SetSuperProp(Atom),
    /// `[] -> [proto|null]`
    GetSuperBase,
    /// `[this key base] -> [value]`, or `[this key' base value]` when `true`.
    GetSuperElem(bool),
    /// `[this key base value] -> [value]`
    SetSuperElem,
    DeleteSuper,
    /// `[superclass? ctor] -> [ctor prototype]`
    MakeClass(bool),
    /// `[target decorator name inits] -> [new target]`
    ApplyDecorator(u8),
    /// `[value this inits] -> [value]`
    RunDecorInitializers,
    // Operators.
    Binary(BinOp),
    Neg,
    Pos,
    Inc,
    Dec,
    BitNot,
    ToNumeric,
    Not,
    Typeof,
    // Conditional jumps pop their operand. Compiler::patch sets the target.
    JumpIfFalse,
    JumpIfTrue,
    JumpIfNullish,
    JumpIfNotNullish,
    JumpIfNotUndefined,
    Throw,
    ThrowInvalidLhs,
    ThrowConstAssign(Atom),
    // Calls and closures.
    /// Pushes a closure of child function `n`.
    MakeClosure(u32),
    // A missing argument count denotes a spread call with one arguments array.
    /// `[callee this a0 .. an-1] -> [result]`
    Call(Option<u16>),
    TailCall(Option<u16>),
    /// `[callee new_target a0 .. an-1] -> [object]`
    Construct(Option<u16>),
    /// `[apply f this _] -> [value]` with the `arguments` local.
    ForwardCall(u16),
    /// `[ctor new_target a0 .. an-1] -> [this]`
    SuperCall(Option<u16>),
    /// `[ctor new_target] -> [this]` with the running call's arguments.
    SuperCallForward,
    DirectEval { site: u16, argc: Option<u16>, tail: bool },
    Return,
    // Classes and private names.
    NewPrivateKey(Atom),
    PushKey(Atom),
    /// `[obj key value] -> [obj]`
    DefinePrivate,
    /// `[obj key fn] -> [obj]`: getter (1) or setter (2).
    DefinePrivateAccessor(u8),
    /// `[obj key] -> [value]`
    GetPrivate,
    /// `[obj key value] -> [value]`
    SetPrivate,
    /// `[key obj] -> [bool]`
    HasPrivate,
    /// `[obj key value] -> [obj]`: a public field (`true`: name the value).
    DefineField(bool),
    /// `[home fn] -> [home fn]`
    SetHome,
    /// `[ctor x init] -> [ctor x]`
    AttachFieldInit,
    /// `[ctor] -> [proto]`
    GetSuperCtor,
    /// `[this] -> [this]`, binding `this` in local `n` once.
    BindThisLocal(u16),
    BindThisUpvalue(u16),
    /// `[this ctor] -> [this]`
    InitInstanceFields,
    // Iteration, conversions and the rest.
    /// `[object] -> [keys]`
    ForInInit,
    InitEvalEnv(u16),
    DeclareEvalVar(Atom),
    GetDynamic(u16),
    SetDynamic(u16),
    TypeofDynamic(u16),
    DeleteDynamic(u16),
    /// `[] -> [callee this]`
    GetDynamicCall(u16),
    /// `[] -> [env|undefined]`
    ResolveWith(u16),
    /// `[env] -> [env value]`
    GetResolved(u16),
    /// `[env value] -> [value]`
    SetResolved(u16),
    /// `[obj next] -> [array]`
    IteratorRest,
    CheckDefined,
    RestArgs(u16),
    /// `[target source k1 .. kn] -> [target]`
    CopyDataProps(u16),
    /// `[arr v] -> [arr]`
    ArrayPush,
    ArrayPushHole,
    /// `[arr iterable] -> [arr]`
    ArraySpread,
    TaggedTemplate(u32),
    ToString,
    ToPropertyKey,
    /// `[obj key] -> [obj key']`
    ToElemKey,
    ToObject,
    /// `[] -> []`; the resumption value is pushed.
    SuspendStart,
    Yield,
    YieldDelegate,
    Await,
    /// `[iterable] -> [obj next]`
    GetIterator,
    GetAsyncIterator,
    CheckIteratorObject,
    MissingDelegateThrow,
    /// `[obj next] -> [obj next value done]`
    IteratorNext,
    /// `[iter] -> []`; `true` while an exception propagates.
    IteratorClose(bool),
    UsingInit(u16),
    /// `[v] -> [v]`: records a resource of list `n` (`true`: `await using`).
    UsingAdd(u16, bool),
    /// `[] -> [result tag]` from the resource list in local `n`.
    DisposeNext(u16),
    /// `[thrown] -> []` into the pending completion in locals `kind`, `kind + 1`.
    DisposeMerge(u16),
    ImportMeta,
    /// `[spec options?] -> [promise]`
    DynamicImport(u8),
}

/// Where an operand stack entry's value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Src {
    /// In a register: its own (`VREG | depth`), a lower entry's (a `Dup`),
    /// a local read in place, or a higher operand register for one step
    /// (the value a `Set*` leaves).
    Reg(u32),
    Const(Konst),
    /// The running `this`, read in place.
    This,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Konst {
    I16(i16),
    Special(u8),
    K(u32),
}

/// Which exception handler a region has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handler {
    /// The thrown value lands on the operand stack.
    Catch,
    /// The completion's value and kind (1 throw, 2 return) land on the
    /// operand stack, value below kind.
    Finally,
    /// The completion's value and kind land in these locals.
    FinallyIn { value: u16, kind: u16 },
}

struct Region {
    handler: Handler,
    /// Operand stack depth at the region's start.
    depth: u32,
    level: u32,
    handler_ir: u32,
    open: Option<u32>,
    ranges: Vec<(u32, u32)>,
}

/// Locals other code can change: names a nested function captures, and all
/// of them when a direct `eval`, nested or not, can reach every name.
#[derive(Default)]
pub(crate) struct SharedNames {
    names: FastHashSet<Atom>,
    pub(crate) all: bool,
    /// Names this function may bind to something other than a string,
    /// number, bigint, boolean, `null` or `undefined`.
    loose: FastHashSet<Atom>,
}

impl SharedNames {
    pub(crate) fn contains(&self, name: Atom) -> bool {
        self.all || self.names.contains(&name)
    }

    /// Converting the local `name` to a number or a property key never runs
    /// code and never throws. Holds for a binding only this function writes.
    pub(crate) fn primitive(&self, name: Atom) -> bool {
        !self.all && !self.loose.contains(&name)
    }
}

/// What the encoder produces.
pub(super) struct Encoded {
    pub ops: Box<[RegOp]>,
    pub frame_size: u16,
    /// The values of the registers from `locals` on.
    pub const_regs: Vec<JsValue>,
    pub handlers: Box<[ExceptionHandler]>,
    /// Word pc of each IR instruction's first word (`len + 1` entries).
    pub first: Vec<u32>,
}

impl Encoded {
    /// The pc of the last word of IR instruction `i` (what the VM sees as
    /// `pc - 1` while it runs).
    pub fn last_word(&self, i: u32) -> u32 {
        self.first[i as usize + 1] - 1
    }
}

#[derive(Default)]
pub(super) struct Emitter {
    pub ir: Vec<Insn>,
    vs: Vec<Src>,
    max_depth: u32,
    /// First instruction of the current straight-line run: nothing before
    /// it is retargeted or fused.
    block_start: usize,
    /// `this` is the frame's receiver, never uninitialised: read in place.
    pub defer_this: bool,
    pub param_count: u16,
    /// Parameters a mapped `arguments` object aliases.
    pub mapped_params: bool,
    pub mutates_param: bool,
    pub consts: Vec<JsValue>,
    pub str_consts: FastHashMap<std::rc::Rc<str>, u32>,
    num_consts: FastHashMap<u64, u32>,
    const_regs: Vec<Konst>,
    pub cold_atoms: Vec<Atom>,
    cold_index: FastHashMap<Atom, u32>,
    pub regexps: Vec<std::rc::Rc<crate::regexp::CompiledRegExp>>,
    pub global_decls: Vec<Vec<GlobalDecl>>,
    /// The last instruction is `DeclareGlobals` of the last batch.
    decl_open: bool,
    regions: Vec<Region>,
    /// Open regions, innermost last.
    active: Vec<usize>,
    /// `(IR index, site)` of each direct `eval` call.
    pub eval_sites: Vec<(u32, u16)>,
    /// The callee span the next call instruction gets.
    pub pending_callee: Option<(u32, u32)>,
    /// `(IR index, start, end)` of each named call.
    pub callees: Vec<(u32, u32, u32)>,
    pub discarded_calls: Vec<u32>,
    uses_scratch: bool,
    /// The operand depth each pending forward jump leaves for its target.
    jump_depths: FastHashMap<usize, u32>,
    /// Nothing reads the value the next store leaves.
    pub drop_stored: bool,
}

#[inline]
fn v(d: u32) -> u32 {
    VREG | d
}

fn is_local(r: u32) -> bool {
    r < VREG
}

/// Instructions that may run user code (getters, `valueOf`, calls, proxy
/// traps), which can change a local a closure shares.
fn has_effects(op: Opcode) -> bool {
    use Opcode::*;
    !matches!(
        op,
        Mov | LoadConst | LoadI16 | LoadSpecial | CheckTdz | GetUpval | SetUpval | CloseUpval | NewObject | NewArray
            | DefinePropIC | DefineProp | DefineComputedProp | StrictEq | StrictNeq | Jmp | JmpBack | JmpFalse | JmpTrue
            | JmpNullish | JmpNotNullish | JmpNotUndef | JmpFalseStrictEq | JmpFalseStrictNeq | MakeClosure | GetUpvalRaw
            | InitUpval | BuildArguments | RestArgs | NewPrivateKey | LoadKey | NewRegExp | TaggedTemplate | CheckThis
            | Ret | RetUndef | Throw | ThrowError | ImportMeta
    )
}

/// Instructions whose only effect on registers is writing `r[a]`, after
/// reading every operand: a `SetLocal` may retarget them.
fn retargetable(op: Opcode) -> bool {
    use Opcode::*;
    matches!(
        op,
        Mov | LoadConst | LoadI16 | LoadSpecial | GetUpval | GetGlobalIC | NewObject | NewArray | GetPropIC | GetThisPropIC
            | GetElem | Add | Sub | Mul | Div | Rem | AddI8 | IncDec | AddK | BitAnd | BitOr | BitXor | Shl | Shr | UShr
            | BitAndK | BitImm | Neg | UnaryMisc | StrictEq | StrictNeq | Eq | Neq | Lt | Le | Gt | Ge | Instanceof
            | MakeClosure | Call | Construct | ForwardCall | CallSpread | ConstructSpread | GetUpvalRaw | GetGlobal | GlobalRead | GetProp
            | DeleteProp | DeleteElem | Pow | In | NewRegExp | TaggedTemplate | Convert | ForInInit | IteratorRest | LoadKey
            | NewPrivateKey | BuildArguments | RestArgs | ImportMeta | GetSuperProp
    )
}

/// The field (`1` = b, `2` = c) of a jump's distance.
fn jump_field(op: Opcode) -> Option<usize> {
    let shape = op.shape();
    if matches!(shape.b, Operand::Rel | Operand::Fwd | Operand::Back) {
        Some(1)
    } else if matches!(shape.c, Operand::Fwd | Operand::Back) {
        Some(2)
    } else {
        None
    }
}

fn target_of(insn: &Insn) -> Option<u32> {
    jump_field(insn.op).map(|f| if f == 1 { insn.b } else { insn.c })
}

fn set_target(insn: &mut Insn, target: u32) {
    match jump_field(insn.op) {
        Some(1) => insn.b = target,
        Some(_) => insn.c = target,
        None => {}
    }
}

impl Emitter {
    pub fn new(param_count: u16, defer_this: bool) -> Self {
        Emitter { param_count, defer_this, ..Emitter::default() }
    }

    pub fn depth(&self) -> u32 {
        self.vs.len() as u32
    }

    fn top(&self) -> u32 {
        self.depth() - 1
    }

    fn push(&mut self, src: Src) {
        self.settle();
        self.vs.push(src);
        self.max_depth = self.max_depth.max(self.depth());
    }

    /// The register of the next entry, for an instruction to write.
    fn fresh(&mut self) -> u32 {
        self.settle();
        v(self.depth())
    }

    /// Pushes the value an instruction just wrote to the entry's own register.
    fn push_pos(&mut self) -> u32 {
        let d = self.depth();
        self.push(Src::Reg(v(d)));
        v(d)
    }

    fn pop_n(&mut self, n: u32) {
        let len = self.vs.len() - n as usize;
        self.vs.truncate(len);
    }

    pub fn insn(&mut self, insn: Insn) -> usize {
        self.decl_open = false;
        self.ir.push(insn);
        if insn.op.is_terminator() {
            self.after_terminator();
        }
        self.ir.len() - 1
    }

    fn abc(&mut self, op: Opcode, a: u32, b: u32, c: u32) -> usize {
        self.insn(Insn { op, a, b, c })
    }

    /// Emits an instruction that may run user code: shared locals read in
    /// place move to their own registers first.
    fn effect(&mut self, op: Opcode, a: u32, b: u32, c: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        if has_effects(op) {
            for i in 0..self.vs.len() {
                if let Src::Reg(r) = self.vs[i] {
                    if is_local(r) && self.reachable(r, shared) {
                        self.materialize(i as u32);
                    }
                }
            }
        }
        self.abc(op, a, b, c)
    }

    /// Emits a store of the top entry, which takes the place of the `below`
    /// operands under it. The store may run a setter that changes a shared
    /// local, so a value read from one is copied first when it is used again.
    fn store(
        &mut self, below: u32, shared: &dyn Fn(u16) -> bool, insn: impl FnOnce(&mut Self, u32) -> Insn,
    ) -> usize {
        let top = self.top();
        let dropped = std::mem::take(&mut self.drop_stored);
        if let Src::Reg(r) = self.vs[top as usize] {
            if !dropped && is_local(r) && self.reachable(r, shared) {
                self.materialize(top);
            }
        }
        let value = self.reg(top);
        let insn = insn(self, value);
        let src = self.vs[top as usize];
        self.pop_n(below + 1);
        let at = self.effect(insn.op, insn.a, insn.b, insn.c, shared);
        self.vs.push(src);
        at
    }

    /// Other code can change local `r`.
    fn reachable(&self, r: u32, shared: &dyn Fn(u16) -> bool) -> bool {
        shared(r as u16) || (self.mapped_params && r < self.param_count as u32)
    }

    /// Moves entry `i` into its own register.
    fn materialize(&mut self, i: u32) {
        let dst = v(i);
        match self.vs[i as usize] {
            Src::Reg(r) if r == dst => return,
            Src::Reg(r) => {
                self.abc(Opcode::Mov, dst, r, 0);
            }
            Src::Const(k) => self.load_const(dst, k),
            Src::This => {
                self.abc(Opcode::LoadSpecial, dst, special::THIS as u32, 0);
            }
        }
        self.vs[i as usize] = Src::Reg(dst);
    }

    fn load_const(&mut self, dst: u32, k: Konst) {
        match k {
            Konst::I16(n) => self.insn(Insn::asbx(Opcode::LoadI16, 0, n as i32)),
            Konst::Special(s) => self.abc(Opcode::LoadSpecial, dst, s as u32, 0),
            Konst::K(i) => self.insn(Insn::abx(Opcode::LoadConst, 0, i)),
        };
        if matches!(k, Konst::I16(_) | Konst::K(_)) {
            self.ir.last_mut().expect("load").a = dst;
        }
    }

    /// The top entry's value, made to live in its own register when the
    /// `Set*` that left it read it from a higher one.
    fn settle(&mut self) {
        if let Some(&Src::Reg(r)) = self.vs.last() {
            if r & VREG != 0 && (r & REG_MASK) > self.top() {
                self.materialize(self.top());
            }
        }
    }

    /// Entry `i` as a register operand to read.
    fn reg(&mut self, i: u32) -> u32 {
        let konst = match self.vs[i as usize] {
            Src::Reg(r) => return r,
            Src::Const(k) => self.const_reg(k),
            Src::This => None,
        };
        konst.unwrap_or_else(|| {
            self.materialize(i);
            v(i)
        })
    }

    /// The constant register that holds `k`, while there is one to have.
    fn const_reg(&mut self, k: Konst) -> Option<u32> {
        let i = self.const_regs.iter().position(|&have| have == k).or_else(|| {
            let room = self.const_regs.len() < MAX_CONST_REGS;
            room.then(|| {
                self.const_regs.push(k);
                self.const_regs.len() - 1
            })
        })?;
        Some(KREG | i as u32)
    }

    fn top_reg(&mut self) -> u32 {
        self.reg(self.top())
    }

    /// The top `n` entries in consecutive registers; returns the first.
    fn window(&mut self, n: u32) -> u32 {
        let start = self.depth() - n;
        for i in start..self.depth() {
            self.materialize(i);
        }
        v(start)
    }

    /// Array construction only reads its inputs. Keep a literal run in
    /// adjacent constant registers so entry loads it with the other constants.
    fn array_window(&mut self, n: u32) -> u32 {
        if n == 0 { return self.fresh(); }
        let count = n as usize;
        let values = &self.vs[self.vs.len() - count..];
        if count <= MAX_CONST_REGS && values.iter().all(|v| matches!(v, Src::Const(_))) {
            if let Some(i) = self.const_regs.windows(count).position(|w| {
                w.iter().zip(values).all(|(&k, &v)| v == Src::Const(k))
            }) {
                return KREG | i as u32;
            }
            let start = self.const_regs.len();
            if count > 1 && start + count <= MAX_CONST_REGS {
                self.const_regs.extend(values.iter().map(|&v| match v {
                    Src::Const(k) => k,
                    _ => unreachable!(),
                }));
                return KREG | start as u32;
            }
        }
        self.window(n)
    }

    /// The top two entries as a pair of consecutive registers, read in
    /// place when they are two neighbouring locals.
    fn pair(&mut self) -> u32 {
        let n = self.vs.len();
        if let (Src::Reg(a), Src::Reg(b)) = (self.vs[n - 2], self.vs[n - 1]) {
            if is_local(a) && b == a + 1 {
                return a;
            }
        }
        self.window(2)
    }

    /// Copies every entry that reads local `slot` in place: `slot` is about
    /// to be written.
    fn flush_slot(&mut self, slot: u16) {
        for i in 0..self.vs.len() {
            if self.vs[i] == Src::Reg(slot as u32) {
                self.materialize(i as u32);
            }
        }
        if slot < self.param_count {
            self.mutates_param = true;
        }
    }

    /// Every entry in its own register: the layout at jumps and labels.
    fn canonical(&mut self) {
        for i in 0..self.depth() {
            self.materialize(i);
        }
    }

    /// Nothing falls through to here: the last instruction left, and no
    /// label since has reached this point (its run may still hold operands
    /// that no instruction loads yet).
    fn after_exit(&self) -> bool {
        self.ir.len() > self.block_start && self.ir.last().is_some_and(|i| i.op.is_terminator())
    }

    /// The start of a straight-line run that jumps may enter.
    pub fn label(&mut self) -> u32 {
        if self.after_exit() {
            // Only jumps reach here, and they left every entry canonical.
            for i in 0..self.vs.len() {
                self.vs[i] = Src::Reg(v(i as u32));
            }
        } else {
            self.canonical();
        }
        self.block_start = self.ir.len();
        self.decl_open = false;
        self.ir.len() as u32
    }

    pub fn set_jump(&mut self, at: usize, target: u32) {
        set_target(&mut self.ir[at], target);
    }

    /// The label the forward jump at `at` lands on. Past a terminator the
    /// operands are the ones the jump left: a `return` or `throw` that ends
    /// the fall-through may have consumed a value the jump still carries.
    /// Elsewhere the jump left at least the operands here: an exit from
    /// inside an expression to a `finally` block carries some that it drops.
    pub fn land(&mut self, at: usize) -> u32 {
        if let Some(&d) = self.jump_depths.get(&at) {
            if self.after_exit() {
                self.set_depth(d);
            } else {
                debug_assert!(self.depth() <= d, "a jump lands without operands it needs");
            }
        }
        self.label()
    }

    /// The operand stack as a jump from elsewhere left it: `d` entries, each
    /// in its own register.
    fn set_depth(&mut self, d: u32) {
        self.vs.truncate(d as usize);
        while self.depth() < d {
            self.vs.push(Src::Reg(v(self.depth())));
        }
        self.max_depth = self.max_depth.max(d);
    }

    /// Records the operand depth at the forward jump `at`.
    fn forward(&mut self, at: usize) -> usize {
        self.jump_depths.insert(at, self.depth());
        at
    }

    /// Turns a pending instruction into nothing (a move to itself).
    pub fn cancel(&mut self, at: usize) {
        self.ir[at] = Insn::abc(Opcode::Mov, 0, 0, 0);
    }

    fn after_terminator(&mut self) {
        let at = self.ir.len() as u32;
        for &r in &self.active {
            let region = &mut self.regions[r];
            if region.open.is_none() {
                region.open = Some(at);
            }
        }
    }

    // ---- consts and tables ----

    pub fn num_const(&mut self, n: f64) -> u32 {
        let bits = n.to_bits();
        if let Some(&i) = self.num_consts.get(&bits) {
            return i;
        }
        self.consts.push(JsValue::number(n));
        let i = self.consts.len() as u32 - 1;
        self.num_consts.insert(bits, i);
        i
    }

    fn int_const(&mut self, n: i32) -> Konst {
        match i16::try_from(n) {
            Ok(k) => Konst::I16(k),
            Err(_) => Konst::K(self.num_const(n as f64)),
        }
    }

    pub fn cold_atom(&mut self, atom: Atom) -> u32 {
        if let Some(&i) = self.cold_index.get(&atom) {
            return i;
        }
        self.cold_atoms.push(atom);
        let i = self.cold_atoms.len() as u32 - 1;
        self.cold_index.insert(atom, i);
        i
    }

    /// Consecutive global declarations form one batch.
    pub fn declare(&mut self, decl: GlobalDecl) {
        if self.decl_open {
            self.global_decls.last_mut().expect("open batch").push(decl);
            return;
        }
        self.global_decls.push(vec![decl]);
        let batch = self.global_decls.len() as u32 - 1;
        self.insn(Insn::abx(Opcode::DeclareGlobals, 0, batch));
        self.decl_open = true;
    }

    // ---- exception regions ----

    /// Opens a protected region; its handler is set with `handler_here`.
    pub fn try_begin(&mut self, handler: Handler) -> usize {
        self.label();
        let region = Region {
            handler,
            depth: self.depth(),
            level: self.active.len() as u32,
            handler_ir: NO_TARGET,
            open: Some(self.ir.len() as u32),
            ranges: Vec::new(),
        };
        self.max_depth = self.max_depth.max(self.depth() + 2);
        self.regions.push(region);
        self.active.push(self.regions.len() - 1);
        self.regions.len() - 1
    }

    fn close_range(&mut self, r: usize) {
        let end = self.ir.len() as u32;
        let region = &mut self.regions[r];
        if let Some(start) = region.open.take() {
            if start < end {
                region.ranges.push((start, end));
            }
        }
    }

    /// Ends the innermost region.
    pub fn try_end(&mut self) {
        let r = self.active.pop().expect("open region");
        self.close_range(r);
    }

    /// An exit leaves the innermost region still open here; it reopens after
    /// the exit's jump.
    pub fn try_leave(&mut self) {
        let Some(&r) = self.active.iter().rev().find(|&&r| self.regions[r].open.is_some()) else { return };
        self.close_range(r);
    }

    /// The handler of `region` starts here, with the operand stack as it was
    /// at the region's start plus what the handler receives.
    pub fn handler_here(&mut self, region: usize) {
        // A region still open here (a loop that re-enters it) does not
        // cover its own handler.
        if self.active.contains(&region) {
            self.close_range(region);
        }
        self.label();
        let Region { depth, handler, .. } = self.regions[region];
        self.set_depth(depth);
        self.regions[region].handler_ir = self.ir.len() as u32;
        match handler {
            Handler::Catch => {
                self.push_pos();
            }
            Handler::Finally => {
                self.push_pos();
                self.push_pos();
            }
            Handler::FinallyIn { .. } => {}
        }
    }

    // ---- jumps ----

    /// A conditional jump on the popped top of the stack. `jump_if` is the
    /// truth value that jumps (`None` for the nullish tests in `op`).
    fn cond_jump(&mut self, op: Opcode, jump_if: Option<bool>) -> usize {
        let top = self.top();
        if let (Some(when), Src::Const(k)) = (jump_if, self.vs[top as usize]) {
            if let Some(truthy) = const_truth(k) {
                self.pop_n(1);
                self.canonical();
                return if truthy == when {
                    let at = self.insn(Insn::sj(Opcode::Jmp, NO_TARGET as i32));
                    self.forward(at)
                } else {
                    let at = self.nop();
                    self.forward(at)
                };
            }
        }
        if let Some(fused) = jump_if.and_then(|when| self.fuse_compare(when)) {
            self.pop_n(1);
            self.canonical();
            let at = self.insn(fused);
            return self.forward(at);
        }
        let r = self.top_reg();
        self.pop_n(1);
        self.canonical();
        let at = self.insn(Insn { op, a: r, b: NO_TARGET, c: 0 });
        self.forward(at)
    }

    fn nop(&mut self) -> usize {
        self.abc(Opcode::Mov, 0, 0, 0)
    }

    /// The comparison that produced the top entry, as a fused branch taken
    /// when the comparison is `when`; removes the comparison.
    fn fuse_compare(&mut self, when: bool) -> Option<Insn> {
        let top = v(self.top());
        if self.vs.last() != Some(&Src::Reg(top)) || self.ir.len() <= self.block_start {
            return None;
        }
        let last = *self.ir.last()?;
        if last.a != top {
            return None;
        }
        use Opcode::*;
        let op = match (last.op, when) {
            // Jump when false: the fused branch's own sense.
            (Lt, false) => JmpFalseLt,
            (Le, false) => JmpFalseLe,
            (Gt, false) => JmpFalseGt,
            (Ge, false) => JmpFalseGe,
            (Eq, false) | (Neq, true) => JmpFalseEq,
            (Neq, false) | (Eq, true) => JmpFalseNeq,
            (StrictEq, false) | (StrictNeq, true) => JmpFalseStrictEq,
            (StrictNeq, false) | (StrictEq, true) => JmpFalseStrictNeq,
            (UnaryMisc, _) if last.c == unary_misc::NOT as u32 => {
                self.ir.pop();
                let op = if when { JmpFalse } else { JmpTrue };
                return Some(Insn { op, a: last.b, b: NO_TARGET, c: 0 });
            }
            _ => return None,
        };
        self.ir.pop();
        Some(Insn { op, a: last.b, b: last.c, c: NO_TARGET })
    }

    pub fn jump(&mut self) -> usize {
        self.canonical();
        let at = self.insn(Insn::sj(Opcode::Jmp, NO_TARGET as i32));
        self.forward(at)
    }

    /// A loop back-edge to `target`, a fuel safepoint.
    pub fn jump_back(&mut self, target: u32) {
        self.canonical();
        self.insn(Insn::sj(Opcode::JmpBack, target as i32));
    }

    /// `for-in`: pushes the next key of state `[object, keys, index]` in
    /// locals from `state` (the index advances in place), or jumps when done.
    pub fn for_in_next(&mut self, state: u16) -> usize {
        self.flush_slot(state + 2);
        self.canonical();
        let d = self.depth();
        let at = self.abc(Opcode::ForInNext, v(d), state as u32, NO_TARGET);
        self.forward(at);
        self.push_pos();
        at
    }

    /// `while (--n >= 0)`, `for (..; n >= 0; n--)`: a fused counted back-edge.
    pub fn count_down_back(&mut self, index: u16, target: u32) {
        self.flush_slot(index);
        self.canonical();
        self.uses_scratch = true;
        self.abc(Opcode::DecJmpBackGe0, index as u32, target, 0);
    }

    /// `for (..; i < n; i++)`: steps `index` and compares it with the popped
    /// bound.
    pub fn count_up_back(&mut self, op: Opcode, index: u16, target: u32) {
        let bound = self.top_reg();
        self.pop_n(1);
        self.flush_slot(index);
        self.canonical();
        self.abc(op, index as u32, bound, target);
    }

    // ---- lowering ----

    /// Lowers one operation; returns the index of its jump instruction (for
    /// `Compiler::patch`) or of its last instruction.
    pub fn lower(&mut self, op: VOp, shared: &dyn Fn(u16) -> bool) -> usize {
        use Opcode as O;
        match op {
            VOp::PushConst(k) => self.push(Src::Const(Konst::K(k))),
            VOp::PushI32(n) => {
                let k = self.int_const(n);
                self.push(Src::Const(k));
            }
            VOp::PushUndefined => self.push(Src::Const(Konst::Special(special::UNDEFINED))),
            VOp::PushNull => self.push(Src::Const(Konst::Special(special::NULL))),
            VOp::PushTrue => self.push(Src::Const(Konst::Special(special::TRUE))),
            VOp::PushFalse => self.push(Src::Const(Konst::Special(special::FALSE))),
            VOp::PushHole => self.push(Src::Const(Konst::Special(special::HOLE))),
            VOp::PushThis if self.defer_this => self.push(Src::This),
            VOp::PushThis => return self.special(special::THIS),
            VOp::PushThisRaw => return self.special(special::THIS_RAW),
            VOp::PushNewTarget => return self.special(special::NEW_TARGET),
            VOp::PushClosure => return self.special(special::CLOSURE),
            VOp::CheckThis => {
                let r = self.top_reg();
                return self.abc(O::CheckThis, r, 0, 0);
            }
            VOp::BigIntFromStr => return self.unary(O::Convert, convert::BIGINT_FROM_STR as u32, shared),
            VOp::NewRegExp(i) => return self.produce(Insn::abx(O::NewRegExp, 0, i), shared),
            VOp::Pop => {
                // A pop leaves no bytecode. Keep the fact that the result
                // died here, before jumps and register reuse obscure it.
                if self.ir.len() > self.block_start {
                    let i = self.ir.last().unwrap();
                    if i.op == O::Call && i.a == i.b && i.a == v(self.top())
                        && self.vs[self.top() as usize] == Src::Reg(i.a)
                        && !self.vs[..self.top() as usize].contains(&Src::Reg(i.a))
                    {
                        self.discarded_calls.push(self.ir.len() as u32);
                    }
                }
                self.pop_n(1);
            }
            VOp::Dup => {
                self.settle();
                let top = self.vs[self.top() as usize];
                self.push(top);
            }
            VOp::Dup2 => {
                self.settle();
                let n = self.vs.len();
                let (a, b) = (self.vs[n - 2], self.vs[n - 1]);
                self.push(a);
                self.push(b);
            }
            VOp::Swap => self.swap(),
            VOp::Nip => {
                self.settle();
                let n = self.depth();
                let y = self.vs[n as usize - 1];
                self.pop_n(2);
                if y == Src::Reg(v(n - 1)) {
                    self.abc(O::Mov, v(n - 2), v(n - 1), 0);
                    self.push_pos();
                } else {
                    self.push(y);
                }
            }
            VOp::GetLocal(slot) => self.push(Src::Reg(slot as u32)),
            VOp::GetLocalCheckTdz(slot) => {
                self.abc(O::CheckTdz, slot as u32, 0, 0);
                self.push(Src::Reg(slot as u32));
            }
            VOp::SetLocal(slot) => self.set_local(slot, shared),
            VOp::IncLocal(slot) | VOp::DecLocal(slot) => {
                let step = if matches!(op, VOp::IncLocal(_)) { inc_dec::INC } else { inc_dec::DEC };
                self.flush_slot(slot);
                let step = self.step_in_place(slot as u32, step as u32);
                return self.effect(O::IncDec, step.a, step.b, step.c, shared);
            }
            VOp::PostUpdate(slot, inc) => {
                let step = if inc { inc_dec::POST_INC } else { inc_dec::POST_DEC };
                self.flush_slot(slot);
                return self.produce(Insn::abc(O::IncDec, 0, slot, step as u16), shared);
            }
            VOp::SetLocalCheckTdz(slot) => {
                self.abc(O::CheckTdz, slot as u32, 0, 0);
                self.set_local(slot, shared);
            }
            VOp::GetUpvalue(i) => return self.produce(Insn::abx(O::GetUpval, 0, i as u32), shared),
            VOp::GetUpvalueRaw(i) => return self.produce(Insn::abx(O::GetUpvalRaw, 0, i as u32), shared),
            VOp::SetUpvalue(i) | VOp::InitUpvalue(i) => {
                let r = self.top_reg();
                let op = if matches!(op, VOp::SetUpvalue(_)) { O::SetUpval } else { O::InitUpval };
                return self.insn(Insn { op, a: r, b: i as u32, c: 0 });
            }
            VOp::CloseUpvalue(slot) => return self.abc(O::CloseUpval, slot as u32, 0, 0),
            VOp::GetGlobal(atom) => {
                let i = self.cold_atom(atom);
                return self.produce(Insn::abx(O::GetGlobal, 0, i), shared);
            }
            VOp::SetGlobal(atom) => {
                let i = self.cold_atom(atom);
                let r = self.top_reg();
                return self.effect(O::SetGlobal, r, i, 0, shared);
            }
            VOp::GetGlobalIC(ic) => return self.produce(Insn::abx(O::GetGlobalIC, 0, ic as u32), shared),
            VOp::SetGlobalIC(ic) => {
                let r = self.top_reg();
                return self.effect(O::SetGlobalIC, r, ic as u32, 0, shared);
            }
            VOp::ResolveGlobal(atom) => return self.global_read(global_read::RESOLVE, atom, shared),
            VOp::DeleteGlobal(atom) => return self.global_read(global_read::DELETE, atom, shared),
            VOp::TypeofGlobal(atom) => return self.global_read(global_read::TYPEOF, atom, shared),
            VOp::SetGlobalResolved(atom) => {
                let i = self.cold_atom(atom);
                let top = self.top();
                return self.store(1, shared, |e, value| Insn { op: O::SetGlobalResolved, a: value, b: e.reg(top - 1), c: i });
            }
            VOp::StoreAnnexBGlobal(atom) => return self.global_write(global_write::ANNEX_B_GLOBAL, atom, shared),
            VOp::StoreAnnexBEvalVar(atom) => return self.global_write(global_write::ANNEX_B_EVAL, atom, shared),
            VOp::InitGlobal(atom) => return self.global_write(global_write::INIT, atom, shared),
            VOp::LazyArguments(unmapped) => {
                self.mapped_params |= !unmapped;
                return self.produce(Insn::abc(O::LoadSpecial, 0, special::HOLE as u16, 0), shared);
            }
            VOp::BuildArguments(unmapped) => {
                if !unmapped {
                    self.mapped_params = true;
                }
                return self.produce(Insn::abc(O::BuildArguments, 0, unmapped as u16, 0), shared);
            }
            VOp::NewObject => return self.produce(Insn::abc(O::NewObject, 0, 0, 0), shared),
            VOp::SetPrototype => {
                let top = self.top();
                let (obj, proto) = (self.reg(top - 1), self.reg(top));
                self.pop_n(1);
                return self.effect(O::SetPrototype, obj, proto, 0, shared);
            }
            VOp::NewArray(n) => {
                let base = self.array_window(n);
                self.pop_n(n);
                let at = self.abc(O::NewArray, v(self.depth()), base, n);
                self.push_pos();
                return at;
            }
            VOp::GetProp(atom) => {
                let i = self.cold_atom(atom);
                return self.get_named(O::GetProp, i, shared);
            }
            VOp::GetPropIC(ic) => {
                if self.vs.last() == Some(&Src::This) {
                    self.pop_n(1);
                    return self.produce(Insn::abx(O::GetThisPropIC, 0, ic as u32), shared);
                }
                return self.get_named(O::GetPropIC, ic as u32, shared);
            }
            VOp::GetMethodIC(ic) => {
                let top = self.top();
                let at = if self.vs[top as usize] == Src::This {
                    self.pop_n(1);
                    self.effect(O::GetThisMethodIC, v(top), ic as u32, 0, shared)
                } else {
                    let obj = self.reg(top);
                    self.pop_n(1);
                    self.effect(O::GetMethodIC, v(top), obj, ic as u32, shared)
                };
                self.push_pos();
                self.push_pos();
                return at;
            }
            VOp::SetProp(atom) => {
                let i = self.cold_atom(atom);
                return self.set_named(O::SetProp, i, shared);
            }
            VOp::SetPropIC(ic) => {
                if self.vs[self.vs.len() - 2] == Src::This {
                    return self.store(1, shared, |_, value| Insn { op: O::SetThisPropIC, a: value, b: ic as u32, c: 0 });
                }
                return self.set_named(O::SetPropIC, ic as u32, shared);
            }
            VOp::SetThisPropIC(ic) => {
                return self.store(0, shared, |_, value| Insn { op: O::SetThisPropIC, a: value, b: ic as u32, c: 0 });
            }
            VOp::DeleteProp(atom) => {
                let i = self.cold_atom(atom);
                return self.get_named(O::DeleteProp, i, shared);
            }
            VOp::GetElem => return self.binary(O::GetElem, None, shared),
            VOp::DeleteElem => return self.binary(O::DeleteElem, None, shared),
            VOp::SetElem => {
                let top = self.top();
                return self.store(2, shared, |e, value| Insn { op: O::SetElem, a: e.reg(top - 2), b: e.reg(top - 1), c: value });
            }
            VOp::DefineProp(atom) => {
                let i = self.cold_atom(atom);
                return self.define_named(O::DefineProp, i, shared);
            }
            VOp::DefinePropIC(ic) => return self.define_named(O::DefinePropIC, ic as u32, shared),
            VOp::DefineMethod(atom, kind) => {
                // Window `[key fn]` above the stack.
                self.settle();
                let top = self.top();
                let target = self.reg(top - 1);
                let f = self.reg(top);
                let d = self.depth();
                self.max_depth = self.max_depth.max(d + 2);
                let i = self.cold_atom(atom);
                self.insn(Insn::abx(O::LoadKey, 0, i));
                self.ir.last_mut().expect("load").a = v(d);
                self.abc(O::Mov, v(d + 1), f, 0);
                self.pop_n(1);
                return self.effect(O::DefineMethod, target, v(d), method_kind_of(kind), shared);
            }
            VOp::DefineComputedMethod(kind) => return self.define_computed(O::DefineMethod, method_kind_of(kind), shared),
            VOp::DefineComputedProp(named) => return self.define_computed(O::DefineComputedProp, named as u32, shared),
            VOp::GetSuperProp(atom) => {
                let i = self.cold_atom(atom);
                return self.get_named(O::GetSuperProp, i, shared);
            }
            VOp::SetSuperProp(atom) => {
                let i = self.cold_atom(atom);
                return self.set_named(O::SetSuperProp, i, shared);
            }
            VOp::GetSuperBase => {
                let dst = self.fresh();
                let at = self.effect(O::ClassOp, dst, dst, class_op::SUPER_BASE as u32, shared);
                self.push_pos();
                return at;
            }
            VOp::GetSuperElem(keep) => {
                let window = self.window(3);
                let (sub, dst) = if keep { (super_elem::GET_KEEP_KEY, v(self.depth())) } else { (super_elem::GET, window) };
                if !keep {
                    self.pop_n(3);
                }
                self.max_depth = self.max_depth.max(self.depth() + 1);
                let at = self.effect(O::SuperElemOp, dst, window, sub as u32, shared);
                self.push_pos();
                return at;
            }
            VOp::SetSuperElem => return self.window_op(O::SuperElemOp, 4, super_elem::SET as u32, shared),
            VOp::DeleteSuper => return self.insn(Insn::abx(O::ThrowError, throw_error::DELETE_SUPER as u16, 0)),
            VOp::MakeClass(heritage) => {
                // `[heritage ctor]` -> `[ctor proto]`; without heritage the
                // window is `[ctor ctor]`.
                if heritage {
                    let window = self.window(2);
                    let d = self.depth();
                    self.max_depth = self.max_depth.max(d + 1);
                    let at = self.effect(O::MakeClass, v(d), window, 1, shared);
                    self.abc(O::Mov, v(d - 2), v(d - 1), 0);
                    self.abc(O::Mov, v(d - 1), v(d), 0);
                    return at;
                }
                let top = self.top();
                self.materialize(top);
                let d = self.depth();
                self.max_depth = self.max_depth.max(d + 1);
                self.abc(O::Mov, v(d), v(top), 0);
                let at = self.effect(O::MakeClass, v(d), v(top), 0, shared);
                self.push_pos();
                return at;
            }
            VOp::ApplyDecorator(flags) => return self.window_op(O::ApplyDecorator, 4, flags as u32, shared),
            VOp::RunDecorInitializers => return self.window_op(O::RunDecorInitializers, 3, 0, shared),
            VOp::Binary(op) => {
                let (opcode, bit) = match op {
                    BinOp::Add => (O::Add, None),
                    BinOp::Sub => (O::Sub, None),
                    BinOp::Mul => (O::Mul, None),
                    BinOp::Div => (O::Div, None),
                    BinOp::Rem => (O::Rem, None),
                    BinOp::Pow => (O::Pow, None),
                    BinOp::BitAnd => (O::BitAnd, Some(bit_imm::AND)),
                    BinOp::BitOr => (O::BitOr, Some(bit_imm::OR)),
                    BinOp::BitXor => (O::BitXor, Some(bit_imm::XOR)),
                    BinOp::Shl => (O::Shl, Some(bit_imm::SHL)),
                    BinOp::Shr => (O::Shr, Some(bit_imm::SHR)),
                    BinOp::UShr => (O::UShr, Some(bit_imm::USHR)),
                    BinOp::Eq => (O::Eq, None),
                    BinOp::Neq => (O::Neq, None),
                    BinOp::StrictEq => (O::StrictEq, None),
                    BinOp::StrictNeq => (O::StrictNeq, None),
                    BinOp::Lt => (O::Lt, None),
                    BinOp::Le => (O::Le, None),
                    BinOp::Gt => (O::Gt, None),
                    BinOp::Ge => (O::Ge, None),
                    BinOp::Instanceof => (O::Instanceof, None),
                    BinOp::In => (O::In, None),
                };
                return self.binary(opcode, bit, shared);
            }
            VOp::Neg => return self.unary(O::Neg, 0, shared),
            VOp::Pos => return self.unary(O::UnaryMisc, unary_misc::POS as u32, shared),
            VOp::Inc => return self.unary(O::IncDec, inc_dec::INC as u32, shared),
            VOp::Dec => return self.unary(O::IncDec, inc_dec::DEC as u32, shared),
            VOp::BitNot => return self.unary(O::UnaryMisc, unary_misc::BIT_NOT as u32, shared),
            VOp::ToNumeric => return self.unary(O::UnaryMisc, unary_misc::TO_NUMERIC as u32, shared),
            VOp::Not => return self.unary(O::UnaryMisc, unary_misc::NOT as u32, shared),
            VOp::Typeof => return self.unary(O::UnaryMisc, unary_misc::TYPEOF as u32, shared),
            VOp::JumpIfFalse => return self.cond_jump(O::JmpFalse, Some(false)),
            VOp::JumpIfTrue => return self.cond_jump(O::JmpTrue, Some(true)),
            VOp::JumpIfNullish => return self.cond_jump(O::JmpNullish, None),
            VOp::JumpIfNotNullish => return self.cond_jump(O::JmpNotNullish, None),
            VOp::JumpIfNotUndefined => return self.cond_jump(O::JmpNotUndef, None),
            VOp::Throw => {
                let r = self.top_reg();
                self.pop_n(1);
                return self.abc(O::Throw, r, 0, 0);
            }
            VOp::ThrowInvalidLhs => return self.insn(Insn::abx(O::ThrowError, throw_error::INVALID_LHS as u16, 0)),
            VOp::ThrowConstAssign(atom) => {
                let i = self.cold_atom(atom);
                return self.insn(Insn::abx(O::ThrowError, throw_error::CONST_ASSIGN as u16, i));
            }
            VOp::MissingDelegateThrow => {
                return self.insn(Insn::abx(O::ThrowError, throw_error::MISSING_DELEGATE_THROW as u16, 0));
            }
            VOp::MakeClosure(child) => return self.produce(Insn::abx(O::MakeClosure, 0, child), shared),
            VOp::Call(argc) => return self.call(O::Call, O::CallSpread, argc, shared),
            VOp::TailCall(argc) => return self.call(O::TailCall, O::TailCallSpread, argc, shared),
            VOp::Construct(argc) => return self.call(O::Construct, O::ConstructSpread, argc, shared),
            VOp::SuperCall(argc) => return self.call(O::SuperCall, O::SuperCallSpread, argc, shared),
            VOp::SuperCallForward => return self.call_window(O::SuperCallForward, 2, 0, shared),
            VOp::ForwardCall(slot) => {
                self.flush_slot(slot);
                return self.call_window(O::ForwardCall, 4, slot as u32, shared);
            }
            VOp::DirectEval { site, argc, tail } => {
                let (op, spread) = if tail {
                    (O::TailDirectEval, O::TailDirectEvalSpread)
                } else {
                    (O::DirectEval, O::DirectEvalSpread)
                };
                let at = self.call(op, spread, argc, shared);
                self.eval_sites.push((at as u32, site));
                return at;
            }
            VOp::Return => {
                if self.vs.last() == Some(&Src::Const(Konst::Special(special::UNDEFINED))) {
                    self.pop_n(1);
                    return self.abc(O::RetUndef, 0, 0, 0);
                }
                let r = self.top_reg();
                self.pop_n(1);
                return self.abc(O::Ret, r, 0, 0);
            }
            VOp::NewPrivateKey(atom) => {
                let i = self.cold_atom(atom);
                return self.produce(Insn::abx(O::NewPrivateKey, 0, i), shared);
            }
            VOp::PushKey(atom) => {
                let i = self.cold_atom(atom);
                return self.produce(Insn::abx(O::LoadKey, 0, i), shared);
            }
            VOp::DefinePrivate => return self.define_field(private_op::DEFINE_FIELD, shared),
            VOp::DefinePrivateAccessor(kind) => {
                let sub = match kind {
                    1 => private_op::DEFINE_GETTER,
                    2 => private_op::DEFINE_SETTER,
                    _ => private_op::DEFINE_METHOD,
                };
                return self.define_field(sub, shared);
            }
            VOp::DefineField(named) => {
                let sub = if named { private_op::DEFINE_PUBLIC_NAMED } else { private_op::DEFINE_PUBLIC };
                return self.define_field(sub, shared);
            }
            VOp::GetPrivate => return self.window_op(O::PrivateOp, 2, private_op::GET as u32, shared),
            VOp::SetPrivate => return self.window_op(O::PrivateOp, 3, private_op::SET as u32, shared),
            VOp::HasPrivate => {
                // `[key obj]`: the window is `[obj key]`.
                self.swap();
                return self.window_op(O::PrivateOp, 2, private_op::HAS as u32, shared);
            }
            VOp::SetHome => {
                let top = self.top();
                let (home, f) = (self.reg(top - 1), self.reg(top));
                return self.abc(O::ClassOp, home, f, class_op::SET_HOME as u32);
            }
            VOp::AttachFieldInit => {
                let top = self.top();
                let (ctor, init) = (self.reg(top - 2), self.reg(top));
                self.pop_n(1);
                return self.abc(O::ClassOp, ctor, init, class_op::ATTACH_FIELD_INIT as u32);
            }
            VOp::GetSuperCtor => return self.unary(O::ClassOp, class_op::SUPER_CTOR as u32, shared),
            VOp::BindThisLocal(slot) => {
                let r = self.top_reg();
                self.flush_slot(slot);
                return self.abc(O::ClassOp, slot as u32, r, class_op::BIND_THIS as u32);
            }
            VOp::BindThisUpvalue(i) => {
                let r = self.top_reg();
                return self.insn(Insn { op: O::BindThisUpval, a: r, b: i as u32, c: 0 });
            }
            VOp::InitInstanceFields => {
                let top = self.top();
                let (this, ctor) = (self.reg(top - 1), self.reg(top));
                self.pop_n(1);
                return self.effect(O::ClassOp, this, ctor, class_op::INIT_INSTANCE_FIELDS as u32, shared);
            }
            VOp::ForInInit => return self.unary(O::ForInInit, 0, shared),
            VOp::InitEvalEnv(slot) => {
                self.flush_slot(slot);
                return self.abc(O::InitEvalEnv, slot as u32, 0, 0);
            }
            VOp::DeclareEvalVar(atom) => {
                let i = self.cold_atom(atom);
                return self.insn(Insn::abx(O::DeclareEvalVar, 0, i));
            }
            VOp::GetDynamic(i) => return self.dynamic(dynamic_op::GET, i, shared),
            VOp::TypeofDynamic(i) => return self.dynamic(dynamic_op::TYPEOF, i, shared),
            VOp::DeleteDynamic(i) => return self.dynamic(dynamic_op::DELETE, i, shared),
            VOp::ResolveWith(i) => return self.dynamic(dynamic_op::RESOLVE_WITH, i, shared),
            VOp::SetDynamic(i) => {
                let r = self.top_reg();
                return self.effect(O::DynamicOp, r, dynamic_op::SET as u32, i as u32, shared);
            }
            VOp::GetDynamicCall(i) => {
                let dst = self.fresh();
                self.max_depth = self.max_depth.max(self.depth() + 2);
                let at = self.effect(O::DynamicPairOp, dst, dynamic_pair::GET_CALL as u32, i as u32, shared);
                self.push_pos();
                self.push_pos();
                return at;
            }
            VOp::GetResolved(i) => {
                let env = self.window(1);
                self.max_depth = self.max_depth.max(self.depth() + 1);
                let at = self.effect(O::DynamicPairOp, env, dynamic_pair::GET_RESOLVED as u32, i as u32, shared);
                self.push_pos();
                return at;
            }
            VOp::SetResolved(i) => {
                let pair = self.window(2);
                self.pop_n(2);
                let at = self.effect(O::DynamicPairOp, pair, dynamic_pair::SET_RESOLVED as u32, i as u32, shared);
                self.push_pos();
                return at;
            }
            VOp::IteratorRest => {
                let pair = self.pair();
                self.pop_n(2);
                return self.produce(Insn { op: O::IteratorRest, a: 0, b: pair, c: 0 }, shared);
            }
            VOp::CheckDefined => return self.unary(O::Convert, convert::CHECK_DEFINED as u32, shared),
            VOp::RestArgs(start) => return self.produce(Insn::abx(O::RestArgs, 0, start as u32), shared),
            VOp::CopyDataProps(count) => {
                let target = self.reg(self.top() - 1 - count as u32);
                let window = self.window(count as u32 + 1);
                self.pop_n(count as u32 + 1);
                return self.effect(O::CopyDataProps, target, window, count as u32, shared);
            }
            VOp::ArrayPush => return self.append(array_append::VALUE, shared),
            VOp::ArrayPushHole => {
                let arr = self.top_reg();
                return self.abc(O::ArrayAppend, arr, arr, array_append::HOLE as u32);
            }
            VOp::ArraySpread => return self.append(array_append::SPREAD, shared),
            VOp::TaggedTemplate(i) => return self.produce(Insn::abx(O::TaggedTemplate, 0, i), shared),
            VOp::ToString => return self.unary(O::Convert, convert::TO_STRING as u32, shared),
            VOp::ToPropertyKey => return self.unary(O::Convert, convert::TO_PROPERTY_KEY as u32, shared),
            VOp::ToObject => return self.unary(O::Convert, convert::TO_OBJECT as u32, shared),
            VOp::CheckIteratorObject => return self.unary(O::Convert, convert::CHECK_ITERATOR_RESULT as u32, shared),
            VOp::ToElemKey => {
                let top = self.top();
                let (obj, key) = (self.reg(top - 1), self.reg(top));
                self.pop_n(1);
                let at = self.effect(O::ToElemKey, v(top), obj, key, shared);
                self.push_pos();
                return at;
            }
            VOp::SuspendStart => {
                // The first `next()` resumes here and its argument is dropped.
                let d = self.depth();
                self.max_depth = self.max_depth.max(d + 1);
                return self.effect(O::Suspend, v(d), v(d), suspend::START as u32, shared);
            }
            VOp::Yield => return self.unary(O::Suspend, suspend::YIELD as u32, shared),
            VOp::YieldDelegate => return self.unary(O::Suspend, suspend::YIELD_DELEGATE as u32, shared),
            VOp::Await => return self.unary(O::Suspend, suspend::AWAIT as u32, shared),
            VOp::GetIterator | VOp::GetAsyncIterator => {
                let top = self.top();
                let src = self.reg(top);
                self.pop_n(1);
                let at = self.effect(O::GetIterator, v(top), src, matches!(op, VOp::GetAsyncIterator) as u32, shared);
                self.push_pos();
                self.push_pos();
                return at;
            }
            VOp::IteratorNext => {
                let pair = self.pair();
                let d = self.depth();
                self.max_depth = self.max_depth.max(d + 2);
                let at = self.effect(O::IteratorNext, v(d), pair, 0, shared);
                self.push_pos();
                self.push_pos();
                return at;
            }
            VOp::IteratorClose(throwing) => {
                let r = self.top_reg();
                self.pop_n(1);
                return self.effect(O::IteratorClose, r, throwing as u32, 0, shared);
            }
            VOp::UsingInit(slot) => {
                self.flush_slot(slot);
                return self.abc(O::UsingOp, slot as u32, slot as u32, using_op::INIT as u32);
            }
            VOp::UsingAdd(slot, is_async) => {
                let r = self.top_reg();
                let sub = if is_async { using_op::ADD_ASYNC } else { using_op::ADD };
                return self.effect(O::UsingOp, slot as u32, r, sub as u32, shared);
            }
            VOp::DisposeNext(slot) => {
                let dst = self.fresh();
                self.max_depth = self.max_depth.max(self.depth() + 2);
                let at = self.effect(O::DisposeOp, dst, slot as u32, dispose_op::NEXT as u32, shared);
                self.push_pos();
                self.push_pos();
                return at;
            }
            VOp::DisposeMerge(kind) => {
                let thrown = self.top_reg();
                self.pop_n(1);
                self.flush_slot(kind);
                self.flush_slot(kind + 1);
                return self.abc(O::DisposeOp, kind as u32, thrown, dispose_op::MERGE as u32);
            }
            VOp::ImportMeta => return self.produce(Insn::abc(O::ImportMeta, 0, 0, 0), shared),
            VOp::DynamicImport(flags) => {
                let with_options = flags & rb::import_flags::HAS_OPTIONS != 0;
                if !with_options {
                    self.push(Src::Const(Konst::Special(special::UNDEFINED)));
                }
                return self.window_op(O::DynamicImport, 2, flags as u32, shared);
            }
        }
        self.ir.len().wrapping_sub(1)
    }

    fn special(&mut self, s: u8) -> usize {
        let dst = self.fresh();
        let at = self.abc(Opcode::LoadSpecial, dst, s as u32, 0);
        self.push_pos();
        at
    }

    /// Emits `insn` with `a` = a new entry's register.
    fn produce(&mut self, mut insn: Insn, shared: &dyn Fn(u16) -> bool) -> usize {
        insn.a = self.fresh();
        self.max_depth = self.max_depth.max(self.depth() + 1);
        let at = self.effect(insn.op, insn.a, insn.b, insn.c, shared);
        self.push_pos();
        at
    }

    /// `r[top] = op(top, c)`
    fn unary(&mut self, op: Opcode, c: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        let top = self.top();
        let src = self.reg(top);
        self.pop_n(1);
        let at = self.effect(op, v(top), src, c, shared);
        self.push_pos();
        at
    }

    /// `[a b] -> [a op b]`. Select a constant or immediate right operand
    /// before materializing the registers, including the special bitwise forms.
    fn binary(&mut self, opcode: Opcode, bit: Option<u8>, shared: &dyn Fn(u16) -> bool) -> usize {
        use Opcode as O;
        let top = self.top();
        let immediate = match (opcode, bit, self.vs[top as usize]) {
            (O::Add, _, Src::Const(Konst::I16(n))) if i8::try_from(n).is_ok() => Some((O::AddI8, n as i8 as u8 as u32)),
            (O::Add, _, Src::Const(Konst::K(k))) if k < u16::MAX as u32 => Some((O::AddK, k)),
            (_, Some(kind), Src::Const(Konst::I16(n))) if (0..32).contains(&n) => {
                Some((O::BitImm, bit_imm::pack(kind, n as u8) as u32))
            }
            (O::BitAnd, _, Src::Const(Konst::I16(n))) => Some((O::BitAndK, self.num_const(n as f64))),
            (O::BitAnd, _, Src::Const(Konst::K(k))) if k < u16::MAX as u32 => Some((O::BitAndK, k)),
            _ => None,
        };
        let a = self.reg(top - 1);
        let (op, b) = immediate.unwrap_or_else(|| (opcode, self.reg(top)));
        self.pop_n(2);
        let at = self.effect(op, v(top - 1), a, b, shared);
        self.push_pos();
        at
    }

    /// `[obj] -> [obj.name]`
    fn get_named(&mut self, op: Opcode, c: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        self.unary(op, c, shared)
    }

    /// `[obj value] -> [value]`
    fn set_named(&mut self, op: Opcode, c: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        let top = self.top();
        self.store(1, shared, |e, value| Insn { op, a: e.reg(top - 1), b: value, c })
    }

    /// `[obj value] -> [obj]`
    fn define_named(&mut self, op: Opcode, c: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        let top = self.top();
        let (obj, value) = (self.reg(top - 1), self.reg(top));
        self.pop_n(1);
        self.effect(op, obj, value, c, shared)
    }

    fn global_read(&mut self, sub: u8, atom: Atom, shared: &dyn Fn(u16) -> bool) -> usize {
        let i = self.cold_atom(atom);
        self.produce(Insn { op: Opcode::GlobalRead, a: 0, b: sub as u32, c: i }, shared)
    }

    fn global_write(&mut self, sub: u8, atom: Atom, shared: &dyn Fn(u16) -> bool) -> usize {
        let i = self.cold_atom(atom);
        let r = self.top_reg();
        self.effect(Opcode::GlobalWrite, r, sub as u32, i, shared)
    }

    fn dynamic(&mut self, sub: u8, i: u16, shared: &dyn Fn(u16) -> bool) -> usize {
        self.produce(Insn { op: Opcode::DynamicOp, a: 0, b: sub as u32, c: i as u32 }, shared)
    }

    fn append(&mut self, sub: u8, shared: &dyn Fn(u16) -> bool) -> usize {
        let top = self.top();
        let (arr, value) = (self.reg(top - 1), self.reg(top));
        self.pop_n(1);
        self.effect(Opcode::ArrayAppend, arr, value, sub as u32, shared)
    }

    /// `[w0 .. wn-1] -> [result]` over a window of `n` registers.
    fn window_op(&mut self, op: Opcode, n: u32, c: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        let window = self.window(n);
        self.pop_n(n);
        let at = self.effect(op, window, window, c, shared);
        self.push_pos();
        at
    }

    fn define_computed(&mut self, op: Opcode, flags: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        let target = self.reg(self.top() - 2);
        let window = self.window(2);
        self.pop_n(2);
        self.effect(op, target, window, flags, shared)
    }

    /// `[object key value] -> [object]`. The object stays on the stack.
    fn define_field(&mut self, sub: u8, shared: &dyn Fn(u16) -> bool) -> usize {
        let window = self.window(3);
        self.pop_n(2);
        self.effect(Opcode::PrivateOp, window, window, sub as u32, shared)
    }

    fn call(&mut self, op: Opcode, spread: Opcode, argc: Option<u16>, shared: &dyn Fn(u16) -> bool) -> usize {
        match argc {
            Some(n) => self.call_window(op, n as u32 + 2, n as u32, shared),
            None => self.call_window(spread, 3, 0, shared),
        }
    }

    fn call_window(&mut self, op: Opcode, n: u32, operand: u32, shared: &dyn Fn(u16) -> bool) -> usize {
        let window = self.window(n);
        self.pop_n(n);
        let tail_eval = matches!(op, Opcode::TailDirectEval | Opcode::TailDirectEvalSpread);
        if !tail_eval {
            if let Some((start, end)) = self.pending_callee.take() {
                self.callees.push((self.ir.len() as u32, start, end));
            }
        }
        if tail_eval || matches!(op, Opcode::TailCall | Opcode::TailCallSpread) {
            return self.effect(op, 0, window, operand, shared);
        }
        let at = self.effect(op, window, window, operand, shared);
        self.push_pos();
        at
    }

    fn swap(&mut self) {
        self.settle();
        let n = self.vs.len();
        let (x, y) = (self.vs[n - 2], self.vs[n - 1]);
        let (lo, hi) = (v(n as u32 - 2), v(n as u32 - 1));
        if y == Src::Reg(hi) {
            if x == Src::Reg(lo) {
                self.uses_scratch = true;
                self.abc(Opcode::Mov, SCRATCH, hi, 0);
                self.abc(Opcode::Mov, hi, lo, 0);
                self.abc(Opcode::Mov, lo, SCRATCH, 0);
                return;
            }
            self.abc(Opcode::Mov, lo, hi, 0);
            self.vs[n - 2] = Src::Reg(lo);
            self.vs[n - 1] = x;
            return;
        }
        if x == Src::Reg(lo) && y != x {
            // `x` leaves the register the entry below the top loads into.
            self.abc(Opcode::Mov, hi, lo, 0);
            self.vs[n - 2] = y;
            self.vs[n - 1] = Src::Reg(hi);
            return;
        }
        self.vs.swap(n - 2, n - 1);
    }

    fn set_local(&mut self, slot: u16, shared: &dyn Fn(u16) -> bool) {
        if self.retarget_stored(slot, shared) {
            return;
        }
        let top = self.top();
        let pos = v(top);
        let producer = self.ir.len() > self.block_start
            && self.vs[top as usize] == Src::Reg(pos)
            && self.ir.last().is_some_and(|i| i.a == pos && retargetable(i.op));
        if producer {
            let mut insn = self.ir.pop().expect("producer");
            self.flush_slot(slot);
            if insn.op == Opcode::IncDec && insn.b == slot as u32 && insn.c <= inc_dec::DEC as u32 {
                insn = self.step_in_place(slot as u32, insn.c);
            } else {
                insn.a = slot as u32;
            }
            self.ir.push(insn);
            self.vs[top as usize] = Src::Reg(slot as u32);
            return;
        }
        self.flush_slot(slot);
        match self.vs[top as usize] {
            Src::Reg(r) if r == slot as u32 => {}
            Src::Reg(r) => {
                self.abc(Opcode::Mov, slot as u32, r, 0);
            }
            Src::Const(k) => self.load_const(slot as u32, k),
            Src::This => {
                self.abc(Opcode::LoadSpecial, slot as u32, special::THIS as u32, 0);
            }
        }
    }

    /// The instruction that steps local `slot` (`INC` or `DEC`). The copy just
    /// made of the operand that reads it becomes part of it.
    fn step_in_place(&mut self, slot: u32, step: u32) -> Insn {
        if self.ir.len() > self.block_start {
            if let Some(&Insn { op: Opcode::Mov, a, b, .. }) = self.ir.last() {
                if b == slot && a & VREG != 0 {
                    self.ir.pop();
                    return Insn { op: Opcode::IncDec, a, b: slot, c: step + inc_dec::KEEP_INC as u32 };
                }
            }
        }
        Insn { op: Opcode::IncDec, a: slot, b: slot, c: step }
    }

    /// `x = o[k] = a + b`: the sum's instruction writes `x`, which the store
    /// then reads. Nothing may see that `x` changed before the store ran:
    /// no closure (`shared`) and no handler, should the store throw.
    fn retarget_stored(&mut self, slot: u16, shared: &dyn Fn(u16) -> bool) -> bool {
        let (top, n) = (self.top(), self.ir.len());
        let Src::Reg(r) = self.vs[top as usize] else { return false };
        // A register above the entry's own belongs to the store's operand alone.
        if r & VREG == 0 || (r & REG_MASK) <= top || n < self.block_start + 2 {
            return false;
        }
        if !self.active.is_empty() || self.reachable(slot as u32, shared) {
            return false;
        }
        let (producer, store) = (self.ir[n - 2], self.ir[n - 1]);
        let dst = slot as u32;
        let moved = match store {
            Insn { op: Opcode::SetElem, a, b, c } if c == r && a != dst && b != dst => Insn { c: dst, ..store },
            Insn { op: Opcode::SetPropIC, a, b, .. } if b == r && a != dst => Insn { b: dst, ..store },
            Insn { op: Opcode::SetThisPropIC, a, .. } if a == r => Insn { a: dst, ..store },
            _ => return false,
        };
        if producer.a != r || !retargetable(producer.op) {
            return false;
        }
        self.ir.truncate(n - 2);
        self.flush_slot(slot);
        self.ir.extend([Insn { a: dst, ..producer }, moved]);
        self.vs[top as usize] = Src::Reg(dst);
        true
    }

    // ---- encoding ----

    /// Sends each jump to where it ends up: past nops and unconditional
    /// jumps, with a jump to a back-edge or a return becoming one. Those two
    /// can throw (out of fuel, a derived constructor's result), so only a
    /// function without protected regions copies them.
    fn thread_jumps(&self, ir: &mut [Insn]) {
        let nop = |i: &Insn| i.op == Opcode::Mov && i.a == i.b;
        let copy = self.regions.is_empty();
        for i in 0..ir.len() {
            let Some(mut t) = target_of(&ir[i]).map(|t| t as usize) else { continue };
            if t <= i {
                continue;
            }
            while let Some(next) = ir.get(t) {
                if nop(next) {
                    t += 1;
                } else if next.op == Opcode::Jmp {
                    t = next.b as usize;
                } else {
                    break;
                }
            }
            if ir[i].op == Opcode::Jmp {
                if ir[i + 1..t].iter().all(nop) {
                    ir[i] = Insn::abc(Opcode::Mov, 0, 0, 0);
                    continue;
                }
                match ir.get(t).copied() {
                    Some(back @ Insn { op: Opcode::JmpBack, b, .. }) if copy && b as usize <= i => {
                        ir[i] = back;
                        continue;
                    }
                    Some(ret @ Insn { op: Opcode::Ret | Opcode::RetUndef, .. }) if copy => {
                        ir[i] = ret;
                        continue;
                    }
                    _ => {}
                }
            }
            set_target(&mut ir[i], t as u32);
        }
    }

    /// Encodes the function: `locals` registers below the operand stack.
    pub fn encode(&mut self, locals: u16) -> Result<Encoded, &'static str> {
        let operands = locals as u32 + self.const_regs.len() as u32;
        let scratch = operands + self.max_depth;
        let mut frame = scratch + self.uses_scratch as u32;
        let map = |r: u32| -> u32 {
            if r & SCRATCH != 0 {
                scratch
            } else if r & VREG != 0 {
                operands + (r & REG_MASK)
            } else if r & KREG != 0 {
                locals as u32 + (r & REG_MASK)
            } else {
                r
            }
        };
        let mut ir = std::mem::take(&mut self.ir);
        self.thread_jumps(&mut ir);
        for insn in &mut ir {
            let (shape, c) = (insn.op.shape(), insn.c);
            for (kind, field) in [(shape.a, &mut insn.a), (shape.b, &mut insn.b), (shape.c, &mut insn.c)] {
                // The frame holds an operand's whole window, also the tail
                // some of the opcode's operations leave unused.
                let count = match kind {
                    Operand::Regs(n) => n as u32,
                    Operand::RegsPlusC(n) => n as u32 + c,
                    _ => continue,
                };
                *field = map(*field);
                frame = frame.max(*field + count);
            }
        }
        let frame_size = u16::try_from(frame).map_err(|_| "Too many local variables in one function")?;
        let n = ir.len();
        // Form per instruction: 0 narrow, 1 wide, 2 expanded; never shrinks.
        let mut form = vec![0u8; n];
        let mut first = vec![0u32; n + 1];
        loop {
            let mut pc = 0u32;
            for i in 0..n {
                first[i] = pc;
                pc += size(&ir[i], form[i], scratch);
            }
            first[n] = pc;
            let mut grew = false;
            for i in 0..n {
                let need = needed_form(&ir[i], &first, i);
                if need > form[i] {
                    form[i] = need;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        let mut ops = Vec::with_capacity(first[n] as usize);
        for i in 0..n {
            emit_insn(&ir[i], form[i], &first, i, scratch, &mut ops);
            debug_assert_eq!(ops.len() as u32, first[i + 1], "encoded size of {:?}", ir[i]);
        }
        let mut ranges: Vec<(u32, ExceptionHandler)> = Vec::new();
        for region in &self.regions {
            let (val_reg, kind_reg) = match region.handler {
                Handler::Catch => (map(v(region.depth)), NO_REG as u32),
                Handler::Finally => (map(v(region.depth)), map(v(region.depth + 1))),
                Handler::FinallyIn { value, kind } => (value as u32, kind as u32),
            };
            for &(start, end) in &region.ranges {
                let (start_pc, end_pc) = (first[start as usize], first[end as usize]);
                if start_pc < end_pc {
                    ranges.push((
                        region.level,
                        ExceptionHandler {
                            start_pc,
                            end_pc,
                            handler_pc: first[region.handler_ir as usize],
                            val_reg: val_reg as u16,
                            kind_reg: kind_reg as u16,
                        },
                    ));
                }
            }
        }
        ranges.sort_by_key(|&(level, h)| (std::cmp::Reverse(level), h.start_pc));
        self.ir = ir;
        let const_regs = self.const_regs.iter().map(|&k| match k {
            Konst::I16(n) => JsValue::from_i32(n as i32),
            Konst::K(i) => self.consts[i as usize],
            Konst::Special(special::NULL) => JsValue::NULL,
            Konst::Special(special::TRUE) => JsValue::TRUE,
            Konst::Special(special::FALSE) => JsValue::FALSE,
            Konst::Special(special::HOLE) => JsValue::HOLE,
            Konst::Special(_) => JsValue::UNDEFINED,
        });
        Ok(Encoded {
            ops: ops.into_boxed_slice(),
            frame_size,
            const_regs: const_regs.collect(),
            handlers: ranges.into_iter().map(|(_, h)| h).collect(),
            first,
        })
    }
}

/// `DefineMethod` kinds: `method_kind` plus `ENUMERABLE` for object literals.
fn method_kind_of(kind: u8) -> u32 {
    let base = (kind & 0x7f) as u32;
    if kind & 0x80 != 0 { base + method_kind::ENUMERABLE as u32 } else { base }
}

fn const_truth(k: Konst) -> Option<bool> {
    match k {
        Konst::I16(n) => Some(n != 0),
        Konst::Special(s) => match s {
            special::TRUE => Some(true),
            special::FALSE | special::NULL | special::UNDEFINED => Some(false),
            _ => None,
        },
        Konst::K(_) => None,
    }
}

/// Words of `insn` in `form`.
fn size(insn: &Insn, form: u8, scratch: u32) -> u32 {
    if insn.op == Opcode::Mov && insn.a == insn.b {
        return 0;
    }
    match form {
        0 => 1,
        1 => 3,
        _ => expansion(insn, scratch).iter().map(|(i, f)| size(i, *f, scratch)).sum(),
    }
}

/// `insn`, at IR index `i` and `words` long, with its jump distance in place
/// of its IR target.
fn with_distance(insn: &Insn, first: &[u32], i: usize, words: u32) -> Insn {
    let Some(field) = jump_field(insn.op) else { return *insn };
    let target = first[target_of(insn).expect("jump") as usize] as i64;
    let next = first[i] as i64 + words as i64;
    let shape = insn.op.shape();
    let kind = if field == 1 { shape.b } else { shape.c };
    let distance = match kind {
        Operand::Back => next - target,
        _ => target - next,
    };
    let value = distance as i32 as u32;
    if field == 1 { Insn { b: value, ..*insn } } else { Insn { c: value, ..*insn } }
}

/// The operands (jump distance included) fit the narrow or the wide encoding.
fn fits(insn: &Insn, wide: bool) -> bool {
    if !wide {
        return insn.fits_narrow();
    }
    let half = |v: u32| v <= 0xffff;
    match insn.op.format() {
        Format::ABC => half(insn.a) && half(insn.b) && half(insn.c),
        Format::ABx | Format::AsBx => half(insn.a),
        Format::SJ => true,
    }
}

fn needed_form(insn: &Insn, first: &[u32], i: usize) -> u8 {
    if insn.op == Opcode::Mov && insn.a == insn.b {
        0
    } else if jump_field(insn.op).is_none() {
        if insn.fits_narrow() { 0 } else { 1 }
    } else if fits(&with_distance(insn, first, i, 1), false) {
        0
    } else if fits(&with_distance(insn, first, i, 3), true) {
        1
    } else {
        2
    }
}

/// A jump whose distance fits no field, as a short sequence (each part
/// with its form). The last part is the far jump to the original target.
fn expansion(insn: &Insn, scratch: u32) -> Vec<(Insn, u8)> {
    use Opcode::*;
    let part = |i: Insn| (i, if i.fits_narrow() { 0 } else { 1 });
    match insn.op {
        IncJmpBackLt | IncJmpBackLe => {
            let cmp = if insn.op == IncJmpBackLt { JmpFalseLt } else { JmpFalseLe };
            vec![
                part(Insn { op: IncDec, a: insn.a, b: insn.a, c: inc_dec::INC as u32 }),
                part(Insn { op: cmp, a: insn.a, b: insn.b, c: 3 }),
                (Insn::sj(JmpBack, 0), 1),
            ]
        }
        DecJmpBackGe0 => vec![
            part(Insn { op: IncDec, a: insn.a, b: insn.a, c: inc_dec::DEC as u32 }),
            part(Insn { op: LoadI16, a: scratch, b: 0, c: 0 }),
            part(Insn { op: JmpFalseGe, a: insn.a, b: scratch, c: 3 }),
            (Insn::sj(JmpBack, 0), 1),
        ],
        // A forward compare or `ForInNext`: the condition skips one word to
        // the far jump, the other path jumps over it.
        _ => vec![part(Insn { c: 1, ..*insn }), (Insn::sj(Jmp, 3), 0), (Insn::sj(Jmp, 0), 1)],
    }
}

fn emit_insn(insn: &Insn, form: u8, first: &[u32], i: usize, scratch: u32, out: &mut Vec<RegOp>) {
    if insn.op == Opcode::Mov && insn.a == insn.b {
        return;
    }
    match form {
        0 => with_distance(insn, first, i, 1).encode(out),
        1 => with_distance(insn, first, i, 3).encode_wide(out),
        _ => {
            let target = first[target_of(insn).expect("jump") as usize] as i64;
            let parts = expansion(insn, scratch);
            let last = parts.len() - 1;
            for (k, (mut part, f)) in parts.into_iter().enumerate() {
                if k == last {
                    let next = out.len() as i64 + 3;
                    part.b = (target - next) as i32 as u32;
                }
                if f == 0 { part.encode(out) } else { part.encode_wide(out) }
            }
        }
    }
}

/// The names nested functions of `node`, whose parameters and body these
/// are, capture, and whether a direct `eval` can reach every name.
pub(crate) fn shared_names(ast: &Ast, node: &FuncNode, params: &[Pattern], body: &[StmtId]) -> SharedNames {
    let mut walk = Walk { ast, out: SharedNames::default(), work: Vec::new() };
    walk.out.all = node.has_direct_eval();
    walk.out.loose.extend(node.name.into_iter().chain([Atom::ARGUMENTS]));
    for p in params {
        walk.pattern(p, false);
    }
    walk.work.extend(body.iter().map(|&s| (Item::Stmt(s), false)));
    while let Some((item, nested)) = walk.work.pop() {
        if walk.out.all {
            break;
        }
        match item {
            Item::Stmt(s) => walk.stmt(s, nested),
            Item::Expr(e) => walk.expr(e, nested),
            Item::Func(f) => walk.func(f, nested),
        }
    }
    walk.out
}

enum Item {
    Stmt(StmtId),
    Expr(ExprId),
    Func(FuncNodeId),
}

/// Items carry `nested`: inside a nested function, where only a direct
/// `eval` matters (the nested function's free names include its own
/// children's).
struct Walk<'a> {
    ast: &'a Ast,
    out: SharedNames,
    work: Vec<(Item, bool)>,
}

impl Walk<'_> {
    fn func(&mut self, f: FuncNodeId, nested: bool) {
        let node = self.ast.func(f);
        if !nested {
            self.out.names.extend(node.free().iter().copied());
            // A declaration binds its name here.
            self.out.loose.extend(node.name);
        }
        if node.has_direct_eval() {
            self.out.all = true;
            return;
        }
        if let FuncCode::Parsed { params, body, .. } = &node.code {
            for p in params {
                self.pattern(p, true);
            }
            self.work.extend(body.iter().map(|&s| (Item::Stmt(s), true)));
        }
    }

    fn class(&mut self, c: ClassNodeId, nested: bool) {
        let class = self.ast.class(c);
        if !nested {
            self.out.loose.extend(class.name);
        }
        let w = &mut self.work;
        w.push((Item::Func(class.ctor), nested));
        w.extend(class.initializers.iter().flatten().map(|&f| (Item::Func(f), nested)));
        w.extend(class.superclass.map(|e| (Item::Expr(e), nested)));
        w.extend(class.decorators.iter().map(|&e| (Item::Expr(e), nested)));
        for m in &class.members {
            w.extend(m.func.map(|f| (Item::Func(f), nested)));
            w.extend(m.setter.map(|f| (Item::Func(f), nested)));
            w.extend(m.computed.map(|e| (Item::Expr(e), nested)));
            w.extend(m.value.map(|e| (Item::Expr(e), nested)));
            w.extend(m.decorators.iter().map(|&e| (Item::Expr(e), nested)));
        }
    }

    /// `name` is bound or assigned the value of `e`.
    fn bound(&mut self, name: Atom, e: ExprId, nested: bool) {
        if !nested && !self.primitive(e, 8) {
            self.out.loose.insert(name);
        }
    }

    /// The assignment target `e` may get any value.
    fn loose(&mut self, e: ExprId, nested: bool) {
        if let (Expr::Ident(name), false) = (self.ast.expr(e), nested) {
            self.out.loose.insert(*name);
        }
    }

    /// `e` evaluates to a primitive other than a symbol, whatever its
    /// operands are; looks `depth` levels deep.
    fn primitive(&self, e: ExprId, depth: u32) -> bool {
        let Some(depth) = depth.checked_sub(1) else { return false };
        match self.ast.expr(e) {
            Expr::Num(_) | Expr::BigInt(_) | Expr::Str(_) | Expr::StrUtf16(_) | Expr::Null | Expr::True | Expr::False
            | Expr::Unary(..) | Expr::Update(..) | Expr::Binary(..) | Expr::HasPrivate(..) | Expr::Assign(Some(_), ..) => true,
            Expr::Template(t) => t.tag.is_none(),
            Expr::Assign(None, _, x) => self.primitive(*x, depth),
            Expr::Cond(_, a, b) | Expr::Logical(_, a, b) => self.primitive(*a, depth) && self.primitive(*b, depth),
            _ => false,
        }
    }

    fn pattern(&mut self, p: &Pattern, nested: bool) {
        match p {
            Pattern::Name(name) => {
                if !nested {
                    self.out.loose.insert(*name);
                }
            }
            Pattern::Target(e) => {
                self.loose(*e, nested);
                self.work.push((Item::Expr(*e), nested));
            }
            Pattern::Default(inner, e) => {
                self.work.push((Item::Expr(*e), nested));
                self.pattern(inner, nested);
            }
            Pattern::Rest(inner) => self.pattern(inner, nested),
            Pattern::Array(items) => items.iter().flatten().for_each(|p| self.pattern(p, nested)),
            Pattern::Object(props, rest) => {
                for (_, computed, inner) in props {
                    self.work.extend(computed.map(|e| (Item::Expr(e), nested)));
                    self.pattern(inner, nested);
                }
                if let Some(r) = rest {
                    self.pattern(r, nested);
                }
            }
        }
    }

    fn stmt(&mut self, s: StmtId, nested: bool) {
        let stmt = |s: StmtId| (Item::Stmt(s), nested);
        let expr = |e: ExprId| (Item::Expr(e), nested);
        match self.ast.stmt(s) {
            Stmt::Empty | Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::ExportDefault(e) | Stmt::Expr(e) | Stmt::Throw(e) => self.work.push(expr(*e)),
            Stmt::VarDecl(_, decls) => {
                for (p, init) in decls {
                    self.work.extend(init.map(expr));
                    match (p, init) {
                        (Pattern::Name(name), Some(e)) => self.bound(*name, *e, nested),
                        (Pattern::Name(_), None) => {}
                        _ => self.pattern(p, nested),
                    }
                }
            }
            Stmt::FuncDecl(f) => self.work.push((Item::Func(*f), nested)),
            Stmt::ClassDecl(c) => self.class(*c, nested),
            Stmt::Return(e) => self.work.extend(e.map(expr)),
            Stmt::If(t, a, b) => {
                self.work.extend([expr(*t), stmt(*a)]);
                self.work.extend(b.map(stmt));
            }
            Stmt::Block(list) => self.work.extend(list.iter().map(|&s| stmt(s))),
            Stmt::For { init, test, update, body } => {
                match init {
                    Some(ForInit::Decl(d)) => self.work.push(stmt(*d)),
                    Some(ForInit::Expr(e)) => self.work.push(expr(*e)),
                    None => {}
                }
                self.work.extend(test.map(expr));
                self.work.extend(update.map(expr));
                self.work.push(stmt(*body));
            }
            Stmt::ForOf { head, object, body, .. } | Stmt::ForIn { head, object, body } => {
                self.work.extend([expr(*object), stmt(*body)]);
                match head {
                    ForInHead::Pattern(p) | ForInHead::Decl(_, p) => self.pattern(p, nested),
                    ForInHead::VarInit(name, e) => {
                        self.pattern(&Pattern::Name(*name), nested);
                        self.work.push((Item::Expr(*e), nested));
                    }
                    ForInHead::Target(e) => {
                        self.loose(*e, nested);
                        self.work.push((Item::Expr(*e), nested));
                    }
                }
            }
            Stmt::While(e, body) | Stmt::DoWhile(body, e) | Stmt::With(e, body) => self.work.extend([expr(*e), stmt(*body)]),
            Stmt::Try { block, param, handler, finalizer } => {
                self.work.push(stmt(*block));
                self.work.extend(handler.map(stmt));
                self.work.extend(finalizer.map(stmt));
                if let Some(p) = param {
                    self.pattern(p, nested);
                }
            }
            Stmt::Switch(e, cases) => {
                self.work.push(expr(*e));
                for case in cases {
                    self.work.extend(case.test.map(expr));
                    self.work.extend(case.body.iter().map(|&s| stmt(s)));
                }
            }
            Stmt::Labeled(_, body) => self.work.push(stmt(*body)),
        }
    }

    fn expr(&mut self, e: ExprId, nested: bool) {
        let expr = |e: ExprId| (Item::Expr(e), nested);
        let w = &mut self.work;
        match self.ast.expr(e) {
            Expr::RegExp(_) | Expr::ImportMeta | Expr::PrivateKey(_) | Expr::Num(_) | Expr::BigInt(_) | Expr::Str(_)
            | Expr::StrUtf16(_) | Expr::Ident(_) | Expr::This | Expr::Null | Expr::True | Expr::False | Expr::NewTarget
            | Expr::SuperMember(_) | Expr::ClassInit(_) => {}
            Expr::Yield(x, _) => w.extend(x.map(expr)),
            Expr::Await(x) | Expr::Spread(x) | Expr::HasPrivate(_, x) | Expr::Unary(_, x) | Expr::Update(_, _, x)
            | Expr::Member(x, _) | Expr::SuperIndex(x) => w.push(expr(*x)),
            Expr::DynamicImport(a, b, _) => {
                w.push(expr(*a));
                w.extend(b.map(expr));
            }
            Expr::Template(t) => {
                w.extend(t.tag.map(|(tag, _)| expr(tag)));
                w.extend(t.values.iter().map(|&x| expr(x)));
            }
            Expr::OptionalChain { base, parts } => {
                w.push(expr(*base));
                for (_, part) in parts {
                    match part {
                        ChainPart::Member(_) => {}
                        ChainPart::Index(x) => w.push(expr(*x)),
                        ChainPart::Call(args, _) => w.extend(args.iter().map(|&a| expr(a))),
                    }
                }
            }
            Expr::PatternAssign(p, x) => {
                w.push(expr(*x));
                self.pattern(p, nested);
            }
            Expr::Assign(None, a, b) | Expr::LogicalAssign(_, a, b) => {
                w.extend([expr(*a), expr(*b)]);
                if let Expr::Ident(name) = self.ast.expr(*a) {
                    self.bound(*name, *b, nested);
                }
            }
            Expr::Binary(_, a, b) | Expr::Logical(_, a, b) | Expr::Assign(Some(_), a, b) | Expr::Index(a, b) => {
                w.extend([expr(*a), expr(*b)])
            }
            Expr::Cond(a, b, c) => w.extend([expr(*a), expr(*b), expr(*c)]),
            Expr::Call(callee, args, _) | Expr::New(callee, args, _) => {
                w.push(expr(*callee));
                w.extend(args.iter().map(|&a| expr(a)));
            }
            Expr::SuperCall(args) | Expr::Seq(args) => w.extend(args.iter().map(|&a| expr(a))),
            Expr::Array(items) => w.extend(items.iter().flatten().map(|&a| expr(a))),
            Expr::Object(props) => {
                for p in props {
                    w.extend(p.computed.map(expr));
                    match &p.kind {
                        PropKind::Spread(x) | PropKind::CoverInit(_, x) | PropKind::Prototype(x) | PropKind::Value(x) => {
                            w.push(expr(*x))
                        }
                        PropKind::Method(f) | PropKind::Get(f) | PropKind::Set(f) => w.push((Item::Func(*f), nested)),
                    }
                }
            }
            Expr::Function(f) => w.push((Item::Func(*f), nested)),
            Expr::Class(c) => self.class(*c, nested),
        }
    }
}
