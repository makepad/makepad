use crate::decode::{value_type, Reader};
use crate::ir::*;
use crate::{invalid, simd, Result, ValType, WasmError, WasmLimits};
use std::sync::Arc;
use ValType::*;

struct Control {
    kind: u8,
    start: usize,
    height: usize,
    params: Vec<ValType>,
    results: Vec<ValType>,
    unreachable: bool,
    otherwise: Option<usize>,
    branches: Vec<(usize, usize)>,
}

struct Validator<'a> {
    module: &'a CompiledModule,
    locals: Vec<ValType>,
    stack: Vec<Option<ValType>>,
    controls: Vec<Control>,
    code: Vec<Instr>,
    limit: usize,
    saw_ref: bool,
    saw_vector: bool,
    consts_u64: Vec<u64>,
    consts_v128: Vec<crate::V128>,
    branches: Vec<BrTarget>,
    br_tables: Vec<Box<[BrTarget]>>,
    mem_args: Vec<(u32, u32)>,
}

impl Validator<'_> {
    fn pop(&mut self, expect: Option<ValType>) -> Result<Option<ValType>> {
        let c = self.controls.last().unwrap();
        if self.stack.len() == c.height {
            if c.unreachable { return Ok(expect); }
            return invalid("operand stack underflow");
        }
        let actual = self.stack.pop().unwrap();
        if expect.is_some() && actual.is_some() && actual != expect { return invalid("operand type mismatch"); }
        Ok(actual.or(expect))
    }
    fn inputs(&mut self, types: &[ValType]) -> Result<()> {
        for &t in types.iter().rev() { self.pop(Some(t))?; }
        Ok(())
    }
    fn outputs(&mut self, types: &[ValType]) {
        self.saw_vector |= types.contains(&V128);
        self.saw_ref |= types.iter().any(|t| t.is_ref());
        self.stack.extend(types.iter().copied().map(Some));
    }
    fn unreachable(&mut self) {
        let c = self.controls.last_mut().unwrap();
        self.stack.truncate(c.height);
        c.unreachable = true;
    }
    fn branch(&mut self, depth: u32, slot: usize) -> Result<(BrTarget, Vec<ValType>)> {
        let idx = self.controls.len().checked_sub(1).and_then(|top| top.checked_sub(depth as usize))
            .ok_or(WasmError::CompileError("branch depth"))?;
        let c = &mut self.controls[idx];
        let (pc, types) = if c.kind == 3 { (c.start, &c.params) } else {
            c.branches.push((self.code.len(), slot));
            (0, &c.results)
        };
        Ok((BrTarget { pc: pc as u32, height: c.height, arity: types.len() }, types.clone()))
    }
    fn block(&mut self, r: &mut Reader<'_>, kind: u8) -> Result<()> {
        let (params, results) = match r.0.first().copied() {
            Some(0x40) => { r.byte()?; (vec![], vec![]) }
            Some(t) if value_type(t).is_ok() => (vec![], vec![r.ty()?]),
            _ => {
                let idx = usize::try_from(r.signed(33)?).map_err(|_| malformed!("malformed block type"))?;
                let t = self.module.types.get(idx).ok_or(WasmError::CompileError("unknown block type"))?;
                (t.params.clone(), t.results.clone())
            }
        };
        if kind == 4 { self.pop(Some(I32))?; self.code.push(Instr::If(0)); }
        self.inputs(&params)?;
        let height = self.stack.len();
        self.outputs(&params);
        self.controls.push(Control { kind, start: self.code.len(), height, params, results,
            unreachable: false, otherwise: None, branches: vec![] });
        Ok(())
    }
    fn end(&mut self, is_else: bool) -> Result<()> {
        let results = self.controls.last().unwrap().results.clone();
        self.inputs(&results)?;
        let mut c = self.controls.pop().unwrap();
        if self.stack.len() != c.height { return invalid("excess operands at end"); }
        if is_else {
            if c.kind != 4 || c.otherwise.is_some() { return Err(malformed!("unexpected else")); }
            c.otherwise = Some(self.code.len());
            self.code.push(Instr::Jump(0));
            self.code[c.start - 1] = Instr::If(self.code.len() as u32);
            self.outputs(&c.params);
            c.unreachable = false;
            self.controls.push(c);
            return Ok(());
        }
        let after = self.code.len() as u32;
        if c.kind == 4 {
            if let Some(at) = c.otherwise { self.code[at] = Instr::Jump(after); }
            else {
                if c.params != results { return invalid("implicit else type"); }
                self.code[c.start - 1] = Instr::If(after);
            }
        }
        for (at, slot) in c.branches {
            match &mut self.code[at] {
                Instr::Jump(pc) | Instr::JumpIf(pc) => *pc = after,
                Instr::Br(i) | Instr::BrIf(i) => self.branches[*i as usize].pc = after,
                Instr::BrTableIdx(i) => self.br_tables[*i as usize][slot].pc = after,
                _ => unreachable!(),
            }
        }
        self.outputs(&results);
        if self.controls.is_empty() { self.code.push(Instr::Return); }
        Ok(())
    }
    /// (memory index, offset). Flag bit 6 says a memory index follows the alignment. The offset is
    /// encoded as a u64 (up to 10 LEB128 bytes); a memory32 offset must fit in 32 bits.
    fn memarg(&self, r: &mut Reader<'_>, align: u32) -> Result<(u32, u32)> {
        let flags = r.u32()?;
        if flags >= 0x80 { return Err(malformed!("malformed memop flags")); }
        let mem = if flags & 0x40 != 0 { r.u32()? } else { 0 };
        let offset = r.u64()?;
        if mem as usize >= self.module.memories.len() || flags & 0x3f > align {
            return invalid("invalid memory alignment or index");
        }
        Ok((mem, u32::try_from(offset).map_err(|_| WasmError::CompileError("offset out of range"))?))
    }
    fn memory(&self, r: &mut Reader<'_>) -> Result<u32> {
        let mem = r.u32()?;
        if mem as usize >= self.module.memories.len() { return invalid("unknown memory"); }
        Ok(mem)
    }
    fn table(&self, r: &mut Reader<'_>) -> Result<(u32, ValType)> {
        let i = r.u32()?;
        Ok((i, self.module.tables.get(i as usize).ok_or(WasmError::CompileError("unknown table"))?.element))
    }
    fn instr(&mut self, r: &mut Reader<'_>, op: u8) -> Result<()> {
        let ins = match op {
            0 => { self.unreachable(); Instr::Trap }
            1 => return Ok(()),
            2..=4 => return self.block(r, op),
            5 | 11 => return self.end(op == 5),
            12 | 13 | 15 => {
                let cond = op == 13;
                if cond { self.pop(Some(I32))?; }
                let depth = if op == 15 { (self.controls.len() - 1) as u32 } else { r.u32()? };
                let (t, types) = self.branch(depth, 0)?;
                self.inputs(&types)?;
                let unwind = self.stack.len() != t.height;
                if cond { self.outputs(&types); } else { self.unreachable(); }
                if unwind {
                    let i = self.branches.len() as u32;
                    self.branches.push(t);
                    if cond { Instr::BrIf(i) } else { Instr::Br(i) }
                } else if cond { Instr::JumpIf(t.pc) } else { Instr::Jump(t.pc) }
            }
            14 => {
                self.pop(Some(I32))?;
                let depths = r.vector(Reader::u32)?;
                let default = r.u32()?;
                let (last, types) = self.branch(default, depths.len())?;
                let mut targets = Vec::new();
                for (i, d) in depths.into_iter().enumerate() {
                    let (t, arm) = self.branch(d, i)?;
                    if arm.len() != types.len() { return invalid("br_table arity"); }
                    // Each target checks the same operands, including polymorphic unknowns.
                    let saved = self.stack.len();
                    for (n, &ty) in arm.iter().rev().enumerate() {
                        let top = self.controls.last().unwrap();
                        if n >= saved - top.height {
                            if !top.unreachable { return invalid("br_table underflow"); }
                        } else if self.stack[saved - 1 - n].is_some_and(|v| v != ty) { return invalid("br_table type"); }
                    }
                    targets.push(t);
                }
                self.inputs(&types)?;
                targets.push(last);
                self.unreachable();
                let i = self.br_tables.len() as u32;
                self.br_tables.push(targets.into_boxed_slice());
                Instr::BrTableIdx(i)
            }
            // call, call_indirect, return_call, return_call_indirect
            0x10..=0x13 => {
                let idx = r.u32()?;
                let (ty, instr) = match op {
                    0x10 => (self.module.func_type(idx), Instr::Call(idx)),
                    0x12 => (self.module.func_type(idx), Instr::TailCall(idx)),
                    _ => {
                        let (table, element) = self.table(r)?;
                        if element != FuncRef { return invalid("call_indirect needs funcref table"); }
                        self.pop(Some(I32))?;
                        let instr = if op == 0x11 { Instr::Indirect(idx, table) } else { Instr::TailIndirect(idx, table) };
                        (self.module.signature(idx), instr)
                    }
                };
                let ty = ty.ok_or(WasmError::CompileError("unknown call signature"))?;
                self.inputs(&ty.params)?;
                if op < 0x12 { self.outputs(&ty.results); } else {
                    // A tail call returns the callee's results as this function's own.
                    if ty.results != self.controls[0].results { return invalid("tail call result type"); }
                    self.unreachable();
                }
                instr
            }
            26 => { self.pop(None)?; Instr::Drop }
            27 | 28 => {
                let declared = if op == 28 {
                    if r.u32()? != 1 { return invalid("select arity"); } Some(r.ty()?)
                } else { None };
                self.pop(Some(I32))?;
                let b = self.pop(declared)?;
                let ty = self.pop(b)?;
                if declared.is_none() && ty.is_some_and(ValType::is_ref) { return invalid("untyped reference select"); }
                self.stack.push(ty); Instr::Select
            }
            0x20..=0x22 => {
                let idx = r.u32()?;
                let ty = *self.locals.get(idx as usize).ok_or(WasmError::CompileError("unknown local"))?;
                if op != 0x20 { self.pop(Some(ty))?; }
                if op != 0x21 { self.outputs(&[ty]); }
                if ty == V128 { Instr::LocalVector(op, idx) }
                else if ty.is_ref() { Instr::LocalRef(op, idx) }
                else { match op { 0x20 => Instr::LocalGet(idx), 0x21 => Instr::LocalSet(idx), _ => Instr::LocalTee(idx) } }
            }
            0x23 | 0x24 => {
                let idx = r.u32()?;
                let t = self.module.globals.get(idx as usize).ok_or(WasmError::CompileError("unknown global"))?;
                if op == 0x23 { self.outputs(&[t.value]); }
                else if t.mutable { self.pop(Some(t.value))?; } else { return invalid("immutable global"); }
                Instr::Global(op, idx)
            }
            0x25 | 0x26 => {
                let (idx, t) = self.table(r)?;
                if op == 0x26 { self.pop(Some(t))?; }
                self.pop(Some(I32))?;
                if op == 0x25 { self.outputs(&[t]); }
                Instr::Table(op, idx)
            }
            0x28..=0x3e => {
                let (ty, align) = memory_type(op);
                let (mem, offset) = self.memarg(r, align)?;
                if op >= 0x36 { self.pop(Some(ty))?; }
                self.pop(Some(I32))?;
                if op < 0x36 { self.outputs(&[ty]); }
                if mem != 0 { Instr::MemoryAt(op, mem, offset) } else {
                    match op { 0x28 => Instr::I32Load(offset), 0x36 => Instr::I32Store(offset),
                        0x2d => Instr::I32Load8U(offset), 0x3a => Instr::I32Store8(offset), _ => Instr::Memory(op, offset) }
                }
            }
            0x3f | 0x40 => {
                let mem = self.memory(r)?;
                if op == 0x40 { self.pop(Some(I32))?; }
                self.outputs(&[I32]); Instr::Memory(op, mem)
            }
            0x41..=0x44 => {
                let (ty, instr) = match op {
                    0x41 => (I32, Instr::ConstI32(r.signed(32)? as i32)),
                    0x43 => (F32, Instr::ConstF32(u32::from_le_bytes(r.array()?))),
                    _ => {
                        let i = self.consts_u64.len() as u32;
                        let (ty, bits) = if op == 0x42 { (I64, r.signed(64)? as u64) }
                            else { (F64, u64::from_le_bytes(r.array()?)) };
                        self.consts_u64.push(bits);
                        (ty, if ty == I64 { Instr::ConstI64Idx(i) } else { Instr::ConstF64Idx(i) })
                    }
                };
                self.outputs(&[ty]); instr
            }
            0x45..=0xc4 => {
                let (input, output, binary) = numeric_type(op);
                self.pop(Some(input))?; if binary { self.pop(Some(input))?; }
                self.outputs(&[output]);
                match op {
                    0x45 => Instr::I32Eqz, 0x48 => Instr::I32LtS, 0x4e => Instr::I32GeS,
                    0x6a => Instr::I32Add, 0x6b => Instr::I32Sub, 0x6c => Instr::I32Mul, 0x74 => Instr::I32Shl,
                    _ => Instr::Numeric(op),
                }
            }
            0xd0 => { let t = r.reference()?; self.outputs(&[t]); Instr::RefNull(t) }
            0xd1 => {
                if self.pop(None)?.is_some_and(|t| !t.is_ref()) { return invalid("ref.is_null type"); }
                self.outputs(&[I32]); Instr::IsNull
            }
            0xd2 => {
                let idx = r.u32()?;
                if !self.module.declared.contains(&idx) { return invalid("undeclared ref.func"); }
                self.outputs(&[FuncRef]); Instr::RefFunc(idx)
            }
            0xfc => return self.bulk(r),
            0xfd => return self.vector(r),
            _ => return Err(malformed!("illegal opcode")),
        };
        self.code.push(ins);
        Ok(())
    }
    fn bulk(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let op = r.u32()?;
        let mut a = 0;
        let mut b = 0;
        match op {
            0..=7 => {
                self.pop(Some(if op & 2 == 0 { F32 } else { F64 }))?;
                self.outputs(&[if op < 4 { I32 } else { I64 }]);
            }
            8 | 9 => {
                a = r.u32()?;
                let count = self.module.data_count.ok_or(malformed!("data count section required"))?;
                if a >= count { return invalid("unknown data segment"); }
                if op == 8 { b = self.memory(r)?; self.inputs(&[I32; 3])?; }
            }
            // memory.copy: destination and source memory; memory.fill: memory.
            10 | 11 => {
                a = self.memory(r)?; if op == 10 { b = self.memory(r)?; }
                self.inputs(&[I32; 3])?;
            }
            12 | 13 => {
                a = r.u32()?;
                let elem = self.module.elements.get(a as usize).ok_or(WasmError::CompileError("unknown element segment"))?;
                if op == 12 {
                    let (table, t) = self.table(r)?;
                    if elem.ty != t { return invalid("table.init type"); }
                    b = table; self.inputs(&[I32; 3])?;
                }
            }
            14..=17 => {
                let (table, t) = self.table(r)?; a = table;
                match op {
                    14 => {
                        let (src, s) = self.table(r)?; b = src;
                        if s != t { return invalid("table.copy type"); }
                        self.inputs(&[I32; 3])?;
                    }
                    15 => { self.inputs(&[t, I32])?; self.outputs(&[I32]); }
                    16 => self.outputs(&[I32]),
                    _ => self.inputs(&[I32, t, I32])?,
                }
            }
            _ => return Err(malformed!("illegal opcode")),
        }
        self.code.push(Instr::Bulk(op as u8, a, b)); Ok(())
    }
    fn vector(&mut self, r: &mut Reader<'_>) -> Result<()> {
        let op = u16::try_from(r.u32()?).ok().and_then(simd::deterministic).ok_or(malformed!("illegal opcode"))?;
        let (args, ret) = simd::signature(op).ok_or(malformed!("illegal opcode"))?;

        let mut offset = 0;
        let mut lane = 0;
        let mut mem = 0;
        if let Some(align) = simd::alignment(op) { (mem, offset) = self.memarg(r, align)?; }
        if matches!(op, 12 | 13) {
            let imm: crate::V128 = r.array()?;
            if op == 13 && imm.iter().any(|&i| i >= 32) { return invalid("shuffle index"); }
            offset = self.consts_v128.len() as u32;
            self.consts_v128.push(imm);
        }
        if let Some(lanes) = simd::lane_count(op) {
            lane = r.byte()?;
            if lane >= lanes { return invalid("vector lane index"); }
        }
        self.inputs(args)?; self.outputs(ret);
        let form = match (op, args, ret) {
            _ if mem != 0 => {
                self.mem_args.push((mem, offset));
                offset = self.mem_args.len() as u32 - 1;
                SimdForm::MemoryAt
            }
            (0, _, _) => SimdForm::Load,
            (_, [V128], [V128]) => SimdForm::UnaryVector,
            (_, [V128, V128], [V128]) => SimdForm::BinaryVector,
            _ => SimdForm::Other,
        };
        let instr = if op == 12 { Instr::ConstV128Idx(offset) }
            else { Instr::SimdImm(SimdOp { opcode: op, lane, form }, offset) };
        self.code.push(instr); Ok(())
    }
}

