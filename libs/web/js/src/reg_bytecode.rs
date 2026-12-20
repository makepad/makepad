//! The register bytecode: packed 32-bit instructions (`RegOp`), the opcode
//! table, the static exception table, the verifier that every consumer of
//! the bytecode relies on, and a disassembler.
//!
//! An instruction is one word with the opcode in its low byte and one of four
//! operand layouts above it:
//!
//! ```text
//! ABC  : [ c:8  | b:8  | a:8  | op:8 ]
//! ABx  : [    bx:16    | a:8  | op:8 ]   bx unsigned
//! AsBx : [   sbx:16    | a:8  | op:8 ]   sbx signed
//! sJ   : [       sj:24        | op:8 ]   sj signed
//! ```
//!
//! `Wide` escapes to three words when an operand does not fit its field:
//!
//! ```text
//! word 0: [ flags:16 = 0 | inner op:8 | Wide:8 ]
//! word 1: [ b:16 | a:16 ]          ABx, AsBx: b = 0; sJ: the whole word is 0
//! word 2: [ hi:16 | lo:16 ]        ABC: c = lo, hi = 0; ABx: bx; AsBx, sJ: i32
//! ```
//!
//! Jump offsets are relative to the next instruction: the pc after the whole
//! instruction, its `Wide` words included. Opcodes `0..HOT_OPCODES` form the
//! dense dispatch table; the rest run out of line.

#![forbid(unsafe_code)]

use std::fmt::{self, Write as _};

/// One instruction word.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct RegOp(pub u32);

const _: () = assert!(std::mem::size_of::<RegOp>() == 4);

/// Opcodes below this one are dispatched through the dense hot table.
pub const HOT_OPCODES: u8 = 72;
/// The three-word escape for operands that do not fit their field.
pub const OP_WIDE: u8 = Opcode::Wide as u8;
pub const OPCODE_COUNT: usize = ALL_OPCODES.len();
/// Narrow register operands address registers `0..NARROW_REGS`.
pub const NARROW_REGS: u32 = 256;
/// `ExceptionHandler::val_reg` / `kind_reg` value meaning "no register".
pub const NO_REG: u16 = u16::MAX;

const SJ_MIN: i32 = -(1 << 23);
const SJ_MAX: i32 = (1 << 23) - 1;

