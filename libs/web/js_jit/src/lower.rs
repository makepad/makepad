//! Baseline RIR. A slot number refers to VM storage, never to an untraced copy
//! of an operand across a call. Slow paths enter with the instruction unexecuted.
use crate::runtime::{self, Helper, JsJitCtx as Ctx};
use crate::verify::{self, Layout};
use makepad_js::bytecode::{FunctionBytecode, Op};
use makepad_js::jit::*;
use makepad_js::{object::JsObject, JsValue};
#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as target;
use relax_backend::rir::*;
use relax_backend::standalone::{self, Passes};
#[cfg(not(target_arch = "aarch64"))]
use relax_backend::x64 as target;
use std::mem::{offset_of, size_of};

struct Builder {
    f: Func,
    bb: u32,
    ctx: VReg,
    stack: VReg,
    blocks: Vec<u32>,
    exit: u32,
}

impl Builder {
    fn emit(&mut self, inst: Inst) {
        let block = &mut self.f.blocks[self.bb as usize];
        block.insts.push(inst);
        block.pos.push(0);
    }
    fn term(&mut self, t: Term) {
        self.f.blocks[self.bb as usize].term = t;
    }
    fn int(&mut self, n: u64) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Iconst(r, n as i64));
        r
    }
    fn load(&mut self, base: VReg, offset: usize, width: u8) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Load(Mem::Int(width, false), r, base, offset as i32));
        r
    }
    fn field(&mut self, offset: usize, width: u8) -> VReg {
        self.load(self.ctx, offset, width)
    }
    fn store(&mut self, base: VReg, offset: usize, width: u8, value: VReg) {
        self.emit(Inst::Store(Mem::Int(width, false), base, offset as i32, value));
    }
    fn local(&mut self, i: usize) -> VReg {
        self.load(self.stack, i * 8, 8)
    }
    fn put(&mut self, i: usize, v: VReg) {
        self.store(self.stack, i * 8, 8, v);
    }
    fn alu(&mut self, op: IOp, ty: IntTy, a: VReg, b: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(op, ty, r, a, b));
        r
    }
    fn imm(&mut self, op: IOp, a: VReg, k: u64) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::IBinI(op, U64, r, a, k as i64));
        r
    }
    fn cmp(&mut self, c: Cond, signed: bool, a: VReg, b: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::ICmp(c, signed, r, a, b));
        r
    }
    fn cmpi(&mut self, c: Cond, a: VReg, k: u64) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::ICmpI(c, false, r, a, k as i64));
        r
    }
    fn conv(&mut self, conv: Conv, cls: Cls, v: VReg) -> VReg {
        let r = self.f.vreg(cls);
        self.emit(Inst::Conv(conv, r, v));
        r
    }
    fn select(&mut self, c: VReg, yes: VReg, no: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Sel(r, c, yes, no));
        r
    }
    fn guard(&mut self, cond: VReg, fail: u32) {
        let ok = self.f.block();
        self.term(Term::Branch(cond, ok, fail));
        self.bb = ok;
    }
    fn jump(&mut self, bb: u32) {
        self.term(Term::Jump(bb));
    }
    fn tag(&mut self, value: VReg) -> VReg {
        self.imm(IOp::And, value, TAG_FULL)
    }
    fn boxed(&mut self, i: VReg) -> VReg {
        let lo = self.conv(Conv::IntToInt(U32), Cls::I, i);
        self.imm(IOp::Or, lo, TAG_INT32)
    }
    fn float(&mut self, v: VReg) -> VReg {
        let int = self.cmpi(Cond::Ge, v, TAG_INT32);
        // RIR integer-to-float converts an already extended machine word.
        let payload = self.conv(Conv::IntToInt(I32), Cls::I, v);
        let converted = self.conv(Conv::IntToF(I64, true), Cls::F64, payload);
        let bits = self.conv(Conv::FToBits(true), Cls::I, converted);
        let bits = self.select(int, bits, v);
        self.conv(Conv::BitsToF(true), Cls::F64, bits)
    }
    fn fcmp(&mut self, c: Cond, a: VReg, b: VReg) -> VReg {
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::FCmp(c, true, r, a, b));
        r
    }
    fn box_float(&mut self, v: VReg) -> VReg {
        let ordered = self.fcmp(Cond::Eq, v, v);
        let bits = self.conv(Conv::FToBits(true), Cls::I, v);
        let nan = self.int(CANON_NAN);
        let canonical = self.select(ordered, bits, nan);
        // JsValue::number packs exact int32 values, preserving the sign of -0.
        let integer = self.conv(Conv::FToInt(true, I32), Cls::I, v);
        let back = self.conv(Conv::IntToF(I32, true), Cls::F64, integer);
        let back = self.conv(Conv::FToBits(true), Cls::I, back);
        let exact = self.cmp(Cond::Eq, false, bits, back);
        let boxed = self.boxed(integer);
        self.select(exact, boxed, canonical)
    }

    fn helper(&mut self, pc: usize, op: Op, kind: Helper) {
        let arg = self.int(pc as u64);
        self.emit(Inst::Call(Callee::Host(kind.sym()), vec![self.ctx, arg], vec![]));
        let status = self.field(offset_of!(Ctx, status), 4);
        let ok = self.cmpi(Cond::Eq, status, runtime::OK as u64);
        self.guard(ok, self.exit);
        // Every successful helper republished the backing allocations.
        self.emit(Inst::Load(Mem::Int(8, false), self.stack, self.ctx, offset_of!(Ctx, stack_ptr) as i32));
        match op {
            Op::Throw | Op::ThrowInvalidLhs | Op::ThrowConstAssign(_) => self.term(Term::Unreachable),
            Op::JumpBack(target) => self.jump(self.blocks[target as usize]),
            _ => {
                let fall = self.blocks[pc + 1];
                if let Some(t) = verify::branch(op) {
                    let actual = self.field(offset_of!(Ctx, pc), 4);
                    let taken = self.cmpi(Cond::Eq, actual, u64::from(t));
                    self.term(Term::Branch(taken, self.blocks[t as usize], fall));
                } else {
                    self.jump(fall);
                }
            }
        }
    }

    fn fuel(&mut self, pc: usize, op: Op, next: u32) {
        let slow = self.f.block();
        let fuel = self.field(offset_of!(Ctx, ops_left), 8);
        let low = self.imm(IOp::And, fuel, POLL_MASK);
        let threshold = self.field(offset_of!(Ctx, threshold), 4);
        let fast = self.cmp(Cond::Gt, false, low, threshold);
        self.guard(fast, slow);
        let new = self.imm(IOp::Sub, fuel, 1);
        self.store(self.ctx, offset_of!(Ctx, ops_left), 8, new);
        self.jump(next);
        self.bb = slow;
        self.helper(pc, op, Helper::Safepoint);
    }

    fn property(&mut self, pc: usize, op: Op, sp: usize, id: u16, object: VReg, dest: usize) {
        let slow = self.f.block();
        let tag = self.tag(object);
        let is_object = self.cmpi(Cond::Eq, tag, TAG_OBJ);
        self.guard(is_object, slow);
        let oid = self.conv(Conv::IntToInt(U32), Cls::I, object);
        let page_index = self.imm(IOp::Shr, oid, u64::from(PAGE_SHIFT));
        let count = self.field(offset_of!(Ctx, obj_pages_len), 8);
        let in_range = self.cmp(Cond::Lt, false, page_index, count);
        self.guard(in_range, slow);
        // An embedder may supply a stale object handle, even for an otherwise live page.
        let word = self.imm(IOp::Shr, oid, 6);
        let words = self.field(offset_of!(Ctx, allocated_len), 8);
        let valid = self.cmp(Cond::Lt, false, word, words);
        self.guard(valid, slow);
        let word_off = self.imm(IOp::Shl, word, 3);
        let bits = self.field(offset_of!(Ctx, allocated), 8);
        let at = self.alu(IOp::Add, U64, bits, word_off);
        let bits = self.load(at, 0, 8);
        let bit = self.imm(IOp::And, oid, 63);
        let shifted = self.alu(IOp::Shr, U64, bits, bit);
        let live = self.imm(IOp::And, shifted, 1);
        self.guard(live, slow);
        let offset = self.imm(IOp::Shl, page_index, 3);
        let pages = self.field(offset_of!(Ctx, obj_pages), 8);
        let at = self.alu(IOp::Add, U64, pages, offset);
        let page = self.load(at, 0, 8);
        let resident = self.cmpi(Cond::Ne, page, 0);
        self.guard(resident, slow);
        let within = self.imm(IOp::And, oid, (1 << PAGE_SHIFT) - 1);
        let object_off = self.imm(IOp::Mul, within, size_of::<Option<JsObject>>() as u64);
        let obj = self.alu(IOp::Add, U64, page, object_off);
        let flags = self.load(obj, SHAPE_FLAGS_OFFSET, 4);
        let shape = self.imm(IOp::And, flags, u64::from(IC_OWN_MASK));
        let cache = self.field(offset_of!(Ctx, ics), 8);
        let ic_off = id as usize * size_of::<JitMonoIc>();
        let expected = self.load(cache, ic_off + offset_of!(JitMonoIc, shape), 4);
        let hit = self.cmp(Cond::Eq, false, shape, expected);
        self.guard(hit, slow);
        let slot = self.load(cache, ic_off + offset_of!(JitMonoIc, slot), 4);
        let write = matches!(op, Op::SetPropIC(_));
        // A bytecode producer can share a site between a read and a write.
        let mode = self.imm(IOp::And, slot, u64::from(IC_WRITE));
        let usable = self.cmpi(Cond::Eq, mode, if write { u64::from(IC_WRITE) } else { 0 });
        self.guard(usable, slow);
        let slot = self.imm(IOp::And, slot, u64::from(!IC_WRITE));
        let off = self.imm(IOp::Shl, slot, 3);
        let at = self.alu(IOp::Add, U64, obj, off);
        let value = if write {
            let v = self.local(sp - 1);
            self.store(at, INLINE_SLOTS_OFFSET, 8, v);
            v
        } else {
            let v = self.load(at, INLINE_SLOTS_OFFSET, 8);
            let present = self.cmpi(Cond::Ne, v, JsValue::HOLE.bits());
            self.guard(present, slow);
            v
        };
        self.put(dest, value);
        self.jump(self.blocks[pc + 1]);
        self.bb = slow;
        self.helper(pc, op, if write { Helper::SetProp } else { Helper::GetProp });
    }

    fn bitwise(&mut self, op: Op, x: VReg, y: VReg) -> VReg {
        use Op::*;
        let alu = match op {
            BitAnd => IOp::And,
            BitOr => IOp::Or,
            BitXor => IOp::Xor,
            Shl => IOp::Shl,
            _ => IOp::Shr,
        };
        let y = if matches!(op, Shl | Shr | UShr) { self.imm(IOp::And, y, 31) } else { y };
        let x = if op == UShr { self.conv(Conv::IntToInt(U32), Cls::I, x) } else { x };
        let z = self.alu(alu, if op == Shr { I32 } else { U32 }, x, y);
        let mut v = self.boxed(z);
        if op == UShr {
            let fits = self.cmpi(Cond::Le, z, i32::MAX as u64);
            let float = self.conv(Conv::IntToF(U32, true), Cls::F64, z);
            let bits = self.conv(Conv::FToBits(true), Cls::I, float);
            v = self.select(fits, v, bits);
        }
        v
    }

    /// ToInt32 truncates toward zero modulo 2^32. In a double with unbiased
    /// exponent e, the integer is significand * 2^(e-52). Outside 0..84
    /// its low word is zero (also covers subnormals, infinities and NaN).
    fn numeric_word(&mut self, bits: VReg) -> VReg {
        let abs = self.imm(IOp::And, bits, i64::MAX as u64);
        let exponent = self.imm(IOp::Shr, abs, 52);
        let fraction = self.imm(IOp::And, abs, (1 << 52) - 1);
        let significand = self.imm(IOp::Or, fraction, 1 << 52);
        let left_count = self.imm(IOp::Sub, exponent, 1075);
        let bias = self.int(1075);
        let right_count = self.alu(IOp::Sub, U64, bias, exponent);
        let left_count = self.imm(IOp::And, left_count, 63);
        let right_count = self.imm(IOp::And, right_count, 63);
        let left = self.alu(IOp::Shl, U64, significand, left_count);
        let right = self.alu(IOp::Shr, U64, significand, right_count);
        let wide = self.cmpi(Cond::Ge, exponent, 1075);
        let magnitude = self.select(wide, left, right);
        let zero = self.int(0);
        let negated = self.alu(IOp::Sub, U64, zero, magnitude);
        let negative = self.cmpi(Cond::Gt, bits, i64::MAX as u64);
        let signed = self.select(negative, negated, magnitude);
        let unbiased = self.imm(IOp::Sub, exponent, 1023);
        let valid = self.cmpi(Cond::Lt, unbiased, 84);
        let word = self.select(valid, signed, zero);
        let tagged = self.cmpi(Cond::Ge, bits, TAG_INT32);
        let word = self.select(tagged, bits, word);
        self.conv(Conv::IntToInt(I32), Cls::I, word)
    }

    fn arithmetic(&mut self, pc: usize, op: Op, sp: usize) {
        use Op::*;
        let slow = self.f.block();
        let floats = self.f.block();
        let next = self.blocks[pc + 1];
        let (base_op, a, b, dest) = match op {
            AddI32(k) | SubI32(k) => (
                if matches!(op, AddI32(_)) { Add } else { Sub },
                self.local(sp - 1),
                self.int(JsValue::from_i32(k).bits()),
                sp - 1,
            ),
            AddLocal(i) | SubLocal(i) => {
                (if matches!(op, AddLocal(_)) { Add } else { Sub }, self.local(sp - 1), self.local(i as usize), sp - 1)
            }
            AddLocalPop(i) => (Add, self.local(sp - 2), self.local(sp - 1), i as usize),
            Inc | Dec | IncLocal(_) | DecLocal(_) => {
                let dest = match op {
                    IncLocal(i) | DecLocal(i) => i as usize,
                    _ => sp - 1,
                };
                (
                    if matches!(op, Inc | IncLocal(_)) { Add } else { Sub },
                    self.local(dest),
                    self.int(JsValue::from_i32(1).bits()),
                    dest,
                )
            }
            Neg => (Sub, self.int(JsValue::from_i32(0).bits()), self.local(sp - 1), sp - 1),
            _ => (op, self.local(sp - 2), self.local(sp - 1), sp - 2),
        };
        let ta = self.tag(a);
        let tb = self.tag(b);
        let ia = self.cmpi(Cond::Eq, ta, TAG_INT32);
        let ib = self.cmpi(Cond::Eq, tb, TAG_INT32);
        let ints = self.alu(IOp::And, U64, ia, ib);
        self.guard(ints, floats);
        let x = self.conv(Conv::IntToInt(I32), Cls::I, a);
        let y = self.conv(Conv::IntToInt(I32), Cls::I, b);
        match base_op {
            Add | Sub | Mul => {
                let alu = match base_op {
                    Add => IOp::Add,
                    Sub => IOp::Sub,
                    _ => IOp::Mul,
                };
                let z = self.alu(alu, I64, x, y);
                let sx = self.conv(Conv::IntToInt(I32), Cls::I, z);
                let fits = self.cmp(Cond::Eq, true, sx, z);
                self.guard(fits, floats);
                if matches!(op, Mul | Neg) {
                    let nz = self.cmpi(Cond::Ne, z, 0);
                    if op == Neg {
                        self.guard(nz, floats);
                    } else {
                        let sign = self.alu(IOp::Or, I64, x, y);
                        let zero = self.int(0);
                        let positive = self.cmp(Cond::Ge, true, sign, zero);
                        let valid = self.alu(IOp::Or, U64, nz, positive);
                        self.guard(valid, floats);
                    }
                }
                let v = self.boxed(z);
                self.put(dest, v);
                self.jump(next);
            }
            Rem => {
                let zero = self.int(0);
                let valid_x = self.cmp(Cond::Ge, true, x, zero);
                let valid_y = self.cmp(Cond::Gt, true, y, zero);
                let valid = self.alu(IOp::And, U64, valid_x, valid_y);
                self.guard(valid, slow);
                let z = self.alu(IOp::Rem, U64, x, y);
                let v = self.boxed(z);
                self.put(dest, v);
                self.jump(next);
            }
            BitAnd | BitOr | BitXor | Shl | Shr | UShr => {
                let v = self.bitwise(op, x, y);
                self.put(dest, v);
                self.jump(next);
            }
            Div => self.jump(floats),
            _ => unreachable!(),
        }
        self.bb = floats;
        if matches!(base_op, Add | Sub | Mul | Div) {
            let na = self.cmpi(Cond::Lt, a, TAG_SPECIAL);
            let nb = self.cmpi(Cond::Lt, b, TAG_SPECIAL);
            let numbers = self.alu(IOp::And, U64, na, nb);
            self.guard(numbers, slow);
            let y = self.float(b);
            let z = self.f.vreg(Cls::F64);
            if op == Neg {
                self.emit(Inst::FUnary(FUn::Neg, true, z, y));
            } else {
                let x = self.float(a);
                let fop = match base_op {
                    Add => FOp::Add,
                    Sub => FOp::Sub,
                    Mul => FOp::Mul,
                    _ => FOp::Div,
                };
                self.emit(Inst::FBin(fop, true, z, x, y));
            }
            let v = self.box_float(z);
            self.put(dest, v);
            self.jump(next);
        } else if matches!(base_op, BitAnd | BitOr | BitXor | Shl | Shr | UShr) {
            let na = self.cmpi(Cond::Lt, a, TAG_SPECIAL);
            let nb = self.cmpi(Cond::Lt, b, TAG_SPECIAL);
            let numbers = self.alu(IOp::And, U64, na, nb);
            self.guard(numbers, slow);
            let x = self.numeric_word(a);
            let y = self.numeric_word(b);
            let v = self.bitwise(op, x, y);
            self.put(dest, v);
            self.jump(next);
        } else {
            self.jump(slow);
        }
        self.bb = slow;
        self.helper(
            pc,
            op,
            if matches!(op, Neg | Inc | Dec | IncLocal(_) | DecLocal(_)) { Helper::Unary } else { Helper::Binary },
        );
    }

    fn comparison(&mut self, pc: usize, op: Op, sp: usize) {
        use Op::*;
        let slow = self.f.block();
        let other = self.f.block();
        let floats = self.f.block();
        let finish = self.f.block();
        let result = self.f.vreg(Cls::I);
        let cond = match op {
            Lt | LtJumpIfFalse(_) => Cond::Lt,
            Le | LeJumpIfFalse(_) => Cond::Le,
            Gt | GtJumpIfFalse(_) => Cond::Gt,
            Ge | GeJumpIfFalse(_) => Cond::Ge,
            Eq | StrictEq | StrictEqJumpIfFalse(_) => Cond::Eq,
            _ => Cond::Ne,
        };
        let a = self.local(sp - 2);
        let b = self.local(sp - 1);
        let ta = self.tag(a);
        let tb = self.tag(b);
        let ia = self.cmpi(Cond::Eq, ta, TAG_INT32);
        let ib = self.cmpi(Cond::Eq, tb, TAG_INT32);
        let ints = self.alu(IOp::And, U64, ia, ib);
        self.guard(ints, floats);
        let x = self.conv(Conv::IntToInt(I32), Cls::I, a);
        let y = self.conv(Conv::IntToInt(I32), Cls::I, b);
        self.emit(Inst::ICmp(cond, true, result, x, y));
        self.jump(finish);
        self.bb = floats;
        let na = self.cmpi(Cond::Lt, a, TAG_SPECIAL);
        let nb = self.cmpi(Cond::Lt, b, TAG_SPECIAL);
        let numbers = self.alu(IOp::And, U64, na, nb);
        self.guard(numbers, other);
        let x = self.float(a);
        let y = self.float(b);
        self.emit(Inst::FCmp(cond, true, result, x, y));
        self.jump(finish);
        self.bb = other;
        if matches!(cond, Cond::Eq | Cond::Ne) {
            let same_tag = self.cmp(Cond::Eq, false, ta, tb);
            self.guard(same_tag, slow);
            let obj = self.cmpi(Cond::Eq, ta, TAG_OBJ);
            let sym = self.cmpi(Cond::Eq, ta, TAG_SYM);
            let special = self.cmpi(Cond::Eq, ta, TAG_SPECIAL);
            let simple = self.alu(IOp::Or, U64, obj, sym);
            let simple = self.alu(IOp::Or, U64, simple, special);
            self.guard(simple, slow);
            if matches!(op, Eq | Neq) {
                // Both nullish specials form one abstract-equality class.
                let a_nullish = self.cmpi(Cond::Le, a, JsValue::NULL.bits());
                let b_nullish = self.cmpi(Cond::Le, b, JsValue::NULL.bits());
                let nullish = self.alu(IOp::And, U64, a_nullish, b_nullish);
                let same = self.cmp(Cond::Eq, false, a, b);
                let equal = self.alu(IOp::Or, U64, same, nullish);
                self.emit(Inst::ICmpI(cond, false, result, equal, 1));
            } else {
                self.emit(Inst::ICmp(cond, false, result, a, b));
            }
            self.jump(finish);
        } else {
            self.jump(slow);
        }
        self.bb = finish;
        let next = self.blocks[pc + 1];
        if let Some(t) = verify::branch(op) {
            self.term(Term::Branch(result, next, self.blocks[t as usize]));
        } else {
            let v = self.imm(IOp::Or, result, JsValue::FALSE.bits());
            self.put(sp - 2, v);
            self.jump(next);
        }
        self.bb = slow;
        self.helper(pc, op, Helper::Binary);
    }

    fn boolean(&mut self, pc: usize, op: Op, sp: usize) {
        let v = self.local(sp - 1);
        let numeric = self.f.block();
        let slow = self.f.block();
        let done = self.f.block();
        let truth = self.f.vreg(Cls::I);
        let tag = self.tag(v);
        let special = self.cmpi(Cond::Eq, tag, TAG_SPECIAL);
        let sym = self.cmpi(Cond::Eq, tag, TAG_SYM);
        let direct = self.alu(IOp::Or, U64, special, sym);
        self.guard(direct, numeric);
        let yes = self.cmpi(Cond::Eq, v, JsValue::TRUE.bits());
        self.emit(Inst::IBin(IOp::Or, U64, truth, yes, sym));
        self.jump(done);
        self.bb = numeric;
        let number = self.cmpi(Cond::Lt, v, TAG_SPECIAL);
        self.guard(number, slow);
        let f = self.float(v);
        let zero = self.f.vreg(Cls::F64);
        self.emit(Inst::Fconst(zero, 0, true));
        let ordered = self.fcmp(Cond::Eq, f, f);
        let nz = self.fcmp(Cond::Ne, f, zero);
        self.emit(Inst::IBin(IOp::And, U64, truth, ordered, nz));
        self.jump(done);
        self.bb = done;
        let next = self.blocks[pc + 1];
        match op {
            Op::JumpIfTrue(t) => self.term(Term::Branch(truth, self.blocks[t as usize], next)),
            Op::JumpIfFalse(t) => self.term(Term::Branch(truth, next, self.blocks[t as usize])),
            _ => {
                let v = self.imm(IOp::Xor, truth, JsValue::TRUE.bits());
                self.put(sp - 1, v);
                self.jump(next);
            }
        }
        self.bb = slow;
        self.helper(pc, op, Helper::Unary);
    }

    fn instruction(&mut self, code: &FunctionBytecode, layout: &Layout, pc: usize) {
        use Op::*;
        let op = code.ops[pc];
        let sp = usize::from(layout.locals) + usize::from(layout.heights[pc]);
        match op {
            PushConst(_) | PushI32(_) | PushUndefined | PushNull | PushTrue | PushFalse | PushHole | PushKey(_) => {
                let v = match op {
                    PushConst(i) => verify::constant(code, i).unwrap(),
                    PushI32(i) => JsValue::from_i32(i),
                    PushNull => JsValue::NULL,
                    PushHole => JsValue::HOLE,
                    PushTrue => JsValue::TRUE,
                    PushFalse => JsValue::FALSE,
                    PushKey(k) => JsValue::private_key(k),
                    _ => JsValue::UNDEFINED,
                };
                let v = self.int(v.bits());
                self.put(sp, v);
            }
            PushThisRaw | PushThis | PushNewTarget | PushClosure => {
                let off = match op {
                    PushNewTarget => offset_of!(Ctx, new_target),
                    PushClosure => offset_of!(Ctx, closure),
                    _ => offset_of!(Ctx, this_val),
                };
                let v = self.field(off, 8);
                if op == PushThis {
                    let fail = self.f.block();
                    let ok = self.f.block();
                    let valid = self.cmpi(Cond::Ne, v, JsValue::HOLE.bits());
                    self.term(Term::Branch(valid, ok, fail));
                    self.bb = fail;
                    self.helper(pc, op, Helper::Cold);
                    self.bb = ok;
                }
                self.put(sp, v);
            }
            Pop | Nop => {}
            Dup => {
                let v = self.local(sp - 1);
                self.put(sp, v);
            }
            Dup2 | Swap => {
                let a = self.local(sp - 2);
                let b = self.local(sp - 1);
                if op == Swap {
                    self.put(sp - 2, b);
                    self.put(sp - 1, a);
                } else {
                    self.put(sp, a);
                    self.put(sp + 1, b);
                }
            }
            GetLocal(i) => {
                let v = self.local(i as usize);
                self.put(sp, v);
            }
            GetLocal2(i, j) => {
                let a = self.local(i as usize);
                let b = self.local(j as usize);
                self.put(sp, a);
                self.put(sp + 1, b);
            }
            SetLocal(i) | SetLocalPop(i) => {
                let v = self.local(sp - 1);
                self.put(i as usize, v);
            }
            Add | Sub | Mul | Div | Rem | BitAnd | BitOr | BitXor | Shl | Shr | UShr | Neg | Inc | Dec
            | AddLocal(_) | SubLocal(_) | AddLocalPop(_) | IncLocal(_) | DecLocal(_) | AddI32(_) | SubI32(_) => {
                return self.arithmetic(pc, op, sp)
            }
            Pos | ToNumeric | BitNot => {
                let slow = self.f.block();
                let a = self.local(sp - 1);
                if op == BitNot {
                    let num = self.cmpi(Cond::Lt, a, TAG_SPECIAL);
                    self.guard(num, slow);
                    let tag = self.tag(a);
                    let is_int = self.cmpi(Cond::Eq, tag, TAG_INT32);
                    let float = self.f.block();
                    self.guard(is_int, float);
                    let n = self.imm(IOp::Xor, a, u32::MAX as u64);
                    self.put(sp - 1, n);
                    self.jump(self.blocks[pc + 1]);
                    self.bb = float;
                    let word = self.numeric_word(a);
                    let n = self.imm(IOp::Xor, word, u32::MAX as u64);
                    let n = self.boxed(n);
                    self.put(sp - 1, n);
                } else {
                    let num = self.cmpi(Cond::Lt, a, TAG_SPECIAL);
                    self.guard(num, slow);
                }
                self.jump(self.blocks[pc + 1]);
                self.bb = slow;
                return self.helper(pc, op, Helper::Unary);
            }
            Eq
            | Neq
            | StrictEq
            | StrictNeq
            | Lt
            | Le
            | Gt
            | Ge
            | LtJumpIfFalse(_)
            | LeJumpIfFalse(_)
            | GtJumpIfFalse(_)
            | GeJumpIfFalse(_)
            | StrictEqJumpIfFalse(_)
            | StrictNeqJumpIfFalse(_) => return self.comparison(pc, op, sp),
            JumpIfTrue(_) | JumpIfFalse(_) | Not => return self.boolean(pc, op, sp),
            JumpIfNullish(t) | JumpIfNotNullish(t) | JumpIfNotUndefined(t) => {
                let v = self.local(sp - 1);
                let pred = if matches!(op, JumpIfNotUndefined(_)) {
                    self.cmpi(Cond::Ne, v, JsValue::UNDEFINED.bits())
                } else {
                    let v = self.imm(IOp::And, v, !1);
                    self.cmpi(if matches!(op, JumpIfNullish(_)) { Cond::Eq } else { Cond::Ne }, v, TAG_SPECIAL)
                };
                return self.term(Term::Branch(pred, self.blocks[t as usize], self.blocks[pc + 1]));
            }
            Jump(t) => return self.jump(self.blocks[t as usize]),
            JumpBack(t) => return self.fuel(pc, op, self.blocks[t as usize]),
            CheckFuel => return self.fuel(pc, op, self.blocks[pc + 1]),
            GetPropIC(i) => {
                let obj = self.local(sp - 1);
                return self.property(pc, op, sp, i, obj, sp - 1);
            }
            GetLocalPropIC(s, i) => {
                let obj = self.local(s as usize);
                return self.property(pc, op, sp, i, obj, sp);
            }
            SetPropIC(i) => {
                let obj = self.local(sp - 2);
                return self.property(pc, op, sp, i, obj, sp - 2);
            }
            Return => {
                let v = self.local(sp - 1);
                self.store(self.ctx, offset_of!(Ctx, result), 8, v);
                let count = self.int((sp - 1) as u64);
                self.store(self.ctx, offset_of!(Ctx, live_slots), 4, count);
                let pc = self.int((pc + 1) as u64);
                self.store(self.ctx, offset_of!(Ctx, pc), 4, pc);
                let status = self.int(runtime::RETURN as u64);
                return self.term(Term::Ret(vec![status]));
            }
            Call(_) | TailCall(_) | Construct(_) => return self.helper(pc, op, Helper::Call),
            Pow => return self.helper(pc, op, Helper::Binary),
            _ => return self.helper(pc, op, Helper::Cold),
        }
        self.jump(self.blocks[pc + 1]);
    }
}