/// The one-byte opcodes `Validator::instr` decodes, with `end`; any other byte is an illegal opcode.
pub(crate) fn is_opcode(op: u8) -> bool {
    matches!(op, 0x00..=0x05 | 0x0b..=0x13 | 0x1a..=0x1c | 0x20..=0x26 | 0x28..=0xc4 | 0xd0..=0xd2 | 0xfc | 0xfd)
}

pub fn memory_type(op: u8) -> (ValType, u32) {
    match op {
        0x28 | 0x36 => (I32, 2), 0x29 | 0x37 => (I64, 3), 0x2a | 0x38 => (F32, 2), 0x2b | 0x39 => (F64, 3),
        0x2c | 0x2d | 0x3a => (I32, 0), 0x2e | 0x2f | 0x3b => (I32, 1),
        0x30 | 0x31 | 0x3c => (I64, 0), 0x32 | 0x33 | 0x3d => (I64, 1), _ => (I64, 2),
    }
}
pub fn numeric_type(op: u8) -> (ValType, ValType, bool) {
    match op {
        0x45..=0x4f => (I32, I32, op != 0x45), 0x50..=0x5a => (I64, I32, op != 0x50),
        0x5b..=0x60 => (F32, I32, true), 0x61..=0x66 => (F64, I32, true),
        0x67..=0x78 => (I32, I32, op >= 0x6a), 0x79..=0x8a => (I64, I64, op >= 0x7c),
        0x8b..=0x98 => (F32, F32, op >= 0x92), 0x99..=0xa6 => (F64, F64, op >= 0xa0),
        0xa7 => (I64, I32, false), 0xa8 | 0xa9 | 0xbc => (F32, I32, false), 0xaa | 0xab => (F64, I32, false),
        0xac | 0xad => (I32, I64, false), 0xae | 0xaf => (F32, I64, false), 0xb0 | 0xb1 | 0xbd => (F64, I64, false),
        0xb2 | 0xb3 | 0xbe => (I32, F32, false), 0xb4 | 0xb5 => (I64, F32, false), 0xb6 => (F64, F32, false),
        0xb7 | 0xb8 => (I32, F64, false), 0xb9 | 0xba | 0xbf => (I64, F64, false), 0xbb => (F32, F64, false),
        0xc0 | 0xc1 => (I32, I32, false), _ => (I64, I64, false),
    }
}