// The byte, optional hot dispatch name, and verified operand shape belong
// to one instruction. Keep the decoding and format tables in the same order.
macro_rules! opcodes {
    ($( $(#[$doc:meta])* $op:ident = $code:literal $([$hot:ident])? => $shape:expr, )*) => {
        /// Every opcode. Operands are named `a`, `b`, `c` (or `bx`, `sbx`, `sj`) after
        /// their field. `r[x]` is register `x` of the running frame.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum Opcode {
            $($(#[$doc])* $op = $code,)*
        }

        const ALL_OPCODES: &[Opcode] = &[$(Opcode::$op,)*];

        impl Opcode {
            #[inline]
            pub fn format(self) -> Format {
                const FORMATS: [Format; OPCODE_COUNT] = [$(($shape).format,)*];
                FORMATS[self as usize]
            }

            pub const fn shape(self) -> Shape {
                match self {
                    $(Self::$op => $shape,)*
                }
            }
        }

        /// The hot opcodes as the byte an instruction word starts with.
        /// Matching on it dispatches after a single range check.
        pub(crate) mod hot_op {
            use super::Opcode;
            $($(pub(crate) const $hot: u8 = Opcode::$op as u8;)?)*
            const _: () = {
                let hot = [$($($hot,)?)*];
                assert!(hot.len() == super::HOT_OPCODES as usize);
                let mut i = 0;
                while i < hot.len() {
                    assert!(hot[i] as usize == i);
                    i += 1;
                }
            };
        }
    };
}

opcodes! {
    // Moves, constants and environment.
    /// `r[a] = r[b]`
    Mov = 0 [MOV] => abc(R, R, NO),
    /// `r[a] = consts[bx]`
    LoadConst = 1 [LOAD_CONST] => abx(R, K),
    /// `r[a] = sbx` (an int32)
    LoadI16 = 2 [LOAD_I16] => asbx(R, Operand::SImm),
    /// `r[a] = ` the `special` value `b`.
    LoadSpecial = 3 [LOAD_SPECIAL] => abc(R, imm(special::LAST), NO),
    /// Throws a ReferenceError when `r[a]` is the dead-zone hole.
    CheckTdz = 4 [CHECK_TDZ] => abc(R, NO, NO),
    /// `r[a] = upvalue[bx]`, dead-zone checked.
    GetUpval = 5 [GET_UPVAL] => abx(R, UV),
    /// `upvalue[bx] = r[a]`, dead-zone checked.
    SetUpval = 6 [SET_UPVAL] => abx(R, UV),
    /// Closes every open upvalue at register `a` or above.
    CloseUpval = 7 [CLOSE_UPVAL] => abc(R, NO, NO),
    /// `r[a] = global[ic_atoms[bx]]`
    GetGlobalIC = 8 [GET_GLOBAL_IC] => abx(R, IC),
    /// `global[ic_atoms[bx]] = r[a]`
    SetGlobalIC = 9 [SET_GLOBAL_IC] => abx(R, IC),
    /// `r[a] = {}`
    NewObject = 10 [NEW_OBJECT] => abc(R, NO, NO),
    /// `r[a] = [r[b] .. r[b + c]]`; a hole value makes a sparse slot.
    NewArray = 11 [NEW_ARRAY] => abc(R, Operand::RegsPlusC(0), N),

    // Properties and elements.
    /// `r[a] = r[b][ic_atoms[c]]`
    GetPropIC = 12 [GET_PROP_IC] => abc(R, R, IC),
    /// `r[a][ic_atoms[c]] = r[b]`
    SetPropIC = 13 [SET_PROP_IC] => abc(R, R, IC),
    /// `r[a] = this[ic_atoms[bx]]`
    GetThisPropIC = 14 [GET_THIS_PROP_IC] => abx(R, IC),
    /// `this[ic_atoms[bx]] = r[a]`
    SetThisPropIC = 15 [SET_THIS_PROP_IC] => abx(R, IC),
    /// `r[a] = r[b][ic_atoms[c]]; r[a + 1] = r[b]` (a call window's callee and `this`).
    GetMethodIC = 16 [GET_METHOD_IC] => abc(R2, R, IC),
    /// `r[a] = this[ic_atoms[bx]]; r[a + 1] = this`
    GetThisMethodIC = 17 [GET_THIS_METHOD_IC] => abx(R2, IC),
    /// Defines own data property `ic_atoms[c]` of the literal `r[a]` as `r[b]`.
    DefinePropIC = 18 [DEFINE_PROP_IC] => abc(R, R, IC),
    /// `r[a] = r[b][r[c]]`
    GetElem = 19 [GET_ELEM] => abc(R, R, R),
    /// `r[a][r[b]] = r[c]`
    SetElem = 20 [SET_ELEM] => abc(R, R, R),

    // Arithmetic, bitwise and unary: `r[a] = r[b] op r[c]`.
    Add = 21 [ADD] => abc(R, R, R),
    Sub = 22 [SUB] => abc(R, R, R),
    Mul = 23 [MUL] => abc(R, R, R),
    Div = 24 [DIV] => abc(R, R, R),
    Rem = 25 [REM] => abc(R, R, R),
    /// `r[a] = r[b] + (c as i8)`
    AddI8 = 26 [ADD_I8] => abc(R, R, imm(u8::MAX)),
    /// `r[a] = ToNumeric(r[b]) ± 1`: `inc_dec::INC` or `inc_dec::DEC` in `c`.
    IncDec = 27 [INC_DEC] => abc(R, R, imm(inc_dec::LAST)),
    /// `r[a] = r[b] + consts[c]`
    AddK = 28 [ADD_K] => abc(R, R, K),
    BitAnd = 29 [BIT_AND] => abc(R, R, R),
    BitOr = 30 [BIT_OR] => abc(R, R, R),
    BitXor = 31 [BIT_XOR] => abc(R, R, R),
    Shl = 32 [SHL] => abc(R, R, R),
    Shr = 33 [SHR] => abc(R, R, R),
    UShr = 34 [USHR] => abc(R, R, R),
    /// `r[a] = r[b] & consts[c]`
    BitAndK = 35 [BIT_AND_K] => abc(R, R, K),
    /// `r[a] = r[b] op k`, with `c = bit_imm::pack(op, k)`.
    BitImm = 36 [BIT_IMM] => abc(R, R, imm(bit_imm::MAX_C)),
    /// `r[a] = -r[b]`
    Neg = 37 [NEG] => abc(R, R, NO),
    /// `r[a] = op(r[b])`, the `unary_misc` op in `c`.
    UnaryMisc = 38 [UNARY_MISC] => abc(R, R, imm(unary_misc::LAST)),

    // Value-producing comparisons: `r[a] = r[b] op r[c]`.
    StrictEq = 39 [STRICT_EQ] => abc(R, R, R),
    StrictNeq = 40 [STRICT_NEQ] => abc(R, R, R),
    Eq = 41 [EQ] => abc(R, R, R),
    Neq = 42 [NEQ] => abc(R, R, R),
    Lt = 43 [LT] => abc(R, R, R),
    Le = 44 [LE] => abc(R, R, R),
    Gt = 45 [GT] => abc(R, R, R),
    Ge = 46 [GE] => abc(R, R, R),
    Instanceof = 47 [INSTANCEOF] => abc(R, R, R),

    // Control flow and fused compare-and-branch.
    /// `pc += sj`
    Jmp = 48 [JMP] => SJ,
    /// A loop back-edge: a fuel safepoint, then `pc += sj`.
    JmpBack = 49 [JMP_BACK] => SJ,
    /// `if !ToBoolean(r[a]) { pc += sbx }`
    JmpFalse = 50 [JMP_FALSE] => asbx(R, Operand::Rel),
    JmpTrue = 51 [JMP_TRUE] => asbx(R, Operand::Rel),
    JmpNullish = 52 [JMP_NULLISH] => asbx(R, Operand::Rel),
    JmpNotNullish = 53 [JMP_NOT_NULLISH] => asbx(R, Operand::Rel),
    JmpNotUndef = 54 [JMP_NOT_UNDEF] => asbx(R, Operand::Rel),
    /// `if !(r[a] < r[b]) { pc += c }`
    JmpFalseLt = 55 [JMP_FALSE_LT] => abc(R, R, Operand::Fwd),
    JmpFalseLe = 56 [JMP_FALSE_LE] => abc(R, R, Operand::Fwd),
    JmpFalseGt = 57 [JMP_FALSE_GT] => abc(R, R, Operand::Fwd),
    JmpFalseGe = 58 [JMP_FALSE_GE] => abc(R, R, Operand::Fwd),
    JmpFalseEq = 59 [JMP_FALSE_EQ] => abc(R, R, Operand::Fwd),
    JmpFalseNeq = 60 [JMP_FALSE_NEQ] => abc(R, R, Operand::Fwd),
    JmpFalseStrictEq = 61 [JMP_FALSE_STRICT_EQ] => abc(R, R, Operand::Fwd),
    JmpFalseStrictNeq = 62 [JMP_FALSE_STRICT_NEQ] => abc(R, R, Operand::Fwd),
    /// `r[a] = ToNumeric(r[a]) + 1; if r[a] < r[b] { safepoint; pc -= c }`
    IncJmpBackLt = 63 [INC_JMP_BACK_LT] => abc(R, R, Operand::Back),
    /// `r[a] = ToNumeric(r[a]) + 1; if r[a] <= r[b] { safepoint; pc -= c }`
    IncJmpBackLe = 64 [INC_JMP_BACK_LE] => abc(R, R, Operand::Back),
    /// `r[a] = ToNumeric(r[a]) - 1; if r[a] >= 0 { safepoint; pc -= b }`
    DecJmpBackGe0 = 65 [DEC_JMP_BACK_GE0] => abc(R, Operand::Back, NO),

    // Calls, closures, element keys and returns.
    /// `r[a] = closure(children[bx])`
    MakeClosure = 66 [MAKE_CLOSURE] => abx(R, Operand::Index(Table::Child)),
    /// `r[a] = r[b](this = r[b + 1], r[b + 2] .. r[b + 2 + c])`
    Call = 67 [CALL] => abc(R, CALL, N),
    /// `r[a] = new r[b](r[b + 2] .. r[b + 2 + c])`; `r[b + 1]` is new.target.
    Construct = 68 [CONSTRUCT] => abc(R, CALL, N),
    /// `r[a] = ToPropertyKey(r[c])` after checking that `r[b]` is not nullish.
    ToElemKey = 69 [TO_ELEM_KEY] => abc(R, R, R),
    /// Returns `r[a]`.
    Ret = 70 [RET] => abc(R, NO, NO),
    /// Returns `undefined`.
    RetUndef = 71 [RET_UNDEF] => abc(NO, NO, NO),

    // Cold: calls. A spread window is `[callee, this, args array]`.
    /// `return r[b](this = r[b + 1], r[b + 2] .. r[b + 2 + c])`; a callee that
    /// cannot replace the frame is called and its result returned.
    TailCall = 72 => abc(NO, CALL, N),
    /// `r[a] = r[b](this = r[b + 1], ...r[b + 2])`
    CallSpread = 73 => abc(R, R3, NO),
    TailCallSpread = 74 => abc(NO, R3, NO),
    ConstructSpread = 75 => abc(R, R3, NO),
    /// `r[a] = super(r[b + 2] .. r[b + 2 + c])`: `r[b]` the parent
    /// constructor, `r[b + 1]` new.target.
    SuperCall = 76 => abc(R, CALL, N),
    SuperCallSpread = 77 => abc(R, R3, NO),
    /// `super(...arguments)` of an implicit derived constructor; window `r[b], r[b + 1]`.
    SuperCallForward = 78 => abc(R, R2, NO),
    /// A direct `eval` call; its site is found by pc. Window as `Call`.
    DirectEval = 79 => abc(R, CALL, N),
    DirectEvalSpread = 80 => abc(R, R3, NO),
    TailDirectEval = 81 => abc(NO, CALL, N),
    TailDirectEvalSpread = 82 => abc(NO, R3, NO),

    // Cold: environment and globals.
    /// Throws when `r[a]` is the uninitialised `this` of a derived constructor.
    CheckThis = 83 => abc(R, NO, NO),
    /// `r[a] = upvalue[bx]` without a dead-zone check.
    GetUpvalRaw = 84 => abx(R, UV),
    /// `upvalue[bx] = r[a]` without a dead-zone check (a declaration).
    InitUpval = 85 => abx(R, UV),
    /// `r[a] = arguments`; `b`: 1 for an unmapped object.
    BuildArguments = 86 => abc(R, imm(1), NO),
    /// `r[a] = [arguments from parameter bx on]`
    RestArgs = 87 => abx(R, Operand::Imm(u16::MAX)),
    /// `r[a] = ` a fresh eval variable environment.
    InitEvalEnv = 88 => abc(R, NO, NO),
    /// `r[a] = global[cold_atoms[bx]]`
    GetGlobal = 89 => abx(R, AT),
    /// `global[cold_atoms[bx]] = r[a]`
    SetGlobal = 90 => abx(R, AT),
    /// `r[a] = ` the `global_read` op `b` of `cold_atoms[c]`.
    GlobalRead = 91 => abc(R, imm(global_read::LAST), AT),
    /// The `global_write` op `b` of `r[a]` to `cold_atoms[c]`.
    GlobalWrite = 92 => abc(R, imm(global_write::LAST), AT),
    /// `global[cold_atoms[c]] = r[a]` when `r[b]` (from `GlobalRead`
    /// `RESOLVE`) says the name resolved before the right-hand side ran.
    SetGlobalResolved = 93 => abc(R, R, AT),
    /// Declares the script or eval global batch `global_decls[bx]`.
    DeclareGlobals = 94 => abx(NO, Operand::Index(Table::GlobalDecls)),
    /// Declares `cold_atoms[bx]` in the eval variable environment.
    DeclareEvalVar = 95 => abx(NO, AT),

    // Cold: properties without a cache, literals and arrays.
    /// `r[a] = r[b][cold_atoms[c]]`
    GetProp = 96 => abc(R, R, AT),
    /// `r[a][cold_atoms[c]] = r[b]`
    SetProp = 97 => abc(R, R, AT),
    /// `r[a] = delete r[b][cold_atoms[c]]`
    DeleteProp = 98 => abc(R, R, AT),
    /// `r[a] = delete r[b][r[c]]`
    DeleteElem = 99 => abc(R, R, R),
    /// Defines own data property `cold_atoms[c]` of the literal `r[a]` as `r[b]`.
    DefineProp = 100 => abc(R, R, AT),
    /// Defines own data property key `r[b]` of `r[a]` as `r[b + 1]`; `c`: 1
    /// names an anonymous function value after the key.
    DefineComputedProp = 101 => abc(R, R2, imm(1)),
    /// Defines a method or accessor of key `r[b]` on `r[a]` from function
    /// `r[b + 1]`; the `method_kind` in `c`.
    DefineMethod = 102 => abc(R, R2, imm(method_kind::LAST)),
    /// Sets the prototype of the literal `r[a]` to `r[b]` when it is an object or null.
    SetPrototype = 103 => abc(R, R, NO),
    /// Copies the own enumerable properties of `r[b]` to `r[a]`, except the
    /// `c` keys in `r[b + 1] ..`.
    CopyDataProps = 104 => abc(R, Operand::RegsPlusC(1), N),
    /// Appends to the literal array `r[a]`: the `array_append` op in `c`.
    ArrayAppend = 105 => abc(R, R, imm(array_append::LAST)),

    // Cold: classes, private names and `super`.
    /// `r[a] = ` the prototype of class constructor `r[b + 1]`, whose
    /// heritage is `r[b]` when `c` is 1.
    MakeClass = 106 => abc(R, R2, imm(1)),
    /// `r[a] = ` decorator `r[b + 1]` applied to `r[b]` named `r[b + 2]`,
    /// initializers in `r[b + 3]`; `c`: kind (bits 0..2), static (8), private (16).
    ApplyDecorator = 107 => abc(R, R4, imm(31)),
    /// `r[a] = ` value `r[b]` threaded through the initializers in `r[b + 2]`
    /// called with `this = r[b + 1]`.
    RunDecorInitializers = 108 => abc(R, R3, NO),
    /// `r[a] = ` a new private name described by `cold_atoms[bx]`.
    NewPrivateKey = 109 => abx(R, AT),
    /// `r[a] = ` property key `cold_atoms[bx]`.
    LoadKey = 110 => abx(R, AT),
    /// The `private_op` in `c` on receiver `r[b]`, key `r[b + 1]` and value `r[b + 2]`.
    PrivateOp = 111 => abc(R, R3, imm(private_op::LAST)),
    /// The `class_op` in `c` on `r[a]` and `r[b]`.
    ClassOp = 112 => abc(R, R, imm(class_op::LAST)),
    /// Binds `this` in upvalue `bx` to `r[a]`, once.
    BindThisUpval = 113 => abx(R, UV),
    /// `r[a] = super[cold_atoms[c]]` with receiver `r[b]`.
    GetSuperProp = 114 => abc(R, R, AT),
    /// `super[cold_atoms[c]] = r[b]` with receiver `r[a]`.
    SetSuperProp = 115 => abc(R, R, AT),
    /// The `super_elem` op in `c` on window `[this, key, base, value]` at `r[b]`.
    SuperElemOp = 116 => abc(R, R4, imm(super_elem::LAST)),

    // Cold: names that `with` or sloppy `eval` may bind.
    /// The `dynamic_op` in `b` of `dynamic_vars[c]`, on `r[a]`.
    DynamicOp = 117 => abc(R, imm(dynamic_op::LAST), DYN),
    /// The `dynamic_pair` op in `b` of `dynamic_vars[c]`, on `r[a]` and `r[a + 1]`.
    DynamicPairOp = 118 => abc(R2, imm(dynamic_pair::LAST), DYN),

    // Cold: operators, conversions and throws.
    /// `r[a] = r[b] ** r[c]`
    Pow = 119 => abc(R, R, R),
    /// `r[a] = r[b] in r[c]`
    In = 120 => abc(R, R, R),
    /// `r[a] = ` a new RegExp of `regexps[bx]`.
    NewRegExp = 121 => abx(R, Operand::Index(Table::RegExp)),
    /// `r[a] = ` the cached template object of `template_sites[bx]`.
    TaggedTemplate = 122 => abx(R, Operand::Index(Table::Template)),
    /// `r[a] = ` the `convert` op in `c` of `r[b]`.
    Convert = 123 => abc(R, R, imm(convert::LAST)),
    /// Throws `r[a]`.
    Throw = 124 => abc(R, NO, NO),
    /// Throws the `throw_error` error `a`; `bx`: the constant's name in
    /// `cold_atoms` for `CONST_ASSIGN`, else 0.
    // `bx` is checked against `a` by the verifier.
    ThrowError = 125 => abx(imm(throw_error::LAST), N),

    // Cold: iteration.
    /// `r[a] = ` the `for-in` keys of `r[b]`.
    ForInInit = 126 => abc(R, R, NO),
    /// `r[a] = ` the next `for-in` key of state `[object, keys, index]` at
    /// `r[b]`, or `pc += c` when done.
    ForInNext = 127 => abc(R, R3, Operand::Fwd),
    /// `r[a], r[a + 1] = ` the iterator record of `r[b]`; `c`: 1 for async.
    GetIterator = 128 => abc(R2, R, imm(1)),
    /// `r[a], r[a + 1] = ` the next value and done flag of record `r[b], r[b + 1]`.
    IteratorNext = 129 => abc(R2, R2, NO),
    /// `r[a] = ` the rest of record `r[b], r[b + 1]` as an array.
    IteratorRest = 130 => abc(R, R2, NO),
    /// Closes iterator `r[a]`; `b`: 1 when an exception is propagating.
    IteratorClose = 131 => abc(R, imm(1), NO),

    // Cold: generators, `using`, the escape and modules.
    /// The `suspend` op in `c` with operand `r[b]`; the resumption value lands in `r[a]`.
    Suspend = 132 => abc(R, R, imm(suspend::LAST)),
    /// The `using_op` in `c` on resource list `r[a]` and value `r[b]`.
    UsingOp = 133 => abc(R, R, imm(using_op::LAST)),
    /// The `dispose_op` in `c` on pair `r[a], r[a + 1]` and `r[b]`.
    DisposeOp = 134 => abc(R2, R, imm(dispose_op::LAST)),
    /// The three-word escape (`OP_WIDE`).
    Wide = 135 => abc(NO, NO, NO),
    /// `r[a] = import.meta`
    ImportMeta = 136 => abc(R, NO, NO),
    /// `r[a] = import(r[b], r[b + 1])`; `c`: options present (bit 0), phase (bits 1..2).
    DynamicImport = 137 => abc(R, R2, imm(import_flags::MAX)),
    /// `r[a] = r[b](this = r[b + 1], r[b + 2], arguments)`, where `r[b]` was read as `apply`
    /// and `r[b + 3]` is scratch. `r[c]` is the hole until something needs the object.
    ForwardCall = 138 => abc(R, R4, R),
}

const _: () = {
    let mut i = 0;
    while i < ALL_OPCODES.len() {
        assert!(ALL_OPCODES[i] as usize == i);
        i += 1;
    }
    assert!(Opcode::RetUndef as u8 == HOT_OPCODES - 1);
    assert!(OP_WIDE == 135);
};

/// `LoadSpecial` values (`b`).
pub mod special {
    pub const UNDEFINED: u8 = 0;
    pub const NULL: u8 = 1;
    pub const TRUE: u8 = 2;
    pub const FALSE: u8 = 3;
    /// The dead-zone marker of an uninitialised binding.
    pub const HOLE: u8 = 4;
    /// `this`, throwing before `super()` in a derived constructor.
    pub const THIS: u8 = 5;
    pub const THIS_RAW: u8 = 6;
    pub const NEW_TARGET: u8 = 7;
    /// The running function object.
    pub const CLOSURE: u8 = 8;
    pub const LAST: u8 = CLOSURE;
}

/// `IncDec` steps (`c`); an odd one steps down. `INC` and `DEC` set `r[a]` to
/// the stepped `r[b]`. The others step `r[b]` itself and then set `r[a]` to
/// what it held before: as a number (`POST_*`, the value of `x++`) or
/// unconverted (`KEEP_*`, an operand read before the step).
pub mod inc_dec {
    pub const INC: u8 = 0;
    pub const DEC: u8 = 1;
    pub const POST_INC: u8 = 2;
    pub const POST_DEC: u8 = 3;
    pub const KEEP_INC: u8 = 4;
    pub const KEEP_DEC: u8 = 5;
    pub const LAST: u8 = KEEP_DEC;
}

/// `UnaryMisc` ops (`c`).
pub mod unary_misc {
    pub const NOT: u8 = 0;
    pub const BIT_NOT: u8 = 1;
    pub const TYPEOF: u8 = 2;
    /// Unary plus: `ToNumber`.
    pub const POS: u8 = 3;
    /// The old value of a postfix update, which may be a BigInt.
    pub const TO_NUMERIC: u8 = 4;
    pub const LAST: u8 = TO_NUMERIC;
}

/// `BitImm` ops: `c = op << 5 | k` with a shift count or mask `k` in `0..32`.
pub mod bit_imm {
    pub const SHL: u8 = 0;
    pub const SHR: u8 = 1;
    pub const USHR: u8 = 2;
    pub const AND: u8 = 3;
    pub const OR: u8 = 4;
    pub const XOR: u8 = 5;
    pub const LAST: u8 = XOR;
    /// The largest valid `c`.
    pub const MAX_C: u8 = LAST << 5 | 31;

    pub const fn pack(op: u8, k: u8) -> u8 {
        op << 5 | (k & 31)
    }

    pub const fn unpack(c: u8) -> (u8, i32) {
        (c >> 5, (c & 31) as i32)
    }
}

/// `GlobalRead` ops (`b`).
pub mod global_read {
    /// Whether a strict assignment target resolves, before its right-hand side runs.
    pub const RESOLVE: u8 = 0;
    pub const DELETE: u8 = 1;
    pub const TYPEOF: u8 = 2;
    pub const LAST: u8 = TYPEOF;
}

/// `GlobalWrite` ops (`b`).
pub mod global_write {
    /// Initialises a script-level lexical binding.
    pub const INIT: u8 = 0;
    /// The Annex B copy of a block function to its script-level `var`.
    pub const ANNEX_B_GLOBAL: u8 = 1;
    /// The Annex B copy of a block function to its eval `var`.
    pub const ANNEX_B_EVAL: u8 = 2;
    pub const LAST: u8 = ANNEX_B_EVAL;
}

/// `DefineMethod` kinds (`c`): `kind + ENUMERABLE`.
pub mod method_kind {
    pub const METHOD: u8 = 0;
    pub const GETTER: u8 = 1;
    pub const SETTER: u8 = 2;
    /// Added to a kind for an enumerable member (object literals).
    pub const ENUMERABLE: u8 = 3;
    pub const LAST: u8 = SETTER + ENUMERABLE;
}

/// `ArrayAppend` ops (`c`).
pub mod array_append {
    /// Appends `r[b]`.
    pub const VALUE: u8 = 0;
    /// Appends a hole (`r[b]` unused).
    pub const HOLE: u8 = 1;
    /// Appends what iterable `r[b]` yields.
    pub const SPREAD: u8 = 2;
    pub const LAST: u8 = SPREAD;
}

/// `PrivateOp` ops (`c`) on window `[receiver, key, value]`; the result in `r[a]`.
pub mod private_op {
    pub const GET: u8 = 0;
    pub const SET: u8 = 1;
    /// A private field.
    pub const DEFINE_FIELD: u8 = 2;
    pub const DEFINE_METHOD: u8 = 3;
    pub const DEFINE_GETTER: u8 = 4;
    pub const DEFINE_SETTER: u8 = 5;
    /// A public field.
    pub const DEFINE_PUBLIC: u8 = 6;
    /// A public field whose anonymous function value takes the key's name.
    pub const DEFINE_PUBLIC_NAMED: u8 = 7;
    /// `#key in receiver`
    pub const HAS: u8 = 8;
    pub const LAST: u8 = HAS;
}

/// `ClassOp` ops (`c`) on `r[a]` and `r[b]`.
pub mod class_op {
    /// The home object of method `r[b]` becomes `r[a]`.
    pub const SET_HOME: u8 = 0;
    /// Constructor `r[a]` runs field initializer `r[b]`.
    pub const ATTACH_FIELD_INIT: u8 = 1;
    /// Runs the field initializer of constructor `r[b]` on `this = r[a]`.
    pub const INIT_INSTANCE_FIELDS: u8 = 2;
    /// Binds the `this` register `r[a]` to `r[b]`, once.
    pub const BIND_THIS: u8 = 3;
    /// `r[a] = ` the prototype of constructor `r[b]`.
    pub const SUPER_CTOR: u8 = 4;
    /// `r[a] = ` the home object's prototype (`r[b]` unused).
    pub const SUPER_BASE: u8 = 5;
    pub const LAST: u8 = SUPER_BASE;
}

/// `SuperElemOp` ops (`c`) on window `[this, key, base, value]`.
pub mod super_elem {
    pub const GET: u8 = 0;
    /// As `GET`, also storing the converted key back in the window.
    pub const GET_KEEP_KEY: u8 = 1;
    pub const SET: u8 = 2;
    pub const LAST: u8 = SET;
}

/// `DynamicOp` ops (`b`) on `r[a]`.
pub mod dynamic_op {
    pub const GET: u8 = 0;
    pub const SET: u8 = 1;
    pub const TYPEOF: u8 = 2;
    pub const DELETE: u8 = 3;
    /// `r[a] = ` the environment that binds the name, or `undefined`.
    pub const RESOLVE_WITH: u8 = 4;
    pub const LAST: u8 = RESOLVE_WITH;
}

/// `DynamicPairOp` ops (`b`) on `r[a]` and `r[a + 1]`.
pub mod dynamic_pair {
    /// `r[a], r[a + 1] = ` callee and `this` of a call of the name.
    pub const GET_CALL: u8 = 0;
    /// `r[a + 1] = ` the name read from environment `r[a]`.
    pub const GET_RESOLVED: u8 = 1;
    /// Writes `r[a + 1]` to the name through environment `r[a]`.
    pub const SET_RESOLVED: u8 = 2;
    pub const LAST: u8 = SET_RESOLVED;
}

/// `Convert` ops (`c`).
pub mod convert {
    pub const TO_STRING: u8 = 0;
    /// To a property key value.
    pub const TO_PROPERTY_KEY: u8 = 1;
    pub const TO_OBJECT: u8 = 2;
    /// Throws when `r[b]` is null or undefined (destructuring), else copies it.
    pub const CHECK_DEFINED: u8 = 3;
    /// Throws when `r[b]` is not an object (an iterator result), else copies it.
    pub const CHECK_ITERATOR_RESULT: u8 = 4;
    /// A long decimal BigInt literal, converted under fuel.
    pub const BIGINT_FROM_STR: u8 = 5;
    pub const LAST: u8 = BIGINT_FROM_STR;
}

/// `ThrowError` errors (`a`).
pub mod throw_error {
    pub const INVALID_LHS: u8 = 0;
    /// Assignment to the constant named `cold_atoms[bx]`.
    pub const CONST_ASSIGN: u8 = 1;
    pub const MISSING_DELEGATE_THROW: u8 = 2;
    pub const DELETE_SUPER: u8 = 3;
    pub const LAST: u8 = DELETE_SUPER;
}

/// `Suspend` ops (`c`).
pub mod suspend {
    pub const START: u8 = 0;
    pub const YIELD: u8 = 1;
    pub const YIELD_DELEGATE: u8 = 2;
    pub const AWAIT: u8 = 3;
    pub const LAST: u8 = AWAIT;
}

/// `UsingOp` ops (`c`).
pub mod using_op {
    /// `r[a] = ` an empty resource list (`r[b]` unused).
    pub const INIT: u8 = 0;
    pub const ADD: u8 = 1;
    pub const ADD_ASYNC: u8 = 2;
    pub const LAST: u8 = ADD_ASYNC;
}

/// `DisposeOp` ops (`c`).
pub mod dispose_op {
    /// `r[a], r[a + 1] = ` result and tag of disposing the last resource of list `r[b]`.
    pub const NEXT: u8 = 0;
    /// Merges what a disposal threw (`r[b]`) into pending completion `[kind, value]` at `r[a]`.
    pub const MERGE: u8 = 1;
    pub const LAST: u8 = MERGE;
}

/// `DynamicImport` flags (`c`).
pub mod import_flags {
    pub const HAS_OPTIONS: u8 = 1;
    pub const PHASE_DEFER: u8 = 1 << 1;
    pub const PHASE_SOURCE: u8 = 2 << 1;
    pub const MAX: u8 = HAS_OPTIONS | PHASE_SOURCE;
}

/// How an opcode packs its operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    ABC,
    ABx,
    AsBx,
    SJ,
}

/// What a tables index (`Operand::Index`) points into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Const,
    Ic,
    ColdAtom,
    Upvalue,
    Child,
    RegExp,
    Template,
    DynamicVar,
    GlobalDecls,
}

/// What one operand field holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    /// Unused; always zero.
    None,
    /// The first of `n` consecutive registers.
    Regs(u8),
    /// The first of `n + c` consecutive registers, `c` being field C.
    RegsPlusC(u8),
    /// An element or argument count.
    Count,
    /// An unsigned immediate no greater than the bound.
    Imm(u16),
    /// A signed immediate.
    SImm,
    Index(Table),
    /// A signed jump relative to the next instruction.
    Rel,
    /// A forward jump distance from the next instruction.
    Fwd,
    /// A backward jump distance from the next instruction.
    Back,
}

