//! Register bytecode wave 1: the packed `RegOp` encoding round-trips in every
//! format, the verifier accepts well-formed code and rejects each kind of
//! malformed code, the LIFO register allocator keeps locals, scopes,
//! temporaries and call windows apart, and the alias analysis copies an
//! in-place operand exactly when evaluation order could change it.

#![forbid(unsafe_code)]

use makepad_js::ast::{Ast, Expr, ExprId, Stmt};
use makepad_js::atom::{Atom, AtomTable};
use makepad_js::parser::parse_script;
use makepad_js::reg_alloc::{expr_may_mutate_slot, NameRef, RegAlloc, RegAllocError};
use makepad_js::reg_bytecode::{
    bit_imm, decode, disassemble_reg, find_handler, special, throw_error, verify_reg_bytecode, ExceptionHandler,
    Format, Insn, Opcode, RegCode, RegOp, Table, TableLens, VerifyErrorKind, HOT_OPCODES, NO_REG, OPCODE_COUNT,
    OP_WIDE,
};

const SJ_MAX: i32 = (1 << 23) - 1;
const SJ_MIN: i32 = -(1 << 23);

fn roundtrip(insn: Insn) {
    let mut words = Vec::new();
    insn.encode(&mut words);
    assert_eq!(words.len(), insn.words(), "{insn:?}");
    assert_eq!(words.len() == 1, insn.fits_narrow(), "{insn:?}");
    assert_eq!(decode(&words, 0), Ok((insn, words.len())), "{insn:?}");
    let mut wide = Vec::new();
    insn.encode_wide(&mut wide);
    assert_eq!(wide.len(), 3);
    assert_eq!(wide[0].op_u8(), OP_WIDE);
    assert_eq!(decode(&wide, 0), Ok((insn, 3)), "wide {insn:?}");
}

