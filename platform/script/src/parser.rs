use relax_api::relax_api;
use crate::makepad_error_log::*;
use crate::makepad_live_id::live_id::*;
use crate::makepad_live_id::makepad_live_id_macros::*;
use crate::opcode::*;
use crate::tokenizer::*;
use crate::value::*;
use std::ops::Range;

macro_rules! error {
    ($self:expr, $tokenizer:expr, $($arg:tt)*) => {
        $self.report_error($tokenizer, format!("{} (from: {}:{})", format!($($arg)*), file!(), line!()))
    }
}

/// Structured parser feedback retained for hosts that need to validate source
/// without executing it. Positions are zero-based and relative to the parser's
/// configured source offsets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptParserDiagnostic {
    pub line: u32,
    pub column: u32,
    pub message: String,
}

/// A number literal wider or narrower than a `ScriptValue` carries inline
/// (`0xffu8`, `-32768i16`, `0xffff_ffff_ffff_ffffu64`): `Opcode::PUSH_CONST`
/// indexes it in `ScriptParser::const_scalars`, all of its bits intact.
#[relax_api(plain, run)]
#[repr(C, u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConstScalar {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U64(u64),
    I64(i64),
    /// An unsuffixed integer above 40 bits.
    AbstractU64(u64),
}

/// Maximum retained diagnostics for one parser instance.
///
/// The parser still marks `had_error` after this limit so callers cannot treat
/// a malformed source as valid just because feedback was bounded.
pub const MAX_PARSER_DIAGNOSTICS: usize = 64;

/// Whether the caller has supplied the whole text at the end of this parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEnd {
    Final,
    MoreMayCome,
}