/// An opcode's operand layout. `b` is `bx`, `sbx` or `sj` in the formats
/// that have no B and C fields (`sJ` keeps `a` unused).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    pub format: Format,
    pub a: Operand,
    pub b: Operand,
    pub c: Operand,
}

const NO: Operand = Operand::None;
const R: Operand = Operand::Regs(1);
const R2: Operand = Operand::Regs(2);
const R3: Operand = Operand::Regs(3);
const R4: Operand = Operand::Regs(4);
const N: Operand = Operand::Count;
const K: Operand = Operand::Index(Table::Const);
const IC: Operand = Operand::Index(Table::Ic);
const AT: Operand = Operand::Index(Table::ColdAtom);
const UV: Operand = Operand::Index(Table::Upvalue);
const DYN: Operand = Operand::Index(Table::DynamicVar);

const fn imm(max: u8) -> Operand {
    Operand::Imm(max as u16)
}

const fn abc(a: Operand, b: Operand, c: Operand) -> Shape {
    Shape { format: Format::ABC, a, b, c }
}

const fn abx(a: Operand, bx: Operand) -> Shape {
    Shape { format: Format::ABx, a, b: bx, c: NO }
}

const fn asbx(a: Operand, sbx: Operand) -> Shape {
    Shape { format: Format::AsBx, a, b: sbx, c: NO }
}

