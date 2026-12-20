//! On a taken counted edge, borrow dense arrays and keep numeric
//! registers unboxed until a guard fails or a poll is due.

use super::exec::int_bitwise;
use super::{FunctionBytecode, JsValue, ObjectKind, Upvalue, Vm, SAFEPOINT_POLL_MASK};
use crate::reg_bytecode::{bit_imm, hot_op as op, inc_dec, Opcode as O, RegOp, OP_WIDE};

#[derive(Clone, Copy)]
enum DenseOp {
    Read(u8, u8),
    Load(u8, u8),
    Store(u8, u8),
    Copy(u8, u8),
    Small(u8, u8, u8),
    Const(u8, u8, u8),
    Capture(u8, u8),
    LoadAt(u8, u8, u8),
    StoreAt(u8, u8, u8),
    PreInc(u8, u8),
    PostInc(u8, u8),
    Step(u8, u8, u8),
    Add(u8, u8, u8),
    Sub(u8, u8, u8),
    Mul(u8, u8, u8),
    Div(u8, u8, u8),
    AddK(u8, u8, u8),
    AddSmall(u8, u8, u8),
    And(u8, u8, u8),
    Shl(u8, u8, u8),
    Shr(u8, u8, u8),
    Bits(u8, u8, u8),
    Truncate(u8, u8),
    Jump(u8),
    UnlessLt(u8, u8, u8),
    UnlessGt(u8, u8, u8),
    MulSub(u8, u8, u8, u8, u8),
    IncrementRead(u8, u8, u8),
    IndexedProduct(u8, u8, u8, u8, u8, u8, u8),
    Products(u8, u8, u8, u8, u8, u8, u8),
    MaskShiftAdd(u8, u8, u8, u8, u8, u8, u8),
    ReadAnd(u8, u8, u8, u8),
    ReadShr(u8, u8, u8, u8),
    ShiftSum(u8, u8, u8, u8, u8, u8, u8),
    ReadNextShift(u8, u8, u8, u8, u8),
    WriteNextMasked(u8, u8, u8, u8, u8),
    LoadSum(u8, u8, u8, u8, u8, u8),
    MulAdd(u8, u8, u8, u8, u8),
}

/// The dataflow is fixed at compilation. Receivers, array storage and
/// captured values are resolved again at every entry.
pub(crate) struct DenseLoop {
    end: usize,
    arrays: Box<[u8]>,
    single_output: bool,
    captures: Box<[u16]>,
    words: bool,
    scan: Option<Box<Scan>>,
    inputs: Box<[u8]>,
    outputs: Box<[u8]>,
    ops: Box<[DenseOp]>,
}