#[test]
fn reg_op_roundtrip_all_formats_and_wide() {
    assert_eq!(std::mem::size_of::<RegOp>(), 4);
    assert_eq!((OPCODE_COUNT, HOT_OPCODES, OP_WIDE), (139, 72, 135));
    for byte in 0..=255u8 {
        match Opcode::from_u8(byte) {
            Some(op) => {
                assert_eq!(op as u8, byte);
                assert_eq!(op.is_hot(), byte < HOT_OPCODES);
                assert_eq!(op.format(), op.shape().format, "{op:?}");
            }
            None => assert!(byte as usize >= OPCODE_COUNT),
        }
    }
    for &op in Opcode::all() {
        if op == Opcode::Wide {
            continue;
        }
        let cases: Vec<Insn> = match op.format() {
            Format::ABC => [(0, 0, 0), (1, 2, 3), (255, 255, 255), (256, 0, 0), (0, 300, 7), (65535, 65535, 65535), (1, 2, 256)]
                .into_iter()
                .map(|(a, b, c)| Insn::abc(op, a, b, c))
                .collect(),
            Format::ABx => [(0, 0), (255, 65535), (256, 1), (0, 65536), (65535, u32::MAX)]
                .into_iter()
                .map(|(a, bx)| Insn::abx(op, a, bx))
                .collect(),
            Format::AsBx => [(0, 0), (255, -32768), (7, 32767), (0, 32768), (0, -32769), (300, i32::MIN), (65535, i32::MAX)]
                .into_iter()
                .map(|(a, sbx)| Insn::asbx(op, a, sbx))
                .collect(),
            Format::SJ => [0, 1, -1, SJ_MAX, SJ_MIN, SJ_MAX + 1, SJ_MIN - 1, i32::MIN, i32::MAX]
                .into_iter()
                .map(|s| Insn::sj(op, s))
                .collect(),
        };
        for insn in cases {
            roundtrip(insn);
        }
    }
    // Field boundaries pick the narrow form exactly as far as it reaches.
    assert!(Insn::asbx(Opcode::JmpFalse, 3, -32768).fits_narrow());
    assert!(!Insn::asbx(Opcode::JmpFalse, 3, -32769).fits_narrow());
    assert!(Insn::sj(Opcode::Jmp, SJ_MIN).fits_narrow());
    assert!(!Insn::sj(Opcode::Jmp, SJ_MAX + 1).fits_narrow());
    assert!(!Insn::abc(Opcode::Add, 0, 0, 256).fits_narrow());
    assert!(!Insn::abx(Opcode::LoadConst, 256, 0).fits_narrow());

    // The one-word constructors and field readers agree, signs included.
    let w = RegOp::abc(Opcode::AddI8, 4, 9, (-128i8) as u8);
    assert_eq!((w.op_u8(), w.a(), w.b(), w.c() as i8), (Opcode::AddI8 as u8, 4, 9, -128));
    let w = RegOp::abx(Opcode::LoadConst, 255, 65535);
    assert_eq!((w.a(), w.bx()), (255, 65535));
    let w = RegOp::asbx(Opcode::JmpFalse, 17, -32768);
    assert_eq!((w.a(), w.sbx()), (17, -32768));
    assert_eq!(RegOp::asbx(Opcode::LoadI16, 0, 32767).sbx(), 32767);
    assert_eq!(RegOp::jump(Opcode::Jmp, SJ_MIN).map(RegOp::sj), Some(SJ_MIN));
    assert_eq!(RegOp::jump(Opcode::JmpBack, SJ_MAX).map(RegOp::sj), Some(SJ_MAX));
    assert_eq!(RegOp::jump(Opcode::Jmp, -1).map(RegOp::sj), Some(-1));
    assert!(RegOp::jump(Opcode::Jmp, SJ_MAX + 1).is_none());
    assert!(RegOp::jump(Opcode::Jmp, SJ_MIN - 1).is_none());
    assert_eq!(decode(&[RegOp::asbx(Opcode::JmpTrue, 2, -7)], 0).map(|(i, _)| i.offset()), Ok(-7));
    for (sub, k) in [(bit_imm::SHL, 14), (bit_imm::USHR, 0), (bit_imm::XOR, 31)] {
        assert_eq!(bit_imm::unpack(bit_imm::pack(sub, k)), (sub, k as i32));
    }
    assert_eq!(bit_imm::pack(bit_imm::XOR, 31), bit_imm::MAX_C);
}

fn tables() -> TableLens {
    TableLens { consts: 2, ic_atoms: 2, cold_atoms: 1, upvalues: 1, children: 1, ..TableLens::default() }
}

fn check(ops: &[RegOp], frame_size: u16, handlers: &[ExceptionHandler]) -> Result<(), (u32, VerifyErrorKind)> {
    let code = RegCode { ops, handlers, frame_size, param_count: 2, tables: tables() };
    verify_reg_bytecode(&code).map_err(|e| (e.pc, e.kind))
}

fn words(insns: &[Insn]) -> Vec<RegOp> {
    let mut out = Vec::new();
    for insn in insns {
        insn.encode(&mut out);
    }
    out
}

fn handler(start_pc: u32, end_pc: u32, handler_pc: u32) -> ExceptionHandler {
    ExceptionHandler { start_pc, end_pc, handler_pc, val_reg: 2, kind_reg: NO_REG }
}

/// A well-formed function: a wide load at pc 5..8 and a handler over 1..5.
fn valid() -> Vec<RegOp> {
    use Opcode::*;
    let mut ops = words(&[
        Insn::asbx(LoadI16, 2, 5),
        Insn::abc(Add, 3, 0, 1),
        Insn::abc(JmpFalseLt, 3, 2, 5),
        Insn::abc(GetMethodIC, 4, 0, 0),
        Insn::abc(Call, 3, 4, 0),
    ]);
    Insn::abx(LoadConst, 2, 1).encode_wide(&mut ops);
    ops.push(RegOp::abc(Ret, 3, 0, 0));
    ops
}

fn rejects(ops: &[RegOp], frame_size: u16, pc: u32, kind: VerifyErrorKind) {
    assert_eq!(check(ops, frame_size, &[]), Err((pc, kind)));
}