const SJ: Shape = Shape { format: Format::SJ, a: NO, b: Operand::Rel, c: NO };
const CALL: Operand = Operand::RegsPlusC(2);

impl Opcode {
    #[inline]
    pub fn from_u8(op: u8) -> Option<Opcode> {
        ALL_OPCODES.get(op as usize).copied()
    }

    pub fn all() -> &'static [Opcode] {
        ALL_OPCODES
    }

    #[inline]
    pub fn is_hot(self) -> bool {
        (self as u8) < HOT_OPCODES
    }

    /// Never falls through to the next instruction.
    pub fn is_terminator(self) -> bool {
        use Opcode::*;
        matches!(self, Jmp | JmpBack | Ret | RetUndef | TailCall | TailCallSpread | TailDirectEval | TailDirectEvalSpread | Throw | ThrowError)
    }
}

impl RegOp {
    /// A narrow `ABC` instruction.
    #[inline]
    pub const fn abc(op: Opcode, a: u8, b: u8, c: u8) -> RegOp {
        RegOp(op as u32 | (a as u32) << 8 | (b as u32) << 16 | (c as u32) << 24)
    }

    /// A narrow `ABx` instruction.
    #[inline]
    pub const fn abx(op: Opcode, a: u8, bx: u16) -> RegOp {
        RegOp(op as u32 | (a as u32) << 8 | (bx as u32) << 16)
    }