impl DenseLoop {
    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + std::mem::size_of_val(&*self.ops) + std::mem::size_of_val(&*self.captures) + self.arrays.len() + self.inputs.len() + self.scan.as_deref().map_or(0, Scan::bytes) + self.outputs.len()
    }

    pub(crate) fn recognize(ops: &[RegOp]) -> Box<[Self]> {
        crate::reg_bytecode::insns(ops).filter_map(|(pc, i)| {
            let distance = match i.op {
                O::IncJmpBackLt | O::IncJmpBackLe => i.c,
                O::DecJmpBackGe0 => i.b,
                _ => return None,
            };
            let end = pc + 1;
            if ops[pc].op_u8() == OP_WIDE { return None; }
            let body = ops.get(end.checked_sub(distance as usize)?..pc)?;
            if !matches!(body.first()?.op_u8(), op::GET_ELEM | op::INC_DEC | op::SET_ELEM) { return None; }
            Self::plan(end, ops[pc], body)
        }).collect()
    }

    fn plan(end: usize, edge: RegOp, body: &[RegOp]) -> Option<Self> {
        let write = body.iter().find(|w| w.op_u8() == op::SET_ELEM);
        let dst = match write {
            Some(w) => w.a(),
            None => body.iter().find(|w| w.op_u8() == op::GET_ELEM)?.b(),
        };
        let mut arrays = vec![dst];
        let mut single_output = write.is_some();
        let mut index = [0; 256];
        let mut array = |r: u8| {
            let at = &mut index[r as usize];
            if r != dst && *at == 0 {
                *at = arrays.len() as u8;
                arrays.push(r);
            }
            *at
        };
        let mut captures = Vec::new();
        let mut words = false;
        let mut ops = Vec::with_capacity(body.len());
        let mut inputs = Vec::new();
        // An operand used before a definition needs a numeric check
        // at entry. Later definitions produce a number or exit first.
        let mut numeric = [false; 256];
        let read = |numeric: &mut [bool; 256], inputs: &mut Vec<u8>, r: u8| {
            if !std::mem::replace(&mut numeric[r as usize], true) { inputs.push(r); }
            r
        };
        let mut merge = 0;
        for (pc, &w) in body.iter().enumerate() {
            let (a, b, c) = (w.a(), w.b(), w.c());
            let mut read = |r| read(&mut numeric, &mut inputs, r);
            // Definitions skipped by a forward jump need their
            // incoming value, just like explicit reads.
            if pc < merge && writes_register(w) { read(a); }
            let op = match w.op_u8() {
                op::JMP | op::JMP_FALSE_LT | op::JMP_FALSE_GT => {
                    let (jump, skip) = match w.op_u8() {
                        op::JMP_FALSE_LT => (DenseOp::UnlessLt(read(a), read(b), c), c),
                        op::JMP_FALSE_GT => (DenseOp::UnlessGt(read(a), read(b), c), c),
                        _ => {
                            let n = u8::try_from(w.sj()).ok()?;
                            (DenseOp::Jump(n), n)
                        }
                    };
                    merge = merge.max(pc + 1 + skip as usize);
                    if merge > body.len() { return None; }
                    ops.push(jump);
                    continue;
                }
                op::GET_ELEM => match array(b) {
                    0 => DenseOp::Load(a, read(c)),
                    1 => DenseOp::Read(a, read(c)),
                    i => DenseOp::LoadAt(a, i, read(c)),
                },
                op::SET_ELEM => {
                    let i = array(a);
                    single_output &= i == 0;
                    ops.push(if i == 0 {
                        DenseOp::Store(read(b), read(c))
                    } else {
                        DenseOp::StoreAt(i, read(b), read(c))
                    });
                    continue;
                }
                op::MOV => DenseOp::Copy(a, read(b)),
                op::LOAD_I16 => DenseOp::Small(a, b, c),
                op::LOAD_CONST => DenseOp::Const(a, b, c),
                op::GET_UPVAL => {
                    let index = captures.iter().position(|&slot| slot == w.bx()).unwrap_or_else(|| {
                        captures.push(w.bx());
                        captures.len() - 1
                    });
                    DenseOp::Capture(a, index as u8)
                }
                op::INC_DEC if c == inc_dec::INC => DenseOp::PreInc(a, read(b)),
                op::INC_DEC if c == inc_dec::POST_INC || c == inc_dec::KEEP_INC => DenseOp::PostInc(a, read(b)),
                op::INC_DEC => DenseOp::Step(a, read(b), c),
                op::ADD => DenseOp::Add(a, read(b), read(c)),
                op::SUB => DenseOp::Sub(a, read(b), read(c)),
                op::MUL => DenseOp::Mul(a, read(b), read(c)),
                op::DIV => DenseOp::Div(a, read(b), read(c)),
                op::ADD_K => DenseOp::AddK(a, read(b), c),
                op::ADD_I8 => DenseOp::AddSmall(a, read(b), c),
                op::BIT_AND_K => {
                    words = true;
                    DenseOp::And(a, read(b), c)
                }
                op::BIT_IMM if bit_imm::unpack(c) == (bit_imm::OR, 0) => DenseOp::Truncate(a, read(b)),
                op::BIT_IMM => {
                    words = true;
                    match bit_imm::unpack(c) {
                        (bit_imm::SHL, k) => DenseOp::Shl(a, read(b), k as u8),
                        (bit_imm::SHR, k) => DenseOp::Shr(a, read(b), k as u8),
                        _ => DenseOp::Bits(a, read(b), c),
                    }
                }
                _ => return None,
            };
            numeric[a as usize] = true;
            ops.push(op);
        }
        read(&mut numeric, &mut inputs, edge.a());
        if edge.op_u8() != op::DEC_JMP_BACK_GE0 { read(&mut numeric, &mut inputs, edge.b()); }
        // Receivers are invariant and never used as numbers.
        if arrays.iter().any(|&r| numeric[r as usize]) {
            return None;
        }
        let scan = if words { None } else { Scan::plan(edge, &ops) };
        // Preserve the original destinations and program counter for every
        // guard. A failure resumes at the first unexecuted instruction.
        use DenseOp::*;
        let (mut i, mut to) = (0, 0);
        let mut until = 0;
        while i < ops.len() {
            if let Jump(n) | UnlessLt(_, _, n) | UnlessGt(_, _, n) = ops[i] {
                until = until.max(i + 1 + n as usize);
            }
            let (fused, count) = match ops[i..] {
                _ if i < until => (ops[i], 1),
                [PreInc(i,j), Read(r,k), ..] if i == j && i == k => (IncrementRead(i,r,1),2),
                [PreInc(i,j), LoadAt(r,a,k), ..] if i == j && i == k => (IncrementRead(i,r,a),2),
                [Mul(t,b,c), Sub(r,u,v), ..] if t == v => (MulSub(t,b,c,r,u),2),
                [Add(i,b,c), Read(t,k), Mul(r,u,v), ..] if i == k && t == v => (IndexedProduct(i,b,c,t,1,r,u),3),
                [Add(i,b,c), LoadAt(t,a,k), Mul(r,u,v), ..] if i == k && t == v => (IndexedProduct(i,b,c,t,a,r,u),3),
                [Mul(p, u, v), Mul(q, w, x), Add(r, a, b), ..] if a == p && b == q => (Products(p, u, v, q, w, x, r), 3),
                [And(p, x, c), Shl(q, a, k), Add(r, u, b), ..] if p == a && q == b => (MaskShiftAdd(p, x, c, q, k, r, u), 3),
                [Read(t, i), And(r, a, c), ..] if t == a => (ReadAnd(t, i, r, c), 2),
                [Read(t, i), Shr(r, a, k), ..] if t == a => (ReadShr(t, i, r, k), 2),
                [Shr(p, x, k), Shr(q, y, j), Add(r, u, v), ..] if p == u && q == v => (ShiftSum(p, x, k, q, y, j, r), 3),
                [PostInc(t, i), Read(q, n), Shr(r, x, k), ..] if t == n && q == x => (ReadNextShift(t, i, q, r, k), 3),
                [PostInc(t, i), And(q, x, c), Store(n, v), ..] if t == n && q == v => (WriteNextMasked(t, i, q, x, c), 3),
                [Load(t, i), Add(r, u, v), Add(s, b, c), ..] if t == v && r == b => (LoadSum(t, i, r, u, s, c), 3),
                [Mul(t, x, y), Add(r, u, v), ..] if t == v => (MulAdd(t, x, y, r, u), 2),
                _ => (ops[i], 1),
            };
            ops[to] = fused;
            to += 1;
            i += count;
        }
        ops.truncate(to);
        let mut written = [false; 256];
        written[edge.a() as usize] = true;
        for &w in body {
            if !writes_register(w) { continue; }
            written[w.a() as usize] = true;
            if w.op_u8() == op::INC_DEC && w.c() & !1 != 0 { written[w.b() as usize] = true; }
        }
        let outputs = written.iter().enumerate().filter_map(|(i,&w)| w.then_some(i as u8)).collect();
        Some(Self { end, arrays: arrays.into_boxed_slice(), single_output, captures: captures.into_boxed_slice(), words, scan, outputs, inputs: inputs.into_boxed_slice(), ops: ops.into_boxed_slice() })
    }
}