#[test]
fn verify_reg_bytecode_accepts_valid_and_rejects_malformed() {
    use Opcode::*;
    use VerifyErrorKind::*;
    let ops = valid();
    let handlers = [handler(1, 5, 8)];
    assert_eq!(check(&ops, 6, &handlers), Ok(()));
    let listing = disassemble_reg(&RegCode { ops: &ops, handlers: &handlers, frame_size: 6, param_count: 2, tables: tables() });
    for line in ["0002  JmpFalseLt r3, r2, -> 0008", "0004  Call r3, r4..r5, #0", "0005  wide LoadConst r2, k1", "0008  Ret r3", "handler [0001, 0005) -> 0008 value r2"] {
        assert!(listing.contains(line), "{line:?} missing from\n{listing}");
    }
    // Other terminators and a loop back-edge to pc 0.
    for last in [Insn::sj(JmpBack, -2), Insn::abc(Throw, 0, 0, 0), Insn::abc(TailCall, 0, 2, 1), Insn::abx(ThrowError, throw_error::CONST_ASSIGN as u16, 0)] {
        assert_eq!(check(&words(&[Insn::abc(Mov, 2, 0, 0), last]), 5, &[]), Ok(()), "{last:?}");
    }
    let mut back = Vec::new();
    Insn::abc(Mov, 2, 0, 0).encode(&mut back);
    Insn::sj(JmpBack, -4).encode_wide(&mut back);
    assert_eq!(check(&back, 3, &[]), Ok(()));

    // Decoding.
    rejects(&[], 4, 0, Empty);
    rejects(&[RegOp(200)], 4, 0, UnknownOpcode(200));
    rejects(&[RegOp(OP_WIDE as u32 | 250 << 8), RegOp(0), RegOp(0)], 4, 0, UnknownOpcode(250));
    rejects(&[RegOp::abc(RetUndef, 0, 0, 0), RegOp(OP_WIDE as u32 | (Mov as u32) << 8), RegOp(0)], 4, 1, TruncatedWide);
    rejects(&[RegOp(OP_WIDE as u32 | (OP_WIDE as u32) << 8), RegOp(0), RegOp(0), RegOp::abc(RetUndef, 0, 0, 0)], 4, 0, NestedWide);
    rejects(&[RegOp(OP_WIDE as u32 | (Mov as u32) << 8 | 1 << 16), RegOp(0), RegOp(0), RegOp::abc(RetUndef, 0, 0, 0)], 4, 0, ReservedBits);
    rejects(&[RegOp(OP_WIDE as u32 | (Add as u32) << 8), RegOp(0), RegOp(1 << 16), RegOp::abc(RetUndef, 0, 0, 0)], 4, 0, ReservedBits);
    rejects(&[RegOp(OP_WIDE as u32 | (Jmp as u32) << 8), RegOp(1), RegOp(0)], 4, 0, ReservedBits);
    rejects(&words(&[Insn::abc(Mov, 0, 1, 1), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, UnusedOperand);
    rejects(&words(&[Insn::abc(RetUndef, 1, 0, 0)]), 4, 0, UnusedOperand);

    // Registers, windows and the frame.
    rejects(&words(&[Insn::abc(Mov, 6, 0, 0), Insn::abc(RetUndef, 0, 0, 0)]), 6, 0, Register { reg: 6, count: 1 });
    rejects(&words(&[Insn::abc(Mov, 2, 0, 0), Insn::abc(Ret, 300, 0, 0)]), 6, 1, Register { reg: 300, count: 1 });
    rejects(&words(&[Insn::abc(Call, 0, 4, 1), Insn::abc(RetUndef, 0, 0, 0)]), 6, 0, Register { reg: 4, count: 3 });
    rejects(&words(&[Insn::abc(Call, 0, 255, 255), Insn::abc(RetUndef, 0, 0, 0)]), 500, 0, Register { reg: 255, count: 257 });
    rejects(&words(&[Insn::abc(NewArray, 0, 3, 4), Insn::abc(RetUndef, 0, 0, 0)]), 6, 0, Register { reg: 3, count: 4 });
    rejects(&words(&[Insn::abc(GetMethodIC, 5, 0, 0), Insn::abc(RetUndef, 0, 0, 0)]), 6, 0, Register { reg: 5, count: 2 });
    rejects(&words(&[Insn::abc(CallSpread, 0, 4, 0), Insn::abc(RetUndef, 0, 0, 0)]), 6, 0, Register { reg: 4, count: 3 });
    rejects(&words(&[Insn::abc(ForInNext, 0, 4, 0), Insn::abc(RetUndef, 0, 0, 0)]), 6, 0, Register { reg: 4, count: 3 });
    assert_eq!(check(&words(&[Insn::abc(Ret, 0, 0, 0)]), 2, &[]), Ok(()));
    assert_eq!(check(&words(&[Insn::abc(Ret, 0, 0, 0)]), 0, &[]), Err((0, FrameBelowParams)));
    let no_params = RegCode { ops: &[RegOp::abc(Ret, 0, 0, 0)], handlers: &[], frame_size: 0, param_count: 0, tables: tables() };
    assert_eq!(verify_reg_bytecode(&no_params).map_err(|e| e.kind), Err(Register { reg: 0, count: 1 }));

    // Table indices and immediates.
    rejects(&words(&[Insn::abx(LoadConst, 0, 2), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Index { table: Table::Const, index: 2 });
    rejects(&words(&[Insn::abc(AddK, 0, 0, 9), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Index { table: Table::Const, index: 9 });
    rejects(&words(&[Insn::abc(GetPropIC, 0, 1, 2), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Index { table: Table::Ic, index: 2 });
    rejects(&words(&[Insn::abx(GetUpval, 0, 1), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Index { table: Table::Upvalue, index: 1 });
    rejects(&words(&[Insn::abx(MakeClosure, 0, 70000), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Index { table: Table::Child, index: 70000 });
    rejects(&words(&[Insn::abx(NewRegExp, 0, 0), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Index { table: Table::RegExp, index: 0 });
    rejects(&words(&[Insn::abc(DynamicOp, 0, 0, 0), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Index { table: Table::DynamicVar, index: 0 });
    rejects(&words(&[Insn::abx(ThrowError, throw_error::CONST_ASSIGN as u16, 1)]), 4, 0, Index { table: Table::ColdAtom, index: 1 });
    rejects(&words(&[Insn::abx(ThrowError, throw_error::INVALID_LHS as u16, 1)]), 4, 0, UnusedOperand);
    rejects(&words(&[Insn::abc(LoadSpecial, 0, special::LAST as u16 + 1, 0), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Immediate { value: 9, max: 8 });
    rejects(&words(&[Insn::abc(BitImm, 0, 1, bit_imm::MAX_C as u16 + 1), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, Immediate { value: 192, max: 191 });
    rejects(&words(&[Insn::abc(AddI8, 300, 1, 256), Insn::abc(RetUndef, 0, 0, 0)]), 400, 0, Immediate { value: 256, max: 255 });

    // Control flow.
    rejects(&words(&[Insn::abc(Mov, 2, 0, 0)]), 4, 0, FallsOffEnd);
    rejects(&words(&[Insn::abc(Mov, 2, 0, 0), Insn::asbx(JmpFalse, 2, -2)]), 4, 1, FallsOffEnd);
    rejects(&words(&[Insn::sj(Jmp, 100)]), 4, 0, BranchOutOfRange { target: 101 });
    rejects(&words(&[Insn::sj(Jmp, -5)]), 4, 0, BranchOutOfRange { target: -4 });
    rejects(&words(&[Insn::abc(IncJmpBackLt, 2, 3, 5), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, BranchOutOfRange { target: -4 });
    rejects(&words(&[Insn::abc(JmpFalseGe, 2, 3, 1), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, BranchOutOfRange { target: 2 });
    // pc 0 jumps to pc 2, the first operand word of the wide load at pc 1.
    let mut into_wide = words(&[Insn::sj(Jmp, 1)]);
    Insn::abx(LoadConst, 2, 0).encode_wide(&mut into_wide);
    into_wide.push(RegOp::abc(RetUndef, 0, 0, 0));
    assert_eq!(check(&into_wide, 4, &[]), Err((0, BranchIntoInstruction { target: 2 })));
    rejects(&words(&[Insn::abc(ForInNext, 0, 1, 9), Insn::abc(RetUndef, 0, 0, 0)]), 4, 0, BranchOutOfRange { target: 10 });

    // The exception table.
    let reject_handlers = |list: &[ExceptionHandler], kind: VerifyErrorKind| assert_eq!(check(&ops, 6, list), Err((0, kind)), "{list:?}");
    reject_handlers(&[handler(1, 10, 8)], HandlerRange { index: 0 });
    reject_handlers(&[handler(4, 4, 8)], HandlerRange { index: 0 });
    reject_handlers(&[handler(1, 6, 8)], HandlerRange { index: 0 });
    reject_handlers(&[handler(1, 5, 9)], HandlerTarget { index: 0 });
    reject_handlers(&[handler(1, 5, 7)], HandlerTarget { index: 0 });
    reject_handlers(&[ExceptionHandler { val_reg: 6, ..handler(1, 5, 8) }], HandlerRegister { index: 0, reg: 6 });
    reject_handlers(&[handler(0, 2, 8), ExceptionHandler { kind_reg: 9, ..handler(2, 4, 8) }], HandlerRegister { index: 1, reg: 9 });
    // Outer before inner, and a partial overlap.
    reject_handlers(&[handler(0, 8, 8), handler(1, 4, 8)], HandlerOrder { index: 1 });
    reject_handlers(&[handler(0, 3, 8), handler(2, 5, 8)], HandlerOrder { index: 1 });
    assert_eq!(check(&ops, 6, &[handler(1, 3, 8), handler(3, 4, 8), handler(0, 8, 8), handler(8, 9, 0)]), Ok(()));
}

#[test]
fn exception_handlers_find_the_innermost() {
    let catch = handler(2, 4, 10);
    let finally = ExceptionHandler { kind_reg: 3, ..handler(0, 8, 12) };
    let table = [catch, finally];
    assert_eq!(find_handler(&table, 3, false), Some(catch));
    assert_eq!(find_handler(&table, 3, true), Some(finally));
    assert_eq!(find_handler(&table, 4, false), Some(finally));
    assert_eq!(find_handler(&table, 8, false), None);
    assert!(finally.is_finally() && !catch.is_finally());
}

#[test]
fn reg_alloc_lifo_scopes_windows_and_high_water() {
    let mut r = RegAlloc::new(2);
    assert_eq!((r.top(), r.frame_size(), r.param_count()), (2, 2, 2));
    let x = r.alloc_local().unwrap();
    let y = r.alloc_local().unwrap();
    assert_eq!((x, y), (2, 3));

    // An inner `let x` shadows in a register of its own, freed with its scope.
    let block = r.push_scope();
    let inner_x = r.alloc_local().unwrap();
    assert_eq!(inner_x, 4);
    let t = r.alloc_temp().unwrap();
    assert_eq!(r.alloc_local(), Err(RegAllocError::TempsLive));
    assert_eq!(r.pop_scope(block), Err(RegAllocError::TempsLive));
    r.free_temp(t).unwrap();
    r.pop_scope(block).unwrap();
    assert_eq!((r.top(), r.frame_size()), (4, 6));
    // LIFO reuse: the next local takes the freed register.
    let z = r.alloc_local().unwrap();
    assert_eq!(z, 4);

    // Temporaries free in LIFO order only, never below the locals.
    let a = r.alloc_temp().unwrap();
    let b = r.alloc_temp().unwrap();
    assert_eq!(r.free_temp(a), Err(RegAllocError::NotLifo));
    assert_eq!(r.free_temp(z), Err(RegAllocError::NotLifo));
    r.free_temp(b).unwrap();
    r.free_temp(a).unwrap();
    assert_eq!(r.release_to(z), Err(RegAllocError::NotLifo));

    // A call window `[callee, this, args]` starts at the top of the frame.
    let live = r.alloc_temp().unwrap();
    let base = r.call_window(3).unwrap();
    assert_eq!(base, live + 1);
    assert_eq!(r.top(), base + 5);
    assert_eq!(r.frame_size(), base + 5);
    r.release_to(base).unwrap();
    let elements = r.alloc_window(4).unwrap();
    assert_eq!(elements, base);
    r.release_to(live).unwrap();
    assert_eq!(r.live_temps(), 0);

    // A scope inside an expression (a class body) sits above the live
    // temporary and gives it back on close.
    let held = r.alloc_temp().unwrap();
    let class_scope = r.push_scope();
    let binding = r.alloc_local().unwrap();
    assert!(binding > held);
    let stray = r.push_scope();
    assert_eq!(r.pop_scope(class_scope), Err(RegAllocError::ScopeMismatch));
    r.pop_scope(stray).unwrap();
    r.pop_scope(class_scope).unwrap();
    assert_eq!((r.live_temps(), r.scope_depth()), (1, 0));
    r.free_temp(held).unwrap();

    // Registers past the one-word operand range need `Wide`.
    assert!(!r.uses_wide_regs());
    let many = r.alloc_window(300).unwrap();
    assert!(r.uses_wide_regs());
    assert!(!RegAlloc::is_wide(255) && RegAlloc::is_wide(256));
    r.release_to(many).unwrap();
    assert_eq!(r.alloc_window(u16::MAX), Err(RegAllocError::FrameTooLarge));
    assert_eq!(r.call_window(u16::MAX - 1), Err(RegAllocError::FrameTooLarge));
    assert_eq!(r.top(), many);
}

const LOCALS: [&str; 13] = ["x", "row", "x0", "y", "arr", "i", "xh", "l", "h", "xl", "o", "a", "b"];

/// The expression statement `src`, with fixed locals (`x` in register 0,
/// `row` in 1, ...), an upvalue `up` and a dynamically bound `w`; every
/// other name is global.
struct Probe {
    ast: Ast,
    root: ExprId,
    names: Vec<(Atom, NameRef)>,
}

impl Probe {
    fn new(src: &str) -> Probe {
        let mut atoms = AtomTable::new();
        let (ast, func) = parse_script(src, &mut atoms).unwrap_or_else(|e| panic!("{src}: {e:?}"));
        let (_, body, _) = ast.func(func).parsed();
        let Stmt::Expr(root) = *ast.stmt(body[0]) else { panic!("{src}: not an expression statement") };
        let mut names: Vec<(Atom, NameRef)> = LOCALS.iter().enumerate().map(|(slot, n)| (atoms.intern(n), NameRef::Local(slot as u16))).collect();
        names.push((atoms.intern("up"), NameRef::Upvalue));
        names.push((atoms.intern("w"), NameRef::Dynamic));
        Probe { ast, root, names }
    }

    fn slot(&self, name: &str) -> u16 {
        LOCALS.iter().position(|n| *n == name).expect("local") as u16
    }

    fn mutates(&self, expr: ExprId, slot: &str, captured: bool) -> bool {
        let names = |a: Atom| self.names.iter().find(|(n, _)| *n == a).map_or(NameRef::Global, |(_, r)| *r);
        expr_may_mutate_slot(&self.ast, &names, expr, self.slot(slot), captured, false)
    }

    /// The right operand of the root.
    fn right(&self) -> ExprId {
        match self.ast.expr(self.root) {
            Expr::Binary(_, _, r) | Expr::Assign(_, _, r) | Expr::Logical(_, _, r) => *r,
            other => panic!("no right operand: {other:?}"),
        }
    }
}

/// `x + <right>`: whether reading `x` in place before `<right>` needs a copy.
fn left_x_needs_copy(right: &str, captured: bool) -> bool {
    let p = Probe::new(&format!("x + ({right});"));
    p.mutates(p.right(), "x", captured)
}

#[test]
fn alias_analyzer_eval_order_cases() {
    // Writes to the slot by name, in every assignment form.
    for right in ["x = 2", "x += 1", "x++", "--x", "x ||= 1", "x ??= 1", "[x] = [1]", "({ x } = o)", "({ a: x } = o)", "[a, ...x] = arr", "y = (x = 1)", "a ? b : (x = 1)", "a && (x = 2)", "[1, (x = 2)]", "{ k: (x = 2) }", "o[x = 1]", "f(x = 1)"] {
        assert!(left_x_needs_copy(right, false), "{right}");
    }
    for right in [
        "o?.p?.(x = 2)", "o?.[x = 1]", "new F(x = 1)", "tag`${x = 2}`", "import(x = 'module')",
        "({[x = 1]: y})", "({[x = 2]: y} = o)", "({y = (x = 1)} = o)", "({get y(){return x}})",
    ] {
        assert!(left_x_needs_copy(right, false), "{right}");
    }
    // `x[row] = x0[row] + x[++row]` writes to the element at the old `row`.
    let p = Probe::new("x[row] = x0[row] + x[++row];");
    let rhs = p.right();
    assert!(p.mutates(rhs, "row", false));
    assert!(!p.mutates(rhs, "x", false));
    assert!(!p.mutates(rhs, "x0", false));

    // A closure that captures the slot may run before the read completes;
    // one whose parameter shadows it cannot reach it.
    assert!(left_x_needs_copy("(() => { x = 2; return 1; })()", false));
    assert!(left_x_needs_copy("function () { return x; }", false));
    assert!(!left_x_needs_copy("((x) => x + 1)(2)", false));
    assert!(!left_x_needs_copy("[1].map(v => v * 2)[0]", false));
    // A direct eval can assign any visible local.
    assert!(left_x_needs_copy("eval('x = 2')", false));
    // So can a name a `with` object may bind.
    assert!(left_x_needs_copy("w = 2", false));
    assert!(left_x_needs_copy("w", false));
    // Class bodies run code at definition time.
    assert!(left_x_needs_copy("class { static { x = 2; } }", false));

    // An uncaptured local is out of reach of calls, getters and other writes.
    for right in ["f()", "o.p", "o.p = 1", "arr[i]", "y = 2", "up = 2", "new F()", "-y", "y + 1", "`${y}`", "delete o.p", "g", "typeof x", "a in o"] {
        assert!(!left_x_needs_copy(right, false), "{right}");
    }
    // A captured one can be written by any code that runs: calls, getters,
    // setters, conversions (`valueOf`, `toString`) and global getters.
    for right in ["f()", "o.p", "o.p = 1", "arr[i]", "up = 2", "new F()", "-y", "y * 2", "`${y}`", "delete o.p", "g", "o?.p", "a in o", "y = 2"] {
        assert!(left_x_needs_copy(right, true), "{right}");
    }
    // Pure reads stay in place even then.
    for right in ["1", "'s'", "y", "up", "this", "a === b", "!y", "typeof y", "y ? 1 : 2", "[y, 2]", "a && b", "function () {}"] {
        assert!(!left_x_needs_copy(right, true), "{right}");
    }

    // No false positives on hot arithmetic and element reads.
    let p = Probe::new("xh * l + h * xl;");
    for slot in ["xh", "l", "h", "xl"] {
        assert!(!p.mutates(p.root, slot, false), "{slot}");
        assert!(!p.mutates(p.right(), slot, false), "{slot}");
    }
    let p = Probe::new("arr[i] + arr[i + 1];");
    for slot in ["arr", "i"] {
        assert!(!p.mutates(p.right(), slot, false), "{slot}");
    }
    // A function with a direct eval or `with` always copies.
    let names = |_: Atom| NameRef::Global;
    let p = Probe::new("x + 1;");
    assert!(expr_may_mutate_slot(&p.ast, &names, p.right(), 0, false, true));
    assert!(!expr_may_mutate_slot(&p.ast, &names, p.right(), 0, false, false));
}