    /// A narrow `AsBx` instruction.
    #[inline]
    pub const fn asbx(op: Opcode, a: u8, sbx: i16) -> RegOp {
        RegOp(op as u32 | (a as u32) << 8 | (sbx as u16 as u32) << 16)
    }

    /// A narrow `sJ` instruction; `None` when `sj` does not fit 24 bits.
    #[inline]
    pub const fn jump(op: Opcode, sj: i32) -> Option<RegOp> {
        if sj < SJ_MIN || sj > SJ_MAX {
            return None;
        }
        Some(RegOp(op as u32 | (sj as u32) << 8))
    }

    #[inline(always)]
    pub const fn op_u8(self) -> u8 {
        self.0 as u8
    }

    /// The opcode of a word of verified code.
    #[inline(always)]
    pub fn opcode(self) -> Opcode {
        ALL_OPCODES[self.op_u8() as usize]
    }

    #[inline(always)]
    pub const fn a(self) -> u8 {
        (self.0 >> 8) as u8
    }

    #[inline(always)]
    pub const fn b(self) -> u8 {
        (self.0 >> 16) as u8
    }

    #[inline(always)]
    pub const fn c(self) -> u8 {
        (self.0 >> 24) as u8
    }

    #[inline(always)]
    pub const fn bx(self) -> u16 {
        (self.0 >> 16) as u16
    }

    #[inline(always)]
    pub const fn sbx(self) -> i16 {
        (self.0 >> 16) as i16
    }

    #[inline(always)]
    pub const fn sj(self) -> i32 {
        (self.0 as i32) >> 8
    }
}

impl fmt::Debug for RegOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match Opcode::from_u8(self.op_u8()) {
            Some(op) => write!(f, "RegOp({op:?} {:#010x})", self.0),
            None => write!(f, "RegOp(?? {:#010x})", self.0),
        }
    }
}