pub(crate) fn function(r: &mut Reader<'_>, module: &CompiledModule, ty: &Arc<FuncType>, limits: WasmLimits) -> Result<CompiledFunc> {
    // Fewer than 2^32 declared locals is a binary-format rule; the value stack bounds the rest.
    let decls = r.vector(|r| Ok((r.u32()?, r.ty()?)))?;
    let declared = decls.iter().map(|&(n, _)| u64::from(n)).sum::<u64>();
    if declared > u64::from(u32::MAX) { return Err(malformed!("too many locals")); }
    if ty.params.len() as u64 + declared > limits.max_value_stack as u64 { return Err(limit!("local count")); }
    let mut locals = ty.params.clone();
    for (n, t) in decls { locals.resize(locals.len() + n as usize, t); }
    let root = Control { kind: 0, start: 0, height: 0, params: vec![], results: ty.results.clone(),
        unreachable: false, otherwise: None, branches: vec![] };
    let mut v = Validator { module, locals, controls: vec![root], code: vec![], stack: vec![], limit: limits.max_value_stack, saw_ref: false, saw_vector: false,
        consts_u64: vec![], consts_v128: vec![], branches: vec![], br_tables: vec![], mem_args: vec![] };
    // A body is length-prefixed with a u32; each emitted instruction consumes an opcode.
    let mut max_operands = 0;
    while !v.controls.is_empty() {
        let op = r.byte()?;
        v.instr(r, op)?;
        max_operands = max_operands.max(v.stack.len());
        if v.locals.len() + v.stack.len() > v.limit { return Err(limit!("value stack")); }
    }
    let has_ref_locals = v.locals.iter().any(|t| t.is_ref());
    let has_v128_locals = v.locals.contains(&V128);
    let uses_vectors = has_v128_locals || v.saw_vector;
    Ok(CompiledFunc {
        ty: ty.clone(), non_param_locals: u32::try_from(v.locals.len() - ty.params.len())
            .map_err(|_| malformed!("too many locals"))?,
        has_ref_locals, has_v128_locals, uses_vectors, uses_tagged: uses_vectors || has_ref_locals || v.saw_ref, local_types: v.locals.into_boxed_slice(),
        word_result: matches!(ty.results.as_slice(), [I32 | I64 | F32 | F64]),
        can_call: v.code.iter().any(|op| matches!(op, Instr::Call(_) | Instr::Indirect(..) | Instr::TailCall(_) | Instr::TailIndirect(..))),
        max_operands, code: v.code.into_boxed_slice(), consts_u64: v.consts_u64.into_boxed_slice(),
        consts_v128: v.consts_v128.into_boxed_slice(), branches: v.branches.into_boxed_slice(),
        br_tables: v.br_tables.into_boxed_slice(), mem_args: v.mem_args.into_boxed_slice(),
    })
}