fn writes_register(w: RegOp) -> bool {
    !matches!(w.op_u8(), op::SET_ELEM | op::JMP | op::JMP_FALSE_LT | op::JMP_FALSE_GT)
}

#[inline(never)]
pub(super) fn run(vm: &mut Vm, code: &FunctionBytecode, base: u32, start: usize, end: usize, fuel: u64) -> (usize, u64) {
    let Some(plan) = code.dense_loops().iter().find(|p| p.end == end) else { return (start, fuel) };
    let edge = code.ops[end - 1];
    // A captured value cannot change while the body only updates
    // local registers and dense array elements.
    let mut small = [JsValue::UNDEFINED; 4];
    let mut large;
    let values = if plan.captures.len() <= small.len() {
        &mut small[..plan.captures.len()]
    } else {
        large = [JsValue::UNDEFINED; 256];
        &mut large[..plan.captures.len()]
    };
    for (value, &slot) in values.iter_mut().zip(&plan.captures) {
        *value = match vm.heap.upvalue(vm.upvalue_id(slot)) {
            Upvalue::Closed(v) => v,
            Upvalue::Open(at) if at + 1 < base as usize => vm.stack[at],
            _ => return (start, fuel),
        };
    }
    let regs = vm.stack.registers::<false>(base).near;
    let heap = &mut vm.heap;
    let array_id = |v: JsValue| match heap.objects.get(v.as_obj()?.0)?.kind {
        ObjectKind::Array(id) => Some(id.0),
        _ => None,
    };
    let threshold = heap.safepoint_threshold.get();
    macro_rules! execute {
        ($ty:ty, $zero:expr, $budget:ident $(, $fast:ident)?) => {{
            let mut work = [$zero; 256];
            for &r in &plan.inputs {
                let Some(n) = <$ty>::load(regs[1 + r as usize]) else { return (start, fuel); };
                work[r as usize] = n;
            }
            let dst = regs[1 + plan.arrays[0] as usize];
            let Some(id) = array_id(dst) else { return (start, fuel) };
            let exit = if plan.single_output && plan.arrays.len() <= 2
                && matches!(heap.arrays.get_live(id), crate::object_data::ArrayStorage::Owned(_))
            {
                let src = plan.arrays.get(1).map(|&r| regs[1 + r as usize]);
                let (out, input) = if let Some(v) = src.filter(|&v| v != dst) {
                    let Some(other) = array_id(v) else { return (start, fuel) };
                    let Some((w, r)) = heap.arrays.array_pair(id, other) else { return (start, fuel) };
                    (w, Some(&r.elements[..]))
                } else {
                    let Some(w) = heap.arrays.get_mut(id) else { return (start, fuel) };
                    (w, None)
                };
                $(
                    let bound = values.first().copied();
                    let $budget = plan.$fast.as_deref().and_then(|s| s.run(edge, &mut work, out, input, bound, fuel, threshold)).unwrap_or(fuel);
                )?
                dense_body(&plan.ops, start, edge, &mut work, &code.consts, Pair { out, input }, values, $budget, threshold)
            } else {
                let mut ids = [0; 256];
                ids[0] = id;
                for (id, &r) in ids.iter_mut().zip(&plan.arrays).skip(1) {
                    let Some(n) = array_id(regs[1 + r as usize]) else { return (start, fuel) };
                    *id = n;
                }
                dense_body(&plan.ops, start, edge, &mut work, &code.consts, Group { heap, ids: &ids }, values, fuel, threshold)
            };
            // A full iteration defines every destination. Before the first
            // taken edge, restore only the already executed prefix.
            if exit.1 != fuel || exit.0 == end {
                for &r in &plan.outputs { regs[1 + r as usize] = work[r as usize].store(); }
                return exit;
            }
            for w in &code.ops[start..exit.0] {
                if !writes_register(*w) { continue; }
                regs[1 + w.a() as usize] = work[w.a() as usize].store();
                if w.op_u8() == op::INC_DEC && w.c() & !1 != 0 {
                    regs[1 + w.b() as usize] = work[w.b() as usize].store();
                }
            }
            exit
        }};
    }
    if plan.words { execute!(i32, 0i32, fuel) } else { execute!(f64, 0.0f64, budget, scan) }
}