/// A decoded instruction, narrow or wide. `b` holds `bx`, or the bits of a
/// signed `sbx` / `sj`; fields a format does not have are 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insn {
    pub op: Opcode,
    pub a: u32,
    pub b: u32,
    pub c: u32,
}

impl Insn {
    pub const fn abc(op: Opcode, a: u16, b: u16, c: u16) -> Insn {
        Insn { op, a: a as u32, b: b as u32, c: c as u32 }
    }

    pub const fn abx(op: Opcode, a: u16, bx: u32) -> Insn {
        Insn { op, a: a as u32, b: bx, c: 0 }
    }

    pub const fn asbx(op: Opcode, a: u16, sbx: i32) -> Insn {
        Insn { op, a: a as u32, b: sbx as u32, c: 0 }
    }

    pub const fn sj(op: Opcode, sj: i32) -> Insn {
        Insn { op, a: 0, b: sj as u32, c: 0 }
    }

    /// The signed `sbx` or `sj`.
    #[inline]
    pub const fn offset(&self) -> i32 {
        self.b as i32
    }

    /// Every operand fits the one-word encoding.
    pub fn fits_narrow(&self) -> bool {
        let byte = |v: u32| v < NARROW_REGS;
        match self.op.format() {
            Format::ABC => byte(self.a) && byte(self.b) && byte(self.c),
            Format::ABx => byte(self.a) && self.b <= u16::MAX as u32,
            Format::AsBx => byte(self.a) && i16::try_from(self.offset()).is_ok(),
            Format::SJ => (SJ_MIN..=SJ_MAX).contains(&self.offset()),
        }
    }

    /// Words this instruction takes: 1, or 3 when it needs `Wide`.
    pub fn words(&self) -> usize {
        if self.fits_narrow() { 1 } else { 3 }
    }

    /// Appends the shortest encoding.
    pub fn encode(&self, out: &mut Vec<RegOp>) {
        if !self.fits_narrow() {
            return self.encode_wide(out);
        }
        let (op, a) = (self.op as u32, self.a << 8);
        out.push(RegOp(match self.op.format() {
            Format::ABC => op | a | self.b << 16 | self.c << 24,
            Format::ABx | Format::AsBx => op | a | self.b << 16,
            Format::SJ => op | self.b << 8,
        }));
    }

    /// Appends the three-word encoding, whatever the operands.
    pub fn encode_wide(&self, out: &mut Vec<RegOp>) {
        let (word1, word2) = match self.op.format() {
            Format::ABC => (self.a | self.b << 16, self.c),
            Format::ABx | Format::AsBx => (self.a, self.b),
            Format::SJ => (0, self.b),
        };
        out.extend([RegOp(OP_WIDE as u32 | (self.op as u32) << 8), RegOp(word1), RegOp(word2)]);
    }

    fn operands(&self) -> [u32; 3] {
        [self.a, self.b, self.c]
    }
}

/// Decodes the instruction at `pc` (`< ops.len()`) and returns it with its
/// length in words.
pub fn decode(ops: &[RegOp], pc: usize) -> Result<(Insn, usize), VerifyErrorKind> {
    let w = ops[pc].0;
    let op = Opcode::from_u8(w as u8).ok_or(VerifyErrorKind::UnknownOpcode(w as u8))?;
    if op != Opcode::Wide {
        let a = (w >> 8) & 0xff;
        let insn = match op.format() {
            Format::ABC => Insn { op, a, b: (w >> 16) & 0xff, c: w >> 24 },
            Format::ABx => Insn { op, a, b: w >> 16, c: 0 },
            Format::AsBx => Insn { op, a, b: ((w as i32) >> 16) as u32, c: 0 },
            Format::SJ => Insn { op, a: 0, b: ((w as i32) >> 8) as u32, c: 0 },
        };
        return Ok((insn, 1));
    }
    let (Some(w1), Some(w2)) = (ops.get(pc + 1), ops.get(pc + 2)) else {
        return Err(VerifyErrorKind::TruncatedWide);
    };
    let (w1, w2) = (w1.0, w2.0);
    let inner = (w >> 8) as u8;
    let op = Opcode::from_u8(inner).ok_or(VerifyErrorKind::UnknownOpcode(inner))?;
    if op == Opcode::Wide {
        return Err(VerifyErrorKind::NestedWide);
    }
    let (insn, reserved) = match op.format() {
        Format::ABC => (Insn { op, a: w1 & 0xffff, b: w1 >> 16, c: w2 & 0xffff }, w2 >> 16),
        Format::ABx | Format::AsBx => (Insn { op, a: w1 & 0xffff, b: w2, c: 0 }, w1 >> 16),
        Format::SJ => (Insn { op, a: 0, b: w2, c: 0 }, w1),
    };
    if w >> 16 != 0 || reserved != 0 {
        return Err(VerifyErrorKind::ReservedBits);
    }
    Ok((insn, 3))
}

/// The instructions of verified code with their pcs, in order.
pub fn insns(ops: &[RegOp]) -> impl Iterator<Item = (usize, Insn)> + '_ {
    sites(ops).map(|site| (site.pc, site.insn))
}

/// Like `insns`, with the encoded end of each instruction as well.
pub fn sites(ops: &[RegOp]) -> impl Iterator<Item = RegSite> + '_ {
    let mut pc = 0;
    std::iter::from_fn(move || {
        let site = RegSite::at(ops, pc)?;
        pc = site.next;
        Some(site)
    })
}

/// An instruction at `pc`, followed by the one at `next`.
#[derive(Clone, Copy)]
pub struct RegSite {
    pub pc: usize,
    pub next: usize,
    pub insn: Insn,
}

impl RegSite {
    pub fn at(ops: &[RegOp], pc: usize) -> Option<Self> {
        if pc >= ops.len() { return None; }
        let (insn, words) = decode(ops, pc).ok()?;
        Some(Self { pc, next: pc + words, insn })
    }

    /// Where the instruction's jump goes, taken or not.
    pub fn target(&self) -> Option<usize> {
        let (shape, b, c) = (self.insn.op.shape(), self.insn.b as usize, self.insn.c as usize);
        match (shape.b, shape.c) {
            (Operand::Rel, _) => self.next.checked_add_signed(self.insn.offset() as isize),
            (Operand::Back, _) => self.next.checked_sub(b),
            (_, Operand::Back) => self.next.checked_sub(c),
            (_, Operand::Fwd) => self.next.checked_add(c),
            _ => None,
        }
    }

    pub fn successors(&self) -> impl Iterator<Item = usize> {
        (!self.insn.op.is_terminator()).then_some(self.next).into_iter().chain(self.target())
    }
}

/// The largest frame whose registers a mask tracks, one bit each.
pub const MAX_TRACKED_REGS: usize = 64;

/// Registers `first .. first + count` of a tracked frame.
pub fn register_span(first: u32, count: u32) -> u64 {
    (((1u128 << count) - 1) << first) as u64
}