/// Run the standalone Blocks/Quick pipeline into an ordinary byte buffer. The
/// caller checks the mapping size and unwind metadata before making it executable.
pub(crate) fn compile(code: &FunctionBytecode, layout: &Layout) -> Option<Vec<u8>> {
    let opts = crate::options();
    if opts.no_codegen {
        return None;
    }
    let mut f = Func::new("web_js".into(), 0);
    f.keep_frames = true;
    let bb = f.block();
    let ctx = f.vreg(Cls::I);
    let pc_arg = f.vreg(Cls::I);
    f.params.extend([ctx, pc_arg]);
    f.rets.push(Cls::I);
    let stack = f.vreg(Cls::I);
    let exit = f.block();
    let blocks = layout.heights.iter().map(|&h| if h == verify::UNREACHABLE { exit } else { f.block() }).collect();
    let mut b = Builder { f, bb, ctx, stack, blocks, exit };
    b.emit(Inst::Load(Mem::Int(8, false), stack, ctx, offset_of!(Ctx, stack_ptr) as i32));
    for (pc, _) in layout.entries.iter().enumerate().filter(|(pc, e)| **e && layout.heights[*pc] != verify::UNREACHABLE)
    {
        let next = b.f.block();
        let matches = b.cmpi(Cond::Eq, pc_arg, pc as u64);
        b.term(Term::Branch(matches, b.blocks[pc], next));
        b.bb = next;
    }
    let bail = b.int(u64::from(runtime::BAIL));
    b.store(ctx, offset_of!(Ctx, status), 4, bail);
    b.jump(exit);
    b.bb = exit;
    let status = b.field(offset_of!(Ctx, status), 4);
    b.term(Term::Ret(vec![status]));
    for (pc, &h) in layout.heights.iter().enumerate() {
        if h != verify::UNREACHABLE {
            b.bb = b.blocks[pc];
            b.instruction(code, layout, pc);
        }
    }
    b.f.verify().ok()?;
    standalone::optimise(opts, &mut b.f, Passes::Blocks);
    b.f.verify().ok()?;
    let env = target::Env::standalone(false); // Alloc::Quick
    let mut emitted = target::compile(opts, &b.f, &env).ok()?;
    if emitted.relocs.iter().any(|r| runtime::resolve(r.target).is_none()) {
        return None;
    }
    link(&mut emitted.code, 0, &emitted.relocs, &|r| runtime::resolve(r).expect("checked relocation")).ok()?;
    Some(emitted.code)
}