/// The integer specialization has checked every live-in. It leaves the
/// current operation to the interpreter if its result cannot stay an i32.
trait DenseValue: Copy + PartialOrd {
    fn trunc(self) -> i32;
    fn load(v: JsValue) -> Option<Self>;
    fn store(self) -> JsValue;
    fn int(self) -> Option<i32>;
    fn small(i: i32) -> Self;
    fn arithmetic(self, op: O, rhs: Self) -> Option<Self>;
}

impl DenseValue for i32 {
    #[inline] fn trunc(self) -> i32 { self }
    #[inline] fn load(v: JsValue) -> Option<Self> { v.as_int() }
    #[inline] fn store(self) -> JsValue { JsValue::from_i32(self) }
    #[inline] fn int(self) -> Option<i32> { Some(self) }
    #[inline] fn small(i: i32) -> Self { i }
    #[inline(always)]
    fn arithmetic(self, op: O, rhs: Self) -> Option<Self> {
        super::ops::int_result(op, self, rhs)
    }
}

impl DenseValue for f64 {
    #[inline] fn trunc(self) -> i32 { crate::value::f64_to_int32(self) }
    #[inline] fn load(v: JsValue) -> Option<Self> { v.as_number() }
    #[inline] fn store(self) -> JsValue { JsValue::number(self) }
    #[inline] fn int(self) -> Option<i32> { JsValue::exact_int(self) }
    #[inline] fn small(i: i32) -> Self { i as f64 }
    #[inline(always)]
    fn arithmetic(self, op: O, rhs: Self) -> Option<Self> {
        Some(match op { O::Add => self + rhs, O::Sub => self - rhs, O::Mul => self * rhs, _ => self / rhs })
    }
}

trait Rows {
    fn get(&self, array: u8, index: usize) -> Option<JsValue>;
    fn put(&mut self, array: u8, index: usize, value: JsValue) -> bool;
}

struct Pair<'a> {
    out: &'a mut crate::object_data::ArrayData,
    input: Option<&'a [JsValue]>,
}