/// The registers an instruction can read, and those it has written whenever
/// it completes. Return `None` if a client must assume arbitrary effects,
/// including frame suspension, direct eval and implicit calls.
pub fn register_effects(insn: &Insn) -> Option<(u64, u64)> {
    use self::register_span as span;
    use Opcode::*;
    let one = |r| span(r, 1);
    let &Insn { op, a, b, c } = insn;
    // Only the masks of a tracked frame are used. An operand past its registers is an
    // immediate, an index or a count; keep its shift in range.
    let [a, b, c_reg] = [a, b, c].map(|r| r.min(MAX_TRACKED_REGS as u32 - 1));
    // A literal can use all registers. Only a call has a two-slot prefix.
    let count = c.min(MAX_TRACKED_REGS as u32);
    Some(match op {
        LoadConst | LoadI16 | LoadSpecial | GetUpval | GetUpvalRaw | GetGlobalIC | GetGlobal | GlobalRead | NewObject
        | GetThisPropIC | MakeClosure | BuildArguments | RestArgs | LoadKey | NewRegExp | TaggedTemplate => (0, one(a)),
        GetThisMethodIC => (0, span(a, 2)),
        Mov | GetPropIC | GetProp | DeleteProp | AddI8 | AddK | BitAndK | BitImm | Neg | UnaryMisc | Convert
        | ForInInit => (one(b), one(a)),
        GetMethodIC => (one(b), span(a, 2)),
        GetIterator if c == 0 => (one(b), span(a, 2)),
        GetElem | DeleteElem | ToElemKey | Add | Sub | Mul | Div | Rem | Pow | BitAnd | BitOr | BitXor | Shl | Shr | UShr
        | StrictEq | StrictNeq | Eq | Neq | Lt | Le | Gt | Ge | Instanceof | In => (one(b) | one(c_reg), one(a)),
        IncDec if c >= u32::from(inc_dec::POST_INC) => (one(b), one(a) | one(b)),
        IncDec => (one(b), one(a)),
        IncJmpBackLt | IncJmpBackLe => (one(a) | one(b), one(a)),
        DecJmpBackGe0 => (one(a), one(a)),
        NewArray => (span(b, count), one(a)),
        Call | Construct => (span(b, count + 2), one(a)),
        CallSpread | ConstructSpread => (span(b, 3), one(a)),
        TailCall => (span(b, count + 2), 0),
        ForwardCall => (span(b, 3) | one(c_reg), one(a) | one(c_reg)),
        IteratorNext => (span(b, 2), span(a, 2)),
        IteratorRest => (span(b, 2), one(a)),
        IteratorClose => (one(a), 0),
        CopyDataProps => (one(a) | span(b, 1 + count), 0),
        // Only an iteration that goes on writes the key.
        ForInNext => (span(b, 3), 0),
        SetElem => (one(a) | one(b) | one(c_reg), 0),
        DefineComputedProp | DefineMethod => (one(a) | span(b, 2), 0),
        SetPropIC | SetProp | DefinePropIC | DefineProp | SetPrototype | ArrayAppend | SetGlobalResolved | JmpFalseLt
        | JmpFalseLe | JmpFalseGt | JmpFalseGe | JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq => {
            (one(a) | one(b), 0)
        }
        ClassOp if matches!(c as u8, class_op::SET_HOME | class_op::INIT_INSTANCE_FIELDS) =>
            (one(a) | one(b), 0),
        GlobalWrite if b != u32::from(global_write::ANNEX_B_EVAL) => (one(a), 0),
        CheckTdz | CheckThis | SetUpval | InitUpval | SetGlobalIC | SetGlobal | SetThisPropIC | JmpFalse | JmpTrue
        | JmpNullish | JmpNotNullish | JmpNotUndef | Ret | Throw => (one(a), 0),
        // The locals a closure captured are live throughout.
        CloseUpval | Jmp | JmpBack | RetUndef | DeclareGlobals | ThrowError => (0, 0),
        _ => return None,
    })
}

/// A protected pc range `[start_pc, end_pc)` and where its exceptions go.
/// A function lists them innermost first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExceptionHandler {
    pub start_pc: u32,
    pub end_pc: u32,
    pub handler_pc: u32,
    /// Receives the thrown (or returned) value; `NO_REG` to drop it.
    pub val_reg: u16,
    /// `NO_REG` for a catch; for a finally, receives the completion kind
    /// (1 throw, 2 return).
    pub kind_reg: u16,
}

const _: () = assert!(std::mem::size_of::<ExceptionHandler>() == 16);

impl ExceptionHandler {
    #[inline]
    pub fn covers(&self, pc: u32) -> bool {
        self.start_pc <= pc && pc < self.end_pc
    }

    #[inline]
    pub fn is_finally(&self) -> bool {
        self.kind_reg != NO_REG
    }
}

/// The innermost handler covering `pc` (only finally handlers when
/// `finally_only`, as a generator's `return()` runs).
pub fn find_handler(handlers: &[ExceptionHandler], pc: u32, finally_only: bool) -> Option<ExceptionHandler> {
    handlers.iter().copied().find(|h| h.covers(pc) && (!finally_only || h.is_finally()))
}

/// The lengths of the tables a function's operands index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableLens {
    pub consts: usize,
    pub ic_atoms: usize,
    pub cold_atoms: usize,
    pub upvalues: usize,
    pub children: usize,
    pub regexps: usize,
    pub templates: usize,
    pub dynamic_vars: usize,
    pub global_decls: usize,
}

impl TableLens {
    pub fn count(&self, table: Table) -> usize {
        match table {
            Table::Const => self.consts,
            Table::Ic => self.ic_atoms,
            Table::ColdAtom => self.cold_atoms,
            Table::Upvalue => self.upvalues,
            Table::Child => self.children,
            Table::RegExp => self.regexps,
            Table::Template => self.templates,
            Table::DynamicVar => self.dynamic_vars,
            Table::GlobalDecls => self.global_decls,
        }
    }
}

/// What the verifier and disassembler read of a compiled function.
#[derive(Clone, Copy, Debug)]
pub struct RegCode<'a> {
    pub ops: &'a [RegOp],
    pub handlers: &'a [ExceptionHandler],
    /// Registers `0..frame_size`; the parameters are the first `param_count`.
    pub frame_size: u16,
    pub param_count: u16,
    pub tables: TableLens,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyErrorKind {
    Empty,
    /// More instructions than a `u32` pc addresses.
    TooLong,
    FrameBelowParams,
    UnknownOpcode(u8),
    /// A `Wide` escape without its two operand words.
    TruncatedWide,
    /// A `Wide` escape around another.
    NestedWide,
    /// Nonzero `Wide` flags or padding.
    ReservedBits,
    /// A field the opcode does not use is not zero.
    UnusedOperand,
    /// Registers `reg .. reg + count` reach past the frame.
    Register { reg: u32, count: u32 },
    Index { table: Table, index: u32 },
    Immediate { value: u32, max: u16 },
    BranchOutOfRange { target: i64 },
    /// A jump into the middle of a `Wide` instruction.
    BranchIntoInstruction { target: u32 },
    /// The last instruction can fall through past the end.
    FallsOffEnd,
    HandlerRange { index: u32 },
    HandlerTarget { index: u32 },
    HandlerRegister { index: u32, reg: u16 },
    /// A handler partly overlaps, or encloses, one listed after it.
    HandlerOrder { index: u32 },
}

/// Why bytecode was rejected, at the pc of the offending instruction (0 for
/// a function-level or handler-table fault).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifyError {
    pub pc: u32,
    pub kind: VerifyErrorKind,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid register bytecode at pc {}: {:?}", self.pc, self.kind)
    }
}

impl std::error::Error for VerifyError {}

struct Starts(Vec<u64>);

impl Starts {
    fn new(len: usize) -> Self {
        Starts(vec![0; len.div_ceil(64)])
    }

    fn set(&mut self, pc: usize) {
        self.0[pc / 64] |= 1 << (pc % 64);
    }

    fn get(&self, pc: usize) -> bool {
        self.0.get(pc / 64).is_some_and(|w| w & (1 << (pc % 64)) != 0)
    }
}