/// The warnings the parser gives `source` parsed alone, nothing run (see
/// [`ScriptParser::warnings`]): what a tool can check in text before it is evaluated.
pub fn parse_warnings(source: &str) -> Vec<ScriptParserDiagnostic> {
    let mut heap = crate::heap::ScriptHeap::default();
    let mut tokenizer = ScriptTokenizer::default();
    tokenizer.tokenize(source, &mut heap);
    tokenizer.finish(&mut heap);
    let mut parser = ScriptParser::default();
    parser.set_emit_errors(false);
    parser.parse(&tokenizer, "", (0, 0), &[]);
    parser.warnings
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum State {
    BeginStmt {
        last_was_sep: bool,
    },
    BeginExpr {
        required: bool,
    },
    EndExpr,
    EndStmt {
        last: u32,
    },

    EscapedId,

    ForIdent {
        idents: u32,
        index: u32,
        /// The `(` of `for (x, y) in z` is open: its `)` comes before `in`.
        round: bool,
    },
    ForBody {
        idents: u32,
        index: u32,
        /// Code index where the source expression starts.
        expr_start: u32,
    },
    ForExpr {
        code_start: u32,
    },
    ForBlock {
        code_start: u32,
    },
    Loop {
        index: u32,
    },
    While {
        index: u32,
    },
    WhileTest {
        code_start: u32,
    },

    // `stmt`: the if sits in statement position (its value is only popped
    // to `me`, or kept as the block's value when last), so when no arm
    // leaves a value the if leaves none either. In expression position a
    // valueless arm yields nil. `true_valued`: the true arm left a value.
    IfTest {
        index: u32,
        stmt: bool,
    },
    IfTrueExpr {
        if_start: u32,
        stmt: bool,
    },
    IfTrueBlock {
        if_start: u32,
        last_was_sep: bool,
        stmt: bool,
    },
    IfMaybeElse {
        if_start: u32,
        was_block: bool,
        stmt: bool,
        true_valued: bool,
    },
    IfElse {
        else_start: u32,
        stmt: bool,
        true_valued: bool,
    },
    IfElseExpr {
        else_start: u32,
        stmt: bool,
        true_valued: bool,
    },
    IfElseBlock {
        else_start: u32,
        last_was_sep: bool,
        stmt: bool,
        true_valued: bool,
    },

    OkTest {
        index: u32,
    },
    OkTestBlock {
        ok_start: u32,
        last_was_sep: bool,
    },
    OkTestExpr {
        ok_start: u32,
    },

    TryTest {
        index: u32,
    },
    TryTestBlock {
        try_start: u32,
        last_was_sep: bool,
    },
    TryTestExpr {
        try_start: u32,
    },
    /// Between the protected branch and the fallback. `allow_catch` is true
    /// until the one-shot contextual `catch` separator has been consumed, so
    /// an append-only streaming continuation (whose checkpoint retains this
    /// state) cannot reinterpret a later identifier named `catch` as another
    /// separator. `catch` is not a global keyword.
    TryErrBlockOrExpr {
        allow_catch: bool,
        canonical_catch: bool,
        protected_was_block: bool,
        try_start: u32,
    },
    TryErrBlock {
        canonical_catch: bool,
        err_start: u32,
        last_was_sep: bool,
    },
    TryErrExpr {
        err_start: u32,
    },
    TryOk {
        err_start: u32,
        was_block: bool,
    },
    TryOkBlockOrExpr,
    TryOkBlock {
        ok_start: u32,
        last_was_sep: bool,
    },
    TryOkExpr {
        ok_start: u32,
    },

    FnMaybeLet {
        index: u32,
    },
    FnLetMaybeArgs,
    FnArgList {
        lambda: bool,
    },
    FnArgMaybeType {
        lambda: bool,
        index: u32,
    },
    FnArgType {
        lambda: bool,
        index: u32,
    },
    FnArgTypeAssign {
        lambda: bool,
        index: u32,
    },

    FnBody {
        lambda: bool,
    },
    FnReturnType {
        lambda: bool,
    },
    FnBodyTyped {
        lambda: bool,
    },
    EndFnBlock {
        fn_slot: u32,
        last_was_sep: bool,
        index: u32,
    },
    EndFnExpr {
        fn_slot: u32,
        index: u32,
    },
    EmitFnArgTyped {
        index: u32,
    },
    EmitFnArgDyn {
        index: u32,
    },

    EmitUnary {
        what_op: LiveId,
        index: u32,
    },
    EmitSplat {
        index: u32,
    },
    EmitOp {
        what_op: LiveId,
        index: u32,
        slot_assign: Option<LiveId>,
        /// Where the right operand's code starts: an operand that is one
        /// constant push (and only that) folds into the op's immediate.
        rhs_start: u32,
    },
    EmitFieldAssign {
        what_op: LiveId,
        index: u32,
    },
    EmitIndexAssign {
        what_op: LiveId,
        index: u32,
    },

    EndBare,
    EndBareSquare,
    /// Closes the list a `for` in value position collects into.
    EndForList,
    EndProto,
    EndProtoInherit,
    EndScopeInherit,
    EndFieldInherit,
    EndIndexInherit,
    EndRound,

    CallMaybeDo {
        is_method: bool,
        index: u32,
    },
    EmitCallFromDo {
        is_method: bool,
        index: u32,
    },
    EndCall {
        is_method: bool,
        index: u32,
    },
    ArrayIndex,

    EmitReturn {
        index: u32,
        code_len_before: u32,
    },
    EmitBreak {
        index: u32,
    },
    EmitContinue {
        index: u32,
    },

    Use {
        index: u32,
    },
    Let {
        index: u32,
    },
    LetDynOrTyped {
        index: u32,
        name: LiveId,
    },
    LetType {
        index: u32,
    },
    LetTypedAssign {
        index: u32,
    },
    EmitLetDyn {
        index: u32,
        name: LiveId,
    },
    EmitLetTyped {
        index: u32,
    },

    // Destructuring patterns
    // We collect binding ids in the code stream, then after RHS we emit extraction opcodes
    // Defaults are stored separately and ?= is emitted after extraction
    LetArrayDestruct {
        index: u32,
        count: u32,
        ids_start: u32,
    }, // parsing [x, y, ...] pattern
    LetArrayDestructEl {
        index: u32,
        count: u32,
        binding_id: LiveId,
        ids_start: u32,
    }, // after identifier, maybe = default
    LetArrayDestructDefault {
        index: u32,
        count: u32,
        binding_id: LiveId,
        ids_start: u32,
        default_start: u32,
    }, // parsing default expr
    LetArrayDestructRhs {
        index: u32,
        count: u32,
        ids_start: u32,
        defaults_start: u32,
    }, // after ], before =
    EmitLetArrayDestruct {
        index: u32,
        count: u32,
        ids_start: u32,
        defaults_start: u32,
    }, // after RHS, emit opcodes

    // Nested object pattern inside array: let [{x}] = ...
    LetArrayDestructNestedObject {
        index: u32,
        outer_count: u32,
        outer_ids_start: u32,
        nested_count: u32,
    },
    LetArrayDestructNestedObjectEl {
        index: u32,
        outer_count: u32,
        outer_ids_start: u32,
        nested_count: u32,
        binding_id: LiveId,
    },

    // Nested array pattern inside array: let [[x]] = ...
    LetArrayDestructNestedArray {
        index: u32,
        outer_count: u32,
        outer_ids_start: u32,
        nested_count: u32,
    },
    LetArrayDestructNestedArrayEl {
        index: u32,
        outer_count: u32,
        outer_ids_start: u32,
        nested_count: u32,
        binding_id: LiveId,
    },

    LetObjectDestruct {
        index: u32,
        count: u32,
        ids_start: u32,
    }, // parsing {x, y, ...} pattern
    LetObjectDestructEl {
        index: u32,
        count: u32,
        binding_id: LiveId,
        ids_start: u32,
    }, // after identifier, maybe = default
    LetObjectDestructDefault {
        index: u32,
        count: u32,
        binding_id: LiveId,
        ids_start: u32,
        default_start: u32,
    }, // parsing default expr
    LetObjectDestructRhs {
        index: u32,
        count: u32,
        ids_start: u32,
        defaults_start: u32,
    }, // after }, before =
    EmitLetObjectDestruct {
        index: u32,
        count: u32,
        ids_start: u32,
        defaults_start: u32,
    }, // after RHS, emit opcodes
    Var {
        index: u32,
    },
    VarDynOrTyped {
        index: u32,
        name: LiveId,
    },
    VarType {
        index: u32,
    },
    VarTypedAssign {
        index: u32,
    },
    EmitVarDyn {
        index: u32,
        name: LiveId,
    },
    EmitVarTyped {
        index: u32,
    },

    MatchSubject {
        temp_id: LiveId,
        index: u32,
    },
    MatchBlock {
        temp_id: LiveId,
        index: u32,
    },
    MatchArmPattern {
        temp_id: LiveId,
        first: bool,
        prev_else_start: u32,
        index: u32,
    },
    MatchArmArrow {
        temp_id: LiveId,
        prev_else_start: u32,
        index: u32,
    },
    MatchArmBody {
        temp_id: LiveId,
        if_start: u32,
        prev_else_start: u32,
        index: u32,
    },
    MatchArmBlock {
        temp_id: LiveId,
        if_start: u32,
        prev_else_start: u32,
        last_was_sep: bool,
        index: u32,
    },
    MatchWildcardArrow {
        prev_else_start: u32,
        index: u32,
    },
    MatchWildcardBody {
        prev_else_start: u32,
        index: u32,
    },
    MatchWildcardBlock {
        prev_else_start: u32,
        last_was_sep: bool,
        index: u32,
    },
    MatchMaybeArm {
        temp_id: LiveId,
        if_start: u32,
        prev_else_start: u32,
        index: u32,
    },
    MatchWildcardEnd {
        prev_else_start: u32,
        index: u32,
    },

    // Short-circuit evaluation - patches TEST opcode jump after second operand.
    // `what_op` is retained so a later, tighter-binding logical operator keeps
    // this jump open until its whole right-hand expression has been emitted
    // (`a || b && c` is `a || (b && c)`); it also survives streaming checkpoints.
    ShortCircuitEnd {
        test_slot: u32,
        what_op: LiveId,
    },
    // Short-circuit ?= - emits ASSIGN after RHS, then patches jump
    ShortCircuitAssignEnd {
        test_slot: u32,
        index: u32,
    },
}

impl State {
    /// Whether this state is an unclosed `( )` / `[ ]` context (grouping, call
    /// args, array literal, or index). Inside these, newlines are insignificant
    /// and expressions continue across them (Python/Swift/JS-style).
    fn is_round_square_container(&self) -> bool {
        matches!(
            self,
            State::EndRound | State::EndCall { .. } | State::EndBareSquare | State::ArrayIndex
        )
    }

    /// Whether this state is an unclosed `{ }` / statement-list context, where
    /// newlines DO delimit statements (function/match/block bodies, object and
    /// bare blocks).
    fn is_statement_container(&self) -> bool {
        matches!(
            self,
            State::EndProto
                | State::EndProtoInherit
                | State::EndScopeInherit
                | State::EndFieldInherit
                | State::EndIndexInherit
                | State::EndBare
                | State::EndFnBlock { .. }
                | State::EndFnExpr { .. }
                | State::MatchArmBody { .. }
                | State::MatchArmBlock { .. }
                | State::MatchWildcardBody { .. }
                | State::MatchWildcardBlock { .. }
        )
    }

    pub(crate) fn is_short_circuit_op(op: LiveId) -> bool {
        op == id!(&&) || op == id!(||) || op == id!(|?) || op == id!(??)
    }

    fn short_circuit_opcode(op: LiveId) -> Opcode {
        match op {
            id!(&&) => Opcode::LOGIC_AND_TEST,
            id!(||) => Opcode::LOGIC_OR_TEST,
            id!(|?) | id!(??) => Opcode::NIL_OR_TEST,
            _ => Opcode::NOP,
        }
    }
}

// we have a stack, and we have operations
// operators:
/*
Order list from highest prio to lowest
1 Identifierpath
2 Method calls
3 Field expression
4 Functioncall, array index
5 ? ** (right associative)
6 unary - ! * borrow
7 as
8 * /  %
9 + -
10 << >>
11 &
12 ^
13 |
14 == != < > <= >=
15 &&
16 ||
17 = += -= *= /= %=
18 &= |= ^= <<= >>=
19 return break
*/

impl State {
    pub(crate) fn operator_order(op: LiveId) -> usize {
        match op {
            id!(.) => 3,
            id!(.?) => 3,
            // Tighter than a unary on its left: `-x ** 2` is `-(x ** 2)`.
            id!(**) => 5,
            id!(*) | id!(/) | id!(%) => 8,
            id!(+) | id!(-) => 9,
            id!(<<) | id!(>>) => 10,
            id!(&) => 11,
            id!(^) => 12,
            id!(|) => 13,
            id!(-:) => 14,
            id!(++) => 14,
            id!(<) | id!(>) | id!(<=) | id!(>=) => 14,
            id!(===) | id!(!==) | id!(==) | id!(!=) => 15,
            id!(is) => 15,
            id!(&&) => 16,
            id!(||) | id!(|?) | id!(??) => 17,
            id!(..) | id!(..=) => 18,
            id!(:)
            | id!(:=)
            | id!(=)
            | id!(>:)
            | id!(<:)
            | id!(^:)
            | id!(+:)
            | id!(+=)
            | id!(-=)
            | id!(*=)
            | id!(/=)
            | id!(%=) => 19,
            id!(&=) | id!(|=) | id!(^=) | id!(<<=) | id!(>>=) | id!(?=) => 20,
            _ => 0,
        }
    }

    fn is_assign_operator(op: LiveId) -> bool {
        match op {
            id!(=)
            | id!(:)
            | id!(:=)
            | id!(+=)
            | id!(<:)
            | id!(+:)
            | id!(-=)
            | id!(*=)
            | id!(/=)
            | id!(%=)
            | id!(&=)
            | id!(|=)
            | id!(^=)
            | id!(<<=)
            | id!(>>=)
            | id!(?=) => true,
            _ => false,
        }
    }

    fn operator_supports_inline_number(op: LiveId) -> bool {
        match op {
            id!(**)
            | id!(*)
            | id!(/)
            | id!(%)
            | id!(+)
            | id!(-)
            | id!(<<)
            | id!(>>)
            | id!(&)
            | id!(^)
            | id!(|)
            | id!(<)
            | id!(>)
            | id!(<=)
            | id!(>=) => true,
            _ => false,
        }
    }

    /// The read half of a field-inherit write: `obj.f += {..}` reads the field's value, a path
    /// `a.b +: {..}` builds on the instance copy of the named child or property.
    fn field_inherit_read(op: LiveId) -> Opcode {
        if op == id!(+:) {
            Opcode::FIELD_SLOT_READ
        } else {
            Opcode::FIELD_INHERIT_READ
        }
    }

    fn operator_to_field_assign(op: LiveId) -> ScriptValue {
        match op {
            id!(=) | id!(:) => Opcode::ASSIGN_FIELD,
            id!(+=) => Opcode::ASSIGN_FIELD_ADD,
            id!(-=) => Opcode::ASSIGN_FIELD_SUB,
            id!(*=) => Opcode::ASSIGN_FIELD_MUL,
            id!(/=) => Opcode::ASSIGN_FIELD_DIV,
            id!(%=) => Opcode::ASSIGN_FIELD_MOD,
            id!(&=) => Opcode::ASSIGN_FIELD_AND,
            id!(|=) => Opcode::ASSIGN_FIELD_OR,
            id!(^=) => Opcode::ASSIGN_FIELD_XOR,
            id!(<<=) => Opcode::ASSIGN_FIELD_SHL,
            id!(>>=) => Opcode::ASSIGN_FIELD_SHR,
            id!(?=) => Opcode::ASSIGN_FIELD_IFNIL,
            id!(:=) => Opcode::ASSIGN_FIELD_VEC,
            _ => Opcode::NOP,
        }
        .into()
    }

    fn operator_to_index_assign(op: LiveId) -> ScriptValue {
        match op {
            id!(=) => Opcode::ASSIGN_INDEX,
            id!(+=) => Opcode::ASSIGN_INDEX_ADD,
            id!(-=) => Opcode::ASSIGN_INDEX_SUB,
            id!(*=) => Opcode::ASSIGN_INDEX_MUL,
            id!(/=) => Opcode::ASSIGN_INDEX_DIV,
            id!(%=) => Opcode::ASSIGN_INDEX_MOD,
            id!(&=) => Opcode::ASSIGN_INDEX_AND,
            id!(|=) => Opcode::ASSIGN_INDEX_OR,
            id!(^=) => Opcode::ASSIGN_INDEX_XOR,
            id!(<<=) => Opcode::ASSIGN_INDEX_SHL,
            id!(>>=) => Opcode::ASSIGN_INDEX_SHR,
            id!(?=) => Opcode::ASSIGN_INDEX_IFNIL,
            _ => Opcode::NOP,
        }
        .into()
    }

    fn operator_to_unary(op: LiveId) -> ScriptValue {
        match op {
            id!(~) => Opcode::LOG,
            id!(!) => Opcode::NOT,
            id!(-) => Opcode::NEG,
            id!(+) => Opcode::NOP,
            _ => Opcode::NOP,
        }
        .into()
    }

    fn operator_to_opcode(op: LiveId) -> ScriptValue {
        match op {
            id!(**) => Opcode::POW,
            id!(*) => Opcode::MUL,
            id!(/) => Opcode::DIV,
            id!(%) => Opcode::MOD,
            id!(+) => Opcode::ADD,
            id!(-) => Opcode::SUB,
            id!(<<) => Opcode::SHL,
            id!(>>) => Opcode::SHR,
            id!(&) => Opcode::AND,
            id!(^) => Opcode::XOR,
            id!(|) => Opcode::OR,
            id!(++) => Opcode::CONCAT,
            id!(is) => Opcode::IS,
            id!(==) => Opcode::EQ,
            id!(!=) => Opcode::NEQ,
            id!(<) => Opcode::LT,
            id!(>) => Opcode::GT,
            id!(<=) => Opcode::LEQ,
            id!(>=) => Opcode::GEQ,
            id!(===) => Opcode::SHALLOW_EQ,
            id!(!==) => Opcode::SHALLOW_NEQ,

            // &&, ||, |? are handled specially for short-circuit evaluation
            id!(&&) => Opcode::LOGIC_AND_TEST,
            id!(||) => Opcode::LOGIC_OR_TEST,
            id!(|?) | id!(??) => Opcode::NIL_OR_TEST,
            id!(:) => Opcode::ASSIGN_ME,
            id!(:=) => Opcode::ASSIGN_ME_VEC,
            id!(<:) => Opcode::ASSIGN_ME_BEFORE,
            id!(>:) => Opcode::ASSIGN_ME_AFTER,
            id!(^:) => Opcode::ASSIGN_ME_BEGIN,
            id!(=) => Opcode::ASSIGN,
            id!(+=) => Opcode::ASSIGN_ADD,
            id!(-=) => Opcode::ASSIGN_SUB,
            id!(*=) => Opcode::ASSIGN_MUL,
            id!(/=) => Opcode::ASSIGN_DIV,
            id!(%=) => Opcode::ASSIGN_MOD,
            id!(&=) => Opcode::ASSIGN_AND,
            id!(|=) => Opcode::ASSIGN_OR,
            id!(^=) => Opcode::ASSIGN_XOR,
            id!(<<=) => Opcode::ASSIGN_SHL,
            id!(>>=) => Opcode::ASSIGN_SHR,
            id!(?=) => Opcode::ASSIGN_IFNIL,
            id!(..) => Opcode::RANGE,
            id!(..=) => Opcode::RANGE_INCLUSIVE,
            id!(.) => Opcode::FIELD,
            id!(.?) => Opcode::FIELD_NIL,
            id!(me.) => Opcode::ME_FIELD,
            id!(?) => Opcode::RETURN_IF_ERR,
            _ => Opcode::NOP,
        }
        .into()
    }

    /// Whether the pending operator applies before `next`, which follows it.
    /// Assignments and `**` group from the right: `a ** b ** c` is `a ** (b ** c)`.
    fn binds_before(pending: LiveId, next: LiveId) -> bool {
        if Self::is_assign_operator(pending) && Self::is_assign_operator(next) {
            return false;
        }
        let (pending, order) = (Self::operator_order(pending), Self::operator_order(next));
        pending < order || pending == order && next != id!(**)
    }

    fn is_heq_prio(&self, other: State) -> bool {
        match (self, other) {
            (Self::EmitOp { what_op: pending, .. }, Self::EmitOp { what_op: next, .. }) => Self::binds_before(*pending, next),
            _ => false,
        }
    }
}

/// Represents a nested destructuring pattern (one level deep for now)
#[derive(Clone, Debug)]
pub enum NestedPattern {
    /// Nested object pattern like {x, y} - stores binding ids
    Object(Vec<LiveId>),
    /// Nested array pattern like [x, y] - stores binding ids
    Array(Vec<LiveId>),
}

/// An open pattern owns the suffix of each pending list starting at its base.
#[derive(Clone, Copy, Debug)]
struct PatternFrame {
    depth: u32,
    defaults_base: u32,
    nested_base: u32,
}

#[derive(Clone)]
struct DestructDefault {
    binding: LiveId,
    code: Vec<ScriptValue>,
    map: Vec<Option<u32>>,
    records: CodeRecords,
}

type SlotFrame = (u32, Vec<LiveId>, Vec<(u32, u32)>, u32);

/// Recorded opcode positions and boundaries, relative to the start of moved code.
#[derive(Clone, Default)]
struct CodeRecords {
    reads: Vec<(u32, LiveId, u32)>,
    keyed_reads: Vec<(u32, LiveId)>,
    lets: Vec<(u32, LiveId, u32)>,
    vars: Vec<u32>,
    assigns: Vec<(u32, LiveId, u32, Opcode)>,
    ends: Vec<(u32, u32)>,
    slot_frames: Vec<SlotFrame>,
    valueless_end: Option<u32>,
    last_jump_target: Option<u32>,
}

/// Shift a whole finished body, preserving the sentinel for slots never bound.
fn shift_slot_frame(frame: &mut SlotFrame, from: u32, to: u32) {
    frame.0 = frame.0 - from + to;
    frame.3 = frame.3 - from + to;
    for span in &mut frame.2 {
        if *span != (0, 0) {
            *span = (span.0 - from + to, span.1 - from + to);
        }
    }
}

/// Per-fn-body slot resolver context (see SLOTS_PLAN.md). The parser logs
/// candidate positions while emitting the fully dynamic opcode stream, and
/// only at body close — if the body stayed eligible — rewrites the logged
/// positions in place with slot opcodes (every rewrite is 1:1 in stream
/// shape). Disqualification simply means "don't rewrite".
#[derive(Clone, Debug)]
pub(crate) struct SlotCtx {
    /// false => body uses dynamic scopes only (closure inside, use, scope,
    /// try/ok, typed fn). No rewrites at close.
    eligible: bool,
    /// index of this body's SLOTS_FRAME placeholder opcode
    slots_frame_at: u32,
    /// slotted name -> (slot index, loop depth where defined)
    names: Vec<(LiveId, u32, u32)>,
    /// names that must stay dynamic (shadowed, var/typed/destructured,
    /// targeted by unsupported assign ops, loop variables)
    poisoned: Vec<LiveId>,
    /// [id] value positions to become PUSH_SLOT: (position, name, slot).
    /// Slots are resolved at log time — a name sealed at loop exit (or
    /// reused in a sibling loop with a fresh slot) keeps correct candidates.
    reads: Vec<(u32, LiveId, u32)>,
    /// reads inside an object literal's statement list: a bare `{x}` there
    /// pops the id to the object as its key and value
    keyed_reads: Vec<(u32, LiveId)>,
    /// LET_DYN / VAR_DYN positions to become LET_SLOT: (position, name, slot)
    lets: Vec<(u32, LiveId, u32)>,
    /// the positions in `lets` that are VAR_DYN (become VAR_SLOT)
    vars: Vec<u32>,
    /// every bare identifier read or assigned in the body so far, in order
    /// (slotted or not): a let in a while/loop body may slot only when no
    /// read of its name since the loop's start (condition included) could
    /// see the previous iteration's binding in the persisting loop scope.
    seen: Vec<LiveId>,
    /// assign reduce positions to become STORE_SLOT / ASSIGN_SLOT_*
    assigns: Vec<(u32, LiveId, u32, Opcode)>,
    /// enclosing loop kinds, innermost last (true = for, false = while/loop).
    /// for-loops reset their iteration scope, so lets inside them can be
    /// slotted; while/loop bodies keep shadow chains and stay dynamic.
    loop_kinds: Vec<bool>,
    /// `seen.len()` when each enclosing loop opened, parallel to loop_kinds
    loop_marks: Vec<usize>,
    /// (slot, code position) where a loop's exit sealed the slot's name: the end of its scope
    ends: Vec<(u32, u32)>,
}

#[relax_api(handle, run)]
#[derive(Clone)]
pub struct ScriptParser {
    /// Keep every number literal a pushed value of its own (no folding into
    /// an operator's argument): a host can then set one in place while the
    /// code runs (an editor dragging a value).
    pub keep_numbers: bool,
    pub index: u32,
    pub opcodes: Vec<ScriptValue>,
    pub source_map: Vec<Option<u32>>,
    pub had_error: bool,
    /// The formatted messages behind `had_error`, bounded. A host that
    /// installs a captured-error sink gets these routed into it after each
    /// streaming parse (vm::eval_with_append_source), so a structural parse
    /// error FAILS a game eval instead of logging into the void while the
    /// recovered parse runs something else entirely — `let loop = [...]`
    /// recovered into an infinite empty loop and burned the whole
    /// instruction budget before this existed.
    pub parse_errors: Vec<String>,
    /// Structured form of the same errors (zero-based line/column, message
    /// without the `(from: file:line)` suffix), bounded by
    /// `MAX_PARSER_DIAGNOSTICS`. Hosts that validate source without running
    /// it read these instead of the formatted `parse_errors` strings.
    pub diagnostics: Vec<ScriptParserDiagnostic>,
    /// Set once `diagnostics` hit `MAX_PARSER_DIAGNOSTICS` and further errors
    /// were dropped; `had_error` still reports the failure.
    pub diagnostics_truncated: bool,
    /// Warnings: source that parses, but likely not as its writer meant (`[0 0 -30]` is two
    /// items, the second `0 - 30`). Formatted like `parse_errors`, bounded the same way; they
    /// never set `had_error`.
    pub parse_warnings: Vec<String>,
    /// Structured form of the same warnings, like `diagnostics`.
    pub warnings: Vec<ScriptParserDiagnostic>,
    /// Reports cut off by the last restore. Replaying them at the same place
    /// updates the live lists without logging them again.
    logged_ahead: Vec<ScriptParserDiagnostic>,

    state: Vec<State>,
    pub(crate) admission: Option<crate::AdmissionLimits>,
    pub(crate) admission_error: Option<ScriptParserDiagnostic>,
    /// Whether `report_error` also forwards to Makepad's global log.
    emit_errors: bool,
    pub file: String,
    pub line_offset: usize,
    pub col_offset: usize,
    /// The column of its file the text's first row starts at (a chunk that continues a
    /// line), added to that row's columns only; `col_offset` adds to every row's.
    pub first_col: u32,

    destruct_defaults: Vec<DestructDefault>,
    pattern_frames: Vec<PatternFrame>,

    /// Code position most recently patched as a forward-jump target — a
    /// short-circuit (&&, ||, |?) landing site or a branch join (the position
    /// every arm of an if/elif/else, match, or try/err jumps to when it
    /// finishes). `set_pop_to_me` must not fuse the POP_TO_ME flag onto the
    /// opcode just before this position: the fused commit would sit inside a
    /// region some path jumps over, silently losing the value (a taken true
    /// branch skipped the flag fused onto the else branch's tail — the
    /// "on_render emits nothing" family of bugs). A standalone POP_TO_ME
    /// emitted AT this position is the jump target itself, so every path
    /// executes the commit.
    last_jump_target: u32,

    /// Code position right after a statement-position if whose arms all
    /// left no value: the statement ending here leaves nothing to pop to
    /// `me` (see `last_stmt_leaves_no_value`), and an arm or `else if`
    /// ending here counts as valueless.
    valueless_end: u32,

    // Storage for nested patterns during parsing
    // Each entry is (pattern_info). The index into this vec is encoded in the ids list.
    nested_patterns: Vec<NestedPattern>,

    /// Open fn-body slot contexts, innermost last. Root script code never
    /// has a context (root statements are always dynamic).
    slot_ctxs: Vec<SlotCtx>,
    /// Opcode, frame and constant prefix lengths at the last closed top-level
    /// statement. Its last opcode can still have its pop-to-me flag changed.
    stable: (u32, u32, u32),
    /// Slot-index -> name tables of finalized slot bodies, keyed by the
    /// body's SLOTS_FRAME opcode index. Consumers that walk the bytecode
    /// symbolically (the shader compiler) use this to translate PUSH_SLOT
    /// back to the variable name. Eligible bodies cannot nest (a nested fn
    /// disqualifies its parent), so nearest-preceding lookup is sound.
    ///
    /// Also, per slot, the code positions `(from, to)` where its name is bound (after its let, up
    /// to the exit of the loop that holds it, else the body's end), and the body's end: what a
    /// line probe needs to list the locals in scope at an ip, not every slot of the frame.
    pub(crate) slot_frames: Vec<SlotFrame>,
    /// The literals `Opcode::PUSH_CONST` pushes, by its argument. Append-only
    /// while parsing, so moved code keeps its indices.
    pub(crate) const_scalars: Vec<ConstScalar>,
}

#[relax_api(run)]
impl Default for ScriptParser {
    #[relax_api(run)]
    fn default() -> Self {
        Self { state: vec![State::BeginStmt { last_was_sep: false }], ..Self::vacant() }
    }
}

impl ScriptParser {
    /// A vacant body's placeholder, never used for parsing; `place_body` overwrites the slot before reuse.
    pub(crate) fn vacant() -> Self {
        Self {
            keep_numbers: false,
            index: 0,
            opcodes: Default::default(),
            source_map: Default::default(),
            had_error: false,
            parse_errors: Default::default(),
            diagnostics: Default::default(),
            diagnostics_truncated: false,
            parse_warnings: Default::default(),
            warnings: Default::default(),
            logged_ahead: Default::default(),
            emit_errors: true,
            admission: None,
            admission_error: None,
            state: Vec::new(),
            file: String::new(),
            line_offset: 0,
            col_offset: 0,
            first_col: 0,
            destruct_defaults: Default::default(),
            pattern_frames: Vec::new(),
            nested_patterns: Default::default(),
            slot_ctxs: Default::default(),
            stable: (0, 0, 0),
            slot_frames: Default::default(),
            const_scalars: Default::default(),
            last_jump_target: u32::MAX,
            valueless_end: u32::MAX,
        }
    }
}

/// Snapshot of parser state that can be restored for incremental parsing.
/// Captures the state before auto-close so we can undo those synthetic closings
/// when more source arrives.
#[relax_api(handle, run)]
#[derive(Default)]
pub struct ParserCheckpoint {
    floor: (u32, u32, u32),
    code: Vec<ScriptValue>,
    map: Vec<Option<u32>>,
    frames: Vec<SlotFrame>,
    consts: Vec<ConstScalar>,
    parse_errors_len: usize,
    diagnostics_len: usize,
    diagnostics_truncated: bool,
    parse_warnings_len: usize,
    warnings_len: usize,
    rest: Option<Box<ScriptParser>>,
}

#[cfg(test)]
impl ParserCheckpoint {
    fn saved_states(&self) -> &[State] {
        &self.rest.as_ref().expect("a saved parser").state
    }
}

#[relax_api(run)]
impl ScriptParser {
    /// A parser that keeps number literals as values of their own, or not
    /// ([`Self::keep_numbers`]).
    pub fn keeping_numbers(keep: bool) -> Self {
        Self { keep_numbers: keep, ..Self::default() }
    }
    /// Finalized slot names, binding ranges and body ends in opcode order.
    pub fn slot_frames(&self) -> &[SlotFrame] {
        &self.slot_frames
    }
    /// The literal `Opcode::PUSH_CONST` with argument `index` pushes.
    pub fn const_scalar(&self, index: u32) -> Option<ConstScalar> {
        self.const_scalars.get(index as usize).copied()
    }

    /// Controls whether parser errors are forwarded to Makepad's global log.
    /// Diagnostics remain available through [`Self::diagnostics`] and
    /// `parse_errors` either way.
    pub fn set_emit_errors(&mut self, emit_errors: bool) {
        self.emit_errors = emit_errors;
    }

    /// Structured diagnostics collected so far (bounded; see
    /// [`Self::diagnostics_truncated`]).
    pub fn diagnostics(&self) -> &[ScriptParserDiagnostic] {
        &self.diagnostics
    }

    /// True when more errors occurred than `diagnostics` retains.
    pub fn diagnostics_truncated(&self) -> bool {
        self.diagnostics_truncated
    }

    /// A token's zero-based (row, col) in the text as its (line, column) in the file: the
    /// offsets, and on the first row the column the text starts at ([`Self::first_col`]).
    fn site(&self, row: u32, col: u32) -> (u32, u32) {
        let first = if row == 0 { self.first_col } else { 0 };
        (row + self.line_offset as u32, col + self.col_offset as u32 + first)
    }

    pub fn report_error(&mut self, tokenizer: &ScriptTokenizer, msg: String) {
        self.had_error = true;
        // Where the token is written, as warnings and the VM's errors place theirs.
        let (row, col) = tokenizer.token_start_row_col(self.index).unwrap_or((0, 0));
        let (line, column) = self.site(row, col);
        let message = msg.split_once(" (from: ").map_or(msg.as_str(), |(text, _)| text);
        if self.parse_errors.len() < 16 {
            self.parse_errors.push(format!(
                "{}:{}:{}: {}",
                self.file,
                line as usize + 1,
                column as usize + 1,
                msg
            ));
        }
        if self.diagnostics.len() < MAX_PARSER_DIAGNOSTICS {
            self.diagnostics.push(ScriptParserDiagnostic {
                line,
                column,
                message: message.to_owned(),
            });
        } else {
            self.diagnostics_truncated = true;
        }
        if self.should_log(line, column, message) {
            log_with_level(&self.file, line, column, line, column, msg, LogLevel::Error);
        }
    }

    fn should_log(&self, line: u32, column: u32, message: &str) -> bool {
        self.emit_errors && !self.logged_ahead.iter().any(|d| d.line == line && d.column == column && d.message == message)
    }

    /// A warning at the current token (see [`Self::warnings`]): logged as a warning with the
    /// errors (when they are), once per place.
    pub fn report_warning(&mut self, tokenizer: &ScriptTokenizer, msg: String) {
        self.report_warning_at(tokenizer, self.index, msg);
    }

    fn report_warning_at(&mut self, tokenizer: &ScriptTokenizer, index: u32, msg: String) {
        let (row, col) = tokenizer.token_start_row_col(index).unwrap_or((0, 0));
        let (line, column) = self.site(row, col);
        // Warn once per place.
        if self.warnings.len() >= MAX_PARSER_DIAGNOSTICS || self.warnings.iter().any(|w| w.line == line && w.column == column) {
            return;
        }
        self.parse_warnings.push(format!("{}:{}:{}: {}", self.file, line as usize + 1, column as usize + 1, msg));
        self.warnings.push(ScriptParserDiagnostic { line, column, message: msg.clone() });
        if self.should_log(line, column, &msg) {
            log_with_level(&self.file, line, column, line, column, msg, LogLevel::Warning);
        }
    }

    /// The source text of tokens `from..=to`.
    fn tokens_text(&mut self, tokenizer: &ScriptTokenizer, from: usize, to: usize) -> Option<String> {
        let (Some(a), Some(b)) = (tokenizer.tokens.get(from), tokenizer.tokens.get(to)) else { return Some(String::new()) };
        // Token offsets count characters. Walking from the start of the source
        // to this slice and copying the slice are both real diagnostic work.
        let len = b.end().saturating_sub(a.start());
        if !self.charge_work(tokenizer, b.end().saturating_add(len)) { return None; }
        Some(tokenizer.original.chars().skip(a.start()).take(len)
            .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c }).collect())
    }

    fn warn_spread_range(&mut self, tokenizer: &ScriptTokenizer, index: u32) {
        // At reduction, a splat directly below the range owns the whole
        // expression. A range inside parentheses has the group below it.
        let Some(State::EmitSplat { index: prefix }) = self.state.last() else { return };
        let at = index as usize;
        let end = self.index as usize; // first token after the right operand
        if at + 1 >= end || !tokenizer.token_preceded_by_space(index) || tokenizer.tokens[at + 1].preceded_by_space {
            return;
        }
        let prefix = *prefix as usize;
        let Some(written) = self.tokens_text(tokenizer, prefix, end - 1) else { return };
        let Some(left) = self.tokens_text(tokenizer, prefix + 1, at - 1) else { return };
        let Some(right) = self.tokens_text(tokenizer, at + 1, end - 1) else { return };
        self.report_warning_at(tokenizer, index, format!("`{written}` reads as one spread of the range {left}..{right}: add a comma: `..{left}, ..{right}`"));
    }

    /// The first token past the right operand at an EmitOp reduction.
    fn operand_after(&self, index: u32) -> u32 {
        // A precedence insert consumes its operator, leaving its required BeginExpr
        // and the shifted operators above it on the stack.
        let mut states = self.state.iter().rev().skip_while(|state| matches!(state, State::EmitOp { .. }));
        match (states.next(), states.next()) {
            (Some(State::BeginExpr { required: true }), Some(State::EmitOp { index: later, .. }))
                if *later > index => *later,
            _ => self.index,
        }
    }

    /// Emits a binary operator. The EmitOp arm resolves its operand end only for a spaced minus.
    fn emit_binary(&mut self, tokenizer: &ScriptTokenizer, what_op: LiveId, inline: Option<u32>, index: u32, after: Option<u32>) {
        let at = index as usize;
        if what_op == id!(-) && at > 0 && tokenizer.token_preceded_by_space(index) {
            let after = after.unwrap_or_else(|| self.operand_after(index));
            if at + 1 < after as usize && !tokenizer.tokens[at + 1].preceded_by_space
                && self.inside_array_literal()
            {
                self.warn_array_minus(tokenizer, index, after);
            }
        }
        let mut value = State::operator_to_opcode(what_op);
        if let Some(num) = inline {
            value.set_opcode_args(OpcodeArgs::from_u32(num));
        }
        self.push_code(value, index);
    }

    fn warn_array_minus(&mut self, tokenizer: &ScriptTokenizer, index: u32, after: u32) {
        let at = index as usize;
        let Some(from) = self.operand_start(tokenizer, at - 1) else { return };
        let Some(to) = self.operand_end(tokenizer, at + 1) else { return };
        let Some(left) = self.tokens_text(tokenizer, from, at - 1) else { return };
        let Some(right) = self.tokens_text(tokenizer, at + 1, to.min(after as usize - 1)) else { return };
        self.report_warning_at(tokenizer, index, format!("`{left} -{right}` inside [ ] reads as one value, {left} - {right}: write `{left} - {right}`, or `{left}, -{right}` for two items (the comma makes `-{right}` its own item)"));
    }

    /// The first token of the operand that ends at token `end`, as written: the tokens glued to
    /// it (`a.b`, `2*3`), a bracketed group whole (`f(1, 2)`).
    fn operand_start(&mut self, tokenizer: &ScriptTokenizer, end: usize) -> Option<usize> {
        let t = &tokenizer.tokens;
        let mut i = end;
        loop {
            if !self.charge_work(tokenizer, 1) { return None; }
            let closes = |k: &ScriptToken| k.is_close_round() || k.is_close_square() || k.is_close_curly();
            let opens = |k: &ScriptToken| k.is_open_round() || k.is_open_square() || k.is_open_curly();
            if closes(&t[i].token) {
                let mut depth = 0usize;
                loop {
                    if !self.charge_work(tokenizer, 1) { return None; }
                    if closes(&t[i].token) {
                        depth += 1;
                    } else if opens(&t[i].token) {
                        depth -= 1;
                    }
                    if depth == 0 || i == 0 {
                        break;
                    }
                    i -= 1;
                }
            }
            if i == 0 || t[i].preceded_by_space {
                return Some(i);
            }
            let before = &t[i - 1].token;
            if opens(before) || before.separator().not_empty() {
                return Some(i);
            }
            i -= 1;
        }
    }

    /// The last token of the operand that starts at token `start` (see [`Self::operand_start`]).
    fn operand_end(&mut self, tokenizer: &ScriptTokenizer, start: usize) -> Option<usize> {
        let t = &tokenizer.tokens;
        let mut i = start;
        loop {
            if !self.charge_work(tokenizer, 1) { return None; }
            let opens = |k: &ScriptToken| k.is_open_round() || k.is_open_square() || k.is_open_curly();
            let closes = |k: &ScriptToken| k.is_close_round() || k.is_close_square() || k.is_close_curly();
            if opens(&t[i].token) {
                let mut depth = 0usize;
                while i < t.len() {
                    if !self.charge_work(tokenizer, 1) { return None; }
                    if opens(&t[i].token) {
                        depth += 1;
                    } else if closes(&t[i].token) {
                        depth -= 1;
                    }
                    if depth == 0 {
                        break;
                    }
                    i += 1;
                }
            }
            match t.get(i + 1) {
                Some(next) if !next.preceded_by_space && !closes(&next.token) && !next.token.separator().not_empty() => i += 1,
                _ => return Some(i.min(t.len().saturating_sub(1))),
            }
        }
    }

    /// Identifiers that may never be bound by `let`/`var`, function arguments,
    /// `for` variables or destructuring patterns. Binding one is a silent trap:
    /// reads still resolve to the keyword (`me` stays the implicit self, `nil`
    /// stays nil), so the "variable" can never be read back. Hard parse error
    /// instead. `_` stays allowed as the discard binding. `self` is reserved
    /// for shader code and future use even though script does not evaluate it.
    fn is_reserved_binding(id: LiveId) -> bool {
        id == id!(me)
            || id == id!(scope)
            || id == id!(self)
            || id == id!(nil)
            || id == id!(true)
            || id == id!(false)
            || id == id!(ok)
            || id == id!(let)
            || id == id!(var)
            || id == id!(mut)
            || id == id!(fn)
            || id == id!(if)
            || id == id!(elif)
            || id == id!(else)
            || id == id!(for)
            || id == id!(in)
            || id == id!(while)
            || id == id!(loop)
            || id == id!(match)
            || id == id!(return)
            || id == id!(break)
            || id == id!(continue)
            || id == id!(and)
            || id == id!(or)
            || id == id!(is)
            || id == id!(do)
            || id == id!(try)
            || id == id!(use)
    }

    // ===== slot resolver helpers (see SLOTS_PLAN.md) =====

    fn record_cut<T>(list: &[T], before: impl Fn(&T) -> bool) -> usize {
        let cut = list.partition_point(&before);
        // On short lists compare membership entry by entry with the linear filter.
        debug_assert!(list.len() > 64
            || list.iter().enumerate().all(|(i, item)| (i < cut) == before(item)));
        cut
    }

    fn take_records(&mut self, from: u32) -> Result<CodeRecords, &'static str> {
        // Open frames nest in stream order. A finished expression cannot
        // contain the start of a body that is still open.
        if self.slot_ctxs.last().is_some_and(|ctx| ctx.slots_frame_at >= from) {
            return Err("unfinished function inside a destructuring");
        }
        fn take<T>(list: &mut Vec<T>, first: usize, from: u32, position: fn(&mut T) -> &mut u32) -> Vec<T> {
            let mut taken = list.split_off(first);
            for item in &mut taken { *position(item) -= from; }
            taken
        }
        fn take_marker(marker: &mut u32, from: u32) -> Option<u32> {
            if *marker == u32::MAX || *marker < from { return None; }
            Some(std::mem::replace(marker, u32::MAX) - from)
        }
        let mut records = CodeRecords::default();
        let frames = Self::record_cut(&self.slot_frames, |r| r.0 < from);
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            let reads = Self::record_cut(&ctx.reads, |r| r.0 < from);
            let keyed = Self::record_cut(&ctx.keyed_reads, |r| r.0 < from);
            let lets = Self::record_cut(&ctx.lets, |r| r.0 < from);
            let vars = Self::record_cut(&ctx.vars, |at| *at < from);
            let assigns = Self::record_cut(&ctx.assigns, |r| r.0 < from);
            let ends = Self::record_cut(&ctx.ends, |r| r.1 < from);
            records.reads = take(&mut ctx.reads, reads, from, |r| &mut r.0);
            records.keyed_reads = take(&mut ctx.keyed_reads, keyed, from, |r| &mut r.0);
            records.lets = take(&mut ctx.lets, lets, from, |r| &mut r.0);
            records.vars = take(&mut ctx.vars, vars, from, |at| at);
            records.assigns = take(&mut ctx.assigns, assigns, from, |r| &mut r.0);
            records.ends = take(&mut ctx.ends, ends, from, |r| &mut r.1);
        }
        records.slot_frames = self.slot_frames.split_off(frames);
        for frame in &mut records.slot_frames {
            shift_slot_frame(frame, from, 0);
        }
        records.valueless_end = take_marker(&mut self.valueless_end, from);
        records.last_jump_target = take_marker(&mut self.last_jump_target, from);
        Ok(records)
    }

    fn put_records(&mut self, mut records: CodeRecords, base: u32) {
        fn put<T>(list: &mut Vec<T>, mut taken: Vec<T>, base: u32, position: fn(&mut T) -> &mut u32) {
            for item in &mut taken { *position(item) += base; }
            // Both halves are already ordered. Only their join is new.
            debug_assert!(list.last_mut().zip(taken.first_mut())
                .is_none_or(|(a, b)| *position(a) <= *position(b)));
            list.append(&mut taken);
        }
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            put(&mut ctx.reads, records.reads, base, |r| &mut r.0);
            put(&mut ctx.keyed_reads, records.keyed_reads, base, |r| &mut r.0);
            put(&mut ctx.lets, records.lets, base, |r| &mut r.0);
            put(&mut ctx.vars, records.vars, base, |at| at);
            put(&mut ctx.assigns, records.assigns, base, |r| &mut r.0);
            put(&mut ctx.ends, records.ends, base, |r| &mut r.1);
        }
        for frame in &mut records.slot_frames {
            shift_slot_frame(frame, 0, base);
        }
        debug_assert!(self.slot_frames.last().zip(records.slot_frames.first())
            .is_none_or(|(a, b)| a.0 < b.0));
        self.slot_frames.append(&mut records.slot_frames);
        if let Some(at) = records.valueless_end { self.valueless_end = at + base; }
        if let Some(at) = records.last_jump_target { self.last_jump_target = at + base; }
    }

    fn drop_records(&mut self, range: Range<u32>) {
        // A boundary at the first id can belong to the preceding statement.
        let inside = |at: u32| range.start < at && at < range.end;
        // The caller has already taken the suffix at range.end. Restrict the
        // second search to the prefix so an empty range is also a no-op.
        fn drop_range<T>(list: &mut Vec<T>, range: &Range<u32>, keep_start: bool, position: fn(&T) -> u32) {
            let end = ScriptParser::record_cut(list, |r| position(r) < range.end);
            let start = ScriptParser::record_cut(&list[..end], |r| {
                let at = position(r);
                at < range.start || (keep_start && at == range.start)
            });
            list.drain(start..end);
        }
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            drop_range(&mut ctx.reads, &range, false, |r| r.0);
            drop_range(&mut ctx.keyed_reads, &range, false, |r| r.0);
            drop_range(&mut ctx.lets, &range, false, |r| r.0);
            drop_range(&mut ctx.vars, &range, false, |at| *at);
            drop_range(&mut ctx.assigns, &range, false, |r| r.0);
            drop_range(&mut ctx.ends, &range, true, |r| r.1);
        }
        drop_range(&mut self.slot_frames, &range, false, |r| r.0);
        if inside(self.valueless_end) { self.valueless_end = u32::MAX; }
        if inside(self.last_jump_target) { self.last_jump_target = u32::MAX; }
    }

    fn pattern_frame(&self) -> PatternFrame {
        PatternFrame {
            depth: self.state.len() as u32,
            defaults_base: self.destruct_defaults.len() as u32,
            nested_base: self.nested_patterns.len() as u32,
        }
    }

    fn discard_patterns_from(&mut self, depth: usize) {
        while self.pattern_frames.last().is_some_and(|frame| frame.depth as usize >= depth) {
            let frame = self.pattern_frames.pop().unwrap();
            self.destruct_defaults.truncate(frame.defaults_base as usize);
            self.nested_patterns.truncate(frame.nested_base as usize);
        }
    }

    fn pattern_open(&mut self) {
        self.discard_patterns_from(self.state.len());
        self.pattern_frames.push(self.pattern_frame());
    }

    fn pattern_take(&mut self, tokenizer: &ScriptTokenizer) -> PatternFrame {
        self.discard_patterns_from(self.state.len() + 1);
        if self.pattern_frames.last().is_some_and(|frame| frame.depth as usize == self.state.len()) {
            return self.pattern_frames.pop().unwrap();
        }
        error!(self, tokenizer, "destructuring pattern state lost");
        self.pattern_frame()
    }

    fn emit_let_array_destruct(
        &mut self,
        tokenizer: &ScriptTokenizer,
        index: u32,
        count: u32,
        ids_start: u32,
        defaults_start: u32,
    ) -> bool {
        // Layout: [ids..., rhs_code], defaults stored in destruct_defaults
        // Generate: [rhs, id_0, EXTRACT(0), ..., DROP, defaults_code...]
        // For nested patterns: [rhs, DUP, idx, ARRAY_INDEX_NIL, nested_bindings..., DROP, ...]

        let frame = self.pattern_take(tokenizer);
        let ids_start = ids_start as usize;
        let defaults_start = defaults_start as usize;
        let count = count as usize;

        // Copy and re-emit the IDs, RHS and their source maps.
        let entries = count + (self.opcodes.len() - defaults_start);
        if !self.charge_work(tokenizer, entries.saturating_mul(4)) { return false; }
        let ids: Vec<_> = self.opcodes[ids_start..ids_start + count].to_vec();
        let ids_map: Vec<_> = self.source_map[ids_start..ids_start + count].to_vec();
        let rhs: Vec<_> = self.opcodes[defaults_start..].to_vec();
        let rhs_map: Vec<_> = self.source_map[defaults_start..].to_vec();

        for id_code in &ids {
            if let Some(bid) = id_code.as_id() {
                if Self::is_reserved_binding(bid) {
                    error!(
                        self,
                        tokenizer,
                        "'{}' is reserved and cannot be bound in a destructuring pattern",
                        bid
                    );
                }
            }
        }
        let mut reserved_nested: Vec<LiveId> = Vec::new();
        for at in frame.nested_base as usize..self.nested_patterns.len() {
            let (NestedPattern::Object(b) | NestedPattern::Array(b)) = &self.nested_patterns[at];
            if !self.charge_work(tokenizer, 1 + b.len()) { return false; }
            let bindings = match &self.nested_patterns[at] {
                NestedPattern::Object(b) | NestedPattern::Array(b) => b,
            };
            for bid in bindings {
                if Self::is_reserved_binding(*bid) {
                    reserved_nested.push(*bid);
                }
            }
        }
        for bid in reserved_nested {
            error!(
                self,
                tokenizer,
                "'{}' is reserved and cannot be bound in a destructuring pattern",
                bid
            );
        }

        let records = match self.take_records(defaults_start as u32) {
            Ok(records) => records,
            Err(message) => {
                error!(self, tokenizer, "{}", message);
                return false;
            }
        };
        self.drop_records(ids_start as u32..defaults_start as u32);
        self.opcodes.truncate(ids_start);
        self.source_map.truncate(ids_start);

        let base = self.code_len();
        self.opcodes.extend(rhs);
        self.source_map.extend(rhs_map);
        self.put_records(records, base);

        // Process each element - check for nested patterns
        for (i, (id_code, id_map)) in ids.into_iter().zip(ids_map).enumerate() {
            if !id_code.is_id() {
                let Some((Opcode::NOP, args)) = id_code.as_opcode() else {
                    error!(self, tokenizer, "destructuring pattern state lost");
                    debug_assert!(false, "expected a binding id or a nested pattern marker");
                    continue;
                };
                let k = args.to_u32();
                if k == 0 { continue; } // An empty nested pattern binds nothing.
                let Some(pattern) = self.nested_patterns.get((k - 1) as usize)
                    .filter(|_| k > frame.nested_base) else {
                    error!(self, tokenizer, "destructuring pattern state lost");
                    debug_assert!(false, "nested pattern marker outside its frame");
                    continue;
                };
                let (NestedPattern::Object(b) | NestedPattern::Array(b)) = pattern;
                let work = b.len();
                if !self.charge_work(tokenizer, work) { return false; }
                let pattern = self.nested_patterns[(k - 1) as usize].clone();
                // Emit: DUP, index, ARRAY_INDEX_NIL, nested extraction, DROP
                self.push_code(Opcode::DUP.into(), index);
                self.push_code(i.into(), index);
                self.push_code(Opcode::ARRAY_INDEX_NIL.into(), index);

                match pattern {
                    NestedPattern::Object(bindings) => {
                        // For nested object: id, LET_DESTRUCT_OBJECT_EL for each binding
                        for binding_id in bindings {
                            self.slot_poison(tokenizer, binding_id);
                            self.push_code(binding_id.into(), index);
                            self.push_code(
                                Opcode::LET_DESTRUCT_OBJECT_EL.into(),
                                index,
                            );
                        }
                    }
                    NestedPattern::Array(bindings) => {
                        // For nested array: id, LET_DESTRUCT_ARRAY_EL(j) for each binding
                        for (j, binding_id) in bindings.into_iter().enumerate() {
                            self.slot_poison(tokenizer, binding_id);
                            self.push_code(binding_id.into(), index);
                            self.push_code(
                                ScriptValue::from_opcode_args(
                                    Opcode::LET_DESTRUCT_ARRAY_EL,
                                    OpcodeArgs::from_u32(j as u32),
                                ),
                                index,
                            );
                        }
                    }
                }

                // DROP the nested source
                self.push_code(Opcode::DROP.into(), index);
                continue;
            }

            // Simple identifier - emit normally
            if let Some(bound) = id_code.as_id() {
                self.slot_poison(tokenizer, bound);
            }
            self.opcodes.push(id_code);
            self.source_map.push(id_map);
            self.push_code(
                ScriptValue::from_opcode_args(
                    Opcode::LET_DESTRUCT_ARRAY_EL,
                    OpcodeArgs::from_u32(i as u32),
                ),
                index,
            );
        }

        // DROP outer source
        self.push_code(Opcode::DROP.into(), index);

        // Emit stored defaults with lazy evaluation: [id, ASSIGN_IFNIL(jump), value, ASSIGN]
        // jump_dist = value_code.len() + 2 to skip past value_code AND the ASSIGN opcode
        let defaults = self.destruct_defaults.split_off(frame.defaults_base as usize);
        for DestructDefault { binding: binding_id, code: value_code, map: value_map, records } in defaults {
            if !self.charge_work(tokenizer, 1 + value_code.len() + value_map.len()) { return false; }
            let jump_dist = (value_code.len() + 2) as u32;
            self.push_code(binding_id.into(), index);
            self.push_code(
                ScriptValue::from_opcode_args(
                    Opcode::ASSIGN_IFNIL,
                    OpcodeArgs::from_u32(jump_dist),
                ),
                index,
            );
            let base = self.code_len();
            self.opcodes.extend(value_code);
            self.source_map.extend(value_map);
            self.put_records(records, base);
            self.push_code(Opcode::ASSIGN.into(), index);
        }

        self.nested_patterns.truncate(frame.nested_base as usize);

        self.valueless_end = self.code_len();
        true
    }

    fn emit_let_object_destruct(
        &mut self,
        tokenizer: &ScriptTokenizer,
        index: u32,
        count: u32,
        ids_start: u32,
        defaults_start: u32,
    ) -> bool {
        // Layout: [ids..., rhs_code], defaults stored in destruct_defaults
        // Generate: [rhs, id_0, EXTRACT, ..., DROP, defaults_code...]

        let frame = self.pattern_take(tokenizer);
        let ids_start = ids_start as usize;
        let defaults_start = defaults_start as usize;
        let count = count as usize;

        // Copy and re-emit the IDs, RHS and their source maps.
        let entries = count + (self.opcodes.len() - defaults_start);
        if !self.charge_work(tokenizer, entries.saturating_mul(4)) { return false; }
        let ids: Vec<_> = self.opcodes[ids_start..ids_start + count].to_vec();
        let ids_map: Vec<_> = self.source_map[ids_start..ids_start + count].to_vec();
        let rhs: Vec<_> = self.opcodes[defaults_start..].to_vec();
        let rhs_map: Vec<_> = self.source_map[defaults_start..].to_vec();

        for id_code in &ids {
            if let Some(bid) = id_code.as_id() {
                if Self::is_reserved_binding(bid) {
                    error!(
                        self,
                        tokenizer,
                        "'{}' is reserved and cannot be bound in a destructuring pattern",
                        bid
                    );
                }
            }
        }

        let records = match self.take_records(defaults_start as u32) {
            Ok(records) => records,
            Err(message) => {
                error!(self, tokenizer, "{}", message);
                return false;
            }
        };
        self.drop_records(ids_start as u32..defaults_start as u32);
        self.opcodes.truncate(ids_start);
        self.source_map.truncate(ids_start);

        let base = self.code_len();
        self.opcodes.extend(rhs);
        self.source_map.extend(rhs_map);
        self.put_records(records, base);

        // id, EXTRACT for each
        for (id_code, id_map) in ids.into_iter().zip(ids_map) {
            debug_assert!(id_code.is_id());
            if let Some(bound) = id_code.as_id() {
                self.slot_poison(tokenizer, bound);
            }
            self.opcodes.push(id_code);
            self.source_map.push(id_map);
            self.push_code(Opcode::LET_DESTRUCT_OBJECT_EL.into(), index);
        }

        // DROP source
        self.push_code(Opcode::DROP.into(), index);

        // Emit stored defaults with lazy evaluation: [id, ASSIGN_IFNIL(jump), value, ASSIGN]
        // jump_dist = value_code.len() + 2 to skip past value_code AND the ASSIGN opcode
        let defaults = self.destruct_defaults.split_off(frame.defaults_base as usize);
        for DestructDefault { binding: binding_id, code: value_code, map: value_map, records } in defaults {
            if !self.charge_work(tokenizer, 1 + value_code.len() + value_map.len()) { return false; }
            let jump_dist = (value_code.len() + 2) as u32;
            self.push_code(binding_id.into(), index);
            self.push_code(
                ScriptValue::from_opcode_args(
                    Opcode::ASSIGN_IFNIL,
                    OpcodeArgs::from_u32(jump_dist),
                ),
                index,
            );
            let base = self.code_len();
            self.opcodes.extend(value_code);
            self.source_map.extend(value_map);
            self.put_records(records, base);
            self.push_code(Opcode::ASSIGN.into(), index);
        }

        self.nested_patterns.truncate(frame.nested_base as usize);

        self.valueless_end = self.code_len();
        true
    }

    /// An unfinished pattern at the end of input: its frame is released, and its ids and
    /// anything parsed after them leave the stream.
    fn abandon_pattern(&mut self, ids_start: u32) {
        self.discard_patterns_from(self.state.len());
        if self.take_records(ids_start).is_ok() {
            self.opcodes.truncate(ids_start as usize);
            self.source_map.truncate(ids_start as usize);
        }
    }

    fn finish_patterns(&mut self) {
        // EOF can legitimately auto-close an unfinished pattern. A frame whose
        // pattern handler is already gone requires a reported parse error.
        debug_assert!(self.had_error || self.pattern_frames.iter().all(|frame| matches!(
            self.state.get(frame.depth as usize),
            Some(State::LetArrayDestruct { .. } | State::LetArrayDestructEl { .. }
                | State::LetArrayDestructDefault { .. } | State::LetArrayDestructRhs { .. }
                | State::EmitLetArrayDestruct { .. } | State::LetArrayDestructNestedArray { .. }
                | State::LetArrayDestructNestedArrayEl { .. } | State::LetArrayDestructNestedObject { .. }
                | State::LetArrayDestructNestedObjectEl { .. } | State::LetObjectDestruct { .. }
                | State::LetObjectDestructEl { .. } | State::LetObjectDestructDefault { .. }
                | State::LetObjectDestructRhs { .. } | State::EmitLetObjectDestruct { .. })
        )));
        self.pattern_frames.clear();
        self.destruct_defaults.clear();
        self.nested_patterns.clear();
    }

    /// Open a slot context for a fn body and emit its SLOTS_FRAME
    /// placeholder. The closure can capture its parent's scope. Each outer
    /// body was already disqualified when its own child opened.
    fn slot_body_open(&mut self, eligible: bool) {
        let depth = self.slot_ctxs.len();
        debug_assert!(depth < 2 || !self.slot_ctxs[depth - 2].eligible);
        self.slot_disqualify_body();
        let slots_frame_at = self.code_len();
        self.push_code_none(ScriptValue::from_opcode_args(
            Opcode::SLOTS_FRAME,
            OpcodeArgs::from_u32(0),
        ));
        self.slot_ctxs.push(SlotCtx {
            eligible,
            slots_frame_at,
            names: Vec::new(),
            poisoned: Vec::new(),
            reads: Vec::new(),
            keyed_reads: Vec::new(),
            lets: Vec::new(),
            vars: Vec::new(),
            seen: Vec::new(),
            assigns: Vec::new(),
            loop_kinds: Vec::new(),
            loop_marks: Vec::new(),
            ends: Vec::new(),
        });
    }

    /// Close the innermost body: rewrite logged candidates with slot ops if
    /// the body stayed eligible. All rewrites are 1:1 in stream shape.
    fn slot_body_close(&mut self, tokenizer: &ScriptTokenizer) {
        let Some(mut ctx) = self.slot_ctxs.pop() else {
            return;
        };
        // Each recorded key inspects its next opcode. A key popped into the
        // object can also search the list of already poisoned names.
        if !self.charge_work(tokenizer, ctx.keyed_reads.len()) { return; }
        // `{x}` pops the bare id to the object as its key AND its value: a
        // slot read would push the value alone and lose the key (the
        // object got an unkeyed entry, or the read failed), so such a name
        // stays dynamic.
        for (at, name) in &ctx.keyed_reads {
            let next = self.opcodes.get(*at as usize + 1).and_then(|v| v.as_opcode());
            if matches!(next, Some((Opcode::POP_TO_ME, _))) {
                if !self.charge_work(tokenizer, ctx.poisoned.len()) { return; }
                if !ctx.poisoned.contains(name) { ctx.poisoned.push(*name); }
            }
        }
        if !ctx.eligible || ctx.names.is_empty() {
            // Keep the positions of jumps and already finished inner bodies.
            if let Some(code) = self.recorded_opcode_mut(tokenizer, ctx.slots_frame_at) {
                *code = Opcode::NOP.into();
            }
            return;
        }
        if self.admission.is_some() {
            // Slot reads and assigns search poisoned names. Each let also
            // searches vars on rewrite and loop ends when building live spans.
            let candidates = ctx.reads.len() + ctx.assigns.len() + 2 * ctx.lets.len();
            let rewrite = candidates.saturating_mul(1 + ctx.poisoned.len());
            let tables = ctx.lets.len().saturating_mul(5 + ctx.vars.len() + ctx.ends.len());
            if !self.charge_work(tokenizer, rewrite.saturating_add(tables).saturating_add(ctx.names.len())) { return; }
        }
        let ok = |name: &LiveId| !ctx.poisoned.contains(name);
        for (at, name, slot) in &ctx.reads {
            if ok(name) {
                let slot = *slot;
                let Some(code) = self.recorded_opcode_mut(tokenizer, *at) else { return };
                *code =
                    ScriptValue::from_opcode_args(Opcode::PUSH_SLOT, OpcodeArgs::from_u32(slot));
            }
        }
        for (at, name, slot) in &ctx.lets {
            if ok(name) {
                let slot = *slot;
                // preserve flag bits (pop_to_me/need_nil set post-emission)
                let Some(code) = self.recorded_opcode_mut(tokenizer, *at) else { return };
                let flags = code.raw() as u32
                    & (OpcodeArgs::POP_TO_ME_FLAG | OpcodeArgs::NEED_NIL_FLAG);
                let op = if ctx.vars.contains(at) {
                    Opcode::VAR_SLOT
                } else {
                    Opcode::LET_SLOT
                };
                *code = ScriptValue::from_opcode_args(
                    op,
                    OpcodeArgs(OpcodeArgs::from_u32(slot).raw() | flags),
                );
            }
        }
        for (at, name, slot, op) in &ctx.assigns {
            if ok(name) {
                let slot = *slot;
                let slot_op = match *op {
                    Opcode::ASSIGN => Opcode::STORE_SLOT,
                    Opcode::ASSIGN_ADD => Opcode::ASSIGN_SLOT_ADD,
                    Opcode::ASSIGN_SUB => Opcode::ASSIGN_SLOT_SUB,
                    Opcode::ASSIGN_MUL => Opcode::ASSIGN_SLOT_MUL,
                    Opcode::ASSIGN_DIV => Opcode::ASSIGN_SLOT_DIV,
                    Opcode::ASSIGN_MOD => Opcode::ASSIGN_SLOT_MOD,
                    _ => continue,
                };
                // preserve flag bits (pop_to_me) from the dynamic opcode
                let Some(code) = self.recorded_opcode_mut(tokenizer, *at) else { return };
                let flags = code.raw() as u32
                    & (OpcodeArgs::POP_TO_ME_FLAG | OpcodeArgs::NEED_NIL_FLAG);
                *code = ScriptValue::from_opcode_args(
                    slot_op,
                    OpcodeArgs(OpcodeArgs::from_u32(slot).raw() | flags),
                );
            }
        }
        // patch the frame size to the high-water slot count (sealed loop
        // names shrink ctx.names but keep their allocated slots)
        let frame = ctx
            .lets
            .iter()
            .map(|(_, _, s)| *s + 1)
            .max()
            .unwrap_or(0)
            .max(ctx.names.iter().map(|(_, s, _)| *s + 1).max().unwrap_or(0));
        self.set_opcode_args(tokenizer, ctx.slots_frame_at, OpcodeArgs::from_u32(frame));
        // name table for symbolic bytecode consumers (shader compiler)
        let mut names = vec![LiveId(0); frame as usize];
        for (at_, name, slot) in &ctx.lets {
            let _ = at_;
            names[*slot as usize] = *name;
        }
        let end = self.code_len();
        let mut spans = vec![(0, 0); frame as usize];
        for (at_, name, slot) in &ctx.lets {
            // a name that stayed dynamic never binds its slot: it lives in the scope map
            if ok(name) {
                let to = ctx.ends.iter().find(|e| e.0 == *slot).map_or(end, |e| e.1);
                spans[*slot as usize] = (*at_ + 1, to);
            }
        }
        debug_assert!(self.slot_frames.last().is_none_or(|f| f.0 < ctx.slots_frame_at));
        self.slot_frames.push((ctx.slots_frame_at, names, spans, end));
    }

    /// A name that must stay dynamic in the innermost body.
    fn slot_poison(&mut self, tokenizer: &ScriptTokenizer, name: LiveId) {
        if let Some(ctx) = self.slot_ctxs.last() {
            if !self.charge_work(tokenizer, ctx.poisoned.len()) { return; }
        }
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            if !ctx.poisoned.contains(&name) {
                ctx.poisoned.push(name);
            }
        }
    }

    /// True when the states on top of the stack are a (possibly empty) run
    /// of tighter-than-unary EmitOps (field access, order < 6) sitting on
    /// a pending unary operator: `-a.b`, `!a.b.c`.
    fn unary_pending_under_tight_ops(&self) -> bool {
        for st in self.state.iter().rev() {
            match st {
                State::EmitOp { what_op, .. } => {
                    let order = State::operator_order(*what_op);
                    if order == 0 || order >= 6 {
                        return false;
                    }
                }
                State::EmitUnary { .. } => return true,
                _ => return false,
            }
        }
        false
    }

    /// Emit the pending unary operators before a binary operator that binds
    /// looser than they do. A pending field access may sit ON TOP of the
    /// unary (`-a.b - c`, `!a.b && c`): it binds tighter still, so it is
    /// drained first — otherwise the unary would only be emitted after the
    /// whole binary expression and `-a.b - c` would compile as `-(a.b - c)`.
    fn flush_pending_unary(&mut self, tokenizer: &ScriptTokenizer) {
        loop {
            match self.state.last() {
                Some(State::EmitUnary { what_op, index }) => {
                    let (what_op, index) = (*what_op, *index);
                    self.state.pop();
                    self.push_code(State::operator_to_unary(what_op), index);
                }
                Some(State::EmitOp {
                    what_op,
                    index,
                    slot_assign,
                    ..
                }) if self.unary_pending_under_tight_ops() => {
                    let (what_op, index, slot_assign) = (*what_op, *index, *slot_assign);
                    // The guard just searched through the remaining tight operators.
                    if !self.charge_work(tokenizer, self.state.len()) { return; }
                    self.state.pop();
                    if let Some(name) = slot_assign {
                        self.slot_poison(tokenizer, name);
                    }
                    self.emit_binary(tokenizer, what_op, None, index, Some(self.index));
                }
                _ => break,
            }
        }
    }

    /// Mark the innermost body ineligible (dynamic scope visibility needed).
    fn slot_disqualify_body(&mut self) {
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            ctx.eligible = false;
        }
    }

    /// Log a bare identifier in value position (about to be emitted at
    /// code_len). Only names already slotted in the innermost body qualify —
    /// reads before the `let` stay dynamic, which is correct: the fn scope
    /// map never contains a slotted name, so those reads resolve to outer
    /// scopes exactly like the dynamic form.
    fn slot_note_read(&mut self, tokenizer: &ScriptTokenizer, name: LiveId) {
        // never in field-name position: `a.x` parses x with EmitOp{.} below
        if matches!(
            self.state.last(),
            Some(State::EmitOp {
                what_op: id!(.) | id!(.?) | id!(me.),
                ..
            })
        ) {
            return;
        }
        let at = self.code_len();
        let Some(ctx) = self.slot_ctxs.last() else { return };
        if !self.charge_work(tokenizer, ctx.names.len()) { return; }
        let in_object = self.in_object_literal();
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            if !ctx.loop_kinds.is_empty() {
                ctx.seen.push(name);
            }
            if let Some((_, slot, _)) = ctx.names.iter().find(|(n, _, _)| *n == name) {
                let slot = *slot;
                debug_assert!(ctx.reads.last().is_none_or(|r| r.0 <= at));
                ctx.reads.push((at, name, slot));
                if in_object {
                    debug_assert!(ctx.keyed_reads.last().is_none_or(|r| r.0 <= at));
                    ctx.keyed_reads.push((at, name));
                }
            }
        }
    }

    /// Whether statements parsed now pop their values into an object
    /// literal (where a bare id is a key), not a call, array or fn body.
    fn in_object_literal(&self) -> bool {
        for st in self.state.iter().rev() {
            match st {
                State::EndBare
                | State::EndProto
                | State::EndProtoInherit
                | State::EndScopeInherit
                | State::EndFieldInherit
                | State::EndIndexInherit => return true,
                State::EndBareSquare
                | State::EndForList
                | State::EndCall { .. }
                | State::EndFnBlock { .. }
                | State::EndFnExpr { .. } => return false,
                _ => {}
            }
        }
        false
    }

    /// `let name = expr` about to emit LET_DYN at code_len.
    fn slot_note_let(&mut self, tokenizer: &ScriptTokenizer, name: LiveId) {
        self.slot_note_binding(tokenizer, name, false);
    }

    /// `var name = expr` about to emit VAR_DYN at code_len: binds like a let.
    fn slot_note_var(&mut self, tokenizer: &ScriptTokenizer, name: LiveId) {
        self.slot_note_binding(tokenizer, name, true);
    }

    fn slot_note_binding(&mut self, tokenizer: &ScriptTokenizer, name: LiveId, is_var: bool) {
        if Self::is_reserved_binding(name) || name == id!(_) {
            return;
        }
        let at = self.code_len();
        if let Some(ctx) = self.slot_ctxs.last() {
            let seen = if ctx.loop_kinds.last() == Some(&false) {
                ctx.seen.len().saturating_sub(*ctx.loop_marks.last().unwrap_or(&0))
            } else { 0 };
            let work = 2 * ctx.names.len() + ctx.lets.len() + ctx.poisoned.len() + seen;
            if !self.charge_work(tokenizer, work) { return; }
        }
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            let known = ctx.names.iter().any(|(n, _, _)| *n == name);
            if known {
                // re-let shadows (fn-level or per-iteration) — stay dynamic
                if !ctx.poisoned.contains(&name) {
                    ctx.poisoned.push(name);
                }
                return;
            }
            // A while/loop body keeps its iteration scope across passes: a
            // read of the name earlier in the loop (its condition, or code
            // before this let) sees the previous pass's binding there. Such
            // a name stays dynamic; otherwise the slot, which also persists
            // across passes, reads exactly what the loop scope would.
            if ctx.loop_kinds.last() == Some(&false) {
                let mark = *ctx.loop_marks.last().unwrap_or(&0);
                if ctx.seen[mark.min(ctx.seen.len())..].contains(&name) {
                    return;
                }
            }
            let slot = ctx
                .lets
                .iter()
                .map(|(_, _, s)| *s + 1)
                .max()
                .unwrap_or(0)
                .max(ctx.names.iter().map(|(_, s, _)| *s + 1).max().unwrap_or(0));
            let depth = ctx.loop_kinds.len() as u32;
            ctx.names.push((name, slot, depth));
            debug_assert!(ctx.lets.last().is_none_or(|r| r.0 <= at));
            ctx.lets.push((at, name, slot));
            if is_var {
                debug_assert!(ctx.vars.last().is_none_or(|prev| *prev <= at));
                ctx.vars.push(at);
            }
        }
    }

    /// EndExpr saw an assign-family operator right after a bare id we logged.
    /// Returns Some(name) when the id was un-logged and the caller should
    /// route the assignment to a slot op at reduce time.
    fn slot_take_assign_target(&mut self, tokenizer: &ScriptTokenizer, op: LiveId) -> Option<LiveId> {
        let last_at = self.code_len().checked_sub(1)?;
        let ctx = self.slot_ctxs.last_mut()?;
        let (at, name, _) = *ctx.reads.last()?;
        if at != last_at {
            return None;
        }
        // the last emitted value must still be that raw id
        if self.opcodes.last().map(|c| c.as_id()) != Some(Some(name)) {
            return None;
        }
        ctx.reads.pop();
        match op {
            // supported scope assigns -> slot rewrite at reduce
            x if x == id!(=)
                || x == id!(+=)
                || x == id!(-=)
                || x == id!(*=)
                || x == id!(/=)
                || x == id!(%=) =>
            {
                Some(name)
            }
            // object-key family: the id is a key, not a variable
            x if x == id!(:)
                || x == id!(:=)
                || x == id!(<:)
                || x == id!(>:)
                || x == id!(^:) =>
            {
                None
            }
            // unsupported scope assigns: the name must stay fully dynamic
            _ => {
                self.slot_poison(tokenizer, name);
                None
            }
        }
    }

    /// An assign-family EmitOp with a slot target reduced at code_len.
    fn slot_note_assign(&mut self, tokenizer: &ScriptTokenizer, name: LiveId, opcode: Opcode) {
        if let Some(ctx) = self.slot_ctxs.last() {
            if !self.charge_work(tokenizer, ctx.names.len()) { return; }
        }
        let at = self.code_len();
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            if let Some((_, slot, _)) = ctx.names.iter().find(|(n, _, _)| *n == name) {
                let slot = *slot;
                debug_assert!(ctx.assigns.last().is_none_or(|r| r.0 <= at));
                ctx.assigns.push((at, name, slot, opcode));
            }
        }
    }

    fn slot_loop_enter(&mut self, is_for: bool) {
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            ctx.loop_kinds.push(is_for);
            ctx.loop_marks.push(ctx.seen.len());
        }
    }

    fn slot_loop_exit(&mut self, tokenizer: &ScriptTokenizer) {
        if let Some(ctx) = self.slot_ctxs.last() {
            if !self.charge_work(tokenizer, 2 * ctx.names.len()) { return; }
        }
        if let Some(ctx) = self.slot_ctxs.last_mut() {
            ctx.loop_kinds.pop();
            ctx.loop_marks.pop();
            // seal names defined inside the exited loop: reads after the
            // loop must resolve dynamically (outer scope or not-found),
            // not to the leftover slot value. Their in-loop candidates
            // stay logged and still rewrite.
            let depth = ctx.loop_kinds.len() as u32;
            let at = self.opcodes.len() as u32;
            for (_, slot, d) in ctx.names.iter() {
                if *d > depth {
                    debug_assert!(ctx.ends.last().is_none_or(|r| r.1 <= at));
                    ctx.ends.push((*slot, at));
                }
            }
            ctx.names.retain(|(_, _, d)| *d <= depth);
        }
    }

    fn code_len(&self) -> u32 {
        self.opcodes.len() as _
    }

    fn code_last(&self) -> Option<&ScriptValue> {
        self.opcodes.last()
    }

    /// Mark the reads ending the code emitted so far as optional: the
    /// trailing field reads (`a.b.c` is `a b FIELD c FIELD`) and the index
    /// read before them (`a[1].c`), FIELD and ARRAY_INDEX with the argument
    /// [`OpcodeArgs::OPTIONAL_FIELD`].
    fn quiet_trailing_field_reads(&mut self, tokenizer: &ScriptTokenizer) {
        let mut i = self.opcodes.len();
        while i >= 2
            && self.opcodes[i - 1] == Opcode::FIELD.into()
            && self.opcodes[i - 2].is_id()
        {
            if !self.charge_work(tokenizer, 2) { return; }
            self.opcodes[i - 1].set_opcode_args(OpcodeArgs::OPTIONAL_FIELD);
            i -= 2;
        }
        if i >= 1 && self.opcodes[i - 1] == Opcode::ARRAY_INDEX.into() {
            if !self.charge_work(tokenizer, 1) { return; }
            self.opcodes[i - 1].set_opcode_args(OpcodeArgs::OPTIONAL_FIELD);
        }
    }

    fn pop_code(&mut self) {
        self.opcodes.pop();
        self.source_map.pop();
    }

    fn push_code(&mut self, code: ScriptValue, index: u32) {
        debug_assert!(self.opcodes.len() < crate::value::ScriptIp::MAX_INDEX, "script body exceeds the opcodes ScriptIp can address");
        self.opcodes.push(code);
        self.source_map.push(Some(index));
    }

    /// Push a literal no inline `ScriptValue` holds exactly (see `ConstScalar`).
    fn push_const_scalar(&mut self, c: ConstScalar, index: u32) {
        let idx = self.const_scalars.len() as u32;
        self.const_scalars.push(c);
        self.push_code(ScriptValue::from_opcode_args(Opcode::PUSH_CONST, OpcodeArgs::from_u32(idx)), index);
    }

    fn push_code_none(&mut self, code: ScriptValue) {
        self.opcodes.push(code);
        self.source_map.push(None);
    }

    /// Whether the parser is currently inside an unclosed `( )` / `[ ]` context
    /// (grouping, call args, array literal, or index), where newlines do not
    /// delimit statements. Scans the state stack for the nearest enclosing
    /// container: round/square = inside brackets, curly/block = statement list.
    fn inside_round_square_bracket(&self) -> bool {
        for state in self.state.iter().rev() {
            if state.is_round_square_container() {
                return true;
            }
            if state.is_statement_container() {
                return false;
            }
        }
        false
    }

    /// Whether the nearest enclosing container is an array literal's `[ ]`.
    fn inside_array_literal(&self) -> bool {
        for state in self.state.iter().rev() {
            if matches!(state, State::EndBareSquare) {
                return true;
            }
            if state.is_round_square_container() || state.is_statement_container() {
                return false;
            }
        }
        false
    }

    /// Inserts one opcode with its source-map entry, keeping both vectors in
    /// lockstep. A malformed field chain can reach a rewrite with the
    /// source-map sidecar shorter than the opcode stream; missing entries are
    /// restored as synthetic metadata before either vector is mutated.
    fn insert_code_with_source(&mut self, tokenizer: &ScriptTokenizer, index: usize, code: ScriptValue, source: Option<u32>) -> bool {
        debug_assert!(index <= self.opcodes.len());
        let shifted = (self.opcodes.len() - index).saturating_mul(2);
        let repair = self.opcodes.len().abs_diff(self.source_map.len());
        if !self.charge_work(tokenizer, shifted.saturating_add(repair)) { return false; }
        self.source_map.truncate(self.opcodes.len());
        self.source_map.resize(self.opcodes.len(), None);
        self.opcodes.insert(index, code);
        self.source_map.insert(index, source);
        true
    }

    fn set_pop_to_me(&mut self) {
        let Some(code) = self.opcodes.last() else {
            return;
        };
        let fuse = match code.as_opcode() {
            // RETURN can't carry the flag, and fusing onto a jump-target
            // boundary would let a taken jump skip the commit (see the
            // last_jump_target field docs).
            Some((opcode, _args)) => {
                opcode != Opcode::RETURN && self.code_len() != self.last_jump_target
            }
            // A raw value slot can't carry the flag.
            None => false,
        };
        if fuse {
            self.opcodes.last_mut().unwrap().set_opcode_args_pop_to_me();
        } else {
            self.push_code(Opcode::POP_TO_ME.into(), self.index)
        }
    }

    /// Whether the statement that just ended leaves no value on the stack:
    /// a loop (FOR_END), a `me` assignment, `break`/`continue`, a splat into
    /// `me`, a `let` or a `use`. Such a statement is not popped to `me`, both
    /// while parsing and when the source ends on it (auto-close), and a block
    /// that ends on it (the source, a fn body, an if arm) has no value: a
    /// `use` ending one before a `;` or `}` made its end pop an empty stack.
    fn last_stmt_leaves_no_value(&self) -> bool {
        let Some(code) = self.opcodes.last() else {
            return false;
        };
        let Some((opcode, _)) = code.as_opcode() else {
            return false;
        };
        opcode == Opcode::FOR_END
            || opcode == Opcode::ASSIGN_ME
            || opcode == Opcode::ASSIGN_ME_VEC
            || opcode == Opcode::BREAK
            || opcode == Opcode::CONTINUE
            || opcode == Opcode::ME_SPLAT
            || opcode == Opcode::USE
            || code.is_let_opcode()
            || self.code_len() == self.valueless_end
    }

    /// Close the block arm of an if/match at its `}`: the last statement's
    /// value stays on the stack as the arm's value (its pop to `me` is
    /// undone). Returns false when the arm leaves no value: it is empty,
    /// ends in `;`, or ends in a statement that leaves none (a loop, a
    /// `let`, a valueless statement if).
    fn close_arm_block(&mut self, last_was_sep: bool) -> bool {
        if !last_was_sep && self.has_pop_to_me() {
            self.clear_pop_to_me();
            return true;
        }
        false
    }

    /// Finish an if/else once its else arm is parsed: make both arms agree.
    /// Both valued: the if's value is theirs. A statement if whose arms left
    /// no value leaves none. Otherwise (one arm valued, or expression
    /// position) each valueless arm yields nil: the true arm through its
    /// IF_ELSE jump (NEED_NIL), the else arm through a trailing NIL_ARM.
    /// Both are invisible to the shader compiler, whose ifs are statements.
    fn close_if_else(
        &mut self,
        tokenizer: &ScriptTokenizer,
        else_start: u32,
        stmt: bool,
        true_valued: bool,
        else_valued: bool,
    ) {
        let valueless = stmt && !true_valued && !else_valued;
        if !valueless && !else_valued {
            self.push_code(Opcode::NIL_ARM.into(), self.index);
        }
        self.last_jump_target = self.code_len();
        let args = OpcodeArgs::from_u32(self.code_len() as u32 - else_start);
        if !valueless && !true_valued {
            self.set_opcode_args(tokenizer, else_start, args.set_need_nil());
        } else {
            self.set_opcode_args(tokenizer, else_start, args);
        }
        if valueless {
            self.valueless_end = self.code_len();
        }
    }

    /// The RETURN that closes a `{ }` fn body: its last statement's value, or nil when it
    /// leaves none. A body that ends on a `for` statement returns nil as well (a `for`
    /// statement is a loop, not the list of its values); its RETURN says so, with the
    /// distance back to the loop, so that a caller using the result as a value is told why
    /// it got nothing (`ScriptVm::after_for_result`).
    fn push_fn_block_return(&mut self, tokenizer: &ScriptTokenizer, last_was_sep: bool, index: u32) {
        if !last_was_sep && self.has_pop_to_me() {
            self.clear_pop_to_me();
            self.push_code(Opcode::RETURN.into(), index);
            return;
        }
        let args = match self.tail_for_statement(tokenizer) {
            Some(for_at) => OpcodeArgs::nil_after_for(self.code_len() - for_at),
            None => OpcodeArgs::NIL,
        };
        self.push_code(ScriptValue::from_opcode_args(Opcode::RETURN, args), index);
    }

    /// Where the `for` statement the code ends on starts (its FOR_1/2/3), when the last
    /// statement is one: the code ends on that loop's FOR_END, and no branch joins there (a
    /// loop that ends an if arm is the arm's last statement, not the body's).
    fn tail_for_statement(&mut self, tokenizer: &ScriptTokenizer) -> Option<u32> {
        let end = self.code_len().checked_sub(1)?;
        if !matches!(self.code_last().and_then(|c| c.as_opcode()), Some((Opcode::FOR_END, _)))
            || self.code_len() == self.last_jump_target
            || self.code_len() == self.valueless_end
        {
            return None;
        }
        // The loop's FOR jumps to just past its FOR_END; a `while` or `loop` starts with LOOP.
        for at in (0..end).rev() {
            if !self.charge_work(tokenizer, 1) { return None; }
            if matches!(self.opcodes[at as usize].as_opcode(),
                Some((Opcode::FOR_1 | Opcode::FOR_2 | Opcode::FOR_3, args)) if at + args.to_u32() == end + 1)
            {
                return Some(at);
            }
        }
        None
    }

    fn has_pop_to_me(&self) -> bool {
        // A valueless statement if ends here: the flag on its last arm's
        // last statement is that arm's own, not the if's.
        if self.code_len() == self.valueless_end {
            return false;
        }
        if let Some(code) = self.opcodes.last() {
            if let Some((opcode, args)) = code.as_opcode() {
                if opcode == Opcode::POP_TO_ME {
                    return true;
                }
                return args.0 & OpcodeArgs::POP_TO_ME_FLAG != 0;
            }
        }
        false
    }

    fn clear_pop_to_me(&mut self) {
        if let Some(code) = self.opcodes.last_mut() {
            if let Some((opcode, _)) = code.as_opcode() {
                if opcode == Opcode::POP_TO_ME {
                    self.pop_code();
                    return;
                }
            }
            code.clear_opcode_args_pop_to_me();
        }
    }

    /// A `for` source that is exactly a range literal (`for i in a..b`): its
    /// code ends in RANGE (or RANGE_INCLUSIVE) and no branch in it can jump past that RANGE to the
    /// `for` with another value. Mark the RANGE, so the loop knows it holds
    /// the only reference to the range object.
    fn mark_range_for_source(&mut self, tokenizer: &ScriptTokenizer, expr_start: u32) {
        let end = self.opcodes.len();
        if end == 0 || (expr_start as usize) >= end
            || ![Opcode::RANGE.into(), Opcode::RANGE_INCLUSIVE.into()].contains(&self.opcodes[end - 1])
        {
            return;
        }
        for at in expr_start as usize..end - 1 {
            if !self.charge_work(tokenizer, 1) { return; }
            if matches!(
                self.opcodes[at].as_opcode(),
                Some((
                    Opcode::LOGIC_AND_TEST
                        | Opcode::LOGIC_OR_TEST
                        | Opcode::NIL_OR_TEST
                        | Opcode::IF_TEST
                        | Opcode::IF_ELSE
                        | Opcode::TRY_TEST
                        | Opcode::TRY_ERR
                        | Opcode::TRY_OK
                        | Opcode::OK_TEST
                        | Opcode::OK_END
                        | Opcode::RETURN
                        | Opcode::RETURN_IF_ERR
                        | Opcode::FOR_1
                        | Opcode::FOR_2
                        | Opcode::FOR_3
                        | Opcode::LOOP
                        | Opcode::BREAKIFNOT
                        | Opcode::FOR_END
                        | Opcode::BREAK
                        | Opcode::CONTINUE
                        | Opcode::FN_BODY_DYN
                        | Opcode::FN_BODY_TYPED,
                    _
                ))
            ) { return; }
        }
        self.set_opcode_args(tokenizer, end as u32 - 1, OpcodeArgs::RANGE_FOR_SOURCE);
    }

    fn recorded_opcode_mut(&mut self, tokenizer: &ScriptTokenizer, at: u32) -> Option<&mut ScriptValue> {
        if at as usize >= self.opcodes.len() {
            error!(self, tokenizer, "stale code position");
            debug_assert!(false, "stale code position {at}");
            return None;
        }
        self.opcodes.get_mut(at as usize)
    }

    fn set_opcode_args(&mut self, tokenizer: &ScriptTokenizer, index: u32, args: OpcodeArgs) {
        if let Some(code) = self.recorded_opcode_mut(tokenizer, index) {
            code.set_opcode_args(args);
        }
    }

    /// The main loop and EOF reductions may inspect the current state stack.
    /// Work on emitted code and slot tables is charged where those ranges are used.
    fn admit_transition(&mut self, tokenizer: &ScriptTokenizer) -> bool {
        let Some(limits) = self.admission else { return true };
        if self.admission_error.is_some() {
            self.state.clear();
            return false;
        }
        if self.state.len() > limits.parser_states {
            self.state.clear();
            return self.refuse_admission(tokenizer, format!("nesting deeper than {} parser states", limits.parser_states));
        }
        self.charge_work(tokenizer, 1 + self.state.len())
    }

    #[inline]
    fn charge_work(&mut self, tokenizer: &ScriptTokenizer, work: usize) -> bool {
        let Some(limits) = &mut self.admission else { return true };
        if self.admission_error.is_some() { return false; }
        if limits.parse_work == usize::MAX { return true; }
        if let Some(left) = limits.parse_work.checked_sub(work) {
            limits.parse_work = left;
            return true;
        }
        self.refuse_admission(tokenizer, "total parse work exceeded".into())
    }

    #[cold]
    fn refuse_admission(&mut self, tokenizer: &ScriptTokenizer, message: String) -> bool {
        let index = (self.index as usize).min(tokenizer.tokens.len().saturating_sub(1));
        let (row, col) = tokenizer.token_start_row_col(index as u32).unwrap_or_default();
        let (line, column) = self.site(row, col);
        self.admission_error = Some(ScriptParserDiagnostic { line, column, message });
        self.had_error = true;
        false
    }

    /// A settled streaming step must have a complete token of lookahead.
    fn next_token<'t>(&self, tokenizer: &'t ScriptTokenizer, complete: Option<usize>) -> Option<&'t ScriptTokenPos> {
        let next = self.index as usize + 1;
        debug_assert!(complete.is_none_or(|end| next < end));
        tokenizer.tokens.get(next)
    }

    fn parse_step(
        &mut self,
        tokenizer: &ScriptTokenizer,
        tok: ScriptToken,
        values: &[ScriptValue],
        complete: Option<usize>,
    ) -> u32 {
        if !self.admit_transition(tokenizer) { return 0; }
        let op = tok.operator();
        let sep = tok.separator();
        let id = tok.identifier();
        let starts_field = id.not_empty()
            && self.next_token(tokenizer, complete)
                .is_some_and(|next| matches!(
                    next.token.operator(),
                    id!(:) | id!(:=) | id!(+:) | id!(<:) | id!(>:) | id!(^:)
                ));
        match self.state.pop().unwrap() {
            State::ForIdent { idents, index, round } => {
                // we push k and v
                // allow optional parens: `for (x, y) in z` is identical to `for x, y in z`.
                // One pair, around all the names: an unmatched one is an error, as it is anywhere.
                if tok.is_open_round() {
                    if round || idents > 0 {
                        error!(self, tokenizer, "Unexpected `(` in for");
                    }
                    self.state.push(State::ForIdent { idents, index, round: idents == 0 });
                    return 1;
                }
                if tok.is_close_round() {
                    if !round {
                        error!(self, tokenizer, "Unexpected `)` in for");
                    }
                    self.state.push(State::ForIdent { idents, index, round: false });
                    return 1;
                }
                if id.not_empty() {
                    if id == id!(in) {
                        if round {
                            error!(self, tokenizer, "Unclosed `(` before `in` in for");
                        }
                        // alright we move on to parsing the range expr
                        let expr_start = self.code_len();
                        self.state.push(State::ForBody { idents, index, expr_start });
                        self.state.push(State::BeginExpr { required: true });
                        return 1;
                    } else if idents < 3 {
                        if Self::is_reserved_binding(id) {
                            error!(
                                self,
                                tokenizer,
                                "'{}' is reserved and cannot be a for-loop variable",
                                id
                            );
                        }
                        // loop variables shadow per iteration — never a slot
                        self.slot_poison(tokenizer, id);
                        self.push_code(id.into(), self.index);
                        self.state.push(State::ForIdent {
                            idents: idents + 1,
                            index,
                            round,
                        });
                        return 1;
                    } else {
                        error!(self, tokenizer, "Too many identifiers in for");
                        return 0;
                    }
                }
                if sep == id!(,) {
                    // eat the commas
                    self.state.push(State::ForIdent { idents, index, round });
                    return 1;
                }
                error!(self, tokenizer, "Unexpected state in parsing for");
            }
            State::ForBody { idents, index, expr_start } => {
                // alright lets emit a for instruction
                self.mark_range_for_source(tokenizer, expr_start);
                let code_start = self.code_len();
                if idents == 1 {
                    self.slot_loop_enter(true);
                    self.push_code(Opcode::FOR_1.into(), index);
                } else if idents == 2 {
                    self.slot_loop_enter(true);
                    self.push_code(Opcode::FOR_2.into(), index);
                } else if idents == 3 {
                    self.slot_loop_enter(true);
                    self.push_code(Opcode::FOR_3.into(), index);
                } else {
                    error!(
                        self,
                        tokenizer, "Wrong number of identifiers for for loop {idents}"
                    );
                    return 0;
                }
                if tok.is_open_curly() {
                    self.state.push(State::ForBlock { code_start });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                } else {
                    self.state.push(State::ForExpr { code_start });
                    self.state.push(State::BeginExpr { required: true });
                }
            }
            State::Loop { index } => {
                let code_start = self.code_len();
                self.slot_loop_enter(false);
                self.push_code(Opcode::LOOP.into(), index);
                if tok.is_open_curly() {
                    self.state.push(State::ForBlock { code_start });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                } else {
                    self.state.push(State::ForExpr { code_start });
                    self.state.push(State::BeginExpr { required: true });
                }
            }
            State::While { index } => {
                let code_start = self.code_len();
                self.slot_loop_enter(false);
                self.push_code(Opcode::LOOP.into(), index);
                self.state.push(State::WhileTest { code_start });
                self.state.push(State::BeginExpr { required: true });
            }
            State::WhileTest { code_start } => {
                self.push_code(Opcode::BREAKIFNOT.into(), self.index);
                if tok.is_open_curly() {
                    self.state.push(State::ForBlock { code_start });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                } else {
                    self.state.push(State::ForExpr { code_start });
                    self.state.push(State::BeginExpr { required: true });
                }
            }
            // Match expression desugaring:
            // match x { 1 => true, 2 => {false} }
            // becomes:
            // let $mN = x
            // if $mN == 1 true else if $mN == 2 {false}
            State::MatchSubject { temp_id, index } => {
                // Subject expression has been parsed
                // Order is now: [temp_id, subject_value] - emit LET_DYN
                self.push_code(Opcode::LET_DYN.into(), index);
                self.state.push(State::MatchBlock { temp_id, index });
            }
            State::MatchBlock { temp_id, index } => {
                if tok.is_open_curly() {
                    self.state.push(State::MatchArmPattern {
                        temp_id,
                        first: true,
                        prev_else_start: 0,
                        index,
                    });
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected {{ after match expression");
                }
            }
            State::MatchArmPattern {
                temp_id,
                first: _,
                prev_else_start,
                index,
            } => {
                if tok.is_close_curly() {
                    self.close_empty_match(tokenizer, prev_else_start, index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                // Check for wildcard pattern `_`
                if id == id!(_) {
                    // Wildcard pattern - just expect => and body
                    self.state.push(State::MatchWildcardArrow {
                        prev_else_start,
                        index,
                    });
                    return 1;
                }
                // Emit temp_id to push the match subject value
                self.push_code(ScriptValue::from_id(temp_id), index);
                // Parse the pattern expression
                self.state.push(State::MatchArmArrow {
                    temp_id,
                    prev_else_start,
                    index,
                });
                self.state.push(State::BeginExpr { required: true });
            }
            State::MatchArmArrow {
                temp_id,
                prev_else_start,
                index,
            } => {
                // Pattern expression done, emit EQ and IF_TEST
                self.push_code(Opcode::EQ.into(), index);
                let if_start = self.code_len();
                self.push_code(Opcode::IF_TEST.into(), index);
                // Expect =>
                if op == id!(=>) {
                    // Parse arm body - check for block or expression
                    self.state.push(State::MatchArmBody {
                        temp_id,
                        if_start,
                        prev_else_start,
                        index,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected => after match pattern, got {}", tok.describe()
                    );
                }
            }
            State::MatchArmBody {
                temp_id,
                if_start,
                prev_else_start,
                index,
            } => {
                // Check if arm body is a block or expression (like IfTest does)
                if tok.is_open_curly() {
                    // Block body - use BeginStmt like if blocks
                    self.state.push(State::MatchArmBlock {
                        temp_id,
                        if_start,
                        prev_else_start,
                        last_was_sep: false,
                        index,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                // Expression body
                self.state.push(State::MatchMaybeArm {
                    temp_id,
                    if_start,
                    prev_else_start,
                    index,
                });
                self.state.push(State::BeginExpr { required: true });
            }
            State::MatchArmBlock {
                temp_id,
                if_start,
                prev_else_start,
                last_was_sep,
                index,
            } => {
                // Block body done, expect }
                if tok.is_close_curly() {
                    self.close_match_arm_block(last_was_sep);
                    self.state.push(State::MatchMaybeArm {
                        temp_id,
                        if_start,
                        prev_else_start,
                        index,
                    });
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} in match arm block");
                }
            }
            State::MatchWildcardArrow {
                prev_else_start,
                index,
            } => {
                // Wildcard pattern done, expect =>
                if op == id!(=>) {
                    // Parse wildcard arm body - check for block or expression
                    self.state.push(State::MatchWildcardBody {
                        prev_else_start,
                        index,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected => after _ wildcard pattern, got {}", tok.describe()
                    );
                }
            }
            State::MatchWildcardBody {
                prev_else_start,
                index,
            } => {
                // Check if wildcard body is a block or expression
                if tok.is_open_curly() {
                    // Block body
                    self.state.push(State::MatchWildcardBlock {
                        prev_else_start,
                        last_was_sep: false,
                        index,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                // Expression body
                self.state.push(State::MatchWildcardEnd {
                    prev_else_start,
                    index,
                });
                self.state.push(State::BeginExpr { required: true });
            }
            State::MatchWildcardBlock {
                prev_else_start,
                last_was_sep,
                index,
            } => {
                // Wildcard block body done, expect }
                if tok.is_close_curly() {
                    self.close_match_arm_block(last_was_sep);
                    self.state.push(State::MatchWildcardEnd {
                        prev_else_start,
                        index,
                    });
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} in wildcard arm block");
                }
            }
            State::MatchWildcardEnd {
                prev_else_start,
                index: _,
            } => {
                // Wildcard body done - patch any pending IF_ELSE to jump here
                self.patch_previous_else(tokenizer, prev_else_start);
                // Expect }
                if tok.is_close_curly() {
                    self.state.push(State::EndExpr);
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected }} after wildcard arm (no more arms allowed after _)"
                    );
                }
            }
            State::MatchMaybeArm {
                temp_id,
                if_start,
                prev_else_start,
                index,
            } => {
                // Arm body parsed. Now emit IF_ELSE and patch IF_TEST.

                // First, patch any previous arm's IF_ELSE to jump here (to current position)
                self.patch_previous_else(tokenizer, prev_else_start);

                if tok.is_close_curly() {
                    // End of match - no more arms, patch IF_TEST with need_nil flag
                    self.close_last_match_arm(tokenizer, if_start);
                    self.state.push(State::EndExpr);
                    return 1;
                }

                // More arms coming - emit IF_ELSE to skip remaining arms after this arm's body
                let else_start = self.code_len();
                self.push_code(Opcode::IF_ELSE.into(), index);

                // Patch IF_TEST to jump here (after arm body and IF_ELSE) to next arm
                self.set_opcode_args(
                    tokenizer,
                    if_start,
                    OpcodeArgs::from_u32(self.code_len() as u32 - if_start),
                );

                // Check for wildcard or regular arm
                if id == id!(_) {
                    // Next arm is wildcard - it's the final else body
                    self.state.push(State::MatchWildcardArrow {
                        prev_else_start: else_start,
                        index,
                    });
                    return 1;
                }

                // Continue with next regular arm, passing this arm's else_start
                self.state.push(State::MatchArmPattern {
                    temp_id,
                    first: false,
                    prev_else_start: else_start,
                    index,
                });
            }
            State::ForExpr { code_start } => {
                self.close_for_expr(tokenizer, code_start);
                return 0;
            }
            State::ForBlock { code_start } => {
                if tok.is_close_curly() {
                    self.close_for(tokenizer, code_start);
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found in for");
                    return 0;
                }
            }
            State::Use { index } => {
                if let Some(code) = self.opcodes.last() {
                    if let Some((Opcode::FIELD, _)) = code.as_opcode() {
                        self.pop_code();
                        {self.slot_disqualify_body(); self.push_code(Opcode::USE.into(), index)}
                    } else {
                        error!(self, tokenizer, "Error use expected field operation")
                    }
                }
            }
            State::Let { index } => {
                if id == id!(mut) {
                    // "let mut" is treated as "var"
                    self.state.push(State::Var { index });
                    return 1;
                } else if tok.is_open_square() {
                    self.pattern_open();
                    // Array destructuring: let [x, y] = ...
                    let ids_start = self.code_len();
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count: 0,
                        ids_start,
                    });
                    return 1;
                } else if tok.is_open_curly() {
                    self.pattern_open();
                    // Object destructuring: let {x, y} = ...
                    let ids_start = self.code_len();
                    self.state.push(State::LetObjectDestruct {
                        index,
                        count: 0,
                        ids_start,
                    });
                    return 1;
                } else if id.not_empty() {
                    if Self::is_reserved_binding(id) {
                        error!(
                            self,
                            tokenizer,
                            "'{}' is reserved and cannot be a variable name — 'me' and 'scope' are the implicit references; pick another name",
                            id
                        );
                    }
                    // lets expect an assignment expression
                    // push the id on to the stack
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetDynOrTyped { index, name: id });
                    return 1;
                } else {
                    // unknown
                    error!(self, tokenizer, "Let expected identifier");
                }
            }
            State::LetDynOrTyped { index, name } => {
                if op == id!(=) {
                    // assignment following
                    self.state.push(State::EmitLetDyn { index, name });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else if op == id!(:) {
                    // typed let: stays dynamic; the name must too
                    self.slot_poison(tokenizer, name);
                    self.state.push(State::LetType { index });
                    return 1;
                } else {
                    self.let_without_value(tokenizer, index, name);
                }
            }
            State::LetType { index } => {
                if id.not_empty() {
                    // lets expect an assignment expression
                    // push the id on to the stack
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetTypedAssign { index });
                    return 1;
                } else {
                    // unknown
                    error!(self, tokenizer, "Let type expected");
                }
            }
            State::LetTypedAssign { index } => {
                if op == id!(=) {
                    // assignment following
                    self.state.push(State::EmitLetTyped { index });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else {
                    self.let_typed_without_value(index);
                }
            }
            State::EmitLetDyn { index, name } => {
                self.slot_note_let(tokenizer, name);
                self.push_code(Opcode::LET_DYN.into(), index);
            }
            State::EmitLetTyped { index } => {
                self.push_code(Opcode::LET_TYPED.into(), index);
            }

            // ====== Array Destructuring: let [x, y = default, ...] = expr ======
            // Layout during parsing: [ids..., defaults_with_ifnil..., rhs]
            // Final generated code: [rhs, id_0, EXTRACT(0), id_1, EXTRACT(1), ..., DROP, defaults_with_ifnil]
            State::LetArrayDestruct {
                index,
                count,
                ids_start,
            } => {
                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 1;
                }
                if id.not_empty() {
                    // Just push the identifier
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetArrayDestructEl {
                        index,
                        count: count + 1,
                        binding_id: id,
                        ids_start,
                    });
                    return 1;
                } else if tok.is_open_curly() {
                    // Nested object pattern: let [{x, y}] = ...
                    // Push a marker that will be replaced with the nested pattern index
                    self.push_code(Opcode::NOP.into(), self.index); // placeholder
                    self.state.push(State::LetArrayDestructNestedObject {
                        index,
                        outer_count: count + 1,
                        outer_ids_start: ids_start,
                        nested_count: 0,
                    });
                    return 1;
                } else if tok.is_open_square() {
                    // Nested array pattern: let [[x, y]] = ...
                    self.push_code(Opcode::NOP.into(), self.index); // placeholder
                    self.state.push(State::LetArrayDestructNestedArray {
                        index,
                        outer_count: count + 1,
                        outer_ids_start: ids_start,
                        nested_count: 0,
                    });
                    return 1;
                } else if tok.is_close_square() {
                    let defaults_start = self.code_len();
                    self.state.push(State::LetArrayDestructRhs {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected identifier in array destructuring pattern"
                    );
                }
            }
            State::LetArrayDestructEl {
                index,
                count,
                binding_id,
                ids_start,
            } => {
                if op == id!(=) {
                    // Default value follows - parse it
                    let default_start = self.code_len();
                    self.state.push(State::LetArrayDestructDefault {
                        index,
                        count,
                        binding_id,
                        ids_start,
                        default_start,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 1;
                } else if id.not_empty() {
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetArrayDestructEl {
                        index,
                        count: count + 1,
                        binding_id: id,
                        ids_start,
                    });
                    return 1;
                } else if tok.is_close_square() {
                    let defaults_start = self.code_len();
                    self.state.push(State::LetArrayDestructRhs {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected '=' or identifier in array destructuring pattern"
                    );
                }
            }
            State::LetArrayDestructDefault {
                index,
                count,
                binding_id,
                ids_start,
                default_start,
            } => {
                // Default was parsed (value is in code stream at default_start..current)
                // Store it for later emission, don't emit inline
                debug_assert!(default_start > ids_start);
                let records = match self.take_records(default_start) {
                    Ok(records) => records,
                    Err(message) => {
                        error!(self, tokenizer, "{}", message);
                        return 0;
                    }
                };
                let default_start = default_start as usize;
                if !self.charge_work(tokenizer, (self.opcodes.len() - default_start).saturating_mul(2)) { return 0; }
                let value_code: Vec<_> = self.opcodes[default_start..].to_vec();
                let value_map: Vec<_> = self.source_map[default_start..].to_vec();
                self.opcodes.truncate(default_start);
                self.source_map.truncate(default_start);

                // Store the default for later
                self.destruct_defaults.push(DestructDefault {
                    binding: binding_id, code: value_code, map: value_map, records,
                });

                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 1;
                } else if id.not_empty() {
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetArrayDestructEl {
                        index,
                        count: count + 1,
                        binding_id: id,
                        ids_start,
                    });
                    return 1;
                } else if tok.is_close_square() {
                    let defaults_start = self.code_len();
                    self.state.push(State::LetArrayDestructRhs {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    return 1;
                } else {
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 0;
                }
            }
            // Nested object pattern inside array: let [{x, y}] = ...
            State::LetArrayDestructNestedObject {
                index,
                outer_count,
                outer_ids_start,
                nested_count,
            } => {
                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetArrayDestructNestedObject {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count,
                    });
                    return 1;
                }
                if id.not_empty() {
                    self.state.push(State::LetArrayDestructNestedObjectEl {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count: nested_count + 1,
                        binding_id: id,
                    });
                    return 1;
                } else if tok.is_close_curly() {
                    // Nested pattern complete - bindings were collected in NestedObjectEl
                    if let Some(NestedPattern::Object(ref bindings)) = self.nested_patterns.last() {
                        if bindings.len() == nested_count as usize {
                            // Pattern is complete, update the placeholder with the pattern index
                            let pattern_idx = self.nested_patterns.len() - 1;
                            let placeholder_pos =
                                outer_ids_start as usize + outer_count as usize - 1;
                            // Encode the nested pattern as a special marker: NOP with args = pattern_index + 1 (so 0 means "not nested")
                            self.opcodes[placeholder_pos] = ScriptValue::from_opcode_args(
                                Opcode::NOP,
                                OpcodeArgs::from_u32((pattern_idx + 1) as u32),
                            );
                        }
                    }
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count: outer_count,
                        ids_start: outer_ids_start,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected identifier in nested object pattern"
                    );
                }
            }
            State::LetArrayDestructNestedObjectEl {
                index,
                outer_count,
                outer_ids_start,
                nested_count,
                binding_id,
            } => {
                // Store the binding in the nested pattern
                if nested_count == 1 {
                    // First binding - create new pattern
                    self.nested_patterns
                        .push(NestedPattern::Object(vec![binding_id]));
                } else {
                    // Add to existing pattern
                    if let Some(NestedPattern::Object(ref mut bindings)) =
                        self.nested_patterns.last_mut()
                    {
                        bindings.push(binding_id);
                    }
                }

                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetArrayDestructNestedObject {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count,
                    });
                    return 1;
                } else if id.not_empty() {
                    self.state.push(State::LetArrayDestructNestedObjectEl {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count: nested_count + 1,
                        binding_id: id,
                    });
                    return 1;
                } else if tok.is_close_curly() {
                    // Pattern complete - update placeholder
                    let pattern_idx = self.nested_patterns.len() - 1;
                    let placeholder_pos = outer_ids_start as usize + outer_count as usize - 1;
                    self.opcodes[placeholder_pos] = ScriptValue::from_opcode_args(
                        Opcode::NOP,
                        OpcodeArgs::from_u32((pattern_idx + 1) as u32),
                    );
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count: outer_count,
                        ids_start: outer_ids_start,
                    });
                    return 1;
                } else {
                    self.state.push(State::LetArrayDestructNestedObject {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count,
                    });
                    return 0;
                }
            }

            // Nested array pattern inside array: let [[x, y]] = ...
            State::LetArrayDestructNestedArray {
                index,
                outer_count,
                outer_ids_start,
                nested_count,
            } => {
                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetArrayDestructNestedArray {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count,
                    });
                    return 1;
                }
                if id.not_empty() {
                    self.state.push(State::LetArrayDestructNestedArrayEl {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count: nested_count + 1,
                        binding_id: id,
                    });
                    return 1;
                } else if tok.is_close_square() {
                    // Nested pattern complete
                    if let Some(NestedPattern::Array(ref bindings)) = self.nested_patterns.last() {
                        if bindings.len() == nested_count as usize {
                            let pattern_idx = self.nested_patterns.len() - 1;
                            let placeholder_pos =
                                outer_ids_start as usize + outer_count as usize - 1;
                            self.opcodes[placeholder_pos] = ScriptValue::from_opcode_args(
                                Opcode::NOP,
                                OpcodeArgs::from_u32((pattern_idx + 1) as u32),
                            );
                        }
                    }
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count: outer_count,
                        ids_start: outer_ids_start,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected identifier in nested array pattern"
                    );
                }
            }
            State::LetArrayDestructNestedArrayEl {
                index,
                outer_count,
                outer_ids_start,
                nested_count,
                binding_id,
            } => {
                // Store the binding
                if nested_count == 1 {
                    self.nested_patterns
                        .push(NestedPattern::Array(vec![binding_id]));
                } else {
                    if let Some(NestedPattern::Array(ref mut bindings)) =
                        self.nested_patterns.last_mut()
                    {
                        bindings.push(binding_id);
                    }
                }

                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetArrayDestructNestedArray {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count,
                    });
                    return 1;
                } else if id.not_empty() {
                    self.state.push(State::LetArrayDestructNestedArrayEl {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count: nested_count + 1,
                        binding_id: id,
                    });
                    return 1;
                } else if tok.is_close_square() {
                    let pattern_idx = self.nested_patterns.len() - 1;
                    let placeholder_pos = outer_ids_start as usize + outer_count as usize - 1;
                    self.opcodes[placeholder_pos] = ScriptValue::from_opcode_args(
                        Opcode::NOP,
                        OpcodeArgs::from_u32((pattern_idx + 1) as u32),
                    );
                    self.state.push(State::LetArrayDestruct {
                        index,
                        count: outer_count,
                        ids_start: outer_ids_start,
                    });
                    return 1;
                } else {
                    self.state.push(State::LetArrayDestructNestedArray {
                        index,
                        outer_count,
                        outer_ids_start,
                        nested_count,
                    });
                    return 0;
                }
            }

            State::LetArrayDestructRhs {
                index,
                count,
                ids_start,
                defaults_start,
            } => {
                if op == id!(=) {
                    self.state.push(State::EmitLetArrayDestruct {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected '=' after destructuring pattern");
                }
            }
            State::EmitLetArrayDestruct {
                index,
                count,
                ids_start,
                defaults_start,
            } => {
                if !self.emit_let_array_destruct(tokenizer, index, count, ids_start, defaults_start) {
                    return 0;
                }
            }

            // ====== Object Destructuring: let {x, y = default, ...} = expr ======
            State::LetObjectDestruct {
                index,
                count,
                ids_start,
            } => {
                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetObjectDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 1;
                }
                if id.not_empty() {
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetObjectDestructEl {
                        index,
                        count: count + 1,
                        binding_id: id,
                        ids_start,
                    });
                    return 1;
                } else if tok.is_close_curly() {
                    let defaults_start = self.code_len();
                    self.state.push(State::LetObjectDestructRhs {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected identifier in object destructuring pattern"
                    );
                }
            }
            State::LetObjectDestructEl {
                index,
                count,
                binding_id,
                ids_start,
            } => {
                if op == id!(=) {
                    // Default value follows - parse it
                    let default_start = self.code_len();
                    self.state.push(State::LetObjectDestructDefault {
                        index,
                        count,
                        binding_id,
                        ids_start,
                        default_start,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetObjectDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 1;
                } else if id.not_empty() {
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetObjectDestructEl {
                        index,
                        count: count + 1,
                        binding_id: id,
                        ids_start,
                    });
                    return 1;
                } else if tok.is_close_curly() {
                    let defaults_start = self.code_len();
                    self.state.push(State::LetObjectDestructRhs {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected '=' or identifier in object destructuring pattern"
                    );
                }
            }
            State::LetObjectDestructDefault {
                index,
                count,
                binding_id,
                ids_start,
                default_start,
            } => {
                // Default was parsed - store it for later emission, don't emit inline
                debug_assert!(default_start > ids_start);
                let records = match self.take_records(default_start) {
                    Ok(records) => records,
                    Err(message) => {
                        error!(self, tokenizer, "{}", message);
                        return 0;
                    }
                };
                let default_start = default_start as usize;
                if !self.charge_work(tokenizer, (self.opcodes.len() - default_start).saturating_mul(2)) { return 0; }
                let value_code: Vec<_> = self.opcodes[default_start..].to_vec();
                let value_map: Vec<_> = self.source_map[default_start..].to_vec();
                self.opcodes.truncate(default_start);
                self.source_map.truncate(default_start);

                // Store the default for later
                self.destruct_defaults.push(DestructDefault {
                    binding: binding_id, code: value_code, map: value_map, records,
                });

                if sep == id!(,) || sep == id!(;) {
                    self.state.push(State::LetObjectDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 1;
                } else if id.not_empty() {
                    self.push_code(id.into(), self.index);
                    self.state.push(State::LetObjectDestructEl {
                        index,
                        count: count + 1,
                        binding_id: id,
                        ids_start,
                    });
                    return 1;
                } else if tok.is_close_curly() {
                    let defaults_start = self.code_len();
                    self.state.push(State::LetObjectDestructRhs {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    return 1;
                } else {
                    self.state.push(State::LetObjectDestruct {
                        index,
                        count,
                        ids_start,
                    });
                    return 0;
                }
            }
            State::LetObjectDestructRhs {
                index,
                count,
                ids_start,
                defaults_start,
            } => {
                if op == id!(=) {
                    self.state.push(State::EmitLetObjectDestruct {
                        index,
                        count,
                        ids_start,
                        defaults_start,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected '=' after destructuring pattern");
                }
            }
            State::EmitLetObjectDestruct {
                index,
                count,
                ids_start,
                defaults_start,
            } => {
                if !self.emit_let_object_destruct(tokenizer, index, count, ids_start, defaults_start) {
                    return 0;
                }
            }

            State::Var { index } => {
                if id.not_empty() {
                    if Self::is_reserved_binding(id) {
                        error!(
                            self,
                            tokenizer,
                            "'{}' is reserved and cannot be a variable name — 'me' and 'scope' are the implicit references; pick another name",
                            id
                        );
                    }
                    // lets expect an assignment expression
                    // push the id on to the stack
                    self.push_code(id.into(), self.index);
                    self.state.push(State::VarDynOrTyped { index, name: id });
                    return 1;
                } else {
                    // unknown
                    error!(self, tokenizer, "Var expected identifier");
                }
            }
            State::VarDynOrTyped { index, name } => {
                if op == id!(=) {
                    // assignment following
                    self.state.push(State::EmitVarDyn { index, name });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else if op == id!(:) {
                    // typed var: stays dynamic; the name must too
                    self.slot_poison(tokenizer, name);
                    self.state.push(State::VarType { index });
                    return 1;
                } else {
                    self.var_without_value(tokenizer, index, name);
                }
            }
            State::VarType { index } => {
                if id.not_empty() {
                    // lets expect an assignment expression
                    // push the id on to the stack
                    self.push_code(id.into(), self.index);
                    self.state.push(State::VarTypedAssign { index });
                    return 1;
                } else {
                    // unknown
                    error!(self, tokenizer, "Var type expected");
                }
            }
            State::VarTypedAssign { index } => {
                if op == id!(=) {
                    // assignment following
                    self.state.push(State::EmitVarTyped { index });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else {
                    self.var_typed_without_value(index);
                }
            }
            State::EmitVarDyn { index, name } => {
                self.emit_var_dyn(tokenizer, index, name);
            }
            State::EmitVarTyped { index } => {
                self.emit_var_typed(index);
            }
            State::EndRound => {
                // we expect a ) here
                //self.code.push(Opcode::END_FRAG.into());
                if tok.is_close_round() {
                    self.state.push(State::EndExpr);
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected )")
                }
            }
            State::EmitFnArgTyped { index } => {
                self.emit_fn_arg(index, true, true);
            }
            State::EmitFnArgDyn { index } => {
                self.emit_fn_arg(index, false, true);
            }
            State::FnMaybeLet { index } => {
                if id.not_empty() {
                    // ok we did fn id — binds the name dynamically
                    self.slot_poison(tokenizer, id);
                    self.push_code(id.into(), self.index);
                    self.push_code(Opcode::FN_LET_ARGS.into(), self.index);
                    self.state.push(State::FnLetMaybeArgs);
                    return 1;
                } else if tok.is_open_curly() {
                    // zero args function
                    self.push_code(Opcode::FN_ARGS.into(), self.index);
                    let fn_slot = self.code_len();
                    self.push_code(Opcode::FN_BODY_DYN.into(), self.index);
                self.slot_body_open(true);
                    self.state.push(State::EndFnBlock {
                        fn_slot,
                        last_was_sep: false,
                        index: self.index,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                // immediate args
                else if tok.is_open_round() {
                    self.push_code(Opcode::FN_ARGS.into(), self.index);
                    self.state.push(State::FnArgList { lambda: false });
                    return 1;
                } else {
                    self.state.push(State::EmitFnArgDyn { index });
                    error!(self, tokenizer, "Argument type expected in function");
                }
            }
            State::FnLetMaybeArgs => {
                // no args
                if tok.is_open_curly() {
                    let fn_slot = self.code_len();
                    self.push_code(Opcode::FN_BODY_DYN.into(), self.index);
                self.slot_body_open(true);
                    self.state.push(State::EndFnBlock {
                        fn_slot,
                        last_was_sep: false,
                        index: self.index,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                } else if tok.is_open_round() {
                    self.state.push(State::FnArgList { lambda: false });
                    return 1;
                } else {
                    error!(
                        self,
                        tokenizer, "Expected either {{ or ( in function definition"
                    );
                }
            }
            State::FnArgType { lambda, index } => {
                if id.not_empty() {
                    self.push_code(id.into(), self.index);
                    self.state.push(State::FnArgTypeAssign { lambda, index });
                    return 1;
                } else {
                    self.state.push(State::EmitFnArgDyn { index });
                    error!(self, tokenizer, "Argument type expected in function")
                }
            }
            State::FnArgTypeAssign { lambda, index } => {
                if !lambda && op == id!(=) {
                    // assignment following
                    self.state.push(State::EmitFnArgTyped { index });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else {
                    self.emit_fn_arg(index, true, false);
                }
            }
            State::FnArgMaybeType { lambda, index } => {
                if !lambda && op == id!(=) {
                    // assignment following
                    self.state.push(State::EmitFnArgDyn { index });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if op == id!(:) {
                    self.state.push(State::FnArgType { lambda, index });
                    return 1;
                }
                self.emit_fn_arg(index, false, false);
            }
            State::FnArgList { lambda } => {
                if id.not_empty() {
                    if Self::is_reserved_binding(id) {
                        error!(
                            self,
                            tokenizer,
                            "'{}' is reserved and cannot be an argument name",
                            id
                        );
                    }
                    // ident
                    self.push_code(id.into(), self.index);
                    self.state.push(State::FnArgList { lambda });
                    self.state.push(State::FnArgMaybeType {
                        lambda,
                        index: self.index,
                    });
                    return 1;
                }
                if lambda && op == id!(|) {
                    self.state.push(State::FnBody { lambda });
                    return 1;
                } else if !lambda && tok.is_close_round() {
                    self.state.push(State::FnBody { lambda });
                    return 1;
                }
                if sep == id!(,) {
                    self.state.push(State::FnArgList { lambda });
                    return 1;
                }
                // unexpected token, but just stay in the arg list mode
                error!(
                    self,
                    tokenizer, "Unexpected token in function argument list {:?}", tok
                );
                self.state.push(State::FnArgList { lambda });
                return 1;
            }
            State::FnBody { lambda } => {
                // Check for return type annotation with ->
                if op == id!(->) {
                    self.state.push(State::FnReturnType { lambda });
                    return 1;
                }
                let fn_slot = self.code_len() as _;
                self.push_code(Opcode::FN_BODY_DYN.into(), self.index);
                self.slot_body_open(true);
                if tok.is_open_curly() {
                    // function body
                    self.state.push(State::EndFnBlock {
                        fn_slot,
                        last_was_sep: false,
                        index: self.index,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                } else if lambda {
                    // function body can be expression expression
                    self.state.push(State::EndFnExpr {
                        fn_slot,
                        index: self.index,
                    });
                    self.state.push(State::BeginExpr { required: true });
                } else {
                    error!(
                        self,
                        tokenizer, "Unexpected token in function definition, expected {{ {:?}", tok
                    );
                }
            }
            State::FnReturnType { lambda } => {
                if id.not_empty() {
                    // we have a return type identifier
                    self.push_code(id.into(), self.index);
                    self.state.push(State::FnBodyTyped { lambda });
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected return type after ->");
                }
            }
            State::FnBodyTyped { lambda } => {
                let fn_slot = self.code_len() as _;
                self.push_code(Opcode::FN_BODY_TYPED.into(), self.index);
                self.slot_body_open(false);
                if tok.is_open_curly() {
                    // function body
                    self.state.push(State::EndFnBlock {
                        fn_slot,
                        last_was_sep: false,
                        index: self.index,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                } else if lambda {
                    // function body can be expression expression
                    self.state.push(State::EndFnExpr {
                        fn_slot,
                        index: self.index,
                    });
                    self.state.push(State::BeginExpr { required: true });
                } else {
                    error!(
                        self,
                        tokenizer, "Unexpected token in function definition, expected {{ {:?}", tok
                    );
                }
            }
            State::EscapedId => {
                if id.not_empty() {
                    // ident
                    self.push_code(id.escape(), self.index);
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected identifier after @");
                }
            }
            State::EndFnExpr { fn_slot, index } => {
                self.push_code(Opcode::RETURN.into(), index);
                self.slot_body_close(tokenizer);
                self.set_opcode_args(
                    tokenizer,
                    fn_slot as _,
                    OpcodeArgs::from_u32(self.code_len() as u32 - fn_slot),
                );
            }
            State::EndFnBlock {
                fn_slot,
                last_was_sep,
                index,
            } => {
                /* if !last_was_sep && Some(&Opcode::POP_TO_ME.into()) == self.code_last(){
                    self.pop_code();
                    self.push_code(Opcode::RETURN.into(), index);
                }*/
                self.push_fn_block_return(tokenizer, last_was_sep, index);
                self.slot_body_close(tokenizer);
                self.set_opcode_args(
                    tokenizer,
                    fn_slot as _,
                    OpcodeArgs::from_u32(self.code_len() as u32 - fn_slot),
                );

                if tok.is_close_curly() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            // alright we parsed a + b * c
            State::EmitFieldAssign { what_op, index } => {
                self.push_code(State::operator_to_field_assign(what_op), index);
            }
            State::EmitIndexAssign { what_op, index } => {
                self.push_code(State::operator_to_index_assign(what_op), index);
            }
            State::EmitOp {
                what_op,
                index,
                slot_assign,
                rhs_start,
            } => {
                if what_op == id!(..) {
                    self.warn_spread_range(tokenizer, index);
                }
                // Only a right operand that is exactly one constant folds: the
                // last code can also be the tail of an if, match or `||` whose
                // jumps land after it (`z * (if c { x } else { 2.0 })`), and
                // popping it moved those targets.
                if State::operator_supports_inline_number(what_op)
                    && !self.keep_numbers
                    && self.code_len() == rhs_start + 1
                {
                    if let Some(code) = self.code_last() {
                        if let Some(vf64) = code.as_f64() {
                            let num = vf64 as u64;
                            if vf64.is_sign_positive() && vf64.fract() == 0.0 && num <= OpcodeArgs::MAX_U32 as u64 {
                                self.pop_code();
                                self.emit_binary(tokenizer, what_op, Some(num as u32), index, None);
                                return 0;
                            }
                        }
                    }
                }
                // slot resolver: remember where this assign reduced so body
                // close can rewrite it to the slot form
                if let Some(name) = slot_assign {
                    if let Some((opcode, _)) = State::operator_to_opcode(what_op).as_opcode() {
                        self.slot_note_assign(tokenizer, name, opcode);
                    }
                }
                self.emit_binary(tokenizer, what_op, None, index, None);
                return 0;
            }
            State::EmitUnary { what_op, index } => {
                self.push_code(State::operator_to_unary(what_op), index);
                return 0;
            }
            State::EmitSplat { index } => {
                self.emit_splat(index);
                return 0;
            }
            State::ShortCircuitEnd { test_slot, .. } => {
                // Patch the TEST opcode's jump to skip to current position (after second operand)
                self.set_opcode_args(tokenizer, test_slot, OpcodeArgs::from_u32(self.code_len() - test_slot));
                self.last_jump_target = self.code_len();
                return 0;
            }
            State::ShortCircuitAssignEnd { test_slot, index } => {
                self.close_short_circuit_assign(tokenizer, test_slot, index);
                return 0;
            }
            State::EmitReturn {
                index,
                code_len_before,
            } => {
                self.emit_return(index, code_len_before);
                return 0;
            }
            State::EmitBreak { index } => {
                self.emit_break(index);
                return 0;
            }
            State::EmitContinue { index } => {
                self.emit_continue(index);
                return 0;
            }
            State::EndForList => {
                self.push_code(Opcode::END_ARRAY.into(), self.index);
                self.state.push(State::EndExpr);
                return 0;
            }
            State::EndBareSquare => {
                self.close_end_array();
                self.state.push(State::EndExpr);
                if tok.is_close_square() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected ] not found");
                    return 0;
                }
            }
            State::EndBare => {
                self.close_end_bare();
                self.state.push(State::EndExpr);
                if tok.is_close_curly() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            // emit the create prototype instruction
            State::EndProto => {
                self.push_code(Opcode::END_PROTO.into(), self.index);
                self.state.push(State::EndExpr);
                if tok.is_close_curly() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            // emit prototype instruction + proto inherit write (for +: operator)
            State::EndProtoInherit => {
                self.push_code(Opcode::END_PROTO.into(), self.index);
                self.push_code(Opcode::PROTO_INHERIT_WRITE.into(), self.index);
                self.state.push(State::EndExpr);
                if tok.is_close_curly() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            // emit prototype instruction + scope inherit write (for value += {} operator)
            State::EndScopeInherit => {
                self.push_code(Opcode::END_PROTO.into(), self.index);
                self.push_code(Opcode::SCOPE_INHERIT_WRITE.into(), self.index);
                self.state.push(State::EndExpr);
                if tok.is_close_curly() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            // emit prototype instruction + field inherit write (for obj.field += {} operator)
            State::EndFieldInherit => {
                self.push_code(Opcode::END_PROTO.into(), self.index);
                self.push_code(Opcode::FIELD_INHERIT_WRITE.into(), self.index);
                self.state.push(State::EndExpr);
                if tok.is_close_curly() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            // emit prototype instruction + index inherit write (for obj[index] += {} operator)
            State::EndIndexInherit => {
                self.push_code(Opcode::END_PROTO.into(), self.index);
                self.push_code(Opcode::INDEX_INHERIT_WRITE.into(), self.index);
                self.state.push(State::EndExpr);
                if tok.is_close_curly() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            State::EmitCallFromDo { is_method, index } => {
                self.close_call_from_do(is_method, index);
                self.state.push(State::EndExpr);
            }
            State::CallMaybeDo { is_method, index } => {
                if id == id!(do) && !starts_field {
                    self.state.push(State::EmitCallFromDo { is_method, index });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                } else {
                    self.emit_call_exec(is_method, index);
                    self.state.push(State::EndExpr);
                    return 0;
                }
            }
            State::EndCall { is_method, index } => {
                // expect )
                self.state.push(State::CallMaybeDo { is_method, index });
                if tok.is_close_round() {
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected ) not found");
                    return 0;
                }
            }
            State::ArrayIndex => {
                self.close_array_index();
                self.state.push(State::EndExpr);
                if tok.is_close_square() {
                    return 1;
                } else {
                    error!(self, tokenizer, "AT TOK {:?}", tok);
                    error!(self, tokenizer, "Expected ] not found");
                    return 0;
                }
            }

            State::TryTest { index } => {
                let try_start = self.code_len() as _;
                self.slot_disqualify_body();
                self.push_code(Opcode::TRY_TEST.into(), index);
                if tok.is_open_curly() {
                    self.state.push(State::TryTestBlock {
                        try_start,
                        last_was_sep: false,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                self.state.push(State::TryTestExpr { try_start });
                self.state.push(State::BeginExpr { required: true });
                return 0;
            }
            State::OkTest { index } => {
                let ok_start = self.code_len() as _;
                self.slot_disqualify_body();
                self.push_code(Opcode::OK_TEST.into(), index);
                if tok.is_open_curly() {
                    self.state.push(State::OkTestBlock {
                        ok_start,
                        last_was_sep: false,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                self.state.push(State::OkTestExpr { ok_start });
                self.state.push(State::BeginExpr { required: true });
                return 0;
            }
            State::OkTestExpr { ok_start } => {
                self.close_ok_test(tokenizer, ok_start, false);
                return 0;
            }
            State::OkTestBlock {
                ok_start,
                last_was_sep,
            } => {
                if tok.is_close_curly() {
                    self.close_ok_test(tokenizer, ok_start, !last_was_sep);
                    self.state.push(State::EndExpr);
                    return 1;
                } else {
                    self.close_ok_test(tokenizer, ok_start, false);
                    return 0;
                }
            }
            State::TryTestExpr { try_start } => {
                self.set_opcode_args(
                    tokenizer,
                    try_start,
                    OpcodeArgs::from_u32(self.code_len() as u32 - try_start),
                );
                self.state.push(State::TryErrBlockOrExpr {
                    allow_catch: true,
                    canonical_catch: false,
                    protected_was_block: false,
                    try_start,
                });
                return 0;
            }
            State::TryTestBlock {
                try_start,
                last_was_sep,
            } => {
                if tok.is_close_curly() {
                    if !last_was_sep && self.has_pop_to_me() {
                        self.clear_pop_to_me();
                    }
                    self.set_opcode_args(
                        tokenizer,
                        try_start,
                        OpcodeArgs::from_u32(self.code_len() as u32 - try_start),
                    );
                    self.state.push(State::TryErrBlockOrExpr {
                        allow_catch: true,
                        canonical_catch: false,
                        protected_was_block: true,
                        try_start,
                    });
                    return 1;
                } else {
                    self.set_opcode_args(
                        tokenizer,
                        try_start,
                        OpcodeArgs::from_u32(self.code_len() as u32 - try_start),
                    );
                    self.state.push(State::TryErrBlockOrExpr {
                        allow_catch: true,
                        canonical_catch: false,
                        protected_was_block: true,
                        try_start,
                    });
                    return 0;
                }
            }
            State::TryErrBlockOrExpr {
                allow_catch,
                canonical_catch,
                protected_was_block,
                try_start,
            } => {
                if allow_catch && id == id!(catch) && !starts_field {
                    // Canonical `try protected catch fallback`. A canonical
                    // block ends its final expression with a separator, which
                    // marked it pop-to-me; retain that tail value as the try
                    // value, then repatch the jump after removing the marker.
                    if protected_was_block && self.has_pop_to_me() {
                        self.clear_pop_to_me();
                    }
                    self.set_opcode_args(
                        tokenizer,
                        try_start,
                        OpcodeArgs::from_u32(self.code_len() as u32 - try_start),
                    );
                    // One-shot: a following identifier named `catch` is the
                    // fallback expression, never a second separator.
                    self.state.push(State::TryErrBlockOrExpr {
                        allow_catch: false,
                        canonical_catch: true,
                        protected_was_block,
                        try_start,
                    });
                    return 1;
                }
                let err_start = self.code_len() as _;
                self.push_code(Opcode::TRY_ERR.into(), self.index);
                if tok.is_open_curly() {
                    self.state.push(State::TryErrBlock {
                        canonical_catch,
                        err_start,
                        last_was_sep: false,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                self.state.push(State::TryErrExpr { err_start });
                self.state.push(State::BeginExpr { required: true });
                return 0;
            }
            State::TryErrExpr { err_start } => {
                self.close_try_err(tokenizer, err_start, false);
                self.state.push(State::TryOk {
                    err_start,
                    was_block: false,
                });
            }
            State::TryErrBlock {
                canonical_catch,
                err_start,
                last_was_sep,
            } => {
                if tok.is_close_curly() {
                    // Canonical fallback blocks keep their final expression as
                    // the try value even when a separator terminated it.
                    self.close_try_err(tokenizer, err_start, canonical_catch || !last_was_sep);
                    self.state.push(State::TryOk {
                        err_start,
                        was_block: true,
                    });
                    return 1;
                } else {
                    self.close_try_err(tokenizer, err_start, false);
                    error!(self, tokenizer, "Expected }} not found");
                    self.state.push(State::TryOk {
                        err_start,
                        was_block: false,
                    });
                    return 0;
                }
            }
            State::TryOk {
                err_start,
                was_block,
            } => {
                if id == id!(ok) && !starts_field {
                    // A successful legacy try skips TRY_OK itself so it enters
                    // the ok branch; without `ok`, TRY_ERR's encoded distance
                    // lands directly on the opcode after the fallback.
                    self.set_opcode_args(
                        tokenizer,
                        err_start,
                        OpcodeArgs::from_u32(self.code_len() as u32 - err_start + 1),
                    );
                    self.state.push(State::TryOkBlockOrExpr);
                    return 1;
                }
                if was_block {
                    self.state.push(State::EndExpr)
                }
                return 0;
            }
            State::TryOkBlockOrExpr => {
                let ok_start = self.code_len() as _;
                self.push_code(Opcode::TRY_OK.into(), self.index);
                if tok.is_open_curly() {
                    self.state.push(State::TryOkBlock {
                        ok_start,
                        last_was_sep: false,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                self.state.push(State::TryOkExpr { ok_start });
                self.state.push(State::BeginExpr { required: true });
                return 0;
            }
            State::TryOkExpr { ok_start } => {
                self.close_try_ok(tokenizer, ok_start, false);
            }
            State::TryOkBlock {
                ok_start,
                last_was_sep,
            } => {
                self.close_try_ok(tokenizer, ok_start, tok.is_close_curly() && !last_was_sep);
                if tok.is_close_curly() {
                    self.state.push(State::EndExpr);
                    return 1;
                } else {
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            State::IfTest { index, stmt } => {
                let if_start = self.code_len() as _;
                self.push_code(Opcode::IF_TEST.into(), index);
                if tok.is_open_curly() {
                    self.state.push(State::IfTrueBlock {
                        if_start,
                        last_was_sep: false,
                        stmt,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                if id == id!(else) {
                    error!(self, tokenizer, "Unexpected else, use {{}} to disambiguate");
                    return 1;
                }
                self.state.push(State::IfTrueExpr { if_start, stmt });
                self.state.push(State::BeginExpr { required: true });
                return 0;
            }
            State::IfTrueExpr { if_start, stmt } => {
                self.state.push(State::IfMaybeElse {
                    if_start,
                    was_block: false,
                    stmt,
                    true_valued: true,
                });
                return 0;
            }
            State::IfTrueBlock {
                if_start,
                last_was_sep,
                stmt,
            } => {
                if tok.is_close_curly() {
                    self.close_if_true_block(if_start, last_was_sep, stmt);
                    return 1;
                } else {
                    self.state.push(State::EndExpr);
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            State::IfMaybeElse {
                if_start,
                was_block,
                stmt,
                true_valued,
            } => {
                if id == id!(elif) && !starts_field {
                    // Desugar `elif ...` as `else { if ... }`: the rest of the
                    // chain parses as a nested if, and IfElseExpr patches this
                    // arm's IF_ELSE to the chain's end once it completes. The
                    // old push of IfMaybeElse{if_start} left the IF_ELSE's
                    // jump at 0 — an infinite loop — and re-patched the
                    // already-patched IF_TEST at the chain's end.
                    let else_start = self.code_len() as u32;
                    self.push_code(Opcode::IF_ELSE.into(), self.index);
                    self.set_opcode_args(
                        tokenizer,
                        if_start,
                        OpcodeArgs::from_u32(self.code_len() as u32 - if_start),
                    );

                    self.state.push(State::IfElseExpr {
                        else_start,
                        stmt,
                        true_valued,
                    });
                    self.state.push(State::IfTest {
                        index: self.index,
                        stmt,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if id == id!(else) && !starts_field {
                    let else_start = self.code_len() as u32;
                    self.push_code(Opcode::IF_ELSE.into(), self.index);
                    self.set_opcode_args(
                        tokenizer,
                        if_start,
                        OpcodeArgs::from_u32(self.code_len() as u32 - if_start),
                    );
                    self.state.push(State::IfElse {
                        else_start,
                        stmt,
                        true_valued,
                    });
                    return 1;
                }
                self.close_if_without_else(tokenizer, if_start, stmt, true_valued);
                if was_block {
                    // allow expression to chain
                    self.state.push(State::EndExpr)
                }
            }
            State::IfElse {
                else_start,
                stmt,
                true_valued,
            } => {
                if tok.is_open_curly() {
                    self.state.push(State::IfElseBlock {
                        else_start,
                        last_was_sep: false,
                        stmt,
                        true_valued,
                    });
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                self.state.push(State::IfElseExpr {
                    else_start,
                    stmt,
                    true_valued,
                });
                self.state.push(State::BeginExpr { required: true });
                return 0;
            }
            State::IfElseExpr {
                else_start,
                stmt,
                true_valued,
            } => {
                // An expression arm leaves a value, except an `else if`
                // chain in statement position whose arms left none.
                let else_valued = self.valueless_end != self.code_len();
                self.close_if_else(tokenizer, else_start, stmt, true_valued, else_valued);
                return 0;
            }
            State::IfElseBlock {
                else_start,
                last_was_sep,
                stmt,
                true_valued,
            } => {
                if tok.is_close_curly() {
                    self.close_if_else_block(tokenizer, else_start, last_was_sep, stmt, true_valued);
                    self.state.push(State::EndExpr);
                    return 1;
                } else {
                    self.state.push(State::EndExpr);
                    error!(self, tokenizer, "Expected }} not found");
                    return 0;
                }
            }
            State::BeginExpr { required } => {
                // Field names are literal identifiers, including keywords. Resolve
                // this context before dispatching expression keywords such as loop.
                let field_name = matches!(
                    self.state.last(),
                    Some(State::EmitOp {
                        what_op: id!(.) | id!(.?) | id!(me.),
                        ..
                    })
                ) || (matches!(self.state.last(), Some(State::EndStmt { .. })) && starts_field);
                if id.not_empty() && field_name {
                    self.push_code(ScriptValue::from_id(id), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if !required
                    && matches!(
                        self.state.last(),
                        Some(State::EmitReturn { .. } | State::EmitBreak { .. })
                    )
                    && (id == id!(let)
                        || id == id!(var)
                        || id == id!(use)
                        || id == id!(return)
                        || id == id!(break)
                        || id == id!(continue))
                {
                    return 0;
                }
                if let Some(index) = tok.as_rust_value() {
                    let Some(value) = values.get(index as usize).copied() else {
                        error!(self, tokenizer, "Rust value index {index} is unavailable");
                        self.state.push(State::EndExpr);
                        return 1;
                    };
                    self.push_code(value, self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if tok.is_open_curly() {
                    // Check if there's a pending +: operator for proto-inherit
                    if let Some(State::EmitOp {
                        what_op: id!(+:), ..
                    }) = self.state.last()
                    {
                        self.state.pop();
                        // Proto-inherit operator: field +: { ... }
                        // Emit PROTO_INHERIT_READ to read field and push proto value
                        self.push_code(Opcode::PROTO_INHERIT_READ.into(), self.index);
                        self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                        self.state.push(State::EndProtoInherit);
                        self.state.push(State::BeginStmt {
                            last_was_sep: false,
                        });
                        return 1;
                    }
                    // Check if there's a pending += operator for scope-inherit
                    if let Some(State::EmitOp {
                        what_op: id!(+=),
                        slot_assign,
                        ..
                    }) = self.state.last()
                    {
                        // += turned out to be scope-inherit: the target reads
                        // through the scope chain, so the name must stay dynamic
                        if let Some(name) = *slot_assign {
                            self.slot_poison(tokenizer, name);
                        }
                        self.state.pop();
                        // Scope-inherit operator: value += { ... }
                        // Emit SCOPE_INHERIT_READ to read variable and push proto value
                        self.push_code(Opcode::SCOPE_INHERIT_READ.into(), self.index);
                        self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                        self.state.push(State::EndScopeInherit);
                        self.state.push(State::BeginStmt {
                            last_was_sep: false,
                        });
                        return 1;
                    }
                    // Check if there's a pending field += or path +: for field-inherit
                    if let Some(State::EmitFieldAssign {
                        what_op: field_op @ (id!(+=) | id!(+:)),
                        ..
                    }) = self.state.last()
                    {
                        let read = State::field_inherit_read(*field_op);
                        self.state.pop();
                        // Field-inherit operator: obj.field += { ... } / a.b.c +: { ... }
                        // Emit the read of the field and push proto value
                        self.push_code(read.into(), self.index);
                        self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                        self.state.push(State::EndFieldInherit);
                        self.state.push(State::BeginStmt {
                            last_was_sep: false,
                        });
                        return 1;
                    }
                    // Check if there's a pending index += for index-inherit
                    if let Some(State::EmitIndexAssign {
                        what_op: id!(+=), ..
                    }) = self.state.last()
                    {
                        self.state.pop();
                        // Index-inherit operator: obj[index] += { ... }
                        // Emit INDEX_INHERIT_READ to read index and push proto value
                        self.push_code(Opcode::INDEX_INHERIT_READ.into(), self.index);
                        self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                        self.state.push(State::EndIndexInherit);
                        self.state.push(State::BeginStmt {
                            last_was_sep: false,
                        });
                        return 1;
                    }
                    self.push_code(Opcode::BEGIN_BARE.into(), self.index);
                    self.state.push(State::EndBare);
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                if tok.is_open_square() {
                    self.push_code(Opcode::BEGIN_ARRAY.into(), self.index);
                    self.state.push(State::EndBareSquare);
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                if tok.is_open_round() {
                    //self.code.push(Opcode::BEGIN_FRAG.into());
                    self.state.push(State::EndRound);
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if let Some(v) = tok.as_f64() {
                    self.push_code(ScriptValue::from_f64(v), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(v) = tok.as_u40() {
                    self.push_code(ScriptValue::from_u40(v), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(v) = tok.as_f32() {
                    self.push_code(ScriptValue::from_f32(v), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(v) = tok.as_u32() {
                    self.push_code(ScriptValue::from_u32(v), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(v) = tok.as_i32() {
                    self.push_code(ScriptValue::from_i32(v), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(v) = tok.as_f16() {
                    self.push_code(ScriptValue::from_f16(v), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                let wide = match tok {
                    ScriptToken::U8(v) => Some(ConstScalar::U8(v)),
                    ScriptToken::I8(v) => Some(ConstScalar::I8(v)),
                    ScriptToken::U16(v) => Some(ConstScalar::U16(v)),
                    ScriptToken::I16(v) => Some(ConstScalar::I16(v)),
                    ScriptToken::U64(v) => Some(ConstScalar::U64(v)),
                    ScriptToken::I64(v) => Some(ConstScalar::I64(v)),
                    ScriptToken::AbstractU64(v) => Some(ConstScalar::AbstractU64(v)),
                    _ => None,
                };
                if let Some(c) = wide {
                    self.push_const_scalar(c, self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(kind) = tok.as_neg_min_int() {
                    // `-128i8`: the minus right before the magnitude makes the
                    // exact minimum (no NEG); `128i8` and `-(128i8)` overflow.
                    if matches!(self.state.last(), Some(State::EmitUnary { what_op, .. }) if *what_op == id!(-)) {
                        self.state.pop();
                        match kind {
                            MinIntKind::I32 => self.push_code(ScriptValue::from_i32(i32::MIN), self.index),
                            MinIntKind::I8 => self.push_const_scalar(ConstScalar::I8(i8::MIN), self.index),
                            MinIntKind::I16 => self.push_const_scalar(ConstScalar::I16(i16::MIN), self.index),
                            MinIntKind::I64 => self.push_const_scalar(ConstScalar::I64(i64::MIN), self.index),
                        }
                    } else {
                        error!(self, tokenizer, "Integer literal overflows {}", kind.type_name());
                        self.push_code(NIL, self.index);
                    }
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(kind) = tok.as_invalid_number() {
                    // A streamed source's provisional last token (`0x` before
                    // `1f` arrives) is no error yet: the checkpoint discards it.
                    let provisional = tokenizer.has_provisional_token()
                        && self.index as usize + 1 == tokenizer.tokens.len();
                    if !provisional {
                        error!(self, tokenizer, "Invalid numeric literal: {}", kind.message());
                    }
                    self.push_code(NIL, self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if id == id!(if) {
                    // do if as an expression; a statement's own expression
                    // (or the `else if` of one) is in statement position
                    let stmt = match self.state.last() {
                        Some(State::EndStmt { .. }) => true,
                        Some(State::IfElseExpr { stmt, .. }) => *stmt,
                        _ => false,
                    };
                    self.state.push(State::IfTest {
                        index: self.index,
                        stmt,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if id == id!(try) {
                    // do if as an expression
                    self.state.push(State::TryTest { index: self.index });
                    return 1;
                }
                if id == id!(ok) {
                    // do if as an expression
                    self.state.push(State::OkTest { index: self.index });
                    return 1;
                }
                if id == id!(for) {
                    // A `for` in value position (`let bolts = for i in 0..4 { .. }`) is the
                    // list of its body's values, as `[for ..]` is.
                    // Call arguments are statements popped into the call: a `for` that starts one
                    // is a value too (`m.instance(post, for x in xs { .. })`).
                    let statement = matches!(self.state.last(), Some(State::EndStmt { .. }));
                    let call_arg = statement && matches!(self.state.iter().rev().nth(1), Some(State::EndCall { .. }));
                    if !statement || call_arg {
                        self.push_code(Opcode::BEGIN_ARRAY.into(), self.index);
                        self.state.push(State::EndForList);
                    }
                    self.state.push(State::ForIdent {
                        idents: 0,
                        index: self.index,
                        round: false,
                    });
                    return 1;
                }
                if id == id!(loop) {
                    self.state.push(State::Loop { index: self.index });
                    return 1;
                }
                if id == id!(while) {
                    self.state.push(State::While { index: self.index });
                    return 1;
                }
                if id == id!(match) {
                    // Generate temp variable name based on code position
                    // Avoid double-underscore identifiers in generated GLSL locals.
                    // The shader backend prefixes locals with `l_`, so `_match_*` would
                    // become `l__match_*`, which is reserved in GLSL ES.
                    let temp_name = format!("match_{}", self.code_len());
                    // Use from_str_with_lut to register the temp name in the LUT for lookup
                    let temp_id = LiveId::from_str_with_lut(&temp_name)
                        .unwrap_or_else(|_| LiveId::from_str(&temp_name));
                    // Emit temp_id FIRST, then parse subject expression, then LET_DYN
                    self.push_code(ScriptValue::from_id(temp_id), self.index);
                    self.state.push(State::MatchSubject {
                        temp_id,
                        index: self.index,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                // NOTE on `use x.*` semantics: a glob import copies the names
                // that exist in the target namespace AT THIS POINT in
                // evaluation. Names registered later — including later in the
                // SAME script_mod! block (e.g. `mod.widgets.Foo = ...` below a
                // `use mod.widgets.*`) — are NOT visible through the import
                // and must be referenced fully qualified (`mod.widgets.Foo`).
                // The runtime reports such misses as "variable X not found in
                // scope" with suggestions.
                if id == id!(use) {
                    self.state.push(State::Use { index: self.index });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if id == id!(fn) {
                    self.state.push(State::FnMaybeLet { index: self.index });
                    return 1;
                }
                if id == id!(let) {
                    // we have to have an identifier after let
                    self.state.push(State::Let { index: self.index });
                    return 1;
                }
                if id == id!(var) {
                    // we have to have an identifier after var
                    self.state.push(State::Var { index: self.index });
                    return 1;
                }
                if id == id!(return) {
                    let code_len_before = self.code_len() as u32;
                    self.state.push(State::EmitReturn {
                        index: self.index,
                        code_len_before,
                    });
                    self.state.push(State::BeginExpr { required: false });
                    return 1;
                }
                if id == id!(break) {
                    self.state.push(State::EmitBreak { index: self.index });
                    self.state.push(State::BeginExpr { required: false });
                    return 1;
                }
                if id == id!(continue) {
                    self.state.push(State::EmitContinue { index: self.index });
                    return 1;
                }
                if id == id!(true) {
                    self.push_code(ScriptValue::from_bool(true), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if id == id!(false) {
                    self.push_code(ScriptValue::from_bool(false), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if id == id!(me) {
                    self.push_code(Opcode::ME.into(), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if id == id!(scope) {
                    self.slot_disqualify_body();
                    self.push_code(Opcode::SCOPE.into(), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if id == id!(nil) {
                    self.push_code(NIL, self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if id.not_empty() {
                    self.slot_note_read(tokenizer, id);
                    self.push_code(ScriptValue::from_id(id), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(v) = tok.as_color() {
                    self.push_code(ScriptValue::from_color(v), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if let Some(value) = tok.as_string() {
                    self.push_code(value, self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if op == id!(*) {
                    self.push_code(ScriptValue::from_id(id!(*)), self.index);
                    self.state.push(State::EndExpr);
                    return 1;
                }
                if op == id!(-) || op == id!(+) || op == id!(!) || op == id!(~) {
                    self.state.push(State::EmitUnary {
                        what_op: op,
                        index: self.index,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if op == id!(@) {
                    self.state.push(State::EndExpr);
                    self.state.push(State::EscapedId);
                    return 1;
                }
                if op == id!(||) {
                    self.push_code(Opcode::FN_ARGS.into(), self.index);
                    self.state.push(State::FnBody { lambda: true });
                    return 1;
                }
                if op == id!(|) {
                    self.push_code(Opcode::FN_ARGS.into(), self.index);
                    self.state.push(State::FnArgList { lambda: true });
                    return 1;
                }
                if op == id!(.) {
                    self.state.push(State::EmitOp {
                        what_op: id!(me.),
                        index: self.index,
                        slot_assign: None,
                        rhs_start: self.code_len(),
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if op == id!(..) {
                    // Prefix .. is the splat operator
                    self.state.push(State::EmitSplat { index: self.index });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                if !required && (sep == id!(;) || sep == id!(,)) {
                    // self.push_code(NIL, self.index);
                }
                if required {
                    error!(
                        self,
                        tokenizer, "Expected expression, found {}", tok.describe()
                    );
                    self.push_code_none(NIL);
                }
            }

            State::EndExpr => {
                // Newline-delimited statements: a *postfix* `(` (call), `[`
                // (index), or `{` (proto instantiation) on a new line does NOT
                // glue onto the just-completed expression; it begins a new
                // statement. Without this, `let h = x % 7` followed by
                // `(h + 6) % 7` on the next line parses as calling the number 7
                // with `(h + 6)` -- the calendar-app bug -- and a line-leading
                // bare-object statement `{v: x}` after a value line compiled as
                // instantiating that value as a prototype, silently mangling
                // both statements. These three are the footgun class: each can
                // be BOTH a postfix operator on the previous value AND the
                // start of a fresh statement, so greedy gluing is a silent
                // surprise.
                //
                // Infix operators and `.` are deliberately NOT diverted: they
                // cannot begin a statement, so a leading one is unambiguously a
                // continuation -- and makepad's shader DSL relies on exactly that
                // to break long math across lines (`let c = a * k\n + (b) * j`).
                // `-` can do both, and its spacing says which: `- b` continues
                // the line above, `-b` against its operand is a new statement
                // (`w += 1\n -v`: a body's value).
                // To continue an expression across lines, lead the new line with an
                // operator (or trail the previous line with one).
                //
                // Suppressed inside `( )`/`[ ]`, where newlines are insignificant
                // and even a `(`/`[` is part of the surrounding expression.
                if tokenizer.token_preceded_by_newline(self.index)
                    && (tok.is_open_round() || tok.is_open_square() || tok.is_open_curly()
                        || op == id!(-) && tokenizer.token_glued_to_next(self.index))
                    && !self.inside_round_square_bracket()
                {
                    return 0;
                }
                // Array literal elements may be space separated, so there a
                // `[` after whitespace starts the next element: `[[1 2] [3 4]]`
                // is two rows, not a row indexed by `[3 4]`. `a[i]` indexes.
                if tok.is_open_square()
                    && tokenizer.token_preceded_by_space(self.index)
                    && self.inside_array_literal()
                {
                    return 0;
                }
                if op == id!(~) {
                    return 0;
                }
                if op == id!(?) {
                    // we have a post op return if err
                    if let Some(State::EmitOp { what_op, index, .. }) = self.state.last() {
                        if *what_op == id!(.) || *what_op == id!(.?) {
                            self.push_code(State::operator_to_opcode(*what_op), *index);
                            self.state.pop();
                        }
                    }
                    self.push_code(State::operator_to_opcode(id!(?)), self.index);
                    return 1;
                }
                // named operators
                // With optional commas, `and:` or `and :=` starts the next field rather
                // than continuing the preceding field's value as an operator.
                if starts_field {
                    return 0;
                }
                let op = if id == id!(is) {
                    id!(is)
                } else if id == id!(and) {
                    id!(&&)
                } else if id == id!(or) {
                    id!(||)
                } else {
                    op
                };

                // Handle short-circuit operators (&&, ||, |?) specially
                // These need the TEST opcode emitted BEFORE the second operand
                if State::is_short_circuit_op(op) {
                    // Emit any pending unary operators first - they bind tighter than all binary ops
                    self.flush_pending_unary(tokenizer);

                    let op_order = State::operator_order(op);

                    // First, process any pending EmitOp with higher or equal precedence
                    // (this ensures proper operator precedence)
                    while let Some(last) = self.state.last() {
                        if let State::EmitOp {
                            what_op,
                            index,
                            slot_assign,
                            ..
                        } = last
                        {
                            if State::operator_order(*what_op) <= op_order {
                                let what_op = *what_op;
                                let index = *index;
                                // defensive: a drained assign loses its slot
                                // marker — keep the name fully dynamic
                                if let Some(name) = *slot_assign {
                                    self.slot_poison(tokenizer, name);
                                }
                                self.state.pop();
                                self.emit_binary(tokenizer, what_op, None, index, Some(self.index));
                            } else {
                                break;
                            }
                        } else if let State::ShortCircuitEnd { test_slot, what_op } = last {
                            // Keep a lower-precedence left operator open until
                            // its entire right-hand expression has been emitted.
                            if State::operator_order(*what_op) > op_order {
                                break;
                            }
                            // Patch higher or equal precedence short-circuit ops
                            let test_slot = *test_slot;
                            self.state.pop();
                            self.set_opcode_args(
                                tokenizer,
                                test_slot,
                                OpcodeArgs::from_u32(self.code_len() - test_slot),
                            );
                            self.last_jump_target = self.code_len();
                        } else {
                            break;
                        }
                    }

                    // `a.b.c ?? d`: the field reads ending the left operand
                    // are optional, a missing field (or a nil object) reads
                    // as nil without an error, so `??` gives `d`.
                    if op == id!(??) {
                        self.quiet_trailing_field_reads(tokenizer);
                    }

                    // Emit the TEST opcode with placeholder jump
                    let test_slot = self.code_len();
                    self.push_code(State::short_circuit_opcode(op).into(), self.index);

                    // Push state to patch the jump after second operand is parsed
                    self.state.push(State::ShortCircuitEnd {
                        test_slot,
                        what_op: op,
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }

                // Handle ?= with lazy evaluation for SIMPLE variable assignments only
                // Field/index assignments (x.f?=, x[i]?=) use their own opcodes with eager evaluation
                // Emits: [id, ASSIGN_IFNIL(jump), rhs_code, ASSIGN]
                if op == id!(?=) {
                    // Only use lazy eval for simple variable assignment (last code is an identifier)
                    // For field/index assignments, fall through to normal operator handling
                    let is_simple_var_assign = self.code_last().map(|c| c.is_id()).unwrap_or(false)
                        && self
                            .state
                            .last()
                            .map(|s| {
                                !matches!(
                                    s,
                                    State::EmitOp {
                                        what_op: id!(.) | id!(.?),
                                        ..
                                    }
                                )
                            })
                            .unwrap_or(true)
                        && self.code_last() != Some(&Opcode::ARRAY_INDEX.into());

                    if is_simple_var_assign {
                        // Emit any pending unary operators first
                        loop {
                            if let Some(State::EmitUnary { what_op, index }) = self.state.last() {
                                let (what_op, index) = (*what_op, *index);
                                self.state.pop();
                                self.push_code(State::operator_to_unary(what_op), index);
                            } else {
                                break;
                            }
                        }

                        // Emit ASSIGN_IFNIL with placeholder jump
                        let test_slot = self.code_len();
                        self.push_code(Opcode::ASSIGN_IFNIL.into(), self.index);

                        // Push state to emit ASSIGN and patch jump after RHS is parsed
                        self.state.push(State::ShortCircuitAssignEnd {
                            test_slot,
                            index: self.index,
                        });
                        self.state.push(State::BeginExpr { required: true });
                        return 1;
                    }
                    // else: fall through to normal operator handling for field/index ?=
                }

                if State::operator_order(op) != 0 {
                    // Emit any pending unary operators, but only if this binary op has lower
                    // precedence than unary (order >= 6). Field access (order 3) has higher
                    // precedence than unary, so -x.y should parse as -(x.y), not (-x).y
                    if State::operator_order(op) >= 6 && !State::is_assign_operator(op) {
                        self.flush_pending_unary(tokenizer);
                    }

                    // Slot resolver: an assign operator directly after a bare
                    // id we logged makes that id an assignment target, not a
                    // read. Detect BEFORE the index/field diversions below —
                    // their guards (ARRAY_INDEX / dot-op below) are mutually
                    // exclusive with "last emitted is that id".
                    let slot_assign = if State::is_assign_operator(op) {
                        self.slot_take_assign_target(tokenizer, op)
                    } else {
                        None
                    };
                    let next_state = State::EmitOp {
                        what_op: op,
                        index: self.index,
                        slot_assign,
                        rhs_start: self.code_len(),
                    };
                    // check if we have a ..[] =
                    if Some(&Opcode::ARRAY_INDEX.into()) == self.code_last() {
                        if State::is_assign_operator(op) {
                            self.pop_code();
                            self.state.push(State::EmitIndexAssign {
                                what_op: op,
                                index: self.index,
                            });
                            self.state.push(State::BeginExpr { required: true });
                            return 1;
                        }
                    }
                    // check if we need to generate proto_field ops
                    if let Some(last) = self.state.pop() {
                        if let State::EmitOp {
                            what_op: id!(.) | id!(.?),
                            ..
                        } = last
                        {
                            if State::is_assign_operator(op) {
                                // For : operator with field chain like field.sub: value
                                // transform to me.field.sub = value. `+:` and `:=` take the
                                // same path (`a.b.c +: {..}` is `a +: { b +: { c +: {..} } }`,
                                // `a.b.c := v` is `a +: { b +: { c := v } }`).
                                if op == id!(:) || op == id!(+:) || op == id!(:=) {
                                    // Find the start of the field chain by walking backwards
                                    // The chain structure is: [id, id, (FIELD, id)*]
                                    // e.g. field.sub -> [id(field), id(sub)]
                                    // e.g. field.sub.sub2 -> [id(field), id(sub), FIELD, id(sub2)]
                                    let mut chain_start = self.opcodes.len();

                                    // Walk backwards through ids and FIELDs
                                    while chain_start > 0 {
                                        if !self.charge_work(tokenizer, 1) { return 0; }
                                        let prev = chain_start - 1;
                                        if self.opcodes[prev].is_id()
                                            || self.opcodes[prev] == Opcode::FIELD.into()
                                        {
                                            chain_start = prev;
                                        } else {
                                            break;
                                        }
                                    }

                                    // The chain must begin with an identifier; a
                                    // malformed chain reaching here would put the
                                    // paired PROTO_FIELD insert out of bounds.
                                    let Some(proto_field_index) = chain_start.checked_add(2) else {
                                        error!(self, tokenizer, "Malformed prototype field assignment");
                                        self.state.push(State::BeginExpr { required: true });
                                        return 1;
                                    };
                                    let chain_starts_with_id = self
                                        .opcodes
                                        .get(chain_start)
                                        .is_some_and(ScriptValue::is_id);
                                    let proto_field_slot_is_valid =
                                        proto_field_index <= self.opcodes.len().saturating_add(1);
                                    if !chain_starts_with_id || !proto_field_slot_is_valid {
                                        error!(self, tokenizer, "Malformed prototype field assignment");
                                        self.state.push(State::BeginExpr { required: true });
                                        return 1;
                                    }
                                    if !self.insert_code_with_source(tokenizer, chain_start, Opcode::ME.into(), Some(self.index))
                                        || !self.insert_code_with_source(tokenizer, proto_field_index, Opcode::PROTO_FIELD.into(), Some(self.index))
                                    {
                                        return 0;
                                    }
                                }

                                // Patch remaining FIELD to PROTO_FIELD
                                let mut end = self.opcodes.len();
                                while end >= 2 {
                                    if !self.charge_work(tokenizer, 2) { return 0; }
                                    let pair = &mut self.opcodes[end - 2..end];
                                    end -= 2;
                                    if pair[0].is_id() && pair[1] == Opcode::FIELD.into() {
                                        pair[1] = Opcode::PROTO_FIELD.into()
                                    } else if pair[1].is_id() && pair[0] == Opcode::FIELD.into() {
                                        pair[0] = Opcode::PROTO_FIELD.into()
                                    } else {
                                        break;
                                    }
                                }
                                self.state.push(State::EmitFieldAssign {
                                    what_op: op,
                                    index: self.index,
                                });
                                self.state.push(State::BeginExpr { required: true });
                                return 1;
                            }
                        }
                        if last.is_heq_prio(next_state) {
                            // Push `last` back first
                            self.state.push(last);

                            // Find the correct position to insert the new operator.
                            // It should be inserted below ALL EmitOp states that have higher or equal priority.
                            // This ensures correct operator precedence for expressions like t.x*t.y + t.z*t.w
                            let mut insert_pos = self.state.len();
                            for i in (0..self.state.len()).rev() {
                                if let State::EmitOp { what_op, .. } = &self.state[i] {
                                    if State::binds_before(*what_op, op) {
                                        insert_pos = i;
                                    } else {
                                        break;
                                    }
                                } else {
                                    break;
                                }
                            }

                            // Insert new operator and BeginExpr at the found position
                            self.state
                                .insert(insert_pos, State::BeginExpr { required: true });
                            self.state.insert(
                                insert_pos,
                                State::EmitOp {
                                    what_op: op,
                                    index: self.index,
                                    slot_assign,
                                    rhs_start: self.code_len(),
                                },
                            );
                            return 1;
                        } else {
                            self.state.push(last);
                        }
                    }
                    self.state.push(State::EmitOp {
                        what_op: op,
                        index: self.index,
                        slot_assign,
                        rhs_start: self.code_len(),
                    });
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }

                if tok.is_open_curly() {
                    for state in self.state.iter().rev() {
                        if let State::EmitOp { .. } = state {
                        } else if let State::EmitUnary { .. } = state {
                        } else if let State::ShortCircuitEnd { .. } = state {
                        } else if let State::IfTest { .. } = state {
                            return 0;
                        } else if let State::TryTestExpr { .. } = state {
                            return 0;
                        } else if let State::WhileTest { .. } = state {
                            return 0;
                        } else if let State::ForBody { .. } = state {
                            return 0;
                        } else if let State::MatchSubject { .. } = state {
                            return 0;
                        } else {
                            break;
                        }
                    }
                    if let Some(last) = self.state.pop() {
                        if let State::EmitOp {
                            what_op: id!(.),
                            index,
                            ..
                        } = last
                        {
                            self.push_code(State::operator_to_opcode(id!(.)), index);
                        } else if let State::EmitOp {
                            what_op: id!(.?),
                            index,
                            ..
                        } = last
                        {
                            self.push_code(State::operator_to_opcode(id!(.?)), index);
                        } else if let State::EmitOp {
                            what_op: id!(+:), ..
                        } = last
                        {
                            // Proto-inherit operator: field +: Proto { ... }
                            // Emit PROTO_INHERIT_READ to read field and push proto value
                            self.push_code(Opcode::PROTO_INHERIT_READ.into(), self.index);
                            self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                            self.state.push(State::EndProtoInherit);
                            self.state.push(State::BeginStmt {
                                last_was_sep: false,
                            });
                            return 1;
                        } else if let State::EmitOp {
                            what_op: id!(+=),
                            slot_assign,
                            ..
                        } = last
                        {
                            // scope-inherit: target name must stay dynamic
                            if let Some(name) = slot_assign {
                                self.slot_poison(tokenizer, name);
                            }
                            // Scope-inherit operator: value += Proto { ... }
                            // Emit SCOPE_INHERIT_READ to read variable and push proto value
                            self.push_code(Opcode::SCOPE_INHERIT_READ.into(), self.index);
                            self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                            self.state.push(State::EndScopeInherit);
                            self.state.push(State::BeginStmt {
                                last_was_sep: false,
                            });
                            return 1;
                        } else if let State::EmitFieldAssign {
                            what_op: field_op @ (id!(+=) | id!(+:)),
                            ..
                        } = last
                        {
                            // Field-inherit operator: obj.field += Proto { ... } / a.b +: Proto { ... }
                            // Emit the read of the field and push proto value
                            self.push_code(State::field_inherit_read(field_op).into(), self.index);
                            self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                            self.state.push(State::EndFieldInherit);
                            self.state.push(State::BeginStmt {
                                last_was_sep: false,
                            });
                            return 1;
                        } else if let State::EmitIndexAssign {
                            what_op: id!(+=), ..
                        } = last
                        {
                            // Index-inherit operator: obj[index] += Proto { ... }
                            // Emit INDEX_INHERIT_READ to read index and push proto value
                            self.push_code(Opcode::INDEX_INHERIT_READ.into(), self.index);
                            self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                            self.state.push(State::EndIndexInherit);
                            self.state.push(State::BeginStmt {
                                last_was_sep: false,
                            });
                            return 1;
                        } else {
                            self.state.push(last);
                        }
                    }
                    // `{...}{...}` is NOT object-inherits-from-object. If the value we just
                    // finished is a bare object literal (last opcode END_BARE), a following
                    // `{` begins a NEW value separated by an implicit ("magic") comma - not a
                    // proto-inherit. EndExpr was already popped, so returning 0 without
                    // consuming `{` lets the enclosing collection/argument/block loop (where
                    // commas are optional) parse it as the next element. This makes comma-less
                    // `[{a} {b}]`, `f({a} {b})` and `{ {a} {b} }` parse as separate items
                    // instead of silently collapsing into one. `Ident{...}` instantiation ends
                    // in END_PROTO / an id (not END_BARE), so it is unaffected and still protos.
                    if self.code_last() == Some(&Opcode::END_BARE.into()) {
                        return 0;
                    }
                    self.push_code(Opcode::BEGIN_PROTO.into(), self.index);
                    self.state.push(State::EndProto);
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                if tok.is_open_round() {
                    // (A `(` starting a new line was already diverted to a new
                    // statement by the newline-continuation guard at the top of
                    // EndExpr, so here it is always a same-line call.)
                    if let Some(last) = self.state.pop() {
                        if let State::EmitOp {
                            what_op: id!(.) | id!(.?),
                            ..
                        } = last
                        {
                            self.push_code(Opcode::METHOD_CALL_ARGS.into(), self.index);
                            self.state.push(State::EndCall {
                                is_method: true,
                                index: self.index,
                            });
                            self.state.push(State::BeginStmt {
                                last_was_sep: false,
                            });
                        } else {
                            self.state.push(last);
                            self.push_code(Opcode::CALL_ARGS.into(), self.index);
                            self.state.push(State::EndCall {
                                is_method: false,
                                index: self.index,
                            });
                            self.state.push(State::BeginStmt {
                                last_was_sep: false,
                            });
                        }
                    }
                    return 1;
                }
                if tok.is_open_square() {
                    if let Some(last) = self.state.pop() {
                        if let State::EmitOp {
                            what_op: id!(.),
                            index,
                            ..
                        } = last
                        {
                            self.push_code(State::operator_to_opcode(id!(.)), index);
                        } else if let State::EmitOp {
                            what_op: id!(.?),
                            index,
                            ..
                        } = last
                        {
                            self.push_code(State::operator_to_opcode(id!(.?)), index);
                        } else {
                            self.state.push(last);
                        }
                    }
                    self.state.push(State::ArrayIndex);
                    self.state.push(State::BeginExpr { required: true });
                    return 1;
                }
                return 0;
            }
            State::BeginStmt { last_was_sep } => {
                if sep == id!(;) || sep == id!(,) {
                    // just eat it
                    // we can pop all operator emits
                    self.state.push(State::BeginStmt { last_was_sep: true });
                    // we should also force a 'nil' in if/else/fn calls just like Rust
                    return 1;
                }
                if tok.is_close_round() || tok.is_close_curly() || tok.is_close_square() {
                    if last_was_sep {
                        self.mark_block_sep();
                    }
                    // pop and let the stack handle it
                    return 0;
                }
                // lets do an expression statement as fallthrough
                self.state.push(State::EndStmt { last: self.index });
                self.state.push(State::BeginExpr { required: false });
                return 0;
            }
            State::EndStmt { last } => {
                if last == self.index {
                    error!(
                        self,
                        tokenizer, "Parser stuck on character {:?}, skipping", tok
                    );
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 1;
                }
                // in a function call we need the

                if self.last_stmt_leaves_no_value() {
                    self.state.push(State::BeginStmt {
                        last_was_sep: false,
                    });
                    return 0;
                }
                // otherwise pop to me
                self.set_pop_to_me();
                //self.push_code_none(Opcode::POP_TO_ME.into());
                self.state.push(State::BeginStmt {
                    last_was_sep: false,
                });
                return 0;
            }
        }
        0
    }

    /// No enclosing state claimed the current token. Report it and resume at the next statement.
    fn recover_at_root(&mut self, tokenizer: &ScriptTokenizer) -> bool {
        debug_assert!(self.state.is_empty());
        if self.admission_error.is_some() {
            return false;
        }
        let token = &tokenizer.tokens[self.index as usize].token;
        error!(self, tokenizer, "Unexpected {}", token.describe());
        self.index += 1;
        self.state.push(State::BeginStmt { last_was_sep: false });
        true
    }

    #[relax_api(run)]
    pub fn parse(
        &mut self,
        tokenizer: &ScriptTokenizer,
        file: &str,
        offsets: (usize, usize),
        values: &[ScriptValue],
    ) {
        self.file = file.to_string();
        self.line_offset = offsets.0;
        self.col_offset = offsets.1;
        // wait for the tokens to be consumed
        let mut steps_zero = 0;
        let tokens = &tokenizer.tokens;
        while self.index < tokens.len() as u32 {
            if self.state.is_empty() {
                if !self.recover_at_root(tokenizer) { break; }
                steps_zero = 0;
                continue;
            }
            let tok = if let Some(tok) = tokens.get(self.index as usize) {
                tok.token.clone()
            } else {
                ScriptToken::StreamEnd
            };

            let step = self.parse_step(tokenizer, tok, values, None);
            if step == 0 {
                steps_zero += 1;
            } else {
                steps_zero = 0;
            }
            // println!("{:?} {:?}", self.code, self.state);
            if steps_zero > 1000 {
                error!(self, tokenizer, "Parser stuck on token {:?}", tok);
                break;
            }
            self.index += step;
        }

        let last_index = self.index.saturating_sub(1);
        // A whole text that ends inside a string asked for a string and never finished it:
        // the lexer reads on to the end of the text, so this can only be the last token.
        if !self.had_error {
            if let Some(last) = tokens.len().checked_sub(1) {
                if matches!(tokens[last].token, ScriptToken::StringUnfinished) {
                    let at = self.index;
                    self.index = last as u32;
                    self.report_error(tokenizer, "Unexpected end of input inside a string".to_string());
                    self.index = at;
                }
            }
        }
        self.close_open_states(tokenizer, last_index, TextEnd::Final);
        self.finish_patterns();

        // Handle the last value as the script's return value, similar to function blocks
        if self.has_pop_to_me() {
            self.clear_pop_to_me();
            self.push_code(Opcode::RETURN.into(), self.index.saturating_sub(1));
        } else if self.opcodes.len() > 0 {
            // Check if last opcode already returns or is a statement that doesn't produce a value
            let needs_nil_return = if let Some(code) = self.code_last() {
                if let Some((opcode, _)) = code.as_opcode() {
                    opcode != Opcode::RETURN
                } else {
                    true
                }
            } else {
                true
            };
            if needs_nil_return {
                self.push_code(
                    ScriptValue::from_opcode_args(Opcode::RETURN, OpcodeArgs::NIL),
                    self.index.saturating_sub(1),
                );
            }
        }
    }

    /// Whether this state still needs a token beyond its closer or terminator.
    fn owed_at_end(&self, state: &State) -> bool {
        if let State::Use { .. } = state {
            // Only the reduced operand tells us whether the import ended in a field.
            return !matches!(self.code_last().and_then(|v| v.as_opcode()), Some((Opcode::FIELD, _)));
        }
        matches!(state,
            State::BeginExpr { required: true } | State::EscapedId
            | State::ForIdent { .. } | State::ForBody { .. } | State::Loop { .. }
            | State::While { .. } | State::WhileTest { .. } | State::IfTest { .. } | State::IfElse { .. }
            | State::OkTest { .. } | State::TryTest { .. } | State::TryTestBlock { .. }
            | State::TryTestExpr { .. } | State::TryErrBlockOrExpr { .. } | State::TryOkBlockOrExpr
            | State::FnMaybeLet { .. } | State::FnLetMaybeArgs | State::FnArgList { .. }
            | State::FnArgType { .. } | State::FnBody { .. } | State::FnReturnType { .. } | State::FnBodyTyped { .. }
            | State::Let { .. } | State::LetType { .. } | State::Var { .. } | State::VarType { .. }
            | State::LetArrayDestruct { .. } | State::LetArrayDestructEl { .. }
            | State::LetArrayDestructDefault { .. } | State::LetArrayDestructRhs { .. }
            | State::LetArrayDestructNestedObject { .. } | State::LetArrayDestructNestedObjectEl { .. }
            | State::LetArrayDestructNestedArray { .. } | State::LetArrayDestructNestedArrayEl { .. }
            | State::LetObjectDestruct { .. } | State::LetObjectDestructEl { .. }
            | State::LetObjectDestructDefault { .. } | State::LetObjectDestructRhs { .. }
            | State::MatchSubject { .. } | State::MatchBlock { .. } | State::MatchArmArrow { .. }
            | State::MatchArmBody { .. } | State::MatchWildcardArrow { .. } | State::MatchWildcardBody { .. }
        )
    }

    /// A `;` ended the block's last statement: tell the block state beneath the `BeginStmt`, which
    /// closes the block with no value. The live `BeginStmt` arm calls it on a closer, and the end of
    /// the text on every open block, where its closer never comes.
    fn mark_block_sep(&mut self) {
        match self.state.last_mut() {
            Some(
                State::TryTestBlock { last_was_sep, .. }
                | State::TryErrBlock { last_was_sep, .. }
                | State::TryOkBlock { last_was_sep, .. }
                | State::IfTrueBlock { last_was_sep, .. }
                | State::IfElseBlock { last_was_sep, .. }
                | State::MatchArmBlock { last_was_sep, .. }
                | State::MatchWildcardBlock { last_was_sep, .. }
                | State::EndFnBlock { last_was_sep, .. },
            ) => *last_was_sep = true,
            _ => {}
        }
    }

    /// A `for` loop's end: leave its slot scope, end the loop, and give its FOR the distance to here.
    fn close_for(&mut self, tokenizer: &ScriptTokenizer, code_start: u32) {
        self.slot_loop_exit(tokenizer);
        self.push_code_none(Opcode::FOR_END.into());
        let jump_to = (self.code_len() - code_start) as _;
        self.set_opcode_args(tokenizer, code_start, OpcodeArgs::from_u32(jump_to));
    }

    /// A `for` whose body is an expression: its value goes to `me`, then the loop ends.
    fn close_for_expr(&mut self, tokenizer: &ScriptTokenizer, code_start: u32) {
        self.set_pop_to_me();
        self.close_for(tokenizer, code_start);
    }

    /// The end of an `ok` body: its OK_TEST jumps here, to its OK_END. A block's last value stays
    /// the body's value (`clear_tail`).
    fn close_ok_test(&mut self, tokenizer: &ScriptTokenizer, ok_start: u32, clear_tail: bool) {
        self.set_opcode_args(tokenizer, ok_start, OpcodeArgs::from_u32(self.code_len() - ok_start));
        if clear_tail && self.has_pop_to_me() {
            self.clear_pop_to_me();
        }
        self.push_code(Opcode::OK_END.into(), self.index);
    }

    /// The end of a `try` fallback: a successful try jumps over it, to here.
    fn close_try_err(&mut self, tokenizer: &ScriptTokenizer, err_start: u32, clear_tail: bool) {
        if clear_tail && self.has_pop_to_me() {
            self.clear_pop_to_me();
        }
        self.last_jump_target = self.code_len();
        self.set_opcode_args(tokenizer, err_start, OpcodeArgs::from_u32(self.code_len() - err_start));
    }

    /// The end of the `ok` branch of a `try`: its TRY_OK jumps here.
    fn close_try_ok(&mut self, tokenizer: &ScriptTokenizer, ok_start: u32, clear_tail: bool) {
        self.set_opcode_args(tokenizer, ok_start, OpcodeArgs::from_u32(self.code_len() - ok_start));
        if clear_tail && self.has_pop_to_me() {
            self.clear_pop_to_me();
        }
    }

    /// `match x {}`: patch the pending IF_ELSE of a previous arm, and the match is nil.
    fn close_empty_match(&mut self, tokenizer: &ScriptTokenizer, prev_else_start: u32, index: u32) {
        if prev_else_start > 0 {
            self.set_opcode_args(
                tokenizer,
                prev_else_start,
                OpcodeArgs::from_u32(self.code_len() as u32 - prev_else_start),
            );
        }
        self.push_code(NIL, index);
    }

    /// A match arm's block ends. A match is an expression: a valueless arm yields nil like a
    /// missing `_` arm does.
    fn close_match_arm_block(&mut self, last_was_sep: bool) {
        if !self.close_arm_block(last_was_sep) {
            self.push_code(Opcode::NIL_ARM.into(), self.index);
        }
    }

    /// Patch the previous arm's IF_ELSE to jump here, to the current position.
    fn patch_previous_else(&mut self, tokenizer: &ScriptTokenizer, prev_else_start: u32) {
        if prev_else_start > 0 {
            self.last_jump_target = self.code_len();
            self.set_opcode_args(
                tokenizer,
                prev_else_start,
                OpcodeArgs::from_u32(self.code_len() as u32 - prev_else_start),
            );
        }
    }

    /// The match's last arm: no more arms, so its IF_TEST jumps here with the need_nil flag.
    fn close_last_match_arm(&mut self, tokenizer: &ScriptTokenizer, if_start: u32) {
        self.last_jump_target = self.code_len();
        self.set_opcode_args(
            tokenizer,
            if_start,
            OpcodeArgs::from_u32(self.code_len() as u32 - if_start).set_need_nil(),
        );
    }

    /// `a ?= v`: ASSIGN after the right side, then the test jumps here.
    fn close_short_circuit_assign(&mut self, tokenizer: &ScriptTokenizer, test_slot: u32, index: u32) {
        self.push_code(Opcode::ASSIGN.into(), index);
        self.set_opcode_args(tokenizer, test_slot, OpcodeArgs::from_u32(self.code_len() - test_slot));
        self.last_jump_target = self.code_len();
    }

    /// The `}` of an if's true block: its last statement's value is the arm's, and `else` may follow.
    fn close_if_true_block(&mut self, if_start: u32, last_was_sep: bool, stmt: bool) {
        let true_valued = self.close_arm_block(last_was_sep);
        self.state.push(State::IfMaybeElse {
            if_start,
            was_block: true,
            stmt,
            true_valued,
        });
    }

    /// An if with no else: the missing arm is worth nil (IF_TEST's NEED_NIL). A statement if whose
    /// true arm leaves no value leaves none at all; in expression position that arm yields nil too.
    fn close_if_without_else(&mut self, tokenizer: &ScriptTokenizer, if_start: u32, stmt: bool, true_valued: bool) {
        let valueless = stmt && !true_valued;
        if !true_valued && !stmt {
            self.push_code(Opcode::NIL_ARM.into(), self.index);
        }
        self.last_jump_target = self.code_len();
        let args = OpcodeArgs::from_u32(self.code_len() as u32 - if_start);
        if valueless {
            self.set_opcode_args(tokenizer, if_start, args);
            self.valueless_end = self.code_len();
        } else {
            self.set_opcode_args(tokenizer, if_start, args.set_need_nil());
        }
    }

    /// The `}` of an else block: the two arms agree on a value.
    fn close_if_else_block(
        &mut self,
        tokenizer: &ScriptTokenizer,
        else_start: u32,
        last_was_sep: bool,
        stmt: bool,
        true_valued: bool,
    ) {
        let else_valued = self.close_arm_block(last_was_sep);
        self.close_if_else(tokenizer, else_start, stmt, true_valued, else_valued);
    }

    // The closes below are shared: the live handler of a state calls them on its closer, and
    // `close_open_states` on the end of the text, where the closer never comes.

    fn close_end_bare(&mut self) {
        self.push_code(Opcode::END_BARE.into(), self.index);
    }

    fn close_end_array(&mut self) {
        self.push_code(Opcode::END_ARRAY.into(), self.index);
    }

    fn close_array_index(&mut self) {
        self.push_code(Opcode::ARRAY_INDEX.into(), self.index);
    }

    fn emit_call_exec(&mut self, is_method: bool, index: u32) {
        if is_method {
            self.push_code(Opcode::METHOD_CALL_EXEC.into(), index);
        } else {
            self.push_code(Opcode::CALL_EXEC.into(), index);
        }
    }

    /// `f() do expr`: the expression is the call's last argument.
    fn close_call_from_do(&mut self, is_method: bool, index: u32) {
        self.set_pop_to_me();
        self.emit_call_exec(is_method, index);
    }

    fn emit_splat(&mut self, index: u32) {
        self.push_code(Opcode::ME_SPLAT.into(), index);
    }

    fn emit_return(&mut self, index: u32, code_len_before: u32) {
        if self.code_len() as u32 == code_len_before {
            // No expression was parsed after `return` — bare void return
            self.push_code(ScriptValue::from_opcode_args(Opcode::RETURN, OpcodeArgs::NIL), index);
        } else {
            // Expression was parsed — return with value
            self.push_code(Opcode::RETURN.into(), index);
        }
    }

    fn emit_break(&mut self, index: u32) {
        self.push_code(Opcode::BREAK.into(), index);
    }

    fn emit_continue(&mut self, index: u32) {
        self.push_code(Opcode::CONTINUE.into(), index);
    }

    /// `let x` without value: stays dynamic; the name must too.
    fn let_without_value(&mut self, tokenizer: &ScriptTokenizer, index: u32, name: LiveId) {
        self.slot_poison(tokenizer, name);
        self.push_code(ScriptValue::from_opcode_args(Opcode::LET_DYN, OpcodeArgs::NIL), index);
    }

    fn let_typed_without_value(&mut self, index: u32) {
        self.push_code(ScriptValue::from_opcode_args(Opcode::LET_TYPED, OpcodeArgs::NIL), index);
    }

    /// `var x` without value: stays dynamic; the name must too.
    fn var_without_value(&mut self, tokenizer: &ScriptTokenizer, index: u32, name: LiveId) {
        self.slot_poison(tokenizer, name);
        self.push_code(ScriptValue::from_opcode_args(Opcode::VAR_DYN, OpcodeArgs::NIL), index);
    }

    fn var_typed_without_value(&mut self, index: u32) {
        self.push_code(ScriptValue::from_opcode_args(Opcode::VAR_TYPED, OpcodeArgs::NIL), index);
    }

    fn emit_var_dyn(&mut self, tokenizer: &ScriptTokenizer, index: u32, name: LiveId) {
        // VAR_DYN binds exactly like LET_DYN; it slots like a let
        // (VAR_SLOT keeps the var-ness for the shader compiler)
        self.slot_note_var(tokenizer, name);
        self.push_code(Opcode::VAR_DYN.into(), index);
    }

    fn emit_var_typed(&mut self, index: u32) {
        self.push_code(Opcode::VAR_TYPED.into(), index);
    }

    /// One function argument: typed or not, with its default on the stack or with a nil one.
    fn emit_fn_arg(&mut self, index: u32, typed: bool, has_default: bool) {
        let opcode = if typed { Opcode::FN_ARG_TYPED } else { Opcode::FN_ARG_DYN };
        let code = if has_default {
            opcode.into()
        } else {
            ScriptValue::from_opcode_args(opcode, OpcodeArgs::NIL)
        };
        self.push_code(code, index);
    }

    /// Closes every state still open at the end of the text.
    /// Used by the ordinary parse and the streaming run-ahead.
    fn close_open_states(&mut self, tokenizer: &ScriptTokenizer, last_index: u32, text: TextEnd) {
        let mut let_closed = false;
        // set_pop_to_me() reads self.index for source map entries, so point it
        // at the last valid token rather than one-past-end.
        self.index = last_index;
        while !self.state.is_empty() && self.admit_transition(tokenizer) {
            let state = self.state.pop().unwrap();
            let code_before = self.code_len();
            let mut closes_let = false;
            if text == TextEnd::Final && !self.had_error && self.owed_at_end(&state) {
                if let Some(last) = tokenizer.tokens.get(last_index as usize) {
                    self.report_error(tokenizer, format!("Unexpected end of input after {}", last.token.describe()));
                }
            }
            match state {
                State::EndProto => {
                    self.push_code(Opcode::END_PROTO.into(), last_index);
                }
                State::EndProtoInherit => {
                    self.push_code(Opcode::END_PROTO.into(), last_index);
                    self.push_code(Opcode::PROTO_INHERIT_WRITE.into(), last_index);
                }
                State::EndScopeInherit => {
                    self.push_code(Opcode::END_PROTO.into(), last_index);
                    self.push_code(Opcode::SCOPE_INHERIT_WRITE.into(), last_index);
                }
                State::EndFieldInherit => {
                    self.push_code(Opcode::END_PROTO.into(), last_index);
                    self.push_code(Opcode::FIELD_INHERIT_WRITE.into(), last_index);
                }
                State::EndIndexInherit => {
                    self.push_code(Opcode::END_PROTO.into(), last_index);
                    self.push_code(Opcode::INDEX_INHERIT_WRITE.into(), last_index);
                }
                State::EndStmt { .. } => {
                    // The EndStmt of an auto-closed `let` must NOT mark a
                    // statement value: LET consumed it, the final RETURN
                    // would pop an empty stack. Same for a statement that
                    // leaves no value, such as a loop ending the source.
                    // A `let` inside an expression (`(0 = let l`) is not
                    // one: what closed after it took it as an operand.
                    if !let_closed && !self.last_stmt_leaves_no_value() {
                        self.set_pop_to_me();
                    }
                    let_closed = false;
                }
                State::EmitOp {
                    what_op,
                    index,
                    slot_assign,
                    ..
                } => {
                    if let Some(name) = slot_assign {
                        self.slot_poison(tokenizer, name);
                    }
                    self.emit_binary(tokenizer, what_op, None, index, Some(last_index + 1));
                }
                State::EmitUnary { what_op, index } => {
                    self.push_code(State::operator_to_unary(what_op), index);
                }
                // `use mod.x.*` as the source's last statement: the import, not a field read.
                State::Use { index } => {
                    if let Some((Opcode::FIELD, _)) = self.opcodes.last().and_then(|c| c.as_opcode()) {
                        self.pop_code();
                        self.slot_disqualify_body();
                        self.push_code(Opcode::USE.into(), index);
                    }
                    closes_let = true;
                }
                // `a.b = v` / `a[i] = v` as the source's last statement.
                State::EmitFieldAssign { what_op, index } => {
                    self.push_code(State::operator_to_field_assign(what_op), index);
                }
                State::EmitIndexAssign { what_op, index } => {
                    self.push_code(State::operator_to_index_assign(what_op), index);
                }
                State::CallMaybeDo { is_method, index } => {
                    // A call as the final tokens of the source: no next token
                    // arrived to rule out a trailing `do` block, so resolve it
                    // as a plain call here (a later streamed append restores
                    // the checkpoint and re-parses if a `do` does arrive).
                    self.emit_call_exec(is_method, index);
                }
                // The closes below run what the live handler runs on its closer, through the
                // helper the live arm calls; the closer token itself is not needed.
                // The `;` ended the block's last statement: the block beneath closes with no value.
                State::BeginStmt { last_was_sep: true } => self.mark_block_sep(),
                State::ForBlock { code_start } => self.close_for(tokenizer, code_start),
                State::ForExpr { code_start } => self.close_for_expr(tokenizer, code_start),
                State::OkTestBlock { ok_start, last_was_sep } => self.close_ok_test(tokenizer, ok_start, !last_was_sep),
                State::OkTestExpr { ok_start } => self.close_ok_test(tokenizer, ok_start, false),
                State::TryErrBlock { canonical_catch, err_start, last_was_sep } => {
                    self.close_try_err(tokenizer, err_start, canonical_catch || !last_was_sep);
                }
                State::TryErrExpr { err_start } => self.close_try_err(tokenizer, err_start, false),
                State::TryOkBlock { ok_start, last_was_sep } => self.close_try_ok(tokenizer, ok_start, !last_was_sep),
                State::TryOkExpr { ok_start } => self.close_try_ok(tokenizer, ok_start, false),
                State::MatchArmPattern { prev_else_start, index, .. } => {
                    self.close_empty_match(tokenizer, prev_else_start, index);
                }
                // The block arms close as their `}` does, then the arm that follows closes the match.
                State::MatchArmBlock { temp_id, if_start, prev_else_start, last_was_sep, index } => {
                    self.close_match_arm_block(last_was_sep);
                    self.state.push(State::MatchMaybeArm { temp_id, if_start, prev_else_start, index });
                }
                State::MatchWildcardBlock { prev_else_start, last_was_sep, index } => {
                    self.close_match_arm_block(last_was_sep);
                    self.state.push(State::MatchWildcardEnd { prev_else_start, index });
                }
                State::MatchMaybeArm { if_start, prev_else_start, .. } => {
                    self.patch_previous_else(tokenizer, prev_else_start);
                    self.close_last_match_arm(tokenizer, if_start);
                }
                State::MatchWildcardEnd { prev_else_start, .. } => self.patch_previous_else(tokenizer, prev_else_start),
                State::ShortCircuitAssignEnd { test_slot, index } => {
                    self.close_short_circuit_assign(tokenizer, test_slot, index);
                }
                State::EndBare => self.close_end_bare(),
                State::EndBareSquare => self.close_end_array(),
                // The live arm resolves the call through `CallMaybeDo`: so does the end.
                State::EndCall { is_method, index } => {
                    self.state.push(State::CallMaybeDo { is_method, index });
                }
                State::ArrayIndex => self.close_array_index(),
                State::EmitCallFromDo { is_method, index } => self.close_call_from_do(is_method, index),
                State::EmitSplat { index } => self.emit_splat(index),
                State::EmitReturn { index, code_len_before } => self.emit_return(index, code_len_before),
                State::EmitBreak { index } => self.emit_break(index),
                State::EmitContinue { index } => self.emit_continue(index),
                State::LetDynOrTyped { index, name } => {
                    self.let_without_value(tokenizer, index, name);
                    closes_let = true;
                }
                State::LetTypedAssign { index } => {
                    self.let_typed_without_value(index);
                    closes_let = true;
                }
                State::VarDynOrTyped { index, name } => {
                    self.var_without_value(tokenizer, index, name);
                    closes_let = true;
                }
                State::VarTypedAssign { index } => {
                    self.var_typed_without_value(index);
                    closes_let = true;
                }
                State::EmitVarDyn { index, name } => {
                    self.emit_var_dyn(tokenizer, index, name);
                    closes_let = true;
                }
                State::EmitVarTyped { index } => {
                    self.emit_var_typed(index);
                    closes_let = true;
                }
                State::FnArgMaybeType { index, .. } => self.emit_fn_arg(index, false, false),
                State::FnArgTypeAssign { index, .. } => self.emit_fn_arg(index, true, false),
                State::EmitFnArgDyn { index } => self.emit_fn_arg(index, false, true),
                State::EmitFnArgTyped { index } => self.emit_fn_arg(index, true, true),
                State::ShortCircuitEnd { test_slot, .. } => {
                    // A short-circuit op at end of source: patch its jump so a
                    // taken test doesn't land on a stale zero offset.
                    self.set_opcode_args(tokenizer, test_slot, OpcodeArgs::from_u32(self.code_len() - test_slot));
                    self.last_jump_target = self.code_len();
                }
                // An if still open at end of source (`if c { 1 } else`): a
                // zero jump offset loops forever, so jump to the end.
                // The block arms close their last statement as their `}` does and carry on below.
                State::IfTrueBlock { if_start, last_was_sep, stmt } => {
                    self.close_if_true_block(if_start, last_was_sep, stmt);
                }
                State::IfElseBlock { else_start, last_was_sep, stmt, true_valued } => {
                    self.close_if_else_block(tokenizer, else_start, last_was_sep, stmt, true_valued);
                }
                State::IfMaybeElse { if_start, stmt, true_valued, .. } => {
                    self.close_if_without_else(tokenizer, if_start, stmt, true_valued);
                }
                // The other arms may not agree on a value; streamed runs are silenced.
                State::IfTrueExpr { if_start, .. } => {
                    let args = OpcodeArgs::from_u32(self.code_len() - if_start).set_need_nil();
                    self.set_opcode_args(tokenizer, if_start, args);
                    self.last_jump_target = self.code_len();
                }
                State::IfElse { else_start, .. }
                | State::IfElseExpr { else_start, .. } => {
                    self.set_opcode_args(tokenizer, else_start, OpcodeArgs::from_u32(self.code_len() - else_start));
                    self.last_jump_target = self.code_len();
                }
                // A fn/lambda body still open at end of source: close it the
                // same way the live states do — without this, the body's
                // jump-over stays 0 (FN_BODY_DYN re-runs, finds its me gone,
                // and execution FALLS INTO the body at definition time) and
                // any pending `let` below never binds.
                State::EndFnExpr { fn_slot, index } => {
                    self.push_code(Opcode::RETURN.into(), index);
                    self.slot_body_close(tokenizer);
                    self.set_opcode_args(
                        tokenizer,
                        fn_slot as _,
                        OpcodeArgs::from_u32(self.code_len() as u32 - fn_slot),
                    );
                }
                State::EndFnBlock {
                    fn_slot,
                    last_was_sep,
                    index,
                } => {
                    self.push_fn_block_return(tokenizer, last_was_sep, index);
                    self.slot_body_close(tokenizer);
                    self.set_opcode_args(
                        tokenizer,
                        fn_slot as _,
                        OpcodeArgs::from_u32(self.code_len() as u32 - fn_slot),
                    );
                }
                // `let xs = for .. { .. }` as the source's last statement: close its list.
                State::EndForList => {
                    self.push_code(Opcode::END_ARRAY.into(), last_index);
                }
                State::EmitLetDyn { index, name } => {
                    self.slot_note_let(tokenizer, name);
                    self.push_code(Opcode::LET_DYN.into(), index);
                    // A let statement leaves no value: without this, the
                    // trailing RETURN pops the value LET just consumed.
                    self.clear_pop_to_me();
                    closes_let = true;
                }
                State::EmitLetTyped { index } => {
                    self.push_code(Opcode::LET_TYPED.into(), index);
                    self.clear_pop_to_me();
                    closes_let = true;
                }
                State::EmitLetArrayDestruct { index, count, ids_start, defaults_start } => {
                    if self.code_len() > defaults_start {
                        self.emit_let_array_destruct(tokenizer, index, count, ids_start, defaults_start);
                        self.clear_pop_to_me();
                    } else {
                        self.abandon_pattern(ids_start);
                    }
                    closes_let = true;
                }
                State::EmitLetObjectDestruct { index, count, ids_start, defaults_start } => {
                    if self.code_len() > defaults_start {
                        self.emit_let_object_destruct(tokenizer, index, count, ids_start, defaults_start);
                        self.clear_pop_to_me();
                    } else {
                        self.abandon_pattern(ids_start);
                    }
                    closes_let = true;
                }
                State::LetArrayDestruct { ids_start, .. }
                | State::LetArrayDestructEl { ids_start, .. }
                | State::LetArrayDestructDefault { ids_start, .. }
                | State::LetArrayDestructRhs { ids_start, .. }
                | State::LetObjectDestruct { ids_start, .. }
                | State::LetObjectDestructEl { ids_start, .. }
                | State::LetObjectDestructDefault { ids_start, .. }
                | State::LetObjectDestructRhs { ids_start, .. }
                | State::LetArrayDestructNestedArray { outer_ids_start: ids_start, .. }
                | State::LetArrayDestructNestedArrayEl { outer_ids_start: ids_start, .. }
                | State::LetArrayDestructNestedObject { outer_ids_start: ids_start, .. }
                | State::LetArrayDestructNestedObjectEl { outer_ids_start: ids_start, .. } => {
                    self.abandon_pattern(ids_start);
                    closes_let = true;
                }
                // A required operand the text never reached: the live arm leaves a nil when
                // its closer arrives instead, so every parent closes as it does with one.
                State::BeginExpr { required: true } => self.push_code_none(NIL),
                _ => {
                    // Other states (EndExpr, BeginStmt, etc.) - just drop them
                }
            }
            // A let closed here ends its statement unless code closes after it first: that
            // code took the let as an operand, and the statement's value is its own, as the
            // live EndStmt (which looks only at the last opcode) gives with the closers.
            if closes_let {
                let_closed = true;
            } else if self.code_len() != code_before {
                let_closed = false;
            }
        }
    }

    /// Keep admission work, logging state and diagnostic storage on the live parser.
    /// The checkpoint restores the append-only diagnostic lists by length.
    fn carry_forward(&mut self, from: &mut Self) {
        self.admission = from.admission.take();
        self.admission_error = from.admission_error.take();
        self.emit_errors = from.emit_errors;
        self.parse_errors = std::mem::take(&mut from.parse_errors);
        self.diagnostics = std::mem::take(&mut from.diagnostics);
        self.parse_warnings = std::mem::take(&mut from.parse_warnings);
        self.warnings = std::mem::take(&mut from.warnings);
        self.logged_ahead = std::mem::take(&mut from.logged_ahead);
    }

    /// Move the output buffers and the live history to the parser that will keep them.
    /// Only the output above the floor needs a second copy.
    fn take_checkpoint_storage(&mut self, from: &mut Self) {
        self.opcodes = std::mem::take(&mut from.opcodes);
        self.source_map = std::mem::take(&mut from.source_map);
        self.slot_frames = std::mem::take(&mut from.slot_frames);
        self.const_scalars = std::mem::take(&mut from.const_scalars);
        self.carry_forward(from);
    }

    /// Snapshot the parser before it runs ahead of the last settled token.
    pub fn save_checkpoint(&mut self) -> ParserCheckpoint {
        let mut storage = Self::vacant();
        storage.take_checkpoint_storage(self);
        let rest = Box::new(self.clone());
        self.take_checkpoint_storage(&mut storage);
        let floor = self.stable;
        ParserCheckpoint {
            floor,
            code: self.opcodes[floor.0 as usize..].to_vec(),
            map: self.source_map[floor.0 as usize..].to_vec(),
            frames: self.slot_frames[floor.1 as usize..].to_vec(),
            consts: self.const_scalars[floor.2 as usize..].to_vec(),
            parse_errors_len: self.parse_errors.len(),
            diagnostics_len: self.diagnostics.len(),
            diagnostics_truncated: self.diagnostics_truncated,
            parse_warnings_len: self.parse_warnings.len(),
            warnings_len: self.warnings.len(),
            rest: Some(rest),
        }
    }

    /// Recover the saved parser and replace the mutable tails of its output.
    #[relax_api(run)]
    pub fn restore_checkpoint(&mut self, cp: ParserCheckpoint) {
        let Some(mut saved) = cp.rest else { return };
        self.opcodes.truncate(cp.floor.0 as usize);
        self.opcodes.extend(cp.code);
        self.source_map.truncate(cp.floor.0 as usize);
        self.source_map.extend(cp.map);
        self.slot_frames.truncate(cp.floor.1 as usize);
        self.slot_frames.extend(cp.frames);
        self.const_scalars.truncate(cp.floor.2 as usize);
        self.const_scalars.extend(cp.consts);
        self.parse_errors.truncate(cp.parse_errors_len);
        self.parse_warnings.truncate(cp.parse_warnings_len);
        self.logged_ahead.clear();
        self.logged_ahead.extend(self.diagnostics.drain(cp.diagnostics_len..));
        self.logged_ahead.extend(self.warnings.drain(cp.warnings_len..));
        saved.take_checkpoint_storage(self);
        saved.diagnostics_truncated = cp.diagnostics_truncated;
        *self = *saved;
    }

    fn streaming_checkpoint(&mut self, tokenizer: &ScriptTokenizer) -> Option<ParserCheckpoint> {
        if self.admission.is_some() {
            // The last transition may have grown the state stack. Check before
            // cloning it and the open function contexts for provisional input.
            if self.admission_error.is_some() || !self.admit_transition(tokenizer)
                || !self.charge_work(tokenizer, self.index as usize)
            {
                return None;
            }
        }
        Some(self.save_checkpoint())
    }

    /// Save the parser before the last complete token, then parse the tail and
    /// close open states so the source received so far can run.
    ///
    /// `unfinished_string`: if the tokenizer's last token is `StringUnfinished`,
    /// pass the interned value here so the parser emits the real partial string
    /// into opcodes (for incremental UI rendering). The tokenizer token is NOT
    /// modified, preserving its state machine for the next `tokenize()` call.
    #[relax_api(run)]
    pub fn parse_streaming(
        &mut self,
        tokenizer: &ScriptTokenizer,
        file: &str,
        offsets: (usize, usize),
        values: &[ScriptValue],
        unfinished_string: Option<ScriptValue>,
        provisional_last: bool,
    ) -> ParserCheckpoint {
        self.file = file.to_string();
        self.line_offset = offsets.0;
        self.col_offset = offsets.1;
        let mut steps_zero = 0;
        let tokens = &tokenizer.tokens;
        let complete = tokens.len().saturating_sub(usize::from(provisional_last));
        let run_ahead_from = complete.saturating_sub(1);
        let mut checkpoint = None;
        while let Some(token) = tokens.get(self.index as usize) {
            if self.state.is_empty() {
                if !self.recover_at_root(tokenizer) { break; }
                steps_zero = 0;
                continue;
            }
            if checkpoint.is_none() {
                if matches!(self.state.as_slice(), [State::BeginStmt { .. }])
                    && self.slot_ctxs.is_empty() && self.pattern_frames.is_empty()
                    && self.destruct_defaults.is_empty() && self.nested_patterns.is_empty()
                {
                    self.stable = (
                        self.code_len().saturating_sub(1),
                        self.slot_frames.len() as u32,
                        self.const_scalars.len() as u32,
                    );
                }
                if self.index as usize >= run_ahead_from || matches!(token.token, ScriptToken::StringUnfinished) {
                    checkpoint = self.streaming_checkpoint(tokenizer);
                    if checkpoint.is_none() { break; }
                }
            }
            let tok = match (token.token, unfinished_string) {
                (ScriptToken::StringUnfinished, Some(value)) => ScriptToken::String(value),
                (tok, _) => tok,
            };
            let step = self.parse_step(tokenizer, tok, values, checkpoint.is_none().then_some(complete));
            steps_zero = if step == 0 { steps_zero + 1 } else { 0 };
            if steps_zero > 1000 {
                error!(self, tokenizer, "Parser stuck on token {:?}", tok);
                break;
            }
            self.index += step;
        }
        if let Some(checkpoint) = checkpoint {
            self.auto_close(tokenizer, tokens.len().saturating_sub(1) as u32);
            return checkpoint;
        }
        debug_assert!(!self.state.is_empty() || self.admission_error.is_some());
        self.finish_patterns();
        ParserCheckpoint::default()
    }

    /// Close the live parser for execution, after its checkpoint has been saved.
    fn auto_close(&mut self, tokenizer: &ScriptTokenizer, max_token_index: u32) {
        // Use the last consumed token index for synthetic auto-close source map entries,
        // same as the regular parse() method. Clamp to max_token_index for safety.
        let last_index = self.index.saturating_sub(1).min(max_token_index);
        self.close_open_states(tokenizer, last_index, TextEnd::MoreMayCome);
        self.finish_patterns();

        if self.has_pop_to_me() {
            self.clear_pop_to_me();
            self.push_code(Opcode::RETURN.into(), last_index);
        } else if self.opcodes.len() > 0 {
            let needs_nil_return = if let Some(code) = self.code_last() {
                if let Some((opcode, _)) = code.as_opcode() {
                    opcode != Opcode::RETURN
                } else {
                    true
                }
            } else {
                true
            };
            if needs_nil_return {
                self.push_code(
                    ScriptValue::from_opcode_args(Opcode::RETURN, OpcodeArgs::NIL),
                    last_index,
                );
            }
        }
    }

    pub fn dump_opcodes(&self) {
        println!("=== OPCODES ({} total) ===", self.opcodes.len());
        for (i, op) in self.opcodes.iter().enumerate() {
            println!("{:3}: {:?}", i, op);
        }
        println!("=== END OPCODES ===");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_source(source: &str) -> ScriptParser {
        let mut heap = crate::heap::ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize(source, &mut heap);
        // Octoscript's compatibility preflight appends this terminal marker.
        tokenizer.tokenize("\n;", &mut heap);
        let mut parser = ScriptParser::default();
        parser.parse(&tokenizer, "parser_test.octoscript", (0, 0), &[]);
        parser
    }

    #[test]
    fn a_source_appended_in_pieces_parses_like_the_whole() {
        use crate::{ScriptMod, ScriptVm, ScriptVmBase, ScriptVmHost};

        #[derive(Debug, PartialEq)]
        struct Saved {
            index: u32,
            state: Vec<State>,
            had_error: bool,
            floor: (u32, u32, u32),
            code: Vec<ScriptValue>,
            map: Vec<Option<u32>>,
            frames: Vec<SlotFrame>,
            consts: Vec<ConstScalar>,
        }

        #[derive(Debug, PartialEq)]
        struct Outcome {
            code: Vec<ScriptValue>,
            frames: Vec<SlotFrame>,
            consts: Vec<ConstScalar>,
            had_error: bool,
            parse_errors: Vec<String>,
            diagnostics: Vec<ScriptParserDiagnostic>,
            diagnostics_truncated: bool,
            parse_warnings: Vec<String>,
            warnings: Vec<ScriptParserDiagnostic>,
            result: (ScriptValue, String),
            errors: Vec<String>,
            checkpoint: Saved,
        }

        // Parse both ways with the normal streaming tokenizer. Only the finished
        // stream runs, once, with the same initial scope and module objects.
        fn run(source: &str, split: Option<usize>) -> Outcome {
            let mut host = ScriptVmHost::new((), ());
            let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
            let body_id = vm.add_script_mod(ScriptMod::new("", "split", "split.splash", 0, 0, "", &[]));
            let mut parser = ScriptParser::default();
            parser.set_emit_errors(false);
            let mut tokenizer = ScriptTokenizer::default();
            let mut append = |parser: &mut ScriptParser, text: &str| {
                if !text.is_empty() {
                    tokenizer.tokenize(text, &mut vm.bx.heap);
                }
                let unfinished = tokenizer.intern_unfinished_string(&mut vm.bx.heap);
                let provisional = tokenizer.push_pending_token(&mut vm.bx.heap);
                parser.parse_streaming(&tokenizer, "split.splash", (0, 0), &[], unfinished, provisional)
            };
            let cp = if let Some(at) = split {
                let cp = append(&mut parser, &source[..at]);
                parser.restore_checkpoint(cp);
                append(&mut parser, &source[at..])
            } else {
                append(&mut parser, source)
            };
            let saved = cp.rest.expect("checkpoint for a nonempty source");
            let checkpoint = Saved {
                index: saved.index, state: saved.state, had_error: saved.had_error,
                floor: cp.floor, code: cp.code, map: cp.map, frames: cp.frames, consts: cp.consts,
            };
            let code = parser.opcodes.clone();
            let frames = parser.slot_frames.clone();
            let consts = parser.const_scalars.clone();
            let had_error = parser.had_error;
            {
                let mut bodies = vm.bx.code.bodies.borrow_mut();
                bodies[body_id as usize].tokenizer = tokenizer;
                bodies[body_id as usize].parser = parser;
            }
            vm.capture_errors();
            let result = vm.run_root(body_id);
            let mut text = String::new();
            let value = if result.is_object() || result.is_array() || result.as_string().is_some() {
                // Heap generations identify the owning VM. Read its value there.
                vm.heap().to_debug_string(result, &mut Vec::new(), &mut text, false, 0);
                NIL
            } else { result };
            let errors = vm.take_errors();
            let bodies = vm.bx.code.bodies.borrow();
            let parser = &bodies[body_id as usize].parser;
            Outcome {
                code, frames, consts, had_error, result: (value, text), errors, checkpoint,
                parse_errors: parser.parse_errors.clone(), diagnostics: parser.diagnostics.clone(),
                diagnostics_truncated: parser.diagnostics_truncated,
                parse_warnings: parser.parse_warnings.clone(), warnings: parser.warnings.clone(),
            }
        }

        // The first two binding names share a provisional `if`. Only the
        // second source contains a reserved name in the finished program.
        // Split inside the last `and` of a default, and after `let [a, b` of an open pattern.
        // The repeated `catch` is a contextual separator followed by a variable.
        let floor_row = "let x = 1; let y = 2; let [a, b] = [x, y]; ";
        let mut differences = Vec::new();
        for (source, number) in [
            ("let iffy = 7; iffy", Some(7.0)),
            ("let iffy = 7; let if = 8", None),
            ("mod.std.calls = (mod.std.calls ?? 0) + 1; mod.std.calls", Some(1.0)),
            ("let [a] = [7]\na", Some(7.0)),
            ("let [a = 1 b] = []\na", Some(1.0)),
            ("let {k: [x", None),
            ("let {k: {x", None),
            ("fn(){ let s = 7; let [a] = [s]; a }()", None),
            ("fn f(){ let s = 7; let [a] = [s]; a }; f()", Some(7.0)),
            ("fn(){ let s = true; let [x = (s and s and s and s and s and s) and s] = []; x }", None),
            ("let [a, b] = [1, 2]\na + b", Some(3.0)),
            (floor_row, None),
            ("if true { 1 } else { 2 }", Some(1.0)),
            ("true && false || true", None),
            ("[1 -(2)*3]", None),
            ("[1 -2==3]", None),
            ("[1 -x==3]", None),
            ("[1 -2*3==4]", None),
            ("[1 -2*3]", None),
            ("[1 -2 && true]", None),
            ("[1 -2 + 3]", None),
            ("[1 -2", None),
            ("[a -b]", None),
            ("let s = \"abc", None),
            ("{scope := {v: 1}}", None),
            ("{a +: 1}", None),
            ("} 1 2 ", None),
            ("let catch = 1\ntry { 2 } catch e { 3 }", None),
            ("let catch = 1\ntry { 2 } catch { 3 }", None),
            ("let catch = 1\ntry { 2 }\ncatch", None),
            ("try { 2 } catch e { 3 }", None),
            ("let catch = 41\ntry { 2 } catch catch + 1", None),
            ("0x1f", Some(31.0)),
            ("let m = 0xffff_ffff_ffff_ffffu64; let b = 0xffu8; -128i8 == -128", None),
        ] {
            let whole = run(source, None);
            if let Some(n) = number {
                assert_eq!(whole.result.0.as_number(), Some(n), "{source:?}: {whole:?}");
                assert!(!whole.had_error && whole.errors.is_empty(), "{source:?}: {whole:?}");
            }
            if source == "let iffy = 7; let if = 8" || source == "} 1 2 " {
                assert!(whole.had_error && whole.result.0.is_err(), "{source:?}: {whole:?}");
            }
            if matches!(source, "let {k: [x" | "let {k: {x") {
                assert!(whole.had_error && whole.result.0.is_err(), "{source:?}: {whole:?}");
                assert!(whole.diagnostics.iter().any(|d|
                    d.message == "Expected '=' or identifier in object destructuring pattern"),
                    "{source:?}: {:?}", whole.diagnostics);
            }
            if source == floor_row {
                assert!(whole.checkpoint.floor.0 > 0 && whole.checkpoint.code.len() < whole.code.len(),
                    "settled statements stay below the checkpoint floor");
            }
            for split in 0..=source.len() {
                let pieces = run(source, Some(split));
                if pieces != whole {
                    differences.push(format!("{source:?} split at {split}: {pieces:?}\nwhole: {whole:?}"));
                    break;
                }
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }

    #[test]
    fn a_restore_does_not_refund_admission_work() {
        let mut heap = crate::heap::ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize("let a = 7 ", &mut heap);
        let mut parser = ScriptParser::default();
        parser.admission = Some(crate::AdmissionLimits { parse_work: 512, ..crate::AdmissionLimits::UNLIMITED });
        let cp = parser.parse_streaming(&tokenizer, "work.splash", (0, 0), &[], None, false);
        let remaining = parser.admission.unwrap().parse_work;
        assert!(remaining < 512 && parser.admission_error.is_none());
        parser.restore_checkpoint(cp);
        assert_eq!(parser.admission.unwrap().parse_work, remaining, "a restore retains run-ahead charges");
        tokenizer.tokenize("; a ", &mut heap);
        parser.parse_streaming(&tokenizer, "work.splash", (0, 0), &[], None, false);
        assert!(parser.admission.unwrap().parse_work < remaining && parser.admission_error.is_none());
    }

    #[test]
    fn a_stray_closer_is_reported_and_the_rest_is_parsed() {
        use crate::{ScriptMod, ScriptObject, ScriptVm, ScriptVmBase, ScriptVmHost};

        fn eval(vm: &mut ScriptVm, name: &str, source: &str, streaming: bool) -> (ScriptValue, u16) {
            let value = if streaming {
                let module = ScriptMod::new("", name, name, 0, 0, "", &[]);
                vm.eval_with_append_source(module, source, ScriptObject::ZERO)
            } else {
                vm.eval(ScriptMod::new("", name, name, 0, 0, source, &[]))
            };
            (value, vm.body_by_module_path(name).unwrap())
        }

        let mut host = ScriptVmHost::new((), ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        let mut failures = Vec::new();
        for (row, (source, corrected, closer, column)) in [
            ("} 1 2", "1 2", '}', 0),
            ("let a = 1 } a", "let a = 1; a", '}', 10),
            ("1 ) 2", "1 2", ')', 2),
            ("1 ] 2", "1 2", ']', 2),
        ].into_iter().enumerate() {
            for streaming in [false, true] {
                let (good, control) = eval(&mut vm, &format!("control_{row}_{streaming}"), corrected, streaming);
                if corrected == "let a = 1; a" {
                    assert_eq!(good.as_number(), Some(1.0), "the corrected binding must run");
                }
                let (value, body) = eval(&mut vm, &format!("closer_{row}_{streaming}"), source, streaming);
                let bodies = vm.bx.code.bodies.borrow();
                let control = &bodies[control as usize].parser;
                let parser = &bodies[body as usize].parser;
                assert!(!control.had_error, "{corrected}: {:?}", control.diagnostics());
                let diagnostic = ScriptParserDiagnostic { line: 0, column, message: format!("Unexpected `{closer}`") };
                let rejected = ScriptValue::script_err_unexpected(ScriptIp { body, index: 0 });
                if parser.diagnostics() != [diagnostic] || parser.opcodes != control.opcodes || value != rejected {
                    failures.push(format!("{source:?}, streaming={streaming}: diagnostics={:?}, code={:?}, expected={:?}, result={value:?}",
                        parser.diagnostics(), parser.opcodes, control.opcodes));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn streaming_and_ordinary_parses_end_alike() {
        fn parse_at_eof(heap: &mut crate::heap::ScriptHeap, source: &str, streaming: bool) -> ScriptParser {
            let mut tokenizer = ScriptTokenizer::default();
            tokenizer.tokenize(source, heap);
            let mut parser = ScriptParser::default();
            if streaming {
                let unfinished = tokenizer.intern_unfinished_string(heap);
                let provisional = tokenizer.push_pending_token(heap);
                parser.parse_streaming(&tokenizer, "end.splash", (0, 0), &[], unfinished, provisional);
            } else {
                tokenizer.finish(heap);
                parser.parse(&tokenizer, "end.splash", (0, 0), &[]);
            }
            // A whole text that ends inside a string is an error; the run-ahead still shows the partial text.
            let unfinished = !streaming && source == "let s = \"partial";
            assert_eq!(parser.had_error, unfinished, "{source:?}, streaming={streaming}: {:?}", parser.diagnostics());
            parser
        }

        let mut heap = crate::heap::ScriptHeap::default();
        let source = "let s = \"partial";
        let ordinary = parse_at_eof(&mut heap, source, false).opcodes;
        let streamed = parse_at_eof(&mut heap, source, true).opcodes;
        let partial = heap.new_string_from_str("partial");
        assert!(ordinary.iter().zip(&streamed).any(|(&a, &b)| a == ScriptValue::EMPTY_STRING && b == partial),
            "an unfinished string shows its text while streaming: {ordinary:?}, {streamed:?}");

        for source in [
            "a.b = v",
            "a[i] = v",
            "f()",
            "true && false",
            "if c { 1 }",
            "let f = || 7",
            "let f = fn(){ 7",
            "let xs = for i in 0..3 { i }",
            "use mod.std.*",
            "let [a] = [7]",
            "let {a} = {a: 7}",
            "let [a = 1] = []",
            "let [[x]] = [[1]]",
        ] {
            let ordinary = parse_at_eof(&mut heap, source, false).opcodes;
            let streamed = parse_at_eof(&mut heap, source, true).opcodes;
            assert_eq!(streamed, ordinary, "code at EOF for {source:?}");
        }

        let mut failures = Vec::new();
        for streaming in [false, true] {
            let eof = parse_at_eof(&mut heap, "let f = fn(){ let x = 1; x", streaming);
            let braced = parse_at_eof(&mut heap, "let f = fn(){ let x = 1; x }", streaming);
            if eof.opcodes != braced.opcodes {
                failures.push(format!("streaming={streaming}, code: EOF {:?}, braced {:?}", eof.opcodes, braced.opcodes));
            }
            if eof.slot_frames() != braced.slot_frames() {
                failures.push(format!("streaming={streaming}, slot frames: EOF {:?}, braced {:?}",
                    eof.slot_frames(), braced.slot_frames()));
            }
            let frame_size = eof.opcodes.iter().filter_map(|op| op.as_opcode())
                .find(|(op, _)| *op == Opcode::SLOTS_FRAME).map(|(_, args)| args.to_u32());
            if frame_size != Some(1) {
                failures.push(format!("streaming={streaming}, expected SLOTS_FRAME(1) for x, got {frame_size:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn a_destructuring_let_leaves_no_state_behind() {
        fn states(source: &str) -> Vec<State> {
            let mut heap = crate::heap::ScriptHeap::default();
            let mut tokenizer = ScriptTokenizer::default();
            tokenizer.tokenize(&format!("{source}\n; z "), &mut heap);
            let mut parser = ScriptParser::default();
            let cp = parser.parse_streaming(&tokenizer, "bindings.splash", (0, 0), &[], None, false);
            assert!(!parser.had_error, "{:?}", parser.diagnostics());
            cp.saved_states().to_vec()
        }

        let plain = "let a = 1;";
        let pattern = "let [a] = [1];";
        let mut differences = Vec::new();
        for (case, plain, pattern) in [
            ("one", plain.to_owned(), pattern.to_owned()),
            ("one hundred", plain.repeat(100), pattern.repeat(100)),
            ("inside fn", "let w = fn(){ let a = 1; let b = 2;".to_owned(),
                "let w = fn(){ let [a] = [1]; let [b] = [2];".to_owned()),
        ] {
            let (plain, pattern) = (states(&plain), states(&pattern));
            if plain != pattern {
                differences.push((case, plain.len(), pattern.len()));
            }
        }
        assert!(differences.is_empty(), "state stacks differ (case, plain depth, destructuring depth): {differences:?}");
    }

    #[test]
    fn the_default_inputs_parse_or_error() {
        for source in [
            "fn{let{d=\"\"[fn()0]",
            "fn(){let\0std=0let[e=0(std}",
            "fn{let[e=[]=let\0l=]]",
            "fn{let\0std=0let[e=std=)",
            "fn{let{e={\"\"fn()0{}}}let\0a=}",
            "fn{let[b=fn()}",
            "\0var\0s=0let[i=0(s",
            "\0let{t=var\0a=",
        ] {
            let _ = parse_warnings(source);
        }
    }

    #[test]
    fn an_abandoned_pattern_releases_its_defaults_and_nested_entries() {
        let source = "let w = fn(){ let bad = fn(){ let [old = 9, [stale]];\n\
            let next = fn(){ let [[good], fallback = 4] = [[3]]; good + fallback }; next() }; bad() }\nw()";
        let mut heap = crate::heap::ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize(source, &mut heap);
        tokenizer.finish(&mut heap);
        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        let mut opens = Vec::new();
        while let (Some(token), Some(state)) = (tokenizer.tokens.get(parser.index as usize), parser.state.last()) {
            let tok = token.token.clone();
            let opening = matches!(state, State::Let { .. }) && tok.is_open_square();
            let step = parser.parse_step(&tokenizer, tok, &[], None);
            parser.index += step;
            if opening {
                let frame = parser.pattern_frames.last().expect("new pattern frame");
                assert_eq!(frame.defaults_base as usize, parser.destruct_defaults.len());
                assert_eq!(frame.nested_base as usize, parser.nested_patterns.len());
                opens.push(frame.depth);
                if opens.len() == 2 { break; }
            }
        }
        parser.parse(&tokenizer, "pattern_recovery.splash", (0, 0), &[]);
        assert!(parser.diagnostics().iter().any(|d| d.message.contains("Expected '=' after destructuring pattern")));
        let mut defaults = Vec::new();
        let mut bindings = Vec::new();
        for pair in parser.opcodes.windows(2) {
            match pair[1].as_opcode() {
                Some((Opcode::ASSIGN_IFNIL, _)) => defaults.push(pair[0].as_id()),
                Some((Opcode::LET_DESTRUCT_ARRAY_EL, _)) => bindings.push(pair[0].as_id()),
                _ => {}
            }
        }
        assert!(matches!(&opens[..], [old, new] if old < new), "recovery opens a deeper pattern: {opens:?}");
        assert_eq!(defaults, [Some(id!(fallback))], "only the later default is pasted");
        assert_eq!(bindings, [Some(id!(good)), Some(id!(fallback))], "only the later pattern binds");
        assert!(parser.pattern_frames.is_empty() && parser.destruct_defaults.is_empty() && parser.nested_patterns.is_empty());

        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        parser.parse_streaming(&tokenizer, "pattern_recovery.splash", (0, 0), &[], None, false);
        assert!(parser.had_error);
        assert!(parser.pattern_frames.is_empty() && parser.destruct_defaults.is_empty() && parser.nested_patterns.is_empty(),
            "streaming completion releases abandoned patterns too");
    }

    #[test]
    fn a_dynamic_body_keeps_its_placeholder() {
        // slot_frames is private to the crate. Check the table both when
        // only the outer body closes and when the inner function moves.
        for source in [
            "fn(){ fn(){ let q = 1; q } }",
            "fn(){ let [f] = [fn(){ let q = 2; q }]; f() }",
        ] {
            let parser = parse_source(source);
            assert!(!parser.had_error, "{source}: {:?}", parser.parse_errors);
            assert_eq!(parser.opcodes.len(), parser.source_map.len(), "{source}: source map");
            let body = parser.opcodes.iter()
                .position(|v| matches!(v.as_opcode(), Some((Opcode::FN_BODY_DYN, _))))
                .expect("outer function body");
            assert_eq!(parser.opcodes[body + 1], Opcode::NOP.into(), "{source}: outer placeholder");
            let [(key, names, spans, end)] = &parser.slot_frames[..] else {
                panic!("{source}: expected one slotted inner function");
            };
            assert!(matches!(parser.opcodes[*key as usize].as_opcode(), Some((Opcode::SLOTS_FRAME, _))),
                "{source}: frame key must point to SLOTS_FRAME");
            let q = names.iter().position(|name| *name == id!(q)).expect("slot for q");
            let (start, stop) = spans[q];
            assert_eq!(stop, *end, "{source}: q is in scope to the end of the function");
            assert!(matches!(parser.opcodes[(start - 1) as usize].as_opcode(),
                Some((Opcode::LET_SLOT, args)) if args.to_u32() as usize == q),
                "{source}: q's live span starts after its LET_SLOT");
        }

        let opcode_count = |depth: usize| {
            let source = "fn(){".repeat(depth) + &"}".repeat(depth);
            let parser = parse_source(&source);
            assert!(!parser.had_error, "depth {depth}: {:?}", parser.parse_errors);
            parser.opcodes.len()
        };
        let one = opcode_count(1);
        let per_level = opcode_count(2) - one;
        let at_2000 = opcode_count(2000);
        assert_eq!(at_2000, one + 1999 * per_level, "opcode count at 2000 levels");
        assert_eq!(opcode_count(4000), at_2000 + 2000 * per_level, "opcode count at 4000 levels");
    }

    #[test]
    fn streaming_restores_an_unfinished_patterns_entries() {
        let mut heap = crate::heap::ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        let mut parser = ScriptParser::default();
        let prefix = "let [[x], y = 4, ";
        let suffix = "z] = [[3], nil, 8]; x + y + z";
        tokenizer.tokenize(prefix, &mut heap);
        let cp = parser.parse_streaming(&tokenizer, "pattern.splash", (0, 0), &[], None, false);
        assert!(parser.pattern_frames.is_empty() && parser.destruct_defaults.is_empty() && parser.nested_patterns.is_empty());
        parser.restore_checkpoint(cp);
        tokenizer.tokenize(suffix, &mut heap);
        tokenizer.tokenize("\n;", &mut heap);
        parser.parse(&tokenizer, "pattern.splash", (0, 0), &[]);
        let whole = parse_source(&format!("{prefix}{suffix}"));
        assert!(!whole.had_error && !parser.had_error, "{:?}", parser.parse_errors);
        assert_eq!(parser.opcodes, whole.opcodes, "the completed pattern has its default and nested binding");
        assert_eq!(parser.source_map, whole.source_map);
    }

    #[test]
    fn diagnostics_are_structured_and_kept_alongside_parse_errors() {
        let mut heap = crate::heap::ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize("let x = 1\n@(+", &mut heap);
        tokenizer.tokenize("\n;", &mut heap);
        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        parser.parse(&tokenizer, "diag.octoscript", (10, 5), &[]);

        assert!(parser.had_error);
        assert!(!parser.diagnostics_truncated());
        let diagnostic = parser
            .diagnostics()
            .iter()
            .find(|d| d.message.contains("Rust value index 0 is unavailable"))
            .expect("structured diagnostic");
        // Zero-based, offset-adjusted, and without the `(from: ...)` suffix; on the
        // `@` that starts the Rust value token.
        assert_eq!(diagnostic.line, 11);
        assert_eq!(diagnostic.column, 5);
        assert!(!diagnostic.message.contains("(from:"));
        // The formatted sink still carries the same error (one-based).
        assert!(parser
            .parse_errors
            .iter()
            .any(|e| e.starts_with("diag.octoscript:12:6: Rust value index 0 is unavailable")));
        assert_eq!(parser.diagnostics.len(), parser.diagnostics().len());
    }

    #[test]
    fn diagnostics_are_bounded_but_had_error_survives() {
        let mut heap = crate::heap::ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        tokenizer.tokenize(&"let = 1\n".repeat(MAX_PARSER_DIAGNOSTICS * 2), &mut heap);
        tokenizer.tokenize("\n;", &mut heap);
        let mut parser = ScriptParser::default();
        parser.set_emit_errors(false);
        parser.parse(&tokenizer, "bounded.octoscript", (0, 0), &[]);

        assert!(parser.had_error);
        assert_eq!(parser.diagnostics().len(), MAX_PARSER_DIAGNOSTICS);
        assert!(parser.diagnostics_truncated());
        assert!(parser.parse_errors.len() <= 16);
    }

    #[test]
    fn malformed_proto_field_assignment_keeps_opcode_metadata_in_lockstep() {
        // Minimized fuzz input: the `:` rewrite used to insert its second
        // paired opcode into a source-map sidecar that was already too short.
        let source = concat!(
            "H.-",
            "\x17\x17\x17\x17\x0e",
            "\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17",
            "m: ",
            "\x17\x17\x17\x17\x17\x17\x17\x17\x17",
            "return ",
            "\x17\x17\x17\x17\x17\x17\x17\x17\x17\x17",
            "=!"
        );
        let parser = parse_source(source);

        assert!(parser.had_error);
        assert_eq!(parser.opcodes.len(), parser.source_map.len());
        assert!(parser.state.is_empty());
    }

    #[test]
    fn proto_field_assignment_accepts_an_identifier_chain() {
        let parser = parse_source("draw_bg.color: 1");

        assert!(!parser.had_error, "{:?}", parser.parse_errors);
        assert_eq!(parser.opcodes.len(), parser.source_map.len());
    }

    #[test]
    fn partial_field_assignment_stops_at_an_incomplete_opcode_pair() {
        // The reverse-pair FIELD -> PROTO_FIELD walk indexed both elements of
        // a trailing one-opcode chunk and panicked instead of reporting.
        let parser = parse_source("@.b-=");

        assert!(parser.had_error);
        assert_eq!(parser.opcodes.len(), parser.source_map.len());
    }

    #[test]
    fn unavailable_rust_value_is_a_parse_error_not_a_panic() {
        let parser = parse_source("@(+");

        assert!(parser.had_error);
        assert!(parser
            .parse_errors
            .iter()
            .any(|e| e.contains("Rust value index 0 is unavailable")));
    }

    #[test]
    fn a_streaming_checkpoint_sits_before_the_last_complete_token() {
        let mut heap = crate::heap::ScriptHeap::default();
        let mut tokenizer = ScriptTokenizer::default();
        // The trailing space completes the contextual separator.
        tokenizer.tokenize("let catch = 1\ntry { 2 } catch ", &mut heap);
        let mut parser = ScriptParser::default();
        let cp = parser.parse_streaming(&tokenizer, "checkpoint.octoscript", (0, 0), &[], None, false);
        parser.restore_checkpoint(cp);
        assert_eq!(parser.index as usize, tokenizer.tokens.len() - 1);
        assert_eq!(tokenizer.tokens[parser.index as usize].token.identifier(), id!(catch));

        assert!(
            matches!(
                parser.state.last(),
                Some(State::TryErrBlockOrExpr {
                    allow_catch: true,
                    canonical_catch: false,
                    protected_was_block: true,
                    ..
                })
            ),
            "{:?}",
            parser.state.last()
        );
    }

    #[test]
    fn comparisons_bind_tighter_than_equality_and_logical_ops_by_precedence() {
        assert!(State::operator_order(id!(<)) < State::operator_order(id!(==)));
        assert!(State::operator_order(id!(>=)) < State::operator_order(id!(!=)));
        assert!(State::operator_order(id!(==)) < State::operator_order(id!(&&)));
        assert!(State::operator_order(id!(&&)) < State::operator_order(id!(||)));
    }
}

/// What ScriptParser::errors answers.
#[relax_api(plain, run)]
#[repr(C)]
pub struct ParserErrors<'a> {
    pub had_error: bool,
    pub first: &'a str,
    pub has_first: bool,
}

#[relax_api(marked, run)]
impl ScriptParser {
    #[relax_api(run)]
    pub fn errors(&self) -> ParserErrors<'_> {
        let first = self.parse_errors.first().map(String::as_str);
        ParserErrors { had_error: self.had_error, first: first.unwrap_or(""), has_first: first.is_some() }
    }
    #[inline]
    pub fn had_error(&self) -> bool { self.errors().had_error }
    #[inline]
    pub fn first_error(&self) -> Option<&str> { let e = self.errors(); e.has_first.then_some(e.first) }
}