impl Rows for Pair<'_> {
    #[inline]
    fn get(&self, array: u8, index: usize) -> Option<JsValue> {
        let data = if array == 0 { &self.out.elements[..] } else { self.input.unwrap_or(&self.out.elements) };
        data.get(index).copied()
    }

    #[inline]
    fn put(&mut self, _: u8, index: usize, value: JsValue) -> bool {
        self.out.overwrite(index, value)
    }
}

struct Group<'a> {
    heap: &'a mut super::GcHeap,
    ids: &'a [u32; 256],
}

impl Rows for Group<'_> {
    #[inline]
    fn get(&self, array: u8, index: usize) -> Option<JsValue> {
        self.heap.arrays.get_live(self.ids[array as usize]).elements.get(index).copied()
    }

    #[inline]
    fn put(&mut self, array: u8, index: usize, value: JsValue) -> bool {
        self.heap.arrays.get_live_mut(self.ids[array as usize]).overwrite(index, value)
    }
}

#[inline(never)]
fn dense_body<T: DenseValue>(
    plan: &[DenseOp], start: usize, edge: RegOp, regs: &mut [T; 256], consts: &[JsValue],
    mut arrays: impl Rows, values: &[JsValue], mut fuel: u64, threshold: u32,
) -> (usize, u64) {
    use DenseOp::*;
    let mut pc = start;
    macro_rules! reg {
        ($r:expr) => { regs[$r as usize] };
    }
    macro_rules! need {
        ($e:expr) => {
            match $e { Some(value) => value, None => return (pc, fuel) }
        };
    }
    macro_rules! int {
        ($r:expr) => { need!(reg!($r).int()) };
    }
    macro_rules! load {
        ($a:expr, $idx:expr, $array:expr) => {{
            reg!($a) = need!(T::load(need!(arrays.get($array, int!($idx) as usize))));
        }};
    }
    let (tag, counter, limit) = (edge.op_u8(), edge.a(), edge.b());
    let down = tag == op::DEC_JMP_BACK_GE0;
    loop {
        let mut ops = plan.iter();
        while let Some(&op) = ops.next() {
            match op {
                Truncate(a, b) => reg!(a) = T::small(reg!(b).trunc()),
                Jump(n) => {
                    pc += n as usize;
                    ops = ops.as_slice()[n as usize..].iter();
                }
                UnlessLt(a, b, n) => if !(reg!(a) < reg!(b)) {
                    pc += n as usize;
                    ops = ops.as_slice()[n as usize..].iter();
                }
                UnlessGt(a, b, n) => if !(reg!(a) > reg!(b)) {
                    pc += n as usize;
                    ops = ops.as_slice()[n as usize..].iter();
                }
                Load(a, idx) => load!(a, idx, 0),
                Read(a, idx) => load!(a, idx, 1),
                Store(b, c) => {
                    let value = reg!(c).store();
                    if !arrays.put(0, int!(b) as usize, value) { return (pc, fuel); }
                }
                IncrementRead(i, r, a) => {
                    reg!(i) = need!(reg!(i).arithmetic(O::Add, T::small(1)));
                    pc += 1;
                    load!(r, i, a);
                }
                MulSub(t, b, c, r, u) => {
                    reg!(t) = need!(reg!(b).arithmetic(O::Mul, reg!(c)));
                    pc += 1;
                    reg!(r) = need!(reg!(u).arithmetic(O::Sub, reg!(t)));
                }
                IndexedProduct(i, b, c, t, a, r, u) => {
                    reg!(i) = need!(reg!(b).arithmetic(O::Add, reg!(c)));
                    pc += 1;
                    load!(t, i, a);
                    pc += 1;
                    reg!(r) = need!(reg!(u).arithmetic(O::Mul, reg!(t)));
                }
                Products(p, u, v, q, w, x, r) => {
                    reg!(p) = need!(reg!(u).arithmetic(O::Mul, reg!(v)));
                    pc += 1;
                    reg!(q) = need!(reg!(w).arithmetic(O::Mul, reg!(x)));
                    pc += 1;
                    reg!(r) = need!(reg!(p).arithmetic(O::Add, reg!(q)));
                }
                MaskShiftAdd(p, x, c, q, k, r, u) => {
                    reg!(p) = T::small(int!(x) & need!(consts[c as usize].as_int()));
                    pc += 1;
                    reg!(q) = T::small(int!(p).wrapping_shl(k as u32));
                    pc += 1;
                    reg!(r) = need!(reg!(u).arithmetic(O::Add, reg!(q)));
                }
                ReadAnd(t, i, r, c) => {
                    load!(t, i, 1);
                    pc += 1;
                    reg!(r) = T::small(int!(t) & need!(consts[c as usize].as_int()));
                }
                ReadShr(t, i, r, k) => {
                    load!(t, i, 1);
                    pc += 1;
                    reg!(r) = T::small(int!(t).wrapping_shr(k as u32));
                }
                ShiftSum(p, x, k, q, y, j, r) => {
                    reg!(p) = T::small(int!(x).wrapping_shr(k as u32));
                    pc += 1;
                    reg!(q) = T::small(int!(y).wrapping_shr(j as u32));
                    pc += 1;
                    reg!(r) = need!(reg!(p).arithmetic(O::Add, reg!(q)));
                }
                ReadNextShift(t, i, q, r, k) => {
                    let x = reg!(i);
                    reg!(i) = need!(x.arithmetic(O::Add, T::small(1)));
                    reg!(t) = x;
                    pc += 1;
                    load!(q, t, 1);
                    pc += 1;
                    reg!(r) = T::small(int!(q).wrapping_shr(k as u32));
                }
                WriteNextMasked(t, i, q, x, c) => {
                    let prev = reg!(i);
                    reg!(i) = need!(prev.arithmetic(O::Add, T::small(1)));
                    reg!(t) = prev;
                    pc += 1;
                    reg!(q) = T::small(int!(x) & need!(consts[c as usize].as_int()));
                    pc += 1;
                    if !arrays.put(0, int!(t) as usize, reg!(q).store()) { return (pc, fuel); }
                }
                LoadSum(t, i, r, u, s, c) => {
                    load!(t, i, 0);
                    pc += 1;
                    reg!(r) = need!(reg!(u).arithmetic(O::Add, reg!(t)));
                    pc += 1;
                    reg!(s) = need!(reg!(r).arithmetic(O::Add, reg!(c)));
                }
                MulAdd(t, x, y, r, u) => {
                    reg!(t) = need!(reg!(x).arithmetic(O::Mul, reg!(y)));
                    pc += 1;
                    reg!(r) = need!(reg!(u).arithmetic(O::Add, reg!(t)));
                }
                Copy(a, b) => reg!(a) = reg!(b),
                Small(a, b, c) => reg!(a) = T::small(i16::from_le_bytes([b, c]) as i32),
                Const(a, b, c) => reg!(a) = need!(T::load(consts[u16::from_le_bytes([b, c]) as usize])),
                Capture(a, i) => reg!(a) = need!(T::load(values[i as usize])),
                LoadAt(a, i, idx) => load!(a, idx, i),
                StoreAt(i, b, c) => {
                    if !arrays.put(i, int!(b) as usize, reg!(c).store()) { return (pc, fuel); }
                }
                PreInc(a, b) => reg!(a) = need!(reg!(b).arithmetic(O::Add, T::small(1))),
                PostInc(a, b) => {
                    let x = reg!(b);
                    reg!(b) = need!(x.arithmetic(O::Add, T::small(1)));
                    reg!(a) = x;
                }
                Step(a, b, c) => {
                    let x = reg!(b);
                    let step = if c & 1 == inc_dec::INC { 1 } else { -1 };
                    let next = need!(x.arithmetic(O::Add, T::small(step)));
                    if c & !1 == 0 { reg!(a) = next; } else {
                        reg!(b) = next;
                        reg!(a) = x;
                    }
                }
                Add(a, b, c) => reg!(a) = need!(reg!(b).arithmetic(O::Add, reg!(c))),
                Sub(a, b, c) => reg!(a) = need!(reg!(b).arithmetic(O::Sub, reg!(c))),
                Mul(a, b, c) => reg!(a) = need!(reg!(b).arithmetic(O::Mul, reg!(c))),
                Div(a, b, c) => reg!(a) = need!(reg!(b).arithmetic(O::Div, reg!(c))),
                AddK(a, b, c) => reg!(a) = need!(reg!(b).arithmetic(O::Add, need!(T::load(consts[c as usize])))),
                AddSmall(a, b, c) => reg!(a) = need!(reg!(b).arithmetic(O::Add, T::small(c as i8 as i32))),
                And(a, b, c) => reg!(a) = T::small(int!(b) & need!(consts[c as usize].as_int())),
                Shl(a, b, k) => reg!(a) = T::small(int!(b).wrapping_shl(k as u32)),
                Shr(a, b, k) => reg!(a) = T::small(int!(b).wrapping_shr(k as u32)),
                Bits(a, b, c) => {
                    let (sub, k) = bit_imm::unpack(c);
                    reg!(a) = need!(T::load(int_bitwise(sub, int!(b), k)));
                }
            }
            pc += 1;
        }
        // The entire edge is left to dispatch when a poll is due.
        if (fuel & SAFEPOINT_POLL_MASK) as u32 <= threshold { return (pc, fuel); }
        let next = need!(int!(counter).checked_add(if down { -1 } else { 1 }));
        let rhs = if down { 0 } else if counter == limit { next } else { int!(limit) };
        let taken = match tag {
            op::INC_JMP_BACK_LT => next < rhs,
            op::INC_JMP_BACK_LE => next <= rhs,
            _ => next >= 0,
        };
        reg!(counter) = T::small(next);
        if taken || !down { fuel -= 1; }
        if !taken { return (pc + 1, fuel); }
        pc = start;
    }
}