/// Checks everything the register VM and its native tiers assume of `code`
/// without testing it again:
/// - every word decodes: known opcodes, complete and unnested `Wide`
///   escapes, zero reserved bits and unused fields;
/// - the last instruction never falls through, so execution stays in bounds;
/// - every register operand, register pair and register window (call
///   windows `b + 2 + c`, array elements `b + c`) lies below `frame_size`,
///   and `frame_size >= param_count`;
/// - every table index is in bounds and every immediate within its range;
/// - every jump lands on an instruction start (never inside a `Wide`);
/// - every handler range lies on instruction boundaries, its target is an
///   instruction start, its registers lie in the frame, and handlers are
///   listed innermost first (nested or disjoint).
pub fn verify_reg_bytecode(code: &RegCode<'_>) -> Result<(), VerifyError> {
    let err = |pc: usize, kind| VerifyError { pc: pc as u32, kind };
    let (ops, len) = (code.ops, code.ops.len());
    if len == 0 {
        return Err(err(0, VerifyErrorKind::Empty));
    }
    if len > u32::MAX as usize {
        return Err(err(0, VerifyErrorKind::TooLong));
    }
    if code.frame_size < code.param_count {
        return Err(err(0, VerifyErrorKind::FrameBelowParams));
    }
    let mut starts = Starts::new(len);
    // `(pc, target)` of every jump, checked once every start is known.
    let mut jumps: Vec<(usize, i64)> = Vec::new();
    let (mut pc, mut last) = (0, (0, Opcode::RetUndef));
    while pc < len {
        let (insn, words) = decode(ops, pc).map_err(|k| err(pc, k))?;
        starts.set(pc);
        let next = pc + words;
        check_operands(code, &insn, next, |target| jumps.push((pc, target))).map_err(|k| err(pc, k))?;
        last = (pc, insn.op);
        pc = next;
    }
    if !last.1.is_terminator() {
        return Err(err(last.0, VerifyErrorKind::FallsOffEnd));
    }
    for (pc, target) in jumps {
        if target < 0 || target >= len as i64 {
            return Err(err(pc, VerifyErrorKind::BranchOutOfRange { target }));
        }
        if !starts.get(target as usize) {
            return Err(err(pc, VerifyErrorKind::BranchIntoInstruction { target: target as u32 }));
        }
    }
    verify_handlers(code, &starts).map_err(|k| err(0, k))
}

fn check_operands(code: &RegCode<'_>, insn: &Insn, next: usize, mut jump: impl FnMut(i64)) -> Result<(), VerifyErrorKind> {
    let shape = insn.op.shape();
    let frame = code.frame_size as u64;
    for (kind, value) in [shape.a, shape.b, shape.c].into_iter().zip(insn.operands()) {
        let window = |count: u64| {
            if value as u64 + count > frame {
                Err(VerifyErrorKind::Register { reg: value, count: count as u32 })
            } else {
                Ok(())
            }
        };
        match kind {
            Operand::None if value != 0 => return Err(VerifyErrorKind::UnusedOperand),
            Operand::None | Operand::Count | Operand::SImm => {}
            Operand::Regs(n) => window(n as u64)?,
            Operand::RegsPlusC(n) => window(n as u64 + insn.c as u64)?,
            Operand::Imm(max) if value > max as u32 => return Err(VerifyErrorKind::Immediate { value, max }),
            Operand::Imm(_) => {}
            Operand::Index(table) if value as usize >= code.tables.count(table) => {
                return Err(VerifyErrorKind::Index { table, index: value });
            }
            Operand::Index(_) => {}
            Operand::Rel => jump(next as i64 + value as i32 as i64),
            Operand::Fwd => jump(next as i64 + value as i64),
            Operand::Back => jump(next as i64 - value as i64),
        }
    }
    if insn.op == Opcode::ThrowError {
        let named = insn.a == throw_error::CONST_ASSIGN as u32;
        if named && insn.b as usize >= code.tables.cold_atoms {
            return Err(VerifyErrorKind::Index { table: Table::ColdAtom, index: insn.b });
        }
        if !named && insn.b != 0 {
            return Err(VerifyErrorKind::UnusedOperand);
        }
    }
    Ok(())
}

fn verify_handlers(code: &RegCode<'_>, starts: &Starts) -> Result<(), VerifyErrorKind> {
    let len = code.ops.len();
    let boundary = |pc: u32| pc as usize == len || starts.get(pc as usize);
    for (i, h) in code.handlers.iter().enumerate() {
        let index = i as u32;
        if h.start_pc >= h.end_pc || h.end_pc as usize > len || !boundary(h.start_pc) || !boundary(h.end_pc) {
            return Err(VerifyErrorKind::HandlerRange { index });
        }
        if h.handler_pc as usize >= len || !starts.get(h.handler_pc as usize) {
            return Err(VerifyErrorKind::HandlerTarget { index });
        }
        for reg in [h.val_reg, h.kind_reg] {
            if reg != NO_REG && reg >= code.frame_size {
                return Err(VerifyErrorKind::HandlerRegister { index, reg });
            }
        }
        // An earlier (inner) range is inside this one or apart from it.
        let ordered = code.handlers[..i].iter().all(|inner| {
            inner.end_pc <= h.start_pc || h.end_pc <= inner.start_pc || (h.start_pc <= inner.start_pc && inner.end_pc <= h.end_pc)
        });
        if !ordered {
            return Err(VerifyErrorKind::HandlerOrder { index });
        }
    }
    Ok(())
}

/// A listing of `code`, one instruction per line with absolute jump
/// targets, then its handlers. Words that do not decode are shown raw.
pub fn disassemble_reg(code: &RegCode<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "frame_size {} params {}", code.frame_size, code.param_count);
    let mut pc = 0;
    while pc < code.ops.len() {
        match decode(code.ops, pc) {
            Ok((insn, words)) => {
                let _ = write!(out, "{pc:04}  {}{:?}", if words == 3 { "wide " } else { "" }, insn.op);
                write_operands(&mut out, &insn, pc + words);
                out.push('\n');
                pc += words;
            }
            Err(kind) => {
                let _ = writeln!(out, "{pc:04}  .word {:#010x}  ; {kind:?}", code.ops[pc].0);
                pc += 1;
            }
        }
    }
    for h in code.handlers {
        let _ = write!(out, "handler [{:04}, {:04}) -> {:04}", h.start_pc, h.end_pc, h.handler_pc);
        if h.val_reg != NO_REG {
            let _ = write!(out, " value r{}", h.val_reg);
        }
        if h.is_finally() {
            let _ = write!(out, " finally kind r{}", h.kind_reg);
        }
        out.push('\n');
    }
    out
}

fn write_operands(out: &mut String, insn: &Insn, next: usize) {
    let shape = insn.op.shape();
    let fields = [shape.a, shape.b, shape.c].into_iter().zip(insn.operands()).filter(|(kind, _)| *kind != Operand::None);
    for (i, (kind, value)) in fields.enumerate() {
        out.push_str(if i == 0 { " " } else { ", " });
        let regs = |count: u32| match count {
            0 => format!("r{value}[]"),
            1 => format!("r{value}"),
            _ => format!("r{value}..r{}", value + count - 1),
        };
        let text = match kind {
            Operand::None => String::new(),
            Operand::Regs(n) => regs(n as u32),
            Operand::RegsPlusC(n) => regs(n as u32 + insn.c),
            Operand::Count | Operand::Imm(_) => format!("#{value}"),
            Operand::SImm => format!("#{}", value as i32),
            Operand::Index(table) => format!("{}{value}", table_prefix(table)),
            Operand::Rel => format!("-> {:04}", next as i64 + value as i32 as i64),
            Operand::Fwd => format!("-> {:04}", next as i64 + value as i64),
            Operand::Back => format!("-> {:04}", next as i64 - value as i64),
        };
        out.push_str(&text);
    }
}

fn table_prefix(table: Table) -> &'static str {
    match table {
        Table::Const => "k",
        Table::Ic => "ic",
        Table::ColdAtom => "atom",
        Table::Upvalue => "uv",
        Table::Child => "fn",
        Table::RegExp => "re",
        Table::Template => "tpl",
        Table::DynamicVar => "dyn",
        Table::GlobalDecls => "decls",
    }
}