/// A dense map or scan over unit-stride streams. Numeric input ranges are
/// checked before the first write. Each iteration reads from the current
/// arrays, so overlapping ranges see stores in program order.
struct Scan {
    first: Term,
    steps: Box<[(bool, Term)]>,
    advance: Box<[u8]>,
    dest: (u8, u8),
    value: u8,
}

#[derive(Clone, Copy)]
enum Term {
    Scalar(u8),
    Element { input: bool, index: u8, offset: u8 },
}

impl Scan {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + std::mem::size_of_val(&*self.steps) + self.advance.len()
    }

    fn plan(edge: RegOp, ops: &[DenseOp]) -> Option<Box<Self>> {
        use DenseOp::*;
        let (counter, limit) = (edge.a(), edge.b());
        if edge.op_u8() == op::DEC_JMP_BACK_GE0 || counter == limit { return None; }
        let body = match ops {
            [body @ .., Capture(a, 0)] if *a == limit => body,
            _ => ops,
        };
        let (&Store(dst, value), body) = body.split_last()? else { return None };
        #[derive(Clone, Copy)]
        enum Def { Local, Element(Term), Acc, Index(u8, u8), Used }
        let mut defs = [Def::Local; 256];
        let mut scalar = [false; 256];
        let index = |defs: &[Def; 256], r: u8| match defs[r as usize] {
            Def::Index(i, d) => Some((i, d)),
            Def::Local => Some((r, 0)),
            _ => None,
        };
        let mut advance = vec![counter];
        let mut first = None;
        let mut steps = Vec::new();
        for &instr in body {
            let (dst, def) = match instr {
                Read(a, b) | Load(a, b) => {
                    let (i, offset) = index(&defs, b)?;
                    (a, Def::Element(Term::Element { input: matches!(instr, Read(..)), index: i, offset }))
                }
                PreInc(a, b) | PostInc(a, b) => {
                    if b == counter || b == limit || !matches!(defs[b as usize], Def::Local) { return None; }
                    advance.push(b);
                    if matches!(instr, PreInc(..)) {
                        if a != b { return None; }
                        (b, Def::Index(b, 1))
                    } else {
                        if a == b { return None; }
                        defs[b as usize] = Def::Index(b, 1);
                        (a, Def::Index(b, 0))
                    }
                }
                Add(a, b, c) | Mul(a, b, c) => {
                    let mut operand = |r: u8| match defs[r as usize] {
                        Def::Local => {
                            scalar[r as usize] = true;
                            Some(Some(Term::Scalar(r)))
                        }
                        Def::Element(t) => {
                            defs[r as usize] = Def::Used;
                            Some(Some(t))
                        }
                        Def::Acc => {
                            defs[r as usize] = Def::Used;
                            Some(None)
                        }
                        _ => None,
                    };
                    let term = match (operand(b)?, operand(c)?) {
                        (Some(l), Some(r)) if first.is_none() => { first = Some(l); r }
                        (Some(t), None) | (None, Some(t)) => t,
                        _ => return None,
                    };
                    steps.push((matches!(instr, Mul(..)), term));
                    (a, Def::Acc)
                }
                _ => return None,
            };
            // Every load is checked by the expression. No unrelated
            // operation can be discarded or reordered across the store.
            if dst == counter || dst == limit || !matches!(defs[dst as usize], Def::Local | Def::Used) {
                return None;
            }
            defs[dst as usize] = def;
        }
        let dest = index(&defs, dst)?;
        if scalar[limit as usize] || !matches!(defs[value as usize], Def::Acc) { return None; }
        for (r, def) in defs.iter().enumerate() {
            if matches!(def, Def::Element(_)) || (scalar[r] && (r as u8 == counter ||
                (r as u8 != value && !matches!(def, Def::Local)))) { return None; }
        }
        let first = first?;
        let linear = |r: u8| advance.contains(&r);
        if !linear(dest.0) || std::iter::once(&first).chain(steps.iter().map(|(_, t)| t)).any(|t| {
            matches!(t, Term::Element { index, .. } if !linear(*index))
        }) { return None; }
        Some(Box::new(Self { first, steps: steps.into_boxed_slice(), advance: advance.into_boxed_slice(), dest, value }))
    }

    fn run(&self, edge: RegOp, work: &mut [f64; 256], out: &mut crate::object_data::ArrayData,
        input: Option<&[JsValue]>, bound: Option<JsValue>, fuel: u64, threshold: u32,
    ) -> Option<u64> {
        let start = JsValue::exact_int(work[edge.a() as usize])? as i64;
        let end = if let Some(x) = bound { x.as_number()? } else { work[edge.b() as usize] };
        let limit = JsValue::exact_int(end)? as i64 + i64::from(edge.op_u8() == op::INC_JMP_BACK_LE);
        // Keep one full iteration for dense_body to publish the final
        // values of all temporaries before the next edge or safepoint.
        let room = (fuel & SAFEPOINT_POLL_MASK).saturating_sub(threshold as u64);
        let count = u64::try_from(limit - start - 1).ok()?.min(room) as usize;
        if count == 0 { return None; }
        for &r in &self.advance {
            let pos = JsValue::exact_int(work[r as usize])?;
            if pos < 0 || count >= (i32::MAX - pos) as usize { return None; }
        }
        let offset = |r: u8, d: u8| JsValue::exact_int(work[r as usize]).unwrap() as usize + d as usize;
        let check = |values: &[JsValue], at: usize| {
            values.get(at..at.checked_add(count + 1)?)?.iter().all(|v| v.is_number()).then_some(())
        };
        let dest = offset(self.dest.0, self.dest.1);
        check(&out.elements, dest)?;
        #[derive(Clone, Copy)]
        enum Step {
            Constant(f64), Input(usize), Output(usize), Prior,
        }
        use Step::*;
        let resolve = |t: Term| match t {
            Term::Scalar(r) if r == self.value => Some(Prior),
            Term::Scalar(r) => Some(Constant(work[r as usize])),
            Term::Element { input: read, index, offset: d } => {
                let at = offset(index, d);
                if read && input.is_some() {
                    check(input?, at)?;
                    Some(Input(at))
                } else {
                    check(&out.elements, at)?;
                    Some(Output(at))
                }
            }
        };
        let seed = resolve(self.first)?;
        #[derive(Clone, Copy)]
        enum Action {
            Sum(f64), Product(f64), Plus, Times,
            AddInput(usize), AddOutput(usize), MulInput(usize), MulOutput(usize),
        }
        use Action::*;
        // A narrow loop backedge has at most 255 instructions.
        let mut small = [Plus; 12];
        let mut large;
        let tape = if self.steps.len() <= small.len() {
            &mut small[..self.steps.len()]
        } else {
            large = [Plus; 256];
            large.get_mut(..self.steps.len())?
        };
        for (slot, &(mul, t)) in tape.iter_mut().zip(self.steps.iter()) {
            *slot = match (mul, resolve(t)?) {
                (false, Prior) => Plus, (true, Prior) => Times,
                (false, Constant(v)) => Sum(v), (true, Constant(v)) => Product(v),
                (false, Input(n)) => AddInput(n), (true, Input(n)) => MulInput(n),
                (false, Output(n)) => AddOutput(n), (true, Output(n)) => MulOutput(n),
            };
        }
        let input = input.unwrap_or_default();
        let output = out.elements.as_mut_slice();
        let mut result = work[self.value as usize];
        for i in 0..count {
            let load = |term: Step| match term {
                Prior => result,
                Constant(v) => v,
                Input(n) => input[n + i].as_number().expect("checked numeric stream"),
                Output(n) => output[n + i].as_number().expect("checked numeric stream"),
            };
            let mut x = load(seed);
            let mut program = &*tape;
            while let Some((&op, rest)) = program.split_first() {
                program = rest;
                match op {
                    Plus => x += result, Times => x *= result,
                    Sum(v) => x += v, Product(v) => x *= v,
                    AddInput(n) => x += load(Input(n)),
                    AddOutput(n) => {
                        x += load(Output(n));
                        while let [AddOutput(k), rest @ ..] = program {
                            x += load(Output(*k));
                            program = rest;
                        }
                    }
                    MulInput(n) => x *= load(Input(n)), MulOutput(n) => x *= load(Output(n)),
                }
            }
            result = x;
            output[dest + i] = JsValue::number(x);
        }
        for &r in &self.advance { work[r as usize] += count as f64; }
        work[self.value as usize] = result;
        Some(fuel - count as u64)
    }
}
